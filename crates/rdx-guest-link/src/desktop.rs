//! The Linux X11 screen as a [`SharedDesktop`]. Every method runs on the guest host's desktop
//! thread.
//!
//! `rdx_x11::Desktop` starts its input worker together with the capture link when a session
//! begins, for a view-only guest too. A view-only guest never reaches the pointer, the keys or
//! [`SharedDesktop::tick`], so its session never takes the input grant and enqueues no input.
//!
//! The desktop applies the guest's pointer ([`SharedDesktop::applies_pointer`]): a pointer at
//! a point moves there as RDXI, and its buttons, relative movement and wheel steps are applied
//! in place where the X pointer is (`rdx_x11::InPlace`), each button as itself (bit 1 of the
//! guest's set is the secondary, button 3, and bit 2 the middle, button 2). A set goes to the
//! worker only when it is not the one the worker holds under the lease, and again after the
//! lease begins a new epoch, whose revoke let go of everything. [`SharedDesktop::point`] is no
//! longer reached.
//!
//! The worker's input runs a lease (`crate::input_lane`): every packet goes under the newest
//! grant, and while the guest's input holds the lease, each of the session's ticks
//! ([`SharedDesktop::tick`]) sends the worker a heartbeat when one is due. In-place input
//! renews no lease, and arming the lane for it moves the heartbeat clock only when it sends a
//! Reset, so a movement-only drag (a game's locked right-drag) leaves the heartbeats due and the
//! ticks keep its lease. A session ticks its desktop about every 40 ms for the whole of a
//! session whose guest was granted input, whether or not it can ask for a picture or send
//! anything, so a slow link or a still screen keeps the lease too. It lapses (about a second
//! without an RDXI packet) when the desktop thread itself takes no tick or input for over a
//! second, as one stalled inside a call does, and after the worker refused an input, which
//! disarms the lane until the guest's next input, so a guest holding a key or button past that
//! refusal lapses it too. The X11 input worker then expires itself before its Controller revokes
//! the lease, and until issue #769 is fixed the X11 desktop goes Failed for good (fault Input):
//! this session's input ends, and the host serves no further guest on it until it restarts.

use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant};

use rdx_guest::{ButtonPointer, Buttons, Motion, Picture, Pointer, Wheel};
use rdx_input::viewer::{parse_grant, EncodedPacket};
use rdx_input::{Action, Button, Edge, Grant, KeyTransition, PhysicalKey, Point};
use rdx_x11::{
    ButtonSet, CaptureOptions, Desktop, DesktopError, DesktopHandle, DesktopPhase, InPlace,
};

use crate::input_lane::{Armed, InputLane};
use crate::{DesktopFault, SharedDesktop};

/// The host video path drops a frame that took longer than 250 ms to arrive.
/// A full screen copied through the capture worker on a slow machine takes
/// longer than that, and the guest still needs the picture.
const FRAME_AGE: Duration = Duration::from_secs(1);
const X11_QUEUE_LIMIT: usize = 24;
const QUEUE_WAIT_LIMIT: Duration = Duration::from_millis(250);
const QUEUE_POLL_SLEEP: Duration = Duration::from_millis(2);

/// The capture and input workers re-exec this process. Call this before any other
/// work in `main`, including a write to stdout.
pub fn dispatch_capture_worker() -> Option<ExitCode> {
    rdx_x11::dispatch_worker()
}

pub struct X11Desktop {
    handle: DesktopHandle,
    lane: InputLane,
    /// The button set last handed to the worker in place under the lease the lane holds now.
    /// None when the worker may hold another: a new epoch (its revoke let go of everything), an
    /// input the worker refused, or a new session. The next set then goes whatever it is.
    held: Option<ButtonSet>,
    /// The lane's clock.
    started: Instant,
    logged_fault: bool,
    // Dropping it stops and reaps the capture and input workers, on the desktop thread.
    _desktop: Desktop,
}

impl X11Desktop {
    /// Starts the capture worker. A display that cannot be captured fails here, before a
    /// link is offered.
    pub fn start() -> Result<Self, DesktopFault> {
        let desktop = Desktop::start(CaptureOptions::default()).map_err(|error| {
            eprintln!("rdx x11 desktop start failed: {error}");
            DesktopFault::Failed
        })?;
        Ok(Self {
            handle: desktop.handle(),
            lane: InputLane::new(),
            held: None,
            started: Instant::now(),
            logged_fault: false,
            _desktop: desktop,
        })
    }

    fn drain_input_fault(&self) {
        if let Some(detail) = self.handle.take_input_fault() {
            eprintln!("rdx x11 input recovered: {detail}");
        }
    }

    fn wait_queue_room(&self, needed: usize) -> bool {
        if self.handle.queued_input() + needed <= X11_QUEUE_LIMIT
            && matches!(self.handle.phase(), DesktopPhase::Ready(_))
        {
            return true;
        }
        let deadline = Instant::now() + QUEUE_WAIT_LIMIT;
        while Instant::now() < deadline {
            if self.handle.failure().is_some() {
                return false;
            }
            if matches!(self.handle.phase(), DesktopPhase::Ready(_))
                && self.handle.queued_input() + needed <= X11_QUEUE_LIMIT
            {
                return true;
            }
            thread::sleep(QUEUE_POLL_SLEEP);
        }
        matches!(self.handle.phase(), DesktopPhase::Ready(_))
            && self.handle.queued_input() + needed <= X11_QUEUE_LIMIT
    }

    /// Arms the worker's lease under its newest grant, handing it the Reset when that makes
    /// one; whether the lease is armed. Every arming comes through here, so a new one always
    /// forgets the set the worker held. An input the worker refuses ends input, never the
    /// session; the worker reports a fault it cannot recover from through `failure`.
    fn arm(&mut self) -> bool {
        if !self.wait_queue_room(1) {
            self.unsent();
            return false;
        }
        let now = self.started.elapsed();
        let handle = &self.handle;
        match self.lane.arm(|| newest_grant(handle), now) {
            None => false,
            Some(Armed::Already) => true,
            Some(Armed::Now(reset)) => {
                self.held = None;
                self.enqueue([reset])
            }
        }
    }

    /// Hands the worker the packets of `actions` under the lease; whether they all went.
    fn send(&mut self, actions: &[Action]) -> bool {
        if !self.arm() {
            return false;
        }
        let now = self.started.elapsed();
        // Under the grant `arm` just armed, so no Reset is among them.
        match self.lane.send(|| None, actions, now) {
            Some(packets) => self.enqueue(packets),
            None => false,
        }
    }

    fn enqueue(&mut self, packets: impl IntoIterator<Item = EncodedPacket>) -> bool {
        self.drain_input_fault();
        let packets: Vec<EncodedPacket> = packets.into_iter().collect();
        if !self.wait_queue_room(packets.len()) {
            self.unsent();
            return false;
        }
        for packet in packets {
            if let Err(error) = self.handle.enqueue(packet.as_bytes()) {
                if error != DesktopError::NotReady {
                    eprintln!("rdx x11 input enqueue failed: {error}");
                }
                self.unsent();
                return false;
            }
        }
        true
    }

    /// Hands the worker pointer input to apply in place, under the lease `arm` armed.
    fn place(&mut self, actions: impl IntoIterator<Item = InPlace>) {
        self.drain_input_fault();
        let actions: Vec<InPlace> = actions.into_iter().collect();
        if actions.is_empty() {
            return;
        }
        if !self.wait_queue_room(actions.len()) {
            self.unsent();
            return;
        }
        for action in actions {
            if let Err(error) = self.handle.enqueue_in_place(action) {
                if error != DesktopError::NotReady {
                    eprintln!("rdx x11 input in_place enqueue failed: {error}");
                }
                self.unsent();
                return;
            }
            if let InPlace::Buttons(set) = action {
                self.held = Some(set);
            }
        }
    }

    /// Input that may not have reached the worker: the lane arms again and the set goes again.
    fn unsent(&mut self) {
        self.lane.unsent();
        self.held = None;
    }

    fn fault(&mut self) -> Result<(), DesktopFault> {
        self.drain_input_fault();
        match self.handle.failure() {
            Some(error) => {
                if !self.logged_fault {
                    self.logged_fault = true;
                    let detail = self
                        .handle
                        .failure_detail()
                        .unwrap_or_else(|| error.to_string());
                    eprintln!("rdx x11 desktop fault: {detail}");
                }
                Err(DesktopFault::Failed)
            }
            None => Ok(()),
        }
    }
}

/// The grant the worker published since it was last taken, if one is still live.
fn newest_grant(handle: &DesktopHandle) -> Option<Grant> {
    handle
        .take_grant()
        .and_then(|bytes| parse_grant(&bytes).ok())
}

impl SharedDesktop for X11Desktop {
    fn begin(&mut self) -> Result<(), DesktopFault> {
        self.fault()?;
        self.lane = InputLane::new();
        self.held = None;
        self.handle.channel_changed(true);
        Ok(())
    }

    fn picture(&mut self) -> Result<Option<Picture>, DesktopFault> {
        self.fault()?;
        let Some(frame) = self.handle.take_frame_within(FRAME_AGE).map_err(|error| {
            eprintln!("rdx x11 desktop frame fault: {error}");
            DesktopFault::Failed
        })?
        else {
            return Ok(None);
        };
        let (width, height) = frame.geometry().dimensions();
        Ok(Some(Picture {
            width,
            height,
            rgba: rgba_of(frame.pixels()),
        }))
    }

    /// Never reached: a desktop that applies the pointer is handed every pointer through
    /// [`pointer`](Self::pointer), so the session no longer calls this.
    fn point(&mut self, pointer: Pointer, size: (u16, u16)) -> Result<(), DesktopFault> {
        let point = Point {
            x: normalize(pointer.x, size.0),
            y: normalize(pointer.y, size.1),
        };
        let edge = if pointer.down { Edge::Down } else { Edge::Up };
        self.send(&[
            Action::Move(point),
            Action::Button {
                button: Button::Primary,
                edge,
                point,
            },
        ]);
        self.fault()
    }

    fn applies_keys(&self) -> bool {
        true
    }

    fn key(&mut self, key: PhysicalKey, transition: KeyTransition) -> Result<(), DesktopFault> {
        self.send(&[Action::Key { key, transition }]);
        self.fault()
    }

    fn applies_pointer(&self) -> bool {
        true
    }

    /// The pointer moves to its point as RDXI, which renews the lease, and its buttons change
    /// in place there.
    fn pointer(&mut self, pointer: ButtonPointer, size: (u16, u16)) -> Result<(), DesktopFault> {
        let point = Point {
            x: normalize(pointer.x, size.0),
            y: normalize(pointer.y, size.1),
        };
        if self.send(&[Action::Move(point)]) {
            let set = button_set(pointer.buttons);
            self.place(buttons_in_place(set, self.held));
        }
        self.fault()
    }

    /// Movement and buttons in place, which only arm the lease (the module's doc).
    fn motion(&mut self, motion: Motion) -> Result<(), DesktopFault> {
        if self.arm() {
            let actions = motion_in_place(motion, self.held);
            self.place(actions.into_iter().flatten());
        }
        self.fault()
    }

    fn wheel(&mut self, wheel: Wheel) -> Result<(), DesktopFault> {
        if self.arm() {
            self.place([InPlace::Wheel {
                horizontal: wheel.dx(),
                vertical: wheel.dy(),
            }]);
        }
        self.fault()
    }

    /// The lease of the guest's input is kept here, on every tick of a session whose guest was
    /// granted input (the module's doc).
    fn tick(&mut self) {
        self.drain_input_fault();
        let now = self.started.elapsed();
        let handle = &self.handle;
        if let Some(beat) = self.lane.heartbeat(|| newest_grant(handle), now) {
            self.enqueue([beat]);
        }
    }

    fn end(&mut self) {
        self.drain_input_fault();
        self.lane = InputLane::new();
        self.held = None;
        self.handle.channel_changed(false);
    }
}

fn rgba_of(bgra: &[u8]) -> Vec<u8> {
    let mut rgba = Vec::with_capacity(bgra.len());
    for pixel in bgra.as_chunks::<4>().0 {
        let alpha = if pixel[3] == 0 { 0xff } else { pixel[3] };
        rgba.extend_from_slice(&[pixel[2], pixel[1], pixel[0], alpha]);
    }
    rgba
}

fn normalize(pixel: u16, span: u16) -> u16 {
    if span <= 1 {
        return 0;
    }
    let span = u32::from(span - 1);
    let pixel = u32::from(pixel).min(span);
    let point = pixel.saturating_mul(65535).div_ceil(span);
    u16::try_from(point).unwrap_or(u16::MAX)
}

/// The worker's set of the buttons a guest holds: bit 0 primary, 1 secondary, 2 middle.
fn button_set(buttons: Buttons) -> ButtonSet {
    [
        (Buttons::PRIMARY, Button::Primary),
        (Buttons::SECONDARY, Button::Secondary),
        (Buttons::MIDDLE, Button::Middle),
    ]
    .into_iter()
    .filter(|(bit, _)| buttons.contains(*bit))
    .fold(ButtonSet::EMPTY, |set, (_, button)| set.with(button))
}

/// The set, unless it is what the worker holds already under the lease armed now: each
/// in-place action is a round trip through the worker, and a set between two movements keeps
/// the worker from adding them together.
fn buttons_in_place(set: ButtonSet, held: Option<ButtonSet>) -> Option<InPlace> {
    (held != Some(set)).then_some(InPlace::Buttons(set))
}

/// What a movement becomes in place, given the set last handed to the worker under the lease
/// armed now: its movement, unless it moves nothing, then its set, unless that is what the
/// worker holds already.
fn motion_in_place(motion: Motion, held: Option<ButtonSet>) -> [Option<InPlace>; 2] {
    let (dx, dy) = (motion.dx(), motion.dy());
    let movement = (dx, dy) != (0, 0);
    [
        movement.then_some(InPlace::MoveBy { dx, dy }),
        buttons_in_place(button_set(motion.buttons()), held),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A guest's button bits name the buttons they say: bit 1 is the secondary and bit 2 the
    /// middle, not the DOM's button numbers, where 1 is the middle.
    #[test]
    fn a_guests_button_bits_map_to_their_own_buttons() {
        let set = |bits| button_set(Buttons::new(bits).unwrap());
        let of = |buttons: &[Button]| {
            buttons
                .iter()
                .fold(ButtonSet::EMPTY, |set, button| set.with(*button))
        };
        assert_eq!(set(0), ButtonSet::EMPTY);
        assert_eq!(set(0b001), of(&[Button::Primary]));
        assert_eq!(set(0b010), of(&[Button::Secondary]));
        assert_eq!(set(0b100), of(&[Button::Middle]));
        assert_eq!(
            set(0b111),
            of(&[Button::Primary, Button::Secondary, Button::Middle])
        );
    }

    /// A movement's set goes to the worker only when it is not what the worker holds under this
    /// lease, so movements with a button held stay movements the worker can add together; one
    /// of nothing is no movement, which is how a button changes while the pointer is locked and
    /// how a session lets go at its end.
    #[test]
    fn a_movement_hands_on_its_set_only_when_the_worker_does_not_hold_it() {
        let right = ButtonSet::EMPTY.with(Button::Secondary);
        let none = ButtonSet::EMPTY;
        let motion = |dx, dy, bits| Motion::new(dx, dy, Buttons::new(bits).unwrap()).unwrap();
        let drag = Some(InPlace::MoveBy { dx: 5, dy: -3 });
        let hold = |set| Some(InPlace::Buttons(set));
        for (motion, sent, want) in [
            (motion(5, -3, 0b010), None, [drag, hold(right)]),
            (motion(5, -3, 0b010), Some(right), [drag, None]),
            (motion(5, -3, 0b010), Some(none), [drag, hold(right)]),
            (motion(0, 0, 0b010), Some(none), [None, hold(right)]),
            (motion(0, 0, 0), Some(right), [None, hold(none)]),
            (motion(0, 0, 0), Some(none), [None, None]),
        ] {
            assert_eq!(
                motion_in_place(motion, sent),
                want,
                "{motion:?} after {sent:?}"
            );
        }
    }
}
