//! Why a join failed, as the app bridge's `JoinFailure` says it, read off the error the join's
//! path ends with. `rdx join` prints the same errors and never asks this: a site whose reason
//! cannot be told from anything else carries its kind in the error itself ([`failed`]), with
//! the words it always had.

use super::OwnerError;
use crate::local_facts::Cause;
use rdx_control::app_bridge::JoinFailure;
use rdx_control::client_owner::wire;
use std::io;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TailscaleFailureKind {
    NotInstalled,
    NotRunning,
    SignedOut,
    WaitingForApproval,
    KeyExpired,
    Tagged,
    Shared,
    Refused,
    NotPermitted,
    HostKeyMismatch,
    WrongTailnet,
    ThisComputer,
    Ambiguous,
    RelayedTimeout,
    PortBlocked,
    NotFound,
    OtherVersion,
    Unauthorized,
    Unavailable,
}

impl TailscaleFailureKind {
    pub fn from_cause(cause: Cause) -> Self {
        match cause {
            Cause::Stopped => Self::NotRunning,
            Cause::SignedOut => Self::SignedOut,
            Cause::WaitingForApproval => Self::WaitingForApproval,
            Cause::KeyExpired => Self::KeyExpired,
            Cause::Tagged => Self::Tagged,
            Cause::Shared => Self::Shared,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JoinFailureDetail {
    pub kind: JoinFailure,
    pub tailscale: Option<TailscaleFailureKind>,
}

impl JoinFailureDetail {
    pub const fn plain(kind: JoinFailure) -> Self {
        Self {
            kind,
            tailscale: None,
        }
    }

    pub const fn tailscale(kind: JoinFailure, tailscale: TailscaleFailureKind) -> Self {
        Self {
            kind,
            tailscale: Some(tailscale),
        }
    }
}

#[derive(Debug)]
struct Failed {
    detail: JoinFailureDetail,
    message: String,
}

impl std::fmt::Display for Failed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for Failed {}

pub fn failed_with_detail(
    error_kind: io::ErrorKind,
    detail: JoinFailureDetail,
    message: &str,
) -> io::Error {
    io::Error::new(
        error_kind,
        Failed {
            detail,
            message: message.to_owned(),
        },
    )
}

pub(super) fn failed_detail(detail: JoinFailureDetail, message: &str) -> io::Error {
    failed_with_detail(io::ErrorKind::InvalidData, detail, message)
}

pub fn failed_as(error_kind: io::ErrorKind, kind: JoinFailure, message: &str) -> io::Error {
    failed_with_detail(error_kind, JoinFailureDetail::plain(kind), message)
}

pub(super) fn failed(kind: JoinFailure, message: &str) -> io::Error {
    failed_detail(JoinFailureDetail::plain(kind), message)
}

pub fn failure_detail(error: &io::Error) -> JoinFailureDetail {
    use crate::component::AppLookupError;
    let cause = error.get_ref();
    if let Some(failed) = cause.and_then(|cause| cause.downcast_ref::<Failed>()) {
        return failed.detail;
    }
    if let Some(owner) = cause.and_then(|cause| cause.downcast_ref::<OwnerError>()) {
        return JoinFailureDetail::plain(owner_failure(owner.code));
    }
    let kind = match cause.and_then(|cause| cause.downcast_ref::<AppLookupError>()) {
        Some(AppLookupError::Absent(_)) => JoinFailure::AppMissing,
        Some(AppLookupError::InvalidPin(_) | AppLookupError::Mismatch(_)) => {
            JoinFailure::PinMismatch
        }
        None if error.kind() == io::ErrorKind::Interrupted => JoinFailure::Canceled,
        None => JoinFailure::Other,
    };
    JoinFailureDetail::plain(kind)
}

pub fn failure_kind(error: &io::Error) -> JoinFailure {
    failure_detail(error).kind
}

#[cfg(test)]
pub(super) fn probed_failure(code: wire::ErrorCode, found: crate::refusal::Found) -> JoinFailure {
    probed_detail(code, found, &[], false).kind
}

pub(super) fn probed_detail(
    code: wire::ErrorCode,
    found: crate::refusal::Found,
    local_causes: &[Cause],
    is_relayed: bool,
) -> JoinFailureDetail {
    use crate::refusal::Found;
    use rdx_session::Error::*;
    let first_cause = local_causes
        .first()
        .copied()
        .map(TailscaleFailureKind::from_cause);
    match found {
        Found::Nothing => JoinFailureDetail {
            kind: owner_failure(code),
            tailscale: first_cause.or_else(|| {
                (is_relayed
                    && matches!(
                        code,
                        wire::ErrorCode::ConnectionFailed | wire::ErrorCode::Expired
                    ))
                .then_some(TailscaleFailureKind::RelayedTimeout)
            }),
        },
        Found::Answered(_) => JoinFailureDetail {
            kind: JoinFailure::Other,
            tailscale: first_cause,
        },
        Found::Failed(NotPermitted) => JoinFailureDetail::tailscale(
            JoinFailure::NotAllowed,
            TailscaleFailureKind::NotPermitted,
        ),
        Found::Failed(TargetMismatch) => {
            JoinFailureDetail::tailscale(JoinFailure::Other, TailscaleFailureKind::HostKeyMismatch)
        }
        Found::Failed(ConnectionTimeout) => JoinFailureDetail::tailscale(
            JoinFailure::Unreachable,
            if is_relayed {
                TailscaleFailureKind::RelayedTimeout
            } else {
                first_cause.unwrap_or(TailscaleFailureKind::PortBlocked)
            },
        ),
        Found::Failed(DaemonUnavailable) => JoinFailureDetail::tailscale(
            JoinFailure::Unreachable,
            first_cause.unwrap_or(TailscaleFailureKind::Unavailable),
        ),
        Found::Failed(Io | Closed) => JoinFailureDetail {
            kind: JoinFailure::Unreachable,
            tailscale: first_cause,
        },
        Found::Failed(Timeout | IdentityTimeout) => JoinFailureDetail {
            kind: JoinFailure::TimedOut,
            tailscale: if is_relayed {
                Some(TailscaleFailureKind::RelayedTimeout)
            } else {
                first_cause
            },
        },
        Found::Failed(Busy) => JoinFailureDetail::plain(JoinFailure::Busy),
        Found::Failed(PairingNotAccepted) => JoinFailureDetail::plain(JoinFailure::NeedsPairing),
        Found::Failed(InvalidProtocol | HandshakeTimeout | LimitExceeded) => {
            JoinFailureDetail::tailscale(JoinFailure::Other, TailscaleFailureKind::OtherVersion)
        }
        Found::Failed(Unauthorized) => JoinFailureDetail::tailscale(
            JoinFailure::Other,
            first_cause.unwrap_or(TailscaleFailureKind::Unauthorized),
        ),
        Found::Failed(DirectUnavailable) => JoinFailureDetail::plain(JoinFailure::Other),
    }
}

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

    #[test]
    fn probed_detail_preserves_structured_tailscale_failure_causes() {
        use crate::refusal::Found;
        use rdx_session::Error as Session;
        assert_eq!(
            probed_detail(
                ConnectionFailed,
                Found::Failed(Session::NotPermitted),
                &[],
                false
            ),
            JoinFailureDetail::tailscale(
                JoinFailure::NotAllowed,
                TailscaleFailureKind::NotPermitted
            )
        );
        assert_eq!(
            probed_detail(
                ConnectionFailed,
                Found::Failed(Session::TargetMismatch),
                &[],
                false
            ),
            JoinFailureDetail::tailscale(JoinFailure::Other, TailscaleFailureKind::HostKeyMismatch)
        );
        assert_eq!(
            probed_detail(
                ConnectionFailed,
                Found::Failed(Session::ConnectionTimeout),
                &[],
                false
            ),
            JoinFailureDetail::tailscale(
                JoinFailure::Unreachable,
                TailscaleFailureKind::PortBlocked
            )
        );
        assert_eq!(
            probed_detail(
                ConnectionFailed,
                Found::Failed(Session::ConnectionTimeout),
                &[],
                true
            ),
            JoinFailureDetail::tailscale(
                JoinFailure::Unreachable,
                TailscaleFailureKind::RelayedTimeout
            )
        );
        assert_eq!(
            probed_detail(ConnectionFailed, Found::Nothing, &[Cause::Tagged], false),
            JoinFailureDetail::tailscale(JoinFailure::Unreachable, TailscaleFailureKind::Tagged)
        );
        let detail = JoinFailureDetail::tailscale(
            JoinFailure::NotAllowed,
            TailscaleFailureKind::NotPermitted,
        );
        let err = failed_detail(detail, "refused");
        assert_eq!(failure_detail(&err), detail);
        assert_eq!(failure_kind(&err), JoinFailure::NotAllowed);
    }
}
