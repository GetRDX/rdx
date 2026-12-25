//! Direct version 2, for sessions with no WebRTC peer (the standalone Direct session design,
//! "Direct version 2", "Media path without ICE" and "GRANT packet"): its numbers, the class
//! of an offered address, and the layouts of the two things it adds to the wire.
//!
//! An endpoint or a controller made for version 2 speaks it and nothing else: its keys are
//! bound to the admitted connection and to the address list (`crypto::derive_keys_v2`), its
//! DM messages carry `dm_version` 2 and its packets [`VFLAGS_V2`]. The host offers its
//! addresses in DM_PATHS (`paths`), listens on exactly those, and the viewer probes them.
//! Input has one lane, which lives and ends with its attempt, and the host's grants reach the
//! viewer as GRANT packets on the attempt's own path.

use std::fmt;
use std::net::IpAddr;
use std::ops::RangeInclusive;

/// The Direct version an endpoint or a controller speaks. Each is made for exactly one and
/// answers the other `unsupported`, so a session cannot be moved from one to the other:
/// version 1 beside a WebRTC peer, version 2 in a session without one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum DmVersion {
    #[default]
    V1,
    V2,
}

/// This build makes no endpoint or controller for the version asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnsupportedVersion(pub DmVersion);

impl fmt::Display for UnsupportedVersion {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let version = match self.0 {
            DmVersion::V1 => 1,
            DmVersion::V2 => 2,
        };
        write!(
            out,
            "Direct version {version} is not supported by this build"
        )
    }
}

impl std::error::Error for UnsupportedVersion {}

impl DmVersion {
    /// `dm_version` of this version's DM control messages (§3.2).
    pub(crate) fn dm_version(self) -> u8 {
        match self {
            Self::V1 => crate::consts::DM_VERSION,
            Self::V2 => DM_VERSION_2,
        }
    }

    /// `vflags` of this version's UDP packets (§5.1).
    pub(crate) fn vflags(self) -> u8 {
        match self {
            Self::V1 => crate::wire::VFLAGS_V1,
            Self::V2 => VFLAGS_V2,
        }
    }
}

/// Event kind of a version 2 viewer endpoint, beside `viewer::EVENT_CONTROL`, `EVENT_STATE`
/// and `EVENT_INPUT`: a GRANT newer than the last one kept waits in
/// `ViewerEndpoint::take_grant` (detail 0). It is given for every GRANT kept, also for one
/// that replaces a grant not yet taken. The C ABI makes version 1 endpoints only, so no C
/// callback is given this kind.
pub const EVENT_GRANT: u32 = 4;

/// `dm_version` of a version 2 DM control message. DM_OFFER and DM_ANSWER keep their
/// version 1 layouts and lengths; the offer's target fields are zero and `max_datagram` is a
/// cap.
pub const DM_VERSION_2: u8 = 2;
/// `vflags` of every UDP packet of a version 2 attempt.
pub const VFLAGS_V2: u8 = 0x80;
/// DM_PATHS, host to viewer: the addresses the host offers for this session's media.
pub const KIND_DM_PATHS: u8 = 0x87;
/// GRANT, host to viewer: the input grant, which rides UDP because a one-second TCP stall
/// would trip the host's inactivity release.
pub const PACKET_GRANT: u8 = 0x25;
/// AUDIO, host to viewer, version 2 only (the Direct audio design, §4.1): one Opus frame and
/// the one before it, as an `rdx-direct-audio` body this crate seals and opens without
/// reading. It is valid only on an endpoint whose session settled `audio`; before that a
/// viewer drops it before AEAD like any type it does not know.
pub const PACKET_AUDIO: u8 = 0x30;
/// MIC_AUDIO, viewer to host, version 2 only (feature `microphone`): opaque `rdx-direct-audio`
/// mono microphone body. Dropped pre-AEAD unless the host has enabled `takes_mic` (`MIC_STATE::Active`).
pub const PACKET_MIC_AUDIO: u8 = 0x31;
/// The lengths an AUDIO or MIC_AUDIO packet may have (§5.4 check 5): its body of 21 to 820 bytes,
/// with the 12-byte clear header and the 16-byte tag.
pub const AUDIO_PACKET_MIN_LEN: usize = 49;
pub const AUDIO_PACKET_MAX_LEN: usize = 848;
pub const MIC_AUDIO_BODY_MIN_LEN: usize = 21;
pub const MIC_AUDIO_BODY_MAX_LEN: usize = 820;
// The body table's 21 and 820 (`rdx_direct_audio::body`), which the viewer core holds equal.
const _: () = assert!(AUDIO_PACKET_MIN_LEN == crate::consts::OVERHEAD + MIC_AUDIO_BODY_MIN_LEN);
const _: () = assert!(AUDIO_PACKET_MAX_LEN == crate::consts::OVERHEAD + MIC_AUDIO_BODY_MAX_LEN);
/// UDP packet types reserved for audio beyond AUDIO (0x30) and MIC_AUDIO (0x31). Neither end sends
/// or accepts one.
pub const RESERVED_AUDIO_PACKETS: RangeInclusive<u8> = 0x32..=0x37;
/// The RDXI control kinds of the quality messages, viewer to host and host to viewer. They are
/// declared in `rdx_input::quality` (QUALITY_REQUEST, QUALITY_STATE); these names stay as they
/// were reserved.
pub const KIND_RESERVED_VIEWER_QUALITY: u8 = rdx_input::quality::KIND_QUALITY_REQUEST;
pub const KIND_RESERVED_HOST_QUALITY: u8 = rdx_input::quality::KIND_QUALITY_STATE;

/// DM_PATHS is `DM_PATHS_HEADER_LEN + DM_PATHS_ENTRY_LEN * count` bytes:
///
/// | Offset | Size | Field |
/// | --- | --- | --- |
/// | 0 | 12 | prefix (§3.2): kind 0x87, dm_version 2, byte 7 zero, offer_id zero |
/// | 12 | 1 | count, 1 to [`DM_PATHS_MAX_ENTRIES`] |
/// | 13 | 1 | reserved, 0 |
/// | 14 | 19 × count | entries, ascending by cost |
pub const DM_PATHS_HEADER_LEN: usize = 14;
/// One entry: family (4 or 6), class ([`PathClass::code`]), cost ([`PathClass::cost`]), then
/// the 16-byte address as `target_ip` of §3.3.
pub const DM_PATHS_ENTRY_LEN: usize = 19;
pub const DM_PATHS_MAX_ENTRIES: usize = 6;

/// A GRANT's body is the existing RDXI grant, `rdx_input::Grant::encode`: `"RDXI"`, 0x01,
/// 0x80, the epoch (8, nonzero), the lease token (8, nonzero) and `ttl_ms` 1500 (2).
pub const GRANT_BODY_LEN: usize = 24;
/// The clear header, the body and the tag. Receive check 5 requires exactly this.
pub const GRANT_PACKET_LEN: usize = 52;

/// What kind of interface an offered address is on. The viewer probes the offered addresses
/// and uses the cheapest that answers; stats and events name the class and never the address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum PathClass {
    Wired = 1,
    Wifi = 2,
    Tailscale = 3,
    Other = 4,
}

impl PathClass {
    /// The class byte of a DM_PATHS entry.
    pub fn code(self) -> u8 {
        self as u8
    }

    pub fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::Wired),
            2 => Some(Self::Wifi),
            3 => Some(Self::Tailscale),
            4 => Some(Self::Other),
            _ => None,
        }
    }

    /// The cost byte of a DM_PATHS entry, as the media library's network monitor ranks
    /// interfaces. An entry whose cost is not its class's is a malformed list.
    pub fn cost(self) -> u8 {
        match self {
            Self::Wired => 0,
            Self::Wifi => 10,
            Self::Tailscale | Self::Other => 50,
        }
    }

    /// The word logs, stats and journals use.
    pub fn name(self) -> &'static str {
        match self {
            Self::Wired => "wired",
            Self::Wifi => "wifi",
            Self::Tailscale => "tailscale",
            Self::Other => "other",
        }
    }
}

/// One address a host offers.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PathEntry {
    pub class: PathClass,
    pub address: IpAddr,
}

/// The class and the family, never the address: an address goes to no log.
impl fmt::Debug for PathEntry {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let family = if self.address.is_ipv4() { 4 } else { 6 };
        write!(out, "PathEntry({}, ipv{family})", self.class.name())
    }
}

/// How a viewer reaches one entry of a host's list, as the viewer's owner found it
/// (`ViewerEndpoint::paths_via`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Via {
    /// The local address the system sends to the entry from.
    pub local: IpAddr,
    /// For an entry whose address is on no network of the interface that holds `local`, so
    /// that a router stands between: the system's index of the interface it routes the
    /// address through, which the entry's socket is bound to. Such an entry costs
    /// [`ROUTED_PENALTY`] more than its class, so an entry of the same class without a
    /// router always wins over it. Only an address of a local network
    /// ([`crate::is_local_network`]) may be called routed.
    pub routed_through: Option<u32>,
}

impl Via {
    /// An entry whose cost is its class's: one reached without a router, a tailnet entry,
    /// the address signaling is connected to.
    pub fn direct(local: IpAddr) -> Self {
        Self {
            local,
            routed_through: None,
        }
    }

    /// An entry reached through a router, by the interface with the index `interface`.
    pub fn routed(local: IpAddr, interface: u32) -> Self {
        Self {
            local,
            routed_through: Some(interface),
        }
    }

    pub fn is_routed(&self) -> bool {
        self.routed_through.is_some()
    }
}

/// The family and whether a router stands between, never the address: an address goes to no
/// log.
impl fmt::Debug for Via {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let family = if self.local.is_ipv4() { 4 } else { 6 };
        let reach = if self.is_routed() { "routed" } else { "direct" };
        write!(out, "Via(ipv{family}, {reach})")
    }
}

/// What an entry reached through a router costs above its class: less than the step from
/// wired (0) to Wi-Fi (10), so a routed wired entry still wins over Wi-Fi, and a routed entry
/// of either still wins over a tailnet one (50).
pub const ROUTED_PENALTY: u8 = 5;

/// Why a list of addresses is not one a host sends or a viewer takes. Both ends hold a list
/// to the same rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PathsError {
    /// The controller was not made for version 2. A version 1 host takes the viewer's
    /// target from ICE and offers no list.
    Unsupported,
    /// No entry, or more than [`DM_PATHS_MAX_ENTRIES`].
    Count,
    /// An address outside the class rules: a tailnet address is class Tailscale and nothing
    /// else is, every other class holds a private IPv4 or a unique-local IPv6 address, and
    /// no list names a global, loopback, link-local, multicast or unspecified address.
    Address,
    /// An address listed twice.
    Repeated,
    /// A costlier entry before a cheaper one.
    Order,
    /// A cost that is not its class's.
    Cost,
    /// Bytes that are not a DM_PATHS: the prefix, the length for the count, a reserved byte,
    /// a family or a class.
    Malformed,
}

impl fmt::Display for PathsError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::Unsupported => "this controller offers no address list",
            Self::Count => "an address list holds one to six entries",
            Self::Address => "an address is outside the class rules",
            Self::Repeated => "an address is listed twice",
            Self::Order => "the entries are not ascending by cost",
            Self::Cost => "a cost is not its class's",
            Self::Malformed => "the bytes are not an address list",
        })
    }
}

impl std::error::Error for PathsError {}

/// The entries of a DM_PATHS exactly as received, in the list's order, for the caller that
/// decides which of them this viewer may probe (`ViewerEndpoint::paths` takes that answer).
/// It applies every rule the endpoint applies, so a list this refuses is one the endpoint
/// fails its attempt on. `allow_loopback` is for harnesses, as `viewer::ALLOW_LOOPBACK`.
///
/// The addresses are for that decision only: they go to no log, stat or event.
pub fn decode_paths(bytes: &[u8], allow_loopback: bool) -> Result<Vec<PathEntry>, PathsError> {
    paths::decode(bytes, allow_loopback)
}

/// Why a host did not take the binding of its session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum BindingError {
    /// The controller was not made for version 2. Version 1 keys are bound by the WebRTC
    /// data channel that carries the exchange.
    Unsupported,
    /// The controller has its binding. A session is one admitted connection, so its
    /// binding never changes.
    AlreadySet,
}

/// Why a host did not send a GRANT. Every one of them means that nothing was sent. None is
/// a fault of the session: the next grant, 250 ms later, is simply tried again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum GrantError {
    /// The controller was not made for version 2. A version 1 session's grants stay on its
    /// WebRTC data channel.
    Unsupported,
    /// The 24 bytes are not a grant as `rdx_input::Grant::encode` makes one. A viewer fails
    /// its attempt on such a body, so the host never seals one.
    Malformed,
    /// No attempt has a validated address: none runs, or the one that runs has not
    /// completed its handshake.
    NoAttempt,
    /// The attempt is consent-paused: nothing authenticated came from the validated address
    /// for HOST_CONSENT_PAUSE (§6.4).
    Paused,
    /// The GRANT would pass the reply budget of §6.4: with it, the host's replies of the last
    /// second would exceed what the validated address sent in that second.
    OverBudget,
    /// The grant's epoch is one an attempt that has ended was granted. Its lease ended with
    /// that attempt, so the owner must revoke it and grant under a new epoch.
    EpochEnded,
}

impl fmt::Display for GrantError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::Unsupported => "this controller sends no grants",
            Self::Malformed => "the bytes are not a grant",
            Self::NoAttempt => "no attempt has a validated address",
            Self::Paused => "the attempt is consent-paused",
            Self::OverBudget => "the grant would pass the reply budget",
            Self::EpochEnded => "the grant's epoch ended with an earlier attempt",
        })
    }
}

impl std::error::Error for GrantError {}

pub(crate) mod paths;

#[cfg(test)]
mod audio_tests;
#[cfg(test)]
mod grant_tests;
#[cfg(test)]
mod host_paths_tests;
#[cfg(test)]
mod path_tests;
#[cfg(test)]
mod sim_tests;
#[cfg(test)]
mod testkit;

#[cfg(test)]
mod tests {
    use super::PathClass;

    /// The host classifies its interfaces in C and the viewer rejects a list whose cost is
    /// not its class's, so the two tables must be one.
    #[test]
    fn the_c_header_gives_each_class_its_code_and_cost() {
        let header = include_str!("../../rdx-host/native/rdx_interface_class.h");
        for (class, name) in [
            (PathClass::Wired, "WIRED"),
            (PathClass::Wifi, "WIFI"),
            (PathClass::Tailscale, "TAILSCALE"),
            (PathClass::Other, "OTHER"),
        ] {
            let code = format!("RDX_INTERFACE_CLASS_{name} = {},", class.code());
            let cost = format!("RDX_INTERFACE_COST_{name} = {},", class.cost());
            assert!(header.contains(&code), "{code}");
            assert!(header.contains(&cost), "{cost}");
            assert_eq!(PathClass::from_code(class.code()), Some(class));
        }
        assert_eq!(PathClass::from_code(0), None);
        assert_eq!(PathClass::from_code(5), None);
    }
}
