//! The RDX app for Linux: one executable on GTK 4, over `rdx-app` and the viewer core, which it
//! calls as Rust.
//!
//! `rdx-app-linux <device>` or `rdx-app-linux --lan <address>` opens one session window by hand
//! and ends with it; `rdx-app-linux --rdx-public <socket> <nonce>` is the app started for a
//! terminal's join, served by the channel's single instance. A session window shows one
//! session: the picture decoded by VA-API or the system's openh264 and drawn with OpenGL,
//! keyboard, pointer, wheel and the host's cursor, and the core's sentences over the picture.
//! With no arguments it hands over to the GPUI interface, the home window. On any other platform the executable says in
//! one line that it has no shell and exits with a status that is no success.

#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

mod args;
mod audio;
mod closing;
mod colour;
mod decode;
mod egl_cache;
mod feed;
mod keys;
mod pill_rules;
mod pointer;
mod present_log;

#[cfg(target_os = "linux")]
mod linux;

use std::process::ExitCode;

/// What the executable says where it has no shell at all.
#[cfg(not(target_os = "linux"))]
const REFUSAL: &str = "The RDX app's Linux shell runs on Linux only.";

#[cfg(not(target_os = "linux"))]
fn main() -> ExitCode {
    eprintln!("{REFUSAL}");
    ExitCode::FAILURE
}

#[cfg(target_os = "linux")]
fn main() -> ExitCode {
    linux::main()
}
