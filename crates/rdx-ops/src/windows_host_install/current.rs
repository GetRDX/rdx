//! The one fixed directory per channel that interactive hosting runs the host from:
//! `components\rdx-host-<channel>-win32-x64` beside the content-addressed packages.
//!
//! Windows Defender Firewall rules name one program path, so a host that moved with every update
//! would need its rules (and an administrator's approval) again after each one. The fixed
//! directory keeps the path while its contents follow the compiled pin: before every launch it
//! is verified exactly as a content-addressed package is, and when it does not match it is
//! refreshed from the verified package. Nothing is written in place: a new copy is staged and
//! verified beside it, the old directory is renamed away within the protected root, and the
//! stage is renamed into place. A directory still in use is never replaced. Nothing here prints:
//! the caller owns the terminal.

use super::{
    checked, create_private_dir, create_private_file, ensure_catalog, id, mark_for_deletion,
    metadata, names, open, protected_acl, remove_created_stage, rename_into, Catalog, Root,
    VerifiedHost,
};
use std::{
    fs::File,
    io::{self, Seek, SeekFrom},
    path::{Path, PathBuf},
    ptr::null,
    thread,
    time::Duration,
};
use windows_sys::Win32::Storage::FileSystem::OPEN_EXISTING;

const HOST: &str = "rdx-host.exe";
const STAGE_PREFIX: &str = ".host-stage-";
const RETIRED_PREFIX: &str = ".host-retired-";
/// How long a retire waits for a short-lived handle (an antivirus scan, an indexer) to close.
const RETIRE_ATTEMPTS: u32 = 20;
const RETIRE_PAUSE: Duration = Duration::from_millis(100);
const IN_USE: &str =
    "The RDX host directory is in use, so this version cannot replace it. No host state changed.";

/// The fixed host program under `components`, in the form a verified launch reports it: the
/// existing root is canonicalized (extended-length prefix, names as stored on disk), so the
/// firewall rule named before a launch names the program that launch runs.
fn fixed_host(components: &Path, channel: &str) -> io::Result<PathBuf> {
    let root = std::fs::canonicalize(components).unwrap_or_else(|_| components.to_path_buf());
    Ok(root.join(names(channel)?).join(HOST))
}

/// The host program interactive hosting runs: the path `ensure` verifies and launches.
pub(crate) fn host_path() -> io::Result<PathBuf> {
    let catalog = super::catalog()?;
    fixed_host(&Root::installed_path(&catalog.channel)?, &catalog.channel)
}

/// Verifies the fixed directory against the compiled pin and holds it through launch, after
/// refreshing it from the verified content-addressed package when it does not match.
pub(super) fn ensure(
    catalog: &Catalog,
    check: &mut impl FnMut() -> io::Result<()>,
) -> io::Result<VerifiedHost> {
    let components = Root::installed_path(&catalog.channel)?;
    let host = ensure_at(&components, catalog, || ensure_catalog(catalog, check))?;
    check()?;
    Ok(host)
}

fn ensure_at(
    components: &Path,
    catalog: &Catalog,
    source: impl FnOnce() -> io::Result<VerifiedHost>,
) -> io::Result<VerifiedHost> {
    if let Some(host) = matching(components, catalog)? {
        return Ok(host);
    }
    let source = source()?;
    let root = Root::open(components, true)?;
    let host = refresh(&root, catalog, &source)?;
    drop(source);
    sweep(&root);
    Ok(host)
}

/// The fixed directory when it verifies against `catalog`; `None` when it is absent or differs.
fn matching(components: &Path, catalog: &Catalog) -> io::Result<Option<VerifiedHost>> {
    Ok(inspected(components, catalog)?.and_then(Result::ok))
}

/// The fixed directory checked against `catalog`: `None` when it is absent, else what
/// verifying it came to, so that a directory that is there and fails is told from one that
/// is not there.
pub(super) fn inspected(
    components: &Path,
    catalog: &Catalog,
) -> io::Result<Option<io::Result<VerifiedHost>>> {
    if !exists(components)? {
        return Ok(None);
    }
    let root = Root::open(components, false)?;
    let fixed = root.path().join(names(&catalog.channel)?);
    if !exists(&fixed)? {
        return Ok(None);
    }
    Ok(Some(root.verified(catalog, fixed)))
}

fn exists(path: &Path) -> io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// The package's files and the handles they were verified through.
fn package_files(source: &VerifiedHost) -> Vec<(&'static str, &File)> {
    let mut files = vec![
        ("rdx-component.json", &source.manifest),
        (HOST, &source.host),
        ("rdx_media.dll", &source.media),
    ];
    files.extend(
        source
            .startup
            .as_ref()
            .map(|file| ("rdx-startup.exe", file)),
    );
    files
}

fn refresh(root: &Root, catalog: &Catalog, source: &VerifiedHost) -> io::Result<VerifiedHost> {
    root.recheck()?;
    let fixed = root.path().join(names(&catalog.channel)?);
    let stage = root
        .path()
        .join(format!("{STAGE_PREFIX}{}", rdx_control::nonce()?));
    let stage_file = create_private_dir(&stage, &root.sid)?;
    let stage_id = id(&stage_file)?;
    drop(stage_file);
    let mut created = Vec::new();
    let staged = (|| -> io::Result<()> {
        for (name, file) in package_files(source) {
            let mut output = create_private_file(&stage.join(name), &root.sid)?;
            created.push((name.to_owned(), id(&output)?));
            // The bytes come through the handles the source was verified with.
            let mut input = file.try_clone()?;
            input.seek(SeekFrom::Start(0))?;
            io::copy(&mut input, &mut output)?;
            output.sync_all()?;
        }
        drop(root.verified(catalog, stage.clone())?);
        retire(root, &fixed)?;
        let source = open(&stage, true, false, OPEN_EXISTING, null(), true)?;
        metadata(&source, true)?;
        protected_acl(&source, &root.sid)?;
        if id(&source)? != stage_id {
            return Err(super::invalid("Windows host stage replaced"));
        }
        rename_into(&source, &fixed)
    })();
    if let Err(error) = staged {
        if let Err(cleanup) = remove_created_stage(root, &stage, stage_id, &created) {
            return Err(io::Error::new(
                cleanup.kind(),
                format!(
                    "{error}; Windows host stage retained at {} because cleanup failed: {cleanup}",
                    stage.display()
                ),
            ));
        }
        // A concurrent start may have put the same version in place first.
        if matches!(error.raw_os_error(), Some(80 | 183)) {
            if let Ok(host) = root.verified(catalog, fixed.clone()) {
                return Ok(host);
            }
        }
        return Err(error);
    }
    root.verified(catalog, fixed)
}

/// Renames the fixed directory, if any, to a retired name within the root. Windows refuses
/// while a file in it is open without delete sharing, as a running host's are.
fn retire(root: &Root, fixed: &Path) -> io::Result<()> {
    if !exists(fixed)? {
        return Ok(());
    }
    let retired = root
        .path()
        .join(format!("{RETIRED_PREFIX}{}", rdx_control::nonce()?));
    let mut attempt = 0;
    loop {
        let result = open(fixed, true, false, OPEN_EXISTING, null(), true).and_then(|old| {
            metadata(&old, true)?;
            protected_acl(&old, &root.sid)?;
            rename_into(&old, &retired)
        });
        match result {
            Ok(()) => return Ok(()),
            // Access denied or a sharing violation: something still uses the directory.
            Err(error) if matches!(error.raw_os_error(), Some(5 | 32)) => {
                attempt += 1;
                if attempt >= RETIRE_ATTEMPTS {
                    return Err(io::Error::new(io::ErrorKind::ResourceBusy, IN_USE));
                }
                thread::sleep(RETIRE_PAUSE);
            }
            Err(error) => return Err(error),
        }
    }
}

/// Removes retired directories that hold only private plain files. Anything else, or anything
/// still in use, stays for a later start.
fn sweep(root: &Root) {
    let Ok(entries) = std::fs::read_dir(root.path()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name
            .to_str()
            .is_some_and(|name| name.starts_with(RETIRED_PREFIX))
        {
            let _ = remove_retired(root, &root.path().join(name));
        }
    }
}

fn remove_retired(root: &Root, path: &Path) -> io::Result<()> {
    root.recheck()?;
    let (directory, directory_id) = checked(path, true, true, &root.sid)?;
    drop(directory);
    let mut files = Vec::new();
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let file_path = entry.path();
        let file = open(&file_path, false, false, OPEN_EXISTING, null(), true)?;
        metadata(&file, false)?;
        protected_acl(&file, &root.sid)?;
        files.push(file);
    }
    let directory = open(path, true, false, OPEN_EXISTING, null(), true)?;
    metadata(&directory, true)?;
    if id(&directory)? != directory_id {
        return Err(super::invalid("retired Windows host directory replaced"));
    }
    for file in &files {
        mark_for_deletion(file)?;
    }
    drop(files);
    mark_for_deletion(&directory)
}

#[cfg(test)]
mod tests {
    use super::super::{tests::fixture_archive, verify_archive};
    use super::*;
    use std::{
        ffi::OsStr,
        fs::OpenOptions,
        io::{Read, Write},
        os::windows::fs::OpenOptionsExt,
    };

    struct Disposable(PathBuf);

    impl Drop for Disposable {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A protected components root under this test's TMP.
    fn components() -> (Disposable, PathBuf) {
        let base = std::env::temp_dir().join(format!(
            "rdx-host-current-{}",
            rdx_control::nonce().unwrap()
        ));
        std::fs::create_dir(&base).unwrap();
        let components = base.join("RDX").join("development").join("components");
        Root::open(&components, true).unwrap();
        (Disposable(base), components)
    }

    /// Publishes the fixture package for `catalog` under its content-addressed name, as
    /// `ensure_catalog` does, and returns it verified.
    fn content_addressed(components: &Path, catalog: &Catalog, archive: &[u8]) -> VerifiedHost {
        let root = Root::open(components, false).unwrap();
        let path = root
            .path()
            .join(super::super::installed_name(catalog).unwrap());
        if !path.exists() {
            create_private_dir(&path, &root.sid).unwrap();
            for (name, bytes) in verify_archive(archive, catalog).unwrap() {
                create_private_file(&path.join(name), &root.sid)
                    .unwrap()
                    .write_all(&bytes)
                    .unwrap();
            }
        }
        root.verified(catalog, path).unwrap()
    }

    fn ensure_fixture(components: &Path, variant: u8) -> io::Result<VerifiedHost> {
        let (catalog, archive) = fixture_archive(variant);
        ensure_at(components, &catalog, || {
            Ok(content_addressed(components, &catalog, &archive))
        })
    }

    fn host_bytes(host: &VerifiedHost) -> Vec<u8> {
        let mut bytes = Vec::new();
        File::open(&host.path)
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
        bytes
    }

    fn is_leftover(name: &OsStr) -> bool {
        name.to_str()
            .is_some_and(|name| name.starts_with(STAGE_PREFIX) || name.starts_with(RETIRED_PREFIX))
    }

    fn leftovers(components: &Path) -> Vec<String> {
        std::fs::read_dir(components)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name())
            .filter(|name| is_leftover(name))
            .map(|name| name.to_string_lossy().into_owned())
            .collect()
    }

    fn fixture_host(variant: u8) -> Vec<u8> {
        let (catalog, archive) = fixture_archive(variant);
        verify_archive(&archive, &catalog)
            .unwrap()
            .into_iter()
            .find(|(name, _)| name == HOST)
            .unwrap()
            .1
    }

    #[test]
    fn the_fixed_directory_is_filled_from_the_verified_package_then_reused() {
        let (_base, components) = components();
        let first = ensure_fixture(&components, 0).unwrap();
        assert_eq!(first.path, fixed_host(&components, "development").unwrap());
        assert!(first
            .path
            .ends_with(r"components\rdx-host-development-win32-x64\rdx-host.exe"));
        assert_eq!(host_bytes(&first), fixture_host(0));
        let first_id = id(&first.host).unwrap();
        drop(first);
        let (catalog, _) = fixture_archive(0);
        let again = ensure_at(&components, &catalog, || {
            panic!("a matching fixed directory needs no package")
        })
        .unwrap();
        assert!(
            id(&again.host).unwrap() == first_id,
            "reused, not copied again"
        );
    }

    #[test]
    fn a_new_pin_replaces_it_at_the_same_path_without_leftovers() {
        let (_base, components) = components();
        let old = ensure_fixture(&components, 0).unwrap();
        let path = old.path.clone();
        drop(old);
        let new = ensure_fixture(&components, 1).unwrap();
        assert_eq!(new.path, path);
        assert_eq!(host_bytes(&new), fixture_host(1));
        assert_eq!(leftovers(&components), Vec::<String>::new());
        drop(new);
        // A rollback copies the earlier package back to the same path.
        let back = ensure_fixture(&components, 0).unwrap();
        assert_eq!(
            (back.path.clone(), host_bytes(&back)),
            (path, fixture_host(0))
        );
    }

    #[test]
    fn an_altered_directory_is_replaced_before_launch() {
        let (_base, components) = components();
        let host = ensure_fixture(&components, 0).unwrap();
        let path = host.path.clone();
        drop(host);
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"tampered")
            .unwrap();
        let repaired = ensure_fixture(&components, 0).unwrap();
        assert_eq!(repaired.path, path);
        assert_eq!(host_bytes(&repaired), fixture_host(0));
    }

    #[test]
    fn an_in_use_directory_is_not_replaced_and_nothing_changes() {
        const FILE_SHARE_READ: u32 = 1;
        let (_base, components) = components();
        let running = ensure_fixture(&components, 0).unwrap();
        // A running host keeps its image open without delete sharing.
        let image = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&running.path)
            .unwrap();
        let path = running.path.clone();
        drop(running);
        let error = ensure_fixture(&components, 1)
            .err()
            .expect("refused while in use");
        assert_eq!(error.to_string(), IN_USE);
        drop(image);
        let mut bytes = Vec::new();
        File::open(&path).unwrap().read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, fixture_host(0));
        assert_eq!(leftovers(&components), Vec::<String>::new());
    }

    #[test]
    fn the_fixed_path_is_named_after_the_archive_root() {
        let path = host_path().unwrap();
        let expected = match rdx_control::CHANNEL {
            "release" => r"components\rdx-host-win32-x64\rdx-host.exe",
            _ => r"components\rdx-host-development-win32-x64\rdx-host.exe",
        };
        assert!(path.ends_with(expected), "{}", path.display());
    }
}
