//! Paste Guest Link, apart from GPUI: the clipboard's text is read by the viewer core first, and
//! only a guest link is handed on, to the RDX app, through the trusted `rdx` (the app bridge's
//! `Request::GuestOpen`). The interface does not ask the person where the link goes: the app
//! reads the link and asks, exactly as for a link from the `rdx` scheme, so the person is never
//! asked twice and a session is never opened from here.
//!
//! The link is a secret. It lives in a [`Zeroizing`] string, goes to the core (which wipes its
//! copy) and to `rdx` as a [`Secret`], and is never logged or put in a sentence.
//!
//! The hand-off runs on a thread of its own ([`start`]): finding the `rdx` checks code
//! signatures on macOS, so it never runs on the main thread. The thread tells its one answer on
//! a channel the window reads, and ends with it; quitting while it runs waits for nothing.

use rdx_app_chrome::hub::Mark;
use rdx_control::app_bridge::{Answer, Fault, GuestOpenFailure, Request, Secret};
use rdx_ops::ops_client::OpsClient;
use rdx_viewer_core::facade::{check_guest_link, guest_error_sentence};
use rdx_words::interface as words;
use zeroize::Zeroizing;

#[cfg(feature = "development")]
use crate::faults::{Faults, GuestOpenOutcome};
#[cfg(feature = "development")]
use std::time::Duration;

/// How long the `guest-open` fault waits before it answers, so the progress line is seen.
#[cfg(feature = "development")]
const FAULT_ANSWERS_AFTER: Duration = Duration::from_millis(1_500);

/// What the core made of the pasted text.
pub enum Checked {
    /// Not a guest link: the core's sentence, to be told as a failure. Nothing is handed on.
    Refused(String),
    /// A guest link, to hand to the RDX app.
    Accepted(Zeroizing<String>),
}

/// Reads `text` with the viewer core. The core is asked before anything else, and a text it
/// refuses (for any reason) goes no further.
pub fn check(text: Zeroizing<String>) -> Checked {
    match check_guest_link(String::clone(&text)) {
        Ok(_) => Checked::Accepted(text),
        Err(error) => Checked::Refused(guest_error_sentence(error)),
    }
}

/// What the window tells of the hand-off's end, with the mark of what it says. The app "is
/// opening" the link, since it reads the link and may still ask the person where it goes. A
/// sentence of the bridge itself is never shown: a window never shows what `rdx` prints.
pub fn answer_line(answer: &Result<Answer, Fault>) -> (&'static str, Mark) {
    let sentence = match answer {
        Ok(Answer::GuestOpened { failure: None }) => return (words::GUEST_LINK_HANDED, Mark::Ok),
        Ok(Answer::GuestOpened {
            failure: Some(GuestOpenFailure::AppMissing),
        }) if cfg!(target_os = "linux") => words::GUEST_LINK_OPEN_IN_BROWSER,
        Ok(Answer::GuestOpened {
            failure: Some(GuestOpenFailure::AppMissing | GuestOpenFailure::PinMismatch),
        }) => words::JOIN_APP_MISSING,
        Ok(_) => words::GUEST_LINK_NOT_HANDED,
        Err(Fault::Failed) => words::HELPER_FAILED,
    };
    (sentence, Mark::Failure)
}

/// The request that has the trusted `rdx` hand `link` to the RDX app: the pasted text as it is.
pub fn request(link: Zeroizing<String>) -> Request {
    Request::GuestOpen {
        link: Secret::new(String::clone(&link)),
    }
}

/// The bundle identifier of the RDX app of this build's channel, to yield activation to before
/// the hand-off, so its window or question comes forward.
pub fn app_bundle() -> String {
    format!("dev.panicisreal.rdx.app.{}", rdx_control::CHANNEL)
}

/// Starts the hand-off of `link` on a thread of its own and tells its answer on `told`. False
/// where the thread could not be made: nothing was asked, and `link` is gone with the closure.
#[cfg(not(feature = "development"))]
pub fn start(link: Zeroizing<String>, told: async_channel::Sender<Result<Answer, Fault>>) -> bool {
    spawn(move || {
        let answer = ask_trusted(&request(link));
        // Closed only once the window is gone; nothing is left to tell then.
        let _ = told.try_send(answer);
    })
}

/// As the build without the `development` feature does, unless `--fault guest-open:<outcome>`
/// answers as that outcome would, about 1.5 s later and without asking `rdx`.
#[cfg(feature = "development")]
pub fn start(
    link: Zeroizing<String>,
    faults: Faults,
    told: async_channel::Sender<Result<Answer, Fault>>,
) -> bool {
    spawn(move || {
        let answer = match faults.guest_open() {
            Some(outcome) => {
                drop(link);
                std::thread::sleep(FAULT_ANSWERS_AFTER);
                stand_in(outcome)
            }
            None => ask_trusted(&request(link)),
        };
        let _ = told.try_send(answer);
    })
}

fn spawn(work: impl FnOnce() + Send + 'static) -> bool {
    std::thread::Builder::new()
        .name("rdx-interface-guest-open".into())
        .spawn(work)
        .is_ok()
}

fn ask_trusted(request: &Request) -> Result<Answer, Fault> {
    Ok(OpsClient::new().call(request))
}

/// What `rdx-ops` would answer for a development fault's outcome.
#[cfg(feature = "development")]
fn stand_in(outcome: GuestOpenOutcome) -> Result<Answer, Fault> {
    let failure = match outcome {
        GuestOpenOutcome::Handed => None,
        GuestOpenOutcome::AppMissing => Some(GuestOpenFailure::AppMissing),
        GuestOpenOutcome::NotHanded => Some(GuestOpenFailure::NotHanded),
    };
    Ok(Answer::GuestOpened { failure })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_words::guest;

    /// A well-formed guest link at a host that is not this build's relay: 26 and 52 characters
    /// of the base32 alphabet are the 16-byte id and the 32-byte secret.
    fn guest_link() -> Zeroizing<String> {
        Zeroizing::new(format!(
            "https://relay.example.test/g/{}#{}",
            "A".repeat(26),
            "A".repeat(52)
        ))
    }

    fn refused(text: &str) -> Option<String> {
        match check(Zeroizing::new(text.to_owned())) {
            Checked::Refused(sentence) => Some(sentence),
            Checked::Accepted(_) => None,
        }
    }

    /// The clipboard's text is read by the viewer core before anything is handed on: what is not a
    /// guest link (nothing, plain words, a web address, a guest link with a query) is refused
    /// with the core's own sentence, and the text is not carried on. A guest link is accepted
    /// with its text unchanged.
    #[test]
    fn only_a_guest_link_is_accepted_and_anything_else_is_refused_with_the_cores_sentence() {
        for text in [
            "",
            "   ",
            "connect me please",
            "https://example.com/",
            &format!(
                "https://relay.example.test/g/{}?side=guest#{}",
                "A".repeat(26),
                "A".repeat(52)
            ),
        ] {
            assert_eq!(
                refused(text).as_deref(),
                Some(guest::NOT_A_GUEST_LINK),
                "{text:?}"
            );
        }
        let link = guest_link();
        let Checked::Accepted(accepted) = check(link.clone()) else {
            panic!("a guest link was refused");
        };
        assert_eq!(*accepted, *link);
    }

    /// What the window tells of the hand-off's end: the app is "opening" the link (it may still
    /// ask the person), a missing or mismatched app is the join's app sentence, and anything
    /// else is one plain sentence; a fault of finding or asking `rdx` is said as a join says it.
    #[test]
    fn each_end_of_the_hand_off_is_told_in_its_own_words() {
        let handed = |failure| Ok(Answer::GuestOpened { failure });
        let cases = [
            (handed(None), words::GUEST_LINK_HANDED, Mark::Ok),
            (
                handed(Some(GuestOpenFailure::AppMissing)),
                if cfg!(target_os = "linux") {
                    words::GUEST_LINK_OPEN_IN_BROWSER
                } else {
                    words::JOIN_APP_MISSING
                },
                Mark::Failure,
            ),
            (
                handed(Some(GuestOpenFailure::PinMismatch)),
                words::JOIN_APP_MISSING,
                Mark::Failure,
            ),
            (
                handed(Some(GuestOpenFailure::NotHanded)),
                words::GUEST_LINK_NOT_HANDED,
                Mark::Failure,
            ),
            (
                Ok(Answer::Refused {
                    sentence: "the bridge's own words".to_owned(),
                }),
                words::GUEST_LINK_NOT_HANDED,
                Mark::Failure,
            ),
            (
                Ok(Answer::Hosting { fault: None }),
                words::GUEST_LINK_NOT_HANDED,
                Mark::Failure,
            ),
            (Err(Fault::Failed), words::HELPER_FAILED, Mark::Failure),
        ];
        for (answer, expected, mark) in cases {
            assert_eq!(answer_line(&answer), (expected, mark), "{answer:?}");
        }
    }

    /// The link goes to `rdx` as a `GuestOpen` carrying exactly the pasted text.
    #[test]
    fn the_accepted_link_is_asked_as_a_guest_open_carrying_exactly_the_pasted_text() {
        let link = guest_link();
        let expected = (*link).clone();
        let Request::GuestOpen { link } = request(link) else {
            panic!("not a guest open");
        };
        assert_eq!(link.expose(), expected);
    }

    /// The hand-off asks for the bundle identifier of the RDX app of this build's channel, as the
    /// app declares it (`apps/macos/Sources/RDXApp/Identity.swift`, and
    /// `scripts/app/identity.test.mjs`); a drifted copy would yield activation to nothing and the
    /// app's question would open behind the interface.
    #[test]
    fn the_app_bundle_is_the_one_the_app_declares_for_this_channel() {
        let declared = match rdx_control::CHANNEL {
            "development" => "dev.panicisreal.rdx.app.development",
            "release" => "dev.panicisreal.rdx.app.release",
            other => panic!("a channel the app declares no identifier for: {other}"),
        };
        assert_eq!(app_bundle(), declared);
    }

    /// Each outcome the `guest-open` fault names ends the hand-off in the words the real answer
    /// would, so a screenshot of the fault shows what a person would see.
    #[cfg(feature = "development")]
    #[test]
    fn each_guest_open_fault_ends_in_the_words_of_the_answer_it_stands_for() {
        for (outcome, expected, mark) in [
            (GuestOpenOutcome::Handed, words::GUEST_LINK_HANDED, Mark::Ok),
            (
                GuestOpenOutcome::AppMissing,
                if cfg!(target_os = "linux") {
                    words::GUEST_LINK_OPEN_IN_BROWSER
                } else {
                    words::JOIN_APP_MISSING
                },
                Mark::Failure,
            ),
            (
                GuestOpenOutcome::NotHanded,
                words::GUEST_LINK_NOT_HANDED,
                Mark::Failure,
            ),
        ] {
            assert_eq!(
                answer_line(&stand_in(outcome)),
                (expected, mark),
                "{outcome:?}"
            );
        }
    }
}
