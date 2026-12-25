//! Reads the source revision the way `rdx`'s build does, so that both programs of one build say
//! the same one in `--version` (`src/version.rs`), and, for a Windows MSVC build, links the RDX
//! icon into the executable, so its taskbar button and Alt-Tab entry show it, and a version
//! resource that names the product, so the taskbar and file properties say RDX.

include!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../assets/icon/ico_to_res.rs"
));
include!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../build/source_revision.rs"
));

// Inside a module, so that its helpers do not meet the icon generator's of the same names.
mod version_res {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../build/version_res.rs"
    ));
}

fn main() {
    println!("cargo:rerun-if-env-changed=RDX_BUILD_CHANNEL");
    emit_source_revision();
    // `link_exe_icon` joins `../../assets/icon/rdx.ico` onto the directory it is given, which
    // is the parent of this crate's, so that the path is the repository's own.
    let out_dir = std::env::var("OUT_DIR").expect("Cargo provides OUT_DIR");
    link_exe_icon(concat!(env!("CARGO_MANIFEST_DIR"), "/.."), &out_dir);
    version_res::link_exe_version("RDX", "rdx-interface", &out_dir);
}
