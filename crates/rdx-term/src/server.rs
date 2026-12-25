//! The identity of the user's default tmux server and the `server_epoch` derived from it.
//! Ported from `tmuxServerEpoch` and `sameTmuxServerSocket` (`tmuxRpcV2.ts`).
//!
//! The epoch covers the socket's path, device, inode and creation generation and two
//! random values the helper stores in the server's global user options with set-if-absent
//! semantics, so restarting the helper keeps the epoch and recreating the server changes it.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use sha2::{Digest, Sha256};

use crate::error::HelperError;
use crate::protocol::limits::IDENTIFIER_CHARS;

/// The global user option holding the server's lifetime discriminator.
pub const LIFETIME_OPTION: &str = "@stdio_v2_server_lifetime";
/// The global user option holding the server's command nonce.
pub const NONCE_OPTION: &str = "@stdio_v2_server_nonce";

/// One live default server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerIdentity {
    /// The socket's canonical path.
    pub path: String,
    pub device: u64,
    pub inode: u64,
    /// The socket's creation time in nanoseconds (its change time where the file system
    /// keeps no birth time), in decimal.
    pub generation: String,
    pub lifetime: String,
    pub nonce: String,
}

/// The epoch of `identity`: SHA-256 over its fields, in unpadded base64url (43 characters).
pub fn server_epoch(identity: &ServerIdentity) -> Result<String, HelperError> {
    if !is_generation(&identity.generation) {
        return Err(HelperError::fatal(
            "server_generation_invalid",
            "The default tmux socket creation generation is invalid",
        ));
    }
    if !is_identifier(&identity.lifetime) {
        return Err(HelperError::fatal(
            "server_lifetime_invalid",
            "The default tmux server lifetime discriminator is invalid",
        ));
    }
    if !is_identifier(&identity.nonce) {
        return Err(HelperError::fatal(
            "server_nonce_invalid",
            "The default tmux server nonce is invalid",
        ));
    }
    let mut digest = Sha256::new();
    digest.update(b"stdio-tmux-v2\0");
    for part in [
        identity.path.as_str(),
        &identity.device.to_string(),
        &identity.inode.to_string(),
        &identity.generation,
        &identity.lifetime,
    ] {
        digest.update(part.as_bytes());
        digest.update(b"\0");
    }
    digest.update(identity.nonce.as_bytes());
    Ok(URL_SAFE_NO_PAD.encode(digest.finalize()))
}

/// A 256-bit value in unpadded base64url, as the epoch, subscriptions and the server's two
/// options are written.
pub fn is_identifier(value: &str) -> bool {
    value.len() == IDENTIFIER_CHARS
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// `[1-9]\d{0,31}`.
fn is_generation(value: &str) -> bool {
    let bytes = value.as_bytes();
    (1..=32).contains(&bytes.len()) && bytes[0] != b'0' && bytes.iter().all(u8::is_ascii_digit)
}

#[cfg(test)]
mod tests {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;

    use super::*;

    fn identity() -> ServerIdentity {
        ServerIdentity {
            path: "/private/tmp/tmux-501/default".into(),
            device: 1,
            inode: 2,
            generation: "100".into(),
            lifetime: "A".repeat(43),
            nonce: "B".repeat(43),
        }
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn the_epoch_is_the_node_helpers_digest_of_the_identity() {
        // `printf 'stdio-tmux-v2\0<path>\01\02\0100\0<A x 43>\0<B x 43>' | sha256sum`
        let epoch = server_epoch(&identity()).unwrap();
        assert_eq!(epoch.len(), 43);
        assert_eq!(
            hex(&URL_SAFE_NO_PAD.decode(&epoch).unwrap()),
            "9af71683d41d10c3ee8cd592c8dc7a3268f0ad2b90f7f3f437bd7bdc8be55ade"
        );
    }

    #[test]
    fn every_part_of_the_identity_changes_the_epoch() {
        let epoch = server_epoch(&identity()).unwrap();
        for changed in [
            ServerIdentity {
                path: "/tmp/tmux-501/other".into(),
                ..identity()
            },
            ServerIdentity {
                device: 3,
                ..identity()
            },
            ServerIdentity {
                inode: 3,
                ..identity()
            },
            ServerIdentity {
                generation: "101".into(),
                ..identity()
            },
            ServerIdentity {
                lifetime: "C".repeat(43),
                ..identity()
            },
            ServerIdentity {
                nonce: "C".repeat(43),
                ..identity()
            },
        ] {
            assert_ne!(server_epoch(&changed).unwrap(), epoch, "{changed:?}");
        }
    }

    #[test]
    fn a_malformed_identity_is_refused_as_fatal() {
        for (changed, code) in [
            (
                ServerIdentity {
                    generation: "0".into(),
                    ..identity()
                },
                "server_generation_invalid",
            ),
            (
                ServerIdentity {
                    generation: "0100".into(),
                    ..identity()
                },
                "server_generation_invalid",
            ),
            (
                ServerIdentity {
                    generation: "1".repeat(33),
                    ..identity()
                },
                "server_generation_invalid",
            ),
            (
                ServerIdentity {
                    lifetime: "A".repeat(42),
                    ..identity()
                },
                "server_lifetime_invalid",
            ),
            (
                ServerIdentity {
                    lifetime: format!("{}=", "A".repeat(42)),
                    ..identity()
                },
                "server_lifetime_invalid",
            ),
            (
                ServerIdentity {
                    nonce: format!("{}+", "B".repeat(42)),
                    ..identity()
                },
                "server_nonce_invalid",
            ),
        ] {
            let refusal = server_epoch(&changed).unwrap_err();
            assert_eq!(refusal.code, code, "{changed:?}");
            assert!(refusal.fatal);
        }
    }
}
