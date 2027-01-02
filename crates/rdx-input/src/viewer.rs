//! The viewer's side of RDXI: what a viewer sends, and when.
//!
//! The host's side is [`Controller`](crate::Controller), which decodes with
//! [`Packet::decode`]. The encoder lives in the same crate so that the two are tested
//! against each other, and it must give the bytes the retired Electron viewer's TypeScript
//! encoder gave, which hosts already accept.
//!
//! What the module is for, in a session with no WebRTC peer:
//! - It sends only while it holds a grant, and stamps every packet with that grant's epoch
//!   and token and the next sequence number.
//! - Pointer moves are coalesced to one packet per [`MOVE_INTERVAL`] (or per
//!   [`DM_MOVE_INTERVAL`] on the Direct media input lane): the newest position wins and a
//!   host ends a session that queues more than 32 control packets on SCTP.
//! - After the last input it sends [`TRAILING_HEARTBEATS`] heartbeats, so that a lost final
//!   packet does not stall the lane, and one every
//!   [`HEARTBEAT_INTERVAL`](crate::HEARTBEAT_INTERVAL) while it holds a lease.
//! - It remembers which keys and buttons it sent down. When the lease goes it sends nothing
//!   more, and a key-up whose key-down went out under an earlier epoch is dropped: the host
//!   released everything when it revoked that lease. A lease that merely runs out keeps its
//!   epoch, and that epoch's next grant arms it again with a Reset that continues the sequence.
//!
//! It is pure: no clock, no I/O, no platform code, so that the macOS, Windows, iOS and
//! Android shells share it. Time is an argument.

use crate::{
    Action, Button, Edge, Grant, KeyTransition, LeaseToken, Message, ParseError, PhysicalKey,
    Point, SessionEpoch, MAX_PACKET_BYTES, RDXI_PACKET_HEADER_LEN, RDXI_PROTOCOL_MAGIC,
    RDXI_PROTOCOL_VERSION,
};
use std::{
    collections::{BTreeSet, VecDeque},
    time::Duration,
};

mod clipboard_keys;
mod key_tables;
mod keyboard;
mod wheel;

pub use clipboard_keys::{clipboard_chord, ClipboardChord, PASTE_HOLD_AT_MOST, PASTE_HOLD_LIMIT};
#[cfg(test)]
use key_tables::MACOS_KEYS;
pub use key_tables::{linux_evdev_code, linux_key_usage, macos_key_usage, windows_key_usage};
pub use keyboard::{KeyboardState, ModifierSwap, Platform, ReleaseChord};
pub use wheel::{WheelAccumulator, WheelUnit};

#[cfg(test)]
mod input_tests;

/// Pointer moves leave no faster than this.
pub const MOVE_INTERVAL: Duration = Duration::from_millis(16);
/// Pointer moves of a scheduler that feeds the Direct media input lane (`dm`) leave no faster
/// than this. That lane has no head-of-line blocking, its endpoint keeps only the newest
/// move, and hosts coalesce moves and answer a full queue with backpressure instead of ending
/// the session (`docs/direct.md` sections 10.3 and 10.4), so the 16 ms spacing the SCTP lane
/// needs only delays a move here.
pub const DM_MOVE_INTERVAL: Duration = Duration::from_millis(2);
/// Heartbeats that follow the last input of a burst.
pub const TRAILING_HEARTBEATS: u8 = 3;
/// The largest wheel step either axis carries; a larger one is clamped by the sender.
pub const MAX_WHEEL_STEP: i16 = 4096;

/// One RDXI packet, ready to send.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EncodedPacket {
    bytes: [u8; MAX_PACKET_BYTES],
    len: usize,
}

impl EncodedPacket {
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

/// The packet for `message` under `grant`. `sequence` starts at 1 for each epoch, whatever
/// tokens it is granted under, and rises by one per packet. None for sequence 0 and for a wheel step outside
/// ±[`MAX_WHEEL_STEP`], neither of which a host accepts.
pub fn encode(grant: Grant, sequence: u64, message: Message) -> Option<EncodedPacket> {
    if sequence == 0 {
        return None;
    }
    let mut bytes = [0; MAX_PACKET_BYTES];
    bytes[..4].copy_from_slice(RDXI_PROTOCOL_MAGIC);
    bytes[4] = RDXI_PROTOCOL_VERSION;
    bytes[6..14].copy_from_slice(&grant.epoch.get().to_be_bytes());
    bytes[14..22].copy_from_slice(&grant.token.get().to_be_bytes());
    bytes[22..30].copy_from_slice(&sequence.to_be_bytes());
    let body = &mut bytes[RDXI_PACKET_HEADER_LEN..];
    fn put_point(body: &mut [u8], offset: usize, point: Point) {
        body[offset..offset + 2].copy_from_slice(&point.x.to_be_bytes());
        body[offset + 2..offset + 4].copy_from_slice(&point.y.to_be_bytes());
    }
    let (kind, body_len) = match message {
        Message::Reset => (1, 0),
        Message::Heartbeat => (2, 0),
        Message::Release => (3, 0),
        Message::Input(Action::Move(point)) => {
            put_point(body, 0, point);
            (4, 4)
        }
        Message::Input(Action::Button {
            button,
            edge,
            point,
        }) => {
            body[0] = match button {
                Button::Primary => 0,
                Button::Secondary => 1,
                Button::Middle => 2,
                Button::Back => 3,
                Button::Forward => 4,
            };
            body[1] = match edge {
                Edge::Up => 0,
                Edge::Down => 1,
            };
            put_point(body, 2, point);
            (5, 6)
        }
        Message::Input(Action::Key { key, transition }) => {
            body[..2].copy_from_slice(&key.usage().to_be_bytes());
            body[2] = match transition {
                KeyTransition::Up => 0,
                KeyTransition::Down => 1,
                KeyTransition::Repeat => 2,
            };
            (6, 3)
        }
        Message::Input(Action::Wheel {
            point,
            horizontal,
            vertical,
        }) => {
            let in_range = |step: i16| (-MAX_WHEEL_STEP..=MAX_WHEEL_STEP).contains(&step);
            if !in_range(horizontal) || !in_range(vertical) {
                return None;
            }
            put_point(body, 0, point);
            body[4..6].copy_from_slice(&horizontal.to_be_bytes());
            body[6..8].copy_from_slice(&vertical.to_be_bytes());
            (7, 8)
        }
    };
    bytes[5] = kind;
    Some(EncodedPacket {
        bytes,
        len: RDXI_PACKET_HEADER_LEN + body_len,
    })
}

/// The grant in a GRANT body, the inverse of [`Grant::encode`]. Anything but that exact
/// form is an error: a wrong prefix, a zero epoch or token, another lifetime.
pub fn parse_grant(bytes: &[u8; 24]) -> Result<Grant, ParseError> {
    if &bytes[..6] != b"RDXI\x01\x80" {
        return Err(ParseError::Header);
    }
    let number = |offset: usize| u64::from_be_bytes(bytes[offset..offset + 8].try_into().unwrap());
    let epoch = SessionEpoch::new(number(6)).ok_or(ParseError::Field)?;
    let token = number(14);
    let lifetime = u16::from_be_bytes([bytes[22], bytes[23]]);
    if token == 0 || u128::from(lifetime) != crate::LEASE_LIFETIME.as_millis() {
        return Err(ParseError::Field);
    }
    Ok(Grant {
        epoch,
        token: LeaseToken(token),
    })
}

/// Whether the viewer may send, and under what.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LeaseState {
    /// No grant is held: nothing is sent.
    None,
    /// A grant is held until `deadline`, in the time domain given to [`Scheduler`].
    Held { grant: Grant, deadline: Duration },
}

/// A host ends the session when a 65th key is held down, so the 65th press releases instead.
const HELD_KEY_LIMIT: usize = 64;
/// Packets made and not yet polled. A caller that never polls cannot make this grow: a full
/// queue releases the lease. Sized above `PASTE_HOLD_LIMIT + 1` so flushing a full paste-hold
/// queue together with a coalesced `pending_move` (plus same-turn caller packets before `poll`)
/// never overflows the outbox and revokes the lease.
const OUTBOX_LIMIT: usize = PASTE_HOLD_LIMIT + 3;
const _: () = assert!(OUTBOX_LIMIT >= PASTE_HOLD_LIMIT + 2);
/// A trailing heartbeat waits this long after any send. Being twice the move interval, it never
/// raises moves and heartbeats together above one packet per move interval.
const TRAILING_QUIET: Duration = MOVE_INTERVAL.saturating_mul(2);

#[derive(Clone, Copy)]
struct Received {
    grant: Grant,
    at: Duration,
}

/// Decides what the viewer sends next: input as it comes, moves coalesced, heartbeats on
/// their schedule, all under the lease it currently holds. It owns no socket and no clock:
/// the caller passes `now`, a time that never goes back.
///
/// What the caller owes it, in one place:
/// - Poll after every call that can queue a packet, [`Self::granted`] and [`Self::focus`]
///   included (they queue the Reset and the Release), and send what [`Self::poll`] gives
///   until it is None. Then wait until [`Self::next_deadline`], an instant on the same
///   clock: `Some(Duration::ZERO)` means poll now, so take the wait as
///   `deadline.saturating_sub(now)`.
/// - Call [`Self::revoked`] when an attempt ends, before any grant of the next attempt is
///   delivered: a grant delivered first arms the new epoch and `revoked` then gives that epoch
///   up, which leaves input dead until the host's epoch after it.
/// - Coalesce wheel events to about one per frame, and report a held key's auto-repeat as
///   [`KeyTransition::Repeat`], never as a new Down.
/// - Use one scheduler per session: the host's epoch only rises within a session, and a
///   scheduler ignores any grant at or below an epoch it has given up.
///
/// What it can put on a lane: at most one move per its move interval ([`MOVE_INTERVAL`], 16
/// ms, unless made by [`Self::with_move_interval`]); a heartbeat only after 32 ms (trailing)
/// or 250 ms (idle) without any send. With the default, moves and heartbeats alone are
/// therefore at most one packet per 16 ms: 26 in any 400 ms, which is what keeps an SCTP
/// host's 32-packet queue safe. [`DM_MOVE_INTERVAL`] (2 ms) is only for the Direct media
/// input lane, where a host coalesces moves and pushes back; the bound there is one move per
/// 2 ms, and the 26-in-400-ms figure and the K below hold for the default only. Every key,
/// button or wheel call can add the move that was waiting (it goes first, so that the host
/// sees the pointer where it was) and its own packet, so in any 400 ms the total is at most
/// 26 + 2K, K being that window's number of those calls. A host ends a session that queues more than 32 packets
/// at once, so K is the shell's to keep small.
pub struct Scheduler {
    /// The least time between two pointer moves.
    move_interval: Duration,
    /// Number of trailing heartbeats sent after input stops (`TRAILING_HEARTBEATS` for legacy
    /// SCTP/WebRTC; `0` on Direct UDP where the lane already retransmits reliably).
    trailing_heartbeats: u8,
    lease: LeaseState,
    /// The newest grant of the epoch in force and when it arrived, kept while the view is
    /// not focused and after a lease ran out, so that focus or the epoch's next grant can arm.
    newest: Option<Received>,
    /// Grants of this epoch or an older one are stale: the host revoked it.
    revoked_epoch: u64,
    is_focused: bool,
    clock: Duration,
    /// The last sequence number used in the epoch in force; the host counts per epoch.
    sequence: u64,
    outbox: VecDeque<EncodedPacket>,
    pending_move: Option<Point>,
    last_move_at: Option<Duration>,
    last_sent_at: Option<Duration>,
    trailing_left: u8,
    held_keys: BTreeSet<PhysicalKey>,
    /// Keys that were down when their lease ended and may still be physically down: pressed and
    /// repeated no more until released or until the view regains focus, so that a key's
    /// auto-repeat does not press it again unannounced.
    stale_keys: BTreeSet<PhysicalKey>,
    held_buttons: BTreeSet<Button>,
    /// A paste key and what arrived after it, held until the clipboard move says whether
    /// the paste key goes on. Pointer moves are not held.
    paste: Option<PasteHold>,
    /// The number the next paste hold is known by.
    next_hold: u64,
    /// Holds the scheduler ended itself, by the deadline or a full queue, not yet taken.
    dropped_holds: Vec<PasteHoldId>,
}

/// Which paste hold a release is for: a release of one that already ended does nothing, so
/// a late answer for a dropped paste cannot send the paste key of a newer one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PasteHoldId(u64);

enum HeldDuringPaste {
    Key {
        key: PhysicalKey,
        transition: KeyTransition,
    },
    Button {
        button: Button,
        edge: Edge,
        point: Point,
    },
    Wheel {
        point: Point,
        horizontal: i16,
        vertical: i16,
    },
}

struct PasteHold {
    id: PasteHoldId,
    paste: PhysicalKey,
    since: Duration,
    queued: VecDeque<HeldDuringPaste>,
}

impl Default for Scheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl Scheduler {
    /// A scheduler whose view has focus: a shell that never calls [`Self::focus`] is armed by
    /// its first grant.
    pub fn new() -> Self {
        Self {
            move_interval: MOVE_INTERVAL,
            trailing_heartbeats: TRAILING_HEARTBEATS,
            lease: LeaseState::None,
            newest: None,
            revoked_epoch: 0,
            is_focused: true,
            clock: Duration::ZERO,
            sequence: 0,
            outbox: VecDeque::new(),
            pending_move: None,
            last_move_at: None,
            last_sent_at: None,
            trailing_left: 0,
            held_keys: BTreeSet::new(),
            stale_keys: BTreeSet::new(),
            held_buttons: BTreeSet::new(),
            paste: None,
            next_hold: 0,
            dropped_holds: Vec::new(),
        }
    }

    /// A scheduler that paces pointer moves by `interval` instead of [`MOVE_INTERVAL`].
    /// On the Direct media UDP lane ([`DM_MOVE_INTERVAL`]), disables legacy SCTP trailing
    /// heartbeats since the Direct lane already retransmits unacknowledged input reliably.
    pub fn with_move_interval(interval: Duration) -> Self {
        Self {
            move_interval: interval,
            trailing_heartbeats: if interval == DM_MOVE_INTERVAL {
                0
            } else {
                TRAILING_HEARTBEATS
            },
            ..Self::new()
        }
    }

    pub fn lease(&self) -> LeaseState {
        self.lease
    }

    /// A grant arrived. A grant of a new epoch starts that epoch's sequence at 1 with a Reset
    /// (once the view has focus); a later token of the same epoch renews the deadline,
    /// [`LEASE_LIFETIME`](crate::LEASE_LIFETIME) from `now`, and continues the sequence. A
    /// grant older than one already held, or of an epoch that ended, changes nothing.
    pub fn granted(&mut self, grant: Grant, now: Duration) {
        let now = self.observe(now);
        let (epoch, token) = (grant.epoch.get(), grant.token.get());
        if epoch <= self.revoked_epoch {
            return;
        }
        if let Some(newest) = self.newest {
            let (newest_epoch, newest_token) = (newest.grant.epoch.get(), newest.grant.token.get());
            if epoch < newest_epoch || (epoch == newest_epoch && token <= newest_token) {
                return;
            }
        }
        let is_new_epoch = self
            .newest
            .is_none_or(|newest| newest.grant.epoch != grant.epoch);
        if is_new_epoch {
            self.drop_lease();
            self.sequence = 0;
        } else if let LeaseState::Held {
            grant: held,
            deadline,
        } = &mut self.lease
        {
            *held = grant;
            *deadline = now.saturating_add(crate::LEASE_LIFETIME);
        }
        self.newest = Some(Received { grant, at: now });
        self.arm();
    }

    /// The attempt ended or the session lost its path: the lease is gone, queued input is
    /// discarded and never replayed, and what was held down is forgotten. Nothing is sent: the
    /// host revokes its epoch at every attempt end, and the epoch given up here is not armed
    /// again, so only a grant of a newer epoch resumes input.
    pub fn revoked(&mut self) {
        self.end_lease();
    }

    /// A key changed. Dropped without a lease, and a key-up is dropped when its key-down did
    /// not go out under the lease now held.
    pub fn key(&mut self, key: PhysicalKey, transition: KeyTransition, now: Duration) {
        self.observe(now);
        if self.paste.is_some() {
            self.queue_during_paste(HeldDuringPaste::Key { key, transition });
            return;
        }
        self.deliver_key(key, transition);
    }

    fn deliver_key(&mut self, key: PhysicalKey, transition: KeyTransition) {
        // Releasing a key an epoch change forgot only ends its wait, lease or not.
        if transition == KeyTransition::Up && self.stale_keys.remove(&key) {
            return;
        }
        if !self.has_lease() {
            return;
        }
        if !self.is_key_wanted(key, transition) {
            return;
        }
        if transition == KeyTransition::Down && self.held_keys.len() >= HELD_KEY_LIMIT {
            self.release();
            return;
        }
        self.flush_move();
        if !self.send(Message::Input(Action::Key { key, transition })) {
            return;
        }
        match transition {
            KeyTransition::Down => {
                self.held_keys.insert(key);
            }
            KeyTransition::Up => {
                self.held_keys.remove(&key);
            }
            KeyTransition::Repeat => (),
        }
    }

    /// The pointer moved. Only the newest position is kept until a move may leave.
    pub fn pointer(&mut self, point: Point, now: Duration) {
        self.observe(now);
        if !self.has_lease() {
            return;
        }
        self.pending_move = Some(point);
        if self.is_move_due() {
            self.flush_move();
        }
    }

    /// A press of a button already down, and a release of one not down, are dropped.
    pub fn button(&mut self, button: Button, edge: Edge, point: Point, now: Duration) {
        self.observe(now);
        if self.paste.is_some() {
            self.queue_during_paste(HeldDuringPaste::Button {
                button,
                edge,
                point,
            });
            return;
        }
        self.deliver_button(button, edge, point);
    }

    fn deliver_button(&mut self, button: Button, edge: Edge, point: Point) {
        if !self.has_lease() || self.held_buttons.contains(&button) == (edge == Edge::Down) {
            return;
        }
        self.flush_move();
        if !self.send(Message::Input(Action::Button {
            button,
            edge,
            point,
        })) {
            return;
        }
        match edge {
            Edge::Down => self.held_buttons.insert(button),
            Edge::Up => self.held_buttons.remove(&button),
        };
    }

    /// Steps outside ±[`MAX_WHEEL_STEP`] are clamped. A step of zero both ways sends nothing.
    pub fn wheel(&mut self, point: Point, horizontal: i16, vertical: i16, now: Duration) {
        self.observe(now);
        let horizontal = horizontal.clamp(-MAX_WHEEL_STEP, MAX_WHEEL_STEP);
        let vertical = vertical.clamp(-MAX_WHEEL_STEP, MAX_WHEEL_STEP);
        if horizontal == 0 && vertical == 0 {
            return;
        }
        if self.paste.is_some() {
            self.queue_during_paste(HeldDuringPaste::Wheel {
                point,
                horizontal,
                vertical,
            });
            return;
        }
        self.deliver_wheel(point, horizontal, vertical);
    }

    fn deliver_wheel(&mut self, point: Point, horizontal: i16, vertical: i16) {
        if !self.has_lease() || (horizontal == 0 && vertical == 0) {
            return;
        }
        self.flush_move();
        self.send(Message::Input(Action::Wheel {
            point,
            horizontal,
            vertical,
        }));
    }

    /// The view gained or lost focus. Losing it sends a Release, so that nothing stays held
    /// on the host; gaining it arms the newest grant of the epoch in force, if it is fresh.
    pub fn focus(&mut self, is_held: bool, now: Duration) {
        self.observe(now);
        let is_regained = is_held && !self.is_focused;
        self.is_focused = is_held;
        if is_held {
            // The view saw no key events while it lacked focus, so what it thought held is moot.
            if is_regained {
                self.stale_keys.clear();
            }
            self.arm();
        } else {
            self.release();
        }
    }

    /// The next packet due at `now`, if any.
    pub fn poll(&mut self, now: Duration) -> Option<EncodedPacket> {
        self.observe(now);
        if self.outbox.is_empty() && self.has_lease() {
            self.queue_due();
        }
        self.outbox.pop_front()
    }

    /// When [`Self::poll`] next has something without new input: an instant on the caller's
    /// clock, zero (already past) when packets are already waiting. None while nothing is due.
    pub fn next_deadline(&self) -> Option<Duration> {
        if !self.outbox.is_empty() {
            return Some(Duration::ZERO);
        }
        let paste_at = self
            .paste
            .as_ref()
            .map(|hold| hold.since.saturating_add(PASTE_HOLD_AT_MOST));
        let LeaseState::Held { deadline, .. } = self.lease else {
            return paste_at;
        };
        let due = if self.pending_move.is_some() {
            self.last_move_at
                .map_or(Duration::ZERO, |at| at.saturating_add(self.move_interval))
        } else {
            let quiet = if self.trailing_left > 0 {
                TRAILING_QUIET
            } else {
                crate::HEARTBEAT_INTERVAL
            };
            self.last_sent_at
                .map_or(Duration::ZERO, |at| at.saturating_add(quiet))
        };
        Some(due.min(deadline).min(paste_at.unwrap_or(Duration::MAX)))
    }

    fn is_key_wanted(&self, key: PhysicalKey, transition: KeyTransition) -> bool {
        let is_held = self.held_keys.contains(&key);
        match transition {
            KeyTransition::Down => !is_held && !self.stale_keys.contains(&key),
            KeyTransition::Up => is_held,
            // A host ignores repeats of modifiers, and of keys it was not told were down.
            KeyTransition::Repeat => is_held && !key.is_modifier(),
        }
    }

    fn has_lease(&self) -> bool {
        matches!(self.lease, LeaseState::Held { .. })
    }

    /// Takes `now` into the clock, which never goes back, and drops a lease that has run out.
    /// Nothing is sent, and the epoch is not given up: grants ride a lane that does not resend
    /// them, so a lease can run out in an epoch the host never armed (its Reset arrived after
    /// its token ran out), and only that epoch's next grant, with a Reset, can arm it. A host
    /// that is still awaiting a Reset takes it, one that moved on ignores it, and neither ends
    /// the session.
    fn observe(&mut self, now: Duration) -> Duration {
        self.clock = self.clock.max(now);
        if let LeaseState::Held { deadline, .. } = self.lease {
            if self.clock >= deadline {
                self.drop_lease();
            }
        }
        self.expire_paste();
        self.clock
    }

    /// Starts the epoch's lease with a Reset, when the view has focus and the newest grant
    /// has not run out. Without focus the grant waits.
    fn arm(&mut self) {
        if !self.is_focused || self.has_lease() {
            return;
        }
        let Some(Received { grant, at }) = self.newest else {
            return;
        };
        let deadline = at.saturating_add(crate::LEASE_LIFETIME);
        if self.clock >= deadline {
            return;
        }
        self.lease = LeaseState::Held { grant, deadline };
        self.send(Message::Reset);
    }

    /// Gives up the lease and its epoch. Nothing is sent.
    fn end_lease(&mut self) {
        if let Some(newest) = self.newest.take() {
            self.revoked_epoch = self.revoked_epoch.max(newest.grant.epoch.get());
        }
        self.drop_lease();
    }

    fn drop_lease(&mut self) {
        self.lease = LeaseState::None;
        self.forget_input();
    }

    /// Ends the lease with a Release, which makes the host let go of every key and button.
    /// What was queued and not yet sent is dropped: the Release covers it.
    fn release(&mut self) {
        let LeaseState::Held { grant, .. } = self.lease else {
            return;
        };
        let sequence = self.sequence;
        self.end_lease();
        let release = sequence
            .checked_add(1)
            .and_then(|sequence| encode(grant, sequence, Message::Release));
        self.outbox.extend(release);
    }

    fn forget_input(&mut self) {
        self.paste = None;
        self.stale_keys.append(&mut self.held_keys);
        self.held_buttons.clear();
        self.outbox.clear();
        self.pending_move = None;
        self.last_sent_at = None;
        self.trailing_left = 0;
    }

    /// Stamps `message` with the lease and the next sequence number and queues it. False when
    /// nothing was queued.
    fn send(&mut self, message: Message) -> bool {
        let LeaseState::Held { grant, .. } = self.lease else {
            return false;
        };
        if self.outbox.len() >= OUTBOX_LIMIT {
            self.release();
            return false;
        }
        let Some(sequence) = self.sequence.checked_add(1) else {
            self.end_lease();
            return false;
        };
        let Some(packet) = encode(grant, sequence, message) else {
            return false;
        };
        self.sequence = sequence;
        self.outbox.push_back(packet);
        self.last_sent_at = Some(self.clock);
        if message != Message::Heartbeat {
            self.trailing_left = self.trailing_heartbeats;
        }
        true
    }

    fn is_move_due(&self) -> bool {
        self.last_move_at
            .is_none_or(|at| self.clock >= at.saturating_add(self.move_interval))
    }

    /// Sends the waiting move, if any. Whatever follows a move on the wire follows it in the
    /// input, so every key, button and wheel step calls this first.
    fn flush_move(&mut self) {
        let Some(point) = self.pending_move.take() else {
            return;
        };
        if self.send(Message::Input(Action::Move(point))) {
            self.last_move_at = Some(self.clock);
        }
    }

    /// Holds `paste` until [`Self::release_paste`], or until a second has passed, or until
    /// [`PASTE_HOLD_LIMIT`] messages wait behind it. Pointer moves still leave. None when no
    /// hold began: one is already held, or there is no lease, or the key would not be sent.
    pub fn begin_paste_hold(&mut self, paste: PhysicalKey, now: Duration) -> Option<PasteHoldId> {
        self.observe(now);
        if self.paste.is_some()
            || !self.has_lease()
            || !self.is_key_wanted(paste, KeyTransition::Down)
        {
            return None;
        }
        let id = PasteHoldId(self.next_hold);
        self.next_hold += 1;
        self.paste = Some(PasteHold {
            id,
            paste,
            since: self.clock,
            queued: VecDeque::from([HeldDuringPaste::Key {
                key: paste,
                transition: KeyTransition::Down,
            }]),
        });
        Some(id)
    }

    /// Ends the paste hold `hold`, if it is still held. `forward` sends the paste key;
    /// otherwise that key is dropped and what arrived after it is sent.
    pub fn release_paste(&mut self, hold: PasteHoldId, forward: bool) {
        if self.paste.as_ref().is_some_and(|held| held.id == hold) {
            self.end_paste(forward);
        }
    }

    /// The holds this scheduler dropped by itself since this was last asked, at its deadline
    /// or at a full queue, oldest first. A hold the caller released, or that a lost lease
    /// took with the rest of the input, is not among them.
    pub fn take_dropped_pastes(&mut self) -> Vec<PasteHoldId> {
        std::mem::take(&mut self.dropped_holds)
    }

    fn queue_during_paste(&mut self, held: HeldDuringPaste) {
        let full = {
            let Some(paste) = &mut self.paste else {
                return;
            };
            paste.queued.push_back(held);
            paste.queued.len() > PASTE_HOLD_LIMIT
        };
        if full {
            self.drop_paste();
        }
    }

    fn expire_paste(&mut self) {
        let expired = self
            .paste
            .as_ref()
            .is_some_and(|hold| self.clock >= hold.since.saturating_add(PASTE_HOLD_AT_MOST));
        if expired {
            self.drop_paste();
        }
    }

    fn drop_paste(&mut self) {
        if let Some(hold) = &self.paste {
            self.dropped_holds.push(hold.id);
        }
        self.end_paste(false);
    }

    fn end_paste(&mut self, forward: bool) {
        let Some(hold) = self.paste.take() else {
            return;
        };
        for item in hold.queued {
            if !forward && matches!(item, HeldDuringPaste::Key { key, .. } if key == hold.paste) {
                continue;
            }
            match item {
                HeldDuringPaste::Key { key, transition } => self.deliver_key(key, transition),
                HeldDuringPaste::Button {
                    button,
                    edge,
                    point,
                } => self.deliver_button(button, edge, point),
                HeldDuringPaste::Wheel {
                    point,
                    horizontal,
                    vertical,
                } => self.deliver_wheel(point, horizontal, vertical),
            }
        }
    }

    /// Queues what is due without new input: the waiting move at its interval's end, else a
    /// heartbeat. A waiting move holds heartbeats back; sending it renews the lease and
    /// restarts the trailing ones.
    fn queue_due(&mut self) {
        if self.pending_move.is_some() {
            if self.is_move_due() {
                self.flush_move();
            }
            return;
        }
        let Some(last) = self.last_sent_at else {
            return;
        };
        let quiet = self.clock.saturating_sub(last);
        if self.trailing_left > 0 && quiet >= TRAILING_QUIET {
            self.trailing_left -= 1;
            self.send(Message::Heartbeat);
        } else if quiet >= crate::HEARTBEAT_INTERVAL {
            self.send(Message::Heartbeat);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Controller, InputSink, Packet, ReceiveOutcome, HEARTBEAT_INTERVAL};

    fn grant() -> Grant {
        at(7, 9)
    }

    fn at(epoch: u64, token: u64) -> Grant {
        Grant {
            epoch: SessionEpoch::new(epoch).unwrap(),
            token: LeaseToken(token),
        }
    }

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    fn unhex(value: &str) -> Vec<u8> {
        (0..value.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&value[at..at + 2], 16).unwrap())
            .collect()
    }

    fn message(packet: &EncodedPacket) -> Message {
        Packet::decode(packet.as_bytes()).unwrap().message()
    }

    fn drain(scheduler: &mut Scheduler, now: Duration) -> Vec<Message> {
        std::iter::from_fn(|| scheduler.poll(now))
            .map(|packet| message(&packet))
            .collect()
    }

    /// Polls every millisecond from `from` to `to` and gives each packet with the time it left.
    fn timeline(scheduler: &mut Scheduler, from: u64, to: u64) -> Vec<(u64, Message)> {
        let mut sent = Vec::new();
        for time in from..=to {
            for packet in drain(scheduler, ms(time)) {
                sent.push((time, packet));
            }
        }
        sent
    }

    fn heartbeats(sent: &[(u64, Message)]) -> Vec<u64> {
        sent.iter()
            .filter(|(_, message)| *message == Message::Heartbeat)
            .map(|(time, _)| *time)
            .collect()
    }

    /// A scheduler holding epoch 7, token 9 from time 0, its Reset already sent.
    fn armed() -> Scheduler {
        let mut scheduler = Scheduler::new();
        scheduler.granted(grant(), ms(0));
        assert_eq!(drain(&mut scheduler, ms(0)), [Message::Reset]);
        scheduler
    }

    fn letter_a() -> PhysicalKey {
        PhysicalKey::new(4).unwrap()
    }

    fn key_message(key: PhysicalKey, transition: KeyTransition) -> Message {
        Message::Input(Action::Key { key, transition })
    }

    fn move_message(x: u16, y: u16) -> Message {
        Message::Input(Action::Move(Point { x, y }))
    }

    #[derive(Default)]
    struct Recorder {
        actions: Vec<Action>,
    }

    impl InputSink for Recorder {
        type Error = ();
        fn emit(&mut self, action: Action) -> Result<(), ()> {
            self.actions.push(action);
            Ok(())
        }
    }

    /// A viewer scheduler wired to a real host `Controller`: the host's grants go to the viewer,
    /// the viewer's packets go to the host, and every packet that arrives must be accepted.
    /// `is_up_lost` and `is_down_lost` drop what the viewer sends and what the host grants.
    struct Pair {
        host: Controller<Recorder>,
        viewer: Scheduler,
        sent: Vec<(Duration, Message)>,
        lost: Vec<EncodedPacket>,
        is_up_lost: bool,
        is_down_lost: bool,
    }

    impl Pair {
        fn new() -> Self {
            Self {
                host: Controller::new(SessionEpoch::new(5).unwrap(), Recorder::default()),
                viewer: Scheduler::new(),
                sent: Vec::new(),
                lost: Vec::new(),
                is_up_lost: false,
                is_down_lost: false,
            }
        }

        fn advance(&mut self, now: Duration) {
            if let Some(issued) = self.host.tick(now).unwrap() {
                if !self.is_down_lost {
                    let body = issued.encode();
                    self.viewer.granted(parse_grant(&body).unwrap(), now);
                }
            }
            self.deliver(now);
        }

        fn input(&mut self, now: Duration, act: impl FnOnce(&mut Scheduler, Duration)) {
            self.advance(now);
            act(&mut self.viewer, now);
            self.deliver(now);
        }

        fn deliver(&mut self, now: Duration) {
            while let Some(packet) = self.viewer.poll(now) {
                if self.is_up_lost {
                    self.lost.push(packet);
                    continue;
                }
                self.sent.push((now, message(&packet)));
                assert_eq!(
                    self.host.receive(packet.as_bytes(), now),
                    Ok(ReceiveOutcome::Applied),
                    "{:?}",
                    message(&packet)
                );
            }
        }

        fn actions(&self) -> &[Action] {
            &self.host.sink.actions
        }
    }

    #[test]
    fn the_host_decodes_what_the_viewer_encodes() {
        let point = Point { x: 513, y: 65535 };
        let key = PhysicalKey::new(0xe3).unwrap();
        for message in [
            Message::Reset,
            Message::Heartbeat,
            Message::Release,
            Message::Input(Action::Move(point)),
            Message::Input(Action::Button {
                button: Button::Middle,
                edge: Edge::Down,
                point,
            }),
            Message::Input(Action::Key {
                key,
                transition: KeyTransition::Repeat,
            }),
            Message::Input(Action::Wheel {
                point,
                horizontal: -4096,
                vertical: 4096,
            }),
        ] {
            let packet = encode(grant(), 0x0102_0304_0506_0708, message).unwrap();
            let decoded = Packet::decode(packet.as_bytes()).unwrap();
            assert_eq!(decoded.message(), message);
            assert_eq!(decoded.epoch().get(), 7);
            assert_eq!(decoded.token().get(), 9);
            assert_eq!(decoded.sequence(), 0x0102_0304_0506_0708);
        }
        assert_eq!(encode(grant(), 0, Message::Heartbeat), None);
        let too_far = Message::Input(Action::Wheel {
            point,
            horizontal: 4097,
            vertical: 0,
        });
        assert_eq!(encode(grant(), 1, too_far), None);
    }

    #[test]
    fn a_grant_body_parses_only_in_the_form_the_host_sends() {
        let sent = grant().encode();
        assert_eq!(parse_grant(&sent), Ok(grant()));
        let altered = |offset: usize, byte: u8| {
            let mut bytes = sent;
            bytes[offset] = byte;
            parse_grant(&bytes)
        };
        assert_eq!(altered(5, 0x81), Err(ParseError::Header));
        assert_eq!(altered(13, 0), Err(ParseError::Field));
        assert_eq!(altered(21, 0), Err(ParseError::Field));
        assert_eq!(altered(23, 0), Err(ParseError::Field));
    }

    #[test]
    fn encode_gives_the_bytes_the_typescript_encoder_gave_the_shared_fixture() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../../fixtures/input-wire.json")).unwrap();
        let body: [u8; 24] = unhex(fixture["grant_hex"].as_str().unwrap())
            .try_into()
            .unwrap();
        let grant = parse_grant(&body).unwrap();
        for vector in fixture["vectors"].as_array().unwrap() {
            let bytes = unhex(vector["hex"].as_str().unwrap());
            let sequence = vector["sequence"].as_str().unwrap().parse().unwrap();
            let message = message_of(&bytes);
            let encoded = encode(grant, sequence, message).unwrap();
            assert_eq!(encoded.as_bytes(), bytes.as_slice(), "{message:?}");
        }
    }

    fn message_of(bytes: &[u8]) -> Message {
        Packet::decode(bytes).unwrap().message()
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// Produced by the retired Electron viewer's `encodeInput` for the events below, with
    /// sequence 1 to 7 under the grant of the shared fixture.
    const TYPESCRIPT_SESSION: [&str; 7] = [
        "524458490101002000000000000100200000000000030000000000000001",
        "524458490106002000000000000100200000000000030000000000000002000401",
        "524458490104002000000000000100200000000000030000000000000003006400c8",
        "52445849010500200000000000010020000000000003000000000000000401018000007b",
        "524458490107002000000000000100200000000000030000000000000005006400c8fffd000c",
        "524458490106002000000000000100200000000000030000000000000006000400",
        "524458490103002000000000000100200000000000030000000000000007",
    ];

    #[test]
    fn a_session_leaves_as_the_bytes_the_typescript_encoder_gives_for_the_same_events() {
        let grant = at(9_007_199_254_740_993, 9_007_199_254_740_995);
        let a = macos_key_usage(0x00).unwrap();
        let here = Point { x: 100, y: 200 };
        let mut scheduler = Scheduler::new();
        let mut sent = Vec::new();
        let mut leave = |scheduler: &mut Scheduler, now: u64| {
            while let Some(packet) = scheduler.poll(ms(now)) {
                sent.push(hex(packet.as_bytes()));
            }
        };
        scheduler.granted(grant, ms(0));
        leave(&mut scheduler, 0);
        scheduler.key(a, KeyTransition::Down, ms(1));
        leave(&mut scheduler, 1);
        scheduler.pointer(here, ms(2));
        leave(&mut scheduler, 2);
        let there = Point { x: 32768, y: 123 };
        scheduler.button(Button::Secondary, Edge::Down, there, ms(3));
        leave(&mut scheduler, 3);
        scheduler.wheel(here, -3, 12, ms(4));
        leave(&mut scheduler, 4);
        scheduler.key(a, KeyTransition::Up, ms(5));
        leave(&mut scheduler, 5);
        scheduler.focus(false, ms(6));
        leave(&mut scheduler, 6);
        assert_eq!(sent, TYPESCRIPT_SESSION);
    }

    #[test]
    fn the_host_applies_what_the_viewer_sends_in_order_under_the_grant_it_issued() {
        let mut pair = Pair::new();
        pair.advance(ms(0));
        assert!(
            pair.host.is_armed(),
            "the host's grant armed the viewer's Reset"
        );
        let a = macos_key_usage(0x00).unwrap();
        let here = Point { x: 100, y: 200 };
        let there = Point { x: 32768, y: 123 };
        pair.input(ms(1), |viewer, now| viewer.key(a, KeyTransition::Down, now));
        pair.input(ms(2), |viewer, now| viewer.pointer(here, now));
        pair.input(ms(3), |viewer, now| {
            viewer.button(Button::Secondary, Edge::Down, there, now)
        });
        pair.input(ms(4), |viewer, now| viewer.wheel(here, -3, 12, now));
        pair.input(ms(5), |viewer, now| viewer.key(a, KeyTransition::Up, now));
        assert_eq!(
            pair.actions(),
            [
                Action::Key {
                    key: a,
                    transition: KeyTransition::Down
                },
                Action::Move(here),
                Action::Button {
                    button: Button::Secondary,
                    edge: Edge::Down,
                    point: there
                },
                Action::Wheel {
                    point: here,
                    horizontal: -3,
                    vertical: 12
                },
                Action::Key {
                    key: a,
                    transition: KeyTransition::Up
                },
            ]
        );
    }

    #[test]
    fn an_idle_viewer_keeps_its_lease_alive_on_heartbeats_alone() {
        let mut pair = Pair::new();
        for time in 0..=3000 {
            pair.advance(ms(time));
            assert!(pair.host.is_armed(), "the host revoked at {time} ms");
        }
        assert!(pair
            .sent
            .windows(2)
            .all(|sent| sent[1].0 - sent[0].0 <= HEARTBEAT_INTERVAL));
        assert!(pair.actions().is_empty());
    }

    #[test]
    fn losing_focus_releases_what_the_host_holds_and_regaining_it_joins_the_next_epoch() {
        let mut pair = Pair::new();
        let a = letter_a();
        let point = Point { x: 5, y: 6 };
        pair.advance(ms(0));
        pair.input(ms(1), |viewer, now| viewer.key(a, KeyTransition::Down, now));
        pair.input(ms(2), |viewer, now| {
            viewer.button(Button::Primary, Edge::Down, point, now)
        });
        pair.input(ms(3), |viewer, now| viewer.focus(false, now));
        assert_eq!(
            pair.actions()[2..],
            [
                Action::Key {
                    key: a,
                    transition: KeyTransition::Up
                },
                Action::Button {
                    button: Button::Primary,
                    edge: Edge::Up,
                    point
                },
            ]
        );
        assert!(!pair.host.is_armed());
        assert_eq!(pair.viewer.lease(), LeaseState::None);
        let sent = pair.sent.len();
        pair.advance(ms(300));
        assert_eq!(pair.sent.len(), sent, "an unfocused view sends nothing");
        pair.input(ms(301), |viewer, now| viewer.focus(true, now));
        assert!(
            pair.host.is_armed(),
            "the new epoch's grant was kept for this"
        );
        pair.input(ms(302), |viewer, now| {
            viewer.key(a, KeyTransition::Down, now)
        });
        assert_eq!(
            pair.actions().last(),
            Some(&Action::Key {
                key: a,
                transition: KeyTransition::Down
            })
        );
    }

    #[test]
    fn a_sixty_fifth_held_key_releases_the_lease_instead_of_ending_the_host_session() {
        let mut pair = Pair::new();
        pair.advance(ms(0));
        for usage in 4..4 + 64 {
            let key = PhysicalKey::new(usage).unwrap();
            pair.input(ms(1), |viewer, now| {
                viewer.key(key, KeyTransition::Down, now)
            });
        }
        assert!(pair.host.is_armed());
        let one_too_many = PhysicalKey::new(4 + 64).unwrap();
        pair.input(ms(1), |viewer, now| {
            viewer.key(one_too_many, KeyTransition::Down, now)
        });
        assert!(!pair.host.is_armed());
        assert_eq!(pair.viewer.lease(), LeaseState::None);
        let released = pair
            .actions()
            .iter()
            .filter(|action| {
                matches!(
                    action,
                    Action::Key {
                        transition: KeyTransition::Up,
                        ..
                    }
                )
            })
            .count();
        assert_eq!(released, 64);
        assert!(
            pair.host.tick(ms(2)).is_ok(),
            "the host session is still open"
        );
    }

    #[test]
    fn nothing_is_produced_without_a_lease() {
        let mut scheduler = Scheduler::new();
        let point = Point { x: 1, y: 2 };
        scheduler.key(letter_a(), KeyTransition::Down, ms(1));
        scheduler.pointer(point, ms(2));
        scheduler.button(Button::Primary, Edge::Down, point, ms(3));
        scheduler.wheel(point, 1, 1, ms(4));
        assert_eq!(scheduler.poll(ms(5)), None);
        assert_eq!(scheduler.next_deadline(), None);
        assert_eq!(scheduler.lease(), LeaseState::None);
    }

    #[test]
    fn an_expired_lease_goes_silent_until_a_fresh_grant_arms_again() {
        let mut scheduler = armed();
        assert_eq!(scheduler.poll(ms(1500)), None, "the lease ended at 1500 ms");
        assert_eq!(scheduler.lease(), LeaseState::None);
        scheduler.key(letter_a(), KeyTransition::Down, ms(1501));
        assert_eq!(scheduler.poll(ms(1501)), None);
        // The host may never have armed this epoch, so its next grant arms it again, with a
        // Reset that continues the sequence: the host takes it if it still awaits one and
        // ignores it if it moved on.
        scheduler.granted(at(7, 10), ms(1600));
        let packet = scheduler.poll(ms(1600)).unwrap();
        let decoded = Packet::decode(packet.as_bytes()).unwrap();
        assert_eq!(decoded.message(), Message::Reset);
        assert_eq!(decoded.sequence(), 2);
        assert_eq!(decoded.token().get(), 10);
        scheduler.granted(at(8, 1), ms(1700));
        let packet = scheduler.poll(ms(1700)).unwrap();
        let decoded = Packet::decode(packet.as_bytes()).unwrap();
        assert_eq!((decoded.message(), decoded.sequence()), (Message::Reset, 1));
    }

    #[test]
    fn input_resumes_in_an_epoch_whose_reset_arrived_after_its_grant_expired() {
        let mut pair = Pair::new();
        pair.is_up_lost = true;
        pair.advance(ms(0));
        assert_eq!(pair.lost.len(), 1, "the Reset is held up");
        pair.is_down_lost = true;
        for time in 1..=1500 {
            pair.advance(ms(time));
        }
        assert_eq!(
            pair.host.receive(pair.lost[0].as_bytes(), ms(1500)),
            Ok(ReceiveOutcome::Ignored),
            "its token ran out at the host"
        );
        pair.is_up_lost = false;
        pair.is_down_lost = false;
        pair.advance(ms(1750));
        assert!(
            pair.host.is_armed(),
            "the next grant of the same epoch arms it again"
        );
        let a = letter_a();
        pair.input(ms(1751), |viewer, now| {
            viewer.key(a, KeyTransition::Down, now)
        });
        assert_eq!(
            pair.actions(),
            [Action::Key {
                key: a,
                transition: KeyTransition::Down
            }]
        );
    }

    #[test]
    fn input_resumes_in_the_next_epoch_after_the_host_revokes_for_silence() {
        let mut pair = Pair::new();
        pair.advance(ms(0));
        pair.is_up_lost = true;
        for time in 1..1000 {
            pair.advance(ms(time));
        }
        pair.is_up_lost = false;
        pair.advance(ms(1000));
        assert!(
            pair.host.is_armed(),
            "the host's grant of its new epoch armed the viewer"
        );
        let a = letter_a();
        pair.input(ms(1001), |viewer, now| {
            viewer.key(a, KeyTransition::Down, now)
        });
        assert_eq!(pair.actions().len(), 1);
    }

    #[test]
    fn a_reset_in_an_armed_epoch_is_ignored_and_does_not_end_the_session() {
        let mut pair = Pair::new();
        pair.advance(ms(0));
        let LeaseState::Held { grant, .. } = pair.viewer.lease() else {
            panic!("armed");
        };
        let again = encode(grant, 50, Message::Reset).unwrap();
        assert_eq!(
            pair.host.receive(again.as_bytes(), ms(1)),
            Ok(ReceiveOutcome::Ignored)
        );
        assert!(pair.host.is_armed());
    }

    #[test]
    fn revoked_before_the_next_attempts_first_grant_lets_that_epoch_arm() {
        let mut pair = Pair::new();
        pair.advance(ms(0));
        pair.is_up_lost = true;
        pair.is_down_lost = true;
        for time in 1..=1100 {
            pair.advance(ms(time));
        }
        // The attempt ended: the host revoked for silence and moved to epoch 6.
        pair.viewer.revoked();
        pair.is_up_lost = false;
        pair.is_down_lost = false;
        pair.advance(ms(1250));
        assert!(pair.host.is_armed());
    }

    #[test]
    fn focus_arms_a_grant_only_while_it_is_fresh() {
        let mut stale = Scheduler::new();
        stale.focus(false, ms(0));
        stale.granted(grant(), ms(0));
        stale.focus(true, ms(1500));
        assert_eq!(stale.poll(ms(1500)), None);
        assert_eq!(stale.lease(), LeaseState::None);
        let mut fresh = Scheduler::new();
        fresh.focus(false, ms(0));
        fresh.granted(grant(), ms(0));
        fresh.focus(true, ms(1499));
        assert_eq!(drain(&mut fresh, ms(1499)), [Message::Reset]);
    }

    #[test]
    fn the_release_that_ends_an_overflowing_queue_reaches_the_host() {
        let mut pair = Pair::new();
        pair.advance(ms(0));
        for usage in 4..4 + 20 {
            let key = PhysicalKey::new(usage).unwrap();
            pair.viewer.key(key, KeyTransition::Down, ms(1));
        }
        pair.deliver(ms(1));
        assert!(!pair.host.is_armed());
        assert!(pair.actions().is_empty(), "the unsent presses were dropped");
    }

    #[test]
    fn next_deadline_is_now_with_a_queue_and_the_lease_end_when_that_comes_first() {
        let mut scheduler = armed();
        scheduler.key(letter_a(), KeyTransition::Down, ms(1));
        assert_eq!(scheduler.next_deadline(), Some(Duration::ZERO));
        drain(&mut scheduler, ms(1));
        timeline(&mut scheduler, 2, 1400);
        assert_eq!(scheduler.next_deadline(), Some(ms(1500)));
        assert_eq!(scheduler.poll(ms(1500)), None);
        assert_eq!(scheduler.next_deadline(), None);
    }

    #[test]
    fn grants_arm_once_per_epoch_and_only_newer_ones_renew() {
        let mut scheduler = armed();
        let a = letter_a();
        scheduler.granted(at(7, 8), ms(100));
        scheduler.granted(at(6, 99), ms(150));
        assert_eq!(
            scheduler.lease(),
            LeaseState::Held {
                grant: grant(),
                deadline: ms(1500)
            },
            "an older token and an older epoch change nothing"
        );
        scheduler.granted(at(7, 10), ms(200));
        assert_eq!(
            scheduler.lease(),
            LeaseState::Held {
                grant: at(7, 10),
                deadline: ms(1700)
            }
        );
        scheduler.key(a, KeyTransition::Down, ms(201));
        let packet = scheduler.poll(ms(201)).unwrap();
        let decoded = Packet::decode(packet.as_bytes()).unwrap();
        assert_eq!(decoded.token().get(), 10);
        assert_eq!(
            decoded.sequence(),
            2,
            "a new token of the same epoch continues the sequence"
        );
    }

    #[test]
    fn nothing_crosses_a_revoke_and_a_key_up_from_the_old_epoch_is_dropped() {
        let a = letter_a();
        let b = PhysicalKey::new(5).unwrap();
        let mut scheduler = armed();
        scheduler.key(a, KeyTransition::Down, ms(1));
        assert_eq!(
            drain(&mut scheduler, ms(1)),
            [key_message(a, KeyTransition::Down)]
        );
        scheduler.key(b, KeyTransition::Down, ms(2));
        scheduler.revoked();
        assert_eq!(scheduler.lease(), LeaseState::None);
        assert_eq!(
            scheduler.poll(ms(2)),
            None,
            "queued input is never replayed"
        );
        scheduler.granted(at(7, 10), ms(4));
        assert_eq!(
            scheduler.poll(ms(4)),
            None,
            "the ended attempt's epoch is dead"
        );
        scheduler.granted(at(8, 1), ms(5));
        assert_eq!(drain(&mut scheduler, ms(5)), [Message::Reset]);
        // The user still holds A: the host released it when it revoked the old lease.
        scheduler.key(a, KeyTransition::Down, ms(6));
        scheduler.key(a, KeyTransition::Repeat, ms(6));
        scheduler.key(a, KeyTransition::Up, ms(7));
        assert_eq!(scheduler.poll(ms(7)), None);
        scheduler.key(a, KeyTransition::Down, ms(8));
        assert_eq!(
            drain(&mut scheduler, ms(8)),
            [key_message(a, KeyTransition::Down)]
        );
    }

    #[test]
    fn a_key_released_while_no_lease_was_held_can_be_pressed_in_the_next_epoch() {
        let a = letter_a();
        let mut scheduler = armed();
        scheduler.key(a, KeyTransition::Down, ms(1));
        drain(&mut scheduler, ms(1));
        scheduler.revoked();
        scheduler.key(a, KeyTransition::Up, ms(2));
        scheduler.granted(at(8, 1), ms(3));
        drain(&mut scheduler, ms(3));
        scheduler.key(a, KeyTransition::Down, ms(4));
        assert_eq!(
            drain(&mut scheduler, ms(4)),
            [key_message(a, KeyTransition::Down)]
        );
    }

    #[test]
    fn a_caller_that_stops_polling_cannot_grow_the_queue() {
        let mut scheduler = armed();
        for usage in 4..4 + 20 {
            let key = PhysicalKey::new(usage).unwrap();
            scheduler.key(key, KeyTransition::Down, ms(1));
        }
        assert_eq!(drain(&mut scheduler, ms(1)), [Message::Release]);
        assert_eq!(scheduler.lease(), LeaseState::None);
    }

    #[test]
    fn moves_leave_at_most_every_16_ms_and_the_last_position_always_arrives() {
        let mut scheduler = armed();
        let mut sent = Vec::new();
        for time in 0..300 {
            if time < 100 {
                let point = Point {
                    x: time as u16,
                    y: 0,
                };
                scheduler.pointer(point, ms(time));
            }
            for packet in drain(&mut scheduler, ms(time)) {
                sent.push((time, packet));
            }
        }
        let moves: Vec<_> = sent
            .iter()
            .filter(|(_, packet)| matches!(packet, Message::Input(Action::Move(_))))
            .collect();
        assert!(moves.windows(2).all(|pair| pair[1].0 - pair[0].0 >= 16));
        assert!(
            moves.len() <= 100_usize.div_ceil(16) + 1,
            "{} moves",
            moves.len()
        );
        assert_eq!(moves.last().unwrap().1, move_message(99, 0));
        assert_eq!(moves[0].0, 0, "a move after a quiet gap is not delayed");
    }

    #[test]
    fn a_dm_lane_scheduler_sends_the_newest_move_every_2_ms_and_holds_none_longer() {
        let mut scheduler = Scheduler::with_move_interval(DM_MOVE_INTERVAL);
        scheduler.granted(grant(), ms(0));
        assert_eq!(drain(&mut scheduler, ms(0)), [Message::Reset]);
        let mut sent = Vec::new();
        for time in 1..200 {
            if time < 100 {
                scheduler.pointer(
                    Point {
                        x: time as u16,
                        y: 0,
                    },
                    ms(time),
                );
            }
            for packet in drain(&mut scheduler, ms(time)) {
                sent.push((time, packet));
            }
        }
        let moves: Vec<_> = sent
            .iter()
            .filter_map(|(time, packet)| match packet {
                Message::Input(Action::Move(point)) => Some((*time, point.x as u64)),
                _ => None,
            })
            .collect();
        assert!(moves.windows(2).all(|pair| pair[1].0 - pair[0].0 >= 2));
        assert!(moves.len() >= 49, "{} moves", moves.len());
        assert!(
            moves.iter().all(|(sent_at, x)| sent_at - x <= 2),
            "{moves:?}"
        );
        assert_eq!(moves.last().unwrap().1, 99);
        let trailing_heartbeats = sent
            .iter()
            .filter(|(time, packet)| *time > 99 && *packet == Message::Heartbeat)
            .count();
        assert_eq!(
            trailing_heartbeats, 0,
            "Direct UDP lane must not emit legacy SCTP trailing heartbeats"
        );
        // Periodic 250 ms lease heartbeat still fires on schedule after idle time.
        assert_eq!(
            drain(&mut scheduler, ms(99 + 250)),
            [Message::Heartbeat],
            "idle lease heartbeat must still run every HEARTBEAT_INTERVAL"
        );
    }

    #[test]
    fn a_button_or_key_between_two_moves_goes_after_the_move_before_it_and_before_the_move_after_it(
    ) {
        let mut scheduler = armed();
        let point = |x| Point { x, y: x };
        scheduler.pointer(point(1), ms(0));
        scheduler.pointer(point(2), ms(1));
        scheduler.pointer(point(3), ms(2));
        scheduler.button(Button::Primary, Edge::Down, point(3), ms(5));
        scheduler.pointer(point(4), ms(6));
        scheduler.key(letter_a(), KeyTransition::Down, ms(7));
        assert_eq!(
            drain(&mut scheduler, ms(7)),
            [
                move_message(1, 1),
                move_message(3, 3),
                Message::Input(Action::Button {
                    button: Button::Primary,
                    edge: Edge::Down,
                    point: point(3)
                }),
                move_message(4, 4),
                key_message(letter_a(), KeyTransition::Down),
            ],
            "only the newest waiting move is sent, and before the edge that follows it"
        );
    }

    #[test]
    fn three_heartbeats_follow_the_last_input_then_one_every_250_ms() {
        let mut scheduler = armed();
        assert_eq!(
            heartbeats(&timeline(&mut scheduler, 1, 700)),
            [32, 64, 96, 346, 596]
        );
        scheduler.key(letter_a(), KeyTransition::Down, ms(701));
        let line = timeline(&mut scheduler, 701, 900);
        assert_eq!(line[0], (701, key_message(letter_a(), KeyTransition::Down)));
        assert_eq!(
            heartbeats(&line),
            [733, 765, 797],
            "new input starts the three again"
        );
    }

    #[test]
    fn a_send_restarts_the_32_ms_quiet_period_before_a_trailing_heartbeat() {
        let mut scheduler = armed();
        assert_eq!(
            heartbeats(&timeline(&mut scheduler, 1, 19)),
            Vec::<u64>::new()
        );
        scheduler.pointer(Point { x: 1, y: 1 }, ms(20));
        assert_eq!(
            heartbeats(&timeline(&mut scheduler, 20, 130)),
            [52, 84, 116]
        );
    }

    #[test]
    fn continuous_input_sends_no_heartbeats() {
        let mut scheduler = armed();
        let mut sent = Vec::new();
        for time in (8..2000).step_by(8) {
            scheduler.pointer(
                Point {
                    x: time as u16,
                    y: 0,
                },
                ms(time),
            );
            sent.extend(timeline(&mut scheduler, time, time));
        }
        assert_eq!(heartbeats(&sent), Vec::<u64>::new());
    }

    #[test]
    fn next_deadline_is_when_poll_next_has_something() {
        let mut scheduler = armed();
        let wakes_at = |scheduler: &mut Scheduler, at: u64| {
            assert_eq!(scheduler.next_deadline(), Some(ms(at)));
            assert_eq!(scheduler.poll(ms(at) - Duration::from_nanos(1)), None);
            assert!(scheduler.poll(ms(at)).is_some());
        };
        for at in [32, 64, 96, 346] {
            wakes_at(&mut scheduler, at);
        }
        scheduler.pointer(Point { x: 1, y: 1 }, ms(400));
        drain(&mut scheduler, ms(400));
        scheduler.pointer(Point { x: 2, y: 2 }, ms(405));
        wakes_at(&mut scheduler, 416);
    }

    const HELD_DELIVERY_MS: u64 = 400;
    /// Moves and heartbeats alone in any window of `HELD_DELIVERY_MS`: one per move interval,
    /// the window's two ends included.
    const POINTER_BOUND: i64 = 26;

    /// For each window starting at a packet: (packets, key, button and wheel packets). The one
    /// Reset of the epoch is left out; it goes before any input.
    fn windows(sent: &[(u64, Message)]) -> Vec<(i64, i64)> {
        let sent: Vec<_> = sent
            .iter()
            .filter(|(_, message)| *message != Message::Reset)
            .collect();
        sent.iter()
            .map(|(first, _)| {
                let (mut total, mut edges) = (0, 0);
                for (time, message) in &sent {
                    if !(*first..=first + HELD_DELIVERY_MS).contains(time) {
                        continue;
                    }
                    total += 1;
                    if !matches!(
                        message,
                        Message::Heartbeat | Message::Input(Action::Move(_))
                    ) {
                        edges += 1;
                    }
                }
                (total, edges)
            })
            .collect()
    }

    type Schedule = Box<dyn Fn(&mut Scheduler, u64)>;

    fn drive(schedule: &dyn Fn(&mut Scheduler, u64)) -> Vec<(u64, Message)> {
        let mut scheduler = Scheduler::new();
        let mut sent = Vec::new();
        for time in 0..2000 {
            if time % 500 == 0 {
                scheduler.granted(at(1, 1 + time / 500), ms(time));
            }
            schedule(&mut scheduler, time);
            for packet in drain(&mut scheduler, ms(time)) {
                sent.push((time, packet));
            }
        }
        assert!(matches!(scheduler.lease(), LeaseState::Held { .. }));
        sent
    }

    fn move_to(scheduler: &mut Scheduler, time: u64) {
        let point = Point {
            x: (time % 65536) as u16,
            y: 7,
        };
        scheduler.pointer(point, ms(time));
    }

    fn every(period: u64, act: fn(&mut Scheduler, u64)) -> Schedule {
        Box::new(move |scheduler, time| {
            if time % period == 0 {
                act(scheduler, time);
            }
        })
    }

    #[test]
    fn moves_and_heartbeats_alone_stay_within_26_packets_in_any_400_ms() {
        let schedules: [(&str, Schedule); 6] = [
            ("1000 Hz mouse", every(1, move_to)),
            ("125 Hz mouse", every(8, move_to)),
            ("gaps of 9 ms", every(9, move_to)),
            ("gaps of 17 ms", every(17, move_to)),
            ("gaps of 33 ms", every(33, move_to)),
            ("gaps of 97 ms", every(97, move_to)),
        ];
        for (name, schedule) in &schedules {
            let sent = drive(schedule.as_ref());
            assert!(sent.len() > 10, "{name}");
            let peak = windows(&sent).iter().map(|(total, _)| *total).max();
            assert!(
                peak <= Some(POINTER_BOUND),
                "{name}: {peak:?} packets in 400 ms"
            );
        }
    }

    #[test]
    fn each_key_button_and_wheel_call_adds_at_most_two_packets_to_that_bound() {
        let wheel = |scheduler: &mut Scheduler, time: u64| {
            scheduler.wheel(Point { x: 1, y: 1 }, 0, 3, ms(time))
        };
        let schedules: [(&str, Schedule); 3] = [
            (
                "125 Hz mouse while typing",
                Box::new(|s, t| {
                    if t % 8 == 0 {
                        move_to(s, t);
                    }
                    if t % 60 == 0 {
                        s.key(letter_a(), KeyTransition::Down, ms(t));
                    }
                    if t % 60 == 30 {
                        s.key(letter_a(), KeyTransition::Up, ms(t));
                    }
                }),
            ),
            (
                "1000 Hz mouse with a 120 Hz wheel",
                Box::new(move |s, t| {
                    move_to(s, t);
                    if t % 8 == 4 {
                        wheel(s, t);
                    }
                }),
            ),
            (
                "a 60 Hz wheel alone",
                Box::new(move |s, t| {
                    if t % 17 == 0 {
                        wheel(s, t)
                    }
                }),
            ),
        ];
        for (name, schedule) in &schedules {
            let sent = drive(schedule.as_ref());
            let windows = windows(&sent);
            assert!(windows.iter().any(|(_, edges)| *edges > 0), "{name}");
            let excess = windows.iter().map(|(total, edges)| total - 2 * edges).max();
            assert!(
                excess <= Some(POINTER_BOUND),
                "{name}: {excess:?} beyond two packets per call"
            );
        }
    }

    #[test]
    fn wheel_steps_are_clamped_and_an_empty_wheel_sends_nothing() {
        let mut scheduler = armed();
        let point = Point { x: 3, y: 4 };
        scheduler.wheel(point, 9000, -9000, ms(1));
        scheduler.wheel(point, 0, 0, ms(2));
        assert_eq!(
            drain(&mut scheduler, ms(2)),
            [Message::Input(Action::Wheel {
                point,
                horizontal: MAX_WHEEL_STEP,
                vertical: -MAX_WHEEL_STEP
            })]
        );
    }

    /// The usage the host receives for a macOS virtual key code pressed on a live scheduler.
    fn usage_on_the_wire(code: u16) -> Option<u16> {
        let key = macos_key_usage(code)?;
        let mut scheduler = armed();
        scheduler.key(key, KeyTransition::Down, ms(1));
        match drain(&mut scheduler, ms(1)).as_slice() {
            [Message::Input(Action::Key { key, .. })] => Some(key.usage()),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn mac_key_codes_reach_the_host_as_the_usages_the_web_viewer_sends() {
        for (code, usage) in [
            (0x00, 0x04), // A
            (0x24, 0x28), // Return
            (0x35, 0x29), // Escape
            (0x7b, 0x50), // Left arrow
            (0x37, 0xe3), // Left Command is the host's left GUI key
            (0x36, 0xe7), // Right Command
            (0x52, 0x62), // Keypad 0
            (0x69, 0x68), // F13
            (0x0a, 0x64), // the ISO key left of Z
            (0x72, 0x49), // Help, which the web viewer sends as Insert
        ] {
            assert_eq!(usage_on_the_wire(code), Some(usage), "{code:#x}");
        }
        // Fn, mute, the JIS Yen key and a code no key has: no usage the wire carries.
        for code in [0x3f, 0x4a, 0x5d, 0xffff] {
            assert_eq!(macos_key_usage(code), None, "{code:#x}");
        }
    }

    #[test]
    fn every_key_in_the_table_is_one_the_host_accepts() {
        for (code, usage) in MACOS_KEYS {
            assert!(PhysicalKey::new(usage).is_some(), "{code:#x} -> {usage:#x}");
        }
    }

    fn is_paste(message: &Message) -> bool {
        matches!(
            message,
            Message::Input(Action::Key { key, .. }) if key.usage() == 0x19
        )
    }

    /// A scheduler holding a lease, with nothing waiting.
    fn leased() -> Scheduler {
        let mut scheduler = Scheduler::new();
        scheduler.granted(grant(), ms(0));
        let _ = drain(&mut scheduler, ms(0));
        scheduler
    }

    const PASTE: u16 = 0x19;

    fn paste_key() -> PhysicalKey {
        PhysicalKey::new(PASTE).unwrap()
    }

    /// A natural paste holds V until Forward while pointer moves still leave. The one-second
    /// deadline drops it, and so does the sixteenth message waiting behind it, which sends
    /// the sixteen; both are told as the scheduler's own drops.
    #[test]
    fn a_natural_paste_holds_v_until_forward_and_a_tick_or_a_full_queue_drops_it() {
        let mut scheduler = leased();
        let hold = scheduler.begin_paste_hold(paste_key(), ms(10)).unwrap();
        let held = drain(&mut scheduler, ms(10));
        assert!(!held.iter().any(is_paste), "v left before it was forwarded");
        scheduler.pointer(Point { x: 1, y: 2 }, ms(20));
        let moved = drain(&mut scheduler, ms(20));
        assert!(moved
            .iter()
            .any(|message| matches!(message, Message::Input(Action::Move(_)))));
        scheduler.release_paste(hold, true);
        let forwarded = drain(&mut scheduler, ms(30));
        assert!(forwarded.iter().any(is_paste));
        assert_eq!(scheduler.take_dropped_pastes(), []);

        let mut scheduler = leased();
        let hold = scheduler.begin_paste_hold(paste_key(), ms(10)).unwrap();
        let at_most = PASTE_HOLD_AT_MOST.as_millis() as u64;
        let before = drain(&mut scheduler, ms(9 + at_most));
        assert!(!before.iter().any(is_paste));
        assert_eq!(scheduler.take_dropped_pastes(), []);
        let dropped = drain(&mut scheduler, ms(10 + at_most));
        assert!(!dropped.iter().any(is_paste), "the tick forwarded v");
        assert_eq!(scheduler.take_dropped_pastes(), [hold]);

        let mut scheduler = leased();
        let hold = scheduler.begin_paste_hold(paste_key(), ms(10)).unwrap();
        let behind = |at: usize| PhysicalKey::new(4 + at as u16).unwrap();
        for at in 0..PASTE_HOLD_LIMIT - 1 {
            scheduler.key(behind(at), KeyTransition::Down, ms(20));
        }
        assert_eq!(
            drain(&mut scheduler, ms(20)),
            [],
            "fifteen behind the paste wait"
        );
        scheduler.key(behind(PASTE_HOLD_LIMIT - 1), KeyTransition::Down, ms(21));
        let sent = drain(&mut scheduler, ms(21));
        let keys: Vec<_> = sent
            .iter()
            .filter_map(|message| match message {
                Message::Input(Action::Key { key, .. }) => Some(*key),
                _ => None,
            })
            .collect();
        let expected: Vec<_> = (0..PASTE_HOLD_LIMIT).map(behind).collect();
        assert_eq!(
            keys, expected,
            "the sixteenth behind the paste drops it and sends the rest"
        );
        assert_eq!(scheduler.take_dropped_pastes(), [hold]);
    }

    /// Flushing a full paste-hold queue (whether forwarded on `release_paste` or dropped on the
    /// 16th item behind paste) while a coalesced `pending_move` is also waiting must not
    /// overflow `OUTBOX_LIMIT` and revoke the input lease.
    #[test]
    fn flushing_a_full_paste_hold_with_a_pending_move_keeps_the_lease() {
        let behind = |at: usize| PhysicalKey::new(4 + at as u16).unwrap();

        // Path 1: `release_paste(hold, true)` with 15 keys behind V (16 held items) + pending move.
        let mut scheduler = leased();
        scheduler.pointer(Point { x: 1, y: 1 }, ms(10));
        let _ = drain(&mut scheduler, ms(10));
        let hold = scheduler.begin_paste_hold(paste_key(), ms(11)).unwrap();
        for at in 0..PASTE_HOLD_LIMIT - 1 {
            scheduler.key(behind(at), KeyTransition::Down, ms(12));
        }
        // Within MOVE_INTERVAL of ms(10), so this stays in `pending_move`.
        scheduler.pointer(Point { x: 9, y: 9 }, ms(15));
        assert_eq!(drain(&mut scheduler, ms(15)), []);
        scheduler.release_paste(hold, true);
        let sent = drain(&mut scheduler, ms(15));
        assert!(matches!(scheduler.lease(), LeaseState::Held { .. }));
        assert_eq!(sent.len(), PASTE_HOLD_LIMIT + 1);
        assert_eq!(sent[0], move_message(9, 9));
        assert!(sent.iter().any(is_paste));

        // Path 2: 16th key behind V triggers `drop_paste` (16 keys) + pending move.
        let mut scheduler = leased();
        scheduler.pointer(Point { x: 2, y: 2 }, ms(10));
        let _ = drain(&mut scheduler, ms(10));
        let hold = scheduler.begin_paste_hold(paste_key(), ms(11)).unwrap();
        for at in 0..PASTE_HOLD_LIMIT - 1 {
            scheduler.key(behind(at), KeyTransition::Down, ms(12));
        }
        scheduler.pointer(Point { x: 11, y: 12 }, ms(15));
        assert_eq!(drain(&mut scheduler, ms(15)), []);
        scheduler.key(behind(PASTE_HOLD_LIMIT - 1), KeyTransition::Down, ms(15));
        let sent = drain(&mut scheduler, ms(15));
        assert!(matches!(scheduler.lease(), LeaseState::Held { .. }));
        assert_eq!(sent.len(), PASTE_HOLD_LIMIT + 1);
        assert_eq!(sent[0], move_message(11, 12));
        assert!(!sent.iter().any(is_paste));
        assert_eq!(scheduler.take_dropped_pastes(), [hold]);
    }

    /// The answer for a paste the deadline already dropped arrives while a newer paste is
    /// held: it releases nothing, and the newer V waits for its own answer.
    #[test]
    fn a_late_release_of_a_dropped_paste_leaves_a_newer_one_held() {
        let mut scheduler = leased();
        let first = scheduler.begin_paste_hold(paste_key(), ms(10)).unwrap();
        let at_most = PASTE_HOLD_AT_MOST.as_millis() as u64;
        let _ = drain(&mut scheduler, ms(10 + at_most));
        scheduler.key(paste_key(), KeyTransition::Up, ms(20 + at_most));
        let second = scheduler
            .begin_paste_hold(paste_key(), ms(30 + at_most))
            .unwrap();
        assert_ne!(first, second);
        scheduler.release_paste(first, true);
        let late = drain(&mut scheduler, ms(40 + at_most));
        assert!(
            !late.iter().any(is_paste),
            "the stale answer sent the newer v"
        );
        scheduler.release_paste(second, true);
        let own = drain(&mut scheduler, ms(50 + at_most));
        assert!(own.iter().any(is_paste));
    }
}
