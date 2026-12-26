//! Private Windows boundary for protected LAN state.
#![allow(dead_code)]

use super::{
    documents::{IdentityDocument, Inbound, OutboundDocument},
    Contention, DeviceIdentity, ExperimentalStoreChannel, StoreError,
};
use ring::{rand::SystemRandom, signature::Ed25519KeyPair};
use std::{
    ffi::{c_void, OsStr},
    fs::File,
    io::{Read, Write},
    mem::{offset_of, size_of, size_of_val, zeroed},
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle},
    },
    path::{Component, Path, PathBuf, Prefix},
    ptr::{null, null_mut},
    sync::Arc,
    time::{Duration, Instant},
};
#[cfg(feature = "installed-paths")]
use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, GetLastError, LocalFree, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND,
        ERROR_HANDLE_EOF, ERROR_LOCK_VIOLATION, ERROR_PATH_NOT_FOUND, ERROR_SHARING_VIOLATION,
        GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
    },
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
        },
        CreateWellKnownSid, EqualSid, GetAce, GetLengthSid, GetTokenInformation, IsValidSid,
        TokenUser, WinBuiltinAdministratorsSid, WinLocalSystemSid, ACCESS_ALLOWED_ACE, ACE_HEADER,
        ACL, DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSID, SECURITY_ATTRIBUTES,
        TOKEN_QUERY, TOKEN_USER,
    },
    Storage::FileSystem::{
        CreateFileW, FileAttributeTagInfo, FileIdInfo, FileRenameInfoEx, FileStandardInfo,
        FindClose, FindFirstStreamW, FindNextStreamW, FindStreamInfoStandard, GetDriveTypeW,
        GetFileInformationByHandleEx, GetVolumeInformationByHandleW, LockFileEx, MoveFileExW,
        SetFileInformationByHandle, CREATE_NEW, DELETE, FILE_ATTRIBUTE_DIRECTORY,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES,
        FILE_READ_DATA, FILE_RENAME_INFO, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        FILE_STANDARD_INFO, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
        MOVEFILE_WRITE_THROUGH, OPEN_EXISTING, READ_CONTROL, WIN32_FIND_STREAM_DATA,
    },
    System::{
        SystemServices::{FILE_NAMED_STREAMS, FILE_PERSISTENT_ACLS},
        Threading::{GetCurrentProcess, OpenProcessToken},
        WindowsProgramming::{
            DRIVE_FIXED, FILE_RENAME_FLAG_POSIX_SEMANTICS, FILE_RENAME_FLAG_REPLACE_IF_EXISTS,
        },
        IO::OVERLAPPED,
    },
};
use zeroize::Zeroizing;

type Result<T> = std::result::Result<T, StoreError>;

#[cfg(feature = "host")]
mod inbound;
mod outbound;
mod role_slots;
#[cfg(feature = "host")]
pub(super) use inbound::open;
pub(super) use outbound::open_outbound;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileId {
    volume: u64,
    bytes: [u8; 16],
}

struct Pinned {
    path: PathBuf,
    handle: File,
    id: FileId,
    private: bool,
}

pub(super) struct Directory {
    chain: Vec<Pinned>,
    sid: Vec<u8>,
}

fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(Some(0)).collect()
}

fn handle(file: &File) -> HANDLE {
    file.as_raw_handle() as HANDLE
}

fn replaceable(path: &Path, directory: bool) -> bool {
    let is_replaced = |name| {
        matches!(name, "inbound.json" | "outbound.json") || pending(name) || private_sibling(name)
    };
    !directory
        && path
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(is_replaced)
}

fn private_sibling(name: &str) -> bool {
    crate::lan::sibling::KEPT_NAMES.contains(&name)
}

fn open_path(
    path: &Path,
    directory: bool,
    write: bool,
    creation: u32,
    security: *const SECURITY_ATTRIBUTES,
) -> Result<File> {
    let more = if write { GENERIC_WRITE } else { 0 };
    open_with(path, directory, more, creation, security)
}

fn open_raw(
    path: &Path,
    directory: bool,
    access: u32,
    share_delete: bool,
    creation: u32,
    security: *const SECURITY_ATTRIBUTES,
) -> std::result::Result<File, u32> {
    let flags = FILE_FLAG_OPEN_REPARSE_POINT
        | if directory {
            FILE_FLAG_BACKUP_SEMANTICS
        } else {
            0
        };
    let delete = if share_delete { FILE_SHARE_DELETE } else { 0 };
    let wide_path = wide(path.as_os_str());
    let raw = unsafe {
        CreateFileW(
            wide_path.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | delete,
            security,
            creation,
            flags,
            null_mut(),
        )
    };
    if raw == INVALID_HANDLE_VALUE {
        Err(unsafe { GetLastError() })
    } else {
        Ok(unsafe { File::from_raw_handle(raw) })
    }
}

/// Opens with the access every caller needs to check what it opened, and with `more`.
fn open_with(
    path: &Path,
    directory: bool,
    more: u32,
    creation: u32,
    security: *const SECURITY_ATTRIBUTES,
) -> Result<File> {
    let access = more
        | READ_CONTROL
        | FILE_READ_ATTRIBUTES
        | if directory {
            FILE_LIST_DIRECTORY
        } else {
            FILE_READ_DATA
        };
    // A file opened to be renamed takes the name of one that is replaced while it is open.
    let is_replaced = replaceable(path, directory) || more & DELETE != 0;
    open_raw(path, directory, access, is_replaced, creation, security).map_err(|_| StoreError::Io)
}

/// Opens a file or directory read-only for metadata and ACL inspection, sharing `DELETE` so
/// concurrent Defender scans or update swaps do not fail with `ERROR_SHARING_VIOLATION` or
/// get blocked by this check. Retries briefly if a scanner temporarily holds a conflicting handle.
#[cfg(feature = "installed-paths")]
fn open_for_inspection(path: &Path, directory: bool) -> Result<File> {
    const ATTEMPTS: usize = 5;
    const BACKOFF: Duration = Duration::from_millis(20);
    let access = READ_CONTROL | FILE_READ_ATTRIBUTES;
    for attempt in 0..ATTEMPTS {
        match open_raw(path, directory, access, true, OPEN_EXISTING, null()) {
            Ok(file) => return Ok(file),
            Err(ERROR_SHARING_VIOLATION) if attempt + 1 < ATTEMPTS => {
                std::thread::sleep(BACKOFF);
            }
            Err(_) => return Err(StoreError::Io),
        }
    }
    Err(StoreError::Io)
}

fn info<T: Default>(file: &File, class: i32) -> Result<T> {
    let mut value = T::default();
    if unsafe {
        GetFileInformationByHandleEx(
            handle(file),
            class,
            &mut value as *mut T as *mut c_void,
            size_of::<T>() as u32,
        )
    } == 0
    {
        return Err(StoreError::Io);
    }
    Ok(value)
}

fn id(file: &File) -> Result<FileId> {
    let value: FILE_ID_INFO = info(file, FileIdInfo)?;
    Ok(FileId {
        volume: value.VolumeSerialNumber,
        bytes: value.FileId.Identifier,
    })
}

fn metadata(file: &File, directory: bool) -> Result<FILE_STANDARD_INFO> {
    let tag: FILE_ATTRIBUTE_TAG_INFO = info(file, FileAttributeTagInfo)?;
    let standard: FILE_STANDARD_INFO = info(file, FileStandardInfo)?;
    if tag.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || (tag.FileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0) != directory
        || standard.Directory != directory
        || standard.DeletePending
        || (!directory && standard.NumberOfLinks != 1)
    {
        return Err(StoreError::UnsafePath);
    }
    Ok(standard)
}

fn current_sid() -> Result<Vec<u8>> {
    let mut raw = null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) } == 0 {
        return Err(StoreError::Io);
    }
    struct Token(HANDLE);
    impl Drop for Token {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
    let token = Token(raw);
    let mut len = 0;
    unsafe {
        GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut len);
    }
    if len < size_of::<TOKEN_USER>() as u32 || len > 4096 {
        return Err(StoreError::Io);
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
        return Err(StoreError::Io);
    }
    let sid = unsafe { (*(storage.as_ptr() as *const TOKEN_USER)).User.Sid };
    if sid.is_null() {
        return Err(StoreError::Io);
    }
    let size = unsafe { GetLengthSid(sid) } as usize;
    if size == 0 || size > 256 {
        return Err(StoreError::Io);
    }
    Ok(unsafe { std::slice::from_raw_parts(sid as *const u8, size) }.to_vec())
}

fn well_known(kind: i32) -> Result<Vec<u8>> {
    let mut bytes = vec![0u8; 68];
    let mut len = bytes.len() as u32;
    if unsafe { CreateWellKnownSid(kind, null_mut(), bytes.as_mut_ptr() as PSID, &mut len) } == 0 {
        return Err(StoreError::Io);
    }
    bytes.truncate(len as usize);
    Ok(bytes)
}

fn same_sid(left: PSID, right: &[u8]) -> bool {
    !left.is_null() && unsafe { EqualSid(left, right.as_ptr() as PSID) } != 0
}

fn allowed_sid(ace: *mut c_void) -> Result<PSID> {
    if ace.is_null() {
        return Err(StoreError::UnsafePath);
    }
    let header = unsafe { &*(ace as *const ACE_HEADER) };
    let sid_offset = size_of::<ACCESS_ALLOWED_ACE>() - size_of::<u32>();
    let available = (header.AceSize as usize)
        .checked_sub(sid_offset)
        .ok_or(StoreError::UnsafePath)?;
    if header.AceType != 0 || available < 8 {
        return Err(StoreError::UnsafePath);
    }
    let sid = unsafe { (ace as *mut u8).add(sid_offset) } as PSID;
    let bytes = sid as *const u8;
    let revision = unsafe { *bytes };
    let count = unsafe { *bytes.add(1) } as usize;
    let expected = 8 + 4 * count;
    if revision != 1
        || count > 15
        || expected != available
        || unsafe { IsValidSid(sid) } == 0
        || unsafe { GetLengthSid(sid) } as usize != expected
    {
        return Err(StoreError::UnsafePath);
    }
    Ok(sid)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AllowedOwner {
    /// Private pairing/key stores and channel files: owned strictly by the current user.
    UserOnly,
    /// Installed executables and their parent folder: Windows assigns `BUILTIN\Administrators`
    /// as default owner when an elevated process installs or updates them.
    UserOrAdmins,
}

fn is_allowed_owner(owner: PSID, user: &[u8], admins: &[u8], policy: AllowedOwner) -> bool {
    same_sid(owner, user) || (policy == AllowedOwner::UserOrAdmins && same_sid(owner, admins))
}

fn protected_acl(file: &File, user: &[u8]) -> Result<()> {
    protected_acl_with_owner(file, user, AllowedOwner::UserOnly)
}

fn protected_acl_with_owner(file: &File, user: &[u8], policy: AllowedOwner) -> Result<()> {
    let mut owner = null_mut();
    let mut acl: *mut ACL = null_mut();
    let mut descriptor = null_mut();
    let status = unsafe {
        GetSecurityInfo(
            handle(file),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut acl,
            null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(StoreError::UnsafePath);
    }
    struct Descriptor(*mut c_void);
    impl Drop for Descriptor {
        fn drop(&mut self) {
            unsafe {
                LocalFree(self.0);
            }
        }
    }
    let _descriptor = Descriptor(descriptor);
    if acl.is_null() {
        return Err(StoreError::UnsafePath);
    }
    let system = well_known(WinLocalSystemSid)?;
    let admins = well_known(WinBuiltinAdministratorsSid)?;
    if !is_allowed_owner(owner, user, &admins, policy) {
        return Err(StoreError::UnsafePath);
    }
    let ace_count = unsafe { (*acl).AceCount } as u32;
    if ace_count == 0 || ace_count > 32 {
        return Err(StoreError::UnsafePath);
    }
    for index in 0..ace_count {
        let mut ace = null_mut();
        if unsafe { GetAce(acl, index, &mut ace) } == 0 {
            return Err(StoreError::UnsafePath);
        }
        let sid = allowed_sid(ace)?;
        if !same_sid(sid, user) && !same_sid(sid, &system) && !same_sid(sid, &admins) {
            return Err(StoreError::UnsafePath);
        }
    }
    Ok(())
}

fn streams(path: &Path, directory: bool) -> Result<()> {
    let mut data = WIN32_FIND_STREAM_DATA::default();
    let raw = unsafe {
        FindFirstStreamW(
            wide(path.as_os_str()).as_ptr(),
            FindStreamInfoStandard,
            &mut data as *mut _ as *mut c_void,
            0,
        )
    };
    if raw == INVALID_HANDLE_VALUE {
        if directory && unsafe { GetLastError() } == ERROR_HANDLE_EOF {
            return Ok(());
        }
        return Err(StoreError::UnsafePath);
    }
    struct Find(HANDLE);
    impl Drop for Find {
        fn drop(&mut self) {
            unsafe {
                FindClose(self.0);
            }
        }
    }
    let find = Find(raw);
    if directory {
        return Err(StoreError::UnsafePath);
    }
    let end = data
        .cStreamName
        .iter()
        .position(|c| *c == 0)
        .ok_or(StoreError::UnsafePath)?;
    let unnamed: Vec<_> = OsStr::new("::$DATA").encode_wide().collect();
    if data.cStreamName[..end] != unnamed {
        return Err(StoreError::UnsafePath);
    }
    if unsafe { FindNextStreamW(find.0, &mut data as *mut _ as *mut c_void) } != 0
        || unsafe { GetLastError() } != ERROR_HANDLE_EOF
    {
        return Err(StoreError::UnsafePath);
    }
    Ok(())
}

fn checked(path: &Path, directory: bool, private: bool, sid: &[u8]) -> Result<(File, FileId)> {
    let file = open_path(path, directory, false, OPEN_EXISTING, null())?;
    metadata(&file, directory)?;
    if private {
        protected_acl(&file, sid)?;
    }
    if !directory || private {
        let before = id(&file)?;
        streams(path, directory)?;
        let reopened = open_path(path, directory, false, OPEN_EXISTING, null())?;
        if id(&reopened)? != before {
            return Err(StoreError::UnsafePath);
        }
    }
    let id = id(&file)?;
    Ok((file, id))
}

fn components(path: &Path) -> Result<Vec<PathBuf>> {
    let mut pieces = path.components();
    let Some(Component::Prefix(prefix)) = pieces.next() else {
        return Err(StoreError::UnsafePath);
    };
    if !matches!(prefix.kind(), Prefix::Disk(_)) || pieces.next() != Some(Component::RootDir) {
        return Err(StoreError::UnsafePath);
    }
    let mut root = prefix.as_os_str().to_os_string();
    root.push("\\");
    let mut paths = vec![PathBuf::from(root)];
    for piece in pieces {
        let Component::Normal(name) = piece else {
            return Err(StoreError::UnsafePath);
        };
        if name.to_string_lossy().contains(':') {
            return Err(StoreError::UnsafePath);
        }
        paths.push(paths.last().unwrap().join(name));
    }
    if paths.len() < 4 || paths.len() > 64 || paths.last() != Some(&path.to_path_buf()) {
        return Err(StoreError::UnsafePath);
    }
    Ok(paths)
}

fn ntfs_local(root: &File, drive: &Path) -> Result<()> {
    if unsafe { GetDriveTypeW(wide(drive.as_os_str()).as_ptr()) } != DRIVE_FIXED {
        return Err(StoreError::UnsafePath);
    }
    let mut filesystem = [0u16; 32];
    let mut flags = 0;
    if unsafe {
        GetVolumeInformationByHandleW(
            handle(root),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            &mut flags,
            filesystem.as_mut_ptr(),
            filesystem.len() as u32,
        )
    } == 0
    {
        return Err(StoreError::Io);
    }
    let end = filesystem
        .iter()
        .position(|c| *c == 0)
        .ok_or(StoreError::UnsafePath)?;
    if String::from_utf16_lossy(&filesystem[..end]) != "NTFS"
        || flags & FILE_PERSISTENT_ACLS == 0
        || flags & FILE_NAMED_STREAMS == 0
    {
        return Err(StoreError::UnsafePath);
    }
    Ok(())
}

/// The account's SID as security descriptor text.
fn sid_text(user: &[u8]) -> Result<String> {
    let mut text = null_mut();
    if unsafe { ConvertSidToStringSidW(user.as_ptr() as PSID, &mut text) } == 0 {
        return Err(StoreError::Io);
    }
    let mut len = 0;
    while unsafe { *text.add(len) } != 0 {
        len += 1;
    }
    let sid = String::from_utf16(unsafe { std::slice::from_raw_parts(text, len) })
        .map_err(|_| StoreError::Io);
    unsafe {
        LocalFree(text as *mut c_void);
    }
    sid
}

fn security_attributes(user: &[u8]) -> Result<(SECURITY_ATTRIBUTES, *mut c_void)> {
    let sid = sid_text(user)?;
    descriptor_attributes(&format!(
        "O:{sid}D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;{sid})"
    ))
}

/// Attributes for creating an object with the security descriptor `sddl` spells. The caller
/// frees the returned descriptor with `LocalFree`.
fn descriptor_attributes(sddl: &str) -> Result<(SECURITY_ATTRIBUTES, *mut c_void)> {
    let mut descriptor = null_mut();
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide(OsStr::new(sddl)).as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        )
    } == 0
    {
        return Err(StoreError::Io);
    }
    Ok((
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        },
        descriptor,
    ))
}

impl Directory {
    #[cfg(feature = "installed-paths")]
    pub fn create_installed(path: &Path) -> Result<()> {
        if path != rdx_control::installed_lan_root().map_err(|_| StoreError::UnsafePath)? {
            return Err(StoreError::UnsafePath);
        }
        let paths = components(path)?;
        let user = current_sid()?;
        for index in paths.len().saturating_sub(3)..paths.len() {
            let parent = &paths[index - 1];
            let _pin = Self::open_existing_chain(parent, &user, paths.len() - 3)?;
            let (attributes, descriptor) = security_attributes(&user)?;
            let created =
                unsafe { CreateDirectoryW(wide(paths[index].as_os_str()).as_ptr(), &attributes) };
            let error = unsafe { GetLastError() };
            unsafe {
                LocalFree(descriptor);
            }
            if created == 0 && error != ERROR_ALREADY_EXISTS {
                return Err(StoreError::Io);
            }
            let _check = Self::open_existing_chain(&paths[index], &user, paths.len() - 3)?;
        }
        Self::open(path).map(|_| ())
    }

    fn open_existing_chain(path: &Path, sid: &[u8], private_start: usize) -> Result<Vec<Pinned>> {
        let paths = components(path)?;
        let mut chain: Vec<Pinned> = Vec::with_capacity(paths.len());
        for (index, path) in paths.iter().enumerate() {
            let private = index >= private_start && index > 0;
            let (file, file_id) = checked(path, true, private, sid)?;
            if index == 0 {
                ntfs_local(&file, path)?;
            }
            if index > 0 && file_id.volume != chain[0].id.volume {
                return Err(StoreError::UnsafePath);
            }
            chain.push(Pinned {
                path: path.clone(),
                handle: file,
                id: file_id,
                private,
            });
        }
        Ok(chain)
    }

    pub fn open(path: &Path) -> Result<Self> {
        let sid = current_sid()?;
        let chain = Self::open_existing_chain(path, &sid, components(path)?.len() - 3)?;
        protected_acl(&chain.last().ok_or(StoreError::UnsafePath)?.handle, &sid)?;
        Ok(Self { chain, sid })
    }

    fn recheck(&self) -> Result<()> {
        for pin in &self.chain {
            metadata(&pin.handle, true)?;
            if pin.private {
                protected_acl(&pin.handle, &self.sid)?;
            }
            let (_, current) = checked(&pin.path, true, pin.private, &self.sid)?;
            if current != pin.id {
                return Err(StoreError::UnsafePath);
            }
        }
        Ok(())
    }

    fn child(&self, name: &str) -> Result<PathBuf> {
        if !matches!(
            name,
            "identity.json"
                | "inbound.json"
                | "outbound.json"
                | "identity.lock"
                | "inbound.lock"
                | "outbound.lock"
                | "inbound.role"
                | "outbound.role"
        ) && !pending(name)
        {
            return Err(StoreError::UnsafePath);
        }
        Ok(self
            .chain
            .last()
            .ok_or(StoreError::UnsafePath)?
            .path
            .join(name))
    }

    pub fn file(&self, name: &str) -> Result<Option<File>> {
        self.recheck()?;
        let path = self.child(name)?;
        let file = match open_path(&path, false, false, OPEN_EXISTING, null()) {
            Ok(file) => file,
            Err(_)
                if matches!(
                    unsafe { GetLastError() },
                    ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND
                ) =>
            {
                return Ok(None)
            }
            Err(_) => return Err(StoreError::Io),
        };
        metadata(&file, false)?;
        protected_acl(&file, &self.sid)?;
        let before = id(&file)?;
        if before.volume != self.chain[0].id.volume {
            return Err(StoreError::UnsafePath);
        }
        streams(&path, false)?;
        let reopened = open_path(&path, false, false, OPEN_EXISTING, null())?;
        if id(&reopened)? != before {
            return Err(StoreError::UnsafePath);
        }
        self.recheck()?;
        Ok(Some(file))
    }

    pub fn read(&self, name: &str, limit: usize) -> Result<Option<Vec<u8>>> {
        let Some(mut file) = self.file(name)? else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        Read::by_ref(&mut file)
            .take(limit as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| StoreError::Io)?;
        if bytes.len() > limit {
            return Err(StoreError::Corrupt);
        }
        Ok(Some(bytes))
    }

    pub fn lock(&self, name: &str, until: Instant) -> Result<File> {
        self.lock_as(name, until, Contention::Waits)
    }

    /// [`Self::lock`], where another holder of the lock is waited for until `until`, or
    /// refused at once as [`StoreError::Busy`] (`contention`).
    pub fn lock_as(&self, name: &str, until: Instant, contention: Contention) -> Result<File> {
        self.lock_with_creation(name, until, contention)
            .map(|(file, _)| file)
    }

    fn lock_with_creation(
        &self,
        name: &str,
        until: Instant,
        contention: Contention,
    ) -> Result<(File, bool)> {
        if !matches!(name, "identity.lock" | "inbound.lock" | "outbound.lock") {
            return Err(StoreError::UnsafePath);
        }
        self.recheck()?;
        let path = self.child(name)?;
        let mut created_new = false;
        if self.file(name)?.is_none() {
            let (attributes, descriptor) = security_attributes(&self.sid)?;
            let created = open_path(&path, false, true, CREATE_NEW, &attributes);
            let creation_error = unsafe { GetLastError() };
            unsafe {
                LocalFree(descriptor);
            }
            if created.is_err() && creation_error != ERROR_ALREADY_EXISTS {
                return Err(StoreError::Io);
            }
            if let Ok(file) = created {
                created_new = true;
                metadata(&file, false)?;
                protected_acl(&file, &self.sid)?;
                file.sync_all().map_err(|_| StoreError::Io)?;
            }
        }
        let file = open_path(&path, false, true, OPEN_EXISTING, null())?;
        if metadata(&file, false)?.EndOfFile != 0 {
            return Err(StoreError::Corrupt);
        }
        protected_acl(&file, &self.sid)?;
        let file_id = id(&file)?;
        if file_id.volume != self.chain[0].id.volume {
            return Err(StoreError::UnsafePath);
        }
        streams(&path, false)?;
        loop {
            if Instant::now() >= until {
                return Err(StoreError::Timeout);
            }
            let mut overlapped: OVERLAPPED = unsafe { zeroed() };
            let locked = unsafe {
                LockFileEx(
                    handle(&file),
                    LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                    0,
                    1,
                    0,
                    &mut overlapped,
                )
            };
            if locked != 0 {
                break;
            }
            if !matches!(
                unsafe { GetLastError() },
                ERROR_LOCK_VIOLATION | ERROR_SHARING_VIOLATION
            ) {
                return Err(StoreError::Io);
            }
            if contention == Contention::Refuses {
                return Err(StoreError::Busy);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        if id(&self.file(name)?.ok_or(StoreError::UnsafePath)?)? != file_id {
            return Err(StoreError::UnsafePath);
        }
        self.recheck()?;
        Ok((file, created_new))
    }

    pub fn inventory(&self) -> Result<()> {
        self.inventory_with_policy(false)
    }
    pub fn require_pristine_bootstrap(&self) -> Result<()> {
        self.inventory_with_policy(true)
    }

    fn inventory_with_policy(&self, pristine: bool) -> Result<()> {
        self.recheck()?;
        let path = &self.chain.last().ok_or(StoreError::UnsafePath)?.path;
        let mut count = 0;
        for entry in std::fs::read_dir(path).map_err(|_| StoreError::Io)? {
            let entry = entry.map_err(|_| StoreError::Io)?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| StoreError::Corrupt)?;
            if pristine && name != "identity.lock" {
                return Err(StoreError::Corrupt);
            }
            count += 1;
            if count > 14 {
                return Err(StoreError::Corrupt);
            }
            self.file(&name)?.ok_or(StoreError::UnsafePath)?;
        }
        self.recheck()
    }

    fn require_complete_bootstrap(&self) -> Result<()> {
        const EXPECTED: [&str; 6] = [
            "identity.lock",
            "inbound.lock",
            "outbound.lock",
            "inbound.role",
            "outbound.role",
            "identity.json",
        ];
        self.recheck()?;
        let root = &self.chain.last().ok_or(StoreError::UnsafePath)?.path;
        let mut seen = [false; EXPECTED.len()];
        for entry in std::fs::read_dir(root).map_err(|_| StoreError::Io)? {
            let name = entry
                .map_err(|_| StoreError::Io)?
                .file_name()
                .into_string()
                .map_err(|_| StoreError::Corrupt)?;
            let index = EXPECTED
                .iter()
                .position(|expected| *expected == name)
                .ok_or(StoreError::Corrupt)?;
            if seen[index] {
                return Err(StoreError::Corrupt);
            }
            seen[index] = true;
            self.file(&name)?.ok_or(StoreError::Corrupt)?;
        }
        if seen.iter().any(|present| !present) {
            return Err(StoreError::Corrupt);
        }
        self.recheck()
    }

    fn publish_identity(&self, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() || bytes.len() > IDENTITY_LIMIT || self.file("identity.json")?.is_some()
        {
            return Err(StoreError::Corrupt);
        }
        self.recheck()?;
        let mut nonce = [0u8; 16];
        getrandom::getrandom(&mut nonce).map_err(|_| StoreError::Io)?;
        let pending = format!(".pending-{:032x}", u128::from_le_bytes(nonce));
        let path = self.child(&pending)?;
        let target = self.child("identity.json")?;
        let (attributes, descriptor) = security_attributes(&self.sid)?;
        let created = open_path(&path, false, true, CREATE_NEW, &attributes);
        unsafe { LocalFree(descriptor) };
        let created = created?;
        // Declared before the file, so the file is closed before its name is deleted.
        let staged = Staged {
            path: &path,
            is_moved: false,
        };
        let mut file = created;
        metadata(&file, false)?;
        protected_acl(&file, &self.sid)?;
        if id(&file)?.volume != self.chain[0].id.volume {
            return Err(StoreError::UnsafePath);
        }
        file.write_all(bytes).map_err(|_| StoreError::Io)?;
        file.sync_all().map_err(|_| StoreError::Io)?;
        let staged_id = id(&file)?;
        drop(file);
        if id(&self.file(&pending)?.ok_or(StoreError::Corrupt)?)? != staged_id
            || self
                .read(&pending, IDENTITY_LIMIT)?
                .ok_or(StoreError::Corrupt)?
                != bytes
            || self.file("identity.json")?.is_some()
        {
            return Err(StoreError::Corrupt);
        }
        self.recheck()?;
        if unsafe {
            MoveFileExW(
                wide(path.as_os_str()).as_ptr(),
                wide(target.as_os_str()).as_ptr(),
                MOVEFILE_WRITE_THROUGH,
            )
        } == 0
        {
            return Err(StoreError::Io);
        }
        staged.moved();
        if id(&self.file("identity.json")?.ok_or(StoreError::Corrupt)?)? != staged_id
            || self
                .read("identity.json", IDENTITY_LIMIT)?
                .ok_or(StoreError::Corrupt)?
                != bytes
        {
            return Err(StoreError::Corrupt);
        }
        self.recheck()
    }
}

const IDENTITY_LIMIT: usize = 16 * 1024;

/// The identity's temporary file, deleted again when it goes out of scope unless it was moved
/// into place: a publication that fails at any step leaves no `.pending-` file behind. It is
/// the only temporary file this store makes (the roles' documents live in fixed slots), and
/// only while the store is first made, so there is nothing for an open to sweep: one a crash
/// left belongs to a first start that never finished, which, as on macOS and Linux, is kept
/// for the store's explicit repair rather than made again.
struct Staged<'a> {
    path: &'a Path,
    is_moved: bool,
}
impl Staged<'_> {
    fn moved(mut self) {
        self.is_moved = true;
    }
}
impl Drop for Staged<'_> {
    fn drop(&mut self) {
        if !self.is_moved {
            // Nothing is left to report to: a file this fails to delete stays, like a crash's.
            let _ = std::fs::remove_file(self.path);
        }
    }
}

fn binding(
    role: role_slots::Role,
    channel: ExperimentalStoreChannel,
    identity_key: [u8; 44],
) -> role_slots::Binding {
    role_slots::Binding {
        role,
        channel,
        identity_key,
        validate: role_slots::validate_document,
    }
}

fn read_identity(
    directory: &Directory,
    channel: ExperimentalStoreChannel,
) -> Result<DeviceIdentity> {
    let bytes = Zeroizing::new(
        directory
            .read("identity.json", IDENTITY_LIMIT)?
            .ok_or(StoreError::Corrupt)?,
    );
    let document: IdentityDocument =
        serde_json::from_slice(&bytes).map_err(|_| StoreError::Corrupt)?;
    document.identity(channel)
}

/// Reopening validates the protected layout and identity document. A role-specific
/// `RoleSlots::open` must validate its document before that role authorizes anything.
pub(super) fn bootstrap_private(
    root: &Path,
    channel: ExperimentalStoreChannel,
    until: Instant,
) -> Result<(DeviceIdentity, Arc<Directory>)> {
    let directory = Arc::new(Directory::open(root)?);
    directory.inventory()?;
    let (identity_lock, created_identity_lock) =
        directory.lock_with_creation("identity.lock", until, Contention::Waits)?;
    directory.inventory()?;
    let identity = if directory.file("identity.json")?.is_some() {
        directory.require_complete_bootstrap()?;
        read_identity(&directory, channel)?
    } else {
        if !created_identity_lock {
            return Err(StoreError::Corrupt);
        }
        directory.require_pristine_bootstrap()?;
        let generated =
            Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).map_err(|_| StoreError::Io)?;
        let pkcs8 = Zeroizing::new(generated.as_ref().to_vec());
        let identity = DeviceIdentity::from_pkcs8(&pkcs8).map_err(|_| StoreError::Corrupt)?;
        let document = IdentityDocument {
            schema: 1,
            channel,
            public_key: identity.public_key().to_vec(),
            pkcs8: pkcs8.to_vec(),
        };
        let inbound_document = Inbound::empty(channel, identity.public_key());
        let outbound_document = OutboundDocument {
            schema: 2,
            channel,
            public_key: identity.public_key().to_vec(),
            revision: 1,
            peers: Vec::new(),
            records: Vec::new(),
        };
        let key = *identity.public_key();
        let mut inbound_role = role_slots::RoleSlots::create(
            directory.clone(),
            binding(role_slots::Role::Inbound, channel, key),
            0,
            &serde_json::to_vec(&inbound_document).map_err(|_| StoreError::Corrupt)?,
            until,
        )?;
        let mut outbound_role = role_slots::RoleSlots::create(
            directory.clone(),
            binding(role_slots::Role::Outbound, channel, key),
            1,
            &serde_json::to_vec(&outbound_document).map_err(|_| StoreError::Corrupt)?,
            until,
        )?;
        if inbound_role.snapshot()?.revision != 0 || outbound_role.snapshot()?.revision != 1 {
            return Err(StoreError::Corrupt);
        }
        if Instant::now() >= until {
            return Err(StoreError::Timeout);
        }
        let bytes = Zeroizing::new(serde_json::to_vec(&document).map_err(|_| StoreError::Corrupt)?);
        directory.publish_identity(&bytes)?;
        directory.require_complete_bootstrap()?;
        if read_identity(&directory, channel)?.public_key() != identity.public_key() {
            return Err(StoreError::Corrupt);
        }
        drop((inbound_role, outbound_role));
        identity
    };
    directory.require_complete_bootstrap()?;
    if read_identity(&directory, channel)?.public_key() != identity.public_key() {
        return Err(StoreError::Corrupt);
    }
    if Instant::now() >= until {
        return Err(StoreError::Timeout);
    }
    drop(identity_lock);
    Ok((identity, directory))
}

/// The identity alone, as `bootstrap_private` reads or makes it, once both role documents
/// are found to be this key's. They are read without either role's lock, so a host holds no
/// role for having asked and an owner of either role may be running.
#[cfg(feature = "host")]
pub(super) fn identity_only(
    root: &Path,
    channel: ExperimentalStoreChannel,
    until: Instant,
) -> Result<DeviceIdentity> {
    let (identity, directory) = bootstrap_private(root, channel, until)?;
    let key = *identity.public_key();
    for role in [role_slots::Role::Inbound, role_slots::Role::Outbound] {
        role_slots::read_unlocked(&directory, binding(role, channel, key))?;
    }
    Ok(identity)
}

/// The store's folder and the public key of its one identity, read without taking a lock or
/// creating anything, the folder held to the rule every opening holds it to. None where there
/// is no store.
fn read_identity_unlocked(
    root: &Path,
    channel: ExperimentalStoreChannel,
) -> Result<Option<(Directory, [u8; 44])>> {
    match std::fs::symlink_metadata(root) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(StoreError::Io),
        Ok(_) => (),
    }
    let directory = Directory::open(root)?;
    if directory.file("identity.json")?.is_none() {
        return Ok(None);
    }
    let key = *read_identity(&directory, channel)?.public_key();
    Ok(Some((directory, key)))
}

/// The viewer role's document, from its slots as they were last committed, without its lock.
fn read_outbound_unlocked(
    directory: &Directory,
    channel: ExperimentalStoreChannel,
    key: [u8; 44],
) -> Result<OutboundDocument> {
    let binding = binding(role_slots::Role::Outbound, channel, key);
    serde_json::from_slice(&role_slots::read_unlocked(directory, binding)?.bytes)
        .map_err(|_| StoreError::Corrupt)
}

/// Reads both role documents without taking an owner lock or creating anything.
#[cfg(feature = "host-config")]
pub(super) fn read_snapshot(
    root: &Path,
    channel: ExperimentalStoreChannel,
) -> Result<Option<super::Snapshot>> {
    let Some((directory, key)) = read_identity_unlocked(root, channel)? else {
        return Ok(None);
    };
    let read = |role| role_slots::read_unlocked(&directory, binding(role, channel, key));
    let inbound: Inbound = serde_json::from_slice(&read(role_slots::Role::Inbound)?.bytes)
        .map_err(|_| StoreError::Corrupt)?;
    let outbound = read_outbound_unlocked(&directory, channel, key)?;
    Ok(Some(super::Snapshot {
        own_key: key.to_vec(),
        inbound_peers: inbound.peers,
        inbound_records: inbound.records,
        outbound_peers: outbound.peers,
        outbound_records: outbound.records,
    }))
}

#[cfg(feature = "host-config")]
pub(super) struct InboundAdminOwner {
    slots: role_slots::RoleSlots,
    identity: DeviceIdentity,
    channel: ExperimentalStoreChannel,
    current: Inbound,
}

#[cfg(feature = "host-config")]
impl InboundAdminOwner {
    pub(super) fn open(
        root: &Path,
        channel: ExperimentalStoreChannel,
        until: Instant,
    ) -> Result<Self> {
        let (identity, directory) = bootstrap_private(root, channel, until)?;
        let mut slots = role_slots::RoleSlots::open(
            directory,
            binding(role_slots::Role::Inbound, channel, *identity.public_key()),
            until,
        )?;
        let snapshot = slots.snapshot()?;
        let current: Inbound =
            serde_json::from_slice(&snapshot.bytes).map_err(|_| StoreError::Corrupt)?;
        current.validate(channel, identity.public_key())?;
        if current.revision != snapshot.revision {
            return Err(StoreError::Corrupt);
        }
        if Instant::now() >= until {
            return Err(StoreError::Timeout);
        }
        Ok(Self {
            slots,
            identity,
            channel,
            current,
        })
    }

    fn commit(&mut self, mut next: Inbound, until: Instant) -> Result<()> {
        next.revision = self
            .current
            .revision
            .checked_add(1)
            .ok_or(StoreError::Corrupt)?;
        next.validate(self.channel, self.identity.public_key())?;
        let bytes = serde_json::to_vec(&next).map_err(|_| StoreError::Corrupt)?;
        if Instant::now() >= until {
            return Err(StoreError::Timeout);
        }
        self.slots.commit(&bytes, until)?;
        self.current = next;
        if Instant::now() >= until {
            return Err(StoreError::Timeout);
        }
        Ok(())
    }

    pub(super) fn revoke(&mut self, peer: &[u8; 44], expected: u64, until: Instant) -> Result<u64> {
        if Instant::now() >= until {
            return Err(StoreError::Timeout);
        }
        let key = crate::lan::activation::model::Key::new(peer);
        let mut next = self.current.clone();
        let (generation, _) =
            crate::lan::activation::model::revoke(&mut next.peers, &key, expected, false)?;
        next.records.retain(|r| r.receipt().tuple.helper_key != key);
        self.commit(next, until)?;
        Ok(generation)
    }

    pub(super) fn reset_starts(&mut self, until: Instant) -> Result<()> {
        if Instant::now() >= until {
            return Err(StoreError::Timeout);
        }
        if self.current.debits.is_empty() {
            return Ok(());
        }
        let next = self.current.starts_reset(self.current.runtime_seconds)?;
        self.commit(next, until)
    }
}

/// The store's own public key and the viewer role's document, read without taking a lock or
/// creating anything, as [`read_snapshot`] reads it. None where there is no store.
pub(super) fn read_outbound(
    root: &Path,
    channel: ExperimentalStoreChannel,
) -> Result<Option<([u8; 44], OutboundDocument)>> {
    let Some((directory, key)) = read_identity_unlocked(root, channel)? else {
        return Ok(None);
    };
    Ok(Some((
        key,
        read_outbound_unlocked(&directory, channel, key)?,
    )))
}

fn pending(name: &str) -> bool {
    name.strip_prefix(".pending-")
        .is_some_and(|hex| hex.len() == 32 && hex.bytes().all(|c| c.is_ascii_hexdigit()))
}

/// The whole of a private file kept beside the store's directory, or None when there is
/// none. A link, a directory, a file with a second name and one larger than `limit` are
/// errors: this program wrote none of them.
#[cfg(test)]
fn read_private_sibling(path: &Path, limit: usize) -> Result<Option<Vec<u8>>> {
    read_sibling(path, |file| read_within(file, limit))
}

/// As `read_private_sibling`, for a file whose word is taken: `name` in `directory` is read
/// only when the file, the directory and the folder above it all carry the store's own
/// protection, so that no other account could have written it or put it there. No directory
/// is no file. A directory without that protection is an error also where it holds no such
/// file: nothing there says that none was saved.
pub(in crate::lan) fn read_protected_sibling(
    directory: &Path,
    name: &str,
    limit: usize,
) -> Result<Option<Vec<u8>>> {
    if open_existing(directory, true)?.is_none() {
        return Ok(None);
    }
    let sid = current_sid()?;
    let _held = protected_channel(directory, &sid)?;
    read_sibling(&directory.join(name), |file| {
        // Checked on what was opened, so that nothing put there afterwards is what is read.
        protected_acl(file, &sid)?;
        read_within(file, limit)
    })
}

#[cfg(feature = "installed-paths")]
fn same_canonical_path(resolved: &Path, program: &Path) -> bool {
    fn strip(path: &Path) -> Option<&str> {
        path.to_str()
            .map(|text| text.strip_prefix(r"\\?\").unwrap_or(text))
    }
    match (strip(resolved), strip(program)) {
        (Some(resolved), Some(program)) => resolved.eq_ignore_ascii_case(program),
        _ => resolved == program,
    }
}

/// Whether `program` is a plain file at that very path, with no link on the way to it, owned
/// by this user or Administrators and open to nobody but this user, SYSTEM and Administrators,
/// in a folder held the same way. A host starts the CLI it hands an update to only then, and
/// the RDX app the `rdx` it asks (`lan::app_cli::is_trusted`). Anything that cannot be read
/// refuses.
#[cfg(feature = "installed-paths")]
pub(in crate::lan) fn is_kept_program(program: &Path) -> bool {
    let Ok(sid) = current_sid() else {
        return false;
    };
    let Some(folder) = program.parent() else {
        return false;
    };
    let is_itself = std::fs::canonicalize(program)
        .is_ok_and(|resolved| same_canonical_path(&resolved, program));
    let is_kept = |path: &Path, directory: bool| {
        open_for_inspection(path, directory)
            .and_then(|file| {
                metadata(&file, directory)?;
                protected_acl_with_owner(&file, &sid, AllowedOwner::UserOrAdmins)
            })
            .is_ok()
    };
    is_itself && is_kept(folder, true) && is_kept(program, false)
}

/// The channel directory and the folder above it, both held open, once both are found to
/// carry the store's own protection. The store asks the same of the folder above when it
/// opens. An account that could write there could put another protected folder of this
/// user's in the channel directory's place: another channel's, with that channel's files.
fn protected_channel(directory: &Path, sid: &[u8]) -> Result<[File; 2]> {
    let above = directory.parent().ok_or(StoreError::UnsafePath)?;
    let (above, _) = checked(above, true, true, sid)?;
    let (held, _) = checked(directory, true, true, sid)?;
    Ok([above, held])
}

/// What `read` makes of the file at `path`, once that is found to be a plain file with the
/// one name, or None when there is none. A save takes the name from the file that had it, at
/// any moment after a reader opened that file. What then fails on the file that lost its name
/// says nothing of the one that has it now, which is opened in its place.
fn read_sibling<T>(path: &Path, read: impl Fn(&mut File) -> Result<T>) -> Result<Option<T>> {
    for _ in 0..3 {
        let Some(mut file) = open_existing(path, false)? else {
            return Ok(None);
        };
        match metadata(&file, false).and_then(|_| read(&mut file)) {
            Ok(value) => return Ok(Some(value)),
            Err(_) if has_no_name(&file) => {}
            Err(error) => return Err(error),
        }
    }
    Err(StoreError::Busy)
}

/// Whether the open file is in no directory any more. One that was replaced stays so, which
/// is why this is asked after a check failed and not before it.
fn has_no_name(file: &File) -> bool {
    let standard: Result<FILE_STANDARD_INFO> = info(file, FileStandardInfo);
    standard.is_ok_and(|standard| standard.NumberOfLinks == 0)
}

/// What is at `path` opened for reading, or None when nothing is there.
fn open_existing(path: &Path, directory: bool) -> Result<Option<File>> {
    match open_path(path, directory, false, OPEN_EXISTING, null()) {
        Ok(file) => Ok(Some(file)),
        Err(_)
            if matches!(
                unsafe { GetLastError() },
                ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND
            ) =>
        {
            Ok(None)
        }
        Err(_) => Err(StoreError::Io),
    }
}

fn read_within(file: &mut File, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    Read::by_ref(file)
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| StoreError::Io)?;
    if bytes.len() > limit {
        return Err(StoreError::Corrupt);
    }
    Ok(bytes)
}

/// Creates the file with the store's own protected descriptor, and gives it back still open
/// and able to be renamed. The store's directories pass nothing on to what is created in
/// them, so a file created plainly would take the access the account gives by default.
fn stage_private(path: &Path, bytes: &[u8], sid: &[u8]) -> Result<File> {
    let (attributes, descriptor) = security_attributes(sid)?;
    let created = open_with(path, false, GENERIC_WRITE | DELETE, CREATE_NEW, &attributes);
    unsafe { LocalFree(descriptor) };
    let mut file = created?;
    metadata(&file, false)?;
    protected_acl(&file, sid)?;
    file.write_all(bytes).map_err(|_| StoreError::Io)?;
    file.sync_all().map_err(|_| StoreError::Io)?;
    Ok(file)
}

/// Gives the open file the name `target`, in the place of a file already there. With these
/// semantics the file takes that place even while a reader holds the old one open, which a
/// move by path refuses. They need NTFS, which the store beside this file requires too.
fn rename_open(file: &File, target: &Path) -> Result<()> {
    let name: Vec<u16> = target.as_os_str().encode_wide().collect();
    let name_bytes = size_of_val(name.as_slice());
    // The structure ends with the name and a zero after it. Whole words keep it aligned.
    let size = offset_of!(FILE_RENAME_INFO, FileName) + name_bytes + size_of::<u16>();
    let mut buffer = vec![0u64; size.div_ceil(size_of::<u64>())];
    let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    unsafe {
        (*info).Anonymous.Flags =
            FILE_RENAME_FLAG_REPLACE_IF_EXISTS | FILE_RENAME_FLAG_POSIX_SEMANTICS;
        (*info).FileNameLength = name_bytes as u32;
        let end = (&raw mut (*info).FileName).cast::<u16>();
        std::ptr::copy_nonoverlapping(name.as_ptr(), end, name.len());
    }
    let class = FileRenameInfoEx;
    if unsafe { SetFileInformationByHandle(handle(file), class, info.cast(), size as u32) } == 0 {
        return Err(StoreError::Io);
    }
    Ok(())
}

/// A private file beside the store's directory that took its name, with the channel
/// directory still held, until [`flush`](Self::flush) writes the rename out.
#[cfg(feature = "installed-paths")]
pub(in crate::lan) struct PlacedSibling {
    file: File,
    _held: [File; 2],
}

#[cfg(feature = "installed-paths")]
impl PlacedSibling {
    /// The renamed file keeps the descriptor it was created with. Its bytes were flushed
    /// before the rename. The rename itself is only in the file system's log until that is
    /// written out, which flushing the file again does: a save reported as done must outlast
    /// a power cut, or a choice to stop sharing would come back as sharing. A reader reads
    /// the new file already when this fails.
    pub(in crate::lan) fn flush(self) -> Result<()> {
        self.file.sync_all().map_err(|_| StoreError::Io)
    }
}

/// Puts a private file beside the store's directory in the place of `name`, in one step.
/// `directory` must be the existing, protected channel directory in its protected folder: it
/// is never created here, since one made outside the store's own path is one the store later
/// refuses, and nothing is saved where `read_protected_sibling` would not read it. The
/// temporary file is named by process, so saves of one process must take turns:
/// `sibling::replace` is the way in, and sees to that.
#[cfg(feature = "installed-paths")]
pub(in crate::lan) fn place_private_sibling(
    directory: &Path,
    name: &str,
    bytes: &[u8],
) -> Result<PlacedSibling> {
    if !private_sibling(name) {
        return Err(StoreError::UnsafePath);
    }
    let sid = current_sid()?;
    let held = protected_channel(directory, &sid)?;
    let temporary = directory.join(format!(".{name}.{}", std::process::id()));
    // Left behind only by a save of this same process id that was ended midway.
    match std::fs::remove_file(&temporary) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(StoreError::Io),
        _ => {}
    }
    let placed = stage_private(&temporary, bytes, &sid).and_then(|file| {
        rename_open(&file, &directory.join(name))?;
        Ok(file)
    });
    match placed {
        Ok(file) => Ok(PlacedSibling { file, _held: held }),
        Err(error) => {
            let _ = std::fs::remove_file(&temporary);
            Err(error)
        }
    }
}

/// A disposable store root under the temporary folder whose RDX, channel, and LAN folders carry
/// the same protected owner-only descriptors as the installed location. Drop removes all of it.
#[cfg(test)]
pub(in crate::lan) struct ProtectedTestRoot(PathBuf);
#[cfg(test)]
impl ProtectedTestRoot {
    pub(in crate::lan) fn new() -> Self {
        let mut nonce = [0u8; 8];
        getrandom::getrandom(&mut nonce).unwrap();
        let base =
            std::env::temp_dir().join(format!("rdx-win-store-{:016x}", u64::from_le_bytes(nonce)));
        std::fs::create_dir(&base).unwrap();
        let sid = current_sid().unwrap();
        let mut next = base.clone();
        for name in ["RDX", "development", "LAN"] {
            next.push(name);
            let (attributes, descriptor) = security_attributes(&sid).unwrap();
            let created = unsafe { CreateDirectoryW(wide(next.as_os_str()).as_ptr(), &attributes) };
            unsafe {
                LocalFree(descriptor);
            }
            assert_ne!(created, 0);
        }
        Self(base)
    }
    pub(in crate::lan) fn root(&self) -> PathBuf {
        self.0.join("RDX").join("development").join("LAN")
    }
    /// Saves `bytes` as `name` in the channel directory the way no save of this program
    /// does: the file is this account's own and lets every other account in as well.
    pub(in crate::lan) fn save_open_to_all(&self, name: &str, bytes: &[u8]) {
        let sid = sid_text(&current_sid().unwrap()).unwrap();
        let open_to_all = format!("O:{sid}D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;{sid})(A;;FA;;;WD)");
        let (attributes, descriptor) = descriptor_attributes(&open_to_all).unwrap();
        let path = self.root().with_file_name(name);
        let created = open_with(&path, false, GENERIC_WRITE, CREATE_NEW, &attributes);
        unsafe { LocalFree(descriptor) };
        created.unwrap().write_all(bytes).unwrap();
    }
}
#[cfg(test)]
impl Drop for ProtectedTestRoot {
    fn drop(&mut self) {
        // A dropped async owner closes its handles on its own thread shortly after the test ends.
        let until = Instant::now() + Duration::from_secs(5);
        while let Err(error) = std::fs::remove_dir_all(&self.0) {
            // Panicking again while a failed test unwinds would abort the whole test binary.
            if std::thread::panicking() {
                return;
            }
            assert!(Instant::now() < until, "test store cleanup failed: {error}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{InboundCommand, InboundReply};
    use super::inbound::Owner;
    use super::*;
    use crate::lan::activation::model::{InboundRecord, Key, Peer, PeerState, Receipt, Tuple};
    use std::io::Write;
    use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, ReplaceFileW};

    use super::ProtectedTestRoot as Fixture;

    /// A save of a private sibling as `sibling::replace` makes one.
    fn replace_private_sibling(directory: &Path, name: &str, bytes: &[u8]) -> Result<()> {
        place_private_sibling(directory, name, bytes)?.flush()
    }

    fn create_private_file(directory: &Directory, name: &str, bytes: &[u8]) {
        let path = directory.child(name).unwrap();
        let (attributes, descriptor) = security_attributes(&directory.sid).unwrap();
        let created = open_path(&path, false, true, CREATE_NEW, &attributes);
        unsafe {
            LocalFree(descriptor);
        }
        let mut file = created.unwrap();
        file.write_all(bytes).unwrap();
        file.sync_all().unwrap();
    }

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    #[test]
    fn private_bootstrap_creates_and_reopens_without_owning_role_locks() {
        let fixture = Fixture::new();
        let (identity, directory) = bootstrap_private(
            &fixture.root(),
            ExperimentalStoreChannel::Development,
            deadline(),
        )
        .unwrap();
        let key = *identity.public_key();
        assert_eq!(std::fs::read_dir(fixture.root()).unwrap().count(), 6);
        let mut inbound = role_slots::RoleSlots::open(
            directory.clone(),
            binding(
                role_slots::Role::Inbound,
                ExperimentalStoreChannel::Development,
                key,
            ),
            deadline(),
        )
        .unwrap();
        let mut outbound = role_slots::RoleSlots::open(
            directory.clone(),
            binding(
                role_slots::Role::Outbound,
                ExperimentalStoreChannel::Development,
                key,
            ),
            deadline(),
        )
        .unwrap();
        assert_eq!(inbound.snapshot().unwrap().revision, 0);
        assert_eq!(outbound.snapshot().unwrap().revision, 1);
        let prior: Inbound = serde_json::from_slice(&inbound.snapshot().unwrap().bytes).unwrap();
        let charged = prior.charged(0, [1; 16]).unwrap();
        inbound
            .commit(&serde_json::to_vec(&charged).unwrap(), deadline())
            .unwrap();
        let (reopened, directory) = bootstrap_private(
            &fixture.root(),
            ExperimentalStoreChannel::Development,
            deadline(),
        )
        .unwrap();
        assert_eq!(reopened.public_key(), &key);
        assert_eq!(inbound.snapshot().unwrap().revision, 1);
        drop((inbound, outbound, identity, reopened, directory));
    }

    #[test]
    fn private_bootstrap_preserves_partial_state() {
        for name in [
            "inbound.lock",
            "inbound.role",
            "outbound.role",
            "inbound.json",
            ".pending-00000000000000000000000000000004",
        ] {
            let fixture = Fixture::new();
            let directory = Directory::open(&fixture.root()).unwrap();
            create_private_file(&directory, name, b"partial");
            drop(directory);
            assert!(matches!(
                bootstrap_private(
                    &fixture.root(),
                    ExperimentalStoreChannel::Development,
                    deadline()
                ),
                Err(StoreError::Corrupt)
            ));
            assert_eq!(
                std::fs::read(fixture.root().join(name)).unwrap(),
                b"partial"
            );
            assert!(!fixture.root().join("identity.json").exists());
        }
        let fixture = Fixture::new();
        let directory = Directory::open(&fixture.root()).unwrap();
        drop(directory.lock("identity.lock", deadline()).unwrap());
        assert!(matches!(
            bootstrap_private(
                &fixture.root(),
                ExperimentalStoreChannel::Development,
                deadline()
            ),
            Err(StoreError::Corrupt)
        ));
        assert!(!fixture.root().join("identity.json").exists());
    }

    #[test]
    fn private_bootstrap_rejects_wrong_channel() {
        let fixture = Fixture::new();
        let (identity, directory) = bootstrap_private(
            &fixture.root(),
            ExperimentalStoreChannel::Development,
            deadline(),
        )
        .unwrap();
        drop((identity, directory));
        assert!(matches!(
            bootstrap_private(
                &fixture.root(),
                ExperimentalStoreChannel::Release,
                deadline()
            ),
            Err(StoreError::Corrupt)
        ));
    }

    #[test]
    fn role_open_rejects_identity_replaced_after_bootstrap() {
        let fixture = Fixture::new();
        let (identity, directory) = bootstrap_private(
            &fixture.root(),
            ExperimentalStoreChannel::Development,
            deadline(),
        )
        .unwrap();
        drop((identity, directory));
        let generated = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        let replacement = DeviceIdentity::from_pkcs8(generated.as_ref()).unwrap();
        let document = IdentityDocument {
            schema: 1,
            channel: ExperimentalStoreChannel::Development,
            public_key: replacement.public_key().to_vec(),
            pkcs8: generated.as_ref().to_vec(),
        };
        let bytes = Zeroizing::new(serde_json::to_vec(&document).unwrap());
        std::fs::write(fixture.root().join("identity.json"), &*bytes).unwrap();
        let (replaced, directory) = bootstrap_private(
            &fixture.root(),
            ExperimentalStoreChannel::Development,
            deadline(),
        )
        .unwrap();
        assert!(matches!(
            role_slots::RoleSlots::open(
                directory.clone(),
                binding(
                    role_slots::Role::Inbound,
                    ExperimentalStoreChannel::Development,
                    *replaced.public_key()
                ),
                deadline()
            ),
            Err(StoreError::Corrupt)
        ));
        assert_eq!(std::fs::read_dir(fixture.root()).unwrap().count(), 6);
    }

    #[test]
    fn private_bootstrap_rejects_identity_document_key_mismatch() {
        let fixture = Fixture::new();
        let (_, directory) = bootstrap_private(
            &fixture.root(),
            ExperimentalStoreChannel::Development,
            deadline(),
        )
        .unwrap();
        let bytes = Zeroizing::new(
            directory
                .read("identity.json", IDENTITY_LIMIT)
                .unwrap()
                .unwrap(),
        );
        let mut document: IdentityDocument = serde_json::from_slice(&bytes).unwrap();
        document.public_key[43] ^= 1;
        let damaged = Zeroizing::new(serde_json::to_vec(&document).unwrap());
        drop(directory);
        std::fs::write(fixture.root().join("identity.json"), &*damaged).unwrap();
        assert!(matches!(
            bootstrap_private(
                &fixture.root(),
                ExperimentalStoreChannel::Development,
                deadline()
            ),
            Err(StoreError::Corrupt)
        ));
    }

    #[test]
    fn private_bootstrap_rejects_extra_file_after_publication() {
        let fixture = Fixture::new();
        let (_, directory) = bootstrap_private(
            &fixture.root(),
            ExperimentalStoreChannel::Development,
            deadline(),
        )
        .unwrap();
        create_private_file(&directory, "outbound.json", b"legacy");
        drop(directory);
        assert!(matches!(
            bootstrap_private(
                &fixture.root(),
                ExperimentalStoreChannel::Development,
                deadline()
            ),
            Err(StoreError::Corrupt)
        ));
        assert!(fixture.root().join("identity.json").exists());
    }

    #[test]
    fn private_bootstrap_preserves_identity_when_a_role_is_missing() {
        let fixture = Fixture::new();
        let (_, directory) = bootstrap_private(
            &fixture.root(),
            ExperimentalStoreChannel::Development,
            deadline(),
        )
        .unwrap();
        let identity = Zeroizing::new(
            directory
                .read("identity.json", IDENTITY_LIMIT)
                .unwrap()
                .unwrap(),
        );
        drop(directory);
        std::fs::remove_file(fixture.root().join("outbound.role")).unwrap();
        assert!(matches!(
            bootstrap_private(
                &fixture.root(),
                ExperimentalStoreChannel::Development,
                deadline()
            ),
            Err(StoreError::Corrupt)
        ));
        assert_eq!(
            std::fs::read(fixture.root().join("identity.json")).unwrap(),
            identity.as_slice()
        );
    }

    #[test]
    fn identity_publisher_does_not_replace_existing_identity() {
        let fixture = Fixture::new();
        let (_, directory) = bootstrap_private(
            &fixture.root(),
            ExperimentalStoreChannel::Development,
            deadline(),
        )
        .unwrap();
        let original = Zeroizing::new(
            directory
                .read("identity.json", IDENTITY_LIMIT)
                .unwrap()
                .unwrap(),
        );
        assert_eq!(
            directory.publish_identity(b"replacement"),
            Err(StoreError::Corrupt)
        );
        assert_eq!(
            directory
                .read("identity.json", IDENTITY_LIMIT)
                .unwrap()
                .unwrap(),
            original.as_slice()
        );
    }

    #[test]
    fn open_role_handle_allows_same_directory_replacement() {
        let fixture = Fixture::new();
        let directory = Directory::open(&fixture.root()).unwrap();
        let temporary = ".pending-00000000000000000000000000000001";
        create_private_file(&directory, "inbound.json", b"old");
        create_private_file(&directory, temporary, b"new");
        let old = directory.file("inbound.json").unwrap().unwrap();
        let old_id = id(&old).unwrap();
        let target = directory.child("inbound.json").unwrap();
        let source = directory.child(temporary).unwrap();

        assert_ne!(
            unsafe {
                ReplaceFileW(
                    wide(target.as_os_str()).as_ptr(),
                    wide(source.as_os_str()).as_ptr(),
                    null(),
                    0,
                    null(),
                    null(),
                )
            },
            0,
            "ReplaceFileW failed: {}",
            unsafe { GetLastError() }
        );
        let replacement = directory.file("inbound.json").unwrap().unwrap();
        assert_ne!(id(&replacement).unwrap(), old_id);
        assert_eq!(directory.read("inbound.json", 16).unwrap().unwrap(), b"new");
        drop((old, replacement, directory));
    }

    #[test]
    fn held_lock_file_cannot_be_renamed_or_replaced() {
        let fixture = Fixture::new();
        let directory = Directory::open(&fixture.root()).unwrap();
        let lock = directory
            .lock("identity.lock", Instant::now() + Duration::from_secs(1))
            .unwrap();
        let lock_id = id(&lock).unwrap();
        let temporary = ".pending-00000000000000000000000000000002";
        create_private_file(&directory, temporary, b"replacement");
        let target = directory.child("identity.lock").unwrap();
        let source = directory.child(temporary).unwrap();
        let renamed = directory
            .child(".pending-00000000000000000000000000000003")
            .unwrap();

        assert_eq!(
            unsafe {
                ReplaceFileW(
                    wide(target.as_os_str()).as_ptr(),
                    wide(source.as_os_str()).as_ptr(),
                    null(),
                    0,
                    null(),
                    null(),
                )
            },
            0
        );
        assert_eq!(
            unsafe {
                MoveFileExW(
                    wide(target.as_os_str()).as_ptr(),
                    wide(renamed.as_os_str()).as_ptr(),
                    0,
                )
            },
            0
        );
        assert_eq!(
            id(&directory.file("identity.lock").unwrap().unwrap()).unwrap(),
            lock_id
        );
        assert!(directory.file(temporary).unwrap().is_some());
        drop((lock, directory));
    }

    #[test]
    fn a_private_sibling_is_replaced_whole_under_the_stores_own_protection() {
        for name in crate::lan::sibling::KEPT_NAMES {
            let fixture = Fixture::new();
            let channel = fixture.root().parent().unwrap().to_path_buf();
            let path = channel.join(name);
            assert_eq!(read_private_sibling(&path, 16), Ok(None));
            replace_private_sibling(&channel, name, b"first").unwrap();
            // A reader that still holds the file must not stop the next save.
            let reader = open_path(&path, false, false, OPEN_EXISTING, null()).unwrap();
            replace_private_sibling(&channel, name, b"second").unwrap();
            // The new file is already the one under the name, whatever the reader still holds.
            assert_eq!(
                read_private_sibling(&path, 16).unwrap().as_deref(),
                Some(&b"second"[..])
            );
            drop(reader);
            let saved = open_path(&path, false, false, OPEN_EXISTING, null()).unwrap();
            protected_acl(&saved, &current_sid().unwrap()).unwrap();
            drop(saved);
            // The file and the store's directory: the temporary file was renamed away.
            assert_eq!(std::fs::read_dir(&channel).unwrap().count(), 2);
            assert_eq!(
                read_private_sibling(&path, 5),
                Err(StoreError::Corrupt),
                "a file over the limit was read"
            );
            // The store beside it still opens.
            bootstrap_private(
                &fixture.root(),
                ExperimentalStoreChannel::Development,
                deadline(),
            )
            .unwrap();
        }
    }

    #[test]
    fn a_sibling_that_decides_is_read_only_under_the_stores_own_protection() {
        const NAME: &str = "lan-hosting.json";
        let fixture = Fixture::new();
        let channel = fixture.root().parent().unwrap().to_path_buf();
        assert_eq!(read_protected_sibling(&channel, NAME, 16), Ok(None));
        assert_eq!(
            read_protected_sibling(&channel.join("missing"), NAME, 16),
            Ok(None)
        );
        replace_private_sibling(&channel, NAME, b"saved").unwrap();
        assert_eq!(
            read_protected_sibling(&channel, NAME, 16)
                .unwrap()
                .as_deref(),
            Some(&b"saved"[..])
        );
        assert_eq!(
            read_protected_sibling(&channel, NAME, 4),
            Err(StoreError::Corrupt)
        );
        // This account's own file and directory, which also let every other account in.
        let sid = current_sid().unwrap();
        let text = sid_text(&sid).unwrap();
        let open_to_all =
            format!("O:{text}D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;{text})(A;;FA;;;WD)");
        std::fs::remove_file(channel.join(NAME)).unwrap();
        fixture.save_open_to_all(NAME, b"saved");
        assert_eq!(
            read_protected_sibling(&channel, NAME, 16),
            Err(StoreError::UnsafePath)
        );
        let open = channel.parent().unwrap().join("open");
        let (attributes, descriptor) = descriptor_attributes(&open_to_all).unwrap();
        let created = unsafe { CreateDirectoryW(wide(open.as_os_str()).as_ptr(), &attributes) };
        unsafe { LocalFree(descriptor) };
        assert_ne!(created, 0);
        // With no file in it either: nothing there says that none was saved.
        assert_eq!(
            read_protected_sibling(&open, NAME, 16),
            Err(StoreError::UnsafePath)
        );
        drop(stage_private(&open.join(NAME), b"saved", &sid).unwrap());
        assert_eq!(
            read_protected_sibling(&open, NAME, 16),
            Err(StoreError::UnsafePath)
        );
        // A protected folder with a protected file, in a folder that lets every other account
        // in: one of them could put another protected folder of this account's in its place.
        let inner = open.join("development");
        let (attributes, descriptor) = security_attributes(&sid).unwrap();
        let created = unsafe { CreateDirectoryW(wide(inner.as_os_str()).as_ptr(), &attributes) };
        unsafe { LocalFree(descriptor) };
        assert_ne!(created, 0);
        drop(stage_private(&inner.join(NAME), b"saved", &sid).unwrap());
        assert_eq!(
            read_protected_sibling(&inner, NAME, 16),
            Err(StoreError::UnsafePath)
        );
        // Nothing is saved where it would not be read.
        assert_eq!(
            replace_private_sibling(&inner, NAME, b"again"),
            Err(StoreError::UnsafePath)
        );
    }

    #[test]
    fn a_private_sibling_is_saved_while_another_process_has_not_finished_its_save() {
        const NAME: &str = "lan-name-sharing.json";
        let fixture = Fixture::new();
        let channel = fixture.root().parent().unwrap().to_path_buf();
        let path = channel.join(NAME);
        let sid = current_sid().unwrap();
        // What another process holds between renaming its file and closing it.
        let unfinished = stage_private(&channel.join(".elsewhere"), b"first", &sid).unwrap();
        rename_open(&unfinished, &path).unwrap();
        replace_private_sibling(&channel, NAME, b"second").unwrap();
        drop(unfinished);
        assert_eq!(
            read_private_sibling(&path, 16).unwrap().as_deref(),
            Some(&b"second"[..])
        );
    }

    #[test]
    fn a_private_sibling_is_saved_only_into_an_existing_protected_directory() {
        const NAME: &str = "lan-name-sharing.json";
        let fixture = Fixture::new();
        let channel = fixture.root().parent().unwrap().to_path_buf();
        let missing = channel.join("missing");
        assert!(replace_private_sibling(&missing, NAME, b"{}").is_err());
        assert!(!missing.exists(), "the directory was created");
        // This account's own directory, which also lets every other account in.
        let open = channel.parent().unwrap().join("open");
        let sid = sid_text(&current_sid().unwrap()).unwrap();
        let (attributes, descriptor) = descriptor_attributes(&format!(
            "O:{sid}D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;{sid})(A;;FA;;;WD)"
        ))
        .unwrap();
        let created = unsafe { CreateDirectoryW(wide(open.as_os_str()).as_ptr(), &attributes) };
        unsafe { LocalFree(descriptor) };
        assert_ne!(created, 0);
        assert_eq!(
            replace_private_sibling(&open, NAME, b"{}"),
            Err(StoreError::UnsafePath)
        );
        assert_eq!(std::fs::read_dir(&open).unwrap().count(), 0);
        assert_eq!(
            replace_private_sibling(&channel, "inbound.json", b"{}"),
            Err(StoreError::UnsafePath)
        );
        assert_eq!(std::fs::read_dir(&channel).unwrap().count(), 1);
    }

    #[test]
    fn protected_empty_inventory_and_lock_deadline() {
        let fixture = Fixture::new();
        let directory = Directory::open(&fixture.root()).unwrap();
        directory.inventory().unwrap();
        let first = directory
            .lock("identity.lock", Instant::now() + Duration::from_secs(1))
            .unwrap();
        directory.require_pristine_bootstrap().unwrap();
        assert_eq!(
            directory
                .lock("identity.lock", Instant::now() + Duration::from_millis(30))
                .unwrap_err(),
            StoreError::Timeout
        );
        drop(first);
        let second = directory
            .lock("identity.lock", Instant::now() + Duration::from_secs(1))
            .unwrap();
        drop(second);
        drop(directory);
    }

    #[test]
    fn inventory_rejects_extra_name_and_stream() {
        let fixture = Fixture::new();
        let directory = Directory::open(&fixture.root()).unwrap();
        std::fs::write(fixture.root().join("stray"), []).unwrap();
        assert_eq!(directory.inventory(), Err(StoreError::UnsafePath));
        std::fs::remove_file(fixture.root().join("stray")).unwrap();
        let lock = directory
            .lock("identity.lock", Instant::now() + Duration::from_secs(1))
            .unwrap();
        drop(lock);
        std::fs::write(
            format!("{}:extra", fixture.root().join("identity.lock").display()),
            b"x",
        )
        .unwrap();
        assert_eq!(directory.inventory(), Err(StoreError::UnsafePath));
        drop(directory);
    }

    #[test]
    fn directory_stream_blocks_open_and_inventory() {
        let fixture = Fixture::new();
        let directory = Directory::open(&fixture.root()).unwrap();
        std::fs::write(format!("{}:extra:$DATA", fixture.root().display()), b"x").unwrap();
        assert!(matches!(
            Directory::open(&fixture.root()),
            Err(StoreError::UnsafePath)
        ));
        assert_eq!(directory.inventory(), Err(StoreError::UnsafePath));
        drop(directory);
    }

    #[test]
    fn truncated_ace_sid_is_rejected() {
        let mut storage = [0u32; 6];
        let ace = storage.as_mut_ptr() as *mut ACCESS_ALLOWED_ACE;
        unsafe {
            (*ace).Header.AceType = 0;
            (*ace).Header.AceSize = 16;
            let sid = (ace as *mut u8).add(8);
            *sid = 1;
            *sid.add(1) = 2;
        }
        assert!(matches!(
            allowed_sid(ace as *mut c_void),
            Err(StoreError::UnsafePath)
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn inbound_actor_persists_debits_and_reopens_without_a_new_identity() {
        let fixture = Fixture::new();
        let (identity, instance, budget) = open(
            fixture.root(),
            ExperimentalStoreChannel::Development,
            tokio::time::Instant::now() + Duration::from_secs(5),
        )
        .await
        .unwrap();
        budget
            .charge(tokio::time::Instant::now() + Duration::from_secs(5))
            .await
            .unwrap();
        assert!(matches!(
            budget
                .weak()
                .request(
                    InboundCommand::Charge,
                    tokio::time::Instant::now() + Duration::from_secs(5),
                )
                .await,
            Ok(InboundReply::Unit)
        ));
        drop(budget);

        let mut reopened = Owner::open(
            &fixture.root(),
            ExperimentalStoreChannel::Development,
            deadline(),
        )
        .unwrap();
        assert_eq!(reopened.identity.public_key(), identity.public_key());
        assert_ne!(reopened.instance, instance);
        let snapshot = reopened.reconcile().unwrap();
        assert_eq!(snapshot.revision, 2);
        assert_eq!(snapshot.debits.len(), 2);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn public_host_opens_an_owned_invitation() {
        let fixture = Fixture::new();
        let host = crate::lan::ExperimentalLanHost::open(
            fixture.root(),
            ExperimentalStoreChannel::Development,
            tokio::time::Instant::now() + Duration::from_secs(5),
        )
        .await
        .unwrap();
        host.open_invitation(crate::lan::PairingCode::generate().unwrap())
            .await
            .unwrap();
        drop(host);
        let mut reopened = Owner::open(
            &fixture.root(),
            ExperimentalStoreChannel::Development,
            deadline(),
        )
        .unwrap();
        assert_eq!(reopened.reconcile().unwrap().revision, 0);
    }

    /// Saves, in the store of `fixture`, a viewer paired at generation 0 and its approved
    /// receipt, as a pairing leaves them. Gives back the viewer's key and the receipt.
    fn save_a_paired_viewer(fixture: &Fixture) -> (Key, Receipt) {
        let initial = Owner::open(
            &fixture.root(),
            ExperimentalStoreChannel::Development,
            deadline(),
        )
        .unwrap();
        let host_key = Key::new(initial.identity.public_key());
        drop(initial);
        let generated = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        let helper = DeviceIdentity::from_pkcs8(generated.as_ref()).unwrap();
        let helper_key = Key::new(helper.public_key());
        let (identity, directory) = bootstrap_private(
            &fixture.root(),
            ExperimentalStoreChannel::Development,
            deadline(),
        )
        .unwrap();
        let mut slots = role_slots::RoleSlots::open(
            directory,
            binding(
                role_slots::Role::Inbound,
                ExperimentalStoreChannel::Development,
                *identity.public_key(),
            ),
            deadline(),
        )
        .unwrap();
        let snapshot = slots.snapshot().unwrap();
        let mut saved: Inbound = serde_json::from_slice(&snapshot.bytes).unwrap();
        saved.revision += 1;
        saved.peers.push(Peer {
            key: helper_key.clone(),
            generation: 0,
            state: PeerState::Paired,
        });
        let receipt = Receipt {
            tuple: Tuple {
                version: 2,
                suite: 1,
                scope: 2,
                host_key,
                helper_key: helper_key.clone(),
                instance: [1; 16],
                pairing: [2; 16],
                transaction: [3; 16],
                context: [4; 32],
                remaining_ms: 30_000,
                host_generation: 0,
                helper_generation: 0,
            },
            id: [5; 16],
        };
        saved.records.push(InboundRecord::Approved(receipt.clone()));
        slots
            .commit(&serde_json::to_vec(&saved).unwrap(), deadline())
            .unwrap();
        drop(slots);
        (helper_key, receipt)
    }

    /// "Rejected" is the store's answer that a peer is not paired. A host tells a viewer
    /// so, and the person at the viewer then forgets the pairing. A store that no longer
    /// reads what it left on disk knows nothing of any peer, and must never give that
    /// answer: a still-paired viewer would be told to forget a good pairing.
    #[test]
    fn a_store_that_no_longer_reads_its_pairings_never_answers_that_a_peer_is_not_paired() {
        use crate::lan::session::lease::Grant;
        let fixture = Fixture::new();
        let (helper_key, receipt) = save_a_paired_viewer(&fixture);
        let channel = ExperimentalStoreChannel::Development;
        let mut owner = Owner::open(&fixture.root(), channel, deadline()).unwrap();
        let check = || InboundCommand::CheckPeer(helper_key.clone(), 0);
        assert!(owner.execute(check(), deadline()).is_ok());

        // A stream on the store's directory is something the store did not leave there.
        std::fs::write(format!("{}:extra:$DATA", fixture.root().display()), b"x").unwrap();
        let found = owner.execute(check(), deadline()).err();
        assert_eq!(found, Some(StoreError::UnsafePath));
        // From here on the store reads nothing, whatever it is asked.
        let asked_again = owner.execute(check(), deadline()).err();
        assert_eq!(asked_again, Some(StoreError::Corrupt));
        let approval = InboundCommand::Authorize(receipt, Grant::fixture(), deadline());
        let approved = owner.execute(approval, deadline()).err();
        assert_eq!(approved, Some(StoreError::Corrupt));
    }

    #[test]
    fn inbound_actor_checks_saved_approval_and_persists_revocation() {
        let fixture = Fixture::new();
        let (helper_key, _) = save_a_paired_viewer(&fixture);

        let mut owner = Owner::open(
            &fixture.root(),
            ExperimentalStoreChannel::Development,
            deadline(),
        )
        .unwrap();
        assert!(matches!(
            owner.execute(InboundCommand::CheckPeer(helper_key.clone(), 0), deadline()),
            Ok(InboundReply::Unit)
        ));
        assert!(matches!(
            owner.execute(
                InboundCommand::Revoke {
                    key: helper_key.clone(),
                    expected: 0,
                    repair: false,
                },
                deadline(),
            ),
            Ok(InboundReply::Revoked(1, None))
        ));
        drop(owner);
        let mut reopened = Owner::open(
            &fixture.root(),
            ExperimentalStoreChannel::Development,
            deadline(),
        )
        .unwrap();
        assert!(matches!(
            reopened.execute(InboundCommand::CheckPeer(helper_key, 0), deadline()),
            Err(StoreError::Rejected)
        ));
        assert!(reopened.reconcile().unwrap().records.is_empty());
    }

    #[test]
    fn kept_program_accepts_case_differences_and_concurrent_delete_handles_but_rejects_open_acls() {
        let fixture = Fixture::new();
        let original_channel = fixture.root().parent().unwrap().to_path_buf();
        let channel = std::fs::canonicalize(&original_channel).unwrap();
        let sid = current_sid().unwrap();
        let program = channel.join("rdx.exe");
        drop(stage_private(&program, b"bin", &sid).unwrap());

        assert!(is_kept_program(&program));
        let original_program = original_channel.join("rdx.exe");
        let canonical = std::fs::canonicalize(&program).unwrap();
        if !same_canonical_path(&canonical, &original_program) {
            assert!(!is_kept_program(&original_program));
        }

        // Drive-letter and directory case differences in saved CLI paths must not cause refusal.
        let plain = canonical
            .to_str()
            .unwrap()
            .strip_prefix(r"\\?\")
            .unwrap_or(canonical.to_str().unwrap());
        let toggled: String = plain
            .chars()
            .map(|c| {
                if c.is_ascii_uppercase() {
                    c.to_ascii_lowercase()
                } else {
                    c.to_ascii_uppercase()
                }
            })
            .collect();
        assert!(is_kept_program(Path::new(&toggled)));
        assert!(!same_canonical_path(
            Path::new(r"\\?\C:\Real\rdx.exe"),
            Path::new(r"C:\Link\rdx.exe"),
        ));

        // Concurrent handles with DELETE access (update swaps / Defender scans) must not fail
        // kept-program inspection with ERROR_SHARING_VIOLATION.
        let held_file = open_raw(
            &program,
            false,
            DELETE | FILE_READ_DATA,
            true,
            OPEN_EXISTING,
            null(),
        )
        .unwrap();
        let held_dir = open_raw(
            &channel,
            true,
            DELETE | FILE_LIST_DIRECTORY,
            true,
            OPEN_EXISTING,
            null(),
        )
        .unwrap();
        assert!(is_kept_program(&program));
        drop((held_file, held_dir));

        // Strict DACL allowlist remains enforced for kept programs.
        let open_name = "open-rdx.exe";
        fixture.save_open_to_all(open_name, b"bin");
        assert!(!is_kept_program(&channel.join(open_name)));
    }

    #[test]
    fn allowed_owner_permits_admins_only_for_kept_programs() {
        let user = current_sid().unwrap();
        let admins = well_known(WinBuiltinAdministratorsSid).unwrap();
        let system = well_known(WinLocalSystemSid).unwrap();
        let user_psid = user.as_ptr() as PSID;
        let admins_psid = admins.as_ptr() as PSID;
        let system_psid = system.as_ptr() as PSID;

        assert!(is_allowed_owner(
            user_psid,
            &user,
            &admins,
            AllowedOwner::UserOnly
        ));
        assert!(!is_allowed_owner(
            admins_psid,
            &user,
            &admins,
            AllowedOwner::UserOnly
        ));
        assert!(!is_allowed_owner(
            system_psid,
            &user,
            &admins,
            AllowedOwner::UserOnly
        ));

        assert!(is_allowed_owner(
            user_psid,
            &user,
            &admins,
            AllowedOwner::UserOrAdmins
        ));
        assert!(is_allowed_owner(
            admins_psid,
            &user,
            &admins,
            AllowedOwner::UserOrAdmins
        ));
        assert!(!is_allowed_owner(
            system_psid,
            &user,
            &admins,
            AllowedOwner::UserOrAdmins
        ));
    }
}
