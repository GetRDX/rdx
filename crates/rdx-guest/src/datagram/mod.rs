//! The guest link's datagram lane (`docs/superpowers/specs/2026-11-18-guest-datagram-lane-design.md`): video and
//! sound as sealed datagrams beside the Noise stream, which stays the session and its fallback.
//!
//! - [`stream`]: the five stream messages (§3), which [`crate::FrameReader`] reads on the page and
//!   [`crate::decode_message`] on the host.
//! - The keys (§4): a fresh X25519 pair per side per attempt, exchanged in HELLO and ANSWER inside the Noise stream,
//!   and an HKDF-SHA256 schedule bound to [`crate::Channel::binding`]. Nothing outside this module sees a key.
//! - The packets (§5) under vflags 0xC0 on `rdx-datagram`'s RustCrypto backend, which neither reads Direct's
//!   packets nor is read by Direct.
//! - [`HostLane`], [`HostAttempt`] and [`Record`] for a host (§9.2-§9.4), and [`Parity`] (§7). The page's attempt,
//!   with its reassembly (§6), is [`crate::PageSession`]'s.
//!
//! A datagram failure never ends a session: everything here ends an attempt, and only a malformed stream message
//! (the stream's own rule) ends the session.

mod host;
mod input;
mod keys;
mod packet;
mod page;
mod parity;
mod reassembly;
pub mod stream;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod testutil;

pub use host::{
    Answered, FeedbackSignals, FrameShards, Grounds, HostAttempt, HostCounts, HostEvent, HostLane,
    KeyAsk, Record, Silenced, SpreadSample, Verdict, BURST_SHARDS, CONSTRAINED_MAX_QP,
    E2E_RTT_PING_INTERVAL, KEEPALIVE, KEY_WAIT, PMTUD_PROBE_INTERVAL, PROBE_LIMIT, RETRY_FIRST,
    RETRY_MAX, RETRY_SECOND, SILENCE, SILENCE_MAX, STORM_KEYS, STORM_WINDOW, TAIL_PING_AFTER,
};
pub use input::InputPressure;
pub use packet::{FramePrefix, COMPACT_PING_LEN, GUEST_VFLAGS, MAX_BLOB, PREFIX_LEN};
pub use parity::Parity;
pub use stream::{
    Answer, Fallback, FromHost, FromPage, Hello, Over, Path, Refusal, Silence, Silent, Switch,
    ANSWER, CARRIER_DIRECT_UDP, CARRIER_WEBTRANSPORT, HELLO, MAX_DATAGRAM, MIN_DATAGRAM, OVER,
    SILENT, SWITCH,
};

pub(crate) use input::is_input_media;
pub(crate) use page::{PageAttempt, PageOutput};
pub(crate) use stream::{decode_from_host, decode_from_page};
