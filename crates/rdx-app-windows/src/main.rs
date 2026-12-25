//! The RDX app for Windows: one executable on Win32 and DirectComposition, with a small
//! drawn kit (Direct2D and DirectWrite) and UI Automation providers for every drawn control,
//! over `rdx-app` and the viewer core, which it calls as Rust.
//!
//! With no arguments it is the app: the channel's single instance, which hands its home window
//! to the GPUI interface beside it, where the devices are listed and chosen.
//! `rdx-app-windows --rdx-public <socket> <nonce>` is the app started for a terminal's join
//! ([`chrome::win::app`]). `rdx-app-windows <device>` or `rdx-app-windows --lan <address>`
//! opens one session window by hand and ends with it. A session window presents one session
//! from the core ([`window`]), with keyboard, pointer, wheel and the host's cursor
//! ([`input`]), and the pill, state cards, statistics and toast over the picture
//! ([`chrome`]). On any other platform the executable says in one line that it has no shell
//! and exits with a status that is no success.

// Off Windows the modules below are built only for their tests: the shell that calls them
// is the Windows edge, which is not compiled there.
#![cfg_attr(not(windows), allow(dead_code))]
// An app opens no console. A test binary keeps one, for its harness's output.
#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

mod chrome;
mod input;
mod window;

use std::process::ExitCode;

/// What the executable says where it has no shell at all.
#[cfg(not(windows))]
const REFUSAL: &str = "The RDX app's Windows shell runs on Windows only.";

#[cfg(not(windows))]
fn main() -> ExitCode {
    eprintln!("{REFUSAL}");
    ExitCode::FAILURE
}

#[cfg(windows)]
fn main() -> ExitCode {
    window::win::main()
}
