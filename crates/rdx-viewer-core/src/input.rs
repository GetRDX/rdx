//! Viewer-side input between the facade and the Direct endpoint's one lane.
//!
//! `rdx_input::viewer::Scheduler` decides what is sent under the lease it holds, and
//! `rdx_input::viewer::KeyboardState` what a physical key is on the wire: the Control and
//! Command swap, the Control that Windows reports ahead of AltGr, and the chord that gives
//! input up. This module keeps the promises the two ask of their caller, so that no shell
//! has to:
//! - wheel steps are adaptively coalesced (8 ms baseline on unpressured low-RTT links,
//!   widening smoothly with RTT and reliable input lane pressure so sustained high-rate
//!   scrolling never overflows `INPUT_WAITING`), while preserving exact total scroll delta
//!   sums and flushing ahead of keys, buttons, pointer position jumps and direction reversals.
//!   A key that is pressed while it is already down goes out as a repeat;
//! - a Control that is held back is sent before a button or a wheel step, and not before a
//!   pointer move;
//! - the release chord is a loss of focus and never a packet of the keyboard's own;
//! - what the keyboard state holds is forgotten when the view loses focus, when the lease
//!   goes and when the attempt ends.
//!
//! Keys are read whenever the shell reports them, lease or not: the chord's modifiers are
//! followed while nothing is sent, and the scheduler drops what has no lease.
//!
//! It is pure: packets leave through a callback and time is an argument.

use crate::clipboard::KeysNote;
use crate::facade::{ClipboardSyncMode, InputLease, InputState, ShortcutKeys};
use rdx_direct_media::viewer::InputLanePressure;
use rdx_input::viewer::{
    clipboard_chord, linux_key_usage, macos_key_usage, windows_key_usage, ClipboardChord,
    KeyboardState, LeaseState, ModifierSwap, PasteHoldId, Platform, ReleaseChord, Scheduler,
    DM_MOVE_INTERVAL, MAX_WHEEL_STEP,
};
use rdx_input::{Action, Button, Edge, Grant, KeyTransition, Message, PhysicalKey, Point};
use std::collections::BTreeSet;
use std::time::Duration;

/// The platform this viewer runs on, for the swap's rule and for the table a platform's key
/// codes are read by. A phone or a tablet of Apple's has a Command key on its keyboard, and
/// everything else that is no Mac and no Windows computer keeps Linux's keys.
const VIEWER: Platform = if cfg!(target_vendor = "apple") {
    Platform::Macos
} else if cfg!(target_os = "windows") {
    Platform::Windows
} else {
    Platform::Linux
};

/// In a Windows key code, the bit beside the 16 of the scan code that says the key is an
/// extended one (the `E0` prefix of raw input).
pub(crate) const WINDOWS_EXTENDED: u32 = 0x1_0000;

/// Baseline wheel coalescing interval on clean, low-RTT links (~125 Hz, matching 120 Hz
/// ProMotion displays without flooding the Direct reliable input lane at 500 Hz).
const WHEEL_INTERVAL_MIN: Duration = Duration::from_millis(8);
/// Minimum wheel coalescing interval once the active reliable window is at least half full.
const WHEEL_INTERVAL_PRESSURED_MIN: Duration = Duration::from_millis(16);
/// Minimum wheel coalescing interval while reliable items wait behind the active window.
const WHEEL_INTERVAL_WAITING_MIN: Duration = Duration::from_millis(32);
/// Standard upper bound on adaptive wheel coalescing interval.
const WHEEL_INTERVAL_MAX: Duration = Duration::from_millis(60);
/// Drain ceiling when reliable items are waiting on very high RTT (> 480 ms) links so the
/// waiting queue still drains faster than wheel events arrive.
const WHEEL_INTERVAL_BACKOFF_MAX: Duration = Duration::from_millis(200);
/// Default reliable in-flight window size when no endpoint pressure snapshot is attached yet.
const DEFAULT_OUTSTANDING_CAP: usize = 16;

/// Wheel steps not yet sent: the point where they occurred and their exact accumulated sums.
#[derive(Clone, Copy)]
struct Wheel {
    point: Point,
    horizontal: i32,
    vertical: i32,
}

pub(crate) struct InputLane {
    scheduler: Scheduler,
    keyboard: KeyboardState,
    viewer: Platform,
    /// The host's platform, once the host reported one.
    host: Option<Platform>,
    /// The person's choice for the swap. It is applied only where the swap is offered.
    is_swap_wanted: bool,
    /// The modifiers of the session's own shortcuts, the release chord's among them.
    shortcut_keys: ShortcutKeys,
    /// Keys the shell reported down and not yet up, whether or not they were sent.
    down: BTreeSet<u16>,
    /// The view holds input: the shell said it has the focus, and the release chord has not
    /// given it up since.
    is_focused: bool,
    /// The host is switching its display: nothing is sent, and the view keeps its focus.
    is_paused: bool,
    /// A lease was held when the lane was last looked at.
    was_leased: bool,
    wheel: Option<Wheel>,
    wheel_sent_at: Option<Duration>,
    pressure: InputLanePressure,
    /// How the session syncs its clipboard, as it last stood. Only `Bidirectional` holds a
    /// paste key before sending it.
    clipboard_sync_mode: ClipboardSyncMode,
    /// The session moves clipboards: it settled `clipboard` and its shell has one. Without
    /// that, nothing would answer a held paste, so none is held.
    has_clipboard: bool,
    /// Chords, a gain or a loss of focus and dropped pastes, for the session thread, oldest
    /// first.
    keys_notes: Vec<KeysNote>,
}

impl InputLane {
    pub(crate) fn new() -> Self {
        Self::of(VIEWER)
    }

    fn of(viewer: Platform) -> Self {
        Self {
            scheduler: Scheduler::with_move_interval(DM_MOVE_INTERVAL),
            keyboard: KeyboardState::new(viewer),
            viewer,
            host: None,
            is_swap_wanted: false,
            shortcut_keys: ShortcutKeys::default(),
            down: BTreeSet::new(),
            is_focused: true,
            is_paused: false,
            was_leased: false,
            wheel: None,
            wheel_sent_at: None,
            pressure: InputLanePressure::default(),
            clipboard_sync_mode: ClipboardSyncMode::Off,
            has_clipboard: false,
            keys_notes: Vec::new(),
        }
    }

    /// Updates the Direct input lane's current reliable occupancy and SRTT so wheel coalescing
    /// adapts before saturating the lane's waiting queue.
    pub(crate) fn set_pressure(&mut self, pressure: InputLanePressure) {
        self.pressure = pressure;
    }

    pub(crate) fn has_pending_wheel(&self) -> bool {
        self.wheel.is_some()
    }

    /// How the session syncs its clipboard. A paste is held only in `Bidirectional` mode on a
    /// session that moves clipboards, and only from the next chord.
    pub(crate) fn set_clipboard_sync_mode(&mut self, mode: ClipboardSyncMode) {
        self.clipboard_sync_mode = mode;
    }

    pub(crate) fn clipboard_sync_mode(&self) -> ClipboardSyncMode {
        self.clipboard_sync_mode
    }

    #[cfg(test)]
    pub(crate) fn set_clipboard_sync(&mut self, sync: bool) {
        self.set_clipboard_sync_mode(if sync {
            ClipboardSyncMode::Bidirectional
        } else {
            ClipboardSyncMode::Off
        });
    }

    /// Whether the session moves clipboards, as its session thread found at admission.
    pub(crate) fn set_has_clipboard(&mut self, has_clipboard: bool) {
        self.has_clipboard = has_clipboard;
    }

    pub(crate) fn has_clipboard(&self) -> bool {
        self.has_clipboard
    }

    /// What was noted for the session thread since this was last asked.
    pub(crate) fn take_keys_notes(&mut self) -> Vec<KeysNote> {
        std::mem::take(&mut self.keys_notes)
    }

    /// Ends the paste hold `hold`, if it is still held. `forward` sends the paste key;
    /// otherwise that key is dropped and what followed it is sent.
    pub(crate) fn release_held_paste(
        &mut self,
        hold: PasteHoldId,
        forward: bool,
        now: Duration,
        send: &mut dyn FnMut(&[u8]),
    ) {
        self.scheduler.release_paste(hold, forward);
        self.drain(now, send);
    }

    /// The host's platform, as the host reported it at admission.
    pub(crate) fn set_host(&mut self, host: Option<Platform>) {
        self.host = host;
    }

    /// The person's choice for the swap. A key that is down keeps the usage it went down as.
    pub(crate) fn set_swap(&mut self, is_wanted: bool) {
        self.is_swap_wanted = is_wanted;
    }

    /// Escape with the release chord stays a key whichever shortcut keys the session has
    /// ([`Self::set_shortcut_keys`]), so input is never given up by a chord. A phone has
    /// no local desktop to give the keyboard back to, and nothing there takes focus again.
    pub(crate) fn suppress_release_chord(&mut self) {
        self.keyboard.suppress_release_chord();
    }

    /// The modifiers the person chose for the session's shortcuts: the release chord is
    /// Escape with them. Standard keeps Control, Alt and Shift; each other choice is Escape
    /// with exactly its pair.
    pub(crate) fn set_shortcut_keys(&mut self, keys: ShortcutKeys) {
        self.shortcut_keys = keys;
        self.keyboard.set_release_chord(match keys {
            ShortcutKeys::Standard => ReleaseChord::ControlAltShift,
            ShortcutKeys::ControlAlt => ReleaseChord::ControlAlt,
            ShortcutKeys::ControlShift => ReleaseChord::ControlShift,
            ShortcutKeys::AltShift => ReleaseChord::AltShift,
        });
    }

    pub(crate) fn shortcut_keys(&self) -> ShortcutKeys {
        self.shortcut_keys
    }

    /// Whether this session offers the swap: exactly one side is a Mac.
    pub(crate) fn is_swap_offered(&self) -> bool {
        self.swap().offered()
    }

    fn swap(&self) -> ModifierSwap {
        ModifierSwap::new(self.viewer, self.host, self.is_swap_wanted)
    }

    /// Whether what is typed and clicked goes to the host, for a session that has input.
    pub(crate) fn state(&self) -> InputState {
        let is_leased = matches!(self.scheduler.lease(), LeaseState::Held { .. });
        match (self.is_focused, is_leased) {
            (false, _) => InputState::Released,
            (true, true) => InputState::Controlling,
            (true, false) => InputState::Paused,
        }
    }

    /// The grant of the lease held now, None while none is held. The scheduler takes each
    /// renewal of the epoch as the held grant, so the token rises with every renewal.
    pub(crate) fn lease(&self) -> Option<InputLease> {
        match self.scheduler.lease() {
            LeaseState::Held { grant, .. } => Some(InputLease {
                epoch: grant.epoch.get(),
                token: grant.token.get(),
            }),
            LeaseState::None => None,
        }
    }

    /// A grant of the attempt whose lane is ready.
    pub(crate) fn granted(&mut self, grant: Grant, now: Duration, send: &mut dyn FnMut(&[u8])) {
        self.scheduler.granted(grant, now);
        self.drain(now, send);
    }

    /// The attempt ended: the lease is gone and nothing made under it is sent.
    pub(crate) fn revoked(&mut self) {
        self.scheduler.revoked();
        self.clear_keyboard();
        self.was_leased = false;
        self.wheel = None;
        self.wheel_sent_at = None;
        self.pressure = InputLanePressure::default();
    }

    /// A key by its HID usage. A usage the wire does not carry is dropped.
    pub(crate) fn key(
        &mut self,
        usage: u16,
        transition: KeyTransition,
        is_alt_graph: bool,
        now: Duration,
        send: &mut dyn FnMut(&[u8]),
    ) {
        let swap = self.swap();
        self.key_through(usage, transition, is_alt_graph, swap, now, send);
    }

    /// A key by the usage it is to be on the host: the swap does not apply to it, so a
    /// Command is the host's Command whatever this viewer runs on. The person's own keys,
    /// by [`Self::key`] and [`Self::platform_key`], keep the swap they chose.
    pub(crate) fn unswapped_key(
        &mut self,
        usage: u16,
        transition: KeyTransition,
        now: Duration,
        send: &mut dyn FnMut(&[u8]),
    ) {
        let unswapped = ModifierSwap::new(self.viewer, self.host, false);
        self.key_through(usage, transition, false, unswapped, now, send);
    }

    /// A key through `swap`.
    fn key_through(
        &mut self,
        usage: u16,
        transition: KeyTransition,
        is_alt_graph: bool,
        swap: ModifierSwap,
        now: Duration,
        send: &mut dyn FnMut(&[u8]),
    ) {
        let Some(key) = PhysicalKey::new(usage) else {
            return;
        };
        let transition = match transition {
            // A platform's auto-repeat arrives as presses of a key that is down.
            KeyTransition::Down if !self.down.insert(usage) => KeyTransition::Repeat,
            KeyTransition::Up => {
                self.down.remove(&usage);
                KeyTransition::Up
            }
            other => other,
        };
        self.flush_wheel_all(now, send);
        let made = self.keyboard.key(key, transition, is_alt_graph, swap);
        let chord = (transition == KeyTransition::Down)
            .then(|| clipboard_chord(self.host, self.keyboard.held_wire(), key))
            .flatten();
        let is_held =
            self.has_clipboard && self.clipboard_sync_mode == ClipboardSyncMode::Bidirectional;
        let hold = if chord == Some(ClipboardChord::Paste) && is_held {
            self.hold_paste(made, key, now)
        } else {
            self.forward(made, now);
            None
        };
        if let Some(chord) = chord {
            self.keys_notes.push(KeysNote::Chord { chord, hold });
        }
        self.drain(now, send);
    }

    /// Holds the paste key and forwards what arrived with it in its order: what the keyboard
    /// made ahead of it (a Control a Windows viewer held back) goes out first, and only then
    /// does the hold begin, so the host has the modifier down when the paste key reaches it.
    /// Without a lease the hold does not start, and the key is forwarded as any other key
    /// would be.
    fn hold_paste(
        &mut self,
        mut made: Vec<Message>,
        paste: PhysicalKey,
        now: Duration,
    ) -> Option<PasteHoldId> {
        let Some(at) = made.iter().position(|message| is_key(message, paste)) else {
            self.forward(made, now);
            return None;
        };
        let mut after = made.split_off(at);
        self.forward(made, now);
        let hold = self.scheduler.begin_paste_hold(paste, now);
        if hold.is_some() {
            after.remove(0);
        }
        self.forward(after, now);
        hold
    }

    /// A key by this platform's own code: the macOS virtual key code, the Windows scan code
    /// with [`WINDOWS_EXTENDED`] beside it, or the Linux evdev code. A code its table does
    /// not hold is dropped.
    pub(crate) fn platform_key(
        &mut self,
        code: u32,
        transition: KeyTransition,
        is_alt_graph: bool,
        now: Duration,
        send: &mut dyn FnMut(&[u8]),
    ) {
        let key = match self.viewer {
            Platform::Macos => u16::try_from(code).ok().and_then(macos_key_usage),
            Platform::Windows => u16::try_from(code & !WINDOWS_EXTENDED)
                .ok()
                .and_then(|scan| windows_key_usage(scan, code & WINDOWS_EXTENDED != 0)),
            Platform::Linux => u16::try_from(code).ok().and_then(linux_key_usage),
        };
        if let Some(key) = key {
            self.key(key.usage(), transition, is_alt_graph, now, send);
        }
    }

    pub(crate) fn pointer(&mut self, point: Point, now: Duration, send: &mut dyn FnMut(&[u8])) {
        self.scheduler.pointer(point, now);
        self.drain(now, send);
    }

    pub(crate) fn button(
        &mut self,
        button: Button,
        is_down: bool,
        point: Point,
        now: Duration,
        send: &mut dyn FnMut(&[u8]),
    ) {
        let edge = if is_down { Edge::Down } else { Edge::Up };
        // What was scrolled before a click reaches the host before the click, and so does a
        // Control that was held back: a click proves it was a real one.
        self.flush_wheel_all(now, send);
        let held_back = self.keyboard.flush_pending();
        self.forward(held_back, now);
        self.scheduler.button(button, edge, point, now);
        self.drain(now, send);
    }

    /// Wheel steps are summed until one packet may leave: the first at once, then adaptively
    /// paced from [`WHEEL_INTERVAL_MIN`] upward under RTT or lane pressure. Sums exceeding
    /// ±[`MAX_WHEEL_STEP`] retain their exact remainder across wire chunks, and pending steps
    /// flush strictly ahead of pointer position jumps, scroll direction reversals, keys and
    /// buttons.
    pub(crate) fn wheel(
        &mut self,
        point: Point,
        horizontal: i16,
        vertical: i16,
        now: Duration,
        send: &mut dyn FnMut(&[u8]),
    ) {
        if horizontal == 0 && vertical == 0 {
            return;
        }
        // A Control that was held back is a real one, and is down before what is scrolled.
        let held_back = self.keyboard.flush_pending();
        self.forward(held_back, now);
        if let Some(waiting) = self.wheel {
            if waiting.point != point
                || reverses_direction(waiting.horizontal, horizontal)
                || reverses_direction(waiting.vertical, vertical)
            {
                self.flush_wheel_all(now, send);
            }
        }
        let mut waiting = self.wheel.unwrap_or(Wheel {
            point,
            horizontal: 0,
            vertical: 0,
        });
        waiting.horizontal = waiting.horizontal.saturating_add(i32::from(horizontal));
        waiting.vertical = waiting.vertical.saturating_add(i32::from(vertical));
        self.wheel = Some(waiting);
        self.drain(now, send);
    }

    /// Whether the view holds the keyboard focus. Without it the view sees no key change,
    /// so what it took for held is forgotten.
    pub(crate) fn focus(&mut self, is_held: bool, now: Duration, send: &mut dyn FnMut(&[u8])) {
        if !is_held {
            self.keys_notes.push(KeysNote::FocusLost);
            self.clear_keyboard();
            self.wheel = None;
        } else if !self.is_focused {
            self.keys_notes.push(KeysNote::FocusGained);
        }
        self.is_focused = is_held;
        self.scheduler.focus(is_held && !self.is_paused, now);
        self.drain(now, send);
    }

    /// While the host switches its display nothing is sent: what the person holds is
    /// released, as losing focus does, and the lease is given up. The view keeps its focus,
    /// so input is `Paused`, and the next grant after the switch is taken as after a focus.
    pub(crate) fn pause(&mut self, is_paused: bool, now: Duration, send: &mut dyn FnMut(&[u8])) {
        if self.is_paused == is_paused {
            return;
        }
        self.is_paused = is_paused;
        if is_paused {
            self.clear_keyboard();
            self.wheel = None;
        }
        self.scheduler.focus(self.is_focused && !is_paused, now);
        self.drain(now, send);
    }

    /// What is due at `now` without new input: a waiting move or wheel step, a heartbeat.
    pub(crate) fn tick(&mut self, now: Duration, send: &mut dyn FnMut(&[u8])) {
        self.drain(now, send);
    }

    /// When [`Self::tick`] next has something to send. `Some(Duration::ZERO)` means now.
    pub(crate) fn next_deadline(&self) -> Option<Duration> {
        let wheel = self.wheel.map(|_| self.wheel_due_at());
        match (self.scheduler.next_deadline(), wheel) {
            (Some(scheduler), Some(wheel)) => Some(scheduler.min(wheel)),
            (scheduler, wheel) => scheduler.or(wheel),
        }
    }

    /// Gives the scheduler what the keyboard state made of a key. The release chord is no
    /// packet of the keyboard's: the view gives input up, as when it loses focus, and the
    /// scheduler says the one Release.
    fn forward(&mut self, made: Vec<Message>, now: Duration) {
        for message in made {
            match message {
                Message::Input(Action::Key { key, transition }) => {
                    self.scheduler.key(key, transition, now);
                }
                Message::Release => {
                    self.is_focused = false;
                    self.wheel = None;
                    self.down.clear();
                    self.scheduler.focus(false, now);
                }
                // The keyboard state makes nothing else.
                _ => {}
            }
        }
    }
}

fn is_key(message: &Message, key: PhysicalKey) -> bool {
    matches!(message, Message::Input(Action::Key { key: held, .. }) if *held == key)
}

fn reverses_direction(pending: i32, step: i16) -> bool {
    (pending > 0 && step < 0) || (pending < 0 && step > 0)
}

impl InputLane {
    fn wheel_interval(&self) -> Duration {
        let min_us = WHEEL_INTERVAL_MIN.as_micros() as u64;
        let max_us = WHEEL_INTERVAL_MAX.as_micros() as u64;
        let cap = if self.pressure.outstanding_cap == 0 {
            DEFAULT_OUTSTANDING_CAP
        } else {
            self.pressure.outstanding_cap
        } as u64;
        let budget = ((cap * 3) / 4).max(1);
        let half_cap = (cap / 2).max(1);
        let rtt_us = (self.pressure.srtt_us / budget).clamp(min_us, max_us);

        let interval_us = if self.pressure.reliable_waiting > 0 {
            let drain_us = (self.pressure.srtt_us / half_cap)
                .min(WHEEL_INTERVAL_BACKOFF_MAX.as_micros() as u64);
            if self.pressure.reliable_waiting as u64 >= cap {
                max_us.max(drain_us)
            } else {
                let waiting_min = WHEEL_INTERVAL_WAITING_MIN.as_micros() as u64;
                rtt_us
                    .saturating_mul(2)
                    .clamp(waiting_min, max_us)
                    .max(drain_us)
            }
        } else if self.pressure.reliable_in_flight as u64 >= half_cap {
            let pressured_min = WHEEL_INTERVAL_PRESSURED_MIN.as_micros() as u64;
            (rtt_us + rtt_us / 2).clamp(pressured_min, max_us)
        } else {
            rtt_us
        };
        Duration::from_micros(interval_us)
    }

    fn wheel_due_at(&self) -> Duration {
        self.wheel_sent_at.map_or(Duration::ZERO, |at| {
            at.saturating_add(self.wheel_interval())
        })
    }

    fn flush_wheel_one(&mut self, now: Duration) -> bool {
        let Some(mut wheel) = self.wheel.take() else {
            return false;
        };
        let max = i32::from(MAX_WHEEL_STEP);
        let horizontal = wheel.horizontal.clamp(-max, max) as i16;
        let vertical = wheel.vertical.clamp(-max, max) as i16;
        if horizontal == 0 && vertical == 0 {
            return false;
        }
        wheel.horizontal -= i32::from(horizontal);
        wheel.vertical -= i32::from(vertical);
        if wheel.horizontal != 0 || wheel.vertical != 0 {
            self.wheel = Some(wheel);
        }
        self.wheel_sent_at = Some(now);
        self.scheduler.wheel(wheel.point, horizontal, vertical, now);
        true
    }

    fn flush_wheel_all(&mut self, now: Duration, send: &mut dyn FnMut(&[u8])) {
        while self.flush_wheel_one(now) {
            self.poll_scheduler(now, send);
        }
    }

    fn clear_keyboard(&mut self) {
        self.down.clear();
        self.keyboard.clear();
    }

    fn poll_scheduler(&mut self, now: Duration, send: &mut dyn FnMut(&[u8])) {
        while let Some(packet) = self.scheduler.poll(now) {
            send(packet.as_bytes());
        }
    }

    fn drain(&mut self, now: Duration, send: &mut dyn FnMut(&[u8])) {
        if self.wheel.is_some() && now >= self.wheel_due_at() {
            self.flush_wheel_one(now);
        }
        self.poll_scheduler(now, send);
        let dropped = self.scheduler.take_dropped_pastes();
        self.keys_notes
            .extend(dropped.into_iter().map(KeysNote::PasteDropped));
        // A lease that ran out or was given up took with it what the host held down: the
        // keyboard state starts over, so that no key is released that the host never saw.
        let is_leased = matches!(self.scheduler.lease(), LeaseState::Held { .. });
        if self.was_leased && !is_leased {
            self.clear_keyboard();
        }
        self.was_leased = is_leased;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_input::{Packet, SessionEpoch};

    const fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    /// The host's side of the lease, for a grant as a host makes one.
    struct Nowhere;
    impl rdx_input::InputSink for Nowhere {
        type Error = ();
        fn emit(&mut self, _action: Action) -> Result<(), ()> {
            Ok(())
        }
    }

    /// The first grant of `epoch`, as a host's controller makes it.
    fn grant(epoch: u64) -> Grant {
        let epoch = SessionEpoch::new(epoch).unwrap();
        rdx_input::Controller::new(epoch, Nowhere)
            .tick(Duration::ZERO)
            .unwrap()
            .unwrap()
    }

    /// A lane that holds a lease, and the packets it sent, decoded.
    struct Leased {
        lane: InputLane,
        sent: Vec<Message>,
    }

    impl Leased {
        fn new() -> Self {
            Self::of(Platform::Macos, Some(Platform::Macos))
        }

        fn of(viewer: Platform, host: Option<Platform>) -> Self {
            let mut leased = Self {
                lane: InputLane::of(viewer),
                sent: Vec::new(),
            };
            leased.lane.set_host(host);
            leased.with(|lane, send| lane.granted(grant(7), ms(0), send));
            assert_eq!(leased.take(), [Message::Reset]);
            leased
        }

        fn with(&mut self, call: impl FnOnce(&mut InputLane, &mut dyn FnMut(&[u8]))) {
            let sent = &mut self.sent;
            call(&mut self.lane, &mut |bytes: &[u8]| {
                sent.push(Packet::decode(bytes).unwrap().message());
            });
        }

        /// A key by the viewer's own code, with nothing said of AltGr.
        fn code(&mut self, code: u32, transition: KeyTransition, at: u64) {
            self.with(|lane, send| lane.platform_key(code, transition, false, ms(at), send));
        }

        fn usage(&mut self, usage: u16, transition: KeyTransition, at: u64) {
            self.with(|lane, send| lane.key(usage, transition, false, ms(at), send));
        }

        fn take(&mut self) -> Vec<Message> {
            std::mem::take(&mut self.sent)
        }
    }

    const AT: Point = Point { x: 100, y: 200 };
    const DOWN: KeyTransition = KeyTransition::Down;
    const UP: KeyTransition = KeyTransition::Up;

    fn wheel(horizontal: i16, vertical: i16) -> Message {
        Message::Input(Action::Wheel {
            point: AT,
            horizontal,
            vertical,
        })
    }

    fn key(usage: u16, transition: KeyTransition) -> Message {
        Message::Input(Action::Key {
            key: PhysicalKey::new(usage).unwrap(),
            transition,
        })
    }

    /// A trackpad gives frequent wheel events. The first leaves at once, subsequent events on an
    /// unpressured low-RTT link coalesce over [`WHEEL_INTERVAL_MIN`] (8 ms), sums past
    /// [`MAX_WHEEL_STEP`] split into wire-sized chunks without losing remainder, and what was
    /// scrolled before a key or click leaves ahead of it.
    #[test]
    fn wheel_steps_leave_as_one_packet_per_wheel_interval_and_ahead_of_what_follows() {
        let mut leased = Leased::new();
        leased.with(|lane, send| lane.wheel(AT, 0, 3, ms(100), send));
        assert_eq!(leased.take(), [wheel(0, 3)]);
        leased.with(|lane, send| lane.wheel(AT, 1, 2, ms(101), send));
        assert_eq!(leased.take(), [], "none inside the interval");
        assert_eq!(
            leased.lane.next_deadline(),
            Some(ms(100) + WHEEL_INTERVAL_MIN)
        );
        leased.with(|lane, send| lane.tick(ms(100) + WHEEL_INTERVAL_MIN, send));
        assert_eq!(leased.take(), [wheel(1, 2)]);

        // A sum past MAX_WHEEL_STEP flushes exact wire-bounded chunks without losing remainder.
        leased.with(|lane, send| lane.wheel(AT, 0, 4000, ms(109), send));
        leased.with(|lane, send| lane.wheel(AT, 0, 4000, ms(109), send));
        leased.usage(0x04, DOWN, 109);
        assert_eq!(
            leased.take(),
            [
                wheel(0, MAX_WHEEL_STEP),
                wheel(0, 8000 - MAX_WHEEL_STEP),
                key(0x04, DOWN),
            ]
        );

        // A single step past MAX_WHEEL_STEP paces its remainder to the next wheel interval.
        leased.with(|lane, send| lane.wheel(AT, 0, 5000, ms(130), send));
        assert_eq!(leased.take(), [wheel(0, MAX_WHEEL_STEP)]);
        assert_eq!(
            leased.lane.next_deadline(),
            Some(ms(130) + WHEEL_INTERVAL_MIN)
        );
        leased.with(|lane, send| lane.tick(ms(130) + WHEEL_INTERVAL_MIN, send));
        assert_eq!(leased.take(), [wheel(0, 5000 - MAX_WHEEL_STEP)]);

        // Pending wheel steps flush strictly ahead of a button click.
        leased.with(|lane, send| lane.wheel(AT, 0, 6, ms(139), send));
        assert_eq!(leased.take(), []);
        leased.with(|lane, send| lane.button(Button::Primary, true, AT, ms(140), send));
        assert_eq!(
            leased.take(),
            [
                wheel(0, 6),
                Message::Input(Action::Button {
                    button: Button::Primary,
                    edge: Edge::Down,
                    point: AT,
                }),
            ]
        );
    }

    /// A shell that reports a platform's auto-repeat as presses still sends repeats: a
    /// second press of a key that is down would otherwise be a key the host never saw
    /// released. Once the key is up, or the view lost focus, the next press is a press.
    #[test]
    fn a_press_of_a_key_that_is_down_goes_out_as_a_repeat() {
        let mut leased = Leased::new();
        let a = 0x04;
        for now in [10, 20, 30] {
            leased.usage(a, DOWN, now);
        }
        leased.usage(a, UP, 40);
        leased.usage(a, DOWN, 50);
        let repeat = key(a, KeyTransition::Repeat);
        let pressed = [key(a, DOWN), repeat, repeat, key(a, UP), key(a, DOWN)];
        assert_eq!(leased.take(), pressed);
        // Usage 0 is no key the wire carries.
        leased.usage(0, DOWN, 60);
        assert_eq!(leased.take(), []);
    }

    /// A shell passes the code its platform gives a key, and the host must see the key that
    /// was meant: the table's usage, with Control and Command traded only where exactly one
    /// side is a Mac and the person has not turned it off. A lane that skipped the table, or
    /// swapped between two Macs, would type another key on the host.
    #[test]
    fn a_platforms_key_code_is_its_tables_usage_and_the_swap_applies_only_where_offered() {
        // kVK_Command and kVK_ANSI_A on a Mac that views a Windows host, the swap chosen.
        let mut mac = Leased::of(Platform::Macos, Some(Platform::Windows));
        assert!(mac.lane.is_swap_offered());
        mac.lane.set_swap(true);
        mac.code(0x37, DOWN, 10);
        mac.code(0x00, DOWN, 20);
        assert_eq!(mac.take(), [key(0xe0, DOWN), key(0x04, DOWN)]);
        // Turned off while the key is down: it goes up as what it went down as, and the
        // next press is the key itself.
        mac.lane.set_swap(false);
        mac.code(0x37, UP, 30);
        mac.code(0x37, DOWN, 40);
        assert_eq!(mac.take(), [key(0xe0, UP), key(0xe3, DOWN)]);

        // Two Macs keep their keys, whatever the choice says.
        let mut macs = Leased::of(Platform::Macos, Some(Platform::Macos));
        assert!(!macs.lane.is_swap_offered());
        macs.lane.set_swap(true);
        macs.code(0x37, DOWN, 10);
        assert_eq!(macs.take(), [key(0xe3, DOWN)]);

        // A host that reported nothing: a Mac keeps its keys, and a Windows viewer takes
        // the host for a Mac.
        assert!(!Leased::of(Platform::Macos, None).lane.is_swap_offered());
        assert!(Leased::of(Platform::Windows, None).lane.is_swap_offered());

        // The right Control of a Windows keyboard is scan code 0x1d with the extended bit.
        // A code no table holds, and bits beside the scan code and that bit, send nothing.
        let mut windows = Leased::of(Platform::Windows, Some(Platform::Macos));
        windows.lane.set_swap(true);
        windows.code(0x1d | WINDOWS_EXTENDED, DOWN, 10);
        windows.code(0xffff, DOWN, 20);
        windows.code(0x2_001d, DOWN, 30);
        assert_eq!(windows.take(), [key(0xe7, DOWN)]);

        // KEY_LEFTCTRL and KEY_A of a Linux keyboard toward a Mac, where the swap is
        // offered. A code past the table, and one past 16 bits that would wrap onto
        // KEY_LEFTCTRL, send nothing.
        let mut linux = Leased::of(Platform::Linux, Some(Platform::Macos));
        assert!(linux.lane.is_swap_offered());
        linux.lane.set_swap(true);
        linux.code(29, DOWN, 10);
        linux.code(30, DOWN, 20);
        linux.code(0x300, DOWN, 30);
        linux.code(0x1_001d, DOWN, 40);
        assert_eq!(linux.take(), [key(0xe3, DOWN), key(0x04, DOWN)]);
    }

    /// Until a person chooses the swap every modifier reaches the host as the key it is:
    /// Control as Control, Alt as Alt (Option on a Mac) and Command, Windows or Super as the
    /// host's own, so Control-C stays Control-C in a terminal. A Windows viewer then holds
    /// no Control back, since nothing would trade it for Command.
    #[test]
    fn every_modifier_passes_through_until_the_swap_is_chosen() {
        // Control, Option and Command of a Mac, by kVK code.
        let mut mac = Leased::of(Platform::Macos, Some(Platform::Windows));
        assert!(mac.lane.is_swap_offered());
        for (at, code) in [(10, 0x3b), (20, 0x3a), (30, 0x37)] {
            mac.code(code, DOWN, at);
        }
        assert_eq!(
            mac.take(),
            [key(0xe0, DOWN), key(0xe2, DOWN), key(0xe3, DOWN)]
        );

        // Control, Alt and the left Windows key of a Windows keyboard, by scan code.
        let mut windows = Leased::of(Platform::Windows, Some(Platform::Macos));
        assert!(windows.lane.is_swap_offered());
        windows.code(0x1d, DOWN, 10);
        windows.code(0x38, DOWN, 20);
        windows.code(0x5b | WINDOWS_EXTENDED, DOWN, 30);
        assert_eq!(
            windows.take(),
            [key(0xe0, DOWN), key(0xe2, DOWN), key(0xe3, DOWN)]
        );

        // KEY_LEFTCTRL, KEY_LEFTALT and KEY_LEFTMETA of a Linux keyboard.
        let mut linux = Leased::of(Platform::Linux, Some(Platform::Macos));
        assert!(linux.lane.is_swap_offered());
        for (at, code) in [(10, 29), (20, 56), (30, 125)] {
            linux.code(code, DOWN, at);
        }
        assert_eq!(
            linux.take(),
            [key(0xe0, DOWN), key(0xe2, DOWN), key(0xe3, DOWN)]
        );
    }

    /// A key sent by its usage for the host, as an agent sends one, is that usage on the
    /// host while the swap stays on for the person's keys: through the swap an agent's
    /// Command would reach a Windows host as Control, and its Control as Windows. A Windows
    /// viewer does not hold such a Control back either, as it holds back the person's.
    #[test]
    fn a_key_by_its_hosts_usage_passes_the_swap_that_the_persons_keys_keep() {
        let mut mac = Leased::of(Platform::Macos, Some(Platform::Windows));
        assert!(mac.lane.is_swap_offered());
        mac.lane.set_swap(true);
        for usage in [0xe3, 0xe0] {
            mac.with(|lane, send| lane.unswapped_key(usage, DOWN, ms(10), send));
            mac.with(|lane, send| lane.unswapped_key(usage, UP, ms(20), send));
        }
        let meant = [
            key(0xe3, DOWN),
            key(0xe3, UP),
            key(0xe0, DOWN),
            key(0xe0, UP),
        ];
        assert_eq!(mac.take(), meant);
        // kVK_Command, the person's: still the host's Control.
        mac.code(0x37, DOWN, 30);
        assert_eq!(mac.take(), [key(0xe0, DOWN)]);

        let mut windows = Leased::of(Platform::Windows, Some(Platform::Macos));
        windows.with(|lane, send| lane.unswapped_key(0xe0, DOWN, ms(10), send));
        assert_eq!(windows.take(), [key(0xe0, DOWN)]);
    }

    /// Windows reports AltGr as a left Control and then the right Alt. With the swap on,
    /// that Control would reach a Mac as Command, so it is held back until what follows
    /// shows which it was: dropped for AltGr, sent for anything else, and before a click.
    /// A pointer move shows nothing, and must not let it through.
    #[test]
    fn a_control_ahead_of_altgr_never_reaches_the_host_and_a_real_one_arrives_before_a_click() {
        let mut windows = Leased::of(Platform::Windows, Some(Platform::Macos));
        windows.lane.set_swap(true);
        let right_alt = 0x38 | WINDOWS_EXTENDED;
        windows.code(0x1d, DOWN, 10);
        windows.with(|lane, send| lane.pointer(AT, ms(12), send));
        assert_eq!(windows.take(), [Message::Input(Action::Move(AT))]);
        windows.with(|lane, send| lane.platform_key(right_alt, DOWN, true, ms(14), send));
        windows.with(|lane, send| lane.platform_key(right_alt, UP, true, ms(16), send));
        windows.code(0x1d, UP, 18);
        assert_eq!(windows.take(), [key(0xe6, DOWN), key(0xe6, UP)]);

        // A real Control, and then a click: the host has Command down when it is clicked.
        windows.code(0x1d, DOWN, 20);
        assert_eq!(windows.take(), []);
        windows.with(|lane, send| lane.button(Button::Primary, true, AT, ms(24), send));
        let click = Message::Input(Action::Button {
            button: Button::Primary,
            edge: Edge::Down,
            point: AT,
        });
        assert_eq!(windows.take(), [key(0xe3, DOWN), click]);
    }

    /// A Windows viewer holds a Control back until the next key shows what it was; toward a
    /// Mac with the swap on, Control and V are the Mac's Command-V. A paste held for its
    /// text goes out after the Command it was pressed under, or the host types a "v".
    #[test]
    fn a_held_paste_goes_out_after_the_modifier_it_was_pressed_under() {
        let mut windows = Leased::of(Platform::Windows, Some(Platform::Macos));
        windows.lane.set_swap(true);
        windows.lane.set_has_clipboard(true);
        windows.lane.set_clipboard_sync(true);
        windows.code(0x1d, DOWN, 10);
        windows.code(0x2f, DOWN, 20);
        let notes = windows.lane.take_keys_notes();
        let [KeysNote::Chord {
            chord: ClipboardChord::Paste,
            hold: Some(hold),
        }] = notes[..]
        else {
            panic!("Control and V toward a Mac is a held paste: {notes:?}");
        };
        windows.with(|lane, send| lane.release_held_paste(hold, true, ms(30), send));
        assert_eq!(windows.take(), [key(0xe3, DOWN), key(0x19, DOWN)]);
    }

    /// Ctrl+Alt+Shift+Escape gives input up: the host is told with one Release, which lets
    /// go of everything there, the view no longer holds input, and nothing more is sent
    /// until the view has the focus again and the host granted anew.
    #[test]
    fn the_release_chord_gives_input_up_until_focus_and_a_grant_return() {
        let mut leased = Leased::new();
        assert_eq!(leased.lane.state(), InputState::Controlling);
        for (at, modifier) in [(10, 0xe0), (20, 0xe2), (30, 0xe1)] {
            leased.usage(modifier, DOWN, at);
        }
        leased.take();
        leased.usage(0x29, DOWN, 40);
        assert_eq!(leased.take(), [Message::Release]);
        assert_eq!(leased.lane.state(), InputState::Released);

        leased.usage(0x04, DOWN, 50);
        leased.usage(0x04, UP, 60);
        leased.with(|lane, send| lane.pointer(AT, ms(70), send));
        leased.with(|lane, send| lane.tick(ms(400), send));
        assert_eq!(leased.take(), [], "nothing after input was given up");

        leased.with(|lane, send| lane.focus(true, ms(500), send));
        assert_eq!(leased.lane.state(), InputState::Paused);
        leased.with(|lane, send| lane.granted(grant(8), ms(510), send));
        assert_eq!(leased.lane.state(), InputState::Controlling);
        leased.usage(0x04, DOWN, 520);
        assert_eq!(leased.take(), [Message::Reset, key(0x04, DOWN)]);
    }

    /// The lease names the grant it holds: none before the first, the same epoch with a
    /// higher token at each renewal, none once the attempt ended, and another epoch once the
    /// host began a new lease. The agent tells by it whether its input reached a host that
    /// still takes it.
    #[test]
    fn the_lease_names_the_grant_it_holds_and_moves_with_each_renewal() {
        let mut host = rdx_input::Controller::new(SessionEpoch::new(7).unwrap(), Nowhere);
        let mut leased = Leased {
            lane: InputLane::of(Platform::Macos),
            sent: Vec::new(),
        };
        assert_eq!(leased.lane.lease(), None, "no grant yet");

        let first = host.tick(ms(0)).unwrap().unwrap();
        leased.with(|lane, send| lane.granted(first, ms(0), send));
        let held = leased.lane.lease().expect("a lease after a grant");
        assert_eq!((held.epoch, held.token), (7, first.token.get()));

        let renewal = host.tick(ms(250)).unwrap().unwrap();
        leased.with(|lane, send| lane.granted(renewal, ms(250), send));
        let renewed = leased.lane.lease().expect("still held");
        assert_eq!(renewed.epoch, 7);
        assert!(renewed.token > held.token, "{renewed:?} after {held:?}");

        leased.lane.revoked();
        assert_eq!(leased.lane.lease(), None, "none once the attempt ended");

        leased.with(|lane, send| lane.granted(grant(8), ms(300), send));
        assert_eq!(leased.lane.lease().map(|lease| lease.epoch), Some(8));
    }

    /// The release chord follows the shortcut keys the session started with: each choice's
    /// own modifiers with Escape give input up, and under a choice of two the standard three
    /// type Escape on the host instead.
    #[test]
    fn the_release_chord_is_escape_with_the_chosen_shortcut_keys() {
        let chords: [(ShortcutKeys, &[u16]); 4] = [
            (ShortcutKeys::Standard, &[0xe0, 0xe2, 0xe1]),
            (ShortcutKeys::ControlAlt, &[0xe0, 0xe2]),
            (ShortcutKeys::ControlShift, &[0xe0, 0xe1]),
            (ShortcutKeys::AltShift, &[0xe2, 0xe1]),
        ];
        for (keys, chord) in chords {
            let mut leased = Leased::new();
            leased.lane.set_shortcut_keys(keys);
            for (at, &modifier) in (10..).step_by(10).zip(chord) {
                leased.usage(modifier, DOWN, at);
            }
            leased.take();
            leased.usage(0x29, DOWN, 40);
            assert_eq!(leased.take(), [Message::Release], "{keys:?}");
            assert_eq!(leased.lane.state(), InputState::Released, "{keys:?}");
        }
        let mut leased = Leased::new();
        leased.lane.set_shortcut_keys(ShortcutKeys::ControlAlt);
        for (at, modifier) in [(10, 0xe0), (20, 0xe2), (30, 0xe1)] {
            leased.usage(modifier, DOWN, at);
        }
        leased.take();
        leased.usage(0x29, DOWN, 40);
        assert_eq!(leased.take(), [key(0x29, DOWN)]);
        assert_eq!(leased.lane.state(), InputState::Controlling);
    }

    /// A second of a trackpad's moves and wheel steps at 1 kHz under a key that repeats:
    /// moves leave at one per `DM_MOVE_INTERVAL` and wheel steps at one per `WHEEL_INTERVAL_MIN`,
    /// plus the one that each key puts on the wire ahead of itself, preserving the exact total
    /// scroll sum.
    #[test]
    fn a_storm_of_moves_wheel_steps_and_repeats_stays_one_packet_per_interval_each() {
        let mut leased = Leased::new();
        let mut keys = 0;
        for at in 100..1100 {
            let point = Point { x: at as u16, y: 7 };
            leased.with(|lane, send| lane.pointer(point, ms(at), send));
            leased.with(|lane, send| lane.wheel(AT, 0, 1, ms(at), send));
            if at % 33 == 0 {
                keys += 1;
                leased.usage(0x04, DOWN, at);
            }
        }
        leased.with(|lane, send| lane.tick(ms(1100) + WHEEL_INTERVAL_MIN, send));
        let sent = leased.take();
        let count = |is_kind: fn(&Message) -> bool| sent.iter().filter(|m| is_kind(m)).count();
        let moves = count(|message| matches!(message, Message::Input(Action::Move(_))));
        let wheels = count(|message| matches!(message, Message::Input(Action::Wheel { .. })));
        let wheel_sum: i64 = sent
            .iter()
            .filter_map(|message| match message {
                Message::Input(Action::Wheel { vertical, .. }) => Some(i64::from(*vertical)),
                _ => None,
            })
            .sum();
        let pressed = count(|message| matches!(message, Message::Input(Action::Key { .. })));
        let move_intervals = 1000 / DM_MOVE_INTERVAL.as_millis() as usize + 1;
        let wheel_intervals = 1000 / WHEEL_INTERVAL_MIN.as_millis() as usize + 1;
        assert_eq!(pressed, keys);
        assert_eq!(wheel_sum, 1000);
        assert!(moves <= move_intervals + keys, "{moves} moves");
        assert!(
            wheels <= wheel_intervals + keys + 1,
            "{wheels} wheel packets"
        );
        assert!(moves >= move_intervals - 1 && wheels >= wheel_intervals - 1);
    }

    /// Paste keys are held only in `Bidirectional` sync mode; `ReceiveOnly` forwards them
    /// immediately without a hold so host->viewer sync never stalls or drops local pastes.
    #[test]
    fn receive_only_forwards_paste_keys_without_holding_while_bidirectional_holds() {
        let mut leased = Leased::new();
        leased.lane.set_host(Some(Platform::Macos));
        leased.lane.set_has_clipboard(true);
        leased
            .lane
            .set_clipboard_sync_mode(ClipboardSyncMode::ReceiveOnly);

        // Command (0xe3) + V (0x19) on macOS host.
        leased.usage(0xe3, DOWN, 10);
        leased.usage(0x19, DOWN, 20);
        let notes = leased.lane.take_keys_notes();
        assert_eq!(
            notes,
            [KeysNote::Chord {
                chord: ClipboardChord::Paste,
                hold: None,
            }]
        );
        let sent = leased.take();
        assert!(
            sent.contains(&key(0x19, DOWN)),
            "ReceiveOnly must forward Paste key immediately"
        );

        leased.usage(0x19, KeyTransition::Up, 30);
        leased
            .lane
            .set_clipboard_sync_mode(ClipboardSyncMode::Bidirectional);
        leased.take();
        leased.lane.take_keys_notes();
        leased.usage(0x19, DOWN, 40);
        let notes = leased.lane.take_keys_notes();
        assert!(
            matches!(
                notes.as_slice(),
                [KeysNote::Chord {
                    chord: ClipboardChord::Paste,
                    hold: Some(_),
                }]
            ),
            "Bidirectional must hold Paste key until sync completes"
        );
    }

    /// Clearing keyboard state on release chord, display pause, attempt end (`revoked`), or lease
    /// expiry must also clear `down` so the next press of a previously held key is sent as `Down`,
    /// not misclassified as a dropped `Repeat`.
    #[test]
    fn clearing_keyboard_state_also_clears_down_keys() {
        // Release chord clears `down`.
        let mut leased = Leased::new();
        leased.usage(0x04, DOWN, 10);
        leased.usage(0xe0, DOWN, 20);
        leased.usage(0xe2, DOWN, 30);
        leased.usage(0xe1, DOWN, 40);
        leased.take();
        leased.usage(0x29, DOWN, 50);
        assert_eq!(leased.take(), [Message::Release]);
        leased.with(|lane, send| lane.focus(true, ms(60), send));
        leased.with(|lane, send| lane.granted(grant(8), ms(65), send));
        assert_eq!(leased.take(), [Message::Reset]);
        leased.usage(0x04, DOWN, 70);
        assert_eq!(leased.take(), [key(0x04, DOWN)]);

        // Display pause clears `down`.
        leased.with(|lane, send| lane.pause(true, ms(80), send));
        assert_eq!(leased.take(), [Message::Release]);
        leased.with(|lane, send| lane.pause(false, ms(90), send));
        leased.with(|lane, send| lane.granted(grant(9), ms(95), send));
        assert_eq!(leased.take(), [Message::Reset]);
        leased.usage(0x04, DOWN, 100);
        assert_eq!(leased.take(), [key(0x04, DOWN)]);

        // Attempt end (`revoked`) clears `down` even for a key pressed while no lease was held.
        let mut unleased = Leased {
            lane: InputLane::of(Platform::Macos),
            sent: Vec::new(),
        };
        unleased.usage(0x05, DOWN, 10);
        assert_eq!(unleased.take(), []);
        unleased.lane.revoked();
        unleased.with(|lane, send| lane.granted(grant(7), ms(20), send));
        assert_eq!(unleased.take(), [Message::Reset]);
        unleased.usage(0x05, DOWN, 30);
        assert_eq!(unleased.take(), [key(0x05, DOWN)]);

        // Lease expiry clears `down` when `drain` detects the lease is gone (e.g. a deferred
        // Windows Control held back for AltGr disambiguation that never reached the scheduler).
        let mut windows = Leased::of(Platform::Windows, Some(Platform::Macos));
        windows.lane.set_swap(true);
        windows.code(0x1d, DOWN, 10);
        assert_eq!(windows.take(), []);
        windows.with(|lane, send| lane.tick(ms(60_000), send));
        assert_eq!(windows.lane.lease(), None);
        windows.take();
        windows.with(|lane, send| lane.granted(grant(8), ms(60_010), send));
        assert_eq!(windows.take(), [Message::Reset]);
        windows.code(0x1d, DOWN, 60_020);
        windows.usage(0x04, DOWN, 60_030);
        assert_eq!(windows.take(), [key(0xe3, DOWN), key(0x04, DOWN)]);
    }

    /// High-RTT sustained 120 Hz scrolling must adapt wheel coalescing so the Direct reliable
    /// input queue never overflows `INPUT_WAITING = 64`, while preserving exact total scroll
    /// delta sums and flushing strictly before keys, buttons, pointer position jumps, and scroll
    /// direction reversals.
    #[test]
    fn high_rtt_120hz_scrolling_stays_bounded_and_preserves_deltas_and_flush_boundaries() {
        // 1. Sustained 120 Hz scrolling (every 8.333 ms) for 4 seconds over a simulated Direct
        // reliable queue (16 in-flight window, 64 waiting cap) across high-RTT links (200 ms,
        // 400 ms, and 300 ms with unmeasured SRTT = 0 so queue-occupancy pressure is exercised).
        const OUTSTANDING_CAP: usize = 16;
        const INPUT_WAITING_CAP: usize = 64;
        const STEP_US: u64 = 8_333;

        for (actual_rtt_us, reported_srtt_us) in [
            (200_000u64, 200_000u64),
            (400_000u64, 400_000u64),
            (300_000u64, 0u64),
        ] {
            let mut host = rdx_input::Controller::new(SessionEpoch::new(7).unwrap(), Nowhere);
            let mut leased = Leased {
                lane: InputLane::of(Platform::Macos),
                sent: Vec::new(),
            };
            leased.lane.set_host(Some(Platform::Macos));
            let mut ack_times: std::collections::VecDeque<u64> = std::collections::VecDeque::new();
            let mut waiting: usize = 0;
            let mut total_input_dy: i64 = 0;
            let mut total_sent_dy: i64 = 0;
            let mut max_waiting: usize = 0;

            for tick in 0..480u64 {
                let now_us = 100_000 + tick * STEP_US;
                let now = Duration::from_micros(now_us);
                while ack_times.front().is_some_and(|&due| due <= now_us) {
                    ack_times.pop_front();
                    if waiting > 0 {
                        waiting -= 1;
                        ack_times.push_back(now_us + actual_rtt_us);
                    }
                }
                leased.lane.set_pressure(InputLanePressure {
                    reliable_in_flight: ack_times.len(),
                    reliable_waiting: waiting,
                    srtt_us: reported_srtt_us,
                    outstanding_cap: OUTSTANDING_CAP,
                });
                if let Ok(Some(g)) = host.tick(now) {
                    leased.with(|lane, send| lane.granted(g, now, send));
                }
                let dy = 3i16;
                total_input_dy += i64::from(dy);
                leased.with(|lane, send| lane.wheel(AT, 0, dy, now, send));
                for msg in leased.take() {
                    if let Message::Input(Action::Wheel { vertical, .. }) = msg {
                        total_sent_dy += i64::from(vertical);
                        if ack_times.len() < OUTSTANDING_CAP {
                            ack_times.push_back(now_us + actual_rtt_us);
                        } else {
                            waiting += 1;
                        }
                        max_waiting = max_waiting.max(waiting);
                        assert!(
                            waiting < INPUT_WAITING_CAP,
                            "rtt={actual_rtt_us} srtt={reported_srtt_us}: reliable waiting overflowed INPUT_WAITING ({waiting} >= {INPUT_WAITING_CAP}) at tick {tick}"
                        );
                    }
                }
            }
            // Final tick after scroll stops flushes any buffered remainder.
            let end = Duration::from_micros(100_000 + 480 * STEP_US + 250_000);
            if let Ok(Some(g)) = host.tick(end) {
                leased.with(|lane, send| lane.granted(g, end, send));
            }
            leased.with(|lane, send| lane.tick(end, send));
            for msg in leased.take() {
                if let Message::Input(Action::Wheel { vertical, .. }) = msg {
                    total_sent_dy += i64::from(vertical);
                }
            }
            assert_eq!(
                total_sent_dy, total_input_dy,
                "rtt={actual_rtt_us} srtt={reported_srtt_us}: exact total scroll delta sum must be preserved"
            );
            assert!(
                max_waiting < INPUT_WAITING_CAP / 4,
                "rtt={actual_rtt_us} srtt={reported_srtt_us}: waiting should stay well below cap, peaked at {max_waiting}"
            );
        }

        // 2. Pointer position jump flushes pending wheel at its original point before buffering at
        // the new point (never overwrites `point`).
        let mut jump = Leased::new();
        let other = Point { x: 500, y: 600 };
        jump.with(|lane, send| lane.wheel(AT, 0, 5, ms(100), send));
        assert_eq!(jump.take(), [wheel(0, 5)]);
        jump.with(|lane, send| lane.wheel(AT, 0, 7, ms(101), send));
        assert_eq!(jump.take(), [], "buffered inside interval");
        jump.with(|lane, send| lane.wheel(other, 0, 4, ms(102), send));
        assert_eq!(
            jump.take(),
            [wheel(0, 7)],
            "pointer jump must flush pending wheel at original point"
        );
        jump.with(|lane, send| lane.tick(ms(200), send));
        assert_eq!(
            jump.take(),
            [Message::Input(Action::Wheel {
                point: other,
                horizontal: 0,
                vertical: 4,
            })]
        );

        // 3. Scroll direction reversal flushes pending wheel before buffering the reversed delta.
        let mut rev = Leased::new();
        rev.with(|lane, send| lane.wheel(AT, 0, 5, ms(100), send));
        assert_eq!(rev.take(), [wheel(0, 5)]);
        rev.with(|lane, send| lane.wheel(AT, 0, 10, ms(101), send));
        rev.with(|lane, send| lane.wheel(AT, 0, -4, ms(102), send));
        assert_eq!(
            rev.take(),
            [wheel(0, 10)],
            "direction reversal must flush positive delta instead of canceling with negative"
        );
        rev.with(|lane, send| lane.tick(ms(200), send));
        assert_eq!(rev.take(), [wheel(0, -4)]);
    }
}
