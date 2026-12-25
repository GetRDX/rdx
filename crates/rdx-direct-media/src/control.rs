//! DM control messages on rdx-control (§3.2-§3.6): encoding, and the host's and viewer's parse orders.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use crate::codec::{CodecPreference, CodecSet};
use crate::consts::*;
use crate::reason::Reason;
use crate::v2::{DmVersion, KIND_DM_PATHS};

const MAGIC: &[u8; 4] = b"RDXI";
const RDXI_VERSION: u8 = 1;
const FLAG_INPUT_LANE: u8 = 1;

/// RDXI version 1 with kind 0x42 or 0x43: a DM message from the viewer (§3.2). Length is not checked here.
pub fn is_dm_control(bytes: &[u8]) -> bool {
    is_rdxi_v1_kind(bytes, &[KIND_DM_OFFER, KIND_DM_STATE])
}

/// RDXI version 1 with kind 0x85, 0x86 or 0x87: a DM message from the host. The last is DM_PATHS, which only a
/// version 2 host sends.
pub(crate) fn is_dm_host_message(bytes: &[u8]) -> bool {
    is_rdxi_v1_kind(bytes, &[KIND_DM_ANSWER, KIND_DM_HOST_STATE, KIND_DM_PATHS])
}

/// RDXI version 1 with kind 0x87: a DM_PATHS, the host's address list. It goes to `ViewerEndpoint::paths` with
/// the caller's word on each entry, and every other DM message from the host to `ViewerEndpoint::control`.
/// Length and content are not checked here.
pub fn is_dm_paths(bytes: &[u8]) -> bool {
    is_rdxi_v1_kind(bytes, &[KIND_DM_PATHS])
}

fn is_rdxi_v1_kind(bytes: &[u8], kinds: &[u8]) -> bool {
    bytes.len() >= 6
        && &bytes[..4] == MAGIC
        && bytes[4] == RDXI_VERSION
        && kinds.contains(&bytes[5])
}

fn prefix(kind: u8, byte7: u8, offer_id: u32) -> [u8; DM_PREFIX_LEN] {
    let mut out = [0u8; DM_PREFIX_LEN];
    out[..4].copy_from_slice(MAGIC);
    out[4] = RDXI_VERSION;
    out[5] = kind;
    out[6] = DM_VERSION;
    out[7] = byte7;
    out[8..12].copy_from_slice(&offer_id.to_be_bytes());
    out
}

/// Marks a DM message this crate encoded as one of `version`. Every dm_version keeps the prefix (§3.2) and
/// version 2 keeps the version 1 layouts of the four messages, so the dm_version byte is all that differs. An
/// endpoint marks everything it sends with its own version and nothing else.
pub(crate) fn mark_version(version: DmVersion, message: &mut [u8]) {
    if let Some(dm_version) = message.get_mut(6) {
        *dm_version = version.dm_version();
    }
}

fn u16_at(bytes: &[u8], offset: usize) -> u16 {
    u16::from_be_bytes([bytes[offset], bytes[offset + 1]])
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(bytes[offset..offset + 4].try_into().expect("four bytes"))
}

fn offer_id_of(bytes: &[u8]) -> u32 {
    u32_at(bytes, 8)
}

fn is_zero(bytes: &[u8]) -> bool {
    bytes.iter().all(|byte| *byte == 0)
}

/// An offer's codecs (bytes 68-69) and preference (byte 70); byte 71 stays zero (§3.3).
fn encode_codecs(codecs: CodecSet, preference: CodecPreference, out: &mut [u8; DM_OFFER_LEN]) {
    out[68..70].copy_from_slice(&codecs.bits().to_be_bytes());
    out[70] = preference.id();
}

/// DM_OFFER, viewer → host (§3.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DmOffer {
    pub offer_id: u32,
    pub want_input: bool,
    pub viewer_conn_id: u32,
    pub public_key: [u8; 32],
    pub target: IpAddr,
    pub max_datagram: u16,
    /// The codecs the viewer decodes (bit id − 1, §3.3).
    pub codecs: CodecSet,
    /// The codec the viewer asks for, which the host honours when it can.
    pub preference: CodecPreference,
}

impl DmOffer {
    pub fn encode(&self) -> [u8; DM_OFFER_LEN] {
        let mut out = [0u8; DM_OFFER_LEN];
        let flags = if self.want_input { FLAG_INPUT_LANE } else { 0 };
        out[..12].copy_from_slice(&prefix(KIND_DM_OFFER, flags, self.offer_id));
        out[12..16].copy_from_slice(&self.viewer_conn_id.to_be_bytes());
        out[16..48].copy_from_slice(&self.public_key);
        match self.target {
            IpAddr::V4(v4) => {
                out[48] = 4;
                out[52..56].copy_from_slice(&v4.octets());
            }
            IpAddr::V6(v6) => {
                out[48] = 6;
                out[52..68].copy_from_slice(&v6.octets());
            }
        }
        out[50..52].copy_from_slice(&self.max_datagram.to_be_bytes());
        encode_codecs(self.codecs, self.preference, &mut out);
        out
    }

    /// A version 1 DM_OFFER of the right length; None when it is structurally malformed (§3.2 step 3).
    fn decode_v1(bytes: &[u8]) -> Option<Self> {
        let DmStandaloneOffer {
            offer_id,
            want_input,
            viewer_conn_id,
            public_key,
            max_datagram,
            codecs,
            preference,
        } = DmStandaloneOffer::beside_the_target(bytes)?;
        let target = match bytes[48] {
            4 if is_zero(&bytes[56..68]) => {
                IpAddr::V4(Ipv4Addr::new(bytes[52], bytes[53], bytes[54], bytes[55]))
            }
            6 => IpAddr::V6(Ipv6Addr::from(
                <[u8; 16]>::try_from(&bytes[52..68]).expect("sixteen bytes"),
            )),
            _ => return None,
        };
        Some(Self {
            offer_id,
            want_input,
            viewer_conn_id,
            public_key,
            target,
            max_datagram,
            codecs,
            preference,
        })
    }
}

/// DM_OFFER of version 2, viewer → host: the version 1 layout and length (§3.3) with dm_version 2. It names no
/// target, since the host's address list says where the media goes: target_family and target_ip are zero, and
/// max_datagram is the largest datagram the attempt may use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DmStandaloneOffer {
    pub offer_id: u32,
    pub want_input: bool,
    pub viewer_conn_id: u32,
    pub public_key: [u8; 32],
    pub max_datagram: u16,
    /// The codecs the viewer decodes (bit id − 1, §3.3).
    pub codecs: CodecSet,
    /// The codec the viewer asks for, which the host honours when it can.
    pub preference: CodecPreference,
}

impl DmStandaloneOffer {
    pub fn encode(&self) -> [u8; DM_OFFER_LEN] {
        let mut out = [0u8; DM_OFFER_LEN];
        let flags = if self.want_input { FLAG_INPUT_LANE } else { 0 };
        out[..12].copy_from_slice(&prefix(KIND_DM_OFFER, flags, self.offer_id));
        mark_version(DmVersion::V2, &mut out);
        out[12..16].copy_from_slice(&self.viewer_conn_id.to_be_bytes());
        out[16..48].copy_from_slice(&self.public_key);
        out[50..52].copy_from_slice(&self.max_datagram.to_be_bytes());
        encode_codecs(self.codecs, self.preference, &mut out);
        out
    }

    /// A version 2 DM_OFFER of the right length; None when it is structurally malformed, which an offer that
    /// names a target is: a viewer never chooses the address a version 2 host binds or answers on.
    fn decode(bytes: &[u8]) -> Option<Self> {
        let offer = Self::beside_the_target(bytes)?;
        (bytes[48] == 0 && is_zero(&bytes[52..68])).then_some(offer)
    }

    /// What an offer of either version holds beside its target (§3.3), by one set of rules: the length, the
    /// flags, the codecs, the reserved bytes and the two ids. None when one of them is malformed.
    fn beside_the_target(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != DM_OFFER_LEN || bytes[7] & !FLAG_INPUT_LANE != 0 || bytes[49] != 0 {
            return None;
        }
        let codecs = CodecSet::from_bits(u16_at(bytes, 68))?;
        let preference = CodecPreference::from_id(bytes[70])?;
        if bytes[71] != 0 {
            return None;
        }
        let offer_id = offer_id_of(bytes);
        let viewer_conn_id = u32_at(bytes, 12);
        if offer_id == 0 || viewer_conn_id == 0 {
            return None;
        }
        Some(Self {
            offer_id,
            want_input: bytes[7] & FLAG_INPUT_LANE != 0,
            viewer_conn_id,
            public_key: bytes[16..48].try_into().expect("32 bytes"),
            max_datagram: u16_at(bytes, 50),
            codecs,
            preference,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum AnswerStatus {
    Accepted = 0,
    Unsupported = 1,
    BindFailed = 2,
    RateLimited = 3,
    InvalidOffer = 4,
    TargetRefused = 5,
}

impl AnswerStatus {
    fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            0 => Self::Accepted,
            1 => Self::Unsupported,
            2 => Self::BindFailed,
            3 => Self::RateLimited,
            4 => Self::InvalidOffer,
            5 => Self::TargetRefused,
            _ => return None,
        })
    }

    /// The viewer's failure reason for a refused answer (§12.1).
    pub fn reason(self) -> Reason {
        match self {
            Self::Accepted => Reason::None,
            Self::Unsupported => Reason::Unsupported,
            Self::BindFailed => Reason::BindFailed,
            Self::RateLimited => Reason::RateLimited,
            Self::InvalidOffer => Reason::InvalidOffer,
            Self::TargetRefused => Reason::TargetRefused,
        }
    }
}

/// DM_ANSWER, host → viewer (§3.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DmAnswer {
    pub offer_id: u32,
    pub status: AnswerStatus,
    pub host_conn_id: u32,
    pub public_key: [u8; 32],
    pub udp_port: u16,
    pub datagram_size: u16,
    pub input_accepted: bool,
    pub codec: u8,
}

impl DmAnswer {
    pub fn refused(offer_id: u32, status: AnswerStatus) -> Self {
        Self {
            offer_id,
            status,
            host_conn_id: 0,
            public_key: [0; 32],
            udp_port: 0,
            datagram_size: 0,
            input_accepted: false,
            codec: 0,
        }
    }

    pub fn encode(&self) -> [u8; DM_ANSWER_LEN] {
        let mut out = [0u8; DM_ANSWER_LEN];
        out[..12].copy_from_slice(&prefix(KIND_DM_ANSWER, self.status as u8, self.offer_id));
        out[12..16].copy_from_slice(&self.host_conn_id.to_be_bytes());
        out[16..48].copy_from_slice(&self.public_key);
        out[48..50].copy_from_slice(&self.udp_port.to_be_bytes());
        out[50..52].copy_from_slice(&self.datagram_size.to_be_bytes());
        out[52] = if self.input_accepted {
            FLAG_INPUT_LANE
        } else {
            0
        };
        out[53] = self.codec;
        out
    }

    /// A structurally valid version 1 DM_ANSWER; consistency with the offer is checked by the viewer.
    fn decode_v1(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != DM_ANSWER_LEN
            || bytes[52] & !FLAG_INPUT_LANE != 0
            || !is_zero(&bytes[54..56])
        {
            return None;
        }
        let status = AnswerStatus::from_code(bytes[7])?;
        let answer = Self {
            offer_id: offer_id_of(bytes),
            status,
            host_conn_id: u32_at(bytes, 12),
            public_key: bytes[16..48].try_into().expect("32 bytes"),
            udp_port: u16_at(bytes, 48),
            datagram_size: u16_at(bytes, 50),
            input_accepted: bytes[52] & FLAG_INPUT_LANE != 0,
            codec: bytes[53],
        };
        if status != AnswerStatus::Accepted && !is_zero(&bytes[12..54]) {
            return None;
        }
        Some(answer)
    }
}

/// DM_STATE states (§3.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum ViewerState {
    Presenting = 1,
    Failed = 2,
    Stopped = 3,
    InputLaneOff = 4,
    InputLaneOn = 5,
}

impl ViewerState {
    fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            1 => Self::Presenting,
            2 => Self::Failed,
            3 => Self::Stopped,
            4 => Self::InputLaneOff,
            5 => Self::InputLaneOn,
            _ => return None,
        })
    }

    fn requires_zero_reason(self) -> bool {
        matches!(self, Self::Presenting | Self::InputLaneOn)
    }
}

/// DM_STATE, viewer → host (§3.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DmState {
    pub offer_id: u32,
    pub state: ViewerState,
    pub reason: Reason,
}

impl DmState {
    pub fn encode(&self) -> [u8; DM_STATE_LEN] {
        let mut out = [0u8; DM_STATE_LEN];
        out[..12].copy_from_slice(&prefix(KIND_DM_STATE, self.state as u8, self.offer_id));
        out[12] = self.reason.code();
        out
    }

    fn decode_v1(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != DM_STATE_LEN || !is_zero(&bytes[13..16]) {
            return None;
        }
        let state = ViewerState::from_code(bytes[7])?;
        let reason = Reason::from_code(bytes[12])?;
        if state.requires_zero_reason() && reason != Reason::None {
            return None;
        }
        Some(Self {
            offer_id: offer_id_of(bytes),
            state,
            reason,
        })
    }
}

/// DM_HOST_STATE states (§3.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum HostState {
    WebrtcPaused = 1,
    Stopped = 2,
    InputLaneOff = 3,
    InputLaneOn = 4,
}

impl HostState {
    fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            1 => Self::WebrtcPaused,
            2 => Self::Stopped,
            3 => Self::InputLaneOff,
            4 => Self::InputLaneOn,
            _ => return None,
        })
    }

    fn carries_order(self) -> bool {
        matches!(self, Self::Stopped | Self::InputLaneOff)
    }

    fn requires_zero_reason(self) -> bool {
        matches!(self, Self::WebrtcPaused | Self::InputLaneOn)
    }
}

/// DM_HOST_STATE, host → viewer (§3.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DmHostState {
    pub offer_id: u32,
    pub state: HostState,
    pub reason: Reason,
    pub input_last_order: u32,
}

impl DmHostState {
    pub fn encode(&self) -> [u8; DM_HOST_STATE_LEN] {
        let mut out = [0u8; DM_HOST_STATE_LEN];
        out[..12].copy_from_slice(&prefix(KIND_DM_HOST_STATE, self.state as u8, self.offer_id));
        out[12] = self.reason.code();
        out[16..20].copy_from_slice(&self.input_last_order.to_be_bytes());
        out
    }

    fn decode_v1(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != DM_HOST_STATE_LEN || !is_zero(&bytes[13..16]) {
            return None;
        }
        let state = HostState::from_code(bytes[7])?;
        let reason = Reason::from_code(bytes[12])?;
        let input_last_order = u32_at(bytes, 16);
        if (state.requires_zero_reason() && reason != Reason::None)
            || (!state.carries_order() && input_last_order != 0)
        {
            return None;
        }
        Some(Self {
            offer_id: offer_id_of(bytes),
            state,
            reason,
            input_last_order,
        })
    }
}

/// What the host does with a message for which `is_dm_control` is true (§3.2 parse order).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HostMessage {
    /// Length outside 12-128: Direct media turns off for the session, nothing is answered.
    TurnOff,
    /// A dm_version other than the host's own (≠ 1 for a version 1 host): a DM_OFFER is answered unsupported
    /// with its offer_id; a DM_STATE is ignored.
    OtherVersion {
        is_offer: bool,
        offer_id: u32,
    },
    /// A structurally malformed message of the host's version: an offer is answered invalid_offer, then Direct
    /// media turns off for the session.
    Malformed {
        is_offer: bool,
        offer_id: u32,
    },
    Offer(DmOffer),
    /// Only a version 2 host's parse gives this, and only a version 1 host's gives `Offer`.
    StandaloneOffer(DmStandaloneOffer),
    State(DmState),
}

/// The parse order of a version 1 host (§3.2).
pub(crate) fn parse_viewer_message(bytes: &[u8]) -> HostMessage {
    parse_viewer(DmVersion::V1, bytes)
}

/// The same order for a version 2 host, to which dm_version 1 is the other version.
pub(crate) fn parse_viewer_message_v2(bytes: &[u8]) -> HostMessage {
    parse_viewer(DmVersion::V2, bytes)
}

fn parse_viewer(version: DmVersion, bytes: &[u8]) -> HostMessage {
    if !(DM_MIN_LEN..=DM_MAX_LEN).contains(&bytes.len()) {
        return HostMessage::TurnOff;
    }
    let is_offer = bytes[5] == KIND_DM_OFFER;
    let offer_id = offer_id_of(bytes);
    if bytes[6] != version.dm_version() {
        return HostMessage::OtherVersion { is_offer, offer_id };
    }
    let parsed = match (is_offer, version) {
        (true, DmVersion::V1) => DmOffer::decode_v1(bytes).map(HostMessage::Offer),
        (true, DmVersion::V2) => DmStandaloneOffer::decode(bytes).map(HostMessage::StandaloneOffer),
        (false, _) => DmState::decode_v1(bytes).map(HostMessage::State),
    };
    parsed.unwrap_or(HostMessage::Malformed { is_offer, offer_id })
}

/// What the viewer does with a DM message from the host (§3.2, viewer parse order).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ViewerMessage {
    /// DM_ANSWER with a dm_version other than the viewer's own: counts as unsupported for its offer.
    AnswerOtherVersion {
        offer_id: u32,
    },
    /// DM_HOST_STATE with another dm_version: ignored.
    HostStateOtherVersion,
    /// A malformed message of the viewer's version: fails the attempt with invalid_answer when it names the
    /// current offer.
    Malformed {
        offer_id: u32,
    },
    Answer(DmAnswer),
    HostState(DmHostState),
}

/// None unless the bytes are an RDXI version 1 message of kind 0x85 or 0x86 with 12-128 bytes. The parse order
/// of a version 1 viewer (§3.2).
pub(crate) fn parse_host_message(bytes: &[u8]) -> Option<ViewerMessage> {
    parse_host(DmVersion::V1, bytes)
}

/// The same order for a version 2 viewer, to which dm_version 1 is the other version. DM_ANSWER and
/// DM_HOST_STATE keep their version 1 layouts.
pub(crate) fn parse_host_message_v2(bytes: &[u8]) -> Option<ViewerMessage> {
    parse_host(DmVersion::V2, bytes)
}

fn parse_host(version: DmVersion, bytes: &[u8]) -> Option<ViewerMessage> {
    if !is_dm_host_message(bytes) || !(DM_MIN_LEN..=DM_MAX_LEN).contains(&bytes.len()) {
        return None;
    }
    // An address list is no answer and no state: it is read with the caller's word on each of its entries
    // (`ViewerEngine::paths`), never here, where it would be taken without one.
    if bytes[5] == KIND_DM_PATHS {
        return None;
    }
    let is_answer = bytes[5] == KIND_DM_ANSWER;
    let offer_id = offer_id_of(bytes);
    if bytes[6] != version.dm_version() {
        return Some(if is_answer {
            ViewerMessage::AnswerOtherVersion { offer_id }
        } else {
            ViewerMessage::HostStateOtherVersion
        });
    }
    let parsed = if is_answer {
        DmAnswer::decode_v1(bytes).map(ViewerMessage::Answer)
    } else {
        DmHostState::decode_v1(bytes).map(ViewerMessage::HostState)
    };
    Some(parsed.unwrap_or(ViewerMessage::Malformed { offer_id }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::addr::tests::{v4, v6};
    use crate::codec::{CodecPreference, CodecSet, VideoCodec};

    fn offer() -> DmOffer {
        DmOffer {
            offer_id: 0x0102_0304,
            want_input: true,
            viewer_conn_id: 0x0a0b_0c0d,
            public_key: [7; 32],
            target: v4(192, 0, 2, 9),
            max_datagram: 1400,
            codecs: CodecSet::H264_ONLY,
            preference: CodecPreference::Automatic,
        }
    }

    #[test]
    fn is_dm_control_recognizes_only_viewer_kinds() {
        let bytes = offer().encode();
        assert!(is_dm_control(&bytes));
        assert!(is_dm_control(b"RDXI\x01\x43"));
        assert!(!is_dm_control(b"RDXI\x01\x41\x04\xd4\x03\x20"), "viewport");
        assert!(!is_dm_control(b"RDXI\x01\x40\x00"), "cursor mode");
        assert!(!is_dm_control(b"RDXI\x01\x85"), "host kind");
        assert!(!is_dm_control(b"RDXI\x02\x42"));
        assert!(!is_dm_control(b"RDXI\x01"));
        assert!(!is_dm_control(b""));
    }

    #[test]
    fn offer_layout_is_exact() {
        let bytes = offer().encode();
        assert_eq!(&bytes[..12], b"RDXI\x01\x42\x01\x01\x01\x02\x03\x04");
        assert_eq!(&bytes[12..16], &[0x0a, 0x0b, 0x0c, 0x0d]);
        assert_eq!(bytes[48], 4);
        assert_eq!(&bytes[50..52], &1400u16.to_be_bytes());
        assert_eq!(&bytes[52..56], &[192, 0, 2, 9]);
        assert!(bytes[56..68].iter().all(|b| *b == 0));
        assert_eq!(&bytes[68..72], &[0, 1, 0, 0]);
        assert_eq!(parse_viewer_message(&bytes), HostMessage::Offer(offer()));
        let mut six = offer();
        six.target = v6([0x2001, 0xdb8, 0, 0, 0, 0, 0, 3]);
        six.want_input = false;
        let encoded = six.encode();
        assert_eq!(encoded[7], 0);
        assert_eq!(encoded[48], 6);
        assert_eq!(parse_viewer_message(&encoded), HostMessage::Offer(six));
    }

    #[test]
    fn host_parse_order_follows_section_3_2() {
        let good = offer().encode();
        assert_eq!(parse_viewer_message(&good[..11]), HostMessage::TurnOff);
        assert_eq!(
            parse_viewer_message(&[good.as_slice(), &[0u8; 57]].concat()),
            HostMessage::TurnOff
        );
        let mut other = good;
        other[6] = 2;
        assert_eq!(
            parse_viewer_message(&other),
            HostMessage::OtherVersion {
                is_offer: true,
                offer_id: 0x0102_0304
            }
        );
        let mut short_other = good[..12].to_vec();
        short_other[6] = 9;
        assert_eq!(
            parse_viewer_message(&short_other),
            HostMessage::OtherVersion {
                is_offer: true,
                offer_id: 0x0102_0304
            }
        );
        let malformed = |mutate: &dyn Fn(&mut Vec<u8>)| {
            let mut bytes = good.to_vec();
            mutate(&mut bytes);
            parse_viewer_message(&bytes)
        };
        let expected = HostMessage::Malformed {
            is_offer: true,
            offer_id: 0x0102_0304,
        };
        assert_eq!(malformed(&|b| b.truncate(71)), expected);
        assert_eq!(malformed(&|b| b.push(0)), expected);
        assert_eq!(malformed(&|b| b[7] = 3), expected, "unknown flag bit");
        assert_eq!(malformed(&|b| b[49] = 1), expected);
        assert_eq!(malformed(&|b| b[48] = 5), expected);
        assert_eq!(
            malformed(&|b| b[60] = 1),
            expected,
            "IPv4 with nonzero tail"
        );
        assert_eq!(malformed(&|b| b[69] = 9), expected, "reserved codec bit 3");
        assert_eq!(malformed(&|b| b[69] = 33), expected, "unknown codec bit 5");
        assert_eq!(malformed(&|b| b[70] = 4), expected, "reserved preference 4");
        assert_eq!(malformed(&|b| b[70] = 6), expected, "unknown preference 6");
        assert_eq!(malformed(&|b| b[71] = 1), expected);
        assert_eq!(malformed(&|b| b[12..16].fill(0)), expected, "zero conn id");
        assert_eq!(
            malformed(&|b| b[8..12].fill(0)),
            HostMessage::Malformed {
                is_offer: true,
                offer_id: 0
            },
            "zero offer id"
        );
        let mut lacks_h264 = offer();
        lacks_h264.codecs = CodecSet::of(&[VideoCodec::Hevc]);
        assert_eq!(
            parse_viewer_message(&lacks_h264.encode()),
            HostMessage::Offer(lacks_h264),
            "the host, not the parser, refuses an offer it shares no codec with"
        );
    }

    /// The standalone Direct session design, "Direct version 2: key binding": the version 1 layout with
    /// dm_version 2 and no target. An offer that names one is malformed, so no viewer chooses a host's address.
    #[test]
    fn a_version_2_offer_keeps_the_layout_and_names_no_target() {
        let standalone = DmStandaloneOffer {
            offer_id: 0x0102_0304,
            want_input: true,
            viewer_conn_id: 0x0a0b_0c0d,
            public_key: [7; 32],
            max_datagram: 1200,
            codecs: CodecSet::H264_ONLY,
            preference: CodecPreference::Automatic,
        };
        let bytes = standalone.encode();
        assert_eq!(&bytes[..12], b"RDXI\x01\x42\x02\x01\x01\x02\x03\x04");
        assert_eq!(&bytes[12..16], &[0x0a, 0x0b, 0x0c, 0x0d]);
        assert_eq!(&bytes[16..48], &[7; 32]);
        assert_eq!(&bytes[48..52], &[0, 0, 0x04, 0xb0]);
        assert!(bytes[52..68].iter().all(|b| *b == 0));
        assert_eq!(&bytes[68..72], &[0, 1, 0, 0]);
        assert_eq!(
            parse_viewer_message_v2(&bytes),
            HostMessage::StandaloneOffer(standalone.clone())
        );
        let every_codec = DmStandaloneOffer {
            codecs: CodecSet::of(&VideoCodec::ALL),
            preference: CodecPreference::Prefer(VideoCodec::Av1),
            ..standalone.clone()
        };
        let encoded = every_codec.encode();
        assert_eq!(
            &encoded[68..72],
            &[0, 23, 3, 0],
            "codecs (H264|HEVC|AV1|HEVC444 = 0x17), then the preference"
        );
        assert_eq!(
            parse_viewer_message_v2(&encoded),
            HostMessage::StandaloneOffer(every_codec)
        );
        let malformed = HostMessage::Malformed {
            is_offer: true,
            offer_id: 0x0102_0304,
        };
        // Reserved bit 3 (8), unknown bit 5 (32), reserved codec id 4 (retired PyroWave), and
        // unknown preference 6 are rejected as malformed.
        for (at, value) in [(69, 8), (69, 32), (68, 1), (70, 4), (70, 6), (71, 1)] {
            let mut odd = encoded;
            odd[at] = value;
            assert_eq!(parse_viewer_message_v2(&odd), malformed, "byte {at}");
        }
        for (at, value) in [(48, 4), (48, 6), (49, 1), (52, 192), (67, 1)] {
            let mut named = bytes;
            named[at] = value;
            assert_eq!(parse_viewer_message_v2(&named), malformed, "byte {at}");
        }
        let mut relabelled = offer().encode();
        relabelled[6] = 2;
        assert_eq!(
            parse_viewer_message_v2(&relabelled),
            malformed,
            "a version 1 offer marked as version 2 still names its target"
        );
    }

    #[test]
    fn states_round_trip_and_reject_malformed_content() {
        let state = DmState {
            offer_id: 9,
            state: ViewerState::Failed,
            reason: Reason::LossStorm,
        };
        let bytes = state.encode();
        assert_eq!(bytes.len(), 16);
        assert_eq!(&bytes[..12], b"RDXI\x01\x43\x01\x02\x00\x00\x00\x09");
        assert_eq!(bytes[12], 3);
        assert_eq!(parse_viewer_message(&bytes), HostMessage::State(state));
        let malformed = HostMessage::Malformed {
            is_offer: false,
            offer_id: 9,
        };
        let mut unknown_state = bytes;
        unknown_state[7] = 6;
        assert_eq!(parse_viewer_message(&unknown_state), malformed);
        let mut unknown_reason = bytes;
        unknown_reason[12] = 26;
        assert_eq!(parse_viewer_message(&unknown_reason), malformed);
        let mut reserved = bytes;
        reserved[15] = 1;
        assert_eq!(parse_viewer_message(&reserved), malformed);
        let presenting_with_reason = DmState {
            offer_id: 9,
            state: ViewerState::Presenting,
            reason: Reason::None,
        }
        .encode();
        let mut bad = presenting_with_reason;
        bad[12] = 2;
        assert_eq!(parse_viewer_message(&bad), malformed);

        let host = DmHostState {
            offer_id: 5,
            state: HostState::Stopped,
            reason: Reason::NoHello,
            input_last_order: 77,
        };
        let encoded = host.encode();
        assert_eq!(encoded.len(), 20);
        assert_eq!(&encoded[..8], b"RDXI\x01\x86\x01\x02");
        assert_eq!(
            parse_host_message(&encoded),
            Some(ViewerMessage::HostState(host))
        );
        let paused = DmHostState {
            offer_id: 5,
            state: HostState::WebrtcPaused,
            reason: Reason::None,
            input_last_order: 0,
        };
        let mut with_order = paused.encode();
        with_order[19] = 1;
        assert_eq!(
            parse_host_message(&with_order),
            Some(ViewerMessage::Malformed { offer_id: 5 })
        );
    }

    #[test]
    fn answers_round_trip_and_refusals_carry_only_status() {
        let accepted = DmAnswer {
            offer_id: 3,
            status: AnswerStatus::Accepted,
            host_conn_id: 44,
            public_key: [9; 32],
            udp_port: PUBLIC_PORT,
            datagram_size: 1400,
            input_accepted: true,
            codec: 1,
        };
        let bytes = accepted.encode();
        assert_eq!(bytes.len(), 56);
        assert_eq!(&bytes[48..50], &PUBLIC_PORT.to_be_bytes());
        assert_eq!(
            parse_host_message(&bytes),
            Some(ViewerMessage::Answer(accepted))
        );
        let refused = DmAnswer::refused(3, AnswerStatus::RateLimited);
        let encoded = refused.encode();
        assert!(encoded[12..].iter().all(|b| *b == 0));
        assert_eq!(
            parse_host_message(&encoded),
            Some(ViewerMessage::Answer(refused))
        );
        let mut refused_with_port = encoded;
        refused_with_port[49] = 1;
        assert_eq!(
            parse_host_message(&refused_with_port),
            Some(ViewerMessage::Malformed { offer_id: 3 })
        );
        let mut other = bytes;
        other[6] = 7;
        assert_eq!(
            parse_host_message(&other),
            Some(ViewerMessage::AnswerOtherVersion { offer_id: 3 })
        );
        assert_eq!(parse_host_message(&bytes[..11]), None);
        assert_eq!(parse_host_message(&offer().encode()), None, "viewer kind");
    }
}
