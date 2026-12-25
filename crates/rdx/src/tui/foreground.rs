//! Hosting this computer from the interface itself: the host runs for as long as the interface
//! does, the way `rdx host` runs for as long as its terminal. The reducer half is the same on
//! every platform; macOS, and Windows with a host catalog, each have a worker that starts one.
//!
//! The lease that proves ownership stays in the worker. Nothing here, in `State`, a message or
//! an effect, ever holds it.
use super::app::{reload_host, Effect};
use super::commands::MAX_LINES;
use super::host_code;
use super::host_status::{HostMode, HostStatus};
use super::join;
use super::media_route;
use super::model::Tone;
use super::overlays::{is_busy, set_host_mic, set_lan_hosting, set_media_route, set_sound_sharing};
use super::palette::Flags;
use super::quit;
use super::state::{
    CodeAfterLan, Foreground, LanClaim, LogEntry, Overlay, OwnCode, Reload, ReportedLine,
    RunningCommand, State,
};
use crate::discovery::{safe_line, safe_text};
use crate::host_lan::Answer;
use rdx_session::access::LanState;
use std::time::Duration;

/// Whether this build can host from the interface.
pub const CAN_START: bool = cfg!(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
));
/// Whether a host started here can be handed to the background while it runs. A macOS host
/// can: the background start adopts its lease. A Windows host can where its lease allows it:
/// `rdx host --detach`'s background owner takes the lease over, unless the interface runs in a
/// Windows job that could end the host with it (`own_host_moves`). Linux has no background
/// host to hand it to.
pub const CAN_MOVE_TO_BACKGROUND: bool = cfg!(any(target_os = "macos", target_os = "windows"));
/// Whether a start at sign-in takes over the host started here, as a macOS one does. A Windows
/// one starts a host of its own, which cannot start beside this one.
pub(super) const STARTUP_ADOPTS_OWN_HOST: bool = cfg!(target_os = "macos");
/// Whether a start beside a background host asks that host for a code, as `rdx host` does
/// there on macOS. On Windows `c` asks it.
const START_ASKS_BACKGROUND_HOST: bool = cfg!(target_os = "macos");

/// How long a quit waits for the host to confirm that it stopped. A stop that is confirmed
/// takes a few seconds; one that is not can take far longer, and then the interface leaves
/// with an error and the operating system ends the host with it.
#[cfg(not(target_os = "macos"))]
pub const STOP_DEADLINE: Duration = Duration::from_secs(60);
/// A macOS start cannot be interrupted while it waits for the host to launch and answer (up
/// to 65 s), so a quit during it waits that long.
#[cfg(target_os = "macos")]
pub const STOP_DEADLINE: Duration = Duration::from_secs(70);
/// A code lasts two minutes; the host's terminal replaces it this long after showing it.
const CODE_RENEW_AFTER: Duration = Duration::from_secs(110);
/// How the notice about a used-up code says to ask for a new one, and to reset the attempts.
const CODE_KEY: &str = "Press c";
const RESET_COMMAND: &str = "/host lan reset-attempts";
const CODE_RETRY: Duration = Duration::from_secs(3);
const CODE_RETRY_SLOW: Duration = Duration::from_secs(30);
/// Failed code requests in a row before the person is told and the retries slow down.
const CODE_ATTEMPTS: u8 = 3;

/// What the activity log calls a host started here.
const LABEL: &str = "host up";
const STOPPING: &str = "Stopping hosting…";
const STOPPED: &str = "Hosting stopped. Cleanup confirmed.";
const ENDED_WITH_PROCESS: &str =
    "Hosting stopped. Capture cleanup was not confirmed; it ended with the host process.";
const NOT_STARTED: &str = "Hosting was not started.";
const HOST_STOPPED: &str = "The host stopped, so its pairing code no longer works.";
const LAN_CLOSED: &str =
    "The host stopped listening on this network, so its pairing code no longer works.";
pub(super) const STILL_STARTING: &str = "The host is still starting. Try again in a moment.";
const CODE_ASKED: &str = "Asking the host for a pairing code…";
pub(super) const CODE_ON_ITS_WAY: &str = "A pairing code request is already running.";
const HOST_RESTARTED: &str =
    "The host restarted after permission setup, so its pairing code no longer works.";
const BACKGROUND_REFUSED: &str =
    "This interface is hosting. Stop it (x) before hosting in the background or at sign-in.";
const STARTUP_REMOVAL_REFUSED: &str =
    "This interface is hosting. Stop it (x) before removing sign-in startup.";
const CLEANUP_UNCONFIRMED: &str =
    "Hosting did not confirm that it stopped. Check that no RDX host is left running.";
const MOVED_TO_BACKGROUND: &str = "Hosting continues in the background.";
pub(super) const MOVING_TO_BACKGROUND: &str = "Moving hosting to the background…";
const KEPT_IN_BACKGROUND: &str =
    "Hosting was moved to the background and continues. Run rdx host down to stop it.";
const BACKGROUND_HAS_CODE: &str =
    "RDX is already hosting this computer in the background. Asking it for a new pairing code…";
/// The labels of the commands that hand a running host to the background.
const BACKGROUND_STARTS: [&str; 2] = ["host detach", "host daemon"];
const ONE_SETTING_AT_A_TIME: &str = "A host runs in the background. Save one setting at a time: /host lan, /host media inside-tailscale, /host audio and /host mic, or L, M, A and V on the Host tab.";
const ANOTHER_HOST_RUNS: &str = "RDX is already hosting this computer, so a second host was not started. The Host tab shows it and the addresses to join it at.";

/// What the worker is asked to do. It carries nothing that proves ownership.
#[derive(Debug, PartialEq, Eq)]
pub enum ForegroundCommand {
    #[cfg_attr(
        not(any(
            target_os = "macos",
            target_os = "linux",
            all(target_os = "windows", feature = "windows-host-catalog")
        )),
        allow(dead_code)
    )]
    Start {
        run: u64,
        /// The settings to save before the host starts, those that were asked for.
        flags: Flags,
    },
    Stop,
}

/// How hosting from here ended when nothing went wrong.
// Only the worker reports, and not every build has one.
#[cfg_attr(
    not(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-host-catalog")
    )),
    allow(dead_code)
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// The host stopped and confirmed its cleanup.
    Stopped,
    /// The host answered a stop asked for here with its cleanup pending and then exited: only
    /// its capture cleanup was unconfirmed, and the exit ended the capture.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    EndedWithProcess,
    /// Stopped by request before hosting began; nothing is left running.
    Cancelled,
    /// A background start took the host over. It runs on, and no longer depends on this
    /// interface.
    #[cfg_attr(not(any(target_os = "macos", target_os = "windows")), allow(dead_code))]
    Transferred,
}

/// Why hosting from here ended when something did go wrong.
#[cfg_attr(
    not(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-host-catalog")
    )),
    allow(dead_code)
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// Another host answered when this one was about to start, so none was started. The last
    /// read had not seen it: it came before the first read, or found the host busy.
    AnotherHost,
    /// The reason in the host start's own words. Not yet cleaned.
    Other(String),
}

impl From<&str> for Failure {
    fn from(reason: &str) -> Self {
        Self::Other(reason.to_owned())
    }
}

/// What the worker reports about the host it started.
#[cfg_attr(
    not(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-host-catalog")
    )),
    allow(dead_code)
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForegroundEvent {
    /// The host runs and this interface holds its lease. `can_move`: the lease can be handed
    /// to the background while the host runs (`CAN_MOVE_TO_BACKGROUND`, and on Windows no job
    /// around the interface that could end the host with it).
    Leased {
        can_move: bool,
    },
    /// A permission restart replaced the host under the same lease: the new host has a new
    /// instance and none of the codes the earlier one issued.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Restarted,
    /// One line of what the host start reports: how to join, and advice. Not yet cleaned.
    Line(String),
    /// Such a line that says where LAN hosting stood when it was reported.
    LanLine(String, LanClaim),
    Ended(Result<End, Failure>),
}

/// Why a host cannot be started from here now: this interface already hosts, or another host
/// runs, and a second one cannot start beside it. A background host is joined at the addresses
/// the Host tab already shows. Until a read has said whether a host runs, nothing is started
/// either: the start would fail against a host the tab is about to show.
#[cfg_attr(
    not(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-host-catalog")
    )),
    allow(dead_code)
)]
fn start_refusal(state: &State) -> Option<&'static str> {
    const ALREADY_OWNED: &str =
        "This interface is already hosting. Stop it with x on the Host tab.";
    const BACKGROUND_RUNS: &str = "RDX is already hosting this computer in the background. The Host tab shows the addresses to join it at.";
    const OTHER_HOST_RUNS: &str =
        "RDX is already hosting this computer. Stop it first (x on the Host tab).";
    if state.foreground.is_owned() {
        return Some(ALREADY_OWNED);
    }
    match &state.host {
        HostStatus::Hosting(info) if info.mode == HostMode::Native => Some(BACKGROUND_RUNS),
        HostStatus::Hosting(_) => Some(OTHER_HOST_RUNS),
        HostStatus::Checking => Some(host_code::CHECKING),
        HostStatus::Unreachable(_) => Some(host_code::UNREADABLE),
        HostStatus::NotHosting => None,
    }
}

/// `h` on the Host tab and `/host up`. Also refused while a command runs. `flags` are the
/// settings to save first (the worker saves the sound setting, then the media route, then
/// LAN hosting, as the CLI does); `shows_qr` opens the code cards with their QR code.
#[cfg_attr(
    not(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-host-catalog")
    )),
    allow(dead_code)
)]
pub fn start(state: &mut State, flags: Flags, shows_qr: bool) -> Vec<Effect> {
    if state.is_shutting_down() {
        return Vec::new();
    }
    if is_background_host_asked(state) {
        return renew_background_code(state, flags, shows_qr);
    }
    if let Some(reason) = start_refusal(state) {
        state.notify(reason, Tone::Warn);
        return Vec::new();
    }
    if is_busy(state) {
        return Vec::new();
    }
    state.foreground_runs += 1;
    let run = state.foreground_runs;
    state.foreground = Foreground::Starting { run };
    state.is_transfer_pending = false;
    state.own_host_moves = false;
    state.foreground_lines.clear();
    state.shows_qr = shows_qr;
    // The worker saves this setting before it starts the host. The Host tab says so at once;
    // until the host is up `L` is refused, so nothing saves beside the worker.
    if flags.lan.is_some() {
        state.lan_hosting = flags.lan;
    }
    if let Some(enabled) = flags.media {
        state.media_route = Some(media_route::saved_as(enabled));
    }
    if let Some(enabled) = flags.audio {
        state.sound.saving(enabled);
    }
    if let Some(enabled) = flags.mic {
        state.mic.saving(enabled);
    }
    forget_code_schedule(state);
    state.notify("Starting hosting…", Tone::Muted);
    vec![Effect::Foreground(ForegroundCommand::Start { run, flags })]
}

/// Whether a start meets a background host that gives this interface a code: then the start
/// answers as `rdx host` does there, with a new code instead of a second host.
fn is_background_host_asked(state: &State) -> bool {
    let is_background =
        matches!(&state.host, HostStatus::Hosting(info) if info.mode == HostMode::Native);
    START_ASKS_BACKGROUND_HOST && is_background && !state.foreground.is_owned()
}

/// A start that came with a setting saves it first, as `rdx host up --lan`, `--audio` and
/// `--media-inside-tailscale` do beside a background host. What the running host does about
/// it is what the saved line says, and the code is asked for once the setting is saved and
/// the host was read again.
/// The interface runs one command at a time, so a start with more than one setting is turned
/// away before any is saved, rather than saving one of the flags.
fn renew_background_code(state: &mut State, flags: Flags, shows_qr: bool) -> Vec<Effect> {
    let saved = match (flags.lan, flags.media, flags.audio, flags.mic) {
        (None, None, None, None) => None,
        (Some(enabled), None, None, None) => Some(set_lan_hosting(state, enabled)),
        (None, Some(enabled), None, None) => Some(set_media_route(state, enabled)),
        (None, None, Some(enabled), None) => Some(set_sound_sharing(state, enabled)),
        (None, None, None, Some(enabled)) => Some(set_host_mic(state, enabled)),
        _ => {
            state.notify(ONE_SETTING_AT_A_TIME, Tone::Warn);
            return Vec::new();
        }
    };
    if let Some(effects) = saved {
        // A save that was refused has said why, and one that asks first is not a start.
        if !effects.is_empty() {
            state.shows_qr = shows_qr;
            state.code_after_lan = CodeAfterLan::Saving;
        }
        return effects;
    }
    state.shows_qr = shows_qr;
    let effects = host_code::request(state);
    // A request that was refused has said why.
    if !effects.is_empty() {
        state.notify(BACKGROUND_HAS_CODE, Tone::Muted);
    }
    effects
}

/// A command ended. If it saved the setting that a start beside a background host came
/// with, the code that start owes waits for the read of the host that follows.
pub fn lan_saved(state: &mut State, has_succeeded: bool) {
    if state.code_after_lan == CodeAfterLan::Saving {
        state.code_after_lan = if has_succeeded {
            CodeAfterLan::Reading
        } else {
            CodeAfterLan::NotOwed
        };
    }
}

/// A read of the host landed. If the code that a start beside a background host owes waited
/// for it, the host is asked now, where it has one to give. A host that no longer listens
/// on this network has none, and the notice about the saved setting has said so.
pub fn code_after_lan(state: &mut State) -> Vec<Effect> {
    if state.code_after_lan != CodeAfterLan::Reading {
        return Vec::new();
    }
    state.code_after_lan = CodeAfterLan::NotOwed;
    if host_code::target(state).is_err() {
        return Vec::new();
    }
    host_code::request(state)
}

/// The schedule starts afresh; a request still with the host stays marked so its late answer
/// is recognised.
fn forget_code_schedule(state: &mut State) {
    state.own_code = OwnCode {
        is_in_flight: state.own_code.is_in_flight,
        ..OwnCode::default()
    };
}

/// Asks the host started here to stop. Its end, with the cleanup result, arrives as an event.
pub fn stop(state: &mut State) -> Vec<Effect> {
    let run = match state.foreground {
        Foreground::Starting { run } | Foreground::Hosting { run } => run,
        Foreground::Idle | Foreground::Stopping { .. } => return Vec::new(),
    };
    state.foreground = Foreground::Stopping { run };
    forget_code_schedule(state);
    close_code_card(state, HOST_STOPPED);
    state.notify(STOPPING, Tone::Muted);
    vec![Effect::Foreground(ForegroundCommand::Stop)]
}

/// The CLI words that would act on the host this interface owns are answered here instead:
/// `host down` cannot stop a foreground host while sign-in startup is installed, a second
/// host cannot start in the background or at sign-in beside this one, removing sign-in
/// startup would stop this host outside its lease, or fail because it runs, and adding the
/// firewall rules would race the start that adds them. None when the words are not such.
pub fn take_over(state: &mut State, argv: &[String]) -> Option<Vec<Effect>> {
    match owned_words(state, argv)? {
        OwnedWords::Stop => Some(stop(state)),
        OwnedWords::Refused(reason) => {
            state.notify(reason, Tone::Warn);
            Some(Vec::new())
        }
    }
}

/// Whether the interface turns these words away while it hosts. Such words are answered
/// before any question about them is asked: a card that could only be refused is not shown.
pub fn is_refused(state: &State, argv: &[String]) -> bool {
    matches!(owned_words(state, argv), Some(OwnedWords::Refused(_)))
}

/// Whether `take_over` answers these words. Such words never reach the command worker, so
/// they are not held back while it runs another command: the host can always be stopped.
pub fn takes_over(state: &State, argv: &[String]) -> bool {
    owned_words(state, argv).is_some()
}

enum OwnedWords {
    Stop,
    Refused(&'static str),
}

fn owned_words(state: &State, argv: &[String]) -> Option<OwnedWords> {
    if !state.foreground.is_owned() {
        return None;
    }
    let words: Vec<&str> = argv.iter().map(String::as_str).collect();
    match words.as_slice() {
        // A stop would race the hand-over, and the host could come back after it.
        ["host", "down"] if is_handing_over(state) => {
            Some(OwnedWords::Refused(MOVING_TO_BACKGROUND))
        }
        ["host", "down"] => Some(OwnedWords::Stop),
        ["host", "--detach" | "--daemon", rest @ ..] => {
            let is_startup = words[1] == "--daemon" || rest.contains(&"--daemon");
            background_words(state, is_startup)
        }
        ["host", "--daemon-remove"] if !STARTUP_ADOPTS_OWN_HOST => {
            Some(OwnedWords::Refused(STARTUP_REMOVAL_REFUSED))
        }
        ["host", "allow-firewall"] => firewall_words(state),
        _ => None,
    }
}

/// A Windows host that is starting here adds the same rules itself first: a second change
/// beside it would race it, and ask for approval twice. Until a stop of that start ends, its
/// request may not yet be left for the next change to wait for, so the same holds then.
fn firewall_words(state: &State) -> Option<OwnedWords> {
    match state.foreground {
        Foreground::Starting { .. } => Some(OwnedWords::Refused(STILL_STARTING)),
        Foreground::Stopping { .. } => Some(OwnedWords::Refused(host_code::STOPPING)),
        Foreground::Hosting { .. } | Foreground::Idle => None,
    }
}

/// A background start beside the host this interface owns, `is_startup` for one at sign-in.
/// Where that start adopts the running host it goes ahead as the CLI command, once the host
/// has its lease, unless it is already stopping or its lease cannot move; elsewhere it is
/// refused.
fn background_words(state: &State, is_startup: bool) -> Option<OwnedWords> {
    if !CAN_MOVE_TO_BACKGROUND {
        return Some(OwnedWords::Refused(BACKGROUND_REFUSED));
    }
    if is_startup && !STARTUP_ADOPTS_OWN_HOST {
        return Some(OwnedWords::Refused(
            rdx_words::host::TUI_STARTUP_BESIDE_OWN_HOST,
        ));
    }
    match state.foreground {
        Foreground::Hosting { .. } if !state.own_host_moves => {
            Some(OwnedWords::Refused(rdx_words::host::TUI_HOST_KEPT_IN_JOB))
        }
        Foreground::Hosting { .. } | Foreground::Idle => None,
        Foreground::Starting { .. } => Some(OwnedWords::Refused(STILL_STARTING)),
        Foreground::Stopping { .. } => Some(OwnedWords::Refused(host_code::STOPPING)),
    }
}

/// Whether the host this interface runs can be handed to the background now: it runs, and
/// its lease can move.
pub fn can_move(state: &State) -> bool {
    CAN_MOVE_TO_BACKGROUND && state.foreground.is_hosting() && state.own_host_moves
}

/// "Keep hosting in the background" on the quit card: the background start adopts the host,
/// and the interface leaves once that command and the host's hand-over have both been
/// reported. None when it cannot be asked for now; the reason is then in the notice.
pub fn keep_and_quit(state: &mut State) -> Option<Vec<Effect>> {
    if !state.foreground.is_hosting() {
        let reason = match state.foreground {
            Foreground::Starting { .. } => STILL_STARTING,
            _ => host_code::STOPPING,
        };
        state.notify(reason, Tone::Warn);
        return None;
    }
    if !state.own_host_moves {
        state.notify(rdx_words::host::TUI_HOST_KEPT_IN_JOB, Tone::Warn);
        return None;
    }
    if is_busy(state) {
        return None;
    }
    state.quit_after_transfer = true;
    state.running = Some(RunningCommand {
        label: BACKGROUND_STARTS[0].into(),
        reload: Reload::Host,
    });
    state.notify(MOVING_TO_BACKGROUND, Tone::Muted);
    let argv = ["host", "--detach"].map(String::from).to_vec();
    Some(vec![Effect::RunCommand { argv }])
}

/// Leaves once the host was handed over and the command that asked for it has finished, in
/// whichever order the two were reported.
pub fn quit_if_transferred(state: &mut State) -> Vec<Effect> {
    let is_done = !state.foreground.is_owned() && state.running.is_none();
    if !(state.quit_after_transfer && is_done) {
        return Vec::new();
    }
    state.quit_after_transfer = false;
    join::begin_shutdown(state)
}

/// Whether a background start is taking over the host this interface runs: its command is
/// running, or it succeeded and the host has not yet said that it was taken over. A stop asked
/// for meanwhile would race that start: either the host is adopted first and runs on, or it
/// stops and the start launches another.
pub fn is_handing_over(state: &State) -> bool {
    let is_running = |run: &RunningCommand| is_background_start(&run.label);
    let is_asked = state.quit_after_transfer
        || state.is_transfer_pending
        || state.running.as_ref().is_some_and(is_running);
    CAN_MOVE_TO_BACKGROUND && state.foreground.is_hosting() && is_asked
}

fn is_background_start(label: &str) -> bool {
    BACKGROUND_STARTS.contains(&label)
}

/// The command `label` finished. A background start that succeeded beside the host this
/// interface runs has adopted it, and the lease says so only at its next renewal: the hand-over
/// stays marked until then. A quit that waited for the command to hand the host over leaves now
/// if the host has gone too; a signal or a lost terminal that met the hand-over stops a host
/// that was not taken over after all.
pub fn after_command(state: &mut State, label: &str, has_succeeded: bool) -> Vec<Effect> {
    if has_succeeded && is_background_start(label) && state.foreground.is_hosting() {
        state.is_transfer_pending = CAN_MOVE_TO_BACKGROUND;
    }
    if state.is_shutting_down() {
        return stop_for_quit(state);
    }
    quit_if_transferred(state)
}

/// What the host's own report says of the host this interface keeps alive. A macOS or Linux
/// host reports the lease of an interface as it does a terminal's, so the mode is set here, from
/// the start until the end is reported: the read can land before the lease does, and the
/// host is still this interface's while it stops. A Windows read already tells the two apart.
pub fn own_host(state: &State, mut status: HostStatus) -> HostStatus {
    let is_unix = cfg!(any(target_os = "macos", target_os = "linux"));
    if !(is_unix && state.foreground.is_owned()) {
        return status;
    }
    if let HostStatus::Hosting(info) = &mut status {
        if info.mode == HostMode::Terminal {
            info.mode = HostMode::Interface;
        }
    }
    status
}

pub fn on_event(state: &mut State, run: u64, event: ForegroundEvent) -> Vec<Effect> {
    // A report about an earlier start says nothing about this one.
    if state.foreground.run() != Some(run) {
        return Vec::new();
    }
    match event {
        ForegroundEvent::Leased { can_move } => leased(state, run, can_move),
        ForegroundEvent::Restarted => restarted(state),
        ForegroundEvent::Line(text) => line(state, &text, None),
        ForegroundEvent::LanLine(text, claim) => line(state, &text, Some(claim)),
        ForegroundEvent::Ended(result) => ended(state, result),
    }
}

fn leased(state: &mut State, run: u64, can_move: bool) -> Vec<Effect> {
    if matches!(state.foreground, Foreground::Starting { .. }) {
        state.foreground = Foreground::Hosting { run };
        state.own_host_moves = can_move;
        // The first code goes with the LAN hosting the host starts with, and is asked for
        // as soon as the host listens on this network. A host that starts without it owes
        // none: the read that would say so (`lan_read`) can land after `L` turned it on.
        let is_wanted = starts_with_lan(state);
        state.own_code.next_at = is_wanted.then_some(state.now);
        state.own_code.is_wanted = is_wanted;
        state.own_code.is_renewal = false;
    }
    reload_host(state)
}

/// Whether a host that starts now starts with LAN hosting: the setting as this interface
/// last read it, or as this start saved it (`start`).
fn starts_with_lan(state: &State) -> bool {
    state.lan_hosting == Some(true)
}

/// The host was replaced by a new one under the same lease. A card still open shows a code
/// only the earlier host took, so it closes, and the last read names a host that is gone: a
/// code that is still wanted is asked for again once a read has named the new one.
fn restarted(state: &mut State) -> Vec<Effect> {
    if !state.foreground.is_hosting() {
        return Vec::new();
    }
    if matches!(state.overlay, Some(Overlay::HostCode { is_own: true, .. })) {
        state.overlay = None;
        state.notify(HOST_RESTARTED, Tone::Warn);
    }
    forget_last_read(state);
    if state.own_code.is_wanted {
        state.own_code.next_at = Some(state.now);
        state.own_code.failures = 0;
        // The new host has opened no code yet, so its first is no renewal.
        state.own_code.is_renewal = false;
    }
    reload_host(state)
}

fn line(state: &mut State, text: &str, lan: Option<LanClaim>) -> Vec<Effect> {
    let text = safe_line(text);
    // A host can run for days and its addresses change: the newest lines are the true ones.
    if state.foreground_lines.len() >= MAX_LINES {
        state.foreground_lines.remove(0);
    }
    let reported = ReportedLine {
        text: text.clone(),
        lan,
    };
    state.foreground_lines.push(reported);
    // Every line is a notice as it arrives: off the Host tab nothing else says that a
    // device connected. Only a line about where the host listens gives way, and only to
    // the answer of a LAN switch: that answer says what the host did and what to press for
    // a code, and the line, which arrives a moment later, says the same of the host and
    // stays on the Host tab.
    if !(lan.is_some() && shows_lan_answer(state)) {
        state.notify(text, Tone::Muted);
    }
    // A line means the host's state moved on: it began to listen, or stopped.
    reload_host(state)
}

/// Whether the notice still shows the answer of a command that switched LAN hosting.
fn shows_lan_answer(state: &State) -> bool {
    let is_shown =
        |notice: &super::state::Notice| notice.is_lan_answer && state.now < notice.expires;
    state.notice.as_ref().is_some_and(is_shown)
}

/// The lines the host started here reported, as the Host tab shows them: without the lines
/// about where the host listens that are no longer so. The start reports such a line once,
/// so one that is left out is shown again when it is true again.
pub fn shown_lines(state: &State) -> Vec<&str> {
    let is_so = |line: &&ReportedLine| !line.lan.is_some_and(|claim| is_outdated(state, claim));
    let lines = state.foreground_lines.iter().filter(is_so);
    lines.map(|line| line.text.as_str()).collect()
}

/// Whether what a reported line said of where the host listens is no longer so. The line
/// that says LAN hosting is off also says to press `L` "to turn it on", and `L` turns
/// around what is saved: it goes with the saved setting as well as with a host that listens
/// on this network. A line that says how to join on this network stays while the host only
/// lost its address there, and goes once the host says that it closed LAN hosting. The
/// line that says the host listens nowhere goes with the first address it listens on again.
fn is_outdated(state: &State, claim: LanClaim) -> bool {
    let listens = matches!(&state.host, HostStatus::Hosting(info) if info.has_lan_endpoint);
    match claim {
        LanClaim::Off => listens || state.lan_hosting == Some(true),
        LanClaim::On => is_lan_closed(state),
        LanClaim::Nowhere => {
            matches!(&state.host, HostStatus::Hosting(info) if !info.endpoints.is_empty())
        }
    }
}

/// The code on an open card is void, for the `reason` the notice then gives.
fn close_code_card(state: &mut State, reason: &'static str) {
    if matches!(state.overlay, Some(Overlay::HostCode { .. })) {
        state.overlay = None;
        state.notify(reason, Tone::Warn);
    }
}

fn ended(state: &mut State, result: Result<End, Failure>) -> Vec<Effect> {
    let was_starting = matches!(state.foreground, Foreground::Starting { .. });
    let was_transferred = result == Ok(End::Transferred);
    state.foreground = Foreground::Idle;
    state.is_transfer_pending = false;
    forget_last_read(state);
    forget_code_schedule(state);
    // A host that was handed over runs on, and so does the code it issued.
    if !was_transferred {
        close_code_card(state, HOST_STOPPED);
        state.quit_after_transfer = false;
    }
    if matches!(state.overlay, Some(Overlay::QuitHosting(_))) {
        quit::close_host_card(state);
    }
    record_end(state, result, was_starting);
    state.finish_shutdown();
    let mut effects = reload_host(state);
    effects.extend(quit_if_transferred(state));
    effects
}

/// Says how hosting ended and moves what the host reported to the activity log.
fn record_end(state: &mut State, result: Result<End, Failure>, was_starting: bool) {
    let reported = std::mem::take(&mut state.foreground_lines);
    let mut lines: Vec<String> = reported.into_iter().map(|line| line.text).collect();
    let has_succeeded = result.is_ok();
    match result {
        Ok(End::Stopped) => state.notify(STOPPED, Tone::Good),
        Ok(End::EndedWithProcess) => {
            state.notify(ENDED_WITH_PROCESS, Tone::Warn);
            lines.push(ENDED_WITH_PROCESS.to_owned());
        }
        Ok(End::Cancelled) => state.notify(NOT_STARTED, Tone::Muted),
        Ok(End::Transferred) => lines.extend(transferred(state)),
        Err(failure) => lines.push(failed(state, failure, was_starting)),
    }
    let label = LABEL.into();
    state.record(LogEntry {
        label,
        has_succeeded,
        lines,
    });
}

/// The host runs on in the background. A quit that asked for that leaves in peace. Any other
/// quit was to stop the host, and a signal or a lost terminal cannot be asked: it leaves with
/// the reason and the command that stops the host.
fn transferred(state: &mut State) -> Option<String> {
    state.notify(MOVED_TO_BACKGROUND, Tone::Good);
    if !state.is_shutting_down() || state.quit_after_transfer {
        return None;
    }
    add_exit_error(state, KEPT_IN_BACKGROUND);
    Some(KEPT_IN_BACKGROUND.to_owned())
}

/// The last read can still show the host that just ended, as hosting or as stopping, and the
/// next one takes a moment. Until it lands nothing is known, so `h` and `c` do not act on a
/// host that is gone.
fn forget_last_read(state: &mut State) {
    if matches!(state.host, HostStatus::Hosting(_)) {
        state.host = HostStatus::Checking;
    }
}

/// Says why hosting ended, and makes a quit that was waiting for it leave with that reason.
/// Another host that kept this one from starting is no failure of the quit.
fn failed(state: &mut State, failure: Failure, was_starting: bool) -> String {
    let error = match failure {
        Failure::AnotherHost => {
            state.notify(ANOTHER_HOST_RUNS, Tone::Warn);
            return ANOTHER_HOST_RUNS.to_owned();
        }
        Failure::Other(error) => safe_text(&error),
    };
    let text = if was_starting {
        format!("Could not start hosting: {error}")
    } else {
        format!("Hosting ended: {error}")
    };
    if state.is_shutting_down() {
        add_exit_error(state, &text);
    }
    state.notify(text.clone(), Tone::Bad);
    text
}

fn add_exit_error(state: &mut State, text: &str) {
    state.exit_error = Some(match state.exit_error.take() {
        Some(earlier) => format!("{earlier} {text}"),
        None => text.to_owned(),
    });
}

/// `c` on a host this interface owns: asks at once, and again by itself before each code
/// expires, for as long as its card stays open.
pub fn ask_code(state: &mut State) -> Vec<Effect> {
    match state.foreground {
        Foreground::Hosting { .. } => {}
        Foreground::Starting { .. } => {
            state.notify(STILL_STARTING, Tone::Warn);
            return Vec::new();
        }
        Foreground::Idle | Foreground::Stopping { .. } => {
            state.notify(host_code::STOPPING, Tone::Warn);
            return Vec::new();
        }
    }
    if state.own_code.is_in_flight {
        // Its answer is wanted again, even if the card was closed while it was on its way, and
        // the person asked for a code: a renewal on its way that finds the last code used up
        // asks for one all the same.
        state.own_code.is_wanted = true;
        state.own_code.is_renewal = false;
        state.notify(CODE_ON_ITS_WAY, Tone::Warn);
        return Vec::new();
    }
    if let Err(reason) = host_code::target(state) {
        state.notify(reason, Tone::Warn);
        return Vec::new();
    }
    state.own_code.next_at = Some(state.now);
    state.own_code.is_wanted = true;
    state.own_code.failures = 0;
    state.own_code.is_renewal = false;
    state.notify(CODE_ASKED, Tone::Muted);
    request_due_code(state)
}

/// The request for a code that is due, once the host can issue one and the screen can show
/// it. A request made while a question is open would be dropped unseen, and the host closes
/// its pairing window for a code that was not shown, so it waits for the question instead. A
/// terminal too small to draw the card is waited for in the same way.
fn request_due_code(state: &mut State) -> Vec<Effect> {
    let code = state.own_code;
    let is_due = code.next_at.is_some_and(|at| state.now >= at);
    let can_ask = state.foreground.is_hosting() && !code.is_in_flight && !state.is_shutting_down();
    let can_show = !state.is_too_small() && host_code::can_show(state, true);
    if !(is_due && can_ask && can_show) {
        return Vec::new();
    }
    let Ok(instance) = host_code::target(state) else {
        return Vec::new();
    };
    // A card that lasted until its renewal held a code the host accepted as shown. One that
    // opened is not proof: the host can still fail to hear that it was.
    if matches!(state.overlay, Some(Overlay::HostCode { .. })) {
        state.own_code.failures = 0;
    }
    state.own_code.next_at = None;
    state.own_code.is_in_flight = true;
    if code.is_renewal {
        vec![Effect::RenewHostCode { instance }]
    } else {
        vec![Effect::RequestHostCode { instance }]
    }
}

/// An answer to a code request arrived. True when it answers a request this interface made
/// of its own host; that request is then over.
pub fn take_code_request(state: &mut State) -> bool {
    std::mem::take(&mut state.own_code.is_in_flight)
}

/// The card for a code of the host started here is on screen: the next code replaces it
/// shortly before this one expires, as the host's own terminal does.
pub fn code_opened(state: &mut State) {
    if !state.foreground.is_hosting() {
        return;
    }
    state.own_code.next_at = Some(state.now + CODE_RENEW_AFTER);
    state.own_code.is_renewal = true;
    // The card is the answer to "asking".
    let is_asking = |notice: &super::state::Notice| notice.text == CODE_ASKED;
    if state.notice.as_ref().is_some_and(is_asking) {
        state.notice = None;
    }
}

/// Whether a code of the host started here would still be shown: the host runs, and the
/// person has not closed its card since last asking.
pub fn wants_code(state: &State) -> bool {
    state.foreground.is_hosting() && state.own_code.is_wanted
}

/// The person closed the card, or something that needs the screen took it: no code is asked
/// for again until `c` is pressed, and one already on its way is not shown.
pub fn code_dismissed(state: &mut State) {
    state.own_code.next_at = None;
    state.own_code.is_wanted = false;
}

/// A renewal found the host's last code used up, and no code was asked for. Whoever used its
/// starts needed no code to do so, so nothing is asked for again by itself: the card of that
/// code closes, the notice says why and how to ask, and only `c` asks. A `c` pressed while the
/// renewal was on its way asks now.
pub fn code_limited(state: &mut State, limit: rdx_control::PairingLimit) -> Vec<Effect> {
    if !take_code_request(state) {
        return Vec::new();
    }
    let is_asked = state.own_code.is_wanted && !state.own_code.is_renewal;
    if matches!(state.overlay, Some(Overlay::HostCode { is_own: true, .. })) {
        state.overlay = None;
    }
    let line = crate::pairing_limit::line(limit, CODE_KEY, RESET_COMMAND);
    state.notify(line, Tone::Warn);
    state.own_code.is_renewal = false;
    if !is_asked {
        code_dismissed(state);
        return Vec::new();
    }
    state.own_code.next_at = Some(state.now);
    state.own_code.failures = 0;
    request_due_code(state)
}

/// Whether the last read is of a host that says it closed LAN hosting. A report can trail
/// its host by a moment, so its word is believed only while the host shows no address on
/// this network: `c` cannot have asked for a code then that this would take back.
fn is_lan_closed(state: &State) -> bool {
    let says_off = state.lan_running == Some(Answer::Follows(LanState::Off));
    let has_no_lan = matches!(&state.host, HostStatus::Hosting(info) if !info.has_lan_endpoint);
    says_off && has_no_lan
}

/// A read of the host landed. A host that closed LAN hosting took back the code it gave,
/// so a card that still shows one closes, whichever host it is.
///
/// The first code goes with the LAN hosting a host starts with, as the host's own rule has
/// it. A host that started without it owes none from its lease on (`leased`). One that
/// started with it and has since gone by a setting that is not on owes none either: LAN
/// hosting that is turned on later brings no code by itself, the switch says to press `c`,
/// and only `c` asks. A host also says off after a read of the setting that gave no
/// answer, and still owes its first code then, so the setting as this interface read it
/// has to be not on as well.
pub fn lan_read(state: &mut State) {
    if !is_lan_closed(state) {
        return;
    }
    close_code_card(state, LAN_CLOSED);
    if state.foreground.is_owned() && state.lan_hosting != Some(true) {
        code_dismissed(state);
    }
}

/// A request for a code did not produce one, or the card of one was closed by a failure
/// (`closed_own_card`). True when this interface's own host was asked, and then the request is
/// tried again while a code is still wanted: soon at first, and after a few failures in a row
/// once slowly and with a notice; then the count starts again, as it does for `rdx host`.
pub fn code_failed(state: &mut State, reason: &str, closed_own_card: bool) -> bool {
    let was_asked = take_code_request(state);
    if !(was_asked || closed_own_card) {
        return false;
    }
    if !wants_code(state) {
        return true;
    }
    state.own_code.failures += 1;
    let wait = if state.own_code.failures < CODE_ATTEMPTS {
        CODE_RETRY
    } else {
        state.own_code.failures = 0;
        let text = format!(
            "LAN pairing code is unavailable; hosting remains active and will retry. ({})",
            safe_text(reason)
        );
        state.notify(text, Tone::Warn);
        CODE_RETRY_SLOW
    };
    state.own_code.next_at = Some(state.now + wait);
    true
}

/// Called by `join::begin_shutdown`: leaving stops the host, and waits for it. A host that is
/// being handed to the background is waited for without a stop: its end, or the failure of
/// the command that hands it over (`after_command`), decides.
pub fn stop_for_quit(state: &mut State) -> Vec<Effect> {
    if is_handing_over(state) {
        return Vec::new();
    }
    match state.foreground {
        Foreground::Idle => Vec::new(),
        // Already asked; only the wait is left.
        Foreground::Stopping { .. } => Vec::new(),
        Foreground::Starting { .. } | Foreground::Hosting { .. } => stop(state),
    }
}

pub fn on_tick(state: &mut State) -> Vec<Effect> {
    let is_quit_overdue = state.shutdown.is_some_and(|deadline| state.now >= deadline);
    if is_quit_overdue && state.foreground.is_owned() {
        // The process ends without the host's answer, and the host ends with the process.
        state.foreground = Foreground::Idle;
        state.is_transfer_pending = false;
        forget_last_read(state);
        add_exit_error(state, CLEANUP_UNCONFIRMED);
        state.finish_shutdown();
        return Vec::new();
    }
    request_due_code(state)
}

#[cfg(target_os = "macos")]
pub use platform::Owned;
#[cfg(target_os = "linux")]
pub(crate) use platform::Owned;
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
))]
pub use worker::ForegroundHandle;

#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
))]
mod worker {
    use super::platform::{self, Owned};
    use super::{Flags, ForegroundCommand, ForegroundEvent};
    use crate::tui::app::Msg;
    use crate::tui::effects::panic_text;
    use crate::tui::state::LanClaim;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::Sender;
    use std::sync::{Arc, Mutex, PoisonError};
    use std::thread;

    /// The interface's end of the host it starts: one hosting thread at a time.
    pub struct ForegroundHandle {
        messages: Sender<Msg>,
        stop: Arc<AtomicBool>,
        owned: Arc<Mutex<Owned>>,
        is_running: Arc<AtomicBool>,
    }

    impl ForegroundHandle {
        pub fn new(messages: &Sender<Msg>) -> Self {
            Self {
                messages: messages.clone(),
                stop: Arc::default(),
                owned: Arc::default(),
                is_running: Arc::default(),
            }
        }

        /// The host started here, for the pairing-code request and, on Windows, the status
        /// poll.
        pub fn owned(&self) -> Arc<Mutex<Owned>> {
            Arc::clone(&self.owned)
        }

        pub fn send(&self, command: ForegroundCommand) {
            match command {
                ForegroundCommand::Start { run, flags } => self.start(run, flags),
                // The hosting loop notices within a few seconds, between two lease renewals.
                ForegroundCommand::Stop => self.stop.store(true, Ordering::Release),
            }
        }

        fn start(&self, run: u64, flags: Flags) {
            let messages = self.messages.clone();
            if self.is_running.swap(true, Ordering::AcqRel) {
                let busy = "the host started earlier is still stopping".into();
                post(&messages, run, ForegroundEvent::Ended(Err(busy)));
                return;
            }
            self.stop.store(false, Ordering::Release);
            *lock(&self.owned) = Owned::default();
            let stop = Arc::clone(&self.stop);
            let owned = Arc::clone(&self.owned);
            let is_running = Arc::clone(&self.is_running);
            thread::spawn(move || {
                let host = || platform::host(run, flags, &stop, &owned, &messages);
                let hosted = catch_unwind(AssertUnwindSafe(host));
                *lock(&owned) = Owned::default();
                is_running.store(false, Ordering::Release);
                match hosted {
                    Ok(end) => post(&messages, run, ForegroundEvent::Ended(end)),
                    Err(payload) => {
                        let lost = "the hosting worker stopped unexpectedly".into();
                        post(&messages, run, ForegroundEvent::Ended(Err(lost)));
                        let _ = messages.send(Msg::WorkerFailed(panic_text(payload.as_ref())));
                    }
                }
            });
        }
    }

    pub(super) fn lock(owned: &Mutex<Owned>) -> std::sync::MutexGuard<'_, Owned> {
        owned.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What the tab says, with its own key, where a host start says that LAN hosting is off.
    pub(super) const LAN_OFF: &str = "LAN hosting is off. Viewers can join over Tailscale only. Press L on the Host tab to turn it on.";

    /// `/host up --lan` and `--no-lan` save the setting before the host starts, as the CLI
    /// does, and report what it printed, in the interface's words.
    fn save_lan_hosting(
        enabled: bool,
        run: u64,
        messages: &Sender<Msg>,
    ) -> Result<(), super::Failure> {
        use crate::host_lan::{self, Occasion};
        let mut output = Vec::new();
        let saved = host_lan::apply(enabled, Occasion::Start, &mut output);
        saved.map_err(super::Failure::Other)?;
        let printed = String::from_utf8_lossy(&output);
        let printed: Vec<String> = printed.lines().map(str::to_owned).collect();
        let claim = if enabled { LanClaim::On } else { LanClaim::Off };
        for line in crate::tui::commands::lan_hosting_line(&printed) {
            post(messages, run, ForegroundEvent::LanLine(line, claim));
        }
        Ok(())
    }

    /// `/host up --audio` and `--no-audio` save the setting before the host starts, as the
    /// CLI does, and report what it printed in the interface's words.
    pub(super) fn save_sound_sharing(
        enabled: bool,
        run: u64,
        messages: &Sender<Msg>,
    ) -> Result<(), super::Failure> {
        use crate::host_audio::{self, Occasion};
        let mut output = Vec::new();
        let saved = host_audio::apply(enabled, Occasion::Start, &mut output);
        saved.map_err(super::Failure::Other)?;
        let printed = String::from_utf8_lossy(&output);
        let printed: Vec<String> = printed.lines().map(str::to_owned).collect();
        for line in crate::tui::commands::sound_line(&printed) {
            post(messages, run, ForegroundEvent::Line(line));
        }
        Ok(())
    }

    /// `/host up --media-inside-tailscale` and `--no-media-inside-tailscale` save the
    /// setting before the host starts, as the CLI does, and report what it printed in the
    /// interface's words.
    fn save_media_route(
        enabled: bool,
        run: u64,
        messages: &Sender<Msg>,
    ) -> Result<(), super::Failure> {
        use crate::host_media::{self, Occasion};
        let mut output = Vec::new();
        let saved = host_media::apply(enabled, Occasion::Start, &mut output);
        saved.map_err(super::Failure::Other)?;
        let printed = String::from_utf8_lossy(&output);
        let printed: Vec<String> = printed.lines().map(str::to_owned).collect();
        for line in crate::tui::commands::media_route_line(&printed) {
            post(messages, run, ForegroundEvent::Line(line));
        }
        Ok(())
    }

    /// `/host up --mic` and `--no-mic` save the setting before the host starts, as the CLI does,
    /// and report what it printed in the interface's words.
    pub(super) fn save_mic_forwarding(
        enabled: bool,
        run: u64,
        messages: &Sender<Msg>,
    ) -> Result<(), super::Failure> {
        use crate::host_mic::{self, Occasion};
        let mut output = Vec::new();
        let saved = host_mic::apply(enabled, Occasion::Start, &mut output);
        saved.map_err(super::Failure::Other)?;
        let printed = String::from_utf8_lossy(&output);
        let printed: Vec<String> = printed.lines().map(str::to_owned).collect();
        for line in crate::tui::commands::mic_line(&printed) {
            post(messages, run, ForegroundEvent::Line(line));
        }
        Ok(())
    }

    /// The settings a start came with, saved in the order the CLI saves them: microphone
    /// forwarding, sound sharing, media route, then LAN hosting.
    pub(super) fn save_settings(
        flags: Flags,
        run: u64,
        messages: &Sender<Msg>,
    ) -> Result<(), super::Failure> {
        if let Some(enabled) = flags.mic {
            save_mic_forwarding(enabled, run, messages)?;
        }
        if let Some(enabled) = flags.audio {
            save_sound_sharing(enabled, run, messages)?;
        }
        if let Some(enabled) = flags.media {
            save_media_route(enabled, run, messages)?;
        }
        if let Some(enabled) = flags.lan {
            save_lan_hosting(enabled, run, messages)?;
        }
        Ok(())
    }

    /// A closed channel means the interface already left.
    pub(super) fn post(messages: &Sender<Msg>, run: u64, event: ForegroundEvent) {
        let _ = messages.send(Msg::ForegroundHost { run, event });
    }
}

#[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
mod platform {
    use super::worker::{lock, post, save_settings, LAN_OFF};
    use super::{End, Failure, Flags, ForegroundEvent};
    use crate::discovery::safe_line;
    use crate::host_banner::{self, JoinLines};
    use crate::host_lan;
    use crate::tui::app::Msg;
    use crate::tui::state::LanClaim;
    pub(super) use crate::windows_host::Owned;
    use crate::windows_host::{self, AlreadyHosting, Hosted, InterfaceOwner};
    use std::io::{self, Write};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::Sender;
    use std::sync::{Arc, Mutex};

    /// Hosts until the host ends or `stop` is set, and says how it ended. The settings that
    /// came with the start, `flags`, are saved before the host starts.
    pub(super) fn host(
        run: u64,
        flags: Flags,
        stop: &Arc<AtomicBool>,
        owned: &Arc<Mutex<Owned>>,
        messages: &Sender<Msg>,
    ) -> Result<End, Failure> {
        let has_saved = flags != Flags::default();
        save_settings(flags, run, messages)?;
        let result = run_host(run, stop, owned, messages);
        // A start that saved a setting first does not answer that nothing changed.
        let result = if has_saved {
            result.map_err(windows_host::after_lan_flag)
        } else {
            result
        };
        let had_lease = lock(owned).lease.is_some();
        end_of(result, stop.load(Ordering::Acquire), had_lease)
    }

    /// Runs the hosting loop until it ends or `stop` is set.
    fn run_host(
        run: u64,
        stop: &Arc<AtomicBool>,
        owned: &Arc<Mutex<Owned>>,
        messages: &Sender<Msg>,
    ) -> io::Result<Hosted> {
        let lease_messages = messages.clone();
        let owner = InterfaceOwner {
            stop: Arc::clone(stop),
            owned: Arc::clone(owned),
            on_lease: Box::new(move |can_move| {
                post(&lease_messages, run, ForegroundEvent::Leased { can_move })
            }),
        };
        let mut sink = LineSink {
            run,
            messages: messages.clone(),
            pending: Vec::new(),
            kept: JoinLines::default(),
        };
        windows_host::host_from_interface(&mut sink, owner)
    }

    /// A stop asked for before hosting began is not a failure: either no host was started, or
    /// it stopped and confirmed its cleanup. A host that `rdx host --detach` took over runs
    /// on in the background.
    pub(super) fn end_of(
        result: io::Result<Hosted>,
        was_stopped: bool,
        had_lease: bool,
    ) -> Result<End, Failure> {
        match result {
            Ok(Hosted::Stopped) => Ok(End::Stopped),
            Ok(Hosted::Moved) => Ok(End::Transferred),
            Err(error)
                if was_stopped && (!had_lease || error.kind() == io::ErrorKind::Interrupted) =>
            {
                Ok(End::Cancelled)
            }
            Err(error) if is_another_host(&error) => Err(Failure::AnotherHost),
            Err(error) => Err(Failure::Other(error.to_string())),
        }
    }

    /// Told by what the error carries, never by its kind: installing the host package can fail
    /// with the same kind for a file that already exists.
    fn is_another_host(error: &io::Error) -> bool {
        error
            .get_ref()
            .is_some_and(|inner| inner.is::<AlreadyHosting>())
    }

    /// Turns what the hosting loop writes into one event per line. It never fails: the loop
    /// stops hosting when its output does. It is not bounded like a command's output buffer,
    /// because a host can run for days.
    pub(super) struct LineSink {
        pub(super) run: u64,
        pub(super) messages: Sender<Msg>,
        pub(super) pending: Vec<u8>,
        /// The lines about where the host listens that were reported.
        pub(super) kept: JoinLines,
    }

    impl LineSink {
        fn post_line(&mut self, line: &[u8]) {
            // No code is asked for through this output; a line that held one is still dropped.
            if host_banner::is_code_line(line) {
                return;
            }
            let text = safe_line(String::from_utf8_lossy(line).trim_end());
            if text.trim().is_empty() {
                return;
            }
            if let Some(event) = self.event_of(text) {
                post(&self.messages, self.run, event);
            }
        }

        /// A line of the hosting loop as the interface reports it. The loop words its
        /// lines for a terminal: where it says that LAN hosting is off, the interface names
        /// its own key. What a line says of where the host listens can end while the host
        /// runs and be so again later: LAN hosting is switched off and on, and an address
        /// is lost and found. The loop writes such a line each time it is so again. The
        /// tab keeps it once and shows it whenever it is so (`shown_lines`), so it is
        /// reported the first time only.
        fn event_of(&mut self, text: String) -> Option<ForegroundEvent> {
            let (text, claim) = if text == host_lan::OFF_NOTICE {
                (LAN_OFF.to_owned(), LanClaim::Off)
            } else if host_banner::is_lan_join_line(&text) {
                (text, LanClaim::On)
            } else if text == windows_host::UNBOUND {
                (text, LanClaim::Nowhere)
            } else {
                // A line about a device that tried to join names the interface's keys.
                let text = rdx_words::peer::in_interface(&text).unwrap_or(text);
                return Some(ForegroundEvent::Line(text));
            };
            let is_first = self.kept.mark(&text);
            is_first.then_some(ForegroundEvent::LanLine(text, claim))
        }
    }

    impl Write for LineSink {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            self.pending.extend_from_slice(buffer);
            while let Some(end) = self.pending.iter().position(|byte| *byte == b'\n') {
                let line: Vec<u8> = self.pending.drain(..=end).collect();
                self.post_line(&line[..end]);
            }
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
}

/// The Linux host the interface starts is the one `rdx host up` starts there, kept by the
/// interface in place of a terminal (`linux_host::host_from_interface`).
#[cfg(target_os = "linux")]
mod platform {
    use super::worker::{post, save_settings, LAN_OFF};
    use super::{End, Failure, Flags, ForegroundEvent};
    use crate::discovery::safe_line;
    use crate::host_lan;
    pub(crate) use crate::linux_host::Owned;
    use crate::linux_host::{self, AlreadyHosting, InterfaceOwner};
    use crate::tui::app::Msg;
    use crate::tui::state::LanClaim;
    use std::io::{self, Write};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::Sender;
    use std::sync::{Arc, Mutex};

    /// Hosts until the host ends or `stop` is set, and says how it ended. The settings that
    /// came with the start, `flags`, are saved first, as the CLI does: Linux turns the media
    /// route and sound away, so a start with one of those ends there, with the CLI's words.
    pub(super) fn host(
        run: u64,
        flags: Flags,
        stop: &Arc<AtomicBool>,
        owned: &Arc<Mutex<Owned>>,
        messages: &Sender<Msg>,
    ) -> Result<End, Failure> {
        save_settings(flags, run, messages)?;
        let had_lease = Arc::new(AtomicBool::new(false));
        let leased = Arc::clone(&had_lease);
        let lease_messages = messages.clone();
        let owner = InterfaceOwner {
            stop: Arc::clone(stop),
            owned: Arc::clone(owned),
            on_lease: Box::new(move || {
                leased.store(true, Ordering::Release);
                post(
                    &lease_messages,
                    run,
                    ForegroundEvent::Leased { can_move: false },
                );
            }),
        };
        let mut sink = LineSink::new(run, messages.clone());
        let result = linux_host::host_from_interface(&mut sink, owner);
        end_of(
            result,
            stop.load(Ordering::Acquire),
            had_lease.load(Ordering::Acquire),
        )
    }

    /// A stop asked for before the host had its lease is not a failure: no host was started,
    /// or the one launched stops by itself without its lease. After it, a stop ends the run
    /// once the host confirmed its cleanup, which is `Ok`.
    pub(super) fn end_of(
        result: io::Result<()>,
        was_stopped: bool,
        had_lease: bool,
    ) -> Result<End, Failure> {
        match result {
            Ok(()) => Ok(End::Stopped),
            Err(_) if was_stopped && !had_lease => Ok(End::Cancelled),
            Err(error) if is_another_host(&error) => Err(Failure::AnotherHost),
            Err(error) => Err(Failure::Other(error.to_string())),
        }
    }

    /// Told by what the error carries, never by its words.
    fn is_another_host(error: &io::Error) -> bool {
        error
            .get_ref()
            .is_some_and(|inner| inner.is::<AlreadyHosting>())
    }

    /// Turns what the hosting loop writes into one event per line. It never fails: the loop
    /// stops hosting when its output does. It is not bounded like a command's output buffer,
    /// because a host can run for days. The loop asks for no code here, so no line holds one.
    struct LineSink {
        run: u64,
        messages: Sender<Msg>,
        pending: Vec<u8>,
        /// Whether the loop has said that LAN hosting is off.
        has_said_lan_off: bool,
    }

    impl LineSink {
        fn new(run: u64, messages: Sender<Msg>) -> Self {
            Self {
                run,
                messages,
                pending: Vec::new(),
                has_said_lan_off: false,
            }
        }

        /// A line of the hosting loop as the interface reports it. The loop words its lines
        /// for a terminal, and the interface names its own keys: for a device that tried to
        /// join, and where the loop says that LAN hosting is off. It says so each time the
        /// saved setting turns it off; the tab keeps that line once and shows it whenever
        /// it is so (`shown_lines`), so it is reported the first time only.
        fn event_of(&mut self, text: String) -> Option<ForegroundEvent> {
            if text != host_lan::OFF_NOTICE {
                // A line about a device that tried to join names the interface's keys.
                let text = rdx_words::peer::in_interface(&text).unwrap_or(text);
                return Some(ForegroundEvent::Line(text));
            }
            let is_first = !std::mem::replace(&mut self.has_said_lan_off, true);
            is_first.then(|| ForegroundEvent::LanLine(LAN_OFF.into(), LanClaim::Off))
        }
    }

    impl Write for LineSink {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            self.pending.extend_from_slice(buffer);
            while let Some(end) = self.pending.iter().position(|byte| *byte == b'\n') {
                let line: Vec<u8> = self.pending.drain(..=end).collect();
                let text = safe_line(String::from_utf8_lossy(&line[..end]).trim_end());
                if text.trim().is_empty() {
                    continue;
                }
                if let Some(event) = self.event_of(text) {
                    post(&self.messages, self.run, event);
                }
            }
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::sync::mpsc;

        /// The hosting loop writes for a terminal, and says that LAN hosting is off each
        /// time the saved setting turns it off. The tab names its own key for that, keeps
        /// the line once and shows it whenever it is so, so it is given the line once.
        /// Every other line goes on as it was written.
        #[test]
        fn lan_hosting_turned_off_is_reported_once_with_the_tabs_key() {
            const OFF_HERE: &str = "LAN hosting is off. Viewers can join over Tailscale only. Press L on the Host tab to turn it on.";
            const STATE: &str = "Host listener: listening at 192.0.2.20:49379. Desktop: verification pending. Screen capture: granted. Accessibility: granted. Event posting: granted.";
            let (messages, inbox) = mpsc::channel();
            let mut sink = LineSink::new(7, messages);
            for _ in 0..3 {
                writeln!(sink, "{STATE}").unwrap();
                writeln!(sink, "{}", crate::host_lan::OFF_NOTICE).unwrap();
            }
            let reported: Vec<ForegroundEvent> = inbox
                .try_iter()
                .map(|message| match message {
                    Msg::ForegroundHost { run: 7, event } => event,
                    other => panic!("unexpected message {other:?}"),
                })
                .collect();
            let state = || ForegroundEvent::Line(STATE.into());
            let off = ForegroundEvent::LanLine(OFF_HERE.into(), LanClaim::Off);
            assert_eq!(reported, [state(), off, state(), state()]);
        }

        /// The hosting loop words a device that tried to join for a terminal; the
        /// interface lets it in with its own keys, as on macOS and Windows.
        #[test]
        fn a_device_that_tried_to_join_is_let_in_with_the_interfaces_keys() {
            let (messages, inbox) = mpsc::channel();
            let mut sink = LineSink::new(7, messages);
            let phone = rdx_words::peer::Device {
                name: Some("synthetic-phone"),
                os: None,
            };
            let let_in = rdx_words::peer::LetIn::Command("synthetic-phone");
            let refused = rdx_words::peer::refused_not_granted(phone, let_in);
            writeln!(sink, "Hosting this computer.\n{refused}").unwrap();
            let lines: Vec<String> = inbox
                .try_iter()
                .map(|message| match message {
                    Msg::ForegroundHost {
                        run: 7,
                        event: ForegroundEvent::Line(text),
                    } => text,
                    other => panic!("unexpected message {other:?}"),
                })
                .collect();
            assert_eq!(
                lines,
                [
                    "Hosting this computer.",
                    "synthetic-phone, one of your Tailscale devices, tried to join and has no RDX grant. To let it in: press t, select it and press s, then add the lines in the Tailscale admin console.",
                ]
            );
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::worker::{lock, post, save_settings, LAN_OFF};
    use super::{End, Failure, Flags, ForegroundEvent};
    use crate::host_banner::{JoinLines, SelfName};
    use crate::host_lan;
    use crate::installed_host::{
        self, Begun, CleanupPending, ForegroundEnd, HostEvent, Lease, LeaseOwner, CANCEL_HINT,
    };
    use crate::tui::app::Msg;
    use crate::tui::state::LanClaim;
    use rdx_control::{HostEndpoint, HostTransport};
    use std::io;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{sync_channel, Receiver, Sender};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use zeroize::Zeroizing;

    const HOSTING: &str = "Hosting this Mac. It stops when this interface closes.";
    /// How long a stop waits for a host that answered with its cleanup pending to exit, as
    /// long as RDX Host's own stop does. With the 45 s the host may take to answer, the wait
    /// stays inside `STOP_DEADLINE`.
    const PENDING_STOP_EXIT: Duration = Duration::from_secs(15);
    /// What replaces the CLI's Ctrl+C hint, which would quit the interface here.
    const STOP_HINT: &str = " Press x on the Host tab to stop hosting.";

    /// The lease of the host this interface started. No `Debug`: the nonce proves ownership.
    #[derive(Default)]
    pub struct Owned {
        lease: Option<(String, Zeroizing<String>)>,
    }

    impl Owned {
        /// What a pairing-code request to the host `instance` carries as proof of its lease.
        /// None for any other host: a background host is asked without one.
        pub fn proof_for(&self, instance: &str) -> Option<String> {
            let (leased, nonce) = self.lease.as_ref()?;
            (leased == instance).then(|| nonce.as_str().to_owned())
        }
    }

    /// Keeps the host alive until the interface asks it to stop.
    pub(super) struct InterfaceOwner {
        pub(super) stop: Arc<AtomicBool>,
        pub(super) owned: Arc<Mutex<Owned>>,
        pub(super) run: u64,
        pub(super) messages: Sender<Msg>,
    }

    impl LeaseOwner for InterfaceOwner {
        fn alive(&self) -> io::Result<bool> {
            Ok(!self.stop.load(Ordering::Acquire))
        }

        fn stop(&self) {
            self.stop.store(true, Ordering::Release);
        }

        /// The interface asks for each code itself, when it can show its card.
        fn take_renewal(&self) -> io::Result<bool> {
            Ok(false)
        }

        /// A lease that begins again is a permission restart, which the interface is told:
        /// the host it knew, and every code that host issued, are gone.
        fn leased(&self, instance: &str, command_nonce: &str) {
            let nonce = Zeroizing::new(command_nonce.to_owned());
            let lease = Some((instance.to_owned(), nonce));
            let earlier = std::mem::replace(&mut lock(&self.owned).lease, lease);
            if earlier.is_some() {
                post(&self.messages, self.run, ForegroundEvent::Restarted);
            }
        }
    }

    /// Hosts until the host ends or `stop` is set, and says how it ended. The settings that
    /// came with the start, `flags`, are saved before the host starts.
    pub(super) fn host(
        run: u64,
        flags: Flags,
        stop: &Arc<AtomicBool>,
        owned: &Arc<Mutex<Owned>>,
        messages: &Sender<Msg>,
    ) -> Result<End, Failure> {
        save_settings(flags, run, messages)?;
        let owner = InterfaceOwner {
            stop: Arc::clone(stop),
            owned: Arc::clone(owned),
            run,
            messages: messages.clone(),
        };
        let (events, reported) = sync_channel(8);
        let begun = installed_host::begin(owner, events);
        let lease = match lease_of(begun, stop.load(Ordering::Acquire)) {
            Ok(lease) => lease,
            Err(end) => return end,
        };
        post(messages, run, ForegroundEvent::Leased { can_move: true });
        report(run, reported, messages, SelfName::lookup());
        let has_exited = || installed_host::exited_within(PENDING_STOP_EXIT).unwrap_or(false);
        end_of(lease.finish(), stop.load(Ordering::Acquire), has_exited)
    }

    /// The lease of a start that got one, or how the start ended without it.
    pub(super) fn lease_of(
        begun: io::Result<Begun>,
        was_stopped: bool,
    ) -> Result<Lease, Result<End, Failure>> {
        match begun {
            Ok(Begun::Leased(lease)) => Ok(lease),
            // A start that was asked to stop ends with an error that only says so, or found a
            // background host and started nothing. A host that was launched without getting
            // its lease stops by itself.
            Ok(Begun::Background { .. }) | Err(_) if was_stopped => Err(Ok(End::Cancelled)),
            Ok(Begun::Background { .. }) => Err(Err(Failure::AnotherHost)),
            Err(error) => Err(Err(Failure::Other(error.to_string()))),
        }
    }

    /// A host that answers a stop with its cleanup pending either exits (only its capture
    /// cleanup was unconfirmed, and the exit ends the capture) or stays, with a window to
    /// check (it may still hold input). `has_exited` waits to see which, and is asked only
    /// about a stop this interface asked for: a host that reports pending cleanup by itself
    /// is said at once.
    pub(super) fn end_of(
        finished: io::Result<ForegroundEnd>,
        was_stop_asked: bool,
        has_exited: impl FnOnce() -> bool,
    ) -> Result<End, Failure> {
        match finished {
            Ok(ForegroundEnd::Stopped) => Ok(End::Stopped),
            Ok(ForegroundEnd::Transferred) => Ok(End::Transferred),
            Err(error) if was_stop_asked && is_cleanup_pending(&error) && has_exited() => {
                Ok(End::EndedWithProcess)
            }
            Err(error) => Err(Failure::Other(error.to_string())),
        }
    }

    /// Told by what the error carries, never by its words.
    fn is_cleanup_pending(error: &io::Error) -> bool {
        error
            .get_ref()
            .is_some_and(|inner| inner.is::<CleanupPending>())
    }

    /// Passes on what the lease reports until the lease ends. The lease also says when a code
    /// can first be had; the interface works that out from the host's own report instead, and
    /// asks under the proof `leased` published, which also says when the host was replaced.
    pub(super) fn report(
        run: u64,
        reported: Receiver<HostEvent>,
        messages: &Sender<Msg>,
        mut names: SelfName,
    ) {
        let mut shown = JoinLines::default();
        let mut is_announced = false;
        let mut has_said_lan_off = false;
        let send = |event: ForegroundEvent| post(messages, run, event);
        for event in reported {
            match event {
                HostEvent::Notice(text) => {
                    let line = noticed(&text, &mut has_said_lan_off);
                    line.into_iter().for_each(&send);
                }
                // Who may join over Tailscale is a line of the Host tab, read with the host.
                HostEvent::Listening { endpoints, .. } => {
                    if !std::mem::replace(&mut is_announced, true) {
                        send(ForegroundEvent::Line(HOSTING.into()));
                    }
                    let lines = join_lines(&mut shown, endpoints, &mut names);
                    lines.into_iter().for_each(&send);
                }
                // The interface draws the code-free QR code when `c` asks for it.
                // The interface asks itself whether a code was used up, before renewing it.
                HostEvent::StillListening { .. }
                | HostEvent::Invitation { .. }
                | HostEvent::CodeClosed { .. } => {}
            }
        }
    }

    /// The join lines of `endpoints` that were not reported yet, Tailscale first, as
    /// `rdx host` prints them. A line for this network says that the host listens there,
    /// which a switch of LAN hosting can end while the host runs.
    fn join_lines(
        shown: &mut JoinLines,
        endpoints: Vec<HostEndpoint>,
        names: &mut SelfName,
    ) -> Vec<ForegroundEvent> {
        let is_lan = |endpoint: &HostEndpoint| endpoint.transport == HostTransport::Lan;
        let (lan, tailscale): (Vec<_>, Vec<_>) = endpoints.into_iter().partition(is_lan);
        let tailscale = shown.update(&tailscale, names);
        let lan = shown.update(&lan, names);
        let on_lan = |line| ForegroundEvent::LanLine(line, LanClaim::On);
        let tailscale = tailscale.into_iter().map(ForegroundEvent::Line);
        // After both: the causes stand under this snapshot's join lines, also when it has none.
        let causes = shown.causes(names).into_iter().map(ForegroundEvent::Line);
        let lines = tailscale.chain(lan.into_iter().map(on_lan));
        lines.chain(causes).collect()
    }

    /// A notice of the lease as the interface reports it. The lease words its advice for a
    /// terminal. Where that names a key or a command that does something else here, the
    /// interface's own is named instead. The lease says that LAN hosting is off each time
    /// it is turned off: the tab keeps that line once and shows it whenever it is so
    /// (`shown_lines`), so it is reported the first time only.
    fn noticed(text: &str, has_said_lan_off: &mut bool) -> Option<ForegroundEvent> {
        if text == host_lan::OFF_NOTICE {
            let is_first = !std::mem::replace(has_said_lan_off, true);
            return is_first.then(|| ForegroundEvent::LanLine(LAN_OFF.into(), LanClaim::Off));
        }
        let reworded = match text.strip_suffix(CANCEL_HINT) {
            Some(advice) => format!("{advice}{STOP_HINT}"),
            // A line about a device that tried to join names the interface's keys.
            None => rdx_words::peer::in_interface(text).unwrap_or_else(|| text.to_owned()),
        };
        Some(ForegroundEvent::Line(reworded))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::{init, update, Msg};
    use crate::tui::commands::CommandOutcome;
    use crate::tui::host_status::HostInfo;
    use crate::tui::session::SessionCommand;
    use crate::tui::state::{HostQuitCard, Reload, RunningCommand, Session, Tab};
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::layout::Size;
    use rdx_control::{HostEndpoint, HostSnapshot, HostTransport};
    use std::time::Instant;

    const INSTANCE: &str = "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1";
    const STOP: Effect = Effect::Foreground(ForegroundCommand::Stop);

    /// A read found no host, and LAN hosting saved as on, which is how it is until it is
    /// turned off.
    fn idle() -> State {
        let (mut state, _) = init(Instant::now(), Size::new(80, 24));
        state.tab = Tab::Host;
        state.host = HostStatus::NotHosting;
        state.lan_hosting = Some(true);
        state
    }

    /// A state in which this interface asked for a host; its run is 1.
    fn starting() -> State {
        let mut state = idle();
        let start = Effect::Foreground(ForegroundCommand::Start {
            run: 1,
            flags: Flags::default(),
        });
        assert_eq!(start_host(&mut state), [start]);
        state
    }

    /// A start that came with the sound and media flags hands the settings to the worker, and
    /// the Host tab says at once what will be saved. The order the worker saves them in
    /// (sound, then media, then LAN hosting, as the CLI does) is in `worker::save_settings`,
    /// which saves the installed settings and so has no test.
    #[test]
    fn a_start_with_the_setting_flags_hands_them_to_the_worker_and_the_tab_shows_them_at_once() {
        use rdx_session::access::{audio::AudioSetting, media::MediaRoute};
        let mut state = idle();
        let flags = Flags {
            lan: Some(false),
            media: Some(true),
            audio: Some(false),
            mic: Some(true),
        };
        let begun = Effect::Foreground(ForegroundCommand::Start { run: 1, flags });
        assert_eq!(start(&mut state, flags, false), [begun]);
        assert_eq!(state.foreground, Foreground::Starting { run: 1 });
        assert_eq!(state.sound.saved, Some(AudioSetting::Off));
        assert_eq!(
            state.mic.saved,
            Some(rdx_session::access::mic::MicSetting::On)
        );
        assert_eq!(state.media_route, Some(MediaRoute::InsideTailscale));
        assert_eq!(state.lan_hosting, Some(false));

        // A start without the flag leaves the saved route as the last read found it.
        let mut state = idle();
        state.media_route = Some(MediaRoute::Any);
        start(&mut state, Flags::default(), false);
        assert_eq!(state.media_route, Some(MediaRoute::Any));
    }

    /// The key where this build binds it, and the reducer's entry point where it does not, so
    /// the shared rules are tested in every build.
    fn start_host(state: &mut State) -> Vec<Effect> {
        if CAN_START {
            key(state, KeyCode::Char('h'))
        } else {
            start(state, Flags::default(), false)
        }
    }

    fn report(state: &mut State, event: ForegroundEvent) -> Vec<Effect> {
        update(state, Msg::ForegroundHost { run: 1, event })
    }

    fn hosting() -> State {
        let mut state = starting();
        report(
            &mut state,
            ForegroundEvent::Leased {
                can_move: CAN_MOVE_TO_BACKGROUND,
            },
        );
        assert_eq!(state.foreground, Foreground::Hosting { run: 1 });
        state
    }

    fn chord(state: &mut State, code: KeyCode, modifiers: KeyModifiers) -> Vec<Effect> {
        let key = KeyEvent::new(code, modifiers);
        let at = state.now;
        update(state, Msg::Key { key, at })
    }

    fn key(state: &mut State, code: KeyCode) -> Vec<Effect> {
        chord(state, code, KeyModifiers::NONE)
    }

    /// Says yes to the question that is open, once the time has passed in which a
    /// question that stops a host takes no key.
    fn yes(state: &mut State) -> Vec<Effect> {
        state.now += crate::tui::state::ANSWER_GUARD;
        key(state, KeyCode::Char('y'))
    }

    fn quit_key(state: &mut State, letter: char) -> Vec<Effect> {
        chord(state, KeyCode::Char(letter), KeyModifiers::CONTROL)
    }

    /// What a tick asks for about the host. The reads that look for the pairing a shown code
    /// made run beside it and are followed in `pairing_watch`.
    fn tick(state: &mut State, after: Duration) -> Vec<Effect> {
        let now = state.now + after;
        let mut effects = update(state, Msg::Tick(now));
        effects.retain(|effect| !matches!(effect, Effect::ReadPairings(_)));
        effects
    }

    fn notice(state: &State) -> &str {
        &state.notice.as_ref().expect("a notice").text
    }

    fn host_with(mode: HostMode) -> HostStatus {
        let lan = HostEndpoint {
            transport: HostTransport::Lan,
            address: "192.0.2.20:49379".parse().unwrap(),
        };
        let snapshot = HostSnapshot {
            endpoints: vec![lan],
            pairing: rdx_control::PairingAvailability::Closed,
            ..HostSnapshot::default()
        };
        HostStatus::Hosting(Box::new(HostInfo::with_mode(INSTANCE, &snapshot, mode)))
    }

    /// A read of the host lands with `status`. `lan` is the saved LAN hosting setting as
    /// that read found it, and what the host does about it.
    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-host-catalog")
    ))]
    fn host_read(state: &mut State, status: HostStatus, lan: (bool, Answer)) -> Vec<Effect> {
        let access = crate::tui::host_access::Reading::Read {
            standing: crate::host_access::rule::Standing::Confirmed,
            tried: Some(0),
            lookup: None,
        };
        let read = Msg::Host {
            seq: state.host_load.begin(),
            status,
            lan_hosting: Some(lan.0),
            lan_running: lan.1,
            media: crate::tui::media_route::Read::off_without_host(),
            audio: crate::tui::host_audio::Read::off_without_host(),
            mic: crate::tui::host_mic::Read::off_without_host(),
            p2p: crate::tui::host_p2p::Read::off_without_host(),
            access,
        };
        update(state, read)
    }

    /// The host this interface started as a read shows it while it has no address on this
    /// network.
    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-host-catalog")
    ))]
    fn without_lan() -> HostStatus {
        let snapshot = HostSnapshot::default();
        let info = HostInfo::with_mode(INSTANCE, &snapshot, HostMode::Interface);
        HostStatus::Hosting(Box::new(info))
    }

    /// What a host that follows the saved setting says of LAN hosting in its report.
    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-host-catalog")
    ))]
    const SAYS_OFF: Answer = Answer::Follows(LanState::Off);
    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-host-catalog")
    ))]
    const SAYS_ON: Answer = Answer::Follows(LanState::On);

    #[test]
    fn a_host_is_started_once_and_never_beside_a_command_or_another_host() {
        let mut state = starting();
        assert_eq!(state.foreground, Foreground::Starting { run: 1 });
        assert!(start_host(&mut state).is_empty(), "already owned");
        assert!(notice(&state).contains("already hosting"));

        let mut busy = idle();
        busy.running = Some(RunningCommand {
            label: "host detach".into(),
            reload: Reload::Host,
        });
        assert!(start_host(&mut busy).is_empty());
        assert_eq!(notice(&busy), "Another command is still running.");

        let mut running = vec![
            (HostMode::Terminal, "Stop it first"),
            (HostMode::Unknown, "Stop it first"),
        ];
        // A macOS background host answers the start with a code instead (its own test).
        if !CAN_MOVE_TO_BACKGROUND {
            running.push((HostMode::Native, "The Host tab shows the addresses"));
        }
        for (mode, expected) in running {
            let mut state = idle();
            state.host = host_with(mode);
            assert!(start_host(&mut state).is_empty(), "{mode:?}");
            assert!(notice(&state).contains(expected), "{}", notice(&state));
            assert_eq!(state.foreground, Foreground::Idle);
        }

        // Before a read has said whether a host runs, one may: nothing is started against it.
        for (unread, expected) in [
            (HostStatus::Checking, "Still checking the host"),
            (
                HostStatus::Unreachable("timed out".into()),
                "could not be read",
            ),
        ] {
            let mut state = idle();
            state.host = unread;
            assert!(start_host(&mut state).is_empty());
            assert!(notice(&state).contains(expected), "{}", notice(&state));
            assert_eq!(state.foreground, Foreground::Idle);
        }
    }

    #[test]
    fn a_start_that_met_a_host_the_last_read_missed_points_at_the_host_tab() {
        let mut state = starting();
        report(
            &mut state,
            ForegroundEvent::Ended(Err(Failure::AnotherHost)),
        );
        assert_eq!(state.foreground, Foreground::Idle);
        assert!(notice(&state).contains("The Host tab shows it and the addresses to join it at"));
        assert!(!notice(&state).contains("Could not start"));

        // A quit that was waiting for that start leaves without an error.
        let mut state = starting();
        update(&mut state, Msg::Terminate);
        report(
            &mut state,
            ForegroundEvent::Ended(Err(Failure::AnotherHost)),
        );
        assert!(state.should_quit && state.exit_error.is_none());
    }

    #[test]
    fn what_the_host_reports_is_shown_cleaned_and_logged_once_when_it_ends() {
        let mut state = hosting();
        let reload = report(
            &mut state,
            ForegroundEvent::Line("  rdx join synthetic\u{1b}[31m\u{202e}".into()),
        );
        assert!(matches!(reload.as_slice(), [Effect::LoadHost { .. }]));
        assert_eq!(shown_lines(&state), ["  rdx join synthetic[31m"]);
        assert!(state.log.is_empty());
        report(&mut state, ForegroundEvent::Ended(Ok(End::Stopped)));
        assert_eq!(state.foreground, Foreground::Idle);
        assert_eq!(notice(&state), "Hosting stopped. Cleanup confirmed.");
        assert!(state.foreground_lines.is_empty() && !state.should_quit);
        let entry = &state.log[0];
        assert_eq!(
            (entry.label.as_str(), entry.has_succeeded),
            ("host up", true)
        );
        assert_eq!(entry.lines, ["  rdx join synthetic[31m"]);
        assert_eq!(state.log.len(), 1);
    }

    #[test]
    fn a_long_running_host_keeps_its_newest_lines() {
        let mut state = hosting();
        for number in 0..=MAX_LINES {
            report(&mut state, ForegroundEvent::Line(format!("line {number}")));
        }
        let kept = shown_lines(&state);
        assert_eq!(kept.len(), MAX_LINES);
        assert_eq!(kept[0], "line 1");
        let newest = format!("line {MAX_LINES}");
        assert_eq!(kept.last(), Some(&newest.as_str()));
    }

    /// A line of RDX's own can be longer than the names `safe_text` bounds: the Windows
    /// firewall step's request line, which ends by saying that Windows may ask for approval,
    /// can be close to 300 characters.
    #[test]
    fn a_long_line_the_host_reports_is_kept_whole() {
        let mut state = hosting();
        let long = format!(
            "{}Windows may ask for administrator approval.",
            "Updating the firewall rules. ".repeat(9)
        );
        report(&mut state, ForegroundEvent::Line(long.clone()));
        assert_eq!(shown_lines(&state), [long]);
    }

    /// LAN hosting can be switched while the host runs, and the start reports each line
    /// once. A line about LAN hosting is left out for as long as the host says otherwise,
    /// so the tab never says to press `L` "to turn it on" beside a host that listens on
    /// this network, nor how to join on this network a host that stopped listening there.
    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-host-catalog")
    ))]
    #[test]
    fn a_reported_line_about_lan_hosting_is_shown_only_while_the_host_agrees_with_it() {
        const HOSTING: &str = "Hosting this computer.";
        const OFF: &str = "LAN hosting is off. Press L on the Host tab to turn it on.";
        const JOIN: &str = "  This network:            rdx join 192.0.2.20";
        let mut state = hosting();
        report(&mut state, ForegroundEvent::Line(HOSTING.into()));
        let off = ForegroundEvent::LanLine(OFF.into(), LanClaim::Off);
        report(&mut state, off);
        host_read(&mut state, without_lan(), (false, SAYS_OFF));
        assert_eq!(shown_lines(&state), [HOSTING, OFF]);

        // The setting is saved as on, and the host has not opened LAN hosting yet. `L`
        // would turn it off now, so the line that says to press it "to turn it on" goes.
        host_read(&mut state, without_lan(), (true, SAYS_OFF));
        assert_eq!(shown_lines(&state), [HOSTING]);
        // The host listens, and reports how to join it on this network.
        let join = ForegroundEvent::LanLine(JOIN.into(), LanClaim::On);
        report(&mut state, join);
        host_read(&mut state, host_with(HostMode::Interface), (true, SAYS_ON));
        assert_eq!(shown_lines(&state), [HOSTING, JOIN]);
        // A host that lost its address without closing LAN hosting may get it back.
        host_read(&mut state, without_lan(), (true, SAYS_ON));
        assert_eq!(shown_lines(&state), [HOSTING, JOIN]);
        // A host that still listens for a moment after the setting was saved as off.
        host_read(&mut state, host_with(HostMode::Interface), (false, SAYS_ON));
        assert_eq!(shown_lines(&state), [HOSTING, JOIN]);

        // Off again: the start does not repeat its line, so the earlier one is back.
        host_read(&mut state, without_lan(), (false, SAYS_OFF));
        assert_eq!(shown_lines(&state), [HOSTING, OFF]);
        // And on again, at the address the join line was reported for once.
        host_read(&mut state, host_with(HostMode::Interface), (true, SAYS_ON));
        assert_eq!(shown_lines(&state), [HOSTING, JOIN]);

        // The activity log keeps everything the host reported.
        report(&mut state, ForegroundEvent::Ended(Ok(End::Stopped)));
        assert_eq!(state.log[0].lines, [HOSTING, OFF, JOIN]);
    }

    /// A Windows host that lost the last address it listened on says so, and can listen
    /// again. The start reports that line once: it is left out while the host listens
    /// anywhere, and is back when the host listens nowhere again.
    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-host-catalog")
    ))]
    #[test]
    fn the_line_that_says_the_host_listens_nowhere_is_shown_only_while_that_is_so() {
        const UNBOUND: &str = "Windows listeners are no longer bound.";
        let mut state = hosting();
        let unbound = ForegroundEvent::LanLine(UNBOUND.into(), LanClaim::Nowhere);
        report(&mut state, unbound);
        host_read(&mut state, without_lan(), (false, SAYS_OFF));
        assert_eq!(shown_lines(&state), [UNBOUND]);
        host_read(&mut state, host_with(HostMode::Interface), (true, SAYS_ON));
        assert!(shown_lines(&state).is_empty());
        host_read(&mut state, without_lan(), (true, SAYS_ON));
        assert_eq!(shown_lines(&state), [UNBOUND]);
    }

    /// A host started here whose command `label` just ended with `result`.
    fn answered(label: &str, result: Result<&str, &str>) -> State {
        let mut state = hosting();
        state.running = Some(RunningCommand {
            label: label.into(),
            reload: Reload::Nothing,
        });
        let done = CommandOutcome {
            lines: result.ok().map(str::to_owned).into_iter().collect(),
            error: result.err().map(str::to_owned),
            was_redacted: false,
        };
        update(&mut state, Msg::CommandDone(done));
        state
    }

    /// Every line the host reports is a notice as it arrives: off the Host tab nothing
    /// else says that a device connected, whatever the notice showed. Only a line about
    /// LAN hosting gives way, and only to the answer of a LAN switch. The host is read
    /// each second, so that line arrives a moment after a switch the host follows and
    /// says the same of it; without the answer nothing says to press `c` for a code.
    #[test]
    fn only_a_line_about_lan_hosting_leaves_the_answer_of_a_lan_switch_in_the_notice() {
        const ANSWER: &str = "LAN hosting is on for this and later host starts. The running host is listening on this network now. Press c on the Host tab to show a pairing code.";
        const JOIN: &str = "  This network:            rdx join 192.0.2.20";
        const CONNECTED: &str = "A device connected to this Mac.";
        let join = || ForegroundEvent::LanLine(JOIN.into(), LanClaim::On);
        let mut state = answered("host lan on", Ok(ANSWER));
        let reload = report(&mut state, join());
        assert_eq!(notice(&state), ANSWER);
        assert_eq!(shown_lines(&state), [JOIN]);
        assert!(matches!(reload.as_slice(), [Effect::LoadHost { .. }]));
        // A device that connects is said at once, also under that answer.
        report(&mut state, ForegroundEvent::Line(CONNECTED.into()));
        assert_eq!(notice(&state), CONNECTED);

        // The answer of a save that failed says what is saved now, and stays as well.
        let mut state = answered("host lan off", Err("Synthetic failure."));
        report(&mut state, join());
        assert_eq!(notice(&state), "host lan off failed: Synthetic failure.");
        // Under any other answer both lines are news: LAN hosting was switched elsewhere.
        for line in [join(), ForegroundEvent::Line(CONNECTED.into())] {
            let mut state = answered("host status", Ok("Synthetic answer."));
            report(&mut state, line);
            assert_ne!(notice(&state), "Synthetic answer.");
        }
        // So is a line about LAN hosting once the answer of the switch has gone.
        let mut state = answered("host lan on", Ok(ANSWER));
        tick(&mut state, crate::tui::state::NOTICE_TTL);
        report(&mut state, join());
        assert_eq!(notice(&state), JOIN);
    }

    #[test]
    fn a_host_that_ended_is_not_acted_on_until_the_next_read_lands() {
        // The last read showed the host as it was: hosting, or already stopping.
        for last_read in [HostMode::Terminal, HostMode::Stopping] {
            let mut state = hosting();
            state.host = host_with(last_read);
            report(&mut state, ForegroundEvent::Ended(Ok(End::Stopped)));
            assert_eq!(state.host, HostStatus::Checking);
            assert!(start_host(&mut state).is_empty());
            assert!(notice(&state).contains("Still checking"));
            // The read lands and finds no host.
            state.host = HostStatus::NotHosting;
            let start = Effect::Foreground(ForegroundCommand::Start {
                run: 2,
                flags: Flags::default(),
            });
            assert_eq!(start_host(&mut state), [start]);
        }
    }

    #[test]
    fn each_way_hosting_ends_is_said_in_its_own_words() {
        let failure = || ForegroundEvent::Ended(Err("synthetic\u{7} failure".into()));
        let mut state = starting();
        report(&mut state, failure());
        assert_eq!(notice(&state), "Could not start hosting: synthetic failure");
        assert!(!state.log[0].has_succeeded);
        assert_eq!(
            state.log[0].lines,
            ["Could not start hosting: synthetic failure"]
        );

        let mut state = hosting();
        report(&mut state, failure());
        assert_eq!(notice(&state), "Hosting ended: synthetic failure");

        // A host that exited with only its capture cleanup unconfirmed did stop: the notice
        // and the log say what was not confirmed, and name no window to check.
        let mut state = hosting();
        stop(&mut state);
        report(
            &mut state,
            ForegroundEvent::Ended(Ok(End::EndedWithProcess)),
        );
        let said =
            "Hosting stopped. Capture cleanup was not confirmed; it ended with the host process.";
        assert_eq!(notice(&state), said);
        assert_eq!(state.notice.as_ref().unwrap().tone, Tone::Warn);
        assert!(state.log[0].has_succeeded);
        assert_eq!(state.log[0].lines, [said]);
        assert_eq!(state.foreground, Foreground::Idle);

        let mut state = starting();
        stop(&mut state);
        report(&mut state, ForegroundEvent::Ended(Ok(End::Cancelled)));
        assert_eq!(notice(&state), "Hosting was not started.");
        assert!(state.log[0].has_succeeded && state.exit_error.is_none());
        // Another start is a new run, and nothing about the old one reaches it.
        let start = Effect::Foreground(ForegroundCommand::Start {
            run: 2,
            flags: Flags::default(),
        });
        assert_eq!(start_host(&mut state), [start]);
        let leased = ForegroundEvent::Leased {
            can_move: CAN_MOVE_TO_BACKGROUND,
        };
        assert!(report(&mut state, leased).is_empty());
        assert_eq!(state.foreground, Foreground::Starting { run: 2 });
    }

    #[test]
    fn stop_and_background_commands_are_answered_by_the_interface_that_hosts() {
        let mut state = hosting();
        assert!(key(&mut state, KeyCode::Char('x')).is_empty());
        assert!(matches!(state.overlay, Some(Overlay::Confirm(_))));
        assert_eq!(yes(&mut state), [STOP]);
        assert_eq!(state.foreground, Foreground::Stopping { run: 1 });
        assert!(state.running.is_none(), "no CLI command runs for it");
        // The stop is asked once.
        key(&mut state, KeyCode::Char('x'));
        assert!(yes(&mut state).is_empty());

        // With no host started here the background keys run the CLI commands.
        let mut state = idle();
        let detach = key(&mut state, KeyCode::Char('s'));
        assert!(matches!(detach.as_slice(), [Effect::RunCommand { .. }]));
    }

    /// A Windows interface inside a job that could end its host with it holds a lease that
    /// cannot move: `s` and "Keep hosting in the background" say why and start nothing, and
    /// the quit card stays for another choice. The rule is the reducer's on every platform
    /// that moves a host; only a Windows worker reports such a lease.
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[test]
    fn a_lease_that_cannot_move_keeps_its_host_here_and_says_why() {
        const KEPT: &str = rdx_words::host::TUI_HOST_KEPT_IN_JOB;
        let mut state = starting();
        report(&mut state, ForegroundEvent::Leased { can_move: false });
        assert!(key(&mut state, KeyCode::Char('s')).is_empty());
        assert_eq!(notice(&state), KEPT);
        assert!(state.running.is_none() && !is_handing_over(&state));

        quit_key(&mut state, 'q');
        key(&mut state, KeyCode::Up);
        assert!(key(&mut state, KeyCode::Enter).is_empty());
        assert!(matches!(state.overlay, Some(Overlay::QuitHosting(_))));
        assert_eq!(notice(&state), KEPT);
        assert!(state.running.is_none() && !state.quit_after_transfer);
        assert!(state.foreground.is_hosting() && !state.is_shutting_down());
    }

    /// A Linux host cannot be handed over while it runs, and a Windows one only to the
    /// background owner of `--detach`: a start at sign-in would start a host of its own.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn a_background_start_or_a_startup_removal_is_refused_beside_the_host_started_here() {
        let refused: &[(char, &str)] = if cfg!(target_os = "windows") {
            &[('d', "before hosting at sign-in")]
        } else {
            &[
                ('s', "before hosting in the background"),
                ('d', "before hosting in the background"),
            ]
        };
        for &(background, expected) in refused {
            let mut state = hosting();
            assert!(key(&mut state, KeyCode::Char(background)).is_empty());
            assert!(notice(&state).contains(expected), "{}", notice(&state));
            assert!(state.running.is_none(), "{background}");
        }

        // Removing sign-in startup is refused before its question, also while a command runs.
        for is_command_running in [false, true] {
            let mut state = hosting();
            state.running = is_command_running.then(|| RunningCommand {
                label: "host allow-firewall".into(),
                reload: Reload::Host,
            });
            assert!(key(&mut state, KeyCode::Char('D')).is_empty());
            assert!(state.overlay.is_none(), "it is refused before its question");
            assert!(notice(&state).contains("before removing sign-in startup"));
            assert_eq!(state.foreground, Foreground::Hosting { run: 1 });
        }
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-host-catalog")
    ))]
    #[test]
    fn a_start_that_saves_lan_hosting_shows_it_and_holds_the_lan_key_until_the_host_is_up() {
        let mut state = idle();
        state.lan_hosting = Some(true);
        state.has_read_lan_hosting = true;
        let flags = Flags {
            lan: Some(false),
            ..Flags::default()
        };
        let begun = Effect::Foreground(ForegroundCommand::Start { run: 1, flags });
        assert_eq!(start(&mut state, flags, false), [begun]);
        assert_eq!(state.lan_hosting, Some(false));
        // The worker is saving the setting: a second save beside it could undo or break it.
        assert!(key(&mut state, KeyCode::Char('L')).is_empty());
        assert!(state.running.is_none());
        assert!(notice(&state).contains("still starting"));
        // Once the host is up the key turns around what the start saved.
        report(
            &mut state,
            ForegroundEvent::Leased {
                can_move: CAN_MOVE_TO_BACKGROUND,
            },
        );
        let argv = ["host", "lan", "on"].map(String::from).to_vec();
        assert_eq!(
            key(&mut state, KeyCode::Char('L')),
            [Effect::RunCommand { argv }]
        );
    }

    /// What only a macOS host does: a background start adopts the host this interface runs.
    #[cfg(target_os = "macos")]
    mod hand_over {
        use super::*;
        use crate::tui::state::HostQuitChoice;

        fn detach() -> Effect {
            let argv = ["host", "--detach"].map(String::from).to_vec();
            Effect::RunCommand { argv }
        }

        fn done(error: Option<&str>) -> Msg {
            Msg::CommandDone(CommandOutcome {
                lines: Vec::new(),
                error: error.map(str::to_owned),
                was_redacted: false,
            })
        }

        fn transferred() -> ForegroundEvent {
            ForegroundEvent::Ended(Ok(End::Transferred))
        }

        /// A start that came with only the LAN hosting flag.
        fn lan_only(enabled: bool) -> Flags {
            Flags {
                lan: Some(enabled),
                ..Flags::default()
            }
        }

        /// A read of a host that keeps the setting it started with lands with `status`.
        fn host_read(state: &mut State, status: HostStatus) -> Vec<Effect> {
            super::host_read(state, status, (true, Answer::Keeps))
        }

        /// The quit card with "Keep hosting in the background" chosen.
        fn keep(state: &mut State) -> Vec<Effect> {
            quit_key(state, 'q');
            key(state, KeyCode::Up);
            let Some(Overlay::QuitHosting(card)) = &state.overlay else {
                panic!("no quit card");
            };
            assert_eq!(card.choice(), HostQuitChoice::Keep);
            key(state, KeyCode::Enter)
        }

        #[test]
        fn a_background_start_takes_the_running_host_over_and_the_interface_stays() {
            for (letter, word) in [('s', "--detach"), ('d', "--daemon")] {
                let mut state = hosting();
                let argv = ["host", word].map(String::from).to_vec();
                assert_eq!(
                    key(&mut state, KeyCode::Char(letter)),
                    [Effect::RunCommand { argv }]
                );
                report(&mut state, transferred());
                assert_eq!(state.foreground, Foreground::Idle);
                assert_eq!(notice(&state), "Hosting continues in the background.");
                update(&mut state, done(None));
                assert!(!state.should_quit && !state.is_shutting_down());
            }
            // Before the host has its lease there is nothing to take over, and a host that
            // is stopping is not kept.
            let mut state = starting();
            assert!(key(&mut state, KeyCode::Char('s')).is_empty());
            assert!(notice(&state).contains("still starting"));
            let mut state = hosting();
            stop(&mut state);
            assert!(key(&mut state, KeyCode::Char('s')).is_empty());
            assert_eq!(notice(&state), "The host is stopping.");
        }

        #[test]
        fn keeping_the_host_leaves_only_after_the_hand_over_and_its_command_both_ended() {
            for is_command_first in [true, false] {
                let mut state = hosting();
                assert_eq!(keep(&mut state), [detach()]);
                assert!(state.overlay.is_none() && !state.is_shutting_down());
                let mut reports = [
                    done(None),
                    Msg::ForegroundHost {
                        run: 1,
                        event: transferred(),
                    },
                ];
                if !is_command_first {
                    reports.reverse();
                }
                let [first, second] = reports;
                update(&mut state, first);
                assert!(!state.should_quit, "{is_command_first}");
                update(&mut state, second);
                assert!(state.should_quit && state.exit_error.is_none());
            }
        }

        #[test]
        fn a_hand_over_that_failed_or_a_host_that_ended_instead_keeps_the_interface_open() {
            let mut state = hosting();
            keep(&mut state);
            update(&mut state, done(Some("synthetic failure")));
            assert!(!state.should_quit && state.foreground.is_hosting());
            // A later hand-over, asked for with `s`, no longer quits.
            key(&mut state, KeyCode::Char('s'));
            report(&mut state, transferred());
            update(&mut state, done(None));
            assert!(!state.should_quit);

            let mut state = hosting();
            keep(&mut state);
            report(&mut state, ForegroundEvent::Ended(Err("synthetic".into())));
            update(&mut state, done(Some("synthetic failure")));
            assert!(!state.should_quit && !state.is_shutting_down());
        }

        #[test]
        fn keeping_is_offered_only_for_a_host_that_runs_and_never_beside_a_command() {
            let mut state = starting();
            assert!(keep(&mut state).is_empty());
            assert!(matches!(state.overlay, Some(Overlay::QuitHosting(_))));
            assert!(notice(&state).contains("still starting"));

            let mut state = hosting();
            state.running = Some(RunningCommand {
                label: "host lan on".into(),
                reload: Reload::Host,
            });
            assert!(keep(&mut state).is_empty());
            assert!(matches!(state.overlay, Some(Overlay::QuitHosting(_))));
            assert!(!state.quit_after_transfer);
        }

        #[test]
        fn a_start_beside_a_background_host_asks_that_host_for_a_code_as_the_cli_does() {
            let mut state = idle();
            state.host = host_with(HostMode::Native);
            let request = Effect::RequestHostCode {
                instance: INSTANCE.into(),
            };
            let asked = key(&mut state, KeyCode::Char('h'));
            assert_eq!(asked.as_slice(), std::slice::from_ref(&request));
            assert_eq!(state.foreground, Foreground::Idle);
            assert!(notice(&state).contains("already hosting this computer in the background"));

            // A LAN flag is saved first. A host that follows the setting changes what it
            // listens on, so the code is asked for once that host was read again.
            const LISTENS: &str = "LAN hosting is on for this and later host starts. The running host is listening on this network now.";
            let mut state = idle();
            state.host = host_with(HostMode::Native);
            let argv = ["host", "lan", "on"].map(String::from).to_vec();
            let save = Effect::RunCommand { argv };
            assert_eq!(start(&mut state, lan_only(true), true), [save]);
            assert_eq!(state.running.as_ref().unwrap().label, "host lan on");
            // A read that lands while the setting is being saved is of the host as it was.
            let effects = host_read(&mut state, host_with(HostMode::Native));
            assert!(!effects.contains(&request), "{effects:?}");
            let listens = Msg::CommandDone(CommandOutcome {
                lines: vec![LISTENS.into()],
                error: None,
                was_redacted: false,
            });
            let effects = update(&mut state, listens);
            assert!(!effects.contains(&request), "{effects:?}");
            // The code card opens next, so the answer does not say to press `c` for one.
            assert_eq!(notice(&state), LISTENS);
            let effects = host_read(&mut state, host_with(HostMode::Native));
            assert!(effects.contains(&request), "{effects:?}");
            assert!(state.shows_qr && state.foreground == Foreground::Idle);
            // A later read asks for no second code.
            update(&mut state, Msg::HostCodeUnchanged);
            let effects = host_read(&mut state, host_with(HostMode::Native));
            assert!(!effects.contains(&request), "{effects:?}");
        }

        /// A code is owed only by a setting that was saved, and given only by a host that
        /// has one once it was read again: one that stopped listening on this network has
        /// none, and the notice about the setting it took stays as it is.
        #[test]
        fn a_start_beside_a_background_host_asks_for_no_code_the_host_cannot_give() {
            let request = Effect::RequestHostCode {
                instance: INSTANCE.into(),
            };
            let without_lan = || {
                let snapshot = HostSnapshot::default();
                let info = HostInfo::with_mode(INSTANCE, &snapshot, HostMode::Native);
                HostStatus::Hosting(Box::new(info))
            };
            let mut state = idle();
            state.host = host_with(HostMode::Native);
            start(&mut state, lan_only(false), false);
            update(&mut state, done(None));
            let saved = notice(&state).to_owned();
            let effects = host_read(&mut state, without_lan());
            assert!(!effects.contains(&request), "{effects:?}");
            assert_eq!(notice(&state), saved);

            // A setting that could not be saved asks for nothing.
            let mut state = idle();
            state.host = host_with(HostMode::Native);
            start(&mut state, lan_only(true), false);
            update(&mut state, done(Some("synthetic failure")));
            let effects = host_read(&mut state, host_with(HostMode::Native));
            assert!(!effects.contains(&request), "{effects:?}");
            // Nor does the next command that succeeds.
            assert!(!key(&mut state, KeyCode::Char('L')).is_empty());
            update(&mut state, done(None));
            let effects = host_read(&mut state, host_with(HostMode::Native));
            assert!(!effects.contains(&request), "{effects:?}");
        }

        /// `/host up --media-inside-tailscale` beside a background host saves the route
        /// through the command that saves it, as the CLI's start does, and the code it owes
        /// follows the read. Two settings are turned away before either is saved.
        #[test]
        fn a_start_beside_a_background_host_saves_the_media_route_one_setting_at_a_time() {
            use rdx_session::access::media::MediaRoute;
            let mut state = idle();
            state.host = host_with(HostMode::Native);
            state.media_route = Some(MediaRoute::Any);
            let media = Flags {
                media: Some(true),
                ..Flags::default()
            };
            let argv = ["host", "media", "inside-tailscale", "on"]
                .map(String::from)
                .to_vec();
            assert_eq!(
                start(&mut state, media, false),
                [Effect::RunCommand { argv }]
            );
            assert_eq!(
                state.running.as_ref().unwrap().label,
                "host media inside-tailscale on"
            );
            assert_eq!(state.foreground, Foreground::Idle);

            let mut state = idle();
            state.host = host_with(HostMode::Native);
            state.media_route = Some(MediaRoute::Any);
            let both = Flags {
                lan: Some(false),
                media: Some(true),
                audio: None,
                mic: None,
            };
            assert!(start(&mut state, both, false).is_empty());
            assert_eq!(notice(&state), ONE_SETTING_AT_A_TIME);
            assert!(state.running.is_none());
        }

        #[test]
        fn a_quit_key_or_a_stop_during_the_hand_over_waits_for_it() {
            const MOVING: &str = "Moving hosting to the background…";
            let mut state = hosting();
            keep(&mut state);
            let is_left_alone = |state: &State| {
                state.overlay.is_none() && !state.is_shutting_down() && notice(state) == MOVING
            };
            for letter in ['c', 'd', 'q'] {
                assert!(quit_key(&mut state, letter).is_empty(), "{letter}");
                assert!(is_left_alone(&state), "{letter}");
            }
            // The command has finished, and the host has not yet said that it was taken over.
            update(&mut state, done(None));
            assert!(quit_key(&mut state, 'q').is_empty() && is_left_alone(&state));
            assert!(key(&mut state, KeyCode::Char('x')).is_empty() && is_left_alone(&state));
            assert!(state.foreground.is_hosting());
            report(&mut state, transferred());
            assert!(state.should_quit && state.exit_error.is_none());

            // A hand-over asked for with `s` is not stopped under way either.
            let mut state = hosting();
            key(&mut state, KeyCode::Char('s'));
            assert!(quit_key(&mut state, 'q').is_empty() && is_left_alone(&state));
            assert!(key(&mut state, KeyCode::Char('x')).is_empty() && is_left_alone(&state));
            // Nor once its command has succeeded, before the host has said that it was taken.
            update(&mut state, done(None));
            assert!(key(&mut state, KeyCode::Char('x')).is_empty());
            assert_eq!(notice(&state), MOVING);
            assert!(quit_key(&mut state, 'q').is_empty() && is_left_alone(&state));
            assert!(state.foreground.is_hosting());
            report(&mut state, transferred());
            assert!(!state.should_quit && !is_handing_over(&state));
            // The host is a background host from here on, and `x` asks about stopping that.
            state.host = host_with(HostMode::Native);
            key(&mut state, KeyCode::Char('x'));
            assert!(matches!(state.overlay, Some(Overlay::Confirm(_))));

            // A background start that failed took nothing over, so the host can be stopped.
            let mut state = hosting();
            key(&mut state, KeyCode::Char('s'));
            update(&mut state, done(Some("synthetic failure")));
            key(&mut state, KeyCode::Char('x'));
            assert_eq!(yes(&mut state), [STOP]);
        }

        #[test]
        fn a_code_request_that_outlives_the_hand_over_is_not_doubled_by_the_code_key() {
            let mut state = hosting();
            state.host = host_with(HostMode::Interface);
            let request = Effect::RequestHostCode {
                instance: INSTANCE.into(),
            };
            assert_eq!(tick(&mut state, Duration::from_millis(100)), [request]);
            key(&mut state, KeyCode::Char('s'));
            update(&mut state, done(None));
            report(&mut state, transferred());
            // The host is busy with that request, so a second one would only fail unexplained.
            state.host = host_with(HostMode::Native);
            assert!(key(&mut state, KeyCode::Char('c')).is_empty());
            assert!(notice(&state).contains("already running"));
            assert!(state.running.is_none());
            // Its answer is not shown: nobody asked the background host for it.
            update(&mut state, Msg::HostCodeFailed("synthetic".into()));
            let asked = key(&mut state, KeyCode::Char('c'));
            assert!(matches!(asked.as_slice(), [Effect::RequestHostCode { .. }]));
        }

        #[test]
        fn a_signal_during_the_hand_over_waits_for_it_and_stops_a_host_that_was_not_taken() {
            for message in [Msg::Terminate, Msg::InputLost] {
                let mut state = hosting();
                keep(&mut state);
                assert!(update(&mut state, message).is_empty(), "no stop");
                assert!(state.is_shutting_down() && !state.should_quit);
                assert!(!update(&mut state, done(None)).contains(&STOP));
                report(&mut state, transferred());
                assert!(state.should_quit && state.exit_error.is_none());
            }

            let mut state = hosting();
            keep(&mut state);
            update(&mut state, Msg::Terminate);
            let effects = update(&mut state, done(Some("synthetic failure")));
            assert!(effects.contains(&STOP), "{effects:?}");
            report(&mut state, ForegroundEvent::Ended(Ok(End::Stopped)));
            assert!(state.should_quit && state.exit_error.is_none());
        }

        #[test]
        fn a_quit_that_was_to_stop_the_host_says_when_the_host_runs_on_instead() {
            // Another command adopted the host while the stop was on its way.
            let mut state = hosting();
            assert_eq!(update(&mut state, Msg::Terminate), [STOP]);
            report(&mut state, transferred());
            assert!(state.should_quit);
            let error = state.exit_error.as_deref().unwrap();
            assert!(error.contains("continues") && error.contains("rdx host down"));
            assert!(!state.log[0].lines.is_empty());
        }

        #[test]
        fn the_hosts_own_report_shows_the_lease_of_this_interface_as_its_own() {
            let mut state = hosting();
            let read = |state: &mut State| host_read(state, host_with(HostMode::Terminal));
            read(&mut state);
            assert_eq!(state.host, host_with(HostMode::Interface));

            // A read that lands before the lease does is of the same host, so `c` right
            // after the lease never sends the person to a terminal for the code.
            let mut state = starting();
            read(&mut state);
            assert_eq!(state.host, host_with(HostMode::Interface));
            report(
                &mut state,
                ForegroundEvent::Leased {
                    can_move: CAN_MOVE_TO_BACKGROUND,
                },
            );
            let request = Effect::RequestHostCode {
                instance: INSTANCE.into(),
            };
            assert_eq!(key(&mut state, KeyCode::Char('c')), [request]);
            // It is still this interface's host while it stops.
            stop(&mut state);
            read(&mut state);
            assert_eq!(state.host, host_with(HostMode::Interface));

            // A terminal's host, read while this interface hosts nothing, stays a terminal's.
            let mut state = idle();
            read(&mut state);
            assert_eq!(state.host, host_with(HostMode::Terminal));
        }
    }

    #[test]
    fn the_host_started_here_can_be_stopped_while_a_command_runs() {
        let mut state = hosting();
        state.running = Some(RunningCommand {
            label: "host allow-firewall".into(),
            reload: Reload::Host,
        });
        assert!(key(&mut state, KeyCode::Char('x')).is_empty());
        assert!(matches!(state.overlay, Some(Overlay::Confirm(_))));
        assert_eq!(yes(&mut state), [STOP]);
        assert_eq!(state.foreground, Foreground::Stopping { run: 1 });
        assert!(state.running.is_some(), "the other command runs on");
    }

    #[test]
    fn a_quit_question_that_is_not_answered_with_a_quit_gives_the_code_prompt_back() {
        let awaiting_code = || {
            let mut state = hosting();
            state.session = Session::NeedCode {
                label: "Synthetic".into(),
                entry: Default::default(),
                expires: state.now + Duration::from_secs(120),
            };
            state.overlay = Some(Overlay::Code);
            assert!(quit_key(&mut state, 'd').is_empty());
            assert!(matches!(state.overlay, Some(Overlay::QuitHosting(_))));
            state
        };
        for cancel in [KeyCode::Esc, KeyCode::Char('n'), KeyCode::Enter] {
            let mut state = awaiting_code();
            assert!(key(&mut state, cancel).is_empty());
            assert_eq!(state.overlay, Some(Overlay::Code), "{cancel:?}");
            assert!(matches!(state.session, Session::NeedCode { .. }));
        }
        // The host ending by itself takes the question away, and not the prompt with it.
        let mut state = awaiting_code();
        report(&mut state, ForegroundEvent::Ended(Err("synthetic".into())));
        assert_eq!(state.overlay, Some(Overlay::Code));
    }

    #[test]
    fn quitting_asks_first_and_then_waits_for_the_host_to_stop() {
        for letter in ['c', 'd', 'q'] {
            let mut state = hosting();
            assert!(quit_key(&mut state, letter).is_empty());
            let cancel = HostQuitCard::CANCEL;
            let card = Overlay::QuitHosting(HostQuitCard { selected: cancel });
            assert_eq!(state.overlay.as_ref(), Some(&card), "{letter}");
            // A second press neither quits nor stops the host.
            assert!(quit_key(&mut state, letter).is_empty());
            assert!(state.overlay.is_some() && !state.is_shutting_down());
            // Cancel is the default.
            assert!(key(&mut state, KeyCode::Enter).is_empty());
            assert!(state.overlay.is_none() && state.foreground.is_hosting());

            quit_key(&mut state, letter);
            for _ in 0..HostQuitCard::CANCEL {
                key(&mut state, KeyCode::Up);
            }
            assert_eq!(key(&mut state, KeyCode::Enter), [STOP]);
            assert!(state.is_shutting_down() && !state.should_quit);
            assert!(key(&mut state, KeyCode::Char('h')).is_empty(), "keys wait");
            report(&mut state, ForegroundEvent::Ended(Ok(End::Stopped)));
            assert!(state.should_quit);
            assert_eq!(state.exit_error, None);
        }
    }

    #[test]
    fn a_signal_or_a_lost_terminal_stops_the_host_without_asking() {
        for message in [Msg::Terminate, Msg::InputLost] {
            let mut state = starting();
            assert_eq!(update(&mut state, message), [STOP]);
            assert!(state.overlay.is_none() && !state.should_quit);
            report(&mut state, ForegroundEvent::Ended(Ok(End::Cancelled)));
            assert!(state.should_quit && state.exit_error.is_none());
        }
    }

    #[test]
    fn a_quit_leaves_without_an_error_when_the_host_exited_with_capture_cleanup_unconfirmed() {
        let mut state = hosting();
        assert_eq!(update(&mut state, Msg::Terminate), [STOP]);
        report(
            &mut state,
            ForegroundEvent::Ended(Ok(End::EndedWithProcess)),
        );
        assert!(state.should_quit);
        assert_eq!(state.exit_error, None);
    }

    #[test]
    fn leaving_waits_for_the_session_and_the_host_and_reports_a_host_that_failed_to_stop() {
        let mut state = hosting();
        state.session = Session::Connected {
            label: "Synthetic".into(),
        };
        let effects = update(&mut state, Msg::Terminate);
        assert_eq!(effects[0], STOP);
        assert!(effects.contains(&Effect::Session(SessionCommand::Shutdown)));
        let failed = "Windows host exit and cleanup were not confirmed.";
        report(&mut state, ForegroundEvent::Ended(Err(failed.into())));
        assert!(!state.should_quit, "the session has not closed yet");
        assert!(state.exit_error.as_deref().unwrap().contains(failed));
    }

    #[test]
    fn a_host_that_never_confirms_its_stop_ends_the_wait_as_an_error() {
        let mut state = hosting();
        update(&mut state, Msg::Terminate);
        tick(&mut state, STOP_DEADLINE - Duration::from_secs(1));
        assert!(!state.should_quit && state.exit_error.is_none());
        tick(&mut state, Duration::from_secs(1));
        assert!(state.should_quit);
        assert!(state
            .exit_error
            .as_deref()
            .unwrap()
            .contains("did not confirm"));

        // Stopped with `x`, the interface stays and goes on waiting for the answer.
        let mut state = hosting();
        stop(&mut state);
        tick(&mut state, STOP_DEADLINE * 2);
        assert_eq!(state.foreground, Foreground::Stopping { run: 1 });
        assert!(!state.should_quit);
    }

    /// Code requests need a host that answers this interface, which only some builds have.
    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-host-catalog")
    ))]
    mod codes {
        use super::*;
        use crate::tui::host_code::{after_draw, Issue};
        use crate::tui::session::SecretCode;
        use crate::tui::state::ConfirmCard;
        use rdx_control::client_owner::wire::PairingCode;
        use std::sync::mpsc::{self, Receiver};

        /// How the reducer sees the host this interface started, which gives it a code.
        const ISSUING: HostMode = HostMode::Interface;

        fn request() -> Effect {
            Effect::RequestHostCode {
                instance: INSTANCE.into(),
            }
        }

        /// The request the interface makes by itself in the place of a code it showed, which
        /// first asks whether the host's last code was used up.
        fn renewal() -> Effect {
            Effect::RenewHostCode {
                instance: INSTANCE.into(),
            }
        }

        /// Hosting from here, with the host listening on this network.
        fn listening() -> State {
            let mut state = hosting();
            state.host = host_with(ISSUING);
            state
        }

        fn code(letters: &[u8; 8]) -> (Msg, Receiver<bool>) {
            let (shown, answer) = mpsc::channel();
            let message = Msg::HostCode(Issue {
                code: Box::new(SecretCode(PairingCode::parse(letters).unwrap())),
                qr: None,
                lan_address: "192.0.2.20".into(),
                expires_in: Duration::from_secs(120),
                shown,
            });
            (message, answer)
        }

        /// The host answers the request with a code, and a frame shows its card.
        fn deliver(state: &mut State, letters: &[u8; 8]) -> bool {
            let (message, answer) = code(letters);
            update(state, message);
            let size = state.size;
            after_draw(state, size);
            answer.try_recv().unwrap_or(false)
        }

        fn shown_code(state: &State) -> Option<&[u8; 8]> {
            match &state.overlay {
                Some(Overlay::HostCode { code, .. }) => Some(code.0.as_bytes()),
                _ => None,
            }
        }

        #[test]
        fn the_first_code_is_asked_for_once_the_host_listens_on_this_network() {
            let mut state = hosting();
            assert!(tick(&mut state, Duration::from_secs(1)).is_empty());
            state.host = host_with(ISSUING);
            assert_eq!(tick(&mut state, Duration::from_millis(100)), [request()]);
            assert!(state.running.is_none(), "commands stay available meanwhile");
            assert!(tick(&mut state, Duration::from_secs(5)).is_empty(), "once");
            assert!(deliver(&mut state, b"ABCD2345"));
            assert_eq!(shown_code(&state), Some(b"ABCD2345"));
        }

        /// The first code goes with the LAN hosting a host starts with. A host that said it
        /// keeps LAN hosting off gives none by itself once that is turned on: the answer of
        /// the switch says to press `c`, and a card nobody asked for would take the screen.
        #[test]
        fn lan_hosting_turned_on_while_the_host_runs_brings_no_code_until_c_asks() {
            let mut state = hosting();
            host_read(&mut state, without_lan(), (false, SAYS_OFF));
            let effects = host_read(&mut state, host_with(ISSUING), (true, SAYS_ON));
            assert!(!effects.contains(&request()), "{effects:?}");
            assert!(tick(&mut state, Duration::from_secs(1)).is_empty());
            assert_eq!(key(&mut state, KeyCode::Char('c')), [request()]);
            // The report can trail the host. One that still says off beside a host that
            // listens takes back no code that was asked for.
            host_read(&mut state, host_with(ISSUING), (true, SAYS_OFF));
            assert!(deliver(&mut state, b"ABCD2345"));
            assert_eq!(shown_code(&state), Some(b"ABCD2345"));

            // A host also says off after a read of the setting that gave no answer, and
            // still owes its first code then: the setting is saved as on, and the card
            // opens once the host listens, as its terminal would print the code.
            let mut state = hosting();
            host_read(&mut state, without_lan(), (true, SAYS_OFF));
            host_read(&mut state, host_with(ISSUING), (true, SAYS_ON));
            assert_eq!(tick(&mut state, Duration::from_millis(100)), [request()]);
        }

        /// A host that starts with LAN hosting off owes no first code from the moment of
        /// its lease. The read that shows it keeping LAN hosting off can land after `L`
        /// has turned it on, and the answer of `L` says to press `c`: no card opens by
        /// itself then either.
        #[test]
        fn a_host_that_started_without_lan_hosting_owes_no_code_once_it_is_turned_on() {
            let mut state = idle();
            state.lan_hosting = Some(false);
            state.has_read_lan_hosting = true;
            start_host(&mut state);
            report(
                &mut state,
                ForegroundEvent::Leased {
                    can_move: CAN_MOVE_TO_BACKGROUND,
                },
            );
            // `L` before any read has shown the host that runs.
            let argv = ["host", "lan", "on"].map(String::from).to_vec();
            let switched = key(&mut state, KeyCode::Char('L'));
            assert_eq!(switched, [Effect::RunCommand { argv }]);
            let saved = CommandOutcome {
                lines: Vec::new(),
                error: None,
                was_redacted: false,
            };
            update(&mut state, Msg::CommandDone(saved));
            let effects = host_read(&mut state, host_with(ISSUING), (true, SAYS_ON));
            assert!(!effects.contains(&request()), "{effects:?}");
            assert!(tick(&mut state, Duration::from_secs(1)).is_empty());
            assert_eq!(key(&mut state, KeyCode::Char('c')), [request()]);
        }

        /// A host that closed LAN hosting took back the code it gave. The card owns every
        /// key, so the switch came from a command elsewhere, and the card would otherwise
        /// show that code and a join address the host no longer takes until it expires.
        #[test]
        fn a_code_card_closes_once_the_host_says_that_it_closed_lan_hosting() {
            const CLOSED: &str =
                "The host stopped listening on this network, so its pairing code no longer works.";
            let mut state = listening();
            tick(&mut state, Duration::from_millis(100));
            deliver(&mut state, b"ABCD2345");
            // A report that says off beside a host that still listens trails that host.
            host_read(&mut state, host_with(ISSUING), (false, SAYS_OFF));
            assert_eq!(shown_code(&state), Some(b"ABCD2345"));
            host_read(&mut state, without_lan(), (false, SAYS_OFF));
            assert!(state.overlay.is_none());
            assert_eq!(notice(&state), CLOSED);
            assert_eq!(state.notice.as_ref().unwrap().tone, Tone::Warn);
            // LAN hosting that is turned on again renews nothing by itself.
            host_read(&mut state, host_with(ISSUING), (true, SAYS_ON));
            let later = tick(&mut state, CODE_RENEW_AFTER * 2);
            assert!(!later.contains(&request()), "{later:?}");
            assert!(!later.contains(&renewal()), "{later:?}");

            // The card of a background host, which only macOS can show, closes as well.
            if cfg!(target_os = "macos") {
                let mut state = idle();
                state.host = host_with(HostMode::Native);
                assert_eq!(key(&mut state, KeyCode::Char('c')), [request()]);
                deliver(&mut state, b"ABCD2345");
                let closed =
                    HostInfo::with_mode(INSTANCE, &HostSnapshot::default(), HostMode::Native);
                let closed = HostStatus::Hosting(Box::new(closed));
                host_read(&mut state, closed, (false, SAYS_OFF));
                assert!(state.overlay.is_none());
                assert_eq!(notice(&state), CLOSED);
            }
        }

        #[test]
        fn an_open_card_is_replaced_by_the_next_code_and_a_closed_one_stays_closed() {
            let mut state = listening();
            tick(&mut state, Duration::from_millis(100));
            deliver(&mut state, b"ABCD2345");
            assert!(tick(&mut state, CODE_RENEW_AFTER - Duration::from_secs(1)).is_empty());
            assert_eq!(tick(&mut state, Duration::from_secs(1)), [renewal()]);
            assert!(
                deliver(&mut state, b"WXYZ6789"),
                "the new code is acknowledged"
            );
            assert_eq!(shown_code(&state), Some(b"WXYZ6789"));

            key(&mut state, KeyCode::Esc);
            assert!(tick(&mut state, CODE_RENEW_AFTER * 2).is_empty());
            // `c` asks again, and renewing resumes with its card.
            assert_eq!(key(&mut state, KeyCode::Char('c')), [request()]);
            assert!(
                key(&mut state, KeyCode::Char('c')).is_empty(),
                "one at a time"
            );
            assert!(notice(&state).contains("already running"));
            assert!(deliver(&mut state, b"ABCD2345"));
            assert_eq!(tick(&mut state, CODE_RENEW_AFTER), [renewal()]);
        }

        /// A renewal that finds the host's last code used up asks for no code, by the host's
        /// word: whoever used its starts needed no code to do so. The card of that code closes
        /// with the reason and the key, nothing is asked for again by itself, and `c` still
        /// asks, without asking first. A renewal of a code that was not used up goes on.
        #[test]
        fn a_code_that_was_used_up_is_not_renewed_until_c_asks_for_one() {
            use rdx_control::PairingLimit;
            for limit in [PairingLimit::Code, PairingLimit::Daily] {
                let mut state = listening();
                tick(&mut state, Duration::from_millis(100));
                assert!(deliver(&mut state, b"ABCD2345"));
                assert_eq!(tick(&mut state, CODE_RENEW_AFTER), [renewal()]);
                update(&mut state, Msg::HostCodeLimited(limit));
                assert!(state.overlay.is_none(), "{limit:?}");
                let said = crate::pairing_limit::line(limit, CODE_KEY, RESET_COMMAND);
                assert_eq!(notice(&state), said);
                assert_eq!(state.notice.as_ref().unwrap().tone, Tone::Warn);
                assert!(
                    tick(&mut state, CODE_RENEW_AFTER * 3).is_empty(),
                    "{limit:?}"
                );
                assert_eq!(key(&mut state, KeyCode::Char('c')), [request()]);
                assert!(deliver(&mut state, b"WXYZ6789"));
                assert_eq!(shown_code(&state), Some(b"WXYZ6789"));
                assert_eq!(tick(&mut state, CODE_RENEW_AFTER), [renewal()]);
            }
            // `c` while that renewal is on its way still asks, without asking first.
            let mut state = listening();
            tick(&mut state, Duration::from_millis(100));
            deliver(&mut state, b"ABCD2345");
            assert_eq!(tick(&mut state, CODE_RENEW_AFTER), [renewal()]);
            // The card takes every key, so it is closed first.
            key(&mut state, KeyCode::Esc);
            assert!(key(&mut state, KeyCode::Char('c')).is_empty());
            let asked = update(&mut state, Msg::HostCodeLimited(PairingLimit::Code));
            assert_eq!(asked, [request()]);
            assert!(deliver(&mut state, b"WXYZ6789"));
            assert_eq!(shown_code(&state), Some(b"WXYZ6789"));
        }

        #[test]
        fn a_question_on_screen_delays_the_request_instead_of_wasting_a_code() {
            let mut state = listening();
            state.overlay = Some(Overlay::Confirm(ConfirmCard {
                title: "Synthetic question".into(),
                detail: None,
                lines: Vec::new(),
                argv: Vec::new(),
                label: "synthetic".into(),
                reload: Reload::Nothing,
                selected: ConfirmCard::CANCEL,
                guard_until: None,
            }));
            assert!(tick(&mut state, Duration::from_secs(5)).is_empty());
            key(&mut state, KeyCode::Esc);
            // So does a terminal too small to draw the card.
            update(&mut state, Msg::Resize(20, 5));
            assert!(tick(&mut state, Duration::from_secs(5)).is_empty());
            update(&mut state, Msg::Resize(80, 24));
            assert_eq!(tick(&mut state, Duration::from_millis(100)), [request()]);
        }

        #[test]
        fn a_failed_request_is_retried_soon_and_after_three_slowly_with_a_notice() {
            let mut state = listening();
            assert_eq!(tick(&mut state, Duration::from_millis(100)), [request()]);
            // The count starts again after each slow wait, as it does for `rdx host`.
            for _cycle in 0..2 {
                for _ in 0..2 {
                    state.notify("Synthetic earlier notice.", Tone::Muted);
                    update(&mut state, Msg::HostCodeFailed("synthetic".into()));
                    assert!(!notice(&state).contains("unavailable"), "quiet at first");
                    assert!(tick(&mut state, CODE_RETRY - Duration::from_secs(1)).is_empty());
                    assert_eq!(tick(&mut state, Duration::from_secs(1)), [request()]);
                }
                update(&mut state, Msg::HostCodeUnchanged);
                assert!(notice(&state).starts_with(
                    "LAN pairing code is unavailable; hosting remains active and will retry."
                ));
                assert!(tick(&mut state, CODE_RETRY).is_empty());
                assert_eq!(tick(&mut state, CODE_RETRY_SLOW), [request()]);
            }
        }

        #[test]
        fn a_renewal_that_fails_closes_the_card_it_would_have_replaced_and_says_so() {
            let mut state = listening();
            tick(&mut state, Duration::from_millis(100));
            deliver(&mut state, b"ABCD2345");
            tick(&mut state, CODE_RENEW_AFTER);
            update(&mut state, Msg::HostCodeFailed("synthetic".into()));
            assert!(state.overlay.is_none());
            assert!(notice(&state).contains("could not be renewed"));
            assert_eq!(tick(&mut state, CODE_RETRY), [renewal()]);
        }

        #[test]
        fn a_failure_after_the_card_was_shown_closes_it_and_is_retried_like_any_other() {
            let mut state = listening();
            tick(&mut state, Duration::from_millis(100));
            assert!(deliver(&mut state, b"ABCD2345"));
            // The host could not be told that its code was shown, so it no longer holds it.
            for _ in 0..2 {
                update(&mut state, Msg::HostCodeFailed("synthetic".into()));
                assert!(state.overlay.is_none());
                assert!(notice(&state).contains("could not be renewed"));
                assert!(tick(&mut state, CODE_RETRY - Duration::from_secs(1)).is_empty());
                assert_eq!(tick(&mut state, Duration::from_secs(1)), [renewal()]);
                assert!(deliver(&mut state, b"WXYZ6789"));
            }
            // The third failure in a row slows the retries, although each code had its card.
            update(&mut state, Msg::HostCodeFailed("synthetic".into()));
            assert!(notice(&state).starts_with("LAN pairing code is unavailable"));
            assert!(tick(&mut state, CODE_RETRY).is_empty());
            assert_eq!(tick(&mut state, CODE_RETRY_SLOW), [renewal()]);
        }

        #[test]
        fn a_card_closed_while_its_renewal_is_on_its_way_stays_closed_until_asked_for() {
            for is_issued in [true, false] {
                let mut state = listening();
                tick(&mut state, Duration::from_millis(100));
                deliver(&mut state, b"ABCD2345");
                assert_eq!(tick(&mut state, CODE_RENEW_AFTER), [renewal()]);
                key(&mut state, KeyCode::Esc);
                if is_issued {
                    assert!(!deliver(&mut state, b"WXYZ6789"), "{is_issued}");
                } else {
                    update(&mut state, Msg::HostCodeFailed("synthetic".into()));
                }
                assert!(state.overlay.is_none(), "{is_issued}");
                assert!(tick(&mut state, CODE_RENEW_AFTER * 2).is_empty());
            }
            // `c` while that renewal is still on its way wants its answer after all.
            let mut state = listening();
            tick(&mut state, Duration::from_millis(100));
            deliver(&mut state, b"ABCD2345");
            tick(&mut state, CODE_RENEW_AFTER);
            key(&mut state, KeyCode::Esc);
            assert!(key(&mut state, KeyCode::Char('c')).is_empty());
            assert!(deliver(&mut state, b"WXYZ6789"));
            assert_eq!(shown_code(&state), Some(b"WXYZ6789"));
        }

        #[test]
        fn a_code_card_closes_with_the_host_and_a_late_code_for_it_is_dropped() {
            let mut state = listening();
            tick(&mut state, Duration::from_millis(100));
            deliver(&mut state, b"ABCD2345");
            tick(&mut state, CODE_RENEW_AFTER);
            report(&mut state, ForegroundEvent::Ended(Ok(End::Stopped)));
            assert!(state.overlay.is_none());
            // The renewal was still with the host when it stopped.
            assert!(!deliver(&mut state, b"WXYZ6789"));
            assert!(state.overlay.is_none());
            assert!(!format!("{state:?}").contains("WXYZ"));
        }

        #[test]
        fn a_restarted_host_closes_the_card_of_the_host_it_replaced_and_is_asked_anew() {
            let next = "b2".repeat(32);
            let mut state = listening();
            tick(&mut state, Duration::from_millis(100));
            deliver(&mut state, b"ABCD2345");
            let reload = report(&mut state, ForegroundEvent::Restarted);
            assert!(matches!(reload.as_slice(), [Effect::LoadHost { .. }]));
            assert!(state.overlay.is_none() && state.foreground.is_hosting());
            assert!(notice(&state).contains("restarted after permission setup"));
            // The last read named the host that is gone, so nothing is asked of it.
            assert!(tick(&mut state, Duration::from_secs(1)).is_empty());
            let snapshot = HostSnapshot {
                endpoints: vec![HostEndpoint {
                    transport: HostTransport::Lan,
                    address: "192.0.2.20:49379".parse().unwrap(),
                }],
                pairing: rdx_control::PairingAvailability::Closed,
                ..HostSnapshot::default()
            };
            state.host =
                HostStatus::Hosting(Box::new(HostInfo::with_mode(&next, &snapshot, ISSUING)));
            let request = Effect::RequestHostCode { instance: next };
            assert_eq!(tick(&mut state, Duration::from_millis(100)), [request]);

            // A card the person had closed stays closed across the restart.
            let mut state = listening();
            tick(&mut state, Duration::from_millis(100));
            deliver(&mut state, b"ABCD2345");
            key(&mut state, KeyCode::Esc);
            report(&mut state, ForegroundEvent::Restarted);
            state.host = host_with(ISSUING);
            assert!(tick(&mut state, CODE_RENEW_AFTER * 2).is_empty());
        }

        #[test]
        fn the_quit_question_takes_the_card_and_no_code_is_asked_for_behind_it() {
            let mut state = listening();
            tick(&mut state, Duration::from_millis(100));
            deliver(&mut state, b"ABCD2345");
            quit_key(&mut state, 'q');
            assert!(matches!(state.overlay, Some(Overlay::QuitHosting(_))));
            assert!(notice(&state).contains("hidden by the quit question"));
            assert!(tick(&mut state, CODE_RENEW_AFTER * 2).is_empty());
        }
    }

    #[cfg(target_os = "macos")]
    mod mac_worker {
        use super::super::platform::{end_of, lease_of, report, InterfaceOwner};
        use super::super::{End, Failure, ForegroundEvent};
        use crate::host_banner::{join_line, SelfName};
        use crate::installed_host::{Begun, CleanupPending, ForegroundEnd, HostEvent, LeaseOwner};
        use crate::tui::app::Msg;
        use crate::tui::state::LanClaim;
        use rdx_control::invitation::Mode;
        use rdx_control::{HostEndpoint, HostTransport};
        use std::io;
        use std::sync::mpsc::{channel, sync_channel};
        use std::sync::{Arc, Mutex};

        #[test]
        fn a_start_without_a_lease_is_a_cancellation_only_when_a_stop_was_asked() {
            let failed = || Err(io::Error::other("synthetic"));
            assert!(matches!(lease_of(failed(), true), Err(Ok(End::Cancelled))));
            let unasked = lease_of(failed(), false);
            assert!(matches!(unasked, Err(Err(Failure::Other(text))) if text == "synthetic"));
            // A background host that answered instead is said as such, unless the start was
            // called off meanwhile: then nothing is left to explain.
            let background = || {
                Ok(Begun::Background {
                    instance: "synthetic".into(),
                    snapshot: Box::default(),
                })
            };
            let unasked = lease_of(background(), false);
            assert!(matches!(unasked, Err(Err(Failure::AnotherHost))));
            assert!(matches!(
                lease_of(background(), true),
                Err(Ok(End::Cancelled))
            ));
        }

        #[test]
        fn a_lease_ends_stopped_handed_over_or_with_its_reason() {
            let never = || -> bool { panic!("nothing to wait for") };
            let stopped = end_of(Ok(ForegroundEnd::Stopped), true, never);
            assert_eq!(stopped, Ok(End::Stopped));
            let handed_over = end_of(Ok(ForegroundEnd::Transferred), true, never);
            assert_eq!(handed_over, Ok(End::Transferred));
            let failed = end_of(Err(io::Error::other("synthetic")), true, never);
            assert_eq!(failed, Err("synthetic".into()));
        }

        #[test]
        fn a_stop_answered_with_cleanup_pending_is_an_end_only_once_the_host_exited() {
            let pending = || Err(io::Error::new(io::ErrorKind::InvalidData, CleanupPending));
            let window = "Host cleanup is still pending. Check the installed host window.";
            let exited = end_of(pending(), true, || true);
            assert_eq!(exited, Ok(End::EndedWithProcess));
            // A host that stays may still hold input, and has a window to check.
            assert_eq!(end_of(pending(), true, || false), Err(window.into()));
            // A host that reports it without being asked to stop is not waited for, and
            // neither is a failure that only has the same words.
            let never = || -> bool { panic!("nothing to wait for") };
            assert_eq!(end_of(pending(), false, never), Err(window.into()));
            let same_words = Err(io::Error::new(io::ErrorKind::InvalidData, window));
            assert_eq!(end_of(same_words, true, never), Err(window.into()));
        }

        /// The lease words its advice for a terminal, and the interface names its own keys
        /// where that names one that does something else here, or a command it has keys
        /// for. What a line says of LAN hosting goes with it, because a switch can make it
        /// false while the host runs.
        /// The lease says that LAN hosting is off each time it is turned off; the tab
        /// shows one such line whenever it is so, and is given it once.
        #[test]
        fn the_lease_is_reported_with_one_header_and_each_join_line_once() {
            let endpoint = |transport, address: &str| HostEndpoint {
                transport,
                address: address.parse().unwrap(),
            };
            let first = vec![endpoint(HostTransport::Lan, "192.0.2.20:49379")];
            let moved = vec![
                endpoint(HostTransport::Lan, "192.0.2.21:49379"),
                endpoint(HostTransport::Lan, "192.0.2.20:49379"),
                endpoint(HostTransport::Tailscale, "198.51.100.7:49379"),
            ];
            let listening = |endpoints| HostEvent::Listening {
                instance: "synthetic".into(),
                endpoints,
            };
            let phone = rdx_words::peer::Device {
                name: Some("synthetic-phone"),
                os: None,
            };
            let let_in = rdx_words::peer::LetIn::Command("synthetic-phone");
            let refused = rdx_words::peer::refused_not_granted(phone, let_in);
            let (events, reported) = sync_channel(9);
            for event in [
                HostEvent::Notice("Permission is needed. Press Ctrl+C to cancel hosting.".into()),
                HostEvent::Notice(crate::host_lan::OFF_NOTICE.into()),
                listening(first.clone()),
                // The interface asks for its codes itself, so this is not passed on.
                HostEvent::Invitation {
                    instance: "synthetic".into(),
                    owner_nonce: "synthetic-nonce".into(),
                    mode: Mode::Initial,
                },
                listening(first),
                listening(moved),
                HostEvent::Notice(crate::host_lan::OFF_NOTICE.into()),
                HostEvent::Notice(refused.clone()),
            ] {
                events.send(event).unwrap();
            }
            drop(events);
            let (messages, inbox) = channel();
            report(7, reported, &messages, SelfName::fixed(None));
            drop(messages);
            let events: Vec<ForegroundEvent> = inbox
                .iter()
                .map(|message| match message {
                    Msg::ForegroundHost { run: 7, event } => event,
                    other => panic!("unexpected message {other:?}"),
                })
                .collect();
            let line = |text: &str| ForegroundEvent::Line(text.to_owned());
            let on_lan = |target: &str| {
                let text = join_line(HostTransport::Lan, target);
                ForegroundEvent::LanLine(text, LanClaim::On)
            };
            let lan_off = "LAN hosting is off. Viewers can join over Tailscale only. Press L on the Host tab to turn it on.";
            assert_eq!(
                events,
                [
                    line("Permission is needed. Press x on the Host tab to stop hosting."),
                    ForegroundEvent::LanLine(lan_off.into(), LanClaim::Off),
                    line("Hosting this Mac. It stops when this interface closes."),
                    on_lan("192.0.2.20"),
                    line(&join_line(HostTransport::Tailscale, "198.51.100.7")),
                    on_lan("192.0.2.21"),
                    line("synthetic-phone, one of your Tailscale devices, tried to join and has no RDX grant. To let it in: press t, select it and press s, then add the lines in the Tailscale admin console."),
                ]
            );
        }

        #[test]
        fn the_proof_of_the_lease_goes_only_to_the_host_that_was_leased() {
            let owned = Arc::new(Mutex::default());
            let (messages, inbox) = channel();
            let owner = InterfaceOwner {
                stop: Arc::default(),
                owned: Arc::clone(&owned),
                run: 7,
                messages,
            };
            let proof = |instance: &str| owned.lock().unwrap().proof_for(instance);
            assert_eq!(
                proof("first"),
                None,
                "a background host is asked without one"
            );
            owner.leased("first", "synthetic-nonce");
            assert_eq!(proof("first").as_deref(), Some("synthetic-nonce"));
            assert_eq!(proof("second"), None);
            assert!(inbox.try_recv().is_err(), "the first lease is no restart");
            // A permission restart gives the host a new instance under the same lease, and
            // the interface is told that the host it knew is gone.
            owner.leased("second", "synthetic-nonce");
            assert_eq!(proof("first"), None);
            assert_eq!(proof("second").as_deref(), Some("synthetic-nonce"));
            let is_restart = |message: Msg| {
                let restarted = ForegroundEvent::Restarted;
                matches!(message, Msg::ForegroundHost { run: 7, event } if event == restarted)
            };
            assert!(inbox.try_recv().is_ok_and(is_restart));
        }
    }

    #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
    mod worker {
        use super::super::platform::{end_of, LineSink};
        use super::*;
        use crate::host_banner;
        use std::io::{self, Write};
        use std::sync::mpsc;

        fn sink() -> (LineSink, mpsc::Receiver<Msg>) {
            let (messages, inbox) = mpsc::channel();
            let sink = LineSink {
                run: 7,
                messages,
                pending: Vec::new(),
                kept: host_banner::JoinLines::default(),
            };
            (sink, inbox)
        }

        fn lines(inbox: &mpsc::Receiver<Msg>) -> Vec<String> {
            inbox
                .try_iter()
                .map(|message| match message {
                    Msg::ForegroundHost {
                        run: 7,
                        event: ForegroundEvent::Line(text),
                    } => text,
                    other => panic!("unexpected message {other:?}"),
                })
                .collect()
        }

        #[test]
        fn output_becomes_one_clean_event_per_line_and_a_code_line_never_leaves() {
            let (mut sink, inbox) = sink();
            write!(sink, "Starting\u{1b}[31m ho").unwrap();
            assert!(lines(&inbox).is_empty(), "a line is posted when it ends");
            writeln!(sink, "sting…\r").unwrap();
            host_banner::write_code(&mut sink, b"ABCD2345", false).unwrap();
            writeln!(sink, "\n  rdx join 192.0.2.20").unwrap();
            // A line of RDX's own can be longer than the names `safe_text` bounds.
            let long = "Updating the firewall rules. ".repeat(10);
            writeln!(sink, "{long}").unwrap();
            // A device that tried to join is let in with the interface's keys here.
            let phone = rdx_words::peer::Device {
                name: Some("synthetic-phone"),
                os: None,
            };
            let let_in = rdx_words::peer::LetIn::Command("synthetic-phone");
            writeln!(
                sink,
                "{}",
                rdx_words::peer::refused_not_granted(phone, let_in)
            )
            .unwrap();
            assert_eq!(
                lines(&inbox),
                [
                    "Starting[31m hosting…",
                    "  rdx join 192.0.2.20",
                    long.trim_end(),
                    "synthetic-phone, one of your Tailscale devices, tried to join and has no RDX grant. To let it in: press t, select it and press s, then add the lines in the Tailscale admin console.",
                ]
            );
        }

        /// The hosting loop writes for a terminal. What it says of where the host listens
        /// is reported with where that stood, so that the tab drops the line once that
        /// changed: the address on this network, that the host listens nowhere, and that
        /// LAN hosting is off, which the tab says with its own key. The loop writes each
        /// of them again when it is so again, as after LAN hosting was switched off and
        /// on, and the tab is given each once.
        #[test]
        fn what_the_start_says_of_where_it_listens_is_reported_once_with_where_that_stood() {
            use crate::tui::state::LanClaim;
            const OFF_HERE: &str = "LAN hosting is off. Viewers can join over Tailscale only. Press L on the Host tab to turn it on.";
            const UNBOUND: &str = "Windows listeners are no longer bound.";
            let (mut sink, inbox) = sink();
            let join = host_banner::join_line(rdx_control::HostTransport::Lan, "192.0.2.20");
            for _ in 0..3 {
                writeln!(sink, "{join}").unwrap();
                writeln!(sink, "{UNBOUND}").unwrap();
                writeln!(sink, "{}", crate::host_lan::OFF_NOTICE).unwrap();
            }
            let reported: Vec<ForegroundEvent> = inbox
                .try_iter()
                .map(|message| match message {
                    Msg::ForegroundHost { run: 7, event } => event,
                    other => panic!("unexpected message {other:?}"),
                })
                .collect();
            let expected = [
                ForegroundEvent::LanLine(join, LanClaim::On),
                ForegroundEvent::LanLine(UNBOUND.into(), LanClaim::Nowhere),
                ForegroundEvent::LanLine(OFF_HERE.into(), LanClaim::Off),
            ];
            assert_eq!(reported, expected);
        }

        #[test]
        fn output_never_fails_because_a_failed_write_would_stop_hosting() {
            let (mut sink, inbox) = sink();
            drop(inbox);
            writeln!(sink, "nobody is listening").unwrap();
            sink.flush().unwrap();
        }

        #[test]
        fn a_stop_before_hosting_began_is_a_cancellation_and_any_other_error_a_failure() {
            use crate::windows_host::Hosted;
            let interrupted = || io::Error::new(io::ErrorKind::Interrupted, "closed");
            let other = || io::Error::other("synthetic");
            assert_eq!(end_of(Ok(Hosted::Stopped), true, true), Ok(End::Stopped));
            // A host that moved to the background runs on, also where a quit asked for it.
            assert_eq!(end_of(Ok(Hosted::Moved), true, true), Ok(End::Transferred));
            assert_eq!(end_of(Err(other()), true, false), Ok(End::Cancelled));
            assert_eq!(end_of(Err(interrupted()), true, true), Ok(End::Cancelled));
            assert_eq!(end_of(Err(other()), true, true), Err("synthetic".into()));
            assert_eq!(
                end_of(Err(interrupted()), false, false),
                Err("closed".into())
            );
        }

        #[test]
        fn only_the_refusal_of_a_running_host_is_reported_as_another_host() {
            use crate::windows_host::AlreadyHosting;
            let kind = io::ErrorKind::AlreadyExists;
            let refused = io::Error::new(kind, AlreadyHosting);
            assert_eq!(
                end_of(Err(refused), false, false),
                Err(Failure::AnotherHost)
            );
            // A file that already exists while the host package is installed has the same kind.
            let file = io::Error::new(kind, "synthetic file exists");
            let other = Failure::Other("synthetic file exists".into());
            assert_eq!(end_of(Err(file), false, false), Err(other));
        }
    }

    #[cfg(target_os = "linux")]
    mod linux_worker {
        use super::super::platform::end_of;
        use super::*;
        use crate::linux_host::AlreadyHosting;
        use std::io;

        #[test]
        fn a_stop_before_the_lease_is_a_cancellation_and_any_other_error_a_failure() {
            let other = || io::Error::other("synthetic");
            assert_eq!(end_of(Ok(()), false, true), Ok(End::Stopped));
            assert_eq!(end_of(Ok(()), true, true), Ok(End::Stopped));
            assert_eq!(end_of(Err(other()), true, false), Ok(End::Cancelled));
            // Once the host held its lease, a stop ends only with its confirmed cleanup.
            assert_eq!(end_of(Err(other()), true, true), Err("synthetic".into()));
            assert_eq!(end_of(Err(other()), false, false), Err("synthetic".into()));
        }

        /// Told by the error the hosting loop returns for a host that already runs, never
        /// by words that happen to match it.
        #[test]
        fn only_the_refusal_of_a_running_host_is_reported_as_another_host() {
            let refused = io::Error::new(io::ErrorKind::InvalidData, AlreadyHosting);
            assert_eq!(
                end_of(Err(refused), false, false),
                Err(Failure::AnotherHost)
            );
            let same_words = io::Error::new(io::ErrorKind::InvalidData, AlreadyHosting.to_string());
            assert_eq!(
                end_of(Err(same_words), false, false),
                Err(Failure::Other(AlreadyHosting.to_string()))
            );
        }
    }
}
