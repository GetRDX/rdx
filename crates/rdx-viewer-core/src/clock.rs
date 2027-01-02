//! The core's one clock.
//!
//! Every stage of a frame is stamped on it: the Direct endpoint stamps receipt and
//! completion with `rdx_direct_media::now_us`, and a presenter stamps decode and present
//! with [`rdx_viewer_now_us`], which is that very clock. On Apple platforms it is
//! `CLOCK_UPTIME_RAW` in microseconds, read as it is and never as a time since the process
//! started: it is the clock a display stamps its refreshes on (mach absolute time), and two
//! readers of the system's own value still agree after the computer has slept, where a
//! reader that counted from its own start would not agree with anything. Elsewhere it is
//! the platform's monotonic clock.

use std::time::Duration;

pub(crate) fn now_us() -> i64 {
    #[cfg(feature = "media")]
    {
        rdx_direct_media::now_us()
    }
    #[cfg(not(feature = "media"))]
    {
        use std::sync::OnceLock;
        use std::time::Instant;
        static ORIGIN: OnceLock<Instant> = OnceLock::new();
        i64::try_from(ORIGIN.get_or_init(Instant::now).elapsed().as_micros()).unwrap_or(i64::MAX)
    }
}

pub(crate) fn now() -> Duration {
    Duration::from_micros(u64::try_from(now_us()).unwrap_or(0))
}

#[cfg(feature = "media")]
#[no_mangle]
pub extern "C" fn rdx_viewer_now_us() -> i64 {
    now_us()
}

#[cfg(all(test, unix, feature = "media"))]
mod tests {
    use super::rdx_viewer_now_us;

    /// A presenter refuses an owner's clock that is a second away from the display's, and
    /// one a little off makes a frame's stages disagree. The display's clock is the
    /// system's, read absolutely, so the exported clock is compared with that by name. A
    /// clock that counts from the process's start reads seconds here and fails by the
    /// computer's whole uptime.
    #[test]
    fn the_exported_clock_is_the_systems_monotonic_clock_read_absolutely() {
        #[cfg(target_vendor = "apple")]
        let clock = libc::CLOCK_UPTIME_RAW;
        #[cfg(not(target_vendor = "apple"))]
        let clock = libc::CLOCK_MONOTONIC;
        let system_us = || {
            let mut spec = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // SAFETY: clock_gettime writes one timespec.
            assert_eq!(unsafe { libc::clock_gettime(clock, &mut spec) }, 0);
            #[allow(clippy::unnecessary_cast)] // time_t and c_long differ by target.
            let micros = spec.tv_sec as i64 * 1_000_000 + spec.tv_nsec as i64 / 1000;
            micros
        };
        let before = system_us();
        let exported = rdx_viewer_now_us();
        let after = system_us();
        assert!(
            (before..=after).contains(&exported),
            "{before} <= {exported} <= {after}"
        );
    }
}
