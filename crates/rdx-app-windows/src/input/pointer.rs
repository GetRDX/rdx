//! Pointer positions, buttons and wheel steps in the wire's terms.
//!
//! The core coalesces pointer moves and wheel steps itself (one packet per 16 ms), so
//! nothing here holds an event back.

/// A rectangle of the client area, in pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// The wire's coordinates run from 0 to this across the picture.
const WIRE_RANGE: f64 = 65535.0;

/// A client position in the wire's coordinates. None outside the picture, unless
/// `is_clamped` (a button is held and the pointer captured), when it is the nearest edge.
pub fn wire_point(picture: Rect, x: f64, y: f64, is_clamped: bool) -> Option<(u16, u16)> {
    if !(picture.width > 0.0 && picture.height > 0.0 && x.is_finite() && y.is_finite()) {
        return None;
    }
    let across = (x - picture.x) / picture.width;
    let down = (y - picture.y) / picture.height;
    let is_inside = (0.0..=1.0).contains(&across) && (0.0..=1.0).contains(&down);
    if !is_inside && !is_clamped {
        return None;
    }
    let wire = |fraction: f64| (fraction.clamp(0.0, 1.0) * WIRE_RANGE).round() as u16;
    Some((wire(across), wire(down)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButton {
    Primary,
    Secondary,
    Middle,
    Back,
    Forward,
}

const BUTTONS: [MouseButton; 5] = [
    MouseButton::Primary,
    MouseButton::Secondary,
    MouseButton::Middle,
    MouseButton::Back,
    MouseButton::Forward,
];

/// The buttons that went down over the picture and are not up yet.
#[derive(Default)]
pub struct Buttons {
    down: u8,
}

impl Buttons {
    fn bit(button: MouseButton) -> u8 {
        match button {
            MouseButton::Primary => 1,
            MouseButton::Secondary => 2,
            MouseButton::Middle => 4,
            MouseButton::Back => 8,
            MouseButton::Forward => 16,
        }
    }

    /// A button went down over the picture. True when it is the first: capture the pointer.
    pub fn press(&mut self, button: MouseButton) -> bool {
        let is_first = self.down == 0;
        self.down |= Self::bit(button);
        is_first
    }

    /// A button went up. None when it did not go down over the picture, and the host is
    /// told nothing; otherwise whether it was the last: let the pointer go.
    pub fn release(&mut self, button: MouseButton) -> Option<bool> {
        if self.down & Self::bit(button) == 0 {
            return None;
        }
        self.down &= !Self::bit(button);
        Some(self.down == 0)
    }

    pub fn is_any_down(&self) -> bool {
        self.down != 0
    }

    /// The buttons that are down, which are down no more: the capture was taken away.
    pub fn take_all(&mut self) -> Vec<MouseButton> {
        let down = std::mem::take(&mut self.down);
        BUTTONS
            .into_iter()
            .filter(|button| down & Self::bit(*button) != 0)
            .collect()
    }
}

/// `WHEEL_DELTA`: what Windows counts for one notch.
const NOTCH: f64 = 120.0;
/// What the web viewer sends for one notch, in the wire's pixels.
const PIXELS_PER_NOTCH: f64 = 100.0;

/// A wheel message's delta in the wire's pixels. The wire's positive is down and right;
/// Windows's is up (away from the person) and right.
pub fn wheel_pixels(delta: i16, is_horizontal: bool) -> f64 {
    let pixels = f64::from(delta) / NOTCH * PIXELS_PER_NOTCH;
    if is_horizontal {
        pixels
    } else {
        -pixels
    }
}
