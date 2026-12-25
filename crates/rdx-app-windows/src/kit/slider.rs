//! The slider: a horizontal range with a thumb. Left, Down, Right and Up step it, Page Up
//! and Page Down move by a large step, Home and End go to the ends; a press on the track
//! or the thumb sets the value and a drag follows the pointer.

use super::control::{colors, draw_focus_ring, Interaction, Signal, Tone, VisualState};
use super::draw::DrawOp;
use super::geometry::Rect;
use super::input::{Key, KeyEvent, KeyPhase};
use super::theme::{Metrics, Theme};

#[derive(Clone, Debug)]
pub struct Slider {
    pub(crate) ix: Interaction,
    pub(crate) min: f64,
    pub(crate) max: f64,
    /// The smallest change, and the grid values snap to.
    pub(crate) step: f64,
    pub(crate) large_step: f64,
    pub(crate) value: f64,
    pub(crate) dragging: bool,
}

/// How a slider is set up. `min` is below `max` and `step` is positive.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SliderRange {
    pub min: f64,
    pub max: f64,
    pub step: f64,
    pub large_step: f64,
}

impl Slider {
    pub(crate) fn new(range: SliderRange, value: f64, enabled: bool) -> Slider {
        let mut slider = Slider {
            ix: Interaction::new(enabled),
            min: range.min,
            max: range.max.max(range.min + range.step),
            step: range.step,
            large_step: range.large_step,
            value: range.min,
            dragging: false,
        };
        slider.value = slider.snap(value);
        slider
    }

    fn snap(&self, value: f64) -> f64 {
        let clamped = value.clamp(self.min, self.max);
        if self.step <= 0.0 {
            return clamped;
        }
        let steps = ((clamped - self.min) / self.step).round();
        (self.min + steps * self.step).min(self.max)
    }

    /// Sets the value from the user or a client: nothing happens while disabled.
    pub(crate) fn set_value(&mut self, value: f64) -> Option<Signal> {
        if !self.ix.is_enabled() {
            return None;
        }
        self.assign(value)
    }

    /// Sets the value, snapped to the step grid and clamped, and says if it changed.
    pub(crate) fn assign(&mut self, value: f64) -> Option<Signal> {
        let snapped = self.snap(value);
        if (snapped - self.value).abs() < f64::EPSILON {
            return None;
        }
        self.value = snapped;
        Some(Signal::ValueChanged(snapped))
    }

    pub(crate) fn key(&mut self, ev: KeyEvent) -> Option<Option<Signal>> {
        if !self.ix.is_enabled() {
            return None;
        }
        if ev.phase == KeyPhase::Up {
            return None;
        }
        let target = match ev.key {
            Key::Left | Key::Down => self.value - self.step,
            Key::Right | Key::Up => self.value + self.step,
            Key::PageDown => self.value - self.large_step,
            Key::PageUp => self.value + self.large_step,
            Key::Home => self.min,
            Key::End => self.max,
            _ => return None,
        };
        Some(self.set_value(target))
    }

    /// The thumb's size, and the track it travels, in a slider's bounds. The thumb's
    /// centre runs from half a thumb in from each end.
    fn geometry(&self, bounds: Rect, metrics: &Metrics) -> (f32, f32, f32) {
        let thumb = metrics.slider_thumb();
        let start = bounds.x + thumb / 2.0;
        let span = (bounds.w - thumb).max(1.0);
        (thumb, start, span)
    }

    /// The value under a horizontal position in DIPs, snapped.
    pub(crate) fn value_at(&self, bounds: Rect, x: f32, metrics: &Metrics) -> f64 {
        let (_, start, span) = self.geometry(bounds, metrics);
        let fraction = ((x - start) / span).clamp(0.0, 1.0) as f64;
        self.snap(self.min + fraction * (self.max - self.min))
    }

    fn fraction(&self) -> f32 {
        ((self.value - self.min) / (self.max - self.min)) as f32
    }

    pub(crate) fn draw(&self, bounds: Rect, theme: &Theme, ops: &mut Vec<DrawOp>) {
        let (thumb, start, span) = self.geometry(bounds, &theme.metrics);
        let track_h = 4.0;
        let track = Rect::new(start, bounds.y + (bounds.h - track_h) / 2.0, span, track_h);
        let filled = Rect::new(track.x, track.y, track.w * self.fraction(), track_h);
        let enabled = self.ix.is_enabled();
        let visual = self.ix.visual();
        let paint = colors(theme, Tone::Accent, visual);
        let disabled = theme.palette.standard.disabled.text;
        // High contrast's `accent.hover` swaps fill to `HighlightText` for bordered
        // surfaces; borderless slider tracks and thumbs stay on foreground tokens.
        let active_fill = if theme.is_high_contrast {
            theme.palette.indicator
        } else {
            paint.fill
        };
        ops.push(DrawOp::Fill {
            rect: track,
            radius: track_h / 2.0,
            color: if enabled {
                theme.palette.track
            } else {
                disabled
            },
        });
        if enabled && filled.w > 0.0 {
            ops.push(DrawOp::Fill {
                rect: filled,
                radius: track_h / 2.0,
                color: active_fill,
            });
        }
        let centre = start + span * self.fraction();
        let knob = Rect::new(
            centre - thumb / 2.0,
            bounds.y + (bounds.h - thumb) / 2.0,
            thumb,
            thumb,
        );
        // Windows 11's thumb: a ring of the surface with an edge, and the accent inside it,
        // larger under the pointer and smaller while pressed.
        if theme.is_high_contrast {
            let color = if !enabled {
                disabled
            } else if visual == VisualState::Hover {
                theme.palette.text
            } else {
                active_fill
            };
            ops.push(DrawOp::Fill {
                rect: knob,
                radius: thumb / 2.0,
                color,
            });
        } else {
            ops.push(DrawOp::Fill {
                rect: knob,
                radius: thumb / 2.0,
                color: theme.palette.surface,
            });
            ops.push(DrawOp::Stroke {
                rect: knob.inset(Metrics::HAIRLINE / 2.0),
                radius: thumb / 2.0,
                width: Metrics::HAIRLINE,
                color: if enabled {
                    theme.palette.standard.normal.border
                } else {
                    theme.palette.standard.disabled.border
                },
            });
            let inner = thumb
                * match visual {
                    VisualState::Hover => 0.7,
                    VisualState::Pressed => 0.5,
                    _ => 0.6,
                };
            ops.push(DrawOp::Fill {
                rect: Rect::new(
                    centre - inner / 2.0,
                    knob.y + (thumb - inner) / 2.0,
                    inner,
                    inner,
                ),
                radius: inner / 2.0,
                color: if enabled { active_fill } else { disabled },
            });
        }
        if self.ix.shows_focus_ring() {
            draw_focus_ring(ops, knob, thumb / 2.0, theme);
        }
    }
}
