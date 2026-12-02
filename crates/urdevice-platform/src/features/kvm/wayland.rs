//! Shared mouse capture on Wayland: the `org.freedesktop.portal.InputCapture` portal with libei
//! (spike T10.1, design §18.3).
//!
//! GNOME 45 or newer and KDE Plasma 6.1 or newer implement the portal; the desktop asks the user
//! once per session. The session is opened by the first need (or early, by `prepare`) and then
//! kept until the app quits, so turning sharing off and on does not ask again. The service arms
//! the edges it needs; this back-end puts a pointer
//! barrier on that edge of every screen. When the pointer pushes through one, the compositor
//! hands the mouse and keyboard to this program as libei events (`reis` reads them), until
//! [`KvmCapture::release`] gives them back with a hint where the pointer reappears. Barriers
//! cannot change while the capture is enabled (a portal rule), so a new set of edges disables the
//! session, sets the barriers again, and enables it.
//!
//! The hotkeys are handled here, before anything is forwarded: Ctrl+Alt+G returns control,
//! Ctrl+Alt+L locks the pointer to this screen. They and the keys that make them are not sent on.
//! Keys, positions, and motion are never logged.

use std::collections::HashMap;
use std::os::unix::net::UnixStream;
use std::sync::Arc;

use ashpd::desktop::input_capture::{ActivatedBarrier, Barrier, Capabilities, InputCapture};
use futures_util::StreamExt;
use reis::ei;
use reis::event::{DeviceCapability, EiEvent};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use urdevice_core::Result;
use urdevice_core::services::input::button;
use urdevice_core::services::kvm::{Edge, Hotkey, KvmCapture, KvmCaptureEvents};
use urdevice_proto::features::input::COORD_MAX;

use crate::features::input::keymap;

/// What the thread of the portal is told to do.
enum Cmd {
    Arm(Vec<Edge>, Arc<dyn KvmCaptureEvents>),
    Release(Edge, u32),
    Disarm,
    /// Open the portal session now, so the desktop's question comes before the pointer needs it.
    Prepare,
}

pub(super) struct Wayland {
    tx: UnboundedSender<Cmd>,
}

impl Wayland {
    /// Start the thread. The portal is not asked until the first edge is armed.
    pub(super) fn new() -> Option<Self> {
        let (tx, rx) = unbounded_channel();
        std::thread::Builder::new()
            .name("urdevice-kvm-wayland".into())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                rt.block_on(run(rx));
            })
            .ok()?;
        Some(Self { tx })
    }
}

impl KvmCapture for Wayland {
    fn name(&self) -> &'static str {
        "wayland-portal"
    }

    fn arm(&self, edges: &[Edge], events: Arc<dyn KvmCaptureEvents>) -> Result<()> {
        let _ = self.tx.send(Cmd::Arm(edges.to_vec(), events));
        Ok(())
    }

    fn release(&self, edge: Edge, pos: u32) {
        let _ = self.tx.send(Cmd::Release(edge, pos));
    }

    fn disarm(&self) {
        let _ = self.tx.send(Cmd::Disarm);
    }

    fn prepare(&self) {
        let _ = self.tx.send(Cmd::Prepare);
    }
}

/// The thread's loop: wait for the first reason to open the portal, then keep that one session
/// for as long as it lives. The desktop asks the user once per session, so the session is not
/// closed when the edges go away (it is only disabled): switching the shared mouse off and on,
/// or being controlled again, does not ask again. A session that ended (an error, the compositor)
/// is opened afresh by the next arm.
async fn run(mut rx: UnboundedReceiver<Cmd>) {
    let mut events: Option<Arc<dyn KvmCaptureEvents>> = None;
    loop {
        let edges = loop {
            match rx.recv().await {
                Some(Cmd::Arm(e, ev)) => {
                    events = Some(ev);
                    if !e.is_empty() {
                        break e;
                    }
                }
                Some(Cmd::Prepare) => break Vec::new(),
                Some(_) => {}
                None => return,
            }
        };
        let mut armed = !edges.is_empty();
        if let Err(why) = session(&mut rx, edges, &mut events, &mut armed).await {
            tracing::info!(reason = %why, "wayland input capture ended");
            // Opening the portal early (and answering No) is not a failure of anything armed.
            if armed && let Some(ev) = &events {
                ev.failed(&why);
            }
        }
    }
}

/// A barrier this session set, and where it is.
#[derive(Clone, Copy)]
struct Placed {
    edge: Edge,
    /// The screen it is on: position and size in the portal's coordinates.
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

/// A running capture: the portal handed the mouse and keyboard over.
struct Captured {
    activation_id: Option<u32>,
    placed: Placed,
}

/// Where along `placed`'s side a pointer at `cursor` is, 0 to [`COORD_MAX`].
fn along(placed: &Placed, cursor: (f32, f32)) -> u32 {
    let (off, extent) = match placed.edge {
        Edge::Left | Edge::Right => (cursor.1 - placed.y as f32, placed.h as f32),
        Edge::Top | Edge::Bottom => (cursor.0 - placed.x as f32, placed.w as f32),
    };
    if extent <= 0.0 {
        return COORD_MAX / 2;
    }
    ((off / extent).clamp(0.0, 1.0) * COORD_MAX as f32).round() as u32
}

/// The place a released pointer reappears: just inside `edge` of `placed`, `pos` along it.
fn reappear(placed: &Placed, edge: Edge, pos: u32) -> (f64, f64) {
    let t = f64::from(pos.min(COORD_MAX)) / f64::from(COORD_MAX);
    let (x, y, w, h) = (
        f64::from(placed.x),
        f64::from(placed.y),
        f64::from(placed.w),
        f64::from(placed.h),
    );
    match edge {
        Edge::Left => (x + 2.0, y + t * h),
        Edge::Right => (x + w - 3.0, y + t * h),
        Edge::Top => (x + t * w, y + 2.0),
        Edge::Bottom => (x + t * w, y + h - 3.0),
    }
}

/// One barrier per screen on each wanted edge. A barrier between two screens is denied by the
/// compositor, which is what keeps the pointer free inside a multi-screen desktop.
fn barriers_for(
    regions: &[ashpd::desktop::input_capture::Region],
    edges: &[Edge],
) -> (Vec<Barrier>, HashMap<u32, Placed>) {
    let mut barriers = Vec::new();
    let mut placed = HashMap::new();
    let mut next = 1u32;
    for r in regions {
        let (x, y) = (r.x_offset(), r.y_offset());
        let (w, h) = (r.width() as i32, r.height() as i32);
        for &edge in edges {
            let Some(id) = std::num::NonZeroU32::new(next) else {
                continue;
            };
            let pos = match edge {
                Edge::Left => (x, y, x, y + h - 1),
                Edge::Right => (x + w, y, x + w, y + h - 1),
                Edge::Top => (x, y, x + w - 1, y),
                Edge::Bottom => (x, y + h, x + w - 1, y + h),
            };
            barriers.push(Barrier::new(id, pos));
            placed.insert(next, Placed { edge, x, y, w, h });
            next += 1;
        }
    }
    (barriers, placed)
}

/// The mouse button of an evdev `BTN_*` code.
fn button_of(code: u32) -> Option<u32> {
    match code {
        0x110 => Some(button::LEFT),
        0x111 => Some(button::RIGHT),
        0x112 => Some(button::MIDDLE),
        0x113 => Some(button::BACK),
        0x114 => Some(button::FORWARD),
        _ => None,
    }
}

/// The modifier bit of an evdev key code (`input::modifier`).
fn modifier_of(code: u32) -> u32 {
    use urdevice_core::services::input::modifier;
    match code {
        29 | 97 => modifier::CTRL,
        42 | 54 => modifier::SHIFT,
        56 | 100 => modifier::ALT,
        125 | 126 => modifier::META,
        _ => 0,
    }
}

/// Evdev code of the keys of the hotkeys.
const KEY_G: u32 = 34;
const KEY_L: u32 = 38;

/// What this thread knows about the keyboard while the mouse and keyboard are captured.
#[derive(Default)]
struct Keys {
    /// The `input::modifier` bits held.
    mods: u32,
    /// Hotkey keys whose press was swallowed: their release is too.
    swallowed: Vec<u32>,
    /// Pointer motion that did not make a whole pixel yet.
    rest: (f32, f32),
}

impl Keys {
    /// Handle a key. Returns the hotkey it makes, or `None` and what to forward.
    fn key(&mut self, code: u32, down: bool) -> (Option<Hotkey>, Option<(u32, bool)>) {
        let bit = modifier_of(code);
        if bit != 0 {
            if down {
                self.mods |= bit;
            } else {
                self.mods &= !bit;
            }
        }
        use urdevice_core::services::input::modifier;
        let combo =
            self.mods & (modifier::CTRL | modifier::ALT) == (modifier::CTRL | modifier::ALT);
        if down && combo && (code == KEY_G || code == KEY_L) {
            self.swallowed.push(code);
            let hot = if code == KEY_G {
                Hotkey::Return
            } else {
                Hotkey::Lock
            };
            return (Some(hot), None);
        }
        if !down && let Some(i) = self.swallowed.iter().position(|c| *c == code) {
            self.swallowed.remove(i);
            return (None, None);
        }
        let usage = u16::try_from(code).ok().and_then(keymap::usage_from_evdev);
        (None, usage.map(|u| (u, down)))
    }

    /// Whole pixels of `dx`, `dy`, keeping the rest for the next motion.
    fn motion(&mut self, dx: f32, dy: f32) -> (i32, i32) {
        self.rest.0 += dx;
        self.rest.1 += dy;
        let (ix, iy) = (self.rest.0.trunc(), self.rest.1.trunc());
        self.rest.0 -= ix;
        self.rest.1 -= iy;
        (ix as i32, iy as i32)
    }
}

/// One portal session. It starts with `edges` (none when only opened early) and then follows
/// the arms: the barriers change, or the session is disabled when no edge is wanted. It ends only
/// when the thread's channel closes or something fails.
async fn session(
    rx: &mut UnboundedReceiver<Cmd>,
    mut edges: Vec<Edge>,
    events: &mut Option<Arc<dyn KvmCaptureEvents>>,
    armed: &mut bool,
) -> std::result::Result<(), String> {
    let why = |e: ashpd::Error| e.to_string();
    let ic = InputCapture::new().await.map_err(why)?;
    tracing::info!("wayland input capture: asking the desktop for a session");
    let (session, _caps) = ic
        .create_session(None, Capabilities::Keyboard | Capabilities::Pointer)
        .await
        .map_err(why)?;
    tracing::info!("wayland input capture: session open");
    let eis = ic.connect_to_eis(&session).await.map_err(why)?;
    let context = ei::Context::new(UnixStream::from(eis)).map_err(|e| e.to_string())?;
    let (_connection, mut eis_events) = context
        .handshake_tokio("urdevice", ei::handshake::ContextType::Receiver)
        .await
        .map_err(|e| e.to_string())?;

    let mut activated = ic.receive_activated().await.map_err(why)?;
    let mut disabled = ic.receive_disabled().await.map_err(why)?;
    let mut zones_changed = ic.receive_zones_changed().await.map_err(why)?;

    let mut placed: HashMap<u32, Placed> = HashMap::new();
    let mut barrier_edges: Vec<Edge> = Vec::new();
    let mut captured: Option<Captured> = None;
    let mut keys = Keys::default();
    let mut dirty = !edges.is_empty();
    // When this thread last disabled the session itself: its `Disabled` signal is not a failure.
    let mut own_disable: Option<std::time::Instant> = None;
    let mut enabled = false;

    loop {
        if dirty {
            dirty = false;
            // New barriers need a disabled session (the portal's rule).
            if enabled {
                let _ = ic.disable(&session).await;
                own_disable = Some(std::time::Instant::now());
                enabled = false;
            }
            barrier_edges.clear();
            placed.clear();
            if !edges.is_empty() {
                let zones = ic
                    .zones(&session)
                    .await
                    .map_err(why)?
                    .response()
                    .map_err(|e| e.to_string())?;
                let (barriers, map) = barriers_for(zones.regions(), &edges);
                let resp = ic
                    .set_pointer_barriers(&session, &barriers, zones.zone_set())
                    .await
                    .map_err(why)?
                    .response()
                    .map_err(|e| e.to_string())?;
                let failed: Vec<u32> = resp.failed_barriers().iter().map(|b| b.get()).collect();
                placed = map
                    .into_iter()
                    .filter(|(id, _)| !failed.contains(id))
                    .collect();
                tracing::info!(
                    screens = zones.regions().len(),
                    barriers = barriers.len(),
                    refused = failed.len(),
                    "wayland input capture: barriers set"
                );
                if placed.is_empty() {
                    return Err("no_barrier".into());
                }
                ic.enable(&session).await.map_err(why)?;
                enabled = true;
                barrier_edges.clone_from(&edges);
                tracing::info!("wayland input capture: watching the edge");
            }
        }

        tokio::select! {
            cmd = rx.recv() => match cmd {
                None => {
                    let _ = ic.disable(&session).await;
                    let _ = session.close().await;
                    return Ok(());
                }
                Some(Cmd::Prepare) => {}
                Some(Cmd::Arm(e, ev)) => {
                    *events = Some(ev);
                    *armed = !e.is_empty();
                    if e.is_empty()
                        && let Some(c) = captured.take()
                    {
                        let at = reappear(&c.placed, c.placed.edge, COORD_MAX / 2);
                        let _ = ic.release(&session, c.activation_id, Some(at)).await;
                    }
                    if e != barrier_edges {
                        edges = e;
                        dirty = true;
                    }
                }
                Some(Cmd::Disarm) => {
                    *armed = false;
                    if let Some(c) = captured.take() {
                        let at = reappear(&c.placed, c.placed.edge, COORD_MAX / 2);
                        let _ = ic.release(&session, c.activation_id, Some(at)).await;
                    }
                    if !barrier_edges.is_empty() {
                        edges.clear();
                        dirty = true;
                    }
                }
                Some(Cmd::Release(edge, pos)) => {
                    if let Some(c) = captured.take() {
                        let at = reappear(&c.placed, edge, pos);
                        let _ = ic.release(&session, c.activation_id, Some(at)).await;
                        keys = Keys::default();
                        tracing::info!("wayland input capture: pointer given back");
                    }
                }
            },
            Some(a) = activated.next() => {
                let barrier = match a.barrier_id() {
                    Some(ActivatedBarrier::Barrier(id)) => placed.get(&id.get()).copied(),
                    _ => None,
                };
                // Without a known barrier the first placed one stands in: a wrong edge is
                // refused by the service and the pointer comes straight back.
                let Some(p) = barrier.or_else(|| placed.values().next().copied()) else { continue };
                let cursor = a.cursor_position().unwrap_or((p.x as f32, p.y as f32));
                captured = Some(Captured { activation_id: a.activation_id(), placed: p });
                keys = Keys::default();
                tracing::info!(edge = ?p.edge, "wayland input capture: pointer reached the edge");
                if let Some(ev) = events.as_ref() {
                    ev.activated(p.edge, along(&p, cursor));
                }
            }
            Some(_) = disabled.next() => {
                let ours = own_disable.is_some_and(|t| t.elapsed() < std::time::Duration::from_millis(500));
                if !ours {
                    return Err("disabled".into());
                }
            }
            Some(_) = zones_changed.next() => dirty = !edges.is_empty(),
            Some(ev) = eis_events.next() => {
                let ev = ev.map_err(|e| e.to_string())?;
                match ev {
                    EiEvent::SeatAdded(s) => {
                        s.seat.bind_capabilities(&[
                            DeviceCapability::Pointer,
                            DeviceCapability::PointerAbsolute,
                            DeviceCapability::Keyboard,
                            DeviceCapability::Scroll,
                            DeviceCapability::Button,
                        ]);
                        context.flush().map_err(|e| e.to_string())?;
                    }
                    EiEvent::Disconnected(_) => return Err("disconnected".into()),
                    _ if captured.is_none() => {}
                    ev => {
                        let Some(events) = events.as_ref() else { continue };
                        match ev {
                            EiEvent::PointerMotion(m) => {
                                let (dx, dy) = keys.motion(m.dx, m.dy);
                                if dx != 0 || dy != 0 {
                                    events.motion(dx, dy);
                                }
                            }
                            EiEvent::Button(b) => {
                                if let Some(btn) = button_of(b.button) {
                                    events.button(btn, b.state == ei::button::ButtonState::Press);
                                }
                            }
                            EiEvent::ScrollDiscrete(s) => events.scroll(s.discrete_dx, s.discrete_dy),
                            EiEvent::KeyboardKey(k) => {
                                let down = k.state == ei::keyboard::KeyState::Press;
                                match keys.key(k.key, down) {
                                    (Some(hot), _) => events.hotkey(hot),
                                    (None, Some((usage, down))) => events.key(usage, down, 0),
                                    (None, None) => {}
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(edge: Edge) -> Placed {
        Placed {
            edge,
            x: 100,
            y: 50,
            w: 1000,
            h: 500,
        }
    }

    #[test]
    fn the_position_along_a_side_is_a_share_of_it() {
        // Right side: how far down. 300 of 500 below the top of the screen.
        assert_eq!(
            along(&screen(Edge::Right), (1100.0, 350.0)),
            COORD_MAX * 3 / 5
        );
        // Top: how far across. 100 of 1000.
        let p = along(&screen(Edge::Top), (200.0, 50.0));
        assert!((p as i64 - i64::from(COORD_MAX) / 10).abs() <= 1);
        // Outside the side is clamped.
        assert_eq!(along(&screen(Edge::Left), (0.0, -500.0)), 0);
        assert_eq!(along(&screen(Edge::Left), (0.0, 5000.0)), COORD_MAX);
    }

    #[test]
    fn a_released_pointer_reappears_just_inside_the_side() {
        let p = screen(Edge::Right);
        let (x, y) = reappear(&p, Edge::Right, COORD_MAX / 2);
        assert!((x - 1097.0).abs() < 1e-6);
        assert!((y - 300.0).abs() < 1.0);
        let (x, _) = reappear(&p, Edge::Left, 0);
        assert!((x - 102.0).abs() < 1e-6);
    }

    #[test]
    fn the_hotkeys_are_swallowed_and_other_keys_pass() {
        let mut k = Keys::default();
        // Ctrl and Alt go through (the host must see them), the combo does not.
        assert!(matches!(k.key(29, true), (None, Some((_, true)))));
        assert!(matches!(k.key(56, true), (None, Some((_, true)))));
        assert_eq!(k.key(KEY_G, true), (Some(Hotkey::Return), None));
        assert_eq!(k.key(KEY_G, false), (None, None));
        assert_eq!(k.key(KEY_L, true), (Some(Hotkey::Lock), None));
        assert_eq!(k.key(KEY_L, false), (None, None));
        // G alone is just a key.
        k.key(29, false);
        k.key(56, false);
        assert!(matches!(k.key(KEY_G, true), (None, Some((_, true)))));
    }

    #[test]
    fn motion_keeps_the_part_of_a_pixel() {
        let mut k = Keys::default();
        assert_eq!(k.motion(0.6, 0.0), (0, 0));
        assert_eq!(k.motion(0.6, 0.0), (1, 0));
        assert_eq!(k.motion(-2.5, 1.0), (-2, 1));
    }

    #[test]
    fn mouse_buttons_map() {
        assert_eq!(button_of(0x110), Some(button::LEFT));
        assert_eq!(button_of(0x114), Some(button::FORWARD));
        assert_eq!(button_of(0x200), None);
    }
}
