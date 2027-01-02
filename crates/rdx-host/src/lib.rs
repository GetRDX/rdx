// One application's window in place of the desktop (the app-stream design): the machine of the
// loop of a session without a WebRTC peer, which the Windows host compiles and never turns.
#[cfg(any(
    all(target_os = "macos", feature = "development-session"),
    all(target_os = "windows", feature = "windows-owned-session"),
    all(target_os = "linux", feature = "linux-direct-session")
))]
pub mod app_window;
// The size a Linux host's Direct sessions encode at, from the capture size rules' one C copy.
#[cfg(all(target_os = "linux", feature = "linux-direct-session"))]
pub mod capture_size;
pub mod desktop_features;
#[cfg(all(target_os = "macos", feature = "development-session"))]
pub mod direct_encoder;
// A guest's H.264 and HEVC video, from the Direct encoder above (feature `guest-links`).
#[cfg(all(
    target_os = "macos",
    feature = "development-session",
    feature = "guest-links"
))]
pub mod guest_video;
// The display switch (the display-switch design, section 5) is shared by the macOS host and the
// Windows host, as the loop of a session without a WebRTC peer is, and its totals by their
// Direct media.
#[cfg(any(
    all(target_os = "macos", feature = "development-session"),
    all(target_os = "windows", feature = "windows-owned-session"),
    all(target_os = "linux", feature = "linux-direct-session")
))]
pub mod display_switch;
// Native stills (the native-screenshot design): the machine of the loop of a session without a WebRTC peer that
// settled `stills`, which only the macOS host gives a platform; the others compile it and never turn it.
#[cfg(any(
    all(target_os = "macos", feature = "development-session"),
    all(target_os = "windows", feature = "windows-owned-session"),
    all(target_os = "linux", feature = "linux-direct-session")
))]
pub mod stills;
#[cfg(feature = "windows-capture-adapter")]
pub mod windows_capture;

#[cfg(any(
    feature = "development-session",
    feature = "windows-owned-session",
    feature = "linux-direct-session"
))]
pub mod tailscale_policy;

// Pure-Rust media primitives inlined for the public export.
pub mod media_primitives;
