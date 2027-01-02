//! The input actions. Each one sends its packets a few milliseconds apart and lets go of
//! every key and button it pressed before it returns: a held key must not outlast a call,
//! since the agent may think for a long time before the next.
//!
//! An action answers done only once the host showed it went on taking input after it: the
//! input lease it began under was renewed after the input had a round trip to arrive. A host
//! that stopped granting meanwhile (its screen locked, its capture restarting) may have
//! dropped some of it, and the action says so. A driver that cannot tell the lease answers
//! as soon as the input is out.

use std::time::Duration;

use rdx_input::viewer::MOVE_INTERVAL;
use serde::Deserialize;
use serde_json::json;

use super::keys::{self, LEFT_CTRL, LEFT_GUI, LEFT_SHIFT};
use super::session::check_clipboard_size;
use super::{ToolOutput, ToolResult, Tools, UNKNOWN_RTT};
use crate::driver::{Button, DriverError, DriverErrorKind, HostPlatformKind, LeaseView};
use rdx_words::agent::input as words;

/// Longest text typed key by key; a longer one in `auto` is pasted.
const MAX_TYPED_CHARS: usize = 2000;
const AUTO_PASTE_CHARS: usize = 64;
/// Lets the host take the clipboard before the paste chord reads it.
const CLIPBOARD_SETTLE: Duration = Duration::from_millis(100);
/// A drag moves in steps of at most this many image pixels, so the host sees a path.
const DRAG_STEP: f64 = 20.0;
const MAX_DRAG_POINTS: usize = 64;
const MAX_DRAG_STEPS: usize = 400;
/// The longest a timed drag may take, in milliseconds.
const MAX_DRAG_MS: u64 = 10_000;

/// One move of a drag: how long after the one before it (the button press, for the first),
/// and where to, in pixels of the image the agent looked at.
type Step = (Duration, (f64, f64));
/// The same, at the wire's coordinates.
type WireStep = (Duration, (u16, u16));
/// Added to a round trip and a half after the last packet before the lease is read: the
/// host has had the time to take the input before the renewal that confirms it.
const SETTLE_MARGIN: Duration = Duration::from_millis(20);
/// How often the lease is read while a renewal is awaited.
const LEASE_POLL: Duration = Duration::from_millis(10);

/// The input lease an action began under, as its first packet found it.
#[derive(Clone, Copy, Debug, Default)]
pub(super) enum Watch {
    /// No packet went out yet.
    #[default]
    Idle,
    /// The driver cannot tell the lease.
    Unknown,
    /// A packet was accepted while no lease was held: it reached no host.
    Lost,
    /// The lease of this epoch was held.
    Epoch(u64),
}

impl Watch {
    fn of(lease: LeaseView) -> Self {
        match lease {
            LeaseView::Unknown => Watch::Unknown,
            LeaseView::NotHeld => Watch::Lost,
            LeaseView::Held { epoch, .. } => Watch::Epoch(epoch),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum ButtonName {
    #[default]
    Left,
    Right,
    Middle,
}

impl ButtonName {
    fn button(self) -> Button {
        match self {
            ButtonName::Left => Button::Primary,
            ButtonName::Right => Button::Secondary,
            ButtonName::Middle => Button::Middle,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PointArgs {
    x: f64,
    y: f64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ClickArgs {
    x: f64,
    y: f64,
    #[serde(default)]
    button: ButtonName,
    count: Option<u8>,
    #[serde(default)]
    modifiers: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DragArgs {
    points: Vec<PointArgs>,
    #[serde(default)]
    button: ButtonName,
    /// Signed, so that a negative one gets the sentence naming the range.
    duration_ms: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ScrollArgs {
    x: f64,
    y: f64,
    #[serde(default)]
    dx: i32,
    #[serde(default)]
    dy: i32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct KeyArgs {
    combo: String,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Method {
    #[default]
    Auto,
    Keys,
    Paste,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TypeArgs {
    text: String,
    #[serde(default)]
    method: Method,
}

fn done() -> ToolOutput {
    ToolOutput::json(&json!({"done": true}))
}

fn done_in(took: Duration) -> ToolOutput {
    let duration_ms = u64::try_from(took.as_millis()).unwrap_or(u64::MAX);
    ToolOutput::json(&json!({"done": true, "duration_ms": duration_ms}))
}

fn message(error: DriverError) -> String {
    error.message
}

impl Tools {
    fn wire(&self, x: f64, y: f64) -> Result<(u16, u16), String> {
        self.current_view()?.to_wire(x, y)
    }

    /// The gap after a packet, by the session's round trip as it is now.
    fn after_packet(&self) {
        self.pacer.packet(self.driver.rtt());
    }

    /// The gap after a reliable packet that a move follows.
    fn after_packet_then_move(&self) {
        self.pacer.movement_after_packet(self.driver.rtt());
    }

    /// Sends one packet of input. The first of an action reads the lease it goes under:
    /// right before it, or, when none was held then and the packet was taken all the same
    /// (a grant arrived in between), right after it. A packet refused because input does not
    /// reach the host says whether anything of the action went out before it, so the agent
    /// never repeats what may have arrived.
    fn send(
        &mut self,
        packet: impl FnOnce(&mut dyn crate::driver::Driver) -> Result<(), DriverError>,
    ) -> Result<(), DriverError> {
        let is_first = matches!(self.watch, Watch::Idle);
        let before = is_first.then(|| self.driver.input_lease());
        packet(self.driver.as_mut()).map_err(|mut error| {
            if error.kind == DriverErrorKind::NoInput {
                error.message = if is_first {
                    words::nothing_sent(&error.message)
                } else {
                    words::stopped_during(&error.message)
                };
            }
            error
        })?;
        if let Some(before) = before {
            let start = match before {
                LeaseView::NotHeld => self.driver.input_lease(),
                held => held,
            };
            self.watch = Watch::of(start);
        }
        Ok(())
    }

    fn send_pointer(&mut self, x: u16, y: u16) -> Result<(), DriverError> {
        self.send(|driver| driver.pointer(x, y))
    }

    fn send_button(
        &mut self,
        button: Button,
        is_down: bool,
        x: u16,
        y: u16,
    ) -> Result<(), DriverError> {
        self.send(|driver| driver.button(button, is_down, x, y))
    }

    fn send_wheel(&mut self, x: u16, y: u16, dx: i16, dy: i16) -> Result<(), DriverError> {
        self.send(|driver| driver.wheel(x, y, dx, dy))
    }

    fn send_key(&mut self, usage: u16, is_down: bool) -> Result<(), DriverError> {
        self.send(|driver| driver.key(usage, is_down))
    }

    /// Once an action's last packet is out and everything it pressed is let go: waits a
    /// round trip and a half, then for a renewal of the lease the action began under, newer
    /// than the one held at that point. A lease that is gone or of another epoch at any read,
    /// or no renewal within a lease's lifetime more (by when a lease the host stopped
    /// renewing has run out on the viewer), is an error.
    pub(super) fn confirm_input(&mut self) -> Result<(), String> {
        let epoch = match std::mem::take(&mut self.watch) {
            Watch::Idle | Watch::Unknown => return Ok(()),
            Watch::Lost => return Err(self.input_lost(LeaseView::NotHeld, None)),
            Watch::Epoch(epoch) => epoch,
        };
        let rtt = self.driver.rtt().unwrap_or(UNKNOWN_RTT);
        let settle = rtt * 3 / 2 + SETTLE_MARGIN;
        let deadline = self.pacer.now() + settle + rdx_input::LEASE_LIFETIME + rtt;
        self.pacer.wait(settle);
        let mut settled_token = None;
        loop {
            let lease = self.driver.input_lease();
            let LeaseView::Held { epoch: held, token } = lease else {
                return Err(self.input_lost(lease, Some(epoch)));
            };
            if held != epoch {
                return Err(self.input_lost(lease, Some(epoch)));
            }
            match settled_token {
                Some(settled) if token > settled => return Ok(()),
                Some(_) => {}
                None => settled_token = Some(token),
            }
            if self.pacer.now() >= deadline {
                return Err(self.input_lost(lease, Some(epoch)));
            }
            self.pacer.wait(LEASE_POLL);
        }
    }

    /// An action during which the host stopped taking input, and where input stands now
    /// (`lease`, against the epoch the action began under).
    fn input_lost(&self, lease: LeaseView, began: Option<u64>) -> String {
        let note = match lease {
            LeaseView::Held { epoch, .. } if Some(epoch) != began => words::TAKING_AGAIN.into(),
            _ => self
                .driver
                .info()
                .input_note
                .unwrap_or_else(|| words::HOST_NOT_TAKING.into()),
        };
        words::stopped_during(&note)
    }

    /// Presses `usages` in order. When one fails, what was pressed is let go again.
    fn press_all(&mut self, usages: &[u16]) -> Result<(), String> {
        for (index, &usage) in usages.iter().enumerate() {
            if let Err(error) = self.send_key(usage, true) {
                self.release_all(&usages[..index]);
                return Err(error.message);
            }
            self.after_packet();
        }
        Ok(())
    }

    /// Lets go of `usages` in reverse order. It goes on past a failure: a key left down
    /// would go on typing on the host.
    fn release_all(&mut self, usages: &[u16]) -> Option<DriverError> {
        let mut failure = None;
        for &usage in usages.iter().rev() {
            if let Err(error) = self.send_key(usage, false) {
                failure.get_or_insert(error);
            }
            self.after_packet();
        }
        failure
    }

    /// Holds `usages` around `action`, and lets go of them whatever it did.
    fn holding(
        &mut self,
        usages: &[u16],
        action: impl FnOnce(&mut Self) -> Result<(), String>,
    ) -> Result<(), String> {
        self.press_all(usages)?;
        let acted = action(self);
        let released = self.release_all(usages);
        acted?;
        released.map_or(Ok(()), |error| Err(error.message))
    }

    pub(super) fn click(&mut self, args: ClickArgs) -> ToolResult {
        let count = args.count.unwrap_or(1);
        if !(1..=3).contains(&count) {
            return Err("count is 1, 2 or 3".into());
        }
        let modifiers = parse_modifiers(&args.modifiers)?;
        let (x, y) = self.wire(args.x, args.y)?;
        let button = args.button.button();
        self.send_pointer(x, y).map_err(message)?;
        self.after_packet();
        self.holding(&modifiers, |tools| {
            for _ in 0..count {
                tools.send_button(button, true, x, y).map_err(message)?;
                tools.after_packet();
                tools.send_button(button, false, x, y).map_err(message)?;
                tools.after_packet();
            }
            Ok(())
        })?;
        Ok(done())
    }

    pub(super) fn move_to(&mut self, args: PointArgs) -> ToolResult {
        let (x, y) = self.wire(args.x, args.y)?;
        self.send_pointer(x, y).map_err(message)?;
        self.pacer.movement();
        Ok(done())
    }

    pub(super) fn drag(&mut self, args: DragArgs) -> ToolResult {
        if !(2..=MAX_DRAG_POINTS).contains(&args.points.len()) {
            return Err(format!("A drag has 2 to {MAX_DRAG_POINTS} points."));
        }
        let steps = match args.duration_ms {
            Some(ms) => timed_path(&args.points, drag_duration(ms, args.points.len())?),
            None => stepped_path(&args.points),
        };
        let start = self.wire(args.points[0].x, args.points[0].y)?;
        let moves = self.wire_steps(&steps)?;
        let button = args.button.button();
        let end = moves[moves.len() - 1].1;
        self.send_pointer(start.0, start.1).map_err(message)?;
        self.pacer.movement();
        self.send_button(button, true, start.0, start.1)
            .map_err(message)?;
        let (moved, took) = self.send_moves(&moves, args.duration_ms.is_some());
        self.pacer.movement();
        // The button comes up even when a move failed, or the host would drag on.
        let released = self.send_button(button, false, end.0, end.1);
        self.after_packet();
        moved.map_err(message)?;
        released.map_err(message)?;
        Ok(args.duration_ms.map_or_else(done, |_| done_in(took)))
    }

    /// Every step of a drag at the wire's coordinates, before anything is sent.
    fn wire_steps(&self, steps: &[Step]) -> Result<Vec<WireStep>, String> {
        steps
            .iter()
            .map(|&(after, (x, y))| self.wire(x, y).map(|to| (after, to)))
            .collect()
    }

    /// Sends a drag's moves, each when it is due, and says how long the clock measured from
    /// the press to the last. The first waits for the gap after the press if that is longer
    /// than its share, so a long round trip delays the start and never shortens a gap.
    ///
    /// A timed drag sends each later move when it is due, its share after the one before
    /// was due, not after it was sent: the shares are a move interval apart at least, so a
    /// late wake-up is made up by the next and the total stays what was asked for, give or
    /// take one wake-up. (The viewer holds a move that comes early and sends the newest at
    /// the interval; at worst a late wake-up skips a position between.) An untimed drag
    /// waits a move interval after each move was sent.
    fn send_moves(
        &mut self,
        moves: &[WireStep],
        is_timed: bool,
    ) -> (Result<(), DriverError>, Duration) {
        let pressed_at = self.pacer.now();
        let rtt = self.driver.rtt();
        let mut due = pressed_at;
        let sent = moves
            .iter()
            .enumerate()
            .try_for_each(|(index, &(after, (x, y)))| {
                if index == 0 {
                    self.pacer.movement_after_packet_within(rtt, after);
                    due = self.pacer.now();
                } else if is_timed {
                    due += after;
                    self.pacer.wait_until(due);
                } else {
                    self.pacer.wait(after);
                }
                self.send_pointer(x, y)
            });
        (sent, self.pacer.now() - pressed_at)
    }

    pub(super) fn scroll(&mut self, args: ScrollArgs) -> ToolResult {
        let limit = i32::from(rdx_input::viewer::MAX_WHEEL_STEP);
        let in_range = |delta: i32| (-limit..=limit).contains(&delta);
        let (Ok(dx), Ok(dy)) = (i16::try_from(args.dx), i16::try_from(args.dy)) else {
            return Err(format!("dx and dy are from -{limit} to {limit} pixels"));
        };
        if !in_range(args.dx) || !in_range(args.dy) {
            return Err(format!("dx and dy are from -{limit} to {limit} pixels"));
        }
        let (x, y) = self.wire(args.x, args.y)?;
        self.send_pointer(x, y).map_err(message)?;
        self.after_packet();
        self.send_wheel(x, y, dx, dy).map_err(message)?;
        self.after_packet_then_move();
        Ok(done())
    }

    pub(super) fn key(&mut self, args: KeyArgs) -> ToolResult {
        let usages = keys::parse_combo(&args.combo)?;
        self.holding(&usages, |_| Ok(()))?;
        Ok(done())
    }

    pub(super) fn type_text(&mut self, args: TypeArgs) -> ToolResult {
        let strokes = keys::strokes(&args.text);
        let used_method = match args.method {
            Method::Keys => {
                let Some(strokes) = strokes.filter(|s| s.len() <= MAX_TYPED_CHARS) else {
                    return Err(format!(
                        "method keys types at most {MAX_TYPED_CHARS} characters of US-layout ASCII, \
                         newline and tab; use auto or paste for this text."
                    ));
                };
                self.type_keys(&strokes)?;
                "keys"
            }
            Method::Paste => {
                self.paste(args.text)?;
                "paste"
            }
            Method::Auto => match strokes {
                Some(strokes) if strokes.len() <= AUTO_PASTE_CHARS => {
                    self.type_keys(&strokes)?;
                    "keys"
                }
                Some(strokes) if strokes.len() <= MAX_TYPED_CHARS => {
                    if self.has_clipboard_disabled() {
                        self.type_keys(&strokes)?;
                        "keys"
                    } else if self.try_paste_or_unavailable(&args.text)? {
                        "paste"
                    } else {
                        self.type_keys(&strokes)?;
                        "keys"
                    }
                }
                _ => {
                    self.paste(args.text)?;
                    "paste"
                }
            },
        };
        Ok(ToolOutput::json(
            &json!({"done": true, "method": used_method}),
        ))
    }

    fn has_clipboard_disabled(&self) -> bool {
        let features = self.driver.info().features;
        !features.is_empty() && !features.iter().any(|feature| feature == "clipboard")
    }

    fn try_paste_or_unavailable(&mut self, text: &str) -> Result<bool, String> {
        check_clipboard_size(text)?;
        match self.driver.clipboard_write(text.to_owned()) {
            Ok(()) => {
                self.paste_chord()?;
                Ok(true)
            }
            Err(error) if error.kind == DriverErrorKind::Unavailable => Ok(false),
            Err(error) => Err(error.message),
        }
    }

    fn paste_chord(&mut self) -> Result<(), String> {
        let command = match self.driver.host_platform() {
            Some(HostPlatformKind::MacOs) => LEFT_GUI,
            _ => LEFT_CTRL,
        };
        self.pacer.wait(CLIPBOARD_SETTLE);
        self.holding(&[command], |tools| tools.holding(&[keys::V], |_| Ok(())))
    }

    fn type_keys(&mut self, strokes: &[(u16, bool)]) -> Result<(), String> {
        for run in strokes.chunk_by(|a, b| a.1 == b.1) {
            let held: &[u16] = if run[0].1 { &[LEFT_SHIFT] } else { &[] };
            self.holding(held, |tools| {
                for &(usage, _) in run {
                    tools.holding(&[usage], |_| Ok(()))?;
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    fn paste(&mut self, text: String) -> Result<(), String> {
        check_clipboard_size(&text)?;
        self.driver.clipboard_write(text).map_err(message)?;
        self.paste_chord()
    }
}

fn parse_modifiers(names: &[String]) -> Result<Vec<u16>, String> {
    let mut usages = Vec::new();
    for name in names {
        let usage = match keys::parse_combo(name)?.as_slice() {
            [usage] if (0xe0..=0xe7).contains(usage) => *usage,
            _ => {
                return Err(format!(
                    "{name:?} is not a modifier: use cmd, ctrl, alt or shift."
                ))
            }
        };
        if !usages.contains(&usage) {
            usages.push(usage);
        }
    }
    Ok(usages)
}

/// The moves through `points` with steps between them no longer than [`DRAG_STEP`], all on
/// the lines the agent drew, so they stay inside the image when its points are, each a move
/// interval after the one before.
fn stepped_path(points: &[PointArgs]) -> Vec<Step> {
    let mut path = Vec::new();
    for pair in points.windows(2) {
        let length = (pair[1].x - pair[0].x).hypot(pair[1].y - pair[0].y);
        let steps = if length.is_finite() {
            ((length / DRAG_STEP).ceil() as usize).clamp(1, MAX_DRAG_STEPS)
        } else {
            1
        };
        for step in 1..=steps {
            path.push((MOVE_INTERVAL, along(pair, step as f64 / steps as f64)));
        }
    }
    path
}

/// The moves through `points` that take `total`. It is shared evenly by the segments, and a
/// segment of `T` is crossed in `max(1, T / 16 ms)` moves `T / k` apart, the i-th at i/k of
/// the way along it: a steady speed, with no two moves closer than the interval at which the
/// viewer coalesces them. A segment of no length holds the pointer there for its share.
fn timed_path(points: &[PointArgs], total: Duration) -> Vec<Step> {
    let segments = (points.len() - 1) as u128;
    let boundary = |index: usize| total.as_nanos() * index as u128 / segments;
    let mut path = Vec::new();
    let mut previous = 0;
    for (index, pair) in points.windows(2).enumerate() {
        let (begin, end) = (boundary(index), boundary(index + 1));
        let moves = ((end - begin) / MOVE_INTERVAL.as_nanos()).max(1);
        for number in 1..=moves {
            let due = begin + (end - begin) * number / moves;
            // Rounding to a nanosecond must not bring a move under the interval.
            let after = Duration::from_nanos(u64::try_from(due - previous).unwrap_or(u64::MAX));
            path.push((
                after.max(MOVE_INTERVAL),
                along(pair, number as f64 / moves as f64),
            ));
            previous = due;
        }
    }
    path
}

/// The point `fraction` of the way from `pair[0]` to `pair[1]`.
fn along(pair: &[PointArgs], fraction: f64) -> (f64, f64) {
    let (from, to) = (pair[0], pair[1]);
    (
        from.x + (to.x - from.x) * fraction,
        from.y + (to.y - from.y) * fraction,
    )
}

/// `duration_ms` as a time, when a drag through `points` points may take that long: a move
/// interval for each segment at least.
fn drag_duration(duration_ms: i64, points: usize) -> Result<Duration, String> {
    let interval_ms = u64::try_from(MOVE_INTERVAL.as_millis()).unwrap_or(u64::MAX);
    let least = interval_ms * (points as u64 - 1);
    match u64::try_from(duration_ms) {
        Ok(ms) if (least..=MAX_DRAG_MS).contains(&ms) => Ok(Duration::from_millis(ms)),
        _ => Err(format!(
            "A drag of {points} points takes duration_ms from {least} to {MAX_DRAG_MS}."
        )),
    }
}
