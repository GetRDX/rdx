//! What the capture worker does when desktop duplication is lost during a Direct session
//! (docs/superpowers/specs/2026-10-11-windows-direct-host-design.md, section 4.3).
//!
//! A display mode change, the lock screen and the secure desktop all end a duplication. The
//! worker recreates it: at once when the input desktop is the default one, and every
//! [`RETRY`] while it is not (the encoder keeps repeating the last picture meanwhile). Only a
//! duplication that cannot be recreated on the default desktop for [`DEADLINE`] ends the
//! capture.
//!
//! While a Direct encoder is attached, a duplication that missed a change a GDI look saw is
//! recreated too, since capture never leaves for GDI while an encoder is attached. Each new
//! duplication starts with a picture of the desktop whatever it does after (its first frame, or
//! a GDI look's picture while it delivers none), so only a change it then reports by itself
//! shows that it works; one that keeps missing changes ends the capture at [`DEADLINE`].

use crate::DesktopError;
use std::time::{Duration, Instant};

/// How often a lost duplication is tried again.
pub(crate) const RETRY: Duration = Duration::from_millis(250);

/// How long recreation may keep failing on the default desktop before the capture ends.
pub(crate) const DEADLINE: Duration = Duration::from_secs(30);

/// How one attempt to recreate duplication ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Attempt {
    Recreated,
    /// The input desktop is not the default one (lock screen, secure desktop) or the
    /// session is not the active one: nothing was tried.
    DesktopNotShared,
    /// The desktop is shared and duplication could not be made.
    Failed,
    /// The primary display now exceeds the frame bound.
    TooLarge,
}

impl Attempt {
    /// The native `rdx_capture_recover` answer: 0 recreated, 1 desktop not shared, 4 display
    /// too large, anything else a failure.
    pub(crate) fn from_native(code: i32) -> Self {
        match code {
            0 => Self::Recreated,
            1 => Self::DesktopNotShared,
            4 => Self::TooLarge,
            _ => Self::Failed,
        }
    }

    /// The native answer of a recovery onto a selected output (the display-switch design,
    /// section 5, "Windows"): one that cannot be made, that is gone, on another adapter or now
    /// over the frame bound, is a failure, which the session's switch answers by showing
    /// another output. Only the primary's own bound ends the capture.
    pub(crate) fn from_native_selected(code: i32) -> Self {
        match Self::from_native(code) {
            Self::TooLarge => Self::Failed,
            attempt => attempt,
        }
    }
}

/// What the worker does next.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Next {
    Resume,
    RetryAfter(Duration),
    End(DesktopError),
}

#[derive(Default)]
pub(crate) struct Recovery {
    failing_since: Option<Instant>,
    /// Duplication was recreated and has delivered no frame since.
    is_unproven: bool,
    /// Since when duplication has been recreated for changes it missed, with no change
    /// reported by itself in between.
    missing_since: Option<Instant>,
}

impl Recovery {
    /// A frame arrived. The first one of a recreated duplication shows it holds; any other
    /// is a change it reported by itself.
    pub(crate) fn frame_delivered(&mut self) {
        if std::mem::take(&mut self.is_unproven) {
            return;
        }
        self.missing_since = None;
    }

    /// The step after duplication was recreated, ending as `attempt` at `now`, because it
    /// missed a change. Recreating for misses runs down the deadline until the duplication
    /// reports a change by itself.
    pub(crate) fn after_missed_change(&mut self, attempt: Attempt, now: Instant) -> Next {
        let since = *self.missing_since.get_or_insert(now);
        if now.saturating_duration_since(since) >= DEADLINE {
            return Next::End(DesktopError::Unavailable);
        }
        self.after(attempt, now)
    }

    /// The step after an attempt that ended as `attempt` at `now`. Time spent on the secure
    /// desktop never counts toward the deadline, and neither does anything before a success.
    pub(crate) fn after(&mut self, attempt: Attempt, now: Instant) -> Next {
        match attempt {
            Attempt::Recreated if self.is_unproven => {
                // Lost again before a single frame: a duplication that cannot hold must run
                // down the deadline, not loop for ever.
                self.after(Attempt::Failed, now)
            }
            Attempt::Recreated => {
                self.failing_since = None;
                self.is_unproven = true;
                Next::Resume
            }
            Attempt::DesktopNotShared => {
                self.failing_since = None;
                self.is_unproven = false;
                Next::RetryAfter(RETRY)
            }
            Attempt::Failed => {
                let since = *self.failing_since.get_or_insert(now);
                if now.saturating_duration_since(since) >= DEADLINE {
                    Next::End(DesktopError::Unavailable)
                } else {
                    Next::RetryAfter(RETRY)
                }
            }
            Attempt::TooLarge => Next::End(DesktopError::Dimensions),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(start: Instant, millis: u64) -> Instant {
        start + Duration::from_millis(millis)
    }

    #[test]
    fn a_recreated_duplication_resumes_capture() {
        let mut recovery = Recovery::default();
        assert_eq!(
            recovery.after(Attempt::Recreated, Instant::now()),
            Next::Resume
        );
    }

    #[test]
    fn a_duplication_lost_again_before_any_frame_runs_down_the_deadline() {
        let start = Instant::now();
        let mut recovery = Recovery::default();
        assert_eq!(recovery.after(Attempt::Recreated, start), Next::Resume);
        assert_eq!(
            recovery.after(Attempt::Recreated, at(start, 250)),
            Next::RetryAfter(RETRY),
            "the second loss without a frame counts as a failure"
        );
        assert_eq!(
            recovery.after(Attempt::Recreated, at(start, 30_250)),
            Next::End(DesktopError::Unavailable)
        );
    }

    #[test]
    fn a_frame_between_two_losses_proves_the_duplication() {
        let start = Instant::now();
        let mut recovery = Recovery::default();
        for step in 0..10 {
            assert_eq!(
                recovery.after(Attempt::Recreated, at(start, step * 60_000)),
                Next::Resume
            );
            recovery.frame_delivered();
        }
    }

    #[test]
    fn the_secure_desktop_is_waited_out_however_long_it_lasts() {
        let start = Instant::now();
        let mut recovery = Recovery::default();
        for step in 0..4_800 {
            assert_eq!(
                recovery.after(Attempt::DesktopNotShared, at(start, step * 250)),
                Next::RetryAfter(RETRY),
                "after {} s",
                step / 4
            );
        }
    }

    #[test]
    fn a_duplication_that_cannot_be_made_on_the_default_desktop_ends_the_capture_after_30_s() {
        let start = Instant::now();
        let mut recovery = Recovery::default();
        let deadline = DEADLINE.as_millis() as u64;
        let mut millis = 0;
        while millis < deadline {
            assert_eq!(
                recovery.after(Attempt::Failed, at(start, millis)),
                Next::RetryAfter(RETRY)
            );
            millis += 250;
        }
        assert_eq!(
            recovery.after(Attempt::Failed, at(start, deadline)),
            Next::End(DesktopError::Unavailable)
        );
    }

    #[test]
    fn the_30_s_start_over_after_a_success_or_a_stretch_on_the_secure_desktop() {
        let start = Instant::now();
        for between in [Attempt::Recreated, Attempt::DesktopNotShared] {
            let mut recovery = Recovery::default();
            assert!(matches!(
                recovery.after(Attempt::Failed, start),
                Next::RetryAfter(_)
            ));
            assert!(matches!(
                recovery.after(Attempt::Failed, at(start, 29_000)),
                Next::RetryAfter(_)
            ));
            recovery.after(between, at(start, 29_500));
            assert_eq!(
                recovery.after(Attempt::Failed, at(start, 31_000)),
                Next::RetryAfter(RETRY),
                "{between:?} ends the failing stretch"
            );
        }
    }

    /// A duplication that is recreated for every change it misses, and gives only the
    /// picture each new duplication starts with, is dead for good: the capture ends at the
    /// deadline instead of recreating every 750 ms for ever.
    #[test]
    fn a_duplication_that_keeps_missing_changes_ends_the_capture_after_30_s() {
        let start = Instant::now();
        let mut recovery = Recovery::default();
        let deadline = DEADLINE.as_millis() as u64;
        let mut millis = 0;
        while millis < deadline {
            assert_eq!(
                recovery.after_missed_change(Attempt::Recreated, at(start, millis)),
                Next::Resume,
                "after {millis} ms"
            );
            recovery.frame_delivered();
            millis += 750;
        }
        assert_eq!(
            recovery.after_missed_change(Attempt::Recreated, at(start, millis)),
            Next::End(DesktopError::Unavailable)
        );
    }

    /// A change the recreated duplication reports by itself, after the picture it starts
    /// with, shows it works: a miss much later starts a stretch of its own.
    #[test]
    fn a_change_reported_after_a_recreation_ends_the_stretch_of_missed_changes() {
        let start = Instant::now();
        let mut recovery = Recovery::default();
        assert_eq!(
            recovery.after_missed_change(Attempt::Recreated, start),
            Next::Resume
        );
        recovery.frame_delivered();
        recovery.frame_delivered();
        for millis in [29_000, 40_000, 58_000] {
            assert_eq!(
                recovery.after_missed_change(Attempt::Recreated, at(start, millis)),
                Next::Resume,
                "after {millis} ms"
            );
            recovery.frame_delivered();
        }
        assert_eq!(
            recovery.after_missed_change(Attempt::Recreated, at(start, 59_000)),
            Next::End(DesktopError::Unavailable),
            "the stretch began at 29 s"
        );
    }

    /// A recreation for a missed change that cannot make duplication fails as any other.
    #[test]
    fn a_recreation_for_a_missed_change_that_fails_waits_and_retries() {
        let mut recovery = Recovery::default();
        assert_eq!(
            recovery.after_missed_change(Attempt::Failed, Instant::now()),
            Next::RetryAfter(RETRY)
        );
        assert_eq!(
            recovery.after_missed_change(Attempt::DesktopNotShared, Instant::now()),
            Next::RetryAfter(RETRY)
        );
    }

    #[test]
    fn a_display_beyond_the_frame_bound_ends_the_capture_at_once() {
        let mut recovery = Recovery::default();
        assert_eq!(
            recovery.after(Attempt::TooLarge, Instant::now()),
            Next::End(DesktopError::Dimensions)
        );
    }

    #[test]
    fn native_answers_map_to_attempts() {
        assert_eq!(Attempt::from_native(0), Attempt::Recreated);
        assert_eq!(Attempt::from_native(1), Attempt::DesktopNotShared);
        assert_eq!(Attempt::from_native(4), Attempt::TooLarge);
        for code in [2, 3, -1, 99] {
            assert_eq!(Attempt::from_native(code), Attempt::Failed, "{code}");
        }
    }

    /// A selected output that grew over the frame bound, or is no longer on the encoder's
    /// adapter, must not end the session the way an oversize primary does: the switch shows
    /// another output.
    #[test]
    fn a_selected_output_that_cannot_be_shown_is_a_failure_not_the_end() {
        assert_eq!(Attempt::from_native_selected(0), Attempt::Recreated);
        assert_eq!(Attempt::from_native_selected(1), Attempt::DesktopNotShared);
        for code in [3, 4, 5] {
            assert_eq!(
                Attempt::from_native_selected(code),
                Attempt::Failed,
                "{code}"
            );
        }
    }
}
