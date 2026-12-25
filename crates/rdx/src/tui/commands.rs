//! Running a CLI command for the interface: its output is captured, stripped of anything that
//! must not stay on screen, and handed back as plain lines.
use crate::discovery::safe_line;
use crate::host_banner;
use std::io::{self, Write};
use zeroize::Zeroizing;

/// Output kept from one command. Anything past this is dropped, never reallocated.
const MAX_OUTPUT: usize = 64 * 1024;
/// Lines kept per command.
pub const MAX_LINES: usize = 100;

/// A command never shows a pairing code in the interface: a code line that still arrives is
/// dropped and this notice takes its place. On macOS and Windows the Host tab's `c` shows a
/// code in a card, and a Windows build that cannot host from here points at `rdx host` in a
/// terminal.
#[cfg(any(
    target_os = "macos",
    all(target_os = "windows", feature = "windows-host-catalog")
))]
pub const PAIRING_CODE_NOTICE: &str =
    "A pairing code was issued but is not shown here. Press c on the Host tab to show a code.";
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub const PAIRING_CODE_NOTICE: &str =
    "A pairing code was issued but is not shown here. Run `rdx host` in a terminal to show a code.";
#[cfg(all(target_os = "windows", not(feature = "windows-host-catalog")))]
pub const PAIRING_CODE_NOTICE: &str = "A pairing code was issued but is not shown here. A new code needs `rdx host down`, then `rdx host` in a terminal.";

#[cfg(not(all(target_os = "windows", not(feature = "windows-host-catalog"))))]
pub const NO_CODE_REQUESTED: &str = "No pairing code was requested. Press c for a pairing code.";
#[cfg(all(target_os = "windows", not(feature = "windows-host-catalog")))]
pub const NO_CODE_REQUESTED: &str = "No pairing code was requested. A new code needs `rdx host down`, then `rdx host` in a terminal.";

/// Collects what a command writes. It reserves its whole capacity up front and never grows,
/// because a reallocation would free the old copy, which can hold a pairing code, unzeroed.
pub struct OutputBuffer {
    bytes: Zeroizing<Vec<u8>>,
}

impl OutputBuffer {
    pub fn new() -> Self {
        Self {
            bytes: Zeroizing::new(Vec::with_capacity(MAX_OUTPUT)),
        }
    }
}

impl Write for OutputBuffer {
    /// Reports every byte as written even past the limit, so a chatty command is not failed
    /// for output nobody will read.
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let room = MAX_OUTPUT - self.bytes.len();
        self.bytes.extend_from_slice(&buf[..room.min(buf.len())]);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// What a finished command left: clean lines, an error if it failed, and whether a pairing
/// code line was removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutcome {
    pub lines: Vec<String>,
    pub error: Option<String>,
    pub was_redacted: bool,
}

/// The printable lines of `bytes` and whether a pairing code line was dropped. Lines are
/// checked as bytes, so a code is never copied into a `String`.
fn kept_lines(bytes: &[u8]) -> (Vec<String>, bool) {
    let mut was_redacted = false;
    let mut kept = Vec::new();
    for line in bytes.split(|byte| *byte == b'\n') {
        if host_banner::is_code_line(line) {
            was_redacted = true;
            continue;
        }
        let text = safe_line(&String::from_utf8_lossy(line));
        if !text.trim().is_empty() && kept.len() < MAX_LINES {
            kept.push(text);
        }
    }
    (kept, was_redacted)
}

impl CommandOutcome {
    pub fn capture(output: OutputBuffer, result: Result<(), String>) -> Self {
        let (lines, mut was_redacted) = kept_lines(&output.bytes);
        let error = result.err().map(|message| {
            let (error_lines, error_redacted) = kept_lines(message.as_bytes());
            was_redacted |= error_redacted;
            if error_lines.is_empty() {
                "The command failed.".to_string()
            } else {
                error_lines.join(" ")
            }
        });
        Self {
            lines,
            error,
            was_redacted,
        }
    }
}

/// What the interface says where `rdx host lan` says that the running host did not take
/// the setting, or was not seen to: the keys that restart the host, or the command that
/// checks again. Not the Host tab's line, which a notice of three rows leaves no room for
/// in the smallest window.
const KEEPS_HERE: &str = "The running host keeps its current LAN setting until it restarts: stop hosting (x) and start it again.";
const NOT_CONFIRMED_ON_HERE: &str = "The running host has not confirmed that it is listening on this network. /host lan on checks again.";
const NOT_CONFIRMED_OFF_HERE: &str = "The running host has not confirmed that it stopped listening on this network. /host lan off checks again.";

/// The CLI's lines about the running host that name a command typed in a terminal, each
/// with what the interface says in its place: its own keys and commands. Each is short
/// enough that the notice it ends fits the three rows a notice has in the smallest window.
/// Of a host that began to listen only that is kept: where its pairing code is had is said
/// by the interface, which knows whether it keeps that host alive itself (`with_code_hint`).
const LAN_HOST_LINES: [(&str, &str); 5] = {
    use crate::host_lan::{
        LISTENING, LISTENING_CODE_HINT, LISTENING_OWNER_HINT, NOT_CONFIRMED_OFF, NOT_CONFIRMED_ON,
        RUNNING_HOST_KEEPS,
    };
    [
        (RUNNING_HOST_KEEPS, KEEPS_HERE),
        (LISTENING_CODE_HINT, LISTENING),
        (LISTENING_OWNER_HINT, LISTENING),
        (NOT_CONFIRMED_ON, NOT_CONFIRMED_ON_HERE),
        (NOT_CONFIRMED_OFF, NOT_CONFIRMED_OFF_HERE),
    ]
};

/// The answer of a LAN switch with `hint` after it, where it ends by saying that the
/// running host began to listen on this network: `hint` is where a pairing code of that
/// host is had. A save that failed says what the host did in the same words, so it gets
/// the hint as well.
pub fn with_code_hint(mut outcome: CommandOutcome, hint: &str) -> CommandOutcome {
    let said = outcome.error.as_mut().or(outcome.lines.last_mut());
    if let Some(said) = said.filter(|said| said.ends_with(crate::host_lan::LISTENING)) {
        said.push(' ');
        said.push_str(hint);
    }
    outcome
}

/// Whether the answer of a LAN switch ends without the running host having taken the
/// setting. The setting was saved, so the command succeeded, but what the person asked
/// for is not done: the notice is a warning then, as one about a host kept in a job is.
pub fn is_lan_unconfirmed(printed: &[String]) -> bool {
    let unconfirmed = [KEEPS_HERE, NOT_CONFIRMED_ON_HERE, NOT_CONFIRMED_OFF_HERE];
    let ends_so = |line: &String| unconfirmed.iter().any(|said| line.ends_with(said));
    printed.last().is_some_and(ends_so)
}

/// `text` with each of the CLI's lines about the running host in the interface's words.
fn in_lan_words(text: &str) -> String {
    let reworded = |said: String, (printed, here): &(&str, &str)| said.replace(printed, here);
    LAN_HOST_LINES.iter().fold(text.to_owned(), reworded)
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
/// What the interface says where `rdx host media` says how to check a host that has not
/// confirmed the change: its own command.
const MEDIA_NOT_CONFIRMED_HERE: &str =
    "The running host has not confirmed the change. /host media checks again.";

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
/// `text` with the CLI's line about a host that has not confirmed in the interface's words.
fn in_media_words(text: &str) -> String {
    text.replace(crate::host_media::NOT_CONFIRMED, MEDIA_NOT_CONFIRMED_HERE)
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
/// What saving the choice to keep media inside Tailscale printed, as one line for the
/// interface: what was saved, then what the running host did about it. One line, because
/// the notice of a finished command is its last line and must say what was saved. The
/// sentence that names `rdx host lan` is left out: the Host tab has the LAN hosting line
/// beside this one, and with it the notice would not fit the smallest window.
pub fn media_route_line(printed: &[String]) -> Vec<String> {
    let Some((saved, host)) = printed.split_first() else {
        return Vec::new();
    };
    let scope = format!(" {}", crate::host_media::SCOPE);
    let saved = saved.strip_suffix(&scope).unwrap_or(saved);
    let said: Vec<&str> = std::iter::once(saved)
        .chain(host.iter().map(String::as_str))
        .collect();
    vec![in_media_words(&said.join(" "))]
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
/// Whether the answer of that switch ends without the running host following the setting,
/// or without its word that it does. The setting was saved, so the command succeeded, but
/// the host that runs does not route media by it: the notice is a warning then.
pub fn is_media_unconfirmed(printed: &[String]) -> bool {
    use crate::host_media::{NOT_FOLLOWED, OLDER_HOST};
    let unconfirmed = [MEDIA_NOT_CONFIRMED_HERE, NOT_FOLLOWED, OLDER_HOST];
    let ends_so = |line: &String| unconfirmed.iter().any(|said| line.ends_with(said));
    printed.last().is_some_and(ends_so)
}

/// `text` with the command that `rdx host mic` names to type in a terminal in the
/// interface's own: the palette runs the same words after a `/`.
fn in_mic_words(text: &str) -> String {
    text.replace("rdx host mic", "/host mic")
}

/// What saving the microphone forwarding setting printed, as one line for the interface: what was
/// saved, then what the running host did about it, in the interface's words.
pub fn mic_line(printed: &[String]) -> Vec<String> {
    if printed.is_empty() {
        return Vec::new();
    }
    vec![in_mic_words(&printed.join(" "))]
}

/// `text` with the command that `rdx host audio` names to type in a terminal in the
/// interface's own: the palette runs the same words after a `/`.
fn in_sound_words(text: &str) -> String {
    text.replace("rdx host audio", "/host audio")
}

/// What saving the sound sharing setting printed, as one line for the interface: what was
/// saved, then what the running host did about it, in the interface's words. One line,
/// because the notice of a finished command is its last line and must say what was saved.
/// The sentence that says who may join is left out: with it the notice would not fit the
/// smallest window.
pub fn sound_line(printed: &[String]) -> Vec<String> {
    let Some((saved, host)) = printed.split_first() else {
        return Vec::new();
    };
    let scope = format!(" {}", crate::host_audio::SCOPE);
    let saved = saved.strip_suffix(&scope).unwrap_or(saved);
    let said: Vec<&str> = std::iter::once(saved)
        .chain(host.iter().map(String::as_str))
        .collect();
    vec![in_sound_words(&said.join(" "))]
}

/// Whether the answer of that switch ends without the running host following the setting,
/// or without its word that it does. The setting was saved, so the command succeeded, but
/// the host that runs does not share sound by it: the notice is a warning then.
pub fn is_sound_unconfirmed(printed: &[String]) -> bool {
    use crate::host_audio::{NOT_CONFIRMED, NOT_FOLLOWED, OLDER_HOST};
    let unconfirmed = [
        in_sound_words(NOT_CONFIRMED),
        NOT_FOLLOWED.into(),
        OLDER_HOST.into(),
    ];
    let ends_so = |line: &String| unconfirmed.iter().any(|said| line.ends_with(said));
    printed.last().is_some_and(ends_so)
}

/// `text` with the command that `rdx host p2p` names to type in a terminal in the interface's
/// own: the palette runs the same words after a `/`.
fn in_p2p_words(text: &str) -> String {
    text.replace("rdx host p2p", "/host p2p")
}

/// What saving the direct peer-to-peer setting printed, as one line for the interface: what
/// was saved, then what the running host did about it, in the interface's words. One line,
/// because the notice of a finished command is its last line and must say what was saved.
/// The sentence that says who may join is left out: with it the notice would not fit the
/// smallest window.
pub fn p2p_line(printed: &[String]) -> Vec<String> {
    let Some((saved, host)) = printed.split_first() else {
        return Vec::new();
    };
    let scope = format!(" {}", rdx_words::guest::host_p2p::SCOPE);
    let saved = saved.strip_suffix(&scope).unwrap_or(saved);
    let said: Vec<&str> = std::iter::once(saved)
        .chain(host.iter().map(String::as_str))
        .collect();
    vec![in_p2p_words(&said.join(" "))]
}

/// Whether the answer of that switch ends without the running host following the setting, or
/// without its word that it does. The setting was saved, so the command succeeded, but the
/// host that runs does not follow it: the notice is a warning then.
pub fn is_p2p_unconfirmed(printed: &[String]) -> bool {
    use rdx_words::guest::host_p2p::{NOT_CONFIRMED, NOT_FOLLOWED, OLDER_HOST};
    let unconfirmed = [
        in_p2p_words(NOT_CONFIRMED),
        NOT_FOLLOWED.into(),
        OLDER_HOST.into(),
    ];
    let ends_so = |line: &String| unconfirmed.iter().any(|said| line.ends_with(said));
    printed.last().is_some_and(ends_so)
}

/// Whether the answer of a switch of the LAN hosting, media route, sound or direct P2P
/// setting ends without the running host having taken it (`is_lan_unconfirmed` and its
/// siblings).
pub fn is_setting_unconfirmed(printed: &[String]) -> bool {
    is_lan_unconfirmed(printed)
        || is_media_unconfirmed(printed)
        || is_sound_unconfirmed(printed)
        || is_p2p_unconfirmed(printed)
}

/// What saving the LAN hosting setting printed, as one line for the interface: what was
/// saved, then what the running host did about it, worded with the interface's own keys.
/// One line, because the notice of a finished command is its last line and must say what was
/// saved. Where a line about the host follows, the saved line leaves out that viewers can
/// join over Tailscale only: the Host tab's own line says it, and with it the notice would
/// not fit the smallest window.
pub fn lan_hosting_line(printed: &[String]) -> Vec<String> {
    const TAILSCALE_ONLY: &str = " Viewers can join over Tailscale only.";
    let Some((saved, host)) = printed.split_first() else {
        return Vec::new();
    };
    let saved = match host {
        [] => saved.as_str(),
        _ => saved.strip_suffix(TAILSCALE_ONLY).unwrap_or(saved),
    };
    let said: Vec<&str> = std::iter::once(saved)
        .chain(host.iter().map(String::as_str))
        .collect();
    vec![in_lan_words(&said.join(" "))]
}

/// What the notice says, with the interface's own keys, when a Windows background start could
/// not take its host out of the job this interface runs in. The CLI's note about that comes
/// before its last line, and the notice of a finished command is otherwise that last line,
/// which says only that hosting continues. Ending a scheduled task leaves the processes its
/// action started running (seen on Windows 11), so only software that ends the job's processes
/// stops such a host. Its keys name their tab because `/host detach` runs from any tab and `d`
/// on the Devices tab ends a session. Short enough for three rows of an 80-column screen.
#[cfg(target_os = "windows")]
const KEPT_IN_JOB: &str = "Hosting continues inside this interface's job (such as a scheduled task's): ending the task leaves it running, ending every process in the job stops it. For a host outside the job, on the Host tab stop hosting (x), then press d.";

/// The notice for a command whose output says that its background host stays in the job
/// this interface runs in. The note is looked for as the capture keeps a line.
#[cfg(target_os = "windows")]
pub fn kept_in_job(printed: &[String]) -> Option<&'static str> {
    let note = safe_line(rdx_windows_lifetime::JobPlacement::Inside.note()?);
    printed.contains(&note).then_some(KEPT_IN_JOB)
}

/// Only a Windows background start can leave its host inside a job.
#[cfg(not(target_os = "windows"))]
pub fn kept_in_job(_printed: &[String]) -> Option<&'static str> {
    None
}

/// Runs a command here, in the interface's process: a Linux background start in it stops
/// when the interface is asked to end, and keeps the interface's own signal handlers.
#[cfg(target_os = "linux")]
fn in_interface<T>(run: impl FnOnce() -> T) -> T {
    crate::linux_host::with_interface_stop(super::terminal::termination_requested, run)
}

#[cfg(not(target_os = "linux"))]
fn in_interface<T>(run: impl FnOnce() -> T) -> T {
    run()
}

/// The command worker's job. `argv` was already accepted by the parser in the reducer.
pub fn execute(argv: &[String]) -> CommandOutcome {
    let mut output = OutputBuffer::new();
    let result = match crate::parse(argv) {
        // A code the command asked for would be printed into this buffer, where nobody sees it.
        Ok(action) => in_interface(|| {
            crate::run_with(
                action,
                &mut output,
                None,
                host_banner::Invitations::Withhold,
            )
        }),
        Err(message) => Err(message.to_string()),
    };
    in_interface_words(argv, CommandOutcome::capture(output, result))
}

/// `text` with the commands that `rdx quality` names to type in a terminal in the
/// interface's own: the palette runs the same words after a `/`.
fn in_quality_words(text: &str) -> String {
    text.replace("rdx quality", "/quality")
        .replace("rdx devices", "/devices")
}

/// `text` with the `rdx auth` commands it names in the interface's own spelling.
fn in_auth_words(text: &str) -> String {
    text.replace("rdx auth ", "/auth ")
}

/// `L` and `/host lan on|off` run `rdx host lan on|off`, whose lines name commands that are
/// typed in a terminal, also where a save that failed says what the host did; `M` and `A`
/// are worded the same way for the settings they save. Every other command's lines stay as
/// the CLI prints them.
fn in_interface_words(argv: &[String], mut outcome: CommandOutcome) -> CommandOutcome {
    use crate::{host_audio::Command::Set, Action::HostAudio};
    use crate::{
        host_lan::Command::Hosting, host_media::Command::InsideTailscale, Action::HostLan,
        Action::HostMedia,
    };
    match crate::parse(argv) {
        Ok(HostLan(Hosting { .. })) => {
            outcome.lines = lan_hosting_line(&outcome.lines);
            outcome.error = outcome.error.map(|failure| in_lan_words(&failure));
        }
        // `/quality`'s answers name the command that fixes what they say, and `rdx quality`
        // is not typed in the interface.
        Ok(crate::Action::Quality(_)) => {
            outcome.lines = outcome
                .lines
                .iter()
                .map(|line| in_quality_words(line))
                .collect();
            outcome.error = outcome.error.map(|failure| in_quality_words(&failure));
        }
        // The account's answers, and those of its guest links, name `rdx auth` commands,
        // which are typed after a `/` here (`/auth login` is the account card).
        Ok(crate::Action::Auth(_) | crate::Action::HostGuestLinks(_)) => {
            outcome.lines = outcome
                .lines
                .iter()
                .map(|line| in_auth_words(line))
                .collect();
            outcome.error = outcome.error.map(|failure| in_auth_words(&failure));
        }
        // `M` and `/host media inside-tailscale on|off`, in the same way.
        Ok(HostMedia(InsideTailscale { .. })) => {
            outcome.lines = media_route_line(&outcome.lines);
            outcome.error = outcome.error.map(|failure| in_media_words(&failure));
        }
        // `A` and `/host audio on|off`, in the same way.
        Ok(HostAudio(Set { .. })) => {
            outcome.lines = sound_line(&outcome.lines);
            outcome.error = outcome.error.map(|failure| in_sound_words(&failure));
        }
        // `V` and `/host mic [status|on|off|install|uninstall]`.
        Ok(crate::Action::HostMic(crate::host_mic::Command::Set { .. })) => {
            outcome.lines = mic_line(&outcome.lines);
            outcome.error = outcome.error.map(|failure| in_mic_words(&failure));
        }
        Ok(crate::Action::HostMic(_)) => {
            outcome.lines = outcome
                .lines
                .iter()
                .map(|line| in_mic_words(line))
                .collect();
            outcome.error = outcome.error.map(|failure| in_mic_words(&failure));
        }
        // `P` and `/host p2p on|off`, in the same way.
        Ok(crate::Action::HostP2p(crate::host_p2p::Command::Set { .. })) => {
            outcome.lines = p2p_line(&outcome.lines);
            outcome.error = outcome.error.map(|failure| in_p2p_words(&failure));
        }
        // `/host web`'s answers name `rdx host web` and `rdx auth login`.
        Ok(crate::Action::HostWeb(_)) => {
            let in_words = |text: &str| in_auth_words(text).replace("rdx host web", "/host web");
            outcome.lines = outcome.lines.iter().map(|line| in_words(line)).collect();
            outcome.error = outcome.error.map(|failure| in_words(&failure));
        }
        // `/update --check` says to run the update, which is typed here as `/update`.
        Ok(crate::Action::Update(_)) => {
            let in_words = |text: &str| text.replace("rdx update", "/update");
            outcome.lines = outcome.lines.iter().map(|line| in_words(line)).collect();
            outcome.error = outcome.error.map(|failure| in_words(&failure));
        }
        _ => {}
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The notice of a finished command is its last line, so the switch of the media route
    /// says on one line what was saved and what the running host did, without the sentence
    /// about LAN hosting, and with the interface's own command where the CLI names one to
    /// type in a terminal. A host that was not seen to follow the setting makes it a
    /// warning, and a host that follows it, or none, does not.
    #[test]
    fn the_media_route_switch_is_one_line_in_the_interfaces_words() {
        use crate::host_media::{NOT_CONFIRMED, NOT_FOLLOWED, OLDER_HOST, SCOPE};
        const SAVED: &str = "Synthetic saved line.";
        // Any other line about the host, as the one about a host that follows the setting.
        const FOLLOWED: &str = "Synthetic line about a host that follows.";
        let printed = |host: Option<&str>| {
            let saved = format!("{SAVED} {SCOPE}");
            let lines = std::iter::once(saved).chain(host.map(str::to_owned));
            media_route_line(&lines.collect::<Vec<_>>())
        };
        // With no host the sentence about LAN hosting goes too: the tab says it.
        for (host, said, is_warning) in [
            (None, SAVED.to_owned(), false),
            (Some(FOLLOWED), format!("{SAVED} {FOLLOWED}"), false),
            (Some(NOT_FOLLOWED), format!("{SAVED} {NOT_FOLLOWED}"), true),
            (Some(OLDER_HOST), format!("{SAVED} {OLDER_HOST}"), true),
            (
                Some(NOT_CONFIRMED),
                format!("{SAVED} {MEDIA_NOT_CONFIRMED_HERE}"),
                true,
            ),
        ] {
            let line = printed(host);
            assert_eq!(line, [said], "{host:?}");
            assert_eq!(is_media_unconfirmed(&line), is_warning, "{host:?}");
            assert!(!line[0].contains("rdx host"), "{line:?}");
        }
    }

    /// The notice of a finished command is its last line, so the sound switch says on one
    /// line what was saved and what the running host did, without the sentence about who
    /// may join, and with the interface's own command where the CLI names one to type in
    /// a terminal. A host that was not seen to follow the setting makes it a warning, and a
    /// host that follows it, or none, does not.
    #[test]
    fn the_sound_switch_is_one_line_in_the_interfaces_words() {
        use crate::host_audio::{NOT_CONFIRMED, NOT_FOLLOWED, OLDER_HOST, SCOPE};
        const SAVED: &str = "Synthetic saved line.";
        const FOLLOWED: &str = "Synthetic line about a host that follows.";
        const AFTER_START: &str = "Whether a host that starts now follows this setting is not known yet: run rdx host audio once one runs.";
        let printed = |host: Option<&str>| {
            let saved = format!("{SAVED} {SCOPE}");
            let lines = std::iter::once(saved).chain(host.map(str::to_owned));
            sound_line(&lines.collect::<Vec<_>>())
        };
        for (host, said, is_warning) in [
            (None, SAVED.to_owned(), false),
            (Some(FOLLOWED), format!("{SAVED} {FOLLOWED}"), false),
            (Some(NOT_FOLLOWED), format!("{SAVED} {NOT_FOLLOWED}"), true),
            (Some(OLDER_HOST), format!("{SAVED} {OLDER_HOST}"), true),
            (
                Some(NOT_CONFIRMED),
                format!("{SAVED} The running host has not confirmed the change. Run /host audio to check."),
                true,
            ),
            (
                Some(AFTER_START),
                format!("{SAVED} Whether a host that starts now follows this setting is not known yet: run /host audio once one runs."),
                false,
            ),
        ] {
            let line = printed(host);
            assert_eq!(line, [said], "{host:?}");
            assert_eq!(is_sound_unconfirmed(&line), is_warning, "{host:?}");
            assert!(!line[0].contains("rdx host"), "{line:?}");
        }
    }

    /// `A` and `/host audio on|off` run `rdx host audio on|off`, whose failure names the
    /// command too. The words of a save that failed go through the same rewording.
    #[test]
    fn the_sound_switch_runs_through_the_interfaces_wording_in_a_line_and_in_a_failure() {
        use crate::host_audio::{NOT_CONFIRMED, SCOPE};
        let argv = ["host", "audio", "off"].map(String::from);
        let lines = format!("Saved: a host that goes by this setting shares no sound. {SCOPE}");
        let failure = format!(
            "Could not save the sound sharing setting: synthetic. Saved now: off. {NOT_CONFIRMED}"
        );
        let shown = in_interface_words(&argv, outcome(&lines, Err(failure)));
        assert_eq!(
            shown.lines,
            ["Saved: a host that goes by this setting shares no sound."]
        );
        let failure = shown.error.unwrap();
        assert!(failure.ends_with("Run /host audio to check."), "{failure}");
        assert!(!failure.contains("rdx "), "{failure}");
    }

    /// `P` and `/host p2p on|off` run `rdx host p2p on|off`, whose answer is collapsed to one
    /// line without the scope sentence and reworded from `rdx host p2p` to `/host p2p`.
    #[test]
    fn the_p2p_switch_is_one_line_in_the_interfaces_words_and_flags_unconfirmed_hosts() {
        use rdx_words::guest::host_p2p::{
            FOLLOWED_ON, NOT_CONFIRMED, NOT_FOLLOWED, OLDER_HOST, SAVED_ON, SCOPE,
        };
        let printed = |host: Option<&str>| {
            let saved = format!("{SAVED_ON} {SCOPE}");
            let lines = std::iter::once(saved).chain(host.map(str::to_owned));
            p2p_line(&lines.collect::<Vec<_>>())
        };
        for (host, said, is_warning) in [
            (None, SAVED_ON.to_owned(), false),
            (Some(FOLLOWED_ON), format!("{SAVED_ON} {FOLLOWED_ON}"), false),
            (
                Some(NOT_FOLLOWED),
                format!("{SAVED_ON} {NOT_FOLLOWED}"),
                true,
            ),
            (Some(OLDER_HOST), format!("{SAVED_ON} {OLDER_HOST}"), true),
            (
                Some(NOT_CONFIRMED),
                format!(
                    "{SAVED_ON} The running host has not confirmed the change. Run /host p2p to check."
                ),
                true,
            ),
        ] {
            let line = printed(host);
            assert_eq!(line, [said], "{host:?}");
            assert_eq!(is_p2p_unconfirmed(&line), is_warning, "{host:?}");
            assert_eq!(is_setting_unconfirmed(&line), is_warning, "{host:?}");
            assert!(!line[0].contains("rdx host"), "{line:?}");
        }
        let argv = ["host", "p2p", "on"].map(String::from);
        let lines = format!("{SAVED_ON} {SCOPE}");
        let failure = format!("Could not save direct peer-to-peer: synthetic. {NOT_CONFIRMED}");
        let shown = in_interface_words(&argv, outcome(&lines, Err(failure)));
        assert_eq!(shown.lines, [SAVED_ON]);
        let failure = shown.error.unwrap();
        assert!(failure.ends_with("Run /host p2p to check."), "{failure}");
        assert!(!failure.contains("rdx "), "{failure}");
    }

    fn outcome(text: &str, result: Result<(), String>) -> CommandOutcome {
        let mut output = OutputBuffer::new();
        output.write_all(text.as_bytes()).unwrap();
        CommandOutcome::capture(output, result)
    }

    #[test]
    fn the_lines_the_host_banner_writes_for_a_pairing_code_never_survive() {
        for replaces in [false, true] {
            let mut output = OutputBuffer::new();
            writeln!(output, "  Over Tailscale:          rdx join synthetic").unwrap();
            host_banner::write_code(&mut output, b"ABCD2345", replaces).unwrap();
            writeln!(output, "Hosting in the background.").unwrap();
            let outcome = CommandOutcome::capture(output, Ok(()));
            assert!(outcome.was_redacted, "replaces={replaces}");
            assert_eq!(
                outcome.lines,
                [
                    "  Over Tailscale:          rdx join synthetic",
                    "Hosting in the background."
                ]
            );
            assert!(!outcome.lines.join("\n").contains("ABCD"));
        }
    }

    #[test]
    fn a_code_inside_an_error_is_removed_too() {
        let mut written = Vec::new();
        host_banner::write_code(&mut written, b"ABCD2345", false).unwrap();
        let message = format!("Failed.\n{}", String::from_utf8(written).unwrap());
        let failed = outcome("", Err(message));
        assert!(failed.was_redacted);
        assert_eq!(failed.error.as_deref(), Some("Failed."));
    }

    #[test]
    fn output_is_cleaned_of_control_characters_and_blank_lines() {
        let done = outcome("first\u{1b}[31m line\r\n\n\u{202e}second\n", Ok(()));
        assert_eq!(done.lines, ["first[31m line", "second"]);
        assert!(!done.was_redacted && done.error.is_none());
    }

    #[test]
    fn a_failure_keeps_the_commands_own_text() {
        let failed = outcome("partial\n", Err("Host could not start.\nTry again.".into()));
        assert_eq!(failed.lines, ["partial"]);
        assert_eq!(
            failed.error.as_deref(),
            Some("Host could not start. Try again.")
        );
    }

    /// The CLI's lines about the running host name commands that are typed in a terminal.
    /// The interface says each with its own keys, on the line that says what was saved.
    /// Of a host that began to listen it keeps only that: where a pairing code is had is
    /// added by the reducer, which knows who keeps the host alive.
    #[test]
    fn a_saved_lan_setting_is_one_line_that_names_the_keys_of_the_interface() {
        use crate::host_lan::{
            LISTENING_CODE_HINT, LISTENING_OWNER_HINT, NOT_CONFIRMED_OFF, NOT_CONFIRMED_ON,
            RUNNING_HOST_KEEPS,
        };
        const ON: &str = "LAN hosting is on for this and later host starts.";
        const OFF: &str = "LAN hosting is off for this and later host starts. Viewers can join over Tailscale only.";
        const LISTENS: &str = "The running host is listening on this network now.";
        let said = |printed: &[&str]| {
            let printed: Vec<String> = printed.iter().map(ToString::to_string).collect();
            lan_hosting_line(&printed).join("\n")
        };
        assert_eq!(said(&[ON]), ON);
        assert_eq!(said(&[OFF]), OFF);
        assert_eq!(said(&[]), "");
        for (printed, end) in [
            (RUNNING_HOST_KEEPS, "stop hosting (x) and start it again."),
            (LISTENING_CODE_HINT, LISTENS),
            (LISTENING_OWNER_HINT, LISTENS),
            (NOT_CONFIRMED_ON, "/host lan on checks again."),
            (NOT_CONFIRMED_OFF, "/host lan off checks again."),
        ] {
            let line = said(&[ON, printed]);
            assert!(line.starts_with(ON) && line.ends_with(end), "{line}");
            assert!(!line.contains("rdx ") && !line.contains('\n'), "{line}");
            // A save that failed says what the host did in the same words.
            let failed = CommandOutcome {
                lines: Vec::new(),
                error: Some(format!("Synthetic failure. Saved now: on. {printed}")),
                was_redacted: false,
            };
            let argv = ["host", "lan", "on"].map(String::from);
            let failure = in_interface_words(&argv, failed).error.unwrap();
            assert!(failure.starts_with("Synthetic failure. Saved now: on. The running host"));
            assert!(
                failure.ends_with(end) && !failure.contains("rdx "),
                "{failure}"
            );
        }
        // What the Host tab's own line says is left out where the host's line needs the room.
        let stopped = "The running host stopped listening on this network.";
        let expected = format!("LAN hosting is off for this and later host starts. {stopped}");
        assert_eq!(said(&[OFF, stopped]), expected);
    }

    /// The answers of `rdx quality` that name a command to run say the interface's command,
    /// in a line and in a failure alike, and another command's words stay as they are.
    #[test]
    fn the_quality_answers_name_the_interfaces_commands() {
        let argv: Vec<String> = ["quality", "reset", "Ghost"].map(String::from).to_vec();
        let said = "No listed device is called Ghost. Run rdx quality to see the remembered settings, or rdx devices for the saved pairings.";
        let failure = "Nothing was changed. rdx quality reset --all replaces the file.";
        let shown = in_interface_words(&argv, outcome(said, Err(failure.to_owned())));
        assert_eq!(
            shown.lines,
            ["No listed device is called Ghost. Run /quality to see the remembered settings, or /devices for the saved pairings."]
        );
        assert_eq!(
            shown.error.as_deref(),
            Some("Nothing was changed. /quality reset --all replaces the file.")
        );
        let other: Vec<String> = ["viewer"].map(String::from).to_vec();
        assert_eq!(
            in_interface_words(&other, outcome(said, Ok(()))).lines,
            [said]
        );
    }

    /// `/auth status` says to sign in with the interface's command, not the terminal's; the
    /// device list and the guest links name the interface's commands in the same way.
    #[test]
    fn the_account_answers_name_the_interfaces_commands() {
        let argv: Vec<String> = ["auth", "status"].map(String::from).to_vec();
        let said = rdx_words::account::status::signed_out(crate::auth_cmd::LOGIN);
        let shown = in_interface_words(&argv, outcome(&said, Ok(())));
        let expected = rdx_words::account::status::signed_out(super::super::account::LOGIN);
        assert_eq!(shown.lines, [expected]);
        let argv: Vec<String> = ["auth", "devices"].map(String::from).to_vec();
        let shown = in_interface_words(&argv, outcome(rdx_words::account::devices::HINT, Ok(())));
        assert_eq!(
            shown.lines,
            ["Sign one out with /auth revoke <id>, or all the others with /auth revoke --others."]
        );
        let argv: Vec<String> = ["auth", "revoke", "0a1b2c3d"].map(String::from).to_vec();
        let refused = Err(rdx_words::account::devices::THIS_ONE.to_owned());
        let shown = in_interface_words(&argv, outcome("", refused));
        assert_eq!(
            shown.error.as_deref(),
            Some("That's this computer. Use /auth logout to sign it out.")
        );
        let argv: Vec<String> = ["host", "guest", "list"].map(String::from).to_vec();
        let ended = Err(rdx_words::guest::account_sign_in_ended(
            crate::auth_cmd::LOGIN,
        ));
        let shown = in_interface_words(&argv, outcome("", ended));
        let expected = rdx_words::guest::account_sign_in_ended(super::super::account::LOGIN);
        assert_eq!(shown.error, Some(expected));
    }

    #[test]
    fn the_buffer_is_bounded_and_keeps_its_allocation() {
        let mut output = OutputBuffer::new();
        let address = output.bytes.as_ptr();
        let chunk = vec![b'x'; MAX_OUTPUT / 2 + 1];
        assert_eq!(output.write(&chunk).unwrap(), chunk.len());
        assert_eq!(output.write(&chunk).unwrap(), chunk.len());
        assert_eq!(output.bytes.len(), MAX_OUTPUT);
        assert_eq!(output.bytes.as_ptr(), address);
    }

    #[test]
    fn a_flood_of_lines_is_capped() {
        let flood = "line\n".repeat(MAX_LINES + 50);
        assert_eq!(outcome(&flood, Ok(())).lines.len(), MAX_LINES);
    }

    #[test]
    fn a_version_command_runs_through_the_real_dispatcher() {
        let done = execute(&["--version".to_string()]);
        assert!(done.error.is_none());
        assert!(done.lines.join(" ").contains(env!("CARGO_PKG_VERSION")));
        let rejected = execute(&["nonsense".to_string()]);
        assert!(rejected.error.is_some());
    }
}
