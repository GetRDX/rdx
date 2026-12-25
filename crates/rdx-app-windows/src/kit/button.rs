//! The button and the toggle: press, release on it, or Return and Space.

use super::control::{
    colors, corner_radius, draw_content, draw_content_weighted, draw_focus_ring, draw_surface,
    Content, Interaction, Shape, Signal, Tone, VisualState,
};
use super::draw::{Align, DrawOp, Weight};
use super::geometry::Rect;
use super::input::KeyEvent;
use super::theme::{Metrics, Theme};

#[derive(Clone, Debug)]
pub struct Button {
    pub(crate) ix: Interaction,
    pub(crate) content: Content,
    pub(crate) tone: Tone,
    pub(crate) shape: Shape,
    /// It stands for the page that is shown (the account button at the end of the tab row):
    /// it is marked as a selected tab is in a window of the app's own, by the selected
    /// background elsewhere.
    pub(crate) selected: bool,
}

impl Button {
    pub(crate) fn new(content: Content, tone: Tone, shape: Shape, enabled: bool) -> Button {
        Button {
            ix: Interaction::new(enabled),
            content,
            tone,
            shape,
            selected: false,
        }
    }

    pub(crate) fn key(&mut self, ev: KeyEvent) -> Option<Signal> {
        self.ix.activation_key(ev).then_some(Signal::Invoked)
    }

    pub(crate) fn draw(&self, bounds: Rect, theme: &Theme, ops: &mut Vec<DrawOp>) {
        let is_marked = self.selected && self.ix.is_enabled();
        let radius = corner_radius(self.shape, bounds, &theme.metrics);
        if is_marked && self.tone == Tone::Subtle && theme.is_grid() {
            self.draw_as_selected_tab(bounds, theme, ops);
        } else {
            let paint = if is_marked {
                theme.palette.selected
            } else {
                colors(theme, self.tone, self.ix.visual())
            };
            draw_surface(ops, bounds, radius, paint);
            draw_content(ops, bounds, &self.content, theme, paint.text);
        }
        if self.ix.shows_focus_ring() {
            draw_focus_ring(ops, bounds, radius, theme);
        }
    }

    /// A subtle button that stands for the page shown, in the Grid look: ink at the selected
    /// tab's weight over the accent's rule along its foot, as the tab row marks its page.
    fn draw_as_selected_tab(&self, bounds: Rect, theme: &Theme, ops: &mut Vec<DrawOp>) {
        let paint = colors(theme, Tone::Subtle, self.ix.visual());
        draw_surface(ops, bounds, theme.metrics.control_radius(), paint);
        draw_content_weighted(
            ops,
            bounds,
            &self.content,
            theme,
            theme.palette.text,
            Weight::SemiBold,
        );
        let rule = theme.metrics.rule_tab();
        ops.push(DrawOp::Fill {
            rect: Rect::new(bounds.x, bounds.bottom() - rule, bounds.w, rule),
            radius: 0.0,
            color: theme.palette.accent.normal.fill,
        });
    }
}

/// How a toggle is presented, which is also the role automation reports for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToggleRole {
    /// A button that stays down: Swap Control and Command.
    Button,
    /// A box with a label: Show statistics.
    CheckBox,
    /// One choice in a mutually exclusive group: quality mode, codec, pointer mode.
    Radio,
    /// A switch at the end of its bounds, with its label at the start: a setting on a card.
    /// Automation reads it as a button that toggles, as it reads Windows' own switches.
    Switch,
}

#[derive(Clone, Debug)]
pub struct Toggle {
    pub(crate) ix: Interaction,
    pub(crate) content: Content,
    pub(crate) role: ToggleRole,
    /// The tone while off; while on a button toggle takes the accent.
    pub(crate) off_tone: Tone,
    pub(crate) shape: Shape,
    pub(crate) on: bool,
}

/// The Grid look's switch: a square track this wide and high, and the square thumb's inset.
const GRID_SWITCH: (f32, f32) = (40.0, 22.0);
const GRID_THUMB_INSET: f32 = 3.0;

/// The icon face's check mark.
const CHECK_GLYPH: char = '\u{E73E}';

impl Toggle {
    pub(crate) fn new(
        content: Content,
        role: ToggleRole,
        off_tone: Tone,
        shape: Shape,
        on: bool,
        enabled: bool,
    ) -> Toggle {
        Toggle {
            ix: Interaction::new(enabled),
            content,
            role,
            off_tone,
            shape,
            on,
        }
    }

    pub(crate) fn flip(&mut self) -> Option<Signal> {
        if !self.ix.is_enabled() {
            return None;
        }
        self.on = !self.on;
        Some(Signal::Toggled(self.on))
    }

    pub(crate) fn key(&mut self, ev: KeyEvent) -> Option<Signal> {
        if self.ix.activation_key(ev) {
            self.flip()
        } else {
            None
        }
    }

    pub(crate) fn draw(&self, bounds: Rect, theme: &Theme, ops: &mut Vec<DrawOp>) {
        match self.role {
            ToggleRole::Button => self.draw_button(bounds, theme, ops),
            ToggleRole::CheckBox => self.draw_check(bounds, theme, ops),
            ToggleRole::Radio => self.draw_radio(bounds, theme, ops),
            ToggleRole::Switch => self.draw_switch(bounds, theme, ops),
        }
    }

    /// A switch at the end of the bounds, the label at the start. In a window of the app's own
    /// it is the Grid look's square switch; over a session Windows 11's, 40 by 20 DIPs,
    /// outlined with a knob at its start while off, filled with the accent and the knob at its
    /// end while on, the knob growing a little under the pointer.
    fn draw_switch(&self, bounds: Rect, theme: &Theme, ops: &mut Vec<DrawOp>) {
        let palette = &theme.palette;
        let is_grid = theme.metrics.grid().is_some();
        let (w, h) = if is_grid { GRID_SWITCH } else { (40.0, 20.0) };
        let track = Rect::new(bounds.right() - w, bounds.y + (bounds.h - h) / 2.0, w, h);
        let is_off_look = !self.ix.is_enabled();
        if is_grid {
            self.draw_grid_switch(track, theme, ops);
        } else {
            self.draw_fluent_switch(track, theme, ops);
        }
        if let Content::Text(text) = &self.content {
            let label = Rect::new(
                bounds.x,
                bounds.y,
                (track.x - bounds.x - Metrics::GAP_GROUP).max(0.0),
                bounds.h,
            );
            ops.push(DrawOp::Text {
                rect: label,
                text: text.clone(),
                style: super::control::body_style(&theme.metrics),
                align: Align::Start,
                color: if is_off_look {
                    palette.standard.disabled.text
                } else {
                    palette.text
                },
            });
        }
        if self.ix.shows_focus_ring() {
            let radius = if is_grid { 0.0 } else { h / 2.0 };
            draw_focus_ring(ops, track, radius, theme);
        }
    }

    /// The Grid look's switch, square: while on the accent's fill with the thumb at its end in
    /// the words-on-accent colour; while off an outline with the thumb at its start, both in
    /// the off colour, and the hover tint inside it under the pointer.
    fn draw_grid_switch(&self, track: Rect, theme: &Theme, ops: &mut Vec<DrawOp>) {
        let palette = &theme.palette;
        let enabled = self.ix.is_enabled();
        let visual = self.ix.visual();
        let side = track.h - 2.0 * GRID_THUMB_INSET;
        let thumb_y = track.y + GRID_THUMB_INSET;
        if self.on {
            let paint = colors(theme, Tone::Accent, visual);
            let (fill, border, thumb) = if enabled {
                let border = (theme.is_high_contrast
                    && paint.border != paint.fill
                    && paint.fill.contrast(palette.surface) < 3.0)
                    .then_some(paint.border);
                (paint.fill, border, paint.text)
            } else {
                let thumb = if theme.is_high_contrast {
                    palette.surface
                } else {
                    palette.accent.normal.text
                };
                (palette.standard.disabled.text, None, thumb)
            };
            ops.push(DrawOp::Fill {
                rect: track,
                radius: 0.0,
                color: fill,
            });
            if let Some(border) = border {
                ops.push(DrawOp::Stroke {
                    rect: track.inset(Metrics::HAIRLINE / 2.0),
                    radius: 0.0,
                    width: Metrics::HAIRLINE,
                    color: border,
                });
            }
            ops.push(DrawOp::Fill {
                rect: Rect::new(track.right() - GRID_THUMB_INSET - side, thumb_y, side, side),
                radius: 0.0,
                color: thumb,
            });
            return;
        }
        let subtle = colors(theme, Tone::Subtle, visual);
        let is_hot = matches!(visual, VisualState::Hover | VisualState::Pressed);
        let ink = if !enabled {
            palette.standard.disabled.text
        } else if theme.is_high_contrast && is_hot {
            subtle.text
        } else {
            palette.switch_off
        };
        if subtle.fill.a > 0 && (!theme.is_high_contrast || is_hot) {
            ops.push(DrawOp::Fill {
                rect: track,
                radius: 0.0,
                color: subtle.fill,
            });
        }
        ops.push(DrawOp::Stroke {
            rect: track.inset(Metrics::HAIRLINE / 2.0),
            radius: 0.0,
            width: Metrics::HAIRLINE,
            color: ink,
        });
        ops.push(DrawOp::Fill {
            rect: Rect::new(track.x + GRID_THUMB_INSET, thumb_y, side, side),
            radius: 0.0,
            color: ink,
        });
    }

    fn draw_fluent_switch(&self, track: Rect, theme: &Theme, ops: &mut Vec<DrawOp>) {
        let palette = &theme.palette;
        let h = track.h;
        let visual = self.ix.visual();
        let is_off_look = !self.ix.is_enabled();
        let knob_side = match visual {
            VisualState::Hover | VisualState::Pressed => 14.0,
            _ => 12.0,
        };
        let knob_y = track.y + (h - knob_side) / 2.0;
        if self.on {
            let paint = colors(theme, Tone::Accent, visual);
            let (fill, border, thumb) = if is_off_look {
                let fill = palette.standard.disabled.text;
                let thumb = if theme.is_high_contrast {
                    palette.surface
                } else {
                    fill.readable_on()
                };
                (fill, None, thumb)
            } else {
                let border = (theme.is_high_contrast
                    && paint.border != paint.fill
                    && paint.fill.contrast(palette.surface) < 3.0)
                    .then_some(paint.border);
                let thumb = if theme.is_high_contrast {
                    paint.text
                } else {
                    paint.fill.readable_on()
                };
                (paint.fill, border, thumb)
            };
            ops.push(DrawOp::Fill {
                rect: track,
                radius: h / 2.0,
                color: fill,
            });
            if let Some(border) = border {
                ops.push(DrawOp::Stroke {
                    rect: track.inset(Metrics::HAIRLINE / 2.0),
                    radius: h / 2.0,
                    width: Metrics::HAIRLINE,
                    color: border,
                });
            }
            let knob = Rect::new(
                track.right() - 4.0 - knob_side,
                knob_y,
                knob_side,
                knob_side,
            );
            ops.push(DrawOp::Fill {
                rect: knob,
                radius: knob_side / 2.0,
                color: thumb,
            });
        } else {
            let subtle = colors(theme, Tone::Subtle, visual);
            let is_hot = matches!(visual, VisualState::Hover | VisualState::Pressed);
            let ink = if is_off_look {
                palette.standard.disabled.text
            } else if theme.is_high_contrast && is_hot {
                subtle.text
            } else {
                palette.switch_off
            };
            if is_hot {
                ops.push(DrawOp::Fill {
                    rect: track,
                    radius: h / 2.0,
                    color: subtle.fill,
                });
            }
            ops.push(DrawOp::Stroke {
                rect: track.inset(Metrics::HAIRLINE / 2.0),
                radius: h / 2.0,
                width: Metrics::HAIRLINE,
                color: ink,
            });
            let knob = Rect::new(track.x + 4.0, knob_y, knob_side, knob_side);
            ops.push(DrawOp::Fill {
                rect: knob,
                radius: knob_side / 2.0,
                color: ink,
            });
        }
    }

    fn draw_button(&self, bounds: Rect, theme: &Theme, ops: &mut Vec<DrawOp>) {
        let tone = if self.on { Tone::Accent } else { self.off_tone };
        // The Grid look keeps its accent for the primary button and switches: a chosen
        // button is marked by the quiet selected background, as a chosen tab is.
        let paint = if self.on && theme.is_grid() {
            theme.palette.selected
        } else {
            colors(theme, tone, self.ix.visual())
        };
        let radius = corner_radius(self.shape, bounds, &theme.metrics);
        draw_surface(ops, bounds, radius, paint);
        draw_content(ops, bounds, &self.content, theme, paint.text);
        if self.ix.shows_focus_ring() {
            draw_focus_ring(ops, bounds, radius, theme);
        }
    }

    fn draw_check(&self, bounds: Rect, theme: &Theme, ops: &mut Vec<DrawOp>) {
        let side = 20.0_f32.max(theme.metrics.body_size() + 6.0);
        let radius = theme.metrics.control_radius();
        self.draw_indicator_row(bounds, side, radius, theme, ops, |square, paint, ops| {
            draw_content(ops, square, &Content::Icon(CHECK_GLYPH), theme, paint.text);
        });
    }

    fn draw_radio(&self, bounds: Rect, theme: &Theme, ops: &mut Vec<DrawOp>) {
        let side = 18.0_f32.max(theme.metrics.body_size() + 4.0);
        self.draw_indicator_row(
            bounds,
            side,
            side / 2.0,
            theme,
            ops,
            |circle, paint, ops| {
                let dot = (side * 0.42).round().max(6.0);
                let inset = (side - dot) / 2.0;
                ops.push(DrawOp::Fill {
                    rect: Rect::new(circle.x + inset, circle.y + inset, dot, dot),
                    radius: dot / 2.0,
                    color: paint.text,
                });
            },
        );
    }

    fn draw_indicator_row(
        &self,
        bounds: Rect,
        side: f32,
        indicator_radius: f32,
        theme: &Theme,
        ops: &mut Vec<DrawOp>,
        draw_mark: impl FnOnce(Rect, super::theme::StateColors, &mut Vec<DrawOp>),
    ) {
        let mark_box = Rect::new(bounds.x, bounds.y + (bounds.h - side) / 2.0, side, side);
        let tone = if self.on {
            Tone::Accent
        } else {
            Tone::Standard
        };
        let paint = colors(theme, tone, self.ix.visual());
        draw_surface(ops, mark_box, indicator_radius, paint);
        if self.on {
            draw_mark(mark_box, paint, ops);
        }
        let label_color = if self.ix.is_enabled() {
            theme.palette.text
        } else {
            theme.palette.standard.disabled.text
        };
        let label = Rect::new(
            mark_box.right() + Metrics::GAP_INNER,
            bounds.y,
            (bounds.right() - mark_box.right() - Metrics::GAP_INNER).max(0.0),
            bounds.h,
        );
        if let Content::Text(text) = &self.content {
            ops.push(DrawOp::Text {
                rect: label,
                text: text.clone(),
                style: super::control::body_style(&theme.metrics),
                align: Align::Start,
                color: label_color,
            });
        }
        if self.ix.shows_focus_ring() {
            draw_focus_ring(ops, bounds, theme.metrics.control_radius(), theme);
        }
    }
}
