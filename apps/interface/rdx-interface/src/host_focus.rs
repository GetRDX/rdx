//! Letting another app's window come forward. macOS brings another app's window to the front
//! only once the active app yields to it, so the interface yields activation to RDX Host just
//! before it asks the host for its permission window (the Mac app's `showPermissionSetup`), and
//! to the RDX app just before it hands it a pasted guest link.
//!
//! Windows has the same rule in another form: a process may take the foreground only if it is
//! the foreground process, was started by it, or the foreground process allowed it. Pasting a
//! guest link hands the link from the interface (the foreground process, as the person has just
//! used it) to `rdx app-bridge`, to the app's guest launch (`--rdx-guest`), to the running app.
//! The guest launch is a grandchild of the interface, so its own `AllowSetForegroundWindow` for
//! the app's server (`crates/rdx-app/src/instance/place/windows.rs`, `allow_foreground`) is a
//! right it does not hold, and the app's window, or its "Connect to <host>?" question, would
//! likely open behind the interface. So the interface, while it is the foreground process, lets
//! any process take the foreground. This is not yet run on hardware.
//!
//! Where no operating system asks (Linux), it does nothing.

/// Yields activation to the app whose bundle identifier is `bundle_id`, which need not be
/// running yet. Does nothing off the main thread.
#[cfg(target_os = "macos")]
pub fn yield_to(bundle_id: &str) {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSApplication;
    use objc2_foundation::NSString;

    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    // Only the running interface calls this (the hub's runner and the home window's paste), on
    // its main thread, so the shared application is the one GPUI made and no plain one is made
    // in its place.
    NSApplication::sharedApplication(mtm)
        .yieldActivationToApplicationWithBundleIdentifier(&NSString::from_str(bundle_id));
}

/// Lets any process take the foreground once. The bundle identifier is a macOS notion and is
/// not used here. Where this process is not the foreground process the system refuses, and the
/// app's window stays where it is, which is all that is lost.
#[cfg(target_os = "windows")]
pub fn yield_to(_bundle_id: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow};
    // SAFETY: a plain call with a constant that names no process; it changes nothing but who
    // may take the foreground next.
    unsafe { AllowSetForegroundWindow(ASFW_ANY) };
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn yield_to(_bundle_id: &str) {}
