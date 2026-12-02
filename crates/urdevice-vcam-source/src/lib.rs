//! The Windows 11 virtual camera's media source (T11.4, R17.2).
//!
//! Windows loads this DLL inside the Frame Server service, and other apps then see the camera it
//! offers. The desktop app writes pictures to the named pipe [`PIPE_NAME`], one picture of
//! [`FRAME_BYTES`] bytes after another (YUY2, [`FRAME_WIDTH`] x [`FRAME_HEIGHT`]). The source
//! hands the newest picture to the camera's readers.
//!
//! The class goes under `HKLM`, so registering the DLL needs administrator rights, once:
//! `regsvr32 urdevice_vcam_source.dll` from an elevated prompt.
//!
//! Pictures are never stored or logged.

#[cfg(windows)]
mod convert;
#[cfg(windows)]
mod dll;
#[cfg(windows)]
mod factory;
#[cfg(windows)]
mod frames;
#[cfg(windows)]
mod register;
#[cfg(windows)]
mod source;

/// The class of the media source, as a 128-bit GUID. The desktop app names it when it creates
/// the camera with `MFCreateVirtualCamera`.
pub const SOURCE_CLSID: u128 = 0x8B88_B94D_AD40_403B_A930_D7BE_5465_8205;

/// Width of one picture in pixels.
pub const FRAME_WIDTH: u32 = 1280;

/// Height of one picture in pixels.
pub const FRAME_HEIGHT: u32 = 720;

/// Frames a second the camera offers.
pub const FRAME_RATE: u32 = 30;

/// Bytes of one picture. YUY2 takes 2 bytes a pixel.
pub const FRAME_BYTES: usize = FRAME_WIDTH as usize * FRAME_HEIGHT as usize * 2;

/// The pipe the desktop app serves the pictures on.
pub const PIPE_NAME: &str = r"\\.\pipe\urdevice-vcam";

/// The name the camera is created with. Windows adds "Windows Virtual Camera" to it.
pub const FRIENDLY_NAME: &str = "UrDevice Camera";

/// The class title written to the registry.
pub const CLASS_TITLE: &str = "UrDevice Virtual Camera Source";

/// The class as text in registry form, `{XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX}`.
pub fn clsid_text() -> String {
    let v = SOURCE_CLSID;
    format!(
        "{{{:08X}-{:04X}-{:04X}-{:04X}-{:012X}}}",
        (v >> 96) as u32,
        (v >> 80) as u16,
        (v >> 64) as u16,
        (v >> 48) as u16,
        v & 0xFFFF_FFFF_FFFF
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_class_is_written_in_registry_form() {
        assert_eq!(clsid_text(), "{8B88B94D-AD40-403B-A930-D7BE54658205}");
    }

    #[test]
    fn a_picture_is_two_bytes_a_pixel() {
        assert_eq!(FRAME_BYTES, 1280 * 720 * 2);
    }
}
