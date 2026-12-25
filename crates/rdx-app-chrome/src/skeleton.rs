//! How opaque a skeleton bar is.
//!
//! A cosine has no corner at either end, so the loop does not kink. The argument is how long
//! this pulse has been running, not how long the window has been open: the first frame any
//! bar is active is full opacity.

/// One trip from full down to 0.6 and back up.
pub const PULSE_MS: u64 = 1_500;

/// How soon a window should draw the pulse again, in milliseconds.
pub const FRAME_MS: u64 = 16;

/// 0.8 of full. `0.8 * 255` is exact.
const STILL: u8 = 204;

/// The dim end of the pulse. `0.6 * 255` is exact.
const LOW: f64 = 0.6;

/// One pulse shared by every bar on a window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Clock {
    origin_ms: Option<u64>,
}

impl Clock {
    /// `active` is that some bar is pulsing.
    pub fn elapsed(&mut self, now_ms: u64, active: bool) -> u64 {
        if !active {
            self.origin_ms = None;
            return 0;
        }
        match self.origin_ms {
            Some(origin) => now_ms.saturating_sub(origin),
            None => {
                self.origin_ms = Some(now_ms);
                0
            }
        }
    }
}

pub fn factor(elapsed_ms: u64, animations: bool) -> u8 {
    if !animations {
        return STILL;
    }
    let phase = (elapsed_ms % PULSE_MS) as f64 / PULSE_MS as f64;
    let wave = (1.0 + (phase * std::f64::consts::TAU).cos()) / 2.0;
    let opacity = LOW + (1.0 - LOW) * wave;
    let rounded = (opacity * 255.0).round().clamp(0.0, 255.0);
    u8::try_from(rounded as u16).unwrap_or(255)
}

/// `factor` scaled by how present the skeleton still is, 0 to 255.
/// A crossfade multiplies the pulse. It does not replace it.
pub fn compose(elapsed_ms: u64, animations: bool, presence: u8) -> u8 {
    let factor = u16::from(factor(elapsed_ms, animations));
    u8::try_from((factor * u16::from(presence)) / 255).unwrap_or(255)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pulse_starts_full_dims_to_three_fifths_and_returns() {
        assert_eq!(factor(0, true), 255);
        assert_eq!(factor(PULSE_MS / 2, true), 153);
        assert_eq!(factor(PULSE_MS, true), 255);
        assert_eq!(factor(PULSE_MS + PULSE_MS / 2, true), 153);
    }

    #[test]
    fn a_pulse_is_still_at_four_fifths_when_animation_is_off() {
        assert_eq!(factor(0, false), 204);
        assert_eq!(factor(PULSE_MS / 2, false), 204);
        assert_eq!(factor(9_000, false), 204);
    }

    #[test]
    fn a_fade_scales_the_pulse_and_zero_presence_draws_nothing() {
        assert_eq!(compose(0, true, 255), 255);
        assert_eq!(compose(PULSE_MS / 2, true, 255), 153);
        assert_eq!(compose(PULSE_MS / 2, true, 0), 0);
        assert_eq!(compose(PULSE_MS / 2, false, 255), 204);
    }

    #[test]
    fn the_pulse_starts_when_a_bar_appears_and_restarts_after_a_gap() {
        assert_ne!(factor(300, true), 255);
        let mut clock = Clock::default();
        let started = clock.elapsed(300, true);
        assert_eq!(started, 0);
        assert_eq!(factor(started, true), 255);
        assert_eq!(clock.elapsed(300 + PULSE_MS / 2, true), PULSE_MS / 2);
        assert_eq!(factor(PULSE_MS / 2, true), 153);
        assert_eq!(clock.elapsed(2_000, false), 0);
        assert_eq!(clock.elapsed(2_000, true), 0);
        assert_eq!(factor(0, true), 255);
    }
}
