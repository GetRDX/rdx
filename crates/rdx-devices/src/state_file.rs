//! Small private files in the RDX state directory: how they are read and replaced.
//!
//! The pairing names and the tracked machines are each one such file. Both are labels and
//! choices of this computer only, so they are readable by their owner alone, are never larger
//! than a few kilobytes, and are replaced in one step.
#![cfg_attr(
    not(any(target_os = "macos", target_os = "linux", target_os = "windows")),
    allow(dead_code)
)]
use std::collections::hash_map::RandomState;
use std::fs::{self, File, OpenOptions};
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// The whole file, or None when there is none. Reading creates nothing. A file larger than
/// `max_bytes` is not one this program wrote and is an error.
pub fn read(path: &Path, max_bytes: usize) -> io::Result<Option<Vec<u8>>> {
    match File::open(path) {
        Ok(file) => whole(file, max_bytes).map(Some),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// The same for a file that is read on every pass of a worker that nothing else may hold up:
/// only a plain file is read. A link is not followed, and a FIFO or anything else that is not
/// a file is an error without waiting for a writer, which opening it for reading would.
pub fn read_plain(path: &Path, max_bytes: usize) -> io::Result<Option<Vec<u8>>> {
    let file = match open_plain(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    whole(file, max_bytes).map(Some)
}

/// As [`read_plain`], for private files holding credentials or session tokens: on Unix enforces
/// current-user ownership, zero group/other mode bits (`mode & 0o077 == 0`), and single hard link
/// (`nlink <= 1`), and on Windows refuses reparse points.
pub fn read_private(path: &Path, max_bytes: usize) -> io::Result<Option<Vec<u8>>> {
    let file = match open_plain(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != unsafe { libc::geteuid() }
            || (meta.mode() & 0o077) != 0
            || meta.nlink() > 1
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    whole(file, max_bytes).map(Some)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn open_plain(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

#[cfg(windows)]
fn open_plain(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    if (file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(file)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn open_plain(path: &Path) -> io::Result<File> {
    File::open(path)
}

/// Marker payload inside an `io::ErrorKind::InvalidData` returned when a file exceeds its
/// size bound, so callers that report a size-limit error separately from other read errors can
/// distinguish it without changing the error kind.
#[derive(Debug)]
pub(crate) struct TooLarge;

impl std::fmt::Display for TooLarge {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("file exceeds size limit")
    }
}

impl std::error::Error for TooLarge {}

fn whole(file: File, max_bytes: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take((max_bytes + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(io::Error::new(io::ErrorKind::InvalidData, TooLarge));
    }
    Ok(bytes)
}

#[cfg(unix)]
fn private_file(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

/// On Windows the per-user state directory's own access list keeps the file private.
#[cfg(not(unix))]
fn private_file(path: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}

/// Makes `dir` and any folder above it that is missing, readable by its owner alone.
#[cfg(unix)]
pub fn create_private_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

/// Makes `dir` and any folder above it that is missing.
#[cfg(not(unix))]
pub fn create_private_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)
}

fn random_suffix() -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u32(std::process::id());
    hasher.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
    hasher.finish()
}

/// Replaces `file_name` in `dir` in one step: a private temporary file with an unpredictable
/// name, then a rename over the old one, so a reader never sees half a file and an interrupted
/// save keeps what was there.
pub fn replace(dir: &Path, file_name: &str, bytes: &[u8]) -> io::Result<()> {
    create_private_dir(dir)?;
    let target = dir.join(file_name);
    let temporary = dir.join(format!(
        "{file_name}.{}.{:016x}.tmp",
        std::process::id(),
        random_suffix()
    ));
    let written = private_file(&temporary).and_then(|mut file| {
        file.write_all(bytes)?;
        file.sync_all()
    });
    let renamed = written.and_then(|()| fs::rename(&temporary, &target));
    if renamed.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    renamed
}

/// Waits for, and holds until the file is dropped, the lock `file_name` in `dir`: a file of
/// its own beside the state it guards, which every process that changes that state takes. A
/// link where the lock should be is refused.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn lock(dir: &Path, file_name: &str) -> io::Result<File> {
    use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
    create_private_dir(dir)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join(file_name))?;
    loop {
        // SAFETY: the descriptor is the open file's own and outlives the call.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(file);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// The same with `LockFileEx`, which waits for the lock.
#[cfg(windows)]
pub fn lock(dir: &Path, file_name: &str) -> io::Result<File> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        LockFileEx, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
        LOCKFILE_EXCLUSIVE_LOCK,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;
    create_private_dir(dir)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(dir.join(file_name))?;
    let meta = file.metadata()?;
    if !meta.is_file() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    // SAFETY: a zeroed OVERLAPPED asks for the lock from offset 0; the handle is the open
    // file's own and outlives the call.
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    let locked = unsafe {
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK,
            0,
            1,
            0,
            &mut overlapped,
        )
    };
    if locked == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

/// A platform this crate takes no lock on refuses to lock, so nothing it guards changes.
#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub fn lock(_dir: &Path, _file_name: &str) -> io::Result<File> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

    /// A state directory of one test's own, removed when the test ends, however it ends. The
    /// count in its name keeps two tests of one run apart.
    pub struct TempDir(pub PathBuf);

    impl TempDir {
        pub fn new() -> Self {
            Self::default()
        }
    }

    impl Default for TempDir {
        fn default() -> Self {
            let path = std::env::temp_dir().join(format!(
                "rdx-state-{}-{}",
                std::process::id(),
                NEXT_DIR.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).expect("could not create test state");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let removed = fs::remove_dir_all(&self.0);
            // A panic here while a failed test unwinds would abort the whole run.
            if !std::thread::panicking() {
                removed.expect("could not remove owned test state");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_and_read_private_round_trip_and_leave_no_temp_files() {
        let dir = test_support::TempDir::new();
        replace(&dir.0, "secret.json", b"{\"ok\":true}").unwrap();
        assert_eq!(
            read_private(&dir.0.join("secret.json"), 1024).unwrap(),
            Some(b"{\"ok\":true}".to_vec())
        );
        let entries: Vec<_> = fs::read_dir(&dir.0)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("secret.json")]);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn read_plain_refuses_symlinks_and_fifos() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let dir = test_support::TempDir::new();
        let real = dir.0.join("real.json");
        fs::write(&real, b"{}").unwrap();
        let link = dir.0.join("link.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(read_plain(&link, 1024).is_err());

        let fifo = dir.0.join("pipe.json");
        let raw = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `raw` is a live NUL-terminated path in this test's own directory.
        assert_eq!(unsafe { libc::mkfifo(raw.as_ptr(), 0o600) }, 0);
        assert_eq!(
            read_plain(&fifo, 1024).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
