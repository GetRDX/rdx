//! The saved viewer-microphone forwarding setting in a host that runs (`host-mic.json`), and
//! what the host's sessions (Direct v2, Web Connect, and opt-in Guest Links) go by.
//!
//! Mirrors [`crate::audio_setting`]:
//! - Polls `rdx_session::access::mic::installed()` every 1 s off the event loop (missing = On,
//!   off / unreadable / timed-out = Off fail-closed).
//! - Reports `host_mic` via `rdx_session::access::report_host_mic` into `host-access-report.json`.
//! - Narrowing is put in effect FIRST and reported AFTER: `off` is saved only once no new session
//!   is offered `microphone` and every open session has gone by the change (disarmed & restored
//!   its virtual mic).
//! - Widening is reported FIRST: `on` is saved, and only then does the host allow viewer mic
//!   forwarding again. While that save fails, the host stays fail-closed `off`.
//! - Syncs `GuestHost::set_web_mic` dynamically via [`Allowing::attach_web_mic`] so Web Connect
//!   obeys `host-mic.json` in the exact same fail-closed order.

#[cfg(any(
    all(target_os = "macos", feature = "public-session"),
    all(target_os = "linux", feature = "linux-direct-session"),
    all(target_os = "windows", feature = "windows-owned-session", test)
))]
use rdx_session::access::HostMic;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex, MutexGuard, Weak,
};

/// What a host's sessions go by for viewer microphone forwarding at one moment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Turn {
    /// Whether viewer microphone forwarding is allowed.
    pub allows: bool,
    /// Rises with every change of `allows`.
    pub turn: u64,
}

impl Turn {
    fn unpack(packed: u64) -> Self {
        Self {
            allows: packed & 1 == 1,
            turn: packed >> 1,
        }
    }

    #[cfg_attr(target_os = "windows", allow(dead_code))]
    fn pack(self) -> u64 {
        (self.turn << 1) | u64::from(self.allows)
    }
}

#[cfg_attr(target_os = "windows", allow(dead_code))]
type WebMicSetter = Arc<dyn Fn(bool) + Send + Sync>;

/// Whether this host allows viewer microphone forwarding right now, as its setting runtime last
/// put it, and which open sessions that may carry viewer mic audio went by that.
#[cfg_attr(target_os = "windows", allow(dead_code))]
pub(crate) struct Allowing {
    /// [`Turn::pack`]: one atomic, so a session reads both at once.
    now: AtomicU64,
    /// The turn each open session that may carry viewer mic audio last went by.
    sessions: Mutex<Vec<Weak<AtomicU64>>>,
    /// Optional `GuestHost::set_web_mic` hook kept synced with `now.allows`.
    web_mic: Mutex<Option<WebMicSetter>>,
}

#[cfg_attr(target_os = "windows", allow(dead_code))]
impl Allowing {
    /// Starts fail-closed (`allows = false`). A host that never reads the setting stays there.
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            now: AtomicU64::new(
                Turn {
                    allows: false,
                    turn: 0,
                }
                .pack(),
            ),
            sessions: Mutex::new(Vec::new()),
            web_mic: Mutex::new(None),
        })
    }

    pub(crate) fn now(&self) -> Turn {
        Turn::unpack(self.now.load(Ordering::SeqCst))
    }

    /// Attaches `GuestHost::set_web_mic` so Web Connect dynamically obeys `host-mic.json`.
    /// Immediately syncs the current `allows` value outside any lock.
    #[allow(dead_code)]
    pub(crate) fn attach_web_mic(&self, setter: impl Fn(bool) + Send + Sync + 'static) {
        let setter: WebMicSetter = Arc::new(setter);
        *self
            .web_mic
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(Arc::clone(&setter));
        setter(self.now().allows);
    }

    /// Puts `allows` in effect for every session from here on, and notifies any attached Web
    /// Connect mic hook outside locks.
    pub(crate) fn set_allows(&self, allows: bool) {
        let now = self.now();
        if now.allows != allows {
            let next = Turn {
                allows,
                turn: now.turn + 1,
            };
            self.now.store(next.pack(), Ordering::SeqCst);
            let setter = self
                .web_mic
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            if let Some(setter) = setter {
                setter(allows);
            }
        }
    }

    fn sessions(&self) -> MutexGuard<'_, Vec<Weak<AtomicU64>>> {
        self.sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// What is true of this host right now, as its report words it: `off` only while viewer
    /// microphone forwarding is disallowed and every open session that may carry mic audio has
    /// gone by that turn (disarmed & restored its virtual mic). Otherwise `on`.
    #[cfg(any(
        all(target_os = "macos", feature = "public-session"),
        all(target_os = "linux", feature = "linux-direct-session"),
        all(target_os = "windows", feature = "windows-owned-session", test)
    ))]
    pub(crate) fn word(&self) -> HostMic {
        let now = self.now();
        if now.allows {
            return HostMic::On;
        }
        let mut sessions = self.sessions();
        sessions.retain(|went| went.strong_count() > 0);
        let is_behind = sessions
            .iter()
            .filter_map(Weak::upgrade)
            .any(|went| went.load(Ordering::SeqCst) != now.turn);
        if is_behind {
            HostMic::On
        } else {
            HostMic::Off
        }
    }

    /// Opens one tracked session handle before admission answers `microphone` (or before a guest /
    /// Web Connect mic session begins).
    pub(crate) fn open(self: &Arc<Self>) -> MicSession {
        let went = Arc::new(AtomicU64::new(self.now().turn));
        let mut sessions = self.sessions();
        sessions.retain(|session| session.strong_count() > 0);
        sessions.push(Arc::downgrade(&went));
        drop(sessions);
        MicSession {
            allowing: Arc::clone(self),
            went,
        }
    }
}

/// One open session that may carry viewer microphone audio ([`Allowing::open`]).
pub(crate) struct MicSession {
    allowing: Arc<Allowing>,
    went: Arc<AtomicU64>,
}

impl MicSession {
    /// What the session is to go by now.
    pub(crate) fn now(&self) -> Turn {
        self.allowing.now()
    }

    /// Records that this session has applied `turn`: under a turn that disallows mic forwarding,
    /// `takes_mic` is off and the virtual microphone has been zeroed/disarmed.
    #[allow(dead_code)]
    pub(crate) fn went_by(&self, turn: u64) {
        self.went.store(turn, Ordering::SeqCst);
    }
}

#[cfg(any(
    all(target_os = "macos", feature = "public-session"),
    all(target_os = "linux", feature = "linux-direct-session")
))]
pub(crate) use runtime::{Installed, MicRuntime};

#[cfg(any(
    all(target_os = "macos", feature = "public-session"),
    all(target_os = "linux", feature = "linux-direct-session")
))]
mod runtime {
    use super::Allowing;
    use rdx_session::{
        access::{mic::MicSetting, HostMic},
        HostInstance,
    };
    use std::{sync::Arc, time::Duration};
    use tokio::{task::JoinHandle, time::Instant};

    /// How often the saved setting is read.
    pub(super) const SETTING_READ: Duration = Duration::from_secs(1);

    /// How long one read may take before the setting counts as unreadable (fail-closed).
    pub(super) const SETTING_WAIT: Duration = Duration::from_secs(1);

    /// How long a report that could not be saved waits before retrying.
    pub(super) const REPORT_RETRY: Duration = Duration::from_secs(1);

    /// What the runtime reads and keeps outside itself. A host uses [`Installed`].
    pub(crate) trait Places: Send + Sync + 'static {
        fn read(&self) -> MicSetting;
        fn report(&self, word: HostMic) -> bool;
    }

    /// The installed channel's `host-mic.json` setting and `host-access-report.json`.
    pub(crate) struct Installed {
        instance: HostInstance,
    }

    impl Installed {
        pub(crate) fn new(instance: HostInstance) -> Self {
            Self { instance }
        }
    }

    impl Places for Installed {
        fn read(&self) -> MicSetting {
            rdx_session::access::mic::installed()
        }

        fn report(&self, word: HostMic) -> bool {
            rdx_session::access::report_host_mic(&self.instance, word)
        }
    }

    pub(crate) struct MicRuntime<P: Places> {
        places: Arc<P>,
        allowing: Arc<Allowing>,
        reading: Option<JoinHandle<MicSetting>>,
        is_given_up: bool,
        began: Option<Instant>,
        wants_on: bool,
        saved: Option<HostMic>,
        saving: Option<(HostMic, JoinHandle<bool>)>,
        not_before: Instant,
    }

    impl<P: Places> MicRuntime<P> {
        /// Starts fail-closed (`Off`) until the setting is read as `On` and reported.
        pub(crate) fn new(places: P, allowing: Arc<Allowing>) -> Self {
            Self {
                places: Arc::new(places),
                allowing,
                reading: None,
                is_given_up: false,
                began: None,
                wants_on: false,
                saved: None,
                saving: None,
                not_before: Instant::now(),
            }
        }

        /// What this host's report is to say now: `on` as soon as the setting was read as on,
        /// before allowing mic forwarding, and otherwise what is true of the host.
        pub(crate) fn word(&self) -> HostMic {
            if self.wants_on {
                HostMic::On
            } else {
                self.allowing.word()
            }
        }

        /// Announces the initial `off` word right after host announcement and before listening.
        pub(crate) async fn announce(&mut self, wait: Duration) {
            let word = self.word();
            let places = Arc::clone(&self.places);
            let mut save = tokio::task::spawn_blocking(move || places.report(word));
            match tokio::time::timeout(wait, &mut save).await {
                Ok(saved) => self.took_save(word, saved.unwrap_or(false)),
                Err(_) => self.saving = Some((word, save)),
            }
        }

        /// One turn: finishes an in-flight read, starts the next read when due, and updates the
        /// report in strict fail-closed order.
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
                        _ => self.take_setting(MicSetting::Unreadable),
                    }
                }
                Some(read) => {
                    if has_passed(SETTING_WAIT) && !self.is_given_up {
                        self.is_given_up = true;
                        self.take_setting(MicSetting::Unreadable);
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

        fn take_setting(&mut self, setting: MicSetting) {
            self.wants_on = setting.allows();
            if !self.wants_on {
                self.allowing.set_allows(false);
            }
        }

        fn took_save(&mut self, word: HostMic, is_saved: bool) {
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
            let is_said_on = self.saving.is_none() && self.saved == Some(HostMic::On);
            if self.wants_on && is_said_on {
                self.allowing.set_allows(true);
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

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            mpsc::{channel, Receiver, Sender},
            Mutex,
        };
        use HostMic::{Off, On};

        struct Temporary {
            setting: Mutex<MicSetting>,
            reports: Mutex<Vec<HostMic>>,
            /// How many of the next saves of the report fail.
            failing_saves: Mutex<usize>,
            held: Mutex<Option<(Receiver<()>, Sender<()>)>>,
            reads: AtomicUsize,
        }

        impl Temporary {
            fn saying(setting: MicSetting) -> Arc<Self> {
                Arc::new(Self {
                    setting: Mutex::new(setting),
                    reports: Mutex::new(Vec::new()),
                    failing_saves: Mutex::new(0),
                    held: Mutex::new(None),
                    reads: AtomicUsize::new(0),
                })
            }

            fn say(&self, setting: MicSetting) {
                *self.setting.lock().unwrap() = setting;
            }

            fn reports(&self) -> Vec<HostMic> {
                self.reports.lock().unwrap().clone()
            }

            fn hold_next_read(&self) -> (Sender<()>, Receiver<()>) {
                let (release, held) = channel();
                let (started, is_started) = channel();
                *self.held.lock().unwrap() = Some((held, started));
                (release, is_started)
            }
        }

        impl Places for Arc<Temporary> {
            fn read(&self) -> MicSetting {
                self.reads.fetch_add(1, Ordering::AcqRel);
                let snapshot = *self.setting.lock().unwrap();
                let held = self.held.lock().unwrap().take();
                if let Some((release, started)) = held {
                    let _ = started.send(());
                    let _ = release.recv();
                }
                snapshot
            }

            fn report(&self, word: HostMic) -> bool {
                self.reports.lock().unwrap().push(word);
                let mut failing = self.failing_saves.lock().unwrap();
                if *failing > 0 {
                    *failing -= 1;
                    false
                } else {
                    true
                }
            }
        }

        async fn settle_until(
            runtime: &mut MicRuntime<Arc<Temporary>>,
            done: impl Fn(&MicRuntime<Arc<Temporary>>) -> bool,
        ) {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                runtime.poll().await;
                if done(runtime) {
                    // One extra poll catches a report save started immediately after a read finishes.
                    runtime.poll().await;
                    if done(runtime) {
                        return;
                    }
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "MicRuntime did not settle within 5s (reading={}, saving={})",
                    runtime.reading.is_some(),
                    runtime.saving.is_some()
                );
                tokio::task::yield_now().await;
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        async fn settle(runtime: &mut MicRuntime<Arc<Temporary>>) {
            settle_until(runtime, |rt| rt.reading.is_none() && rt.saving.is_none()).await;
        }

        #[tokio::test(start_paused = true)]
        async fn starts_off_announces_off_and_reports_on_before_widening_and_web_mic() {
            let places = Temporary::saying(MicSetting::On);
            let allowing = Allowing::new();
            let web_updates = Arc::new(Mutex::new(Vec::new()));
            let log = Arc::clone(&web_updates);
            allowing.attach_web_mic(move |on| log.lock().unwrap().push(on));
            assert_eq!(*web_updates.lock().unwrap(), vec![false]);

            // Fail the first `On` save so we can verify widening stays blocked until save succeeds.
            let mut runtime = MicRuntime::new(Arc::clone(&places), Arc::clone(&allowing));
            runtime.announce(Duration::from_secs(1)).await;
            assert_eq!(places.reports(), vec![Off]);
            assert!(!allowing.now().allows);

            *places.failing_saves.lock().unwrap() = 1;
            settle(&mut runtime).await;
            assert_eq!(places.reports(), vec![Off, On]);
            assert!(
                !allowing.now().allows,
                "must not widen while report save failed"
            );

            tokio::time::advance(REPORT_RETRY).await;
            settle(&mut runtime).await;
            assert_eq!(places.reports(), vec![Off, On, On]);
            assert!(allowing.now().allows);
            assert_eq!(*web_updates.lock().unwrap(), vec![false, true]);
        }

        #[tokio::test(start_paused = true)]
        async fn narrowing_disallows_immediately_and_waits_for_open_session_before_reporting_off() {
            let places = Temporary::saying(MicSetting::On);
            let allowing = Allowing::new();
            let web_updates = Arc::new(Mutex::new(Vec::new()));
            let log = Arc::clone(&web_updates);
            allowing.attach_web_mic(move |on| log.lock().unwrap().push(on));

            let mut runtime = MicRuntime::new(Arc::clone(&places), Arc::clone(&allowing));
            runtime.announce(Duration::from_secs(1)).await;
            settle(&mut runtime).await;
            assert!(allowing.now().allows);

            // Open a tracked session while mic is allowed.
            let session = allowing.open();
            assert!(session.now().allows);

            // Toggle host-mic.json off.
            places.say(MicSetting::Off);
            tokio::time::advance(SETTING_READ).await;
            settle(&mut runtime).await;

            // Allowing and Web Connect narrow immediately, while report stays `On` until session
            // confirms it went by the narrowed turn.
            let narrowed = session.now();
            assert!(!narrowed.allows);
            assert_eq!(web_updates.lock().unwrap().last().copied(), Some(false));
            assert_eq!(places.reports(), vec![Off, On]);

            // Once the open session confirms teardown (`went_by`), report transitions to `Off`.
            session.went_by(narrowed.turn);
            settle(&mut runtime).await;
            assert_eq!(places.reports(), vec![Off, On, Off]);
        }

        #[tokio::test(start_paused = true)]
        async fn unreadable_or_hung_setting_read_fails_closed() {
            let places = Temporary::saying(MicSetting::On);
            let allowing = Allowing::new();
            let mut runtime = MicRuntime::new(Arc::clone(&places), Arc::clone(&allowing));
            runtime.announce(Duration::from_secs(1)).await;
            settle(&mut runtime).await;
            assert!(allowing.now().allows);

            // Hold the next read past SETTING_WAIT so the runtime fails closed without starting
            // a duplicate read.
            let (release, started) = places.hold_next_read();
            tokio::time::advance(SETTING_READ).await;
            runtime.poll().await;
            started
                .recv_timeout(Duration::from_secs(2))
                .expect("read started");

            tokio::time::advance(SETTING_WAIT).await;
            settle_until(&mut runtime, |rt| rt.is_given_up && rt.saving.is_none()).await;
            assert!(!allowing.now().allows);
            assert_eq!(places.reports().last().copied(), Some(Off));

            // Even if the stale hung read eventually returns its earlier `On` snapshot, it is
            // ignored because it was given up; while the file remains unreadable it stays closed,
            // and recovers once the file is readable as `On` again.
            places.say(MicSetting::Unreadable);
            let _ = release.send(());
            settle(&mut runtime).await;
            assert!(!allowing.now().allows);

            places.say(MicSetting::On);
            tokio::time::advance(SETTING_READ).await;
            settle(&mut runtime).await;
            assert!(allowing.now().allows);
        }
    }
}
