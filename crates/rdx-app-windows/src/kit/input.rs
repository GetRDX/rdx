//! What the kit is told by the window: keys and the primary pointer, already translated
//! from Win32 messages at the edge so that every path below it is plain Rust.

use super::geometry::PxPoint;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Tab,
    Enter,
    Space,
    Escape,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    Backspace,
    Delete,
    Insert,
    /// A letter key, A to Z, by its capital: what Ctrl+A, Ctrl+C and the like are made of.
    Letter(char),
    /// Any key the kit has no use for. It is reported as not handled.
    Other,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyPhase {
    Down,
    Up,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyEvent {
    pub key: Key,
    pub phase: KeyPhase,
    pub modifiers: Modifiers,
    /// A key-down the keyboard repeated while the key was held.
    pub is_repeat: bool,
}

impl KeyEvent {
    pub const fn down(key: Key) -> KeyEvent {
        KeyEvent {
            key,
            phase: KeyPhase::Down,
            modifiers: Modifiers {
                shift: false,
                ctrl: false,
                alt: false,
            },
            is_repeat: false,
        }
    }

    pub const fn up(key: Key) -> KeyEvent {
        KeyEvent {
            phase: KeyPhase::Up,
            ..KeyEvent::down(key)
        }
    }

    pub const fn with_shift(self) -> KeyEvent {
        KeyEvent {
            modifiers: Modifiers {
                shift: true,
                ..self.modifiers
            },
            ..self
        }
    }
}

/// The primary pointer button and where the pointer is, in client pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointerEvent {
    Move(PxPoint),
    Down(PxPoint),
    /// The second press of a double click.
    DoubleDown(PxPoint),
    Up(PxPoint),
    /// The pointer left the window.
    Leave,
    /// The window lost the pointer capture it asked for, or the press was cancelled.
    CaptureLost,
}
