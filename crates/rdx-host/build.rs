use std::{env, path::PathBuf, process::Command};

include!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../assets/icon/ico_to_res.rs"
));
include!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../build/source_revision.rs"
));

fn main() {
    link_exe_icon(
        env!("CARGO_MANIFEST_DIR"),
        &env::var("OUT_DIR").expect("Cargo provides OUT_DIR"),
    );
    let source_files = [
        "app",
        "app_window",
        "audio_tap",
        "capture_probe",
        "input_probe",
        "cursor_observer",
        "desktop_capture",
        "desktop_input",
        "direct_encoder",
        "direct_encoder_testing",
        "first_stage",
        "guest_video",
        "guest_wake",
        "interface_addresses",
        "video_session",
        "viewing_notice",
        "startup",
        "permission_guide",
        "permission_drag_panel",
        "still_capture",
        "tap_blocks",
        "thumbnail_capture",
        "virtual_mic_macos",
    ];
    let header_files = [
        "app_window",
        "app_window_rules",
        "audio_tap",
        "capture_level",
        "capture_probe",
        "capture_rate",
        "capture_repoint",
        "capture_size_rules",
        "capture_stop",
        "cursor_observer",
        "desktop_capture",
        "desktop_capture_size",
        "desktop_input",
        "desktop_input_clicks",
        "direct_encoder",
        "direct_encoder_private",
        "direct_encoder_testing",
        "first_stage",
        "input_probe",
        "input_wake",
        "interface_addresses",
        "stage_latency",
        "tap_blocks",
        "video_session",
        "viewing_notice",
        "startup",
        "permission_guide",
        "permission_drag_panel",
        "permission_drag_rules",
        "still_capture",
        "thumbnail_capture",
        "virtual_mic_macos",
    ];
    println!("cargo:rerun-if-env-changed=RDX_BUILD_CHANNEL");
    println!("cargo:rerun-if-env-changed=RDX_RELEASE_TEAM_ID");
    // `rdx_release_host`: the macOS native code was built for a release host (below), so it
    // has none of the development-only native parts. Rust code that calls one of them, such as
    // the encoder's tests of its test buffers, is built only without it.
    println!("cargo:rustc-check-cfg=cfg(rdx_release_host)");
    // The commit this host was built from, which it gives when it is asked for its build, read
    // as the CLI reads its own.
    emit_source_revision();
    // `direct-audio` (the Direct audio design) brings libopus in and is built on every channel:
    // a release host shares its sound too. An unset channel is a release build.
    let is_development_channel = env::var("RDX_BUILD_CHANNEL").as_deref() == Ok("development");
    // `windows-direct-session` is built on every channel: a release Windows host serves a
    // `direct` session only once the release switch is on (`RELEASE_SERVES_DIRECT_SESSIONS`,
    // docs/direct.md, "Release readiness"), as a macOS host does, and never Direct version 1,
    // a fault or a development preference, which the Rust code reads on the development channel
    // alone. The development-only parts stay refused in `rdx-direct-media`'s own script (`sim`, `impair`).
    // `linux-direct-session` is built on every channel too, under the same switch (docs/direct.md
    // §23.1).
    for source in source_files {
        println!("cargo:rerun-if-changed=native/{source}.m");
    }
    for header in header_files {
        println!("cargo:rerun-if-changed=native/{header}.h");
    }
    // The interface class rule the host shares with the media library's network monitor.
    println!("cargo:rerun-if-changed=native/rdx_interface_class.h");
    // The macOS CoreAudio HAL virtual microphone driver ABI shared with native/macos/virtmic.
    println!("cargo:rerun-if-changed=../../native/macos/virtmic/rdx_virtmic_abi.h");
    // The capture size rules a Linux host's Direct sessions encode by: the one C copy in
    // capture_size_rules.h, compiled as C, as the Windows host compiles it (§23.4).
    println!("cargo:rerun-if-changed=native/linux_capture_size.c");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux")
        && env::var_os("CARGO_FEATURE_LINUX_DIRECT_SESSION").is_some()
    {
        compile_linux_capture_size();
    }
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo provides OUT_DIR"));
    let arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64",
        Ok("x86_64") => "x86_64",
        _ => panic!("unsupported macOS architecture"),
    };
    // The release host is a background agent: the verification window and its
    // capture/keyboard probes (which launch a test helper), the Direct encoder's
    // test buffers and decoder, and the Core Audio tap of the system sound (issue 171), are not
    // compiled into it. One application's window (`app_window`) and the guest links' run-loop
    // source (`guest_wake`) and video pictures (`guest_video`) are, on every channel: the
    // account's plan unlocks them, in the viewer and in the guest-link code, never here. Every
    // channel but development builds a release host, an unset one included, as the Rust code
    // reads the channel (`rdx_protocol::CHANNEL`): the native code of a host that calls itself
    // release never reads the development defaults or faults, or serves Direct version 1.
    let is_release_host = !is_development_channel;
    if is_release_host {
        println!("cargo:rustc-cfg=rdx_release_host");
    }
    let source_files: Vec<&str> = source_files
        .into_iter()
        .filter(|source| {
            !(is_release_host
                && matches!(
                    *source,
                    "capture_probe"
                        | "input_probe"
                        | "direct_encoder_testing"
                        | "audio_tap"
                        | "tap_blocks"
                ))
        })
        .collect();
    for source in source_files.iter() {
        let mut command = Command::new("xcrun");
        command.arg("clang");
        let status = command
            .arg(if is_release_host {
                "-DRDX_RELEASE_HOST=1"
            } else {
                "-DRDX_RELEASE_HOST=0"
            })
            .arg(if env::var_os("CARGO_FEATURE_PUBLIC_SESSION").is_some() {
                "-DRDX_PUBLIC_SESSION=1"
            } else {
                "-DRDX_PUBLIC_SESSION=0"
            })
            .args([
                "-arch",
                arch,
                "-mmacosx-version-min=13.0",
                "-fobjc-arc",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-c",
            ])
            .arg(format!("native/{source}.m"))
            .args(["-o"])
            .arg(out.join(format!("{source}.o")))
            .status()
            .expect("could not run xcrun clang");
        assert!(status.success(), "native host compilation failed");
    }
    // `ar` adds to an archive that is already there, so one left by a build of the other
    // channel would keep the objects this one leaves out.
    match std::fs::remove_file(out.join("librdx_host_native.a")) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => panic!("could not remove the earlier native host archive: {error}"),
    }
    let mut archive = Command::new("xcrun");
    archive.args(["ar", "rcs"]);
    archive.arg(out.join("librdx_host_native.a"));
    for source in &source_files {
        archive.arg(out.join(format!("{source}.o")));
    }
    let status = archive.status().expect("could not run xcrun ar");
    assert!(status.success(), "native host archive failed");
    // Only the binary, its tests, and examples call the native host code. Cargo
    // attaches `rustc-link-lib` to the library target whenever one exists, and
    // the binary does not link that library, so link these through the final
    // link step instead.
    println!(
        "cargo:rustc-link-arg={}",
        out.join("librdx_host_native.a").display()
    );
    for framework in [
        "AppKit",
        "CoreGraphics",
        "ApplicationServices",
        "AudioToolbox",
        "CoreAudio",
        "ScreenCaptureKit",
        "CoreMedia",
        "CoreText",
        "CoreVideo",
        "ImageIO",
        "IOSurface",
        "Security",
        "ServiceManagement",
        "SystemConfiguration",
        "VideoToolbox",
        // `guest_video` converts a guest's JPEG pictures with vImage.
        "Accelerate",
    ] {
        println!("cargo:rustc-link-arg=-Wl,-framework,{framework}");
    }
}

/// Compiles `native/linux_capture_size.c` into a static library the host links. The compiler
/// and archiver are run directly, as the macOS native code is above, and not through the `cc`
/// crate: `tests/direct_audio_guard.rs` compiles this script with rustc alone, so it may use
/// no crate but std.
fn compile_linux_capture_size() {
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo provides OUT_DIR"));
    let object = out.join("linux_capture_size.o");
    let compiler = env::var_os("CC").unwrap_or_else(|| "cc".into());
    let status = Command::new(compiler)
        .args([
            "-std=c11", "-O2", "-fPIC", "-Wall", "-Wextra", "-Werror", "-c",
        ])
        .arg("native/linux_capture_size.c")
        .arg("-o")
        .arg(&object)
        .status()
        .expect("could not run the C compiler");
    assert!(
        status.success(),
        "the Linux capture size rules failed to compile"
    );
    let archive = out.join("librdx_linux_capture_size.a");
    // `ar` adds to an archive that is already there; start from none.
    match std::fs::remove_file(&archive) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => panic!("could not remove the earlier capture size archive: {error}"),
    }
    let archiver = env::var_os("AR").unwrap_or_else(|| "ar".into());
    let status = Command::new(archiver)
        .arg("rcs")
        .arg(&archive)
        .arg(&object)
        .status()
        .expect("could not run ar");
    assert!(status.success(), "the Linux capture size archive failed");
    println!("cargo:rerun-if-env-changed=CC");
    println!("cargo:rerun-if-env-changed=AR");
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=rdx_linux_capture_size");
}
