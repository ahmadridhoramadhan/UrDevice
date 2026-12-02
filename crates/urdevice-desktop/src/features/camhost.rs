//! This computer's cameras as a webcam for other devices (#28, R17).
//!
//! The camera is the screen service with another id (`camera.v1`, see `services::webcam`), so a
//! host only has to give it pictures: [`CameraHost`] lists the cameras as "displays", and opens
//! the one a viewer picks. Its frames go through the same pipe and H.264 encoder as a shared
//! screen. The capability is watched and defaults to Always Ask: every stream is an activity
//! with the indicator and Stop on this computer (R5.4). Frames stay in memory and are only sent
//! to the device that was allowed.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use urdevice_core::CoreError;
use urdevice_core::services::Grant;
use urdevice_core::services::screen::{Capture, Display, FrameSink, ScreenHost, VideoTarget};
use urdevice_platform::features::screen::{Frame, FrameHandler};

use super::screen::{Pipeline, new_pipe, spawn_encoder};

/// What the cameras are asked for: the size a call needs, cheap to send.
const SIZE: (u32, u32) = (1280, 720);

pub(super) struct CameraHost;

impl ScreenHost for CameraHost {
    fn displays(&self) -> Vec<Display> {
        crate::camera::list()
            .into_iter()
            .map(|(id, name)| Display {
                id,
                name,
                width: 0,
                height: 0,
                primary: id == 0,
            })
            .collect()
    }

    fn start(
        &self,
        grant: &Grant,
        display_id: u32,
        target: VideoTarget,
        sink: Arc<dyn FrameSink>,
    ) -> urdevice_core::Result<Arc<dyn Capture>> {
        tracing::info!(activity = grant.activity(), "sharing this camera");
        let pipe = new_pipe(sink, target);
        spawn_encoder(&pipe)?;
        let stop = Arc::new(AtomicBool::new(false));
        let (worker_pipe, worker_stop) = (pipe.clone(), stop.clone());
        std::thread::Builder::new()
            .name("camera-capture".into())
            .spawn(move || capture(display_id, &worker_pipe, &worker_stop))
            .map_err(|_| CoreError::Refused("capture_failed".into()))?;
        Ok(Arc::new(Pipeline::new(pipe, Box::new(StopOnDrop(stop)))))
    }
}

/// Stops the capture thread when the core lets go of the capture.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Read the camera and hand every frame the pipe wants to it, until `stop`.
fn capture(index: u32, pipe: &Arc<super::screen::Pipe>, stop: &AtomicBool) {
    let mut cam = match crate::camera::open_stream(index, SIZE) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, "camera open failed");
            pipe.ended("capture_failed");
            return;
        }
    };
    let mut bad = 0u32;
    while !stop.load(Ordering::Relaxed) {
        let Ok(raw) = cam.frame() else {
            bad += 1;
            if bad > 100 {
                pipe.ended("capture_failed");
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
            continue;
        };
        bad = 0;
        if !pipe.wants() {
            continue;
        }
        if let Some((data, w, h)) = crate::camera::frame_bgra(&raw) {
            pipe.frame(Frame {
                width: w,
                height: h,
                stride: w as usize * 4,
                data,
            });
        }
    }
    let _ = cam.stop_stream();
}
