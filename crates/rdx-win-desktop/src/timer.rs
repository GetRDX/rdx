//! Fine system timer resolution while desktop capture runs.
//!
//! Windows rounds short waits up to the system timer period, 15.6 ms by default. The media
//! loop's 2 ms receive wait and the capture thread's frame pacing would then wake on that grid,
//! delaying viewer input and new frames by up to a full period. Capture holds a 1 ms request
//! for as long as it runs.

/// Raises and restores the timer resolution this process asks Windows for.
pub(crate) trait TimerControl {
    /// Requests the fine resolution; false when Windows refused it.
    fn raise(&self) -> bool;
    /// Ends one successful request.
    fn restore(&self);
}

/// Holds a fine timer request until dropped.
pub(crate) struct FineTimer<C: TimerControl> {
    control: C,
    raised: bool,
}

impl<C: TimerControl> FineTimer<C> {
    /// Asks for the fine resolution. A refusal leaves the default resolution: slower wake-ups
    /// but correct capture, so it never fails the session.
    pub(crate) fn hold(control: C) -> Self {
        let raised = control.raise();
        Self { control, raised }
    }
}

impl<C: TimerControl> Drop for FineTimer<C> {
    fn drop(&mut self) {
        if self.raised {
            self.control.restore();
        }
    }
}

#[cfg(windows)]
pub(crate) use system::SystemTimer;

#[cfg(windows)]
mod system {
    use super::TimerControl;
    use std::ffi::c_void;

    const PERIOD_MS: u32 = 1;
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

    /// The process-wide Windows timer request.
    pub(crate) struct SystemTimer;

    /// Windows 11 may ignore the timer request of a process with no visible window, which the
    /// host is. Opting out of that throttling is process-scoped and has no effect once no request
    /// is held, so it is not undone; older Windows builds reject the flag and still honor the
    /// request.
    fn keep_timer_requests_honored() {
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
            );
        }
    }

    impl TimerControl for SystemTimer {
        fn raise(&self) -> bool {
            keep_timer_requests_honored();
            // SAFETY: plain value call; FineTimer ends it exactly once when it succeeded.
            unsafe { timeBeginPeriod(PERIOD_MS) == TIMERR_NOERROR }
        }

        fn restore(&self) {
            // SAFETY: ends the one successful timeBeginPeriod made by raise.
            unsafe { timeEndPeriod(PERIOD_MS) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Clone)]
    struct Recorder {
        calls: Rc<RefCell<Vec<&'static str>>>,
        is_granted: bool,
    }

    impl Recorder {
        fn new(is_granted: bool) -> Self {
            Self {
                calls: Rc::default(),
                is_granted,
            }
        }

        fn calls(&self) -> Vec<&'static str> {
            self.calls.borrow().clone()
        }
    }

    impl TimerControl for Recorder {
        fn raise(&self) -> bool {
            self.calls.borrow_mut().push("raise");
            self.is_granted
        }

        fn restore(&self) {
            self.calls.borrow_mut().push("restore");
        }
    }

    #[test]
    fn holding_raises_once_and_dropping_restores_once() {
        let recorder = Recorder::new(true);
        let timer = FineTimer::hold(recorder.clone());
        assert_eq!(recorder.calls(), ["raise"]);
        drop(timer);
        assert_eq!(recorder.calls(), ["raise", "restore"]);
    }

    #[test]
    fn a_refused_request_is_never_ended() {
        let recorder = Recorder::new(false);
        drop(FineTimer::hold(recorder.clone()));
        assert_eq!(recorder.calls(), ["raise"]);
    }

    #[cfg(windows)]
    #[test]
    fn the_system_timer_request_is_granted() {
        let timer = FineTimer::hold(SystemTimer);
        assert!(timer.raised);
    }

    #[test]
    fn unwinding_restores_the_resolution() {
        let recorder = Recorder::new(true);
        let held = recorder.clone();
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _timer = FineTimer::hold(held);
            panic!("capture failed");
        }));
        assert!(unwound.is_err());
        assert_eq!(recorder.calls(), ["raise", "restore"]);
    }
}
