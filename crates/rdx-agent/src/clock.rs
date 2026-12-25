//! The time the tools pace and wait by. Production sleeps for real; the tests give the
//! tools a clock that only moves when something sleeps or waits on it.

use std::time::{Duration, Instant};

pub(crate) trait Clock: Send {
    /// Time since a fixed start.
    fn now(&self) -> Duration;
    fn sleep(&self, duration: Duration);
}

pub(crate) struct SystemClock;

fn start() -> Instant {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    *START.get_or_init(Instant::now)
}

impl Clock for SystemClock {
    fn now(&self) -> Duration {
        start().elapsed()
    }

    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}
