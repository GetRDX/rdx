//! Internal owner protocols.
//! The runtime supplies deadlines and authenticates the parent pipe and terminal socket.
mod agent;
mod codec;
mod messages;
mod native;
pub use agent::*;
pub use native::*;
#[cfg(test)]
mod tests;

pub use codec::*;
pub use messages::*;

use std::io;

pub const PROTOCOL: u8 = 2;
pub const PARENT_PROTOCOL: u8 = 4;
pub const MAX_PARENT_FRAME: usize = 512 * 1024;
pub const MAX_TERMINAL_FRAME: usize = 16 * 1024;
pub const MAX_RESULT_QUERY_FRAME: usize = 1024;
pub const MAX_DEVICES: usize = 32;

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid owner frame")
}
