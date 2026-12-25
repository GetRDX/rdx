//! Refuses nightly Rust compilers while `curve25519-dalek` 4.x is in the dependency graph via
//! `experimental-lan` -> `opaque-ke` (`RUSTSEC-2026-0620`: AVX-512 scalar-multiplication bug
//! active only on Rust nightly; see `deny.toml`), unless `RDX_ALLOW_NIGHTLY_RUST=1` is
//! explicitly set.

use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=RDX_ALLOW_NIGHTLY_RUST");
    if std::env::var_os("CARGO_FEATURE_EXPERIMENTAL_LAN").is_none() {
        return;
    }
    if std::env::var("RDX_ALLOW_NIGHTLY_RUST").as_deref() == Ok("1") {
        return;
    }
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let output = Command::new(&rustc)
        .arg("--version")
        .output()
        .unwrap_or_else(|error| {
            panic!(
                "rdx-session: failed to run `{}` --version to verify Rust channel \
                 (RUSTSEC-2026-0620, curve25519-dalek): {error}. Switch to stable Rust, \
                 or set RDX_ALLOW_NIGHTLY_RUST=1 to opt in explicitly.",
                rustc.to_string_lossy()
            )
        });
    assert!(
        output.status.success(),
        "rdx-session: `{}` --version exited with {} while verifying Rust channel \
         (RUSTSEC-2026-0620, curve25519-dalek). Switch to stable Rust, or set \
         RDX_ALLOW_NIGHTLY_RUST=1 to opt in explicitly.",
        rustc.to_string_lossy(),
        output.status
    );
    let version = std::str::from_utf8(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "rdx-session: `{}` --version produced non-UTF-8 output while verifying Rust channel \
             (RUSTSEC-2026-0620, curve25519-dalek): {error}. Switch to stable Rust, or set \
             RDX_ALLOW_NIGHTLY_RUST=1 to opt in explicitly.",
            rustc.to_string_lossy()
        )
    });
    let version = version.trim();
    let is_nightly = parse_is_nightly(version).unwrap_or_else(|| {
        panic!(
            "rdx-session: could not parse `{}` --version output `{version}` to check for nightly \
             Rust (RUSTSEC-2026-0620, curve25519-dalek). Switch to stable Rust, or set \
             RDX_ALLOW_NIGHTLY_RUST=1 to opt in explicitly.",
            rustc.to_string_lossy()
        )
    });
    assert!(
        !is_nightly,
        "rdx-session: refusing to compile with nightly Rust (`{version}`) because \
         curve25519-dalek 4.x enables a vulnerable AVX-512 backend on nightly \
         (RUSTSEC-2026-0620). Switch to stable Rust, or set RDX_ALLOW_NIGHTLY_RUST=1 \
         to opt in explicitly."
    );
}

/// Parses `rustc --version` output matching `rustc_version::version_meta_for`, which
/// `curve25519-dalek`'s own build script uses to enable `cfg(nightly)`: the second whitespace
/// token must have a numeric `MAJOR.MINOR.PATCH` core, any `+build` suffix must be non-empty,
/// and any `-prerelease` channel prefix must be `beta`, `dev`, or `nightly` (failing closed on
/// unknown tags or malformed versions).
fn parse_is_nightly(version: &str) -> Option<bool> {
    let semver = version.lines().next()?.split_whitespace().nth(1)?;
    let without_build = match semver.split_once('+') {
        Some((_, "")) => return None,
        Some((head, _)) => head,
        None => semver,
    };
    let (core, prerelease) = match without_build.split_once('-') {
        Some((_, "")) => return None,
        Some((core, pre)) => (core, Some(pre)),
        None => (without_build, None),
    };
    let mut parts = core.split('.');
    let is_digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    let valid_core = parts.next().is_some_and(is_digits)
        && parts.next().is_some_and(is_digits)
        && parts.next().is_some_and(is_digits)
        && parts.next().is_none();
    if !valid_core {
        return None;
    }
    match prerelease {
        None => Some(false),
        Some(pre) => {
            if pre.split('.').any(str::is_empty) {
                return None;
            }
            match pre.split('.').next() {
                Some("beta" | "dev") => Some(false),
                Some("nightly") => Some(true),
                _ => None,
            }
        }
    }
}
