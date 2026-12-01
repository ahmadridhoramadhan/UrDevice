//! Recording on Windows with WASAPI: the default capture device in shared mode. Windows converts
//! to 16-bit mono at 48 kHz itself (`AUTOCONVERTPCM`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use urdevice_core::services::Grant;
use urdevice_core::services::mic::{MicCapture, MicHost, MicSink};
use urdevice_core::{CoreError, Result};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE_ACTIVE, IAudioCaptureClient,
    IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator, WAVE_FORMAT_PCM, WAVEFORMATEX, eCapture,
    eConsole,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};

use super::CHUNK_BYTES;

pub(super) struct Recorder;

/// True when Windows has an active capture device.
pub(super) fn has_input() -> bool {
    // SAFETY: COM calls on this thread, which was set up for them.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .and_then(|e| e.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE))
            .and_then(|list| list.GetCount())
            .is_ok_and(|n| n > 0)
    }
}

struct Running {
    stopped: Arc<AtomicBool>,
}

impl MicCapture for Running {
    fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
    }
}

fn refused() -> CoreError {
    CoreError::Refused("capture_failed".into())
}

/// Open the default microphone and start it. Returns what the loop reads.
fn open() -> windows::core::Result<(IAudioClient, IAudioCaptureClient)> {
    // SAFETY: COM calls on this thread, which was set up for them; every pointer passed is to a
    // local that lives for the call.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = enumerator.GetDefaultAudioEndpoint(eCapture, eConsole)?;
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: 1,
            nSamplesPerSec: 48_000,
            nAvgBytesPerSec: 48_000 * 2,
            nBlockAlign: 2,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            2_000_000,
            0,
            &format,
            None,
        )?;
        let capture: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        Ok((client, capture))
    }
}

/// Read packets until `stopped`, cut them into chunks of [`CHUNK_BYTES`].
fn run(
    client: &IAudioClient,
    capture: &IAudioCaptureClient,
    sink: &Arc<dyn MicSink>,
    stopped: &AtomicBool,
) -> windows::core::Result<()> {
    let mut pending: Vec<u8> = Vec::with_capacity(CHUNK_BYTES * 2);
    while !stopped.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(10));
        // SAFETY: the buffer GetBuffer returns holds `frames` 2-byte samples until
        // ReleaseBuffer; it is copied before then.
        unsafe {
            while capture.GetNextPacketSize()? > 0 {
                let mut data = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                let len = frames as usize * 2;
                if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null() {
                    pending.resize(pending.len() + len, 0);
                } else {
                    pending.extend_from_slice(std::slice::from_raw_parts(data, len));
                }
                capture.ReleaseBuffer(frames)?;
            }
        }
        while pending.len() >= CHUNK_BYTES {
            let chunk: Vec<u8> = pending.drain(..CHUNK_BYTES).collect();
            if sink.ready() {
                sink.push(chunk);
            }
        }
    }
    // SAFETY: the client was started by `open`.
    unsafe { client.Stop() }
}

impl MicHost for Recorder {
    fn start(&self, grant: &Grant, sink: Arc<dyn MicSink>) -> Result<Arc<dyn MicCapture>> {
        tracing::info!(activity = grant.activity(), "sharing this microphone");
        let stopped = Arc::new(AtomicBool::new(false));
        let flag = stopped.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("mic-record".into())
            .spawn(move || match open() {
                Ok((client, capture)) => {
                    let _ = tx.send(true);
                    if run(&client, &capture, &sink, &flag).is_err()
                        && !flag.load(Ordering::Relaxed)
                    {
                        sink.failed("capture_failed");
                    }
                }
                Err(_) => {
                    let _ = tx.send(false);
                }
            })
            .map_err(|_| refused())?;
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(true) => Ok(Arc::new(Running { stopped })),
            _ => {
                stopped.store(true, Ordering::Relaxed);
                Err(refused())
            }
        }
    }
}
