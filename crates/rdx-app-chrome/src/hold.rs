//! How long a placeholder or a spinner waits before it appears, and how long it stays once it
//! has. A value that arrives inside the wait is drawn at once. One that arrives after the
//! placeholder is up stays behind it until the placeholder has been up for the same wait, so a
//! cached answer does not flash a bar and a slow one does not flicker.
//!
//! The clock is the caller's. Nothing here reads the wall clock, and nothing waits.

/// How long a wait must last before its placeholder is drawn, and how long that placeholder
/// then stays.
pub const HOLD_MS: u64 = 300;

/// What to draw for one read at one moment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cue {
    Ready,
    /// Still inside the wait. Keep the answer's space and draw neither a bar nor a result.
    Hidden,
    /// Draw the placeholder or the spinner.
    Shown,
}

/// One read's wait. Two reads keep two of these, so a slow one does not hold the others.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Hold {
    started_ms: Option<u64>,
    shown_ms: Option<u64>,
}

impl Hold {
    /// The wait started at `now_ms`. A later call while one is already running leaves it.
    pub fn begin(&mut self, now_ms: u64) {
        if self.started_ms.is_none() {
            self.started_ms = Some(now_ms);
        }
    }

    /// A new wait, dropping one that already ran.
    pub fn restart(&mut self, now_ms: u64) {
        *self = Hold {
            started_ms: Some(now_ms),
            shown_ms: None,
        };
    }

    /// What to draw. `waiting` is that this read has no answer yet.
    pub fn cue(&mut self, waiting: bool, now_ms: u64) -> Cue {
        if !waiting {
            if let Some(shown) = self.shown_ms {
                if now_ms.saturating_sub(shown) < HOLD_MS {
                    return Cue::Shown;
                }
            }
            *self = Hold::default();
            return Cue::Ready;
        }
        let started = *self.started_ms.get_or_insert(now_ms);
        if now_ms.saturating_sub(started) < HOLD_MS {
            return Cue::Hidden;
        }
        self.shown_ms.get_or_insert(now_ms);
        Cue::Shown
    }

    /// How many milliseconds from `now_ms` until [`Self::cue`] would change, so a window can
    /// wake once. None when nothing about this read will change until the answer does.
    pub fn due(&self, waiting: bool, now_ms: u64) -> Option<u64> {
        let started = if waiting {
            self.started_ms?
        } else {
            return self.shown_ms.and_then(|shown| {
                let elapsed = now_ms.saturating_sub(shown);
                (elapsed < HOLD_MS).then(|| HOLD_MS - elapsed)
            });
        };
        let elapsed = now_ms.saturating_sub(started);
        (elapsed < HOLD_MS).then(|| HOLD_MS - elapsed)
    }

    /// How long until `limit_ms` from the start, while `waiting`. None once that limit has
    /// passed, or when this read is not waiting. [`Self::due`] stays the placeholder's wake.
    pub fn until(&self, waiting: bool, now_ms: u64, limit_ms: u64) -> Option<u64> {
        if !waiting {
            return None;
        }
        let started = self.started_ms?;
        let elapsed = now_ms.saturating_sub(started);
        (elapsed < limit_ms).then(|| limit_ms - elapsed)
    }

    /// The read is still waiting and `limit_ms` has passed since it started.
    pub fn past(&self, waiting: bool, now_ms: u64, limit_ms: u64) -> bool {
        waiting
            && self
                .started_ms
                .is_some_and(|started| now_ms.saturating_sub(started) >= limit_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_inside_the_wait_is_drawn_at_once() {
        let mut hold = Hold::default();
        assert_eq!(hold.cue(true, 0), Cue::Hidden);
        assert_eq!(hold.due(true, 0), Some(HOLD_MS));
        assert_eq!(hold.cue(true, HOLD_MS - 1), Cue::Hidden);
        assert_eq!(hold.cue(false, HOLD_MS - 1), Cue::Ready);
        assert_eq!(hold.cue(false, HOLD_MS - 1), Cue::Ready);
        assert_eq!(hold.due(false, HOLD_MS - 1), None);
    }

    #[test]
    fn a_placeholder_stays_up_for_the_wait_after_it_appears() {
        let mut hold = Hold::default();
        hold.begin(0);
        assert_eq!(hold.cue(true, HOLD_MS - 1), Cue::Hidden);
        assert_eq!(hold.cue(true, HOLD_MS), Cue::Shown);
        assert_eq!(hold.due(true, HOLD_MS), None);
        assert_eq!(hold.cue(false, HOLD_MS), Cue::Shown);
        assert_eq!(hold.due(false, HOLD_MS), Some(HOLD_MS));
        assert_eq!(hold.cue(false, HOLD_MS + HOLD_MS - 1), Cue::Shown);
        assert_eq!(hold.cue(false, HOLD_MS + HOLD_MS), Cue::Ready);
    }

    #[test]
    fn a_wait_that_has_passed_the_hold_has_no_further_wake() {
        let mut hold = Hold::default();
        hold.begin(0);
        assert_eq!(hold.cue(true, HOLD_MS), Cue::Shown);
        assert_eq!(hold.due(true, HOLD_MS), None);
        assert_eq!(hold.due(true, HOLD_MS + 1), None);
    }

    #[test]
    fn a_placeholder_that_has_stayed_its_wait_has_no_further_wake() {
        let mut hold = Hold::default();
        hold.begin(0);
        assert_eq!(hold.cue(true, HOLD_MS), Cue::Shown);
        assert_eq!(hold.cue(false, HOLD_MS), Cue::Shown);
        assert_eq!(hold.due(false, HOLD_MS + HOLD_MS), None);
        assert_eq!(hold.due(false, HOLD_MS + HOLD_MS + 1), None);
    }

    #[test]
    fn two_waits_resolve_on_their_own_clocks() {
        let mut list = Hold::default();
        let mut links = Hold::default();
        list.begin(0);
        assert_eq!(list.cue(true, HOLD_MS), Cue::Shown);
        assert_eq!(links.cue(false, HOLD_MS), Cue::Ready);
        assert_eq!(list.cue(true, HOLD_MS), Cue::Shown);
        assert_eq!(links.cue(false, HOLD_MS + 5), Cue::Ready);
    }
}
