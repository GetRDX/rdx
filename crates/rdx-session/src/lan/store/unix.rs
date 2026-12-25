use super::StoreError;
use std::{
    ffi::{CStr, CString},
    fs::File,
    io::{Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, RawFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::Path,
    time::{Duration, Instant},
};

// The same calls serve iOS: its app containers are on APFS, and it has the access lists and
// `F_FULLFSYNC` macOS has.
#[cfg(any(target_os = "macos", target_os = "ios"))]
#[path = "native_macos.rs"]
pub(super) mod native;
#[cfg(target_os = "linux")]
#[path = "native_linux.rs"]
pub(super) mod native;
use native::{flush, no_acl_grants};

type Result<T> = std::result::Result<T, StoreError>;

fn file_policy(file: &File) -> Result<()> {
    if protected_link_count(file)? != 1 {
        return Err(StoreError::UnsafePath);
    }
    Ok(())
}
fn protected_link_count(file: &File) -> Result<u64> {
    let metadata = file.metadata().map_err(|_| StoreError::Io)?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o7777 != 0o600
    {
        return Err(StoreError::UnsafePath);
    }
    no_acl_grants(file)?;
    Ok(metadata.nlink())
}

/// The roles whose documents are published through a temporary file, each named for the lock
/// its writer holds: `identity` for `identity.json` (written under `identity.lock`), and
/// `inbound` and `outbound` for their documents (under their role's lock, or under
/// `identity.lock` while the store is first made, when no role's owner can exist yet).
const TEMPORARY_ROLES: [&str; 3] = ["identity", "inbound", "outbound"];
/// How many temporary files the folder may hold. Each writer holds at most one at a time and
/// removes it whatever happens, and a role's owner removes what a crash left of its role's;
/// the room above that is for the role-free files earlier builds left, which stay.
const TEMPORARY_LIMIT: usize = 64;

/// Whose a temporary file is: `Some(role)` for a name this build makes, `None` for the
/// role-free name of an earlier build.
fn temporary_role(name: &str) -> Option<Option<&str>> {
    let rest = name.strip_prefix(".pending-")?;
    let (role, hex) = match rest.split_once('-') {
        Some((role, hex)) => (Some(role), hex),
        None => (None, rest),
    };
    let is_role = role.is_none_or(|role| TEMPORARY_ROLES.contains(&role));
    (is_role && hex.len() == 32 && hex.bytes().all(|c| c.is_ascii_hexdigit())).then_some(role)
}
fn temporary_name(name: &str) -> bool {
    temporary_role(name).is_some()
}

/// A temporary file this process made, which is unlinked again when it goes out of scope unless `keep`
/// was called: a temporary file never outlives the publication that made it, whichever step
/// of it fails.
struct Created<'a> {
    directory: &'a File,
    name: CString,
    is_kept: bool,
}
impl Created<'_> {
    fn keep(mut self) {
        self.is_kept = true;
    }
}
impl Drop for Created<'_> {
    fn drop(&mut self) {
        if !self.is_kept {
            // Nothing is left to report to: a temporary file this fails to unlink is removed
            // by its role's sweep when the store next opens.
            unsafe { libc::unlinkat(self.directory.as_raw_fd(), self.name.as_ptr(), 0) };
        }
    }
}
fn c_name(name: &str) -> Result<CString> {
    CString::new(name).map_err(|_| StoreError::UnsafePath)
}
fn descriptor(fd: RawFd) -> Result<File> {
    if fd < 0 {
        Err(StoreError::Io)
    } else {
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}
fn same_inode(left: &File, right: &File) -> Result<()> {
    let a = left.metadata().map_err(|_| StoreError::Io)?;
    let b = right.metadata().map_err(|_| StoreError::Io)?;
    if (a.dev(), a.ino()) != (b.dev(), b.ino()) {
        return Err(StoreError::UnsafePath);
    }
    Ok(())
}
fn path_components(path: &Path) -> Result<Vec<&[u8]>> {
    let bytes = path.as_os_str().as_bytes();
    if !bytes.starts_with(b"/") || bytes.ends_with(b"/") {
        return Err(StoreError::UnsafePath);
    }
    let components: Vec<_> = bytes[1..].split(|byte| *byte == b'/').collect();
    if components.is_empty()
        || components.len() > 64
        || components
            .iter()
            .any(|part| part.is_empty() || *part == b"." || *part == b"..")
    {
        return Err(StoreError::UnsafePath);
    }
    Ok(components)
}

/// The way from `/` to the folder `names` lead to, each folder on it looked at by its status
/// without following a link: a folder, the account's own or the system's, and writable by
/// nobody else (no group or other write, also with the sticky bit, and an access list that
/// only denies). The one link let through
/// is the system's own `/var` to `private/var`, which is how iOS names an app's container;
/// the way then goes on through `/private/var`, each of whose folders is held to the rule
/// too. Gives the path to open and the status of the folder it names.
#[cfg(target_os = "ios")]
fn checked_way(names: &[&[u8]]) -> Result<(CString, libc::stat)> {
    let mut path = Vec::new();
    let mut status = way_folder(b"/")?;
    for (index, name) in names.iter().enumerate() {
        path.push(b'/');
        path.extend_from_slice(name);
        let found = status_of(&path)?;
        status = if found.st_mode & libc::S_IFMT == libc::S_IFLNK {
            if index != 0 || !is_system_var_link(&path, &found)? {
                return Err(StoreError::UnsafePath);
            }
            path = b"/private".to_vec();
            way_folder(&path)?;
            path.extend_from_slice(b"/var");
            way_folder(&path)?
        } else {
            on_the_way(&path, found)?
        };
    }
    let path = CString::new(path).map_err(|_| StoreError::UnsafePath)?;
    Ok((path, status))
}
#[cfg(target_os = "ios")]
fn status_of(path: &[u8]) -> Result<libc::stat> {
    let path = CString::new(path).map_err(|_| StoreError::UnsafePath)?;
    let mut status = std::mem::MaybeUninit::<libc::stat>::uninit();
    let flags = libc::AT_SYMLINK_NOFOLLOW;
    if unsafe { libc::fstatat(libc::AT_FDCWD, path.as_ptr(), status.as_mut_ptr(), flags) } != 0 {
        return Err(StoreError::Io);
    }
    // SAFETY: `fstatat` filled it in, as it returned 0.
    Ok(unsafe { status.assume_init() })
}
#[cfg(target_os = "ios")]
fn way_folder(path: &[u8]) -> Result<libc::stat> {
    on_the_way(path, status_of(path)?)
}
#[cfg(target_os = "ios")]
fn on_the_way(path: &[u8], status: libc::stat) -> Result<libc::stat> {
    let is_folder = status.st_mode & libc::S_IFMT == libc::S_IFDIR;
    let is_owned = status.st_uid == 0 || status.st_uid == unsafe { libc::geteuid() };
    let is_shared = status.st_mode & 0o022 != 0;
    if !is_folder || !is_owned || is_shared {
        return Err(StoreError::UnsafePath);
    }
    native::no_acl_grants_at(path)?;
    Ok(status)
}
/// `/var` as the system made it: the system's link to `private/var`.
#[cfg(target_os = "ios")]
fn is_system_var_link(path: &[u8], status: &libc::stat) -> Result<bool> {
    const TARGET: &[u8] = b"private/var";
    if path != b"/var" || status.st_uid != 0 {
        return Ok(false);
    }
    let link = CString::new(path).map_err(|_| StoreError::UnsafePath)?;
    let mut target = [0u8; 16];
    let read = unsafe { libc::readlink(link.as_ptr(), target.as_mut_ptr().cast(), target.len()) };
    let read = usize::try_from(read).map_err(|_| StoreError::Io)?;
    Ok(target.get(..read) == Some(TARGET))
}

pub(super) struct Directory(File);
impl Directory {
    #[cfg(any(feature = "installed-paths", target_os = "ios"))]
    pub fn create_installed(path: &Path) -> Result<()> {
        native::create_installed(path)
    }
    pub fn open(path: &Path) -> Result<Self> {
        let (mut directory, components) = Self::walk_start(path)?;
        for (index, component) in components.iter().enumerate() {
            let name = CString::new(*component).map_err(|_| StoreError::UnsafePath)?;
            let child = descriptor(unsafe {
                libc::openat(
                    directory.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_RDONLY
                        | libc::O_DIRECTORY
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC
                        | libc::O_NONBLOCK,
                )
            })?;
            Self::directory_policy(
                &child,
                index + 1 == components.len(),
                index + 2 == components.len(),
            )?;
            directory = child;
        }
        native::admit_filesystem(&directory)?;
        Ok(Self(directory))
    }
    /// Where the walk to `path` begins, already held to the rule, and the names below it,
    /// which the walk opens one by one without following a link and holds to the rule each.
    /// On a computer the walk begins at `/`, so that no folder on the way can be swapped by
    /// another account.
    #[cfg(not(target_os = "ios"))]
    fn walk_start(path: &Path) -> Result<(File, Vec<&[u8]>)> {
        let components = path_components(path)?;
        let root = descriptor(unsafe {
            libc::open(
                c"/".as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        })?;
        Self::directory_policy(&root, false, false)?;
        Ok((root, components))
    }
    /// On iOS the walk begins at the folder the store's last three are in (`RDX/<channel>/LAN`
    /// under the app's Application Support), and every folder above it is held to the rule
    /// for a folder on the way first. An iOS app may not be let open the system's folders
    /// above its container, so those are looked at by their status, without following a link
    /// ([`checked_way`]), and the folder they lead to is then opened by its path and must be
    /// the one that was looked at. The rule is not idle where an app is the only one: an
    /// iPhone app also runs on a Mac, where other accounts exist. Below that folder the walk
    /// is the one every platform makes.
    #[cfg(target_os = "ios")]
    fn walk_start(path: &Path) -> Result<(File, Vec<&[u8]>)> {
        const STORE_FOLDERS: usize = 3;
        let components = path_components(path)?;
        let above = components.len().saturating_sub(STORE_FOLDERS);
        if above == 0 {
            return Err(StoreError::UnsafePath);
        }
        let (base, looked_at) = checked_way(&components[..above])?;
        let directory = descriptor(unsafe {
            libc::open(
                base.as_ptr(),
                libc::O_RDONLY
                    | libc::O_DIRECTORY
                    | libc::O_NOFOLLOW
                    | libc::O_CLOEXEC
                    | libc::O_NONBLOCK,
            )
        })?;
        let opened = directory.metadata().map_err(|_| StoreError::Io)?;
        if (opened.dev(), opened.ino()) != (looked_at.st_dev as u64, looked_at.st_ino) {
            return Err(StoreError::UnsafePath);
        }
        Self::directory_policy(&directory, false, false)?;
        Ok((directory, components[above..].to_vec()))
    }
    fn directory_policy(file: &File, private: bool, sticky_parent: bool) -> Result<()> {
        let metadata = file.metadata().map_err(|_| StoreError::Io)?;
        let uid = unsafe { libc::geteuid() };
        let mode = metadata.mode() & 0o7777;
        let safe = if private {
            metadata.uid() == uid && mode == 0o700
        } else {
            (metadata.uid() == 0 || metadata.uid() == uid)
                && (mode & 0o022 == 0
                    || (sticky_parent && metadata.uid() == 0 && mode & 0o1000 != 0))
        };
        if !metadata.is_dir() || !safe {
            return Err(StoreError::UnsafePath);
        }
        no_acl_grants(file)
    }
    pub fn file(&self, name: &str) -> Result<Option<File>> {
        self.file_with_hook(name, |_| {})
    }
    fn file_with_hook(&self, name: &str, mut opened: impl FnMut(&File)) -> Result<Option<File>> {
        let replaceable = matches!(name, "inbound.json" | "outbound.json") || temporary_name(name);
        let name = c_name(name)?;
        for _ in 0..3 {
            let fd = unsafe {
                libc::openat(
                    self.0.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
                )
            };
            if fd < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT) {
                return Ok(None);
            }
            let file = descriptor(fd)?;
            opened(&file);
            match protected_link_count(&file)? {
                1 => (),
                // Atomic replacement can unlink an already-open role or temporary inode.
                // Reopen the name and validate the replacement's own descriptor.
                0 if replaceable => continue,
                _ => return Err(StoreError::UnsafePath),
            }
            return Ok(Some(file));
        }
        Err(StoreError::Busy)
    }
    /// Makes `name`, which must not exist, and holds it to the file rule. A file the rule refuses
    /// stays: a lock file may already be open and locked by another process that found it, so
    /// unlinking it could let a third make a second lock of the same name.
    fn create(&self, name: &str) -> Result<File> {
        let file = self.create_new(&c_name(name)?)?;
        file_policy(&file)?;
        Ok(file)
    }
    /// Makes the temporary file `name`, which must not exist, and holds it to the file rule. The
    /// name is unlinked again when the rule refuses it, and when the returned guard is dropped
    /// unkept. Nothing but its own writer opens a temporary file by name to use it.
    fn create_owned(&self, name: &str) -> Result<(File, Created<'_>)> {
        let name = c_name(name)?;
        let file = self.create_new(&name)?;
        let created = Created {
            directory: &self.0,
            name,
            is_kept: false,
        };
        file_policy(&file)?;
        Ok((file, created))
    }
    fn create_new(&self, name: &CStr) -> Result<File> {
        descriptor(unsafe {
            libc::openat(
                self.0.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDWR
                    | libc::O_CREAT
                    | libc::O_EXCL
                    | libc::O_NOFOLLOW
                    | libc::O_CLOEXEC
                    | libc::O_NONBLOCK,
                0o600,
            )
        })
    }
    pub fn read(&self, name: &str, limit: usize) -> Result<Option<Vec<u8>>> {
        let Some(file) = self.file(name)? else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        file.take(limit as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| StoreError::Io)?;
        if bytes.len() > limit {
            return Err(StoreError::Corrupt);
        }
        Ok(Some(bytes))
    }
    pub fn lock(&self, name: &str, until: Instant) -> Result<File> {
        self.lock_as(name, until, super::Contention::Waits)
    }
    /// [`Self::lock`], where another holder of the lock is waited for until `until`, or
    /// refused at once as [`StoreError::Busy`] (`contention`).
    pub fn lock_as(
        &self,
        name: &str,
        until: Instant,
        contention: super::Contention,
    ) -> Result<File> {
        let file = match self.file(name)? {
            Some(file) => file,
            None => match self.create(name) {
                Ok(file) => {
                    flush(&file)?;
                    flush(&self.0)?;
                    file
                }
                Err(_) => self.file(name)?.ok_or(StoreError::Io)?,
            },
        };
        if file.metadata().map_err(|_| StoreError::Io)?.len() != 0 {
            return Err(StoreError::Corrupt);
        }
        loop {
            if Instant::now() >= until {
                return Err(StoreError::Timeout);
            }
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                break;
            }
            if std::io::Error::last_os_error().raw_os_error() != Some(libc::EWOULDBLOCK) {
                return Err(StoreError::Io);
            }
            if contention == super::Contention::Refuses {
                return Err(StoreError::Busy);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        same_inode(&file, &self.file(name)?.ok_or(StoreError::UnsafePath)?)?;
        flush(&file)?;
        flush(&self.0)?;
        Ok(file)
    }
    pub fn require_pristine_bootstrap(&self) -> Result<()> {
        self.inventory_with_policy(true)
    }
    pub fn inventory(&self) -> Result<()> {
        self.inventory_with_policy(false)
    }
    fn inventory_with_policy(&self, pristine: bool) -> Result<()> {
        self.inventory_with_hook(pristine, |_| {})
    }
    fn inventory_with_hook(&self, pristine: bool, mut observed: impl FnMut(&str)) -> Result<()> {
        let duplicate = unsafe {
            libc::openat(
                self.0.as_raw_fd(),
                c".".as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        let stream = unsafe { libc::fdopendir(duplicate) };
        if stream.is_null() {
            if duplicate >= 0 {
                unsafe { libc::close(duplicate) };
            }
            return Err(StoreError::Io);
        }
        let result = (|| {
            let mut temporaries = 0;
            loop {
                native::clear_errno();
                let entry = unsafe { libc::readdir(stream) };
                if entry.is_null() {
                    return if std::io::Error::last_os_error().raw_os_error() == Some(0) {
                        Ok(())
                    } else {
                        Err(StoreError::Io)
                    };
                }
                let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }
                    .to_str()
                    .map_err(|_| StoreError::Corrupt)?;
                if name == "." || name == ".." {
                    continue;
                }
                if pristine && name != "identity.lock" {
                    return Err(StoreError::Corrupt);
                }
                let known = matches!(
                    name,
                    "identity.json"
                        | "inbound.json"
                        | "outbound.json"
                        | "identity.lock"
                        | "inbound.lock"
                        | "outbound.lock"
                );
                let temporary = temporary_name(name);
                if !known && !temporary {
                    return Err(StoreError::Corrupt);
                }
                // Each known name is in a folder once, so only temporary files need a count.
                temporaries += usize::from(temporary);
                if temporaries > TEMPORARY_LIMIT {
                    return Err(StoreError::Corrupt);
                }
                observed(name);
                if self.file(name)?.is_none() && (!temporary || pristine) {
                    return Err(StoreError::UnsafePath);
                }
            }
        })();
        unsafe { libc::closedir(stream) };
        result
    }
    pub fn publish(
        &self,
        name: &str,
        bytes: &[u8],
        replacing: bool,
        fault: &mut super::Fault,
    ) -> Result<()> {
        self.inventory()?;
        let role = name
            .strip_suffix(".json")
            .filter(|role| TEMPORARY_ROLES.contains(role))
            .ok_or(StoreError::UnsafePath)?;
        let previous = self.file(name)?;
        if previous.is_some() != replacing {
            return Err(StoreError::Corrupt);
        }
        let nonce = super::random_id()?;
        let temporary = format!(
            ".pending-{role}-{}",
            nonce
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        );
        let (mut file, created) = self.create_owned(&temporary)?;
        file.write_all(bytes).map_err(|_| StoreError::Io)?;
        flush(&file)?;
        fault.at(super::Phase::BeforePublish)?;
        match (previous.as_ref(), self.file(name)?) {
            (Some(old), Some(current)) => same_inode(old, &current)?,
            (None, None) => (),
            _ => return Err(StoreError::UnsafePath),
        }
        let source = c_name(&temporary)?;
        let destination = c_name(name)?;
        if unsafe {
            libc::renameat(
                self.0.as_raw_fd(),
                source.as_ptr(),
                self.0.as_raw_fd(),
                destination.as_ptr(),
            )
        } != 0
        {
            return Err(StoreError::Io);
        }
        // The temporary name is gone: it now names the published document.
        created.keep();
        fault.at(super::Phase::AfterRename)?;
        flush(&self.0)
    }
    /// Removes what a crash left of `role`'s publications, its temporary files. The caller holds
    /// the lock every writer of those files holds while it writes one, so none of them is in
    /// use. The role-free files of an earlier build are left alone: their writer held any of
    /// the three locks, so no one lock tells that they are not in use.
    pub fn remove_stale_temporaries(&self, role: &str) -> Result<()> {
        let mut stale = Vec::new();
        self.inventory_with_hook(false, |name| {
            if temporary_role(name) == Some(Some(role)) {
                stale.push(name.to_owned());
            }
        })?;
        for name in &stale {
            let name = c_name(name)?;
            if unsafe { libc::unlinkat(self.0.as_raw_fd(), name.as_ptr(), 0) } != 0
                && std::io::Error::last_os_error().raw_os_error() != Some(libc::ENOENT)
            {
                return Err(StoreError::Io);
            }
        }
        if stale.is_empty() {
            Ok(())
        } else {
            flush(&self.0)
        }
    }
    pub fn resync(&self, name: &str) -> Result<()> {
        flush(&self.file(name)?.ok_or(StoreError::Corrupt)?)?;
        flush(&self.0)
    }
}

#[cfg(test)]
mod replacement_tests {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    struct Root(std::path::PathBuf);
    impl Root {
        fn new() -> Self {
            let suffix: String = crate::lan::random::<16>()
                .unwrap()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            let path = super::super::test_root().join(format!("rdx-lan-inventory-test-{suffix}"));
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .unwrap();
            Self(path)
        }
    }
    impl Drop for Root {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }
    const TEMP: &str = ".pending-00000000000000000000000000000000";
    fn fixture() -> (Root, Directory) {
        let root = Root::new();
        let directory = Directory::open(&root.0).unwrap();
        directory
            .create("inbound.json")
            .unwrap()
            .write_all(b"old")
            .unwrap();
        directory.create(TEMP).unwrap().write_all(b"new").unwrap();
        (root, directory)
    }
    #[test]
    fn inventory_accepts_only_a_named_pending_file_vanishing_during_atomic_publish() {
        let (root, directory) = fixture();
        let mut renamed = false;
        directory
            .inventory_with_hook(false, |name| {
                if name == TEMP {
                    std::fs::rename(root.0.join(TEMP), root.0.join("inbound.json")).unwrap();
                    renamed = true;
                }
            })
            .unwrap();
        assert!(renamed);
        assert_eq!(directory.read("inbound.json", 10).unwrap().unwrap(), b"new");
        assert!(directory
            .inventory_with_hook(false, |name| {
                if name == "inbound.json" {
                    std::fs::remove_file(root.0.join(name)).unwrap();
                }
            })
            .is_err());
    }
    #[test]
    fn opening_role_file_revalidates_exact_replacement_after_old_inode_is_unlinked() {
        let (root, directory) = fixture();
        let mut replaced = false;
        let mut current = directory
            .file_with_hook("inbound.json", |_| {
                if !replaced {
                    std::fs::rename(root.0.join(TEMP), root.0.join("inbound.json")).unwrap();
                    replaced = true;
                }
            })
            .unwrap()
            .unwrap();
        let mut bytes = Vec::new();
        current.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"new");
        assert_eq!(current.metadata().unwrap().nlink(), 1);
    }
    #[test]
    fn pending_descriptor_unlinked_by_two_publications_is_revalidated_as_absent() {
        let (root, directory) = fixture();
        let next = ".pending-11111111111111111111111111111111";
        directory
            .create(next)
            .unwrap()
            .write_all(b"latest")
            .unwrap();
        let mut replaced = false;
        let result = directory
            .file_with_hook(TEMP, |_| {
                if !replaced {
                    std::fs::rename(root.0.join(TEMP), root.0.join("inbound.json")).unwrap();
                    std::fs::rename(root.0.join(next), root.0.join("inbound.json")).unwrap();
                    replaced = true;
                }
            })
            .unwrap();
        assert!(replaced && result.is_none());
        assert_eq!(
            directory.read("inbound.json", 10).unwrap().unwrap(),
            b"latest"
        );
    }
    #[test]
    fn replacement_retry_keeps_owner_mode_hardlink_and_symlink_policy() {
        for attack in ["mode", "hardlink", "symlink"] {
            let (root, directory) = fixture();
            let mut replaced = false;
            let result = directory.file_with_hook("inbound.json", |_| {
                if replaced {
                    return;
                }
                replaced = true;
                if attack == "mode" {
                    std::fs::set_permissions(
                        root.0.join(TEMP),
                        std::fs::Permissions::from_mode(0o644),
                    )
                    .unwrap();
                }
                if attack == "hardlink" {
                    std::fs::hard_link(root.0.join(TEMP), root.0.join("outbound.json")).unwrap();
                }
                if attack == "symlink" {
                    std::fs::remove_file(root.0.join(TEMP)).unwrap();
                    std::os::unix::fs::symlink("outbound.json", root.0.join(TEMP)).unwrap();
                }
                std::fs::rename(root.0.join(TEMP), root.0.join("inbound.json")).unwrap();
            });
            assert!(result.is_err(), "{attack}");
        }
    }
    #[test]
    fn stale_inode_policy_is_checked_before_retry_and_retry_count_is_bounded() {
        let (root, directory) = fixture();
        let result = directory.file_with_hook("inbound.json", |old| {
            old.set_permissions(std::fs::Permissions::from_mode(0o644))
                .unwrap();
            std::fs::rename(root.0.join(TEMP), root.0.join("inbound.json")).unwrap();
        });
        assert!(matches!(result, Err(StoreError::UnsafePath)));
        let mut replacements = 0;
        let result = directory.file_with_hook("inbound.json", |_| {
            directory
                .create(TEMP)
                .unwrap()
                .write_all(b"replacement")
                .unwrap();
            std::fs::rename(root.0.join(TEMP), root.0.join("inbound.json")).unwrap();
            replacements += 1;
        });
        assert!(matches!(result, Err(StoreError::Busy)));
        assert_eq!(replacements, 3);
    }
    #[test]
    fn stable_lock_inode_never_uses_role_replacement_retry() {
        let (root, directory) = fixture();
        directory.create("inbound.lock").unwrap();
        assert!(directory
            .file_with_hook("inbound.lock", |_| {
                std::fs::rename(root.0.join(TEMP), root.0.join("inbound.lock")).unwrap();
            })
            .is_err());
    }
}
