//! When each drawn picture is reported presented, from GDK's frame clock.
//!
//! A picture is drawn into a frame of the clock; once that frame's timings are complete the
//! picture is reported with the time it was drawn and, where the compositor said, the time
//! it reached the glass. A frame whose timings do not complete within a few frames (a hidden
//! window, a compositor that says nothing) is still reported, with the glass unknown, so the
//! core never waits on the compositor. Reports keep the order pictures were drawn in.

use std::collections::VecDeque;

/// How many frames of the clock a drawn picture waits for its timings at most.
pub const MAX_WAIT_FRAMES: i64 = 4;

/// A picture drawn into frame `counter` of the clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Drawn {
    pub counter: i64,
    pub attempt: u32,
    pub frame_id: u32,
    /// When it was drawn, on the core's clock.
    pub drawn_us: i64,
}

/// A frame's timings as GDK gives them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timings {
    pub is_complete: bool,
    /// When the frame reached the glass, on the monotonic clock; 0 where nobody said.
    pub presentation_us: i64,
}

/// One `presented(frame_id, presented_us, glass_us)` report of `attempt`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Presented {
    pub attempt: u32,
    pub frame_id: u32,
    pub presented_us: i64,
    pub glass_us: i64,
}

#[derive(Default)]
pub struct PresentLog {
    pending: VecDeque<Drawn>,
}

impl PresentLog {
    pub fn drawn(&mut self, drawn: Drawn) {
        self.pending.push_back(drawn);
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// The reports due at frame `current` of the clock; `timings` gives a frame's, or None
    /// where the clock no longer keeps them.
    pub fn settle(
        &mut self,
        current: i64,
        timings: impl Fn(i64) -> Option<Timings>,
    ) -> Vec<Presented> {
        let mut reports = Vec::new();
        while let Some(drawn) = self.pending.front().copied() {
            let glass_us = match timings(drawn.counter) {
                Some(timings) if timings.is_complete => timings.presentation_us.max(0),
                Some(_) if current - drawn.counter < MAX_WAIT_FRAMES => break,
                Some(_) | None => 0,
            };
            self.pending.pop_front();
            reports.push(Presented {
                attempt: drawn.attempt,
                frame_id: drawn.frame_id,
                presented_us: drawn.drawn_us,
                glass_us,
            });
        }
        reports
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drawn(counter: i64, frame_id: u32) -> Drawn {
        Drawn {
            counter,
            attempt: 2,
            frame_id,
            drawn_us: 1_000 * counter,
        }
    }

    fn presented(frame_id: u32, presented_us: i64, glass_us: i64) -> Presented {
        Presented {
            attempt: 2,
            frame_id,
            presented_us,
            glass_us,
        }
    }

    #[test]
    fn a_picture_is_reported_when_its_frame_completes_or_after_four_frames() {
        let mut log = PresentLog::default();
        log.drawn(drawn(10, 1));
        log.drawn(drawn(11, 2));
        log.drawn(drawn(12, 3));
        let timings = |counter: i64| match counter {
            10 => Some(Timings {
                is_complete: true,
                presentation_us: 10_500,
            }),
            11 => Some(Timings {
                is_complete: false,
                presentation_us: 0,
            }),
            12 => Some(Timings {
                is_complete: true,
                presentation_us: 0,
            }),
            _ => None,
        };
        // Frame 12 completed, but 11 has not: reports keep their order.
        assert_eq!(log.settle(13, timings), [presented(1, 10_000, 10_500)]);
        assert_eq!(log.settle(14, timings), []);
        assert_eq!(
            log.settle(15, timings),
            [presented(2, 11_000, 0), presented(3, 12_000, 0)],
            "frame 11 waited four frames; a complete frame with no glass time says 0"
        );
        assert!(log.is_empty());

        // A frame the clock forgot is reported at once, its glass unknown.
        log.drawn(drawn(20, 4));
        assert_eq!(log.settle(21, |_| None), [presented(4, 20_000, 0)]);
    }
}
