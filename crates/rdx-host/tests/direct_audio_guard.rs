//! What a release host may be built with, as the build script decides it. A release host shares
//! its sound: the `direct-audio` feature (the Direct audio design), which brings libopus in, is
//! built on every channel. The Windows and Linux hosts' Direct sessions (`windows-direct-session`,
//! `linux-direct-session`) are built on every channel: whether a release host serves one is the
//! release switch's to say (docs/direct.md, "Release readiness", §23.1). Guest links (`guest-links`) are built on every channel too: the
//! account's plan unlocks them (docs/app-plans.md). A build without `RDX_BUILD_CHANNEL` is a
//! release build (`rdx_protocol::CHANNEL`).
//!
//! Cargo runs a build script with the environment it sets for it, so the test builds the
//! script itself and runs it with exactly that: each feature as `CARGO_FEATURE_<NAME>` and the
//! channel as `RDX_BUILD_CHANNEL`. The target is named as one the script compiles nothing for,
//! so a script that lets the build go on ends there.

use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::OnceLock;

/// Every feature the script reads, so that none reaches a run from the test's own environment.
const FEATURES: [&str; 6] = [
    "DIRECT_AUDIO",
    "DEVELOPMENT_SESSION",
    "EXPERIMENTAL_X11_SESSION",
    "GUEST_LINKS",
    "LINUX_DIRECT_SESSION",
    "WINDOWS_DIRECT_SESSION",
];

/// The channels that build a release host: release, none, and any other name.
const RELEASE_CHANNELS: [Option<&str>; 4] = [Some("release"), None, Some("beta"), Some("")];

/// `build.rs`, compiled once.
fn build_script() -> &'static PathBuf {
    static SCRIPT: OnceLock<PathBuf> = OnceLock::new();
    SCRIPT.get_or_init(|| {
        let source = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("build.rs");
        // Named per process: the gate runs this test binary from two lanes at once, and two
        // rustc runs with one output name remove each other's object files mid-link.
        let out = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("rdx-host-build-script-{}", std::process::id()));
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let compiled = Command::new(rustc)
            .args(["--edition", "2021", "--crate-name", "build_script", "-o"])
            .arg(&out)
            .arg(&source)
            .output()
            .expect("rustc runs");
        assert!(
            compiled.status.success(),
            "{}",
            String::from_utf8_lossy(&compiled.stderr)
        );
        out
    })
}

/// Runs the script for `channel` with `features`, given as Cargo names them (`DIRECT_AUDIO`).
fn run(channel: Option<&str>, features: &[&str]) -> Output {
    let mut script = Command::new(build_script());
    script.env_remove("RDX_BUILD_CHANNEL");
    for feature in FEATURES {
        script.env_remove(format!("CARGO_FEATURE_{feature}"));
    }
    script.env("OUT_DIR", env!("CARGO_TARGET_TMPDIR"));
    script.env("CARGO_CFG_TARGET_OS", "none");
    if let Some(channel) = channel {
        script.env("RDX_BUILD_CHANNEL", channel);
    }
    for feature in features {
        script.env(format!("CARGO_FEATURE_{feature}"), "1");
    }
    script.output().expect("the build script runs")
}

/// A release Windows or Linux host is built with its Direct sessions, which then serve as the
/// release switch says, a release host of either system with guest links, which the account's plan
/// unlocks, and with sound; a development host is built with them and the development features
/// alike.
#[test]
fn the_direct_sessions_guest_links_and_sound_build_on_every_channel() {
    let mut builds: Vec<(Option<&str>, Vec<&str>)> = vec![
        (Some("development"), vec!["DIRECT_AUDIO"]),
        (
            Some("development"),
            vec!["WINDOWS_DIRECT_SESSION", "DIRECT_AUDIO"],
        ),
        (Some("development"), vec!["GUEST_LINKS", "DIRECT_AUDIO"]),
        (Some("development"), vec![]),
    ];
    for channel in RELEASE_CHANNELS {
        builds.push((channel, vec![]));
        builds.push((channel, vec!["WINDOWS_DIRECT_SESSION"]));
        builds.push((channel, vec!["LINUX_DIRECT_SESSION"]));
        builds.push((channel, vec!["LINUX_DIRECT_SESSION", "GUEST_LINKS"]));
        builds.push((channel, vec!["GUEST_LINKS"]));
        builds.push((channel, vec!["WINDOWS_DIRECT_SESSION", "GUEST_LINKS"]));
        builds.push((channel, vec!["DIRECT_AUDIO"]));
        builds.push((
            channel,
            vec!["WINDOWS_DIRECT_SESSION", "GUEST_LINKS", "DIRECT_AUDIO"],
        ));
        builds.push((
            channel,
            vec!["DEVELOPMENT_SESSION", "GUEST_LINKS", "DIRECT_AUDIO"],
        ));
    }
    for (channel, features) in builds {
        let output = run(channel, &features);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "channel {channel:?}, {features:?}: {stderr}"
        );
    }
}
