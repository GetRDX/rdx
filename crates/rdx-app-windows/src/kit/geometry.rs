//! Device-independent units (DIP, 96 to the inch) and the pixels they become.
//!
//! Controls are laid out in DIPs. Drawing and hit-testing both go through [`Scale::rect`],
//! so the pixels that are painted are the pixels that answer a pointer.

/// A rectangle in DIPs.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Rect {
        Rect { x, y, w, h }
    }

    pub fn right(&self) -> f32 {
        self.x + self.w
    }

    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }

    pub fn inset(&self, by: f32) -> Rect {
        Rect::new(
            self.x + by,
            self.y + by,
            (self.w - 2.0 * by).max(0.0),
            (self.h - 2.0 * by).max(0.0),
        )
    }
}

/// A point in device pixels of the window's client area.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PxPoint {
    pub x: i32,
    pub y: i32,
}

/// A rectangle in device pixels, the right and bottom edges excluded.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PxRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl PxRect {
    pub fn contains(&self, p: PxPoint) -> bool {
        p.x >= self.left && p.x < self.right && p.y >= self.top && p.y < self.bottom
    }

    pub fn width(&self) -> i32 {
        self.right - self.left
    }

    pub fn height(&self) -> i32 {
        self.bottom - self.top
    }

    pub fn is_empty(&self) -> bool {
        self.width() <= 0 || self.height() <= 0
    }
}

/// The display scale of one window: its dots per inch. 96 is 100 percent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scale {
    dpi: u32,
}

impl Scale {
    pub const IDENTITY: Scale = Scale { dpi: 96 };

    /// A window never reports less than 96; a lower value is a fault of the caller and
    /// reads as 100 percent.
    pub fn from_dpi(dpi: u32) -> Scale {
        Scale { dpi: dpi.max(96) }
    }

    pub fn dpi(&self) -> u32 {
        self.dpi
    }

    pub fn factor(&self) -> f32 {
        self.dpi as f32 / 96.0
    }

    /// DIPs to pixels, to the nearest.
    pub fn px(&self, dip: f32) -> i32 {
        (dip * self.factor()).round() as i32
    }

    /// Pixels to DIPs.
    pub fn dip(&self, px: i32) -> f32 {
        px as f32 / self.factor()
    }

    /// A rectangle in pixels. Its edges are rounded, not its size, so that rectangles which
    /// touch in DIPs still touch in pixels.
    pub fn rect(&self, r: Rect) -> PxRect {
        PxRect {
            left: self.px(r.x),
            top: self.px(r.y),
            right: self.px(r.right()),
            bottom: self.px(r.bottom()),
        }
    }
}
