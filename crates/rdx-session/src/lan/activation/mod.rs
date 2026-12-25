//! Durable experimental pairing references. These never construct a Session.
pub(crate) mod model;
#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod process_tests;
pub(super) mod wire;
use super::{
    store, DeviceIdentity, ExchangeError, ExperimentalStoreChannel, PairingCode, StoreError,
    DEADLINE,
};
#[cfg(feature = "host")]
use super::{ExperimentalLanHost, PairingWindow};
use model::*;
pub use model::{PendingHandle, PendingPairing, RepairGrant, SavedPairing, SavedPairingState};
use std::{net::SocketAddr, path::PathBuf};
use tokio::{net::TcpStream, time::Instant};

#[cfg(feature = "host")]
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", target_os = "windows")),
    allow(dead_code)
)]
pub(super) enum InboundCommand {
    Charge,
    Invitation(PairingWindow, Option<RepairGrant>),
    CloseInvitation,
    Enrollment(Key),
    Prepare(wire::VerifiedKe3),
    Resume {
        tuple: Tuple,
        receipt: Option<Receipt>,
        actual_key: Key,
        activate: bool,
    },
    CheckPeer(Key, u64),
    Authorize(
        Receipt,
        std::sync::Arc<super::session::lease::Grant>,
        std::time::Instant,
    ),
    Revoke {
        key: Key,
        expected: u64,
        repair: bool,
    },
    /// The owner's reset of the daily start budget: forgives the starts counted so far.
    ResetStarts,
    /// Periodic checkpoint of accumulated host runtime while debits exist.
    CheckpointRuntime,
}
#[cfg(feature = "host")]
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
impl InboundCommand {
    /// What a host's own output calls the command, which names nothing it carries.
    pub(in crate::lan) fn name(&self) -> &'static str {
        match self {
            Self::Charge => "charge",
            Self::Invitation(..) => "invitation",
            Self::CloseInvitation => "close_invitation",
            Self::Enrollment(_) => "enrollment",
            Self::Prepare(_) => "prepare",
            Self::Resume { .. } => "resume",
            Self::CheckPeer(..) => "check_peer",
            Self::Authorize(..) => "authorize",
            Self::Revoke { .. } => "revoke",
            Self::ResetStarts => "reset_starts",
            Self::CheckpointRuntime => "checkpoint_runtime",
        }
    }
}
#[cfg(feature = "host")]
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", target_os = "windows")),
    allow(dead_code)
)]
pub(super) enum InboundReply {
    Unit,
    Enrollment {
        window: PairingWindow,
        generation: u64,
    },
    Receipt(Receipt),
    Resumed {
        receipt: Receipt,
        expires: Option<Instant>,
    },
    Revoked(u64, Option<RepairGrant>),
}
#[cfg_attr(
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "linux",
        target_os = "windows"
    )),
    allow(dead_code)
)]
pub(super) enum OutboundCommand {
    Generation(Key),
    Intent(wire::VerifiedServerFinish, SocketAddr),
    Receipt {
        handle: PendingHandle,
        verified: wire::VerifiedReceipt,
    },
    Approve {
        handle: PendingHandle,
        verified: wire::VerifiedActivationAck,
    },
    Pending,
    Saved,
    Route {
        handle: PendingHandle,
        receipt: Receipt,
        route: SocketAddr,
    },
    Get(PendingHandle),
    Current(Receipt),
    Authorize(
        Receipt,
        std::sync::Arc<super::session::lease::Grant>,
        std::time::Instant,
    ),
    Revoke {
        key: Key,
        expected: u64,
        repair: bool,
    },
    Cancel(PendingHandle),
}
#[cfg_attr(
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "linux",
        target_os = "windows"
    )),
    allow(dead_code)
)]
pub(super) enum OutboundReply {
    Unit,
    Generation(u64),
    Record(OutboundRecord),
    Pending(Vec<PendingPairing>),
    Saved(Vec<SavedPairing>),
    Revoked(u64, Option<RepairGrant>),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostHandled {
    Prepared,
    Recovered,
    Approved,
}

/// A reference to a locally persisted approval, requiring a live owner recheck.
#[derive(Clone)]
pub struct OutboundApproved {
    handle: PendingHandle,
    receipt: Receipt,
    owner: store::WeakOutbound,
}
impl OutboundApproved {
    pub fn handle(&self) -> PendingHandle {
        self.handle
    }
    pub fn peer_key(&self) -> &[u8] {
        &self.receipt.tuple.host_key.0
    }
    pub fn generation(&self) -> u64 {
        self.receipt.tuple.helper_generation
    }
    pub fn receipt_digest(&self) -> [u8; 32] {
        wire::digest_receipt(&self.receipt)
    }
    pub async fn check_current(&self, until: Instant) -> Result<(), StoreError> {
        self.owner
            .upgrade()?
            .request(OutboundCommand::Current(self.receipt.clone()), until)
            .await?;
        Ok(())
    }
}

pub struct ExperimentalLanHelper {
    pub(in crate::lan) identity: DeviceIdentity,
    pub(in crate::lan) owner: store::Outbound,
}
impl ExperimentalLanHelper {
    #[cfg(feature = "installed-paths")]
    pub async fn open_installed(until: Instant) -> Result<Self, StoreError> {
        let (root, channel) = store::installed_context()?;
        Self::open(root, channel, until).await
    }
    pub async fn open(
        root: PathBuf,
        channel: ExperimentalStoreChannel,
        until: Instant,
    ) -> Result<Self, StoreError> {
        let contention = store::Contention::Waits;
        let (identity, owner) = store::open_outbound(root, channel, until, contention).await?;
        Ok(Self { identity, owner })
    }
    /// [`Self::open`] that does not wait for another holder of the outbound role: where one
    /// holds it, in this process or another, this fails at once with [`StoreError::Busy`].
    /// `until` still bounds the rest of the opening, which waits for the disk.
    pub async fn open_unless_held(
        root: PathBuf,
        channel: ExperimentalStoreChannel,
        until: Instant,
    ) -> Result<Self, StoreError> {
        let contention = store::Contention::Refuses;
        let (identity, owner) = store::open_outbound(root, channel, until, contention).await?;
        Ok(Self { identity, owner })
    }
    /// [`Self::open`] for an iOS app, whose store's folder is its own to make: `root` is
    /// `.../Library/Application Support/RDX/<channel>/LAN` in the app's container, as the
    /// app names it. Its last three folders are made where they are missing, by the rules of
    /// the installed store on macOS, and a root of any other shape is refused.
    /// Making them waits for the disk, so it runs away from the calling thread and is waited
    /// for no later than `until`.
    #[cfg(target_os = "ios")]
    pub async fn open_in_app_container(
        root: PathBuf,
        channel: ExperimentalStoreChannel,
        until: Instant,
    ) -> Result<Self, StoreError> {
        let place = root.clone();
        let made = tokio::task::spawn_blocking(move || store::create_app_root(&place, channel));
        match tokio::time::timeout_at(until, made).await {
            Ok(Ok(made)) => made?,
            // Making the folders ended without an answer.
            Ok(Err(_)) => return Err(StoreError::Io),
            Err(_) => return Err(StoreError::Timeout),
        }
        Self::open(root, channel, until).await
    }
    pub fn public_key(&self) -> &[u8; 44] {
        self.identity.public_key()
    }
    pub async fn pair(
        &self,
        target: SocketAddr,
        code: PairingCode,
        until: Instant,
    ) -> Result<OutboundApproved, ExchangeError> {
        self.enroll_and_activate(target, code, None, until).await
    }
    /// [`Self::pair`] with the host a scanned invitation names: the TLS handshake pins
    /// `host_key`, with no trust on first use, and the host's hello must name
    /// `pairing_instance` before the OPAQUE exchange starts. A host that proves another key
    /// fails the handshake (`Transport`), and one that answers for another run of the host (its
    /// LAN instance, which every pairing window of the run carries) is `PeerMismatch`; neither
    /// is sent anything of the code, so neither spends one of its starts or leaves anything
    /// saved. The check is per run, not per window: a superseded window of the same run passes
    /// it, so the exchange goes on with that window's code and costs the run's current window a
    /// start.
    pub async fn pair_expecting(
        &self,
        target: SocketAddr,
        code: PairingCode,
        host_key: [u8; 44],
        pairing_instance: [u8; 16],
        until: Instant,
    ) -> Result<OutboundApproved, ExchangeError> {
        let expected = wire::Expected {
            host_key,
            pairing_instance,
        };
        self.enroll_and_activate(target, code, Some(expected), until)
            .await
    }
    async fn enroll_and_activate(
        &self,
        target: SocketAddr,
        code: PairingCode,
        expected: Option<wire::Expected>,
        until: Instant,
    ) -> Result<OutboundApproved, ExchangeError> {
        // Exactly one OPAQUE exchange. Network loss leaves a discoverable durable intent.
        let deadline = std::cmp::min(until, Instant::now() + DEADLINE);
        let enrolled = wire::enroll(self, target, code, expected, deadline);
        let record = tokio::time::timeout_at(deadline, enrolled)
            .await
            .map_err(|_| ExchangeError::Timeout)??;
        self.resume_with_dials(record.handle, target, until, 2)
            .await
    }
    pub async fn pending(&self, until: Instant) -> Result<Vec<PendingPairing>, StoreError> {
        match self.owner.request(OutboundCommand::Pending, until).await? {
            OutboundReply::Pending(p) => Ok(p),
            _ => Err(StoreError::Corrupt),
        }
    }
    /// Discovers all durable handles, including approval saved before a caller lost its result.
    pub async fn saved_pairings(&self, until: Instant) -> Result<Vec<SavedPairing>, StoreError> {
        match self.owner.request(OutboundCommand::Saved, until).await? {
            OutboundReply::Saved(records) => Ok(records),
            _ => Err(StoreError::Corrupt),
        }
    }
    pub async fn resume(
        &self,
        handle: PendingHandle,
        target: SocketAddr,
        until: Instant,
    ) -> Result<OutboundApproved, ExchangeError> {
        self.resume_with_dials(handle, target, until, 3).await
    }
    async fn resume_with_dials(
        &self,
        handle: PendingHandle,
        target: SocketAddr,
        until: Instant,
        dials: u8,
    ) -> Result<OutboundApproved, ExchangeError> {
        for _ in 0..dials {
            let record = self.record(handle, until).await?;
            let deadline = std::cmp::min(until, Instant::now() + DEADLINE);
            let result =
                tokio::time::timeout_at(deadline, wire::resume(self, &record, target, deadline))
                    .await
                    .map_err(|_| ExchangeError::Timeout)?;
            match result {
                Ok(Some(receipt)) => {
                    return Ok(OutboundApproved {
                        handle,
                        receipt,
                        owner: self.owner.weak(),
                    })
                }
                Ok(None) => {}
                Err(error) => return Err(error),
            }
        }
        Err(ExchangeError::Timeout)
    }
    pub(in crate::lan) async fn record(
        &self,
        handle: PendingHandle,
        until: Instant,
    ) -> Result<OutboundRecord, StoreError> {
        match self
            .owner
            .request(OutboundCommand::Get(handle), until)
            .await?
        {
            OutboundReply::Record(r) => Ok(r),
            _ => Err(StoreError::Corrupt),
        }
    }
    pub async fn cancel_pending(
        &self,
        handle: PendingHandle,
        until: Instant,
    ) -> Result<(), StoreError> {
        self.owner
            .request(OutboundCommand::Cancel(handle), until)
            .await?;
        Ok(())
    }
    pub async fn revoke(
        &self,
        peer: &[u8; 44],
        expected_generation: u64,
        until: Instant,
    ) -> Result<u64, StoreError> {
        match self
            .owner
            .request(
                OutboundCommand::Revoke {
                    key: Key::new(peer),
                    expected: expected_generation,
                    repair: false,
                },
                until,
            )
            .await?
        {
            OutboundReply::Revoked(g, _) => Ok(g),
            _ => Err(StoreError::Corrupt),
        }
    }
    pub async fn authorize_repair(
        &self,
        peer: &[u8; 44],
        expected_generation: u64,
        until: Instant,
    ) -> Result<RepairGrant, StoreError> {
        match self
            .owner
            .request(
                OutboundCommand::Revoke {
                    key: Key::new(peer),
                    expected: expected_generation,
                    repair: true,
                },
                until,
            )
            .await?
        {
            OutboundReply::Revoked(_, Some(g)) => Ok(g),
            _ => Err(StoreError::Corrupt),
        }
    }
}
#[cfg(feature = "host")]
impl ExperimentalLanHost {
    pub async fn open_repair_invitation(
        &self,
        code: PairingCode,
        grant: RepairGrant,
    ) -> Result<PairingWindow, ExchangeError> {
        self.open_durable_invitation(code, Some(grant), super::LIFETIME)
            .await
    }
    pub async fn revoke(
        &self,
        peer: &[u8; 44],
        expected_generation: u64,
        until: Instant,
    ) -> Result<u64, StoreError> {
        match self
            .budget
            .request(
                InboundCommand::Revoke {
                    key: Key::new(peer),
                    expected: expected_generation,
                    repair: false,
                },
                until,
            )
            .await?
        {
            InboundReply::Revoked(generation, _) => {
                #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
                self.forget_viewer_name(peer, until).await;
                Ok(generation)
            }
            _ => Err(StoreError::Corrupt),
        }
    }
    pub async fn authorize_repair(
        &self,
        peer: &[u8; 44],
        expected_generation: u64,
        until: Instant,
    ) -> Result<RepairGrant, StoreError> {
        match self
            .budget
            .request(
                InboundCommand::Revoke {
                    key: Key::new(peer),
                    expected: expected_generation,
                    repair: true,
                },
                until,
            )
            .await?
        {
            InboundReply::Revoked(_, Some(g)) => Ok(g),
            _ => Err(StoreError::Corrupt),
        }
    }
    pub async fn check_current(
        &self,
        peer: &[u8; 44],
        generation: u64,
        until: Instant,
    ) -> Result<(), StoreError> {
        self.budget
            .request(InboundCommand::CheckPeer(Key::new(peer), generation), until)
            .await?;
        Ok(())
    }
}

pub(super) fn boundary(point: &'static str) {
    #[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
    process_tests::boundary(point);
    let _ = point;
}
// The macOS and Linux stores ask this at every publish, for both roles. Elsewhere only a host
// does.
#[cfg(any(
    feature = "host",
    target_os = "macos",
    target_os = "ios",
    target_os = "linux"
))]
pub(super) fn fault(point: &'static str) -> Result<(), StoreError> {
    #[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
    {
        process_tests::fault(point)
    }
    #[cfg(not(all(test, any(target_os = "macos", target_os = "linux"))))]
    {
        let _ = point;
        Ok(())
    }
}
