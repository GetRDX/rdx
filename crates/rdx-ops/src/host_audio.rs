//! The owner's saved choice to share this computer's sound with the viewers of its host:
//! `rdx host audio on|off`, and `--audio` or `--no-audio` before a host start. The flags
//! themselves are parsed in `host_args`. `rdx host audio` alone shows where the setting
//! stands, saved and in the running host (the Direct audio design, §5.6).
//!
//! The setting can only take sound away. It lets nobody in and turns nobody away.
//!
//! A host that goes by the setting reads it each second while it runs and says in its report
//! what it went by. A command that saved the setting waits a few seconds for the word of that
//! report that confirms the change. Only a word in the report says that a host goes by the
//! setting: a host whose report names it and has no word is given the time a host has to
//! write its first word before it is said not to follow the setting, and a host that could
//! not be read, or whose report cannot, is never said to do either. A setting that cannot be
//! read is off.
//!
//! macOS, Windows and Linux have the setting: a Windows host shares sound with the RDX app over
//! RDX Direct (the Windows Direct host design, §4.10), and so does a Linux host, from its sound
//! server (docs/direct.md §23.10).

/// What `rdx host audio` answers to any words but the ones it takes.
pub const USAGE: &str = "Run rdx host audio to see whether this computer shares its sound, or rdx host audio on or rdx host audio off.";

/// What `rdx host audio on|off` answers in a run that `RDX_STATE_DIR` isolates: the setting
/// is the installed RDX's, and the host that runs there goes by it within about two seconds.
pub const ISOLATED: &str = "Sound sharing is a setting of the installed RDX, so it is not changed while RDX_STATE_DIR is set.";

/// The words after `rdx host audio`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// None: where the setting stands. Nothing is saved.
    Show,
    /// `on` or `off`: saves the choice. A running host that goes by the setting reads it
    /// within a second and follows it within about two seconds.
    Set { enabled: bool },
}

/// What saves the setting. It decides what is said where no host runs yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Occasion {
    /// `rdx host audio on|off`. Nothing follows it.
    Switch,
    /// A flag before a host start. The host that is about to start may not go by the
    /// setting, and the saved line alone would read as if it did.
    Start,
}

/// What the words after `rdx host audio` ask for, or the usage line where they are none of
/// the forms it takes.
pub fn parse(words: &[&str]) -> Result<Command, &'static str> {
    match words {
        [] => Ok(Command::Show),
        ["on"] => Ok(Command::Set { enabled: true }),
        ["off"] => Ok(Command::Set { enabled: false }),
        _ => Err(USAGE),
    }
}

/// What `command` is answered with in a run that `RDX_STATE_DIR` isolates, where it is
/// turned away there: both forms that save. None for the view, which says for itself that it
/// reads nothing there.
fn isolated_refusal(command: Command) -> Option<&'static str> {
    match command {
        Command::Show => None,
        Command::Set { .. } => Some(ISOLATED),
    }
}

/// `rdx host audio`: shows where the setting stands. `rdx host audio on|off`: saves it and
/// says what became of it. An isolated run is turned away first, before anything that reads
/// or saves the setting (`isolated_refusal`).
pub fn run(command: Command, output: &mut impl std::io::Write) -> Result<(), String> {
    let is_isolated = crate::discovery::state_dir_override().is_some();
    if let Some(refusal) = isolated_refusal(command).filter(|_| is_isolated) {
        return Err(refusal.into());
    }
    match command {
        Command::Show => running::show(is_isolated, output),
        Command::Set { enabled } => apply(enabled, Occasion::Switch, output),
    }
}

/// What the host on this computer does about the saved setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// None runs. The next one reads the setting as it starts, if it goes by it.
    NoHost,
    /// The host's report names it and says whether it shares sound: it goes by the
    /// setting while it runs.
    Follows(rdx_session::access::HostAudio),
    /// The host's report names it and has no word on sound: a host of a build that does
    /// not go by the setting, or one that has not written its first word yet.
    NotFollowed,
    /// The host's report names another host or is missing: a host from before hosts
    /// saved a report.
    Older,
    /// Nothing says which of these the host is: it did not say which one it is, or its
    /// report cannot be read.
    Unknown,
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
pub use running::status_line_with;
pub use running::{apply, change, shown_line, NOT_CONFIRMED, NOT_FOLLOWED, OLDER_HOST, SCOPE};

mod running {
    use super::{Answer, Occasion};
    use crate::host_access::rule::{Running, Standing, REPORT_WAIT, UNCHECKED_HOST};
    use crate::host_confirm::{Heard, Wait, POLL};
    use rdx_session::access::audio::{self, AudioSetting};
    use rdx_session::access::{self, HostAudio, Report};
    use std::io::Write;
    use std::time::{Duration, Instant};

    /// Said after every saved line: the setting decides whether sound is shared and nothing
    /// else.
    pub const SCOPE: &str =
        "Who may join is unchanged: this setting only decides whether sound is shared.";
    /// What was saved. Neither line says what a host does: only a host that goes by the
    /// setting shares sound by it, and which host that is, is said of the one that runs.
    const SAVED_ON: &str = "Saved: a host that goes by this setting shares this computer's sound with the viewers that ask for it.";
    const SAVED_OFF: &str = "Saved: a host that goes by this setting shares no sound.";
    /// What is known when the word that confirms the change is in the report: the host reads
    /// the setting once a second, and its report says what was asked for.
    const FOLLOWED_ON: &str = "The running host reads this setting once a second, and its report now says it shares sound. A viewer that joined while sound was off gets none until it joins again.";
    const FOLLOWED_OFF: &str = "The running host reads this setting once a second, and its report now says it shares no sound.";
    /// Said when the wait ends without the word that confirms the change. The host may
    /// still be at it, or nothing could be read of what it does.
    pub const NOT_CONFIRMED: &str =
        "The running host has not confirmed the change. Run rdx host audio to check.";
    /// The host's report names it and says nothing of the setting.
    pub const NOT_FOLLOWED: &str = "The running host does not follow this setting.";
    /// The host saved no report where it would have: one from before hosts saved one.
    pub const OLDER_HOST: &str =
        "The host running now is an older RDX and does not follow this setting.";
    /// Said after the saved line of a start flag where no host runs yet. Whether the host
    /// that starts next goes by the setting is known only once it runs and has saved its
    /// report, which the start does not wait for.
    const AFTER_START: &str = "Whether a host that starts now follows this setting is not known yet: run rdx host audio once one runs.";
    /// What `rdx host audio` answers in a run that `RDX_STATE_DIR` isolates: it would show
    /// the installed RDX's setting and host.
    const ISOLATED_VIEW: &str = "Sound sharing is a setting of the installed RDX, so it is not read while RDX_STATE_DIR is set.";

    impl Answer {
        /// What `report` says of the host that `running` found, by the three cases every
        /// surface tells a running host by (`Standing`). Only a word in a report that names
        /// the host says that it goes by the setting, and sound is never said of a host on
        /// any other ground.
        pub fn of(running: &Running, report: &Report) -> Self {
            match (Standing::of(running, report), report) {
                (Standing::NoHost, _) => Self::NoHost,
                (Standing::Older, _) => Self::Older,
                (Standing::Confirmed, Report::Present(saved)) => {
                    saved.host_audio.map_or(Self::NotFollowed, Self::Follows)
                }
                (Standing::Confirmed | Standing::Unchecked, _) => Self::Unknown,
            }
        }

        /// What this says to a command that saved `enabled` and waits for the host's word
        /// on it (`host_confirm`).
        fn heard(self, enabled: bool) -> Heard {
            match self {
                Self::NoHost => Heard::NoHost,
                Self::Follows(state) if state == confirming(enabled) => Heard::Confirms,
                Self::Follows(_) => Heard::Another,
                Self::Unknown => Heard::Unknown,
                // A host without a word may be about to write its first: `Wait` gives it
                // the whole of `REPORT_WAIT`.
                Self::NotFollowed | Self::Older => Heard::Silent,
            }
        }
    }

    /// The word of a host's report that says `enabled` is what it goes by.
    fn confirming(enabled: bool) -> HostAudio {
        if enabled {
            HostAudio::On
        } else {
            HostAudio::Off
        }
    }

    /// What `report` says of the host `running`, `waited` after the host was first found,
    /// once that is settled. None while a host that answered may still be writing its first
    /// word: it is asked about again. Only a word settles a host at once.
    pub(super) fn settled(running: &Running, report: &Report, waited: Duration) -> Option<Answer> {
        let answer = Answer::of(running, report);
        let may_be_writing =
            matches!(running, Running::Instance(_)) && !matches!(answer, Answer::Follows(_));
        (!may_be_writing || waited >= REPORT_WAIT).then_some(answer)
    }

    /// The one line about the running host once `enabled` is in place, and none with no
    /// host.
    fn host_line(enabled: bool, answer: Answer) -> Option<&'static str> {
        match answer {
            Answer::NoHost => None,
            Answer::Follows(state) if state == confirming(enabled) => {
                Some(if enabled { FOLLOWED_ON } else { FOLLOWED_OFF })
            }
            Answer::Follows(_) | Answer::Unknown => Some(NOT_CONFIRMED),
            Answer::NotFollowed => Some(NOT_FOLLOWED),
            Answer::Older => Some(OLDER_HOST),
        }
    }

    /// What follows the saved line. A running host is said by what `found` reads of it. With
    /// none, a start is told that the host it starts is not yet known to follow the setting,
    /// and the switch says nothing more. In a run that `RDX_STATE_DIR` isolates no host is
    /// asked or said anything of: the host such a run reaches is not the installed one.
    fn said_of_host(
        occasion: Occasion,
        is_isolated: bool,
        enabled: bool,
        found: impl FnOnce() -> Answer,
    ) -> Option<&'static str> {
        if is_isolated {
            return None;
        }
        let after_start = (occasion == Occasion::Start).then_some(AFTER_START);
        host_line(enabled, found()).or(after_start)
    }

    fn saved_line(enabled: bool) -> String {
        let saved = if enabled { SAVED_ON } else { SAVED_OFF };
        format!("{saved} {SCOPE}")
    }

    /// What the command answers when the save failed for `reason`. A save can fail with the
    /// new setting in place, and a running host goes by what is there. `now` is the setting
    /// as it was read after the failure. Where that is what the command was to save, the
    /// running host is waited for and its line (`host`) follows. A setting that cannot be
    /// read is one a host takes for off.
    fn unsaved(
        reason: &str,
        enabled: bool,
        now: AudioSetting,
        host: impl FnOnce() -> Option<&'static str>,
    ) -> String {
        let saved = match now {
            AudioSetting::On => "on",
            AudioSetting::Off => "off",
            AudioSetting::Unreadable => "not readable, which a host takes for off",
        };
        let failed =
            format!("Could not save the sound sharing setting: {reason}. Saved now: {saved}.");
        let is_in_place = now.shares() == enabled;
        let host = is_in_place.then(host).flatten();
        let said: Vec<&str> = std::iter::once(failed.as_str()).chain(host).collect();
        said.join(" ")
    }

    /// Asks the running host which one it is and reads its report until it confirms the
    /// setting that was saved, or the time for that has passed. `has_changed` is whether
    /// the save changed the setting, and `before` is the report as it was read just before
    /// the save, by which the wait tells the host's answer from a word that was there
    /// already.
    fn found(enabled: bool, has_changed: bool, before: &Report) -> Answer {
        let running = crate::host_access::running_host();
        // A host that did not say which one it is has no report to wait for.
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

    /// Saves the setting and gives the running host's word on it, saying nothing: the
    /// app's switch (`ops::setting`). Err with the save's failure where nothing was saved.
    pub fn change(enabled: bool) -> Result<Heard, String> {
        let has_changed = audio::installed().shares() != enabled;
        let before = access::report();
        // A save that failed after the new file took its place (its folder's flush) leaves
        // the setting in effect: what is installed now decides, as the CLI's readback does.
        if let Err(error) = audio::set_installed(enabled) {
            if audio::installed().shares() != enabled {
                return Err(error.to_string());
            }
        }
        Ok(found(enabled, has_changed, &before).heard(enabled))
    }

    /// Saves the setting and says what became of it (`said_of_host`). The saved line is
    /// printed before the wait for the running host, so that a host that takes long does
    /// not hold it back. A save that failed is followed by no start, so it says of a host
    /// only what the switch says.
    pub fn apply(enabled: bool, occasion: Occasion, output: &mut impl Write) -> Result<(), String> {
        let is_isolated = crate::discovery::state_dir_override().is_some();
        let has_changed = audio::installed().shares() != enabled;
        let before = access::report();
        let host = |occasion| {
            let found = || found(enabled, has_changed, &before);
            said_of_host(occasion, is_isolated, enabled, found)
        };
        if let Err(error) = audio::set_installed(enabled) {
            let host = || host(Occasion::Switch);
            let now = audio::installed();
            return Err(unsaved(&error.to_string(), enabled, now, host));
        }
        let mut print =
            |line: &str| writeln!(output, "{line}").map_err(|_| crate::OUTPUT_ERROR.to_string());
        print(&saved_line(enabled))?;
        match host(occasion) {
            Some(line) => print(line),
            None => Ok(()),
        }
    }

    /// What `rdx host audio` says: the saved setting, then what the running host does about
    /// it, and nothing of a host where none runs.
    pub fn shown_line(saved: AudioSetting, answer: Answer) -> String {
        let saved = match saved {
            AudioSetting::On => "Sound sharing is saved as on.",
            AudioSetting::Off => "Sound sharing is saved as off.",
            AudioSetting::Unreadable => {
                "The saved sound sharing setting cannot be read, which a host takes for off."
            }
        };
        match host_sentence(answer) {
            Some(host) => format!("{saved} {host}"),
            None => saved.to_owned(),
        }
    }

    /// What the running host's own report says of the sound it shares, and none where no
    /// host runs.
    pub fn host_sentence(answer: Answer) -> Option<&'static str> {
        Some(match answer {
            Answer::NoHost => return None,
            Answer::Follows(HostAudio::On) => {
                "The running host shares this computer's sound with the viewers that ask for it."
            }
            Answer::Follows(HostAudio::Off) => "The running host shares no sound.",
            Answer::NotFollowed => NOT_FOLLOWED,
            Answer::Older => OLDER_HOST,
            Answer::Unknown => UNCHECKED_HOST,
        })
    }

    /// Asks the running host which one it is and reads its report until the host is
    /// settled (`settled`).
    fn read_answer(running: &Running) -> Answer {
        let began = Instant::now();
        loop {
            if let Some(answer) = settled(running, &access::report(), began.elapsed()) {
                return answer;
            }
            std::thread::sleep(POLL);
        }
    }

    /// Where sound sharing stands from an already-read setting, running host, and report.
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    pub fn status_line_with(saved: AudioSetting, running: &Running, report: &Report) -> String {
        let answer =
            settled(running, report, Duration::ZERO).unwrap_or_else(|| read_answer(running));
        shown_line(saved, answer)
    }

    /// `rdx host audio`: where the setting stands, saved and in the running host, as one
    /// line. It saves nothing, and an isolated run reads neither the installed setting nor
    /// the host.
    pub(super) fn show(is_isolated: bool, output: &mut impl Write) -> Result<(), String> {
        let line = if is_isolated {
            ISOLATED_VIEW.to_owned()
        } else {
            let running = crate::host_access::running_host();
            shown_line(audio::installed(), read_answer(&running))
        };
        writeln!(output, "{line}").map_err(|_| crate::OUTPUT_ERROR.to_string())
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::host_confirm::CONFIRM_WAIT;
        use rdx_session::access::{HostReport, LanState};
        use HostAudio::{Off, On};

        fn report(seed: char, host_audio: Option<HostAudio>) -> Report {
            Report::Present(HostReport {
                instance: seed.to_string().repeat(64).parse().unwrap(),
                lan_hosting: Some(LanState::On),
                tailscale_media: None,
                host_audio,
                web_hosting: None,
                guest_direct_p2p: None,
                tailscale_program: None,
                host_mic: None,
            })
        }

        /// The host that answered as instance `a`.
        fn host() -> Running {
            Running::Instance("a".repeat(64))
        }

        /// Sound is said of a running host only on the word of a report that names it. A
        /// report that names it without the word is a host that does not go by the setting
        /// as far as is known, which LAN hosting being reported there says nothing against.
        #[test]
        fn only_a_word_in_the_running_hosts_own_report_says_whether_it_shares_sound() {
            for (running, report, expected) in [
                (host(), report('a', Some(On)), Answer::Follows(On)),
                (host(), report('a', Some(Off)), Answer::Follows(Off)),
                (host(), report('a', None), Answer::NotFollowed),
                (host(), report('b', Some(On)), Answer::Older),
                (host(), Report::Absent, Answer::Older),
                (host(), Report::Unreadable, Answer::Unknown),
                (Running::Unreadable, report('a', Some(On)), Answer::Unknown),
                (Running::Unreadable, Report::Absent, Answer::Unknown),
                (Running::No, report('a', Some(Off)), Answer::NoHost),
                (Running::No, Report::Unreadable, Answer::NoHost),
            ] {
                let answer = Answer::of(&running, &report);
                assert_eq!(answer, expected, "{running:?} {report:?}");
            }
        }

        /// A host that answered writes its first word just after it starts. A report that
        /// names it and has none is therefore not called a host that does not follow the
        /// setting until the host has had the whole of `REPORT_WAIT`, and what needs no
        /// report is said at once. A word settles the host whenever it is read.
        #[test]
        fn a_host_whose_report_has_no_word_yet_is_given_the_whole_report_wait() {
            let almost = REPORT_WAIT - Duration::from_millis(1);
            for (running, report, is_said_at_once, expected) in [
                (host(), report('a', Some(On)), true, Answer::Follows(On)),
                (host(), report('a', Some(Off)), true, Answer::Follows(Off)),
                (host(), report('a', None), false, Answer::NotFollowed),
                (host(), report('b', Some(On)), false, Answer::Older),
                (host(), Report::Absent, false, Answer::Older),
                (host(), Report::Unreadable, false, Answer::Unknown),
                (Running::Unreadable, Report::Absent, true, Answer::Unknown),
                (Running::No, Report::Absent, true, Answer::NoHost),
            ] {
                let early = is_said_at_once.then_some(expected);
                for waited in [Duration::ZERO, almost] {
                    let settled = settled(&running, &report, waited);
                    assert_eq!(settled, early, "{running:?} {report:?} {waited:?}");
                }
                let settled = settled(&running, &report, REPORT_WAIT);
                assert_eq!(settled, Some(expected), "{running:?} {report:?}");
            }
        }

        /// Only the word that confirms the change is said as followed. A host that says the
        /// other word, or of which nothing is known, has confirmed nothing, and a host that
        /// does not go by the setting is said so after `on` and after `off`.
        #[test]
        fn the_line_about_the_running_host_says_followed_only_for_the_confirming_word() {
            for (enabled, answer, expected) in [
                (true, Answer::Follows(On), Some(FOLLOWED_ON)),
                (false, Answer::Follows(Off), Some(FOLLOWED_OFF)),
                (true, Answer::Follows(Off), Some(NOT_CONFIRMED)),
                (false, Answer::Follows(On), Some(NOT_CONFIRMED)),
                (true, Answer::Unknown, Some(NOT_CONFIRMED)),
                (false, Answer::Unknown, Some(NOT_CONFIRMED)),
                (true, Answer::NotFollowed, Some(NOT_FOLLOWED)),
                (false, Answer::NotFollowed, Some(NOT_FOLLOWED)),
                (true, Answer::Older, Some(OLDER_HOST)),
                (false, Answer::Older, Some(OLDER_HOST)),
                (true, Answer::NoHost, None),
                (false, Answer::NoHost, None),
            ] {
                assert_eq!(host_line(enabled, answer), expected, "{enabled} {answer:?}");
            }
        }

        /// A start flag where no host runs must not leave the saved line standing alone: it
        /// reads as if the host about to start went by the setting, which only that host's
        /// report can say. Beside a running host the line is the fact of that host, for a
        /// start as for the switch. In an isolated run no host is asked and nothing is said
        /// of one, whatever the occasion.
        #[test]
        fn a_start_flag_says_that_the_host_it_starts_is_not_yet_known_to_follow() {
            use Occasion::{Start, Switch};
            let none = || Answer::NoHost;
            assert_eq!(said_of_host(Start, false, true, none), Some(AFTER_START));
            assert_eq!(said_of_host(Start, false, false, none), Some(AFTER_START));
            assert_eq!(said_of_host(Switch, false, true, none), None);
            for occasion in [Start, Switch] {
                let beside = || Answer::NotFollowed;
                let said = said_of_host(occasion, false, true, beside);
                assert_eq!(said, Some(NOT_FOLLOWED), "{occasion:?}");
                let unasked = || -> Answer { panic!("an isolated run asks no host") };
                assert_eq!(said_of_host(occasion, true, true, unasked), None);
            }
        }

        /// The command waits only for what a running host may still say: the confirming
        /// word ends the wait, another word and an unread host are waited out, and a host
        /// without a word, which may be about to write its first, is given the whole of
        /// `REPORT_WAIT` and not a moment less.
        #[test]
        fn the_command_waits_only_for_what_a_running_host_may_still_say() {
            let almost = |limit: Duration| limit - Duration::from_millis(1);
            for (answer, enabled, limit) in [
                (Answer::NoHost, true, Duration::ZERO),
                (Answer::Follows(On), true, Duration::ZERO),
                (Answer::Follows(Off), false, Duration::ZERO),
                (Answer::Follows(Off), true, CONFIRM_WAIT),
                (Answer::Follows(On), false, CONFIRM_WAIT),
                (Answer::Unknown, true, CONFIRM_WAIT),
                (Answer::NotFollowed, true, REPORT_WAIT),
                (Answer::NotFollowed, false, REPORT_WAIT),
                (Answer::Older, false, REPORT_WAIT),
            ] {
                // Saved over the same setting, so no word can be older than the save.
                let mut wait = Wait::new(false, answer.heard(enabled));
                assert!(wait.is_over(answer.heard(enabled), limit), "{answer:?}");
                if limit > Duration::ZERO {
                    let is_early = wait.is_over(answer.heard(enabled), almost(limit));
                    assert!(!is_early, "{answer:?} {enabled}");
                }
            }
        }

        /// A failed save says what is saved now, and what the host did only where the
        /// setting it was to save is in place. A setting that cannot be read is in place for
        /// `off`, which is what a host takes it for, and never for `on`.
        #[test]
        fn a_failed_save_waits_for_the_host_only_over_a_setting_that_is_in_place() {
            use AudioSetting::{Off as SavedOff, On as SavedOn, Unreadable};
            for (enabled, now, is_in_place) in [
                (true, SavedOn, true),
                (true, SavedOff, false),
                (true, Unreadable, false),
                (false, SavedOff, true),
                (false, Unreadable, true),
                (false, SavedOn, false),
            ] {
                let mut was_asked = false;
                let host = || {
                    was_asked = true;
                    Some(NOT_CONFIRMED)
                };
                let said = unsaved("Synthetic reason", enabled, now, host);
                assert_eq!(was_asked, is_in_place, "{enabled} {now:?}");
                assert_eq!(said.ends_with(NOT_CONFIRMED), is_in_place, "{said}");
                assert!(said.contains("Synthetic reason"), "{said}");
            }
            let said = unsaved("Synthetic reason", true, Unreadable, || None);
            assert!(
                said.contains("not readable, which a host takes for off"),
                "{said}"
            );
        }

        /// The view says what is saved, then what the running host does about it. With no
        /// host only the saved setting is said, and of a host that could not be checked or
        /// that does not go by the setting no sound is said.
        #[test]
        fn the_view_says_sound_only_of_a_host_whose_report_says_it() {
            for saved in [
                AudioSetting::On,
                AudioSetting::Off,
                AudioSetting::Unreadable,
            ] {
                let alone = shown_line(saved, Answer::NoHost);
                assert!(!alone.contains("running"), "{alone}");
                for (answer, host) in [
                    (Answer::NotFollowed, NOT_FOLLOWED),
                    (Answer::Older, OLDER_HOST),
                    (Answer::Unknown, UNCHECKED_HOST),
                ] {
                    let said = shown_line(saved, answer);
                    assert_eq!(said, format!("{alone} {host}"), "{saved:?} {answer:?}");
                }
                let shares = shown_line(saved, Answer::Follows(On));
                let silent = shown_line(saved, Answer::Follows(Off));
                assert!(shares.starts_with(&alone) && silent.starts_with(&alone));
                assert_ne!(shares, silent, "{saved:?}");
            }
            // An unreadable setting is said as what a host takes it for, no sound.
            let unread = shown_line(AudioSetting::Unreadable, Answer::NoHost);
            assert!(unread.ends_with("which a host takes for off."), "{unread}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both forms that save are turned away in an isolated run, and the view is not. This
    /// is where `on` is held: run in a process, it would widen what the host on the
    /// computer the tests run on shares were the refusal ever lost. The process test runs
    /// only `off`, the narrower setting.
    #[test]
    fn every_form_that_can_save_is_turned_away_in_an_isolated_run() {
        for (words, is_refused) in [(&[][..], false), (&["on"][..], true), (&["off"][..], true)] {
            let refusal = isolated_refusal(parse(words).unwrap());
            assert_eq!(refusal, is_refused.then_some(ISOLATED), "{words:?}");
        }
    }
}
