//! Protects the `experimental-lan` feature boundary of `crates/rdx-session/build.rs`
//! (`RUSTSEC-2026-0620`): `rdx-session` pulls `curve25519-dalek` only when `experimental-lan`
//! is enabled (`CARGO_FEATURE_EXPERIMENTAL_LAN`), so nightly Rust is refused when that feature
//! is active (unless `RDX_ALLOW_NIGHTLY_RUST=1`) and allowed without it while always emitting
//! `cargo:rerun-if-env-changed=RDX_ALLOW_NIGHTLY_RUST`.

use std::env::consts::EXE_SUFFIX;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::OnceLock;

const RERUN_ENV: &str = "cargo:rerun-if-env-changed=RDX_ALLOW_NIGHTLY_RUST";

fn compile_rustc(source: &PathBuf, out: &PathBuf, crate_name: &str) {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let compiled = Command::new(rustc)
        .args(["--edition", "2021", "--crate-name", crate_name, "-o"])
        .arg(out)
        .arg(source)
        .output()
        .expect("rustc runs");
    assert!(
        compiled.status.success(),
        "failed to compile {}: {}",
        source.display(),
        String::from_utf8_lossy(&compiled.stderr)
    );
}

fn build_script() -> &'static PathBuf {
    static SCRIPT: OnceLock<PathBuf> = OnceLock::new();
    SCRIPT.get_or_init(|| {
        let source = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("build.rs");
        let out = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "rdx-session-nightly-guard-{}{EXE_SUFFIX}",
            std::process::id()
        ));
        compile_rustc(&source, &out, "build_script");
        out
    })
}

fn fake_rustc() -> &'static PathBuf {
    static STUB: OnceLock<PathBuf> = OnceLock::new();
    STUB.get_or_init(|| {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        let pid = std::process::id();
        let src = dir.join(format!("rdx-session-fake-rustc-{pid}.rs"));
        let out = dir.join(format!("rdx-session-fake-rustc-{pid}{EXE_SUFFIX}"));
        std::fs::write(
            &src,
            r#"fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args != ["--version"] {
        eprintln!("unexpected args: {args:?}");
        std::process::exit(99);
    }
    if let Ok(out) = std::env::var("FAKE_RUSTC_STDOUT") {
        print!("{out}");
    }
}
"#,
        )
        .expect("write fake rustc source");
        compile_rustc(&src, &out, "fake_rustc");
        let _ = std::fs::remove_file(&src);
        out
    })
}

fn run(experimental_lan: bool, fake_stdout: &str, allow_nightly: Option<&str>) -> Output {
    let mut cmd = Command::new(build_script());
    cmd.env("RUSTC", fake_rustc());
    cmd.env("FAKE_RUSTC_STDOUT", fake_stdout);
    cmd.env_remove("CARGO_FEATURE_EXPERIMENTAL_LAN");
    cmd.env_remove("RDX_ALLOW_NIGHTLY_RUST");
    if experimental_lan {
        cmd.env("CARGO_FEATURE_EXPERIMENTAL_LAN", "1");
    }
    if let Some(value) = allow_nightly {
        cmd.env("RDX_ALLOW_NIGHTLY_RUST", value);
    }
    cmd.output().expect("the build script runs")
}

#[test]
fn experimental_lan_gates_the_nightly_rust_refusal_and_always_registers_rerun_env() {
    let nightly = "rustc 1.102.0-nightly (123456789 2026-12-01)\n";
    let stable = "rustc 1.100.0 (0ef1bc386 2026-11-09)\n";

    // With `experimental-lan`, nightly is refused unless `RDX_ALLOW_NIGHTLY_RUST=1`.
    let refused = run(true, nightly, None);
    assert!(
        !refused.status.success(),
        "nightly with experimental-lan must fail"
    );
    let stderr = String::from_utf8_lossy(&refused.stderr);
    for expected in [
        "rdx-session:",
        "RUSTSEC-2026-0620",
        "curve25519-dalek",
        "RDX_ALLOW_NIGHTLY_RUST=1",
    ] {
        assert!(stderr.contains(expected), "missing `{expected}`: {stderr}");
    }
    assert!(String::from_utf8_lossy(&refused.stdout).contains(RERUN_ENV));

    let opted_in = run(true, nightly, Some("1"));
    assert!(
        opted_in.status.success(),
        "RDX_ALLOW_NIGHTLY_RUST=1 must allow nightly: {}",
        String::from_utf8_lossy(&opted_in.stderr)
    );
    assert!(String::from_utf8_lossy(&opted_in.stdout).contains(RERUN_ENV));

    let stable_with_feature = run(true, stable, None);
    assert!(
        stable_with_feature.status.success(),
        "stable with experimental-lan must succeed: {}",
        String::from_utf8_lossy(&stable_with_feature.stderr)
    );
    assert!(String::from_utf8_lossy(&stable_with_feature.stdout).contains(RERUN_ENV));

    // Without `experimental-lan`, `curve25519-dalek` is absent, so nightly is allowed while
    // still registering `cargo:rerun-if-env-changed=RDX_ALLOW_NIGHTLY_RUST`.
    let without_feature = run(false, nightly, None);
    assert!(
        without_feature.status.success(),
        "without experimental-lan, nightly must succeed: {}",
        String::from_utf8_lossy(&without_feature.stderr)
    );
    assert!(String::from_utf8_lossy(&without_feature.stdout).contains(RERUN_ENV));
}
