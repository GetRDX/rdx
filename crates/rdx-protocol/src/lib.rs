//! The items every RDX component agrees on that need no platform code: the session protocol
//! number, the public port, the build channel, the hosting instance, the mobile invitation
//! (`qr_invitation`) and where a guest link may go (`guest`).
//!
//! `rdx-control` re-exports the constants and the hosting instance, so
//! `rdx_control::SESSION_PROTOCOL` and the rest name these very items, and its
//! `invitation::qr::QrInvitation` draws this crate's invitation. They live apart so that the
//! viewer core can use `rdx-session` and read an invitation without `rdx-control`, whose local
//! control sockets and installed paths are desktop code. Nothing here may gain a platform gate
//! or a dependency that has one.

pub mod guest;
pub mod host_words;
pub mod qr_invitation;

use serde::{Deserialize, Serialize};
use std::io;

pub const SESSION_PROTOCOL: u8 = 4;
/// The TCP port a host's signaling listens on, and the UDP port RDX Direct prefers.
pub const PUBLIC_PORT: u16 = 49379;
pub const CHANNEL: &str = match option_env!("RDX_BUILD_CHANNEL") {
    Some(channel) => channel,
    None => "release",
};

/// Whether `value` is 64 lowercase hexadecimal digits, the form of every nonce and of a
/// hosting instance.
pub fn valid_nonce(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct HostInstance(String);

impl HostInstance {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for HostInstance {
    type Error = io::Error;

    fn try_from(value: String) -> io::Result<Self> {
        if valid_nonce(&value) {
            Ok(Self(value))
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid hosting instance",
            ))
        }
    }
}

impl std::str::FromStr for HostInstance {
    type Err = io::Error;

    fn from_str(value: &str) -> io::Result<Self> {
        value.to_owned().try_into()
    }
}

impl From<HostInstance> for String {
    fn from(instance: HostInstance) -> Self {
        instance.0
    }
}

impl std::fmt::Display for HostInstance {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(self.as_str())
    }
}
