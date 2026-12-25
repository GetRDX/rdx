//! The saved guest Direct P2P setting (`guest-direct-p2p.json`) in a running Mac or Windows host,
//! mirrored on `audio_setting.rs` / `media_route.rs`.
//!
//! Each second, away from the host's main loop, this runtime reads the installed setting
//! (`rdx_session::access::guest_p2p::installed()`), puts changes into effect on `GuestHost` via
//! `set_direct_p2p`, and saves the host's word (`GuestDirectP2pState::{On, Off}`) to
//! `host-access-report.json` (`report_guest_direct_p2p`).
//!
//! Ordering invariants (fail-closed):
//! - Starts `Off` (`allow = false`) and announces `Off` immediately before reading anything.
//! - Narrowing (`On -> Off`, unreadable, or a read that exceeds [`SETTING_WAIT`]) takes effect
//!   first (`apply(false)`), and `Off` is reported after.
//! - Widening (`Off -> On`) is reported first (`On` saved to the report), and `apply(true)` is
//!   called only once that save succeeded. While the save fails, Direct P2P stays off.

use rdx_session::{
    access::{guest_p2p::GuestDirectP2pSetting, GuestDirectP2pState},
    HostInstance,
};
use std::{sync::Arc, time::Duration};
use tokio::{sync::watch, task::JoinHandle, time::Instant};

/// How often the saved setting is read.
const SETTING_READ: Duration = Duration::from_secs(1);
/// How long one read may take before the setting counts as unreadable (fail-closed `false`).
const SETTING_WAIT: Duration = Duration::from_secs(1);
/// How long a report that could not be saved waits before it is saved again.
const REPORT_RETRY: Duration = Duration::from_secs(1);
/// How long the initial `Off` report announcement waits before returning into the polling loop.
const ANNOUNCE_WAIT: Duration = Duration::from_secs(2);
/// Polling cadence of the background loop.
const POLL_TURN: Duration = Duration::from_millis(50);

/// What the runtime reads and writes outside itself. A running host uses [`Installed`].
pub(crate) trait Places: Send + Sync + 'static {
    /// Reads the saved `guest-direct-p2p.json` setting (blocking disk I/O).
    fn read(&self) -> GuestDirectP2pSetting;
    /// Saves the host's `guest_direct_p2p` word to `host-access-report.json` (blocking disk I/O).
    fn report(&self, word: GuestDirectP2pState) -> bool;
}

/// The installed channel's `guest-direct-p2p.json` setting and `host-access-report.json` report.
pub(crate) struct Installed {
    instance: HostInstance,
}

impl Installed {
    pub(crate) fn new(instance: HostInstance) -> Self {
        Self { instance }
    }
}

impl Places for Installed {
    fn read(&self) -> GuestDirectP2pSetting {
        rdx_session::access::guest_p2p::installed()
    }

    fn report(&self, word: GuestDirectP2pState) -> bool {
        rdx_session::access::report_guest_direct_p2p(&self.instance, word)
    }
}

/// Callback that puts the live Direct P2P consent flag into effect on `GuestHost`.
pub(crate) type Apply = Box<dyn Fn(bool) + Send + Sync>;

/// Live polling & reporting state machine for `guest-direct-p2p.json`.
pub(crate) struct GuestP2pRuntime<P: Places> {
    places: Arc<P>,
    apply: Apply,
    /// Whether `apply(true)` is currently in effect on the host.
    applied: bool,
    reading: Option<JoinHandle<GuestDirectP2pSetting>>,
    /// Whether the in-flight read exceeded [`SETTING_WAIT`] and was treated as unreadable.
    is_given_up: bool,
    /// When the current or last read began.
    began: Option<Instant>,
    /// Whether the last valid read asked for Direct P2P to be on.
    wants_on: bool,
    /// The word last confirmed saved in the report.
    saved: Option<GuestDirectP2pState>,
    saving: Option<(GuestDirectP2pState, JoinHandle<bool>)>,
    /// Earliest time to retry a failed report save.
    not_before: Instant,
}

impl<P: Places> GuestP2pRuntime<P> {
    pub(crate) fn new(places: P, apply: Apply) -> Self {
        apply(false);
        Self {
            places: Arc::new(places),
            apply,
            applied: false,
            reading: None,
            is_given_up: false,
            began: None,
            wants_on: false,
            saved: None,
            saving: None,
            not_before: Instant::now(),
        }
    }

    /// What the host's report should say now: `On` as soon as the setting was read as on (before
    /// `apply(true)`), and `Off` once `wants_on` is false and `apply(false)` has been called.
    pub(crate) fn word(&self) -> GuestDirectP2pState {
        if self.wants_on || self.applied {
            GuestDirectP2pState::On
        } else {
            GuestDirectP2pState::Off
        }
    }

    /// Announces the initial fail-closed `Off` word, waiting up to `wait` for the first save.
    pub(crate) async fn announce(&mut self, wait: Duration) {
        let word = self.word();
        let places = Arc::clone(&self.places);
        let mut save = tokio::task::spawn_blocking(move || places.report(word));
        match tokio::time::timeout(wait, &mut save).await {
            Ok(saved) => self.took_save(word, saved.unwrap_or(false)),
            Err(_) => self.saving = Some((word, save)),
        }
    }

    /// One polling turn: checks in-flight reads, starts the next read when due, and reconciles
    /// the report and `GuestHost::set_direct_p2p`.
    pub(crate) async fn poll(&mut self) {
        self.follow_setting().await;
        self.follow_report().await;
    }

    async fn follow_setting(&mut self) {
        let now = Instant::now();
        let since_began = self.began.map(|began| now - began);
        let has_passed = |time: Duration| since_began.is_some_and(|since| since >= time);
        match self.reading.take() {
            Some(read) if read.is_finished() => {
                match (read.await, std::mem::take(&mut self.is_given_up)) {
                    (Ok(setting), false) => self.take_setting(setting),
                    _ => self.take_setting(GuestDirectP2pSetting::Unreadable),
                }
            }
            Some(read) => {
                if has_passed(SETTING_WAIT) && !self.is_given_up {
                    self.is_given_up = true;
                    self.take_setting(GuestDirectP2pSetting::Unreadable);
                }
                self.reading = Some(read);
            }
            None if self.began.is_none() || has_passed(SETTING_READ) => {
                let places = Arc::clone(&self.places);
                self.reading = Some(tokio::task::spawn_blocking(move || places.read()));
                self.began = Some(now);
            }
            None => {}
        }
    }

    fn take_setting(&mut self, setting: GuestDirectP2pSetting) {
        self.wants_on = setting.is_allowed();
        if !self.wants_on && self.applied {
            (self.apply)(false);
            self.applied = false;
        }
    }

    fn took_save(&mut self, word: GuestDirectP2pState, is_saved: bool) {
        self.saved = is_saved.then_some(word);
        if !is_saved {
            self.not_before = Instant::now() + REPORT_RETRY;
        }
    }

    async fn follow_report(&mut self) {
        if let Some((word, save)) = self.saving.take_if(|(_, save)| save.is_finished()) {
            let is_saved = save.await.unwrap_or(false);
            self.took_save(word, is_saved);
        }
        let is_said_on = self.saving.is_none() && self.saved == Some(GuestDirectP2pState::On);
        if self.wants_on && is_said_on && !self.applied {
            (self.apply)(true);
            self.applied = true;
        }
        let word = self.word();
        let is_idle = self.saving.is_none() && Instant::now() >= self.not_before;
        if is_idle && self.saved != Some(word) {
            let places = Arc::clone(&self.places);
            let save = tokio::task::spawn_blocking(move || places.report(word));
            self.saving = Some((word, save));
        }
    }
}

/// Self-contained background runner for [`GuestP2pRuntime`] owned by `GuestLinks` on macOS and
/// Windows. Dropping or stopping it signals the thread to exit cleanly without blocking.
pub(crate) struct GuestP2pRunner {
    stop: watch::Sender<bool>,
}

impl GuestP2pRunner {
    pub(crate) fn start(instance: HostInstance, apply: Apply) -> Option<Self> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()?;
        let (stop, mut stopped) = watch::channel(false);
        std::thread::Builder::new()
            .name("rdx-guest-p2p-setting".into())
            .spawn(move || {
                rt.block_on(async move {
                    let mut runtime = GuestP2pRuntime::new(Installed::new(instance), apply);
                    runtime.announce(ANNOUNCE_WAIT).await;
                    loop {
                        if *stopped.borrow() {
                            break;
                        }
                        runtime.poll().await;
                        tokio::select! {
                            biased;
                            _ = stopped.changed() => break,
                            () = tokio::time::sleep(POLL_TURN) => {}
                        }
                    }
                });
                rt.shutdown_background();
            })
            .ok()?;
        Some(Self { stop })
    }

    pub(crate) fn stop(&self) {
        let _ = self.stop.send(true);
    }
}

impl Drop for GuestP2pRunner {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{channel, Receiver, Sender},
        Mutex,
    };
    use GuestDirectP2pState::{Off, On};

    struct Temporary {
        setting: Mutex<GuestDirectP2pSetting>,
        reports: Mutex<Vec<GuestDirectP2pState>>,
        failing_saves: AtomicUsize,
        held: Mutex<Option<(Receiver<()>, Sender<()>)>>,
        reads: AtomicUsize,
    }

    impl Temporary {
        fn saying(setting: GuestDirectP2pSetting) -> Arc<Self> {
            Arc::new(Self {
                setting: Mutex::new(setting),
                reports: Mutex::new(Vec::new()),
                failing_saves: AtomicUsize::new(0),
                held: Mutex::new(None),
                reads: AtomicUsize::new(0),
            })
        }

        fn say(&self, setting: GuestDirectP2pSetting) {
            *self.setting.lock().unwrap() = setting;
        }

        fn reports(&self) -> Vec<GuestDirectP2pState> {
            self.reports.lock().unwrap().clone()
        }

        fn reads(&self) -> usize {
            self.reads.load(Ordering::SeqCst)
        }

        fn hold_next_read(&self) -> (Sender<()>, Receiver<()>) {
            let (release, held) = channel();
            let (started, has_started) = channel();
            *self.held.lock().unwrap() = Some((held, started));
            (release, has_started)
        }
    }

    impl Places for Arc<Temporary> {
        fn read(&self) -> GuestDirectP2pSetting {
            self.reads.fetch_add(1, Ordering::SeqCst);
            let held = self.held.lock().unwrap().take();
            if let Some((held, started)) = held {
                started.send(()).unwrap();
                let _ = held.recv();
            }
            *self.setting.lock().unwrap()
        }

        fn report(&self, word: GuestDirectP2pState) -> bool {
            let failing = self.failing_saves.load(Ordering::SeqCst);
            if failing > 0 {
                self.failing_saves.store(failing - 1, Ordering::SeqCst);
                return false;
            }
            self.reports.lock().unwrap().push(word);
            true
        }
    }

    type Runtime = GuestP2pRuntime<Arc<Temporary>>;

    fn run<T: std::future::Future<Output = ()>>(test: T) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap();
        runtime.block_on(test);
    }

    async fn announced(
        setting: GuestDirectP2pSetting,
    ) -> (Arc<Temporary>, Arc<AtomicBool>, Runtime) {
        let places = Temporary::saying(setting);
        let allowed = Arc::new(AtomicBool::new(true));
        let sink = Arc::clone(&allowed);
        let mut rt = Runtime::new(
            Arc::clone(&places),
            Box::new(move |allow| sink.store(allow, Ordering::SeqCst)),
        );
        rt.announce(Duration::from_secs(2)).await;
        (places, allowed, rt)
    }

    const A_READ: Duration = Duration::from_millis(1500);
    const A_SAVE: Duration = Duration::from_millis(300);

    async fn turns(rt: &mut Runtime, time: Duration) {
        let until = Instant::now() + time;
        while Instant::now() < until {
            rt.poll().await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        rt.poll().await;
    }

    /// Starts fail-closed (`Off`, `allow == false`) before reading, widens only after the report
    /// saves `On`, narrows immediately before reporting `Off`, and fails closed on timed-out or
    /// unreadable reads.
    #[test]
    fn guest_p2p_runtime_enforces_fail_closed_ordering_and_timeouts() {
        run(async {
            for (setting, reports, expected_allow) in [
                (GuestDirectP2pSetting::On, vec![Off, On], true),
                (GuestDirectP2pSetting::Off, vec![Off], false),
                (GuestDirectP2pSetting::Unreadable, vec![Off], false),
            ] {
                let (places, allowed, mut rt) = announced(setting).await;
                assert_eq!(places.reads(), 0);
                assert_eq!(places.reports(), [Off]);
                assert!(!allowed.load(Ordering::SeqCst));
                turns(&mut rt, A_READ).await;
                assert_eq!(places.reports(), reports, "{setting:?}");
                assert_eq!(
                    allowed.load(Ordering::SeqCst),
                    expected_allow,
                    "{setting:?}"
                );
            }

            // Widening waits for report save; failing saves keep allow == false.
            let (places, allowed, mut rt) = announced(GuestDirectP2pSetting::Off).await;
            places.failing_saves.store(usize::MAX, Ordering::SeqCst);
            places.say(GuestDirectP2pSetting::On);
            turns(&mut rt, A_READ + REPORT_RETRY * 3).await;
            assert_eq!(places.reports(), [Off]);
            assert!(!allowed.load(Ordering::SeqCst));

            places.failing_saves.store(0, Ordering::SeqCst);
            turns(&mut rt, REPORT_RETRY * 2).await;
            assert_eq!(places.reports(), [Off, On]);
            assert!(allowed.load(Ordering::SeqCst));

            // Stalled read exceeds SETTING_WAIT -> fails closed immediately and ignores late answer.
            let reads = places.reads();
            let (release, has_started) = places.hold_next_read();
            tokio::time::sleep(SETTING_READ).await;
            rt.poll().await;
            has_started
                .recv_timeout(Duration::from_secs(30))
                .expect("held read started");
            tokio::time::advance(SETTING_WAIT).await;
            rt.poll().await;
            assert!(
                !allowed.load(Ordering::SeqCst),
                "timed-out read fails closed"
            );
            tokio::time::advance(SETTING_READ).await;
            rt.poll().await;
            assert_eq!(places.reads(), reads + 1, "no concurrent duplicate read");

            drop(release);
            tokio::time::sleep(Duration::from_millis(1)).await;
            rt.poll().await;
            assert!(!allowed.load(Ordering::SeqCst), "late answer ignored");
            turns(&mut rt, A_READ + A_SAVE).await;
            assert!(allowed.load(Ordering::SeqCst));
            assert_eq!(places.reports(), [Off, On, Off, On]);
        });
    }
}
