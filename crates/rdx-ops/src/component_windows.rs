use std::{io, path::PathBuf};

#[path = "install_stage.rs"]
mod install_stage;
pub use super::windows_app_install::AppLookupError;
pub use install_stage::InstallStage;

/// The Windows component a join installs: the RDX app (development only).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Component {
    App,
}

/// The Direct media version the app speaks, as in the macOS component model
/// (`component.rs`): `DM_VERSION_2` of `rdx-direct-media`, which the packager reads.
pub(crate) const APP_DIRECT_VERSION: u8 = 2;

/// Whether this build offers the RDX app at all: a development or release build. A build of
/// any other channel has no app catalog (`windows-app-catalog` does not compile on it).
pub fn has_app() -> bool {
    matches!(rdx_control::CHANNEL, "development" | "release")
}

pub fn ensure(
    component: Component,
    check: &mut impl FnMut() -> io::Result<bool>,
) -> io::Result<PathBuf> {
    ensure_reporting(component, check, &mut |_| ())
}

fn check_cancelled(check: &mut impl FnMut() -> io::Result<bool>) -> io::Result<()> {
    if check()? {
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "RDX join was canceled.",
        ))
    } else {
        Ok(())
    }
}

/// `ensure` for a caller that shows what is happening: `progress` hears each stage of an
/// install as it begins. A component that is already installed is only verified, and nothing
/// is reported for it. The app is installed from its archive in the cache, or from its pin's
/// HTTPS source where the pin names one.
pub fn ensure_reporting(
    component: Component,
    check: &mut impl FnMut() -> io::Result<bool>,
    progress: &mut dyn FnMut(InstallStage),
) -> io::Result<PathBuf> {
    // The rdx bundled with the app installs no app: its app is the folder it ships in.
    if cfg!(feature = "in-app") {
        check_cancelled(check)?;
        let Component::App = component;
        let executable = super::windows_app_install::bundled()?;
        check_cancelled(check)?;
        super::windows_app_install::register_scheme(&executable);
        return Ok(executable);
    }
    let mut check_step = || check_cancelled(check);
    match component {
        Component::App => super::windows_app_install::ensure(&mut check_step, progress),
    }
}

/// `rdx update --repair` of the standalone `rdx`: a fresh copy of the app it pins put in place of
/// the installed one, which nothing `is_in_use` finds may run from (it passes over the app that
/// asked). What earlier repairs kept is removed where `is_retired_in_use`, which passes over no
/// process but this one, finds nothing running from it. The program's path, once it is in place.
#[cfg(not(feature = "in-app"))]
pub fn repair_app(
    is_in_use: &mut dyn FnMut(&std::path::Path) -> io::Result<bool>,
    is_retired_in_use: &mut dyn FnMut(&std::path::Path) -> io::Result<bool>,
) -> io::Result<PathBuf> {
    super::windows_app_install::repair(is_in_use, is_retired_in_use)
}

/// The already verified app, without installing it.
pub fn existing_app() -> io::Result<PathBuf> {
    if cfg!(feature = "in-app") {
        return super::windows_app_install::bundled();
    }
    super::windows_app_install::existing()
}

/// Whether this CLI can launch the app it pins: installed and verified, or its verified
/// archive in the cache, from which a join installs it. Nothing is created or installed. An
/// error says why not, through `AppLookupError` where a join says what to do.
pub fn app_available() -> io::Result<()> {
    if cfg!(feature = "in-app") {
        return super::windows_app_install::bundled().map(drop);
    }
    super::windows_app_install::available()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Returning `Ok(true)` from `check` cancels component acquisition with `Interrupted`, as
    /// `rdx join --listen` relies on when Ctrl+C or terminal close stops the listener.
    #[test]
    fn ensure_reporting_propagates_boolean_cancellation_as_interrupted() {
        let error = ensure_reporting(Component::App, &mut || Ok(true), &mut |_| ()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        let propagated = ensure_reporting(
            Component::App,
            &mut || Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed")),
            &mut |_| (),
        )
        .unwrap_err();
        assert_eq!(propagated.kind(), io::ErrorKind::BrokenPipe);
    }
}
