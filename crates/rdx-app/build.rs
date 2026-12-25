// The source revision the launch record's build line names (`interface_launch`), read the way
// `rdx`'s and the interface's builds read it.
include!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../build/source_revision.rs"
));

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=RDX_BUILD_CHANNEL");
    emit_source_revision();
    println!("cargo:rerun-if-changed=native/network_path.c");
    println!("cargo:rerun-if-env-changed=MACOSX_DEPLOYMENT_TARGET");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let mut build = cc::Build::new();
    build
        .file("native/network_path.c")
        // Network.framework's path monitor takes its handlers as blocks.
        .flag("-fblocks")
        .warnings(true)
        .warnings_into_errors(true);
    // Without a deployment target the compiler's default for x86_64 is older than the
    // framework's calls (the app builds for 14.0; `scripts/remote_check.py app` sets it).
    if std::env::var_os("MACOSX_DEPLOYMENT_TARGET").is_none() {
        build.flag("-mmacosx-version-min=10.15");
    }
    build.compile("rdx_network_path");
    println!("cargo:rustc-link-lib=framework=Network");
}
