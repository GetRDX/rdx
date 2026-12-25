//! The owner's saved choice to allow direct peer-to-peer upgrades for Web Connect and guest
//! links: `rdx host p2p on|off` saves it, and `rdx host p2p` alone says where it stands,
//! saved and in the running host.
//!
//! Off is the default (fail-closed): a missing or unreadable setting keeps Web Connect and
//! guest links relayed. Turning it on admits nobody — both the host and the viewer must agree
//! before a direct upgrade is attempted, and connecting directly reveals IP addresses between
//! host and viewer.
//!
//! A host that goes by the setting reads it each second while it runs and says in its report
//! what it went by (`guest_direct_p2p`). A command that saved the setting waits a few seconds
//! for the word that confirms it. Only a word in a report that names the running host says
//! what it does.
//!
//! macOS and Windows have the setting. Linux has no host direct peer-to-peer setting yet, and
//! every form of the command is turned away there without saving anything.

use rdx_words::guest::host_p2p as words;

/// What `rdx host p2p` answers to any words but the ones it takes.
pub use rdx_words::guest::host_p2p::USAGE;

/// The words after `rdx host p2p`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// None: where the setting stands. Nothing is saved.
    Show,
    /// `on` or `off`: saves the choice.
    Set { enabled: bool },
}

pub fn parse(words: &[&str]) -> Result<Command, &'static str> {
    match words {
        [] => Ok(Command::Show),
        ["on"] => Ok(Command::Set { enabled: true }),
        ["off"] => Ok(Command::Set { enabled: false }),
        _ => Err(USAGE),
    }
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
pub use running::{change, run, status_line_with};

#[cfg(any(target_os = "macos", target_os = "windows"))]
mod running {
    use super::{words, Command};
    use crate::host_access::rule::{Running, Standing, REPORT_WAIT, UNCHECKED_HOST};
    use crate::host_confirm::{Heard, Wait, POLL};
    use rdx_session::access::guest_p2p::{self, GuestDirectP2pSetting};
    use rdx_session::access::{self, GuestDirectP2pState, Report};
    use std::io::Write;
    use std::time::{Duration, Instant};

    /// What the host on this computer does about the setting.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Answer {
        NoHost,
        /// The host's report names it and says whether direct peer-to-peer is on or off.
        Follows(GuestDirectP2pState),
        /// Its report names it and has no word on direct peer-to-peer.
        NotFollowed,
        /// Its report names another host or is missing.
        Older,
        /// Nothing says which of these it is.
        Unknown,
    }

    impl Answer {
        fn of(running: &Running, report: &Report) -> Self {
            match (Standing::of(running, report), report) {
                (Standing::NoHost, _) => Self::NoHost,
                (Standing::Older, _) => Self::Older,
                (Standing::Confirmed, Report::Present(saved)) => saved
                    .guest_direct_p2p
                    .map_or(Self::NotFollowed, Self::Follows),
                (Standing::Confirmed | Standing::Unchecked, _) => Self::Unknown,
            }
        }

        fn heard(self, enabled: bool) -> Heard {
            match self {
                Self::NoHost => Heard::NoHost,
                Self::Follows(state) if state == confirming(enabled) => Heard::Confirms,
                Self::Follows(_) => Heard::Another,
                Self::Unknown => Heard::Unknown,
                Self::NotFollowed | Self::Older => Heard::Silent,
            }
        }
    }

    /// The word of a host's report that confirms `enabled`.
    fn confirming(enabled: bool) -> GuestDirectP2pState {
        if enabled {
            GuestDirectP2pState::On
        } else {
            GuestDirectP2pState::Off
        }
    }

    fn host_line(enabled: bool, answer: Answer) -> Option<&'static str> {
        match answer {
            Answer::NoHost => None,
            Answer::Follows(state) if state == confirming(enabled) => Some(if enabled {
                words::FOLLOWED_ON
            } else {
                words::FOLLOWED_OFF
            }),
            Answer::Follows(_) | Answer::Unknown => Some(words::NOT_CONFIRMED),
            Answer::NotFollowed => Some(words::NOT_FOLLOWED),
            Answer::Older => Some(words::OLDER_HOST),
        }
    }

    fn settled(running: &Running, report: &Report, waited: Duration) -> Option<Answer> {
        let answer = Answer::of(running, report);
        let may_be_writing =
            matches!(running, Running::Instance(_)) && !matches!(answer, Answer::Follows(_));
        (!may_be_writing || waited >= REPORT_WAIT).then_some(answer)
    }

    fn found(enabled: bool, has_changed: bool, before: &Report) -> Answer {
        let running = crate::host_access::running_host();
        if running == Running::Unreadable {
            return Answer::Unknown;
        }
        let before = Answer::of(&running, before).heard(enabled);
        let mut wait = Wait::new(has_changed, before);
        let began = Instant::now();
        loop {
            let answer = Answer::of(&running, &access::report());
            if wait.is_over(answer.heard(enabled), began.elapsed()) {
                return answer;
            }
            std::thread::sleep(POLL);
        }
    }

    fn saved_word(setting: GuestDirectP2pSetting) -> &'static str {
        match setting {
            GuestDirectP2pSetting::On => words::SAVED_WORD_ON,
            GuestDirectP2pSetting::Off => words::SAVED_WORD_OFF,
            GuestDirectP2pSetting::Unreadable => words::SAVED_WORD_UNREADABLE,
        }
    }

    fn unsaved(
        reason: &str,
        enabled: bool,
        now: GuestDirectP2pSetting,
        host: impl FnOnce() -> Option<&'static str>,
    ) -> String {
        let failed = words::save_failed(reason, saved_word(now));
        match (now.is_allowed() == enabled).then(host).flatten() {
            Some(line) => format!("{failed} {line}"),
            None => failed,
        }
    }

    fn write_line(output: &mut impl Write, line: &str) -> Result<(), String> {
        writeln!(output, "{line}").map_err(|_| crate::OUTPUT_ERROR.to_string())
    }

    /// Saves the setting and gives the running host's word on it, saying nothing: the
    /// app's switch (`ops::setting`). Err with the save's failure where nothing was saved.
    pub fn change(enabled: bool) -> Result<Heard, String> {
        let has_changed = guest_p2p::installed().is_allowed() != enabled;
        let before = access::report();
        // A save that failed after the new file took its place (its folder's flush) leaves
        // the setting in effect: what is installed now decides, as the CLI's readback does.
        if let Err(error) = guest_p2p::set_installed(enabled) {
            if guest_p2p::installed().is_allowed() != enabled {
                return Err(error.to_string());
            }
        }
        Ok(found(enabled, has_changed, &before).heard(enabled))
    }

    fn apply(enabled: bool, output: &mut impl Write) -> Result<(), String> {
        let has_changed = guest_p2p::installed().is_allowed() != enabled;
        let before = access::report();
        if let Err(error) = guest_p2p::set_installed(enabled) {
            let now = guest_p2p::installed();
            return Err(unsaved(&error.to_string(), enabled, now, || {
                host_line(enabled, found(enabled, has_changed, &before))
            }));
        }
        let saved = if enabled {
            words::SAVED_ON
        } else {
            words::SAVED_OFF
        };
        write_line(output, &format!("{saved} {}", words::SCOPE))?;
        match host_line(enabled, found(enabled, has_changed, &before)) {
            Some(line) => write_line(output, line),
            None => Ok(()),
        }
    }

    /// What `rdx host p2p` says: the saved setting, then what the running host does about it.
    fn shown_line(saved: GuestDirectP2pSetting, answer: Answer) -> String {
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

    fn read_answer(running: &Running) -> Answer {
        let began = Instant::now();
        loop {
            if let Some(answer) = settled(running, &access::report(), began.elapsed()) {
                return answer;
            }
            std::thread::sleep(POLL);
        }
    }

    /// Where direct peer-to-peer stands from an already-read setting, running host, and report.
    pub fn status_line_with(
        saved: GuestDirectP2pSetting,
        running: &Running,
        report: &Report,
    ) -> String {
        let answer =
            settled(running, report, Duration::ZERO).unwrap_or_else(|| read_answer(running));
        shown_line(saved, answer)
    }

    fn show(output: &mut impl Write) -> Result<(), String> {
        let running = crate::host_access::running_host();
        write_line(
            output,
            &shown_line(guest_p2p::installed(), read_answer(&running)),
        )
    }

    /// `rdx host p2p` and `rdx host p2p on|off`. An isolated run saves nothing and reads
    /// neither the installed setting nor the host.
    pub fn run(command: Command, output: &mut impl Write) -> Result<(), String> {
        let is_isolated = crate::discovery::state_dir_override().is_some();
        match (command, is_isolated) {
            (Command::Set { .. }, true) => Err(words::ISOLATED.into()),
            (Command::Show, true) => write_line(output, words::ISOLATED_VIEW),
            (Command::Show, false) => show(output),
            (Command::Set { enabled }, false) => apply(enabled, output),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::host_confirm::CONFIRM_WAIT;
        use rdx_session::access::HostReport;
        use GuestDirectP2pState::{Off, On};

        fn report(seed: char, guest_direct_p2p: Option<GuestDirectP2pState>) -> Report {
            Report::Present(HostReport {
                instance: seed.to_string().repeat(64).parse().unwrap(),
                lan_hosting: None,
                tailscale_media: None,
                host_audio: None,
                web_hosting: None,
                guest_direct_p2p,
                tailscale_program: None,
                host_mic: None,
            })
        }

        fn host() -> Running {
            Running::Instance("a".repeat(64))
        }

        /// Direct P2P is said of a running host only on the word of a report that names it; a
        /// running host whose report has no word yet is given the whole of `REPORT_WAIT`, while a
        /// host with a word (or no readable running host) settles immediately.
        #[test]
        fn only_the_running_hosts_own_report_says_where_direct_p2p_stands_and_waits_for_report() {
            let almost = REPORT_WAIT - Duration::from_millis(1);
            for (running, report, is_said_at_once, expected) in [
                (host(), report('a', Some(On)), true, Answer::Follows(On)),
                (host(), report('a', Some(Off)), true, Answer::Follows(Off)),
                (host(), report('a', None), false, Answer::NotFollowed),
                (host(), report('b', Some(On)), false, Answer::Older),
                (host(), Report::Absent, false, Answer::Older),
                (host(), Report::Unreadable, false, Answer::Unknown),
                (
                    Running::Unreadable,
                    report('a', Some(On)),
                    true,
                    Answer::Unknown,
                ),
                (Running::Unreadable, Report::Absent, true, Answer::Unknown),
                (Running::No, report('a', Some(On)), true, Answer::NoHost),
                (Running::No, Report::Absent, true, Answer::NoHost),
            ] {
                assert_eq!(
                    Answer::of(&running, &report),
                    expected,
                    "{running:?} {report:?}"
                );
                let early = is_said_at_once.then_some(expected);
                for waited in [Duration::ZERO, almost] {
                    assert_eq!(settled(&running, &report, waited), early);
                }
                assert_eq!(settled(&running, &report, REPORT_WAIT), Some(expected));
            }
        }

        /// Only the matching report word confirms a save; opposite words and unreadable hosts
        /// are waited out and reported as unconfirmed.
        #[test]
        fn confirmation_requires_the_matching_word_and_wait_bounds() {
            let almost = |limit: Duration| limit - Duration::from_millis(1);
            for (enabled, answer, expected_line, limit) in [
                (
                    true,
                    Answer::Follows(On),
                    Some(words::FOLLOWED_ON),
                    Duration::ZERO,
                ),
                (
                    false,
                    Answer::Follows(Off),
                    Some(words::FOLLOWED_OFF),
                    Duration::ZERO,
                ),
                (
                    true,
                    Answer::Follows(Off),
                    Some(words::NOT_CONFIRMED),
                    CONFIRM_WAIT,
                ),
                (
                    false,
                    Answer::Follows(On),
                    Some(words::NOT_CONFIRMED),
                    CONFIRM_WAIT,
                ),
                (
                    true,
                    Answer::Unknown,
                    Some(words::NOT_CONFIRMED),
                    CONFIRM_WAIT,
                ),
                (
                    false,
                    Answer::Unknown,
                    Some(words::NOT_CONFIRMED),
                    CONFIRM_WAIT,
                ),
                (
                    true,
                    Answer::NotFollowed,
                    Some(words::NOT_FOLLOWED),
                    REPORT_WAIT,
                ),
                (false, Answer::Older, Some(words::OLDER_HOST), REPORT_WAIT),
                (true, Answer::NoHost, None, Duration::ZERO),
            ] {
                assert_eq!(
                    host_line(enabled, answer),
                    expected_line,
                    "{enabled} {answer:?}"
                );
                let mut wait = Wait::new(false, answer.heard(enabled));
                assert!(wait.is_over(answer.heard(enabled), limit), "{answer:?}");
                if limit > Duration::ZERO {
                    assert!(!wait.is_over(answer.heard(enabled), almost(limit)));
                }
            }
        }

        /// A failed save waits for the host only when the requested setting is already in place;
        /// an unreadable setting fails closed as off, so it counts as in place for `off` only.
        #[test]
        fn a_failed_save_waits_for_the_host_only_over_a_setting_that_is_in_place() {
            use GuestDirectP2pSetting::{Off as SavedOff, On as SavedOn, Unreadable};
            for (enabled, now, is_in_place) in [
                (true, SavedOn, true),
                (true, SavedOff, false),
                (true, Unreadable, false),
                (false, SavedOff, true),
                (false, Unreadable, true),
                (false, SavedOn, false),
            ] {
                let mut was_asked = false;
                let said = unsaved("Synthetic reason", enabled, now, || {
                    was_asked = true;
                    Some(words::NOT_CONFIRMED)
                });
                assert_eq!(was_asked, is_in_place, "{enabled} {now:?}");
                assert_eq!(said.ends_with(words::NOT_CONFIRMED), is_in_place, "{said}");
                assert!(said.contains("Synthetic reason"), "{said}");
            }
            let said = unsaved("Synthetic reason", true, Unreadable, || None);
            assert!(said.contains(words::SAVED_WORD_UNREADABLE), "{said}");
        }

        #[test]
        fn the_view_names_the_saved_setting_and_only_a_checked_hosts_word() {
            let on = shown_line(GuestDirectP2pSetting::On, Answer::Follows(On));
            assert!(on.starts_with(words::SAVED_STATUS_ON), "{on}");
            assert!(
                on.contains("also agrees") && on.contains("IP addresses"),
                "{on}"
            );
            assert_eq!(
                shown_line(GuestDirectP2pSetting::Off, Answer::NoHost),
                words::SAVED_STATUS_OFF
            );
            assert_eq!(
                shown_line(GuestDirectP2pSetting::Unreadable, Answer::Unknown),
                format!("{} {UNCHECKED_HOST}", words::SAVED_STATUS_UNREADABLE)
            );
            assert_eq!(
                shown_line(GuestDirectP2pSetting::Off, Answer::NotFollowed),
                format!("{} {}", words::SAVED_STATUS_OFF, words::NOT_FOLLOWED)
            );
            assert_eq!(
                shown_line(GuestDirectP2pSetting::Off, Answer::Older),
                format!("{} {}", words::SAVED_STATUS_OFF, words::OLDER_HOST)
            );
        }
    }
}

/// Linux has no host direct peer-to-peer setting yet: every form is turned away, and nothing
/// is saved.
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn run(_command: Command, _output: &mut impl std::io::Write) -> Result<(), String> {
    Err(words::NO_SETTING.into())
}

#[cfg(all(test, not(any(target_os = "macos", target_os = "windows"))))]
mod tests {
    use super::*;

    #[test]
    fn linux_turns_every_form_away() {
        let mut output = Vec::new();
        for command in [Command::Show, Command::Set { enabled: true }] {
            assert_eq!(run(command, &mut output), Err(words::NO_SETTING.into()));
        }
        assert!(output.is_empty());
    }
}
