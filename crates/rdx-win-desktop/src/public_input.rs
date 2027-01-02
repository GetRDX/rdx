use crate::app_window::{
    self, button_step, is_taken_front, key_admitted, pointer_target, ButtonStep, Front, Hit, Rect,
    WindowAim,
};
use crate::{
    keymap::scan_code,
    mouse::{self, Drag, Motion, Post},
    wheel::Wheel,
    DesktopError, Geometry,
};
use rdx_input::{
    input_tally::{EventCounts, InputTally},
    Action, Authority, Button, ControlError, Controller, Edge, Grant, InputSink, KeyTransition,
    LeaseToken, Message, Packet, PhysicalKey, Point, ReceiveOutcome, SessionEpoch,
    MAX_PACKET_BYTES,
};
use std::{
    cell::RefCell,
    collections::{BTreeSet, VecDeque},
    rc::Rc,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Condvar, Mutex, PoisonError, Weak,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const QUEUE_CAPACITY: usize = 64;
const REPLY_LIMIT: Duration = Duration::from_millis(500);
const LEASE_POLL_SLICE: Duration = Duration::from_millis(10);

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct PublicIdentity {
    pub(crate) session_id: u32,
    monitor: usize,
    output_name: [u16; 32],
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

unsafe extern "C" {
    fn rdx_public_check(identity: *const PublicIdentity) -> i32;
    fn rdx_public_input_ready(identity: *const PublicIdentity) -> i32;
    fn rdx_public_move(identity: *const PublicIdentity, x: i32, y: i32) -> i32;
    fn rdx_public_move_steps(identity: *const PublicIdentity, steps: *const i32, count: u32)
        -> i32;
    fn rdx_public_cursor_captured(identity: *const PublicIdentity) -> i32;
    fn rdx_public_cursor(identity: *const PublicIdentity, x: *mut i32, y: *mut i32) -> i32;
    fn rdx_public_place(identity: *const PublicIdentity, x: i32, y: i32) -> i32;
    fn rdx_public_button(identity: *const PublicIdentity, button: u32, down: i32) -> i32;
    fn rdx_public_key(identity: *const PublicIdentity, scan: u16, extended: i32, down: i32) -> i32;
    fn rdx_public_wheel(identity: *const PublicIdentity, horizontal: i16, vertical: i16) -> i32;
    fn rdx_public_window_above(at_pointer: i32) -> i32;
}

/// The ends of a host's input leases, shared by the host, which ends them, and the workers that
/// apply input under them ([`PublicInputWorker::enqueue_under`]). A worker applies a packet with
/// the fence held, and only while no lease has ended since the one it was handed on under, so
/// once [`Self::end`] returns nothing of the ended lease is applied any more.
#[derive(Clone, Default)]
pub struct LeaseFence(Arc<Fence>);

#[derive(Default)]
struct Fence {
    /// How many leases have ended, under the lock a packet is applied with.
    ends: Mutex<u64>,
    /// The same count, read without waiting.
    seen: AtomicU64,
}

impl LeaseFence {
    /// Ends the current lease. Waits only for a packet a worker is applying at this moment.
    pub fn end(&self) {
        let mut ends = self.0.ends.lock().unwrap_or_else(PoisonError::into_inner);
        *ends += 1;
        self.0.seen.store(*ends, Ordering::Release);
    }

    /// How many leases have ended.
    pub fn ends(&self) -> u64 {
        self.0.seen.load(Ordering::Acquire)
    }

    /// The lease that follows `ends` ended ones.
    pub fn lease(&self, ends: u64) -> Lease {
        Lease {
            fence: self.clone(),
            ends,
        }
    }
}

/// One lease of a [`LeaseFence`], under which a packet is handed on to a worker.
#[derive(Clone)]
pub struct Lease {
    fence: LeaseFence,
    ends: u64,
}

impl Lease {
    /// Whether a lease has ended since this one began, this one included.
    pub fn has_ended(&self) -> bool {
        self.fence.ends() != self.ends
    }

    /// Runs `apply` with the fence held, unless this lease has ended.
    fn admit<T>(&self, apply: impl FnOnce() -> T) -> Option<T> {
        let ends = self
            .fence
            .0
            .ends
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        (*ends == self.ends).then(apply)
    }
}

#[derive(Clone)]
pub struct CaptureBinding {
    identity: PublicIdentity,
    alive: Weak<AtomicBool>,
}

#[derive(Clone)]
pub struct PublicDesktopIdentity {
    identity: PublicIdentity,
}

impl PublicDesktopIdentity {
    pub fn is_current(&self) -> bool {
        unsafe { rdx_public_check(&self.identity) == 1 }
    }

    /// Whether this process may currently inject input into the same desktop,
    /// checked without sending any input.
    pub fn input_ready(&self) -> bool {
        unsafe { rdx_public_input_ready(&self.identity) == 1 }
    }
}

impl CaptureBinding {
    pub(crate) fn new(
        geometry: Geometry,
        identity: PublicIdentity,
        alive: Weak<AtomicBool>,
    ) -> Result<Self, DesktopError> {
        let width = identity
            .right
            .checked_sub(identity.left)
            .and_then(|v| u32::try_from(v).ok());
        let height = identity
            .bottom
            .checked_sub(identity.top)
            .and_then(|v| u32::try_from(v).ok());
        if identity.session_id == 0
            || identity.monitor == 0
            || width != Some(geometry.width)
            || height != Some(geometry.height)
            || identity.left != geometry.left
            || identity.top != geometry.top
            || !alive.upgrade().is_some_and(|v| v.load(Ordering::Acquire))
            || unsafe { rdx_public_check(&identity) } != 1
        {
            return Err(DesktopError::Invalidated);
        }
        Ok(Self { identity, alive })
    }

    fn check(&self) -> Result<(), DesktopError> {
        if !self
            .alive
            .upgrade()
            .is_some_and(|v| v.load(Ordering::Acquire))
            || unsafe { rdx_public_check(&self.identity) } != 1
        {
            Err(DesktopError::Invalidated)
        } else {
            Ok(())
        }
    }

    pub fn public_desktop_identity(&self) -> Result<PublicDesktopIdentity, DesktopError> {
        self.check()?;
        Ok(PublicDesktopIdentity {
            identity: self.identity,
        })
    }
}

struct Posted {
    keys: BTreeSet<PhysicalKey>,
    buttons: BTreeSet<Button>,
    /// The held keys and buttons whose up was asked for and that Windows has not taken: refused,
    /// or tried with the binding stale while capture makes its duplication again. The input that
    /// takes over at a rebind lets go of them at once ([`BoundInput::succeed`]), so an up the
    /// guest sent is not lost. A button the guest holds again is owed no more; a key's press during
    /// the rebind is dropped like any other input then, so its owed up still goes at the rebind
    /// and the guest presses it again to have it down.
    owed_keys: BTreeSet<PhysicalKey>,
    owed_buttons: BTreeSet<Button>,
    point: Point,
    uncertain: bool,
    /// Usages already reported as untypeable, so a held key logs once.
    skipped: BTreeSet<u16>,
    /// What this worker did with its input, by kind: events it received, handed to
    /// `SendInput`, had refused, and had kept from a higher-integrity window. Shared with the
    /// worker's owner, which adds each worker's counts to the session's.
    tally: Arc<Tally>,
    wheel: Wheel,
    /// In a session that shows one application's window, where its input lands; None in a
    /// session of the desktop.
    aim: Option<Arc<WindowAim>>,
    /// Where the guest's last absolute point landed, in desktop pixels, from which a held drag's
    /// step is taken in an app that has the cursor to itself (issue #785).
    trail: mouse::Trail,
    /// Detects held drags where the foreground app warps the cursor back to an anchor/center
    /// without hiding or clipping it, switching the drag to chunked relative `Post::Steps`.
    warp: mouse::WarpLatch,
}

impl Default for Posted {
    fn default() -> Self {
        Self {
            keys: BTreeSet::new(),
            buttons: BTreeSet::new(),
            owed_keys: BTreeSet::new(),
            owed_buttons: BTreeSet::new(),
            point: Point { x: 0, y: 0 },
            uncertain: false,
            skipped: BTreeSet::new(),
            tally: Arc::default(),
            wheel: Wheel::default(),
            aim: None,
            trail: mouse::Trail::default(),
            warp: mouse::WarpLatch::default(),
        }
    }
}

/// The kind of input event a count belongs to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kind {
    Key,
    Button,
    Move,
    Wheel,
}

/// One worker's counters, read by its owner without waiting for the worker to end.
#[derive(Default)]
struct EventCounters {
    received: AtomicU64,
    sent: AtomicU64,
    refused: AtomicU64,
    kept: AtomicU64,
}

impl EventCounters {
    fn snapshot(&self) -> EventCounts {
        EventCounts {
            received: self.received.load(Ordering::Relaxed),
            sent: self.sent.load(Ordering::Relaxed),
            refused: self.refused.load(Ordering::Relaxed),
            kept: self.kept.load(Ordering::Relaxed),
        }
    }
}

/// One worker's counters, by kind.
#[derive(Default)]
struct Tally {
    key: EventCounters,
    button: EventCounters,
    moves: EventCounters,
    wheel: EventCounters,
}

impl Tally {
    fn of(&self, kind: Kind) -> &EventCounters {
        match kind {
            Kind::Key => &self.key,
            Kind::Button => &self.button,
            Kind::Move => &self.moves,
            Kind::Wheel => &self.wheel,
        }
    }

    fn snapshot(&self) -> InputTally {
        InputTally {
            key: self.key.snapshot(),
            button: self.button.snapshot(),
            moves: self.moves.snapshot(),
            wheel: self.wheel.snapshot(),
        }
    }
}

/// Where a pointer event lands.
enum Landing {
    At(i32, i32),
    /// Nowhere: in a session of one window, a point where the window does not take it.
    Dropped,
    /// The output has no pixels.
    Unmapped,
}

/// Native result when Windows refused an event while the shared desktop still matches.
const REFUSED: i32 = 3;

/// The rectangle of the output `identity` names, in desktop pixels.
fn bounds(identity: &PublicIdentity) -> Rect {
    Rect {
        left: identity.left,
        top: identity.top,
        right: identity.right,
        bottom: identity.bottom,
    }
}

/// Reads the current OS cursor position in desktop pixels while `identity` still matches.
fn cursor_pos(identity: &PublicIdentity) -> Option<(i32, i32)> {
    let (mut x, mut y) = (0, 0);
    // SAFETY: the identity is a live, fully initialized value owned by the caller, and both
    // out-pointers name live locals.
    (unsafe { rdx_public_cursor(identity, &mut x, &mut y) } == 1).then_some((x, y))
}

/// Puts a cursor that a relative move took off the output `identity` names back at the
/// output's nearest pixel. A cursor that cannot be read or placed is left where it is: the
/// guest's next message tries again, and a press while it is off the output is refused
/// natively (`rdx_public_button`).
fn keep_on_output(identity: &PublicIdentity) {
    let Some((x, y)) = cursor_pos(identity) else {
        return;
    };
    if let Some((x, y)) = mouse::nearest_on(&bounds(identity), x, y) {
        // SAFETY: the identity is a live, fully initialized value owned by the caller. A cursor
        // not placed stays where it is, as said above.
        unsafe { rdx_public_place(identity, x, y) };
    }
}

/// Whether the app in front has the cursor to itself: hidden or clipped, as a game does that
/// reads the cursor and puts it back each frame (issue #785). Anything the native call cannot
/// say is a free cursor, as before this rule.
fn is_cursor_captured(identity: &PublicIdentity) -> bool {
    // SAFETY: the identity is a live, fully initialized value owned by the caller.
    unsafe { rdx_public_cursor_captured(identity) == 1 }
}

/// Where `point` of the viewer's picture lands on the output `identity` names, in desktop
/// pixels: the picture's edges are the output's first and last pixels, wherever the output lies
/// in the desktop (left of or above the primary, at a negative origin, included). None for an
/// output without pixels.
fn output_pixel(identity: &PublicIdentity, point: Point) -> Option<(i32, i32)> {
    let axis = |start: i32, end: i32, at: u16| {
        let pixels = i64::from(end) - i64::from(start);
        let pixel = i64::from(start) + i64::from(at) * (pixels - 1) / i64::from(u16::MAX);
        (pixels >= 1)
            .then_some(pixel)
            .and_then(|pixel| i32::try_from(pixel).ok())
    };
    Some((
        axis(identity.left, identity.right, point.x)?,
        axis(identity.top, identity.bottom, point.y)?,
    ))
}

fn native_key(identity: &PublicIdentity, key: PhysicalKey, down: bool) -> i32 {
    match scan_code(key.usage()) {
        // SAFETY: the identity is a live, fully initialized value owned by the caller.
        Some(scan) => unsafe {
            rdx_public_key(
                identity,
                scan.code,
                i32::from(scan.extended),
                i32::from(down),
            )
        },
        None => -1,
    }
}

impl Posted {
    /// Counts one event that was handed to a native input call, before its outcome is judged.
    /// An outcome of 0 or -1 means the call was not made at all: the identity no longer
    /// matched, the landing was dropped, or the event is unrepresentable.
    fn count_sent(&self, kind: Kind, outcome: i32) {
        if outcome != 0 && outcome != -1 {
            self.tally.of(kind).sent.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Counts an event Windows took that its window will not receive: a window that runs with
    /// more rights than this process, which Windows keeps input from without saying so. A
    /// button or wheel event goes to the window under the pointer (`at_pointer`), a key to the
    /// window in front. A pointer move is not counted: the pointer moves over such a window all
    /// the same.
    fn count_kept(&self, kind: Kind, outcome: i32, at_pointer: bool) {
        // SAFETY: a plain flag; it reads the pointer or foreground window and its process's
        // token.
        if kind != Kind::Move
            && outcome == 1
            && unsafe { rdx_public_window_above(i32::from(at_pointer)) } == 1
        {
            self.tally.of(kind).kept.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Counts one native input outcome under `kind` and turns it into the worker's result.
    fn result(&mut self, kind: Kind, outcome: i32, at_pointer: bool) -> Result<(), DesktopError> {
        self.count_sent(kind, outcome);
        self.count_kept(kind, outcome, at_pointer);
        if outcome == REFUSED {
            self.tally.of(kind).refused.fetch_add(1, Ordering::Relaxed);
        }
        self.judge(outcome)
    }

    /// Turns a native input outcome into the worker's result, without counting it: a pointer
    /// move a press or wheel step made to land is part of that event, not an event of its own.
    fn judge(&mut self, outcome: i32) -> Result<(), DesktopError> {
        match outcome {
            1 => Ok(()),
            2 => {
                self.uncertain = true;
                Err(DesktopError::Invalidated)
            }
            // One event Windows will not deliver must never end the viewer's session. It is
            // counted, and the session's total is noted when it ends.
            REFUSED => Ok(()),
            -1 => Err(DesktopError::UnsupportedInput),
            _ => Err(DesktopError::Unavailable),
        }
    }

    fn received(&self, kind: Kind) {
        self.tally.of(kind).received.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts a release the host posts at a revocation or at the worker's end. It was not
    /// received from the viewer, but it was sent, and Windows may refuse or keep it too.
    fn count_release(&self, kind: Kind, outcome: i32, at_pointer: bool) {
        self.count_sent(kind, outcome);
        self.count_kept(kind, outcome, at_pointer);
        if outcome == REFUSED {
            self.tally.of(kind).refused.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Where `point` of the viewer's picture lands: on the output `identity` names in a session
    /// of the desktop. In a session of one window (the app-stream design), on the window, and
    /// only where it lies on that output and the window or one of its own takes it; nowhere
    /// while no window is shown. A release is judged the same way: one that would land on
    /// another window is let go where the pointer is, without moving it there.
    fn landing(&self, identity: &PublicIdentity, point: Point) -> Landing {
        let Some(aim) = &self.aim else {
            return output_pixel(identity, point)
                .map_or(Landing::Unmapped, |(x, y)| Landing::At(x, y));
        };
        let aimed = aim.get();
        let bound = bounds(identity);
        let target = aimed.map(|aimed| aimed.aim);
        let landed = pointer_target(target.as_ref(), bound, point, |x, y| {
            aimed.map_or(Hit::Unknown, |aimed| {
                app_window::hit(aimed.aim.handle, aimed.thread, x, y)
            })
        });
        landed.map_or(Landing::Dropped, |(x, y)| Landing::At(x, y))
    }

    /// Moves the pointer to where `point` of the viewer's picture lands ([`Self::landing`]);
    /// whether it moved. A point dropped moves nothing. A refusal is counted under `kind`,
    /// the event whose landing this is; a pointer move itself is never counted as kept.
    fn move_to(
        &mut self,
        identity: &PublicIdentity,
        point: Point,
        kind: Kind,
    ) -> Result<bool, DesktopError> {
        let (x, y) = match self.landing(identity, point) {
            Landing::At(x, y) => (x, y),
            Landing::Dropped => return Ok(false),
            Landing::Unmapped => return Err(DesktopError::Unavailable),
        };
        // SAFETY: the identity is a live, fully initialized value owned by the caller.
        let outcome = unsafe { rdx_public_move(identity, x, y) };
        if kind == Kind::Move {
            self.result(kind, outcome, false)?;
        } else {
            // The move is how this press or wheel step lands, not an event of its own: only
            // the event's own injection is counted.
            self.judge(outcome)?;
        }
        self.point = point;
        Ok(true)
    }

    /// Whether a press of `key` goes: always in a session of the desktop. In a session of one
    /// window, only while it, or one of its own windows the picture shows, is in front, which
    /// the window is asked to become first, and never one of the shell's own shortcuts with the
    /// keys the session holds.
    fn key_goes(&self, key: PhysicalKey) -> bool {
        let Some(aim) = &self.aim else {
            return true;
        };
        let aimed = aim.get();
        let is_held = |usage| self.keys.iter().any(|held| held.usage() == usage);
        key_admitted(
            aimed.map(|aimed| aimed.aim).as_ref(),
            key.usage(),
            is_held,
            || {
                let Some(aimed) = aimed else {
                    return Front::Other;
                };
                let (handle, thread) = (aimed.aim.handle, aimed.thread);
                let front = app_window::front(handle, thread);
                if is_taken_front(&aimed.aim, front) {
                    return front;
                }
                app_window::activate(handle);
                app_window::front(handle, thread)
            },
        )
    }

    fn button_code(button: Button) -> u32 {
        match button {
            Button::Primary => 0,
            Button::Secondary => 1,
            Button::Middle => 2,
            Button::Back => 3,
            Button::Forward => 4,
        }
    }

    fn apply(&mut self, binding: &CaptureBinding, action: Action) -> Result<(), DesktopError> {
        self.apply_counted(binding, action, true)
    }

    /// Applies an event the host releases when a lease ends. It was not received from the
    /// viewer, so it counts as sent, refused or kept, never as received.
    fn released(&mut self, binding: &CaptureBinding, action: Action) -> Result<(), DesktopError> {
        self.apply_counted(binding, action, false)
    }

    fn apply_counted(
        &mut self,
        binding: &CaptureBinding,
        action: Action,
        is_received: bool,
    ) -> Result<(), DesktopError> {
        if let Action::Key { key, .. } = action {
            // One key this host cannot type must never end the viewer's session.
            if scan_code(key.usage()).is_none() {
                if is_received {
                    self.received(Kind::Key);
                }
                // Once per key, and without saying which: the line must not tell what a remote
                // user typed.
                if self.skipped.insert(key.usage()) {
                    eprintln!("Skipped a key this Windows host cannot type.");
                }
                return Ok(());
            }
        }
        binding.check()?;
        let id = &binding.identity;
        match action {
            Action::Move(point) => {
                if is_received {
                    self.received(Kind::Move);
                }
                self.move_to(id, point, Kind::Move)?;
            }
            Action::Button {
                button,
                edge,
                point,
            } => {
                if is_received {
                    self.received(Kind::Button);
                }
                if edge == Edge::Down && self.buttons.contains(&button)
                    || edge == Edge::Up && !self.buttons.contains(&button)
                {
                    return Ok(());
                }
                let lands = self.move_to(id, point, Kind::Button)?;
                if button_step(edge, lands) == ButtonStep::Drop {
                    return Ok(());
                }
                self.post_button(id, button, edge)?;
            }
            Action::Key { key, transition } => {
                if is_received {
                    self.received(Kind::Key);
                }
                // As `rdx_input::Controller` does, which a caller without one (`BoundInput`)
                // relies on: a repeat of a key not held would press a key nothing lets go of.
                let is_held = self.keys.contains(&key);
                if transition != KeyTransition::Up {
                    // Held again: an up owed from before is owed no more.
                    self.owed_keys.remove(&key);
                }
                let posts = match transition {
                    KeyTransition::Down => !is_held,
                    KeyTransition::Up => is_held,
                    KeyTransition::Repeat => is_held && !key.is_modifier(),
                };
                if !posts {
                    return Ok(());
                }
                if transition != KeyTransition::Up && !self.key_goes(key) {
                    return Ok(());
                }
                let outcome = native_key(id, key, transition != KeyTransition::Up);
                if transition == KeyTransition::Up {
                    self.key_up(key, outcome);
                } else if transition == KeyTransition::Down && (outcome == 1 || outcome == 2) {
                    self.keys.insert(key);
                }
                self.result(Kind::Key, outcome, false)?;
            }
            Action::Wheel {
                point,
                horizontal,
                vertical,
            } => {
                if is_received {
                    self.received(Kind::Wheel);
                }
                if !self.move_to(id, point, Kind::Wheel)? {
                    return Ok(());
                }
                self.post_wheel(id, horizontal, vertical)?;
            }
        }
        Ok(())
    }

    /// Posts `edge` of `button` where the pointer is, and keeps the set of buttons held: a
    /// press is held once Windows took it, or may have (outcome 2), so that it is let go of
    /// later; a release lets go of it only once Windows took it.
    fn post_button(
        &mut self,
        id: &PublicIdentity,
        button: Button,
        edge: Edge,
    ) -> Result<(), DesktopError> {
        // SAFETY: the identity is a live, fully initialized value owned by the caller.
        let outcome = unsafe {
            rdx_public_button(id, Self::button_code(button), i32::from(edge == Edge::Down))
        };
        if edge == Edge::Down {
            self.owed_buttons.remove(&button);
            if outcome == 1 || outcome == 2 {
                self.buttons.insert(button);
            }
        } else if outcome == 1 {
            self.buttons.remove(&button);
            self.owed_buttons.remove(&button);
        } else {
            self.owed_buttons.insert(button);
        }
        self.result(Kind::Button, outcome, true)
    }

    /// Keeps what an up of the held `key` did: let go once Windows took it, else owed.
    fn key_up(&mut self, key: PhysicalKey, outcome: i32) {
        if outcome == 1 {
            self.keys.remove(&key);
            self.owed_keys.remove(&key);
        } else {
            self.owed_keys.insert(key);
        }
    }

    /// Posts one wheel step, in the wire's pixels, where the pointer is.
    fn post_wheel(
        &mut self,
        id: &PublicIdentity,
        horizontal: i16,
        vertical: i16,
    ) -> Result<(), DesktopError> {
        let (horizontal, vertical) = self.wheel.units(horizontal, vertical);
        // SAFETY: the identity is a live, fully initialized value owned by the caller.
        let outcome = unsafe { rdx_public_wheel(id, horizontal, vertical) };
        self.result(Kind::Wheel, outcome, true)
    }

    /// Moves the pointer by a relative step as small relative moves ([`mouse::pieces`]) in one
    /// native call, then keeps it on the output ([`keep_on_output`]), so Windows "Enhance pointer
    /// precision" never magnifies large relative deltas (issue #785). One guest movement: counted
    /// once as received and once as sent, though `SendInput` gets one event for each piece. A step
    /// of nothing posts and counts nothing.
    fn move_in_steps(&mut self, id: &PublicIdentity, dx: i32, dy: i32) -> Result<(), DesktopError> {
        let flat: Vec<i32> = mouse::pieces(dx, dy)
            .into_iter()
            .flat_map(|(dx, dy)| [dx, dy])
            .collect();
        if flat.is_empty() {
            return Ok(());
        }
        self.received(Kind::Move);
        let count = u32::try_from(flat.len() / 2).map_err(|_| DesktopError::UnsupportedInput)?;
        // SAFETY: the identity is a live, fully initialized value owned by the caller, and
        // `flat` holds `count` pairs of counts.
        let outcome = unsafe { rdx_public_move_steps(id, flat.as_ptr(), count) };
        self.result(Kind::Move, outcome, false)?;
        if outcome == 1 {
            keep_on_output(id);
        }
        Ok(())
    }

    /// Posts `plan` in its order ([`mouse::walk`]: after a failure only releases go, and after
    /// a move that landed nowhere no press), each post that goes counted as received from the
    /// guest.
    fn post(&mut self, id: &PublicIdentity, plan: Vec<Post>) -> Result<(), DesktopError> {
        mouse::walk(plan, |post| match post {
            Post::MoveTo(point) => {
                self.received(Kind::Move);
                self.move_to(id, point, Kind::Move)
            }
            Post::Steps { dx, dy } => self.move_in_steps(id, dx, dy).map(|()| true),
            Post::Button(button, edge) => {
                self.received(Kind::Button);
                self.post_button(id, button, edge).map(|()| true)
            }
        })
    }

    /// Applies one message of a guest's pointer: `motion`, then the buttons held after it
    /// ([`mouse::plan`]). While the binding does not check, only the releases of what `after`
    /// drops are posted, as [`Self::release`] posts, with the native identity check alone, and
    /// the message as a whole was not applied.
    ///
    /// A relative message first puts back a cursor that is off the output, as well as after
    /// its move: Windows hands `SendInput` to its raw input thread, so the cursor read right
    /// after the last move may not have seen that move yet (probe P-W1 checks whether it
    /// does), and a press of this message, often one that moves nothing, would then be refused
    /// off the output.
    ///
    /// While a button is held and the app in front hides or clips the cursor, the movement goes
    /// as small relative steps whichever way it came ([`mouse::plan`], issue #785): the step
    /// from the guest's last absolute point for an absolute message, its own counts for a
    /// relative one. The cursor is then kept on the output before the move as well.
    fn motion(
        &mut self,
        binding: &CaptureBinding,
        motion: Motion,
        after: &BTreeSet<Button>,
    ) -> Result<(), DesktopError> {
        // A button the guest holds again is owed no more: no edge is posted for it.
        self.owed_buttons.retain(|button| !after.contains(button));
        let is_bound = binding.check().is_ok();
        let id = &binding.identity;
        if !is_bound || self.buttons.is_empty() {
            self.warp.reset();
        }
        // The trail follows every absolute point while bound, whether it is posted as one or as
        // steps, so that a drag's first step in a game is from the point before it.
        let here = match motion {
            Motion::To(point) if is_bound => match self.landing(id, point) {
                Landing::At(x, y) => Some((x, y)),
                Landing::Dropped | Landing::Unmapped => None,
            },
            _ => None,
        };
        let step = match motion {
            Motion::To(_) if is_bound => self.trail.step_to(here),
            _ => None,
        };
        let is_captured = is_bound
            && !self.buttons.is_empty()
            && (is_cursor_captured(id)
                || (matches!(motion, Motion::To(_)) && self.warp.observe(cursor_pos(id))));
        let drag = if is_captured {
            Drag::Captured { step }
        } else {
            Drag::Free
        };
        if is_bound && (matches!(motion, Motion::By { .. }) || drag != Drag::Free) {
            keep_on_output(id);
        }
        let plan = mouse::plan(motion, &self.buttons, after, is_bound, drag);
        let posted = self.post(&binding.identity, plan);
        if is_bound && !self.buttons.is_empty() {
            if posted.is_ok() && drag == Drag::Free {
                if let Some(at) = here {
                    self.warp.record_posted(at);
                }
            }
        } else {
            self.warp.reset();
        }
        if is_bound {
            posted
        } else {
            Err(DesktopError::Invalidated)
        }
    }

    /// Takes over what `earlier` still holds (its keys and buttons) and whether one of its
    /// posts may or may not have reached Windows, which `earlier` then no longer holds, so that
    /// this input's next message lets go of them and its own release reports them. A key or
    /// button taken over is down in Windows already: no plan presses it again.
    fn take_over(&mut self, earlier: &mut Posted) {
        self.keys.append(&mut earlier.keys);
        self.buttons.append(&mut earlier.buttons);
        self.owed_keys.append(&mut earlier.owed_keys);
        self.owed_buttons.append(&mut earlier.owed_buttons);
        self.uncertain |= std::mem::take(&mut earlier.uncertain);
    }

    /// Lets go of `key`, received from the guest, if it is held, with no check of the binding,
    /// as [`Self::let_go_dropped`] lets go of a button; CleanupUncertain while it stays held,
    /// owed to the input that takes over ([`Self::let_go_owed`]).
    fn let_go_key(&mut self, id: &PublicIdentity, key: PhysicalKey) -> Result<(), DesktopError> {
        if !self.keys.contains(&key) {
            return Ok(());
        }
        self.received(Kind::Key);
        let outcome = native_key(id, key, false);
        self.key_up(key, outcome);
        let posted = self.result(Kind::Key, outcome, false);
        if self.keys.contains(&key) {
            return Err(DesktopError::CleanupUncertain);
        }
        posted
    }

    /// Lets go of every key and button whose up is owed, in [`Self::release`]'s order (the keys
    /// that are not modifiers, the buttons, then the modifiers), where the pointer is. They were
    /// received from the guest already, so each counts as a release the host posts. One that
    /// Windows does not take stays owed, for this input's release.
    fn let_go_owed(&mut self, id: &PublicIdentity) {
        let keys: Vec<_> = self.owed_keys.intersection(&self.keys).copied().collect();
        let buttons: Vec<_> = self
            .owed_buttons
            .intersection(&self.buttons)
            .copied()
            .collect();
        let (modifiers, others): (Vec<_>, Vec<_>) =
            keys.into_iter().partition(|key| key.is_modifier());
        for key in others {
            let outcome = native_key(id, key, false);
            self.count_release(Kind::Key, outcome, false);
            self.key_up(key, outcome);
        }
        for button in buttons {
            // SAFETY: the identity is a live, fully initialized value owned by the caller.
            let outcome = unsafe { rdx_public_button(id, Self::button_code(button), 0) };
            self.count_release(Kind::Button, outcome, true);
            if outcome == 1 {
                self.buttons.remove(&button);
                self.owed_buttons.remove(&button);
            }
        }
        for key in modifiers {
            let outcome = native_key(id, key, false);
            self.count_release(Kind::Key, outcome, false);
            self.key_up(key, outcome);
        }
    }

    /// Lets go of the held buttons that `after` does not hold, with no check of the binding,
    /// as [`Self::release`] lets go; CleanupUncertain while any of them stays held.
    fn let_go_dropped(
        &mut self,
        id: &PublicIdentity,
        after: &BTreeSet<Button>,
    ) -> Result<(), DesktopError> {
        self.owed_buttons.retain(|button| !after.contains(button));
        let posted = self.post(id, mouse::releases(&self.buttons, after));
        if self.buttons.difference(after).next().is_some() {
            return Err(DesktopError::CleanupUncertain);
        }
        posted
    }

    /// One wheel step, in the wire's pixels, where the pointer is now: no move.
    fn wheel_at_cursor(
        &mut self,
        binding: &CaptureBinding,
        horizontal: i16,
        vertical: i16,
    ) -> Result<(), DesktopError> {
        binding.check()?;
        self.received(Kind::Wheel);
        self.post_wheel(&binding.identity, horizontal, vertical)
    }

    fn release(&mut self, binding: &CaptureBinding) -> Result<(), DesktopError> {
        let id = &binding.identity;
        let mut failed = self.uncertain;
        let keys: Vec<_> = self.keys.iter().copied().collect();
        let buttons: Vec<_> = self.buttons.iter().copied().collect();
        for key in keys.iter().filter(|key| !key.is_modifier()) {
            let outcome = native_key(id, *key, false);
            self.count_release(Kind::Key, outcome, false);
            if outcome == 1 {
                self.keys.remove(key);
            } else {
                failed = true;
            }
        }
        for button in buttons {
            let outcome = unsafe { rdx_public_button(id, Self::button_code(button), 0) };
            self.count_release(Kind::Button, outcome, true);
            if outcome == 1 {
                self.buttons.remove(&button);
            } else {
                failed = true;
            }
        }
        for key in keys.iter().filter(|key| key.is_modifier()) {
            let outcome = native_key(id, *key, false);
            self.count_release(Kind::Key, outcome, false);
            if outcome == 1 {
                self.keys.remove(key);
            } else {
                failed = true;
            }
        }
        let (keys, buttons) = (&self.keys, &self.buttons);
        self.owed_keys.retain(|key| keys.contains(key));
        self.owed_buttons.retain(|button| buttons.contains(button));
        if self.buttons.is_empty() {
            self.warp.reset();
        }
        if failed || !self.keys.is_empty() || !self.buttons.is_empty() {
            Err(DesktopError::CleanupUncertain)
        } else {
            Ok(())
        }
    }
}

struct Sink {
    binding: CaptureBinding,
    posted: Rc<RefCell<Posted>>,
    deadline: Rc<RefCell<Option<Instant>>>,
    origin: Instant,
    stopped: Arc<AtomicBool>,
}

impl Sink {
    /// Applies one event, counting it as received only when the viewer sent it. A release the
    /// host posts at a lease end is sent, refused or kept, but never received.
    fn apply(&mut self, action: Action, is_received: bool) -> Result<(), DesktopError> {
        if self.stopped.load(Ordering::Acquire)
            && !matches!(
                action,
                Action::Button { edge: Edge::Up, .. }
                    | Action::Key {
                        transition: KeyTransition::Up,
                        ..
                    }
            )
        {
            return Err(DesktopError::WorkerStopped);
        }
        let mut posted = self.posted.borrow_mut();
        if is_received {
            posted.apply(&self.binding, action)
        } else {
            posted.released(&self.binding, action)
        }
    }
}

impl InputSink for Sink {
    type Error = DesktopError;

    fn authority(&mut self, authority: Authority) -> Result<(), Self::Error> {
        match authority {
            Authority::Reset { deadline } | Authority::Renew { deadline } => {
                if self.stopped.load(Ordering::Acquire) {
                    return Err(DesktopError::WorkerStopped);
                }
                self.binding.check()?;
                *self.deadline.borrow_mut() = self.origin.checked_add(deadline);
                if self.deadline.borrow().is_none() {
                    return Err(DesktopError::WorkerStopped);
                }
            }
            Authority::Revoked => {
                *self.deadline.borrow_mut() = None;
            }
        }
        Ok(())
    }

    fn emit(&mut self, action: Action) -> Result<(), Self::Error> {
        self.apply(action, true)
    }

    fn released(&mut self, action: Action) -> Result<(), Self::Error> {
        self.apply(action, false)
    }

    fn emit_before(&mut self, action: Action, deadline: Duration) -> Result<(), Self::Error> {
        if Instant::now() >= self.origin + deadline {
            return Err(DesktopError::WorkerStopped);
        }
        self.emit(action)
    }
}

/// Fixed-size inline packet buffer (at most `MAX_PACKET_BYTES` = 38 bytes), avoiding per-packet
/// heap allocation (`Vec<u8>`) on the input hot path.
#[derive(Clone, Copy)]
struct InlinePacket {
    bytes: [u8; MAX_PACKET_BYTES],
    len: u8,
}

impl InlinePacket {
    fn from_slice(slice: &[u8]) -> Option<Self> {
        if slice.len() > MAX_PACKET_BYTES {
            return None;
        }
        let mut bytes = [0u8; MAX_PACKET_BYTES];
        bytes[..slice.len()].copy_from_slice(slice);
        Some(Self {
            bytes,
            len: slice.len() as u8,
        })
    }

    fn as_slice(&self) -> &[u8] {
        &self.bytes[..usize::from(self.len)]
    }
}

/// Metadata extracted from a valid pointer-move packet (`Action::Move`) for safe queue coalescing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MoveKey {
    epoch: SessionEpoch,
    token: LeaseToken,
    sequence: u64,
}

fn move_key(bytes: &[u8]) -> Option<MoveKey> {
    let packet = Packet::decode(bytes).ok()?;
    matches!(packet.message(), Message::Input(Action::Move(_))).then_some(MoveKey {
        epoch: packet.epoch(),
        token: packet.token(),
        sequence: packet.sequence(),
    })
}

/// Whether dropping this packet under sustained queue saturation preserves held-key and lease
/// correctness. Drops never discard key/button releases, `Reset`, or `Release`.
fn is_droppable_packet(bytes: &[u8]) -> bool {
    let Ok(packet) = Packet::decode(bytes) else {
        return false;
    };
    matches!(
        packet.message(),
        Message::Heartbeat
            | Message::Input(
                Action::Move(_)
                    | Action::Wheel { .. }
                    | Action::Key {
                        transition: KeyTransition::Repeat,
                        ..
                    }
            )
    )
}

/// Whether this packet can be dropped on ingress without leaving a held key or button stuck
/// (includes presses that have not yet been sent to Windows).
fn is_droppable_on_ingress(bytes: &[u8]) -> bool {
    let Ok(packet) = Packet::decode(bytes) else {
        return false;
    };
    matches!(
        packet.message(),
        Message::Heartbeat
            | Message::Input(
                Action::Move(_)
                    | Action::Wheel { .. }
                    | Action::Key {
                        transition: KeyTransition::Down | KeyTransition::Repeat,
                        ..
                    }
                    | Action::Button {
                        edge: Edge::Down,
                        ..
                    }
            )
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PushOutcome {
    Queued,
    Full,
    Closed,
}

enum ReplyValue {
    Unit(Result<(), DesktopError>),
    Outcome(Result<ReceiveOutcome, DesktopError>),
    Grant(Result<Option<Grant>, DesktopError>),
}

enum Request {
    Connected {
        connected: bool,
        reply_id: u64,
    },
    /// A packet, with the lease it was handed on under when the host fences its leases.
    /// `reply_id` is `None` for non-blocking pipelined `enqueue_under` packets (which also allow
    /// consecutive pointer-move coalescing) and `Some(id)` for synchronous `enqueue`.
    Packet {
        packet: InlinePacket,
        lease: Option<Lease>,
        move_key: Option<MoveKey>,
        reply_id: Option<u64>,
    },
    Grant {
        reply_id: u64,
    },
    Revoke {
        reply_id: u64,
    },
}

struct MailboxState {
    queue: VecDeque<Request>,
    next_reply_id: u64,
    replies: VecDeque<(u64, ReplyValue)>,
    stopped: bool,
    worker_done: bool,
}

impl MailboxState {
    fn new() -> Self {
        Self {
            queue: VecDeque::with_capacity(QUEUE_CAPACITY),
            next_reply_id: 1,
            replies: VecDeque::with_capacity(4),
            stopped: false,
            worker_done: false,
        }
    }

    fn alloc_reply_id(&mut self) -> u64 {
        let id = self.next_reply_id;
        self.next_reply_id = self.next_reply_id.wrapping_add(1).max(1);
        id
    }

    fn is_closed(&self) -> bool {
        self.stopped || self.worker_done
    }

    /// Removes queued async packets whose lease has already ended (guaranteed `Ignored`).
    fn prune_ended_leases(&mut self) {
        self.queue.retain(|req| {
            !matches!(
                req,
                Request::Packet {
                    lease: Some(lease),
                    reply_id: None,
                    ..
                } if lease.has_ended()
            )
        });
    }

    /// Evicts the oldest droppable async packet (`Move`, `Wheel`, `Heartbeat`, `Key::Repeat`) to
    /// make room for a state-critical packet under sustained saturation.
    fn evict_oldest_droppable(&mut self) -> bool {
        let Some(pos) = self.queue.iter().position(|req| {
            matches!(
                req,
                Request::Packet {
                    packet,
                    reply_id: None,
                    ..
                } if is_droppable_packet(packet.as_slice())
            )
        }) else {
            return false;
        };
        self.queue.remove(pos);
        true
    }

    /// Evicts oldest droppable async packets until `queue.len() < QUEUE_CAPACITY`, returning
    /// `true` once space is available.
    fn make_room_for_packet(&mut self) -> bool {
        while self.queue.len() >= QUEUE_CAPACITY {
            if !self.evict_oldest_droppable() {
                return false;
            }
        }
        true
    }

    /// Pushes a packet into the bounded queue, coalescing consecutive async pointer-move packets
    /// that share the same lease, session epoch, and lease token with strictly increasing sequence.
    fn push_packet(
        &mut self,
        packet: InlinePacket,
        lease: Option<Lease>,
        reply_id: Option<u64>,
    ) -> PushOutcome {
        if self.is_closed() {
            return PushOutcome::Closed;
        }
        let key = move_key(packet.as_slice());
        if reply_id.is_none() {
            if let Some(new_key) = key {
                if let Some(Request::Packet {
                    packet: prev_packet,
                    lease: prev_lease,
                    move_key: Some(prev_key),
                    reply_id: None,
                }) = self.queue.back_mut()
                {
                    let same_lease = match (prev_lease.as_ref(), lease.as_ref()) {
                        (None, None) => true,
                        (Some(a), Some(b)) => {
                            Arc::ptr_eq(&a.fence.0, &b.fence.0) && a.ends == b.ends
                        }
                        _ => false,
                    };
                    if same_lease
                        && prev_key.epoch == new_key.epoch
                        && prev_key.token == new_key.token
                        && new_key.sequence > prev_key.sequence
                    {
                        *prev_packet = packet;
                        *prev_key = new_key;
                        return PushOutcome::Queued;
                    }
                }
            }
        }
        if self.queue.len() >= QUEUE_CAPACITY {
            self.prune_ended_leases();
        }
        if self.queue.len() >= QUEUE_CAPACITY {
            return PushOutcome::Full;
        }
        self.queue.push_back(Request::Packet {
            packet,
            lease,
            move_key: key,
            reply_id,
        });
        PushOutcome::Queued
    }

    fn take_reply(&mut self, id: u64) -> Option<ReplyValue> {
        let pos = self.replies.iter().position(|(rid, _)| *rid == id)?;
        self.replies.remove(pos).map(|(_, val)| val)
    }
}

struct Mailbox {
    state: Mutex<MailboxState>,
    wake_worker: Condvar,
    wake_space: Condvar,
    wake_caller: Condvar,
}

impl Mailbox {
    fn new() -> Self {
        Self {
            state: Mutex::new(MailboxState::new()),
            wake_worker: Condvar::new(),
            wake_space: Condvar::new(),
            wake_caller: Condvar::new(),
        }
    }

    fn request_stop(&self, stopped: &AtomicBool) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.stopped = true;
        stopped.store(true, Ordering::Release);
        self.wake_worker.notify_one();
        self.wake_space.notify_all();
        self.wake_caller.notify_all();
    }

    fn send_reply(&self, reply_id: u64, value: ReplyValue) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.replies.push_back((reply_id, value));
        self.wake_caller.notify_all();
    }

    fn mark_done(&self, stopped: &AtomicBool) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.stopped = true;
        state.worker_done = true;
        stopped.store(true, Ordering::Release);
        self.wake_space.notify_all();
        self.wake_caller.notify_all();
    }

    fn wait_reply_until(&self, reply_id: u64, deadline: Instant) -> Option<ReplyValue> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(reply) = state.take_reply(reply_id) {
                return Some(reply);
            }
            if state.worker_done {
                return None;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let (next, _) = self
                .wake_caller
                .wait_timeout(state, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            state = next;
        }
    }
}

pub struct PublicInputWorker {
    mailbox: Arc<Mailbox>,
    stopped: Arc<AtomicBool>,
    thread: Option<JoinHandle<Result<(), DesktopError>>>,
    terminal: Option<Result<(), DesktopError>>,
    failure: Arc<Mutex<Option<DesktopError>>>,
    tally: Arc<Tally>,
}

impl PublicInputWorker {
    pub fn start(binding: CaptureBinding, epoch: SessionEpoch) -> Result<Self, DesktopError> {
        Self::start_with(binding, epoch, None)
    }

    /// A worker for a session that shows one application's window (the app-stream design):
    /// moves, presses and wheel steps land on the part of the window `aim` names, only where
    /// the window takes them, key presses only while it is in front, and all of them nowhere
    /// while `aim` names no window. Releases always go.
    pub fn start_aimed(
        binding: CaptureBinding,
        epoch: SessionEpoch,
        aim: Arc<WindowAim>,
    ) -> Result<Self, DesktopError> {
        Self::start_with(binding, epoch, Some(aim))
    }

    fn start_with(
        binding: CaptureBinding,
        epoch: SessionEpoch,
        aim: Option<Arc<WindowAim>>,
    ) -> Result<Self, DesktopError> {
        binding.check()?;
        let mailbox = Arc::new(Mailbox::new());
        let worker_mailbox = Arc::clone(&mailbox);
        let stopped = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stopped);
        let failure = Arc::new(Mutex::new(None));
        let worker_failure = Arc::clone(&failure);
        let tally = Arc::new(Tally::default());
        let posted = Posted {
            tally: Arc::clone(&tally),
            aim,
            ..Posted::default()
        };
        let thread = thread::Builder::new()
            .name("rdx-win-public-input".into())
            .spawn(move || {
                run(
                    binding,
                    epoch,
                    worker_mailbox,
                    worker_stop,
                    worker_failure,
                    posted,
                )
            })
            .map_err(|_| DesktopError::Unavailable)?;
        Ok(Self {
            mailbox,
            stopped,
            thread: Some(thread),
            terminal: None,
            failure,
            tally,
        })
    }

    /// What this worker did with the input it received, by kind, so far. Its owner adds it to
    /// the session's counts when the worker ends; it may also be read while the worker runs.
    pub fn input_tally(&self) -> InputTally {
        self.tally.snapshot()
    }

    /// How many input events Windows refused or kept from the window in front so far: one
    /// that runs with more rights than the host.
    pub fn refused_input(&self) -> u64 {
        self.input_tally().refused_total()
    }

    /// Enqueues a synchronous control request (`Connected`, `Grant`, `Revoke`) without letting a
    /// full async packet queue fail or kill the worker, then waits up to `REPLY_LIMIT`.
    fn call_control(&self, make: impl FnOnce(u64) -> Request) -> Result<ReplyValue, DesktopError> {
        let deadline = Instant::now() + REPLY_LIMIT;
        let reply_id = {
            let mut state = self
                .mailbox
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if state.is_closed() {
                return Err(DesktopError::WorkerStopped);
            }
            let id = state.alloc_reply_id();
            state.queue.push_back(make(id));
            self.mailbox.wake_worker.notify_one();
            id
        };
        match self.mailbox.wait_reply_until(reply_id, deadline) {
            Some(reply) => Ok(reply),
            None => {
                self.halt();
                Err(DesktopError::CleanupUncertain)
            }
        }
    }

    /// Stops taking input and wakes the worker, which then releases every held key and button
    /// and ends. Nothing waits here for that.
    fn halt(&self) {
        self.mailbox.request_stop(&self.stopped);
    }

    pub fn connected(&self, connected: bool) -> Result<(), DesktopError> {
        if !connected {
            self.halt();
            return Ok(());
        }
        if self.stopped.load(Ordering::Acquire) {
            return Err(DesktopError::WorkerStopped);
        }
        match self.call_control(|reply_id| Request::Connected {
            connected,
            reply_id,
        })? {
            ReplyValue::Unit(result) => result,
            _ => Err(DesktopError::Unavailable),
        }
    }

    pub fn enqueue(&self, packet: &[u8]) -> Result<ReceiveOutcome, DesktopError> {
        if self.stopped.load(Ordering::Acquire) {
            return Err(DesktopError::WorkerStopped);
        }
        let Some(inline) = InlinePacket::from_slice(packet) else {
            self.halt();
            return Err(DesktopError::Unavailable);
        };
        let deadline = Instant::now() + REPLY_LIMIT;
        let reply_id = {
            let mut state = self
                .mailbox
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            loop {
                if state.is_closed() {
                    return Err(DesktopError::WorkerStopped);
                }
                if state.queue.len() >= QUEUE_CAPACITY {
                    state.prune_ended_leases();
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if state.queue.len() < QUEUE_CAPACITY
                    || (remaining.is_zero() && state.make_room_for_packet())
                {
                    let id = state.alloc_reply_id();
                    state.queue.push_back(Request::Packet {
                        packet: inline,
                        lease: None,
                        move_key: None,
                        reply_id: Some(id),
                    });
                    self.mailbox.wake_worker.notify_one();
                    break id;
                }
                if remaining.is_zero() {
                    if is_droppable_on_ingress(inline.as_slice()) {
                        return Ok(ReceiveOutcome::Ignored);
                    }
                    drop(state);
                    self.halt();
                    return Err(DesktopError::CleanupUncertain);
                }
                let (next, _) = self
                    .mailbox
                    .wake_space
                    .wait_timeout(state, remaining)
                    .unwrap_or_else(PoisonError::into_inner);
                state = next;
            }
        };
        match self.mailbox.wait_reply_until(reply_id, deadline) {
            Some(ReplyValue::Outcome(result)) => result,
            Some(_) => Err(DesktopError::Unavailable),
            None => {
                self.halt();
                Err(DesktopError::CleanupUncertain)
            }
        }
    }

    /// Applies `packet` only while `lease` has not ended, checked with the fence held as the
    /// packet is applied: a packet whose lease ended first is ignored, and the worker goes on.
    /// Pipelines without blocking on per-packet replies, coalesces rapid consecutive pointer
    /// moves within the same lease/epoch/token, and applies bounded backpressure / per-event
    /// shedding under saturation instead of fatally stopping the worker.
    pub fn enqueue_under(
        &self,
        packet: &[u8],
        lease: &Lease,
    ) -> Result<ReceiveOutcome, DesktopError> {
        if self.stopped.load(Ordering::Acquire) {
            return Err(DesktopError::WorkerStopped);
        }
        if lease.has_ended() {
            return Ok(ReceiveOutcome::Ignored);
        }
        let Some(inline) = InlinePacket::from_slice(packet) else {
            self.halt();
            return Err(DesktopError::Unavailable);
        };
        let deadline = Instant::now() + REPLY_LIMIT;
        let mut state = self
            .mailbox
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        loop {
            if state.is_closed() {
                return Err(DesktopError::WorkerStopped);
            }
            if lease.has_ended() {
                return Ok(ReceiveOutcome::Ignored);
            }
            match state.push_packet(inline, Some(lease.clone()), None) {
                PushOutcome::Queued => {
                    self.mailbox.wake_worker.notify_one();
                    return Ok(ReceiveOutcome::Applied);
                }
                PushOutcome::Closed => return Err(DesktopError::WorkerStopped),
                PushOutcome::Full => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        if state.make_room_for_packet()
                            && matches!(
                                state.push_packet(inline, Some(lease.clone()), None),
                                PushOutcome::Queued
                            )
                        {
                            self.mailbox.wake_worker.notify_one();
                            return Ok(ReceiveOutcome::Applied);
                        }
                        if is_droppable_on_ingress(inline.as_slice()) {
                            return Ok(ReceiveOutcome::Ignored);
                        }
                        drop(state);
                        self.halt();
                        return Err(DesktopError::CleanupUncertain);
                    }
                    let wait = remaining.min(LEASE_POLL_SLICE);
                    let (next, _) = self
                        .mailbox
                        .wake_space
                        .wait_timeout(state, wait)
                        .unwrap_or_else(PoisonError::into_inner);
                    state = next;
                }
            }
        }
    }

    /// Ends the current lease from the host's side, as when the Direct attempt it was granted
    /// over has ended: a release is posted for every held key and button before this returns,
    /// and a new epoch starts, so nothing stamped under the old one applies any more, whenever
    /// it arrives. The worker keeps running, and the next [`Self::take_grant`] grants under the
    /// new epoch at once. A release Windows refuses (an elevated window in front) still returns
    /// Ok: that key or button stays down on the desktop until a later lease presses and
    /// releases it, or until the worker ends, which posts its release again. On any other
    /// error the worker stops and releases what it can as it ends.
    pub fn revoke_lease(&self) -> Result<(), DesktopError> {
        if self.stopped.load(Ordering::Acquire) {
            return Err(DesktopError::WorkerStopped);
        }
        match self.call_control(|reply_id| Request::Revoke { reply_id })? {
            ReplyValue::Unit(result) => result,
            _ => Err(DesktopError::Unavailable),
        }
    }

    pub fn take_grant(&self) -> Result<Option<Grant>, DesktopError> {
        if self.stopped.load(Ordering::Acquire) {
            return Err(DesktopError::WorkerStopped);
        }
        match self.call_control(|reply_id| Request::Grant { reply_id })? {
            ReplyValue::Grant(result) => result,
            _ => Err(DesktopError::Unavailable),
        }
    }

    pub fn failure(&self) -> Option<DesktopError> {
        self.terminal
            .and_then(Result::err)
            .or_else(|| *self.failure.lock().unwrap())
            .or_else(|| {
                self.thread
                    .as_ref()
                    .and_then(|thread| thread.is_finished().then_some(DesktopError::WorkerStopped))
            })
    }

    pub fn stop(&mut self, limit: Duration) -> Result<(), DesktopError> {
        self.halt();
        if let Some(thread) = &self.thread {
            let deadline = Instant::now() + limit;
            while !thread.is_finished() {
                if Instant::now() >= deadline {
                    return Err(DesktopError::CleanupUncertain);
                }
                thread::sleep(Duration::from_millis(5));
            }
            self.terminal = Some(
                self.thread
                    .take()
                    .unwrap()
                    .join()
                    .unwrap_or(Err(DesktopError::CleanupUncertain)),
            );
        }
        self.terminal.unwrap_or(Ok(()))
    }
}

impl Drop for PublicInputWorker {
    fn drop(&mut self) {
        let _ = self.stop(Duration::from_millis(100));
    }
}

/// Input applied on the caller's own thread, with no lease and no worker: for a caller that
/// bounds the life of its input itself and lets go of it at its end, as the host's guest-link
/// desktop does (`rdx-host`'s `guest_windows`). Every event is checked against the binding
/// first, as the worker's are, so input bound to a duplication that was lost, or to a desktop
/// that no longer matches, applies nothing. Dropped, it lets go of what it holds.
pub struct BoundInput {
    binding: CaptureBinding,
    posted: Posted,
}

impl BoundInput {
    pub fn new(binding: CaptureBinding) -> Result<Self, DesktopError> {
        binding.check()?;
        Ok(Self {
            binding,
            posted: Posted::default(),
        })
    }

    /// Input bound to `binding` that follows `earlier`, bound to a duplication that was lost:
    /// `earlier` lets go of what it holds first, and the new input takes over whatever it could
    /// not let go of, keys and buttons alike, taken out of `earlier` so that it posts nothing
    /// more. After a mode change `earlier`'s identity names a rectangle the desktop no longer
    /// has, and Windows' call refuses every up through it; through the new identity this input
    /// lets go at once of each one whose up the guest already sent (an up has no position), and
    /// its own release lets go of the rest. A key or button taken over that the guest still
    /// holds is not pressed again: it is still down in Windows, and the guest's own up of it
    /// lets it go. When `binding` does not check, nothing is taken over and `earlier` keeps what
    /// it holds, so that the caller can still route its let-go to it.
    pub fn succeed(
        earlier: &mut BoundInput,
        binding: CaptureBinding,
    ) -> Result<Self, DesktopError> {
        // What this release could not let go of, and an uncertain post, stay with whichever
        // input holds them next, whose own release reports them: nothing of its result is lost.
        let _ = earlier.release();
        let mut input = Self::new(binding)?;
        input.posted.take_over(&mut earlier.posted);
        input.posted.let_go_owed(&input.binding.identity);
        Ok(input)
    }

    /// Applies `action` to the output the binding names: a point's 0..=65535 spans it. While
    /// the binding does not check, as capture makes its duplication again (a mode change, the
    /// lock screen, a UAC prompt), the up of a key this input holds is still tried, with no
    /// check of the binding ([`Self::let_go_key`]), as [`Self::pointer`] tries the ups of the
    /// buttons a message drops, and Invalidated is returned; anything else applies nothing.
    pub fn apply(&mut self, action: Action) -> Result<(), DesktopError> {
        if let Action::Key {
            key,
            transition: KeyTransition::Up,
        } = action
        {
            if self.binding.check().is_err() {
                // Its own outcome is the held set, which the rebind and the release read.
                let _ = self.let_go_key(key);
                return Err(DesktopError::Invalidated);
            }
        }
        self.posted.apply(&self.binding, action)
    }

    /// Lets go of `key` if this input holds it, with no check of the binding, as
    /// [`Self::let_go_dropped`] lets go of a button: for a caller whose capture is making its
    /// duplication again. Windows' own call still checks the identity; an up it refuses stays
    /// held, and the input of the next duplication lets go of it ([`Self::succeed`]).
    /// CleanupUncertain while it stays held.
    pub fn let_go_key(&mut self, key: PhysicalKey) -> Result<(), DesktopError> {
        self.posted.let_go_key(&self.binding.identity, key)
    }

    /// An absolute pointer and the buttons held after it (a guest's tag 17, or its tag 2 with
    /// the primary alone): the pointer moves to `point`, whose 0..=65535 spans the output as
    /// [`Self::apply`]'s do, then the buttons that changed go where it is, every release before
    /// any press. While the binding does not check, only the releases of the held buttons that
    /// `buttons` drops are posted, and Invalidated is returned. While a button is held and the
    /// app in front hides or clips the cursor, it moves by the step from the guest's last point
    /// as small relative moves instead, never to `point` itself (issue #785).
    pub fn pointer(
        &mut self,
        point: Point,
        buttons: &BTreeSet<Button>,
    ) -> Result<(), DesktopError> {
        self.posted
            .motion(&self.binding, Motion::To(point), buttons)
    }

    /// Relative movement in the guest's counts and the buttons held after it (a guest's tag
    /// 18): the pointer moves by `dx`, `dy` as a mouse of the host's would, kept on the output,
    /// then the buttons that changed go where it is. A movement of nothing moves nothing. While
    /// the binding does not check, as [`Self::pointer`]. Counts go as relative moves of at most
    /// 7 counts each in one call so Windows "Enhance pointer precision" never magnifies large
    /// deltas (issue #785).
    pub fn motion(
        &mut self,
        dx: i32,
        dy: i32,
        buttons: &BTreeSet<Button>,
    ) -> Result<(), DesktopError> {
        self.posted
            .motion(&self.binding, Motion::By { dx, dy }, buttons)
    }

    /// One wheel step where the pointer is now, with no move (a guest's tag 19), in the wire's
    /// pixels as [`Action::Wheel`] carries them. Nothing is posted while the binding does not
    /// check.
    pub fn wheel_at_cursor(&mut self, horizontal: i16, vertical: i16) -> Result<(), DesktopError> {
        self.posted
            .wheel_at_cursor(&self.binding, horizontal, vertical)
    }

    /// Lets go of the held buttons that `buttons` does not hold, with no check of the binding,
    /// as [`Self::release`] lets go: for a caller whose capture is making its duplication
    /// again. Windows' own call still checks the identity, so an up reaches Windows only while
    /// the desktop still matches it (a duplication lost with the desktop unchanged); after a
    /// mode change, at the lock screen or under a UAC prompt it is refused, and the input of
    /// the next duplication takes over what stays held ([`Self::succeed`]). CleanupUncertain
    /// while any of them stays held.
    pub fn let_go_dropped(&mut self, buttons: &BTreeSet<Button>) -> Result<(), DesktopError> {
        self.posted.let_go_dropped(&self.binding.identity, buttons)
    }

    /// Lets go of every key and button this input holds down.
    pub fn release(&mut self) -> Result<(), DesktopError> {
        self.posted.release(&self.binding)
    }

    /// What this input did with what it was handed, by kind.
    pub fn input_tally(&self) -> InputTally {
        self.posted.tally.snapshot()
    }

    /// How many input events Windows refused or kept from the window in front so far: one
    /// that runs with more rights than the host.
    pub fn refused_input(&self) -> u64 {
        self.input_tally().refused_total()
    }
}

impl Drop for BoundInput {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

fn run(
    binding: CaptureBinding,
    epoch: SessionEpoch,
    mailbox: Arc<Mailbox>,
    stopped: Arc<AtomicBool>,
    failure: Arc<Mutex<Option<DesktopError>>>,
    posted: Posted,
) -> Result<(), DesktopError> {
    let origin = Instant::now();
    let posted = Rc::new(RefCell::new(posted));
    let deadline = Rc::new(RefCell::new(None::<Instant>));
    let sink = Sink {
        binding: binding.clone(),
        posted: Rc::clone(&posted),
        deadline: Rc::clone(&deadline),
        origin,
        stopped: Arc::clone(&stopped),
    };
    let mut controller = Controller::new(epoch, sink);
    let mut connected = false;
    let mut error = None;
    loop {
        if stopped.load(Ordering::Acquire) {
            break;
        }
        if let Err(value) = binding.check() {
            error = Some(value);
            break;
        }
        let remaining = deadline
            .borrow()
            .map_or(Duration::from_millis(100), |value| {
                value
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(100))
            });
        if remaining.is_zero() {
            // An expired lease releases what it held and ends its epoch; the worker goes on,
            // so a later lease can be granted.
            if let Err(value) = controller
                .revoke_lease(Instant::now().duration_since(origin))
                .map_err(control_error)
            {
                error = Some(value);
                break;
            }
            continue;
        }
        let request = {
            let mut state = mailbox.state.lock().unwrap_or_else(PoisonError::into_inner);
            let wait_deadline = Instant::now() + remaining;
            loop {
                if state.stopped {
                    break None;
                }
                if let Some(req) = state.queue.pop_front() {
                    mailbox.wake_space.notify_one();
                    break Some(req);
                }
                let left = wait_deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break None;
                }
                let (next, _) = mailbox
                    .wake_worker
                    .wait_timeout(state, left)
                    .unwrap_or_else(PoisonError::into_inner);
                state = next;
            }
        };
        let Some(request) = request else {
            continue;
        };
        let now = Instant::now().duration_since(origin);
        match request {
            Request::Revoke { reply_id } => {
                let result = if stopped.load(Ordering::Acquire) {
                    Err(DesktopError::WorkerStopped)
                } else {
                    controller.revoke_lease(now).map_err(control_error)
                };
                let fatal = result.err();
                mailbox.send_reply(reply_id, ReplyValue::Unit(result));
                if let Some(value) = fatal {
                    error = Some(value);
                    break;
                }
            }
            Request::Connected {
                connected: value,
                reply_id,
            } => {
                let result = if value && !connected && !stopped.load(Ordering::Acquire) {
                    connected = true;
                    Ok(())
                } else if !value {
                    mailbox.request_stop(&stopped);
                    Ok(())
                } else {
                    Err(DesktopError::WorkerStopped)
                };
                mailbox.send_reply(reply_id, ReplyValue::Unit(result));
            }
            Request::Packet {
                packet,
                lease,
                reply_id,
                ..
            } => {
                let result = if connected && !stopped.load(Ordering::Acquire) {
                    let mut receive = || {
                        controller
                            .receive(packet.as_slice(), now)
                            .map_err(control_error)
                    };
                    match &lease {
                        None => receive(),
                        Some(lease) => lease.admit(receive).unwrap_or(Ok(ReceiveOutcome::Ignored)),
                    }
                } else {
                    Err(DesktopError::WorkerStopped)
                };
                let fatal = result.err();
                if let Some(id) = reply_id {
                    mailbox.send_reply(id, ReplyValue::Outcome(result));
                }
                if let Some(value) = fatal {
                    error = Some(value);
                    break;
                }
            }
            Request::Grant { reply_id } => {
                let result = if connected && !stopped.load(Ordering::Acquire) {
                    controller.tick(now).map_err(control_error)
                } else {
                    Err(DesktopError::WorkerStopped)
                };
                let fatal = result.err();
                mailbox.send_reply(reply_id, ReplyValue::Grant(result));
                if let Some(value) = fatal {
                    error = Some(value);
                    break;
                }
            }
        }
    }
    if let Some(error) = error {
        *failure.lock().unwrap() = Some(error);
    }
    mailbox.mark_done(&stopped);
    let _ = controller.close();
    let cleanup = posted.borrow_mut().release(&binding);
    cleanup
}

fn control_error(error: ControlError<DesktopError>) -> DesktopError {
    match error {
        ControlError::Sink(error) => error,
        _ => DesktopError::Unavailable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn invalid_binding() -> CaptureBinding {
        CaptureBinding {
            identity: PublicIdentity::default(),
            alive: Weak::new(),
        }
    }

    #[test]
    fn expired_action_is_rejected_before_native_post() {
        let origin = Instant::now() - Duration::from_secs(2);
        let mut sink = Sink {
            binding: invalid_binding(),
            posted: Rc::new(RefCell::new(Posted::default())),
            deadline: Rc::new(RefCell::new(None)),
            origin,
            stopped: Arc::new(AtomicBool::new(false)),
        };
        assert_eq!(
            sink.emit_before(Action::Move(Point { x: 0, y: 0 }), Duration::from_secs(1)),
            Err(DesktopError::WorkerStopped)
        );
    }

    #[test]
    fn ambiguous_accepted_post_cannot_report_clean_release() {
        let mut posted = Posted {
            uncertain: true,
            ..Posted::default()
        };
        assert_eq!(
            posted.release(&invalid_binding()),
            Err(DesktopError::CleanupUncertain)
        );
        assert_eq!(Posted::default().release(&invalid_binding()), Ok(()));
    }

    #[test]
    fn unmapped_key_is_skipped_without_ending_input() {
        let pause = PhysicalKey::new(0x48).unwrap();
        let mut posted = Posted::default();
        for transition in [KeyTransition::Down, KeyTransition::Up] {
            assert_eq!(
                posted.apply(
                    &invalid_binding(),
                    Action::Key {
                        key: pause,
                        transition
                    }
                ),
                Ok(())
            );
        }
        assert!(posted.keys.is_empty());
        assert!(posted.skipped.contains(&0x48));
        assert_eq!(posted.release(&invalid_binding()), Ok(()));
    }

    #[test]
    fn refused_input_is_skipped_without_ending_input() {
        let mut posted = Posted::default();
        let tally = Arc::clone(&posted.tally);
        assert_eq!(posted.result(Kind::Key, REFUSED, false), Ok(()));
        assert_eq!(posted.result(Kind::Button, REFUSED, true), Ok(()));
        assert_eq!(
            tally.snapshot().refused_total(),
            2,
            "each refusal counts, under its own kind"
        );
        assert_eq!(tally.snapshot().key.refused, 1);
        assert_eq!(tally.snapshot().button.refused, 1);
        assert_eq!(
            tally.snapshot().key.sent,
            1,
            "a refused key event was sent too"
        );
        assert_eq!(
            tally.snapshot().button.sent,
            1,
            "a refused button event was sent too"
        );
        assert!(!posted.uncertain);
        assert_eq!(posted.result(Kind::Key, 1, false), Ok(()));
        assert_eq!(tally.snapshot().key.sent, 2);
        assert_eq!(
            posted.result(Kind::Key, 0, false),
            Err(DesktopError::Unavailable)
        );
        assert_eq!(
            tally.snapshot().key.sent,
            2,
            "an event not sent is not counted"
        );
        assert_eq!(posted.release(&invalid_binding()), Ok(()));
    }

    /// The host posts a release itself when a lease ends; it was not input the viewer sent, so
    /// it must not appear in `received`, while the viewer's own action still does.
    #[test]
    fn a_host_release_is_not_counted_as_received_input() {
        let posted = Rc::new(RefCell::new(Posted::default()));
        let mut sink = Sink {
            binding: invalid_binding(),
            posted: Rc::clone(&posted),
            deadline: Rc::new(RefCell::new(None)),
            origin: Instant::now(),
            stopped: Arc::new(AtomicBool::new(false)),
        };
        let pause = PhysicalKey::new(0x48).unwrap();
        let release = Action::Key {
            key: pause,
            transition: KeyTransition::Up,
        };

        assert_eq!(sink.released(release), Ok(()));
        assert_eq!(
            posted.borrow().tally.snapshot().key.received,
            0,
            "the host's own release was not received from the viewer"
        );

        assert_eq!(sink.emit(release), Ok(()));
        assert_eq!(
            posted.borrow().tally.snapshot().key.received,
            1,
            "the viewer's action still counts as received"
        );
    }

    /// Unit 6 review: a packet handed on under a lease that ended since is never applied,
    /// whenever the worker comes to it; one of the lease that follows is.
    #[test]
    fn a_lease_that_ended_admits_nothing_more() {
        let fence = LeaseFence::default();
        let lease = fence.lease(fence.ends());
        assert!(!lease.has_ended());
        assert_eq!(lease.admit(|| 1), Some(1));
        fence.end();
        assert!(lease.has_ended());
        assert_eq!(lease.admit(|| 2), None);
        let next = fence.lease(fence.ends());
        assert_eq!(next.admit(|| 3), Some(3));
    }

    /// The display-switch design, section 5, "Windows": a point of the picture of an output
    /// left of and above the primary lands on that output, over its own rectangle, never over
    /// the primary's.
    #[test]
    fn a_point_lands_on_the_output_shown_also_at_a_negative_origin() {
        let left = PublicIdentity {
            left: -1920,
            top: -200,
            right: 0,
            bottom: 880,
            ..PublicIdentity::default()
        };
        let at = |x, y| output_pixel(&left, Point { x, y });
        assert_eq!(at(0, 0), Some((-1920, -200)));
        assert_eq!(at(u16::MAX, u16::MAX), Some((-1, 879)));
        assert_eq!(at(32768, 32768), Some((-961, 339)));
        let empty = PublicIdentity {
            left: 10,
            right: 10,
            bottom: 10,
            ..PublicIdentity::default()
        };
        assert_eq!(output_pixel(&empty, Point { x: 0, y: 0 }), None);
    }

    #[test]
    fn invalid_binding_never_starts_worker() {
        let epoch = SessionEpoch::new(1).unwrap();
        assert!(matches!(
            PublicInputWorker::start(invalid_binding(), epoch),
            Err(DesktopError::Invalidated)
        ));
    }

    /// Input with no lease applies nothing to a desktop its binding no longer names.
    #[test]
    fn bound_input_refuses_an_invalid_binding() {
        assert!(matches!(
            BoundInput::new(invalid_binding()),
            Err(DesktopError::Invalidated)
        ));
    }

    /// Input whose binding no longer checks, as while capture remakes its duplication, holding
    /// `buttons`.
    fn unbound_input(buttons: &[Button]) -> BoundInput {
        BoundInput {
            binding: invalid_binding(),
            posted: Posted {
                buttons: buttons.iter().copied().collect(),
                ..Posted::default()
            },
        }
    }

    /// The pointer-lock scope, §2.7: while the binding does not check, a guest's pointer,
    /// movement or wheel step posts no move, press or wheel step and counts none, and a
    /// message only attempts the ups of the held buttons it drops (here the identity names no
    /// output, so Windows' own call posts nothing and the button stays held for the next
    /// let-go).
    #[test]
    fn unbound_input_moves_and_presses_nothing_and_only_lets_go_of_what_was_dropped() {
        let mut input = unbound_input(&[]);
        let pressed = BTreeSet::from([Button::Primary]);
        let point = Point { x: 0, y: 0 };
        assert_eq!(
            input.pointer(point, &pressed),
            Err(DesktopError::Invalidated)
        );
        assert_eq!(input.motion(5, 5, &pressed), Err(DesktopError::Invalidated));
        assert_eq!(
            input.wheel_at_cursor(0, 120),
            Err(DesktopError::Invalidated)
        );
        let tally = input.input_tally();
        assert_eq!(
            (
                tally.moves.received,
                tally.button.received,
                tally.wheel.received
            ),
            (0, 0, 0)
        );
        assert_eq!(tally.moves.sent + tally.button.sent + tally.wheel.sent, 0);
        assert!(input.posted.buttons.is_empty(), "nothing was pressed");

        let mut input = unbound_input(&[Button::Secondary, Button::Middle]);
        assert_eq!(
            input.motion(5, 5, &BTreeSet::from([Button::Middle])),
            Err(DesktopError::Invalidated)
        );
        let tally = input.input_tally();
        assert_eq!(
            (tally.moves.received, tally.button.received),
            (0, 1),
            "only the secondary's up was attempted"
        );
        assert_eq!(
            input.posted.buttons,
            BTreeSet::from([Button::Secondary, Button::Middle])
        );
    }

    /// A let-go never says it was clean while a button stayed down: with the identity stale,
    /// both ups are attempted, Windows' call refuses them, and both stay held for the next one.
    #[test]
    fn letting_go_of_dropped_buttons_is_uncertain_while_any_stays_held() {
        let mut input = unbound_input(&[Button::Secondary, Button::Middle]);
        assert_eq!(
            input.let_go_dropped(&BTreeSet::new()),
            Err(DesktopError::CleanupUncertain)
        );
        assert_eq!(input.input_tally().button.received, 2, "both ups attempted");
        assert_eq!(
            input.posted.buttons,
            BTreeSet::from([Button::Secondary, Button::Middle])
        );
        assert_eq!(
            unbound_input(&[Button::Middle]).let_go_dropped(&BTreeSet::from([Button::Middle])),
            Ok(()),
            "a button the guest still holds is not let go"
        );
    }

    /// Review of U3, item 1: after a mode change the earlier input's identity no longer
    /// matches and Windows refuses its ups, so what it still holds goes to the input of the next
    /// duplication, which lets go of it through its own identity. A new input that cannot be
    /// made takes nothing, and the earlier one keeps all of it for a later let-go. Whether the
    /// up then reaches Windows under the new identity only the proof on a desktop shows.
    #[test]
    fn the_next_input_takes_over_what_the_earlier_one_could_not_let_go_of() {
        let key = PhysicalKey::new(0x04).unwrap();
        let mut earlier = unbound_input(&[Button::Secondary]);
        earlier.posted.keys.insert(key);
        earlier.posted.uncertain = true;

        assert!(matches!(
            BoundInput::succeed(&mut earlier, invalid_binding()),
            Err(DesktopError::Invalidated)
        ));
        assert_eq!(earlier.posted.buttons, BTreeSet::from([Button::Secondary]));
        assert!(earlier.posted.keys.contains(&key) && earlier.posted.uncertain);

        let mut next = unbound_input(&[]);
        next.posted.take_over(&mut earlier.posted);
        assert!(earlier.posted.buttons.is_empty() && earlier.posted.keys.is_empty());
        assert_eq!(
            earlier.release(),
            Ok(()),
            "the earlier input posts nothing more"
        );
        assert_eq!(next.posted.buttons, BTreeSet::from([Button::Secondary]));
        assert!(next.posted.keys.contains(&key));
        assert_eq!(
            next.let_go_dropped(&BTreeSet::new()),
            Err(DesktopError::CleanupUncertain)
        );
        assert_eq!(
            next.input_tally().button.received,
            1,
            "its up was attempted"
        );
        assert_eq!(
            next.release(),
            Err(DesktopError::CleanupUncertain),
            "an uncertain post is still reported"
        );
    }

    /// While capture makes its duplication again (a mode change, the lock screen, a UAC prompt)
    /// the binding no longer checks, and an up refused then would leave the key down in Windows
    /// until the session's end. So the up of a key the input holds is handed to Windows' own
    /// call, which still checks the output itself (here it names no output, so nothing is
    /// posted and the key stays held, its up owed); anything else applies nothing.
    #[test]
    fn bound_input_lets_go_of_a_held_key_once_its_binding_no_longer_checks() {
        let held = PhysicalKey::new(0x04).unwrap();
        let mut input = unbound_input(&[]);
        input.posted.keys.insert(held);
        let other = PhysicalKey::new(0x05).unwrap();
        let point = Point { x: 0, y: 0 };
        for refused in [
            Action::Key {
                key: other,
                transition: KeyTransition::Down,
            },
            Action::Key {
                key: other,
                transition: KeyTransition::Up,
            },
            Action::Move(point),
        ] {
            assert_eq!(input.apply(refused), Err(DesktopError::Invalidated));
        }
        assert_eq!(input.input_tally().key.received, 0);

        let up = Action::Key {
            key: held,
            transition: KeyTransition::Up,
        };
        assert_eq!(input.apply(up), Err(DesktopError::Invalidated));
        let tally = input.input_tally();
        assert_eq!(
            (tally.key.received, tally.moves.received),
            (1, 0),
            "the up reached Windows' call, and no pointer moved"
        );
        assert!(input.posted.keys.contains(&held) && input.posted.owed_keys.contains(&held));
        assert_eq!(
            input.let_go_key(held),
            Err(DesktopError::CleanupUncertain),
            "an up Windows refused is not said to be let go"
        );
    }

    /// What the guest let go of while the binding was stale, a key or a button, and Windows did
    /// not take, is owed, and goes with what the input holds to the input of the next
    /// duplication, which lets go of it at once ([`BoundInput::succeed`]); what the guest still
    /// holds is held and not owed, so it is not let go under the guest. Whether that let-go
    /// reaches Windows only a desktop shows: the identity here names no output.
    #[test]
    fn what_the_guest_let_go_of_meanwhile_is_owed_to_the_next_input() {
        let (let_go, still) = (
            PhysicalKey::new(0x04).unwrap(),
            PhysicalKey::new(0x05).unwrap(),
        );
        let mut earlier = unbound_input(&[Button::Secondary, Button::Middle]);
        earlier.posted.keys.extend([let_go, still]);
        let _ = earlier.let_go_key(let_go);
        let _ = earlier.let_go_dropped(&BTreeSet::from([Button::Middle]));
        let mut next = unbound_input(&[]);
        next.posted.take_over(&mut earlier.posted);
        assert!(earlier.posted.owed_keys.is_empty() && earlier.posted.owed_buttons.is_empty());
        assert_eq!(next.posted.keys, BTreeSet::from([let_go, still]));
        assert_eq!(next.posted.owed_keys, BTreeSet::from([let_go]));
        assert_eq!(
            next.posted.owed_buttons,
            BTreeSet::from([Button::Secondary]),
            "the middle, still held by the guest, is not owed"
        );
    }

    /// A button the guest holds again in a later message (no edge is posted for a held button)
    /// is owed no more, so the rebind does not let go of it under the guest; one it does not
    /// hold again stays owed.
    #[test]
    fn a_button_the_guest_holds_again_is_owed_no_more() {
        let mut earlier = unbound_input(&[Button::Secondary, Button::Middle]);
        let _ = earlier.let_go_dropped(&BTreeSet::new());
        assert_eq!(
            earlier.posted.owed_buttons,
            BTreeSet::from([Button::Secondary, Button::Middle])
        );
        let _ = earlier.motion(0, 0, &BTreeSet::from([Button::Secondary]));
        let mut next = unbound_input(&[]);
        next.posted.take_over(&mut earlier.posted);
        assert_eq!(
            next.posted.owed_buttons,
            BTreeSet::from([Button::Middle]),
            "the secondary, held again, is not owed; the middle stays owed"
        );
    }

    #[test]
    fn a_stale_identity_never_reports_input_ready() {
        let identity = PublicDesktopIdentity {
            identity: PublicIdentity::default(),
        };
        assert!(!identity.input_ready());
    }

    #[test]
    fn expired_binding_cannot_create_public_desktop_identity() {
        assert!(matches!(
            invalid_binding().public_desktop_identity(),
            Err(DesktopError::Invalidated)
        ));
    }

    fn rdxi_packet(epoch: u64, token: u64, seq: u64, kind: u8, body: &[u8]) -> InlinePacket {
        let mut raw = Vec::with_capacity(30 + body.len());
        raw.extend_from_slice(b"RDXI");
        raw.push(1);
        raw.push(kind);
        raw.extend_from_slice(&epoch.to_be_bytes());
        raw.extend_from_slice(&token.to_be_bytes());
        raw.extend_from_slice(&seq.to_be_bytes());
        raw.extend_from_slice(body);
        InlinePacket::from_slice(&raw).unwrap()
    }

    fn move_packet(epoch: u64, token: u64, seq: u64, x: u16, y: u16) -> InlinePacket {
        let mut body = [0u8; 4];
        body[0..2].copy_from_slice(&x.to_be_bytes());
        body[2..4].copy_from_slice(&y.to_be_bytes());
        rdxi_packet(epoch, token, seq, 4, &body)
    }

    #[test]
    fn mailbox_coalesces_consecutive_async_moves_within_same_lease_only() {
        let fence = LeaseFence::default();
        let lease_a = fence.lease(0);
        let lease_b = fence.lease(1);
        let mut state = MailboxState::new();

        // Consecutive async moves on the same lease/epoch/token collapse to the newest one.
        assert_eq!(
            state.push_packet(move_packet(1, 1, 1, 10, 20), Some(lease_a.clone()), None),
            PushOutcome::Queued
        );
        assert_eq!(
            state.push_packet(move_packet(1, 1, 2, 30, 40), Some(lease_a.clone()), None),
            PushOutcome::Queued
        );
        assert_eq!(
            state.push_packet(move_packet(1, 1, 3, 50, 60), Some(lease_a.clone()), None),
            PushOutcome::Queued
        );
        assert_eq!(state.queue.len(), 1);

        // A key event does not coalesce with moves and acts as a barrier.
        let key_down = rdxi_packet(1, 1, 4, 6, &[0, 4, 1]);
        assert_eq!(
            state.push_packet(key_down, Some(lease_a.clone()), None),
            PushOutcome::Queued
        );
        assert_eq!(
            state.push_packet(move_packet(1, 1, 5, 70, 80), Some(lease_a.clone()), None),
            PushOutcome::Queued
        );
        assert_eq!(state.queue.len(), 3);

        // A move under a different lease never coalesces with the previous lease's move.
        assert_eq!(
            state.push_packet(move_packet(1, 1, 6, 90, 100), Some(lease_b), None),
            PushOutcome::Queued
        );
        assert_eq!(state.queue.len(), 4);

        // First queued move carries the coalesced (50, 60) coordinates.
        let first = match state.queue.pop_front().unwrap() {
            Request::Packet { packet, .. } => Packet::decode(packet.as_slice()).unwrap(),
            _ => unreachable!(),
        };
        assert_eq!(first.sequence(), 3);
        assert_eq!(
            first.message(),
            Message::Input(Action::Move(Point { x: 50, y: 60 }))
        );
    }

    #[test]
    fn mailbox_saturation_prunes_ended_leases_evicts_droppable_and_preserves_releases() {
        let fence = LeaseFence::default();
        let old_lease = fence.lease(fence.ends());
        let mut state = MailboxState::new();

        for seq in 1..=(QUEUE_CAPACITY as u64) {
            let key_down = rdxi_packet(1, 1, seq, 6, &[0, 4, 1]);
            assert_eq!(
                state.push_packet(key_down, Some(old_lease.clone()), None),
                PushOutcome::Queued
            );
        }
        // Full with live-lease key events reports Full without closing the mailbox.
        let key_up = rdxi_packet(1, 1, 100, 6, &[0, 4, 0]);
        assert_eq!(
            state.push_packet(key_up, Some(old_lease.clone()), None),
            PushOutcome::Full
        );
        assert!(!state.is_closed());

        // Ending the old lease lets push_packet prune stale entries to admit the next lease.
        fence.end();
        let live_lease = fence.lease(fence.ends());
        assert_eq!(
            state.push_packet(
                move_packet(1, 1, 101, 10, 20),
                Some(live_lease.clone()),
                None
            ),
            PushOutcome::Queued
        );
        assert_eq!(state.queue.len(), 1);

        // Fill remaining slots with non-droppable key events; evict_oldest_droppable drops the
        // move at index 0 while leaving every key event intact.
        for seq in 102..(102 + (QUEUE_CAPACITY as u64) - 1) {
            let key_down = rdxi_packet(1, 1, seq, 6, &[0, 4, 1]);
            assert_eq!(
                state.push_packet(key_down, Some(live_lease.clone()), None),
                PushOutcome::Queued
            );
        }
        assert_eq!(state.queue.len(), QUEUE_CAPACITY);
        assert!(state.evict_oldest_droppable());
        assert_eq!(state.queue.len(), QUEUE_CAPACITY - 1);
        assert!(
            !state.evict_oldest_droppable(),
            "key-down events must never be evicted as droppable"
        );
        // Key-up (transition 0), Release (kind 3), and Reset (kind 1) are never droppable on
        // ingress, whereas Move (4), Heartbeat (2), Key::Repeat (transition 2), and Key::Down
        // (transition 1) are.
        let key_up_pkt = rdxi_packet(1, 1, 200, 6, &[0, 4, 0]);
        let release_pkt = rdxi_packet(1, 1, 201, 3, &[]);
        let reset_pkt = rdxi_packet(1, 1, 202, 1, &[]);
        let heartbeat_pkt = rdxi_packet(1, 1, 203, 2, &[]);
        let key_repeat_pkt = rdxi_packet(1, 1, 204, 6, &[0, 4, 2]);
        let key_down_pkt = rdxi_packet(1, 1, 205, 6, &[0, 4, 1]);
        assert!(!is_droppable_on_ingress(key_up_pkt.as_slice()));
        assert!(!is_droppable_on_ingress(release_pkt.as_slice()));
        assert!(!is_droppable_on_ingress(reset_pkt.as_slice()));
        assert!(is_droppable_on_ingress(
            move_packet(1, 1, 206, 1, 2).as_slice()
        ));
        assert!(is_droppable_on_ingress(heartbeat_pkt.as_slice()));
        assert!(is_droppable_on_ingress(key_repeat_pkt.as_slice()));
        assert!(is_droppable_on_ingress(key_down_pkt.as_slice()));
    }

    #[test]
    fn mailbox_request_stop_wakes_waiting_worker_without_lost_wakeup() {
        let mailbox = Arc::new(Mailbox::new());
        let stopped = Arc::new(AtomicBool::new(false));
        let worker_mailbox = Arc::clone(&mailbox);
        let entered = Arc::new(std::sync::Barrier::new(2));
        let worker_entered = Arc::clone(&entered);

        let handle = thread::spawn(move || {
            let mut state = worker_mailbox
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            worker_entered.wait();
            let started = Instant::now();
            while !state.stopped {
                let (next, _) = worker_mailbox
                    .wake_worker
                    .wait_timeout(state, Duration::from_secs(1))
                    .unwrap_or_else(PoisonError::into_inner);
                state = next;
            }
            started.elapsed()
        });

        entered.wait();
        mailbox.request_stop(&stopped);
        let elapsed = handle.join().unwrap();
        assert!(
            elapsed < Duration::from_millis(200),
            "worker waited {elapsed:?} for stop wakeup"
        );
    }
}
