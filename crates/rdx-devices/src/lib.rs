//! The list of devices this computer can join, once, for `rdx`, `rdx tui` and the app: what
//! is loaded, how it is grouped and what each row says.
//!
//! It depends on `rdx-session` without `host`, never on `rdx-control`, and asks Tailscale
//! only through `rdx_session::LocalTailscale` as `rdx_session::find_local_tailscale` found
//! it: the one lookup and its refusals bind every front. It lets nobody in anywhere. A
//! status check asks a host what it would answer this device, and the host judges.
//!
//! What moves here from the CLI, behaviour unchanged: Tailscale listing and probing with
//! their limits and the pause after a refusal, the tracked machines and their file, the
//! grouping (Local, Tailscale, Not responding, Offline), refresh pacing, the wording of a row and the
//! platform-free pairing code entry machine. Terminal front-ends, installed locations,
//! pairing-store access and viewer-owner wire decoding stay with the caller.
//!
//! Nothing of a row (a name, an address) and nothing of a code is logged from here.

pub mod code_entry;
pub mod device_groups;
pub mod device_names;
pub mod discovery;
pub mod quality;
pub mod rows;
pub mod settings;
/// `Refusing` says who is left unasked only where a front keeps a list that follows.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub mod settle;
pub mod tracked_devices;
pub mod updates;

pub mod state_file;
