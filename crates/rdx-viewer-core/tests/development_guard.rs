//! A release build holds none of the probe, the session journal or fault injection: the
//! build script refuses the `development` feature on any channel but development
//! (the standalone Direct session design, "Observability"; its test row "Development code
//! in release").
//!
//! Cargo runs a build script with the environment it sets for it, so the test builds the
//! script itself and runs it with exactly that: the feature as `CARGO_FEATURE_DEVELOPMENT`
//! and the channel as `RDX_BUILD_CHANNEL`. A nested `cargo build` of the crate would show the
//! same and recompile the dependency tree of every channel it was asked for.

use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::OnceLock;

const REFUSAL: &str = "the `development` feature needs RDX_BUILD_CHANNEL=development";

/// `build.rs`, compiled once.
fn build_script() -> &'static PathBuf {
    static SCRIPT: OnceLock<PathBuf> = OnceLock::new();
    SCRIPT.get_or_init(|| {
        let source = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("build.rs");
        // Named per process: the gate runs this test binary from two lanes at once, and two
        // rustc runs with one output name remove each other's object files mid-link.
        let out = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "rdx-viewer-core-build-script-{}",
            std::process::id()
        ));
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

fn run(channel: Option<&str>, has_development_feature: bool) -> Output {
    let mut script = Command::new(build_script());
    script.env_remove("RDX_BUILD_CHANNEL");
    script.env_remove("CARGO_FEATURE_DEVELOPMENT");
    if let Some(channel) = channel {
        script.env("RDX_BUILD_CHANNEL", channel);
    }
    if has_development_feature {
        script.env("CARGO_FEATURE_DEVELOPMENT", "1");
    }
    script.output().expect("the build script runs")
}

#[test]
fn the_development_feature_is_refused_on_every_channel_but_development() {
    for channel in [Some("release"), None, Some("beta"), Some("")] {
        let output = run(channel, true);
        assert!(!output.status.success(), "channel {channel:?} built it");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(REFUSAL), "channel {channel:?}: {stderr}");
    }
}

#[test]
fn the_development_feature_builds_on_the_development_channel_and_no_channel_is_refused_without_it()
{
    for (channel, has_development_feature) in [
        (Some("development"), true),
        (Some("development"), false),
        (Some("release"), false),
        (None, false),
    ] {
        let output = run(channel, has_development_feature);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "channel {channel:?}, feature {has_development_feature}: {stderr}"
        );
    }
}
