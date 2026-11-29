//! Shared mouse and keyboard end to end between two in-process nodes (design §18.3, R19).
//!
//! Device `a` owns the physical mouse (the sender); device `b` is controlled. Both have a fake
//! capture, and `b` has a fake input sink.

#![allow(clippy::unwrap_used)]

mod harness;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use harness::{Pair, WAIT, holds_for, wait_until};
use urdevice_core::identity::DeviceId;
use urdevice_core::services::Grant;
use urdevice_core::services::input::{
    Input, InputSink, KeyEvent, PermStatus, PointerEvent, button, usage,
};
use urdevice_core::services::kvm::{Edge, Hotkey, Kvm, KvmCapture, KvmCaptureEvents, KvmEvents};
use urdevice_core::{Capability, Mode};

/// A capture that records what the service asked, and lets a test play the OS.
#[derive(Default)]
struct FakeCapture {
    armed: Mutex<Vec<Edge>>,
    events: Mutex<Option<Arc<dyn KvmCaptureEvents>>>,
    released: Mutex<Vec<(Edge, u32)>>,
}

impl FakeCapture {
    fn events(&self) -> Arc<dyn KvmCaptureEvents> {
        self.events.lock().unwrap().clone().unwrap()
    }

    fn armed(&self) -> Vec<Edge> {
        self.armed.lock().unwrap().clone()
    }

    fn released(&self) -> Vec<(Edge, u32)> {
        self.released.lock().unwrap().clone()
    }
}

impl KvmCapture for FakeCapture {
    fn name(&self) -> &'static str {
        "fake"
    }

    fn arm(&self, edges: &[Edge], events: Arc<dyn KvmCaptureEvents>) -> urdevice_core::Result<()> {
        *self.armed.lock().unwrap() = edges.to_vec();
        *self.events.lock().unwrap() = Some(events);
        Ok(())
    }

    fn release(&self, edge: Edge, pos: u32) {
        self.released.lock().unwrap().push((edge, pos));
    }

    fn disarm(&self) {
        self.armed.lock().unwrap().clear();
    }
}

/// What the controlled device was told to do.
#[derive(Clone, Debug, PartialEq)]
enum Did {
    Pointer(PointerEvent),
    Key(u32, bool),
}

#[derive(Default)]
struct FakeSink {
    log: Mutex<Vec<Did>>,
}

impl FakeSink {
    fn log(&self) -> Vec<Did> {
        self.log.lock().unwrap().clone()
    }
}

impl InputSink for FakeSink {
    fn name(&self) -> &'static str {
        "fake"
    }

    fn permission_status(&self) -> PermStatus {
        PermStatus::Ready
    }

    fn pointer(&self, _grant: &Grant, e: &PointerEvent) -> urdevice_core::Result<()> {
        self.log.lock().unwrap().push(Did::Pointer(*e));
        Ok(())
    }

    fn key(&self, _grant: &Grant, e: &KeyEvent) -> urdevice_core::Result<()> {
        self.log.lock().unwrap().push(Did::Key(e.usage, e.down));
        Ok(())
    }

    fn text(&self, _grant: &Grant, _t: &str) -> urdevice_core::Result<()> {
        Ok(())
    }
}

#[derive(Default)]
struct Listener {
    sharing: Mutex<Vec<bool>>,
    handoffs: Mutex<Vec<bool>>,
    controlled: Mutex<Vec<bool>>,
    refused: Mutex<Vec<String>>,
    locked: AtomicBool,
}

impl KvmEvents for Listener {
    fn sharing(&self, _peer: DeviceId, on: bool) {
        self.sharing.lock().unwrap().push(on);
    }
    fn handoff(&self, _peer: DeviceId, away: bool) {
        self.handoffs.lock().unwrap().push(away);
    }
    fn controlled(&self, _peer: DeviceId, on: bool) {
        self.controlled.lock().unwrap().push(on);
    }
    fn refused(&self, _peer: DeviceId, reason: &str) {
        self.refused.lock().unwrap().push(reason.into());
    }
    fn locked(&self, on: bool) {
        self.locked.store(on, Ordering::Relaxed);
    }
}

struct Rig {
    p: Pair,
    cap_a: Arc<FakeCapture>,
    cap_b: Arc<FakeCapture>,
    sink_b: Arc<FakeSink>,
    ev_a: Arc<Listener>,
    ev_b: Arc<Listener>,
}

impl Rig {
    /// `b` allows shared input and remote control, so no prompt is needed.
    fn new() -> Self {
        let p = Pair::new();
        let (kvm_a, kvm_b) = (
            p.a.node.service::<Kvm>().unwrap(),
            p.b.node.service::<Kvm>().unwrap(),
        );
        kvm_a.set_input(p.a.node.service::<Input>().unwrap());
        kvm_b.set_input(p.b.node.service::<Input>().unwrap());
        let (cap_a, cap_b) = (
            Arc::new(FakeCapture::default()),
            Arc::new(FakeCapture::default()),
        );
        kvm_a.set_capture(cap_a.clone());
        kvm_b.set_capture(cap_b.clone());
        let (ev_a, ev_b) = (Arc::new(Listener::default()), Arc::new(Listener::default()));
        kvm_a.set_events(ev_a.clone());
        kvm_b.set_events(ev_b.clone());
        let sink_b = Arc::new(FakeSink::default());
        p.b.node
            .service::<Input>()
            .unwrap()
            .set_sink(sink_b.clone());
        p.b.set(Capability::Kvm, Mode::Allow);
        p.b.set(Capability::Input, Mode::Allow);
        wait_until("a sees allow", WAIT, || {
            p.a.remote_mode(&p.b, Capability::Kvm) == Some(Mode::Allow)
                && p.a.remote_mode(&p.b, Capability::Input) == Some(Mode::Allow)
        });
        kvm_a.set_link(p.b.id(), Some(Edge::Right)).unwrap();
        Self {
            p,
            cap_a,
            cap_b,
            sink_b,
            ev_a,
            ev_b,
        }
    }

    fn kvm_a(&self) -> Arc<Kvm> {
        self.p.a.node.service::<Kvm>().unwrap()
    }

    /// Start sharing and wait until it is ready.
    fn share(&self) {
        // The shared-input approval of a watched capability is an activity, even under Allow.
        self.kvm_a().enable(self.p.b.id()).unwrap();
        wait_until("sharing", WAIT, || {
            self.ev_a.sharing.lock().unwrap().contains(&true)
                && self
                    .p
                    .a
                    .node
                    .service::<Input>()
                    .unwrap()
                    .is_active(self.p.b.id())
        });
    }
}

#[test]
fn crossing_the_edge_hands_over_the_mouse_and_keyboard_and_the_way_back_returns_them() {
    let r = Rig::new();
    r.share();
    assert_eq!(r.cap_a.armed(), [Edge::Right], "the linked edge is watched");

    // The pointer reaches the right edge, a third of the way down.
    r.cap_a.events().activated(Edge::Right, 20_000);
    wait_until("host entered", WAIT, || {
        r.ev_b.controlled.lock().unwrap().contains(&true)
    });
    assert!(r.kvm_a().is_away());
    assert_eq!(r.ev_a.handoffs.lock().unwrap().last(), Some(&true));
    // The host now watches the side the pointer came in at.
    wait_until("host watches its left edge", WAIT, || {
        r.cap_b.armed() == [Edge::Left]
    });
    // The pointer is put where it comes in: the left edge, same height.
    wait_until("entry point", WAIT, || {
        r.sink_b.log().contains(&Did::Pointer(PointerEvent::Abs {
            // A little inside the side (2%), not on it.
            x: 1_310,
            y: 20_000,
            display: 0,
        }))
    });

    // Mouse and keyboard now reach the host.
    let ev = r.cap_a.events();
    ev.motion(5, -3);
    ev.button(button::LEFT, true);
    ev.button(button::LEFT, false);
    ev.key(usage::A, true, 0);
    ev.key(usage::A, false, 0);
    wait_until("events on the host", WAIT, || {
        let log = r.sink_b.log();
        log.contains(&Did::Pointer(PointerEvent::Move { dx: 5, dy: -3 }))
            && log.contains(&Did::Key(usage::A, true))
            && log.contains(&Did::Key(usage::A, false))
    });

    // Reaching the edge it came in at right away does not send it back: it is still settling.
    r.cap_b.events().activated(Edge::Left, 1_000);
    wait_until("host let go of the pointer", WAIT, || {
        r.cap_b.released().contains(&(Edge::Left, 1_000))
    });
    assert!(r.kvm_a().is_away());

    // The host's pointer reaches its left edge: the pointer goes back where it left.
    std::thread::sleep(std::time::Duration::from_millis(500));
    r.cap_b.events().activated(Edge::Left, 31_000);
    wait_until("sender got it back", WAIT, || !r.kvm_a().is_away());
    wait_until("released at the edge", WAIT, || {
        r.cap_a.released().contains(&(Edge::Right, 31_000))
    });
    assert_eq!(r.ev_a.handoffs.lock().unwrap().last(), Some(&false));
    assert!(!r.p.b.node.service::<Kvm>().unwrap().is_controlled());
    // Events after the return go nowhere.
    let before = r.sink_b.log().len();
    ev.motion(40, 40);
    holds_for("nothing forwarded", 400, || r.sink_b.log().len() == before);
}

#[test]
fn the_return_hotkey_gives_the_pointer_back_at_once() {
    let r = Rig::new();
    r.share();
    r.cap_a.events().activated(Edge::Right, 12_345);
    wait_until("away", WAIT, || r.kvm_a().is_away());
    wait_until("host controlled", WAIT, || {
        r.p.b.node.service::<Kvm>().unwrap().is_controlled()
    });
    r.cap_a.events().hotkey(Hotkey::Return);
    assert!(!r.kvm_a().is_away());
    assert!(r.cap_a.released().contains(&(Edge::Right, 12_345)));
    wait_until("host told", WAIT, || {
        !r.p.b.node.service::<Kvm>().unwrap().is_controlled()
    });
    assert!(r.cap_b.armed().is_empty(), "the host stops watching");
}

#[test]
fn what_the_host_still_holds_is_let_go_when_the_pointer_comes_back() {
    let r = Rig::new();
    r.share();
    r.cap_a.events().activated(Edge::Right, 500);
    wait_until("away", WAIT, || r.kvm_a().is_away());
    // Ctrl is down, and so is the left button, when the hotkey returns the pointer.
    r.cap_a.events().key(usage::LEFT_CTRL, true, 0);
    r.cap_a.events().button(button::LEFT, true);
    wait_until("held on the host", WAIT, || {
        r.sink_b.log().contains(&Did::Key(usage::LEFT_CTRL, true))
    });
    r.cap_a.events().hotkey(Hotkey::Return);
    wait_until("let go on the host", WAIT, || {
        let log = r.sink_b.log();
        log.contains(&Did::Key(usage::LEFT_CTRL, false))
            && log.contains(&Did::Pointer(PointerEvent::Button {
                button: button::LEFT,
                down: false,
            }))
    });
}

#[test]
fn a_locked_pointer_does_not_cross() {
    let r = Rig::new();
    r.share();
    r.cap_a.events().hotkey(Hotkey::Lock);
    assert!(r.ev_a.locked.load(Ordering::Relaxed));
    assert!(
        r.cap_a.armed().is_empty(),
        "no edge is watched while locked"
    );
    // An edge hit that still arrives is refused: the pointer stays.
    r.cap_a.events().activated(Edge::Right, 5_000);
    assert!(!r.kvm_a().is_away());
    assert!(r.cap_a.released().contains(&(Edge::Right, 5_000)));
    // Unlock: the edge is watched again.
    r.cap_a.events().hotkey(Hotkey::Lock);
    assert!(!r.ev_a.locked.load(Ordering::Relaxed));
    assert_eq!(r.cap_a.armed(), [Edge::Right]);
}

#[test]
fn another_edge_than_the_linked_one_does_not_cross() {
    let r = Rig::new();
    r.share();
    r.cap_a.events().activated(Edge::Left, 5_000);
    assert!(!r.kvm_a().is_away());
    assert!(r.cap_a.released().contains(&(Edge::Left, 5_000)));
}

#[test]
fn stopping_ends_everything_on_both_devices() {
    let r = Rig::new();
    r.share();
    r.cap_a.events().activated(Edge::Right, 100);
    wait_until("away", WAIT, || r.kvm_a().is_away());
    r.kvm_a().disable();
    assert!(r.kvm_a().sharing_with().is_none());
    assert!(r.cap_a.released().contains(&(Edge::Right, 100)));
    wait_until("host free", WAIT, || {
        !r.p.b.node.service::<Kvm>().unwrap().is_controlled()
    });
    wait_until("remote control ended", WAIT, || {
        !r.p.a.node.service::<Input>().unwrap().is_active(r.p.b.id())
    });
    assert!(r.ev_a.sharing.lock().unwrap().last() == Some(&false));
}

#[test]
fn a_host_that_says_no_is_reported() {
    let r = Rig::new();
    r.p.b.set(Capability::Kvm, Mode::Deny);
    wait_until("a sees deny", WAIT, || {
        r.p.a.remote_mode(&r.p.b, Capability::Kvm) == Some(Mode::Deny)
    });
    r.kvm_a().enable(r.p.b.id()).unwrap();
    wait_until("refused", WAIT, || {
        !r.ev_a.refused.lock().unwrap().is_empty()
    });
    assert!(r.kvm_a().sharing_with().is_none());
}

#[test]
fn sharing_needs_a_place_in_the_layout() {
    let r = Rig::new();
    r.kvm_a().set_link(r.p.b.id(), None).unwrap();
    assert!(r.kvm_a().enable(r.p.b.id()).is_err());
    assert_eq!(r.kvm_a().link(r.p.b.id()), None);
    r.kvm_a().set_link(r.p.b.id(), Some(Edge::Top)).unwrap();
    assert_eq!(r.kvm_a().link(r.p.b.id()), Some(Edge::Top));
}

#[test]
fn the_round_trip_is_measured_while_the_pointer_is_away() {
    let r = Rig::new();
    r.share();
    assert!(r.kvm_a().latency_p95_ms().is_none());
    r.cap_a.events().activated(Edge::Right, 100);
    wait_until("a measurement", 8, || r.kvm_a().latency_p95_ms().is_some());
    assert!(r.kvm_a().latency_p95_ms().unwrap() < 1000.0);
}

#[test]
fn a_phone_does_not_offer_shared_input() {
    let p = Pair::with(
        harness::Dev::new("Laptop"),
        harness::Dev::with("Phone", "android", Vec::new()),
    );
    assert!(
        !p.a.snap().peers[0]
            .remote_permissions
            .iter()
            .any(|r| r.capability == Capability::Kvm)
    );
}
