//! The reducer's half of listening: `rdx join --listen` inside the interface. While it is on,
//! a host that becomes available is joined in a managed session: a Tailscale device of the same
//! owner, or a computer on this network. The rules for what is new are the listener's own
//! (`listener/selection.rs`); the Tailscale probes come from `listen_worker.rs`, and the hosts
//! on this network from a watch the session worker keeps for this (`session/listen.rs`).
//!
//! One host that is already trusted is joined at once. Several hosts, or a computer on this
//! network whose identity nothing has checked, are offered in a card first, so an unknown
//! computer can never put a pairing-code prompt on the screen unasked.
use super::app::Effect;
use super::join;
use super::listen_worker::{ListenEvent, ProbeCommand};
use super::model::{DeviceRow, NearbyRow, NearbyTrust, Observation, Tone};
use super::names;
use super::session::{JoinTarget, SessionCommand};
use super::state::{
    Listen, Overlay, PickEntry, PickTarget, PickTrust, PickerCard, ProbeState, SessionLan, State,
    UsedRow, KEY_GUARD,
};
use crate::discovery::{safe_text, Candidate, LanCheck};
use crate::listener::selection::{self, text, Listener};
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use rdx_control::client_owner::SelectionId;
use rdx_control::HostInstance;
use rdx_session::HostIdentity;
use std::time::{Duration, Instant};

// The interface calls listening "auto-join": "listen" read as if this computer were hosting.
// The lines `rdx join --listen` prints (`selection::text`) keep their wording.
const TURNED_ON: &str = "Auto-join is on: this computer will join hosts as they start hosting. It does not host and does not make this computer discoverable. Press w to turn it off.";
const STOPPED: &str =
    "Auto-join is off: this computer no longer joins hosts as they start hosting.";
const STARTED_OVER: &str = "The tracked machines changed, so auto-join starts over: hosts that are available now are skipped.";
const ALREADY_ON: &str = "Auto-join is already on. Press w to turn it off.";
/// The startup check is over, or a card of hosts was skipped.
const WAITING: &str = "Auto-join is waiting for hosts that start hosting.";
/// How long the host of a session the viewer does not keep out of the listening watch is
/// expected to take to report itself available again. The viewer asks each host every three seconds and gives it four to
/// answer, as the network list's own wait for that row assumes.
const USED_ROW_WAIT: Duration = Duration::from_secs(8);

/// `w`, `/autojoin`, `/listen` and `/join --listen`. `want` is None for a toggle.
pub fn toggle(state: &mut State, want: Option<bool>) -> Vec<Effect> {
    let is_on = state.listen.is_some();
    match want.unwrap_or(!is_on) {
        true if is_on => state.notify(ALREADY_ON, Tone::Muted),
        true => turn_on(state),
        false => return turn_off(state),
    }
    Vec::new()
}

/// The watch and the probes are asked for by `sync`, which runs after every message.
fn turn_on(state: &mut State) {
    if let Some((text, tone)) = join::barred(state) {
        return state.notify(text, tone);
    }
    state.listen_runs += 1;
    state.listen = Some(Listen {
        run: state.listen_runs,
        core: Listener::new(selection::State::Baseline),
        has_baseline_ended: false,
        is_watch_ready: false,
        lan: Vec::new(),
        is_lan_partial: false,
        lan_since: None,
        awaits_lan: true,
        used_rows: Vec::new(),
        skipped: Vec::new(),
        dismissals: Vec::new(),
        left: Vec::new(),
    });
    state.notify(TURNED_ON, Tone::Warn);
}

fn turn_off(state: &mut State) -> Vec<Effect> {
    abandon(state);
    state.notify(STOPPED, Tone::Muted);
    let mut effects = vec![Effect::Session(SessionCommand::StopListening)];
    // The worker may be installing the viewer for the watch; that is cancelled with it.
    if state.listen_request.is_some() && !state.session.is_active() {
        effects.push(Effect::Session(SessionCommand::Disconnect));
    }
    effects
}

/// Ends this turn of listening and begins another, whose startup check skips every host that
/// is available now. The probes then look at other machines than this turn began with, and a
/// machine that already hosts must not be joined as if it had just started.
pub fn restart(state: &mut State) -> Vec<Effect> {
    if state.listen.is_none() {
        return Vec::new();
    }
    let effects = turn_off(state);
    turn_on(state);
    // Otherwise the notice says why listening could not be turned on again.
    if state.listen.is_some() {
        state.notify(STARTED_OVER, Tone::Muted);
    }
    effects
}

/// Listening ends without a word: the hosts in an open card are neither joined nor skipped.
pub fn abandon(state: &mut State) {
    state.listen = None;
    if matches!(state.overlay, Some(Overlay::Picker(_))) {
        state.overlay = None;
    }
}

/// Nothing is observed or offered while a session, the card or a quit has the screen.
fn is_held(state: &State) -> bool {
    let is_choosing = matches!(state.overlay, Some(Overlay::Picker(_)));
    state.session.is_active() || is_choosing || state.is_shutting_down()
}

/// Runs after every message: tells the workers what the state now needs of them.
pub fn sync(state: &mut State) -> Vec<Effect> {
    let is_held = is_held(state);
    let mut effects = Vec::new();
    let wanted = match &mut state.listen {
        None => ProbeState::Idle,
        Some(listen) if is_held => {
            // Left out, a host seen now would be offered the moment the session ends, without
            // the check that it is still there. It is observed again once probing resumes.
            listen.core.candidates();
            ProbeState::Paused
        }
        Some(listen) => ProbeState::Running(listen.run),
    };
    if wanted != state.probe {
        state.probe = wanted;
        effects.push(Effect::Listen(probe_command(wanted)));
    }
    effects.extend(request_watch(state));
    effects.extend(dismissals(state));
    effects
}

fn probe_command(wanted: ProbeState) -> ProbeCommand {
    match wanted {
        ProbeState::Idle => ProbeCommand::Idle,
        ProbeState::Paused => ProbeCommand::Pause,
        ProbeState::Running(run) => ProbeCommand::Run { run },
    }
}

/// Asks the worker for the watch once nothing else holds the viewer. One request at a time:
/// the worker may install the viewer for it, and a quit waits for its answer.
fn request_watch(state: &mut State) -> Option<Effect> {
    let listen = state.listen.as_ref()?;
    let is_free = state.listen_request.is_none()
        && !state.session.is_active()
        && !state.is_store_released()
        && !state.is_shutting_down();
    if listen.is_watch_ready || !is_free {
        return None;
    }
    let run = listen.run;
    state.listen_request = Some(run);
    Some(Effect::Session(SessionCommand::Listen { run }))
}

fn dismissals(state: &mut State) -> Vec<Effect> {
    // The worker cannot reach a watch whose connection a viewer runs on, so these wait for
    // the session to end.
    if state.session.is_active() {
        return Vec::new();
    }
    let Some(listen) = &mut state.listen else {
        return Vec::new();
    };
    let dismiss = |selection| Effect::Session(SessionCommand::Dismiss(selection));
    listen.dismissals.drain(..).map(dismiss).collect()
}

/// The current turn of listening, if `run` is it. Reports for an earlier turn are dropped.
fn current(state: &mut State, run: u64) -> Option<&mut Listen> {
    state.listen.as_mut().filter(|listen| listen.run == run)
}

pub fn on_event(state: &mut State, run: u64, event: ListenEvent) {
    let now = state.now;
    let Some(listen) = current(state, run) else {
        return;
    };
    match event {
        ListenEvent::Inventory(nodes) => {
            let nodes = nodes.iter().map(String::as_str);
            listen.core.capture_inventory(nodes);
        }
        ListenEvent::Completed(completion) => {
            // The person left this hosting instance in a session made on this network.
            let left = completion
                .available
                .as_ref()
                .filter(|found| listen.left.contains(&found.host.instance));
            if let Some(found) = left {
                listen.core.suppress(found.host.clone());
            }
            let refused = completion.is_refused.then(|| completion.node.clone());
            listen.core.complete(completion, now);
            // A host that refused this device is left out of the rounds that follow.
            if let Some(node) = refused {
                state.refusing.note(&node, now);
            }
        }
        ListenEvent::RoundEnded => end_baseline(state),
        ListenEvent::Unavailable(text) => state.notify(text, Tone::Warn),
    }
}

/// The first round is over: what was hosting then is skipped, and listening begins.
fn end_baseline(state: &mut State) {
    let Some(listen) = &mut state.listen else {
        return;
    };
    let Some(ended) = listen.core.end_baseline() else {
        return;
    };
    listen.has_baseline_ended = true;
    let mut line = format!("{} {WAITING}", text::skipping(ended.skipped));
    if ended.is_inventory_pending {
        line = format!("{} {line}", text::STARTUP_UNAVAILABLE);
    }
    state.notify(line, Tone::Muted);
}

/// The worker answered the request for the watch.
pub fn on_watch(state: &mut State, run: u64, result: Result<(), String>) {
    if state.listen_request == Some(run) {
        state.listen_request = None;
    }
    let is_session_open = state.session.is_active();
    if state.is_shutting_down() && !is_session_open {
        // The quit was waiting for this answer, and for a host started here to stop.
        return state.finish_shutdown();
    }
    let Some(listen) = current(state, run) else {
        return;
    };
    match result {
        Ok(()) => {
            listen.is_watch_ready = true;
            forget_lan(listen);
        }
        // A join made by hand was queued behind this request, and cancelling that join
        // cancels whatever the worker is doing. Listening was not what the person stopped:
        // `sync` asks again once the session is over, and a watch that cannot start says so
        // then.
        Err(_) if is_session_open => {}
        Err(reason) => {
            abandon(state);
            let reason = safe_text(&reason);
            state.notify(format!("Auto-join could not start: {reason}"), Tone::Bad);
        }
    }
}

/// The watch ended under listening; `sync` asks for another, which counts from when it starts.
pub fn on_lost(state: &mut State, run: u64) {
    let Some(listen) = current(state, run) else {
        return;
    };
    listen.is_watch_ready = false;
    forget_lan(listen);
    prune_picker(state);
}

/// What the watch said no longer holds; nothing is offered until it reports again. Rows still
/// to be dismissed were rows of that watch.
fn forget_lan(listen: &mut Listen) {
    listen.lan.clear();
    listen.skipped.clear();
    listen.dismissals.clear();
    listen.lan_since = None;
    listen.awaits_lan = true;
}

/// The hosts on this network the watch offers now, all of them.
pub fn on_lan(state: &mut State, run: u64, rows: Vec<NearbyRow>, is_partial: bool) {
    let now = state.now;
    let is_idle = !state.session.is_active();
    name_used_rows(state);
    let Some(listen) = current(state, run) else {
        return;
    };
    let was_partial = std::mem::replace(&mut listen.is_lan_partial, is_partial);
    listen.lan = without_used_rows(listen, rows, now);
    if is_idle {
        // A report made during a session can still hold the host that is in it.
        listen.awaits_lan = false;
    }
    listen.lan_since = if listen.lan.is_empty() {
        None
    } else {
        Some(listen.lan_since.unwrap_or(now))
    };
    if is_partial && !was_partial {
        state.notify(text::LAN_PARTIAL, Tone::Warn);
    }
    prune_picker(state);
}

/// A host that was left is in no list while its session lasts, so one known only by its saved
/// pairing gets its name here, once the network list reports that pairing again.
fn name_used_rows(state: &mut State) {
    let seen = &state.nearby_seen;
    let Some(listen) = &mut state.listen else {
        return;
    };
    for used in listen
        .used_rows
        .iter_mut()
        .filter(|used| used.name.is_none())
    {
        let listed = seen.iter().find(|row| row.saved == used.handle);
        used.name = listed.map(|row| row.name.clone());
    }
}

/// The viewer keeps a host out of the one watch its session was opened on, and only when the
/// session was made on this network. Any other session's host is reported as new when it
/// becomes available again. The person just left that host: it is skipped, by the name every
/// watch knows it by, for as long as its return is expected.
fn without_used_rows(listen: &mut Listen, rows: Vec<NearbyRow>, now: Instant) -> Vec<NearbyRow> {
    listen.used_rows.retain(|used| now < used.until);
    let is_reported = |selection: &SelectionId| rows.iter().any(|row| row.selection == *selection);
    listen.skipped.retain(is_reported);
    let (used_rows, skipped) = (&listen.used_rows, &listen.skipped);
    let is_used = |row: &NearbyRow| {
        let is_named = |used: &UsedRow| used.name.as_deref() == Some(row.name.as_str());
        skipped.contains(&row.selection) || used_rows.iter().any(is_named)
    };
    let (used, others): (Vec<_>, Vec<_>) = rows.into_iter().partition(is_used);
    for row in used {
        if !listen.skipped.contains(&row.selection) {
            listen.skipped.push(row.selection);
            listen.dismissals.push(row.selection);
        }
    }
    others
}

/// A card's entries on this network that the watch no longer offers cannot be opened.
fn prune_picker(state: &mut State) {
    let Some(Overlay::Picker(card)) = &mut state.overlay else {
        return;
    };
    let lan = state.listen.as_ref().map(|listen| listen.lan.as_slice());
    let is_offered = |entry: &PickEntry| match &entry.target {
        PickTarget::Tailscale(_) => true,
        PickTarget::Lan(selection) => lan
            .unwrap_or_default()
            .iter()
            .any(|row| row.selection == *selection),
    };
    let before = card.entries.len();
    card.entries.retain(is_offered);
    if card.entries.len() != before {
        // The highlight would now point at another host.
        (card.selected, card.offset) = (None, 0);
    }
    if card.entries.is_empty() {
        state.overlay = None;
    }
}

/// The name a host on this network announces, as the network list's watch reports it for the
/// saved pairing `handle`. An installed viewer from before browse mode reports no pairings, so
/// with one there is no name to find.
fn paired_name(state: &State, handle: [u8; 16]) -> Option<String> {
    let listed = |row: &&NearbyRow| row.saved == Some(handle);
    // Not `nearby`: that leaves out the paired computers the Devices list already offers.
    let row = state.nearby_seen.iter().find(listed)?;
    Some(row.name.clone())
}

/// The saved pairing whose check `instance` answered. One hosting instance answers on Tailscale
/// and on this network, so that pairing is the same computer.
fn handle_of(state: &State, instance: &HostInstance) -> Option<[u8; 16]> {
    let answered = |device: &DeviceRow| match &device.lan {
        Some(LanCheck::Reachable {
            handle,
            instance: found,
            ..
        }) if found == instance => Some(*handle),
        _ => None,
    };
    state.devices.items.iter().find_map(answered)
}

/// The hosting instance that last answered the check of the saved pairing `handle`.
fn instance_of(state: &State, handle: [u8; 16]) -> Option<HostInstance> {
    let answered = |device: &DeviceRow| match &device.lan {
        Some(LanCheck::Reachable {
            handle: found,
            instance,
            ..
        }) if *found == handle => Some(instance.clone()),
        _ => None,
    };
    state.devices.items.iter().find_map(answered)
}

/// The saved pairing behind the host the network list's watch reports as `name`.
fn listed_handle(state: &State, name: &str) -> Option<[u8; 16]> {
    let named = |row: &&NearbyRow| row.name == name && row.saved.is_some();
    state.nearby_seen.iter().find(named)?.saved
}

fn row_name(rows: &[NearbyRow], selection: &SelectionId) -> Option<String> {
    let row = rows.iter().find(|row| row.selection == *selection)?;
    Some(row.name.clone())
}

/// What is known of the session's host as it starts. The name is read before the session: a
/// host in a session reports itself in use and leaves every list. A typed LAN address has
/// neither a name nor a pairing that is known here.
fn known_at_start(state: &State, target: &JoinTarget) -> SessionLan {
    let listened = |selection| row_name(&state.listen.as_ref()?.lan, selection);
    let (name, handle, instance) = match target {
        JoinTarget::Observed(selection) => (row_name(&state.nearby, selection), None, None),
        JoinTarget::Listened(selection) => (listened(selection), None, None),
        JoinTarget::SavedLan {
            handle, instance, ..
        } => (None, Some(*handle), Some(instance.clone())),
        JoinTarget::Tailscale { host, .. } => (None, None, Some(host.instance.clone())),
        JoinTarget::SavedHost { handle, .. } => (None, Some(*handle), None),
        // The instance is known once the worker's check names it (`host_known`).
        JoinTarget::Device(_) | JoinTarget::Typed(_) | JoinTarget::TypedLan(_) => {
            (None, None, None)
        }
    };
    let handle = handle.or_else(|| listed_handle(state, name.as_deref()?));
    let known = SessionLan {
        name,
        handle,
        instance,
        run: keeping_run(state, target),
    };
    with_twin(state, known)
}

/// Fills in what the lists say now of the same computer on this network: the saved pairing
/// its hosting instance answered for, and the name that pairing's host announces.
fn with_twin(state: &State, mut lan: SessionLan) -> SessionLan {
    let (handle, instance) = (lan.handle, lan.instance.as_ref());
    lan.handle = handle.or_else(|| handle_of(state, instance?));
    if lan.name.is_none() {
        lan.name = lan.handle.and_then(|handle| paired_name(state, handle));
    }
    lan
}

/// The turn of listening whose watch the viewer will keep the session's host out of. It does
/// that for a session made on this network, on the connection of the watch it was opened on:
/// the listening watch's, except for a row discovered on this network, which only the list's watch
/// can open. A request for the watch that is still being served is served before the join.
fn keeping_run(state: &State, target: &JoinTarget) -> Option<u64> {
    let is_on_listening_watch = matches!(
        target,
        JoinTarget::SavedLan { .. }
            | JoinTarget::Listened(_)
            | JoinTarget::TypedLan(_)
            | JoinTarget::SavedHost { .. }
    );
    let listen = state.listen.as_ref()?;
    is_on_listening_watch.then_some(listen.run)
}

/// A join started, from listening or by hand. A window of its own keeps its host in use; when
/// that host is free again it is new, so nothing is remembered of it.
pub fn session_started(state: &mut State, target: &JoinTarget, is_hand_off: bool) {
    state.session_lan = if is_hand_off {
        SessionLan::default()
    } else {
        known_at_start(state, target)
    };
    let Some(listen) = &mut state.listen else {
        return;
    };
    if let JoinTarget::Listened(selection) = target {
        listen.lan.retain(|row| row.selection != *selection);
    }
    listen.lan_since = None;
    listen.awaits_lan = true;
}

/// The worker looked up which hosting instance a typed Tailscale name is.
pub fn host_known(state: &mut State, host: &HostIdentity) {
    if state.clock.is_hand_off {
        return;
    }
    let mut lan = std::mem::take(&mut state.session_lan);
    lan.instance = Some(host.instance.clone());
    state.session_lan = with_twin(state, lan);
}

/// What is known of the session that just ended.
pub struct Ended {
    pub target: Option<JoinTarget>,
    pub host: Option<HostIdentity>,
    pub lan: SessionLan,
}

/// A session is over, however it ended. Its host is not offered again: the person left it, or
/// it could not be opened. Against Tailscale, a session made there is remembered as the host
/// it named, and one made on this network by its hosting instance. A session joined by a row
/// names no instance, so it is the one the pairing's check named, as the Devices list has it
/// now: that list checks each pairing every fifteen seconds, and before the session it may
/// not have seen this run of the host. An instance from an earlier run names nothing that is
/// still hosting. On this network the viewer keeps the host out of the watch the session was
/// opened on, if that watch is still the one listening reads; its row is then dismissed for
/// good measure, because an open that failed early never reached the viewer. Otherwise the
/// host is skipped by name when it returns.
pub fn session_ended(state: &mut State, ended: Ended) {
    let now = state.now;
    // What the session started with stays: a check made since can only add to it.
    let lan = with_twin(state, ended.lan);
    let checked = || instance_of(state, lan.handle?);
    let instance = lan.instance.clone().or_else(checked);
    let Some(listen) = &mut state.listen else {
        return;
    };
    match (ended.host, instance) {
        (Some(host), _) => listen.core.suppress(host),
        // Made on this network, where nothing names the host's Tailscale node.
        (None, Some(instance)) if !listen.left.contains(&instance) => listen.left.push(instance),
        (None, _) => {}
    }
    // Listening may have been turned off and on again, or have lost its watch, meanwhile.
    let is_kept_out = listen.is_watch_ready && lan.run == Some(listen.run);
    let is_known_here = lan.name.is_some() || lan.handle.is_some();
    match ended.target {
        Some(JoinTarget::Listened(selection)) if is_kept_out => {
            listen.dismissals.push(selection);
        }
        _ if !is_kept_out && is_known_here => {
            let (name, handle, until) = (lan.name, lan.handle, now + USED_ROW_WAIT);
            let used = UsedRow {
                name,
                handle,
                until,
            };
            listen.used_rows.push(used);
        }
        _ => {}
    }
    listen.lan_since = None;
    listen.awaits_lan = true;
}

/// A join ended here later than for the worker: a window of its own that failed, and was
/// kept until its host said whether it had refused (`access`). The worker reported the watch
/// when the window failed, as after every session, but the join still waited then, so that
/// report was not taken for one made after the session. The one listening now waits for
/// would never come: the worker sends the watch again only when it changes. So it is asked
/// to send what it has once more. Nothing is asked for while listening is off.
pub fn report_again(state: &State) -> Vec<Effect> {
    let again = Effect::Session(SessionCommand::ReportListening);
    Vec::from_iter(state.listen.is_some().then_some(again))
}

/// Offers what listening found, once nothing else has the screen and every host that started
/// at about the same time has had the chance to show up.
pub fn on_tick(state: &mut State) -> Vec<Effect> {
    if !is_quiet(state) {
        return Vec::new();
    }
    let now = state.now;
    let twins = lan_twins(state);
    let names = lan_names(state);
    let Some(listen) = &mut state.listen else {
        return Vec::new();
    };
    let has_tailscale = listen.core.is_selecting();
    let has_lan = has_lan(listen);
    let is_lan_settled = listen
        .lan_since
        .is_some_and(|since| now.saturating_duration_since(since) >= selection::COALESCE);
    let is_ready =
        (!has_tailscale || listen.core.selection_ready(now)) && (!has_lan || is_lan_settled);
    if !(has_tailscale || has_lan) || !is_ready {
        return Vec::new();
    }
    let entries = entries(listen, has_lan, &twins, &names);
    offer(state, entries)
}

fn has_lan(listen: &Listen) -> bool {
    !listen.awaits_lan && !listen.is_lan_partial && !listen.lan.is_empty()
}

fn is_quiet(state: &State) -> bool {
    let is_ready = state.listen.as_ref().is_some_and(|l| l.is_watch_ready);
    is_ready
        && join::barred(state).is_none()
        && !state.session.is_active()
        && !state.is_store_released()
        && !state.is_shutting_down()
        // A quit is waiting for its second key, which a session would turn into a disconnect.
        && !state.is_quit_armed()
        && state.overlay.is_none()
}

/// The hosting instance behind each offered row on this network whose saved pairing's check
/// named one.
fn lan_twins(state: &State) -> Vec<(SelectionId, HostInstance)> {
    let twin = |row: &NearbyRow| {
        let instance = instance_of(state, listed_handle(state, &row.name)?)?;
        Some((row.selection, instance))
    };
    let rows = state.listen.iter().flat_map(|listen| &listen.lan);
    rows.filter_map(twin).collect()
}

/// The one saved pairing whose host the network list's watch reports as `name`. None when
/// two saved pairings announce that name: then the name does not say which of them a row is.
fn only_listed_handle(state: &State, name: &str) -> Option<[u8; 16]> {
    let named = |row: &&NearbyRow| row.name == name;
    let mut saved = state
        .nearby_seen
        .iter()
        .filter(named)
        .filter_map(|row| row.saved);
    let handle = saved.next()?;
    saved.all(|other| other == handle).then_some(handle)
}

/// The name of the saved pairing behind each offered row on this network that has one. The
/// card and the session show it in place of what the host announces, as the lists do. The
/// listening watch reports a row by what it announces, and anything on the network can
/// announce a paired host's name: so only a row the viewer itself reports as paired is given
/// a pairing's name, which is private to this computer and reads as trusted.
fn lan_names(state: &State) -> Vec<(SelectionId, String)> {
    let is_behind = |device: &&DeviceRow, handle: [u8; 16]| matches!(&device.lan, Some(LanCheck::Reachable { handle: found, .. }) if *found == handle);
    let named = |row: &NearbyRow| {
        let handle = only_listed_handle(state, &row.name)?;
        let mut devices = state.devices.items.iter();
        let device = devices.find(|device| is_behind(device, handle))?;
        Some((row.selection, names::of_device(state, device)?))
    };
    let rows = state.listen.iter().flat_map(|listen| &listen.lan);
    let paired = rows.filter(|row| row.trust == NearbyTrust::Paired);
    paired.filter_map(named).collect()
}

/// What is offered now. A computer found over Tailscale and on this network at once is one
/// host: it is offered once, over Tailscale.
fn entries(
    listen: &mut Listen,
    has_lan: bool,
    twins: &[(SelectionId, HostInstance)],
    names: &[(SelectionId, String)],
) -> Vec<PickEntry> {
    let candidates = listen.core.candidates();
    let is_found =
        |instance: &HostInstance| candidates.iter().any(|c| c.host.instance == *instance);
    let is_twin = |row: &NearbyRow| {
        let is_row = |(selection, instance): &(SelectionId, HostInstance)| {
            *selection == row.selection && is_found(instance)
        };
        twins.iter().any(is_row)
    };
    let offered = |row: &&NearbyRow| has_lan && !is_twin(row);
    let named = |row: &NearbyRow| {
        let saved = names
            .iter()
            .find(|(selection, _)| *selection == row.selection);
        lan_entry(row, saved.map(|(_, name)| name.as_str()))
    };
    let lan: Vec<PickEntry> = listen.lan.iter().filter(offered).map(named).collect();
    let tailscale = candidates.into_iter().map(tailscale_entry);
    tailscale.chain(lan).collect()
}

fn tailscale_entry(candidate: Candidate) -> PickEntry {
    let (host, address) = (candidate.host, candidate.address);
    PickEntry {
        label: join::label_for(&candidate.name),
        trust: PickTrust::Tailscale,
        target: PickTarget::Tailscale(Observation { host, address }),
    }
}

fn lan_entry(row: &NearbyRow, pairing_name: Option<&str>) -> PickEntry {
    PickEntry {
        label: join::label_for(pairing_name.unwrap_or(&row.name)),
        trust: match row.trust {
            NearbyTrust::Paired => PickTrust::PairedLan,
            NearbyTrust::Unverified => PickTrust::UnverifiedLan,
        },
        target: PickTarget::Lan(row.selection),
    }
}

fn offer(state: &mut State, mut entries: Vec<PickEntry>) -> Vec<Effect> {
    let is_trusted_single =
        matches!(entries.as_slice(), [only] if only.trust != PickTrust::UnverifiedLan);
    if is_trusted_single {
        return connect(state, entries.remove(0));
    }
    state.overlay = Some(Overlay::Picker(PickerCard {
        entries,
        selected: None,
        offset: 0,
        opened_at: state.now,
    }));
    Vec::new()
}

fn connect(state: &mut State, entry: PickEntry) -> Vec<Effect> {
    let target = match entry.target {
        PickTarget::Tailscale(Observation { host, address }) => {
            JoinTarget::Tailscale { address, host }
        }
        PickTarget::Lan(selection) => JoinTarget::Listened(selection),
    };
    let line = match entry.trust {
        PickTrust::UnverifiedLan => text::unverified(&entry.label),
        PickTrust::Tailscale | PickTrust::PairedLan => text::connecting(&entry.label),
    };
    let effects = join::start_listened(state, target, entry.label);
    if state.session.is_active() {
        state.notify(line, Tone::Muted);
    }
    effects
}

/// A key while the card is open. A digit or an arrow only moves the highlight; Enter joins the
/// highlighted host, and Esc or `q` skips every host in the card for good, as `q` does in the
/// listener's own picker.
pub fn picker_key(state: &mut State, mut card: PickerCard, key: KeyEvent) -> Vec<Effect> {
    if state.now < card.opened_at + KEY_GUARD {
        state.overlay = Some(Overlay::Picker(card));
        return Vec::new();
    }
    let count = card.entries.len();
    match (key.code, card.selected) {
        (KeyCode::Esc | KeyCode::Char('q'), _) => {
            skip(state, card);
            return Vec::new();
        }
        (KeyCode::Enter, Some(index)) if index < count => {
            return connect(state, card.entries.remove(index));
        }
        (KeyCode::Char(digit @ '1'..='9'), _) => {
            let index = usize::from(digit as u8 - b'1');
            if index < count {
                card.select(index);
            }
        }
        (KeyCode::Up | KeyCode::Char('k'), at) => {
            card.select(at.map_or(0, |index| index.saturating_sub(1)))
        }
        (KeyCode::Down | KeyCode::Char('j'), at) => card.select(at.map_or(0, |index| index + 1)),
        _ => {}
    }
    state.overlay = Some(Overlay::Picker(card));
    Vec::new()
}

fn skip(state: &mut State, card: PickerCard) {
    let now = state.now;
    let Some(listen) = &mut state.listen else {
        return;
    };
    for entry in card.entries {
        match entry.target {
            PickTarget::Tailscale(observation) => listen.core.suppress(observation.host),
            PickTarget::Lan(selection) => {
                listen.lan.retain(|row| row.selection != selection);
                // An answer the viewer gave before it hears of this can still hold the row.
                listen.skipped.push(selection);
                listen.dismissals.push(selection);
            }
        }
    }
    // The hosts that are left were not in the card, so they have not waited together.
    listen.lan_since = (!listen.lan.is_empty()).then_some(now);
    state.notify(WAITING, Tone::Muted);
}

/// The header chip: a glyph, a word and a tone, so the state never relies on colour alone.
pub fn chip(state: &State) -> Option<(&'static str, &'static str, Tone)> {
    let listen = state.listen.as_ref()?;
    let is_choosing = matches!(state.overlay, Some(Overlay::Picker(_)));
    let is_waiting = is_choosing || listen.core.is_selecting() || has_lan(listen);
    Some(if !listen.is_watch_ready || !listen.has_baseline_ended {
        ("◌", "checking", Tone::Muted)
    } else if is_held(state) && !is_choosing {
        ("◌", "paused", Tone::Muted)
    } else if is_waiting {
        ("◐", "host waiting", Tone::Warn)
    } else {
        // Not the tone of something that is well: it opens viewer windows by itself.
        ("●", "ON", Tone::Warn)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::ProbeCompletion;
    use crate::installed_viewer::policy;
    use crate::tui::app::{init, update, Msg, QUIT_WINDOW};
    use crate::tui::model::{SourceKind, StatusKind};
    use crate::tui::session::{SecretCode, SessionEvent};
    use crate::tui::state::{Reload, RunningCommand, Session};
    use ratatui::crossterm::event::KeyModifiers;
    use ratatui::layout::Size;
    use rdx_control::client_owner::wire::PairingCode;
    use rdx_control::ViewerOutcome;
    use std::net::{Ipv4Addr, SocketAddr};

    const RUN: u64 = 1;
    const SETTLED: Duration = Duration::from_millis(400);
    const STOPPED_SESSION: SessionEvent =
        SessionEvent::Stopped(ViewerOutcome::IntentionalDisconnect);

    fn chord(state: &mut State, code: KeyCode, modifiers: KeyModifiers) -> Vec<Effect> {
        let at = state.now;
        let key = KeyEvent::new(code, modifiers);
        update(state, Msg::Key { key, at })
    }

    fn key(state: &mut State, code: KeyCode) -> Vec<Effect> {
        chord(state, code, KeyModifiers::NONE)
    }

    fn advance(state: &mut State, by: Duration) -> Vec<Effect> {
        let now = state.now + by;
        update(state, Msg::Tick(now))
    }

    fn notice(state: &State) -> &str {
        &state.notice.as_ref().expect("a notice").text
    }

    fn probe(event: ListenEvent) -> Msg {
        Msg::Listen { run: RUN, event }
    }

    fn host(node: &str, instance: char) -> HostIdentity {
        HostIdentity {
            node: node.into(),
            instance: instance.to_string().repeat(64).parse().unwrap(),
        }
    }

    /// A probe that found `node` hosting as `instance`.
    fn seen(state: &mut State, node: &str, instance: char) {
        let available = Some(Candidate {
            address: "192.0.2.1:49379".parse().unwrap(),
            name: format!("Synthetic {node}"),
            host: host(node, instance),
        });
        let node = node.into();
        let completion = ProbeCompletion {
            node,
            available,
            is_refused: false,
        };
        update(state, probe(ListenEvent::Completed(completion)));
    }

    fn row(index: u8, trust: NearbyTrust) -> NearbyRow {
        NearbyRow {
            selection: SelectionId::from_bytes([index; 32]),
            name: format!("Synthetic nearby {index}"),
            trust,
            saved: None,
        }
    }

    #[test]
    fn a_host_that_refuses_a_listening_probe_is_left_out_of_the_rounds_that_follow() {
        let mut state = listening();
        let completion = ProbeCompletion {
            node: "one".into(),
            available: None,
            is_refused: true,
        };
        let effects = update(&mut state, probe(ListenEvent::Completed(completion)));
        let unasked = Effect::LeaveUnasked(vec!["one".into()]);
        assert_eq!(effects.first(), Some(&unasked), "{effects:?}");
        // A probe that only failed leaves its machine in the rounds.
        let mut state = listening();
        let completion = ProbeCompletion {
            node: "one".into(),
            available: None,
            is_refused: false,
        };
        let effects = update(&mut state, probe(ListenEvent::Completed(completion)));
        assert!(!effects.contains(&unasked), "{effects:?}");
    }

    fn lan(state: &mut State, rows: Vec<NearbyRow>) -> Vec<Effect> {
        let is_partial = false;
        let run = RUN;
        update(
            state,
            Msg::ListenLan {
                run,
                rows,
                is_partial,
            },
        )
    }

    fn session(command: SessionCommand) -> Effect {
        Effect::Session(command)
    }

    fn tailscale_join(node: &str, instance: char) -> Effect {
        session(SessionCommand::Join(JoinTarget::Tailscale {
            address: "192.0.2.1:49379".parse().unwrap(),
            host: host(node, instance),
        }))
    }

    fn listened_join(index: u8) -> Effect {
        let selection = SelectionId::from_bytes([index; 32]);
        session(SessionCommand::Join(JoinTarget::Listened(selection)))
    }

    fn dismissal(index: u8) -> Effect {
        let selection = SelectionId::from_bytes([index; 32]);
        session(SessionCommand::Dismiss(selection))
    }

    const PAUSED: Effect = Effect::Listen(ProbeCommand::Pause);
    const RESUMED: Effect = Effect::Listen(ProbeCommand::Run { run: RUN });

    /// Listening just turned on: the watch and the first round are still on their way.
    fn turned_on() -> State {
        let (mut state, _) = init(Instant::now(), Size::new(80, 24));
        state.is_join_available = true;
        let effects = key(&mut state, KeyCode::Char('w'));
        let watch = session(SessionCommand::Listen { run: RUN });
        assert_eq!(effects, vec![RESUMED, watch]);
        state
    }

    /// Listening with its watch running and a startup check that found nothing hosting.
    fn listening() -> State {
        let mut state = turned_on();
        let result = Ok(());
        update(&mut state, Msg::ListenWatch { run: RUN, result });
        update(&mut state, probe(ListenEvent::Inventory(Vec::new())));
        update(&mut state, probe(ListenEvent::RoundEnded));
        state
    }

    fn picker(state: &State) -> &PickerCard {
        match &state.overlay {
            Some(Overlay::Picker(card)) => card,
            other => panic!("no picker: {other:?}"),
        }
    }

    /// How many hosts the card offers once `wait` has passed.
    fn picker_after(state: &mut State, wait: Duration) -> usize {
        advance(state, wait);
        picker(state).entries.len()
    }

    fn end_session(state: &mut State) -> Vec<Effect> {
        update(state, Msg::Session(STOPPED_SESSION))
    }

    #[test]
    fn w_turns_listening_on_and_off_and_a_build_that_cannot_join_refuses() {
        let mut state = turned_on();
        assert_eq!(notice(&state), TURNED_ON);
        // The CLI's spelling never turns it off.
        assert!(toggle(&mut state, Some(true)).is_empty());
        assert!(state.listen.is_some());
        let effects = key(&mut state, KeyCode::Char('w'));
        let stop = session(SessionCommand::StopListening);
        // The worker may be installing the viewer for the watch, so that is cancelled too.
        let cancel = session(SessionCommand::Disconnect);
        let idle = Effect::Listen(ProbeCommand::Idle);
        assert_eq!(effects, vec![stop, cancel, idle]);
        assert!(state.listen.is_none());
        assert_eq!(notice(&state), STOPPED);

        let (mut state, _) = init(Instant::now(), Size::new(80, 24));
        state.is_join_available = false;
        assert!(key(&mut state, KeyCode::Char('w')).is_empty());
        assert!(state.listen.is_none());
        assert_eq!(notice(&state), "Joining is not available in this build.");
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-app-catalog")
    ))]
    #[test]
    fn the_palette_toggles_auto_join_under_both_names_and_says_what_it_does_not_do() {
        let command = |state: &mut State, input: &str| {
            key(state, KeyCode::Char('/'));
            for c in input.chars() {
                key(state, KeyCode::Char(c));
            }
            key(state, KeyCode::Enter)
        };
        for name in ["autojoin", "listen"] {
            let (mut state, _) = init(Instant::now(), Size::new(60, 16));
            state.is_join_available = true;
            command(&mut state, name);
            assert!(state.listen.is_some(), "{name}");
            let on = notice(&state);
            for needle in [
                "Auto-join is on: this computer will join hosts as they start hosting.",
                "It does not host and does not make this computer discoverable.",
            ] {
                assert!(on.contains(needle), "{needle:?} missing: {on}");
            }
            // Even the smallest window shows it to its last word, which is how to undo it.
            let rows = crate::tui::ui::layout::notice_lines(on, 60, state.notice_room());
            assert!(rows.last().unwrap().ends_with("Press w to turn it off."));
            let effects = command(&mut state, name);
            assert!(state.listen.is_none(), "{name}");
            assert!(effects.contains(&session(SessionCommand::StopListening)));
            assert!(notice(&state).starts_with("Auto-join is off"), "{name}");
        }
    }

    #[test]
    fn a_host_that_was_hosting_at_the_start_is_never_offered_and_its_restart_is_joined() {
        let mut state = turned_on();
        update(
            &mut state,
            Msg::ListenWatch {
                run: RUN,
                result: Ok(()),
            },
        );
        update(
            &mut state,
            probe(ListenEvent::Inventory(vec!["one".into()])),
        );
        seen(&mut state, "one", 'a');
        update(&mut state, probe(ListenEvent::RoundEnded));
        assert!(notice(&state).starts_with("Skipping 1 hosting instances available at startup."));
        seen(&mut state, "one", 'a');
        assert!(advance(&mut state, SETTLED).is_empty());
        assert_eq!(state.overlay, None);

        seen(&mut state, "one", 'b');
        // Hosts that start together are offered together, so the first waits a moment.
        assert!(advance(&mut state, Duration::from_millis(100)).is_empty());
        let effects = advance(&mut state, SETTLED);
        assert_eq!(effects, vec![tailscale_join("one", 'b'), PAUSED]);
        assert_eq!(notice(&state), "Connecting to Synthetic one…");
        assert!(matches!(&state.session, Session::Preparing { label } if label == "Synthetic one"));
        // A join nobody pressed a key for shows its steps like one made by hand.
        assert_eq!(joining(&state), Some("Synthetic one"));
    }

    /// The computer the progress line of a join names, while a join is in progress.
    fn joining(state: &State) -> Option<&str> {
        crate::tui::progress::shown(state).map(|shown| shown.label)
    }

    #[test]
    fn several_new_hosts_open_a_card_that_ignores_early_keys_and_joins_only_on_enter() {
        let mut state = listening();
        seen(&mut state, "one", 'a');
        seen(&mut state, "two", 'a');
        assert_eq!(advance(&mut state, SETTLED), vec![PAUSED]);
        assert_eq!(picker(&state).entries.len(), 2);
        // Typed before the card could be read: neither a choice nor a skip.
        for early in [KeyCode::Char('1'), KeyCode::Enter, KeyCode::Esc] {
            assert!(key(&mut state, early).is_empty());
        }
        assert_eq!(picker(&state).selected, None);
        advance(&mut state, KEY_GUARD);
        assert!(key(&mut state, KeyCode::Enter).is_empty());
        assert!(key(&mut state, KeyCode::Char('2')).is_empty());
        assert_eq!(picker(&state).selected, Some(1));
        assert!(matches!(state.session, Session::Idle));
        assert_eq!(
            key(&mut state, KeyCode::Enter),
            vec![tailscale_join("two", 'a')]
        );
        assert_eq!(state.overlay, None);
        assert_eq!(joining(&state), Some("Synthetic two"));

        // The host that was not chosen is offered again once the session is over.
        assert_eq!(end_session(&mut state), vec![RESUMED]);
        seen(&mut state, "two", 'a');
        seen(&mut state, "one", 'a');
        let effects = advance(&mut state, SETTLED);
        assert_eq!(effects, vec![tailscale_join("one", 'a'), PAUSED]);
    }

    #[test]
    fn skipping_the_card_never_offers_its_hosts_again() {
        let mut state = listening();
        seen(&mut state, "one", 'a');
        lan(&mut state, vec![row(3, NearbyTrust::Paired)]);
        advance(&mut state, SETTLED);
        assert_eq!(picker(&state).entries.len(), 2);
        advance(&mut state, KEY_GUARD);
        assert_eq!(key(&mut state, KeyCode::Esc), vec![RESUMED, dismissal(3)]);
        assert_eq!(state.overlay, None);
        assert_eq!(notice(&state), WAITING);
        seen(&mut state, "one", 'a');
        // An answer the viewer gave before it heard of the skip still holds the row.
        assert!(lan(&mut state, vec![row(3, NearbyTrust::Paired)]).is_empty());
        assert!(advance(&mut state, SETTLED).is_empty());
        assert_eq!(state.overlay, None);
    }

    #[test]
    fn a_session_however_it_ended_keeps_its_host_from_being_offered_again() {
        let mut state = listening();
        seen(&mut state, "one", 'a');
        advance(&mut state, SETTLED);
        assert_eq!(end_session(&mut state), vec![RESUMED]);
        seen(&mut state, "one", 'a');
        assert!(advance(&mut state, SETTLED).is_empty());

        // An automatic open that fails keeps listening, without that hosting instance.
        seen(&mut state, "one", 'b');
        advance(&mut state, SETTLED);
        let failed = SessionEvent::Failed("The host connection failed.".into());
        assert_eq!(update(&mut state, Msg::Session(failed)), vec![RESUMED]);
        assert!(state.listen.is_some());
        seen(&mut state, "one", 'b');
        assert!(advance(&mut state, SETTLED).is_empty());

        // A typed name is known by its hosting instance only once the worker has looked it up.
        join::join_typed(&mut state, "synthetic-two".into());
        update(
            &mut state,
            Msg::Session(SessionEvent::Target(host("two", 'a'))),
        );
        end_session(&mut state);
        seen(&mut state, "two", 'a');
        assert!(advance(&mut state, SETTLED).is_empty());
        seen(&mut state, "two", 'b');
        let effects = advance(&mut state, SETTLED);
        assert_eq!(effects, vec![tailscale_join("two", 'b'), PAUSED]);
    }

    #[test]
    fn a_paired_host_on_this_network_is_joined_and_an_unverified_one_waits_for_enter() {
        let mut state = listening();
        lan(&mut state, vec![row(3, NearbyTrust::Paired)]);
        assert!(advance(&mut state, Duration::from_millis(100)).is_empty());
        assert_eq!(advance(&mut state, SETTLED), vec![listened_join(3), PAUSED]);
        assert_eq!(notice(&state), "Connecting to Synthetic nearby 3…");
        // The row is dismissed for good measure: an open that failed early never reached
        // the viewer, which is what keeps a joined host out of the watch.
        assert_eq!(end_session(&mut state), vec![RESUMED, dismissal(3)]);

        lan(&mut state, vec![row(4, NearbyTrust::Unverified)]);
        advance(&mut state, SETTLED);
        assert!(matches!(state.session, Session::Idle));
        assert_eq!(picker(&state).entries.len(), 1);
        advance(&mut state, KEY_GUARD);
        key(&mut state, KeyCode::Down);
        assert_eq!(key(&mut state, KeyCode::Enter), vec![listened_join(4)]);
        assert_eq!(
            notice(&state),
            "Unverified LAN host Synthetic nearby 4 appeared."
        );
    }

    #[test]
    fn what_the_watch_said_before_a_session_is_not_offered_until_it_reports_again() {
        let mut state = listening();
        let rows = vec![row(3, NearbyTrust::Paired), row(4, NearbyTrust::Paired)];
        lan(&mut state, rows);
        advance(&mut state, SETTLED);
        advance(&mut state, KEY_GUARD);
        key(&mut state, KeyCode::Char('1'));
        assert_eq!(key(&mut state, KeyCode::Enter), vec![listened_join(3)]);
        // A report made during the session may still rest on what the hosts said before it.
        lan(&mut state, vec![row(4, NearbyTrust::Paired)]);
        end_session(&mut state);
        assert!(advance(&mut state, Duration::from_secs(2)).is_empty());
        assert_eq!(state.overlay, None);

        lan(&mut state, vec![row(4, NearbyTrust::Paired)]);
        assert_eq!(advance(&mut state, SETTLED), vec![listened_join(4), PAUSED]);
    }

    /// Listening, with a Tailscale device opened in a window of its own that the viewer
    /// ended for a reason a refusal hides behind: nothing of the window is left, and the
    /// join waits for its host's answer.
    fn window_waiting_for_its_host() -> State {
        let mut state = listening();
        state.devices.items = vec![tailscale_device(host("one", 'a'))];
        key(&mut state, KeyCode::Char('o'));
        update(&mut state, Msg::Session(SessionEvent::Preparing));
        update(&mut state, Msg::Session(SessionEvent::Connecting));
        let failed = SessionEvent::FailedOrRefused("Synthetic failure.".into());
        let held = update(&mut state, Msg::Session(failed));
        assert!(matches!(held[..], [Effect::CheckAccess { .. }]), "{held:?}");
        state
    }

    #[test]
    fn a_window_that_waited_for_its_hosts_answer_has_the_watch_reported_again_when_it_ends() {
        let answered = |state: &mut State| {
            let (check, is_refused, version) = (1, false, None);
            update(
                state,
                Msg::AccessChecked {
                    check,
                    is_refused,
                    version,
                    key_changed: None,
                },
            )
        };
        let closed = |state: &mut State| key(state, KeyCode::Char('d'));
        let ends: [fn(&mut State) -> Vec<Effect>; 2] = [answered, closed];
        for end in ends {
            let mut state = window_waiting_for_its_host();
            // The worker has no session any more and reports the watch, as after every
            // session. Here the join still waits, so this is not taken for a report made
            // after it, and the worker sends nothing more while the watch stays as it is.
            lan(&mut state, vec![row(3, NearbyTrust::Paired)]);
            let again = session(SessionCommand::ReportListening);
            assert_eq!(end(&mut state), vec![again, RESUMED]);
            assert!(advance(&mut state, SETTLED).is_empty());
            // What the worker then says again is offered.
            lan(&mut state, vec![row(3, NearbyTrust::Paired)]);
            assert_eq!(advance(&mut state, SETTLED), vec![listened_join(3), PAUSED]);
        }
    }

    #[test]
    fn an_incomplete_view_of_the_network_offers_nothing_and_says_so_once() {
        let mut state = listening();
        let partial = |state: &mut State| {
            let (rows, is_partial) = (Vec::new(), true);
            let report = Msg::ListenLan {
                run: RUN,
                rows,
                is_partial,
            };
            update(state, report);
        };
        partial(&mut state);
        assert_eq!(notice(&state), text::LAN_PARTIAL);
        state.notice = None;
        partial(&mut state);
        assert!(state.notice.is_none());
        assert!(advance(&mut state, SETTLED).is_empty());
    }

    #[test]
    fn reports_for_an_earlier_turn_of_listening_change_nothing() {
        let mut state = turned_on();
        key(&mut state, KeyCode::Char('w'));
        // The first turn's watch is still unanswered, so the second waits for that answer.
        let again = key(&mut state, KeyCode::Char('w'));
        assert_eq!(again, vec![Effect::Listen(ProbeCommand::Run { run: 2 })]);
        seen(&mut state, "one", 'a');
        update(&mut state, probe(ListenEvent::RoundEnded));
        lan(&mut state, vec![row(3, NearbyTrust::Paired)]);
        let listen = state.listen.as_ref().unwrap();
        assert!(!listen.has_baseline_ended && listen.lan.is_empty());

        let result = Err("Connection cancelled.".into());
        let effects = update(&mut state, Msg::ListenWatch { run: RUN, result });
        assert_eq!(effects, vec![session(SessionCommand::Listen { run: 2 })]);
        assert!(state.listen.is_some());
        assert_eq!(notice(&state), TURNED_ON);
    }

    #[test]
    fn a_watch_that_could_not_start_turns_listening_off_with_the_reason() {
        let mut state = turned_on();
        let result = Err("The viewer could not be \u{1b}[31mstarted.".into());
        let effects = update(&mut state, Msg::ListenWatch { run: RUN, result });
        assert_eq!(effects, vec![Effect::Listen(ProbeCommand::Idle)]);
        assert!(state.listen.is_none());
        let expected = "Auto-join could not start: The viewer could not be [31mstarted.";
        assert_eq!(notice(&state), expected);
    }

    #[test]
    fn an_offer_waits_behind_a_card_and_a_lost_watch_is_asked_for_again_once_the_store_is_free() {
        let mut state = listening();
        key(&mut state, KeyCode::Char('?'));
        seen(&mut state, "one", 'a');
        assert!(advance(&mut state, SETTLED).is_empty());
        assert_eq!(state.overlay, Some(Overlay::Help));
        key(&mut state, KeyCode::Esc);
        let effects = advance(&mut state, Duration::from_millis(100));
        assert_eq!(effects, vec![tailscale_join("one", 'a'), PAUSED]);
        end_session(&mut state);

        // A forget pauses every watch so the viewer lets go of the saved pairings.
        let label = "forget a1b2c3d4e5f6".into();
        let reload = Reload::PairingsReleasingStore;
        state.running = Some(RunningCommand { label, reload });
        assert!(update(&mut state, Msg::ListenLost { run: RUN }).is_empty());
        seen(&mut state, "two", 'a');
        assert!(advance(&mut state, SETTLED).is_empty());
        state.running = None;
        let effects = advance(&mut state, Duration::from_millis(100));
        assert_eq!(effects, vec![session(SessionCommand::Listen { run: RUN })]);
    }

    #[test]
    fn a_quit_while_the_viewer_is_started_for_listening_waits_for_the_worker_or_the_deadline() {
        let quit = |state: &mut State| {
            chord(state, KeyCode::Char('c'), KeyModifiers::CONTROL);
            chord(state, KeyCode::Char('c'), KeyModifiers::CONTROL)
        };
        let mut state = turned_on();
        assert_eq!(
            quit(&mut state),
            vec![session(SessionCommand::Shutdown), PAUSED]
        );
        assert!(state.is_shutting_down() && !state.should_quit);
        let result = Err("Connection cancelled.".into());
        update(&mut state, Msg::ListenWatch { run: RUN, result });
        assert!(state.should_quit);
        assert_eq!(state.exit_error, None);

        let mut state = turned_on();
        quit(&mut state);
        advance(&mut state, policy::DRAIN_DEADLINE - Duration::from_secs(1));
        assert!(!state.should_quit);
        advance(&mut state, policy::DRAIN_DEADLINE);
        assert!(state.should_quit);

        // With the watch running there is nothing to wait for.
        let mut state = listening();
        quit(&mut state);
        assert!(state.should_quit);

        // A lost terminal or a signal waits the same way; the loop asks `has_viewer_work`
        // before it gives up on a terminal it can no longer draw to.
        let mut state = turned_on();
        let effects = update(&mut state, Msg::Terminate);
        assert_eq!(effects, vec![session(SessionCommand::Shutdown), PAUSED]);
        assert!(state.has_viewer_work() && !state.should_quit);
        let result = Err("Connection cancelled.".into());
        update(&mut state, Msg::ListenWatch { run: RUN, result });
        assert!(state.should_quit && !state.has_viewer_work());
    }

    #[test]
    fn a_failed_worker_waits_for_the_viewer_start_unless_the_one_starting_it_is_what_failed() {
        // Another thread died while the session worker may be installing the viewer.
        let mut state = turned_on();
        let effects = update(&mut state, Msg::WorkerFailed("synthetic".into()));
        assert_eq!(effects, vec![session(SessionCommand::Shutdown), PAUSED]);
        assert!(!state.should_quit);
        let result = Err("Connection cancelled.".into());
        update(&mut state, Msg::ListenWatch { run: RUN, result });
        assert!(state.should_quit);
        assert_eq!(state.failure.as_deref(), Some("synthetic"));

        // The session worker itself died: it installs nothing and will never answer.
        let mut state = turned_on();
        let effects = update(&mut state, Msg::SessionWorkerFailed("synthetic".into()));
        assert_eq!(effects, vec![Effect::Listen(ProbeCommand::Idle)]);
        assert!(state.should_quit && !state.has_viewer_work());
        assert_eq!(state.failure.as_deref(), Some("synthetic"));
    }

    #[test]
    fn nothing_is_joined_while_a_quit_waits_for_its_second_key() {
        let ctrl_c = |state: &mut State| chord(state, KeyCode::Char('c'), KeyModifiers::CONTROL);
        let mut state = listening();
        seen(&mut state, "one", 'a');
        ctrl_c(&mut state);
        // A session opened now would turn the confirming key into a disconnect.
        assert!(advance(&mut state, SETTLED).is_empty());
        assert!(matches!(state.session, Session::Idle));
        ctrl_c(&mut state);
        assert!(state.should_quit);

        // A quit that was not confirmed in time holds the host back no longer.
        let mut state = listening();
        seen(&mut state, "one", 'a');
        ctrl_c(&mut state);
        let effects = advance(&mut state, QUIT_WINDOW + Duration::from_millis(100));
        assert_eq!(effects, vec![tailscale_join("one", 'a'), PAUSED]);
    }

    #[test]
    fn a_pairing_code_that_was_asked_for_takes_the_place_of_the_card_nobody_asked_for() {
        let mut state = listening();
        lan(&mut state, vec![row(4, NearbyTrust::Unverified)]);
        advance(&mut state, SETTLED);
        assert_eq!(picker(&state).entries.len(), 1);
        let (shown, _answer) = std::sync::mpsc::channel();
        let code = Box::new(SecretCode(PairingCode::parse(b"ABCD2345").unwrap()));
        let message = Msg::HostCode(crate::tui::host_code::Issue {
            code,
            lan_address: "192.0.2.20".into(),
            expires_in: Duration::from_secs(120),
            qr: None,
            shown,
        });
        update(&mut state, message);
        assert!(matches!(state.overlay, Some(Overlay::HostCode { .. })));
        // The host was not skipped: it is offered again when the code card is closed.
        key(&mut state, KeyCode::Esc);
        advance(&mut state, SETTLED);
        assert_eq!(picker(&state).entries.len(), 1);
    }

    #[test]
    fn a_card_drops_a_host_that_left_the_network_and_closes_when_none_is_left() {
        let mut state = listening();
        let rows = vec![row(3, NearbyTrust::Paired), row(4, NearbyTrust::Paired)];
        lan(&mut state, rows);
        advance(&mut state, SETTLED);
        advance(&mut state, KEY_GUARD);
        key(&mut state, KeyCode::Char('2'));
        lan(&mut state, vec![row(4, NearbyTrust::Paired)]);
        // The highlight is not left on another host than the one it was put on.
        assert_eq!(
            (picker(&state).entries.len(), picker(&state).selected),
            (1, None)
        );
        assert!(key(&mut state, KeyCode::Enter).is_empty());
        assert_eq!(lan(&mut state, Vec::new()), vec![RESUMED]);
        assert_eq!(state.overlay, None);
    }

    #[test]
    fn the_host_of_a_session_joined_from_the_network_list_is_skipped_when_it_returns() {
        let mut state = listening();
        state.nearby = vec![row(7, NearbyTrust::Paired)];
        let observed = JoinTarget::Observed(SelectionId::from_bytes([7; 32]));
        let join = session(SessionCommand::Join(observed));
        assert_eq!(key(&mut state, KeyCode::Enter), vec![join, PAUSED]);
        end_session(&mut state);
        // The listening watch reports the host just left as newly available, under the
        // name the network list gave it and a selection of its own.
        let mut returned = row(9, NearbyTrust::Paired);
        returned.name = "Synthetic nearby 7".into();
        let other = row(8, NearbyTrust::Paired);
        assert_eq!(
            lan(&mut state, vec![returned.clone(), other]),
            vec![dismissal(9)]
        );
        assert_eq!(advance(&mut state, SETTLED), vec![listened_join(8), PAUSED]);
        end_session(&mut state);

        // Later, a host of that name that starts hosting is new like any other.
        advance(&mut state, USED_ROW_WAIT);
        returned.selection = SelectionId::from_bytes([10; 32]);
        assert!(lan(&mut state, vec![returned]).is_empty());
        assert_eq!(
            advance(&mut state, SETTLED),
            vec![listened_join(10), PAUSED]
        );
    }

    /// Joins the paired host discovered on this network as row 7 and leaves it again.
    fn use_listed_row(state: &mut State) {
        state.nearby = vec![row(7, NearbyTrust::Paired)];
        let observed = JoinTarget::Observed(SelectionId::from_bytes([7; 32]));
        let join = session(SessionCommand::Join(observed));
        assert_eq!(key(state, KeyCode::Enter), vec![join, PAUSED]);
        end_session(state);
    }

    #[test]
    fn a_later_session_does_not_end_the_skip_of_a_host_left_before_it() {
        let mut state = listening();
        use_listed_row(&mut state);
        // Before that host is back, listening joins another one.
        seen(&mut state, "one", 'a');
        let effects = advance(&mut state, SETTLED);
        assert_eq!(effects, vec![tailscale_join("one", 'a'), PAUSED]);
        // The host left first returns during this session. The worker cannot dismiss a row
        // while a viewer runs on the watch's connection, so that waits for the session's end.
        let mut returned = row(9, NearbyTrust::Paired);
        returned.name = "Synthetic nearby 7".into();
        assert!(lan(&mut state, vec![returned.clone()]).is_empty());
        advance(&mut state, USED_ROW_WAIT);
        assert_eq!(end_session(&mut state), vec![RESUMED, dismissal(9)]);
        // The watch can report the row once more before the worker has dismissed it.
        assert!(lan(&mut state, vec![returned]).is_empty());
        assert!(advance(&mut state, SETTLED).is_empty());
        assert!(matches!(state.session, Session::Idle));
    }

    #[test]
    fn a_dismissal_that_waited_for_a_session_is_dropped_with_the_watch_it_was_for() {
        let mut state = listening();
        use_listed_row(&mut state);
        seen(&mut state, "one", 'a');
        advance(&mut state, SETTLED);
        let mut returned = row(9, NearbyTrust::Paired);
        returned.name = "Synthetic nearby 7".into();
        assert!(lan(&mut state, vec![returned]).is_empty());
        assert!(update(&mut state, Msg::ListenLost { run: RUN }).is_empty());
        // The next watch names its rows anew, so only that watch is asked for.
        let watch = session(SessionCommand::Listen { run: RUN });
        assert_eq!(end_session(&mut state), vec![RESUMED, watch]);
    }

    fn saved_lan(handle: [u8; 16]) -> JoinTarget {
        JoinTarget::SavedLan {
            route: "192.0.2.7:49379".parse().unwrap(),
            handle,
            instance: "a".repeat(64).parse().unwrap(),
        }
    }

    const PAIRED_NAME: &str = "Synthetic paired";

    /// The network list knows the paired host `handle` by the name it announces. Only that
    /// list's watch reports the saved pairing behind a row.
    fn list_paired(state: &mut State, handle: [u8; 16]) {
        let mut listed = row(7, NearbyTrust::Paired);
        listed.name = PAIRED_NAME.into();
        listed.saved = Some(handle);
        state.is_lan_browse = true;
        state.nearby_seen = vec![listed];
    }

    /// The paired host as the listening watch reports it: by name, never by its saved pairing.
    fn paired_back(index: u8) -> NearbyRow {
        let mut returned = row(index, NearbyTrust::Paired);
        returned.name = PAIRED_NAME.into();
        returned
    }

    fn lan_of(state: &mut State, run: u64, rows: Vec<NearbyRow>) -> Vec<Effect> {
        let is_partial = false;
        update(
            state,
            Msg::ListenLan {
                run,
                rows,
                is_partial,
            },
        )
    }

    fn join_paired_by_hand(state: &mut State, handle: [u8; 16]) {
        list_paired(state, handle);
        join::start_listened(state, saved_lan(handle), PAIRED_NAME.into());
        update(state, Msg::Session(SessionEvent::Connecting));
        update(state, Msg::Session(SessionEvent::Connected));
    }

    /// A state in which the paired host `handle` was joined before listening was turned on
    /// during its session.
    fn turned_on_during_a_session(handle: [u8; 16]) -> State {
        let (mut state, _) = init(Instant::now(), Size::new(80, 24));
        state.is_join_available = true;
        join_paired_by_hand(&mut state, handle);
        key(&mut state, KeyCode::Char('w'));
        state
    }

    /// The watch asked for after that session starts, and reports the host and another one.
    fn watch_reports_the_host_back(state: &mut State) -> Vec<Effect> {
        let result = Ok(());
        update(state, Msg::ListenWatch { run: RUN, result });
        lan(state, vec![paired_back(9), row(8, NearbyTrust::Paired)])
    }

    #[test]
    fn a_paired_host_joined_before_the_listening_watch_existed_is_skipped_when_it_returns() {
        let handle = [5; 16];
        let mut state = turned_on_during_a_session(handle);
        // The watch starts only after the session, so the viewer keeps nothing out of it.
        let watch = session(SessionCommand::Listen { run: RUN });
        assert_eq!(end_session(&mut state), vec![RESUMED, watch]);
        let effects = watch_reports_the_host_back(&mut state);
        assert_eq!(effects, vec![dismissal(9)]);
        assert_eq!(advance(&mut state, SETTLED), vec![listened_join(8), PAUSED]);
    }

    #[test]
    fn a_host_whose_window_was_handed_to_the_viewer_is_new_when_it_is_free_again() {
        let handle = [5; 16];
        let mut state = turned_on_during_a_session(handle);
        join::detach(&mut state);
        end_session(&mut state);
        update(&mut state, Msg::Session(SessionEvent::HandedOff));
        assert!(matches!(state.session, Session::Idle));
        assert!(watch_reports_the_host_back(&mut state).is_empty());
        assert_eq!(picker_after(&mut state, SETTLED), 2);

        // The same for a Tailscale device opened in a window of its own with `o`.
        let mut state = listening();
        state.devices.items = vec![tailscale_device(host("one", 'a'))];
        key(&mut state, KeyCode::Char('o'));
        assert!(state.clock.is_hand_off);
        update(&mut state, Msg::Session(SessionEvent::HandedOff));
        seen(&mut state, "one", 'a');
        let effects = advance(&mut state, SETTLED);
        assert_eq!(effects, vec![tailscale_join("one", 'a'), PAUSED]);
    }

    #[test]
    fn two_hosts_left_one_after_the_other_are_both_skipped_when_they_return() {
        let mut state = listening();
        use_listed_row(&mut state);
        advance(&mut state, Duration::from_secs(1));
        let mut second = row(6, NearbyTrust::Paired);
        second.name = "Synthetic nearby 6".into();
        state.nearby = vec![second];
        key(&mut state, KeyCode::Enter);
        end_session(&mut state);

        let mut first_back = row(9, NearbyTrust::Paired);
        first_back.name = "Synthetic nearby 7".into();
        let mut second_back = row(10, NearbyTrust::Paired);
        second_back.name = "Synthetic nearby 6".into();
        let effects = lan(&mut state, vec![first_back, second_back]);
        assert_eq!(effects, vec![dismissal(9), dismissal(10)]);
        assert!(advance(&mut state, SETTLED).is_empty());
    }

    /// Turns listening off and on again during the open session, ends the session and lets
    /// the second turn's watch start.
    fn toggled_during_the_session(state: &mut State) -> Vec<Effect> {
        key(state, KeyCode::Char('w'));
        key(state, KeyCode::Char('w'));
        let effects = end_session(state);
        let (run, result) = (2, Ok(()));
        update(state, Msg::ListenWatch { run, result });
        effects
    }

    #[test]
    fn a_host_left_after_listening_was_turned_off_and_on_in_its_session_is_skipped() {
        // Joined by hand on the first turn's watch, which the viewer drops with that turn.
        let mut state = listening();
        join_paired_by_hand(&mut state, [5; 16]);
        toggled_during_the_session(&mut state);
        let rows = vec![paired_back(9), row(8, NearbyTrust::Paired)];
        assert_eq!(lan_of(&mut state, 2, rows), vec![dismissal(9)]);
        assert_eq!(advance(&mut state, SETTLED), vec![listened_join(8), PAUSED]);

        // Joined by listening: the second turn's watch never issued that row, so it is not
        // asked to dismiss it, and knows the host by its name alone.
        let mut state = listening();
        lan(&mut state, vec![row(3, NearbyTrust::Paired)]);
        assert_eq!(advance(&mut state, SETTLED), vec![listened_join(3), PAUSED]);
        let effects = toggled_during_the_session(&mut state);
        assert!(!effects.contains(&dismissal(3)), "{effects:?}");
        let mut returned = row(9, NearbyTrust::Paired);
        returned.name = "Synthetic nearby 3".into();
        assert_eq!(lan_of(&mut state, 2, vec![returned]), vec![dismissal(9)]);
        assert!(advance(&mut state, SETTLED).is_empty());
        assert!(matches!(state.session, Session::Idle));
    }

    fn device(
        source: SourceKind,
        observation: Option<Observation>,
        lan: Option<LanCheck>,
    ) -> DeviceRow {
        DeviceRow {
            id: "id-synthetic".into(),
            name: PAIRED_NAME.into(),
            status: StatusKind::Available,
            status_label: "Available",
            is_answered: observation.is_some(),
            source,
            observation,
            lan,
            join_target: None,
            addresses: Vec::new(),
            last_seen: None,
            host: None,
            route_line: None,
            handshake_line: None,
            was_rdx_host: false,
        }
    }

    /// A Tailscale machine's row whose status check observed `host`, at an address Tailscale
    /// gives out: a host is asked and joined only at such an address.
    fn tailscale_device(host: HostIdentity) -> DeviceRow {
        let address = SocketAddr::new(Ipv4Addr::new(100, 64, 0, 1).into(), 49379);
        let id = format!("tailscale:{}", host.node);
        let mut row = device(
            SourceKind::Tailscale,
            Some(Observation { host, address }),
            None,
        );
        (row.id, row.addresses) = (id, vec![address.ip().to_string()]);
        row
    }

    const PAIRED: [u8; 16] = [5; 16];

    /// The Devices list holds a saved pairing whose check was answered by hosting instance
    /// `instance`.
    fn check_answered(state: &mut State, instance: char) {
        let check = LanCheck::Reachable {
            handle: PAIRED,
            route: "192.0.2.7:49379".parse().unwrap(),
            instance: instance.to_string().repeat(64).parse().unwrap(),
        };
        state.devices.items = vec![device(SourceKind::PairedLan, None, Some(check))];
    }

    /// That, and the network list knows the computer by name.
    fn pair_on_this_network(state: &mut State, instance: char) {
        check_answered(state, instance);
        list_paired(state, PAIRED);
    }

    #[test]
    fn an_unverified_host_chosen_from_the_card_is_named_after_what_it_announces() {
        use crate::devices::{Pairing, Relationship, Status};
        let mut state = listening();
        lan(&mut state, vec![row(4, NearbyTrust::Unverified)]);
        advance(&mut state, SETTLED);
        advance(&mut state, KEY_GUARD);
        key(&mut state, KeyCode::Down);
        assert_eq!(key(&mut state, KeyCode::Enter), vec![listened_join(4)]);
        // Listening has taken the row out of its list by now; its name was kept for this.
        let expires = state.now + Duration::from_secs(120);
        for event in [
            SessionEvent::Preparing,
            SessionEvent::Connecting,
            SessionEvent::NeedCode { expires },
        ] {
            update(&mut state, Msg::Session(event));
        }
        let read = |state: &mut State, pairings: Vec<Pairing>| {
            let asked = advance(state, Duration::from_millis(100));
            let request = asked.into_iter().find_map(|effect| match effect {
                Effect::ReadPairings(request) => Some(request),
                _ => None,
            });
            let request = request.expect("a read of the saved pairings");
            let result = Ok(pairings);
            update(state, Msg::PairingSnapshot { request, result })
        };
        read(&mut state, Vec::new());
        for c in "abcd2345".chars() {
            key(&mut state, KeyCode::Char(c));
        }
        key(&mut state, KeyCode::Enter);
        update(&mut state, Msg::Session(SessionEvent::Connected));
        let paired = Pairing {
            id: "0f0f0f0f0f0f".into(),
            relationship: Relationship::JoinableHost,
            status: Status::Paired,
            address: Some("192.0.2.4:49379".into()),
            name: None,
            name_kind: None,
            reported_name: None,
            handle: None,
        };
        read(&mut state, vec![paired]);
        match &state.overlay {
            Some(Overlay::Name(card)) => assert_eq!(card.input, "Synthetic nearby 4"),
            other => panic!("no name card: {other:?}"),
        }
    }

    /// Listening, with a saved pairing whose host announces `PAIRED_NAME` and that a person
    /// named "Studio".
    fn paired_as_studio() -> State {
        use crate::devices::{Pairing, Relationship, Status};
        let mut state = listening();
        pair_on_this_network(&mut state, 'a');
        state.devices.items[0].addresses = vec!["192.0.2.7".into()];
        let mut studio = crate::tui::model::PairingRow::from_pairing(&Pairing {
            id: "0f0f0f0f0f0f".into(),
            relationship: Relationship::JoinableHost,
            status: Status::Paired,
            address: Some("192.0.2.7:49379".into()),
            name: None,
            name_kind: None,
            reported_name: None,
            handle: None,
        });
        studio.nickname = Some("Studio".into());
        state.pairings.items = vec![studio];
        state
    }

    /// What the card calls the hosts it offers once `rows` have settled.
    fn offered_as(state: &mut State, rows: Vec<NearbyRow>) -> Vec<String> {
        lan(state, rows);
        advance(state, SETTLED);
        let entries = picker(state).entries.iter();
        entries.map(|entry| entry.label.clone()).collect()
    }

    #[test]
    fn only_a_host_the_viewer_reports_as_paired_is_offered_under_the_name_of_its_pairing() {
        // With a second host the card opens, and it calls the paired one what the lists do.
        let mut state = paired_as_studio();
        let rows = vec![paired_back(9), row(4, NearbyTrust::Unverified)];
        assert_eq!(
            offered_as(&mut state, rows),
            ["Studio", "Synthetic nearby 4"]
        );

        // Anything on the network can announce the paired host's name. A row nothing has
        // verified keeps what it announces: the pairing's name would vouch for it.
        let mut state = paired_as_studio();
        let mut claimed = row(4, NearbyTrust::Unverified);
        claimed.name = PAIRED_NAME.into();
        assert_eq!(offered_as(&mut state, vec![claimed]), [PAIRED_NAME]);

        // Two saved pairings announce the same name: it does not say which one a row is.
        let mut state = paired_as_studio();
        let mut same_name = row(8, NearbyTrust::Paired);
        same_name.name = PAIRED_NAME.into();
        same_name.saved = Some([6; 16]);
        state.nearby_seen.push(same_name);
        let rows = vec![paired_back(9), row(4, NearbyTrust::Unverified)];
        let labels = offered_as(&mut state, rows);
        assert_eq!(labels, [PAIRED_NAME, "Synthetic nearby 4"]);
    }

    #[test]
    fn a_host_left_over_tailscale_is_not_joined_again_over_this_network() {
        // The same hosting instance answers on Tailscale and to the saved pairing.
        let mut state = listening();
        pair_on_this_network(&mut state, 'a');
        seen(&mut state, "one", 'a');
        let effects = advance(&mut state, SETTLED);
        assert_eq!(effects, vec![tailscale_join("one", 'a'), PAUSED]);
        end_session(&mut state);
        assert_eq!(lan(&mut state, vec![paired_back(9)]), vec![dismissal(9)]);
        assert!(advance(&mut state, SETTLED).is_empty());

        // The host had only just started when it was joined, so the pairing's check names
        // its hosting instance only during the session, and a host in a session is in no
        // list: its name is read when the network list reports it again.
        let mut state = listening();
        seen(&mut state, "one", 'a');
        advance(&mut state, SETTLED);
        check_answered(&mut state, 'a');
        end_session(&mut state);
        list_paired(&mut state, PAIRED);
        assert_eq!(lan(&mut state, vec![paired_back(9)]), vec![dismissal(9)]);
        assert!(advance(&mut state, SETTLED).is_empty());

        // A typed name is known by its hosting instance once the worker has looked it up.
        let mut state = listening();
        pair_on_this_network(&mut state, 'b');
        join::join_typed(&mut state, "synthetic-two".into());
        update(
            &mut state,
            Msg::Session(SessionEvent::Target(host("two", 'b'))),
        );
        end_session(&mut state);
        assert_eq!(lan(&mut state, vec![paired_back(9)]), vec![dismissal(9)]);

        // Another computer's pairing says nothing about this session's host.
        let mut state = listening();
        pair_on_this_network(&mut state, 'c');
        seen(&mut state, "one", 'a');
        advance(&mut state, SETTLED);
        end_session(&mut state);
        assert!(lan(&mut state, vec![paired_back(9)]).is_empty());
        assert_eq!(advance(&mut state, SETTLED), vec![listened_join(9), PAUSED]);
    }

    #[test]
    fn a_host_left_on_this_network_is_not_joined_again_over_tailscale() {
        // A paired computer joined from Devices names its hosting instance.
        let mut state = listening();
        join_paired_by_hand(&mut state, PAIRED);
        end_session(&mut state);
        seen(&mut state, "one", 'a');
        assert!(advance(&mut state, SETTLED).is_empty());
        // Once that host restarts it is new, over Tailscale too.
        seen(&mut state, "one", 'b');
        let effects = advance(&mut state, SETTLED);
        assert_eq!(effects, vec![tailscale_join("one", 'b'), PAUSED]);

        // A row names no hosting instance. The network list knows the pairing behind the
        // row's name, and that pairing's check names the instance during the session.
        let mut state = listening();
        list_paired(&mut state, PAIRED);
        lan(&mut state, vec![paired_back(9)]);
        assert_eq!(advance(&mut state, SETTLED), vec![listened_join(9), PAUSED]);
        check_answered(&mut state, 'a');
        end_session(&mut state);
        seen(&mut state, "one", 'a');
        assert!(advance(&mut state, SETTLED).is_empty());
        assert!(matches!(state.session, Session::Idle));

        // Another computer's pairing says nothing about this session's host.
        let mut state = listening();
        list_paired(&mut state, PAIRED);
        lan(&mut state, vec![row(3, NearbyTrust::Paired)]);
        advance(&mut state, SETTLED);
        check_answered(&mut state, 'a');
        end_session(&mut state);
        seen(&mut state, "one", 'a');
        let effects = advance(&mut state, SETTLED);
        assert_eq!(effects, vec![tailscale_join("one", 'a'), PAUSED]);
    }

    #[test]
    fn a_computer_found_over_tailscale_and_on_this_network_at_once_is_offered_once() {
        let mut state = listening();
        pair_on_this_network(&mut state, 'a');
        seen(&mut state, "one", 'a');
        lan(&mut state, vec![paired_back(9)]);
        let effects = advance(&mut state, SETTLED);
        assert_eq!(effects, vec![tailscale_join("one", 'a'), PAUSED]);
        assert_eq!(state.overlay, None);

        // A paired computer that is not the one found over Tailscale is another host.
        let mut state = listening();
        pair_on_this_network(&mut state, 'c');
        seen(&mut state, "one", 'a');
        lan(&mut state, vec![paired_back(9)]);
        assert_eq!(picker_after(&mut state, SETTLED), 2);
    }

    #[test]
    fn cancelling_a_join_made_while_the_watch_was_being_started_keeps_listening_on() {
        let mut state = turned_on();
        join::join_typed(&mut state, "synthetic-two".into());
        chord(&mut state, KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(matches!(state.session, Session::Closing { .. }));
        // The cancel reached the watch request the worker was still serving.
        let result = Err("Connection cancelled.".into());
        assert!(update(&mut state, Msg::ListenWatch { run: RUN, result }).is_empty());
        assert!(state.listen.is_some());
        // The join took the notice for its progress line, and nothing is said in its place.
        assert!(state.notice.is_none());
        // With the session over the watch is asked for again.
        let cancelled = SessionEvent::Failed("Connection cancelled.".into());
        let effects = update(&mut state, Msg::Session(cancelled));
        let watch = session(SessionCommand::Listen { run: RUN });
        assert_eq!(effects, vec![RESUMED, watch]);
    }

    #[test]
    fn a_hostile_tailscale_name_reaches_neither_the_notice_nor_the_card() {
        let is_clean = |text: &str| !text.chars().any(|c| c.is_control() || c == '\u{202e}');
        let hostile = |state: &mut State, node: &str| {
            let available = Some(Candidate {
                address: "192.0.2.1:49379".parse().unwrap(),
                name: format!("Bad\u{1b}[2J\u{202e}{node}"),
                host: host(node, 'a'),
            });
            let node = node.into();
            let completion = ProbeCompletion {
                node,
                available,
                is_refused: false,
            };
            update(state, probe(ListenEvent::Completed(completion)));
        };
        let mut state = listening();
        hostile(&mut state, "one");
        advance(&mut state, SETTLED);
        assert_eq!(notice(&state), "Connecting to Bad[2Jone…");
        assert!(matches!(&state.session, Session::Preparing { label } if is_clean(label)));

        let mut state = listening();
        hostile(&mut state, "one");
        hostile(&mut state, "two");
        advance(&mut state, SETTLED);
        let card = picker(&state);
        assert_eq!(card.entries.len(), 2);
        assert!(card.entries.iter().all(|entry| is_clean(&entry.label)));
    }

    #[test]
    fn an_unconfirmed_cleanup_ends_listening_with_the_joins() {
        let mut state = listening();
        seen(&mut state, "one", 'a');
        advance(&mut state, SETTLED);
        let uncertain = SessionEvent::Stopped(ViewerOutcome::CleanupUncertain);
        let effects = update(&mut state, Msg::Session(uncertain));
        assert_eq!(effects, vec![Effect::Listen(ProbeCommand::Idle)]);
        assert!(state.listen.is_none());
        assert!(key(&mut state, KeyCode::Char('w')).is_empty());
        assert!(state.listen.is_none());
        assert!(notice(&state).contains("Restart rdx tui"));
    }
}
