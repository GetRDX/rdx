//! The update `rdx tui` makes as it opens. On a thread of its own, so that neither a slow nor
//! an absent network holds up the interface, it asks the channel for its newest build and,
//! where that is newer, installs it with the code of `rdx update` (one update of a folder at a
//! time, and none after this process installed one). The interface goes on running the build
//! it started with; the notice strip says that a newer one is in place and that opening rdx
//! again uses it. Nothing is asked and nothing waits on it. A failure is not shown: it is
//! written to the activity log (`l`), where a person who wonders can read why.
//!
//! Only a build made for distribution does this: one compiled with `RDX_AUTO_UPDATE=1`, which
//! `scripts/windows/build_dev.ps1` sets with `-ComponentBaseUrl`. Any
//! other build, such as one in a cargo target folder, would be replaced by the published one.
//! The Settings card's "Update at launch" turns it off and on again for every launch, and
//! setting `RDX_NO_AUTO_UPDATE` to `1` when rdx runs leaves it out whatever is saved. `rdx
//! update` and `/update` work in every build.
use super::app::Msg;
use super::effects::panic_text;
use super::model::Tone;
use super::state::{LogEntry, State};
use crate::local_settings::Switch;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::mpsc::Sender;
use std::thread::{self, JoinHandle};

/// The environment variable that, set to `1` when rdx runs, turns the update at launch off.
const OPT_OUT: &str = "RDX_NO_AUTO_UPDATE";
/// What the activity log calls it.
const LABEL: &str = "update at launch";

/// What the update at launch did, where there is anything to say: the version line of the
/// build it installed, or why it failed.
pub type Outcome = Result<String, String>;

pub fn landed(state: &mut State, outcome: Outcome) {
    let entry = match outcome {
        Ok(published) => {
            let line = format!("Updated to {published}. Relaunch rdx to use it.");
            state.notify(line.clone(), Tone::Good);
            LogEntry {
                label: LABEL.into(),
                has_succeeded: true,
                lines: vec![line],
            }
        }
        Err(reason) => LogEntry {
            label: LABEL.into(),
            has_succeeded: false,
            lines: vec![crate::discovery::safe_line(&reason)],
        },
    };
    state.record(entry);
}

/// Whether this build was compiled with `RDX_AUTO_UPDATE=1`, as a build made for distribution is.
pub(super) fn is_built_to_update() -> bool {
    option_env!("RDX_AUTO_UPDATE") == Some("1")
}

/// Whether `RDX_NO_AUTO_UPDATE=1` is set for this run.
pub(super) fn is_opted_out() -> bool {
    std::env::var_os(OPT_OUT).is_some_and(|value| value == "1")
}

/// Whether an update runs at launch: in a build made to update, while the setting saved in
/// the Settings card is on (a setting that cannot be read is off) and `RDX_NO_AUTO_UPDATE=1`
/// is not set.
fn starts(is_built: bool, is_opted_out: bool, saved: Switch) -> bool {
    is_built && !is_opted_out && saved.is_on()
}

/// The thread of the update at launch, where there is one.
pub struct LaunchUpdate(Option<JoinHandle<()>>);

impl LaunchUpdate {
    /// Starts the update where `starts` says one runs; `saved` is the setting as the
    /// interface read it as it started.
    pub fn spawn(messages: &Sender<Msg>, saved: Switch) -> Self {
        if !starts(is_built_to_update(), is_opted_out(), saved) {
            return Self(None);
        }
        let messages = messages.clone();
        Self(Some(thread::spawn(move || {
            let outcome = catch_unwind(AssertUnwindSafe(crate::update::at_launch)).unwrap_or_else(
                |payload| {
                    Err(format!(
                        "The update stopped unexpectedly: {}",
                        panic_text(payload.as_ref())
                    ))
                },
            );
            if let Some(outcome) = outcome.transpose() {
                // The interface may be gone by now; then there is nobody to tell.
                let _ = messages.send(Msg::LaunchUpdate(outcome));
            }
        })))
    }

    /// The interface is leaving: no update starts to replace the program from now on, one
    /// that is replacing it finishes first, and one that is downloading or checking stops
    /// and removes its files, which is waited for at most three seconds. That covers this
    /// update and one `/update` runs on the command worker alike (`update::stop`).
    pub fn stop(self) {
        crate::update::stop();
        if let Some(thread) = self.0.filter(JoinHandle::is_finished) {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::{init, update};
    use ratatui::layout::Size;
    use std::time::Instant;

    fn start() -> State {
        init(Instant::now(), Size::new(80, 24)).0
    }

    /// A newer build put in place at launch is said in the notice strip, which also says how
    /// to use it, and the log keeps the line after the notice is gone.
    #[test]
    fn an_update_installed_at_launch_says_to_relaunch() {
        let mut state = start();
        let published = "rdx 0.2.0 (development ba9876543210)";
        let effects = update(&mut state, Msg::LaunchUpdate(Ok(published.into())));
        assert!(effects.is_empty());
        let said = "Updated to rdx 0.2.0 (development ba9876543210). Relaunch rdx to use it.";
        let notice = state.notice.as_ref().expect("a notice");
        assert_eq!((notice.text.as_str(), notice.tone), (said, Tone::Good));
        assert_eq!(
            state.log.front(),
            Some(&LogEntry {
                label: LABEL.into(),
                has_succeeded: true,
                lines: vec![said.into()],
            })
        );
    }

    /// A build made without `RDX_AUTO_UPDATE=1`, as a test build and any build in a cargo
    /// target folder is, starts no update at launch: it would put the published build in the
    /// place of the one just built.
    #[test]
    fn a_build_made_without_the_opt_in_starts_no_update_at_launch() {
        let (messages, _inbox) = std::sync::mpsc::channel();
        assert!(LaunchUpdate::spawn(&messages, Switch::On).0.is_none());
    }

    /// A build made to update starts one only while the saved setting is on and
    /// `RDX_NO_AUTO_UPDATE=1` is not set. A setting that cannot be read is off. (A build made
    /// without the opt-in is the test above, through `spawn`.)
    #[test]
    fn the_update_at_launch_runs_only_where_the_build_the_setting_and_the_environment_let_it() {
        for (is_built, is_opted_out, saved, expected) in [
            (true, false, Switch::On, true),
            (true, false, Switch::Off, false),
            (true, false, Switch::Unreadable, false),
            (true, true, Switch::On, false),
        ] {
            let starts = starts(is_built, is_opted_out, saved);
            assert_eq!(starts, expected, "{is_built} {is_opted_out} {saved:?}");
        }
    }

    /// An update at launch that failed (here, offline) takes nothing from what the strip
    /// shows: it is only logged, cleaned of what a terminal would act on.
    #[test]
    fn an_update_that_failed_at_launch_is_only_logged() {
        let mut state = start();
        state.notify("Pairing saved.", Tone::Good);
        let reason =
            "Could not download the update manifest (\u{1b}[2Jdns error). Nothing was installed.";
        update(&mut state, Msg::LaunchUpdate(Err(reason.into())));
        assert_eq!(state.notice_text(), Some("Pairing saved."));
        let entry = state.log.front().expect("a log entry");
        assert_eq!((entry.label.as_str(), entry.has_succeeded), (LABEL, false));
        assert_eq!(entry.lines.len(), 1);
        assert!(
            entry.lines[0].contains("dns error") && !entry.lines[0].contains('\u{1b}'),
            "{:?}",
            entry.lines
        );
    }
}
