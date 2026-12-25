#[cfg(any(windows, test))]
use crate::media_primitives::video_frame::VideoFrame;
#[cfg(any(windows, test))]
use rdx_win_desktop::{BgraFrame, DesktopError};
#[cfg(windows)]
use rdx_win_desktop::{Capture, CaptureBinding, Geometry};
#[cfg(windows)]
use std::time::Duration;
#[cfg(any(windows, test))]
use std::time::Instant;

/// The rate a Windows host starts Desktop Duplication's CPU frames at, which its preflight and
/// a session's capture start with. Direct media samples on the GPU at the output's refresh,
/// up to 240 fps (`rdx_win_desktop::direct::direct_frame_rate`).
pub const CAPTURE_FRAMES_PER_SECOND: u8 = 30;

#[cfg(windows)]
pub struct WindowsCaptureFrames {
    capture: Capture,
    geometry: Geometry,
    started: Instant,
    last_sequence: u64,
    last_timestamp_us: i64,
    first_binding: Option<CaptureBinding>,
}

#[cfg(windows)]
impl WindowsCaptureFrames {
    pub fn start(frames_per_second: u8) -> Result<Self, DesktopError> {
        let started = Instant::now();
        let capture = Capture::start(frames_per_second)?;
        Ok(Self {
            geometry: capture.geometry(),
            capture,
            started,
            last_sequence: 0,
            last_timestamp_us: 0,
            first_binding: None,
        })
    }

    pub fn next(&mut self, timeout: Duration) -> Result<Option<VideoFrame>, DesktopError> {
        let Some(frame) = self.capture.next(timeout)? else {
            return Ok(None);
        };
        if frame.geometry != self.geometry || frame.sequence <= self.last_sequence {
            return Err(DesktopError::Invalidated);
        }
        let sequence = frame.sequence;
        let timestamp_us = self.timestamp(frame.captured_at)?;
        let first_binding = if self.last_sequence == 0 {
            Some(self.capture.binding_after_frame(&frame)?)
        } else {
            None
        };
        let converted = frame_to_video(frame, timestamp_us)?;
        if let Some(binding) = first_binding {
            self.first_binding = Some(binding);
        }
        self.last_sequence = sequence;
        Ok(Some(converted))
    }

    /// Strictly increasing microseconds since capture start.
    fn timestamp(&mut self, captured_at: Instant) -> Result<i64, DesktopError> {
        let elapsed = captured_at
            .checked_duration_since(self.started)
            .ok_or(DesktopError::Invalidated)?
            .as_micros()
            .min(i64::MAX as u128) as i64;
        self.last_timestamp_us = elapsed.max(self.last_timestamp_us.saturating_add(1));
        Ok(self.last_timestamp_us)
    }

    pub fn take_first_binding(&mut self) -> Option<CaptureBinding> {
        self.first_binding.take()
    }

    pub fn stop(&mut self) -> Result<(), DesktopError> {
        self.capture.stop()
    }
}

#[cfg(any(windows, test))]
fn frame_to_video(frame: BgraFrame, timestamp_us: i64) -> Result<VideoFrame, DesktopError> {
    let byte_len = frame.geometry.byte_len()?;
    if frame.pixels.len() != byte_len {
        return Err(DesktopError::Dimensions);
    }
    let stride = frame
        .geometry
        .width
        .checked_mul(4)
        .ok_or(DesktopError::Dimensions)?;
    Ok(VideoFrame {
        bytes: frame.pixels,
        width: frame.geometry.width,
        height: frame.geometry.height,
        stride,
        timestamp_us,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_win_desktop::Geometry;

    #[test]
    fn maps_owned_bgra_frame_without_changing_pixels() {
        let geometry = Geometry {
            width: 2,
            height: 1,
            left: -20,
            top: 10,
        };
        let pixels = vec![1, 2, 3, 255, 4, 5, 6, 255];
        let video = frame_to_video(
            BgraFrame {
                geometry,
                sequence: 7,
                captured_at: Instant::now(),
                pixels: pixels.clone(),
            },
            42,
        )
        .unwrap();
        assert_eq!((video.width, video.height, video.stride), (2, 1, 8));
        assert_eq!(video.timestamp_us, 42);
        assert_eq!(video.bytes, pixels);
    }

    #[test]
    fn rejects_truncated_frame() {
        let result = frame_to_video(
            BgraFrame {
                geometry: Geometry {
                    width: 2,
                    height: 1,
                    left: 0,
                    top: 0,
                },
                sequence: 1,
                captured_at: Instant::now(),
                pixels: vec![0; 7],
            },
            1,
        );
        assert!(matches!(result, Err(DesktopError::Dimensions)));
    }
}
