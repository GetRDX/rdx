//! How the chrome comes and goes (viewer shell design, section 14).
//!
//! In: 120 ms ease-out, opacity and a 6 DIP slide. Out: 200 ms ease-in, opacity only.
//! Popovers: 100 ms. Reduced motion: opacity only, 80 ms. Nothing waits for a fake delay:
//! a thing that is asked to show starts showing now, and one that is asked to hide while it
//! is still coming in turns round from where it is.

pub const IN_MS: u64 = 120;
pub const OUT_MS: u64 = 200;
pub const POPOVER_MS: u64 = 100;
pub const REDUCED_MS: u64 = 80;
/// How far a thing slides while it comes in, in DIPs.
pub const SLIDE: f32 = 6.0;

/// Which of the motions a change uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Motion {
    /// The pill, the toast, the card, the statistics.
    Standard,
    Popover,
    /// The system asks for no animation: opacity only, over a short time.
    Reduced,
}

/// One frame of a thing coming or going.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Frame {
    pub opacity: f32,
    /// How far above its place it stands, in DIPs.
    pub slide: f32,
}

/// Whether a thing is shown, and the fade between its two states.
#[derive(Clone, Copy, Debug)]
pub struct Presence {
    is_shown: bool,
    from: f32,
    start_ms: u64,
    duration_ms: u64,
    slides: bool,
}

impl Presence {
    pub fn new(is_shown: bool) -> Presence {
        Presence {
            is_shown,
            from: if is_shown { 1.0 } else { 0.0 },
            start_ms: 0,
            duration_ms: 0,
            slides: false,
        }
    }

    /// Whether it is, or is going to be, on screen.
    pub fn is_shown(&self) -> bool {
        self.is_shown
    }

    /// Asks for it to show or hide, with `motion`. Asking for what it is doing already
    /// changes nothing.
    pub fn set_shown(&mut self, is_shown: bool, now_ms: u64, motion: Motion) {
        if is_shown == self.is_shown {
            return;
        }
        self.from = self.frame(now_ms).opacity;
        self.start_ms = now_ms;
        self.duration_ms = match (motion, is_shown) {
            (Motion::Reduced, _) => REDUCED_MS,
            (Motion::Popover, _) => POPOVER_MS,
            (Motion::Standard, true) => IN_MS,
            (Motion::Standard, false) => OUT_MS,
        };
        self.slides = is_shown && motion == Motion::Standard;
        self.is_shown = is_shown;
    }

    /// How far through its fade it is, from 0 to 1.
    fn progress(&self, now_ms: u64) -> f32 {
        if self.duration_ms == 0 {
            return 1.0;
        }
        let elapsed = now_ms.saturating_sub(self.start_ms);
        (elapsed as f32 / self.duration_ms as f32).min(1.0)
    }

    pub fn frame(&self, now_ms: u64) -> Frame {
        let t = self.progress(now_ms);
        if self.is_shown {
            let eased = 1.0 - (1.0 - t).powi(3);
            let opacity = self.from + (1.0 - self.from) * eased;
            let slide = if self.slides {
                SLIDE * (1.0 - opacity)
            } else {
                0.0
            };
            Frame { opacity, slide }
        } else {
            Frame {
                opacity: self.from * (1.0 - t.powi(3)),
                slide: 0.0,
            }
        }
    }

    pub fn is_animating(&self, now_ms: u64) -> bool {
        self.progress(now_ms) < 1.0
    }

    /// Whether anything of it is on screen: it is shown, or is still fading out.
    pub fn is_visible(&self, now_ms: u64) -> bool {
        self.is_shown || self.frame(now_ms).opacity > 0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn near(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.001
    }

    #[test]
    fn a_thing_that_was_never_shown_is_not_there() {
        let presence = Presence::new(false);
        assert!(!presence.is_visible(0) && !presence.is_animating(0));
        assert_eq!(presence.frame(0).opacity, 0.0);
        let shown = Presence::new(true);
        assert!(shown.is_visible(0));
        assert_eq!(
            shown.frame(0),
            Frame {
                opacity: 1.0,
                slide: 0.0
            }
        );
    }

    #[test]
    fn coming_in_takes_120_ms_eases_out_and_slides_six_dips_into_place() {
        let mut presence = Presence::new(false);
        presence.set_shown(true, 1000, Motion::Standard);
        assert!(presence.is_visible(1000) && presence.is_animating(1000));
        let start = presence.frame(1000);
        assert!(near(start.opacity, 0.0) && near(start.slide, SLIDE));
        // Ease-out: half the time is seven eighths of the way.
        let half = presence.frame(1000 + IN_MS / 2);
        assert!(near(half.opacity, 0.875), "{half:?}");
        assert!(near(half.slide, SLIDE * 0.125), "{half:?}");
        let end = presence.frame(1000 + IN_MS);
        assert!(near(end.opacity, 1.0) && near(end.slide, 0.0));
        assert!(!presence.is_animating(1000 + IN_MS));
        assert!(presence.is_visible(5000));
    }

    #[test]
    fn going_out_takes_200_ms_eases_in_and_does_not_slide() {
        let mut presence = Presence::new(true);
        presence.set_shown(false, 500, Motion::Standard);
        let half = presence.frame(500 + OUT_MS / 2);
        assert!(
            near(half.opacity, 0.875),
            "ease-in: slow at first, {half:?}"
        );
        assert_eq!(half.slide, 0.0);
        assert!(presence.is_visible(500 + OUT_MS - 1));
        assert!(!presence.is_visible(500 + OUT_MS));
        assert!(near(presence.frame(500 + OUT_MS).opacity, 0.0));
    }

    #[test]
    fn a_popover_takes_100_ms_and_reduced_motion_80_with_no_slide() {
        let mut popover = Presence::new(false);
        popover.set_shown(true, 0, Motion::Popover);
        assert!(popover.is_animating(POPOVER_MS - 1) && !popover.is_animating(POPOVER_MS));
        let mut reduced = Presence::new(false);
        reduced.set_shown(true, 0, Motion::Reduced);
        assert_eq!(reduced.frame(REDUCED_MS / 2).slide, 0.0);
        assert!(reduced.is_animating(REDUCED_MS - 1) && !reduced.is_animating(REDUCED_MS));
        reduced.set_shown(false, 1000, Motion::Reduced);
        assert!(!reduced.is_animating(1000 + REDUCED_MS));
        assert!(!reduced.is_visible(1000 + REDUCED_MS));
    }

    #[test]
    fn hiding_while_coming_in_turns_round_from_where_it_is() {
        let mut presence = Presence::new(false);
        presence.set_shown(true, 0, Motion::Standard);
        let reached = presence.frame(IN_MS / 2).opacity;
        presence.set_shown(false, IN_MS / 2, Motion::Standard);
        assert!(near(presence.frame(IN_MS / 2).opacity, reached), "no jump");
        assert!(presence.frame(IN_MS / 2 + OUT_MS / 2).opacity < reached);
        assert!(!presence.is_visible(IN_MS / 2 + OUT_MS));
    }

    #[test]
    fn asking_again_for_what_is_happening_does_not_start_it_over() {
        let mut presence = Presence::new(false);
        presence.set_shown(true, 0, Motion::Standard);
        presence.set_shown(true, 60, Motion::Standard);
        assert!(
            near(presence.frame(60).opacity, 0.875),
            "still on its first fade"
        );
        assert!(!presence.is_animating(IN_MS));
        assert!(presence.is_shown());
        presence.set_shown(false, 200, Motion::Standard);
        presence.set_shown(false, 250, Motion::Standard);
        assert!(!presence.is_visible(200 + OUT_MS));
    }
}
