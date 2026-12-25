//! The one place a host's guest-link reports and refusals become the owner's sentences.

use super::{
    GuestBillingRefusal, GuestDialFault, GuestLinkClose, GuestNotAdmitted, GuestOpenRefusal,
    GuestReport, GuestSessionEnd, GuestSound, MOST_LINKS,
};
use rdx_words::guest as words;

/// The owner's sentence for one report of link `link`, its short id.
pub fn report_line(link: &str, report: GuestReport) -> String {
    match report {
        GuestReport::Dialing => words::dialing(link),
        GuestReport::Waiting => words::waiting(link),
        GuestReport::Unreachable { cause, retry_secs } => {
            words::unreachable(link, dial_words(cause), retry_secs)
        }
        GuestReport::SpliceClosed => words::splice_closed(link),
        GuestReport::NotAdmitted { why } => match why {
            GuestNotAdmitted::Unknown => words::refused_unknown(link),
            GuestNotAdmitted::Unproven => words::refused_unproven(link),
            GuestNotAdmitted::Expired => words::refused_expired(link),
            GuestNotAdmitted::Busy => words::busy(link),
            GuestNotAdmitted::Unavailable => words::unavailable(link),
            GuestNotAdmitted::Unfinished => words::unfinished(link),
            GuestNotAdmitted::OwnerSession => words::refused_owner_session(link),
        },
        GuestReport::Admitted { input, sound } => {
            let may = words::GuestMay {
                input,
                sound: sound == GuestSound::Offered,
            };
            let admitted = words::admitted(link, may);
            match sound {
                GuestSound::NotShared => format!("{admitted} {}", words::NO_SOUND),
                GuestSound::NotAsked | GuestSound::Offered => admitted,
            }
        }
        GuestReport::SessionEnded { end } => match end {
            GuestSessionEnd::GuestLeft => words::guest_left(link),
            GuestSessionEnd::Stale => words::session_stale(link),
            GuestSessionEnd::LinkOff => words::session_link_off(link),
            GuestSessionEnd::LinkExpired => words::session_link_expired(link),
            GuestSessionEnd::ScreenFailed => words::session_screen_failed(link),
            GuestSessionEnd::Damaged => words::session_damaged(link),
            GuestSessionEnd::OwnerSession => words::session_owner_session(link),
            GuestSessionEnd::HostStopped => words::session_host_stopped(link),
        },
        GuestReport::Registered => words::registered(link),
        GuestReport::BillingUnreachable => words::billing_unreachable(link),
        GuestReport::Closed { close } => match close {
            GuestLinkClose::Expired => words::closed_expired(link),
            GuestLinkClose::TurnedOff => words::closed_off(link),
            GuestLinkClose::ScreenFailed => words::closed_screen(link),
            GuestLinkClose::HostStopped => words::closed_host_stopped(link),
            GuestLinkClose::Revoked => words::closed_revoked(link),
            GuestLinkClose::BillingRefused(why) => words::closed_unbilled(link, billing_words(why)),
        },
    }
}

fn billing_words(why: GuestBillingRefusal) -> &'static str {
    match why {
        GuestBillingRefusal::Forbidden => words::BILLING_FORBIDDEN,
        GuestBillingRefusal::Conflict => words::BILLING_CONFLICT,
        GuestBillingRefusal::BadEnd => words::BILLING_BAD_END,
        GuestBillingRefusal::Ended => words::BILLING_ENDED,
        GuestBillingRefusal::UnknownIssue => words::BILLING_UNKNOWN_ISSUE,
        GuestBillingRefusal::Unavailable => words::BILLING_UNAVAILABLE,
    }
}

fn dial_words(cause: GuestDialFault) -> &'static str {
    match cause {
        GuestDialFault::Address => words::DIAL_ADDRESS,
        GuestDialFault::Connect => words::DIAL_CONNECT,
        GuestDialFault::Tls => words::DIAL_TLS,
        GuestDialFault::Upgrade => words::DIAL_UPGRADE,
        GuestDialFault::Timeout => words::DIAL_TIMEOUT,
    }
}

/// The owner's sentence for a host that minted no link.
pub fn refusal_line(refusal: GuestOpenRefusal) -> String {
    let sentence = match refusal {
        GuestOpenRefusal::NotServed => words::HOST_NOT_SERVED,
        GuestOpenRefusal::Stopping => words::HOST_STOPPING,
        GuestOpenRefusal::Unavailable => words::HOST_UNAVAILABLE,
        GuestOpenRefusal::NotRdxCli => words::ASKER_NOT_RDX_CLI,
        GuestOpenRefusal::AskerUnchecked => words::ASKER_UNCHECKED,
        GuestOpenRefusal::NoHostTeam => words::HOST_TEAM_UNREADABLE,
        GuestOpenRefusal::NoPlanKey => words::NO_PLAN_KEY,
        GuestOpenRefusal::PlanKeyUnreadable => words::PLAN_KEY_UNREADABLE,
        GuestOpenRefusal::NoPlanChannel => words::NO_PLAN_CHANNEL,
        GuestOpenRefusal::PlanRejected => words::PLAN_REJECTED,
        GuestOpenRefusal::PlanEnded => words::PLAN_ENDED,
        GuestOpenRefusal::Empty => words::LINK_EMPTY,
        GuestOpenRefusal::PastADay => words::LINK_PAST_A_DAY,
        GuestOpenRefusal::TooLong => words::LINK_TOO_LONG,
        GuestOpenRefusal::Full => return words::links_full(usize::from(MOST_LINKS)),
        GuestOpenRefusal::SpliceAddress => words::SPLICE_ADDRESS,
        GuestOpenRefusal::PageAddress => words::PAGE_ADDRESS,
        GuestOpenRefusal::Random => words::RANDOM_FAILED,
        GuestOpenRefusal::HostStartFailed => words::HOST_START_FAILED,
        GuestOpenRefusal::ScreenUnavailable => words::SCREEN_UNAVAILABLE,
        GuestOpenRefusal::ScreenFailed => words::SCREEN_FAILED,
        GuestOpenRefusal::BillingAddress => words::BILLING_ADDRESS,
        GuestOpenRefusal::NoUsageKey => words::NO_USAGE_KEY,
        GuestOpenRefusal::BillingNotServed => words::BILLING_NOT_SERVED,
        GuestOpenRefusal::BillingUnavailable => words::BILLING_START_FAILED,
        GuestOpenRefusal::ElevatedInput => words::ELEVATED_INPUT,
        GuestOpenRefusal::MicRequiresInput => rdx_words::mic::MIC_GUEST_DISALLOWED,
    };
    sentence.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The owner is told what the host gave a guest of this computer's sound: that it may hear
    /// it, nothing of sound for a link that did not ask, and that this computer shares none
    /// where the link asked and the host had none to give.
    #[test]
    fn an_admitted_guest_is_said_by_what_the_host_gave_it_of_sound() {
        let said = |sound| report_line("ABCD", GuestReport::Admitted { input: true, sound });
        let input =
            "A guest opened link ABCD. It sees this screen and may use the pointer and the \
                     keyboard.";
        assert_eq!(said(GuestSound::NotAsked), input);
        assert_eq!(
            said(GuestSound::Offered),
            "A guest opened link ABCD. It sees this screen, may hear its sound and may use the \
             pointer and the keyboard."
        );
        assert_eq!(
            said(GuestSound::NotShared),
            format!("{input} {}", words::NO_SOUND)
        );
    }

    /// `refusal_line` feeds both GUI surfaces (`app_bridge`) and host error reporting, so
    /// `MicRequiresInput` stays strictly GUI-safe (no CLI flags or terminal wording).
    #[test]
    fn mic_requires_input_refusal_uses_gui_safe_rdx_words() {
        let said = refusal_line(GuestOpenRefusal::MicRequiresInput);
        assert_eq!(said, rdx_words::mic::MIC_GUEST_DISALLOWED);
        assert!(!said.contains("--"), "{said}");
        assert!(!said.contains("rdx "), "{said}");
    }
}
