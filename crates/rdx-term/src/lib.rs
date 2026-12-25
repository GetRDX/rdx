//! `rdx-term`: the tmux side of the phone app's terminal workspaces.
//!
//! It replaces the Node helper `stdio-helper tmux-rpc --protocol 2` and speaks the same
//! "stdio-tmux" version 2 frames (`apps/ios/StdioHelper/PROTOCOL.md`), so the Swift client
//! does not change. The wire protocol (`protocol`), the tmux version check (`version`),
//! the topology reader and the bounded pane capture need no tmux process; `runtime`
//! drives the user's tmux. The control-mode parser, the pane replay and the reserved-sequence
//! filter move with pane streaming.

pub mod command;
pub mod error;
pub mod protocol;
mod record;
pub mod replay;
#[cfg(unix)]
pub mod runtime;
pub mod server;
#[cfg(unix)]
mod socket;
#[cfg(unix)]
pub mod tmux;
pub mod topology;
pub mod version;
