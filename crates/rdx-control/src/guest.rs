//! A guest link asked of a host over a local control connection: the running RDX Host's
//! control socket on macOS, its control pipe on Windows, and a connection to a host in the
//! same process on Linux.
//!
//! One link to a connection. The asker sends [`Message::GuestLinkOpen`]; the host answers with
//! [`Message::GuestLinkRefused`], or reports each step of its link as a
//! [`Message::GuestLinkReport`] and, once the link reported that it waits at the splice, sends
//! its address once as [`Message::GuestLinkReady`]. The link belongs to the connection: a
//! [`Message::GuestLinkOff`] or the connection's end turns it off, and the host's last report
//! is [`GuestReport::Closed`]. The address carries the link's secret and goes nowhere else.
//!
//! A request may name billing's `guest-links`: the host then reports the link there by its
//! ticket, and sends [`GuestReport::Registered`] before the address, which it sends only once
//! billing registered the link.
//!
//! These are optional messages: the control protocol stays version 4, and a host from before
//! them closes the connection unanswered.

use crate::{invalid, Message};
use serde::{Deserialize, Serialize};
use std::io;

mod command;
#[cfg(any(unix, windows))]
mod connection;
mod words;

pub use command::{billing_address, built_in_billing, check, parse, Command, PlanSource, USAGE};
#[cfg(any(unix, windows))]
pub use connection::{
    GuestLeave, GuestLine, GuestLinkClient, GuestLinkLeave, GuestLinkReports, GuestLinkRequest,
    GuestOpen,
};
pub use words::{refusal_line, report_line};

/// The longest splice or page address a request may name, in bytes. `parse` refuses a longer
/// one in its own words (`SPLICE_TOO_LONG`, `PAGE_TOO_LONG`).
pub const MAX_ADDRESS: usize = 2048;
/// The longest plan file a request may carry, in bytes (a plan is 106, a plan bundle 157). An
/// asker refuses a longer file as a plan this build does not accept, before it is sent.
pub const MAX_PLAN: usize = 1024;
/// The longest link address a host may send.
const MAX_URL: usize = 4096;
/// The most links a host holds at once (`rdx_guest_link::MAX_LINKS`).
pub const MOST_LINKS: u8 = 16;

/// Why a dial did not reach the splice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuestDialFault {
    Address,
    Connect,
    Tls,
    Upgrade,
    Timeout,
}

/// Why a guest's dial was not let in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuestNotAdmitted {
    Unknown,
    Unproven,
    Expired,
    Busy,
    Unavailable,
    Unfinished,
    /// The host was held for one of its owner's own sessions: one being let in, open, or
    /// not yet confirmed let go.
    OwnerSession,
}

/// How an admitted guest's session ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuestSessionEnd {
    GuestLeft,
    Stale,
    LinkOff,
    LinkExpired,
    ScreenFailed,
    Damaged,
    /// The host was taken for one of its owner's own sessions, which comes before a guest.
    OwnerSession,
    /// The host stopped, and every link with it.
    HostStopped,
}

/// Why billing would not register a link, so the host turned it off before it was shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuestBillingRefusal {
    /// Another plan's issue holds the link's id: the link is burned.
    Forbidden,
    /// Billing holds the link with another host name or control.
    Conflict,
    /// The link's end is later than its plan's issue allows.
    BadEnd,
    /// The link or its plan's issue has ended.
    Ended,
    /// Billing knows no issue of this plan's usage key.
    UnknownIssue,
    /// Billing could not be reached, did not answer in time, or answered something else.
    Unavailable,
}

/// Why a link opens nothing more.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuestLinkClose {
    Expired,
    TurnedOff,
    ScreenFailed,
    /// The host stopped, which no owner asked of this link.
    HostStopped,
    /// Its owner revoked it where billing lists it, and the host turned it off.
    Revoked,
    /// Billing would not register it, and the host turned it off before it was shown.
    BillingRefused(GuestBillingRefusal),
}

/// One step a host reports of its link, which the asker words.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case", deny_unknown_fields)]
pub enum GuestReport {
    Dialing,
    Waiting,
    Unreachable {
        cause: GuestDialFault,
        retry_secs: u64,
    },
    SpliceClosed,
    NotAdmitted {
        why: GuestNotAdmitted,
    },
    Admitted {
        input: bool,
        /// What the host gave the guest of this computer's sound.
        sound: GuestSound,
    },
    SessionEnded {
        end: GuestSessionEnd,
    },
    /// Billing registered the link, so it may be shown.
    Registered,
    /// The host could not ask billing whether the link was revoked; it stays on. Said once
    /// until an answer comes.
    BillingUnreachable,
    /// The link's last report.
    Closed {
        close: GuestLinkClose,
    },
}

/// Why a host minted no link for a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuestOpenRefusal {
    /// The host was built without guest links.
    NotServed,
    /// The host is stopping or restarting.
    Stopping,
    /// The host could not take the request now.
    Unavailable,
    /// The program that asked is validly signed, and not as the RDX command-line tool signed
    /// by the host's own team. A Mac's host answers only that tool.
    NotRdxCli,
    /// The host could not check the code of the program that asked (the Security framework
    /// gave an error, or the program's file changed since it started), and answers it no more
    /// than one it found not to be the RDX command-line tool.
    AskerUnchecked,
    /// The host could not read its own Team ID from its signature, so it cannot tell who may
    /// ask (a host signed ad hoc has none).
    NoHostTeam,
    NoPlanKey,
    PlanKeyUnreadable,
    NoPlanChannel,
    PlanRejected,
    PlanEnded,
    Empty,
    PastADay,
    TooLong,
    Full,
    SpliceAddress,
    PageAddress,
    Random,
    HostStartFailed,
    ScreenUnavailable,
    ScreenFailed,
    /// The billing address is not `https://`, or `http://` on a loopback address.
    BillingAddress,
    /// Billing was asked of a bare plan, which has no usage key to sign a ticket with.
    NoUsageKey,
    /// The host was built without billing reports.
    BillingNotServed,
    /// The host could not hand the link to its billing reports.
    BillingUnavailable,
    /// The link would let its guest use the pointer and the keyboard, and a Windows host that runs
    /// elevated (or cannot tell that it does not) opens none such: its input would reach windows of
    /// administrators that Windows keeps every other program of the account out of.
    ElevatedInput,
    /// A guest link asked for microphone forwarding without granting input control: view-only
    /// guest links never accept reverse microphone audio.
    MicRequiresInput,
}

/// What a host gave an admitted guest of this computer's sound.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuestSound {
    /// The link was minted without `--audio`: the guest is offered no sound.
    NotAsked,
    /// The link was minted with `--audio`, and the host offered the guest its desktop's sound.
    Offered,
    /// The link was minted with `--audio`, and the host had no sound to offer: it shares none
    /// with guests.
    NotShared,
}

impl GuestSound {
    /// What a guest got, by whether its link asked for sound and whether the host gave a feed.
    pub fn of(is_asked: bool, is_given: bool) -> Self {
        match (is_asked, is_given) {
            (false, _) => Self::NotAsked,
            (true, true) => Self::Offered,
            (true, false) => Self::NotShared,
        }
    }
}

/// A guest that is in on a host now, and what it may do: use the pointer and the keyboard, and hear
/// this computer's sound (the host offered it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuestPresence {
    pub input: bool,
    pub sound: bool,
}

impl GuestPresence {
    /// The guest as the owner's sentences say it.
    pub fn may(self) -> rdx_words::guest::GuestMay {
        rdx_words::guest::GuestMay {
            input: self.input,
            sound: self.sound,
        }
    }
}

/// What a host that serves guest links says of them in its status: how many links it holds,
/// and whether a guest is in. Only the host's own count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuestLinks {
    pub live: u8,
    pub guest: Option<GuestPresence>,
}

impl GuestLinks {
    pub(crate) fn is_valid(&self) -> bool {
        self.live <= MOST_LINKS && (self.guest.is_none() || self.live > 0)
    }
}

/// The plan's bytes and the link's address travel as text that is wiped when it is dropped.
pub(crate) mod secret {
    use serde::{Deserialize, Deserializer, Serializer};
    use zeroize::Zeroizing;

    pub(crate) fn serialize<S: Serializer>(
        text: &Zeroizing<String>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(text)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Zeroizing<String>, D::Error> {
        String::deserialize(deserializer).map(Zeroizing::new)
    }
}

fn is_hex(text: &str) -> bool {
    text.len().is_multiple_of(2)
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// A link's short id: the four characters its owner reads it by.
fn is_link(text: &str) -> bool {
    text.len() == 4 && text.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

/// Checks a guest-link message's fields before anything reads them.
pub(crate) fn validate(message: &Message) -> io::Result<()> {
    let valid = match message {
        Message::GuestLinkOpen {
            splice,
            page,
            plan,
            billing,
            ..
        } => {
            splice.len() <= MAX_ADDRESS
                && page.len() <= MAX_ADDRESS
                && billing
                    .as_ref()
                    .is_none_or(|billing| billing.len() <= MAX_ADDRESS)
                && plan.len() <= MAX_PLAN * 2
                && is_hex(plan)
        }
        Message::GuestLinkReady { link, url } => is_link(link) && url.len() <= MAX_URL,
        Message::GuestLinkReport { link, .. } => is_link(link),
        _ => true,
    };
    if valid {
        Ok(())
    } else {
        Err(invalid("invalid guest link message"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{read, write};
    use std::io::Cursor;
    use zeroize::Zeroizing;

    /// The fields a host reads are checked first: a plan that is not even lowercase hex or is
    /// too long, an address past its limit and a link id that is not one are refused.
    #[test]
    fn a_guest_link_message_with_a_field_out_of_shape_is_refused() {
        let billed = |splice: &str, plan: &str, billing: Option<String>| Message::GuestLinkOpen {
            splice: splice.into(),
            page: "https://guest.example.test".into(),
            plan: Zeroizing::new(plan.into()),
            seconds: 1,
            input: false,
            audio: false,
            mic: false,
            billing,
        };
        let open = |splice: &str, plan: &str| billed(splice, plan, None);
        let framed = |message| {
            let mut bytes = Vec::new();
            write(&mut bytes, message).unwrap();
            read(&mut Cursor::new(bytes))
        };
        assert!(framed(open("wss://splice.example.test", "00ff")).is_ok());
        for message in [
            open("wss://splice.example.test", "0"),
            open("wss://splice.example.test", "AB"),
            open("wss://splice.example.test", &"00".repeat(MAX_PLAN + 1)),
            open(&format!("wss://{}", "a".repeat(MAX_ADDRESS)), "00"),
            billed(
                "wss://splice.example.test",
                "00",
                Some(format!("https://{}", "a".repeat(MAX_ADDRESS))),
            ),
            Message::GuestLinkReport {
                link: "ABCDE".into(),
                report: GuestReport::Dialing,
            },
            Message::GuestLinkReady {
                link: "AB/D".into(),
                url: Zeroizing::new("https://guest.example.test".into()),
            },
        ] {
            assert!(framed(message).is_err());
        }
    }
}
