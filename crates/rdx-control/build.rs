fn main() {
    println!("cargo:rerun-if-env-changed=RDX_GUEST_PLAN_KEY");
    println!("cargo:rerun-if-env-changed=RDX_BUILD_CHANNEL");
}
