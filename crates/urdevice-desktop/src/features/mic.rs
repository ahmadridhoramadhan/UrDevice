//! Phone as microphone (#28, T11.5): the desktop side.
//!
//! The microphone tile is a switch. Turning it on asks the phone for an activity (the phone's
//! user answers Always Ask), opens a virtual microphone ("UrDevice Microphone", a PipeWire source
//! on Linux, `urdevice_platform::features::webcam::mic`), and plays what the phone records into
//! it, so a call app can pick it. Turning it off, or any end of the activity, removes the
//! microphone. The gear opens the settings window: how much louder the sound plays (a phone
//! microphone is made for a voice close to it) and a level bar. Where the OS has no virtual
//! microphone yet (Windows, macOS) the switch says so and stays off (R17.4).
//!
//! Audio is never stored or logged.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use slint::{ComponentHandle, SharedString, Timer, TimerMode};
use urdevice_core::Capability;
use urdevice_core::identity::DeviceId;
use urdevice_core::node::PeerView;
use urdevice_core::services::mic::{Mic as MicService, MicEvents};
use urdevice_platform::features::webcam::mic::{
    VirtualMic, VirtualMicError, apply_gain, open_virtual_mic,
};

use super::{Feature, FeatureCtx, TileSpec};
use crate::ui::{Labels, MainWindow, MicWindow};

pub(crate) struct Mic;

/// The `Labels.mic-note` kinds (`ui/labels.slint`).
mod note {
    pub const FAILED: i32 = 0;
    pub const NOT_AVAILABLE: i32 = 20;
    pub const NOT_INSTALLED: i32 = 21;
    pub const VIRTUAL_FAILED: i32 = 22;
    /// The Windows cable (VB-Audio) is missing: its own text, with the steps.
    pub const NOT_INSTALLED_WINDOWS: i32 = 23;
}

/// The note for a reason the core or the phone gave.
fn note_for(reason: &str) -> i32 {
    match reason {
        "declined" => 1,
        "denied" => 2,
        "offline" => 3,
        "unsupported" | "no_host" => 4,
        "consent_declined" => 5,
        "timeout" => 8,
        _ => note::FAILED,
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// What the UI thread knows about the one microphone session.
#[derive(Default)]
struct Session {
    peer: Option<DeviceId>,
    activity: Option<u64>,
    /// The switch is on: asked, or listening.
    on: bool,
}

/// What the core thread that delivers chunks and the UI thread share.
struct Shared {
    /// The boost in percent.
    gain: AtomicU32,
    /// The settings window is open: the level is sent to it.
    show: AtomicBool,
    /// When the level was last sent.
    level_at: Mutex<std::time::Instant>,
}

thread_local! {
    static SESSION: RefCell<Session> = RefCell::new(Session::default());
    static SVC: RefCell<Option<Arc<MicService>>> = const { RefCell::new(None) };
    static WINDOW: RefCell<Option<slint::Weak<MainWindow>>> = const { RefCell::new(None) };
    static WIN: RefCell<Option<MicWindow>> = const { RefCell::new(None) };
    static SHARED: RefCell<Option<Arc<Shared>>> = const { RefCell::new(None) };
    static TOAST: Timer = Timer::default();
}

fn service() -> Option<Arc<MicService>> {
    SVC.with(|s| s.borrow().clone())
}

/// Show a line about the microphone for a few seconds, in the toast of the main window.
fn say(kind: i32) {
    let Some(w) = WINDOW.with(|w| w.borrow().as_ref().and_then(slint::Weak::upgrade)) else {
        return;
    };
    w.set_toast(w.global::<Labels>().invoke_mic_note(kind));
    let weak = w.as_weak();
    TOAST.with(|t| {
        t.start(TimerMode::SingleShot, Duration::from_secs(6), move || {
            if let Some(w) = weak.upgrade() {
                w.set_toast(SharedString::new());
            }
        });
    });
}

/// The microphone this computer plays into, shared with the core thread that delivers chunks.
type Out = Arc<Mutex<Option<Box<dyn VirtualMic>>>>;

struct Events {
    shared: Arc<Shared>,
    out: Out,
    /// When the numbers were last written to the log, and the chunks that came since.
    stats: Mutex<(std::time::Instant, u64)>,
}

fn on_ui(f: impl FnOnce() + Send + 'static) {
    let _ = slint::invoke_from_event_loop(f);
}

/// The session is over: the switch goes off and the microphone goes away.
fn finish(out: &Out, note: Option<i32>) {
    *lock(out) = None;
    SESSION.with(|s| *s.borrow_mut() = Session::default());
    if let Some(n) = note {
        say(n);
    }
}

impl MicEvents for Events {
    fn opened(&self, peer: DeviceId, activity: u64) {
        on_ui(move || {
            SESSION.with(|s| {
                let mut s = s.borrow_mut();
                if s.peer == Some(peer) {
                    s.activity = Some(activity);
                }
            });
        });
    }

    fn stream_started(&self, peer: DeviceId, activity: u64) {
        // A new stream: a fresh virtual microphone, so no old audio plays.
        match open_virtual_mic() {
            Ok(m) => *lock(&self.out) = Some(m),
            Err(e) => {
                let kind = match e {
                    VirtualMicError::NotAvailable => note::NOT_AVAILABLE,
                    VirtualMicError::NotInstalled if cfg!(windows) => note::NOT_INSTALLED_WINDOWS,
                    VirtualMicError::NotInstalled => note::NOT_INSTALLED,
                    VirtualMicError::Failed(_) => note::VIRTUAL_FAILED,
                };
                tracing::info!(error = %e, "no virtual microphone");
                let out = self.out.clone();
                on_ui(move || {
                    if let Some(svc) = service() {
                        svc.stop(peer, activity);
                    }
                    finish(&out, Some(kind));
                });
            }
        }
    }

    fn chunk(&self, _peer: DeviceId, _activity: u64, pcm: Vec<u8>) {
        // Numbers for the log, every few seconds: how many chunks came, never what they hold.
        {
            let mut s = lock(&self.stats);
            s.1 += 1;
            if s.0.elapsed() >= Duration::from_secs(3) {
                tracing::info!(
                    received = s.1,
                    secs = s.0.elapsed().as_secs_f32(),
                    "microphone"
                );
                *s = (std::time::Instant::now(), 0);
            }
        }
        let mut pcm = pcm;
        let peak = apply_gain(&mut pcm, self.shared.gain.load(Ordering::Relaxed));
        if self.shared.show.load(Ordering::Relaxed) {
            let mut at = lock(&self.shared.level_at);
            if at.elapsed() >= Duration::from_millis(100) {
                *at = std::time::Instant::now();
                let level = f32::from(peak) / 32767.0;
                on_ui(move || {
                    WIN.with(|w| {
                        if let Some(w) = w.borrow().as_ref() {
                            w.set_level(level);
                        }
                    });
                });
            }
        }
        let mut out = lock(&self.out);
        if out.as_mut().is_some_and(|m| m.write(&pcm).is_err()) {
            // The player died: drop it; the next stream opens a new one.
            *out = None;
        }
    }

    fn error(&self, peer: DeviceId, _activity: u64, reason: &str) {
        let kind = note_for(reason);
        let out = self.out.clone();
        on_ui(move || {
            if SESSION.with(|s| s.borrow().peer) == Some(peer) {
                finish(&out, Some(kind));
            }
        });
    }

    fn ended(&self, peer: DeviceId, _activity: u64) {
        let out = self.out.clone();
        on_ui(move || {
            if SESSION.with(|s| s.borrow().peer) == Some(peer) {
                finish(&out, None);
            }
        });
    }
}

thread_local! {
    static OUT: RefCell<Option<Out>> = const { RefCell::new(None) };
}

impl Feature for Mic {
    fn id(&self) -> &'static str {
        "mic"
    }

    fn tiles(&self) -> &'static [TileSpec] {
        &[TileSpec {
            cap: Capability::Mic,
            key: "mic.v1",
        }]
    }

    fn start(&self, ctx: &FeatureCtx) {
        let Some(svc) = ctx.node.service::<MicService>() else {
            return;
        };
        // This computer's own microphone, for other devices (Linux and Windows).
        if let Some(host) = urdevice_platform::features::webcam::mic_host::host() {
            svc.host.set(host);
        }
        let out: Out = Arc::default();
        let shared = Arc::new(Shared {
            gain: AtomicU32::new(svc.gain_percent()),
            show: AtomicBool::new(false),
            level_at: Mutex::new(std::time::Instant::now()),
        });
        SHARED.with(|s| *s.borrow_mut() = Some(shared.clone()));
        svc.events.set(Arc::new(Events {
            shared,
            out: out.clone(),
            stats: Mutex::new((std::time::Instant::now(), 0)),
        }));
        SVC.with(|s| *s.borrow_mut() = Some(svc));
        OUT.with(|o| *o.borrow_mut() = Some(out));
        WINDOW.with(|w| *w.borrow_mut() = Some(ctx.window.clone()));
    }

    // The tile is a switch, and its gear opens the settings window.
    fn panel(&self) -> bool {
        true
    }

    fn open(&self, _ctx: &FeatureCtx, peer: &PeerView, _tile: &str) {
        open_settings(&peer.name);
    }

    // The tile is a switch: on while this computer listens to the phone. There is no page.
    fn switch(&self, _ctx: &FeatureCtx, peer: &str) -> Option<bool> {
        let id = DeviceId::from_hex(peer);
        Some(SESSION.with(|s| {
            let s = s.borrow();
            s.on && s.peer == id
        }))
    }

    fn set_switch(&self, _ctx: &FeatureCtx, peer: &str, on: bool) {
        let (Some(id), Some(svc)) = (DeviceId::from_hex(peer), service()) else {
            return;
        };
        let out = OUT.with(|o| o.borrow().clone());
        if !on {
            let (p, a) = SESSION.with(|s| {
                let s = s.borrow();
                (s.peer, s.activity)
            });
            if let (Some(p), Some(a)) = (p, a) {
                svc.stop(p, a);
            }
            if let Some(out) = out {
                finish(&out, None);
            }
            return;
        }
        // One phone at a time: another phone's session ends first.
        let (p, a) = SESSION.with(|s| {
            let s = s.borrow();
            (s.peer, s.activity)
        });
        if let (Some(p), Some(a)) = (p, a)
            && p != id
        {
            svc.stop(p, a);
        }
        SESSION.with(|s| {
            *s.borrow_mut() = Session {
                peer: Some(id),
                activity: None,
                on: true,
            };
        });
        if svc.request_listen(id).is_err()
            && let Some(out) = out
        {
            finish(&out, Some(note::FAILED));
        }
    }
}

/// Show the window of the settings, for the phone called `name`.
fn open_settings(name: &str) {
    let (Some(svc), Some(shared)) = (service(), SHARED.with(|s| s.borrow().clone())) else {
        return;
    };
    let fresh = WIN.with(|w| {
        let mut w = w.borrow_mut();
        if w.is_some() {
            return false;
        }
        let Ok(win) = MicWindow::new() else {
            tracing::warn!("the microphone window could not be created");
            return false;
        };
        let closing = shared.clone();
        let (svc, shared) = (svc.clone(), shared.clone());
        win.on_set_boost(move |b| {
            let percent = u32::try_from(b).unwrap_or(100);
            let _ = svc.set_gain_percent(percent);
            let now = svc.gain_percent();
            shared.gain.store(now, Ordering::Relaxed);
            WIN.with(|w| {
                if let Some(w) = w.borrow().as_ref() {
                    w.set_boost(i32::try_from(now).unwrap_or(100));
                }
            });
        });
        win.window().on_close_requested(move || {
            // Closing only hides the window: the microphone and its boost stay.
            closing.show.store(false, Ordering::Relaxed);
            slint::CloseRequestResponse::HideWindow
        });
        *w = Some(win);
        true
    });
    let _ = fresh;
    WIN.with(|w| {
        if let Some(w) = w.borrow().as_ref() {
            w.set_device_name(name.into());
            w.set_boost(i32::try_from(svc.gain_percent()).unwrap_or(200));
            w.set_on(SESSION.with(|s| s.borrow().on));
            w.set_level(0.0);
            let _ = w.show();
        }
    });
    shared.show.store(true, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasons_map_to_notes() {
        assert_eq!(note_for("declined"), 1);
        assert_eq!(note_for("consent_declined"), 5);
        assert_eq!(note_for("what"), note::FAILED);
    }
}
