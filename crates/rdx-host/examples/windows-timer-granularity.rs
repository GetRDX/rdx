//! Measures how long short waits really take on this Windows machine, before and after
//! raising the timer resolution, so the host only ships a timer change that makes a difference.
//!
//! Run in the session whose behavior matters (the host runs in the signed-in console session):
//! `cargo run --example windows-timer-granularity --features windows-owned-session`

#[cfg(windows)]
mod measure {
    use std::{
        ffi::c_void,
        sync::{Condvar, Mutex},
        time::{Duration, Instant},
    };

    const ITERATIONS: usize = 500;
    /// The stock Windows timer period is 15.625 ms; a finer one before this process asks
    /// means another process or policy already holds a request.
    const STOCK_PERIOD_US: u32 = 15_000;
    const TIMERR_NOERROR: u32 = 0;
    const PROCESS_POWER_THROTTLING: i32 = 4;
    const PROCESS_POWER_THROTTLING_CURRENT_VERSION: u32 = 1;
    const PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION: u32 = 4;

    #[repr(C)]
    struct PowerThrottlingState {
        version: u32,
        control_mask: u32,
        state_mask: u32,
    }

    #[link(name = "winmm")]
    unsafe extern "system" {
        fn timeBeginPeriod(period: u32) -> u32;
        fn timeEndPeriod(period: u32) -> u32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn SetProcessInformation(
            process: *mut c_void,
            class: i32,
            information: *const c_void,
            size: u32,
        ) -> i32;
    }

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQueryTimerResolution(coarsest: *mut u32, finest: *mut u32, current: *mut u32) -> i32;
    }

    /// The system timer's current period in microseconds. Since Windows 10 2004 this is the
    /// finest period any process requested, which a process that asked for none may not get.
    fn system_period_us() -> Option<u32> {
        let (mut coarsest, mut finest, mut current) = (0, 0, 0);
        // SAFETY: the call writes only the three provided integers.
        let status = unsafe { NtQueryTimerResolution(&mut coarsest, &mut finest, &mut current) };
        (status == 0).then_some(current / 10)
    }

    fn percentile(sorted: &[Duration], fraction: f64) -> Duration {
        let index = ((sorted.len() - 1) as f64 * fraction).round() as usize;
        sorted[index]
    }

    fn report(setting: &str, wait: &str, mut samples: Vec<Duration>) {
        samples.sort_unstable();
        let micros = |duration: Duration| duration.as_micros();
        println!(
            "{setting:<28} {wait:<28} p50 {:>6} us  p99 {:>6} us  max {:>6} us",
            micros(percentile(&samples, 0.5)),
            micros(percentile(&samples, 0.99)),
            micros(*samples.last().expect("samples")),
        );
    }

    fn timed(mut wait: impl FnMut()) -> Vec<Duration> {
        (0..ITERATIONS)
            .map(|_| {
                let started = Instant::now();
                wait();
                started.elapsed()
            })
            .collect()
    }

    fn run_setting(setting: &str) -> Option<u32> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime");
        let tokio_samples = runtime.block_on(async {
            let mut samples = Vec::with_capacity(ITERATIONS);
            for _ in 0..ITERATIONS {
                let started = Instant::now();
                tokio::time::sleep(Duration::from_millis(2)).await;
                samples.push(started.elapsed());
            }
            samples
        });
        report(setting, "tokio sleep 2 ms", tokio_samples);
        let pair = (Mutex::new(()), Condvar::new());
        report(
            setting,
            "Condvar::wait_timeout 2 ms",
            timed(|| {
                let guard = pair.0.lock().expect("lock");
                let _ = pair
                    .1
                    .wait_timeout(guard, Duration::from_millis(2))
                    .expect("wait");
            }),
        );
        report(
            setting,
            "thread::sleep 1 ms",
            timed(|| std::thread::sleep(Duration::from_millis(1))),
        );
        let period = system_period_us();
        println!(
            "{setting:<28} system timer period {} us",
            period.map_or_else(|| "unknown".into(), |us| us.to_string())
        );
        period
    }

    fn ignore_timer_throttling() -> bool {
        let state = PowerThrottlingState {
            version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            control_mask: PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
            state_mask: 0,
        };
        // SAFETY: the pseudo handle needs no closing and the struct outlives the call.
        unsafe {
            SetProcessInformation(
                GetCurrentProcess(),
                PROCESS_POWER_THROTTLING,
                (&state as *const PowerThrottlingState).cast(),
                size_of::<PowerThrottlingState>() as u32,
            ) != 0
        }
    }

    pub fn main() {
        println!("{ITERATIONS} iterations per wait");
        if run_setting("(a) default").is_some_and(|us| us < STOCK_PERIOD_US) {
            println!(
                "(a) is not a stock baseline: a finer timer was already held before this process \
                 asked, so (b) and (c) cannot show the effect of raising it"
            );
        }
        // SAFETY: plain value call; matched by timeEndPeriod below.
        let raised = unsafe { timeBeginPeriod(1) } == TIMERR_NOERROR;
        assert!(raised, "timeBeginPeriod(1) failed");
        run_setting("(b) timeBeginPeriod(1)");
        assert!(ignore_timer_throttling(), "SetProcessInformation failed");
        run_setting("(c) (b) + ignore throttling");
        // SAFETY: matches the successful timeBeginPeriod above.
        unsafe { timeEndPeriod(1) };
    }
}

#[cfg(windows)]
fn main() {
    measure::main();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("windows-timer-granularity measures Windows timers only");
}
