//! The words a host reports of itself, field by field: in its local status
//! (`rdx_control::HostSnapshot`) and in its answer to a viewer's status check
//! (`rdx_session::HostStatus`). Every reader that accepts or refuses a host's words takes
//! them from here, so a word one host platform sends is not readable on one path and refused
//! on another.
//!
//! The writers: rdx-host's `public_host.rs` (macOS), `windows_owned.rs` (`capabilities`,
//! `snapshot`) and `linux_session.rs`. The experimental sessions that listen on Tailscale
//! alone (`linux_session.rs` `serve`, `windows_session.rs`) answer a status check with
//! `unverified` and `unavailable`, which are not here on purpose: they say that the host
//! reports no ordinary status, and every reader reads them as an answer it cannot read.

/// `listener`.
pub const LISTENER: &[&str] = &["starting", "listening", "stopping", "stopped", "failed"];

/// `screen_capture`, `accessibility` and `event_posting`. A macOS or Linux host says
/// `granted`; a Windows host, which has no grant to ask for, says `verified` once its desktop
/// preflight has confirmed it.
pub const PERMISSION: &[&str] = &["unknown", "granted", "verified", "not_granted"];

/// `desktop`. `preflight_verified` is a Windows host's, after its desktop preflight.
/// `not_served` is only in a host's answer to a viewer, never in its own local status: the host
/// serves no session now (no `direct` session, the only one any host runs), so it is available
/// to nobody whatever its desktop would do. A host whose desktop operation failed says
/// `operation_failed` instead, which is also not available.
pub const DESKTOP: &[&str] = &[
    "not_attempted",
    "not_served",
    "verification_pending",
    "preflight_verified",
    "capture_observed",
    "capture_observed_input_ready",
    "operation_failed",
];

/// The `desktop` word a host gives a viewer, from its own `desktop` and whether it serves a
/// session now. A host that serves none says `not_served` in place of what it found of its
/// desktop, which is then no promise of a session, but keeps `operation_failed`: that failure
/// happened and is the owner's to see, and it reads as not available all the same.
pub fn served_desktop(desktop: &str, serves: bool) -> &str {
    if serves || desktop == "operation_failed" {
        desktop
    } else {
        "not_served"
    }
}

/// `occupancy`.
pub const OCCUPANCY: &[&str] = &[
    "vacant",
    "admitting",
    "in_use",
    "draining",
    "cleanup_uncertain",
];
