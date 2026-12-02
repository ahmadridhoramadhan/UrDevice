//! The newest picture the desktop app sent, read from the pipe on a thread of its own.
//!
//! Windows loads this DLL into more than one process, and the pipe has one reader. So the pipe
//! is read only while a stream is running ([`begin`] and [`end`]): the process that serves the
//! camera reads it, and the others leave it alone. The thread connects to the pipe when the
//! desktop app serves it, and retries every 300 ms otherwise. Each picture has the fixed size
//! [`FRAME_BYTES`]; nothing else from the pipe is read.

use std::io::Read;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Once, PoisonError};
use std::time::Duration;

use crate::{FRAME_BYTES, PIPE_NAME};

/// The newest picture, or `None` before the first one arrives.
static LATEST: Mutex<Option<Arc<Vec<u8>>>> = Mutex::new(None);

/// How many streams are running in this process.
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

static READER: Once = Once::new();

/// A stream started: read the pipe. The reader thread starts the first time.
pub(crate) fn begin() {
    ACTIVE.fetch_add(1, Ordering::SeqCst);
    READER.call_once(|| {
        // A failed spawn leaves the camera black; the Frame Server keeps running.
        let _ = std::thread::Builder::new()
            .name("urdevice-vcam-pipe".into())
            .spawn(read_forever);
    });
}

/// A stream stopped. When none is left, the reader lets go of the pipe.
pub(crate) fn end() {
    let _ = ACTIVE.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
}

fn streaming() -> bool {
    ACTIVE.load(Ordering::SeqCst) > 0
}

fn read_forever() {
    loop {
        if !streaming() {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        if let Ok(mut pipe) = std::fs::File::open(PIPE_NAME) {
            // The pipe is released after the first picture that arrives once no stream runs.
            while streaming() {
                let mut picture = vec![0u8; FRAME_BYTES];
                if pipe.read_exact(&mut picture).is_err() {
                    break;
                }
                *lock(&LATEST) = Some(Arc::new(picture));
            }
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// The newest picture, at once. Black until the first picture arrives.
pub(crate) fn latest_picture() -> Arc<Vec<u8>> {
    lock(&LATEST).clone().unwrap_or_else(|| Arc::new(black()))
}

/// A black YUY2 picture: luma 16, chroma 128.
fn black() -> Vec<u8> {
    [16u8, 128, 16, 128].repeat(FRAME_BYTES / 4)
}

/// Lock, ignoring poison: a panicked holder leaves the picture valid.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_picture_is_black_until_one_arrives() {
        let picture = black();
        assert_eq!(picture.len(), FRAME_BYTES);
        assert_eq!(&picture[..4], &[16, 128, 16, 128]);
    }

    #[test]
    fn ending_more_often_than_beginning_does_not_wrap() {
        end();
        end();
        assert!(!streaming());
    }
}
