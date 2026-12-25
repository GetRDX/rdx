//! The reducer's half for the session: starting a join from a device, a pairing or a typed
//! target, the pairing-code prompt, recovery, disconnecting, and closing the session before the
//! interface leaves. A session is either managed (owned by the interface until it ends) or
//! opened in a window of its own, which the viewer takes over and which then outlives the
//! interface; a managed session moves to its own window only by closing and opening again. The worker only performs what is asked here (`session.rs`);
//! every deadline and retry decision is made here, from `State::now`.
use super::access;
use super::app::Effect;
use super::foreground;
use super::host_code;
use super::listen;
use super::model::{DeviceRow, NearbyRow, PairingRow, SilentRow, SourceKind, StatusKind, Tone};
use super::names;
use super::pairing_watch;
use super::progress::{self, Kind, Outcome};
use super::session::{cleanup_blocked, JoinTarget, SecretCode, SessionCommand, SessionEvent};
use super::state::{Entry, Overlay, Reopen, Session, SessionClock, SessionLan, State};
use super::target::{self, Route};
use crate::code_entry::{CodeEntry, Step};
use crate::discovery::{self, safe_line, safe_text, LanCheck};
use crate::installed_viewer::{messages, policy, without_default_port};
use crate::refusal;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use rdx_control::client_owner::wire::PairingCode;
use rdx_control::client_owner::AttemptPhase;
use rdx_control::ViewerOutcome;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

const ALREADY_ACTIVE: &str = "A session is already active.";
const FORGETTING: &str = "A saved pairing is being forgotten. Try again in a moment.";
const OFFLINE: &str = "Device is offline.";
const NOT_ANSWERED: &str = "That device has not answered an RDX status check. Press r to refresh.";
const PAIRINGS_TAB: &str = "A saved pairing is joined from the Devices tab, where its computer shows as Paired LAN, or press o here to open it in a window of its own. Pair a new computer with `/join <address>`, or from the Devices tab while it is hosting on this network.";
const LAN_UNREACHABLE: &str = "That saved LAN computer did not answer an authenticated status check. Is `rdx host` running on it? Press r to refresh. If it no longer accepts this pairing, forget the pairing on the Pairings tab, then pair again with `/join <address>` and the host's code.";
const LAN_PENDING: &str =
    "That pairing is not finished. Complete it with `/join <address>` and the host's code.";
const LAN_UNAVAILABLE: &str = "That saved pairing cannot be used right now. Press r to refresh.";
const LAN_REMEMBERED: &str = "That LAN entry is remembered history and was never verified. Pair the computer with `/join <address>` and the host's code; after that it is joined from here.";
const NOT_AVAILABLE: &str = "Joining is not available in this build.";
const CODE_EXPIRED: &str = "The pairing code expired. Try again with a fresh host code.";
const NAMING_GAVE_WAY: &str =
    "Cancelled naming the pairing: a connection asked for its pairing code.";
const OPEN_TIMEOUT: &str = "The connection did not open in time.";
const DISCONNECTED: &str = "Disconnected.";
const OPENING_WINDOW: &str = "Opening the desktop in its own window…";
const NEARBY_FIRST: &str = "Join a nearby computer with Enter first; once it shows as paired it can be opened in its own window.";
const NOT_A_HOST: &str =
    "That pairing lets the other computer control this one; it is not a host to open.";
const PAIRING_FORGOTTEN: &str = "That pairing was forgotten. Pair the computer again first.";
const PAIRING_NO_ADDRESS: &str =
    "That pairing has no saved address on this network. Use `/open <address>`.";
const PAIRING_NO_HANDLE: &str = "That saved pairing cannot be told from another computer's at that address. Use `/open <address>`.";
const DETACH_NOT_CONNECTED: &str =
    "No connected session to move. Use `o` or `/open <target>` to open a window of its own.";
const DETACH_NEARBY: &str = "A session joined from a computer discovered on this network cannot be moved to its own window. Once the computer shows as paired, open it with `o`.";
const DETACHING: &str = "Closing this session to open it again in its own window. The window closes and reopens; if the host cannot be reached again, no window is left.";
const KEEPING: &str = "Closing this session to open it again in its own window; rdx tui quits once the window is open.";
const REOPEN_CANCELLED: &str =
    "Disconnecting. The desktop will not be opened again in a window of its own.";
const REOPEN_BUSY: &str = "The host still reports the closed session. Trying once more…";
const ALREADY_HANDED_OFF: &str =
    "The window was already handed to the viewer; close it from the window.";
const RESTART_FIRST: &str = "Restart rdx tui before joining again.";
const VIEWER_STOPPED: &str = "The viewer stopped before the desktop was displayed.";
const VIEWER_STOPPED_RECONNECTING: &str = "The viewer stopped before the connection was restored.";
const VIEWER_CLOSED: &str = "The viewer closed the connection before the desktop was displayed.";
const VIEWER_CLOSED_RECONNECTING: &str = "The viewer closed the connection before it was restored.";
/// The clock here advances in ticks, so a code submitted this close to its expiry would reach the
/// viewer after the viewer judged it expired; it is treated as expired here. The viewer owner
/// also counts the code's time from a moment before the prompt is read here, so an end it
/// reports this close to the expiry is the expiry (`has_code_run_out`).
const SUBMIT_MARGIN: Duration = Duration::from_secs(1);
/// Longest label kept for the header and notices.
const MAX_LABEL: usize = 64;

struct Request {
    target: JoinTarget,
    label: String,
    device: Option<String>,
}

/// Whether a session stays the interface's own or is handed to the viewer, and for a window
/// of its own whether the person named a display (`/open <target> --display`) or an
/// application (`/stream`).
#[derive(Clone, PartialEq, Eq)]
enum Mode {
    Managed,
    OwnWindow,
    OwnWindowOn {
        display: Option<u8>,
        app: Option<String>,
    },
}

/// A name or address as shown: cleaned of control characters and kept short.
pub(super) fn label_for(text: &str) -> String {
    safe_text(text).chars().take(MAX_LABEL).collect()
}

fn start(state: &mut State, request: Request, mode: Mode) -> Vec<Effect> {
    let is_hand_off = mode != Mode::Managed;
    state.session = Session::Preparing {
        label: request.label,
    };
    state.clock = SessionClock {
        is_hand_off,
        ..SessionClock::default()
    };
    state.session_device = request.device;
    state.session_target = Some(request.target.clone());
    state.session_host = match &request.target {
        JoinTarget::Tailscale { host, .. } => Some(host.clone()),
        _ => None,
    };
    // Before listening takes the row the session is opened from out of its list: the name
    // that row announces is what a pairing made in this session is named after.
    pairing_watch::session_started(state, &request.target);
    listen::session_started(state, &request.target, is_hand_off);
    let command = begin_progress(state, request.target, is_hand_off);
    vec![Effect::Session(match (command, mode) {
        (SessionCommand::JoinDirect { target, .. }, Mode::OwnWindowOn { display, app }) => {
            SessionCommand::JoinDirectOn {
                target,
                display,
                app,
            }
        }
        (command, _) => command,
    })]
}

/// Starts the record the progress line is drawn from, and returns what the worker is asked.
/// The line says what a join is doing from here on. A window of its own is also announced,
/// because the line does not say where the desktop will show; for a managed join nothing is,
/// and what an earlier action left in the notice is not kept above the line.
fn begin_progress(state: &mut State, target: JoinTarget, is_hand_off: bool) -> SessionCommand {
    if is_hand_off {
        progress::begin(state, Kind::Open);
        state.notify(OPENING_WINDOW, Tone::Muted);
        let is_reopen = false;
        return SessionCommand::JoinDirect { target, is_reopen };
    }
    progress::begin(state, Kind::Join);
    state.notice = None;
    SessionCommand::Join(target)
}

/// Opens the session that just closed again, in a window of its own. The worker waits a moment
/// first, because the host may still count the session that closed.
fn reopen(state: &mut State, should_quit: bool, has_retried_reopen: bool) -> Vec<Effect> {
    let Some(target) = state.session_target.clone() else {
        settle(state);
        return Vec::new();
    };
    let label = state.session.label().unwrap_or_default().to_owned();
    state.session = Session::Preparing { label };
    // A reopen that is asked once more goes on in the record of the first.
    let asked_before = state.clock.progress.take();
    state.clock = SessionClock {
        is_hand_off: true,
        is_reopen: true,
        has_retried_reopen,
        progress: asked_before,
        ..SessionClock::default()
    };
    if state.clock.progress.is_none() {
        progress::begin(state, Kind::Open);
    }
    state.should_quit_after_hand_off = should_quit;
    let is_reopen = true;
    let command = SessionCommand::JoinDirect { target, is_reopen };
    vec![Effect::Session(command)]
}

/// Why nothing can be joined for the rest of this run, if nothing can.
pub(super) fn barred(state: &State) -> Option<(String, Tone)> {
    if !state.is_join_available {
        Some((NOT_AVAILABLE.to_owned(), Tone::Warn))
    } else if state.is_cleanup_uncertain {
        let text = state.block_notice.clone();
        Some((text.unwrap_or_else(cleanup_blocked), Tone::Bad))
    } else {
        None
    }
}

/// Says why no join may start now and returns the (empty) effects, or None when one may.
pub(super) fn refuse(state: &mut State) -> Option<Vec<Effect>> {
    let (text, tone) = if let Some(barred) = barred(state) {
        barred
    } else if state.session.is_active() {
        (ALREADY_ACTIVE.to_owned(), Tone::Warn)
    } else if state.is_store_released() {
        let is_asking = state
            .remote_update
            .as_ref()
            .is_some_and(super::remote_update::RemoteUpdate::holds_pairings);
        let text = if is_asking {
            super::remote_update::ASKING_HOLDS_PAIRINGS
        } else {
            FORGETTING
        };
        (text.to_owned(), Tone::Warn)
    } else {
        return None;
    };
    state.notify(text, tone);
    Some(Vec::new())
}

fn say(state: &mut State, text: &str, tone: Tone) -> Vec<Effect> {
    state.notify(text, tone);
    Vec::new()
}

/// A host listening found: joined in a managed session, like one chosen by hand.
pub(super) fn start_listened(state: &mut State, target: JoinTarget, label: String) -> Vec<Effect> {
    if let Some(effects) = refuse(state) {
        return effects;
    }
    let device = None;
    let request = Request {
        target,
        label,
        device,
    };
    start(state, request, Mode::Managed)
}

/// `/join <target>`: a Tailscale name or address, a private address on this network, or the
/// id of a saved host.
/// Whether a Tailscale target names a computer is decided by an authenticated status check in
/// the worker. A LAN address joins as the saved pairing listed under Devices when it is one;
/// otherwise the worker asks the address which hosting instance runs there and the viewer owner
/// pairs with the host's code.
pub fn join_typed(state: &mut State, value: String) -> Vec<Effect> {
    if let Some(effects) = refuse(state) {
        return effects;
    }
    let typed = match typed_value(state, value) {
        Ok(typed) => typed,
        Err(sentence) => return say(state, &sentence, Tone::Warn),
    };
    if let Some(saved) = &typed.saved {
        return match saved_host_request(&typed.value, saved) {
            Some(request) => start(state, request, Mode::Managed),
            None => say(state, SAVED_ADDRESS_UNUSABLE, Tone::Warn),
        };
    }
    let value = typed.value;
    if let Route::LanAddress(route) = target::route(&value) {
        return join_typed_lan(state, &value, route);
    }
    start(state, typed_request(value), Mode::Managed)
}

/// What a typed target is joined as, by the rule of `rdx join`: the id of a saved host
/// (`rdx devices`, the Pairings tab) is that host's saved address, and the join goes on as if
/// the address had been typed. An id that cannot be joined is refused in the CLI's words.
fn typed_value(state: &State, value: String) -> Result<Typed, String> {
    use crate::devices::{joinable_host, HostById};
    let saved = state.pairings.items.iter().map(|row| &row.saved);
    match joinable_host(saved, &value) {
        HostById::NotSaved => Ok(Typed { value, saved: None }),
        HostById::Address {
            address,
            id,
            handle,
        } => Ok(Typed {
            value: address,
            saved: Some((id, handle)),
        }),
        HostById::Refused(sentence) => Err(sentence),
    }
}

/// The text a typed target goes on as: `typed_value`'s, for a question asked of the host
/// without joining it. Only `/stream` asks one, which Linux does not have.
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub(super) fn target_text(state: &State, value: String) -> Result<String, String> {
    typed_value(state, value).map(|typed| typed.value)
}

/// A typed target after the id of a saved host was read as its address: the text to join as,
/// and the pairing (its id and handle) the join is pinned to when it was an id.
struct Typed {
    value: String,
    saved: Option<(String, [u8; 16])>,
}

const SAVED_ADDRESS_UNUSABLE: &str = "That pairing's saved address is not one a join takes.";

/// The session for a saved host named by its id, labelled with its address.
fn saved_host_request(address: &str, saved: &(String, [u8; 16])) -> Option<Request> {
    let Route::LanAddress(route) = target::route(address) else {
        return None;
    };
    let (id, handle) = saved;
    Some(Request {
        target: JoinTarget::SavedHost {
            route,
            handle: *handle,
            id: id.clone(),
        },
        label: label_for(address),
        device: None,
    })
}

fn typed_request(value: String) -> Request {
    Request {
        label: label_for(&value),
        target: JoinTarget::Typed(value),
        device: None,
    }
}

fn address_request(route: SocketAddr) -> Request {
    Request {
        target: JoinTarget::TypedLan(route),
        label: label_for(&route.ip().to_string()),
        device: None,
    }
}

/// `/open <target>`: joins the target exactly as `rdx join <target>` does, in a window the
/// viewer takes over. A private address is paired with the host's code when it is not a saved
/// pairing yet; no hosting instance is expected of a typed target.
pub fn open_typed(state: &mut State, value: String) -> Vec<Effect> {
    open_typed_on(state, value, None, None)
}

/// `/open <target> --display <n>`: as `/open <target>`, starting on the display named. `app`
/// is the application whose window alone the RDX app shows (`/stream <target> <bundle id>`).
pub fn open_typed_on(
    state: &mut State,
    value: String,
    display: Option<u8>,
    app: Option<String>,
) -> Vec<Effect> {
    if let Some(effects) = refuse(state) {
        return effects;
    }
    let typed = match typed_value(state, value) {
        Ok(typed) => typed,
        Err(sentence) => return say(state, &sentence, Tone::Warn),
    };
    let value = typed.value;
    let request = match (&typed.saved, target::route(&value)) {
        (Some(saved), _) => match saved_host_request(&value, saved) {
            Some(request) => request,
            None => return say(state, SAVED_ADDRESS_UNUSABLE, Tone::Warn),
        },
        (None, Route::LanAddress(route)) => address_request(route),
        (None, Route::Lookup) => typed_request(value),
    };
    let mode = match (display, app) {
        (None, None) => Mode::OwnWindow,
        (display, app) => Mode::OwnWindowOn { display, app },
    };
    start(state, request, mode)
}

/// `o` on the Devices tab: the selected device in a window of its own. A nearby computer is
/// only ever opened through the viewer's managed discovery row, so it has to be paired first.
pub fn open_selected(state: &mut State) -> Vec<Effect> {
    if let Some(effects) = refuse(state) {
        return effects;
    }
    let request = match state.selected_entry() {
        Some(Entry::Device(device)) => device_request(state, device),
        Some(Entry::Nearby(_)) => Err(NEARBY_FIRST),
        Some(Entry::Silent(_)) => Err(SilentRow::NOT_JOINABLE),
        None => Err("No device selected."),
    };
    match request {
        Ok(request) => start(state, request, Mode::OwnWindow),
        Err(text) => say(state, text, Tone::Warn),
    }
}

/// `o` on the Pairings tab: the saved address of a host this computer joins, opened in a
/// window of its own pinned to that pairing's handle, matching `rdx join <id>`.
pub fn open_selected_pairing(state: &mut State) -> Vec<Effect> {
    if let Some(effects) = refuse(state) {
        return effects;
    }
    let request = state
        .selected_pairing()
        .map(|row| pairing_request(state, row));
    match request {
        Some(Ok(request)) => start(state, request, Mode::OwnWindow),
        Some(Err(text)) => say(state, text, Tone::Warn),
        None => say(state, "No pairing selected.", Tone::Warn),
    }
}

/// `s` and `U` on the Devices tab: the text `/stream` and `/update` take for the selected row,
/// which is the address the list shows it joinable at. The rows `o` refuses are refused with
/// the same words.
pub fn target_of_selected(state: &State) -> Result<String, &'static str> {
    match state.selected_entry() {
        Some(Entry::Device(device)) if device.status == StatusKind::Offline => Err(OFFLINE),
        Some(Entry::Device(device)) => device.join_target.clone().ok_or(NOT_ANSWERED),
        Some(Entry::Nearby(_)) => Err(NEARBY_FIRST),
        Some(Entry::Silent(_)) => Err(SilentRow::NOT_JOINABLE),
        None => Err("No device selected."),
    }
}

/// `s` on the Pairings tab: the selected pairing's id, which `/stream` reads as that saved
/// host and refuses, in the CLI's words, where it is none to join.
pub fn stream_value_of_selected_pairing(state: &State) -> Result<String, &'static str> {
    let row = state.selected_pairing().ok_or("No pairing selected.")?;
    Ok(row.id.clone())
}

/// The session is pinned to the pairing's handle and labelled with the pairing's name when it
/// has one, and its address otherwise.
fn pairing_request(state: &State, row: &PairingRow) -> Result<Request, &'static str> {
    use crate::devices::{Relationship, Status};
    if row.saved.relationship != Relationship::JoinableHost {
        return Err(NOT_A_HOST);
    }
    match row.saved.status {
        Status::Paired => {}
        Status::Pending => return Err(LAN_PENDING),
        Status::Forgotten => return Err(PAIRING_FORGOTTEN),
    }
    let Some(Route::LanAddress(route)) = row.saved.address.as_deref().map(target::route) else {
        return Err(PAIRING_NO_ADDRESS);
    };
    let Some(handle) = row.saved.handle else {
        return Err(PAIRING_NO_HANDLE);
    };
    let mut request = Request {
        target: JoinTarget::SavedHost {
            route,
            handle,
            id: row.saved.id.clone(),
        },
        label: label_for(&route.ip().to_string()),
        device: None,
    };
    if let Some(name) = names::of_pairing(state, row).name() {
        request.label = label_for(name);
    }
    Ok(request)
}

/// Whether the open session could be opened again in a window of its own. A session joined
/// from a nearby row cannot: the viewer owner opens those only as managed sessions.
pub fn can_keep(state: &State) -> bool {
    let is_connected = matches!(state.session, Session::Connected { .. });
    let is_reopenable = matches!(
        &state.session_target,
        Some(target) if !matches!(target, JoinTarget::Observed(_) | JoinTarget::Listened(_))
    );
    is_connected && is_reopenable
}

/// `/detach`: moves the connected session to a window of its own. A managed session can never
/// be handed to the viewer, so it is closed and opened again, and the person is told so.
pub fn detach(state: &mut State) -> Vec<Effect> {
    if !matches!(state.session, Session::Connected { .. }) {
        return say(state, DETACH_NOT_CONNECTED, Tone::Warn);
    }
    if !can_keep(state) {
        return say(state, DETACH_NEARBY, Tone::Warn);
    }
    close_to_reopen(state, false)
}

/// Closes the connected session so that `stopped` opens it again in its own window.
pub fn close_to_reopen(state: &mut State, should_quit: bool) -> Vec<Effect> {
    state.reopen_after_close = Some(Reopen { should_quit });
    let effects = close(state);
    let text = if should_quit { KEEPING } else { DETACHING };
    state.notify(text, Tone::Warn);
    effects
}

fn join_typed_lan(state: &mut State, value: &str, route: SocketAddr) -> Vec<Effect> {
    let address = without_default_port(value);
    // Only a pairing that answered its authenticated check is joined as that pairing, without a
    // code. Remembered history and a pairing that did not answer say nothing about who is at
    // the address now, so the address is asked instead.
    let saved = state.devices.items.iter().find(|device| {
        device.source == SourceKind::PairedLan
            && matches!(device.lan, Some(LanCheck::Reachable { .. }))
            && device.addresses.iter().any(|a| a == address)
    });
    let request = match saved.map(|device| device_request(state, device)) {
        Some(Ok(request)) => request,
        _ => address_request(route),
    };
    start(state, request, Mode::Managed)
}

/// Enter on the Devices tab: a device with a status observation, or a nearby computer.
pub fn join_selected(state: &mut State) -> Vec<Effect> {
    if let Some(effects) = refuse(state) {
        return effects;
    }
    let request = match state.selected_entry() {
        Some(Entry::Device(device)) => device_request(state, device),
        Some(Entry::Nearby(row)) => Ok(nearby_request(row)),
        // Nothing has shown which computer it is, and the viewer would refuse to open it.
        Some(Entry::Silent(_)) => Err(SilentRow::NOT_JOINABLE),
        None => Err("No device selected."),
    };
    match request {
        Ok(request) => start(state, request, Mode::Managed),
        Err(text) => say(state, text, Tone::Warn),
    }
}

/// A Tailscale device is joined by its node and addresses: the worker checks it first as
/// `/join` does, and the instance that answers is the one the owner must find. What the list's
/// own check observed is not reused, because that check gives up on a device whose IPv4
/// address refuses, while a host may still serve at its IPv6 address. The same check is how a
/// host that refused this device is asked again, which is how a person finds out that it was
/// allowed meanwhile.
fn device_request(state: &State, device: &DeviceRow) -> Result<Request, &'static str> {
    if device.source == SourceKind::PairedLan {
        return saved_lan_request(state, device);
    }
    if device.status == StatusKind::Offline {
        return Err(OFFLINE);
    }
    let target = discovery::tailscale_target(&device.id, &device.addresses).ok_or(NOT_ANSWERED)?;
    Ok(Request {
        target: JoinTarget::Device(target),
        label: label_for(&device.name),
        device: Some(device.id.clone()),
    })
}

/// A paired LAN computer is joined from the saved pairing, which needs no code: only the
/// owner's authenticated check of it names the hosting instance the owner must find.
/// The list knows such a computer only by its address, so the session is labelled with the
/// name of its pairing when there is one.
fn saved_lan_request(state: &State, device: &DeviceRow) -> Result<Request, &'static str> {
    let name = names::of_device(state, device);
    match &device.lan {
        Some(LanCheck::Reachable {
            handle,
            route,
            instance,
        }) => Ok(Request {
            target: JoinTarget::SavedLan {
                route: *route,
                handle: *handle,
                instance: instance.clone(),
            },
            label: label_for(name.as_deref().unwrap_or(&device.name)),
            device: Some(device.id.clone()),
        }),
        Some(LanCheck::Unreachable) => Err(LAN_UNREACHABLE),
        Some(LanCheck::Pending) => Err(LAN_PENDING),
        Some(LanCheck::Unavailable) => Err(LAN_UNAVAILABLE),
        None => Err(LAN_REMEMBERED),
    }
}

/// A computer hosting on this network is opened through the owner's own discovery row, which
/// asks for a pairing code when the host is not paired yet. A browsing owner opens the same row
/// again, to retry a mistyped code or to rejoin; an installed viewer from before that offers
/// each hosting run once.
fn nearby_request(row: &NearbyRow) -> Request {
    Request {
        target: JoinTarget::Observed(row.selection),
        label: label_for(&row.name),
        device: None,
    }
}

/// Enter on the Pairings tab: a saved pairing is not a host to join by itself.
pub fn join_selected_pairing(state: &mut State) -> Vec<Effect> {
    if let Some(effects) = refuse(state) {
        return effects;
    }
    say(state, PAIRINGS_TAB, Tone::Warn)
}

/// Stops the viewer; the remote host keeps running.
pub fn disconnect(state: &mut State) -> Vec<Effect> {
    if end_held_window(state) {
        // The window was gone for the worker while the join still waited here.
        return listen::report_again(state);
    }
    match state.session {
        Session::Idle | Session::Failed { .. } => {
            state.notify("No session to disconnect.", Tone::Muted);
            Vec::new()
        }
        Session::Closing { .. } => {
            cancel_reopen(state);
            Vec::new()
        }
        _ => {
            let was_reopening = state.clock.is_reopen;
            state.clock.was_closed_by_user = true;
            progress::cancel(state);
            let effects = close(state);
            if was_reopening {
                // A reopen cancelled before it was sent ends as a start that failed while
                // closing, which says nothing, so the change of plan is said here.
                state.notify(REOPEN_CANCELLED, Tone::Warn);
            }
            effects
        }
    }
}

/// A disconnect while the session is already closing. If it closes to be opened again in its
/// own window, the person changed their mind: the reopen is given up, and so is a quit that
/// waited for it, or the window would be handed to the viewer where nothing here can close it.
fn cancel_reopen(state: &mut State) {
    if state.reopen_after_close.take().is_none() {
        state.notify("Already disconnecting.", Tone::Muted);
        return;
    }
    state.clock.was_closed_by_user = true;
    state.notify(REOPEN_CANCELLED, Tone::Warn);
}

/// A window of its own that failed and only waits for the host to say whether it refused
/// (`access`) has nothing left to stop: the worker would never confirm a stop. A disconnect
/// or a quit ends it at once, as the failure it was. Returns whether there was one.
fn end_held_window(state: &mut State) -> bool {
    let held = access::take_held_window(state);
    if let Some(text) = &held {
        failed(state, text);
    }
    held.is_some()
}

/// Moves to Closing and asks the worker to stop the viewer. The viewer confirms with `Stopped`.
/// A quit that waited for this session's window to reopen is given up with it: should the
/// viewer take the window after all, the interface stays to say where it went.
pub(super) fn close(state: &mut State) -> Vec<Effect> {
    let label = state.session.label().unwrap_or_default().to_owned();
    state.session = Session::Closing { label };
    // The host's answer to whether it refused is not waited for any more.
    state.clock.held = None;
    state.should_quit_after_hand_off = false;
    state.clock.drain_deadline = Some(state.now + policy::DRAIN_DEADLINE);
    state.clock.opening_deadline = None;
    state.clock.retry_at = None;
    close_session_cards(state);
    vec![Effect::Session(SessionCommand::Disconnect)]
}

/// The code prompt and the quit card belong to the session as it was; once it changes under
/// them they would act on something that is no longer there.
fn close_session_cards(state: &mut State) {
    if matches!(state.overlay, Some(Overlay::Code | Overlay::QuitSession(_))) {
        state.overlay = None;
    }
}

/// A quit key, terminal loss or signal while a session may be open: close it first, bounded by
/// the drain deadline, while the interface keeps drawing "Closing session…".
/// A host this interface started is stopped the same bounded way, and waited for as well, and
/// so is its guest-link host.
pub fn begin_shutdown(state: &mut State) -> Vec<Effect> {
    if state.is_shutting_down() {
        return Vec::new();
    }
    end_held_window(state);
    if !state.has_work_to_finish() {
        state.quit();
        return Vec::new();
    }
    let wait = if state.foreground.is_owned() {
        policy::DRAIN_DEADLINE.max(foreground::STOP_DEADLINE)
    } else {
        policy::DRAIN_DEADLINE
    };
    state.shutdown = Some(state.now + wait);
    state.overlay = None;
    let mut effects = foreground::stop_for_quit(state);
    effects.extend(super::guest::stop_for_quit(state));
    if !state.has_viewer_work() {
        return effects;
    }
    if state.session.is_active() {
        // Leaving now means closing: a reopen that was waiting, or under way, is given up.
        state.reopen_after_close = None;
        progress::cancel(state);
        close(state);
    }
    // Without a session the worker may be installing the viewer for listening. Leaving now
    // would end the process in the middle of that, so it is cancelled and its answer is
    // waited for.
    effects.push(Effect::Session(SessionCommand::Shutdown));
    effects
}

/// A background thread died. Any open session is closed the same bounded way as for a quit
/// before the interface leaves with the failure, so the viewer is never left running.
pub fn worker_failed(state: &mut State, reason: String) -> Vec<Effect> {
    state.failure.get_or_insert(reason);
    begin_shutdown(state)
}

/// The session worker itself died. It cannot be installing the viewer for listening any more
/// and will never answer about that, so leaving does not wait for the answer.
pub fn session_worker_failed(state: &mut State, reason: String) -> Vec<Effect> {
    state.listen_request = None;
    listen::abandon(state);
    worker_failed(state, reason)
}

pub fn on_event(state: &mut State, event: SessionEvent) -> Vec<Effect> {
    match event {
        SessionEvent::Preparing => {}
        SessionEvent::Step(step) => progress::enter(state, step),
        SessionEvent::Reason(text) => progress::reason(state, &text),
        SessionEvent::ReasonOrRefusal(text) => access::reason(state, &text),
        SessionEvent::Target(host) => {
            listen::host_known(state, &host);
            state.session_host = Some(host);
        }
        SessionEvent::LanHost(instance) => pairing_watch::lan_host_known(state, instance),
        SessionEvent::Connecting => connecting(state),
        SessionEvent::NeedCode { expires } => need_code(state, expires),
        SessionEvent::CodeAccepted => code_accepted(state),
        SessionEvent::Opened => opened(state),
        SessionEvent::Connected => connected(state),
        SessionEvent::Ended(outcome) => return ended(state, outcome),
        SessionEvent::PairingFailed => return pairing_failed(state),
        SessionEvent::Stopped(outcome) => return stopped(state, outcome),
        SessionEvent::Busy(text) => return busy(state, &text),
        SessionEvent::HandedOff => return handed_off(state),
        SessionEvent::HandOffUnconfirmed(text) => hand_off_unconfirmed(state, &text),
        SessionEvent::Rejected => rejected(state),
        SessionEvent::Failed(text) => start_failed(state, &text),
        SessionEvent::FailedOrRefused(text) => return access::window_failed(state, &text),
    }
    Vec::new()
}

/// The session could not start. A join of a typed Tailscale target begins with a status check
/// of the worker's own, which ends in the refusal's words when the host does not allow this
/// device; that host is then left unasked like any other that refused.
fn start_failed(state: &mut State, text: &str) {
    if text == refusal::NOT_ALLOWED {
        access::refused(state);
    } else {
        failed(state, text);
    }
}

/// The owner reports that it is connecting after a code was sent: the host took the code.
fn code_accepted(state: &mut State) {
    pairing_watch::host_accepted(state);
    progress::enter(state, progress::Step::Owner(AttemptPhase::Connecting));
}

/// The desktop is opening, so the deadline for that is met. From here the owner has its own
/// limit for the desktop to show.
fn opened(state: &mut State) {
    state.clock.opening_deadline = None;
    progress::enter(state, progress::Step::Owner(AttemptPhase::Negotiating));
}

/// The owner turned the request away before an attempt began.
fn rejected(state: &mut State) {
    progress::finish(state, Outcome::Failed(messages::HOST_UNAVAILABLE));
    settle(state);
    state.notify(messages::HOST_UNAVAILABLE, Tone::Warn);
}

fn connecting(state: &mut State) {
    if let Session::Preparing { label } = &mut state.session {
        let label = std::mem::take(label);
        state.session = Session::Connecting { label };
        state.clock.opening_deadline = Some(state.now + opening_allowance(state));
    }
}

/// How long the desktop may take to start opening once the request, or a code, is sent. A
/// managed session is closed after the listener's short deadline, which is safe: its viewer
/// keeps its lease while it stops. A window of its own cannot, so closing one while the viewer
/// is in a connect step it cannot interrupt may end as cleanup that is never confirmed. It is
/// therefore left to the viewer's own limits, with the time `rdx join` allows as the last word.
fn opening_allowance(state: &State) -> Duration {
    if state.clock.is_hand_off {
        policy::DIRECT_STARTUP_DEADLINE
    } else {
        policy::OPENING_DEADLINE
    }
}

fn need_code(state: &mut State, expires: Instant) {
    let label = match state.session.label() {
        Some(label) if !matches!(state.session, Session::Closing { .. }) => label.to_owned(),
        _ => return,
    };
    state.session = Session::NeedCode {
        label,
        entry: CodeEntry::default(),
        expires,
    };
    // The prompt has its own deadline, the code's expiry.
    state.clock.opening_deadline = None;
    pairing_watch::code_asked(state);
    // The prompt is the one thing that needs an answer, so it takes the screen; the pairing
    // code card is closed with a notice, not replaced silently. A card no frame showed yet drops
    // its answer with it, so the host is not acknowledged and closes that pairing window. A
    // name card is not lost silently either: its notice says what became of the name.
    host_code::hide_for_prompt(state);
    pairing_watch::card_gives_way(state, NAMING_GAVE_WAY);
    state.overlay = Some(Overlay::Code);
    progress::enter(state, progress::Step::WaitingForCode);
}

fn connected(state: &mut State) {
    let Some(label) = state.session.label().map(str::to_owned) else {
        return;
    };
    if matches!(state.session, Session::Closing { .. }) {
        return;
    }
    let was_recovering = matches!(state.session, Session::Recovering { .. });
    let restored = was_recovering && state.clock.has_ever_displayed;
    let (outcome, text) = if restored {
        (Outcome::Reconnected, messages::CONNECTION_RESTORED)
    } else {
        (Outcome::Connected, messages::DESKTOP_DISPLAYED)
    };
    progress::finish(state, outcome);
    state.session = Session::Connected { label };
    state.clock.opening_deadline = None;
    state.clock.recovery_since = None;
    state.clock.retry_at = None;
    state.clock.retries = 0;
    state.clock.was_code_refused = false;
    state.clock.has_ever_displayed = true;
    // What the viewer said of an attempt that reached its desktop explains no later end.
    state.clock.reason = None;
    state.clock.may_be_refused = false;
    // The host let this device in. Should it stop doing so, it is asked about that afresh.
    state.clock.has_asked_host = false;
    access::allowed(state);
    pairing_watch::host_accepted(state);
    state.notify(text, Tone::Good);
}

fn can_recover(state: &State) -> bool {
    match state.session {
        Session::Recovering { .. } => {
            let since = state.clock.recovery_since;
            state.clock.retries < policy::MAX_RETRIES
                && since.is_some_and(|since| {
                    state.now.saturating_duration_since(since) < policy::RECOVERY_WINDOW
                })
        }
        Session::Preparing { .. }
        | Session::Connecting { .. }
        | Session::NeedCode { .. }
        | Session::Connected { .. } => true,
        Session::Idle | Session::Closing { .. } | Session::Failed { .. } => false,
    }
}

pub(super) fn ended(state: &mut State, outcome: ViewerOutcome) -> Vec<Effect> {
    if outcome == ViewerOutcome::CleanupUncertain {
        uncertain(state);
        return Vec::new();
    }
    // A late report for a session that already ended, such as one arriving after the drain
    // deadline, must not bring it back.
    if !state.session.is_active() || matches!(state.session, Session::Closing { .. }) {
        return Vec::new();
    }
    // The viewer's reason may stand for the host's refusal: the host is asked first.
    if let Some(effects) = access::hold_attempt(state, outcome) {
        return effects;
    }
    if outcome == ViewerOutcome::ConnectionLost && can_recover(state) {
        recover(state);
        return Vec::new();
    }
    let (words, tone) = last_words(state, outcome);
    // The end says why, when the viewer did. A join that ends here is logged once it has
    // stopped.
    let text = progress::with_reason(state, words);
    progress::fail(state, &text);
    let effects = close(state);
    state.notify(text, tone);
    if outcome == ViewerOutcome::IntentionalDisconnect {
        // The viewer is already stopping on its own.
        return Vec::new();
    }
    effects
}

/// What is said when a session ends for good, in the listener's words. The viewer reports an
/// end of its own making, such as its limit for the desktop to show, as it reports a
/// disconnect it was asked for. Nothing here asked for one that arrives under a join in
/// progress, so that one is a join that failed, and is said and logged as one: as the code's
/// expiry when that is the limit the viewer reached, in the words the interface has for
/// reaching it first.
fn last_words(state: &State, outcome: ViewerOutcome) -> (&'static str, Tone) {
    let has_ever_displayed = state.clock.has_ever_displayed;
    match outcome {
        ViewerOutcome::Fatal => (messages::CONNECTION_FAILED, Tone::Bad),
        ViewerOutcome::RemoteEnded => (messages::HOST_ENDED, Tone::Warn),
        ViewerOutcome::ConnectionLost => (messages::recovery_failed(has_ever_displayed), Tone::Bad),
        ViewerOutcome::IntentionalDisconnect if has_code_run_out(state) => {
            (CODE_EXPIRED, Tone::Warn)
        }
        ViewerOutcome::IntentionalDisconnect if state.has_progress_line() => {
            (viewer_closed(has_ever_displayed), Tone::Warn)
        }
        ViewerOutcome::IntentionalDisconnect | ViewerOutcome::CleanupUncertain => {
            (DISCONNECTED, Tone::Muted)
        }
    }
}

/// Whether the code prompt is at its expiry, as far as a clock that advances in ticks can
/// tell. Whichever of the interface and the viewer owner notices first ends the attempt, and
/// either way it ended because the code ran out.
fn has_code_run_out(state: &State) -> bool {
    matches!(
        state.session,
        Session::NeedCode { expires, .. } if state.now + SUBMIT_MARGIN >= expires
    )
}

/// A join in progress under a session that had shown its desktop is a reconnect: what ends
/// it did not come before a desktop was displayed.
fn viewer_closed(has_ever_displayed: bool) -> &'static str {
    if has_ever_displayed {
        VIEWER_CLOSED_RECONNECTING
    } else {
        VIEWER_CLOSED
    }
}

fn viewer_stopped(has_ever_displayed: bool) -> &'static str {
    if has_ever_displayed {
        VIEWER_STOPPED_RECONNECTING
    } else {
        VIEWER_STOPPED
    }
}

/// The host turned the code down. That is not a failing connection, so it gets its own words,
/// and the retry that asks for the code again starts a fresh recovery window and count, so
/// however many codes were wrong another try stays possible. The host bounds how many codes it
/// accepts. Sending the next code restores the recovery a later lost connection gets.
fn pairing_failed(state: &mut State) -> Vec<Effect> {
    let was_supplied = matches!(state.session, Session::Connecting { .. });
    if !was_supplied {
        return ended(state, ViewerOutcome::ConnectionLost);
    }
    state.clock.recovery_since = None;
    state.clock.retries = 0;
    state.clock.was_code_refused = true;
    recover(state);
    state.notify(messages::PAIRING_FAILED, Tone::Warn);
    Vec::new()
}

fn recover(state: &mut State) {
    let label = state.session.label().unwrap_or_default().to_owned();
    state.session = Session::Recovering {
        label,
        retries: state.clock.retries,
    };
    state.clock.recovery_since.get_or_insert(state.now);
    state.clock.retry_at = Some(state.now + policy::RETRY_DELAY);
    state.clock.opening_deadline = None;
    close_session_cards(state);
    // The progress line says which try this is; the notice says why there is one, in the
    // viewer's words when it gave any.
    progress::retrying(state);
    let lost = messages::reconnecting(state.clock.has_ever_displayed);
    let text = progress::take_reason(state).unwrap_or_else(|| lost.to_owned());
    state.notify(text, Tone::Warn);
}

fn stopped(state: &mut State, outcome: ViewerOutcome) -> Vec<Effect> {
    if outcome == ViewerOutcome::CleanupUncertain {
        uncertain(state);
        return Vec::new();
    }
    // A late stop for a session that already ended keeps the reason it ended with.
    if !state.session.is_active() {
        return Vec::new();
    }
    if let Some(Reopen { should_quit }) = state.reopen_after_close.take() {
        return reopen(state, should_quit, false);
    }
    let announce = state.clock.was_closed_by_user;
    // A viewer that stops under a join nobody closed ends it without its desktop: the worker
    // stopped it because a retry or a code could not be sent. A join that was being closed
    // has said why, and is logged as that.
    let was_joining = state.has_progress_line();
    let words = viewer_stopped(state.clock.has_ever_displayed);
    progress::finish(state, Outcome::Failed(words));
    settle(state);
    if announce {
        state.notify(DISCONNECTED, Tone::Muted);
    } else if was_joining {
        state.notify(words, Tone::Bad);
    }
    Vec::new()
}

/// The host or the viewer was occupied. A reopen asks once more, because the host may not have
/// noticed yet that the session it replaces is gone; anything else fails with the reason.
fn busy(state: &mut State, text: &str) -> Vec<Effect> {
    let is_opening = matches!(
        state.session,
        Session::Preparing { .. } | Session::Connecting { .. }
    );
    let can_retry = is_opening && state.clock.is_reopen && !state.clock.has_retried_reopen;
    if !can_retry {
        failed(state, text);
        return Vec::new();
    }
    state.notify(REOPEN_BUSY, Tone::Warn);
    let should_quit = state.should_quit_after_hand_off;
    reopen(state, should_quit, true)
}

/// The viewer took the window over: nothing here can reach that session any more. A disconnect
/// or a quit that was already on its way arrives too late, and says so.
fn handed_off(state: &mut State) -> Vec<Effect> {
    state.has_handed_off = true;
    if !state.session.is_active() {
        return Vec::new();
    }
    let was_closing = matches!(state.session, Session::Closing { .. });
    let should_quit = state.should_quit_after_hand_off;
    access::allowed(state);
    // The window keeps the host in use; when it is free again it is new to listening, over
    // Tailscale as on this network.
    state.session_lan = SessionLan::default();
    state.session_host = None;
    // The host accepted the code, if one was asked for: the window is the viewer's now.
    pairing_watch::host_accepted(state);
    progress::finish(state, Outcome::HandedOff);
    settle(state);
    if was_closing {
        state.notify(ALREADY_HANDED_OFF, Tone::Warn);
    } else {
        state.notify(messages::HANDED_OFF, Tone::Good);
    }
    if !should_quit {
        return Vec::new();
    }
    // Leaving still has to stop any host, guest link or listener install running meanwhile,
    // and wait for it; otherwise `begin_shutdown` quits at once.
    begin_shutdown(state)
}

/// Whether the viewer took the window over is unknown, so it may be running. As after an
/// unconfirmed cleanup nothing else is opened and leaving is an error, with the advice
/// `rdx join` gives.
fn hand_off_unconfirmed(state: &mut State, text: &str) {
    let advice = safe_text(text);
    let message = format!("{advice} {RESTART_FIRST}");
    progress::finish(state, Outcome::Unconfirmed(&message));
    settle(state);
    listen::abandon(state);
    state.has_handed_off = true;
    state.is_cleanup_uncertain = true;
    state.exit_error = Some(advice);
    state.block_notice = Some(message.clone());
    state.notify(message.clone(), Tone::Bad);
    state.session = Session::Failed { message };
}

/// Back to no session, and out of the interface if a quit was waiting for this.
fn settle(state: &mut State) {
    state.session = Session::Idle;
    state.clock = SessionClock::default();
    state.session_device = None;
    let ended = listen::Ended {
        target: state.session_target.take(),
        host: state.session_host.take(),
        lan: std::mem::take(&mut state.session_lan),
    };
    listen::session_ended(state, ended);
    state.reopen_after_close = None;
    state.should_quit_after_hand_off = false;
    close_session_cards(state);
    // A code that was sent may have paired the host even though the session did not last.
    pairing_watch::code_settled(state);
    state.finish_shutdown();
}

pub(super) fn failed(state: &mut State, text: &str) {
    if has_code_run_out(state) {
        return code_ran_out(state);
    }
    let was_closing = matches!(state.session, Session::Closing { .. });
    // The whole reason is kept: an actionable hint at the end of a long message must survive,
    // and the screen wraps it. RDX's own sentences for a join that failed run past the bound
    // of a name, so the bound is that of a line.
    let message = safe_line(text);
    progress::finish(state, Outcome::Failed(&message));
    settle(state);
    if was_closing {
        // A start that was cancelled, or failed while the person was already leaving.
        return;
    }
    state.notify(message.clone(), Tone::Bad);
    state.session = Session::Failed { message };
}

/// A window of its own whose code prompt the viewer owner ended at the code's expiry, before
/// the interface noticed it. The owner reports that as a cancelled connection, which nobody
/// asked for, so it ends as it does when the interface notices first: with no session left
/// and the expiry said and logged.
fn code_ran_out(state: &mut State) {
    progress::finish(state, Outcome::Failed(CODE_EXPIRED));
    settle(state);
    state.notify(CODE_EXPIRED, Tone::Warn);
}

/// Cleanup could not be confirmed: no other viewer may be opened, and leaving is an error.
fn uncertain(state: &mut State) {
    let exit = format!(
        "{} Check the viewer before joining again.",
        messages::CLEANUP_UNCONFIRMED
    );
    let message = cleanup_blocked();
    progress::finish(state, Outcome::Unconfirmed(&message));
    settle(state);
    // Nothing may be opened any more, so there is nothing left to listen for.
    listen::abandon(state);
    state.is_cleanup_uncertain = true;
    state.exit_error = Some(exit);
    state.notify(message.clone(), Tone::Bad);
    state.session = Session::Failed { message };
}

pub fn on_tick(state: &mut State) -> Vec<Effect> {
    let now = state.now;
    let is_quit_overdue = state.shutdown.is_some_and(|deadline| now >= deadline);
    if is_quit_overdue && !state.session.is_active() {
        // The worker never answered about the viewer it was starting for listening, or a host
        // started here never confirmed its stop (`foreground::on_tick` has said so).
        state.quit();
        return Vec::new();
    }
    match state.session {
        Session::NeedCode { expires, .. } if now >= expires => {
            give_up(state, CODE_EXPIRED, Tone::Warn)
        }
        Session::Closing { .. } => {
            if state
                .clock
                .drain_deadline
                .is_some_and(|deadline| now >= deadline)
            {
                uncertain(state);
            }
            Vec::new()
        }
        Session::Connecting { .. } | Session::Recovering { .. } => tick_attempt(state),
        _ => Vec::new(),
    }
}

/// Deadlines of an attempt in flight: the opening deadline, and while recovering the window and
/// the next retry.
fn tick_attempt(state: &mut State) -> Vec<Effect> {
    let now = state.now;
    let is_recovering = matches!(state.session, Session::Recovering { .. });
    let window_over = state
        .clock
        .recovery_since
        .is_some_and(|since| now.saturating_duration_since(since) >= policy::RECOVERY_WINDOW);
    if is_recovering && window_over {
        let text = messages::recovery_failed(state.clock.has_ever_displayed);
        return give_up(state, text, Tone::Bad);
    }
    if state
        .clock
        .opening_deadline
        .is_some_and(|deadline| now >= deadline)
    {
        return give_up(state, OPEN_TIMEOUT, Tone::Bad);
    }
    if is_recovering && state.clock.retry_at.is_some_and(|due| now >= due) {
        return retry(state);
    }
    Vec::new()
}

/// Ends the attempt because a deadline of the interface's own passed. The reason is said, and
/// is how a join in progress is logged once the viewer has stopped.
fn give_up(state: &mut State, text: &str, tone: Tone) -> Vec<Effect> {
    progress::fail(state, text);
    state.notify(text, tone);
    close(state)
}

fn retry(state: &mut State) -> Vec<Effect> {
    state.clock.retries += 1;
    state.clock.retry_at = None;
    state.clock.opening_deadline = Some(state.now + policy::OPENING_DEADLINE);
    if let Session::Recovering { retries, .. } = &mut state.session {
        *retries = state.clock.retries;
    }
    progress::enter(state, progress::Step::Sending);
    vec![Effect::Session(SessionCommand::Retry)]
}

/// The pairing code is typed as the host shows it. Esc cancels the attempt; nothing else leaves
/// the prompt but a completed code or the code's expiry.
pub fn code_key(state: &mut State, key: KeyEvent) -> Vec<Effect> {
    if key.code == KeyCode::Esc {
        return disconnect(state);
    }
    if has_code_run_out(state) {
        return give_up(state, CODE_EXPIRED, Tone::Warn);
    }
    let Session::NeedCode { entry, .. } = &mut state.session else {
        return Vec::new();
    };
    let step = code_unit(&key).map(|unit| entry.press(unit));
    entry.end_batch();
    match step {
        Some(Step::Submitted(code)) => supply(state, code),
        Some(Step::Cancelled) => disconnect(state),
        Some(Step::Editing) | None => {
            state.overlay = Some(Overlay::Code);
            Vec::new()
        }
    }
}

/// The key as the code entry's state machine takes it, or None for keys it never sees: arrows,
/// function keys and anything that is not one ASCII character.
fn code_unit(key: &KeyEvent) -> Option<u16> {
    let is_control = key.modifiers.contains(KeyModifiers::CONTROL);
    let is_alt = key.modifiers.contains(KeyModifiers::ALT);
    match key.code {
        KeyCode::Backspace => Some(0x7f),
        KeyCode::Enter => Some(0x0d),
        KeyCode::Char('u') if is_control => Some(0x15),
        KeyCode::Char(c) if !is_control && !is_alt && c.is_ascii() && !c.is_ascii_control() => {
            Some(u16::from(c as u8))
        }
        _ => None,
    }
}

fn supply(state: &mut State, code: PairingCode) -> Vec<Effect> {
    let label = state.session.label().unwrap_or_default().to_owned();
    state.session = Session::Connecting { label };
    state.clock.opening_deadline = Some(state.now + opening_allowance(state));
    // After a refused code, the retry that asked again and the time spent typing were not a
    // failing connection and must not count against the recovery of the one that follows. A
    // prompt reached while recovering keeps its window: a host that never answers ends it.
    if std::mem::take(&mut state.clock.was_code_refused) {
        state.clock.recovery_since = None;
        state.clock.retries = 0;
    }
    pairing_watch::code_supplied(state);
    progress::enter(state, progress::Step::SendingCode);
    vec![Effect::Session(SessionCommand::SupplyCode(SecretCode(
        code,
    )))]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tracked_devices::Tracked;
    use crate::tui::app::{init, update, Msg};
    use crate::tui::model::{DeviceList, NearbyTrust, Observation, SourceKind};
    use crate::tui::state::{EntryKey, Tab};
    use ratatui::layout::Size;
    use rdx_control::client_owner::wire::AttemptStep;
    use rdx_control::client_owner::SelectionId;
    use rdx_session::{HostIdentity, PublicAddress, PublicTarget};
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

    const CODE_LIFETIME: Duration = Duration::from_secs(120);

    fn observation(index: u8) -> Observation {
        Observation {
            host: HostIdentity {
                node: format!("synthetic-node-{index}"),
                instance: "a".repeat(64).parse().unwrap(),
            },
            address: SocketAddr::new(Ipv4Addr::new(192, 0, 2, index).into(), 49379),
        }
    }

    /// The address the fixture gives every device row, one Tailscale gives out: a host is
    /// asked only at such an address.
    fn row_address() -> SocketAddr {
        SocketAddr::new(Ipv4Addr::new(100, 64, 0, 1).into(), 49379)
    }

    /// The Tailscale node of the fixture's device row named `name`: its letters and digits,
    /// with a hyphen for each space.
    fn node_named(name: &str) -> String {
        let kept = name.chars().filter_map(|c| match c {
            ' ' => Some('-'),
            c if c.is_ascii_alphanumeric() => Some(c.to_ascii_lowercase()),
            _ => None,
        });
        kept.collect()
    }

    fn device_id(name: &str) -> String {
        format!("tailscale:{}", node_named(name))
    }

    /// A device row; `seen` is the index of the status check that answered for it, if one did.
    fn device(name: &str, status: StatusKind, seen: Option<u8>) -> DeviceRow {
        DeviceRow {
            id: device_id(name),
            name: name.into(),
            status,
            status_label: "Available",
            is_answered: seen.is_some(),
            source: SourceKind::Tailscale,
            observation: seen.map(observation),
            lan: None,
            join_target: seen.map(|_| row_address().ip().to_string()),
            addresses: vec![row_address().ip().to_string()],
            last_seen: None,
            host: None,
            route_line: None,
            handshake_line: None,
            was_rdx_host: false,
        }
    }

    fn nearby(index: u8, trust: NearbyTrust) -> NearbyRow {
        NearbyRow {
            selection: SelectionId::from_bytes([index; 32]),
            name: format!("Synthetic nearby {index}"),
            trust,
            saved: None,
        }
    }

    fn start_state() -> State {
        let (mut state, _) = init(Instant::now(), Size::new(80, 24));
        state.is_join_available = true;
        state.devices.items = vec![
            device("Synthetic host", StatusKind::Available, Some(1)),
            device("Synthetic offline", StatusKind::Offline, None),
            device("Synthetic busy", StatusKind::InUse, Some(3)),
            device("Synthetic bare", StatusKind::Available, None),
        ];
        state
    }

    /// Puts the cursor on a device row, whichever group lists it.
    fn select_device(state: &mut State, name: &str) {
        assert!(state.select_key(&EntryKey::Device(device_id(name))));
    }

    /// Puts the cursor on the row of the computer discovered on this network as `index`.
    fn select_nearby(state: &mut State, index: u8) {
        let selection = SelectionId::from_bytes([index; 32]);
        assert!(state.select_key(&EntryKey::Nearby(selection)));
    }

    fn chord(state: &mut State, code: KeyCode, modifiers: KeyModifiers) -> Vec<Effect> {
        let at = state.now;
        let key = KeyEvent::new(code, modifiers);
        update(state, Msg::Key { key, at })
    }

    fn key(state: &mut State, code: KeyCode) -> Vec<Effect> {
        chord(state, code, KeyModifiers::NONE)
    }

    fn event(state: &mut State, event: SessionEvent) -> Vec<Effect> {
        update(state, Msg::Session(event))
    }

    fn advance(state: &mut State, by: Duration) -> Vec<Effect> {
        let now = state.now + by;
        update(state, Msg::Tick(now))
    }

    fn notice(state: &State) -> &str {
        &state.notice.as_ref().expect("a notice").text
    }

    /// A Tailscale device as the worker is sent to check and join it: by its node and its
    /// addresses.
    fn device_target(node: &str, addresses: &[SocketAddr]) -> PublicTarget {
        let endpoints = addresses
            .iter()
            .map(|address| PublicAddress::try_from(*address));
        let endpoints = endpoints.collect::<Result<_, _>>().unwrap();
        PublicTarget::selected(endpoints, node.into()).unwrap()
    }

    /// The command that joins the fixture's device row named `name`.
    fn device_join(name: &str) -> Effect {
        let target = device_target(&node_named(name), &[row_address()]);
        Effect::Session(SessionCommand::Join(JoinTarget::Device(target)))
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-app-catalog")
    ))]
    fn typed_join(value: &str) -> Effect {
        Effect::Session(SessionCommand::Join(JoinTarget::Typed(value.into())))
    }

    fn command(state: &mut State, input: &str) -> Vec<Effect> {
        key(state, KeyCode::Char('/'));
        for c in input.chars() {
            key(state, KeyCode::Char(c));
        }
        key(state, KeyCode::Enter)
    }

    /// A state with a session that has reached Connecting, from the first device row.
    fn connecting() -> State {
        let mut state = start_state();
        assert_eq!(
            key(&mut state, KeyCode::Enter),
            vec![device_join("Synthetic host")]
        );
        event(&mut state, SessionEvent::Preparing);
        event(&mut state, SessionEvent::Connecting);
        state
    }

    fn connected() -> State {
        let mut state = connecting();
        event(&mut state, SessionEvent::Opened);
        event(&mut state, SessionEvent::Connected);
        state
    }

    fn need_code(state: &mut State) {
        let expires = state.now + CODE_LIFETIME;
        event(state, SessionEvent::NeedCode { expires });
    }

    fn type_text(state: &mut State, text: &str) {
        for c in text.chars() {
            key(state, KeyCode::Char(c));
        }
    }

    fn entered(state: &State) -> (String, bool) {
        let Session::NeedCode { entry, .. } = &state.session else {
            panic!("no code prompt: {:?}", state.session);
        };
        let (bytes, separator) = entry.visible();
        (String::from_utf8(bytes.to_vec()).unwrap(), separator)
    }

    fn is_closing(state: &State) -> bool {
        matches!(state.session, Session::Closing { .. })
    }

    fn disconnect_effect() -> Vec<Effect> {
        vec![Effect::Session(SessionCommand::Disconnect)]
    }

    /// Ctrl+D over a connected session asks first; pressed again it closes the session.
    fn quit_now(state: &mut State) -> Vec<Effect> {
        chord(state, KeyCode::Char('d'), KeyModifiers::CONTROL);
        chord(state, KeyCode::Char('d'), KeyModifiers::CONTROL)
    }

    /// The first device row opened in a window of its own.
    fn own_window(is_reopen: bool) -> Vec<Effect> {
        let target = JoinTarget::Device(device_target("synthetic-host", &[row_address()]));
        let command = SessionCommand::JoinDirect { target, is_reopen };
        vec![Effect::Session(command)]
    }

    /// A window of its own on its way to the viewer, from the first device row.
    fn opening_window() -> State {
        let mut state = start_state();
        assert_eq!(key(&mut state, KeyCode::Char('o')), own_window(false));
        event(&mut state, SessionEvent::Preparing);
        event(&mut state, SessionEvent::Connecting);
        state
    }

    fn quit_card(state: &State) -> crate::tui::state::QuitCard {
        match &state.overlay {
            Some(Overlay::QuitSession(card)) => *card,
            other => panic!("no quit card: {other:?}"),
        }
    }

    const STOPPED: SessionEvent = SessionEvent::Stopped(ViewerOutcome::IntentionalDisconnect);

    #[test]
    fn a_window_of_its_own_is_handed_to_the_viewer_and_leaves_the_interface_free() {
        let mut state = opening_window();
        assert!(state.clock.is_hand_off);
        need_code(&mut state);
        type_text(&mut state, "abcd2345");
        assert_eq!(key(&mut state, KeyCode::Enter).len(), 1);
        event(&mut state, SessionEvent::Opened);
        assert!(event(&mut state, SessionEvent::HandedOff).is_empty());
        assert!(matches!(state.session, Session::Idle));
        assert_eq!(notice(&state), messages::HANDED_OFF);
        assert!(!state.should_quit && state.exit_error.is_none());
        assert_eq!(
            key(&mut state, KeyCode::Enter),
            vec![device_join("Synthetic host")]
        );
    }

    /// Nothing has shown which computer a silent row is, and a host that stands where a
    /// paired one stood must not be offered a new pairing from the list.
    #[test]
    fn a_computer_that_gave_no_answer_is_joined_by_neither_enter_nor_o() {
        let mut state = start_state();
        for saved in [Some([7; 16]), None] {
            state.silent = vec![SilentRow {
                selection: SelectionId::from_bytes([7; 32]),
                name: "Synthetic silent".into(),
                saved,
            }];
            select_nearby(&mut state, 7);
            for code in [KeyCode::Enter, KeyCode::Char('o')] {
                state.notice = None;
                assert!(key(&mut state, code).is_empty(), "{code:?}");
                assert_eq!(notice(&state), SilentRow::NOT_JOINABLE);
                assert!(matches!(state.session, Session::Idle));
            }
        }
    }

    #[test]
    fn a_nearby_computer_is_not_opened_in_its_own_window() {
        let mut state = start_state();
        state.nearby = vec![nearby(7, NearbyTrust::Unverified)];
        select_nearby(&mut state, 7);
        assert!(key(&mut state, KeyCode::Char('o')).is_empty());
        assert_eq!(notice(&state), NEARBY_FIRST);
        assert!(matches!(state.session, Session::Idle));
    }

    #[test]
    fn a_hand_off_that_beats_a_disconnect_or_a_quit_says_the_window_is_the_viewers() {
        let mut state = opening_window();
        assert_eq!(key(&mut state, KeyCode::Char('d')), disconnect_effect());
        event(&mut state, SessionEvent::HandedOff);
        assert!(matches!(state.session, Session::Idle));
        assert_eq!(notice(&state), ALREADY_HANDED_OFF);
        assert!(!state.should_quit);

        let mut state = opening_window();
        chord(&mut state, KeyCode::Char('d'), KeyModifiers::CONTROL);
        assert!(state.is_shutting_down() && state.overlay.is_none());
        event(&mut state, SessionEvent::HandedOff);
        assert!(state.should_quit);
        assert_eq!(state.exit_error, None);
    }

    #[test]
    fn an_unconfirmed_hand_off_gives_the_cli_advice_blocks_joins_and_fails_the_exit() {
        let advice = "Viewer ownership could not be confirmed. Check the existing viewer.";
        for is_closing in [false, true] {
            let mut state = opening_window();
            if is_closing {
                key(&mut state, KeyCode::Char('d'));
            }
            event(&mut state, SessionEvent::HandOffUnconfirmed(advice.into()));
            assert!(matches!(state.session, Session::Failed { .. }));
            assert_eq!(state.exit_error.as_deref(), Some(advice));
            let blocked = format!("{advice} {RESTART_FIRST}");
            assert_eq!(notice(&state), blocked);
            for join in [KeyCode::Enter, KeyCode::Char('o')] {
                assert!(key(&mut state, join).is_empty());
                assert_eq!(notice(&state), blocked);
            }
        }
    }

    #[test]
    fn quitting_a_connected_session_asks_first_and_cancel_is_the_default() {
        for quit in [KeyCode::Char('d'), KeyCode::Char('q')] {
            let mut state = connected();
            assert!(chord(&mut state, quit, KeyModifiers::CONTROL).is_empty());
            let card = quit_card(&state);
            assert_eq!(card.selected, crate::tui::state::QuitCard::CANCEL);
            assert!(card.can_keep);
            assert!(key(&mut state, KeyCode::Char('1')).is_empty());
            assert!(matches!(state.overlay, Some(Overlay::QuitSession(_))));
            assert!(key(&mut state, KeyCode::Enter).is_empty());
            assert_eq!(state.overlay, None);
            assert!(matches!(state.session, Session::Connected { .. }));
            assert!(!state.is_shutting_down() && !state.should_quit);
        }
        let mut state = connected();
        assert!(command(&mut state, "quit").is_empty());
        assert_eq!(
            quit_card(&state).selected,
            crate::tui::state::QuitCard::CANCEL
        );
        assert!(matches!(state.session, Session::Connected { .. }));
        assert!(!state.is_shutting_down() && !state.should_quit);
        // A session that is not showing a desktop yet has nothing to keep: it is closed.
        let mut state = connecting();
        let effects = chord(&mut state, KeyCode::Char('d'), KeyModifiers::CONTROL);
        assert_eq!(effects, vec![Effect::Session(SessionCommand::Shutdown)]);
        assert_eq!(state.overlay, None);
    }

    #[test]
    fn a_quit_question_cancels_an_open_question_by_name_and_never_runs_it() {
        let mut state = connected();
        assert!(command(&mut state, "host down").is_empty());
        assert!(matches!(state.overlay, Some(Overlay::Confirm(_))));
        assert!(chord(&mut state, KeyCode::Char('q'), KeyModifiers::CONTROL).is_empty());
        assert_eq!(
            quit_card(&state).selected,
            crate::tui::state::QuitCard::CANCEL
        );
        assert!(
            notice(&state).contains("\"host down\""),
            "{}",
            notice(&state)
        );
        assert!(key(&mut state, KeyCode::Enter).is_empty());
        assert!(state.overlay.is_none() && state.running.is_none());
        assert!(matches!(state.session, Session::Connected { .. }));
    }

    #[test]
    fn keeping_the_window_reopens_it_in_its_own_window_and_quits_once_the_viewer_has_it() {
        let mut state = connected();
        chord(&mut state, KeyCode::Char('d'), KeyModifiers::CONTROL);
        key(&mut state, KeyCode::Up);
        assert_eq!(key(&mut state, KeyCode::Enter), disconnect_effect());
        assert!(is_closing(&state) && !state.is_shutting_down());
        assert_eq!(notice(&state), KEEPING);
        assert_eq!(event(&mut state, STOPPED), own_window(true));
        assert!(
            matches!(&state.session, Session::Preparing { label } if label == "Synthetic host")
        );
        event(&mut state, SessionEvent::Connecting);
        event(&mut state, SessionEvent::Opened);
        assert!(!state.should_quit);
        event(&mut state, SessionEvent::HandedOff);
        assert!(state.should_quit);
        assert_eq!(state.exit_error, None);
    }

    #[test]
    fn a_host_started_while_the_window_reopens_is_stopped_before_the_interface_leaves() {
        use crate::tui::foreground::{End, ForegroundCommand, ForegroundEvent};
        let mut state = connected();
        chord(&mut state, KeyCode::Char('d'), KeyModifiers::CONTROL);
        key(&mut state, KeyCode::Up);
        key(&mut state, KeyCode::Enter);
        event(&mut state, STOPPED);
        state.foreground = crate::tui::state::Foreground::Hosting { run: 1 };
        let stop = Effect::Foreground(ForegroundCommand::Stop);
        assert!(event(&mut state, SessionEvent::HandedOff).contains(&stop));
        assert!(state.is_shutting_down() && !state.should_quit);
        let event = ForegroundEvent::Ended(Ok(End::Stopped));
        update(&mut state, Msg::ForegroundHost { run: 1, event });
        assert!(state.should_quit);
        assert_eq!(state.exit_error, None);
    }

    /// A live guest link or a guest-link host held while the window reopens must be stopped
    /// before hand-off quit exits the interface.
    #[test]
    fn a_guest_link_or_host_running_while_the_window_reopens_is_stopped_before_leaving() {
        use crate::tui::guest::{Job, Report, Step};
        const FLAGS: &str = "--page http://127.0.0.1:9 --splice ws://127.0.0.1:9 --plan plan.bin";
        for (holds_host, is_closed) in [(false, false), (true, false), (true, true)] {
            let mut state = connected();
            chord(&mut state, KeyCode::Char('d'), KeyModifiers::CONTROL);
            key(&mut state, KeyCode::Up);
            key(&mut state, KeyCode::Enter);
            event(&mut state, STOPPED);
            command(&mut state, &format!("host guest {FLAGS}"));
            update(
                &mut state,
                Msg::Guest(Report::Minted {
                    run: 1,
                    may: Default::default(),
                    holds_host,
                }),
            );
            if is_closed {
                update(
                    &mut state,
                    Msg::Guest(Report::Event {
                        run: 1,
                        step: Step::Closed { is_fault: false },
                        line: rdx_words::guest::closed_expired("ABCD"),
                    }),
                );
                assert!(!state.guest.is_live() && state.guest.has_work());
            }
            let effects = event(&mut state, SessionEvent::HandedOff);
            assert!(
                effects.contains(&Effect::Guest(Job::Stop)),
                "holds_host={holds_host} is_closed={is_closed}: {effects:?}"
            );
            assert!(state.is_shutting_down() && !state.should_quit);
            update(&mut state, Msg::Guest(Report::Stopped));
            assert!(state.should_quit);
            assert_eq!(state.exit_error, None);
        }
    }

    /// Shutdown waits for an in-flight auto-join viewer install even when the guest worker
    /// finishes stopping first.
    #[test]
    fn shutdown_waits_for_in_flight_listen_request_after_guest_stops() {
        use crate::tui::guest::{Job, Report};
        const FLAGS: &str = "--page http://127.0.0.1:9 --splice ws://127.0.0.1:9 --plan plan.bin";
        let mut state = start_state();
        command(&mut state, &format!("host guest {FLAGS}"));
        update(
            &mut state,
            Msg::Guest(Report::Minted {
                run: 1,
                may: Default::default(),
                holds_host: true,
            }),
        );
        state.listen_request = Some(7);
        let effects = update(&mut state, Msg::Terminate);
        assert!(effects.contains(&Effect::Guest(Job::Stop)), "{effects:?}");
        assert!(
            effects.contains(&Effect::Session(SessionCommand::Shutdown)),
            "{effects:?}"
        );
        assert!(state.is_shutting_down() && !state.should_quit);
        // Guest stops first, while the viewer install for listening is still in flight.
        update(&mut state, Msg::Guest(Report::Stopped));
        assert!(
            !state.should_quit,
            "must not quit before listen_request completes"
        );
        // Once the listener request answers, shutdown completes.
        update(
            &mut state,
            Msg::ListenWatch {
                run: 7,
                result: Err("Connection cancelled.".into()),
            },
        );
        assert!(state.should_quit);
    }

    #[test]
    fn a_reopen_that_fails_stays_in_the_interface_with_the_reason() {
        let mut state = connected();
        chord(&mut state, KeyCode::Char('d'), KeyModifiers::CONTROL);
        key(&mut state, KeyCode::Up);
        key(&mut state, KeyCode::Enter);
        event(&mut state, STOPPED);
        event(
            &mut state,
            SessionEvent::Failed("The host connection failed.".into()),
        );
        assert!(!state.should_quit);
        assert!(matches!(state.session, Session::Failed { .. }));
        assert_eq!(notice(&state), "The host connection failed.");
        // The quit that was waiting for the window is forgotten with it.
        assert_eq!(key(&mut state, KeyCode::Char('o')), own_window(false));
        event(&mut state, SessionEvent::HandedOff);
        assert!(!state.should_quit);
    }

    #[test]
    fn a_session_from_a_nearby_row_cannot_be_kept_and_the_card_says_so_by_doing_nothing() {
        let mut state = start_state();
        state.nearby = vec![nearby(7, NearbyTrust::Paired)];
        select_nearby(&mut state, 7);
        key(&mut state, KeyCode::Enter);
        event(&mut state, SessionEvent::Connecting);
        event(&mut state, SessionEvent::Connected);
        chord(&mut state, KeyCode::Char('d'), KeyModifiers::CONTROL);
        assert!(!quit_card(&state).can_keep);
        key(&mut state, KeyCode::Up);
        assert!(key(&mut state, KeyCode::Enter).is_empty());
        assert!(matches!(state.overlay, Some(Overlay::QuitSession(_))));
        assert!(matches!(state.session, Session::Connected { .. }));
    }

    #[test]
    fn the_quit_card_goes_when_the_session_ends_or_is_lost_under_it() {
        for ending in [ViewerOutcome::RemoteEnded, ViewerOutcome::ConnectionLost] {
            let mut state = connected();
            chord(&mut state, KeyCode::Char('d'), KeyModifiers::CONTROL);
            event(&mut state, SessionEvent::Ended(ending));
            assert_eq!(state.overlay, None, "{ending:?}");
        }
    }

    #[test]
    fn a_disconnect_while_the_session_closes_to_reopen_gives_the_reopen_up() {
        let keep: fn(&mut State) = |state| {
            chord(state, KeyCode::Char('d'), KeyModifiers::CONTROL);
            key(state, KeyCode::Up);
            key(state, KeyCode::Enter);
        };
        let detach: fn(&mut State) = |state| {
            close_to_reopen(state, false);
        };
        let ctrl_c = (KeyCode::Char('c'), KeyModifiers::CONTROL);
        let plain_d = (KeyCode::Char('d'), KeyModifiers::NONE);
        for (begin, (code, modifiers)) in [(keep, plain_d), (detach, ctrl_c)] {
            let mut state = connected();
            begin(&mut state);
            assert!(is_closing(&state) && state.reopen_after_close.is_some());
            assert!(chord(&mut state, code, modifiers).is_empty());
            assert_eq!(notice(&state), REOPEN_CANCELLED);
            assert!(event(&mut state, STOPPED).is_empty());
            assert!(matches!(state.session, Session::Idle));
            assert!(!state.should_quit);
            assert_eq!(notice(&state), DISCONNECTED);
        }
    }

    #[test]
    fn a_disconnect_while_the_window_reopens_gives_up_the_reopen_and_the_quit_that_waited() {
        let keep = |state: &mut State| {
            chord(state, KeyCode::Char('d'), KeyModifiers::CONTROL);
            key(state, KeyCode::Up);
            key(state, KeyCode::Enter);
            assert_eq!(event(state, STOPPED), own_window(true));
        };
        // Still preparing: the worker's cancelled step reports a start that failed.
        let mut state = connected();
        keep(&mut state);
        assert_eq!(key(&mut state, KeyCode::Char('d')), disconnect_effect());
        event(&mut state, SessionEvent::Failed(target::CANCELLED.into()));
        assert!(matches!(state.session, Session::Idle));
        assert_eq!(notice(&state), REOPEN_CANCELLED);
        assert!(!state.should_quit);

        // The viewer took the window before the cancel reached it: the interface stays, so
        // the person reads where the window went.
        let mut state = connected();
        keep(&mut state);
        event(&mut state, SessionEvent::Connecting);
        let effects = chord(&mut state, KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(effects, disconnect_effect());
        event(&mut state, SessionEvent::HandedOff);
        assert_eq!(notice(&state), ALREADY_HANDED_OFF);
        assert!(!state.should_quit);
    }

    #[test]
    fn a_quit_while_the_window_reopens_gives_the_reopen_up_and_closes_it() {
        let mut state = connected();
        chord(&mut state, KeyCode::Char('d'), KeyModifiers::CONTROL);
        key(&mut state, KeyCode::Up);
        key(&mut state, KeyCode::Enter);
        // Still closing the managed session: the reopen must not start after this.
        let effects = update(&mut state, Msg::Terminate);
        assert_eq!(effects, vec![Effect::Session(SessionCommand::Shutdown)]);
        assert!(event(&mut state, STOPPED).is_empty());
        assert!(state.should_quit);
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-app-catalog")
    ))]
    #[test]
    fn detach_reopens_the_connected_session_and_asks_a_busy_host_once_more() {
        let mut state = connected();
        assert_eq!(command(&mut state, "detach"), disconnect_effect());
        assert_eq!(notice(&state), DETACHING);
        assert_eq!(event(&mut state, STOPPED), own_window(true));
        event(&mut state, SessionEvent::Connecting);
        let busy = || SessionEvent::Busy("This host is already in use.".into());
        assert_eq!(event(&mut state, busy()), own_window(true));
        assert_eq!(notice(&state), REOPEN_BUSY);
        event(&mut state, SessionEvent::Connecting);
        assert!(event(&mut state, busy()).is_empty());
        assert!(matches!(state.session, Session::Failed { .. }));
        assert_eq!(notice(&state), "This host is already in use.");
        assert!(!state.should_quit);

        // An occupied host is not asked again for a window that replaces nothing.
        let mut state = opening_window();
        assert!(event(&mut state, busy()).is_empty());
        assert!(matches!(state.session, Session::Failed { .. }));
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-app-catalog")
    ))]
    #[test]
    fn detach_needs_a_connected_session_that_can_be_opened_again() {
        let mut state = connecting();
        assert!(command(&mut state, "detach").is_empty());
        assert_eq!(notice(&state), DETACH_NOT_CONNECTED);
        assert!(matches!(state.session, Session::Connecting { .. }));

        let mut state = start_state();
        state.nearby = vec![nearby(7, NearbyTrust::Paired)];
        select_nearby(&mut state, 7);
        key(&mut state, KeyCode::Enter);
        event(&mut state, SessionEvent::Connecting);
        event(&mut state, SessionEvent::Connected);
        assert!(command(&mut state, "detach").is_empty());
        assert_eq!(notice(&state), DETACH_NEARBY);
        assert!(matches!(state.session, Session::Connected { .. }));
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-app-catalog")
    ))]
    #[test]
    fn a_typed_target_is_opened_as_rdx_join_would_without_a_listed_pairings_instance() {
        let direct = |target| {
            let is_reopen = false;
            vec![Effect::Session(SessionCommand::JoinDirect {
                target,
                is_reopen,
            })]
        };
        let mut state = start_state();
        // Even a listed pairing at the address is not used: `rdx join` asks the viewer instead.
        state.devices.items = vec![saved_lan(Some(reachable()))];
        let typed = lan_route().ip().to_string();
        assert_eq!(
            command(&mut state, &format!("open {typed}")),
            direct(JoinTarget::TypedLan(lan_route()))
        );
        let mut state = start_state();
        assert_eq!(
            command(&mut state, "open synthetic-host"),
            direct(JoinTarget::Typed("synthetic-host".into()))
        );
        let mut state = start_state();
        assert!(command(&mut state, "open").is_empty());
        assert_eq!(notice(&state), "Usage: /open <target> [--display n]");
    }

    /// `/open <target> --display` asks the worker for a window of its own on that display.
    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-app-catalog")
    ))]
    #[test]
    fn a_window_of_its_own_asks_for_the_display_named() {
        let typed = || JoinTarget::Typed("synthetic-host".into());
        for (input, display) in [
            ("open synthetic-host --display 3", 3),
            ("open --display 2 synthetic-host", 2),
        ] {
            let mut state = start_state();
            let target = typed();
            let asked = SessionCommand::JoinDirectOn {
                target,
                display: Some(display),
                app: None,
            };
            assert_eq!(command(&mut state, input), vec![Effect::Session(asked)]);
            assert!(
                matches!(state.session, Session::Preparing { .. }),
                "{input}"
            );
        }
    }

    /// `/stream <target> <bundle id>` asks the host for its list, then asks the worker for a
    /// window of its own in the RDX app that shows that application alone.
    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-app-catalog")
    ))]
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[test]
    fn a_stream_asks_for_a_window_of_the_app_alone_in_the_rdx_app() {
        let mut state = start_state();
        let asked = SessionCommand::JoinDirectOn {
            target: JoinTarget::Typed("synthetic-host".into()),
            display: None,
            app: Some("com.apple.TextEdit".into()),
        };
        let effects = command(&mut state, "stream synthetic-host com.apple.TextEdit");
        let question = Effect::ListApps {
            seq: 1,
            value: "synthetic-host".into(),
        };
        assert_eq!(effects, vec![question]);
        let listing = Some(rdx_session::AppsAnswer::Unsupported);
        let effects = update(
            &mut state,
            Msg::StreamApps {
                seq: 1,
                result: Ok(listing),
            },
        );
        assert_eq!(effects, vec![Effect::Session(asked)]);
        assert!(matches!(state.session, Session::Preparing { .. }));
    }

    /// `s` on a row does what `/stream <that row>` does with no application: the host is asked
    /// for its list, by the address a device is listed with and by the address a saved pairing is joined at.
    #[cfg(any(
        target_os = "macos",
        all(target_os = "windows", feature = "windows-app-catalog")
    ))]
    #[test]
    fn s_asks_the_selected_row_for_its_applications() {
        use crate::devices::{Pairing, Relationship, Status};
        let mut state = start_state();
        select_device(&mut state, "Synthetic host");
        let asked = Effect::ListApps {
            seq: 1,
            value: row_address().ip().to_string(),
        };
        assert_eq!(key(&mut state, KeyCode::Char('s')), vec![asked]);

        let mut state = start_state();
        state.tab = Tab::Pairings;
        state.pairings.items = vec![PairingRow::from_pairing(&Pairing {
            id: "a1b2c3d4e5f6".into(),
            relationship: Relationship::JoinableHost,
            status: Status::Paired,
            address: Some(lan_route().to_string()),
            name: None,
            name_kind: None,
            reported_name: None,
            handle: Some([7; 16]),
        })];
        let asked = Effect::ListApps {
            seq: 1,
            value: lan_route().ip().to_string(),
        };
        assert_eq!(key(&mut state, KeyCode::Char('s')), vec![asked]);
    }

    /// Where `/stream` has nothing to ask, `s` says why as `o` does and asks no host.
    #[cfg(any(
        target_os = "macos",
        all(target_os = "windows", feature = "windows-app-catalog")
    ))]
    #[test]
    fn s_without_a_streamable_row_says_why_and_asks_no_host() {
        let mut state = start_state();
        select_device(&mut state, "Synthetic offline");
        assert!(key(&mut state, KeyCode::Char('s')).is_empty());
        assert_eq!(notice(&state), OFFLINE);

        let (mut state, _) = init(Instant::now(), Size::new(80, 24));
        state.is_join_available = true;
        assert!(key(&mut state, KeyCode::Char('s')).is_empty());
        assert_eq!(notice(&state), "No device selected.");
        state.tab = Tab::Pairings;
        assert!(key(&mut state, KeyCode::Char('s')).is_empty());
        assert_eq!(notice(&state), "No pairing selected.");
    }

    /// `U` on a row does what `/update <that row>` does: it asks first in a card that names
    /// the computer by the address the row is listed at, and a row that cannot be reached is
    /// refused in the words `o` uses, with nothing asked.
    #[test]
    fn u_asks_before_updating_the_selected_row_and_refuses_one_that_cannot_be_reached() {
        let mut state = start_state();
        select_device(&mut state, "Synthetic host");
        assert!(key(&mut state, KeyCode::Char('U')).is_empty());
        let address = row_address().ip().to_string();
        let Some(crate::tui::state::Overlay::Confirm(card)) = &state.overlay else {
            panic!("no card: {:?}", state.overlay);
        };
        assert_eq!(card.argv, ["update", address.as_str()]);
        assert_eq!(card.detail.as_deref(), Some(address.as_str()));
        assert_eq!(card.title, rdx_words::update::CONFIRM_TITLE);
        assert!(state.running.is_none());

        let mut state = start_state();
        select_device(&mut state, "Synthetic offline");
        assert!(key(&mut state, KeyCode::Char('U')).is_empty());
        assert_eq!(notice(&state), OFFLINE);
        assert_eq!(state.overlay, None);
    }

    /// Linux has no RDX app: `s` gives `/stream`'s refusal, whatever is selected, and asks nothing.
    #[cfg(target_os = "linux")]
    #[test]
    fn s_on_linux_is_refused_with_the_stream_words() {
        let mut state = start_state();
        select_device(&mut state, "Synthetic host");
        assert!(key(&mut state, KeyCode::Char('s')).is_empty());
        assert_eq!(notice(&state), rdx_words::stream::MACOS_OR_WINDOWS_ONLY);
    }

    #[test]
    fn o_on_a_saved_pairing_opens_its_address_only_for_a_host_this_computer_joins() {
        use crate::devices::{Pairing, Relationship, Status};
        const ID: &str = "a1b2c3d4e5f6";
        const HANDLE: [u8; 16] = [7; 16];
        let row = |relationship, status, address: Option<String>, handle| {
            PairingRow::from_pairing(&Pairing {
                id: ID.into(),
                relationship,
                status,
                address,
                name: None,
                name_kind: None,
                reported_name: None,
                handle,
            })
        };
        let address = Some(lan_route().to_string());
        let host = Relationship::JoinableHost;
        let cases = [
            (
                row(host, Status::Paired, address.clone(), Some(HANDLE)),
                None,
            ),
            (
                row(host, Status::Paired, address.clone(), None),
                Some(PAIRING_NO_HANDLE),
            ),
            (
                row(host, Status::Pending, address.clone(), Some(HANDLE)),
                Some(LAN_PENDING),
            ),
            (
                row(host, Status::Paired, None, Some(HANDLE)),
                Some(PAIRING_NO_ADDRESS),
            ),
            (
                row(host, Status::Forgotten, address.clone(), Some(HANDLE)),
                Some(PAIRING_FORGOTTEN),
            ),
            (
                row(
                    Relationship::ControlsThisComputer,
                    Status::Paired,
                    address,
                    Some(HANDLE),
                ),
                Some(NOT_A_HOST),
            ),
        ];
        for (pairing, refusal) in cases {
            let mut state = start_state();
            state.tab = Tab::Pairings;
            state.pairings.items = vec![pairing];
            let effects = key(&mut state, KeyCode::Char('o'));
            match refusal {
                Some(text) => {
                    assert!(effects.is_empty());
                    assert_eq!(notice(&state), text);
                }
                None => assert_eq!(
                    effects,
                    vec![Effect::Session(SessionCommand::JoinDirect {
                        target: JoinTarget::SavedHost {
                            route: lan_route(),
                            handle: HANDLE,
                            id: ID.into(),
                        },
                        is_reopen: false,
                    })]
                ),
            }
        }
    }

    #[test]
    fn a_device_join_walks_from_preparing_to_connected_and_ends_with_the_host() {
        let mut state = start_state();
        let effects = key(&mut state, KeyCode::Enter);
        assert_eq!(effects, vec![device_join("Synthetic host")]);
        assert!(
            matches!(&state.session, Session::Preparing { label } if label == "Synthetic host")
        );
        event(&mut state, SessionEvent::Preparing);
        event(&mut state, SessionEvent::Connecting);
        assert!(matches!(state.session, Session::Connecting { .. }));
        need_code(&mut state);
        assert_eq!(state.overlay, Some(Overlay::Code));
        type_text(&mut state, "abcd2345");
        let effects = key(&mut state, KeyCode::Enter);
        let code = PairingCode::parse(b"ABCD2345").unwrap();
        assert_eq!(
            effects,
            vec![Effect::Session(SessionCommand::SupplyCode(SecretCode(
                code
            )))]
        );
        assert_eq!(state.overlay, None);
        assert!(matches!(state.session, Session::Connecting { .. }));
        event(&mut state, SessionEvent::Opened);
        event(&mut state, SessionEvent::Connected);
        assert!(matches!(state.session, Session::Connected { .. }));
        assert_eq!(notice(&state), messages::DESKTOP_DISPLAYED);
        let effects = event(&mut state, SessionEvent::Ended(ViewerOutcome::RemoteEnded));
        assert_eq!(effects, disconnect_effect());
        assert!(is_closing(&state));
        assert_eq!(notice(&state), messages::HOST_ENDED);
        event(
            &mut state,
            SessionEvent::Stopped(ViewerOutcome::RemoteEnded),
        );
        assert!(matches!(state.session, Session::Idle));
        assert!(!state.should_quit);
    }

    #[test]
    fn a_lost_connection_retries_three_times_then_stops() {
        let mut state = connected();
        let lost = SessionEvent::Ended(ViewerOutcome::ConnectionLost);
        assert!(event(&mut state, lost.clone()).is_empty());
        assert!(matches!(
            state.session,
            Session::Recovering { retries: 0, .. }
        ));
        assert_eq!(notice(&state), messages::reconnecting(true));
        for attempt in 1..=3 {
            assert!(advance(&mut state, Duration::from_millis(500)).is_empty());
            let effects = advance(&mut state, Duration::from_secs(1));
            assert_eq!(effects, vec![Effect::Session(SessionCommand::Retry)]);
            assert!(
                matches!(state.session, Session::Recovering { retries, .. } if retries == attempt)
            );
            let effects = event(&mut state, lost.clone());
            assert_eq!(effects.is_empty(), attempt < 3);
        }
        assert!(is_closing(&state));
        assert_eq!(notice(&state), messages::recovery_failed(true));
    }

    #[test]
    fn a_restored_connection_resets_the_retries() {
        let mut state = connected();
        event(
            &mut state,
            SessionEvent::Ended(ViewerOutcome::ConnectionLost),
        );
        advance(&mut state, Duration::from_secs(2));
        event(&mut state, SessionEvent::Connected);
        assert!(matches!(state.session, Session::Connected { .. }));
        assert_eq!(notice(&state), messages::CONNECTION_RESTORED);
        assert_eq!(state.clock.retries, 0);
        event(
            &mut state,
            SessionEvent::Ended(ViewerOutcome::ConnectionLost),
        );
        assert!(matches!(
            state.session,
            Session::Recovering { retries: 0, .. }
        ));
    }

    #[test]
    fn recovery_stops_when_its_window_passes() {
        let mut state = connected();
        event(
            &mut state,
            SessionEvent::Ended(ViewerOutcome::ConnectionLost),
        );
        advance(&mut state, Duration::from_secs(1));
        event(
            &mut state,
            SessionEvent::Ended(ViewerOutcome::ConnectionLost),
        );
        let effects = advance(&mut state, policy::RECOVERY_WINDOW);
        assert_eq!(effects, disconnect_effect());
        assert!(is_closing(&state));
        assert_eq!(notice(&state), messages::recovery_failed(true));
    }

    #[test]
    fn a_loss_before_the_desktop_showed_is_worded_as_not_opening() {
        let mut state = connecting();
        event(
            &mut state,
            SessionEvent::Ended(ViewerOutcome::ConnectionLost),
        );
        assert_eq!(notice(&state), messages::reconnecting(false));
    }

    #[test]
    fn final_outcomes_close_the_session_and_say_why() {
        let cases = [
            (ViewerOutcome::RemoteEnded, messages::HOST_ENDED, true),
            (ViewerOutcome::Fatal, messages::CONNECTION_FAILED, true),
            (ViewerOutcome::IntentionalDisconnect, DISCONNECTED, false),
        ];
        for (outcome, text, asks_to_stop) in cases {
            let mut state = connected();
            let effects = event(&mut state, SessionEvent::Ended(outcome));
            assert_eq!(
                effects,
                if asks_to_stop {
                    disconnect_effect()
                } else {
                    vec![]
                }
            );
            assert!(is_closing(&state), "{outcome:?}");
            assert_eq!(notice(&state), text);
            event(&mut state, SessionEvent::Stopped(outcome));
            assert!(matches!(state.session, Session::Idle), "{outcome:?}");
        }
    }

    #[test]
    fn unconfirmed_cleanup_blocks_every_later_join_and_fails_the_exit() {
        for uncertain in [
            SessionEvent::Ended(ViewerOutcome::CleanupUncertain),
            SessionEvent::Stopped(ViewerOutcome::CleanupUncertain),
        ] {
            let mut state = connected();
            assert!(event(&mut state, uncertain).is_empty());
            assert!(matches!(state.session, Session::Failed { .. }));
            assert!(state.exit_error.as_deref().unwrap().contains("unconfirmed"));
            assert!(key(&mut state, KeyCode::Enter).is_empty());
            assert!(notice(&state).contains("Restart rdx tui"));
            assert!(command(&mut state, "join synthetic-two").is_empty());
            assert!(matches!(state.session, Session::Failed { .. }));
        }
    }

    #[test]
    fn a_viewer_that_never_confirms_its_stop_is_reported_as_unconfirmed() {
        let mut state = connected();
        event(&mut state, SessionEvent::Ended(ViewerOutcome::RemoteEnded));
        assert!(advance(&mut state, policy::DRAIN_DEADLINE - Duration::from_secs(1)).is_empty());
        assert!(is_closing(&state));
        advance(&mut state, policy::DRAIN_DEADLINE);
        assert!(state.is_cleanup_uncertain);
        assert!(!state.should_quit);
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-app-catalog")
    ))]
    #[test]
    fn only_one_session_runs_at_a_time() {
        let mut state = connecting();
        assert!(key(&mut state, KeyCode::Enter).is_empty());
        assert_eq!(notice(&state), ALREADY_ACTIVE);
        assert!(command(&mut state, "join synthetic-two").is_empty());
        assert_eq!(notice(&state), ALREADY_ACTIVE);
        assert!(
            matches!(&state.session, Session::Connecting { label } if label == "Synthetic host")
        );
    }

    /// A device is joined by its node and addresses, which the worker checks first as `/join`
    /// does, whether or not the list's check observed a host there. An offline one is not, and
    /// neither is one with no address that Tailscale gives out.
    #[test]
    fn a_device_is_checked_before_its_join_and_never_joined_offline_or_without_an_address() {
        let mut state = start_state();
        select_device(&mut state, "Synthetic offline");
        assert!(key(&mut state, KeyCode::Enter).is_empty());
        assert_eq!(notice(&state), OFFLINE);
        select_device(&mut state, "Synthetic busy");
        let effects = key(&mut state, KeyCode::Enter);
        assert_eq!(effects, vec![device_join("Synthetic busy")]);
        let mut state = start_state();
        select_device(&mut state, "Synthetic bare");
        let effects = key(&mut state, KeyCode::Enter);
        assert_eq!(effects, vec![device_join("Synthetic bare")]);

        let mut state = start_state();
        state.devices.items[0].addresses = vec!["192.0.2.1".into()];
        assert!(key(&mut state, KeyCode::Enter).is_empty());
        assert_eq!(notice(&state), NOT_ANSWERED);
        assert!(matches!(state.session, Session::Idle));
    }

    /// The list's check gives up on a device whose IPv4 address refuses, so its row may read
    /// "no reply" while a host serves at its IPv6 address. Joining that row, managed or in a
    /// window of its own, sends the worker every address and the node, for the check before
    /// a join to find it there.
    #[test]
    fn a_row_with_no_reply_is_joined_at_every_address_of_its_device() {
        let ipv6 = Ipv6Addr::new(0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 1);
        let addresses = [row_address(), SocketAddr::new(ipv6.into(), 49379)];
        let target = JoinTarget::Device(device_target("synthetic-host", &addresses));
        for (open, command) in [
            (KeyCode::Enter, SessionCommand::Join(target.clone())),
            (
                KeyCode::Char('o'),
                SessionCommand::JoinDirect {
                    target: target.clone(),
                    is_reopen: false,
                },
            ),
        ] {
            let mut state = start_state();
            let row = &mut state.devices.items[0];
            (row.status, row.observation) = (StatusKind::NotResponding, None);
            row.is_answered = false;
            row.addresses = addresses.iter().map(|a| a.ip().to_string()).collect();
            // Its host gave no reply, so the row is listed under Not responding.
            let id = crate::tui::state::EntryKey::Device(row.id.clone());
            let at = crate::tui::sections::Sections::of(&state).position(&id);
            crate::tui::sections::select(&mut state, at.unwrap());
            assert_eq!(key(&mut state, open), vec![Effect::Session(command)]);
        }
    }

    #[test]
    fn every_status_but_offline_is_checked_before_a_join_whether_the_list_saw_a_host_or_not() {
        for status in [
            StatusKind::Available,
            StatusKind::InUse,
            StatusKind::NeedsPermission,
            StatusKind::NotResponding,
            StatusKind::NotAllowed,
            StatusKind::Unknown,
        ] {
            for seen in [Some(1), None] {
                let mut state = start_state();
                state.devices.items = vec![device("Synthetic host", status, seen)];
                let effects = key(&mut state, KeyCode::Enter);
                assert_eq!(effects, vec![device_join("Synthetic host")], "{status:?}");
            }
        }
    }

    fn instance() -> rdx_control::HostInstance {
        "c".repeat(64).parse().unwrap()
    }

    fn lan_route() -> SocketAddr {
        SocketAddr::new(Ipv4Addr::new(10, 0, 0, 9).into(), 49379)
    }

    /// A paired LAN row as the saved-pairing check leaves it.
    fn saved_lan(check: Option<LanCheck>) -> DeviceRow {
        let mut row = device("Synthetic saved", StatusKind::Available, None);
        row.source = SourceKind::PairedLan;
        row.addresses = vec![lan_route().ip().to_string()];
        row.lan = check;
        row
    }

    fn reachable() -> LanCheck {
        LanCheck::Reachable {
            handle: [9; 16],
            route: lan_route(),
            instance: instance(),
        }
    }

    fn saved_lan_join() -> Effect {
        Effect::Session(SessionCommand::Join(JoinTarget::SavedLan {
            route: lan_route(),
            handle: [9; 16],
            instance: instance(),
        }))
    }

    #[test]
    fn a_paired_lan_computer_that_answered_is_joined_from_its_saved_pairing() {
        let mut state = start_state();
        state.devices.items = vec![saved_lan(Some(reachable()))];
        assert_eq!(key(&mut state, KeyCode::Enter), vec![saved_lan_join()]);
        assert!(
            matches!(&state.session, Session::Preparing { label } if label == "Synthetic saved")
        );
    }

    #[test]
    fn a_session_with_a_named_pairing_is_labelled_with_the_name_and_not_the_address() {
        use crate::devices::{Pairing, Relationship, Status};
        let named = PairingRow::from_pairing(&Pairing {
            id: "a1b2c3d4e5f6".into(),
            relationship: Relationship::JoinableHost,
            status: Status::Paired,
            address: Some(lan_route().to_string()),
            name: Some("Studio".into()),
            name_kind: None,
            reported_name: None,
            handle: Some([7; 16]),
        });
        let is_labelled = |state: &State| matches!(&state.session, Session::Preparing { label } if label == "Studio");
        // Enter on the Paired LAN row of the Devices tab, which the list knows by its address.
        let mut state = start_state();
        state.pairings.items = vec![named.clone()];
        let mut listed = saved_lan(Some(reachable()));
        listed.name = lan_route().ip().to_string();
        state.devices.items = vec![listed];
        assert_eq!(key(&mut state, KeyCode::Enter), vec![saved_lan_join()]);
        assert!(is_labelled(&state), "{:?}", state.session);
        // `o` on the pairing itself.
        let mut state = start_state();
        state.tab = Tab::Pairings;
        state.pairings.items = vec![named];
        assert_eq!(key(&mut state, KeyCode::Char('o')).len(), 1);
        assert!(is_labelled(&state), "{:?}", state.session);
    }

    #[test]
    fn a_paired_lan_computer_that_did_not_answer_says_why_and_joins_nothing() {
        let cases = [
            (Some(LanCheck::Unreachable), LAN_UNREACHABLE),
            (Some(LanCheck::Pending), LAN_PENDING),
            (Some(LanCheck::Unavailable), LAN_UNAVAILABLE),
            (None, LAN_REMEMBERED),
        ];
        for (check, expected) in cases {
            let mut state = start_state();
            state.devices.items = vec![saved_lan(check)];
            assert!(key(&mut state, KeyCode::Enter).is_empty());
            assert_eq!(notice(&state), expected);
            assert!(matches!(state.session, Session::Idle));
        }
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-app-catalog")
    ))]
    #[test]
    fn a_typed_address_joins_a_listed_paired_computer_without_asking_the_address() {
        let mut state = start_state();
        state.devices.items = vec![saved_lan(Some(reachable()))];
        let typed = lan_route().ip().to_string();
        assert_eq!(
            command(&mut state, &format!("join {typed}")),
            vec![saved_lan_join()]
        );
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-app-catalog")
    ))]
    fn typed_lan_join(route: SocketAddr) -> Vec<Effect> {
        vec![Effect::Session(SessionCommand::Join(JoinTarget::TypedLan(
            route,
        )))]
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-app-catalog")
    ))]
    #[test]
    fn a_typed_address_prefers_the_verified_pairing_and_otherwise_asks_the_address() {
        let typed = lan_route().ip().to_string();
        let mut history = saved_lan(None);
        history.id = "paired:history".into();
        let mut state = start_state();
        state.devices.items = vec![history.clone(), saved_lan(Some(reachable()))];
        assert_eq!(
            command(&mut state, &format!("join {typed}")),
            vec![saved_lan_join()]
        );

        // Remembered history and a pairing that did not answer say nothing about who is at the
        // address now.
        for unverified in [history, saved_lan(Some(LanCheck::Unreachable))] {
            let mut state = start_state();
            state.devices.items = vec![unverified];
            assert_eq!(
                command(&mut state, &format!("join {typed}")),
                typed_lan_join(lan_route())
            );
        }
    }

    #[test]
    fn a_worker_failure_closes_an_open_session_before_the_interface_leaves() {
        let mut state = start_state();
        key(&mut state, KeyCode::Enter);
        event(&mut state, SessionEvent::Connecting);
        event(&mut state, SessionEvent::Connected);
        let effects = update(&mut state, Msg::WorkerFailed("synthetic".into()));
        assert_eq!(effects, vec![Effect::Session(SessionCommand::Shutdown)]);
        assert!(state.is_shutting_down() && !state.should_quit);
        assert_eq!(state.failure.as_deref(), Some("synthetic"));
        event(
            &mut state,
            SessionEvent::Stopped(ViewerOutcome::IntentionalDisconnect),
        );
        assert!(state.should_quit);
        assert_eq!(state.failure.as_deref(), Some("synthetic"));
    }

    #[test]
    fn a_worker_failure_with_no_session_leaves_at_once() {
        let mut state = start_state();
        assert!(update(&mut state, Msg::WorkerFailed("synthetic".into())).is_empty());
        assert!(state.should_quit);
        assert_eq!(state.failure.as_deref(), Some("synthetic"));
    }

    #[test]
    fn a_nearby_computer_is_opened_through_the_owners_own_row() {
        for trust in [NearbyTrust::Paired, NearbyTrust::Unverified] {
            let mut state = start_state();
            state.nearby = vec![nearby(7, trust)];
            select_nearby(&mut state, 7);
            let effects = key(&mut state, KeyCode::Enter);
            assert_eq!(
                effects,
                vec![Effect::Session(SessionCommand::Join(JoinTarget::Observed(
                    SelectionId::from_bytes([7; 32])
                )))]
            );
            assert!(
                matches!(&state.session, Session::Preparing { label } if label == "Synthetic nearby 7")
            );
        }
    }

    #[test]
    fn pairings_are_not_hosts_to_join_by_themselves() {
        let mut state = start_state();
        state.tab = Tab::Pairings;
        assert!(key(&mut state, KeyCode::Enter).is_empty());
        assert_eq!(notice(&state), PAIRINGS_TAB);
        assert!(matches!(state.session, Session::Idle));
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-app-catalog")
    ))]
    #[test]
    fn a_typed_tailscale_target_is_passed_on_for_a_status_check_and_labelled_cleanly() {
        let mut state = start_state();
        let effects = command(&mut state, "join synthetic-host");
        assert_eq!(effects, vec![typed_join("synthetic-host")]);
        assert!(
            matches!(&state.session, Session::Preparing { label } if label == "synthetic-host")
        );
        let mut state = start_state();
        assert!(command(&mut state, "join").is_empty());
        assert!(notice(&state).starts_with("Usage: /join"));
        assert!(matches!(state.session, Session::Idle));
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-app-catalog")
    ))]
    #[test]
    fn a_typed_private_lan_address_that_is_not_paired_is_opened_by_its_address() {
        let address = Ipv4Addr::new(10, 1, 2, 3);
        let route = SocketAddr::new(address.into(), 49379);
        for typed in [address.to_string(), format!("{address}:49379")] {
            let mut state = start_state();
            state.devices.items = vec![saved_lan(Some(reachable()))];
            assert_eq!(
                command(&mut state, &format!("join {typed}")),
                typed_lan_join(route)
            );
            assert!(
                matches!(&state.session, Session::Preparing { label } if *label == address.to_string())
            );
        }
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-app-catalog")
    ))]
    #[test]
    fn the_id_of_a_saved_host_is_joined_and_opened_as_its_address_would_be() {
        use crate::devices::{Pairing, Relationship, Status};
        const ID: &str = "0f0f0f0f0f0f";
        let saved = |relationship, status| {
            PairingRow::from_pairing(&Pairing {
                id: ID.into(),
                relationship,
                status,
                address: Some(lan_route().to_string()),
                name: None,
                name_kind: None,
                reported_name: None,
                handle: Some([7; 16]),
            })
        };
        let host = Relationship::JoinableHost;
        let with = |row| {
            let mut state = start_state();
            state.pairings.items = vec![row];
            state
        };

        let pinned = JoinTarget::SavedHost {
            route: lan_route(),
            handle: [7; 16],
            id: ID.into(),
        };
        let mut state = with(saved(host, Status::Paired));
        assert_eq!(
            command(&mut state, &format!("join {ID}")),
            vec![Effect::Session(SessionCommand::Join(pinned.clone()))]
        );
        assert!(
            matches!(&state.session, Session::Preparing { label } if *label == lan_route().ip().to_string())
        );
        let mut state = with(saved(host, Status::Paired));
        let opened = SessionCommand::JoinDirect {
            target: pinned.clone(),
            is_reopen: false,
        };
        let upper = ID.to_ascii_uppercase();
        assert_eq!(
            command(&mut state, &format!("open {upper}")),
            vec![Effect::Session(opened)]
        );

        // The address is a hint that goes stale: a listed paired computer that answers there
        // is not the pairing the id names, and the join is not made as that one.
        let mut state = with(saved(host, Status::Paired));
        state.devices.items = vec![saved_lan(Some(reachable()))];
        assert_eq!(
            command(&mut state, &format!("join {ID}")),
            vec![Effect::Session(SessionCommand::Join(pinned))]
        );

        // What the CLI refuses it refuses in the CLI's words, and joins nothing.
        let refused = [
            (saved(host, Status::Forgotten), "forgotten"),
            (saved(host, Status::Pending), "not finished"),
            (
                saved(Relationship::ControlsThisComputer, Status::Paired),
                "controls this",
            ),
        ];
        for (row, said) in refused {
            let mut state = with(row);
            assert!(command(&mut state, &format!("join {ID}")).is_empty());
            assert!(notice(&state).contains(said), "{}", notice(&state));
            assert!(matches!(state.session, Session::Idle));
        }

        // Text that is not the id of a saved pairing is a Tailscale name as it was.
        let mut state = with(saved(host, Status::Paired));
        assert_eq!(
            command(&mut state, "join 123456789abc"),
            vec![typed_join("123456789abc")]
        );
    }

    #[test]
    fn a_wrong_code_says_so_and_asks_again_however_long_the_codes_took_to_type() {
        let mut state = connecting();
        for _ in 0..4 {
            need_code(&mut state);
            // Longer than the recovery window a lost connection gets.
            advance(&mut state, policy::RECOVERY_WINDOW + Duration::from_secs(5));
            type_text(&mut state, "abcd2345");
            assert_eq!(key(&mut state, KeyCode::Enter).len(), 1);
            assert!(event(&mut state, SessionEvent::PairingFailed).is_empty());
            assert_eq!(notice(&state), messages::PAIRING_FAILED);
            assert!(matches!(state.session, Session::Recovering { .. }));
            let effects = advance(&mut state, policy::RETRY_DELAY);
            assert_eq!(effects, vec![Effect::Session(SessionCommand::Retry)]);
        }
        need_code(&mut state);
        assert_eq!(state.overlay, Some(Overlay::Code));
        assert!(matches!(state.session, Session::NeedCode { .. }));
        // Neither the wrong codes nor the time the right one took to type use up the recovery
        // a connection lost after it gets.
        advance(&mut state, policy::RECOVERY_WINDOW + Duration::from_secs(5));
        type_text(&mut state, "abcd2345");
        key(&mut state, KeyCode::Enter);
        let lost = SessionEvent::Ended(ViewerOutcome::ConnectionLost);
        for _ in 0..policy::MAX_RETRIES {
            assert!(event(&mut state, lost.clone()).is_empty());
            assert!(matches!(state.session, Session::Recovering { .. }));
            let effects = advance(&mut state, policy::RETRY_DELAY);
            assert_eq!(effects, vec![Effect::Session(SessionCommand::Retry)]);
        }
        assert_eq!(event(&mut state, lost), disconnect_effect());
        assert_eq!(notice(&state), messages::recovery_failed(false));
    }

    #[test]
    fn a_host_that_stops_answering_after_each_code_ends_the_attempt_when_its_window_passes() {
        let mut state = connecting();
        need_code(&mut state);
        type_text(&mut state, "abcd2345");
        key(&mut state, KeyCode::Enter);
        let lost = SessionEvent::Ended(ViewerOutcome::ConnectionLost);
        assert!(event(&mut state, lost.clone()).is_empty());
        let effects = advance(&mut state, policy::RETRY_DELAY);
        assert_eq!(effects, vec![Effect::Session(SessionCommand::Retry)]);
        need_code(&mut state);
        advance(&mut state, policy::RECOVERY_WINDOW);
        type_text(&mut state, "abcd2345");
        key(&mut state, KeyCode::Enter);
        assert!(event(&mut state, lost).is_empty());
        let effects = advance(&mut state, policy::RETRY_DELAY);
        assert_eq!(effects, disconnect_effect());
        assert_eq!(notice(&state), messages::recovery_failed(false));
    }

    #[test]
    fn hostile_device_names_never_reach_the_session_label() {
        let mut state = start_state();
        state.devices.items = vec![device(
            "Bad\u{1b}[31m\u{202e}name",
            StatusKind::Available,
            Some(1),
        )];
        key(&mut state, KeyCode::Enter);
        let label = state.session.label().unwrap();
        assert_eq!(label, "Bad[31mname");
    }

    #[test]
    fn a_build_that_cannot_join_says_so_everywhere() {
        let mut state = start_state();
        state.is_join_available = false;
        assert!(key(&mut state, KeyCode::Enter).is_empty());
        assert_eq!(notice(&state), NOT_AVAILABLE);
        assert!(matches!(state.session, Session::Idle));
    }

    #[test]
    fn a_failed_start_shows_the_reason_and_allows_another_join() {
        let mut state = start_state();
        key(&mut state, KeyCode::Enter);
        event(
            &mut state,
            SessionEvent::Failed("Tailscale isn't available.".into()),
        );
        assert!(
            matches!(&state.session, Session::Failed { message } if message.contains("Tailscale"))
        );
        assert_eq!(notice(&state), "Tailscale isn't available.");
        assert_eq!(
            key(&mut state, KeyCode::Enter),
            vec![device_join("Synthetic host")]
        );
    }

    #[test]
    fn a_failed_start_keeps_the_whole_reason_so_its_advice_survives() {
        let mut state = start_state();
        key(&mut state, KeyCode::Enter);
        let reason = "The owner turned the request away because the host changed while connecting.";
        let advice = "Press r to refresh the device list, then join again.";
        let text = format!("{reason} {advice}");
        assert!(text.chars().count() > MAX_LABEL);
        event(&mut state, SessionEvent::Failed(text.clone()));
        assert!(matches!(&state.session, Session::Failed { message } if *message == text));
        assert_eq!(notice(&state), text);
    }

    #[test]
    fn a_late_end_or_stop_cannot_revive_or_hide_a_session_that_already_failed() {
        let mut state = connected();
        event(&mut state, SessionEvent::Ended(ViewerOutcome::RemoteEnded));
        advance(&mut state, policy::DRAIN_DEADLINE);
        assert!(matches!(state.session, Session::Failed { .. }));
        for late in [
            SessionEvent::Ended(ViewerOutcome::RemoteEnded),
            SessionEvent::Ended(ViewerOutcome::ConnectionLost),
            SessionEvent::Stopped(ViewerOutcome::RemoteEnded),
        ] {
            assert!(event(&mut state, late).is_empty());
            assert!(matches!(state.session, Session::Failed { .. }));
        }
        let mut state = start_state();
        key(&mut state, KeyCode::Enter);
        event(
            &mut state,
            SessionEvent::Failed("Synthetic failure.".into()),
        );
        assert!(event(&mut state, SessionEvent::Ended(ViewerOutcome::Fatal)).is_empty());
        assert!(matches!(state.session, Session::Failed { .. }));
    }

    #[test]
    fn a_rejected_request_frees_the_viewer_for_another_join() {
        let mut state = connecting();
        event(&mut state, SessionEvent::Rejected);
        assert!(matches!(state.session, Session::Idle));
        assert_eq!(notice(&state), messages::HOST_UNAVAILABLE);
        assert!(!state.is_cleanup_uncertain);
    }

    #[test]
    fn the_desktop_must_start_opening_within_its_deadline() {
        let mut state = connecting();
        assert!(advance(
            &mut state,
            policy::OPENING_DEADLINE - Duration::from_secs(1)
        )
        .is_empty());
        let effects = advance(&mut state, policy::OPENING_DEADLINE);
        assert_eq!(effects, disconnect_effect());
        assert!(is_closing(&state));
        assert_eq!(notice(&state), OPEN_TIMEOUT);
        let mut state = connecting();
        event(&mut state, SessionEvent::Opened);
        assert!(advance(&mut state, policy::OPENING_DEADLINE * 2).is_empty());
        // A window of its own has the time `rdx join` gives it: closing one early could not
        // always be confirmed, and that would block every later join.
        let mut state = opening_window();
        assert!(advance(&mut state, policy::OPENING_DEADLINE * 2).is_empty());
        assert!(matches!(state.session, Session::Connecting { .. }));
        let effects = advance(&mut state, policy::DIRECT_STARTUP_DEADLINE);
        assert_eq!(effects, disconnect_effect());
        assert_eq!(notice(&state), OPEN_TIMEOUT);
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-app-catalog")
    ))]
    #[test]
    fn d_and_the_command_disconnect_and_announce_it() {
        for disconnect in [
            |state: &mut State| key(state, KeyCode::Char('d')),
            |state: &mut State| command(state, "disconnect"),
        ] {
            let mut state = connected();
            assert_eq!(disconnect(&mut state), disconnect_effect());
            assert!(is_closing(&state));
            event(
                &mut state,
                SessionEvent::Ended(ViewerOutcome::IntentionalDisconnect),
            );
            event(
                &mut state,
                SessionEvent::Stopped(ViewerOutcome::IntentionalDisconnect),
            );
            assert!(matches!(state.session, Session::Idle));
            assert_eq!(notice(&state), DISCONNECTED);
        }
        let mut state = start_state();
        assert!(key(&mut state, KeyCode::Char('d')).is_empty());
        assert_eq!(notice(&state), "No session to disconnect.");
    }

    #[test]
    fn ctrl_c_disconnects_an_active_session_instead_of_quitting() {
        let mut state = connected();
        let effects = chord(&mut state, KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(effects, disconnect_effect());
        assert!(is_closing(&state));
        assert!(!state.should_quit && !state.is_quit_armed());
        let effects = chord(&mut state, KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(effects.is_empty() && !state.should_quit);
    }

    #[test]
    fn quitting_with_a_session_closes_it_first_and_leaves_after_it_stopped() {
        for quit in [
            |state: &mut State| quit_now(state),
            |state: &mut State| {
                chord(state, KeyCode::Char('q'), KeyModifiers::CONTROL);
                key(state, KeyCode::Up);
                key(state, KeyCode::Up);
                key(state, KeyCode::Enter)
            },
            |state: &mut State| update(state, Msg::InputLost),
            |state: &mut State| update(state, Msg::Terminate),
        ] {
            let mut state = connected();
            let effects = quit(&mut state);
            assert_eq!(effects, vec![Effect::Session(SessionCommand::Shutdown)]);
            assert!(state.is_shutting_down() && is_closing(&state));
            assert!(!state.should_quit);
            assert!(key(&mut state, KeyCode::Char('r')).is_empty());
            event(
                &mut state,
                SessionEvent::Stopped(ViewerOutcome::IntentionalDisconnect),
            );
            assert!(state.should_quit);
            assert_eq!(state.exit_error, None);
        }
    }

    #[test]
    fn leaving_without_a_session_needs_no_wait() {
        let mut state = start_state();
        assert!(update(&mut state, Msg::InputLost).is_empty());
        assert!(state.should_quit && !state.is_shutting_down());
    }

    #[test]
    fn a_quit_does_not_wait_longer_than_the_drain_deadline_and_reports_it() {
        let mut state = connected();
        quit_now(&mut state);
        advance(&mut state, policy::DRAIN_DEADLINE - Duration::from_secs(1));
        assert!(!state.should_quit);
        advance(&mut state, policy::DRAIN_DEADLINE);
        assert!(state.should_quit);
        assert!(state.exit_error.as_deref().unwrap().contains("unconfirmed"));
    }

    #[test]
    fn unconfirmed_cleanup_while_quitting_still_leaves_with_an_error() {
        let mut state = connected();
        quit_now(&mut state);
        event(
            &mut state,
            SessionEvent::Stopped(ViewerOutcome::CleanupUncertain),
        );
        assert!(state.should_quit);
        assert!(state.exit_error.is_some());
    }

    #[test]
    fn a_quit_during_preparing_ends_when_the_cancelled_start_reports() {
        let mut state = start_state();
        key(&mut state, KeyCode::Enter);
        chord(&mut state, KeyCode::Char('d'), KeyModifiers::CONTROL);
        assert!(!state.should_quit);
        event(
            &mut state,
            SessionEvent::Failed("Connection cancelled.".into()),
        );
        assert!(state.should_quit);
        assert_eq!(state.exit_error, None);
    }

    #[test]
    fn a_disconnect_during_preparing_ends_quietly() {
        let mut state = start_state();
        key(&mut state, KeyCode::Enter);
        key(&mut state, KeyCode::Char('d'));
        event(
            &mut state,
            SessionEvent::Failed("Connection cancelled.".into()),
        );
        assert!(matches!(state.session, Session::Idle));
    }

    #[test]
    fn a_join_that_needs_its_code_closes_a_pairing_code_card_that_was_never_drawn_unacknowledged() {
        let mut state = connecting();
        let (shown, answer) = std::sync::mpsc::channel();
        update(
            &mut state,
            Msg::HostCode(host_code::Issue {
                code: Box::new(SecretCode(PairingCode::parse(b"ABCD2345").unwrap())),
                lan_address: "192.0.2.20".into(),
                expires_in: CODE_LIFETIME,
                qr: None,
                shown,
            }),
        );
        // Both messages arrive in one batch: no frame is drawn between them.
        need_code(&mut state);
        let size = state.size;
        host_code::after_draw(&mut state, size);
        assert_eq!(state.overlay, Some(Overlay::Code));
        assert_eq!(
            answer.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        );
        assert_eq!(
            notice(&state),
            "The pairing code was not shown. Request a new one from the Host tab."
        );
    }

    #[test]
    fn a_join_that_needs_its_code_closes_an_open_pairing_code_card_with_a_notice() {
        let mut state = connecting();
        let (shown, answer) = std::sync::mpsc::channel();
        update(
            &mut state,
            Msg::HostCode(host_code::Issue {
                code: Box::new(SecretCode(PairingCode::parse(b"ABCD2345").unwrap())),
                lan_address: "192.0.2.20".into(),
                expires_in: CODE_LIFETIME,
                qr: None,
                shown,
            }),
        );
        let size = state.size;
        host_code::after_draw(&mut state, size);
        assert_eq!(answer.try_recv(), Ok(true));
        assert!(matches!(state.overlay, Some(Overlay::HostCode { .. })));
        need_code(&mut state);
        assert_eq!(state.overlay, Some(Overlay::Code));
        assert_eq!(
            notice(&state),
            "Pairing code hidden because a connection needs your input."
        );
        assert!(!format!("{state:?}").contains("ABCD"));
    }

    #[test]
    fn typing_builds_the_code_with_the_hosts_grouping() {
        let mut state = connecting();
        need_code(&mut state);
        type_text(&mut state, "ab");
        assert_eq!(entered(&state), ("AB".into(), false));
        type_text(&mut state, "cd");
        assert_eq!(entered(&state), ("ABCD".into(), true));
        type_text(&mut state, "e");
        assert_eq!(entered(&state), ("ABCDE".into(), true));
    }

    #[test]
    fn backspace_takes_the_hyphen_first_and_ctrl_u_clears_everything() {
        let mut state = connecting();
        need_code(&mut state);
        type_text(&mut state, "abcd");
        key(&mut state, KeyCode::Backspace);
        assert_eq!(entered(&state), ("ABCD".into(), false));
        key(&mut state, KeyCode::Backspace);
        assert_eq!(entered(&state), ("ABC".into(), false));
        type_text(&mut state, "defgh");
        chord(&mut state, KeyCode::Char('u'), KeyModifiers::CONTROL);
        assert_eq!(entered(&state), (String::new(), false));
        assert_eq!(state.overlay, Some(Overlay::Code));
    }

    #[test]
    fn only_the_hosts_characters_are_accepted_and_other_keys_are_ignored() {
        let mut state = connecting();
        need_code(&mut state);
        type_text(&mut state, "10oiÄ日!? ");
        for code in [
            KeyCode::Left,
            KeyCode::Up,
            KeyCode::Tab,
            KeyCode::F(2),
            KeyCode::Home,
        ] {
            key(&mut state, code);
        }
        chord(&mut state, KeyCode::Char('a'), KeyModifiers::CONTROL);
        chord(&mut state, KeyCode::Char('z'), KeyModifiers::ALT);
        assert_eq!(entered(&state), (String::new(), false));
        type_text(&mut state, "a-b c");
        assert_eq!(entered(&state), ("ABC".into(), false));
    }

    #[test]
    fn enter_before_the_code_is_complete_does_nothing() {
        let mut state = connecting();
        need_code(&mut state);
        type_text(&mut state, "abcdefg");
        assert!(key(&mut state, KeyCode::Enter).is_empty());
        assert_eq!(state.overlay, Some(Overlay::Code));
        assert_eq!(entered(&state).0, "ABCDEFG");
    }

    #[test]
    fn pasted_text_never_enters_the_code() {
        let mut state = connecting();
        need_code(&mut state);
        update(&mut state, Msg::Paste("ABCD2345\n".into()));
        assert_eq!(entered(&state), (String::new(), false));
        assert_eq!(state.overlay, Some(Overlay::Code));
    }

    #[test]
    fn escape_and_ctrl_c_cancel_the_attempt() {
        for cancel in [
            |state: &mut State| key(state, KeyCode::Esc),
            |state: &mut State| chord(state, KeyCode::Char('c'), KeyModifiers::CONTROL),
        ] {
            let mut state = connecting();
            need_code(&mut state);
            type_text(&mut state, "abcd");
            assert_eq!(cancel(&mut state), disconnect_effect());
            assert_eq!(state.overlay, None);
            assert!(is_closing(&state));
            assert!(!state.should_quit);
        }
    }

    #[test]
    fn an_expired_prompt_closes_the_card_and_stops_the_attempt() {
        let mut state = connecting();
        need_code(&mut state);
        assert!(advance(&mut state, CODE_LIFETIME - Duration::from_secs(1)).is_empty());
        assert_eq!(state.overlay, Some(Overlay::Code));
        let effects = advance(&mut state, CODE_LIFETIME);
        assert_eq!(effects, disconnect_effect());
        assert_eq!(state.overlay, None);
        assert_eq!(notice(&state), CODE_EXPIRED);
        assert!(is_closing(&state));
    }

    #[test]
    fn a_key_after_the_code_expired_does_not_submit_it() {
        let mut state = connecting();
        need_code(&mut state);
        type_text(&mut state, "abcd2345");
        state.now += CODE_LIFETIME;
        let effects = key(&mut state, KeyCode::Enter);
        assert_eq!(effects, disconnect_effect());
        assert_eq!(notice(&state), CODE_EXPIRED);
    }

    #[test]
    fn a_code_sent_in_the_last_second_counts_as_expired() {
        let mut state = connecting();
        need_code(&mut state);
        type_text(&mut state, "abcd2345");
        state.now += CODE_LIFETIME - Duration::from_millis(500);
        assert_eq!(key(&mut state, KeyCode::Enter), disconnect_effect());
        assert_eq!(notice(&state), CODE_EXPIRED);
    }

    #[test]
    fn a_code_prompt_after_a_stop_began_is_ignored() {
        let mut state = connected();
        key(&mut state, KeyCode::Char('d'));
        need_code(&mut state);
        assert_eq!(state.overlay, None);
        assert!(is_closing(&state));
    }

    /// What the progress line says the join is doing, with the try in front when one is.
    fn doing(state: &State) -> String {
        let shown = progress::shown(state).expect("no join in progress");
        match shown.retry {
            Some(retry) => format!("{retry} {}", shown.step),
            None => shown.step.into_owned(),
        }
    }

    fn step(state: &mut State, step: progress::Step) {
        event(state, SessionEvent::Step(step));
    }

    fn owner(phase: AttemptPhase) -> progress::Step {
        progress::Step::Owner(phase)
    }

    /// A step a second after the one before it; the line must then say `words`.
    fn next_step(state: &mut State, next: progress::Step, words: &str) {
        advance(state, Duration::from_secs(1));
        step(state, next);
        assert_eq!(doing(state), words);
    }

    #[test]
    fn a_managed_join_names_each_step_until_the_desktop_shows_and_logs_them_once() {
        use crate::component::InstallStage::{Downloading, Extracting, Publishing, Verifying};
        use progress::Step::{
            Accepted, CheckingViewer, Installing, Sending, StartingDiscovery, StartingViewer,
        };
        let mut state = start_state();
        state.notify("An earlier result.", Tone::Good);
        key(&mut state, KeyCode::Enter);
        // The line takes the notice's place at once, in the words `rdx join` begins with.
        assert_eq!(doing(&state), "Preparing the viewer…");
        assert!(state.notice.is_none());
        for (next, words) in [
            (CheckingViewer, "Checking the installed viewer…"),
            (Installing(Verifying), "Verifying the viewer archive…"),
            (Installing(Downloading), "Downloading the viewer…"),
            (Installing(Extracting), "Unpacking the viewer…"),
            (Installing(Publishing), "Installing the viewer…"),
            (StartingViewer, "Starting the viewer…"),
            (StartingDiscovery, "Starting LAN discovery…"),
            (Sending, "Sending the request…"),
        ] {
            next_step(&mut state, next, words);
        }
        event(&mut state, SessionEvent::Connecting);
        for (next, words) in [
            (Accepted, "The viewer accepted the request…"),
            (owner(AttemptPhase::Starting), "Starting the connection…"),
            (owner(AttemptPhase::Connecting), "Connecting to the host…"),
        ] {
            next_step(&mut state, next, words);
        }
        advance(&mut state, Duration::from_secs(1));
        event(&mut state, SessionEvent::Opened);
        assert_eq!(doing(&state), "Waiting for the desktop…");
        advance(&mut state, Duration::from_secs(2));
        event(&mut state, SessionEvent::Connected);
        assert!(progress::shown(&state).is_none());

        assert_eq!(state.log.len(), 1);
        let entry = &state.log[0];
        assert_eq!(entry.label, "join Synthetic host");
        assert!(entry.has_succeeded);
        let lines: Vec<&str> = entry.lines.iter().map(String::as_str).collect();
        assert_eq!(lines.len(), 14, "{lines:?}");
        assert_eq!(lines[0], "Preparing the viewer… 1.0 s");
        assert_eq!(lines[3], "Downloading the viewer… 1.0 s");
        let end = ["Waiting for the desktop… 2.0 s", "Connected after 14.0 s."];
        assert_eq!(lines[12..], end);
        // Only the label the person chose names the computer: its address is not kept.
        assert!(!format!("{entry:?}").contains("192.0.2."), "{entry:?}");
    }

    #[test]
    fn the_rest_of_the_steps_are_named_and_the_owners_in_the_words_rdx_join_prints() {
        use progress::Step::{
            CheckingAddress, CheckingTarget, HandingOff, LookingUp, ReadingPairings, WaitingForHost,
        };
        let mut state = opening_window();
        for (next, words) in [
            (WaitingForHost, "Waiting for the closed session to end…"),
            (LookingUp, "Looking up the target in Tailscale…"),
            (CheckingTarget, "Checking the target's status…"),
            (CheckingAddress, "Checking the target's status…"),
            (ReadingPairings, "Reading saved pairings…"),
            (owner(AttemptPhase::Pairing), "Verifying the pairing code…"),
            (
                owner(AttemptPhase::TransferPending),
                "Confirming the viewer is ready…",
            ),
            (HandingOff, "Handing the session to the viewer…"),
            (owner(AttemptPhase::Stopping), "Closing the connection…"),
        ] {
            next_step(&mut state, next, words);
        }
        need_code(&mut state);
        assert_eq!(doing(&state), "Waiting for the pairing code…");
        type_text(&mut state, "abcd2345");
        key(&mut state, KeyCode::Enter);
        assert_eq!(doing(&state), "Sending the pairing code…");
        event(&mut state, SessionEvent::CodeAccepted);
        assert_eq!(doing(&state), "Connecting to the host…");
    }

    #[test]
    fn a_step_outlasts_the_notice_and_counts_its_seconds() {
        let mut state = connecting();
        advance(&mut state, Duration::from_secs(2));
        step(&mut state, owner(AttemptPhase::Connecting));
        state.notify("A result from elsewhere.", Tone::Good);
        let waited = crate::tui::state::NOTICE_TTL + Duration::from_secs(1);
        advance(&mut state, waited);
        assert!(state.notice.is_none());
        let shown = progress::shown(&state).expect("the step went with the notice");
        assert_eq!(shown.step, "Connecting to the host…");
        assert_eq!(shown.elapsed, waited);
        assert_eq!(shown.label, "Synthetic host");
        // The owner repeats a phase it is still in: the step and its seconds go on.
        step(&mut state, owner(AttemptPhase::Connecting));
        assert_eq!(progress::shown(&state).unwrap().elapsed, waited);
    }

    fn limit(state: &State) -> Option<Duration> {
        progress::shown(state).expect("no join in progress").limit
    }

    /// How the newest log entry says its join ended: its last line, or for a failure the line
    /// that says so with the reason that is wrapped under it.
    fn ending(state: &State) -> String {
        let lines = &state.log[0].lines;
        match lines.iter().rposition(|line| line.starts_with("Failed")) {
            Some(at) => format!("{} {}", lines[at], lines[at + 1..].join(" ")),
            None => lines.last().cloned().unwrap_or_default(),
        }
    }

    #[test]
    fn a_step_says_how_long_it_can_take_only_where_a_real_limit_ends_it() {
        let seconds = |seconds| Some(Duration::from_secs(seconds));
        // A managed join is closed by the interface 15 seconds after the request unless the
        // desktop starts opening, so a step that began 2 seconds in has 13.
        let mut state = start_state();
        key(&mut state, KeyCode::Enter);
        step(&mut state, progress::Step::CheckingViewer);
        assert_eq!(limit(&state), None);
        step(&mut state, progress::Step::CheckingTarget);
        assert_eq!(limit(&state), Some(target::STATUS_WAIT));
        // The question to a typed private address ends itself after 3 seconds, before the
        // status check's 5 would.
        step(&mut state, progress::Step::CheckingAddress);
        assert_eq!(limit(&state), seconds(3));
        step(&mut state, progress::Step::Sending);
        event(&mut state, SessionEvent::Connecting);
        assert_eq!(limit(&state), Some(policy::OPENING_DEADLINE));
        advance(&mut state, Duration::from_secs(2));
        step(&mut state, owner(AttemptPhase::Connecting));
        assert_eq!(limit(&state), seconds(13));
        // Once it opens, the viewer owner's own limit for the desktop is what is left.
        event(&mut state, SessionEvent::Opened);
        assert_eq!(limit(&state), seconds(45));
        need_code(&mut state);
        assert_eq!(limit(&state), Some(CODE_LIFETIME));

        // A window of its own has `rdx join`'s 180 seconds for the whole join, which is no
        // step's limit: only the owner's own limits for its phases are said.
        let mut state = opening_window();
        step(&mut state, progress::Step::Accepted);
        assert_eq!(limit(&state), None);
        for (phase, limit_seconds) in [
            (AttemptPhase::Starting, 15),
            (AttemptPhase::Connecting, 15),
            (AttemptPhase::Negotiating, 45),
            (AttemptPhase::TransferPending, 15),
        ] {
            step(&mut state, owner(phase));
            assert_eq!(limit(&state), seconds(limit_seconds), "{phase:?}");
        }
        step(&mut state, progress::Step::HandingOff);
        assert_eq!(limit(&state), None);
        // A limit that has passed is no longer claimed.
        step(&mut state, owner(AttemptPhase::Negotiating));
        advance(&mut state, Duration::from_secs(46));
        assert_eq!(limit(&state), None);

        // While a lost connection is asked for again, the 30 seconds all its tries have end
        // a step before a longer limit of its own would. The wait before a try has no limit
        // to shorten.
        let lost = || SessionEvent::Ended(ViewerOutcome::ConnectionLost);
        let mut state = connected();
        event(&mut state, lost());
        assert_eq!(limit(&state), None);
        advance(&mut state, policy::RETRY_DELAY + Duration::from_secs(2));
        event(&mut state, SessionEvent::Opened);
        assert_eq!(limit(&state), seconds(27));
        // A late try has only what is left of them, not its 15 seconds to start opening.
        advance(&mut state, Duration::from_secs(21));
        event(&mut state, lost());
        advance(&mut state, policy::RETRY_DELAY);
        assert_eq!(limit(&state), seconds(5));
    }

    fn inside(step: AttemptStep) -> progress::Step {
        progress::Step::Inside(step)
    }

    #[test]
    fn a_step_inside_a_phase_has_its_own_words_and_seconds_and_what_the_phase_has_left() {
        use AttemptStep::{
            AnswerReceived, CheckingSavedPairings, CheckingStatus, MediaConnected, OfferSent,
            OpeningPairingStore, RequestingDesktop, WindowLoaded,
        };
        let seconds = |seconds| Some(Duration::from_secs(seconds));
        // A window of its own: the viewer's limits for its phases are the only ones.
        let mut state = opening_window();
        step(&mut state, owner(AttemptPhase::Starting));
        // Each step begins a second after the one before it, and the phase's 15 seconds do
        // not start again with it.
        for (next, words, left) in [
            (OpeningPairingStore, "Opening saved pairings…", 14),
            (CheckingSavedPairings, "Checking saved pairings…", 13),
        ] {
            next_step(&mut state, inside(next), words);
            assert_eq!(limit(&state), seconds(left), "{words}");
        }
        next_step(
            &mut state,
            owner(AttemptPhase::Connecting),
            "Connecting to the host…",
        );
        next_step(
            &mut state,
            inside(CheckingStatus),
            "Checking the host's status…",
        );
        assert_eq!(limit(&state), seconds(14));
        // The words do not say the host is verified: the desktop connection checks it again.
        let asking = "Asking the host for its desktop…";
        next_step(&mut state, inside(RequestingDesktop), asking);
        assert_eq!(limit(&state), seconds(13));
        advance(&mut state, Duration::from_secs(2));
        // The owner repeats a phase it is still in: the step inside it and its seconds go on.
        step(&mut state, owner(AttemptPhase::Connecting));
        let shown = progress::shown(&state).unwrap();
        assert_eq!(
            (shown.step.as_ref(), shown.elapsed),
            (asking, seconds(2).unwrap())
        );
        // Nor is a step that is said again a new one.
        step(&mut state, inside(RequestingDesktop));
        assert_eq!(
            progress::shown(&state).unwrap().elapsed,
            seconds(2).unwrap()
        );

        event(&mut state, SessionEvent::Opened);
        for (next, words, left) in [
            (WindowLoaded, "Viewer window ready…", 44),
            (OfferSent, "Offering video to the host…", 43),
            (AnswerReceived, "The host answered; connecting media…", 42),
            (MediaConnected, "Media connected; awaiting first frame…", 41),
        ] {
            next_step(&mut state, inside(next), words);
            assert_eq!(limit(&state), seconds(left), "{words}");
        }
        // A phase whose time is up has none left to claim for a step inside it.
        advance(&mut state, Duration::from_secs(42));
        assert_eq!(limit(&state), None);

        // In a managed join the interface's own deadline for the desktop to start opening
        // still ends a step first: 15 seconds from the request, of which 3 have passed.
        let mut state = connecting();
        advance(&mut state, Duration::from_secs(2));
        step(&mut state, owner(AttemptPhase::Connecting));
        advance(&mut state, Duration::from_secs(1));
        step(&mut state, inside(CheckingStatus));
        assert_eq!(limit(&state), seconds(12));
    }

    #[test]
    fn a_step_inside_a_phase_is_a_line_of_the_log_and_none_outside_a_phase_the_owner_reported() {
        let mut state = connecting();
        // Before the owner reported a phase, and after the join left it for a code, a step
        // inside one has no phase to belong to.
        step(&mut state, inside(AttemptStep::CheckingStatus));
        assert_eq!(doing(&state), "Preparing the viewer…");
        step(&mut state, owner(AttemptPhase::Starting));
        advance(&mut state, Duration::from_secs(1));
        step(&mut state, inside(AttemptStep::CheckingSavedPairings));
        advance(&mut state, Duration::from_secs(2));
        need_code(&mut state);
        step(&mut state, inside(AttemptStep::CheckingStatus));
        assert_eq!(doing(&state), "Waiting for the pairing code…");
        event(
            &mut state,
            SessionEvent::Failed("Synthetic failure.".into()),
        );
        let lines: Vec<&str> = state.log[0].lines.iter().map(String::as_str).collect();
        let steps = [
            "Preparing the viewer… 0.0 s",
            "Starting the connection… 1.0 s",
            "Checking saved pairings… 2.0 s",
            "Waiting for the pairing code… 0.0 s",
        ];
        assert_eq!(lines[..4], steps, "{lines:?}");
    }

    #[test]
    fn a_lost_connection_shows_which_try_it_is_in_front_of_that_trys_steps() {
        let lost = SessionEvent::Ended(ViewerOutcome::ConnectionLost);
        let mut state = connected();
        event(&mut state, lost.clone());
        assert_eq!(doing(&state), "Reconnecting (try 1 of 3)…");
        advance(&mut state, policy::RETRY_DELAY);
        let first = "Reconnecting (try 1 of 3)… Sending the request…";
        assert_eq!(doing(&state), first);
        assert_eq!(limit(&state), Some(policy::OPENING_DEADLINE));
        step(&mut state, owner(AttemptPhase::Connecting));
        let first = "Reconnecting (try 1 of 3)… Connecting to the host…";
        assert_eq!(doing(&state), first);
        event(&mut state, lost.clone());
        assert_eq!(doing(&state), "Reconnecting (try 2 of 3)…");
        advance(&mut state, policy::RETRY_DELAY);
        event(&mut state, SessionEvent::Connected);
        assert!(progress::shown(&state).is_none());
        // The join that came before it has its own entry; this is the reconnect's.
        assert_eq!(state.log.len(), 2);
        let entry = &state.log[0];
        assert_eq!(entry.label, "reconnect Synthetic host");
        let second = "Reconnecting (try 2 of 3)… 1.0 s".to_owned();
        assert!(entry.lines.contains(&second), "{entry:?}");
        assert_eq!(entry.lines.last().unwrap(), "Reconnected after 2.0 s.");

        // A join that has not shown its desktop yet is tried again as the same join.
        let mut state = connecting();
        event(&mut state, lost);
        assert_eq!(doing(&state), "Retrying (try 1 of 3)…");
        advance(&mut state, policy::RETRY_DELAY);
        event(&mut state, SessionEvent::Connected);
        assert_eq!(state.log.len(), 1);
        let entry = &state.log[0];
        assert_eq!(entry.label, "join Synthetic host");
        let tried = "Retrying (try 1 of 3)… 1.0 s".to_owned();
        assert!(entry.lines.contains(&tried), "{entry:?}");
        assert_eq!(entry.lines.last().unwrap(), "Connected after 1.0 s.");
    }

    #[test]
    fn the_viewers_reason_for_an_end_is_shown_at_once_and_with_what_the_end_leads_to() {
        let reason = "The host connection failed.";
        let said = || SessionEvent::Reason(reason.into());
        let lost = || SessionEvent::Ended(ViewerOutcome::ConnectionLost);
        let whole = format!("{} {reason}", messages::CONNECTION_FAILED);
        // Under a join in progress and under a session that shows its desktop alike.
        for begin in [connecting, connected] {
            // A try that is asked for again says why, in place of the general words.
            let mut state = begin();
            event(&mut state, said());
            assert_eq!(notice(&state), reason);
            event(&mut state, lost());
            assert!(matches!(state.session, Session::Recovering { .. }));
            assert_eq!(notice(&state), reason);
            // An end for good says it after its own words.
            let mut state = begin();
            event(&mut state, said());
            event(&mut state, SessionEvent::Ended(ViewerOutcome::Fatal));
            assert_eq!(notice(&state), whole);
        }

        // The end of a join says it in the log as well, once the viewer has stopped.
        let mut state = connecting();
        event(&mut state, said());
        event(&mut state, SessionEvent::Ended(ViewerOutcome::Fatal));
        event(&mut state, SessionEvent::Stopped(ViewerOutcome::Fatal));
        assert_eq!(ending(&state), format!("Failed after 0.0 s: {whole}"));
        assert!(!state.log[0].has_succeeded);

        // A reason given before the desktop showed explains no end that comes after it did.
        let mut state = connecting();
        event(&mut state, said());
        event(&mut state, SessionEvent::Opened);
        event(&mut state, SessionEvent::Connected);
        event(&mut state, lost());
        assert_eq!(notice(&state), messages::reconnecting(true));

        // A join that is being closed has what it is closed for, and what the viewer still
        // says explains nothing new.
        let mut state = connecting();
        key(&mut state, KeyCode::Char('d'));
        let closed_with = state.notice.clone();
        event(&mut state, said());
        assert_eq!(state.notice, closed_with);
    }

    #[test]
    fn every_way_a_join_ends_takes_the_line_away_and_writes_one_log_entry() {
        type End = fn(&mut State);
        let connect: End = |state| {
            event(state, SessionEvent::Opened);
            event(state, SessionEvent::Connected);
        };
        let fail: End = |state| {
            event(state, SessionEvent::Failed("Synthetic failure.".into()));
        };
        let reject: End = |state| {
            event(state, SessionEvent::Rejected);
        };
        let disconnect: End = |state| {
            key(state, KeyCode::Char('d'));
            event(state, STOPPED);
        };
        let quit: End = |state| {
            chord(state, KeyCode::Char('d'), KeyModifiers::CONTROL);
            event(state, STOPPED);
        };
        let time_out: End = |state| {
            advance(state, policy::OPENING_DEADLINE);
            event(state, STOPPED);
        };
        let lose_cleanup: End = |state| {
            event(state, SessionEvent::Ended(ViewerOutcome::CleanupUncertain));
        };
        let stop_viewer: End = |state| {
            event(state, SessionEvent::Stopped(ViewerOutcome::ConnectionLost));
        };
        // The viewer owner ends an attempt at a limit of its own, such as the one for the
        // desktop to show, and reports that the way it reports a disconnect it was asked for.
        let close_viewer: End = |state| {
            event(state, SessionEvent::Opened);
            step(state, owner(AttemptPhase::Stopping));
            let closed = ViewerOutcome::IntentionalDisconnect;
            event(state, SessionEvent::Ended(closed));
            event(state, STOPPED);
        };
        let let_code_expire: End = |state| {
            need_code(state);
            advance(state, CODE_LIFETIME);
            event(state, STOPPED);
        };
        // The viewer owner counts the code's two minutes from a moment before the prompt
        // was read here, so it often ends the attempt a tick before the interface would,
        // and reports that as it reports every stop.
        let let_viewer_expire_code: End = |state| {
            need_code(state);
            advance(state, CODE_LIFETIME - Duration::from_millis(100));
            step(state, owner(AttemptPhase::Stopping));
            let closed = ViewerOutcome::IntentionalDisconnect;
            event(state, SessionEvent::Ended(closed));
            event(state, STOPPED);
        };
        let unconfirmed = format!("Failed after 0.0 s: {}", cleanup_blocked());
        let stopped = format!("Failed after 0.0 s: {VIEWER_STOPPED}");
        let closed = format!("Failed after 0.0 s: {VIEWER_CLOSED}");
        let expired = format!("Failed after 120.0 s: {CODE_EXPIRED}");
        let expired_at_viewer = format!("Failed after 119.9 s: {CODE_EXPIRED}");
        let timed_out = format!("Failed after 15.0 s: {OPEN_TIMEOUT}");
        let rejected = format!("Failed after 0.0 s: {}", messages::HOST_UNAVAILABLE);
        let cases: [(End, bool, &str); 11] = [
            (connect, true, "Connected after 0.0 s."),
            (fail, false, "Failed after 0.0 s: Synthetic failure."),
            (reject, false, &rejected),
            (disconnect, true, "Cancelled after 0.0 s."),
            (quit, true, "Cancelled after 0.0 s."),
            (time_out, false, &timed_out),
            (lose_cleanup, false, &unconfirmed),
            (stop_viewer, false, &stopped),
            (close_viewer, false, &closed),
            (let_code_expire, false, &expired),
            (let_viewer_expire_code, false, &expired_at_viewer),
        ];
        for (end, has_succeeded, last) in cases {
            let mut state = connecting();
            end(&mut state);
            assert!(progress::shown(&state).is_none(), "{last}");
            assert_eq!(state.log.len(), 1, "{last}");
            let entry = &state.log[0];
            assert_eq!(entry.label, "join Synthetic host");
            assert_eq!(entry.has_succeeded, has_succeeded, "{last}");
            assert_eq!(ending(&state), last);
        }
        // A viewer that stopped or closed the connection under a join nobody cancelled is
        // said, not passed over or called a disconnect, and one that closed it because the
        // code ran out is said as that.
        let ends = [
            (stop_viewer, VIEWER_STOPPED, Tone::Bad),
            (close_viewer, VIEWER_CLOSED, Tone::Warn),
            (let_viewer_expire_code, CODE_EXPIRED, Tone::Warn),
        ];
        for (end, words, tone) in ends {
            let mut state = connecting();
            end(&mut state);
            let said = state.notice.as_ref().expect("a notice");
            assert_eq!((said.text.as_str(), said.tone), (words, tone));
        }
        // Under a session that had shown its desktop it ended a reconnect, and is not said
        // to have come before a desktop that was displayed.
        let ends = [
            (stop_viewer, VIEWER_STOPPED_RECONNECTING),
            (close_viewer, VIEWER_CLOSED_RECONNECTING),
        ];
        for (end, words) in ends {
            let mut state = connected();
            let lost = ViewerOutcome::ConnectionLost;
            event(&mut state, SessionEvent::Ended(lost));
            end(&mut state);
            assert_eq!(notice(&state), words);
            assert_eq!(state.log[0].label, "reconnect Synthetic host");
            assert_eq!(ending(&state), format!("Failed after 0.0 s: {words}"));
        }
    }

    #[test]
    fn a_code_prompt_the_viewer_ends_is_the_codes_expiry_only_when_the_code_ran_out() {
        // A window of its own hears of the viewer's end as a join that failed, in the word
        // the viewer has for every stop.
        let cancelled = || SessionEvent::Failed("Connection cancelled.".into());
        let mut state = opening_window();
        need_code(&mut state);
        advance(&mut state, CODE_LIFETIME - Duration::from_millis(100));
        event(&mut state, cancelled());
        assert!(matches!(state.session, Session::Idle));
        assert_eq!(state.overlay, None);
        let said = state.notice.as_ref().expect("a notice");
        assert_eq!((said.text.as_str(), said.tone), (CODE_EXPIRED, Tone::Warn));
        let expired = format!("Failed after 119.9 s: {CODE_EXPIRED}");
        assert_eq!(ending(&state), expired);

        // While the code still has time, the viewer ended the prompt for something else.
        let early = Duration::from_secs(60);
        let mut state = opening_window();
        need_code(&mut state);
        advance(&mut state, early);
        event(&mut state, cancelled());
        assert_eq!(notice(&state), "Connection cancelled.");
        let mut state = connecting();
        need_code(&mut state);
        advance(&mut state, early);
        let closed = ViewerOutcome::IntentionalDisconnect;
        event(&mut state, SessionEvent::Ended(closed));
        assert_eq!(notice(&state), VIEWER_CLOSED);
    }

    #[test]
    fn a_join_that_is_being_closed_is_logged_once_it_ended_and_as_it_did_end() {
        type Ask = fn(&mut State);
        let cancel: Ask = |state| {
            key(state, KeyCode::Char('d'));
        };
        let time_out: Ask = |state| {
            advance(state, policy::DIRECT_STARTUP_DEADLINE);
        };
        let unconfirmed = SessionEvent::Stopped(ViewerOutcome::CleanupUncertain);
        let blocked = format!("Failed after 0.0 s: {}", cleanup_blocked());
        let cases: [(Ask, SessionEvent, bool, &str); 3] = [
            // The worker was inside the release, which no cancel reaches.
            (
                cancel,
                SessionEvent::HandedOff,
                true,
                "Handed to the viewer after 0.0 s.",
            ),
            (cancel, unconfirmed, false, &blocked),
            (
                time_out,
                SessionEvent::HandedOff,
                true,
                "Handed to the viewer after 180.0 s.",
            ),
        ];
        for (ask, end, has_succeeded, last) in cases {
            let mut state = opening_window();
            step(&mut state, progress::Step::HandingOff);
            ask(&mut state);
            // The line goes with the request. How the join ended is not known yet, so
            // nothing is logged.
            assert!(progress::shown(&state).is_none(), "{last}");
            assert!(state.log.is_empty(), "{last}");
            // What the viewer reports while it stops is a step of the entry all the same.
            step(&mut state, owner(AttemptPhase::Stopping));
            event(&mut state, end);
            assert_eq!(state.log.len(), 1, "{last}");
            let entry = &state.log[0];
            assert_eq!(entry.has_succeeded, has_succeeded, "{last}");
            let closing = "Closing the connection… 0.0 s".to_owned();
            assert!(entry.lines.contains(&closing), "{entry:?}");
            assert_eq!(ending(&state), last);
        }
    }

    #[test]
    fn a_window_of_its_own_ends_as_handed_off_and_a_reopen_asked_twice_is_one_join() {
        let mut state = opening_window();
        event(&mut state, SessionEvent::HandedOff);
        assert!(progress::shown(&state).is_none());
        let entry = &state.log[0];
        assert_eq!(entry.label, "open Synthetic host");
        assert!(entry.has_succeeded);
        let handed = "Handed to the viewer after 0.0 s.";
        assert_eq!(entry.lines.last().unwrap(), handed);

        let mut state = opening_window();
        let advice = "Viewer ownership could not be confirmed.";
        event(&mut state, SessionEvent::HandOffUnconfirmed(advice.into()));
        let failed = format!("Failed after 0.0 s: {advice} {RESTART_FIRST}");
        assert_eq!(ending(&state), failed);

        // A session moved to its own window: closing it is not a join, opening it again is.
        let mut state = connected();
        close_to_reopen(&mut state, false);
        assert!(progress::shown(&state).is_none());
        event(&mut state, STOPPED);
        assert_eq!(doing(&state), "Preparing the viewer…");
        event(&mut state, SessionEvent::Connecting);
        let busy = SessionEvent::Busy("This host is already in use.".into());
        assert_eq!(event(&mut state, busy), own_window(true));
        // Asked once more, it is still the same join: nothing is logged for the first ask.
        assert_eq!(state.log.len(), 1);
        event(&mut state, SessionEvent::HandedOff);
        assert_eq!(state.log.len(), 2);
        assert_eq!(state.log[0].label, "open Synthetic host");
    }

    #[test]
    fn steps_outside_a_join_are_dropped_and_a_long_join_keeps_only_its_newest_steps() {
        let mut state = start_state();
        step(&mut state, progress::Step::StartingViewer);
        assert!(progress::shown(&state).is_none() && state.log.is_empty());
        // A session that is closing shows no progress, whatever the owner still reports.
        let mut state = connecting();
        key(&mut state, KeyCode::Char('d'));
        step(&mut state, owner(AttemptPhase::Stopping));
        assert!(progress::shown(&state).is_none());

        let mut state = connecting();
        for _ in 0..20 {
            step(&mut state, owner(AttemptPhase::Starting));
            step(&mut state, owner(AttemptPhase::Connecting));
        }
        event(
            &mut state,
            SessionEvent::Failed("Synthetic failure.".into()),
        );
        let lines = &state.log[0].lines;
        // 40 steps finished and the last was under way: 32 are kept, and the rest counted.
        assert_eq!(lines[0], "(8 earlier steps are not kept)");
        let (kept, under_way, ended) = (32, 1, 2);
        assert_eq!(lines.len(), 1 + kept + under_way + ended);
    }

    /// The first device row as the list has a Tailscale machine: its id carries its node.
    const LISTED: &str = "tailscale:synthetic-node-1";
    const CHECKING: &str = "Checking access to the host…";

    /// What the status check of that machine observed. The address is one Tailscale gives
    /// out: a host is asked only at such an address.
    fn listed_observation() -> Observation {
        let mut seen = observation(1);
        seen.address = SocketAddr::new(Ipv4Addr::new(100, 64, 0, 1).into(), 49379);
        seen
    }

    fn listed_state() -> State {
        let mut state = start_state();
        let row = &mut state.devices.items[0];
        row.id = LISTED.into();
        row.observation = Some(listed_observation());
        state
    }

    /// The command that joins the listed machine: managed, or in a window of its own.
    fn listed_join(is_own_window: bool) -> Vec<Effect> {
        let target = JoinTarget::Device(device_target("synthetic-node-1", &[row_address()]));
        let is_reopen = false;
        vec![Effect::Session(if is_own_window {
            SessionCommand::JoinDirect { target, is_reopen }
        } else {
            SessionCommand::Join(target)
        })]
    }

    /// The two ways a viewer owner reports an attempt the host refused, as its words for the
    /// reason and how the attempt ends: a viewer from before the access rule reports a failed
    /// connection, which is asked for again, and this build's a failed authentication.
    fn refusal_reports() -> [(String, ViewerOutcome); 2] {
        use crate::installed_viewer::owner_error;
        use rdx_control::client_owner::wire::ErrorCode::{AuthenticationFailed, ConnectionFailed};
        [
            (
                owner_error(ConnectionFailed).to_string(),
                ViewerOutcome::ConnectionLost,
            ),
            (
                owner_error(AuthenticationFailed).to_string(),
                ViewerOutcome::Fatal,
            ),
        ]
    }

    /// The request to ask the host of the listed machine, as check `check`.
    fn check_of(check: u64) -> Effect {
        let Observation { host, address } = listed_observation();
        let host = refusal::host(address, &host.node).unwrap();
        let host = access::Asked::Observed(host);
        Effect::CheckAccess { check, host }
    }

    fn checked(state: &mut State, check: u64, is_refused: bool) -> Vec<Effect> {
        let version = None;
        update(
            state,
            Msg::AccessChecked {
                check,
                is_refused,
                version,
                key_changed: None,
            },
        )
    }

    fn leave_unasked(nodes: &[&str]) -> Effect {
        Effect::LeaveUnasked(nodes.iter().map(|node| (*node).to_owned()).collect())
    }

    /// A managed join of the listed Tailscale device, up to the end the viewer owner gave
    /// `words` as the reason for. Returns what the end asked for.
    fn ended_join(words: &str, outcome: ViewerOutcome) -> (State, Vec<Effect>) {
        let mut state = listed_state();
        assert_eq!(key(&mut state, KeyCode::Enter), listed_join(false));
        event(&mut state, SessionEvent::Preparing);
        event(&mut state, SessionEvent::Connecting);
        let said = SessionEvent::ReasonOrRefusal(words.into());
        assert!(event(&mut state, said).is_empty());
        let effects = event(&mut state, SessionEvent::Ended(outcome));
        (state, effects)
    }

    #[test]
    fn a_managed_join_the_host_refuses_ends_with_the_refusal_whichever_viewer_reported_it() {
        for (words, outcome) in refusal_reports() {
            let (mut state, effects) = ended_join(&words, outcome);
            // The host is asked once before anything is said, and nothing is tried again.
            assert_eq!(effects, vec![check_of(1)], "{outcome:?}");
            assert!(state.notice.is_none(), "{:?}", state.notice);
            assert_eq!(doing(&state), CHECKING);
            assert!(advance(&mut state, policy::RETRY_DELAY).is_empty());
            let mut closing = vec![leave_unasked(&["synthetic-node-1"])];
            closing.extend(disconnect_effect());
            assert_eq!(checked(&mut state, 1, true), closing);
            assert_eq!(notice(&state), refusal::NOT_ALLOWED);
            assert!(is_closing(&state));
            // Its row says so at once, and holds nothing of the status check before it.
            let row = &state.devices.items[0];
            let shown = (row.status, row.status_label, row.observation.is_none());
            assert_eq!(shown, (StatusKind::NotAllowed, "Not authorized", true));
            event(&mut state, SessionEvent::Stopped(outcome));
            assert!(matches!(state.session, Session::Idle));
            let failed = format!("Failed after 1.0 s: {}", refusal::NOT_ALLOWED);
            assert_eq!(ending(&state), failed);
            let asked = format!("{CHECKING} 1.0 s");
            assert!(state.log[0].lines.contains(&asked), "{:?}", state.log[0]);
        }
    }

    #[test]
    fn a_host_that_does_not_refuse_leaves_the_viewers_words_and_its_retries_as_they_were() {
        let [(older, lost), (newer, fatal)] = refusal_reports();
        // From a viewer from before the access rule: a lost connection, asked for again.
        let (mut state, _) = ended_join(&older, lost);
        assert!(checked(&mut state, 1, false).is_empty());
        assert!(matches!(state.session, Session::Recovering { .. }));
        assert_eq!(notice(&state), older);
        let retry = vec![Effect::Session(SessionCommand::Retry)];
        assert_eq!(advance(&mut state, policy::RETRY_DELAY), retry);
        // The host is asked once: a try that fails after that ends in the viewer's words.
        event(&mut state, SessionEvent::ReasonOrRefusal(older.clone()));
        assert!(event(&mut state, SessionEvent::Ended(lost)).is_empty());
        assert!(matches!(state.session, Session::Recovering { .. }));
        assert_eq!(doing(&state), "Retrying (try 2 of 3)…");

        // From this build's viewer: the end for good, with its reason after its own words.
        let (mut state, _) = ended_join(&newer, fatal);
        assert_eq!(checked(&mut state, 1, false), disconnect_effect());
        let whole = format!("{} {newer}", messages::CONNECTION_FAILED);
        assert_eq!(notice(&state), whole);
        assert_eq!(state.devices.items[0].status, StatusKind::Available);
        // An answer nobody waits for any more changes nothing.
        assert!(checked(&mut state, 1, true).is_empty());
        assert_eq!(notice(&state), whole);
    }

    /// A host that reports a build other than this computer's is named as the cause of a
    /// failed join: after the viewer's own words for a managed join, and alone for a window
    /// of its own, with the older side and `/update` in the interface's words. Nothing marks
    /// the host as one that refused.
    #[test]
    fn a_host_of_another_build_ends_a_join_naming_the_older_side_and_the_update_command() {
        let finding = || crate::update::Finding {
            cause: rdx_words::update::Cause::Older(rdx_words::update::Older::Host),
            host: "abc, 2025-10-09 08:53 UTC".into(),
            this: "def, 2025-10-09 08:55 UTC".into(),
        };
        let address = row_address().ip();
        let said = format!("Synthetic host runs an older RDX build (abc, 2025-10-09 08:53 UTC) than this computer (def, 2025-10-09 08:55 UTC). Update it with `/update {address}`.");
        let version = |state: &mut State| {
            let version = Some(finding());
            let message = Msg::AccessChecked {
                check: 1,
                is_refused: false,
                version,
                key_changed: None,
            };
            update(state, message)
        };
        let [_, (words, fatal)] = refusal_reports();
        let (mut state, _) = ended_join(&words, fatal);
        assert_eq!(version(&mut state), disconnect_effect());
        let whole = format!("{} {said}", messages::CONNECTION_FAILED);
        assert_eq!(notice(&state), whole);
        assert_eq!(state.devices.items[0].status, StatusKind::Available);

        let (mut state, _) = held_window(&words);
        assert!(version(&mut state).is_empty());
        assert!(matches!(&state.session, Session::Failed { message } if *message == said));
        assert_ne!(state.devices.items[0].status, StatusKind::NotAllowed);
    }

    /// A host that reports this computer's protocol numbers but another build may not have
    /// failed the join over that, so the viewer's own words stay and the builds follow them.
    #[test]
    fn builds_over_the_same_protocol_numbers_follow_the_viewers_words() {
        let finding = || crate::update::Finding {
            cause: rdx_words::update::Cause::Apart(rdx_words::update::Apart::HostOlder),
            host: "abc".into(),
            this: "def".into(),
        };
        let address = row_address().ip();
        let sentence = format!("Synthetic host runs an older RDX build (abc) than this computer (def). Builds that differ may not connect. Update it with `/update {address}`.");
        let version = |state: &mut State| {
            let message = Msg::AccessChecked {
                check: 1,
                is_refused: false,
                version: Some(finding()),
                key_changed: None,
            };
            update(state, message)
        };
        let [_, (words, fatal)] = refusal_reports();
        let (mut state, _) = ended_join(&words, fatal);
        assert_eq!(version(&mut state), disconnect_effect());
        let whole = format!("{} {words} {sentence}", messages::CONNECTION_FAILED);
        assert_eq!(notice(&state), whole);

        let (mut state, _) = held_window(&words);
        assert!(version(&mut state).is_empty());
        let both = format!("{words} {sentence}");
        assert!(matches!(&state.session, Session::Failed { message } if *message == both));
    }

    /// A host that does not prove to hold the key this computer saved for it ends a join
    /// naming `/forget-key` for the host as the interface reaches it: after the viewer's own
    /// words for a managed join, and alone for a window of its own. Nothing marks the host as
    /// one that refused.
    #[test]
    fn a_host_that_does_not_prove_its_saved_key_ends_a_join_naming_forget_key() {
        let address = row_address().ip();
        let said = format!("Reached Synthetic host, but it did not prove to be the host whose key this computer saved, it is not the device you meant, or it runs another RDX version (/update {address}). If RDX's pairing storage on that computer was reset, clear the saved key with /forget-key {address}, and join again.");
        let mismatched = |state: &mut State| {
            let message = Msg::AccessChecked {
                check: 1,
                is_refused: false,
                version: None,
                key_changed: Some(rdx_session::pins::Kept::Readable),
            };
            update(state, message)
        };
        let [_, (words, fatal)] = refusal_reports();
        let (mut state, _) = ended_join(&words, fatal);
        assert_eq!(mismatched(&mut state), disconnect_effect());
        let whole = format!("{} {said}", messages::CONNECTION_FAILED);
        assert_eq!(notice(&state), whole);
        assert_eq!(state.devices.items[0].status, StatusKind::Available);

        let (mut state, _) = held_window(&words);
        assert!(mismatched(&mut state).is_empty());
        assert!(matches!(&state.session, Session::Failed { message } if *message == said));
        assert_ne!(state.devices.items[0].status, StatusKind::NotAllowed);
    }

    /// A pinned host that did not prove its saved key and whose signed build report shows the
    /// same protocol numbers keeps the saved-key sentence, with `/forget-key`, and the builds
    /// follow it, as `rdx join` says it. Builds over other protocol numbers are the whole
    /// reason and replace it, since only the saved key's signature made the report believed.
    #[test]
    fn a_saved_key_that_was_not_proved_stays_before_builds_over_the_same_protocol_numbers() {
        use rdx_words::update::{Apart, Cause, Older};
        let address = row_address().ip();
        let key = format!("Reached Synthetic host, but it did not prove to be the host whose key this computer saved, it is not the device you meant, or it runs another RDX version (/update {address}). If RDX's pairing storage on that computer was reset, clear the saved key with /forget-key {address}, and join again.");
        let apart = format!("Synthetic host runs an older RDX build (abc) than this computer (def). Builds that differ may not connect. Update it with `/update {address}`.");
        let older = format!("Synthetic host runs an older RDX build (abc) than this computer (def). Update it with `/update {address}`.");
        for (cause, said) in [
            (Cause::Apart(Apart::HostOlder), format!("{key} {apart}")),
            (Cause::Older(Older::Host), older),
        ] {
            let checked = |state: &mut State| {
                let version = Some(crate::update::Finding {
                    cause,
                    host: "abc".into(),
                    this: "def".into(),
                });
                let message = Msg::AccessChecked {
                    check: 1,
                    is_refused: false,
                    version,
                    key_changed: Some(rdx_session::pins::Kept::Readable),
                };
                update(state, message)
            };
            let [_, (words, fatal)] = refusal_reports();
            let (mut state, _) = ended_join(&words, fatal);
            assert_eq!(checked(&mut state), disconnect_effect());
            let whole = format!("{} {said}", messages::CONNECTION_FAILED);
            assert_eq!(notice(&state), whole, "{cause:?}");

            let (mut state, _) = held_window(&words);
            assert!(checked(&mut state).is_empty());
            assert!(
                matches!(&state.session, Session::Failed { message } if *message == said),
                "{cause:?}: {:?}",
                state.session
            );
        }
    }

    #[test]
    fn a_host_on_this_network_is_never_asked_and_keeps_the_viewers_words() {
        let [_, (words, fatal)] = refusal_reports();
        let saved = || {
            let mut state = start_state();
            state.devices.items = vec![saved_lan(Some(reachable()))];
            state
        };
        let mut state = saved();
        assert_eq!(key(&mut state, KeyCode::Enter), vec![saved_lan_join()]);
        event(&mut state, SessionEvent::Preparing);
        event(&mut state, SessionEvent::Connecting);
        event(&mut state, SessionEvent::ReasonOrRefusal(words.clone()));
        assert_eq!(notice(&state), words);
        let ended = event(&mut state, SessionEvent::Ended(fatal));
        assert_eq!(ended, disconnect_effect());

        // In a window of its own as well.
        let mut state = saved();
        assert_eq!(key(&mut state, KeyCode::Char('o')).len(), 1);
        event(&mut state, SessionEvent::Preparing);
        let failed = event(&mut state, SessionEvent::FailedOrRefused(words.clone()));
        assert!(failed.is_empty(), "{failed:?}");
        assert!(matches!(&state.session, Session::Failed { message } if *message == words));
    }

    /// A window of its own for the listed Tailscale device that the viewer owner ended with
    /// `words`, which may stand for a refusal. Returns what that asked for.
    fn held_window(words: &str) -> (State, Vec<Effect>) {
        let mut state = listed_state();
        assert_eq!(key(&mut state, KeyCode::Char('o')), listed_join(true));
        event(&mut state, SessionEvent::Preparing);
        event(&mut state, SessionEvent::Connecting);
        let failed = SessionEvent::FailedOrRefused(words.into());
        let effects = event(&mut state, failed);
        (state, effects)
    }

    #[test]
    fn a_window_of_its_own_the_host_refuses_fails_with_the_refusal_and_else_as_before() {
        for (words, _) in refusal_reports() {
            for is_refused in [true, false] {
                let (mut state, effects) = held_window(&words);
                assert_eq!(effects, vec![check_of(1)]);
                assert!(state.session.is_active());
                assert_eq!(doing(&state), CHECKING);
                let said = if is_refused {
                    refusal::NOT_ALLOWED
                } else {
                    words.as_str()
                };
                // Nothing of the window is left to stop: the worker is asked for nothing.
                let unasked = leave_unasked(&["synthetic-node-1"]);
                let expected: Vec<Effect> = is_refused.then_some(unasked).into_iter().collect();
                assert_eq!(checked(&mut state, 1, is_refused), expected);
                assert!(matches!(&state.session, Session::Failed { message } if message == said));
                assert_eq!(ending(&state), format!("Failed after 0.0 s: {said}"));
                assert_eq!(state.log[0].label, "open Synthetic host");
                let is_marked = state.devices.items[0].status == StatusKind::NotAllowed;
                assert_eq!(is_marked, is_refused);
            }
        }
    }

    #[test]
    fn a_window_that_only_waits_for_the_hosts_answer_ends_at_once_when_it_is_closed() {
        let [(words, _), _] = refusal_reports();
        let has_failed = |state: &State| matches!(&state.session, Session::Failed { message } if *message == words);
        // The worker has nothing left to stop, so it is asked for nothing and not waited for.
        let (mut state, _) = held_window(&words);
        assert!(key(&mut state, KeyCode::Char('d')).is_empty());
        assert!(has_failed(&state));
        // The answer that comes later is for nothing that waits.
        assert!(checked(&mut state, 1, true).is_empty());
        assert!(has_failed(&state));

        let (mut state, _) = held_window(&words);
        update(&mut state, Msg::Terminate);
        assert!(state.should_quit && has_failed(&state));

        // A worker that never reports is not waited for longer than the check can take.
        let (mut state, _) = held_window(&words);
        advance(&mut state, refusal::WAIT + Duration::from_secs(6));
        assert!(has_failed(&state));
    }

    #[test]
    fn a_host_that_refused_is_asked_again_by_joining_its_row_and_as_usual_once_it_lets_in() {
        let mut state = listed_state();
        let row = &mut state.devices.items[0];
        (row.status, row.observation) = (StatusKind::NotAllowed, None);
        // The join's own check asks the host again, at every address of its machine.
        let recheck = JoinTarget::Device(device_target("synthetic-node-1", &[row_address()]));
        let join = || vec![Effect::Session(SessionCommand::Join(recheck.clone()))];
        assert_eq!(key(&mut state, KeyCode::Enter), join());
        assert_eq!(state.session.label(), Some("Synthetic host"));
        assert_eq!(state.session_device.as_deref(), Some(LISTED));
        // The status check that join begins with is the host's answer: it still refuses.
        event(&mut state, SessionEvent::Preparing);
        let refused = SessionEvent::Failed(refusal::NOT_ALLOWED.into());
        let unasked = leave_unasked(&["synthetic-node-1"]);
        assert_eq!(event(&mut state, refused), vec![unasked]);
        let said = refusal::NOT_ALLOWED;
        assert!(matches!(&state.session, Session::Failed { message } if message == said));
        assert_eq!(state.devices.items[0].status, StatusKind::NotAllowed);

        // Joined again once its owner allowed this device, it is asked like any other.
        let seq = state.devices.load.begin();
        assert_eq!(key(&mut state, KeyCode::Enter), join());
        event(&mut state, SessionEvent::Preparing);
        event(&mut state, SessionEvent::Connecting);
        event(&mut state, SessionEvent::Opened);
        let shown = event(&mut state, SessionEvent::Connected);
        assert!(shown.contains(&leave_unasked(&[])), "{shown:?}");
        // The device list that was being made meanwhile left the host unasked and lists it
        // as not allowed. The host answered nothing there, so it is not left unasked again.
        let mut rows = state.devices.items.clone();
        (rows[0].status, rows[0].is_answered) = (StatusKind::NotAllowed, false);
        let (warnings, tracked) = (Vec::new(), Some(Tracked::default()));
        let result = Ok(DeviceList {
            rows,
            warnings,
            tracked,
        });
        let landed = update(&mut state, Msg::Devices { seq, result });
        let unasked = leave_unasked(&["synthetic-node-1"]);
        assert!(!landed.contains(&unasked), "{landed:?}");
        assert_eq!(state.devices.items[0].status, StatusKind::Unknown);

        // In a window of its own the viewer is sent to the same address.
        let mut state = listed_state();
        let row = &mut state.devices.items[0];
        (row.status, row.observation) = (StatusKind::NotAllowed, None);
        let is_reopen = false;
        let target = recheck.clone();
        let open = SessionCommand::JoinDirect { target, is_reopen };
        let opened = key(&mut state, KeyCode::Char('o'));
        assert_eq!(opened, vec![Effect::Session(open)]);
    }

    /// The device list of a pass in which the host of the listed machine answered that it
    /// does not allow this device.
    fn list_with_refusal(state: &State) -> Result<DeviceList, String> {
        let mut rows = state.devices.items.clone();
        let row = &mut rows[0];
        (row.status, row.status_label) = (StatusKind::NotAllowed, "Not authorized");
        row.is_answered = true;
        let (warnings, tracked) = (Vec::new(), Some(Tracked::default()));
        Ok(DeviceList {
            rows,
            warnings,
            tracked,
        })
    }

    #[test]
    fn a_refusal_from_before_a_join_got_in_starts_no_wait_when_its_device_list_lands() {
        let unasked = leave_unasked(&["synthetic-node-1"]);
        let ways_in = [
            (KeyCode::Enter, SessionEvent::Connected),
            (KeyCode::Char('o'), SessionEvent::HandedOff),
        ];
        for (open, got_in) in ways_in {
            let mut state = listed_state();
            let row = &mut state.devices.items[0];
            (row.status, row.observation) = (StatusKind::NotAllowed, None);
            // A device list is being made. Its pass asked the host, which refused, and is
            // busy with other machines when the owner allows this device and a join gets in.
            let seq = state.devices.load.begin();
            assert_eq!(key(&mut state, open).len(), 1);
            event(&mut state, SessionEvent::Preparing);
            event(&mut state, SessionEvent::Connecting);
            event(&mut state, SessionEvent::Opened);
            event(&mut state, got_in);
            let result = list_with_refusal(&state);
            let landed = update(&mut state, Msg::Devices { seq, result });
            // The join is the newer answer: its host is asked as usual, and nothing is known
            // of it until then.
            assert!(!landed.contains(&unasked), "{landed:?}");
            assert_eq!(state.devices.items[0].status, StatusKind::Unknown);
            // A pass that began after the join got in asked the host after it.
            let seq = state.devices.load.begin();
            let result = list_with_refusal(&state);
            let landed = update(&mut state, Msg::Devices { seq, result });
            assert_eq!(landed.first(), Some(&unasked), "{landed:?}");
            assert_eq!(state.devices.items[0].status, StatusKind::NotAllowed);
        }
    }
}
