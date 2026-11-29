//! Shared mouse and keyboard across desktops (#30): desktop OS adapters.
//!
//! The capture back-end of this computer, the platform side of
//! `urdevice_core::services::kvm::KvmCapture`. `None` where no back-end exists: this computer
//! can then only be controlled, and the UI says so (R19.3).
//!
//! - Wayland (GNOME 45+, KDE Plasma 6.1+): the InputCapture portal with libei ([`wayland`]).
//! - Windows: low-level mouse and keyboard hooks ([`windows`]).

use std::sync::Arc;

use urdevice_core::services::kvm::KvmCapture;

#[cfg(target_os = "linux")]
mod wayland;
#[cfg(target_os = "windows")]
mod windows;

/// The capture of this computer, if there is one.
pub fn capture() -> Option<Arc<dyn KvmCapture>> {
    #[cfg(target_os = "linux")]
    {
        let on_wayland = std::env::var("XDG_SESSION_TYPE").is_ok_and(|v| v == "wayland")
            || std::env::var_os("WAYLAND_DISPLAY").is_some();
        if on_wayland {
            return wayland::Wayland::new().map(|w| Arc::new(w) as Arc<dyn KvmCapture>);
        }
    }
    #[cfg(target_os = "windows")]
    {
        return Some(Arc::new(windows::Windows::new()));
    }
    #[cfg(not(target_os = "windows"))]
    None
}
