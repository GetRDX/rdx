//! The interface's half of the setting that decides whether this computer's host allows direct
//! peer-to-peer upgrades for Web Connect and guest links: what the Host tab and Settings say of it.
//!
//! `P` and `/host p2p on|off` run `rdx host p2p on|off` (`crate::host_p2p`), which saves the
//! setting. A host that goes by the setting says in its report whether direct peer-to-peer is
//! allowed, and the interface reads that word with every read of the host. Only that word says
//! what a running host does: a host whose report has none does not follow the setting, and a host
//! that could not be read is said to be unchecked, never to do either. A missing or unreadable
//! setting fails closed as off (relayed).
//!
//! macOS and Windows have the setting. Linux has no host direct peer-to-peer setting yet.
use crate::host_access::rule::{Running, Standing, REPORT_WAIT, UNCHECKED_HOST};
use rdx_session::access::guest_p2p::GuestDirectP2pSetting;
use rdx_session::access::{GuestDirectP2pState, Report};
use rdx_words::guest::host_p2p as words;
use std::time::Duration;

/// Whether this platform's host has the direct peer-to-peer setting.
pub const IS_SUPPORTED: bool = cfg!(any(target_os = "macos", target_os = "windows"));

/// What the host on this computer does about the saved direct peer-to-peer setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// None runs. The next one reads the setting as it starts, if it goes by it.
    NoHost,
    /// The host's report names it and says whether direct peer-to-peer is allowed.
    Follows(GuestDirectP2pState),
    /// The host's report names it and has no word on direct peer-to-peer.
    NotFollowed,
    /// The host's report names another host or is missing.
    Older,
    /// Nothing says which of these the host is.
    Unknown,
}

impl Answer {
    /// What `report` says of the host that `running` found, by the three cases every surface tells
    /// a running host by (`Standing`). Only a word in a report that names the host says what it
    /// does about direct peer-to-peer.
    pub fn of(running: &Running, report: &Report) -> Self {
        match (Standing::of(running, report), report) {
            (Standing::NoHost, _) => Self::NoHost,
            (Standing::Older, _) => Self::Older,
            (Standing::Confirmed, Report::Present(saved)) => saved
                .guest_direct_p2p
                .map_or(Self::NotFollowed, Self::Follows),
            (Standing::Confirmed | Standing::Unchecked, _) => Self::Unknown,
        }
    }
}

/// The saved setting, and what the host of the same read does about it by its own report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Read {
    pub saved: GuestDirectP2pSetting,
    pub running: Answer,
}

impl Read {
    /// What a read finds on a computer where the setting was never saved (off) and no host runs.
    pub fn off_without_host() -> Self {
        Self {
            saved: GuestDirectP2pSetting::Off,
            running: Answer::NoHost,
        }
    }
}

/// What the interface knows of the setting from the reads of the host.
#[derive(Debug, Default)]
pub struct P2p {
    /// As saved. None until the first read of the host has landed: until then the setting is
    /// neither shown nor changed.
    pub saved: Option<GuestDirectP2pSetting>,
    /// What the host of the last read does about it. None until a read has landed, and while a
    /// host that was only just seen has not yet shown which kind it is.
    pub running: Option<Answer>,
}

impl P2p {
    /// A read of the host landed. `seen_for` is since when that host has answered reads
    /// (`settled`).
    pub fn landed(&mut self, read: Read, has_answered: bool, seen_for: Duration) {
        self.saved = Some(read.saved);
        self.running = settled(read.running, has_answered, seen_for);
    }

    /// The command `label` succeeded. If it saved the setting, what was saved is known now: the
    /// read that follows takes a moment, and `P` pressed before it lands must turn this setting
    /// around, not the one before it.
    pub fn remember_saved(&mut self, label: &str) {
        if let Some(enabled) = switch(label) {
            self.saved = Some(saved_as(enabled));
        }
    }
}

fn saved_as(enabled: bool) -> GuestDirectP2pSetting {
    if enabled {
        GuestDirectP2pSetting::On
    } else {
        GuestDirectP2pSetting::Off
    }
}

/// What a read is taken for, of a host that has answered reads for `seen_for`, or of none that
/// answered. A host answers on its control channel a moment before it has saved its report, so
/// one that answered is taken for a host that does not follow the setting, or for one of which
/// nothing is known, only once it had `REPORT_WAIT` (`host_audio::settled` has the same rule).
pub fn settled(answer: Answer, has_answered: bool, seen_for: Duration) -> Option<Answer> {
    let is_unproven = !matches!(answer, Answer::NoHost | Answer::Follows(_));
    let may_be_saving = has_answered && is_unproven;
    (!may_be_saving || seen_for >= REPORT_WAIT).then_some(answer)
}

/// The label of the command that saves `enabled`, which is also how a finished command is known
/// for the switch.
pub fn label(enabled: bool) -> &'static str {
    if enabled {
        "host p2p on"
    } else {
        "host p2p off"
    }
}

fn switch(label: &str) -> Option<bool> {
    [true, false]
        .into_iter()
        .find(|enabled| self::label(*enabled) == label)
}

/// The Host tab's words for the setting, short enough for its narrowest value column. `saved` is
/// the saved setting, None until it has been read. `running` is what the running host does about
/// it, None while that is not settled.
pub fn words(saved: Option<GuestDirectP2pSetting>, running: Option<Answer>) -> &'static str {
    use GuestDirectP2pSetting::{Off, On, Unreadable};
    use GuestDirectP2pState::{Off as Relayed, On as Allowed};
    let (Some(saved), Some(running)) = (saved, running) else {
        return "checking…";
    };
    match (saved, running) {
        (On, Answer::NoHost) => "allowed at the next start",
        (Off, Answer::NoHost) => "off at the next start",
        (Unreadable, Answer::NoHost) => "not readable, so off at the next start",
        (On, Answer::Follows(Allowed)) => "allowed",
        (Off, Answer::Follows(Relayed)) => "off (relayed)",
        (Unreadable, Answer::Follows(Relayed)) => "not readable, so off (relayed)",
        (On, Answer::Follows(Relayed)) => "saved on, host has not confirmed",
        (Off, Answer::Follows(Allowed)) => "saved off, host has not confirmed",
        (Unreadable, Answer::Follows(Allowed)) => "not readable, host has not confirmed",
        (On, Answer::NotFollowed) => "saved on, host does not follow",
        (Off, Answer::NotFollowed) => "saved off, host does not follow",
        (Unreadable, Answer::NotFollowed) => "not readable, host does not follow",
        (On, Answer::Older) => "saved on, older host does not follow",
        (Off, Answer::Older) => "saved off, older host does not follow",
        (Unreadable, Answer::Older) => "not readable, older host does not follow",
        (On, Answer::Unknown) => "saved on, running host not checked",
        (Off, Answer::Unknown) => "saved off, running host not checked",
        (Unreadable, Answer::Unknown) => "not readable, running host not checked",
    }
}

/// What `rdx host p2p` prints for `saved` and `answer`, from the same two reads.
pub fn shown_line(saved: GuestDirectP2pSetting, answer: Answer) -> String {
    let saved = match saved {
        GuestDirectP2pSetting::On => words::SAVED_STATUS_ON,
        GuestDirectP2pSetting::Off => words::SAVED_STATUS_OFF,
        GuestDirectP2pSetting::Unreadable => words::SAVED_STATUS_UNREADABLE,
    };
    let host = match answer {
        Answer::NoHost => None,
        Answer::Follows(GuestDirectP2pState::On) => Some(words::HOST_STATUS_ON),
        Answer::Follows(GuestDirectP2pState::Off) => Some(words::HOST_STATUS_OFF),
        Answer::NotFollowed => Some(words::NOT_FOLLOWED),
        Answer::Older => Some(words::OLDER_HOST),
        Answer::Unknown => Some(UNCHECKED_HOST),
    };
    match host {
        Some(host) => format!("{saved} {host}"),
        None => saved.to_owned(),
    }
}

/// What `/host p2p` says in the notice, for a window too short to hold the tab's line: what
/// `rdx host p2p` prints, from the same two reads.
pub fn shown(saved: Option<GuestDirectP2pSetting>, running: Option<Answer>) -> String {
    match (saved, running) {
        (Some(saved), Some(running)) => shown_line(saved, running),
        _ => "Direct peer-to-peer: checking…".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANSWERS: [Answer; 6] = [
        Answer::NoHost,
        Answer::Follows(GuestDirectP2pState::On),
        Answer::Follows(GuestDirectP2pState::Off),
        Answer::NotFollowed,
        Answer::Older,
        Answer::Unknown,
    ];

    /// The words name direct P2P as allowed or off in effect only for a host whose report agrees
    /// with what is saved, and every string fits the narrowest value column whole.
    #[test]
    fn the_words_say_direct_p2p_in_effect_only_for_a_host_that_reports_it() {
        const NARROWEST: usize = 40;
        for saved in [
            GuestDirectP2pSetting::On,
            GuestDirectP2pSetting::Off,
            GuestDirectP2pSetting::Unreadable,
        ] {
            let reported = if saved.is_allowed() {
                GuestDirectP2pState::On
            } else {
                GuestDirectP2pState::Off
            };
            for running in ANSWERS {
                let said = words(Some(saved), Some(running));
                assert!(said.chars().count() <= NARROWEST, "{said}");
                let in_effect = !said.contains("next start")
                    && !said.contains("host")
                    && !said.contains("checking");
                let agrees = running == Answer::Follows(reported);
                assert_eq!(in_effect, agrees, "{saved:?} {running:?}: {said}");
                let disagrees = matches!(running, Answer::Follows(_)) && !agrees;
                let is_unconfirmed = said.ends_with("host has not confirmed");
                assert_eq!(is_unconfirmed, disagrees, "{saved:?} {running:?}: {said}");
                let is_next = said.ends_with("at the next start");
                assert_eq!(is_next, running == Answer::NoHost, "{saved:?}: {said}");
            }
        }
        assert_eq!(
            words(Some(GuestDirectP2pSetting::On), Some(Answer::NoHost)),
            "allowed at the next start"
        );
        assert_eq!(
            words(
                Some(GuestDirectP2pSetting::Unreadable),
                Some(Answer::NoHost)
            ),
            "not readable, so off at the next start"
        );
        assert_eq!(words(None, Some(Answer::NoHost)), "checking…");
        assert_eq!(words(Some(GuestDirectP2pSetting::Off), None), "checking…");
    }

    #[test]
    fn a_host_that_only_just_answered_is_not_yet_said_to_ignore_the_setting() {
        let early = REPORT_WAIT - Duration::from_millis(1);
        for answer in [Answer::NotFollowed, Answer::Older, Answer::Unknown] {
            assert_eq!(settled(answer, true, early), None, "{answer:?}");
            assert_eq!(settled(answer, true, REPORT_WAIT), Some(answer));
        }
        for answer in [Answer::NoHost, Answer::Follows(GuestDirectP2pState::Off)] {
            assert_eq!(settled(answer, true, Duration::ZERO), Some(answer));
        }
        assert_eq!(
            settled(Answer::Unknown, false, Duration::ZERO),
            Some(Answer::Unknown)
        );
    }

    #[test]
    fn only_the_switch_that_succeeded_changes_what_is_known_to_be_saved() {
        let mut p2p = P2p::default();
        p2p.remember_saved("host p2p on");
        assert_eq!(p2p.saved, Some(GuestDirectP2pSetting::On));
        p2p.remember_saved("host p2p off");
        assert_eq!(p2p.saved, Some(GuestDirectP2pSetting::Off));
        p2p.remember_saved("host audio on");
        p2p.remember_saved("host lan off");
        assert_eq!(p2p.saved, Some(GuestDirectP2pSetting::Off));
    }
}
