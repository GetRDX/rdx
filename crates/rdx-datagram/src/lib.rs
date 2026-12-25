//! The portable packet layer RDX Direct and the guest link's datagram lane share (docs/direct.md §4, §5; the guest
//! UDP transport scope, `docs/superpowers/specs/2026-11-17-guest-udp-transport-scope.md` §4): the 12-byte clear
//! header and the checks made before a packet is opened, packet protection with ChaCha20-Poly1305 behind a backend
//! trait, packet numbers, the replay window, the 20-byte shard header, Reed-Solomon parity and the FEEDBACK,
//! RECOVER, PING and PONG bodies.
//!
//! What belongs to one protocol stays with it: its version byte, its packet types per direction and their lengths
//! (the caller's [`PacketTable`]), its key schedule, its other bodies and its reassembly. A key holds its protocol's
//! version byte, and the header that byte is in is the AEAD's associated data, so a packet of one protocol is never
//! opened as the other's, even under the same key bytes.
//!
//! No OS code, no randomness and no clock: keys, ids and times come from the caller. The default build has no
//! `ring` and builds for `wasm32-unknown-unknown`.

#![forbid(unsafe_code)]

pub mod aead;
mod body;
pub mod fec;
mod numbers;
mod packet;
mod shard;

pub use aead::TAG_LEN;
pub use body::{
    EcnFeedback, Feedback, Ping, Pong, Recover, RecoverReason, FEEDBACK_BODY, RECOVER_BODY,
};
pub use numbers::{PnCounter, ReplayWindow, PN_LIMIT, REPLAY_WINDOW};
pub use packet::{
    nonce_bytes, open, open_unrecorded, precheck, seal, Header, PacketKey, PacketTable, HEADER_LEN,
    OVERHEAD,
};
pub use shard::{
    ShardHeader, FLAG_KEY, FLAG_PARITY, FLAG_RECOVERY, MAX_K, MAX_M, MAX_SHARDS, MIN_M,
    SHARD_HEADER_LEN,
};

#[cfg(test)]
mod testutil;
