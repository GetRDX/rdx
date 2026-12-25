use super::*;
use std::io::BufRead;

/// The longest mountinfo line the store's own mount may have. Its two paths are at most
/// `PATH_MAX` before the kernel escapes them (four bytes for one at most) and its options at
/// most a page, so its line stays far below this.
const MOUNTINFO_LINE_LIMIT: usize = 64 * 1024;
/// How much of mountinfo is read at most, only so that the read ends. A table at the kernel's
/// default mount limit (100,000 mounts) of ordinary lines stays far below it, and so do the
/// FUSE mounts of a user, which `fusermount` holds to 1,000 by default.
const MOUNTINFO_LIMIT: u64 = 1 << 30;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct MountIdentity {
    mount_id: u64,
    device_major: u32,
    device_minor: u32,
}

pub(in crate::lan) fn no_acl_grants(file: &File) -> Result<()> {
    let directory = file.metadata().map_err(|_| StoreError::Io)?.is_dir();
    for name in [c"system.posix_acl_access", c"system.posix_acl_default"]
        .into_iter()
        .take(if directory { 2 } else { 1 })
    {
        let size =
            unsafe { libc::fgetxattr(file.as_raw_fd(), name.as_ptr(), std::ptr::null_mut(), 0) };
        if size >= 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ENODATA) {
            return Err(StoreError::UnsafePath);
        }
    }
    Ok(())
}

pub(super) fn admit_filesystem(directory: &File) -> Result<()> {
    let mut fs = std::mem::MaybeUninit::<libc::statfs>::uninit();
    if unsafe { libc::fstatfs(directory.as_raw_fd(), fs.as_mut_ptr()) } != 0 {
        return Err(StoreError::Io);
    }
    let fs = unsafe { fs.assume_init() };
    match fs.f_type {
        libc::BTRFS_SUPER_MAGIC | libc::XFS_SUPER_MAGIC => {}
        libc::EXT4_SUPER_MAGIC => require_ext4_mount(directory)?,
        _ => return Err(StoreError::Unsupported),
    }
    let mut mount = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::fstatvfs(directory.as_raw_fd(), mount.as_mut_ptr()) } != 0 {
        return Err(StoreError::Io);
    }
    if unsafe { mount.assume_init() }.f_flag & libc::ST_RDONLY != 0 {
        return Err(StoreError::Unsupported);
    }
    Ok(())
}

fn statx_failure(errno: Option<i32>) -> StoreError {
    match errno {
        Some(libc::ENOSYS | libc::EOPNOTSUPP) => StoreError::Unsupported,
        _ => StoreError::Io,
    }
}

fn require_ext4_mount(directory: &File) -> Result<()> {
    let mut identity = std::mem::MaybeUninit::<libc::statx>::zeroed();
    if unsafe {
        libc::statx(
            directory.as_raw_fd(),
            c"".as_ptr(),
            libc::AT_EMPTY_PATH,
            libc::STATX_BASIC_STATS | libc::STATX_MNT_ID,
            identity.as_mut_ptr(),
        )
    } != 0
    {
        return Err(statx_failure(
            std::io::Error::last_os_error().raw_os_error(),
        ));
    }
    let identity = unsafe { identity.assume_init() };
    if identity.stx_mask & libc::STATX_MNT_ID == 0 {
        return Err(StoreError::Unsupported);
    }
    let identity = MountIdentity {
        mount_id: identity.stx_mnt_id,
        device_major: identity.stx_dev_major,
        device_minor: identity.stx_dev_minor,
    };
    let mountinfo = descriptor(unsafe {
        libc::open(
            c"/proc/thread-self/mountinfo".as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )
    })?;
    if !mountinfo.metadata().map_err(|_| StoreError::Io)?.is_file() {
        return Err(StoreError::Unsupported);
    }
    let mut fs = std::mem::MaybeUninit::<libc::statfs>::uninit();
    if unsafe { libc::fstatfs(mountinfo.as_raw_fd(), fs.as_mut_ptr()) } != 0 {
        return Err(StoreError::Io);
    }
    if unsafe { fs.assume_init() }.f_type != libc::PROC_SUPER_MAGIC {
        return Err(StoreError::Unsupported);
    }
    require_ext4_mountinfo(
        std::io::BufReader::new(mountinfo.take(MOUNTINFO_LIMIT + 1)),
        identity,
    )
}

fn decimal(bytes: &[u8]) -> Result<u64> {
    if bytes.is_empty() {
        return Err(StoreError::Unsupported);
    }
    bytes.iter().try_fold(0u64, |value, byte| {
        if !byte.is_ascii_digit() {
            return Err(StoreError::Unsupported);
        }
        value
            .checked_mul(10)
            .and_then(|value| value.checked_add(u64::from(byte - b'0')))
            .ok_or(StoreError::Unsupported)
    })
}

/// Admits the store's mount when mountinfo has exactly one line for its mount id, and that line
/// is whole, well formed and names ext4 on the store's device. Only that line is held to the
/// format: any other mount's line, which another account may shape (a FUSE mount point with a
/// control byte in it, say), is passed over by its first field alone and never held in full.
fn require_ext4_mountinfo(mut mountinfo: impl BufRead, identity: MountIdentity) -> Result<()> {
    let mut matched = false;
    let mut total = 0u64;
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = (&mut mountinfo)
            .take(MOUNTINFO_LINE_LIMIT as u64 + 1)
            .read_until(b'\n', &mut line)
            .map_err(|_| StoreError::Io)?;
        if read == 0 {
            break;
        }
        total += read as u64;
        let ours = line
            .split(|byte| *byte == b' ' || *byte == b'\n')
            .next()
            .is_some_and(|field| decimal(field) == Ok(identity.mount_id));
        let record = match line.strip_suffix(b"\n") {
            Some(record) => record,
            // The store's own line longer than any the kernel writes, or a table cut short.
            None if ours || line.len() <= MOUNTINFO_LINE_LIMIT => {
                return Err(StoreError::Unsupported)
            }
            None => {
                total += skip_line(&mut mountinfo)?;
                &[]
            }
        };
        if total > MOUNTINFO_LIMIT {
            return Err(StoreError::Unsupported);
        }
        if ours {
            if matched {
                return Err(StoreError::Unsupported);
            }
            require_ext4_record(record, identity)?;
            matched = true;
        }
    }
    if matched {
        Ok(())
    } else {
        Err(StoreError::Unsupported)
    }
}

/// Passes over the rest of a line, and says how many bytes that was. A line that never ends
/// is a table cut short.
fn skip_line(mountinfo: &mut impl BufRead) -> Result<u64> {
    let mut skipped = 0u64;
    loop {
        let buffer = mountinfo.fill_buf().map_err(|_| StoreError::Io)?;
        if buffer.is_empty() {
            return Err(StoreError::Unsupported);
        }
        let (taken, ended) = match buffer.iter().position(|byte| *byte == b'\n') {
            Some(end) => (end + 1, true),
            None => (buffer.len(), false),
        };
        mountinfo.consume(taken);
        skipped += taken as u64;
        if ended {
            return Ok(skipped);
        }
    }
}

/// The store's own mountinfo line, without its newline, held to the whole format.
fn require_ext4_record(line: &[u8], identity: MountIdentity) -> Result<()> {
    let fields: Vec<_> = line.split(|byte| *byte == b' ').collect();
    if fields.len() < 10
        || fields.iter().any(|field| field.is_empty())
        || line.iter().any(|byte| byte.is_ascii_control())
    {
        return Err(StoreError::Unsupported);
    }
    let separator = fields
        .iter()
        .position(|field| *field == b"-")
        .ok_or(StoreError::Unsupported)?;
    if separator < 6
        || fields.len() != separator + 4
        || !fields[3].starts_with(b"/")
        || !fields[4].starts_with(b"/")
    {
        return Err(StoreError::Unsupported);
    }
    decimal(fields[1])?;
    let mut device = fields[2].split(|byte| *byte == b':');
    let major = decimal(device.next().ok_or(StoreError::Unsupported)?)?;
    let minor = decimal(device.next().ok_or(StoreError::Unsupported)?)?;
    if device.next().is_some()
        || major != u64::from(identity.device_major)
        || minor != u64::from(identity.device_minor)
        || fields[separator + 1] != b"ext4"
    {
        return Err(StoreError::Unsupported);
    }
    Ok(())
}

pub(super) fn flush(file: &File) -> Result<()> {
    if unsafe { libc::fsync(file.as_raw_fd()) } != 0 {
        return Err(StoreError::Io);
    }
    Ok(())
}

pub(super) fn clear_errno() {
    unsafe { *libc::__errno_location() = 0 };
}

#[cfg(feature = "installed-paths")]
pub(super) fn create_installed(path: &Path) -> Result<()> {
    if path != rdx_control::installed_lan_root().map_err(|_| StoreError::UnsafePath)? {
        return Err(StoreError::UnsafePath);
    }
    create_installed_with_flush(path, &mut flush)
}

#[cfg(feature = "installed-paths")]
fn create_installed_with_flush(
    path: &Path,
    flush_parent: &mut impl FnMut(&File) -> Result<()>,
) -> Result<()> {
    let components = path_components(path)?;
    let suffix = [
        b".local".as_slice(),
        b"share",
        b"rdx",
        rdx_control::CHANNEL.as_bytes(),
        b"LAN",
    ];
    if components.len() <= suffix.len() || !components.ends_with(&suffix) {
        return Err(StoreError::UnsafePath);
    }
    let create_from = components.len() - suffix.len();
    let mut directory = descriptor(unsafe {
        libc::open(
            c"/".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    })?;
    Directory::directory_policy(&directory, false, false)?;
    for (index, component) in components.iter().enumerate() {
        let name = CString::new(*component).map_err(|_| StoreError::UnsafePath)?;
        if index >= create_from {
            admit_filesystem(&directory)?;
            if unsafe { libc::mkdirat(directory.as_raw_fd(), name.as_ptr(), 0o700) } != 0
                && std::io::Error::last_os_error().raw_os_error() != Some(libc::EEXIST)
            {
                return Err(StoreError::Io);
            }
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
        Directory::directory_policy(&child, index >= create_from + 2, false)?;
        if index >= create_from {
            admit_filesystem(&child)?;
            flush_parent(&directory)?;
        }
        directory = child;
    }
    flush_parent(&directory)?;
    Directory::open(path).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

    const IDENTITY: MountIdentity = MountIdentity {
        mount_id: 42,
        device_major: 8,
        device_minor: 1,
    };
    const EXT4_RECORD: &[u8] = b"42 1 8:1 / /fixture rw - ext4 /dev/example rw\n";

    #[test]
    fn ext4_mountinfo_matches_exact_descriptor_identity() {
        assert_eq!(require_ext4_mountinfo(EXT4_RECORD, IDENTITY), Ok(()));
        assert_eq!(
            require_ext4_mountinfo(
                b"7 1 8:1 / /fixture rw - ext2 /dev/example rw\n42 7 8:1 /escaped\\040root /nonutf8\xff rw shared:3 future:yes - ext4 /dev/example rw\n".as_slice(),
                IDENTITY,
            ),
            Ok(())
        );
        assert_eq!(
            require_ext4_mountinfo(
                b"0 1 0:0 / / rw - ext4 none rw\n".as_slice(),
                MountIdentity {
                    mount_id: 0,
                    device_major: 0,
                    device_minor: 0
                },
            ),
            Ok(())
        );
    }

    #[test]
    fn ext4_mountinfo_rejects_wrong_missing_or_duplicate_identity() {
        for record in [
            b"41 1 8:1 / /fixture rw - ext4 none rw\n".as_slice(),
            b"42 1 9:1 / /fixture rw - ext4 none rw\n",
            b"42 1 8:2 / /fixture rw - ext4 none rw\n",
            b"42 1 8:1 / /fixture rw - ext2 none rw\n",
            b"42 1 8:1 / /fixture rw - ext3 none rw\n",
            b"42 1 8:1 / /fixture rw - ext4.fake none rw\n",
        ] {
            assert_eq!(
                require_ext4_mountinfo(record, IDENTITY),
                Err(StoreError::Unsupported)
            );
        }
        for duplicate in [EXT4_RECORD, b"42 1 8:2 / /fixture rw - ext2 none rw\n"] {
            let bytes = [EXT4_RECORD, duplicate].concat();
            assert_eq!(
                require_ext4_mountinfo(bytes.as_slice(), IDENTITY),
                Err(StoreError::Unsupported)
            );
        }
    }

    #[test]
    fn ext4_mountinfo_passes_over_other_mounts_whatever_their_lines_hold() {
        let long = [
            b"7 1 0:9 / /".as_slice(),
            &[b'x'; MOUNTINFO_LINE_LIMIT],
            b" rw - fuse x rw\n",
        ]
        .concat();
        for other in [
            b"7 1 0:9 / /mnt/\x01name rw - fuse.example x rw\n".as_slice(),
            b"7 invalid 8:1 / / rw - tmpfs none rw\n",
            b"7 1 0:9 / /mnt\r rw - fuse x rw\n",
            b"not a mount line\n",
            b"\n",
            &long,
        ] {
            for bytes in [[EXT4_RECORD, other].concat(), [other, EXT4_RECORD].concat()] {
                assert_eq!(
                    require_ext4_mountinfo(bytes.as_slice(), IDENTITY),
                    Ok(()),
                    "{:?}",
                    String::from_utf8_lossy(other)
                );
            }
        }
    }

    #[test]
    fn ext4_mountinfo_rejects_malformed_and_truncated_records() {
        for record in [
            b"".as_slice(),
            b"\n",
            b"42 1 8:1 / /fixture rw - ext4 none rw",
            b"42 1 8:1 / /fixture - ext4 none rw\n",
            b"42 1 8:1 / /fixture rw ext4 none rw\n",
            b"42 1 8:1 / /fixture rw - ext4 none\n",
            b"42 1 8:1 / /fixture rw - ext4 none rw extra\n",
            b"42 1 8:1 / /fixture  rw - ext4 none rw\n",
            b"42 1 8:1 relative /fixture rw - ext4 none rw\n",
            b"42 1 8:1 / relative rw - ext4 none rw\n",
            b"42 1 8:1 / /fixture\t rw - ext4 none rw\n",
            b"42 1 8:1 / /fixture rw - ext4 none rw\r\n",
            b"42 1 8:1 / /fixture\x01 rw - ext4 none rw\n",
        ] {
            assert_eq!(
                require_ext4_mountinfo(record, IDENTITY),
                Err(StoreError::Unsupported)
            );
        }
        // A table that ends inside another mount's line was cut short.
        let bytes = [EXT4_RECORD, b"7 1 0:9 / /mnt rw - fuse x rw"].concat();
        assert_eq!(
            require_ext4_mountinfo(bytes.as_slice(), IDENTITY),
            Err(StoreError::Unsupported)
        );
    }

    #[test]
    fn ext4_mountinfo_rejects_invalid_and_overflowing_numbers() {
        for (index, value) in [
            (0, "+42"),
            (0, "-42"),
            (0, "4x"),
            (0, "18446744073709551616"),
            (1, "bad"),
            (1, "18446744073709551616"),
            (2, "8"),
            (2, "8:1:2"),
            (2, ":1"),
            (2, "8:"),
            (2, "4294967296:1"),
            (2, "8:4294967296"),
            (2, "18446744073709551616:1"),
            (2, "8:-1"),
        ] {
            let mut fields = vec![
                "42", "1", "8:1", "/", "/fixture", "rw", "-", "ext4", "none", "rw",
            ];
            fields[index] = value;
            let record = fields.join(" ") + "\n";
            assert_eq!(
                require_ext4_mountinfo(record.as_bytes(), IDENTITY),
                Err(StoreError::Unsupported)
            );
        }
    }

    #[test]
    fn ext4_mountinfo_bounds_the_store_mounts_own_line() {
        let prefix = b"42 1 8:1 / /fixture rw future:";
        let suffix = b" - ext4 none rw\n";
        let mut record = prefix.to_vec();
        record.resize(MOUNTINFO_LINE_LIMIT + 1 - suffix.len(), b'x');
        record.extend_from_slice(suffix);
        assert_eq!(require_ext4_mountinfo(record.as_slice(), IDENTITY), Ok(()));
        record.insert(prefix.len(), b'x');
        assert_eq!(
            require_ext4_mountinfo(record.as_slice(), IDENTITY),
            Err(StoreError::Unsupported)
        );
    }

    #[test]
    fn statx_capability_failures_remain_distinct_from_io_failures() {
        for errno in [libc::ENOSYS, libc::EOPNOTSUPP] {
            assert_eq!(statx_failure(Some(errno)), StoreError::Unsupported);
        }
        for errno in [
            None,
            Some(libc::EBADF),
            Some(libc::EFAULT),
            Some(libc::EINVAL),
            Some(libc::EACCES),
        ] {
            assert_eq!(statx_failure(errno), StoreError::Io);
        }
    }

    #[test]
    #[ignore = "retained descriptor role for an isolated native mount fixture"]
    fn native_mount_admission_role() {
        use std::io::BufRead;

        if std::env::var("RDX_MOUNT_ADMISSION_UNSHARE").as_deref() == Ok("1") {
            assert_eq!(unsafe { libc::unshare(libc::CLONE_NEWNS) }, 0);
            assert_eq!(
                unsafe {
                    libc::mount(
                        std::ptr::null(),
                        c"/".as_ptr(),
                        std::ptr::null(),
                        libc::MS_REC | libc::MS_PRIVATE,
                        std::ptr::null(),
                    )
                },
                0
            );
        }
        let path = std::env::var_os("RDX_MOUNT_ADMISSION_PATH").expect("fixture directory path");
        let directory = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(path)
            .unwrap();
        let metadata = directory.metadata().unwrap();
        let mut input = std::io::stdin().lock();
        for _ in 0..64 {
            let result = match admit_filesystem(&directory) {
                Ok(()) => "admitted",
                Err(StoreError::Unsupported) => "unsupported",
                Err(StoreError::Io) => "io",
                Err(error) => panic!("unexpected admission error: {error:?}"),
            };
            println!(
                "{}",
                serde_json::json!({"event": "admission", "result": result,
                "device": metadata.dev(), "inode": metadata.ino(), "tid": unsafe { libc::syscall(libc::SYS_gettid) }})
            );
            std::io::stdout().flush().unwrap();
            let mut command = Vec::new();
            (&mut input)
                .take(65)
                .read_until(b'\n', &mut command)
                .unwrap();
            match command.as_slice() {
                b"exit\n" => return,
                b"recheck\n" => {}
                _ => panic!("expected bounded recheck or exit command"),
            }
        }
        panic!("mount fixture exceeded 64 observations");
    }

    struct Home(std::path::PathBuf);
    impl Home {
        fn new() -> Self {
            let suffix: String = crate::lan::random::<16>()
                .unwrap()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            let path = super::super::super::test_root().join(format!("rdx-lan-home-{suffix}"));
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .unwrap();
            Self(path)
        }
        fn store(&self) -> std::path::PathBuf {
            self.0
                .join(".local/share/rdx")
                .join(rdx_control::CHANNEL)
                .join("LAN")
        }
    }
    impl Drop for Home {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn acl(file: &File, default: bool) {
        let mut bytes = 2u32.to_le_bytes().to_vec();
        let named_uid = if unsafe { libc::geteuid() } == 65534 {
            65533
        } else {
            65534
        };
        for (tag, permissions, uid) in [
            (1u16, if default { 7u16 } else { 6 }, u32::MAX),
            (2, 4, named_uid),
            (4, 0, u32::MAX),
            (16, 0, u32::MAX),
            (32, 0, u32::MAX),
        ] {
            bytes.extend_from_slice(&tag.to_le_bytes());
            bytes.extend_from_slice(&permissions.to_le_bytes());
            bytes.extend_from_slice(&uid.to_le_bytes());
        }
        let name = if default {
            c"system.posix_acl_default"
        } else {
            c"system.posix_acl_access"
        };
        assert_eq!(
            unsafe {
                libc::fsetxattr(
                    file.as_raw_fd(),
                    name.as_ptr(),
                    bytes.as_ptr().cast(),
                    bytes.len(),
                    0,
                )
            },
            0,
            "native ACL fixture must be established"
        );
    }

    #[test]
    fn native_admission_and_checked_file_directory_flush() {
        let home = Home::new();
        let directory = File::open(&home.0).unwrap();
        admit_filesystem(&directory).unwrap();
        no_acl_grants(&directory).unwrap();
        flush(&directory).unwrap();
        let file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(home.0.join("document"))
            .unwrap();
        no_acl_grants(&file).unwrap();
        flush(&file).unwrap();
        assert_eq!(
            admit_filesystem(&File::open("/proc").unwrap()),
            Err(StoreError::Unsupported)
        );
    }

    #[test]
    fn masked_access_and_default_acls_are_rejected() {
        let home = Home::new();
        let file = std::fs::OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(home.0.join("document"))
            .unwrap();
        acl(&file, false);
        assert_eq!(file.metadata().unwrap().mode() & 0o7777, 0o600);
        assert_eq!(no_acl_grants(&file), Err(StoreError::UnsafePath));
        let directory = File::open(&home.0).unwrap();
        acl(&directory, true);
        assert_eq!(directory.metadata().unwrap().mode() & 0o7777, 0o700);
        assert_eq!(no_acl_grants(&directory), Err(StoreError::UnsafePath));
        assert!(matches!(
            Directory::open(&home.0),
            Err(StoreError::UnsafePath)
        ));
        assert_eq!(
            create_installed_with_flush(&home.store(), &mut flush),
            Err(StoreError::UnsafePath)
        );
        assert!(!home.0.join(".local").exists());
    }

    #[test]
    fn installed_retry_flushes_existing_entries_and_final_directory() {
        let home = Home::new();
        let path = home.store();
        let mut first = 0;
        assert_eq!(
            create_installed_with_flush(&path, &mut |_| {
                first += 1;
                Err(StoreError::Io)
            }),
            Err(StoreError::Io)
        );
        assert_eq!(first, 1);
        assert!(home.0.join(".local").is_dir());
        assert!(!home.0.join(".local/share").exists());
        for _ in 0..2 {
            let mut count = 0;
            create_installed_with_flush(&path, &mut |directory| {
                count += 1;
                flush(directory)
            })
            .unwrap();
            assert_eq!(count, 6);
        }
        for relative in [
            ".local/share/rdx".to_owned(),
            format!(".local/share/rdx/{}", rdx_control::CHANNEL),
            format!(".local/share/rdx/{}/LAN", rdx_control::CHANNEL),
        ] {
            assert_eq!(
                std::fs::metadata(home.0.join(relative)).unwrap().mode() & 0o7777,
                0o700
            );
        }
        Directory::open(&path).unwrap();
    }

    #[test]
    fn installed_provisioning_rejects_invalid_suffix_missing_home_and_symlinks() {
        let home = Home::new();
        for path in [
            home.0.join("RDX/development/LAN"),
            home.0.join(".local/share/rdx/unknown/LAN"),
            home.0.join(format!(
                "missing/.local/share/rdx/{}/LAN",
                rdx_control::CHANNEL
            )),
        ] {
            assert!(create_installed_with_flush(&path, &mut flush).is_err());
        }
        assert!(!home.0.join("missing").exists());
        assert!(!home.0.join(".local").exists());
        std::os::unix::fs::symlink(&home.0, home.0.join(".local")).unwrap();
        assert!(create_installed_with_flush(&home.store(), &mut flush).is_err());
        assert!(!home.0.join("share").exists());
    }

    #[test]
    fn existing_nonprivate_rdx_directory_is_not_repaired() {
        let home = Home::new();
        create_installed_with_flush(&home.store(), &mut flush).unwrap();
        let root = home.0.join(".local/share/rdx");
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            create_installed_with_flush(&home.store(), &mut flush),
            Err(StoreError::UnsafePath)
        );
        assert_eq!(std::fs::metadata(root).unwrap().mode() & 0o7777, 0o755);
    }
}
