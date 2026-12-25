//! What `connect` tells the agent of a session it could not make, by kind, from what the
//! session says of itself: busy only where the host took the connection or answered.

use rdx_viewer_core::facade::{AttemptReason, EndedReason, FailReason, SessionState, Unanswered};
use rdx_words::agent::connect as words;

use crate::driver::{DriverError, DriverErrorKind};

/// What a session says of itself when `connect` judges it.
pub(super) struct Seen {
    pub state: SessionState,
    pub retrying: Option<FailReason>,
    pub unanswered: Option<Unanswered>,
    /// The host answered the join: the session holds the features it settled.
    pub is_admitted: bool,
    /// The session's sentence for its state, as the agent is told it.
    pub told: Option<String>,
}

/// What the agent is told of a session that failed or is over, None while it runs. A join
/// that the host took and did not answer in time is told in the agent's own words, where the
/// core says only that the host did not answer.
pub(super) fn ended(seen: &Seen) -> Option<DriverError> {
    let (kind, told) = match seen.state {
        SessionState::Failed {
            reason: FailReason::Unreachable,
        } if seen.unanswered == Some(Unanswered::Slow) => {
            (DriverErrorKind::Busy, Some(words::SLOW.to_owned()))
        }
        SessionState::Failed { reason } => (fail_kind(reason), seen.told.clone()),
        SessionState::Ended { reason } => (ended_kind(reason), seen.told.clone()),
        SessionState::Connecting | SessionState::Presenting | SessionState::Recovering { .. } => {
            return None
        }
    };
    let message = told.unwrap_or_else(|| "The session ended.".to_owned());
    Some(DriverError::new(kind, message))
}

/// What `connect` says once its wait of `secs` seconds for a picture ran out, by where the
/// session stood then. The session is closed after it, so nothing is said of trying again.
pub(super) fn timed_out(seen: &Seen, secs: u64) -> DriverError {
    use DriverErrorKind::{Busy, Local, Timeout, Unreachable};
    if let Some(over) = ended(seen) {
        return over;
    }
    let (kind, message) = match (seen.state, seen.retrying) {
        (SessionState::Connecting, Some(FailReason::Unreachable)) => {
            if seen.unanswered == Some(Unanswered::Slow) {
                (Busy, words::slow_within(secs))
            } else {
                (Unreachable, words::no_answer_within(secs))
            }
        }
        (SessionState::Connecting, Some(FailReason::TailscaleUnavailable)) => {
            (Local, words::TAILSCALE_UNASKED.to_owned())
        }
        (SessionState::Connecting, _) if !seen.is_admitted => {
            (Timeout, words::no_answer_within(secs))
        }
        // The host admitted the session and no picture followed.
        (state, _) => {
            let kind = match state {
                // Busy only where the attempt says so: this computer's own fault, and one
                // that says nothing of load, are told as they are.
                SessionState::Recovering { reason } => attempt_kind(reason),
                _ => Busy,
            };
            let said = words::no_picture_within(secs);
            let message = match &seen.told {
                Some(told) => format!("{said} {told}"),
                None => said,
            };
            (kind, message)
        }
    };
    DriverError::new(kind, message)
}

fn fail_kind(reason: FailReason) -> DriverErrorKind {
    use DriverErrorKind::{Busy, Failed, InUse, Invalid, Local, Refused, Unavailable, Unreachable};
    match reason {
        FailReason::Attempt(reason) => attempt_kind(reason),
        FailReason::NoPresentation => Busy,
        FailReason::Busy => InUse,
        // A join the host took and did not answer in time is told as busy by `ended`.
        FailReason::Unreachable => Unreachable,
        FailReason::NotPermitted
        | FailReason::Unauthorized
        | FailReason::HostKeyMismatch
        | FailReason::HostKeysUnreadable
        | FailReason::HostKeysUnprotected
        | FailReason::DeviceNotOwned
        | FailReason::NotPaired
        | FailReason::PairingNotAccepted => Refused,
        FailReason::DirectUnavailable | FailReason::AppWindowUnavailable => Unavailable,
        FailReason::UnknownDevice | FailReason::ThisComputer => Invalid,
        FailReason::TailscaleUnavailable
        | FailReason::TailscaleNotRunning
        | FailReason::TailscaleNotFound
        | FailReason::TailscaleRefused
        | FailReason::PairingStore => Local,
        FailReason::DeviceUnclear
        | FailReason::Protocol
        | FailReason::Internal
        | FailReason::NoBinding => Failed,
        // The core may add reasons; one this build does not know says nothing more.
        _ => Failed,
    }
}

/// An attempt that ended so: the host answered, so a picture that stopped or input that
/// stopped reaching it is the host or the network too busy; a hello or handshake that never
/// came, or packets too large for the path, is the network blocking the media. Input over the
/// host's limit is this side's sending, not the host's load.
fn attempt_kind(reason: AttemptReason) -> DriverErrorKind {
    use DriverErrorKind::{Blocked, Busy, Failed, Local, Unavailable};
    match reason {
        AttemptReason::LossStorm
        | AttemptReason::NoVideo
        | AttemptReason::LivenessTimeout
        | AttemptReason::AnswerTimeout
        | AttemptReason::ClosedByPeer
        | AttemptReason::InputStalled
        | AttemptReason::RttTooHigh => Busy,
        AttemptReason::NoHello | AttemptReason::HandshakeTimeout | AttemptReason::PathMtu => {
            Blocked
        }
        AttemptReason::Unsupported | AttemptReason::Disabled => Unavailable,
        AttemptReason::SocketError | AttemptReason::DecodeFailure => Local,
        AttemptReason::InputLimit
        | AttemptReason::EncoderFailure
        | AttemptReason::TargetRefused
        | AttemptReason::BindFailed
        | AttemptReason::InvalidOffer
        | AttemptReason::InvalidAnswer
        | AttemptReason::InternalError
        | AttemptReason::None
        | AttemptReason::RateLimited
        | AttemptReason::SessionEnding
        | AttemptReason::UserStopped
        | AttemptReason::Superseded => Failed,
    }
}

fn ended_kind(reason: EndedReason) -> DriverErrorKind {
    match reason {
        EndedReason::HostStopped => DriverErrorKind::Unavailable,
        EndedReason::AccessRemoved | EndedReason::AccessUnverified | EndedReason::LanHostingOff => {
            DriverErrorKind::Refused
        }
        EndedReason::Closed | EndedReason::HostEnded | EndedReason::SignalingLost => {
            DriverErrorKind::Failed
        }
    }
}
