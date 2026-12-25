//! Clipboard text on a `direct` session that settled `clipboard` (the viewer shell design,
//! "Clipboard"): the session crate's `ClipboardEngine` in the viewer's role, under the rules
//! of `docs/clipboard.md`. While the session syncs its clipboard, the automatic actions that
//! keep the two clipboards in step (a change of this computer's clipboard, the host's
//! answer that its own changed, a paste, a copy, and on an application's window its focus),
//! and the explicit ones a caller beside the shell asks for, one at a time, at most 256
//! KiB, and success said only after the destination's own clipboard call succeeded.
//!
//! This module is the engine's caller and nothing else. It is pure: a call of the platform's
//! clipboard leaves as a [`Job`] for a thread that may block, and comes back as a [`Done`];
//! messages for the host wait here until the session's one-slot lane takes them; time is an
//! argument, in nanoseconds on one clock that never goes back.
//!
//! What it never does: start a second call of the platform while one is under way (the read
//! of the clipboard's change mark, which reads no contents, aside), write
//! twice, read back what it wrote, or keep the text beyond the call that needs it. The text
//! is in the engine, in a job and on the authenticated connection, and in nothing that can
//! be printed: neither [`Job`] nor [`Done`] has a `Debug`.

use crate::facade::{
    ClipboardDirection, ClipboardEvent, ClipboardFailure, ClipboardNotice, ClipboardRead,
    ClipboardStatus, ClipboardSyncMode, PlatformClipboard,
};
use rdx_input::viewer::{ClipboardChord, PasteHoldId};
use rdx_session::clipboard::keys::{KeysPolicy, KeysStep, MoveOutcome, Reach, Release};
use rdx_session::clipboard::{
    Accepts, ClipboardEngine, ClipboardMessage, Content, Direction, Effect, OperationId, Role,
    Settled, StartError, Status,
};
use std::collections::VecDeque;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::num::NonZeroU64;
use std::sync::Arc;

/// How many messages may wait for the lane. The engine makes one for a step of an action
/// and the transfer's own are asked for one at a time, so more answers to the host than
/// this is a host that drives the engine outside its protocol, and more of the shell's
/// own asks is a shell that asks faster than the lane writes: the host's ends the session,
/// the shell's is refused.
const WAITING_LIMIT: usize = 8;
/// What starting an action may add to the lane before the action is over: its request,
/// and the cancellation of it.
const START_ROOM: usize = 2;
/// How long the platform may take over a request for access.
const ACCESS_WITHIN_MS: u32 = 15_000;
/// How many dropped pastes are remembered as said: a paste is dropped by its answer or by
/// the input lane, at most once each, and only the newest few can still be told twice.
const SAID_DROPS: usize = 8;
/// How often a session that syncs looks at this computer's clipboard mark.
const MARK_EVERY_NS: u64 = 250_000_000;
/// How often a session that syncs asks the host whether its clipboard changed. Each ask
/// waits for no change, so a paste behind it waits for one round trip at most.
const PULL_EVERY_NS: u64 = 300_000_000;

/// A host that broke the clipboard's protocol. The session ends on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Broken;

/// An action asked for with a clipboard of its own
/// ([`ViewerSession::clipboard_for`](crate::facade::ViewerSession::clipboard_for)): the number
/// its events carry, and the clipboard its calls go to in place of this computer's.
pub(crate) struct Own {
    pub(crate) operation: NonZeroU64,
    pub(crate) clipboard: Arc<dyn PlatformClipboard>,
}

/// The number the events of an action carry: 0 for one asked for without its own clipboard.
pub(crate) fn operation_of(own: Option<&Own>) -> u64 {
    own.map_or(0, |own| own.operation.get())
}

/// One call of a clipboard, to be made on a thread that may block: of the action's own
/// clipboard where `own` names one, else of the platform's.
pub(crate) enum Job {
    Read {
        id: OperationId,
        /// A picture may be read where the clipboard holds no text: `clipboard-images` was
        /// settled.
        pictures: bool,
        deadline_ms: u32,
        own: Option<Arc<dyn PlatformClipboard>>,
    },
    Write {
        id: OperationId,
        text: String,
        deadline_ms: u32,
        own: Option<Arc<dyn PlatformClipboard>>,
    },
    /// Write a picture, as PNG.
    WritePicture {
        id: OperationId,
        png: Vec<u8>,
        deadline_ms: u32,
        own: Option<Arc<dyn PlatformClipboard>>,
    },
    Access {
        deadline_ms: u32,
    },
    /// Read this computer's clipboard mark, which says whether anything was copied here.
    Mark,
}

/// What a call of the platform's clipboard came back with.
pub(crate) enum Done {
    Read {
        id: OperationId,
        read: ClipboardRead,
    },
    /// None when the platform's write succeeded. `TimedOut` is a write of which it is not
    /// known whether the clipboard changed.
    Write {
        id: OperationId,
        failure: Option<ClipboardFailure>,
    },
    Access {
        failure: Option<ClipboardFailure>,
    },
    /// The mark this computer's clipboard has, or None where it has none.
    Mark(Option<u64>),
}

/// The call of the platform that is under way.
#[derive(PartialEq, Eq)]
enum Calling {
    Read(OperationId),
    Write(OperationId),
    Access,
}

/// A message for the host, and who it is owed to.
struct Waiting {
    message: ClipboardMessage,
    /// It was made in answer to a message of the host's, and not by a call of the shell's
    /// or of the platform's.
    is_answer: bool,
}

/// The action under way, as the shell is told of it.
struct Action {
    id: OperationId,
    direction: ClipboardDirection,
    /// The size of the text, once it is known.
    bytes: u32,
    /// Asked for by the sync, not by a caller: the shell is told nothing of it, bar one
    /// "allow access" event per session.
    is_automatic: bool,
    /// An automatic ask whether the host's clipboard changed, made on a schedule: one that
    /// found no change is not noted.
    is_poll: bool,
    /// Of an automatic action, the text or picture that moves, once it is known: it is what
    /// the two computers hold alike when the action succeeds.
    fingerprint: Option<u64>,
    /// Of an automatic action, the text or picture was what the last one moved, so nothing
    /// moves.
    is_unchanged: bool,
    /// The paste holds the keys started this action for: its end says whether each held
    /// key goes on.
    keys_paste: Vec<PasteHoldId>,
    /// Asked for with a clipboard of its own: its calls go there, and never to this
    /// computer's.
    own: Option<Own>,
}

impl Action {
    fn operation(&self) -> u64 {
        operation_of(self.own.as_ref())
    }
}

/// What an automatic action came to, for the log. Its direction, size and result, never the
/// text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Note {
    pub(crate) direction: ClipboardDirection,
    pub(crate) status: ClipboardStatus,
    pub(crate) bytes: u32,
    /// The text was the same as the last one that moved, and nothing was sent or written.
    pub(crate) is_unchanged: bool,
    /// A receive that did not start, because this computer's newer text did not get to the
    /// host: writing the host's older text over it would lose it.
    pub(crate) is_local_unsent: bool,
}

/// What of a text or a picture is kept between automatic actions: enough to tell it again,
/// not its contents. A text and a picture of the same bytes are told apart.
fn fingerprint(moved: Moved<'_>) -> u64 {
    let mut hasher = DefaultHasher::new();
    moved.hash(&mut hasher);
    hasher.finish()
}

/// What an action moves, as its fingerprint is taken.
#[derive(Clone, Copy, Hash)]
enum Moved<'a> {
    Text(&'a str),
    Picture(&'a [u8]),
}

impl Moved<'_> {
    fn len(self) -> usize {
        match self {
            Self::Text(text) => text.len(),
            Self::Picture(png) => png.len(),
        }
    }

    fn is_empty(self) -> bool {
        self.len() == 0
    }
}

/// What the input lane noted for the session thread's [`KeysPolicy`]: a chord, with the
/// paste hold it began where it began one, a gain or a loss of focus, or a paste the lane
/// dropped by itself (its deadline, or a full queue).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeysNote {
    Chord {
        chord: ClipboardChord,
        hold: Option<PasteHoldId>,
    },
    FocusGained,
    FocusLost,
    PasteDropped(PasteHoldId),
}

pub(crate) struct Clipboard {
    engine: ClipboardEngine,
    policy: KeysPolicy,
    mode: ClipboardSyncMode,
    /// `set_sync_mode(Bidirectional)` has already asked the platform for clipboard access once
    /// in this session.
    asked_access_on_sync: bool,
    reach: Reach,
    /// What becomes of each held paste, for the input lane, oldest first.
    releases: Vec<(PasteHoldId, Release)>,
    /// The newest dropped pastes that were said, so that none is said twice.
    said_drops: VecDeque<PasteHoldId>,
    /// The session's sync mode, for the input lane, taken once after it changed.
    lane_sync: Option<ClipboardSyncMode>,
    /// Messages for the host, oldest first.
    waiting: VecDeque<Waiting>,
    action: Option<Action>,
    calling: Option<Calling>,
    events: Vec<ClipboardEvent>,
    jobs: Vec<Job>,
    /// The newest automatic action asked for that could not start yet.
    queued: Option<ClipboardDirection>,
    /// An action asked for while an automatic one was under way: it starts as soon as that
    /// one ends, before any automatic action.
    asked: Option<(ClipboardDirection, Option<Own>)>,
    /// Turning sync on asked for clipboard access while something was under way: it is
    /// asked as soon as nothing is.
    access_owed: bool,
    /// The pastes the queued send is for: a paste that came while an action was under way.
    queued_pastes: Vec<PasteHoldId>,
    /// The last mark of this computer's clipboard that was read, once one was.
    seen_mark: Option<Option<u64>>,
    /// A read of the mark is out.
    is_marking: bool,
    /// When the mark is read next, and the host next asked whether its clipboard changed.
    next_mark_ns: u64,
    next_pull_ns: u64,
    /// The text the last successful automatic action moved.
    synced: Option<u64>,
    /// The last automatic send failed, so this computer may hold text the host does not.
    is_local_unsent: bool,
    /// The shell was told once that clipboard access is needed.
    has_asked_for_access: bool,
    notes: Vec<Note>,
}

impl Clipboard {
    /// The clipboard of a session with initial sync mode `mode`.
    pub(crate) fn new(mode: ClipboardSyncMode, reach: Reach, settled: Settled) -> Self {
        Self {
            engine: ClipboardEngine::new(Role::Viewer, settled),
            policy: KeysPolicy::new(mode != ClipboardSyncMode::Off, reach),
            mode,
            asked_access_on_sync: false,
            reach,
            releases: Vec::new(),
            said_drops: VecDeque::new(),
            lane_sync: None,
            waiting: VecDeque::new(),
            action: None,
            calling: None,
            events: Vec::new(),
            jobs: Vec::new(),
            queued: None,
            asked: None,
            access_owed: false,
            queued_pastes: Vec::new(),
            seen_mark: None,
            is_marking: false,
            next_mark_ns: 0,
            next_pull_ns: 0,
            synced: None,
            is_local_unsent: false,
            has_asked_for_access: false,
            notes: Vec::new(),
        }
    }

    /// What the shell is to be told, in order, since this was last asked.
    pub(crate) fn take_events(&mut self) -> Vec<ClipboardEvent> {
        std::mem::take(&mut self.events)
    }

    /// What the automatic actions came to since this was last asked.
    pub(crate) fn take_notes(&mut self) -> Vec<Note> {
        std::mem::take(&mut self.notes)
    }

    /// The calls of the platform that are to be made now.
    pub(crate) fn take_jobs(&mut self) -> Vec<Job> {
        std::mem::take(&mut self.jobs)
    }

    /// Whether something here moves without a wake: a message waits for the lane, or an
    /// action has a deadline.
    pub(crate) fn is_busy(&self) -> bool {
        !self.waiting.is_empty() || self.engine.busy()
    }

    /// Whether the session syncs (either direction), and so polls on a schedule.
    pub(crate) fn is_syncing(&self) -> bool {
        self.mode != ClipboardSyncMode::Off
    }

    /// Whether an automatic clipboard action in `direction` is allowed by the current sync mode.
    pub(crate) fn allows_automatic(&self, direction: ClipboardDirection) -> bool {
        match (self.mode, direction) {
            (ClipboardSyncMode::Off, _) => false,
            (ClipboardSyncMode::ReceiveOnly, ClipboardDirection::Receive) => true,
            (ClipboardSyncMode::ReceiveOnly, ClipboardDirection::Send) => false,
            (ClipboardSyncMode::Bidirectional, _) => true,
        }
    }

    /// The session is admitted with `clipboard` settled: the host is told that this side
    /// takes part. A session in `Bidirectional` mode sends this computer's text first, once
    /// the host has said that it takes part; `ReceiveOnly` never reads the local clipboard
    /// automatically.
    pub(crate) fn connected(&mut self, now_ns: u64) {
        let effects = self.engine.set_connected(true);
        self.apply(effects, now_ns, false);
        if self.mode == ClipboardSyncMode::Bidirectional {
            // The mark is read before the text the session starts with, so that a copy made
            // after that read moves it again.
            if !self.is_marking {
                self.is_marking = true;
                self.next_mark_ns = now_ns.saturating_add(MARK_EVERY_NS);
                self.jobs.push(Job::Mark);
            }
            self.start_automatic(ClipboardDirection::Send, now_ns);
        }
    }

    /// What the sync's schedule asks for at `now_ns`: in `Bidirectional`, a read of this
    /// computer's clipboard mark; in both `ReceiveOnly` and `Bidirectional`, an ask whether
    /// the host's clipboard changed, each on its own interval, and only while nothing stands
    /// in the way. A host that cannot say whether its clipboard changed is never asked so;
    /// its text comes here as the view loses focus.
    pub(crate) fn due(&mut self, now_ns: u64) {
        if self.mode == ClipboardSyncMode::Off || !self.engine.available() {
            return;
        }
        if self.mode == ClipboardSyncMode::Bidirectional
            && !self.is_marking
            && now_ns >= self.next_mark_ns
        {
            self.is_marking = true;
            self.next_mark_ns = now_ns.saturating_add(MARK_EVERY_NS);
            self.jobs.push(Job::Mark);
        }
        let is_waiting = self.queued.is_some()
            || (self.mode == ClipboardSyncMode::Bidirectional && self.is_local_unsent);
        if self.reach.keys && now_ns >= self.next_pull_ns && !is_waiting && self.may_begin() {
            self.next_pull_ns = now_ns.saturating_add(PULL_EVERY_NS);
            self.pull(0, now_ns, true);
        }
    }

    /// Changes this session's sync mode (`Off`, `ReceiveOnly`, or `Bidirectional`).
    /// Entering `Bidirectional` asks the platform for access once per session and sends this
    /// computer's text at once; `ReceiveOnly` pulls from the host without reading this
    /// device's clipboard automatically; `Off` stops all automatic moves and forwards any
    /// held pastes.
    pub(crate) fn set_sync_mode(&mut self, mode: ClipboardSyncMode, now_ns: u64) {
        let prev = self.mode;
        self.mode = mode;
        self.lane_sync = Some(mode);
        let _ = self.policy.set_sync(mode != ClipboardSyncMode::Off);
        match mode {
            ClipboardSyncMode::Bidirectional => {
                if prev != ClipboardSyncMode::Bidirectional && !self.asked_access_on_sync {
                    self.asked_access_on_sync = true;
                    // Access is asked for first: the send waits for its answer, as every action
                    // waits for a call of the platform that is out.
                    self.step(KeysStep::Access, now_ns);
                }
                self.next_pull_ns = 0;
                self.start_automatic(ClipboardDirection::Send, now_ns);
            }
            ClipboardSyncMode::ReceiveOnly | ClipboardSyncMode::Off => {
                self.is_local_unsent = false;
                if mode == ClipboardSyncMode::ReceiveOnly {
                    self.next_pull_ns = 0;
                    if self.queued == Some(ClipboardDirection::Send) {
                        self.queued = None;
                    }
                } else {
                    self.queued = None;
                }
                for hold in std::mem::take(&mut self.queued_pastes) {
                    self.releases.push((hold, Release::Forward));
                }
            }
        }
    }

    /// Turns sync on (`Bidirectional`) or off (`Off`) for this session.
    #[cfg(test)]
    pub(crate) fn set_sync(&mut self, sync: bool, now_ns: u64) {
        self.set_sync_mode(
            if sync {
                ClipboardSyncMode::Bidirectional
            } else {
                ClipboardSyncMode::Off
            },
            now_ns,
        );
    }

    /// The session's sync mode, once after it changed, so the input lane holds the next
    /// paste only while `Bidirectional`.
    pub(crate) fn take_lane_sync(&mut self) -> Option<ClipboardSyncMode> {
        self.lane_sync.take()
    }

    /// The session is over: the action under way ends as cancelled, or as not known where
    /// the platform was already writing. Nothing is sent, and a call of the platform that
    /// is still out comes back to nothing.
    pub(crate) fn disconnected(&mut self, now_ns: u64) {
        self.waiting.clear();
        self.queued = None;
        self.access_owed = false;
        if let Some((direction, own)) = self.asked.take() {
            self.ended_unbegun(direction, own.as_ref(), ClipboardStatus::Failed);
        }
        for hold in std::mem::take(&mut self.queued_pastes) {
            self.releases.push((hold, Release::DropPaste));
        }
        let effects = self.engine.disconnected();
        self.apply(effects, now_ns, false);
        // A read or a write that is still out is the engine's to wait for, so it stays.
        let was_asking = |calling: &mut Calling| *calling == Calling::Access;
        if self.calling.take_if(was_asking).is_some() {
            let status = ClipboardStatus::Cancelled;
            self.events.push(ClipboardEvent::Access { status });
        }
    }

    /// An action the person asked for. Every ask is answered. One that cannot start ends
    /// at once as failed, with no `Started` before it: the session is over, the host has
    /// not said that it takes part, a call of the platform is still out (a request for
    /// access, or the read of an action that was cancelled), or the lane has no room for
    /// another action's messages. The one ask that is told nothing is one made while an
    /// action the shell was told of is under way: that action goes on, and the `Ended` that
    /// comes is its own.
    ///
    /// An ask with a clipboard of its own (`own`) calls that one alone, and one made while
    /// an action the shell was told of is under way ends at once as failed, with its number:
    /// its asker is told that it did not begin, and the action under way goes on.
    ///
    /// An ask made while an automatic action is under way waits for that one to end and
    /// starts before any other; a second such ask while the first waits ends as failed.
    pub(crate) fn start(&mut self, direction: ClipboardDirection, own: Option<Own>, now_ns: u64) {
        let is_under_way = self
            .action
            .as_ref()
            .is_some_and(|action| !action.is_automatic);
        if is_under_way && own.is_none() {
            return;
        }
        if is_under_way || self.asked.is_some() {
            self.ended_unbegun(direction, own.as_ref(), ClipboardStatus::Failed);
            return;
        }
        if self
            .action
            .as_ref()
            .is_some_and(|action| action.is_automatic)
        {
            self.asked = Some((direction, own));
            return;
        }
        self.begin_asked(direction, own, now_ns);
    }

    fn begin_asked(&mut self, direction: ClipboardDirection, own: Option<Own>, now_ns: u64) {
        let operation = operation_of(own.as_ref());
        if self.begin(direction, now_ns, false, own).is_err() {
            self.events.push(ClipboardEvent::Ended {
                direction,
                status: ClipboardStatus::Failed,
                bytes: 0,
                operation,
            });
        }
    }

    /// An ask that never began is answered: `Ended` with no `Started` before it.
    fn ended_unbegun(
        &mut self,
        direction: ClipboardDirection,
        own: Option<&Own>,
        status: ClipboardStatus,
    ) {
        self.events.push(ClipboardEvent::Ended {
            direction,
            status,
            bytes: 0,
            operation: operation_of(own),
        });
    }

    /// An action the window's focus asks for: what it came to goes to [`Self::take_notes`],
    /// and the shell is told nothing of it except one "allow access" event per session,
    /// when a send finds that access is needed (see `settle_local_text`). A receive is
    /// skipped while this computer's text is unsent. Only the newest such ask is kept while
    /// it cannot start, because an action is under way, a call of the platform is out, or the
    /// host has not yet said that it takes part; it starts as soon as it can. One that
    /// cannot start for any other reason is let go.
    pub(crate) fn start_automatic(&mut self, direction: ClipboardDirection, now_ns: u64) {
        // A paste waits for the send that is queued for it, and a receive must not take its
        // place.
        if direction == ClipboardDirection::Receive
            && (!self.queued_pastes.is_empty() || self.queued == Some(ClipboardDirection::Send))
        {
            return;
        }
        self.queued = Some(direction);
        self.start_queued(now_ns);
    }

    fn start_queued(&mut self, now_ns: u64) {
        if self.action.is_some() || self.calling.is_some() {
            return;
        }
        if std::mem::take(&mut self.access_owed) {
            // The send that turning sync on queued waits for the answer.
            self.request_access();
            return;
        }
        if let Some((direction, own)) = self.asked.take() {
            self.begin_asked(direction, own, now_ns);
            return;
        }
        let Some(direction) = self.queued.take() else {
            return;
        };
        if direction == ClipboardDirection::Receive && self.is_local_unsent {
            self.notes.push(Note {
                direction,
                status: ClipboardStatus::NoText,
                bytes: 0,
                is_unchanged: false,
                is_local_unsent: true,
            });
            return;
        }
        match self.begin(direction, now_ns, true, None) {
            Ok(()) => {
                if let Some(action) = self.action.as_mut() {
                    action.keys_paste = std::mem::take(&mut self.queued_pastes);
                }
            }
            Err(StartError::Busy | StartError::Disconnected | StartError::NotAvailable) => {
                self.queued = Some(direction);
            }
            Err(StartError::WrongRole | StartError::Entropy | StartError::NotSettled) => {
                for hold in std::mem::take(&mut self.queued_pastes) {
                    self.drop_paste(hold);
                }
                self.notes.push(Note {
                    direction,
                    status: ClipboardStatus::Failed,
                    bytes: 0,
                    is_unchanged: false,
                    is_local_unsent: false,
                })
            }
        }
    }

    /// Whether an action may start now: none is under way, no call of the platform is out,
    /// and the lane has room for its messages.
    fn may_begin(&self) -> bool {
        let own = self.waiting.iter().filter(|waiting| !waiting.is_answer);
        let has_room = own.count() + START_ROOM <= WAITING_LIMIT;
        self.action.is_none() && self.calling.is_none() && has_room
    }

    /// Starts an action that nothing is in the way of, or says what is.
    fn begin(
        &mut self,
        direction: ClipboardDirection,
        now_ns: u64,
        is_automatic: bool,
        own_clipboard: Option<Own>,
    ) -> Result<(), StartError> {
        if !self.may_begin() {
            return Err(StartError::Busy);
        }
        let wire = match direction {
            ClipboardDirection::Send => Direction::Send,
            ClipboardDirection::Receive => Direction::Receive,
        };
        let (id, effects) = self.engine.start(wire, now_ns)?;
        let operation = operation_of(own_clipboard.as_ref());
        let is_persons = !is_automatic && own_clipboard.is_none();
        self.action = Some(Action {
            id,
            direction,
            bytes: 0,
            is_automatic,
            is_poll: false,
            fingerprint: None,
            is_unchanged: false,
            keys_paste: Vec::new(),
            own: own_clipboard,
        });
        if is_persons {
            // The person has taken the two clipboards into their own hands.
            self.is_local_unsent = false;
        }
        if !is_automatic {
            self.events.push(ClipboardEvent::Started {
                direction,
                operation,
            });
        }
        self.apply(effects, now_ns, false);
        Ok(())
    }

    /// Cancels the action under way. A write the platform has begun is not taken back: the
    /// action then ends as not known.
    pub(crate) fn cancel(&mut self, now_ns: u64) {
        // The action asked for has not begun: it is let go, and the automatic one before it
        // goes on.
        if let Some((direction, own)) = self.asked.take() {
            self.ended_unbegun(direction, own.as_ref(), ClipboardStatus::Cancelled);
            return;
        }
        let effects = self.engine.cancel();
        self.apply(effects, now_ns, false);
    }

    /// Cancels the action under way only where it is the one asked for as `operation`.
    pub(crate) fn cancel_for(&mut self, operation: NonZeroU64, now_ns: u64) {
        let is_asked = |(_, own): &mut (ClipboardDirection, Option<Own>)| {
            operation_of(own.as_ref()) == operation.get()
        };
        if let Some((direction, own)) = self.asked.take_if(is_asked) {
            self.ended_unbegun(direction, own.as_ref(), ClipboardStatus::Cancelled);
            return;
        }
        let is_under_way = self
            .action
            .as_ref()
            .is_some_and(|action| action.operation() == operation.get());
        if is_under_way {
            self.cancel(now_ns);
        }
    }

    /// The clipboard of its own that the action `id` calls, where it was asked with one.
    fn own_clipboard(&self, id: &OperationId) -> Option<Arc<dyn PlatformClipboard>> {
        let action = self.action.as_ref().filter(|action| action.id == *id)?;
        action.own.as_ref().map(|own| own.clipboard.clone())
    }

    /// Asks the platform for clipboard access. One that cannot be asked now, because an
    /// action or another call of the platform is under way, is told that it failed. The
    /// one that is told nothing is a second request while the first is out: the answer
    /// that comes is for both.
    pub(crate) fn request_access(&mut self) {
        if self.calling == Some(Calling::Access) {
            return;
        }
        if self.calling.is_some() || self.engine.busy() {
            let status = ClipboardStatus::Failed;
            self.events.push(ClipboardEvent::Access { status });
            return;
        }
        self.calling = Some(Calling::Access);
        self.jobs.push(Job::Access {
            deadline_ms: ACCESS_WITHIN_MS,
        });
    }

    /// What the input lane noted. A paste the lane holds is sent on at once unless the
    /// policy moves this computer's text for it.
    pub(crate) fn keys(&mut self, note: KeysNote, now_ns: u64) {
        match note {
            KeysNote::Chord { chord, hold } => {
                let step = self.policy.chord(chord);
                if step == KeysStep::Send && self.mode == ClipboardSyncMode::Bidirectional {
                    self.send_for_keys(hold, now_ns);
                    return;
                }
                if let Some(hold) = hold {
                    self.releases.push((hold, Release::Forward));
                }
                if step != KeysStep::Send {
                    self.step(step, now_ns);
                }
            }
            // Coming back to the view, what was copied here meanwhile goes to the host.
            KeysNote::FocusGained => {
                if self.mode == ClipboardSyncMode::Bidirectional {
                    self.start_automatic(ClipboardDirection::Send, now_ns);
                }
            }
            // Leaving it, what was copied there comes here: by an armed copy's last ask,
            // and from a host that cannot say whether its clipboard changed, by a receive.
            KeysNote::FocusLost => {
                let step = self.policy.focus_lost();
                if self.mode != ClipboardSyncMode::Off && !self.reach.keys {
                    self.start_automatic(ClipboardDirection::Receive, now_ns);
                }
                self.step(step, now_ns);
            }
            KeysNote::PasteDropped(hold) => self.say_dropped(hold),
        }
    }

    /// Whether each held paste key goes on, oldest first, once.
    pub(crate) fn take_releases(&mut self) -> Vec<(PasteHoldId, Release)> {
        std::mem::take(&mut self.releases)
    }

    fn step(&mut self, step: KeysStep, now_ns: u64) {
        match step {
            KeysStep::Nothing => {}
            KeysStep::Send => self.send_for_keys(None, now_ns),
            KeysStep::Pull { wait_ms } => self.pull(wait_ms, now_ns, false),
            KeysStep::Access if self.calling.is_some() || self.engine.busy() => {
                self.access_owed = true;
            }
            KeysStep::Access => self.request_access(),
        }
    }

    /// Sends this computer's text for a paste, as an automatic send. One that cannot start
    /// because an action or a call of the platform is under way waits for it, with the paste;
    /// one that cannot start for any other reason drops the paste the lane holds for it.
    fn send_for_keys(&mut self, hold: Option<PasteHoldId>, now_ns: u64) {
        // The person's keys move this computer's clipboard, never an action's own.
        match self.begin(ClipboardDirection::Send, now_ns, true, None) {
            Ok(()) => {
                if let Some(action) = self.action.as_mut() {
                    action.keys_paste.extend(hold);
                }
            }
            Err(StartError::Busy) => {
                self.queued = Some(ClipboardDirection::Send);
                self.queued_pastes.extend(hold);
            }
            Err(_) => {
                if let Some(hold) = hold {
                    self.drop_paste(hold);
                }
            }
        }
    }

    /// Asks the host for its text if it changed, as an automatic receive. Under the same
    /// rule as every action: not while another is under way, a call of the platform is
    /// out, or the lane is full. A copy's ask (`is_poll` false) is the person's own word that
    /// the host's text is the newer; the schedule's is not.
    fn pull(&mut self, wait_ms: u16, now_ns: u64, is_poll: bool) {
        if !self.may_begin() {
            return;
        }
        let Ok((id, effects)) = self.engine.start_changed(wait_ms, now_ns) else {
            return;
        };
        self.action = Some(Action {
            id,
            direction: ClipboardDirection::Receive,
            bytes: 0,
            is_automatic: true,
            is_poll,
            fingerprint: None,
            is_unchanged: false,
            keys_paste: Vec::new(),
            own: None,
        });
        if !is_poll {
            self.is_local_unsent = false;
        }
        self.apply(effects, now_ns, false);
    }

    fn drop_paste(&mut self, hold: PasteHoldId) {
        self.releases.push((hold, Release::DropPaste));
        self.say_dropped(hold);
    }

    /// Tells the shell that the paste of `hold` was not sent, once for that paste.
    fn say_dropped(&mut self, hold: PasteHoldId) {
        if self.said_drops.contains(&hold) {
            return;
        }
        if self.said_drops.len() == SAID_DROPS {
            self.said_drops.pop_front();
        }
        self.said_drops.push_back(hold);
        self.events.push(ClipboardEvent::KeysNotice {
            notice: ClipboardNotice::PasteDropped,
        });
    }

    /// One clipboard message from the host. `Broken` for one outside the protocol, and for
    /// a host whose messages leave more answers waiting than the protocol can ask for.
    pub(crate) fn receive(&mut self, message: ClipboardMessage, now_ns: u64) -> Result<(), Broken> {
        let effects = self
            .engine
            .on_message(message, now_ns)
            .map_err(|_| Broken)?;
        self.apply(effects, now_ns, true);
        self.start_queued(now_ns);
        let answers = self.waiting.iter().filter(|waiting| waiting.is_answer);
        if answers.count() > WAITING_LIMIT {
            return Err(Broken);
        }
        Ok(())
    }

    /// The action's deadline.
    pub(crate) fn tick(&mut self, now_ns: u64) {
        let effects = self.engine.tick(now_ns);
        self.apply(effects, now_ns, false);
        self.start_queued(now_ns);
    }

    /// A call of the platform came back. One that is no longer waited for comes to nothing.
    pub(crate) fn done(&mut self, done: Done, now_ns: u64) {
        self.finish_call(done, now_ns);
        self.start_queued(now_ns);
    }

    fn finish_call(&mut self, done: Done, now_ns: u64) {
        let effects = match done {
            Done::Read { id, read } => {
                if self.calling != Some(Calling::Read(id.clone())) {
                    return;
                }
                self.calling = None;
                let result = match read {
                    ClipboardRead::Text { text } => {
                        self.sized(&id, text.len());
                        Ok((!self.has_nothing_to_move(&id, Moved::Text(&text))).then_some(text))
                    }
                    ClipboardRead::Picture { png } => {
                        self.sized(&id, png.len());
                        if self.has_nothing_to_move(&id, Moved::Picture(&png)) {
                            Ok(None)
                        } else {
                            // The engine checks the PNG; one that does not parse fails.
                            let effects = self.engine.read_picture(&id, png, now_ns);
                            self.apply(effects, now_ns, false);
                            return;
                        }
                    }
                    ClipboardRead::Failed {
                        reason: ClipboardFailure::NoText,
                    } => Ok(None),
                    ClipboardRead::Failed { reason } => Err(status_of(reason)),
                };
                self.engine.read_completed(&id, result, now_ns)
            }
            Done::Write { id, failure } => {
                if self.calling != Some(Calling::Write(id.clone())) {
                    return;
                }
                self.calling = None;
                match failure {
                    None => self.engine.write_completed(&id, Status::Success, now_ns),
                    // The call is over, so nothing is still writing: not known, and settled.
                    Some(ClipboardFailure::TimedOut) => {
                        self.engine.write_quiesced_unknown(&id, now_ns)
                    }
                    Some(reason) => self.engine.write_completed(&id, status_of(reason), now_ns),
                }
            }
            Done::Access { failure } => {
                let was_asking = |calling: &mut Calling| *calling == Calling::Access;
                if self.calling.take_if(was_asking).is_some() {
                    let status = failure.map_or(Status::Success, status_of);
                    self.events.push(ClipboardEvent::Access {
                        status: told(status),
                    });
                    // Access may let the text that could not be read go to the host now.
                    if status == Status::Success && self.mode == ClipboardSyncMode::Bidirectional {
                        self.start_automatic(ClipboardDirection::Send, now_ns);
                    }
                }
                return;
            }
            Done::Mark(mark) => {
                self.is_marking = false;
                let seen = self.seen_mark.replace(mark);
                // The first mark of a session is where it starts; its text went at connect.
                let is_copied = seen.is_some_and(|seen| seen != mark) && mark.is_some();
                if is_copied && self.mode == ClipboardSyncMode::Bidirectional {
                    // What was copied here is newer than anything of the host's until it is
                    // on the host: no receive writes over it meanwhile.
                    self.is_local_unsent = true;
                    self.start_automatic(ClipboardDirection::Send, now_ns);
                }
                return;
            }
        };
        self.apply(effects, now_ns, false);
    }

    /// The message the lane is to take next. It stays the next one until [`Self::sent`].
    pub(crate) fn next_message(&mut self) -> Option<ClipboardMessage> {
        if self.waiting.is_empty() {
            // A transfer's own messages are made one at a time, as the lane takes them.
            let message = self.engine.next_transfer_message()?;
            let is_answer = false;
            self.waiting.push_back(Waiting { message, is_answer });
        }
        let next = self.waiting.front()?;
        Some(next.message.clone())
    }

    /// The lane took the message [`Self::next_message`] gave.
    pub(crate) fn sent(&mut self) {
        self.waiting.pop_front();
    }

    fn sized(&mut self, id: &OperationId, bytes: usize) {
        if let Some(action) = self.action.as_mut().filter(|action| action.id == *id) {
            action.bytes = u32::try_from(bytes).unwrap_or(u32::MAX);
        }
    }

    /// Does what the engine asks. `is_answer` when a message of the host's made it ask.
    fn apply(&mut self, effects: Vec<Effect>, now_ns: u64, is_answer: bool) {
        for effect in effects {
            match effect {
                Effect::Send(message) => self.waiting.push_back(Waiting { message, is_answer }),
                Effect::Read {
                    id,
                    deadline_ns,
                    accepts,
                } => {
                    let deadline_ms = within_ms(deadline_ns, now_ns);
                    if self.calling.is_some() {
                        let failed = Err(Status::Failed);
                        let effects = self.engine.read_completed(&id, failed, now_ns);
                        self.apply(effects, now_ns, is_answer);
                    } else {
                        self.calling = Some(Calling::Read(id.clone()));
                        let own = self.own_clipboard(&id);
                        self.jobs.push(Job::Read {
                            id,
                            pictures: accepts == Accepts::TextOrPicture,
                            deadline_ms,
                            own,
                        });
                    }
                }
                Effect::Write {
                    id,
                    content,
                    deadline_ns,
                } => {
                    let moved = match &content {
                        Content::Text(text) => Moved::Text(text),
                        Content::Png(png) => Moved::Picture(png.as_bytes()),
                    };
                    self.sized(&id, moved.len());
                    // Writing no text would clear this computer's clipboard and call that a
                    // transfer: an empty text is said as no text, and nothing is written.
                    // The same goes for a text or picture this computer was last given or gave.
                    let is_automatic = self
                        .action
                        .as_ref()
                        .is_some_and(|action| action.id == id && action.is_automatic);
                    let refused = if moved.is_empty() || self.has_nothing_to_move(&id, moved) {
                        Some(Status::NoText)
                    } else if is_automatic && self.is_local_unsent {
                        // Something was copied here since the receive began: it goes to the
                        // host, and the host's older text is not written over it.
                        Some(Status::Cancelled)
                    } else if self.calling.is_some() {
                        Some(Status::Failed)
                    } else {
                        None
                    };
                    match refused {
                        Some(status) => {
                            let effects = self.engine.write_completed(&id, status, now_ns);
                            self.apply(effects, now_ns, is_answer);
                        }
                        None => {
                            self.calling = Some(Calling::Write(id.clone()));
                            let own = self.own_clipboard(&id);
                            let deadline_ms = within_ms(deadline_ns, now_ns);
                            self.jobs.push(match content {
                                Content::Text(text) => Job::Write {
                                    id,
                                    text,
                                    deadline_ms,
                                    own,
                                },
                                Content::Png(png) => Job::WritePicture {
                                    id,
                                    png: png.into_bytes(),
                                    deadline_ms,
                                    own,
                                },
                            });
                        }
                    }
                }
                // A call of the platform cannot be taken back: it returns by its deadline,
                // and the engine keeps the action's place until it has.
                Effect::CancelLocal { .. } => {}
                Effect::Result { id, status } => self.ended(&id, status),
            }
        }
    }

    /// The action `id` is over: what of its transfer still waits for the lane is let go of,
    /// and the shell is told.
    fn ended(&mut self, id: &OperationId, status: Status) {
        self.waiting.retain(|Waiting { message, .. }| {
            let is_transfer = matches!(
                message,
                ClipboardMessage::Begin { .. }
                    | ClipboardMessage::Chunk { .. }
                    | ClipboardMessage::Complete { .. }
                    | ClipboardMessage::Commit { .. }
            );
            !(is_transfer && message.id() == Some(id))
        });
        let Some(action) = self.action.take_if(|action| action.id == *id) else {
            return;
        };
        let is_moved = status == Status::Success;
        let bytes = if is_moved { action.bytes } else { 0 };
        for hold in action.keys_paste.iter().copied() {
            let outcome = if action.is_unchanged {
                MoveOutcome::Unchanged
            } else {
                match status {
                    Status::Success => MoveOutcome::Success,
                    Status::NoText => MoveOutcome::NothingToMove,
                    Status::Unchanged => MoveOutcome::Unchanged,
                    _ => MoveOutcome::Failed,
                }
            };
            match KeysPolicy::release(outcome) {
                Release::Forward => self.releases.push((hold, Release::Forward)),
                Release::DropPaste => self.drop_paste(hold),
            }
        }
        if action.is_automatic {
            // A failed write did not move the text, so the same text is written when asked again.
            if is_moved && !action.is_unchanged {
                self.synced = action.fingerprint;
            }
            if action.direction == ClipboardDirection::Send {
                self.settle_local_text(&action, told(status));
            }
            // The schedule's ask that found nothing new is not news, three times a second.
            if action.is_poll && status == Status::Unchanged {
                return;
            }
            self.notes.push(Note {
                direction: action.direction,
                status: told(status),
                bytes,
                is_unchanged: action.is_unchanged,
                is_local_unsent: false,
            });
            return;
        }
        self.events.push(ClipboardEvent::Ended {
            direction: action.direction,
            status: told(status),
            bytes,
            operation: action.operation(),
        });
    }

    /// Whether this computer's text reached the host after the automatic send `action`.
    /// A text that moved, or was the one that moved last, did; a clipboard with no text has
    /// none to lose, whatever came before; anything else may have left newer text here than the host has, and
    /// the host's must not be written over it. The shell hears once that access is needed,
    /// the one thing a person can do about the commonest cause.
    fn settle_local_text(&mut self, action: &Action, status: ClipboardStatus) {
        match status {
            ClipboardStatus::Success
            | ClipboardStatus::NoText
            | ClipboardStatus::Unchanged
            | ClipboardStatus::Denied => {
                // `Denied` (such as dismissing iOS's paste permission banner) must not keep
                // `is_local_unsent` latched and starve automatic host-to-viewer pulls.
                self.is_local_unsent = false
            }
            _ => {
                self.is_local_unsent = true;
                if status == ClipboardStatus::SetupRequired && !self.has_asked_for_access {
                    self.has_asked_for_access = true;
                    self.events.push(ClipboardEvent::Ended {
                        direction: action.direction,
                        status,
                        bytes: 0,
                        operation: action.operation(),
                    });
                }
            }
        }
    }

    /// Whether the automatic action `id` has nothing to move in `moved`: it is empty, or it
    /// is what the last automatic action moved, which is then noted on the action. Any other
    /// action moves what it is given.
    fn has_nothing_to_move(&mut self, id: &OperationId, moved: Moved<'_>) -> bool {
        let synced = self.synced;
        let Some(action) = self
            .action
            .as_mut()
            .filter(|action| action.id == *id && action.is_automatic)
        else {
            return false;
        };
        let fingerprint = fingerprint(moved);
        action.is_unchanged = synced == Some(fingerprint);
        action.fingerprint = Some(fingerprint);
        moved.is_empty() || action.is_unchanged
    }
}

/// How long a call may take that is due by `deadline_ns`.
fn within_ms(deadline_ns: u64, now_ns: u64) -> u32 {
    u32::try_from(deadline_ns.saturating_sub(now_ns) / 1_000_000).unwrap_or(u32::MAX)
}

/// The platform's failure in the engine's words. A read that ran out of time expired; a
/// write that did is handled by its caller, as not known.
fn status_of(reason: ClipboardFailure) -> Status {
    match reason {
        ClipboardFailure::NoText => Status::NoText,
        ClipboardFailure::Denied => Status::Denied,
        ClipboardFailure::AccessNeeded => Status::SetupRequired,
        ClipboardFailure::TooLarge => Status::TooLarge,
        ClipboardFailure::TimedOut => Status::Expired,
        ClipboardFailure::Failed => Status::Failed,
    }
}

fn told(status: Status) -> ClipboardStatus {
    match status {
        Status::Success => ClipboardStatus::Success,
        Status::NoText => ClipboardStatus::NoText,
        Status::Denied => ClipboardStatus::Denied,
        Status::SetupRequired => ClipboardStatus::SetupRequired,
        Status::TooLarge => ClipboardStatus::TooLarge,
        Status::Expired => ClipboardStatus::Expired,
        Status::Cancelled => ClipboardStatus::Cancelled,
        Status::Failed => ClipboardStatus::Failed,
        Status::Unknown => ClipboardStatus::Unknown,
        Status::Unchanged => ClipboardStatus::Unchanged,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ClipboardDirection::{Receive, Send};

    const NOW: u64 = 1_000_000_000;

    /// The viewer's side against the host's own engine, with nothing between them but the
    /// order of their messages. The host's clipboard is a text and a list of what was
    /// written to it; a write there stays under way until the test says how it ended.
    struct Pair {
        viewer: Clipboard,
        host: ClipboardEngine,
        host_text: Option<String>,
        /// A picture the host's clipboard holds where it holds no text.
        host_picture: Option<Vec<u8>>,
        host_writes: Vec<String>,
        host_pictures: Vec<Vec<u8>>,
        host_writing: Option<OperationId>,
    }

    impl Pair {
        fn connected() -> Self {
            let mut pair = Self::unconnected();
            pair.connect();
            pair
        }

        fn unconnected() -> Self {
            Self::unconnected_with(false, &[])
        }

        /// A pair whose viewer syncs where `sync`, on a session that settled `features`
        /// beside `clipboard`. A viewer that syncs has sent this computer's clipboard, which
        /// held no text, as it connected.
        fn with(sync: bool, features: &[&str]) -> Self {
            let mut pair = Self::unconnected_with(sync, features);
            pair.connect();
            if sync {
                // The mark is read first, then this computer's text is sent.
                let jobs = pair.viewer.take_jobs();
                assert!(matches!(jobs.as_slice(), [Job::Mark, Job::Read { .. }]));
                for job in jobs {
                    let done = match job {
                        Job::Mark => Done::Mark(Some(1)),
                        Job::Read { id, .. } => Done::Read {
                            id,
                            read: ClipboardRead::Failed {
                                reason: ClipboardFailure::NoText,
                            },
                        },
                        _ => unreachable!("only a mark and a read"),
                    };
                    pair.viewer.done(done, NOW);
                }
                pair.pump();
                pair.viewer.take_notes();
            }
            pair
        }

        fn unconnected_with(sync: bool, features: &[&str]) -> Self {
            Self::unconnected_with_mode(
                if sync {
                    ClipboardSyncMode::Bidirectional
                } else {
                    ClipboardSyncMode::Off
                },
                features,
            )
        }

        fn unconnected_with_mode(mode: ClipboardSyncMode, features: &[&str]) -> Self {
            let names = features.iter().map(|name| (*name).to_owned()).collect();
            let settled = Settled::of(&rdx_session::Features::new(names).unwrap());
            let reach = Reach {
                clipboard: true,
                keys: settled.keys(),
            };
            Self {
                viewer: Clipboard::new(mode, reach, settled),
                host: ClipboardEngine::new(Role::Host, settled),
                host_text: None,
                host_picture: None,
                host_writes: Vec::new(),
                host_pictures: Vec::new(),
                host_writing: None,
            }
        }

        /// Both sides say that they take part.
        fn connect(&mut self) {
            assert!(self.host.set_connected(true).is_empty());
            self.viewer.connected(NOW);
            self.pump();
        }

        /// Carries every message both ways until neither side has one.
        fn pump(&mut self) {
            loop {
                let mut for_viewer = Vec::new();
                while let Some(message) = self.viewer.next_message() {
                    self.viewer.sent();
                    let effects = self.host.on_message(message, NOW).unwrap();
                    self.host_does(effects, &mut for_viewer);
                }
                while let Some(message) = self.host.next_transfer_message() {
                    for_viewer.push(message);
                }
                if for_viewer.is_empty() {
                    return;
                }
                for message in for_viewer {
                    self.viewer.receive(message, NOW).unwrap();
                }
            }
        }

        fn host_does(&mut self, effects: Vec<Effect>, for_viewer: &mut Vec<ClipboardMessage>) {
            for effect in effects {
                match effect {
                    Effect::Send(message) => for_viewer.push(message),
                    Effect::Read { id, accepts, .. } => {
                        let effects = match (&self.host_text, &self.host_picture, accepts) {
                            (None, Some(png), Accepts::TextOrPicture) => {
                                self.host.read_picture(&id, png.clone(), NOW)
                            }
                            (text, ..) => self.host.read_completed(&id, Ok(text.clone()), NOW),
                        };
                        self.host_does(effects, for_viewer);
                    }
                    Effect::Write { id, content, .. } => {
                        match content {
                            Content::Text(text) => self.host_writes.push(text),
                            Content::Png(png) => self.host_pictures.push(png.into_bytes()),
                        }
                        self.host_writing = Some(id);
                    }
                    Effect::CancelLocal { .. } | Effect::Result { .. } => {}
                }
            }
        }

        /// The host's write that was under way ended as `status`.
        fn host_wrote(&mut self, status: Status) {
            let id = self.host_writing.take().expect("a write at the host");
            let effects = self.host.write_completed(&id, status, NOW);
            let mut for_viewer = Vec::new();
            self.host_does(effects, &mut for_viewer);
            for message in for_viewer {
                self.viewer.receive(message, NOW).unwrap();
            }
            self.pump();
        }

        /// The host's clipboard changed, or not, while a `RequestChanged` waits there.
        fn host_changed(&mut self, changed: bool) {
            let effects = self.host.changed(Some(changed), NOW);
            let mut for_viewer = Vec::new();
            self.host_does(effects, &mut for_viewer);
            for message in for_viewer {
                self.viewer.receive(message, NOW).unwrap();
            }
            self.pump();
        }

        /// The one call of the platform the viewer asks for now.
        fn job(&mut self) -> Job {
            let mut jobs = self.viewer.take_jobs();
            assert_eq!(jobs.len(), 1, "one call of the platform");
            jobs.remove(0)
        }

        /// Starts receiving `text` from the host, up to the viewer's write of it.
        fn receive(&mut self, text: Option<&str>) {
            self.host_text = text.map(str::to_owned);
            self.viewer.start(Receive, None, NOW);
            self.pump();
        }
    }

    fn ended(direction: ClipboardDirection, status: ClipboardStatus, bytes: u32) -> ClipboardEvent {
        ClipboardEvent::Ended {
            direction,
            status,
            bytes,
            operation: 0,
        }
    }

    /// Sending: this computer's text is read once, crosses in chunks, and is written once
    /// at the host. Success is said only after the host's write succeeded, so a viewer that
    /// said it on the last chunk, or on the host's readiness, fails here.
    #[test]
    fn sending_says_success_only_after_the_hosts_own_write_succeeded() {
        let mut pair = Pair::connected();
        let text = "né\u{1f600} ".repeat(1500);
        pair.viewer.start(Send, None, NOW);
        pair.pump();
        let Job::Read {
            id, deadline_ms, ..
        } = pair.job()
        else {
            panic!("a send reads this computer's clipboard");
        };
        assert!(deadline_ms > 0 && deadline_ms <= 15_000);
        let read = ClipboardRead::Text { text: text.clone() };
        pair.viewer.done(Done::Read { id, read }, NOW);
        pair.pump();

        assert_eq!(
            pair.host_writes,
            std::slice::from_ref(&text),
            "written once, whole"
        );
        let started = ClipboardEvent::Started {
            direction: Send,
            operation: 0,
        };
        assert_eq!(pair.viewer.take_events(), [started], "not over yet");
        pair.host_wrote(Status::Success);
        let bytes = text.len() as u32;
        let over = [ended(Send, ClipboardStatus::Success, bytes)];
        assert_eq!(pair.viewer.take_events(), over);
        assert!(pair.viewer.take_jobs().is_empty() && !pair.viewer.is_busy());
        assert_eq!(pair.host_writes.len(), 1);

        // What the host's write failed with is what is said, with no size.
        pair.viewer.start(Send, None, NOW);
        pair.pump();
        let Job::Read { id, .. } = pair.job() else {
            panic!("a send reads this computer's clipboard");
        };
        let read = ClipboardRead::Text { text };
        pair.viewer.done(Done::Read { id, read }, NOW);
        pair.pump();
        pair.host_wrote(Status::Denied);
        let refused = [started, ended(Send, ClipboardStatus::Denied, 0)];
        assert_eq!(pair.viewer.take_events(), refused);
    }

    /// Receiving: the host's text is written here by one call of the platform, and what
    /// that call says is what the person is told. A write is never made again and never
    /// read back, whatever it came to, and one that ran out of time is not known to have
    /// changed the clipboard. An empty text is no text, and writes nothing.
    #[test]
    fn receiving_writes_once_and_says_what_the_platforms_call_said() {
        let mut pair = Pair::connected();
        let outcomes = [
            (None, ClipboardStatus::Success),
            (Some(ClipboardFailure::TimedOut), ClipboardStatus::Unknown),
            (Some(ClipboardFailure::Denied), ClipboardStatus::Denied),
            (
                Some(ClipboardFailure::AccessNeeded),
                ClipboardStatus::SetupRequired,
            ),
            (Some(ClipboardFailure::Failed), ClipboardStatus::Failed),
        ];
        let started = ClipboardEvent::Started {
            direction: Receive,
            operation: 0,
        };
        for (failure, status) in outcomes {
            pair.receive(Some("the host's text"));
            let Job::Write {
                id,
                text,
                deadline_ms,
                ..
            } = pair.job()
            else {
                panic!("a receive writes this computer's clipboard");
            };
            assert_eq!(text, "the host's text");
            assert!(deadline_ms > 0);
            assert_eq!(pair.viewer.take_events(), [started], "{status:?}: not yet");
            pair.viewer.done(Done::Write { id, failure }, NOW);
            pair.pump();
            let bytes = if failure.is_none() { 15 } else { 0 };
            assert_eq!(pair.viewer.take_events(), [ended(Receive, status, bytes)]);
            assert!(pair.viewer.take_jobs().is_empty(), "{status:?}: one call");
            assert!(!pair.viewer.is_busy(), "{status:?}: the next may start");
        }

        for nothing in [Some(""), None] {
            pair.receive(nothing);
            assert!(pair.viewer.take_jobs().is_empty(), "nothing is written");
            let over = [started, ended(Receive, ClipboardStatus::NoText, 0)];
            assert_eq!(pair.viewer.take_events(), over);
        }
    }

    /// One action at a time: while one is under way a second start, in either direction,
    /// changes nothing and is told nothing, since the end that comes is that action's; a
    /// request for access is told that it failed. And an action that the session ends under
    /// is settled at once: cancelled where nothing was written, not known where the
    /// platform was writing. The call that is still out then comes back to nothing.
    #[test]
    fn a_second_action_changes_nothing_and_a_disconnect_settles_the_one_under_way() {
        let mut pair = Pair::connected();
        pair.viewer.start(Send, None, NOW);
        pair.pump();
        let Job::Read { id, .. } = pair.job() else {
            panic!("a send reads this computer's clipboard");
        };
        pair.viewer.take_events();
        pair.viewer.start(Receive, None, NOW);
        pair.viewer.start(Send, None, NOW);
        pair.pump();
        assert!(pair.viewer.take_events().is_empty() && pair.viewer.take_jobs().is_empty());
        pair.viewer.request_access();
        let status = ClipboardStatus::Failed;
        assert_eq!(
            pair.viewer.take_events(),
            [ClipboardEvent::Access { status }]
        );
        assert!(pair.viewer.take_jobs().is_empty());

        pair.viewer.disconnected(NOW);
        let cancelled = [ended(Send, ClipboardStatus::Cancelled, 0)];
        assert_eq!(pair.viewer.take_events(), cancelled);
        let read = ClipboardRead::Text {
            text: "late".into(),
        };
        pair.viewer.done(Done::Read { id, read }, NOW);
        assert!(pair.viewer.take_events().is_empty());
        assert!(pair.viewer.next_message().is_none(), "nothing is sent");
        // After the session an action cannot start, and says so without having begun.
        pair.viewer.start(Send, None, NOW);
        let failed = [ended(Send, ClipboardStatus::Failed, 0)];
        assert_eq!(pair.viewer.take_events(), failed);

        let mut pair = Pair::connected();
        pair.receive(Some("text"));
        let Job::Write { id, .. } = pair.job() else {
            panic!("a receive writes this computer's clipboard");
        };
        pair.viewer.take_events();
        pair.viewer.disconnected(NOW);
        let unknown = [ended(Receive, ClipboardStatus::Unknown, 0)];
        assert_eq!(pair.viewer.take_events(), unknown);
        let done = Done::Write { id, failure: None };
        pair.viewer.done(done, NOW);
        assert!(pair.viewer.take_events().is_empty(), "said once");
    }

    /// A request for access is one call of the platform, and its answer is told as it is.
    /// While it is out a second request is told nothing, since the answer that comes is
    /// for both, and an action does not start and is told so: the platform is asked one
    /// thing at a time.
    #[test]
    fn a_request_for_access_is_one_call_and_holds_actions_back_until_it_is_answered() {
        let mut pair = Pair::connected();
        pair.viewer.request_access();
        pair.viewer.request_access();
        assert!(matches!(pair.job(), Job::Access { deadline_ms } if deadline_ms > 0));
        pair.viewer.start(Send, None, NOW);
        let refused = [ended(Send, ClipboardStatus::Failed, 0)];
        assert_eq!(pair.viewer.take_events(), refused);
        assert!(pair.viewer.take_jobs().is_empty());
        let failure = Some(ClipboardFailure::Denied);
        pair.viewer.done(Done::Access { failure }, NOW);
        let status = ClipboardStatus::Denied;
        assert_eq!(
            pair.viewer.take_events(),
            [ClipboardEvent::Access { status }]
        );
        pair.viewer.request_access();
        pair.job();
        let done = Done::Access { failure: None };
        pair.viewer.done(done, NOW);
        let status = ClipboardStatus::Success;
        assert_eq!(
            pair.viewer.take_events(),
            [ClipboardEvent::Access { status }]
        );
    }

    /// What the shell asks for and cannot have is told so, and never ends the session. A
    /// send that was cancelled while this computer's clipboard was still being read is over
    /// for the shell, and keeps its place until that read is back: an action or a request
    /// for access asked for meanwhile fails, and is not met with silence. And sends that
    /// are started and cancelled faster than the lane takes their messages run out of room
    /// for the next one, which fails; a viewer that took its own messages for a host's
    /// flood would drop the session for the person's impatience.
    #[test]
    fn an_ask_that_cannot_start_is_told_that_it_failed_and_ends_no_session() {
        let mut pair = Pair::connected();
        pair.viewer.start(Send, None, NOW);
        pair.pump();
        let Job::Read { id, .. } = pair.job() else {
            panic!("a send reads this computer's clipboard");
        };
        pair.viewer.cancel(NOW);
        pair.pump();
        let started = ClipboardEvent::Started {
            direction: Send,
            operation: 0,
        };
        let cancelled = ended(Send, ClipboardStatus::Cancelled, 0);
        assert_eq!(pair.viewer.take_events(), [started, cancelled]);
        pair.viewer.start(Receive, None, NOW);
        pair.viewer.request_access();
        let status = ClipboardStatus::Failed;
        let refused = [ended(Receive, status, 0), ClipboardEvent::Access { status }];
        assert_eq!(pair.viewer.take_events(), refused);
        assert!(pair.viewer.take_jobs().is_empty());
        let read = ClipboardRead::Text {
            text: "late".into(),
        };
        pair.viewer.done(Done::Read { id, read }, NOW);
        pair.receive(Some("text"));
        assert!(
            matches!(pair.job(), Job::Write { .. }),
            "the next may start"
        );

        let mut pair = Pair::connected();
        for _ in 0..5 {
            pair.viewer.start(Send, None, NOW);
            pair.viewer.cancel(NOW);
        }
        let mut told = [started, cancelled].repeat(4);
        told.push(ended(Send, status, 0));
        assert_eq!(pair.viewer.take_events(), told);
        // The host hears of each and answers none; the next send goes through.
        pair.pump();
        pair.viewer.start(Send, None, NOW);
        pair.pump();
        let Job::Read { id, .. } = pair.job() else {
            panic!("a send reads this computer's clipboard");
        };
        let read = ClipboardRead::Text {
            text: "text".into(),
        };
        pair.viewer.done(Done::Read { id, read }, NOW);
        pair.pump();
        pair.host_wrote(Status::Success);
        let sent = [started, ended(Send, ClipboardStatus::Success, 4)];
        assert_eq!(pair.viewer.take_events(), sent);
    }

    fn noted(direction: ClipboardDirection, status: ClipboardStatus, bytes: u32) -> Note {
        Note {
            direction,
            status,
            bytes,
            is_unchanged: false,
            is_local_unsent: false,
        }
    }

    fn unchanged(direction: ClipboardDirection) -> Note {
        Note {
            direction,
            status: ClipboardStatus::NoText,
            bytes: 0,
            is_unchanged: true,
            is_local_unsent: false,
        }
    }

    /// Reads this computer's clipboard for an automatic send that is under way, as `text`.
    fn read_for_send(pair: &mut Pair, text: &str) {
        pair.pump();
        let Job::Read { id, .. } = pair.job() else {
            panic!("a send reads this computer's clipboard");
        };
        let read = ClipboardRead::Text { text: text.into() };
        pair.viewer.done(Done::Read { id, read }, NOW);
        pair.pump();
    }

    /// An automatic send is quiet toward the shell and notes what it came to; the same text
    /// is not sent again, a changed one is, and an empty clipboard sends nothing.
    #[test]
    fn an_automatic_send_is_quiet_and_does_not_send_the_same_text_twice() {
        let mut pair = Pair::connected();
        pair.viewer.start_automatic(Send, NOW);
        read_for_send(&mut pair, "copied here");
        pair.host_wrote(Status::Success);
        assert!(
            pair.viewer.take_events().is_empty(),
            "the shell hears nothing"
        );
        let moved = noted(Send, ClipboardStatus::Success, 11);
        assert_eq!(pair.viewer.take_notes(), [moved]);
        assert_eq!(pair.host_writes, ["copied here"]);

        pair.viewer.start_automatic(Send, NOW);
        read_for_send(&mut pair, "copied here");
        assert_eq!(pair.viewer.take_notes(), [unchanged(Send)]);
        assert_eq!(pair.host_writes.len(), 1, "nothing was sent");
        assert!(pair.viewer.take_events().is_empty() && !pair.viewer.is_busy());

        pair.viewer.start_automatic(Send, NOW);
        read_for_send(&mut pair, "");
        assert_eq!(
            pair.host_writes.len(),
            1,
            "an empty clipboard sends nothing"
        );
        pair.viewer.take_notes();

        pair.viewer.start_automatic(Send, NOW);
        read_for_send(&mut pair, "copied again");
        pair.host_wrote(Status::Success);
        assert_eq!(pair.host_writes, ["copied here", "copied again"]);
    }

    /// The smallest PNG the session takes: a one-pixel header and the end. `shade` tells two
    /// apart.
    fn png(shade: u8) -> Vec<u8> {
        let mut bytes = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&1u32.to_be_bytes());
        bytes.extend_from_slice(&1u32.to_be_bytes());
        bytes.extend_from_slice(&[8, 0, 0, 0, 0]);
        bytes.extend_from_slice(&u32::from(shade).to_be_bytes());
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes.extend_from_slice(b"IEND");
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes
    }

    /// Where `clipboard-images` was settled, a send reads this computer's clipboard for text
    /// or a picture and the host writes the picture; a receive writes the host's picture here
    /// by one call of the platform. Where it was not, a read asks for text alone.
    #[test]
    fn a_picture_moves_both_ways_only_where_pictures_were_settled() {
        let mut pair = Pair::connected();
        pair.viewer.start(Send, None, NOW);
        pair.pump();
        let Job::Read { pictures, .. } = pair.job() else {
            panic!("a send reads this computer's clipboard");
        };
        assert!(!pictures, "text alone without clipboard-images");

        let mut pair = Pair::unconnected_with(false, &[rdx_session::FEATURE_CLIPBOARD_IMAGES]);
        pair.connect();
        pair.viewer.start(Send, None, NOW);
        pair.pump();
        let Job::Read { id, pictures, .. } = pair.job() else {
            panic!("a send reads this computer's clipboard");
        };
        assert!(pictures);
        let read = ClipboardRead::Picture { png: png(1) };
        pair.viewer.done(Done::Read { id, read }, NOW);
        pair.pump();
        assert_eq!(pair.host_pictures, [png(1)], "the host writes the picture");
        pair.host_wrote(Status::Success);
        let bytes = png(1).len() as u32;
        let started = |direction| ClipboardEvent::Started {
            direction,
            operation: 0,
        };
        let sent = [started(Send), ended(Send, ClipboardStatus::Success, bytes)];
        assert_eq!(pair.viewer.take_events(), sent);

        pair.host_picture = Some(png(2));
        pair.viewer.start(Receive, None, NOW);
        pair.pump();
        let Job::WritePicture {
            id, png: written, ..
        } = pair.job()
        else {
            panic!("a receive of a picture writes it here");
        };
        assert_eq!(written, png(2));
        pair.viewer.done(Done::Write { id, failure: None }, NOW);
        pair.pump();
        let received = [
            started(Receive),
            ended(Receive, ClipboardStatus::Success, bytes),
        ];
        assert_eq!(pair.viewer.take_events(), received);
    }

    /// The sync tells pictures again as it tells text: the picture it just moved is not sent
    /// back, and a picture that does not parse moves nothing and fails.
    #[test]
    fn an_automatic_send_does_not_send_the_same_picture_twice() {
        let mut pair = Pair::unconnected_with(false, &[rdx_session::FEATURE_CLIPBOARD_IMAGES]);
        pair.connect();
        let read_picture = |pair: &mut Pair, png: Vec<u8>| {
            pair.pump();
            let Job::Read { id, .. } = pair.job() else {
                panic!("a send reads this computer's clipboard");
            };
            let read = ClipboardRead::Picture { png };
            pair.viewer.done(Done::Read { id, read }, NOW);
            pair.pump();
        };
        pair.viewer.start_automatic(Send, NOW);
        read_picture(&mut pair, png(3));
        pair.host_wrote(Status::Success);
        let bytes = png(3).len() as u32;
        assert_eq!(
            pair.viewer.take_notes(),
            [noted(Send, ClipboardStatus::Success, bytes)]
        );

        pair.viewer.start_automatic(Send, NOW);
        read_picture(&mut pair, png(3));
        assert_eq!(pair.viewer.take_notes(), [unchanged(Send)]);
        assert_eq!(pair.host_pictures.len(), 1, "nothing was sent");

        pair.viewer.start_automatic(Send, NOW);
        read_picture(&mut pair, vec![0; 64]);
        assert_eq!(pair.host_pictures.len(), 1, "a broken picture is not sent");
        let failed = noted(Send, ClipboardStatus::Failed, 0);
        assert_eq!(pair.viewer.take_notes(), [failed]);
        assert!(!pair.viewer.is_busy());
    }

    /// An automatic receive writes the host's text once and says nothing to the shell. The
    /// host's text that is the last one moved, and a host with no text, write nothing; a
    /// write that failed is not taken as done, so the same text is written when asked again.
    #[test]
    fn an_automatic_receive_is_quiet_and_writes_only_a_new_text_of_the_host() {
        let mut pair = Pair::connected();
        let write_as = |pair: &mut Pair, failure| {
            let Job::Write { id, .. } = pair.job() else {
                panic!("a receive writes this computer's clipboard");
            };
            pair.viewer.done(Done::Write { id, failure }, NOW);
            pair.pump();
        };

        pair.host_text = Some("copied there".into());
        pair.viewer.start_automatic(Receive, NOW);
        pair.pump();
        write_as(&mut pair, Some(ClipboardFailure::Denied));
        let denied = noted(Receive, ClipboardStatus::Denied, 0);
        assert_eq!(pair.viewer.take_notes(), [denied]);

        pair.viewer.start_automatic(Receive, NOW);
        pair.pump();
        write_as(&mut pair, None);
        let moved = noted(Receive, ClipboardStatus::Success, 12);
        assert_eq!(pair.viewer.take_notes(), [moved]);

        pair.viewer.start_automatic(Receive, NOW);
        pair.pump();
        assert!(pair.viewer.take_jobs().is_empty(), "nothing is written");
        assert_eq!(pair.viewer.take_notes(), [unchanged(Receive)]);

        for nothing in [None, Some("".to_owned())] {
            pair.host_text = nothing;
            pair.viewer.start_automatic(Receive, NOW);
            pair.pump();
            assert!(pair.viewer.take_jobs().is_empty(), "nothing is written");
            let none = noted(Receive, ClipboardStatus::NoText, 0);
            assert_eq!(pair.viewer.take_notes(), [none]);
        }
        assert!(
            pair.viewer.take_events().is_empty(),
            "the shell hears nothing"
        );
    }

    /// What one automatic action moved is what both computers hold, so the other direction
    /// moves nothing of it: a text just sent is not fetched back, and one just written here
    /// is not sent back.
    #[test]
    fn a_text_just_moved_is_not_moved_back() {
        let mut pair = Pair::connected();
        pair.viewer.start_automatic(Send, NOW);
        read_for_send(&mut pair, "same");
        pair.host_wrote(Status::Success);
        pair.viewer.take_notes();
        pair.host_text = Some("same".into());
        pair.viewer.start_automatic(Receive, NOW);
        pair.pump();
        assert!(pair.viewer.take_jobs().is_empty(), "not written back");
        assert_eq!(pair.viewer.take_notes(), [unchanged(Receive)]);

        pair.host_text = Some("from the host".into());
        pair.viewer.start_automatic(Receive, NOW);
        pair.pump();
        let Job::Write { id, .. } = pair.job() else {
            panic!("a receive writes this computer's clipboard");
        };
        pair.viewer.done(Done::Write { id, failure: None }, NOW);
        pair.pump();
        pair.viewer.take_notes();
        pair.viewer.start_automatic(Send, NOW);
        read_for_send(&mut pair, "from the host");
        assert_eq!(pair.viewer.take_notes(), [unchanged(Send)]);
        assert!(pair.host_writes.len() == 1, "not sent back");
    }

    /// While an action is under way, asks made by the focus are not run alongside it and
    /// not queued up one by one: only the newest runs, after the action ends, except that a
    /// receive never takes a waiting send's place, since this computer's text may be newer.
    /// One made before the host takes part waits for it.
    #[test]
    fn automatic_asks_wait_their_turn_and_only_the_newest_runs() {
        let mut pair = Pair::connected();
        pair.host_text = Some("from the host".into());
        pair.viewer.start_automatic(Send, NOW);
        pair.pump();
        let Job::Read { id, .. } = pair.job() else {
            panic!("a send reads this computer's clipboard");
        };
        for direction in [Receive, Send, Receive] {
            pair.viewer.start_automatic(direction, NOW);
        }
        assert!(pair.viewer.take_jobs().is_empty() && pair.viewer.take_events().is_empty());
        let read = ClipboardRead::Text {
            text: "from here".into(),
        };
        pair.viewer.done(Done::Read { id, read }, NOW);
        pair.pump();
        pair.host_wrote(Status::Success);
        let Job::Read { id, .. } = pair.job() else {
            panic!("the waiting send runs next, and the receive after it did not take its place");
        };
        pair.viewer.done(read_as(id, "from here"), NOW);
        pair.pump();
        assert!(pair.viewer.take_jobs().is_empty(), "nothing else waited");

        let mut pair = Pair::connected();
        pair.host_text = Some("from the host".into());
        pair.viewer.start_automatic(Send, NOW);
        pair.pump();
        let Job::Read { id, .. } = pair.job() else {
            panic!("a send reads this computer's clipboard");
        };
        for direction in [Send, Receive] {
            pair.viewer.start_automatic(direction, NOW);
        }
        pair.viewer.done(read_as(id, "from here"), NOW);
        pair.pump();
        pair.host_wrote(Status::Success);
        assert!(
            matches!(pair.job(), Job::Read { .. }),
            "a receive does not take a waiting send's place"
        );

        let mut pair = Pair::unconnected();
        pair.viewer.start_automatic(Send, NOW);
        assert!(pair.viewer.take_jobs().is_empty() && pair.viewer.take_notes().is_empty());
        pair.connect();
        assert!(matches!(pair.job(), Job::Read { .. }), "it started");
    }

    /// A send that failed leaves newer text here than at the host, so the host's older text
    /// is not written over it: the receive is skipped, and noted. The shell hears once that
    /// access is needed, and nothing else. A send that moved the text, or a person's own
    /// action, lets receives write again.
    #[test]
    fn a_failed_send_keeps_the_hosts_older_text_from_overwriting_the_local_one() {
        let mut pair = Pair::connected();
        pair.host_text = Some("older, at the host".into());
        let fail_to_read = |pair: &mut Pair| {
            pair.viewer.start_automatic(Send, NOW);
            pair.pump();
            let Job::Read { id, .. } = pair.job() else {
                panic!("a send reads this computer's clipboard");
            };
            let reason = ClipboardFailure::AccessNeeded;
            let read = ClipboardRead::Failed { reason };
            pair.viewer.done(Done::Read { id, read }, NOW);
            pair.pump();
        };
        fail_to_read(&mut pair);
        let setup = ended(Send, ClipboardStatus::SetupRequired, 0);
        assert_eq!(
            pair.viewer.take_events(),
            [setup],
            "told that access is needed"
        );
        let failed = noted(Send, ClipboardStatus::SetupRequired, 0);
        assert_eq!(pair.viewer.take_notes(), [failed]);

        pair.viewer.start_automatic(Receive, NOW);
        pair.pump();
        assert!(
            pair.viewer.take_jobs().is_empty(),
            "nothing is written here"
        );
        let kept = Note {
            direction: Receive,
            status: ClipboardStatus::NoText,
            bytes: 0,
            is_unchanged: false,
            is_local_unsent: true,
        };
        assert_eq!(pair.viewer.take_notes(), [kept]);

        // An action asked with a clipboard of its own is not the person's: it leaves this
        // computer's newer text unsent, and the receive is still skipped.
        pair.viewer.start(Receive, own(7), NOW);
        pair.viewer.cancel_for(NonZeroU64::new(7).unwrap(), NOW);
        pair.pump();
        pair.viewer.take_events();
        pair.viewer.start_automatic(Receive, NOW);
        pair.pump();
        assert!(pair.viewer.take_jobs().is_empty(), "still nothing here");
        assert_eq!(pair.viewer.take_notes(), [kept]);

        fail_to_read(&mut pair);
        assert!(pair.viewer.take_events().is_empty(), "said once");
        pair.viewer.take_notes();

        pair.viewer.start_automatic(Send, NOW);
        read_for_send(&mut pair, "newer, here");
        pair.host_wrote(Status::Success);
        pair.viewer.take_notes();
        pair.host_text = Some("newer, at the host".into());
        pair.viewer.start_automatic(Receive, NOW);
        pair.pump();
        assert!(
            matches!(pair.job(), Job::Write { .. }),
            "the text got there"
        );

        let mut pair = Pair::connected();
        fail_to_read(&mut pair);
        pair.host_text = Some("older, at the host".into());
        pair.viewer.start(Receive, None, NOW);
        pair.pump();
        let Job::Write { id, .. } = pair.job() else {
            panic!("a person's own receive writes");
        };
        pair.viewer.done(Done::Write { id, failure: None }, NOW);
        pair.pump();
        pair.host_text = Some("what the host holds now".into());
        pair.viewer.start_automatic(Receive, NOW);
        pair.pump();
        assert!(
            matches!(pair.job(), Job::Write { .. }),
            "the person's action cleared it"
        );

        // A send that finds no text here leaves nothing unsent, so receives write again.
        let mut pair = Pair::connected();
        fail_to_read(&mut pair);
        pair.viewer.start_automatic(Send, NOW);
        pair.pump();
        let Job::Read { id, .. } = pair.job() else {
            panic!("a send reads this computer's clipboard");
        };
        let reason = ClipboardFailure::NoText;
        let read = ClipboardRead::Failed { reason };
        pair.viewer.done(Done::Read { id, read }, NOW);
        pair.pump();
        pair.host_text = Some("what the host holds".into());
        pair.viewer.start_automatic(Receive, NOW);
        pair.pump();
        assert!(
            matches!(pair.job(), Job::Write { .. }),
            "no text here, so nothing is unsent"
        );
    }

    /// An action asked for while an automatic one is under way waits for it and then runs
    /// to its own end, told from its start; a second ask while the first waits is told that
    /// it failed, and a cancel lets the waiting one go without touching the automatic one.
    #[test]
    fn an_ask_during_an_automatic_action_waits_for_it_and_then_runs() {
        let mut pair = Pair::connected();
        pair.viewer.start_automatic(Send, NOW);
        pair.pump();
        pair.viewer.start(Receive, own(3), NOW);
        assert!(pair.viewer.take_events().is_empty(), "it waits, untold");
        pair.viewer.start(Send, own(4), NOW);
        let refused = ClipboardEvent::Ended {
            direction: Send,
            status: ClipboardStatus::Failed,
            bytes: 0,
            operation: 4,
        };
        assert_eq!(pair.viewer.take_events(), [refused]);
        read_for_send(&mut pair, "copied here");
        pair.host_wrote(Status::Success);
        let started = ClipboardEvent::Started {
            direction: Receive,
            operation: 3,
        };
        // The test host holds no text: the receive runs to that end, its own.
        let received = ClipboardEvent::Ended {
            direction: Receive,
            status: ClipboardStatus::NoText,
            bytes: 0,
            operation: 3,
        };
        assert_eq!(pair.viewer.take_events(), [started, received]);
        assert_eq!(pair.host_writes, ["copied here"]);

        let mut pair = Pair::connected();
        pair.viewer.start_automatic(Send, NOW);
        pair.pump();
        pair.viewer.start(Receive, None, NOW);
        pair.viewer.cancel(NOW);
        let let_go = ended(Receive, ClipboardStatus::Cancelled, 0);
        assert_eq!(pair.viewer.take_events(), [let_go]);
        read_for_send(&mut pair, "copied here");
        pair.host_wrote(Status::Success);
        assert_eq!(
            pair.host_writes,
            ["copied here"],
            "the automatic send went on"
        );
        assert!(pair.viewer.take_events().is_empty() && !pair.viewer.is_busy());
    }

    /// A second ask of the shell's while one waits behind an automatic action is told that
    /// it failed: every ask is answered.
    #[test]
    fn a_second_ask_while_one_waits_is_told_that_it_failed() {
        let mut pair = Pair::connected();
        pair.viewer.start_automatic(Send, NOW);
        pair.pump();
        pair.viewer.start(Receive, None, NOW);
        pair.viewer.start(Send, None, NOW);
        let failed = [ended(Send, ClipboardStatus::Failed, 0)];
        assert_eq!(pair.viewer.take_events(), failed);
    }

    /// Something copied here while an automatic receive runs is newer than the host's text:
    /// the receive does not write over it, and the copy goes to the host next.
    #[test]
    fn a_copy_made_here_during_a_receive_is_not_written_over_and_goes_next() {
        let mut pair = Pair::with(true, &[]);
        pair.host_text = Some("older, on the host".into());
        pair.viewer.start_automatic(Receive, NOW);
        pair.viewer.done(Done::Mark(Some(2)), NOW);
        pair.pump();
        let Job::Read { .. } = pair.job() else {
            panic!("the copy made here is read to be sent, and nothing is written here");
        };
    }

    /// Turning sync on while an action is under way asks for clipboard access once that
    /// action has ended, not at once as a refusal.
    #[test]
    fn turning_sync_on_while_an_action_runs_asks_for_access_after_it() {
        let mut pair = Pair::with(false, &[]);
        pair.viewer.start(Send, None, NOW);
        pair.pump();
        let Job::Read { id, .. } = pair.job() else {
            panic!("a send reads this computer's clipboard");
        };
        pair.viewer.set_sync(true, NOW);
        assert!(
            pair.viewer.take_jobs().is_empty(),
            "nothing alongside the send"
        );
        let started = ClipboardEvent::Started {
            direction: Send,
            operation: 0,
        };
        assert_eq!(pair.viewer.take_events(), [started], "no refusal of access");
        pair.viewer.done(read_as(id, "copied here"), NOW);
        pair.pump();
        pair.host_wrote(Status::Success);
        pair.viewer.take_events();
        assert!(
            matches!(pair.job(), Job::Access { .. }),
            "access is asked now"
        );
    }

    /// A host drives nothing here: only the viewer starts an action, and a transfer has one
    /// order. A host that asks for this computer's clipboard, or sends text nobody asked
    /// for, is refused, and no call of the platform is made for it.
    #[test]
    fn a_host_that_asks_or_sends_out_of_turn_is_refused_and_touches_no_clipboard() {
        let id = OperationId::random().unwrap();
        let direction = Direction::Receive;
        let asks = ClipboardMessage::Request {
            id: id.clone(),
            direction,
        };
        let mut pair = Pair::connected();
        assert_eq!(pair.viewer.receive(asks, NOW), Err(Broken));

        let mut pair = Pair::connected();
        pair.viewer.start(Send, None, NOW);
        let Some(ClipboardMessage::Request { id, .. }) = pair.viewer.next_message() else {
            panic!("a send asks the host first");
        };
        let commits = ClipboardMessage::Commit { id };
        assert_eq!(pair.viewer.receive(commits, NOW), Err(Broken));
        assert!(pair.viewer.take_jobs().is_empty());
    }

    /// Holds of a real input scheduler, as the lane makes them: a paste key held under a
    /// lease, released or dropped by this test.
    struct Holds(rdx_input::viewer::Scheduler);

    impl Holds {
        fn new() -> Self {
            struct Nowhere;
            impl rdx_input::InputSink for Nowhere {
                type Error = ();
                fn emit(&mut self, _action: rdx_input::Action) -> Result<(), ()> {
                    Ok(())
                }
            }
            let epoch = rdx_input::SessionEpoch::new(7).unwrap();
            let grant = rdx_input::Controller::new(epoch, Nowhere)
                .tick(std::time::Duration::ZERO)
                .unwrap()
                .unwrap();
            let mut scheduler = rdx_input::viewer::Scheduler::new();
            scheduler.granted(grant, std::time::Duration::ZERO);
            Self(scheduler)
        }

        /// The next paste hold, after the one before it was let go.
        fn next(&mut self) -> PasteHoldId {
            let paste = rdx_input::PhysicalKey::new(0x19).unwrap();
            let held = self.0.begin_paste_hold(paste, std::time::Duration::ZERO);
            let hold = held.expect("a held paste");
            self.0.release_paste(hold, false);
            self.0.key(
                paste,
                rdx_input::KeyTransition::Up,
                std::time::Duration::ZERO,
            );
            hold
        }
    }

    fn pasted(hold: PasteHoldId) -> KeysNote {
        KeysNote::Chord {
            chord: ClipboardChord::Paste,
            hold: Some(hold),
        }
    }

    fn dropped(events: &[ClipboardEvent]) -> usize {
        let notice = ClipboardEvent::KeysNotice {
            notice: ClipboardNotice::PasteDropped,
        };
        events.iter().filter(|event| **event == notice).count()
    }

    /// A paste the lane dropped at its deadline is said once, and the failure of its move
    /// that comes afterwards says nothing more and still lets go of that hold.
    #[test]
    fn a_paste_dropped_by_the_lane_and_then_by_its_answer_is_said_once() {
        let mut pair = Pair::with(true, &[]);
        let hold = Holds::new().next();
        pair.viewer.keys(pasted(hold), NOW);
        pair.pump();
        let Job::Read { id, .. } = pair.job() else {
            panic!("the paste reads this computer's clipboard");
        };
        pair.viewer.keys(KeysNote::PasteDropped(hold), NOW);
        let too_large = "x".repeat(rdx_session::clipboard::MAX_TEXT_BYTES + 1);
        let read = ClipboardRead::Text { text: too_large };
        pair.viewer.done(Done::Read { id, read }, NOW);
        pair.pump();
        assert_eq!(dropped(&pair.viewer.take_events()), 1);
        assert_eq!(pair.viewer.take_releases(), [(hold, Release::DropPaste)]);
    }

    /// A chord the policy moves nothing for lets go of the paste the lane held for it at
    /// once, rather than leaving it to the lane's deadline.
    #[test]
    fn a_held_paste_on_a_session_that_does_not_sync_goes_on_at_once() {
        let mut pair = Pair::with(false, &[]);
        let hold = Holds::new().next();
        pair.viewer.keys(pasted(hold), NOW);
        assert_eq!(pair.viewer.take_releases(), [(hold, Release::Forward)]);
        assert!(pair.viewer.take_jobs().is_empty());
    }

    /// A copy asks the host whether its clipboard changed only under the rule every action
    /// keeps: not while a call of the platform is out.
    #[test]
    fn a_copy_asks_the_host_nothing_while_a_call_of_the_platform_is_out() {
        let keys = rdx_session::FEATURE_CLIPBOARD_KEYS;
        let mut pair = Pair::with(true, &[keys]);
        pair.viewer.request_access();
        assert!(matches!(pair.job(), Job::Access { .. }));
        let copy = KeysNote::Chord {
            chord: ClipboardChord::Copy,
            hold: None,
        };
        pair.viewer.keys(copy, NOW);
        assert_eq!(pair.viewer.take_events(), []);
        assert!(pair.viewer.next_message().is_none(), "the host was asked");

        pair.viewer.done(Done::Access { failure: None }, NOW);
        pair.viewer.take_events();
        // Access may let this computer's text go now: it held none.
        pair.pump();
        let Job::Read { id, .. } = pair.job() else {
            panic!("access sends this computer's text once more");
        };
        let read = ClipboardRead::Failed {
            reason: ClipboardFailure::NoText,
        };
        pair.viewer.done(Done::Read { id, read }, NOW);
        pair.pump();
        pair.viewer.keys(copy, NOW);
        let asked = pair.viewer.next_message();
        assert!(
            matches!(asked, Some(ClipboardMessage::RequestChanged { wait_ms, .. }) if wait_ms > 0),
            "a copy asks the host whether its clipboard changed"
        );
        assert_eq!(pair.viewer.take_events(), [], "quietly");
    }

    /// A clipboard that this module never calls: its calls leave as jobs.
    struct Uncalled;

    impl PlatformClipboard for Uncalled {
        fn read_text(&self, _deadline_ms: u32) -> ClipboardRead {
            unreachable!("the driver makes no call of a clipboard")
        }
        fn write_text(&self, _text: String, _deadline_ms: u32) -> Option<ClipboardFailure> {
            unreachable!("the driver makes no call of a clipboard")
        }
        fn request_access(&self, _deadline_ms: u32) -> Option<ClipboardFailure> {
            unreachable!("the driver makes no call of a clipboard")
        }
        fn read_any(&self, _deadline_ms: u32) -> ClipboardRead {
            unreachable!("the driver makes no call of a clipboard")
        }
        fn write_picture(&self, _png: Vec<u8>, _deadline_ms: u32) -> Option<ClipboardFailure> {
            unreachable!("the driver makes no call of a clipboard")
        }
        fn pictures(&self) -> bool {
            unreachable!("the driver makes no call of a clipboard")
        }
        fn change_mark(&self) -> Option<u64> {
            unreachable!("the driver makes no call of a clipboard")
        }
    }

    fn own(operation: u64) -> Option<Own> {
        Some(Own {
            operation: NonZeroU64::new(operation).unwrap(),
            clipboard: Arc::new(Uncalled),
        })
    }

    /// An action of a clipboard of its own asked for while the person's is under way ends at
    /// once as failed, with its number, and the person's goes on to its own end.
    #[test]
    fn an_action_of_its_own_asked_while_the_persons_is_under_way_fails_at_once() {
        let mut pair = Pair::connected();
        pair.viewer.start(Send, None, NOW);
        pair.pump();
        let Job::Read { id, own: None, .. } = pair.job() else {
            panic!("the person's send reads this computer's clipboard");
        };
        pair.viewer.start(Receive, own(7), NOW);
        let started = ClipboardEvent::Started {
            direction: Send,
            operation: 0,
        };
        let refused = ClipboardEvent::Ended {
            direction: Receive,
            status: ClipboardStatus::Failed,
            bytes: 0,
            operation: 7,
        };
        assert_eq!(pair.viewer.take_events(), [started, refused]);
        let text = "the person's".to_owned();
        let read = ClipboardRead::Text { text };
        pair.viewer.done(Done::Read { id, read }, NOW);
        pair.pump();
        pair.host_wrote(Status::Success);
        let sent = ended(Send, ClipboardStatus::Success, 12);
        assert_eq!(pair.viewer.take_events(), [sent]);
        assert!(pair.viewer.take_jobs().is_empty(), "nothing else began");
    }

    /// The `Done` of a read of this computer's clipboard that held `text`.
    fn read_as(id: OperationId, text: &str) -> Done {
        let read = ClipboardRead::Text { text: text.into() };
        Done::Read { id, read }
    }

    /// A session that syncs sends this computer's text once the host has said that it takes
    /// part, and afterwards each time the clipboard's mark moves: not for the first mark it
    /// reads, which is where the session starts, nor for one that did not move or a
    /// platform that has none.
    #[test]
    fn a_session_that_syncs_sends_on_connect_and_on_each_move_of_the_mark() {
        let mut pair = Pair::unconnected_with(true, &[]);
        pair.viewer.connected(NOW);
        assert!(
            matches!(pair.job(), Job::Mark),
            "the mark first, and no read before the host takes part"
        );
        assert!(pair.host.set_connected(true).is_empty());
        pair.pump();
        let Job::Read { id, .. } = pair.job() else {
            panic!("the first send reads this computer's clipboard");
        };
        // The mark read before the text is where the session starts.
        pair.viewer.done(Done::Mark(Some(4)), NOW);
        pair.viewer.done(read_as(id, "first"), NOW);
        pair.pump();
        pair.host_wrote(Status::Success);
        assert_eq!(pair.host_writes, ["first"]);

        let later = NOW + MARK_EVERY_NS;
        pair.viewer.due(later);
        assert!(matches!(pair.job(), Job::Mark));
        pair.viewer.due(later + 1);
        assert!(
            pair.viewer.take_jobs().is_empty(),
            "one read of the mark at a time"
        );
        for mark in [Some(4), Some(4), None] {
            pair.viewer.done(Done::Mark(mark), NOW);
            assert!(pair.viewer.take_jobs().is_empty(), "{mark:?} sends nothing");
        }
        pair.viewer.done(Done::Mark(Some(5)), NOW);
        pair.pump();
        let Job::Read { id, .. } = pair.job() else {
            panic!("a moved mark sends this computer's text");
        };
        pair.viewer.done(read_as(id, "second"), NOW);
        pair.pump();
        pair.host_wrote(Status::Success);
        assert_eq!(pair.host_writes, ["first", "second"]);
        assert_eq!(pair.viewer.take_events(), [], "the shell is told nothing");
    }

    /// A session that syncs asks a host that settled `clipboard-keys` whether its clipboard
    /// changed, on its interval and only while nothing stands in the way; what changed there
    /// is written here once, an ask that found nothing new leaves no note, and a host that
    /// cannot tell is never asked.
    #[test]
    fn a_session_that_syncs_asks_the_host_on_its_interval_and_writes_what_changed() {
        let keys = rdx_session::FEATURE_CLIPBOARD_KEYS;
        let mut pair = Pair::with(true, &[keys]);
        let first = NOW + MARK_EVERY_NS;
        pair.viewer.due(first);
        assert!(matches!(pair.job(), Job::Mark));
        let asked = pair.viewer.next_message();
        assert!(matches!(
            asked,
            Some(ClipboardMessage::RequestChanged { wait_ms: 0, .. })
        ));
        pair.pump();
        pair.host_changed(false);
        assert!(!pair.viewer.is_busy(), "the ask is over");
        assert_eq!(pair.viewer.take_notes(), [], "nothing new is not noted");
        pair.viewer.due(first + 1);
        assert!(
            pair.viewer.next_message().is_none(),
            "not before its interval"
        );

        pair.host_text = Some("copied there".into());
        pair.viewer.due(first + PULL_EVERY_NS);
        pair.pump();
        pair.host_changed(true);
        let Job::Write { id, text, .. } = pair.job() else {
            panic!("what changed on the host is written here");
        };
        assert_eq!(text, "copied there");
        pair.viewer.done(Done::Write { id, failure: None }, NOW);
        let moved = noted(Receive, ClipboardStatus::Success, 12);
        assert_eq!(pair.viewer.take_notes(), [moved]);
        assert_eq!(pair.viewer.take_events(), []);

        // The same text, read again here after its own write moved the mark, goes nowhere.
        pair.viewer.done(Done::Mark(Some(1)), NOW);
        pair.viewer.done(Done::Mark(Some(2)), NOW);
        pair.pump();
        let Job::Read { id, .. } = pair.job() else {
            panic!("a moved mark sends this computer's text");
        };
        pair.viewer.done(read_as(id, "copied there"), NOW);
        pair.pump();
        assert!(pair.host_writes.is_empty(), "nothing went back");
        assert_eq!(pair.viewer.take_notes(), [unchanged(Send)]);

        let mut cannot_tell = Pair::with(true, &[]);
        cannot_tell.viewer.due(NOW);
        assert!(cannot_tell.viewer.next_message().is_none(), "never asked");
    }

    /// A paste that comes while an automatic action is under way waits for it, with no drop,
    /// and goes on once this computer's text is on the host; a receive asked for meanwhile
    /// does not take its place.
    #[test]
    fn a_paste_during_an_automatic_action_waits_for_it_and_goes_on_after() {
        let mut pair = Pair::with(true, &[]);
        let mut holds = Holds::new();
        pair.viewer.done(Done::Mark(Some(1)), NOW);
        pair.viewer.done(Done::Mark(Some(2)), NOW);
        pair.pump();
        let Job::Read { id, .. } = pair.job() else {
            panic!("a moved mark sends this computer's text");
        };
        let hold = holds.next();
        pair.viewer.keys(pasted(hold), NOW);
        pair.viewer.start_automatic(Receive, NOW);
        assert!(pair.viewer.take_releases().is_empty(), "the paste waits");
        pair.viewer.done(read_as(id, "copied here"), NOW);
        pair.pump();
        pair.host_wrote(Status::Success);
        let Job::Read { id, .. } = pair.job() else {
            panic!("the paste's own send reads this computer's clipboard");
        };
        pair.viewer.done(read_as(id, "copied here"), NOW);
        pair.pump();
        assert_eq!(pair.viewer.take_releases(), [(hold, Release::Forward)]);
        assert_eq!(pair.host_writes, ["copied here"], "written once");
        assert_eq!(dropped(&pair.viewer.take_events()), 0);
        assert!(
            pair.viewer.take_jobs().is_empty(),
            "the receive did not start"
        );
    }

    /// Turning sync off lets a waiting paste go on, and nothing more moves by itself;
    /// turning it on again sends this computer's text and asks for access only the first
    /// time in the session.
    #[test]
    fn turning_sync_off_lets_a_waiting_paste_go_and_on_again_sends_at_once() {
        let mut pair = Pair::with(false, &[]);
        pair.viewer.set_sync(true, NOW);
        assert_eq!(
            pair.viewer.take_lane_sync(),
            Some(ClipboardSyncMode::Bidirectional)
        );
        assert!(matches!(pair.job(), Job::Access { .. }), "access first");
        let hold = Holds::new().next();
        pair.viewer.keys(pasted(hold), NOW);
        assert!(
            pair.viewer.take_releases().is_empty(),
            "the paste waits for the send"
        );
        pair.viewer.set_sync(false, NOW);
        assert_eq!(pair.viewer.take_releases(), [(hold, Release::Forward)]);
        pair.viewer.done(Done::Access { failure: None }, NOW);
        pair.pump();
        pair.viewer.due(NOW);
        assert!(
            pair.viewer.take_jobs().is_empty(),
            "nothing moves by itself"
        );

        pair.viewer.set_sync(true, NOW);
        pair.pump();
        assert!(
            matches!(pair.job(), Job::Read { .. }),
            "a send at once, and no second request for access"
        );
    }

    /// In `ReceiveOnly` mode, the viewer never reads the local clipboard automatically (no mark,
    /// no connect send, no FocusGained send, no Paste hold send), pulls host changes automatically
    /// via `clipboard-keys` (`RequestChanged` polling and immediate `Copy`/`Cut` pulls), and still
    /// honours explicit `clipboard_send()`.
    #[test]
    fn receive_only_pulls_from_host_without_auto_send_and_allows_explicit_send() {
        let mut pair =
            Pair::unconnected_with_mode(ClipboardSyncMode::ReceiveOnly, &["clipboard-keys"]);
        pair.connect();
        assert!(
            pair.viewer.take_jobs().is_empty(),
            "ReceiveOnly must not read local mark or clipboard on connect"
        );

        // FocusGained and Paste chords trigger zero local reads, and any held Paste forwards.
        let hold = Holds::new().next();
        pair.viewer.keys(KeysNote::FocusGained, NOW);
        pair.viewer.keys(pasted(hold), NOW);
        assert_eq!(pair.viewer.take_releases(), [(hold, Release::Forward)]);
        assert!(
            pair.viewer.take_jobs().is_empty(),
            "ReceiveOnly must not auto-send on focus or paste"
        );

        // Scheduled `due()` polls the host (`RequestChanged`) and writes host text locally.
        pair.host_text = Some("copied on desktop".into());
        pair.viewer.due(NOW);
        pair.pump();
        pair.host_changed(true);
        let Job::Write { id, text, .. } = pair.job() else {
            panic!("ReceiveOnly poll must pull changed host clipboard");
        };
        assert_eq!(text, "copied on desktop");
        pair.viewer.done(Done::Write { id, failure: None }, NOW);
        pair.pump();

        // A remote Copy chord pulls immediately before the next 300 ms poll interval.
        pair.host_text = Some("second copy".into());
        pair.viewer.keys(
            KeysNote::Chord {
                chord: ClipboardChord::Copy,
                hold: None,
            },
            NOW + 50_000_000,
        );
        pair.pump();
        pair.host_changed(true);
        let Job::Write { id, text, .. } = pair.job() else {
            panic!("Copy chord in ReceiveOnly must pull immediately");
        };
        assert_eq!(text, "second copy");
        pair.viewer
            .done(Done::Write { id, failure: None }, NOW + 50_000_000);
        pair.pump();

        // Explicit `clipboard_send()` still works anytime in ReceiveOnly.
        pair.viewer.start(Send, None, NOW + 100_000_000);
        pair.pump();
        let Job::Read { id, .. } = pair.job() else {
            panic!("explicit send must still read local clipboard");
        };
        pair.viewer.done(
            Done::Read {
                id,
                read: ClipboardRead::Text {
                    text: "sent explicitly".into(),
                },
            },
            NOW + 100_000_000,
        );
        pair.pump();
        pair.host_wrote(Status::Success);
        assert_eq!(pair.host_writes, ["sent explicitly"]);
    }

    /// In `Bidirectional` mode, if an automatic local read returns `Denied` (e.g. dismissing iOS's
    /// paste banner), `is_local_unsent` must NOT remain latched and starve host -> viewer pulls.
    #[test]
    fn denied_auto_send_in_bidirectional_does_not_starve_host_pulls() {
        let mut pair = Pair::with(true, &["clipboard-keys"]);
        // A local mark change kicks off an automatic Send whose read is Denied by the OS/user.
        pair.viewer.done(Done::Mark(Some(2)), NOW + MARK_EVERY_NS);
        pair.pump();
        let Job::Read { id, .. } = pair.job() else {
            panic!("mark change starts automatic send");
        };
        pair.viewer.done(
            Done::Read {
                id,
                read: ClipboardRead::Failed {
                    reason: ClipboardFailure::Denied,
                },
            },
            NOW + MARK_EVERY_NS,
        );
        pair.pump();
        pair.viewer.take_notes();

        // Host copies new text: the next scheduled poll MUST pull it instead of being wedged.
        pair.host_text = Some("fresh from host".into());
        let later = NOW + MARK_EVERY_NS + PULL_EVERY_NS;
        pair.viewer.due(later);
        pair.pump();
        pair.host_changed(true);
        let jobs = pair.viewer.take_jobs();
        assert!(
            jobs.iter()
                .any(|job| matches!(job, Job::Write { text, .. } if text == "fresh from host")),
            "host->viewer poll must not be starved after Denied auto-send"
        );
    }
}
