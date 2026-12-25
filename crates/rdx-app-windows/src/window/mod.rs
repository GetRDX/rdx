//! The session window: one `HWND`, one composition tree, one presenter and one session of
//! the viewer core.
//!
//! What decides something is plain Rust and runs without a window: the command line
//! ([`args`]), where the picture goes in the client area and when a new picture size takes
//! effect ([`layout`]), what a monitor or DPI change asks of the presenter and how often a
//! lost device is asked for again ([`display`]), which of the chrome's failures are logged
//! ([`failures`]), the order in which a session and its presenter are taken down
//! ([`lifecycle`]), how a window that shows one application's window is sized and moved
//! ([`app_stream`]), what the sound output does as output devices come, go and change
//! ([`sound`]), and the values of the `rdx` URL scheme ([`scheme`]). The Win32 edge is
//! [`win`].

pub mod app_stream;
pub mod args;
pub mod display;
pub mod failures;
pub mod guest;
pub mod layout;
pub mod lifecycle;
pub mod mic;
pub mod scheme;
pub mod sound;
#[cfg(windows)]
pub mod win;

#[cfg(test)]
mod tests;
