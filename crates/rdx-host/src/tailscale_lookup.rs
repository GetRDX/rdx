//! What a Windows host's report says of the Tailscale program its lookup gave it, where it
//! gave none to ask (`rdx_session::access::HostLookup`).
//!
//! The commands on this computer judge as a process that is not elevated, and an elevated
//! host does not: it never asks a Scoop install that they ask. So they cannot find for
//! themselves that such a host lets nobody in over Tailscale, and the host says it in its
//! report. A command that reads the word says that the host lets nobody in over Tailscale,
//! which must never be said of a host that listens there. The host therefore says the word
//! only after a bind that failed, and takes it back before it listens again: a listener that
//! a bind gave is handed back only once the save that takes the word back has ended well
//! ([`LookupReport::admit`]), and a host whose report may still hold a word does not listen
//! this time. One save runs at a time, so a later one is never overtaken by the one before
//! it, and the word the host said last is the one the next save writes.
use rdx_session::access::{HostLookup, LookupSaved};
use std::sync::Arc;
use std::time::Duration;
use tokio::task::{JoinError, JoinHandle};
use tokio::time::Instant;

/// How long a host that bound its Tailscale listener waits for the save that takes its word
/// back, before it lets go of the listener and binds again later. The host's loop waits
/// with it, so it is short; a disk that takes no save holds one thread, not the host.
pub(crate) const CLEAR_WAIT: Duration = Duration::from_secs(1);

/// How long after a save that failed the host's turn tries none again. A bind tries at once.
const RETRY: Duration = Duration::from_secs(5);

/// The word in the report, and the save of it that is under way. `S` saves a word, or none,
/// and says how the save ended.
pub(crate) struct LookupReport<S> {
    save: Arc<S>,
    /// What the host says now, which the report is to hold.
    wanted: Option<HostLookup>,
    /// What the report holds, where that is known: `Some(None)` for no word, which is how a
    /// host starts. None after a save that failed.
    saved: Option<Option<HostLookup>>,
    /// Whether the report may hold a word: a save of one put it in the file, or ended in a
    /// way that says nothing, and no save of none put that in the file since. A save that
    /// failed before it replaced the file left the file as it was.
    may_hold_word: bool,
    saving: Option<(Option<HostLookup>, JoinHandle<LookupSaved>)>,
    /// No save is begun by the host's turn before this, after one that failed.
    not_before: Instant,
}

impl<S> LookupReport<S>
where
    S: Fn(Option<HostLookup>) -> LookupSaved + Send + Sync + 'static,
{
    pub(crate) fn new(save: S) -> Self {
        Self {
            save: Arc::new(save),
            wanted: None,
            saved: Some(None),
            may_hold_word: false,
            saving: None,
            not_before: Instant::now(),
        }
    }

    /// Says what the lookup gave after a bind that failed: the word where it gave no program
    /// to ask, None where it found one (the bind failed for another reason). Not waited for.
    /// A word the report holds already is not saved again, and one said while a save is
    /// under way is saved after it, by the host's turn ([`follow`](Self::follow)).
    pub(crate) async fn say(&mut self, lookup: Option<HostLookup>) {
        self.wanted = lookup;
        self.settle().await;
        self.start();
    }

    /// The host's turn: takes the end of a save that ended, and begins the save of what the
    /// host said last where the report does not hold it, unless the last save failed a short
    /// while ago. Not waited for.
    pub(crate) async fn follow(&mut self) {
        self.settle().await;
        if Instant::now() >= self.not_before {
            self.start();
        }
    }

    /// Takes the listener that a bind gave, and hands it back only once the report holds no
    /// word: a bind that succeeded found a program, and the word is taken back first, within
    /// `wait`. None where that save failed or had not ended in time: the listener is let go
    /// then, since the report may still say that this host lets nobody in.
    pub(crate) async fn admit<L>(&mut self, listener: L, wait: Duration) -> Option<L> {
        self.clear(wait).await.then_some(listener)
    }

    /// Whether the report holds no word, once a save that is under way ended and the word
    /// was taken back, within `wait` in all.
    async fn clear(&mut self, wait: Duration) -> bool {
        let until = Instant::now() + wait;
        self.wanted = None;
        // The first turn can end the save of a word, the second makes the one of none.
        for _ in 0..2 {
            self.settle().await;
            if self.is_clear() {
                return true;
            }
            self.start();
            let Some((_, save)) = &mut self.saving else {
                return false;
            };
            let Ok(result) = tokio::time::timeout_at(until, save).await else {
                return false;
            };
            if let Some((lookup, _)) = self.saving.take() {
                self.ended(lookup, result);
            }
        }
        self.is_clear()
    }

    fn is_clear(&self) -> bool {
        self.saving.is_none() && !self.may_hold_word
    }

    /// Takes the end of a save that has ended.
    async fn settle(&mut self) {
        let Some((lookup, save)) = self.saving.take_if(|(_, save)| save.is_finished()) else {
            return;
        };
        let result = save.await;
        self.ended(lookup, result);
    }

    /// What the save of `lookup` came to.
    fn ended(&mut self, lookup: Option<HostLookup>, result: Result<LookupSaved, JoinError>) {
        match result {
            Ok(LookupSaved::Saved) => {
                self.may_hold_word = lookup.is_some();
                self.saved = Some(lookup);
            }
            // The file is as it was.
            Ok(LookupSaved::Unsaved) => {
                self.saved = None;
                self.not_before = Instant::now() + RETRY;
            }
            // The new file took the old one's place and was not flushed to the disk after
            // that: a command reads what was saved, so the file holds the word where one was
            // saved and none where none was. Saved again later, to make it last.
            Ok(LookupSaved::InPlace) => {
                self.may_hold_word = lookup.is_some();
                self.saved = None;
                self.not_before = Instant::now() + RETRY;
            }
            // A save that ended without an answer may have replaced the file.
            Err(_) => {
                self.may_hold_word |= lookup.is_some();
                self.saved = None;
                self.not_before = Instant::now() + RETRY;
            }
        }
    }

    /// Begins a save of what the host said last, unless one is under way or the report
    /// holds it already.
    fn start(&mut self) {
        if self.saving.is_some() || self.saved.as_ref() == Some(&self.wanted) {
            return;
        }
        let save = Arc::clone(&self.save);
        let word = self.wanted.clone();
        let lookup = word.clone();
        let saving = tokio::task::spawn_blocking(move || save(word));
        self.saving = Some((lookup, saving));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{mpsc, Mutex};

    /// What the saves were asked to write, in order, and how each ended.
    type Saves = Arc<Mutex<Vec<(Option<HostLookup>, LookupSaved)>>>;
    type Report = LookupReport<Box<dyn Fn(Option<HostLookup>) -> LookupSaved + Send + Sync>>;

    /// Longer than any save here takes, so that no test hangs on the clock: the one save
    /// that is to outlast a wait is held by a gate, and the paused clock is moved past it.
    const PATIENT: Duration = Duration::from_secs(60);

    /// How the saves of a report end.
    #[derive(Default)]
    struct Disk {
        /// How many saves of no word fail before they succeed.
        failing_nones: usize,
        /// How many saves of a word fail before they succeed.
        failing_words: usize,
        /// Whether a save of a word that fails failed after it replaced the file.
        is_word_failure_in_place: bool,
        /// The first save of a word waits for this to let it.
        word_gate: Option<mpsc::Receiver<()>>,
        /// The first save of no word waits for this to let it.
        none_gate: Option<mpsc::Receiver<()>>,
    }

    fn report_on(disk: Disk) -> (Saves, Report) {
        let saves: Saves = Arc::default();
        let disk = Mutex::new(disk);
        let kept = Arc::clone(&saves);
        let save = move |lookup: Option<HostLookup>| {
            let mut disk = disk.lock().unwrap();
            let gate = if lookup.is_some() {
                disk.word_gate.take()
            } else {
                disk.none_gate.take()
            };
            if let Some(gate) = gate {
                gate.recv().unwrap();
            }
            let failure = if lookup.is_some() && disk.is_word_failure_in_place {
                LookupSaved::InPlace
            } else {
                LookupSaved::Unsaved
            };
            let failing = if lookup.is_some() {
                &mut disk.failing_words
            } else {
                &mut disk.failing_nones
            };
            let ended = if *failing == 0 {
                LookupSaved::Saved
            } else {
                failure
            };
            *failing = failing.saturating_sub(1);
            kept.lock().unwrap().push((lookup, ended));
            ended
        };
        (saves, LookupReport::new(Box::new(save)))
    }

    /// On a paused clock, which moves only where a test moves it.
    fn run(test: impl std::future::Future<Output = ()>) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap();
        runtime.block_on(test);
    }

    /// Lets the save under way end, as the host's next turn finds it.
    async fn ended(report: &mut Report) {
        while report
            .saving
            .as_ref()
            .is_some_and(|(_, save)| !save.is_finished())
        {
            tokio::task::yield_now().await;
        }
    }

    fn refused() -> Option<HostLookup> {
        let line = r"RDX does not use ~\scoop\apps\tailscale\current\tailscale.exe: an elevated RDX does not run a program from the account's own folders. Tailscale stays unavailable to it until Tailscale is installed with its own installer.";
        Some(HostLookup::Refused { line: line.into() })
    }

    fn written(saves: &Saves) -> Vec<Option<HostLookup>> {
        saves
            .lock()
            .unwrap()
            .iter()
            .map(|save| save.0.clone())
            .collect()
    }

    /// Stands in for the listener a bind gives, and says what the disk had been asked to
    /// write by the time it was handed back, and whether it was let go.
    struct Listener {
        dropped: Arc<Mutex<bool>>,
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            *self.dropped.lock().unwrap() = true;
        }
    }

    fn listener() -> (Listener, Arc<Mutex<bool>>) {
        let dropped = Arc::new(Mutex::new(false));
        let listener = Listener {
            dropped: Arc::clone(&dropped),
        };
        (listener, dropped)
    }

    /// A host that never said a word is given its listener without a save. One that said a
    /// word after a bind that failed is given it back only once a save of no word has reached
    /// the disk after it, also where the save of the word is still under way when the bind
    /// succeeds: that save could otherwise reach the file last, and say that a listening host
    /// lets nobody in. Where the save of no word fails, the listener is let go.
    #[test]
    fn a_host_is_given_its_listener_only_once_its_report_holds_no_word() {
        run(async {
            let (release, gate) = mpsc::channel();
            let disk = Disk {
                word_gate: Some(gate),
                failing_nones: 1,
                ..Disk::default()
            };
            let (saves, mut report) = report_on(disk);
            let (bound, _) = listener();
            assert!(report.admit(bound, PATIENT).await.is_some());
            assert!(written(&saves).is_empty());
            report.say(refused()).await;
            // The save of the word is held until the clear waits for it.
            let releasing = tokio::spawn(async move { release.send(()).unwrap() });
            let (bound, dropped) = listener();
            // The save of no word that follows the word's fails.
            assert!(report.admit(bound, PATIENT).await.is_none());
            releasing.await.unwrap();
            assert!(*dropped.lock().unwrap());
            let (bound, _) = listener();
            let given = report.admit(bound, PATIENT).await;
            assert!(given.is_some());
            let ends: Vec<_> = saves.lock().unwrap().clone();
            let said = [
                (refused(), LookupSaved::Saved),
                (None, LookupSaved::Unsaved),
                (None, LookupSaved::Saved),
            ];
            assert_eq!(ends, said);
            // Taken back, it is not saved again for the next bind.
            let (bound, _) = listener();
            assert!(report.admit(bound, PATIENT).await.is_some());
            assert_eq!(written(&saves).len(), 3);
        });
    }

    /// A save of no word that has not ended within the wait lets the listener go: the report
    /// may still say that the host lets nobody in. Once that save has ended well, the next
    /// bind is given its listener without another save.
    #[test]
    fn a_save_of_no_word_that_outlasts_the_wait_lets_the_listener_go() {
        run(async {
            let (release, gate) = mpsc::channel();
            let disk = Disk {
                none_gate: Some(gate),
                ..Disk::default()
            };
            let (saves, mut report) = report_on(disk);
            report.say(refused()).await;
            ended(&mut report).await;
            let (bound, dropped) = listener();
            let (given, ()) = tokio::join!(
                report.admit(bound, CLEAR_WAIT),
                tokio::time::advance(CLEAR_WAIT)
            );
            assert!(given.is_none());
            assert!(*dropped.lock().unwrap());
            release.send(()).unwrap();
            ended(&mut report).await;
            report.follow().await;
            let (bound, _) = listener();
            assert!(report.admit(bound, PATIENT).await.is_some());
            assert_eq!(written(&saves), [refused(), None]);
        });
    }

    /// Where the save of a word failed before it replaced the file, the file never held it,
    /// and the host is given its listener whatever the disk does: a disk that takes no save
    /// never keeps a host from Tailscale by a word that is not there. Where it failed after
    /// it replaced the file, the word is there, and is taken back first.
    #[test]
    fn only_a_word_that_reached_the_file_keeps_the_host_from_listening() {
        run(async {
            let disk = Disk {
                failing_nones: usize::MAX,
                failing_words: usize::MAX,
                ..Disk::default()
            };
            let (saves, mut report) = report_on(disk);
            report.say(refused()).await;
            ended(&mut report).await;
            let (bound, _) = listener();
            assert!(report.admit(bound, PATIENT).await.is_some());
            assert_eq!(written(&saves), [refused()]);

            let disk = Disk {
                failing_words: usize::MAX,
                is_word_failure_in_place: true,
                ..Disk::default()
            };
            let (saves, mut report) = report_on(disk);
            report.say(refused()).await;
            ended(&mut report).await;
            let (bound, _) = listener();
            assert!(report.admit(bound, PATIENT).await.is_some());
            assert_eq!(written(&saves), [refused(), None]);
        });
    }

    /// Each bind that fails says what the lookup gave, and only a change reaches the disk: a
    /// word the report holds is not written again at every try. A word said while a save is
    /// under way is written after it by the host's turn, so the report ends with the word
    /// said last.
    #[test]
    fn the_word_said_last_reaches_the_disk_once() {
        run(async {
            let (release, gate) = mpsc::channel();
            let disk = Disk {
                word_gate: Some(gate),
                ..Disk::default()
            };
            let (saves, mut report) = report_on(disk);
            report.say(refused()).await;
            report.say(Some(HostLookup::NotFound)).await;
            release.send(()).unwrap();
            ended(&mut report).await;
            report.follow().await;
            ended(&mut report).await;
            for lookup in [Some(HostLookup::NotFound), None, None] {
                report.say(lookup).await;
                ended(&mut report).await;
                report.follow().await;
            }
            let said = [refused(), Some(HostLookup::NotFound), None];
            assert_eq!(written(&saves), said);
        });
    }

    /// A save that failed is tried again by the host's turn, but not at every turn: only
    /// once a while has passed.
    #[test]
    fn a_failed_save_is_tried_again_after_a_while() {
        run(async {
            let disk = Disk {
                failing_words: 1,
                ..Disk::default()
            };
            let (saves, mut report) = report_on(disk);
            report.say(refused()).await;
            ended(&mut report).await;
            report.follow().await;
            report.follow().await;
            assert_eq!(written(&saves), [refused()]);
            tokio::time::advance(RETRY).await;
            report.follow().await;
            ended(&mut report).await;
            report.follow().await;
            let ends: Vec<LookupSaved> = saves.lock().unwrap().iter().map(|s| s.1).collect();
            assert_eq!(ends, [LookupSaved::Unsaved, LookupSaved::Saved]);
        });
    }
}
