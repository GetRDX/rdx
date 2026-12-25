//! How a sender waits between iterations.
//!
//! By default a sender polls: it waits at most [`POLL_INTERVAL`] for signaling and then
//! checks every producer. A host that opts in with a [`SenderWake`] and runs on a media
//! library with an event descriptor waits instead for the first of native readiness, a
//! producer's wake, signaling, or the caller's next deadline, bounded by
//! [`SAFETY_CAP`].

use std::{
    future::Future,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Notify;

/// The fixed wait of a polling sender, and of an event-driven one with timed work that
/// nothing signals, such as a signaling write in flight.
pub const POLL_INTERVAL: Duration = Duration::from_millis(2);
/// The longest an event-driven sender sleeps without any deadline.
pub const SAFETY_CAP: Duration = Duration::from_millis(100);

/// Wakes an event-driven sender from any thread. Every producer the sender polls must
/// call [`SenderWake::wake`] after it has new work. A wake before the sender waits is
/// kept for its next wait.
#[derive(Clone, Default)]
pub struct SenderWake(Arc<Notify>);

impl SenderWake {
    pub fn wake(&self) {
        self.0.notify_one();
    }
}

/// What ended one wait.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WakeReason {
    /// The native event descriptor became readable.
    Native,
    /// A producer called [`SenderWake::wake`].
    Producer,
    /// Signaling arrived.
    Signal,
    /// The fixed poll interval of a polling sender.
    Poll,
    /// The next deadline, or the busy poll of an event-driven sender.
    Deadline,
    /// The safety cap of an event-driven sender with nothing scheduled.
    SafetyCap,
}

/// How a sender waits, and which bound ends the wait if nothing else does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WaitPlan {
    pub timeout: Duration,
    pub bound: WakeReason,
}

/// Plans a wait: a polling sender always waits [`POLL_INTERVAL`]; an event-driven one
/// waits until `deadline`, at most `busy` when set, and at most [`SAFETY_CAP`].
pub fn plan_wait(
    now: Instant,
    event_driven: bool,
    deadline: Option<Instant>,
    busy: Option<Duration>,
) -> WaitPlan {
    if !event_driven {
        return WaitPlan {
            timeout: POLL_INTERVAL,
            bound: WakeReason::Poll,
        };
    }
    let mut plan = WaitPlan {
        timeout: SAFETY_CAP,
        bound: WakeReason::SafetyCap,
    };
    for candidate in [
        deadline.map(|deadline| deadline.saturating_duration_since(now)),
        busy,
    ]
    .into_iter()
    .flatten()
    {
        if candidate < plan.timeout {
            plan = WaitPlan {
                timeout: candidate,
                bound: WakeReason::Deadline,
            };
        }
    }
    plan
}

/// How many waits each reason ended.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WakeCounts {
    pub native: u64,
    pub producer: u64,
    pub signal: u64,
    pub poll: u64,
    pub deadline: u64,
    pub safety_cap: u64,
}

impl WakeCounts {
    pub fn record(&mut self, reason: WakeReason) {
        let count = match reason {
            WakeReason::Native => &mut self.native,
            WakeReason::Producer => &mut self.producer,
            WakeReason::Signal => &mut self.signal,
            WakeReason::Poll => &mut self.poll,
            WakeReason::Deadline => &mut self.deadline,
            WakeReason::SafetyCap => &mut self.safety_cap,
        };
        *count = count.saturating_add(1);
    }

    pub fn total(&self) -> u64 {
        [
            self.native,
            self.producer,
            self.signal,
            self.poll,
            self.deadline,
            self.safety_cap,
        ]
        .into_iter()
        .fold(0, u64::saturating_add)
    }
}

#[cfg(unix)]
mod readiness {
    use std::os::fd::{BorrowedFd, OwnedFd};
    use tokio::io::{
        unix::{AsyncFd, AsyncFdReadyGuard},
        Interest,
    };

    /// Readiness of a duplicate of the media library's descriptor. The duplicate shares
    /// the library's pipe, so it is readable exactly when the original is, but it is
    /// ours: the registration never outlives the descriptor it watches, whenever the
    /// library closes its own. It is registered for readiness only and never read.
    pub struct Native(AsyncFd<OwnedFd>);

    /// Readiness observed before the sender drained the queue. Clearing it only after
    /// the queue is empty keeps an event queued in between from being lost.
    pub struct Ready<'a>(AsyncFdReadyGuard<'a, OwnedFd>);

    impl Ready<'_> {
        pub fn clear(mut self) {
            self.0.clear_ready();
        }
    }

    impl Native {
        pub fn register(fd: BorrowedFd<'_>) -> Option<Self> {
            let owned = fd.try_clone_to_owned().ok()?;
            // SAFETY: `owned` is a fresh duplicate that nothing else holds. The `AsyncFd`
            // takes ownership of it, so it stays open, and `OwnedFd::as_raw_fd` keeps
            // returning that number, until the `AsyncFd` deregisters it and drops it.
            unsafe { AsyncFd::register_with_interest(owned, Interest::READABLE) }
                .ok()
                .map(Self)
        }

        pub async fn readable(&self) -> Option<Ready<'_>> {
            self.0.readable().await.ok().map(Ready)
        }
    }
}

#[cfg(not(unix))]
mod readiness {
    /// Windows media libraries provide no event descriptor.
    pub enum Native {}

    pub enum Ready<'a> {
        #[allow(dead_code)]
        Never(std::marker::PhantomData<&'a ()>, Native),
    }

    impl Ready<'_> {
        pub fn clear(self) {}
    }

    impl Native {
        pub async fn readable(&self) -> Option<Ready<'_>> {
            match *self {}
        }
    }
}

pub use readiness::Ready;

/// What ended a wait: native readiness (to clear once the queue is drained), a
/// producer, or the caller's future with its output.
pub enum Woken<'a, T> {
    Native(Ready<'a>),
    Producer,
    Other(T),
}

/// Waits for whichever comes first of native readiness, a producer's wake, and the
/// caller's future, such as a bounded signaling receive.
pub struct EventWait {
    native: Option<readiness::Native>,
    wake: Option<SenderWake>,
}

impl EventWait {
    /// A polling wait, as senders use by default.
    pub fn polling() -> Self {
        Self {
            native: None,
            wake: None,
        }
    }

    /// An event-driven wait when a host opted in with `wake` and the library supplied
    /// `event_fd`; otherwise a polling wait that producers can still end early. The wait
    /// watches its own duplicate of `event_fd`, so it needs the borrow only for this call.
    #[cfg(unix)]
    pub fn new(event_fd: Option<std::os::fd::BorrowedFd<'_>>, wake: Option<SenderWake>) -> Self {
        let native = match (&wake, event_fd) {
            (Some(_), Some(fd)) => readiness::Native::register(fd),
            _ => None,
        };
        Self { native, wake }
    }

    /// Windows media libraries provide no event descriptor, so the wait polls.
    #[cfg(not(unix))]
    pub fn new(_event_fd: Option<i32>, wake: Option<SenderWake>) -> Self {
        Self { native: None, wake }
    }

    pub fn is_event_driven(&self) -> bool {
        self.native.is_some()
    }

    pub async fn wait<F: Future>(&self, other: F) -> Woken<'_, F::Output> {
        let native = async {
            match &self.native {
                Some(native) => match native.readable().await {
                    Some(ready) => ready,
                    None => std::future::pending().await,
                },
                None => std::future::pending().await,
            }
        };
        let producer = async {
            match &self.wake {
                Some(wake) => wake.0.notified().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            ready = native => Woken::Native(ready),
            () = producer => Woken::Producer,
            output = other => Woken::Other(output),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    const FAR: Duration = Duration::from_secs(10);
    /// How many wakes a timed test judges by their median.
    const ROUNDS: u32 = 40;
    /// How many times a timed test may repeat its whole measurement.
    const ATTEMPTS: u32 = 3;
    /// What a signalling thread sleeps at least, so that the wait has begun when it
    /// signals. Should it not have, the kept signal ends the wait on entry and the gap is
    /// the waiter's own lateness.
    const HEAD_START: Duration = Duration::from_millis(2);

    #[test]
    fn a_polling_sender_always_waits_the_poll_interval() {
        let now = Instant::now();
        for (deadline, busy) in [
            (None, None),
            (Some(now), None),
            (Some(now + FAR), Some(Duration::ZERO)),
        ] {
            assert_eq!(
                plan_wait(now, false, deadline, busy),
                WaitPlan {
                    timeout: POLL_INTERVAL,
                    bound: WakeReason::Poll
                }
            );
        }
    }

    #[test]
    fn an_event_driven_sender_sleeps_until_its_next_deadline_within_the_safety_cap() {
        let now = Instant::now();
        let plan = |deadline, busy| plan_wait(now, true, deadline, busy);
        assert_eq!(plan(None, None).bound, WakeReason::SafetyCap);
        assert_eq!(plan(None, None).timeout, SAFETY_CAP);
        assert_eq!(
            plan(Some(now + FAR), None),
            WaitPlan {
                timeout: SAFETY_CAP,
                bound: WakeReason::SafetyCap
            }
        );
        let soon = Duration::from_millis(30);
        assert_eq!(
            plan(Some(now + soon), None),
            WaitPlan {
                timeout: soon,
                bound: WakeReason::Deadline
            }
        );
        assert_eq!(plan(Some(now), None).timeout, Duration::ZERO);
        assert_eq!(
            plan(Some(now + soon), Some(POLL_INTERVAL)),
            WaitPlan {
                timeout: POLL_INTERVAL,
                bound: WakeReason::Deadline
            }
        );
    }

    #[test]
    fn wake_counts_total_every_reason() {
        let mut counts = WakeCounts::default();
        for reason in [
            WakeReason::Native,
            WakeReason::Producer,
            WakeReason::Signal,
            WakeReason::Poll,
            WakeReason::Deadline,
            WakeReason::SafetyCap,
        ] {
            counts.record(reason);
        }
        assert_eq!(counts.total(), 6);
        assert_eq!(counts.safety_cap, 1);
    }

    /// When a signalling thread began to signal; `None` until then.
    type Sent = Arc<Mutex<Option<Instant>>>;

    /// Runs `signal` on another thread and records when it began. The thread first sleeps
    /// the head start, and then to a different phase of the poll interval in every round.
    ///
    /// With one fixed sleep the phase would hardly vary: timer coalescing stretched about
    /// half of 6000 sleeps of 5 ms to between 6.2 and 6.3 ms. A timer started with the wait
    /// would then tick at the same distance from every wake, and one whose tick came just
    /// after that instant would look as prompt as a wake.
    fn signal_later(round: u32, signal: impl FnOnce() + Send + 'static) -> Sent {
        let delay = HEAD_START + POLL_INTERVAL * round / ROUNDS;
        let sent = Sent::default();
        let record = Arc::clone(&sent);
        std::thread::spawn(move || {
            std::thread::sleep(delay);
            *record.lock().unwrap() = Some(Instant::now());
            signal();
        });
        sent
    }

    /// How long after the signal the wait returned. Panics when the wait returned before
    /// the signal: a wake left over from before the wait ended it early, and would
    /// otherwise read as a gap of zero.
    fn gap(sent: &Sent, returned: Instant) -> Duration {
        let sent = *sent.lock().unwrap();
        sent.and_then(|sent| returned.checked_duration_since(sent))
            .expect("the wait lasted until the signal")
    }

    /// Asserts that most wakes ended the wait within a quarter of the poll interval.
    ///
    /// A failure means a wake no longer ends the wait at once: the wait notices it at a
    /// timer's next tick, as a sender that polls every 2 ms would. A timer of the poll
    /// interval or longer leaves staggered wakes waiting anything up to its period, so
    /// about a quarter of them are this quick, not most.
    ///
    /// The median is judged, not the slowest wake, because now and then the scheduler runs
    /// a signalled thread a millisecond or more late. Of 8000 wakes on a Mac under light
    /// load the median took about 60 µs and 99 % took under 420 µs, but 24 took 1 to
    /// 18 ms, and one such wake failed the earlier bound of 1 ms for every wake. The
    /// median of 20 in a row never passed 206 µs there, and a waiter that polled every
    /// 2 ms failed each of 200 runs with medians of 0.69 ms and more, so the bound lies
    /// between the two.
    ///
    /// A machine loaded by other work can still slow a whole attempt, so the measurement
    /// may run [`ATTEMPTS`] times and one attempt under the bound passes. A polling
    /// regression has a median of 0.69 ms or more in every attempt, so it fails all of them.
    fn assert_sooner_than_a_poll_could(mut measure: impl FnMut() -> Vec<Duration>) {
        let mut failures = Vec::new();
        for _ in 0..ATTEMPTS {
            let mut gaps = measure();
            gaps.sort_unstable();
            let median = gaps[gaps.len() / 2];
            if median < POLL_INTERVAL / 4 {
                return;
            }
            failures.push(format!("median {median:?} of {gaps:?}"));
        }
        panic!(
            "no attempt woke within a quarter of the poll interval: {}",
            failures.join("; ")
        );
    }

    #[test]
    fn a_producer_wakes_the_wait_sooner_than_a_poll_could() {
        let wake = SenderWake::default();
        let wait = EventWait::new(None, Some(wake.clone()));
        assert_sooner_than_a_poll_could(|| {
            let mut gaps = Vec::new();
            runtime().block_on(async {
                for round in 0..ROUNDS {
                    let waker = wake.clone();
                    let sent = signal_later(round, move || waker.wake());
                    let woken = wait.wait(tokio::time::sleep(FAR)).await;
                    let returned = Instant::now();
                    // No clock is needed for a wake that never comes: the bound ends the
                    // wait.
                    assert!(
                        matches!(woken, Woken::Producer),
                        "a producer ended the wait"
                    );
                    gaps.push(gap(&sent, returned));
                }
            });
            gaps
        });
    }

    #[test]
    fn a_wake_before_the_wait_is_kept_for_it() {
        let wake = SenderWake::default();
        let wait = EventWait::new(None, Some(wake.clone()));
        wake.wake();
        wake.wake();
        runtime().block_on(async {
            assert!(matches!(
                wait.wait(tokio::time::sleep(FAR)).await,
                Woken::Producer
            ));
            assert!(matches!(
                wait.wait(tokio::time::sleep(Duration::from_millis(5)))
                    .await,
                Woken::Other(())
            ));
        });
    }

    #[test]
    fn a_polling_wait_ends_with_the_callers_future() {
        let wait = EventWait::polling();
        assert!(!wait.is_event_driven());
        runtime().block_on(async {
            assert!(matches!(wait.wait(async { 7 }).await, Woken::Other(7)));
        });
    }

    /// Regression for S2#18: continuous producer wakes must not starve the caller's signaling
    /// future (`other`), and vice versa.
    #[test]
    fn continuous_producer_wakes_do_not_starve_other_future() {
        let wake = SenderWake::default();
        let wait = EventWait::new(None, Some(wake.clone()));
        let mut saw_producer = 0u32;
        let mut saw_other = 0u32;
        runtime().block_on(async {
            for _ in 0..64 {
                wake.wake();
                match wait.wait(std::future::ready(42)).await {
                    Woken::Producer => saw_producer += 1,
                    Woken::Other(42) => saw_other += 1,
                    Woken::Other(other) => panic!("unexpected value {other}"),
                    Woken::Native(_) => panic!("no native fd registered"),
                }
            }
        });
        assert!(
            saw_other > 0,
            "continuous producer wakes starved other future ({saw_producer} producer, 0 other)"
        );
        assert!(
            saw_producer > 0,
            "ready other future starved producer wakes (0 producer, {saw_other} other)"
        );
    }

    #[cfg(unix)]
    mod native {
        use super::*;
        use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};

        struct Pipe {
            read: OwnedFd,
            write: OwnedFd,
        }

        impl Pipe {
            fn new() -> Self {
                let mut fds = [0; 2];
                assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
                // SAFETY: pipe just opened both descriptors and nothing else holds them.
                unsafe {
                    Self {
                        read: OwnedFd::from_raw_fd(fds[0]),
                        write: OwnedFd::from_raw_fd(fds[1]),
                    }
                }
            }
            fn signal(&self) {
                assert_eq!(
                    unsafe { libc::write(self.write.as_raw_fd(), [1u8].as_ptr().cast(), 1) },
                    1
                );
            }
            fn drain(&self) {
                let mut byte = [0u8; 64];
                let read = self.read.as_raw_fd();
                unsafe {
                    let flags = libc::fcntl(read, libc::F_GETFL);
                    libc::fcntl(read, libc::F_SETFL, flags | libc::O_NONBLOCK);
                    while libc::read(read, byte.as_mut_ptr().cast(), byte.len()) > 0 {}
                }
            }
        }

        #[test]
        fn a_descriptor_waits_only_for_a_host_that_opted_in() {
            let pipe = Pipe::new();
            runtime().block_on(async {
                assert!(!EventWait::new(Some(pipe.read.as_fd()), None).is_event_driven());
                let wait = EventWait::new(Some(pipe.read.as_fd()), Some(SenderWake::default()));
                assert!(wait.is_event_driven());
            });
        }

        #[test]
        fn native_readiness_wakes_the_wait_sooner_than_a_poll_could() {
            let pipe = Arc::new(Pipe::new());
            assert_sooner_than_a_poll_could(|| {
                let mut gaps = Vec::new();
                runtime().block_on(async {
                    let wait = EventWait::new(Some(pipe.read.as_fd()), Some(SenderWake::default()));
                    for round in 0..ROUNDS {
                        let writer = Arc::clone(&pipe);
                        let sent = signal_later(round, move || writer.signal());
                        // No clock is needed for readiness that never comes: the bound
                        // ends the wait.
                        let Woken::Native(ready) = wait.wait(tokio::time::sleep(FAR)).await else {
                            panic!("expected native readiness");
                        };
                        let returned = Instant::now();
                        gaps.push(gap(&sent, returned));
                        pipe.drain();
                        ready.clear();
                        assert!(matches!(
                            wait.wait(tokio::time::sleep(Duration::from_millis(3)))
                                .await,
                            Woken::Other(())
                        ));
                    }
                });
                gaps
            });
        }

        #[test]
        fn an_event_queued_between_the_drain_and_the_clear_is_not_lost() {
            let pipe = Pipe::new();
            runtime().block_on(async {
                let wait = EventWait::new(Some(pipe.read.as_fd()), Some(SenderWake::default()));
                pipe.signal();
                let Woken::Native(ready) = wait.wait(tokio::time::sleep(FAR)).await else {
                    panic!("expected native readiness");
                };
                pipe.drain();
                pipe.signal();
                ready.clear();
                assert!(matches!(
                    wait.wait(tokio::time::sleep(FAR)).await,
                    Woken::Native(_)
                ));
            });
        }
    }
}
