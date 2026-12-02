//! Windows 11 virtual camera (T11.4, R17.2): the phone's picture shows in other apps as a webcam.
//!
//! `MFCreateVirtualCamera` makes the camera, and the media source it names is the DLL in
//! `crates/urdevice-vcam-source`. That DLL must be registered once from an elevated prompt
//! (`regsvr32`). Windows loads it inside the Frame Server, which reads the pictures from a named
//! pipe this module serves: one fixed-size YUY2 picture after another. Nothing is stored or
//! logged.
//!
//! `MFCreateVirtualCamera` exists from Windows 11 (build 22000). It is looked up at run time, so
//! the app still starts on Windows 10, where the camera is "not available" (R17.3).

use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};

use urdevice_vcam_source::{FRAME_BYTES, FRIENDLY_NAME, PIPE_NAME, clsid_text};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, HMODULE, LocalFree};
use windows::Win32::Media::MediaFoundation::{
    IMFAsyncCallback, IMFVirtualCamera, MF_VERSION, MFShutdown, MFStartup, MFVirtualCameraAccess,
    MFVirtualCameraAccess_CurrentUser, MFVirtualCameraLifetime, MFVirtualCameraLifetime_Session,
    MFVirtualCameraType, MFVirtualCameraType_SoftwareCameraSource,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::{PIPE_ACCESS_OUTBOUND, WriteFile};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, RegCloseKey, RegOpenKeyExW,
};
use windows::core::{BOOL, GUID, HRESULT, HSTRING, Interface, PCWSTR, Result as WinResult, w};

use super::{OUT_HEIGHT, OUT_WIDTH, VirtualCamera, VirtualCameraError, rgba_to_yuyv_fit};

/// The security of the pipe: the owner, SYSTEM and LOCAL SERVICE (the Frame Server) may use it.
/// Nobody else on the machine can read the picture.
const PIPE_SDDL: PCWSTR = w!("D:(A;;GA;;;SY)(A;;GA;;;OW)(A;;GA;;;LS)");

/// The signature of `MFCreateVirtualCamera` from `mfvirtualcamera.h`.
type CreateVirtualCamera = unsafe extern "system" fn(
    MFVirtualCameraType,
    MFVirtualCameraLifetime,
    MFVirtualCameraAccess,
    PCWSTR,
    PCWSTR,
    *const GUID,
    u32,
    *mut *mut c_void,
) -> HRESULT;

/// The camera's picture queue: a picture waits here until the pipe thread writes it.
const QUEUE_LEN: usize = 1;

/// A Windows 11 virtual camera. Dropping it removes the camera from the system.
pub(super) struct WinCamera {
    camera: IMFVirtualCamera,
    /// `None` once the camera is closing, so the pipe thread sees the queue end.
    queue: Option<SyncSender<Vec<u8>>>,
}

// SAFETY: `IMFVirtualCamera` is a Media Foundation object that is not tied to a thread. The
// camera is only started, stopped and dropped by the code in this module, and the pictures reach
// the pipe thread through the queue, never through this object.
unsafe impl Send for WinCamera {}

impl VirtualCamera for WinCamera {
    fn name(&self) -> String {
        format!("{FRIENDLY_NAME} (Windows Virtual Camera)")
    }

    fn write(&mut self, rgba: &[u8], width: u32, height: u32) -> io::Result<()> {
        let Some(queue) = &self.queue else {
            return Err(io::Error::other("the virtual camera is closed"));
        };
        let picture = rgba_to_yuyv_fit(rgba, width, height, OUT_WIDTH, OUT_HEIGHT)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bad picture size"))?;
        debug_assert_eq!(picture.len(), FRAME_BYTES);
        // A full queue means the camera is behind. The picture is dropped, not queued, so no
        // delay builds up.
        match queue.try_send(picture) {
            Ok(()) | Err(TrySendError::Full(_)) => Ok(()),
            Err(TrySendError::Disconnected(_)) => {
                Err(io::Error::other("the virtual camera stopped"))
            }
        }
    }
}

impl Drop for WinCamera {
    fn drop(&mut self) {
        // Close the queue first, so the pipe thread ends once it has nothing to write.
        self.queue.take();
        // SAFETY: plain calls on the camera this struct owns.
        unsafe {
            let _ = self.camera.Stop();
            let _ = self.camera.Shutdown();
        }
        // The pipe thread may wait for a reader. A connect from here wakes it so it can exit.
        let _ = File::open(PIPE_NAME);
        // SAFETY: balances the `MFStartup` of `open`.
        let _ = unsafe { MFShutdown() };
    }
}

/// Open the Windows 11 virtual camera, if the media source is registered.
pub(super) fn open() -> Result<Box<dyn VirtualCamera>, VirtualCameraError> {
    if !is_registered() {
        return Err(VirtualCameraError::NotSetUp);
    }
    let create = create_virtual_camera_fn().ok_or(VirtualCameraError::NotAvailable)?;
    // SAFETY: `CoInitializeEx` takes no pointers to our memory. Media Foundation needs COM on the
    // calling thread. A thread that already set COM up answers with a harmless code, which is ignored.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    // SAFETY: `MFStartup` takes no pointers. Each open pairs with the `MFShutdown` in `drop`.
    unsafe { MFStartup(MF_VERSION, 0) }.map_err(failed)?;

    let friendly = HSTRING::from(FRIENDLY_NAME);
    let source = HSTRING::from(clsid_text());
    let mut raw: *mut c_void = std::ptr::null_mut();
    // SAFETY: the strings live for the call, and `raw` is a valid out slot.
    let status = unsafe {
        create(
            MFVirtualCameraType_SoftwareCameraSource,
            MFVirtualCameraLifetime_Session,
            MFVirtualCameraAccess_CurrentUser,
            PCWSTR(friendly.as_ptr()),
            PCWSTR(source.as_ptr()),
            std::ptr::null(),
            0,
            &mut raw,
        )
    };
    if status.is_err() {
        // SAFETY: balances the `MFStartup` above.
        let _ = unsafe { MFShutdown() };
        return Err(VirtualCameraError::Failed(format!(
            "MFCreateVirtualCamera {status:?}"
        )));
    }
    // SAFETY: on success `raw` holds one reference that this takes over.
    let camera = unsafe { IMFVirtualCamera::from_raw(raw) };
    // SAFETY: no callback is given.
    if let Err(e) = unsafe { camera.Start(None::<&IMFAsyncCallback>) } {
        // SAFETY: balances the `MFStartup` above.
        let _ = unsafe { MFShutdown() };
        return Err(failed(e));
    }

    let (queue, pictures) = sync_channel(QUEUE_LEN);
    let thread = std::thread::Builder::new()
        .name("urdevice-vcam-pipe".into())
        .spawn(move || serve(&pictures));
    if let Err(e) = thread {
        // Dropping the camera here stops it and shuts MF down again.
        drop(WinCamera {
            camera,
            queue: None,
        });
        return Err(VirtualCameraError::Failed(e.to_string()));
    }
    tracing::info!("virtual camera opened");
    Ok(Box::new(WinCamera {
        camera,
        queue: Some(queue),
    }))
}

fn failed(e: windows::core::Error) -> VirtualCameraError {
    VirtualCameraError::Failed(e.to_string())
}

/// True when the media source is registered under `HKLM` (the `regsvr32` step).
fn is_registered() -> bool {
    let key = HSTRING::from(format!(
        r"SOFTWARE\Classes\CLSID\{}\InprocServer32",
        clsid_text()
    ));
    let mut handle = HKEY::default();
    // SAFETY: the key name lives for the call, and `handle` is a valid out slot.
    let status = unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, &key, None, KEY_READ, &mut handle) };
    if status.is_err() {
        return false;
    }
    // SAFETY: the handle was just opened and is closed only here.
    let _ = unsafe { RegCloseKey(handle) };
    true
}

/// `MFCreateVirtualCamera`, looked up in `mfsensorgroup.dll`. `None` on Windows 10.
fn create_virtual_camera_fn() -> Option<CreateVirtualCamera> {
    // SAFETY: loads a system DLL by its fixed name. The module stays loaded for the process.
    let module: HMODULE = unsafe { LoadLibraryW(w!("mfsensorgroup.dll")) }.ok()?;
    // SAFETY: the name is a fixed, null-terminated ASCII string.
    let proc = unsafe { GetProcAddress(module, windows::core::s!("MFCreateVirtualCamera")) }?;
    // SAFETY: the export has the signature of `mfvirtualcamera.h`, as `CreateVirtualCamera`.
    Some(unsafe {
        std::mem::transmute::<unsafe extern "system" fn() -> isize, CreateVirtualCamera>(proc)
    })
}

/// Create the pipe the Frame Server reads. Only the owner, SYSTEM and LOCAL SERVICE may connect.
fn create_pipe() -> WinResult<HANDLE> {
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: the SDDL string is a constant. The descriptor is freed below, once the pipe has
    // copied it.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PIPE_SDDL,
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )?
    };
    let attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: BOOL(0),
    };
    let name = HSTRING::from(PIPE_NAME);
    let buffer = u32::try_from(FRAME_BYTES).unwrap_or(u32::MAX);
    // SAFETY: the name and the attributes live for the call.
    let pipe = unsafe {
        CreateNamedPipeW(
            &name,
            PIPE_ACCESS_OUTBOUND,
            PIPE_TYPE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            buffer,
            0,
            0,
            Some(&attributes),
        )
    };
    // SAFETY: the descriptor came from `ConvertStringSecurityDescriptorToSecurityDescriptorW`,
    // which allocates it with LocalAlloc.
    unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
    if pipe.is_invalid() {
        return Err(windows::core::Error::from_thread());
    }
    Ok(pipe)
}

/// Serve the pipe. Wait for a reader, write every picture from the queue to it, and wait for the
/// next reader when it goes away. Returns when the camera closes.
fn serve(pictures: &Receiver<Vec<u8>>) {
    let pipe = match create_pipe() {
        Ok(pipe) => pipe,
        Err(e) => {
            tracing::info!(error = %e, "no virtual camera pipe");
            return;
        }
    };
    loop {
        // Wait for a reader. `Drop` connects once to wake this wait when the camera closes.
        // SAFETY: the pipe is open and owned by this thread.
        let _ = unsafe { ConnectNamedPipe(pipe, None) };
        // Send pictures until the reader leaves (write fails) or the camera closes (queue ends).
        let camera_open = loop {
            match pictures.recv() {
                Ok(picture) => {
                    // SAFETY: the picture buffer lives for the call.
                    if unsafe { WriteFile(pipe, Some(&picture), None, None) }.is_err() {
                        break true;
                    }
                }
                Err(_) => break false,
            }
        };
        // SAFETY: the pipe is open and owned by this thread.
        let _ = unsafe { DisconnectNamedPipe(pipe) };
        if !camera_open {
            break;
        }
    }
    // SAFETY: the pipe is closed once, here.
    let _ = unsafe { CloseHandle(pipe) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use urdevice_vcam_source::{FRAME_HEIGHT, FRAME_WIDTH};

    #[test]
    fn the_picture_size_matches_the_source() {
        assert_eq!(OUT_WIDTH, FRAME_WIDTH);
        assert_eq!(OUT_HEIGHT, FRAME_HEIGHT);
        assert_eq!(FRAME_BYTES, OUT_WIDTH as usize * OUT_HEIGHT as usize * 2);
    }
}

/// The end-to-end check, run by hand on a Windows 11 machine with the source registered.
#[cfg(test)]
mod camera_tests {
    use super::*;
    use std::ptr::null_mut;
    use urdevice_vcam_source::{FRAME_HEIGHT, FRAME_WIDTH};
    use windows::Win32::Foundation::E_FAIL;
    use windows::Win32::Media::MediaFoundation::{
        IMFActivate, IMFAttributes, IMFMediaSource, IMFSample,
        MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
        MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
        MFCreateAttributes, MFCreateSourceReaderFromMediaSource, MFEnumDeviceSources,
    };
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::core::{Error, PWSTR};

    /// The name Media Foundation lists a device under.
    fn listed_name(activate: &IMFActivate) -> String {
        let mut text = PWSTR::null();
        let mut len = 0u32;
        // SAFETY: Windows allocates the string, which is freed once it is copied.
        unsafe {
            if activate
                .GetAllocatedString(&MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, &mut text, &mut len)
                .is_err()
            {
                return String::new();
            }
            let name = text.to_string().unwrap_or_default();
            CoTaskMemFree(Some(text.0.cast()));
            name
        }
    }

    /// Read one picture of the camera the way a call app does: list the video devices, activate
    /// the camera (the Frame Server loads the source), and take samples from a source reader.
    fn read_camera_picture() -> windows::core::Result<Vec<u8>> {
        // SAFETY: each call gets pointers to locals that live for the call.
        unsafe {
            MFStartup(MF_VERSION, 0)?;
            let mut attributes: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut attributes, 1)?;
            let attributes = attributes.ok_or_else(|| Error::from(E_FAIL))?;
            attributes.SetGUID(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
            )?;
            let mut list: *mut Option<IMFActivate> = null_mut();
            let mut count = 0u32;
            MFEnumDeviceSources(&attributes, &mut list, &mut count)?;
            // The device list is not freed: this runs once, in a test.
            let devices = std::slice::from_raw_parts(list, count as usize);
            let camera = devices
                .iter()
                .flatten()
                .find(|d| listed_name(d).starts_with(FRIENDLY_NAME))
                .cloned()
                .ok_or_else(|| Error::from(E_FAIL))?;
            let source: IMFMediaSource = camera.ActivateObject()?;
            let reader = MFCreateSourceReaderFromMediaSource(&source, None::<&IMFAttributes>)?;
            for _ in 0..60 {
                let mut sample: Option<IMFSample> = None;
                let mut actual = 0u32;
                let mut flags = 0u32;
                let mut timestamp = 0i64;
                reader.ReadSample(
                    MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                    0,
                    Some(&mut actual),
                    Some(&mut flags),
                    Some(&mut timestamp),
                    Some(&mut sample),
                )?;
                let Some(sample) = sample else {
                    continue;
                };
                let buffer = sample.ConvertToContiguousBuffer()?;
                let mut data: *mut u8 = null_mut();
                let mut length = 0u32;
                buffer.Lock(&mut data, None, Some(&mut length))?;
                let bytes = std::slice::from_raw_parts(data, length as usize).to_vec();
                buffer.Unlock()?;
                // The luma of a grey picture is about 126; black is 16. Wait for grey.
                if bytes.iter().step_by(2).any(|&luma| luma > 100) {
                    return Ok(bytes);
                }
            }
            Err(Error::from(E_FAIL))
        }
    }

    /// Needs Windows 11 and the source DLL registered with `regsvr32` (administrator, once).
    /// Opens the camera, sends grey pictures for eight seconds, and reads one back through
    /// Media Foundation as a call app would.
    #[test]
    #[ignore = "needs Windows 11 and the source DLL registered with regsvr32"]
    fn a_reader_gets_the_pictures_of_the_camera() {
        let mut camera = open().expect("the camera opens");
        let sender = std::thread::spawn(move || {
            let grey = vec![128u8; FRAME_WIDTH as usize * FRAME_HEIGHT as usize * 4];
            for _ in 0..240 {
                camera
                    .write(&grey, FRAME_WIDTH, FRAME_HEIGHT)
                    .expect("a picture is queued");
                std::thread::sleep(std::time::Duration::from_millis(33));
            }
        });
        let picture = read_camera_picture();
        sender.join().expect("the sender ends");
        let picture = picture.expect("a reader gets a grey picture from the camera");
        assert_eq!(picture.len(), (FRAME_WIDTH * FRAME_HEIGHT * 4) as usize);
    }
}
