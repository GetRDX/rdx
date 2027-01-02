//! Acquires a compiled host release and publishes its fixed tree on local NTFS.

use crate::windows_component::{self, HostPin, VerifiedHost};
use flate2::bufread::GzDecoder;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    ffi::{c_void, OsStr},
    fs::File,
    io::{self, Cursor, Read, Write},
    mem::size_of,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle},
    },
    path::{Component, Path, PathBuf, Prefix},
    ptr::{null, null_mut},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{
        GetLastError, LocalFree, ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS, HANDLE,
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
        CreateDirectoryW, CreateFileW, FileAttributeTagInfo, FileDispositionInfo, FileIdInfo,
        FileRenameInfo, FileStandardInfo, FindClose, FindFirstStreamW, FindNextStreamW,
        FindStreamInfoStandard, GetDriveTypeW, GetFileInformationByHandleEx,
        GetVolumeInformationByHandleW, SetFileInformationByHandle, CREATE_NEW, DELETE,
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO,
        FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_ID_INFO, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_RENAME_INFO,
        FILE_RENAME_INFO_0, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_STANDARD_INFO, OPEN_EXISTING,
        READ_CONTROL, WIN32_FIND_STREAM_DATA,
    },
    System::{
        SystemServices::{FILE_NAMED_STREAMS, FILE_PERSISTENT_ACLS},
        Threading::{GetCurrentProcess, OpenProcessToken},
        WindowsProgramming::DRIVE_FIXED,
    },
};

const MAX_ARCHIVE: u64 = 512 * 1024 * 1024;
const MAX_FILE: u64 = 1024 * 1024 * 1024;
const MAX_EXPANDED: u64 = 2 * 1024 * 1024 * 1024;

mod current;
pub(crate) use current::host_path as current_host_path;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    schema_version: u8,
    channel: String,
    version: String,
    control_protocol: u8,
    session_protocol: u8,
    media_abi: u8,
    url: String,
    compressed_bytes: u64,
    archive_sha256: String,
    tree_sha256: String,
    manifest_sha256: String,
    host_sha256: String,
    media_sha256: String,
    #[serde(default, deserialize_with = "present_string")]
    startup_sha256: Option<String>,
}

/// A validated schema-2 catalog. Constructing it does not install a package.
pub(crate) struct StartupCatalog {
    catalog: Catalog,
}

/// Holds the verified package and the catalog pins needed for startup registration.
pub(crate) struct StartupPackage {
    pub host: VerifiedHost,
    pub startup_sha256: String,
    pub host_sha256: String,
    pub media_sha256: String,
}

fn present_string<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn digest_matches(bytes: &[u8], expected: &str) -> bool {
    expected.len() == 64
        && expected.bytes().all(|c| c.is_ascii_hexdigit())
        && format!("{:x}", Sha256::digest(bytes)) == expected.to_ascii_lowercase()
}

fn names(channel: &str) -> io::Result<&'static str> {
    match channel {
        "development" => Ok("rdx-host-development-win32-x64"),
        "release" => Ok("rdx-host-win32-x64"),
        _ => Err(invalid("unsupported Windows host channel")),
    }
}

fn installed_name(catalog: &Catalog) -> io::Result<String> {
    Ok(format!(
        "{}-{}",
        names(&catalog.channel)?,
        catalog.archive_sha256.to_ascii_lowercase()
    ))
}

impl Catalog {
    fn startup_owner_pin(&self) -> io::Result<&str> {
        if self.schema_version != 2 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Windows sign-in startup requires a schema-2 host catalog. No startup state changed.",
            ));
        }
        self.startup_sha256
            .as_deref()
            .ok_or_else(|| invalid("schema-2 Windows host catalog has no startup owner pin"))
    }

    fn pin(&self, root: PathBuf) -> HostPin<'_> {
        HostPin {
            root,
            channel: &self.channel,
            version: &self.version,
            control_protocol: self.control_protocol,
            session_protocol: self.session_protocol,
            media_abi: self.media_abi,
            manifest_sha256: &self.manifest_sha256,
            host_sha256: &self.host_sha256,
            media_sha256: &self.media_sha256,
            startup_sha256: self.startup_sha256.as_deref(),
        }
    }
    fn url(&self) -> io::Result<reqwest::Url> {
        let url = reqwest::Url::parse(&self.url)
            .map_err(|_| invalid("invalid compiled Windows host URL"))?;
        if url.scheme() != "https"
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(invalid("Windows host source must be pinned HTTPS"));
        }
        Ok(url)
    }

    /// Rejects a catalog this build cannot use, and says which field and what it held, so a stale
    /// catalog is told apart from a malformed one.
    fn validate(&self) -> io::Result<()> {
        if !matches!(self.schema_version, 1 | 2) {
            return Err(rejected(format!(
                "schema_version is {}, this build reads 1 or 2",
                self.schema_version
            )));
        }
        if (self.schema_version == 2) != self.startup_sha256.is_some() {
            return Err(rejected(format!(
                "schema_version {} {} startup_sha256",
                self.schema_version,
                if self.schema_version == 2 {
                    "needs"
                } else {
                    "must not have"
                }
            )));
        }
        expect_field("channel", self.channel.as_str(), rdx_control::CHANNEL)?;
        expect_field("version", self.version.as_str(), env!("CARGO_PKG_VERSION"))?;
        expect_field(
            "control_protocol",
            self.control_protocol,
            rdx_control::CONTROL_PROTOCOL,
        )?;
        expect_field(
            "session_protocol",
            self.session_protocol,
            rdx_control::SESSION_PROTOCOL,
        )?;
        expect_field("media_abi", self.media_abi, rdx_control::MEDIA_ABI)?;
        self.validate_pins()?;
        names(&self.channel)?;
        self.url()?;
        Ok(())
    }

    fn validate_pins(&self) -> io::Result<()> {
        if self.compressed_bytes == 0 || self.compressed_bytes > MAX_ARCHIVE {
            return Err(rejected(format!(
                "compressed_bytes is {}, this build accepts 1 to {MAX_ARCHIVE}",
                self.compressed_bytes
            )));
        }
        let hashes = [
            ("archive_sha256", Some(&self.archive_sha256)),
            ("tree_sha256", Some(&self.tree_sha256)),
            ("manifest_sha256", Some(&self.manifest_sha256)),
            ("host_sha256", Some(&self.host_sha256)),
            ("media_sha256", Some(&self.media_sha256)),
            ("startup_sha256", self.startup_sha256.as_ref()),
        ];
        for (field, hash) in hashes {
            let is_digest =
                |hash: &String| hash.len() == 64 && hash.bytes().all(|c| c.is_ascii_hexdigit());
            if hash.is_some_and(|hash| !is_digest(hash)) {
                return Err(rejected(format!("{field} is not 64 hexadecimal digits")));
            }
        }
        Ok(())
    }
}

fn rejected(reason: String) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("invalid compiled Windows host catalog: {reason}"),
    )
}

fn expect_field<T: PartialEq + std::fmt::Display>(
    field: &str,
    found: T,
    expected: T,
) -> io::Result<()> {
    if found == expected {
        Ok(())
    } else {
        Err(rejected(format!(
            "{field} is {found}, this build expects {expected}"
        )))
    }
}

fn catalog() -> io::Result<Catalog> {
    #[cfg(feature = "windows-host-catalog")]
    {
        let value: Catalog = serde_json::from_str(include_str!(env!("RDX_WINDOWS_HOST_CATALOG")))
            .map_err(|_| invalid("invalid compiled Windows host catalog"))?;
        value.validate()?;
        Ok(value)
    }
    #[cfg(not(feature = "windows-host-catalog"))]
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Windows host acquisition is unavailable in this CLI build",
    ))
}

/// Validates the compiled startup-capable catalog before any installed-state mutation.
pub(crate) fn startup_catalog() -> io::Result<StartupCatalog> {
    let catalog = catalog()?;
    catalog.startup_owner_pin()?;
    Ok(StartupCatalog { catalog })
}

impl StartupCatalog {
    fn package(&self, host: VerifiedHost) -> io::Result<StartupPackage> {
        Ok(StartupPackage {
            host,
            startup_sha256: self.catalog.startup_owner_pin()?.to_owned(),
            host_sha256: self.catalog.host_sha256.clone(),
            media_sha256: self.catalog.media_sha256.clone(),
        })
    }

    /// The SHA-256 pins, as hex, of the startup owner, host and media library this catalog
    /// names.
    pub(crate) fn pins(&self) -> io::Result<[&str; 3]> {
        Ok([
            self.catalog.startup_owner_pin()?,
            &self.catalog.host_sha256,
            &self.catalog.media_sha256,
        ])
    }

    /// Verifies only the already-published package. It never downloads or publishes.
    pub(crate) fn existing(&self) -> io::Result<StartupPackage> {
        let host = installed(&self.catalog)?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "Windows host is not installed")
        })?;
        self.package(host)
    }

    /// Acquires only the catalog's pinned package and keeps its binaries open.
    pub(crate) fn acquire(
        &self,
        check: &mut impl FnMut() -> io::Result<()>,
    ) -> io::Result<StartupPackage> {
        check()?;
        let host = ensure_catalog(&self.catalog, check)?;
        self.package(host)
    }
}

fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(Some(0)).collect()
}
fn raw(file: &File) -> HANDLE {
    file.as_raw_handle() as HANDLE
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileId {
    volume: u64,
    bytes: [u8; 16],
}
struct Member {
    path: PathBuf,
    file: File,
    id: FileId,
    private: bool,
}
struct Root {
    chain: Vec<Member>,
    sid: Vec<u8>,
}

fn open(
    path: &Path,
    directory: bool,
    write: bool,
    creation: u32,
    security: *const SECURITY_ATTRIBUTES,
    delete: bool,
) -> io::Result<File> {
    let access = READ_CONTROL
        | FILE_READ_ATTRIBUTES
        | (if directory {
            FILE_LIST_DIRECTORY
        } else {
            FILE_READ_DATA
        })
        | (if write {
            windows_sys::Win32::Foundation::GENERIC_WRITE
        } else {
            0
        })
        | (if delete { DELETE } else { 0 });
    let flags = FILE_FLAG_OPEN_REPARSE_POINT
        | if directory {
            FILE_FLAG_BACKUP_SEMANTICS
        } else {
            0
        };
    let handle = unsafe {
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
    if handle == INVALID_HANDLE_VALUE {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { File::from_raw_handle(handle) })
    }
}

fn info<T: Default>(file: &File, class: i32) -> io::Result<T> {
    let mut value = T::default();
    if unsafe {
        GetFileInformationByHandleEx(
            raw(file),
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
    let info: FILE_ID_INFO = info(file, FileIdInfo)?;
    Ok(FileId {
        volume: info.VolumeSerialNumber,
        bytes: info.FileId.Identifier,
    })
}
fn metadata(file: &File, directory: bool) -> io::Result<()> {
    let tag: FILE_ATTRIBUTE_TAG_INFO = info(file, FileAttributeTagInfo)?;
    let standard: FILE_STANDARD_INFO = info(file, FileStandardInfo)?;
    if tag.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || (tag.FileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0) != directory
        || standard.Directory != directory
        || standard.DeletePending
        || (!directory && standard.NumberOfLinks != 1)
    {
        return Err(invalid("unsafe Windows host path member"));
    }
    Ok(())
}

fn current_sid() -> io::Result<Vec<u8>> {
    let mut handle = null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut handle) } == 0 {
        return Err(io::Error::last_os_error());
    }
    struct Token(HANDLE);
    impl Drop for Token {
        fn drop(&mut self) {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.0);
            }
        }
    }
    let token = Token(handle);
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
        return Err(invalid("invalid Windows host ACL"));
    }
    let header = unsafe { &*(ace as *const ACE_HEADER) };
    let offset = size_of::<ACCESS_ALLOWED_ACE>() - size_of::<u32>();
    let available = (header.AceSize as usize)
        .checked_sub(offset)
        .ok_or_else(|| invalid("invalid Windows host ACL"))?;
    if header.AceType != 0 || available < 8 {
        return Err(invalid("unsafe Windows host ACL"));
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
        return Err(invalid("invalid Windows host ACL SID"));
    }
    Ok(sid)
}
fn protected_acl(file: &File, user: &[u8]) -> io::Result<()> {
    let mut owner = null_mut();
    let mut acl: *mut ACL = null_mut();
    let mut descriptor = null_mut();
    let status = unsafe {
        GetSecurityInfo(
            raw(file),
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
        return Err(invalid("cannot inspect Windows host ACL"));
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
        return Err(invalid("foreign Windows host owner or ACL"));
    }
    let system = well_known(WinLocalSystemSid)?;
    let admins = well_known(WinBuiltinAdministratorsSid)?;
    let count = unsafe { (*acl).AceCount } as u32;
    if count == 0 || count > 32 {
        return Err(invalid("invalid Windows host ACL"));
    }
    for index in 0..count {
        let mut ace = null_mut();
        if unsafe { GetAce(acl, index, &mut ace) } == 0 {
            return Err(invalid("invalid Windows host ACL"));
        }
        let sid = allowed_sid(ace)?;
        if !same_sid(sid, user) && !same_sid(sid, &system) && !same_sid(sid, &admins) {
            return Err(invalid("foreign Windows host ACL grant"));
        }
    }
    Ok(())
}
fn streams(path: &Path, directory: bool) -> io::Result<()> {
    let mut data = WIN32_FIND_STREAM_DATA::default();
    let handle = unsafe {
        FindFirstStreamW(
            wide(path.as_os_str()).as_ptr(),
            FindStreamInfoStandard,
            &mut data as *mut _ as *mut c_void,
            0,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        if directory
            && unsafe { GetLastError() } == windows_sys::Win32::Foundation::ERROR_HANDLE_EOF
        {
            return Ok(());
        }
        return Err(invalid("invalid Windows host data stream"));
    }
    struct Find(HANDLE);
    impl Drop for Find {
        fn drop(&mut self) {
            unsafe {
                FindClose(self.0);
            }
        }
    }
    let find = Find(handle);
    let end = data
        .cStreamName
        .iter()
        .position(|c| *c == 0)
        .ok_or_else(|| invalid("invalid Windows host stream"))?;
    if data.cStreamName[..end] != OsStr::new("::$DATA").encode_wide().collect::<Vec<_>>() {
        return Err(invalid("Windows host file has a named data stream"));
    }
    if unsafe { FindNextStreamW(find.0, &mut data as *mut _ as *mut c_void) } != 0
        || unsafe { GetLastError() } != windows_sys::Win32::Foundation::ERROR_HANDLE_EOF
    {
        return Err(invalid("Windows host file has a named data stream"));
    }
    Ok(())
}
fn checked(path: &Path, directory: bool, private: bool, sid: &[u8]) -> io::Result<(File, FileId)> {
    let file = open(path, directory, false, OPEN_EXISTING, null(), false)?;
    metadata(&file, directory)?;
    if private {
        protected_acl(&file, sid)?;
    }
    let before = id(&file)?;
    if private || !directory {
        streams(path, directory)?;
        let again = open(path, directory, false, OPEN_EXISTING, null(), false)?;
        if id(&again)? != before {
            return Err(invalid("Windows host member replaced during check"));
        }
    }
    Ok((file, before))
}
fn path_chain(path: &Path) -> io::Result<Vec<PathBuf>> {
    let mut pieces = path.components();
    let Some(Component::Prefix(prefix)) = pieces.next() else {
        return Err(invalid("Windows host root must use a local disk"));
    };
    if !matches!(prefix.kind(), Prefix::Disk(_)) || pieces.next() != Some(Component::RootDir) {
        return Err(invalid("Windows host root must use a local disk"));
    }
    let mut disk = prefix.as_os_str().to_os_string();
    disk.push("\\");
    let mut paths = vec![PathBuf::from(disk)];
    for part in pieces {
        let Component::Normal(name) = part else {
            return Err(invalid("unnormalized Windows host root"));
        };
        if name.to_string_lossy().contains(':') {
            return Err(invalid("Windows host root contains a stream"));
        }
        paths.push(paths.last().unwrap().join(name));
    }
    if paths.len() < 4 || paths.len() > 64 || paths.last() != Some(&path.to_path_buf()) {
        return Err(invalid("invalid Windows host root"));
    }
    Ok(paths)
}
fn ntfs_local(file: &File, drive: &Path) -> io::Result<()> {
    if unsafe { GetDriveTypeW(wide(drive.as_os_str()).as_ptr()) } != DRIVE_FIXED {
        return Err(invalid("Windows host root must be on a fixed disk"));
    }
    let mut filesystem = [0u16; 32];
    let mut flags = 0;
    if unsafe {
        GetVolumeInformationByHandleW(
            raw(file),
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
        .ok_or_else(|| invalid("invalid Windows host filesystem"))?;
    if String::from_utf16_lossy(&filesystem[..end]) != "NTFS"
        || flags & FILE_PERSISTENT_ACLS == 0
        || flags & FILE_NAMED_STREAMS == 0
    {
        return Err(invalid("Windows host root requires local NTFS"));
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
fn create_private_dir(path: &Path, sid: &[u8]) -> io::Result<File> {
    let (attrs, descriptor) = security_attributes(sid)?;
    let made = unsafe { CreateDirectoryW(wide(path.as_os_str()).as_ptr(), &attrs) };
    let error = unsafe { GetLastError() };
    unsafe {
        LocalFree(descriptor);
    }
    if made == 0 {
        return Err(io::Error::from_raw_os_error(error as i32));
    }
    checked(path, true, true, sid).map(|value| value.0)
}
fn create_private_file(path: &Path, sid: &[u8]) -> io::Result<File> {
    let (attrs, descriptor) = security_attributes(sid)?;
    let file = open(path, false, true, CREATE_NEW, &attrs, false);
    unsafe {
        LocalFree(descriptor);
    }
    file
}
impl Root {
    fn installed_path(channel: &str) -> io::Result<PathBuf> {
        let lan = rdx_control::installed_lan_root()?;
        if channel != rdx_control::CHANNEL || lan.file_name() != Some(OsStr::new("LAN")) {
            return Err(invalid("invalid installed RDX channel"));
        }
        Ok(lan.with_file_name("components"))
    }
    fn open(path: &Path, create: bool) -> io::Result<Self> {
        let paths = path_chain(path)?;
        let first_private = paths
            .len()
            .checked_sub(3)
            .ok_or_else(|| invalid("invalid Windows host root"))?;
        let sid = current_sid()?;
        if create {
            for index in first_private..paths.len() {
                let parent = Self::open_existing(&paths[index - 1], &sid, first_private)?;
                let (attrs, descriptor) = security_attributes(&sid)?;
                let made =
                    unsafe { CreateDirectoryW(wide(paths[index].as_os_str()).as_ptr(), &attrs) };
                let error = unsafe { GetLastError() };
                unsafe {
                    LocalFree(descriptor);
                }
                if made == 0 && !matches!(error, ERROR_ALREADY_EXISTS | ERROR_FILE_EXISTS) {
                    return Err(io::Error::from_raw_os_error(error as i32));
                }
                let _created = Self::open_existing(&paths[index], &sid, first_private)?;
                drop(parent);
            }
        }
        Ok(Self {
            chain: Self::open_existing(path, &sid, first_private)?,
            sid,
        })
    }
    fn open_existing(path: &Path, sid: &[u8], private_start: usize) -> io::Result<Vec<Member>> {
        let paths = path_chain(path)?;
        let mut chain: Vec<Member> = Vec::new();
        for (index, path) in paths.iter().enumerate() {
            let private = index >= private_start && index > 0;
            let (file, file_id) = checked(path, true, private, sid)?;
            if index == 0 {
                ntfs_local(&file, path)?;
            }
            if index > 0 && file_id.volume != chain[0].id.volume {
                return Err(invalid("Windows host path crosses a volume"));
            }
            chain.push(Member {
                path: path.clone(),
                file,
                id: file_id,
                private,
            });
        }
        Ok(chain)
    }
    fn path(&self) -> &Path {
        &self.chain.last().unwrap().path
    }
    fn recheck(&self) -> io::Result<()> {
        for member in &self.chain {
            metadata(&member.file, true)?;
            if member.private {
                protected_acl(&member.file, &self.sid)?;
            }
            let (_, current) = checked(&member.path, true, member.private, &self.sid)?;
            if current != member.id {
                return Err(invalid("Windows host ancestor replaced"));
            }
        }
        Ok(())
    }
    fn verified(&self, catalog: &Catalog, path: PathBuf) -> io::Result<VerifiedHost> {
        self.recheck()?;
        let (directory, directory_id) = checked(&path, true, true, &self.sid)?;
        if directory_id.volume != self.chain[0].id.volume {
            return Err(invalid("Windows host component crosses a volume"));
        }
        let mut verified = windows_component::verify(&catalog.pin(path.clone()))?;
        for (name, file) in [
            ("rdx-component.json", &verified.manifest),
            ("rdx-host.exe", &verified.host),
            ("rdx_media.dll", &verified.media),
        ]
        .into_iter()
        .chain(
            verified
                .startup
                .as_ref()
                .map(|file| ("rdx-startup.exe", file)),
        ) {
            metadata(file, false)?;
            protected_acl(file, &self.sid)?;
            streams(&path.join(name), false)?;
            let (again, again_id) = checked(&path.join(name), false, true, &self.sid)?;
            if again_id != id(file)?
                || id(&again)? != again_id
                || again_id.volume != directory_id.volume
            {
                return Err(invalid("Windows host file replaced during verification"));
            }
        }
        self.recheck()?;
        verified.directories = self
            .chain
            .iter()
            .map(|member| member.file.try_clone())
            .collect::<io::Result<Vec<_>>>()?;
        verified.directories.push(directory);
        Ok(verified)
    }
}

fn tree_digest(root: &str, files: &[(String, u64, String)]) -> io::Result<String> {
    let mut rows = vec![serde_json::json!([root, "directory"])];
    for (name, size, digest) in files {
        rows.push(serde_json::json!([
            format!("{root}/{name}"),
            "file",
            size,
            digest
        ]));
    }
    rows.sort_by(|a, b| a[0].as_str().cmp(&b[0].as_str()));
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(&rows)?)))
}

fn verify_archive(bytes: &[u8], catalog: &Catalog) -> io::Result<Vec<(String, Vec<u8>)>> {
    if bytes.len() as u64 != catalog.compressed_bytes
        || !digest_matches(bytes, &catalog.archive_sha256)
    {
        return Err(invalid("Windows host archive differs from compiled pin"));
    }
    let root = names(&catalog.channel)?;
    let mut tar = tar::Archive::new(GzDecoder::new(Cursor::new(bytes)));
    let mut files = Vec::new();
    let mut rows = Vec::new();
    let mut total = 0u64;
    let mut root_seen = false;
    for entry in tar.entries()? {
        let mut entry = entry?;
        if files.len() + usize::from(root_seen) >= 4 + usize::from(catalog.startup_sha256.is_some())
        {
            return Err(invalid("Windows host archive has extra entries"));
        }
        let path = entry
            .path()
            .map_err(|_| invalid("invalid Windows host archive path"))?;
        let path = path
            .to_str()
            .ok_or_else(|| invalid("non-UTF8 Windows host archive path"))?
            .replace('\\', "/");
        if path.trim_end_matches('/') == root {
            if root_seen || !entry.header().entry_type().is_dir() || entry.size() != 0 {
                return Err(invalid("invalid Windows host archive root"));
            }
            root_seen = true;
            continue;
        }
        if !root_seen {
            return Err(invalid("Windows host archive root must be first"));
        }
        let name = path
            .strip_prefix(&format!("{root}/"))
            .ok_or_else(|| invalid("Windows host archive escaped its root"))?;
        let allowed_name = matches!(
            name,
            "rdx-component.json" | "rdx-host.exe" | "rdx_media.dll"
        ) || (name == "rdx-startup.exe" && catalog.startup_sha256.is_some());
        if !allowed_name
            || !entry.header().entry_type().is_file()
            || files.iter().any(|(seen, _)| seen == name)
        {
            return Err(invalid("unexpected Windows host archive member"));
        }
        let size = entry.size();
        if size == 0 || size > MAX_FILE || (name == "rdx-component.json" && size > 4096) {
            return Err(invalid("Windows host archive member exceeds its bound"));
        }
        total = total
            .checked_add(size)
            .filter(|n| *n <= MAX_EXPANDED)
            .ok_or_else(|| invalid("Windows host archive exceeds expanded bound"))?;
        let mut value = Vec::with_capacity(size as usize);
        entry.read_to_end(&mut value)?;
        if value.len() as u64 != size {
            return Err(invalid("short Windows host archive member"));
        }
        rows.push((
            name.to_string(),
            size,
            format!("{:x}", Sha256::digest(&value)),
        ));
        files.push((name.to_string(), value));
    }
    if !root_seen
        || files.len() != 3 + usize::from(catalog.startup_sha256.is_some())
        || tree_digest(root, &rows)? != catalog.tree_sha256.to_ascii_lowercase()
    {
        return Err(invalid(
            "Windows host archive tree differs from compiled pin",
        ));
    }
    for (name, value) in &files {
        let wanted = match name.as_str() {
            "rdx-component.json" => &catalog.manifest_sha256,
            "rdx-host.exe" => &catalog.host_sha256,
            "rdx_media.dll" => &catalog.media_sha256,
            "rdx-startup.exe" => catalog
                .startup_sha256
                .as_ref()
                .ok_or_else(|| invalid("unexpected Windows startup owner"))?,
            _ => unreachable!(),
        };
        if !digest_matches(value, wanted) {
            return Err(invalid("Windows host archive file digest mismatch"));
        }
    }
    Ok(files)
}

fn rename_into(source: &File, destination: &Path) -> io::Result<()> {
    let name = wide(destination.as_os_str());
    let byte_len = (name.len() - 1)
        .checked_mul(size_of::<u16>())
        .ok_or_else(|| invalid("invalid Windows host destination"))?;
    let buffer_len = size_of::<FILE_RENAME_INFO>()
        .checked_add(byte_len)
        .ok_or_else(|| invalid("invalid Windows host destination"))?;
    let mut buffer = vec![0usize; buffer_len.div_ceil(size_of::<usize>())];
    let rename = buffer.as_mut_ptr() as *mut FILE_RENAME_INFO;
    unsafe {
        (*rename).Anonymous = FILE_RENAME_INFO_0 {
            ReplaceIfExists: false,
        };
        (*rename).RootDirectory = null_mut();
        (*rename).FileNameLength = byte_len as u32;
        std::ptr::copy_nonoverlapping(name.as_ptr(), (*rename).FileName.as_mut_ptr(), name.len());
    }
    if unsafe {
        SetFileInformationByHandle(
            raw(source),
            FileRenameInfo,
            rename as *const c_void,
            buffer_len as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn mark_for_deletion(file: &File) -> io::Result<()> {
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
    if unsafe {
        SetFileInformationByHandle(
            raw(file),
            FileDispositionInfo,
            &disposition as *const _ as *const c_void,
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn remove_created_stage(
    root: &Root,
    stage: &Path,
    stage_id: FileId,
    created: &[(String, FileId)],
) -> io::Result<()> {
    root.recheck()?;
    let directory = open(stage, true, false, OPEN_EXISTING, null(), true)?;
    metadata(&directory, true)?;
    protected_acl(&directory, &root.sid)?;
    streams(stage, true)?;
    if id(&directory)? != stage_id {
        return Err(invalid("Windows host stage replaced before cleanup"));
    }
    for (name, expected_id) in created {
        let path = stage.join(name);
        let file = open(&path, false, false, OPEN_EXISTING, null(), true)?;
        metadata(&file, false)?;
        protected_acl(&file, &root.sid)?;
        streams(&path, false)?;
        if id(&file)? != *expected_id {
            return Err(invalid("Windows host stage file replaced before cleanup"));
        }
        mark_for_deletion(&file)?;
    }
    mark_for_deletion(&directory)
}

fn installed(catalog: &Catalog) -> io::Result<Option<VerifiedHost>> {
    let path = Root::installed_path(&catalog.channel)?;
    match std::fs::symlink_metadata(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
        Ok(_) => {}
    }
    let root = Root::open(&path, false)?;
    let component = path.join(installed_name(catalog)?);
    match std::fs::symlink_metadata(&component) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
        Ok(_) => root.verified(catalog, component).map(Some),
    }
}

fn cache_path(root: &Root, catalog: &Catalog) -> PathBuf {
    root.path().join(format!(
        "archive-{}.tar.gz",
        catalog.archive_sha256.to_ascii_lowercase()
    ))
}

/// Returns a pre-seeded archive only when it is a private file inside the protected
/// component root and matches the compiled pin; anything else falls back to download.
#[cfg_attr(feature = "in-app", allow(dead_code))]
fn read_cache_at(components: &Path, catalog: &Catalog) -> io::Result<Option<Vec<u8>>> {
    match std::fs::symlink_metadata(components) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
        Ok(_) => {}
    }
    let root = Root::open(components, false)?;
    let path = cache_path(&root, catalog);
    match std::fs::symlink_metadata(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
        Ok(_) => {}
    }
    let (mut file, file_id) = checked(&path, false, true, &root.sid)?;
    if file_id.volume != root.chain[0].id.volume {
        return Err(invalid("Windows host cache crosses a volume"));
    }
    if file.metadata()?.len() != catalog.compressed_bytes {
        return Ok(None);
    }
    let mut bytes = Vec::with_capacity(catalog.compressed_bytes as usize);
    file.read_to_end(&mut bytes)?;
    root.recheck()?;
    if id(&file)? != file_id || verify_archive(&bytes, catalog).is_err() {
        return Ok(None);
    }
    Ok(Some(bytes))
}

/// The host archive the RDX app carries, for the rdx bundled with it: read from the app's
/// `Components` folder, never downloaded. `verify_archive` then holds it to the compiled pin,
/// and a missing or different archive installs nothing.
#[cfg(feature = "in-app")]
fn bundled_archive(catalog: &Catalog) -> io::Result<Vec<u8>> {
    let app = crate::app_tree::enclosing_app()?;
    let path = crate::app_tree::archive_in(&app, &catalog.archive_sha256.to_ascii_lowercase());
    let file = std::fs::File::open(&path).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => invalid("the host archive is missing from the RDX app"),
        _ => error,
    })?;
    read_capped(file, catalog.compressed_bytes)
}

/// Reads at most one byte more than `limit`, so that a longer file is seen as longer.
#[cfg_attr(not(feature = "in-app"), allow(dead_code))]
fn read_capped(file: impl Read, limit: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn publish(catalog: &Catalog, files: &[(String, Vec<u8>)]) -> io::Result<VerifiedHost> {
    let path = Root::installed_path(&catalog.channel)?;
    let root = Root::open(&path, true)?;
    root.recheck()?;
    let destination = root.path().join(installed_name(catalog)?);
    match std::fs::symlink_metadata(&destination) {
        Ok(_) => return root.verified(catalog, destination),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let stage = root
        .path()
        .join(format!(".host-stage-{}", rdx_control::nonce()?));
    let stage_file = create_private_dir(&stage, &root.sid)?;
    let stage_id = id(&stage_file)?;
    let mut created = Vec::new();
    let publication = (|| -> io::Result<()> {
        for (name, bytes) in files {
            let mut output = create_private_file(&stage.join(name), &root.sid)?;
            created.push((name.clone(), id(&output)?));
            output.write_all(bytes)?;
            output.sync_all()?;
        }
        let staged = root.verified(catalog, stage.clone())?;
        drop(staged);
        drop(stage_file);
        root.recheck()?;
        let source = open(&stage, true, false, OPEN_EXISTING, null(), true)?;
        metadata(&source, true)?;
        protected_acl(&source, &root.sid)?;
        if id(&source)? != stage_id {
            return Err(invalid("Windows host stage replaced"));
        }
        rename_into(&source, &destination)
    })();
    if let Err(error) = publication {
        if let Err(cleanup) = remove_created_stage(&root, &stage, stage_id, &created) {
            return Err(io::Error::new(
                cleanup.kind(),
                format!(
                    "{error}; Windows host stage retained at {} because cleanup failed: {cleanup}",
                    stage.display()
                ),
            ));
        }
        if matches!(error.raw_os_error(), Some(80 | 183)) {
            if let Ok(host) = root.verified(catalog, destination.clone()) {
                return Ok(host);
            }
        }
        return Err(error);
    }
    root.verified(catalog, destination.clone())
        .map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "{error}; inspect Windows host package at {}",
                    destination.display()
                ),
            )
        })
}

#[cfg_attr(feature = "in-app", allow(dead_code))]
async fn download(
    catalog: &Catalog,
    check: &mut impl FnMut() -> io::Result<()>,
) -> io::Result<Vec<u8>> {
    let bytes = catalog.compressed_bytes;
    let seconds = ((bytes.saturating_mul(8) / (512 * 1024)).saturating_add(60)).clamp(60, 7200);
    let url = catalog.url()?;
    let client = crate::http::client_builder()
        .ok_or_else(|| invalid("Windows host HTTPS client unavailable"))?
        .https_only(true)
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(seconds))
        .redirect(crate::http::download_redirect_policy(&url))
        .build()
        .map_err(|_| invalid("Windows host HTTPS client unavailable"))?;
    let request = client.get(url).send();
    tokio::pin!(request);
    let mut response = loop {
        tokio::select! {
            result = &mut request => break result.map_err(|_| io::Error::other("Windows host download failed"))?,
            _ = tokio::time::sleep(Duration::from_millis(100)) => check()?,
        }
    };
    if response.status() != reqwest::StatusCode::OK
        || response
            .content_length()
            .is_some_and(|length| length != bytes)
    {
        return Err(invalid("Windows host source returned unexpected response"));
    }
    let mut archive = Vec::with_capacity(bytes as usize);
    loop {
        let next = response.chunk();
        tokio::pin!(next);
        let started = Instant::now();
        let chunk = loop {
            tokio::select! {
                result = &mut next => break result.map_err(|_| io::Error::other("Windows host download interrupted"))?,
                _ = tokio::time::sleep(Duration::from_millis(100)) => {
                    check()?;
                    if started.elapsed() >= Duration::from_secs(30) {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "Windows host download stalled"));
                    }
                }
            }
        };
        let Some(chunk) = chunk else { break };
        check()?;
        if archive.len().saturating_add(chunk.len()) > bytes as usize {
            return Err(invalid("Windows host download exceeds pinned size"));
        }
        archive.extend_from_slice(&chunk);
    }
    if archive.len() as u64 != bytes {
        return Err(invalid("Windows host download has wrong size"));
    }
    Ok(archive)
}

/// Acquires only a compiled HTTPS pin, then holds the protected package through launch.
pub(crate) fn ensure(check: &mut impl FnMut() -> io::Result<()>) -> io::Result<VerifiedHost> {
    check()?;
    let catalog = catalog()?;
    current::ensure(&catalog, check)
}

/// For `rdx doctor`, which installs and changes nothing: the fixed directory that hosting
/// runs the host from, checked against the package this build pins. `None` when it is not
/// there; an error when it is there and fails.
pub(crate) fn check_fixed() -> io::Result<Option<io::Result<()>>> {
    let catalog = catalog()?;
    let components = Root::installed_path(&catalog.channel)?;
    Ok(current::inspected(&components, &catalog)?.map(|host| host.map(drop)))
}

/// For `rdx doctor`: whether the content-addressed package the fixed directory is
/// refreshed from is there and verifies. A package that fails is an error.
pub(crate) fn check_package() -> io::Result<Option<()>> {
    Ok(installed(&catalog()?)?.map(drop))
}

/// The full-screen interface owns the screen and reports running commands itself, so stray
/// progress lines on stderr would corrupt it.
static PROGRESS_MUTED: AtomicBool = AtomicBool::new(false);

pub fn mute_progress() {
    PROGRESS_MUTED.store(true, Ordering::Relaxed);
}

fn progress(line: &str) {
    if !PROGRESS_MUTED.load(Ordering::Relaxed) {
        eprintln!("{line}");
    }
}

fn ensure_catalog(
    catalog: &Catalog,
    check: &mut impl FnMut() -> io::Result<()>,
) -> io::Result<VerifiedHost> {
    if let Some(host) = installed(catalog)? {
        check()?;
        return Ok(host);
    }
    #[cfg(feature = "in-app")]
    let archive = bundled_archive(catalog)?;
    #[cfg(not(feature = "in-app"))]
    let archive = {
        let components = Root::installed_path(&catalog.channel)?;
        match read_cache_at(&components, catalog)? {
            Some(archive) => archive,
            None => {
                progress("Downloading pinned Windows host component.");
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                runtime.block_on(download(catalog, check))?
            }
        }
    };
    check()?;
    progress("Verifying Windows host component.");
    let files = verify_archive(&archive, catalog)?;
    check()?;
    progress("Installing Windows host component.");
    let host = publish(catalog, &files)?;
    check()?;
    Ok(host)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema_one_catalog() -> serde_json::Value {
        serde_json::json!({
            "schema_version": 1,
            "channel": rdx_control::CHANNEL,
            "version": env!("CARGO_PKG_VERSION"),
            "control_protocol": rdx_control::CONTROL_PROTOCOL,
            "session_protocol": rdx_control::SESSION_PROTOCOL,
            "media_abi": rdx_control::MEDIA_ABI,
            "url": "https://example.invalid/host.app.tar.gz",
            "compressed_bytes": 1,
            "archive_sha256": "a".repeat(64),
            "tree_sha256": "b".repeat(64),
            "manifest_sha256": "c".repeat(64),
            "host_sha256": "d".repeat(64),
            "media_sha256": "e".repeat(64)
        })
    }

    #[test]
    fn a_catalog_that_does_not_match_this_build_names_the_field_and_both_values() {
        let cases = [
            (
                "control_protocol",
                serde_json::json!(rdx_control::CONTROL_PROTOCOL - 1),
                format!(
                    "control_protocol is {}, this build expects {}",
                    rdx_control::CONTROL_PROTOCOL - 1,
                    rdx_control::CONTROL_PROTOCOL
                ),
            ),
            (
                "session_protocol",
                serde_json::json!(rdx_control::SESSION_PROTOCOL - 1),
                format!(
                    "session_protocol is {}, this build expects {}",
                    rdx_control::SESSION_PROTOCOL - 1,
                    rdx_control::SESSION_PROTOCOL
                ),
            ),
            (
                "media_abi",
                serde_json::json!(rdx_control::MEDIA_ABI + 1),
                format!(
                    "media_abi is {}, this build expects {}",
                    rdx_control::MEDIA_ABI + 1,
                    rdx_control::MEDIA_ABI
                ),
            ),
            (
                "version",
                serde_json::json!("0.0.0-stale"),
                format!(
                    "version is 0.0.0-stale, this build expects {}",
                    env!("CARGO_PKG_VERSION")
                ),
            ),
            (
                "channel",
                serde_json::json!("stale"),
                format!(
                    "channel is stale, this build expects {}",
                    rdx_control::CHANNEL
                ),
            ),
        ];
        for (field, stale, expected) in cases {
            let mut value = schema_one_catalog();
            value[field] = stale;
            let error = serde_json::from_value::<Catalog>(value)
                .unwrap()
                .validate()
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{field}");
            assert_eq!(
                error.to_string(),
                format!("invalid compiled Windows host catalog: {expected}"),
                "{field}"
            );
        }
    }

    #[test]
    fn catalog_schema_pins_exact_package_generation() {
        let base = schema_one_catalog();
        let legacy: Catalog = serde_json::from_value(base.clone()).unwrap();
        assert!(legacy.validate().is_ok());
        assert_eq!(
            legacy.startup_owner_pin().unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
        assert!(legacy
            .pin(PathBuf::from("C:\\fixture"))
            .startup_sha256
            .is_none());
        let mut value = base.clone();
        value["startup_sha256"] = serde_json::Value::Null;
        assert!(serde_json::from_value::<Catalog>(value).is_err());
        let mut value = base.clone();
        value["startup_sha256"] = serde_json::json!("f".repeat(64));
        assert!(serde_json::from_value::<Catalog>(value.clone())
            .unwrap()
            .validate()
            .is_err());
        value["schema_version"] = 2.into();
        let startup: Catalog = serde_json::from_value(value).unwrap();
        assert!(startup.validate().is_ok());
        assert_eq!(startup.startup_owner_pin().unwrap(), "f".repeat(64));
        let mut value = base;
        value["schema_version"] = 2.into();
        assert!(serde_json::from_value::<Catalog>(value)
            .unwrap()
            .validate()
            .is_err());
    }

    struct DisposableRoot(PathBuf);

    impl Drop for DisposableRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A minimal x64 PE image of the kind the package verification expects.
    fn fixture_pe(dll: bool, variant: u8) -> Vec<u8> {
        let mut bytes = vec![0u8; 0x200];
        bytes[..2].copy_from_slice(b"MZ");
        bytes[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        bytes[0x80..0x84].copy_from_slice(b"PE\0\0");
        bytes[0x84..0x86].copy_from_slice(&0x8664u16.to_le_bytes());
        let characteristics: u16 = if dll { 0x2022 } else { 0x0022 };
        bytes[0x96..0x98].copy_from_slice(&characteristics.to_le_bytes());
        bytes[0x98..0x9a].copy_from_slice(&0x20bu16.to_le_bytes());
        bytes.push(variant);
        bytes
    }

    /// A schema-1 package for this build's channel; `variant` changes the host's bytes, as a
    /// new pin does.
    pub(super) fn fixture_archive(variant: u8) -> (Catalog, Vec<u8>) {
        let root = names(rdx_control::CHANNEL).unwrap();
        let manifest = serde_json::to_vec(&serde_json::json!({
            "schema_version": 1,
            "component": "host",
            "version": env!("CARGO_PKG_VERSION"),
            "channel": rdx_control::CHANNEL,
            "architecture": "x86_64",
            "control_protocol": rdx_control::CONTROL_PROTOCOL,
            "session_protocol": rdx_control::SESSION_PROTOCOL,
            "media_abi": rdx_control::MEDIA_ABI,
        }))
        .unwrap();
        let host = fixture_pe(false, variant);
        let media = fixture_pe(true, 0);
        let members: [(&str, &[u8]); 3] = [
            ("rdx-component.json", &manifest),
            ("rdx-host.exe", &host),
            ("rdx_media.dll", &media),
        ];
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::default(),
        ));
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(tar::EntryType::Directory);
        header.set_size(0);
        header.set_mode(0o755);
        builder
            .append_data(&mut header, format!("{root}/"), io::empty())
            .unwrap();
        let mut rows = Vec::new();
        for (name, bytes) in members {
            let mut header = tar::Header::new_ustar();
            header.set_entry_type(tar::EntryType::Regular);
            header.set_size(bytes.len() as u64);
            header.set_mode(0o644);
            builder
                .append_data(&mut header, format!("{root}/{name}"), bytes)
                .unwrap();
            rows.push((
                name.to_string(),
                bytes.len() as u64,
                format!("{:x}", Sha256::digest(bytes)),
            ));
        }
        let archive = builder.into_inner().unwrap().finish().unwrap();
        let catalog = Catalog {
            schema_version: 1,
            channel: rdx_control::CHANNEL.into(),
            version: env!("CARGO_PKG_VERSION").into(),
            control_protocol: rdx_control::CONTROL_PROTOCOL,
            session_protocol: rdx_control::SESSION_PROTOCOL,
            media_abi: rdx_control::MEDIA_ABI,
            url: "https://example.invalid/host.app.tar.gz".into(),
            compressed_bytes: archive.len() as u64,
            archive_sha256: format!("{:x}", Sha256::digest(&archive)),
            tree_sha256: tree_digest(root, &rows).unwrap(),
            manifest_sha256: rows[0].2.clone(),
            host_sha256: rows[1].2.clone(),
            media_sha256: rows[2].2.clone(),
            startup_sha256: None,
        };
        (catalog, archive)
    }

    #[test]
    fn seeded_cache_is_used_only_when_it_matches_the_compiled_pin() {
        let base =
            std::env::temp_dir().join(format!("rdx-host-cache-{}", rdx_control::nonce().unwrap()));
        std::fs::create_dir(&base).unwrap();
        let _cleanup = DisposableRoot(base.clone());
        let components = base.join("RDX").join("development").join("components");
        let (catalog, archive) = fixture_archive(0);
        assert!(
            read_cache_at(&components, &catalog).unwrap().is_none(),
            "absent root"
        );
        let root = Root::open(&components, true).unwrap();
        assert!(
            read_cache_at(&components, &catalog).unwrap().is_none(),
            "absent file"
        );

        let cache = cache_path(&root, &catalog);
        let mut tampered = archive.clone();
        *tampered.last_mut().unwrap() ^= 1;
        create_private_file(&cache, &root.sid)
            .unwrap()
            .write_all(&tampered)
            .unwrap();
        assert!(
            read_cache_at(&components, &catalog).unwrap().is_none(),
            "same size, wrong digest"
        );
        std::fs::remove_file(&cache).unwrap();

        create_private_file(&cache, &root.sid)
            .unwrap()
            .write_all(&archive)
            .unwrap();
        assert_eq!(read_cache_at(&components, &catalog).unwrap(), Some(archive));
    }

    #[test]
    #[ignore = "creates and removes a private staging directory in the development install root"]
    fn stage_cleanup_requires_the_created_identity() {
        let path = Root::installed_path(rdx_control::CHANNEL).unwrap();
        let root = Root::open(&path, true).unwrap();
        let stage = root
            .path()
            .join(format!(".host-stage-{}", rdx_control::nonce().unwrap()));
        let directory = create_private_dir(&stage, &root.sid).unwrap();
        let stage_id = id(&directory).unwrap();
        let path = stage.join("rdx-component.json");
        let mut file = create_private_file(&path, &root.sid).unwrap();
        let file_id = id(&file).unwrap();
        file.write_all(b"disposable test fixture").unwrap();
        drop(file);
        drop(directory);
        let created = [("rdx-component.json".to_string(), file_id)];

        let mut wrong_id = stage_id;
        wrong_id.bytes[0] ^= 1;
        assert!(remove_created_stage(&root, &stage, wrong_id, &created).is_err());
        assert!(path.is_file());
        remove_created_stage(&root, &stage, stage_id, &created).unwrap();
        assert_eq!(
            std::fs::symlink_metadata(&stage).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    #[ignore = "requires an explicitly pinned local archive and writes the development component"]
    fn publishes_exact_local_fixture_for_public_host_drive() {
        let archive = std::env::var_os("RDX_WINDOWS_HOST_TEST_ARCHIVE")
            .expect("set RDX_WINDOWS_HOST_TEST_ARCHIVE to the reviewed package");
        let catalog = catalog().unwrap();
        assert_eq!(catalog.channel, "development");
        let bytes = std::fs::read(archive).unwrap();
        let files = verify_archive(&bytes, &catalog).unwrap();
        let published = publish(&catalog, &files).unwrap();
        assert!(published.path.is_file());
        assert_eq!(
            published
                .path
                .parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_str()
                .unwrap(),
            installed_name(&catalog).unwrap()
        );
        assert_eq!(installed(&catalog).unwrap().unwrap().path, published.path);
    }
}
