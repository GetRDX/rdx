//! What the interface does about a host that does not allow this device.
//!
//! A join goes through the viewer owner, which has no word for a refusal (`crate::refusal`).
//! When it ends a join to a Tailscale host for a reason a refusal hides behind, the end is
//! held here and the host is asked for its status, once, by a worker of the interface's own.
//! The host's answer decides what the join ends with: the refusal, in the words every command
//! says it in, or what the owner said, as before. The worker only asks and reports; what
//! follows is decided here, where it can be tested.
//!
//! A host records every device it refuses, one that only asked for its status included. So a
//! host that refused is left unasked for `discovery::REFUSAL_PAUSE` by the passes that repeat
//! by themselves, the device list's and listening's, and is listed as not allowed meanwhile.
//! A refresh a person asks for asks it again, and so does a join.
use super::app::Effect;
use super::join;
use super::listen;
use super::model::{DeviceRow, Tone};
use super::progress::{self, Step};
use super::session::JoinTarget;
use super::state::{Session, State};
use crate::discovery::{safe_line, safe_text, tailscale_node};
use crate::installed_viewer::reason_before_more;
use crate::refusal;
use crate::update::Finding;
use rdx_control::ViewerOutcome;
use rdx_devices::settle;
use rdx_session::PublicTarget;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// How much longer than the host may take to answer the worker's report is waited for: a
/// typed name is looked up in Tailscale before the host is asked.
const REPORT_MARGIN: Duration = Duration::from_secs(5);

/// The Tailscale host a join was sent to, as the worker asks it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Asked {
    /// A listed device, by its node and its addresses, or by the address that answered its
    /// status check.
    Observed(PublicTarget),
    /// A typed Tailscale name or address, looked up as `rdx join` looks it up.
    Typed(String),
}

/// What waits for the host's answer.
#[derive(Debug)]
enum HeldEnd {
    /// A managed attempt the viewer owner ended this way. Its viewer is still open.
    Attempt(ViewerOutcome),
    /// A window of its own that failed with these words. Nothing of it is left running.
    Window(String),
}

/// The end of a join that waits for the host's own answer to whether it refuses this device.
#[derive(Debug)]
pub struct Held {
    check: u64,
    end: HeldEnd,
    /// When the wait is given up, should the worker never report.
    until: Instant,
}

/// The hosts the passes that repeat by themselves leave unasked, as the reducer last said.
/// The device list's worker and the one that probes for listening read it before each pass.
#[derive(Clone, Default)]
pub struct Unasked(Arc<Mutex<Vec<String>>>);

impl Unasked {
    pub fn set(&self, nodes: Vec<String>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = nodes;
    }

    pub fn get(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// The Tailscale host the open join was sent to. None for a host on this network: a pairing
/// admits there, and no host refuses that way.
fn asked(state: &State) -> Option<Asked> {
    match state.session_target.as_ref()? {
        JoinTarget::Tailscale { address, host } => {
            refusal::host(*address, &host.node).map(Asked::Observed)
        }
        JoinTarget::Device(target) => Some(Asked::Observed(target.clone())),
        JoinTarget::Typed(value) => Some(Asked::Typed(value.clone())),
        JoinTarget::SavedLan { .. }
        | JoinTarget::Observed(_)
        | JoinTarget::Listened(_)
        | JoinTarget::TypedLan(_)
        | JoinTarget::SavedHost { .. } => None,
    }
}

/// The host to ask about the open join, unless it was asked already.
fn host_to_ask(state: &State) -> Option<Asked> {
    asked(state).filter(|_| !state.clock.has_asked_host)
}

/// `SessionEvent::ReasonOrRefusal`: the viewer's reason for the end that follows is one a
/// refusal hides behind. With a host to ask it is kept and not shown, because the host's
/// answer may make it the wrong thing to have said. Otherwise it is a reason like any other.
pub fn reason(state: &mut State, text: &str) {
    if host_to_ask(state).is_none() {
        return progress::reason(state, text);
    }
    state.clock.may_be_refused = progress::keep_reason(state, text).is_some();
}

/// The viewer owner ended a managed attempt as `outcome`. When the reason it gave may be a
/// refusal, the end waits for the host's own answer, and the effects ask for it. A refused
/// attempt ends as fatal, or from a viewer from before the access rule as a lost connection,
/// which would be asked for again. A session that shows its desktop is not held up: it is
/// asked for again at once, and if its host took the access away, the try that follows is
/// the one that is refused and checked.
pub fn hold_attempt(state: &mut State, outcome: ViewerOutcome) -> Option<Vec<Effect>> {
    let may_be_refused = std::mem::take(&mut state.clock.may_be_refused);
    let has_failed = refusal::may_end_as(outcome);
    let is_shown = matches!(state.session, Session::Connected { .. });
    let host = host_to_ask(state).filter(|_| may_be_refused && has_failed && !is_shown)?;
    Some(hold(state, host, HeldEnd::Attempt(outcome)))
}

/// `SessionEvent::FailedOrRefused`: a window of its own failed for a reason a refusal hides
/// behind. With a host to ask, the failure waits for its answer; otherwise it is said as
/// the viewer worded it.
pub fn window_failed(state: &mut State, text: &str) -> Vec<Effect> {
    let is_opening = matches!(
        state.session,
        Session::Preparing { .. } | Session::Connecting { .. }
    );
    match host_to_ask(state).filter(|_| is_opening) {
        Some(host) => hold(state, host, HeldEnd::Window(safe_text(text))),
        None => {
            join::failed(state, text);
            Vec::new()
        }
    }
}

fn hold(state: &mut State, host: Asked, end: HeldEnd) -> Vec<Effect> {
    state.access_checks += 1;
    let check = state.access_checks;
    let until = state.now + refusal::WAIT + REPORT_MARGIN;
    state.clock.held = Some(Held { check, end, until });
    state.clock.has_asked_host = true;
    // The join is over for the viewer; only the host's answer is waited for.
    state.clock.opening_deadline = None;
    progress::enter(state, Step::CheckingAccess);
    vec![Effect::CheckAccess { check, host }]
}

/// What asking the host of a held join found.
#[derive(Default)]
pub struct Checked {
    /// The host does not allow this device.
    pub is_refused: bool,
    /// What the host said of its build, where it is of another one than this computer.
    pub version: Option<Finding>,
    /// The host did not prove to hold the key this computer saved for it, and what keeps
    /// this computer's saved keys, which says how to clear them.
    pub key_changed: Option<rdx_session::pins::Kept>,
}

/// `Msg::AccessChecked`: the host's answer to check `check`. One that is not waited for any
/// more is dropped: its join was closed, or ended some other way.
pub fn on_checked(state: &mut State, check: u64, found: Checked) -> Vec<Effect> {
    let held = state.clock.held.take_if(|held| held.check == check);
    held.map_or_else(Vec::new, |held| resolve(state, held.end, found))
}

/// A check the worker never reported on is given up, and the join ends as the viewer said.
pub fn on_tick(state: &mut State) -> Vec<Effect> {
    let now = state.now;
    let overdue = state.clock.held.take_if(|held| now >= held.until);
    overdue.map_or_else(Vec::new, |held| {
        resolve(state, held.end, Checked::default())
    })
}

/// The host's answer decides how the held end is said. A refusal is said in its own sentence.
/// Where the host said instead that it is of another build than this computer, that
/// replaces the viewer's reason where the builds report other protocol numbers (the join
/// failed for that, and the sentence says which computer to update and how) and follows it
/// where they report the same ones. A host that did not prove to hold the key this computer
/// saved for it replaces the viewer's reason too, with how to clear that key, and a finding
/// over the same protocol numbers follows that sentence, as `rdx join` says it. Otherwise the
/// end is said as the viewer worded it.
fn resolve(state: &mut State, end: HeldEnd, found: Checked) -> Vec<Effect> {
    let Checked {
        is_refused,
        version,
        key_changed,
    } = found;
    let ended_with = |state: &State, reason: &str| {
        let saved_key = key_changed.map(|kept| key_changed_words(state, kept));
        // A sentence follows the reason, which then leaves its own next step to that sentence.
        let error = saved_key
            .as_deref()
            .unwrap_or_else(|| reason_before_more(reason));
        let other_build = version
            .as_ref()
            .map(|finding| other_build_words(state, finding, error));
        other_build.or(saved_key)
    };
    match (end, is_refused) {
        (HeldEnd::Attempt(_), true) => return refuse_attempt(state),
        (HeldEnd::Attempt(outcome), false) => {
            let reason = state.clock.reason.clone().unwrap_or_default();
            // A sentence of RDX's own, which can be longer than the viewer's reason.
            if let Some(words) = ended_with(state, &reason) {
                state.clock.reason = Some(safe_line(&words));
            }
            return join::ended(state, outcome);
        }
        (HeldEnd::Window(_), true) => refused(state),
        (HeldEnd::Window(text), false) => {
            let words = ended_with(state, &text);
            join::failed(state, &words.unwrap_or(text));
        }
    }
    // The window was gone for the worker while the join still waited here.
    listen::report_again(state)
}

/// What the open join ended with when the host is of another build: the sentence that names
/// the older side, in the interface's words, for the host as the interface calls it, after
/// `error`, the join's own reason, where the finding does not replace it.
fn other_build_words(state: &State, finding: &Finding, error: &str) -> String {
    let machine = state.session.label().unwrap_or("That computer");
    let target = update_target(state).unwrap_or_else(|| machine.to_owned());
    finding
        .sentence_after(error, machine, &target)
        .replace("rdx update", "/update")
}

/// What the open join ended with when its host did not prove to hold the key this computer
/// saved for it: the sentence that names `/forget-key` for the host as `/update` reaches it,
/// where clearing a key mends what `kept` says.
fn key_changed_words(state: &State, kept: rdx_session::pins::Kept) -> String {
    let machine = state.session.label().unwrap_or("That computer");
    let device = update_target(state).unwrap_or_else(|| machine.to_owned());
    refusal::saved_key_words(machine, &device, kept, refusal::Surface::Tui)
}

/// What `/update` is given to reach the host of the open join: the text typed for it, or the
/// address its row is listed at.
fn update_target(state: &State) -> Option<String> {
    match state.session_target.as_ref()? {
        JoinTarget::Typed(value) => Some(value.clone()),
        _ => {
            let id = state.session_device.as_deref()?;
            let row = state.devices.items.iter().find(|row| row.id == id)?;
            row.join_target.clone()
        }
    }
}

/// How long the worker may take to ask a host about this join, status and build together:
/// a held join is given up after it (`hold`), a little after the status check's own wait.
pub fn report_budget() -> Duration {
    refusal::WAIT + REPORT_MARGIN - Duration::from_secs(1)
}

/// The host refused the managed attempt that was held. Its viewer is still open, so the
/// session closes as any other that failed, with the refusal as what is said and logged.
/// Nothing asks for the attempt again.
fn refuse_attempt(state: &mut State) -> Vec<Effect> {
    note_refusal(state);
    state.clock.reason = None;
    progress::fail(state, refusal::NOT_ALLOWED);
    let effects = join::close(state);
    state.notify(refusal::NOT_ALLOWED, Tone::Bad);
    effects
}

/// The join ended with the host's refusal, and nothing of it is left open: a window that was
/// held, or a join whose own status check the host refused.
pub fn refused(state: &mut State) {
    note_refusal(state);
    join::failed(state, refusal::NOT_ALLOWED);
}

/// The words a held window failed with, when that is what waits. Nothing of such a window
/// is left to stop, so a disconnect or a quit ends it at once with them.
pub fn take_held_window(state: &mut State) -> Option<String> {
    let is_window = |held: &mut Held| matches!(held.end, HeldEnd::Window(_));
    match state.clock.held.take_if(is_window)?.end {
        HeldEnd::Window(text) => Some(text),
        HeldEnd::Attempt(_) => None,
    }
}

/// The Tailscale node of the open join's host, where it is known: of the row the join was
/// started from, or of the host a status check named.
fn joined_node(state: &State) -> Option<String> {
    let of_row = state.session_device.as_deref().and_then(tailscale_node);
    let of_host = state.session_host.as_ref().map(|host| host.node.as_str());
    of_row.or(of_host).map(str::to_owned)
}

/// The host of the open join refused this device now: it is left unasked from here on, and
/// its row says so at once. What an earlier status check observed of it is gone with that.
fn note_refusal(state: &mut State) {
    let Some(node) = joined_node(state) else {
        return;
    };
    state.refusing.note(&node, state.now);
    let is_host = |row: &&mut DeviceRow| tailscale_node(&row.id) == Some(node.as_str());
    state
        .devices
        .items
        .iter_mut()
        .filter(is_host)
        .for_each(settle::refused);
}

/// The host of the open join let this device in, so it is asked like any other again. A
/// device list that is being made meanwhile may have asked the host before that, so the list
/// that was the latest asked for is kept with the host: a refusal in it starts no wait
/// (`rows_loaded`).
pub fn allowed(state: &mut State) {
    if let Some(node) = joined_node(state) {
        state.refusing.forget(&node);
        state.let_in.insert(node, state.devices.load.latest());
    }
}

/// A fresh device list: which of its refusals leave a host unasked from now on, and which
/// say nothing of the host, is the rule every front keeps (`rdx_devices::settle::rows_loaded`).
pub fn rows_loaded(state: &mut State) {
    let this_list = state.devices.load.latest();
    let asking = (&mut state.refusing, &state.let_in);
    settle::rows_loaded(&mut state.devices.items, asking, this_list, state.now);
    // Every list asked for from here on is newer than those joins.
    state.let_in.clear();
}

/// A person asked for everything to be read again: every host is asked.
pub fn refresh_asked(state: &mut State) {
    state.refusing.clear();
}

/// Tells the workers which hosts to leave unasked, when that changed.
pub fn sync(state: &mut State) -> Option<Effect> {
    let unasked = state.refusing.unasked(state.now);
    if unasked == state.unasked {
        return None;
    }
    state.unasked = unasked.clone();
    Some(Effect::LeaveUnasked(unasked))
}
