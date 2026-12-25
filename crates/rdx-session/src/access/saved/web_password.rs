//! Web Connect's connection password on this computer (`docs/web-connect.md`, "The connection
//! password"): what the host keeps of it, and its count of wrong tries.
//!
//! `web-password.json` holds the OPAQUE server's keys and the password's record, which
//! `rdx_guest::register_web_password` made; no file means no password. It is not the password,
//! but the two halves together let a guess be tested, so it is the owner's alone like
//! `web-host.json`. A file that cannot be read stops every web session: the host cannot tell
//! whether a password guards it, and refuses.
//!
//! `web-password-tries.json` counts the exchanges a host answered that did not end in the right
//! password. Each counts before the host answers it, since the answer lets the page test its
//! guess, and the right password sets the count back to nothing. Five in a row pause Web
//! Connect's password for 15 minutes, then 30, 60 and so on: the pauses double until the owner
//! resets them ([`reset_installed_tries`]). A count that cannot be read pauses it too. Setting or
//! clearing the password resets the count.

use crate::lan::sibling;
use serde::{Deserialize, Serialize};
use std::{
    io,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use zeroize::Zeroizing;

pub const FILE_NAME: &str = "web-password.json";
pub const TRIES_FILE_NAME: &str = "web-password-tries.json";
const TRIES_LOCK_NAME: &str = "web-password-tries.lock";
pub const SCHEMA_VERSION: u8 = 1;
/// Wrong tries in a row before a pause.
pub const TRIES: u32 = 5;
/// The first pause; each later one is twice the last.
pub const FIRST_PAUSE: Duration = Duration::from_secs(15 * 60);
/// The longest pause, about six weeks: 15 minutes doubled twelve times.
const MOST_PAUSES: u32 = 12;
const MAX_PAUSE: Duration = Duration::from_secs(FIRST_PAUSE.as_secs() << MOST_PAUSES);
const LIMIT: usize = 4096;

/// What the host keeps of its password.
pub struct SavedPassword {
    pub setup: Zeroizing<Vec<u8>>,
    pub record: Vec<u8>,
}

impl std::fmt::Debug for SavedPassword {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SavedPassword(<redacted>)")
    }
}

impl Drop for SavedPassword {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.record);
    }
}

/// What the saved password file says.
pub enum PasswordSetting {
    None,
    Set(SavedPassword),
    /// The file exists and could not be read. The host admits no web session.
    Unreadable,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    schema_version: u8,
    setup: String,
    record: String,
}

impl Drop for Document {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.setup);
        zeroize::Zeroize::zeroize(&mut self.record);
    }
}

/// The installed channel's password, as the file says it now.
pub fn installed() -> PasswordSetting {
    match sibling::channel_directory() {
        Ok(directory) => read_in(&directory),
        Err(_) => PasswordSetting::Unreadable,
    }
}

/// Whether a password is set: the account page shows it. An unreadable file counts as one.
pub fn is_set() -> bool {
    !matches!(installed(), PasswordSetting::None)
}

/// Saves a new password's file, and resets the count of wrong tries.
pub fn set_installed(setup: &[u8], record: &[u8]) -> io::Result<()> {
    let directory = sibling::create_channel_directory()?;
    write_in(&directory, setup, record)?;
    reset_in(&directory)
}

/// Removes the password, and resets the count of wrong tries.
pub fn clear_installed() -> io::Result<()> {
    let directory = sibling::create_channel_directory()?;
    remove(&directory, FILE_NAME)?;
    reset_in(&directory)
}

fn remove(directory: &Path, name: &str) -> io::Result<()> {
    match std::fs::remove_file(directory.join(name)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

fn read_in(directory: &Path) -> PasswordSetting {
    let bytes = match sibling::read_secret(directory, FILE_NAME, LIMIT) {
        Ok(None) => return PasswordSetting::None,
        Ok(Some(bytes)) => Zeroizing::new(bytes),
        Err(_) => return PasswordSetting::Unreadable,
    };
    let Ok(document) = serde_json::from_slice::<Document>(&bytes) else {
        return PasswordSetting::Unreadable;
    };
    if document.schema_version != SCHEMA_VERSION {
        return PasswordSetting::Unreadable;
    }
    let Some(setup) = unhex(&document.setup) else {
        return PasswordSetting::Unreadable;
    };
    let Some(mut record) = unhex(&document.record) else {
        return PasswordSetting::Unreadable;
    };
    if setup.is_empty() || record.is_empty() {
        return PasswordSetting::Unreadable;
    }
    PasswordSetting::Set(SavedPassword {
        setup,
        record: std::mem::take(&mut *record),
    })
}

fn write_in(directory: &Path, setup: &[u8], record: &[u8]) -> io::Result<()> {
    struct Counted(usize);
    impl io::Write for Counted {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let document = Document {
        schema_version: SCHEMA_VERSION,
        setup: hex(setup),
        record: hex(record),
    };
    let mut counted = Counted(0);
    serde_json::to_writer(&mut counted, &document)?;
    let mut bytes = Zeroizing::new(Vec::with_capacity(counted.0));
    serde_json::to_writer(&mut *bytes, &document)?;
    sibling::replace(directory, FILE_NAME, &bytes)
}

/// The count of wrong tries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tries {
    /// Tries since the last right password or pause, counted as each began.
    pub failures: u32,
    /// Pauses since the owner last reset the count.
    pub pauses: u32,
    /// Seconds since 1970 until which the password takes no try; 0 for none.
    pub paused_until: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TriesDocument {
    schema_version: u8,
    #[serde(flatten)]
    tries: Tries,
}

/// Whether a try may begin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TryVerdict {
    /// It may, and it was counted.
    Counted,
    /// Paused until this time.
    Paused(SystemTime),
}

impl Tries {
    /// Starts the pause the count has reached, if it has.
    fn settle(&mut self, now: u64) {
        if self.failures >= TRIES {
            self.failures = 0;
            let pause = FIRST_PAUSE.as_secs() << self.pauses.min(MOST_PAUSES);
            self.pauses = self.pauses.saturating_add(1);
            self.paused_until = now.saturating_add(pause);
        }
    }

    /// When the password takes tries again, if it is paused at `now`. Clamped to `MAX_PAUSE`
    /// ahead of `now` so a far-future timestamp on disk cannot permanently lock out Web Connect.
    pub fn paused_at(&self, now: SystemTime) -> Option<SystemTime> {
        if self.paused_until == 0 {
            return None;
        }
        let max_until = now.checked_add(MAX_PAUSE).unwrap_or(now);
        match UNIX_EPOCH.checked_add(Duration::from_secs(self.paused_until)) {
            Some(until) if until > now => Some(until.min(max_until)),
            None => Some(max_until),
            _ => None,
        }
    }
}

/// Exclusive cross-process/cross-thread sidecar lock around `web-password-tries.json` RMW updates.
struct TriesLock(#[allow(dead_code)] std::fs::File);

#[cfg(unix)]
fn lock_tries(directory: &Path) -> io::Result<TriesLock> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;

    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(directory.join(TRIES_LOCK_NAME))?;
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    loop {
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc == 0 {
            return Ok(TriesLock(file));
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

#[cfg(windows)]
fn lock_tries(directory: &Path) -> io::Result<TriesLock> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        LockFileEx, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
        LOCKFILE_EXCLUSIVE_LOCK,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;

    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(directory.join(TRIES_LOCK_NAME))?;
    let meta = file.metadata()?;
    if !meta.is_file() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        LockFileEx(
            file.as_raw_handle() as _,
            LOCKFILE_EXCLUSIVE_LOCK,
            0,
            1,
            0,
            &mut overlapped,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(TriesLock(file))
}

#[cfg(not(any(unix, windows)))]
fn lock_tries(directory: &Path) -> io::Result<TriesLock> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join(TRIES_LOCK_NAME))?;
    Ok(TriesLock(file))
}

/// The installed channel's count. A count that cannot be read is an error.
pub fn installed_tries() -> io::Result<Tries> {
    tries_in(&sibling::channel_directory()?)
}

fn tries_in(directory: &Path) -> io::Result<Tries> {
    let Some(bytes) = sibling::read_private(directory, TRIES_FILE_NAME, LIMIT)? else {
        return Ok(Tries::default());
    };
    match serde_json::from_slice::<TriesDocument>(&bytes) {
        Ok(document) if document.schema_version == SCHEMA_VERSION => Ok(document.tries),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unreadable web-password-tries.json",
        )),
    }
}

fn save_tries(directory: &Path, tries: Tries) -> io::Result<()> {
    let bytes = serde_json::to_vec(&TriesDocument {
        schema_version: SCHEMA_VERSION,
        tries,
    })?;
    sibling::replace(directory, TRIES_FILE_NAME, &bytes)
}

fn seconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// Counts a try that is about to be answered, unless the password is paused. A count that
/// cannot be read or saved is an error, and the try is not answered.
pub fn begin_try(now: SystemTime) -> io::Result<TryVerdict> {
    begin_in(&sibling::create_channel_directory()?, now)
}

fn begin_in(directory: &Path, now: SystemTime) -> io::Result<TryVerdict> {
    let _lock = lock_tries(directory)?;
    let read = tries_in(directory)?;
    let mut tries = read;
    tries.settle(seconds(now));
    if let Some(until) = tries.paused_at(now) {
        // Saved only where something changed, so an owner's reset made meanwhile stands.
        if tries != read {
            save_tries(directory, tries)?;
        }
        return Ok(TryVerdict::Paused(until));
    }
    tries.failures += 1;
    save_tries(directory, tries)?;
    Ok(TryVerdict::Counted)
}

/// The try was refused as wrong: a pause it reached starts now.
pub fn try_failed(now: SystemTime) -> io::Result<()> {
    failed_in(&sibling::create_channel_directory()?, now)
}

fn failed_in(directory: &Path, now: SystemTime) -> io::Result<()> {
    let _lock = lock_tries(directory)?;
    let read = tries_in(directory)?;
    let mut tries = read;
    tries.settle(seconds(now));
    if tries == read {
        return Ok(());
    }
    save_tries(directory, tries)
}

/// The right password: the tries counted since the last pause are forgotten. The pauses are
/// not; only the owner resets them.
pub fn try_succeeded() -> io::Result<()> {
    succeeded_in(&sibling::create_channel_directory()?)
}

fn succeeded_in(directory: &Path) -> io::Result<()> {
    let _lock = lock_tries(directory)?;
    let mut tries = tries_in(directory)?;
    if tries.failures == 0 {
        return Ok(());
    }
    tries.failures = 0;
    save_tries(directory, tries)
}

/// The owner's reset: no tries counted, no pause.
pub fn reset_installed_tries() -> io::Result<()> {
    reset_in(&sibling::create_channel_directory()?)
}

fn reset_in(directory: &Path) -> io::Result<()> {
    let _lock = lock_tries(directory)?;
    remove(directory, TRIES_FILE_NAME)
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

fn unhex(text: &str) -> Option<Zeroizing<Vec<u8>>> {
    if !text.len().is_multiple_of(2)
        || !text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    let mut bytes = Zeroizing::new(Vec::with_capacity(text.len() / 2));
    for at in 0..text.len() / 2 {
        bytes.push(u8::from_str_radix(&text[at * 2..at * 2 + 2], 16).ok()?);
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lan::sibling::PrivateTestDirectory;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    #[test]
    fn a_saved_password_reads_back_and_a_damaged_one_is_unreadable() {
        let directory = PrivateTestDirectory::new();
        assert!(matches!(read_in(directory.path()), PasswordSetting::None));
        write_in(directory.path(), &[1, 2, 3], &[4, 5]).unwrap();
        match read_in(directory.path()) {
            PasswordSetting::Set(saved) => {
                assert_eq!(*saved.setup, [1, 2, 3]);
                assert_eq!(saved.record, [4, 5]);
            }
            _ => panic!("not read back"),
        }
        for damaged in [
            &b"not json"[..],
            br#"{"schema_version":2,"setup":"01","record":"02"}"#,
            br#"{"schema_version":1,"setup":"0g","record":"02"}"#,
            br#"{"schema_version":1,"setup":"","record":"02"}"#,
            br#"{"schema_version":1,"setup":"01"}"#,
        ] {
            sibling::replace(directory.path(), FILE_NAME, damaged).unwrap();
            assert!(matches!(
                read_in(directory.path()),
                PasswordSetting::Unreadable
            ));
        }
    }

    /// Five tries in a row pause the password for 15 minutes, the next five for 30; a pause ends
    /// by itself, and the right password forgets the tries but not the pauses.
    #[test]
    fn five_wrong_tries_pause_the_password_and_each_pause_is_twice_the_last() {
        let directory = PrivateTestDirectory::new();
        let path = directory.path();
        for _ in 0..TRIES {
            assert_eq!(begin_in(path, at(1000)).unwrap(), TryVerdict::Counted);
        }
        assert_eq!(
            begin_in(path, at(1001)).unwrap(),
            TryVerdict::Paused(at(1001 + 900))
        );
        assert_eq!(
            begin_in(path, at(1001 + 899)).unwrap(),
            TryVerdict::Paused(at(1901))
        );
        assert_eq!(begin_in(path, at(1901)).unwrap(), TryVerdict::Counted);
        for _ in 1..TRIES {
            begin_in(path, at(1901)).unwrap();
        }
        assert_eq!(
            begin_in(path, at(2000)).unwrap(),
            TryVerdict::Paused(at(2000 + 1800))
        );
        // The right password after the pause forgets the tries, not the pauses.
        assert_eq!(begin_in(path, at(3800)).unwrap(), TryVerdict::Counted);
        let mut tries = tries_in(path).unwrap();
        tries.failures = 0;
        save_tries(path, tries).unwrap();
        assert_eq!(tries_in(path).unwrap().pauses, 2);
        reset_in(path).unwrap();
        assert_eq!(tries_in(path).unwrap(), Tries::default());
    }

    /// The right password forgets the tries counted since the last pause and keeps the pauses;
    /// a wrong one that reaches the limit starts the pause at once; and a try refused while
    /// paused leaves the file as it was, so an owner's reset made meanwhile stands.
    #[test]
    fn the_saved_count_follows_each_answer_and_a_paused_try_rewrites_nothing() {
        let directory = PrivateTestDirectory::new();
        let path = directory.path();
        let now = UNIX_EPOCH + Duration::from_secs(1_000_000);
        for _ in 0..3 {
            assert_eq!(begin_in(path, now).unwrap(), TryVerdict::Counted);
        }
        succeeded_in(path).unwrap();
        assert_eq!(tries_in(path).unwrap().failures, 0);
        for _ in 0..TRIES {
            assert_eq!(begin_in(path, now).unwrap(), TryVerdict::Counted);
        }
        failed_in(path, now).unwrap();
        let paused = tries_in(path).unwrap();
        assert!(paused.paused_at(now).is_some(), "{paused:?}");
        assert_eq!(paused.pauses, 1);
        succeeded_in(path).unwrap();
        assert_eq!(
            tries_in(path).unwrap(),
            paused,
            "a right password keeps the pauses"
        );

        let file = path.join(TRIES_FILE_NAME);
        let saved = std::fs::read(&file).unwrap();
        let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
        assert!(matches!(
            begin_in(path, now).unwrap(),
            TryVerdict::Paused(_)
        ));
        assert_eq!(std::fs::read(&file).unwrap(), saved);
        assert_eq!(
            std::fs::metadata(&file).unwrap().modified().unwrap(),
            modified,
            "a paused try saves nothing"
        );
        reset_in(path).unwrap();
        assert_eq!(begin_in(path, now).unwrap(), TryVerdict::Counted);
    }

    /// A count that cannot be read answers no try.
    #[test]
    fn a_count_that_cannot_be_read_takes_no_try() {
        let directory = PrivateTestDirectory::new();
        sibling::replace(directory.path(), TRIES_FILE_NAME, b"{}").unwrap();
        assert!(begin_in(directory.path(), at(1)).is_err());
    }

    #[test]
    fn the_longest_pause_is_bounded() {
        let mut tries = Tries {
            failures: TRIES,
            pauses: u32::MAX,
            paused_until: 0,
        };
        tries.settle(10);
        assert_eq!(
            tries.paused_until,
            10 + (FIRST_PAUSE.as_secs() << MOST_PAUSES)
        );
        // Far-future paused_until on disk is clamped to MAX_PAUSE ahead of now on read.
        let now = at(1_000_000);
        let far_future = Tries {
            failures: 0,
            pauses: 1,
            paused_until: u64::MAX,
        };
        assert_eq!(far_future.paused_at(now), Some(now + MAX_PAUSE));
    }

    #[test]
    fn concurrent_begin_in_counts_without_lost_updates() {
        let directory = PrivateTestDirectory::new();
        let path = directory.path();
        let now = at(1_000_000);
        let counted = std::sync::atomic::AtomicU32::new(0);
        let paused = std::sync::atomic::AtomicU32::new(0);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| match begin_in(path, now).unwrap() {
                    TryVerdict::Counted => {
                        counted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    TryVerdict::Paused(_) => {
                        paused.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                });
            }
        });
        assert_eq!(counted.load(std::sync::atomic::Ordering::Relaxed), TRIES);
        assert_eq!(paused.load(std::sync::atomic::Ordering::Relaxed), 8 - TRIES);
    }
}
