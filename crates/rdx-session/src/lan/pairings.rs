//! Local inventory and revocation of saved LAN pairings for the installed channel.
//!
//! Listing reads a published snapshot and never takes an owner lock, so it works while a host
//! or viewer owns the store. Revocation needs the role's owner lock and therefore fails with
//! [`ForgetError::InUse`] while the owning host or viewer process is running; the CLI asks a
//! running host to revoke in its own store instead.
use super::activation::model::{InboundRecord, OutboundRecord, OutboundState, PeerState};
#[cfg(test)]
use super::ExperimentalLanHost;
use super::{store, viewer_names, ExperimentalLanHelper, ExperimentalStoreChannel, StoreError};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use tokio::time::Instant;

/// Hex digits of the peer key digest shown as a device id.
pub(in crate::lan) const ID_LENGTH: usize = 12;

/// Which side of the pairing this machine plays.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PairingRole {
    /// This machine hosts; the peer is a viewer allowed to control it.
    Host,
    /// This machine views; the peer is a host it can join.
    Viewer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairingStatus {
    /// Both sides completed approval; the peer connects without a code.
    Paired,
    /// A code exchange started but approval has not completed.
    Pending,
    /// Revoked on this machine. The peer cannot connect until it pairs again with a fresh code.
    Forgotten,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalPairing {
    role: PairingRole,
    peer_key: Vec<u8>,
    generation: u64,
    status: PairingStatus,
    route: Option<SocketAddr>,
    handle: Option<[u8; 16]>,
    has_own_key: bool,
}
impl LocalPairing {
    /// A short stable id derived from the peer's public key.
    pub fn id(&self) -> String {
        device_id(&self.peer_key)
    }
    /// The peer's public key, which identifies the pairing to its owning store.
    pub fn peer_key(&self) -> &[u8] {
        &self.peer_key
    }
    pub fn role(&self) -> PairingRole {
        self.role
    }
    pub fn status(&self) -> PairingStatus {
        self.status
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    /// The last address saved for a host this machine joins. Hosts do not store viewer addresses.
    pub fn route(&self) -> Option<SocketAddr> {
        self.route
    }
    /// The handle a viewer keeps a host it joins under, by which the viewer's owner names
    /// that saved computer to a terminal. None for a viewer that controls this machine, and
    /// for a host that has no saved record.
    pub fn handle(&self) -> Option<&[u8; 16]> {
        self.handle.as_ref()
    }
    /// Whether the peer presents this store's own key. A host and a viewer of one account
    /// share the store and its one identity, so a pairing between the two of them has it:
    /// the mark of a pairing this computer has with itself, where the address a host was
    /// saved at is a hint that goes stale. It is no proof of that. A second computer that
    /// was given a copy of the store (a moved home directory, a restored backup, a cloned
    /// disk) presents the same key, and only where such a host answers tells the two apart.
    pub fn has_own_key(&self) -> bool {
        self.has_own_key
    }
}

pub fn device_id(peer_key: &[u8]) -> String {
    Sha256::digest(peer_key)
        .iter()
        .flat_map(|byte| [byte >> 4, byte & 15])
        .take(ID_LENGTH)
        .map(|digit| char::from_digit(u32::from(digit), 16).unwrap_or('0'))
        .collect()
}

/// Whether `id` is one [`device_id`] makes.
pub(crate) fn is_device_id(id: &str) -> bool {
    id.len() == ID_LENGTH && id.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

/// Lists saved pairings for both roles. An absent store has no pairings.
pub fn installed_pairings() -> Result<Vec<LocalPairing>, StoreError> {
    let (root, channel) = store::installed_location()?;
    pairings_at(&root, channel)
}

/// Lists saved pairings in a store at `root` instead of the installed location, for isolated runs.
pub fn pairings_under(root: &Path) -> Result<Vec<LocalPairing>, StoreError> {
    pairings_at(root, store::installed_channel()?)
}

pub(in crate::lan) fn pairings_at(
    root: &Path,
    channel: ExperimentalStoreChannel,
) -> Result<Vec<LocalPairing>, StoreError> {
    let snapshot = store::snapshot(root, channel)?;
    Ok(snapshot.as_ref().map(pairings).unwrap_or_default())
}

/// The names that computers paired to control this one reported for themselves, by the id
/// their pairing is listed under. A host keeps them beside its store. Reading takes no lock
/// and creates nothing; no names saved, and a file this program did not write, read as none.
///
/// A name is what that computer said of itself: untrusted text that passed the rule for a
/// name, a label and never a way to choose a pairing. One may outlast its pairing until the
/// host next saves, so show a name only beside a pairing that is listed and not forgotten.
pub fn installed_viewer_names() -> BTreeMap<String, String> {
    store::installed_location()
        .map(|(root, _)| viewer_names::read_beside(&root))
        .unwrap_or_default()
}

/// Like [`installed_viewer_names`] for a store at `root` instead of the installed location.
/// Names are kept only beside a store laid out as the installed one is, in a directory
/// called `LAN`; any other has none.
pub fn viewer_names_under(root: &Path) -> BTreeMap<String, String> {
    viewer_names::read_beside(root)
}

fn pairings(snapshot: &store::Snapshot) -> Vec<LocalPairing> {
    let viewers = snapshot.inbound_peers.iter().map(|peer| {
        let mut records = snapshot.inbound_records.iter();
        let record = records.find(|record| record.receipt().tuple.helper_key == peer.key);
        LocalPairing {
            role: PairingRole::Host,
            peer_key: peer.key.0.clone(),
            generation: peer.generation,
            status: status(&peer.state, record.map(InboundRecord::approved)),
            route: None,
            handle: None,
            has_own_key: peer.key.0 == snapshot.own_key,
        }
    });
    let hosts = snapshot.outbound_peers.iter().map(|peer| {
        let mut records = snapshot.outbound_records.iter();
        let record = records.find(|record| record.state.tuple().host_key == peer.key);
        let is_approved =
            |record: &OutboundRecord| matches!(record.state, OutboundState::Approved(_));
        LocalPairing {
            role: PairingRole::Viewer,
            peer_key: peer.key.0.clone(),
            generation: peer.generation,
            status: status(&peer.state, record.map(is_approved)),
            route: record.map(|record| record.route),
            handle: record.map(|record| *record.handle.bytes()),
            has_own_key: peer.key.0 == snapshot.own_key,
        }
    });
    let mut all: Vec<_> = viewers.chain(hosts).collect();
    all.sort_by_cached_key(|pairing| (pairing.role, pairing.id()));
    all
}

fn status(state: &PeerState, approved: Option<bool>) -> PairingStatus {
    match (state, approved) {
        (PeerState::Paired, Some(true)) => PairingStatus::Paired,
        (PeerState::Paired, _) => PairingStatus::Pending,
        (PeerState::Revoked | PeerState::Repair(_), _) => PairingStatus::Forgotten,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForgetError {
    /// The host or viewer that owns this role's records is running.
    InUse,
    /// The saved pairing changed since it was listed.
    Changed,
    Storage(StoreError),
}
impl std::fmt::Display for ForgetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InUse => f.write_str("the saved pairings are in use by a running RDX process"),
            Self::Changed => f.write_str("the saved pairing changed; list devices and retry"),
            Self::Storage(error) => error.fmt(f),
        }
    }
}
impl std::error::Error for ForgetError {}
impl From<StoreError> for ForgetError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::Timeout => Self::InUse,
            StoreError::Rejected => Self::Changed,
            other => Self::Storage(other),
        }
    }
}

/// Revokes one listed pairing in its role's owner store. Returns the new generation.
/// Waiting for an owner lock is bounded by `until`; a lock still held then is [`ForgetError::InUse`].
pub async fn forget_installed(pairing: &LocalPairing, until: Instant) -> Result<u64, ForgetError> {
    let (root, channel) = store::installed_location()?;
    forget_at(root, channel, pairing, until).await
}

/// Like [`forget_installed`] for a store at `root` instead of the installed location.
pub async fn forget_under(
    root: PathBuf,
    pairing: &LocalPairing,
    until: Instant,
) -> Result<u64, ForgetError> {
    forget_at(root, store::installed_channel()?, pairing, until).await
}

async fn forget_at(
    root: PathBuf,
    channel: ExperimentalStoreChannel,
    pairing: &LocalPairing,
    until: Instant,
) -> Result<u64, ForgetError> {
    if pairing.status == PairingStatus::Forgotten {
        return Ok(pairing.generation);
    }
    let key: [u8; 44] = pairing
        .peer_key
        .as_slice()
        .try_into()
        .map_err(|_| ForgetError::Storage(StoreError::Corrupt))?;
    match pairing.role {
        PairingRole::Host => {
            let admin = store::InboundAdmin::open(root, channel, until).await?;
            Ok(admin.revoke(&key, pairing.generation, until).await?)
        }
        PairingRole::Viewer => {
            let helper = ExperimentalLanHelper::open(root, channel, until).await?;
            Ok(helper.revoke(&key, pairing.generation, until).await?)
        }
    }
}

/// Forgives every pairing start this computer's host counted in the last 24 hours of its
/// running, in the installed store and under its role lock, for when no host owns it: the
/// owner's own reset of the daily budget. A host that runs holds the lock, and waiting for it
/// is bounded by `until`: one still held then is [`ForgetError::InUse`], and the running host
/// is the one to ask. A computer that never hosted has no store and nothing to forgive:
/// none is made.
pub async fn reset_installed_starts(until: Instant) -> Result<(), ForgetError> {
    let (root, channel) = store::installed_location()?;
    reset_starts_at(root, channel, until).await
}

/// Like [`reset_installed_starts`] for a store at `root` instead of the installed location.
pub async fn reset_starts_under(root: PathBuf, until: Instant) -> Result<(), ForgetError> {
    reset_starts_at(root, store::installed_channel()?, until).await
}

async fn reset_starts_at(
    root: PathBuf,
    channel: ExperimentalStoreChannel,
    until: Instant,
) -> Result<(), ForgetError> {
    if store::snapshot(&root, channel)?.is_none() {
        return Ok(());
    }
    let admin = store::InboundAdmin::open(root, channel, until).await?;
    Ok(admin.reset_starts(until).await?)
}

#[cfg(test)]
#[path = "pairings_tests.rs"]
mod tests;
