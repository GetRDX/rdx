//! Asking the trusted `rdx` for a check or the update, on a thread of its own: finding `rdx`
//! checks code signatures on macOS, so it never runs on the main thread. The thread tells its
//! one answer on a channel the runner reads, and ends with it; quitting while it runs waits for
//! nothing.
//!
//! A development build given `update-check` or `update-install` answers from a stand-in about
//! 1.5 s later instead ([`stand_in`]), and while either is given the update never asks `rdx`,
//! so an offer a stand-in made never runs a real update on this computer.

use crate::faults::Faults;
use rdx_control::app_bridge::{Answer, Fault, Request};
use rdx_ops::ops_client::OpsClient;

#[cfg(feature = "development")]
use crate::faults::{UpdateCheckOutcome, UpdateInstallOutcome};
#[cfg(feature = "development")]
use rdx_control::app_bridge::{Done, UpdateCheck};
#[cfg(feature = "development")]
use std::time::Duration;

/// How long a stand-in waits before it answers, so "Checking for updates…" and Updating… are
/// seen.
#[cfg(feature = "development")]
const STAND_IN_ANSWERS_AFTER: Duration = Duration::from_millis(1_500);

/// What an update worker tells the runner.
#[derive(Debug, PartialEq, Eq)]
pub struct Reply {
    pub answer: Result<Answer, Fault>,
    /// `true` when the calling GUI should immediately quit so the swapped build (macOS/Linux
    /// `--reopen-app`) or detached Windows updater helper (`--apply-app-update`) takes over.
    pub should_exit: bool,
}

impl Reply {
    pub fn answer(answer: Result<Answer, Fault>) -> Self {
        Self {
            answer,
            should_exit: false,
        }
    }
}

pub type Told = async_channel::Sender<Reply>;

/// Asks `request` on a thread of its own and tells the answer on `told`. False where the thread
/// could not be made: nothing was asked.
pub fn start(request: Request, faults: Faults, told: Told) -> bool {
    std::thread::Builder::new()
        .name("rdx-interface-update".into())
        .spawn(move || {
            let reply = answer(&request, faults);
            // Closed only once the window is gone; nothing is left to tell then.
            let _ = told.try_send(reply);
        })
        .is_ok()
}

#[cfg(not(feature = "development"))]
fn answer(request: &Request, _faults: Faults) -> Reply {
    ask_trusted(request)
}

#[cfg(feature = "development")]
fn answer(request: &Request, faults: Faults) -> Reply {
    match stand_in(request, faults) {
        Some(answer) => {
            std::thread::sleep(STAND_IN_ANSWERS_AFTER);
            Reply::answer(answer)
        }
        None => ask_trusted(request),
    }
}

fn ask_trusted(request: &Request) -> Reply {
    let client = OpsClient::new();
    match request {
        Request::Update { app_pid } => {
            let outcome = client.update_app(*app_pid);
            Reply {
                answer: Ok(Answer::Done(outcome.done)),
                should_exit: outcome.should_exit,
            }
        }
        _ => Reply::answer(Ok(client.call(request))),
    }
}

/// The words tests use for revisions: placeholders, never a real build.
#[cfg(feature = "development")]
const STAND_IN_CURRENT: &str = "rdx 0.2.0-rc.6 (development 1a2b3c4)";
#[cfg(feature = "development")]
const STAND_IN_PUBLISHED: &str = "rdx 0.2.0-rc.6 (development 5d6e7f8)";

/// What a stand-in answers to `request` in place of `rdx`, or None where `rdx` is asked.
#[cfg(feature = "development")]
fn stand_in(request: &Request, faults: Faults) -> Option<Result<Answer, Fault>> {
    use rdx_words::app_bridge as words;
    match request {
        Request::UpdateCheck => {
            let published = match faults.update_check()? {
                UpdateCheckOutcome::Available => Some(STAND_IN_PUBLISHED.to_owned()),
                UpdateCheckOutcome::UpToDate => None,
                UpdateCheckOutcome::Failed => {
                    return Some(Ok(Answer::Refused {
                        sentence: words::UPDATE_CHECK_FAILED.to_owned(),
                    }));
                }
            };
            Some(Ok(Answer::UpdateCheck(UpdateCheck {
                current: STAND_IN_CURRENT.to_owned(),
                published,
                sentence: words::UPDATED.to_owned(),
            })))
        }
        Request::Update { .. } => {
            let (ok, line) = match faults.update_install_stand_in()? {
                UpdateInstallOutcome::Updated => (true, words::UPDATED),
                UpdateInstallOutcome::Failed => (false, words::UPDATE_FAILED),
            };
            Some(Ok(Answer::Done(Done {
                ok,
                lines: vec![line.to_owned()],
            })))
        }
        _ => None,
    }
}

#[cfg(all(test, feature = "development"))]
mod tests {
    use super::*;
    use crate::updates::Updates;
    use rdx_app_chrome::hub::Mark;
    use rdx_words::{app_bridge, app_shell};

    fn given(kinds: &[&str]) -> Faults {
        let mut faults = Faults::default();
        for kind in kinds {
            faults.add(kind).expect("taken");
        }
        faults
    }

    const UPDATE: Request = Request::Update { app_pid: Some(7) };

    /// A stand-in offer must never run a real `rdx update` here: while either update fault is
    /// given, the update answers from a stand-in (`updated` with `update-check` alone), and
    /// only a launch with neither asks `rdx`.
    #[test]
    fn while_an_update_fault_is_given_the_update_never_asks_rdx() {
        let updated = |faults| stand_in(&UPDATE, faults).map(|answer| answer.ok());
        for kinds in [
            &["update-check:available"][..],
            &["update-check:up-to-date"],
            &["update-check:failed"],
            &["update-install:updated"],
            &["update-check:available", "update-install:updated"],
        ] {
            let Some(Some(Answer::Done(done))) = updated(given(kinds)) else {
                panic!("{kinds:?} asked rdx");
            };
            assert!(done.ok, "{kinds:?}");
        }
        let Some(Some(Answer::Done(done))) = updated(given(&["update-install:failed"])) else {
            panic!("update-install:failed asked rdx");
        };
        assert!(!done.ok);
        assert!(updated(Faults::default()).is_none());
        assert!(updated(given(&["update-timer:1:2"])).is_none());
        assert!(stand_in(&Request::UpdateCheck, given(&["update-install:updated"])).is_none());
    }

    /// `update-install:real` is the one way a stand-in offer is followed by a real update: the
    /// install asks `rdx`, and the checks (and anything else) still answer from their stand-ins.
    #[test]
    fn update_install_real_lets_the_install_ask_rdx_after_a_stand_in_check() {
        for kinds in [
            &["update-check:available", "update-install:real"][..],
            &["update-install:real"],
        ] {
            assert!(stand_in(&UPDATE, given(kinds)).is_none(), "{kinds:?}");
        }
        let faults = given(&["update-check:available", "update-install:real"]);
        assert!(matches!(
            stand_in(&Request::UpdateCheck, faults),
            Some(Ok(Answer::UpdateCheck(_)))
        ));
        // Real or a stand-in outcome, never both.
        let mut faults = given(&["update-install:real"]);
        assert!(faults.add("update-install:updated").is_err());
    }

    /// Each outcome the faults name ends as the real answer would, in the same words, so a
    /// screenshot of a fault shows what a person would see.
    #[test]
    fn each_update_fault_ends_in_the_words_of_the_answer_it_stands_for() {
        let checked = |kind: &str| {
            let mut updates = Updates::default();
            updates.check(true);
            let answer = stand_in(&Request::UpdateCheck, given(&[kind])).expect("a stand-in");
            (
                updates.checked(answer).told,
                updates.card().map(|card| card.face),
            )
        };
        let (told, card) = checked("update-check:available");
        assert_eq!(told, None);
        assert_eq!(
            card,
            Some(crate::updates::Face::Offer {
                title: app_shell::update_available(STAND_IN_PUBLISHED, STAND_IN_CURRENT),
                failure: None,
            })
        );
        assert_eq!(
            checked("update-check:up-to-date"),
            (Some((app_bridge::UPDATED.to_owned(), Mark::Ok)), None)
        );
        assert_eq!(
            checked("update-check:failed"),
            (
                None,
                Some(crate::updates::Face::CheckFailed {
                    sentence: app_bridge::UPDATE_CHECK_FAILED,
                })
            )
        );
    }
}
