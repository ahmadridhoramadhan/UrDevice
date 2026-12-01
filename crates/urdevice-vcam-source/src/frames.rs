//! The newest picture the desktop app sent, read from the pipe on a thread of its own.
//!
//! The thread starts the first time a camera opens, and it keeps running. It connects to the
//! pipe when the desktop app serves it, and retries every 300 ms otherwise. Each picture has
//! the fixed size [`FRAME_BYTES`]; nothing else from the pipe is read.

use std::io::Read;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Once, PoisonError};
use std::time::Duration;

use crate::{FRAME_BYTES, PIPE_NAME};

/// How long one sample waits for a picture that is newer than the last one it sent.
const WAIT_FOR_PICTURE: Duration = Duration::from_millis(100);

struct Latest {
    picture: Option<Arc<Vec<u8>>>,
    seq: u64,
}

static LATEST: Mutex<Latest> = Mutex::new(Latest {
    picture: None,
    seq: 0,
});
static NEW_PICTURE: Condvar = Condvar::new();
static READER: Once = Once::new();

/// Start the pipe reader, once per process.
pub(crate) fn start_reader() {
    READER.call_once(|| {
        // A failed spawn leaves the camera black; the Frame Server keeps running.
        let _ = std::thread::Builder::new()
            .name("urdevice-vcam-pipe".into())
            .spawn(read_forever);
    });
}

fn read_forever() {
    loop {
        if let Ok(mut pipe) = std::fs::File::open(PIPE_NAME) {
            loop {
                let mut picture = vec![0u8; FRAME_BYTES];
                if pipe.read_exact(&mut picture).is_err() {
                    break;
                }
                publish(picture);
            }
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

fn publish(picture: Vec<u8>) {
    let mut latest = lock(&LATEST);
    latest.picture = Some(Arc::new(picture));
    latest.seq += 1;
    drop(latest);
    NEW_PICTURE.notify_all();
}

/// The picture for one sample. Waits up to [`WAIT_FOR_PICTURE`] for a picture newer than
/// `last_seen`, then returns the newest one. Black until the first picture arrives.
pub(crate) fn picture_for_sample(last_seen: &mut u64) -> Arc<Vec<u8>> {
    let guard = lock(&LATEST);
    let (guard, _) = NEW_PICTURE
        .wait_timeout_while(guard, WAIT_FOR_PICTURE, |latest| latest.seq == *last_seen)
        .unwrap_or_else(PoisonError::into_inner);
    *last_seen = guard.seq;
    guard.picture.clone().unwrap_or_else(|| Arc::new(black()))
}

/// A black YUY2 picture: luma 16, chroma 128.
fn black() -> Vec<u8> {
    [16u8, 128, 16, 128].repeat(FRAME_BYTES / 4)
}

/// Lock, ignoring poison: a panicked holder leaves the picture state valid.
fn lock(mutex: &Mutex<Latest>) -> MutexGuard<'_, Latest> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
