//! A build may be compiled with `RDX_GUEST_PLAN_KEY`, the 64-hex-digit Ed25519 public key that
//! its channel's guest plans are signed with. A build without it mints no link. A value that is
//! not 64 hex digits, or not a point a signature can verify against, stops the build, so a
//! mistyped key cannot ship as a build that refuses every plan.
//!
//! It may also be compiled with `RDX_WEB_GRANT_KEY`, the Ed25519 public key Web Connect grants are
//! signed with (`docs/web-connect.md`), checked the same way and refused where it equals the guest
//! plan key: the two keys are kept apart (owner decision, 2026-10-29). A build without it takes no
//! web session.
//!
//! A relay build is compiled with `RDX_RELAY_BUILD_ID`, which the page package built with it
//! carries too (`src/page_package.rs`); an id that is not 1 to 64 characters of letters, digits
//! and `. _ + -` stops the build.

use ed25519_dalek::VerifyingKey;

fn main() {
    println!("cargo:rerun-if-env-changed=RDX_GUEST_PLAN_KEY");
    println!("cargo:rerun-if-env-changed=RDX_WEB_GRANT_KEY");
    println!("cargo:rerun-if-env-changed=RDX_BUILD_CHANNEL");
    println!("cargo:rerun-if-env-changed=RDX_RELAY_BUILD_ID");
    if let Ok(id) = std::env::var("RDX_RELAY_BUILD_ID") {
        checked_build_id(&id);
    }
    let plan = std::env::var("RDX_GUEST_PLAN_KEY")
        .ok()
        .map(|key| checked_key("RDX_GUEST_PLAN_KEY", &key));
    if let Ok(key) = std::env::var("RDX_WEB_GRANT_KEY") {
        let grant = checked_key("RDX_WEB_GRANT_KEY", &key);
        assert!(
            plan != Some(grant),
            "RDX_WEB_GRANT_KEY must not be the guest plan key: Web Connect grants have a key of their own"
        );
    }
}

/// The id goes into sentences and into the package's `build-id` file, so it is kept to one plain
/// word.
fn checked_build_id(id: &str) {
    let is_plain = id
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'+' | b'-'));
    assert!(
        (1..=64).contains(&id.len()) && is_plain,
        "RDX_RELAY_BUILD_ID must be 1 to 64 characters of letters, digits and . _ + -"
    );
}

fn checked_key(name: &str, text: &str) -> [u8; 32] {
    let bytes = hex_key(text)
        .unwrap_or_else(|| panic!("{name} must be 64 hex digits, an Ed25519 public key"));
    // A weak point verifies nothing, and nor does a non-canonical spelling of a point, since a
    // signer's own key is always canonical.
    let point = VerifyingKey::from_bytes(&bytes);
    assert!(
        point.is_ok_and(
            |point| !point.is_weak() && point.to_edwards().compress().to_bytes() == bytes
        ),
        "{name} is not an Ed25519 public key a signature can be verified against"
    );
    bytes
}

fn hex_key(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 || !text.is_ascii() {
        return None;
    }
    let mut bytes = [0u8; 32];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(bytes)
}
