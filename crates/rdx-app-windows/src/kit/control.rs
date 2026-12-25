//! What every drawn control shares: its pointer and focus state, the colours a state
//! picks, and the drawing of a surface, a focus ring and a label.

use super::draw::{full_radius, Align, DrawOp, Face, TextStyle, Weight};
use super::geometry::Rect;
use super::input::{Key, KeyEvent, KeyPhase};
use super::meter::BadgeTone;
use super::theme::{Metrics, StateColors, Theme};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VisualState {
    Normal,
    Hover,
    Pressed,
    Disabled,
}

/// Which colours a control takes from the palette.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Standard,
    Accent,
    /// No fill until hovered; icon buttons on the pill.
    Subtle,
    /// Subtle, and red when hovered: Disconnect.
    Danger,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    Rounded,
    /// Fully rounded: a circle for a square, a pill otherwise.
    Pill,
}

/// What a control shows: text, or one glyph of the icon face.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
    Text(String),
    Icon(char),
    /// Text at the start of its control with the margin of a row of a menu or a popover,
    /// where `Text` is centred.
    Row(String),
    /// A dot of one colour and a word beside it, left-aligned: the session pill's path
    /// control, whose dot is amber when the route is relayed.
    Status {
        text: String,
        dot: super::theme::Rgba,
    },
    /// A glyph of the icon face and words after it, at the start of the control: the account
    /// button at the end of the tab row.
    IconText(char, String),
    /// A glyph of the icon face with a small status badge dot in its upper-right corner,
    /// coloured strictly from [`Theme::palette`] (e.g. active microphone or driver warning).
    IconBadge {
        glyph: char,
        badge: BadgeTone,
    },
}

/// What a control says happened to it, for the application.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Signal {
    /// A button was pressed and released, or invoked through automation.
    Invoked,
    Toggled(bool),
    ValueChanged(f64),
}

/// The pointer and focus state of one control.
#[derive(Clone, Debug)]
pub struct Interaction {
    enabled: bool,
    hovered: bool,
    pointer_armed: bool,
    key_armed: bool,
    focused: bool,
    focus_visible: bool,
}

impl Interaction {
    pub fn new(enabled: bool) -> Interaction {
        Interaction {
            enabled,
            hovered: false,
            pointer_armed: false,
            key_armed: false,
            focused: false,
            focus_visible: false,
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn is_focused(&self) -> bool {
        self.focused
    }

    pub fn is_hovered(&self) -> bool {
        self.hovered
    }

    /// Pressed means a press is in progress and, for the pointer, that the pointer is
    /// still over the control: dragging off a button shows it released.
    pub fn is_pressed(&self) -> bool {
        self.enabled && (self.key_armed || (self.pointer_armed && self.hovered))
    }

    pub fn visual(&self) -> VisualState {
        if !self.enabled {
            VisualState::Disabled
        } else if self.is_pressed() {
            VisualState::Pressed
        } else if self.hovered {
            VisualState::Hover
        } else {
            VisualState::Normal
        }
    }

    /// The ring shows for focus that came from the keyboard or automation, not for focus
    /// a click gave.
    pub fn shows_focus_ring(&self) -> bool {
        self.enabled && self.focused && self.focus_visible
    }

    /// A disabled control forgets hover, press and focus.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            *self = Interaction::new(false);
        }
    }

    pub fn set_hovered(&mut self, hovered: bool) {
        self.hovered = hovered && self.enabled;
    }

    pub fn arm_pointer(&mut self) {
        self.pointer_armed = self.enabled;
    }

    /// Ends a pointer press and says whether it ended on the control, which is an activation.
    pub fn release_pointer(&mut self, inside: bool) -> bool {
        let fire = self.enabled && self.pointer_armed && inside;
        self.pointer_armed = false;
        fire
    }

    pub fn set_focus(&mut self, focused: bool, visible: bool) {
        self.focused = focused && self.enabled;
        self.focus_visible = self.focused && visible;
        if !self.focused {
            self.key_armed = false;
        }
    }

    /// Return activates on key-down; Space presses on key-down and activates on key-up, as
    /// a Win32 button does, so that holding Space and moving focus away activates nothing.
    pub fn activation_key(&mut self, ev: KeyEvent) -> bool {
        if !self.enabled || !self.focused {
            return false;
        }
        match (ev.key, ev.phase) {
            (Key::Enter, KeyPhase::Down) => !ev.is_repeat,
            (Key::Space, KeyPhase::Down) => {
                self.key_armed = true;
                false
            }
            (Key::Space, KeyPhase::Up) => std::mem::take(&mut self.key_armed),
            _ => false,
        }
    }

    /// Whether the key is one a button-like control uses, so that it is reported handled.
    pub fn is_activation_key(key: Key) -> bool {
        matches!(key, Key::Enter | Key::Space)
    }

    /// Ends every press in progress without activating anything.
    pub fn cancel_press(&mut self) {
        self.pointer_armed = false;
        self.key_armed = false;
    }
}

/// The colours a tone takes in a state.
pub fn colors(theme: &Theme, tone: Tone, state: VisualState) -> StateColors {
    let set = match tone {
        Tone::Standard => &theme.palette.standard,
        Tone::Accent => &theme.palette.accent,
        Tone::Subtle => &theme.palette.subtle,
        Tone::Danger => &theme.palette.danger,
    };
    match state {
        VisualState::Normal => set.normal,
        VisualState::Hover => set.hover,
        VisualState::Pressed => set.pressed,
        VisualState::Disabled => set.disabled,
    }
}

pub fn body_style(metrics: &Metrics) -> TextStyle {
    TextStyle {
        size: metrics.body_size(),
        face: Face::Ui,
        weight: Weight::Regular,
    }
}

pub fn icon_style(metrics: &Metrics) -> TextStyle {
    TextStyle {
        size: metrics.icon_size(),
        face: Face::Icons,
        weight: Weight::Regular,
    }
}

/// A filled, edged rounded surface; a fully transparent fill and edge draw nothing.
pub fn draw_surface(ops: &mut Vec<DrawOp>, rect: Rect, radius: f32, colors: StateColors) {
    if colors.fill.a > 0 {
        ops.push(DrawOp::Fill {
            rect,
            radius,
            color: colors.fill,
        });
    }
    if colors.border.a > 0 {
        ops.push(DrawOp::Stroke {
            rect: rect.inset(Metrics::HAIRLINE / 2.0),
            radius,
            width: Metrics::HAIRLINE,
            color: colors.border,
        });
    }
}

/// The ring stands outside the control so it is never covered by the control's own edge. It
/// follows the control's corner: square around a square control. In the Grid look a hairline in
/// the ground's colour runs inside it, in its gap, so that the ink ring reads on the inverted
/// block, which is ink too in the light appearance.
pub fn draw_focus_ring(ops: &mut Vec<DrawOp>, rect: Rect, radius: f32, theme: &Theme) {
    let around = |outset: f32| if radius > 0.0 { radius + outset } else { 0.0 };
    let outset = Metrics::FOCUS_RING_GAP + Metrics::FOCUS_RING_WIDTH / 2.0;
    ops.push(DrawOp::Stroke {
        rect: rect.inset(-outset),
        radius: around(outset),
        width: Metrics::FOCUS_RING_WIDTH,
        color: theme.palette.focus_ring,
    });
    if theme.is_grid() {
        let inner = Metrics::FOCUS_RING_GAP / 2.0;
        ops.push(DrawOp::Stroke {
            rect: rect.inset(-inner),
            radius: around(inner),
            width: Metrics::HAIRLINE,
            color: theme.palette.surface,
        });
    }
}

pub fn draw_content(
    ops: &mut Vec<DrawOp>,
    rect: Rect,
    content: &Content,
    theme: &Theme,
    color: super::theme::Rgba,
) {
    draw_content_weighted(ops, rect, content, theme, color, Weight::Regular);
}

/// What a control shows, its words at `weight`: a button that stands for the page shown sets
/// them as a selected tab is.
pub fn draw_content_weighted(
    ops: &mut Vec<DrawOp>,
    rect: Rect,
    content: &Content,
    theme: &Theme,
    color: super::theme::Rgba,
    weight: Weight,
) {
    let words = TextStyle {
        weight,
        ..body_style(&theme.metrics)
    };
    let (text, style, area, align) = match content {
        Content::Text(text) => (text.clone(), words, rect, Align::Center),
        Content::Icon(glyph) => (
            glyph.to_string(),
            icon_style(&theme.metrics),
            rect,
            Align::Center,
        ),
        Content::IconBadge { glyph, badge } => {
            let dot = 6.0_f32;
            let inset = 4.0_f32;
            ops.push(DrawOp::Fill {
                rect: Rect::new(rect.right() - inset - dot, rect.y + inset, dot, dot),
                radius: dot / 2.0,
                color: badge.color(theme),
            });
            (
                glyph.to_string(),
                icon_style(&theme.metrics),
                rect,
                Align::Center,
            )
        }
        Content::Row(text) => {
            let pad = Metrics::GAP_GROUP;
            let area = Rect::new(rect.x + pad, rect.y, (rect.w - 2.0 * pad).max(0.0), rect.h);
            (text.clone(), words, area, Align::Start)
        }
        Content::IconText(glyph, text) => {
            let pad = Metrics::GAP_GROUP;
            let side = theme.metrics.icon_size();
            ops.push(DrawOp::Text {
                rect: Rect::new(rect.x + pad, rect.y, side, rect.h),
                text: glyph.to_string(),
                style: icon_style(&theme.metrics),
                align: Align::Center,
                color,
            });
            let start = rect.x + pad + side + Metrics::GAP_INNER;
            let area = Rect::new(start, rect.y, (rect.right() - pad - start).max(0.0), rect.h);
            (text.clone(), words, area, Align::Start)
        }
        Content::Status { text, dot } => {
            let side = Metrics::STATUS_DOT;
            let left = rect.x + Metrics::GAP_INNER;
            ops.push(DrawOp::Fill {
                rect: Rect::new(left, rect.y + (rect.h - side) / 2.0, side, side),
                radius: side / 2.0,
                color: *dot,
            });
            let start = left + side + Metrics::STATUS_GAP;
            let area = Rect::new(
                start,
                rect.y,
                (rect.right() - Metrics::GAP_INNER - start).max(0.0),
                rect.h,
            );
            (text.clone(), body_style(&theme.metrics), area, Align::Start)
        }
    };
    ops.push(DrawOp::Text {
        rect: area,
        text,
        style,
        align,
        color,
    });
}

pub fn corner_radius(shape: Shape, rect: Rect, metrics: &Metrics) -> f32 {
    match shape {
        Shape::Rounded => metrics.control_radius(),
        Shape::Pill => full_radius(rect),
    }
}
