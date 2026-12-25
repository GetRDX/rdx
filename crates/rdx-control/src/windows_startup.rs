//! Private coordination for the current account's Windows login startup.
//!
//! A receipt never authorizes execution. Callers must independently verify the
//! registered task, executable paths, and all pinned bytes while holding the guard.

use crate::{installed_lan_root, nonce, valid_nonce, HostInstance, CHANNEL};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{
    ffi::{c_void, OsStr},
    fmt,
    fs::File,
    io::{Read, Write},
    marker::PhantomData,
    mem::{size_of, zeroed},
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle},
    },
    path::{Component, Path, PathBuf, Prefix},
    ptr::{null, null_mut},
    rc::Rc,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, GetLastError, LocalFree, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND,
        ERROR_HANDLE_EOF, ERROR_LOCK_VIOLATION, ERROR_PATH_NOT_FOUND, ERROR_SHARING_VIOLATION,
        GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, LUID,
    },
    Security::{
        Authentication::Identity::{
            LsaFreeReturnBuffer, LsaGetLogonSessionData, SECURITY_LOGON_SESSION_DATA,
        },
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
        },
        CreateWellKnownSid, EqualSid, GetAce, GetLengthSid, GetTokenInformation, IsValidSid,
        TokenElevationType, TokenElevationTypeDefault, TokenElevationTypeFull,
        TokenElevationTypeLimited, TokenLinkedToken, TokenSessionId, TokenStatistics, TokenUser,
        WinBuiltinAdministratorsSid, WinLocalSystemSid, ACCESS_ALLOWED_ACE, ACE_HEADER, ACL,
        DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSID, SECURITY_ATTRIBUTES,
        TOKEN_ELEVATION_TYPE, TOKEN_LINKED_TOKEN, TOKEN_QUERY, TOKEN_STATISTICS, TOKEN_USER,
    },
    Storage::FileSystem::{
        CreateDirectoryW, CreateFileW, FileAttributeTagInfo, FileDispositionInfo, FileIdInfo,
        FileStandardInfo, FindClose, FindFirstStreamW, FindNextStreamW, FindStreamInfoStandard,
        GetDriveTypeW, GetFileInformationByHandleEx, GetVolumeInformationByHandleW, LockFileEx,
        MoveFileExW, ReplaceFileW, SetFileInformationByHandle, CREATE_NEW, DELETE,
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO,
        FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_ID_INFO, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_STANDARD_INFO, LOCKFILE_EXCLUSIVE_LOCK,
        LOCKFILE_FAIL_IMMEDIATELY, MOVEFILE_WRITE_THROUGH, OPEN_EXISTING, READ_CONTROL,
        WIN32_FIND_STREAM_DATA,
    },
    System::{
        SystemServices::{FILE_NAMED_STREAMS, FILE_PERSISTENT_ACLS},
        Threading::{GetCurrentProcess, OpenProcessToken},
        WindowsProgramming::DRIVE_FIXED,
        IO::OVERLAPPED,
    },
};

const RECEIPT_LIMIT: usize = 16 * 1024;
const LOCK_NAME: &str = "receipt.lock";
const RECEIPT_NAME: &str = "receipt.json";
const TEST_MARKER: &str = ".rdx-startup-test-owner";
const CURRENT_RECEIPT_VERSION: u8 = 3;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StartupError {
    Io,
    UnsafePath,
    Corrupt,
    InvalidDefinition,
    MissingReceipt,
    BindingMismatch,
    LogonMismatch,
    StoppedFence,
    Timeout,
}

type Result<T> = std::result::Result<T, StartupError>;

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
pub struct Sha256Pin([u8; 32]);

impl fmt::Debug for Sha256Pin {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("Sha256Pin(<redacted>)")
    }
}

impl Sha256Pin {
    pub fn from_digest(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn bytes(self) -> [u8; 32] {
        self.0
    }
}

pub fn canonical_task_name() -> Result<&'static str> {
    match CHANNEL {
        "development" => Ok("RDX Host Development"),
        "release" => Ok("RDX Host"),
        _ => Err(StartupError::InvalidDefinition),
    }
}

pub fn canonical_task_arguments(
    host_path: &Path,
    host_pin: Sha256Pin,
    media_pin: Sha256Pin,
) -> Result<String> {
    if !valid_executable(host_path)
        || !host_path
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|name| name.eq_ignore_ascii_case("rdx-host.exe"))
    {
        return Err(StartupError::InvalidDefinition);
    }
    let path = host_path.to_str().ok_or(StartupError::InvalidDefinition)?;
    let hex = |pin: Sha256Pin| -> String {
        pin.bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    };
    Ok(format!(
        "run --host \"{path}\" --sha256 {} --media-sha256 {}",
        hex(host_pin),
        hex(media_pin)
    ))
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StartupDefinition {
    task_name: String,
    task_fingerprint: Sha256Pin,
    startup_path: PathBuf,
    startup_pin: Sha256Pin,
    host_path: PathBuf,
    host_pin: Sha256Pin,
    media_pin: Sha256Pin,
}

impl fmt::Debug for StartupDefinition {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("StartupDefinition(<redacted>)")
    }
}

impl StartupDefinition {
    pub fn new(
        task_name: &str,
        arguments: &str,
        startup_path: PathBuf,
        startup_pin: Sha256Pin,
        host_path: PathBuf,
        host_pin: Sha256Pin,
        media_pin: Sha256Pin,
    ) -> Result<Self> {
        let mut hash = Sha256::new();
        hash.update(task_name.as_bytes());
        hash.update([0]);
        hash.update(arguments.as_bytes());
        let definition = Self {
            task_name: task_name.to_owned(),
            task_fingerprint: Sha256Pin(hash.finalize().into()),
            startup_path,
            startup_pin,
            host_path,
            host_pin,
            media_pin,
        };
        definition.validate()?;
        Ok(definition)
    }

    fn validate(&self) -> Result<()> {
        if self.task_name.is_empty()
            || self.task_name.len() > 128
            || self.task_name.trim() != self.task_name
            || matches!(self.task_name.as_str(), "." | "..")
            || !self.task_name.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b' ' | b'_' | b'-' | b'.')
            })
            || !valid_executable(&self.startup_path)
            || !valid_executable(&self.host_path)
        {
            return Err(StartupError::InvalidDefinition);
        }
        Ok(())
    }

    pub fn task_name(&self) -> &str {
        &self.task_name
    }

    pub fn startup_path(&self) -> &Path {
        &self.startup_path
    }

    pub fn host_path(&self) -> &Path {
        &self.host_path
    }

    pub fn startup_pin(&self) -> Sha256Pin {
        self.startup_pin
    }

    pub fn host_pin(&self) -> Sha256Pin {
        self.host_pin
    }

    pub fn media_pin(&self) -> Sha256Pin {
        self.media_pin
    }
}

fn valid_executable(path: &Path) -> bool {
    let raw: Vec<u16> = path.as_os_str().encode_wide().collect();
    if raw
        .split(|unit| matches!(*unit, 47 | 92))
        .any(|segment| segment == [46] || segment == [46, 46])
    {
        return false;
    }
    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return false;
    };
    if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        || parts.next() != Some(Component::RootDir)
    {
        return false;
    }
    let mut count = 0;
    for part in parts {
        let Component::Normal(name) = part else {
            return false;
        };
        let units: Vec<u16> = name.encode_wide().collect();
        if units.is_empty()
            || units.last().is_some_and(|unit| matches!(*unit, 32 | 46))
            || units
                .iter()
                .any(|unit| *unit < 32 || matches!(*unit, 34 | 42 | 47 | 58 | 60 | 62 | 63 | 124))
        {
            return false;
        }
        count += 1;
    }
    count > 0
        && path
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ListenerStatus {
    Starting,
    Listening,
    Unavailable,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ObservedHost {
    pid: u32,
    instance: HostInstance,
    listener: ListenerStatus,
}

impl fmt::Debug for ObservedHost {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("ObservedHost(<redacted>)")
    }
}

impl ObservedHost {
    pub fn new(pid: u32, instance: HostInstance, listener: ListenerStatus) -> Result<Self> {
        if pid == 0 {
            return Err(StartupError::Corrupt);
        }
        Ok(Self {
            pid,
            instance,
            listener,
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }
    pub fn instance(&self) -> &HostInstance {
        &self.instance
    }
    pub fn listener(&self) -> ListenerStatus {
        self.listener
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum StartupState {
    Started { observed: Option<ObservedHost> },
    Stopped,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LogonEpoch {
    luid: u64,
    logon_time: i64,
    sid: Vec<u8>,
    session: u32,
}

impl fmt::Debug for LogonEpoch {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("LogonEpoch(<redacted>)")
    }
}

impl LogonEpoch {
    pub fn current() -> Result<Self> {
        current_logon_epoch()
    }

    pub fn session(&self) -> u32 {
        self.session
    }

    fn validate(&self) -> Result<()> {
        if self.luid == 0 || self.logon_time <= 0 || !valid_sid_bytes(&self.sid) {
            return Err(StartupError::Corrupt);
        }
        Ok(())
    }
}

fn valid_sid_bytes(sid: &[u8]) -> bool {
    (8..=256).contains(&sid.len())
        && sid[0] == 1
        && sid[1] <= 15
        && sid.len() == 8 + 4 * sid[1] as usize
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StartupReceipt {
    version: u8,
    channel: String,
    generation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stop_nonce: Option<String>,
    logon_epoch: LogonEpoch,
    definition: StartupDefinition,
    state: StartupState,
}

impl fmt::Debug for StartupReceipt {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("StartupReceipt(<redacted>)")
    }
}

fn parse_receipt(bytes: &[u8], sid: &[u8]) -> Result<StartupReceipt> {
    let receipt: StartupReceipt =
        serde_json::from_slice(bytes).map_err(|_| StartupError::Corrupt)?;
    if !matches!(receipt.version, 2 | CURRENT_RECEIPT_VERSION)
        || receipt.channel != CHANNEL
        || receipt.logon_epoch.sid != sid
        || !valid_nonce(&receipt.generation)
        || receipt
            .stop_nonce
            .as_deref()
            .is_some_and(|nonce| !valid_nonce(nonce))
        || (receipt.version == 2 && receipt.stop_nonce.is_some())
        || (matches!(&receipt.state, StartupState::Started { .. }) && receipt.stop_nonce.is_some())
        || (receipt.version == CURRENT_RECEIPT_VERSION
            && receipt.state == StartupState::Stopped
            && !has_stop_phase(&receipt.generation, StopPhase::Pending)
            && !has_stop_phase(&receipt.generation, StopPhase::Confirmed))
        || receipt.logon_epoch.validate().is_err()
        || receipt.definition.validate().is_err()
        || matches!(&receipt.state, StartupState::Started { observed: Some(observed) } if observed.pid == 0)
    {
        return Err(StartupError::Corrupt);
    }
    Ok(receipt)
}

impl StartupReceipt {
    pub fn supports_durable_stop_confirmation(&self) -> bool {
        self.version == CURRENT_RECEIPT_VERSION
    }

    pub fn generation(&self) -> &str {
        &self.generation
    }
    pub fn definition(&self) -> &StartupDefinition {
        &self.definition
    }
    pub fn state(&self) -> &StartupState {
        &self.state
    }
    pub fn logon_epoch(&self) -> &LogonEpoch {
        &self.logon_epoch
    }
}

fn commitment_field(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

fn commitment_path(hash: &mut Sha256, path: &Path) {
    let bytes: Vec<u8> = path
        .as_os_str()
        .encode_wide()
        .flat_map(u16::to_le_bytes)
        .collect();
    commitment_field(hash, &bytes);
}

fn stop_commitment_binding(receipt: &StartupReceipt, domain: &[u8]) -> Sha256 {
    let mut hash = Sha256::new();
    commitment_field(&mut hash, domain);
    let epoch = &receipt.logon_epoch;
    commitment_field(&mut hash, &epoch.luid.to_le_bytes());
    commitment_field(&mut hash, &epoch.logon_time.to_le_bytes());
    commitment_field(&mut hash, &epoch.sid);
    commitment_field(&mut hash, &epoch.session.to_le_bytes());
    commitment_field(&mut hash, receipt.channel.as_bytes());
    let definition = &receipt.definition;
    commitment_field(&mut hash, definition.task_name.as_bytes());
    commitment_field(&mut hash, &definition.task_fingerprint.bytes());
    commitment_path(&mut hash, &definition.startup_path);
    commitment_field(&mut hash, &definition.startup_pin.bytes());
    commitment_path(&mut hash, &definition.host_path);
    commitment_field(&mut hash, &definition.host_pin.bytes());
    commitment_field(&mut hash, &definition.media_pin.bytes());
    hash
}

fn commitment_hex(hash: Sha256) -> String {
    hash.finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[derive(Clone, Copy)]
enum StopPhase {
    Pending,
    Confirmed,
}

fn has_stop_phase(generation: &str, phase: StopPhase) -> bool {
    let Some(first) = generation.as_bytes().first() else {
        return false;
    };
    match phase {
        StopPhase::Pending => (b'8'..=b'b').contains(first),
        StopPhase::Confirmed => (b'c'..=b'f').contains(first),
    }
}

fn stop_generation(generation: &str, phase: StopPhase) -> String {
    let mut bytes = generation.as_bytes().to_vec();
    let first = bytes[0];
    let low_bits = if first.is_ascii_digit() {
        first - b'0'
    } else {
        first - b'a' + 10
    } & 0b11;
    bytes[0] = match phase {
        StopPhase::Pending => b"89ab"[low_bits as usize],
        StopPhase::Confirmed => b"cdef"[low_bits as usize],
    };
    String::from_utf8(bytes).expect("hex generation stays ASCII")
}

// This fits the generation field. It binds a stopped host target but is not a MAC or secret.
fn stop_target_commitment(receipt: &StartupReceipt, pid: u32, instance: &HostInstance) -> String {
    let domain: &[u8] = if receipt.supports_durable_stop_confirmation() {
        b"rdx.windows.startup.stop-target.v2"
    } else {
        b"rdx.windows.startup.stop-target.v1"
    };
    let mut hash = stop_commitment_binding(receipt, domain);
    commitment_field(&mut hash, &pid.to_le_bytes());
    commitment_field(&mut hash, instance.as_str().as_bytes());
    if receipt.supports_durable_stop_confirmation() {
        commitment_field(
            &mut hash,
            receipt.stop_nonce.as_deref().unwrap_or_default().as_bytes(),
        );
    }
    let generation = commitment_hex(hash);
    if receipt.supports_durable_stop_confirmation() {
        stop_generation(&generation, StopPhase::Pending)
    } else {
        generation
    }
}

fn confirmed_stop_commitment(receipt: &StartupReceipt) -> String {
    commitment_hex(stop_commitment_binding(
        receipt,
        b"rdx.windows.startup.confirmed-stop.v1",
    ))
}

/// Checks whether this exact same-logon stopped receipt records completed cleanup.
/// The marker is coordination state, not proof of process absence on its own.
pub fn confirmed_stop_matches(receipt: &StartupReceipt, current_epoch: &LogonEpoch) -> bool {
    receipt.channel == CHANNEL
        && receipt.state == StartupState::Stopped
        && receipt.logon_epoch == *current_epoch
        && valid_nonce(&receipt.generation)
        && match receipt.version {
            2 => receipt.generation == confirmed_stop_commitment(receipt),
            CURRENT_RECEIPT_VERSION => has_stop_phase(&receipt.generation, StopPhase::Confirmed),
            _ => false,
        }
}

/// Both receipts are coordination state; the caller must still verify external cleanup.
pub fn confirmed_stop_follows(
    previous: &StartupReceipt,
    confirmed: &StartupReceipt,
    current_epoch: &LogonEpoch,
) -> bool {
    previous.supports_durable_stop_confirmation()
        && confirmed.supports_durable_stop_confirmation()
        && previous.channel == CHANNEL
        && confirmed.channel == CHANNEL
        && previous.state == StartupState::Stopped
        && confirmed.state == StartupState::Stopped
        && previous.logon_epoch == *current_epoch
        && confirmed.logon_epoch == *current_epoch
        && previous.definition == confirmed.definition
        && previous.stop_nonce == confirmed.stop_nonce
        && valid_nonce(&previous.generation)
        && valid_nonce(&confirmed.generation)
        && has_stop_phase(&previous.generation, StopPhase::Pending)
        && confirmed.generation == stop_generation(&previous.generation, StopPhase::Confirmed)
}

/// Checks whether a stopped receipt identifies this exact observed host.
/// The receipt itself is not authority to stop a process.
pub fn stopped_target_matches(
    receipt: &StartupReceipt,
    observed_pid: u32,
    observed_instance: &HostInstance,
    current_epoch: &LogonEpoch,
) -> bool {
    matches!(receipt.version, 2 | CURRENT_RECEIPT_VERSION)
        && receipt.channel == CHANNEL
        && receipt.state == StartupState::Stopped
        && receipt.logon_epoch == *current_epoch
        && observed_pid != 0
        && receipt.generation == stop_target_commitment(receipt, observed_pid, observed_instance)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AutomaticStartCandidate {
    BlockedBySameLogonStop,
    NeedsExternalVerification,
}

/// Owns the stable protected lock file. This type is deliberately neither Send nor Sync.
pub struct StartupGuard {
    directory: Directory,
    _lock: File,
    logon_epoch: LogonEpoch,
    _thread_bound: PhantomData<Rc<()>>,
}

/// Holds the protected lock without exposing receipt mutation methods.
pub struct StartupInspectGuard(StartupGuard);

impl StartupInspectGuard {
    pub fn read(&self) -> Result<Option<StartupReceipt>> {
        self.0.read()
    }
}

pub struct StartupStore {
    root: PathBuf,
    test_marker: Option<[u8; 16]>,
    create_lock: bool,
}

impl StartupStore {
    fn installed_root() -> Result<PathBuf> {
        Ok(installed_lan_root()
            .map_err(|_| StartupError::UnsafePath)?
            .parent()
            .ok_or(StartupError::UnsafePath)?
            .join("startup"))
    }

    /// Opens existing state without creating a directory or lock file.
    pub fn open_existing() -> Result<Option<Self>> {
        let root = Self::installed_root()?;
        match std::fs::symlink_metadata(&root) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(StartupError::Io),
            Ok(_) => {}
        }
        let directory = Directory::open(&root, None)?;
        if directory.file(LOCK_NAME)?.is_none() {
            return Err(StartupError::Corrupt);
        }
        Ok(Some(Self {
            root,
            test_marker: None,
            create_lock: false,
        }))
    }

    /// Creates the protected directory when installing startup for the first time.
    pub fn create_installed() -> Result<Self> {
        let root = Self::installed_root()?;
        Directory::create_installed(&root)?;
        Ok(Self {
            root,
            test_marker: None,
            create_lock: true,
        })
    }

    /// Binds the guard to the calling process token's full LSA logon epoch.
    /// A caller targeting another session must verify that session's full epoch.
    pub fn lock(&self, until: Instant) -> Result<StartupGuard> {
        self.lock_inner(until, true)
    }

    /// Inspects existing state without creating files or recovering a pending write.
    pub fn inspect(&self, until: Instant) -> Result<StartupInspectGuard> {
        self.lock_inner(until, false).map(StartupInspectGuard)
    }

    fn lock_inner(&self, until: Instant, recover: bool) -> Result<StartupGuard> {
        let directory = Directory::open(&self.root, self.test_marker)?;
        let lock = directory.lock(until, recover && self.create_lock)?;
        if recover {
            directory.recover_pending()?;
        }
        directory.inventory(None)?;
        let logon_epoch = current_logon_epoch()?;
        if logon_epoch.sid != directory.sid {
            return Err(StartupError::LogonMismatch);
        }
        let guard = StartupGuard {
            directory,
            _lock: lock,
            logon_epoch,
            _thread_bound: PhantomData,
        };
        if recover {
            guard.read()?;
        }
        Ok(guard)
    }
}

impl StartupGuard {
    pub fn logon_epoch(&self) -> &LogonEpoch {
        &self.logon_epoch
    }

    pub fn read(&self) -> Result<Option<StartupReceipt>> {
        let Some(bytes) = self.directory.read(RECEIPT_NAME, RECEIPT_LIMIT)? else {
            return Ok(None);
        };
        parse_receipt(&bytes, &self.directory.sid).map(Some)
    }

    /// This result is coordination advice only. Keep this guard alive while the
    /// caller verifies Scheduler state and package bytes and makes its launch decision.
    fn automatic_start_candidate(
        &self,
        expected: &StartupDefinition,
    ) -> Result<AutomaticStartCandidate> {
        expected.validate()?;
        let receipt = self.read()?.ok_or(StartupError::MissingReceipt)?;
        if receipt.definition != *expected {
            return Err(StartupError::BindingMismatch);
        }
        if receipt.logon_epoch == self.logon_epoch && receipt.state == StartupState::Stopped {
            Ok(AutomaticStartCandidate::BlockedBySameLogonStop)
        } else {
            Ok(AutomaticStartCandidate::NeedsExternalVerification)
        }
    }

    /// The callback runs with the cross-process lock held. It must perform fresh
    /// Scheduler and package verification before any launch or receipt update.
    pub fn with_startup_decision<T>(
        &self,
        expected: &StartupDefinition,
        decide: impl FnOnce(&Self, AutomaticStartCandidate) -> Result<T>,
    ) -> Result<T> {
        let candidate = self.automatic_start_candidate(expected)?;
        decide(self, candidate)
    }

    /// Call only after the external task definition and package pins were verified.
    pub fn new_receipt(
        &self,
        definition: StartupDefinition,
        state: StartupState,
    ) -> Result<StartupReceipt> {
        definition.validate()?;
        let mut generation = nonce().map_err(|_| StartupError::Io)?;
        if state == StartupState::Stopped {
            generation = stop_generation(&generation, StopPhase::Pending);
        }
        Ok(StartupReceipt {
            version: CURRENT_RECEIPT_VERSION,
            channel: CHANNEL.to_owned(),
            generation,
            stop_nonce: None,
            logon_epoch: self.logon_epoch.clone(),
            definition,
            state,
        })
    }

    pub fn write(&self, receipt: &StartupReceipt) -> Result<()> {
        let previous = self.read()?;
        if matches!(previous, Some(previous) if previous.logon_epoch == self.logon_epoch
            && previous.state == StartupState::Stopped)
            && matches!(&receipt.state, StartupState::Started { .. })
        {
            return Err(StartupError::StoppedFence);
        }
        self.write_inner(receipt)
    }

    /// Sole same-logon stop override. The caller must have an explicit install
    /// request and must freshly verify the Scheduler definition and package pins.
    /// This method only checks receipt coordination; it grants no launch authority.
    pub fn replace_after_explicit_install(
        &self,
        externally_verified: &StartupDefinition,
        receipt: &StartupReceipt,
    ) -> Result<()> {
        self.read()?;
        if receipt.definition != *externally_verified
            || !matches!(&receipt.state, StartupState::Started { .. })
        {
            return Err(StartupError::BindingMismatch);
        }
        self.write_inner(receipt)
    }

    /// Reopens a verified installation for a different Windows logon.
    /// The caller must verify the exact Scheduler task and package while holding this guard.
    pub fn rearm_prior_logon(
        &self,
        externally_verified: &StartupDefinition,
    ) -> Result<StartupReceipt> {
        let previous = self.read()?.ok_or(StartupError::MissingReceipt)?;
        if previous.definition != *externally_verified {
            return Err(StartupError::BindingMismatch);
        }
        if previous.logon_epoch == self.logon_epoch {
            return Err(if previous.state == StartupState::Stopped {
                StartupError::StoppedFence
            } else {
                StartupError::LogonMismatch
            });
        }
        let mut rearmed = self.new_receipt(
            previous.definition,
            StartupState::Started { observed: None },
        )?;
        while rearmed.generation == previous.generation {
            rearmed.generation = nonce().map_err(|_| StartupError::Io)?;
        }
        self.write_inner(&rearmed)?;
        Ok(rearmed)
    }

    fn write_inner(&self, receipt: &StartupReceipt) -> Result<()> {
        if receipt.channel != CHANNEL || receipt.logon_epoch.sid != self.directory.sid {
            return Err(StartupError::BindingMismatch);
        }
        if receipt.logon_epoch != self.logon_epoch {
            return Err(StartupError::LogonMismatch);
        }
        if !matches!(receipt.version, 2 | CURRENT_RECEIPT_VERSION)
            || !valid_nonce(&receipt.generation)
            || receipt
                .stop_nonce
                .as_deref()
                .is_some_and(|nonce| !valid_nonce(nonce))
            || (receipt.version == 2 && receipt.stop_nonce.is_some())
            || (matches!(&receipt.state, StartupState::Started { .. })
                && receipt.stop_nonce.is_some())
            || (receipt.supports_durable_stop_confirmation()
                && receipt.state == StartupState::Stopped
                && !has_stop_phase(&receipt.generation, StopPhase::Pending)
                && !has_stop_phase(&receipt.generation, StopPhase::Confirmed))
            || receipt.logon_epoch.validate().is_err()
            || receipt.definition.validate().is_err()
            || matches!(&receipt.state, StartupState::Started { observed: Some(observed) } if observed.pid == 0)
        {
            return Err(StartupError::Corrupt);
        }
        let bytes = serde_json::to_vec(receipt).map_err(|_| StartupError::Corrupt)?;
        if bytes.is_empty() || bytes.len() > RECEIPT_LIMIT {
            return Err(StartupError::Corrupt);
        }
        self.directory.replace_receipt(&bytes)
    }

    /// Records a stop for this logon after the caller verifies the exact task
    /// definition and package pins. A prior-logon receipt gets a fresh generation.
    pub fn stop_same_logon(
        &self,
        externally_verified: &StartupDefinition,
    ) -> Result<StartupReceipt> {
        let mut receipt = self.read()?.ok_or(StartupError::Corrupt)?;
        if &receipt.definition != externally_verified {
            return Err(StartupError::BindingMismatch);
        }
        let prior_logon = receipt.logon_epoch != self.logon_epoch;
        if prior_logon {
            receipt.logon_epoch = self.logon_epoch.clone();
            receipt.generation = nonce().map_err(|_| StartupError::Io)?;
            receipt.stop_nonce = None;
        } else if let StartupState::Started {
            observed: Some(observed),
        } = &receipt.state
        {
            if receipt.supports_durable_stop_confirmation() {
                receipt.stop_nonce = Some(receipt.generation.clone());
            }
            receipt.generation = stop_target_commitment(&receipt, observed.pid, &observed.instance);
        }
        if receipt.supports_durable_stop_confirmation()
            && (prior_logon || receipt.state == StartupState::Started { observed: None })
        {
            receipt.generation = stop_generation(&receipt.generation, StopPhase::Pending);
        }
        receipt.state = StartupState::Stopped;
        self.write(&receipt)?;
        Ok(receipt)
    }

    /// Record cleanup only after the caller has verified the exact task and
    /// proved that the stopped host, listener, and pipe have departed.
    pub fn confirm_stop(
        &self,
        expected: &StartupDefinition,
        previous: &StartupReceipt,
    ) -> Result<StartupReceipt> {
        let mut current = self.read()?.ok_or(StartupError::MissingReceipt)?;
        if current != *previous || current.definition != *expected {
            return Err(StartupError::BindingMismatch);
        }
        if current.logon_epoch != self.logon_epoch {
            return Err(StartupError::LogonMismatch);
        }
        if current.state != StartupState::Stopped {
            return Err(StartupError::StoppedFence);
        }
        current.generation = if current.supports_durable_stop_confirmation() {
            stop_generation(&current.generation, StopPhase::Confirmed)
        } else {
            confirmed_stop_commitment(&current)
        };
        self.write(&current)?;
        Ok(current)
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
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

struct Directory {
    chain: Vec<Pinned>,
    sid: Vec<u8>,
    test_marker: Option<[u8; 16]>,
}

fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(Some(0)).collect()
}

fn handle(file: &File) -> HANDLE {
    file.as_raw_handle() as HANDLE
}

fn open_path(
    path: &Path,
    directory: bool,
    write: bool,
    creation: u32,
    security: *const SECURITY_ATTRIBUTES,
) -> Result<File> {
    open_path_code(path, directory, write, creation, security).map_err(|_| StartupError::Io)
}

fn open_path_code(
    path: &Path,
    directory: bool,
    write: bool,
    creation: u32,
    security: *const SECURITY_ATTRIBUTES,
) -> std::result::Result<File, u32> {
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
    let replaceable = !directory
        && path
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|name| name == RECEIPT_NAME || pending(name));
    let wide_path = wide(path.as_os_str());
    let raw = unsafe {
        CreateFileW(
            wide_path.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | if replaceable { FILE_SHARE_DELETE } else { 0 },
            security,
            creation,
            flags,
            null_mut(),
        )
    };
    let error = if raw == INVALID_HANDLE_VALUE {
        unsafe { GetLastError() }
    } else {
        0
    };
    drop(wide_path);
    if raw == INVALID_HANDLE_VALUE {
        Err(error)
    } else {
        Ok(unsafe { File::from_raw_handle(raw) })
    }
}

fn open_for_disposition(path: &Path) -> Result<File> {
    let raw = unsafe {
        CreateFileW(
            wide(path.as_os_str()).as_ptr(),
            READ_CONTROL | FILE_READ_ATTRIBUTES | FILE_READ_DATA | DELETE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            null(),
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT,
            null_mut(),
        )
    };
    if raw == INVALID_HANDLE_VALUE {
        Err(StartupError::Io)
    } else {
        Ok(unsafe { File::from_raw_handle(raw) })
    }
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
        return Err(StartupError::Io);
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
        return Err(StartupError::UnsafePath);
    }
    Ok(standard)
}

struct Token(HANDLE);
impl Drop for Token {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

fn current_token() -> Result<Token> {
    let mut raw = null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) } == 0 {
        return Err(StartupError::Io);
    }
    Ok(Token(raw))
}

fn token_data<T>(token: &Token, kind: i32) -> Result<Vec<usize>> {
    let mut len = 0;
    unsafe {
        GetTokenInformation(token.0, kind, null_mut(), 0, &mut len);
    }
    if len < size_of::<T>() as u32 || len > 4096 {
        return Err(StartupError::Io);
    }
    let mut storage = vec![0usize; (len as usize).div_ceil(size_of::<usize>())];
    if unsafe { GetTokenInformation(token.0, kind, storage.as_mut_ptr().cast(), len, &mut len) }
        == 0
    {
        return Err(StartupError::Io);
    }
    Ok(storage)
}

fn current_sid() -> Result<Vec<u8>> {
    let token = current_token()?;
    let storage = token_data::<TOKEN_USER>(&token, TokenUser)?;
    let sid = unsafe { (*(storage.as_ptr() as *const TOKEN_USER)).User.Sid };
    copy_sid(sid)
}

fn copy_sid(sid: PSID) -> Result<Vec<u8>> {
    if sid.is_null() || unsafe { IsValidSid(sid) } == 0 {
        return Err(StartupError::Io);
    }
    let size = unsafe { GetLengthSid(sid) } as usize;
    if !(8..=256).contains(&size) {
        return Err(StartupError::Io);
    }
    Ok(unsafe { std::slice::from_raw_parts(sid as *const u8, size) }.to_vec())
}

fn luid_bits(luid: LUID) -> u64 {
    ((luid.HighPart as u32 as u64) << 32) | luid.LowPart as u64
}

fn lsa_size_valid(size: u32) -> bool {
    size as usize >= size_of::<SECURITY_LOGON_SESSION_DATA>()
}

/// Logon fields read from the current process token.
struct TokenLogon<'a> {
    luid: u64,
    sid: &'a [u8],
    session: u32,
}

/// Logon fields LSA reports for the token's authentication LUID.
struct LsaLogon<'a> {
    size: u32,
    luid: u64,
    sid: Option<&'a [u8]>,
    session: u32,
    logon_time: i64,
}

fn validated_logon_epoch(token: TokenLogon<'_>, lsa: LsaLogon<'_>) -> Result<LogonEpoch> {
    if !lsa_size_valid(lsa.size)
        || token.luid == 0
        || token.luid != lsa.luid
        || lsa.logon_time <= 0
        || !valid_sid_bytes(token.sid)
        || lsa.sid != Some(token.sid)
        || token.session != lsa.session
    {
        return Err(StartupError::Io);
    }
    Ok(LogonEpoch {
        luid: token.luid,
        logon_time: lsa.logon_time,
        sid: token.sid.to_vec(),
        session: token.session,
    })
}

struct LsaData(*mut SECURITY_LOGON_SESSION_DATA);

impl Drop for LsaData {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { LsaFreeReturnBuffer(self.0.cast()) };
        }
    }
}

/// Which token names the sign-in, by the calling token's elevation type.
#[derive(Debug, PartialEq, Eq)]
enum SignInToken {
    /// The calling token: it is the only one of its sign-in.
    Own,
    /// The linked (limited) token: the caller runs elevated beside it.
    Linked,
}

/// An administrator's elevated process holds a second logon session of the same sign-in,
/// with its own LUID; every other process of that sign-in carries the limited token linked
/// to it. The sign-in is named by that limited token's logon, so an elevated startup owner
/// and a standard `rdx` agree on it. An unknown elevation type names none.
fn sign_in_token(elevation: TOKEN_ELEVATION_TYPE) -> Result<SignInToken> {
    if elevation == TokenElevationTypeDefault || elevation == TokenElevationTypeLimited {
        Ok(SignInToken::Own)
    } else if elevation == TokenElevationTypeFull {
        Ok(SignInToken::Linked)
    } else {
        Err(StartupError::Io)
    }
}

fn logon_token() -> Result<Token> {
    let token = current_token()?;
    let elevation = token_data::<TOKEN_ELEVATION_TYPE>(&token, TokenElevationType)?;
    match sign_in_token(unsafe { *(elevation.as_ptr() as *const TOKEN_ELEVATION_TYPE) })? {
        SignInToken::Own => Ok(token),
        SignInToken::Linked => {
            let linked = token_data::<TOKEN_LINKED_TOKEN>(&token, TokenLinkedToken)?;
            let handle = unsafe { (*(linked.as_ptr() as *const TOKEN_LINKED_TOKEN)).LinkedToken };
            if handle.is_null() {
                return Err(StartupError::Io);
            }
            Ok(Token(handle))
        }
    }
}

fn current_logon_epoch() -> Result<LogonEpoch> {
    let token = logon_token()?;
    let statistics = token_data::<TOKEN_STATISTICS>(&token, TokenStatistics)?;
    let luid = unsafe { (*(statistics.as_ptr() as *const TOKEN_STATISTICS)).AuthenticationId };
    let user = token_data::<TOKEN_USER>(&token, TokenUser)?;
    let token_sid = copy_sid(unsafe { (*(user.as_ptr() as *const TOKEN_USER)).User.Sid })?;
    let session = token_data::<u32>(&token, TokenSessionId)?;
    let token_session = unsafe { *(session.as_ptr() as *const u32) };

    let mut raw = null_mut();
    let status = unsafe { LsaGetLogonSessionData(&luid, &mut raw) };
    let data = LsaData(raw);
    if status != 0 || data.0.is_null() {
        return Err(StartupError::Io);
    }
    let lsa_size = unsafe { (*data.0).Size };
    if !lsa_size_valid(lsa_size) {
        return Err(StartupError::Io);
    }
    let lsa = unsafe { &*data.0 };
    let lsa_sid = if lsa.Sid.is_null() {
        None
    } else {
        Some(copy_sid(lsa.Sid)?)
    };
    validated_logon_epoch(
        TokenLogon {
            luid: luid_bits(luid),
            sid: &token_sid,
            session: token_session,
        },
        LsaLogon {
            size: lsa_size,
            luid: luid_bits(lsa.LogonId),
            sid: lsa_sid.as_deref(),
            session: lsa.Session,
            logon_time: lsa.LogonTime,
        },
    )
}

fn well_known(kind: i32) -> Result<Vec<u8>> {
    let mut bytes = vec![0u8; 68];
    let mut len = bytes.len() as u32;
    if unsafe { CreateWellKnownSid(kind, null_mut(), bytes.as_mut_ptr() as PSID, &mut len) } == 0 {
        return Err(StartupError::Io);
    }
    bytes.truncate(len as usize);
    Ok(bytes)
}

fn same_sid(left: PSID, right: &[u8]) -> bool {
    !left.is_null() && unsafe { EqualSid(left, right.as_ptr() as PSID) } != 0
}

fn allowed_sid(ace: *mut c_void) -> Result<PSID> {
    if ace.is_null() {
        return Err(StartupError::UnsafePath);
    }
    let header = unsafe { &*(ace as *const ACE_HEADER) };
    let offset = size_of::<ACCESS_ALLOWED_ACE>() - size_of::<u32>();
    let available = (header.AceSize as usize)
        .checked_sub(offset)
        .ok_or(StartupError::UnsafePath)?;
    if header.AceType != 0 || available < 8 {
        return Err(StartupError::UnsafePath);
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
        return Err(StartupError::UnsafePath);
    }
    Ok(sid)
}

fn protected_acl(file: &File, user: &[u8]) -> Result<()> {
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
        return Err(StartupError::UnsafePath);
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
        return Err(StartupError::UnsafePath);
    }
    let system = well_known(WinLocalSystemSid)?;
    let admins = well_known(WinBuiltinAdministratorsSid)?;
    let count = unsafe { (*acl).AceCount } as u32;
    if count == 0 || count > 32 {
        return Err(StartupError::UnsafePath);
    }
    for index in 0..count {
        let mut ace = null_mut();
        if unsafe { GetAce(acl, index, &mut ace) } == 0 {
            return Err(StartupError::UnsafePath);
        }
        let sid = allowed_sid(ace)?;
        if !same_sid(sid, user) && !same_sid(sid, &system) && !same_sid(sid, &admins) {
            return Err(StartupError::UnsafePath);
        }
    }
    Ok(())
}

fn streams(path: &Path, directory: bool) -> Result<()> {
    let mut data = WIN32_FIND_STREAM_DATA::default();
    let wide_path = wide(path.as_os_str());
    let raw = unsafe {
        FindFirstStreamW(
            wide_path.as_ptr(),
            FindStreamInfoStandard,
            &mut data as *mut _ as *mut c_void,
            0,
        )
    };
    let first_error = if raw == INVALID_HANDLE_VALUE {
        unsafe { GetLastError() }
    } else {
        0
    };
    drop(wide_path);
    if raw == INVALID_HANDLE_VALUE {
        if directory && first_error == ERROR_HANDLE_EOF {
            return Ok(());
        }
        return Err(StartupError::UnsafePath);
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
        return Err(StartupError::UnsafePath);
    }
    let end = data
        .cStreamName
        .iter()
        .position(|c| *c == 0)
        .ok_or(StartupError::UnsafePath)?;
    let unnamed: Vec<_> = OsStr::new("::$DATA").encode_wide().collect();
    if data.cStreamName[..end] != unnamed {
        return Err(StartupError::UnsafePath);
    }
    if unsafe { FindNextStreamW(find.0, &mut data as *mut _ as *mut c_void) } != 0
        || unsafe { GetLastError() } != ERROR_HANDLE_EOF
    {
        return Err(StartupError::UnsafePath);
    }
    Ok(())
}

fn components(path: &Path) -> Result<Vec<PathBuf>> {
    let mut pieces = path.components();
    let Some(Component::Prefix(prefix)) = pieces.next() else {
        return Err(StartupError::UnsafePath);
    };
    if !matches!(prefix.kind(), Prefix::Disk(_)) || pieces.next() != Some(Component::RootDir) {
        return Err(StartupError::UnsafePath);
    }
    let mut root = prefix.as_os_str().to_os_string();
    root.push("\\");
    let mut paths = vec![PathBuf::from(root)];
    for piece in pieces {
        let Component::Normal(name) = piece else {
            return Err(StartupError::UnsafePath);
        };
        if name.to_string_lossy().contains(':') {
            return Err(StartupError::UnsafePath);
        }
        paths.push(paths.last().unwrap().join(name));
    }
    if paths.len() < 4 || paths.len() > 64 || paths.last() != Some(&path.to_path_buf()) {
        return Err(StartupError::UnsafePath);
    }
    Ok(paths)
}

fn ntfs_local(root: &File, drive: &Path) -> Result<()> {
    if unsafe { GetDriveTypeW(wide(drive.as_os_str()).as_ptr()) } != DRIVE_FIXED {
        return Err(StartupError::UnsafePath);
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
        return Err(StartupError::Io);
    }
    let end = filesystem
        .iter()
        .position(|c| *c == 0)
        .ok_or(StartupError::UnsafePath)?;
    if String::from_utf16_lossy(&filesystem[..end]) != "NTFS"
        || flags & FILE_PERSISTENT_ACLS == 0
        || flags & FILE_NAMED_STREAMS == 0
    {
        return Err(StartupError::UnsafePath);
    }
    Ok(())
}

fn security_attributes(user: &[u8]) -> Result<(SECURITY_ATTRIBUTES, *mut c_void)> {
    let mut text = null_mut();
    if unsafe { ConvertSidToStringSidW(user.as_ptr() as PSID, &mut text) } == 0 {
        return Err(StartupError::Io);
    }
    let mut len = 0;
    while unsafe { *text.add(len) } != 0 {
        len += 1;
    }
    let sid = String::from_utf16(unsafe { std::slice::from_raw_parts(text, len) })
        .map_err(|_| StartupError::Io)?;
    unsafe {
        LocalFree(text as *mut c_void);
    }
    let sddl = format!("O:{sid}D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;{sid})");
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
        return Err(StartupError::Io);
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
            return Err(StartupError::UnsafePath);
        }
    }
    let file_id = id(&file)?;
    Ok((file, file_id))
}

fn pending(name: &str) -> bool {
    name.strip_prefix(".pending-")
        .is_some_and(|hex| hex.len() == 32 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

impl Directory {
    fn create_installed(path: &Path) -> Result<bool> {
        let expected = installed_lan_root()
            .map_err(|_| StartupError::UnsafePath)?
            .parent()
            .ok_or(StartupError::UnsafePath)?
            .join("startup");
        if path != expected {
            return Err(StartupError::UnsafePath);
        }
        Self::create_private_chain(path)
    }

    fn create_private_chain(path: &Path) -> Result<bool> {
        let paths = components(path)?;
        let user = current_sid()?;
        let private_start = paths.len() - 3;
        let mut created_root = false;
        for index in private_start..paths.len() {
            let parent = &paths[index - 1];
            let _pin = Self::open_existing_chain(parent, &user, private_start)?;
            let (attributes, descriptor) = security_attributes(&user)?;
            let wide_path = wide(paths[index].as_os_str());
            let created = unsafe { CreateDirectoryW(wide_path.as_ptr(), &attributes) };
            let error = if created == 0 {
                unsafe { GetLastError() }
            } else {
                0
            };
            drop(wide_path);
            unsafe {
                LocalFree(descriptor);
            }
            if created == 0 && error != ERROR_ALREADY_EXISTS {
                return Err(StartupError::Io);
            }
            if index == paths.len() - 1 {
                created_root = created != 0;
            }
            let _check = Self::open_existing_chain(&paths[index], &user, private_start)?;
        }
        Self::open(path, None).map(|_| created_root)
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
                return Err(StartupError::UnsafePath);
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

    fn open(path: &Path, test_marker: Option<[u8; 16]>) -> Result<Self> {
        let sid = current_sid()?;
        let chain = Self::open_existing_chain(path, &sid, components(path)?.len() - 3)?;
        protected_acl(&chain.last().ok_or(StartupError::UnsafePath)?.handle, &sid)?;
        let directory = Self {
            chain,
            sid,
            test_marker,
        };
        #[cfg(test)]
        if let Some(marker) = test_marker {
            if directory.read(TEST_MARKER, marker.len())?.as_deref() != Some(marker.as_slice()) {
                return Err(StartupError::UnsafePath);
            }
        }
        #[cfg(not(test))]
        if test_marker.is_some() {
            return Err(StartupError::UnsafePath);
        }
        Ok(directory)
    }

    fn recheck(&self) -> Result<()> {
        for pin in &self.chain {
            metadata(&pin.handle, true)?;
            if pin.private {
                protected_acl(&pin.handle, &self.sid)?;
            }
            let (_, current) = checked(&pin.path, true, pin.private, &self.sid)?;
            if current != pin.id {
                return Err(StartupError::UnsafePath);
            }
        }
        Ok(())
    }

    fn child(&self, name: &str) -> Result<PathBuf> {
        let test_file = cfg!(test) && self.test_marker.is_some() && name == TEST_MARKER;
        if !matches!(name, LOCK_NAME | RECEIPT_NAME) && !pending(name) && !test_file {
            return Err(StartupError::UnsafePath);
        }
        Ok(self
            .chain
            .last()
            .ok_or(StartupError::UnsafePath)?
            .path
            .join(name))
    }

    fn file(&self, name: &str) -> Result<Option<File>> {
        self.recheck()?;
        let path = self.child(name)?;
        let file = match open_path_code(&path, false, false, OPEN_EXISTING, null()) {
            Ok(file) => file,
            Err(ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) => return Ok(None),
            Err(_) => return Err(StartupError::Io),
        };
        metadata(&file, false)?;
        protected_acl(&file, &self.sid)?;
        let before = id(&file)?;
        if before.volume != self.chain[0].id.volume {
            return Err(StartupError::UnsafePath);
        }
        streams(&path, false)?;
        let reopened = open_path(&path, false, false, OPEN_EXISTING, null())?;
        if id(&reopened)? != before {
            return Err(StartupError::UnsafePath);
        }
        self.recheck()?;
        Ok(Some(file))
    }

    fn read(&self, name: &str, limit: usize) -> Result<Option<Vec<u8>>> {
        let Some(mut file) = self.file(name)? else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        Read::by_ref(&mut file)
            .take(limit as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| StartupError::Io)?;
        if bytes.len() > limit {
            return Err(StartupError::Corrupt);
        }
        Ok(Some(bytes))
    }

    fn lock(&self, until: Instant, create: bool) -> Result<File> {
        self.recheck()?;
        let path = self.child(LOCK_NAME)?;
        if self.file(LOCK_NAME)?.is_none() {
            if !create {
                return Err(StartupError::Corrupt);
            }
            for entry in std::fs::read_dir(path.parent().ok_or(StartupError::UnsafePath)?)
                .map_err(|_| StartupError::Io)?
            {
                let name = entry.map_err(|_| StartupError::Io)?.file_name();
                if self.test_marker.is_none() || name != TEST_MARKER {
                    return Err(StartupError::Corrupt);
                }
            }
            let (attributes, descriptor) = security_attributes(&self.sid)?;
            let created = open_path_code(&path, false, true, CREATE_NEW, &attributes);
            unsafe {
                LocalFree(descriptor);
            }
            match created {
                Ok(file) => {
                    metadata(&file, false)?;
                    protected_acl(&file, &self.sid)?;
                    file.sync_all().map_err(|_| StartupError::Io)?;
                }
                Err(ERROR_ALREADY_EXISTS) => {}
                Err(_) => return Err(StartupError::Io),
            }
        }
        let file = open_path(&path, false, true, OPEN_EXISTING, null())?;
        if metadata(&file, false)?.EndOfFile != 0 {
            return Err(StartupError::Corrupt);
        }
        protected_acl(&file, &self.sid)?;
        let file_id = id(&file)?;
        if file_id.volume != self.chain[0].id.volume {
            return Err(StartupError::UnsafePath);
        }
        streams(&path, false)?;
        loop {
            if Instant::now() >= until {
                return Err(StartupError::Timeout);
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
                return Err(StartupError::Io);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        if id(&self.file(LOCK_NAME)?.ok_or(StartupError::UnsafePath)?)? != file_id {
            return Err(StartupError::UnsafePath);
        }
        self.recheck()?;
        Ok(file)
    }

    fn inventory(&self, allowed_pending: Option<&str>) -> Result<()> {
        self.recheck()?;
        let root = &self.chain.last().ok_or(StartupError::UnsafePath)?.path;
        let mut seen = [false; 4];
        for entry in std::fs::read_dir(root).map_err(|_| StartupError::Io)? {
            let name = entry
                .map_err(|_| StartupError::Io)?
                .file_name()
                .into_string()
                .map_err(|_| StartupError::Corrupt)?;
            let index = if name == LOCK_NAME {
                0
            } else if name == RECEIPT_NAME {
                1
            } else if Some(name.as_str()) == allowed_pending && pending(&name) {
                2
            } else if cfg!(test) && self.test_marker.is_some() && name == TEST_MARKER {
                3
            } else {
                return Err(StartupError::Corrupt);
            };
            if seen[index] {
                return Err(StartupError::Corrupt);
            }
            seen[index] = true;
            self.file(&name)?.ok_or(StartupError::Corrupt)?;
        }
        if !seen[0] || (self.test_marker.is_some() && !seen[3]) {
            return Err(StartupError::Corrupt);
        }
        self.recheck()
    }

    fn recover_pending(&self) -> Result<()> {
        self.recheck()?;
        let root = &self.chain.last().ok_or(StartupError::UnsafePath)?.path;
        let mut pending_name = None;
        for entry in std::fs::read_dir(root).map_err(|_| StartupError::Io)? {
            let name = entry
                .map_err(|_| StartupError::Io)?
                .file_name()
                .into_string()
                .map_err(|_| StartupError::Corrupt)?;
            if pending(&name) {
                if pending_name.replace(name).is_some() {
                    return Err(StartupError::Corrupt);
                }
            } else if !(matches!(name.as_str(), LOCK_NAME | RECEIPT_NAME)
                || (self.test_marker.is_some() && name == TEST_MARKER))
            {
                return Err(StartupError::Corrupt);
            }
        }
        self.inventory(pending_name.as_deref())?;
        match self.read(RECEIPT_NAME, RECEIPT_LIMIT)? {
            Some(bytes) => {
                parse_receipt(&bytes, &self.sid)?;
            }
            None if pending_name.is_some() => return Err(StartupError::Corrupt),
            None => {}
        }
        let Some(name) = pending_name else {
            return Ok(());
        };
        let path = self.child(&name)?;
        let staged = self.file(&name)?.ok_or(StartupError::Corrupt)?;
        let staged_id = id(&staged)?;
        let staged_size = metadata(&staged, false)?.EndOfFile;
        if staged_size < 0 || staged_size > RECEIPT_LIMIT as i64 {
            return Err(StartupError::Corrupt);
        }
        drop(staged);

        self.recheck()?;
        let delete = open_for_disposition(&path)?;
        metadata(&delete, false)?;
        protected_acl(&delete, &self.sid)?;
        if id(&delete)? != staged_id || staged_id.volume != self.chain[0].id.volume {
            return Err(StartupError::UnsafePath);
        }
        streams(&path, false)?;
        if id(&self.file(&name)?.ok_or(StartupError::UnsafePath)?)? != staged_id {
            return Err(StartupError::UnsafePath);
        }
        let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
        if unsafe {
            SetFileInformationByHandle(
                handle(&delete),
                FileDispositionInfo,
                &disposition as *const _ as *const c_void,
                size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        } == 0
        {
            return Err(StartupError::Io);
        }
        drop(delete);
        if self.file(&name)?.is_some() {
            return Err(StartupError::Corrupt);
        }
        self.inventory(None)
    }

    fn replace_receipt(&self, bytes: &[u8]) -> Result<()> {
        self.inventory(None)?;
        let mut random = [0u8; 16];
        getrandom::getrandom(&mut random).map_err(|_| StartupError::Io)?;
        let pending_name = format!(".pending-{:032x}", u128::from_le_bytes(random));
        let source = self.child(&pending_name)?;
        let target = self.child(RECEIPT_NAME)?;
        let (attributes, descriptor) = security_attributes(&self.sid)?;
        let created = open_path(&source, false, true, CREATE_NEW, &attributes);
        unsafe {
            LocalFree(descriptor);
        }
        let mut file = created?;
        metadata(&file, false)?;
        protected_acl(&file, &self.sid)?;
        if id(&file)?.volume != self.chain[0].id.volume {
            return Err(StartupError::UnsafePath);
        }
        file.write_all(bytes).map_err(|_| StartupError::Io)?;
        file.sync_all().map_err(|_| StartupError::Io)?;
        let staged_id = id(&file)?;
        drop(file);
        self.inventory(Some(&pending_name))?;
        if id(&self.file(&pending_name)?.ok_or(StartupError::Corrupt)?)? != staged_id
            || self
                .read(&pending_name, RECEIPT_LIMIT)?
                .ok_or(StartupError::Corrupt)?
                != bytes
        {
            return Err(StartupError::Corrupt);
        }
        let existing = self.file(RECEIPT_NAME)?.is_some();
        self.recheck()?;
        let published = if existing {
            unsafe {
                ReplaceFileW(
                    wide(target.as_os_str()).as_ptr(),
                    wide(source.as_os_str()).as_ptr(),
                    null(),
                    0,
                    null(),
                    null(),
                )
            }
        } else {
            unsafe {
                MoveFileExW(
                    wide(source.as_os_str()).as_ptr(),
                    wide(target.as_os_str()).as_ptr(),
                    MOVEFILE_WRITE_THROUGH,
                )
            }
        };
        if published == 0 {
            return Err(StartupError::Io);
        }
        let published_file = self.file(RECEIPT_NAME)?.ok_or(StartupError::Corrupt)?;
        if id(&published_file)? != staged_id
            || self
                .read(RECEIPT_NAME, RECEIPT_LIMIT)?
                .ok_or(StartupError::Corrupt)?
                != bytes
        {
            return Err(StartupError::Corrupt);
        }
        let sync_file = open_path(&target, false, true, OPEN_EXISTING, null())?;
        if id(&sync_file)? != staged_id {
            return Err(StartupError::UnsafePath);
        }
        sync_file.sync_all().map_err(|_| StartupError::Io)?;
        self.inventory(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    /// Each entry changes one field that a stop commitment must bind.
    type ReceiptMutation = (&'static str, fn(&mut StartupReceipt));

    fn receipt_binding_mutations() -> [ReceiptMutation; 12] {
        [
            ("luid", |receipt| receipt.logon_epoch.luid += 1),
            ("logon time", |receipt| receipt.logon_epoch.logon_time += 1),
            ("account SID", |receipt| receipt.logon_epoch.sid[7] ^= 1),
            ("session", |receipt| receipt.logon_epoch.session += 1),
            ("channel", |receipt| receipt.channel.push('x')),
            ("task name", |receipt| {
                receipt.definition.task_name.push('x')
            }),
            ("task fingerprint", |receipt| {
                receipt.definition.task_fingerprint.0[0] ^= 1
            }),
            ("startup path", |receipt| {
                receipt.definition.startup_path = PathBuf::from(r"C:\RDX\other.exe")
            }),
            ("startup pin", |receipt| {
                receipt.definition.startup_pin.0[0] ^= 1
            }),
            ("host path", |receipt| {
                receipt.definition.host_path = PathBuf::from(r"C:\RDX\other.exe")
            }),
            ("host pin", |receipt| receipt.definition.host_pin.0[0] ^= 1),
            ("media pin", |receipt| {
                receipt.definition.media_pin.0[0] ^= 1
            }),
        ]
    }

    fn test_root(marker: [u8; 16]) -> PathBuf {
        let local_app_data = installed_lan_root()
            .unwrap()
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        local_app_data
            .join(format!(
                "RDX-startup-test-{:032x}",
                u128::from_le_bytes(marker)
            ))
            .join(CHANNEL)
            .join("startup")
    }

    fn existing_test_store(marker: [u8; 16]) -> StartupStore {
        let root = test_root(marker);
        let directory = Directory::open(&root, Some(marker)).unwrap();
        assert!(directory.file(LOCK_NAME).unwrap().is_some());
        StartupStore {
            root,
            test_marker: Some(marker),
            create_lock: false,
        }
    }

    struct Fixture {
        marker: [u8; 16],
        root: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let mut marker = [0u8; 16];
            getrandom::getrandom(&mut marker).unwrap();
            let root = test_root(marker);
            assert!(Directory::create_private_chain(&root).unwrap());
            let directory = Directory::open(&root, None).unwrap();
            let path = root.join(TEST_MARKER);
            let (attributes, descriptor) = security_attributes(&directory.sid).unwrap();
            let created = open_path(&path, false, true, CREATE_NEW, &attributes);
            unsafe {
                LocalFree(descriptor);
            }
            let mut file = created.unwrap();
            file.write_all(&marker).unwrap();
            file.sync_all().unwrap();
            Self { marker, root }
        }

        fn store(&self) -> StartupStore {
            let directory = Directory::open(&self.root, Some(self.marker)).unwrap();
            drop(directory);
            StartupStore {
                root: self.root.clone(),
                test_marker: Some(self.marker),
                create_lock: true,
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let directory = Directory::open(&self.root, Some(self.marker)).unwrap();
            for entry in std::fs::read_dir(&self.root).unwrap() {
                let name = entry.unwrap().file_name();
                let name = name.to_str().unwrap();
                assert!(matches!(name, TEST_MARKER | LOCK_NAME | RECEIPT_NAME));
            }
            assert_eq!(
                directory.read(TEST_MARKER, 16).unwrap().as_deref(),
                Some(self.marker.as_slice())
            );
            drop(directory);
            for name in [RECEIPT_NAME, LOCK_NAME, TEST_MARKER] {
                let path = self.root.join(name);
                if path.exists() {
                    std::fs::remove_file(path).unwrap();
                }
            }
            std::fs::remove_dir(&self.root).unwrap();
            std::fs::remove_dir(self.root.parent().unwrap()).unwrap();
            std::fs::remove_dir(self.root.parent().unwrap().parent().unwrap()).unwrap();
        }
    }

    fn definition(name: &str) -> StartupDefinition {
        let pin = Sha256Pin::from_digest([7u8; 32]);
        StartupDefinition::new(
            name,
            "--channel development",
            PathBuf::from(r"C:\RDX\startup.exe"),
            pin,
            PathBuf::from(r"\\?\C:\RDX\host.exe"),
            pin,
            pin,
        )
        .unwrap()
    }

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(2)
    }

    fn stage_pending(fixture: &Fixture, name: &str, bytes: &[u8]) {
        assert!(pending(name));
        let directory = Directory::open(&fixture.root, Some(fixture.marker)).unwrap();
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

    #[test]
    fn stop_phase_preserves_hex_for_every_input_nibble() {
        for nibble in b"0123456789abcdef" {
            let generation = std::iter::repeat_n(*nibble as char, 64).collect::<String>();
            let pending = stop_generation(&generation, StopPhase::Pending);
            let confirmed = stop_generation(&pending, StopPhase::Confirmed);
            assert!(valid_nonce(&pending));
            assert!(valid_nonce(&confirmed));
            assert!(has_stop_phase(&pending, StopPhase::Pending));
            assert!(has_stop_phase(&confirmed, StopPhase::Confirmed));
            assert_eq!(&pending[1..], &generation[1..]);
            assert_eq!(&confirmed[1..], &generation[1..]);
        }
    }

    /// An elevated startup owner and a standard `rdx` of one sign-in must name the same
    /// logon, or every receipt the owner writes reads as another logon's. An elevation type
    /// Windows does not define names no sign-in.
    #[test]
    fn the_sign_in_token_follows_the_elevation_type_and_refuses_an_unknown_one() {
        assert_eq!(
            sign_in_token(TokenElevationTypeDefault),
            Ok(SignInToken::Own)
        );
        assert_eq!(
            sign_in_token(TokenElevationTypeLimited),
            Ok(SignInToken::Own)
        );
        assert_eq!(
            sign_in_token(TokenElevationTypeFull),
            Ok(SignInToken::Linked)
        );
        for unknown in [0, 4, -1] {
            assert_eq!(sign_in_token(unknown), Err(StartupError::Io), "{unknown}");
        }
    }

    #[test]
    fn logon_epoch_requires_matching_token_and_lsa_fields() {
        let sid = [1, 1, 0, 0, 0, 0, 0, 5, 21, 0, 0, 0];
        let other_sid = [1, 1, 0, 0, 0, 0, 0, 5, 22, 0, 0, 0];
        let size = size_of::<SECURITY_LOGON_SESSION_DATA>() as u32;
        let token = || TokenLogon {
            luid: 7,
            sid: &sid,
            session: 2,
        };
        let lsa = || LsaLogon {
            size,
            luid: 7,
            sid: Some(&sid),
            session: 2,
            logon_time: 100,
        };
        assert!(validated_logon_epoch(token(), lsa()).is_ok());
        assert_eq!(
            validated_logon_epoch(
                token(),
                LsaLogon {
                    size: size - 1,
                    ..lsa()
                }
            ),
            Err(StartupError::Io)
        );
        for result in [
            validated_logon_epoch(
                TokenLogon { luid: 0, ..token() },
                LsaLogon { luid: 0, ..lsa() },
            ),
            validated_logon_epoch(token(), LsaLogon { luid: 8, ..lsa() }),
            validated_logon_epoch(token(), LsaLogon { sid: None, ..lsa() }),
            validated_logon_epoch(
                token(),
                LsaLogon {
                    sid: Some(&other_sid),
                    ..lsa()
                },
            ),
            validated_logon_epoch(
                token(),
                LsaLogon {
                    session: 3,
                    ..lsa()
                },
            ),
            validated_logon_epoch(
                token(),
                LsaLogon {
                    logon_time: 0,
                    ..lsa()
                },
            ),
        ] {
            assert_eq!(result, Err(StartupError::Io));
        }
    }

    #[test]
    fn version_channel_and_account_binding_reject_invalid_receipts() {
        let fixture = Fixture::new();
        let guard = fixture.store().lock(deadline()).unwrap();
        let receipt = guard
            .new_receipt(definition("RDX Test Task"), StartupState::Stopped)
            .unwrap();
        let mut json = serde_json::to_value(&receipt).unwrap();
        let sid = guard.directory.sid.as_slice();
        assert!(parse_receipt(&serde_json::to_vec(&json).unwrap(), sid).is_ok());
        let legacy = serde_json::json!({
            "version": 1,
            "channel": CHANNEL,
            "account_sid": sid,
            "generation": receipt.generation(),
            "logon_id": guard.logon_epoch.luid,
            "definition": receipt.definition(),
            "state": receipt.state(),
        });
        assert_eq!(
            parse_receipt(&serde_json::to_vec(&legacy).unwrap(), sid),
            Err(StartupError::Corrupt)
        );
        json["version"] = 1.into();
        assert_eq!(
            parse_receipt(&serde_json::to_vec(&json).unwrap(), sid),
            Err(StartupError::Corrupt)
        );
        json["version"] = 2.into();
        json["channel"] = "other".into();
        assert_eq!(
            parse_receipt(&serde_json::to_vec(&json).unwrap(), sid),
            Err(StartupError::Corrupt)
        );
        json["channel"] = CHANNEL.into();
        let mut foreign_sid = sid.to_vec();
        foreign_sid[7] ^= 1;
        assert_eq!(
            parse_receipt(&serde_json::to_vec(&json).unwrap(), &foreign_sid),
            Err(StartupError::Corrupt)
        );
        json["unexpected"] = true.into();
        assert_eq!(
            parse_receipt(&serde_json::to_vec(&json).unwrap(), sid),
            Err(StartupError::Corrupt)
        );
    }

    #[test]
    fn observed_stop_commits_to_exact_host_and_repeated_stop_is_stable() {
        let fixture = Fixture::new();
        let guard = fixture.store().lock(deadline()).unwrap();
        let expected = definition("RDX Observed Test Task");
        let instance = HostInstance::try_from("a5".repeat(32)).unwrap();
        let observed = ObservedHost::new(42, instance.clone(), ListenerStatus::Listening).unwrap();
        let started = guard
            .new_receipt(
                expected.clone(),
                StartupState::Started {
                    observed: Some(observed),
                },
            )
            .unwrap();
        guard.write(&started).unwrap();
        let stopped = guard.stop_same_logon(&expected).unwrap();
        assert_ne!(stopped.generation(), started.generation());
        assert!(valid_nonce(stopped.generation()));
        assert!(stopped_target_matches(
            &stopped,
            42,
            &instance,
            guard.logon_epoch()
        ));
        let bytes = serde_json::to_vec(&stopped).unwrap();
        assert_eq!(
            parse_receipt(&bytes, &guard.directory.sid),
            Ok(stopped.clone())
        );
        assert!(stopped.supports_durable_stop_confirmation());
        assert!(stopped.stop_nonce.is_some());
        assert!(has_stop_phase(stopped.generation(), StopPhase::Pending));
        assert_eq!(
            guard.with_startup_decision(&expected, |_, candidate| Ok(candidate)),
            Ok(AutomaticStartCandidate::BlockedBySameLogonStop)
        );
        assert!(!stopped_target_matches(
            &stopped,
            43,
            &instance,
            guard.logon_epoch()
        ));
        assert!(!stopped_target_matches(
            &stopped,
            0,
            &instance,
            guard.logon_epoch()
        ));
        let other_instance = HostInstance::try_from("b5".repeat(32)).unwrap();
        assert!(!stopped_target_matches(
            &stopped,
            42,
            &other_instance,
            guard.logon_epoch()
        ));
        assert_eq!(guard.stop_same_logon(&expected).unwrap(), stopped);
        assert_eq!(guard.read().unwrap(), Some(stopped));
    }

    #[test]
    fn legacy_v2_receipts_remain_readable_without_durable_confirmation() {
        let fixture = Fixture::new();
        let guard = fixture.store().lock(deadline()).unwrap();
        let expected = definition("RDX Legacy Receipt Task");
        let instance = HostInstance::try_from("a5".repeat(32)).unwrap();
        let observed = ObservedHost::new(42, instance.clone(), ListenerStatus::Listening).unwrap();
        let mut started = guard
            .new_receipt(
                expected.clone(),
                StartupState::Started {
                    observed: Some(observed),
                },
            )
            .unwrap();
        started.version = 2;
        guard.write(&started).unwrap();
        let stopped = guard.stop_same_logon(&expected).unwrap();
        assert_eq!(stopped.version, 2);
        assert!(!stopped.supports_durable_stop_confirmation());
        assert!(stopped_target_matches(
            &stopped,
            42,
            &instance,
            guard.logon_epoch()
        ));
        let bytes = serde_json::to_vec(&stopped).unwrap();
        assert!(!serde_json::from_slice::<serde_json::Value>(&bytes)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("stop_nonce"));
        assert_eq!(
            parse_receipt(&bytes, &guard.directory.sid),
            Ok(stopped.clone())
        );
        let confirmed = guard.confirm_stop(&expected, &stopped).unwrap();
        assert!(confirmed_stop_matches(&confirmed, guard.logon_epoch()));
        assert!(!confirmed_stop_follows(
            &stopped,
            &confirmed,
            guard.logon_epoch()
        ));
    }

    #[test]
    fn v3_confirmation_follows_only_the_same_stop_event() {
        let fixture = Fixture::new();
        let guard = fixture.store().lock(deadline()).unwrap();
        let expected = definition("RDX Stop Event Task");
        let instance = HostInstance::try_from("a5".repeat(32)).unwrap();
        let observed = ObservedHost::new(42, instance.clone(), ListenerStatus::Listening).unwrap();
        let started = guard
            .new_receipt(
                expected.clone(),
                StartupState::Started {
                    observed: Some(observed.clone()),
                },
            )
            .unwrap();
        guard.write(&started).unwrap();
        let first = guard.stop_same_logon(&expected).unwrap();
        let first_confirmed = guard.confirm_stop(&expected, &first).unwrap();
        assert!(confirmed_stop_follows(
            &first,
            &first_confirmed,
            guard.logon_epoch()
        ));
        assert!(!confirmed_stop_follows(&first, &first, guard.logon_epoch()));

        let mut changed_binding = first_confirmed.clone();
        changed_binding.definition.host_pin.0[0] ^= 1;
        assert!(!confirmed_stop_follows(
            &first,
            &changed_binding,
            guard.logon_epoch()
        ));
        let mut changed_state = first_confirmed.clone();
        changed_state.state = StartupState::Started { observed: None };
        assert!(!confirmed_stop_follows(
            &first,
            &changed_state,
            guard.logon_epoch()
        ));
        let prior_epoch = LogonEpoch {
            logon_time: guard.logon_epoch().logon_time + 1,
            ..guard.logon_epoch().clone()
        };
        assert!(!confirmed_stop_follows(
            &first,
            &first_confirmed,
            &prior_epoch
        ));

        let rearmed = guard
            .new_receipt(
                expected.clone(),
                StartupState::Started {
                    observed: Some(observed),
                },
            )
            .unwrap();
        guard
            .replace_after_explicit_install(&expected, &rearmed)
            .unwrap();
        let second = guard.stop_same_logon(&expected).unwrap();
        let second_confirmed = guard.confirm_stop(&expected, &second).unwrap();
        assert_ne!(first.stop_nonce, second.stop_nonce);
        assert_ne!(first.generation, second.generation);
        assert!(stopped_target_matches(
            &second,
            42,
            &instance,
            guard.logon_epoch()
        ));
        assert!(confirmed_stop_follows(
            &second,
            &second_confirmed,
            guard.logon_epoch()
        ));
        assert!(!confirmed_stop_follows(
            &first,
            &second_confirmed,
            guard.logon_epoch()
        ));
    }

    #[test]
    fn observed_stop_commitment_binds_every_receipt_identity_field() {
        let fixture = Fixture::new();
        let guard = fixture.store().lock(deadline()).unwrap();
        let expected = definition("RDX Binding Test Task");
        let instance = HostInstance::try_from("a5".repeat(32)).unwrap();
        let observed =
            ObservedHost::new(42, instance.clone(), ListenerStatus::Unavailable).unwrap();
        let started = guard
            .new_receipt(
                expected.clone(),
                StartupState::Started {
                    observed: Some(observed),
                },
            )
            .unwrap();
        guard.write(&started).unwrap();
        let stopped = guard.stop_same_logon(&expected).unwrap();

        let mutations = receipt_binding_mutations();
        for (field, mutate) in mutations {
            let mut changed = stopped.clone();
            mutate(&mut changed);
            assert_ne!(
                stop_target_commitment(&changed, 42, &instance),
                stopped.generation,
                "{field} must change the commitment"
            );
            assert!(!stopped_target_matches(
                &changed,
                42,
                &instance,
                guard.logon_epoch()
            ));
        }

        let mut changed = stopped.clone();
        changed.version = 1;
        changed.generation = stop_target_commitment(&changed, 42, &instance);
        assert!(!stopped_target_matches(
            &changed,
            42,
            &instance,
            guard.logon_epoch()
        ));
        let mut changed = stopped.clone();
        changed.state = StartupState::Started { observed: None };
        assert!(!stopped_target_matches(
            &changed,
            42,
            &instance,
            guard.logon_epoch()
        ));
        assert!(!stopped_target_matches(
            &stopped,
            42,
            &instance,
            &LogonEpoch {
                logon_time: guard.logon_epoch().logon_time + 1,
                ..guard.logon_epoch().clone()
            }
        ));
    }

    #[test]
    fn confirmed_stop_preserves_target_commitment_without_lifting_stop_fence() {
        let fixture = Fixture::new();
        let guard = fixture.store().lock(deadline()).unwrap();
        let expected = definition("RDX Confirmed Stop Task");
        let instance = HostInstance::try_from("a5".repeat(32)).unwrap();
        let observed = ObservedHost::new(42, instance.clone(), ListenerStatus::Listening).unwrap();
        let started = guard
            .new_receipt(
                expected.clone(),
                StartupState::Started {
                    observed: Some(observed),
                },
            )
            .unwrap();
        guard.write(&started).unwrap();
        let stopped = guard.stop_same_logon(&expected).unwrap();
        assert!(stopped_target_matches(
            &stopped,
            42,
            &instance,
            guard.logon_epoch()
        ));
        assert!(!confirmed_stop_matches(&stopped, guard.logon_epoch()));

        let confirmed = guard.confirm_stop(&expected, &stopped).unwrap();
        assert!(valid_nonce(confirmed.generation()));
        assert_ne!(confirmed.generation(), stopped.generation());
        assert_eq!(&confirmed.generation()[1..], &stopped.generation()[1..]);
        assert!(confirmed_stop_follows(
            &stopped,
            &confirmed,
            guard.logon_epoch()
        ));
        assert!(confirmed_stop_matches(&confirmed, guard.logon_epoch()));
        assert!(!stopped_target_matches(
            &confirmed,
            42,
            &instance,
            guard.logon_epoch()
        ));
        assert_eq!(guard.read().unwrap(), Some(confirmed.clone()));
        assert_eq!(
            guard.confirm_stop(&expected, &confirmed),
            Ok(confirmed.clone())
        );
        assert_eq!(
            guard.with_startup_decision(&expected, |_, candidate| Ok(candidate)),
            Ok(AutomaticStartCandidate::BlockedBySameLogonStop)
        );
        assert_eq!(guard.write(&started), Err(StartupError::StoppedFence));
        assert_eq!(
            guard.confirm_stop(&expected, &stopped),
            Err(StartupError::BindingMismatch)
        );
    }

    #[test]
    fn confirmed_stop_commitment_binds_epoch_channel_and_definition() {
        let fixture = Fixture::new();
        let guard = fixture.store().lock(deadline()).unwrap();
        let expected = definition("RDX Confirmed Binding Task");
        let mut stopped = guard
            .new_receipt(expected.clone(), StartupState::Stopped)
            .unwrap();
        stopped.version = 2;
        guard.write(&stopped).unwrap();
        let confirmed = guard.confirm_stop(&expected, &stopped).unwrap();

        let mutations = receipt_binding_mutations();
        for (field, mutate) in mutations {
            let mut changed = confirmed.clone();
            mutate(&mut changed);
            assert_ne!(
                confirmed_stop_commitment(&changed),
                confirmed.generation,
                "{field} must change the commitment"
            );
            assert!(!confirmed_stop_matches(&changed, guard.logon_epoch()));
        }

        let mut changed = confirmed.clone();
        changed.version = 1;
        changed.generation = confirmed_stop_commitment(&changed);
        assert!(!confirmed_stop_matches(&changed, guard.logon_epoch()));
        let mut changed = confirmed.clone();
        changed.state = StartupState::Started { observed: None };
        assert!(!confirmed_stop_matches(&changed, guard.logon_epoch()));
        assert!(!confirmed_stop_matches(
            &confirmed,
            &LogonEpoch {
                logon_time: guard.logon_epoch().logon_time + 1,
                ..guard.logon_epoch().clone()
            }
        ));
    }

    #[test]
    fn confirming_stop_rejects_stale_receipts_and_prior_logons() {
        let fixture = Fixture::new();
        let mut guard = fixture.store().lock(deadline()).unwrap();
        let expected = definition("RDX Stale Confirmation Task");
        let started = guard
            .new_receipt(expected.clone(), StartupState::Started { observed: None })
            .unwrap();
        guard.write(&started).unwrap();
        assert_eq!(
            guard.confirm_stop(&expected, &started),
            Err(StartupError::StoppedFence)
        );
        let stopped = guard.stop_same_logon(&expected).unwrap();
        assert_eq!(
            guard.confirm_stop(&definition("RDX Other Task"), &stopped),
            Err(StartupError::BindingMismatch)
        );
        let mut changed = stopped.clone();
        changed.generation = "ab".repeat(32);
        guard.write(&changed).unwrap();
        assert_eq!(
            guard.confirm_stop(&expected, &stopped),
            Err(StartupError::BindingMismatch)
        );
        guard.logon_epoch.logon_time += 1;
        assert_eq!(
            guard.confirm_stop(&expected, &changed),
            Err(StartupError::LogonMismatch)
        );
    }

    #[test]
    fn unobserved_and_prior_logon_stops_normalize_pending_generation() {
        let fixture = Fixture::new();
        let mut guard = fixture.store().lock(deadline()).unwrap();
        let expected = definition("RDX Random Stop Task");
        let instance = HostInstance::try_from("a5".repeat(32)).unwrap();
        let unobserved = guard
            .new_receipt(expected.clone(), StartupState::Started { observed: None })
            .unwrap();
        guard.write(&unobserved).unwrap();
        let stopped = guard.stop_same_logon(&expected).unwrap();
        assert_eq!(
            stopped.generation(),
            stop_generation(unobserved.generation(), StopPhase::Pending)
        );
        assert!(has_stop_phase(stopped.generation(), StopPhase::Pending));
        assert!(!stopped_target_matches(
            &stopped,
            42,
            &instance,
            guard.logon_epoch()
        ));
        assert_eq!(guard.stop_same_logon(&expected).unwrap(), stopped);

        let observed = ObservedHost::new(42, instance.clone(), ListenerStatus::Listening).unwrap();
        let started = guard
            .new_receipt(
                expected.clone(),
                StartupState::Started {
                    observed: Some(observed),
                },
            )
            .unwrap();
        guard
            .replace_after_explicit_install(&expected, &started)
            .unwrap();
        guard.logon_epoch.logon_time += 1;
        let prior_stop = guard.stop_same_logon(&expected).unwrap();
        assert_ne!(prior_stop.generation(), started.generation());
        assert!(has_stop_phase(prior_stop.generation(), StopPhase::Pending));
        assert!(!stopped_target_matches(
            &prior_stop,
            42,
            &instance,
            guard.logon_epoch()
        ));
    }

    #[test]
    fn child_lock_probe() {
        let Some(encoded) = std::env::var_os("RDX_STARTUP_TEST_MARKER") else {
            return;
        };
        let encoded = encoded.to_str().unwrap();
        assert_eq!(encoded.len(), 32);
        let mut marker = [0u8; 16];
        for (index, chunk) in encoded.as_bytes().as_chunks::<2>().0.iter().enumerate() {
            marker[index] = u8::from_str_radix(std::str::from_utf8(chunk).unwrap(), 16).unwrap();
        }
        let store = existing_test_store(marker);
        assert_eq!(
            store
                .lock(Instant::now() + Duration::from_millis(150))
                .err(),
            Some(StartupError::Timeout)
        );
        println!("RDX_CHILD_LOCK_PROBE_PASSED");
    }

    #[test]
    fn guarded_receipt_roundtrip_and_logon_fence() {
        let fixture = Fixture::new();
        let store = fixture.store();
        let mut guard = store.lock(deadline()).unwrap();
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "windows_startup::tests::child_lock_probe",
                "--nocapture",
            ])
            .env(
                "RDX_STARTUP_TEST_MARKER",
                fixture
                    .marker
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>(),
            )
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "child process failed to contend for lock"
        );
        assert!(child
            .stdout
            .windows(b"RDX_CHILD_LOCK_PROBE_PASSED".len())
            .any(|window| window == b"RDX_CHILD_LOCK_PROBE_PASSED"));
        assert_eq!(
            store.lock(Instant::now() + Duration::from_millis(25)).err(),
            Some(StartupError::Timeout)
        );
        assert_eq!(guard.read().unwrap(), None);

        let expected = definition("RDX Test Task");
        let changed = definition("RDX Changed Test Task");
        let mut called = false;
        assert_eq!(
            guard.with_startup_decision(&expected, |_, candidate| {
                called = true;
                Ok(candidate)
            }),
            Err(StartupError::MissingReceipt)
        );
        assert!(!called);
        let receipt = guard
            .new_receipt(expected.clone(), StartupState::Started { observed: None })
            .unwrap();
        guard.write(&receipt).unwrap();
        assert_eq!(guard.read().unwrap(), Some(receipt.clone()));
        assert_eq!(
            guard.with_startup_decision(&changed, |_, candidate| {
                called = true;
                Ok(candidate)
            }),
            Err(StartupError::BindingMismatch)
        );
        assert!(!called);
        let stopped = guard.stop_same_logon(&expected).unwrap();
        assert_eq!(
            stopped.generation(),
            stop_generation(receipt.generation(), StopPhase::Pending)
        );
        let decision = guard
            .with_startup_decision(&expected, |_, result| Ok(result))
            .unwrap();
        assert_eq!(decision, AutomaticStartCandidate::BlockedBySameLogonStop);
        assert_eq!(
            guard.with_startup_decision(&changed, |_, candidate| {
                called = true;
                Ok(candidate)
            }),
            Err(StartupError::BindingMismatch)
        );
        assert!(!called);
        let rearmed = guard
            .new_receipt(changed.clone(), StartupState::Started { observed: None })
            .unwrap();
        assert_eq!(guard.write(&rearmed), Err(StartupError::StoppedFence));
        assert_eq!(
            guard.replace_after_explicit_install(&expected, &rearmed),
            Err(StartupError::BindingMismatch)
        );
        guard
            .replace_after_explicit_install(&changed, &rearmed)
            .unwrap();
        let stopped = guard.stop_same_logon(&changed).unwrap();

        guard.logon_epoch.logon_time += 1;
        assert_eq!(
            guard.with_startup_decision(&changed, |_, result| Ok(result)),
            Ok(AutomaticStartCandidate::NeedsExternalVerification)
        );
        let refreshed_stop = guard.stop_same_logon(&changed).unwrap();
        assert_eq!(refreshed_stop.logon_epoch(), guard.logon_epoch());
        assert_ne!(refreshed_stop.generation(), stopped.generation());
        assert_eq!(
            guard.with_startup_decision(&changed, |_, result| Ok(result)),
            Ok(AutomaticStartCandidate::BlockedBySameLogonStop)
        );
        drop(guard);

        let guard = store.lock(deadline()).unwrap();
        assert_eq!(guard.read().unwrap(), Some(refreshed_stop));
        guard.directory.replace_receipt(b"{").unwrap();
        assert_eq!(guard.read().err(), Some(StartupError::Corrupt));
        drop(guard);
        assert_eq!(store.lock(deadline()).err(), Some(StartupError::Corrupt));
    }

    #[test]
    fn prior_stopped_logon_rearms_only_after_definition_check() {
        let fixture = Fixture::new();
        let mut guard = fixture.store().lock(deadline()).unwrap();
        let expected = definition("RDX Test Task");
        let changed = definition("RDX Changed Test Task");
        assert_eq!(
            guard.rearm_prior_logon(&expected),
            Err(StartupError::MissingReceipt)
        );
        let started = guard
            .new_receipt(expected.clone(), StartupState::Started { observed: None })
            .unwrap();
        guard.write(&started).unwrap();
        let stopped = guard.stop_same_logon(&expected).unwrap();
        assert_eq!(
            guard.rearm_prior_logon(&expected),
            Err(StartupError::StoppedFence)
        );
        guard.logon_epoch.logon_time += 1;
        assert_eq!(
            guard.rearm_prior_logon(&changed),
            Err(StartupError::BindingMismatch)
        );
        assert_eq!(guard.read().unwrap(), Some(stopped.clone()));
        let rearmed = guard.rearm_prior_logon(&expected).unwrap();
        assert_ne!(rearmed.generation(), stopped.generation());
        assert_eq!(rearmed.logon_epoch(), guard.logon_epoch());
        assert_eq!(rearmed.definition(), &expected);
        assert_eq!(rearmed.state(), &StartupState::Started { observed: None });
        assert_eq!(guard.read().unwrap(), Some(rearmed.clone()));
        assert_eq!(
            guard.rearm_prior_logon(&expected),
            Err(StartupError::LogonMismatch)
        );
        assert_eq!(guard.read().unwrap(), Some(rearmed));
    }

    #[test]
    fn prior_observed_logon_rearms_without_reusing_host_observation() {
        let fixture = Fixture::new();
        let mut guard = fixture.store().lock(deadline()).unwrap();
        let expected = definition("RDX Test Task");
        let observed = ObservedHost::new(
            42,
            HostInstance::try_from(nonce().unwrap()).unwrap(),
            ListenerStatus::Listening,
        )
        .unwrap();
        let previous = guard
            .new_receipt(
                expected.clone(),
                StartupState::Started {
                    observed: Some(observed),
                },
            )
            .unwrap();
        guard.write(&previous).unwrap();
        assert_eq!(
            guard.rearm_prior_logon(&expected),
            Err(StartupError::LogonMismatch)
        );
        guard.logon_epoch.logon_time += 1;
        assert_eq!(
            guard.with_startup_decision(&expected, |_, candidate| Ok(candidate)),
            Ok(AutomaticStartCandidate::NeedsExternalVerification)
        );
        let rearmed = guard.rearm_prior_logon(&expected).unwrap();
        assert_ne!(rearmed.generation(), previous.generation());
        assert_eq!(rearmed.state(), &StartupState::Started { observed: None });
        assert_eq!(guard.read().unwrap(), Some(rearmed));
        guard.directory.replace_receipt(b"{").unwrap();
        assert_eq!(
            guard.rearm_prior_logon(&expected),
            Err(StartupError::Corrupt)
        );
    }

    #[test]
    fn inspection_refuses_pending_state_without_recovery() {
        let fixture = Fixture::new();
        let store = fixture.store();
        let guard = store.lock(deadline()).unwrap();
        let committed = guard
            .new_receipt(definition("RDX Inspect Task"), StartupState::Stopped)
            .unwrap();
        guard.write(&committed).unwrap();
        drop(guard);

        let inspection: StartupInspectGuard = store.inspect(deadline()).unwrap();
        assert_eq!(inspection.read().unwrap(), Some(committed.clone()));
        drop(inspection);

        let name = ".pending-00000000000000000000000000000001";
        stage_pending(&fixture, name, b"unused");
        assert_eq!(store.inspect(deadline()).err(), Some(StartupError::Corrupt));
        let directory = Directory::open(&fixture.root, Some(fixture.marker)).unwrap();
        assert_eq!(
            directory.read(name, RECEIPT_LIMIT).unwrap(),
            Some(b"unused".to_vec())
        );
        assert_eq!(
            directory.read(RECEIPT_NAME, RECEIPT_LIMIT).unwrap(),
            Some(serde_json::to_vec(&committed).unwrap())
        );
        drop(directory);
        let recovered = store.lock(deadline()).unwrap();
        assert!(recovered.directory.file(name).unwrap().is_none());
    }

    #[test]
    fn recovers_bounded_owned_pending_without_promoting_it() {
        let fixture = Fixture::new();
        let store = fixture.store();
        let guard = store.lock(deadline()).unwrap();
        let expected = definition("RDX Recovery Task");
        let committed = guard
            .new_receipt(expected.clone(), StartupState::Started { observed: None })
            .unwrap();
        guard.write(&committed).unwrap();
        let staged = guard.new_receipt(expected, StartupState::Stopped).unwrap();
        drop(guard);

        let name = ".pending-00000000000000000000000000000001";
        stage_pending(&fixture, name, &serde_json::to_vec(&staged).unwrap());
        let guard = store.lock(deadline()).unwrap();
        assert_eq!(guard.read().unwrap(), Some(committed.clone()));
        assert!(guard.directory.file(name).unwrap().is_none());
        drop(guard);

        stage_pending(&fixture, name, b"{");
        let guard = store.lock(deadline()).unwrap();
        assert!(guard.directory.file(name).unwrap().is_none());
        assert_eq!(guard.read().unwrap(), Some(committed.clone()));
        drop(guard);

        stage_pending(&fixture, name, &vec![0; RECEIPT_LIMIT + 1]);
        assert_eq!(store.lock(deadline()).err(), Some(StartupError::Corrupt));
        let directory = Directory::open(&fixture.root, Some(fixture.marker)).unwrap();
        assert!(directory.file(name).unwrap().is_some());
        assert_eq!(
            directory.read(RECEIPT_NAME, RECEIPT_LIMIT).unwrap(),
            Some(serde_json::to_vec(&committed).unwrap())
        );
        drop(directory);
        std::fs::remove_file(fixture.root.join(name)).unwrap();
    }

    #[test]
    fn lone_pending_without_commit_requires_reconciliation() {
        let fixture = Fixture::new();
        let store = fixture.store();
        let guard = store.lock(deadline()).unwrap();
        let staged = guard
            .new_receipt(
                definition("RDX Uncommitted Test Task"),
                StartupState::Started { observed: None },
            )
            .unwrap();
        drop(guard);

        let name = ".pending-00000000000000000000000000000004";
        let bytes = serde_json::to_vec(&staged).unwrap();
        stage_pending(&fixture, name, &bytes);
        assert_eq!(store.lock(deadline()).err(), Some(StartupError::Corrupt));
        let directory = Directory::open(&fixture.root, Some(fixture.marker)).unwrap();
        assert_eq!(directory.read(RECEIPT_NAME, RECEIPT_LIMIT).unwrap(), None);
        assert_eq!(directory.read(name, RECEIPT_LIMIT).unwrap(), Some(bytes));
        drop(directory);
        std::fs::remove_file(fixture.root.join(name)).unwrap();
        assert_eq!(store.lock(deadline()).unwrap().read().unwrap(), None);
    }

    #[test]
    fn rejects_multiple_pending_or_foreign_inventory() {
        let fixture = Fixture::new();
        let store = fixture.store();
        drop(store.lock(deadline()).unwrap());
        let first = ".pending-00000000000000000000000000000001";
        let second = ".pending-00000000000000000000000000000002";
        stage_pending(&fixture, first, b"");
        stage_pending(&fixture, second, b"");
        assert_eq!(store.lock(deadline()).err(), Some(StartupError::Corrupt));
        let directory = Directory::open(&fixture.root, Some(fixture.marker)).unwrap();
        assert!(directory.file(first).unwrap().is_some());
        assert!(directory.file(second).unwrap().is_some());
        drop(directory);
        for name in [first, second] {
            std::fs::remove_file(fixture.root.join(name)).unwrap();
        }

        let directory = Directory::open(&fixture.root, Some(fixture.marker)).unwrap();
        let foreign = fixture.root.join("foreign");
        let (attributes, descriptor) = security_attributes(&directory.sid).unwrap();
        let created = open_path(&foreign, false, true, CREATE_NEW, &attributes);
        unsafe {
            LocalFree(descriptor);
        }
        let file = created.unwrap();
        file.sync_all().unwrap();
        drop(file);
        assert_eq!(store.lock(deadline()).err(), Some(StartupError::Corrupt));
        let file = open_path(&foreign, false, false, OPEN_EXISTING, null()).unwrap();
        metadata(&file, false).unwrap();
        protected_acl(&file, &directory.sid).unwrap();
        assert_eq!(id(&file).unwrap().volume, directory.chain[0].id.volume);
        streams(&foreign, false).unwrap();
        drop(file);
        drop(directory);
        std::fs::remove_file(foreign).unwrap();
    }

    #[test]
    fn existing_nonempty_root_never_bootstraps_a_lock() {
        let fixture = Fixture::new();
        let store = fixture.store();
        let pending_name = ".pending-00000000000000000000000000000003";
        stage_pending(&fixture, pending_name, b"");
        assert_eq!(store.lock(deadline()).err(), Some(StartupError::Corrupt));
        let directory = Directory::open(&fixture.root, Some(fixture.marker)).unwrap();
        assert!(directory.file(LOCK_NAME).unwrap().is_none());
        assert!(directory.file(pending_name).unwrap().is_some());
        drop(directory);
        std::fs::remove_file(fixture.root.join(pending_name)).unwrap();

        let directory = Directory::open(&fixture.root, Some(fixture.marker)).unwrap();
        let foreign = fixture.root.join("foreign");
        let (attributes, descriptor) = security_attributes(&directory.sid).unwrap();
        let created = open_path(&foreign, false, true, CREATE_NEW, &attributes);
        unsafe {
            LocalFree(descriptor);
        }
        let file = created.unwrap();
        file.sync_all().unwrap();
        drop(file);
        assert_eq!(store.lock(deadline()).err(), Some(StartupError::Corrupt));
        assert!(directory.file(LOCK_NAME).unwrap().is_none());
        let file = open_path(&foreign, false, false, OPEN_EXISTING, null()).unwrap();
        metadata(&file, false).unwrap();
        protected_acl(&file, &directory.sid).unwrap();
        assert_eq!(id(&file).unwrap().volume, directory.chain[0].id.volume);
        streams(&foreign, false).unwrap();
        drop(file);
        drop(directory);
        std::fs::remove_file(foreign).unwrap();
    }

    #[test]
    fn executable_paths_reject_unc_device_and_ads() {
        assert!(valid_executable(Path::new(r"C:\RDX\host.exe")));
        assert!(valid_executable(Path::new(r"\\?\C:\RDX\host.exe")));
        for path in [
            r"\\server\share\host.exe",
            r"\\?\UNC\server\share\host.exe",
            r"\\.\C:\RDX\host.exe",
            r"C:\RDX\host.exe:extra",
            r"C:\RDX\.\host.exe",
            r"C:\RDX\..\host.exe",
            r"\\?\C:\RDX\.\host.exe",
            r"\\?\C:\RDX\..\host.exe",
        ] {
            assert!(!valid_executable(Path::new(path)));
        }
    }

    #[test]
    fn canonical_task_binding_uses_channel_and_exact_arguments() {
        let expected_name = match CHANNEL {
            "development" => "RDX Host Development",
            "release" => "RDX Host",
            _ => {
                assert_eq!(canonical_task_name(), Err(StartupError::InvalidDefinition));
                return;
            }
        };
        assert_eq!(canonical_task_name(), Ok(expected_name));

        let host = Sha256Pin::from_digest([0xab; 32]);
        let media = Sha256Pin::from_digest([0x02; 32]);
        for path in [r"C:\RDX Host\rdx-host.exe", r"\\?\C:\RDX Host\rdx-host.exe"] {
            assert_eq!(
                canonical_task_arguments(Path::new(path), host, media).unwrap(),
                format!(
                    "run --host \"{path}\" --sha256 {} --media-sha256 {}",
                    "ab".repeat(32),
                    "02".repeat(32)
                )
            );
        }
    }

    #[test]
    fn canonical_task_arguments_reject_unsafe_or_wrong_host_paths() {
        let pin = Sha256Pin::from_digest([0; 32]);
        for path in [
            r"rdx-host.exe",
            r"\\server\share\rdx-host.exe",
            r"C:\RDX\rdx-host.exe:other",
            r"C:\RDX\..\rdx-host.exe",
            "C:\\RDX\\rdx-host.exe\" --other",
            r"C:\RDX\other.exe",
        ] {
            assert_eq!(
                canonical_task_arguments(Path::new(path), pin, pin),
                Err(StartupError::InvalidDefinition)
            );
        }
    }
}
