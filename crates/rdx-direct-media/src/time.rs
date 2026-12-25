//! This machine's monotonic clock in microseconds (docs/direct.md conventions). Every state machine takes the time
//! as an argument, so tests drive it with a fake clock.

/// Apple targets: `CLOCK_UPTIME_RAW`, the mach absolute time behind `rdx_desktop_host_time_us`, truncated to
/// microseconds.
#[cfg(target_vendor = "apple")]
pub fn now_us() -> i64 {
    monotonic(libc::CLOCK_UPTIME_RAW)
}

/// Apple targets: mach_absolute_time ticks (as SO_TIMESTAMP_MONOTONIC reports them) on the now_us clock.
#[cfg(target_vendor = "apple")]
pub(crate) fn mach_ticks_to_us(ticks: u64) -> i64 {
    use std::sync::OnceLock;

    #[repr(C)]
    struct Timebase {
        numer: u32,
        denom: u32,
    }
    extern "C" {
        // libc deprecates its binding in favour of the mach2 crate; the call itself is the supported API.
        fn mach_timebase_info(info: *mut Timebase) -> libc::c_int;
    }
    static TIMEBASE: OnceLock<(u64, u64)> = OnceLock::new();
    let (numer, denom) = *TIMEBASE.get_or_init(|| {
        let mut timebase = Timebase { numer: 1, denom: 1 };
        // SAFETY: writes one mach_timebase_info_data_t.
        unsafe { mach_timebase_info(&mut timebase) };
        (u64::from(timebase.numer), u64::from(timebase.denom.max(1)))
    });
    (u128::from(ticks) * u128::from(numer) / u128::from(denom) / 1000) as i64
}

/// Unix without Apple (Linux, Android): `CLOCK_MONOTONIC`.
#[cfg(all(unix, not(target_vendor = "apple")))]
pub fn now_us() -> i64 {
    monotonic(libc::CLOCK_MONOTONIC)
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)] // time_t and c_long are narrower than i64 on 32-bit targets.
fn monotonic(clock: libc::clockid_t) -> i64 {
    let mut spec = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes one timespec.
    let status = unsafe { libc::clock_gettime(clock, &mut spec) };
    debug_assert_eq!(status, 0);
    spec.tv_sec as i64 * 1_000_000 + spec.tv_nsec as i64 / 1000
}

/// Windows: `QueryPerformanceCounter`.
#[cfg(windows)]
pub fn now_us() -> i64 {
    use std::sync::OnceLock;
    use windows_sys::Win32::System::Performance::{
        QueryPerformanceCounter, QueryPerformanceFrequency,
    };

    static FREQUENCY: OnceLock<i64> = OnceLock::new();
    let frequency = *FREQUENCY.get_or_init(|| {
        let mut value = 0i64;
        // SAFETY: writes one i64.
        unsafe { QueryPerformanceFrequency(&mut value) };
        value.max(1)
    });
    let mut counter = 0i64;
    // SAFETY: writes one i64.
    unsafe { QueryPerformanceCounter(&mut counter) };
    ((counter as i128 * 1_000_000) / frequency as i128) as i64
}

/// Maps microsecond times of `now_us` onto `Instant` for `HostController::next_deadline`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct InstantBase {
    instant: std::time::Instant,
    us: i64,
}

impl InstantBase {
    pub fn now() -> Self {
        Self {
            instant: std::time::Instant::now(),
            us: now_us(),
        }
    }

    pub fn to_instant(self, at_us: i64) -> std::time::Instant {
        let offset = at_us - self.us;
        if offset >= 0 {
            self.instant + std::time::Duration::from_micros(offset as u64)
        } else {
            self.instant
                .checked_sub(std::time::Duration::from_micros(offset.unsigned_abs()))
                .unwrap_or(self.instant)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_is_monotonic_and_in_microseconds() {
        let start = now_us();
        let wall = std::time::Instant::now();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let elapsed = now_us() - start;
        let reference = wall.elapsed().as_micros() as i64;
        assert!(elapsed >= 19_000, "{elapsed}");
        assert!(
            (elapsed - reference).abs() < 5_000,
            "{elapsed} vs {reference}"
        );
        let base = InstantBase::now();
        let later = base.to_instant(base.us + 1500);
        assert_eq!(later.duration_since(base.instant).as_micros(), 1500);
        assert!(base.to_instant(base.us - 10) <= base.instant);
    }
}
