//! Receipt-pinned Windows host component verification shared by the CLI and startup owner.

use crate::admin_only::{self, Ace, Trustee};
use crate::windows_startup::StartupDefinition;
use sha2::{Digest, Sha256};
use std::{
    ffi::c_void,
    fs::{self, File, OpenOptions},
    io::{self, Read},
    mem::{size_of, zeroed},
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Path, PathBuf},
    ptr::null_mut,
};
use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::{
        Authorization::{ConvertStringSidToSidW, GetSecurityInfo, SE_FILE_OBJECT},
        CreateWellKnownSid, EqualSid, GetAce, GetLengthSid, IsValidSid,
        WinBuiltinAdministratorsSid, WinLocalSystemSid, ACCESS_ALLOWED_ACE, ACE_HEADER, ACL,
        DACL_SECURITY_INFORMATION, INHERIT_ONLY_ACE, OWNER_SECURITY_INFORMATION, PSID,
    },
    Storage::FileSystem::{
        FileIdInfo, GetFileInformationByHandleEx, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FILE_READ_ATTRIBUTES, READ_CONTROL,
    },
};

const MAX_HOST_BYTES: u64 = 512 * 1024 * 1024;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const FILE_SHARE_READ: u32 = 0x1;
const FILE_SHARE_WRITE: u32 = 0x2;
const FILE_SHARE_DELETE: u32 = 0x4;

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason)
}

pub(crate) fn reject_reparse_points(path: &Path) -> io::Result<()> {
    for part in path.ancestors() {
        let attributes = fs::symlink_metadata(part)?.file_attributes();
        if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(invalid("component path contains a reparse point"));
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct FileIdentity {
    volume: u64,
    bytes: [u8; 16],
}

fn file_identity(file: &File) -> io::Result<FileIdentity> {
    let mut info: FILE_ID_INFO = unsafe { zeroed() };
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&mut info as *mut FILE_ID_INFO).cast::<c_void>(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(FileIdentity {
        volume: info.VolumeSerialNumber,
        bytes: info.FileId.Identifier,
    })
}

struct PinnedFile {
    path: PathBuf,
    _file: File,
    identity: FileIdentity,
}

fn open_regular_file(path: &Path) -> io::Result<File> {
    reject_reparse_points(path)?;
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let metadata = file.metadata()?;
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || !metadata.is_file() {
        return Err(invalid(
            "component file is a reparse point or not a regular file",
        ));
    }
    Ok(file)
}

impl PinnedFile {
    fn recheck(&self) -> io::Result<()> {
        let reopened = open_regular_file(&self.path)?;
        if file_identity(&reopened)? != self.identity {
            return Err(invalid("installed component identity changed"));
        }
        Ok(())
    }
}

fn verified_file(path: &Path, expected_digest: &[u8; 32]) -> io::Result<PinnedFile> {
    let file = open_regular_file(path)?;
    let metadata = file.metadata()?;
    if metadata.len() == 0 || metadata.len() > MAX_HOST_BYTES {
        return Err(invalid("host executable is not a bounded regular file"));
    }
    let mut reader = io::BufReader::new(&file);
    let mut hash = Sha256::new();
    let mut bytes = 0u64;
    let mut chunk = [0; 64 * 1024];
    loop {
        let read = reader.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        bytes += read as u64;
        if bytes > MAX_HOST_BYTES {
            return Err(invalid("host executable exceeds size limit"));
        }
        hash.update(&chunk[..read]);
    }
    if bytes != metadata.len() || hash.finalize().as_slice() != expected_digest {
        return Err(invalid("installed component SHA-256 mismatch"));
    }
    let pinned = PinnedFile {
        path: path.to_path_buf(),
        identity: file_identity(&file)?,
        _file: file,
    };
    pinned.recheck()?;
    Ok(pinned)
}

/// `NT SERVICE\TrustedInstaller`, which owns `Program Files`.
const TRUSTED_INSTALLER: &str = "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";
const ACCESS_ALLOWED: u8 = 0;
const ACCESS_DENIED: u8 = 1;
const MAX_ACES: u32 = 64;

struct LocalMemory(*mut c_void);

impl Drop for LocalMemory {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { LocalFree(self.0) };
        }
    }
}

/// The SIDs that count as administrators for [`admin_only`].
struct Administrative {
    administrators: Vec<u8>,
    system: Vec<u8>,
    trusted_installer: LocalMemory,
}

impl Administrative {
    fn new() -> io::Result<Self> {
        let well_known = |kind| -> io::Result<Vec<u8>> {
            let mut bytes = vec![0u8; 68];
            let mut length = bytes.len() as u32;
            if unsafe {
                CreateWellKnownSid(kind, null_mut(), bytes.as_mut_ptr().cast(), &mut length)
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            bytes.truncate(length as usize);
            Ok(bytes)
        };
        let text = TRUSTED_INSTALLER
            .encode_utf16()
            .chain(Some(0))
            .collect::<Vec<_>>();
        let mut trusted_installer = null_mut();
        if unsafe { ConvertStringSidToSidW(text.as_ptr(), &mut trusted_installer) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            administrators: well_known(WinBuiltinAdministratorsSid)?,
            system: well_known(WinLocalSystemSid)?,
            trusted_installer: LocalMemory(trusted_installer),
        })
    }

    fn trustee(&self, sid: PSID) -> Trustee {
        let same = |known: PSID| unsafe { EqualSid(sid, known) } != 0;
        if sid.is_null() || unsafe { IsValidSid(sid) } == 0 {
            Trustee::Other
        } else if same(self.administrators.as_ptr().cast_mut().cast()) {
            Trustee::Administrators
        } else if same(self.system.as_ptr().cast_mut().cast()) {
            Trustee::System
        } else if same(self.trusted_installer.0) {
            Trustee::TrustedInstaller
        } else {
            Trustee::Other
        }
    }
}

/// The owner and access list of an open file or folder, as [`admin_only`] reads them. An entry
/// whose SID does not fill it exactly reads as one the rule does not know.
fn security_of(
    handle: &impl AsRawHandle,
    known: &Administrative,
) -> io::Result<(Trustee, Option<Vec<Ace>>)> {
    let mut owner = null_mut();
    let mut acl: *mut ACL = null_mut();
    let mut descriptor = null_mut();
    let status = unsafe {
        GetSecurityInfo(
            handle.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut acl,
            null_mut(),
            &mut descriptor,
        )
    };
    let _descriptor = LocalMemory(descriptor);
    if status != 0 {
        return Err(invalid(
            "cannot read the access list of the administrator-only copy",
        ));
    }
    let owner = known.trustee(owner);
    if acl.is_null() {
        return Ok((owner, None));
    }
    let count = u32::from(unsafe { (*acl).AceCount });
    if count > MAX_ACES {
        return Err(invalid(
            "administrator-only copy has an unexpected access list",
        ));
    }
    let mut entries = Vec::with_capacity(count as usize);
    for index in 0..count {
        let mut ace = null_mut();
        if unsafe { GetAce(acl, index, &mut ace) } == 0 || ace.is_null() {
            return Err(invalid(
                "administrator-only copy has an unreadable access list",
            ));
        }
        entries.push(entry(ace, known));
    }
    Ok((owner, Some(entries)))
}

fn entry(ace: *mut c_void, known: &Administrative) -> Ace {
    let header = unsafe { &*(ace as *const ACE_HEADER) };
    match header.AceType {
        ACCESS_DENIED => Ace::Denied,
        ACCESS_ALLOWED => {
            let offset = size_of::<ACCESS_ALLOWED_ACE>() - size_of::<u32>();
            let Some(available) = (header.AceSize as usize).checked_sub(offset) else {
                return Ace::Unknown;
            };
            if available < 8 {
                return Ace::Unknown;
            }
            let sid: PSID = unsafe { ace.cast::<u8>().add(offset) }.cast();
            if unsafe { IsValidSid(sid) } == 0 || unsafe { GetLengthSid(sid) } as usize != available
            {
                return Ace::Unknown;
            }
            Ace::Allowed {
                trustee: known.trustee(sid),
                mask: unsafe { (*(ace as *const ACCESS_ALLOWED_ACE)).Mask },
                inherit_only: u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0,
            }
        }
        _ => Ace::Unknown,
    }
}

/// Opens a folder (or file) to read its security, never following a reparse point.
fn open_for_security(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

/// Opens a folder to read its security, refusing reparse points and non-directories on the handle.
fn open_verified_folder_for_security(path: &Path) -> io::Result<File> {
    let handle = open_for_security(path)?;
    let metadata = handle.metadata()?;
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || !metadata.is_dir() {
        return Err(invalid(
            "component folder is a reparse point or not a directory",
        ));
    }
    Ok(handle)
}

/// Whether `directory`, every folder above it up to and including `Program Files`, and the
/// open `files` inside it, can be changed by administrators only, and the folders above
/// `Program Files` keep it in place. Returns the pinned ancestor handles so they remain valid
/// across verification or child creation.
fn admin_only_chain_pinned(directory: &Path, files: &[&File]) -> io::Result<Vec<File>> {
    let refused = || invalid("the administrator-only copy can be changed by a standard account");
    let program_files = crate::elevated_component_root()?
        .ancestors()
        .nth(4)
        .map(Path::to_path_buf)
        .ok_or_else(|| invalid("Program Files unavailable"))?;
    if !directory.starts_with(&program_files) {
        return Err(refused());
    }
    reject_reparse_points(directory)?;
    let known = Administrative::new()?;
    let mut ancestors: Vec<&Path> = directory.ancestors().collect();
    ancestors.reverse();
    let mut pinned = Vec::with_capacity(ancestors.len());
    for folder in ancestors {
        let handle = open_verified_folder_for_security(folder)?;
        let (owner, dacl) = security_of(&handle, &known)?;
        let accepted = if folder.starts_with(&program_files) {
            admin_only::is_admin_only(owner, dacl.as_deref())
        } else {
            admin_only::keeps_children(owner, dacl.as_deref())
        };
        if !accepted {
            return Err(refused());
        }
        pinned.push(handle);
    }
    for file in files {
        let metadata = file.metadata()?;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || !metadata.is_file() {
            return Err(invalid(
                "administrator-only file is a reparse point or not a regular file",
            ));
        }
        let (owner, dacl) = security_of(*file, &known)?;
        if !admin_only::is_admin_only(owner, dacl.as_deref()) {
            return Err(refused());
        }
    }
    Ok(pinned)
}

fn admin_only_chain(directory: &Path, files: &[&File]) -> io::Result<()> {
    admin_only_chain_pinned(directory, files).map(|_| ())
}

/// The log folder of a host that runs with administrator rights: under this account's
/// administrator-only copies in `Program Files`. Only administrators can add or replace a
/// folder there, so a standard program of the account can put no link or junction in the
/// host's way; the existing ancestor chain is verified and pinned before any missing folder is
/// created step by step, and every created folder is verified administrator-only as well.
pub fn elevated_log_root() -> io::Result<PathBuf> {
    let logs = crate::elevated_component_root()?.join("logs");
    let mut existing = logs.as_path();
    let mut missing = Vec::new();
    loop {
        match fs::symlink_metadata(existing) {
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let Some(name) = existing.file_name() else {
                    return Err(error);
                };
                missing.push(name.to_os_string());
                let Some(parent) = existing.parent() else {
                    return Err(error);
                };
                existing = parent;
            }
            Err(error) => return Err(error),
        }
    }
    let mut pinned = admin_only_chain_pinned(existing, &[])?;
    missing.reverse();
    let mut current = existing.to_path_buf();
    let known = Administrative::new()?;
    let refused = || invalid("the administrator-only copy can be changed by a standard account");
    for component in missing {
        current.push(component);
        match fs::create_dir(&current) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let handle = open_verified_folder_for_security(&current)?;
        let (owner, dacl) = security_of(&handle, &known)?;
        if !admin_only::is_admin_only(owner, dacl.as_deref()) {
            return Err(refused());
        }
        pinned.push(handle);
    }
    let _verified = admin_only_chain_pinned(&logs, &[])?;
    drop(pinned);
    Ok(logs)
}

/// Which of the two places a host package may be run from it is in.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PackageRoot {
    /// The account's own component cache, which the account can change: a sign-in task
    /// with administrator rights never runs from it.
    Account,
    /// The account's folder of administrator-only copies under `Program Files`.
    Administrators,
}

/// Whether `definition` runs its startup owner from the administrator-only copies, by its
/// path alone. Only a verified package says the copy is administrator-only.
pub fn runs_from_admin_copy(definition: &StartupDefinition) -> bool {
    let Some(directory) = definition.startup_path().parent() else {
        return false;
    };
    let is_package = directory
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(is_package_folder_name);
    is_package
        && crate::elevated_component_root()
            .is_ok_and(|root| directory.parent() == Some(root.as_path()))
}

/// Whether `name` is the folder name of a host package of this build's channel: the package
/// name and the archive's lowercase SHA-256.
pub fn is_package_folder_name(name: &str) -> bool {
    let prefix = match crate::CHANNEL {
        "development" => "rdx-host-development-win32-x64-",
        "release" => "rdx-host-win32-x64-",
        _ => return false,
    };
    name.strip_prefix(prefix).is_some_and(|suffix| {
        suffix.len() == 64
            && suffix
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

fn exact_package_files(directory: &Path) -> io::Result<()> {
    let mut names = fs::read_dir(directory)?
        .map(|entry| {
            entry?
                .file_name()
                .into_string()
                .map_err(|_| invalid("installed component has an invalid file name"))
        })
        .collect::<io::Result<Vec<_>>>()?;
    names.sort_unstable();
    if !names.iter().map(String::as_str).eq([
        "rdx-component.json",
        "rdx-host.exe",
        "rdx-startup.exe",
        "rdx_media.dll",
    ]) {
        return Err(invalid("installed component contents changed"));
    }
    Ok(())
}

fn installed_component_dir(
    startup: &Path,
    host: &Path,
    media: &Path,
) -> io::Result<(PathBuf, PackageRoot)> {
    let directory = host
        .parent()
        .ok_or_else(|| invalid("host has no component directory"))?;
    if startup.parent() != Some(directory) || media.parent() != Some(directory) {
        return Err(invalid("installed binaries are in different directories"));
    }
    if !directory
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(is_package_folder_name)
    {
        return Err(invalid(
            "startup owner is outside the installed component root",
        ));
    }
    let root = package_root(directory)?;
    reject_reparse_points(directory)?;
    exact_package_files(directory)?;
    Ok((directory.to_path_buf(), root))
}

fn package_root(directory: &Path) -> io::Result<PackageRoot> {
    let account = (|| {
        let components = crate::installed_lan_root()?.with_file_name("components");
        reject_reparse_points(&components)?;
        fs::canonicalize(&components)
    })();
    if account
        .as_ref()
        .is_ok_and(|components| directory.parent() == Some(components.as_path()))
    {
        return Ok(PackageRoot::Account);
    }
    if directory.parent() == Some(crate::elevated_component_root()?.as_path()) {
        return Ok(PackageRoot::Administrators);
    }
    Err(invalid(
        "startup owner is outside the installed component root",
    ))
}

pub struct PinnedPackage {
    startup: PinnedFile,
    host: PinnedFile,
    media: PinnedFile,
    manifest: PinnedFile,
    directory: PathBuf,
    root: PackageRoot,
}

/// A receipt-pinned package inspected for removal or status, never for launch.
pub struct RecordedPackage(PinnedPackage);

impl RecordedPackage {
    pub fn recheck(&self) -> io::Result<()> {
        self.0.recheck()
    }
}

#[derive(Clone, Copy)]
enum ManifestPolicy {
    CurrentRuntime,
    RecordedInstall,
}

impl PinnedPackage {
    pub fn recheck(&self) -> io::Result<()> {
        exact_package_files(&self.directory)?;
        self.startup.recheck()?;
        self.host.recheck()?;
        self.media.recheck()?;
        self.manifest.recheck()?;
        if self.root == PackageRoot::Administrators {
            admin_only_chain(
                &self.directory,
                &[
                    &self.startup._file,
                    &self.host._file,
                    &self.media._file,
                    &self.manifest._file,
                ],
            )?;
        }
        Ok(())
    }

    /// Whether it is an administrator-only copy under `Program Files`, which nothing but an
    /// administrator can change: the only package a sign-in task with administrator rights
    /// may run. Verification and every recheck read the owner and access list of each file
    /// and of each folder above them.
    pub fn is_admin_only(&self) -> bool {
        self.root == PackageRoot::Administrators
    }
}

pub fn verified_package(definition: &StartupDefinition) -> io::Result<PinnedPackage> {
    verify_package(definition, ManifestPolicy::CurrentRuntime)
}

pub fn verified_recorded_package(definition: &StartupDefinition) -> io::Result<RecordedPackage> {
    verify_package(definition, ManifestPolicy::RecordedInstall).map(RecordedPackage)
}

fn verify_package(
    definition: &StartupDefinition,
    policy: ManifestPolicy,
) -> io::Result<PinnedPackage> {
    let startup = definition.startup_path();
    let host = definition.host_path();
    if startup.file_name().and_then(|name| name.to_str()) != Some("rdx-startup.exe")
        || host.file_name().and_then(|name| name.to_str()) != Some("rdx-host.exe")
    {
        return Err(invalid("installed component has an unexpected binary name"));
    }
    let media = host.with_file_name("rdx_media.dll");
    let (directory, root) = installed_component_dir(startup, host, &media)?;
    let manifest_path = directory.join("rdx-component.json");
    let manifest = open_regular_file(&manifest_path)?;
    let manifest_size = manifest.metadata()?.len();
    if manifest_size == 0 || manifest_size > 4096 {
        return Err(invalid("invalid installed component manifest"));
    }
    let mut bytes = Vec::with_capacity(manifest_size as usize);
    (&manifest).take(4097).read_to_end(&mut bytes)?;
    if bytes.is_empty() || bytes.len() > 4096 {
        return Err(invalid("invalid installed component manifest"));
    }
    let data: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|_| invalid("invalid installed component manifest"))?;
    if data["schema_version"] != 2
        || data["component"] != "host"
        || data["channel"] != crate::CHANNEL
        || data["architecture"] != "x86_64"
        || data["version"].as_str().is_none_or(str::is_empty)
        || match policy {
            ManifestPolicy::CurrentRuntime => {
                data["control_protocol"] != crate::CONTROL_PROTOCOL
                    || data["session_protocol"] != crate::SESSION_PROTOCOL
                    || data["media_abi"] != crate::MEDIA_ABI
            }
            ManifestPolicy::RecordedInstall => {
                ["control_protocol", "session_protocol", "media_abi"]
                    .iter()
                    .any(|field| {
                        !data[*field]
                            .as_u64()
                            .is_some_and(|value| (1..=255).contains(&value))
                    })
            }
        }
    {
        return Err(invalid("incompatible installed component manifest"));
    }
    let manifest = PinnedFile {
        path: manifest_path,
        identity: file_identity(&manifest)?,
        _file: manifest,
    };
    let package = PinnedPackage {
        startup: verified_file(startup, &definition.startup_pin().bytes())?,
        host: verified_file(host, &definition.host_pin().bytes())?,
        media: verified_file(&media, &definition.media_pin().bytes())?,
        manifest,
        directory,
        root,
    };
    package.recheck()?;
    Ok(package)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows_startup::{canonical_task_arguments, canonical_task_name, Sha256Pin};

    const FILES: [&str; 4] = [
        "rdx-component.json",
        "rdx-host.exe",
        "rdx-startup.exe",
        "rdx_media.dll",
    ];

    fn inventory(root: &Path) -> io::Result<Vec<String>> {
        let mut names = fs::read_dir(root)?
            .map(|entry| {
                entry?
                    .file_name()
                    .into_string()
                    .map_err(|_| invalid("non-Unicode component name"))
            })
            .collect::<io::Result<Vec<_>>>()?;
        names.sort();
        Ok(names)
    }

    struct Fixture {
        directory: PathBuf,
        marker: PathBuf,
        id: String,
        manifest: Vec<u8>,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            if fs::read_to_string(&self.marker).ok().as_deref() != Some(self.id.as_str()) {
                return;
            }
            if self.directory.exists() {
                let Ok(names) = inventory(&self.directory) else {
                    return;
                };
                if !names.iter().all(|name| FILES.contains(&name.as_str())) {
                    return;
                }
                for name in FILES {
                    let path = self.directory.join(name);
                    if !path.exists() {
                        continue;
                    }
                    let expected: &[u8] = match name {
                        "rdx-component.json" => &self.manifest,
                        "rdx-host.exe" => {
                            if fs::read(&path).ok().as_deref() == Some(b"changed") {
                                b"changed"
                            } else {
                                b"host"
                            }
                        }
                        "rdx-startup.exe" => b"startup",
                        "rdx_media.dll" => b"media",
                        _ => unreachable!(),
                    };
                    let Ok(metadata) = fs::symlink_metadata(&path) else {
                        return;
                    };
                    if !metadata.file_type().is_file()
                        || fs::read(&path).ok().as_deref() != Some(expected)
                        || fs::remove_file(&path).is_err()
                    {
                        return;
                    }
                }
                if fs::remove_dir(&self.directory).is_err() {
                    return;
                }
            }
            let _ = fs::remove_file(&self.marker);
        }
    }

    fn pin(bytes: &[u8]) -> Sha256Pin {
        Sha256Pin::from_digest(Sha256::digest(bytes).into())
    }

    #[test]
    #[ignore = "uses a run-owned fixture under an existing Windows component root"]
    fn receipt_pins_verify_a_disposable_package_and_reject_tampering() {
        let id = std::env::var("RDX_VERIFIER_FIXTURE_ID").unwrap();
        assert!(
            id.len() == 32
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        );
        let root = crate::installed_lan_root()
            .unwrap()
            .with_file_name("components");
        assert!(root.is_dir(), "component root must preexist this test");
        let root = fs::canonicalize(root).unwrap();
        let before = inventory(&root).unwrap();
        let prefix = match crate::CHANNEL {
            "development" => "rdx-host-development-win32-x64-",
            "release" => "rdx-host-win32-x64-",
            _ => panic!("unsupported channel"),
        };
        let directory = root.join(format!("{prefix}{id}{id}"));
        let marker = std::env::temp_dir().join(format!("rdx-verifier-{id}.marker"));
        assert!(!directory.exists() && !marker.exists());
        let manifest = serde_json::to_vec(&serde_json::json!({
            "schema_version": 2,
            "component": "host",
            "channel": crate::CHANNEL,
            "architecture": "x86_64",
            "control_protocol": crate::CONTROL_PROTOCOL,
            "session_protocol": crate::SESSION_PROTOCOL,
            "media_abi": crate::MEDIA_ABI,
            "version": "0.1.0",
        }))
        .unwrap();
        fs::write(&marker, id.as_bytes()).unwrap();
        let mut fixture = Fixture {
            directory: directory.clone(),
            marker: marker.clone(),
            id,
            manifest: manifest.clone(),
        };
        fs::create_dir(&directory).unwrap();
        for (name, bytes) in [
            ("rdx-component.json", manifest.as_slice()),
            ("rdx-host.exe", b"host".as_slice()),
            ("rdx-startup.exe", b"startup".as_slice()),
            ("rdx_media.dll", b"media".as_slice()),
        ] {
            fs::write(directory.join(name), bytes).unwrap();
        }
        assert_eq!(inventory(&directory).unwrap(), FILES.map(str::to_owned));
        let host = directory.join("rdx-host.exe");
        let startup = directory.join("rdx-startup.exe");
        let host_pin = pin(b"host");
        let media_pin = pin(b"media");
        let arguments = canonical_task_arguments(&host, host_pin, media_pin).unwrap();
        let definition = StartupDefinition::new(
            canonical_task_name().unwrap(),
            &arguments,
            startup,
            pin(b"startup"),
            host.clone(),
            host_pin,
            media_pin,
        )
        .unwrap();
        let package = verified_package(&definition).unwrap();
        package.recheck().unwrap();
        drop(package);
        let mut older = serde_json::from_slice::<serde_json::Value>(&manifest).unwrap();
        older["control_protocol"] = serde_json::json!(crate::CONTROL_PROTOCOL - 1);
        fixture.manifest = serde_json::to_vec(&older).unwrap();
        fs::write(directory.join("rdx-component.json"), &fixture.manifest).unwrap();
        assert!(verified_package(&definition).is_err());
        let recorded = verified_recorded_package(&definition).unwrap();
        recorded.recheck().unwrap();
        drop(recorded);
        fs::write(&host, b"changed").unwrap();
        assert!(verified_recorded_package(&definition).is_err());
        drop(fixture);
        assert!(!directory.exists() && !marker.exists());
        assert_eq!(inventory(&root).unwrap(), before);
    }

    /// The owner and access list of `path` as the chain check reads them.
    fn read_security(path: &Path) -> (Trustee, Option<Vec<Ace>>) {
        let known = Administrative::new().unwrap();
        security_of(&open_for_security(path).unwrap(), &known).unwrap()
    }

    /// A new folder under the temporary folder with the access list `dacl` (SDDL), owned by
    /// whatever owner this process gives what it makes: Administrators when it runs elevated.
    fn folder_with(name: &str, dacl: &str) -> PathBuf {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
            },
            SECURITY_ATTRIBUTES,
        };
        use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;
        let path = std::env::temp_dir().join(format!("rdx-acl-{name}-{}", std::process::id()));
        let sddl: Vec<u16> = dacl.encode_utf16().chain([0]).collect();
        let mut descriptor = null_mut();
        let converted = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            )
        };
        assert_ne!(converted, 0, "{}", io::Error::last_os_error());
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let created = unsafe { CreateDirectoryW(wide.as_ptr(), &attributes) };
        let error = io::Error::last_os_error();
        unsafe { LocalFree(descriptor) };
        assert_ne!(created, 0, "{error}");
        path
    }

    /// `Program Files` is accepted as administrator-only and the drive above it as keeping its
    /// entries, as Windows sets them up; a folder of the account's own is refused, and so is a
    /// folder only administrators could change until one entry lets every user write to it.
    #[test]
    fn the_access_lists_windows_keeps_are_read_as_they_are() {
        let program_files = crate::elevated_component_root()
            .unwrap()
            .ancestors()
            .nth(4)
            .unwrap()
            .to_path_buf();
        let (owner, dacl) = read_security(&program_files);
        assert!(admin_only::is_admin_only(owner, dacl.as_deref()));
        let (owner, dacl) = read_security(program_files.parent().unwrap());
        assert!(admin_only::keeps_children(owner, dacl.as_deref()));

        let fresh = std::env::temp_dir().join(format!("rdx-acl-fresh-{}", std::process::id()));
        fs::create_dir(&fresh).unwrap();
        let (owner, dacl) = read_security(&fresh);
        fs::remove_dir(&fresh).unwrap();
        assert!(!admin_only::is_admin_only(owner, dacl.as_deref()));

        // A process without administrator rights owns what it makes, and keeps the right to
        // remove it again; only an elevated one makes a folder only administrators can change.
        let elevated = crate::current_process_elevated().unwrap();
        let own = if elevated {
            String::new()
        } else {
            format!("(A;;FA;;;{})", crate::current_account_sid().unwrap())
        };
        let administrators = format!("D:PAI(A;;FA;;;SY)(A;;FA;;;BA){own}");
        for (name, dacl, accepted) in [
            ("administrators", administrators.clone(), elevated),
            ("users", format!("{administrators}(A;;0x2;;;BU)"), false),
        ] {
            let folder = folder_with(name, &dacl);
            let (owner, read) = read_security(&folder);
            fs::remove_dir(&folder).unwrap();
            assert_eq!(
                admin_only::is_admin_only(owner, read.as_deref()),
                accepted,
                "{name}"
            );
        }
    }
}
