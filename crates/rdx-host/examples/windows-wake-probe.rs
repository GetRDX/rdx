//! Measures the two waits the Windows host's peerless loop depends on (P4 of the Windows Direct
//! host design), on a runtime built as the host's media thread builds it: a 2 ms `tokio` sleep,
//! and the time from a producer thread's wake to the woken task running. The wake is the one
//! `rdx_media::sender_wait` uses: a `tokio::sync::Notify` that `EventWait` selects on beside the
//! caller's future, written out here so the probe links no media library. Each is measured with
//! the system timer as this process finds it and with a 1 ms request held, which tells whether
//! the host must hold one for a Direct session. Prints one JSON line of numbers per timer state.
//!
//! Run it in the session whose behavior matters (the host runs in the signed-in console
//! session): `cargo run --release -p rdx-host --example windows-wake-probe`

#[cfg(windows)]
mod measure {
    use std::{
        sync::{
            atomic::{AtomicBool, AtomicU64, Ordering},
            Arc,
        },
        time::{Duration, Instant},
    };
    use tokio::sync::Notify;

    const ITERATIONS: usize = 500;
    /// What the producer sleeps between wakes: far longer than a wake takes, so the loop is
    /// waiting when the wake comes and the time measured is the wake, not a kept permit.
    const PRODUCER_GAP: Duration = Duration::from_millis(4);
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
        fn GetCurrentProcess() -> *mut std::ffi::c_void;
        fn SetProcessInformation(
            process: *mut std::ffi::c_void,
            class: i32,
            information: *const std::ffi::c_void,
            size: u32,
        ) -> i32;
    }

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQueryTimerResolution(coarsest: *mut u32, finest: *mut u32, current: *mut u32) -> i32;
    }

    /// The system timer's current period in microseconds, 0 when Windows does not say.
    fn system_period_us() -> u32 {
        let (mut coarsest, mut finest, mut current) = (0, 0, 0);
        // SAFETY: the call writes only the three provided integers.
        let status = unsafe { NtQueryTimerResolution(&mut coarsest, &mut finest, &mut current) };
        if status == 0 {
            current / 10
        } else {
            0
        }
    }

    /// Opts this process out of Windows ignoring its timer-resolution requests: the control bit
    /// is set and the state bit is left clear, which means "honor them".
    fn honor_timer_resolution_requests() -> bool {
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

    fn summary(mut micros: Vec<u64>) -> String {
        micros.sort_unstable();
        let at = |fraction: f64| micros[((micros.len() - 1) as f64 * fraction).round() as usize];
        format!(
            "{{\"n\":{},\"p50\":{},\"p99\":{},\"max\":{}}}",
            micros.len(),
            at(0.5),
            at(0.99),
            micros[micros.len() - 1],
        )
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
    }

    fn sleeps(runtime: &tokio::runtime::Runtime) -> Vec<u64> {
        runtime.block_on(async {
            let mut micros = Vec::with_capacity(ITERATIONS);
            for _ in 0..ITERATIONS {
                let started = Instant::now();
                tokio::time::sleep(Duration::from_millis(2)).await;
                micros.push(started.elapsed().as_micros() as u64);
            }
            micros
        })
    }

    /// Wake to run: the producer stamps the time just before `notify_one`, the loop reads the
    /// clock as soon as its `select!` returns for the producer. Two wakes sent before the loop
    /// runs coalesce into one permit, so the loop ends when the producer has finished and no
    /// wake is left, not after a fixed count.
    fn wakes(runtime: &tokio::runtime::Runtime) -> Vec<u64> {
        let base = Instant::now();
        let stamp = Arc::new(AtomicU64::new(0));
        let wake = Arc::new(Notify::new());
        let finished = Arc::new(AtomicBool::new(false));
        let producer = {
            let (stamp, wake, finished) =
                (Arc::clone(&stamp), Arc::clone(&wake), Arc::clone(&finished));
            std::thread::spawn(move || {
                for _ in 0..ITERATIONS {
                    std::thread::sleep(PRODUCER_GAP);
                    stamp.store(base.elapsed().as_nanos() as u64 + 1, Ordering::Release);
                    wake.notify_one();
                }
                finished.store(true, Ordering::Release);
            })
        };
        let micros = runtime.block_on(async {
            let mut micros = Vec::with_capacity(ITERATIONS);
            loop {
                tokio::select! {
                    biased;
                    () = wake.notified() => {
                        let now = base.elapsed().as_nanos() as u64;
                        let sent = stamp.load(Ordering::Acquire).saturating_sub(1);
                        micros.push(now.saturating_sub(sent) / 1000);
                    }
                    () = tokio::time::sleep(Duration::from_millis(50)) => {
                        if finished.load(Ordering::Acquire) {
                            break;
                        }
                    }
                }
            }
            micros
        });
        producer.join().expect("producer");
        micros
    }

    fn run_state(timer: &str) {
        let runtime = runtime();
        let period = system_period_us();
        let sleeps = summary(sleeps(&runtime));
        let wakes = summary(wakes(&runtime));
        println!(
            "{{\"probe\":\"wake\",\"timer\":\"{timer}\",\"system_period_us\":{period},\"sleep_2ms_us\":{sleeps},\"wake_to_run_us\":{wakes}}}"
        );
    }

    pub fn main() {
        run_state("default");
        // SAFETY: plain value call; matched by timeEndPeriod below.
        let raised = unsafe { timeBeginPeriod(1) } == TIMERR_NOERROR;
        assert!(raised, "timeBeginPeriod(1) failed");
        assert!(
            honor_timer_resolution_requests(),
            "SetProcessInformation failed"
        );
        run_state("1ms");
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
    eprintln!("windows-wake-probe measures Windows waits only");
}
