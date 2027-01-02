pub mod firewall;

#[cfg(feature = "capture")]
mod capture_impl {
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

    #[cfg(windows)]
    unsafe extern "C" {
        fn rdx_enable_per_monitor_dpi() -> i32;
    }

    pub fn enable_per_monitor_dpi() -> Result<(), DesktopError> {
        #[cfg(windows)]
        {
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
}

#[cfg(all(feature = "capture", not(windows)))]
pub use capture_impl::Capture;
#[cfg(feature = "capture")]
pub use capture_impl::{
    enable_per_monitor_dpi, BgraFrame, DesktopError, Geometry, MAX_DIMENSION, MAX_PIXELS,
};

#[cfg(feature = "capture")]
pub mod annexb;
#[cfg(all(feature = "capture", any(windows, test)))]
pub mod app_window;
#[cfg(feature = "capture")]
pub mod audio_loopback;
#[cfg(all(feature = "capture", windows))]
pub mod capture_size;
#[cfg(feature = "capture")]
pub mod cursor;
#[cfg(feature = "capture")]
pub mod direct;
#[cfg(all(feature = "capture", windows))]
pub mod direct_encoder;
#[cfg(all(feature = "capture", windows))]
pub mod direct_support;
#[cfg(feature = "capture")]
pub mod keymap;
#[cfg(all(feature = "capture", any(windows, test)))]
mod mouse;
#[cfg(feature = "capture")]
pub mod obu;
#[cfg(all(feature = "capture", any(windows, test)))]
mod outputs;
#[cfg(feature = "capture")]
pub mod virtual_mic;
#[cfg(all(feature = "capture", windows))]
pub use outputs::{is_desktop_shared, list as list_outputs, Output, OutputKey};
#[cfg(all(feature = "capture", any(windows, test)))]
mod recovery;
#[cfg(all(feature = "capture", windows))]
mod snapshot;
#[cfg(all(feature = "capture", windows))]
pub use snapshot::{snapshot_primary, Snapshot, SnapshotError};
#[cfg(all(feature = "capture", any(windows, test)))]
mod timer;
#[cfg(all(feature = "capture", any(windows, test)))]
mod wheel;
#[cfg(all(feature = "capture", windows))]
mod windows;
#[cfg(all(feature = "capture", windows))]
pub use windows::{Capture, DirectFeed, Display, DisplayBinding, Pointed};
#[cfg(all(feature = "capture", windows))]
mod public_input;
#[cfg(all(feature = "capture", windows))]
pub use public_input::{
    BoundInput, CaptureBinding, Lease, LeaseFence, PublicDesktopIdentity, PublicInputWorker,
};

#[cfg(all(feature = "capture", windows, feature = "test-input"))]
mod input;
#[cfg(all(feature = "capture", windows, feature = "test-input"))]
pub use input::InputLease;

#[cfg(all(test, feature = "capture"))]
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
