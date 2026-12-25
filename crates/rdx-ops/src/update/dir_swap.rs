//! Atomic directory replacement with rollback and manifest-last file-swap fallback.
//!
//! Used on Windows by both the detached whole-app self-updater (`--apply-app-update`) and the
//! standalone setup program (`rdx-setup`):
//!
//! 1. Preferred path — **atomic 2-rename directory swap**:
//!    - Rename existing `<app>` -> `<stage>/old` (with bounded retry for transient Defender or
//!      Explorer locks; skipped if `<app>` does not exist yet on a fresh install).
//!    - Rename `<stage>/new` -> `<app>` (with bounded retry).
//!    - If step 2 fails, roll back `<stage>/old` -> `<app>` (with bounded retry).
//!    - Leaves zero `.rdx-old-<pid>` clutter and removes obsolete `Components/` archives by
//!      construction.
//! 2. Fallback path — **manifest-last file-by-file swap**:
//!    - Engaged ONLY if step 1 fails because a persistent external handle (e.g. a shell CWD or a
//!      background owner still holding `<app>`) blocks renaming the directory itself.
//!    - Moves every file from `<new_app>` into `<app>`, placing `rdx-component.json` last,
//!      renaming existing targets aside first and rolling back every moved file on failure.
//!    - Removes obsolete files under `Components/` and best-effort removes `.rdx-old-<pid>` files.

use std::{
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

/// The manifest file placed last during file-by-file fallback so an interrupted swap is never
/// mistaken for a complete build.
pub const MANIFEST: &str = "rdx-component.json";

/// Folder holding offline host component archives inside the app directory.
pub const COMPONENTS: &str = "Components";

/// Marker appended to files moved aside during file-by-file fallback before the PID.
pub const ASIDE_MARK: &str = ".rdx-old-";

/// Maximum attempts for transient rename locks (Defender scan / Explorer thumbnailer).
const RENAME_ATTEMPTS: usize = 20;

/// Pause between transient rename retry attempts.
const RENAME_RETRY_DELAY: Duration = Duration::from_millis(100);

/// Why a directory/file swap failed.
#[derive(Debug)]
pub struct SwapError {
    pub kind: SwapErrorKind,
    pub source: io::Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwapErrorKind {
    /// Target directory or parent cannot be modified by this account.
    PermissionDenied,
    /// Swap failed and the previous app directory was restored intact.
    RolledBack,
    /// Swap failed and some files or the directory could not be restored.
    PartialRollback { unrestored: usize },
}

impl SwapError {
    pub fn into_update_message(self, app: &Path) -> String {
        match self.kind {
            SwapErrorKind::PermissionDenied => format!(
                "RDX is in {}, which this account cannot change ({}). Download the new RDX from getrdx.io and put it where you keep your apps. Nothing was changed.",
                app.parent().unwrap_or(app).display(),
                self.source
            ),
            SwapErrorKind::RolledBack => format!(
                "Could not put the new app in place in {} ({}). The app is back as it was.",
                app.display(),
                self.source
            ),
            SwapErrorKind::PartialRollback { unrestored } => format!(
                "Could not put the new app in place in {} ({}), and {} of its files could not be put back. Download RDX again from getrdx.io.",
                app.display(),
                self.source,
                unrestored
            ),
        }
    }
}

/// Replaces `app` with `new_app`, using `stage` to hold `old` during the 2-rename swap.
/// Falls back to manifest-last file-by-file swap only if `app` already exists and renaming
/// the directory itself fails due to a persistent external lock.
pub fn swap_directory_or_files(new_app: &Path, app: &Path, stage: &Path) -> Result<(), SwapError> {
    swap_directory_with(
        new_app,
        app,
        stage,
        RENAME_ATTEMPTS,
        RENAME_RETRY_DELAY,
        &mut |from, to| fs::rename(from, to),
        &mut std::thread::sleep,
    )
}

/// Core 2-rename swap with injectable rename and sleep functions so retry, rollback, and
/// fallback behavior can be verified deterministically without real OS lock races.
fn swap_directory_with(
    new_app: &Path,
    app: &Path,
    stage: &Path,
    attempts: usize,
    delay: Duration,
    rename: &mut dyn FnMut(&Path, &Path) -> io::Result<()>,
    sleep: &mut dyn FnMut(Duration),
) -> Result<(), SwapError> {
    let app_exists = match fs::symlink_metadata(app) {
        Ok(_) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => {
            return Err(SwapError {
                kind: classify_error(&error),
                source: error,
            });
        }
    };

    if !app_exists {
        if let Some(parent) = app.parent() {
            fs::create_dir_all(parent).map_err(|error| SwapError {
                kind: classify_error(&error),
                source: error,
            })?;
        }
        return retry_rename(new_app, app, attempts, delay, rename, sleep).map_err(|error| {
            SwapError {
                kind: classify_error(&error),
                source: error,
            }
        });
    }

    let old_dir = stage.join("old");
    if fs::symlink_metadata(&old_dir).is_ok() {
        let _ = fs::remove_dir_all(&old_dir);
    }

    if let Err(step1_error) = retry_rename(app, &old_dir, attempts, delay, rename, sleep) {
        // Only fall back to file-by-file swap when the directory itself is occupied/locked
        // by a persistent external handle (e.g. shell CWD, detached owner).
        if can_fallback_to_file_swap(&step1_error) && fs::metadata(app).is_ok_and(|m| m.is_dir()) {
            return swap_files_manifest_last(new_app, app);
        }
        return Err(SwapError {
            kind: classify_error(&step1_error),
            source: step1_error,
        });
    }

    if let Err(step2_error) = retry_rename(new_app, app, attempts, delay, rename, sleep) {
        if retry_rename(&old_dir, app, attempts, delay, rename, sleep).is_err() {
            return Err(SwapError {
                kind: SwapErrorKind::PartialRollback { unrestored: 1 },
                source: step2_error,
            });
        }
        return Err(SwapError {
            kind: classify_error(&step2_error),
            source: step2_error,
        });
    }

    Ok(())
}

fn retry_rename(
    from: &Path,
    to: &Path,
    attempts: usize,
    delay: Duration,
    rename: &mut dyn FnMut(&Path, &Path) -> io::Result<()>,
    sleep: &mut dyn FnMut(Duration),
) -> io::Result<()> {
    let max_attempts = attempts.max(1);
    let mut last_error = None;
    for attempt in 0..max_attempts {
        match rename(from, to) {
            Ok(()) => return Ok(()),
            Err(error) => {
                let retryable = is_transient_lock(&error);
                last_error = Some(error);
                if !retryable || attempt + 1 >= max_attempts {
                    break;
                }
                if !delay.is_zero() {
                    sleep(delay);
                }
            }
        }
    }
    Err(last_error.unwrap_or_else(|| io::Error::other("rename failed")))
}

fn is_transient_lock(error: &io::Error) -> bool {
    if matches!(
        error.kind(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::WouldBlock
    ) {
        return true;
    }
    // Windows ERROR_ACCESS_DENIED (5), ERROR_SHARING_VIOLATION (32), ERROR_LOCK_VIOLATION (33)
    matches!(error.raw_os_error(), Some(5 | 32 | 33))
}

fn can_fallback_to_file_swap(error: &io::Error) -> bool {
    is_transient_lock(error)
        || matches!(
            error.kind(),
            io::ErrorKind::DirectoryNotEmpty | io::ErrorKind::ResourceBusy
        )
        // Windows ERROR_DIR_NOT_EMPTY (145) / ERROR_CURRENT_DIRECTORY (16)
        || matches!(error.raw_os_error(), Some(16 | 145))
}

fn classify_error(error: &io::Error) -> SwapErrorKind {
    if error.kind() == io::ErrorKind::PermissionDenied && error.raw_os_error() != Some(32) {
        SwapErrorKind::PermissionDenied
    } else {
        SwapErrorKind::RolledBack
    }
}

/// Manifest-last file-by-file replacement with full rollback on error. Used only as a
/// fallback when a persistent external handle prevents renaming the app directory itself.
pub fn swap_files_manifest_last(new_app: &Path, app: &Path) -> Result<(), SwapError> {
    let mut files = walk(new_app).map_err(|error| SwapError {
        kind: classify_error(&error),
        source: error,
    })?;
    files.sort_by_key(|path| path.file_name().is_some_and(|name| name == MANIFEST));

    let mut done: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
    let mut result = Ok(());
    for source in &files {
        let Ok(relative) = source.strip_prefix(new_app) else {
            continue;
        };
        let target = app.join(relative);
        let step = (|| -> io::Result<()> {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            let moved = match fs::symlink_metadata(&target) {
                Ok(_) => {
                    let old = aside(&target);
                    fs::rename(&target, &old)?;
                    Some(old)
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => return Err(error),
            };
            done.push((target.clone(), moved));
            fs::rename(source, &target)
        })();
        if let Err(error) = step {
            result = Err(error);
            break;
        }
    }

    if let Err(error) = result {
        let mut unrestored = 0usize;
        for (target, old) in done.into_iter().rev() {
            let _ = fs::remove_file(&target);
            if let Some(old) = old {
                if fs::rename(&old, &target).is_err() {
                    unrestored += 1;
                }
            }
        }
        return Err(if unrestored == 0 {
            SwapError {
                kind: classify_error(&error),
                source: error,
            }
        } else {
            SwapError {
                kind: SwapErrorKind::PartialRollback { unrestored },
                source: error,
            }
        });
    }

    for (_, old) in &done {
        if let Some(old) = old {
            let _ = fs::remove_file(old);
        }
    }

    // Remove obsolete host archives from earlier builds.
    let kept: Vec<&PathBuf> = done.iter().map(|(target, _)| target).collect();
    if let Ok(entries) = fs::read_dir(app.join(COMPONENTS)) {
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            if entry.file_type().is_ok_and(|kind| kind.is_file()) && !kept.contains(&&path) {
                let _ = fs::remove_file(path);
            }
        }
    }
    Ok(())
}

/// Removes any `.rdx-old-<pid>` leftovers from an earlier fallback swap inside `app`.
pub fn remove_left_aside(app: &Path) {
    let Ok(entries) = walk(app) else { return };
    for path in entries {
        let is_aside = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.contains(ASIDE_MARK));
        if is_aside {
            let _ = fs::remove_file(path);
        }
    }
}

fn aside(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!("{ASIDE_MARK}{}", std::process::id()));
    path.with_file_name(name)
}

/// Every regular file under `root`, without following symlinks.
fn walk(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut folders = vec![root.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(&folder)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                folders.push(entry.path());
            } else if kind.is_file() {
                found.push(entry.path());
            }
        }
    }
    Ok(found)
}

/// Creates a directory on Windows with an explicit private ACL owned by the current user
/// (`O:<sid>D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;{sid})`).
#[cfg(windows)]
pub fn create_windows_private_folder(path: &Path) -> io::Result<()> {
    use std::{
        ffi::{c_void, OsStr},
        mem::size_of,
        os::windows::ffi::OsStrExt,
        ptr::null_mut,
    };
    use windows_sys::Win32::{
        Foundation::{CloseHandle, GetLastError, LocalFree, HANDLE},
        Security::{
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                SDDL_REVISION_1,
            },
            GetLengthSid, GetTokenInformation, TokenUser, SECURITY_ATTRIBUTES, TOKEN_QUERY,
            TOKEN_USER,
        },
        Storage::FileSystem::CreateDirectoryW,
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };

    let wide = |value: &OsStr| -> Vec<u16> { value.encode_wide().chain(Some(0)).collect() };
    let mut handle: HANDLE = null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut handle) } == 0 {
        return Err(io::Error::last_os_error());
    }
    struct Token(HANDLE);
    impl Drop for Token {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
    let token = Token(handle);
    let mut len = 0u32;
    unsafe {
        GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut len);
    }
    if len < size_of::<TOKEN_USER>() as u32 || len > 4096 {
        return Err(io::Error::other("invalid Windows account token"));
    }
    let mut storage = vec![0usize; (len as usize).div_ceil(size_of::<usize>())];
    if unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            storage.as_mut_ptr() as *mut c_void,
            len,
            &mut len,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let sid = unsafe { (*(storage.as_ptr() as *const TOKEN_USER)).User.Sid };
    if sid.is_null() {
        return Err(io::Error::other("missing Windows account SID"));
    }
    let sid_size = unsafe { GetLengthSid(sid) } as usize;
    if sid_size == 0 || sid_size > 256 {
        return Err(io::Error::other("invalid Windows account SID"));
    }
    let mut text = null_mut();
    if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut text_len = 0usize;
    while unsafe { *text.add(text_len) } != 0 {
        text_len += 1;
    }
    let sid_str = String::from_utf16(unsafe { std::slice::from_raw_parts(text, text_len) })
        .map_err(|_| io::Error::other("invalid Windows account SID"));
    unsafe {
        LocalFree(text as *mut c_void);
    }
    let sid_str = sid_str?;
    let sddl = format!("O:{sid_str}D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;{sid_str})");
    let sddl_wide = wide(OsStr::new(&sddl));
    let mut descriptor = null_mut();
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl_wide.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    let path_wide = wide(path.as_os_str());
    let created = unsafe { CreateDirectoryW(path_wide.as_ptr(), &attributes) };
    let error = unsafe { GetLastError() };
    drop(path_wide);
    unsafe {
        LocalFree(descriptor);
    }
    if created == 0 {
        return Err(io::Error::from_raw_os_error(error as i32));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "rdx-dir-swap-{name}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn write(&self, relative: &str, body: &str) {
            let path = self.0.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        }

        fn read(&self, relative: &str) -> Option<String> {
            fs::read_to_string(self.0.join(relative)).ok()
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn two_rename_swap_replaces_entire_tree_atomically_without_clutter() {
        let root = Scratch::new("happy");
        let app = root.0.join("RDX");
        let stage = root.0.join("stage");
        let new = stage.join("new");
        root.write("RDX/rdx-component.json", "old manifest");
        root.write("RDX/rdx-interface.exe", "old interface");
        root.write("RDX/Components/archive-old.tar.gz", "old host");
        root.write("stage/new/rdx-component.json", "new manifest");
        root.write("stage/new/rdx-interface.exe", "new interface");
        root.write("stage/new/Components/archive-new.tar.gz", "new host");

        swap_directory_or_files(&new, &app, &stage).unwrap();

        assert_eq!(
            root.read("RDX/rdx-component.json").as_deref(),
            Some("new manifest")
        );
        assert_eq!(
            root.read("RDX/rdx-interface.exe").as_deref(),
            Some("new interface")
        );
        assert_eq!(
            root.read("RDX/Components/archive-new.tar.gz").as_deref(),
            Some("new host")
        );
        assert_eq!(root.read("RDX/Components/archive-old.tar.gz"), None);
        assert_eq!(
            root.read("stage/old/rdx-component.json").as_deref(),
            Some("old manifest")
        );
    }

    #[test]
    fn fresh_install_renames_new_dir_into_absent_target() {
        let root = Scratch::new("fresh");
        let app = root.0.join("RDX");
        let stage = root.0.join("stage");
        let new = stage.join("new");
        root.write("stage/new/rdx-component.json", "fresh manifest");
        root.write("stage/new/rdx-interface.exe", "fresh interface");

        swap_directory_or_files(&new, &app, &stage).unwrap();

        assert_eq!(
            root.read("RDX/rdx-component.json").as_deref(),
            Some("fresh manifest")
        );
        assert_eq!(
            root.read("RDX/rdx-interface.exe").as_deref(),
            Some("fresh interface")
        );
    }

    #[test]
    fn transient_lock_retries_and_succeeds() {
        let root = Scratch::new("retry");
        let app = root.0.join("RDX");
        let stage = root.0.join("stage");
        let new = stage.join("new");
        root.write("RDX/rdx-interface.exe", "old");
        root.write("stage/new/rdx-interface.exe", "new");

        let mut calls = 0usize;
        let mut sleeps = 0usize;
        swap_directory_with(
            &new,
            &app,
            &stage,
            5,
            Duration::from_millis(1),
            &mut |from, to| {
                calls += 1;
                if calls <= 2 {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "transient defender lock",
                    ));
                }
                fs::rename(from, to)
            },
            &mut |_| sleeps += 1,
        )
        .unwrap();

        assert_eq!(sleeps, 2);
        assert_eq!(root.read("RDX/rdx-interface.exe").as_deref(), Some("new"));
    }

    #[test]
    fn step_two_failure_rolls_back_previous_app_directory_intact() {
        let root = Scratch::new("rollback");
        let app = root.0.join("RDX");
        let stage = root.0.join("stage");
        let new = stage.join("new");
        root.write("RDX/rdx-component.json", "old manifest");
        root.write("RDX/rdx-interface.exe", "old interface");
        root.write("stage/new/rdx-component.json", "new manifest");
        root.write("stage/new/rdx-interface.exe", "new interface");

        let err = swap_directory_with(
            &new,
            &app,
            &stage,
            2,
            Duration::ZERO,
            &mut |from, to| {
                // Fail moving `new` -> `app`, allow `app` -> `old` and rollback `old` -> `app`.
                if from == new && to == app {
                    return Err(io::Error::other("simulated step-2 rename failure"));
                }
                fs::rename(from, to)
            },
            &mut |_| {},
        )
        .unwrap_err();

        assert_eq!(err.kind, SwapErrorKind::RolledBack);
        assert_eq!(
            root.read("RDX/rdx-component.json").as_deref(),
            Some("old manifest")
        );
        assert_eq!(
            root.read("RDX/rdx-interface.exe").as_deref(),
            Some("old interface")
        );
        assert_eq!(
            root.read("stage/new/rdx-component.json").as_deref(),
            Some("new manifest")
        );
    }

    #[test]
    fn persistent_dir_lock_falls_back_to_manifest_last_file_swap_and_cleans_old_components() {
        let root = Scratch::new("fallback");
        let app = root.0.join("RDX");
        let stage = root.0.join("stage");
        let new = stage.join("new");
        root.write("RDX/rdx-component.json", "old manifest");
        root.write("RDX/rdx-interface.exe", "old interface");
        root.write("RDX/Components/archive-old.tar.gz", "old host");
        root.write("stage/new/rdx-component.json", "new manifest");
        root.write("stage/new/rdx-interface.exe", "new interface");
        root.write("stage/new/Components/archive-new.tar.gz", "new host");

        swap_directory_with(
            &new,
            &app,
            &stage,
            2,
            Duration::ZERO,
            &mut |from, _to| {
                if from == app {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "persistent explorer lock on directory",
                    ));
                }
                unreachable!("step 2 must not run when step 1 failed")
            },
            &mut |_| {},
        )
        .unwrap();

        assert_eq!(
            root.read("RDX/rdx-component.json").as_deref(),
            Some("new manifest")
        );
        assert_eq!(
            root.read("RDX/rdx-interface.exe").as_deref(),
            Some("new interface")
        );
        assert_eq!(
            root.read("RDX/Components/archive-new.tar.gz").as_deref(),
            Some("new host")
        );
        assert_eq!(root.read("RDX/Components/archive-old.tar.gz"), None);
        let left: Vec<_> = fs::read_dir(&app)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(ASIDE_MARK))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn manifest_last_file_swap_rolls_back_all_moved_files_on_conflict() {
        let root = Scratch::new("file-rollback");
        let app = root.0.join("RDX");
        let new = root.0.join("new");
        root.write("RDX/rdx-component.json", "old manifest");
        root.write("RDX/rdx-interface.exe", "old interface");
        // Regular file in the way of a directory in the new tree forces a conflict.
        root.write("RDX/Components", "in the way");
        root.write("new/rdx-component.json", "new manifest");
        root.write("new/rdx-interface.exe", "new interface");
        root.write("new/Components/archive-new.tar.gz", "new host");

        let err = swap_files_manifest_last(&new, &app).unwrap_err();
        assert_eq!(err.kind, SwapErrorKind::RolledBack);
        assert_eq!(
            root.read("RDX/rdx-component.json").as_deref(),
            Some("old manifest")
        );
        assert_eq!(
            root.read("RDX/rdx-interface.exe").as_deref(),
            Some("old interface")
        );
        assert_eq!(root.read("RDX/Components").as_deref(), Some("in the way"));
    }
}
