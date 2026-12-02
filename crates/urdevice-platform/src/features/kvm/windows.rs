//! Shared mouse capture on Windows: low-level input hooks (design §18.3, R19.3).
//!
//! `WH_MOUSE_LL` and `WH_KEYBOARD_LL` run on a thread with a message loop. While no edge is armed
//! they pass everything on. With edges armed, the mouse hook watches the pointer: when it reaches
//! an armed edge of the virtual screen (all screens together), the capture starts. The real pointer
//! is then parked at the middle of the screen and every mouse and keyboard event is swallowed;
//! the mouse hook reports each movement as the distance from the middle, and puts the pointer back
//! there. [`KvmCapture::release`] ends the capture and puts the pointer just inside the edge it
//! comes back at. Injected moves count too, because a controlled desktop sees its own pointer
//! reach the edge that way.
//!
//! The hotkeys are handled in the hooks, before anything is forwarded: Ctrl+Alt+G returns control,
//! Ctrl+Alt+L locks the pointer to this screen. Windows does not let a hook see input aimed at an
//! elevated window unless UrDevice runs elevated too. Keys, positions, and motion are never logged.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use urdevice_core::Result;
use urdevice_core::services::input::{button, modifier};
use urdevice_core::services::kvm::{Edge, Hotkey, KvmCapture, KvmCaptureEvents};
use urdevice_proto::features::input::COORD_MAX;
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateCursor, DispatchMessageW, GetMessageW, GetSystemMetrics, KBDLLHOOKSTRUCT,
    MSG, MSLLHOOKSTRUCT, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN, SPI_SETCURSORS, SYSTEM_CURSOR_ID, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    SetCursorPos, SetSystemCursor, SetWindowsHookExW, SystemParametersInfoW, TranslateMessage,
    WH_KEYBOARD_LL, WH_MOUSE_LL,
};

use crate::features::input::keymap;

const WM_MOUSEMOVE: u32 = 0x0200;
const WM_LBUTTONDOWN: u32 = 0x0201;
const WM_LBUTTONUP: u32 = 0x0202;
const WM_RBUTTONDOWN: u32 = 0x0204;
const WM_RBUTTONUP: u32 = 0x0205;
const WM_MBUTTONDOWN: u32 = 0x0207;
const WM_MBUTTONUP: u32 = 0x0208;
const WM_MOUSEWHEEL: u32 = 0x020A;
const WM_XBUTTONDOWN: u32 = 0x020B;
const WM_XBUTTONUP: u32 = 0x020C;
const WM_MOUSEHWHEEL: u32 = 0x020E;
const WM_KEYUP: u32 = 0x0101;
const WM_SYSKEYUP: u32 = 0x0105;

const LLKHF_EXTENDED: u32 = 0x01;

const VK_G: u32 = 0x47;
const VK_L: u32 = 0x4C;

/// Every system cursor shape: normal, I-beam, wait, cross, up, the four resize arrows, move, no,
/// hand, and working in the background.
const CURSOR_IDS: [u32; 13] = [
    32512, 32513, 32514, 32515, 32516, 32642, 32643, 32644, 32645, 32646, 32648, 32649, 32650,
];

/// True while the system cursors are replaced by an invisible one.
static CURSOR_HIDDEN: AtomicBool = AtomicBool::new(false);

/// Hide the pointer while the mouse is on another computer: it would sit in the middle of the
/// screen for nothing. Every system cursor shape becomes an empty one. [`show_cursor`] puts them
/// back from the user's settings, and also runs when the hooks start, in case an earlier run
/// ended while the cursor was hidden.
fn hide_cursor() {
    if CURSOR_HIDDEN.swap(true, Ordering::AcqRel) {
        return;
    }
    // A 32 x 32 cursor: the AND plane all ones and the XOR plane all zeros leave the screen as is.
    let and_plane = [0xFFu8; 128];
    let xor_plane = [0u8; 128];
    for id in CURSOR_IDS {
        // SAFETY: both planes hold the 128 bytes a 32 x 32 one-bit cursor takes. The system owns
        // the cursor it is given, so none is freed here.
        unsafe {
            if let Ok(cursor) = CreateCursor(
                None,
                0,
                0,
                32,
                32,
                and_plane.as_ptr().cast(),
                xor_plane.as_ptr().cast(),
            ) {
                let _ = SetSystemCursor(cursor, SYSTEM_CURSOR_ID(id));
            }
        }
    }
}

/// Show the system cursors again.
fn show_cursor() {
    CURSOR_HIDDEN.store(false, Ordering::Release);
    // SAFETY: SPI_SETCURSORS takes no buffer; it reloads the cursors from the user's settings.
    let _ = unsafe {
        SystemParametersInfoW(
            SPI_SETCURSORS,
            0,
            None,
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
}

/// The screen: where it starts and how big it is (all screens together).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Bounds {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl Bounds {
    fn read() -> Self {
        // SAFETY: GetSystemMetrics has no preconditions.
        unsafe {
            Self {
                x: GetSystemMetrics(SM_XVIRTUALSCREEN),
                y: GetSystemMetrics(SM_YVIRTUALSCREEN),
                w: GetSystemMetrics(SM_CXVIRTUALSCREEN).max(2),
                h: GetSystemMetrics(SM_CYVIRTUALSCREEN).max(2),
            }
        }
    }

    fn center(self) -> (i32, i32) {
        (self.x + self.w / 2, self.y + self.h / 2)
    }

    /// The armed edge a pointer at (`x`, `y`) is on, and how far along it, 0 to [`COORD_MAX`].
    fn hit(self, edges: &[Edge], x: i32, y: i32) -> Option<(Edge, u32)> {
        let share = |off: i32, extent: i32| {
            ((f64::from(off) / f64::from((extent - 1).max(1))).clamp(0.0, 1.0)
                * f64::from(COORD_MAX))
            .round() as u32
        };
        for &e in edges {
            let on = match e {
                Edge::Left => x <= self.x,
                Edge::Right => x >= self.x + self.w - 1,
                Edge::Top => y <= self.y,
                Edge::Bottom => y >= self.y + self.h - 1,
            };
            if on {
                let pos = match e {
                    Edge::Left | Edge::Right => share(y - self.y, self.h),
                    Edge::Top | Edge::Bottom => share(x - self.x, self.w),
                };
                return Some((e, pos));
            }
        }
        None
    }

    /// Just inside `edge`, `pos` along it.
    fn reappear(self, edge: Edge, pos: u32) -> (i32, i32) {
        let t = f64::from(pos.min(COORD_MAX)) / f64::from(COORD_MAX);
        let along_y = self.y + (t * f64::from(self.h - 1)).round() as i32;
        let along_x = self.x + (t * f64::from(self.w - 1)).round() as i32;
        match edge {
            Edge::Left => (self.x + 2, along_y),
            Edge::Right => (self.x + self.w - 3, along_y),
            Edge::Top => (along_x, self.y + 2),
            Edge::Bottom => (along_x, self.y + self.h - 3),
        }
    }
}

#[derive(Default)]
struct State {
    edges: Vec<Edge>,
    events: Option<Arc<dyn KvmCaptureEvents>>,
    /// The capture is running, and the screen it started on.
    captured: Option<Bounds>,
    /// The `input::modifier` bits held while captured.
    mods: u32,
    /// Hotkey keys whose press was swallowed: their release is too (virtual-key codes).
    swallowed: Vec<u32>,
    /// Wheel movement that did not make a whole notch yet.
    wheel: (i32, i32),
}

fn state() -> MutexGuard<'static, State> {
    static S: OnceLock<Mutex<State>> = OnceLock::new();
    S.get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

/// What a hook decided, to do after the lock is let go (a callback may call back into this
/// module).
enum Do {
    Pass,
    Swallow,
    Call(Arc<dyn KvmCaptureEvents>, Vec<Ev>),
}

/// An event for the service.
enum Ev {
    Activated(Edge, u32),
    Motion(i32, i32),
    Button(u32, bool),
    Scroll(i32, i32),
    Key(u32, bool),
    Hotkey(Hotkey),
}

fn deliver(events: &dyn KvmCaptureEvents, evs: Vec<Ev>) {
    for e in evs {
        match e {
            Ev::Activated(edge, pos) => events.activated(edge, pos),
            Ev::Motion(dx, dy) => events.motion(dx, dy),
            Ev::Button(b, down) => events.button(b, down),
            Ev::Scroll(dx, dy) => events.scroll(dx, dy),
            Ev::Key(u, down) => events.key(u, down, 0),
            Ev::Hotkey(h) => events.hotkey(h),
        }
    }
}

/// The modifier bit of a virtual-key code.
fn modifier_of(vk: u32) -> u32 {
    match vk {
        0x11 | 0xA2 | 0xA3 => modifier::CTRL,
        0x10 | 0xA0 | 0xA1 => modifier::SHIFT,
        0x12 | 0xA4 | 0xA5 => modifier::ALT,
        0x5B | 0x5C => modifier::META,
        _ => 0,
    }
}

/// The HID usage of a virtual-key code with its extended-key flag.
fn usage_of(vk: u32, extended: bool) -> Option<u32> {
    let vk = u16::try_from(vk).ok()?;
    keymap::usage_from_vk(vk, extended)
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        // SAFETY: passing the arguments on, as the hook contract says.
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }
    // SAFETY: for WH_MOUSE_LL, `lparam` points at an MSLLHOOKSTRUCT for this call.
    let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
    let msg = wparam.0 as u32;
    let action = {
        let mut st = state();
        let Some(events) = st.events.clone() else {
            drop(st);
            // SAFETY: as above.
            return unsafe { CallNextHookEx(None, code, wparam, lparam) };
        };
        match st.captured {
            None => {
                if msg != WM_MOUSEMOVE || st.edges.is_empty() {
                    Do::Pass
                } else {
                    let b = Bounds::read();
                    match b.hit(&st.edges.clone(), info.pt.x, info.pt.y) {
                        Some((edge, pos)) => {
                            st.captured = Some(b);
                            st.mods = 0;
                            st.swallowed.clear();
                            st.wheel = (0, 0);
                            let (cx, cy) = b.center();
                            // SAFETY: SetCursorPos has no preconditions.
                            let _ = unsafe { SetCursorPos(cx, cy) };
                            hide_cursor();
                            Do::Call(events, vec![Ev::Activated(edge, pos)])
                        }
                        None => Do::Pass,
                    }
                }
            }
            Some(b) => {
                let (cx, cy) = b.center();
                let hi = (info.mouseData >> 16) as u16 as i16;
                let evs = match msg {
                    WM_MOUSEMOVE => {
                        let (dx, dy) = (info.pt.x - cx, info.pt.y - cy);
                        if dx != 0 || dy != 0 {
                            // SAFETY: SetCursorPos has no preconditions.
                            let _ = unsafe { SetCursorPos(cx, cy) };
                            vec![Ev::Motion(dx, dy)]
                        } else {
                            vec![]
                        }
                    }
                    WM_LBUTTONDOWN => vec![Ev::Button(button::LEFT, true)],
                    WM_LBUTTONUP => vec![Ev::Button(button::LEFT, false)],
                    WM_RBUTTONDOWN => vec![Ev::Button(button::RIGHT, true)],
                    WM_RBUTTONUP => vec![Ev::Button(button::RIGHT, false)],
                    WM_MBUTTONDOWN => vec![Ev::Button(button::MIDDLE, true)],
                    WM_MBUTTONUP => vec![Ev::Button(button::MIDDLE, false)],
                    WM_XBUTTONDOWN | WM_XBUTTONUP => {
                        let b = if hi == 1 {
                            button::BACK
                        } else {
                            button::FORWARD
                        };
                        vec![Ev::Button(b, msg == WM_XBUTTONDOWN)]
                    }
                    // A notch is 120; down and right are positive on the wire.
                    WM_MOUSEWHEEL => vec![Ev::Scroll(0, -i32::from(hi))],
                    WM_MOUSEHWHEEL => vec![Ev::Scroll(i32::from(hi), 0)],
                    _ => vec![],
                };
                if evs.is_empty() {
                    Do::Swallow
                } else {
                    Do::Call(events, evs)
                }
            }
        }
    };
    match action {
        Do::Pass => {
            // SAFETY: passing the arguments on.
            unsafe { CallNextHookEx(None, code, wparam, lparam) }
        }
        Do::Swallow => LRESULT(1),
        Do::Call(events, evs) => {
            deliver(events.as_ref(), evs);
            LRESULT(1)
        }
    }
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        // SAFETY: passing the arguments on, as the hook contract says.
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }
    // SAFETY: for WH_KEYBOARD_LL, `lparam` points at a KBDLLHOOKSTRUCT for this call.
    let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
    let msg = wparam.0 as u32;
    let down = !(msg == WM_KEYUP || msg == WM_SYSKEYUP);
    let vk = info.vkCode;
    let extended = info.flags.0 & LLKHF_EXTENDED != 0;
    let action = {
        let mut st = state();
        let Some(events) = st.events.clone() else {
            drop(st);
            // SAFETY: as above.
            return unsafe { CallNextHookEx(None, code, wparam, lparam) };
        };
        if st.captured.is_none() {
            Do::Pass
        } else {
            let bit = modifier_of(vk);
            if bit != 0 {
                if down {
                    st.mods |= bit;
                } else {
                    st.mods &= !bit;
                }
            }
            let combo =
                st.mods & (modifier::CTRL | modifier::ALT) == (modifier::CTRL | modifier::ALT);
            if down && combo && (vk == VK_G || vk == VK_L) {
                st.swallowed.push(vk);
                let hot = if vk == VK_G {
                    Hotkey::Return
                } else {
                    Hotkey::Lock
                };
                Do::Call(events, vec![Ev::Hotkey(hot)])
            } else if !down && let Some(i) = st.swallowed.iter().position(|k| *k == vk) {
                st.swallowed.remove(i);
                Do::Swallow
            } else if let Some(u) = usage_of(vk, extended) {
                Do::Call(events, vec![Ev::Key(u, down)])
            } else {
                Do::Swallow
            }
        }
    };
    match action {
        Do::Pass => {
            // SAFETY: passing the arguments on.
            unsafe { CallNextHookEx(None, code, wparam, lparam) }
        }
        Do::Swallow => LRESULT(1),
        Do::Call(events, evs) => {
            deliver(events.as_ref(), evs);
            LRESULT(1)
        }
    }
}

/// The hook thread: install both hooks and run the message loop that keeps them alive.
fn hook_thread(failed: Arc<dyn Fn(&str) + Send + Sync>) {
    // An earlier run may have ended with the cursor hidden.
    show_cursor();
    // SAFETY: a null module name returns the handle of this program.
    let module = unsafe { GetModuleHandleW(None) }.ok();
    // SAFETY: the procedures are `extern "system"` functions of this program that live as long as
    // it does.
    let mouse =
        unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), module.map(Into::into), 0) };
    // SAFETY: as above.
    let keys = unsafe {
        SetWindowsHookExW(
            WH_KEYBOARD_LL,
            Some(keyboard_proc),
            module.map(Into::into),
            0,
        )
    };
    if mouse.is_err() || keys.is_err() {
        failed("hooks");
        return;
    }
    let mut msg = MSG::default();
    // SAFETY: `msg` is a valid MSG; the loop ends when GetMessageW reports a quit or an error.
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

pub(super) struct Windows {
    started: AtomicBool,
}

impl Windows {
    pub(super) fn new() -> Self {
        Self {
            started: AtomicBool::new(false),
        }
    }
}

impl KvmCapture for Windows {
    fn name(&self) -> &'static str {
        "windows-hooks"
    }

    fn arm(&self, edges: &[Edge], events: Arc<dyn KvmCaptureEvents>) -> Result<()> {
        {
            let mut st = state();
            st.edges = edges.to_vec();
            st.events = Some(events.clone());
        }
        if !self.started.swap(true, Ordering::AcqRel) {
            let ev = events;
            let failed: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |why| ev.failed(why));
            let f = failed.clone();
            if std::thread::Builder::new()
                .name("urdevice-kvm-hooks".into())
                .spawn(move || hook_thread(f))
                .is_err()
            {
                self.started.store(false, Ordering::Release);
                failed("thread");
            }
        }
        Ok(())
    }

    fn release(&self, edge: Edge, pos: u32) {
        let b = {
            let mut st = state();
            let Some(b) = st.captured.take() else { return };
            st.mods = 0;
            st.swallowed.clear();
            b
        };
        show_cursor();
        let (x, y) = b.reappear(edge, pos);
        // SAFETY: SetCursorPos has no preconditions.
        let _ = unsafe { SetCursorPos(x, y) };
    }

    fn disarm(&self) {
        let b = {
            let mut st = state();
            st.edges.clear();
            st.mods = 0;
            st.swallowed.clear();
            st.captured.take()
        };
        if let Some(b) = b {
            show_cursor();
            let (x, y) = b.center();
            // SAFETY: SetCursorPos has no preconditions.
            let _ = unsafe { SetCursorPos(x, y) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const B: Bounds = Bounds {
        x: 0,
        y: 0,
        w: 1920,
        h: 1080,
    };

    #[test]
    fn an_armed_edge_is_hit_at_the_screen_border_only() {
        assert_eq!(
            B.hit(&[Edge::Right], 1919, 540).map(|h| h.0),
            Some(Edge::Right)
        );
        assert_eq!(B.hit(&[Edge::Right], 1000, 540), None);
        // An edge that is not armed does not trigger.
        assert_eq!(B.hit(&[Edge::Right], 0, 540), None);
        assert_eq!(B.hit(&[Edge::Left], 0, 1079), Some((Edge::Left, COORD_MAX)));
    }

    #[test]
    fn a_pointer_reappears_just_inside_the_edge() {
        assert_eq!(B.reappear(Edge::Right, COORD_MAX / 2).0, 1917);
        assert_eq!(B.reappear(Edge::Left, 0), (2, 0));
        assert_eq!(B.reappear(Edge::Top, COORD_MAX).1, 2);
    }

    #[test]
    fn modifier_keys_map_to_bits() {
        assert_eq!(modifier_of(0xA2), modifier::CTRL);
        assert_eq!(modifier_of(0xA5), modifier::ALT);
        assert_eq!(modifier_of(0x41), 0);
    }
}
