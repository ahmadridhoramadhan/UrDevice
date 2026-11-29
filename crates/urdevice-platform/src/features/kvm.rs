//! Shared mouse and keyboard across desktops (#30): desktop OS adapters.
//!
//! The capture back-end of this computer, the platform side of
//! `urdevice_core::services::kvm::KvmCapture`. `None` where no back-end exists: this computer
//! can then only be controlled, and the UI says so (R19.3).

use std::sync::Arc;

use urdevice_core::services::kvm::KvmCapture;

/// The capture of this computer, if there is one.
pub fn capture() -> Option<Arc<dyn KvmCapture>> {
    None
}
