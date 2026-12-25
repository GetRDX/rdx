use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
use zeroize::Zeroize;

pub const MAX_REQUESTS: usize = 32;
pub const MAX_ATTEMPTS: usize = 8;
pub const MAX_RESULT_QUERIES: usize = 8;
pub const MAX_RESULTS: usize = 64;
pub const TERMINAL_LEASE: Duration = Duration::from_secs(5);
pub const TRANSFER_DEADLINE: Duration = Duration::from_secs(15);
pub const RESULT_RETENTION: Duration = Duration::from_secs(300);
pub const QUERY_DEADLINE: Duration = Duration::from_secs(5);
/// How long a dropped GUI-owned session keeps trying to come back when its window named no
/// limit: long enough to ride out a Wi-Fi roam, sleep/wake of a network link, or a router
/// restart.
pub const DIRECT_RECOVERY_DEADLINE: Duration = Duration::from_secs(120);
/// The longest limit a window may name, in seconds. The app offers ten minutes at most; a
/// longer one is no limit it offers, and counts as none named.
pub const MAX_DIRECT_RECOVERY_SECS: u32 = 3600;
/// Spacing before the first retry; later retries back off exponentially.
pub const DIRECT_RETRY_SPACING: Duration = Duration::from_secs(2);
/// The longest spacing, which also keeps a recovery without a limit from spinning.
pub const MAX_DIRECT_RETRY_SPACING: Duration = Duration::from_secs(15);

/// How long a GUI-owned session's recovery may last, as its window named it when it took the
/// session (the app's saved `reconnect_for_secs`): a span from the loss, or until the window
/// is closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecoveryLimit(Option<Duration>);

impl RecoveryLimit {
    /// The limit of `secs` as the app saves it: 0 keeps trying until the window is closed,
    /// and None, or more than [`MAX_DIRECT_RECOVERY_SECS`], is [`DIRECT_RECOVERY_DEADLINE`].
    pub fn from_secs(secs: Option<u32>) -> Self {
        match secs {
            Some(0) => Self(None),
            Some(secs) if secs <= MAX_DIRECT_RECOVERY_SECS => {
                Self(Some(Duration::from_secs(u64::from(secs))))
            }
            _ => Self::default(),
        }
    }

    /// When a recovery that starts at `now` gives up; None until the window is closed.
    pub(super) fn deadline_from(self, now: Instant) -> Option<Instant> {
        self.0.map(|limit| now + limit)
    }
}

impl Default for RecoveryLimit {
    fn default() -> Self {
        Self(Some(DIRECT_RECOVERY_DEADLINE))
    }
}

/// Wait before the next direct retry after `retries_started` retries have already run.
pub fn direct_retry_spacing(retries_started: u8) -> Duration {
    DIRECT_RETRY_SPACING
        .saturating_mul(1 << retries_started.min(3))
        .min(MAX_DIRECT_RETRY_SPACING)
}
/// How long an agent's terminal is kept after each request it sends and each answer it is
/// sent: it covers a clipboard action, which the app gives up after 10 s.
#[cfg(feature = "agent-mcp")]
pub const AGENT_LEASE: Duration = Duration::from_secs(15);

macro_rules! identifier {
    ($name:ident) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub struct $name([u8; 32]);
        impl $name {
            pub fn new() -> Result<Self, Error> {
                let mut bytes = [0; 32];
                getrandom::getrandom(&mut bytes).map_err(|_| Error::Entropy)?;
                Ok(Self(bytes))
            }
            pub fn from_bytes(bytes: [u8; 32]) -> Self {
                Self(bytes)
            }
            pub fn as_bytes(&self) -> &[u8; 32] {
                &self.0
            }
        }
        impl Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                hex_id::serialize(&self.0, serializer)
            }
        }
        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                hex_id::deserialize(deserializer).map(Self)
            }
        }
    };
}
identifier!(OwnerInstance);
identifier!(RequestId);
identifier!(WindowId);
identifier!(PromptId);
identifier!(TransferId);
identifier!(WatchId);
identifier!(SelectionId);

/// An internal capability returned at accept time, never decoded from a wire ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ConnectionId {
    pub(super) owner: OwnerInstance,
    pub(super) sequence: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AttemptNumber(pub(super) u64);
impl AttemptNumber {
    pub fn get(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RendererEpoch(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttemptKey {
    pub owner: OwnerInstance,
    pub request: RequestId,
    pub number: AttemptNumber,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowBinding {
    pub window: WindowId,
    pub renderer: RendererEpoch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransferKey {
    pub owner: OwnerInstance,
    pub attempt: AttemptKey,
    pub transfer: TransferId,
}

/// Secret receipt capability. Neither debug formatting nor serialization is available.
///
/// ```compile_fail
/// use rdx_control::client_owner::ResultToken;
/// let token = ResultToken::parse(&[0; 32]).unwrap();
/// let _ = format!("{token:?}");
/// ```
///
/// ```compile_fail
/// use rdx_control::client_owner::ResultToken;
/// let token = ResultToken::parse(&[0; 32]).unwrap();
/// let _ = serde_json::to_string(&token);
/// ```
pub struct ResultToken([u8; 32]);
impl ResultToken {
    pub fn parse(input: &[u8]) -> Result<Self, Error> {
        if input.len() != 32 {
            return Err(Error::MalformedToken);
        }
        let mut token = Self([0; 32]);
        token.0.copy_from_slice(input);
        Ok(token)
    }
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
    pub(super) fn generate() -> Result<Self, Error> {
        let mut token = Self([0; 32]);
        getrandom::getrandom(&mut token.0).map_err(|_| Error::Entropy)?;
        Ok(token)
    }
}
impl Drop for ResultToken {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

pub struct ReadyToTransfer {
    pub key: TransferKey,
    pub token: ResultToken,
    pub release_by: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoricalResult {
    Pending,
    Committed,
    NotCommitted,
    Unknown,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestMode {
    Direct,
    Managed,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ownership {
    TerminalOwned,
    ManagedLease,
    GuiOwned,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnerPhase {
    Accepting,
    Draining,
    Closed,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptPhase {
    Starting,
    WaitingForCode,
    Pairing,
    Connecting,
    Negotiating,
    TransferPending,
    Active,
    Stopping,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    Cancelled,
    TerminalEof,
    LeaseExpired,
    PhaseExpired,
    WindowClosed,
    AdmissionLost,
    ParentEof,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Draining,
    Capacity,
    Connection,
    Role,
    AlreadyOpened,
    DuplicateRequest,
    Request,
    Attempt,
    State,
    Binding,
    Expired,
    Entropy,
    MalformedToken,
    RenewalSequence,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AttemptSnapshot {
    pub key: AttemptKey,
    pub phase: AttemptPhase,
    pub ownership: Ownership,
    pub window: Option<WindowBinding>,
    pub stop_reason: Option<StopReason>,
    pub phase_deadline: Option<Instant>,
    pub lease_deadline: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirectRecoveryPhase {
    Active,
    Cleaning,
    Waiting,
    Ready,
    Retrying,
    Ending,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirectRecoverySnapshot {
    pub origin: AttemptKey,
    pub current: AttemptKey,
    pub phase: DirectRecoveryPhase,
    pub deadline: Option<Instant>,
    pub retry_after: Option<Instant>,
    pub retries_started: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirectRecoveryEnd {
    pub origin: AttemptKey,
    pub outcome: crate::ViewerOutcome,
}

macro_rules! nonzero_wire_number {
    ($name:ident) => {
        impl Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                if self.0 == 0 {
                    return Err(serde::ser::Error::custom("invalid owner number"));
                }
                serializer.serialize_u64(self.0)
            }
        }
        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let value = u64::deserialize(deserializer)?;
                if value == 0 {
                    return Err(serde::de::Error::custom("invalid owner number"));
                }
                Ok(Self(value))
            }
        }
    };
}
nonzero_wire_number!(AttemptNumber);
nonzero_wire_number!(RendererEpoch);

pub(super) mod hex_id {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer, const N: usize>(
        value: &[u8; N],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        const DIGITS: &[u8] = b"0123456789abcdef";
        let mut text = String::with_capacity(N * 2);
        for byte in value {
            text.push(DIGITS[(byte >> 4) as usize] as char);
            text.push(DIGITS[(byte & 15) as usize] as char);
        }
        serializer.serialize_str(&text)
    }

    pub fn deserialize<'de, D: Deserializer<'de>, const N: usize>(
        deserializer: D,
    ) -> Result<[u8; N], D::Error> {
        let text = String::deserialize(deserializer)?;
        if text.len() != N * 2
            || !text
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(serde::de::Error::custom("invalid owner identifier"));
        }
        let mut bytes = [0; N];
        for (slot, pair) in bytes.iter_mut().zip(text.as_bytes().as_chunks::<2>().0) {
            let nibble = |byte: u8| {
                if byte <= b'9' {
                    byte - b'0'
                } else {
                    byte - b'a' + 10
                }
            };
            *slot = nibble(pair[0]) * 16 + nibble(pair[1]);
        }
        Ok(bytes)
    }
}
