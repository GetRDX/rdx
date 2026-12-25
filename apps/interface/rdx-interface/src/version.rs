//! The line `rdx-interface --version` prints: `rdx update` runs a staged interface with it and
//! requires the line it expects before it swaps the app's tree in, as it does with `rdx
//! --version`. It has `rdx`'s form with this program's name, and reads the source revision the
//! same way (`build.rs`, `build/source_revision.rs`).

/// The source revision of a development build, empty in release builds and where the source
/// had no Git metadata.
const SOURCE_REVISION: &str = env!("RDX_SOURCE_REVISION");

/// This build's `--version` line.
pub fn line() -> String {
    version_line(env!("CARGO_PKG_VERSION"), SOURCE_REVISION)
}

fn version_line(version: &str, revision: &str) -> String {
    if revision.is_empty() {
        format!("rdx-interface {version}")
    } else {
        format!("rdx-interface {version} (development {revision})")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_release_build_names_its_version_and_a_development_build_its_revision_too() {
        assert_eq!(version_line("0.2.0", ""), "rdx-interface 0.2.0");
        assert_eq!(
            version_line("0.2.0", "0123456789ab"),
            "rdx-interface 0.2.0 (development 0123456789ab)"
        );
    }

    /// The line this build prints is `rdx`'s form, so `rdx update` can compare it.
    #[test]
    fn this_builds_line_is_one_line_of_the_workspace_version() {
        let line = line();
        assert!(!line.contains('\n'));
        assert!(line.starts_with(concat!("rdx-interface ", env!("CARGO_PKG_VERSION"))));
    }
}
