//! What the app's two shells share above the viewer core: the viewer owner in the app's own
//! process, how a launch becomes a window or is handed to the instance that runs already,
//! and what the app tells the core of this computer.
//!
//! The macOS shell (`apps/macos`, Swift) links this crate as a static library and reaches
//! the core through its generated bindings (the `bindings` feature); the Windows shell
//! (`rdx-app-windows`) calls it as Rust. This crate may depend on `rdx-control`, for the
//! installed locations and the owner's wire. The core below it never does, and neither this
//! crate nor anything under it enables `rdx-session`'s `host` feature: the app joins hosts
//! and admits nobody.
//!
//! Built: the viewer owner ([`owner`]), what it asks of a shell ([`app`]), what a launch
//! asks for ([`args`]) and the single instance that serves it or hands it over
//! ([`instance`]), and the start of the GPUI interface, which shows the home window in the
//! shells' place ([`interface_launch`]). With the `bindings` feature, the adapters the macOS shell calls through its
//! generated Swift bindings (`bindings`).

pub mod app;
pub mod args;
#[cfg(feature = "bindings")]
mod bindings;
pub mod instance;
pub mod interface_launch;
pub mod look;
pub mod owner;
pub mod prefs;
pub mod services;
pub mod settings;
#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod test_support;

#[cfg(feature = "bindings")]
uniffi::setup_scaffolding!();

pub use services::{platform, PlatformError};

/// Reinstalls the RDX app in-process for `app_pid` via `rdx-ops`, returning whether the repair
/// succeeded.
pub fn repair_app(app_pid: Option<u32>) -> bool {
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    {
        rdx_ops::ops_client::OpsClient::new().repair_app(app_pid)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        let _ = app_pid;
        false
    }
}

/// Handles the internal macOS clipboard worker mode before any AppKit startup.
/// The shell must exit immediately when this returns true. A normal launch returns false.
#[cfg(target_os = "macos")]
#[unsafe(no_mangle)]
pub extern "C" fn rdx_app_clipboard_worker() -> bool {
    let mut arguments = std::env::args_os().skip(1);
    if arguments.next().as_deref() != Some(std::ffi::OsStr::new("clipboard-worker"))
        || arguments.next().is_some()
    {
        return false;
    }
    let _ = rdx_clipboard::run();
    // The shell exits right after this returns, without Rust's own exit: what the worker
    // wrote is flushed here, or its last answer could stay in the buffer.
    let _ = std::io::Write::flush(&mut std::io::stdout());
    true
}
