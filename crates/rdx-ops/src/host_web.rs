//! "RDX Hosted": whether this computer can be opened from its RDX account's page in a browser
//! (Web Connect, `docs/web-connect.md`). `rdx host web on|off` saves it, and `rdx host web` alone
//! says where it stands, saved and in the running host.
//!
//! On is the default once the computer is signed in to an account (owner decision, 2026-10-29),
//! and off takes the way in away. Neither lets anyone in: the host checks every browser's grant,
//! whatever this says.
//!
//! A host that goes by the setting reads it every few seconds while it runs and says in its
//! report where Web Connect stands. A command that saved the setting waits a few seconds for the
//! word that confirms it: `off` once the host's standby has stopped and any web session on it has
//! ended; for on, any other word. Only a word in a report that names the running host says what
//! it does.
//!
//! macOS and Windows have the setting. Linux has no Web Connect host yet, and every form of the
//! command is turned away there without saving anything.

/// What `rdx host web` answers to any words but the ones it takes.
pub const USAGE: &str =
    "Run rdx host web to see whether this computer can be opened from your RDX account in a browser, rdx host web on or rdx host web off, or rdx host web password to set its connection password.";

/// What `rdx host web on|off` answers in a run that `RDX_STATE_DIR` isolates.
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub const ISOLATED: &str =
    "RDX Hosted is a setting of the installed RDX, so it is not changed while RDX_STATE_DIR is set.";

/// The words after `rdx host web`.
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
pub use running::{change, run, status_lines_with};

#[cfg(any(target_os = "macos", target_os = "windows"))]
mod running {
    use super::{Command, ISOLATED};
    use crate::host_access::rule::{Running, Standing, REPORT_WAIT, UNCHECKED_HOST};
    use crate::host_confirm::{Heard, Wait, POLL};
    use rdx_session::access::web::{self, WebSetting};
    use rdx_session::access::{self, Report, WebState};
    use std::io::Write;
    use std::time::{Duration, Instant};

    /// Said after every saved line.
    pub const SCOPE: &str = "LAN pairings and the Tailscale grant are unchanged: this setting only decides whether your RDX account's page can open this computer.";
    const SAVED_ON: &str = "Saved: RDX Hosted is on. While this computer is signed in to your RDX account, a host that goes by this setting can be opened from the account's page in a browser.";
    const SAVED_OFF: &str = "Saved: RDX Hosted is off. A host that goes by this setting cannot be opened from your RDX account's page.";
    pub const NOT_CONFIRMED: &str =
        "The running host has not confirmed the change. Run rdx host web to check.";
    pub const NOT_FOLLOWED: &str = "The running host does not follow this setting.";
    pub const OLDER_HOST: &str =
        "The host running now is an older RDX and does not follow this setting.";
    const ISOLATED_VIEW: &str =
        "RDX Hosted is a setting of the installed RDX, so it is not read while RDX_STATE_DIR is set.";

    /// What the host on this computer does about the setting.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Answer {
        NoHost,
        /// The host's report names it and says where Web Connect stands in it.
        Follows(WebState),
        /// Its report names it and has no word on Web Connect.
        NotFollowed,
        /// Its report names another host or is missing.
        Older,
        /// Nothing says which of these it is.
        Unknown,
    }

    impl Answer {
        pub fn of(running: &Running, report: &Report) -> Self {
            match (Standing::of(running, report), report) {
                (Standing::NoHost, _) => Self::NoHost,
                (Standing::Older, _) => Self::Older,
                (Standing::Confirmed, Report::Present(saved)) => {
                    saved.web_hosting.map_or(Self::NotFollowed, Self::Follows)
                }
                (Standing::Confirmed | Standing::Unchecked, _) => Self::Unknown,
            }
        }

        fn heard(self, enabled: bool) -> Heard {
            match self {
                Self::NoHost => Heard::NoHost,
                Self::Follows(state) if confirms(state, enabled) => Heard::Confirms,
                Self::Follows(_) => Heard::Another,
                Self::Unknown => Heard::Unknown,
                Self::NotFollowed | Self::Older => Heard::Silent,
            }
        }
    }

    /// Off is confirmed only by `off`; on by any word of a host that went by it.
    fn confirms(state: WebState, enabled: bool) -> bool {
        (state == WebState::Off) != enabled
    }

    /// What the running host's report says of Web Connect in it.
    fn state_sentence(state: WebState) -> &'static str {
        match state {
            WebState::On => "The running host can be opened from your RDX account's page now.",
            WebState::Off => "The running host cannot be opened from the web, and has no web session open.",
            WebState::SignedOut => "The running host follows it, and this computer is not signed in to an RDX account. Sign in with rdx auth login.",
            WebState::Unavailable => "The running host follows it and cannot be opened from the web now: it has not reached the relay yet, this build has no Web Connect key, its Web Connect identity cannot be read, or your account holds as many computers as it may.",
        }
    }

    fn host_line(enabled: bool, answer: Answer) -> Option<&'static str> {
        match answer {
            Answer::NoHost => None,
            Answer::Follows(state) if confirms(state, enabled) => Some(state_sentence(state)),
            Answer::Follows(_) | Answer::Unknown => Some(NOT_CONFIRMED),
            Answer::NotFollowed => Some(NOT_FOLLOWED),
            Answer::Older => Some(OLDER_HOST),
        }
    }

    pub(super) fn settled(running: &Running, report: &Report, waited: Duration) -> Option<Answer> {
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

    fn saved_word(setting: WebSetting) -> &'static str {
        match setting {
            WebSetting::On => "on",
            WebSetting::Off => "off",
            WebSetting::Unreadable => "not readable, which a host takes for off",
        }
    }

    /// Saves the setting and gives the running host's word on it, saying nothing: the
    /// app's switch (`ops::setting`). Err with the save's failure where nothing was saved.
    pub fn change(enabled: bool) -> Result<Heard, String> {
        let has_changed = web::installed().stands_by() != enabled;
        let before = access::report();
        // A save that failed after the new file took its place (its folder's flush) leaves
        // the setting in effect: what is installed now decides, as the CLI's readback does.
        if let Err(error) = web::set_installed(enabled) {
            if web::installed().stands_by() != enabled {
                return Err(error.to_string());
            }
        }
        Ok(found(enabled, has_changed, &before).heard(enabled))
    }

    fn apply(enabled: bool, output: &mut impl Write) -> Result<(), String> {
        let has_changed = web::installed().stands_by() != enabled;
        let before = access::report();
        if let Err(error) = web::set_installed(enabled) {
            let now = web::installed();
            let failed = format!(
                "Could not save RDX Hosted: {error}. Saved now: {}.",
                saved_word(now)
            );
            let in_place = now.stands_by() == enabled;
            let host = in_place
                .then(|| host_line(enabled, found(enabled, has_changed, &before)))
                .flatten();
            let said: Vec<&str> = std::iter::once(failed.as_str()).chain(host).collect();
            return Err(said.join(" "));
        }
        let mut print =
            |line: &str| writeln!(output, "{line}").map_err(|_| crate::OUTPUT_ERROR.to_string());
        let saved = if enabled { SAVED_ON } else { SAVED_OFF };
        print(&format!("{saved} {SCOPE}"))?;
        match host_line(enabled, found(enabled, has_changed, &before)) {
            Some(line) => print(line),
            None => Ok(()),
        }
    }

    /// What `rdx host web` says: the saved setting, then what the running host does about it.
    pub fn shown_line(saved: WebSetting, answer: Answer) -> String {
        let saved = match saved {
            WebSetting::On => "RDX Hosted is saved as on.",
            WebSetting::Off => "RDX Hosted is saved as off.",
            WebSetting::Unreadable => {
                "The saved RDX Hosted setting cannot be read, which a host takes for off."
            }
        };
        let host = match answer {
            Answer::NoHost => None,
            Answer::Follows(state) => Some(state_sentence(state)),
            Answer::NotFollowed => Some(NOT_FOLLOWED),
            Answer::Older => Some(OLDER_HOST),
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

    /// Where RDX Hosted stands from an already-read setting, running host, and report.
    pub fn status_lines_with(saved: WebSetting, running: &Running, report: &Report) -> Vec<String> {
        let answer =
            settled(running, report, Duration::ZERO).unwrap_or_else(|| read_answer(running));
        vec![
            shown_line(saved, answer),
            crate::host_web_password::status_line(),
        ]
    }

    fn show(output: &mut impl Write) -> Result<(), String> {
        let running = crate::host_access::running_host();
        let line = shown_line(web::installed(), read_answer(&running));
        let password = crate::host_web_password::status_line();
        writeln!(output, "{line}\n{password}").map_err(|_| crate::OUTPUT_ERROR.to_string())
    }

    /// `rdx host web` and `rdx host web on|off`. An isolated run saves nothing and reads
    /// neither the installed setting nor the host.
    pub fn run(command: Command, output: &mut impl Write) -> Result<(), String> {
        let is_isolated = crate::discovery::state_dir_override().is_some();
        match (command, is_isolated) {
            (Command::Set { .. }, true) => Err(ISOLATED.into()),
            (Command::Show, true) => {
                writeln!(output, "{ISOLATED_VIEW}").map_err(|_| crate::OUTPUT_ERROR.to_string())
            }
            (Command::Show, false) => show(output),
            (Command::Set { enabled }, false) => apply(enabled, output),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use rdx_session::access::HostReport;

        fn report(seed: char, web_hosting: Option<WebState>) -> Report {
            Report::Present(HostReport {
                instance: seed.to_string().repeat(64).parse().unwrap(),
                lan_hosting: None,
                tailscale_media: None,
                host_audio: None,
                web_hosting,
                guest_direct_p2p: None,
                tailscale_program: None,
                host_mic: None,
            })
        }

        fn host() -> Running {
            Running::Instance("a".repeat(64))
        }

        /// Web Connect is said of a running host only on the word of a report that names it.
        #[test]
        fn only_the_running_host_s_own_report_says_where_web_connect_stands() {
            assert_eq!(
                Answer::of(&host(), &report('a', Some(WebState::On))),
                Answer::Follows(WebState::On)
            );
            assert_eq!(Answer::of(&host(), &report('a', None)), Answer::NotFollowed);
            assert_eq!(
                Answer::of(&host(), &report('b', Some(WebState::On))),
                Answer::Older
            );
            assert_eq!(Answer::of(&Running::No, &report('a', None)), Answer::NoHost);
        }

        /// Off is confirmed only by `off`, and on by any word but `off`.
        #[test]
        fn off_is_confirmed_only_by_off() {
            for state in [WebState::On, WebState::SignedOut, WebState::Unavailable] {
                assert_eq!(Answer::Follows(state).heard(true), Heard::Confirms);
                assert_eq!(Answer::Follows(state).heard(false), Heard::Another);
                assert_eq!(
                    host_line(false, Answer::Follows(state)),
                    Some(NOT_CONFIRMED)
                );
            }
            assert_eq!(Answer::Follows(WebState::Off).heard(false), Heard::Confirms);
            assert_eq!(Answer::Follows(WebState::Off).heard(true), Heard::Another);
            assert_eq!(
                host_line(true, Answer::Follows(WebState::Off)),
                Some(NOT_CONFIRMED)
            );
        }

        #[test]
        fn the_view_names_the_saved_setting_and_the_host_s_word() {
            let line = shown_line(WebSetting::On, Answer::Follows(WebState::SignedOut));
            assert!(line.starts_with("RDX Hosted is saved as on. "), "{line}");
            assert!(line.contains("rdx auth login"), "{line}");
            assert_eq!(
                shown_line(WebSetting::Off, Answer::NoHost),
                "RDX Hosted is saved as off."
            );
            assert!(shown_line(WebSetting::Unreadable, Answer::Unknown).contains("takes for off"));
        }
    }
}

/// Linux has no Web Connect host yet: every form is turned away, and nothing is saved.
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub const NO_SETTING: &str =
    "This computer's RDX cannot be opened from the web yet: Web Connect hosts are macOS and Windows only for now.";

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn run(_command: Command, _output: &mut impl std::io::Write) -> Result<(), String> {
    Err(NO_SETTING.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_takes_on_off_or_nothing() {
        assert_eq!(parse(&[]), Ok(Command::Show));
        assert_eq!(parse(&["on"]), Ok(Command::Set { enabled: true }));
        assert_eq!(parse(&["off"]), Ok(Command::Set { enabled: false }));
        for words in [&["On"][..], &["on", "off"], &["maybe"]] {
            assert_eq!(parse(words), Err(USAGE));
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    #[test]
    fn linux_turns_every_form_away() {
        let mut output = Vec::new();
        for command in [Command::Show, Command::Set { enabled: true }] {
            assert_eq!(run(command, &mut output), Err(NO_SETTING.into()));
        }
        assert!(output.is_empty());
    }
}
