//! Protects the `RUSTSEC-2026-0620` compile-time guard in `crates/rdx-guest/build.rs`:
//! compiles the real `build.rs` and a cross-platform `fake-rustc` stub in `CARGO_TARGET_TMPDIR`
//! and executes the build script at the exact Cargo `RUSTC` / `RDX_ALLOW_NIGHTLY_RUST` boundary
//! with zero test-only production seams.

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

/// `crates/rdx-guest/build.rs`, compiled once.
fn build_script() -> &'static PathBuf {
    static SCRIPT: OnceLock<PathBuf> = OnceLock::new();
    SCRIPT.get_or_init(|| {
        let source = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("build.rs");
        let out = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "rdx-guest-nightly-guard-{}{EXE_SUFFIX}",
            std::process::id()
        ));
        compile_rustc(&source, &out, "build_script");
        out
    })
}

/// Cross-platform stub `rustc` that verifies `--version` was passed, writes raw hex-decoded
/// `FAKE_RUSTC_STDOUT_HEX` bytes to stdout, and exits with `FAKE_RUSTC_EXIT` (default 0).
fn fake_rustc() -> &'static PathBuf {
    static STUB: OnceLock<PathBuf> = OnceLock::new();
    STUB.get_or_init(|| {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        let pid = std::process::id();
        let src = dir.join(format!("rdx-guest-fake-rustc-{pid}.rs"));
        let out = dir.join(format!("rdx-guest-fake-rustc-{pid}{EXE_SUFFIX}"));
        std::fs::write(
            &src,
            r#"use std::io::Write;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args != ["--version"] {
        eprintln!("unexpected args: {args:?}");
        std::process::exit(99);
    }
    if let Ok(hex) = std::env::var("FAKE_RUSTC_STDOUT_HEX") {
        let bytes: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("valid hex"))
            .collect();
        std::io::stdout().write_all(&bytes).expect("write stdout");
    }
    let code = std::env::var("FAKE_RUSTC_EXIT")
        .ok()
        .and_then(|value| value.parse::<i32>().ok())
        .unwrap_or(0);
    std::process::exit(code);
}
"#,
        )
        .expect("write fake rustc source");
        compile_rustc(&src, &out, "fake_rustc");
        let _ = std::fs::remove_file(&src);
        out
    })
}

fn run_bytes(fake_stdout: &[u8], fake_exit: i32, allow_nightly: Option<&str>) -> Output {
    let mut hex = String::with_capacity(fake_stdout.len() * 2);
    for byte in fake_stdout {
        use std::fmt::Write;
        let _ = write!(hex, "{byte:02x}");
    }
    let mut cmd = Command::new(build_script());
    cmd.env("RUSTC", fake_rustc());
    cmd.env("FAKE_RUSTC_STDOUT_HEX", hex);
    cmd.env("FAKE_RUSTC_EXIT", fake_exit.to_string());
    cmd.env_remove("RDX_ALLOW_NIGHTLY_RUST");
    if let Some(value) = allow_nightly {
        cmd.env("RDX_ALLOW_NIGHTLY_RUST", value);
    }
    cmd.output().expect("the build script runs")
}

fn run(fake_stdout: &str, fake_exit: i32, allow_nightly: Option<&str>) -> Output {
    run_bytes(fake_stdout.as_bytes(), fake_exit, allow_nightly)
}

#[test]
fn nightly_compiler_is_refused_with_advisory_and_opt_in_instructions() {
    for version in [
        "rustc 1.102.0-nightly (123456789 2026-12-01)\n",
        "rustc 1.102.0-nightly.20261201 (123456789 2026-12-01)\n",
        "rustc 1.102.0-nightly+extra (123456789 2026-12-01)\n",
    ] {
        let output = run(version, 0, None);
        assert!(
            !output.status.success(),
            "nightly version allowed: {version}"
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stdout.contains(RERUN_ENV), "missing rerun env: {stdout}");
        for expected in [
            "rdx-guest:",
            "RUSTSEC-2026-0620",
            "curve25519-dalek",
            "RDX_ALLOW_NIGHTLY_RUST=1",
        ] {
            assert!(
                stderr.contains(expected),
                "missing `{expected}` for `{version}`: {stderr}"
            );
        }
    }
}

#[test]
fn stable_beta_dev_and_non_channel_nightly_strings_are_allowed() {
    for version in [
        "rustc 1.100.0 (0ef1bc386 2026-11-09)\n",
        "rustc 1.100.0\n",
        "rustc 1.101.0-beta.2 (abcdef012 2026-11-15)\n",
        "rustc 1.102.0-dev (abcdef012 2026-12-01)\n",
        "/opt/nightly/rustc 1.100.0 (nightly-host 2026-11-09)\n",
        "rustc 1.100.0+nightly\n",
    ] {
        let output = run(version, 0, None);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "non-nightly version refused `{version}`: {stderr}"
        );
        assert!(stdout.contains(RERUN_ENV), "missing rerun env: {stdout}");
    }
}

#[test]
fn explicit_opt_in_requires_exact_value_one() {
    let nightly = "rustc 1.102.0-nightly (123456789 2026-12-01)\n";
    let allowed = run(nightly, 0, Some("1"));
    assert!(
        allowed.status.success(),
        "RDX_ALLOW_NIGHTLY_RUST=1 must opt in: {}",
        String::from_utf8_lossy(&allowed.stderr)
    );
    assert!(String::from_utf8_lossy(&allowed.stdout).contains(RERUN_ENV));

    for rejected_value in ["0", "", "true", "yes"] {
        let output = run(nightly, 0, Some(rejected_value));
        assert!(
            !output.status.success(),
            "RDX_ALLOW_NIGHTLY_RUST={rejected_value:?} must not bypass guard"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("RUSTSEC-2026-0620"),
            "value {rejected_value:?}: {stderr}"
        );
    }
}

#[test]
fn unreadable_or_failing_rustc_fails_closed() {
    for (label, stdout, exit_code) in [
        (
            "non-zero exit",
            b"rustc 1.100.0 (0ef1bc386 2026-11-09)\n".as_slice(),
            1,
        ),
        ("empty stdout", b"".as_slice(), 0),
        ("no version token", b"not-a-version\n".as_slice(), 0),
        ("non-semver token", b"rustc unknown\n".as_slice(), 0),
        (
            "empty prerelease",
            b"rustc 1.102.0- (123456789 2026-12-01)\n".as_slice(),
            0,
        ),
        ("empty build metadata", b"rustc 1.2.3+\n".as_slice(), 0),
        (
            "unknown prerelease nightlyfoo",
            b"rustc 1.100.0-nightlyfoo\n".as_slice(),
            0,
        ),
        (
            "unknown prerelease nightly-custom",
            b"rustc 1.100.0-nightly-custom\n".as_slice(),
            0,
        ),
        (
            "uppercase prerelease NIGHTLY",
            b"rustc 1.100.0-NIGHTLY\n".as_slice(),
            0,
        ),
        (
            "non-utf8 appended to nightly",
            b"rustc 1.102.0-nightly\xff\n".as_slice(),
            0,
        ),
        (
            "non-utf8 after stable token",
            b"rustc 1.100.0 (\xff\xfe)\n".as_slice(),
            0,
        ),
    ] {
        let output = run_bytes(stdout, exit_code, None);
        assert!(
            !output.status.success(),
            "fail-closed case `{label}` unexpectedly succeeded"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("RUSTSEC-2026-0620"),
            "fail-closed case `{label}` missing advisory: {stderr}"
        );
    }
}
