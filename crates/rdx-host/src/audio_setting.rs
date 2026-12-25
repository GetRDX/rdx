//! The saved sound sharing setting in a host that runs (the Direct audio design, §5.6), and
//! what the host's sessions go by for their sound.
//!
//! The loop that serves connections starts this runtime beside itself, on its own task, so
//! that nothing the loop waits for holds a change back. Each second it reads the setting,
//! away from the loop, and puts what it read into the host's [`Sharing`], which every
//! session that may carry sound goes by: the host answers `audio` to a new session only
//! while sound is shared, and a session tells its viewer and stops its sound lane at its
//! next turn.
//!
//! The host's report never says `off` while a session may still send sound, and never says
//! `on` of a host that shares none, so the two directions of a change go in opposite orders,
//! as for the route setting (`media_route.rs`):
//!
//! - Narrowing is put in effect first and said after: `off` is saved once no new session is
//!   answered `audio` and every open session that may carry sound went by the change.
//! - Widening is said first: `on` is saved, and only then is sound shared again. While that
//!   save fails, the host shares none.
//!
//! A host starts sharing nothing and says so at once, before it has read anything. A report
//! that could not be saved is saved again. A setting that cannot be read, a read that gives
//! no answer in time and a host that has read nothing yet all share no sound, the narrower
//! outcome. The setting admits nobody, and no admission decision reads it.

#[cfg(any(
    all(target_os = "macos", feature = "public-session"),
    all(target_os = "windows", feature = "windows-owned-session"),
    all(target_os = "linux", feature = "linux-direct-session")
))]
use rdx_session::access::HostAudio;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex, MutexGuard, Weak,
};

/// What a host's sessions go by for their sound at one moment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Turn {
    /// Whether sound is shared.
    pub shares: bool,
    /// Rises with every change of `shares`.
    pub turn: u64,
}

impl Turn {
    fn unpack(packed: u64) -> Self {
        Self {
            shares: packed & 1 == 1,
            turn: packed >> 1,
        }
    }

    fn pack(self) -> u64 {
        (self.turn << 1) | u64::from(self.shares)
    }
}

/// Whether this host shares sound right now, as its setting runtime last put it, and which
/// open sessions that may carry sound went by that.
pub(crate) struct Sharing {
    /// [`Turn::pack`]: one atomic, so that a session reads both at once.
    now: AtomicU64,
    /// The turn each open session that may carry sound last went by.
    sessions: Mutex<Vec<Weak<AtomicU64>>>,
}

impl Sharing {
    /// Before anything was read: no sound is shared. A host that never reads the setting
    /// stays there.
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            now: AtomicU64::new(
                Turn {
                    shares: false,
                    turn: 0,
                }
                .pack(),
            ),
            sessions: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn now(&self) -> Turn {
        Turn::unpack(self.now.load(Ordering::SeqCst))
    }

    /// Puts sharing in effect for every session from here on. An open session takes it at its
    /// next turn, and [`Self::word`] says when every one has. Only the setting runtime calls
    /// it, so no other write comes between the read and the store.
    pub(crate) fn set_shares(&self, shares: bool) {
        let now = self.now();
        if now.shares != shares {
            let next = Turn {
                shares,
                turn: now.turn + 1,
            };
            self.now.store(next.pack(), Ordering::SeqCst);
        }
    }

    fn sessions(&self) -> MutexGuard<'_, Vec<Weak<AtomicU64>>> {
        self.sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// What is true of this host right now, as its report words it: `off` only while no
    /// sound is shared and every open session that may carry sound went by that, so that
    /// none of them encodes or sends any more. Otherwise `on`.
    #[cfg(any(
        all(target_os = "macos", feature = "public-session"),
        all(target_os = "windows", feature = "windows-owned-session"),
        all(target_os = "linux", feature = "linux-direct-session")
    ))]
    pub(crate) fn word(&self) -> HostAudio {
        let now = self.now();
        if now.shares {
            return HostAudio::On;
        }
        let mut sessions = self.sessions();
        sessions.retain(|went| went.strong_count() > 0);
        let is_behind = sessions
            .iter()
            .filter_map(Weak::upgrade)
            .any(|went| went.load(Ordering::SeqCst) != now.turn);
        if is_behind {
            HostAudio::On
        } else {
            HostAudio::Off
        }
    }

    /// One session that may carry sound, from before it is answered until what this returns
    /// is dropped. It has gone by the setting as it stands now: a session let in while no
    /// sound is shared is given none, and one let in while sound is shared holds the word
    /// `on` until it went by a change.
    pub(crate) fn open(self: &Arc<Self>) -> SoundSession {
        let went = Arc::new(AtomicU64::new(self.now().turn));
        let mut sessions = self.sessions();
        // Sessions that ended are let go here too, as `word` lets them go only while no
        // sound is shared, so that a host that shares for a long time keeps no list of them.
        sessions.retain(|session| session.strong_count() > 0);
        sessions.push(Arc::downgrade(&went));
        drop(sessions);
        SoundSession {
            sharing: Arc::clone(self),
            went,
        }
    }
}

/// One open session that may carry sound ([`Sharing::open`]).
pub(crate) struct SoundSession {
    sharing: Arc<Sharing>,
    went: Arc<AtomicU64>,
}

impl SoundSession {
    /// What the session is to go by now.
    pub(crate) fn now(&self) -> Turn {
        self.sharing.now()
    }

    /// The session goes by `turn`: under a turn that shares no sound, it encodes and sends
    /// none from here on.
    pub(crate) fn went_by(&self, turn: u64) {
        self.went.store(turn, Ordering::SeqCst);
    }
}

#[cfg(any(
    all(target_os = "macos", feature = "public-session"),
    all(target_os = "windows", feature = "windows-owned-session"),
    all(target_os = "linux", feature = "linux-direct-session")
))]
pub(crate) use runtime::{AudioRuntime, Installed};

#[cfg(any(
    all(target_os = "macos", feature = "public-session"),
    all(target_os = "windows", feature = "windows-owned-session"),
    all(target_os = "linux", feature = "linux-direct-session")
))]
mod runtime {
    use super::Sharing;
    use rdx_session::{
        access::{audio::AudioSetting, HostAudio},
        HostInstance,
    };
    use std::{sync::Arc, time::Duration};
    use tokio::{task::JoinHandle, time::Instant};

    /// How often the saved setting is read.
    pub(super) const SETTING_READ: Duration = Duration::from_secs(1);

    /// How long one read may take before the setting counts as unreadable. With a read each
    /// second, a change to off is in effect within about two seconds also when the read
    /// that would have seen it gives no answer.
    pub(super) const SETTING_WAIT: Duration = Duration::from_secs(1);

    /// How long a report that could not be saved waits before it is saved again.
    pub(super) const REPORT_RETRY: Duration = Duration::from_secs(1);

    /// What the runtime reads and keeps outside itself. A host uses [`Installed`].
    pub(crate) trait Places: Send + Sync + 'static {
        /// One read of the saved setting. This waits for the disk, so it is called away from
        /// the loop.
        fn read(&self) -> AudioSetting;
        /// Saves whether the host shares sound right now. Whether it was saved. This waits
        /// for the disk for as long as the save takes, so it is called away from the loop.
        fn report(&self, word: HostAudio) -> bool;
    }

    /// The installed channel's setting and the host's report.
    pub(crate) struct Installed {
        instance: HostInstance,
    }

    impl Installed {
        /// For the host with this hosting instance, which its report names.
        pub(crate) fn new(instance: HostInstance) -> Self {
            Self { instance }
        }
    }

    impl Places for Installed {
        fn read(&self) -> AudioSetting {
            rdx_session::access::audio::installed()
        }

        fn report(&self, word: HostAudio) -> bool {
            rdx_session::access::report_host_audio(&self.instance, word)
        }
    }

    pub(crate) struct AudioRuntime<P: Places> {
        places: Arc<P>,
        sharing: Arc<Sharing>,
        reading: Option<JoinHandle<AudioSetting>>,
        /// Whether the read under way went on for [`SETTING_WAIT`] and was gone by as one
        /// that gave no answer. What it ends with later is not gone by either: the file may
        /// have been replaced since it began.
        is_given_up: bool,
        /// When the read under way, or else the last one, began. None before the first.
        began: Option<Instant>,
        /// Whether the setting, as it was last read, shares sound. A host that read so
        /// shares only once its report was saved with `on`.
        wants_on: bool,
        /// The word this runtime last tried to save, when that save is known to have reached
        /// the file. None when it failed: the report's own memory keeps the word it tried, and
        /// the next save of any word writes it, so a failed save is never taken for the word
        /// before it.
        saved: Option<HostAudio>,
        saving: Option<(HostAudio, JoinHandle<bool>)>,
        /// No save is started before this, after one that failed.
        not_before: Instant,
    }

    impl<P: Places> AudioRuntime<P> {
        /// A runtime that has read nothing yet over `sharing`, which shares no sound until the
        /// setting was read as on and said. The first turn reads.
        pub(crate) fn new(places: P, sharing: Arc<Sharing>) -> Self {
            Self {
                places: Arc::new(places),
                sharing,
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
        /// before sound is shared, and otherwise what is true of the host.
        pub(crate) fn word(&self) -> HostAudio {
            if self.wants_on {
                HostAudio::On
            } else {
                self.sharing.word()
            }
        }

        /// Says the host's first word, before anything was read, and waits up to `wait` for
        /// it to be saved. A host calls it right after it announced itself and before it
        /// listens, so that a command which asks it then finds that it goes by the setting. A
        /// save that is still going when the wait ends goes on, and the turns take it.
        pub(crate) async fn announce(&mut self, wait: Duration) {
            let word = self.word();
            let places = Arc::clone(&self.places);
            let mut save = tokio::task::spawn_blocking(move || places.report(word));
            match tokio::time::timeout(wait, &mut save).await {
                Ok(saved) => self.took_save(word, saved.unwrap_or(false)),
                Err(_) => self.saving = Some((word, save)),
            }
        }

        /// One turn: takes a read that has ended, starts the next one when it is due, and saves
        /// the report when it says another word than the host's.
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
                        _ => self.take_setting(AudioSetting::Unreadable),
                    }
                }
                Some(read) => {
                    // No second read is started beside one that does not end.
                    if has_passed(SETTING_WAIT) && !self.is_given_up {
                        self.is_given_up = true;
                        self.take_setting(AudioSetting::Unreadable);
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

        /// The setting as one read gave it. Narrowing is put in effect here. Widening waits for
        /// the report ([`Self::follow_report`]).
        fn take_setting(&mut self, setting: AudioSetting) {
            self.wants_on = setting.shares();
            if !self.wants_on {
                self.sharing.set_shares(false);
            }
        }

        fn took_save(&mut self, word: HostAudio, is_saved: bool) {
            self.saved = is_saved.then_some(word);
            if !is_saved {
                self.not_before = Instant::now() + REPORT_RETRY;
            }
        }

        /// Saves the host's word unless the report says it already, and shares sound once the
        /// report was saved with `on`. One save runs at a time and is waited for however long
        /// it takes, so a later save is never overtaken by the one before it.
        async fn follow_report(&mut self) {
            if let Some((word, save)) = self.saving.take_if(|(_, save)| save.is_finished()) {
                let is_saved = save.await.unwrap_or(false);
                self.took_save(word, is_saved);
            }
            let is_said_on = self.saving.is_none() && self.saved == Some(HostAudio::On);
            if self.wants_on && is_said_on {
                self.sharing.set_shares(true);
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
        use HostAudio::{Off, On};

        /// A host's places for one test: a setting the test says and a report the test reads.
        struct Temporary {
            setting: Mutex<AudioSetting>,
            /// What the report was saved as, in order.
            reports: Mutex<Vec<HostAudio>>,
            /// How many of the next saves of the report fail.
            failing_saves: AtomicUsize,
            /// A read that waits for the test before it answers, when there is one, and where
            /// it says that it started.
            held: Mutex<Option<(Receiver<()>, Sender<()>)>>,
            reads: AtomicUsize,
        }

        impl Temporary {
            fn saying(setting: AudioSetting) -> Arc<Self> {
                Arc::new(Self {
                    setting: Mutex::new(setting),
                    reports: Mutex::new(Vec::new()),
                    failing_saves: AtomicUsize::new(0),
                    held: Mutex::new(None),
                    reads: AtomicUsize::new(0),
                })
            }

            fn say(&self, setting: AudioSetting) {
                *self.setting.lock().unwrap() = setting;
            }

            fn reports(&self) -> Vec<HostAudio> {
                self.reports.lock().unwrap().clone()
            }

            fn reads(&self) -> usize {
                self.reads.load(Ordering::SeqCst)
            }

            /// The next read gives no answer until the returned sender sends or is dropped. It
            /// says on the returned receiver once it was counted and is held.
            fn hold_next_read(&self) -> (Sender<()>, Receiver<()>) {
                let (release, held) = channel();
                let (started, has_started) = channel();
                *self.held.lock().unwrap() = Some((held, started));
                (release, has_started)
            }
        }

        impl Places for Arc<Temporary> {
            fn read(&self) -> AudioSetting {
                self.reads.fetch_add(1, Ordering::SeqCst);
                let held = self.held.lock().unwrap().take();
                if let Some((held, started)) = held {
                    started.send(()).unwrap();
                    let _ = held.recv();
                }
                *self.setting.lock().unwrap()
            }

            fn report(&self, word: HostAudio) -> bool {
                let failing = self.failing_saves.load(Ordering::SeqCst);
                if failing > 0 {
                    self.failing_saves.store(failing - 1, Ordering::SeqCst);
                    return false;
                }
                self.reports.lock().unwrap().push(word);
                true
            }
        }

        type Runtime = AudioRuntime<Arc<Temporary>>;

        /// On a paused clock: time moves on only while nothing runs, and never while a read
        /// or a save is under way, so a turn always finds the work it started finished.
        fn run<T: std::future::Future<Output = ()>>(test: T) {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .start_paused(true)
                .build()
                .unwrap();
            runtime.block_on(test);
        }

        /// A host that announced itself over places that say `setting`.
        async fn announced(setting: AudioSetting) -> (Arc<Temporary>, Arc<Sharing>, Runtime) {
            let places = Temporary::saying(setting);
            let sharing = Sharing::new();
            let mut audio = Runtime::new(Arc::clone(&places), Arc::clone(&sharing));
            audio.announce(Duration::from_secs(2)).await;
            (places, sharing, audio)
        }

        /// Longer than the time between two reads: the setting was read again within it.
        const A_READ: Duration = Duration::from_millis(1500);
        /// Long enough for a save that is due to be made and taken.
        const A_SAVE: Duration = Duration::from_millis(300);

        /// Gives the runtime turns the way its task does, for `time`.
        async fn turns(audio: &mut Runtime, time: Duration) {
            let until = Instant::now() + time;
            while Instant::now() < until {
                audio.poll().await;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            audio.poll().await;
        }

        /// A host shares no sound when it starts and says `off` at once, before it read
        /// anything. What it then reads decides: a setting that shares sound is said and then
        /// put in effect; one that is off, or cannot be read, changes nothing and saves nothing
        /// again.
        #[test]
        fn a_host_starts_off_and_then_goes_by_the_setting_it_reads() {
            run(async {
                for (setting, reports, shares) in [
                    (AudioSetting::On, vec![Off, On], true),
                    (AudioSetting::Off, vec![Off], false),
                    (AudioSetting::Unreadable, vec![Off], false),
                ] {
                    let (places, sharing, mut audio) = announced(setting).await;
                    assert_eq!(places.reads(), 0, "{setting:?}");
                    assert_eq!(places.reports(), [Off], "{setting:?}");
                    assert!(!sharing.now().shares, "{setting:?}");
                    turns(&mut audio, A_READ).await;
                    assert_eq!(places.reports(), reports, "{setting:?}");
                    assert_eq!(sharing.now().shares, shares, "{setting:?}");
                }
            });
        }

        /// Widening is said before it is done: while the report cannot be saved with `on`, the
        /// host shares no sound, and it does once the report was saved.
        #[test]
        fn a_host_shares_sound_only_once_its_report_says_on() {
            run(async {
                let (places, sharing, mut audio) = announced(AudioSetting::Off).await;
                places.failing_saves.store(usize::MAX, Ordering::SeqCst);
                places.say(AudioSetting::On);
                turns(&mut audio, A_READ + REPORT_RETRY * 3).await;
                assert_eq!(places.reports(), [Off], "the save fails");
                assert!(!sharing.now().shares);

                places.failing_saves.store(0, Ordering::SeqCst);
                turns(&mut audio, REPORT_RETRY * 2).await;
                assert_eq!(places.reports(), [Off, On]);
                assert!(sharing.now().shares);
            });
        }

        /// Narrowing is done before it is said: a change to off is put in effect at the next
        /// read, within about two seconds, and the report keeps `on` until every open session
        /// that may carry sound went by it. One let in while no sound is shared holds nothing
        /// back.
        #[test]
        fn a_host_says_off_only_once_its_open_sessions_went_by_it() {
            run(async {
                let (places, sharing, mut audio) = announced(AudioSetting::On).await;
                turns(&mut audio, A_READ).await;
                let session = sharing.open();
                assert!(session.now().shares);

                places.say(AudioSetting::Off);
                turns(&mut audio, A_READ).await;
                let now = session.now();
                assert!(!now.shares && !sharing.now().shares);
                assert_eq!(places.reports(), [Off, On], "the session may still send");

                let unanswered = sharing.open();
                session.went_by(now.turn);
                turns(&mut audio, A_SAVE).await;
                assert_eq!(places.reports(), [Off, On, Off]);
                drop(unanswered);

                places.say(AudioSetting::On);
                turns(&mut audio, A_READ).await;
                drop(session);
                places.say(AudioSetting::Off);
                turns(&mut audio, A_READ).await;
                assert_eq!(places.reports(), [Off, On, Off, On, Off], "nothing open");
            });
        }

        /// A change of the setting is in effect within about two seconds also when the read
        /// that would see it gives no answer: a read that goes on past its wait is taken for an
        /// unreadable setting, no second read is started beside it, and what it answers later
        /// is not gone by. The read after it is.
        #[test]
        fn a_read_that_goes_on_too_long_shares_no_sound_and_is_not_believed() {
            run(async {
                let (places, sharing, mut audio) = announced(AudioSetting::On).await;
                turns(&mut audio, A_READ).await;
                assert!(sharing.now().shares);
                let reads = places.reads();
                let (release, has_started) = places.hold_next_read();
                tokio::time::sleep(SETTING_READ).await;
                audio.poll().await;
                // The read runs on a thread of its own, which may start after this turn.
                has_started
                    .recv_timeout(Duration::from_secs(30))
                    .expect("the held read started");
                // The read is held, and time stands still while it runs, so it is moved on by
                // hand.
                tokio::time::advance(SETTING_WAIT).await;
                audio.poll().await;
                assert!(!sharing.now().shares, "taken for unreadable");
                tokio::time::advance(SETTING_READ).await;
                audio.poll().await;
                assert_eq!(places.reads(), reads + 1, "no read beside it");

                drop(release);
                // The held read ends meanwhile, and this turn takes what it answered.
                tokio::time::sleep(Duration::from_millis(1)).await;
                audio.poll().await;
                assert!(!sharing.now().shares, "its late answer is not believed");
                turns(&mut audio, A_READ + A_SAVE).await;
                assert!(sharing.now().shares);
                assert_eq!(places.reports(), [Off, On, Off, On]);
            });
        }

        /// A report that could not be saved may still say the word before, so it is saved
        /// again, also the first one.
        #[test]
        fn a_report_that_was_not_saved_is_saved_again() {
            run(async {
                let places = Temporary::saying(AudioSetting::Off);
                places.failing_saves.store(2, Ordering::SeqCst);
                let mut audio = Runtime::new(Arc::clone(&places), Sharing::new());
                audio.announce(Duration::from_secs(2)).await;
                turns(&mut audio, A_SAVE).await;
                assert!(places.reports().is_empty());
                turns(&mut audio, REPORT_RETRY * 3).await;
                assert_eq!(places.reports(), [Off]);
            });
        }
    }
}
