//! Protected experimental identity, durable role records, and host attempt accounting.
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    all(target_os = "windows", feature = "host-config")
))]
use super::activation::model::*;
#[cfg(feature = "host")]
use super::activation::{InboundCommand, InboundReply};
use super::activation::{OutboundCommand, OutboundReply};
use super::{DeviceIdentity, ExchangeError};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "linux"))]
use std::sync::{Arc, OnceLock};
#[cfg(any(
    all(test, any(target_os = "macos", target_os = "ios", target_os = "linux")),
    all(
        feature = "host",
        any(target_os = "macos", target_os = "linux", target_os = "windows")
    )
))]
use std::time::Duration;
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "windows"
))]
use std::time::Instant;
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "linux"))]
use tokio::sync::Semaphore;
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "windows"
))]
use tokio::sync::{mpsc, oneshot};

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "linux"))]
mod unix;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(in crate::lan) use unix::native::no_acl_grants;
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "linux"))]
use unix::Directory;
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "windows"
))]
mod documents;
#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests;
#[cfg(feature = "host")]
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
include!("store/inbound_execute.rs");
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "windows"
))]
include!("store/outbound_execute.rs");
#[cfg(target_os = "windows")]
mod windows;
#[cfg(feature = "installed-paths")]
#[cfg(target_os = "windows")]
pub(in crate::lan) use windows::is_kept_program;
#[cfg(target_os = "windows")]
pub(in crate::lan) use windows::read_protected_sibling;
#[cfg(all(test, target_os = "windows"))]
pub(in crate::lan) use windows::ProtectedTestRoot;
#[cfg(feature = "installed-paths")]
#[cfg(target_os = "windows")]
pub(in crate::lan) use windows::{place_private_sibling, PlacedSibling};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExperimentalStoreChannel {
    Development,
    Release,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreError {
    Unsupported,
    UnsafePath,
    Corrupt,
    Io,
    Timeout,
    Busy,
    Exhausted,
    Rejected,
}
impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Rejected => "experimental pairing state rejected",
            Self::Unsupported => "secure experimental storage is unsupported",
            Self::UnsafePath => "experimental storage protection rejected",
            Self::Corrupt => "experimental storage is incomplete or corrupt",
            Self::Io => "experimental storage durability failed",
            Self::Timeout => "experimental storage deadline exceeded",
            Self::Busy => "experimental storage capacity reached",
            Self::Exhausted => "100 enrollment starts per 24 hours of host-running time exhausted",
        })
    }
}
impl std::error::Error for StoreError {}
impl From<StoreError> for ExchangeError {
    fn from(error: StoreError) -> Self {
        Self::Storage(error)
    }
}

type Result<T> = std::result::Result<T, StoreError>;

/// What an opening of a role does where another opener holds the role's lock, in this process
/// or another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::lan) enum Contention {
    /// It waits for the lock until the opening's deadline, and fails then as a timeout.
    Waits,
    /// It fails at once as busy, and leaves the lock to its holder: a viewer that only borrows
    /// the outbound role does so (`ExperimentalLanHelper::open_unless_held`).
    Refuses,
}

#[cfg(feature = "host")]
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
struct DebitRequest {
    until: Instant,
    operation: InboundCommand,
    response: oneshot::Sender<Result<InboundReply>>,
    /// When it was asked for, from which the owner says how long it waited for its turn.
    asked: Instant,
}
/// What the store's owner thread last knew of the two things a stranger's connection asks it
/// about, so that one it would refuse is refused without asking that thread, which also
/// renews every open session's approval.
///
/// Only that thread changes either. It alone writes the inbound document: it holds the
/// role's lock for as long as it runs, and every other process that would change pairings
/// asks it. So nothing can add a key it does not know of, and a document that came to differ
/// from what it knows is corruption, which its next read finds. It sets the view before it
/// answers each request, to the keys of every state the document may be in (after a write
/// that did not finish, both the state before it and the one intended) and the end of the
/// invitation it holds. A store that knows nothing for certain any more sets none, and then
/// every question goes to the store.
#[cfg(feature = "host")]
#[derive(Clone, Default)]
pub(super) struct OwnerView(std::sync::Arc<std::sync::Mutex<Option<Known>>>);
#[cfg(feature = "host")]
pub(super) struct Known {
    /// Every helper key the inbound document may name.
    peers: std::collections::HashSet<Vec<u8>>,
    /// When the invitation the owner holds ends. None while it holds none.
    invitation_ends: Option<tokio::time::Instant>,
}
#[cfg(feature = "host")]
impl OwnerView {
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    fn set(&self, known: Option<Known>) {
        if let Ok(mut view) = self.0.lock() {
            *view = known;
        }
    }
    /// Whether `holds` is certainly so of what the owner knows. False whenever the owner
    /// knows nothing for certain, which leaves the question to the store.
    fn certainly(&self, holds: impl FnOnce(&Known) -> bool) -> bool {
        self.0
            .lock()
            .is_ok_and(|view| view.as_ref().is_some_and(holds))
    }
}
/// What [`OwnerView`] holds for an owner whose document may be any of `documents`, and that
/// holds `invitation`.
#[cfg(feature = "host")]
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn known<'a>(
    documents: impl IntoIterator<Item = &'a documents::Inbound>,
    invitation: Option<&super::PairingWindow>,
) -> Known {
    let peers = documents
        .into_iter()
        .flat_map(|document| document.peers.iter().map(|peer| peer.key.0.clone()))
        .collect();
    Known {
        peers,
        invitation_ends: invitation.map(|window| window.0.expires),
    }
}

/// Says a store command that waited for its turn and ran for long enough together to hold
/// up the renewal of a session's approval. `asked` is when it was asked for, `began` when its
/// turn came.
#[cfg(feature = "host")]
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn note_if_slow(command: &'static str, asked: Instant, began: Instant) {
    let queued = began.saturating_duration_since(asked);
    let ran = began.elapsed();
    super::slow::note_if_slow(queued + ran, || {
        format!(
            "LAN store: {command} waited {} ms for its turn and ran {} ms",
            queued.as_millis(),
            ran.as_millis()
        )
    });
}

#[cfg(feature = "host")]
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum OwnerPhase {
    Idle,
    Executing,
    Flushing,
    Done,
}

#[cfg(feature = "host")]
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
struct OwnerLifecycleState {
    phase: OwnerPhase,
    skip_shutdown_flush: bool,
}

#[cfg(feature = "host")]
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
#[derive(Clone)]
struct OwnerLifecycle(std::sync::Arc<(std::sync::Mutex<OwnerLifecycleState>, std::sync::Condvar)>);

#[cfg(feature = "host")]
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
impl OwnerLifecycle {
    fn new() -> Self {
        Self(std::sync::Arc::new((
            std::sync::Mutex::new(OwnerLifecycleState {
                phase: OwnerPhase::Idle,
                skip_shutdown_flush: false,
            }),
            std::sync::Condvar::new(),
        )))
    }

    fn set_executing(&self) {
        let mut state = self.0 .0.lock().unwrap_or_else(|e| e.into_inner());
        state.phase = OwnerPhase::Executing;
        self.0 .1.notify_all();
    }

    fn set_idle(&self) {
        let mut state = self.0 .0.lock().unwrap_or_else(|e| e.into_inner());
        state.phase = OwnerPhase::Idle;
        self.0 .1.notify_all();
    }

    fn begin_flush(&self) -> bool {
        let mut state = self.0 .0.lock().unwrap_or_else(|e| e.into_inner());
        if state.skip_shutdown_flush {
            return false;
        }
        state.phase = OwnerPhase::Flushing;
        self.0 .1.notify_all();
        true
    }

    fn mark_done(&self) {
        let mut state = self.0 .0.lock().unwrap_or_else(|e| e.into_inner());
        state.phase = OwnerPhase::Done;
        self.0 .1.notify_all();
    }

    /// Waits for the owner thread to finish its shutdown runtime flush and release its store
    /// handles, bounded so a command stuck in a faulted syscall never deadlocks `Drop`.
    fn wait_for_shutdown(&self) {
        let mut state = self.0 .0.lock().unwrap_or_else(|e| e.into_inner());
        if state.phase == OwnerPhase::Executing {
            let deadline = Instant::now() + Duration::from_millis(100);
            while state.phase == OwnerPhase::Executing {
                let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                    state.skip_shutdown_flush = true;
                    return;
                };
                let (guard, result) = self
                    .0
                     .1
                    .wait_timeout(state, left)
                    .unwrap_or_else(|e| e.into_inner());
                state = guard;
                if result.timed_out() && state.phase == OwnerPhase::Executing {
                    state.skip_shutdown_flush = true;
                    return;
                }
            }
        }
        let deadline = Instant::now() + RUNTIME_FLUSH_TIMEOUT;
        while state.phase != OwnerPhase::Done {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                state.skip_shutdown_flush = true;
                return;
            };
            let (guard, result) = self
                .0
                 .1
                .wait_timeout(state, left)
                .unwrap_or_else(|e| e.into_inner());
            state = guard;
            if result.timed_out() && state.phase != OwnerPhase::Done {
                state.skip_shutdown_flush = true;
                return;
            }
        }
    }
}

#[cfg(feature = "host")]
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
struct FinishGuard(OwnerLifecycle);

#[cfg(feature = "host")]
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
impl Drop for FinishGuard {
    fn drop(&mut self) {
        self.0.mark_done();
    }
}

#[cfg(feature = "host")]
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
struct OwnerHandle {
    sender: Option<mpsc::Sender<DebitRequest>>,
    lifecycle: OwnerLifecycle,
}

#[cfg(feature = "host")]
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
impl OwnerHandle {
    fn sender(&self) -> Option<&mpsc::Sender<DebitRequest>> {
        self.sender.as_ref()
    }
}

#[cfg(feature = "host")]
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
impl Drop for OwnerHandle {
    fn drop(&mut self) {
        // Close the command channel before waiting so the owner thread wakes, flushes accrued
        // runtime, and drops its lease and directory handles before `Budget` finishes dropping.
        self.sender.take();
        self.lifecycle.wait_for_shutdown();
    }
}

#[cfg(feature = "host")]
#[derive(Clone)]
pub(super) struct Budget {
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    owner: std::sync::Arc<OwnerHandle>,
    sources: std::sync::Arc<Sources>,
    view: OwnerView,
}
#[cfg(feature = "host")]
impl Budget {
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    fn from_owner(
        sender: mpsc::Sender<DebitRequest>,
        lifecycle: OwnerLifecycle,
        view: OwnerView,
    ) -> Self {
        let owner = std::sync::Arc::new(OwnerHandle {
            sender: Some(sender),
            lifecycle,
        });
        spawn_runtime_checkpoint(std::sync::Arc::downgrade(&owner));
        Self {
            owner,
            sources: Default::default(),
            view,
        }
    }

    /// Whether the store certainly holds no pairing for the helper `key`, as its owner
    /// thread last knew: the store would refuse whatever that key asks of it.
    pub fn certainly_unpaired(&self, key: &[u8]) -> bool {
        self.view.certainly(|known| !known.peers.contains(key))
    }
    /// Whether the store certainly holds no invitation that a pairing could use now, as its
    /// owner thread last knew: the store would decline an enrollment.
    pub fn certainly_without_invitation(&self) -> bool {
        let now = tokio::time::Instant::now();
        let has_ended = |ends: tokio::time::Instant| now >= ends;
        self.view
            .certainly(|known| known.invitation_ends.is_none_or(has_ended))
    }
    pub async fn charge(&self, until: tokio::time::Instant) -> Result<()> {
        match self.request(InboundCommand::Charge, until).await? {
            InboundReply::Unit => Ok(()),
            _ => Err(StoreError::Corrupt),
        }
    }
    pub(super) async fn request(
        &self,
        operation: InboundCommand,
        until: tokio::time::Instant,
    ) -> Result<InboundReply> {
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
        {
            let _ = (operation, until);
            Err(StoreError::Unsupported)
        }
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        {
            let (response, receive) = oneshot::channel();
            let request = DebitRequest {
                until: until.into_std(),
                operation,
                response,
                asked: Instant::now(),
            };
            let sender = self.owner.sender().ok_or(StoreError::Io)?;
            tokio::time::timeout_at(until, sender.send(request))
                .await
                .map_err(|_| StoreError::Timeout)?
                .map_err(|_| StoreError::Io)?;
            tokio::time::timeout_at(until, receive)
                .await
                .map_err(|_| StoreError::Timeout)?
                .map_err(|_| StoreError::Io)?
        }
    }
    pub fn weak(&self) -> WeakBudget {
        WeakBudget {
            #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
            owner: std::sync::Arc::downgrade(&self.owner),
            #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
            sources: self.sources.clone(),
            #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
            view: self.view.clone(),
        }
    }
}
#[cfg(feature = "host")]
#[derive(Clone)]
pub(super) struct WeakBudget {
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    owner: std::sync::Weak<OwnerHandle>,
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    sources: std::sync::Arc<Sources>,
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    view: OwnerView,
}
#[cfg(feature = "host")]
impl WeakBudget {
    pub async fn request(
        &self,
        operation: InboundCommand,
        until: tokio::time::Instant,
    ) -> Result<InboundReply> {
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
        {
            let _ = (operation, until);
            Err(StoreError::Unsupported)
        }
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        {
            let (response, receive) = oneshot::channel();
            {
                let owner = self.owner.upgrade().ok_or(StoreError::Io)?;
                let sender = owner.sender().ok_or(StoreError::Io)?;
                tokio::time::timeout_at(
                    until,
                    sender.send(DebitRequest {
                        until: until.into_std(),
                        operation,
                        response,
                        asked: Instant::now(),
                    }),
                )
                .await
                .map_err(|_| StoreError::Timeout)?
                .map_err(|_| StoreError::Io)?;
            }
            tokio::time::timeout_at(until, receive)
                .await
                .map_err(|_| StoreError::Timeout)?
                .map_err(|_| StoreError::Io)?
        }
    }
    pub fn upgrade(&self) -> Result<Budget> {
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
        {
            Err(StoreError::Unsupported)
        }
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        {
            self.owner
                .upgrade()
                .map(|owner| Budget {
                    owner,
                    sources: self.sources.clone(),
                    view: self.view.clone(),
                })
                .ok_or(StoreError::Io)
        }
    }
    #[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
    pub fn belongs_to(&self, owner: &Budget) -> bool {
        self.owner
            .upgrade()
            .is_some_and(|candidate| Arc::ptr_eq(&candidate, &owner.owner))
    }
}

#[cfg(feature = "host")]
pub(super) async fn open(
    root: PathBuf,
    channel: ExperimentalStoreChannel,
    until: tokio::time::Instant,
) -> Result<(DeviceIdentity, [u8; 16], Budget)> {
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = (root, channel, until);
        Err(StoreError::Unsupported)
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        open_with_fault(root, channel, until, Fault::default()).await
    }
    #[cfg(target_os = "windows")]
    {
        windows::open(root, channel, until).await
    }
}

/// The store's identity and nothing else of it, for a host that is not hosting over LAN. It
/// is read, or made in a directory that holds nothing, by the step every open of the store
/// begins with, which checks both role documents against the key. Neither role's lock is
/// taken and no owner thread is left behind. Reading waits for the disk, so it runs away from
/// the calling thread and is waited for no later than `until`.
#[cfg(feature = "host")]
pub(super) async fn open_identity(
    root: PathBuf,
    channel: ExperimentalStoreChannel,
    until: tokio::time::Instant,
) -> Result<DeviceIdentity> {
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = (root, channel, until);
        Err(StoreError::Unsupported)
    }
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    {
        let deadline = until.into_std();
        let read = tokio::task::spawn_blocking(move || {
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            let identity = identity_only(&root, channel, deadline);
            #[cfg(target_os = "windows")]
            let identity = windows::identity_only(&root, channel, deadline);
            identity
        });
        match tokio::time::timeout_at(until, read).await {
            Ok(Ok(identity)) => identity,
            // The read ended without an answer.
            Ok(Err(_)) => Err(StoreError::Io),
            Err(_) => Err(StoreError::Timeout),
        }
    }
}

#[cfg(feature = "host")]
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
const RUNTIME_CHECKPOINT: Duration = Duration::from_secs(300);
#[cfg(feature = "host")]
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
const RUNTIME_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

/// Periodically asks the inbound store actor to persist accrued host runtime while debits exist,
/// exiting as soon as the last strong [`Budget`] owner handle is dropped.
#[cfg(feature = "host")]
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn spawn_runtime_checkpoint(ticker: std::sync::Weak<OwnerHandle>) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(RUNTIME_CHECKPOINT);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval.tick().await;
        loop {
            interval.tick().await;
            let deadline = tokio::time::Instant::now() + RUNTIME_FLUSH_TIMEOUT;
            let (response, receive) = oneshot::channel();
            {
                let Some(owner) = ticker.upgrade() else {
                    break;
                };
                let Some(sender) = owner.sender() else {
                    break;
                };
                let request = DebitRequest {
                    until: deadline.into_std(),
                    operation: InboundCommand::CheckpointRuntime,
                    response,
                    asked: Instant::now(),
                };
                if tokio::time::timeout_at(deadline, sender.send(request))
                    .await
                    .is_err()
                {
                    continue;
                }
            }
            let _ = tokio::time::timeout_at(deadline, receive).await;
        }
    });
}

#[cfg(feature = "host")]
#[cfg(any(target_os = "macos", target_os = "linux"))]
async fn open_with_fault(
    root: PathBuf,
    channel: ExperimentalStoreChannel,
    until: tokio::time::Instant,
    fault: Fault,
) -> Result<(DeviceIdentity, [u8; 16], Budget)> {
    static OWNERS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    let permit = OWNERS
        .get_or_init(|| Arc::new(Semaphore::new(4)))
        .clone()
        .try_acquire_owned()
        .map_err(|_| StoreError::Busy)?;
    let (send, mut receive) = mpsc::channel::<DebitRequest>(8);
    let (ready, opened) = oneshot::channel();
    let view = OwnerView::default();
    let known = view.clone();
    let lifecycle = OwnerLifecycle::new();
    let thread_lifecycle = lifecycle.clone();
    std::thread::Builder::new()
        .name("rdx-lan-store".into())
        .spawn(move || {
            let _finish = FinishGuard(thread_lifecycle.clone());
            let _permit = permit;
            let mut owner = match Owner::open(&root, channel, until.into_std()) {
                Ok(owner) => owner,
                Err(error) => {
                    let _ = ready.send(Err(error));
                    return;
                }
            };
            owner.fault = fault;
            known.set(owner.known());
            if ready
                .send(Ok((owner.identity.clone(), owner.instance)))
                .is_err()
            {
                return;
            }
            while let Some(request) = receive.blocking_recv() {
                if request.response.is_closed() {
                    continue;
                }
                thread_lifecycle.set_executing();
                let (command, began) = (request.operation.name(), Instant::now());
                let result = owner.execute(request.operation, request.until);
                note_if_slow(command, request.asked, began);
                // Before the answer, which may hand the peer a receipt it goes on to prove.
                known.set(owner.known());
                let _ = request.response.send(result);
                thread_lifecycle.set_idle();
            }
            if thread_lifecycle.begin_flush() {
                let _ = owner.flush_runtime(Instant::now() + RUNTIME_FLUSH_TIMEOUT);
            }
        })
        .map_err(|_| StoreError::Io)?;
    let (identity, instance) = tokio::time::timeout_at(until, opened)
        .await
        .map_err(|_| StoreError::Timeout)?
        .map_err(|_| StoreError::Io)??;
    Ok((
        identity,
        instance,
        Budget::from_owner(send, lifecycle, view),
    ))
}

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "linux"))]
use backend::*;
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "linux"))]
mod backend {
    use super::documents::{Debit, IdentityDocument, Inbound, OutboundDocument};
    use super::*;
    use ring::{rand::SystemRandom, signature::Ed25519KeyPair};
    use std::{fs::File, path::Path};
    use zeroize::Zeroizing;
    const LIMIT: usize = 1024 * 1024;
    const IDENTITY_LIMIT: usize = 16 * 1024;

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ReservedOutbound {
        schema: u8,
        channel: ExperimentalStoreChannel,
        public_key: Vec<u8>,
        reserved_empty: bool,
    }

    #[cfg(all(feature = "host", not(target_os = "ios")))]
    enum State {
        Ready(Inbound),
        Uncertain { before: Inbound, intended: Inbound },
        Poisoned,
    }
    #[cfg(all(feature = "host", not(target_os = "ios")))]
    pub(super) struct Owner {
        directory: Directory,
        _lease: File,
        pub(super) identity: DeviceIdentity,
        pub(super) instance: [u8; 16],
        channel: ExperimentalStoreChannel,
        baseline_runtime: u64,
        baseline_clock: Instant,
        state: State,
        leases: super::super::session::lease::Registry,
        pub(super) fault: Fault,
        invitation: Option<(super::super::PairingWindow, Option<RepairGrant>)>,
        prepared_deadlines: std::collections::HashMap<[u8; 16], Instant>,
        #[cfg(test)]
        pub(super) test_elapsed: Option<Duration>,
    }
    #[cfg(all(feature = "host", not(target_os = "ios")))]
    impl Owner {
        pub(super) fn open(
            root: &Path,
            channel: ExperimentalStoreChannel,
            until: Instant,
        ) -> Result<Self> {
            let (directory, identity) = bootstrap(root, channel, until)?;
            let lease = directory.lock("inbound.lock", until)?;
            directory.remove_stale_temporaries("inbound")?;
            migrate_inbound(&directory, channel, identity.public_key())?;
            let snapshot = read_inbound(&directory, channel, identity.public_key())?;
            directory.resync("inbound.json")?;
            if Instant::now() >= until {
                return Err(StoreError::Timeout);
            }
            Ok(Self {
                directory,
                _lease: lease,
                identity,
                instance: random_id()?,
                channel,
                baseline_runtime: snapshot.runtime_seconds,
                baseline_clock: Instant::now(),
                state: State::Ready(snapshot),
                leases: Default::default(),
                fault: Fault::default(),
                invitation: None,
                prepared_deadlines: Default::default(),
                #[cfg(test)]
                test_elapsed: None,
            })
        }
        fn runtime(&self) -> Result<u64> {
            let elapsed = Instant::now()
                .checked_duration_since(self.baseline_clock)
                .ok_or(StoreError::Corrupt)?;
            #[cfg(test)]
            let elapsed = self.test_elapsed.unwrap_or(elapsed);
            self.baseline_runtime
                .checked_add(elapsed.as_secs())
                .ok_or(StoreError::Corrupt)
        }
        /// What [`super::OwnerView`] holds for the state this owner is in.
        pub(super) fn known(&self) -> Option<super::Known> {
            let invitation = self.invitation.as_ref().map(|(window, _)| window);
            match &self.state {
                State::Ready(document) => Some(super::known([document], invitation)),
                State::Uncertain { before, intended } => {
                    Some(super::known([before, intended], invitation))
                }
                State::Poisoned => None,
            }
        }
        fn reconcile(&mut self) -> Result<Inbound> {
            let actual =
                match read_inbound(&self.directory, self.channel, self.identity.public_key()) {
                    Ok(actual) => actual,
                    Err(error) => {
                        self.leases.cancel_all();
                        return Err(error);
                    }
                };
            let explainable = match &self.state {
                State::Ready(previous) => actual == *previous,
                State::Uncertain { before, intended } => actual == *before || actual == *intended,
                State::Poisoned => false,
            };
            if !explainable || actual.runtime_seconds > self.runtime()? {
                self.leases.cancel_all();
                self.state = State::Poisoned;
                return Err(StoreError::Corrupt);
            }
            // Only a write that did not finish may have left the document unflushed. A ready
            // state is durable already: a write sets it only once its file was flushed
            // before the rename and the directory after it, and opening the store, or
            // reconciling an unfinished write, sets it only after flushing both here. A
            // document equal to that durable one is what a crash would leave too.
            if matches!(self.state, State::Uncertain { .. }) {
                self.directory.resync("inbound.json")?;
            }
            self.prepared_deadlines.retain(|txn, _| {
                actual
                    .records
                    .iter()
                    .any(|r| !r.approved() && r.receipt().tuple.transaction == *txn)
            });
            self.state = State::Ready(actual.clone());
            Ok(actual)
        }
        fn reconcile_until(&mut self, _until: Instant) -> Result<Inbound> {
            self.reconcile()
        }
        pub(super) fn flush_runtime(&mut self, until: Instant) -> Result<()> {
            deadline(until)?;
            let runtime = self.runtime()?;
            match &self.state {
                State::Ready(document)
                    if document.debits.is_empty() || runtime <= document.runtime_seconds =>
                {
                    return Ok(());
                }
                State::Poisoned => return Ok(()),
                _ => {}
            }
            let current = self.reconcile()?;
            if let Some(next) = current.advanced_runtime(runtime)? {
                self.commit(current, next, until, "local")?;
            }
            Ok(())
        }
        pub(super) fn charge(&mut self, until: Instant) -> Result<()> {
            if Instant::now() >= until {
                return Err(StoreError::Timeout);
            }
            let current = self.reconcile()?;
            let runtime = self.runtime()?;
            let next = match current.charged(runtime, random_id()?) {
                Ok(next) => next,
                Err(StoreError::Exhausted) => {
                    if let Some(advanced) = current.advanced_runtime(runtime)? {
                        let _ = self.commit(current, advanced, until, "local");
                    }
                    return Err(StoreError::Exhausted);
                }
                Err(error) => return Err(error),
            };
            let bytes = encode(&next)?;
            if Instant::now() >= until {
                return Err(StoreError::Timeout);
            }
            self.state = State::Uncertain {
                before: current,
                intended: next.clone(),
            };
            self.directory
                .publish("inbound.json", &bytes, true, &mut self.fault)?;
            self.state = State::Ready(next);
            if Instant::now() >= until {
                return Err(StoreError::Timeout);
            }
            Ok(())
        }
        #[cfg(test)]
        pub(super) fn snapshot(&self) -> Result<Inbound> {
            read_inbound(&self.directory, self.channel, self.identity.public_key())
        }
    }
    fn bootstrap(
        root: &Path,
        channel: ExperimentalStoreChannel,
        until: Instant,
    ) -> Result<(Directory, DeviceIdentity)> {
        let directory = Directory::open(root)?;
        directory.inventory()?;
        let identity_lock = directory.lock("identity.lock", until)?;
        directory.inventory()?;
        let identity = match directory.read("identity.json", IDENTITY_LIMIT)? {
            Some(bytes) => {
                let bytes = Zeroizing::new(bytes);
                let document: IdentityDocument =
                    serde_json::from_slice(&bytes).map_err(|_| StoreError::Corrupt)?;
                let identity = document.identity(channel)?;
                directory.remove_stale_temporaries("identity")?;
                identity
            }
            None => {
                // Any partial bootstrap is preserved for explicit repair, never regenerated.
                if directory.file("inbound.json")?.is_some()
                    || directory.file("outbound.json")?.is_some()
                    || directory.file("inbound.lock")?.is_some()
                    || directory.file("outbound.lock")?.is_some()
                {
                    return Err(StoreError::Corrupt);
                }
                // Unpublished identity bytes must also prevent a new identity.
                directory.require_pristine_bootstrap()?;
                let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
                    .map_err(|_| StoreError::Io)?;
                let identity =
                    DeviceIdentity::from_pkcs8(pkcs8.as_ref()).map_err(|_| StoreError::Corrupt)?;
                let document = IdentityDocument {
                    schema: 1,
                    channel,
                    public_key: identity.public_key().to_vec(),
                    pkcs8: pkcs8.as_ref().to_vec(),
                };
                let inbound = Inbound::empty(channel, identity.public_key());
                let outbound = ReservedOutbound {
                    schema: 1,
                    channel,
                    public_key: identity.public_key().to_vec(),
                    reserved_empty: true,
                };
                let mut fault = Fault::default();
                directory.publish("inbound.json", &encode(&inbound)?, false, &mut fault)?;
                directory.publish("outbound.json", &encode(&outbound)?, false, &mut fault)?;
                directory.publish("identity.json", &encode(&document)?, false, &mut fault)?;
                identity
            }
        };
        validate_other(&directory, channel, identity.public_key())?;
        directory.resync("identity.json")?;

        drop(identity_lock);
        Ok((directory, identity))
    }
    /// The identity alone, as `bootstrap` reads or makes it. The directory is let go of, and
    /// with it everything a role's owner would go on holding.
    #[cfg(all(feature = "host", not(target_os = "ios")))]
    pub(super) fn identity_only(
        root: &Path,
        channel: ExperimentalStoreChannel,
        until: Instant,
    ) -> Result<DeviceIdentity> {
        bootstrap(root, channel, until).map(|(_, identity)| identity)
    }
    /// The store's folder and its one identity, read without taking a lock or creating
    /// anything, the folder held to the rule every opening holds it to. None where there is
    /// no store. Documents are replaced by atomic rename, so each read observes one published
    /// revision.
    #[cfg(not(target_os = "ios"))]
    fn read_identity_unlocked(
        root: &Path,
        channel: ExperimentalStoreChannel,
    ) -> Result<Option<(Directory, DeviceIdentity)>> {
        match std::fs::symlink_metadata(root) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(StoreError::Io),
            Ok(_) => (),
        }
        let directory = Directory::open(root)?;
        let Some(bytes) = directory.read("identity.json", IDENTITY_LIMIT)? else {
            return Ok(None);
        };
        let bytes = Zeroizing::new(bytes);
        let document: IdentityDocument =
            serde_json::from_slice(&bytes).map_err(|_| StoreError::Corrupt)?;
        let identity = document.identity(channel)?;
        Ok(Some((directory, identity)))
    }
    /// Reads both role documents without taking an owner lock or creating anything.
    /// Only a desktop's `rdx devices` reads it.
    #[cfg(all(feature = "host-config", not(target_os = "ios")))]
    pub(super) fn read_snapshot(
        root: &Path,
        channel: ExperimentalStoreChannel,
    ) -> Result<Option<Snapshot>> {
        let Some((directory, identity)) = read_identity_unlocked(root, channel)? else {
            return Ok(None);
        };
        let read = |name| directory.read(name, LIMIT)?.ok_or(StoreError::Corrupt);
        let inbound = parse_inbound(&read("inbound.json")?, channel, identity.public_key())?;
        let outbound = parse_outbound(&read("outbound.json")?, channel, identity.public_key())?;
        Ok(Some(Snapshot {
            own_key: identity.public_key().to_vec(),
            inbound_peers: inbound.peers,
            inbound_records: inbound.records,
            outbound_peers: outbound.peers,
            outbound_records: outbound.records,
        }))
    }
    /// The store's own public key and the viewer role's document, read without taking a lock
    /// or creating anything, as [`read_snapshot`] reads it. None where there is no store.
    #[cfg(not(target_os = "ios"))]
    pub(super) fn read_outbound(
        root: &Path,
        channel: ExperimentalStoreChannel,
    ) -> Result<Option<([u8; 44], OutboundDocument)>> {
        let Some((directory, identity)) = read_identity_unlocked(root, channel)? else {
            return Ok(None);
        };
        let bytes = directory
            .read("outbound.json", LIMIT)?
            .ok_or(StoreError::Corrupt)?;
        let outbound = parse_outbound(&bytes, channel, identity.public_key())?;
        Ok(Some((*identity.public_key(), outbound)))
    }
    #[cfg(all(feature = "host-config", not(target_os = "ios")))]
    fn read_inbound(
        directory: &Directory,
        channel: ExperimentalStoreChannel,
        key: &[u8],
    ) -> Result<Inbound> {
        let bytes = directory
            .read("inbound.json", LIMIT)?
            .ok_or(StoreError::Corrupt)?;
        let inbound: Inbound = serde_json::from_slice(&bytes).map_err(|_| StoreError::Corrupt)?;
        inbound.validate(channel, key)?;
        Ok(inbound)
    }
    #[cfg(all(feature = "host-config", not(target_os = "ios")))]
    pub(super) struct InboundAdminOwner {
        directory: Directory,
        _lease: File,
        identity: DeviceIdentity,
        channel: ExperimentalStoreChannel,
        current: Inbound,
    }
    #[cfg(all(feature = "host-config", not(target_os = "ios")))]
    impl InboundAdminOwner {
        pub(super) fn open(
            root: &Path,
            channel: ExperimentalStoreChannel,
            until: Instant,
        ) -> Result<Self> {
            let (directory, identity) = bootstrap(root, channel, until)?;
            let lease = directory.lock("inbound.lock", until)?;
            directory.remove_stale_temporaries("inbound")?;
            migrate_inbound(&directory, channel, identity.public_key())?;
            let current = read_inbound(&directory, channel, identity.public_key())?;
            directory.resync("inbound.json")?;
            deadline(until)?;
            Ok(Self {
                directory,
                _lease: lease,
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
            let bytes = encode(&next)?;
            deadline(until)?;
            self.directory
                .publish("inbound.json", &bytes, true, &mut Fault::default())?;
            self.current = next;
            deadline(until)
        }
        pub(super) fn revoke(
            &mut self,
            peer: &[u8; 44],
            expected: u64,
            until: Instant,
        ) -> Result<u64> {
            deadline(until)?;
            let key = Key::new(peer);
            let mut next = self.current.clone();
            let (generation, _) = revoke(&mut next.peers, &key, expected, false)?;
            next.records.retain(|r| r.receipt().tuple.helper_key != key);
            self.commit(next, until)?;
            Ok(generation)
        }
        pub(super) fn reset_starts(&mut self, until: Instant) -> Result<()> {
            deadline(until)?;
            if self.current.debits.is_empty() {
                return Ok(());
            }
            let next = self.current.starts_reset(self.current.runtime_seconds)?;
            self.commit(next, until)
        }
    }
    fn encode(value: &impl Serialize) -> Result<Zeroizing<Vec<u8>>> {
        let bytes = Zeroizing::new(serde_json::to_vec(value).map_err(|_| StoreError::Corrupt)?);
        if bytes.len() > LIMIT {
            return Err(StoreError::Corrupt);
        }
        Ok(bytes)
    }

    include!("store/durable.rs");
}
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    all(target_os = "windows", feature = "host")
))]
fn random_id() -> Result<[u8; 16]> {
    super::random().map_err(|_| StoreError::Io)
}
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "linux"))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    BeforePublish,
    AfterRename,
}
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "linux"))]
#[derive(Default)]
struct Fault {
    #[cfg(test)]
    action: Option<Box<dyn FnMut(Phase) -> Result<()> + Send>>,
    transition: Option<&'static str>,
}
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "linux"))]
impl Fault {
    fn at(&mut self, phase: Phase) -> Result<()> {
        if let Some(point) = self.transition {
            backend::transition_fault(point, phase)?;
        }
        #[cfg(test)]
        if let Some(action) = &mut self.action {
            return action(phase);
        }
        let _ = phase;
        Ok(())
    }
}

/// The store's connection slots: four sources, one connection each.
#[cfg(feature = "host")]
#[derive(Default)]
pub(super) struct Sources {
    held: std::sync::Mutex<std::collections::HashSet<std::net::IpAddr>>,
    /// Woken whenever a slot is given back.
    freed: tokio::sync::Notify,
}
#[cfg(feature = "host")]
pub(super) struct DurableSlot {
    sources: std::sync::Arc<Sources>,
    source: std::net::IpAddr,
}
#[cfg(feature = "host")]
impl Drop for DurableSlot {
    fn drop(&mut self) {
        if let Ok(mut held) = self.sources.held.lock() {
            held.remove(&self.source);
        }
        self.sources.freed.notify_waiters();
    }
}
#[cfg(feature = "host")]
impl Budget {
    pub fn connection(&self, source: std::net::IpAddr) -> Result<DurableSlot> {
        let mut held = self.sources.held.lock().map_err(|_| StoreError::Busy)?;
        if held.len() >= 4 || !held.insert(source) {
            return Err(StoreError::Busy);
        }
        Ok(DurableSlot {
            sources: self.sources.clone(),
            source,
        })
    }
    /// [`Self::connection`], waiting until no later than `until` for one that another
    /// connection gives back. Nothing is held while it waits, so a wait that is dropped gives
    /// nothing back. Busy where none came free in time.
    pub async fn connection_by(
        &self,
        source: std::net::IpAddr,
        until: tokio::time::Instant,
    ) -> Result<DurableSlot> {
        loop {
            // Registered before the slots are looked at, so a slot given back in between
            // still wakes this.
            let freed = self.sources.freed.notified();
            let mut freed = std::pin::pin!(freed);
            freed.as_mut().enable();
            match self.connection(source) {
                Err(StoreError::Busy) => (),
                taken => return taken,
            }
            let waited = tokio::time::timeout_at(until, freed).await;
            waited.map_err(|_| StoreError::Busy)?;
        }
    }
}
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "windows"
))]
struct OutboundRequest {
    until: Instant,
    operation: OutboundCommand,
    response: oneshot::Sender<Result<OutboundReply>>,
}
#[derive(Clone)]
pub(super) struct Outbound(
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "linux",
        target_os = "windows"
    ))]
    mpsc::Sender<OutboundRequest>,
);
#[derive(Clone)]
pub(super) struct WeakOutbound(
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "linux",
        target_os = "windows"
    ))]
    mpsc::WeakSender<OutboundRequest>,
);
impl WeakOutbound {
    pub async fn request(
        &self,
        operation: OutboundCommand,
        until: tokio::time::Instant,
    ) -> Result<OutboundReply> {
        #[cfg(not(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "linux",
            target_os = "windows"
        )))]
        {
            let _ = (operation, until);
            Err(StoreError::Unsupported)
        }
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "linux",
            target_os = "windows"
        ))]
        {
            let (response, receive) = oneshot::channel();
            {
                let sender = self.0.upgrade().ok_or(StoreError::Io)?;
                tokio::time::timeout_at(
                    until,
                    sender.send(OutboundRequest {
                        until: until.into_std(),
                        operation,
                        response,
                    }),
                )
                .await
                .map_err(|_| StoreError::Timeout)?
                .map_err(|_| StoreError::Io)?;
            }
            tokio::time::timeout_at(until, receive)
                .await
                .map_err(|_| StoreError::Timeout)?
                .map_err(|_| StoreError::Io)?
        }
    }
    pub fn upgrade(&self) -> Result<Outbound> {
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "linux",
            target_os = "windows"
        ))]
        {
            self.0.upgrade().map(Outbound).ok_or(StoreError::Io)
        }
        #[cfg(not(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "linux",
            target_os = "windows"
        )))]
        {
            Err(StoreError::Unsupported)
        }
    }
}
impl Outbound {
    pub fn weak(&self) -> WeakOutbound {
        WeakOutbound(
            #[cfg(any(
                target_os = "macos",
                target_os = "ios",
                target_os = "linux",
                target_os = "windows"
            ))]
            self.0.downgrade(),
        )
    }
    pub async fn request(
        &self,
        operation: OutboundCommand,
        until: tokio::time::Instant,
    ) -> Result<OutboundReply> {
        #[cfg(not(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "linux",
            target_os = "windows"
        )))]
        {
            let _ = (operation, until);
            Err(StoreError::Unsupported)
        }
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "linux",
            target_os = "windows"
        ))]
        {
            let (response, receive) = oneshot::channel();
            tokio::time::timeout_at(
                until,
                self.0.send(OutboundRequest {
                    until: until.into_std(),
                    operation,
                    response,
                }),
            )
            .await
            .map_err(|_| StoreError::Timeout)?
            .map_err(|_| StoreError::Io)?;
            tokio::time::timeout_at(until, receive)
                .await
                .map_err(|_| StoreError::Timeout)?
                .map_err(|_| StoreError::Io)?
        }
    }
}
/// Opens the outbound role under `root`. Another holder of the role is waited for until
/// `until`, or refused at once (`contention`).
pub(super) async fn open_outbound(
    root: PathBuf,
    channel: ExperimentalStoreChannel,
    until: tokio::time::Instant,
    contention: Contention,
) -> Result<(DeviceIdentity, Outbound)> {
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "linux",
        target_os = "windows"
    )))]
    {
        let _ = (root, channel, until, contention);
        Err(StoreError::Unsupported)
    }
    #[cfg(target_os = "windows")]
    {
        windows::open_outbound(root, channel, until, contention).await
    }
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "linux"))]
    {
        static OWNERS: OnceLock<Arc<Semaphore>> = OnceLock::new();
        let permit = OWNERS
            .get_or_init(|| Arc::new(Semaphore::new(4)))
            .clone()
            .try_acquire_owned()
            .map_err(|_| StoreError::Busy)?;
        let (send, mut receive) = mpsc::channel::<OutboundRequest>(8);
        let (ready, opened) = oneshot::channel();
        std::thread::Builder::new()
            .name("rdx-lan-outbound".into())
            .spawn(move || {
                let _permit = permit;
                let opened = OutboundOwner::open(&root, channel, until.into_std(), contention);
                let mut owner = match opened {
                    Ok(o) => o,
                    Err(e) => {
                        let _ = ready.send(Err(e));
                        return;
                    }
                };
                if ready.send(Ok(owner.identity.clone())).is_err() {
                    return;
                }
                while let Some(request) = receive.blocking_recv() {
                    if request.response.is_closed() {
                        continue;
                    }
                    let result = owner.execute(request.operation, request.until);
                    let _ = request.response.send(result);
                }
            })
            .map_err(|_| StoreError::Io)?;
        let identity = tokio::time::timeout_at(until, opened)
            .await
            .map_err(|_| StoreError::Timeout)?
            .map_err(|_| StoreError::Io)??;
        Ok((identity, Outbound(send)))
    }
}

/// Offline administrative handle to the inbound (host) pairing store for revoking a pairing
/// or resetting daily pairing starts while no host owns the store. Holds no listening,
/// enrollment, or session-admission capability.
#[cfg(feature = "host-config")]
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub(in crate::lan) struct InboundAdmin {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    owner: backend::InboundAdminOwner,
    #[cfg(target_os = "windows")]
    owner: windows::InboundAdminOwner,
    root: PathBuf,
    channel: ExperimentalStoreChannel,
}

#[cfg(feature = "host-config")]
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
impl InboundAdmin {
    pub(in crate::lan) async fn open(
        root: PathBuf,
        channel: ExperimentalStoreChannel,
        until: tokio::time::Instant,
    ) -> Result<Self> {
        let open_root = root.clone();
        let deadline = until.into_std();
        let opened = tokio::task::spawn_blocking(move || {
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            let owner = backend::InboundAdminOwner::open(&open_root, channel, deadline);
            #[cfg(target_os = "windows")]
            let owner = windows::InboundAdminOwner::open(&open_root, channel, deadline);
            owner
        });
        let owner = tokio::time::timeout_at(until, opened)
            .await
            .map_err(|_| StoreError::Timeout)?
            .map_err(|_| StoreError::Io)??;
        Ok(Self {
            owner,
            root,
            channel,
        })
    }

    pub(in crate::lan) async fn revoke(
        mut self,
        peer: &[u8; 44],
        expected_generation: u64,
        until: tokio::time::Instant,
    ) -> Result<u64> {
        let key = *peer;
        let deadline = until.into_std();
        let revoked = tokio::task::spawn_blocking(move || {
            let generation = self.owner.revoke(&key, expected_generation, deadline)?;
            Ok::<_, StoreError>((self, generation))
        });
        let (admin, generation) = tokio::time::timeout_at(until, revoked)
            .await
            .map_err(|_| StoreError::Timeout)?
            .map_err(|_| StoreError::Io)??;
        if let Some(names) = super::viewer_names::Sidecar::beside(&admin.root, admin.channel) {
            let id = super::pairings::device_id(peer);
            // Keep the inbound role lock held until the sidecar update settles so a host
            // started immediately after cannot race with a stale viewer-names read.
            let forgetting = tokio::task::spawn_blocking(move || {
                let _owner = admin.owner;
                let _ = names.forget(&id);
            });
            let _ = tokio::time::timeout_at(until, forgetting).await;
        }
        Ok(generation)
    }

    pub(in crate::lan) async fn reset_starts(mut self, until: tokio::time::Instant) -> Result<()> {
        let deadline = until.into_std();
        let reset = tokio::task::spawn_blocking(move || self.owner.reset_starts(deadline));
        tokio::time::timeout_at(until, reset)
            .await
            .map_err(|_| StoreError::Timeout)?
            .map_err(|_| StoreError::Io)?
    }
}

/// Both role documents from one read-only observation of the protected store.
#[cfg(feature = "host-config")]
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub(in crate::lan) struct Snapshot {
    /// The public key of the store's one identity, which this computer's host and its
    /// viewer both present.
    pub own_key: Vec<u8>,
    pub inbound_peers: Vec<Peer>,
    pub inbound_records: Vec<InboundRecord>,
    pub outbound_peers: Vec<Peer>,
    pub outbound_records: Vec<OutboundRecord>,
}

/// Reads both role documents without taking an owner lock or creating anything.
#[cfg(feature = "host-config")]
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(in crate::lan) fn snapshot(
    root: &std::path::Path,
    channel: ExperimentalStoreChannel,
) -> Result<Option<Snapshot>> {
    read_snapshot(root, channel)
}

/// Reads both role documents without taking an owner lock or creating anything.
#[cfg(feature = "host-config")]
#[cfg(target_os = "windows")]
pub(in crate::lan) fn snapshot(
    root: &std::path::Path,
    channel: ExperimentalStoreChannel,
) -> Result<Option<Snapshot>> {
    windows::read_snapshot(root, channel)
}

/// The store's own public key and the saved records of its viewer role under `root`, read
/// without taking a lock or creating anything. None where there is no store.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub(in crate::lan) fn outbound_records(
    root: &std::path::Path,
    channel: ExperimentalStoreChannel,
) -> Result<Option<([u8; 44], Vec<super::activation::model::OutboundRecord>)>> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let read = read_outbound(root, channel)?;
    #[cfg(target_os = "windows")]
    let read = windows::read_outbound(root, channel)?;
    Ok(read.map(|(own_key, document)| (own_key, document.records)))
}

/// The installed store location, without creating it.
#[cfg(feature = "host-config")]
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub(in crate::lan) fn installed_location() -> Result<(PathBuf, ExperimentalStoreChannel)> {
    let root = rdx_control::installed_lan_root().map_err(|_| StoreError::UnsafePath)?;
    Ok((root, installed_channel()?))
}

#[cfg(feature = "installed-paths")]
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub(in crate::lan) fn installed_channel() -> Result<ExperimentalStoreChannel> {
    match rdx_control::CHANNEL {
        "development" => Ok(ExperimentalStoreChannel::Development),
        "release" => Ok(ExperimentalStoreChannel::Release),
        _ => Err(StoreError::Corrupt),
    }
}

#[cfg(feature = "installed-paths")]
pub(super) fn installed_context() -> Result<(PathBuf, ExperimentalStoreChannel)> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let root = rdx_control::installed_lan_root().map_err(|_| StoreError::UnsafePath)?;
        let channel = installed_channel()?;
        Directory::create_installed(&root)?;
        Ok((root, channel))
    }
    #[cfg(target_os = "windows")]
    {
        let root = rdx_control::installed_lan_root().map_err(|_| StoreError::UnsafePath)?;
        let channel = installed_channel()?;
        windows::Directory::create_installed(&root)?;
        Ok((root, channel))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Err(StoreError::Unsupported)
    }
}

/// The store's folder in an app's own container, made where it is missing. An iOS app has no
/// installed location, and its home is its container: the app names the folder as
/// `.../Library/Application Support/RDX/<channel>/LAN`, and nothing here derives it from the
/// environment. A folder of any other shape, of another channel, or elsewhere in the
/// container (its Documents, Caches or tmp, which the system treats otherwise: Documents may
/// be shown to the person, Caches and tmp may be emptied) is refused before anything is
/// made. What is made is held to the rules of the installed
/// store: the three folders are the account's own with mode 0700, each parent's entry is
/// flushed, and the store then opens there only on APFS.
#[cfg(any(target_os = "ios", all(test, target_os = "macos")))]
pub(super) fn create_app_root(
    root: &std::path::Path,
    channel: ExperimentalStoreChannel,
) -> Result<()> {
    use std::path::Component;
    let channel = match channel {
        ExperimentalStoreChannel::Development => "development",
        ExperimentalStoreChannel::Release => "release",
    };
    if !root.is_absolute() {
        return Err(StoreError::UnsafePath);
    }
    let mut last = root.components().rev();
    for expected in ["LAN", channel, "RDX", "Application Support", "Library"] {
        if last.next() != Some(Component::Normal(expected.as_ref())) {
            return Err(StoreError::UnsafePath);
        }
    }
    Directory::create_installed(root)
}

/// As [`installed_context`], for a host, whose calling thread serves its connections.
/// Finding the store asks the system for the account's home, and making a directory that is
/// missing waits for the disk more than once. Both run away from the calling thread and are
/// waited for no later than `until`. A store that was not found by then is a timeout, as one
/// that did not open by then is, and may be asked for again.
#[cfg(feature = "host")]
pub(super) async fn installed_context_by(
    until: tokio::time::Instant,
) -> Result<(PathBuf, ExperimentalStoreChannel)> {
    let found = tokio::task::spawn_blocking(installed_context);
    match tokio::time::timeout_at(until, found).await {
        Ok(Ok(context)) => context,
        // The lookup ended without an answer.
        Ok(Err(_)) => Err(StoreError::Io),
        Err(_) => Err(StoreError::Timeout),
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "ios", target_os = "linux")))]
pub(super) fn test_root() -> PathBuf {
    std::env::var_os("RDX_LAN_TEST_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(if cfg!(any(target_os = "macos", target_os = "ios")) {
                "/private/tmp"
            } else {
                "/tmp"
            })
        })
}
