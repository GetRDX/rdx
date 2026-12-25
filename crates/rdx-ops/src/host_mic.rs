//! The owner's saved choice to allow connected viewers to forward microphone audio to this
//! computer's virtual microphone (`host-mic.json`), plus opt-in driver install/uninstall
//! (`rdx host mic [status | on | off | install | uninstall]`) and `--mic` / `--no-mic` start flags.
//!
//! The setting can only take microphone forwarding away. It admits nobody and is never read by
//! any admission decision. A missing setting is on (the default); an unreadable or damaged setting
//! fails closed as off.
//!
//! Only a word in the running host's own report (`host-access-report.json`, field `host_mic`)
//! says what that host does about the setting.

use rdx_words::mic::cli as words;

/// Whether this platform's host supports viewer microphone forwarding.
pub const IS_SUPPORTED: bool = cfg!(any(target_os = "macos", target_os = "linux"));

/// What `rdx host mic` answers to any words other than the supported subcommands.
pub const USAGE: &str = words::USAGE;

/// What `rdx host mic on|off|install|uninstall` answers when `RDX_STATE_DIR` isolates the run.
pub const ISOLATED: &str = words::ISOLATED;

/// The words after `rdx host mic`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// None or `status`: show saved setting, running host report, and driver readiness.
    Show,
    /// `on` or `off`: save `host-mic.json`; a running host follows within ~2 s.
    Set { enabled: bool },
    /// `install`: explicit opt-in install of the channel virtual microphone driver.
    Install,
    /// `uninstall`: explicit removal of the channel virtual microphone driver.
    Uninstall,
}

/// What saves the setting. Decides what is said when no host is running yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code))]
pub enum Occasion {
    /// `rdx host mic on|off`.
    Switch,
    /// `rdx host up --mic | --no-mic` (or `--detach` / `--daemon`).
    Start,
}

/// Parses the words after `rdx host mic`.
pub fn parse(words: &[&str]) -> Result<Command, &'static str> {
    match words {
        [] | ["status"] => Ok(Command::Show),
        ["on"] => Ok(Command::Set { enabled: true }),
        ["off"] => Ok(Command::Set { enabled: false }),
        ["install"] => Ok(Command::Install),
        ["uninstall"] => Ok(Command::Uninstall),
        _ => Err(USAGE),
    }
}

/// Commands that mutate installed host state or OS drivers are refused under `RDX_STATE_DIR`.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn isolated_refusal(command: Command) -> Option<&'static str> {
    match command {
        Command::Show => None,
        Command::Set { .. } | Command::Install | Command::Uninstall => Some(ISOLATED),
    }
}

/// Runs `rdx host mic [status|on|off|install|uninstall]`.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn run(command: Command, output: &mut impl std::io::Write) -> Result<(), String> {
    let is_isolated = crate::discovery::state_dir_override().is_some();
    if let Some(refusal) = isolated_refusal(command).filter(|_| is_isolated) {
        return Err(refusal.into());
    }
    match command {
        Command::Show => running::show(is_isolated, output),
        Command::Set { enabled } => apply(enabled, Occasion::Switch, output),
        Command::Install => driver::install(output),
        Command::Uninstall => driver::uninstall(output),
    }
}

/// Host microphone forwarding is macOS and Linux only for now: every form is turned away
/// without touching `host-mic.json` or OS drivers. Windows virtual-mic driver installation is
/// not implemented; any future implementation must verify Authenticode and catalog signatures in
/// an administrator-owned staging directory before invoking `pnputil`.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn run(_command: Command, _output: &mut impl std::io::Write) -> Result<(), String> {
    Err(words::NO_SETTING.into())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn apply(
    _enabled: bool,
    _occasion: Occasion,
    _output: &mut impl std::io::Write,
) -> Result<(), String> {
    Err(words::NO_SETTING.into())
}

/// What the host on this computer does about the saved microphone setting, strictly by its own
/// report (`host-access-report.json`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// No host is running.
    NoHost,
    /// The host's report names it and reports `host_mic`.
    Follows(rdx_session::access::HostMic),
    /// The host's report names it and has no `host_mic` word.
    NotFollowed,
    /// The host's report names another instance or is missing (an older host).
    Older,
    /// The running host or its report could not be read.
    Unknown,
}

/// Outcome of an opt-in virtual microphone driver install or removal, decoupled from CLI wording
/// so both `rdx host mic install|uninstall` and `rdx app-bridge` share one implementation.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code))]
pub enum DriverOpOutcome {
    /// Driver installed and verified ready (or no driver needed on Linux).
    Ready,
    /// Driver installed (or removed), restart required before the OS audio service picks it up.
    RestartRequired,
    /// Driver removed and verified absent.
    Removed,
    /// No driver was installed (or no driver exists on Linux).
    AlreadyNotInstalled,
    /// Administrator / Touch ID / UAC approval was declined or cancelled.
    Declined,
    /// `RDX_STATE_DIR` isolates this run; installed host drivers were not touched.
    Isolated,
    /// Operation failed with a diagnostic reason (CLI prints it; GUI maps to GUI-safe copy).
    Failed(String),
}

impl Answer {
    /// What `report` says of the host `running`, strictly by `Standing`.
    pub fn of(
        running: &crate::host_access::rule::Running,
        report: &rdx_session::access::Report,
    ) -> Self {
        use crate::host_access::rule::Standing;
        use rdx_session::access::Report;
        match (Standing::of(running, report), report) {
            (Standing::NoHost, _) => Self::NoHost,
            (Standing::Older, _) => Self::Older,
            (Standing::Confirmed, Report::Present(saved)) => {
                saved.host_mic.map_or(Self::NotFollowed, Self::Follows)
            }
            (Standing::Confirmed | Standing::Unchecked, _) => Self::Unknown,
        }
    }
}

/// What `rdx host mic status` says of the saved setting and the running host.
pub fn shown_line(saved: rdx_session::access::mic::MicSetting, answer: Answer) -> String {
    use rdx_session::access::mic::MicSetting;
    let saved = match saved {
        MicSetting::On => words::SAVED_ON,
        MicSetting::Off => words::SAVED_OFF,
        MicSetting::Unreadable => words::SAVED_UNREADABLE,
    };
    match host_sentence(answer) {
        Some(host) => format!("{saved} {host}"),
        None => format!("{saved} {}", words::NO_HOST),
    }
}

/// What the running host's own report says of microphone forwarding, and `None` with no host.
pub fn host_sentence(answer: Answer) -> Option<&'static str> {
    use rdx_session::access::HostMic;
    Some(match answer {
        Answer::NoHost => return None,
        Answer::Follows(HostMic::On) => words::HOST_FOLLOWS_ON,
        Answer::Follows(HostMic::Off) => words::HOST_FOLLOWS_OFF,
        Answer::NotFollowed | Answer::Older => words::HOST_DOES_NOT_FOLLOW,
        Answer::Unknown => words::HOST_UNCHECKED,
    })
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use running::{apply, change};

#[cfg(target_os = "macos")]
pub use driver::installed_driver_exists;

#[cfg(target_os = "macos")]
pub(crate) use driver::{macos_driver_requirement, MacosDriverRequirement};

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn inspect_virtual_mic() -> crate::doctor_components::VirtualMicReport {
    crate::doctor_components::inspect_virtual_mic()
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn doctor_state_to_ipc(
    state: rdx_words::mic::doctor::DoctorState,
) -> rdx_control::app_bridge::VirtualMicDoctorState {
    use rdx_control::app_bridge::VirtualMicDoctorState as Ipc;
    use rdx_words::mic::doctor::DoctorState as Doc;
    match state {
        Doc::Ready => Ipc::Ready,
        Doc::RestartRequired => Ipc::RestartRequired,
        Doc::Outdated => Ipc::Outdated,
        Doc::NotInstalled => Ipc::NotInstalled,
        Doc::NotVerified => Ipc::NotVerified,
        Doc::Unsupported => Ipc::Unsupported,
        Doc::ThirdPartyAvailable => Ipc::ThirdPartyAvailable,
    }
}

/// In-process cache for repeated read-only virtual microphone checks (`Request::WatchStatus`).
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[derive(Default)]
pub struct VirtualMicWatchCache {
    inner: crate::doctor_components::VirtualMicCache,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn probe_virtual_mic_status_with(
    inspect: impl FnOnce() -> (rdx_words::mic::doctor::DoctorState, Option<String>),
) -> rdx_control::app_bridge::VirtualMicStatus {
    let setting_on = match rdx_session::access::mic::installed() {
        rdx_session::access::mic::MicSetting::On => Some(true),
        rdx_session::access::mic::MicSetting::Off => Some(false),
        rdx_session::access::mic::MicSetting::Unreadable => None,
    };
    let (state, driver_version) = inspect();
    rdx_control::app_bridge::VirtualMicStatus {
        state: doctor_state_to_ipc(state),
        driver_version,
        setting_on,
        active_session: false,
    }
}

/// Read-only, non-prompting full snapshot of this computer's virtual microphone readiness and
/// saved host setting for `rdx app-bridge` (`Request::Status`).
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn probe_virtual_mic_status() -> rdx_control::app_bridge::VirtualMicStatus {
    probe_virtual_mic_status_with(|| {
        let report = inspect_virtual_mic();
        (report.doctor_state(), report.driver_version)
    })
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn probe_virtual_mic_status() -> rdx_control::app_bridge::VirtualMicStatus {
    rdx_control::app_bridge::VirtualMicStatus {
        state: rdx_control::app_bridge::VirtualMicDoctorState::Unsupported,
        driver_version: None,
        setting_on: None,
        active_session: false,
    }
}

/// Read-only, non-prompting snapshot for `Request::WatchStatus` / `Request::QuickStatus` that
/// reuses `cache` across ticks when filesystem fingerprints are unchanged.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn probe_virtual_mic_status_cached(
    cache: &mut VirtualMicWatchCache,
) -> rdx_control::app_bridge::VirtualMicStatus {
    probe_virtual_mic_status_with(|| {
        let report = cache.inner.inspect();
        (report.doctor_state(), report.driver_version)
    })
}

/// Opt-in virtual microphone driver install for `rdx app-bridge`, reusing the exact OS install
/// path and non-elevated readback as `rdx host mic install` without writing CLI output.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn install_for_app() -> DriverOpOutcome {
    if crate::discovery::state_dir_override().is_some() {
        return DriverOpOutcome::Isolated;
    }
    driver::install_outcome(None).unwrap_or_else(DriverOpOutcome::Failed)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn install_for_app() -> DriverOpOutcome {
    DriverOpOutcome::Failed(words::NO_SETTING.into())
}

/// Opt-in virtual microphone driver removal for `rdx app-bridge`, reusing the exact OS removal
/// path and non-elevated readback as `rdx host mic uninstall` without writing CLI output.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn uninstall_for_app() -> DriverOpOutcome {
    if crate::discovery::state_dir_override().is_some() {
        return DriverOpOutcome::Isolated;
    }
    driver::uninstall_outcome(None).unwrap_or_else(DriverOpOutcome::Failed)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn uninstall_for_app() -> DriverOpOutcome {
    DriverOpOutcome::Failed(words::NO_SETTING.into())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod running {
    use super::{shown_line, Answer, Occasion};
    use crate::host_access::rule::{Running, REPORT_WAIT};
    use crate::host_confirm::{Heard, Wait, POLL};
    use rdx_session::access::mic::{self, MicSetting};
    use rdx_session::access::{self, HostMic, Report};
    use rdx_words::mic::cli as words;
    use std::io::Write;
    use std::time::{Duration, Instant};

    impl Answer {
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

    fn confirming(enabled: bool) -> HostMic {
        if enabled {
            HostMic::On
        } else {
            HostMic::Off
        }
    }

    /// What `report` says of `running` after `waited` since the host was first seen.
    pub(super) fn settled(running: &Running, report: &Report, waited: Duration) -> Option<Answer> {
        let answer = Answer::of(running, report);
        let may_be_writing =
            matches!(running, Running::Instance(_)) && !matches!(answer, Answer::Follows(_));
        (!may_be_writing || waited >= REPORT_WAIT).then_some(answer)
    }

    fn host_line(enabled: bool, answer: Answer) -> Option<&'static str> {
        match answer {
            Answer::NoHost => None,
            Answer::Follows(state) if state == confirming(enabled) => Some(if enabled {
                words::HOST_FOLLOWS_ON
            } else {
                words::HOST_FOLLOWS_OFF
            }),
            Answer::Follows(_) | Answer::Unknown => Some(words::NOT_CONFIRMED),
            Answer::NotFollowed | Answer::Older => Some(words::HOST_DOES_NOT_FOLLOW),
        }
    }

    fn said_of_host(
        occasion: Occasion,
        is_isolated: bool,
        enabled: bool,
        found: impl FnOnce() -> Answer,
    ) -> Option<&'static str> {
        if is_isolated {
            return None;
        }
        let after_start = (occasion == Occasion::Start).then_some(words::AFTER_START);
        host_line(enabled, found()).or(after_start)
    }

    fn saved_line(enabled: bool) -> &'static str {
        if enabled {
            words::SAVED_ON
        } else {
            words::SAVED_OFF
        }
    }

    fn unsaved(
        reason: &str,
        enabled: bool,
        now: MicSetting,
        host: impl FnOnce() -> Option<&'static str>,
    ) -> String {
        let saved = match now {
            MicSetting::On => "on",
            MicSetting::Off => "off",
            MicSetting::Unreadable => "not readable, which a host takes for off",
        };
        let failed = words::save_failed(reason, saved);
        let is_in_place = now.allows() == enabled;
        let host = is_in_place.then(host).flatten();
        match host {
            Some(line) => format!("{failed} {line}"),
            None => failed,
        }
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

    /// Saves `host-mic.json` and waits for the running host's own report, printing nothing
    /// (used by `ops::setting` for `HostSetting::Mic`).
    pub fn change(enabled: bool) -> Result<Heard, String> {
        let has_changed = mic::installed().allows() != enabled;
        let before = access::report();
        if let Err(error) = mic::set_installed(enabled) {
            if mic::installed().allows() != enabled {
                return Err(error.to_string());
            }
        }
        Ok(found(enabled, has_changed, &before).heard(enabled))
    }

    /// Saves `host-mic.json` and prints the saved line followed by what the running host reported.
    pub fn apply(enabled: bool, occasion: Occasion, output: &mut impl Write) -> Result<(), String> {
        let is_isolated = crate::discovery::state_dir_override().is_some();
        let has_changed = mic::installed().allows() != enabled;
        let before = access::report();
        let host = |occasion| {
            let found = || found(enabled, has_changed, &before);
            said_of_host(occasion, is_isolated, enabled, found)
        };
        if let Err(error) = mic::set_installed(enabled) {
            let host = || host(Occasion::Switch);
            let now = mic::installed();
            return Err(unsaved(&error.to_string(), enabled, now, host));
        }
        let mut print =
            |line: &str| writeln!(output, "{line}").map_err(|_| crate::OUTPUT_ERROR.to_string());
        print(saved_line(enabled))?;
        match host(occasion) {
            Some(line) => print(line),
            None => Ok(()),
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

    pub(super) fn show(is_isolated: bool, output: &mut impl Write) -> Result<(), String> {
        if is_isolated {
            return writeln!(output, "{}", words::ISOLATED)
                .map_err(|_| crate::OUTPUT_ERROR.to_string());
        }
        let running = crate::host_access::running_host();
        let policy = shown_line(mic::installed(), read_answer(&running));
        writeln!(output, "{policy}").map_err(|_| crate::OUTPUT_ERROR.to_string())?;
        let driver_line = super::inspect_virtual_mic().describe();
        writeln!(output, "{driver_line}").map_err(|_| crate::OUTPUT_ERROR.to_string())
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::host_confirm::CONFIRM_WAIT;
        use rdx_session::access::{HostReport, LanState};
        use HostMic::{Off, On};

        fn report(seed: char, host_mic: Option<HostMic>) -> Report {
            Report::Present(HostReport {
                instance: seed.to_string().repeat(64).parse().unwrap(),
                lan_hosting: Some(LanState::On),
                tailscale_media: None,
                host_audio: None,
                web_hosting: None,
                guest_direct_p2p: None,
                tailscale_program: None,
                host_mic,
            })
        }

        fn host() -> Running {
            Running::Instance("a".repeat(64))
        }

        /// Microphone forwarding is stated of a running host strictly from a report naming that
        /// instance.
        #[test]
        fn only_a_word_in_the_running_hosts_own_report_says_whether_it_allows_mic() {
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
                assert_eq!(Answer::of(&running, &report), expected, "{running:?}");
            }
        }

        /// A host without a `host_mic` word yet gets the full `REPORT_WAIT` before being called
        /// `NotFollowed`, and confirmation waits match `host_confirm::Wait`.
        #[test]
        fn report_wait_and_confirmation_rules_hold() {
            let almost = REPORT_WAIT - Duration::from_millis(1);
            assert_eq!(
                settled(&host(), &report('a', Some(On)), Duration::ZERO),
                Some(Answer::Follows(On))
            );
            assert_eq!(settled(&host(), &report('a', None), almost), None);
            assert_eq!(
                settled(&host(), &report('a', None), REPORT_WAIT),
                Some(Answer::NotFollowed)
            );

            let mut wait = Wait::new(false, Answer::Follows(Off).heard(true));
            assert!(!wait.is_over(
                Answer::Follows(Off).heard(true),
                CONFIRM_WAIT - Duration::from_millis(1)
            ));
            assert!(wait.is_over(Answer::Follows(Off).heard(true), CONFIRM_WAIT));
        }

        /// Start flags with no running host append `AFTER_START`, isolated runs ask no host, and
        /// failed saves check the running host only when the target setting is already in place.
        #[test]
        fn start_flag_isolated_and_failed_save_rules_hold() {
            assert_eq!(
                said_of_host(Occasion::Start, false, true, || Answer::NoHost),
                Some(words::AFTER_START)
            );
            assert_eq!(
                said_of_host(Occasion::Switch, false, true, || Answer::NoHost),
                None
            );
            assert_eq!(
                said_of_host(Occasion::Start, true, true, || panic!(
                    "isolated asks no host"
                )),
                None
            );

            for (enabled, now, expected_asked) in [
                (true, MicSetting::On, true),
                (true, MicSetting::Off, false),
                (true, MicSetting::Unreadable, false),
                (false, MicSetting::Off, true),
                (false, MicSetting::Unreadable, true),
                (false, MicSetting::On, false),
            ] {
                let mut asked = false;
                let said = unsaved("Synthetic reason", enabled, now, || {
                    asked = true;
                    Some(words::NOT_CONFIRMED)
                });
                assert_eq!(asked, expected_asked, "{enabled} {now:?}");
                assert!(said.contains("Synthetic reason"), "{said}");
            }
        }

        #[test]
        fn shown_line_combines_saved_policy_and_host_report() {
            assert_eq!(
                shown_line(MicSetting::On, Answer::NoHost),
                format!("{} {}", words::SAVED_ON, words::NO_HOST)
            );
            assert_eq!(
                shown_line(MicSetting::Off, Answer::Follows(Off)),
                format!("{} {}", words::SAVED_OFF, words::HOST_FOLLOWS_OFF)
            );
            assert_eq!(
                shown_line(MicSetting::Unreadable, Answer::Unknown),
                format!("{} {}", words::SAVED_UNREADABLE, words::HOST_UNCHECKED)
            );
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod driver {
    use super::DriverOpOutcome;
    use rdx_words::mic::cli as words;
    use rdx_words::mic::doctor::DoctorState;
    use std::io::Write;

    /// Classifies independent non-elevated driver readback after an install step completes.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    fn classify_install_readback(state: DoctorState) -> DriverOpOutcome {
        match state {
            DoctorState::Ready => DriverOpOutcome::Ready,
            DoctorState::RestartRequired => DriverOpOutcome::RestartRequired,
            DoctorState::NotVerified => DriverOpOutcome::Failed(
                "the installed driver did not pass signature verification".into(),
            ),
            DoctorState::Outdated => DriverOpOutcome::Failed(
                "the installed driver version does not match this host build".into(),
            ),
            DoctorState::Unsupported => DriverOpOutcome::Failed(
                "microphone forwarding is not supported on this build".into(),
            ),
            DoctorState::NotInstalled | DoctorState::ThirdPartyAvailable => {
                DriverOpOutcome::Failed("the driver was not present after installation".into())
            }
        }
    }

    /// Classifies independent non-elevated driver readback after an uninstall step completes.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    fn classify_uninstall_readback(state: DoctorState) -> DriverOpOutcome {
        match state {
            DoctorState::NotInstalled | DoctorState::ThirdPartyAvailable => {
                DriverOpOutcome::Removed
            }
            DoctorState::RestartRequired => DriverOpOutcome::RestartRequired,
            _ => DriverOpOutcome::Failed("the driver is still present after removal".into()),
        }
    }

    /// Formats a `DriverOpOutcome` into the stdout line or CLI error for `rdx host mic install`.
    fn format_install_outcome(outcome: DriverOpOutcome) -> Result<&'static str, String> {
        match outcome {
            DriverOpOutcome::Ready => Ok(if cfg!(target_os = "linux") {
                words::INSTALL_LINUX_NO_DRIVER
            } else {
                words::INSTALL_DONE
            }),
            DriverOpOutcome::RestartRequired => Ok(words::INSTALL_RESTART_REQUIRED),
            DriverOpOutcome::Declined => Err(words::INSTALL_DECLINED.to_owned()),
            DriverOpOutcome::Isolated => Err(super::ISOLATED.to_owned()),
            DriverOpOutcome::Failed(reason) => Err(words::install_failed(&reason)),
            DriverOpOutcome::Removed | DriverOpOutcome::AlreadyNotInstalled => Err(
                words::install_failed("the driver was not present after installation"),
            ),
        }
    }

    /// Formats a `DriverOpOutcome` into the stdout line or CLI error for `rdx host mic uninstall`.
    fn format_uninstall_outcome(outcome: DriverOpOutcome) -> Result<&'static str, String> {
        match outcome {
            DriverOpOutcome::Removed | DriverOpOutcome::RestartRequired => {
                Ok(words::UNINSTALL_DONE)
            }
            DriverOpOutcome::AlreadyNotInstalled => Ok(words::UNINSTALL_NOT_INSTALLED),
            DriverOpOutcome::Declined => Err(words::UNINSTALL_DECLINED.to_owned()),
            DriverOpOutcome::Isolated => Err(super::ISOLATED.to_owned()),
            DriverOpOutcome::Failed(reason) => Err(words::uninstall_failed(&reason)),
            DriverOpOutcome::Ready => Err(words::uninstall_failed(
                "the driver is still present after removal",
            )),
        }
    }

    pub fn install(output: &mut impl Write) -> Result<(), String> {
        let line = format_install_outcome(install_outcome(Some(output))?)?;
        writeln!(output, "{line}").map_err(|_| crate::OUTPUT_ERROR.to_string())
    }

    pub fn uninstall(output: &mut impl Write) -> Result<(), String> {
        let line = format_uninstall_outcome(uninstall_outcome(Some(output))?)?;
        writeln!(output, "{line}").map_err(|_| crate::OUTPUT_ERROR.to_string())
    }

    /// Quotes `text` as a POSIX single-quoted literal, refusing control characters and newlines.
    #[cfg(any(test, target_os = "macos"))]
    pub(super) fn sh_single_quote(text: &str) -> Result<String, &'static str> {
        if text.is_empty() || text.chars().any(|ch| ch.is_control()) {
            return Err("invalid path for elevated command");
        }
        let mut quoted = String::with_capacity(text.len() + 2);
        quoted.push('\'');
        for ch in text.chars() {
            if ch == '\'' {
                quoted.push_str("'\\''");
            } else {
                quoted.push(ch);
            }
        }
        quoted.push('\'');
        Ok(quoted)
    }

    /// Quotes `text` as an AppleScript double-quoted string literal, escaping `\` and `"`.
    #[cfg(any(test, target_os = "macos"))]
    pub(super) fn applescript_literal(text: &str) -> Result<String, &'static str> {
        if text
            .chars()
            .any(|ch| ch == '\0' || ch == '\r' || ch == '\n')
        {
            return Err("invalid elevated command");
        }
        let mut out = String::with_capacity(text.len() + 2);
        out.push('"');
        for ch in text.chars() {
            match ch {
                '\\' => out.push_str("\\\\"),
                '"' => out.push_str("\\\""),
                other => out.push(other),
            }
        }
        out.push('"');
        Ok(out)
    }

    /// Builds the exact-PID reload shell snippet for `/usr/sbin/coreaudiod`.
    /// Never kills by process name (`killall`/`pkill` are strictly forbidden).
    #[cfg(any(test, target_os = "macos"))]
    pub(super) fn exact_pid_coreaudiod_reload_snippet(pids: &[i32]) -> String {
        let mut parts = Vec::new();
        for &pid in pids {
            if pid <= 1 {
                continue;
            }
            // Re-verify the exact PID's executable path immediately before sending SIGTERM.
            parts.push(format!(
                "if [ \"$(/bin/ps -p {pid} -o comm= 2>/dev/null)\" = '/usr/sbin/coreaudiod' ]; then /bin/kill -TERM {pid}; fi"
            ));
        }
        parts.join("; ")
    }

    #[cfg(any(test, target_os = "macos"))]
    mod requirement {
        const DEVELOPER_ID_CA_OID: &str = "1.2.840.113635.100.6.2.6";
        const DEVELOPER_ID_APPLICATION_OID: &str = "1.2.840.113635.100.6.1.13";

        /// A validated macOS `codesign -R` designated requirement for elevated virtual-mic
        /// installation. Constructed exclusively by [`macos_driver_requirement`], making it
        /// impossible to pass a weakened, unpinned, or injected requirement to
        /// [`super::macos_install_script`].
        #[derive(Debug, Clone, PartialEq, Eq)]
        pub(crate) struct MacosDriverRequirement(String);

        impl MacosDriverRequirement {
            pub(crate) fn as_str(&self) -> &str {
                &self.0
            }
        }

        fn is_valid_team_id(value: &str) -> bool {
            value.len() == 10
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
        }

        fn is_valid_bundle_id(value: &str) -> bool {
            let bytes = value.as_bytes();
            !bytes.is_empty()
                && !matches!(bytes.first(), Some(b'.' | b'-'))
                && !matches!(bytes.last(), Some(b'.' | b'-'))
                && !value.contains("..")
                && bytes.iter().any(u8::is_ascii_alphanumeric)
                && bytes
                    .iter()
                    .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'.' || *byte == b'-')
        }

        /// Builds the macOS `codesign -R` designated requirement enforced as `root` on the
        /// staged root-owned `.driver` bundle before swapping it into `/Library/Audio/Plug-Ins/HAL`.
        ///
        /// Never weakens designated requirements to identifier-only matching:
        /// - `release`: pins `bundle_id`, `anchor apple generic`, Developer ID CA + leaf OIDs,
        ///   and the compiled-in `release_team` (ignoring `verified_team`). Fails closed if absent.
        /// - `development`: pins `bundle_id`, `anchor apple generic`, and the preflight-verified
        ///   source bundle's `subject.OU` (`verified_team`). Fails closed if absent or invalid.
        /// - `adhoc` / other: fails closed.
        pub(crate) fn macos_driver_requirement(
            channel: &str,
            bundle_id: &str,
            release_team: Option<&str>,
            verified_team: Option<&str>,
        ) -> Result<MacosDriverRequirement, &'static str> {
            if !is_valid_bundle_id(bundle_id) {
                return Err("invalid microphone driver bundle identifier");
            }
            match channel {
                "release" => {
                    let team = release_team
                        .filter(|team| is_valid_team_id(team))
                        .ok_or("this RDX build has no release publisher to verify against")?;
                    Ok(MacosDriverRequirement(format!(
                        "=identifier \"{bundle_id}\" and anchor apple generic and certificate 1[field.{DEVELOPER_ID_CA_OID}] and certificate leaf[field.{DEVELOPER_ID_APPLICATION_OID}] and certificate leaf[subject.OU] = \"{team}\""
                    )))
                }
                "development" => {
                    let team = verified_team
                        .filter(|team| is_valid_team_id(team))
                        .ok_or("microphone driver signature has no valid Apple Team ID")?;
                    Ok(MacosDriverRequirement(format!(
                        "=identifier \"{bundle_id}\" and anchor apple generic and certificate leaf[subject.OU] = \"{team}\""
                    )))
                }
                _ => Err("unsupported microphone driver channel"),
            }
        }
    }

    #[cfg(any(test, target_os = "macos"))]
    pub(crate) use requirement::{macos_driver_requirement, MacosDriverRequirement};

    #[cfg(any(test, target_os = "macos"))]
    fn is_clean_absolute_posix_path(path: &str) -> bool {
        use std::path::{Component, Path};

        if !path.starts_with('/') || path.ends_with('/') || path.contains("//") {
            return false;
        }
        if path
            .split('/')
            .skip(1)
            .any(|segment| segment.is_empty() || segment == "." || segment == "..")
        {
            return false;
        }
        let mut saw_normal = false;
        for component in Path::new(path).components() {
            match component {
                Component::RootDir => {}
                Component::Normal(_) => saw_normal = true,
                Component::CurDir | Component::ParentDir | Component::Prefix(_) => return false,
            }
        }
        saw_normal
    }

    /// Builds the root POSIX shell command that copies the bundled `.driver` into a private
    /// staged path inside `hal_dir` without dereferencing symlinks, locks ownership/permissions
    /// to `root:wheel` (`go-w`), re-verifies `codesign --verify --deep --strict -R` on the
    /// root-owned staged bundle (closing the local TOCTOU window during the admin prompt), and
    /// only then swaps it into `dest` and optionally signals `coreaudiod`.
    #[cfg(any(test, target_os = "macos"))]
    pub(super) fn macos_install_script(
        hal_dir: &str,
        source: &str,
        staged: &str,
        dest: &str,
        requirement: &MacosDriverRequirement,
        reload: &str,
    ) -> Result<String, &'static str> {
        use std::path::Path;

        for path in [hal_dir, source, staged, dest] {
            if !is_clean_absolute_posix_path(path) {
                return Err("invalid path for elevated command");
            }
        }
        let hal_path = Path::new(hal_dir);
        let source_path = Path::new(source);
        let staged_path = Path::new(staged);
        let dest_path = Path::new(dest);
        if staged_path.parent() != Some(hal_path)
            || dest_path.parent() != Some(hal_path)
            || staged_path == dest_path
        {
            return Err("invalid path for elevated command");
        }
        for other in [hal_path, staged_path, dest_path] {
            if source_path.starts_with(other) || other.starts_with(source_path) {
                return Err("invalid path for elevated command");
            }
        }
        let hal_q = sh_single_quote(hal_dir)?;
        let src_q = sh_single_quote(source)?;
        let staged_q = sh_single_quote(staged)?;
        let dest_q = sh_single_quote(dest)?;
        let req_q = sh_single_quote(requirement.as_str())?;
        let mut script = format!(
            "{{ umask 022 && /bin/mkdir -p -- {hal_q} && [ ! -L {hal_q} ] && [ -d {hal_q} ] && /bin/rm -rf -- {staged_q} && /bin/cp -RP -- {src_q} {staged_q} && [ ! -L {staged_q} ] && [ -d {staged_q} ] && /usr/sbin/chown -RP -- root:wheel {staged_q} && /bin/chmod -RP -- a+rX,go-w {staged_q} && /bin/chmod -- 0755 {staged_q} && /usr/bin/codesign --verify --deep --strict -R {req_q} -- {staged_q} && /bin/rm -rf -- {dest_q} && /bin/mv -- {staged_q} {dest_q}; }} || {{ rc=$?; [ ! -L {hal_q} ] && [ -d {hal_q} ] && /bin/rm -rf -- {staged_q}; exit $rc; }}"
        );
        if !reload.is_empty() {
            script.push_str(" && { ");
            script.push_str(reload);
            script.push_str("; }");
        }
        Ok(script)
    }

    #[cfg(target_os = "macos")]
    pub(super) fn macos_uninstall_script(dest: &str, reload: &str) -> Result<String, &'static str> {
        let dest_q = sh_single_quote(dest)?;
        let mut script = format!("/bin/rm -rf -- {dest_q}");
        if !reload.is_empty() {
            script.push_str(" && { ");
            script.push_str(reload);
            script.push_str("; }");
        }
        Ok(script)
    }

    #[cfg(target_os = "macos")]
    pub fn installed_driver_exists() -> bool {
        use crate::doctor_components::{macos_virtmic_channel, macos_virtual_mic};
        let Some(channel) = macos_virtmic_channel(rdx_control::CHANNEL) else {
            return false;
        };
        let path = macos_virtual_mic::installed_driver_path(channel);
        std::fs::symlink_metadata(path).is_ok()
    }

    #[cfg(target_os = "macos")]
    fn find_coreaudiod_pids() -> std::io::Result<Vec<i32>> {
        use std::os::unix::ffi::OsStrExt;
        use std::path::Path;

        // `proc_listallpids` returns the number of PIDs written (NOT a byte count).
        let mut pids = vec![0i32; 1024];
        let count = loop {
            let pid_count = unsafe {
                libc::proc_listallpids(
                    pids.as_mut_ptr().cast(),
                    (pids.len() * std::mem::size_of::<libc::pid_t>()) as i32,
                )
            };
            if pid_count <= 0 {
                return Err(std::io::Error::last_os_error());
            }
            let count = pid_count as usize;
            if count < pids.len() {
                break count;
            }
            let Some(next_len) = pids.len().checked_mul(2).filter(|&n| n <= (1 << 20)) else {
                return Err(std::io::Error::other("process list exceeded limit"));
            };
            pids.resize(next_len, 0);
        };
        let mut matched = Vec::new();
        let mut path_buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        for &pid in &pids[..count] {
            if pid <= 1 {
                continue;
            }
            let len = unsafe {
                libc::proc_pidpath(pid, path_buf.as_mut_ptr().cast(), path_buf.len() as u32)
            };
            if len <= 0 {
                continue;
            }
            let exe = Path::new(std::ffi::OsStr::from_bytes(&path_buf[..len as usize]));
            if exe == Path::new("/usr/sbin/coreaudiod") {
                matched.push(pid);
            }
        }
        Ok(matched)
    }

    #[cfg(target_os = "macos")]
    enum AdminOutcome {
        Ok,
        Declined,
        Failed(String),
    }

    #[cfg(target_os = "macos")]
    fn run_macos_admin_shell(shell_command: &str) -> AdminOutcome {
        use std::process::{Command, Stdio};

        if unsafe { libc::geteuid() } == 0 {
            match Command::new("/bin/sh")
                .args(["-c", shell_command])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .output()
            {
                Ok(out) if out.status.success() => return AdminOutcome::Ok,
                Ok(out) => {
                    let msg = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                    return AdminOutcome::Failed(if msg.is_empty() {
                        format!("exited with status {}", out.status)
                    } else {
                        msg
                    });
                }
                Err(error) => return AdminOutcome::Failed(error.to_string()),
            }
        }
        let Ok(quoted) = applescript_literal(shell_command) else {
            return AdminOutcome::Failed("invalid command".into());
        };
        let script = format!("do shell script {quoted} with administrator privileges");
        match Command::new("/usr/bin/osascript")
            .args(["-e", &script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
        {
            Ok(out) if out.status.success() => AdminOutcome::Ok,
            Ok(out) => {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                if err.contains("User canceled") || err.contains("(-128)") {
                    AdminOutcome::Declined
                } else if err.is_empty() {
                    AdminOutcome::Failed(format!("osascript exited with status {}", out.status))
                } else {
                    AdminOutcome::Failed(err)
                }
            }
            Err(error) => AdminOutcome::Failed(error.to_string()),
        }
    }

    #[cfg(target_os = "macos")]
    fn prompt_admin_if_needed(output: Option<&mut dyn Write>, line: &str) -> Result<(), String> {
        if let Some(output) = output {
            if unsafe { libc::geteuid() } != 0 {
                writeln!(output, "{line}")
                    .and_then(|()| output.flush())
                    .map_err(|_| crate::OUTPUT_ERROR.to_string())?;
            }
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    pub(super) fn install_outcome(
        output: Option<&mut dyn Write>,
    ) -> Result<DriverOpOutcome, String> {
        use crate::doctor_components::{
            macos_virtmic_channel, macos_virtual_mic, MACOS_HAL_PLUGINS_DIR,
        };
        use std::path::Path;
        use std::time::{Duration, Instant};

        let Some(channel) = macos_virtmic_channel(rdx_control::CHANNEL) else {
            return Ok(DriverOpOutcome::Failed("unsupported channel".into()));
        };
        // Ensure `RDX Host*.app` is unpacked and verified on explicit user-triggered Install so a
        // fresh self-contained `RDX.app` can install the microphone driver during Welcome before
        // Start Hosting has ever run. (Never called inside read-only `inspect()`.)
        let host_bundle =
            match crate::component::ensure(crate::component::Component::Host, &mut || Ok(false)) {
                Ok(installed) => installed.path().to_owned(),
                Err(error) => {
                    return Ok(DriverOpOutcome::Failed(format!(
                        "installed RDX Host bundle not found ({error})"
                    )));
                }
            };
        let source = macos_virtual_mic::driver_path_in_host_bundle(&host_bundle, channel);
        let requirement =
            match crate::installed::verify_driver_for_install(&source, channel.bundle_id) {
                Ok(requirement) => requirement,
                Err(error) => {
                    return Ok(DriverOpOutcome::Failed(format!(
                        "bundled microphone driver failed signature verification ({error})"
                    )));
                }
            };
        let hal_dir = Path::new(MACOS_HAL_PLUGINS_DIR);
        if let Ok(meta) = std::fs::symlink_metadata(hal_dir) {
            if !meta.file_type().is_dir() {
                return Ok(DriverOpOutcome::Failed(
                    "/Library/Audio/Plug-Ins/HAL is not a directory".into(),
                ));
            }
        }
        let dest = macos_virtual_mic::installed_driver_path(channel);
        let nonce = match rdx_control::nonce() {
            Ok(nonce) => nonce,
            Err(error) => return Ok(DriverOpOutcome::Failed(error.to_string())),
        };
        let staged = hal_dir.join(format!(".rdx-mic-{}.driver", &nonce[..16]));
        let Some(src) = source.to_str() else {
            return Ok(DriverOpOutcome::Failed("source path is not UTF-8".into()));
        };
        let Some(staged_str) = staged.to_str() else {
            return Ok(DriverOpOutcome::Failed("staging path is not UTF-8".into()));
        };
        let Some(dest_str) = dest.to_str() else {
            return Ok(DriverOpOutcome::Failed(
                "destination path is not UTF-8".into(),
            ));
        };

        let pids = find_coreaudiod_pids().unwrap_or_default();
        let reload = exact_pid_coreaudiod_reload_snippet(&pids);
        let script = match macos_install_script(
            MACOS_HAL_PLUGINS_DIR,
            src,
            staged_str,
            dest_str,
            &requirement,
            &reload,
        ) {
            Ok(script) => script,
            Err(reason) => return Ok(DriverOpOutcome::Failed(reason.into())),
        };

        prompt_admin_if_needed(output, words::INSTALL_ASKING_ADMIN)?;

        match run_macos_admin_shell(&script) {
            AdminOutcome::Ok => {}
            AdminOutcome::Declined => return Ok(DriverOpOutcome::Declined),
            AdminOutcome::Failed(reason) => return Ok(DriverOpOutcome::Failed(reason)),
        }

        // Independent non-elevated readback: verify signature and wait briefly for coreaudiod
        // to enumerate the plugin via `kAudioHardwarePropertyTranslateBundleIDToPlugIn`.
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut report = super::inspect_virtual_mic();
        while report.doctor_state() == DoctorState::RestartRequired && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(200));
            report = super::inspect_virtual_mic();
        }
        Ok(classify_install_readback(report.doctor_state()))
    }

    #[cfg(target_os = "macos")]
    pub(super) fn uninstall_outcome(
        output: Option<&mut dyn Write>,
    ) -> Result<DriverOpOutcome, String> {
        use crate::doctor_components::{macos_virtmic_channel, macos_virtual_mic};

        let Some(channel) = macos_virtmic_channel(rdx_control::CHANNEL) else {
            return Ok(DriverOpOutcome::Failed("unsupported channel".into()));
        };
        let dest = macos_virtual_mic::installed_driver_path(channel);
        match std::fs::symlink_metadata(&dest) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(DriverOpOutcome::AlreadyNotInstalled);
            }
            Err(error) => return Ok(DriverOpOutcome::Failed(error.to_string())),
            Ok(_) => {}
        }
        let Some(dest_str) = dest.to_str() else {
            return Ok(DriverOpOutcome::Failed(
                "destination path is not UTF-8".into(),
            ));
        };
        let pids = find_coreaudiod_pids().unwrap_or_default();
        let reload = exact_pid_coreaudiod_reload_snippet(&pids);
        let script = match macos_uninstall_script(dest_str, &reload) {
            Ok(script) => script,
            Err(reason) => return Ok(DriverOpOutcome::Failed(reason.into())),
        };

        prompt_admin_if_needed(output, words::UNINSTALL_ASKING_ADMIN)?;
        match run_macos_admin_shell(&script) {
            AdminOutcome::Ok => {}
            AdminOutcome::Declined => return Ok(DriverOpOutcome::Declined),
            AdminOutcome::Failed(reason) => return Ok(DriverOpOutcome::Failed(reason)),
        }

        let report = super::inspect_virtual_mic();
        Ok(classify_uninstall_readback(report.doctor_state()))
    }

    #[cfg(target_os = "linux")]
    pub(super) fn install_outcome(
        _output: Option<&mut dyn Write>,
    ) -> Result<DriverOpOutcome, String> {
        Ok(DriverOpOutcome::Ready)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn uninstall_outcome(
        _output: Option<&mut dyn Write>,
    ) -> Result<DriverOpOutcome, String> {
        Ok(DriverOpOutcome::AlreadyNotInstalled)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Protects independent non-elevated readback classification and ensures macOS reload
        /// snippets only signal exact verified PIDs (never `killall` or `pkill`).
        #[test]
        fn readback_classification_and_exact_pid_reload_contracts_hold() {
            let expected_ready = if cfg!(target_os = "linux") {
                words::INSTALL_LINUX_NO_DRIVER
            } else {
                words::INSTALL_DONE
            };
            assert_eq!(
                classify_install_readback(DoctorState::Ready),
                DriverOpOutcome::Ready
            );
            assert_eq!(
                format_install_outcome(classify_install_readback(DoctorState::Ready)),
                Ok(expected_ready)
            );
            assert_eq!(
                format_install_outcome(classify_install_readback(DoctorState::RestartRequired)),
                Ok(words::INSTALL_RESTART_REQUIRED)
            );
            assert!(
                format_install_outcome(classify_install_readback(DoctorState::NotVerified))
                    .is_err()
            );
            assert!(
                format_install_outcome(classify_install_readback(DoctorState::NotInstalled))
                    .is_err()
            );
            assert_eq!(
                format_install_outcome(DriverOpOutcome::Declined),
                Err(words::INSTALL_DECLINED.to_owned())
            );
            assert_eq!(
                format_install_outcome(DriverOpOutcome::Isolated),
                Err(super::super::ISOLATED.to_owned())
            );

            assert_eq!(
                format_uninstall_outcome(classify_uninstall_readback(DoctorState::NotInstalled)),
                Ok(words::UNINSTALL_DONE)
            );
            assert_eq!(
                format_uninstall_outcome(classify_uninstall_readback(DoctorState::RestartRequired)),
                Ok(words::UNINSTALL_DONE)
            );
            assert_eq!(
                format_uninstall_outcome(DriverOpOutcome::AlreadyNotInstalled),
                Ok(words::UNINSTALL_NOT_INSTALLED)
            );
            assert_eq!(
                format_uninstall_outcome(DriverOpOutcome::Declined),
                Err(words::UNINSTALL_DECLINED.to_owned())
            );
            assert!(
                format_uninstall_outcome(classify_uninstall_readback(DoctorState::Ready)).is_err()
            );

            let snippet = exact_pid_coreaudiod_reload_snippet(&[0, 1, 4242]);
            assert!(snippet.contains("/bin/kill -TERM 4242"), "{snippet}");
            assert!(snippet.contains("/usr/sbin/coreaudiod"), "{snippet}");
            assert!(!snippet.contains("killall"), "{snippet}");
            assert!(!snippet.contains("pkill"), "{snippet}");
            assert!(!snippet.contains(" 1 "), "{snippet}");

            assert_eq!(sh_single_quote("/tmp/a'b").unwrap(), "'/tmp/a'\\''b'");
            assert!(sh_single_quote("bad\npath").is_err());
            assert_eq!(applescript_literal(r#"a"b\c"#).unwrap(), r#""a\"b\\c""#);
            assert!(applescript_literal("a\nb").is_err());
        }

        /// Protects root-side macOS virtual-mic designated requirement construction: release pins
        /// bundle ID, Apple generic anchor, Developer ID CA + leaf OIDs, and compiled `release_team`
        /// (ignoring `verified_team`); development pins bundle ID, Apple generic anchor, and
        /// `verified_team`; adhoc/unknown channels and malformed IDs/teams fail closed without ever
        /// weakening to identifier-only matching.
        #[test]
        fn macos_driver_requirement_pins_channel_anchor_and_team_and_fails_closed() {
            let release = macos_driver_requirement(
                "release",
                "dev.panicisreal.rdx.audio.release",
                Some("ABCDE12345"),
                Some("ZZZZZ99999"),
            )
            .expect("valid release requirement");
            assert_eq!(
                release.as_str(),
                "=identifier \"dev.panicisreal.rdx.audio.release\" and anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] and certificate leaf[field.1.2.840.113635.100.6.1.13] and certificate leaf[subject.OU] = \"ABCDE12345\""
            );

            let dev = macos_driver_requirement(
                "development",
                "dev.panicisreal.rdx.audio.development",
                Some("ABCDE12345"),
                Some("DEV1234567"),
            )
            .expect("valid development requirement");
            assert_eq!(
                dev.as_str(),
                "=identifier \"dev.panicisreal.rdx.audio.development\" and anchor apple generic and certificate leaf[subject.OU] = \"DEV1234567\""
            );

            for bad_team in [
                None,
                Some(""),
                Some("not set"),
                Some("abcde12345"),
                Some("SHORT"),
                Some("ABCDE12345\" or always"),
            ] {
                assert!(
                    macos_driver_requirement(
                        "release",
                        "dev.panicisreal.rdx.audio.release",
                        bad_team,
                        Some("DEV1234567"),
                    )
                    .is_err(),
                    "release bad_team={bad_team:?}"
                );
                assert!(
                    macos_driver_requirement(
                        "development",
                        "dev.panicisreal.rdx.audio.development",
                        Some("ABCDE12345"),
                        bad_team,
                    )
                    .is_err(),
                    "development bad_team={bad_team:?}"
                );
            }

            for bad_channel in ["adhoc", "", "beta", "RELEASE"] {
                assert!(
                    macos_driver_requirement(
                        bad_channel,
                        "dev.panicisreal.rdx.audio.adhoc",
                        Some("ABCDE12345"),
                        Some("DEV1234567"),
                    )
                    .is_err(),
                    "bad_channel={bad_channel:?}"
                );
            }

            for bad_bundle_id in [
                "",
                ".",
                "..",
                "-",
                "--",
                ".dev.panicisreal.rdx",
                "dev.panicisreal.rdx.",
                "-dev.panicisreal.rdx",
                "dev.panicisreal.rdx-",
                "dev..panicisreal.rdx",
                "dev.panicisreal.rdx\" or always",
                "dev.example/rdx",
                "dev.panicisreal rdx",
                "dev.panicisreal\nrdx",
            ] {
                assert!(
                    macos_driver_requirement(
                        "release",
                        bad_bundle_id,
                        Some("ABCDE12345"),
                        Some("DEV1234567"),
                    )
                    .is_err(),
                    "bad_bundle_id={bad_bundle_id:?}"
                );
            }
        }

        /// Decodes an AppleScript double-quoted string literal (`\"` -> `"`, `\\` -> `\`) to verify
        /// exact round-trip preservation of shell scripts containing spaces, quotes, and brackets.
        fn applescript_unescape(literal: &str) -> String {
            let inner = literal
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .expect("AppleScript string literal must be double-quoted");
            let mut out = String::with_capacity(inner.len());
            let mut chars = inner.chars();
            while let Some(ch) = chars.next() {
                if ch == '\\' {
                    out.push(
                        chars
                            .next()
                            .expect("dangling escape in AppleScript literal"),
                    );
                } else {
                    out.push(ch);
                }
            }
            out
        }

        /// Protects the macOS local-root TOCTOU fix: `macos_install_script` must copy without
        /// following symlinks, lock `root:wheel` + `go-w` ownership/permissions, re-verify
        /// `codesign --verify --deep --strict -R` on the root-owned staged bundle BEFORE touching
        /// `dest` or reloading `coreaudiod`, guard cleanup against symlinked `hal_dir`, reject
        /// trailing-slash/colliding paths, parse under `/bin/sh -n -c`, and round-trip through
        /// `applescript_literal` even with spaces and single quotes in paths.
        #[test]
        fn macos_install_script_verifies_root_owned_staged_bundle_before_swap_and_reload() {
            use std::process::Command;

            let req = macos_driver_requirement(
                "release",
                "dev.panicisreal.rdx.audio.release",
                Some("ABCDE12345"),
                None,
            )
            .unwrap();
            let hal = "/Library/Audio/Plug-Ins/HAL";
            let src = "/Applications/RDX Host's.app/Contents/Library/Audio/Plug-Ins/HAL/RDXMicrophone.driver";
            let staged = "/Library/Audio/Plug-Ins/HAL/.rdx-mic-0123456789abcdef.driver";
            let dest = "/Library/Audio/Plug-Ins/HAL/RDXMicrophone.driver";
            let reload = exact_pid_coreaudiod_reload_snippet(&[4242, 4243]);

            let script = macos_install_script(hal, src, staged, dest, &req, &reload).unwrap();
            let hal_q = sh_single_quote(hal).unwrap();
            let src_q = sh_single_quote(src).unwrap();
            let staged_q = sh_single_quote(staged).unwrap();
            let dest_q = sh_single_quote(dest).unwrap();
            let req_q = sh_single_quote(req.as_str()).unwrap();

            let expected_steps = [
                "umask 022".to_string(),
                format!("/bin/mkdir -p -- {hal_q}"),
                format!("[ ! -L {hal_q} ] && [ -d {hal_q} ]"),
                format!("/bin/rm -rf -- {staged_q}"),
                format!("/bin/cp -RP -- {src_q} {staged_q}"),
                format!("[ ! -L {staged_q} ] && [ -d {staged_q} ]"),
                format!("/usr/sbin/chown -RP -- root:wheel {staged_q}"),
                format!("/bin/chmod -RP -- a+rX,go-w {staged_q}"),
                format!("/bin/chmod -- 0755 {staged_q}"),
                format!("/usr/bin/codesign --verify --deep --strict -R {req_q} -- {staged_q}"),
                format!("/bin/rm -rf -- {dest_q}"),
                format!("/bin/mv -- {staged_q} {dest_q}"),
                format!(
                    "|| {{ rc=$?; [ ! -L {hal_q} ] && [ -d {hal_q} ] && /bin/rm -rf -- {staged_q}; exit $rc; }}"
                ),
                format!("&& {{ {reload}; }}"),
            ];
            let mut cursor = 0usize;
            for step in &expected_steps {
                let found = script[cursor..].find(step).unwrap_or_else(|| {
                    panic!("missing ordered step `{step}` in script:\n{script}")
                });
                cursor += found + step.len();
            }

            // AppleScript literal round-trip + POSIX `sh -n` syntax verification for 0, 1, 2 PIDs.
            for pids in [&[][..], &[4242], &[4242, 4243]] {
                let snippet = exact_pid_coreaudiod_reload_snippet(pids);
                let built = macos_install_script(hal, src, staged, dest, &req, &snippet).unwrap();
                let literal = applescript_literal(&built).expect("valid AppleScript literal");
                assert_eq!(applescript_unescape(&literal), built);
                let check = Command::new("/bin/sh")
                    .args(["-n", "-c", &built])
                    .output()
                    .expect("/bin/sh parses POSIX script");
                assert!(
                    check.status.success(),
                    "sh -n failed ({}): {built}",
                    String::from_utf8_lossy(&check.stderr)
                );
            }

            // Reject trailing slashes, relative paths, `.`/`..`/`//` aliases, non-direct children
            // of `hal_dir`, colliding `staged`/`dest`, and `source` overlapping `hal_dir`.
            for (h, s, st, d) in [
                ("/Library/Audio/Plug-Ins/HAL/", src, staged, dest),
                (hal, "/tmp/src.driver/", staged, dest),
                (hal, src, "/Library/Audio/Plug-Ins/HAL/.stage/", dest),
                (hal, src, staged, "/Library/Audio/Plug-Ins/HAL/dest.driver/"),
                ("HAL", src, staged, dest),
                (hal, "relative/src.driver", staged, dest),
                (hal, src, ".rdx-mic-stage.driver", dest),
                (hal, src, staged, "RDXMicrophone.driver"),
                (
                    hal,
                    src,
                    "/Library/Audio/Plug-Ins/HAL/../other.driver",
                    dest,
                ),
                (
                    hal,
                    src,
                    staged,
                    "/Library/Audio/Plug-Ins/HAL/../RDXMicrophone.driver",
                ),
                (hal, "/Applications/../tmp/src.driver", staged, dest),
                (
                    hal,
                    src,
                    "/Library/Audio/Plug-Ins/HAL/./RDXMicrophone.driver",
                    dest,
                ),
                (
                    hal,
                    src,
                    "/Library/Audio/Plug-Ins/HAL//RDXMicrophone.driver",
                    dest,
                ),
                (hal, src, "/tmp/.rdx-mic-stage.driver", dest),
                (hal, src, staged, "/tmp/RDXMicrophone.driver"),
                (
                    hal,
                    src,
                    "/Library/Audio/Plug-Ins/HAL/RDXMicrophone.driver/nested",
                    dest,
                ),
                (
                    hal,
                    src,
                    staged,
                    "/Library/Audio/Plug-Ins/HAL/.rdx-mic-0123456789abcdef.driver/nested",
                ),
                (hal, src, dest, dest),
                (hal, src, hal, dest),
                (hal, src, staged, hal),
                (hal, dest, staged, dest),
                (hal, staged, staged, dest),
                (hal, hal, staged, dest),
                (
                    hal,
                    "/Library/Audio/Plug-Ins/HAL/other.driver",
                    staged,
                    dest,
                ),
                (hal, "/Library/Audio", staged, dest),
            ] {
                assert!(
                    macos_install_script(h, s, st, d, &req, "").is_err(),
                    "unsafe paths must be rejected: ({h}, {s}, {st}, {d})"
                );
            }
        }

        /// Protects #14: macOS install/uninstall shell scripts must propagate failures (never
        /// masking exit status behind `; {reload}`), never run any PID of a multi-PID reload
        /// snippet when an earlier step fails, leave any pre-existing `dest` untouched on install
        /// failure, and remove the staged bundle directory on install failure.
        #[cfg(target_os = "macos")]
        #[test]
        fn macos_install_and_uninstall_scripts_propagate_failures_and_clean_staged() {
            use std::os::unix::fs::PermissionsExt;
            use std::path::PathBuf;
            use std::process::Command;

            struct Cleanup(PathBuf);
            impl Drop for Cleanup {
                fn drop(&mut self) {
                    let locked = self.0.join("locked");
                    if locked.exists() {
                        let _ = std::fs::set_permissions(
                            &locked,
                            std::fs::Permissions::from_mode(0o700),
                        );
                    }
                    let _ = std::fs::remove_dir_all(&self.0);
                }
            }

            let root = Cleanup(std::env::temp_dir().join(format!(
                "rdx-mic-sh-{}",
                rdx_control::nonce().expect("nonce")
            )));
            let hal = root.0.join("HAL");
            let staged = hal.join(".rdx-mic-stage.driver");
            let dest = hal.join("RDXMicrophoneDevelopment.driver");
            let canary_a = root.0.join("canary_a");
            let canary_b = root.0.join("canary_b");
            let req = macos_driver_requirement(
                "development",
                "dev.panicisreal.rdx.audio.development",
                None,
                Some("ABCDE12345"),
            )
            .unwrap();
            let reload_canary = format!(
                "/usr/bin/touch -- {}; /usr/bin/touch -- {}",
                sh_single_quote(canary_a.to_str().unwrap()).unwrap(),
                sh_single_quote(canary_b.to_str().unwrap()).unwrap(),
            );

            // 1) Install with missing source: cp fails, non-zero status propagates, neither
            //    reload branch runs.
            let missing_src = root.0.join("missing.driver");
            let script = macos_install_script(
                hal.to_str().unwrap(),
                missing_src.to_str().unwrap(),
                staged.to_str().unwrap(),
                dest.to_str().unwrap(),
                &req,
                &reload_canary,
            )
            .unwrap();
            let out = Command::new("/bin/sh")
                .args(["-c", &script])
                .output()
                .unwrap();
            assert!(
                !out.status.success(),
                "failed install cp must propagate non-zero exit: {script}"
            );
            assert!(
                !canary_a.exists() && !canary_b.exists(),
                "failed install must not run reload: {script}"
            );

            // 2) Install where cp creates `staged` and chown root:wheel fails (non-root):
            //    staged directory must be cleaned up, pre-existing `dest` sentinel must survive
            //    untouched, non-zero status propagated, no reload, and BSD `--` option terminators
            //    precede owner/mode operands (never treated as paths).
            if unsafe { libc::geteuid() } != 0 {
                let real_src = root.0.join("Source.driver");
                std::fs::create_dir_all(&real_src).unwrap();
                std::fs::write(real_src.join("marker"), b"ok").unwrap();
                std::fs::create_dir_all(&dest).unwrap();
                let sentinel = dest.join("existing-sentinel");
                std::fs::write(&sentinel, b"untouched").unwrap();
                let script = macos_install_script(
                    hal.to_str().unwrap(),
                    real_src.to_str().unwrap(),
                    staged.to_str().unwrap(),
                    dest.to_str().unwrap(),
                    &req,
                    &reload_canary,
                )
                .unwrap();
                let out = Command::new("/bin/sh")
                    .args(["-c", &script])
                    .output()
                    .unwrap();
                let stderr = String::from_utf8_lossy(&out.stderr);
                assert!(
                    !out.status.success(),
                    "failed chown must propagate non-zero exit: {script}"
                );
                assert!(
                    !stderr.contains("--: No such file or directory"),
                    "BSD chown/chmod must place `--` before owner/mode operands: {stderr}"
                );
                assert!(
                    !staged.exists(),
                    "failed install must clean up staged directory: {script}"
                );
                assert_eq!(
                    std::fs::read(&sentinel).ok().as_deref(),
                    Some(b"untouched".as_slice()),
                    "failed install must leave pre-existing dest untouched: {script}"
                );
                assert!(
                    !canary_a.exists() && !canary_b.exists(),
                    "failed chown must not run reload: {script}"
                );
            }

            // 3) Uninstall where rm fails (read-only parent directory, non-root): non-zero exit
            //    propagates and neither reload branch runs.
            if unsafe { libc::geteuid() } != 0 {
                let locked = root.0.join("locked");
                let locked_dest = locked.join("RDXMicrophoneDevelopment.driver");
                std::fs::create_dir_all(&locked_dest).unwrap();
                std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();
                let script =
                    macos_uninstall_script(locked_dest.to_str().unwrap(), &reload_canary).unwrap();
                let out = Command::new("/bin/sh")
                    .args(["-c", &script])
                    .output()
                    .unwrap();
                std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
                assert!(
                    !out.status.success(),
                    "failed uninstall rm must propagate non-zero exit: {script}"
                );
                assert!(
                    !canary_a.exists() && !canary_b.exists(),
                    "failed uninstall must not run reload: {script}"
                );
            }

            // 4) Uninstall that succeeds removes dest and runs all grouped reload commands.
            std::fs::create_dir_all(&dest).unwrap();
            let script = macos_uninstall_script(dest.to_str().unwrap(), &reload_canary).unwrap();
            let out = Command::new("/bin/sh")
                .args(["-c", &script])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "valid uninstall must succeed: {script}"
            );
            assert!(!dest.exists(), "uninstall must remove destination");
            assert!(
                canary_a.exists() && canary_b.exists(),
                "successful uninstall must execute grouped reload"
            );

            // 5) Real exact-PID reload snippets (0, 1, 2 PIDs) parse under `sh -n` and encode
            //    cleanly as single-line AppleScript literals.
            for pids in [&[][..], &[4242], &[4242, 4243]] {
                let reload = exact_pid_coreaudiod_reload_snippet(pids);
                for script in [
                    macos_install_script(
                        "/Library/Audio/Plug-Ins/HAL",
                        "/Applications/RDX Host Development.app/Contents/Library/Audio/Plug-Ins/HAL/RDXMicrophoneDevelopment.driver",
                        "/Library/Audio/Plug-Ins/HAL/.rdx-mic-0123456789abcdef.driver",
                        "/Library/Audio/Plug-Ins/HAL/RDXMicrophoneDevelopment.driver",
                        &req,
                        &reload,
                    )
                    .unwrap(),
                    macos_uninstall_script(
                        "/Library/Audio/Plug-Ins/HAL/RDXMicrophoneDevelopment.driver",
                        &reload,
                    )
                    .unwrap(),
                ] {
                    assert!(applescript_literal(&script).is_ok(), "{script}");
                    let check = Command::new("/bin/sh")
                        .args(["-n", "-c", &script])
                        .output()
                        .unwrap();
                    assert!(check.status.success(), "sh -n failed: {script}");
                }
            }
        }

        /// Protects live macOS `coreaudiod` reload: `proc_listallpids` returns PID count (not byte
        /// length), so `find_coreaudiod_pids` must scan the entire PID table and match every live
        /// `/usr/sbin/coreaudiod` reported by `/bin/ps`.
        #[cfg(target_os = "macos")]
        #[test]
        fn find_coreaudiod_pids_matches_running_coreaudiod_from_ps() {
            let out = std::process::Command::new("/bin/ps")
                .args(["-ax", "-o", "pid=,comm="])
                .output()
                .expect("ps runs on macOS");
            assert!(out.status.success());
            let mut expected: Vec<i32> = String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter_map(|line| {
                    let mut parts = line.split_whitespace();
                    let pid = parts.next()?.parse::<i32>().ok()?;
                    let comm = parts.next()?;
                    (comm == "/usr/sbin/coreaudiod").then_some(pid)
                })
                .collect();
            expected.sort_unstable();

            let mut found = find_coreaudiod_pids().expect("proc_listallpids succeeds");
            found.sort_unstable();
            assert_eq!(
                found, expected,
                "find_coreaudiod_pids missed running /usr/sbin/coreaudiod"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every mutating subcommand is refused under `RDX_STATE_DIR` isolation while `status` /
    /// bare `rdx host mic` prints the isolation notice without touching installed files.
    #[test]
    fn parse_and_isolated_refusal_cover_every_subcommand() {
        assert_eq!(parse(&[]), Ok(Command::Show));
        assert_eq!(parse(&["status"]), Ok(Command::Show));
        assert_eq!(parse(&["on"]), Ok(Command::Set { enabled: true }));
        assert_eq!(parse(&["off"]), Ok(Command::Set { enabled: false }));
        assert_eq!(parse(&["install"]), Ok(Command::Install));
        assert_eq!(parse(&["uninstall"]), Ok(Command::Uninstall));
        for bad in [&["yes"][..], &["on", "off"], &["install", "--force"]] {
            assert_eq!(parse(bad), Err(USAGE), "{bad:?}");
        }

        #[cfg(any(target_os = "macos", target_os = "linux"))]
        for (cmd, refused) in [
            (Command::Show, false),
            (Command::Set { enabled: true }, true),
            (Command::Set { enabled: false }, true),
            (Command::Install, true),
            (Command::Uninstall, true),
        ] {
            assert_eq!(isolated_refusal(cmd), refused.then_some(ISOLATED));
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    #[test]
    fn unsupported_platform_turns_every_form_away() {
        let mut output = Vec::new();
        for command in [
            Command::Show,
            Command::Set { enabled: true },
            Command::Set { enabled: false },
            Command::Install,
            Command::Uninstall,
        ] {
            assert_eq!(run(command, &mut output), Err(words::NO_SETTING.into()));
        }
        for (enabled, occasion) in [(true, Occasion::Switch), (false, Occasion::Start)] {
            assert_eq!(
                apply(enabled, occasion, &mut output),
                Err(words::NO_SETTING.into())
            );
        }
        assert!(output.is_empty());
        assert_eq!(
            install_for_app(),
            DriverOpOutcome::Failed(words::NO_SETTING.into())
        );
        assert_eq!(
            uninstall_for_app(),
            DriverOpOutcome::Failed(words::NO_SETTING.into())
        );
        let status = probe_virtual_mic_status();
        assert_eq!(
            status.state,
            rdx_control::app_bridge::VirtualMicDoctorState::Unsupported
        );
        assert_eq!(status.setting_on, None);
    }
}
