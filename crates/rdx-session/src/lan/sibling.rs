//! Small private files kept beside the protected LAN store, in its channel directory.
//!
//! The store's own directory holds only the files its inventory names, and it refuses to open
//! with anything else in it. A setting or a label that is not pairing state therefore lives one
//! level up, where reading it never opens pairing storage. Such a file is this user's alone and
//! is replaced in one step.
use std::io;
use std::path::Path;
#[cfg(feature = "installed-paths")]
use std::path::PathBuf;
#[cfg(feature = "installed-paths")]
use std::sync::{Mutex, OnceLock, PoisonError};

/// What the installed store's own directory is called.
pub(crate) const STORE_DIRECTORY: &str = "LAN";

#[cfg(any(feature = "installed-paths", windows))]
pub(crate) const KEPT_NAMES: [&str; 23] = [
    "lan-hosting.json",
    "lan-name-sharing.json",
    "lan-viewer-names.json",
    "tailscale-asked.json",
    "tailscale-host-keys.json",
    "host-access-report.json",
    "host-peer.json",
    "host-key.json",
    "tailscale-media.json",
    "host-audio.json",
    "host-mic.json",
    "host-elevation.json",
    "host-cli.json",
    "remote-update.json",
    "host-build.json",
    "web-hosting.json",
    "web-host.json",
    "web-password.json",
    "web-password-tries.json",
    "app-cli.json",
    "interface-launch.json",
    "guest-direct-p2p.json",
    "delegated-access.json",
];

#[cfg(feature = "installed-paths")]
fn require_kept(name: &str) -> io::Result<()> {
    if KEPT_NAMES.contains(&name) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{name} is not one of the files kept beside the LAN store"),
        ))
    }
}

/// The directory that holds the store's own, when the store is laid out the way the installed
/// one is: the place for the files kept beside that store, whichever root it was opened at. A
/// store opened anywhere else has no place beside it that is its own: tests open theirs
/// straight in a temporary directory that every program shares.
pub(crate) fn beside(root: &Path) -> Option<&Path> {
    let is_store = root.file_name()? == STORE_DIRECTORY;
    root.parent().filter(|_| is_store)
}

/// Held for the whole of a save. The temporary file is named by process, so two saves of one
/// process at once would each remove or rename the other's.
#[cfg(feature = "installed-paths")]
static SAVING: Mutex<()> = Mutex::new(());

/// The installed channel directory, which holds the store's own directory and these files.
/// Nothing is created.
///
/// Where it is does not change while a process runs, and finding it asks the system for the
/// account's home, which can take long or fail while the system is busy. A host reads these
/// files over and over, so the answer is kept once there is one. A lookup that failed is
/// not kept: the next call looks again.
#[cfg(feature = "installed-paths")]
pub(crate) fn channel_directory() -> io::Result<PathBuf> {
    static FOUND: OnceLock<PathBuf> = OnceLock::new();
    if let Some(found) = FOUND.get() {
        return Ok(found.clone());
    }
    let root = rdx_control::installed_lan_root()?;
    let channel = root
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "LAN storage has no parent"))?;
    Ok(FOUND.get_or_init(|| channel.to_path_buf()).clone())
}

/// The installed channel directory, made first where it is missing, for a save that must work
/// on a computer whose LAN storage cannot be used. macOS and Linux make it the way the LAN
/// hosting setting does, which the store accepts later. Windows needs the store's own access
/// list on it, which only the store can give.
///
/// A directory that is there is not made, on Windows either: the store's own way to it asks
/// more of the path than a read of these files does, and whatever a host reads here must be
/// something a command can still save over. [`replace`] holds the directory to what a read
/// holds it to.
#[cfg(feature = "installed-paths")]
pub(crate) fn create_channel_directory() -> io::Result<PathBuf> {
    let directory = channel_directory()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&directory)?;
    }
    #[cfg(windows)]
    if !directory.exists() {
        super::store::installed_context().map_err(io::Error::other)?;
    }
    Ok(directory)
}

/// The whole file `name` in `directory`, or None when there is none, read only when no
/// other user could have written it or put it there. The file and the directory must both be
/// this user's alone, and the file must have no second name. The directory must be in one
/// where no other user can put another in its place, and the file is opened in the directory
/// that was looked at, not by its path a second time. Whatever else is found is an error, a
/// directory that is not private also where it holds no such file. No directory is no file.
/// A save going on at the same time is no error: what is read is the file from before it or
/// the one after.
///
/// Directories further up are taken as they are. The store beside these files looks at every
/// one of them, and for that refuses computers on which these files must still work.
pub(crate) fn read_private(
    directory: &Path,
    name: &str,
    limit: usize,
) -> io::Result<Option<Vec<u8>>> {
    platform::read_private(directory, name, limit)
}

/// As [`read_private`], for secret material (`web-host.json`, `web-password.json`): on Unix the
/// directory must be mode `0o700`, the file must be mode `0o600` (zero group/other bits), and no
/// ACL grants may be present on macOS or Linux.
#[cfg(feature = "host-config")]
pub(crate) fn read_secret(
    directory: &Path,
    name: &str,
    limit: usize,
) -> io::Result<Option<Vec<u8>>> {
    platform::read_secret(directory, name, limit)
}

/// Whether `program` is a plain file at that very path, with no link on the way to it, that
/// nobody but this user and the system can change, in a folder that nobody but they can
/// change either: on macOS and Linux by owner, mode and access list, and on Windows by owner
/// and access list as the store holds its own files (this user, SYSTEM and Administrators
/// alone). A check that cannot be made is a refusal.
#[cfg(feature = "installed-paths")]
pub(crate) fn is_kept_program(program: &Path) -> bool {
    platform::is_kept_program(program)
}

/// Replaces `name` in `directory` in one step, so a reader never sees half a file and an
/// interrupted save keeps what was there. The directory is never created here: one made
/// outside the store's own path is one the store later refuses, which would turn LAN off.
/// A directory that [`read_private`] would not read from is refused, so that nothing is saved
/// where it would not be read. Saves of one process take turns.
#[cfg(feature = "installed-paths")]
pub(crate) fn replace(directory: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    require_kept(name)?;
    // The lock guards no value. A save that panicked left at most its temporary file, which
    // the next save removes, so a poisoned lock is still good.
    let _turn = SAVING.lock().unwrap_or_else(PoisonError::into_inner);
    platform::place(directory, name, bytes)?.flush()
}

/// A save that [`replace_telling`] did not finish, and whether it had put the new file in
/// place: the new file is flushed to the disk once more after it took the name, and that can
/// fail. A reader then reads what was being saved. Only a save that failed before the rename
/// left the file as it was.
#[cfg(feature = "host")]
#[derive(Debug)]
pub(crate) struct Unreplaced {
    pub(crate) error: io::Error,
    pub(crate) is_in_place: bool,
}

/// [`replace`], which also says of a save that failed whether a reader now reads the new
/// file. Only the host's report needs to know.
#[cfg(feature = "host")]
pub(crate) fn replace_telling(
    directory: &Path,
    name: &str,
    bytes: &[u8],
) -> Result<(), Unreplaced> {
    require_kept(name).map_err(|error| Unreplaced {
        error,
        is_in_place: false,
    })?;
    let _turn = SAVING.lock().unwrap_or_else(PoisonError::into_inner);
    let placed = platform::place(directory, name, bytes).map_err(|error| Unreplaced {
        error,
        is_in_place: false,
    })?;
    placed.flush().map_err(|error| Unreplaced {
        error,
        is_in_place: true,
    })
}

/// Removes the temporary files that saves of `name` left in `directory` when they were ended
/// midway, whichever process made them: a save removes only the one of its own process id,
/// which a later process seldom has, and such a file holds what was being saved. Only for a
/// file that one process at a time saves, by a lock its caller holds: any temporary file here
/// then belongs to no save still going in another process. Only the names a save gives its
/// temporary file are removed, and never through a link.
#[cfg(feature = "host-config")]
pub(crate) fn clear_interrupted(directory: &Path, name: &str) {
    // No save of this process is midway while this is held.
    let _turn = SAVING.lock().unwrap_or_else(PoisonError::into_inner);
    let prefix = format!(".{name}.");
    let is_process_id = |id: &str| !id.is_empty() && id.bytes().all(|digit| digit.is_ascii_digit());
    // A leftover that cannot be listed or removed stays as harmless as it was. Whether the
    // directory can be written at all is the save's to report.
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let entry_name = entry.file_name();
        let id = entry_name
            .to_str()
            .and_then(|whole| whole.strip_prefix(&prefix));
        if id.is_some_and(is_process_id) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(unix)]
mod platform {
    use std::ffi::{CStr, CString};
    use std::fs::{self, File, OpenOptions};
    #[cfg(feature = "installed-paths")]
    use std::io::Write;
    use std::io::{self, Read};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    use std::path::Path;

    /// The mode bit of a directory in which a user can rename and remove only what is theirs.
    const STICKY: u32 = 0o1000;

    /// What was opened when it is a plain file, or None when nothing was there to open.
    fn plain(opened: io::Result<File>) -> io::Result<Option<File>> {
        let file = match opened {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        if !file.metadata()?.is_file() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Some(file))
    }

    /// The plain file at `path`, opened without following a link, or None when there is none.
    #[cfg(feature = "installed-paths")]
    fn open_plain(path: &Path) -> io::Result<Option<File>> {
        // Without O_NONBLOCK, opening a FIFO left in the file's place would wait for a writer.
        let opened = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path);
        plain(opened)
    }

    /// What `name` is in the open directory, opened for reading with `flags`. The name is
    /// looked up in that very directory, whatever its path leads to by now.
    fn open_in(directory: &File, name: &CStr, flags: libc::c_int) -> io::Result<File> {
        // As in `open_plain`, a FIFO must not be waited for.
        let flags = flags | libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NONBLOCK;
        let opened = unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), flags) };
        if opened < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_fd(opened) })
    }

    fn read_whole(file: File, limit: usize) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > limit {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(bytes)
    }

    /// Whether what is open is this user's own and no other user can write to it.
    fn is_private(opened: &File, metadata: &fs::Metadata) -> bool {
        let is_owners = metadata.uid() == unsafe { libc::geteuid() };
        is_owners && metadata.mode() & 0o022 == 0 && !has_acl_grant(opened)
    }

    /// Whether what is open is this user's own with exact mode `expected_mode` (zero group/other
    /// bits, zero special bits) and no ACL grants.
    #[cfg(feature = "host-config")]
    fn is_secret(opened: &File, metadata: &fs::Metadata, expected_mode: u32) -> bool {
        let is_owners = metadata.uid() == unsafe { libc::geteuid() };
        is_owners && (metadata.mode() & 0o7777) == expected_mode && !has_acl_grant(opened)
    }

    /// Whether an access list on what is open lets in anyone its mode does not. The store
    /// beside these files refuses its own directory for the same.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn has_acl_grant(opened: &File) -> bool {
        crate::lan::store::no_acl_grants(opened).is_err()
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    fn has_acl_grant(_opened: &File) -> bool {
        false
    }

    /// Whether no other user can rename or replace what the open directory holds. This is
    /// the rule the store has for the directories above its own: the directory is the
    /// system's or this user's, and only its owner can write to it. One of the system's in
    /// which every user can write, and change only what is theirs, passes too: the directory
    /// for temporary files is such a one.
    fn keeps_its_entries(opened: &File, metadata: &fs::Metadata) -> bool {
        let is_systems = metadata.uid() == 0;
        let is_owners = metadata.uid() == unsafe { libc::geteuid() };
        let is_written_by_owner_alone = metadata.mode() & 0o022 == 0;
        let is_sticky = is_systems && metadata.mode() & STICKY != 0;
        (is_systems || is_owners)
            && (is_written_by_owner_alone || is_sticky)
            && !has_acl_grant(opened)
    }

    fn not_private(what: &'static str) -> io::Error {
        io::Error::new(io::ErrorKind::PermissionDenied, what)
    }

    pub(super) fn read_private(
        directory: &Path,
        name: &str,
        limit: usize,
    ) -> io::Result<Option<Vec<u8>>> {
        // No directory is no file.
        let held = match private_directory(directory) {
            Ok(held) => held,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        // Opened in the directory that was just looked at. Its path may lead elsewhere by
        // now, to a directory that would not have passed.
        let name = CString::new(name)?;
        let Some(file) = plain(open_in(&held, &name, libc::O_NOFOLLOW))? else {
            return Ok(None);
        };
        // Checked on what was opened, so that nothing put there afterwards is what is read. A
        // second name would let the same file be changed from a place that is not private.
        // No name at all is what a save leaves of the file it replaced, for a reader that
        // opened it a moment earlier: that file had the one name, and is read as it was.
        let metadata = file.metadata()?;
        if !is_private(&file, &metadata) || metadata.nlink() > 1 {
            return Err(not_private("the file is not private to this user"));
        }
        read_whole(file, limit).map(Some)
    }

    #[cfg(feature = "host-config")]
    pub(super) fn read_secret(
        directory: &Path,
        name: &str,
        limit: usize,
    ) -> io::Result<Option<Vec<u8>>> {
        let held = match secret_directory(directory) {
            Ok(held) => held,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let name = CString::new(name)?;
        let Some(file) = plain(open_in(&held, &name, libc::O_NOFOLLOW))? else {
            return Ok(None);
        };
        let metadata = file.metadata()?;
        if !is_secret(&file, &metadata, 0o600) || metadata.nlink() > 1 {
            return Err(not_private(
                "the secret file is not strictly private to this user",
            ));
        }
        read_whole(file, limit).map(Some)
    }

    #[cfg(feature = "host-config")]
    fn secret_directory(directory: &Path) -> io::Result<File> {
        let held = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(directory)?;
        if !is_secret(&held, &held.metadata()?, 0o700) {
            return Err(not_private(
                "the directory is not strictly private to this user",
            ));
        }
        let above = open_in(&held, c"..", libc::O_DIRECTORY)?;
        if !keeps_its_entries(&above, &above.metadata()?) {
            return Err(not_private("another user could replace the directory"));
        }
        Ok(held)
    }

    /// The directory, held open, when it is a real directory of this user that no other user
    /// can write to, in a directory where no other user can put another in its place.
    /// Another user who could write to it would be able to put a file of theirs in place.
    /// One who could write to the directory above it would be able to put a different
    /// directory of this user's there: another channel's, with that channel's files.
    fn private_directory(directory: &Path) -> io::Result<File> {
        let held = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(directory)?;
        if !is_private(&held, &held.metadata()?) {
            return Err(not_private("the directory is not private to this user"));
        }
        // The directory that holds the one that is open, whatever path led to that one.
        let above = open_in(&held, c"..", libc::O_DIRECTORY)?;
        if !keeps_its_entries(&above, &above.metadata()?) {
            return Err(not_private("another user could replace the directory"));
        }
        Ok(held)
    }

    /// Whether what is open is this user's or the system's, and no other user can write to
    /// it, by its mode or by an access list.
    #[cfg(any(feature = "host", all(feature = "installed-paths", unix)))]
    fn is_kept(opened: &File) -> bool {
        opened.metadata().is_ok_and(|metadata| {
            let owner = metadata.uid();
            (owner == unsafe { libc::geteuid() } || owner == 0)
                && metadata.mode() & 0o022 == 0
                && !has_acl_grant(opened)
        })
    }

    #[cfg(feature = "installed-paths")]
    pub(super) fn is_kept_program(program: &Path) -> bool {
        let Some(folder) = program.parent() else {
            return false;
        };
        let is_itself = fs::canonicalize(program).is_ok_and(|resolved| resolved == program);
        let is_program = matches!(open_plain(program), Ok(Some(file)) if is_kept(&file));
        let is_folder = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(folder)
            .is_ok_and(|opened| is_kept(&opened));
        is_itself && is_program && is_folder
    }

    #[cfg(feature = "installed-paths")]
    fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?;
        file.write_all(bytes)?;
        file.sync_all()
    }

    /// A new file that took its name, in the directory whose log holds the rename until
    /// [`flush`](Self::flush) writes it out.
    #[cfg(feature = "installed-paths")]
    pub(super) struct Placed(File);

    #[cfg(feature = "installed-paths")]
    impl Placed {
        pub(super) fn flush(self) -> io::Result<()> {
            self.0.sync_all()
        }
    }

    /// Puts a new file in the place of `name`: written and flushed under a temporary name,
    /// then renamed over it.
    #[cfg(feature = "installed-paths")]
    pub(super) fn place(directory: &Path, name: &str, bytes: &[u8]) -> io::Result<Placed> {
        let held = private_directory(directory)?;
        let temporary = directory.join(format!(".{name}.{}", std::process::id()));
        // Left behind only by a save of this same process id that was ended midway.
        match fs::remove_file(&temporary) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        let placed = write_new(&temporary, bytes)
            .and_then(|()| fs::rename(&temporary, directory.join(name)));
        if let Err(error) = placed {
            let _ = fs::remove_file(&temporary);
            return Err(error);
        }
        Ok(Placed(held))
    }
}

#[cfg(windows)]
mod platform {
    use crate::lan::store::{self, StoreError};
    use std::io;
    use std::path::Path;

    fn failed(error: StoreError) -> io::Error {
        let kind = match error {
            StoreError::UnsafePath => io::ErrorKind::PermissionDenied,
            StoreError::Corrupt => io::ErrorKind::InvalidData,
            _ => io::ErrorKind::Other,
        };
        io::Error::new(kind, error)
    }

    pub(super) fn read_private(
        directory: &Path,
        name: &str,
        limit: usize,
    ) -> io::Result<Option<Vec<u8>>> {
        store::read_protected_sibling(directory, name, limit).map_err(failed)
    }

    #[cfg(feature = "host-config")]
    pub(super) fn read_secret(
        directory: &Path,
        name: &str,
        limit: usize,
    ) -> io::Result<Option<Vec<u8>>> {
        read_private(directory, name, limit)
    }

    /// A new file that took its name, until [`flush`](Self::flush) writes the rename out.
    #[cfg(feature = "installed-paths")]
    pub(super) struct Placed(store::PlacedSibling);

    #[cfg(feature = "installed-paths")]
    impl Placed {
        pub(super) fn flush(self) -> io::Result<()> {
            self.0.flush().map_err(failed)
        }
    }

    #[cfg(feature = "installed-paths")]
    pub(super) fn place(directory: &Path, name: &str, bytes: &[u8]) -> io::Result<Placed> {
        store::place_private_sibling(directory, name, bytes)
            .map(Placed)
            .map_err(failed)
    }

    #[cfg(feature = "installed-paths")]
    pub(super) fn is_kept_program(program: &Path) -> bool {
        store::is_kept_program(program)
    }
}

/// A directory of one test's own that is private the way the channel directory is, removed
/// when the test ends.
#[cfg(test)]
pub(crate) struct PrivateTestDirectory {
    path: PathBuf,
    #[cfg(windows)]
    _protected: crate::lan::store::ProtectedTestRoot,
}
#[cfg(test)]
impl PrivateTestDirectory {
    #[cfg(unix)]
    pub(crate) fn new() -> Self {
        use std::os::unix::fs::DirBuilderExt;
        let suffix = u128::from_ne_bytes(crate::lan::random().unwrap());
        let path = std::env::temp_dir().join(format!("rdx-lan-sibling-{suffix:032x}"));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        Self { path }
    }
    #[cfg(windows)]
    pub(crate) fn new() -> Self {
        let protected = crate::lan::store::ProtectedTestRoot::new();
        let path = protected.root().parent().unwrap().to_path_buf();
        Self {
            path,
            _protected: protected,
        }
    }
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}
#[cfg(all(test, unix))]
impl Drop for PrivateTestDirectory {
    fn drop(&mut self) {
        let removed = std::fs::remove_dir_all(&self.path);
        // A panic here while a failed test unwinds would abort the whole run.
        if !std::thread::panicking() {
            removed.expect("could not remove the test's own directory");
        }
    }
}

/// A store's root laid out as the installed one is: a directory called LAN inside one of the
/// test's own, which is the place beside the store where the files kept beside it go.
#[cfg(all(test, unix))]
pub(crate) struct TestStorePlace(PathBuf);
#[cfg(all(test, unix))]
impl TestStorePlace {
    /// The store takes a directory that everybody may write to only as the direct parent
    /// of its root, which the shared temporary directory would not be here. So this goes
    /// where the store's own creation test puts its directories: in the scratch
    /// directory a run names, else in the account's home.
    pub(crate) fn new() -> Self {
        use std::os::unix::fs::DirBuilderExt;
        let suffix = u128::from_ne_bytes(crate::lan::random().unwrap());
        let private = std::env::var_os("RDX_LAN_TEST_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| rdx_control::account_home().unwrap());
        let own = private.join(format!("rdx-lan-store-place-{suffix:x}"));
        for directory in [own.clone(), own.join(STORE_DIRECTORY)] {
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(directory)
                .unwrap();
        }
        Self(own)
    }
    pub(crate) fn root(&self) -> PathBuf {
        self.0.join(STORE_DIRECTORY)
    }
}
#[cfg(all(test, unix))]
impl Drop for TestStorePlace {
    fn drop(&mut self) {
        let removed = std::fs::remove_dir_all(&self.0);
        // A panic here while a failed test unwinds would abort the whole run.
        if !std::thread::panicking() {
            removed.expect("could not remove the test's own directory");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    const NAME: &str = "lan-name-sharing.json";

    #[test]
    fn saves_made_at_the_same_time_each_land_whole() {
        let directory = PrivateTestDirectory::new();
        let payloads: Vec<Vec<u8>> = (b'a'..=b'd').map(|byte| vec![byte; 2048]).collect();
        std::thread::scope(|scope| {
            for payload in &payloads {
                let directory = directory.path();
                scope.spawn(move || {
                    for _ in 0..50 {
                        replace(directory, NAME, payload).expect("a save beside another failed");
                    }
                });
            }
        });
        let saved = read_private(directory.path(), NAME, 4096).unwrap().unwrap();
        assert!(payloads.contains(&saved), "a save landed in pieces");
        let temporary = format!(".{NAME}.{}", std::process::id());
        assert!(!directory.path().join(temporary).exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_saved_file_is_replaced_whole_and_is_its_owners_alone() {
        let directory = PrivateTestDirectory::new();
        let path = directory.path().join(NAME);
        assert_eq!(read_private(directory.path(), NAME, 16).unwrap(), None);
        replace(directory.path(), NAME, b"first").unwrap();
        replace(directory.path(), NAME, b"second").unwrap();
        assert_eq!(
            read_private(directory.path(), NAME, 16).unwrap().as_deref(),
            Some(&b"second"[..])
        );
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        // Only the file itself is left: the temporary one was renamed over it.
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    /// A host takes a save of its report that failed before the new file took the name for
    /// one that left the file as it was, and so lets a disk that takes no save keep it from
    /// nothing: such a save says that it did not put the file in place, and the file holds
    /// what it held. Only a failure after the rename (its flush to the disk, which cannot be
    /// made to fail here) says the new file is in place.
    #[test]
    fn a_save_refused_before_its_rename_says_the_file_is_as_it_was() {
        let directory = PrivateTestDirectory::new();
        replace(directory.path(), NAME, b"kept").unwrap();
        let missing = directory.path().join("development");
        let unsaved = replace_telling(&missing, NAME, b"{}").unwrap_err();
        assert!(!unsaved.is_in_place, "{unsaved:?}");
        // A name that a folder holds is not one a file can take.
        let taken = "host-audio.json";
        std::fs::create_dir(directory.path().join(taken)).unwrap();
        std::fs::write(directory.path().join(taken).join("inside"), b"x").unwrap();
        let unsaved = replace_telling(directory.path(), taken, b"{}").unwrap_err();
        assert!(!unsaved.is_in_place, "{unsaved:?}");
        assert_eq!(
            read_private(directory.path(), NAME, 16).unwrap().as_deref(),
            Some(&b"kept"[..])
        );
    }

    #[test]
    fn a_file_that_is_not_kept_beside_the_store_is_not_saved() {
        let directory = PrivateTestDirectory::new();
        let entries = || {
            let mut names: Vec<_> = std::fs::read_dir(directory.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            names.sort();
            names
        };
        let before = entries();
        let error = replace(directory.path(), "unlisted.json", b"{}").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
        let told = replace_telling(directory.path(), "unlisted.json", b"{}").unwrap_err();
        assert!(!told.is_in_place, "{told:?}");
        assert_eq!(entries(), before, "a refused save left a file");
    }

    #[test]
    fn a_save_ended_midway_does_not_block_the_next_one() {
        let directory = PrivateTestDirectory::new();
        let stale = directory
            .path()
            .join(format!(".{NAME}.{}", std::process::id()));
        std::fs::write(&stale, b"half").unwrap();
        replace(directory.path(), NAME, b"whole").unwrap();
        assert_eq!(
            read_private(directory.path(), NAME, 16).unwrap().as_deref(),
            Some(&b"whole"[..])
        );
        assert!(!stale.exists());
    }

    #[cfg(unix)]
    #[test]
    fn nothing_is_saved_into_a_directory_that_is_missing_or_not_private() {
        let directory = PrivateTestDirectory::new();
        let missing = directory.path().join("development");
        assert!(replace(&missing, NAME, b"{}").is_err());
        assert!(!missing.exists(), "the directory was created");

        let elsewhere = directory.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        let link = directory.path().join("link");
        std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
        assert!(replace(&link, NAME, b"{}").is_err());

        let shared = directory.path().join("shared");
        std::fs::create_dir(&shared).unwrap();
        for mode in [0o720, 0o702] {
            std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(mode)).unwrap();
            assert!(replace(&shared, NAME, b"{}").is_err(), "{mode:o}");
        }
        for unused in [&elsewhere, &shared] {
            assert_eq!(std::fs::read_dir(unused).unwrap().count(), 0);
        }
    }

    /// A save puts a new file in the place of the old one, which a read may have opened a
    /// moment earlier and which has no name left by then. A host saves its report again
    /// while a command reads it.
    #[test]
    fn a_private_file_read_while_it_is_saved_again_is_a_file_that_was_saved() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let directory = PrivateTestDirectory::new();
        replace(directory.path(), NAME, b"saved").unwrap();
        let is_saving = AtomicBool::new(true);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let saved = (0..50).try_for_each(|_| replace(directory.path(), NAME, b"saved"));
                is_saving.store(false, Ordering::Release);
                saved.expect("a save beside a read failed");
            });
            while is_saving.load(Ordering::Acquire) {
                let read = read_private(directory.path(), NAME, 16).unwrap();
                assert_eq!(read.as_deref(), Some(&b"saved"[..]));
            }
        });
    }

    /// What a read that takes the file's word makes of the file a save left in `directory`.
    #[cfg(unix)]
    fn word_of(directory: &Path) -> io::Result<Option<Vec<u8>>> {
        read_private(directory, NAME, 16)
    }

    /// Changes the access list of `listed` the way `/bin/chmod` spells the change.
    #[cfg(target_os = "macos")]
    fn chmod(change: &[&str], listed: &Path) {
        let mut chmod = std::process::Command::new("/bin/chmod");
        assert!(chmod.args(change).arg(listed).status().unwrap().success());
    }

    /// An access list entry that lets another user write where the mode lets nobody.
    #[cfg(target_os = "macos")]
    const GRANT: [&str; 2] = ["+a", "everyone allow write"];

    /// Each of these is a well-formed file in a place where another user could have put it.
    /// Commands state what a host does on the word of such a file.
    #[cfg(unix)]
    #[test]
    fn the_word_of_a_file_that_another_user_could_have_written_is_not_taken() {
        use std::fs::{set_permissions, Permissions};
        let directory = PrivateTestDirectory::new();
        let path = directory.path().join(NAME);
        let saved = Some(b"saved".to_vec());
        replace(directory.path(), NAME, b"saved").unwrap();
        for mode in [0o620, 0o602] {
            set_permissions(&path, Permissions::from_mode(mode)).unwrap();
            assert!(word_of(directory.path()).is_err(), "{mode:o}");
        }
        set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
        assert_eq!(word_of(directory.path()).unwrap(), saved);

        let second_name = directory.path().join("second-name");
        std::fs::hard_link(&path, &second_name).unwrap();
        assert!(word_of(directory.path()).is_err());
        std::fs::remove_file(second_name).unwrap();

        for mode in [0o720, 0o702] {
            set_permissions(directory.path(), Permissions::from_mode(mode)).unwrap();
            assert!(word_of(directory.path()).is_err(), "{mode:o}");
        }
        set_permissions(directory.path(), Permissions::from_mode(0o700)).unwrap();
        assert_eq!(word_of(directory.path()).unwrap(), saved);

        #[cfg(target_os = "macos")]
        {
            for listed in [path.as_path(), directory.path()] {
                chmod(&GRANT, listed);
                assert!(word_of(directory.path()).is_err());
                chmod(&["-N"], listed);
                assert_eq!(word_of(directory.path()).unwrap(), saved);
            }
            // Nothing is saved where it would not be read.
            chmod(&GRANT, directory.path());
            assert!(replace(directory.path(), NAME, b"again").is_err());
            chmod(&["-N"], directory.path());
            assert_eq!(word_of(directory.path()).unwrap(), saved);
        }

        let link = directory.path().join("link");
        std::os::unix::fs::symlink(directory.path(), &link).unwrap();
        assert!(word_of(&link).is_err());
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(directory.path().join("elsewhere"), &path).unwrap();
        assert!(word_of(directory.path()).is_err());
    }

    /// The file and its directory are this user's alone here. Another user who can write to
    /// the directory above can still put a different directory of this user's in its place:
    /// the other channel's, with that channel's files.
    #[cfg(unix)]
    #[test]
    fn the_word_of_a_file_whose_directory_another_user_could_replace_is_not_taken() {
        use std::fs::{set_permissions, DirBuilder, Permissions};
        use std::os::unix::fs::DirBuilderExt;
        let above = PrivateTestDirectory::new();
        let directory = above.path().join("channel");
        DirBuilder::new().mode(0o700).create(&directory).unwrap();
        let saved = Some(b"saved".to_vec());
        replace(&directory, NAME, b"saved").unwrap();
        assert_eq!(word_of(&directory).unwrap(), saved);
        for mode in [0o720, 0o702] {
            set_permissions(above.path(), Permissions::from_mode(mode)).unwrap();
            assert!(word_of(&directory).is_err(), "{mode:o}");
            // Nothing is saved where it would not be read.
            assert!(replace(&directory, NAME, b"again").is_err(), "{mode:o}");
        }
        set_permissions(above.path(), Permissions::from_mode(0o700)).unwrap();
        assert_eq!(word_of(&directory).unwrap(), saved);
        #[cfg(target_os = "macos")]
        {
            chmod(&GRANT, above.path());
            assert!(word_of(&directory).is_err());
            chmod(&["-N"], above.path());
            assert_eq!(word_of(&directory).unwrap(), saved);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_link_or_an_oversized_file_is_not_read() {
        let directory = PrivateTestDirectory::new();
        let path = directory.path().join(NAME);
        let real = directory.path().join("real");
        std::fs::write(&real, b"{}").unwrap();
        std::os::unix::fs::symlink(&real, &path).unwrap();
        assert!(read_private(directory.path(), NAME, 16).is_err());
        std::fs::remove_file(&path).unwrap();
        replace(directory.path(), NAME, &[b' '; 17]).unwrap();
        assert!(read_private(directory.path(), NAME, 16).is_err());
        assert!(read_private(directory.path(), NAME, 17).unwrap().is_some());
    }
}
