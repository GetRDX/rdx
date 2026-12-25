//! What a session hands its desktop thread from its guest, and what waits while the desktop's
//! queue is full.

use std::collections::VecDeque;

use rdx_guest::{Buttons, Motion};
use tokio::sync::mpsc::{self, error::TrySendError};

use super::{summary::Tally, Command, Movement};

/// The desktop thread has gone: the queue to it is closed.
pub(super) struct DesktopGone;

/// What a session hands its desktop thread from its guest, in the order the guest sent it. What
/// the desktop's queue has no room for waits here, and everything after it waits behind it, so
/// nothing passes it. At most two commands wait: the session reads its guest while nothing
/// waits, or while all that waits is one movement that takes adds, and stops reading otherwise
/// until there is room. So a desktop that falls behind a stream of movement does not hold the
/// guest's other words (its shown frames among them) behind that stream, and nothing is dropped
/// while the session lasts.
#[derive(Default)]
pub(super) struct ToDesktop {
    waiting: VecDeque<Command>,
    /// The last command waiting is a movement that changes no button, into which a movement of
    /// the same buttons may be added.
    takes_adds: bool,
    /// The buttons the guest holds as the session last handed them on or queued them.
    buttons: Buttons,
}

impl ToDesktop {
    /// Whether the session reads its guest's next message, which can add at most one command to
    /// those waiting.
    pub(super) fn is_reading(&self) -> bool {
        match self.waiting.len() {
            0 => true,
            1 => self.takes_adds,
            _ => false,
        }
    }

    /// Whether the session may read the next L4 datagram lane event on hosts without a direct
    /// input channel (Windows/X11). Coupled to [`Self::is_reading`] so every ACKed reliable item
    /// in one `INPUT` datagram (up to 16) fits in `waiting` without silent drops, `waiting` stays
    /// strictly bounded, and once `waiting` drains back to empty, `open_media()` (fairly polled
    /// in `select!`) always gets a turn alongside datagrams.
    pub(super) fn can_accept_reliable(&self) -> bool {
        self.is_reading()
    }

    /// Whether `buttons` presses or releases any button relative to the last handed-on state.
    pub(super) fn changes_buttons(&self, buttons: Buttons) -> bool {
        buttons != self.buttons
    }

    pub(super) fn is_waiting(&self) -> bool {
        !self.waiting.is_empty()
    }

    /// The command that waited longest, for the room the queue now has.
    pub(super) fn next(&mut self) -> Option<Command> {
        let next = self.waiting.pop_front();
        if self.waiting.is_empty() {
            self.takes_adds = false;
        }
        next
    }

    /// Hands `command` to the desktop's queue, or keeps it behind what waits already: it never
    /// passes a command that waits.
    pub(super) fn hand_on(
        &mut self,
        commands: &mpsc::Sender<Command>,
        command: Command,
    ) -> Result<(), DesktopGone> {
        self.queue(commands, command, false)
    }

    /// Best-effort non-blocking handoff for pure hover/drag datagram pointer moves (no button
    /// edge) on hosts without a direct input channel (Windows/X11). Never pushes into
    /// `self.waiting` so hover floods can neither grow `waiting` nor pause `is_reading()` /
    /// `can_accept_reliable()`. Reliable discrete datagram inputs (`Key`, `Wheel`, button edges)
    /// must use [`Self::hand_on`] instead so an already-ACKed input is never silently dropped.
    /// Returns `Ok(true)` if handed to `commands`, `Ok(false)` if dropped under backpressure.
    pub(super) fn hand_on_datagram_hover(
        &mut self,
        commands: &mpsc::Sender<Command>,
        command: Command,
    ) -> Result<bool, DesktopGone> {
        if !self.waiting.is_empty() {
            return Ok(false);
        }
        match commands.try_send(command) {
            Ok(()) => Ok(true),
            Err(TrySendError::Full(_)) => Ok(false),
            Err(TrySendError::Closed(_)) => Err(DesktopGone),
        }
    }

    /// [`hand_on`](Self::hand_on), saying whether `command`, should it wait, takes adds.
    fn queue(
        &mut self,
        commands: &mpsc::Sender<Command>,
        command: Command,
        takes_adds: bool,
    ) -> Result<(), DesktopGone> {
        let command = if self.waiting.is_empty() {
            match commands.try_send(command) {
                Ok(()) => return Ok(()),
                Err(TrySendError::Full(command)) => command,
                Err(TrySendError::Closed(_)) => return Err(DesktopGone),
            }
        } else {
            command
        };
        self.waiting.push_back(command);
        self.takes_adds = takes_adds;
        Ok(())
    }

    /// Counts the buttons that `buttons`, handed on now, holds down that were up before.
    pub(super) fn hold(&mut self, buttons: Buttons, tally: &mut Tally) {
        tally.pressed(self.buttons, buttons);
        self.buttons = buttons;
    }

    /// Hands on, or keeps, a movement from the guest; whether it was added into one that waits.
    /// A movement means "move, then hold these buttons", so it is added only into a waiting
    /// movement of the same buttons that changes none itself (its buttons are those handed on
    /// before it): added into one that changes a button, it would move that press or release to
    /// after itself. A sum past what `i32` holds waits as a movement of its own.
    pub(super) fn move_by(
        &mut self,
        commands: &mpsc::Sender<Command>,
        motion: Motion,
        tally: &mut Tally,
    ) -> Result<bool, DesktopGone> {
        let changes_none = motion.buttons() == self.buttons;
        self.hold(motion.buttons(), tally);
        let (dx, dy) = (i32::from(motion.dx()), i32::from(motion.dy()));
        if let (true, Some(Command::Motion(tail))) = (self.takes_adds, self.waiting.back_mut()) {
            let sum = tail.dx.checked_add(dx).zip(tail.dy.checked_add(dy));
            if let (true, Some((dx, dy))) = (tail.buttons == motion.buttons(), sum) {
                (tail.dx, tail.dy) = (dx, dy);
                return Ok(true);
            }
        }
        let buttons = motion.buttons();
        let movement = Command::Motion(Movement { dx, dy, buttons });
        self.queue(commands, movement, changes_none)?;
        Ok(false)
    }

    /// Handoff for L4 datagram `Motion` on hosts without a direct input channel (Windows/X11):
    /// button-changing motions are reliable and queued via [`Self::move_by`] (never silently
    /// dropped once ACKed), while pure no-button-change moves coalesce into a compatible waiting
    /// movement or send directly to `commands` without growing `self.waiting`.
    pub(super) fn move_by_datagram(
        &mut self,
        commands: &mpsc::Sender<Command>,
        motion: Motion,
        tally: &mut Tally,
    ) -> Result<bool, DesktopGone> {
        if motion.buttons() != self.buttons {
            return self.move_by(commands, motion, tally);
        }
        let (dx, dy) = (i32::from(motion.dx()), i32::from(motion.dy()));
        if let (true, Some(Command::Motion(tail))) = (self.takes_adds, self.waiting.back_mut()) {
            let sum = tail.dx.checked_add(dx).zip(tail.dy.checked_add(dy));
            if let (true, Some((dx, dy))) = (tail.buttons == motion.buttons(), sum) {
                (tail.dx, tail.dy) = (dx, dy);
                return Ok(true);
            }
        }
        if !self.waiting.is_empty() {
            return Ok(false);
        }
        let buttons = motion.buttons();
        let movement = Command::Motion(Movement { dx, dy, buttons });
        match commands.try_send(movement) {
            Ok(()) => Ok(false),
            Err(TrySendError::Full(_)) => Ok(false),
            Err(TrySendError::Closed(_)) => Err(DesktopGone),
        }
    }
}

#[cfg(test)]
mod tests {
    use rdx_guest::MAX_MOTION;

    use super::*;

    fn moved(dx: i16, dy: i16, bits: u8) -> Motion {
        let buttons = Buttons::new(bits).expect("buttons");
        Motion::new(dx, dy, buttons).expect("within MAX_MOTION")
    }

    /// What the desktop's queue holds next, as a movement: its sums and its buttons.
    fn taken(desktop: &mut mpsc::Receiver<Command>) -> (i32, i32, u8) {
        match desktop.try_recv() {
            Ok(Command::Motion(movement)) => (movement.dx, movement.dy, movement.buttons.bits()),
            _ => panic!("a movement"),
        }
    }

    /// Moves what waits longest into the room the desktop just made.
    fn make_room(to: &mut ToDesktop, commands: &mpsc::Sender<Command>) {
        let command = to.next().expect("a command waits");
        assert!(commands.try_send(command).is_ok(), "the room was made");
    }

    /// A waiting movement that presses or lets go of a button takes no adds, so the session reads
    /// nothing more while it waits, even once it waits alone: a movement after it can never be
    /// added in before its press. A waiting movement that changes no button takes adds of its own
    /// buttons only, and stops taking them where the sum would leave `i32`.
    #[test]
    fn only_a_waiting_movement_that_changes_no_button_takes_adds() {
        let (commands, mut desktop) = mpsc::channel(1);
        let mut to = ToDesktop::default();
        let mut tally = Tally::default();
        let mut move_by = |to: &mut ToDesktop, motion| {
            to.move_by(&commands, motion, &mut tally)
                .unwrap_or_else(|_| panic!("the desktop's queue is open"))
        };
        assert!(!move_by(&mut to, moved(1, 0, 0)), "the queue's one place");
        assert!(!move_by(&mut to, moved(0, 0, 0b010)), "a press waits");
        assert!(to.is_waiting() && !to.is_reading());
        assert_eq!(taken(&mut desktop), (1, 0, 0));
        make_room(&mut to, &commands);
        assert!(!to.is_waiting() && to.is_reading());
        assert_eq!(taken(&mut desktop), (0, 0, 0b010));

        assert!(
            !move_by(&mut to, moved(0, 5, 0b010)),
            "the queue's place again"
        );
        assert!(
            !move_by(&mut to, moved(0, 5, 0b010)),
            "a movement of the held button"
        );
        assert!(to.is_reading(), "it changes no button, so it takes adds");
        assert!(move_by(&mut to, moved(-2, 5, 0b010)), "added");
        assert!(
            !move_by(&mut to, moved(0, 0, 0)),
            "a release waits behind it"
        );
        assert!(!to.is_reading());
        assert_eq!(taken(&mut desktop), (0, 5, 0b010));
        make_room(&mut to, &commands);
        assert_eq!(taken(&mut desktop), (-2, 10, 0b010));
        make_room(&mut to, &commands);
        assert!(to.is_reading(), "nothing waits");
        assert_eq!(taken(&mut desktop), (0, 0, 0));

        assert!(!move_by(&mut to, moved(1, 0, 0)), "the queue's place again");
        let most = moved(MAX_MOTION, 0, 0);
        let adds = i32::MAX / i32::from(MAX_MOTION);
        for _ in 0..adds {
            move_by(&mut to, most);
        }
        assert!(to.is_reading(), "{adds} fit within i32");
        assert!(!move_by(&mut to, most), "past i32 it waits as its own");
        assert!(!to.is_reading());
        let sum = i32::from(MAX_MOTION) * adds;
        assert_eq!(taken(&mut desktop), (1, 0, 0));
        make_room(&mut to, &commands);
        assert_eq!(taken(&mut desktop), (sum, 0, 0));
        make_room(&mut to, &commands);
        assert_eq!(taken(&mut desktop), (i32::from(MAX_MOTION), 0, 0));
    }

    /// H23: pure hover L4 datagram moves on hosts without a direct input channel (Windows/X11)
    /// never grow `ToDesktop::waiting` or pause `is_reading()` / `can_accept_reliable()`, while
    /// button-changing `Motion` edges remain reliable (never silently dropped) and pause
    /// `can_accept_reliable()` until `waiting` drains so `waiting` stays strictly bounded.
    #[test]
    fn datagram_hover_never_grows_waiting_while_button_edge_motion_is_preserved() {
        let (commands, mut desktop) = mpsc::channel(1);
        let mut to = ToDesktop::default();
        let mut tally = Tally::default();

        // First datagram command fills the 1-slot desktop channel cleanly.
        assert_eq!(
            to.hand_on_datagram_hover(&commands, Command::Wake).ok(),
            Some(true)
        );
        // Flood of 1,000 pure hover moves while desktop is full drops cleanly without pushing into
        // `waiting` or clearing `is_reading()` / `can_accept_reliable()`.
        for _ in 0..1_000 {
            assert_eq!(
                to.hand_on_datagram_hover(&commands, Command::Wake).ok(),
                Some(false)
            );
            assert_eq!(
                to.move_by_datagram(&commands, moved(4, -2, 0), &mut tally)
                    .ok(),
                Some(false)
            );
            assert!(to.is_reading(), "stream open_media() must never be starved");
            assert!(
                to.can_accept_reliable(),
                "pure hover must not gate datagram lane"
            );
            assert!(!to.is_waiting(), "waiting queue must remain empty");
        }

        // Button-changing Motion edges (press + release) are NEVER dropped even when `commands` is
        // full and `waiting` already holds an earlier command, and pause `can_accept_reliable()`
        // until drained.
        assert_eq!(
            to.move_by_datagram(&commands, moved(2, -1, 0b001), &mut tally)
                .ok(),
            Some(false)
        );
        assert!(!to.can_accept_reliable());
        assert_eq!(
            to.move_by_datagram(&commands, moved(3, 0, 0), &mut tally)
                .ok(),
            Some(false)
        );
        assert_eq!(to.waiting.len(), 2);

        // Drain initial filler + both button-edge motions in causal order.
        assert!(matches!(desktop.try_recv(), Ok(Command::Wake)));
        make_room(&mut to, &commands);
        assert_eq!(taken(&mut desktop), (2, -1, 0b001));
        assert!(!to.can_accept_reliable(), "must drain to empty first");
        make_room(&mut to, &commands);
        assert_eq!(taken(&mut desktop), (3, 0, 0));
        assert!(
            to.is_reading() && to.can_accept_reliable(),
            "both stream reading and datagram intake reopen together once drained"
        );

        // Closed desktop channel still propagates DesktopGone.
        drop(desktop);
        assert!(to.hand_on_datagram_hover(&commands, Command::Wake).is_err());
        assert!(to
            .move_by_datagram(&commands, moved(1, 0, 0), &mut tally)
            .is_err());
    }
}
