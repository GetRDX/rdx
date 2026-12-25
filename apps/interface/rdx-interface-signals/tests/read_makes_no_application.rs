//! On macOS, `read` on the main thread before the app has made its NSApplication must not make
//! one: AppKit would make a plain NSApplication, and GPUI's own application class, made later,
//! then fails ("platform ivar is missing"). It runs on the process's main thread, so the test
//! harness, which runs tests on other threads, is off for it (`harness = false`).

#[cfg(target_os = "macos")]
fn main() {
    // Support `cargo nextest` test discovery (`--list --format terse` / `--ignored`) while
    // keeping `harness = false` so the check runs on the process's main thread.
    if std::env::args().skip(1).any(|arg| arg == "--list") {
        if !std::env::args().skip(1).any(|arg| arg == "--ignored") {
            println!("read_makes_no_application: test");
        }
        return;
    }
    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {
        /// AppKit's application global, null until something makes the shared application.
        static NSApp: *mut std::ffi::c_void;
    }
    // SAFETY: a plain read of AppKit's global on the main thread, which is where AppKit sets it.
    let application = || unsafe { (&raw const NSApp).read_volatile() };
    assert!(application().is_null(), "an application existed already");
    let reading = rdx_interface_signals::read();
    assert!(
        application().is_null(),
        "read made the shared NSApplication"
    );
    assert_eq!(reading.dark, None, "the appearance was read without an app");
    assert!(
        reading.increased_contrast.is_some(),
        "the display options were not read"
    );
}

#[cfg(not(target_os = "macos"))]
fn main() {}
