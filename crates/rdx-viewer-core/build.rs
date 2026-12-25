//! Refuses the `development` feature on any channel but development, so that the probe, the
//! journal and fault injection cannot reach a release build by a feature flag alone.

fn main() {
    println!("cargo:rerun-if-env-changed=RDX_BUILD_CHANNEL");
    let is_development_channel = std::env::var("RDX_BUILD_CHANNEL").as_deref() == Ok("development");
    let has_development_feature = std::env::var_os("CARGO_FEATURE_DEVELOPMENT").is_some();
    assert!(
        is_development_channel || !has_development_feature,
        "rdx-viewer-core: the `development` feature needs RDX_BUILD_CHANNEL=development"
    );
}
