//! The hosts this computer saved a pairing with, as a viewer reads them without the store's
//! outbound role.
//!
//! The outbound role is one process's at a time, and a viewer of another process may hold it
//! for as long as its session runs. A list that only shows the saved hosts needs none of what
//! the role guards, so this reads the store's published documents the way `rdx devices`
//! does: it takes no lock, makes nothing and writes nothing, and holds the store's folder to
//! the rules every opening holds it to. What it gives is what a row of a list needs, and no
//! key of anybody's: the store's own identity is read only to bind the viewer's document to
//! it, and is let go of, zeroized, before this returns.
//!
//! Nothing read here lets anyone in anywhere. A join by one of these pairings is the session
//! layer's, under the role, and the host decides it.

use super::activation::model::{OutboundRecord, OutboundState};
use super::{discovery::key_digest, store, ExperimentalStoreChannel, StoreError};
use std::net::SocketAddr;
use std::path::Path;

/// A host this computer saved a pairing with, as [`read_saved_hosts`] finds it.
///
/// It holds no key: not the host's, not this store's own and nothing secret. What it says of
/// the host's key is the digest the host announces of it on its network, which anybody there
/// can read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedHostEntry {
    /// The handle the pairing is saved under, which a join by the pairing names.
    pub handle: [u8; 16],
    /// Where the host was last joined (or paired): a hint, which proves nothing.
    pub route: SocketAddr,
    /// The pairing was approved by its host. One that is not was never finished.
    pub is_approved: bool,
    /// The host presents this store's own key: this computer's own host, or a computer that
    /// was given a copy of the store (`LocalPairing::has_own_key` says which can be which).
    pub has_own_key: bool,
    /// The digest of the host's key as hosts announce it (`discovery::key_digest`).
    pub key_digest: String,
}

/// The hosts saved under `root` for `channel`, in the store's own order, read without taking
/// a lock or making anything: it works while another process holds the outbound role. A store
/// that is not there has none, and nothing is made for it. A folder the store would refuse is
/// refused the same way, and a document that does not read whole is an error.
pub fn read_saved_hosts(
    root: &Path,
    channel: ExperimentalStoreChannel,
) -> Result<Vec<SavedHostEntry>, StoreError> {
    let Some((own_key, records)) = store::outbound_records(root, channel)? else {
        return Ok(Vec::new());
    };
    // The records the viewer role's owner lists as its saved pairings (`OutboundCommand::Saved`).
    let entry = |record: &OutboundRecord| {
        let host_key = &record.state.tuple().host_key.0;
        SavedHostEntry {
            handle: *record.handle.bytes(),
            route: record.route,
            is_approved: matches!(record.state, OutboundState::Approved(_)),
            has_own_key: host_key.as_slice() == own_key.as_slice(),
            key_digest: key_digest(host_key),
        }
    };
    Ok(records.iter().map(entry).collect())
}
