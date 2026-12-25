//! Locating the enclosing RDX app tree (feature `in-app`,
//! `docs/superpowers/specs/2026-10-28-self-contained-app-design.md`). When linked inside an
//! RDX app (the native viewer, the GPUI interface, or the bundled `rdx` helper), its app is the
//! one that encloses it — never a separate copy it installs — and the host comes from the pin
//! archive the app carries under `Components/archive-<sha256>.tar.gz`. A build without `in-app`
//! is the standalone CLI, which pins and installs both.

use rdx_control::interface::{MAC_DEVELOPMENT_NAME, MAC_RELEASE_NAME};
use std::io;
use std::path::{Path, PathBuf};

/// Whether this build runs inside the RDX app (`feature = "in-app"`).
pub const IN_APP: bool = cfg!(feature = "in-app");

/// Compatibility alias for `IN_APP` while callers migrate from `crate::app_tree::BUNDLED`.
pub const BUNDLED: bool = IN_APP;

/// The folder inside the app that holds the pin archives installed offline.
#[cfg(target_os = "macos")]
const COMPONENTS: &str = "Contents/Resources/Components";
#[cfg(not(target_os = "macos"))]
const COMPONENTS: &str = "Components";

/// What an in-app build says when it is not running from inside an RDX app tree.
pub const NOT_IN_APP: &str = "This rdx is the one that ships inside the RDX app, and it is not inside one. Open the RDX app, or use the standalone rdx.";

/// The app that encloses `program`, judged by where it is alone:
/// - On macOS:
///   - `<name>.app/Contents/MacOS/<app>` (3 parents up from the executable),
///   - `<name>.app/Contents/Helpers/rdx` (3 parents up),
///   - `<name>.app/Contents/Helpers/RDX Interface[. Development].app/Contents/MacOS/RDX Interface[. Development]` (5 parents up).
/// - On Windows and Linux: the program's own folder.
pub fn enclosing_app_of(program: &Path) -> Option<PathBuf> {
    let folder = program.parent()?;
    if cfg!(target_os = "macos") {
        let contents = folder.parent()?;
        let app = contents.parent()?;
        let named = |path: &Path, name: &str| path.file_name().is_some_and(|found| found == name);
        let is_bundle = |path: &Path| path.extension().is_some_and(|extension| extension == "app");
        if !named(contents, "Contents") || !is_bundle(app) {
            return None;
        }
        if named(folder, "Helpers") {
            return Some(app.to_owned());
        }
        if named(folder, "MacOS") {
            let helpers = app.parent();
            let outer_contents = helpers.and_then(Path::parent);
            let outer_app = outer_contents.and_then(Path::parent);
            let inside_helpers = helpers.is_some_and(|p| named(p, "Helpers"))
                && outer_contents.is_some_and(|p| named(p, "Contents"));
            if inside_helpers {
                let outer_app = outer_app.filter(|p| is_bundle(p))?;
                return is_nested_interface(app, program).then(|| outer_app.to_owned());
            }
            return Some(app.to_owned());
        }
        None
    } else {
        Some(folder.to_owned())
    }
}

/// Whether `bundle` and `program` are the nested macOS GPUI interface (`RDX Interface.app` or
/// `RDX Interface Development.app` with matching executable name).
fn is_nested_interface(bundle: &Path, program: &Path) -> bool {
    let Some(bundle_name) = bundle.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let Some(program_name) = program.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    [MAC_RELEASE_NAME, MAC_DEVELOPMENT_NAME]
        .iter()
        .any(|name| program_name == *name && bundle_name == format!("{name}.app"))
}

/// The app this program runs inside, by where this program runs from (every link resolved).
/// Whether that app is one to trust is the caller's check (`installed::validate_at` on macOS).
pub fn enclosing_app() -> io::Result<PathBuf> {
    let program = std::env::current_exe().and_then(std::fs::canonicalize)?;
    enclosing_app_of(&program).ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, NOT_IN_APP))
}

/// Where the app keeps the pin archive whose SHA-256 is `archive_sha256`.
pub fn archive_in(app: &Path, archive_sha256: &str) -> PathBuf {
    app.join(COMPONENTS)
        .join(format!("archive-{archive_sha256}.tar.gz"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn resolves_all_three_macos_enclosing_app_layouts() {
        assert_eq!(
            enclosing_app_of(Path::new("/Applications/RDX.app/Contents/MacOS/RDX")).as_deref(),
            Some(Path::new("/Applications/RDX.app"))
        );
        assert_eq!(
            enclosing_app_of(Path::new(
                "/Applications/RDX Development.app/Contents/MacOS/RDX Development"
            ))
            .as_deref(),
            Some(Path::new("/Applications/RDX Development.app"))
        );
        assert_eq!(
            enclosing_app_of(Path::new("/Applications/RDX.app/Contents/Helpers/rdx")).as_deref(),
            Some(Path::new("/Applications/RDX.app"))
        );
        assert_eq!(
            enclosing_app_of(Path::new(
                "/Applications/RDX.app/Contents/Helpers/RDX Interface.app/Contents/MacOS/RDX Interface"
            ))
            .as_deref(),
            Some(Path::new("/Applications/RDX.app"))
        );
        assert_eq!(
            enclosing_app_of(Path::new(
                "/Applications/RDX Development.app/Contents/Helpers/RDX Interface Development.app/Contents/MacOS/RDX Interface Development"
            ))
            .as_deref(),
            Some(Path::new("/Applications/RDX Development.app"))
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_program_outside_an_app_has_no_app() {
        for program in [
            "/opt/someone/bin/rdx",
            "/Applications/RDX/Contents/Helpers/rdx",
            "/Applications/RDX.app/Other/Helpers/rdx",
            "/Applications/RDX.app/Contents/Resources/rdx",
            "/Applications/RDX.app/Contents/Helpers/Other.app/Contents/MacOS/Other",
            "/rdx",
        ] {
            assert_eq!(enclosing_app_of(Path::new(program)), None, "{program}");
        }
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn the_app_elsewhere_is_its_own_folder() {
        let found = enclosing_app_of(Path::new("/opt/RDX/rdx-interface"));
        assert_eq!(found.as_deref(), Some(Path::new("/opt/RDX")));
    }

    #[test]
    fn an_archive_is_named_by_its_digest_in_the_components_folder() {
        let found = archive_in(Path::new("/A"), "ab12");
        assert!(found.ends_with(format!("{COMPONENTS}/archive-ab12.tar.gz")));
    }
}
