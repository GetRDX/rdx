use super::super::{tls, StoreError};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;

type Result<T> = std::result::Result<T, StoreError>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct Key(pub Vec<u8>);
impl Key {
    pub fn new(key: &[u8; 44]) -> Self {
        Self(key.to_vec())
    }
    pub fn array(&self) -> Result<[u8; 44]> {
        self.0
            .as_slice()
            .try_into()
            .map_err(|_| StoreError::Corrupt)
    }
    pub fn valid(&self) -> bool {
        tls::valid_key(&self.0)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingHandle(pub(crate) [u8; 16]);
impl PendingHandle {
    pub fn bytes(&self) -> &[u8; 16] {
        &self.0
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Tuple {
    pub version: u16,
    pub suite: u16,
    pub scope: u8,
    pub host_key: Key,
    pub helper_key: Key,
    pub instance: [u8; 16],
    pub pairing: [u8; 16],
    pub transaction: [u8; 16],
    pub context: [u8; 32],
    pub remaining_ms: u32,
    pub host_generation: u64,
    pub helper_generation: u64,
}
impl Tuple {
    /// Validates a tuple received from a peer. A malformed or unsupported proof is a
    /// rejection of that peer, never evidence that local storage is corrupt.
    #[cfg(all(feature = "host", not(target_os = "ios")))]
    pub fn validate_peer(&self) -> Result<()> {
        self.validate().map_err(|_| StoreError::Rejected)
    }
    pub fn validate(&self) -> Result<()> {
        if self.version != 2
            || self.suite != 1
            || self.scope != 2
            || !self.host_key.valid()
            || !self.helper_key.valid()
            || self.remaining_ms == 0
            || self.remaining_ms > 120_000
        {
            return Err(StoreError::Corrupt);
        }
        Ok(())
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Receipt {
    pub tuple: Tuple,
    pub id: [u8; 16],
}
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "windows"
))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "state",
    content = "grant",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub(crate) enum PeerState {
    Paired,
    Revoked,
    Repair([u8; 16]),
}
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "windows"
))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Peer {
    pub key: Key,
    pub generation: u64,
    pub state: PeerState,
}
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "windows"
))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "state",
    content = "receipt",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub(crate) enum InboundRecord {
    Prepared(Receipt),
    Approved(Receipt),
}
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "windows"
))]
impl InboundRecord {
    pub fn receipt(&self) -> &Receipt {
        match self {
            Self::Prepared(r) | Self::Approved(r) => r,
        }
    }
    pub fn approved(&self) -> bool {
        matches!(self, Self::Approved(_))
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "state",
    content = "proof",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub(crate) enum OutboundState {
    Intent(Tuple),
    Receipt(Receipt),
    Approved(Receipt),
}
impl OutboundState {
    pub fn tuple(&self) -> &Tuple {
        match self {
            Self::Intent(t) => t,
            Self::Receipt(r) | Self::Approved(r) => &r.tuple,
        }
    }
    pub fn receipt(&self) -> Option<&Receipt> {
        match self {
            Self::Intent(_) => None,
            Self::Receipt(r) | Self::Approved(r) => Some(r),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OutboundRecord {
    pub handle: PendingHandle,
    pub route: SocketAddr,
    pub state: OutboundState,
}
#[derive(Clone, Debug)]
pub struct PendingPairing {
    pub(crate) handle: PendingHandle,
    pub(crate) route: SocketAddr,
    pub(crate) peer_key: Key,
    pub(crate) generation: u64,
}
impl PendingPairing {
    pub fn handle(&self) -> PendingHandle {
        self.handle
    }
    pub fn route_hint(&self) -> SocketAddr {
        self.route
    }
    pub fn peer_key(&self) -> &[u8] {
        &self.peer_key.0
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepairGrant {
    pub(crate) key: Key,
    pub(crate) generation: u64,
    pub(crate) id: [u8; 16],
}
impl RepairGrant {
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "windows"
))]
pub(crate) fn validate_peers(peers: &[Peer]) -> Result<()> {
    if peers.len() > 256
        || peers
            .iter()
            .enumerate()
            .any(|(i, p)| !p.key.valid() || peers[..i].iter().any(|old| old.key == p.key))
    {
        return Err(StoreError::Corrupt);
    }
    Ok(())
}
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "windows"
))]
pub(crate) fn generation_for_pair(
    peers: &[Peer],
    key: &Key,
    grant: Option<&RepairGrant>,
) -> Result<u64> {
    match peers.iter().find(|p| p.key == *key) {
        None if peers.len() < 256 && grant.is_none() => Ok(0),
        // A fresh one-time code proves owner access again. Pairing above the recorded
        // generation keeps every credential issued before a revocation or re-pair invalid.
        Some(peer) if grant.is_none() => peer.generation.checked_add(1).ok_or(StoreError::Corrupt),
        Some(Peer {
            generation,
            state: PeerState::Repair(id),
            ..
        }) if grant
            .is_some_and(|g| g.key == *key && g.generation == *generation && g.id == *id) =>
        {
            Ok(*generation)
        }
        _ => Err(StoreError::Rejected),
    }
}
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "windows"
))]
pub(crate) fn current(peers: &[Peer], key: &Key, generation: u64) -> Result<()> {
    if peers
        .iter()
        .any(|p| p.key == *key && p.generation == generation && p.state == PeerState::Paired)
    {
        Ok(())
    } else {
        Err(StoreError::Rejected)
    }
}
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "windows"
))]
pub(crate) fn paired(peers: &mut Vec<Peer>, key: Key, generation: u64) {
    if let Some(peer) = peers.iter_mut().find(|p| p.key == key) {
        peer.generation = generation;
        peer.state = PeerState::Paired;
    } else {
        peers.push(Peer {
            key,
            generation,
            state: PeerState::Paired,
        });
    }
}
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "windows"
))]
pub(crate) fn revoke(
    peers: &mut Vec<Peer>,
    key: &Key,
    expected: u64,
    repair: bool,
) -> Result<(u64, Option<RepairGrant>)> {
    if !peers.iter().any(|p| p.key == *key) {
        if repair || expected != 0 || !key.valid() || peers.len() >= 256 {
            return Err(StoreError::Rejected);
        }
        peers.push(Peer {
            key: key.clone(),
            generation: 0,
            state: PeerState::Paired,
        });
    }
    let peer = peers
        .iter_mut()
        .find(|p| p.key == *key)
        .ok_or(StoreError::Rejected)?;
    if peer.generation != expected {
        return Err(StoreError::Rejected);
    }
    peer.generation = expected.checked_add(1).ok_or(StoreError::Corrupt)?;
    let grant = if repair {
        Some(RepairGrant {
            key: key.clone(),
            generation: peer.generation,
            id: super::super::random().map_err(|_| StoreError::Io)?,
        })
    } else {
        None
    };
    peer.state = grant
        .as_ref()
        .map_or(PeerState::Revoked, |g| PeerState::Repair(g.id));
    Ok((peer.generation, grant))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SavedPairingState {
    Intent,
    Receipt,
    Approved,
}
#[derive(Clone, Debug)]
pub struct SavedPairing {
    pub(crate) pairing: PendingPairing,
    pub(crate) state: SavedPairingState,
}
impl SavedPairing {
    pub fn handle(&self) -> PendingHandle {
        self.pairing.handle()
    }
    pub fn route_hint(&self) -> SocketAddr {
        self.pairing.route_hint()
    }
    pub fn peer_key(&self) -> &[u8] {
        self.pairing.peer_key()
    }
    pub fn generation(&self) -> u64 {
        self.pairing.generation()
    }
    pub fn state(&self) -> SavedPairingState {
        self.state
    }
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "windows"
))]
impl OutboundRecord {
    pub(crate) fn pending_pairing(&self) -> PendingPairing {
        PendingPairing {
            handle: self.handle,
            route: self.route,
            peer_key: self.state.tuple().host_key.clone(),
            generation: self.state.tuple().helper_generation,
        }
    }
}
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "windows"
))]
pub(crate) fn repair_grant(peers: &[Peer], key: &Key) -> Option<RepairGrant> {
    peers.iter().find_map(|p| match p.state {
        PeerState::Repair(id) if p.key == *key => Some(RepairGrant {
            key: key.clone(),
            generation: p.generation,
            id,
        }),
        _ => None,
    })
}

#[cfg(all(
    test,
    any(
        target_os = "macos",
        target_os = "ios",
        target_os = "linux",
        target_os = "windows"
    )
))]
mod tests {
    use super::*;

    fn key() -> Key {
        Key::new(
            crate::lan::DeviceIdentity::generate_ephemeral()
                .unwrap()
                .public_key(),
        )
    }

    fn peer(key: &Key, generation: u64, state: PeerState) -> Peer {
        Peer {
            key: key.clone(),
            generation,
            state,
        }
    }

    #[test]
    fn a_fresh_code_pairs_new_and_known_peers_above_every_issued_generation() {
        let known = key();
        assert_eq!(generation_for_pair(&[], &known, None), Ok(0));
        for state in [
            PeerState::Paired,
            PeerState::Revoked,
            PeerState::Repair([9; 16]),
        ] {
            let peers = [peer(&known, 4, state)];
            assert_eq!(generation_for_pair(&peers, &known, None), Ok(5));
        }
        let exhausted = [peer(&known, u64::MAX, PeerState::Revoked)];
        assert_eq!(
            generation_for_pair(&exhausted, &known, None),
            Err(StoreError::Corrupt)
        );
    }

    #[test]
    fn a_repair_grant_only_repairs_its_own_peer_at_its_generation() {
        let granted = key();
        let other = key();
        let grant = RepairGrant {
            key: granted.clone(),
            generation: 4,
            id: [9; 16],
        };
        let peers = [
            peer(&granted, 4, PeerState::Repair([9; 16])),
            peer(&other, 2, PeerState::Revoked),
        ];
        assert_eq!(generation_for_pair(&peers, &granted, Some(&grant)), Ok(4));
        assert_eq!(
            generation_for_pair(&peers, &other, Some(&grant)),
            Err(StoreError::Rejected)
        );
        assert_eq!(
            generation_for_pair(&[], &granted, Some(&grant)),
            Err(StoreError::Rejected)
        );
    }

    #[test]
    fn pairing_a_known_peer_moves_it_to_the_new_generation() {
        let known = key();
        let mut peers = vec![peer(&known, 4, PeerState::Revoked)];
        paired(&mut peers, known.clone(), 5);
        assert_eq!(peers, vec![peer(&known, 5, PeerState::Paired)]);
    }
}
