//! The RDX app on Windows: the pin compiled into this CLI (`windows-app-catalog`), and the
//! verified install of the archive that pin names, which `scripts/windows/build_dev.ps1`
//! seeds into the private component cache. A pin with no source is installed only from that
//! cache; one that names an HTTPS source (`build_dev.ps1 -ComponentBaseUrl`) is downloaded
//! from it where the cache does not hold it. Either way the archive is accepted only as the
//! pin's hash and tree, installed beside earlier pins and verified again before every launch.
//! Download, verification and publication are the shared Windows component modules'
//! (`windows_component_fetch`, `windows_component_archive`, `windows_component_publish`).

use crate::{
    component::InstallStage,
    windows_component_archive::{names, pin_bounds, ComponentKind, ComponentPin},
    windows_component_fetch::{download, pinned_source, Fetch},
    windows_component_publish::{
        cached_archive_at, existing_at, has_cached_at, installed_components, publish_at_with,
        repair_at_with, PinnedPlace,
    },
};
use serde::Deserialize;
use std::{
    io,
    path::{Path, PathBuf},
};

const PRIVATE_COMPONENTS: usize = 3;
const RUST_TARGET: &str = "x86_64-pc-windows-msvc";
const ARCHITECTURE: &str = "x86_64";

#[cfg(feature = "windows-app-catalog")]
const _: () = match rdx_control::CHANNEL.as_bytes() {
    b"development" | b"release" => (),
    _ => panic!("the Windows app catalog requires the development or release channel"),
};

/// The pin compiled into this CLI build, if the build has one.
#[cfg(all(feature = "windows-app-catalog", not(feature = "in-app")))]
const COMPILED_CATALOG: Option<&str> = Some(include_str!(env!("RDX_WINDOWS_APP_CATALOG")));
/// The rdx bundled with the app pins none: its app is the folder it ships in (`bundled`).
#[cfg(any(not(feature = "windows-app-catalog"), feature = "in-app"))]
const COMPILED_CATALOG: Option<&str> = None;

/// Why a lookup of the app gave none, where that is not a refusal. A join is refused for
/// these with what to do; every other error is told as it is.
#[derive(Debug)]
pub enum AppLookupError {
    /// The app this CLI pins is neither installed nor in the cache.
    Absent(io::Error),
    /// This CLI build pins no app, or a pin it does not accept: no app can be installed for
    /// it, so its refusal says so instead of sending anyone to install one.
    InvalidPin(io::Error),
    /// What is installed or cached, or the component root it is in, did not verify or
    /// could not be read, as on macOS, where any failure to verify the app is a mismatch.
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

fn absent(reason: &'static str) -> io::Error {
    AppLookupError::Absent(io::Error::new(io::ErrorKind::NotFound, reason)).into()
}

fn invalid_pin() -> io::Error {
    AppLookupError::InvalidPin(io::Error::new(
        io::ErrorKind::InvalidData,
        "integrity: invalid compiled app pin",
    ))
    .into()
}

fn no_pin() -> io::Error {
    AppLookupError::InvalidPin(io::Error::new(
        io::ErrorKind::NotFound,
        "This CLI build pins no RDX app.",
    ))
    .into()
}

/// Any failure to find, read or verify what is on disk is a mismatch: the app cannot be
/// launched, and a join says so.
fn as_mismatch(error: io::Error) -> io::Error {
    AppLookupError::Mismatch(named(error)).into()
}

/// A failure of the shared Windows component verifier or publisher, said of the app. A
/// cancellation keeps its words, which callers compare, and so does a lookup's own answer.
fn named(error: io::Error) -> io::Error {
    let is_lookup_answer = error
        .get_ref()
        .is_some_and(|cause| cause.is::<AppLookupError>());
    if error.kind() == io::ErrorKind::Interrupted || is_lookup_answer {
        error
    } else {
        io::Error::new(error.kind(), format!("RDX app: {error}"))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogFile {
    schema_version: u8,
    channel: String,
    artifacts: Vec<ArtifactPin>,
}

/// One pin in the form `scripts/package_windows_app.mjs` writes (`appPin`), the shape of the
/// macOS `ArtifactPin` without its signing fields.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ArtifactPin {
    component: String,
    version: String,
    rust_target: String,
    component_architecture: String,
    control_protocol: u8,
    owner_wire: u8,
    session_protocol: u8,
    direct_version: u8,
    app_name: String,
    url: String,
    compressed_bytes: u64,
    archive_sha256: String,
    tree_sha256: String,
    max_expanded_bytes: u64,
    max_entries: u32,
    max_file_bytes: u64,
    max_path_bytes: u32,
    max_depth: u16,
}

/// The app's compiled pin, checked against this CLI.
pub(crate) struct AppCatalog(ArtifactPin);

impl AppCatalog {
    /// Where the archive is downloaded from, where the pin names a source.
    fn source(&self) -> io::Result<Option<reqwest::Url>> {
        match self.0.url.as_str() {
            "" => Ok(None),
            url => pinned_source(url).map(Some),
        }
    }

    pub(crate) fn pin(&self) -> ComponentPin<'_> {
        let pin = &self.0;
        ComponentPin {
            channel: rdx_control::CHANNEL,
            version: &pin.version,
            control_protocol: pin.control_protocol,
            session_protocol: pin.session_protocol,
            kind: ComponentKind::App {
                owner_wire: pin.owner_wire,
                direct_version: pin.direct_version,
            },
            compressed_bytes: pin.compressed_bytes,
            archive_sha256: &pin.archive_sha256,
            tree_sha256: &pin.tree_sha256,
            max_expanded_bytes: pin.max_expanded_bytes,
            max_entries: pin.max_entries,
            max_file_bytes: pin.max_file_bytes,
            max_path_bytes: pin.max_path_bytes,
            max_depth: pin.max_depth,
        }
    }
}

/// Reads a compiled catalog: schema 1, this CLI's development channel, exactly one app for
/// this CLI's version, target and protocols, with no source or an HTTPS one. Anything else is
/// an invalid pin.
pub(crate) fn parse_catalog(text: &str) -> io::Result<AppCatalog> {
    let file: CatalogFile = serde_json::from_str(text).map_err(|_| invalid_pin())?;
    let [pin] = <[ArtifactPin; 1]>::try_from(file.artifacts).map_err(|_| invalid_pin())?;
    let catalog = AppCatalog(pin);
    let pin = &catalog.0;
    let (root, _) = names(&catalog.pin()).map_err(|_| invalid_pin())?;
    if file.schema_version != 1
        || !matches!(file.channel.as_str(), "development" | "release")
        || file.channel != rdx_control::CHANNEL
        || pin.component != "app"
        || pin.version != env!("CARGO_PKG_VERSION")
        || pin.rust_target != RUST_TARGET
        || pin.component_architecture != ARCHITECTURE
        || pin.app_name != root
        || catalog.source().is_err()
    {
        return Err(invalid_pin());
    }
    pin_bounds(&catalog.pin()).map_err(|_| invalid_pin())?;
    Ok(catalog)
}

fn compiled_catalog() -> io::Result<AppCatalog> {
    let text = COMPILED_CATALOG.ok_or_else(no_pin)?;
    parse_catalog(text)
}

/// Where this build's app pin is installed, for `rdx update`; none in a build without one.
pub(crate) fn pinned_place() -> io::Result<Option<PinnedPlace>> {
    if COMPILED_CATALOG.is_none() {
        return Ok(None);
    }
    PinnedPlace::of(&compiled_catalog()?.pin()).map(Some)
}

fn executable(root: &Path, pin: &ComponentPin<'_>) -> io::Result<PathBuf> {
    let (_, name) = names(pin)?;
    Ok(root.join(name))
}

/// Whether the app this CLI pins can be launched: see `component::app_available`.
pub(crate) fn available() -> io::Result<()> {
    let catalog = compiled_catalog()?;
    let pin = catalog.pin();
    let components = installed_components(&pin).map_err(as_mismatch)?;
    let has_source = catalog.source()?.is_some();
    available_at(&pin, &components, PRIVATE_COMPONENTS, has_source)
}

/// `available` for the component root `components`. A pin with a source is available before
/// anything is cached: a join downloads its archive.
pub(crate) fn available_at(
    pin: &ComponentPin<'_>,
    components: &Path,
    private_count: usize,
    has_source: bool,
) -> io::Result<()> {
    if existing_at(pin, components, private_count)
        .map_err(as_mismatch)?
        .is_some()
        || has_cached_at(pin, components, private_count).map_err(as_mismatch)?
        || has_source
    {
        Ok(())
    } else {
        Err(absent(
            "The pinned RDX app is not installed and its archive is not in the component cache.",
        ))
    }
}

/// The verified installed app, installed first where it is not: from its cached archive, or
/// from the one its pin's source gives.
pub(crate) fn ensure(
    check: &mut dyn FnMut() -> io::Result<()>,
    progress: &mut dyn FnMut(InstallStage),
) -> io::Result<PathBuf> {
    check()?;
    let catalog = compiled_catalog()?;
    let pin = catalog.pin();
    let components = installed_components(&pin).map_err(named)?;
    let bytes = pin.compressed_bytes;
    let mut download_from = catalog
        .source()?
        .map(|url| move |check: &mut dyn FnMut() -> io::Result<()>| download(&url, bytes, check));
    let fetch = download_from.as_mut().map(|fetch| fetch as Fetch<'_>);
    let executable = ensure_at(
        &pin,
        &components,
        PRIVATE_COMPONENTS,
        fetch,
        check,
        progress,
    )
    .map_err(named)?;
    register_scheme(&executable);
    Ok(executable)
}

/// What a repair says where the pin has no source and the cache does not hold its archive.
#[cfg_attr(feature = "in-app", allow(dead_code))]
const NOTHING_TO_REPAIR_FROM: &str =
    "this rdx has no download source for the RDX app and its archive is not in the component cache";

/// `rdx update --repair`: a fresh copy of the app this CLI pins, from its archive in the cache
/// or its pin's source, put in place of the installed one (`repair_at`). `is_in_use` passes over
/// the app that asked, which goes on running from the copy it replaces; `is_retired_in_use`,
/// asked of what earlier repairs kept, passes over no process but this one.
#[cfg(not(feature = "in-app"))]
pub(crate) fn repair(
    is_in_use: &mut dyn FnMut(&Path) -> io::Result<bool>,
    is_retired_in_use: &mut dyn FnMut(&Path) -> io::Result<bool>,
) -> io::Result<PathBuf> {
    let catalog = compiled_catalog()?;
    let pin = catalog.pin();
    let components = installed_components(&pin).map_err(named)?;
    let bytes = pin.compressed_bytes;
    let source = catalog.source()?;
    let fetch = source
        .as_ref()
        .map(|url| move || download(url, bytes, &mut || Ok(())));
    let executable = repair_at(
        &pin,
        &components,
        PRIVATE_COMPONENTS,
        fetch,
        is_in_use,
        is_retired_in_use,
    )
    .map_err(named)?;
    register_scheme(&executable);
    Ok(executable)
}

/// `repair` for the component root `components`, with `fetch` where the pin names a source.
/// Without one, and without the archive in the cache, nothing is made or changed.
#[cfg_attr(feature = "in-app", allow(dead_code))]
pub(crate) fn repair_at(
    pin: &ComponentPin<'_>,
    components: &Path,
    private_count: usize,
    fetch: Option<impl FnOnce() -> io::Result<Vec<u8>>>,
    is_in_use: &mut dyn FnMut(&Path) -> io::Result<bool>,
    is_retired_in_use: &mut dyn FnMut(&Path) -> io::Result<bool>,
) -> io::Result<PathBuf> {
    let archive = match fetch {
        Some(fetch) => cached_archive_at(pin, components, private_count, fetch)?,
        None if has_cached_at(pin, components, private_count)? => {
            cached_archive_at(pin, components, private_count, || {
                Err(absent("The RDX app's archive left the component cache."))
            })?
        }
        None => {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                NOTHING_TO_REPAIR_FROM,
            ))
        }
    };
    let root = repair_at_with(
        &archive,
        pin,
        components,
        private_count,
        is_in_use,
        is_retired_in_use,
    )?;
    executable(&root, pin)
}

/// The longest a join waits for the app to point the `rdx` scheme at itself.
const REGISTER_SCHEME_WITHIN: std::time::Duration = std::time::Duration::from_secs(5);

/// Points the `rdx` scheme at `executable`, as far as it can. Guest links are not what a
/// join needs, and the app registers the scheme again as it starts, so a failure or a
/// child that does not answer in time never stops the join: the child is ended and the join
/// goes on.
pub(crate) fn register_scheme(executable: &Path) {
    let Ok(mut child) = rdx_windows_lifetime::windowless_command(executable)
        .arg("--rdx-register-scheme")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return;
    };
    let deadline = std::time::Instant::now() + REGISTER_SCHEME_WITHIN;
    loop {
        match child.try_wait() {
            // Older component pins answer with usage status 2 and register as they start.
            Ok(Some(_)) => return,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
        }
    }
}

/// `ensure` for the component root `components`. With `fetch`, an archive the cache does not
/// hold is fetched and verified. Without it nothing is made, and nothing
/// reported, where the archive is not in the cache; `check` ends the install between its
/// steps.
pub(crate) fn ensure_at(
    pin: &ComponentPin<'_>,
    components: &Path,
    private_count: usize,
    fetch: Option<Fetch<'_>>,
    check: &mut dyn FnMut() -> io::Result<()>,
    progress: &mut dyn FnMut(InstallStage),
) -> io::Result<PathBuf> {
    if let Some(fetch) = fetch {
        return crate::windows_component_fetch::ensure_at(
            pin,
            components,
            private_count,
            fetch,
            check,
            progress,
        );
    }
    if let Some(root) = existing_at(pin, components, private_count)? {
        check()?;
        return executable(&root, pin);
    }
    check()?;
    if !has_cached_at(pin, components, private_count)? {
        return Err(absent(
            "The pinned RDX app is not installed and its archive is not in the component cache.",
        ));
    }
    progress(InstallStage::Verifying);
    let archive = cached_archive_at(pin, components, private_count, || {
        Err(absent("The RDX app's archive left the component cache."))
    })?;
    check()?;
    progress(InstallStage::Extracting);
    let before_rename = |_: &Path| {
        progress(InstallStage::Publishing);
        Ok(())
    };
    let root = publish_at_with(&archive, pin, components, private_count, before_rename)?;
    check()?;
    executable(&root, pin)
}

/// The verified installed app, without installing anything. Its failures are marked as
/// `available`'s are, so the interface's lookup refuses as `rdx join` does.
pub(crate) fn existing() -> io::Result<PathBuf> {
    let catalog = compiled_catalog()?;
    let pin = catalog.pin();
    let components = installed_components(&pin).map_err(as_mismatch)?;
    existing_app_at(&pin, &components, PRIVATE_COMPONENTS)
}

/// `existing` for the component root `components`.
pub(crate) fn existing_app_at(
    pin: &ComponentPin<'_>,
    components: &Path,
    private_count: usize,
) -> io::Result<PathBuf> {
    let root = existing_at(pin, components, private_count)
        .map_err(as_mismatch)?
        .ok_or_else(|| absent("The pinned RDX app is not installed."))?;
    executable(&root, pin)
}

/// The app the rdx bundled with it ships in: this program's own folder, taken only where its
/// manifest names this channel, version, architecture and the protocols this build speaks,
/// and its one executable is there. Nothing is installed or downloaded: the setup program or
/// an update put that folder where it is.
pub(crate) fn bundled() -> io::Result<PathBuf> {
    let folder = crate::app_tree::enclosing_app().map_err(as_mismatch)?;
    let executable = bundled_at(&folder)?;
    // Nothing signs the folder's files as macOS seals a bundle, so they are taken only from a
    // folder nobody but this account and the system can change.
    let interface = rdx_control::interface::program_in_app(&folder);
    let trusted = rdx_session::lan::app_cli::is_trusted(&executable)
        && interface
            .as_deref()
            .filter(|path| path.is_file())
            .is_none_or(rdx_session::lan::app_cli::is_trusted);
    if !trusted {
        return Err(as_mismatch(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} can be changed by other accounts of this computer, so RDX does not run the app there. Install RDX with its setup program from getrdx.io, which puts it in your own programs folder.",
                folder.display()
            ),
        )));
    }
    Ok(executable)
}

/// `bundled` for the app folder `folder`.
pub(crate) fn bundled_at(folder: &Path) -> io::Result<PathBuf> {
    let kind = ComponentKind::App {
        owner_wire: rdx_control::client_owner::wire::PROTOCOL,
        direct_version: crate::component::APP_DIRECT_VERSION,
    };
    let profile =
        crate::windows_component_archive::installed_profile(folder, kind, rdx_control::CHANNEL)
            .map_err(as_mismatch)?;
    let expected = crate::component_version::ComponentProfile {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        control_protocol: rdx_control::viewer::CONTROL_PROTOCOL,
        session_protocol: rdx_control::SESSION_PROTOCOL,
        media_abi: None,
        owner_wire: Some(rdx_control::client_owner::wire::PROTOCOL),
        direct_version: Some(crate::component::APP_DIRECT_VERSION),
    };
    if profile != expected {
        return Err(as_mismatch(io::Error::new(
            io::ErrorKind::InvalidData,
            "the app this rdx ships in is of another build",
        )));
    }
    let executable = folder.join(BUNDLED_EXECUTABLE);
    if !std::fs::symlink_metadata(&executable).is_ok_and(|metadata| metadata.is_file()) {
        return Err(absent("The RDX app's program is missing from its folder."));
    }
    Ok(executable)
}

/// The app an update unpacked in `folder`: a manifest of this channel and architecture that
/// names the published `version`, with its app executable (`rdx-app-windows.exe`) and GPUI
/// interface (`rdx-interface.exe`) both present as plain files.
#[cfg_attr(not(feature = "in-app"), allow(dead_code))]
pub(crate) fn new_app_at(folder: &Path, version: &str) -> io::Result<()> {
    let kind = ComponentKind::App {
        owner_wire: rdx_control::client_owner::wire::PROTOCOL,
        direct_version: crate::component::APP_DIRECT_VERSION,
    };
    let profile =
        crate::windows_component_archive::installed_profile(folder, kind, rdx_control::CHANNEL)?;
    if profile.version != version {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the downloaded app is not the build the manifest names",
        ));
    }
    if !std::fs::symlink_metadata(folder.join(BUNDLED_EXECUTABLE))
        .is_ok_and(|metadata| metadata.is_file())
    {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("the downloaded app has no {BUNDLED_EXECUTABLE}"),
        ));
    }
    let interface = rdx_control::interface::program_in_app(folder).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "this channel has no Windows interface",
        )
    })?;
    match std::fs::symlink_metadata(interface) {
        Ok(metadata) if metadata.is_file() => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Err(io::Error::new(
            io::ErrorKind::NotFound,
            "the downloaded app has no interface program",
        )),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the downloaded app's interface is not a plain file",
        )),
        Err(error) => Err(error),
    }
}

/// The app's executable in its folder, as `scripts/package_windows_app.mjs` names it.
const BUNDLED_EXECUTABLE: &str = "rdx-app-windows.exe";

#[cfg(test)]
mod bundled_tests {
    use super::*;

    fn manifest(version: &str) -> serde_json::Value {
        serde_json::json!({
            "component": "app", "version": version, "channel": rdx_control::CHANNEL,
            "architecture": "x86_64",
            "control_protocol": rdx_control::viewer::CONTROL_PROTOCOL,
            "owner_wire": rdx_control::client_owner::wire::PROTOCOL,
            "session_protocol": rdx_control::SESSION_PROTOCOL,
            "direct_version": crate::component::APP_DIRECT_VERSION,
        })
    }

    #[test]
    fn the_bundled_app_is_its_folder_only_when_its_manifest_is_this_builds() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("rdx-bundled-app-{}", rdx_control::nonce()?));
        std::fs::create_dir_all(&root)?;
        assert!(bundled_at(&root).is_err(), "a folder with no manifest");
        let write = |value: &serde_json::Value| {
            std::fs::write(
                root.join("rdx-component.json"),
                serde_json::to_vec(value).unwrap(),
            )
        };
        write(&manifest(env!("CARGO_PKG_VERSION")))?;
        assert!(bundled_at(&root).is_err(), "a folder with no program");
        std::fs::write(root.join(BUNDLED_EXECUTABLE), b"MZ")?;
        assert_eq!(bundled_at(&root)?, root.join(BUNDLED_EXECUTABLE));
        write(&manifest("0.0.1"))?;
        assert!(bundled_at(&root).is_err(), "another version");
        let mut other = manifest(env!("CARGO_PKG_VERSION"));
        other["owner_wire"] = serde_json::json!(0);
        write(&other)?;
        assert!(bundled_at(&root).is_err(), "another owner wire");
        let mut other = manifest(env!("CARGO_PKG_VERSION"));
        other["channel"] = serde_json::json!("beta");
        write(&other)?;
        assert!(bundled_at(&root).is_err(), "another channel");
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    /// A downloaded Windows app requires `rdx-component.json`, `rdx-app-windows.exe`, and
    /// `rdx-interface.exe` as plain files (no bundled `rdx.exe`).
    #[test]
    fn a_new_app_requires_app_and_interface_plain_files_without_rdx_exe() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("rdx-new-app-{}", rdx_control::nonce()?));
        std::fs::create_dir_all(&root)?;
        let version = env!("CARGO_PKG_VERSION");
        std::fs::write(
            root.join("rdx-component.json"),
            serde_json::to_vec(&manifest(version)).unwrap(),
        )?;
        std::fs::write(root.join(BUNDLED_EXECUTABLE), b"MZ")?;
        let interface = rdx_control::interface::program_in_app(&root).unwrap();
        let without = new_app_at(&root, version);
        std::fs::create_dir(&interface)?;
        let folder = new_app_at(&root, version);
        std::fs::remove_dir(&interface)?;
        std::fs::write(&interface, b"MZ")?;
        let with = new_app_at(&root, version);
        std::fs::remove_dir_all(root)?;
        assert!(without.is_err(), "an app without interface was taken");
        assert!(folder.is_err(), "an interface that is a folder was taken");
        with
    }
}
