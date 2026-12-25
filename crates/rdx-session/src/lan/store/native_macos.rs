use super::*;

// These functions are declared in the macOS SDK's sys/acl.h.
unsafe extern "C" {
    fn acl_get_fd_np(fd: libc::c_int, kind: libc::c_int) -> *mut libc::c_void;
    #[cfg(target_os = "ios")]
    fn acl_get_link_np(path: *const libc::c_char, kind: libc::c_int) -> *mut libc::c_void;
    fn acl_get_entry(
        acl: *mut libc::c_void,
        id: libc::c_int,
        entry: *mut *mut libc::c_void,
    ) -> libc::c_int;
    fn acl_get_tag_type(entry: *mut libc::c_void, tag: *mut libc::c_int) -> libc::c_int;
    fn acl_free(object: *mut libc::c_void) -> libc::c_int;
}

/// The extended access list, the one `chmod +a` writes.
const ACL_TYPE_EXTENDED: libc::c_int = 0x100;

/// Also asked of the private files kept beside the store, which are held to the same rule.
pub(in crate::lan) fn no_acl_grants(file: &File) -> Result<()> {
    deny_only(unsafe { acl_get_fd_np(file.as_raw_fd(), ACL_TYPE_EXTENDED) })
}

/// [`no_acl_grants`] of the folder at `path`, which is not opened, and of a link there
/// rather than what it leads to: an iOS app may not be let open the system's folders above
/// its container.
#[cfg(target_os = "ios")]
pub(super) fn no_acl_grants_at(path: &[u8]) -> Result<()> {
    let path = CString::new(path).map_err(|_| StoreError::UnsafePath)?;
    deny_only(unsafe { acl_get_link_np(path.as_ptr(), ACL_TYPE_EXTENDED) })
}

/// Whether an access list that was read, if there is one, only denies; it is freed. A list
/// that cannot be read or walked to its end is refused.
fn deny_only(acl: *mut libc::c_void) -> Result<()> {
    if acl.is_null() {
        return if std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT) {
            Ok(())
        } else {
            Err(StoreError::UnsafePath)
        };
    }
    let result = (|| {
        let mut id = 0;
        for _ in 0..=169 {
            let mut entry = std::ptr::null_mut();
            if unsafe { acl_get_entry(acl, id, &mut entry) } != 0 {
                return if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINVAL) {
                    Ok(())
                } else {
                    Err(StoreError::UnsafePath)
                };
            }
            let mut tag = 0;
            if unsafe { acl_get_tag_type(entry, &mut tag) } != 0 || tag != 2 {
                return Err(StoreError::UnsafePath);
            }
            id = -1;
        }
        Err(StoreError::UnsafePath)
    })();
    unsafe { acl_free(acl) };
    result
}

pub(super) fn flush(file: &File) -> Result<()> {
    if unsafe { libc::fsync(file.as_raw_fd()) } != 0
        || unsafe { libc::fcntl(file.as_raw_fd(), libc::F_FULLFSYNC) } != 0
    {
        return Err(StoreError::Io);
    }
    Ok(())
}

pub(super) fn admit_filesystem(directory: &File) -> Result<()> {
    let mut fs = std::mem::MaybeUninit::<libc::statfs>::uninit();
    if unsafe { libc::fstatfs(directory.as_raw_fd(), fs.as_mut_ptr()) } != 0 {
        return Err(StoreError::Io);
    }
    let fs = unsafe { fs.assume_init() };
    if unsafe { CStr::from_ptr(fs.f_fstypename.as_ptr()) }.to_bytes() != b"apfs"
        || fs.f_flags & libc::MNT_LOCAL as u32 == 0
    {
        return Err(StoreError::Unsupported);
    }
    Ok(())
}

pub(super) fn clear_errno() {
    unsafe { *libc::__error() = 0 };
}

/// Makes the last three folders of `path` (`RDX/<channel>/LAN`) where they are missing, each
/// the account's own with mode 0700, and flushes each parent's entry. The walk to them is the
/// store's own (`Directory::walk_start`): from `/` for the installed store on macOS, and on iOS
/// from the app's Application Support, where the app keeps its store.
#[cfg(any(feature = "installed-paths", target_os = "ios"))]
pub(super) fn create_installed(path: &Path) -> Result<()> {
    create_installed_with_flush(path, &mut flush)
}
#[cfg(any(feature = "installed-paths", target_os = "ios"))]
pub(super) fn create_installed_with_flush(
    path: &Path,
    flush_parent: &mut impl FnMut(&File) -> Result<()>,
) -> Result<()> {
    const MADE: usize = 3;
    let (mut directory, names) = Directory::walk_start(path)?;
    let Some(made_from) = names.len().checked_sub(MADE) else {
        return Err(StoreError::UnsafePath);
    };
    for (index, name) in names.iter().enumerate() {
        Directory::directory_policy(&directory, false, false)?;
        let name = CString::new(*name).map_err(|_| StoreError::UnsafePath)?;
        if index >= made_from
            && unsafe { libc::mkdirat(directory.as_raw_fd(), name.as_ptr(), 0o700) } != 0
            && std::io::Error::last_os_error().raw_os_error() != Some(libc::EEXIST)
        {
            return Err(StoreError::Io);
        }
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
        Directory::directory_policy(&child, index + 1 == names.len(), false)?;
        if index >= made_from {
            flush_parent(&directory)?;
        }
        directory = child;
    }
    Directory::open(path).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;
    struct Root(std::path::PathBuf);
    impl Drop for Root {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }
    /// A folder of the account's own, removed with the test, in `RDX_LAN_TEST_ROOT` or else
    /// in the home folder: the store refuses a folder below one that others may write to,
    /// such as `/private/tmp`, unless that is its own parent.
    fn owned_base(label: &str) -> Root {
        let suffix: String = crate::lan::random::<16>()
            .unwrap()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let base = std::env::var_os("RDX_LAN_TEST_ROOT")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                rdx_control::installed_lan_root()
                    .unwrap()
                    .ancestors()
                    .nth(5)
                    .unwrap()
                    .to_path_buf()
            })
            .join(format!("rdx-{label}-{suffix}"));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&base)
            .unwrap();
        Root(base)
    }
    #[test]
    fn installed_directory_retry_flushes_existing_and_new_parent_entries() {
        let owned = owned_base("store-creation-test");
        let path = owned.0.join("RDX/development/LAN");
        let mut first = 0;
        assert!(matches!(
            create_installed_with_flush(&path, &mut |_| {
                first += 1;
                Err(StoreError::Io)
            }),
            Err(StoreError::Io)
        ));
        assert_eq!(first, 1);
        assert!(owned.0.join("RDX").is_dir());
        let mut retry = 0;
        create_installed_with_flush(&path, &mut |directory| {
            retry += 1;
            flush(directory)
        })
        .unwrap();
        assert_eq!(retry, 3);
        assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o700);
        assert!(Directory::open(&path).is_ok());
    }

    /// An app's store folder, as an iOS app names it, is made by the installed store's rules
    /// from the same code on macOS: the last three folders are made, the account's own with
    /// mode 0700, and the store opens there; making it again changes nothing. A folder of any
    /// other shape, of the other channel, or anywhere in the container but its
    /// `Library/Application Support` (its Documents, Caches or tmp), is refused before
    /// anything is made.
    #[test]
    fn an_app_store_folder_is_made_only_in_its_own_shape() {
        use crate::lan::store::{create_app_root, ExperimentalStoreChannel};
        let owned = owned_base("app-store-test");
        let support = owned.0.join("Library/Application Support");
        std::fs::DirBuilder::new()
            .mode(0o755)
            .recursive(true)
            .create(&support)
            .unwrap();
        let development = ExperimentalStoreChannel::Development;
        for (refused, channel) in [
            (support.join("RDX/release/LAN"), development),
            (
                support.join("RDX/development/LAN"),
                ExperimentalStoreChannel::Release,
            ),
            (support.join("RDX/development/Other"), development),
            (support.join("Other/development/LAN"), development),
            (support.join("RDX/development/LAN/LAN"), development),
            (std::path::PathBuf::from("RDX/development/LAN"), development),
            (owned.0.join("Documents/RDX/development/LAN"), development),
            (
                owned.0.join("Library/Caches/RDX/development/LAN"),
                development,
            ),
            (owned.0.join("tmp/RDX/development/LAN"), development),
            (
                owned.0.join("Library/Other/RDX/development/LAN"),
                development,
            ),
            (
                owned.0.join("Application Support/RDX/development/LAN"),
                development,
            ),
        ] {
            assert!(
                matches!(
                    create_app_root(&refused, channel),
                    Err(StoreError::UnsafePath)
                ),
                "{refused:?}"
            );
            let made = |folder: &std::path::Path| std::fs::read_dir(folder).unwrap().count();
            assert_eq!(made(&support), 0, "{refused:?}");
            assert_eq!(made(&owned.0.join("Library")), 1, "{refused:?}");
            assert_eq!(made(&owned.0), 1, "{refused:?}");
        }
        let root = support.join("RDX/development/LAN");
        create_app_root(&root, development).unwrap();
        create_app_root(&root, development).unwrap();
        for made in root.ancestors().take(3) {
            let metadata = std::fs::metadata(made).unwrap();
            assert_eq!(metadata.mode() & 0o7777, 0o700, "{made:?}");
            assert_eq!(metadata.uid(), unsafe { libc::geteuid() }, "{made:?}");
        }
        assert!(Directory::open(&root).is_ok());
    }
}
