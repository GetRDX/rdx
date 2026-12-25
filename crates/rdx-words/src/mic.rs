//! The words of viewer-to-host microphone forwarding
//! (`docs/superpowers/specs/2026-12-17-microphone-forwarding-design.md`): session controls,
//! modes, viewer status/error notes, statistics rows, host GUI labels, read-only doctor
//! states, and CLI/TUI wording.
//!
//! Top-level constants and functions in this module are safe for every GUI shell (macOS,
//! Windows, Linux, iOS, and Web) and never mention CLI commands, flags, or terminal wording.
//! Terminal and `rdx tui` sentences live in [`cli`], and CLI doctor hints live on
//! [`doctor::DoctorState::cli_hint`].

// Controls, modes, and tooltips (GUI-safe).
pub const MICROPHONE: &str = "Microphone";
pub const MIC_ON: &str = "Microphone on";
pub const MIC_OFF: &str = "Microphone off";
pub const MIC_MUTED: &str = "Muted";
pub const MIC_LIVE: &str = "Mic live";
pub const MIC_MODE: &str = "Mode";
pub const MIC_HOLD_TO_TALK: &str = "Hold to talk";
pub const MIC_CONTINUOUS: &str = "Continuous";
pub const MIC_INPUT_DEVICE: &str = "Input device";
pub const MIC_DEFAULT_INPUT: &str = "System default";
pub const MIC_NOISE_SUPPRESSION: &str = "Noise suppression";
pub const MIC_NOISE_SUPPRESSION_NOTE: &str =
    "Reduces background and wind noise. Turn off if your voice sounds muffled.";
pub const MIC_KEEP_AIRPODS_STEREO: &str = "Keep AirPods stereo";
pub const MIC_KEEP_AIRPODS_STEREO_NOTE: &str =
    "Uses this device's microphone so AirPods stay in full stereo sound.";
pub const MIC_HANDS_FREE: &str = "Hands-free";
pub const MIC_HANDS_FREE_NOTE: &str =
    "Uses your Bluetooth headset microphone for hands-free voice at lower playback quality.";
pub const MIC_SKYDIVE_TALK: &str = "Talk";
pub const MIC_SKYDIVE_TOGGLE: &str = "Voice / Type";
pub const MIC_SKYDIVE_STOP: &str = "Stop";

// Viewer notes and errors (GUI-safe: no CLI commands or terminal wording).
pub const MIC_PERMISSION_DENIED: &str =
    "Microphone access is denied. Allow RDX to use your microphone in system settings.";
pub const MIC_NO_INPUT_DEVICE: &str = "No microphone is available on this device.";
pub const MIC_BROWSER_UNSUPPORTED: &str = "This browser does not support sending microphone audio.";
pub const MIC_HOST_DRIVER_MISSING: &str =
    "Install the RDX microphone on the remote computer to use your microphone.";
pub const MIC_DRIVER_MISSING_LOCAL: &str =
    "Install the RDX microphone driver on this computer to use a remote microphone.";
pub const MIC_HOST_UNSUPPORTED: &str =
    "This host's version does not support microphone forwarding.";
pub const MIC_HOST_DISABLED: &str = "The host has turned microphone sharing off.";
pub const MIC_GUEST_DISALLOWED: &str = "This guest link does not allow microphone use.";
pub const MIC_DRIVER_ERROR: &str =
    "The remote microphone could not be started on the host computer.";
pub const MIC_PAUSED_FOR_CONNECTION: &str = "Microphone is paused for a slow connection.";
pub const MIC_BLUETOOTH_HFP_NOTE: &str =
    "Bluetooth headsets switch to hands-free voice quality while the microphone is live.";
pub const MIC_TURNED_OFF_RECONNECT: &str =
    "Microphone was turned off while reconnecting. Turn it on again when ready.";
pub const MIC_TURNED_OFF_INTERRUPTED: &str =
    "Microphone was turned off by another audio app or call. Turn it on again when ready.";
pub const MIC_AEC_UNAVAILABLE_NOTE: &str =
    "Echo cancellation is unavailable in this browser. Use headphones or Hold to talk to avoid echo.";
pub const MIC_VOICE_ISOLATION_NOTE: &str =
    "If voice sounds clipped on the remote Mac, switch Mic Mode to Standard in Control Center.";

/// Viewer-side remediation when the remote host's name is known (GUI-safe).
pub fn host_driver_missing_on(host: &str) -> String {
    format!("Install the RDX microphone on {host} to use your microphone.")
}

// Host GUI settings, setup actions, and menu bar / tray labels (GUI-safe).
pub const HOST_MIC_SETTING: &str = "Remote microphone";
pub const HOST_MIC_SETTING_NOTE: &str =
    "Allows an admitted viewer to send microphone audio to this computer's RDX Microphone.";
pub const HOST_MIC_DRIVER_TITLE: &str = "Remote Microphone";
pub const HOST_MIC_DRIVER_NOTE: &str =
    "Lets connected devices speak through this computer's RDX Microphone.";
pub const HOST_MIC_LINUX_READY_NOTE: &str =
    "This computer's audio service supports RDX Microphone without an extra driver.";
pub const HOST_MIC_LINUX_UNAVAILABLE_NOTE: &str =
    "Start PipeWire or PulseAudio to allow remote microphone audio on this computer.";
pub const HOST_MIC_INSTALL_BUTTON: &str = "Install RDX Microphone";
pub const HOST_MIC_UNINSTALL_BUTTON: &str = "Remove RDX Microphone";
pub const HOST_MIC_INSTALL_ACTION: &str = "Install";
pub const HOST_MIC_UPDATE_BUTTON: &str = "Update";
pub const HOST_MIC_REINSTALL_BUTTON: &str = "Reinstall";
pub const HOST_MIC_REMOVE_ACTION: &str = "Remove";
pub const HOST_MIC_READY: &str = "Ready";
pub const HOST_MIC_NOT_INSTALLED: &str = "Not installed";
pub const HOST_MIC_OUTDATED: &str = "Update available";
pub const HOST_MIC_NOT_VERIFIED: &str = "Needs reinstall";
pub const HOST_MIC_RESTART_STATE: &str = "Restart needed";
pub const HOST_MIC_THIRD_PARTY_STATE: &str = "Available";
pub const HOST_MIC_UNSUPPORTED_STATE: &str = "Unavailable";
pub const HOST_MIC_INSTALLING: &str = "Installing RDX Microphone…";
pub const HOST_MIC_INSTALLED: &str = "RDX Microphone installed";
pub const HOST_MIC_UNINSTALLING: &str = "Removing RDX Microphone…";
pub const HOST_MIC_UNINSTALLED: &str = "RDX Microphone was removed";
pub const HOST_MIC_INSTALL_FAILED_TITLE: &str = "Couldn't install RDX Microphone";
pub const HOST_MIC_UNINSTALL_FAILED_TITLE: &str = "Couldn't remove RDX Microphone";
pub const HOST_MIC_INSTALL_FAILED: &str = "Couldn't install RDX Microphone. Try again.";
pub const HOST_MIC_INSTALL_DECLINED: &str =
    "Administrator approval was declined. RDX Microphone was not installed.";
pub const HOST_MIC_UNINSTALL_FAILED: &str = "Couldn't remove RDX Microphone. Try again.";
pub const HOST_MIC_UNINSTALL_DECLINED: &str =
    "Administrator approval was declined. RDX Microphone was not removed.";
pub const HOST_MIC_ADMIN_NOTE_MAC: &str =
    "macOS asks for Touch ID or your administrator password. This can take a few seconds.";
pub const HOST_MIC_RESTART_NEEDED: &str =
    "Restart this computer to finish setting up RDX Microphone.";
pub const HOST_MIC_UNINSTALL_RESTART_NEEDED: &str =
    "Restart this computer to finish removing RDX Microphone.";
pub const HOST_MIC_RESTART_MAC: &str = "Restart your Mac to finish setting up the microphone.";
pub const HOST_MIC_RESTART_PC: &str = "Restart this PC to finish setting up the microphone.";
pub const HOST_MIC_TURNING_ON: &str = "Turning on remote microphone…";
pub const HOST_MIC_TURNING_OFF: &str = "Turning off remote microphone…";
pub const HOST_MIC_ON_DONE: &str = "Remote microphone is on";
pub const HOST_MIC_OFF_DONE: &str = "Remote microphone is off";
pub const HOST_MIC_TURN_ON_FAILED: &str = "Couldn't turn on remote microphone";
pub const HOST_MIC_TURN_OFF_FAILED: &str = "Couldn't turn off remote microphone";
pub const HOST_MENU_MIC_LIVE: &str = "Remote microphone live";
pub const GUEST_MIC_LABEL: &str = "Let the guest use their microphone";
pub const GUEST_MIC_NOTE: &str =
    "Available only when the guest is allowed to use the pointer and the keyboard.";

// Statistics rows for viewer-to-host microphone audio, beside `audio::STAT_AUDIO_*`.
pub const STAT_MIC_BITRATE: &str = "Microphone bitrate";
pub const STAT_MIC_LOSS: &str = "Microphone loss";
pub const STAT_MIC_LATENCY: &str = "Microphone latency";
pub const STAT_MIC_PACKETS: &str = "Microphone packets";
pub const STAT_MIC_RECOVERED: &str = "Microphone recovered";
pub const STAT_MIC_CONCEALED: &str = "Microphone concealed";
pub const STAT_MIC_BUFFER: &str = "Microphone buffer";
pub const STAT_MIC_UNDERRUNS: &str = "Microphone underruns";
pub const STAT_MIC_SLIPS: &str = "Microphone slips";
pub const STAT_MIC_AEC: &str = "Echo cancellation";
pub const STAT_MIC_AEC_ACTIVE: &str = "active";
pub const STAT_MIC_AEC_OFF: &str = "off";

pub fn stat_kilobits(rate: &str) -> String {
    format!("{rate} kbit/s")
}

/// Read-only virtual microphone doctor states (`rdx doctor` and host settings).
pub mod doctor {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum DoctorState {
        Ready,
        RestartRequired,
        Outdated,
        NotInstalled,
        NotVerified,
        Unsupported,
        ThirdPartyAvailable,
    }

    impl DoctorState {
        pub const ALL: [DoctorState; 7] = [
            Self::Ready,
            Self::RestartRequired,
            Self::Outdated,
            Self::NotInstalled,
            Self::NotVerified,
            Self::Unsupported,
            Self::ThirdPartyAvailable,
        ];

        /// Stable machine-readable word for `rdx doctor --json` and IPC reports.
        pub const fn as_str(self) -> &'static str {
            match self {
                Self::Ready => "ready",
                Self::RestartRequired => "restart_required",
                Self::Outdated => "outdated",
                Self::NotInstalled => "not_installed",
                Self::NotVerified => "not_verified",
                Self::Unsupported => "unsupported",
                Self::ThirdPartyAvailable => "third_party_available",
            }
        }

        /// Plain-English status sentence safe for both GUI settings and terminal output.
        pub const fn summary(self) -> &'static str {
            match self {
                Self::Ready => READY,
                Self::RestartRequired => RESTART_REQUIRED,
                Self::Outdated => OUTDATED,
                Self::NotInstalled => NOT_INSTALLED,
                Self::NotVerified => NOT_VERIFIED,
                Self::Unsupported => UNSUPPORTED,
                Self::ThirdPartyAvailable => THIRD_PARTY_AVAILABLE,
            }
        }

        /// Terminal-only next-step hint naming `rdx` commands. Never show in GUI windows.
        pub const fn cli_hint(self) -> Option<&'static str> {
            match self {
                Self::NotInstalled | Self::Outdated | Self::NotVerified => Some(CLI_HINT_INSTALL),
                Self::RestartRequired => Some(CLI_HINT_RESTART),
                Self::ThirdPartyAvailable => Some(CLI_HINT_THIRD_PARTY),
                Self::Ready | Self::Unsupported => None,
            }
        }
    }

    pub const READY: &str = "RDX Microphone is installed and ready.";
    pub const RESTART_REQUIRED: &str =
        "RDX Microphone is installed, but this computer needs a restart before audio apps can see it.";
    pub const OUTDATED: &str =
        "The installed RDX Microphone driver is out of date and needs to be reinstalled.";
    pub const NOT_INSTALLED: &str = "RDX Microphone is not installed on this computer.";
    pub const NOT_VERIFIED: &str =
        "The installed RDX Microphone driver did not pass signature verification.";
    pub const UNSUPPORTED: &str = "Microphone forwarding is not supported by this host build.";
    pub const THIRD_PARTY_AVAILABLE: &str =
        "A third-party virtual audio device is available for opt-in microphone forwarding.";

    pub const CLI_HINT_INSTALL: &str =
        "Run rdx host mic install to install or repair the RDX Microphone driver.";
    pub const CLI_HINT_RESTART: &str =
        "Restart this computer, then run rdx doctor to confirm RDX Microphone is ready.";
    pub const CLI_HINT_THIRD_PARTY: &str =
        "Run rdx host mic install for the RDX Microphone driver, or keep using the detected virtual audio device.";
}

/// Terminal CLI (`rdx host mic`) and `rdx tui` sentences. Never show in GUI app windows.
pub mod cli {
    pub const USAGE: &str = "Run rdx host mic [status] to check microphone forwarding, rdx host \
        mic on|off to change the setting, or rdx host mic install|uninstall to manage the virtual \
        microphone driver.";
    pub const TUI_USAGE: &str = "Usage: /host mic [status|on|off|install|uninstall]";
    pub const ISOLATED: &str = "RDX_STATE_DIR is set, so rdx host mic reads and changes nothing \
        of this computer's installed host.";
    pub const NO_SETTING: &str = "Host microphone forwarding is macOS and Linux only for now.";

    pub const SAVED_ON: &str = "Saved: microphone forwarding is on.";
    pub const SAVED_OFF: &str = "Saved: microphone forwarding is off.";
    pub const SAVED_UNREADABLE: &str =
        "The saved microphone forwarding setting cannot be read, which a host takes for off.";
    pub const NOT_CONFIRMED: &str =
        "The running host has not confirmed the change. Run rdx host mic status to check.";
    pub const AFTER_START: &str = "Whether a host that starts now follows this setting is not \
        known yet: run rdx host mic status once one runs.";

    pub const HOST_FOLLOWS_ON: &str = "The running host allows viewer microphones.";
    pub const HOST_FOLLOWS_OFF: &str = "The running host has microphone forwarding turned off.";
    pub const HOST_DOES_NOT_FOLLOW: &str =
        "The running host does not follow this setting until it restarts with this version.";
    pub const HOST_UNCHECKED: &str = "The running host could not be checked.";
    pub const NO_HOST: &str = "No host is running on this computer.";

    pub const INSTALL_ASKING_ADMIN: &str =
        "Asking for administrator approval to install the RDX Microphone driver...";
    pub const INSTALL_DONE: &str = "RDX Microphone driver installed and ready.";
    pub const INSTALL_RESTART_REQUIRED: &str = "RDX Microphone driver was installed, but the \
        system audio service did not load it yet. Restart this computer, then run rdx host mic \
        status.";
    pub const INSTALL_DECLINED: &str =
        "Administrator approval was declined. No microphone driver changes were made.";
    pub const INSTALL_LINUX_NO_DRIVER: &str = "Linux uses PipeWire for virtual microphones and \
        needs no driver install. Run rdx host mic status to check availability.";

    pub const UNINSTALL_ASKING_ADMIN: &str =
        "Asking for administrator approval to remove the RDX Microphone driver...";
    pub const UNINSTALL_DONE: &str = "RDX Microphone driver removed.";
    pub const UNINSTALL_NOT_INSTALLED: &str =
        "RDX Microphone driver is not installed. Nothing changed.";
    pub const UNINSTALL_DECLINED: &str =
        "Administrator approval was declined. The RDX Microphone driver was not removed.";
    pub const UNINSTALL_HOST_REMINDER: &str =
        "The RDX Microphone driver is still installed. Run rdx host mic uninstall to remove it.";

    pub const GUEST_MIC_NEEDS_INPUT: &str = "--mic requires --input on guest links. View-only \
        guest links never allow microphone forwarding.";

    pub const TUI_HOST_ROW_LABEL: &str = "Microphone";
    pub const TUI_HOST_ON: &str = "allowed";
    pub const TUI_HOST_OFF: &str = "off";
    pub const TUI_HOST_DRIVER_MISSING: &str = "driver not installed";
    pub const TUI_HOST_CHECKING: &str = "checking…";
    pub const TUI_CONFIRM_OFF_TITLE: &str = "Turn microphone forwarding off?";
    pub const TUI_CONFIRM_OFF_BODY: &str = "A connected viewer's microphone will stop immediately.";

    pub fn save_failed(reason: &str, saved: &str) -> String {
        format!("Could not save the microphone forwarding setting: {reason}. Saved now: {saved}.")
    }

    pub fn install_failed(reason: &str) -> String {
        format!("Could not install the RDX Microphone driver: {reason}.")
    }

    pub fn uninstall_failed(reason: &str) -> String {
        format!("Could not remove the RDX Microphone driver: {reason}.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn assert_gui_safe(text: &str) {
        assert!(!text.is_empty(), "GUI string must not be empty");
        assert!(
            !text.contains("rdx "),
            "GUI string must not name the rdx CLI: {text}"
        );
        let lower = text.to_lowercase();
        for word in ["command", "terminal", "exit", "--"] {
            assert!(
                !lower.contains(word),
                "GUI string must not contain terminal wording ({word}): {text}"
            );
        }
    }

    /// Protects `CLAUDE.md`'s rule that GUI viewer and app strings never contain CLI commands
    /// or terminal flags, while verifying every `DoctorState` has a distinct JSON wire word.
    #[test]
    fn doctor_states_have_distinct_wire_names_and_gui_safe_summaries() {
        let mut names = HashSet::new();
        for state in doctor::DoctorState::ALL {
            assert!(
                names.insert(state.as_str()),
                "duplicate doctor state wire name: {}",
                state.as_str()
            );
            assert_gui_safe(state.summary());
        }
        assert_eq!(names.len(), doctor::DoctorState::ALL.len());
    }

    /// Protects GUI viewer notes and remediation messages from leaking CLI commands.
    #[test]
    fn viewer_mic_words_never_contain_cli_commands() {
        let notes = [
            MICROPHONE,
            MIC_ON,
            MIC_OFF,
            MIC_MUTED,
            MIC_LIVE,
            MIC_MODE,
            MIC_HOLD_TO_TALK,
            MIC_CONTINUOUS,
            MIC_INPUT_DEVICE,
            MIC_DEFAULT_INPUT,
            MIC_NOISE_SUPPRESSION,
            MIC_NOISE_SUPPRESSION_NOTE,
            MIC_KEEP_AIRPODS_STEREO,
            MIC_KEEP_AIRPODS_STEREO_NOTE,
            MIC_HANDS_FREE,
            MIC_HANDS_FREE_NOTE,
            MIC_SKYDIVE_TALK,
            MIC_SKYDIVE_TOGGLE,
            MIC_SKYDIVE_STOP,
            MIC_PERMISSION_DENIED,
            MIC_NO_INPUT_DEVICE,
            MIC_BROWSER_UNSUPPORTED,
            MIC_HOST_DRIVER_MISSING,
            MIC_DRIVER_MISSING_LOCAL,
            MIC_HOST_UNSUPPORTED,
            MIC_HOST_DISABLED,
            MIC_GUEST_DISALLOWED,
            MIC_DRIVER_ERROR,
            MIC_PAUSED_FOR_CONNECTION,
            MIC_BLUETOOTH_HFP_NOTE,
            MIC_TURNED_OFF_RECONNECT,
            MIC_TURNED_OFF_INTERRUPTED,
            MIC_AEC_UNAVAILABLE_NOTE,
            MIC_VOICE_ISOLATION_NOTE,
            HOST_MIC_SETTING,
            HOST_MIC_SETTING_NOTE,
            HOST_MIC_DRIVER_TITLE,
            HOST_MIC_DRIVER_NOTE,
            HOST_MIC_LINUX_READY_NOTE,
            HOST_MIC_LINUX_UNAVAILABLE_NOTE,
            HOST_MIC_INSTALL_BUTTON,
            HOST_MIC_UNINSTALL_BUTTON,
            HOST_MIC_INSTALL_ACTION,
            HOST_MIC_UPDATE_BUTTON,
            HOST_MIC_REINSTALL_BUTTON,
            HOST_MIC_REMOVE_ACTION,
            HOST_MIC_READY,
            HOST_MIC_NOT_INSTALLED,
            HOST_MIC_OUTDATED,
            HOST_MIC_NOT_VERIFIED,
            HOST_MIC_RESTART_STATE,
            HOST_MIC_THIRD_PARTY_STATE,
            HOST_MIC_UNSUPPORTED_STATE,
            HOST_MIC_INSTALLING,
            HOST_MIC_INSTALLED,
            HOST_MIC_UNINSTALLING,
            HOST_MIC_UNINSTALLED,
            HOST_MIC_INSTALL_FAILED_TITLE,
            HOST_MIC_UNINSTALL_FAILED_TITLE,
            HOST_MIC_INSTALL_FAILED,
            HOST_MIC_INSTALL_DECLINED,
            HOST_MIC_UNINSTALL_FAILED,
            HOST_MIC_UNINSTALL_DECLINED,
            HOST_MIC_ADMIN_NOTE_MAC,
            HOST_MIC_RESTART_NEEDED,
            HOST_MIC_UNINSTALL_RESTART_NEEDED,
            HOST_MIC_RESTART_MAC,
            HOST_MIC_RESTART_PC,
            HOST_MIC_TURNING_ON,
            HOST_MIC_TURNING_OFF,
            HOST_MIC_ON_DONE,
            HOST_MIC_OFF_DONE,
            HOST_MIC_TURN_ON_FAILED,
            HOST_MIC_TURN_OFF_FAILED,
            HOST_MENU_MIC_LIVE,
            GUEST_MIC_LABEL,
            GUEST_MIC_NOTE,
            cli::NO_SETTING,
        ];
        for text in notes {
            assert_gui_safe(text);
        }
        assert_gui_safe(&host_driver_missing_on("Studio Mac"));
    }
}
