use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=native/app.m");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo provides OUT_DIR"));
    let arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64",
        Ok("x86_64") => "x86_64",
        _ => panic!("unsupported macOS architecture"),
    };
    let status = Command::new("xcrun")
        .args([
            "clang",
            "-arch",
            arch,
            "-mmacosx-version-min=13.0",
            "-fobjc-arc",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-c",
        ])
        .arg("native/app.m")
        .args(["-o"])
        .arg(out.join("app.o"))
        .status()
        .expect("could not run xcrun clang");
    assert!(status.success(), "native input target compilation failed");
    let status = Command::new("xcrun")
        .args(["ar", "rcs"])
        .arg(out.join("librdx_input_target_native.a"))
        .arg(out.join("app.o"))
        .status()
        .expect("could not run xcrun ar");
    assert!(status.success(), "native input target archive failed");
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=rdx_input_target_native");
    for framework in ["AppKit", "CoreGraphics"] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
}
