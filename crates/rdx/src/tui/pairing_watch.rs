//! Naming a pairing when it is made, so that a saved pairing never shows as an id alone.
//!
//! A pairing is made by a one-time code, and nothing tells this interface which saved pairing a
//! code made: the viewer and the host keep that to themselves. So the interface compares what
//! is saved before the code could be used with what is saved after, and acts only when exactly
//! one pairing appeared in the role the code is for. With none, or with more than one, it does
//! nothing: a name on the wrong pairing is worse than none.
//!
//! Two watches do this. `JoinedWatch` follows a session started here that is asked for a code:
//! the pairing is a host this computer joins. `ViewerWatch` follows a code this interface
//! showed: the pairing is a computer that can control this one. The saved pairings are read by
//! a worker of their own (`Effect::ReadPairings`), which answers every read in the order it
//! was asked, so a read is never lost to a refresh of the Pairings tab.
//!
//! Once its code was used, a `JoinedWatch` no longer belongs to its session: it waits for
//! reads of its own (`State::comparing`), and the next session, which auto-join may open in
//! the same tick, starts a watch beside it and does not end it.
//!
//! One computer has the same id as a host this computer joins and as a computer that controls
//! this one, and a name is saved by id. So what a host announces takes the place of an older
//! automatic name, and a computer that pairs with this one keeps the name it is already
//! listed under as a host; the time it paired is only for a computer nothing else is known of
//! and that this one does not join as a host. Whether it does is told by the read that found
//! the pairing: the Pairings tab may have been loaded before the host was paired with. No card
//! starts from that time, and the card for a host starts from what the host announces and
//! from nothing else. Enter on a field that still holds the automatic name it was given saves
//! nothing: a name nobody chose stays one that what the host announces can replace.
use super::app::Effect;
use super::host_code;
use super::host_status::HostStatus;
use super::model::{SourceKind, Tone};
use super::names;
use super::session::JoinTarget;
use super::state::{NameCard, Naming, Overlay, State, KEY_GUARD};
use super::tailnet;
use crate::devices::{Pairing, Relationship, Status};
use crate::discovery::{safe_text, LanCheck};
use crate::pairing_names::{self, Kind};
use rdx_control::{HostInstance, PairingAvailability};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

/// How long after a read that found no new pairing the saved pairings are read once more: the
/// viewer or the host may publish its store a moment after it reports the connection.
const FOLLOW_UP: Duration = Duration::from_secs(3);
/// Reads made once a code typed here was used: the first at once, the other after `FOLLOW_UP`.
const READS_AFTER_CODE: u8 = 2;
/// How long past a shown code's expiry its pairing is still looked for: a little more than
/// one read of the host, which is what says that the code was used.
const CODE_GRACE: Duration = Duration::from_secs(5);
/// Reads made while the host goes on reporting that its code is no longer open.
const READS_WHILE_CLOSED: u8 = 2;
/// How long a name card that opened by itself waits for a key before it closes. The pairing
/// keeps its automatic name, and the screen is free again: nobody may be at this computer,
/// and auto-join joins nothing while a card is open.
pub const NAME_CARD_WAIT: Duration = Duration::from_secs(60);
/// Reads of the Devices list in which a host that was paired without a name is looked for.
const LATE_NAME_LOADS: u8 = 2;
/// Reads of the saved pairings, `FOLLOW_UP` apart, in which the name a computer that just
/// paired with this one reports for itself is looked for. It reports the name when it joins,
/// a moment after it paired; one that is refused the desktop then reports it at a later join.
const REPORT_READS: u8 = 4;

const KEPT_AUTOMATIC: &str = "Kept the automatic name. Press n on the Pairings tab to change it.";
const KEPT_REPORTED: &str =
    "Kept the name that computer reported. Press n on the Pairings tab to change it.";
const LEFT_UNNAMED: &str = "Left unnamed. Press n on the Pairings tab to name it.";
const VIEWER_PAIRED: &str =
    "A computer just paired with this one. Press n on the Pairings tab to name it.";
const HOST_PAIRED: &str = "Paired. Press n on the Pairings tab to name the new host.";
const RENAME_HINT: &str = "Press n on the Pairings tab to rename it.";

/// Which watch a read of the saved pairings is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Joined,
    Viewer,
}

/// A read of the saved pairings, as a watch asks for it and as its answer names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotRequest {
    pub side: Side,
    /// The watch that asked. Another watch of that side has begun when it differs.
    pub run: u64,
}

/// The name a pairing gets by itself when it is made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutomaticName {
    /// What the computer announces as a host, already cut to what a saved name holds. It
    /// takes the place of an older automatic name, never of one a person typed.
    Announced(String),
    /// "Viewer paired" with the day and time, which the worker reads from this computer's
    /// clock: pairing tells a host no name of a computer that controls it. The name such a
    /// computer reports when it joins is shown before this one, and this one stays for when
    /// it reports none. Only for a pairing without any name.
    PairedNow,
}

/// A computer that just paired with this one, whose own name had not reached this computer's
/// host when its pairing was found. The saved pairings are read again for it a few times
/// (`State::report_waits`), and the name card that opened for it takes the name when one of
/// those reads has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportWait {
    pub id: String,
    pub read_at: Instant,
    pub reads_left: u8,
}

/// A host paired from here whose name was not known when its pairing was found. The Devices
/// list checks every saved pairing, and its next reads may say which hosting instance
/// answers for this one, and so which Tailscale machine it is. Each such host waits by
/// itself (`State::late_names`): another host paired meanwhile does not end its wait.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LateName {
    pub id: String,
    /// The address the pairing is saved under.
    pub address: String,
    /// The hosting instance, when the join itself asked for it.
    pub instance: Option<HostInstance>,
    pub loads_left: u8,
}

/// A session started here that can be asked for a pairing code. It is the session's watch
/// (`State::joined`) until the code was used or the session is over, and then one of those
/// whose reads are compared with `before` (`State::comparing`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinedWatch {
    pub run: u64,
    /// The name the host announces on this network, when the session was opened from its row.
    pub announced: Option<String>,
    /// The typed address, which the pairing is then saved under.
    pub route: Option<SocketAddr>,
    /// The hosting instance that answered at a typed address.
    pub instance: Option<HostInstance>,
    /// The hosts this computer had finished pairing with before the code was typed. None
    /// until read.
    pub before: Option<Vec<String>>,
    pub is_code_supplied: bool,
    /// The host accepted the code: the viewer said so, the desktop was shown, or the viewer
    /// took the window.
    pub was_accepted: bool,
    pub read_at: Option<Instant>,
    /// Reads that may still be asked for once the code was used.
    pub reads_left: u8,
}

/// A pairing code this interface showed, for as long as it can still be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewerWatch {
    pub run: u64,
    /// When the code on the card expires. None while no card is open: closing the card does
    /// not close the host's pairing window, so the code can still be used.
    pub card: Option<Instant>,
    pub until: Instant,
    /// The computers that could control this one at the last read. None until the first.
    pub before: Option<Vec<String>>,
    pub wants_read: bool,
    /// Reads asked for and not answered.
    pub pending: u8,
    /// Reads made since the host last reported its code as open.
    pub closed_reads: u8,
    /// No code can be used any more: the watch ends with the answer to its last read.
    pub is_ending: bool,
}

impl ViewerWatch {
    fn armed(run: u64, expires: Instant) -> Self {
        Self {
            run,
            card: Some(expires),
            until: expires + CODE_GRACE,
            before: None,
            wants_read: true,
            pending: 0,
            closed_reads: 0,
            is_ending: false,
        }
    }

    /// Another code is on the card. The one it replaced may have been used a moment before,
    /// while the host already reported the new one as open.
    fn renewed(&mut self, expires: Instant) {
        self.card = Some(expires);
        self.until = self.until.max(expires + CODE_GRACE);
        self.wants_read = true;
        self.is_ending = false;
    }

    /// No card is open. Closing one is a moment to look, and so is the end of the last code.
    fn card_gone(&mut self, now: Instant) {
        if self.card.take().is_some() {
            self.wants_read = true;
        } else if now >= self.until && !self.is_ending {
            self.is_ending = true;
            self.wants_read = true;
        }
    }

    /// Takes a read as the new baseline and returns the one computer it holds that the
    /// baseline before it did not, with whether the same read lists that computer as a host
    /// this one joins. The first read is only a baseline.
    fn take(&mut self, pairings: &[Pairing]) -> Option<(Pairing, bool)> {
        let viewers = pairings.iter().filter(|pairing| is_live_viewer(pairing));
        let after: Vec<String> = viewers.map(|pairing| pairing.id.clone()).collect();
        let before = self.before.replace(after)?;
        let is_new = |pairing: &&Pairing| is_live_viewer(pairing) && !before.contains(&pairing.id);
        let new = only(pairings.iter().filter(is_new))?;
        let is_same = |pairing: &Pairing| pairing.id == new.id && is_paired_host(pairing);
        Some((new.clone(), pairings.iter().any(is_same)))
    }
}

impl JoinedWatch {
    /// Whether the session can say which pairing its code made. Under a typed address the
    /// pairing is saved under that address, however the session ended. A row names no
    /// address, so only a code the host accepted says that a pairing was made by it.
    fn can_tell(&self) -> bool {
        self.route.is_some() || self.was_accepted
    }

    /// Whether the one host that is newly paired is the one this session's code paired.
    /// Under a typed address it is saved under that address. A row names no address, so the
    /// host must have accepted its code. A pairing with that host that was begun before the
    /// code was asked for counts: an exchange that was cut off leaves one behind, and the
    /// code the host accepted takes its place.
    fn is_made_here(&self, pairing: &Pairing) -> bool {
        let saved = pairing.address.as_deref();
        let saved: Option<SocketAddr> = saved.and_then(|address| address.parse().ok());
        match self.route {
            Some(route) => saved == Some(route),
            None => self.was_accepted,
        }
    }
}

/// The one thing in `found`. None when there is none, and when there are several: then
/// nothing says which of them is meant.
fn only<T>(mut found: impl Iterator<Item = T>) -> Option<T> {
    let first = found.next()?;
    found.next().is_none().then_some(first)
}

/// A host this computer finished pairing with. A pairing that was only begun is not one yet,
/// so one that a code completes counts as new.
fn is_paired_host(pairing: &Pairing) -> bool {
    pairing.relationship == Relationship::JoinableHost && pairing.status == Status::Paired
}

/// A computer that can control this one. The host saves it as pending when the code is used
/// and as paired a moment later, so both count: the same pairing is then found only once.
fn is_live_viewer(pairing: &Pairing) -> bool {
    pairing.relationship == Relationship::ControlsThisComputer
        && pairing.status != Status::Forgotten
}

/// Every host this computer finished pairing with.
fn joined_hosts(pairings: &[Pairing]) -> Vec<String> {
    let hosts = pairings.iter().filter(|pairing| is_paired_host(pairing));
    hosts.map(|pairing| pairing.id.clone()).collect()
}

/// What a session that can be asked for a code is opened from: the name its row announces,
/// or the address that was typed. None for a target that never asks for one.
fn code_target(state: &State, target: &JoinTarget) -> Option<(Option<String>, Option<SocketAddr>)> {
    let named = |row: Option<&super::model::NearbyRow>| row.map(|row| row.name.clone());
    match target {
        JoinTarget::Observed(selection) => {
            let mut rows = state.nearby_seen.iter();
            Some((named(rows.find(|row| row.selection == *selection)), None))
        }
        JoinTarget::Listened(selection) => {
            let mut rows = state.listen.iter().flat_map(|listen| &listen.lan);
            Some((named(rows.find(|row| row.selection == *selection)), None))
        }
        JoinTarget::TypedLan(route) => Some((None, Some(*route))),
        // A saved pairing is joined without a code.
        JoinTarget::Tailscale { .. }
        | JoinTarget::Device(_)
        | JoinTarget::SavedLan { .. }
        | JoinTarget::SavedHost { .. }
        | JoinTarget::Typed(_) => None,
    }
}

/// A session starts. Only a row discovered on this network and a typed address on it can be
/// asked for a code; the row's name and the address are kept for the pairing the code makes.
/// This ends the watch of the session before, unless its code was used: that watch is among
/// `State::comparing` by then, and its pairing is still looked for.
pub fn session_started(state: &mut State, target: &JoinTarget) {
    let Some((announced, route)) = code_target(state, target) else {
        state.joined = None;
        return;
    };
    state.watch_runs += 1;
    state.joined = Some(JoinedWatch {
        run: state.watch_runs,
        announced,
        route,
        instance: None,
        before: None,
        is_code_supplied: false,
        was_accepted: false,
        read_at: None,
        reads_left: 0,
    });
}

/// The worker asked a typed address which hosting instance runs there.
pub fn lan_host_known(state: &mut State, instance: HostInstance) {
    if let Some(watch) = &mut state.joined {
        watch.instance = Some(instance);
    }
}

/// The session is asked for a pairing code: what is saved now is what was saved before it.
pub fn code_asked(state: &mut State) {
    let now = state.now;
    if let Some(watch) = &mut state.joined {
        if watch.before.is_none() && !watch.is_code_supplied {
            watch.read_at = Some(now);
        }
    }
}

/// A code is on its way to the host. Without a read from before it, nothing can be compared.
pub fn code_supplied(state: &mut State) {
    match &mut state.joined {
        Some(watch) if watch.before.is_some() => watch.is_code_supplied = true,
        _ => state.joined = None,
    }
}

/// The host accepted the code, if one was sent: the viewer says that the pairing was approved,
/// the desktop is shown, or the viewer took the window over. The pairing is saved by then,
/// whether or not the desktop ever shows: a host that was just set up may still refuse that.
pub fn host_accepted(state: &mut State) {
    if let Some(watch) = &mut state.joined {
        watch.was_accepted = true;
    }
    code_settled(state);
}

/// The host accepted the code, or the session is over: if a code was sent, the pairing it
/// made is saved by now, when it made one. A session that cannot say which pairing that is
/// ends its watch without a read. The others are compared from here on, apart from the
/// session: their reads are named by their run, and whatever session is opened next, by a
/// person or by auto-join, has a watch of its own.
pub fn code_settled(state: &mut State) {
    let Some(mut watch) = state.joined.take() else {
        return;
    };
    if watch.is_code_supplied && watch.can_tell() {
        watch.reads_left = READS_AFTER_CODE;
        watch.read_at = Some(state.now);
        state.comparing.push(watch);
    }
}

/// A read of the host landed. A code that was used is no longer open, and neither is one that
/// expired or was replaced, so this only says when to look.
pub fn host_read(state: &mut State) {
    let pairing = match &state.host {
        HostStatus::Hosting(info) => Some(info.pairing),
        _ => None,
    };
    let Some(watch) = &mut state.viewers else {
        return;
    };
    match pairing {
        Some(PairingAvailability::Open) => watch.closed_reads = 0,
        Some(PairingAvailability::Closed) if watch.closed_reads < READS_WHILE_CLOSED => {
            watch.closed_reads += 1;
            watch.wants_read = true;
        }
        _ => {}
    }
}

/// Follows the pairing-code card. A watch begins with the first card, looks again when a
/// card is replaced or closed, and ends once the last code shown can no longer be used.
fn watch_code_card(state: &mut State) {
    let now = state.now;
    let card = match &state.overlay {
        Some(Overlay::HostCode { expires_at, .. }) => Some(*expires_at),
        _ => None,
    };
    let Some(watch) = &mut state.viewers else {
        if let Some(expires) = card {
            state.watch_runs += 1;
            state.viewers = Some(ViewerWatch::armed(state.watch_runs, expires));
        }
        return;
    };
    match card {
        Some(expires) if watch.card != Some(expires) => watch.renewed(expires),
        Some(_) => {}
        None => watch.card_gone(now),
    }
}

fn due_viewer_read(state: &mut State) -> Option<Effect> {
    let watch = state.viewers.as_mut()?;
    if !std::mem::take(&mut watch.wants_read) {
        return None;
    }
    watch.pending = watch.pending.saturating_add(1);
    Some(Effect::ReadPairings(SnapshotRequest {
        side: Side::Viewer,
        run: watch.run,
    }))
}

/// The read `watch` is due now, if it is due one: the one from before its code, or one of
/// those that are compared with it.
fn due_joined_read(watch: &mut JoinedWatch, now: Instant) -> Option<Effect> {
    watch.read_at.filter(|at| now >= *at)?;
    watch.read_at = None;
    watch.reads_left = watch.reads_left.saturating_sub(1);
    Some(Effect::ReadPairings(SnapshotRequest {
        side: Side::Joined,
        run: watch.run,
    }))
}

pub fn on_tick(state: &mut State) -> Vec<Effect> {
    close_unanswered_card(state);
    watch_code_card(state);
    let now = state.now;
    let joined = state.joined.iter_mut().chain(&mut state.comparing);
    let mut reads: Vec<Effect> = joined
        .filter_map(|watch| due_joined_read(watch, now))
        .collect();
    reads.extend(due_viewer_read(state));
    reads.extend(due_report_read(state));
    reads
}

/// One read of the saved pairings when any computer waiting for its reported name is due one:
/// the read is of them all. A wait whose reads are used up ends; the answer to its last read
/// is still looked into.
fn due_report_read(state: &mut State) -> Option<Effect> {
    let now = state.now;
    let mut due = state
        .report_waits
        .iter_mut()
        .filter(|wait| now >= wait.read_at)
        .peekable();
    due.peek()?;
    for wait in due {
        wait.reads_left = wait.reads_left.saturating_sub(1);
        wait.read_at = now + FOLLOW_UP;
    }
    state.report_waits.retain(|wait| wait.reads_left > 0);
    Some(Effect::LoadPairings {
        seq: state.pairings.load.begin(),
    })
}

/// The computer `id` just paired with this one and its name had not reached this computer's
/// host yet: the saved pairings are read again for it.
fn await_report(state: &mut State, id: &str) {
    state.report_waits.retain(|wait| wait.id != id);
    state.report_waits.push(ReportWait {
        id: id.to_owned(),
        read_at: state.now + FOLLOW_UP,
        reads_left: REPORT_READS,
    });
}

/// A read of the saved pairings landed. A computer that reported its name since it paired is
/// no longer waited for, and the name card that opened for it, when it is still open, learns
/// that name: what the computer says it is called comes before anything this computer gave
/// it.
pub fn pairings_loaded(state: &mut State) {
    let has_reported = |id: &String| names::reported(state, id).is_some();
    let waits = state.report_waits.iter().map(|wait| wait.id.clone());
    let answered: Vec<String> = waits.filter(has_reported).collect();
    state
        .report_waits
        .retain(|wait| !answered.contains(&wait.id));
    let card = match &state.overlay {
        Some(Overlay::Name(card)) if matches!(card.occasion, Naming::PairedViewer { .. }) => card,
        _ => return,
    };
    let Some(name) = names::reported(state, &card.id).map(str::to_owned) else {
        return;
    };
    if let Some(Overlay::Name(card)) = &mut state.overlay {
        take_reported(card, name);
    }
}

/// The card for a computer that just paired learns the name it reported. The pairing is shown
/// under that name from now on, so leaving the card keeps it whatever the field holds, also
/// when the card started from it: a failed save of the time may have said otherwise before
/// the Pairings tab listed the pairing (`on_named`). Only an untouched field takes the name:
/// a field the person typed in or emptied is theirs.
fn take_reported(card: &mut NameCard, name: String) {
    card.occasion = card.occasion.with_automatic(true);
    card.shows_reported = true;
    let is_untouched = !card.is_edited && (card.input.is_empty() || card.holds_suggestion());
    if is_untouched && card.suggested.as_ref() != Some(&name) {
        card.input = name.clone();
        card.suggested = Some(name);
    }
}

/// A card that opened by itself and that no key answered in time closes, and says what the
/// pairing is called now.
fn close_unanswered_card(state: &mut State) {
    let Some(Overlay::Name(card)) = &state.overlay else {
        return;
    };
    let is_due = card.closes_at.is_some_and(|at| state.now >= at);
    if !is_due {
        return;
    }
    let text = left_notice(card);
    state.overlay = None;
    if let Some(text) = text {
        state.notify(text, Tone::Muted);
    }
}

/// A key was pressed in the card, or text pasted into it: somebody is there, so a card that
/// closes by itself waits again for as long as it did when it opened.
pub fn card_touched(card: &mut NameCard, now: Instant) {
    if card.closes_at.is_some() {
        card.closes_at = Some(now + NAME_CARD_WAIT);
    }
}

/// Another card takes the screen from the name card, if that is what is open. Under a card
/// that opened by itself the automatic name stays, which is what the notice says; a name
/// being typed in a card the person asked for is dropped, and `cancelled` says so.
pub fn card_gives_way(state: &mut State, cancelled: &'static str) {
    if let Some(Overlay::Name(card)) = &state.overlay {
        let text = left_notice(card).unwrap_or(cancelled);
        state.notify(text, Tone::Warn);
    }
}

/// The worker read the saved pairings for the watch `request` names.
pub fn on_snapshot(
    state: &mut State,
    request: SnapshotRequest,
    result: Result<Vec<Pairing>, String>,
) -> Vec<Effect> {
    match request.side {
        Side::Joined => joined_read(state, request.run, result),
        Side::Viewer => viewer_read(state, request.run, result),
    }
}

fn viewer_read(state: &mut State, run: u64, result: Result<Vec<Pairing>, String>) -> Vec<Effect> {
    let Some(watch) = state.viewers.as_mut().filter(|watch| watch.run == run) else {
        return Vec::new();
    };
    watch.pending = watch.pending.saturating_sub(1);
    let is_over = watch.is_ending && watch.pending == 0;
    // A read that failed changes nothing: the next one is compared with the same baseline.
    let found = result.ok().and_then(|pairings| watch.take(&pairings));
    if is_over {
        state.viewers = None;
    }
    match found {
        Some((pairing, is_host)) => viewer_paired(state, &pairing, is_host),
        None => Vec::new(),
    }
}

/// A read for the watch `run`: the one from before the code of the session's own watch, or
/// one to compare for a watch whose code was used. A read no watch is waiting for was asked
/// for by one that is over.
fn joined_read(state: &mut State, run: u64, result: Result<Vec<Pairing>, String>) -> Vec<Effect> {
    if let Some(watch) = state.joined.as_mut().filter(|watch| watch.run == run) {
        // Without a read from before the code there is nothing to compare with later.
        if let Ok(pairings) = result {
            watch.before = Some(joined_hosts(&pairings));
        }
        return Vec::new();
    }
    let Some(at) = state.comparing.iter().position(|watch| watch.run == run) else {
        return Vec::new();
    };
    let watch = state.comparing.remove(at);
    match result {
        Ok(pairings) => joined_compared(state, watch, &pairings),
        // What cannot be read cannot be compared: the watch ends.
        Err(_) => Vec::new(),
    }
}

/// The saved pairings after the code was sent. One host that is paired now and was not
/// before is the pairing the code made, if the session can have made it. None yet is looked
/// for once more, and until then the watch stays among those that are compared.
fn joined_compared(state: &mut State, mut watch: JoinedWatch, pairings: &[Pairing]) -> Vec<Effect> {
    let Some(before) = &watch.before else {
        return Vec::new();
    };
    let is_new = |pairing: &&Pairing| is_paired_host(pairing) && !before.contains(&pairing.id);
    let mut new = pairings.iter().filter(is_new);
    match (new.next(), new.next()) {
        (Some(pairing), None) if watch.is_made_here(pairing) => host_paired(state, &watch, pairing),
        (None, _) if watch.reads_left > 0 => {
            watch.read_at = Some(state.now + FOLLOW_UP);
            state.comparing.push(watch);
            Vec::new()
        }
        // Several, or one saved under another address than the one that was typed: nothing
        // says which pairing the code made.
        _ => Vec::new(),
    }
}

/// The Tailscale machine with that hosting instance, when exactly one is listed.
fn tailscale_name(state: &State, instance: &HostInstance) -> Option<String> {
    let rows = state.devices.items.iter().filter(|device| {
        let observed = device.observation.as_ref();
        device.source == SourceKind::Tailscale
            && observed.is_some_and(|observation| observation.host.instance == *instance)
    });
    pairing_names::automatic(&only(rows)?.name)
}

/// The hosting instance the Devices list's check of a saved pairing found at `address`.
fn instance_at(state: &State, address: &str) -> Option<HostInstance> {
    let route: SocketAddr = address.parse().ok()?;
    let found = state
        .devices
        .items
        .iter()
        .filter_map(|device| match &device.lan {
            Some(LanCheck::Reachable {
                route: at,
                instance,
                ..
            }) if *at == route => Some(instance.clone()),
            _ => None,
        });
    only(found)
}

/// The automatic name of a host this computer just paired with: the name it announces on
/// this network, else the name of the Tailscale machine that is the same hosting instance.
/// None when neither is known; nothing is made up.
fn announced_name(state: &State, watch: &JoinedWatch, pairing: &Pairing) -> Option<String> {
    let announced = watch.announced.as_deref();
    if let Some(name) = announced.and_then(pairing_names::automatic) {
        return Some(name);
    }
    let checked = || instance_at(state, pairing.address.as_deref()?);
    let instance = watch.instance.clone().or_else(checked)?;
    tailscale_name(state, &instance)
}

/// The lists show the new pairing. The devices are read through the viewer, which a command
/// that needed the pairing store may be waiting for.
fn reload(state: &mut State, with_devices: bool) -> Vec<Effect> {
    let mut effects = vec![Effect::LoadPairings {
        seq: state.pairings.load.begin(),
    }];
    if with_devices && !state.is_store_released() {
        effects.extend(tailnet::begin_pass(state));
    }
    effects
}

/// A name card that opens by itself, for the pairing a code just made. Nobody asked for it,
/// so a key on its way to what was on screen before it is not taken as its answer. Its field
/// starts from the automatic name `suggested`, which Enter alone does not save as a nickname.
fn card(state: &State, pairing: &Pairing, suggested: Option<String>, occasion: Naming) -> NameCard {
    NameCard {
        id: pairing.id.clone(),
        relationship: pairing.relationship.label().into(),
        input: suggested.clone().unwrap_or_default(),
        is_edited: false,
        suggested,
        has_saved_name: pairing.name.is_some(),
        shows_reported: false,
        occasion,
        closes_at: Some(state.now + NAME_CARD_WAIT),
        guard_until: Some(state.now + KEY_GUARD),
    }
}

fn name_automatically(pairing: &Pairing, name: AutomaticName) -> Effect {
    let id = pairing.id.clone();
    Effect::NameAutomatically { id, name }
}

/// The host `pairing` was just paired. Without a name, the next reads of the Devices list are
/// looked into for one; with one, an earlier wait for the same host is over. The waits of
/// other hosts go on.
fn await_late_name(state: &mut State, watch: &JoinedWatch, pairing: &Pairing, is_named: bool) {
    state.late_names.retain(|late| late.id != pairing.id);
    let Some(address) = pairing.address.clone().filter(|_| !is_named) else {
        return;
    };
    state.late_names.push(LateName {
        id: pairing.id.clone(),
        address,
        instance: watch.instance.clone(),
        loads_left: LATE_NAME_LOADS,
    });
}

/// The code typed here paired this computer with the host `pairing`. It gets its automatic
/// name at once, and the card asks for a better one without holding the session up. The same
/// computer may have a name from when it paired with this one: what it announces now takes
/// that name's place, and without an announcement the name it has stays. Only what the host
/// announces is put in the card's field, and the time it paired the other way round is not a
/// name the host keeps: neither `rdx devices` nor the lists give that time to a host.
fn host_paired(state: &mut State, watch: &JoinedWatch, pairing: &Pairing) -> Vec<Effect> {
    let mut effects = reload(state, true);
    // A person named it, in either role or while its pairing was not finished.
    if pairing.name_kind == Some(Kind::Typed) {
        return effects;
    }
    let announced = announced_name(state, watch, pairing);
    await_late_name(state, watch, pairing, announced.is_some());
    let is_news = |name: &String| pairing.name.as_ref() != Some(name);
    let unsaved = announced.clone().filter(is_news);
    effects.extend(unsaved.map(|name| name_automatically(pairing, AutomaticName::Announced(name))));
    let is_shown = |name: &String| !pairing_names::is_time_of_pairing(name);
    let has_automatic = announced.is_some() || pairing.name.as_ref().is_some_and(is_shown);
    let occasion = Naming::JoinedHost { has_automatic };
    let card = card(state, pairing, announced, occasion);
    offer(state, card);
    effects
}

/// A read of the Devices list landed. Every host that was paired without a name is looked
/// for in it: when the list's check of its pairing names the hosting instance, the Tailscale
/// machine that is the same instance says what the host is called. A host that is not found
/// is looked for in the next read, until its reads are used up.
pub fn devices_loaded(state: &mut State) -> Vec<Effect> {
    let waiting = std::mem::take(&mut state.late_names);
    let mut effects = Vec::new();
    for mut late in waiting {
        if let Some(name) = found_late(state, &late) {
            effects.push(name_late(state, &late.id, name));
            continue;
        }
        late.loads_left = late.loads_left.saturating_sub(1);
        if late.loads_left > 0 {
            state.late_names.push(late);
        }
    }
    effects
}

/// What the Devices list now says the host `late` is called, if it says so.
fn found_late(state: &State, late: &LateName) -> Option<String> {
    let checked = || instance_at(state, &late.address);
    let instance = late.instance.clone().or_else(checked)?;
    tailscale_name(state, &instance)
}

/// The host `id` is saved the name found for it. A field of its card that is empty as it
/// opened takes that name, as one nobody typed. A field the person emptied is one they are
/// at: the name would be typed onto, or kept by an Enter that was meant for an empty field.
fn name_late(state: &mut State, id: &str, name: String) -> Effect {
    if let Some(Overlay::Name(card)) = &mut state.overlay {
        if card.id == id && card.is_empty_as_opened() {
            card.input = name.clone();
            card.suggested = Some(name.clone());
        }
    }
    set_card_automatic(state, id, true);
    let (id, name) = (id.to_owned(), AutomaticName::Announced(name));
    Effect::NameAutomatically { id, name }
}

/// The open card for the pairing `id`, if there is one, says from now on whether leaving it
/// keeps an automatic name.
fn set_card_automatic(state: &mut State, id: &str, has_automatic: bool) {
    if let Some(Overlay::Name(card)) = &mut state.overlay {
        if card.id == id {
            card.occasion = card.occasion.with_automatic(has_automatic);
        }
    }
}

/// What a computer that just paired with this one is called until a person says more: the
/// name to save for it now, the automatic name its card starts from, and whether it has an
/// automatic name at all. A computer this one joins as a host is listed under the name worked
/// out for it, and is saved that one: names are saved by id, which is the same in both roles.
/// Without one, a name it already has stays. Of any other computer this computer knows only
/// the moment it paired, beside what the computer reports for itself, which is not saved here
/// (`viewer_paired` puts that in the card). The moment is not a name to go on typing from,
/// and not one for a computer this one joins as a host, whose row it would label as well.
/// `is_host` is what the read that found the pairing says of that: the Pairings tab is read
/// less often, and a host paired with since, by `rdx join` in a terminal for one, is not in it.
fn viewer_name(
    state: &State,
    pairing: &Pairing,
    is_host: bool,
) -> (Option<AutomaticName>, Option<String>, bool) {
    let listed = names::worked_out(state, &pairing.id);
    if let Some(name) = listed.as_deref().and_then(pairing_names::automatic) {
        let is_news = pairing.name.as_ref() != Some(&name);
        let unsaved = is_news.then(|| AutomaticName::Announced(name.clone()));
        return (unsaved, Some(name), true);
    }
    match &pairing.name {
        Some(saved) if pairing_names::is_time_of_pairing(saved) => (None, None, !is_host),
        Some(saved) => (None, Some(saved.clone()), true),
        None if is_host => (None, None, false),
        None => (Some(AutomaticName::PairedNow), None, true),
    }
}

/// A code shown here paired the computer `pairing` with this one, and the card asks what to
/// call it. `is_host` says whether this computer joins it as a host, by the same read.
fn viewer_paired(state: &mut State, pairing: &Pairing, is_host: bool) -> Vec<Effect> {
    let mut effects = reload(state, false);
    // A person already named the same computer, as a host this one joins.
    if let (Some(Kind::Typed), Some(name)) = (pairing.name_kind, &pairing.name) {
        let text = format!("{} can now control this computer.", safe_text(name));
        state.notify(text, Tone::Good);
        return effects;
    }
    let (name, suggested, has_automatic) = viewer_name(state, pairing, is_host);
    effects.extend(name.map(|name| name_automatically(pairing, name)));
    // The name the computer reported for itself comes first, and is not saved here: the
    // automatic name above stays for when it reports none.
    let reported = pairing.reported_name.clone();
    if reported.is_none() {
        await_report(state, &pairing.id);
    }
    let shows_reported = reported.is_some();
    let occasion = Naming::PairedViewer {
        has_automatic: has_automatic || shows_reported,
    };
    let mut card = card(state, pairing, reported.or(suggested), occasion);
    card.shows_reported = shows_reported;
    offer(state, card);
    effects
}

/// What is said in place of a card that cannot take the screen now. A host is named in it
/// only by what it announced, which is what the card's field would have held.
fn later_notice(card: &NameCard) -> String {
    let name = safe_text(&card.input);
    match card.occasion {
        Naming::JoinedHost { .. } if !name.is_empty() => {
            format!("Paired with {name}. {RENAME_HINT}")
        }
        Naming::JoinedHost {
            has_automatic: true,
        } => format!("Paired. {RENAME_HINT}"),
        Naming::JoinedHost { .. } => HOST_PAIRED.into(),
        Naming::PairedViewer { .. } if !name.is_empty() => {
            format!("{name} can now control this computer. {RENAME_HINT}")
        }
        Naming::PairedViewer { .. } | Naming::Asked => VIEWER_PAIRED.into(),
    }
}

/// What is said when a card that opened by itself is left without a name: what the pairing
/// is called now, in the words `rdx devices` marks it with, and where to change that. None for
/// a card the person asked for.
pub fn left_notice(card: &NameCard) -> Option<&'static str> {
    let keeps_automatic = card.occasion.keeps_automatic()?;
    Some(match (keeps_automatic, card.shows_reported) {
        (true, true) => KEPT_REPORTED,
        (true, false) => KEPT_AUTOMATIC,
        (false, _) => LEFT_UNNAMED,
    })
}

/// Opens the name card when the screen is free, or when it shows the code that was just
/// used. Any other card belongs to something the person is in the middle of, so the pairing
/// keeps its automatic name and a notice says where to change it.
fn offer(state: &mut State, card: NameCard) {
    if state.is_shutting_down() || state.should_quit {
        return;
    }
    let is_code_card = matches!(state.overlay, Some(Overlay::HostCode { .. }));
    let replaces_code = is_code_card && matches!(card.occasion, Naming::PairedViewer { .. });
    let is_free = state.overlay.is_none() || replaces_code;
    if !is_free || state.is_too_small() {
        state.notify(later_notice(&card), Tone::Good);
        return;
    }
    if replaces_code {
        host_code::close_for_naming(state);
    }
    state.overlay = Some(Overlay::Name(card));
}

/// The worker saved the automatic name of the pairing `id`, or says why it could not. A card
/// that is open for that pairing then no longer says that leaving it keeps an automatic
/// name, unless the lists show an older one that is still saved, or the name the computer
/// reported for itself.
pub fn on_named(state: &mut State, id: &str, result: Result<(), String>) -> Vec<Effect> {
    match result {
        Ok(()) => reload(state, false),
        Err(reason) => {
            let is_reported = names::reported(state, id).is_some();
            let has_automatic = names::has_saved_automatic(state, id) || is_reported;
            set_card_automatic(state, id, has_automatic);
            let reason = safe_text(&reason);
            let text = format!("The new pairing got no automatic name: {reason}");
            state.notify(text, Tone::Warn);
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tracked_devices::Tracked;
    use crate::tui::app::{init, update, Msg};
    use crate::tui::host_status::{HostInfo, HostMode};
    use crate::tui::join;
    use crate::tui::model::{
        DeviceList, DeviceRow, NearbyRow, NearbyTrust, Observation, PairingRow, StatusKind,
    };
    use crate::tui::session::{SecretCode, SessionEvent};
    use crate::tui::state::{EntryKey, Foreground, OwnCode, Session, ShownAnswer};
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::layout::Size;
    use rdx_control::client_owner::wire::PairingCode;
    use rdx_control::client_owner::SelectionId;
    use rdx_control::{HostEndpoint, HostSnapshot, HostTransport};
    use rdx_session::HostIdentity;
    use std::net::Ipv4Addr;

    const HOST: &str = "0f0f0f0f0f0f";
    const OTHER: &str = "a1b2c3d4e5f6";
    const VIEWER: &str = "77aa88bb99cc";
    const ANNOUNCED: &str = "Synthetic studio";
    const TICK: Duration = Duration::from_millis(100);
    const CODE_LIFETIME: Duration = Duration::from_secs(120);
    const INSTANCE: &str = "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1";
    use PairingAvailability::{Closed, Open};
    use Status::{Forgotten, Paired, Pending};

    fn route() -> SocketAddr {
        SocketAddr::new(Ipv4Addr::new(10, 0, 0, 9).into(), 49379)
    }

    fn host(id: &str, status: Status) -> Pairing {
        Pairing {
            id: id.into(),
            relationship: Relationship::JoinableHost,
            status,
            address: Some(route().to_string()),
            name: None,
            name_kind: None,
            reported_name: None,
            handle: None,
        }
    }

    fn viewer(id: &str, status: Status) -> Pairing {
        Pairing {
            id: id.into(),
            relationship: Relationship::ControlsThisComputer,
            status,
            address: None,
            name: None,
            name_kind: None,
            reported_name: None,
            handle: None,
        }
    }

    fn start() -> State {
        let (mut state, _) = init(Instant::now(), Size::new(80, 24));
        state.is_join_available = true;
        state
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

    /// The reads of the saved pairings a tick asks for; a tick asks for other things too.
    fn tick(state: &mut State, after: Duration) -> Vec<SnapshotRequest> {
        let now = state.now + after;
        let effects = update(state, Msg::Tick(now));
        let read = |effect: Effect| match effect {
            Effect::ReadPairings(request) => Some(request),
            _ => None,
        };
        effects.into_iter().filter_map(read).collect()
    }

    /// The worker's answer to the one read the next tick asks for.
    fn read(state: &mut State, pairings: Vec<Pairing>) -> Vec<Effect> {
        let asked = tick(state, TICK);
        let [request] = asked[..] else {
            panic!("one read was expected: {asked:?}");
        };
        let result = Ok(pairings);
        update(state, Msg::PairingSnapshot { request, result })
    }

    fn notice(state: &State) -> &str {
        &state.notice.as_ref().expect("a notice").text
    }

    fn name_card(state: &State) -> &NameCard {
        match &state.overlay {
            Some(Overlay::Name(card)) => card,
            other => panic!("no name card: {other:?}"),
        }
    }

    /// The card that opened by itself has been on screen long enough to take a key.
    fn past_guard(state: &mut State) {
        state.now += KEY_GUARD;
    }

    fn named(id: &str, name: AutomaticName) -> Effect {
        let id = id.into();
        Effect::NameAutomatically { id, name }
    }

    fn names_given(effects: &[Effect]) -> Vec<&Effect> {
        let is_naming = |effect: &&Effect| matches!(effect, Effect::NameAutomatically { .. });
        effects.iter().filter(is_naming).collect()
    }

    fn ask_code(state: &mut State) {
        event(state, SessionEvent::Preparing);
        event(state, SessionEvent::Connecting);
        let expires = state.now + CODE_LIFETIME;
        event(state, SessionEvent::NeedCode { expires });
    }

    /// A session opened from a host discovered on this network, which asks for its code.
    fn discovered_asks_code(state: &mut State) {
        let selection = SelectionId::from_bytes([1; 32]);
        let row = NearbyRow {
            selection,
            name: ANNOUNCED.into(),
            trust: NearbyTrust::Unverified,
            saved: None,
        };
        let rows = vec![row];
        update(
            state,
            Msg::NearbyLan {
                rows,
                silent: Vec::new(),
                is_browse: true,
                incomplete: None,
            },
        );
        assert!(state.select_key(&EntryKey::Nearby(selection)));
        assert_eq!(key(state, KeyCode::Enter).len(), 1);
        ask_code(state);
    }

    fn type_code(state: &mut State) {
        for c in "abcd2345".chars() {
            key(state, KeyCode::Char(c));
        }
        assert_eq!(key(state, KeyCode::Enter).len(), 1);
    }

    /// The code is typed and the desktop shows, after a read that found `before`.
    fn paired_from(state: &mut State, before: Vec<Pairing>) {
        assert_eq!(read(state, before), []);
        type_code(state);
        event(state, SessionEvent::Opened);
        event(state, SessionEvent::Connected);
    }

    #[test]
    fn a_code_typed_for_a_discovered_host_names_the_pairing_after_what_it_announces() {
        let mut state = start();
        discovered_asks_code(&mut state);
        paired_from(&mut state, vec![host(OTHER, Paired)]);
        let after = vec![host(OTHER, Paired), host(HOST, Paired)];
        let effects = read(&mut state, after);
        let announced = AutomaticName::Announced(ANNOUNCED.into());
        assert_eq!(names_given(&effects), [&named(HOST, announced)]);
        let is_list_read = |effect: &Effect| matches!(effect, Effect::LoadPairings { .. });
        assert!(effects.iter().any(is_list_read), "{effects:?}");
        let card = name_card(&state);
        let has_automatic = true;
        assert_eq!(
            (card.id.as_str(), card.input.as_str(), card.occasion),
            (HOST, ANNOUNCED, Naming::JoinedHost { has_automatic })
        );
        assert_eq!(card.relationship, "host this computer joins");
        // The session does not wait for the card, and nothing more is read.
        assert!(matches!(state.session, Session::Connected { .. }));
        assert_eq!(tick(&mut state, FOLLOW_UP * 4), []);
    }

    /// The card that opened for the host a typed code paired, with its name as announced.
    fn offered() -> State {
        let mut state = start();
        discovered_asks_code(&mut state);
        paired_from(&mut state, Vec::new());
        read(&mut state, vec![host(HOST, Paired)]);
        name_card(&state);
        state
    }

    #[test]
    fn the_card_saves_what_is_typed_and_leaving_it_keeps_the_automatic_name() {
        let mut state = offered();
        past_guard(&mut state);
        key(&mut state, KeyCode::Char('!'));
        let argv = ["devices", "name", HOST, "Synthetic studio!"];
        let argv = argv.map(String::from).to_vec();
        assert_eq!(
            key(&mut state, KeyCode::Enter),
            [Effect::RunCommand { argv }]
        );

        for leave in [KeyCode::Esc, KeyCode::Enter] {
            let mut state = offered();
            past_guard(&mut state);
            // Enter on an empty field is "no better name", never "clear".
            chord(&mut state, KeyCode::Char('u'), KeyModifiers::CONTROL);
            assert_eq!(key(&mut state, leave), [], "{leave:?}");
            assert!(state.overlay.is_none());
            assert!(notice(&state).starts_with("Kept the automatic name."));
        }

        // A quit question that takes the card's place says the same: nothing was cancelled.
        let mut state = offered();
        chord(&mut state, KeyCode::Char('d'), KeyModifiers::CONTROL);
        assert!(matches!(state.overlay, Some(Overlay::QuitSession(_))));
        assert!(notice(&state).starts_with("Kept the automatic name."));
    }

    #[test]
    fn a_card_that_cannot_take_the_screen_leaves_the_name_and_says_where_to_change_it() {
        let mut state = start();
        discovered_asks_code(&mut state);
        paired_from(&mut state, Vec::new());
        state.overlay = Some(Overlay::Help);
        let effects = read(&mut state, vec![host(HOST, Paired)]);
        assert_eq!(names_given(&effects).len(), 1);
        assert_eq!(state.overlay, Some(Overlay::Help));
        assert_eq!(
            notice(&state),
            "Paired with Synthetic studio. Press n on the Pairings tab to rename it."
        );
    }

    #[test]
    fn nothing_is_named_unless_exactly_one_host_was_paired_since_the_code_was_asked_for() {
        let extra = "c0c0c0c0c0c0";
        let mut elsewhere = host(HOST, Paired);
        elsewhere.address = Some(format!("{}:49379", Ipv4Addr::new(10, 0, 0, 10)));
        let mut typed_name = host(HOST, Paired);
        typed_name.name = Some("Den".into());
        typed_name.name_kind = Some(Kind::Typed);
        // What was saved before the code, what is saved after it, and from a typed address.
        let cases = [
            (vec![], vec![host(HOST, Paired), host(extra, Paired)], false),
            (vec![host(HOST, Paired)], vec![host(HOST, Paired)], false),
            (vec![], vec![host(HOST, Pending)], false),
            (vec![], vec![viewer(HOST, Paired)], false),
            (vec![], vec![elsewhere], true),
            // A person named it while it was pending: there is nothing to ask.
            (vec![host(HOST, Pending)], vec![typed_name], true),
            // A pairing that was begun before the code was asked for counts as one of two
            // when another host appeared beside it.
            (
                vec![host(HOST, Pending)],
                vec![host(HOST, Paired), host(extra, Paired)],
                false,
            ),
        ];
        for (before, after, is_typed_address) in cases {
            let mut state = start();
            if is_typed_address {
                typed_address_asks_code(&mut state, None);
            } else {
                discovered_asks_code(&mut state);
            }
            paired_from(&mut state, before);
            let effects = read(&mut state, after.clone());
            assert_eq!(names_given(&effects), Vec::<&Effect>::new(), "{after:?}");
            assert!(state.overlay.is_none(), "{after:?}");
        }
    }

    #[test]
    fn a_pairing_saved_a_moment_late_or_finished_by_the_code_is_still_found() {
        // The store is published after the desktop shows: the read is made once more.
        let mut state = start();
        discovered_asks_code(&mut state);
        paired_from(&mut state, Vec::new());
        assert_eq!(read(&mut state, Vec::new()), []);
        assert_eq!(tick(&mut state, FOLLOW_UP - TICK * 2), []);
        tick(&mut state, TICK);
        read(&mut state, vec![host(HOST, Paired)]);
        assert_eq!(name_card(&state).id, HOST);

        // And only once more: then nothing was paired.
        let mut state = start();
        discovered_asks_code(&mut state);
        paired_from(&mut state, Vec::new());
        read(&mut state, Vec::new());
        tick(&mut state, FOLLOW_UP - TICK);
        read(&mut state, Vec::new());
        assert_eq!(tick(&mut state, FOLLOW_UP * 4), []);

        // A pairing that was forgotten, which the code makes again, is the new one.
        let mut state = start();
        discovered_asks_code(&mut state);
        paired_from(&mut state, vec![host(HOST, Forgotten)]);
        read(&mut state, vec![host(HOST, Paired)]);
        assert_eq!(name_card(&state).id, HOST);
        // So is one that was only begun, when it is saved under the address that was typed.
        let mut state = start();
        typed_address_asks_code(&mut state, None);
        paired_from(&mut state, vec![host(HOST, Pending)]);
        read(&mut state, vec![host(HOST, Paired)]);
        assert_eq!(name_card(&state).id, HOST);
        // And from a row, whose code the host accepted: an exchange that was cut off left the
        // pairing begun, and the code typed now is what finished it.
        let mut state = start();
        discovered_asks_code(&mut state);
        paired_from(&mut state, vec![host(HOST, Pending)]);
        let effects = read(&mut state, vec![host(HOST, Paired)]);
        let announced = AutomaticName::Announced(ANNOUNCED.into());
        assert_eq!(names_given(&effects), [&named(HOST, announced)]);
        assert_eq!(name_card(&state).id, HOST);
    }

    #[test]
    fn a_row_whose_session_the_host_did_not_accept_names_nothing() {
        // The code was wrong, and a pairing made elsewhere, by `rdx join` or by a window opened
        // earlier, was finished meanwhile: it would be the one new host.
        let mut state = start();
        discovered_asks_code(&mut state);
        assert_eq!(read(&mut state, Vec::new()), []);
        type_code(&mut state);
        event(&mut state, SessionEvent::Failed("synthetic".into()));
        assert_eq!(tick(&mut state, FOLLOW_UP * 4), [], "nothing is compared");
        assert!(state.overlay.is_none());

        // Under a typed address the pairing is known by where it is saved, however the
        // session ended.
        let mut state = start();
        typed_address_asks_code(&mut state, None);
        assert_eq!(read(&mut state, Vec::new()), []);
        type_code(&mut state);
        event(&mut state, SessionEvent::Failed("synthetic".into()));
        read(&mut state, vec![host(HOST, Paired)]);
        assert_eq!(name_card(&state).id, HOST);
    }

    /// `/join <address>` paired a host that announces nothing, and the next read finds it.
    fn unannounced() -> State {
        let mut state = start();
        typed_address_asks_code(&mut state, None);
        paired_from(&mut state, Vec::new());
        state
    }

    #[test]
    fn a_host_that_announces_nothing_keeps_the_name_it_announced_before() {
        // The same computer controls this one and was saved what it announces, not the time
        // it paired. That name stays, and is kept. The field stays empty all the same.
        let known = || {
            let mut pairing = host(HOST, Paired);
            pairing.name = Some("Synthetic den".into());
            pairing.name_kind = Some(Kind::Automatic);
            pairing
        };
        let mut state = unannounced();
        let effects = read(&mut state, vec![known()]);
        assert_eq!(names_given(&effects), Vec::<&Effect>::new());
        let card = name_card(&state);
        let has_automatic = true;
        assert_eq!(
            (card.input.as_str(), card.occasion),
            ("", Naming::JoinedHost { has_automatic })
        );
        past_guard(&mut state);
        assert_eq!(key(&mut state, KeyCode::Enter), []);
        assert!(notice(&state).starts_with("Kept the automatic name."));

        let mut state = unannounced();
        state.overlay = Some(Overlay::Help);
        read(&mut state, vec![known()]);
        assert_eq!(
            notice(&state),
            "Paired. Press n on the Pairings tab to rename it."
        );
    }

    #[test]
    fn enter_on_a_name_nobody_typed_does_not_make_a_nickname_of_it() {
        // The field holds what the host announces. Enter there is "that will do", and the
        // name stays automatic: as a nickname it would never follow the host again.
        let mut state = offered();
        past_guard(&mut state);
        assert_eq!(key(&mut state, KeyCode::Enter), []);
        assert!(state.overlay.is_none() && state.running.is_none());
        assert!(notice(&state).starts_with("Kept the automatic name."));

        // So it is after a key that left the field as it was.
        let mut state = offered();
        past_guard(&mut state);
        key(&mut state, KeyCode::Char('!'));
        key(&mut state, KeyCode::Backspace);
        assert_eq!(key(&mut state, KeyCode::Enter), []);
        assert!(state.running.is_none());

        // And with a name the Devices list filled in after the card had opened.
        let mut state = opened_in_a_window_of_its_own(host(HOST, Paired));
        let listed = vec![
            checked_pairing(INSTANCE),
            tailscale("Synthetic laptop", INSTANCE),
        ];
        devices_read(&mut state, listed);
        assert_eq!(name_card(&state).input, "Synthetic laptop");
        past_guard(&mut state);
        assert_eq!(key(&mut state, KeyCode::Enter), []);
        assert!(state.running.is_none());
        assert!(notice(&state).starts_with("Kept the automatic name."));
    }

    #[test]
    fn a_card_that_opened_by_itself_takes_no_key_before_it_could_be_read() {
        // Enter was on its way to what the card took the place of: it would save a name
        // nobody typed as a nickname, and Esc would close a card nobody saw.
        let mut state = offered();
        for code in [KeyCode::Enter, KeyCode::Esc, KeyCode::Char('q')] {
            assert_eq!(key(&mut state, code), [], "{code:?}");
        }
        update(&mut state, Msg::Paste("pasted".into()));
        assert_eq!(name_card(&state).input, ANNOUNCED);
        assert!(state.running.is_none());

        tick(&mut state, KEY_GUARD);
        key(&mut state, KeyCode::Char('!'));
        assert_eq!(name_card(&state).input, "Synthetic studio!");
    }

    #[test]
    fn a_row_whose_code_the_host_accepted_is_named_though_its_desktop_never_shows() {
        let mut state = start();
        discovered_asks_code(&mut state);
        assert_eq!(read(&mut state, Vec::new()), []);
        type_code(&mut state);
        // The viewer says that the host approved the pairing; the desktop is not asked for yet.
        event(&mut state, SessionEvent::CodeAccepted);
        let effects = read(&mut state, vec![host(HOST, Paired)]);
        let announced = AutomaticName::Announced(ANNOUNCED.into());
        assert_eq!(names_given(&effects), [&named(HOST, announced)]);
        // The host then refuses the desktop, as one does that was just set up and has no
        // Screen Recording permission yet: the session ends, and the card is still there.
        event(&mut state, SessionEvent::Failed("synthetic".into()));
        assert_eq!(name_card(&state).input, ANNOUNCED);
        assert_eq!(tick(&mut state, FOLLOW_UP * 4), []);

        // The session is over before the pairing is found saved: the read made a moment
        // later is still this session's, and still names it.
        let mut state = start();
        discovered_asks_code(&mut state);
        assert_eq!(read(&mut state, Vec::new()), []);
        type_code(&mut state);
        event(&mut state, SessionEvent::CodeAccepted);
        assert_eq!(read(&mut state, Vec::new()), []);
        event(&mut state, SessionEvent::Failed("synthetic".into()));
        assert!(matches!(state.session, Session::Failed { .. }));
        tick(&mut state, FOLLOW_UP - TICK);
        let effects = read(&mut state, vec![host(HOST, Paired)]);
        assert_eq!(names_given(&effects).len(), 1);
        assert_eq!(name_card(&state).id, HOST);
    }

    #[test]
    fn a_card_that_opened_by_itself_closes_when_no_key_answers_it() {
        let mut state = offered();
        tick(&mut state, NAME_CARD_WAIT - TICK);
        // A key says somebody is there: the card waits as long again.
        key(&mut state, KeyCode::Char('!'));
        tick(&mut state, NAME_CARD_WAIT - TICK);
        assert_eq!(name_card(&state).input, "Synthetic studio!");
        tick(&mut state, TICK);
        assert!(state.overlay.is_none());
        assert!(notice(&state).starts_with("Kept the automatic name."));
    }

    fn failed_to_name(state: &mut State, id: &str) {
        let (id, result) = (id.into(), Err("synthetic".into()));
        update(state, Msg::NamedAutomatically { id, result });
    }

    #[test]
    fn a_card_whose_automatic_name_could_not_be_saved_says_the_pairing_is_left_unnamed() {
        let mut state = offered();
        // The answer about another pairing is not about this card.
        failed_to_name(&mut state, OTHER);
        assert_eq!(name_card(&state).occasion.keeps_automatic(), Some(true));
        failed_to_name(&mut state, HOST);
        let has_automatic = false;
        assert_eq!(
            name_card(&state).occasion,
            Naming::JoinedHost { has_automatic }
        );
        past_guard(&mut state);
        key(&mut state, KeyCode::Esc);
        assert!(notice(&state).starts_with("Left unnamed."));

        let mut state = showing_code(Vec::new());
        host_reports(&mut state, HostMode::Native, Closed);
        read(&mut state, vec![viewer(VIEWER, Pending)]);
        failed_to_name(&mut state, VIEWER);
        assert_eq!(
            name_card(&state).occasion,
            Naming::PairedViewer { has_automatic }
        );
        past_guard(&mut state);
        key(&mut state, KeyCode::Esc);
        assert!(notice(&state).starts_with("Left unnamed."));

        // What failed was putting the announced name in place of an older automatic one,
        // which the lists show: that one is still saved, and kept.
        let mut older = host(HOST, Paired);
        older.name = Some("Synthetic den".into());
        older.name_kind = Some(Kind::Automatic);
        let mut state = offered();
        state.pairings.items = vec![PairingRow::from_pairing(&older)];
        failed_to_name(&mut state, HOST);
        past_guard(&mut state);
        key(&mut state, KeyCode::Esc);
        assert!(notice(&state).starts_with("Kept the automatic name."));
    }

    #[test]
    fn without_a_read_from_before_the_code_nothing_is_compared() {
        // The read was not answered before the code was typed.
        let mut state = start();
        discovered_asks_code(&mut state);
        assert_eq!(tick(&mut state, TICK).len(), 1);
        type_code(&mut state);
        event(&mut state, SessionEvent::Connected);
        assert_eq!(tick(&mut state, TICK), []);

        // It failed.
        let mut state = start();
        discovered_asks_code(&mut state);
        let [request] = tick(&mut state, TICK)[..] else {
            panic!("one read was expected");
        };
        let result = Err("synthetic".into());
        update(&mut state, Msg::PairingSnapshot { request, result });
        type_code(&mut state);
        event(&mut state, SessionEvent::Connected);
        assert_eq!(tick(&mut state, TICK), []);

        // It was asked for by an earlier session: its answer is not this session's.
        let mut state = start();
        discovered_asks_code(&mut state);
        let [stale] = tick(&mut state, TICK)[..] else {
            panic!("one read was expected");
        };
        event(&mut state, SessionEvent::Failed("synthetic".into()));
        discovered_asks_code(&mut state);
        let result = Ok(Vec::new());
        let request = stale;
        update(&mut state, Msg::PairingSnapshot { request, result });
        assert_eq!(tick(&mut state, TICK).len(), 1);
        type_code(&mut state);
        event(&mut state, SessionEvent::Connected);
        assert_eq!(tick(&mut state, TICK), []);
    }

    fn tailscale(name: &str, instance: &str) -> DeviceRow {
        DeviceRow {
            id: format!("id-{name}"),
            name: name.into(),
            status: StatusKind::Available,
            status_label: "Available",
            is_answered: true,
            source: SourceKind::Tailscale,
            observation: Some(Observation {
                host: HostIdentity {
                    node: format!("node-{name}"),
                    instance: instance.parse().unwrap(),
                },
                address: "198.51.100.7:49379".parse().unwrap(),
            }),
            lan: None,
            join_target: None,
            addresses: Vec::new(),
            last_seen: None,
            host: None,
            route_line: None,
            handshake_line: None,
            was_rdx_host: false,
        }
    }

    /// `/join <address>` for a computer on this network that asks for its code. `instance`
    /// is the hosting instance the worker found there, when the join asked.
    fn typed_address_asks_code(state: &mut State, instance: Option<&str>) {
        let effects = join::join_typed(state, route().ip().to_string());
        assert_eq!(effects.len(), 1);
        if let Some(instance) = instance {
            event(state, SessionEvent::LanHost(instance.parse().unwrap()));
        }
        ask_code(state);
    }

    #[test]
    fn a_typed_address_is_named_after_the_tailscale_machine_that_is_the_same_host() {
        let other = "b2".repeat(32);
        let mut state = start();
        state.devices.items = vec![
            tailscale("Synthetic laptop", INSTANCE),
            tailscale("Synthetic desk", &other),
        ];
        typed_address_asks_code(&mut state, Some(INSTANCE));
        paired_from(&mut state, Vec::new());
        let effects = read(&mut state, vec![host(HOST, Paired)]);
        let announced = AutomaticName::Announced("Synthetic laptop".into());
        assert_eq!(names_given(&effects), [&named(HOST, announced)]);
        assert_eq!(name_card(&state).input, "Synthetic laptop");

        // No machine, or two, with that instance: nothing is made up, and the card says
        // that leaving it leaves the pairing unnamed.
        for machines in [0, 2] {
            let mut state = start();
            state.devices.items = vec![tailscale("Synthetic laptop", INSTANCE); machines];
            typed_address_asks_code(&mut state, Some(INSTANCE));
            paired_from(&mut state, Vec::new());
            let effects = read(&mut state, vec![host(HOST, Paired)]);
            assert_eq!(names_given(&effects), Vec::<&Effect>::new());
            let card = name_card(&state);
            let has_automatic = false;
            assert_eq!(card.occasion, Naming::JoinedHost { has_automatic });
            assert_eq!(card.input, "");
            past_guard(&mut state);
            key(&mut state, KeyCode::Esc);
            assert!(notice(&state).starts_with("Left unnamed."));
        }
    }

    /// `/open <address>` for a computer on this network: its code is typed, the viewer takes
    /// the window, and the one new host is found. The join asked for no hosting instance, so
    /// nothing says yet what the host is called.
    fn opened_in_a_window_of_its_own(paired: Pairing) -> State {
        let mut state = start();
        let effects = join::open_typed(&mut state, route().ip().to_string());
        assert_eq!(effects.len(), 1);
        ask_code(&mut state);
        assert_eq!(read(&mut state, Vec::new()), []);
        type_code(&mut state);
        event(&mut state, SessionEvent::Opened);
        event(&mut state, SessionEvent::HandedOff);
        let effects = read(&mut state, vec![paired]);
        assert_eq!(names_given(&effects), Vec::<&Effect>::new());
        state
    }

    /// The Devices list's row for the pairing saved under the typed address, whose check was
    /// answered by the hosting instance `instance`.
    fn checked_pairing(instance: &str) -> DeviceRow {
        let mut row = tailscale("Synthetic address", instance);
        row.source = SourceKind::PairedLan;
        row.observation = None;
        row.lan = Some(LanCheck::Reachable {
            handle: [1; 16],
            route: route(),
            instance: instance.parse().unwrap(),
        });
        row
    }

    /// A read of the Devices list lands.
    fn devices_read(state: &mut State, rows: Vec<DeviceRow>) -> Vec<Effect> {
        let seq = state.devices.load.begin();
        let result = Ok(DeviceList {
            rows,
            warnings: Vec::new(),
            tracked: Some(Tracked::default()),
        });
        update(state, Msg::Devices { seq, result })
    }

    #[test]
    fn a_window_of_its_own_is_named_once_the_devices_list_says_which_machine_it_is() {
        let mut state = opened_in_a_window_of_its_own(host(HOST, Paired));
        let has_automatic = false;
        let card = name_card(&state);
        assert_eq!(
            (card.input.as_str(), card.occasion),
            ("", Naming::JoinedHost { has_automatic })
        );
        // The list's check of the new pairing answers, and one Tailscale machine is that
        // hosting instance.
        let listed = || {
            vec![
                checked_pairing(INSTANCE),
                tailscale("Synthetic laptop", INSTANCE),
            ]
        };
        let effects = devices_read(&mut state, listed());
        let announced = AutomaticName::Announced("Synthetic laptop".into());
        assert_eq!(names_given(&effects), [&named(HOST, announced)]);
        let has_automatic = true;
        let card = name_card(&state);
        assert_eq!(
            (card.input.as_str(), card.occasion),
            ("Synthetic laptop", Naming::JoinedHost { has_automatic })
        );
        // It is named once: the next read of the list finds nothing left to name.
        let effects = devices_read(&mut state, listed());
        assert_eq!(names_given(&effects), Vec::<&Effect>::new());

        // What was typed into the card meanwhile stays, and the pairing is still named. So
        // does a field the person emptied: they are about to type, and the name found would
        // be typed onto, or kept by an Enter that was meant to leave the field empty.
        let typed = [KeyCode::Char('x')];
        let emptied = [KeyCode::Char('x'), KeyCode::Backspace];
        for (keys, field) in [(&typed[..], "x"), (&emptied[..], "")] {
            let mut state = opened_in_a_window_of_its_own(host(HOST, Paired));
            past_guard(&mut state);
            for code in keys {
                key(&mut state, *code);
            }
            assert_eq!(names_given(&devices_read(&mut state, listed())).len(), 1);
            assert_eq!(name_card(&state).input, field);
        }

        // The list is looked into twice, and then the pairing stays as it is.
        let mut state = opened_in_a_window_of_its_own(host(HOST, Paired));
        for _ in 0..2 {
            let effects = devices_read(&mut state, vec![checked_pairing(INSTANCE)]);
            assert_eq!(names_given(&effects), Vec::<&Effect>::new());
        }
        let effects = devices_read(&mut state, listed());
        assert_eq!(names_given(&effects), Vec::<&Effect>::new());
    }

    #[test]
    fn a_host_waiting_for_its_name_is_still_named_when_another_host_is_paired_meanwhile() {
        // `/join <address>` paired a host that announces nothing: the next reads of the
        // Devices list are looked into for what it is called.
        let mut state = paired_without_a_desktop();
        let effects = read(&mut state, vec![host(HOST, Paired)]);
        assert_eq!(names_given(&effects), Vec::<&Effect>::new());
        past_guard(&mut state);
        key(&mut state, KeyCode::Esc);
        // Before one of them lands, a code typed for a row pairs another host, which
        // announces its name.
        discovered_asks_code(&mut state);
        assert_eq!(read(&mut state, vec![host(HOST, Paired)]), []);
        type_code(&mut state);
        event(&mut state, SessionEvent::CodeAccepted);
        let after = vec![host(HOST, Paired), host(OTHER, Paired)];
        let effects = read(&mut state, after);
        let announced = AutomaticName::Announced(ANNOUNCED.into());
        assert_eq!(names_given(&effects), [&named(OTHER, announced)]);

        let listed = vec![
            checked_pairing(INSTANCE),
            tailscale("Synthetic laptop", INSTANCE),
        ];
        let effects = devices_read(&mut state, listed);
        let found = AutomaticName::Announced("Synthetic laptop".into());
        assert_eq!(names_given(&effects), [&named(HOST, found)]);
        // The card on screen is the other host's, and keeps what that one announced.
        let card = name_card(&state);
        assert_eq!((card.id.as_str(), card.input.as_str()), (OTHER, ANNOUNCED));
    }

    fn code_card(state: &mut State, is_own: bool) {
        let code = PairingCode::parse(b"ABCD2345").unwrap();
        state.overlay = Some(Overlay::HostCode {
            code: Box::new(SecretCode(code)),
            lan_address: "192.0.2.20".into(),
            expires_at: state.now + CODE_LIFETIME,
            shown: ShownAnswer(None),
            is_own,
            qr: None,
            shows_qr: false,
        });
    }

    /// A read of the host lands: it listens on this network, and its code is open or not.
    fn host_reports(state: &mut State, mode: HostMode, pairing: PairingAvailability) {
        let snapshot = HostSnapshot {
            pairing,
            endpoints: vec![HostEndpoint {
                transport: HostTransport::Lan,
                address: "192.0.2.20:49379".parse().unwrap(),
            }],
            ..HostSnapshot::default()
        };
        let status = HostStatus::Hosting(Box::new(HostInfo::with_mode(INSTANCE, &snapshot, mode)));
        let seq = state.host_load.begin();
        update(
            state,
            Msg::Host {
                seq,
                status,
                lan_hosting: None,
                lan_running: crate::host_lan::Answer::Keeps,
                media: crate::tui::media_route::Read::off_without_host(),
                audio: crate::tui::host_audio::Read::off_without_host(),
                mic: crate::tui::host_mic::Read::off_without_host(),
                p2p: crate::tui::host_p2p::Read::off_without_host(),
                access: crate::tui::host_access::Reading::Isolated,
            },
        );
    }

    /// A code card on screen, after the read that found `before`.
    fn showing_code(before: Vec<Pairing>) -> State {
        let mut state = start();
        code_card(&mut state, false);
        assert_eq!(read(&mut state, before), []);
        host_reports(&mut state, HostMode::Native, Open);
        assert_eq!(tick(&mut state, TICK), []);
        state
    }

    #[test]
    fn a_code_shown_here_that_a_computer_uses_asks_what_to_call_that_computer() {
        let mut state = showing_code(vec![viewer(OTHER, Paired)]);
        host_reports(&mut state, HostMode::Native, Closed);
        // The host saves the computer as pending first.
        let after = vec![viewer(OTHER, Paired), viewer(VIEWER, Pending)];
        let effects = read(&mut state, after);
        assert_eq!(
            names_given(&effects),
            [&named(VIEWER, AutomaticName::PairedNow)]
        );
        let card = name_card(&state);
        let has_automatic = true;
        assert_eq!(
            (card.id.as_str(), card.input.as_str(), card.occasion),
            (VIEWER, "", Naming::PairedViewer { has_automatic })
        );
        assert_eq!(card.relationship, "can control this computer");
        // Its approval a moment later is the same pairing, and is not asked about again.
        past_guard(&mut state);
        assert_eq!(key(&mut state, KeyCode::Enter), []);
        assert!(notice(&state).starts_with("Kept the automatic name."));
        let approved = vec![viewer(OTHER, Paired), viewer(VIEWER, Paired)];
        assert_eq!(read(&mut state, approved), []);
        assert!(state.overlay.is_none());
    }

    fn reporting(id: &str, name: &str) -> Pairing {
        let mut pairing = viewer(id, Paired);
        pairing.reported_name = Some(name.into());
        pairing
    }

    /// The saved pairings as the Pairings tab reads them, landing now.
    fn pairings_read(state: &mut State, pairings: &[Pairing]) {
        use crate::tui::model::PairingList;
        let rows = pairings.iter().map(PairingRow::from_pairing).collect();
        let result = Ok(PairingList {
            rows,
            names_warning: None,
            machine_names: Default::default(),
        });
        let seq = state.pairings.load.begin();
        update(state, Msg::Pairings { seq, result });
    }

    /// Whether the tick `after` from now reads the saved pairings for the Pairings tab.
    fn loads_pairings(state: &mut State, after: Duration) -> bool {
        let now = state.now + after;
        let effects = update(state, Msg::Tick(now));
        effects
            .iter()
            .any(|effect| matches!(effect, Effect::LoadPairings { .. }))
    }

    fn field(state: &State) -> (&str, Option<&str>) {
        let card = name_card(state);
        (card.input.as_str(), card.suggested.as_deref())
    }

    #[test]
    fn a_computer_that_paired_is_offered_the_name_it_reported_once_that_is_known() {
        const REPORTED: (&str, Option<&str>) = ("studio-mac", Some("studio-mac"));
        // Known when its pairing is found: the card starts from it, and the time it paired is
        // still saved, for when it reports none.
        let mut state = showing_code(Vec::new());
        host_reports(&mut state, HostMode::Native, Closed);
        let effects = read(&mut state, vec![reporting(VIEWER, "studio-mac")]);
        let paired_now = named(VIEWER, AutomaticName::PairedNow);
        assert_eq!(names_given(&effects), [&paired_now]);
        assert_eq!(field(&state), REPORTED);
        assert!(state.report_waits.is_empty());
        // Nobody typed it, so Enter saves no nickname, and what stays is the name that
        // computer reported, as `rdx devices` calls it: not the time saved behind it.
        past_guard(&mut state);
        assert_eq!(key(&mut state, KeyCode::Enter), []);
        assert_eq!(notice(&state), KEPT_REPORTED);

        // Not known yet: the pairings are read again, and the untouched card takes it.
        let mut state = showing_code(Vec::new());
        host_reports(&mut state, HostMode::Native, Closed);
        read(&mut state, vec![viewer(VIEWER, Pending)]);
        assert_eq!(field(&state), ("", None));
        assert!(loads_pairings(&mut state, FOLLOW_UP));
        pairings_read(&mut state, &[reporting(VIEWER, "studio-mac")]);
        assert_eq!(field(&state), REPORTED);
        assert!(state.report_waits.is_empty());
        assert!(!loads_pairings(&mut state, FOLLOW_UP));
    }

    #[test]
    fn a_name_reported_late_never_takes_the_place_of_what_was_typed_and_is_read_for_a_while() {
        let mut state = showing_code(Vec::new());
        host_reports(&mut state, HostMode::Native, Closed);
        read(&mut state, vec![viewer(VIEWER, Pending)]);
        past_guard(&mut state);
        key(&mut state, KeyCode::Char('D'));
        pairings_read(&mut state, &[reporting(VIEWER, "studio-mac")]);
        assert_eq!(field(&state), ("D", None));

        // A computer that reports no name, as one refused the desktop does until it joins
        // again, is read for only so many times.
        let mut state = showing_code(Vec::new());
        host_reports(&mut state, HostMode::Native, Closed);
        read(&mut state, vec![viewer(VIEWER, Pending)]);
        let reads = (0..REPORT_READS + 2)
            .filter(|_| loads_pairings(&mut state, FOLLOW_UP))
            .count();
        assert_eq!(reads, usize::from(REPORT_READS));
    }

    #[test]
    fn a_card_holding_the_reported_name_still_keeps_it_when_the_time_could_not_be_saved() {
        // The save of the time can fail before the Pairings tab lists the new pairing, so its
        // answer cannot tell that the card holds the name that computer reported: the next
        // read of the pairings can.
        let mut state = showing_code(Vec::new());
        host_reports(&mut state, HostMode::Native, Closed);
        read(&mut state, vec![reporting(VIEWER, "studio-mac")]);
        failed_to_name(&mut state, VIEWER);
        pairings_read(&mut state, &[reporting(VIEWER, "studio-mac")]);
        assert_eq!(name_card(&state).occasion.keeps_automatic(), Some(true));
        past_guard(&mut state);
        key(&mut state, KeyCode::Esc);
        assert_eq!(notice(&state), KEPT_REPORTED);
    }

    #[test]
    fn a_name_reported_after_the_field_was_typed_in_is_still_the_one_leaving_the_card_keeps() {
        // The computer is a host this computer joins, which announces nothing: the card opens
        // with no name to keep. The person types, and then the computer's report lands. It
        // does not take the field, but the pairing is shown under it from then on, so neither
        // an emptied field nor Esc leaves the computer unnamed.
        let opened = || {
            let mut state = showing_code(Vec::new());
            host_reports(&mut state, HostMode::Native, Closed);
            let found = vec![host(VIEWER, Paired), viewer(VIEWER, Pending)];
            read(&mut state, found);
            past_guard(&mut state);
            key(&mut state, KeyCode::Char('D'));
            let reported = [host(VIEWER, Paired), reporting(VIEWER, "studio-mac")];
            pairings_read(&mut state, &reported);
            assert_eq!(field(&state), ("D", None));
            state
        };
        let mut state = opened();
        key(&mut state, KeyCode::Backspace);
        assert_eq!(key(&mut state, KeyCode::Enter), []);
        assert_eq!(notice(&state), KEPT_REPORTED);
        let mut state = opened();
        key(&mut state, KeyCode::Esc);
        assert_eq!(notice(&state), KEPT_REPORTED);
    }

    #[test]
    fn a_code_stays_watched_after_its_card_is_closed_until_it_can_no_longer_be_used() {
        let mut state = showing_code(Vec::new());
        key(&mut state, KeyCode::Esc);
        assert_eq!(read(&mut state, Vec::new()), []);
        // Closing the card does not close the host's pairing window.
        host_reports(&mut state, HostMode::Native, Closed);
        read(&mut state, vec![viewer(VIEWER, Pending)]);
        assert_eq!(name_card(&state).id, VIEWER);
        past_guard(&mut state);
        key(&mut state, KeyCode::Esc);

        // Past the code's expiry one last read is made, and then none.
        let last = tick(&mut state, CODE_LIFETIME + CODE_GRACE);
        let [request] = last[..] else {
            panic!("one last read was expected: {last:?}");
        };
        let result = Ok(vec![viewer(VIEWER, Paired)]);
        update(&mut state, Msg::PairingSnapshot { request, result });
        host_reports(&mut state, HostMode::Native, Closed);
        assert_eq!(tick(&mut state, CODE_LIFETIME), []);
        assert!(state.viewers.is_none());
    }

    #[test]
    fn several_computers_at_once_are_not_named_and_not_asked_about_later() {
        let mut state = showing_code(Vec::new());
        host_reports(&mut state, HostMode::Native, Closed);
        let both = vec![viewer(VIEWER, Pending), viewer(OTHER, Pending)];
        assert_eq!(read(&mut state, both.clone()), []);
        assert!(matches!(state.overlay, Some(Overlay::HostCode { .. })));
        // The host still says closed: the second read finds the same two, which are not new.
        host_reports(&mut state, HostMode::Native, Closed);
        assert_eq!(read(&mut state, both), []);
        // A third report changes nothing: a closed code is looked into twice.
        host_reports(&mut state, HostMode::Native, Closed);
        assert_eq!(tick(&mut state, TICK), []);
    }

    #[test]
    fn a_computer_already_named_as_a_host_keeps_its_name_when_it_pairs_the_other_way() {
        let mut state = showing_code(Vec::new());
        host_reports(&mut state, HostMode::Native, Closed);
        let mut known = viewer(VIEWER, Pending);
        known.name = Some("Studio".into());
        known.name_kind = Some(Kind::Typed);
        let effects = read(&mut state, vec![known]);
        assert_eq!(names_given(&effects), Vec::<&Effect>::new());
        assert_eq!(notice(&state), "Studio can now control this computer.");
        assert!(matches!(state.overlay, Some(Overlay::HostCode { .. })));

        // A host without a name to show is listed under one the interface works out, here
        // from the device history. A read gives it no name also while the time it paired with
        // this one before is saved under its id. The name it is listed under is saved for it,
        // not the time it paired: names are saved by id, and the time would become the host's
        // name in every list.
        let mut state = showing_code(Vec::new());
        state.pairings.items = vec![PairingRow::from_pairing(&host(VIEWER, Paired))];
        let mut remembered = tailscale(ANNOUNCED, INSTANCE);
        remembered.source = SourceKind::PairedLan;
        remembered.addresses = vec![route().ip().to_string()];
        state.devices.items = vec![remembered];
        host_reports(&mut state, HostMode::Native, Closed);
        let after = vec![host(VIEWER, Paired), viewer(VIEWER, Pending)];
        let effects = read(&mut state, after);
        let listed = AutomaticName::Announced(ANNOUNCED.into());
        assert_eq!(names_given(&effects), [&named(VIEWER, listed)]);
        assert_eq!(name_card(&state).input, ANNOUNCED);
        // Nobody typed that name either: Enter leaves it automatic.
        past_guard(&mut state);
        assert_eq!(key(&mut state, KeyCode::Enter), []);
        assert!(state.running.is_none());
        assert!(notice(&state).starts_with("Kept the automatic name."));
    }

    const TIMED: &str = "Viewer paired 1 Oct 14:02";

    #[test]
    fn the_time_a_computer_paired_is_never_a_name_to_go_on_typing_from() {
        // It paired before and was saved under that time; its pairing was forgotten here and
        // is made again. The name stays, and the field does not start from it.
        let mut timed = viewer(VIEWER, Pending);
        timed.name = Some(TIMED.into());
        timed.name_kind = Some(Kind::Automatic);
        let mut state = showing_code(Vec::new());
        host_reports(&mut state, HostMode::Native, Closed);
        let effects = read(&mut state, vec![timed.clone()]);
        assert_eq!(names_given(&effects), Vec::<&Effect>::new());
        let card = name_card(&state);
        let has_automatic = true;
        assert_eq!(
            (card.input.as_str(), card.occasion),
            ("", Naming::PairedViewer { has_automatic })
        );

        // Nor is it what the notice calls the computer when the card cannot open.
        let mut state = showing_code(Vec::new());
        key(&mut state, KeyCode::Esc);
        assert_eq!(read(&mut state, Vec::new()), []);
        state.overlay = Some(Overlay::Help);
        host_reports(&mut state, HostMode::Native, Closed);
        read(&mut state, vec![timed]);
        assert_eq!(notice(&state), VIEWER_PAIRED);
    }

    #[test]
    fn a_host_this_computer_joins_is_not_saved_under_the_time_it_paired() {
        // Nothing says what the host is called just now. The time it paired would be saved
        // under its id, which is the id of its row as a host too: it gets no name instead.
        // That it is a host is told by the read that found it. The Pairings tab was loaded
        // before `rdx join` in another terminal paired this computer with it, and lists none.
        let mut state = showing_code(Vec::new());
        host_reports(&mut state, HostMode::Native, Closed);
        let after = vec![host(VIEWER, Paired), viewer(VIEWER, Pending)];
        let effects = read(&mut state, after);
        assert_eq!(names_given(&effects), Vec::<&Effect>::new());
        let card = name_card(&state);
        let has_automatic = false;
        assert_eq!(
            (card.input.as_str(), card.occasion),
            ("", Naming::PairedViewer { has_automatic })
        );
        past_guard(&mut state);
        key(&mut state, KeyCode::Esc);
        assert!(notice(&state).starts_with("Left unnamed."));

        // A pairing with it that was only begun is not a host this computer joins, and
        // nothing else will ever say what the computer is called: it is saved the time.
        let mut state = showing_code(Vec::new());
        host_reports(&mut state, HostMode::Native, Closed);
        let after = vec![host(VIEWER, Pending), viewer(VIEWER, Pending)];
        let effects = read(&mut state, after);
        assert_eq!(
            names_given(&effects),
            [&named(VIEWER, AutomaticName::PairedNow)]
        );
    }

    /// `/join <address>` was asked for its code, the code was typed, and the host accepted it
    /// and then showed no desktop: the session is over, and its pairing is looked for.
    fn paired_without_a_desktop() -> State {
        let mut state = start();
        typed_address_asks_code(&mut state, None);
        assert_eq!(read(&mut state, Vec::new()), []);
        type_code(&mut state);
        event(&mut state, SessionEvent::Failed("synthetic".into()));
        state
    }

    /// The one read of the saved pairings that is asked for `after` from now.
    fn asked(state: &mut State, after: Duration) -> SnapshotRequest {
        let asked = tick(state, after);
        let [request] = asked[..] else {
            panic!("one read was expected: {asked:?}");
        };
        request
    }

    #[test]
    fn a_pairing_is_still_named_when_the_next_session_starts_before_it_is_found_saved() {
        // Auto-join opens the next session in the tick that asks for the read. A Tailscale
        // host is never asked for a code, so that session has no watch of its own.
        let mut state = paired_without_a_desktop();
        let request = asked(&mut state, TICK);
        assert_eq!(
            join::join_typed(&mut state, "synthetic-host".into()).len(),
            1
        );
        let result = Ok(vec![host(HOST, Paired)]);
        update(&mut state, Msg::PairingSnapshot { request, result });
        assert_eq!(name_card(&state).id, HOST);

        // The next session is asked for a code itself, from a row, while the first pairing
        // is not saved yet. Each watch keeps its own reads: the first pairing is found by
        // the read made a moment later, and the second by the reads of its own session.
        let mut state = paired_without_a_desktop();
        assert_eq!(read(&mut state, Vec::new()), []);
        discovered_asks_code(&mut state);
        assert_eq!(read(&mut state, vec![host(HOST, Paired)]), []);
        let request = asked(&mut state, FOLLOW_UP);
        let result = Ok(vec![host(HOST, Paired)]);
        let effects = update(&mut state, Msg::PairingSnapshot { request, result });
        let is_list_read = |effect: &Effect| matches!(effect, Effect::LoadPairings { .. });
        assert!(effects.iter().any(is_list_read), "{effects:?}");
        // The code prompt has the screen, so a notice stands in for the card.
        assert_eq!(notice(&state), HOST_PAIRED);
        type_code(&mut state);
        event(&mut state, SessionEvent::CodeAccepted);
        let after = vec![host(HOST, Paired), host(OTHER, Paired)];
        let effects = read(&mut state, after);
        let announced = AutomaticName::Announced(ANNOUNCED.into());
        assert_eq!(names_given(&effects), [&named(OTHER, announced)]);
        assert_eq!(name_card(&state).id, OTHER);
    }

    #[test]
    fn a_code_prompt_that_takes_the_place_of_the_card_says_what_became_of_the_name() {
        let mut state = showing_code(Vec::new());
        // A join made here is still connecting when the code shown here is used.
        assert_eq!(
            join::join_typed(&mut state, route().ip().to_string()).len(),
            1
        );
        event(&mut state, SessionEvent::Preparing);
        event(&mut state, SessionEvent::Connecting);
        host_reports(&mut state, HostMode::Native, Closed);
        read(&mut state, vec![viewer(VIEWER, Pending)]);
        past_guard(&mut state);
        key(&mut state, KeyCode::Char('x'));
        assert_eq!(name_card(&state).input, "x");
        let expires = state.now + CODE_LIFETIME;
        event(&mut state, SessionEvent::NeedCode { expires });
        assert_eq!(state.overlay, Some(Overlay::Code));
        assert!(notice(&state).starts_with("Kept the automatic name."));
    }

    /// The host this interface started, with its code card open and the next code due soon.
    fn own_host_showing_code() -> State {
        let mut state = start();
        state.foreground = Foreground::Hosting { run: 1 };
        host_reports(&mut state, HostMode::Interface, Open);
        code_card(&mut state, true);
        state.own_code = OwnCode {
            next_at: Some(state.now + Duration::from_secs(10)),
            is_wanted: true,
            ..OwnCode::default()
        };
        assert_eq!(read(&mut state, Vec::new()), []);
        state
    }

    fn asks_host_for_code(state: &mut State, after: Duration) -> bool {
        let now = state.now + after;
        let effects = update(state, Msg::Tick(now));
        let is_request = |effect: &Effect| matches!(effect, Effect::RequestHostCode { .. });
        effects.iter().any(is_request)
    }

    #[test]
    fn a_code_that_was_used_is_not_renewed_by_itself_once_its_computer_is_named() {
        // Left alone, the open card is renewed when its time comes.
        let mut state = own_host_showing_code();
        assert!(asks_host_for_code(&mut state, Duration::from_secs(10)));

        let mut state = own_host_showing_code();
        host_reports(&mut state, HostMode::Interface, Closed);
        read(&mut state, vec![viewer(VIEWER, Pending)]);
        assert_eq!(name_card(&state).id, VIEWER);
        past_guard(&mut state);
        key(&mut state, KeyCode::Esc);
        host_reports(&mut state, HostMode::Interface, Closed);
        assert!(!asks_host_for_code(&mut state, Duration::from_secs(10)));
    }
}
