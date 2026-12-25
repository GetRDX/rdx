//! The headed agent in the app (`docs/superpowers/specs/2026-10-17-agent-mcp-design.md`,
//! "Headed mode"): a development terminal drives a window the owner opened, through that
//! window's own core session. Nothing new reaches a host, and nobody is let in from here: the
//! agent's input enters the session the host already admitted, under its lease and its grants.
//!
//! The owner relays each request of an agent, a terminal connection it named, and this
//! answers it. One agent drives a window at a time and one window per agent; an agent whose
//! connection closed lets go of its window. Once the window's owner used it themselves
//! ([`super::AppOwner::mark_local_input`]) the agent's acts are refused until they resume it.
//! The pause is the window's: an agent that leaves and comes back, or another agent, finds
//! it paused still, and only the owner's Resume ends it. Once the owner pressed Stop the
//! window takes no agent for the rest of its session, the attempts that recover it
//! included; only a session the owner opens anew takes an agent again. Both hold across a
//! recovery because a window shows the attempts of one origin.
//!
//! The agent's clipboard never touches this computer's: each action the agent starts is asked
//! of the session with a clipboard of its own ([`AgentClipboard`]), which hands the agent's
//! text to the session or keeps the host's, and the session calls it for that action alone.
//! The window's own actions go to this computer's clipboard as they always do. The session's
//! events name the action they are of, so the agent's call is answered by its own action's
//! end only.
//!
//! Requests are answered on the owner's thread, which must never wait: the core's calls
//! return at once, the state lock is held for bookkeeping only, and a session the agent held
//! for a call is let go of on a thread that may wait, since the core's last reference may.

use super::{release_viewer as release, Shared};
use crate::app::AgentFrame;
use crate::app::AgentWindow as Shell;
use rdx_control::client_owner::wire::{
    agent_feature, agent_text_fits, AgentButton, AgentCall, AgentDisplay, AgentDisplays,
    AgentHostPlatform, AgentId, AgentInfo, AgentInput, AgentInputState, AgentMatrix, AgentPlanes,
    AgentRefusal, AgentReply, AgentRequest, AgentScreenshot, AgentSessionState, AgentStats,
    AgentWindow, ParentCommand, MAX_AGENT_DISPLAYS, MAX_AGENT_FEATURES, MAX_AGENT_WINDOWS,
};
use rdx_control::client_owner::AttemptKey;
use rdx_viewer_core::facade::{
    AgentPill, Button, ClipboardDirection, ClipboardEvent, ClipboardFailure, ClipboardRead,
    ClipboardStatus, DisplayAvailability, DisplayError, HostPlatform, InputState, KeyTransition,
    PlatformClipboard, SessionState, ViewerSession,
};
use std::collections::{HashMap, HashSet};
use std::num::NonZeroU64;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

/// How long an agent's clipboard action may take before it is given up and cancelled. The
/// owner keeps an agent's terminal for longer.
const CLIPBOARD_WITHIN: Duration = Duration::from_secs(10);

/// How long a window's shell may wait for its next picture. A host re-encodes its screen at
/// least once a second while it presents, so a still screen answers well within it.
const GRAB_WITHIN_MS: u32 = 3000;

/// What the app keeps of the agents, under its state lock.
#[derive(Default)]
pub(super) struct Seats {
    /// The windows whose session an agent may drive, by number.
    seats: HashMap<u64, Seat>,
    /// The window each agent drives.
    driving: HashMap<AgentId, u64>,
    /// What each window was joined at, as the owner said.
    targets: HashMap<u64, String>,
    /// The shell of each window that said how it grabs a picture, until the window closes.
    shells: HashMap<u64, Arc<dyn Shell>>,
    /// The windows whose shell grabs a picture now: one grab per window at a time.
    grabbing: HashSet<u64>,
    /// The agents' clipboard calls whose window closed before they were answered: their
    /// give-up answers them, once.
    orphaned: HashSet<AgentCall>,
}

/// A window's session as an agent drives it.
struct Seat {
    /// The attempt whose session the window shows now: what its session says of an older
    /// one is not this one's.
    attempt: AttemptKey,
    viewer: Weak<ViewerSession>,
    input: Option<InputState>,
    /// The clipboard action under way, the agent's or the window's own, by the number its
    /// `Started` carried.
    open_clipboard: Option<u64>,
    /// How many clipboard actions the agents asked of this attempt's session: the next
    /// one's number follows.
    operations: u64,
    agent: Option<AgentId>,
    /// The window's owner used it: its agent, whichever it is, acts again only once they
    /// pressed Resume.
    is_paused: bool,
    /// The window's owner pressed Stop: no agent drives the window's session, in this
    /// attempt or one that recovers it.
    is_stopped: bool,
    pending: Option<Pending>,
    /// What the agent holds down in this attempt's session.
    held: Held,
}

/// The agent's clipboard action, answered when its own end comes.
struct Pending {
    call: AgentCall,
    direction: ClipboardDirection,
    /// The number the session's events of this action carry.
    operation: NonZeroU64,
    /// The clipboard the session calls for this action alone.
    clipboard: Arc<AgentClipboard>,
}

impl Seats {
    /// The window `number` is gone: no agent drives it any more. Returns any registered shell
    /// so the caller can drop it after releasing the state lock.
    #[must_use]
    pub(super) fn forget(&mut self, number: u64) -> Option<Arc<dyn Shell>> {
        if let Some(pending) = self.seats.remove(&number).and_then(|seat| seat.pending) {
            self.orphaned.insert(pending.call);
        }
        self.targets.remove(&number);
        self.driving.retain(|_, window| *window != number);
        self.shells.remove(&number)
    }

    pub(super) fn set_target(&mut self, number: u64, target: String) {
        self.targets.insert(number, target);
    }

    /// The agent `agent` lets go of its window: what the window is told, or None where it
    /// drove none. A clipboard action it asked for that has not begun is answered with
    /// `reason` and taken back.
    fn detach(&mut self, agent: AgentId, reason: AgentRefusal) -> Option<Told> {
        let number = self.driving.remove(&agent)?;
        let seat = self.seats.get_mut(&number);
        let (held, withdrawn) = seat.map_or((None, None), |seat| {
            seat.agent = None;
            (seat.let_go(), seat.withdraw(reason))
        });
        Some(Told {
            shell: self.shells.get(&number).cloned(),
            held,
            withdrawn,
        })
    }

    /// Whether the agent's clipboard action `operation` is still the pending one of window
    /// `number`: not yet answered, nor taken back.
    fn still_asks(&self, number: u64, operation: NonZeroU64) -> bool {
        let seat = self.seats.get(&number);
        let pending = seat.and_then(|seat| seat.pending.as_ref());
        pending.is_some_and(|pending| pending.operation == operation)
    }

    /// The agent's clipboard call `call` in window `number` did not end in time.
    fn give_up(&mut self, number: u64, call: AgentCall) -> GiveUp {
        let Some(seat) = self.seats.get_mut(&number) else {
            return match self.orphaned.remove(&call) {
                true => GiveUp::WindowGone,
                false => GiveUp::Answered,
            };
        };
        match seat.pending.take_if(|pending| pending.call == call) {
            Some(pending) => GiveUp::Cancel(seat.viewer.upgrade(), pending),
            None => GiveUp::Answered,
        }
    }

    /// The window `agent` drives, with its session while it lasts.
    /// A window whose session is over is let go of.
    fn driven(
        &mut self,
        agent: AgentId,
    ) -> Result<(u64, &mut Seat, Arc<ViewerSession>), AgentRefusal> {
        let number = *self.driving.get(&agent).ok_or(AgentRefusal::NotAttached)?;
        let Some(seat) = self.seats.get_mut(&number) else {
            self.driving.remove(&agent);
            return Err(AgentRefusal::NoSuchWindow);
        };
        let Some(viewer) = seat.viewer.upgrade() else {
            seat.agent = None;
            self.driving.remove(&agent);
            return Err(AgentRefusal::NoSuchWindow);
        };
        Ok((number, seat, viewer))
    }
}

/// The window `number` is about to start the session of `attempt`. An agent may drive the
/// window once it started ([`seated`]), and one that drove the window's earlier attempt goes
/// on with this one.
pub(super) fn seat(shared: &Shared, number: u64, attempt: AttemptKey) {
    let mut state = shared.state();
    let seats = &mut state.agents.seats;
    // A window shows the attempts of one origin, which its number stands for: its pause and
    // its Stop hold for every attempt that recovers its session.
    let earlier = seats.remove(&number);
    let (agent, is_paused, is_stopped, pending) = earlier
        .map_or((None, false, false, None), |seat| {
            (seat.agent, seat.is_paused, seat.is_stopped, seat.pending)
        });
    let seat = Seat {
        attempt,
        viewer: Weak::new(),
        input: None,
        open_clipboard: None,
        operations: 0,
        agent,
        is_paused,
        is_stopped,
        pending: None,
        // What the earlier session held ended with it.
        held: Held::default(),
    };
    seats.insert(number, seat);
    drop(state);
    // The earlier session's action ends with it, unanswered by it.
    if let Some(pending) = pending {
        let reason = AgentRefusal::ClipboardFailed;
        reply(shared, pending.call, AgentReply::Refused { reason });
    }
}

/// The window `number` started `viewer`, the session of `attempt`.
pub(super) fn seated(
    shared: &Shared,
    number: u64,
    attempt: AttemptKey,
    viewer: &Arc<ViewerSession>,
) {
    let mut state = shared.state();
    let seat = state.agents.seats.get_mut(&number);
    if let Some(seat) = seat.filter(|seat| seat.attempt == attempt) {
        seat.viewer = Arc::downgrade(viewer);
    }
}

/// The window's owner used it: the agent that drives it is paused until they resume it, and
/// lets go of what it held. The window hears of it once, as the pause begins.
pub(super) fn mark_local_input(shared: &Shared, number: u64) {
    let told = {
        let mut state = shared.state();
        let seats = &mut state.agents;
        let Some(seat) = seats.seats.get_mut(&number) else {
            return;
        };
        if seat.agent.is_none() || seat.is_paused {
            return;
        }
        seat.is_paused = true;
        let held = seat.let_go();
        let withdrawn = seat.withdraw(AgentRefusal::PausedByOwner);
        Told {
            shell: seats.shells.get(&number).cloned(),
            held,
            withdrawn,
        }
    };
    told.deliver(shared);
}

/// The window's owner pressed Resume: the agent that drives the window, or the next one
/// to attach, acts again.
pub(super) fn resume(shared: &Shared, number: u64) {
    let shell = {
        let mut state = shared.state();
        let seats = &mut state.agents;
        let Some(seat) = seats.seats.get_mut(&number) else {
            return;
        };
        if !seat.is_paused {
            return;
        }
        seat.is_paused = false;
        seats.shells.get(&number).cloned()
    };
    Told::shell(shell).deliver(shared);
}

/// The window's owner pressed Stop: the agent that drives the window lets go of it, and no
/// agent attaches to it again while its session lasts, through the attempts that recover it.
pub(super) fn stop(shared: &Shared, number: u64) {
    let told = {
        let mut state = shared.state();
        let seats = &mut state.agents;
        let Some(seat) = seats.seats.get_mut(&number) else {
            return;
        };
        // Nothing is left for Resume to hand back.
        let was_paused = std::mem::replace(&mut seat.is_paused, false);
        seat.is_stopped = true;
        let agent = seat.agent;
        agent
            .and_then(|agent| seats.detach(agent, AgentRefusal::StoppedByOwner))
            .or_else(|| was_paused.then(|| Told::shell(seats.shells.get(&number).cloned())))
    };
    if let Some(told) = told {
        told.deliver(shared);
    }
}

/// Where the agent of the window `number` stands, for its pill: a paused window shows it is
/// paused whether or not an agent is attached now, so that its owner can resume it.
pub(super) fn pill(shared: &Shared, number: u64) -> Option<AgentPill> {
    let state = shared.state();
    let seat = state.agents.seats.get(&number)?;
    if seat.is_paused {
        return Some(AgentPill::Paused);
    }
    seat.agent.map(|_| AgentPill::Controlling)
}

/// The shell of the window `number`, for as long as the owner shows the window.
pub(super) fn register(shared: &Shared, number: u64, shell: Arc<dyn Shell>) {
    let dropped = {
        let mut state = shared.state();
        let seats = &mut state.agents;
        if seats.seats.contains_key(&number) {
            seats.shells.insert(number, shell)
        } else {
            Some(shell)
        }
    };
    // Any shell replaced or declined is the shell's to let go of, with no lock held.
    drop(dropped);
}

/// What a window is told of a change of its agent, outside the lock: the agent's held keys
/// and buttons let go of in its session, its clipboard action that had not begun taken back
/// and answered, then the shell asked to look again.
struct Told {
    shell: Option<Arc<dyn Shell>>,
    held: Option<(Arc<ViewerSession>, Vec<AgentInput>)>,
    withdrawn: Option<Withdrawn>,
}

/// The agent's clipboard action that a change of its window took back before it began.
struct Withdrawn {
    call: AgentCall,
    reason: AgentRefusal,
    operation: NonZeroU64,
    viewer: Option<Arc<ViewerSession>>,
}

/// What the give-up of an agent's clipboard call does.
enum GiveUp {
    /// The call was answered already.
    Answered,
    /// Its window closed before it was answered.
    WindowGone,
    /// It is still the window's pending action: cancelled by its number in the session.
    Cancel(Option<Arc<ViewerSession>>, Pending),
}

impl Told {
    fn shell(shell: Option<Arc<dyn Shell>>) -> Self {
        Self {
            shell,
            held: None,
            withdrawn: None,
        }
    }

    fn deliver(self, shared: &Shared) {
        if let Some((viewer, inputs)) = self.held {
            for input in inputs {
                send_input(&viewer, input);
            }
            release(viewer);
        }
        if let Some(withdrawn) = self.withdrawn {
            // Cancelled first, so that the action does not begin after the agent was told.
            if let Some(viewer) = withdrawn.viewer {
                viewer.clipboard_cancel_for(withdrawn.operation);
                release(viewer);
            }
            let reason = withdrawn.reason;
            reply(shared, withdrawn.call, AgentReply::Refused { reason });
        }
        if let Some(shell) = self.shell {
            shell.agent_changed();
        }
    }
}

impl Seat {
    /// The agent's clipboard action, where it was asked for and has not begun: taken back,
    /// to be answered with `reason`. One the session began goes on to its own end.
    fn withdraw(&mut self, reason: AgentRefusal) -> Option<Withdrawn> {
        let open = self.open_clipboard;
        let pending = self
            .pending
            .take_if(|pending| open != Some(pending.operation.get()))?;
        Some(Withdrawn {
            call: pending.call,
            reason,
            operation: pending.operation,
            viewer: self.viewer.upgrade(),
        })
    }
}

impl Seat {
    /// The input `agent` sent to the session of `attempt` reached it: kept while that agent
    /// still drives this session and may act in it. Otherwise what lets go of it at once: a
    /// pause, a Stop or a detach that came meanwhile let go of what was kept, which this was
    /// not yet.
    fn took(
        &mut self,
        agent: AgentId,
        attempt: AttemptKey,
        input: AgentInput,
    ) -> Option<AgentInput> {
        let is_acting = self.agent == Some(agent) && self.attempt == attempt && !self.is_paused;
        if is_acting {
            self.held.track(input);
            return None;
        }
        release_of(input)
    }

    /// What lets go of what the agent holds in this session, while the session lasts.
    fn let_go(&mut self) -> Option<(Arc<ViewerSession>, Vec<AgentInput>)> {
        let inputs = self.held.let_go();
        if inputs.is_empty() {
            return None;
        }
        Some((self.viewer.upgrade()?, inputs))
    }
}

/// The session of `attempt` in window `number` says where its input stands.
pub(super) fn input_changed(shared: &Shared, number: u64, attempt: AttemptKey, input: InputState) {
    let mut state = shared.state();
    let seat = state.agents.seats.get_mut(&number);
    if let Some(seat) = seat.filter(|seat| seat.attempt == attempt) {
        seat.input = Some(input);
    }
}

/// The session of `attempt` in window `number` says where a clipboard action stands: an
/// action of the agent's that ended is answered.
pub(super) fn clipboard_changed(
    shared: &Shared,
    number: u64,
    attempt: AttemptKey,
    event: ClipboardEvent,
) {
    let ended = {
        let mut state = shared.state();
        let seat = state.agents.seats.get_mut(&number);
        let Some(seat) = seat.filter(|seat| seat.attempt == attempt) else {
            return;
        };
        seat.clipboard_event(event)
    };
    if let Some((pending, answer)) = ended {
        reply(shared, pending.call, answer);
    }
}

impl Seat {
    /// The session says where a clipboard action stands: the agent's pending action, where
    /// this is its end, and its answer. Only the end of the action the agent asked for, by
    /// its number, answers it; an ask the core refuses outright ends with no `Started`
    /// before it. The window's own actions, and one the agent asked for earlier and was
    /// answered for, are passed by.
    fn clipboard_event(&mut self, event: ClipboardEvent) -> Option<(Pending, AgentReply)> {
        match event {
            ClipboardEvent::Started { operation, .. } => {
                self.open_clipboard = Some(operation);
                None
            }
            ClipboardEvent::Access { .. } | ClipboardEvent::KeysNotice { .. } => None,
            ClipboardEvent::Ended {
                status, operation, ..
            } => {
                // An ask refused outright ends with no `Started`: the action under way goes on.
                self.open_clipboard.take_if(|open| *open == operation);
                let is_ours = self
                    .pending
                    .as_ref()
                    .is_some_and(|pending| pending.operation.get() == operation);
                if !is_ours {
                    return None;
                }
                let pending = self.pending.take()?;
                let text = pending.clipboard.taken();
                let answer = clipboard_reply(pending.direction, status, text);
                Some((pending, answer))
            }
        }
    }
}

fn clipboard_reply(
    direction: ClipboardDirection,
    status: ClipboardStatus,
    text: Option<String>,
) -> AgentReply {
    let reason = match (status, direction, text) {
        (ClipboardStatus::Success, ClipboardDirection::Send, _) => return AgentReply::Done {},
        (ClipboardStatus::Success, ClipboardDirection::Receive, Some(text)) => {
            if agent_text_fits(&text) {
                return AgentReply::Clipboard { text };
            }
            AgentRefusal::TooLarge
        }
        (ClipboardStatus::NoText, ..) => AgentRefusal::NoText,
        (ClipboardStatus::TooLarge, ..) => AgentRefusal::TooLarge,
        (ClipboardStatus::Expired, ..) => AgentRefusal::TimedOut,
        _ => AgentRefusal::ClipboardFailed,
    };
    AgentReply::Refused { reason }
}

/// The owner relayed `request` of `agent`: it is answered now, or for a clipboard action
/// once that ended.
pub(super) fn call(shared: &Arc<Shared>, call: AgentCall, agent: AgentId, request: AgentRequest) {
    let answer = match request {
        AgentRequest::Windows {} => Some(windows(shared)),
        AgentRequest::Attach { window } => Some(attach(shared, agent, window)),
        AgentRequest::Detach {} => Some(detach(shared, agent)),
        AgentRequest::ClipboardWrite { text } => clipboard(shared, call, agent, Some(text)),
        AgentRequest::ClipboardRead {} => clipboard(shared, call, agent, None),
        AgentRequest::Screenshot {} => screenshot(shared, call, agent),
        request => Some(act(shared, agent, request)),
    };
    if let Some(answer) = answer {
        reply(shared, call, answer);
    }
}

/// The connection of `agent` closed: its window is free.
pub(super) fn gone(shared: &Shared, agent: AgentId) {
    let told = shared
        .state()
        .agents
        .detach(agent, AgentRefusal::NotAttached);
    if let Some(told) = told {
        told.deliver(shared);
    }
}

fn reply(shared: &Shared, call: AgentCall, reply: AgentReply) {
    let _ = shared
        .to_owner
        .send(ParentCommand::AgentReply { call, reply });
}

fn windows(shared: &Shared) -> AgentReply {
    let listed: Vec<_> = {
        let state = shared.state();
        let seats = &state.agents;
        let mut numbers: Vec<_> = seats.seats.keys().copied().collect();
        numbers.sort_unstable();
        numbers
            .into_iter()
            .filter_map(|number| {
                let seat = &seats.seats[&number];
                let viewer = seat.viewer.upgrade()?;
                let target = seats.targets.get(&number).cloned();
                Some((number, viewer, target, seat.agent.is_some()))
            })
            .take(MAX_AGENT_WINDOWS)
            .collect()
    };
    let windows = listed
        .into_iter()
        .map(|(window, viewer, target, has_agent)| {
            let state = session_state(viewer.state());
            release(viewer);
            AgentWindow {
                window,
                target,
                state,
                has_agent,
            }
        })
        .collect();
    AgentReply::Windows { windows }
}

fn attach(shared: &Shared, agent: AgentId, number: u64) -> AgentReply {
    let (refused, viewer, shell) = {
        let mut state = shared.state();
        let seats = &mut state.agents;
        let viewer = seats
            .seats
            .get(&number)
            .and_then(|seat| seat.viewer.upgrade());
        let refused = if viewer.is_none() {
            Some(AgentRefusal::NoSuchWindow)
        } else if seats.driving.contains_key(&agent) {
            Some(AgentRefusal::AlreadyAttached)
        } else {
            match seats.seats.get_mut(&number) {
                Some(seat) if seat.is_stopped => Some(AgentRefusal::StoppedByOwner),
                Some(seat) if seat.agent.is_none() => {
                    seat.agent = Some(agent);
                    seats.driving.insert(agent, number);
                    None
                }
                _ => Some(AgentRefusal::WindowTaken),
            }
        };
        let shell = refused
            .is_none()
            .then(|| seats.shells.get(&number).cloned())
            .flatten();
        (refused, viewer, shell)
    };
    if let Some(viewer) = viewer {
        release(viewer);
    }
    Told::shell(shell).deliver(shared);
    match refused {
        Some(reason) => AgentReply::Refused { reason },
        None => AgentReply::Attached { window: number },
    }
}

fn detach(shared: &Shared, agent: AgentId) -> AgentReply {
    let told = shared
        .state()
        .agents
        .detach(agent, AgentRefusal::NotAttached);
    match told {
        Some(told) => {
            told.deliver(shared);
            AgentReply::Done {}
        }
        None => {
            let reason = AgentRefusal::NotAttached;
            AgentReply::Refused { reason }
        }
    }
}

/// What the window's session is and may do, read under the lock for a call.
struct Driven {
    number: u64,
    attempt: AttemptKey,
    viewer: Arc<ViewerSession>,
    input: Option<InputState>,
    is_paused: bool,
}

fn driven(shared: &Shared, agent: AgentId) -> Result<Driven, AgentRefusal> {
    let mut state = shared.state();
    let (number, seat, viewer) = state.agents.driven(agent)?;
    Ok(Driven {
        number,
        attempt: seat.attempt,
        viewer,
        input: seat.input,
        is_paused: seat.is_paused,
    })
}

/// A request on the agent's window that is answered at once.
fn act(shared: &Shared, agent: AgentId, request: AgentRequest) -> AgentReply {
    let driven = match driven(shared, agent) {
        Ok(driven) => driven,
        Err(reason) => return AgentReply::Refused { reason },
    };
    let answer = act_on(&driven, request.clone());
    if let (Ok(_), AgentRequest::Input { input }) = (&answer, request) {
        held_now(shared, agent, &driven, input);
    }
    release(driven.viewer);
    match answer {
        Ok(reply) => reply,
        Err(reason) => AgentReply::Refused { reason },
    }
}

/// The agent's `input` reached the session `driven`: kept, while the agent still acts in
/// it, to be let go of when it stops. One that a pause, a Stop or a detach overtook while it
/// was sent with no lock held is let go of now, since what they let go of did not hold it.
fn held_now(shared: &Shared, agent: AgentId, driven: &Driven, input: AgentInput) {
    let release = {
        let mut state = shared.state();
        match state.agents.seats.get_mut(&driven.number) {
            Some(seat) => seat.took(agent, driven.attempt, input),
            None => release_of(input),
        }
    };
    if let Some(release) = release {
        send_input(&driven.viewer, release);
    }
}

/// What lets go of `input` where it pressed a key or a button: at the same point, for a
/// button.
fn release_of(input: AgentInput) -> Option<AgentInput> {
    match input {
        AgentInput::Key { usage, down: true } => Some(AgentInput::Key { usage, down: false }),
        AgentInput::Button {
            button,
            down: true,
            x,
            y,
        } => Some(AgentInput::Button {
            button,
            down: false,
            x,
            y,
        }),
        _ => None,
    }
}

fn act_on(driven: &Driven, request: AgentRequest) -> Result<AgentReply, AgentRefusal> {
    let viewer = &driven.viewer;
    match request {
        AgentRequest::Info {} => Ok(AgentReply::Info {
            info: AgentInfo {
                window: driven.number,
                state: session_state(viewer.state()),
                input: driven.input.map(input_state),
                paused_by_owner: driven.is_paused,
                stats: stats(viewer),
                host_platform: viewer.host_platform().map(host_platform),
                features: agent_features(viewer.features()),
            },
        }),
        AgentRequest::Displays {} => Ok(AgentReply::Displays {
            displays: displays(viewer),
        }),
        AgentRequest::SelectDisplay { id } => {
            if driven.is_paused {
                return Err(AgentRefusal::PausedByOwner);
            }
            viewer.select_display(id).map_err(display_refusal)?;
            Ok(AgentReply::Done {})
        }
        AgentRequest::Input { input } => {
            may_act(driven)?;
            send_input(viewer, input);
            Ok(AgentReply::Done {})
        }
        // Answered before: none of these reaches here.
        AgentRequest::Windows {}
        | AgentRequest::Attach { .. }
        | AgentRequest::Detach {}
        | AgentRequest::ClipboardWrite { .. }
        | AgentRequest::ClipboardRead {}
        | AgentRequest::Screenshot {} => Err(AgentRefusal::NotAttached),
    }
}

/// Asks the shell of the agent's window for its next picture, on a thread of its own since
/// the shell waits for it: answered when the shell gave one or gave up, never now unless
/// refused. A window grabs once at a time, also for an agent that went meanwhile.
fn screenshot(shared: &Arc<Shared>, call: AgentCall, agent: AgentId) -> Option<AgentReply> {
    let asked = {
        let mut state = shared.state();
        let seats = &mut state.agents;
        let driven = seats
            .driven(agent)
            .map(|(number, _, viewer)| (number, viewer));
        driven.map(|(number, viewer)| {
            let shell = match seats.shells.get(&number).cloned() {
                None => Err(AgentRefusal::NoPicture),
                Some(_) if !seats.grabbing.insert(number) => Err(AgentRefusal::ScreenshotBusy),
                Some(shell) => Ok(shell),
            };
            (number, viewer, shell)
        })
    };
    let (number, shell) = match asked {
        Ok((number, viewer, shell)) => {
            release(viewer);
            (number, shell)
        }
        Err(reason) => return Some(AgentReply::Refused { reason }),
    };
    let shell = match shell {
        Ok(shell) => shell,
        Err(reason) => return Some(AgentReply::Refused { reason }),
    };
    let grabbing = Arc::clone(shared);
    let grab = std::thread::Builder::new()
        .name("rdx-app-agent-grab".into())
        .spawn(move || {
            let mut guard = GrabGuard::new(grabbing, number, call);
            let frame = shell.grab(GRAB_WITHIN_MS);
            drop(shell);
            guard.clear_slot();
            let command = match frame.and_then(screenshot_of) {
                Some((screenshot, planes)) => ParentCommand::AgentScreenshot {
                    call,
                    screenshot,
                    planes,
                },
                None => ParentCommand::AgentReply {
                    call,
                    reply: AgentReply::Refused {
                        reason: AgentRefusal::NoPicture,
                    },
                },
            };
            guard.finish(command);
        });
    if grab.is_err() {
        shared.state().agents.grabbing.remove(&number);
        let reason = AgentRefusal::NoPicture;
        return Some(AgentReply::Refused { reason });
    }
    None
}

/// Clears a window's in-flight screenshot mark and refuses an unanswered call on unwind,
/// so a panic inside `shell.grab` never wedges `grabbing` (`ScreenshotBusy`).
struct GrabGuard {
    shared: Arc<Shared>,
    number: u64,
    slot_held: bool,
    call: Option<AgentCall>,
}

impl GrabGuard {
    fn new(shared: Arc<Shared>, number: u64, call: AgentCall) -> Self {
        Self {
            shared,
            number,
            slot_held: true,
            call: Some(call),
        }
    }

    fn clear_slot(&mut self) {
        if std::mem::replace(&mut self.slot_held, false) {
            self.shared.state().agents.grabbing.remove(&self.number);
        }
    }

    fn finish(mut self, command: ParentCommand) {
        self.clear_slot();
        self.call = None;
        let _ = self.shared.to_owner.send(command);
    }
}

impl Drop for GrabGuard {
    fn drop(&mut self) {
        self.clear_slot();
        if let Some(call) = self.call.take() {
            let _ = self.shared.to_owner.send(ParentCommand::AgentReply {
                call,
                reply: AgentReply::Refused {
                    reason: AgentRefusal::NoPicture,
                },
            });
        }
    }
}

/// The shell's `frame` as the agent gets it, if it is a picture this build can describe:
/// its sides within bounds, a matrix it knows and planes exactly of its size.
fn screenshot_of(frame: AgentFrame) -> Option<(AgentScreenshot, AgentPlanes)> {
    let matrix = AgentMatrix::from_code(frame.matrix)?;
    let screenshot = AgentScreenshot::new(
        frame.frame_id,
        frame.width,
        frame.height,
        matrix,
        frame.full_range,
    )?;
    let luma = usize::try_from(u64::from(frame.width) * u64::from(frame.height)).ok()?;
    if frame.y.len() != luma || luma + frame.uv.len() != screenshot.planes_len() {
        return None;
    }
    let mut planes = frame.y;
    planes.extend_from_slice(&frame.uv);
    Some((screenshot, AgentPlanes::from(planes)))
}

/// Whether input would reach the host: the owner has not taken over, the session presents
/// and the window holds input with a grant. The core drops input otherwise, unsaid.
fn may_act(driven: &Driven) -> Result<(), AgentRefusal> {
    if driven.is_paused {
        return Err(AgentRefusal::PausedByOwner);
    }
    if driven.viewer.state() != SessionState::Presenting {
        return Err(AgentRefusal::NotPresenting);
    }
    if driven.input != Some(InputState::Controlling) {
        return Err(AgentRefusal::NoInput);
    }
    Ok(())
}

fn send_input(viewer: &ViewerSession, input: AgentInput) {
    match input {
        AgentInput::Key { usage, down } => {
            let transition = if down {
                KeyTransition::Down
            } else {
                KeyTransition::Up
            };
            // The agent names the host's keys: the window's swap is the owner's, for their
            // own typing, and stays as they chose it.
            viewer.unswapped_key(usage, transition);
        }
        AgentInput::Pointer { x, y } => viewer.pointer(x, y),
        AgentInput::Button { button, down, x, y } => {
            let button = match button {
                AgentButton::Primary => Button::Primary,
                AgentButton::Secondary => Button::Secondary,
                AgentButton::Middle => Button::Middle,
            };
            viewer.button(button, down, x, y);
        }
        AgentInput::Wheel { x, y, dx, dy } => viewer.wheel(x, y, dx, dy),
    }
}

/// Starts the agent's clipboard action: `text` goes to the host, or with none the host's
/// text is fetched. None once it started, to be answered when it ends.
fn clipboard(
    shared: &Arc<Shared>,
    call: AgentCall,
    agent: AgentId,
    text: Option<String>,
) -> Option<AgentReply> {
    // Asked of the core with no lock held: a session that settled no clipboard has none.
    let has_clipboard = match driven(shared, agent) {
        Ok(driven) => {
            let features = driven.viewer.features();
            release(driven.viewer);
            features.iter().any(|feature| feature == "clipboard")
        }
        Err(reason) => return Some(AgentReply::Refused { reason }),
    };
    if !has_clipboard {
        let reason = AgentRefusal::NoClipboard;
        return Some(AgentReply::Refused { reason });
    }
    let (number, viewer, asked) = match start_clipboard(shared, call, agent, text) {
        Ok(started) => started,
        Err(reason) => return Some(AgentReply::Refused { reason }),
    };
    // Its events may come before this returns, on this thread: the action is the seat's
    // already, and no lock is held.
    let (direction, operation, clipboard) = asked;
    viewer.clipboard_for(direction, operation, clipboard);
    // A Stop, detach or pause that took the action back before it was asked sent its cancel
    // ahead of the ask: cancelled again, after it, so that it does not run.
    if !shared.state().agents.still_asks(number, operation) {
        viewer.clipboard_cancel_for(operation);
    }
    release(viewer);
    let shared = shared.clone();
    tokio::spawn(async move {
        tokio::time::sleep(CLIPBOARD_WITHIN).await;
        give_up_clipboard(&shared, number, call);
    });
    None
}

/// What the session is asked for the agent's action: its direction, its number and its own
/// clipboard.
type Asked = (ClipboardDirection, NonZeroU64, Arc<dyn PlatformClipboard>);

/// Makes the agent's clipboard action the window's pending one, where it can take one now.
fn start_clipboard(
    shared: &Shared,
    call: AgentCall,
    agent: AgentId,
    text: Option<String>,
) -> Result<(u64, Arc<ViewerSession>, Asked), AgentRefusal> {
    let mut state = shared.state();
    let (number, seat, viewer) = state.agents.driven(agent)?;
    let refused = if seat.is_paused {
        Some(AgentRefusal::PausedByOwner)
    } else if seat.open_clipboard.is_some() || seat.pending.is_some() {
        Some(AgentRefusal::ClipboardBusy)
    } else {
        None
    };
    if let Some(reason) = refused {
        drop(state);
        release(viewer);
        return Err(reason);
    }
    let asked = seat.await_clipboard(call, text);
    drop(state);
    Ok((number, viewer, asked))
}

impl Seat {
    /// The agent's action `call` is about to be asked of the session, under the next number
    /// (never 0, which the window's own actions carry): what it is asked with, its own
    /// clipboard holding `text` for a send and keeping the host's text for a receive.
    fn await_clipboard(&mut self, call: AgentCall, text: Option<String>) -> Asked {
        let direction = match &text {
            Some(_) => ClipboardDirection::Send,
            None => ClipboardDirection::Receive,
        };
        self.operations = self.operations.saturating_add(1);
        let operation = NonZeroU64::new(self.operations).unwrap_or(NonZeroU64::MAX);
        let clipboard = Arc::new(AgentClipboard::new(text));
        self.pending = Some(Pending {
            call,
            direction,
            operation,
            clipboard: clipboard.clone(),
        });
        (direction, operation, clipboard)
    }
}

/// The agent's clipboard action `call` in window `number` did not end in time: it is
/// cancelled and answered so, whether or not an agent still drives the window. A window that
/// closed meanwhile took the action with it, unanswered: that is answered now. A call that
/// was answered already is answered no more.
fn give_up_clipboard(shared: &Shared, number: u64, call: AgentCall) {
    let given_up = shared.state().agents.give_up(number, call);
    let (viewer, pending) = match given_up {
        GiveUp::Answered => return,
        GiveUp::WindowGone => {
            let reason = AgentRefusal::NoSuchWindow;
            reply(shared, call, AgentReply::Refused { reason });
            return;
        }
        GiveUp::Cancel(viewer, pending) => (viewer, pending),
    };
    if let Some(viewer) = viewer {
        // The action of its number alone: the window's own goes on.
        viewer.clipboard_cancel_for(pending.operation);
        release(viewer);
    }
    let reason = AgentRefusal::TimedOut;
    reply(shared, call, AgentReply::Refused { reason });
}

/// The host's features as an agent's info names them: those the wire carries, in the host's
/// order and as many as it carries, where one it could not would have the whole info refused.
fn agent_features(names: Vec<String>) -> Vec<String> {
    names
        .into_iter()
        .filter(|name| agent_feature(name))
        .take(MAX_AGENT_FEATURES)
        .collect()
}

fn host_platform(platform: HostPlatform) -> AgentHostPlatform {
    match platform {
        HostPlatform::Macos => AgentHostPlatform::Macos,
        HostPlatform::Windows => AgentHostPlatform::Windows,
        HostPlatform::Linux => AgentHostPlatform::Linux,
    }
}

fn session_state(state: SessionState) -> AgentSessionState {
    match state {
        SessionState::Connecting => AgentSessionState::Connecting,
        SessionState::Presenting => AgentSessionState::Presenting,
        SessionState::Recovering { .. } => AgentSessionState::Recovering,
        SessionState::Failed { .. } => AgentSessionState::Failed,
        SessionState::Ended { .. } => AgentSessionState::Ended,
    }
}

fn input_state(state: InputState) -> AgentInputState {
    match state {
        InputState::ViewOnly => AgentInputState::ViewOnly,
        InputState::Released => AgentInputState::Released,
        InputState::Controlling => AgentInputState::Controlling,
        InputState::Paused => AgentInputState::Paused,
    }
}

fn stats(viewer: &ViewerSession) -> AgentStats {
    let stats = viewer.stats();
    AgentStats {
        rtt_us: stats.rtt_us,
        frames_presented_per_second: stats.frames_presented_per_second,
        bitrate_received_bps: stats.bitrate_received_bps,
        encoded_width: stats.encoded_width,
        encoded_height: stats.encoded_height,
    }
}

fn displays(viewer: &ViewerSession) -> AgentDisplays {
    let list = viewer.displays();
    let displays = list.displays.iter().take(MAX_AGENT_DISPLAYS);
    let displays = displays
        .map(|display| AgentDisplay {
            id: display.id,
            is_main: display.is_main,
            is_selectable: display.is_selectable,
            pixel_width: display.pixel_width,
            pixel_height: display.pixel_height,
        })
        .collect();
    AgentDisplays {
        available: list.availability == DisplayAvailability::Available,
        current: list.current,
        switching: list.switching,
        displays,
    }
}

fn display_refusal(error: DisplayError) -> AgentRefusal {
    match error {
        DisplayError::HostUnsupported => AgentRefusal::HostUnsupported,
        DisplayError::NotPresenting => AgentRefusal::NotPresenting,
        DisplayError::UnknownDisplay => AgentRefusal::UnknownDisplay,
        DisplayError::NotSelectable => AgentRefusal::NotSelectable,
    }
}

/// The clipboard of one action of the agent's, which the session calls for that action
/// alone: a send reads the agent's text from it, once, and a receive writes the host's text
/// to it, kept for the agent. This computer's clipboard is not behind it.
struct AgentClipboard {
    slot: Mutex<Slot>,
}

enum Slot {
    /// The next read gives this text, once.
    Give(String),
    /// The next write is kept for the agent.
    Take,
    Taken(String),
    /// What was to be given was given.
    Spent,
}

impl AgentClipboard {
    /// With `text` for a send; without it for a receive.
    fn new(text: Option<String>) -> Self {
        let slot = Mutex::new(text.map_or(Slot::Take, Slot::Give));
        Self { slot }
    }

    fn slot(&self) -> std::sync::MutexGuard<'_, Slot> {
        self.slot.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The host's text, where the session wrote one.
    fn taken(&self) -> Option<String> {
        match std::mem::replace(&mut *self.slot(), Slot::Spent) {
            Slot::Taken(text) => Some(text),
            Slot::Give(_) | Slot::Take | Slot::Spent => None,
        }
    }
}

/// A call the action does not make fails: the session reads once for a send and writes once
/// for a receive, and asks this computer's clipboard for access.
impl PlatformClipboard for AgentClipboard {
    fn read_text(&self, _deadline_ms: u32) -> ClipboardRead {
        let mut slot = self.slot();
        match std::mem::replace(&mut *slot, Slot::Spent) {
            Slot::Give(text) => ClipboardRead::Text { text },
            other => {
                *slot = other;
                let reason = ClipboardFailure::Failed;
                ClipboardRead::Failed { reason }
            }
        }
    }

    fn write_text(&self, text: String, _deadline_ms: u32) -> Option<ClipboardFailure> {
        let mut slot = self.slot();
        if !matches!(*slot, Slot::Take) {
            return Some(ClipboardFailure::Failed);
        }
        *slot = Slot::Taken(text);
        None
    }

    fn request_access(&self, _deadline_ms: u32) -> Option<ClipboardFailure> {
        Some(ClipboardFailure::Failed)
    }

    /// Text alone: an agent's action moves text.
    fn read_any(&self, deadline_ms: u32) -> ClipboardRead {
        self.read_text(deadline_ms)
    }

    fn write_picture(&self, _png: Vec<u8>, _deadline_ms: u32) -> Option<ClipboardFailure> {
        Some(ClipboardFailure::Failed)
    }

    fn pictures(&self) -> bool {
        false
    }

    /// Only the window's own clipboard is watched for a sync, never an action's own.
    fn change_mark(&self) -> Option<u64> {
        None
    }
}

/// What the agent holds down in its window's session, so that it is let go of when the
/// agent stops acting there: a key or a button the agent never let go of would stay down on
/// the host under the owner's own typing.
#[derive(Default)]
struct Held {
    /// In the order they went down.
    keys: Vec<u16>,
    buttons: Vec<AgentButton>,
    /// Where the agent's pointer was last.
    point: (u16, u16),
}

impl Held {
    /// The agent's `input` reached the session.
    fn track(&mut self, input: AgentInput) {
        match input {
            AgentInput::Key { usage, down: true } => {
                if !self.keys.contains(&usage) {
                    self.keys.push(usage);
                }
            }
            AgentInput::Key { usage, down: false } => self.keys.retain(|key| *key != usage),
            AgentInput::Pointer { x, y } | AgentInput::Wheel { x, y, .. } => self.point = (x, y),
            AgentInput::Button { button, down, x, y } => {
                self.point = (x, y);
                self.buttons.retain(|held| *held != button);
                if down {
                    self.buttons.push(button);
                }
            }
        }
    }

    /// What lets go of everything held, buttons first and then the keys, the last pressed
    /// first, at the agent's last point; nothing is held after.
    fn let_go(&mut self) -> Vec<AgentInput> {
        let (x, y) = self.point;
        let buttons = self.buttons.drain(..).map(|button| AgentInput::Button {
            button,
            down: false,
            x,
            y,
        });
        let keys = self
            .keys
            .drain(..)
            .rev()
            .map(|usage| AgentInput::Key { usage, down: false });
        buttons.chain(keys).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An agent's info names, in the host's order, the first sixteen of the host's features
    /// that the wire carries: a name it could not carry is left out, where it would have had
    /// the whole info refused.
    #[test]
    fn an_agents_info_names_the_hosts_features_that_the_wire_carries() {
        let mut names = vec!["input".to_owned(), "Clip Board".to_owned(), String::new()];
        names.push("clipboard".to_owned());
        names.extend((0..20).map(|number| format!("extra-{number}")));
        let mut named = vec!["input".to_owned(), "clipboard".to_owned()];
        named.extend((0..14).map(|number| format!("extra-{number}")));
        assert_eq!(agent_features(names), named);
    }

    /// An input that reached the session is kept only for the agent that drives it, in that
    /// session and while it is not paused. Any other key or button press, one a pause, a
    /// Stop, a detach or a new attempt overtook, is let go of at once, a button at its own
    /// point; what presses nothing needs no letting go.
    #[test]
    fn an_input_that_a_pause_or_a_change_of_agent_overtook_is_let_go_of_at_once() {
        let attempt = |number: u64| -> AttemptKey {
            let key = serde_json::json!({
                "owner": "a".repeat(64), "request": "b".repeat(64), "number": number
            });
            serde_json::from_value(key).unwrap()
        };
        let (agent, other) = (AgentId::new().unwrap(), AgentId::new().unwrap());
        let mut seat = Seat {
            attempt: attempt(1),
            viewer: Weak::new(),
            input: None,
            open_clipboard: None,
            operations: 0,
            agent: Some(agent),
            is_paused: false,
            is_stopped: false,
            pending: None,
            held: Held::default(),
        };
        let key = |down| AgentInput::Key { usage: 4, down };
        let button = |down| AgentInput::Button {
            button: AgentButton::Primary,
            down,
            x: 7,
            y: 9,
        };
        assert_eq!(seat.took(agent, attempt(1), key(true)), None);
        assert_eq!(seat.took(other, attempt(1), key(true)), Some(key(false)));
        assert_eq!(
            seat.took(agent, attempt(2), button(true)),
            Some(button(false))
        );
        seat.is_paused = true;
        assert_eq!(
            seat.took(agent, attempt(1), button(true)),
            Some(button(false))
        );
        let pointer = AgentInput::Pointer { x: 1, y: 2 };
        assert_eq!(seat.took(agent, attempt(1), pointer), None);
        assert_eq!(seat.took(agent, attempt(1), key(false)), None);
        assert_eq!(seat.held.let_go(), [key(false)]);
    }

    /// What the agent still holds when it stops acting is let go of at the last point it
    /// reached, buttons before keys and the last key pressed first, once; what it let go of
    /// itself, or pressed twice, is let go of once or not at all.
    #[test]
    fn what_the_agent_holds_is_let_go_of_last_first_at_its_last_point_and_once() {
        let key = |usage, down| AgentInput::Key { usage, down };
        let button = |button, down| AgentInput::Button {
            button,
            down,
            x: 10,
            y: 20,
        };
        let mut held = Held::default();
        let inputs = [
            key(225, true),
            key(4, true),
            key(5, true),
            key(5, false),
            key(4, true),
            button(AgentButton::Primary, true),
            button(AgentButton::Secondary, true),
            button(AgentButton::Secondary, false),
            AgentInput::Pointer { x: 30, y: 40 },
        ];
        for input in inputs {
            held.track(input);
        }
        let up = AgentInput::Button {
            button: AgentButton::Primary,
            down: false,
            x: 30,
            y: 40,
        };
        assert_eq!(held.let_go(), [up, key(4, false), key(225, false)]);
        assert!(held.let_go().is_empty());
    }

    /// A window's seat with no agent's action pending.
    fn clipboard_seat() -> Seat {
        let key = serde_json::json!({
            "owner": "a".repeat(64), "request": "b".repeat(64), "number": 1
        });
        Seat {
            attempt: serde_json::from_value(key).unwrap(),
            viewer: Weak::new(),
            input: None,
            open_clipboard: None,
            operations: 0,
            agent: None,
            is_paused: false,
            is_stopped: false,
            pending: None,
            held: Held::default(),
        }
    }

    const ASKED: AgentCall = AgentCall(7);
    /// The number the window's own actions carry.
    const WINDOWS: u64 = 0;
    const HOSTS: &str = "from the host";

    fn started(direction: ClipboardDirection, operation: u64) -> ClipboardEvent {
        ClipboardEvent::Started {
            direction,
            operation,
        }
    }

    fn ended(
        direction: ClipboardDirection,
        status: ClipboardStatus,
        operation: u64,
    ) -> ClipboardEvent {
        ClipboardEvent::Ended {
            direction,
            status,
            bytes: 0,
            operation,
        }
    }

    /// The window's own receive that begins as the agent asks for one, before the agent's,
    /// is not the agent's: it neither starts nor ends the agent's action, and the clipboard
    /// the agent's is asked with holds nothing of it. The agent's own receive, which begins
    /// after it, is answered with the host's text the session wrote to that clipboard. An
    /// end of an action the agent asked for earlier answers nothing either.
    #[test]
    fn the_windows_own_receive_that_begins_before_the_agents_is_not_the_agents() {
        use ClipboardDirection::Receive;
        let mut seat = clipboard_seat();
        let (_, earlier, _) = seat.await_clipboard(ASKED, None);
        seat.pending = None;
        let (_, ours, clipboard) = seat.await_clipboard(ASKED, None);
        assert!(ours != earlier && ours.get() != WINDOWS);
        assert!(seat.clipboard_event(started(Receive, WINDOWS)).is_none());
        let windows_end = ended(Receive, ClipboardStatus::Success, WINDOWS);
        assert!(seat.clipboard_event(windows_end).is_none());
        let earlier_end = ended(Receive, ClipboardStatus::Success, earlier.get());
        assert!(seat.clipboard_event(earlier_end).is_none());
        assert!(seat.pending.is_some(), "the agent's action still waits");

        assert!(seat.clipboard_event(started(Receive, ours.get())).is_none());
        assert_eq!(clipboard.write_text(HOSTS.to_owned(), 1000), None);
        let end = ended(Receive, ClipboardStatus::Success, ours.get());
        let (pending, answer) = seat.clipboard_event(end).expect("answered");
        assert_eq!(pending.call, ASKED);
        let text = HOSTS.to_owned();
        assert_eq!(answer, AgentReply::Clipboard { text });
        assert!(seat.pending.is_none());
    }

    /// An ask the core refuses outright ends as failed with no `Started` before it, and that
    /// ends the agent's ask with its answer, in either direction. It does not end the
    /// window's action under way, which keeps the agent's next ask refused as busy.
    #[test]
    fn an_ask_the_core_refuses_outright_ends_the_agents_ask_and_only_its_own() {
        for direction in [ClipboardDirection::Send, ClipboardDirection::Receive] {
            let mut seat = clipboard_seat();
            let text = (direction == ClipboardDirection::Send).then(|| "agent text".to_owned());
            let (_, ours, _) = seat.await_clipboard(ASKED, text);
            assert!(seat.clipboard_event(started(direction, WINDOWS)).is_none());
            let end = ended(direction, ClipboardStatus::Failed, ours.get());
            let (pending, answer) = seat.clipboard_event(end).expect("answered");
            assert_eq!(pending.call, ASKED);
            let failed = AgentReply::Refused {
                reason: AgentRefusal::ClipboardFailed,
            };
            assert_eq!(answer, failed);
            assert!(seat.pending.is_none());
            assert_eq!(seat.open_clipboard, Some(WINDOWS), "the window's goes on");
            let windows = ended(direction, ClipboardStatus::Success, WINDOWS);
            assert!(seat.clipboard_event(windows).is_none());
            assert_eq!(seat.open_clipboard, None);
        }
    }

    /// The clipboard the agent's action is asked with is the agent's alone: a send reads the
    /// agent's text from it once and a second read gets none, and a receive writes the
    /// host's text to it, which only a receive takes.
    #[test]
    fn the_clipboard_of_an_agents_action_gives_its_text_once_and_keeps_the_hosts() {
        let send = AgentClipboard::new(Some("agent text".to_owned()));
        let read = send.read_text(1000);
        assert!(matches!(read, ClipboardRead::Text { text } if text == "agent text"));
        assert!(matches!(send.read_text(1000), ClipboardRead::Failed { .. }));
        let refused = Some(ClipboardFailure::Failed);
        assert_eq!(send.write_text(HOSTS.to_owned(), 1000), refused);
        assert_eq!(send.taken(), None);

        let receive = AgentClipboard::new(None);
        assert!(matches!(
            receive.read_text(1000),
            ClipboardRead::Failed { .. }
        ));
        assert_eq!(receive.write_text(HOSTS.to_owned(), 1000), None);
        assert_eq!(receive.write_text("again".to_owned(), 1000), refused);
        assert_eq!(receive.taken().as_deref(), Some(HOSTS));
    }

    /// Seats with one window, 1, whose seat is `seat`, driven by the agent `agent`.
    fn driven_seats(seat: Seat, agent: AgentId) -> Seats {
        let mut seats = Seats::default();
        seats.seats.insert(1, seat);
        seats.driving.insert(agent, 1);
        seats
    }

    /// The agent's clipboard action that was asked for and has not begun is taken back and
    /// answered when its window lets go of the agent (a Stop or a detach) and when the
    /// window's owner pauses it, each with its own reason, so that nothing the agent asked
    /// for runs after it: the give-up that comes later answers nothing. One the session
    /// began goes on, and its end answers it.
    #[test]
    fn a_stop_a_detach_or_a_pause_answers_the_agents_clipboard_action_that_has_not_begun() {
        let agent = AgentId::from_bytes([1; 16]);
        for reason in [AgentRefusal::StoppedByOwner, AgentRefusal::NotAttached] {
            let mut seat = clipboard_seat();
            seat.agent = Some(agent);
            let (_, operation, _) = seat.await_clipboard(ASKED, None);
            let mut seats = driven_seats(seat, agent);
            let told = seats.detach(agent, reason).expect("it drove window 1");
            let withdrawn = told.withdrawn.expect("taken back");
            assert_eq!((withdrawn.call, withdrawn.reason), (ASKED, reason));
            assert_eq!(withdrawn.operation, operation);
            assert!(matches!(seats.give_up(1, ASKED), GiveUp::Answered));
        }

        let mut seat = clipboard_seat();
        seat.await_clipboard(ASKED, Some("agent text".to_owned()));
        let withdrawn = seat.withdraw(AgentRefusal::PausedByOwner);
        let withdrawn = withdrawn.expect("taken back");
        assert_eq!(withdrawn.reason, AgentRefusal::PausedByOwner);
        assert!(seat.pending.is_none());

        // Taken back before or after the session was asked: after the ask, the caller
        // sees that it no longer asks and cancels it behind the ask.
        let mut seat = clipboard_seat();
        let (_, operation, _) = seat.await_clipboard(ASKED, None);
        let mut seats = driven_seats(seat, agent);
        assert!(seats.still_asks(1, operation), "not taken back");
        let seat = seats.seats.get_mut(&1).unwrap();
        assert!(seat.withdraw(AgentRefusal::PausedByOwner).is_some());
        assert!(!seats.still_asks(1, operation), "taken back");

        let mut seat = clipboard_seat();
        seat.agent = Some(agent);
        let (direction, operation, _) = seat.await_clipboard(ASKED, None);
        assert!(seat
            .clipboard_event(started(direction, operation.get()))
            .is_none());
        let mut seats = driven_seats(seat, agent);
        let told = seats.detach(agent, AgentRefusal::StoppedByOwner);
        assert!(told.expect("it drove window 1").withdrawn.is_none());
        let seat = seats.seats.get_mut(&1).unwrap();
        let end = ended(direction, ClipboardStatus::Cancelled, operation.get());
        let (pending, _) = seat.clipboard_event(end).expect("its end answers it");
        assert_eq!(pending.call, ASKED);
    }

    /// A window that closes takes its agent's clipboard action with it: the give-up answers
    /// that call once, as of a window that is gone, and a call that was answered before the
    /// window closed is not answered again.
    #[test]
    fn a_closed_window_has_its_agents_clipboard_call_answered_once() {
        let agent = AgentId::from_bytes([2; 16]);
        let mut seat = clipboard_seat();
        seat.await_clipboard(ASKED, None);
        let mut seats = driven_seats(seat, agent);
        assert!(seats.forget(1).is_none());
        assert!(matches!(seats.give_up(1, ASKED), GiveUp::WindowGone));
        assert!(matches!(seats.give_up(1, ASKED), GiveUp::Answered));

        let mut seat = clipboard_seat();
        let (direction, operation, _) = seat.await_clipboard(ASKED, None);
        let end = ended(direction, ClipboardStatus::Success, operation.get());
        assert!(seat.clipboard_event(end).is_some(), "answered");
        let mut seats = driven_seats(seat, agent);
        assert!(seats.forget(1).is_none());
        assert!(matches!(seats.give_up(1, ASKED), GiveUp::Answered));
    }
}
