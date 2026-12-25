use std::{env, path::PathBuf, process::Command};

fn main() {
    for extension in ["m", "h"] {
        println!("cargo:rerun-if-changed=native/clipboard_worker.{extension}");
    }
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64",
        Ok("x86_64") => "x86_64",
        _ => panic!("unsupported macOS architecture"),
    };
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo provides OUT_DIR"));
    let object = out.join("clipboard_worker.o");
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
            "native/clipboard_worker.m",
            "-o",
        ])
        .arg(&object)
        .status()
        .expect("could not run xcrun clang");
    assert!(status.success(), "native clipboard compilation failed");
    let status = Command::new("xcrun")
        .args(["ar", "rcs"])
        .arg(out.join("librdx_clipboard_native.a"))
        .arg(object)
        .status()
        .expect("could not run xcrun ar");
    assert!(status.success(), "native clipboard archive failed");
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=rdx_clipboard_native");
    println!("cargo:rustc-link-lib=framework=AppKit");
}
