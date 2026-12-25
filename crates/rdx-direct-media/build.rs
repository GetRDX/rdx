//! Refuses the simulator (`sim`) and its impairment link (`impair`) on any channel but
//! development, so that neither reaches a release build by a feature flag alone: the simulator
//! records datagrams under a global lock, and the link impairs a session's own packets. The
//! crate's tests build the simulator without either feature (`cfg(test)`), on any channel.

fn main() {
    println!("cargo:rerun-if-env-changed=RDX_BUILD_CHANNEL");
    let is_development_channel = std::env::var("RDX_BUILD_CHANNEL").as_deref() == Ok("development");
    for feature in ["sim", "impair"] {
        let variable = format!("CARGO_FEATURE_{}", feature.to_uppercase());
        assert!(
            is_development_channel || std::env::var_os(variable).is_none(),
            "rdx-direct-media: the `{feature}` feature needs RDX_BUILD_CHANNEL=development"
        );
    }
}
