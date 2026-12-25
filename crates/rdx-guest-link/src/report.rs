//! What a host reports of its links in the control protocol's terms (`rdx_control::guest`),
//! which words them.

use rdx_control::guest::{
    GuestBillingRefusal, GuestDialFault, GuestLinkClose, GuestNotAdmitted, GuestOpenRefusal,
    GuestReport, GuestSessionEnd,
};
use rdx_guest::GuestRefusal;

use crate::{
    BillingRefusal, DialFault, LinkClose, LinkEventKind, MintRefusal, NotAdmitted, PlanKeyError,
    SessionEnd, StartError,
};

impl From<LinkEventKind> for GuestReport {
    fn from(kind: LinkEventKind) -> Self {
        match kind {
            LinkEventKind::Dialing => Self::Dialing,
            LinkEventKind::Waiting => Self::Waiting,
            LinkEventKind::Unreachable { cause, retry } => Self::Unreachable {
                cause: dial_fault(cause),
                retry_secs: retry.as_secs().max(1),
            },
            LinkEventKind::SpliceClosed => Self::SpliceClosed,
            LinkEventKind::NotAdmitted(not) => Self::NotAdmitted {
                why: not_admitted(not),
            },
            LinkEventKind::Admitted { input, sound } => Self::Admitted { input, sound },
            LinkEventKind::SessionEnded(end) => Self::SessionEnded {
                end: session_end(end),
            },
            LinkEventKind::Registered => Self::Registered,
            LinkEventKind::BillingUnreachable => Self::BillingUnreachable,
            LinkEventKind::Closed(close) => Self::Closed {
                close: match close {
                    LinkClose::Expired => GuestLinkClose::Expired,
                    LinkClose::TurnedOff => GuestLinkClose::TurnedOff,
                    LinkClose::ScreenFailed => GuestLinkClose::ScreenFailed,
                    LinkClose::HostStopped => GuestLinkClose::HostStopped,
                    LinkClose::Revoked => GuestLinkClose::Revoked,
                    LinkClose::BillingRefused(refusal) => {
                        GuestLinkClose::BillingRefused(billing_refusal(refusal))
                    }
                },
            },
        }
    }
}

fn billing_refusal(refusal: BillingRefusal) -> GuestBillingRefusal {
    match refusal {
        BillingRefusal::Forbidden => GuestBillingRefusal::Forbidden,
        BillingRefusal::Conflict => GuestBillingRefusal::Conflict,
        BillingRefusal::BadEnd => GuestBillingRefusal::BadEnd,
        BillingRefusal::Ended => GuestBillingRefusal::Ended,
        BillingRefusal::UnknownIssue => GuestBillingRefusal::UnknownIssue,
        BillingRefusal::Unavailable => GuestBillingRefusal::Unavailable,
    }
}

fn dial_fault(cause: DialFault) -> GuestDialFault {
    match cause {
        DialFault::Address => GuestDialFault::Address,
        DialFault::Connect => GuestDialFault::Connect,
        DialFault::Tls => GuestDialFault::Tls,
        DialFault::Upgrade => GuestDialFault::Upgrade,
        DialFault::Timeout => GuestDialFault::Timeout,
    }
}

fn not_admitted(not: NotAdmitted) -> GuestNotAdmitted {
    match not {
        NotAdmitted::Refused(GuestRefusal::Unknown) => GuestNotAdmitted::Unknown,
        NotAdmitted::Refused(GuestRefusal::Unproven) => GuestNotAdmitted::Unproven,
        NotAdmitted::Refused(GuestRefusal::Expired) => GuestNotAdmitted::Expired,
        NotAdmitted::Busy => GuestNotAdmitted::Busy,
        NotAdmitted::Unavailable => GuestNotAdmitted::Unavailable,
        NotAdmitted::Unfinished => GuestNotAdmitted::Unfinished,
        NotAdmitted::OwnerSession => GuestNotAdmitted::OwnerSession,
    }
}

fn session_end(end: SessionEnd) -> GuestSessionEnd {
    match end {
        SessionEnd::GuestLeft => GuestSessionEnd::GuestLeft,
        SessionEnd::Stale => GuestSessionEnd::Stale,
        SessionEnd::LinkOff => GuestSessionEnd::LinkOff,
        SessionEnd::LinkExpired => GuestSessionEnd::LinkExpired,
        SessionEnd::ScreenFailed => GuestSessionEnd::ScreenFailed,
        SessionEnd::Damaged => GuestSessionEnd::Damaged,
        SessionEnd::OwnerSession => GuestSessionEnd::OwnerSession,
        SessionEnd::HostStopped => GuestSessionEnd::HostStopped,
    }
}

impl From<MintRefusal> for GuestOpenRefusal {
    fn from(refusal: MintRefusal) -> Self {
        match refusal {
            MintRefusal::PlanRejected => Self::PlanRejected,
            MintRefusal::PlanEnded => Self::PlanEnded,
            MintRefusal::Empty => Self::Empty,
            MintRefusal::TooLong => Self::TooLong,
            MintRefusal::Full => Self::Full,
            MintRefusal::SpliceAddress => Self::SpliceAddress,
            MintRefusal::PageAddress => Self::PageAddress,
            MintRefusal::Random => Self::Random,
            MintRefusal::ScreenFailed => Self::ScreenFailed,
            MintRefusal::NoUsageKey => Self::NoUsageKey,
            MintRefusal::BillingAddress => Self::BillingAddress,
            MintRefusal::BillingNotBuilt => Self::BillingNotServed,
            MintRefusal::BillingUnavailable => Self::BillingUnavailable,
            MintRefusal::MicRequiresInput => Self::MicRequiresInput,
        }
    }
}

impl From<StartError> for GuestOpenRefusal {
    fn from(error: StartError) -> Self {
        match error {
            StartError::Thread => Self::HostStartFailed,
            StartError::Random => Self::Random,
        }
    }
}

impl From<PlanKeyError> for GuestOpenRefusal {
    fn from(error: PlanKeyError) -> Self {
        match error {
            PlanKeyError::Missing => Self::NoPlanKey,
            PlanKeyError::Unreadable => Self::PlanKeyUnreadable,
            PlanKeyError::NoChannel => Self::NoPlanChannel,
        }
    }
}
