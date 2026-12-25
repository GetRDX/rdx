//! Static text, and the panel that stands behind a group of controls.
//!
//! Neither takes the pointer or the keyboard. A text is read out by a screen reader as
//! itself; a panel is a named group.

use super::control::body_style;
use super::draw::{full_radius, Align, DrawOp, Face, TextStyle, Weight};
use super::geometry::Rect;
use super::theme::{Metrics, Rgba, Theme};

/// The amber of a relayed route and of a toast's dot, which the pill's colours do not have.
pub const AMBER: Rgba = Rgba::rgb(0xFF, 0x9F, 0x0A);

/// What a text is for, which picks its size, weight and colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextRole {
    Body,
    /// 11 pt, quieter: a note, a hint, a label beside a value.
    Secondary,
    /// 11 pt, semi-bold: the heading of a group of rows.
    Heading,
    /// 15 pt, semi-bold: the title of a card or a sheet (20 pt in a comfortable window).
    Title,
    /// Fixed-width digits: statistics.
    Mono,
    /// Amber: the dot of a toast, which says something is not as it should be.
    Warning,
}

impl TextRole {
    pub fn style(self, metrics: &Metrics) -> TextStyle {
        let secondary = TextStyle {
            size: metrics.secondary_size(),
            ..body_style(metrics)
        };
        match self {
            TextRole::Body | TextRole::Warning => body_style(metrics),
            TextRole::Secondary => secondary,
            TextRole::Heading => TextStyle {
                size: metrics.secondary_size(),
                weight: Weight::SemiBold,
                ..body_style(metrics)
            },
            TextRole::Title => TextStyle {
                size: metrics.title_size(),
                weight: metrics.grid_weight(|t| t.section, Weight::SemiBold),
                face: if metrics.title_size() >= 20.0 {
                    Face::Display
                } else {
                    Face::Ui
                },
            },
            TextRole::Mono => TextStyle {
                face: Face::Mono,
                ..body_style(metrics)
            },
        }
    }

    pub(crate) fn color(self, theme: &Theme) -> Rgba {
        let palette = &theme.palette;
        match self {
            TextRole::Secondary | TextRole::Heading => palette.text_secondary,
            TextRole::Body | TextRole::Title | TextRole::Mono => palette.text,
            TextRole::Warning if theme.is_high_contrast => palette.text,
            TextRole::Warning => AMBER,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Text {
    pub(crate) role: TextRole,
    pub(crate) text: String,
    pub(crate) align: Align,
    /// Wrapped inside its bounds from the top, instead of one line cut short.
    pub(crate) wrap: bool,
}

impl Text {
    pub(crate) fn draw(&self, bounds: Rect, theme: &Theme, ops: &mut Vec<DrawOp>) {
        if self.text.is_empty() {
            return;
        }
        let style = self.role.style(&theme.metrics);
        let color = self.role.color(theme);
        let (rect, text, align) = (bounds, self.text.clone(), self.align);
        ops.push(if self.wrap {
            DrawOp::Paragraph {
                rect,
                text,
                style,
                align,
                color,
            }
        } else {
            DrawOp::Text {
                rect,
                text,
                style,
                align,
                color,
            }
        });
    }
}

/// The outline of a panel, and what it is made of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelShape {
    /// Fully rounded glass: the session pill.
    Pill,
    /// Glass rounded by this many DIPs: a popover, a state card, the statistics, a sheet.
    Rounded(u8),
}

/// How opaque a glass panel's tint is over what is behind it, out of 255: enough that the
/// text on it keeps its contrast over any frame.
const PANEL_ALPHA: u8 = 0xE0;
/// The sheen of glass: a little light at its top that fades out by its bottom.
const SHEEN_ALPHA: u8 = 0x14;
/// The lit top edge of glass.
const RIM_ALPHA: u8 = 0x2E;
/// The shadow is rings, each this much wider than the last, offset down a little: soft and
/// wide, as Windows 11 lifts a flyout.
const SHADOW_STEP: f32 = 2.0;
const SHADOW_RINGS: u8 = 5;
const SHADOW_OFFSET: f32 = 4.0;
const SHADOW_ALPHA: u8 = 10;
/// How far a panel's shadow reaches beyond its bounds, which is the room its surface needs.
pub const SHADOW_REACH: f32 = SHADOW_STEP * SHADOW_RINGS as f32 + SHADOW_OFFSET;

/// A raised surface of the Grid look, square, with no shadow: a sheet or a toast, a card's
/// fill edged in ink.
fn draw_grid_surface(bounds: Rect, theme: &Theme, ops: &mut Vec<DrawOp>) {
    let palette = &theme.palette;
    let radius = theme.metrics.card_radius();
    ops.push(DrawOp::Fill {
        rect: bounds,
        radius,
        color: palette.card,
    });
    ops.push(DrawOp::Stroke {
        rect: bounds.inset(Metrics::HAIRLINE / 2.0),
        radius,
        width: Metrics::HAIRLINE,
        color: palette.popup_border,
    });
}

/// A panel's fill, edge and, if it has one, shadow.
///
/// Glass (the pill, a popover, a card over the picture, a sheet) is a tint of the surface,
/// a sheen that fades from its top, and a rim lit from above, over a soft shadow. High
/// contrast draws a panel as the system's window colour edged by its text colour, with no
/// shadow.
pub(crate) fn draw_panel(
    shape: PanelShape,
    has_shadow: bool,
    bounds: Rect,
    theme: &Theme,
    ops: &mut Vec<DrawOp>,
) {
    let metrics = &theme.metrics;
    let radius = |rect: Rect| match shape {
        PanelShape::Pill => full_radius(rect),
        PanelShape::Rounded(_) if metrics.grid().is_some() => 0.0,
        PanelShape::Rounded(by) => f32::from(by),
    };
    let palette = &theme.palette;
    if theme.is_high_contrast {
        ops.push(DrawOp::Fill {
            rect: bounds,
            radius: radius(bounds),
            color: palette.surface,
        });
        ops.push(DrawOp::Stroke {
            rect: bounds.inset(Metrics::HAIRLINE / 2.0),
            radius: radius(bounds),
            width: Metrics::HAIRLINE,
            color: palette.text,
        });
        return;
    }
    if theme.is_grid() && matches!(shape, PanelShape::Rounded(_)) {
        draw_grid_surface(bounds, theme, ops);
        return;
    }
    if has_shadow {
        for ring in (1..=SHADOW_RINGS).rev() {
            let grow = f32::from(ring) * SHADOW_STEP;
            let rect = Rect::new(
                bounds.x - grow,
                bounds.y - grow + SHADOW_OFFSET,
                bounds.w + 2.0 * grow,
                bounds.h + 2.0 * grow,
            );
            ops.push(DrawOp::Fill {
                rect,
                radius: radius(rect),
                color: Rgba::BLACK.with_alpha(SHADOW_ALPHA),
            });
        }
    }
    ops.push(DrawOp::Fill {
        rect: bounds,
        radius: radius(bounds),
        color: palette.surface.with_alpha(PANEL_ALPHA),
    });
    ops.push(DrawOp::Gradient {
        rect: bounds,
        radius: radius(bounds),
        top: Rgba::WHITE.with_alpha(SHEEN_ALPHA),
        bottom: Rgba::WHITE.with_alpha(0),
    });
    ops.push(DrawOp::Stroke {
        rect: bounds.inset(Metrics::HAIRLINE / 2.0),
        radius: radius(bounds),
        width: Metrics::HAIRLINE,
        color: palette.text.with_alpha(0x1E),
    });
    // The rim: a lighter hairline along the top, where light would catch the glass.
    let rim = Rect::new(
        bounds.x + radius(bounds) * 0.6,
        bounds.y,
        (bounds.w - 1.2 * radius(bounds)).max(0.0),
        Metrics::HAIRLINE,
    );
    ops.push(DrawOp::Fill {
        rect: rim,
        radius: 0.0,
        color: Rgba::WHITE.with_alpha(RIM_ALPHA),
    });
}
