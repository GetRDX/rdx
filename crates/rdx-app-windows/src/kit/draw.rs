//! What a control looks like, as a list of plain drawing operations in DIPs. The Direct2D
//! edge (`win::paint`) only executes them, so what is drawn for each state is decided, and
//! checked, here.

use super::geometry::Rect;
use super::theme::Rgba;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Face {
    /// The system's interface face.
    Ui,
    /// The icon face (Segoe Fluent Icons).
    Icons,
    /// The interface face at display sizes (Segoe UI Variable Display): page titles.
    Display,
    /// The system's monospace: status words, labels, codes and addresses.
    Mono,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Weight {
    Regular,
    /// 500: a row's name.
    Medium,
    SemiBold,
    /// 700: a big figure.
    Bold,
}

impl Weight {
    /// The weight nearest a CSS weight (100 to 900): 500 is medium, 600 semi-bold, and 700
    /// and heavier bold.
    pub fn from_css(weight: u16) -> Weight {
        match weight {
            0..=449 => Weight::Regular,
            450..=549 => Weight::Medium,
            550..=649 => Weight::SemiBold,
            _ => Weight::Bold,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextStyle {
    pub size: f32,
    pub face: Face,
    pub weight: Weight,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Align {
    Start,
    Center,
    End,
}

#[derive(Clone, Debug, PartialEq)]
pub enum DrawOp {
    Fill {
        rect: Rect,
        radius: f32,
        color: Rgba,
    },
    Stroke {
        rect: Rect,
        radius: f32,
        width: f32,
        color: Rgba,
    },
    /// A rounded rectangle filled from `top` at its top edge to `bottom` at its bottom
    /// edge: the sheen of a glass panel.
    Gradient {
        rect: Rect,
        radius: f32,
        top: Rgba,
        bottom: Rgba,
    },
    Text {
        rect: Rect,
        text: String,
        style: TextStyle,
        align: Align,
        color: Rgba,
    },
    /// Text that wraps inside `rect` from its top, for a sentence of any length. The caller
    /// sizes `rect` from [`win::Painter::measure`](crate::kit::win::Painter), so nothing is
    /// cut off.
    Paragraph {
        rect: Rect,
        text: String,
        style: TextStyle,
        align: Align,
        color: Rgba,
    },
}

/// A radius that makes a rounded rectangle a pill or a circle.
pub fn full_radius(rect: Rect) -> f32 {
    rect.w.min(rect.h) / 2.0
}
