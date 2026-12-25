use serde::{Deserialize, Serialize};
use std::{io, path::PathBuf};

#[path = "install_stage.rs"]
mod install_stage;
pub use install_stage::InstallStage;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Component {
    Host,
    App,
}

pub(crate) const APP_DIRECT_VERSION: u8 = 2;

/// The one program the Linux RDX app's tree holds (`scripts/package_linux_app.py`): what
/// `rdx join` starts, and what `rdx update` asks to quit.
#[cfg(target_os = "linux")]
pub const LINUX_APP_EXECUTABLE: &str = "rdx-app-linux";

/// Whether this build offers the RDX app at all: a macOS development build, a macOS release
/// build whose compiled release pins name the app (`build.rs`), a Linux development build, and
/// a Linux release build compiled with the app's pin (`linux-app-catalog`). Whether one is
/// installed or can be acquired is `app_available`'s question.
pub fn has_app() -> bool {
    let is_development = rdx_control::CHANNEL == "development";
    if cfg!(target_os = "linux") {
        return crate::app_tree::BUNDLED || is_development || cfg!(feature = "linux-app-catalog");
    }
    // The rdx bundled with the app always has one: the app it ships in.
    crate::app_tree::BUNDLED || is_development || super::component_catalog::RELEASE_PINS_APP
}

/// Why a lookup of the app gave none, where that is not a refusal. A join is refused for
/// these with what to do; every other error is told as it is.
#[derive(Debug)]
pub enum AppLookupError {
    /// The app this CLI pins is not installed, and cannot be had from the cache or a source.
    Absent(io::Error),
    /// This CLI build pins no app it accepts.
    InvalidPin(io::Error),
    /// What is installed is not the pinned app, or could not be verified as it.
    Mismatch(io::Error),
}

impl std::fmt::Display for AppLookupError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Absent(error) | Self::InvalidPin(error) | Self::Mismatch(error) => {
                error.fmt(formatter)
            }
        }
    }
}

impl std::error::Error for AppLookupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Absent(error) | Self::InvalidPin(error) | Self::Mismatch(error) => Some(error),
        }
    }
}

impl From<AppLookupError> for io::Error {
    fn from(error: AppLookupError) -> Self {
        let kind = match &error {
            AppLookupError::Absent(error)
            | AppLookupError::InvalidPin(error)
            | AppLookupError::Mismatch(error) => error.kind(),
        };
        Self::new(kind, error)
    }
}

pub(crate) fn version_field<'de, D>(deserializer: D) -> Result<Option<u8>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    u8::deserialize(deserializer).map(Some)
}

impl Component {
    pub(crate) fn control_protocol(self) -> u8 {
        match self {
            Self::Host => rdx_control::CONTROL_PROTOCOL,
            // The app answers the viewer's bootstrap.
            Self::App => rdx_control::viewer::CONTROL_PROTOCOL,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::App => "app",
        }
    }

    // `pub`: the binary's whole-app update (`update::app_swap`) asks it of the library's type.
    #[cfg(target_os = "macos")]
    pub fn app_name(self) -> io::Result<&'static str> {
        self.app_name_on(rdx_control::CHANNEL)
    }

    /// The bundle's name on `channel`. The RDX app's are the names `scripts/app/bundle.py`
    /// stages and `scripts/release/rc_pins.py` pins; it is built for macOS arm64 alone.
    #[cfg(target_os = "macos")]
    fn app_name_on(self, channel: &str) -> io::Result<&'static str> {
        match (self, channel) {
            (Self::Host, "development") => Ok("RDX Host Development.app"),
            (Self::Host, "release") => Ok("RDX Host.app"),
            (Self::App, "development" | "release") if !cfg!(target_arch = "aarch64") => Err(
                rdx_control::invalid("unavailable: RDX app requires macOS arm64"),
            ),
            (Self::App, "development") => Ok("RDX Development.app"),
            (Self::App, "release") => Ok("RDX.app"),
            (Self::Host | Self::App, _) => {
                Err(rdx_control::invalid("unsupported component build channel"))
            }
        }
    }

    /// The tree's name, as `scripts/package_linux_app.py` stages it: one per component, channel
    /// and architecture (x64 or arm64, this computer's).
    #[cfg(target_os = "linux")]
    pub(crate) fn app_name(self) -> io::Result<&'static str> {
        let arm = cfg!(target_arch = "aarch64");
        if !arm && !cfg!(target_arch = "x86_64") {
            return Err(io::Error::other(
                "unavailable: RDX requires Linux x64 or arm64",
            ));
        }
        match (self, rdx_control::CHANNEL, arm) {
            (Self::Host, "development", false) => Ok("rdx-host-development-linux-x64"),
            (Self::Host, "development", true) => Ok("rdx-host-development-linux-arm64"),
            (Self::Host, "release", false) => Ok("rdx-host-linux-x64"),
            (Self::Host, "release", true) => Ok("rdx-host-linux-arm64"),
            (Self::App, "development", false) => Ok("rdx-app-development-linux-x64"),
            (Self::App, "development", true) => Ok("rdx-app-development-linux-arm64"),
            (Self::App, "release", false) => Ok("rdx-app-linux-x64"),
            (Self::App, "release", true) => Ok("rdx-app-linux-arm64"),
            _ => Err(io::Error::other(
                "unavailable: component is unavailable on Linux",
            )),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveSource {
    Downloaded,
    Cached,
    NotNeeded,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EnsureOutcome {
    Installed,
    Existing,
}

pub struct InstalledComponent {
    component: Component,
    path: PathBuf,
    pub outcome: EnsureOutcome,
    pub archive_source: ArchiveSource,
    pub tree_sha256: Option<String>,
}

impl InstalledComponent {
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    pub fn component(&self) -> Component {
        self.component
    }

    pub fn viewer_path(&self) -> io::Result<&std::path::Path> {
        match self.component {
            Component::App => {
                self.component.app_name()?;
                Ok(&self.path)
            }
            Component::Host => Err(rdx_control::invalid("component is not a viewer")),
        }
    }

    pub(crate) fn new(
        component: Component,
        path: PathBuf,
        outcome: EnsureOutcome,
        archive_source: ArchiveSource,
        tree_sha256: Option<String>,
    ) -> Self {
        Self {
            component,
            path,
            outcome,
            archive_source,
            tree_sha256,
        }
    }
}

pub fn ensure(
    component: Component,
    cancelled: &mut dyn FnMut() -> io::Result<bool>,
) -> io::Result<InstalledComponent> {
    ensure_reporting(component, cancelled, &mut |_| ())
}

/// `ensure` for a caller that shows what is happening: `progress` hears each stage of an
/// install as it begins. A component that is already installed is only verified, and nothing is
/// reported for it.
pub fn ensure_reporting(
    component: Component,
    cancelled: &mut dyn FnMut() -> io::Result<bool>,
    progress: &mut dyn FnMut(InstallStage),
) -> io::Result<InstalledComponent> {
    #[cfg(feature = "in-app")]
    if component == Component::App {
        return bundled_app();
    }
    super::component_install::ensure_production(component, cancelled, progress)
}

/// The app that the bundled `rdx` ships in, once it is one this build trusts: its manifest
/// names this channel, version, architecture and protocols, and its signature meets the
/// channel's app requirement of this build's team (`installed::validate_at`). On Linux, where
/// nothing signs the app, its folder and program must be ones nobody but this user and the
/// system can change, as the app's own lookup of this `rdx` requires. Nothing is installed:
/// the person put that app where it is.
#[cfg(feature = "in-app")]
pub(crate) fn bundled_app() -> io::Result<InstalledComponent> {
    let path = crate::app_tree::enclosing_app()?;
    #[cfg(target_os = "macos")]
    crate::installed::validate_at(&path, Component::App, None)?;
    #[cfg(target_os = "linux")]
    super::component_install::verify_bundled_app(&path)?;
    Ok(InstalledComponent::new(
        Component::App,
        path,
        EnsureOutcome::Existing,
        ArchiveSource::NotNeeded,
        None,
    ))
}

/// The app folder an update of the Linux `rdx` bundled with the app downloaded, held to a
/// manifest of this channel and architecture that names `version`.
#[cfg(all(target_os = "linux", feature = "in-app"))]
pub fn validate_new_app(path: &std::path::Path, version: &str) -> io::Result<()> {
    super::component_install::verify_new_app(path, version)
}

#[cfg(feature = "distribution-fixture")]
pub fn ensure_fixture(component: Component) -> io::Result<InstalledComponent> {
    super::component_install::ensure_fixture(component, &mut || Ok(false))
}

#[cfg(feature = "distribution-fixture")]
pub fn fixture_error_code(error: &io::Error) -> &'static str {
    super::component_install::error_code(error)
}

/// `rdx update --repair` of the standalone `rdx`: a fresh copy of the app it pins, from the
/// cache or the pin's source, checked as every install checks one and put in place of the copy
/// that is installed, which is kept as an install keeps one. Every process that runs from that
/// copy refuses it, but those a repair for `spared`, the app that asked, passes over
/// (`process_chain::passed_over`: this process, that app and the processes between them), since
/// the app goes on running from the copy it replaces.
#[cfg(not(feature = "in-app"))]
pub fn repair_app(spared: Option<u32>) -> io::Result<InstalledComponent> {
    let catalog = super::component_catalog::production()?;
    super::component_install::repair_app(&catalog, spared, &mut || Ok(false), &mut |_| ())
}

/// The already verified app, without installing it.
pub fn existing_app() -> io::Result<InstalledComponent> {
    #[cfg(feature = "in-app")]
    return bundled_app();
    #[cfg(not(feature = "in-app"))]
    super::component_install::existing_production(Component::App)
}

/// Whether this CLI can launch the app it pins: installed and verified, or acquirable from
/// its pin's source or its verified archive in the cache, over nothing or
/// over an earlier build of this publisher's. Nothing is created or installed. An error says
/// why not, through `AppLookupError` where a join says what to do.
pub fn app_available() -> io::Result<()> {
    #[cfg(feature = "in-app")]
    return bundled_app().map(drop);
    #[cfg(not(feature = "in-app"))]
    super::component_install::app_available_production()
}

/// What a local `rdx update` finds where this channel's RDX app goes, judged as `ensure` judges
/// it.
#[derive(Debug, PartialEq, Eq)]
pub enum CopyState {
    /// This build pins none, or a pin it cannot use: there is nothing to judge a copy by.
    NoPin,
    /// Nothing is installed there.
    Absent,
    /// The pinned build is installed.
    Current,
    /// A copy that `ensure` would replace with the pin: this publisher's, of this channel, and
    /// older than the pin, or on a macOS development build any other build of the pin's own
    /// version, whichever of the two was built first.
    Stale(StaleCopy),
    /// A copy `ensure` would not replace: another publisher's, one with a newer version or
    /// protocol than the pin, or one it cannot tell for this channel's own.
    Kept,
}

/// The stale copy that was found, and which directory it was: a join that installs the pin
/// puts a new directory at the same path.
#[derive(Debug, PartialEq, Eq)]
pub struct StaleCopy {
    pub path: PathBuf,
    pub identity: CopyIdentity,
}

/// The device and inode of an installed copy's directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CopyIdentity {
    device: u64,
    inode: u64,
}

impl CopyIdentity {
    /// The identity of what is at `path` now, not following a link.
    pub fn of(path: &std::path::Path) -> io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::symlink_metadata(path)?;
        Ok(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }
}

impl StaleCopy {
    /// Whether the directory at its path is still the one that was found. One that cannot be
    /// read is not.
    pub fn is_unchanged(&self) -> bool {
        CopyIdentity::of(&self.path).is_ok_and(|now| now == self.identity)
    }
}

/// What became of a removal of a stale copy.
#[derive(Debug, PartialEq, Eq)]
pub enum Removal {
    Removed,
    /// It was moved out of its place, but some of its files could not be deleted; a later
    /// install deletes them.
    RemovedLeavingFiles,
    /// Something runs from it, so it was left.
    InUse,
    /// It is no longer the stale copy that was found (a join installed there meanwhile).
    Changed,
}

/// What is installed where `component` goes, without changing anything.
pub fn installed_copy(component: Component) -> io::Result<CopyState> {
    super::component_install::installed_copy(component, &super::component_catalog::production()?)
}

/// Removes the stale `copy` that `installed_copy` found, judged again under the install lock
/// and still the same directory, and only where `is_in_use` says nothing runs from it.
pub fn remove_stale(
    component: Component,
    copy: &StaleCopy,
    is_in_use: &mut dyn FnMut(&std::path::Path) -> io::Result<bool>,
) -> io::Result<Removal> {
    let catalog = super::component_catalog::production()?;
    super::component_install::remove_stale(component, &catalog, copy, is_in_use)
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    /// Each channel's app has a name of its own, and only on arm64: the release CLI installs and
    /// verifies `RDX.app`, the name `rc_pins.py` pins.
    #[test]
    fn each_channel_has_its_own_app_bundle_name() {
        for (channel, name) in [
            ("development", "RDX Development.app"),
            ("release", "RDX.app"),
        ] {
            let found = Component::App.app_name_on(channel);
            if cfg!(target_arch = "aarch64") {
                assert_eq!(found.unwrap(), name);
            } else {
                assert_eq!(
                    found.unwrap_err().to_string(),
                    "unavailable: RDX app requires macOS arm64"
                );
            }
        }
        assert!(Component::App.app_name_on("beta").is_err());
    }

    #[test]
    fn app_lookup_requires_a_compiled_pin() {
        if rdx_control::CHANNEL != "development"
            || option_env!("RDX_DEVELOPMENT_APP_PINS").is_some()
        {
            return;
        }
        // The rdx bundled with the app takes no pin: its app is the one it ships in, and a test
        // program ships in none, which every lookup says.
        if crate::app_tree::BUNDLED {
            let not_in_app = crate::app_tree::NOT_IN_APP;
            let bundle = crate::installed::bundle_component(Component::App).unwrap_err();
            assert_eq!(bundle.to_string(), not_in_app);
            let named = crate::installed::bundle("app").unwrap_err();
            assert_eq!(named.to_string(), not_in_app);
            let ensured = ensure(Component::App, &mut || Ok(false)).err().unwrap();
            assert_eq!(ensured.to_string(), not_in_app);
            return;
        }
        assert_eq!(
            crate::installed::bundle_component(Component::App)
                .unwrap_err()
                .to_string(),
            "unavailable: component pin is unavailable"
        );
        assert_eq!(
            crate::installed::bundle("app").unwrap_err().to_string(),
            "unavailable: component pin is unavailable"
        );
        assert_eq!(
            ensure(Component::App, &mut || Ok(false))
                .err()
                .unwrap()
                .to_string(),
            "unavailable: component acquisition is unavailable in this CLI build"
        );
    }
}
