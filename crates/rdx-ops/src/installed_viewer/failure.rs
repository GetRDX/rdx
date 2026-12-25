//! Why a join failed, as the app bridge's `JoinFailure` says it, read off the error the join's
//! path ends with. `rdx join` prints the same errors and never asks this: a site whose reason
//! cannot be told from anything else carries its kind in the error itself ([`failed`]), with
//! the words it always had.

use super::OwnerError;
use rdx_control::app_bridge::JoinFailure;
use rdx_control::client_owner::wire;
use std::io;

/// A join error that carries why it failed, with the words `rdx join` says for it.
#[derive(Debug)]
struct Failed {
    kind: JoinFailure,
    message: String,
}

impl std::fmt::Display for Failed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for Failed {}

/// An error of `error_kind` that says `message`, as any other with those would, and fails a
/// join as `kind`.
pub fn failed_as(error_kind: io::ErrorKind, kind: JoinFailure, message: &str) -> io::Error {
    io::Error::new(
        error_kind,
        Failed {
            kind,
            message: message.to_owned(),
        },
    )
}

/// What `rdx_control::invalid(message)` is, failing a join as `kind`.
pub(super) fn failed(kind: JoinFailure, message: &str) -> io::Error {
    failed_as(io::ErrorKind::InvalidData, kind, message)
}

/// Why a join that ended with `error` failed: the kind it carries, else the viewer owner's code
/// or the app lookup's mark it carries, else a cancel for an interrupt, else `Other`.
pub fn failure_kind(error: &io::Error) -> JoinFailure {
    use crate::component::AppLookupError;
    let cause = error.get_ref();
    if let Some(failed) = cause.and_then(|cause| cause.downcast_ref::<Failed>()) {
        return failed.kind;
    }
    if let Some(owner) = cause.and_then(|cause| cause.downcast_ref::<OwnerError>()) {
        return owner_failure(owner.code);
    }
    match cause.and_then(|cause| cause.downcast_ref::<AppLookupError>()) {
        Some(AppLookupError::Absent(_)) => JoinFailure::AppMissing,
        Some(AppLookupError::InvalidPin(_) | AppLookupError::Mismatch(_)) => {
            JoinFailure::PinMismatch
        }
        None if error.kind() == io::ErrorKind::Interrupted => JoinFailure::Canceled,
        None => JoinFailure::Other,
    }
}

/// Why a join failed for the viewer owner's `code`, once the host itself was asked and
/// `found` is what that found (`refusal::ask`). What the host said decides where it said
/// anything: a host that answered was reached, whatever the owner's code said.
pub(super) fn probed_failure(code: wire::ErrorCode, found: crate::refusal::Found) -> JoinFailure {
    use crate::refusal::Found;
    use rdx_session::Error::*;
    match found {
        // Nothing within the wait: the owner's code is all that is known.
        Found::Nothing => owner_failure(code),
        // Its grants, or that it answers now: either way it was reached.
        Found::Answered(_) => JoinFailure::Other,
        Found::Failed(NotPermitted) => JoinFailure::NotAllowed,
        Found::Failed(DaemonUnavailable | Io | ConnectionTimeout | Closed) => {
            JoinFailure::Unreachable
        }
        Found::Failed(Timeout | IdentityTimeout) => JoinFailure::TimedOut,
        Found::Failed(Busy) => JoinFailure::Busy,
        Found::Failed(PairingNotAccepted) => JoinFailure::NeedsPairing,
        // Another build, another device or key than the one asked for, or no Direct session.
        Found::Failed(
            InvalidProtocol | HandshakeTimeout | LimitExceeded | Unauthorized | TargetMismatch
            | DirectUnavailable,
        ) => JoinFailure::Other,
    }
}

/// Why a join failed for the viewer owner's `code`. Every code has a kind: a new one does not
/// build without one.
pub(super) fn owner_failure(code: wire::ErrorCode) -> JoinFailure {
    use wire::ErrorCode::*;
    match code {
        Busy => JoinFailure::Busy,
        Expired => JoinFailure::TimedOut,
        Cancelled => JoinFailure::Canceled,
        ConnectionFailed => JoinFailure::Unreachable,
        PairingFailed => JoinFailure::NeedsPairing,
        CleanupUncertain => JoinFailure::Unconfirmed,
        InvalidRequest | Unavailable | AuthenticationFailed | Internal | DirectUnavailable => {
            JoinFailure::Other
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire::ErrorCode::*;

    /// Every code the viewer owner ends a join with fails the bridge's join as one kind, read
    /// from the error `rdx join` ends with for it. A code a Retry would meet again is not
    /// `Other`, which would offer one.
    #[test]
    fn every_owner_code_fails_a_join_as_its_kind() {
        let kinds = [
            (InvalidRequest, JoinFailure::Other),
            (Unavailable, JoinFailure::Other),
            (Busy, JoinFailure::Busy),
            (Expired, JoinFailure::TimedOut),
            (Cancelled, JoinFailure::Canceled),
            (ConnectionFailed, JoinFailure::Unreachable),
            (AuthenticationFailed, JoinFailure::Other),
            (PairingFailed, JoinFailure::NeedsPairing),
            (CleanupUncertain, JoinFailure::Unconfirmed),
            (Internal, JoinFailure::Other),
            (DirectUnavailable, JoinFailure::Other),
        ];
        for (code, kind) in kinds {
            assert_eq!(owner_failure(code), kind, "{code:?}");
            assert_eq!(
                failure_kind(&super::super::owner_error(code)),
                kind,
                "{code:?}"
            );
        }
    }

    /// A join the owner ended as unreachable, or as not authenticated, fails as what asking the
    /// host itself found where that found anything: a host that answered was reached, and is
    /// never said to be unreachable; nothing found leaves the owner's code to say it.
    #[test]
    fn a_failure_the_host_was_asked_about_fails_as_what_the_host_did() {
        use crate::refusal::{Found, Ungranted};
        use rdx_session::Error as Session;
        let answered = Found::Answered(Ungranted::default());
        let cases = [
            (ConnectionFailed, answered, JoinFailure::Other),
            (AuthenticationFailed, answered, JoinFailure::Other),
            (ConnectionFailed, Found::Nothing, JoinFailure::Unreachable),
            (AuthenticationFailed, Found::Nothing, JoinFailure::Other),
            (
                ConnectionFailed,
                Found::Failed(Session::NotPermitted),
                JoinFailure::NotAllowed,
            ),
            (
                ConnectionFailed,
                Found::Failed(Session::Io),
                JoinFailure::Unreachable,
            ),
            (
                AuthenticationFailed,
                Found::Failed(Session::Io),
                JoinFailure::Unreachable,
            ),
            (
                ConnectionFailed,
                Found::Failed(Session::ConnectionTimeout),
                JoinFailure::Unreachable,
            ),
            (
                ConnectionFailed,
                Found::Failed(Session::DaemonUnavailable),
                JoinFailure::Unreachable,
            ),
            (
                ConnectionFailed,
                Found::Failed(Session::Closed),
                JoinFailure::Unreachable,
            ),
            (
                ConnectionFailed,
                Found::Failed(Session::Timeout),
                JoinFailure::TimedOut,
            ),
            (
                ConnectionFailed,
                Found::Failed(Session::IdentityTimeout),
                JoinFailure::TimedOut,
            ),
            (
                ConnectionFailed,
                Found::Failed(Session::Busy),
                JoinFailure::Busy,
            ),
            (
                ConnectionFailed,
                Found::Failed(Session::PairingNotAccepted),
                JoinFailure::NeedsPairing,
            ),
            (
                ConnectionFailed,
                Found::Failed(Session::InvalidProtocol),
                JoinFailure::Other,
            ),
            (
                ConnectionFailed,
                Found::Failed(Session::HandshakeTimeout),
                JoinFailure::Other,
            ),
            (
                ConnectionFailed,
                Found::Failed(Session::LimitExceeded),
                JoinFailure::Other,
            ),
            (
                ConnectionFailed,
                Found::Failed(Session::Unauthorized),
                JoinFailure::Other,
            ),
            (
                ConnectionFailed,
                Found::Failed(Session::TargetMismatch),
                JoinFailure::Other,
            ),
            (
                ConnectionFailed,
                Found::Failed(Session::DirectUnavailable),
                JoinFailure::Other,
            ),
        ];
        for (code, found, kind) in cases {
            assert_eq!(probed_failure(code, found), kind, "{code:?} {found:?}");
        }
    }

    /// A marked error is what `rdx join` printed before it carried a kind: the same words and
    /// the same error kind.
    #[test]
    fn a_marked_error_says_what_it_said_and_fails_as_its_kind() {
        let words = "Session cleanup is unconfirmed. Check the viewer before joining again.";
        let marked = failed(JoinFailure::Unconfirmed, words);
        let plain = rdx_control::invalid(words);
        assert_eq!(marked.to_string(), plain.to_string());
        assert_eq!(marked.kind(), plain.kind());
        assert_eq!(failure_kind(&marked), JoinFailure::Unconfirmed);
        assert_eq!(failure_kind(&plain), JoinFailure::Other);
    }

    /// An interrupt is a cancel; an app lookup fails as what it found.
    #[test]
    fn an_interrupt_is_a_cancel_and_an_app_lookup_fails_as_what_it_found() {
        use crate::component::AppLookupError;
        let interrupted = io::Error::new(io::ErrorKind::Interrupted, "RDX join was canceled.");
        assert_eq!(failure_kind(&interrupted), JoinFailure::Canceled);
        // How the lookup marks what it found.
        type Mark = fn(io::Error) -> AppLookupError;
        let lookups: [(Mark, JoinFailure); 3] = [
            (AppLookupError::Absent, JoinFailure::AppMissing),
            (AppLookupError::InvalidPin, JoinFailure::PinMismatch),
            (AppLookupError::Mismatch, JoinFailure::PinMismatch),
        ];
        for (mark, kind) in lookups {
            let error = io::Error::from(mark(io::Error::other("lookup")));
            assert_eq!(failure_kind(&error), kind);
        }
    }
}
