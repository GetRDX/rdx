//! The RDX app for Windows, as a library the executable and the kit's own tests share.
//!
//! The drawn kit lives in [`kit`]: controls with no knowledge of sessions or devices. Its
//! state machines, layout, hit-testing, focus order and automation tree are plain Rust and
//! build on every platform; only the Win32, Direct2D and UI Automation edges are Windows.

pub mod kit;
