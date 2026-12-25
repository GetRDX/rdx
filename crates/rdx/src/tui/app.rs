//! Elm-style core: `update` is the only place state changes, and it reports the background
//! work to start as `Effect`s instead of doing it.
use super::access::{self, Asked};
use super::commands::CommandOutcome;
use super::foreground::{self, ForegroundCommand, ForegroundEvent};
use super::host_access::{self, Reading};
use super::host_audio;
use super::host_code;
use super::host_mic;
use super::host_p2p;
use super::host_status::HostStatus;
use super::join;
use super::lan_hosting;
use super::launch_update;
use super::listen;
use super::listen_worker::{ListenEvent, ProbeCommand};
use super::media_route;
use super::model::{
    DeviceList, DoctorData, Incomplete, NearbyRow, PairingList, SilentRow, TailnetRows,
    TailscaleView, Trackable, TrackingSaved,
};
use super::overlays;
use super::pairing_watch::{self, AutomaticName, SnapshotRequest};
use super::quit;
use super::remote_update;
use super::sections;
use super::session::{SessionCommand, SessionEvent};
use super::settings;
use super::state::{EntryKey, Overlay, Pane, State, Tab};
#[cfg(any(target_os = "macos", target_os = "windows"))]
use super::stream_pick;
use super::tailnet;
use super::tracking;
use super::ui::layout;
use crate::devices::Pairing;
use crate::host_access::snippet::{Refusal, Snippet, Source};
use crate::host_access::view::View;
use crate::host_lan::Answer;
use crate::own_host::SignIn;
use crate::tracked_devices::Change;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Position, Size};
use std::time::{Duration, Instant};

/// A second press of a quit key inside this window quits.
pub const QUIT_WINDOW: Duration = Duration::from_secs(2);
pub use rdx_devices::updates::REFRESH_INTERVAL;
/// The host's own report is cheap to read, so it is checked far more often than discovery.
pub const HOST_POLL_INTERVAL: Duration = Duration::from_secs(3);
/// Stopped LAN discovery is asked to start again this often, and on every refresh.
pub const LAN_RETRY_INTERVAL: Duration = Duration::from_secs(12);

#[derive(Debug)]
pub enum Msg {
    Key {
        key: KeyEvent,
        at: Instant,
    },
    Mouse(MouseEvent),
    /// Text pasted into the terminal; only an open command palette or name card takes it.
    Paste(String),
    Resize(u16, u16),
    Tick(Instant),
    /// The local Tailscale says something changed. It carries nothing that is believed:
    /// the list reads Tailscale again (`tailnet`).
    TailnetChanged,
    /// System Settings could not be opened at the Local Network list.
    #[cfg(target_os = "macos")]
    LocalNetworkSettingsUnopened,
    /// The read that a change asked for: the Tailscale machines as the status shows them
    /// now, and which of them were asked for their RDX status because they came online.
    Tailnet {
        seq: u64,
        result: Result<TailnetRows, String>,
    },
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    /// The applications `/stream` asked a host for, or why they could not be listed. None
    /// where the host cannot be asked (the local network).
    StreamApps {
        seq: u64,
        result: Result<Option<rdx_session::AppsAnswer>, String>,
    },
    /// The terminal input stream ended or failed; nothing can drive the interface any more.
    InputLost,
    /// A background thread panicked; the text is its panic message.
    WorkerFailed(String),
    /// The viewer-owner worker panicked: nothing it was asked for will be answered.
    SessionWorkerFailed(String),
    Devices {
        seq: u64,
        result: Result<DeviceList, String>,
    },
    Pairings {
        seq: u64,
        result: Result<PairingList, String>,
    },
    Doctor {
        seq: u64,
        data: DoctorData,
    },
    Tailscale {
        seq: u64,
        state: TailscaleView,
        /// The name Tailscale gives this computer; None unless it is running. Display only.
        computer: Option<String>,
    },
    /// The host loader read whether the installed host starts at sign-in. Sent ahead of the
    /// `Host` of the same read, and only by a read that asked it again (`Effect::LoadHost`).
    HostSignIn(SignIn),
    Host {
        seq: u64,
        status: HostStatus,
        /// The saved LAN hosting setting. None when it cannot be read.
        lan_hosting: Option<bool>,
        /// What that host does about the saved setting, by the report it saved.
        lan_running: Answer,
        /// The saved choice to keep media inside Tailscale, and what that host does about
        /// it, by the same report.
        media: media_route::Read,
        /// The saved choice to share this computer's sound, and what that host does about
        /// it, by the same report.
        audio: host_audio::Read,
        /// The saved choice to allow viewer microphone forwarding, what that host reported,
        /// and read-only virtual mic driver readiness.
        mic: host_mic::Read,
        /// The saved choice to allow direct peer-to-peer for Web Connect and guest links, and
        /// what that host does about it, by the same report.
        p2p: host_p2p::Read,
        /// What the same read found about who that host lets in over Tailscale.
        access: Reading,
    },
    /// What the access card asked to be read: the owner's devices with what each holds
    /// toward this computer, and the ones its host refused.
    AccessView {
        seq: u64,
        view: View,
    },
    /// The lines that grant access, which the access card asked for, or why there are none.
    AccessSnippet {
        seq: u64,
        snippet: Result<Snippet, Refusal>,
    },
    /// What the local Tailscale shows the device the access card waits for holds.
    AccessWait {
        seq: u64,
        grant: crate::host_access::view::Grant,
    },
    /// What the track card, `/track <name>` or `/untrack <name>` asked to be read: this owner's
    /// Tailscale machines and the tracked machines.
    Trackable {
        seq: u64,
        read: Trackable,
    },
    /// The worker answered one change to the tracked machines.
    TrackingSaved(TrackingSaved),
    /// The host issued a one-time pairing code for the Host tab's card. The interface answers on
    /// `shown`: true only after a frame that shows the card was drawn, false (or a closed
    /// channel) when the code was dropped first. The worker acknowledges the code to the host
    /// only after a true answer.
    #[cfg_attr(
        not(any(
            target_os = "macos",
            target_os = "linux",
            all(target_os = "windows", feature = "windows-host-catalog")
        )),
        allow(dead_code)
    )]
    HostCode(host_code::Issue),
    /// The host answered the code request without issuing a new code.
    #[cfg_attr(
        not(any(
            target_os = "macos",
            target_os = "linux",
            all(target_os = "windows", feature = "windows-host-catalog")
        )),
        allow(dead_code)
    )]
    HostCodeUnchanged,
    /// The code request failed; the text is the error, not yet cleaned for display.
    #[cfg_attr(
        not(any(
            target_os = "macos",
            target_os = "linux",
            all(target_os = "windows", feature = "windows-host-catalog")
        )),
        allow(dead_code)
    )]
    HostCodeFailed(String),
    /// A renewal the interface makes by itself found the host's last code used up, and asked
    /// for no new one.
    #[cfg_attr(
        not(any(
            target_os = "macos",
            target_os = "linux",
            all(target_os = "windows", feature = "windows-host-catalog")
        )),
        allow(dead_code)
    )]
    HostCodeLimited(rdx_control::PairingLimit),
    /// The worker's code-free QR code of a host on Tailscale alone, or why there is none.
    #[cfg_attr(
        not(any(
            target_os = "macos",
            target_os = "linux",
            all(target_os = "windows", feature = "windows-host-catalog")
        )),
        allow(dead_code)
    )]
    HostQr(super::tailscale_qr::Answer),
    /// The worker that hosts from this interface reports on the host of start `run`.
    #[cfg_attr(
        not(any(
            target_os = "macos",
            target_os = "linux",
            all(target_os = "windows", feature = "windows-host-catalog")
        )),
        allow(dead_code)
    )]
    ForegroundHost {
        run: u64,
        event: ForegroundEvent,
    },
    /// The saved pairings as a watch for a new pairing asked to have them read.
    PairingSnapshot {
        request: SnapshotRequest,
        result: Result<Vec<Pairing>, String>,
    },
    /// The worker gave the pairing `id` its automatic name, or says why it could not.
    NamedAutomatically {
        id: String,
        result: Result<(), String>,
    },
    /// The command worker finished the one command it was given.
    CommandDone(CommandOutcome),
    /// Another computer's host answered `/update <machine>`, or could not be asked, and the
    /// update it began where it began one.
    RemoteUpdateAnswered {
        outcome: CommandOutcome,
        following: Option<crate::update::Following>,
    },
    /// One look at that host's build report: how the update ended, or None for nothing yet.
    RemoteUpdateLooked(Option<CommandOutcome>),
    /// The viewer-owner worker reports on the managed session.
    Session(SessionEvent),
    /// The host a join was sent to answered check `check` of whether it refuses this device,
    /// or did not answer in time, which is no refusal. `version` is what the host said of its
    /// build when the check ended the way a host of another build ends it: which side is older.
    /// `key_changed` says the host did not prove to hold the key this computer saved for it,
    /// and what keeps this computer's saved keys.
    AccessChecked {
        check: u64,
        is_refused: bool,
        version: Option<crate::update::Finding>,
        key_changed: Option<rdx_session::pins::Kept>,
    },
    /// The computers the viewer owner currently sees on this network, all of them. `is_browse`
    /// says the owner lists every available host and lets a row be opened again; an installed
    /// viewer from before that lists only hosts that began hosting after discovery started.
    /// `silent` are the computers that are announced and gave no answer, which are listed and
    /// cannot be joined. `incomplete` says the owner could not vouch for its list, and why:
    /// there are no rows then, and that is not the same as nothing being there.
    NearbyLan {
        rows: Vec<NearbyRow>,
        silent: Vec<SilentRow>,
        is_browse: bool,
        incomplete: Option<Incomplete>,
    },
    /// Nearby discovery is not running, and why. Whatever was listed can no longer be opened.
    LanUnavailable(String),
    /// Nearby discovery began a search of this network. Nothing is known of the network until
    /// it reports: what was listed came from a search that is gone, and that nothing is listed
    /// yet does not mean that nothing is there.
    LanSearching,
    /// The Tailscale probe worker reports on a turn of listening.
    Listen {
        run: u64,
        event: ListenEvent,
    },
    /// The viewer-owner worker answered the request for the watch listening reads; an error
    /// is why there is none.
    ListenWatch {
        run: u64,
        result: Result<(), String>,
    },
    /// The hosts on this network that watch offers now, all of them: only those that became
    /// available after it began. `is_partial` says the viewer's view is incomplete, and then
    /// there are no rows.
    ListenLan {
        run: u64,
        rows: Vec<NearbyRow>,
        is_partial: bool,
    },
    /// That watch ended under listening.
    ListenLost {
        run: u64,
    },
    /// A signal or the launcher's end asks the interface to leave, closing any session first.
    Terminate,
    /// The update at launch installed a newer build, or failed (`launch_update`).
    LaunchUpdate(launch_update::Outcome),
    /// The guest-link worker's word on a link or on its host (`guest`).
    Guest(super::guest::Report),
    /// The account service sent the sign-in code to `email`, or says why not (`account`).
    AccountCodeSent {
        email: String,
        result: Result<(), String>,
    },
    /// Signed in as `email`, with what `rdx auth status` says then, or why not.
    AccountSignedIn {
        email: String,
        result: Result<Vec<String>, String>,
    },
    /// The connection password was saved, with what the CLI says then, or why not.
    WebPasswordSaved(Result<&'static str, String>),
    /// The settings file as the settings worker read it (`settings`).
    SettingsRead(crate::local_settings::Read),
    /// The settings worker saved `change`, and read the file it wrote, or says why not.
    SettingSaved {
        change: crate::local_settings::Change,
        result: Result<crate::local_settings::Read, String>,
    },
    /// The RDX app's settings as the settings worker read them through `rdx viewer`.
    ViewerSettingsRead(settings::ViewerRead),
    /// The groups of the device list that are hidden, as the settings worker read them.
    DeviceGroupsRead(rdx_devices::device_groups::Hidden),
    /// The settings worker saved a change to the app's settings, with `rdx viewer`'s answer
    /// or why not, and read them again.
    ViewerSettingSaved {
        result: Result<String, String>,
        read: settings::ViewerRead,
    },
    /// Name sharing and the default quality as the settings worker read them through
    /// `rdx devices share-name` and `rdx quality`.
    PrivacySettingsRead(settings::PrivacyRead),
    /// The settings worker saved a change to one of them, with the command's answer or why
    /// not, and read them again.
    PrivacySettingSaved {
        result: Result<String, String>,
        read: settings::PrivacyRead,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum Effect {
    /// Ask the account service to email a sign-in code to `email`, and answer with
    /// `Msg::AccountCodeSent`.
    SendAccountCode {
        email: String,
    },
    /// Sign in with the emailed code, and answer with `Msg::AccountSignedIn`.
    SignInAccount {
        email: String,
        code: super::account::Code,
    },
    /// Save the connection password, and answer with `Msg::WebPasswordSaved`.
    SaveWebPassword(super::web_password::Typed),
    LoadDevices {
        seq: u64,
    },
    LoadPairings {
        seq: u64,
    },
    LoadDoctor {
        seq: u64,
    },
    CheckTailscale {
        seq: u64,
    },
    LoadHost {
        seq: u64,
        /// Whether to read sign-in startup again whatever the poll finds: a command that can
        /// change it has finished, or a refresh was asked for. A poll on its own reads it
        /// only when the host it finds has changed in kind.
        rereads_sign_in: bool,
    },
    /// Read this owner's Tailscale machines from the local daemon, and the tracked machines.
    LoadTrackable {
        seq: u64,
    },
    /// Save one change to the tracked machines.
    SaveTracking(Change),
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    /// Ask the host `value` names for its applications, for `/stream`, and answer with
    /// `Msg::StreamApps`.
    ListApps {
        seq: u64,
        value: String,
    },
    /// Read, for the access card, what each of the owner's devices holds toward this
    /// computer, and which of them its host refused.
    LoadAccessView {
        seq: u64,
    },
    /// Make the lines that grant access to `source`: the devices of the owner that it
    /// names, or every device of the tailnet's users.
    LoadSnippet {
        seq: u64,
        source: Source,
    },
    /// Read what the local Tailscale shows the device with this node holds, for the access
    /// card's wait.
    WaitGrant {
        seq: u64,
        node: String,
    },
    /// Read the saved pairings for a watch that waits for a code to make one.
    ReadPairings(SnapshotRequest),
    /// Give the pairing `id` an automatic name, unless it has a name by then.
    NameAutomatically {
        id: String,
        name: AutomaticName,
    },
    /// Run these CLI words as a command. The reducer already checked that they parse.
    RunCommand {
        argv: Vec<String>,
    },
    /// Pause LAN discovery so the viewer lets go of the saved pairings, then run these CLI
    /// words, once more after a wait if the store is still held.
    RunReleasingStore {
        argv: Vec<String>,
    },
    /// Ask the host of `machine` which build it runs (`is_check`), or to update itself, on a
    /// thread of its own, and answer with `Msg::RemoteUpdateAnswered`. Asked once more after a
    /// wait where the saved pairings were still held.
    AskRemoteUpdate {
        machine: String,
        is_check: bool,
    },
    /// Ask that host once for its build report, on a thread of its own, and answer with
    /// `Msg::RemoteUpdateLooked`.
    LookRemoteUpdate {
        following: Box<crate::update::Following>,
    },
    /// Ask the host named by `instance` for a one-time pairing code: the background host on
    /// macOS, the host this interface started on Windows.
    #[cfg_attr(
        not(any(
            target_os = "macos",
            target_os = "linux",
            all(target_os = "windows", feature = "windows-host-catalog")
        )),
        allow(dead_code)
    )]
    RequestHostCode {
        instance: String,
    },
    /// The same for the host this interface started, by itself, in the place of a code whose
    /// card was shown: the host is first asked whether its last code took no more starts, and
    /// then no code is asked for (`Msg::HostCodeLimited`).
    #[cfg_attr(
        not(any(
            target_os = "macos",
            target_os = "linux",
            all(target_os = "windows", feature = "windows-host-catalog")
        )),
        allow(dead_code)
    )]
    RenewHostCode {
        instance: String,
    },
    /// Read the host named by `instance`, its report and its record of its key, for the
    /// code-free QR code, and answer with `Msg::HostQr`. Nothing is asked of the host.
    ShowHostQr {
        instance: String,
    },
    /// Tell the worker that hosts from this interface to start or stop its host.
    Foreground(ForegroundCommand),
    /// Ask the guest-link worker to mint, turn a link off or stop its host.
    Guest(super::guest::Job),
    /// Ask the viewer-owner worker to do something with the managed session.
    Session(SessionCommand),
    /// Ask `host` for its status once, to learn whether it refuses this device, and answer
    /// with `Msg::AccessChecked`.
    CheckAccess {
        check: u64,
        host: Asked,
    },
    /// From now on the passes that repeat by themselves leave the hosts on these Tailscale
    /// nodes unasked: the device list's and listening's.
    LeaveUnasked(Vec<String>),
    /// Tell the Tailscale probe worker what listening needs of it now.
    Listen(ProbeCommand),
    /// Read the local Tailscale's status because it said something changed, and ask the
    /// hosts of the machines in `was_offline` that it now shows online.
    ReadTailnet {
        seq: u64,
        was_offline: Vec<String>,
    },
    /// Read the settings file again, for the Settings card, and answer with
    /// `Msg::SettingsRead`.
    LoadSettings,
    /// Save one setting over what the file holds then, after every save asked before it,
    /// and answer with `Msg::SettingSaved`.
    SaveSetting(crate::local_settings::Change),
    /// Read the RDX app's settings again, for the Settings card, and answer with
    /// `Msg::ViewerSettingsRead`.
    LoadViewerSettings,
    /// Read which groups of the device list are hidden, and answer with
    /// `Msg::DeviceGroupsRead`.
    LoadDeviceGroups,
    /// Save one of the RDX app's settings through `rdx viewer`, after every save asked
    /// before it, and answer with `Msg::ViewerSettingSaved`.
    SaveViewerSetting(settings::ViewerChange),
    /// Read name sharing and the default quality again, for the Settings card, and answer
    /// with `Msg::PrivacySettingsRead`.
    LoadPrivacySettings,
    /// Save name sharing or the default quality through the command that saves it, after
    /// every save asked before it, and answer with `Msg::PrivacySettingSaved`.
    SavePrivacySetting(settings::PrivacyChange),
    /// Open System Settings at Privacy & Security > Local Network. It opens a page and
    /// changes nothing.
    #[cfg(target_os = "macos")]
    OpenLocalNetworkSettings,
}

pub fn init(now: Instant, size: Size) -> (State, Vec<Effect>) {
    let mut state = State::new(now, size);
    let effects = refresh_all(&mut state);
    (state, effects)
}

pub fn update(state: &mut State, msg: Msg) -> Vec<Effect> {
    let mut effects = reduce(state, msg);
    // Before the loads this message asked for, which must not ask a host that is left unasked.
    if let Some(unasked) = access::sync(state) {
        effects.insert(0, unasked);
    }
    // Whatever changed, the workers behind listening are told what it now needs of them.
    effects.extend(listen::sync(state));
    // The room for the lists changes with things that are not about them: a notice that
    // expires, a command that starts, a session that fails. Settling here, after every
    // message, keeps the selected row in view without each of those having to remember it.
    state.clamp_cursors();
    effects
}

/// Whether a message is the user doing something other than turning the wheel, which ends a
/// run of turns: the next turn is about whatever is under the pointer then.
fn ends_wheel_run(msg: &Msg) -> bool {
    use MouseEventKind::{ScrollDown, ScrollUp};
    match msg {
        Msg::Key { .. } | Msg::Paste(_) | Msg::Resize(..) => true,
        Msg::Mouse(mouse) => !matches!(mouse.kind, ScrollDown | ScrollUp),
        _ => false,
    }
}

fn reduce(state: &mut State, msg: Msg) -> Vec<Effect> {
    if ends_wheel_run(&msg) {
        state.devices.wheel = None;
    }
    match msg {
        Msg::Key { key, at } => return on_key(state, key, at),
        Msg::Tick(now) => return on_tick(state, now),
        Msg::Mouse(mouse) => on_mouse(state, mouse),
        Msg::Paste(text) => overlays::on_paste(state, &text),
        Msg::Resize(width, height) => state.size = Size::new(width, height),
        Msg::InputLost | Msg::Terminate => return join::begin_shutdown(state),
        Msg::WorkerFailed(reason) => return join::worker_failed(state, reason),
        Msg::SessionWorkerFailed(reason) => return join::session_worker_failed(state, reason),
        Msg::Devices { seq, result } => {
            let mut effects = apply_devices(state, seq, result);
            effects.extend(tailnet::resume(state));
            return effects;
        }
        Msg::TailnetChanged => return tailnet::on_changed(state),
        Msg::Tailnet { seq, result } => return tailnet::on_read(state, seq, result),
        Msg::Pairings { seq, result } => apply_pairings(state, seq, result),
        Msg::Doctor { seq, data } => apply_doctor(state, seq, data),
        Msg::Tailscale {
            seq,
            state: view,
            computer,
        } => {
            if state.tailscale_load.accept(seq) {
                state.tailscale = view;
                state.this_computer = computer;
            }
        }
        Msg::HostSignIn(sign_in) => state.host_sign_in = sign_in,
        Msg::Host {
            seq,
            status,
            lan_hosting,
            lan_running,
            media,
            audio,
            mic,
            p2p,
            access,
        } => {
            let settings = (lan_hosting, lan_running, media, audio, mic, p2p);
            return apply_host(state, seq, status, settings, access);
        }
        Msg::AccessView { seq, view } => host_access::on_view(state, seq, view),
        Msg::AccessSnippet { seq, snippet } => host_access::on_snippet(state, seq, snippet),
        Msg::AccessWait { seq, grant } => host_access::on_wait(state, seq, grant),
        Msg::Trackable { seq, read } => return tracking::on_loaded(state, seq, read),
        Msg::TrackingSaved(saved) => return tracking::on_saved(state, saved),
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        Msg::StreamApps { seq, result } => return stream_pick::on_listed(state, seq, result),
        Msg::AccountCodeSent { email, result } => {
            super::account::on_code_sent(state, email, result)
        }
        Msg::AccountSignedIn { email, result } => {
            super::account::on_signed_in(state, email, result)
        }
        Msg::WebPasswordSaved(result) => super::web_password::on_saved(state, result),
        Msg::HostCode(issue) => host_code::issued(state, issue),
        Msg::HostCodeUnchanged => host_code::unchanged(state),
        Msg::HostCodeFailed(error) => host_code::failed(state, &error),
        Msg::HostCodeLimited(limit) => return foreground::code_limited(state, limit),
        Msg::HostQr(answer) => super::tailscale_qr::answered(state, answer),
        Msg::ForegroundHost { run, event } => return foreground::on_event(state, run, event),
        Msg::PairingSnapshot { request, result } => {
            return pairing_watch::on_snapshot(state, request, result)
        }
        Msg::NamedAutomatically { id, result } => {
            return pairing_watch::on_named(state, &id, result)
        }
        Msg::CommandDone(outcome) => return overlays::command_done(state, outcome),
        Msg::RemoteUpdateAnswered { outcome, following } => {
            return remote_update::answered(state, outcome, following)
        }
        Msg::RemoteUpdateLooked(seen) => return remote_update::looked(state, seen),
        Msg::Session(event) => return join::on_event(state, event),
        Msg::AccessChecked {
            check,
            is_refused,
            version,
            key_changed,
        } => {
            let found = access::Checked {
                is_refused,
                version,
                key_changed,
            };
            return access::on_checked(state, check, found);
        }
        Msg::NearbyLan {
            rows,
            silent,
            is_browse,
            incomplete,
        } => {
            state.has_lan_report = true;
            state.lan_note = None;
            state.is_lan_browse = is_browse;
            state.lan_incomplete = incomplete;
            set_nearby(state, rows, silent);
        }
        #[cfg(target_os = "macos")]
        Msg::LocalNetworkSettingsUnopened => {
            state.notify(SETTINGS_UNOPENED, super::model::Tone::Warn)
        }
        Msg::LanUnavailable(reason) => {
            state.has_lan_report = true;
            state.lan_note = Some(reason);
            state.lan_incomplete = None;
            set_nearby(state, Vec::new(), Vec::new());
        }
        Msg::LanSearching => {
            state.has_lan_report = false;
            state.lan_note = None;
            state.lan_incomplete = None;
            set_nearby(state, Vec::new(), Vec::new());
        }
        Msg::Listen { run, event } => listen::on_event(state, run, event),
        Msg::ListenWatch { run, result } => listen::on_watch(state, run, result),
        Msg::ListenLan {
            run,
            rows,
            is_partial,
        } => listen::on_lan(state, run, rows, is_partial),
        Msg::ListenLost { run } => listen::on_lost(state, run),
        Msg::LaunchUpdate(outcome) => launch_update::landed(state, outcome),
        Msg::Guest(report) => super::guest::on_report(state, report),
        Msg::SettingsRead(read) => settings::on_read(state, read),
        Msg::SettingSaved { change, result } => return settings::on_saved(state, change, result),
        Msg::ViewerSettingsRead(read) => settings::on_viewer_read(state, read),
        Msg::DeviceGroupsRead(hidden) => {
            state.devices.hidden = hidden;
            super::sections::settle(state);
        }
        Msg::ViewerSettingSaved { result, read } => settings::on_viewer_saved(state, result, read),
        Msg::PrivacySettingsRead(read) => settings::on_privacy_read(state, read),
        Msg::PrivacySettingSaved { result, read } => {
            settings::on_privacy_saved(state, result, read)
        }
    }
    Vec::new()
}

fn load_host(state: &mut State, rereads_sign_in: bool) -> Option<Effect> {
    state.next_host_poll = state.now + HOST_POLL_INTERVAL;
    Some(Effect::LoadHost {
        seq: state.host_load.begin(),
        rereads_sign_in,
    })
}

/// A fresh host read, for after a command changed what the host is doing. Commands that start
/// the host at sign-in or stop doing so end here, so it reads that again.
pub(super) fn reload_host(state: &mut State) -> Vec<Effect> {
    load_host(state, true).into_iter().collect()
}

/// A read of the host landed: `settings` is the saved LAN hosting setting and what that
/// host does about it, then the same for the choice to keep media inside Tailscale, for
/// the choice to share this computer's sound, and for direct peer-to-peer upgrades.
fn apply_host(
    state: &mut State,
    seq: u64,
    status: HostStatus,
    (lan_hosting, lan_running, media, audio, mic, p2p): (
        Option<bool>,
        Answer,
        media_route::Read,
        host_audio::Read,
        host_mic::Read,
        host_p2p::Read,
    ),
    access: Reading,
) -> Vec<Effect> {
    if !state.host_load.accept(seq) {
        return Vec::new();
    }
    // Compared before the read replaces what is known: since when this very host has
    // answered, which is what a host without a report it can be judged by is believed by.
    let answered = host_access::instance(&status);
    if host_access::instance(&state.host) != answered {
        state.host_seen_since = state.now;
    }
    let has_answered = answered.is_some();
    let seen_for = state.now.saturating_duration_since(state.host_seen_since);
    state.host_access = host_access::settled(access, has_answered, seen_for);
    state.host_access_at = state.host_access.as_ref().map(|_| state.now);
    state.host = foreground::own_host(state, status);
    state.lan_hosting = lan_hosting;
    state.lan_running = lan_hosting::settled(lan_running, has_answered, seen_for);
    state.has_read_lan_hosting = true;
    state.media_route = Some(media.saved);
    state.media_running = media_route::settled(media.running, has_answered, seen_for);
    state.sound.landed(audio, has_answered, seen_for);
    state.mic.landed(mic, has_answered, seen_for);
    state.p2p.landed(p2p, has_answered, seen_for);
    state.next_host_poll = state.now + HOST_POLL_INTERVAL;
    pairing_watch::host_read(state);
    foreground::lan_read(state);
    foreground::code_after_lan(state)
}

/// `r`, `/refresh` and the first load: everything is read again, and every host is asked,
/// one that refused this device a short while ago included.
pub(super) fn refresh_all(state: &mut State) -> Vec<Effect> {
    state.next_refresh = state.now + REFRESH_INTERVAL;
    access::refresh_asked(state);
    let mut effects = Vec::new();
    // Listing devices opens the pairing store, which a command is waiting to get.
    if !state.is_store_released() {
        effects.extend(tailnet::begin_pass(state));
    }
    effects.extend([
        Effect::LoadDeviceGroups,
        Effect::LoadPairings {
            seq: state.pairings.load.begin(),
        },
        Effect::LoadDoctor {
            seq: state.doctor.load.begin(),
        },
        Effect::CheckTailscale {
            seq: state.tailscale_load.begin(),
        },
    ]);
    effects.extend(load_host(state, true));
    // A refresh also searches again for a list the viewer could not vouch for.
    let is_wanted = state.lan_note.is_some()
        || state
            .lan_incomplete
            .is_some_and(Incomplete::wants_new_search);
    effects.extend(restart_discovery(state, is_wanted));
    effects
}

/// Asks the worker to start LAN discovery again when `is_wanted` and nothing else holds the
/// viewer: it has stopped, or a refresh was asked for while its list is incomplete. The
/// worker never installs anything for this, so asking is always safe.
fn restart_discovery(state: &mut State, is_wanted: bool) -> Option<Effect> {
    let is_free = state.is_join_available
        && !state.session.is_active()
        && !state.is_cleanup_uncertain
        && !state.is_shutting_down()
        && !state.is_store_released()
        // The worker is starting the viewer for listening, which starts discovery too.
        && state.listen_request.is_none();
    if !(is_wanted && is_free) {
        return None;
    }
    state.next_lan_retry = state.now + LAN_RETRY_INTERVAL;
    Some(Effect::Session(SessionCommand::RestartDiscovery))
}

fn on_tick(state: &mut State, now: Instant) -> Vec<Effect> {
    state.now = now;
    state.frame = state.frame.wrapping_add(1);
    if state
        .quit_armed_at
        .is_some_and(|armed| now.saturating_duration_since(armed) > QUIT_WINDOW)
    {
        state.quit_armed_at = None;
    }
    if state
        .notice
        .as_ref()
        .is_some_and(|notice| now >= notice.expires)
    {
        state.notice = None;
    }
    let mut effects = Vec::new();
    if now >= state.next_host_poll && !state.host_load.is_in_flight {
        effects.extend(load_host(state, false));
    }
    host_code::on_tick(state);
    super::guest::on_tick(state);
    // After the card's own tick: a card that just expired is seen as closed in this tick.
    effects.extend(pairing_watch::on_tick(state));
    // Before the session's own tick: a host that never confirmed its stop is reported as the
    // reason before an overdue quit leaves.
    effects.extend(foreground::on_tick(state));
    effects.extend(due_discovery(state, now));
    if now >= state.next_lan_retry {
        // Stopped discovery is retried by itself; an incomplete list only on a refresh.
        let is_stopped = state.lan_note.is_some();
        effects.extend(restart_discovery(state, is_stopped));
    }
    effects.extend(access::on_tick(state));
    effects.extend(remote_update::on_tick(state));
    effects.extend(host_access::on_tick(state));
    effects.extend(join::on_tick(state));
    // Before listening offers anything: a host found on a machine that was only just tracked
    // is not new.
    effects.extend(tracking::settle_listening(state));
    effects.extend(listen::on_tick(state));
    effects
}

/// Device discovery and the Tailscale check, once the interval has passed. A read that a
/// change of Tailscale asked for is waited for, so that the two never ask hosts together.
fn due_discovery(state: &mut State, now: Instant) -> Vec<Effect> {
    let is_busy = state.devices.load.is_in_flight || state.tailnet.load.is_in_flight;
    if now < state.next_refresh || is_busy || state.is_store_released() {
        return Vec::new();
    }
    state.next_refresh = now + REFRESH_INTERVAL;
    vec![
        Effect::LoadDevices {
            seq: state.devices.load.begin(),
        },
        Effect::CheckTailscale {
            seq: state.tailscale_load.begin(),
        },
    ]
}

fn apply_devices(state: &mut State, seq: u64, result: Result<DeviceList, String>) -> Vec<Effect> {
    if !state.devices.load.accept(seq) {
        return Vec::new();
    }
    state.next_refresh = state.now + REFRESH_INTERVAL;
    match result {
        Ok(list) => {
            replace_devices(state, list);
            // The list's checks may now say which machine a host paired from here is.
            pairing_watch::devices_loaded(state)
        }
        Err(error) => {
            state.devices.load.error = Some(error);
            Vec::new()
        }
    }
}

/// Swaps in a fresh list and keeps the same device selected when it is still there.
fn replace_devices(state: &mut State, list: DeviceList) {
    let previous = state.selected_key();
    state.devices.load.error = None;
    state.warnings = list.warnings;
    state.devices.items = list.rows;
    // Which network computers duplicate a device depends on the devices.
    state.list_nearby();
    access::rows_loaded(state);
    // Before anything settles the list: until then the cursor is a position in the old rows,
    // and settling on it would scroll whichever group that position now falls in.
    reselect(state, previous);
    tracking::adopt(state, list.tracked);
}

/// Swaps in the nearby computers. Whatever arrives is the owner's whole current view, so a
/// computer that left is gone at once and cannot be opened from a stale row.
fn set_nearby(state: &mut State, rows: Vec<NearbyRow>, silent: Vec<SilentRow>) {
    let previous = state.selected_key();
    state.nearby_seen = rows;
    state.silent_seen = silent;
    state.list_nearby();
    reselect(state, previous);
}

/// After the list changed under the cursor: the same entry stays selected when it is still
/// there, also when its status moved it to another group; otherwise the cursor stays put as
/// far as the list allows.
pub(super) fn reselect(state: &mut State, previous: Option<EntryKey>) {
    let found = previous.is_some_and(|key| state.select_key(&key));
    if !found {
        state.clamp_cursors();
    }
}

/// Applies a load result unless a newer request superseded it. A failure keeps the old items.
fn apply_pane<T>(pane: &mut Pane<T>, seq: u64, result: Result<Vec<T>, String>) -> bool {
    if !pane.load.accept(seq) {
        return false;
    }
    match result {
        Ok(items) => {
            pane.load.error = None;
            pane.items = items;
        }
        Err(error) => pane.load.error = Some(error),
    }
    true
}

/// A failed read keeps the last list and its note; a good one replaces both.
fn apply_pairings(state: &mut State, seq: u64, result: Result<PairingList, String>) {
    let (rows, note) = match result {
        Ok(list) => (
            Ok(list.rows),
            Some((list.names_warning, list.machine_names)),
        ),
        Err(error) => (Err(error), None),
    };
    if !apply_pane(&mut state.pairings, seq, rows) {
        return;
    }
    if let Some((note, machine_names)) = note {
        state.pairings_note = note;
        state.machine_names = machine_names;
    }
    pairing_watch::pairings_loaded(state);
}

fn apply_doctor(state: &mut State, seq: u64, data: DoctorData) {
    if apply_pane(&mut state.doctor, seq, Ok(data.rows)) {
        state.doctor_info = Some(data.info);
    }
}

/// What is said where `N` could not open the Local Network settings.
#[cfg(target_os = "macos")]
const SETTINGS_UNOPENED: &str =
    "System Settings did not open. Open System Settings > Privacy & Security > Local Network.";

fn is_quit_key(key: &KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL)
        && matches!(key.code, KeyCode::Char(c) if matches!(c.to_ascii_lowercase(), 'c' | 'd' | 'q'))
}

fn on_key(state: &mut State, key: KeyEvent, at: Instant) -> Vec<Effect> {
    if key.kind == KeyEventKind::Release {
        return Vec::new();
    }
    // Nothing but the wait for the viewer's cleanup is left to do once a quit began.
    if state.is_shutting_down() {
        return Vec::new();
    }
    if is_quit_key(&key) {
        return on_quit_key(state, &key, at);
    }
    state.quit_armed_at = None;
    if state.overlay.is_some() {
        return overlays::on_key(state, key);
    }
    match key.code {
        KeyCode::Char('r') => return refresh_all(state),
        KeyCode::Char('/') => overlays::open_palette(state),
        KeyCode::Char('l') => overlays::open_log(state),
        KeyCode::Char(',') => return settings::open(state),
        KeyCode::Char('w') => return listen::toggle(state, None),
        code => {
            if let Some(effects) = overlays::on_tab_key(state, code) {
                return effects;
            }
            on_navigation(state, code);
        }
    }
    Vec::new()
}

fn on_navigation(state: &mut State, code: KeyCode) {
    match code {
        KeyCode::Char('1') => state.tab = Tab::Devices,
        KeyCode::Char('2') => state.tab = Tab::Pairings,
        KeyCode::Char('3') => state.tab = Tab::Doctor,
        KeyCode::Char('4') => state.tab = Tab::Host,
        KeyCode::Right | KeyCode::Tab => state.tab = state.tab.next(),
        KeyCode::Left | KeyCode::BackTab => state.tab = state.tab.previous(),
        KeyCode::Up | KeyCode::Char('k') => move_selection(state, -1),
        KeyCode::Down | KeyCode::Char('j') => move_selection(state, 1),
        KeyCode::Home => move_selection(state, isize::MIN),
        KeyCode::End => move_selection(state, isize::MAX),
        KeyCode::Char('?') => state.overlay = Some(Overlay::Help),
        _ => {}
    }
}

/// While a session is open Ctrl+C disconnects it instead of quitting, and Ctrl+D or Ctrl+Q
/// leaves: at once by closing a session that is still opening, and through a card that asks
/// what to do with a connected one. While this interface hosts, or holds a guest link, every
/// quit key that does not disconnect asks first, because leaving stops the host or turns the
/// link off. Otherwise a quit key must be pressed twice.
fn on_quit_key(state: &mut State, key: &KeyEvent, at: Instant) -> Vec<Effect> {
    let is_session_open = state.session.is_active();
    if !is_session_open && !state.foreground.is_owned() && !state.guest.is_live() {
        return press_quit(state, at);
    }
    state.quit_armed_at = None;
    let is_interrupt = matches!(key.code, KeyCode::Char(c) if c.eq_ignore_ascii_case(&'c'));
    if is_session_open && is_interrupt {
        join::disconnect(state)
    } else {
        quit::request(state)
    }
}

/// With no session open a confirmed quit leaves at once, unless the worker is still starting
/// the viewer for listening: that is cancelled first, and the quit waits for it.
fn press_quit(state: &mut State, at: Instant) -> Vec<Effect> {
    let confirmed = state
        .quit_armed_at
        .is_some_and(|armed| at.saturating_duration_since(armed) <= QUIT_WINDOW);
    if confirmed {
        return join::begin_shutdown(state);
    }
    state.quit_armed_at = Some(at);
    Vec::new()
}

fn move_selection(state: &mut State, delta: isize) {
    if state.tab == Tab::Devices {
        return sections::move_by(state, delta);
    }
    let rows = state.rows(state.tab);
    if let Some((len, cursor)) = state.active_list() {
        cursor.move_by(delta, len, rows);
    }
}

fn on_mouse(state: &mut State, mouse: MouseEvent) {
    if state.overlay.is_some() {
        return;
    }
    match mouse.kind {
        MouseEventKind::ScrollUp => wheel(state, &mouse, -1),
        MouseEventKind::ScrollDown => wheel(state, &mouse, 1),
        MouseEventKind::Down(MouseButton::Left) => click(state, mouse.column, mouse.row),
        _ => {}
    }
}

/// On the Devices tab the wheel belongs to the group it is over.
fn wheel(state: &mut State, mouse: &MouseEvent, delta: isize) {
    if state.tab == Tab::Devices {
        sections::wheel(state, mouse.column, mouse.row, delta);
    } else {
        move_selection(state, delta);
    }
}

fn click(state: &mut State, column: u16, row: u16) {
    if row == 1 {
        if let Some(tab) = layout::tab_at(column) {
            state.tab = tab;
        }
        return;
    }
    if state.tab == Tab::Devices {
        return sections::click(state, column, row);
    }
    let viewport = layout::viewport(state.size, state.tab, state.notice_rows());
    let Some(viewport) = viewport.filter(|area| area.contains(Position::new(column, row))) else {
        return;
    };
    let rows = state.rows(state.tab);
    let line = usize::from(row - viewport.y);
    if let Some((len, cursor)) = state.active_list() {
        if cursor.offset + line < len {
            cursor.select(cursor.offset + line, len, rows);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::LanCheck;
    use crate::tracked_devices::Tracked;
    use crate::tui::model::{
        DeviceRow, DoctorInfo, NearbyRow, NearbyTrust, PairingRow, SourceKind, StatusKind,
    };
    use crate::tui::sections::{is_selection_in_view, Group, Sections};
    use crate::tui::state::Entry;
    use ratatui::crossterm::event::KeyEventState;
    use rdx_control::client_owner::SelectionId;

    fn device(index: usize) -> DeviceRow {
        DeviceRow {
            id: format!("device-{index}"),
            name: format!("Synthetic host {index}"),
            status: StatusKind::Available,
            status_label: "Available",
            is_answered: true,
            source: SourceKind::Tailscale,
            observation: None,
            lan: None,
            join_target: Some(format!("synthetic-{index}")),
            addresses: vec![format!("192.0.2.{index}")],
            last_seen: None,
            host: None,
            route_line: None,
            handshake_line: None,
            was_rdx_host: false,
        }
    }

    fn list(count: usize) -> DeviceList {
        DeviceList {
            rows: (0..count).map(device).collect(),
            warnings: Vec::new(),
            tracked: Some(Tracked::default()),
        }
    }

    fn start() -> (State, Instant) {
        let now = Instant::now();
        let (mut state, _) = init(now, Size::new(80, 24));
        let seq = state.devices.load.begin();
        update(
            &mut state,
            Msg::Devices {
                seq,
                result: Ok(list(3)),
            },
        );
        (state, now)
    }

    const ALL_LOADS: [&str; 6] = [
        "devices",
        "pairings",
        "doctor",
        "tailscale",
        "host",
        "device groups",
    ];

    fn kinds(effects: &[Effect]) -> Vec<&'static str> {
        let mut kinds: Vec<_> = effects
            .iter()
            .map(|effect| match effect {
                Effect::LoadDevices { .. } => "devices",
                Effect::LoadPairings { .. } => "pairings",
                Effect::LoadDoctor { .. } => "doctor",
                Effect::CheckTailscale { .. } => "tailscale",
                Effect::LoadHost { .. } => "host",
                Effect::LoadTrackable { .. } | Effect::SaveTracking(_) => "tracking",
                #[cfg(any(target_os = "macos", target_os = "windows"))]
                Effect::ListApps { .. } => "stream apps",
                Effect::ReadPairings(_) | Effect::NameAutomatically { .. } => "naming",
                Effect::RunCommand { .. } | Effect::RunReleasingStore { .. } => "command",
                Effect::AskRemoteUpdate { .. } | Effect::LookRemoteUpdate { .. } => "update",
                Effect::RequestHostCode { .. }
                | Effect::RenewHostCode { .. }
                | Effect::ShowHostQr { .. } => "host code",
                Effect::Foreground(_) => "foreground host",
                Effect::Guest(_) => "guest link",
                Effect::Session(_) => "session",
                Effect::Listen(_) => "listen",
                Effect::CheckAccess { .. } | Effect::LeaveUnasked(_) => "access",
                Effect::LoadAccessView { .. }
                | Effect::LoadSnippet { .. }
                | Effect::WaitGrant { .. } => "host access",
                Effect::ReadTailnet { .. } => "tailnet",
                Effect::LoadDeviceGroups => "device groups",
                Effect::LoadSettings
                | Effect::SaveSetting(_)
                | Effect::LoadViewerSettings
                | Effect::SaveViewerSetting(_)
                | Effect::LoadPrivacySettings
                | Effect::SavePrivacySetting(_)
                | Effect::SaveWebPassword(_) => "rdx settings",
                #[cfg(target_os = "macos")]
                Effect::OpenLocalNetworkSettings => "settings",
                Effect::SendAccountCode { .. } | Effect::SignInAccount { .. } => "account",
            })
            .collect();
        kinds.sort_by_key(|kind| ALL_LOADS.iter().position(|known| known == kind));
        kinds
    }

    fn devices_seq(effects: &[Effect]) -> u64 {
        effects
            .iter()
            .find_map(|effect| match effect {
                Effect::LoadDevices { seq } => Some(*seq),
                _ => None,
            })
            .expect("a device load was requested")
    }

    fn press(
        state: &mut State,
        code: KeyCode,
        modifiers: KeyModifiers,
        at: Instant,
    ) -> Vec<Effect> {
        let key = KeyEvent::new(code, modifiers);
        update(state, Msg::Key { key, at })
    }

    fn tap(state: &mut State, code: KeyCode) -> Vec<Effect> {
        press(state, code, KeyModifiers::NONE, state.now)
    }

    fn click(column: u16, row: u16) -> Msg {
        Msg::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    }

    #[test]
    fn starting_loads_everything_once() {
        let (state, effects) = init(Instant::now(), Size::new(80, 24));
        assert_eq!(kinds(&effects), ALL_LOADS);
        assert!(state.devices.load.is_in_flight && !state.devices.load.is_loaded);
    }

    #[test]
    fn keys_switch_tabs() {
        let cases = [
            (Tab::Devices, KeyCode::Char('2'), Tab::Pairings),
            (Tab::Devices, KeyCode::Char('3'), Tab::Doctor),
            (Tab::Devices, KeyCode::Char('4'), Tab::Host),
            (Tab::Doctor, KeyCode::Char('1'), Tab::Devices),
            (Tab::Host, KeyCode::Char('1'), Tab::Devices),
            (Tab::Devices, KeyCode::Right, Tab::Pairings),
            (Tab::Host, KeyCode::Right, Tab::Devices),
            (Tab::Devices, KeyCode::Left, Tab::Host),
            (Tab::Pairings, KeyCode::Tab, Tab::Doctor),
            (Tab::Pairings, KeyCode::BackTab, Tab::Devices),
        ];
        for (from, code, to) in cases {
            let (mut state, _) = start();
            state.tab = from;
            tap(&mut state, code);
            assert_eq!(state.tab, to, "{from:?} {code:?}");
        }
    }

    #[test]
    fn selection_stays_inside_the_list() {
        let cases = [
            (vec![KeyCode::Up], 0),
            (vec![KeyCode::Down], 1),
            (vec![KeyCode::Char('j'), KeyCode::Char('j')], 2),
            (vec![KeyCode::Down; 9], 2),
            (vec![KeyCode::End], 2),
            (vec![KeyCode::End, KeyCode::Home], 0),
            (vec![KeyCode::Down, KeyCode::Char('k')], 0),
        ];
        for (keys, expected) in cases {
            let (mut state, _) = start();
            for code in &keys {
                tap(&mut state, *code);
            }
            assert_eq!(state.devices.selected, expected, "{keys:?}");
        }
    }

    #[test]
    fn selection_on_an_empty_list_is_harmless() {
        let (mut state, _) = init(Instant::now(), Size::new(80, 24));
        for code in [KeyCode::Down, KeyCode::End, KeyCode::Up, KeyCode::Home] {
            tap(&mut state, code);
        }
        assert_eq!(state.devices.selected, 0);
    }

    #[test]
    fn a_long_list_scrolls_with_the_selection() {
        let (mut state, _) = start();
        let seq = state.devices.load.begin();
        update(
            &mut state,
            Msg::Devices {
                seq,
                result: Ok(list(100)),
            },
        );
        for _ in 0..50 {
            tap(&mut state, KeyCode::Down);
        }
        assert_eq!(state.devices.selected, 50);
        assert!(is_selection_in_view(&state));
    }

    #[test]
    fn a_shorter_list_pulls_the_selection_back_into_view() {
        let (mut state, _) = start();
        let seq = state.devices.load.begin();
        update(
            &mut state,
            Msg::Devices {
                seq,
                result: Ok(list(100)),
            },
        );
        tap(&mut state, KeyCode::End);
        let seq = state.devices.load.begin();
        update(
            &mut state,
            Msg::Devices {
                seq,
                result: Ok(list(5)),
            },
        );
        assert_eq!(state.devices.selected, 4);
        assert!(is_selection_in_view(&state));
    }

    #[test]
    fn refresh_restarts_every_load_and_keeps_the_old_list_on_screen() {
        let (mut state, _) = start();
        let effects = tap(&mut state, KeyCode::Char('r'));
        assert_eq!(kinds(&effects), ALL_LOADS);
        assert!(state.devices.load.is_in_flight);
        assert_eq!(state.devices.items.len(), 3);
    }

    #[test]
    fn a_superseded_result_is_dropped() {
        let (mut state, _) = start();
        let first = state.devices.load.begin();
        let effects = tap(&mut state, KeyCode::Char('r'));
        let fresh = devices_seq(&effects);
        assert_ne!(first, fresh);
        update(
            &mut state,
            Msg::Devices {
                seq: first,
                result: Ok(list(1)),
            },
        );
        assert_eq!(state.devices.items.len(), 3);
        assert!(state.devices.load.is_in_flight);
        update(
            &mut state,
            Msg::Devices {
                seq: fresh,
                result: Ok(list(5)),
            },
        );
        assert_eq!(state.devices.items.len(), 5);
        assert!(!state.devices.load.is_in_flight);
    }

    #[test]
    fn a_refresh_keeps_the_selected_device_selected_by_identity() {
        let (mut state, _) = start();
        tap(&mut state, KeyCode::Down);
        let mut reordered = list(3);
        reordered.rows.reverse();
        load(&mut state, reordered);
        assert_eq!(state.selected_device().unwrap().id, "device-1");
        // Tailscale reports the machine offline: its row moves to the last group, and the
        // cursor goes with it instead of staying on whatever took its place.
        let mut offline = list(3);
        offline.rows[1].status = StatusKind::Offline;
        load(&mut state, offline);
        assert_eq!(state.selected_device().unwrap().id, "device-1");
        assert_eq!(state.devices.selected, 2);
        assert!(is_selection_in_view(&state));
    }

    #[test]
    fn a_failed_refresh_keeps_the_list_and_reports_the_error() {
        let (mut state, _) = start();
        let seq = state.devices.load.begin();
        update(
            &mut state,
            Msg::Devices {
                seq,
                result: Err("Tailscale could not be read.".into()),
            },
        );
        assert_eq!(state.devices.items.len(), 3);
        assert_eq!(
            state.devices.load.error.as_deref(),
            Some("Tailscale could not be read.")
        );
        let seq = state.devices.load.begin();
        update(
            &mut state,
            Msg::Devices {
                seq,
                result: Ok(list(3)),
            },
        );
        assert_eq!(state.devices.load.error, None);
    }

    #[test]
    fn an_error_note_keeps_the_last_row_selected_in_view() {
        let (mut state, _) = start();
        let seq = state.devices.load.begin();
        update(
            &mut state,
            Msg::Devices {
                seq,
                result: Ok(list(100)),
            },
        );
        tap(&mut state, KeyCode::End);
        let seq = state.devices.load.begin();
        update(
            &mut state,
            Msg::Devices {
                seq,
                result: Err("Tailscale could not be read.".into()),
            },
        );
        assert_eq!(state.devices.selected, 99);
        assert!(is_selection_in_view(&state));
    }

    /// A device list whose second machine answered that it does not allow this device.
    fn list_with_refusal() -> DeviceList {
        let mut list = list(3);
        let row = &mut list.rows[1];
        row.id = "tailscale:node-b".into();
        (row.status, row.status_label) = (StatusKind::NotAllowed, "Not authorized");
        list
    }

    /// The list of a pass that left that machine unasked: it is listed as not allowed, and
    /// has answered nothing.
    fn list_with_unasked_refusal() -> DeviceList {
        let mut list = list_with_refusal();
        list.rows[1].is_answered = false;
        list
    }

    fn loaded(state: &mut State, list: DeviceList) -> Vec<Effect> {
        let seq = state.devices.load.begin();
        let result = Ok(list);
        update(state, Msg::Devices { seq, result })
    }

    #[test]
    fn a_host_that_refused_is_left_unasked_for_five_minutes_unless_a_person_refreshes() {
        use crate::discovery::REFUSAL_PAUSE;
        let unasked = |nodes: &[&str]| {
            Effect::LeaveUnasked(nodes.iter().map(|node| (*node).to_owned()).collect())
        };
        let is_about_asking = |effect: &Effect| matches!(effect, Effect::LeaveUnasked(_));
        let (mut state, now) = start();
        // The pass that found the refusal: the passes that follow leave that host out.
        let found = loaded(&mut state, list_with_refusal());
        assert_eq!(found.first(), Some(&unasked(&["node-b"])));
        // They list it as it last answered, which is no answer and does not start its time
        // again.
        let later = now + REFUSAL_PAUSE - Duration::from_secs(1);
        let pass = update(&mut state, Msg::Tick(later));
        assert!(kinds(&pass).contains(&"devices") && !pass.iter().any(is_about_asking));
        let listed = loaded(&mut state, list_with_unasked_refusal());
        assert!(!listed.iter().any(is_about_asking), "{listed:?}");
        assert_eq!(state.devices.items[1].status, StatusKind::NotAllowed);
        // After five minutes it is asked again. A pass that began before that and lands
        // after it has not asked: it starts no time, and nothing is known of the host.
        let seq = state.devices.load.begin();
        let over = update(&mut state, Msg::Tick(now + REFUSAL_PAUSE));
        assert_eq!(over.first(), Some(&unasked(&[])));
        let result = Ok(list_with_unasked_refusal());
        let landed = update(&mut state, Msg::Devices { seq, result });
        assert!(!landed.iter().any(is_about_asking), "{landed:?}");
        let row = &state.devices.items[1];
        let shown = (row.status, row.status_label);
        assert_eq!(shown, (StatusKind::Unknown, "Unknown"));
        // The pass that asks finds it refusing still, and it is left out again.
        let found = loaded(&mut state, list_with_refusal());
        assert_eq!(found.first(), Some(&unasked(&["node-b"])));
        // A refresh a person asks for asks every host at once, before its loads are sent.
        let refresh = tap(&mut state, KeyCode::Char('r'));
        assert_eq!(refresh.first(), Some(&unasked(&[])));
        assert!(kinds(&refresh).contains(&"devices"));
    }

    #[test]
    fn a_failed_worker_is_recorded_for_the_loop_to_report() {
        let (mut state, _) = start();
        update(&mut state, Msg::WorkerFailed("boom".into()));
        assert_eq!(state.failure.as_deref(), Some("boom"));
    }

    #[test]
    fn discovery_repeats_after_the_interval_but_never_while_one_is_running() {
        let (mut state, now) = start();
        assert!(update(&mut state, Msg::Tick(now + Duration::from_secs(14))).is_empty());
        let due = now + REFRESH_INTERVAL + Duration::from_secs(1);
        let effects = update(&mut state, Msg::Tick(due));
        assert_eq!(
            effects,
            vec![
                Effect::LoadDevices { seq: 3 },
                Effect::CheckTailscale { seq: 2 },
            ]
        );
        let later = due + REFRESH_INTERVAL * 2;
        assert!(update(&mut state, Msg::Tick(later)).is_empty());
    }

    /// The poll every few seconds never asks for sign-in startup to be read again: it is read
    /// when a refresh is asked for, and when a command that changed what the host does has
    /// finished, which `reload_host` follows.
    #[test]
    fn sign_in_startup_is_read_again_after_a_refresh_or_a_command_and_not_by_the_poll() {
        use crate::tui::commands::CommandOutcome;
        use crate::tui::state::{Reload, RunningCommand};
        let rereads = |effects: &[Effect]| -> Vec<bool> {
            effects
                .iter()
                .filter_map(|effect| match effect {
                    Effect::LoadHost {
                        rereads_sign_in, ..
                    } => Some(*rereads_sign_in),
                    _ => None,
                })
                .collect()
        };
        let (mut state, now) = start();
        state.host_load.is_in_flight = false;
        let due = state.next_host_poll.max(now);
        let polled = update(&mut state, Msg::Tick(due));
        assert_eq!(rereads(&polled), [false]);
        let refreshed = tap(&mut state, KeyCode::Char('r'));
        assert_eq!(rereads(&refreshed), [true]);
        state.running = Some(RunningCommand {
            label: "host daemon-remove".into(),
            reload: Reload::Host,
        });
        let outcome = CommandOutcome {
            lines: Vec::new(),
            error: None,
            was_redacted: false,
        };
        let done = update(&mut state, Msg::CommandDone(outcome));
        assert_eq!(rereads(&done), [true]);
    }

    #[test]
    fn quitting_needs_a_second_press_inside_the_window() {
        let quit_keys = [KeyCode::Char('c'), KeyCode::Char('d'), KeyCode::Char('q')];
        for first in quit_keys {
            for second in quit_keys {
                let (mut state, now) = start();
                press(&mut state, first, KeyModifiers::CONTROL, now);
                assert!(state.is_quit_armed() && !state.should_quit, "{first:?}");
                press(
                    &mut state,
                    second,
                    KeyModifiers::CONTROL,
                    now + Duration::from_millis(1900),
                );
                assert!(state.should_quit, "{first:?} then {second:?}");
            }
        }
    }

    #[test]
    fn a_late_second_press_only_rearms() {
        let (mut state, now) = start();
        press(&mut state, KeyCode::Char('c'), KeyModifiers::CONTROL, now);
        let late = now + QUIT_WINDOW + Duration::from_millis(1);
        press(&mut state, KeyCode::Char('c'), KeyModifiers::CONTROL, late);
        assert!(!state.should_quit && state.is_quit_armed());
        press(
            &mut state,
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
            late + Duration::from_millis(10),
        );
        assert!(state.should_quit);
    }

    #[test]
    fn the_quit_prompt_clears_when_the_window_passes_or_another_key_is_pressed() {
        let (mut state, now) = start();
        press(&mut state, KeyCode::Char('c'), KeyModifiers::CONTROL, now);
        update(&mut state, Msg::Tick(now + Duration::from_secs(1)));
        assert!(state.is_quit_armed());
        update(
            &mut state,
            Msg::Tick(now + QUIT_WINDOW + Duration::from_millis(1)),
        );
        assert!(!state.is_quit_armed());

        press(&mut state, KeyCode::Char('c'), KeyModifiers::CONTROL, now);
        tap(&mut state, KeyCode::Down);
        assert!(!state.is_quit_armed());
        press(&mut state, KeyCode::Char('c'), KeyModifiers::CONTROL, now);
        assert!(!state.should_quit);
    }

    #[test]
    fn a_second_press_quits_even_while_a_command_is_running() {
        let (mut state, now) = start();
        state.running = Some(crate::tui::state::RunningCommand {
            label: "host detach".into(),
            reload: crate::tui::state::Reload::Host,
        });
        press(&mut state, KeyCode::Char('c'), KeyModifiers::CONTROL, now);
        assert!(state.is_quit_armed() && !state.should_quit);
        press(&mut state, KeyCode::Char('c'), KeyModifiers::CONTROL, now);
        assert!(state.should_quit);
    }

    #[test]
    fn plain_letters_and_escape_never_quit() {
        let (mut state, now) = start();
        for code in [
            KeyCode::Char('q'),
            KeyCode::Char('c'),
            KeyCode::Esc,
            KeyCode::Enter,
        ] {
            tap(&mut state, code);
            tap(&mut state, code);
        }
        press(&mut state, KeyCode::Char('c'), KeyModifiers::CONTROL, now);
        tap(&mut state, KeyCode::Esc);
        press(&mut state, KeyCode::Char('c'), KeyModifiers::CONTROL, now);
        assert!(!state.should_quit);
    }

    #[test]
    fn a_lost_terminal_ends_the_session() {
        let (mut state, _) = start();
        update(&mut state, Msg::InputLost);
        assert!(state.should_quit);
    }

    #[test]
    fn escape_closes_only_the_help_card() {
        let (mut state, _) = start();
        tap(&mut state, KeyCode::Char('?'));
        assert_eq!(state.overlay, Some(Overlay::Help));
        tap(&mut state, KeyCode::Char('2'));
        assert_eq!(state.tab, Tab::Devices);
        tap(&mut state, KeyCode::Esc);
        assert_eq!(state.overlay, None);
        tap(&mut state, KeyCode::Esc);
        assert_eq!((state.tab, state.should_quit), (Tab::Devices, false));
        tap(&mut state, KeyCode::Char('?'));
        tap(&mut state, KeyCode::Char('?'));
        assert_eq!(state.overlay, None);
    }

    #[test]
    fn key_releases_do_nothing() {
        let (mut state, _) = start();
        let key = KeyEvent {
            code: KeyCode::Down,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Release,
            state: KeyEventState::NONE,
        };
        let at = state.now;
        update(&mut state, Msg::Key { key, at });
        assert_eq!(state.devices.selected, 0);
    }

    #[test]
    fn resizing_below_the_minimum_is_reported_and_keeps_the_selection_valid() {
        let (mut state, _) = start();
        tap(&mut state, KeyCode::End);
        update(&mut state, Msg::Resize(59, 24));
        assert!(state.is_too_small());
        update(&mut state, Msg::Resize(80, 15));
        assert!(state.is_too_small());
        update(&mut state, Msg::Resize(60, 16));
        assert!(!state.is_too_small());
        assert_eq!(state.devices.selected, 2);
        assert!(is_selection_in_view(&state));
    }

    /// A paired computer on this network, three Tailscale machines of which the last is
    /// offline, and a computer discovered on this network: rows in all three groups.
    fn grouped() -> State {
        let (mut state, _) = start();
        let mut devices = list(3);
        devices.rows[2].status = StatusKind::Offline;
        devices.rows.extend(paired_device(1, reachable).rows);
        devices.rows[3].id = "saved".into();
        load(&mut state, devices);
        hear(&mut state, vec![nearby(1, NearbyTrust::Unverified)]);
        state
    }

    /// What the cursor is on: a device's id, or a discovered computer's name.
    fn selected(state: &State) -> String {
        match state.selected_entry() {
            Some(Entry::Device(device)) => device.id.clone(),
            Some(Entry::Nearby(row)) => row.name.clone(),
            Some(Entry::Silent(row)) => row.name.clone(),
            None => panic!("nothing is selected"),
        }
    }

    /// The screen position of a group's row, counted from its first visible one.
    fn row_at(state: &State, group: Group, line: u16) -> (u16, u16) {
        let rows = crate::tui::sections::areas(state).groups[group.index()].rows;
        (rows.x + 2, rows.y + line)
    }

    #[test]
    fn one_cursor_walks_the_three_groups_in_reading_order() {
        let mut state = grouped();
        tap(&mut state, KeyCode::Home);
        let mut walked = vec![selected(&state)];
        for _ in 0..5 {
            tap(&mut state, KeyCode::Down);
            walked.push(selected(&state));
        }
        let order = [
            "saved",
            "Synthetic nearby 1",
            "device-0",
            "device-1",
            "device-2",
            "device-2",
        ];
        assert_eq!(walked, order);
        tap(&mut state, KeyCode::Char('k'));
        assert_eq!(selected(&state), "device-1");
        tap(&mut state, KeyCode::Home);
        tap(&mut state, KeyCode::End);
        assert_eq!(selected(&state), "device-2");
    }

    #[test]
    fn clicking_a_row_selects_it_in_its_group_and_a_heading_or_empty_space_selects_nothing() {
        let mut state = grouped();
        let cases = [
            (Group::Tailscale, 1, "device-1"),
            (Group::Offline, 0, "device-2"),
            (Group::Local, 1, "Synthetic nearby 1"),
            (Group::Local, 0, "saved"),
        ];
        for (group, line, expected) in cases {
            let (column, row) = row_at(&state, group, line);
            update(&mut state, click(column, row));
            assert_eq!(selected(&state), expected, "{group:?} line {line}");
        }
        for group in Group::ALL {
            let (column, first) = row_at(&state, group, 0);
            update(&mut state, click(column, first - 1));
            assert_eq!(selected(&state), "saved", "the heading of {group:?}");
        }
        // Below the one offline row, and in the detail pane.
        let (column, row) = row_at(&state, Group::Offline, 1);
        update(&mut state, click(column, row));
        update(&mut state, click(70, row));
        assert_eq!(selected(&state), "saved");
    }

    #[test]
    fn a_refresh_does_not_scroll_a_group_the_cursor_is_not_in() {
        let (mut state, _) = start();
        update(&mut state, Msg::Resize(80, 20));
        let with_one_asleep = |online: usize| {
            let mut devices = list(online + 1);
            devices.rows[online].status = StatusKind::Offline;
            devices.rows[online].id = "asleep".into();
            devices
        };
        // More Tailscale machines than their group shows, and the cursor in Offline.
        load(&mut state, with_one_asleep(10));
        tap(&mut state, KeyCode::End);
        assert_eq!(selected(&state), "asleep");
        // Five more come online, so the cursor's old position is now a Tailscale row.
        load(&mut state, with_one_asleep(15));
        assert_eq!(selected(&state), "asleep");
        let (column, row) = row_at(&state, Group::Tailscale, 0);
        update(&mut state, click(column, row));
        assert_eq!(selected(&state), "device-0");
    }

    /// Twenty Tailscale machines at 80 by 20 under a notice of three rows, with the cursor on
    /// the last row their group shows. The list has headings there; with a notice of one row
    /// it has boxes, which leave it a row less.
    fn crowded_under_a_long_notice() -> State {
        let (mut state, _) = start();
        update(&mut state, Msg::Resize(80, 20));
        load(&mut state, list(20));
        let notice = "A notice long enough to take three rows. ".repeat(5);
        state.notify(notice, crate::tui::model::Tone::Muted);
        let rows = crate::tui::sections::areas(&state).groups[Group::Tailscale.index()].rows;
        update(&mut state, click(rows.x + 2, rows.bottom() - 1));
        assert!(is_selection_in_view(&state));
        state
    }

    #[test]
    fn the_selected_row_stays_in_view_when_the_notice_strip_shrinks() {
        let mut expired = crowded_under_a_long_notice();
        let later = expired.now + crate::tui::state::NOTICE_TTL;
        update(&mut expired, Msg::Tick(later));
        assert_eq!(expired.notice, None);
        assert!(is_selection_in_view(&expired));

        // A running command's line replaces the notice and is always one row.
        let mut busy = crowded_under_a_long_notice();
        tap(&mut busy, KeyCode::Char('/'));
        for letter in "version".chars() {
            tap(&mut busy, KeyCode::Char(letter));
        }
        tap(&mut busy, KeyCode::Enter);
        assert!(busy.running.is_some());
        assert!(is_selection_in_view(&busy));
    }

    #[test]
    fn clicking_a_tab_label_switches_tabs() {
        let (mut state, _) = start();
        let (_, range) = layout::tab_ranges().remove(1);
        update(&mut state, click(range.start + 1, 1));
        assert_eq!(state.tab, Tab::Pairings);
    }

    /// A wheel turn or a pointer move at a place on the screen.
    fn wheel(kind: MouseEventKind, (column, row): (u16, u16)) -> Msg {
        Msg::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    }

    #[test]
    fn the_wheel_moves_the_selection_inside_the_group_it_is_over() {
        use MouseEventKind::{ScrollDown, ScrollUp};
        let mut state = grouped();
        tap(&mut state, KeyCode::Home);
        let tailscale = row_at(&state, Group::Tailscale, 0);
        // The cursor is in another group: the wheel brings it to this one, then moves it, and
        // stops at the group's last row instead of leaving for the next group.
        let mut over_tailscale = Vec::new();
        for _ in 0..4 {
            update(&mut state, wheel(ScrollDown, tailscale));
            over_tailscale.push(selected(&state));
        }
        assert_eq!(
            over_tailscale,
            ["device-0", "device-1", "device-1", "device-1"]
        );
        update(&mut state, wheel(ScrollUp, tailscale));
        assert_eq!(selected(&state), "device-0");
        let local = row_at(&state, Group::Local, 0);
        update(&mut state, wheel(ScrollUp, local));
        assert_eq!(selected(&state), "saved");
        // Away from the list it walks every group, as the arrow keys do.
        let detail = (70, tailscale.1);
        for _ in 0..4 {
            update(&mut state, wheel(ScrollDown, detail));
        }
        assert_eq!(selected(&state), "device-2");
    }

    #[test]
    fn a_run_of_wheel_turns_stays_with_its_group_when_the_groups_change_height() {
        use MouseEventKind::{Moved, ScrollDown};
        let (mut state, _) = start();
        update(&mut state, Msg::Resize(60, 16));
        // Four computers on this network, two Tailscale machines online and ten offline. At
        // this size the group holding the cursor takes the rows and the others keep one.
        let mut devices = list(16);
        for (index, row) in devices.rows.iter_mut().enumerate() {
            match index {
                0..=3 => {
                    row.source = SourceKind::PairedLan;
                    row.lan = Some(reachable(1));
                }
                4..=5 => {}
                _ => row.status = StatusKind::Offline,
            }
        }
        load(&mut state, devices);
        tap(&mut state, KeyCode::End);
        assert_eq!(selected(&state), "device-15");
        // The first turn brings the cursor to Tailscale, which grows, and Local with it: the
        // pointer has not moved and is now over one of Local's rows.
        let pointer = row_at(&state, Group::Tailscale, 0);
        let mut turned = Vec::new();
        for _ in 0..2 {
            update(&mut state, wheel(ScrollDown, pointer));
            turned.push(selected(&state));
        }
        assert_eq!(turned, ["device-4", "device-5"]);
        // Once the pointer moves, the wheel is about what is under it again.
        update(&mut state, wheel(Moved, pointer));
        update(&mut state, wheel(ScrollDown, pointer));
        assert_eq!(selected(&state), "device-0");
    }

    #[test]
    fn the_wheel_is_ignored_under_the_help_card() {
        let (mut state, _) = start();
        tap(&mut state, KeyCode::Char('?'));
        update(&mut state, wheel(MouseEventKind::ScrollDown, (5, 5)));
        assert_eq!(state.devices.selected, 0);
    }

    fn nearby(index: u8, trust: NearbyTrust) -> NearbyRow {
        NearbyRow {
            selection: SelectionId::from_bytes([index; 32]),
            name: format!("Synthetic nearby {index}"),
            trust,
            saved: None,
        }
    }

    fn nearby_name(state: &State) -> String {
        match state.selected_entry() {
            Some(Entry::Nearby(row)) => row.name.clone(),
            other => panic!("a nearby row is not selected: {other:?}"),
        }
    }

    /// What the viewer owner says of this network when its list is whole and every computer
    /// on it answered.
    fn whole(rows: Vec<NearbyRow>, is_browse: bool) -> Msg {
        Msg::NearbyLan {
            rows,
            silent: Vec::new(),
            is_browse,
            incomplete: None,
        }
    }

    fn hear(state: &mut State, rows: Vec<NearbyRow>) {
        let is_browse = state.is_lan_browse;
        update(state, whole(rows, is_browse));
    }

    fn browse(state: &mut State, rows: Vec<NearbyRow>) {
        update(state, whole(rows, true));
    }

    fn listed(state: &State) -> Vec<&str> {
        state.nearby.iter().map(|row| row.name.as_str()).collect()
    }

    fn paired_device(handle: u8, check: fn(u8) -> LanCheck) -> DeviceList {
        let mut devices = list(1);
        devices.rows[0].source = SourceKind::PairedLan;
        devices.rows[0].lan = Some(check(handle));
        devices
    }

    fn reachable(handle: u8) -> LanCheck {
        LanCheck::Reachable {
            handle: [handle; 16],
            route: "192.0.2.9:49379".parse().unwrap(),
            instance: "c".repeat(64).parse().unwrap(),
        }
    }

    fn load(state: &mut State, devices: DeviceList) {
        let seq = state.devices.load.begin();
        let result = Ok(devices);
        update(state, Msg::Devices { seq, result });
    }

    fn silent(index: u8, saved: Option<[u8; 16]>) -> SilentRow {
        SilentRow {
            selection: SelectionId::from_bytes([index; 32]),
            name: format!("Synthetic silent {index}"),
            saved,
        }
    }

    /// What the viewer owner says of this network: `silent` gave no answer, and `incomplete`
    /// is why its list is not whole.
    fn said(silent: Vec<SilentRow>, incomplete: Option<Incomplete>) -> Msg {
        Msg::NearbyLan {
            rows: Vec::new(),
            silent,
            is_browse: true,
            incomplete,
        }
    }

    /// Where macOS refused the viewer or has not answered it, `N` on the Devices tab opens
    /// System Settings at the Local Network list; anywhere else it does nothing. `s` never
    /// does: it asks for a host's applications.
    #[cfg(target_os = "macos")]
    #[test]
    fn n_opens_the_local_network_settings_only_where_macos_stands_in_the_way() {
        let (mut state, _) = start();
        state.is_join_available = true;
        for (incomplete, opens) in [
            (Some(Incomplete::LocalNetworkDenied), true),
            (Some(Incomplete::LocalNetworkUnanswered), true),
            (Some(Incomplete::NothingFoundYet), false),
            (Some(Incomplete::Unexplained), false),
            (None, false),
        ] {
            update(&mut state, said(Vec::new(), incomplete));
            let effects = tap(&mut state, KeyCode::Char('N'));
            let is_opened = effects.contains(&Effect::OpenLocalNetworkSettings);
            assert_eq!(is_opened, opens, "{incomplete:?}");
        }
        update(
            &mut state,
            said(Vec::new(), Some(Incomplete::LocalNetworkDenied)),
        );
        let effects = tap(&mut state, KeyCode::Char('s'));
        assert!(!effects.contains(&Effect::OpenLocalNetworkSettings));
        state.tab = Tab::Pairings;
        let effects = tap(&mut state, KeyCode::Char('N'));
        assert!(!effects.contains(&Effect::OpenLocalNetworkSettings));
    }

    #[test]
    fn an_incomplete_list_is_not_an_empty_one_and_a_refresh_searches_again_for_it() {
        let (mut state, _) = start();
        state.is_join_available = true;
        for incomplete in [Incomplete::Unexplained, Incomplete::LocalNetworkDenied] {
            update(&mut state, said(Vec::new(), Some(incomplete)));
            assert_eq!(state.lan_incomplete, Some(incomplete));
            assert!(state.has_lan_report && state.lan_note.is_none());
            // The list is searched for again when a person asks, and not by itself: a new
            // watch every few seconds would never let the owner's search settle.
            assert!(tap(&mut state, KeyCode::Char('r')).contains(&RESTART));
            let later = state.now + LAN_RETRY_INTERVAL * 2;
            assert!(!update(&mut state, Msg::Tick(later)).contains(&RESTART));
        }
        // A whole list that is empty says that nothing is there, and needs no new search.
        // That holds for the one that adds that macOS may not have let the viewer search: it
        // is whole too, and searching again would only ask the viewer to search again.
        #[cfg(target_os = "macos")]
        {
            update(
                &mut state,
                said(Vec::new(), Some(Incomplete::NothingFoundYet)),
            );
            assert!(!tap(&mut state, KeyCode::Char('r')).contains(&RESTART));
        }
        update(&mut state, said(Vec::new(), None));
        assert_eq!(state.lan_incomplete, None);
        assert!(!tap(&mut state, KeyCode::Char('r')).contains(&RESTART));
        // Discovery that stopped has its own reason, and no list to be incomplete.
        update(&mut state, said(Vec::new(), Some(Incomplete::Unexplained)));
        let stopped = Msg::LanUnavailable("LAN discovery unavailable: synthetic reason".into());
        update(&mut state, stopped);
        assert_eq!(state.lan_incomplete, None);
    }

    /// The worker began a search: after discovery had stopped, after a refresh of an
    /// incomplete list, or with a viewer that was started again.
    #[test]
    fn a_search_that_has_just_begun_says_nothing_of_this_network_and_is_left_to_finish() {
        let (mut state, _) = start();
        state.is_join_available = true;
        let shown_before = [
            Msg::LanUnavailable("LAN discovery unavailable: synthetic reason".into()),
            said(vec![silent(1, None)], None),
            said(Vec::new(), Some(Incomplete::LocalNetworkDenied)),
        ];
        for shown in shown_before {
            update(&mut state, shown);
            update(&mut state, Msg::LanSearching);
            assert!(
                !state.has_lan_report,
                "the search before speaks for this one"
            );
            assert_eq!((&state.lan_note, state.lan_incomplete), (&None, None));
            assert!(state.silent.is_empty() && state.nearby.is_empty());
            // Neither a person nor the clock starts another search over it.
            assert!(!tap(&mut state, KeyCode::Char('r')).contains(&RESTART));
            let later = state.now + LAN_RETRY_INTERVAL * 2;
            assert!(!update(&mut state, Msg::Tick(later)).contains(&RESTART));
        }
    }

    #[test]
    fn a_silent_computer_is_listed_last_under_local_unless_its_pairing_answers_in_the_list() {
        let (mut state, _) = start();
        let paired = Some([1; 16]);
        let names = |state: &State| -> Vec<String> {
            state.silent.iter().map(|row| row.name.clone()).collect()
        };
        update(
            &mut state,
            said(vec![silent(2, None), silent(1, paired)], None),
        );
        // Those that match a saved pairing come first.
        assert_eq!(names(&state), ["Synthetic silent 1", "Synthetic silent 2"]);
        let sections = Sections::of(&state);
        let last = sections.rows(Group::Local).last().copied();
        assert!(matches!(last, Some(Entry::Silent(row)) if row.saved.is_none()));
        // The pairing answers where it was saved: its own row offers it, and can be joined.
        load(&mut state, paired_device(1, reachable));
        assert_eq!(names(&state), ["Synthetic silent 2"]);
        // It stops answering there: the silent row is all that says the computer is there.
        load(&mut state, paired_device(1, |_| LanCheck::Unreachable));
        assert_eq!(names(&state), ["Synthetic silent 1", "Synthetic silent 2"]);
        // Discovery stops: nothing it listed is kept.
        let stopped = Msg::LanUnavailable("LAN discovery unavailable: synthetic reason".into());
        update(&mut state, stopped);
        assert!(state.silent.is_empty());
    }

    #[test]
    fn a_browsed_paired_host_is_listed_once_whichever_list_changes_last() {
        let (mut state, _) = start();
        let mut paired = nearby(1, NearbyTrust::Paired);
        paired.saved = Some([1; 16]);
        browse(
            &mut state,
            vec![paired.clone(), nearby(2, NearbyTrust::Unverified)],
        );
        assert_eq!(listed(&state), ["Synthetic nearby 1", "Synthetic nearby 2"]);
        // The Devices list starts offering the same pairing as joinable: its row wins.
        load(&mut state, paired_device(1, reachable));
        assert_eq!(listed(&state), ["Synthetic nearby 2"]);
        // The saved check stops answering, for instance at a new address: only the network
        // row can still open that host.
        load(&mut state, paired_device(1, |_| LanCheck::Unreachable));
        assert_eq!(listed(&state), ["Synthetic nearby 1", "Synthetic nearby 2"]);
        load(&mut state, paired_device(1, reachable));
        browse(&mut state, vec![paired.clone()]);
        assert!(state.nearby.is_empty());
        load(&mut state, paired_device(2, reachable));
        assert_eq!(listed(&state), ["Synthetic nearby 1"]);
    }

    #[test]
    fn network_rows_keep_their_order_however_the_owner_orders_a_snapshot() {
        let (mut state, _) = start();
        let mut twin = nearby(9, NearbyTrust::Unverified);
        twin.name = "Synthetic nearby 3".into();
        let rows = vec![
            nearby(3, NearbyTrust::Unverified),
            twin,
            nearby(2, NearbyTrust::Unverified),
            nearby(4, NearbyTrust::Paired),
        ];
        browse(&mut state, rows.clone());
        let first = state.nearby.clone();
        assert_eq!(
            listed(&state),
            [
                "Synthetic nearby 4",
                "Synthetic nearby 2",
                "Synthetic nearby 3",
                "Synthetic nearby 3"
            ]
        );
        browse(&mut state, rows.into_iter().rev().collect());
        assert_eq!(state.nearby, first);
    }

    #[test]
    fn a_list_with_only_nearby_computers_starts_on_the_first_of_them() {
        let (mut state, _) = init(Instant::now(), Size::new(80, 24));
        hear(&mut state, vec![nearby(1, NearbyTrust::Paired)]);
        assert_eq!(nearby_name(&state), "Synthetic nearby 1");
        tap(&mut state, KeyCode::Up);
        assert!(matches!(state.selected_entry(), Some(Entry::Nearby(_))));
    }

    #[test]
    fn the_selected_row_stays_selected_when_discovered_computers_come_and_go_and_is_dropped_when_it_leaves(
    ) {
        let paired = |indexes: &[u8]| -> Vec<NearbyRow> {
            let rows = indexes.iter();
            rows.map(|index| nearby(*index, NearbyTrust::Paired))
                .collect()
        };
        let (mut state, _) = start();
        hear(&mut state, paired(&[1, 2]));
        tap(&mut state, KeyCode::Home);
        tap(&mut state, KeyCode::Down);
        // A computer that sorts before the selected one moves it down a row.
        hear(&mut state, paired(&[0, 1, 2]));
        assert_eq!(nearby_name(&state), "Synthetic nearby 2");
        hear(&mut state, Vec::new());
        assert!(state.nearby.is_empty());
        assert!(state.selected_device().is_some());

        // Local is read first, so a discovered computer that comes or goes moves every
        // Tailscale and Offline row, and Enter must still be about the same machine.
        assert!(state.select_key(&EntryKey::Device("device-1".into())));
        for heard in [paired(&[1]), Vec::new()] {
            hear(&mut state, heard);
            assert_eq!(selected(&state), "device-1");
            assert!(is_selection_in_view(&state));
        }
    }

    #[test]
    fn unavailable_discovery_clears_the_list_and_shows_why_until_rows_return() {
        let (mut state, _) = start();
        hear(&mut state, vec![nearby(1, NearbyTrust::Paired)]);
        update(
            &mut state,
            Msg::LanUnavailable("LAN discovery unavailable: synthetic reason".into()),
        );
        assert!(state.nearby.is_empty());
        assert_eq!(
            state.lan_note.as_deref(),
            Some("LAN discovery unavailable: synthetic reason")
        );
        hear(&mut state, Vec::new());
        assert_eq!(state.lan_note, None);
    }

    fn stopped_lan_state() -> State {
        let (mut state, _) = start();
        state.is_join_available = true;
        update(
            &mut state,
            Msg::LanUnavailable("LAN discovery unavailable: synthetic reason".into()),
        );
        state
    }

    const RESTART: Effect = Effect::Session(SessionCommand::RestartDiscovery);

    #[test]
    fn a_refresh_restarts_stopped_lan_discovery_only_when_nothing_else_holds_the_viewer() {
        let mut state = stopped_lan_state();
        assert!(tap(&mut state, KeyCode::Char('r')).contains(&RESTART));

        let (mut running, _) = start();
        running.is_join_available = true;
        assert!(!tap(&mut running, KeyCode::Char('r')).contains(&RESTART));

        let mut in_session = stopped_lan_state();
        in_session.session = crate::tui::state::Session::Connected {
            label: "synthetic".into(),
        };
        assert!(!tap(&mut in_session, KeyCode::Char('r')).contains(&RESTART));

        let mut blocked = stopped_lan_state();
        blocked.is_cleanup_uncertain = true;
        assert!(!tap(&mut blocked, KeyCode::Char('r')).contains(&RESTART));
    }

    #[test]
    fn stopped_lan_discovery_is_retried_on_a_backoff_without_a_keypress() {
        let mut state = stopped_lan_state();
        let first = state.now + Duration::from_millis(100);
        assert!(update(&mut state, Msg::Tick(first)).contains(&RESTART));
        let soon = first + LAN_RETRY_INTERVAL / 2;
        assert!(!update(&mut state, Msg::Tick(soon)).contains(&RESTART));
        let due = first + LAN_RETRY_INTERVAL;
        assert!(update(&mut state, Msg::Tick(due)).contains(&RESTART));
    }

    #[test]
    fn pairing_and_doctor_results_fill_their_tabs() {
        let (mut state, _) = init(Instant::now(), Size::new(80, 24));
        let pairing = PairingRow::from_pairing(&crate::devices::Pairing {
            id: "a1b2c3d4e5f6".into(),
            relationship: crate::devices::Relationship::JoinableHost,
            status: crate::devices::Status::Paired,
            address: None,
            name: None,
            name_kind: None,
            reported_name: None,
            handle: None,
        });
        let list = |names_warning: Option<&str>| PairingList {
            rows: vec![pairing.clone()],
            names_warning: names_warning.map(str::to_owned),
            machine_names: Default::default(),
        };
        update(
            &mut state,
            Msg::Pairings {
                seq: 1,
                result: Ok(list(Some("Pairing names could not be read."))),
            },
        );
        assert!(state.pairings_note.is_some());
        update(
            &mut state,
            Msg::Tailscale {
                seq: 1,
                state: TailscaleView::Running,
                computer: Some("Studio".into()),
            },
        );
        update(
            &mut state,
            Msg::Doctor {
                seq: 1,
                data: DoctorData {
                    info: DoctorInfo {
                        summary: "RDX 0.0.0 · synthetic".into(),
                        note: "Doctor never prompts.".into(),
                    },
                    rows: Vec::new(),
                },
            },
        );
        assert_eq!(state.pairings.items.len(), 1);
        assert_eq!(state.tailscale, TailscaleView::Running);
        assert_eq!(state.this_computer.as_deref(), Some("Studio"));
        assert!(state.doctor_info.is_some() && state.doctor.load.is_loaded);
        update(
            &mut state,
            Msg::Pairings {
                seq: 1,
                result: Err("Saved LAN pairings could not be read.".into()),
            },
        );
        assert_eq!(state.pairings.items.len(), 1);
        assert!(state.pairings.load.error.is_some());
        // A failed read says nothing about the names; the next good one clears the note.
        assert!(state.pairings_note.is_some());
        let seq = state.pairings.load.begin();
        let result = Ok(list(None));
        update(&mut state, Msg::Pairings { seq, result });
        assert_eq!(state.pairings_note, None);
    }
}
