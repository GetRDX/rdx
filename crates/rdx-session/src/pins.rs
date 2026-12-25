//! The key a viewer pins for each host it reaches over Tailscale (`docs/session-signaling.md`,
//! "The key a viewer pins for each host").
//!
//! Tailscale identifies a computer, not the program at a port, so a viewer's own check of a
//! host names the host's node whoever holds the host's address and port on that computer. A
//! host signs its acceptances with its long-term key, and a viewer pins that key by the node
//! its own check verified: the first signed acceptance from a node pins the key it carried,
//! and from then on only that key's signature stands for the node. A pin lets nobody in
//! anywhere: it decides only whether this viewer believes the computer it reached.
//!
//! A viewer that knows the installed location (the `installed-paths` feature: the CLI, the
//! host, the bridge, the RDX app and the agent's driver) keeps its pins in
//! `tailscale-host-keys.json` beside the LAN store, in the channel directory, this user's alone
//! and read only where no other user could have written it, and changed by one process at a
//! time. A run that `RDX_STATE_DIR` isolates reads that file and keeps the pins it makes in
//! memory. Any other build (the viewer core alone, as the phone builds it) keeps them in memory
//! for as long as it runs.
use crate::{Error, HostKey};
use std::io;
use std::{collections::BTreeMap, sync::Mutex};
use std::{future::Future, pin::Pin, sync::Arc};
use tokio::time::Instant;

/// The most hosts one computer pins. A host past it is believed as one with no pin.
pub(crate) const MAX_HOSTS: usize = 1024;

/// What a question to the pins comes to, once it is answered.
pub(crate) type Answered<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The keys this computer pinned, each for the stable node identifier of a host it reaches
/// over Tailscale. Admission asks them as one thing, whether this build keeps a file or keeps
/// them in memory; the methods return boxed futures so that they can be asked through `dyn`.
pub(crate) trait Pins: Send + Sync {
    /// The key pinned for `node`, or None where it has none. Where that cannot be told, as of
    /// a file that is there and cannot be read, no host is believed: [`Error::TargetMismatch`].
    fn pinned<'a>(&'a self, node: &'a str) -> Answered<'a, Result<Option<HostKey>, Error>>;
    /// Pins `key` for `node`, unless a key is pinned for it already or there is no room. A
    /// pin that cannot be saved by `until` is left: the next signed acceptance pins it.
    fn pin<'a>(&'a self, node: &'a str, key: HostKey, until: Instant) -> Answered<'a, ()>;
    /// Clears the pin of `node`, as `rdx devices forget-key` does: the next signed acceptance
    /// from it pins the key it carries. It reads and saves on the caller's thread.
    fn forget(&self, node: &str) -> Result<Forgot, NotForgotten>;
    /// Whether these pins can be read, by which a refusal of a host as another says what to
    /// do. It reads on the caller's thread.
    fn kept(&self) -> Kept;
    /// Whether a key is pinned for `node`, by which a refusal of a host as another tells a
    /// refusal by its key from one by its node. An error where that cannot be told. It reads
    /// on the caller's thread.
    fn holds(&self, node: &str) -> io::Result<bool>;
}

/// What clearing one host's pin did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Forgot {
    /// Its pin is gone, and the next signed acceptance from it pins the key it carries.
    Forgotten,
    /// No key was pinned for it.
    NotSaved,
    /// The file could not be read, so it was replaced with one that pins no host.
    AllForgotten,
}

/// Why a host's pin was not cleared ([`forget_kept`]).
#[derive(Debug)]
pub enum NotForgotten {
    /// A run that `RDX_STATE_DIR` isolates believes the installed pins and changes none of
    /// them, as `rdx devices forget-key` refuses there.
    Isolated,
    /// The installed file could not be changed, as in a folder that another user could write
    /// to, where nothing is saved.
    Failed(io::Error),
}

/// Whether this computer's pins can be read, by which a refusal of a host as another says
/// what to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kept {
    /// They can be read, or there are none yet.
    Readable,
    /// The file cannot be read, and believes no host. `rdx devices forget-key` replaces
    /// it with one that pins none.
    Unreadable,
    /// The folder that holds them cannot be found, or another user of this computer could
    /// have written in it: nothing there is read, and nothing can be saved there, so
    /// forgetting a key mends nothing.
    Unprotected,
}

/// Whether the pins this run believes can be read: the installed file's where this build
/// keeps one, also in a run that `RDX_STATE_DIR` isolates, which believes that file. Pins kept
/// in memory can always be read. It reads the file on the caller's thread.
pub fn kept() -> Kept {
    installed().kept()
}

/// Clears the pin of `node` where this run keeps it, as `rdx devices forget-key` does: in the
/// installed file where this build keeps one, and otherwise in this process's memory. A run
/// that `RDX_STATE_DIR` isolates changes no pin ([`NotForgotten::Isolated`]). It reads and
/// saves the file on the caller's thread, waiting a few seconds at most for another change of
/// it to end.
pub fn forget_kept(node: &str) -> Result<Forgot, NotForgotten> {
    installed().forget(node)
}

/// Whether a key is pinned for `node` in the pins this run believes: the installed file's
/// where this build keeps one, also in a run that `RDX_STATE_DIR` isolates, beside those it
/// keeps in memory. An error where that cannot be told. It reads the file on the caller's
/// thread.
pub fn holds_kept(node: &str) -> io::Result<bool> {
    installed().holds(node)
}

/// The pins of this computer: the installed file where this build keeps one, and otherwise
/// the one set this process keeps in memory for as long as it runs.
pub(crate) fn installed() -> Arc<dyn Pins> {
    #[cfg(all(
        feature = "installed-paths",
        any(target_os = "macos", target_os = "linux", target_os = "windows")
    ))]
    {
        // A run that `RDX_STATE_DIR` isolates changes no file of the installed RDX, as for
        // every file beside the store, and still believes the hosts this computer pinned.
        if std::env::var_os("RDX_STATE_DIR").is_some() {
            static ISOLATED: std::sync::OnceLock<Arc<Isolated>> = std::sync::OnceLock::new();
            let isolated = ISOLATED.get_or_init(|| {
                Arc::new(Isolated {
                    saved: Arc::new(file::Installed),
                    made: Remembered::default(),
                })
            });
            return isolated.clone();
        }
        Arc::new(file::Installed)
    }
    #[cfg(not(all(
        feature = "installed-paths",
        any(target_os = "macos", target_os = "linux", target_os = "windows")
    )))]
    {
        static PROCESS: std::sync::OnceLock<Arc<Remembered>> = std::sync::OnceLock::new();
        PROCESS.get_or_init(Arc::default).clone()
    }
}

/// Pins kept in this process's memory alone: for a build that keeps no file, the pins a run
/// that `RDX_STATE_DIR` isolates makes, and this crate's own tests, which never write the
/// installed file.
#[derive(Default)]
pub(crate) struct Remembered(Mutex<BTreeMap<String, HostKey>>);

impl Remembered {
    /// What is under the lock is changed by one insert or one remove, which leaves it whole
    /// if either panics, so a poisoned one is still good.
    fn held(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, HostKey>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Pins for Remembered {
    fn pinned<'a>(&'a self, node: &'a str) -> Answered<'a, Result<Option<HostKey>, Error>> {
        let pinned = self.held().get(node).copied();
        Box::pin(async move { Ok(pinned) })
    }

    fn pin<'a>(&'a self, node: &'a str, key: HostKey, _until: Instant) -> Answered<'a, ()> {
        let mut held = self.held();
        if held.len() < MAX_HOSTS {
            held.entry(node.to_owned()).or_insert(key);
        }
        Box::pin(async {})
    }

    fn forget(&self, node: &str) -> Result<Forgot, NotForgotten> {
        Ok(match self.held().remove(node) {
            Some(_) => Forgot::Forgotten,
            None => Forgot::NotSaved,
        })
    }

    /// What is in memory can always be read.
    fn kept(&self) -> Kept {
        Kept::Readable
    }

    fn holds(&self, node: &str) -> io::Result<bool> {
        Ok(self.held().contains_key(node))
    }
}

/// The pins of a run that `RDX_STATE_DIR` isolates: those `saved` holds, which it believes, and
/// those it makes, which it keeps in memory alone.
#[cfg(any(
    test,
    all(
        feature = "installed-paths",
        any(target_os = "macos", target_os = "linux", target_os = "windows")
    )
))]
struct Isolated {
    saved: Arc<dyn Pins>,
    made: Remembered,
}

#[cfg(any(
    test,
    all(
        feature = "installed-paths",
        any(target_os = "macos", target_os = "linux", target_os = "windows")
    )
))]
impl Pins for Isolated {
    fn pinned<'a>(&'a self, node: &'a str) -> Answered<'a, Result<Option<HostKey>, Error>> {
        Box::pin(async move {
            match self.saved.pinned(node).await? {
                Some(key) => Ok(Some(key)),
                None => self.made.pinned(node).await,
            }
        })
    }

    fn pin<'a>(&'a self, node: &'a str, key: HostKey, until: Instant) -> Answered<'a, ()> {
        self.made.pin(node, key, until)
    }

    /// The saved pins are the installed RDX's, and this run keeps the ones it makes only so
    /// as not to save them: it clears neither.
    fn forget(&self, _node: &str) -> Result<Forgot, NotForgotten> {
        Err(NotForgotten::Isolated)
    }

    /// It believes the saved pins, so they say whether it can.
    fn kept(&self) -> Kept {
        self.saved.kept()
    }

    /// It believes the saved pins first, as it is asked, and then those it made.
    fn holds(&self, node: &str) -> io::Result<bool> {
        Ok(self.saved.holds(node)? || self.made.holds(node)?)
    }
}

#[cfg(all(
    feature = "installed-paths",
    any(target_os = "macos", target_os = "linux", target_os = "windows")
))]
pub use file::{forget, is_pinned};

/// The installed file of pins.
#[cfg(all(
    feature = "installed-paths",
    any(target_os = "macos", target_os = "linux", target_os = "windows")
))]
mod file {
    use super::{Answered, Forgot, HostKey, Kept, NotForgotten, Pins, MAX_HOSTS};
    use crate::Error;
    use base64::{engine::general_purpose::STANDARD, Engine};
    use rdx_protocol::qr_invitation::validate_host_key;
    use serde::{Deserialize, Serialize};
    use std::collections::BTreeMap;
    use std::io;
    use std::path::Path;
    use std::sync::{Mutex, MutexGuard, PoisonError};
    use std::time::Duration;
    use tokio::time::Instant;

    pub(crate) const FILE_NAME: &str = "tailscale-host-keys.json";
    const SCHEMA_VERSION: u8 = 1;
    /// Room for the most hosts, each with the longest node identifier and its key's text.
    const LIMIT: usize = 512 * 1024;
    /// The lock beside the file that every change of it holds, of this process and every
    /// other: a change reads the file and saves it again, and two at once would each save over
    /// the other's, so that of two keys pinned for one host at once the second would stay.
    const LOCK_NAME: &str = "tailscale-host-keys.lock";
    /// A name nothing is saved as, read only to ask whether the directory is one where the
    /// file could be saved: a read refuses such a directory also where it holds no such file.
    const UNSAVED_NAME: &str = "tailscale-host-keys.unsaved";
    /// How long `rdx devices forget-key` waits for another change of the file to end.
    const FORGET_WAIT: Duration = Duration::from_secs(10);
    /// How often a change looks again whether another one ended.
    const LOCK_RETRY: Duration = Duration::from_millis(5);

    /// Held for the whole of a change in this process, beside the lock that keeps changes of
    /// different processes apart.
    static CHANGING: Mutex<()> = Mutex::new(());

    /// The lock guards no value, so a poisoned one is still good.
    fn turn() -> MutexGuard<'static, ()> {
        CHANGING.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The installed channel's file. Admission's questions read and save it away from the
    /// thread that asks; `forget` and `kept` do so on the caller's thread.
    pub(super) struct Installed;

    impl Pins for Installed {
        fn pinned<'a>(&'a self, node: &'a str) -> Answered<'a, Result<Option<HostKey>, Error>> {
            let node = node.to_owned();
            Box::pin(async move {
                let read = tokio::task::spawn_blocking(move || believed(&node)).await;
                read.map_err(|_| Error::TargetMismatch)?
            })
        }

        fn pin<'a>(&'a self, node: &'a str, key: HostKey, until: Instant) -> Answered<'a, ()> {
            let node = node.to_owned();
            Box::pin(async move {
                let waited = until.into_std();
                let save = tokio::task::spawn_blocking(move || pin(&node, key, waited));
                // A save still going then goes on by itself, and never replaces a pin.
                let _ = tokio::time::timeout_at(until, save).await;
            })
        }

        fn forget(&self, node: &str) -> Result<Forgot, NotForgotten> {
            forget(node).map_err(NotForgotten::Failed)
        }

        fn kept(&self) -> Kept {
            kept()
        }

        fn holds(&self, node: &str) -> io::Result<bool> {
            is_pinned(node)
        }
    }

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Document {
        schema_version: u8,
        /// Each host's stable node identifier, and standard base64 of its key's 44-byte
        /// SubjectPublicKeyInfo form.
        hosts: BTreeMap<String, String>,
    }

    /// Whether the installed file can be read, and if not whether forgetting can mend it.
    fn kept() -> Kept {
        match crate::lan::sibling::channel_directory() {
            Ok(directory) => kept_in(&directory),
            Err(_) => Kept::Unprotected,
        }
    }

    fn kept_in(directory: &Path) -> Kept {
        if read_in(directory).is_ok() {
            return Kept::Readable;
        }
        match crate::lan::sibling::read_private(directory, UNSAVED_NAME, 0) {
            Ok(_) => Kept::Unreadable,
            Err(_) => Kept::Unprotected,
        }
    }

    /// Whether a key is pinned for `node` in the installed file. An error where the file
    /// cannot be read.
    pub fn is_pinned(node: &str) -> io::Result<bool> {
        pinned(node).map(|key| key.is_some())
    }

    /// Clears the pin of `node` in the installed file. A file that is there and cannot be
    /// read, whatever the reason, believes no host, so it is replaced with one that pins none,
    /// which [`Forgot::AllForgotten`] says. An error where that cannot be saved, as in a
    /// directory that others could write to, where nothing is saved.
    pub fn forget(node: &str) -> io::Result<Forgot> {
        forget_in(&crate::lan::sibling::channel_directory()?, node)
    }

    fn pinned(node: &str) -> io::Result<Option<HostKey>> {
        let directory = crate::lan::sibling::channel_directory()?;
        Ok(read_in(&directory)?.get(node).copied())
    }

    /// The key pinned for `node` in the installed file, as admission believes it.
    fn believed(node: &str) -> Result<Option<HostKey>, Error> {
        let directory = crate::lan::sibling::channel_directory();
        believed_in(&directory.map_err(|_| Error::TargetMismatch)?, node)
    }

    /// The key pinned for `node` in `directory`'s file. Where that cannot be told, for whatever
    /// keeps the file from being read, no host is believed: [`Error::TargetMismatch`].
    fn believed_in(directory: &Path, node: &str) -> Result<Option<HostKey>, Error> {
        let hosts = read_in(directory).map_err(|_| Error::TargetMismatch)?;
        Ok(hosts.get(node).copied())
    }

    fn pin(node: &str, key: HostKey, until: std::time::Instant) -> io::Result<()> {
        let directory = crate::lan::sibling::create_channel_directory()?;
        pin_in(&directory, node, key, until).map(drop)
    }

    /// Holds, until what it gives is dropped, the lock beside `directory`'s file that every
    /// change of the file takes, waiting until `until` for one that holds it. None where there
    /// is no directory yet, in which nothing can be saved either. A link where the lock should
    /// be is refused.
    #[cfg(unix)]
    fn locked(directory: &Path, until: std::time::Instant) -> io::Result<Option<std::fs::File>> {
        use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
        let opened = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(directory.join(LOCK_NAME));
        let file = match opened {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        if !file.metadata()?.is_file() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        loop {
            // SAFETY: the descriptor is the open file's own and outlives the call.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(Some(file));
            }
            let error = io::Error::last_os_error();
            let is_held = matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            );
            if !is_held {
                return Err(error);
            }
            waited(until)?;
        }
    }

    /// The same with `LockFileEx`.
    #[cfg(windows)]
    fn locked(directory: &Path, until: std::time::Instant) -> io::Result<Option<std::fs::File>> {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::ERROR_LOCK_VIOLATION;
        use windows_sys::Win32::Storage::FileSystem::{
            LockFileEx, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
            LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
        };
        use windows_sys::Win32::System::IO::OVERLAPPED;
        let opened = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(directory.join(LOCK_NAME));
        let file = match opened {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() || (metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        loop {
            // SAFETY: a zeroed OVERLAPPED asks for the lock from offset 0; the handle is the
            // open file's own and outlives the call.
            let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
            let flags = LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY;
            let handle = file.as_raw_handle();
            if unsafe { LockFileEx(handle, flags, 0, 1, 0, &mut overlapped) } != 0 {
                return Ok(Some(file));
            }
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_LOCK_VIOLATION as i32) {
                return Err(error);
            }
            waited(until)?;
        }
    }

    /// Waits a moment before a lock is asked for again, or says it was not had by `until`.
    fn waited(until: std::time::Instant) -> io::Result<()> {
        if std::time::Instant::now() >= until {
            return Err(io::ErrorKind::TimedOut.into());
        }
        std::thread::sleep(LOCK_RETRY);
        Ok(())
    }

    fn read_in(directory: &Path) -> io::Result<BTreeMap<String, HostKey>> {
        // Read under the rule a save holds the directory to: a pin decides which computer
        // this viewer believes.
        match crate::lan::sibling::read_private(directory, FILE_NAME, LIMIT)? {
            None => Ok(BTreeMap::new()),
            Some(bytes) => parse(&bytes).ok_or_else(|| io::ErrorKind::InvalidData.into()),
        }
    }

    fn parse(bytes: &[u8]) -> Option<BTreeMap<String, HostKey>> {
        let document: Document = serde_json::from_slice(bytes).ok()?;
        if document.schema_version != SCHEMA_VERSION || document.hosts.len() > MAX_HOSTS {
            return None;
        }
        let mut hosts = BTreeMap::new();
        for (node, text) in document.hosts {
            crate::NodeId::try_from(node.clone()).ok()?;
            let key: HostKey = STANDARD.decode(text).ok()?.try_into().ok()?;
            if !validate_host_key(&key) {
                return None;
            }
            hosts.insert(node, key);
        }
        Some(hosts)
    }

    fn write_in(directory: &Path, hosts: &BTreeMap<String, HostKey>) -> io::Result<()> {
        let document = Document {
            schema_version: SCHEMA_VERSION,
            hosts: hosts
                .iter()
                .map(|(node, key)| (node.clone(), STANDARD.encode(key)))
                .collect(),
        };
        let bytes = serde_json::to_vec(&document).map_err(io::Error::from)?;
        crate::lan::sibling::replace(directory, FILE_NAME, &bytes)
    }

    /// Pins `key` for `node` in `directory`'s file, once no other change of it is going on, in
    /// this process or another, waiting until `until`. Whether it was saved: a host that has a
    /// pin keeps it, and one past [`MAX_HOSTS`] gets none. A file that cannot be read is left
    /// as it is.
    fn pin_in(
        directory: &Path,
        node: &str,
        key: HostKey,
        until: std::time::Instant,
    ) -> io::Result<bool> {
        let _turn = turn();
        let _held = locked(directory, until)?;
        let mut hosts = read_in(directory)?;
        if hosts.contains_key(node) || hosts.len() >= MAX_HOSTS {
            return Ok(false);
        }
        hosts.insert(node.to_owned(), key);
        write_in(directory, &hosts)?;
        Ok(true)
    }

    fn forget_in(directory: &Path, node: &str) -> io::Result<Forgot> {
        let _turn = turn();
        let _held = locked(directory, std::time::Instant::now() + FORGET_WAIT)?;
        let Ok(mut hosts) = read_in(directory) else {
            // The save holds the directory to the rule the read does, so nothing is saved
            // where a read would not believe it.
            write_in(directory, &BTreeMap::new())?;
            return Ok(Forgot::AllForgotten);
        };
        if hosts.remove(node).is_none() {
            return Ok(Forgot::NotSaved);
        }
        write_in(directory, &hosts)?;
        Ok(Forgot::Forgotten)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::lan::sibling::PrivateTestDirectory;
        use serde_json::json;

        /// An Ed25519 key in its 44-byte SubjectPublicKeyInfo form, its last byte `last`.
        fn key(last: u8) -> HostKey {
            let mut key = [0x66; 44];
            key[..12].copy_from_slice(&[0x30, 0x2a, 0x30, 5, 6, 3, 0x2b, 0x65, 0x70, 3, 0x21, 0]);
            key[43] = last;
            key
        }

        /// Later than any change in a test takes to wait for another.
        fn far() -> std::time::Instant {
            std::time::Instant::now() + Duration::from_secs(30)
        }

        fn saved(directory: &PrivateTestDirectory, document: serde_json::Value) {
            let bytes = serde_json::to_vec(&document).unwrap();
            // Saved as a pin is saved: on Windows a file written any other way is refused for
            // that alone, as an elevated process owns what it makes as Administrators.
            crate::lan::sibling::replace(directory.path(), FILE_NAME, &bytes).unwrap();
        }

        /// The first key saved for a host stays its pin: another key for the same host is
        /// not saved over it, whoever saves it, and forgetting the pin is what lets the next
        /// key be pinned. The file is what a viewer of another build reads.
        #[test]
        fn a_hosts_first_key_stays_its_pin_until_it_is_forgotten() {
            let directory = PrivateTestDirectory::new();
            let place = directory.path();
            assert!(read_in(place).unwrap().is_empty());
            assert!(pin_in(place, "node-fixture", key(1), far()).unwrap());
            assert!(!pin_in(place, "node-fixture", key(2), far()).unwrap());
            assert!(pin_in(place, "other-fixture", key(3), far()).unwrap());
            let pins = read_in(place).unwrap();
            assert_eq!(pins.get("node-fixture"), Some(&key(1)));
            assert_eq!(pins.get("other-fixture"), Some(&key(3)));
            let text = std::fs::read_to_string(place.join(FILE_NAME)).unwrap();
            let written: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(written["schema_version"], 1);
            assert_eq!(written["hosts"]["node-fixture"], STANDARD.encode(key(1)));

            assert_eq!(forget_in(place, "node-fixture").unwrap(), Forgot::Forgotten);
            assert_eq!(forget_in(place, "node-fixture").unwrap(), Forgot::NotSaved);
            assert!(pin_in(place, "node-fixture", key(2), far()).unwrap());
            let pins = read_in(place).unwrap();
            assert_eq!(pins.get("node-fixture"), Some(&key(2)));
            assert_eq!(pins.get("other-fixture"), Some(&key(3)));
        }

        /// A file is taken only as this build writes one. Anything else in its place is an
        /// error, which believes no host, and a pin saved meanwhile leaves it as it is.
        /// Forgetting a host over it replaces it with a file that pins none.
        #[test]
        fn a_file_this_program_did_not_write_believes_no_host_until_it_is_cleared() {
            let directory = PrivateTestDirectory::new();
            let place = directory.path();
            let good = STANDARD.encode(key(1));
            let mut foreign = key(1);
            foreign[3] ^= 1;
            let too_many: BTreeMap<String, String> = (0..=MAX_HOSTS)
                .map(|index| (format!("node-{index}"), good.clone()))
                .collect();
            for hostile in [
                json!({"schema_version": 2, "hosts": {"node-fixture": good}}),
                json!({"schema_version": 1, "hosts": {"not a node": good}}),
                json!({"schema_version": 1, "hosts": {"node-fixture": "not base64"}}),
                json!({"schema_version": 1, "hosts": {"node-fixture": STANDARD.encode(&key(1)[..43])}}),
                json!({"schema_version": 1, "hosts": {"node-fixture": STANDARD.encode(foreign)}}),
                json!({"schema_version": 1, "hosts": {"node-fixture": 7}}),
                json!({"schema_version": 1, "hosts": {}, "more": 1}),
                json!({"schema_version": 1, "hosts": too_many}),
                json!({"schema_version": 1}),
            ] {
                saved(&directory, hostile.clone());
                assert!(read_in(place).is_err(), "{hostile}");
                let before = std::fs::read(place.join(FILE_NAME)).unwrap();
                let pinned = pin_in(place, "node-fixture", key(1), far());
                assert!(pinned.is_err(), "{hostile}");
                assert_eq!(std::fs::read(place.join(FILE_NAME)).unwrap(), before);
            }
            assert_eq!(
                forget_in(place, "node-fixture").unwrap(),
                Forgot::AllForgotten
            );
            assert!(read_in(place).unwrap().is_empty());
        }

        /// A file refused for how it is kept, not for what it says, is cleared by forgetting
        /// too: otherwise no command would let this viewer believe any host again.
        #[cfg(unix)]
        #[test]
        fn a_file_that_others_could_change_is_cleared_by_forgetting() {
            use std::os::unix::fs::PermissionsExt;
            let directory = PrivateTestDirectory::new();
            let place = directory.path();
            saved(&directory, json!({"schema_version": 1, "hosts": {}}));
            let file = place.join(FILE_NAME);
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o666)).unwrap();
            assert!(read_in(place).is_err());
            assert_eq!(
                forget_in(place, "node-fixture").unwrap(),
                Forgot::AllForgotten
            );
            assert!(read_in(place).unwrap().is_empty());
        }

        /// A change of the file waits while another holds it, as another process's change does
        /// from an open of its own, and saves nothing until then: of two keys pinned for one
        /// host at once, the second reads the first and keeps it.
        #[test]
        fn a_pin_waits_while_another_change_holds_the_file() {
            let directory = PrivateTestDirectory::new();
            let place = directory.path();
            let held = locked(place, far())
                .unwrap()
                .expect("the directory is there");
            let now = std::time::Instant::now();
            let waited = pin_in(place, "node-fixture", key(1), now).unwrap_err();
            assert_eq!(waited.kind(), io::ErrorKind::TimedOut);
            assert!(read_in(place).unwrap().is_empty());
            let mut first = BTreeMap::new();
            first.insert("node-fixture".to_owned(), key(2));
            write_in(place, &first).unwrap();
            drop(held);
            assert!(!pin_in(place, "node-fixture", key(1), far()).unwrap());
            assert_eq!(read_in(place).unwrap().get("node-fixture"), Some(&key(2)));
        }

        /// Admission believes a host by its pin in a file it can read, and no host by a file
        /// it cannot, whatever keeps it from reading that file.
        #[test]
        fn a_file_that_cannot_be_read_believes_no_host() {
            let directory = PrivateTestDirectory::new();
            let place = directory.path();
            assert_eq!(believed_in(place, "node-fixture"), Ok(None));
            let pinned = json!({"node-fixture": STANDARD.encode(key(1))});
            saved(&directory, json!({"schema_version": 1, "hosts": pinned}));
            assert_eq!(believed_in(place, "node-fixture"), Ok(Some(key(1))));
            assert_eq!(believed_in(place, "other-fixture"), Ok(None));
            saved(&directory, json!({"schema_version": 2, "hosts": pinned}));
            let refused = Err(Error::TargetMismatch);
            assert_eq!(believed_in(place, "node-fixture"), refused);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                saved(&directory, json!({"schema_version": 1, "hosts": pinned}));
                let open = std::fs::Permissions::from_mode(0o666);
                std::fs::set_permissions(place.join(FILE_NAME), open).unwrap();
                assert_eq!(believed_in(place, "node-fixture"), refused);
            }
        }

        /// What keeps the pins from being read says whether forgetting a key mends it: a file
        /// that cannot be read is replaced, and a folder another user could write in takes no
        /// save at all.
        #[test]
        fn what_keeps_the_pins_unread_says_whether_forgetting_mends_it() {
            let directory = PrivateTestDirectory::new();
            let place = directory.path();
            assert_eq!(kept_in(place), Kept::Readable);
            saved(&directory, json!({"schema_version": 2, "hosts": {}}));
            assert_eq!(kept_in(place), Kept::Unreadable);
            assert_eq!(
                forget_in(place, "node-fixture").unwrap(),
                Forgot::AllForgotten
            );
            assert_eq!(kept_in(place), Kept::Readable);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = |mode| std::fs::Permissions::from_mode(mode);
                std::fs::set_permissions(place, mode(0o777)).unwrap();
                let kept = kept_in(place);
                let forgot = forget_in(place, "node-fixture");
                std::fs::set_permissions(place, mode(0o700)).unwrap();
                assert_eq!(kept, Kept::Unprotected);
                assert!(forgot.is_err(), "{forgot:?}");
            }
        }

        /// A computer pins at most so many hosts: one past them is believed as a host with no
        /// pin, and the pins it has stay.
        #[test]
        fn no_host_is_pinned_past_the_most_a_computer_keeps() {
            let directory = PrivateTestDirectory::new();
            let place = directory.path();
            let full: BTreeMap<String, String> = (0..MAX_HOSTS)
                .map(|index| (format!("node-{index}"), STANDARD.encode(key(1))))
                .collect();
            saved(&directory, json!({"schema_version": 1, "hosts": full}));
            assert!(!pin_in(place, "node-fixture", key(2), far()).unwrap());
            let pins = read_in(place).unwrap();
            assert_eq!(pins.len(), MAX_HOSTS);
            assert!(!pins.contains_key("node-fixture"));
        }

        #[cfg(unix)]
        #[test]
        fn a_symlink_or_fifo_in_the_lock_files_place_is_refused_without_blocking() {
            use std::{ffi::CString, os::unix::ffi::OsStrExt};
            let directory = PrivateTestDirectory::new();
            let place = directory.path();
            let lock = place.join(LOCK_NAME);
            let target = place.join("elsewhere");
            std::fs::write(&target, b"").unwrap();
            std::os::unix::fs::symlink(&target, &lock).unwrap();
            assert!(locked(place, far()).is_err());
            std::fs::remove_file(&lock).unwrap();
            let c_lock = CString::new(lock.as_os_str().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(c_lock.as_ptr(), 0o600) }, 0);
            let err = locked(place, far()).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        }
    }
}

/// Pins that cannot be read, as a file that is there and is not this build's: they believe no
/// host. For the tests of what such pins come to.
#[cfg(test)]
pub(crate) struct Unreadable;

#[cfg(test)]
impl Pins for Unreadable {
    fn pinned<'a>(&'a self, _: &'a str) -> Answered<'a, Result<Option<HostKey>, Error>> {
        Box::pin(async { Err(Error::TargetMismatch) })
    }
    fn pin<'a>(&'a self, _: &'a str, _: HostKey, _: Instant) -> Answered<'a, ()> {
        Box::pin(async {})
    }
    fn forget(&self, _: &str) -> Result<Forgot, NotForgotten> {
        Ok(Forgot::AllForgotten)
    }
    fn kept(&self) -> Kept {
        Kept::Unreadable
    }
    fn holds(&self, _: &str) -> io::Result<bool> {
        Err(io::ErrorKind::InvalidData.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A run that `RDX_STATE_DIR` isolates believes the hosts this computer pinned by those
    /// pins, and keeps the pins it makes in memory: the saved ones stay as they were.
    #[tokio::test]
    async fn an_isolated_run_believes_the_saved_pins_and_saves_none() {
        let until = Instant::now() + std::time::Duration::from_secs(1);
        let saved = Arc::new(Remembered::default());
        saved.pin("node-fixture", [1; 44], until).await;
        let isolated = Isolated {
            saved: saved.clone(),
            made: Remembered::default(),
        };
        assert_eq!(isolated.pinned("node-fixture").await, Ok(Some([1; 44])));
        isolated.pin("node-fixture", [2; 44], until).await;
        assert_eq!(isolated.pinned("node-fixture").await, Ok(Some([1; 44])));
        isolated.pin("other-fixture", [3; 44], until).await;
        assert_eq!(isolated.pinned("other-fixture").await, Ok(Some([3; 44])));
        assert_eq!(saved.pinned("other-fixture").await, Ok(None));
    }

    /// A pin kept in memory is cleared by forgetting it, as the file's is: the next key from
    /// that host is pinned in its place. A run that `RDX_STATE_DIR` isolates clears none, of
    /// the saved pins or its own, as `rdx devices forget-key` refuses there, and says of its
    /// pins what the saved ones say, since it believes them. Whether a node holds a pin is
    /// what is believed of it: the saved pins and those the run made, and of pins that cannot
    /// be read nothing can be told.
    #[tokio::test]
    async fn forgetting_clears_a_pin_kept_in_memory_and_none_in_an_isolated_run() {
        let until = Instant::now() + std::time::Duration::from_secs(1);
        let kept = Remembered::default();
        kept.pin("node-fixture", [1; 44], until).await;
        assert!(kept.holds("node-fixture").unwrap());
        assert_eq!(kept.forget("node-fixture").unwrap(), Forgot::Forgotten);
        assert!(!kept.holds("node-fixture").unwrap());
        assert_eq!(kept.forget("node-fixture").unwrap(), Forgot::NotSaved);
        kept.pin("node-fixture", [2; 44], until).await;
        assert_eq!(kept.pinned("node-fixture").await, Ok(Some([2; 44])));
        assert_eq!(kept.kept(), Kept::Readable);

        let isolated = Isolated {
            saved: Arc::new(Unreadable),
            made: Remembered::default(),
        };
        assert_eq!(isolated.kept(), Kept::Unreadable);
        assert!(isolated.holds("node-fixture").is_err());
        let saved = Arc::new(Remembered::default());
        saved.pin("saved-fixture", [4; 44], until).await;
        let made = Isolated {
            saved,
            made: Remembered::default(),
        };
        made.pin("node-fixture", [3; 44], until).await;
        for node in ["saved-fixture", "node-fixture"] {
            assert!(made.holds(node).unwrap(), "{node}");
        }
        assert!(!made.holds("other-fixture").unwrap());
        for run in [&isolated, &made] {
            let forgot = run.forget("node-fixture");
            assert!(matches!(forgot, Err(NotForgotten::Isolated)), "{forgot:?}");
        }
        assert_eq!(made.pinned("node-fixture").await, Ok(Some([3; 44])));
    }
}
