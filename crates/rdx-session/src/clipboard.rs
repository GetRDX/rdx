use crate::{
    mode::{Features, FEATURE_CLIPBOARD_IMAGES, FEATURE_CLIPBOARD_KEYS},
    Error,
};
use serde::{Deserialize, Serialize};

pub mod keys;

pub const MAX_TEXT_BYTES: usize = 256 * 1024;
pub const CHUNK_BYTES: usize = 4096;
pub const MAX_ENCODED_FRAME: usize = 6 * 1024;
pub const OPERATION_TIMEOUT_NS: u64 = 15_000_000_000;
/// The longest a host waits for its clipboard to change for one `RequestChanged`.
pub const MAX_CHANGE_WAIT_MS: u16 = 1_000;
/// Pictures, under `clipboard-images` only, have their own budget and deadline; text keeps
/// `MAX_TEXT_BYTES` and `OPERATION_TIMEOUT_NS`. Chunks stay `CHUNK_BYTES`, so every frame
/// stays within `MAX_ENCODED_FRAME`.
pub const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
pub const IMAGE_OPERATION_TIMEOUT_NS: u64 = 60_000_000_000;
const MAX_IMAGE_SIDE: u32 = 16_384;

/// What a session settled at admission for its clipboard, read from the host's answer and
/// from nothing else. An engine is made for exactly one of these.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settled {
    keys: bool,
    images: bool,
}

impl Settled {
    /// Text alone: a session that settled neither `clipboard-keys` nor `clipboard-images`.
    pub const TEXT: Self = Self {
        keys: false,
        images: false,
    };

    pub fn of(features: &Features) -> Self {
        Self {
            keys: features.contains(FEATURE_CLIPBOARD_KEYS),
            images: features.contains(FEATURE_CLIPBOARD_IMAGES),
        }
    }

    pub fn keys(self) -> bool {
        self.keys
    }

    pub fn images(self) -> bool {
        self.images
    }
}

/// PNG bytes checked at the boundary: the signature, an IHDR chunk first with each side in
/// 1 to 16384, whole chunks ending in IEND, and at most `MAX_IMAGE_BYTES`. The destination
/// still decodes the whole picture before it clears its clipboard. No `Debug`: it holds the
/// clipboard's contents.
pub struct Png(Vec<u8>);

impl Png {
    pub fn parse(bytes: Vec<u8>) -> Result<Self, Error> {
        png_size(&bytes, MAX_IMAGE_BYTES)?;
        Ok(Self(bytes))
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }
}

/// The width and height an IHDR chunk gives, for PNG bytes of at most `max_bytes` that pass the
/// check [`Png`] holds pictures to: the signature, an IHDR chunk first with each side in 1 to
/// 16384, whole chunks ending in IEND and nothing after it. A still holds its bytes to this with
/// a cap of its own (`crate::still`).
pub(crate) fn png_size(bytes: &[u8], max_bytes: usize) -> Result<(u32, u32), Error> {
    const SIGNATURE: [u8; 8] = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
    if bytes.len() > max_bytes || bytes.len() < SIGNATURE.len() + 12 + 13 + 12 {
        return Err(Error::InvalidProtocol);
    }
    if bytes[..SIGNATURE.len()] != SIGNATURE {
        return Err(Error::InvalidProtocol);
    }
    let mut offset = SIGNATURE.len();
    let mut size = None;
    let mut ended = false;
    while offset < bytes.len() {
        if ended || offset + 12 > bytes.len() {
            return Err(Error::InvalidProtocol);
        }
        let length = u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
        let name = &bytes[offset + 4..offset + 8];
        let Some(next) = 12usize
            .checked_add(length)
            .and_then(|chunk| offset.checked_add(chunk))
        else {
            return Err(Error::InvalidProtocol);
        };
        if next > bytes.len() {
            return Err(Error::InvalidProtocol);
        }
        if size.is_none() {
            if name != b"IHDR" || length != 13 {
                return Err(Error::InvalidProtocol);
            }
            let header = &bytes[offset + 8..offset + 21];
            let width = u32::from_be_bytes(header[..4].try_into().unwrap());
            let height = u32::from_be_bytes(header[4..8].try_into().unwrap());
            if !(1..=MAX_IMAGE_SIDE).contains(&width) || !(1..=MAX_IMAGE_SIDE).contains(&height) {
                return Err(Error::InvalidProtocol);
            }
            size = Some((width, height));
        }
        if name == b"IEND" {
            if length != 0 {
                return Err(Error::InvalidProtocol);
            }
            ended = true;
        }
        offset = next;
    }
    match size {
        Some(size) if ended => Ok(size),
        _ => Err(Error::InvalidProtocol),
    }
}

/// What moves. No `Debug`: it holds the clipboard's contents.
pub enum Content {
    Text(String),
    Png(Png),
}

/// What a source may read for an operation: a picture only where pictures were settled, and
/// only when the clipboard holds no text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Accepts {
    Text,
    TextOrPicture,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct OperationId(String);

impl OperationId {
    pub fn random() -> Result<Self, Error> {
        let mut bytes = [0; 16];
        getrandom::getrandom(&mut bytes).map_err(|_| Error::Io)?;
        Ok(Self(
            bytes.iter().map(|byte| format!("{byte:02x}")).collect(),
        ))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for OperationId {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.len() == 32
            && value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            Ok(Self(value))
        } else {
            Err("invalid clipboard operation identifier")
        }
    }
}

impl From<OperationId> for String {
    fn from(value: OperationId) -> Self {
        value.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Send,
    Receive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    NoText,
    Denied,
    SetupRequired,
    TooLarge,
    Expired,
    Cancelled,
    Failed,
    Unknown,
    Success,
    /// Under `clipboard-keys`: the host's clipboard did not change, and nothing moved.
    Unchanged,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ClipboardMessage {
    Available {
        version: u8,
        max_text_bytes: usize,
        chunk_bytes: usize,
    },
    Request {
        id: OperationId,
        direction: Direction,
    },
    Prepared {
        id: OperationId,
    },
    Begin {
        id: OperationId,
        total: usize,
    },
    Chunk {
        id: OperationId,
        offset: usize,
        #[serde(with = "chunk_encoding")]
        bytes: Vec<u8>,
    },
    Complete {
        id: OperationId,
    },
    Ready {
        id: OperationId,
    },
    Commit {
        id: OperationId,
    },
    Result {
        id: OperationId,
        status: Status,
        settled: bool,
    },
    Cancel {
        id: OperationId,
    },
    /// Viewer to host, under `clipboard-keys`: a receive that moves the host's clipboard only
    /// if it changed since this session last synced it, waiting up to `wait_ms` for it to
    /// change. Unchanged ends as `Result { status: Unchanged, settled: true }`.
    RequestChanged {
        id: OperationId,
        wait_ms: u16,
    },
    /// Either way, under `clipboard-images`: the transfer that follows is PNG of `total` bytes.
    BeginImage {
        id: OperationId,
        total: usize,
    },
}

impl ClipboardMessage {
    pub fn id(&self) -> Option<&OperationId> {
        match self {
            Self::Available { .. } => None,
            Self::Request { id, .. }
            | Self::RequestChanged { id, .. }
            | Self::Prepared { id }
            | Self::Begin { id, .. }
            | Self::BeginImage { id, .. }
            | Self::Chunk { id, .. }
            | Self::Complete { id }
            | Self::Ready { id }
            | Self::Commit { id }
            | Self::Result { id, .. }
            | Self::Cancel { id } => Some(id),
        }
    }

    pub fn validate(&self) -> Result<(), Error> {
        let valid = match self {
            Self::Available {
                version,
                max_text_bytes,
                chunk_bytes,
            } => *version == 1 && *max_text_bytes == MAX_TEXT_BYTES && *chunk_bytes == CHUNK_BYTES,
            Self::Begin { total, .. } => *total <= MAX_TEXT_BYTES,
            Self::BeginImage { total, .. } => (1..=MAX_IMAGE_BYTES).contains(total),
            Self::RequestChanged { wait_ms, .. } => *wait_ms <= MAX_CHANGE_WAIT_MS,
            // The engine holds each chunk to its own operation's declared total, which a
            // `Begin` keeps within `MAX_TEXT_BYTES`.
            Self::Chunk { offset, bytes, .. } => {
                !bytes.is_empty()
                    && bytes.len() <= CHUNK_BYTES
                    && offset
                        .checked_add(bytes.len())
                        .is_some_and(|end| end <= MAX_IMAGE_BYTES)
            }
            Self::Result {
                status, settled, ..
            } => *settled || *status == Status::Unknown,
            _ => true,
        };
        if valid {
            Ok(())
        } else {
            Err(Error::InvalidProtocol)
        }
    }
}

mod chunk_encoding {
    use super::CHUNK_BYTES;
    use base64::{engine::general_purpose::STANDARD, Engine};
    use serde::{de::Error, Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let encoded = String::deserialize(deserializer)?;
        if encoded.len() > CHUNK_BYTES.div_ceil(3) * 4 {
            return Err(D::Error::custom("clipboard chunk exceeds limit"));
        }
        let bytes = STANDARD
            .decode(&encoded)
            .map_err(|_| D::Error::custom("invalid clipboard chunk encoding"))?;
        if bytes.len() > CHUNK_BYTES || STANDARD.encode(&bytes) != encoded {
            return Err(D::Error::custom("invalid clipboard chunk encoding"));
        }
        Ok(bytes)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Viewer,
    Host,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartError {
    Busy,
    Disconnected,
    NotAvailable,
    WrongRole,
    Entropy,
    /// The operation needs a feature this session did not settle.
    NotSettled,
}

pub enum Effect {
    Send(ClipboardMessage),
    Read {
        id: OperationId,
        deadline_ns: u64,
        accepts: Accepts,
    },
    Write {
        id: OperationId,
        content: Content,
        deadline_ns: u64,
    },
    CancelLocal {
        id: OperationId,
    },
    Result {
        id: OperationId,
        status: Status,
    },
}

struct Operation {
    id: OperationId,
    deadline_ns: u64,
    /// A `RequestChanged`: only it may end `Unchanged`.
    is_changed: bool,
    stage: Stage,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Text,
    Picture,
}

enum Stage {
    AwaitPrepared {
        source: bool,
    },
    /// Host only: a `RequestChanged` waits for the host's clipboard to change.
    Watching {
        until_ns: u64,
    },
    Reading,
    CancellingRead,
    Transferring {
        bytes: Vec<u8>,
        offset: usize,
        began: bool,
        kind: Kind,
    },
    AwaitReady,
    AwaitResult,
    AwaitSettlement {
        until_ns: u64,
    },
    Receiving {
        declared: Option<(Kind, usize)>,
        bytes: Vec<u8>,
    },
    Ready {
        content: Content,
    },
    Applying,
    UncertainWrite,
}

/// Callers supply one local continuous monotonic clock and acknowledge every
/// native completion, including a cancelled worker after it has been reaped.
/// The engine owns no OS clipboard access and never exposes payloads in Debug.
pub struct ClipboardEngine {
    role: Role,
    settled: Settled,
    connected: bool,
    peer_available: bool,
    operation: Option<Operation>,
}

impl ClipboardEngine {
    pub fn new(role: Role, settled: Settled) -> Self {
        Self {
            role,
            settled,
            connected: false,
            peer_available: false,
            operation: None,
        }
    }

    pub fn settled(&self) -> Settled {
        self.settled
    }

    fn accepts(&self) -> Accepts {
        if self.settled.images {
            Accepts::TextOrPicture
        } else {
            Accepts::Text
        }
    }

    pub fn busy(&self) -> bool {
        self.operation.is_some()
    }

    pub fn available(&self) -> bool {
        self.connected && self.peer_available
    }

    pub fn set_connected(&mut self, connected: bool) -> Vec<Effect> {
        if !connected {
            return self.disconnected();
        }
        if self.connected {
            return Vec::new();
        }
        self.connected = true;
        if self
            .operation
            .as_ref()
            .is_some_and(|operation| matches!(operation.stage, Stage::AwaitSettlement { .. }))
        {
            self.operation = None;
        }
        if self.role == Role::Host && !self.peer_available {
            return Vec::new();
        }
        vec![Self::advertisement()]
    }

    fn advertisement() -> Effect {
        Effect::Send(ClipboardMessage::Available {
            version: 1,
            max_text_bytes: MAX_TEXT_BYTES,
            chunk_bytes: CHUNK_BYTES,
        })
    }

    pub fn start(
        &mut self,
        direction: Direction,
        now_ns: u64,
    ) -> Result<(OperationId, Vec<Effect>), StartError> {
        if self.role != Role::Viewer {
            return Err(StartError::WrongRole);
        }
        if !self.connected {
            return Err(StartError::Disconnected);
        }
        if !self.peer_available {
            return Err(StartError::NotAvailable);
        }
        if self.busy() {
            return Err(StartError::Busy);
        }
        let id = OperationId::random().map_err(|_| StartError::Entropy)?;
        self.operation = Some(Operation {
            id: id.clone(),
            deadline_ns: now_ns.saturating_add(OPERATION_TIMEOUT_NS),
            is_changed: false,
            stage: Stage::AwaitPrepared {
                source: direction == Direction::Send,
            },
        });
        Ok((
            id.clone(),
            vec![Effect::Send(ClipboardMessage::Request { id, direction })],
        ))
    }

    /// Viewer only, under `clipboard-keys`: a receive of the host's clipboard only if it
    /// changed since this session last synced it, waiting up to `wait_ms` (at most
    /// `MAX_CHANGE_WAIT_MS`) for it to change.
    pub fn start_changed(
        &mut self,
        wait_ms: u16,
        now_ns: u64,
    ) -> Result<(OperationId, Vec<Effect>), StartError> {
        if self.role != Role::Viewer {
            return Err(StartError::WrongRole);
        }
        if !self.settled.keys || wait_ms > MAX_CHANGE_WAIT_MS {
            return Err(StartError::NotSettled);
        }
        if !self.connected {
            return Err(StartError::Disconnected);
        }
        if !self.peer_available {
            return Err(StartError::NotAvailable);
        }
        if self.busy() {
            return Err(StartError::Busy);
        }
        let id = OperationId::random().map_err(|_| StartError::Entropy)?;
        self.operation = Some(Operation {
            id: id.clone(),
            deadline_ns: now_ns.saturating_add(OPERATION_TIMEOUT_NS),
            is_changed: true,
            stage: Stage::AwaitPrepared { source: false },
        });
        Ok((
            id.clone(),
            vec![Effect::Send(ClipboardMessage::RequestChanged {
                id,
                wait_ms,
            })],
        ))
    }

    /// Host only: a `RequestChanged` waits for [`Self::changed`].
    pub fn watching(&self) -> bool {
        self.operation
            .as_ref()
            .is_some_and(|operation| matches!(operation.stage, Stage::Watching { .. }))
    }

    /// Host only, while [`Self::watching`]: whether the host's clipboard changed since this
    /// session last read or wrote it. `None` is a host that cannot tell, which answers
    /// `Unchanged` and reads nothing.
    pub fn changed(&mut self, changed: Option<bool>, now_ns: u64) -> Vec<Effect> {
        let watched = self
            .operation
            .as_ref()
            .and_then(|operation| match operation.stage {
                Stage::Watching { until_ns } => Some((operation.id.clone(), until_ns)),
                _ => None,
            });
        let Some((id, until_ns)) = watched else {
            return self.tick(now_ns);
        };
        match changed {
            Some(true) => {
                let deadline_ns = now_ns.saturating_add(OPERATION_TIMEOUT_NS);
                let operation = self.operation.as_mut().expect("watching");
                operation.deadline_ns = deadline_ns;
                operation.stage = Stage::Reading;
                vec![Effect::Read {
                    id,
                    deadline_ns,
                    accepts: self.accepts(),
                }]
            }
            None => self.finish(Status::Unchanged, false),
            Some(false) if now_ns >= until_ns => self.finish(Status::Unchanged, false),
            Some(false) => Vec::new(),
        }
    }

    pub fn on_message(
        &mut self,
        message: ClipboardMessage,
        now_ns: u64,
    ) -> Result<Vec<Effect>, Error> {
        message.validate()?;
        let mut effects = self.tick(now_ns);
        if matches!(message, ClipboardMessage::Available { .. }) {
            if !self.peer_available && self.role == Role::Host && self.connected {
                effects.push(Self::advertisement());
            }
            self.peer_available = true;
            return Ok(effects);
        }
        if let ClipboardMessage::Request { id, direction } = message {
            if self.role != Role::Host {
                return Err(Error::InvalidProtocol);
            }
            if self.busy() || !self.available() {
                effects.push(Effect::Send(ClipboardMessage::Result {
                    id,
                    status: Status::Failed,
                    settled: true,
                }));
                return Ok(effects);
            }
            let deadline_ns = now_ns.saturating_add(OPERATION_TIMEOUT_NS);
            let stage = match direction {
                Direction::Send => Stage::Receiving {
                    declared: None,
                    bytes: Vec::new(),
                },
                Direction::Receive => Stage::Reading,
            };
            self.operation = Some(Operation {
                id: id.clone(),
                deadline_ns,
                is_changed: false,
                stage,
            });
            effects.push(Effect::Send(ClipboardMessage::Prepared { id: id.clone() }));
            if direction == Direction::Receive {
                effects.push(Effect::Read {
                    id,
                    deadline_ns,
                    accepts: self.accepts(),
                });
            }
            return Ok(effects);
        }
        if let ClipboardMessage::RequestChanged { id, wait_ms } = message {
            if self.role != Role::Host || !self.settled.keys {
                return Err(Error::InvalidProtocol);
            }
            if self.busy() || !self.available() {
                effects.push(Effect::Send(ClipboardMessage::Result {
                    id,
                    status: Status::Failed,
                    settled: true,
                }));
                return Ok(effects);
            }
            let until_ns = now_ns.saturating_add(u64::from(wait_ms) * 1_000_000);
            let deadline_ns = now_ns.saturating_add(OPERATION_TIMEOUT_NS);
            self.operation = Some(Operation {
                id: id.clone(),
                deadline_ns,
                is_changed: true,
                stage: Stage::Watching { until_ns },
            });
            effects.push(Effect::Send(ClipboardMessage::Prepared { id }));
            return Ok(effects);
        }
        if !self.may_carry(&message) {
            return Err(Error::InvalidProtocol);
        }
        let Some(operation) = self.operation.as_mut() else {
            return Ok(effects);
        };
        if message.id() != Some(&operation.id) {
            return Ok(effects);
        }
        let is_unchanged = matches!(
            message,
            ClipboardMessage::Result {
                status: Status::Unchanged,
                ..
            }
        );
        if is_unchanged && !operation.is_changed {
            return Err(Error::InvalidProtocol);
        }
        let id = operation.id.clone();
        if matches!(
            operation.stage,
            Stage::CancellingRead | Stage::UncertainWrite | Stage::AwaitSettlement { .. }
        ) && !matches!(
            message,
            ClipboardMessage::Result { .. } | ClipboardMessage::Cancel { .. }
        ) {
            return Ok(effects);
        }
        match message {
            ClipboardMessage::Prepared { .. } => {
                let Stage::AwaitPrepared { source } = operation.stage else {
                    return Err(Error::InvalidProtocol);
                };
                operation.stage = if source {
                    effects.push(Effect::Read {
                        id,
                        deadline_ns: operation.deadline_ns,
                        accepts: if self.settled.images {
                            Accepts::TextOrPicture
                        } else {
                            Accepts::Text
                        },
                    });
                    Stage::Reading
                } else {
                    Stage::Receiving {
                        declared: None,
                        bytes: Vec::new(),
                    }
                };
            }
            ClipboardMessage::Begin { total, .. } => {
                let Stage::Receiving { declared, .. } = &mut operation.stage else {
                    return Err(Error::InvalidProtocol);
                };
                if declared.is_some() {
                    return Err(Error::InvalidProtocol);
                }
                *declared = Some((Kind::Text, total));
            }
            ClipboardMessage::BeginImage { total, .. } => {
                if !matches!(operation.stage, Stage::Receiving { declared: None, .. }) {
                    return Err(Error::InvalidProtocol);
                }
                if let Stage::Receiving { declared, .. } = &mut operation.stage {
                    *declared = Some((Kind::Picture, total));
                }
                operation.deadline_ns = now_ns.saturating_add(IMAGE_OPERATION_TIMEOUT_NS);
            }
            ClipboardMessage::Chunk {
                offset,
                bytes: incoming,
                ..
            } => {
                let Stage::Receiving {
                    declared: Some((_, total)),
                    bytes,
                } = &mut operation.stage
                else {
                    return Err(Error::InvalidProtocol);
                };
                if offset != bytes.len() || incoming.len() > total.saturating_sub(bytes.len()) {
                    return Err(Error::InvalidProtocol);
                }
                bytes.extend(incoming);
            }
            ClipboardMessage::Complete { .. } => {
                let Stage::Receiving {
                    declared: Some((kind, total)),
                    bytes,
                } = &mut operation.stage
                else {
                    return Err(Error::InvalidProtocol);
                };
                if *total != bytes.len() {
                    return Err(Error::InvalidProtocol);
                }
                let bytes = std::mem::take(bytes);
                let content = match kind {
                    Kind::Text => {
                        Content::Text(String::from_utf8(bytes).map_err(|_| Error::InvalidProtocol)?)
                    }
                    Kind::Picture => {
                        Content::Png(Png::parse(bytes).map_err(|_| Error::InvalidProtocol)?)
                    }
                };
                operation.stage = Stage::Ready { content };
                effects.push(Effect::Send(ClipboardMessage::Ready { id }));
            }
            ClipboardMessage::Ready { .. } => {
                if !matches!(operation.stage, Stage::AwaitReady) {
                    return Err(Error::InvalidProtocol);
                }
                operation.stage = Stage::AwaitResult;
                effects.push(Effect::Send(ClipboardMessage::Commit { id }));
            }
            ClipboardMessage::Commit { .. } => {
                if !matches!(operation.stage, Stage::Ready { .. }) {
                    return Err(Error::InvalidProtocol);
                }
                let Stage::Ready { content } =
                    std::mem::replace(&mut operation.stage, Stage::Applying)
                else {
                    unreachable!()
                };
                effects.push(Effect::Write {
                    id,
                    content,
                    deadline_ns: operation.deadline_ns,
                });
            }
            ClipboardMessage::Result {
                status, settled, ..
            } => {
                if status == Status::Success
                    && !matches!(
                        operation.stage,
                        Stage::AwaitResult | Stage::AwaitSettlement { .. }
                    )
                {
                    return Err(Error::InvalidProtocol);
                }
                if matches!(operation.stage, Stage::Applying | Stage::UncertainWrite) {
                    effects.extend(self.finish(Status::Cancelled, false));
                    return Ok(effects);
                }
                let reported = matches!(
                    operation.stage,
                    Stage::AwaitSettlement { .. } | Stage::CancellingRead
                );
                let reading = matches!(operation.stage, Stage::Reading | Stage::CancellingRead);
                if reading {
                    operation.stage = Stage::CancellingRead;
                    effects.push(Effect::CancelLocal { id: id.clone() });
                } else if settled {
                    self.operation = None;
                } else {
                    operation.stage = Stage::AwaitSettlement {
                        until_ns: now_ns.saturating_add(OPERATION_TIMEOUT_NS),
                    };
                }
                if !reported {
                    effects.push(Effect::Result { id, status });
                }
            }
            ClipboardMessage::Cancel { .. } => {
                effects.extend(self.finish(Status::Cancelled, false))
            }
            ClipboardMessage::Request { .. }
            | ClipboardMessage::RequestChanged { .. }
            | ClipboardMessage::Available { .. } => unreachable!(),
        }
        Ok(effects)
    }

    /// Whether this session settled what `message` needs, whatever operation it names: only
    /// a viewer under `clipboard-keys` hears Unchanged, and a picture needs `clipboard-images`.
    fn may_carry(&self, message: &ClipboardMessage) -> bool {
        match message {
            ClipboardMessage::Result {
                status: Status::Unchanged,
                ..
            } => self.settled.keys && self.role == Role::Viewer,
            ClipboardMessage::BeginImage { .. } => self.settled.images,
            _ => true,
        }
    }

    pub fn read_completed(
        &mut self,
        id: &OperationId,
        result: Result<Option<String>, Status>,
        now_ns: u64,
    ) -> Vec<Effect> {
        let mut effects = self.tick(now_ns);
        let Some(operation) = self
            .operation
            .as_mut()
            .filter(|operation| &operation.id == id)
        else {
            return effects;
        };
        match operation.stage {
            Stage::CancellingRead => {
                self.operation = None;
                return effects;
            }
            Stage::Reading => {}
            _ => return effects,
        }
        operation.stage = Stage::AwaitReady;
        let text = match result {
            Ok(Some(text)) if text.len() <= MAX_TEXT_BYTES => text,
            Ok(Some(_)) => {
                effects.extend(self.finish(Status::TooLarge, false));
                return effects;
            }
            Ok(None) => {
                effects.extend(self.finish(Status::NoText, false));
                return effects;
            }
            Err(status) => {
                effects.extend(self.finish(
                    if status == Status::Success {
                        Status::Failed
                    } else {
                        status
                    },
                    false,
                ));
                return effects;
            }
        };
        operation.stage = Stage::Transferring {
            bytes: text.into_bytes(),
            offset: 0,
            began: false,
            kind: Kind::Text,
        };
        effects
    }

    /// A picture the source read, under `clipboard-images`. A failed parse sends nothing
    /// and writes nothing.
    pub fn read_picture(&mut self, id: &OperationId, bytes: Vec<u8>, now_ns: u64) -> Vec<Effect> {
        let mut effects = self.tick(now_ns);
        let Some(operation) = self
            .operation
            .as_mut()
            .filter(|operation| &operation.id == id)
        else {
            return effects;
        };
        match operation.stage {
            Stage::CancellingRead => {
                self.operation = None;
                return effects;
            }
            Stage::Reading => {}
            _ => return effects,
        }
        // Off `Reading` before a refusal, so the refusal does not cancel a read that
        // already returned.
        operation.stage = Stage::AwaitReady;
        let png = match Png::parse(bytes) {
            Ok(png) => png,
            Err(_) => {
                effects.extend(self.finish(Status::Failed, false));
                return effects;
            }
        };
        let operation = self.operation.as_mut().expect("the read is this operation");
        operation.deadline_ns = now_ns.saturating_add(IMAGE_OPERATION_TIMEOUT_NS);
        operation.stage = Stage::Transferring {
            bytes: png.into_bytes(),
            offset: 0,
            began: false,
            kind: Kind::Picture,
        };
        effects
    }

    /// The caller retains a returned frame until the one-slot transport accepts
    /// it, and must discard that frame on any terminal result or cancellation.
    pub fn next_transfer_message(&mut self) -> Option<ClipboardMessage> {
        let operation = self.operation.as_mut()?;
        let Stage::Transferring {
            bytes,
            offset,
            began,
            kind,
        } = &mut operation.stage
        else {
            return None;
        };
        let id = operation.id.clone();
        let kind = *kind;
        if !*began {
            *began = true;
            let total = bytes.len();
            return Some(match kind {
                Kind::Text => ClipboardMessage::Begin { id, total },
                Kind::Picture => ClipboardMessage::BeginImage { id, total },
            });
        }
        if *offset < bytes.len() {
            let start = *offset;
            *offset = (*offset + CHUNK_BYTES).min(bytes.len());
            return Some(ClipboardMessage::Chunk {
                id,
                offset: start,
                bytes: bytes[start..*offset].to_vec(),
            });
        }
        operation.stage = Stage::AwaitReady;
        Some(ClipboardMessage::Complete { id })
    }

    pub fn write_completed(
        &mut self,
        id: &OperationId,
        status: Status,
        now_ns: u64,
    ) -> Vec<Effect> {
        self.write_settlement(id, status, status != Status::Unknown, now_ns)
    }

    pub fn write_quiesced_unknown(&mut self, id: &OperationId, now_ns: u64) -> Vec<Effect> {
        self.write_settlement(id, Status::Unknown, true, now_ns)
    }

    fn write_settlement(
        &mut self,
        id: &OperationId,
        status: Status,
        settled: bool,
        now_ns: u64,
    ) -> Vec<Effect> {
        let mut effects = self.tick(now_ns);
        let Some(operation) = self
            .operation
            .as_ref()
            .filter(|operation| &operation.id == id)
        else {
            return effects;
        };
        if !matches!(operation.stage, Stage::Applying | Stage::UncertainWrite) {
            return effects;
        }
        let reported = matches!(operation.stage, Stage::UncertainWrite);
        let result_status = if reported { Status::Unknown } else { status };
        if settled {
            self.operation = None;
        } else if let Some(operation) = self.operation.as_mut() {
            operation.stage = Stage::UncertainWrite;
        }
        if self.connected {
            effects.push(Effect::Send(ClipboardMessage::Result {
                id: id.clone(),
                status: result_status,
                settled,
            }));
        }
        if !reported {
            effects.push(Effect::Result {
                id: id.clone(),
                status: result_status,
            });
        }
        effects
    }

    pub fn tick(&mut self, now_ns: u64) -> Vec<Effect> {
        if let Some(until_ns) =
            self.operation
                .as_ref()
                .and_then(|operation| match operation.stage {
                    Stage::Watching { until_ns } => Some(until_ns),
                    _ => None,
                })
        {
            return if now_ns >= until_ns {
                self.finish(Status::Unchanged, false)
            } else {
                Vec::new()
            };
        }
        if self.operation.as_ref().is_some_and(|operation| {
            matches!(
                operation.stage,
                Stage::AwaitSettlement { until_ns } if now_ns >= until_ns
            )
        }) {
            self.operation = None;
            return Vec::new();
        }
        if self.operation.as_ref().is_some_and(|operation| {
            now_ns >= operation.deadline_ns
                && !matches!(
                    operation.stage,
                    Stage::UncertainWrite | Stage::AwaitSettlement { .. } | Stage::CancellingRead
                )
        }) {
            self.finish(Status::Expired, true)
        } else {
            Vec::new()
        }
    }

    pub fn cancel(&mut self) -> Vec<Effect> {
        if self
            .operation
            .as_ref()
            .is_some_and(|operation| matches!(operation.stage, Stage::AwaitSettlement { .. }))
        {
            self.operation = None;
            return Vec::new();
        }
        self.finish(Status::Cancelled, true)
    }

    pub fn disconnected(&mut self) -> Vec<Effect> {
        self.connected = false;
        self.peer_available = false;
        if self
            .operation
            .as_ref()
            .is_some_and(|operation| matches!(operation.stage, Stage::AwaitSettlement { .. }))
        {
            self.operation = None;
            return Vec::new();
        }
        self.finish(Status::Cancelled, false)
    }

    fn finish(&mut self, status: Status, notify_cancel: bool) -> Vec<Effect> {
        let Some(operation) = self.operation.as_mut() else {
            return Vec::new();
        };
        if matches!(
            operation.stage,
            Stage::UncertainWrite | Stage::AwaitSettlement { .. } | Stage::CancellingRead
        ) {
            return Vec::new();
        }
        let id = operation.id.clone();
        let status = if status == Status::Unchanged && !operation.is_changed {
            Status::Failed
        } else {
            status
        };
        let source = matches!(
            operation.stage,
            Stage::AwaitPrepared { source: true }
                | Stage::Reading
                | Stage::Transferring { .. }
                | Stage::AwaitReady
                | Stage::AwaitResult
        );
        let mut effects = Vec::new();
        let (status, settled) = match operation.stage {
            Stage::Applying => {
                operation.stage = Stage::UncertainWrite;
                effects.push(Effect::CancelLocal { id: id.clone() });
                (Status::Unknown, false)
            }
            Stage::AwaitResult => {
                if self.connected {
                    operation.stage = Stage::AwaitSettlement {
                        until_ns: operation.deadline_ns.saturating_add(OPERATION_TIMEOUT_NS),
                    };
                    (Status::Unknown, false)
                } else {
                    self.operation = None;
                    (Status::Unknown, true)
                }
            }
            Stage::Reading => {
                operation.stage = Stage::CancellingRead;
                effects.push(Effect::CancelLocal { id: id.clone() });
                (status, true)
            }
            _ => {
                self.operation = None;
                (status, true)
            }
        };
        if self.connected {
            let message = if notify_cancel && source {
                ClipboardMessage::Cancel { id: id.clone() }
            } else {
                ClipboardMessage::Result {
                    id: id.clone(),
                    status,
                    settled,
                }
            };
            effects.push(Effect::Send(message));
        }
        effects.push(Effect::Result { id, status });
        effects
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn only_message(effects: Vec<Effect>) -> ClipboardMessage {
        effects
            .into_iter()
            .find_map(|effect| match effect {
                Effect::Send(message) => Some(message),
                _ => None,
            })
            .expect("one wire effect")
    }

    fn statuses(effects: &[Effect]) -> Vec<Status> {
        effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::Result { status, .. } => Some(*status),
                _ => None,
            })
            .collect()
    }

    fn pair() -> (ClipboardEngine, ClipboardEngine) {
        let mut viewer = ClipboardEngine::new(Role::Viewer, Settled::TEXT);
        let mut host = ClipboardEngine::new(Role::Host, Settled::TEXT);
        let viewer_message = only_message(viewer.set_connected(true));
        assert!(host.set_connected(true).is_empty());
        let host_message = only_message(host.on_message(viewer_message, 0).unwrap());
        viewer.on_message(host_message, 0).unwrap();
        assert!(viewer.available() && host.available());
        (viewer, host)
    }

    fn prepare(direction: Direction) -> (ClipboardEngine, ClipboardEngine, OperationId) {
        let (mut viewer, mut host) = pair();
        let (id, effects) = viewer.start(direction, 100).unwrap();
        let host_effects = host.on_message(only_message(effects), 200).unwrap();
        if direction == Direction::Receive {
            assert!(host_effects.iter().any(|effect| matches!(effect,
                Effect::Read { deadline_ns, .. } if *deadline_ns == 200 + OPERATION_TIMEOUT_NS)));
        }
        let viewer_effects = viewer.on_message(only_message(host_effects), 300).unwrap();
        if direction == Direction::Send {
            assert!(viewer_effects.iter().any(|effect| matches!(effect,
                Effect::Read { deadline_ns, .. } if *deadline_ns == 100 + OPERATION_TIMEOUT_NS)));
        }
        (viewer, host, id)
    }

    fn transfer(
        source: &mut ClipboardEngine,
        destination: &mut ClipboardEngine,
        id: &OperationId,
        text: &str,
    ) -> Vec<Effect> {
        assert!(source
            .read_completed(id, Ok(Some(text.into())), 400)
            .is_empty());
        let mut ready = None;
        let mut chunk_count = 0;
        while let Some(message) = source.next_transfer_message() {
            if let ClipboardMessage::Chunk { bytes, .. } = &message {
                assert!(bytes.len() <= CHUNK_BYTES);
                chunk_count += 1;
            }
            let effects = destination.on_message(message, 500).unwrap();
            if !effects.is_empty() {
                ready = Some(only_message(effects));
            }
        }
        assert_eq!(chunk_count, text.len().div_ceil(CHUNK_BYTES));
        let commit = only_message(source.on_message(ready.unwrap(), 600).unwrap());
        destination.on_message(commit, 700).unwrap()
    }

    #[test]
    fn capability_exchange_is_required_and_invalid_limits_fail_closed() {
        let mut viewer = ClipboardEngine::new(Role::Viewer, Settled::TEXT);
        assert!(matches!(
            viewer.start(Direction::Send, 0),
            Err(StartError::Disconnected)
        ));
        viewer.set_connected(true);
        assert!(matches!(
            viewer.start(Direction::Send, 0),
            Err(StartError::NotAvailable)
        ));
        assert!(viewer
            .on_message(
                ClipboardMessage::Available {
                    version: 1,
                    max_text_bytes: MAX_TEXT_BYTES + 1,
                    chunk_bytes: CHUNK_BYTES,
                },
                0
            )
            .is_err());
        assert!(!viewer.available());
        let (mut viewer, _) = pair();
        assert!(viewer.set_connected(true).is_empty());
        viewer.disconnected();
        assert!(!viewer.available());
    }

    #[test]
    fn host_does_not_advertise_to_a_viewer_without_clipboard_support() {
        let mut host = ClipboardEngine::new(Role::Host, Settled::TEXT);
        assert!(host.set_connected(true).is_empty());
        assert!(host.set_connected(true).is_empty());
        assert!(host.tick(OPERATION_TIMEOUT_NS).is_empty());
        assert!(!host.available());
        assert!(!host.busy());
        assert!(host.set_connected(false).is_empty());
    }

    #[test]
    fn early_viewer_advertisement_waits_for_media_and_duplicates_do_not_echo() {
        let mut viewer = ClipboardEngine::new(Role::Viewer, Settled::TEXT);
        let mut host = ClipboardEngine::new(Role::Host, Settled::TEXT);
        let advertisement = only_message(viewer.set_connected(true));
        assert!(host
            .on_message(advertisement.clone(), 0)
            .unwrap()
            .is_empty());
        assert!(host
            .on_message(advertisement.clone(), 1)
            .unwrap()
            .is_empty());
        assert!(!host.available());
        let response = only_message(host.set_connected(true));
        assert!(host.available());
        assert!(host.on_message(advertisement, 2).unwrap().is_empty());
        assert!(viewer.on_message(response.clone(), 3).unwrap().is_empty());
        assert!(viewer.on_message(response, 4).unwrap().is_empty());
        assert!(viewer.available());
    }

    #[test]
    fn both_directions_preserve_empty_unicode_and_maximum_text() {
        for direction in [Direction::Send, Direction::Receive] {
            for text in [
                String::new(),
                "Clipboard fixture 🦀\n日本語".into(),
                "🦀".repeat(MAX_TEXT_BYTES / 4),
            ] {
                let (mut viewer, mut host, id) = prepare(direction);
                let (source, destination, expected_deadline) = match direction {
                    Direction::Send => (&mut viewer, &mut host, 200 + OPERATION_TIMEOUT_NS),
                    Direction::Receive => (&mut host, &mut viewer, 100 + OPERATION_TIMEOUT_NS),
                };
                let effects = transfer(source, destination, &id, &text);
                assert!(effects.iter().any(|effect| matches!(effect,
                    Effect::Write { content: Content::Text(written), deadline_ns, .. }
                    if written == &text && *deadline_ns == expected_deadline)));
                assert!(source.busy() && destination.busy());
                let effects = destination.write_completed(&id, Status::Success, 800);
                assert_eq!(statuses(&effects), vec![Status::Success]);
                let source_effects = source.on_message(only_message(effects), 900).unwrap();
                assert_eq!(statuses(&source_effects), vec![Status::Success]);
                assert!(!source.busy() && !destination.busy());
            }
        }
    }

    #[test]
    fn absent_text_and_read_failures_never_commit() {
        for result in [
            Ok(None),
            Err(Status::Denied),
            Err(Status::SetupRequired),
            Ok(Some("x".repeat(MAX_TEXT_BYTES + 1))),
        ] {
            let expected = match &result {
                Ok(None) => Status::NoText,
                Ok(Some(_)) => Status::TooLarge,
                Err(status) => *status,
            };
            let (mut viewer, mut host, id) = prepare(Direction::Send);
            let effects = viewer.read_completed(&id, result, 400);
            assert_eq!(statuses(&effects), vec![expected]);
            assert!(!effects
                .iter()
                .any(|effect| matches!(effect, Effect::CancelLocal { .. })));
            let received = host.on_message(only_message(effects), 500).unwrap();
            assert_eq!(statuses(&received), vec![expected]);
            assert!(!viewer.busy() && !host.busy());
            assert!(viewer.next_transfer_message().is_none());
        }
    }

    #[test]
    fn expired_read_is_cancelled_and_late_completion_cannot_restart_transfer() {
        let (mut viewer, _, id) = prepare(Direction::Send);
        let effects = viewer.tick(100 + OPERATION_TIMEOUT_NS);
        assert_eq!(statuses(&effects), vec![Status::Expired]);
        assert!(effects
            .iter()
            .any(|effect| matches!(effect, Effect::CancelLocal { .. })));
        assert!(viewer.busy());
        assert!(viewer
            .read_completed(
                &id,
                Ok(Some("late fixture".into())),
                200 + OPERATION_TIMEOUT_NS
            )
            .is_empty());
        assert!(!viewer.busy());
        assert!(viewer.next_transfer_message().is_none());
    }

    #[test]
    fn deadline_does_not_restart_when_chunks_or_commit_arrive() {
        let (mut viewer, mut host, id) = prepare(Direction::Send);
        let writes = transfer(&mut viewer, &mut host, &id, "fixture");
        assert!(
            matches!(&writes[0], Effect::Write { deadline_ns, .. } if *deadline_ns == 200 + OPERATION_TIMEOUT_NS)
        );
        let effects = host.tick(200 + OPERATION_TIMEOUT_NS);
        assert_eq!(statuses(&effects), vec![Status::Unknown]);
        assert!(host.busy());
        let received = viewer.on_message(only_message(effects), 1000).unwrap();
        assert_eq!(statuses(&received), vec![Status::Unknown]);
        assert!(viewer.busy());
        let settled = host.write_completed(&id, Status::Success, 201 + OPERATION_TIMEOUT_NS);
        assert!(statuses(&settled).is_empty());
        assert!(viewer
            .on_message(only_message(settled), 1001)
            .unwrap()
            .is_empty());
        assert!(!viewer.busy() && !host.busy());
    }

    #[test]
    fn proven_quiescence_settles_unknown_without_rewriting_the_reported_result() {
        let (mut viewer, mut host, id) = prepare(Direction::Send);
        transfer(&mut viewer, &mut host, &id, "fixture");
        let effects = host.tick(200 + OPERATION_TIMEOUT_NS);
        viewer.on_message(only_message(effects), 1000).unwrap();
        let settled = host.write_quiesced_unknown(&id, 201 + OPERATION_TIMEOUT_NS);
        assert!(statuses(&settled).is_empty());
        let message = only_message(settled);
        assert!(matches!(
            message,
            ClipboardMessage::Result {
                status: Status::Unknown,
                settled: true,
                ..
            }
        ));
        assert!(viewer.on_message(message, 1001).unwrap().is_empty());
        assert!(!viewer.busy() && !host.busy());
    }

    #[test]
    fn killed_or_uncertain_write_poison_is_retained_after_reaping() {
        let (mut viewer, mut host, id) = prepare(Direction::Send);
        transfer(&mut viewer, &mut host, &id, "fixture");
        let effects = host.write_completed(&id, Status::Unknown, 800);
        assert_eq!(statuses(&effects), vec![Status::Unknown]);
        let received = viewer.on_message(only_message(effects), 900).unwrap();
        assert_eq!(statuses(&received), vec![Status::Unknown]);
        assert!(viewer.busy() && host.busy());
        assert!(matches!(
            viewer.start(Direction::Receive, 1000),
            Err(StartError::Busy)
        ));
        assert!(host.tick(u64::MAX).is_empty());
        assert!(host.disconnected().is_empty());
        assert!(host.busy());
    }

    #[test]
    fn lost_final_ack_never_produces_success_or_automatic_retry() {
        let (mut viewer, mut host, id) = prepare(Direction::Send);
        transfer(&mut viewer, &mut host, &id, "fixture");
        host.write_completed(&id, Status::Success, 800);
        let effects = viewer.tick(100 + OPERATION_TIMEOUT_NS);
        assert_eq!(statuses(&effects), vec![Status::Unknown]);
        assert!(viewer.busy());
        assert!(viewer.next_transfer_message().is_none());
        assert!(viewer.tick(u64::MAX).is_empty());
    }

    #[test]
    fn malformed_offsets_lengths_utf8_and_repeated_prepare_are_rejected() {
        for case in 0..4 {
            let (_, mut host, id) = prepare(Direction::Send);
            host.on_message(
                ClipboardMessage::Begin {
                    id: id.clone(),
                    total: 1,
                },
                400,
            )
            .unwrap();
            let message = match case {
                0 => ClipboardMessage::Chunk {
                    id,
                    offset: 1,
                    bytes: vec![b'x'],
                },
                1 => ClipboardMessage::Complete { id },
                2 => ClipboardMessage::Begin { id, total: 1 },
                _ => {
                    host.on_message(
                        ClipboardMessage::Chunk {
                            id: id.clone(),
                            offset: 0,
                            bytes: vec![255],
                        },
                        450,
                    )
                    .unwrap();
                    ClipboardMessage::Complete { id }
                }
            };
            assert!(host.on_message(message, 500).is_err());
        }
    }

    #[test]
    fn wire_chunk_encoding_is_canonical_and_bounds_decoded_allocation() {
        let id = OperationId::try_from("a".repeat(32)).unwrap();
        let encoded = serde_json::to_string(&ClipboardMessage::Chunk {
            id,
            offset: 0,
            bytes: vec![255; CHUNK_BYTES],
        })
        .unwrap();
        assert!(encoded.len() < 5700);
        assert!(serde_json::from_str::<ClipboardMessage>(&encoded).is_ok());
        for bytes in ["Zg", "Zh==", "Zg==\n", "===="] {
            let malformed =
                serde_json::json!({"kind":"chunk","id":"a".repeat(32),"offset":0,"bytes":bytes});
            assert!(serde_json::from_value::<ClipboardMessage>(malformed).is_err());
        }
        assert!(OperationId::try_from("A".repeat(32)).is_err());
        assert!(OperationId::try_from("a".repeat(31)).is_err());
    }

    #[test]
    fn destination_expiry_before_commit_never_emits_write() {
        let (mut viewer, mut host, id) = prepare(Direction::Send);
        viewer.read_completed(&id, Ok(Some("fixture".into())), 400);
        let mut ready = None;
        while let Some(message) = viewer.next_transfer_message() {
            let effects = host.on_message(message, 500).unwrap();
            if !effects.is_empty() {
                ready = Some(only_message(effects));
            }
        }
        let commit = only_message(viewer.on_message(ready.unwrap(), 600).unwrap());
        let effects = host.on_message(commit, 200 + OPERATION_TIMEOUT_NS).unwrap();
        assert_eq!(statuses(&effects), vec![Status::Expired]);
        assert!(!effects
            .iter()
            .any(|effect| matches!(effect, Effect::Write { .. })));
        assert!(!host.busy());
        let received = viewer.on_message(only_message(effects), 700).unwrap();
        assert_eq!(statuses(&received), vec![Status::Expired]);
        assert!(!viewer.busy());
    }

    fn pair_with(settled: Settled) -> (ClipboardEngine, ClipboardEngine) {
        let mut viewer = ClipboardEngine::new(Role::Viewer, settled);
        let mut host = ClipboardEngine::new(Role::Host, settled);
        let viewer_message = only_message(viewer.set_connected(true));
        assert!(host.set_connected(true).is_empty());
        let host_message = only_message(host.on_message(viewer_message, 0).unwrap());
        viewer.on_message(host_message, 0).unwrap();
        (viewer, host)
    }

    fn minimal_png() -> Vec<u8> {
        let mut bytes = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&1u32.to_be_bytes());
        bytes.extend_from_slice(&1u32.to_be_bytes());
        bytes.extend_from_slice(&[8, 0, 0, 0, 0]);
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes.extend_from_slice(b"IEND");
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes
    }

    /// A host never starts a clipboard transfer. `start` already refuses it; `start_changed`
    /// is the same refusal.
    #[test]
    fn the_host_never_starts_a_clipboard_transfer() {
        let mut host = ClipboardEngine::new(Role::Host, Settled::TEXT);
        host.set_connected(true);
        assert!(matches!(
            host.start(Direction::Receive, 0),
            Err(StartError::WrongRole)
        ));
        assert!(matches!(
            host.start_changed(0, 0),
            Err(StartError::WrongRole)
        ));
    }

    /// An unchanged mark, and a host that cannot tell, answer Unchanged and do not read.
    /// A mark that changed reads once, and the text arrives.
    #[test]
    fn an_unchanged_mark_does_not_read_and_a_changed_mark_does() {
        let settled = Settled {
            keys: true,
            images: false,
        };
        let (mut viewer, mut host) = pair_with(settled);
        let (_id, effects) = viewer.start_changed(MAX_CHANGE_WAIT_MS, 100).unwrap();
        let host_effects = host.on_message(only_message(effects), 200).unwrap();
        assert!(!host_effects
            .iter()
            .any(|effect| matches!(effect, Effect::Read { .. })));
        assert!(host.changed(Some(false), 300).is_empty());
        let unchanged = host.changed(None, 400);
        assert!(!unchanged
            .iter()
            .any(|effect| matches!(effect, Effect::Read { .. })));
        assert_eq!(statuses(&unchanged), vec![Status::Unchanged]);
        assert!(!host.busy());

        let (mut viewer, mut host) = pair_with(settled);
        let (id, effects) = viewer.start_changed(MAX_CHANGE_WAIT_MS, 100).unwrap();
        let prepared = host.on_message(only_message(effects), 200).unwrap();
        viewer.on_message(only_message(prepared), 250).unwrap();
        let read = host.changed(Some(true), 300);
        assert!(read
            .iter()
            .any(|effect| matches!(effect, Effect::Read { .. })));
        let wrote = transfer(&mut host, &mut viewer, &id, "moved fixture");
        assert!(wrote.iter().any(|effect| matches!(
            effect,
            Effect::Write { content: Content::Text(text), .. } if text == "moved fixture"
        )));
    }

    /// Unchanged answers only a `RequestChanged`, and only where `clipboard-keys` was
    /// settled; a picture's `BeginImage` only where `clipboard-images` was. Anywhere else
    /// either is a protocol error, whatever operation it names.
    #[test]
    fn unchanged_and_begin_image_outside_their_settled_features_are_protocol_errors() {
        let keys = Settled {
            keys: true,
            images: false,
        };
        let unchanged = |id: &OperationId| ClipboardMessage::Result {
            id: id.clone(),
            status: Status::Unchanged,
            settled: true,
        };
        let (mut viewer, mut host) = pair_with(keys);
        let (id, effects) = viewer.start(Direction::Send, 100).unwrap();
        host.on_message(only_message(effects), 200).unwrap();
        assert!(
            viewer.on_message(unchanged(&id), 300).is_err(),
            "a send is not answered unchanged"
        );

        let (mut viewer, _host) = pair_with(Settled::TEXT);
        let (id, _effects) = viewer.start(Direction::Receive, 100).unwrap();
        assert!(viewer.on_message(unchanged(&id), 200).is_err());
        let other = OperationId::random().unwrap();
        assert!(
            viewer.on_message(unchanged(&other), 200).is_err(),
            "without clipboard-keys no operation is answered unchanged"
        );

        let (mut viewer, mut host) = pair_with(keys);
        let (id, effects) = viewer.start_changed(MAX_CHANGE_WAIT_MS, 100).unwrap();
        host.on_message(only_message(effects), 200).unwrap();
        let answered = viewer.on_message(unchanged(&id), 300).unwrap();
        assert_eq!(statuses(&answered), vec![Status::Unchanged]);

        let (_viewer, mut host) = pair_with(Settled::TEXT);
        let begin = ClipboardMessage::BeginImage {
            id: OperationId::random().unwrap(),
            total: 64,
        };
        assert!(
            host.on_message(begin, 300).is_err(),
            "a picture without clipboard-images, for no operation"
        );
    }

    /// A picture that does not parse is not written. A minimal PNG moves only after
    /// `clipboard-images` was settled; otherwise `BeginImage` is a protocol error.
    #[test]
    fn a_bad_png_is_not_a_write_and_a_png_moves_only_when_images_were_settled() {
        assert!(Png::parse(vec![0; 32]).is_err());
        let png = minimal_png();
        let parsed = Png::parse(png.clone()).expect("a minimal png");
        assert_eq!(parsed.as_bytes(), png.as_slice());

        let (mut viewer, mut host) = pair_with(Settled::TEXT);
        let (id, effects) = viewer.start(Direction::Send, 100).unwrap();
        host.on_message(only_message(effects), 200).unwrap();
        assert!(host
            .on_message(
                ClipboardMessage::BeginImage {
                    id,
                    total: png.len(),
                },
                300,
            )
            .is_err());

        let settled = Settled {
            keys: false,
            images: true,
        };
        let (mut viewer, mut host) = pair_with(settled);
        let (id, effects) = viewer.start(Direction::Send, 100).unwrap();
        let prepared = host.on_message(only_message(effects), 200).unwrap();
        viewer.on_message(only_message(prepared), 300).unwrap();
        assert!(viewer.read_picture(&id, png.clone(), 400).is_empty());
        let mut ready = None;
        while let Some(message) = viewer.next_transfer_message() {
            let effects = host.on_message(message, 500).unwrap();
            if !effects.is_empty() {
                ready = Some(only_message(effects));
            }
        }
        let commit = only_message(viewer.on_message(ready.unwrap(), 600).unwrap());
        let wrote = host.on_message(commit, 700).unwrap();
        assert!(wrote.iter().any(|effect| matches!(
            effect,
            Effect::Write { content: Content::Png(written), .. } if written.as_bytes() == png
        )));

        let (mut viewer, mut host) = pair_with(settled);
        let (id, effects) = viewer.start(Direction::Send, 100).unwrap();
        let prepared = host.on_message(only_message(effects), 200).unwrap();
        viewer.on_message(only_message(prepared), 300).unwrap();
        let refused = viewer.read_picture(&id, vec![0; 32], 400);
        assert!(refused
            .iter()
            .all(|effect| !matches!(effect, Effect::Write { .. })));
        assert_eq!(statuses(&refused), vec![Status::Failed]);
        assert!(viewer.next_transfer_message().is_none());
    }

    #[test]
    fn disconnect_timeout_and_cancel_clear_await_settlement_for_reuse() {
        // Disconnect during AwaitResult clears operation so a reconnected engine can start again.
        let (mut viewer, mut host, id) = prepare(Direction::Send);
        transfer(&mut viewer, &mut host, &id, "fixture");
        let effects = viewer.set_connected(false);
        assert_eq!(statuses(&effects), vec![Status::Unknown]);
        assert!(!viewer.busy());
        let adv = only_message(viewer.set_connected(true));
        let mut fresh_host = ClipboardEngine::new(Role::Host, Settled::TEXT);
        fresh_host.set_connected(true);
        let reply = only_message(fresh_host.on_message(adv, 1000).unwrap());
        viewer.on_message(reply, 1000).unwrap();
        assert!(viewer.start(Direction::Send, 1100).is_ok());

        // Cancel during AwaitSettlement clears busy without re-emitting a duplicate Result.
        let (mut viewer, mut host, id) = prepare(Direction::Send);
        transfer(&mut viewer, &mut host, &id, "fixture");
        let effects = host.write_completed(&id, Status::Unknown, 800);
        viewer.on_message(only_message(effects), 900).unwrap();
        assert!(viewer.busy());
        assert!(viewer.cancel().is_empty());
        assert!(!viewer.busy());

        // Disconnect during AwaitSettlement also clears busy cleanly.
        let (mut viewer, mut host, id) = prepare(Direction::Send);
        transfer(&mut viewer, &mut host, &id, "fixture");
        let effects = host.write_completed(&id, Status::Unknown, 800);
        viewer.on_message(only_message(effects), 900).unwrap();
        assert!(viewer.busy());
        assert!(viewer.set_connected(false).is_empty());
        assert!(!viewer.busy());

        // Settlement timeout clears busy cleanly without emitting a duplicate Result.
        let (mut viewer, mut host, id) = prepare(Direction::Send);
        transfer(&mut viewer, &mut host, &id, "fixture");
        let effects = host.write_completed(&id, Status::Unknown, 800);
        viewer.on_message(only_message(effects), 900).unwrap();
        assert!(viewer.busy());
        assert!(viewer.tick(900 + OPERATION_TIMEOUT_NS).is_empty());
        assert!(!viewer.busy());
    }

    #[test]
    fn png_size_rejects_overflowing_chunk_length() {
        let mut bytes = minimal_png();
        // Replace IHDR length with u32::MAX so 12 + length would overflow on 32-bit targets.
        bytes[8..12].copy_from_slice(&u32::MAX.to_be_bytes());
        assert_eq!(
            png_size(&bytes, MAX_IMAGE_BYTES),
            Err(Error::InvalidProtocol)
        );
    }
}
