//! What a Windows host's input worker did with its session's input, by kind and fate: counts
//! only, never a key's value, a scancode or a position. The host writes one line of these at
//! the end of a session (the Windows host design, "The input log").

/// How many events of one kind were received, sent, refused by Windows and kept from a
/// higher-integrity window.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EventCounts {
    /// Events the input worker received from the session, after the lane and its queue.
    pub received: u64,
    /// Events handed to `SendInput`. This includes a refusal and one Windows kept from a
    /// higher-integrity window: both were sent. Host-posted releases count too, so it can be
    /// larger than `received`.
    pub sent: u64,
    /// Events `SendInput` refused.
    pub refused: u64,
    /// Events `SendInput` took for a window that runs with more rights than the host, so
    /// Windows kept them from it (User Interface Privilege Isolation).
    pub kept: u64,
}

/// One session's input counts, one entry for each kind of event the wire carries.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct InputTally {
    pub key: EventCounts,
    pub button: EventCounts,
    pub moves: EventCounts,
    pub wheel: EventCounts,
}

impl EventCounts {
    /// Adds another worker's counts to this session's, saturating rather than wrapping: a
    /// session's line is a report, never a source of a wrong count.
    pub fn add(&mut self, other: Self) {
        self.received = self.received.saturating_add(other.received);
        self.sent = self.sent.saturating_add(other.sent);
        self.refused = self.refused.saturating_add(other.refused);
        self.kept = self.kept.saturating_add(other.kept);
    }

    /// Refused and kept events together, the number of input events that did not reach the
    /// window they were for.
    pub fn refused_total(&self) -> u64 {
        self.refused.saturating_add(self.kept)
    }
}

impl InputTally {
    /// Adds another worker's counts to this session's.
    pub fn add(&mut self, other: Self) {
        self.key.add(other.key);
        self.button.add(other.button);
        self.moves.add(other.moves);
        self.wheel.add(other.wheel);
    }

    /// Every event Windows refused or kept from a higher-integrity window.
    pub fn refused_total(&self) -> u64 {
        self.key
            .refused_total()
            .saturating_add(self.button.refused_total())
            .saturating_add(self.moves.refused_total())
            .saturating_add(self.wheel.refused_total())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counts(received: u64, sent: u64, refused: u64, kept: u64) -> EventCounts {
        EventCounts {
            received,
            sent,
            refused,
            kept,
        }
    }

    /// A session's total is the sum of every worker bound during it, and one worker's counts
    /// never stand in for another's: a display change replaces the worker, and the line must
    /// cover the whole session.
    #[test]
    fn a_sessions_totals_add_what_each_worker_counted() {
        let mut tally = InputTally {
            key: counts(3, 2, 1, 0),
            ..InputTally::default()
        };
        tally.add(InputTally {
            key: counts(4, 3, 0, 1),
            button: counts(1, 1, 0, 0),
            wheel: counts(2, 2, 0, 0),
            ..InputTally::default()
        });
        assert_eq!(tally.key, counts(7, 5, 1, 1));
        assert_eq!(tally.button, counts(1, 1, 0, 0));
        assert_eq!(tally.moves, EventCounts::default());
        assert_eq!(tally.wheel, counts(2, 2, 0, 0));
    }

    /// Refused and kept are both failures to deliver, and each kind contributes its own: a
    /// log that dropped either would say input arrived when it did not.
    #[test]
    fn refused_and_kept_together_are_the_events_that_did_not_land() {
        let tally = InputTally {
            key: counts(5, 5, 2, 1),
            button: counts(4, 4, 0, 3),
            moves: counts(9, 9, 0, 0),
            wheel: counts(2, 2, 1, 0),
        };
        assert_eq!(tally.key.refused_total(), 3);
        assert_eq!(tally.refused_total(), 7);
    }
}
