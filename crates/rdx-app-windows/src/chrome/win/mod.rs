//! The Win32 edge of the chrome: parts drawn on visuals of their own ([`surface`]), laid out
//! from the model ([`parts`]), kept and answered for by the session window's chrome
//! ([`session`]), the questions a guest link asks ([`prompt`]), the alert of a launch that
//! showed no window ([`alert`]), and what the chrome does with
//! the system: the clipboard's text ([`text_clipboard`]) and the saved choices ([`writer`]).

pub mod alert;
pub mod app;
pub mod parts;
pub mod prompt;
pub mod session;
pub mod surface;
pub use rdx_app_windows::kit::win::clipboard as text_clipboard;
pub mod writer;

#[cfg(test)]
mod tests;
