//! The chrome over the video. What it shows and decides is plain Rust, shared with the Linux
//! shell in `rdx-app-chrome` and re-exported here under the names the Windows edge uses; where
//! things stand on the Windows kit's surfaces ([`layout`]) and the Win32 edge (`win`) are this
//! crate's own.

#[cfg(windows)]
pub use rdx_app_chrome::*;

pub mod layout;

#[cfg(windows)]
pub mod win;
