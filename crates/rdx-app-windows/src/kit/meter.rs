//! Read-only live level meter and status dot controls for the session chrome:
//! neither takes pointer or keyboard focus, and every colour comes from the resolved [`Theme`].

use super::draw::{full_radius, DrawOp};
use super::geometry::Rect;
use super::theme::{Rgba, Theme};

/// Semantic role of a status dot or pill badge, resolved strictly through [`Theme::palette`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BadgeTone {
    /// Live active capture (e.g. hot microphone): `palette.status_failure` (red from `look.rs`).
    Live,
    /// Attention / warning state (e.g. driver missing or paused): `palette.status_attention`.
    Warning,
}

impl BadgeTone {
    pub(crate) fn color(self, theme: &Theme) -> Rgba {
        if theme.is_high_contrast {
            return theme.palette.text;
        }
        match self {
            Self::Live => theme.palette.status_failure,
            Self::Warning => theme.palette.status_attention,
        }
    }
}

/// A read-only horizontal level meter (e.g. live microphone input level in `0..=100`).
#[derive(Clone, Debug)]
pub struct Meter {
    pub(crate) value: u32,
    pub(crate) max: u32,
    pub(crate) enabled: bool,
}

impl Meter {
    pub(crate) fn new(value: u32, max: u32, enabled: bool) -> Self {
        let max = max.max(1);
        Self {
            value: value.min(max),
            max,
            enabled,
        }
    }

    pub(crate) fn set_value(&mut self, value: u32) -> bool {
        let clamped = value.min(self.max);
        if clamped == self.value {
            return false;
        }
        self.value = clamped;
        true
    }

    fn fraction(&self) -> f32 {
        (self.value as f32 / self.max as f32).clamp(0.0, 1.0)
    }

    pub(crate) fn draw(&self, bounds: Rect, theme: &Theme, ops: &mut Vec<DrawOp>) {
        let track_h = 6.0_f32.min(bounds.h);
        let track = Rect::new(
            bounds.x,
            bounds.y + (bounds.h - track_h) / 2.0,
            bounds.w,
            track_h,
        );
        let radius = if theme.is_grid() { 0.0 } else { track_h / 2.0 };
        let disabled = theme.palette.standard.disabled.text;
        ops.push(DrawOp::Fill {
            rect: track,
            radius,
            color: if self.enabled {
                theme.palette.track
            } else {
                disabled
            },
        });
        let fraction = self.fraction();
        if self.enabled && fraction > 0.0 && track.w > 0.0 {
            let fill_color = if theme.is_high_contrast {
                theme.palette.indicator
            } else if fraction >= 0.85 {
                theme.palette.status_failure
            } else if fraction >= 0.65 {
                theme.palette.status_attention
            } else {
                theme.palette.status_ready
            };
            ops.push(DrawOp::Fill {
                rect: Rect::new(track.x, track.y, (track.w * fraction).max(track_h), track_h)
                    .min_width(track.w),
                radius,
                color: fill_color,
            });
        }
    }
}

/// A standalone circular status indicator dot (e.g. persistent active-microphone indicator
/// beside the auto-hidden pill anchor).
#[derive(Clone, Debug)]
pub struct StatusDot {
    pub(crate) tone: BadgeTone,
}

impl StatusDot {
    pub(crate) fn new(tone: BadgeTone) -> Self {
        Self { tone }
    }

    pub(crate) fn draw(&self, bounds: Rect, theme: &Theme, ops: &mut Vec<DrawOp>) {
        let side = bounds.w.min(bounds.h);
        if side <= 0.0 {
            return;
        }
        let circle = Rect::new(
            bounds.x + (bounds.w - side) / 2.0,
            bounds.y + (bounds.h - side) / 2.0,
            side,
            side,
        );
        ops.push(DrawOp::Fill {
            rect: circle,
            radius: full_radius(circle),
            color: self.tone.color(theme),
        });
    }
}

trait ClampWidth {
    fn min_width(self, max_w: f32) -> Self;
}

impl ClampWidth for Rect {
    fn min_width(self, max_w: f32) -> Self {
        Rect::new(self.x, self.y, self.w.min(max_w), self.h)
    }
}
