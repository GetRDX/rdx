//! TLS + OPAQUE enrollment and recoverable durable pairing.
//!
//! Optional Cargo feature enabled by the installed macOS public host.
//! Separate APFS owners persist inbound receipts and outbound intents. Fresh
//! host-pinned activation precedes durable approvals. Remembered status and
//! signaling use a separate TLS protocol and live authorization leases.
//! The explicit ephemeral v1 API still returns evidence only.
//!
//! The invitation permits five accepted starts over at most 120 monotonic
//! seconds. Its four provisional slots allow one connection per source IP.
//! Expensive password work has two process-wide slots retained by the blocking
//! computation even if its caller is cancelled. The installed host applies its
//! shared permission and occupancy gates to authenticated desktop intents.
//!
//! A durable host's store has four connection slots, one per source IP, which a
//! connection takes only once it has made progress that costs it something: the
//! first login message of a pairing, which spends one of the window's starts, or
//! the proof of a key the store holds a pairing for. A pairing that spent its
//! start waits for a slot when all four are taken. Before that progress, a
//! connection holds only the listener's own slots, which it may lose to a newer
//! one.

mod activation;
pub mod discovery;
pub(crate) mod host_identity;
#[cfg(feature = "host")]
pub use host_identity::HostIdentity;
#[cfg(feature = "host-config")]
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub mod hosting;
#[cfg(feature = "host")]
#[cfg(any(target_os = "linux", all(test, target_os = "macos")))]
mod interfaces;
// A Windows viewer looks for hosts on the interfaces this module lists for the listener.
/// The `rdx` the RDX app asks for what only the command-line tool does.
#[cfg(all(
    feature = "installed-paths",
    any(target_os = "macos", target_os = "linux", target_os = "windows")
))]
pub mod app_cli;
/// How the last launch of the RDX app's window went (issue #722).
#[cfg(all(
    feature = "installed-paths",
    any(target_os = "macos", target_os = "linux", target_os = "windows")
))]
pub mod launch_record;
#[cfg(any(feature = "host", target_os = "windows"))]
mod listener;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub mod name_sharing;
#[cfg(feature = "host-config")]
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub mod pairings;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod saved_hosts;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub use saved_hosts::{read_saved_hosts, SavedHostEntry};
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub(crate) mod sibling;
pub mod slow;
pub mod timing;
#[cfg(feature = "host-config")]
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod viewer_names;
#[cfg(feature = "host")]
#[cfg(target_os = "windows")]
pub use listener::Announcement;
#[cfg(feature = "host")]
pub use listener::{local_addresses, LanListener, LanListenerError};
pub(crate) mod session;
pub use session::{LanObservation, LanTarget, SessionApproval};
pub(crate) fn valid_peer_key(key: &[u8]) -> bool {
    tls::valid_key(key)
}
pub use activation::{
    ExperimentalLanHelper, HostHandled, OutboundApproved, PendingHandle, PendingPairing,
    RepairGrant, SavedPairing, SavedPairingState,
};
mod protocol;
mod store;
#[cfg(test)]
mod tests;
mod tls;

use opaque_ke::{
    argon2::{Algorithm, Argon2, Params, Version},
    CipherSuite,
};
#[cfg(feature = "host")]
use opaque_ke::{
    ClientRegistration, ClientRegistrationFinishParameters, ServerRegistration, ServerSetup,
};
use rand08::{rngs::OsRng, RngCore};
#[cfg(feature = "host")]
use std::{
    collections::HashSet,
    net::IpAddr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
};
use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};
#[cfg(feature = "host")]
use tokio::time::Instant;
use tokio::{net::TcpStream, sync::Semaphore};
use zeroize::Zeroizing;

pub use store::{ExperimentalStoreChannel, StoreError};
pub use tls::DeviceIdentity;

/// Makes the installed channel's store folder where it is missing, the store's own way: the
/// account's folders up to `LAN`, mode 0700 on Unix, each entry flushed. The viewer core opens
/// a store only where it already is, so an app that joins makes it first, as a host does.
/// It blocks on the disk.
#[cfg(feature = "installed-paths")]
pub fn make_installed_store() -> Result<(), StoreError> {
    store::installed_context().map(|_| ())
}

#[cfg(feature = "host")]
const LIFETIME: Duration = Duration::from_secs(120);
const DEADLINE: Duration = Duration::from_secs(15);
/// Bounds the unauthenticated TLS handshake and first peer message on the shared listener.
#[cfg(feature = "host")]
const PREAUTH: Duration = Duration::from_secs(5);
const ALPHABET: &[u8; 32] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExchangeError {
    InvalidCode,
    Authentication,
    PeerMismatch,
    Protocol,
    Transport,
    /// The host took the enrollment request and then closed the exchange. A host does that
    /// when it has no usable code: none open, one that expired, or one whose starts are used up.
    Declined,
    ConnectTimeout,
    ConnectRefused,
    Tls,
    Timeout,
    Expired,
    Exhausted,
    Consumed,
    Busy,
    Crypto,
    Storage(StoreError),
}
impl std::fmt::Display for ExchangeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidCode => "invalid experimental pairing code",
            Self::Authentication => "enrollment authentication failed",
            Self::PeerMismatch => "saved host key does not match this route",
            Self::Protocol => "invalid enrollment message",
            Self::Transport => "enrollment transport failed",
            Self::Declined => "host ended the enrollment",
            Self::ConnectTimeout => "enrollment TCP connect timed out",
            Self::ConnectRefused => "enrollment TCP connection refused",
            Self::Tls => "enrollment TLS handshake failed",
            Self::Timeout => "enrollment deadline exceeded",
            Self::Expired => "enrollment window expired",
            Self::Exhausted => "enrollment attempts exhausted",
            Self::Consumed => "enrollment window already consumed",
            Self::Busy => "enrollment capacity reached",
            Self::Crypto => "enrollment cryptography failed",
            Self::Storage(error) => return error.fmt(f),
        })
    }
}
impl std::error::Error for ExchangeError {}

/// Eight unbiased characters with 40 bits of entropy. Never formatted or serialized.
pub struct PairingCode(Zeroizing<[u8; 8]>);
impl PairingCode {
    pub fn generate() -> Result<Self, ExchangeError> {
        let mut bytes = Zeroizing::new([0; 8]);
        OsRng
            .try_fill_bytes(bytes.as_mut())
            .map_err(|_| ExchangeError::Crypto)?;
        for byte in bytes.iter_mut() {
            *byte = ALPHABET[usize::from(*byte & 31)];
        }
        Ok(Self(bytes))
    }

    /// Accepts ASCII letters in either case, optional grouping, and outer ASCII whitespace.
    pub fn parse(input: &[u8]) -> Result<Self, ExchangeError> {
        let input = input.trim_ascii();
        let mut bytes = Zeroizing::new([0; 8]);
        match input {
            input if input.len() == 8 => bytes.copy_from_slice(input),
            input if input.len() == 9 && input[4] == b'-' => {
                bytes[..4].copy_from_slice(&input[..4]);
                bytes[4..].copy_from_slice(&input[5..]);
            }
            _ => return Err(ExchangeError::InvalidCode),
        }
        bytes.make_ascii_uppercase();
        if !bytes.iter().all(|byte| ALPHABET.contains(byte)) {
            return Err(ExchangeError::InvalidCode);
        }
        Ok(Self(bytes))
    }

    /// The caller owns any copy made here and must keep it out of diagnostics.
    pub fn expose<R>(&self, use_code: impl FnOnce(&[u8; 8]) -> R) -> R {
        use_code(&self.0)
    }
}

/// Observed public keys and context identifiers after this one exchange.
/// It grants no permission and makes no claim about durable enrollment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnrollmentEvidence {
    local_key: [u8; 44],
    peer_key: [u8; 44],
    host_instance: [u8; 16],
    pairing_id: [u8; 16],
    transaction_id: [u8; 16],
    context_digest: [u8; 32],
}
impl EnrollmentEvidence {
    pub fn local_key(&self) -> &[u8; 44] {
        &self.local_key
    }
    pub fn peer_key(&self) -> &[u8; 44] {
        &self.peer_key
    }
    pub fn host_instance(&self) -> &[u8; 16] {
        &self.host_instance
    }
    pub fn pairing_id(&self) -> &[u8; 16] {
        &self.pairing_id
    }
    pub fn transaction_id(&self) -> &[u8; 16] {
        &self.transaction_id
    }
    pub fn context_digest(&self) -> &[u8; 32] {
        &self.context_digest
    }
}

struct Suite;
impl CipherSuite for Suite {
    type OprfCs = opaque_ke::Ristretto255;
    type KeyExchange = opaque_ke::TripleDh<opaque_ke::Ristretto255, sha2::Sha512>;
    type Ksf = Argon2<'static>;
}
fn ksf() -> Argon2<'static> {
    Argon2::new(
        Algorithm::Argon2id,
        Version::V0x13,
        Params::new(65_536, 3, 1, None).expect("fixed Argon2id profile"),
    )
}
fn random<const N: usize>() -> Result<[u8; N], ExchangeError> {
    let mut bytes = [0; N];
    OsRng
        .try_fill_bytes(&mut bytes)
        .map_err(|_| ExchangeError::Crypto)?;
    Ok(bytes)
}
fn work_slots() -> &'static Arc<Semaphore> {
    static SLOTS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    SLOTS.get_or_init(|| Arc::new(Semaphore::new(2)))
}
async fn password_work<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, ExchangeError> + Send + 'static,
) -> Result<T, ExchangeError> {
    let permit = work_slots()
        .clone()
        .try_acquire_owned()
        .map_err(|_| ExchangeError::Busy)?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
    .map_err(|_| ExchangeError::Crypto)?
}

#[cfg(feature = "host")]
struct Registration {
    setup: ServerSetup<Suite>,
    record: ServerRegistration<Suite>,
}
#[cfg(feature = "host")]
enum WindowState {
    Open { starts: u8 },
    Consumed,
}
/// Why the pairing code that was opened last takes no more starts. Nothing opens another code
/// by itself after either: whoever used them up needed no code to do so.
#[cfg(feature = "host")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartLimit {
    /// The code's own five starts are used.
    Code,
    /// The host's 100 starts per 24 hours of running are used: the daily budget refused one of
    /// this code's starts.
    Daily,
}
#[cfg(feature = "host")]
struct WindowInner {
    registration: Registration,
    instance: [u8; 16],
    pairing: [u8; 16],
    expires: Instant,
    state: Mutex<WindowState>,
    sources: Mutex<HashSet<IpAddr>>,
    budget: Option<store::WeakBudget>,
    /// The daily budget refused one of this code's starts. Set by the store's owner, which
    /// holds the code that is open.
    is_budget_spent: AtomicBool,
}

/// Shared in-memory invitation. Clones share its expiry, budget, and one-use state.
#[cfg(feature = "host")]
#[derive(Clone)]
pub struct PairingWindow(Arc<WindowInner>);
#[cfg(feature = "host")]
impl PairingWindow {
    pub async fn open_ephemeral(code: PairingCode) -> Result<Self, ExchangeError> {
        Self::open_for(code, LIFETIME).await
    }

    async fn open_for(code: PairingCode, lifetime: Duration) -> Result<Self, ExchangeError> {
        if lifetime.is_zero() || lifetime > LIFETIME {
            return Err(ExchangeError::Expired);
        }
        Self::open_with_owner(code, lifetime, random()?, None).await
    }

    async fn open_with_owner(
        code: PairingCode,
        lifetime: Duration,
        instance: [u8; 16],
        budget: Option<store::WeakBudget>,
    ) -> Result<Self, ExchangeError> {
        let pairing = random()?;
        let registration = tokio::time::timeout(
            DEADLINE,
            password_work(move || {
                let setup = ServerSetup::<Suite>::new(&mut OsRng);
                let start = ClientRegistration::<Suite>::start(&mut OsRng, code.0.as_ref())
                    .map_err(|_| ExchangeError::Crypto)?;
                let response = ServerRegistration::start(&setup, start.message, &pairing)
                    .map_err(|_| ExchangeError::Crypto)?;
                let finish = start
                    .state
                    .finish(
                        &mut OsRng,
                        code.0.as_ref(),
                        response.message,
                        ClientRegistrationFinishParameters::new(Default::default(), Some(&ksf())),
                    )
                    .map_err(|_| ExchangeError::Crypto)?;
                Ok(Registration {
                    setup,
                    record: ServerRegistration::finish(finish.message),
                })
            }),
        )
        .await
        .map_err(|_| ExchangeError::Timeout)??;
        Ok(Self(Arc::new(WindowInner {
            registration,
            instance,
            pairing,
            expires: Instant::now() + lifetime,
            state: Mutex::new(WindowState::Open { starts: 0 }),
            sources: Mutex::new(HashSet::new()),
            budget,
            is_budget_spent: AtomicBool::new(false),
        })))
    }

    /// The daily budget refused one of this code's starts: the code is said to take none from
    /// here on.
    fn spend_budget(&self) {
        self.0.is_budget_spent.store(true, Ordering::Release);
    }

    /// The owner forgave the starts the budget counted: the code takes starts again if it
    /// has any of its own left.
    fn restore_budget(&self) {
        self.0.is_budget_spent.store(false, Ordering::Release);
    }

    /// Why this code takes no more starts, if it has ended so. A code that was used to pair,
    /// and one that still takes starts, have none. A state that cannot be read takes no start
    /// either, and is said to be used up, so that nothing renews it by itself.
    ///
    /// The fifth start is counted as it begins, so a code whose fifth exchange is still under
    /// way is said to be used up already, and has none once that exchange pairs. That errs
    /// towards opening no code by itself: a code that is said to take starts while it takes
    /// none would be renewed, with five more, for whoever spent them.
    fn limit(&self) -> Option<StartLimit> {
        let state = self.0.state.lock();
        match state.as_deref() {
            Ok(WindowState::Consumed) => None,
            Ok(WindowState::Open { .. }) if self.0.is_budget_spent.load(Ordering::Acquire) => {
                Some(StartLimit::Daily)
            }
            Ok(WindowState::Open { starts }) if *starts >= 5 => Some(StartLimit::Code),
            Ok(WindowState::Open { .. }) => None,
            Err(_) => Some(StartLimit::Code),
        }
    }

    /// Whether the code takes starts now: it has not expired, paired or been used up.
    fn takes_starts(&self) -> bool {
        let is_open = self
            .0
            .state
            .lock()
            .is_ok_and(|state| matches!(*state, WindowState::Open { starts } if starts < 5));
        is_open && !self.0.is_budget_spent.load(Ordering::Acquire) && self.remaining_ms().is_ok()
    }

    fn remaining_ms(&self) -> Result<u32, ExchangeError> {
        self.0
            .expires
            .checked_duration_since(Instant::now())
            .and_then(|d| u32::try_from(d.as_millis()).ok())
            .filter(|ms| *ms > 0)
            .ok_or(ExchangeError::Expired)
    }

    fn debit(&self) -> Result<AcceptedAttempt, ExchangeError> {
        let mut state = self.0.state.lock().map_err(|_| ExchangeError::Busy)?;
        self.remaining_ms()?;
        match &mut *state {
            WindowState::Open { starts } if *starts < 5 => {
                *starts += 1;
                Ok(AcceptedAttempt {
                    window: self.clone(),
                })
            }
            WindowState::Open { .. } => Err(ExchangeError::Exhausted),
            WindowState::Consumed => Err(ExchangeError::Consumed),
        }
    }

    async fn accepted_start(&self) -> Result<AcceptedAttempt, ExchangeError> {
        let attempt = self.debit()?;
        if let Some(budget) = &self.0.budget {
            budget
                .upgrade()?
                .charge(std::cmp::min(Instant::now() + DEADLINE, self.0.expires))
                .await?;
            self.remaining_ms()?;
            if matches!(
                *self.0.state.lock().map_err(|_| ExchangeError::Busy)?,
                WindowState::Consumed
            ) {
                return Err(ExchangeError::Consumed);
            }
        }
        Ok(attempt)
    }

    fn connection(&self, source: IpAddr) -> Result<ConnectionSlot, ExchangeError> {
        self.remaining_ms()?;
        let mut sources = self.0.sources.lock().map_err(|_| ExchangeError::Busy)?;
        if sources.len() >= 4 || !sources.insert(source) {
            return Err(ExchangeError::Busy);
        }
        Ok(ConnectionSlot {
            window: self.clone(),
            source,
        })
    }
}
#[cfg(feature = "host")]
struct AcceptedAttempt {
    window: PairingWindow,
}
#[cfg(feature = "host")]
impl AcceptedAttempt {
    fn finalize(self) -> Result<(), ExchangeError> {
        let mut state = self
            .window
            .0
            .state
            .lock()
            .map_err(|_| ExchangeError::Busy)?;
        self.window.remaining_ms()?;
        match *state {
            WindowState::Open { .. } => {
                *state = WindowState::Consumed;
                Ok(())
            }
            WindowState::Consumed => Err(ExchangeError::Consumed),
        }
    }
}
#[cfg(feature = "host")]
struct ConnectionSlot {
    window: PairingWindow,
    source: IpAddr,
}
#[cfg(feature = "host")]
impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        if let Ok(mut sources) = self.window.0.sources.lock() {
            sources.remove(&self.source);
        }
    }
}

/// Owns one provisional socket through host confirmation and closes it.
/// Successful evidence must never be treated as saved pairing or authorization.
#[cfg(feature = "host")]
pub async fn enroll_host(
    socket: TcpStream,
    identity: &DeviceIdentity,
    window: &PairingWindow,
) -> Result<EnrollmentEvidence, ExchangeError> {
    if window.0.budget.is_some() {
        return Err(ExchangeError::Protocol);
    }
    enroll_owned(socket, identity, window).await
}

#[cfg(feature = "host")]
async fn enroll_owned(
    socket: TcpStream,
    identity: &DeviceIdentity,
    window: &PairingWindow,
) -> Result<EnrollmentEvidence, ExchangeError> {
    let source = socket
        .peer_addr()
        .map_err(|_| ExchangeError::Transport)?
        .ip();
    let _slot = window.connection(source)?;
    tokio::time::timeout_at(
        std::cmp::min(Instant::now() + DEADLINE, window.0.expires),
        protocol::host(socket, identity, window),
    )
    .await
    .map_err(|_| ExchangeError::Timeout)?
}

/// Confirms the code over a fresh provisional socket and requires the host's
/// acknowledgement. No transport or admission capability escapes this call.
pub async fn enroll_client(
    socket: TcpStream,
    identity: &DeviceIdentity,
    code: PairingCode,
) -> Result<EnrollmentEvidence, ExchangeError> {
    tokio::time::timeout(DEADLINE, protocol::client(socket, identity, code))
        .await
        .map_err(|_| ExchangeError::Timeout)?
}

/// Owns one protected experimental identity and its process-long inbound lease.
/// Durable v2 exchanges persist pairing references. No Session is created.
/// The caller supplies an existing canonical private root on local macOS APFS.
#[cfg(feature = "host")]
pub struct ExperimentalLanHost {
    identity: DeviceIdentity,
    instance: [u8; 16],
    budget: store::Budget,
    invitation: tokio::sync::Mutex<Option<PairingWindow>>,
    /// Where the names this host's viewers reported are kept. None for a store with no place
    /// of its own beside it, which keeps none.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    viewer_names: Option<Arc<viewer_names::Sidecar>>,
}
#[cfg(feature = "host")]
impl ExperimentalLanHost {
    /// Opens the installed channel's store. Nothing of it waits on the calling thread, which
    /// in a host serves every connection: the store is found and its directory made beside
    /// that thread, as the store itself is opened.
    pub async fn open_installed(until: Instant) -> Result<Self, StoreError> {
        let (root, channel) = store::installed_context_by(until).await?;
        Self::open(root, channel, until).await
    }
    pub async fn open(
        root: std::path::PathBuf,
        channel: ExperimentalStoreChannel,
        until: Instant,
    ) -> Result<Self, StoreError> {
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        let viewer_names = viewer_names::Sidecar::beside(&root, channel).map(Arc::new);
        let (identity, instance, budget) = store::open(root, channel, until).await?;
        Ok(Self {
            identity,
            instance,
            budget,
            invitation: tokio::sync::Mutex::new(None),
            #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
            viewer_names,
        })
    }
    pub fn public_key(&self) -> &[u8; 44] {
        self.identity.public_key()
    }
    pub fn host_instance(&self) -> &[u8; 16] {
        &self.instance
    }

    /// Replacing the invitation closes its predecessor without refunding attempts.
    pub async fn open_invitation(&self, code: PairingCode) -> Result<PairingWindow, ExchangeError> {
        self.open_durable_invitation(code, None, LIFETIME).await
    }
    async fn open_durable_invitation(
        &self,
        code: PairingCode,
        grant: Option<activation::RepairGrant>,
        lifetime: Duration,
    ) -> Result<PairingWindow, ExchangeError> {
        let mut current = self
            .invitation
            .try_lock()
            .map_err(|_| ExchangeError::Busy)?;
        let next =
            PairingWindow::open_with_owner(code, lifetime, self.instance, Some(self.budget.weak()))
                .await?;
        self.budget
            .request(
                activation::InboundCommand::Invitation(next.clone(), grant),
                Instant::now() + DEADLINE,
            )
            .await?;
        *current = Some(next.clone());
        Ok(next)
    }
    #[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
    async fn enroll(
        &self,
        socket: TcpStream,
        invitation: &PairingWindow,
    ) -> Result<EnrollmentEvidence, ExchangeError> {
        if !invitation
            .0
            .budget
            .as_ref()
            .is_some_and(|budget| budget.belongs_to(&self.budget))
        {
            return Err(ExchangeError::Protocol);
        }
        enroll_owned(socket, &self.identity, invitation).await
    }
}

/// Pairing completion does not grant desktop admission.
#[cfg(feature = "host")]
#[allow(
    clippy::large_enum_variant,
    reason = "Keep the bounded listener's pending connection handoff inline."
)]
pub enum LanIngress {
    Timing(timing::PendingTiming),
    PairingHandled(HostHandled),
    AuthenticatedIntent(crate::AuthenticatedIntent),
}

#[cfg(feature = "host")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LanIngressError {
    Pairing(ExchangeError),
    Session(crate::Error),
}
#[cfg(feature = "host")]
impl std::fmt::Display for LanIngressError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pairing(error) => error.fmt(f),
            Self::Session(error) => error.fmt(f),
        }
    }
}
#[cfg(feature = "host")]
impl std::error::Error for LanIngressError {}
#[cfg(feature = "host")]
impl LanIngressError {
    /// The local store failure that makes LAN hosting unusable, if any.
    /// Every other error, including any rejection of peer-supplied input, ends only that connection.
    pub fn local_storage_failure(&self) -> Option<StoreError> {
        match self {
            Self::Pairing(ExchangeError::Storage(
                error @ (StoreError::Unsupported
                | StoreError::UnsafePath
                | StoreError::Corrupt
                | StoreError::Io),
            )) => Some(*error),
            _ => None,
        }
    }
}

/// Whether a connection has made progress that cost it something: it took one of the store's
/// connection slots, or spent a pairing start and waits for one. The listener makes room for
/// a new connection by ending one that has not.
#[cfg(feature = "host")]
#[derive(Clone, Default)]
pub(in crate::lan) struct Progress(Arc<AtomicBool>);
#[cfg(feature = "host")]
impl Progress {
    pub(in crate::lan) fn is_made(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
    fn mark(&self) {
        self.0.store(true, Ordering::Release);
    }
}

/// The store's connection slot that one connection from `source` may take once it has made
/// progress: at the first login message of a pairing, once it spent a start, or once it
/// proved a key the store holds a pairing for.
#[cfg(feature = "host")]
pub(in crate::lan) struct SlotClaim<'a> {
    budget: &'a store::Budget,
    source: IpAddr,
    progress: &'a Progress,
}
#[cfg(feature = "host")]
impl<'a> SlotClaim<'a> {
    pub(in crate::lan) fn new(
        budget: &'a store::Budget,
        source: IpAddr,
        progress: &'a Progress,
    ) -> Self {
        Self {
            budget,
            source,
            progress,
        }
    }
    /// The slot, held until it is dropped. Busy where four sources hold one, or this source
    /// holds one already.
    pub(in crate::lan) fn take(&self) -> Result<store::DurableSlot, StoreError> {
        let slot = self.budget.connection(self.source)?;
        self.progress.mark();
        Ok(slot)
    }
    /// The slot, for a connection that has already paid for it: one that spent a pairing
    /// start. Its progress is marked at once, so the listener keeps it while it waits, no
    /// later than `until`, for a slot that another connection gives back. Every holder made
    /// progress and ends by its own deadline. Busy where none came free in time.
    pub(in crate::lan) async fn take_by(
        &self,
        until: Instant,
    ) -> Result<store::DurableSlot, StoreError> {
        self.progress.mark();
        self.budget.connection_by(self.source, until).await
    }
}

#[cfg(feature = "host")]
impl ExperimentalLanHost {
    pub async fn ingress(
        &self,
        socket: TcpStream,
        instance: &crate::HostInstance,
        until: Instant,
    ) -> Result<LanIngress, LanIngressError> {
        let progress = Progress::default();
        self.ingress_marking(socket, instance, until, &progress)
            .await
    }

    /// [`Self::ingress`], marking `progress` once the connection has made progress that
    /// costs it something, for a listener that ends the others to make room.
    pub(in crate::lan) async fn ingress_marking(
        &self,
        socket: TcpStream,
        instance: &crate::HostInstance,
        until: Instant,
        progress: &Progress,
    ) -> Result<LanIngress, LanIngressError> {
        let mut first = [0; 1];
        let count = tokio::time::timeout_at(
            until.min(Instant::now() + Duration::from_secs(3)),
            socket.peek(&mut first),
        )
        .await
        .map_err(|_| LanIngressError::Session(crate::Error::HandshakeTimeout))?
        .map_err(|_| LanIngressError::Session(crate::Error::Io))?;
        if count == 0 {
            return Err(LanIngressError::Session(crate::Error::Io));
        }
        if first[0] == b'R' {
            return timing::PendingTiming::read(socket, until)
                .await
                .map(LanIngress::Timing)
                .map_err(LanIngressError::Session);
        }
        let source = socket
            .peer_addr()
            .map_err(|_| LanIngressError::Pairing(ExchangeError::Transport))?
            .ip();
        let claim = SlotClaim::new(&self.budget, source, progress);
        let until = until.min(Instant::now() + DEADLINE);
        if Instant::now() >= until {
            return Err(LanIngressError::Pairing(ExchangeError::Timeout));
        }
        socket
            .set_nodelay(true)
            .map_err(|_| LanIngressError::Pairing(ExchangeError::Transport))?;
        crate::dial::enable_keepalive(&socket);
        let first_message_by = until.min(Instant::now() + PREAUTH);
        let channel = tokio::time::timeout_at(
            first_message_by,
            tls::Channel::ingress(socket, &self.identity),
        )
        .await
        .map_err(|_| LanIngressError::Pairing(ExchangeError::Timeout))?
        .map_err(LanIngressError::Pairing)?;
        match channel {
            tls::NegotiatedChannel::Pairing(channel) => {
                if Instant::now() >= until {
                    return Err(LanIngressError::Pairing(ExchangeError::Timeout));
                }
                tokio::time::timeout_at(
                    until,
                    activation::wire::host(self, channel, &claim, first_message_by, until),
                )
                .await
                .map_err(|_| LanIngressError::Pairing(ExchangeError::Timeout))?
                .map(LanIngress::PairingHandled)
                .map_err(LanIngressError::Pairing)
            }
            tls::NegotiatedChannel::Session(channel) => {
                if Instant::now() >= until {
                    return Err(LanIngressError::Session(crate::Error::HandshakeTimeout));
                }
                tokio::time::timeout_at(
                    until,
                    self.admit_channel(channel, instance, &claim, first_message_by, until),
                )
                .await
                .map_err(|_| LanIngressError::Session(crate::Error::HandshakeTimeout))?
                .map(LanIngress::AuthenticatedIntent)
                .map_err(LanIngressError::Session)
            }
        }
    }

    /// Serialized with Prepare. Committed receipts and approvals remain recoverable.
    pub async fn close_invitation(&self) -> Result<(), StoreError> {
        let mut invitation = self.invitation.lock().await;
        let result = self
            .budget
            .request(
                activation::InboundCommand::CloseInvitation,
                Instant::now() + DEADLINE,
            )
            .await;
        if let Some(window) = invitation.take() {
            *window.0.state.lock().map_err(|_| StoreError::Busy)? = WindowState::Consumed;
        }
        result.map(|_| ())
    }

    pub async fn invitation_available(&self) -> bool {
        let invitation = self.invitation.lock().await;
        invitation.as_ref().is_some_and(PairingWindow::takes_starts)
    }

    /// Why the code that was opened last takes no more starts, until another code replaces it
    /// or it is closed. It goes on saying so once the code has expired: a renewal that comes
    /// late must not take a code that was used up for one that simply ran out.
    pub async fn invitation_limit(&self) -> Option<StartLimit> {
        let invitation = self.invitation.lock().await;
        invitation.as_ref().and_then(PairingWindow::limit)
    }

    /// Forgives every pairing start this host counted in the last 24 hours of its running: the
    /// owner's own reset of the daily budget. A code's own five starts stay as they are; a code
    /// that the budget refused takes starts again once its starts are forgiven.
    pub async fn reset_starts(&self, until: Instant) -> Result<(), StoreError> {
        match self
            .budget
            .request(activation::InboundCommand::ResetStarts, until)
            .await?
        {
            activation::InboundReply::Unit => {}
            _ => return Err(StoreError::Corrupt),
        }
        if let Some(window) = self.invitation.lock().await.as_ref() {
            window.restore_budget();
        }
        Ok(())
    }
}
