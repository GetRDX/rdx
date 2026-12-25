use std::fmt;
#[cfg(not(windows))]
use std::time::Duration;
use std::time::Instant;

pub const MAX_DIMENSION: u32 = 8192;
pub const MAX_PIXELS: u64 = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Geometry {
    pub width: u32,
    pub height: u32,
    pub left: i32,
    pub top: i32,
}

impl Geometry {
    pub fn byte_len(self) -> Result<usize, DesktopError> {
        let pixels = u64::from(self.width) * u64::from(self.height);
        if self.width == 0
            || self.height == 0
            || self.width > MAX_DIMENSION
            || self.height > MAX_DIMENSION
            || pixels > MAX_PIXELS
        {
            return Err(DesktopError::Dimensions);
        }
        usize::try_from(pixels * 4).map_err(|_| DesktopError::Dimensions)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DesktopError {
    Unavailable,
    Invalidated,
    Dimensions,
    WorkerStopped,
    CleanupUncertain,
    UnsupportedInput,
}

impl fmt::Display for DesktopError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unavailable => "interactive Windows desktop is unavailable",
            Self::Invalidated => "desktop or primary display changed",
            Self::Dimensions => "primary display exceeds the frame bound",
            Self::WorkerStopped => "desktop worker stopped",
            Self::CleanupUncertain => "input release could not be confirmed",
            Self::UnsupportedInput => "physical key has no Windows scan code mapping",
        })
    }
}

impl std::error::Error for DesktopError {}

#[derive(Debug)]
pub struct BgraFrame {
    pub geometry: Geometry,
    pub sequence: u64,
    pub captured_at: Instant,
    pub pixels: Vec<u8>,
}

pub mod annexb;
// One application's window in place of the desktop (the app-stream design): its rules, and on
// Windows the reads and moves of the windows they rest on.
#[cfg(any(windows, test))]
pub mod app_window;
pub mod audio_loopback;
#[cfg(windows)]
pub mod capture_size;
pub mod cursor;
pub mod direct;
#[cfg(windows)]
pub mod direct_encoder;
#[cfg(windows)]
pub mod direct_support;
pub mod firewall;
pub mod keymap;
pub mod virtual_mic;
// A guest's pointer: what one message posts, in order (the pointer-lock scope, §2.7).
#[cfg(any(windows, test))]
mod mouse;
pub mod obu;
#[cfg(any(windows, test))]
mod outputs;
#[cfg(windows)]
pub use outputs::{is_desktop_shared, list as list_outputs, Output, OutputKey};
#[cfg(any(windows, test))]
mod recovery;
#[cfg(windows)]
mod snapshot;
#[cfg(windows)]
pub use snapshot::{snapshot_primary, Snapshot, SnapshotError};
#[cfg(any(windows, test))]
mod timer;
#[cfg(any(windows, test))]
mod wheel;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{Capture, DirectFeed, Display, DisplayBinding, Pointed};
#[cfg(windows)]
mod public_input;
#[cfg(windows)]
pub use public_input::{
    BoundInput, CaptureBinding, Lease, LeaseFence, PublicDesktopIdentity, PublicInputWorker,
};

#[cfg(all(windows, feature = "test-input"))]
mod input;
#[cfg(all(windows, feature = "test-input"))]
pub use input::InputLease;

#[cfg(windows)]
unsafe extern "C" {
    fn rdx_enable_per_monitor_dpi() -> i32;
}

/// Makes this process per-monitor DPI aware (v2 when Windows still allows the
/// choice) so desktop capture, cursor queries, and `SendInput` all use physical
/// pixels on scaled displays. A process already fixed at per-monitor v1 is
/// accepted. Call it before any window, capture, or input work.
pub fn enable_per_monitor_dpi() -> Result<(), DesktopError> {
    #[cfg(windows)]
    {
        // SAFETY: the native call takes no arguments and only changes process DPI mode.
        if unsafe { rdx_enable_per_monitor_dpi() } == 1 {
            return Ok(());
        }
        Err(DesktopError::Unavailable)
    }
    #[cfg(not(windows))]
    Ok(())
}

#[cfg(not(windows))]
pub struct Capture;

#[cfg(not(windows))]
impl Capture {
    pub fn start(_frames_per_second: u8) -> Result<Self, DesktopError> {
        Err(DesktopError::Unavailable)
    }

    pub fn next(&self, _timeout: Duration) -> Result<Option<BgraFrame>, DesktopError> {
        Err(DesktopError::Unavailable)
    }

    pub fn stop(&mut self) -> Result<(), DesktopError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn per_monitor_dpi_awareness_is_idempotent() {
        assert_eq!(enable_per_monitor_dpi(), Ok(()));
        assert_eq!(
            enable_per_monitor_dpi(),
            Ok(()),
            "an already-set v2 mode is accepted"
        );
    }

    #[test]
    fn frame_bound_rejects_overlarge_geometry() {
        assert_eq!(
            Geometry {
                width: 8192,
                height: 8192,
                left: 0,
                top: 0
            }
            .byte_len(),
            Err(DesktopError::Dimensions)
        );
        assert_eq!(
            Geometry {
                width: 3840,
                height: 2160,
                left: -3840,
                top: 0
            }
            .byte_len(),
            Ok(33_177_600)
        );
    }
}
