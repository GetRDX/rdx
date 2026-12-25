//! NTFS first-install boundary for a pinned Windows component archive.

use crate::component_version::{self, ComponentProfile};
use crate::windows_component_archive::{
    extract_fixture_with, pin_bounds, verify_archive, ComponentKind, ComponentPin,
};
use sha2::{Digest, Sha256};
use std::{
    ffi::{c_void, OsStr},
    fs::File,
    io::{self, Read, Write},
    mem::{size_of, zeroed},
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle},
    },
    path::{Component, Path, PathBuf, Prefix},
    ptr::{null, null_mut},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, GetLastError, LocalFree, ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS,
        ERROR_HANDLE_EOF, ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION, GENERIC_WRITE, HANDLE,
        INVALID_HANDLE_VALUE,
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
        CreateDirectoryW, CreateFileW, FileAttributeTagInfo, FileIdInfo, FileRenameInfo,
        FileStandardInfo, FindClose, FindFirstStreamW, FindNextStreamW, FindStreamInfoStandard,
        GetDriveTypeW, GetFileInformationByHandleEx, GetVolumeInformationByHandleW, LockFileEx,
        SetFileInformationByHandle, CREATE_NEW, DELETE, FILE_ATTRIBUTE_DIRECTORY,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES,
        FILE_READ_DATA, FILE_RENAME_INFO, FILE_RENAME_INFO_0, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, FILE_STANDARD_INFO, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
        OPEN_EXISTING, READ_CONTROL, WIN32_FIND_STREAM_DATA,
    },
    System::{
        SystemServices::{FILE_NAMED_STREAMS, FILE_PERSISTENT_ACLS},
        Threading::{GetCurrentProcess, OpenProcessToken},
        WindowsProgramming::DRIVE_FIXED,
        IO::OVERLAPPED,
    },
};

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}
fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(Some(0)).collect()
}
fn handle(file: &File) -> HANDLE {
    file.as_raw_handle() as HANDLE
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileId {
    volume: u64,
    bytes: [u8; 16],
}

struct Pin {
    path: PathBuf,
    file: File,
    id: FileId,
    private: bool,
}
struct Directory {
    chain: Vec<Pin>,
    sid: Vec<u8>,
}

fn open(
    path: &Path,
    directory: bool,
    write: bool,
    creation: u32,
    security: *const SECURITY_ATTRIBUTES,
) -> io::Result<File> {
    let access = READ_CONTROL
        | FILE_READ_ATTRIBUTES
        | if directory {
            FILE_LIST_DIRECTORY
        } else {
            FILE_READ_DATA
        }
        | if write { GENERIC_WRITE } else { 0 };
    let flags = FILE_FLAG_OPEN_REPARSE_POINT
        | if directory {
            FILE_FLAG_BACKUP_SEMANTICS
        } else {
            0
        };
    let raw = unsafe {
        CreateFileW(
            wide(path.as_os_str()).as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            security,
            creation,
            flags,
            null_mut(),
        )
    };
    if raw == INVALID_HANDLE_VALUE {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { File::from_raw_handle(raw) })
    }
}

fn open_rename_source(path: &Path, directory: bool) -> io::Result<File> {
    let raw = unsafe {
        CreateFileW(
            wide(path.as_os_str()).as_ptr(),
            READ_CONTROL
                | FILE_READ_ATTRIBUTES
                | if directory {
                    FILE_LIST_DIRECTORY
                } else {
                    FILE_READ_DATA
                }
                | DELETE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            null(),
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT
                | if directory {
                    FILE_FLAG_BACKUP_SEMANTICS
                } else {
                    0
                },
            null_mut(),
        )
    };
    if raw == INVALID_HANDLE_VALUE {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { File::from_raw_handle(raw) })
    }
}

fn rename_into(source: &File, destination_parent: &Pin, name: &OsStr) -> io::Result<()> {
    let component: Vec<u16> = name.encode_wide().collect();
    if component.is_empty()
        || component
            .iter()
            .any(|unit| *unit == 0 || *unit == b'\\' as u16)
    {
        return Err(invalid("invalid Windows component destination name"));
    }
    if id(&destination_parent.file)? != destination_parent.id {
        return Err(invalid("Windows component destination parent replaced"));
    }
    let name = wide(destination_parent.path.join(name).as_os_str());
    let name_bytes = name
        .len()
        .checked_sub(1)
        .and_then(|len| len.checked_mul(size_of::<u16>()))
        .ok_or_else(|| invalid("invalid Windows component destination name"))?;
    let buffer_bytes = size_of::<FILE_RENAME_INFO>()
        .checked_add(name_bytes)
        .ok_or_else(|| invalid("invalid Windows component destination name"))?;
    let name_bytes = u32::try_from(name_bytes)
        .map_err(|_| invalid("invalid Windows component destination name"))?;
    let buffer_bytes = u32::try_from(buffer_bytes)
        .map_err(|_| invalid("invalid Windows component destination name"))?;
    let mut buffer = vec![0usize; (buffer_bytes as usize).div_ceil(size_of::<usize>())];
    let rename = buffer.as_mut_ptr() as *mut FILE_RENAME_INFO;
    unsafe {
        (*rename).Anonymous = FILE_RENAME_INFO_0 {
            ReplaceIfExists: false,
        };
        // Windows 11 NTFS rejected RootDirectory here; pinned ancestors deny delete sharing.
        (*rename).RootDirectory = null_mut();
        (*rename).FileNameLength = name_bytes;
        std::ptr::copy_nonoverlapping(name.as_ptr(), (*rename).FileName.as_mut_ptr(), name.len());
    }
    if unsafe {
        SetFileInformationByHandle(
            handle(source),
            FileRenameInfo,
            rename as *const c_void,
            buffer_bytes,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn info<T: Default>(file: &File, class: i32) -> io::Result<T> {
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
        return Err(io::Error::last_os_error());
    }
    Ok(value)
}
fn id(file: &File) -> io::Result<FileId> {
    let value: FILE_ID_INFO = info(file, FileIdInfo)?;
    Ok(FileId {
        volume: value.VolumeSerialNumber,
        bytes: value.FileId.Identifier,
    })
}
fn metadata(file: &File, directory: bool) -> io::Result<FILE_STANDARD_INFO> {
    let tag: FILE_ATTRIBUTE_TAG_INFO = info(file, FileAttributeTagInfo)?;
    let standard: FILE_STANDARD_INFO = info(file, FileStandardInfo)?;
    if tag.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || (tag.FileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0) != directory
        || standard.Directory != directory
        || standard.DeletePending
        || (!directory && standard.NumberOfLinks != 1)
    {
        return Err(invalid("unsafe Windows component path member"));
    }
    Ok(standard)
}

fn current_sid() -> io::Result<Vec<u8>> {
    let mut raw = null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) } == 0 {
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
    let token = Token(raw);
    let mut len = 0;
    unsafe {
        GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut len);
    }
    if len < size_of::<TOKEN_USER>() as u32 || len > 4096 {
        return Err(invalid("invalid Windows account token"));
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
        return Err(invalid("missing Windows account SID"));
    }
    let size = unsafe { GetLengthSid(sid) } as usize;
    if size == 0 || size > 256 {
        return Err(invalid("invalid Windows account SID"));
    }
    Ok(unsafe { std::slice::from_raw_parts(sid as *const u8, size) }.to_vec())
}
fn well_known(kind: i32) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0u8; 68];
    let mut len = bytes.len() as u32;
    if unsafe { CreateWellKnownSid(kind, null_mut(), bytes.as_mut_ptr() as PSID, &mut len) } == 0 {
        return Err(io::Error::last_os_error());
    }
    bytes.truncate(len as usize);
    Ok(bytes)
}
fn same_sid(left: PSID, right: &[u8]) -> bool {
    !left.is_null() && unsafe { EqualSid(left, right.as_ptr() as PSID) } != 0
}
fn allowed_sid(ace: *mut c_void) -> io::Result<PSID> {
    if ace.is_null() {
        return Err(invalid("invalid Windows component ACL"));
    }
    let header = unsafe { &*(ace as *const ACE_HEADER) };
    let offset = size_of::<ACCESS_ALLOWED_ACE>() - size_of::<u32>();
    let available = (header.AceSize as usize)
        .checked_sub(offset)
        .ok_or_else(|| invalid("invalid Windows component ACL"))?;
    if header.AceType != 0 || available < 8 {
        return Err(invalid("unsafe Windows component ACL"));
    }
    let sid = unsafe { (ace as *mut u8).add(offset) } as PSID;
    let bytes = sid as *const u8;
    let count = unsafe { *bytes.add(1) } as usize;
    let expected = 8 + 4 * count;
    if unsafe { *bytes } != 1
        || count > 15
        || expected != available
        || unsafe { IsValidSid(sid) } == 0
        || unsafe { GetLengthSid(sid) } as usize != expected
    {
        return Err(invalid("invalid Windows component ACL SID"));
    }
    Ok(sid)
}
fn protected_acl(file: &File, user: &[u8]) -> io::Result<()> {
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
        return Err(invalid("cannot inspect Windows component ACL"));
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
    if !same_sid(owner, user) || acl.is_null() {
        return Err(invalid("foreign Windows component owner or ACL"));
    }
    let system = well_known(WinLocalSystemSid)?;
    let admins = well_known(WinBuiltinAdministratorsSid)?;
    let count = unsafe { (*acl).AceCount } as u32;
    if count == 0 || count > 32 {
        return Err(invalid("invalid Windows component ACL"));
    }
    for index in 0..count {
        let mut ace = null_mut();
        if unsafe { GetAce(acl, index, &mut ace) } == 0 {
            return Err(invalid("invalid Windows component ACL"));
        }
        let sid = allowed_sid(ace)?;
        if !same_sid(sid, user) && !same_sid(sid, &system) && !same_sid(sid, &admins) {
            return Err(invalid("foreign Windows component ACL grant"));
        }
    }
    Ok(())
}
fn streams(path: &Path, directory: bool) -> io::Result<()> {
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
        return Err(invalid("invalid Windows component data stream"));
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
        return Err(invalid("Windows component directory has a data stream"));
    }
    let end = data
        .cStreamName
        .iter()
        .position(|c| *c == 0)
        .ok_or_else(|| invalid("invalid Windows component data stream"))?;
    let unnamed: Vec<_> = OsStr::new("::$DATA").encode_wide().collect();
    if data.cStreamName[..end] != unnamed {
        return Err(invalid("Windows component file has a named data stream"));
    }
    if unsafe { FindNextStreamW(find.0, &mut data as *mut _ as *mut c_void) } != 0
        || unsafe { GetLastError() } != ERROR_HANDLE_EOF
    {
        return Err(invalid("Windows component file has a named data stream"));
    }
    Ok(())
}
fn checked(path: &Path, directory: bool, private: bool, sid: &[u8]) -> io::Result<(File, FileId)> {
    let file = open(path, directory, false, OPEN_EXISTING, null())?;
    metadata(&file, directory)?;
    if private {
        protected_acl(&file, sid).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "Windows component member {}: {error}",
                    path.file_name()
                        .unwrap_or(path.as_os_str())
                        .to_string_lossy()
                ),
            )
        })?;
    }
    let before = id(&file)?;
    if private || !directory {
        streams(path, directory)?;
        let reopened = open(path, directory, false, OPEN_EXISTING, null())?;
        if id(&reopened)? != before {
            return Err(invalid("Windows component member replaced during check"));
        }
    }
    Ok((file, before))
}
fn components(path: &Path) -> io::Result<Vec<PathBuf>> {
    let mut pieces = path.components();
    let Some(Component::Prefix(prefix)) = pieces.next() else {
        return Err(invalid("Windows component root must use a local disk"));
    };
    if !matches!(prefix.kind(), Prefix::Disk(_)) || pieces.next() != Some(Component::RootDir) {
        return Err(invalid("Windows component root must use a local disk"));
    }
    let mut root = prefix.as_os_str().to_os_string();
    root.push("\\");
    let mut paths = vec![PathBuf::from(root)];
    for piece in pieces {
        let Component::Normal(name) = piece else {
            return Err(invalid("unnormalized Windows component root"));
        };
        if name.to_string_lossy().contains(':') {
            return Err(invalid("Windows component root contains a stream"));
        }
        paths.push(paths.last().unwrap().join(name));
    }
    if paths.len() < 4 || paths.len() > 64 || paths.last() != Some(&path.to_path_buf()) {
        return Err(invalid("invalid Windows component root"));
    }
    Ok(paths)
}
fn ntfs_local(root: &File, drive: &Path) -> io::Result<()> {
    if unsafe { GetDriveTypeW(wide(drive.as_os_str()).as_ptr()) } != DRIVE_FIXED {
        return Err(invalid("Windows component root must be on a fixed disk"));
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
        return Err(io::Error::last_os_error());
    }
    let end = filesystem
        .iter()
        .position(|c| *c == 0)
        .ok_or_else(|| invalid("invalid Windows component filesystem"))?;
    if String::from_utf16_lossy(&filesystem[..end]) != "NTFS"
        || flags & FILE_PERSISTENT_ACLS == 0
        || flags & FILE_NAMED_STREAMS == 0
    {
        return Err(invalid(
            "Windows component root requires NTFS ACL and stream support",
        ));
    }
    Ok(())
}
fn security_attributes(user: &[u8]) -> io::Result<(SECURITY_ATTRIBUTES, *mut c_void)> {
    let mut text = null_mut();
    if unsafe { ConvertSidToStringSidW(user.as_ptr() as PSID, &mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut len = 0;
    while unsafe { *text.add(len) } != 0 {
        len += 1;
    }
    let sid = String::from_utf16(unsafe { std::slice::from_raw_parts(text, len) })
        .map_err(|_| invalid("invalid Windows account SID"))?;
    unsafe {
        LocalFree(text as *mut c_void);
    }
    let sddl = format!("O:{sid}D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;{sid})");
    let mut descriptor = null_mut();
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide(OsStr::new(&sddl)).as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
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

fn create_private_directory(path: &Path, sid: &[u8]) -> io::Result<File> {
    let (attributes, descriptor) = security_attributes(sid)?;
    let created = unsafe { CreateDirectoryW(wide(path.as_os_str()).as_ptr(), &attributes) };
    let error = unsafe { GetLastError() };
    unsafe {
        LocalFree(descriptor);
    }
    if created == 0 {
        return Err(io::Error::from_raw_os_error(error as i32));
    }
    checked(path, true, true, sid).map(|(file, _)| file)
}

fn create_private_file(path: &Path, sid: &[u8]) -> io::Result<File> {
    let (attributes, descriptor) = security_attributes(sid)?;
    let created = open(path, false, true, CREATE_NEW, &attributes);
    unsafe {
        LocalFree(descriptor);
    }
    created
}

impl Directory {
    fn prepare(path: &Path, private_count: usize) -> io::Result<Self> {
        let paths = components(path)?;
        if private_count == 0 || private_count >= paths.len() {
            return Err(invalid("invalid Windows component private root"));
        }
        let first_private = paths.len() - private_count;
        let sid = current_sid()?;
        for index in first_private..paths.len() {
            let _parent = Self::open_existing(&paths[index - 1], &sid, first_private)?;
            let (attributes, descriptor) = security_attributes(&sid)?;
            let created =
                unsafe { CreateDirectoryW(wide(paths[index].as_os_str()).as_ptr(), &attributes) };
            let error = unsafe { GetLastError() };
            unsafe {
                LocalFree(descriptor);
            }
            if created == 0 && !matches!(error, ERROR_ALREADY_EXISTS | ERROR_FILE_EXISTS) {
                return Err(io::Error::from_raw_os_error(error as i32));
            }
            let _created = Self::open_existing(&paths[index], &sid, first_private)?;
        }
        let chain = Self::open_existing(path, &sid, first_private)?;
        Ok(Self { chain, sid })
    }
    fn open_existing(path: &Path, sid: &[u8], private_start: usize) -> io::Result<Vec<Pin>> {
        let paths = components(path)?;
        let mut chain: Vec<Pin> = Vec::with_capacity(paths.len());
        for (index, path) in paths.iter().enumerate() {
            let private = index >= private_start && index > 0;
            let (file, file_id) = checked(path, true, private, sid)?;
            if index == 0 {
                ntfs_local(&file, path)?;
            }
            if index > 0 && file_id.volume != chain[0].id.volume {
                return Err(invalid("Windows component path crosses a volume"));
            }
            chain.push(Pin {
                path: path.clone(),
                file,
                id: file_id,
                private,
            });
        }
        Ok(chain)
    }
    fn recheck(&self) -> io::Result<()> {
        for pin in &self.chain {
            metadata(&pin.file, true)?;
            if pin.private {
                protected_acl(&pin.file, &self.sid)?;
            }
            let (_, current) = checked(&pin.path, true, pin.private, &self.sid)?;
            if current != pin.id {
                return Err(invalid("Windows component ancestor replaced"));
            }
        }
        Ok(())
    }
    fn path(&self) -> &Path {
        &self.chain.last().unwrap().path
    }
    fn volume(&self) -> u64 {
        self.chain[0].id.volume
    }
    fn create_private_dir(&self, path: &Path) -> io::Result<File> {
        self.recheck()?;
        let (attributes, descriptor) = security_attributes(&self.sid)?;
        let created = unsafe { CreateDirectoryW(wide(path.as_os_str()).as_ptr(), &attributes) };
        let error = unsafe { GetLastError() };
        unsafe {
            LocalFree(descriptor);
        }
        if created == 0 {
            return Err(io::Error::from_raw_os_error(error as i32));
        }
        let (file, file_id) = checked(path, true, true, &self.sid)?;
        if file_id.volume != self.volume() {
            return Err(invalid("Windows component stage crosses a volume"));
        }
        self.recheck()?;
        Ok(file)
    }
    fn lock(&self, until: Instant) -> io::Result<File> {
        self.recheck()?;
        let path = self.path().join("viewer-install.lock");
        let (attributes, descriptor) = security_attributes(&self.sid)?;
        let created = open(&path, false, true, CREATE_NEW, &attributes);
        let error = unsafe { GetLastError() };
        unsafe {
            LocalFree(descriptor);
        }
        if created.is_err() && !matches!(error, ERROR_ALREADY_EXISTS | ERROR_FILE_EXISTS) {
            return created;
        }
        let file = if let Ok(file) = created {
            file
        } else {
            open(&path, false, true, OPEN_EXISTING, null())?
        };
        if metadata(&file, false)?.EndOfFile != 0 {
            return Err(invalid("Windows component lock contains data"));
        }
        protected_acl(&file, &self.sid)?;
        streams(&path, false)?;
        let file_id = id(&file)?;
        if file_id.volume != self.volume() {
            return Err(invalid("Windows component lock crosses a volume"));
        }
        loop {
            if Instant::now() >= until {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Windows component install lock timed out",
                ));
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
                return Err(io::Error::last_os_error());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let (_, reopened_id) = checked(&path, false, true, &self.sid)?;
        if reopened_id != file_id {
            return Err(invalid("Windows component lock replaced"));
        }
        self.recheck()?;
        Ok(file)
    }
}

/// Each pin installs beside earlier ones, so an update never fails on an older tree.
fn installed_dir(root_name: &str, pin: &ComponentPin<'_>) -> String {
    format!("{root_name}-{}", pin.archive_sha256.to_ascii_lowercase())
}

/// `dir` is the directory name on disk. Digest rows use `root_name`, the archive's root.
fn checked_tree(
    root: &Path,
    dir: &str,
    root_name: &str,
    sid: &[u8],
    volume: u64,
    pin: &ComponentPin<'_>,
) -> io::Result<FileId> {
    let mut pending = vec![root.join(dir)];
    let mut root_id = None;
    let mut rows = Vec::new();
    let mut expanded = 0u64;
    while let Some(path) = pending.pop() {
        if rows.len() >= pin.max_entries as usize {
            return Err(invalid("Windows component tree exceeds entry bound"));
        }
        let relative = path
            .strip_prefix(root)
            .map_err(|_| invalid("Windows component member escaped root"))?;
        let relative = relative
            .to_str()
            .ok_or_else(|| invalid("Windows component member has invalid name"))?
            .replace('\\', "/");
        let relative = relative
            .strip_prefix(dir)
            .map(|rest| format!("{root_name}{rest}"))
            .ok_or_else(|| invalid("Windows component member escaped root"))?;
        if relative.len() > pin.max_path_bytes as usize
            || relative.split('/').count() > pin.max_depth as usize
            || relative.bytes().any(|byte| {
                !(byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'.' | b'_' | b'-'))
            })
        {
            return Err(invalid("Windows component member has unsafe name"));
        }
        let is_dir = std::fs::symlink_metadata(&path)?.is_dir();
        let (mut file, file_id) = checked(&path, is_dir, true, sid)?;
        if root_id.is_none() {
            root_id = Some(file_id);
        }
        if file_id.volume != volume {
            return Err(invalid("Windows component tree crosses a volume"));
        }
        if is_dir {
            rows.push(serde_json::json!([relative, "directory"]));
            for child in std::fs::read_dir(&path)? {
                if pending.len() + rows.len() >= pin.max_entries as usize {
                    return Err(invalid("Windows component tree exceeds entry bound"));
                }
                pending.push(child?.path());
            }
        } else {
            let size = file.metadata()?.len();
            if size == 0 || size > pin.max_file_bytes {
                return Err(invalid("Windows component member exceeds file bound"));
            }
            expanded = expanded
                .checked_add(size)
                .filter(|value| *value <= pin.max_expanded_bytes)
                .ok_or_else(|| invalid("Windows component tree exceeds expanded bound"))?;
            let mut hash = Sha256::new();
            let mut remaining = size;
            let mut buffer = [0u8; 64 * 1024];
            while remaining != 0 {
                let count = remaining.min(buffer.len() as u64) as usize;
                file.read_exact(&mut buffer[..count])?;
                hash.update(&buffer[..count]);
                remaining -= count as u64;
            }
            if file.read(&mut buffer[..1])? != 0 {
                return Err(invalid("Windows component member changed during read"));
            }
            let digest: String = hash
                .finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            rows.push(serde_json::json!([relative, "file", size, digest]));
        }
    }
    rows.sort_by(|left, right| left[0].as_str().cmp(&right[0].as_str()));
    let digest: String = Sha256::digest(serde_json::to_vec(&rows)?)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if digest != pin.tree_sha256.to_ascii_lowercase() {
        return Err(invalid("Windows component installed tree digest mismatch"));
    }
    root_id.ok_or_else(|| invalid("empty Windows component tree"))
}

/// The caller supplies a trusted pin from the compiled catalog.
#[cfg(test)]
pub(crate) fn publish_at(
    archive: &[u8],
    pin: &ComponentPin<'_>,
    components: &Path,
    private_count: usize,
) -> io::Result<PathBuf> {
    publish_at_with(archive, pin, components, private_count, |_| Ok(()))
}

/// Checks an existing install without creating directories or trusting its manifest as a pin.
pub(crate) fn existing_at(
    pin: &ComponentPin<'_>,
    components: &Path,
    private_count: usize,
) -> io::Result<Option<PathBuf>> {
    pin_bounds(pin)?;
    let Some(root) = open_existing_root(components, private_count)? else {
        return Ok(None);
    };
    let (name, _) = crate::windows_component_archive::names(pin)?;
    let dir = installed_dir(name, pin);
    let destination = root.path().join(&dir);
    match std::fs::symlink_metadata(&destination) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
        Ok(_) => {}
    }
    checked_tree(root.path(), &dir, name, &root.sid, root.volume(), pin)?;
    root.recheck()?;
    Ok(Some(destination))
}

/// The private component root as it is, checked like every root this module works in, and
/// None where there is none yet. Nothing is created.
fn open_existing_root(components: &Path, private_count: usize) -> io::Result<Option<Directory>> {
    let paths = components_as_paths(components, private_count)?;
    match std::fs::symlink_metadata(components) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
        Ok(_) => {}
    }
    let sid = current_sid()?;
    let first_private = paths.len() - private_count;
    Ok(Some(Directory {
        chain: Directory::open_existing(components, &sid, first_private)?,
        sid,
    }))
}

/// Whether the cache holds the archive `pin` names, verified against it, without creating,
/// replacing or fetching anything. A cache file of that name that does not verify is an
/// error: something is there, and it is not what the pin names.
pub(crate) fn has_cached_at(
    pin: &ComponentPin<'_>,
    components: &Path,
    private_count: usize,
) -> io::Result<bool> {
    pin_bounds(pin)?;
    let Some(root) = open_existing_root(components, private_count)? else {
        return Ok(false);
    };
    if read_cache(&root, pin)?.is_some() {
        return Ok(true);
    }
    match std::fs::symlink_metadata(cache_file(&root, pin)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
        Ok(_) => Err(invalid("cached archive does not match its pin")),
    }
}

fn components_as_paths(path: &Path, private_count: usize) -> io::Result<Vec<PathBuf>> {
    let paths = components(path)?;
    if private_count == 0 || private_count >= paths.len() {
        return Err(invalid("invalid Windows component private root"));
    }
    Ok(paths)
}

fn cache_file(root: &Directory, pin: &ComponentPin<'_>) -> PathBuf {
    root.path().join(format!(
        "archive-{}.tar.gz",
        pin.archive_sha256.to_ascii_lowercase()
    ))
}

fn read_cache(root: &Directory, pin: &ComponentPin<'_>) -> io::Result<Option<Vec<u8>>> {
    let path = cache_file(root, pin);
    match std::fs::symlink_metadata(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
        Ok(_) => {}
    }
    let (mut file, file_id) = checked(&path, false, true, &root.sid)?;
    if file_id.volume != root.volume() {
        return Err(invalid("Windows component cache crosses a volume"));
    }
    if file.metadata()?.len() != pin.compressed_bytes {
        return Ok(None);
    }
    let mut bytes = Vec::with_capacity(pin.compressed_bytes as usize);
    file.read_to_end(&mut bytes)?;
    root.recheck()?;
    if id(&file)? != file_id || verify_archive(&bytes, pin).is_err() {
        return Ok(None);
    }
    Ok(Some(bytes))
}

/// Keeps archive caching inside the same private NTFS boundary as publication.
pub(crate) fn cached_archive_at(
    pin: &ComponentPin<'_>,
    components: &Path,
    private_count: usize,
    fetch: impl FnOnce() -> io::Result<Vec<u8>>,
) -> io::Result<Vec<u8>> {
    pin_bounds(pin)?;
    let root = Directory::prepare(components, private_count)?;
    if let Some(bytes) = read_cache(&root, pin)? {
        return Ok(bytes);
    }
    let bytes = fetch()?;
    verify_archive(&bytes, pin)?;
    let _lock = root.lock(Instant::now() + Duration::from_secs(5))?;
    if read_cache(&root, pin)?.is_some() {
        return Ok(bytes);
    }
    let cache = cache_file(&root, pin);
    if std::fs::symlink_metadata(&cache).is_ok() {
        let (existing, existing_id) = checked(&cache, false, true, &root.sid)?;
        drop(existing);
        let source = open_rename_source(&cache, false)?;
        if id(&source)? != existing_id {
            return Err(invalid("Windows component cache replaced"));
        }
        root.recheck()?;
        let name = format!(".rejected-{}", rdx_control::nonce()?);
        rename_into(&source, root.chain.last().unwrap(), OsStr::new(&name))?;
    }
    let stage = root
        .path()
        .join(format!(".archive-{}", rdx_control::nonce()?));
    let mut output = create_private_file(&stage, &root.sid)?;
    output.write_all(&bytes)?;
    output.sync_all()?;
    let stage_id = id(&output)?;
    drop(output);
    let source = open_rename_source(&stage, false)?;
    if id(&source)? != stage_id {
        return Err(invalid("Windows component cache stage replaced"));
    }
    root.recheck()?;
    rename_into(
        &source,
        root.chain.last().unwrap(),
        cache.file_name().unwrap(),
    )?;
    root.recheck()?;
    Ok(bytes)
}

pub(crate) fn publish_at_with(
    archive: &[u8],
    pin: &ComponentPin<'_>,
    components: &Path,
    private_count: usize,
    before_rename: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<PathBuf> {
    let verified = verify_archive(archive, pin)?;
    let root = Directory::prepare(components, private_count)?;
    let _lock = root.lock(Instant::now() + Duration::from_secs(5))?;
    root.recheck()?;
    let dir = installed_dir(verified.root_name, pin);
    let destination = root.path().join(&dir);
    match std::fs::symlink_metadata(&destination) {
        Ok(_) => {
            checked_tree(
                root.path(),
                &dir,
                verified.root_name,
                &root.sid,
                root.volume(),
                pin,
            )?;
            root.recheck()?;
            return Ok(destination);
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let Staged {
        stage,
        handle: stage_handle,
        tree: source,
        tree_id: checked_id,
    } = stage_checked(&root, archive, pin, verified.root_name)?;
    let source_handle = open_rename_source(&source, true)?;
    metadata(&source_handle, true)?;
    protected_acl(&source_handle, &root.sid)?;
    if id(&source_handle)? != checked_id {
        return Err(invalid(
            "Windows component source replaced after tree check",
        ));
    }
    root.recheck()?;
    before_rename(&source)?;
    rename_into(&source_handle, root.chain.last().unwrap(), OsStr::new(&dir))?;
    drop(source_handle);
    let published_id = checked_tree(
        root.path(),
        &dir,
        verified.root_name,
        &root.sid,
        root.volume(),
        pin,
    )?;
    if published_id != checked_id {
        return Err(invalid(
            "Windows component destination replaced after rename",
        ));
    }
    root.recheck()?;
    drop(stage_handle);
    std::fs::remove_dir(&stage)?;
    Ok(destination)
}

/// The tree of an archive unpacked into a private stage of its own in the component root and
/// checked against its pin: the stage, held open so nothing replaces it, and its tree's root.
struct Staged {
    stage: PathBuf,
    handle: File,
    tree: PathBuf,
    tree_id: FileId,
}

/// Unpacks `archive` into a new stage in `root` and checks the tree as an install checks it.
fn stage_checked(
    root: &Directory,
    archive: &[u8],
    pin: &ComponentPin<'_>,
    root_name: &str,
) -> io::Result<Staged> {
    let stage = root
        .path()
        .join(format!(".stage-{}", rdx_control::nonce()?));
    let handle = root.create_private_dir(&stage)?;
    let mut pinned_children = Vec::new();
    let tree = extract_fixture_with(
        archive,
        pin,
        &stage,
        |path| {
            pinned_children.push(create_private_directory(path, &root.sid)?);
            Ok(())
        },
        |path| create_private_file(path, &root.sid),
    )?;
    let tree_id = checked_tree(&stage, root_name, root_name, &root.sid, root.volume(), pin)?;
    root.recheck()?;
    drop(pinned_children);
    Ok(Staged {
        stage,
        handle,
        tree,
        tree_id,
    })
}

/// What a repair says where something other than the app that asked runs from the app.
#[cfg_attr(feature = "in-app", allow(dead_code))]
pub(crate) const REPAIR_IN_USE: &str = "the RDX app is running: quit it before it is reinstalled";

/// `rdx update --repair`: puts the tree of `archive`, unpacked and checked as an install checks
/// it, in place of the installed directory of `pin`, or publishes it where there is none. The
/// app that asked runs from that directory, and Windows will not move a folder that is a
/// process's current directory, but lets a running program and every file beside it be moved
/// to another folder of the volume (probed on the PC, 2026-11-15). So under the install lock,
/// once `is_in_use` (which passes over the app that asked) finds nothing else running from it,
/// each entry of the directory is moved into a new `.retired-` folder beside it and each entry
/// of the new tree into its place, and the directory is checked again as the pin's. A failure
/// at any step moves every entry back where it was. The replaced entries stay in the
/// `.retired-` folder, which the next repair or update removes once nothing runs from it
/// (`sweep_retired`), as `is_retired_in_use` judges it: that passes over no process but this
/// one, since the app that asked an earlier repair may still run from what it kept.
#[cfg_attr(feature = "in-app", allow(dead_code))]
pub(crate) fn repair_at_with(
    archive: &[u8],
    pin: &ComponentPin<'_>,
    components: &Path,
    private_count: usize,
    is_in_use: &mut dyn FnMut(&Path) -> io::Result<bool>,
    is_retired_in_use: &mut dyn FnMut(&Path) -> io::Result<bool>,
) -> io::Result<PathBuf> {
    let verified = verify_archive(archive, pin)?;
    let root = Directory::prepare(components, private_count)?;
    let dir = installed_dir(verified.root_name, pin);
    let destination = root.path().join(&dir);
    match std::fs::symlink_metadata(&destination) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return publish_at_with(archive, pin, components, private_count, |_| Ok(()));
        }
        Err(error) => return Err(error),
        Ok(_) => {}
    }
    let lock = root.lock(Instant::now() + Duration::from_secs(5))?;
    root.recheck()?;
    let staged = stage_checked(&root, archive, pin, verified.root_name)?;
    let published = || {
        let published = checked_tree(
            root.path(),
            &dir,
            verified.root_name,
            &root.sid,
            root.volume(),
            pin,
        )?;
        root.recheck()?;
        Ok(published)
    };
    let in_use = InUse {
        installed: is_in_use,
        retired: is_retired_in_use,
    };
    let replaced = replace_entries(&root, &staged, &destination, in_use, published);
    drop(staged.handle);
    // What is left in the stage is only the new tree's entries that a failure moved back.
    let _ = std::fs::remove_dir_all(&staged.stage);
    drop(lock);
    replaced.map(|()| destination)
}

/// How a repair asks whether something runs from a folder.
struct InUse<'a> {
    /// For the installed directory: passes over the app that asked and its bridge.
    installed: &'a mut dyn FnMut(&Path) -> io::Result<bool>,
    /// For the `.retired-` folders of earlier repairs: passes over no process but this one.
    retired: &'a mut dyn FnMut(&Path) -> io::Result<bool>,
}

/// Moves every entry of `destination` into a new `.retired-` folder in `root`, then every entry
/// of the staged tree into `destination`, once `in_use.installed` finds nothing running from it
/// (and after the `.retired-` folders of earlier repairs that `in_use.retired` finds nothing
/// running from are removed), and then asks `published` to check the directory as the pin's:
/// its answer must be the same directory. A failure at any of those steps moves every entry
/// back where it was.
#[cfg_attr(feature = "in-app", allow(dead_code))]
fn replace_entries(
    root: &Directory,
    staged: &Staged,
    destination: &Path,
    in_use: InUse<'_>,
    published: impl FnOnce() -> io::Result<FileId>,
) -> io::Result<()> {
    let (file, installed_id) = checked(destination, true, true, &root.sid)?;
    let installed = Pin {
        path: destination.to_owned(),
        file,
        id: installed_id,
        private: true,
    };
    let (file, tree_id) = checked(&staged.tree, true, true, &root.sid)?;
    if tree_id != staged.tree_id {
        return Err(invalid("Windows component stage replaced after tree check"));
    }
    let tree = Pin {
        path: staged.tree.clone(),
        file,
        id: tree_id,
        private: true,
    };
    if (in_use.installed)(destination)? {
        return Err(io::Error::other(REPAIR_IN_USE));
    }
    // What earlier repairs kept is removed once nothing runs from it, so that repairs do not
    // pile up copies of the app; one still in use stays for a later one. The app that asked
    // may run from what its own earlier repair kept, so nothing is passed over here.
    sweep_retired(root.path(), in_use.retired)?;
    let retired = root
        .path()
        .join(format!("{RETIRED_PREFIX}{}", rdx_control::nonce()?));
    let file = root.create_private_dir(&retired)?;
    let aside = Pin {
        id: id(&file)?,
        path: retired,
        file,
        private: true,
    };
    let mut moved_out = Vec::new();
    let mut moved_in = Vec::new();
    let replaced = (|| {
        for name in entry_names(&installed.path)? {
            move_entry(&installed, &aside, &name)?;
            moved_out.push(name);
        }
        for name in entry_names(&tree.path)? {
            move_entry(&tree, &installed, &name)?;
            moved_in.push(name);
        }
        root.recheck()?;
        if published()? != installed_id {
            return Err(invalid(
                "Windows component destination replaced during repair",
            ));
        }
        Ok(())
    })();
    let Err(error) = replaced else {
        return Ok(());
    };
    let mut unrestored = 0;
    for name in moved_in.iter().rev() {
        unrestored += usize::from(move_entry(&installed, &tree, name).is_err());
    }
    for name in moved_out.iter().rev() {
        unrestored += usize::from(move_entry(&aside, &installed, name).is_err());
    }
    if unrestored > 0 {
        return Err(io::Error::new(
            error.kind(),
            format!(
                "the RDX app could not be put in place ({error}), and {unrestored} of its files could not be put back; they are in {}",
                aside.path.display()
            ),
        ));
    }
    drop(aside.file);
    let _ = std::fs::remove_dir(&aside.path);
    Err(error)
}

/// The names of the entries directly in `directory`.
#[cfg_attr(feature = "in-app", allow(dead_code))]
fn entry_names(directory: &Path) -> io::Result<Vec<std::ffi::OsString>> {
    std::fs::read_dir(directory)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect()
}

/// Moves the entry `name` of `from` into `to` under the same name.
#[cfg_attr(feature = "in-app", allow(dead_code))]
fn move_entry(from: &Pin, to: &Pin, name: &OsStr) -> io::Result<()> {
    if id(&from.file)? != from.id {
        return Err(invalid("Windows component source folder replaced"));
    }
    let path = from.path.join(name);
    let is_dir = std::fs::symlink_metadata(&path)?.is_dir();
    let source = open_rename_source(&path, is_dir)?;
    rename_into(&source, to, name)
}

/// The channel and root come from the compiled build and the OS known folder.
pub(crate) fn installed_components(pin: &ComponentPin<'_>) -> io::Result<PathBuf> {
    if pin.channel != rdx_control::CHANNEL {
        return Err(invalid("Windows component pin channel differs from CLI"));
    }
    let lan = rdx_control::installed_lan_root()?;
    if lan.file_name() != Some(OsStr::new("LAN")) {
        return Err(invalid("invalid installed RDX root"));
    }
    Ok(lan.with_file_name("components"))
}

/// Where the pin of a Windows component (the RDX app) is installed: the private component
/// root, the archive's root name that each installed directory begins with, the executable in
/// it, the pin's archive digest that ends the pin's own directory, and what the other
/// directories are judged by: the component's kind, the channel and the pin's versions.
pub(crate) struct PinnedPlace {
    pub components: PathBuf,
    pub root: &'static str,
    pub executable: &'static str,
    pub archive_sha256: String,
    pub kind: ComponentKind,
    pub channel: String,
    pub pin: ComponentProfile,
}

/// The directories of a pin's component, as `rdx update` judges them.
pub(crate) struct Installed {
    /// The pin's own.
    pub pin: Option<PathBuf>,
    /// Those of earlier builds, which the pin replaces.
    pub older: Vec<PathBuf>,
    /// Whether any other is kept: newer than the pin, or with a manifest that cannot be read
    /// as this component's.
    pub is_any_kept: bool,
}

impl PinnedPlace {
    pub(crate) fn of(pin: &ComponentPin<'_>) -> io::Result<Self> {
        let (root, executable) = crate::windows_component_archive::names(pin)?;
        Ok(Self {
            components: installed_components(pin)?,
            root,
            executable,
            archive_sha256: pin.archive_sha256.to_ascii_lowercase(),
            kind: pin.kind,
            channel: pin.channel.to_owned(),
            pin: crate::windows_component_archive::pin_profile(pin),
        })
    }

    /// Its installed directories. Another one is older by the rule `ensure` replaces by on
    /// macOS and Linux: strictly older than the pin, or on the development channel of the
    /// pin's own version and protocols, which nothing orders. One whose manifest says it is
    /// newer, or cannot be read as this component's, is kept.
    pub(crate) fn installed(&self) -> io::Result<Installed> {
        let mut installed = Installed {
            pin: None,
            older: Vec::new(),
            is_any_kept: false,
        };
        for dir in hashed_dirs(&self.components, self.root)? {
            if dir.hash.eq_ignore_ascii_case(&self.archive_sha256) {
                installed.pin = Some(dir.path);
            } else if self.is_older(&dir.path) {
                installed.older.push(dir.path);
            } else {
                installed.is_any_kept = true;
            }
        }
        Ok(installed)
    }

    fn is_older(&self, dir: &Path) -> bool {
        let Ok(profile) =
            crate::windows_component_archive::installed_profile(dir, self.kind, &self.channel)
        else {
            return false;
        };
        let is_rebuild = self.channel == "development"
            && component_version::is_same_build_line(&profile, &self.pin);
        is_rebuild || component_version::replaceable(&profile, &self.pin)
    }
}

/// One installed directory of a component, `<root>-<archive digest>`.
pub(crate) struct HashedDir {
    pub path: PathBuf,
    pub hash: String,
}

/// The digest an installed directory's `name` ends in, where it is `root`'s: 64 lowercase
/// hexadecimal digits after `<root>-`, as `installed_dir` names them.
fn hash_of<'a>(name: &'a str, root: &str) -> Option<&'a str> {
    let hash = name.strip_prefix(root)?.strip_prefix('-')?;
    let is_digest = hash.len() == 64
        && hash
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    is_digest.then_some(hash)
}

/// The directories of `root` in `components`, each a pin's: none where the root is absent.
pub(crate) fn hashed_dirs(components: &Path, root: &str) -> io::Result<Vec<HashedDir>> {
    let mut found = Vec::new();
    let entries = match std::fs::read_dir(components) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(found),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(hash) = name.to_str().and_then(|name| hash_of(name, root)) else {
            continue;
        };
        let file_type = entry.file_type()?;
        if file_type.is_symlink() || !file_type.is_dir() {
            continue;
        }
        found.push(HashedDir {
            path: entry.path(),
            hash: hash.to_owned(),
        });
    }
    Ok(found)
}

/// The private component root, prepared as every install prepares it, with its install lock
/// held: no install publishes into it meanwhile.
pub(crate) fn lock_install(components: &Path) -> io::Result<File> {
    let root = Directory::prepare(components, 3)?;
    root.lock(Instant::now() + Duration::from_secs(5))
}

/// What a removal of older directories came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Retired {
    /// At least one older directory was removed.
    pub removed: bool,
    /// At least one is left, because something runs from it or holds a file in it.
    pub left: bool,
}

/// Removes the older directories of `place`'s component, judged again here, that nothing runs
/// from (`is_in_use`), and the leftovers of earlier removals. The caller holds the install
/// lock.
pub(crate) fn retire_older(
    place: &PinnedPlace,
    is_in_use: &mut dyn FnMut(&Path) -> io::Result<bool>,
) -> io::Result<Retired> {
    let mut retired = Retired {
        removed: false,
        left: sweep_retired(&place.components, is_in_use)?,
    };
    for dir in place.installed()?.older {
        if is_in_use(&dir)? {
            retired.left = true;
            continue;
        }
        match retire_dir(&dir) {
            Ok(gone) => {
                retired.removed = true;
                retired.left |= !gone;
            }
            Err(error) if is_sharing(&error) => retired.left = true,
            Err(error) => return Err(error),
        }
    }
    Ok(retired)
}

/// The name a directory being removed is moved to first.
const RETIRED_PREFIX: &str = ".retired-";

/// Moves `path` aside and removes it: whether it is gone. A removal that something in use
/// stopped partway leaves the moved folder, which the next sweep removes.
fn retire_dir(path: &Path) -> io::Result<bool> {
    let parent = path.parent().unwrap_or(path);
    let retired = parent.join(format!("{RETIRED_PREFIX}{}", rdx_control::nonce()?));
    std::fs::rename(path, &retired)?;
    match std::fs::remove_dir_all(&retired) {
        Ok(()) => Ok(true),
        Err(error) if is_sharing(&error) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Removes what earlier removals left: whether any is still left.
fn sweep_retired(
    components: &Path,
    is_in_use: &mut dyn FnMut(&Path) -> io::Result<bool>,
) -> io::Result<bool> {
    let mut left = false;
    let entries = match std::fs::read_dir(components) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let is_retired = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(RETIRED_PREFIX));
        if !is_retired || !entry.file_type()?.is_dir() {
            continue;
        }
        let path = entry.path();
        if is_in_use(&path)? {
            left = true;
            continue;
        }
        match std::fs::remove_dir_all(&path) {
            Ok(()) => {}
            Err(error) if is_sharing(&error) => left = true,
            Err(error) => return Err(error),
        }
    }
    Ok(left)
}

/// Whether a rename or removal failed because something has a file in the tree in use. Windows
/// says ERROR_ACCESS_DENIED (5) when a running program's file is deleted and when a folder that
/// holds an open file is moved (both seen on the PC), and ERROR_SHARING_VIOLATION (32) or
/// ERROR_LOCK_VIOLATION (33) for a file that is open without sharing or locked.
fn is_sharing(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(5 | 32 | 33))
}

#[cfg(test)]
mod retire_tests {
    use super::*;
    use std::{
        fs::{self, OpenOptions},
        os::windows::fs::OpenOptionsExt,
    };

    const APP: &str = "rdx-app-development-win32-x64";

    fn digest(byte: u8) -> String {
        format!("{byte:02x}").repeat(32)
    }

    /// The app's place on `channel` in `root`, pinned at version 0.5.0, protocols 1, owner
    /// wire 2 and Direct version 2, in the directory of digest `ab…`.
    fn place_in(root: &Path, channel: &str) -> PinnedPlace {
        PinnedPlace {
            components: root.to_path_buf(),
            root: APP,
            executable: "rdx-app-windows.exe",
            archive_sha256: digest(0xab),
            kind: ComponentKind::App {
                owner_wire: 2,
                direct_version: 2,
            },
            channel: channel.to_owned(),
            pin: ComponentProfile {
                version: "0.5.0".into(),
                control_protocol: 1,
                session_protocol: 1,
                media_abi: None,
                owner_wire: Some(2),
                direct_version: Some(2),
            },
        }
    }

    /// An app directory of digest `byte` whose manifest names `version` and `direct_version`
    /// on the development channel.
    fn app_dir(root: &Path, byte: u8, version: &str, direct_version: u8) -> PathBuf {
        app_dir_on(root, byte, version, direct_version, "development")
    }

    fn app_dir_on(
        root: &Path,
        byte: u8,
        version: &str,
        direct_version: u8,
        channel: &str,
    ) -> PathBuf {
        let dir = root.join(format!("{APP}-{}", digest(byte)));
        fs::create_dir_all(&dir).unwrap();
        let manifest = serde_json::json!({
            "component": "app",
            "version": version,
            "channel": channel,
            "architecture": "x86_64",
            "control_protocol": 1,
            "owner_wire": 2,
            "session_protocol": 1,
            "direct_version": direct_version,
        });
        fs::write(dir.join("rdx-component.json"), manifest.to_string()).unwrap();
        dir
    }

    fn scratch(label: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("rdx-{label}-{}", rdx_control::nonce().unwrap()));
        fs::create_dir_all(&root).unwrap();
        root
    }

    /// `rdx update` removes the older directories of the app and nothing else: not the pin's,
    /// not one a file is open in, not a retired Electron viewer's that sits beside them, nor
    /// the host or the archives; and it leaves one that something runs from.
    #[test]
    fn retire_removes_only_idle_older_directories_of_its_own_component() {
        let root = scratch("app-retire");
        let place = place_in(&root, "development");
        let pin_dir = app_dir(&root, 0xab, "0.5.0", 2);
        let idle = app_dir(&root, 0xcd, "0.4.0", 2);
        let busy = app_dir(&root, 0xef, "0.4.0", 2);
        let running = app_dir(&root, 0x12, "0.4.0", 2);
        let other_viewer = root.join(format!("rdx-viewer-development-win32-x64-{}", digest(0xcd)));
        let host = root.join("rdx-host-development-win32-x64");
        let archive = root.join(format!("archive-{}.tar.gz", digest(0xab)));
        for path in [&other_viewer, &host] {
            fs::create_dir_all(path).unwrap();
            fs::write(path.join("file"), b"kept").unwrap();
        }
        fs::write(&archive, b"archive").unwrap();
        let held = OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(busy.join("rdx-component.json"))
            .unwrap();
        let retired = retire_older(&place, &mut |path| Ok(path == running));
        let gone = !idle.exists();
        let stay = [&pin_dir, &busy, &running, &other_viewer, &host].map(|path| path.is_dir());
        let archive_stays = archive.is_file();
        drop(held);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(
            retired.unwrap(),
            Retired {
                removed: true,
                left: true
            }
        );
        assert!(gone, "an idle older directory was left");
        assert_eq!(stay, [true; 5], "pin, busy, running, electron, host");
        assert!(archive_stays, "the archive was removed");
    }

    /// Another directory is removed only where `ensure` would replace it: strictly older than
    /// the pin, or on the development channel of the pin's own version and protocols. One that
    /// is newer in its version or a protocol, or whose manifest is missing, unreadable or
    /// another channel's, is kept and said to be; on the release channel so is one of the
    /// pin's own version.
    #[test]
    fn only_a_directory_the_pin_replaces_is_removed() {
        let root = scratch("app-judge");
        let older = app_dir(&root, 0x01, "0.4.0", 2);
        let rebuild = app_dir(&root, 0x02, "0.5.0", 2);
        let kept = [
            app_dir(&root, 0x03, "0.6.0", 2),
            app_dir(&root, 0x04, "0.5.0", 3),
            app_dir(&root, 0x05, "0.4.0", 2),
            app_dir(&root, 0x06, "0.4.0", 2),
            app_dir_on(&root, 0x07, "0.4.0", 2, "release"),
        ];
        fs::remove_file(kept[2].join("rdx-component.json")).unwrap();
        fs::write(kept[3].join("rdx-component.json"), b"{").unwrap();
        let release_root = root.join("release");
        let release_older = app_dir_on(&release_root, 0x01, "0.4.0", 2, "release");
        let release_rebuild = app_dir_on(&release_root, 0x02, "0.5.0", 2, "release");
        let release = place_in(&release_root, "release").installed();
        let development = place_in(&root, "development");
        let judged = development.installed();
        let retired = retire_older(&development, &mut |_| Ok(false));
        let gone = [&older, &rebuild].map(|path| !path.exists());
        let stay = kept.clone().map(|path| path.is_dir());
        let _ = fs::remove_dir_all(&root);
        let release = release.unwrap();
        assert_eq!(release.older, vec![release_older], "release");
        assert!(release.is_any_kept, "release: {release_rebuild:?} not kept");
        let judged = judged.unwrap();
        let mut judged_older = judged.older;
        judged_older.sort();
        assert_eq!(judged_older, vec![older, rebuild]);
        assert!(judged.is_any_kept, "nothing was said to be kept");
        assert_eq!(judged.pin, None);
        assert_eq!(
            retired.unwrap(),
            Retired {
                removed: true,
                left: false
            }
        );
        assert_eq!(gone, [true; 2], "older, rebuild");
        assert_eq!(
            stay, [true; 5],
            "newer, newer direct, missing, unreadable, release"
        );
    }

    /// Only `<root>-<64 lowercase hex>` is a directory of `root`'s pins.
    #[test]
    fn only_a_root_and_a_digest_name_a_pins_directory() {
        let hash = "ab".repeat(32);
        let app = APP;
        assert_eq!(hash_of(&format!("{app}-{hash}"), app), Some(hash.as_str()));
        for name in [
            app.to_owned(),
            format!("{app}-{}", hash.to_uppercase()),
            format!("{app}-{}", &hash[1..]),
            format!("{app}{hash}"),
            format!("rdx-viewer-development-win32-x64-{hash}"),
            format!("rdx-app-win32-x64-{hash}"),
            format!("archive-{hash}.tar.gz"),
            format!(".retired-{hash}"),
        ] {
            assert_eq!(hash_of(&name, app), None, "{name}");
        }
    }
}
