//! The sentence each way a join can fail ends with, and whether its line offers Retry.
//!
//! Retry is offered wherever the sentence's advice ends in trying again. It is withheld only
//! where a Retry would ask for a second session the app may already hold (`Unconfirmed`, and
//! a bridge that ended unsaid after it had launched the app), or where it would meet the
//! same refusal unchanged (an app that trusts no `rdx` at all, a computer that cannot stream a
//! single app, and the target refusals of [`super::target`]). Retry is offered for
//! `NotAllowed`, `NeedsPairing` and `Busy` on purpose: each of those sentences ends in "then
//! try again", after the person has done what it says (the host's owner allowed the device,
//! the computer was paired, a session was closed), and a line that says so should offer the
//! way to do it.

use rdx_app_chrome::connect::ConnectState;
use rdx_control::app_bridge::{Fault, JoinFailure};
use rdx_words::interface as words;

/// How a join that did not hand its session over ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum End {
    /// No `rdx` to ask was found (`Client::find`).
    NotFound(Fault),
    /// The bridge could not be started (`Client::join`).
    NotStarted(Fault),
    /// The bridge started, then ended without its last step or said something this build does
    /// not read. `has_launched` once it had said `Launching`: the app may hold the session.
    Unsaid { fault: Fault, has_launched: bool },
    /// The bridge's last step said the join failed.
    Failed(JoinFailure),
}

/// The row's state for a join that ended as `end`.
pub fn failure(end: &End) -> ConnectState {
    let (sentence, can_retry) = match end {
        End::NotFound(_) | End::NotStarted(_) => (words::HELPER_FAILED, true),
        // The app may hold the session already, whatever the join then said.
        End::Unsaid {
            has_launched: true, ..
        } => (words::JOIN_UNCONFIRMED, false),
        End::Unsaid { .. } => (words::HELPER_STOPPED, true),
        End::Failed(kind) => joined(*kind),
    };
    failed(sentence, can_retry)
}

/// A join the bridge says failed as `kind`.
fn joined(kind: JoinFailure) -> (&'static str, bool) {
    match kind {
        // An app this `rdx` does not pin is as good as none: updating RDX brings the right one.
        JoinFailure::AppMissing | JoinFailure::PinMismatch => (words::JOIN_APP_MISSING, true),
        JoinFailure::NotAllowed => (words::JOIN_NOT_ALLOWED, true),
        JoinFailure::Unreachable => (words::JOIN_UNREACHABLE, true),
        JoinFailure::NeedsPairing => (words::NEEDS_PAIRING, true),
        JoinFailure::TimedOut => (words::JOIN_TIMED_OUT, true),
        JoinFailure::Busy => (words::JOIN_BUSY, true),
        // A Retry would ask the host for a second session.
        JoinFailure::Unconfirmed => (words::JOIN_UNCONFIRMED, false),
        // The interface's only cancel is its Quit, whose window shows nothing after.
        JoinFailure::Canceled | JoinFailure::Other => (words::JOIN_FAILED, true),
        // Signing in or picking a plan on the Account page lifts it.
        JoinFailure::AppStreamLocked => (words::JOIN_APP_STREAM_LOCKED, true),
        // The plan could not be checked: a working connection may let the next ask through.
        JoinFailure::AppStreamUnchecked => (words::JOIN_APP_STREAM_UNCHECKED, true),
        // This computer stays what it is: a Retry meets the same refusal.
        JoinFailure::AppStreamUnavailable => (words::JOIN_APP_STREAM_UNAVAILABLE, false),
    }
}

pub(super) fn failed(sentence: &str, can_retry: bool) -> ConnectState {
    ConnectState::Failed {
        sentence: sentence.to_owned(),
        can_retry,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_way_a_join_fails_has_its_own_sentence_and_whether_to_retry() {
        let unsaid = |fault, has_launched| End::Unsaid {
            fault,
            has_launched,
        };
        let cases = [
            (End::NotFound(Fault::Failed), words::HELPER_FAILED, true),
            (End::NotStarted(Fault::Failed), words::HELPER_FAILED, true),
            (unsaid(Fault::Failed, false), words::HELPER_STOPPED, true),
            // Once the app was launched it may hold the session: a Retry would ask for another.
            (unsaid(Fault::Failed, true), words::JOIN_UNCONFIRMED, false),
            (
                End::Failed(JoinFailure::AppMissing),
                words::JOIN_APP_MISSING,
                true,
            ),
            (
                End::Failed(JoinFailure::PinMismatch),
                words::JOIN_APP_MISSING,
                true,
            ),
            (
                End::Failed(JoinFailure::NotAllowed),
                words::JOIN_NOT_ALLOWED,
                true,
            ),
            (
                End::Failed(JoinFailure::Unreachable),
                words::JOIN_UNREACHABLE,
                true,
            ),
            (
                End::Failed(JoinFailure::NeedsPairing),
                words::NEEDS_PAIRING,
                true,
            ),
            (
                End::Failed(JoinFailure::TimedOut),
                words::JOIN_TIMED_OUT,
                true,
            ),
            (End::Failed(JoinFailure::Busy), words::JOIN_BUSY, true),
            (
                End::Failed(JoinFailure::Unconfirmed),
                words::JOIN_UNCONFIRMED,
                false,
            ),
            (End::Failed(JoinFailure::Canceled), words::JOIN_FAILED, true),
            (End::Failed(JoinFailure::Other), words::JOIN_FAILED, true),
            (
                End::Failed(JoinFailure::AppStreamLocked),
                words::JOIN_APP_STREAM_LOCKED,
                true,
            ),
            (
                End::Failed(JoinFailure::AppStreamUnchecked),
                words::JOIN_APP_STREAM_UNCHECKED,
                true,
            ),
            // This computer stays what it is: a Retry meets the same refusal.
            (
                End::Failed(JoinFailure::AppStreamUnavailable),
                words::JOIN_APP_STREAM_UNAVAILABLE,
                false,
            ),
        ];
        for (end, sentence, can_retry) in cases {
            assert_eq!(failure(&end), failed(sentence, can_retry), "{end:?}");
        }
    }
}
