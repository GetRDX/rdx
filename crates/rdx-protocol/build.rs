//! A release build may be compiled with `RDX_RELEASE_RELAY`, the host name of the relay its
//! guest links go through (`guest::built_in_relay`). A value that is not a plain host name stops
//! the build, so a typo never ships as a relay nobody runs. `RDX_DEVELOPMENT_RELAY` is the same
//! for a development build (the staging relay, `docs/staging.md`) and is checked the same way.

fn main() {
    for name in ["RDX_RELEASE_RELAY", "RDX_DEVELOPMENT_RELAY"] {
        println!("cargo:rerun-if-env-changed={name}");
        if let Ok(relay) = std::env::var(name) {
            assert!(
                is_host_name(&relay),
                "{name} must be a host name such as relay.example.com, with no scheme, port or path"
            );
        }
    }
}

/// Lowercase DNS labels of letters, digits and inner hyphens, at least two of them.
fn is_host_name(value: &str) -> bool {
    let labels: Vec<&str> = value.split('.').collect();
    value.len() <= 253
        && labels.len() >= 2
        && labels.iter().all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        })
}
