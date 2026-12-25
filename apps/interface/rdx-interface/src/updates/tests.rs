//! What each surface of the updater shows, at the model the window draws from.

use super::{
    Card, CardVoice, Face, Outcome, Started, Tick, Timing, Updates, check_button, install_words,
    note, switch_note, tick,
};
use crate::commands::can_update_app;
use crate::faults::Faults;
use crate::kit::Voice;
use crate::live::Moment;
use rdx_app_chrome::hub::Mark;
use rdx_app_chrome::updater::{EVERY_MS, FIRST_CHECK_MS};
use rdx_control::app_bridge::{Answer, Done, Fault, Request, UpdateCheck};
use rdx_control::interface::UpdateFailure;
use rdx_words::{app_bridge, app_shell, interface};
use std::time::Instant;

const CURRENT: &str = "rdx 0.2.0-rc.6 (development 1a2b3c4)";
const PUBLISHED: &str = "rdx 0.2.0-rc.6 (development 5d6e7f8)";
/// A build newer than [`PUBLISHED`], which a check found after the offer was made.
const NEWER: &str = "rdx 0.2.0-rc.6 (development 9a0b1c2)";
/// What `rdx` printed of a check it could not make, which no window shows.
const PRINTED: &str = "The published build has no signature, so this rdx does not trust it.";

fn found(published: Option<&str>) -> Result<Answer, Fault> {
    Ok(Answer::UpdateCheck(UpdateCheck {
        current: CURRENT.to_owned(),
        published: published.map(str::to_owned),
        sentence: PRINTED.to_owned(),
    }))
}

fn done(ok: bool, line: &str) -> Result<Answer, Fault> {
    Ok(Answer::Done(Done {
        ok,
        lines: vec![line.to_owned()],
    }))
}

fn title() -> String {
    app_shell::update_available(PUBLISHED, CURRENT)
}

fn newer_title() -> String {
    app_shell::update_available(NEWER, CURRENT)
}

/// The log line of a timed check that was held, by how it ended.
fn timed_log(kind: &str, end: &str) -> Option<String> {
    Some(format!("[interface update] check timed: {kind}, {end}"))
}

/// An offer of [`PUBLISHED`], found by a check asked for or not.
fn offered(on_request: bool) -> Updates {
    let mut updates = Updates::default();
    updates.check(on_request);
    updates.checked(found(Some(PUBLISHED)));
    updates
}

fn faces(updates: &Updates) -> Option<Face> {
    updates.card().map(|card| card.face)
}

/// A timed tick decides by the switch as it stands when the tick comes, and one that comes
/// before the saved preferences are read waits for them rather than taking the default.
#[test]
fn a_timed_tick_waits_for_the_saved_switch_and_checks_only_while_it_is_on() {
    assert_eq!(tick(false, true), Tick::Wait);
    assert_eq!(tick(false, false), Tick::Wait);
    assert_eq!(tick(true, false), Tick::Skip);
    assert_eq!(tick(true, true), Tick::Check);
}

/// The timed checks keep the shells' cadence (`rdx_app_chrome::updater`) unless the
/// `update-timer` fault names another.
#[test]
fn the_timed_checks_keep_the_shells_cadence() {
    assert_eq!(
        Timing::of(&Faults::default()),
        Timing {
            first_ms: u64::from(FIRST_CHECK_MS),
            every_ms: u64::from(EVERY_MS),
        }
    );
}

#[cfg(feature = "development")]
#[test]
fn the_update_timer_fault_sets_the_timed_checks_wait_and_period() {
    let mut faults = Faults::default();
    faults.add("update-timer:3000:20000").expect("taken");
    assert_eq!(
        Timing::of(&faults),
        Timing {
            first_ms: 3000,
            every_ms: 20000,
        }
    );
}

/// A check on request says it is checking and then that RDX is up to date, in the app's words
/// whatever sentence the answer carried; a timed one says nothing at all. Each logs one line.
#[test]
fn a_check_on_request_tells_its_progress_and_end_and_a_timed_one_tells_nothing() {
    let mut updates = Updates::default();
    let started = updates.check(true);
    assert_eq!(started.request, Some(Request::UpdateCheck));
    assert!(started.tells_progress);
    assert!(updates.is_busy());
    assert_eq!(
        updates.checked(found(None)),
        Outcome {
            told: Some((app_bridge::UPDATED.to_owned(), Mark::Ok)),
            ends_progress: true,
            log: Some("[interface update] check asked: up_to_date".to_owned()),
            ..Outcome::default()
        }
    );
    assert!(!updates.is_busy());
    assert_eq!(updates.card(), None);

    let started = updates.check(false);
    assert_eq!(started.request, Some(Request::UpdateCheck));
    assert!(!started.tells_progress);
    assert!(
        !updates.is_busy(),
        "a timed check leaves Check for Updates alone"
    );
    assert_eq!(
        updates.checked(found(None)),
        Outcome {
            told: None,
            ends_progress: false,
            log: Some("[interface update] check timed: up_to_date".to_owned()),
            ..Outcome::default()
        }
    );
}

/// The person asks while a timed check runs: no second request, but it is now theirs, so it
/// tells its progress and what it found.
#[test]
fn a_check_asked_for_during_a_timed_one_tells_what_that_one_found() {
    let mut updates = Updates::default();
    updates.check(false);
    let asked = updates.check(true);
    assert_eq!(asked.request, None);
    assert!(asked.tells_progress);
    assert_eq!(
        updates.checked(found(None)).told,
        Some((app_bridge::UPDATED.to_owned(), Mark::Ok))
    );
}

/// A check the person asked for that failed puts up one plain sentence with Retry and Dismiss:
/// a fault of the bridge in the interface's words, anything else the app's check sentence,
/// never what `rdx` printed. Its "Checking for updates…" goes.
#[test]
fn a_failed_check_on_request_says_one_plain_sentence_on_the_card() {
    let cases = [
        (Err(Fault::Failed), interface::HELPER_FAILED),
        (
            Ok(Answer::Refused {
                sentence: PRINTED.to_owned(),
            }),
            app_bridge::UPDATE_CHECK_FAILED,
        ),
        (done(false, PRINTED), app_bridge::UPDATE_CHECK_FAILED),
    ];
    for (answer, sentence) in cases {
        let mut updates = Updates::default();
        updates.check(true);
        let outcome = updates.checked(answer);
        assert_eq!((outcome.told, outcome.ends_progress), (None, true));
        assert_eq!(
            updates.card(),
            Some(Card {
                face: Face::CheckFailed { sentence },
                is_asked: true,
            })
        );
    }
}

/// A timed check that failed stays silent: no card, nothing told.
#[test]
fn a_failed_timed_check_puts_up_nothing() {
    let mut updates = Updates::default();
    updates.check(false);
    let outcome = updates.checked(Err(Fault::Failed));
    assert_eq!(outcome.told, None);
    assert_eq!(
        outcome.log.as_deref(),
        Some("[interface update] check timed: fault")
    );
    assert_eq!(updates.card(), None);
}

/// Retry on a failed check asks again (the card goes while it runs), and Dismiss takes the card
/// away.
#[test]
fn retry_asks_again_and_dismiss_takes_the_failed_check_away() {
    let mut updates = Updates::default();
    updates.check(true);
    updates.checked(Err(Fault::Failed));
    assert_eq!(updates.check(true).request, Some(Request::UpdateCheck));
    assert_eq!(updates.card(), None);
    updates.checked(Err(Fault::Failed));
    updates.dismiss();
    assert_eq!(updates.card(), None);
}

/// A newer build is offered with the shells' title; the card is the person's news only when
/// they asked, and the Linux card has no update button (the note says why instead).
#[test]
fn a_newer_build_is_offered_as_news_only_when_it_was_asked_for() {
    for on_request in [true, false] {
        let mut updates = Updates::default();
        updates.check(on_request);
        let outcome = updates.checked(found(Some(PUBLISHED)));
        assert_eq!(outcome.told, None);
        assert_eq!(outcome.ends_progress, on_request);
        assert_eq!(
            updates.card(),
            Some(Card {
                face: Face::Offer {
                    title: title(),
                    failure: None,
                },
                is_asked: on_request,
            })
        );
    }
    let expected = if can_update_app() {
        interface::UPDATE_NOTE
    } else {
        interface::UPDATE_NOTE_PACKAGE
    };
    assert_eq!(super::note(), expected);
}

/// Later hides the offer from the timed checks; a check on request offers it again.
#[test]
fn later_takes_the_offer_away_until_the_person_asks() {
    let mut updates = offered(false);
    updates.later();
    assert_eq!(updates.card(), None);
    updates.check(false);
    updates.checked(found(Some(PUBLISHED)));
    assert_eq!(updates.card(), None);
    updates.check(true);
    updates.checked(found(Some(PUBLISHED)));
    assert!(updates.card().is_some());
}

/// The update runs through `rdx update` naming this process, so `rdx update` closes this window
/// with the rest of the app and opens it again from the new build once this process has
/// ended; it shows Updating… and takes no second click. Linux has no install at all.
#[test]
fn the_update_installs_through_rdx_naming_this_process_and_takes_one_click() {
    let mut updates = offered(false);
    let request = updates.install();
    if !can_update_app() {
        assert_eq!(request, None);
        return;
    }
    assert_eq!(
        request,
        Some(Request::Update {
            app_pid: Some(std::process::id())
        })
    );
    assert!(updates.is_busy());
    assert_eq!(updates.install(), None);
    assert_eq!(
        updates.check(true).request,
        None,
        "no check while it installs"
    );
    assert_eq!(
        updates.card(),
        Some(Card {
            face: Face::Installing { title: title() },
            is_asked: true,
        })
    );
}

/// An install that went through tells the bridge's own sentence and the card goes; one that
/// failed puts the offer back with its failure inside the card, a fault of the bridge in the
/// interface's words and anything else the app's update sentence.
#[test]
fn an_install_tells_how_it_ended() {
    if !can_update_app() {
        return;
    }
    let mut updates = offered(false);
    updates.install();
    assert_eq!(
        updates.installed(done(true, app_bridge::UPDATED_HOSTING_RESTARTED)),
        Outcome {
            told: Some((app_bridge::UPDATED_HOSTING_RESTARTED.to_owned(), Mark::Ok)),
            ends_progress: false,
            log: Some("[interface update] install: updated".to_owned()),
            is_install_failed: false,
        }
    );
    assert_eq!(updates.card(), None);

    for (answer, failure, log) in [
        (
            done(false, app_bridge::UPDATE_FAILED),
            app_bridge::UPDATE_FAILED,
            "failed",
        ),
        (Err(Fault::Failed), interface::HELPER_FAILED, "fault"),
        (
            Ok(Answer::Refused {
                sentence: PRINTED.to_owned(),
            }),
            app_bridge::UPDATE_FAILED,
            "failed",
        ),
    ] {
        let mut updates = offered(false);
        updates.install();
        let outcome = updates.installed(answer);
        assert_eq!(outcome.told, None);
        assert_eq!(
            outcome.log,
            Some(format!("[interface update] install: {log}"))
        );
        assert_eq!(
            updates.card(),
            Some(Card {
                face: Face::Offer {
                    title: title(),
                    failure: Some(failure.to_owned()),
                },
                is_asked: true,
            })
        );
        // The update button is the retry, and the failure goes with the new attempt.
        updates.install();
        assert_eq!(faces(&updates), Some(Face::Installing { title: title() }));
    }
}

/// Mid-install the card is a status display with no actions: it holds the title and the
/// installing line, and not the note that says what the update changes, which still stands
/// under every offer, one after a failed install included. Linux's package note never shows
/// while installing, since Linux has no install.
#[test]
fn the_note_stands_under_an_offer_and_not_while_installing() {
    let mut updates = offered(false);
    let offer = faces(&updates).expect("an offer");
    assert_eq!(offer.note(), Some(note()));
    if !can_update_app() {
        assert_eq!(updates.install(), None);
        assert_eq!(updates.card().map(|card| card.face), Some(offer));
        return;
    }
    updates.install();
    let installing = faces(&updates).expect("the card");
    assert_eq!(installing, Face::Installing { title: title() });
    assert_eq!(installing.note(), None);

    updates.installed(done(false, app_bridge::UPDATE_FAILED));
    let failed = faces(&updates).expect("the offer again");
    assert!(matches!(
        &failed,
        Face::Offer {
            failure: Some(_),
            ..
        }
    ));
    assert_eq!(failed.note(), Some(note()));

    assert_eq!(Face::CheckFailed { sentence: "x" }.note(), None);
}

/// The window gives the keyboard back to the card only for an update that failed in it: the
/// card is then the offer again with its remedy. An update that went through is told and has no
/// card, a failed check has other buttons, and an answer nothing waited for changes nothing.
#[test]
fn only_an_install_that_failed_in_the_window_asks_for_the_keyboard_on_the_card() {
    if !can_update_app() {
        return;
    }
    for answer in [
        done(false, app_bridge::UPDATE_FAILED),
        Err(Fault::Failed),
        Ok(Answer::Refused {
            sentence: PRINTED.to_owned(),
        }),
    ] {
        let mut updates = offered(false);
        updates.install();
        assert!(updates.installed(answer).is_install_failed);
    }

    let mut updates = offered(false);
    updates.install();
    assert!(
        !updates
            .installed(done(true, app_bridge::UPDATED))
            .is_install_failed
    );

    let mut updates = offered(false);
    assert!(
        !updates
            .installed(done(false, app_bridge::UPDATE_FAILED))
            .is_install_failed,
        "no update was running"
    );

    let mut updates = Updates::default();
    updates.check(true);
    assert!(
        !updates
            .checked(Ok(Answer::Refused {
                sentence: PRINTED.to_owned(),
            }))
            .is_install_failed
    );
}

/// Settings' Check for Updates… says it is checking and is disabled while a check on request
/// or an install runs, as the Windows app's button is.
#[test]
fn check_for_updates_says_checking_while_a_check_on_request_or_an_install_runs() {
    let mut updates = Updates::default();
    assert_eq!(check_button(&updates), (app_shell::CHECK_FOR_UPDATES, true));
    updates.check(false);
    assert_eq!(check_button(&updates), (app_shell::CHECK_FOR_UPDATES, true));
    updates.check(true);
    assert_eq!(
        check_button(&updates),
        (app_shell::CHECKING_FOR_UPDATES, false)
    );
    updates.checked(found(Some(PUBLISHED)));
    assert_eq!(check_button(&updates), (app_shell::CHECK_FOR_UPDATES, true));
    if can_update_app() {
        updates.install();
        assert_eq!(
            check_button(&updates),
            (app_shell::CHECKING_FOR_UPDATES, false)
        );
    }
}

/// The card a timed check put up is ambient and no live region. A card that answers the person
/// is a told live region, held one drawing as the told line holds its words; news that went
/// and came back is said again.
#[test]
fn only_a_card_the_person_asked_for_is_said_and_its_first_drawing_is_held() {
    let settled = Moment {
        moved: None,
        now: Instant::now(),
    };
    let ambient = offered(false).card();
    let mut voice = CardVoice::default();
    assert_eq!(voice.voice(ambient.as_ref(), settled).0, Voice::Plain);
    assert_eq!(voice.voice(ambient.as_ref(), settled).0, Voice::Plain);

    let asked = offered(true).card();
    assert_eq!(voice.voice(asked.as_ref(), settled), (Voice::Held, None));
    assert_eq!(voice.voice(asked.as_ref(), settled), (Voice::Told, None));
    assert_eq!(voice.voice(asked.as_ref(), settled), (Voice::Told, None));
    voice.voice(None, settled);
    assert_eq!(voice.voice(asked.as_ref(), settled), (Voice::Held, None));
}

/// A timed check that comes while an offer stands still runs, but the card is neither hidden
/// nor redrawn by it: the same card stands before, during and after its answer, and nothing is
/// told.
#[test]
fn a_timed_check_while_an_offer_stands_leaves_the_card_as_it_is() {
    let mut updates = offered(false);
    let card = updates.card();
    assert_eq!(
        updates.check(false),
        Started {
            request: Some(Request::UpdateCheck),
            tells_progress: false,
            is_held: true,
        }
    );
    assert_eq!(updates.card(), card, "while it runs");
    assert!(
        !updates.is_busy(),
        "a held timed check leaves Check for Updates alone"
    );
    assert_eq!(
        updates.held_checked(found(Some(NEWER))),
        Outcome {
            told: None,
            ends_progress: false,
            log: timed_log("available", "held"),
            ..Outcome::default()
        }
    );
    assert_eq!(updates.card(), card, "after its answer");
}

/// The held result applies when the offer goes: after Later, the build it found is offered, as
/// an ambient card.
#[test]
fn the_held_result_applies_when_the_offer_goes() {
    let mut updates = offered(false);
    updates.check(false);
    updates.held_checked(found(Some(NEWER)));
    updates.later();
    assert_eq!(
        updates.card(),
        Some(Card {
            face: Face::Offer {
                title: newer_title(),
                failure: None,
            },
            is_asked: false,
        })
    );
}

/// Later while the held check still runs: its answer applies at once, as the timed check it
/// was, with the plain log line of a timed check.
#[test]
fn a_held_check_answered_after_later_applies_at_once() {
    let mut updates = offered(false);
    updates.check(false);
    updates.later();
    assert_eq!(updates.card(), None);
    assert_eq!(
        updates.held_checked(found(Some(NEWER))),
        Outcome {
            told: None,
            ends_progress: false,
            log: Some("[interface update] check timed: available".to_owned()),
            ..Outcome::default()
        }
    );
    assert_eq!(
        faces(&updates),
        Some(Face::Offer {
            title: newer_title(),
            failure: None,
        })
    );
}

/// One held check at a time: the next tick, while one is out, asks nothing.
#[test]
fn a_timed_tick_while_a_held_check_is_out_asks_nothing() {
    let mut updates = offered(false);
    assert!(updates.check(false).request.is_some());
    assert_eq!(updates.check(false).request, None);
    updates.held_checked(found(Some(NEWER)));
    assert_eq!(
        updates.check(false).request,
        Some(Request::UpdateCheck),
        "a held answer is not a check under way"
    );
}

/// An install that failed puts its failure inside the offer; a timed check does not wipe it.
#[test]
fn a_held_timed_check_keeps_the_failure_inside_the_offer() {
    if !can_update_app() {
        return;
    }
    let mut updates = offered(false);
    updates.install();
    updates.installed(done(false, app_bridge::UPDATE_FAILED));
    let card = updates.card();
    assert!(matches!(
        faces(&updates),
        Some(Face::Offer {
            failure: Some(_),
            ..
        })
    ));
    assert!(updates.check(false).is_held);
    assert_eq!(updates.card(), card);
    updates.held_checked(found(None));
    assert_eq!(updates.card(), card);
}

/// A check the person asks for while an offer stands replaces the card at once, as ever, and
/// the held check's answer, stored or still to come, never applies afterwards.
#[test]
fn a_check_the_person_asks_for_replaces_the_offer_and_drops_the_held_check() {
    for is_answered_first in [false, true] {
        let mut updates = offered(false);
        updates.check(false);
        if is_answered_first {
            updates.held_checked(found(Some(NEWER)));
        }
        assert_eq!(
            updates.check(true),
            Started {
                request: Some(Request::UpdateCheck),
                tells_progress: true,
                is_held: false,
            }
        );
        assert_eq!(updates.card(), None, "the card goes while the check runs");
        if !is_answered_first {
            assert_eq!(
                updates.held_checked(found(Some(NEWER))).log,
                timed_log("available", "dropped")
            );
        }
        assert_eq!(
            updates.checked(found(None)).told,
            Some((app_bridge::UPDATED.to_owned(), Mark::Ok))
        );
        updates.later();
        assert_eq!(updates.card(), None, "the held answer never applied");
    }
}

/// An update that went through makes the held check moot: it asked the `rdx` that update
/// replaced, and applying it would offer the build just installed again.
#[test]
fn an_update_that_went_through_drops_the_held_check() {
    if !can_update_app() {
        return;
    }
    for is_answered_first in [true, false] {
        let mut updates = offered(false);
        updates.check(false);
        updates.install();
        if is_answered_first {
            updates.held_checked(found(Some(PUBLISHED)));
        }
        updates.installed(done(true, app_bridge::UPDATED));
        if !is_answered_first {
            assert_eq!(
                updates.held_checked(found(Some(PUBLISHED))).log,
                timed_log("available", "dropped")
            );
        }
        assert_eq!(updates.card(), None);
        updates.later();
        assert_eq!(updates.card(), None, "the build just installed came back");
    }
}

/// An update that failed puts the offer back, and the held check goes on holding until the
/// offer goes.
#[test]
fn an_update_that_failed_keeps_the_held_check_holding() {
    if !can_update_app() {
        return;
    }
    let mut updates = offered(false);
    updates.check(false);
    updates.install();
    updates.installed(done(false, app_bridge::UPDATE_FAILED));
    updates.held_checked(found(Some(NEWER)));
    assert_eq!(
        faces(&updates),
        Some(Face::Offer {
            title: title(),
            failure: Some(app_bridge::UPDATE_FAILED.to_owned()),
        })
    );
    updates.later();
    assert_eq!(
        faces(&updates),
        Some(Face::Offer {
            title: newer_title(),
            failure: None,
        })
    );
}

/// The failures `rdx update` can open a window again with, each with the bridge's sentence the
/// card says it in.
fn failures() -> [(UpdateFailure, &'static str); 3] {
    [
        (UpdateFailure::Failed, app_bridge::UPDATE_FAILED),
        (
            UpdateFailure::FolderLocked,
            app_bridge::UPDATE_APP_FOLDER_LOCKED,
        ),
        (UpdateFailure::WindowBusy, app_bridge::UPDATE_WINDOW_BUSY),
    ]
}

/// A window opened again after the update it asked for did not go through checks at once, as a
/// check on request does (also when the person asks again meanwhile, which that check answers).
/// Where it finds the build, the card is the one an update that failed in the window shows: the
/// offer with the failure inside in its own sentence, told, and the keyboard asked for on its
/// button. Later, or another check, takes the failure away for good.
#[test]
fn a_window_opened_after_a_failed_update_offers_the_build_again_with_the_failure() {
    for (failure, sentence) in failures() {
        for is_asked_again in [false, true] {
            let mut updates = Updates::default();
            assert_eq!(
                updates.after_failed_update(failure),
                Started {
                    request: Some(Request::UpdateCheck),
                    tells_progress: true,
                    is_held: false,
                }
            );
            assert!(updates.is_busy());
            assert_eq!(updates.card(), None, "nothing shows while it checks");
            if is_asked_again {
                assert_eq!(
                    updates.check(true).request,
                    None,
                    "answered by the one running"
                );
            }
            assert_eq!(
                updates.checked(found(Some(PUBLISHED))),
                Outcome {
                    told: None,
                    ends_progress: true,
                    log: Some("[interface update] check asked: available".to_owned()),
                    is_install_failed: can_update_app(),
                },
                "{failure:?}"
            );
            assert_eq!(
                updates.card(),
                Some(Card {
                    face: Face::Offer {
                        title: title(),
                        failure: can_update_app().then(|| sentence.to_owned()),
                    },
                    is_asked: true,
                }),
                "{failure:?}"
            );
        }

        let mut updates = Updates::default();
        updates.after_failed_update(failure);
        updates.checked(found(Some(PUBLISHED)));
        updates.later();
        assert_eq!(updates.card(), None);
        updates.check(true);
        updates.checked(found(Some(PUBLISHED)));
        assert_eq!(
            faces(&updates),
            Some(Face::Offer {
                title: title(),
                failure: None,
            }),
            "Later took the failure away"
        );
        updates.check(true);
        updates.checked(found(Some(PUBLISHED)));
        assert_eq!(
            faces(&updates),
            Some(Face::Offer {
                title: title(),
                failure: None,
            })
        );
    }

    let mut updates = Updates::default();
    updates.after_failed_update(UpdateFailure::Failed);
    updates.checked(found(Some(PUBLISHED)));
    updates.check(true);
    let outcome = updates.checked(found(Some(PUBLISHED)));
    assert!(!outcome.is_install_failed);
    assert_eq!(
        faces(&updates),
        Some(Face::Offer {
            title: title(),
            failure: None,
        }),
        "a second check brought the failure back"
    );
}

/// Where the window's check finds nothing newer, or fails, it is a check on request and nothing
/// more: the same told line, the same card, and the failure is gone, so a later check that finds
/// a build offers it plainly.
#[test]
fn a_window_opened_after_a_failed_update_that_finds_nothing_is_a_check_on_request() {
    for answer in [
        || found(None),
        || {
            Ok(Answer::Refused {
                sentence: PRINTED.to_owned(),
            })
        },
        || Err(Fault::Failed),
    ] {
        for (failure, _) in failures() {
            let mut asked = Updates::default();
            asked.check(true);
            let expected = asked.checked(answer());

            let mut updates = Updates::default();
            updates.after_failed_update(failure);
            assert_eq!(updates.checked(answer()), expected, "{failure:?}");
            assert_eq!(updates.card(), asked.card(), "{failure:?}");

            updates.check(true);
            assert!(!updates.checked(found(Some(PUBLISHED))).is_install_failed);
            assert_eq!(
                faces(&updates),
                Some(Face::Offer {
                    title: title(),
                    failure: None,
                }),
                "{failure:?}"
            );
        }
    }
}

/// The switch's note claims an install only where the card has an update button.
#[test]
fn the_switchs_note_claims_an_install_only_where_the_card_can_install() {
    assert_eq!(
        switch_note().contains("only when you ask"),
        can_update_app()
    );
}

/// Unrecognized raw CLI output in an install `Done` or `Refused` answer never reaches the
/// update card or told line: it maps to `rdx_words::app_bridge` copy.
#[test]
fn raw_cli_lines_in_install_answer_are_never_shown() {
    assert_eq!(
        install_words(&done(false, "rdx update: os error 13 permission denied")),
        (
            app_bridge::UPDATE_FAILED.to_owned(),
            Mark::Failure,
            "failed"
        )
    );
    assert_eq!(
        install_words(&done(true, "rdx update succeeded with raw stdout")),
        (app_bridge::UPDATED.to_owned(), Mark::Ok, "updated")
    );
    assert_eq!(
        install_words(&Ok(Answer::Refused {
            sentence: "raw stderr line".to_owned(),
        })),
        (
            app_bridge::UPDATE_FAILED.to_owned(),
            Mark::Failure,
            "failed"
        )
    );
    assert_eq!(
        install_words(&done(false, app_bridge::UPDATE_WINDOW_BUSY)),
        (
            app_bridge::UPDATE_WINDOW_BUSY.to_owned(),
            Mark::Failure,
            "failed"
        )
    );
}
