//! Windows virtual microphone: the phone's sound plays into the "CABLE Input" device of VB-Audio
//! Virtual Cable. Apps record from its "CABLE Output" device.
//!
//! VB-Audio Virtual Cable is a separate driver the user installs; UrDevice does not bundle it,
//! because its download is not a stable link. Without the cable, [`open`] answers
//! [`VirtualMicError::NotInstalled`].
//!
//! WASAPI shared mode, 16-bit mono at 48 kHz; Windows converts the format itself. The render
//! thread takes what [`VirtualMic::write`] queued and fills the device every 10 ms. When nothing
//! is queued it writes silence, so the cable never suspends. The queue holds at most half a
//! second: a stall drops the newest audio instead of piling up as delay.

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE_ACTIVE, IAudioClient, IAudioRenderClient,
    IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, WAVE_FORMAT_PCM, WAVEFORMATEX, eRender,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, STGM_READ,
};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;

use super::{VirtualMic, VirtualMicError};

/// The name part of the device the phone's sound plays into.
const CABLE_INPUT: &str = "CABLE Input";

/// Most audio kept waiting: half a second of 16-bit mono at 48 kHz.
const QUEUE_BYTES: usize = 48_000;

/// The writer side of the queue. Dropping it stops the render thread.
pub(super) struct Player {
    queue: Arc<Mutex<VecDeque<u8>>>,
    stopped: Arc<AtomicBool>,
}

impl VirtualMic for Player {
    fn write(&mut self, pcm: &[u8]) -> io::Result<()> {
        let mut queue = self
            .queue
            .lock()
            .map_err(|_| io::Error::other("the audio queue is poisoned"))?;
        let room = QUEUE_BYTES.saturating_sub(queue.len()).min(pcm.len()) & !1;
        queue.extend(pcm[..room].iter().copied());
        Ok(())
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
    }
}

/// The friendly name of a device, such as "CABLE Input (VB-Audio Virtual Cable)".
fn friendly_name(device: &IMMDevice) -> Option<String> {
    // SAFETY: COM calls on a thread that set COM up; each pointer is to a local that lives for
    // the call, and the string Windows allocates is freed once it is copied.
    unsafe {
        let store: IPropertyStore = device.OpenPropertyStore(STGM_READ).ok()?;
        let value = store.GetValue(&PKEY_Device_FriendlyName).ok()?;
        let text = PropVariantToStringAlloc(&value).ok()?;
        let name = text.to_string().ok();
        CoTaskMemFree(Some(text.0.cast()));
        name
    }
}

/// The render device whose name contains "CABLE Input", or `None` when the cable is not
/// installed.
fn find_cable_input(enumerator: &IMMDeviceEnumerator) -> Option<IMMDevice> {
    // SAFETY: COM calls on a thread that set COM up.
    unsafe {
        let list = enumerator
            .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
            .ok()?;
        let count = list.GetCount().ok()?;
        (0..count)
            .filter_map(|i| list.Item(i).ok())
            .find(|d| friendly_name(d).is_some_and(|n| n.contains(CABLE_INPUT)))
    }
}

/// Open the cable's input and start it. Returns the client and its render service.
fn open_device() -> Result<(IAudioClient, IAudioRenderClient), VirtualMicError> {
    // SAFETY: COM calls on this thread, which was set up for them; every pointer passed is to a
    // local that lives for the call.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| VirtualMicError::Failed(e.to_string()))?;
        let device = find_cable_input(&enumerator).ok_or(VirtualMicError::NotInstalled)?;
        let client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| VirtualMicError::Failed(e.to_string()))?;
        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: 1,
            nSamplesPerSec: 48_000,
            nAvgBytesPerSec: 48_000 * 2,
            nBlockAlign: 2,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                2_000_000,
                0,
                &format,
                None,
            )
            .map_err(|e| VirtualMicError::Failed(e.to_string()))?;
        let render: IAudioRenderClient = client
            .GetService()
            .map_err(|e| VirtualMicError::Failed(e.to_string()))?;
        client
            .Start()
            .map_err(|e| VirtualMicError::Failed(e.to_string()))?;
        Ok((client, render))
    }
}

/// Fill the device every 10 ms from the queue until `stopped`, with silence when the queue is
/// empty.
fn run(
    client: &IAudioClient,
    render: &IAudioRenderClient,
    queue: &Mutex<VecDeque<u8>>,
    stopped: &AtomicBool,
) -> windows::core::Result<()> {
    // SAFETY: the client and the render service were made by `open_device` on this thread; the
    // buffer GetBuffer returns holds `frames` 2-byte samples until ReleaseBuffer and is written
    // only inside that window.
    unsafe {
        let total = client.GetBufferSize()?;
        while !stopped.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(10));
            let free = total.saturating_sub(client.GetCurrentPadding()?);
            if free == 0 {
                continue;
            }
            let Ok(mut q) = queue.lock() else {
                break;
            };
            let want = free.min((q.len() / 2) as u32);
            let buffer = render.GetBuffer(free)?;
            let out = std::slice::from_raw_parts_mut(buffer, free as usize * 2);
            for (i, byte) in out.iter_mut().enumerate() {
                *byte = if i < want as usize * 2 {
                    q.pop_front().unwrap_or(0)
                } else {
                    0
                };
            }
            render.ReleaseBuffer(free, 0)?;
        }
        client.Stop()
    }
}

/// Open the cable's input and start the render thread. Returns the writer the caller feeds.
pub(super) fn open() -> Result<Box<dyn VirtualMic>, VirtualMicError> {
    let queue = Arc::new(Mutex::new(VecDeque::with_capacity(QUEUE_BYTES)));
    let stopped = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    let (thread_queue, thread_stopped) = (queue.clone(), stopped.clone());
    std::thread::Builder::new()
        .name("mic-play".into())
        .spawn(move || match open_device() {
            Ok((client, render)) => {
                let _ = tx.send(Ok(()));
                let _ = run(&client, &render, &thread_queue, &thread_stopped);
            }
            Err(e) => {
                let _ = tx.send(Err(e));
            }
        })
        .map_err(|e| VirtualMicError::Failed(e.to_string()))?;
    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(())) => {
            tracing::info!("virtual microphone opened");
            Ok(Box::new(Player { queue, stopped }))
        }
        Ok(Err(e)) => Err(e),
        Err(_) => {
            stopped.store(true, Ordering::Relaxed);
            Err(VirtualMicError::Failed(
                "the audio device did not start".into(),
            ))
        }
    }
}
