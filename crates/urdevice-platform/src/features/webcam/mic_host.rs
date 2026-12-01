//! This computer's microphone for other devices (#28, R17.4).
//!
//! The host side of `mic.v1`: record the default microphone as 16-bit mono PCM at 48 kHz and
//! hand it to the core in chunks of 20 ms. Linux asks `parecord` (PipeWire and PulseAudio both
//! answer it); Windows reads the default capture device with WASAPI, which converts to this
//! format itself. macOS has no host yet. The permission engine has already allowed this peer when
//! [`MicHost::start`] runs; the caller sees the indicator and Stop. Audio is never stored or
//! logged.

use std::sync::Arc;

use urdevice_core::services::mic::MicHost;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "windows")]
mod windows;

/// Bytes in one chunk: 20 ms of 16-bit mono at 48 kHz.
#[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
const CHUNK_BYTES: usize = 48_000 / 50 * 2;

/// True when this computer has a microphone to share.
pub fn has_input() -> bool {
    #[cfg(target_os = "linux")]
    {
        linux::has_input()
    }
    #[cfg(target_os = "windows")]
    {
        windows::has_input()
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        false
    }
}

/// The microphone host of this OS, or `None` where there is none (macOS).
pub fn host() -> Option<Arc<dyn MicHost>> {
    #[cfg(target_os = "linux")]
    {
        Some(Arc::new(linux::Recorder))
    }
    #[cfg(target_os = "windows")]
    {
        Some(Arc::new(windows::Recorder))
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        None
    }
}
