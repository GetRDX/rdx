//! Fixed Windows role snapshots backing the installed inbound (host) and outbound (viewer) roles.

use super::super::documents::{Inbound, OutboundDocument};
use super::{
    id, metadata, protected_acl, security_attributes, streams, wide, Contention, Directory, FileId,
    Result, StoreError,
};
use crate::lan::ExperimentalStoreChannel;
use ring::digest::{digest, SHA256};
use std::{
    fs::File,
    os::windows::{fs::FileExt, io::FromRawHandle},
    ptr::{null, null_mut},
    sync::Arc,
    time::Instant,
};
use windows_sys::Win32::{
    Foundation::{LocalFree, GENERIC_WRITE, INVALID_HANDLE_VALUE},
    Storage::FileSystem::{
        CreateFileW, CREATE_NEW, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_READ_DATA, FILE_SHARE_READ, OPEN_EXISTING, READ_CONTROL,
    },
};

const BLOCK: usize = 4096;
const PAYLOAD: usize = 1024 * 1024;
const SLOT: usize = BLOCK + PAYLOAD + BLOCK;
const FILE_SIZE: usize = 2 * SLOT;
const HEADER_MAGIC: &[u8; 8] = b"RDXROLE1";
const FOOTER_MAGIC: &[u8; 8] = b"RDXDONE1";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Role {
    Inbound,
    Outbound,
}

impl Role {
    fn name(self) -> &'static str {
        match self {
            Self::Inbound => "inbound.role",
            Self::Outbound => "outbound.role",
        }
    }

    fn lock(self) -> &'static str {
        match self {
            Self::Inbound => "inbound.lock",
            Self::Outbound => "outbound.lock",
        }
    }

    fn code(self) -> u8 {
        match self {
            Self::Inbound => 1,
            Self::Outbound => 2,
        }
    }
}

fn channel_code(channel: ExperimentalStoreChannel) -> u8 {
    match channel {
        ExperimentalStoreChannel::Development => 1,
        ExperimentalStoreChannel::Release => 2,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Snapshot {
    pub revision: u64,
    pub bytes: Vec<u8>,
    image_digest: [u8; 32],
    slot: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Recovery {
    Previous,
    Intended,
}

enum OwnerState {
    Ready(Snapshot),
    Uncertain {
        previous: Snapshot,
        intended: Vec<u8>,
    },
    Poisoned,
}

type Validator = fn(Role, ExperimentalStoreChannel, &[u8; 44], u64, &[u8]) -> Result<()>;

pub(super) fn validate_document(
    role: Role,
    channel: ExperimentalStoreChannel,
    key: &[u8; 44],
    revision: u64,
    bytes: &[u8],
) -> Result<()> {
    let document_revision = match role {
        Role::Inbound => {
            let document: Inbound =
                serde_json::from_slice(bytes).map_err(|_| StoreError::Corrupt)?;
            document.validate(channel, key)?;
            document.revision
        }
        Role::Outbound => {
            let document: OutboundDocument =
                serde_json::from_slice(bytes).map_err(|_| StoreError::Corrupt)?;
            document.validate(channel, key)?;
            document.revision
        }
    };
    if document_revision != revision {
        return Err(StoreError::Corrupt);
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) struct Binding {
    pub role: Role,
    pub channel: ExperimentalStoreChannel,
    pub identity_key: [u8; 44],
    pub validate: Validator,
}

// Synchronous file writes and flushes cannot be interrupted by this deadline API.
// Integration must isolate this owner from request handling and treat late results as uncertain.
pub(super) struct RoleSlots {
    role: Role,
    channel: ExperimentalStoreChannel,
    identity_key: [u8; 44],
    identity_digest: [u8; 32],
    file: File,
    file_id: FileId,
    _lock: File,
    validate: Validator,
    state: OwnerState,
    directory: Arc<Directory>,
}

fn hash(bytes: &[u8]) -> [u8; 32] {
    digest(&SHA256, bytes).as_ref().try_into().expect("SHA-256")
}

fn read_at(file: &File, mut at: u64, mut bytes: &mut [u8]) -> Result<()> {
    while !bytes.is_empty() {
        let count = file.seek_read(bytes, at).map_err(|_| StoreError::Io)?;
        if count == 0 {
            return Err(StoreError::Corrupt);
        }
        at += count as u64;
        bytes = &mut bytes[count..];
    }
    Ok(())
}

fn write_at(file: &File, mut at: u64, mut bytes: &[u8]) -> Result<()> {
    while !bytes.is_empty() {
        let count = file.seek_write(bytes, at).map_err(|_| StoreError::Io)?;
        if count == 0 {
            return Err(StoreError::Io);
        }
        at += count as u64;
        bytes = &bytes[count..];
    }
    Ok(())
}

fn slot_start(slot: usize) -> u64 {
    (slot * SLOT) as u64
}

fn footer_start(slot: usize) -> u64 {
    slot_start(slot) + (BLOCK + PAYLOAD) as u64
}

fn header(
    role: Role,
    channel: ExperimentalStoreChannel,
    identity: &[u8; 32],
    slot: usize,
    revision: u64,
    previous: &[u8; 32],
    bytes: &[u8],
) -> [u8; BLOCK] {
    let mut out = [0; BLOCK];
    out[0..8].copy_from_slice(HEADER_MAGIC);
    out[8] = 1;
    out[9] = role.code();
    out[10] = channel_code(channel);
    out[11] = slot as u8;
    out[12..20].copy_from_slice(&revision.to_le_bytes());
    out[20..28].copy_from_slice(&(!revision).to_le_bytes());
    out[28..32].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
    out[32..64].copy_from_slice(identity);
    out[64..96].copy_from_slice(previous);
    out[96..128].copy_from_slice(&hash(bytes));
    let envelope_digest = hash(&out[0..128]);
    out[128..160].copy_from_slice(&envelope_digest);
    out
}

fn footer(slot: usize, revision: u64, header: &[u8; BLOCK]) -> [u8; BLOCK] {
    let mut out = [0; BLOCK];
    out[0..8].copy_from_slice(FOOTER_MAGIC);
    out[8] = slot as u8;
    out[9..17].copy_from_slice(&revision.to_le_bytes());
    out[17..25].copy_from_slice(&(!revision).to_le_bytes());
    out[25..57].copy_from_slice(&header[128..160]);
    out[57..89].copy_from_slice(&header[96..128]);
    let completion_digest = hash(&out[0..89]);
    out[89..121].copy_from_slice(&completion_digest);
    out
}

fn open_role_file(directory: &Directory, role: Role, create: bool) -> Result<File> {
    directory.recheck()?;
    let path = directory.child(role.name())?;
    let (attributes, descriptor) = if create {
        let (attributes, descriptor) = security_attributes(&directory.sid)?;
        (Some(attributes), descriptor)
    } else {
        (None, null_mut())
    };
    let raw = unsafe {
        CreateFileW(
            wide(path.as_os_str()).as_ptr(),
            READ_CONTROL | FILE_READ_ATTRIBUTES | FILE_READ_DATA | GENERIC_WRITE,
            FILE_SHARE_READ,
            attributes.as_ref().map_or(null(), |value| value),
            if create { CREATE_NEW } else { OPEN_EXISTING },
            FILE_FLAG_OPEN_REPARSE_POINT,
            null_mut(),
        )
    };
    if !descriptor.is_null() {
        unsafe { LocalFree(descriptor) };
    }
    if raw == INVALID_HANDLE_VALUE {
        return Err(StoreError::Io);
    }
    let file = unsafe { File::from_raw_handle(raw) };
    metadata(&file, false)?;
    protected_acl(&file, &directory.sid)?;
    if id(&file)?.volume != directory.chain[0].id.volume {
        return Err(StoreError::UnsafePath);
    }
    streams(&path, false)?;
    directory.recheck()?;
    Ok(file)
}

fn scan_slot(
    file: &File,
    role: Role,
    channel: ExperimentalStoreChannel,
    identity: &[u8; 32],
    identity_key: &[u8; 44],
    slot: usize,
    validate: Validator,
) -> Result<Option<Snapshot>> {
    let mut completion = [0; BLOCK];
    read_at(file, footer_start(slot), &mut completion)?;
    if completion.iter().all(|byte| *byte == 0) {
        return Ok(None);
    }
    let mut envelope = [0; BLOCK];
    read_at(file, slot_start(slot), &mut envelope)?;
    let revision = u64::from_le_bytes(envelope[12..20].try_into().expect("fixed slice"));
    let size = u32::from_le_bytes(envelope[28..32].try_into().expect("fixed slice")) as usize;
    if envelope[0..8] != *HEADER_MAGIC
        || envelope[8] != 1
        || envelope[9] != role.code()
        || envelope[10] != channel_code(channel)
        || envelope[11] != slot as u8
        || envelope[20..28] != (!revision).to_le_bytes()
        || size == 0
        || size > PAYLOAD
        || envelope[32..64] != *identity
        || envelope[128..160] != hash(&envelope[0..128])
        || envelope[160..].iter().any(|byte| *byte != 0)
        || completion != footer(slot, revision, &envelope)
    {
        return Err(StoreError::Corrupt);
    }
    let mut area = vec![0; PAYLOAD];
    read_at(file, slot_start(slot) + BLOCK as u64, &mut area)?;
    if area[size..].iter().any(|byte| *byte != 0) || hash(&area[..size]) != envelope[96..128] {
        return Err(StoreError::Corrupt);
    }
    validate(role, channel, identity_key, revision, &area[..size])?;
    Ok(Some(Snapshot {
        revision,
        bytes: area[..size].to_vec(),
        image_digest: envelope[128..160].try_into().expect("fixed slice"),
        slot,
    }))
}

fn select(slots: [Option<Snapshot>; 2], file: &File) -> Result<Snapshot> {
    match slots {
        [Some(a), None] => {
            let mut envelope = [0; BLOCK];
            read_at(file, slot_start(a.slot), &mut envelope)?;
            if envelope[64..96].iter().any(|byte| *byte != 0) && a.revision == 0 {
                return Err(StoreError::Corrupt);
            }
            Ok(a)
        }
        [None, Some(b)] => Ok(b),
        [Some(a), Some(b)] => {
            let (newer, older) = if a.revision > b.revision {
                (a, b)
            } else {
                (b, a)
            };
            let mut envelope = [0; BLOCK];
            read_at(file, slot_start(newer.slot), &mut envelope)?;
            if older.revision.checked_add(1) != Some(newer.revision)
                || envelope[64..96] != older.image_digest
            {
                return Err(StoreError::Corrupt);
            }
            Ok(newer)
        }
        [None, None] => Err(StoreError::Corrupt),
    }
}

/// Scans done by a reader that holds no role lock. A concurrent commit can expose a torn
/// completion block for one scan; persistent damage still fails closed after the last one.
const UNLOCKED_SCANS: usize = 4;

/// Reads the published revision without the role lock, so listing works while an owner runs.
pub(super) fn read_unlocked(directory: &Directory, binding: Binding) -> Result<Snapshot> {
    let Binding {
        role,
        channel,
        identity_key,
        validate,
    } = binding;
    let identity_digest = hash(&identity_key);
    for scan in 1..=UNLOCKED_SCANS {
        let file = directory.file(role.name())?.ok_or(StoreError::Corrupt)?;
        if metadata(&file, false)?.EndOfFile != FILE_SIZE as i64 {
            return Err(StoreError::UnsafePath);
        }
        let [first, second] = [0, 1].map(|slot| {
            scan_slot(
                &file,
                role,
                channel,
                &identity_digest,
                &identity_key,
                slot,
                validate,
            )
        });
        match first
            .and_then(|first| Ok([first, second?]))
            .and_then(|slots| select(slots, &file))
        {
            Err(StoreError::Corrupt) if scan < UNLOCKED_SCANS => {}
            result => return result,
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    Err(StoreError::Corrupt)
}

impl RoleSlots {
    pub fn create(
        directory: Arc<Directory>,
        binding: Binding,
        initial_revision: u64,
        initial: &[u8],
        until: Instant,
    ) -> Result<Self> {
        let Binding {
            role,
            channel,
            identity_key,
            validate,
        } = binding;
        let lock = directory.lock(role.lock(), until)?;
        if directory.file(role.name())?.is_some() {
            return Err(StoreError::Corrupt);
        }
        if initial.is_empty() || initial.len() > PAYLOAD {
            return Err(StoreError::Corrupt);
        }
        validate(role, channel, &identity_key, initial_revision, initial)?;
        if Instant::now() >= until {
            return Err(StoreError::Timeout);
        }
        let file = open_role_file(&directory, role, true)?;
        file.set_len(FILE_SIZE as u64).map_err(|_| StoreError::Io)?;
        file.sync_all().map_err(|_| StoreError::Io)?;
        let mut owner = Self {
            directory,
            role,
            channel,
            identity_key,
            identity_digest: hash(&identity_key),
            file_id: id(&file)?,
            file,
            _lock: lock,
            validate,
            state: OwnerState::Poisoned,
        };
        owner.write_slot(0, initial_revision, &[0; 32], initial)?;
        let current = owner.scan()?;
        if Instant::now() >= until {
            return Err(StoreError::Timeout);
        }
        owner.state = OwnerState::Ready(current);
        Ok(owner)
    }

    pub fn open(directory: Arc<Directory>, binding: Binding, until: Instant) -> Result<Self> {
        Self::open_as(directory, binding, until, Contention::Waits)
    }

    /// [`Self::open`], where another holder of the role's lock is waited for until `until`,
    /// or refused at once as [`StoreError::Busy`] (`contention`).
    pub fn open_as(
        directory: Arc<Directory>,
        binding: Binding,
        until: Instant,
        contention: Contention,
    ) -> Result<Self> {
        let Binding {
            role,
            channel,
            identity_key,
            validate,
        } = binding;
        let lock = directory.lock_as(role.lock(), until, contention)?;
        let file = open_role_file(&directory, role, false)?;
        let mut owner = Self {
            directory,
            role,
            channel,
            identity_key,
            identity_digest: hash(&identity_key),
            file_id: id(&file)?,
            file,
            _lock: lock,
            validate,
            state: OwnerState::Poisoned,
        };
        let current = owner.scan()?;
        if Instant::now() >= until {
            return Err(StoreError::Timeout);
        }
        owner.state = OwnerState::Ready(current);
        Ok(owner)
    }

    fn scan(&mut self) -> Result<Snapshot> {
        self.directory.recheck()?;
        if id(&self.file)? != self.file_id
            || metadata(&self.file, false)?.EndOfFile != FILE_SIZE as i64
        {
            return Err(StoreError::UnsafePath);
        }
        protected_acl(&self.file, &self.directory.sid)?;
        let path = self.directory.child(self.role.name())?;
        streams(&path, false)?;
        let slots = [0, 1].map(|slot| {
            scan_slot(
                &self.file,
                self.role,
                self.channel,
                &self.identity_digest,
                &self.identity_key,
                slot,
                self.validate,
            )
        });
        let [first, second] = slots;
        let current = select([first?, second?], &self.file)?;
        self.directory.recheck()?;
        Ok(current)
    }

    pub fn snapshot(&mut self) -> Result<Snapshot> {
        let OwnerState::Ready(expected) = &self.state else {
            return Err(StoreError::Rejected);
        };
        let expected = expected.clone();
        let actual = match self.scan() {
            Ok(actual) => actual,
            Err(error) => {
                self.state = OwnerState::Poisoned;
                return Err(error);
            }
        };
        if actual != expected {
            self.state = OwnerState::Poisoned;
            return Err(StoreError::Corrupt);
        }
        Ok(actual)
    }

    fn write_slot(
        &self,
        slot: usize,
        revision: u64,
        previous: &[u8; 32],
        bytes: &[u8],
    ) -> Result<()> {
        write_at(&self.file, footer_start(slot), &[0; BLOCK])?;
        self.file.sync_all().map_err(|_| StoreError::Io)?;
        let header = header(
            self.role,
            self.channel,
            &self.identity_digest,
            slot,
            revision,
            previous,
            bytes,
        );
        write_at(&self.file, slot_start(slot), &header)?;
        let mut area = vec![0; PAYLOAD];
        area[..bytes.len()].copy_from_slice(bytes);
        write_at(&self.file, slot_start(slot) + BLOCK as u64, &area)?;
        self.file.sync_all().map_err(|_| StoreError::Io)?;
        write_at(
            &self.file,
            footer_start(slot),
            &footer(slot, revision, &header),
        )?;
        self.file.sync_all().map_err(|_| StoreError::Io)
    }

    pub fn commit(&mut self, intended: &[u8], until: Instant) -> Result<()> {
        if Instant::now() >= until {
            return Err(StoreError::Timeout);
        }
        if intended.is_empty() || intended.len() > PAYLOAD {
            return Err(StoreError::Corrupt);
        }
        let previous = self.snapshot()?;
        let revision = previous
            .revision
            .checked_add(1)
            .ok_or(StoreError::Corrupt)?;
        (self.validate)(
            self.role,
            self.channel,
            &self.identity_key,
            revision,
            intended,
        )?;
        if Instant::now() >= until {
            return Err(StoreError::Timeout);
        }
        self.state = OwnerState::Uncertain {
            previous: previous.clone(),
            intended: intended.to_vec(),
        };
        self.write_slot(
            1 - previous.slot,
            revision,
            &previous.image_digest,
            intended,
        )?;
        if self.reconcile(until)? != Recovery::Intended {
            return Err(StoreError::Io);
        }
        if Instant::now() >= until {
            return Err(StoreError::Timeout);
        }
        Ok(())
    }

    pub fn reconcile(&mut self, until: Instant) -> Result<Recovery> {
        let OwnerState::Uncertain { previous, intended } = &self.state else {
            return Err(StoreError::Rejected);
        };
        let previous = previous.clone();
        let intended = intended.clone();
        let actual = match self.scan() {
            Ok(actual) => actual,
            Err(error) => {
                self.state = OwnerState::Poisoned;
                return Err(error);
            }
        };
        self.file.sync_all().map_err(|_| StoreError::Io)?;
        if Instant::now() >= until {
            return Err(StoreError::Timeout);
        }
        let next_revision = previous
            .revision
            .checked_add(1)
            .ok_or(StoreError::Corrupt)?;
        let next_slot = 1 - previous.slot;
        let expected_header = header(
            self.role,
            self.channel,
            &self.identity_digest,
            next_slot,
            next_revision,
            &previous.image_digest,
            &intended,
        );
        let outcome = if actual == previous {
            Recovery::Previous
        } else if actual.slot == next_slot
            && actual.revision == next_revision
            && actual.bytes == intended
            && actual.image_digest == expected_header[128..160]
        {
            Recovery::Intended
        } else {
            self.state = OwnerState::Poisoned;
            return Err(StoreError::Corrupt);
        };
        self.state = OwnerState::Ready(actual);
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::super::open_path;
    use super::*;
    use crate::lan::ExperimentalStoreChannel;
    use std::{
        path::PathBuf,
        sync::{
            atomic::{AtomicBool, Ordering},
            Mutex,
        },
        time::Duration,
    };
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Storage::FileSystem::{CreateDirectoryW, MoveFileExW},
    };

    const IDENTITY: [u8; 44] = [7; 44];

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let mut nonce = [0; 8];
            getrandom::getrandom(&mut nonce).unwrap();
            let base =
                std::env::temp_dir().join(format!("rdx-slots-{:016x}", u64::from_le_bytes(nonce)));
            std::fs::create_dir(&base).unwrap();
            let sid = super::super::current_sid().unwrap();
            let mut path = base.clone();
            for name in ["RDX", "development", "LAN"] {
                path.push(name);
                let (attributes, descriptor) = security_attributes(&sid).unwrap();
                assert_ne!(
                    unsafe { CreateDirectoryW(wide(path.as_os_str()).as_ptr(), &attributes) },
                    0
                );
                unsafe { LocalFree(descriptor) };
            }
            Self(base)
        }

        fn root(&self) -> PathBuf {
            self.0.join("RDX").join("development").join("LAN")
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn valid(
        _role: Role,
        _channel: ExperimentalStoreChannel,
        _key: &[u8; 44],
        revision: u64,
        bytes: &[u8],
    ) -> Result<()> {
        if bytes.first() == Some(&(revision as u8)) {
            Ok(())
        } else {
            Err(StoreError::Corrupt)
        }
    }

    fn synthetic_document(
        role: Role,
        channel: ExperimentalStoreChannel,
        key: &[u8; 44],
        revision: u64,
    ) -> Vec<u8> {
        let mut bytes = vec![revision as u8, role.code(), channel_code(channel)];
        bytes.extend_from_slice(key);
        bytes.push(0);
        bytes
    }

    fn bound(
        role: Role,
        channel: ExperimentalStoreChannel,
        key: &[u8; 44],
        revision: u64,
        bytes: &[u8],
    ) -> Result<()> {
        if bytes == synthetic_document(role, channel, key, revision) {
            Ok(())
        } else {
            Err(StoreError::Corrupt)
        }
    }

    static SLEEP_UNTIL: Mutex<Option<Instant>> = Mutex::new(None);
    static VALIDATOR_CALLED: AtomicBool = AtomicBool::new(false);

    fn sleeping_valid(
        role: Role,
        channel: ExperimentalStoreChannel,
        key: &[u8; 44],
        revision: u64,
        bytes: &[u8],
    ) -> Result<()> {
        VALIDATOR_CALLED.store(true, Ordering::SeqCst);
        let until = SLEEP_UNTIL.lock().unwrap().expect("test deadline set");
        std::thread::sleep(
            until.saturating_duration_since(Instant::now()) + Duration::from_millis(10),
        );
        valid(role, channel, key, revision, bytes)
    }

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(3)
    }

    fn pilot_binding(validate: Validator) -> Binding {
        Binding {
            role: Role::Inbound,
            channel: ExperimentalStoreChannel::Development,
            identity_key: IDENTITY,
            validate,
        }
    }

    #[test]
    fn schema_two_roles_bind_document_and_slot_revisions() {
        let fixture = Fixture::new();
        let directory = Arc::new(Directory::open(&fixture.root()).unwrap());
        let channel = ExperimentalStoreChannel::Development;
        let inbound = Inbound::empty(channel, &IDENTITY);
        let mut outbound = OutboundDocument {
            schema: 2,
            channel,
            public_key: IDENTITY.to_vec(),
            revision: 1,
            peers: Vec::new(),
            records: Vec::new(),
        };
        let inbound_bytes = serde_json::to_vec(&inbound).unwrap();
        let outbound_bytes = serde_json::to_vec(&outbound).unwrap();
        for (role, revision, bytes) in [
            (Role::Inbound, 0, &inbound_bytes),
            (Role::Outbound, 1, &outbound_bytes),
        ] {
            assert_eq!(
                validate_document(role, channel, &IDENTITY, revision, bytes),
                Ok(())
            );
            assert_eq!(
                validate_document(role, channel, &IDENTITY, revision + 1, bytes),
                Err(StoreError::Corrupt)
            );
            assert_eq!(
                validate_document(
                    role,
                    ExperimentalStoreChannel::Release,
                    &IDENTITY,
                    revision,
                    bytes
                ),
                Err(StoreError::Corrupt)
            );
            assert_eq!(
                validate_document(role, channel, &[8; 44], revision, bytes),
                Err(StoreError::Corrupt)
            );
            let other = if role == Role::Inbound {
                Role::Outbound
            } else {
                Role::Inbound
            };
            assert_eq!(
                validate_document(other, channel, &IDENTITY, revision, bytes),
                Err(StoreError::Corrupt)
            );
        }
        let inbound_binding = Binding {
            role: Role::Inbound,
            channel,
            identity_key: IDENTITY,
            validate: validate_document,
        };
        let outbound_binding = Binding {
            role: Role::Outbound,
            ..inbound_binding
        };
        let mut inbound_owner = RoleSlots::create(
            directory.clone(),
            inbound_binding,
            0,
            &inbound_bytes,
            deadline(),
        )
        .unwrap();
        let mut outbound_owner = RoleSlots::create(
            directory.clone(),
            outbound_binding,
            1,
            &outbound_bytes,
            deadline(),
        )
        .unwrap();
        let next_inbound = inbound.charged(1, [42; 16]).unwrap();
        inbound_owner
            .commit(&serde_json::to_vec(&next_inbound).unwrap(), deadline())
            .unwrap();
        outbound.revision = 2;
        outbound_owner
            .commit(&serde_json::to_vec(&outbound).unwrap(), deadline())
            .unwrap();
        drop((inbound_owner, outbound_owner));
        let mut inbound_owner =
            RoleSlots::open(directory.clone(), inbound_binding, deadline()).unwrap();
        let mut outbound_owner = RoleSlots::open(directory, outbound_binding, deadline()).unwrap();
        assert_eq!(inbound_owner.snapshot().unwrap().revision, 1);
        assert_eq!(outbound_owner.snapshot().unwrap().revision, 2);
    }

    #[test]
    fn writes_and_reopens_two_fixed_slots() {
        let fixture = Fixture::new();
        let directory = Arc::new(Directory::open(&fixture.root()).unwrap());
        let first_id;
        {
            let mut role = RoleSlots::create(
                directory.clone(),
                pilot_binding(valid),
                0,
                &[0, 1],
                deadline(),
            )
            .unwrap();
            first_id = role.file_id;
            role.commit(&[1, 2], deadline()).unwrap();
            assert_eq!(role.snapshot().unwrap().bytes, [1, 2]);
        }
        let mut reopened =
            RoleSlots::open(directory.clone(), pilot_binding(valid), deadline()).unwrap();
        assert_eq!(reopened.file_id, first_id);
        assert_eq!(reopened.snapshot().unwrap().revision, 1);
        assert_eq!(
            metadata(&reopened.file, false).unwrap().EndOfFile,
            FILE_SIZE as i64
        );
    }

    #[test]
    fn zero_completion_accepts_partial_inactive_body_but_nonzero_torn_completion_fails() {
        let fixture = Fixture::new();
        let directory = Arc::new(Directory::open(&fixture.root()).unwrap());
        let mut role =
            RoleSlots::create(directory.clone(), pilot_binding(valid), 0, &[0], deadline())
                .unwrap();
        drop(directory);
        write_at(&role.file, slot_start(1), b"partial").unwrap();
        role.file.sync_all().unwrap();
        assert_eq!(role.snapshot().unwrap().revision, 0);
        write_at(&role.file, footer_start(1), b"torn").unwrap();
        role.file.sync_all().unwrap();
        assert_eq!(role.snapshot(), Err(StoreError::Corrupt));
        write_at(&role.file, footer_start(1), &[0; BLOCK]).unwrap();
        role.file.sync_all().unwrap();
        assert_eq!(role.snapshot(), Err(StoreError::Rejected));
    }

    #[test]
    fn revoked_state_survives_later_incomplete_write() {
        let fixture = Fixture::new();
        let directory = Arc::new(Directory::open(&fixture.root()).unwrap());
        {
            let mut role = RoleSlots::create(
                directory.clone(),
                pilot_binding(valid),
                0,
                &[0, 1],
                deadline(),
            )
            .unwrap();
            role.commit(&[1, 0], deadline()).unwrap();
            write_at(&role.file, footer_start(0), &[0; BLOCK]).unwrap();
            role.file.sync_all().unwrap();
            write_at(&role.file, slot_start(0), b"unfinished").unwrap();
            role.file.sync_all().unwrap();
        }
        let mut reopened =
            RoleSlots::open(directory.clone(), pilot_binding(valid), deadline()).unwrap();
        assert_eq!(reopened.snapshot().unwrap().bytes, [1, 0]);
    }

    #[test]
    fn second_writer_cannot_open_role_file() {
        let fixture = Fixture::new();
        let directory = Arc::new(Directory::open(&fixture.root()).unwrap());
        let role = RoleSlots::create(directory.clone(), pilot_binding(valid), 0, &[0], deadline())
            .unwrap();
        let path = directory.child("inbound.role").unwrap();
        assert!(open_path(&path, false, true, OPEN_EXISTING, null()).is_err());
        let renamed = directory
            .child(".pending-00000000000000000000000000000001")
            .unwrap();
        assert_eq!(
            unsafe {
                MoveFileExW(
                    wide(path.as_os_str()).as_ptr(),
                    wide(renamed.as_os_str()).as_ptr(),
                    0,
                )
            },
            0
        );
        assert!(RoleSlots::open(
            directory.clone(),
            pilot_binding(valid),
            Instant::now() + Duration::from_millis(30)
        )
        .is_err());
        drop(role);
        assert!(RoleSlots::open(directory.clone(), pilot_binding(valid), deadline()).is_ok());
    }

    #[test]
    fn uncertain_reconciliation_accepts_only_exact_previous_or_intended() {
        let fixture = Fixture::new();
        let directory = Arc::new(Directory::open(&fixture.root()).unwrap());
        let mut role =
            RoleSlots::create(directory.clone(), pilot_binding(valid), 0, &[0], deadline())
                .unwrap();
        let previous = role.snapshot().unwrap();
        role.state = OwnerState::Uncertain {
            previous: previous.clone(),
            intended: vec![1, 2],
        };
        assert_eq!(role.reconcile(deadline()).unwrap(), Recovery::Previous);
        role.state = OwnerState::Uncertain {
            previous: previous.clone(),
            intended: vec![1, 2],
        };
        role.write_slot(1, 1, &previous.image_digest, &[1, 2])
            .unwrap();
        assert_eq!(role.reconcile(deadline()).unwrap(), Recovery::Intended);

        let committed = role.snapshot().unwrap();
        role.state = OwnerState::Uncertain {
            previous: committed.clone(),
            intended: vec![2, 3],
        };
        role.write_slot(0, 2, &committed.image_digest, &[2, 4])
            .unwrap();
        assert_eq!(role.reconcile(deadline()), Err(StoreError::Corrupt));
        assert!(matches!(role.state, OwnerState::Poisoned));
    }

    #[test]
    fn validator_binds_role_channel_and_exact_public_key() {
        let fixture = Fixture::new();
        let directory = Arc::new(Directory::open(&fixture.root()).unwrap());
        let channel = ExperimentalStoreChannel::Development;
        let mut other_key = IDENTITY;
        other_key[0] ^= 1;
        for wrong in [
            synthetic_document(Role::Outbound, channel, &IDENTITY, 0),
            synthetic_document(
                Role::Inbound,
                ExperimentalStoreChannel::Release,
                &IDENTITY,
                0,
            ),
            synthetic_document(Role::Inbound, channel, &other_key, 0),
        ] {
            assert_eq!(
                RoleSlots::create(
                    directory.clone(),
                    pilot_binding(bound),
                    0,
                    &wrong,
                    deadline()
                )
                .err(),
                Some(StoreError::Corrupt)
            );
        }
        let initial = synthetic_document(Role::Inbound, channel, &IDENTITY, 0);
        let mut owner = RoleSlots::create(
            directory.clone(),
            pilot_binding(bound),
            0,
            &initial,
            deadline(),
        )
        .unwrap();
        let wrong = synthetic_document(Role::Inbound, channel, &other_key, 1);
        assert_eq!(owner.commit(&wrong, deadline()), Err(StoreError::Corrupt));
        let intended = synthetic_document(Role::Inbound, channel, &IDENTITY, 1);
        owner.commit(&intended, deadline()).unwrap();
        assert_eq!(owner.snapshot().unwrap().bytes, intended);
    }

    #[test]
    fn create_and_open_reject_expired_deadlines_after_validation() {
        let fixture = Fixture::new();
        let directory = Arc::new(Directory::open(&fixture.root()).unwrap());
        let until = Instant::now() + Duration::from_millis(500);
        *SLEEP_UNTIL.lock().unwrap() = Some(until);
        VALIDATOR_CALLED.store(false, Ordering::SeqCst);
        assert_eq!(
            RoleSlots::create(
                directory.clone(),
                pilot_binding(sleeping_valid),
                0,
                &[0],
                until
            )
            .err(),
            Some(StoreError::Timeout)
        );
        assert!(VALIDATOR_CALLED.load(Ordering::SeqCst));

        let owner = RoleSlots::create(directory.clone(), pilot_binding(valid), 0, &[0], deadline())
            .unwrap();
        drop(owner);
        let until = Instant::now() + Duration::from_millis(500);
        *SLEEP_UNTIL.lock().unwrap() = Some(until);
        VALIDATOR_CALLED.store(false, Ordering::SeqCst);
        assert_eq!(
            RoleSlots::open(directory.clone(), pilot_binding(sleeping_valid), until).err(),
            Some(StoreError::Timeout)
        );
        assert!(VALIDATOR_CALLED.load(Ordering::SeqCst));
    }
}
