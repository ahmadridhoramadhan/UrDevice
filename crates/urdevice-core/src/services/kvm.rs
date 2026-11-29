//! Shared mouse and keyboard across desktops (#30, design §18.3, R19).
//!
//! Service id: [`ServiceId::KVM`], capability `kvm.v1` (Release 2, default Always Ask, **watched**:
//! every session is an activity, so the host shows the indicator and Stop, R5.4).
//!
//! **Idea.** One desktop owns the physical mouse and keyboard (the *sender*). When its pointer
//! reaches the screen edge that the layout links to another desktop (the *host*), the sender
//! stops using them itself, hides its pointer, and sends them to the host as remote control: the
//! input events travel through [`Input`] (`input.v1`, which already injects them on every OS), and
//! this service only hands the pointer over with [`Enter`](wire::Enter) and [`Leave`](wire::Leave).
//! The host therefore needs two approvals the first time, the shared input one and the remote
//! control one (R5); each is one question.
//!
//! **Capture.** A [`KvmCapture`] (platform code: the InputCapture portal on Wayland, hooks on
//! Windows, and so on) watches the edges the service armed and, once the pointer hits one,
//! reports the mouse and keyboard through [`KvmCaptureEvents`] until the service lets go with
//! [`KvmCapture::release`]. The same watch runs on the host while it is controlled, armed on the
//! edge the pointer came in at: when the host's own pointer reaches it, the host sends `Leave` and
//! the sender takes the pointer back, at the matching place.
//!
//! **Safety.** A hotkey handled in the capture layer (before anything is forwarded) always returns
//! control ([`Hotkey::Return`]); another locks the pointer to this screen ([`Hotkey::Lock`]).
//! Everything is released when the activity ends, the session closes, the setting changes to Deny
//! (R5.5), or the capture fails. Keys and positions are never logged.

use std::collections::{BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, Instant};

use urdevice_proto::features::input::COORD_MAX;
use urdevice_proto::features::kvm::{Enter, Kvm as WireKvm, Leave, Ping, Pong, kvm::Msg};

use super::input::Input;
use super::{Access, Direction, Message, Registry, Service, ServiceCtx, ServiceId, Slot};
use crate::identity::DeviceId;
use crate::permission::Capability;
use crate::{CoreError, Result};

/// Release 2 capabilities this module ships.
pub(crate) const SHIPPED: &[Capability] = &[Capability::Kvm];

/// How often the sender measures the round trip while the pointer is on the host.
pub const PING_EVERY: Duration = Duration::from_secs(1);

/// Round trips kept for the 95th percentile.
const SAMPLES: usize = 120;

/// How far inside the side a pointer lands when it comes in, in [`COORD_MAX`] units (2%, about
/// 40 pixels on a full HD screen).
const ENTRY_INSET: u32 = COORD_MAX / 50;

/// For this long after the pointer came in, reaching the side it came in at is ignored: the
/// pointer is still settling, and a way back here would send it straight back.
const ENTRY_GRACE: Duration = Duration::from_millis(400);

/// One side of a screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
    /// The left side.
    Left,
    /// The right side.
    Right,
    /// The top.
    Top,
    /// The bottom.
    Bottom,
}

impl Edge {
    /// The side across: a pointer that leaves at the right comes in at the left.
    pub fn opposite(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
            Self::Top => Self::Bottom,
            Self::Bottom => Self::Top,
        }
    }

    /// The number on the wire.
    pub fn to_wire(self) -> u32 {
        match self {
            Self::Left => 0,
            Self::Right => 1,
            Self::Top => 2,
            Self::Bottom => 3,
        }
    }

    /// From the number on the wire.
    pub fn from_wire(n: u32) -> Option<Self> {
        match n {
            0 => Some(Self::Left),
            1 => Some(Self::Right),
            2 => Some(Self::Top),
            3 => Some(Self::Bottom),
            _ => None,
        }
    }

    /// The word saved in the settings.
    pub fn name(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Top => "top",
            Self::Bottom => "bottom",
        }
    }

    /// From the word saved in the settings.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "left" => Some(Self::Left),
            "right" => Some(Self::Right),
            "top" => Some(Self::Top),
            "bottom" => Some(Self::Bottom),
            _ => None,
        }
    }

    /// Where a pointer is when it comes in at this side, as a position along the side: the
    /// point on the display in [`COORD_MAX`] units. It lands a little inside the side
    /// ([`ENTRY_INSET`]), not on it: on the side itself the host's own edge watch would take it
    /// for a pointer that wants to leave, and send it straight back.
    pub fn entry_point(self, pos: u32) -> (u32, u32) {
        let pos = pos.min(COORD_MAX);
        match self {
            Self::Left => (ENTRY_INSET, pos),
            Self::Right => (COORD_MAX - ENTRY_INSET, pos),
            Self::Top => (pos, ENTRY_INSET),
            Self::Bottom => (pos, COORD_MAX - ENTRY_INSET),
        }
    }
}

/// The hotkeys the capture layer handles before it forwards anything (R19.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hotkey {
    /// Give the pointer and keyboard back to this desktop.
    Return,
    /// Keep the pointer on this screen, or let it cross again.
    Lock,
}

/// What a platform capture reports. Called from the capture thread; every call returns at once.
pub trait KvmCaptureEvents: Send + Sync {
    /// The pointer reached an armed edge, `pos` along it (0 to [`COORD_MAX`]). Mouse and keyboard
    /// events follow until [`KvmCapture::release`].
    fn activated(&self, edge: Edge, pos: u32);
    /// The pointer moved by `dx`, `dy` pixels.
    fn motion(&self, dx: i32, dy: i32);
    /// A mouse button (one of `input::button`) went down or up.
    fn button(&self, button: u32, down: bool);
    /// The wheel turned, in `input::SCROLL_NOTCH` units.
    fn scroll(&self, dx: i32, dy: i32);
    /// A key (USB HID usage) went down or up, with the `input::modifier` bits held.
    fn key(&self, usage: u32, down: bool, modifiers: u32);
    /// The user pressed a hotkey of the capture layer.
    fn hotkey(&self, hotkey: Hotkey);
    /// The capture ended on its own (the compositor took it back, the OS denied it).
    fn failed(&self, reason: &str);
}

/// The platform side: watch edges, take the mouse and keyboard, give them back.
pub trait KvmCapture: Send + Sync {
    /// The back-end's name, for the UI.
    fn name(&self) -> &'static str;

    /// Watch exactly these edges, and report them to `events`. Replaces an earlier call. An empty
    /// list is the same as [`KvmCapture::disarm`].
    fn arm(&self, edges: &[Edge], events: Arc<dyn KvmCaptureEvents>) -> Result<()>;

    /// Give the mouse and keyboard back to this desktop. The pointer shows again at `edge`, `pos`
    /// along it. Does nothing when nothing is captured.
    fn release(&self, edge: Edge, pos: u32);

    /// Stop watching and give everything back.
    fn disarm(&self);

    /// Get ready to arm: where the desktop asks the user before it lets a program capture input
    /// (Wayland), ask now, while the user is waiting for it, not when the pointer is at the edge.
    /// Does nothing when asked again or when there is nothing to ask.
    fn prepare(&self) {}
}

/// What the UI listens to. Called from core threads: hand work to the UI thread.
pub trait KvmEvents: Send + Sync {
    /// Sender side: sharing with `peer` is ready (`true`) or ended for any reason (`false`).
    fn sharing(&self, peer: DeviceId, on: bool) {
        let _ = (peer, on);
    }

    /// Sender side: the pointer went to `peer` (`true`) or came back (`false`). The UI moves the
    /// clipboard with it (R19.5).
    fn handoff(&self, peer: DeviceId, away: bool) {
        let _ = (peer, away);
    }

    /// Host side: `peer` controls this desktop's pointer (`true`) or gave it back (`false`).
    fn controlled(&self, peer: DeviceId, on: bool) {
        let _ = (peer, on);
    }

    /// Sender side: `peer` refused (`denied`, `declined`, `timeout`, `unsupported`, `offline`), or
    /// the capture failed (`capture_failed`).
    fn refused(&self, peer: DeviceId, reason: &str) {
        let _ = (peer, reason);
    }

    /// The pointer is locked to this screen (`true`) or free to cross (`false`).
    fn locked(&self, on: bool) {
        let _ = on;
    }
}

/// The sender side of one sharing session.
struct Sending {
    peer: DeviceId,
    edge: Edge,
    /// The shared-input activity, once the host allowed it.
    activity: Option<u64>,
    /// The pointer is on the host.
    away: bool,
    /// The position along the edge the pointer left at.
    left_at: u32,
    /// Hotkey lock: do not cross.
    locked: bool,
    /// Pings sent and waiting: id and when.
    pings: VecDeque<(u32, Instant)>,
    next_ping: u32,
    /// Round trips in milliseconds, newest last.
    rtts: VecDeque<f64>,
    /// Keys and buttons the host holds down for the sender: they are let go when the pointer
    /// comes back, so a Ctrl held while the hotkey was pressed never stays down there.
    held_keys: BTreeSet<u32>,
    held_buttons: BTreeSet<u32>,
}

/// The host side: a sender controls this desktop.
struct Hosting {
    peer: DeviceId,
    activity: u64,
    /// The side of this screen the pointer came in at.
    edge: Edge,
    /// When the pointer came in.
    since: Instant,
}

#[derive(Default)]
struct State {
    sending: Option<Sending>,
    hosting: Option<Hosting>,
}

struct Shared {
    ctx: OnceLock<ServiceCtx>,
    input: Mutex<Option<Arc<Input>>>,
    capture: Slot<dyn KvmCapture>,
    events: Slot<dyn KvmEvents>,
    state: Mutex<State>,
    me: Weak<Shared>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// The shared-input service. UI code reaches it with `node.service::<Kvm>()`.
pub struct Kvm {
    shared: Arc<Shared>,
}

impl Default for Kvm {
    fn default() -> Self {
        Self {
            shared: Arc::new_cyclic(|me| Shared {
                ctx: OnceLock::new(),
                input: Mutex::new(None),
                capture: Slot::default(),
                events: Slot::default(),
                state: Mutex::new(State::default()),
                me: me.clone(),
            }),
        }
    }
}

fn link_key(peer: DeviceId) -> String {
    format!("link.{}", peer.hex())
}

impl Kvm {
    /// Give the service remote control, which carries the mouse and keyboard (set once).
    pub fn set_input(&self, input: Arc<Input>) {
        *lock(&self.shared.input) = Some(input);
    }

    /// Give the service the platform capture of this desktop.
    pub fn set_capture(&self, capture: Arc<dyn KvmCapture>) {
        self.shared.capture.set(capture);
    }

    /// Set the UI listener.
    pub fn set_events(&self, events: Arc<dyn KvmEvents>) {
        self.shared.events.set(events);
    }

    /// The name of the capture back-end, if this desktop has one.
    pub fn capture_name(&self) -> Option<&'static str> {
        self.shared.capture.get().map(|c| c.name())
    }

    fn ctx(&self) -> Result<&ServiceCtx> {
        self.shared.ctx.get().ok_or(CoreError::Stopped)
    }

    /// The side of this screen where `peer`'s screen sits, from the layout (R19.1).
    pub fn link(&self, peer: DeviceId) -> Option<Edge> {
        self.ctx()
            .ok()?
            .setting(&link_key(peer))
            .and_then(|v| Edge::parse(&v))
    }

    /// Place `peer`'s screen on a side of this one, or remove it from the layout with `None`.
    pub fn set_link(&self, peer: DeviceId, edge: Option<Edge>) -> Result<()> {
        self.ctx()?
            .set_setting(&link_key(peer), edge.map_or("", Edge::name))
    }

    /// The device this desktop shares its mouse and keyboard with now, if any.
    pub fn sharing_with(&self) -> Option<DeviceId> {
        lock(&self.shared.state).sending.as_ref().map(|s| s.peer)
    }

    /// True while the pointer is on the other desktop.
    pub fn is_away(&self) -> bool {
        lock(&self.shared.state)
            .sending
            .as_ref()
            .is_some_and(|s| s.away)
    }

    /// True while the pointer is kept on this screen (the lock hotkey).
    pub fn is_locked(&self) -> bool {
        lock(&self.shared.state)
            .sending
            .as_ref()
            .is_some_and(|s| s.locked)
    }

    /// True while another desktop controls this one.
    pub fn is_controlled(&self) -> bool {
        lock(&self.shared.state).hosting.is_some()
    }

    /// The 95th percentile of the one-way delay in milliseconds (half the round trip) over the
    /// last measurements, or `None` before the first (R19.6).
    pub fn latency_p95_ms(&self) -> Option<f64> {
        let st = lock(&self.shared.state);
        let s = st.sending.as_ref()?;
        percentile(&s.rtts, 0.95).map(|rtt| rtt / 2.0)
    }

    /// Start sharing the mouse and keyboard with `peer`: ask it for the activity (its user
    /// approves under Always Ask), start the remote-control session, and watch the edge the layout
    /// links to it. Returns at once; [`KvmEvents::sharing`] or [`KvmEvents::refused`] follows.
    pub fn enable(&self, peer: DeviceId) -> Result<()> {
        let ctx = self.ctx()?.clone();
        let Some(edge) = self.link(peer) else {
            return Err(CoreError::InvalidInput("no place in the layout".into()));
        };
        if self.shared.capture.get().is_none() || lock(&self.shared.input).is_none() {
            return Err(CoreError::Refused("unsupported".into()));
        }
        if !ctx.peer_offers(peer) {
            return Err(CoreError::Refused("unsupported".into()));
        }
        // Where the desktop asks before it lets this program capture input, ask now.
        if let Some(c) = self.shared.capture.get() {
            c.prepare();
        }
        {
            let mut st = lock(&self.shared.state);
            if st.sending.is_some() {
                return Ok(());
            }
            st.sending = Some(Sending {
                peer,
                edge,
                activity: None,
                away: false,
                left_at: COORD_MAX / 2,
                locked: false,
                pings: VecDeque::new(),
                next_ping: 0,
                rtts: VecDeque::new(),
                held_keys: BTreeSet::new(),
                held_buttons: BTreeSet::new(),
            });
        }
        let shared = self.shared.clone();
        let task_ctx = ctx.clone();
        ctx.spawn(async move {
            match task_ctx.request(peer).await {
                Ok(activity) => shared.ready(peer, activity),
                Err(e) => {
                    let why = match e {
                        CoreError::Refused(why) => why,
                        _ => "offline".into(),
                    };
                    shared.give_up(peer, &why);
                }
            }
        });
        Ok(())
    }

    /// Stop sharing: the pointer comes back, and the activity ends on both devices.
    pub fn disable(&self) {
        self.shared.end_sending(true);
    }
}

fn percentile(samples: &VecDeque<f64>, q: f64) -> Option<f64> {
    if samples.is_empty() {
        return None;
    }
    let mut v: Vec<f64> = samples.iter().copied().collect();
    v.sort_by(f64::total_cmp);
    let idx = ((v.len() as f64 - 1.0) * q).ceil() as usize;
    v.get(idx.min(v.len() - 1)).copied()
}

impl Shared {
    fn arc(&self) -> Option<Arc<Shared>> {
        self.me.upgrade()
    }

    fn input(&self) -> Option<Arc<Input>> {
        lock(&self.input).clone()
    }

    fn notify(&self, f: impl FnOnce(&dyn KvmEvents)) {
        if let Some(e) = self.events.get() {
            f(e.as_ref());
        }
    }

    /// Watch the edges the state needs: the sender's link edge while sharing, and the edge a
    /// controlling sender came in at while this desktop is controlled.
    fn rearm(&self) {
        let (Some(capture), Some(me)) = (self.capture.get(), self.arc()) else {
            return;
        };
        let mut edges = Vec::new();
        {
            let st = lock(&self.state);
            if let Some(s) = st
                .sending
                .as_ref()
                .filter(|s| s.activity.is_some() && !s.locked)
            {
                edges.push(s.edge);
            }
            if let Some(h) = st.hosting.as_ref() {
                edges.push(h.edge);
            }
        }
        if edges.is_empty() {
            capture.disarm();
        } else if let Err(e) = capture.arm(&edges, me) {
            tracing::info!(error = %e, "shared input capture did not start");
            self.notify(|ev| {
                let peer = lock(&self.state).sending.as_ref().map(|s| s.peer);
                if let Some(p) = peer {
                    ev.refused(p, "capture_failed");
                }
            });
        }
    }

    /// The host allowed the activity: start remote control and watch the edge.
    fn ready(&self, peer: DeviceId, activity: u64) {
        {
            let mut st = lock(&self.state);
            let Some(s) = st.sending.as_mut().filter(|s| s.peer == peer) else {
                // Disabled while the host was asking.
                drop(st);
                if let Some(ctx) = self.ctx.get() {
                    ctx.stop(peer, activity);
                }
                return;
            };
            s.activity = Some(activity);
        }
        if let Some(input) = self.input()
            && let Err(e) = input.connect(peer)
        {
            tracing::info!(error = %e, "remote control did not start for shared input");
        }
        self.rearm();
        self.notify(|ev| ev.sharing(peer, true));
        if let (Some(me), Some(ctx)) = (self.arc(), self.ctx.get()) {
            // A first ping lets the host open its capture early (a desktop that asks the user
            // for it asks now, not when the pointer arrives). Id 0 is never a measured one.
            let first = WireKvm::from(Msg::Ping(Ping { id: 0 }));
            let _ = ctx.send(peer, Direction::ToHost, activity, &first);
            let ctx = ctx.clone();
            ctx.clone().spawn(ping_loop(me, ctx, peer, activity));
        }
    }

    /// The host refused, or the request failed.
    fn give_up(&self, peer: DeviceId, why: &str) {
        {
            let mut st = lock(&self.state);
            if st.sending.as_ref().is_none_or(|s| s.peer != peer) {
                return;
            }
            st.sending = None;
        }
        self.rearm();
        self.notify(|ev| {
            ev.refused(peer, why);
            ev.sharing(peer, false);
        });
    }

    /// End the sender side. `tell` also ends the activity and remote control on the host.
    fn end_sending(&self, tell: bool) {
        let Some(s) = lock(&self.state).sending.take() else {
            return;
        };
        if s.away
            && let Some(c) = self.capture.get()
        {
            c.release(s.edge, s.left_at);
        }
        if tell {
            if let Some(input) = self.input() {
                let _ = input.end(s.peer);
            }
            if let (Some(a), Some(ctx)) = (s.activity, self.ctx.get()) {
                ctx.stop(s.peer, a);
            }
        }
        self.rearm();
        self.notify(|ev| {
            if s.away {
                ev.handoff(s.peer, false);
            }
            ev.sharing(s.peer, false);
        });
    }

    /// The pointer is back on this desktop: the sender side stops forwarding.
    fn come_back(&self, pos: Option<u32>) {
        let (peer, edge, at, keys, buttons) = {
            let mut st = lock(&self.state);
            let Some(s) = st.sending.as_mut().filter(|s| s.away) else {
                return;
            };
            s.away = false;
            s.pings.clear();
            (
                s.peer,
                s.edge,
                pos.unwrap_or(s.left_at),
                std::mem::take(&mut s.held_keys),
                std::mem::take(&mut s.held_buttons),
            )
        };
        // Let go of what the host still holds.
        if let Some(input) = self.input() {
            for k in keys {
                let _ = input.key(peer, k, false, 0);
            }
            for b in buttons {
                let _ = input.button(peer, b, false);
            }
        }
        if let Some(c) = self.capture.get() {
            c.release(edge, at);
        }
        self.notify(|ev| ev.handoff(peer, false));
    }

    /// The host's side of the shared edge: tell the sender the pointer came back.
    fn leave_to_sender(&self, edge: Edge, pos: u32) {
        let Some(h) = lock(&self.state).hosting.take() else {
            return;
        };
        if let Some(ctx) = self.ctx.get() {
            let m = WireKvm::from(Msg::Leave(Leave {
                edge: edge.to_wire(),
                pos,
            }));
            let _ = ctx.send(h.peer, Direction::ToController, h.activity, &m);
        }
        self.rearm();
        // Let go of the pointer here: it stays where it reached the edge.
        if let Some(c) = self.capture.get() {
            c.release(edge, pos);
        }
        self.notify(|ev| ev.controlled(h.peer, false));
    }
}

async fn ping_loop(me: Arc<Shared>, ctx: ServiceCtx, peer: DeviceId, activity: u64) {
    let mut tick = tokio::time::interval(PING_EVERY);
    loop {
        tick.tick().await;
        let id = {
            let mut st = lock(&me.state);
            let Some(s) = st
                .sending
                .as_mut()
                .filter(|s| s.peer == peer && s.activity == Some(activity))
            else {
                return;
            };
            if !s.away {
                continue;
            }
            s.next_ping = s.next_ping.wrapping_add(1);
            s.pings.push_back((s.next_ping, Instant::now()));
            while s.pings.len() > 8 {
                s.pings.pop_front();
            }
            s.next_ping
        };
        let m = WireKvm::from(Msg::Ping(Ping { id }));
        let _ = ctx.send(peer, Direction::ToHost, activity, &m);
    }
}

impl KvmCaptureEvents for Shared {
    fn activated(&self, edge: Edge, pos: u32) {
        enum Act {
            /// This desktop is controlled and the pointer reached the way back.
            Back,
            /// The sender's pointer reached its link edge.
            Cross(DeviceId, u64),
            /// Not now: give the pointer back.
            Refuse,
        }
        let act = {
            let mut st = lock(&self.state);
            if let Some(h) = st.hosting.as_ref().filter(|h| h.edge == edge) {
                if h.since.elapsed() < ENTRY_GRACE {
                    Act::Refuse
                } else {
                    Act::Back
                }
            } else if let Some(s) = st
                .sending
                .as_mut()
                .filter(|s| s.edge == edge && !s.locked && !s.away)
            {
                match s.activity {
                    Some(a) => {
                        s.away = true;
                        s.left_at = pos;
                        Act::Cross(s.peer, a)
                    }
                    None => Act::Refuse,
                }
            } else {
                Act::Refuse
            }
        };
        match act {
            Act::Back => self.leave_to_sender(edge, pos),
            Act::Refuse => {
                if let Some(c) = self.capture.get() {
                    c.release(edge, pos);
                }
            }
            Act::Cross(peer, activity) => {
                let Some(input) = self.input().filter(|i| i.is_active(peer)) else {
                    // Remote control is not up yet: stay here.
                    tracing::info!(
                        "shared input: the pointer reached the edge, remote control is not up"
                    );
                    if let Some(s) = lock(&self.state).sending.as_mut() {
                        s.away = false;
                    }
                    if let Some(c) = self.capture.get() {
                        c.release(edge, pos);
                    }
                    return;
                };
                let Some(ctx) = self.ctx.get() else { return };
                let m = WireKvm::from(Msg::Enter(Enter {
                    edge: edge.opposite().to_wire(),
                    pos,
                }));
                if ctx.send(peer, Direction::ToHost, activity, &m).is_err() {
                    self.come_back(Some(pos));
                    return;
                }
                // Put the host's pointer where it comes in.
                let (x, y) = edge.opposite().entry_point(pos);
                let _ = input.pointer_abs(peer, x, y, 0);
                tracing::info!("shared input: the pointer went to the other computer");
                self.notify(|ev| ev.handoff(peer, true));
            }
        }
    }

    fn motion(&self, dx: i32, dy: i32) {
        if let Some((input, peer)) = self.away_target() {
            let _ = input.pointer_move(peer, dx, dy);
        }
    }

    fn button(&self, button: u32, down: bool) {
        if let Some((input, peer)) = self.away_target() {
            if let Some(s) = lock(&self.state).sending.as_mut() {
                if down {
                    s.held_buttons.insert(button);
                } else {
                    s.held_buttons.remove(&button);
                }
            }
            let _ = input.button(peer, button, down);
        }
    }

    fn scroll(&self, dx: i32, dy: i32) {
        if let Some((input, peer)) = self.away_target() {
            let _ = input.scroll(peer, dx, dy);
        }
    }

    fn key(&self, usage: u32, down: bool, modifiers: u32) {
        if let Some((input, peer)) = self.away_target() {
            if let Some(s) = lock(&self.state).sending.as_mut() {
                if down {
                    s.held_keys.insert(usage);
                } else {
                    s.held_keys.remove(&usage);
                }
            }
            let _ = input.key(peer, usage, down, modifiers);
        }
    }

    fn hotkey(&self, hotkey: Hotkey) {
        match hotkey {
            Hotkey::Return => {
                let left = {
                    let st = lock(&self.state);
                    st.sending
                        .as_ref()
                        .filter(|s| s.away)
                        .map(|s| (s.peer, s.activity, s.edge, s.left_at))
                };
                let Some((peer, activity, edge, at)) = left else {
                    return;
                };
                // Tell the host the pointer is gone, so it stops watching its edge.
                if let (Some(a), Some(ctx)) = (activity, self.ctx.get()) {
                    let m = WireKvm::from(Msg::Leave(Leave {
                        edge: edge.opposite().to_wire(),
                        pos: at,
                    }));
                    let _ = ctx.send(peer, Direction::ToHost, a, &m);
                }
                self.come_back(None);
            }
            Hotkey::Lock => {
                let now = {
                    let mut st = lock(&self.state);
                    let Some(s) = st.sending.as_mut() else { return };
                    s.locked = !s.locked;
                    s.locked
                };
                if now {
                    // A locked pointer stays here: bring it back first.
                    let away = lock(&self.state).sending.as_ref().is_some_and(|s| s.away);
                    if away {
                        self.hotkey(Hotkey::Return);
                    }
                }
                self.rearm();
                self.notify(|ev| ev.locked(now));
            }
        }
    }

    fn failed(&self, reason: &str) {
        tracing::info!(reason, "shared input capture ended");
        let peer = lock(&self.state).sending.as_ref().map(|s| s.peer);
        if let Some(p) = peer {
            self.notify(|ev| ev.refused(p, "capture_failed"));
        }
        // Give everything back, on both devices.
        self.end_sending(true);
        let h = lock(&self.state).hosting.take();
        if let Some(h) = h {
            self.notify(|ev| ev.controlled(h.peer, false));
        }
    }
}

impl Shared {
    /// The input service and the host, while the pointer is on the host.
    fn away_target(&self) -> Option<(Arc<Input>, DeviceId)> {
        let peer = lock(&self.state)
            .sending
            .as_ref()
            .filter(|s| s.away)
            .map(|s| s.peer)?;
        Some((self.input()?, peer))
    }

    fn host_message(&self, peer: DeviceId, activity: u64, m: Msg) {
        match m {
            Msg::Enter(mut e) => {
                if !e.sanitize() {
                    return;
                }
                let Some(edge) = Edge::from_wire(e.edge) else {
                    return;
                };
                lock(&self.state).hosting = Some(Hosting {
                    peer,
                    activity,
                    edge,
                    since: Instant::now(),
                });
                // Watch the side the pointer came in at: reaching it again is the way back.
                self.rearm();
                self.notify(|ev| ev.controlled(peer, true));
            }
            Msg::Leave(_) => {
                // The sender took the pointer back (its hotkey).
                let had = lock(&self.state).hosting.take().is_some();
                if had {
                    self.rearm();
                    self.notify(|ev| ev.controlled(peer, false));
                }
            }
            Msg::Ping(p) => {
                if p.id == 0
                    && let Some(c) = self.capture.get()
                {
                    c.prepare();
                }
                if let Some(ctx) = self.ctx.get() {
                    let m = WireKvm::from(Msg::Pong(Pong { id: p.id }));
                    let _ = ctx.send(peer, Direction::ToController, activity, &m);
                }
            }
            Msg::Pong(_) => {}
        }
    }

    fn controller_message(&self, peer: DeviceId, m: Msg) {
        match m {
            Msg::Leave(mut l) => {
                if !l.sanitize() {
                    return;
                }
                let ours = lock(&self.state)
                    .sending
                    .as_ref()
                    .is_some_and(|s| s.peer == peer);
                if ours {
                    // The host's pointer reached the edge it came in at: it goes back to where
                    // the sender left, along the same side.
                    let pos = l.pos;
                    tracing::info!("shared input: the other computer sent the pointer back");
                    self.come_back(Some(pos));
                }
            }
            Msg::Pong(p) => {
                let mut st = lock(&self.state);
                let Some(s) = st.sending.as_mut().filter(|s| s.peer == peer) else {
                    return;
                };
                if let Some(i) = s.pings.iter().position(|(id, _)| *id == p.id) {
                    let (_, at) = s.pings.remove(i).unwrap_or((0, Instant::now()));
                    s.rtts.push_back(at.elapsed().as_secs_f64() * 1000.0);
                    while s.rtts.len() > SAMPLES {
                        s.rtts.pop_front();
                    }
                }
            }
            // Messages that only a host accepts, sent to a sender: never act.
            Msg::Enter(_) | Msg::Ping(_) => {}
        }
    }
}

impl Service for Kvm {
    fn id(&self) -> ServiceId {
        ServiceId::KVM
    }

    fn capability(&self) -> Capability {
        Capability::Kvm
    }

    fn start(&self, ctx: ServiceCtx) {
        let _ = self.shared.ctx.set(ctx);
    }

    fn on_message(&self, _ctx: &ServiceCtx, msg: Message) -> Result<()> {
        // Untrusted: a body that does not decode closes the session.
        let body: WireKvm = prost::Message::decode(msg.body.as_slice())
            .map_err(|_| CoreError::Protocol("bad kvm message".into()))?;
        let Some(m) = body.msg else { return Ok(()) };
        match msg.access {
            Access::Host(grant) => {
                // Watched: the node only lets traffic with an activity through.
                if grant.activity() != 0 {
                    self.shared.host_message(grant.peer(), grant.activity(), m);
                }
            }
            Access::Controller { .. } => self.shared.controller_message(msg.peer, m),
        }
        Ok(())
    }

    fn on_refused(&self, _ctx: &ServiceCtx, peer: DeviceId, _activity: u64, reason: &str) {
        self.shared.give_up(peer, reason);
    }

    fn on_activity_end(&self, _ctx: &ServiceCtx, peer: DeviceId, activity: u64) {
        let ours = lock(&self.shared.state)
            .sending
            .as_ref()
            .is_some_and(|s| s.peer == peer && s.activity == Some(activity));
        if ours {
            // The host stopped it (Stop, Deny, a closed session): no message back.
            self.shared.end_sending(false);
            if let Some(input) = self.shared.input() {
                let _ = input.end(peer);
            }
        }
        let hosted = {
            let mut st = lock(&self.shared.state);
            if st
                .hosting
                .as_ref()
                .is_some_and(|h| h.peer == peer && h.activity == activity)
            {
                st.hosting = None;
                true
            } else {
                false
            }
        };
        if hosted {
            self.shared.rearm();
            self.shared.notify(|ev| ev.controlled(peer, false));
        }
    }

    fn on_peer(&self, ctx: &ServiceCtx, peer: DeviceId, connected: bool) {
        if connected {
            return;
        }
        let activities: Vec<u64> = {
            let st = lock(&self.shared.state);
            st.sending
                .iter()
                .filter(|s| s.peer == peer)
                .filter_map(|s| s.activity)
                .chain(
                    st.hosting
                        .iter()
                        .filter(|h| h.peer == peer)
                        .map(|h| h.activity),
                )
                .collect()
        };
        for a in activities {
            self.on_activity_end(ctx, peer, a);
        }
        // A request that never got an answer.
        let waiting = lock(&self.shared.state)
            .sending
            .as_ref()
            .is_some_and(|s| s.peer == peer && s.activity.is_none());
        if waiting {
            self.shared.give_up(peer, "offline");
        }
    }
}

/// Add this feature's service to a starting node.
pub(crate) fn register(r: &mut Registry, _platform: &str) {
    r.add(Arc::new(Kvm::default()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edges_pair_up_and_survive_the_wire_and_the_settings() {
        for e in [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom] {
            assert_eq!(e.opposite().opposite(), e);
            assert_eq!(Edge::from_wire(e.to_wire()), Some(e));
            assert_eq!(Edge::parse(e.name()), Some(e));
        }
        assert_eq!(Edge::from_wire(4), None);
        assert_eq!(Edge::parse(""), None);
    }

    #[test]
    fn a_pointer_comes_in_on_the_side_it_was_sent_to() {
        assert_eq!(Edge::Left.entry_point(100), (ENTRY_INSET, 100));
        assert_eq!(Edge::Right.entry_point(100), (COORD_MAX - ENTRY_INSET, 100));
        assert_eq!(Edge::Top.entry_point(100), (100, ENTRY_INSET));
        assert_eq!(
            Edge::Bottom.entry_point(u32::MAX),
            (COORD_MAX, COORD_MAX - ENTRY_INSET)
        );
    }

    #[test]
    fn the_95th_percentile() {
        assert_eq!(percentile(&VecDeque::new(), 0.95), None);
        let v: VecDeque<f64> = (1..=100).map(f64::from).collect();
        assert_eq!(percentile(&v, 0.95), Some(96.0));
        let one: VecDeque<f64> = [7.0].into();
        assert_eq!(percentile(&one, 0.95), Some(7.0));
    }
}
