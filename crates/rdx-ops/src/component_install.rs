use crate::{
    component::{
        ArchiveSource, Component, CopyIdentity, CopyState, EnsureOutcome, InstallStage,
        InstalledComponent, Removal, StaleCopy,
    },
    component_catalog::{self, ArtifactPin, Catalog, ExistingTrust},
    component_version,
};

pub(crate) use component_version::ComponentProfile;
use flate2::bufread::GzDecoder;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    ffi::CString,
    fs::{self, File, OpenOptions},
    io::{self, BufReader, Read, Seek, SeekFrom, Write},
    os::fd::{AsRawFd, FromRawFd},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Component as PathComponent, Path, PathBuf},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const MAX_ARCHIVE_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_EXPANDED_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_ENTRIES: u32 = 100_000;
const MAX_FILE_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_PATH_BYTES: u32 = 1024;
const MAX_DEPTH: u16 = 64;
#[cfg(target_os = "macos")]
const RENAME_EXCL: u32 = 0x00000004;
#[cfg(target_os = "macos")]
const RENAME_SWAP: u32 = 0x00000002;

#[cfg(target_os = "linux")]
#[path = "component_linux.rs"]
mod linux;

#[derive(Clone)]
enum EntryKind {
    Directory,
    File { size: u64 },
    Symlink { target: String },
}

#[derive(Clone)]
struct PlannedEntry {
    path: String,
    mode: u32,
    kind: EntryKind,
}

#[cfg(target_os = "macos")]
struct DestinationStage {
    path: PathBuf,
    device: u64,
    inode: u64,
}

pub(crate) fn ensure_production(
    component: Component,
    cancelled: &mut dyn FnMut() -> io::Result<bool>,
    progress: &mut dyn FnMut(InstallStage),
) -> io::Result<InstalledComponent> {
    let catalog = component_catalog::production()?;
    ensure(component, &catalog, cancelled, progress)
}

#[cfg(feature = "distribution-fixture")]
pub(crate) fn ensure_fixture(
    component: Component,
    cancelled: &mut dyn FnMut() -> io::Result<bool>,
) -> io::Result<InstalledComponent> {
    let catalog = component_catalog::fixture()?;
    ensure(component, &catalog, cancelled, &mut |_| ())
}

#[cfg_attr(feature = "in-app", allow(dead_code))]
pub(crate) fn existing_production(component: Component) -> io::Result<InstalledComponent> {
    existing(component, &component_catalog::production()?)
}

pub(crate) fn existing(component: Component, catalog: &Catalog) -> io::Result<InstalledComponent> {
    if component == Component::App {
        if let Some(reason) = &catalog.app_pin_error {
            return Err(app_fault(
                component,
                AppFault::InvalidPin,
                io::Error::new(io::ErrorKind::InvalidData, reason.clone()),
            ));
        }
    }
    let pin = catalog
        .artifacts
        .iter()
        .find(|pin| pin.component == component)
        .ok_or_else(|| {
            // A Linux build without the app's catalog pins none, so none can be installed for
            // it, as a Windows build without one.
            if cfg!(target_os = "linux") && component == Component::App {
                let none = io::Error::new(io::ErrorKind::NotFound, NO_APP_PIN);
                return app_fault(component, AppFault::InvalidPin, none);
            }
            app_fault(
                component,
                AppFault::Absent,
                failure("unavailable", "component pin is unavailable"),
            )
        })?;
    verify_pin(pin, catalog).map_err(|error| app_fault(component, AppFault::InvalidPin, error))?;
    let destination = destination(component, catalog)?;
    fs::symlink_metadata(&destination).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => app_fault(component, AppFault::Absent, error),
        _ => error,
    })?;
    pinned_existing(destination, pin, catalog)
}

/// Why a lookup of the app gave none, where that is not a refusal. A join is refused for
/// these with what to do; every other error is told as it is.
#[derive(Clone, Copy)]
enum AppFault {
    Absent,
    InvalidPin,
    Mismatch,
}

fn app_fault(component: Component, fault: AppFault, error: io::Error) -> io::Error {
    use crate::component::AppLookupError;
    if component != Component::App {
        return error;
    }
    match fault {
        AppFault::Absent => AppLookupError::Absent(error),
        AppFault::InvalidPin => AppLookupError::InvalidPin(error),
        AppFault::Mismatch => AppLookupError::Mismatch(error),
    }
    .into()
}

/// What a Linux build without the app's catalog says of the app.
const NO_APP_PIN: &str = "This CLI build pins no RDX app.";

/// What is said where the app's pin names no source and the cache does not hold its archive.
const NOT_CACHED: &str =
    "The pinned RDX app is not installed and its archive is not in the component cache.";

/// What is said where the cache holds a file of the pinned archive's name that is not it.
const NOT_THE_CACHED_PIN: &str =
    "RDX app: the archive in the component cache is not the pinned one.";

/// Whether `pin` is installed from its archive in the cache alone: the app's pin with no source,
/// whose archive `scripts/package_linux_app.py --seed` seeds on Linux and
/// `scripts/beta/install.py` on macOS. The pin names the archive's SHA-256, so a cached file of
/// that digest is exactly the pinned archive. A macOS host pin with no source is copied into
/// place instead, and never installed by the CLI.
fn is_cache_only(pin: &ArtifactPin) -> bool {
    pin.component == Component::App && pin.url.is_empty()
}

/// Whether `pin`'s archive can be had for an install: from its source, or from the cache where
/// the cache holds exactly the pinned archive. Nothing is written.
fn can_acquire(pin: &ArtifactPin, catalog: &Catalog) -> bool {
    !pin.url.is_empty() || has_cached_archive(pin, catalog)
}

fn has_cached_archive(pin: &ArtifactPin, catalog: &Catalog) -> bool {
    let cache = cached_archive_path(pin, catalog);
    cache.is_file()
        && matches!(file_digest(&cache, pin.compressed_bytes, &mut || Ok(false)), Ok(digest) if digest == pin.archive_sha256)
}

/// A file where the pinned archive belongs that is not the pinned archive. The app cannot be
/// installed from it, which is said, as Windows says it, rather than taken for no archive.
fn has_unverified_cache(pin: &ArtifactPin, catalog: &Catalog) -> bool {
    fs::symlink_metadata(cached_archive_path(pin, catalog)).is_ok()
        && !has_cached_archive(pin, catalog)
}

fn not_the_cached_pin() -> io::Error {
    let error = io::Error::new(io::ErrorKind::InvalidData, NOT_THE_CACHED_PIN);
    app_fault(Component::App, AppFault::Mismatch, error)
}

fn cached_archive_path(pin: &ArtifactPin, catalog: &Catalog) -> PathBuf {
    catalog
        .cache_root
        .join(&pin.archive_sha256)
        .join("archive.app.tar.gz")
}

fn pinned_existing(
    destination: PathBuf,
    pin: &ArtifactPin,
    catalog: &Catalog,
) -> io::Result<InstalledComponent> {
    verify_pin(pin, catalog)?;
    ensure_parent(&destination, catalog)?;
    if !fs::symlink_metadata(&destination)?.file_type().is_dir() {
        return Err(failure(
            "destination_conflict",
            "component destination is not an application directory",
        ));
    }
    let differs = || {
        failure(
            "destination_conflict",
            "installed component tree differs from the catalog",
        )
    };
    let tree = match pin.component {
        Component::Host => verify_app(&destination, pin)
            .and_then(|()| tree_sha256(&destination))
            .map_err(|_| differs())?,
        // The app's own errors are kept: one that could not be read is not one that differs.
        Component::App => {
            #[cfg(target_os = "macos")]
            crate::installed::validate_manifest_at(&destination, pin.component)?;
            tree_sha256(&destination)?
        }
    };
    if tree != pin.tree_sha256 {
        return Err(app_fault(pin.component, AppFault::Mismatch, differs()));
    }
    if pin.component == Component::App {
        verify_app(&destination, pin)?;
    }
    Ok(InstalledComponent::new(
        pin.component,
        destination,
        EnsureOutcome::Existing,
        ArchiveSource::NotNeeded,
        Some(tree),
    ))
}

fn ensure(
    component: Component,
    catalog: &Catalog,
    cancelled: &mut dyn FnMut() -> io::Result<bool>,
    progress: &mut dyn FnMut(InstallStage),
) -> io::Result<InstalledComponent> {
    let pin = catalog
        .artifacts
        .iter()
        .find(|pin| pin.component == component);
    if pin.is_none()
        && (catalog.existing_trust == ExistingTrust::ExactPin || component == Component::App)
    {
        // The lookup says why there is no app: an invalid pin, or on Linux none at all.
        let is_app_lookup = catalog.app_pin_error.is_some() || cfg!(target_os = "linux");
        if component == Component::App && is_app_lookup {
            return existing(component, catalog);
        }
        return Err(failure(
            "unavailable",
            "component acquisition is unavailable in this CLI build",
        ));
    }
    // An app pin with a source is acquired as the host is, and one without a source from its
    // archive in the cache alone.
    if let Some(pin) = pin.filter(|pin| is_cache_only(pin)) {
        if !has_cached_archive(pin, catalog) {
            // An installed app needs no archive; only a missing or other one does.
            return match existing(component, catalog) {
                Ok(installed) => Ok(installed),
                Err(_) if has_unverified_cache(pin, catalog) => Err(not_the_cached_pin()),
                Err(error) if is_other_build(&error) => Err(app_fault(
                    component,
                    AppFault::Mismatch,
                    failure("integrity", NOT_CACHED),
                )),
                Err(error) => Err(error),
            };
        }
    }
    let destination = destination(component, catalog)?;
    let mut replacing = Replacing::Nothing;
    match fs::symlink_metadata(&destination) {
        Ok(_) => {
            if let Some(pin) = pin {
                match pinned_existing(destination.clone(), pin, catalog) {
                    Err(error)
                        if is_other_build(&error) && replaceable_previous(&destination, pin) =>
                    {
                        require_not_in_use(component, &destination, None)?;
                        #[cfg(target_os = "macos")]
                        if component == Component::Host {
                            crate::installed::require_no_sign_in(&destination)?;
                        }
                        replacing = Replacing::Earlier;
                    }
                    #[cfg(target_os = "macos")]
                    Err(error) if is_other_build(&error) => {
                        if is_another_publishers(&destination, pin)? {
                            return Err(app_fault(
                                component,
                                AppFault::Mismatch,
                                another_publisher(component),
                            ));
                        }
                        return Err(error);
                    }
                    outcome => return outcome,
                }
            } else {
                #[cfg(target_os = "macos")]
                {
                    crate::installed::validate_at(&destination, component, None)?;
                    return Ok(InstalledComponent::new(
                        component,
                        destination,
                        EnsureOutcome::Existing,
                        ArchiveSource::NotNeeded,
                        None,
                    ));
                }
                #[cfg(target_os = "linux")]
                return Err(failure("unavailable", "component pin is unavailable"));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error),
    }
    let pin = pin.ok_or_else(|| {
        failure(
            "unavailable",
            "component acquisition is unavailable in this CLI build",
        )
    })?;
    install_into(pin, catalog, &destination, replacing, cancelled, progress)
}

/// What an install may put its candidate in place of, where something is at the destination
/// when it gets there.
#[derive(Clone, Copy)]
enum Replacing {
    /// Nothing: only the pinned build itself is taken as it is.
    Nothing,
    /// An earlier build of this publisher's, which `ensure` upgrades (`replaceable_previous`).
    Earlier,
    /// Any copy a repair may replace (`repairable`), the pinned build itself included. The
    /// process `spared`, the app that asked for the repair, may go on running from it.
    Repair { spared: Option<u32> },
}

impl Replacing {
    fn is_repair(self) -> bool {
        matches!(self, Self::Repair { .. })
    }

    fn spared(self) -> Option<u32> {
        match self {
            Self::Repair { spared } => spared,
            Self::Nothing | Self::Earlier => None,
        }
    }

    /// Whether the copy at `destination` may be replaced; a repair says why one may not.
    fn may_replace(self, destination: &Path, pin: &ArtifactPin) -> io::Result<bool> {
        match self {
            Self::Nothing => Ok(false),
            Self::Earlier => Ok(replaceable_previous(destination, pin)),
            Self::Repair { .. } => repairable(destination, pin).map(|()| true),
        }
    }
}

/// Acquires `pin`'s archive, unpacks and checks it beside `destination`, and puts it in place
/// there over what `replacing` allows, as every install does.
fn install_into(
    pin: &ArtifactPin,
    catalog: &Catalog,
    destination: &Path,
    replacing: Replacing,
    cancelled: &mut dyn FnMut() -> io::Result<bool>,
    progress: &mut dyn FnMut(InstallStage),
) -> io::Result<InstalledComponent> {
    verify_pin(pin, catalog)?;
    if pin.url.is_empty() && !is_cache_only(pin) {
        return Err(failure(
            "unavailable",
            "this CLI build has no download source for the component; copy the released app into place",
        ));
    }
    prepare_private_root(catalog)?;
    ensure_parent(destination, catalog)?;
    ensure_private_path(&catalog.private_root, &catalog.cache_root)?;
    ensure_private_path(&catalog.private_root, &catalog.attempt_root)?;
    let attempt = create_attempt(&catalog.attempt_root)?;
    let result = install_attempt(
        pin,
        catalog,
        destination,
        &attempt,
        replacing,
        cancelled,
        progress,
    );
    let result = discard_failed_attempt(&attempt, result);
    // A development build is replaced by every next one: keep only the copy it replaced and the
    // archives this CLI pins (the Linux app's, as on macOS).
    let has_rebuilds = cfg!(target_os = "macos") || pin.component == Component::App;
    if has_rebuilds && rdx_control::CHANNEL == "development" {
        return tidy_after_install(catalog, &pin.app_name, result);
    }
    result
}

/// What is installed where `component` goes, judged as `ensure` judges it, without changing
/// anything: only a build `ensure` would replace with the pin is stale. A copy it would not
/// replace (another publisher's, a newer build, or one whose pin has no source and whose
/// archive the cache does not hold) is kept. A stale copy carries the identity of the directory that was
/// judged, read before and after the judgement; one that changes meanwhile is judged again.
pub(crate) fn installed_copy(component: Component, catalog: &Catalog) -> io::Result<CopyState> {
    if component == Component::App && catalog.app_pin_error.is_some() {
        return Ok(CopyState::NoPin);
    }
    let Some(pin) = catalog
        .artifacts
        .iter()
        .find(|pin| pin.component == component)
    else {
        return Ok(CopyState::NoPin);
    };
    if verify_pin(pin, catalog).is_err() {
        return Ok(CopyState::NoPin);
    }
    let destination = destination(component, catalog)?;
    for _ in 0..JUDGEMENTS {
        let identity = match CopyIdentity::of(&destination) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(CopyState::Absent),
            Err(error) => return Err(error),
            Ok(identity) => identity,
        };
        let is_stale = match pinned_existing(destination.clone(), pin, catalog) {
            Ok(_) => return Ok(CopyState::Current),
            Err(error) if is_other_build(&error) => {
                can_acquire(pin, catalog) && replaceable_previous(&destination, pin)
            }
            Err(error) => return Err(error),
        };
        if !is_stale {
            return Ok(CopyState::Kept);
        }
        let copy = StaleCopy {
            path: destination.clone(),
            identity,
        };
        if copy.is_unchanged() {
            return Ok(CopyState::Stale(copy));
        }
    }
    Err(failure(
        "io",
        "the installed copy kept changing while it was judged",
    ))
}

/// How many times a copy that changes while it is judged is judged.
const JUDGEMENTS: usize = 3;

/// Removes the stale `copy` `installed_copy` found. Under the install lock, so that no join
/// installs meanwhile, it is judged again, must still be the same directory, and is asked
/// whether anything runs from it; only a copy that is still stale and that nothing runs from
/// is moved out of the install path into an attempt of this process's, and deleted there.
/// Once it has moved it is removed from its place whatever follows: a deletion that stops
/// partway leaves that attempt, which a later install removes once this process has ended.
pub(crate) fn remove_stale(
    component: Component,
    catalog: &Catalog,
    copy: &StaleCopy,
    is_in_use: &mut dyn FnMut(&Path) -> io::Result<bool>,
) -> io::Result<Removal> {
    let is_still_stale = |catalog: &Catalog| -> io::Result<bool> {
        Ok(matches!(installed_copy(component, catalog)?, CopyState::Stale(found) if found == *copy))
    };
    if !is_still_stale(catalog)? {
        return Ok(Removal::Changed);
    }
    let path = copy.path.as_path();
    prepare_private_root(catalog)?;
    ensure_parent(path, catalog)?;
    ensure_private_path(&catalog.private_root, &catalog.attempt_root)?;
    let lock = acquire_lock(component, path, &mut || Ok(false))?;
    if !is_still_stale(catalog)? {
        return Ok(Removal::Changed);
    }
    #[cfg(target_os = "macos")]
    let is_running = runs_from(path, None)?;
    #[cfg(target_os = "linux")]
    let is_running = component == Component::App && crate::linux_processes::runs_from(path, None)?;
    if is_running || is_in_use(path)? {
        return Ok(Removal::InUse);
    }
    let attempt = create_attempt(&catalog.attempt_root)?;
    let name = path
        .file_name()
        .ok_or_else(|| failure("io", "component destination has no name"))?;
    let moved = rename_exclusive(path, &attempt.join(name));
    if moved.is_ok() {
        // The copy has left the install path, which is what this answers; a parent that
        // could not be synced leaves only when that reaches the disk to the file system.
        if let Some(parent) = path.parent() {
            let _ = sync_directory(parent);
        }
    }
    drop(lock);
    discard_failed_attempt(&attempt, moved)?;
    Ok(match fs::remove_dir_all(&attempt) {
        Ok(()) => Removal::Removed,
        Err(_) => Removal::RemovedLeavingFiles,
    })
}

/// Keeps the replaced component in the private channel root instead of deleting it.
fn retain_previous(previous: &Path, catalog: &Catalog, app_name: &str) -> io::Result<PathBuf> {
    let directory = catalog.private_root.join("previous");
    ensure_private_path(&catalog.private_root, &directory)?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let retained = directory.join(format!("{nanos}-{}-{app_name}", std::process::id()));
    rename_exclusive(previous, &retained)?;
    sync_directory(&directory)?;
    Ok(retained)
}

/// After an install, keeps only the newest retained copy of this component and only the
/// archives this CLI pins, so a Mac that takes every development build does not fill up. What
/// this CLI did not leave there is not touched: entries of other names, and anything that is
/// not a directory of this user's.
fn prune_retained(catalog: &Catalog, app_name: &str) -> io::Result<()> {
    let previous = catalog.private_root.join("previous");
    let mut copies = Vec::new();
    for (name, path) in owned_directories(&previous)? {
        let mut parts = name.splitn(3, '-');
        let (Some(nanos), Some(_pid), Some(app)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if let (Ok(nanos), true) = (nanos.parse::<u128>(), app == app_name) {
            copies.push((nanos, name, path));
        }
    }
    copies.sort();
    copies.pop();
    for (_, _, path) in copies {
        remove_retained(&path)?;
    }
    let pinned = catalog
        .artifacts
        .iter()
        .map(|pin| pin.archive_sha256.as_str())
        .collect::<BTreeSet<_>>();
    for (name, path) in owned_directories(&catalog.cache_root)? {
        if is_digest(&name) && !pinned.contains(name.as_str()) {
            remove_retained(&path)?;
        }
    }
    Ok(())
}

/// Prunes after a development install on macOS, once the lock is released and the stage is
/// removed. The install stands whatever happens: a copy that could not be removed is said on
/// stderr and tried again after the next install.
fn tidy_after_install(
    catalog: &Catalog,
    app_name: &str,
    result: io::Result<InstalledComponent>,
) -> io::Result<InstalledComponent> {
    let installed = result?;
    if installed.outcome == EnsureOutcome::Installed {
        if let Err(error) = prune_retained(catalog, app_name) {
            eprintln!(
                "warning: older copies of {app_name} or its archives could not be removed: {error}"
            );
        }
    }
    Ok(installed)
}

/// The directories of this user's directly in `parent`, by name; none where it is absent.
fn owned_directories(parent: &Path) -> io::Result<Vec<(String, PathBuf)>> {
    let entries = match fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut directories = Vec::new();
    for entry in entries {
        let entry = entry?;
        let metadata = fs::symlink_metadata(entry.path())?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if metadata.file_type().is_dir() && metadata.uid() == unsafe { libc::geteuid() } {
            directories.push((name, entry.path()));
        }
    }
    Ok(directories)
}

/// Another CLI may be removing the same entry at the same time.
fn remove_retained(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(error)
            if !matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
            ) =>
        {
            Err(error)
        }
        _ => Ok(()),
    }
}

/// Whether a pinned lookup found another build of the component where the pinned one
/// belongs, rather than failing to read it: only that may be replaced.
fn is_other_build(error: &io::Error) -> bool {
    use crate::component::AppLookupError;
    if let Some(AppLookupError::Mismatch(_)) = error
        .get_ref()
        .and_then(|cause| cause.downcast_ref::<AppLookupError>())
    {
        return true;
    }
    error.to_string().starts_with("destination_conflict:")
}

/// The refusal for an installed component of this channel that another identity signed, such
/// as a local Apple Development build where a published Developer ID one goes. macOS keeps its
/// permission grants by the signer, so it is never replaced in place: it is removed by hand,
/// and the new build is then installed as the first one.
#[cfg(target_os = "macos")]
fn another_publisher(component: Component) -> io::Error {
    match another_publisher_steps(component) {
        Ok(steps) => failure("destination_conflict", &steps),
        Err(error) => error,
    }
}

#[cfg(target_os = "macos")]
fn another_publisher_steps(component: Component) -> io::Result<String> {
    let name = component.app_name()?;
    let stop = match component {
        Component::Host => {
            "Run rdx host --daemon-remove (or rdx host down if it does not start at sign-in)"
        }
        Component::App => "Quit it",
    };
    Ok(format!(
        "{name} in ~/Applications was signed by another identity than this build, so it cannot be updated in place. {stop}, remove it with: rm -r ~/Applications/'{name}' and run this command again. macOS then asks once more for the permissions it had."
    ))
}

/// Whether the installed component is this channel's, validly signed, but not by the pin's
/// publisher. A check that could not be made is its own error, never taken for another signer.
#[cfg(target_os = "macos")]
fn is_another_publishers(destination: &Path, pin: &ArtifactPin) -> io::Result<bool> {
    crate::installed::signed_by_another_publisher(
        destination,
        pin.component,
        (&pin.codesign_requirement, &pin.team_identifier),
    )
}

/// Why a running host is not replaced. A host start reads it (`is_host_in_use`), stops the
/// host and replaces it, so nobody types the command it names.
const HOST_IN_USE: &str = "stop the running host with rdx host down before updating it";

/// Whether `error` is the refusal to replace the host because one runs, and nothing else.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn is_host_in_use(error: &io::Error) -> bool {
    error.to_string() == format!("destination_conflict: {HOST_IN_USE}")
}

/// Replacing a component that runs would leave it executing a bundle that changed under it.
/// The processes a repair for `spared`, the app that asked, passes over
/// (`process_chain::passed_over`: this process, and where `spared` is one of its ancestors,
/// that app and the processes between them, such as its bridge) are not looked at, since the
/// app goes on running from the copy it replaces; any other that runs from it refuses.
fn require_not_in_use(
    component: Component,
    destination: &Path,
    spared: Option<u32>,
) -> io::Result<()> {
    if component == Component::Host && rdx_control::connect_host().is_ok() {
        return Err(failure("destination_conflict", HOST_IN_USE));
    }
    // On Linux the app alone is looked for; the host is not.
    #[cfg(target_os = "linux")]
    let runs_from = |directory: &Path, spared| -> io::Result<bool> {
        Ok(component == Component::App && crate::linux_processes::runs_from(directory, spared)?)
    };
    {
        // A process that is ending, such as the startup controller asked a moment ago
        // whether the host is set to start at sign-in, is given a little time to end.
        let deadline = Instant::now() + Duration::from_secs(2);
        while runs_from(destination, spared)? {
            if Instant::now() >= deadline {
                return Err(failure(
                    "destination_conflict",
                    &format!(
                        "{} is running: quit it before updating it",
                        component.app_name()?
                    ),
                ));
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
    Ok(())
}

/// Whether any process of this user runs an executable inside `directory` but those a repair
/// for the app `spared` passes over (`process_chain::passed_over`: this process, the app that
/// asked and the processes between them). A
/// process that ended meanwhile (ESRCH) or whose executable file was deleted or replaced while it ran
/// (ENOENT, as after an app updated under its helpers) is skipped: that executable exists
/// nowhere, so it is not a file in `directory`. A process that cannot be read for any other
/// reason refuses, so nothing is replaced while it may run.
#[cfg(target_os = "macos")]
fn runs_from(directory: &Path, spared: Option<u32>) -> io::Result<bool> {
    const PROC_UID_ONLY: u32 = 4;
    const PID_SIZE: usize = std::mem::size_of::<libc::pid_t>();
    let directory = fs::canonicalize(directory)?;
    let uid = unsafe { libc::geteuid() };
    let mut pids: Vec<libc::pid_t> = vec![0; 1024];
    let count = loop {
        let capacity = libc::c_int::try_from(pids.len() * PID_SIZE)
            .map_err(|_| failure("io", "too many processes to read"))?;
        let bytes =
            unsafe { libc::proc_listpids(PROC_UID_ONLY, uid, pids.as_mut_ptr().cast(), capacity) };
        // It says 0, not -1, when it fails; this process is always among this user's, so no
        // processes at all is a failure too, and nothing is replaced on it.
        if bytes <= 0 {
            let error = io::Error::last_os_error();
            return Err(failure(
                "io",
                &format!("this user's processes could not be listed: {error}"),
            ));
        }
        let count = usize::try_from(bytes).map_err(|_| io::Error::last_os_error())? / PID_SIZE;
        if count < pids.len() {
            break count;
        }
        pids.resize(pids.len() * 2, 0);
    };
    let mut path = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let passed_over = crate::process_chain::passed_over(spared);
    let is_spared =
        |pid: libc::pid_t| u32::try_from(pid).is_ok_and(|pid| passed_over.contains(&pid));
    for &pid in pids[..count]
        .iter()
        .filter(|&&pid| pid > 0 && !is_spared(pid))
    {
        let length =
            unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
        if length <= 0 {
            let error = io::Error::last_os_error();
            if matches!(error.raw_os_error(), Some(libc::ESRCH) | Some(libc::ENOENT)) {
                continue;
            }
            return Err(error);
        }
        let executable = Path::new(std::ffi::OsStr::from_bytes(&path[..length as usize]));
        if executable.starts_with(&directory) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Only a component this channel's catalog publisher signed may be upgraded in place.
fn replaceable_previous(destination: &Path, pin: &ArtifactPin) -> bool {
    #[cfg(target_os = "macos")]
    let profile = crate::installed::owned_component_profile(
        destination,
        pin.component,
        Some((&pin.codesign_requirement, &pin.team_identifier)),
    );
    #[cfg(target_os = "linux")]
    let profile = linux::owned_profile(destination, pin);
    profile.is_ok_and(|profile| replaceable_on(rdx_control::CHANNEL, &profile, pin))
}

/// What a repair says of a copy it does not replace because it is newer than the pin.
const NEWER_THAN_THE_PIN: &str =
    "the installed RDX app is newer than the one this rdx pins, so it was left as it is";

/// What a repair says where the pin names no source and the cache does not hold its archive.
const NOTHING_TO_REPAIR_FROM: &str =
    "this rdx has no download source for the RDX app and its archive is not in the component cache";

/// Whether a repair may put the pinned app in place of the copy at `destination`: one of this
/// channel's app that is not newer than the pin (the pinned build itself, an earlier one, or a
/// damaged one), never another publisher's. On macOS a copy whose signature no longer verifies
/// is taken for a damaged one, and on Linux one whose manifest cannot be read
/// (`linux::repair_profile`). On macOS the candidate must still satisfy its designated requirement,
/// which the install checks under its lock before the swap, so its permission grants carry
/// over; a copy that has no requirement to read refuses there. An error says why not.
fn repairable(destination: &Path, pin: &ArtifactPin) -> io::Result<()> {
    if !fs::symlink_metadata(destination)?.file_type().is_dir() {
        return Err(failure(
            "destination_conflict",
            "component destination is not an application directory",
        ));
    }
    #[cfg(target_os = "macos")]
    let profile = match crate::installed::owned_component_profile(
        destination,
        pin.component,
        Some((&pin.codesign_requirement, &pin.team_identifier)),
    ) {
        Ok(profile) => Some(profile),
        Err(_) if is_another_publishers(destination, pin)? => {
            return Err(app_fault(
                pin.component,
                AppFault::Mismatch,
                another_publisher(pin.component),
            ));
        }
        Err(_) => None,
    };
    #[cfg(target_os = "linux")]
    let profile = linux::repair_profile(destination, pin).map_err(|error| {
        failure(
            "destination_conflict",
            &format!("the installed copy is not this channel's RDX app ({error})"),
        )
    })?;
    let pinned = pin_profile(pin);
    let is_newer = profile.is_some_and(|installed| {
        !component_version::is_same_build_line(&installed, &pinned)
            && !component_version::replaceable(&installed, &pinned)
    });
    if is_newer {
        return Err(failure("destination_conflict", NEWER_THAN_THE_PIN));
    }
    Ok(())
}

/// `rdx update --repair`: puts a fresh copy of the app this catalog pins in place of the copy
/// that is installed, even where that copy is the pinned build, or installs it where none is.
/// The archive comes from the cache where it holds the pinned one, else from the pin's source,
/// and is unpacked and checked beside the destination exactly as an install checks it before
/// anything is replaced; the copy it replaces is kept as an install keeps one. Nothing is
/// changed where the pin has no source and the cache does not hold its archive, where the copy
/// is not one a repair may replace (`repairable`), or where any process runs from it but those
/// a repair for `spared`, the app that asked, passes over (`process_chain::passed_over`: this
/// process, that app and the processes between them).
#[cfg_attr(feature = "in-app", allow(dead_code))]
pub(crate) fn repair_app(
    catalog: &Catalog,
    spared: Option<u32>,
    cancelled: &mut dyn FnMut() -> io::Result<bool>,
    progress: &mut dyn FnMut(InstallStage),
) -> io::Result<InstalledComponent> {
    let component = Component::App;
    if let Some(reason) = &catalog.app_pin_error {
        let error = io::Error::new(io::ErrorKind::InvalidData, reason.clone());
        return Err(app_fault(component, AppFault::InvalidPin, error));
    }
    let pin = catalog
        .artifacts
        .iter()
        .find(|pin| pin.component == component)
        .ok_or_else(|| {
            let none = io::Error::new(io::ErrorKind::NotFound, NO_APP_PIN);
            app_fault(component, AppFault::InvalidPin, none)
        })?;
    verify_pin(pin, catalog).map_err(|error| app_fault(component, AppFault::InvalidPin, error))?;
    if pin.url.is_empty() {
        if has_unverified_cache(pin, catalog) {
            return Err(not_the_cached_pin());
        }
        if !has_cached_archive(pin, catalog) {
            return Err(failure("unavailable", NOTHING_TO_REPAIR_FROM));
        }
    }
    let destination = destination(component, catalog)?;
    ensure_parent(&destination, catalog)?;
    let replacing = match fs::symlink_metadata(&destination) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Replacing::Nothing,
        Err(error) => return Err(error),
        Ok(_) => {
            // Asked before anything is downloaded, and again under the lock before the swap.
            repairable(&destination, pin)?;
            require_not_in_use(component, &destination, spared)?;
            Replacing::Repair { spared }
        }
    };
    install_into(pin, catalog, &destination, replacing, cancelled, progress)
}

/// Whether a join may choose the app this catalog pins: it is installed and verified, or a
/// join can acquire it (from its source, or from its verified archive in the cache),
/// either where none is installed or over an earlier build of this publisher's. Nothing is
/// created or installed. An error is the lookup's own, through `AppLookupError` where a join
/// says what to do.
#[cfg_attr(feature = "in-app", allow(dead_code))]
pub(crate) fn app_available(catalog: &Catalog) -> io::Result<()> {
    use crate::component::AppLookupError;
    let error = match existing(Component::App, catalog) {
        Ok(_) => return Ok(()),
        Err(error) => error,
    };
    let Some(pin) = catalog
        .artifacts
        .iter()
        .find(|pin| pin.component == Component::App && (!pin.url.is_empty() || is_cache_only(pin)))
    else {
        return Err(error);
    };
    if is_cache_only(pin) && has_unverified_cache(pin, catalog) {
        return Err(not_the_cached_pin());
    }
    let acquirable = match error
        .get_ref()
        .and_then(|cause| cause.downcast_ref::<AppLookupError>())
    {
        Some(AppLookupError::Absent(_)) => can_acquire(pin, catalog),
        Some(AppLookupError::Mismatch(_)) => {
            let installed = destination(Component::App, catalog)?;
            #[cfg(target_os = "macos")]
            if is_another_publishers(&installed, pin)? {
                return Err(app_fault(
                    Component::App,
                    AppFault::Mismatch,
                    another_publisher(Component::App),
                ));
            }
            replaceable_previous(&installed, pin) && can_acquire(pin, catalog)
        }
        Some(AppLookupError::InvalidPin(_)) | None => false,
    };
    if acquirable {
        Ok(())
    } else {
        Err(error)
    }
}

#[cfg_attr(feature = "in-app", allow(dead_code))]
pub(crate) fn app_available_production() -> io::Result<()> {
    app_available(&component_catalog::production()?)
}

fn install_attempt(
    pin: &ArtifactPin,
    catalog: &Catalog,
    destination: &Path,
    attempt: &Path,
    replacing: Replacing,
    cancelled: &mut dyn FnMut() -> io::Result<bool>,
    progress: &mut dyn FnMut(InstallStage),
) -> io::Result<InstalledComponent> {
    let component = pin.component;
    check_cancelled(cancelled)?;
    let (archive, source) = acquire_archive(pin, catalog, attempt, cancelled, progress)?;
    progress(InstallStage::Verifying);
    let tar_path = attempt.join("archive.tar");
    expand_gzip(&archive, &tar_path, pin.max_expanded_bytes, cancelled)?;
    validate_raw_tar(&tar_path, pin.max_entries, cancelled)?;
    let plan = plan_archive(&tar_path, pin, cancelled)?;
    #[cfg(target_os = "macos")]
    let stage = create_destination_stage(destination)?;
    #[cfg(target_os = "linux")]
    let stage = attempt.join("stage");
    #[cfg(target_os = "linux")]
    fs::create_dir(&stage)?;
    #[cfg(target_os = "linux")]
    set_private_directory(&stage)?;
    let result = (|| {
        #[cfg(target_os = "macos")]
        let stage_path = &stage.path;
        #[cfg(target_os = "linux")]
        let stage_path = &stage;
        progress(InstallStage::Extracting);
        extract_archive(&tar_path, stage_path, &plan, cancelled)?;
        let candidate = stage_path.join(&pin.app_name);
        verify_app(&candidate, pin)?;
        let tree = tree_sha256_cancel(&candidate, cancelled)?;
        if tree != pin.tree_sha256 {
            return Err(failure("integrity", "candidate tree digest mismatch"));
        }
        progress(InstallStage::Publishing);
        let lock = acquire_lock(component, destination, cancelled)?;
        check_cancelled(cancelled)?;
        let mut replaced = false;
        if fs::symlink_metadata(destination).is_ok() {
            let installed = verify_app(destination, pin)
                .and_then(|()| tree_sha256_cancel(destination, cancelled));
            match installed {
                // A repair puts the fresh copy in place of the pinned build too.
                Ok(installed_tree)
                    if installed_tree == pin.tree_sha256 && !replacing.is_repair() =>
                {
                    #[cfg(target_os = "linux")]
                    fs::remove_dir_all(attempt)?;
                    return Ok(InstalledComponent::new(
                        component,
                        destination.to_owned(),
                        EnsureOutcome::Existing,
                        ArchiveSource::NotNeeded,
                        Some(installed_tree),
                    ));
                }
                _ if replacing.may_replace(destination, pin)? => {
                    // Asked again under the lock, after the download: the host may have been
                    // set to start at sign-in meanwhile, and the scan for a running copy is the
                    // last thing before the swap.
                    #[cfg(target_os = "macos")]
                    crate::installed::require_continuity(destination, &candidate).map_err(
                        |error| {
                            if !crate::installed::is_another_signer(&error) {
                                return error;
                            }
                            match another_publisher_steps(component) {
                                Ok(steps) => failure("publisher", &steps),
                                Err(error) => error,
                            }
                        },
                    )?;
                    #[cfg(target_os = "macos")]
                    if component == Component::Host {
                        crate::installed::require_no_sign_in(destination)?;
                    }
                    require_not_in_use(component, destination, replacing.spared())?;
                    check_cancelled(cancelled)?;
                    exchange(&candidate, destination)?;
                    replaced = true;
                }
                Ok(_) => {
                    return Err(failure(
                        "destination_conflict",
                        "component destination became occupied",
                    ))
                }
                Err(error) => return Err(error),
            }
        } else {
            check_cancelled(cancelled)?;
            rename_exclusive(&candidate, destination)?;
        }
        sync_directory(
            destination
                .parent()
                .ok_or_else(|| failure("io", "destination parent unavailable"))?,
        )?;
        let published = (|| {
            check_cancelled(cancelled)?;
            verify_app(destination, pin)?;
            check_cancelled(cancelled)?;
            if tree_sha256_cancel(destination, cancelled)? != pin.tree_sha256 {
                return Err(failure(
                    "integrity",
                    "published component tree digest mismatch",
                ));
            }
            if replaced {
                retain_previous(&candidate, catalog, &pin.app_name)?;
            }
            Ok(())
        })();
        if let Err(error) = published {
            // The previous component still sits at the candidate path until the stage is removed.
            if replaced {
                exchange(&candidate, destination).map_err(|restore| {
                    failure(
                        "io",
                        &format!(
                            "restoring the previous component failed after {error}: {restore}"
                        ),
                    )
                })?;
            }
            return Err(error);
        }
        drop(lock);
        #[cfg(target_os = "linux")]
        fs::remove_dir_all(attempt)?;
        Ok(InstalledComponent::new(
            component,
            destination.to_owned(),
            EnsureOutcome::Installed,
            source,
            Some(tree),
        ))
    })();
    #[cfg(target_os = "macos")]
    return finish_destination_stage(&stage, attempt, result);
    #[cfg(target_os = "linux")]
    result
}

fn destination(component: Component, catalog: &Catalog) -> io::Result<PathBuf> {
    if let Some(root) = &catalog.isolated_root {
        #[cfg(target_os = "macos")]
        return Ok(root.join(component.app_name()?));
        #[cfg(target_os = "linux")]
        return Ok(root.join("components").join(component.app_name()?));
    }
    #[cfg(target_os = "linux")]
    return Err(failure("integrity", "Linux channel root is missing"));
    #[cfg(target_os = "macos")]
    {
        let home = rdx_control::account_home()?;
        Ok(home.join("Applications").join(component.app_name()?))
    }
}

pub(crate) fn verify_pin(pin: &ArtifactPin, catalog: &Catalog) -> io::Result<()> {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    let (target, architecture) = ("aarch64-apple-darwin", "aarch64");
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    let (target, architecture) = ("x86_64-apple-darwin", "x86_64");
    #[cfg(target_os = "linux")]
    let (target, architecture) = linux_target(pin.component)?;
    if pin.version != env!("CARGO_PKG_VERSION")
        || pin.rust_target != target
        || pin.component_architecture != architecture
        || pin.control_protocol != pin.component.control_protocol()
        || pin.session_protocol != rdx_control::SESSION_PROTOCOL
        || !match pin.component {
            Component::Host => {
                pin.media_abi == Some(rdx_control::MEDIA_ABI)
                    && pin.owner_wire.is_none()
                    && pin.direct_version.is_none()
            }
            Component::App => {
                pin.media_abi.is_none()
                    && pin.owner_wire == Some(rdx_control::client_owner::wire::PROTOCOL)
                    && pin.direct_version == Some(crate::component::APP_DIRECT_VERSION)
            }
        }
        || pin.app_name != pin.component.app_name()?
        || pin.compressed_bytes == 0
        || pin.compressed_bytes > MAX_ARCHIVE_BYTES
        || pin.max_expanded_bytes == 0
        || pin.max_expanded_bytes > MAX_EXPANDED_BYTES
        || pin.max_entries == 0
        || pin.max_entries > MAX_ENTRIES
        || pin.max_file_bytes == 0
        || pin.max_file_bytes > MAX_FILE_BYTES
        || pin.max_path_bytes == 0
        || pin.max_path_bytes > MAX_PATH_BYTES
        || pin.max_depth == 0
        || pin.max_depth > MAX_DEPTH
        || !is_digest(&pin.archive_sha256)
        || !is_digest(&pin.tree_sha256)
    {
        return Err(failure("integrity", "invalid compiled component pin"));
    }
    #[cfg(target_os = "macos")]
    if !pin.codesign_requirement.starts_with('=')
        || pin.codesign_requirement.len() > 4096
        || pin
            .codesign_requirement
            .bytes()
            .any(|byte| matches!(byte, 0 | b'\n' | b'\r'))
        || pin.team_identifier.is_empty()
        || pin.team_identifier.len() > 128
    {
        return Err(failure("integrity", "invalid compiled component pin"));
    }
    // The Linux app is installed from the cache or downloaded over HTTPS, never from the
    // loopback fixture the Linux host's development catalog serves.
    if cfg!(target_os = "linux") && pin.component == Component::App {
        if !(pin.url.is_empty() || pin.url.starts_with("https://")) {
            return Err(failure("integrity", "invalid compiled component source"));
        }
        return Ok(());
    }
    let fixture_url = pin
        .url
        .strip_prefix("http://127.0.0.1:")
        .is_some_and(|rest| {
            let Some((port, path)) = rest.split_once('/') else {
                return false;
            };
            port.parse::<u16>().is_ok() && path == format!("{}.app.tar.gz", pin.component.name())
        });
    // A macOS release pin may omit its source: the app is then installed by copying the
    // released archive, and only the exact tree hash and publisher requirement accept it.
    let local_copy_only = cfg!(target_os = "macos") && pin.url.is_empty();
    if (catalog.loopback_source && !fixture_url)
        || (!catalog.loopback_source && !local_copy_only && !pin.url.starts_with("https://"))
    {
        return Err(failure("integrity", "invalid compiled component source"));
    }
    Ok(())
}

/// The Rust target and architecture a Linux pin must name: the host and the RDX app are built
/// for this computer's architecture, x86_64 or arm64.
#[cfg(target_os = "linux")]
fn linux_target(_component: Component) -> io::Result<(&'static str, &'static str)> {
    let target = if cfg!(all(target_arch = "aarch64", target_env = "gnu")) {
        Some(("aarch64-unknown-linux-gnu", "aarch64"))
    } else if cfg!(all(target_arch = "x86_64", target_env = "gnu")) {
        Some(("x86_64-unknown-linux-gnu", "x86_64"))
    } else {
        None
    };
    target.ok_or_else(|| failure("unavailable", "component target is unsupported"))
}

fn ensure_parent(destination: &Path, catalog: &Catalog) -> io::Result<()> {
    let parent = destination
        .parent()
        .ok_or_else(|| failure("io", "destination parent unavailable"))?;
    #[cfg(target_os = "linux")]
    {
        let root = catalog
            .isolated_root
            .as_ref()
            .ok_or_else(|| failure("integrity", "Linux channel root missing"))?;
        if parent != root.join("components") {
            return Err(failure(
                "integrity",
                "Linux destination escaped channel root",
            ));
        }
        linux::prepare_root(root, catalog.fixture)?;
        ensure_private_path(root, parent)?;
    }
    #[cfg(target_os = "macos")]
    {
        if catalog.fixture {
            let root = catalog
                .isolated_root
                .as_ref()
                .ok_or_else(|| failure("integrity", "fixture root unavailable"))?;
            if parent != root {
                return Err(failure(
                    "integrity",
                    "fixture destination escaped its isolated root",
                ));
            }
            account_directory(root, false, false)?;
        } else {
            let home = rdx_control::account_home()?;
            if parent != home.join("Applications") {
                return Err(failure(
                    "integrity",
                    "component destination escaped the account Applications directory",
                ));
            }
            account_directory(&home, false, false)?;
            account_directory(parent, true, false)?;
        }
    }
    if !parent.is_dir() || fs::symlink_metadata(parent)?.file_type().is_symlink() {
        return Err(failure(
            "destination_conflict",
            "component destination parent is invalid",
        ));
    }
    Ok(())
}

fn prepare_private_root(catalog: &Catalog) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    if !catalog.fixture {
        let home = rdx_control::account_home()?;
        let library = home.join("Library");
        let caches = library.join("Caches");
        let rdx = caches.join("RDX");
        if catalog.isolated_root.is_some()
            || catalog.private_root != rdx.join(rdx_control::CHANNEL)
            || catalog.cache_root != catalog.private_root.join("components")
            || catalog.attempt_root != catalog.private_root.join("attempts")
        {
            return Err(failure("integrity", "invalid account component layout"));
        }
        account_directory(&home, false, false)?;
        account_directory(&library, true, false)?;
        account_directory(&caches, true, false)?;
        account_directory(&rdx, true, true)?;
        account_directory(&catalog.private_root, true, true)?;
    }
    #[cfg(target_os = "linux")]
    let _ = catalog;
    Ok(())
}

#[cfg(target_os = "macos")]
fn account_directory(path: &Path, create: bool, private: bool) -> io::Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound && create => {
            use std::os::unix::fs::DirBuilderExt;
            match fs::DirBuilder::new().mode(0o700).create(path) {
                Ok(()) => (),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
                Err(error) => return Err(error),
            }
            fs::symlink_metadata(path)?
        }
        Err(error) => return Err(error),
    };
    if !metadata.file_type().is_dir()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & (if private { 0o077 } else { 0o022 }) != 0
    {
        return Err(failure(
            "destination_conflict",
            "account component directory ownership or mode is unsafe",
        ));
    }
    Ok(())
}

fn acquire_lock(
    component: Component,
    destination: &Path,
    cancelled: &mut dyn FnMut() -> io::Result<bool>,
) -> io::Result<File> {
    let path = destination.parent().unwrap().join(format!(
        ".rdx-component-{}-{}.lock",
        component.name(),
        rdx_control::CHANNEL
    ));
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.file_type().is_file()
        || metadata.nlink() != 1
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
    {
        return Err(failure(
            "destination_conflict",
            "component lock ownership or mode is unsafe",
        ));
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        check_cancelled(cancelled)?;
        if unsafe {
            libc::flock(
                std::os::fd::AsRawFd::as_raw_fd(&file),
                libc::LOCK_EX | libc::LOCK_NB,
            )
        } == 0
        {
            return Ok(file);
        }
        if io::Error::last_os_error().kind() != io::ErrorKind::WouldBlock
            || Instant::now() >= deadline
        {
            return Err(failure(
                "lock_timeout",
                "component installation lock timed out",
            ));
        }
        thread::sleep(Duration::from_millis(25));
    }
}

/// Removes attempts whose creating process has exited. Anything else, including
/// entries this CLI did not create, still counts toward the review ceiling.
fn prune_exited_attempts(root: &Path) -> io::Result<()> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_prefix("attempt-"))
            .and_then(|rest| rest.split('-').next())
            .and_then(|pid| pid.parse::<libc::pid_t>().ok())
            .filter(|pid| *pid > 0)
        else {
            continue;
        };
        let metadata = fs::symlink_metadata(entry.path())?;
        if !metadata.file_type().is_dir() || metadata.uid() != unsafe { libc::geteuid() } {
            continue;
        }
        let exited = unsafe { libc::kill(pid, 0) } != 0
            && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        if exited {
            fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}

fn discard_failed_attempt<T>(attempt: &Path, result: io::Result<T>) -> io::Result<T> {
    let Err(error) = result else {
        return result;
    };
    match fs::remove_dir_all(attempt) {
        Ok(()) => Err(error),
        Err(cleanup) if cleanup.kind() == io::ErrorKind::NotFound => Err(error),
        Err(cleanup) => Err(failure(
            "io",
            &format!("component attempt cleanup failed after {error}: {cleanup}"),
        )),
    }
}

fn create_attempt(root: &Path) -> io::Result<PathBuf> {
    prune_exited_attempts(root)?;
    if fs::read_dir(root)?.filter_map(Result::ok).count() >= 4 {
        return Err(failure("io", "retained component attempts require review"));
    }
    for sequence in 0..100u32 {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = root.join(format!("attempt-{}-{nanos}-{sequence}", std::process::id()));
        match fs::create_dir(&path) {
            Ok(()) => {
                set_private_directory(&path)?;
                return Ok(path);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(failure(
        "io",
        "could not create component attempt directory",
    ))
}

#[cfg(target_os = "macos")]
fn create_destination_stage(destination: &Path) -> io::Result<DestinationStage> {
    use std::os::unix::fs::DirBuilderExt;

    let parent = destination
        .parent()
        .ok_or_else(|| failure("io", "destination parent unavailable"))?;
    account_directory(parent, false, false)?;
    let parent_device = fs::symlink_metadata(parent)?.dev();
    let mut retained = 0;
    for entry in fs::read_dir(parent)? {
        if entry?
            .file_name()
            .as_bytes()
            .starts_with(b".rdx-component-stage-")
        {
            retained += 1;
        }
    }
    if retained >= 4 {
        return Err(failure("io", "retained destination stages require review"));
    }
    for _ in 0..100 {
        let mut token = [0u8; 16];
        File::open("/dev/urandom")?.read_exact(&mut token)?;
        let stage = parent.join(format!(
            ".rdx-component-stage-{:032x}",
            u128::from_be_bytes(token)
        ));
        match fs::DirBuilder::new().mode(0o700).create(&stage) {
            Ok(()) => {
                private_directory(&stage)?;
                let metadata = fs::symlink_metadata(&stage)?;
                if metadata.dev() != parent_device {
                    return Err(failure(
                        "destination_conflict",
                        "stage is on another volume",
                    ));
                }
                return Ok(DestinationStage {
                    path: stage,
                    device: metadata.dev(),
                    inode: metadata.ino(),
                });
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(failure("io", "could not create destination stage"))
}

#[cfg(target_os = "macos")]
fn finish_destination_stage<T>(
    stage: &DestinationStage,
    attempt: &Path,
    result: io::Result<T>,
) -> io::Result<T> {
    let cleanup = (|| {
        let metadata = fs::symlink_metadata(&stage.path)?;
        if !metadata.file_type().is_dir()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o077 != 0
            || metadata.dev() != stage.device
            || metadata.ino() != stage.inode
        {
            return Err(failure(
                "destination_conflict",
                "destination stage identity changed",
            ));
        }
        fs::remove_dir_all(&stage.path)
    })();
    match (result, cleanup) {
        (Ok(value), Ok(())) => {
            fs::remove_dir_all(attempt)?;
            Ok(value)
        }
        (Err(error), Ok(())) => Err(error),
        (Err(error), Err(cleanup)) => Err(failure(
            "io",
            &format!("destination stage cleanup failed after {error}: {cleanup}"),
        )),
        (Ok(_), Err(error)) => Err(failure(
            "io",
            &format!("destination stage cleanup failed: {error}"),
        )),
    }
}

fn acquire_archive(
    pin: &ArtifactPin,
    catalog: &Catalog,
    attempt: &Path,
    cancelled: &mut dyn FnMut() -> io::Result<bool>,
    progress: &mut dyn FnMut(InstallStage),
) -> io::Result<(PathBuf, ArchiveSource)> {
    let cache = cached_archive_path(pin, catalog);
    progress(InstallStage::Verifying);
    if cache.is_file()
        && matches!(file_digest(&cache, pin.compressed_bytes, cancelled), Ok(ref digest) if digest == &pin.archive_sha256)
    {
        return Ok((cache, ArchiveSource::Cached));
    }
    if fs::symlink_metadata(&cache).is_ok() {
        match fs::rename(&cache, attempt.join("rejected-cache.tar.gz")) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
    }
    let partial = attempt.join("download.part");
    // The rdx bundled with the app installs only from the archive the app carries, so hosting
    // works offline, and never downloads instead when that archive is missing or wrong.
    #[cfg(feature = "in-app")]
    {
        let app = crate::app_tree::enclosing_app()?;
        copy_pinned(
            &crate::app_tree::archive_in(&app, &pin.archive_sha256),
            pin,
            &partial,
            cancelled,
        )?;
    }
    #[cfg(not(feature = "in-app"))]
    {
        if pin.url.is_empty() {
            let gone = io::Error::new(io::ErrorKind::NotFound, NOT_CACHED);
            return Err(app_fault(pin.component, AppFault::Absent, gone));
        }
        progress(InstallStage::Downloading);
        download(pin, &partial, catalog.loopback_source, cancelled)?;
    }
    let parent = cache.parent().unwrap();
    ensure_private_path(&catalog.cache_root, parent)?;
    match rename_exclusive(&partial, &cache) {
        Ok(()) => sync_directory(parent)?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if !matches!(file_digest(&cache, pin.compressed_bytes, cancelled), Ok(ref digest) if digest == &pin.archive_sha256)
            {
                return Err(failure(
                    "integrity",
                    "racing cache entry failed verification",
                ));
            }
        }
        Err(error) => return Err(error),
    }
    Ok((cache, ArchiveSource::Downloaded))
}

#[cfg_attr(feature = "in-app", allow(dead_code))]
fn download(
    pin: &ArtifactPin,
    destination: &Path,
    loopback_source: bool,
    cancelled: &mut dyn FnMut() -> io::Result<bool>,
) -> io::Result<()> {
    let seconds = ((pin.compressed_bytes.saturating_mul(8) / (512 * 1024)).saturating_add(60))
        .clamp(60, 7200);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(destination)?;
    let mut hash = Sha256::new();
    let mut total = 0u64;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()?;
    runtime.block_on(async {
        let mut builder = crate::http::client_builder()
            .ok_or_else(|| failure("transport", "component HTTP client unavailable"))?
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none());
        if !loopback_source {
            builder = builder.https_only(true);
        }
        let client = builder
            .build()
            .map_err(|_| failure("transport", "component HTTP client unavailable"))?;
        let started = Instant::now();
        let header_deadline = started + Duration::from_secs(30);
        let mut request = Box::pin(client.get(&pin.url).send());
        let mut response = loop {
            tokio::select! {
                result = &mut request => break result.map_err(|_| failure("transport", "component download failed"))?,
                _ = tokio::time::sleep(Duration::from_millis(250)) => {
                    check_cancelled(cancelled)?;
                    if Instant::now() >= header_deadline { return Err(failure("transport", "component response headers stalled")); }
                    if started.elapsed() >= Duration::from_secs(seconds) { return Err(failure("transport", "component download exceeded its total deadline")); }
                }
            }
        };
        if response.status() != reqwest::StatusCode::OK { return Err(failure("transport", "component source returned an unexpected status")); }
        let mut last_chunk = Instant::now();
        loop {
            check_cancelled(cancelled)?;
            if started.elapsed() >= Duration::from_secs(seconds) {
                return Err(failure(
                    "transport",
                    "component download exceeded its total deadline",
                ));
            }
            let mut chunk = Box::pin(response.chunk());
            let bytes = loop {
                tokio::select! {
                    result = &mut chunk => break result.map_err(|_| failure("transport", "component download ended unexpectedly"))?,
                    _ = tokio::time::sleep(Duration::from_millis(250)) => {
                        check_cancelled(cancelled)?;
                        if last_chunk.elapsed() >= Duration::from_secs(30) { return Err(failure("transport", "component download stalled")); }
                        if started.elapsed() >= Duration::from_secs(seconds) { return Err(failure("transport", "component download exceeded its total deadline")); }
                    }
                }
            };
            let Some(bytes) = bytes else { break; };
            check_cancelled(cancelled)?;
            last_chunk = Instant::now();
            total = total.checked_add(bytes.len() as u64).ok_or_else(|| failure("integrity", "component archive size overflow"))?;
            if total > pin.compressed_bytes { return Err(failure("integrity", "component archive exceeds its pinned size")); }
            hash.update(&bytes);
            file.write_all(&bytes)?;
        }
        Ok(())
    })?;
    file.sync_all()?;
    if total != pin.compressed_bytes || format!("{:x}", hash.finalize()) != pin.archive_sha256 {
        return Err(failure("integrity", "component archive digest mismatch"));
    }
    Ok(())
}

/// Copies the archive at `source` to `destination` (a new private file) only if it is the
/// pinned archive: no larger than its pinned size while copying, then exactly its size and digest.
#[cfg_attr(not(feature = "in-app"), allow(dead_code))]
fn copy_pinned(
    source: &Path,
    pin: &ArtifactPin,
    destination: &Path,
    cancelled: &mut dyn FnMut() -> io::Result<bool>,
) -> io::Result<()> {
    let mut input = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(source)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(failure(
                "integrity",
                "the archive this rdx installs from is missing from the RDX app",
            ));
        }
        Err(error) => return Err(error),
    };
    if !input.metadata()?.file_type().is_file() {
        return Err(failure(
            "integrity",
            "the app's component archive is not a file",
        ));
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(destination)?;
    let mut hash = Sha256::new();
    let mut total = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        check_cancelled(cancelled)?;
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        total += count as u64;
        if total > pin.compressed_bytes {
            return Err(failure(
                "integrity",
                "component archive exceeds its pinned size",
            ));
        }
        hash.update(&buffer[..count]);
        file.write_all(&buffer[..count])?;
    }
    file.sync_all()?;
    if total != pin.compressed_bytes || format!("{:x}", hash.finalize()) != pin.archive_sha256 {
        return Err(failure("integrity", "component archive digest mismatch"));
    }
    Ok(())
}

fn expand_gzip(
    archive: &Path,
    output: &Path,
    limit: u64,
    cancelled: &mut dyn FnMut() -> io::Result<bool>,
) -> io::Result<()> {
    let source = BufReader::new(File::open(archive)?);
    let mut decoder = GzDecoder::new(source);
    let mut target = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(output)?;
    let mut copied = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        check_cancelled(cancelled)?;
        let count = decoder.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        copied += count as u64;
        if copied > limit {
            return Err(failure("archive", "expanded archive exceeds its limit"));
        }
        target.write_all(&buffer[..count])?;
    }
    target.sync_all()?;
    let mut source = decoder.into_inner();
    if !source.buffer().is_empty()
        || source.get_ref().metadata()?.len() != source.stream_position()?
    {
        return Err(failure("archive", "gzip archive has trailing data"));
    }
    Ok(())
}

fn validate_raw_tar(
    path: &Path,
    max_entries: u32,
    cancelled: &mut dyn FnMut() -> io::Result<bool>,
) -> io::Result<()> {
    let mut file = File::open(path)?;
    let length = file.metadata()?.len();
    if length < 1024 || length % 512 != 0 {
        return Err(failure("archive", "invalid tar framing"));
    }
    let mut offset = 0u64;
    let mut zero_blocks = 0u8;
    let mut header = [0u8; 512];
    let mut entries = 0u32;
    while offset < length {
        check_cancelled(cancelled)?;
        file.read_exact(&mut header)?;
        offset += 512;
        if header.iter().all(|byte| *byte == 0) {
            zero_blocks = zero_blocks.saturating_add(1);
            continue;
        }
        if zero_blocks != 0 {
            return Err(failure("archive", "tar contains data after its terminator"));
        }
        entries = entries.saturating_add(1);
        if entries > max_entries {
            return Err(failure("archive", "tar entry count exceeds its limit"));
        }
        let kind = header[156];
        if !matches!(kind, 0 | b'0' | b'5' | b'2') {
            return Err(failure(
                "archive",
                "tar extension or unsupported entry rejected",
            ));
        }
        let size = parse_tar_octal(&header[124..136])?;
        let padded = size
            .checked_add(511)
            .ok_or_else(|| failure("archive", "tar size overflow"))?
            / 512
            * 512;
        offset = offset
            .checked_add(padded)
            .ok_or_else(|| failure("archive", "tar offset overflow"))?;
        if offset > length {
            return Err(failure("archive", "tar entry exceeds archive"));
        }
        file.seek(SeekFrom::Start(offset))?;
    }
    if zero_blocks < 2 {
        return Err(failure("archive", "tar terminator is missing"));
    }
    Ok(())
}

fn parse_tar_octal(field: &[u8]) -> io::Result<u64> {
    if field.first().is_some_and(|byte| byte & 0x80 != 0) {
        return Err(failure("archive", "base-256 tar numbers are unsupported"));
    }
    let text = std::str::from_utf8(field)
        .map_err(|_| failure("archive", "invalid tar number"))?
        .trim_matches(['\0', ' ']);
    u64::from_str_radix(if text.is_empty() { "0" } else { text }, 8)
        .map_err(|_| failure("archive", "invalid tar number"))
}

fn plan_archive(
    path: &Path,
    pin: &ArtifactPin,
    cancelled: &mut dyn FnMut() -> io::Result<bool>,
) -> io::Result<Vec<PlannedEntry>> {
    let mut archive = tar::Archive::new(File::open(path)?);
    let mut plan = Vec::new();
    let mut names = BTreeSet::new();
    let mut total = 0u64;
    for entry in archive.entries()? {
        check_cancelled(cancelled)?;
        let entry = entry?;
        let raw = entry.path_bytes();
        if raw.len() > pin.max_path_bytes as usize || !raw.is_ascii() {
            return Err(failure("archive", "archive path is unsupported"));
        }
        let name = std::str::from_utf8(&raw)
            .map_err(|_| failure("archive", "archive path is invalid"))?
            .trim_end_matches('/')
            .to_owned();
        validate_relative(&name, pin.max_depth)?;
        if !name.starts_with(&format!("{}/", pin.app_name)) && name != pin.app_name {
            return Err(failure("archive", "archive has an unexpected root"));
        }
        if !names.insert(name.to_ascii_lowercase()) {
            return Err(failure("archive", "archive path collision"));
        }
        let mode = entry.header().mode()?;
        if !safe_mode(mode, entry.header().entry_type().is_symlink()) {
            return Err(failure("archive", "archive mode is unsafe"));
        }
        let kind = match entry.header().entry_type() {
            kind if kind.is_dir() => EntryKind::Directory,
            kind if kind.is_file() => {
                let size = entry.header().size()?;
                if size > pin.max_file_bytes {
                    return Err(failure("archive", "archive file exceeds policy"));
                }
                total = total
                    .checked_add(size)
                    .ok_or_else(|| failure("archive", "archive size overflow"))?;
                EntryKind::File { size }
            }
            kind if kind.is_symlink() => {
                let target = entry
                    .link_name()?
                    .ok_or_else(|| failure("archive", "symlink target missing"))?;
                let target = target
                    .to_str()
                    .filter(|value| value.is_ascii())
                    .ok_or_else(|| failure("archive", "symlink target is unsupported"))?
                    .to_owned();
                validate_link(&name, &target, &pin.app_name)?;
                EntryKind::Symlink { target }
            }
            _ => return Err(failure("archive", "unsupported archive entry")),
        };
        plan.push(PlannedEntry {
            path: name,
            mode,
            kind,
        });
        if plan.len() > pin.max_entries as usize || total > pin.max_expanded_bytes {
            return Err(failure("archive", "archive exceeds its limits"));
        }
    }
    if !plan
        .iter()
        .any(|entry| entry.path == pin.app_name && matches!(entry.kind, EntryKind::Directory))
    {
        return Err(failure("archive", "archive application root is missing"));
    }
    let kinds = plan
        .iter()
        .map(|entry| (entry.path.as_str(), &entry.kind))
        .collect::<BTreeMap<_, _>>();
    for entry in &plan {
        let mut parent = Path::new(&entry.path).parent();
        while let Some(path) = parent.filter(|path| !path.as_os_str().is_empty()) {
            let name = path
                .to_str()
                .ok_or_else(|| failure("archive", "archive parent is invalid"))?;
            if !matches!(kinds.get(name), Some(EntryKind::Directory)) {
                return Err(failure(
                    "archive",
                    "archive child has a non-directory parent",
                ));
            }
            parent = path.parent();
        }
    }
    validate_link_graph(&plan, &pin.app_name)?;
    Ok(plan)
}

fn safe_mode(mode: u32, symlink: bool) -> bool {
    #[cfg(target_os = "linux")]
    if symlink {
        return mode == 0o777;
    }
    #[cfg(target_os = "macos")]
    let _ = symlink;
    mode & 0o7022 == 0
}

fn validate_relative(path: &str, max_depth: u16) -> io::Result<()> {
    if path.is_empty() || path.starts_with('/') {
        return Err(failure("archive", "archive path is not relative"));
    }
    let parts = path.split('/').collect::<Vec<_>>();
    if parts.len() > max_depth as usize
        || parts
            .iter()
            .any(|part| part.is_empty() || *part == "." || *part == "..")
    {
        return Err(failure("archive", "archive path is not normalized"));
    }
    Ok(())
}

fn validate_link(path: &str, target: &str, root: &str) -> io::Result<()> {
    if target.is_empty() || target.starts_with('/') {
        return Err(failure("archive", "symlink target is not relative"));
    }
    let mut parts = path.split('/').collect::<Vec<_>>();
    parts.pop();
    for part in target.split('/') {
        match part {
            "" | "." => return Err(failure("archive", "symlink target is not normalized")),
            ".." => {
                if parts.len() <= 1 {
                    return Err(failure("archive", "symlink target escapes the app"));
                }
                parts.pop();
            }
            value => parts.push(value),
        }
    }
    if parts.first().copied() != Some(root) {
        return Err(failure("archive", "symlink target escapes the app"));
    }
    Ok(())
}

fn validate_link_graph(plan: &[PlannedEntry], root: &str) -> io::Result<()> {
    let nodes = plan
        .iter()
        .map(|entry| (entry.path.as_str(), &entry.kind))
        .collect::<BTreeMap<_, _>>();
    let links = plan
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::Symlink { target } => Some((entry.path.as_str(), target.as_str())),
            _ => None,
        })
        .collect::<BTreeMap<_, _>>();
    for start in links.keys() {
        let target = links[start];
        validate_link(start, target, root)?;
        let mut seen = BTreeSet::new();
        let mut resolved = start.split('/').map(str::to_owned).collect::<Vec<_>>();
        resolved.pop();
        let mut pending = target
            .split('/')
            .map(str::to_owned)
            .collect::<VecDeque<_>>();
        let mut hops = 0usize;
        while let Some(part) = pending.pop_front() {
            let state = (resolved.clone(), pending.clone(), part.clone());
            if !seen.insert(state) {
                return Err(failure("archive", "symlink cycle rejected"));
            }
            if part == ".." {
                if resolved.len() <= 1 {
                    return Err(failure("archive", "symlink target escapes the app"));
                }
                resolved.pop();
                continue;
            }
            resolved.push(part);
            let current = resolved.join("/");
            match nodes.get(current.as_str()) {
                Some(EntryKind::Symlink { target }) => {
                    hops += 1;
                    if hops > links.len() {
                        return Err(failure(
                            "archive",
                            "symlink resolution exceeded its hop bound",
                        ));
                    }
                    resolved.pop();
                    for component in target.split('/').rev() {
                        pending.push_front(component.to_owned());
                    }
                }
                Some(EntryKind::File { .. }) if !pending.is_empty() => {
                    return Err(failure("archive", "symlink traverses a file"))
                }
                None if !pending.is_empty() => {
                    return Err(failure("archive", "symlink target is dangling"))
                }
                _ => (),
            }
        }
        let final_path = resolved.join("/");
        if resolved.first().map(String::as_str) != Some(root)
            || !nodes.contains_key(final_path.as_str())
        {
            return Err(failure(
                "archive",
                "symlink target is dangling or escaped the app",
            ));
        }
    }
    Ok(())
}

fn extract_archive(
    tar_path: &Path,
    stage: &Path,
    plan: &[PlannedEntry],
    cancelled: &mut dyn FnMut() -> io::Result<bool>,
) -> io::Result<()> {
    let stage_fd = open_directory(stage)?;
    let mut directories = plan
        .iter()
        .filter(|entry| matches!(entry.kind, EntryKind::Directory))
        .collect::<Vec<_>>();
    directories.sort_by_key(|entry| entry.path.matches('/').count());
    for entry in &directories {
        check_cancelled(cancelled)?;
        let (parent_name, leaf) = split_parent(&entry.path)?;
        let parent = open_directory_beneath(&stage_fd, parent_name)?;
        mkdir_at(&parent, leaf, 0o700)?;
    }
    let mut archive = tar::Archive::new(File::open(tar_path)?);
    let by_name = plan
        .iter()
        .map(|entry| (entry.path.as_str(), entry))
        .collect::<BTreeMap<_, _>>();
    for incoming in archive.entries()? {
        check_cancelled(cancelled)?;
        let mut incoming = incoming?;
        let name = std::str::from_utf8(&incoming.path_bytes())
            .map_err(|_| failure("archive", "archive path changed"))?
            .trim_end_matches('/')
            .to_owned();
        let planned = by_name
            .get(name.as_str())
            .ok_or_else(|| failure("archive", "archive plan changed"))?;
        if let EntryKind::File { size } = planned.kind {
            let (parent_name, leaf) = split_parent(&name)?;
            let parent = open_directory_beneath(&stage_fd, parent_name)?;
            let mut output = create_file_at(&parent, leaf, planned.mode & 0o777)?;
            let mut copied = 0u64;
            let mut buffer = [0u8; 64 * 1024];
            loop {
                check_cancelled(cancelled)?;
                let count = incoming.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                copied += count as u64;
                if copied > size {
                    return Err(failure("archive", "archive file size changed"));
                }
                output.write_all(&buffer[..count])?;
            }
            if copied != size {
                return Err(failure("archive", "archive file size changed"));
            }
            output.set_permissions(fs::Permissions::from_mode(planned.mode & 0o777))?;
            output.sync_all()?;
        }
    }
    for entry in plan
        .iter()
        .filter(|entry| matches!(entry.kind, EntryKind::Symlink { .. }))
    {
        check_cancelled(cancelled)?;
        if let EntryKind::Symlink { target } = &entry.kind {
            let (parent_name, leaf) = split_parent(&entry.path)?;
            let parent = open_directory_beneath(&stage_fd, parent_name)?;
            symlink_at(&parent, leaf, target)?;
            set_symlink_mode_at(&parent, leaf, entry.mode & 0o777)?;
        }
    }
    directories.sort_by_key(|entry| std::cmp::Reverse(entry.path.matches('/').count()));
    for entry in directories {
        check_cancelled(cancelled)?;
        let directory = open_directory_beneath(&stage_fd, &entry.path)?;
        directory.set_permissions(fs::Permissions::from_mode(entry.mode & 0o777))?;
        directory.sync_all()?;
    }
    stage_fd.sync_all()?;
    Ok(())
}

fn split_parent(path: &str) -> io::Result<(&str, &str)> {
    match path.rsplit_once('/') {
        Some((parent, name)) if !name.is_empty() => Ok((parent, name)),
        None if !path.is_empty() => Ok(("", path)),
        _ => Err(failure("archive", "archive path is invalid")),
    }
}

fn c_name(name: &str) -> io::Result<CString> {
    if name.is_empty() || name.contains('/') {
        return Err(failure("archive", "archive path component is invalid"));
    }
    CString::new(name).map_err(|_| failure("archive", "archive path contains NUL"))
}

fn open_directory(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}

fn open_directory_at(parent: &File, name: &str) -> io::Result<File> {
    let name = c_name(name)?;
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

fn open_directory_beneath(root: &File, path: &str) -> io::Result<File> {
    let mut directory = root.try_clone()?;
    if !path.is_empty() {
        for part in path.split('/') {
            directory = open_directory_at(&directory, part)?;
        }
    }
    Ok(directory)
}

fn mkdir_at(parent: &File, name: &str, mode: u32) -> io::Result<()> {
    let name = c_name(name)?;
    if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), mode as libc::mode_t) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn create_file_at(parent: &File, name: &str, mode: u32) -> io::Result<File> {
    let name = c_name(name)?;
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            mode as libc::c_uint,
        )
    };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

fn symlink_at(parent: &File, name: &str, target: &str) -> io::Result<()> {
    let name = c_name(name)?;
    let target =
        CString::new(target).map_err(|_| failure("archive", "symlink target contains NUL"))?;
    if unsafe { libc::symlinkat(target.as_ptr(), parent.as_raw_fd(), name.as_ptr()) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "macos")]
fn set_symlink_mode_at(parent: &File, name: &str, mode: u32) -> io::Result<()> {
    let name = c_name(name)?;
    if unsafe {
        libc::fchmodat(
            parent.as_raw_fd(),
            name.as_ptr(),
            mode as libc::mode_t,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } == 0
    {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "macos")]
fn verify_app(path: &Path, pin: &ArtifactPin) -> io::Result<()> {
    let verified = crate::installed::validate_at(
        path,
        pin.component,
        Some((&pin.codesign_requirement, &pin.team_identifier)),
    );
    match pin.component {
        Component::App => verified,
        Component::Host => verified.map_err(|_| {
            failure(
                "publisher",
                "component publisher or manifest verification failed",
            )
        }),
    }
}

#[cfg(target_os = "linux")]
fn set_symlink_mode_at(_parent: &File, _name: &str, mode: u32) -> io::Result<()> {
    if mode == 0o777 {
        Ok(())
    } else {
        Err(failure("archive", "Linux symlink mode must be 777"))
    }
}

#[cfg(target_os = "linux")]
fn verify_app(path: &Path, pin: &ArtifactPin) -> io::Result<()> {
    linux::verify_app(path, pin)
}

/// The app folder the bundled `rdx` runs from, held to this build's own manifest
/// (`component_linux::verify_bundled_app`).
#[cfg(all(target_os = "linux", feature = "in-app"))]
pub(crate) fn verify_bundled_app(path: &Path) -> io::Result<()> {
    linux::verify_bundled_app(path)
}

/// The app an update of the bundled `rdx` downloaded (`component_linux::verify_new_app`).
#[cfg(all(target_os = "linux", feature = "in-app"))]
pub(crate) fn verify_new_app(path: &Path, version: &str) -> io::Result<()> {
    linux::verify_new_app(path, version)
}

pub(crate) fn tree_sha256(root: &Path) -> io::Result<String> {
    tree_sha256_cancel(root, &mut || Ok(false))
}

fn tree_sha256_cancel(
    root: &Path,
    cancelled: &mut dyn FnMut() -> io::Result<bool>,
) -> io::Result<String> {
    let root_name = root
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| name.is_ascii())
        .ok_or_else(|| failure("integrity", "tree root is unsupported"))?;
    let root_fd = open_directory(root)?;
    #[cfg(target_os = "macos")]
    let mut entries = {
        let mut entries = Vec::new();
        collect_tree(root, Path::new(root_name), &mut entries, 0, cancelled)?;
        entries
    };
    #[cfg(target_os = "linux")]
    let mut entries = linux::collect_tree(&root_fd, root_name, cancelled)?;
    if entries.len() > MAX_ENTRIES as usize {
        return Err(failure("integrity", "tree entry count exceeds its limit"));
    }
    entries.sort_by(|left, right| left.0.as_bytes().cmp(right.0.as_bytes()));
    let mut hash = Sha256::new();
    let mut total_bytes = 0u64;
    #[cfg(target_os = "linux")]
    let mut plan = Vec::with_capacity(entries.len());
    for (relative, path) in entries {
        check_cancelled(cancelled)?;
        #[cfg(target_os = "macos")]
        let metadata = fs::symlink_metadata(&path)?;
        #[cfg(target_os = "linux")]
        let interior = relative
            .strip_prefix(root_name)
            .unwrap()
            .trim_start_matches('/');
        #[cfg(target_os = "linux")]
        let metadata = {
            let _ = path;
            linux::metadata(&root_fd, interior)?
        };
        #[cfg(target_os = "linux")]
        let link_target = if metadata.file_type().is_symlink() {
            Some(linux::read_link(&root_fd, interior)?)
        } else {
            None
        };
        let mode = metadata.permissions().mode() & 0o777;
        let bytes = relative.as_bytes();
        if metadata.file_type().is_dir() {
            hash.update(b"D");
        } else if metadata.file_type().is_file() {
            hash.update(b"F");
        } else if metadata.file_type().is_symlink() {
            hash.update(b"L");
        } else {
            return Err(failure("integrity", "tree contains unsupported entry"));
        }
        hash.update((bytes.len() as u32).to_be_bytes());
        hash.update(bytes);
        hash.update(mode.to_be_bytes());
        if metadata.file_type().is_file() {
            if metadata.len() > MAX_FILE_BYTES {
                return Err(failure("integrity", "tree file exceeds its limit"));
            }
            total_bytes = total_bytes
                .checked_add(metadata.len())
                .ok_or_else(|| failure("integrity", "tree size overflow"))?;
            if total_bytes > MAX_EXPANDED_BYTES {
                return Err(failure("integrity", "tree size exceeds its limit"));
            }
            hash.update(metadata.len().to_be_bytes());
            let interior = relative
                .strip_prefix(root_name)
                .and_then(|value| value.strip_prefix('/'))
                .ok_or_else(|| failure("integrity", "tree path escaped its root"))?;
            let mut file = open_relative_file(&root_fd, interior)?;
            let opened = file.metadata()?;
            if !opened.file_type().is_file()
                || opened.nlink() != 1
                || opened.len() != metadata.len()
            {
                return Err(failure("integrity", "tree file metadata changed"));
            }
            #[cfg(target_os = "linux")]
            if opened.mode() != metadata.mode()
                || opened.ino() != metadata.ino()
                || opened.dev() != metadata.dev()
                || opened.uid() != metadata.uid()
            {
                return Err(failure("integrity", "tree file changed while opening"));
            }
            let mut buffer = [0u8; 64 * 1024];
            let mut read = 0u64;
            loop {
                check_cancelled(cancelled)?;
                let count = file.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                read += count as u64;
                if read > metadata.len() {
                    return Err(failure("integrity", "tree file grew while hashing"));
                }
                hash.update(&buffer[..count]);
            }
            if read != metadata.len() {
                return Err(failure("integrity", "tree changed while hashing"));
            }
        } else if metadata.file_type().is_symlink() {
            #[cfg(target_os = "macos")]
            let target = fs::read_link(&path)?;
            #[cfg(target_os = "linux")]
            let target = link_target.as_ref().unwrap();
            let bytes = target.as_os_str().as_bytes();
            hash.update((bytes.len() as u32).to_be_bytes());
            hash.update(bytes);
        }
        #[cfg(target_os = "linux")]
        {
            let kind = if metadata.is_dir() {
                EntryKind::Directory
            } else if metadata.is_file() {
                EntryKind::File {
                    size: metadata.len(),
                }
            } else {
                let target = link_target
                    .unwrap()
                    .to_str()
                    .ok_or_else(|| failure("integrity", "unsupported tree link"))?
                    .to_owned();
                validate_link(&relative, &target, root_name)?;
                EntryKind::Symlink { target }
            };
            plan.push(PlannedEntry {
                path: relative,
                mode,
                kind,
            });
        }
    }
    #[cfg(target_os = "linux")]
    validate_link_graph(&plan, root_name)?;
    Ok(format!("{:x}", hash.finalize()))
}

fn open_relative_file(root: &File, path: &str) -> io::Result<File> {
    let mut parent = root.try_clone()?;
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            let name = c_name(part)?;
            let fd = unsafe {
                libc::openat(
                    parent.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
                )
            };
            return if fd < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(unsafe { File::from_raw_fd(fd) })
            };
        }
        parent = open_directory_at(&parent, part)?;
    }
    Err(failure("integrity", "tree file path is empty"))
}

#[cfg(target_os = "macos")]
fn collect_tree(
    path: &Path,
    relative: &Path,
    entries: &mut Vec<(String, PathBuf)>,
    depth: u16,
    cancelled: &mut dyn FnMut() -> io::Result<bool>,
) -> io::Result<()> {
    check_cancelled(cancelled)?;
    if depth > MAX_DEPTH || entries.len() >= MAX_ENTRIES as usize {
        return Err(failure("integrity", "tree shape exceeds its limit"));
    }
    let value = relative
        .to_str()
        .filter(|value| value.is_ascii())
        .ok_or_else(|| failure("integrity", "tree path is unsupported"))?
        .replace(std::path::MAIN_SEPARATOR, "/");
    if value.len() > MAX_PATH_BYTES as usize {
        return Err(failure("integrity", "tree path exceeds its limit"));
    }
    entries.push((value, path.to_owned()));
    if fs::symlink_metadata(path)?.file_type().is_dir() {
        for child in fs::read_dir(path)? {
            let child = child?;
            collect_tree(
                &child.path(),
                &relative.join(child.file_name()),
                entries,
                depth + 1,
                cancelled,
            )?;
        }
    }
    Ok(())
}

fn file_digest(
    path: &Path,
    expected: u64,
    cancelled: &mut dyn FnMut() -> io::Result<bool>,
) -> io::Result<String> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.file_type().is_file()
        || metadata.nlink() != 1
        || metadata.len() != expected
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
    {
        return Err(failure("integrity", "cached archive metadata mismatch"));
    }
    let mut hash = Sha256::new();
    let mut read = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        check_cancelled(cancelled)?;
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        read += count as u64;
        if read > expected {
            return Err(failure("integrity", "cached archive grew while hashing"));
        }
        hash.update(&buffer[..count]);
    }
    if read != expected || file.metadata()?.len() != expected {
        return Err(failure("integrity", "cached archive changed while hashing"));
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn is_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}
fn set_private_directory(path: &Path) -> io::Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

fn ensure_private_path(root: &Path, path: &Path) -> io::Result<()> {
    if !path.is_absolute()
        || !path.starts_with(root)
        || path
            .components()
            .any(|part| matches!(part, PathComponent::ParentDir | PathComponent::CurDir))
    {
        return Err(failure("integrity", "private path escaped its owned root"));
    }
    private_directory(root)?;
    let mut current = root.to_owned();
    for part in path
        .strip_prefix(root)
        .map_err(|_| failure("integrity", "private path escaped its owned root"))?
        .components()
    {
        let PathComponent::Normal(part) = part else {
            return Err(failure("integrity", "private path is not normalized"));
        };
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(_) => private_directory(&current)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                use std::os::unix::fs::DirBuilderExt;
                match fs::DirBuilder::new().mode(0o700).create(&current) {
                    Ok(()) => (),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
                    Err(error) => return Err(error),
                }
                private_directory(&current)?;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn private_directory(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_dir()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
    {
        return Err(failure(
            "destination_conflict",
            "private path ownership or mode is unsafe",
        ));
    }
    Ok(())
}
fn sync_directory(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}
fn rename_exclusive(source: &Path, destination: &Path) -> io::Result<()> {
    let source = CString::new(source.as_os_str().as_bytes())
        .map_err(|_| failure("io", "source path contains NUL"))?;
    let destination = CString::new(destination.as_os_str().as_bytes())
        .map_err(|_| failure("io", "destination path contains NUL"))?;
    #[cfg(target_os = "macos")]
    unsafe extern "C" {
        fn renamex_np(
            from: *const libc::c_char,
            to: *const libc::c_char,
            flags: u32,
        ) -> libc::c_int;
    }
    #[cfg(target_os = "macos")]
    let result = unsafe { renamex_np(source.as_ptr(), destination.as_ptr(), RENAME_EXCL) };
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            destination.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Atomically swaps two existing directories on the same volume.
fn exchange(source: &Path, destination: &Path) -> io::Result<()> {
    let source = CString::new(source.as_os_str().as_bytes())
        .map_err(|_| failure("io", "source path contains NUL"))?;
    let destination = CString::new(destination.as_os_str().as_bytes())
        .map_err(|_| failure("io", "destination path contains NUL"))?;
    #[cfg(target_os = "macos")]
    unsafe extern "C" {
        fn renamex_np(
            from: *const libc::c_char,
            to: *const libc::c_char,
            flags: u32,
        ) -> libc::c_int;
    }
    #[cfg(target_os = "macos")]
    let result = unsafe { renamex_np(source.as_ptr(), destination.as_ptr(), RENAME_SWAP) };
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            destination.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// The versions a pin names, as an installed component's profile names them.
fn pin_profile(pin: &ArtifactPin) -> ComponentProfile {
    ComponentProfile {
        version: pin.version.clone(),
        control_protocol: pin.control_protocol,
        session_protocol: pin.session_protocol,
        media_abi: pin.media_abi,
        owner_wire: pin.owner_wire,
        direct_version: pin.direct_version,
    }
}

/// A development build may also replace one of its own versions. Development builds of one
/// version differ only in their trees, which the caller has found to differ; the publisher
/// requirement and continuity with the installed app still decide whether it is replaced.
/// Nothing orders two builds of one version, so each replaces the other: two CLIs of one
/// version used in turn on one Mac swap the installed apps back and forth (known churn, kept
/// until builds carry an order such as their commit time).
fn replaceable_on(channel: &str, installed: &ComponentProfile, pin: &ArtifactPin) -> bool {
    let pinned = pin_profile(pin);
    // Every development build of the Linux app and host has the workspace's version too.
    let has_rebuilds =
        cfg!(any(target_os = "macos", target_os = "linux")) || pin.component == Component::App;
    let is_rebuild = has_rebuilds
        && channel == "development"
        && component_version::is_same_build_line(installed, &pinned);
    is_rebuild || component_version::replaceable(installed, &pinned)
}

fn failure(code: &str, message: &str) -> io::Error {
    io::Error::other(format!("{code}: {message}"))
}

fn check_cancelled(cancelled: &mut dyn FnMut() -> io::Result<bool>) -> io::Result<()> {
    if cancelled()? {
        Err(failure("cancelled", "component acquisition owner closed"))
    } else {
        Ok(())
    }
}

#[cfg(feature = "distribution-fixture")]
pub(crate) fn error_code(error: &io::Error) -> &'static str {
    for code in [
        "unavailable",
        "cancelled",
        "transport",
        "integrity",
        "archive",
        "publisher",
        "destination_conflict",
        "lock_timeout",
    ] {
        if error.to_string().starts_with(code) {
            return code;
        }
    }
    "io"
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn entry(path: &str, kind: EntryKind) -> PlannedEntry {
        PlannedEntry {
            path: path.to_owned(),
            mode: 0o755,
            kind,
        }
    }

    fn scratch(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!("rdx-component-{label}-{}", std::process::id()))
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    fn app_catalog(root: &Path) -> io::Result<Catalog> {
        let mut pin = download_pin(String::new(), b"fixture");
        pin.component = Component::App;
        pin.app_name = Component::App.app_name()?.into();
        pin.control_protocol = Component::App.control_protocol();
        pin.media_abi = None;
        pin.owner_wire = Some(rdx_control::client_owner::wire::PROTOCOL);
        pin.direct_version = Some(crate::component::APP_DIRECT_VERSION);
        Ok(Catalog {
            isolated_root: Some(root.to_owned()),
            private_root: root.to_owned(),
            cache_root: root.join("cache"),
            attempt_root: root.join("attempts"),
            artifacts: vec![pin],
            app_pin_error: None,
            existing_trust: ExistingTrust::ExactPin,
            fixture: true,
            loopback_source: false,
        })
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    fn app_manifest() -> serde_json::Value {
        serde_json::json!({
            "component": "app", "version": env!("CARGO_PKG_VERSION"),
            "channel": rdx_control::CHANNEL, "architecture": std::env::consts::ARCH,
            "control_protocol": Component::App.control_protocol(),
            "owner_wire": rdx_control::client_owner::wire::PROTOCOL,
            "session_protocol": rdx_control::SESSION_PROTOCOL,
            "direct_version": crate::component::APP_DIRECT_VERSION,
        })
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    fn app_lookup_error(
        setup: impl FnOnce(&Path, &mut Catalog) -> io::Result<()>,
    ) -> io::Result<io::Error> {
        let root = std::env::temp_dir().join(format!("rdx-app-choice-{}", rdx_control::nonce()?));
        let mut catalog = app_catalog(&root)?;
        let app = destination(Component::App, &catalog)?;
        let resources = app.join("Contents/Resources");
        fs::create_dir_all(&resources)?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        fs::write(
            resources.join("rdx-component.json"),
            serde_json::to_vec(&app_manifest())?,
        )?;
        fs::write(app.join("payload"), b"original")?;
        catalog.artifacts[0].tree_sha256 = tree_sha256(&app)?;
        setup(&app, &mut catalog)?;
        let error = existing(Component::App, &catalog)
            .err()
            .expect("fixture must refuse");
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        if fs::symlink_metadata(&app).is_ok_and(|metadata| metadata.file_type().is_dir()) {
            fs::set_permissions(&app, fs::Permissions::from_mode(0o700))?;
            for file in [resources.join("rdx-component.json"), app.join("payload")] {
                if file.is_file() {
                    fs::set_permissions(file, fs::Permissions::from_mode(0o600))?;
                }
            }
        }
        fs::remove_dir_all(root)?;
        Ok(error)
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn app_lookup_marks_verification_and_keeps_filesystem_errors_unmarked() -> io::Result<()> {
        use crate::installed::AppLookupError;
        if rdx_control::CHANNEL != "development" {
            return Ok(());
        }
        let mut failures = Vec::new();
        for (source, error, expected) in [
            (
                "app absent",
                app_lookup_error(|app, _| fs::remove_dir_all(app))?,
                "absent",
            ),
            (
                "pin unavailable",
                app_lookup_error(|_, catalog| {
                    catalog.artifacts.clear();
                    Ok(())
                })?,
                "absent",
            ),
            (
                "invalid compiled pin",
                app_lookup_error(|_, catalog| {
                    catalog.app_pin_error = Some("integrity: invalid compiled app pin".into());
                    Ok(())
                })?,
                "invalid pin",
            ),
            (
                "invalid pin fields",
                app_lookup_error(|_, catalog| {
                    catalog.artifacts[0].direct_version = Some(1);
                    Ok(())
                })?,
                "invalid pin",
            ),
            (
                "tree hash",
                app_lookup_error(|app, _| fs::write(app.join("payload"), b"changed"))?,
                "mismatch",
            ),
            (
                "manifest",
                app_lookup_error(|app, _| {
                    fs::write(app.join("Contents/Resources/rdx-component.json"), b"{")
                })?,
                "mismatch",
            ),
            (
                "manifest version",
                app_lookup_error(|app, _| {
                    let mut manifest = app_manifest();
                    manifest["version"] = serde_json::json!("0.0.1");
                    fs::write(
                        app.join("Contents/Resources/rdx-component.json"),
                        serde_json::to_vec(&manifest)?,
                    )
                })?,
                "mismatch",
            ),
            ("signature", app_lookup_error(|_, _| Ok(()))?, "mismatch"),
            (
                "symlinked bundle",
                app_lookup_error(|app, _| {
                    let original = app.with_file_name("original.app");
                    fs::rename(app, &original)?;
                    std::os::unix::fs::symlink(original, app)
                })?,
                "refusal",
            ),
            (
                "non-directory bundle",
                app_lookup_error(|app, _| {
                    fs::remove_dir_all(app)?;
                    fs::write(app, b"not an app")
                })?,
                "refusal",
            ),
            (
                "parent integrity",
                app_lookup_error(|app, _| {
                    fs::set_permissions(app.parent().unwrap(), fs::Permissions::from_mode(0o777))
                })?,
                "refusal",
            ),
            (
                "parent I/O",
                app_lookup_error(|app, _| {
                    fs::set_permissions(app.parent().unwrap(), fs::Permissions::from_mode(0o000))
                })?,
                "refusal",
            ),
            (
                "bundle read permission",
                app_lookup_error(|app, _| {
                    fs::set_permissions(app, fs::Permissions::from_mode(0o000))
                })?,
                "refusal",
            ),
            (
                "manifest missing",
                app_lookup_error(|app, _| {
                    fs::remove_file(app.join("Contents/Resources/rdx-component.json"))
                })?,
                "refusal",
            ),
            (
                "manifest read permission",
                app_lookup_error(|app, _| {
                    fs::set_permissions(
                        app.join("Contents/Resources/rdx-component.json"),
                        fs::Permissions::from_mode(0o000),
                    )
                })?,
                "refusal",
            ),
            (
                "tree read permission",
                app_lookup_error(|app, _| {
                    fs::set_permissions(app.join("payload"), fs::Permissions::from_mode(0o000))
                })?,
                "refusal",
            ),
        ] {
            let actual = match error
                .get_ref()
                .and_then(|cause| cause.downcast_ref::<AppLookupError>())
            {
                Some(AppLookupError::Absent(_)) => "absent",
                Some(AppLookupError::InvalidPin(_)) => "invalid pin",
                Some(AppLookupError::Mismatch(_)) => "mismatch",
                None => "refusal",
            };
            if actual != expected {
                failures.push(format!("{source}: {actual}, expected {expected}"));
            }
        }
        assert!(
            failures.is_empty(),
            "wrong app error classification for {failures:?}"
        );
        Ok(())
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn app_existing_lookup_preserves_manifest_incompatibility_reason() -> io::Result<()> {
        if rdx_control::CHANNEL != "development" {
            return Ok(());
        }
        let root = std::env::temp_dir().join(format!("rdx-app-manifest-{}", rdx_control::nonce()?));
        let mut catalog = app_catalog(&root)?;
        let app = destination(Component::App, &catalog)?;
        let resources = app.join("Contents/Resources");
        fs::create_dir_all(&resources)?;
        let manifest_path = resources.join("rdx-component.json");
        let base = app_manifest();
        fs::write(&manifest_path, serde_json::to_vec(&base)?)?;
        let original_tree = tree_sha256(&app)?;
        for (field, value) in [
            ("component", serde_json::json!("viewer")),
            ("version", serde_json::json!("0.0.1")),
            ("channel", serde_json::json!("release")),
            ("architecture", serde_json::json!("other")),
            ("control_protocol", serde_json::json!(4)),
            ("owner_wire", serde_json::json!(1)),
            (
                "session_protocol",
                serde_json::json!(rdx_control::SESSION_PROTOCOL - 1),
            ),
            ("direct_version", serde_json::json!(1)),
            ("media_abi", serde_json::json!(rdx_control::MEDIA_ABI)),
            ("owner_wire", serde_json::Value::Null),
            ("direct_version", serde_json::Value::Null),
        ] {
            let mut changed = base.clone();
            if value.is_null() {
                changed.as_object_mut().unwrap().remove(field);
            } else {
                changed[field] = value;
            }
            fs::write(&manifest_path, serde_json::to_vec(&changed)?)?;
            for tree in [original_tree.clone(), tree_sha256(&app)?] {
                catalog.artifacts[0].tree_sha256 = tree;
                let error = existing(Component::App, &catalog).err().unwrap();
                assert_eq!(
                    error.to_string(),
                    "installed RDX component is incompatible with this CLI. Update the matching RDX component before launching.",
                    "{field}"
                );
            }
        }
        assert!(!catalog.cache_root.exists());
        assert!(!catalog.attempt_root.exists());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn app_lookup_refuses_a_changed_tree_before_signature_verification() -> io::Result<()> {
        if rdx_control::CHANNEL != "development" {
            return Ok(());
        }
        let root = std::env::temp_dir().join(format!("rdx-app-pin-{}", rdx_control::nonce()?));
        let mut catalog = app_catalog(&root)?;
        let app = destination(Component::App, &catalog)?;
        let resources = app.join("Contents/Resources");
        fs::create_dir_all(&resources)?;
        fs::write(
            resources.join("rdx-component.json"),
            serde_json::to_vec(&app_manifest())?,
        )?;
        let payload = app.join("payload");
        fs::write(&payload, b"original")?;
        catalog.artifacts[0].tree_sha256 = tree_sha256(&app)?;
        fs::write(&payload, b"changed")?;
        let error = existing(Component::App, &catalog).err().unwrap();
        assert_eq!(
            error.to_string(),
            "destination_conflict: installed component tree differs from the catalog"
        );
        assert_eq!(fs::read(&payload)?, b"changed");
        assert!(!catalog.cache_root.exists());
        assert!(!catalog.attempt_root.exists());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn host_existing_lookup_keeps_legacy_verification_refusal() -> io::Result<()> {
        let root =
            std::env::temp_dir().join(format!("rdx-existing-legacy-{}", rdx_control::nonce()?));
        fs::create_dir(&root)?;
        let mut catalog = Catalog {
            isolated_root: Some(root.clone()),
            private_root: root.clone(),
            cache_root: root.join("cache"),
            attempt_root: root.join("attempts"),
            artifacts: Vec::new(),
            app_pin_error: None,
            existing_trust: ExistingTrust::ExactPin,
            fixture: true,
            loopback_source: false,
        };
        let component = Component::Host;
        let app = destination(component, &catalog)?;
        fs::create_dir(&app)?;
        let mut pin = download_pin(String::new(), b"fixture");
        pin.component = component;
        pin.app_name = component.app_name()?.into();
        pin.control_protocol = component.control_protocol();
        pin.tree_sha256 = tree_sha256(&app)?;
        catalog.artifacts = vec![pin];
        let error = existing(component, &catalog).err().unwrap();
        assert_eq!(
            error.to_string(),
            "destination_conflict: installed component tree differs from the catalog"
        );
        assert!(!catalog.cache_root.exists());
        assert!(!catalog.attempt_root.exists());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn ensure_acquires_the_app_only_from_a_pinned_source() -> io::Result<()> {
        if rdx_control::CHANNEL != "development" {
            return Ok(());
        }
        let root =
            std::env::temp_dir().join(format!("rdx-app-no-acquisition-{}", rdx_control::nonce()?));
        fs::create_dir(&root)?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        let mut catalog = app_catalog(&root)?;
        let error = ensure(
            Component::App,
            &catalog,
            &mut || panic!("an absent app is never acquired"),
            &mut |_| panic!("an absent app has no installation progress"),
        )
        .err()
        .unwrap();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        let reason = "integrity: invalid compiled app pin";
        catalog.app_pin_error = Some(reason.into());
        assert_eq!(
            ensure(
                Component::App,
                &catalog,
                &mut || panic!("an invalid app pin is never acquired"),
                &mut |_| panic!("an invalid app pin has no installation progress"),
            )
            .err()
            .unwrap()
            .to_string(),
            reason
        );
        catalog.app_pin_error = None;
        assert_eq!(fs::read_dir(&root)?.count(), 0);
        // A pin with a source is acquired as the host is: the acquisition starts,
        // and here it is cancelled at its first check, before anything is downloaded.
        catalog.artifacts[0].url = "https://192.0.2.1/components/archive.tar.gz".into();
        let mut cancellation_checks = 0;
        let mut stages = Vec::new();
        let error = ensure(
            Component::App,
            &catalog,
            &mut || {
                cancellation_checks += 1;
                Ok(true)
            },
            &mut |stage| stages.push(stage),
        )
        .err()
        .unwrap();
        assert_eq!(cancellation_checks, 1);
        assert!(stages.is_empty());
        assert!(error.to_string().starts_with("cancelled:"), "{error}");
        assert!(!destination(Component::App, &catalog)?.exists());
        assert_eq!(fs::read_dir(&catalog.attempt_root)?.count(), 0);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    /// An app pin without a source installs from its archive in the cache, as on Linux: the
    /// cached file with the pin's digest is unpacked beside the destination and installed only
    /// once it passes every check an install makes, which this unsigned fixture does not, so
    /// nothing is installed and the cache keeps the archive.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn an_app_pin_without_a_source_installs_from_its_archive_in_the_cache() -> io::Result<()> {
        use crate::installed::AppLookupError;
        if rdx_control::CHANNEL != "development" {
            return Ok(());
        }
        let root = std::env::temp_dir().join(format!("rdx-app-cached-{}", rdx_control::nonce()?));
        let source = root.with_extension("source");
        fs::create_dir(&root)?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        let tree = source.join(Component::App.app_name()?);
        fs::create_dir_all(tree.join("Contents/Resources"))?;
        fs::write(
            tree.join("Contents/Resources/rdx-component.json"),
            serde_json::to_vec(&app_manifest())?,
        )?;
        let archive = archive_of(&tree)?;
        let mut catalog = app_catalog(&root)?;
        let pin = &mut catalog.artifacts[0];
        pin.compressed_bytes = archive.len() as u64;
        pin.archive_sha256 = format!("{:x}", Sha256::digest(&archive));
        pin.tree_sha256 = tree_sha256(&tree)?;
        pin.max_expanded_bytes = 64 * 1024;
        seed(&catalog, &archive)?;
        let mut stages = Vec::new();
        let refused = ensure(Component::App, &catalog, &mut || Ok(false), &mut |stage| {
            stages.push(stage)
        })
        .err();
        let installed = destination(Component::App, &catalog)?.exists();
        let cached = fs::read(cached_archive_path(&catalog.artifacts[0], &catalog))?;
        fs::remove_dir_all(&root)?;
        fs::remove_dir_all(&source)?;
        let refused = refused.expect("an unsigned app was installed");
        let is_absent = matches!(
            refused
                .get_ref()
                .and_then(|cause| cause.downcast_ref::<AppLookupError>()),
            Some(AppLookupError::Absent(_))
        );
        assert!(!is_absent, "the cached archive was not taken: {refused}");
        assert!(
            stages.contains(&InstallStage::Extracting),
            "{stages:?}: {refused}"
        );
        assert!(!installed, "an app that failed its checks was put in place");
        assert_eq!(cached, archive);
        Ok(())
    }

    /// A repair whose pin names no source, with no archive in the cache, says so and changes
    /// nothing: the installed copy, damaged as it is, stays, and nothing is made beside it.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn a_repair_with_nothing_to_install_from_changes_nothing() -> io::Result<()> {
        if rdx_control::CHANNEL != "development" {
            return Ok(());
        }
        let root =
            std::env::temp_dir().join(format!("rdx-app-no-repair-{}", rdx_control::nonce()?));
        fs::create_dir(&root)?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        let catalog = app_catalog(&root)?;
        let app = destination(Component::App, &catalog)?;
        fs::create_dir_all(app.join("Contents/Resources"))?;
        fs::write(app.join("payload"), b"damaged")?;
        let before = (CopyIdentity::of(&app)?, tree_sha256(&app)?);
        let refused = repair_app(&catalog, None, &mut || Ok(false), &mut |_| ()).err();
        let after = (CopyIdentity::of(&app)?, tree_sha256(&app)?);
        let mut left = fs::read_dir(&root)?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<io::Result<Vec<_>>>()?;
        left.sort();
        fs::remove_dir_all(&root)?;
        let refused = refused.expect("a repair with nothing to install from went on");
        assert_eq!(
            refused.to_string(),
            format!("unavailable: {NOTHING_TO_REPAIR_FROM}")
        );
        assert_eq!(before, after, "the installed copy changed");
        assert_eq!(
            left,
            [app.file_name().unwrap()],
            "a repair left files beside the app"
        );
        Ok(())
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn a_join_may_choose_an_absent_app_only_where_its_pin_can_acquire_it() -> io::Result<()> {
        use crate::installed::AppLookupError;
        if rdx_control::CHANNEL != "development" {
            return Ok(());
        }
        let kind = |error: io::Error| match error
            .get_ref()
            .and_then(|cause| cause.downcast_ref::<AppLookupError>())
        {
            Some(AppLookupError::Absent(_)) => "absent",
            Some(AppLookupError::InvalidPin(_)) => "invalid pin",
            Some(AppLookupError::Mismatch(_)) => "mismatch",
            None => "refusal",
        };
        let root =
            std::env::temp_dir().join(format!("rdx-app-available-{}", rdx_control::nonce()?));
        fs::create_dir(&root)?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        let mut catalog = app_catalog(&root)?;
        assert_eq!(kind(app_available(&catalog).unwrap_err()), "absent");
        catalog.artifacts[0].url = "https://192.0.2.1/components/archive.tar.gz".into();
        app_available(&catalog)?;
        // An installed app that differs and is not this publisher's own is not replaced, so a
        // join is refused with why.
        let app = destination(Component::App, &catalog)?;
        fs::create_dir_all(app.join("Contents/Resources"))?;
        fs::write(
            app.join("Contents/Resources/rdx-component.json"),
            serde_json::to_vec(&app_manifest())?,
        )?;
        assert_eq!(kind(app_available(&catalog).unwrap_err()), "mismatch");
        catalog.artifacts.clear();
        assert_eq!(kind(app_available(&catalog).unwrap_err()), "absent");
        assert!(!catalog.cache_root.exists());
        assert!(!catalog.attempt_root.exists());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn the_refusal_of_another_signers_install_gives_the_steps_that_replace_it() -> io::Result<()> {
        for component in [Component::Host, Component::App] {
            let name = component.app_name()?;
            let refusal = another_publisher(component).to_string();
            assert!(refusal.starts_with("destination_conflict: "), "{refusal}");
            assert!(refusal.contains("signed by another identity"), "{refusal}");
            assert!(
                refusal.contains(&format!("rm -r ~/Applications/'{name}'")),
                "{refusal}"
            );
            assert_eq!(
                refusal.contains("rdx host --daemon-remove"),
                component == Component::Host,
                "{refusal}"
            );
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn after_an_install_only_the_newest_previous_copy_and_the_pinned_archives_are_kept(
    ) -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("rdx-retained-{}", rdx_control::nonce()?));
        fs::create_dir(&root)?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        let pin = download_pin(String::new(), b"pinned");
        let catalog = Catalog {
            isolated_root: Some(root.clone()),
            private_root: root.clone(),
            cache_root: root.join("components"),
            attempt_root: root.join("attempts"),
            artifacts: vec![pin.clone()],
            app_pin_error: None,
            existing_trust: ExistingTrust::ExactPin,
            fixture: true,
            loopback_source: false,
        };
        // The app's development name, which the pruning only matches by.
        let (app, host) = ("RDX Development.app", Component::Host.app_name()?);
        let previous = root.join("previous");
        let retained = [
            format!("100-7-{app}"),
            format!("300-8-{app}"),
            format!("200-9-{app}"),
            format!("50-7-{host}"),
            format!("40-8-{host}"),
            "kept by hand".to_owned(),
        ];
        let unpinned = format!("{:x}", Sha256::digest(b"an earlier build"));
        let cached = [
            pin.archive_sha256.clone(),
            unpinned,
            "not a digest".to_owned(),
        ];
        for directory in retained
            .iter()
            .map(|name| previous.join(name))
            .chain(cached.iter().map(|name| catalog.cache_root.join(name)))
        {
            fs::create_dir_all(&directory)?;
            fs::write(directory.join("payload"), b"retained")?;
        }
        prune_retained(&catalog, app)?;
        let names = |directory: &Path| -> io::Result<BTreeSet<String>> {
            fs::read_dir(directory)?
                .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
                .collect()
        };
        let (kept_previous, kept_cache) = (names(&previous)?, names(&catalog.cache_root)?);
        fs::remove_dir_all(root)?;
        // The other component's copies wait for its own install.
        assert_eq!(
            kept_previous,
            BTreeSet::from([
                format!("300-8-{app}"),
                format!("50-7-{host}"),
                format!("40-8-{host}"),
                "kept by hand".to_owned(),
            ])
        );
        assert_eq!(
            kept_cache,
            BTreeSet::from([pin.archive_sha256, "not a digest".to_owned()])
        );
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_install_stands_when_its_older_copies_cannot_be_removed() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("rdx-untidy-{}", rdx_control::nonce()?));
        let previous = root.join("previous");
        fs::create_dir_all(previous.join("100-7-older.app"))?;
        let catalog = Catalog {
            isolated_root: Some(root.clone()),
            private_root: root.clone(),
            cache_root: root.join("components"),
            attempt_root: root.join("attempts"),
            artifacts: Vec::new(),
            app_pin_error: None,
            existing_trust: ExistingTrust::ExactPin,
            fixture: true,
            loopback_source: false,
        };
        let installed = InstalledComponent::new(
            Component::Host,
            root.join("Host.app"),
            EnsureOutcome::Installed,
            ArchiveSource::Downloaded,
            Some("0".repeat(64)),
        );
        fs::set_permissions(&previous, fs::Permissions::from_mode(0o000))?;
        let kept = tidy_after_install(&catalog, "older.app", Ok(installed));
        fs::set_permissions(&previous, fs::Permissions::from_mode(0o700))?;
        let untouched = previous.join("100-7-older.app").is_dir();
        fs::remove_dir_all(root)?;
        let kept = kept?;
        assert_eq!(kept.outcome, EnsureOutcome::Installed);
        assert_eq!(kept.archive_source, ArchiveSource::Downloaded);
        assert!(untouched);
        Ok(())
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn a_component_that_a_process_runs_from_is_found_in_use() -> io::Result<()> {
        let root = scratch("in-use");
        let _ = fs::remove_dir_all(&root);
        let app = root.join(Component::App.app_name()?);
        fs::create_dir_all(app.join("Contents/MacOS"))?;
        let program = app.join("Contents/MacOS/fixture");
        fs::copy("/bin/sleep", &program)?;
        // A plain copy of a platform binary loses its platform signature and newer
        // macOS kills it at launch; an ad hoc signature lets the copy run.
        let signed = std::process::Command::new("codesign")
            .args(["--force", "--sign", "-"])
            .arg(&program)
            .output()?;
        assert!(
            signed.status.success(),
            "ad hoc signing the in-use fixture failed: {}",
            String::from_utf8_lossy(&signed.stderr)
        );
        require_not_in_use(Component::App, &app, None)?;
        let mut running = std::process::Command::new(&program).arg("30").spawn()?;
        // Without a live process the check below would pass for the wrong reason.
        assert!(
            running.try_wait()?.is_none(),
            "the copied /bin/sleep fixture exited at launch, so no process runs from the bundle"
        );
        let refused = require_not_in_use(Component::App, &app, None);
        // The app that asked for a repair goes on running from it; it alone is not looked at,
        // and any other process that runs from the bundle still refuses.
        let spared = require_not_in_use(Component::App, &app, Some(running.id()));
        let mut other = std::process::Command::new(&program).arg("30").spawn()?;
        let other_runs = other.try_wait()?.is_none();
        let refused_beside_spared = require_not_in_use(Component::App, &app, Some(running.id()));
        if refused.is_ok() {
            use std::os::unix::process::ExitStatusExt;

            thread::sleep(Duration::from_millis(50));
            let first_status = running.try_wait()?;
            let second_status = other.try_wait()?;
            let child_live = first_status.is_none();
            let other_live = second_status.is_none();
            let first_success = first_status.as_ref().is_some_and(|status| status.success());
            let other_success = second_status
                .as_ref()
                .is_some_and(|status| status.success());
            let first_code = first_status.as_ref().and_then(|status| status.code());
            let other_code = second_status.as_ref().and_then(|status| status.code());
            let first_signal = first_status.as_ref().and_then(|status| status.signal());
            let other_signal = second_status.as_ref().and_then(|status| status.signal());
            let canonical_program = fs::canonicalize(&program)?;
            let program_already_canonical = canonical_program == program;
            let mut path = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
            let length = unsafe {
                libc::proc_pidpath(
                    running.id() as libc::pid_t,
                    path.as_mut_ptr().cast(),
                    path.len() as u32,
                )
            };
            let proc_path_matches = length > 0
                && Path::new(std::ffi::OsStr::from_bytes(&path[..length as usize]))
                    == canonical_program;
            let second_scan_sees_component = runs_from(&app, None)?;
            eprintln!(
                "in-use fixture diagnostics: child_live={child_live} child_success={first_success} child_code={first_code:?} child_signal={first_signal:?} other_live={other_live} other_success={other_success} other_code={other_code:?} other_signal={other_signal:?} program_already_canonical={program_already_canonical} proc_path_matches={proc_path_matches} second_scan_sees_component={second_scan_sees_component}"
            );
        }
        for process in [&mut running, &mut other] {
            process.kill()?;
            process.wait()?;
        }
        let in_use = format!(
            "destination_conflict: {} is running: quit it before updating it",
            Component::App.app_name()?
        );
        assert_eq!(refused.unwrap_err().to_string(), in_use);
        spared?;
        assert!(other_runs, "the second fixture exited at launch");
        assert_eq!(refused_beside_spared.unwrap_err().to_string(), in_use);
        require_not_in_use(Component::App, &app, None)?;
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn a_process_whose_executable_was_deleted_does_not_fail_the_in_use_check() -> io::Result<()> {
        let root = scratch("in-use-deleted-executable");
        let _ = fs::remove_dir_all(&root);
        let other = root.join(Component::App.app_name()?);
        fs::create_dir_all(&other)?;
        let program = root.join("fixture");
        fs::copy("/bin/sleep", &program)?;
        let signed = std::process::Command::new("codesign")
            .args(["--force", "--sign", "-"])
            .arg(&program)
            .output()?;
        assert!(
            signed.status.success(),
            "ad hoc signing the deleted-executable fixture failed: {}",
            String::from_utf8_lossy(&signed.stderr)
        );
        let mut running = std::process::Command::new(&program).arg("30").spawn()?;
        // Without a live process the check below would pass for the wrong reason.
        assert!(
            running.try_wait()?.is_none(),
            "the copied /bin/sleep fixture exited at launch, so no process outlives its file"
        );
        // proc_pidpath answers ENOENT for this process from now on, as for any process whose
        // app was updated while it ran.
        fs::remove_file(&program)?;
        let checked = require_not_in_use(Component::App, &other, None);
        running.kill()?;
        running.wait()?;
        fs::remove_dir_all(root)?;
        checked
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn unpinned_release_policy_preserves_occupied_app_without_writes() -> io::Result<()> {
        let root = scratch("unpinned-release");
        fs::create_dir(&root)?;
        let catalog = Catalog {
            isolated_root: Some(root.clone()),
            private_root: root.clone(),
            cache_root: root.join("cache"),
            attempt_root: root.join("attempts"),
            artifacts: Vec::new(),
            app_pin_error: None,
            existing_trust: ExistingTrust::ExactPin,
            fixture: false,
            loopback_source: false,
        };
        let component = Component::Host;
        let error = ensure(component, &catalog, &mut || Ok(false), &mut |_| ())
            .err()
            .unwrap();
        assert!(error.to_string().starts_with("unavailable:"));
        let app = root.join(component.app_name()?);
        fs::create_dir(&app)?;
        fs::write(app.join("preserve"), b"untrusted")?;
        let error = ensure(component, &catalog, &mut || Ok(false), &mut |_| ())
            .err()
            .unwrap();
        assert!(error.to_string().starts_with("unavailable:"));
        assert_eq!(fs::read(app.join("preserve"))?, b"untrusted");
        assert!(!catalog.cache_root.exists());
        assert!(!catalog.attempt_root.exists());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn destination_stage_is_private_and_beside_the_app() -> io::Result<()> {
        use std::os::unix::fs::DirBuilderExt;

        let root = scratch("destination-stage-location");
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let destination = root.join("Fixture.app");
        let stage = create_destination_stage(&destination)?;
        let metadata = fs::symlink_metadata(&stage.path)?;
        assert_eq!(stage.path.parent(), Some(root.as_path()));
        assert!(stage
            .path
            .file_name()
            .unwrap()
            .as_bytes()
            .starts_with(b".rdx-component-stage-"));
        assert!(metadata.file_type().is_dir());
        assert_eq!(metadata.uid(), unsafe { libc::geteuid() });
        assert_eq!(metadata.mode() & 0o777, 0o700);
        assert_eq!(metadata.dev(), fs::symlink_metadata(&root)?.dev());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn destination_stage_rejects_unsafe_parent_without_creating_children() -> io::Result<()> {
        use std::os::unix::fs::DirBuilderExt;

        let root = scratch("destination-stage-unsafe");
        let outside = scratch("destination-stage-outside");
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        fs::DirBuilder::new().mode(0o700).create(&outside)?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o777))?;
        assert!(create_destination_stage(&root.join("Fixture.app")).is_err());
        assert_eq!(fs::read_dir(&root)?.count(), 0);
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        fs::rename(&root, root.with_extension("owned"))?;
        std::os::unix::fs::symlink(&outside, &root)?;
        assert!(create_destination_stage(&root.join("Fixture.app")).is_err());
        assert_eq!(fs::read_dir(&outside)?.count(), 0);
        fs::remove_file(&root)?;
        fs::remove_dir(root.with_extension("owned"))?;
        fs::remove_dir(outside)?;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn destination_stage_preserves_conflict_and_cleans_only_owned_attempts() -> io::Result<()> {
        use std::os::unix::fs::DirBuilderExt;

        let root = scratch("destination-stage-publish");
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let destination = root.join("Fixture.app");
        fs::create_dir(&destination)?;
        fs::write(destination.join("payload"), b"original")?;
        let cache_attempt = root.join("cache-attempt");
        fs::create_dir(&cache_attempt)?;
        fs::write(cache_attempt.join("archive.tar"), b"retained")?;
        let stage = create_destination_stage(&destination)?;
        let candidate = stage.path.join("Fixture.app");
        fs::create_dir(&candidate)?;
        fs::write(candidate.join("payload"), b"new")?;
        let conflict = rename_exclusive(&candidate, &destination).unwrap_err();
        assert!(finish_destination_stage::<()>(&stage, &cache_attempt, Err(conflict)).is_err());
        assert!(!stage.path.exists());
        assert_eq!(fs::read(cache_attempt.join("archive.tar"))?, b"retained");
        assert_eq!(fs::read(destination.join("payload"))?, b"original");

        fs::remove_dir_all(&destination)?;
        let stage = create_destination_stage(&destination)?;
        let candidate = stage.path.join("Fixture.app");
        let archive_path = root.join("fixture.tar");
        let mut archive = tar::Builder::new(File::create(&archive_path)?);
        let mut directory = tar::Header::new_gnu();
        directory.set_path("Fixture.app")?;
        directory.set_entry_type(tar::EntryType::Directory);
        directory.set_size(0);
        directory.set_mode(0o755);
        directory.set_cksum();
        archive.append(&directory, io::empty())?;
        let mut file = tar::Header::new_gnu();
        file.set_path("Fixture.app/payload")?;
        file.set_size(3);
        file.set_mode(0o644);
        file.set_cksum();
        archive.append(&file, &b"new"[..])?;
        archive.finish()?;
        extract_archive(
            &archive_path,
            &stage.path,
            &[
                entry("Fixture.app", EntryKind::Directory),
                entry("Fixture.app/payload", EntryKind::File { size: 3 }),
            ],
            &mut || Ok(false),
        )?;
        rename_exclusive(&candidate, &destination)?;
        finish_destination_stage(&stage, &cache_attempt, Ok(()))?;
        assert!(!stage.path.exists());
        assert!(!cache_attempt.exists());
        assert_eq!(fs::read(destination.join("payload"))?, b"new");
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn destination_stage_post_publish_failure_preserves_destination() -> io::Result<()> {
        use std::os::unix::fs::DirBuilderExt;

        let root = scratch("destination-stage-post-publish");
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let destination = root.join("Fixture.app");
        let cache_attempt = root.join("cache-attempt");
        fs::create_dir(&cache_attempt)?;
        fs::write(cache_attempt.join("archive.tar"), b"retained")?;
        let stage = create_destination_stage(&destination)?;
        let candidate = stage.path.join("Fixture.app");
        fs::create_dir(&candidate)?;
        fs::write(candidate.join("payload"), b"published")?;
        rename_exclusive(&candidate, &destination)?;
        let error = failure("integrity", "post-publication verification failed");
        assert!(finish_destination_stage::<()>(&stage, &cache_attempt, Err(error)).is_err());
        assert!(!stage.path.exists());
        assert_eq!(fs::read(cache_attempt.join("archive.tar"))?, b"retained");
        assert_eq!(fs::read(destination.join("payload"))?, b"published");
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn destination_stage_cleanup_rejects_a_replaced_path() -> io::Result<()> {
        use std::os::unix::fs::DirBuilderExt;

        let root = scratch("destination-stage-replaced");
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let destination = root.join("Fixture.app");
        let cache_attempt = root.join("cache-attempt");
        fs::create_dir(&cache_attempt)?;
        let stage = create_destination_stage(&destination)?;
        let held = root.join("held-stage");
        fs::rename(&stage.path, &held)?;
        fs::DirBuilder::new().mode(0o700).create(&stage.path)?;
        fs::write(stage.path.join("preserve"), b"other")?;
        let error = finish_destination_stage::<()>(
            &stage,
            &cache_attempt,
            Err(failure("integrity", "test failure")),
        )
        .unwrap_err();
        assert!(error.to_string().contains("cleanup failed"));
        assert_eq!(fs::read(stage.path.join("preserve"))?, b"other");
        assert!(held.exists());
        assert!(cache_attempt.exists());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn destination_stage_retains_crash_leftovers_for_review() -> io::Result<()> {
        use std::os::unix::fs::DirBuilderExt;

        let root = scratch("destination-stage-leftovers");
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        for index in 0..4 {
            let leftover = root.join(format!(".rdx-component-stage-{index}"));
            fs::DirBuilder::new().mode(0o700).create(&leftover)?;
            fs::write(leftover.join("preserve"), b"unknown")?;
        }
        let error = create_destination_stage(&root.join("Fixture.app"))
            .err()
            .unwrap();
        assert!(error.to_string().contains("require review"));
        for index in 0..4 {
            assert_eq!(
                fs::read(root.join(format!(".rdx-component-stage-{index}/preserve")))?,
                b"unknown"
            );
        }
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn private_root_rejects_symlink_and_loose_mode_before_child_creation() -> io::Result<()> {
        let root = scratch("unsafe-private-root");
        let outside = scratch("unsafe-private-outside");
        fs::create_dir(&root)?;
        fs::create_dir(&outside)?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755))?;
        assert!(ensure_private_path(&root, &root.join("cache")).is_err());
        assert!(!root.join("cache").exists());
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        fs::rename(&root, root.with_extension("owned"))?;
        std::os::unix::fs::symlink(&outside, &root)?;
        assert!(ensure_private_path(&root, &root.join("cache")).is_err());
        assert!(!outside.join("cache").exists());
        fs::remove_file(&root)?;
        fs::remove_dir(root.with_extension("owned"))?;
        fs::remove_dir(outside)?;
        Ok(())
    }

    #[test]
    fn rejects_symlink_prefix_escape_cycle_dangling_and_file_ancestor() {
        let root = "App.app";
        let prefix_escape = vec![
            entry(root, EntryKind::Directory),
            entry(&format!("{root}/safe"), EntryKind::Directory),
            entry(
                &format!("{root}/safe/link"),
                EntryKind::Symlink {
                    target: "../../outside".into(),
                },
            ),
        ];
        assert!(validate_link_graph(&prefix_escape, root).is_err());

        let composed_prefix_escape = vec![
            entry(root, EntryKind::Directory),
            entry(&format!("{root}/dir"), EntryKind::Directory),
            entry(&format!("{root}/dir2"), EntryKind::Directory),
            entry(&format!("{root}/outside"), EntryKind::File { size: 0 }),
            entry(
                &format!("{root}/dir/link"),
                EntryKind::Symlink {
                    target: "../dir2".into(),
                },
            ),
            entry(
                &format!("{root}/escape"),
                EntryKind::Symlink {
                    target: "dir/link/../../outside".into(),
                },
            ),
        ];
        assert!(validate_link_graph(&composed_prefix_escape, root).is_err());

        let cycle = vec![
            entry(root, EntryKind::Directory),
            entry(
                &format!("{root}/a"),
                EntryKind::Symlink { target: "b".into() },
            ),
            entry(
                &format!("{root}/b"),
                EntryKind::Symlink { target: "a".into() },
            ),
        ];
        assert!(validate_link_graph(&cycle, root).is_err());

        let dangling = vec![
            entry(root, EntryKind::Directory),
            entry(
                &format!("{root}/a"),
                EntryKind::Symlink {
                    target: "missing".into(),
                },
            ),
        ];
        assert!(validate_link_graph(&dangling, root).is_err());

        let file_ancestor = vec![
            entry(root, EntryKind::Directory),
            entry(&format!("{root}/file"), EntryKind::File { size: 0 }),
            entry(
                &format!("{root}/link"),
                EntryKind::Symlink {
                    target: "file/child".into(),
                },
            ),
        ];
        assert!(validate_link_graph(&file_ancestor, root).is_err());
    }

    #[test]
    fn retained_directory_descriptor_prevents_path_substitution() -> io::Result<()> {
        let root = scratch("held-directory");
        let outside = scratch("held-directory-outside");
        fs::create_dir(&root)?;
        fs::create_dir(&outside)?;
        let root_fd = open_directory(&root)?;
        mkdir_at(&root_fd, "child", 0o700)?;
        let child_fd = open_directory_at(&root_fd, "child")?;
        fs::rename(root.join("child"), root.join("held"))?;
        std::os::unix::fs::symlink(&outside, root.join("child"))?;
        assert!(open_directory_beneath(&root_fd, "child").is_err());
        create_file_at(&child_fd, "payload", 0o600)?.sync_all()?;
        assert!(root.join("held/payload").is_file());
        assert!(!outside.join("payload").exists());
        fs::remove_dir_all(&root)?;
        fs::remove_dir_all(&outside)?;
        Ok(())
    }

    #[test]
    fn extracts_archive_with_more_directories_than_open_file_limit() -> io::Result<()> {
        let root = scratch("many-directories");
        let stage = root.join("stage");
        fs::create_dir(&root)?;
        fs::create_dir(&stage)?;
        let tar_path = root.join("app.tar");
        let mut builder = tar::Builder::new(File::create(&tar_path)?);
        for name in std::iter::once("App.app".to_owned())
            .chain((0..320).map(|index| format!("App.app/dir{index:03}")))
        {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Directory);
            header.set_mode(0o755);
            header.set_size(0);
            header.set_cksum();
            builder.append_data(&mut header, name, io::empty())?;
        }
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_mode(0o644);
        header.set_size(7);
        header.set_cksum();
        builder.append_data(&mut header, "App.app/dir319/payload", &b"fixture"[..])?;
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_mode(if cfg!(target_os = "linux") {
            0o777
        } else {
            0o755
        });
        header.set_size(0);
        header.set_link_name("dir319/payload")?;
        header.set_cksum();
        builder.append_data(&mut header, "App.app/link", io::empty())?;
        builder.finish()?;
        drop(builder);

        let mut pin = download_pin("https://example.invalid/app.tar.gz".into(), b"fixture");
        pin.app_name = "App.app".into();
        pin.max_entries = 323;
        pin.max_depth = 3;
        let plan = plan_archive(&tar_path, &pin, &mut || Ok(false))?;
        extract_archive(&tar_path, &stage, &plan, &mut || Ok(false))?;
        assert_eq!(fs::read(stage.join("App.app/dir319/payload"))?, b"fixture");
        assert_eq!(fs::read(stage.join("App.app/link"))?, b"fixture");
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn descriptor_create_preserves_existing_destination() -> io::Result<()> {
        let root = scratch("no-replace");
        fs::create_dir(&root)?;
        fs::write(root.join("payload"), b"original")?;
        let root_fd = open_directory(&root)?;
        assert!(create_file_at(&root_fd, "payload", 0o600).is_err());
        assert_eq!(fs::read(root.join("payload"))?, b"original");
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn rename_exclusive_preserves_both_occupied_directories() -> io::Result<()> {
        let root = scratch("rename-conflict");
        fs::create_dir(&root)?;
        let source = root.join("source");
        let destination = root.join("destination");
        fs::create_dir(&source)?;
        fs::create_dir(&destination)?;
        fs::write(source.join("payload"), b"new")?;
        fs::write(destination.join("payload"), b"original")?;
        assert!(rename_exclusive(&source, &destination).is_err());
        assert_eq!(fs::read(source.join("payload"))?, b"new");
        assert_eq!(fs::read(destination.join("payload"))?, b"original");
        fs::remove_dir_all(root)?;
        Ok(())
    }

    /// `rdx update` removes only what `ensure` would replace. With no pin there is nothing to
    /// judge by; with nothing installed there is nothing to do; and a copy where the pin goes
    /// that `ensure` would not replace (here a tree that is no component of this publisher's,
    /// as a locally built or another publisher's host is to a published pin) is left as it
    /// is: a removal asked of it changes nothing and never asks whether it runs.
    #[cfg(any(target_os = "macos", all(target_arch = "x86_64", target_env = "gnu")))]
    #[test]
    fn a_copy_that_ensure_would_not_replace_is_never_removed() -> io::Result<()> {
        use std::os::unix::fs::DirBuilderExt;
        let root = scratch("kept-copy");
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let mut catalog = Catalog {
            isolated_root: Some(root.clone()),
            private_root: root.join("private"),
            cache_root: root.join("private/cache"),
            attempt_root: root.join("private/attempts"),
            artifacts: Vec::new(),
            app_pin_error: None,
            existing_trust: ExistingTrust::ExactPin,
            fixture: true,
            loopback_source: true,
        };
        let no_pin = installed_copy(Component::Host, &catalog);
        catalog.artifacts.push(download_pin(
            "http://127.0.0.1:9/host.app.tar.gz".into(),
            b"fixture",
        ));
        let absent = installed_copy(Component::Host, &catalog);
        let other = destination(Component::Host, &catalog)?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&other)?;
        fs::write(other.join("preserve"), b"not this publisher's")?;
        let kept = installed_copy(Component::Host, &catalog);
        let mut asked = 0;
        let as_if_stale = StaleCopy {
            identity: CopyIdentity::of(&other)?,
            path: other.clone(),
        };
        let removal = remove_stale(Component::Host, &catalog, &as_if_stale, &mut |_| {
            asked += 1;
            Ok(false)
        });
        let preserved = fs::read(other.join("preserve"));
        let wrote = catalog.private_root.exists();
        fs::remove_dir_all(&root)?;
        assert_eq!(no_pin?, CopyState::NoPin);
        assert_eq!(absent?, CopyState::Absent);
        assert_eq!(kept?, CopyState::Kept);
        assert_eq!(removal?, Removal::Changed);
        assert_eq!(
            asked, 0,
            "a copy that is not removed was looked at for processes"
        );
        assert_eq!(preserved?, b"not this publisher's");
        assert!(
            !wrote,
            "a copy that is not removed made the install's private root"
        );
        Ok(())
    }

    /// The files of a Linux host tree of `version`: its manifest and its program, as the
    /// smallest header that reads as an x86_64 ELF program.
    #[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
    fn linux_host_files(version: &str) -> Vec<(String, Vec<u8>, u32)> {
        let manifest = serde_json::json!({
            "component": "host",
            "version": version,
            "channel": rdx_control::CHANNEL,
            "architecture": "x86_64",
            "control_protocol": Component::Host.control_protocol(),
            "session_protocol": rdx_control::SESSION_PROTOCOL,
            "media_abi": rdx_control::MEDIA_ABI,
        })
        .to_string()
        .into_bytes();
        let elf = |elf_type: u8| {
            let mut elf = vec![0u8; 64];
            elf[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
            elf[16] = elf_type;
            elf[18] = 62;
            elf[20] = 1;
            elf[52] = 64;
            elf
        };
        vec![
            ("resources/rdx-component.json".into(), manifest, 0o644),
            ("rdx-host".into(), elf(2), 0o755),
        ]
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
    fn write_linux_host(tree: &Path, version: &str) -> io::Result<()> {
        for directory in [tree.to_path_buf(), tree.join("resources")] {
            fs::create_dir_all(&directory)?;
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o755))?;
        }
        for (name, bytes, mode) in linux_host_files(version) {
            fs::write(tree.join(&name), bytes)?;
            fs::set_permissions(tree.join(&name), fs::Permissions::from_mode(mode))?;
        }
        Ok(())
    }

    /// An earlier component of this publisher's, which `ensure` would replace, is removed
    /// only once nothing runs from it, and the pinned one is left: the next install puts that
    /// where the earlier one stood.
    #[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
    #[test]
    fn an_earlier_component_is_removed_once_nothing_runs_from_it_and_a_current_one_stays(
    ) -> io::Result<()> {
        use std::os::unix::fs::DirBuilderExt;
        let root = scratch("stale-host");
        // The tree's digest names its root, so the pinned tree is made under the pin's name.
        let current_parent = scratch("stale-host-current");
        let current = current_parent.join(Component::Host.app_name()?);
        write_linux_host(&current, env!("CARGO_PKG_VERSION"))?;
        let mut pin = download_pin("http://127.0.0.1:9/host.app.tar.gz".into(), b"fixture");
        pin.tree_sha256 = tree_sha256(&current)?;
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let catalog = Catalog {
            isolated_root: Some(root.clone()),
            private_root: root.join("private"),
            cache_root: root.join("private/cache"),
            attempt_root: root.join("private/attempts"),
            artifacts: vec![pin],
            app_pin_error: None,
            existing_trust: ExistingTrust::ExactPin,
            fixture: true,
            loopback_source: true,
        };
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&catalog.private_root)?;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(root.join("components"))?;
        let installed = destination(Component::Host, &catalog)?;
        write_linux_host(&installed, "0.1.0")?;
        let earlier = installed_copy(Component::Host, &catalog)?;
        let CopyState::Stale(stale) = earlier else {
            panic!("an earlier host was judged {earlier:?}");
        };
        let running = remove_stale(Component::Host, &catalog, &stale, &mut |_| Ok(true));
        let kept_while_running = installed.is_dir();
        let idle = remove_stale(Component::Host, &catalog, &stale, &mut |_| Ok(false));
        let after = installed_copy(Component::Host, &catalog);
        let attempts = fs::read_dir(&catalog.attempt_root)?.count();
        write_linux_host(&installed, env!("CARGO_PKG_VERSION"))?;
        let pinned = installed_copy(Component::Host, &catalog);
        let current = StaleCopy {
            identity: CopyIdentity::of(&installed)?,
            path: installed.clone(),
        };
        let current_removal = remove_stale(Component::Host, &catalog, &current, &mut |_| Ok(false));
        let current_stays = installed.is_dir();
        fs::remove_dir_all(&root)?;
        fs::remove_dir_all(&current_parent)?;
        assert_eq!(stale.path, installed);
        assert_eq!(running?, Removal::InUse);
        assert!(kept_while_running, "a host in use was removed");
        assert_eq!(idle?, Removal::Removed);
        assert_eq!(after?, CopyState::Absent);
        assert_eq!(attempts, 0, "the removal left its copy behind");
        assert_eq!(pinned?, CopyState::Current);
        assert_eq!(current_removal?, Removal::Changed);
        assert!(current_stays, "the pinned host was removed");
        Ok(())
    }

    /// The machine number of this computer's architecture in an ELF header, and its word.
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    fn this_machine() -> (u16, &'static str, &'static str) {
        if cfg!(target_arch = "x86_64") {
            (62, "x86_64", "x86_64-unknown-linux-gnu")
        } else {
            (183, "aarch64", "aarch64-unknown-linux-gnu")
        }
    }

    /// The RDX app's tree as scripts/package_linux_app.py stages it, its program a header that
    /// reads as this computer's followed by `build`, which tells one build from another.
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    fn write_linux_app(tree: &Path, build: &[u8]) -> io::Result<()> {
        let (machine, architecture, _) = this_machine();
        fs::create_dir_all(tree)?;
        fs::set_permissions(tree, fs::Permissions::from_mode(0o755))?;
        let manifest = serde_json::json!({
            "component": "app", "version": env!("CARGO_PKG_VERSION"),
            "channel": rdx_control::CHANNEL, "architecture": architecture,
            "control_protocol": Component::App.control_protocol(),
            "owner_wire": rdx_control::client_owner::wire::PROTOCOL,
            "session_protocol": rdx_control::SESSION_PROTOCOL,
            "direct_version": crate::component::APP_DIRECT_VERSION,
        });
        let mut program = vec![0u8; 64];
        program[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        program[16..18].copy_from_slice(&3u16.to_le_bytes());
        program[18..20].copy_from_slice(&machine.to_le_bytes());
        program[20..24].copy_from_slice(&1u32.to_le_bytes());
        program[52..54].copy_from_slice(&64u16.to_le_bytes());
        program.extend_from_slice(build);
        for (name, bytes, mode) in [
            ("rdx-component.json", serde_json::to_vec(&manifest)?, 0o644),
            ("rdx-app-linux", program, 0o755),
        ] {
            fs::write(tree.join(name), bytes)?;
            fs::set_permissions(tree.join(name), fs::Permissions::from_mode(mode))?;
        }
        Ok(())
    }

    /// The tree at `tree` as a gzip tar archive under its own name, as the packager makes one:
    /// each folder before what it holds, in name order.
    fn archive_of(tree: &Path) -> io::Result<Vec<u8>> {
        fn append(
            builder: &mut tar::Builder<flate2::write::GzEncoder<Vec<u8>>>,
            path: &Path,
            name: &str,
        ) -> io::Result<()> {
            let metadata = fs::symlink_metadata(path)?;
            let mut header = tar::Header::new_ustar();
            header.set_mode(metadata.mode() & 0o777);
            if !metadata.is_dir() {
                let bytes = fs::read(path)?;
                header.set_entry_type(tar::EntryType::Regular);
                header.set_size(bytes.len() as u64);
                return builder.append_data(&mut header, name, bytes.as_slice());
            }
            header.set_entry_type(tar::EntryType::Directory);
            header.set_size(0);
            builder.append_data(&mut header, name, io::empty())?;
            let mut children = fs::read_dir(path)?
                .map(|entry| entry.map(|entry| entry.file_name()))
                .collect::<io::Result<Vec<_>>>()?;
            children.sort();
            for child in children {
                let child_name = format!("{name}/{}", child.to_str().unwrap());
                append(builder, &path.join(&child), &child_name)?;
            }
            Ok(())
        }
        let name = tree.file_name().unwrap().to_str().unwrap();
        let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut builder = tar::Builder::new(encoder);
        append(&mut builder, tree, name)?;
        builder.into_inner()?.finish()
    }

    /// A catalog in a private root of its own that pins the app archived in `archive`, whose
    /// tree is `tree`, with no source: the app is installed from the cache alone.
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    fn linux_app_catalog(root: &Path, tree: &Path, archive: &[u8]) -> io::Result<Catalog> {
        let (_, architecture, triple) = this_machine();
        let mut pin = download_pin(String::new(), archive);
        pin.component = Component::App;
        pin.rust_target = triple.into();
        pin.component_architecture = architecture.into();
        pin.control_protocol = Component::App.control_protocol();
        pin.media_abi = None;
        pin.owner_wire = Some(rdx_control::client_owner::wire::PROTOCOL);
        pin.direct_version = Some(crate::component::APP_DIRECT_VERSION);
        pin.app_name = Component::App.app_name()?.into();
        pin.tree_sha256 = tree_sha256(tree)?;
        pin.max_expanded_bytes = 64 * 1024;
        pin.max_file_bytes = 64 * 1024;
        Ok(Catalog {
            isolated_root: Some(root.to_owned()),
            private_root: root.to_owned(),
            cache_root: root.join("cache"),
            attempt_root: root.join("attempts"),
            artifacts: vec![pin],
            app_pin_error: None,
            existing_trust: ExistingTrust::ExactPin,
            fixture: true,
            loopback_source: false,
        })
    }

    /// Puts `archive` where `catalog` looks for its pinned archive, as the packager seeds it.
    fn seed(catalog: &Catalog, archive: &[u8]) -> io::Result<()> {
        let folder = catalog
            .cache_root
            .join(&catalog.artifacts[0].archive_sha256);
        ensure_private_path(&catalog.private_root, &folder)?;
        let path = folder.join("archive.app.tar.gz");
        fs::write(&path, archive)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
    }

    #[cfg(target_os = "linux")]
    fn lookup_kind(result: io::Result<()>) -> &'static str {
        use crate::component::AppLookupError;
        let Err(error) = result else {
            return "found";
        };
        match error
            .get_ref()
            .and_then(|cause| cause.downcast_ref::<AppLookupError>())
        {
            Some(AppLookupError::Absent(_)) => "absent",
            Some(AppLookupError::InvalidPin(_)) => "invalid pin",
            Some(AppLookupError::Mismatch(_)) => "mismatch",
            None => "refusal",
        }
    }

    /// A pin with no source installs the app from the cache alone, and only the archive the pin
    /// names: with none cached a join has nothing to install and makes nothing, so it is
    /// refused. The installed app is checked again at every lookup,
    /// and a changed program is no longer the pinned app.
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    #[test]
    fn a_linux_app_is_installed_only_from_its_cached_archive_and_checked_at_every_lookup(
    ) -> io::Result<()> {
        use std::os::unix::fs::DirBuilderExt;
        if rdx_control::CHANNEL != "development" {
            return Ok(());
        }
        let root = scratch("linux-app");
        let source = scratch("linux-app-source");
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let tree = source.join(Component::App.app_name()?);
        write_linux_app(&tree, b"first build")?;
        let archive = archive_of(&tree)?;
        let catalog = linux_app_catalog(&root, &tree, &archive)?;
        let uncached = ensure(Component::App, &catalog, &mut || Ok(false), &mut |_| ());
        let uncached = lookup_kind(uncached.map(|_| ()));
        let unavailable = lookup_kind(app_available(&catalog));
        let made_nothing = !destination(Component::App, &catalog)?.exists();
        seed(&catalog, b"not the pinned archive")?;
        let bad_available = lookup_kind(app_available(&catalog));
        let bad_cache = ensure(Component::App, &catalog, &mut || Ok(false), &mut |_| ());
        let bad_said = bad_cache.as_ref().err().map(ToString::to_string);
        let bad_cache = lookup_kind(bad_cache.map(|_| ()));
        let made_nothing = made_nothing && !destination(Component::App, &catalog)?.exists();
        seed(&catalog, &archive)?;
        let available = lookup_kind(app_available(&catalog));
        let installed = ensure(Component::App, &catalog, &mut || Ok(false), &mut |_| ());
        let found = lookup_kind(existing(Component::App, &catalog).map(|_| ()));
        let program = destination(Component::App, &catalog)?.join("rdx-app-linux");
        let mut changed = fs::read(&program)?;
        changed.extend_from_slice(b" and a change");
        fs::write(&program, changed)?;
        let tampered = lookup_kind(existing(Component::App, &catalog).map(|_| ()));
        fs::remove_dir_all(&root)?;
        fs::remove_dir_all(&source)?;
        assert_eq!(uncached, "absent");
        assert_eq!(unavailable, "absent");
        assert!(
            made_nothing,
            "an app with no usable archive made its destination"
        );
        assert_eq!((bad_available, bad_cache), ("mismatch", "mismatch"));
        assert!(
            bad_said
                .as_deref()
                .is_some_and(|said| said.starts_with("RDX app: ")),
            "{bad_said:?}"
        );
        assert_eq!(available, "found");
        let installed = installed?;
        assert_eq!(installed.outcome, EnsureOutcome::Installed);
        assert_eq!(installed.archive_source, ArchiveSource::Cached);
        assert_eq!(found, "found");
        assert_eq!(tampered, "mismatch");
        Ok(())
    }

    /// Every development build of the app has the workspace's version, so another build of it
    /// is an earlier one of this channel's: `rdx update` finds it stale once the pinned archive
    /// is cached, and a join replaces it with that one, as on macOS, keeping only the copy it
    /// replaced and the archives this CLI pins.
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    #[test]
    fn another_development_build_of_the_linux_app_is_stale_and_a_join_replaces_it() -> io::Result<()>
    {
        use std::os::unix::fs::DirBuilderExt;
        if rdx_control::CHANNEL != "development" {
            return Ok(());
        }
        let root = scratch("linux-app-rebuild");
        let source = scratch("linux-app-rebuild-source");
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let tree = source.join(Component::App.app_name()?);
        write_linux_app(&tree, b"current build")?;
        let archive = archive_of(&tree)?;
        let catalog = linux_app_catalog(&root, &tree, &archive)?;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(root.join("components"))?;
        let installed = destination(Component::App, &catalog)?;
        write_linux_app(&installed, b"earlier build")?;
        // With nothing to install in its place, the earlier build is kept.
        let uncached = installed_copy(Component::App, &catalog);
        seed(&catalog, &archive)?;
        let judged = installed_copy(Component::App, &catalog);
        // A copy an earlier install retained, and an archive this CLI no longer pins.
        let previous = root.join("previous");
        fs::DirBuilder::new().mode(0o700).create(&previous)?;
        let older = previous.join(format!("1-1-{}", Component::App.app_name()?));
        fs::DirBuilder::new().mode(0o700).create(&older)?;
        let unpinned = root.join("cache").join("3".repeat(64));
        fs::DirBuilder::new().mode(0o700).create(&unpinned)?;
        let replaced = ensure(Component::App, &catalog, &mut || Ok(false), &mut |_| ());
        let current = installed_copy(Component::App, &catalog);
        let retained = fs::read_dir(&previous)?.count();
        let kept = (older.exists(), unpinned.exists());
        let pinned_kept = root
            .join("cache")
            .join(&catalog.artifacts[0].archive_sha256)
            .exists();
        fs::remove_dir_all(&root)?;
        fs::remove_dir_all(&source)?;
        assert_eq!(uncached?, CopyState::Kept);
        assert!(
            matches!(judged?, CopyState::Stale(ref copy) if copy.path == installed),
            "another build was not judged stale"
        );
        assert_eq!(replaced?.outcome, EnsureOutcome::Installed);
        assert_eq!(current?, CopyState::Current);
        // Only the copy this install replaced is retained, and only the pinned archive.
        assert_eq!((retained, kept, pinned_kept), (1, (false, false), true));
        Ok(())
    }

    /// The Linux app of `build` installed from its archive in the cache, in a private root of
    /// its own, with the folder its tree was made in.
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    fn installed_linux_app(label: &str) -> io::Result<(Catalog, PathBuf, PathBuf)> {
        use std::os::unix::fs::DirBuilderExt;
        let root = scratch(label);
        let source = scratch(&format!("{label}-source"));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let tree = source.join(Component::App.app_name()?);
        write_linux_app(&tree, b"pinned build")?;
        let archive = archive_of(&tree)?;
        let catalog = linux_app_catalog(&root, &tree, &archive)?;
        seed(&catalog, &archive)?;
        ensure(Component::App, &catalog, &mut || Ok(false), &mut |_| ())?;
        Ok((catalog, root, source))
    }

    /// A repair puts a fresh copy of the pinned app in place of the installed one, the pinned
    /// build itself included, and keeps the copy it replaced as an install keeps one; a damaged
    /// copy is replaced the same way, and the app is the pinned one again.
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    #[test]
    fn a_repair_puts_a_fresh_copy_of_the_pinned_app_in_place_and_keeps_the_one_it_replaced(
    ) -> io::Result<()> {
        if rdx_control::CHANNEL != "development" {
            return Ok(());
        }
        let (catalog, root, source) = installed_linux_app("linux-repair")?;
        let app = destination(Component::App, &catalog)?;
        let before = CopyIdentity::of(&app)?;
        let over_pinned = repair_app(&catalog, None, &mut || Ok(false), &mut |_| ());
        let after = CopyIdentity::of(&app)?;
        let current = lookup_kind(existing(Component::App, &catalog).map(|_| ()));
        let previous = root.join("previous");
        let retained = fs::read_dir(&previous)?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<io::Result<Vec<_>>>()?;
        let program = app.join("rdx-app-linux");
        let pinned_program = fs::read(&program)?;
        let retained_programs = retained
            .iter()
            .map(|path| fs::read(path.join("rdx-app-linux")))
            .collect::<io::Result<Vec<_>>>()?;
        let mut changed = fs::read(&program)?;
        changed.extend_from_slice(b" and a change");
        fs::write(&program, changed)?;
        let damaged = lookup_kind(existing(Component::App, &catalog).map(|_| ()));
        let over_damaged = repair_app(&catalog, None, &mut || Ok(false), &mut |_| ());
        let repaired = lookup_kind(existing(Component::App, &catalog).map(|_| ()));
        let attempts = fs::read_dir(&catalog.attempt_root)?.count();
        fs::remove_dir_all(&root)?;
        fs::remove_dir_all(&source)?;
        let over_pinned = over_pinned?;
        assert_eq!(over_pinned.outcome, EnsureOutcome::Installed);
        assert_eq!(over_pinned.archive_source, ArchiveSource::Cached);
        assert_ne!(before, after, "the pinned copy was not replaced");
        assert_eq!(current, "found");
        assert_eq!(retained_programs, [pinned_program]);
        assert_eq!(damaged, "mismatch");
        assert_eq!(over_damaged?.outcome, EnsureOutcome::Installed);
        assert_eq!(repaired, "found");
        assert_eq!(attempts, 0, "a repair left its attempt behind");
        Ok(())
    }

    /// A repair replaces the app while the app that asked for it runs from it, and refuses,
    /// changing nothing, while any other process does.
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    #[test]
    fn a_repair_goes_on_under_the_app_that_asked_and_refuses_under_any_other() -> io::Result<()> {
        if rdx_control::CHANNEL != "development" {
            return Ok(());
        }
        let (catalog, root, source) = installed_linux_app("linux-repair-in-use")?;
        let app = destination(Component::App, &catalog)?;
        let program = app.join("helper");
        fs::copy("/bin/sh", &program)?;
        let mut asking = crate::start_waiting_shell(&program)?;
        let mut other = crate::start_waiting_shell(&program)?;
        let before = CopyIdentity::of(&app)?;
        let refused = repair_app(&catalog, Some(asking.id()), &mut || Ok(false), &mut |_| ());
        let unchanged = CopyIdentity::of(&app)? == before && program.is_file();
        other.kill()?;
        other.wait()?;
        let repaired = repair_app(&catalog, Some(asking.id()), &mut || Ok(false), &mut |_| ());
        let asking_runs = asking.try_wait()?.is_none();
        let found = lookup_kind(existing(Component::App, &catalog).map(|_| ()));
        asking.kill()?;
        asking.wait()?;
        fs::remove_dir_all(&root)?;
        fs::remove_dir_all(&source)?;
        let refusal = refused
            .err()
            .expect("a repair went on under another process");
        assert!(refusal.to_string().contains("is running"), "{refusal}");
        assert!(unchanged, "a refused repair changed the app");
        assert_eq!(repaired?.outcome, EnsureOutcome::Installed);
        assert!(asking_runs, "the app that asked did not go on running");
        assert_eq!(found, "found");
        Ok(())
    }

    /// A repair takes the app at its pinned place whose manifest is damaged (not JSON, gone, or
    /// not a file) for a damaged copy of its own and puts the pinned app in its place, as on
    /// macOS; one whose manifest says it is another channel's, or holds a field this build does
    /// not know (as a newer app's may), is not its to replace, and stays.
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    #[test]
    fn a_repair_replaces_an_app_whose_manifest_is_damaged_and_not_another_channels(
    ) -> io::Result<()> {
        if rdx_control::CHANNEL != "development" {
            return Ok(());
        }
        let (catalog, root, source) = installed_linux_app("linux-repair-manifest")?;
        let app = destination(Component::App, &catalog)?;
        let manifest = app.join("rdx-component.json");
        let repair = || repair_app(&catalog, None, &mut || Ok(false), &mut |_| ());
        let mut repaired = Vec::new();
        for damage in ["not JSON", "gone", "a folder"] {
            match damage {
                "not JSON" => fs::write(&manifest, b"{ not a manifest")?,
                "gone" => fs::remove_file(&manifest)?,
                _ => {
                    fs::remove_file(&manifest)?;
                    fs::create_dir(&manifest)?;
                }
            }
            let outcome = repair().map(|installed| installed.outcome);
            let found = lookup_kind(existing(Component::App, &catalog).map(|_| ()));
            repaired.push((damage, outcome.map_err(|error| error.to_string()), found));
        }
        let ours: serde_json::Value = serde_json::from_slice(&fs::read(&manifest)?)?;
        let mut other_channel = ours.clone();
        other_channel["channel"] = serde_json::json!("release");
        let mut unknown_field = ours;
        unknown_field["added_by_a_newer_build"] = serde_json::json!(1);
        let mut refused = Vec::new();
        for (case, refused_manifest) in [
            ("another channel's", other_channel),
            ("one with an unknown field", unknown_field),
        ] {
            fs::write(&manifest, serde_json::to_vec(&refused_manifest)?)?;
            let before = CopyIdentity::of(&app)?;
            let refusal = repair().err().map(|error| error.to_string());
            refused.push((case, refusal, CopyIdentity::of(&app)? == before));
        }
        fs::remove_dir_all(&root)?;
        fs::remove_dir_all(&source)?;
        for (damage, outcome, found) in repaired {
            assert_eq!(outcome, Ok(EnsureOutcome::Installed), "{damage}");
            assert_eq!(found, "found", "{damage}");
        }
        for (case, refusal, unchanged) in refused {
            let refusal = refusal.unwrap_or_else(|| panic!("{case} app was replaced"));
            assert!(
                refusal.contains("not this channel's RDX app"),
                "{case}: {refusal}"
            );
            assert!(unchanged, "a refused repair changed {case} app");
        }
        Ok(())
    }

    /// The folder the Linux `rdx` bundled with the app runs from is its app only with this
    /// build's manifest, its program, and a folder nobody else can change; an update's new
    /// folder needs only the version the manifest names.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_linux_bundled_app_is_its_folder_only_when_it_is_this_builds() -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let root = scratch("linux-bundled");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root)?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755))?;
        let program = root.join(crate::component::LINUX_APP_EXECUTABLE);
        fs::copy("/bin/sleep", &program)?;
        let interface = rdx_control::interface::program_in_app(&root).unwrap();
        let manifest = |version: &str| {
            let architecture = if cfg!(target_arch = "aarch64") {
                "aarch64"
            } else {
                "x86_64"
            };
            serde_json::json!({
                "component": "app",
                "version": version,
                "channel": rdx_control::CHANNEL,
                "architecture": architecture,
                "control_protocol": Component::App.control_protocol(),
                "owner_wire": rdx_control::client_owner::wire::PROTOCOL,
                "session_protocol": rdx_control::SESSION_PROTOCOL,
                "direct_version": crate::component::APP_DIRECT_VERSION,
            })
            .to_string()
        };
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755))?;
        let manifest_path = root.join("rdx-component.json");
        let write = |version: &str| {
            fs::write(&manifest_path, manifest(version))?;
            fs::set_permissions(&manifest_path, fs::Permissions::from_mode(0o644))
        };
        write(env!("CARGO_PKG_VERSION"))?;
        let ours = linux::verify_bundled_app(&root);
        let new_without_interface = linux::verify_new_app(&root, env!("CARGO_PKG_VERSION"));
        // The interface the tree carries must be an ELF program of this architecture too.
        fs::write(&interface, "#!/bin/sh\n")?;
        fs::set_permissions(&interface, fs::Permissions::from_mode(0o755))?;
        let new_with_a_script = linux::verify_new_app(&root, env!("CARGO_PKG_VERSION"));
        fs::remove_file(&interface)?;
        fs::copy("/bin/sleep", &interface)?;
        fs::set_permissions(&interface, fs::Permissions::from_mode(0o755))?;
        let new_with_interface = linux::verify_new_app(&root, env!("CARGO_PKG_VERSION"));
        let new_of_another = linux::verify_new_app(&root, "9.9.9");
        fs::set_permissions(&root, fs::Permissions::from_mode(0o777))?;
        let open_folder = linux::verify_bundled_app(&root);
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755))?;
        write("9.9.9")?;
        let another = linux::verify_bundled_app(&root);
        fs::remove_file(&program)?;
        write(env!("CARGO_PKG_VERSION"))?;
        let no_program = linux::verify_bundled_app(&root);
        fs::remove_dir_all(&root)?;
        ours?;
        assert!(
            new_without_interface.is_err(),
            "an app without an interface was taken"
        );
        assert!(new_of_another.is_err());
        assert!(
            new_with_a_script.is_err(),
            "an interface that is not an ELF program was taken"
        );
        new_with_interface?;
        assert!(open_folder.is_err());
        assert!(another.is_err());
        assert!(no_program.is_err());
        Ok(())
    }

    /// A Linux app that runs is never replaced under it, as on macOS: a join that would install
    /// over it says so instead.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_linux_app_something_runs_from_is_not_replaced() -> io::Result<()> {
        let root = scratch("linux-app-in-use");
        let tree = root.join(Component::App.app_name()?);
        fs::create_dir_all(&tree)?;
        let program = tree.join(crate::component::LINUX_APP_EXECUTABLE);
        fs::copy("/bin/sh", &program)?;
        let idle = require_not_in_use(Component::App, &tree, None);
        let mut running = crate::start_waiting_shell(&program)?;
        let refused = require_not_in_use(Component::App, &tree, None);
        // The app that asked for a repair alone is not looked at; another still refuses.
        let spared = require_not_in_use(Component::App, &tree, Some(running.id()));
        let mut other = crate::start_waiting_shell(&program)?;
        let refused_beside_spared = require_not_in_use(Component::App, &tree, Some(running.id()));
        for process in [&mut running, &mut other] {
            process.kill()?;
            process.wait()?;
        }
        let ended = require_not_in_use(Component::App, &tree, None);
        fs::remove_dir_all(&root)?;
        idle?;
        let in_use = format!(
            "destination_conflict: {} is running: quit it before updating it",
            Component::App.app_name()?
        );
        assert_eq!(refused.unwrap_err().to_string(), in_use);
        spared?;
        assert_eq!(refused_beside_spared.unwrap_err().to_string(), in_use);
        ended
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_empty_catalog_rejects_missing_and_occupied_destinations_without_writes(
    ) -> io::Result<()> {
        let root = scratch("empty-catalog");
        fs::create_dir(&root)?;
        let catalog = Catalog {
            isolated_root: Some(root.clone()),
            private_root: root.clone(),
            cache_root: root.join("cache"),
            attempt_root: root.join("attempts"),
            artifacts: Vec::new(),
            app_pin_error: None,
            existing_trust: ExistingTrust::ExactPin,
            fixture: false,
            loopback_source: false,
        };
        let error = ensure(Component::Host, &catalog, &mut || Ok(false), &mut |_| ())
            .err()
            .unwrap();
        assert!(error.to_string().starts_with("unavailable:"));
        assert_eq!(fs::read_dir(&root)?.count(), 0);
        let occupied = root.join("components").join(Component::Host.app_name()?);
        fs::create_dir_all(&occupied)?;
        fs::write(occupied.join("preserve"), b"untrusted")?;
        let error = ensure(Component::Host, &catalog, &mut || Ok(false), &mut |_| ())
            .err()
            .unwrap();
        assert!(error.to_string().starts_with("unavailable:"));
        assert_eq!(fs::read(occupied.join("preserve"))?, b"untrusted");
        assert_eq!(fs::read_dir(&root)?.count(), 1);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_tree_accepts_symlink_777_and_rejects_unsafe_modes_and_links() -> io::Result<()> {
        let root = scratch("linux-tree-modes");
        fs::create_dir(&root)?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755))?;
        let payload = root.join("payload");
        fs::write(&payload, b"fixture")?;
        fs::set_permissions(&payload, fs::Permissions::from_mode(0o644))?;
        std::os::unix::fs::symlink("payload", root.join("link"))?;
        assert_eq!(
            fs::symlink_metadata(root.join("link"))?.mode() & 0o7777,
            0o777
        );
        assert!(tree_sha256(&root).is_ok());
        assert!(safe_mode(0o777, true));
        assert!(!safe_mode(0o755, true));
        for mode in [0o664, 0o6755, 0o1755] {
            fs::set_permissions(&payload, fs::Permissions::from_mode(mode))?;
            assert!(tree_sha256(&root).is_err(), "unsafe mode {mode:o} accepted");
        }
        fs::set_permissions(&payload, fs::Permissions::from_mode(0o644))?;
        fs::hard_link(&payload, root.join("hardlink"))?;
        assert!(tree_sha256(&root).is_err());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn the_bundled_archive_is_copied_only_when_it_is_the_pinned_one() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("rdx-bundled-copy-{}", rdx_control::nonce()?));
        fs::create_dir_all(&root)?;
        let pin = download_pin(String::new(), b"pinned archive");
        let attempt = |name: &str, bytes: Option<&[u8]>| -> io::Result<io::Result<Vec<u8>>> {
            let source = root.join(format!("{name}.tar.gz"));
            if let Some(bytes) = bytes {
                fs::write(&source, bytes)?;
            }
            let destination = root.join(format!("{name}.part"));
            Ok(copy_pinned(&source, &pin, &destination, &mut || Ok(false))
                .and_then(|()| fs::read(&destination)))
        };
        assert_eq!(
            attempt("exact", Some(b"pinned archive"))?.ok().as_deref(),
            Some(&b"pinned archive"[..])
        );
        for (name, bytes) in [
            ("missing", None),
            ("changed", Some(&b"pinned archivE"[..])),
            ("short", Some(&b"pinned"[..])),
            ("long", Some(&b"pinned archive and more"[..])),
        ] {
            let error = attempt(name, bytes)?.expect_err(name);
            assert!(
                error.to_string().starts_with("integrity: "),
                "{name}: {error}"
            );
        }
        let link = root.join("link.tar.gz");
        std::os::unix::fs::symlink(root.join("exact.tar.gz"), &link)?;
        assert!(copy_pinned(&link, &pin, &root.join("link.part"), &mut || Ok(false)).is_err());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    fn download_pin(url: String, payload: &[u8]) -> ArtifactPin {
        ArtifactPin {
            component: Component::Host,
            version: env!("CARGO_PKG_VERSION").into(),
            rust_target: if cfg!(target_os = "linux") {
                "x86_64-unknown-linux-gnu"
            } else if cfg!(target_arch = "x86_64") {
                "x86_64-apple-darwin"
            } else {
                "aarch64-apple-darwin"
            }
            .into(),
            component_architecture: std::env::consts::ARCH.into(),
            control_protocol: Component::Host.control_protocol(),
            session_protocol: rdx_control::SESSION_PROTOCOL,
            media_abi: Some(rdx_control::MEDIA_ABI),
            owner_wire: None,
            direct_version: None,
            app_name: Component::Host.app_name().unwrap().into(),
            url,
            compressed_bytes: payload.len() as u64,
            archive_sha256: format!("{:x}", Sha256::digest(payload)),
            tree_sha256: "0".repeat(64),
            max_expanded_bytes: 1024,
            max_entries: 8,
            max_file_bytes: 1024,
            max_path_bytes: 128,
            max_depth: 8,
            #[cfg(target_os = "macos")]
            codesign_requirement: "=anchor apple generic".into(),
            #[cfg(target_os = "macos")]
            team_identifier: "SYNTHETICTEAM".into(),
        }
    }

    fn replaceable(installed: &ComponentProfile, pin: &ArtifactPin) -> bool {
        component_version::replaceable(installed, &pin_profile(pin))
    }

    fn profile(version: &str, control: u8, session: u8, media: u8) -> ComponentProfile {
        ComponentProfile {
            version: version.into(),
            control_protocol: control,
            session_protocol: session,
            media_abi: Some(media),
            owner_wire: None,
            direct_version: None,
        }
    }

    #[test]
    fn a_development_build_also_replaces_one_of_its_own_versions() {
        let pin = download_pin("https://example.invalid/host.app.tar.gz".into(), b"x");
        let (version, control, session, media) = (
            pin.version.clone(),
            pin.control_protocol,
            pin.session_protocol,
            pin.media_abi.unwrap(),
        );
        let same = profile(&version, control, session, media);
        assert!(!replaceable_on("release", &same, &pin));
        // A development host of the same version is a rebuild on macOS and on Linux, whose
        // published development hosts carry the workspace's version.
        assert_eq!(
            replaceable_on("development", &same, &pin),
            cfg!(any(target_os = "macos", target_os = "linux"))
        );
        assert!(replaceable_on(
            "release",
            &profile(&version, control, session, media - 1),
            &pin
        ));
        for newer in [
            profile("99.0.0", control, session, media),
            profile(&version, control, session, media + 1),
            profile(&version, control + 1, session, media),
        ] {
            assert!(!replaceable_on("development", &newer, &pin));
        }

        let app_pin = ArtifactPin {
            component: Component::App,
            media_abi: None,
            owner_wire: Some(3),
            direct_version: Some(2),
            ..pin
        };
        let app = |owner_wire, direct_version| ComponentProfile {
            version: version.clone(),
            control_protocol: control,
            session_protocol: session,
            media_abi: None,
            owner_wire: Some(owner_wire),
            direct_version: Some(direct_version),
        };
        assert!(replaceable_on("release", &app(3, 1), &app_pin));
        assert!(replaceable_on("release", &app(2, 2), &app_pin));
        // Every development build of the app has the workspace's version, on Linux as on macOS.
        assert!(replaceable_on("development", &app(3, 2), &app_pin));
        assert!(!replaceable_on("development", &app(4, 2), &app_pin));
        assert!(!replaceable_on("development", &app(3, 3), &app_pin));
        // A profile of another kind of component is never this pin's to replace.
        for channel in ["development", "release"] {
            assert!(!replaceable_on(channel, &same, &app_pin));
            assert!(!replaceable_on(
                channel,
                &ComponentProfile {
                    media_abi: Some(media),
                    ..app(3, 1)
                },
                &app_pin
            ));
        }
    }

    #[test]
    fn only_strictly_older_owned_components_are_replaceable() {
        let pin = download_pin("https://example.invalid/host.app.tar.gz".into(), b"x");
        let (control, session, media) = (
            pin.control_protocol,
            pin.session_protocol,
            pin.media_abi.unwrap(),
        );
        let version = pin.version.clone();
        assert!(replaceable(
            &profile(&version, control, session, media - 1),
            &pin
        ));
        assert!(replaceable(
            &profile(&version, control, session - 1, media),
            &pin
        ));
        assert!(replaceable(
            &profile(&version, control - 1, session, media),
            &pin
        ));
        assert!(replaceable(
            &profile("0.0.1", control, session, media),
            &pin
        ));
        assert!(replaceable(
            &profile("0.0.9", control - 1, session - 1, media - 1),
            &pin
        ));
        for rejected in [
            profile(&version, control, session, media),
            profile(&version, control, session, media + 1),
            profile(&version, control + 1, session - 1, media),
            profile("0.0.1", control, session, media + 1),
            profile("99.0.0", control, session, media - 1),
            profile("0.1", control, session, media - 1),
            profile("0.1.0-", control, session, media - 1),
            profile("0.1.0-01", control, session, media - 1),
            profile("0.1.0-beta..1", control, session, media - 1),
            profile("0.1.0+build", control, session, media - 1),
            profile("01.0.0", control, session, media - 1),
            profile("", control, session, media - 1),
        ] {
            assert!(!replaceable(&rejected, &pin), "{}", rejected.version);
        }
    }

    fn pin_at(version: &str) -> ArtifactPin {
        ArtifactPin {
            version: version.into(),
            ..download_pin("https://example.invalid/host.app.tar.gz".into(), b"x")
        }
    }

    #[test]
    fn prerelease_pin_replaces_the_previous_release_and_older_prereleases_only() {
        let pin = pin_at("0.2.0-rc.1");
        let (control, session, media) = (
            pin.control_protocol,
            pin.session_protocol,
            pin.media_abi.unwrap(),
        );
        for older in [
            "0.1.0",
            "0.1.9",
            "0.2.0-beta.7",
            "0.2.0-rc",
            "0.2.0-alpha",
            "0.2.0-1",
        ] {
            assert!(
                replaceable(&profile(older, control, session, media), &pin),
                "{older}"
            );
        }
        for rejected in [
            "0.2.0-rc.1",
            "0.2.0-rc.2",
            "0.2.0-rc.10",
            "0.2.0",
            "0.2.1",
            "0.3.0-alpha",
        ] {
            assert!(
                !replaceable(&profile(rejected, control, session, media), &pin),
                "{rejected}"
            );
        }
        assert!(replaceable(
            &profile("0.2.0-rc.1", control, session, media - 1),
            &pin
        ));
    }

    #[test]
    fn release_replaces_its_own_prereleases_and_release_candidates_order_numerically() {
        let release = pin_at("0.2.0");
        let (control, session, media) = (
            release.control_protocol,
            release.session_protocol,
            release.media_abi.unwrap(),
        );
        assert!(replaceable(
            &profile("0.2.0-rc.1", control, session, media),
            &release
        ));
        assert!(!replaceable(
            &profile("0.2.0", control, session, media),
            &release
        ));
        let candidate = pin_at("0.2.0-rc.10");
        assert!(replaceable(
            &profile("0.2.0-rc.9", control, session, media),
            &candidate
        ));
        assert!(replaceable(
            &profile("0.2.0-rc.2", control, session, media),
            &candidate
        ));
    }

    #[test]
    fn the_current_workspace_version_is_a_valid_pin_version_and_replaces_a_stable_predecessor() {
        let current = env!("CARGO_PKG_VERSION");
        assert!(
            component_version::release_version(current).is_some(),
            "{current}"
        );
        let pin = pin_at(current);
        let (control, session, media) = (
            pin.control_protocol,
            pin.session_protocol,
            pin.media_abi.unwrap(),
        );
        assert!(replaceable(
            &profile("0.0.9", control, session, media),
            &pin
        ));
        assert!(!replaceable(
            &profile(current, control, session, media),
            &pin
        ));
    }

    #[test]
    fn exchange_swaps_occupied_directories_and_requires_both() -> io::Result<()> {
        let root = scratch("exchange");
        fs::create_dir(&root)?;
        let candidate = root.join("candidate");
        let destination = root.join("destination");
        fs::create_dir(&candidate)?;
        fs::write(candidate.join("payload"), b"new")?;
        assert!(exchange(&candidate, &destination).is_err());
        assert_eq!(fs::read(candidate.join("payload"))?, b"new");
        fs::create_dir(&destination)?;
        fs::write(destination.join("payload"), b"old")?;
        exchange(&candidate, &destination)?;
        assert_eq!(fs::read(destination.join("payload"))?, b"new");
        assert_eq!(fs::read(candidate.join("payload"))?, b"old");
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn replaced_component_is_retained_in_the_private_root() -> io::Result<()> {
        use std::os::unix::fs::DirBuilderExt;

        let root = scratch("retain-previous");
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let catalog = Catalog {
            isolated_root: Some(root.clone()),
            private_root: root.join("private"),
            cache_root: root.join("private/cache"),
            attempt_root: root.join("private/attempts"),
            artifacts: Vec::new(),
            app_pin_error: None,
            existing_trust: ExistingTrust::ExactPin,
            fixture: true,
            loopback_source: true,
        };
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&catalog.private_root)?;
        let previous = root.join("Fixture.app");
        fs::create_dir(&previous)?;
        fs::write(previous.join("payload"), b"old")?;
        let retained = retain_previous(&previous, &catalog, "Fixture.app")?;
        assert!(!previous.exists());
        assert_eq!(
            retained.parent(),
            Some(catalog.private_root.join("previous").as_path())
        );
        assert_eq!(fs::read(retained.join("payload"))?, b"old");
        assert_eq!(
            fs::symlink_metadata(catalog.private_root.join("previous"))?.mode() & 0o777,
            0o700
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn failed_attempt_is_removed_and_its_error_preserved() -> io::Result<()> {
        let root = scratch("failed-attempt");
        fs::create_dir(&root)?;
        let attempt = create_attempt(&root)?;
        fs::write(attempt.join("download.part"), b"partial")?;
        let error = discard_failed_attempt::<()>(&attempt, Err(failure("transport", "stalled")))
            .unwrap_err();
        assert!(error.to_string().starts_with("transport:"));
        assert!(!attempt.exists());
        let kept = create_attempt(&root)?;
        discard_failed_attempt(&kept, Ok(()))?;
        assert!(kept.exists());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn attempts_left_by_exited_processes_no_longer_block_installs() -> io::Result<()> {
        let root = scratch("stale-attempts");
        fs::create_dir(&root)?;
        let mut exited = std::process::Command::new("/usr/bin/true").spawn()?;
        let dead = exited.id();
        exited.wait()?;
        for sequence in 0..4 {
            fs::create_dir(root.join(format!("attempt-{dead}-1-{sequence}")))?;
        }
        let fresh = create_attempt(&root)?;
        assert_eq!(fs::read_dir(&root)?.count(), 1);
        assert!(fresh.exists());
        fs::remove_dir(&fresh)?;

        let live = std::process::id();
        let outside = scratch("stale-attempts-outside");
        fs::create_dir(&outside)?;
        fs::write(outside.join("preserve"), b"keep")?;
        fs::create_dir(root.join(format!("attempt-{live}-1-0")))?;
        fs::create_dir(root.join("unrecognized"))?;
        fs::write(root.join(format!("attempt-{dead}-1-9")), b"file")?;
        std::os::unix::fs::symlink(&outside, root.join(format!("attempt-{dead}-1-8")))?;
        let error = create_attempt(&root).err().unwrap();
        assert!(error.to_string().contains("require review"));
        assert_eq!(fs::read_dir(&root)?.count(), 4);
        assert_eq!(fs::read(outside.join("preserve"))?, b"keep");
        fs::remove_dir_all(root)?;
        fs::remove_dir_all(outside)?;
        Ok(())
    }

    /// Linux components exist for x86_64 glibc alone. Any other Linux refuses every pin as
    /// unavailable before it looks at one, so there is no pin to check there.
    #[cfg(any(
        not(target_os = "linux"),
        all(target_arch = "x86_64", target_env = "gnu")
    ))]
    #[test]
    fn catalog_protocol_is_selected_by_component_role() {
        let catalog = Catalog {
            isolated_root: None,
            private_root: PathBuf::new(),
            cache_root: PathBuf::new(),
            attempt_root: PathBuf::new(),
            artifacts: Vec::new(),
            app_pin_error: None,
            existing_trust: ExistingTrust::ExactPin,
            fixture: false,
            loopback_source: false,
        };
        // The app is one only where this computer and channel have it.
        let roles = [(Component::Host, 4), (Component::App, 5)];
        let roles = roles
            .into_iter()
            .filter(|(role, _)| role.app_name().is_ok());
        for (component, protocol) in roles {
            let mut pin = download_pin(
                "https://example.invalid/component.tar.gz".into(),
                b"fixture",
            );
            pin.component = component;
            pin.app_name = component.app_name().unwrap().into();
            pin.control_protocol = protocol;
            if component == Component::App {
                pin.media_abi = None;
                pin.owner_wire = Some(rdx_control::client_owner::wire::PROTOCOL);
                pin.direct_version = Some(crate::component::APP_DIRECT_VERSION);
                #[cfg(target_os = "linux")]
                {
                    pin.rust_target = this_machine().2.into();
                    pin.component_architecture = this_machine().1.into();
                }
            }
            assert!(verify_pin(&pin, &catalog).is_ok());
            for unsupported in (2..=5).filter(|candidate| *candidate != protocol) {
                pin.control_protocol = unsupported;
                assert!(verify_pin(&pin, &catalog).is_err());
            }
        }
    }

    /// Only where Linux components exist: see `catalog_protocol_is_selected_by_component_role`.
    #[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
    #[test]
    fn existing_lookup_rejects_missing_unpinned_and_invalid_without_acquisition() -> io::Result<()>
    {
        let root = scratch("existing-only");
        fs::create_dir(&root)?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let mut catalog = Catalog {
            isolated_root: Some(root.clone()),
            private_root: root.clone(),
            cache_root: root.join("cache"),
            attempt_root: root.join("attempts"),
            artifacts: vec![download_pin(
                format!("http://{}/host.app.tar.gz", listener.local_addr()?),
                b"fixture",
            )],
            app_pin_error: None,
            existing_trust: ExistingTrust::ExactPin,
            fixture: true,
            loopback_source: true,
        };
        assert_eq!(
            existing(Component::Host, &catalog).err().unwrap().kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(fs::read_dir(&root)?.count(), 0);
        let installed = destination(Component::Host, &catalog)?;
        fs::create_dir_all(&installed)?;
        let payload = installed.join("retained-invalid-component");
        fs::write(&payload, b"unchanged")?;
        assert!(existing(Component::Host, &catalog)
            .err()
            .unwrap()
            .to_string()
            .starts_with("destination_conflict:"));
        catalog.artifacts[0].control_protocol = 0;
        assert!(existing(Component::Host, &catalog)
            .err()
            .unwrap()
            .to_string()
            .starts_with("integrity:"));
        catalog.artifacts.clear();
        assert!(existing(Component::Host, &catalog)
            .err()
            .unwrap()
            .to_string()
            .starts_with("unavailable:"));
        assert_eq!(fs::read(&payload)?, b"unchanged");
        assert!(!catalog.cache_root.exists());
        assert!(!catalog.attempt_root.exists());
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn download_allows_healthy_body_longer_than_two_seconds() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        let payload = b"slow";
        let server = thread::spawn(move || -> io::Result<()> {
            let (mut stream, _) = listener.accept()?;
            let mut request = [0u8; 1024];
            let _ = stream.read(&mut request)?;
            stream.write_all(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            )?;
            for byte in payload {
                stream.write_all(b"1\r\n")?;
                stream.write_all(&[*byte])?;
                stream.write_all(b"\r\n")?;
                stream.flush()?;
                thread::sleep(Duration::from_millis(700));
            }
            stream.write_all(b"0\r\n\r\n")
        });
        let destination = scratch("slow-download");
        let pin = download_pin(format!("http://{address}/host.app.tar.gz"), payload);
        download(&pin, &destination, true, &mut || Ok(false))?;
        assert_eq!(fs::read(&destination)?, payload);
        fs::remove_file(destination)?;
        server.join().unwrap()?;
        Ok(())
    }

    #[test]
    fn download_cancels_while_body_is_stalled() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        let server = thread::spawn(move || -> io::Result<()> {
            let (mut stream, _) = listener.accept()?;
            let mut request = [0u8; 1024];
            let _ = stream.read(&mut request)?;
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\nConnection: close\r\n\r\n")?;
            thread::sleep(Duration::from_secs(2));
            Ok(())
        });
        let destination = scratch("cancel-download");
        let pin = download_pin(format!("http://{address}/host.app.tar.gz"), b"x");
        let mut polls = 0;
        let error = download(&pin, &destination, true, &mut || {
            polls += 1;
            Ok(polls >= 2)
        })
        .unwrap_err();
        assert!(error.to_string().starts_with("cancelled:"));
        fs::remove_file(destination)?;
        server.join().unwrap()?;
        Ok(())
    }

    #[test]
    fn raw_tar_rejects_extensions_special_entries_and_bad_framing() -> io::Result<()> {
        for (label, kind) in [("pax", b'x'), ("gnu", b'L'), ("device", b'3')] {
            let path = scratch(label);
            let mut bytes = vec![0u8; 1536];
            bytes[156] = kind;
            fs::write(&path, bytes)?;
            assert!(validate_raw_tar(&path, 1, &mut || Ok(false)).is_err());
            fs::remove_file(path)?;
        }
        let malformed = scratch("bad-framing");
        fs::write(&malformed, vec![0u8; 513])?;
        assert!(validate_raw_tar(&malformed, 1, &mut || Ok(false)).is_err());
        fs::remove_file(malformed)?;

        let missing_terminator = scratch("missing-terminator");
        let mut bytes = vec![0u8; 1024];
        bytes[156] = b'0';
        fs::write(&missing_terminator, bytes)?;
        assert!(validate_raw_tar(&missing_terminator, 1, &mut || Ok(false)).is_err());
        fs::remove_file(missing_terminator)?;
        Ok(())
    }
}
