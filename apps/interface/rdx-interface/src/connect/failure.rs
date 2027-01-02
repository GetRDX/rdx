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

use rdx_app_chrome::connect::{ConnectState, FailureAction};
use rdx_control::app_bridge::{Fault, JoinFailure};
use rdx_ops::ops_client::{JoinFailureDetail, TailscaleFailureKind};
use rdx_words::interface as words;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum End {
    NotFound(Fault),
    NotStarted(Fault),
    Unsaid { fault: Fault, has_launched: bool },
    Failed(JoinFailureDetail),
}

impl End {
    pub fn failed(kind: JoinFailure) -> Self {
        Self::Failed(JoinFailureDetail {
            kind,
            tailscale: None,
        })
    }
}

pub fn failure(end: &End) -> ConnectState {
    match end {
        End::NotFound(_) | End::NotStarted(_) => failed(words::HELPER_FAILED, true),
        End::Unsaid {
            has_launched: true, ..
        } => failed(words::JOIN_UNCONFIRMED, false),
        End::Unsaid { .. } => failed(words::HELPER_STOPPED, true),
        End::Failed(detail) => match detail.tailscale {
            Some(kind) => tailscale_failure(kind),
            None => {
                let (sentence, can_retry) = joined(detail.kind);
                failed(sentence, can_retry)
            }
        },
    }
}

pub fn tailscale_failure(kind: TailscaleFailureKind) -> ConnectState {
    let (sentence, can_retry, actions) = match kind {
        TailscaleFailureKind::NotInstalled => (words::JOIN_TAILSCALE_NOT_INSTALLED, true, vec![]),
        TailscaleFailureKind::NotRunning => (words::JOIN_TAILSCALE_NOT_RUNNING, true, vec![]),
        TailscaleFailureKind::SignedOut => (words::JOIN_TAILSCALE_SIGNED_OUT, true, vec![]),
        TailscaleFailureKind::WaitingForApproval => (
            words::JOIN_TAILSCALE_WAITING_APPROVAL,
            true,
            vec![FailureAction::OpenTailscaleAcls],
        ),
        TailscaleFailureKind::KeyExpired => (words::JOIN_TAILSCALE_KEY_EXPIRED, true, vec![]),
        TailscaleFailureKind::Tagged => (
            words::JOIN_TAILSCALE_TAGGED,
            true,
            vec![FailureAction::OpenTailscaleAcls],
        ),
        TailscaleFailureKind::Shared => (words::JOIN_TAILSCALE_SHARED, false, vec![]),
        TailscaleFailureKind::Refused => (words::JOIN_TAILSCALE_REFUSED, true, vec![]),
        TailscaleFailureKind::NotPermitted => (
            words::JOIN_TAILSCALE_NOT_PERMITTED,
            true,
            vec![
                FailureAction::CopyJsonGrant,
                FailureAction::OpenTailscaleAcls,
            ],
        ),
        TailscaleFailureKind::HostKeyMismatch => (
            words::JOIN_TAILSCALE_HOST_KEY_MISMATCH,
            true,
            vec![FailureAction::ClearSavedKey],
        ),
        TailscaleFailureKind::WrongTailnet => (words::JOIN_TAILSCALE_WRONG_TAILNET, false, vec![]),
        TailscaleFailureKind::ThisComputer => (words::JOIN_TAILSCALE_THIS_COMPUTER, false, vec![]),
        TailscaleFailureKind::Ambiguous => (words::JOIN_TAILSCALE_AMBIGUOUS, false, vec![]),
        TailscaleFailureKind::RelayedTimeout => {
            (words::JOIN_TAILSCALE_RELAYED_TIMEOUT, true, vec![])
        }
        TailscaleFailureKind::PortBlocked => (
            words::JOIN_TAILSCALE_PORT_BLOCKED,
            true,
            vec![FailureAction::OpenTailscaleAcls],
        ),
        TailscaleFailureKind::NotFound | TailscaleFailureKind::Unavailable => {
            (words::JOIN_UNREACHABLE, true, vec![])
        }
        TailscaleFailureKind::OtherVersion => (words::JOIN_FAILED, true, vec![]),
        TailscaleFailureKind::Unauthorized => (
            words::JOIN_NOT_ALLOWED,
            true,
            vec![
                FailureAction::CopyJsonGrant,
                FailureAction::OpenTailscaleAcls,
            ],
        ),
    };
    ConnectState::failed_with_actions(sentence, can_retry, actions)
}

fn joined(kind: JoinFailure) -> (&'static str, bool) {
    match kind {
        JoinFailure::AppMissing | JoinFailure::PinMismatch => (words::JOIN_APP_MISSING, true),
        JoinFailure::NotAllowed => (words::JOIN_NOT_ALLOWED, true),
        JoinFailure::Unreachable => (words::JOIN_UNREACHABLE, true),
        JoinFailure::NeedsPairing => (words::NEEDS_PAIRING, true),
        JoinFailure::TimedOut => (words::JOIN_TIMED_OUT, true),
        JoinFailure::Busy => (words::JOIN_BUSY, true),
        JoinFailure::Unconfirmed => (words::JOIN_UNCONFIRMED, false),
        JoinFailure::Canceled | JoinFailure::Other => (words::JOIN_FAILED, true),
        JoinFailure::AppStreamLocked => (words::JOIN_APP_STREAM_LOCKED, true),
        JoinFailure::AppStreamUnchecked => (words::JOIN_APP_STREAM_UNCHECKED, true),
        JoinFailure::AppStreamUnavailable => (words::JOIN_APP_STREAM_UNAVAILABLE, false),
    }
}

pub(super) fn failed(sentence: &str, can_retry: bool) -> ConnectState {
    ConnectState::failed(sentence, can_retry)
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
            (unsaid(Fault::Failed, true), words::JOIN_UNCONFIRMED, false),
            (
                End::failed(JoinFailure::AppMissing),
                words::JOIN_APP_MISSING,
                true,
            ),
            (
                End::failed(JoinFailure::PinMismatch),
                words::JOIN_APP_MISSING,
                true,
            ),
            (
                End::failed(JoinFailure::NotAllowed),
                words::JOIN_NOT_ALLOWED,
                true,
            ),
            (
                End::failed(JoinFailure::Unreachable),
                words::JOIN_UNREACHABLE,
                true,
            ),
            (
                End::failed(JoinFailure::NeedsPairing),
                words::NEEDS_PAIRING,
                true,
            ),
            (
                End::failed(JoinFailure::TimedOut),
                words::JOIN_TIMED_OUT,
                true,
            ),
            (End::failed(JoinFailure::Busy), words::JOIN_BUSY, true),
            (
                End::failed(JoinFailure::Unconfirmed),
                words::JOIN_UNCONFIRMED,
                false,
            ),
            (End::failed(JoinFailure::Canceled), words::JOIN_FAILED, true),
            (End::failed(JoinFailure::Other), words::JOIN_FAILED, true),
            (
                End::failed(JoinFailure::AppStreamLocked),
                words::JOIN_APP_STREAM_LOCKED,
                true,
            ),
            (
                End::failed(JoinFailure::AppStreamUnchecked),
                words::JOIN_APP_STREAM_UNCHECKED,
                true,
            ),
            (
                End::failed(JoinFailure::AppStreamUnavailable),
                words::JOIN_APP_STREAM_UNAVAILABLE,
                false,
            ),
        ];
        for (end, sentence, can_retry) in cases {
            assert_eq!(failure(&end), failed(sentence, can_retry), "{end:?}");
        }
    }

    #[test]
    fn every_tailscale_failure_kind_maps_to_actionable_words_and_quick_actions() {
        let cases = [
            (
                TailscaleFailureKind::NotInstalled,
                words::JOIN_TAILSCALE_NOT_INSTALLED,
                true,
                vec![],
            ),
            (
                TailscaleFailureKind::NotRunning,
                words::JOIN_TAILSCALE_NOT_RUNNING,
                true,
                vec![],
            ),
            (
                TailscaleFailureKind::SignedOut,
                words::JOIN_TAILSCALE_SIGNED_OUT,
                true,
                vec![],
            ),
            (
                TailscaleFailureKind::WaitingForApproval,
                words::JOIN_TAILSCALE_WAITING_APPROVAL,
                true,
                vec![FailureAction::OpenTailscaleAcls],
            ),
            (
                TailscaleFailureKind::KeyExpired,
                words::JOIN_TAILSCALE_KEY_EXPIRED,
                true,
                vec![],
            ),
            (
                TailscaleFailureKind::Tagged,
                words::JOIN_TAILSCALE_TAGGED,
                true,
                vec![FailureAction::OpenTailscaleAcls],
            ),
            (
                TailscaleFailureKind::Shared,
                words::JOIN_TAILSCALE_SHARED,
                false,
                vec![],
            ),
            (
                TailscaleFailureKind::Refused,
                words::JOIN_TAILSCALE_REFUSED,
                true,
                vec![],
            ),
            (
                TailscaleFailureKind::NotPermitted,
                words::JOIN_TAILSCALE_NOT_PERMITTED,
                true,
                vec![
                    FailureAction::CopyJsonGrant,
                    FailureAction::OpenTailscaleAcls,
                ],
            ),
            (
                TailscaleFailureKind::HostKeyMismatch,
                words::JOIN_TAILSCALE_HOST_KEY_MISMATCH,
                true,
                vec![FailureAction::ClearSavedKey],
            ),
            (
                TailscaleFailureKind::WrongTailnet,
                words::JOIN_TAILSCALE_WRONG_TAILNET,
                false,
                vec![],
            ),
            (
                TailscaleFailureKind::ThisComputer,
                words::JOIN_TAILSCALE_THIS_COMPUTER,
                false,
                vec![],
            ),
            (
                TailscaleFailureKind::Ambiguous,
                words::JOIN_TAILSCALE_AMBIGUOUS,
                false,
                vec![],
            ),
            (
                TailscaleFailureKind::RelayedTimeout,
                words::JOIN_TAILSCALE_RELAYED_TIMEOUT,
                true,
                vec![],
            ),
            (
                TailscaleFailureKind::PortBlocked,
                words::JOIN_TAILSCALE_PORT_BLOCKED,
                true,
                vec![FailureAction::OpenTailscaleAcls],
            ),
            (
                TailscaleFailureKind::NotFound,
                words::JOIN_UNREACHABLE,
                true,
                vec![],
            ),
            (
                TailscaleFailureKind::OtherVersion,
                words::JOIN_FAILED,
                true,
                vec![],
            ),
            (
                TailscaleFailureKind::Unauthorized,
                words::JOIN_NOT_ALLOWED,
                true,
                vec![
                    FailureAction::CopyJsonGrant,
                    FailureAction::OpenTailscaleAcls,
                ],
            ),
            (
                TailscaleFailureKind::Unavailable,
                words::JOIN_UNREACHABLE,
                true,
                vec![],
            ),
        ];
        for (kind, sentence, can_retry, actions) in cases {
            let detail = JoinFailureDetail {
                kind: JoinFailure::Other,
                tailscale: Some(kind),
            };
            assert_eq!(
                failure(&End::Failed(detail)),
                ConnectState::failed_with_actions(sentence, can_retry, actions),
                "{kind:?}"
            );
        }
    }
}
