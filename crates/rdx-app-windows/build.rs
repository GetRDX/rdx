//! Builds the Windows presenter library (`native/presenter/windows/`) and links it into the
//! executable.
//!
//! The library is built by its own script, `build.mjs`, which also says which system
//! libraries a program that links it needs. This file keeps no list of the library's
//! sources, flags or libraries: a second list would drift from the one the library's tests
//! are built from. So the build needs `node` and the MSVC C++ tools.
//!
//! The library is compiled against the C runtime the executable is linked with: the dynamic
//! one (`/MD`), which is what Rust links by default on this target, or the static one
//! (`/MT`) when the executable is built with `-C target-feature=+crt-static`, as the packaged
//! app is (`scripts/windows/build_dev.ps1`). This file reads that feature from Cargo and
//! hands it to the script, so the two cannot disagree.
//!
//! The executable's manifest asks for common controls version 6 ([`link_common_controls`]),
//! which the launch alert's task dialog needs (`src/chrome/win/alert.rs`).

use std::{env, path::PathBuf, process::Command};

include!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../assets/icon/ico_to_res.rs"
));

/// Adds common controls version 6 to the manifest the linker embeds, which is the one place a
/// task dialog exists: the system's default is version 5, which has none. For every target
/// (the executable, its tests and the window check), so that what the tests find is what the
/// packaged app has. The tests check that `task_dialog` is found (`src/chrome/win/alert.rs`); the
/// packaged app's check is `appExecutable` in `scripts/package_windows_app.mjs`, which refuses an
/// executable whose one application manifest lacks this dependency.
fn link_common_controls() {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
    println!(
        "cargo:rustc-link-arg=/MANIFESTDEPENDENCY:type='win32' name='Microsoft.Windows.Common-Controls' version='6.0.0.0' processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'"
    );
}

fn main() {
    link_exe_icon(
        env!("CARGO_MANIFEST_DIR"),
        &env::var("OUT_DIR").expect("Cargo provides OUT_DIR"),
    );
    link_common_controls();
    let presenter = "../../native/presenter";
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={presenter}/windows/build.mjs");
    println!("cargo:rerun-if-changed={presenter}/windows/src");
    println!("cargo:rerun-if-changed={presenter}/include");
    println!("cargo:rerun-if-changed={presenter}/src");
    println!("cargo:rerun-if-changed=../rdx-viewer-core/include/rdx_frame_sink.h");
    let os = env::var("CARGO_CFG_TARGET_OS");
    let arch = env::var("CARGO_CFG_TARGET_ARCH");
    if os.as_deref() != Ok("windows") || arch.as_deref() != Ok("x86_64") {
        return;
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo provides OUT_DIR"));
    let manifest =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("Cargo provides the manifest"));
    let script = manifest.join(presenter).join("windows").join("build.mjs");
    let library = out.join("rdx_presenter_windows.lib");
    let features = env::var("CARGO_CFG_TARGET_FEATURE").unwrap_or_default();
    let is_crt_static = features.split(',').any(|feature| feature == "crt-static");

    // Never with the decode_error fault: this executable has no `--fault`, and a value set in
    // the caller's environment must not reach it.
    let mut build = Command::new("node");
    build
        .arg(&script)
        .arg("lib")
        .arg(&library)
        .env("RDX_PRESENTER_DEVELOPMENT", "0");
    if is_crt_static {
        build.arg("--static-crt");
    }
    let status = build.status().expect("could not run node");
    assert!(status.success(), "the presenter library did not build");

    let listed = Command::new("node")
        .arg(&script)
        .arg("libraries")
        .output()
        .expect("could not run node");
    assert!(
        listed.status.success(),
        "the presenter library's system libraries could not be listed"
    );
    let libraries = String::from_utf8(listed.stdout).expect("library names are ASCII");

    // The executable, its tests and the window check call the library, so it goes into
    // every final link.
    println!("cargo:rustc-link-arg={}", library.display());
    for name in libraries.split_whitespace() {
        println!("cargo:rustc-link-arg={name}.lib");
    }
}
