//! The publisher's signature on the manifest `rdx update` acts on: an Ed25519 signature over
//! the manifest's exact bytes, by the key of this build's channel that was compiled in
//! (`update-keys/<channel>.pub`, see `build.rs`). Every platform checks it, before the manifest
//! is read, so whoever can write to the update address but does not hold the channel's key
//! cannot name a build for this one to install.
//!
//! A signature file holds the 64-byte signature as 128 lowercase hexadecimal digits and at
//! most one newline, as `rdx-update-sign sign` writes it beside the manifest
//! (`v<…>/manifest.json.sig`).
use super::manifest::Channel;
use ring::signature::{UnparsedPublicKey, ED25519};

/// The largest signature file read.
pub const MAX_SIGNATURE_BYTES: u64 = 1024;
#[cfg(not(rdx_update_test_feed))]
const DEVELOPMENT_KEY: &str = env!("RDX_UPDATE_KEY_DEVELOPMENT");
/// A test build of the development channel trusts the throwaway key it was built with in place
/// of the committed one (`build.rs`, `emit_update_test_feed`); no published build has it, since
/// `build.rs` and `scripts/publish_dev_build.sh` keep test builds unpublished
/// (`fetch::TEST_BUILD_MARKER`).
#[cfg(rdx_update_test_feed)]
const DEVELOPMENT_KEY: &str = env!("RDX_UPDATE_TEST_KEY");
const RELEASE_KEY: &str = env!("RDX_UPDATE_KEY_RELEASE");
const KEY_BYTES: usize = 32;
const SIGNATURE_BYTES: usize = 64;

/// What is said of a manifest whose signature is not its channel's key's over its bytes.
pub const UNTRUSTED: &str = "The published update manifest is not signed by this channel's publisher, so this rdx does not trust it. Nothing was installed.";

/// A channel's Ed25519 public key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicKey([u8; KEY_BYTES]);

impl PublicKey {
    /// The key compiled in for `channel`.
    pub fn of(channel: Channel) -> Result<Self, String> {
        let text = match channel {
            Channel::Development => DEVELOPMENT_KEY,
            Channel::Release => RELEASE_KEY,
        };
        Self::from_text(text).ok_or_else(|| {
            format!(
                "This rdx holds no valid publisher key for the {} channel. Nothing was installed.",
                channel.name()
            )
        })
    }

    /// The key a public key file holds: 64 lowercase hexadecimal digits and at most one
    /// newline.
    pub fn from_text(text: &str) -> Option<Self> {
        unhex_line(text.as_bytes()).map(Self)
    }
}

/// Whether `signature`, a signature file's bytes, is `key`'s signature of exactly `manifest`.
pub fn check(manifest: &[u8], signature: &[u8], key: &PublicKey) -> Result<(), String> {
    let signature: [u8; SIGNATURE_BYTES] = unhex_line(signature).ok_or(UNTRUSTED)?;
    UnparsedPublicKey::new(&ED25519, &key.0)
        .verify(manifest, &signature)
        .map_err(|_| UNTRUSTED.to_owned())
}

/// The N bytes `text` spells as lowercase hexadecimal digits, followed by at most one newline.
fn unhex_line<const N: usize>(text: &[u8]) -> Option<[u8; N]> {
    let digits = text.strip_suffix(b"\n").unwrap_or(text);
    if digits.len() != 2 * N {
        return None;
    }
    let value = |digit: u8| match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        _ => None,
    };
    let mut bytes = [0; N];
    let (pairs, _) = digits.as_chunks::<2>();
    for (byte, &[high, low]) in bytes.iter_mut().zip(pairs) {
        *byte = value(high)? << 4 | value(low)?;
    }
    Some(bytes)
}
