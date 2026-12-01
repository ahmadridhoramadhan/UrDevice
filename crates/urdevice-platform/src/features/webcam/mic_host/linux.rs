//! Recording on Linux with `parecord`.

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use urdevice_core::services::Grant;
use urdevice_core::services::mic::{MicCapture, MicHost, MicSink};
use urdevice_core::{CoreError, Result};

use super::CHUNK_BYTES;

pub(super) struct Recorder;

/// True when the sound server lists a source that is not the monitor of an output.
pub(super) fn has_input() -> bool {
    Command::new("pactl")
        .args(["list", "short", "sources"])
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .any(|l| !l.contains(".monitor"))
        })
}

struct Running {
    child: Mutex<Option<Child>>,
    stopped: Arc<AtomicBool>,
}

impl MicCapture for Running {
    fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
        if let Some(mut c) = self.child.lock().unwrap_or_else(|p| p.into_inner()).take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl MicHost for Recorder {
    fn start(&self, grant: &Grant, sink: Arc<dyn MicSink>) -> Result<Arc<dyn MicCapture>> {
        tracing::info!(activity = grant.activity(), "sharing this microphone");
        spawn(sink, None)
    }
}

/// Start `parecord` and read its chunks into `sink`.
/// `device` is a PulseAudio source name; `None` is the default microphone.
fn spawn(sink: Arc<dyn MicSink>, device: Option<&str>) -> Result<Arc<dyn MicCapture>> {
    {
        let mut cmd = Command::new("parecord");
        if let Some(d) = device {
            cmd.arg(format!("--device={d}"));
        }
        let mut child = cmd
            .args([
                "--raw",
                "--format=s16le",
                "--rate=48000",
                "--channels=1",
                "--latency-msec=20",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| CoreError::Refused("capture_failed".into()))?;
        let Some(mut out) = child.stdout.take() else {
            let _ = child.kill();
            return Err(CoreError::Refused("capture_failed".into()));
        };
        let stopped = Arc::new(AtomicBool::new(false));
        let flag = stopped.clone();
        std::thread::Builder::new()
            .name("mic-record".into())
            .spawn(move || {
                let mut buf = vec![0u8; CHUNK_BYTES];
                while !flag.load(Ordering::Relaxed) {
                    if out.read_exact(&mut buf).is_err() {
                        if !flag.load(Ordering::Relaxed) {
                            sink.failed("capture_failed");
                        }
                        return;
                    }
                    if sink.ready() {
                        sink.push(buf.clone());
                    }
                }
            })
            .map_err(|_| CoreError::Refused("capture_failed".into()))?;
        Ok(Arc::new(Running {
            child: Mutex::new(Some(child)),
            stopped,
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;

    struct Count(AtomicUsize);

    impl MicSink for Count {
        fn ready(&self) -> bool {
            true
        }
        fn push(&self, pcm: Vec<u8>) {
            assert_eq!(pcm.len(), CHUNK_BYTES);
            self.0.fetch_add(1, Ordering::Relaxed);
        }
        fn failed(&self, _reason: &str) {}
    }

    /// Needs PipeWire or PulseAudio with `parecord`; records the default output's monitor:
    /// `cargo test -p urdevice-platform -- --ignored the_recorder_delivers`.
    #[test]
    #[ignore = "needs an audio session"]
    fn the_recorder_delivers_chunks_of_20_ms() {
        let sink = Arc::new(Count(AtomicUsize::new(0)));
        let cap = spawn(sink.clone(), Some("@DEFAULT_MONITOR@")).expect("start");
        std::thread::sleep(std::time::Duration::from_millis(1500));
        cap.stop();
        // About 75 chunks in 1.5 s; allow for the start-up.
        assert!(sink.0.load(Ordering::Relaxed) > 30);
    }
}
