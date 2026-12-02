//! Shared mouse and keyboard across desktops (#30, R19): the desktop side.
//!
//! The tile is a switch: on starts sharing this computer's mouse and keyboard with the other
//! desktop (`urdevice_core::services::kvm`), off ends it. The gear opens the layout editor
//! (`LayoutWindow` in `ui/features/kvm.slint`): which side of this screen the other screen sits
//! on. The platform capture (`urdevice_platform::features::kvm`) watches that edge. The clipboard
//! follows the pointer through clipboard sharing (R7, R19.5): when it is on, what is copied on one
//! desktop is on the other.
//!
//! Keys and positions are never logged.

use std::cell::RefCell;
use std::sync::Arc;
use std::time::Duration;

use slint::{ComponentHandle, SharedString, Timer, TimerMode};
use urdevice_core::Capability;
use urdevice_core::identity::DeviceId;
use urdevice_core::node::PeerView;
use urdevice_core::services::kvm::{Edge, Kvm as KvmService, KvmEvents};
use urdevice_platform::features::kvm as platform;

use super::{Feature, FeatureCtx, TileSpec};
use crate::ui::{Labels, LayoutWindow, MainWindow};

pub(crate) struct Kvm;

/// The `Labels.kvm-note` kinds (`ui/labels.slint`).
mod note {
    pub const FAILED: i32 = 0;
    pub const NO_LAYOUT: i32 = 10;
    pub const NO_CAPTURE: i32 = 11;
}

/// The note for a reason the core or the other desktop gave.
fn note_for(reason: &str) -> i32 {
    match reason {
        "declined" => 1,
        "denied" => 2,
        "offline" => 3,
        "unsupported" | "no_host" => 4,
        "timeout" => 8,
        _ => note::FAILED,
    }
}

thread_local! {
    static SVC: RefCell<Option<Arc<KvmService>>> = const { RefCell::new(None) };
    static MAIN: RefCell<Option<slint::Weak<MainWindow>>> = const { RefCell::new(None) };
    static WIN: RefCell<Option<LayoutWindow>> = const { RefCell::new(None) };
    static PEER: RefCell<Option<(DeviceId, String)>> = const { RefCell::new(None) };
    static TOAST: Timer = Timer::default();
    static TICK: Timer = Timer::default();
}

fn service() -> Option<Arc<KvmService>> {
    SVC.with(|s| s.borrow().clone())
}

/// Show a line about the shared mouse for a few seconds, in the toast of the main window.
fn say(kind: i32) {
    let Some(w) = MAIN.with(|w| w.borrow().as_ref().and_then(slint::Weak::upgrade)) else {
        return;
    };
    w.set_toast(w.global::<Labels>().invoke_kvm_note(kind));
    let weak = w.as_weak();
    TOAST.with(|t| {
        t.start(TimerMode::SingleShot, Duration::from_secs(6), move || {
            if let Some(w) = weak.upgrade() {
                w.set_toast(SharedString::new());
            }
        });
    });
}

fn on_ui(f: impl FnOnce() + Send + 'static) {
    let _ = slint::invoke_from_event_loop(f);
}

struct Events;

impl KvmEvents for Events {
    fn sharing(&self, _peer: DeviceId, _on: bool) {
        on_ui(sync_window);
    }

    fn refused(&self, _peer: DeviceId, reason: &str) {
        let kind = if reason == "capture_failed" {
            note::NO_CAPTURE
        } else {
            note_for(reason)
        };
        on_ui(move || say(kind));
    }

    fn locked(&self, _on: bool) {
        on_ui(sync_window);
    }
}

fn edge_to_int(e: Option<Edge>) -> i32 {
    e.map_or(-1, |e| i32::try_from(e.to_wire()).unwrap_or(-1))
}

/// Write what the window shows from the service.
fn sync_window() {
    let (Some(svc), Some((peer, name))) = (service(), PEER.with(|p| p.borrow().clone())) else {
        return;
    };
    WIN.with(|w| {
        let w = w.borrow();
        let Some(w) = w.as_ref() else { return };
        w.set_peer_name(name.as_str().into());
        w.set_edge(edge_to_int(svc.link(peer)));
        w.set_sharing(svc.sharing_with() == Some(peer));
        w.set_backend(svc.capture_name().unwrap_or("").into());
        w.set_locked(svc.is_locked());
        w.set_latency_ms(
            svc.latency_p95_ms()
                .map_or(-1, |ms| ms.round().clamp(0.0, 9999.0) as i32),
        );
    });
}

fn open_layout(peer: DeviceId, name: &str) {
    PEER.with(|p| *p.borrow_mut() = Some((peer, name.to_owned())));
    WIN.with(|w| {
        let mut w = w.borrow_mut();
        if w.is_none() {
            let Ok(win) = LayoutWindow::new() else {
                tracing::warn!("the layout window could not be created");
                return;
            };
            win.on_set_edge(|edge| {
                let (Some(svc), Some((peer, _))) = (service(), PEER.with(|p| p.borrow().clone()))
                else {
                    return;
                };
                let edge = u32::try_from(edge).ok().and_then(Edge::from_wire);
                let _ = svc.set_link(peer, edge);
                // The edge the capture watches changed: start again, the next switch-on asks.
                if svc.sharing_with() == Some(peer) {
                    svc.disable();
                }
                sync_window();
            });
            win.window().on_close_requested(|| {
                TICK.with(Timer::stop);
                slint::CloseRequestResponse::HideWindow
            });
            *w = Some(win);
        }
    });
    sync_window();
    WIN.with(|w| {
        if let Some(w) = w.borrow().as_ref() {
            let _ = w.show();
        }
    });
    // The delay changes while the window is open.
    TICK.with(|t| t.start(TimerMode::Repeated, Duration::from_millis(500), sync_window));
}

impl Feature for Kvm {
    fn id(&self) -> &'static str {
        "kvm"
    }

    fn tiles(&self) -> &'static [TileSpec] {
        &[TileSpec {
            cap: Capability::Kvm,
            key: "kvm.v1",
        }]
    }

    // The tile is a switch, and its gear opens the layout editor.
    fn panel(&self) -> bool {
        true
    }

    fn start(&self, ctx: &FeatureCtx) {
        let Some(kvm) = ctx.node.service::<KvmService>() else {
            return;
        };
        if let Some(input) = ctx.node.service::<urdevice_core::services::input::Input>() {
            kvm.set_input(input);
        }
        if let Some(capture) = platform::capture() {
            kvm.set_capture(capture);
        }
        kvm.set_events(Arc::new(Events));
        SVC.with(|s| *s.borrow_mut() = Some(kvm));
        MAIN.with(|m| *m.borrow_mut() = Some(ctx.window.clone()));
    }

    fn switch(&self, _ctx: &FeatureCtx, peer: &str) -> Option<bool> {
        let id = DeviceId::from_hex(peer)?;
        Some(service().is_some_and(|s| s.sharing_with() == Some(id)))
    }

    fn set_switch(&self, ctx: &FeatureCtx, peer: &str, on: bool) {
        let (Some(id), Some(svc)) = (DeviceId::from_hex(peer), service()) else {
            return;
        };
        if !on {
            svc.disable();
            return;
        }
        let name = ctx
            .node
            .snapshot()
            .peers
            .iter()
            .find(|p| p.id == peer)
            .map_or_else(String::new, |p| p.name.clone());
        if svc.capture_name().is_none() {
            // Nothing can capture the mouse here: the window says why.
            say(note::NO_CAPTURE);
            open_layout(id, &name);
            return;
        }
        if svc.link(id).is_none() {
            // The layout comes first: open the editor.
            say(note::NO_LAYOUT);
            open_layout(id, &name);
            return;
        }
        // One desktop at a time: another one's sharing ends first.
        if svc.sharing_with().is_some_and(|p| p != id) {
            svc.disable();
        }
        if let Err(e) = svc.enable(id) {
            tracing::info!(error = %e, "shared mouse did not start");
            say(note::FAILED);
        }
        sync_window();
    }

    fn open(&self, _ctx: &FeatureCtx, peer: &PeerView, _tile: &str) {
        if let Some(id) = DeviceId::from_hex(&peer.id) {
            open_layout(id, &peer.name);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasons_map_to_notes() {
        assert_eq!(note_for("declined"), 1);
        assert_eq!(note_for("timeout"), 8);
        assert_eq!(note_for("odd"), note::FAILED);
        assert_eq!(edge_to_int(Some(Edge::Right)), 1);
        assert_eq!(edge_to_int(None), -1);
    }
}
