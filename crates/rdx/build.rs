use std::env;

include!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../assets/icon/ico_to_res.rs"
));

fn main() {
    link_exe_icon(
        env!("CARGO_MANIFEST_DIR"),
        &env::var("OUT_DIR").expect("Cargo provides OUT_DIR"),
    );
    // Read by `option_env!` in `tui::launch_update`.
    println!("cargo:rerun-if-env-changed=RDX_AUTO_UPDATE");
}
