//! Windows virtual microphone: the phone's sound plays into the "CABLE Input" device of VB-Audio
//! Virtual Cable. Apps record from its "CABLE Output" device.
//!
//! VB-Audio Virtual Cable is a separate driver the user installs; UrDevice does not bundle it,
//! because its download is not a stable link. Without the cable, [`open`] answers
//! [`VirtualMicError::NotInstalled`].
//!
//! WASAPI shared mode, 16-bit mono at 48 kHz; Windows converts the format itself. The render
//! thread takes what [`VirtualMic::write`] queued and hands it to the device every 5 ms. It keeps
//! the device buffer short: at most [`MAX_FILL_FRAMES`] of audio wait in it, and it adds silence
//! only when the buffer would run dry (down to [`FLOOR_FRAMES`]), so the cable never suspends and
//! new audio never waits behind a long stretch of silence. The queue holds at most
//! [`QUEUE_BYTES`]: when a stall fills it, the oldest audio is dropped, a short glitch instead of
//! a delay that stays. This is the same idea as the Linux pipe (about 43 ms).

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

/// Most audio kept waiting in the queue: 100 ms of 16-bit mono at 48 kHz.
const QUEUE_BYTES: usize = 9_600;

/// Most audio left waiting in the device buffer: 40 ms.
const MAX_FILL_FRAMES: u32 = 1_920;

/// When the device buffer holds less than this (10 ms), silence tops it up, so it never runs dry.
const FLOOR_FRAMES: u32 = 480;

/// How long the render thread sleeps between fills.
const TICK: Duration = Duration::from_millis(5);

/// What to put into the device buffer: `real` frames from the queue, then `silence` frames.
#[derive(Debug, PartialEq, Eq)]
struct Fill {
    real: u32,
    silence: u32,
}

/// Decide the next fill. `padding` frames wait in the device, `free` frames of room are left,
/// `queued` frames wait in the queue. Real audio goes in up to [`MAX_FILL_FRAMES`]; silence only
/// brings the buffer up to [`FLOOR_FRAMES`].
fn plan_fill(padding: u32, free: u32, queued: u32) -> Fill {
    let room = free.min(MAX_FILL_FRAMES.saturating_sub(padding));
    let real = room.min(queued);
    let silence = FLOOR_FRAMES.saturating_sub(padding + real).min(free - real);
    Fill { real, silence }
}

/// Keep the newest [`QUEUE_BYTES`] of `queue` after `pcm` is added: the oldest audio is dropped.
fn push_newest(queue: &mut VecDeque<u8>, pcm: &[u8]) {
    let pcm = &pcm[..pcm.len() & !1];
    let pcm = &pcm[pcm.len().saturating_sub(QUEUE_BYTES)..];
    let excess = (queue.len() + pcm.len()).saturating_sub(QUEUE_BYTES);
    queue.drain(..excess.min(queue.len()));
    queue.extend(pcm.iter().copied());
}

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
        push_newest(&mut queue, pcm);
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
                // 100 ms; the render thread keeps far less in it (`MAX_FILL_FRAMES`).
                1_000_000,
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
            std::thread::sleep(TICK);
            let padding = client.GetCurrentPadding()?;
            let free = total.saturating_sub(padding);
            let Ok(mut q) = queue.lock() else {
                break;
            };
            let fill = plan_fill(padding, free, (q.len() / 2) as u32);
            let frames = fill.real + fill.silence;
            if frames == 0 {
                continue;
            }
            let buffer = render.GetBuffer(frames)?;
            let out = std::slice::from_raw_parts_mut(buffer, frames as usize * 2);
            for (i, byte) in out.iter_mut().enumerate() {
                *byte = if i < fill.real as usize * 2 {
                    q.pop_front().unwrap_or(0)
                } else {
                    0
                };
            }
            render.ReleaseBuffer(frames, 0)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_audio_goes_in_up_to_the_cap() {
        // Empty device, lots queued: fill to the cap with real audio, no silence.
        assert_eq!(
            plan_fill(0, 4_800, 10_000),
            Fill {
                real: MAX_FILL_FRAMES,
                silence: 0
            }
        );
        // Device already at the cap: nothing goes in.
        assert_eq!(
            plan_fill(MAX_FILL_FRAMES, 2_880, 10_000),
            Fill {
                real: 0,
                silence: 0
            }
        );
    }

    #[test]
    fn silence_only_tops_up_to_the_floor() {
        // Nothing queued and the device nearly dry: silence up to the floor only.
        assert_eq!(
            plan_fill(100, 4_700, 0),
            Fill {
                real: 0,
                silence: FLOOR_FRAMES - 100
            }
        );
        // Enough real audio: no silence in front of the next chunk.
        assert_eq!(
            plan_fill(0, 4_800, 960),
            Fill {
                real: 960,
                silence: 0
            }
        );
        // Device above the floor and nothing queued: nothing goes in.
        assert_eq!(
            plan_fill(FLOOR_FRAMES + 10, 4_000, 0),
            Fill {
                real: 0,
                silence: 0
            }
        );
    }

    #[test]
    fn the_queue_keeps_the_newest_audio() {
        let mut q = VecDeque::new();
        push_newest(&mut q, &vec![1u8; QUEUE_BYTES]);
        push_newest(&mut q, &[2u8; 4]);
        assert_eq!(q.len(), QUEUE_BYTES);
        assert_eq!(q.iter().rev().take(4).copied().collect::<Vec<_>>(), [2; 4]);
        // A chunk larger than the queue keeps only its end; an odd byte is cut.
        let mut big = vec![3u8; QUEUE_BYTES + 11];
        big[QUEUE_BYTES + 9] = 9;
        push_newest(&mut q, &big);
        assert_eq!(q.len(), QUEUE_BYTES);
        assert_eq!(q.back(), Some(&9));
    }
}
