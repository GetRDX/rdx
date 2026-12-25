use rdx_guest::Pointer;
use std::collections::VecDeque;
use std::time::Duration;
use tokio::time::Instant;

/// The least time between two hover moves sent (~60 Hz).
const MOVE_EVERY: Duration = Duration::from_millis(16);
/// The least time between two active-drag moves sent while a button is held (~125 Hz).
const MOVE_DRAG_EVERY: Duration = Duration::from_millis(8);

#[derive(Clone, Copy)]
enum Out {
    Move(Pointer),
    /// A press or a release.
    Change(Pointer),
}

/// What the connection does next with the pointer.
pub(super) enum Next {
    /// Send this now. `is_move` says whether it was a move, which starts the wait for the next.
    Send {
        pointer: Pointer,
        is_move: bool,
    },
    /// A move waits until then.
    Wait(Instant),
    Empty,
}

/// The pointers the shell gave that are not sent yet.
#[derive(Default)]
pub(super) struct Outbox {
    queue: VecDeque<Out>,
    /// The button as the last pointer queued has it.
    down: bool,
}

impl Outbox {
    pub(super) fn push(&mut self, pointer: Pointer) {
        if pointer.down == self.down {
            match self.queue.back_mut() {
                Some(Out::Move(waiting)) => *waiting = pointer,
                _ => self.queue.push_back(Out::Move(pointer)),
            }
            return;
        }
        while matches!(self.queue.back(), Some(Out::Move(_))) {
            self.queue.pop_back();
        }
        self.queue.push_back(Out::Change(pointer));
        self.down = pointer.down;
    }

    /// The next pointer to send at `now`, the last move having gone out at `last_move`.
    pub(super) fn take(&mut self, now: Instant, last_move: Option<Instant>) -> Next {
        let Some(&first) = self.queue.front() else {
            return Next::Empty;
        };
        let (pointer, is_move) = match first {
            Out::Change(pointer) => (pointer, false),
            Out::Move(pointer) => {
                let cadence = if pointer.down {
                    MOVE_DRAG_EVERY
                } else {
                    MOVE_EVERY
                };
                match last_move.map(|sent| sent + cadence) {
                    Some(due) if now < due => return Next::Wait(due),
                    _ => (pointer, true),
                }
            }
        };
        self.queue.pop_front();
        Next::Send { pointer, is_move }
    }

    /// What is still to be sent when the guest leaves: its presses and releases, in order. Its
    /// moves are dropped.
    pub(super) fn changes(&mut self) -> Vec<Pointer> {
        self.queue
            .drain(..)
            .filter_map(|out| match out {
                Out::Change(pointer) => Some(pointer),
                Out::Move(_) => None,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn motion_starts_now_and_coalesces_until_sixteen_milliseconds() {
        let mut out = Outbox::default();
        let now = Instant::now();
        let first = Pointer {
            x: 1,
            y: 1,
            down: false,
        };
        out.push(first);
        assert!(
            matches!(out.take(now, None), Next::Send { pointer, is_move: true } if pointer == first)
        );
        out.push(Pointer { x: 2, ..first });
        let newest = Pointer { x: 3, ..first };
        out.push(newest);
        assert!(matches!(
            out.take(now + Duration::from_millis(15), Some(now)),
            Next::Wait(due) if due == now + Duration::from_millis(16)
        ));
        assert!(matches!(
            out.take(now + Duration::from_millis(16), Some(now)),
            Next::Send { pointer, is_move: true } if pointer == newest
        ));
        assert!(matches!(
            out.take(now + Duration::from_millis(32), Some(now)),
            Next::Empty
        ));
    }

    #[test]
    fn active_drag_moves_coalesce_at_eight_milliseconds() {
        let mut out = Outbox::default();
        let now = Instant::now();
        let down = Pointer {
            x: 10,
            y: 10,
            down: true,
        };
        out.push(down);
        assert!(
            matches!(out.take(now, None), Next::Send { pointer, is_move: false } if pointer == down)
        );
        let drag1 = Pointer {
            x: 12,
            y: 12,
            down: true,
        };
        let drag2 = Pointer {
            x: 15,
            y: 18,
            down: true,
        };
        out.push(drag1);
        out.push(drag2);
        assert!(matches!(
            out.take(now + Duration::from_millis(7), Some(now)),
            Next::Wait(due) if due == now + Duration::from_millis(8)
        ));
        assert!(matches!(
            out.take(now + Duration::from_millis(8), Some(now)),
            Next::Send { pointer, is_move: true } if pointer == drag2
        ));
    }
}
