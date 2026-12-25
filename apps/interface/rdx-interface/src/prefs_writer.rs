//! The one writer of the interface's preferences. On Linux `rdx_app::prefs` saves by reading
//! `app-prefs.json`, changing one value and writing the whole file, so two saves of different
//! keys at once could lose one; every save therefore goes through one task, one save at a time.
//! Of the saves of a key that are asked for while another runs, only the latest is kept, and the
//! saves left are made in the order they were last asked for.
//!
//! Each save's outcome comes back as a [`SaveReport`], which the main thread reads; the choices
//! that failed to save are kept in [`Failures`] for the Settings page to say.

use rdx_app::prefs::{self, AppPrefs, Mono, TextSize, Theme};
use std::io;

/// A preference to save, with the value it takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrefSave {
    Theme(Theme),
    Mono(Mono),
    TextSize(TextSize),
    CheckForUpdates(bool),
    /// The Welcome was finished.
    WelcomeShown,
}

/// Which preference a save is of.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PrefKey {
    Theme,
    Mono,
    TextSize,
    CheckForUpdates,
    WelcomeShown,
}

impl PrefKey {
    /// Whether the Settings page shows the preference as a choice, and so says when it could
    /// not be saved.
    fn is_choice(self) -> bool {
        matches!(
            self,
            Self::Theme | Self::Mono | Self::TextSize | Self::CheckForUpdates
        )
    }
}

impl PrefSave {
    pub fn key(self) -> PrefKey {
        match self {
            Self::Theme(_) => PrefKey::Theme,
            Self::Mono(_) => PrefKey::Mono,
            Self::TextSize(_) => PrefKey::TextSize,
            Self::CheckForUpdates(_) => PrefKey::CheckForUpdates,
            Self::WelcomeShown => PrefKey::WelcomeShown,
        }
    }
}

/// How one save ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SaveReport {
    pub key: PrefKey,
    pub result: Result<(), io::ErrorKind>,
}

/// The saves asked for and not yet made.
#[derive(Default)]
struct Pending(Vec<PrefSave>);

impl Pending {
    /// Keeps `save` in place of any earlier save of its key, after the saves already waiting.
    fn put(&mut self, save: PrefSave) {
        self.0.retain(|waiting| waiting.key() != save.key());
        self.0.push(save);
    }

    /// The save that has waited longest.
    fn take(&mut self) -> Option<PrefSave> {
        (!self.0.is_empty()).then(|| self.0.remove(0))
    }
}

/// Makes the saves `queued` brings, one at a time, until its senders are gone. The saves that
/// arrive while one is made are read before the next is chosen.
fn run(
    queued: &async_channel::Receiver<PrefSave>,
    mut store: impl FnMut(PrefSave) -> io::Result<()>,
    mut report: impl FnMut(SaveReport),
) {
    let mut pending = Pending::default();
    while let Ok(first) = queued.recv_blocking() {
        pending.put(first);
        loop {
            while let Ok(later) = queued.try_recv() {
                pending.put(later);
            }
            let Some(save) = pending.take() else {
                break;
            };
            report(SaveReport {
                key: save.key(),
                result: store(save).map_err(|error| error.kind()),
            });
        }
    }
}

/// The saves that went wrong and have not been made since, of the choices the Settings page
/// shows.
#[derive(Debug, Default)]
pub struct Failures(Vec<PrefKey>);

impl Failures {
    /// Notes how a save ended: a failed choice is listed once, and a successful save of it
    /// takes it off.
    pub fn record(&mut self, report: SaveReport) {
        if !report.key.is_choice() {
            return;
        }
        self.0.retain(|key| *key != report.key);
        if report.result.is_err() {
            self.0.push(report.key);
        }
    }

    pub fn has_failed(&self) -> bool {
        !self.0.is_empty()
    }

    /// The saves that make the current values of the choices that failed.
    pub fn retries(&self, prefs: &AppPrefs) -> Vec<PrefSave> {
        self.0
            .iter()
            .filter_map(|key| match key {
                PrefKey::Theme => Some(PrefSave::Theme(prefs.theme)),
                PrefKey::Mono => Some(PrefSave::Mono(prefs.mono)),
                PrefKey::TextSize => Some(PrefSave::TextSize(prefs.text_size)),
                PrefKey::CheckForUpdates => {
                    Some(PrefSave::CheckForUpdates(prefs.check_for_updates))
                }
                PrefKey::WelcomeShown => None,
            })
            .collect()
    }
}

/// Saves the interface's preferences off the main thread, one save at a time.
pub struct PrefsWriter {
    saves: async_channel::Sender<PrefSave>,
    reports: async_channel::Sender<SaveReport>,
}

impl PrefsWriter {
    /// Starts the one thread that saves, for the app's life. Each save is made by `store`, and
    /// each outcome is sent to `reports`.
    pub fn start(
        store: impl FnMut(PrefSave) -> io::Result<()> + Send + 'static,
        reports: async_channel::Sender<SaveReport>,
    ) -> Self {
        let (saves, queued) = async_channel::unbounded();
        let outcomes = reports.clone();
        let thread = std::thread::Builder::new()
            .name("rdx-interface-prefs".into())
            .spawn(move || {
                run(&queued, store, |report| {
                    // Closed only as the app quits.
                    let _ = outcomes.send_blocking(report);
                });
            });
        if let Err(error) = thread {
            eprintln!("The preferences are not saved: {error}");
        }
        Self { saves, reports }
    }

    /// Saves `save` once the saves before it are done, unless a later save of its key comes
    /// first. If nothing is left to save with, the save is reported failed.
    pub fn save(&self, save: PrefSave) {
        if self.saves.try_send(save).is_err() {
            let _ = self.reports.try_send(SaveReport {
                key: save.key(),
                result: Err(io::ErrorKind::BrokenPipe),
            });
        }
    }
}

/// Makes `save` in the installed channel's store.
pub fn store(save: PrefSave) -> io::Result<()> {
    match save {
        PrefSave::Theme(theme) => prefs::save_theme(theme),
        PrefSave::Mono(mono) => prefs::save_mono(mono),
        PrefSave::TextSize(size) => prefs::save_text_size(size),
        PrefSave::CheckForUpdates(on) => prefs::save_check_for_updates(on),
        PrefSave::WelcomeShown => prefs::save_welcome_shown(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn size(percent: u16) -> TextSize {
        crate::text_size::from_percent(percent).expect("a step")
    }

    /// Saves asked for while one runs wait for it: of one key only the latest is made, and
    /// what is left is made in the order the saves were last asked for.
    #[test]
    fn saves_asked_for_while_one_runs_are_coalesced_by_key_and_made_in_order() {
        let (saves, queued) = async_channel::unbounded();
        let (started, has_started) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        let (made, was_made) = mpsc::channel();
        let writer = std::thread::spawn(move || {
            let mut is_first = true;
            run(
                &queued,
                |save| {
                    if std::mem::take(&mut is_first) {
                        started.send(()).expect("the test is waiting");
                        released.recv().expect("the test releases the first save");
                    }
                    made.send(save).expect("the test is reading");
                    Ok(())
                },
                |_| {},
            );
        });
        saves.send_blocking(PrefSave::Theme(Theme::Light)).unwrap();
        has_started.recv().expect("the first save started");
        for later in [
            PrefSave::Theme(Theme::Dark),
            PrefSave::Mono(Mono::System),
            PrefSave::Theme(Theme::System),
        ] {
            saves.send_blocking(later).unwrap();
        }
        release.send(()).unwrap();
        drop(saves);
        writer.join().expect("the writer ends with its senders");
        let made: Vec<PrefSave> = was_made.iter().collect();
        assert_eq!(
            made,
            [
                PrefSave::Theme(Theme::Light),
                PrefSave::Mono(Mono::System),
                PrefSave::Theme(Theme::System),
            ]
        );
    }

    /// Each save is reported under its own key with its own outcome, so one that failed does
    /// not make another look failed.
    #[test]
    fn each_save_reports_its_own_key_and_outcome() {
        let (saves, queued) = async_channel::unbounded();
        for save in [PrefSave::Theme(Theme::Dark), PrefSave::Mono(Mono::System)] {
            saves.send_blocking(save).unwrap();
        }
        drop(saves);
        let mut reports = Vec::new();
        run(
            &queued,
            |save| match save {
                PrefSave::Mono(_) => Err(io::ErrorKind::PermissionDenied.into()),
                _ => Ok(()),
            },
            |report| reports.push(report),
        );
        assert_eq!(
            reports,
            [
                SaveReport {
                    key: PrefKey::Theme,
                    result: Ok(())
                },
                SaveReport {
                    key: PrefKey::Mono,
                    result: Err(io::ErrorKind::PermissionDenied)
                },
            ]
        );
    }

    fn failed(key: PrefKey) -> SaveReport {
        SaveReport {
            key,
            result: Err(io::ErrorKind::Other),
        }
    }

    fn saved(key: PrefKey) -> SaveReport {
        SaveReport {
            key,
            result: Ok(()),
        }
    }

    /// A choice stays failed until a later save of that choice succeeds; a save of another
    /// choice clears nothing.
    #[test]
    fn a_failed_choice_stays_failed_until_a_later_save_of_it_succeeds() {
        let mut failures = Failures::default();
        failures.record(failed(PrefKey::Theme));
        failures.record(failed(PrefKey::Theme));
        failures.record(saved(PrefKey::Mono));
        assert!(failures.has_failed());
        failures.record(saved(PrefKey::Theme));
        assert!(!failures.has_failed());
    }

    /// Retry saves the values the choices have now, not the ones that failed, and only for
    /// the choices that failed: the update check's switch is one. Saves the page does not show
    /// are not its to retry.
    #[test]
    fn retry_saves_the_current_value_of_each_choice_that_failed() {
        let mut failures = Failures::default();
        failures.record(failed(PrefKey::Mono));
        failures.record(failed(PrefKey::TextSize));
        failures.record(failed(PrefKey::CheckForUpdates));
        failures.record(failed(PrefKey::WelcomeShown));
        let prefs = AppPrefs {
            theme: Theme::Dark,
            mono: Mono::System,
            text_size: size(150),
            check_for_updates: false,
            ..AppPrefs::default()
        };
        assert_eq!(
            failures.retries(&prefs),
            [
                PrefSave::Mono(Mono::System),
                PrefSave::TextSize(size(150)),
                PrefSave::CheckForUpdates(false),
            ]
        );
    }
}
