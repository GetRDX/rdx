//! The interface's half of the microphone forwarding setting (`host-mic.json`), what the Host tab
//! says of it (strictly from the running host's own report and read-only driver probe), and the
//! confirmation card shown before turning microphone forwarding off during an active session.

use super::palette::Confirm;
use super::state::State;
use crate::host_access::rule::REPORT_WAIT;
use crate::host_mic::Answer;
use crate::tui::host_status::HostStatus;
use rdx_session::access::mic::MicSetting;
use rdx_session::access::HostMic;
use rdx_words::mic::cli as words;
use rdx_words::mic::doctor::DoctorState;
use std::time::Duration;

/// Whether this platform's host supports viewer microphone forwarding.
pub use crate::host_mic::IS_SUPPORTED;

/// The saved setting, what the running host reported, and the read-only virtual mic driver state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Read {
    pub saved: MicSetting,
    pub running: Answer,
    pub driver: DoctorState,
}

impl Read {
    pub fn off_without_host() -> Self {
        Self {
            saved: MicSetting::On,
            running: Answer::NoHost,
            driver: DoctorState::NotInstalled,
        }
    }
}

/// What the interface knows of microphone forwarding from reads of the host.
#[derive(Debug, Default)]
pub struct Mic {
    /// Saved setting (`host-mic.json`). None until the first read of the host has landed.
    pub saved: Option<MicSetting>,
    /// What the host of the last read does about it by its own report.
    pub running: Option<Answer>,
    /// Read-only virtual mic driver status (`rdx doctor` check).
    pub driver: Option<DoctorState>,
}

impl Mic {
    pub fn landed(&mut self, read: Read, has_answered: bool, seen_for: Duration) {
        self.saved = Some(read.saved);
        self.running = settled(read.running, has_answered, seen_for);
        self.driver = Some(read.driver);
    }

    pub fn saving(&mut self, enabled: bool) {
        self.saved = Some(if enabled {
            MicSetting::On
        } else {
            MicSetting::Off
        });
    }

    pub fn remember_saved(&mut self, label: &str) {
        if let Some(enabled) = switch(label) {
            self.saving(enabled);
        }
    }
}

/// A host that only just answered may still be saving its report: give it `REPORT_WAIT` before
/// calling it `NotFollowed`, `Older`, or `Unknown` (same rule as `host_audio::settled`).
pub fn settled(answer: Answer, has_answered: bool, seen_for: Duration) -> Option<Answer> {
    let is_unproven = !matches!(answer, Answer::NoHost | Answer::Follows(_));
    let may_be_saving = has_answered && is_unproven;
    (!may_be_saving || seen_for >= REPORT_WAIT).then_some(answer)
}

pub fn label(enabled: bool) -> &'static str {
    if enabled {
        "host mic on"
    } else {
        "host mic off"
    }
}

fn switch(label: &str) -> Option<bool> {
    [true, false]
        .into_iter()
        .find(|enabled| self::label(*enabled) == label)
}

fn driver_blocker(driver: Option<DoctorState>) -> Option<&'static str> {
    match driver? {
        DoctorState::NotInstalled => Some(words::TUI_HOST_DRIVER_MISSING),
        DoctorState::RestartRequired => Some("restart needed"),
        DoctorState::Outdated => Some("driver outdated"),
        DoctorState::NotVerified => Some("driver not verified"),
        DoctorState::Unsupported => Some("unsupported"),
        DoctorState::Ready | DoctorState::ThirdPartyAvailable => None,
    }
}

/// Short value for the Host tab's "Microphone" row (<= 40 chars so it fits 60x16).
///
/// Strictly obeys `CLAUDE.md`: reports "allowed" / "off" in effect ONLY when the running host's
/// own report agrees with what is saved; never assumes a running host's state from a saved file.
pub fn words(
    saved: Option<MicSetting>,
    running: Option<Answer>,
    driver: Option<DoctorState>,
) -> &'static str {
    use HostMic::{Off as Denied, On as Allowed};
    use MicSetting::{Off, On, Unreadable};
    let (Some(saved), Some(running)) = (saved, running) else {
        return words::TUI_HOST_CHECKING;
    };
    match (saved, running) {
        (On, Answer::NoHost) => driver_blocker(driver).unwrap_or("allowed at the next start"),
        (Off, Answer::NoHost) => "off at the next start",
        (Unreadable, Answer::NoHost) => "not readable, so off at the next start",
        (On, Answer::Follows(Allowed)) => driver_blocker(driver).unwrap_or(words::TUI_HOST_ON),
        (Off, Answer::Follows(Denied)) => words::TUI_HOST_OFF,
        (Unreadable, Answer::Follows(Denied)) => "not readable, so off",
        (On, Answer::Follows(Denied)) => "saved on, host has not confirmed",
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

/// Notice text for `/host mic` or `/host mic status`.
pub fn shown(
    saved: Option<MicSetting>,
    running: Option<Answer>,
    driver: Option<DoctorState>,
) -> String {
    match (saved, running) {
        (Some(saved), Some(running)) => {
            let line = crate::host_mic::shown_line(saved, running);
            match driver {
                Some(state) => format!("{line} {}", state.summary()),
                None => line,
            }
        }
        _ => format!(
            "{}: {}",
            words::TUI_HOST_ROW_LABEL,
            words::TUI_HOST_CHECKING
        ),
    }
}

/// Confirmation card shown before turning microphone forwarding off while a viewer is connected
/// (or may be connected to an unread/unchecked host).
pub fn confirm_off(state: &State) -> Option<Confirm> {
    const UNCHECKED: &str =
        "A viewer is connected, and the host could not be checked. A connected viewer's microphone may stop immediately.";
    const UNREAD: &str =
        "The host was not read, so a viewer may be connected. A connected viewer's microphone may stop immediately.";
    let body = match &state.host {
        HostStatus::NotHosting => return None,
        HostStatus::Checking | HostStatus::Unreachable(_) => UNREAD,
        HostStatus::Hosting(info) => {
            if !info.has_viewer() {
                return None;
            }
            match state.mic.running {
                Some(Answer::NotFollowed | Answer::Older | Answer::Follows(HostMic::Off)) => {
                    return None;
                }
                Some(Answer::Follows(HostMic::On)) => words::TUI_CONFIRM_OFF_BODY,
                Some(Answer::Unknown | Answer::NoHost) | None => UNCHECKED,
            }
        }
    };
    Some(Confirm {
        title: words::TUI_CONFIRM_OFF_TITLE,
        body,
    })
}

pub fn is_definite(card: &Confirm) -> bool {
    card.body == words::TUI_CONFIRM_OFF_BODY
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANSWERS: [Answer; 6] = [
        Answer::NoHost,
        Answer::Follows(HostMic::On),
        Answer::Follows(HostMic::Off),
        Answer::NotFollowed,
        Answer::Older,
        Answer::Unknown,
    ];

    /// The Host tab row reports "allowed" / "off" in effect only when the running host's own
    /// report agrees with the saved setting, flags a missing driver honestly, and always fits
    /// the narrowest 60x16 value column (40 columns).
    #[test]
    fn words_reflect_live_host_report_and_driver_state_within_narrow_column() {
        const NARROWEST: usize = 40;
        for saved in [MicSetting::On, MicSetting::Off, MicSetting::Unreadable] {
            for running in ANSWERS {
                for driver in DoctorState::ALL.into_iter().map(Some).chain([None]) {
                    let said = words(Some(saved), Some(running), driver);
                    assert!(said.chars().count() <= NARROWEST, "{said}");
                }
            }
        }
        assert_eq!(
            words(
                Some(MicSetting::On),
                Some(Answer::Follows(HostMic::On)),
                Some(DoctorState::Ready)
            ),
            words::TUI_HOST_ON
        );
        assert_eq!(
            words(
                Some(MicSetting::On),
                Some(Answer::Follows(HostMic::On)),
                Some(DoctorState::NotInstalled)
            ),
            words::TUI_HOST_DRIVER_MISSING
        );
        assert_eq!(
            words(
                Some(MicSetting::Off),
                Some(Answer::Follows(HostMic::Off)),
                Some(DoctorState::Ready)
            ),
            words::TUI_HOST_OFF
        );
        assert_eq!(
            words(
                Some(MicSetting::On),
                Some(Answer::NotFollowed),
                Some(DoctorState::Ready)
            ),
            "saved on, host does not follow"
        );
        assert_eq!(
            words(None, Some(Answer::NoHost), None),
            words::TUI_HOST_CHECKING
        );
        assert_eq!(
            words(Some(MicSetting::On), None, None),
            words::TUI_HOST_CHECKING
        );
    }

    #[test]
    fn settled_waits_full_report_wait_for_unproven_running_host() {
        let early = REPORT_WAIT - Duration::from_millis(1);
        for answer in [Answer::NotFollowed, Answer::Older, Answer::Unknown] {
            assert_eq!(settled(answer, true, early), None);
            assert_eq!(settled(answer, true, REPORT_WAIT), Some(answer));
        }
        assert_eq!(
            settled(Answer::Follows(HostMic::On), true, Duration::ZERO),
            Some(Answer::Follows(HostMic::On))
        );
        assert_eq!(
            settled(Answer::NoHost, true, Duration::ZERO),
            Some(Answer::NoHost)
        );
    }

    #[test]
    fn remember_saved_updates_only_on_mic_switch_labels() {
        let mut mic = Mic::default();
        mic.remember_saved("host mic off");
        assert_eq!(mic.saved, Some(MicSetting::Off));
        mic.remember_saved("host mic on");
        assert_eq!(mic.saved, Some(MicSetting::On));
        mic.remember_saved("host audio off");
        assert_eq!(mic.saved, Some(MicSetting::On));
    }
}
