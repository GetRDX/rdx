//! The owner's persisted choice to offer LAN hosting, shared by every host launch path.
//!
//! The setting lives beside, not inside, the protected LAN store so that reading it never
//! opens pairing storage. A missing file keeps the default. A file that holds no setting this
//! program saved, or lacks the protection the setting needs, keeps LAN off. A read that the
//! system failed says nothing of the setting, and the next read may find it.
//!
//! A macOS host and a Windows host read the setting again every second while they run and
//! go by what they read, however they were started. The Linux host does not read it.
//!
//! On Windows the file carries the store's own protection, and so do the channel directory
//! and the folder above it: the setting is read only where no other account could have
//! written it or put it there, and is invalid anywhere else. The store makes those
//! directories its own way, so a save goes through the store's path to them.
use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};

const FILE_NAME: &str = "lan-hosting.json";
const SCHEMA_VERSION: u8 = 1;
const LIMIT: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LanHosting {
    Enabled,
    Disabled,
    /// The system failed the read: the file was in use, the read took too long, or another
    /// error of the system or the disk came between. This read says nothing of the setting,
    /// and the next one may find it. Hosts keep LAN off once such reads go on.
    Unreadable(ReadFailure),
    /// The file was read and is no setting to go by: it holds what this program never
    /// saved, or it lacks the protection the setting needs. It stays so until the setting
    /// is saved again, so hosts keep LAN off at once.
    Invalid(Invalidity),
}
impl LanHosting {
    pub fn allows_lan(self) -> bool {
        self == Self::Enabled
    }
}

/// How the system failed a read of the setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadFailure {
    /// The file was in use, or the system let the read go undone for now.
    Busy,
    /// The system did not answer in time.
    TimedOut,
    /// Another failure of the system or the disk.
    Io,
}

impl ReadFailure {
    /// The failure in a word or two, for a host's own output. It names no path.
    pub fn word(self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::TimedOut => "timed out",
            Self::Io => "i/o error",
        }
    }
}

/// What is wrong with a setting file that was read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Invalidity {
    /// It holds no setting this program saved: no JSON of one, more than one could be, a
    /// link, or no plain file at all.
    Damaged,
    /// It is a setting of a schema this version does not know.
    ForeignSchema,
    /// The file, or a directory it is in, lacks the protection the setting needs.
    Unprotected,
}

impl Invalidity {
    /// What is wrong in a word or two, for a host's own output. It names no path.
    pub fn word(self) -> &'static str {
        match self {
            Self::Damaged => "damaged",
            Self::ForeignSchema => "foreign schema",
            Self::Unprotected => "unprotected",
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    schema_version: u8,
    enabled: bool,
}

/// Only the schema of a saved setting, whatever else it holds.
#[derive(Deserialize)]
struct Schema {
    schema_version: u8,
}

/// The installed channel's LAN hosting setting.
pub fn installed() -> LanHosting {
    match SettingFile::installed() {
        Ok(file) => file.read(),
        Err(error) => failed(&error),
    }
}

/// Persists the installed channel's LAN hosting setting for every later host start, and for
/// the host that runs and follows it.
pub fn set_installed(enabled: bool) -> io::Result<()> {
    let directory = super::sibling::create_channel_directory()?;
    write(&directory.join(FILE_NAME), enabled)
}

/// The file that holds the installed channel's setting, for a host that reads the setting
/// over and over. Finding the file asks the system for the account's home, which can take
/// long or fail while the system is busy, and where the file is does not change while a
/// process runs. Such a host therefore finds it once and reads it from then on.
pub struct SettingFile(PathBuf);

impl SettingFile {
    pub fn installed() -> io::Result<Self> {
        let root = rdx_control::installed_lan_root()?;
        let channel = root.parent().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "LAN storage has no parent")
        })?;
        Ok(Self(channel.join(FILE_NAME)))
    }

    /// The setting as the file says it now.
    pub fn read(&self) -> LanHosting {
        read(&self.0)
    }
}

fn read(path: &Path) -> LanHosting {
    let bytes = match saved(path) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return LanHosting::Enabled,
        Err(error) => return failed(&error),
    };
    match serde_json::from_slice::<Document>(&bytes) {
        Ok(Document {
            schema_version: SCHEMA_VERSION,
            enabled,
        }) => {
            if enabled {
                LanHosting::Enabled
            } else {
                LanHosting::Disabled
            }
        }
        _ if is_foreign_schema(&bytes) => LanHosting::Invalid(Invalidity::ForeignSchema),
        _ => LanHosting::Invalid(Invalidity::Damaged),
    }
}

fn is_foreign_schema(bytes: &[u8]) -> bool {
    serde_json::from_slice::<Schema>(bytes)
        .is_ok_and(|saved| saved.schema_version != SCHEMA_VERSION)
}

/// What a read that ended in `error` gave. Whatever says that the file, or its protection,
/// is wrong makes the setting invalid, and every other failure is one of the system's.
fn failed(error: &io::Error) -> LanHosting {
    use super::StoreError;
    use io::ErrorKind::{
        Interrupted, InvalidData, IsADirectory, NotADirectory, PermissionDenied, ResourceBusy,
        TimedOut, WouldBlock,
    };
    use Invalidity::{Damaged, Unprotected};
    // A Windows read names the store's own failure in the error it gives back. It gives the
    // file's damage and its protection as the kinds asked first here.
    let store = error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<StoreError>());
    match (error.kind(), store) {
        (InvalidData | NotADirectory | IsADirectory, _) => LanHosting::Invalid(Damaged),
        _ if is_link(error) => LanHosting::Invalid(Damaged),
        (PermissionDenied, _) => LanHosting::Invalid(Unprotected),
        (TimedOut, _) | (_, Some(StoreError::Timeout)) => {
            LanHosting::Unreadable(ReadFailure::TimedOut)
        }
        (WouldBlock | ResourceBusy | Interrupted, _) | (_, Some(StoreError::Busy)) => {
            LanHosting::Unreadable(ReadFailure::Busy)
        }
        _ => LanHosting::Unreadable(ReadFailure::Io),
    }
}

/// Whether the read found a link where the file is, which it does not follow.
#[cfg(unix)]
fn is_link(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::ELOOP)
}

/// A Windows read finds a link to be no plain file, which it says as the store's own.
#[cfg(windows)]
fn is_link(_error: &io::Error) -> bool {
    false
}

fn directory_of(path: &Path) -> io::Result<&Path> {
    path.parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "setting has no parent"))
}

/// What the file holds, or None when there is none, or no channel directory to hold one. A
/// file or a directory without private protection is an error: the setting decides whether a
/// host listens on this network, so it is taken only from where no other account could have
/// written it.
fn saved(path: &Path) -> io::Result<Option<Vec<u8>>> {
    super::sibling::read_private(directory_of(path)?, FILE_NAME, LIMIT)
}

/// Replaces the setting in one step, under private directory protection and serialized saves,
/// so that a host never reads a partial file.
fn write(path: &Path, enabled: bool) -> io::Result<()> {
    let bytes = serde_json::to_vec(&Document {
        schema_version: SCHEMA_VERSION,
        enabled,
    })?;
    super::sibling::replace(directory_of(path)?, FILE_NAME, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lan::sibling::PrivateTestDirectory;
    #[cfg(unix)]
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

    /// A host reads the setting each second while a command saves it again. A read that met
    /// a save midway and took it for no setting would turn LAN hosting on, and one that
    /// could not read it would turn LAN hosting off and end the session that joined there.
    #[test]
    fn a_setting_read_while_it_is_saved_again_is_the_saved_choice() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let directory = PrivateTestDirectory::new();
        let path = directory.path().join(FILE_NAME);
        write(&path, false).unwrap();
        let is_saving = AtomicBool::new(true);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let saved = (0..50).try_for_each(|_| write(&path, false));
                is_saving.store(false, Ordering::Release);
                saved.expect("a save beside a read failed");
            });
            while is_saving.load(Ordering::Acquire) {
                assert_eq!(read(&path), LanHosting::Disabled);
            }
        });
    }

    #[cfg(windows)]
    #[test]
    fn a_missing_setting_keeps_lan_on_and_saved_choices_round_trip_under_protection() {
        let place = crate::lan::store::ProtectedTestRoot::new();
        let channel = place.root().parent().unwrap().to_path_buf();
        let path = channel.join(FILE_NAME);
        assert_eq!(read(&path), LanHosting::Enabled);
        // A computer on which RDX never ran has no channel directory either.
        let nowhere = channel.join("missing").join(FILE_NAME);
        assert_eq!(read(&nowhere), LanHosting::Enabled);
        write(&path, false).unwrap();
        assert_eq!(read(&path), LanHosting::Disabled);
        write(&path, true).unwrap();
        assert_eq!(read(&path), LanHosting::Enabled);
        // The same bytes as on the other systems: one build of the command saves what a
        // host of another build reads.
        let saved = std::fs::read(&path).unwrap();
        assert_eq!(saved, br#"{"schema_version":1,"enabled":true}"#);
    }

    /// The file says whether a host listens on this network, so only one that this program
    /// saved, under the store's own protection, is gone by. Each of these is so until the
    /// setting is saved again: none is a read that the system failed for a moment.
    #[cfg(windows)]
    #[test]
    fn a_setting_that_is_damaged_or_unprotected_keeps_lan_off() {
        use Invalidity::{Damaged, ForeignSchema, Unprotected};
        let place = crate::lan::store::ProtectedTestRoot::new();
        let channel = place.root().parent().unwrap().to_path_buf();
        let path = channel.join(FILE_NAME);
        for (damaged, kind) in [
            (&b"not json"[..], Damaged),
            (br#"{"schema_version":2,"enabled":true}"#, ForeignSchema),
            (br#"{"schema_version":1,"enabled":true,"extra":1}"#, Damaged),
            (&[b' '; LIMIT + 1], Damaged),
        ] {
            crate::lan::sibling::replace(&channel, FILE_NAME, damaged).unwrap();
            assert_eq!(read(&path), LanHosting::Invalid(kind));
        }
        // What a save would have written, in a file that lets every other account in.
        std::fs::remove_file(&path).unwrap();
        place.save_open_to_all(FILE_NAME, br#"{"schema_version":1,"enabled":true}"#);
        assert_eq!(read(&path), LanHosting::Invalid(Unprotected));
    }

    #[cfg(unix)]
    struct Root(PathBuf);
    #[cfg(unix)]
    impl Root {
        fn new() -> Self {
            let suffix = u128::from_ne_bytes(crate::lan::random().unwrap());
            let path = std::env::temp_dir().join(format!("rdx-lan-hosting-{suffix:x}"));
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .unwrap();
            Self(path)
        }
    }
    #[cfg(unix)]
    impl Drop for Root {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn missing_setting_keeps_lan_on_and_saved_choices_round_trip() {
        let root = Root::new();
        let channel = root.0.join("development");
        let path = channel.join(FILE_NAME);
        assert_eq!(read(&path), LanHosting::Enabled);
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&channel)
            .unwrap();
        write(&path, false).unwrap();
        assert_eq!(read(&path), LanHosting::Disabled);
        write(&path, true).unwrap();
        assert_eq!(read(&path), LanHosting::Enabled);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
    }

    /// A file that holds no setting this program saved stays so until the setting is saved
    /// again, so it is no read that the system failed for a moment: a host goes by it at
    /// once.
    #[cfg(unix)]
    #[test]
    fn a_setting_that_is_damaged_or_of_another_schema_is_invalid() {
        use Invalidity::{Damaged, ForeignSchema};
        let root = Root::new();
        let path = root.0.join(FILE_NAME);
        for (invalid, kind) in [
            (&b"not json"[..], Damaged),
            (br#"{"schema_version":2,"enabled":true}"#, ForeignSchema),
            (br#"{"schema_version":1,"enabled":true,"extra":1}"#, Damaged),
            (&[b' '; 5000], Damaged),
        ] {
            crate::lan::sibling::replace(&root.0, FILE_NAME, invalid).unwrap();
            assert_eq!(read(&path), LanHosting::Invalid(kind));
        }
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(root.0.join("elsewhere"), &path).unwrap();
        assert_eq!(read(&path), LanHosting::Invalid(Damaged));
    }

    /// A file or directory whose permissions or link count allow another account to tamper with
    /// the setting is rejected as unprotected, and concurrent saves from one process serialize.
    #[cfg(unix)]
    #[test]
    fn a_setting_this_account_may_not_read_is_unprotected() {
        use std::os::unix::fs::PermissionsExt;
        let root = Root::new();
        let path = root.0.join(FILE_NAME);
        write(&path, true).unwrap();
        // Unreadable file.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert_eq!(read(&path), LanHosting::Invalid(Invalidity::Unprotected));
        // Group-writable file.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o620)).unwrap();
        assert_eq!(read(&path), LanHosting::Invalid(Invalidity::Unprotected));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read(&path), LanHosting::Enabled);
        // Hardlink (`nlink > 1`).
        let hardlink = root.0.join("alias");
        std::fs::hard_link(&path, &hardlink).unwrap();
        assert_eq!(read(&path), LanHosting::Invalid(Invalidity::Unprotected));
        std::fs::remove_file(&hardlink).unwrap();
        // Permissive directory.
        std::fs::set_permissions(&root.0, std::fs::Permissions::from_mode(0o770)).unwrap();
        assert_eq!(read(&path), LanHosting::Invalid(Invalidity::Unprotected));
        assert!(write(&path, false).is_err());
        std::fs::set_permissions(&root.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        // Concurrent saves from the same process serialize without colliding on the temp file.
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..4)
                .map(|_| {
                    let path = path.clone();
                    scope.spawn(move || {
                        for _ in 0..20 {
                            write(&path, true).unwrap();
                        }
                    })
                })
                .collect();
            for handle in handles {
                handle.join().unwrap();
            }
        });
        assert_eq!(read(&path), LanHosting::Enabled);
    }

    /// A read that the system failed says nothing of the file, and the next read may find
    /// it. A test cannot have the system fail a read on purpose, so these are the errors
    /// such reads end in: the system's own codes on macOS and Linux, and what a Windows
    /// read of the file gives back. Whatever says the file or its protection is wrong is
    /// no such read.
    #[test]
    fn a_read_that_the_system_failed_is_unreadable_and_a_wrong_file_is_invalid() {
        use crate::lan::StoreError;
        use io::ErrorKind::{InvalidData, Other, PermissionDenied};
        use Invalidity::{Damaged, Unprotected};
        use ReadFailure::{Busy, Io, TimedOut};
        let windows = |kind, error| io::Error::new(kind, error);
        let cases = vec![
            (windows(Other, StoreError::Io), LanHosting::Unreadable(Io)),
            (
                windows(Other, StoreError::Busy),
                LanHosting::Unreadable(Busy),
            ),
            (
                windows(Other, StoreError::Timeout),
                LanHosting::Unreadable(TimedOut),
            ),
            (
                windows(PermissionDenied, StoreError::UnsafePath),
                LanHosting::Invalid(Unprotected),
            ),
            (
                windows(InvalidData, StoreError::Corrupt),
                LanHosting::Invalid(Damaged),
            ),
        ];
        // The system's own codes exist only on macOS and Linux.
        #[cfg(unix)]
        let cases: Vec<_> = cases
            .into_iter()
            .chain(
                [
                    (libc::EIO, LanHosting::Unreadable(Io)),
                    (libc::EMFILE, LanHosting::Unreadable(Io)),
                    (libc::EINTR, LanHosting::Unreadable(Busy)),
                    (libc::EAGAIN, LanHosting::Unreadable(Busy)),
                    (libc::EBUSY, LanHosting::Unreadable(Busy)),
                    (libc::ETIMEDOUT, LanHosting::Unreadable(TimedOut)),
                    (libc::EACCES, LanHosting::Invalid(Unprotected)),
                    (libc::ELOOP, LanHosting::Invalid(Damaged)),
                    (libc::ENOTDIR, LanHosting::Invalid(Damaged)),
                ]
                .map(|(code, expected)| (io::Error::from_raw_os_error(code), expected)),
            )
            .collect();
        for (error, expected) in cases {
            assert_eq!(failed(&error), expected, "{error:?}");
        }
    }

    /// A host that follows the setting while it runs reads it over and over. Opening a FIFO
    /// waits for whoever writes to it, and a host that waited there would stop answering.
    #[cfg(unix)]
    #[test]
    fn a_setting_that_is_no_plain_file_keeps_lan_off_without_being_waited_for() {
        let root = Root::new();
        let path = root.0.join(FILE_NAME);
        let name = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let (answer, answered) = std::sync::mpsc::channel();
        let reading = path.clone();
        std::thread::spawn(move || answer.send(read(&reading)));
        let waited = std::time::Duration::from_secs(5);
        let setting = answered.recv_timeout(waited);
        // Opening the other end lets go a read that did wait, so its thread ends with the test.
        let other_end = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path);
        drop(other_end);
        assert_eq!(setting, Ok(LanHosting::Invalid(Invalidity::Damaged)));
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert_eq!(read(&path), LanHosting::Invalid(Invalidity::Damaged));
    }
}
