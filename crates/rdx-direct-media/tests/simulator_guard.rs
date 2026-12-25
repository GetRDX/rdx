//! A release build holds neither the simulator nor its impairment link (the release review's
//! L3): the build script refuses the `sim` and `impair` features on any channel but
//! development. The crate's own tests build the simulator without either feature (`cfg(test)`),
//! so they need no channel.
//!
//! Cargo runs a build script with the environment it sets for it, so the test builds the script
//! itself and runs it with exactly that: each feature as `CARGO_FEATURE_<NAME>` and the channel
//! as `RDX_BUILD_CHANNEL`, as the viewer core's `development_guard` does.

use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::OnceLock;

const FEATURES: [&str; 2] = ["SIM", "IMPAIR"];

/// `build.rs`, compiled once.
fn build_script() -> &'static PathBuf {
    static SCRIPT: OnceLock<PathBuf> = OnceLock::new();
    SCRIPT.get_or_init(|| {
        let source = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("build.rs");
        // Named per process: the gate runs this test binary from two lanes at once, and two
        // rustc runs with one output name remove each other's object files mid-link.
        let out = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "rdx-direct-media-build-script-{}",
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

fn run(channel: Option<&str>, feature: Option<&str>) -> Output {
    let mut script = Command::new(build_script());
    script.env_remove("RDX_BUILD_CHANNEL");
    for name in FEATURES {
        script.env_remove(format!("CARGO_FEATURE_{name}"));
    }
    if let Some(channel) = channel {
        script.env("RDX_BUILD_CHANNEL", channel);
    }
    if let Some(feature) = feature {
        script.env(format!("CARGO_FEATURE_{feature}"), "1");
    }
    script.output().expect("the build script runs")
}

#[test]
fn the_simulator_features_are_refused_on_every_channel_but_development() {
    for feature in FEATURES {
        let refusal = format!(
            "the `{}` feature needs RDX_BUILD_CHANNEL=development",
            feature.to_lowercase()
        );
        for channel in [Some("release"), None, Some("beta"), Some("")] {
            let output = run(channel, Some(feature));
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{feature} on {channel:?} built");
            assert!(
                stderr.contains(&refusal),
                "{feature} on {channel:?}: {stderr}"
            );
        }
        let output = run(Some("development"), Some(feature));
        assert!(
            output.status.success(),
            "{feature} on development: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    for channel in [Some("release"), None] {
        let output = run(channel, None);
        assert!(output.status.success(), "no feature on {channel:?}");
    }
}
