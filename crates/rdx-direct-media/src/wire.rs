//! UDP wire format (§5): Direct's packet types, its table of them for the pre-AEAD checks, and its own bodies. The
//! clear header, the checks themselves, seal and open, the shard header and the bodies the guest's datagram lane
//! shares (PING, PONG, FEEDBACK, RECOVER) are the packet core's (`rdx-datagram`).

use rdx_datagram::PacketTable;

use crate::codec::VideoCodec;
use crate::consts::*;
use crate::crypto::{PacketKey, ReplayWindow};
use crate::rdxi::{self, InputClass};
use crate::reason::Reason;

pub(crate) use rdx_datagram::{
    EcnFeedback, Feedback, Header, Ping, Pong, Recover, RecoverReason, ShardHeader, FEEDBACK_BODY,
    FLAG_KEY, FLAG_PARITY, FLAG_RECOVERY, RECOVER_BODY,
};

pub(crate) const VFLAGS_V1: u8 = 0x40;

pub(crate) const HELLO: u8 = 0x01;
pub(crate) const CHALLENGE: u8 = 0x02;
pub(crate) const CHALLENGE_ACK: u8 = 0x03;
pub(crate) const PING: u8 = 0x08;
pub(crate) const PONG: u8 = 0x09;
pub(crate) const VIDEO: u8 = 0x10;
pub(crate) const VIDEO_RETX: u8 = 0x11;
pub(crate) const FEEDBACK: u8 = 0x20;
pub(crate) const INPUT: u8 = 0x21;
pub(crate) const HOST_ACK: u8 = 0x22;
pub(crate) const NACK: u8 = 0x23;
pub(crate) const RECOVER: u8 = 0x24;
/// Version 2 only: no version 1 attempt sends or takes one.
pub(crate) const GRANT: u8 = crate::v2::PACKET_GRANT;
/// Version 2 only, and only in a session that settled `audio` (the Direct audio design, §4.1).
pub(crate) const AUDIO: u8 = crate::v2::PACKET_AUDIO;
/// Version 2 only, viewer to host, only while the host enables `takes_mic` (`MIC_STATE::Active`).
pub(crate) const MIC_AUDIO: u8 = crate::v2::PACKET_MIC_AUDIO;
pub(crate) const CLOSE: u8 = 0x3F;

pub(crate) const CHALLENGE_BODY: usize = 32;
pub(crate) const CHALLENGE_ACK_BODY: usize = 16;
pub(crate) const HOST_ACK_BODY: usize = 21;
pub(crate) const NACK_BODY: usize = 72;
/// The most index runs one NACK names (§5.17).
pub(crate) const NACK_RUNS: usize = 16;
pub(crate) const CLOSE_BODY: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Direction {
    ViewerToHost,
    HostToViewer,
}

/// The direction of a packet type in an attempt whose packets carry `vflags`.
fn direction_of(vflags: u8, packet_type: u8, options: WireOptions) -> Option<Direction> {
    let is_v2 = vflags == crate::v2::VFLAGS_V2;
    match packet_type {
        HELLO | CHALLENGE_ACK | PING | FEEDBACK | INPUT | NACK | RECOVER => {
            Some(Direction::ViewerToHost)
        }
        CHALLENGE | PONG | VIDEO | VIDEO_RETX | HOST_ACK => Some(Direction::HostToViewer),
        // To a version 1 attempt a GRANT is a type like any other it does not know.
        GRANT if is_v2 => Some(Direction::HostToViewer),
        // So is an AUDIO to every attempt whose session did not settle `audio`: it is dropped before the open.
        AUDIO if is_v2 && options.takes_audio => Some(Direction::HostToViewer),
        // MIC_AUDIO (0x31) is dropped pre-AEAD unless the host has armed microphone capture (`takes_mic`).
        MIC_AUDIO if is_v2 && options.takes_mic => Some(Direction::ViewerToHost),
        _ => None,
    }
}

// The clear header, the body and the tag, as the packet table of the design gives them.
const _: () = assert!(crate::v2::GRANT_PACKET_LEN == OVERHEAD + crate::v2::GRANT_BODY_LEN);

/// Negotiated wire-format options for `Table::length_ok` / `Table::takes`.
/// All default to `false` so legacy sessions keep the exact fixed-size wire rules.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct WireOptions {
    pub takes_audio: bool,
    pub takes_mic: bool,
    pub compact_ping: bool,
    pub unpadded_video: bool,
    pub allow_stepped_mtu: bool,
}

/// Packet size rule of §5.4 step 5, plus negotiated compact PING/PONG and unpadded VIDEO shards.
fn size_ok(packet_type: u8, length: usize, datagram_size: usize, options: WireOptions) -> bool {
    match packet_type {
        HELLO => length == datagram_size,
        PING | PONG => {
            if options.compact_ping {
                (COMPACT_PING_LEN..=datagram_size).contains(&length)
            } else if options.allow_stepped_mtu {
                length == datagram_size || is_stepped_datagram_rung(length, datagram_size)
            } else {
                length == datagram_size
            }
        }
        VIDEO | VIDEO_RETX => {
            if options.unpadded_video {
                (OVERHEAD + SHARD_HEADER_LEN + 1..=datagram_size).contains(&length)
            } else if options.allow_stepped_mtu {
                length == datagram_size || is_stepped_datagram_rung(length, datagram_size)
            } else {
                length == datagram_size
            }
        }
        CHALLENGE => length == OVERHEAD + CHALLENGE_BODY,
        CHALLENGE_ACK => length == OVERHEAD + CHALLENGE_ACK_BODY,
        FEEDBACK => length == OVERHEAD + FEEDBACK_BODY,
        HOST_ACK => length == OVERHEAD + HOST_ACK_BODY,
        RECOVER => length == OVERHEAD + RECOVER_BODY,
        NACK => length == OVERHEAD + NACK_BODY,
        CLOSE => length == OVERHEAD + CLOSE_BODY,
        GRANT => length == crate::v2::GRANT_PACKET_LEN,
        AUDIO | MIC_AUDIO => {
            (crate::v2::AUDIO_PACKET_MIN_LEN..=crate::v2::AUDIO_PACKET_MAX_LEN).contains(&length)
        }
        INPUT => length <= INPUT_PACKET_MAX,
        _ => false,
    }
}

/// Direct's packet table for one receiver (§5.2, §5.4 steps 3 and 5): the types valid in its direction for an
/// attempt whose packets carry `vflags` (CLOSE in both), and each type's length.
struct Table {
    vflags: u8,
    receiving: Direction,
    options: WireOptions,
}

impl PacketTable for Table {
    fn takes(&self, packet_type: u8) -> bool {
        packet_type == CLOSE
            || direction_of(self.vflags, packet_type, self.options) == Some(self.receiving)
    }

    fn length_ok(&self, packet_type: u8, length: usize, datagram_size: usize) -> bool {
        size_ok(packet_type, length, datagram_size, self.options)
    }
}

/// §5.4 steps 1-5 for a version 1 attempt: pure checks before anything else happens.
#[cfg(any(test, feature = "sim"))]
pub(crate) fn precheck(
    bytes: &[u8],
    receiving: Direction,
    own_conn_id: u32,
    datagram_size: usize,
) -> Option<Header> {
    precheck_marked(
        VFLAGS_V1,
        bytes,
        receiving,
        own_conn_id,
        datagram_size,
        false,
    )
}

/// §5.4 steps 1-5 for an attempt whose packets carry `vflags`. A packet of the other Direct version stops at
/// step 2, like any other that is not this attempt's.
#[cfg(any(test, feature = "sim"))]
fn precheck_marked(
    vflags: u8,
    bytes: &[u8],
    receiving: Direction,
    own_conn_id: u32,
    datagram_size: usize,
    takes_audio: bool,
) -> Option<Header> {
    let table = Table {
        vflags,
        receiving,
        options: WireOptions {
            takes_audio,
            ..WireOptions::default()
        },
    };
    rdx_datagram::precheck(bytes, vflags, &table, own_conn_id, datagram_size)
}

/// §5.4 steps 1-8: checks, replay pre-check, AEAD open, replay update. Returns the header and the plaintext.
/// AUDIO is a type this open does not know: see `open_packet_taking`.
pub(crate) fn open_packet<'a>(
    bytes: &'a mut [u8],
    receiving: Direction,
    own_conn_id: u32,
    datagram_size: usize,
    key: &PacketKey,
    replay: &mut ReplayWindow,
) -> Option<(Header, &'a [u8])> {
    open_packet_with(
        bytes,
        receiving,
        own_conn_id,
        datagram_size,
        key,
        replay,
        WireOptions::default(),
    )
}

/// `open_packet` with negotiated Direct v2 wire options (`takes_audio`, `compact_ping`, `unpadded_video`).
pub(crate) fn open_packet_with<'a>(
    bytes: &'a mut [u8],
    receiving: Direction,
    own_conn_id: u32,
    datagram_size: usize,
    key: &PacketKey,
    replay: &mut ReplayWindow,
    options: WireOptions,
) -> Option<(Header, &'a [u8])> {
    let table = Table {
        vflags: key.vflags(),
        receiving,
        options,
    };
    rdx_datagram::open(
        bytes,
        &table,
        own_conn_id,
        datagram_size,
        key.core(),
        replay,
    )
}

/// `open_packet` without the replay update, for a receiver that keeps more than one window: `is_fresh` is the
/// replay pre-check (§4.5), and the caller records the number where it belongs once the packet opened. A host
/// attempt keeps one window for its validated source and one for every other source and listener (§6.3): an
/// on-path sender that copies the viewer's packets and sends them from another address first would otherwise make
/// the host drop the genuine ones as replays.
pub(crate) fn open_packet_checked_with<'a>(
    bytes: &'a mut [u8],
    receiving: Direction,
    own_conn_id: u32,
    datagram_size: usize,
    key: &PacketKey,
    options: WireOptions,
    is_fresh: impl FnOnce(u64) -> bool,
) -> Option<(Header, &'a [u8])> {
    let table = Table {
        vflags: key.vflags(),
        receiving,
        options,
    };
    rdx_datagram::open_unrecorded(
        bytes,
        &table,
        own_conn_id,
        datagram_size,
        key.core(),
        is_fresh,
    )
}

/// Seals header ‖ body into `out` (cleared first); the body is padded with zeros to `body_len`. The header
/// carries the vflags of the key's Direct version, and they are authenticated with the rest of it.
pub(crate) fn seal_packet(
    key: &PacketKey,
    header: Header,
    body: &[u8],
    body_len: usize,
    out: &mut Vec<u8>,
) {
    rdx_datagram::seal(key.core(), header, body, body_len, out);
}

/// Seals a VIDEO / VIDEO_RETX datagram (`Header || ShardHeader || shard_payload || tag`) directly into
/// reusable buffer `out` without an intermediate scratch copy.
pub(crate) fn seal_shard(
    key: &PacketKey,
    header: Header,
    shard_header: &ShardHeader,
    payload: &[u8],
    body_len: usize,
    out: &mut Vec<u8>,
) {
    debug_assert_eq!(SHARD_HEADER_LEN + payload.len(), body_len);
    out.clear();
    out.reserve(HEADER_LEN + body_len + TAG_LEN);
    let encoded_header = header.encode(key.vflags());
    out.extend_from_slice(&encoded_header);
    out.extend_from_slice(&shard_header.encode());
    out.extend_from_slice(payload);
    if out.len() < HEADER_LEN + body_len {
        out.resize(HEADER_LEN + body_len, 0);
    }
    let tag = key
        .core()
        .seal(header.pn, &encoded_header, &mut out[HEADER_LEN..]);
    out.extend_from_slice(&tag);
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([bytes[at], bytes[at + 1]])
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(bytes[at..at + 4].try_into().expect("four bytes"))
}

fn i64_at(bytes: &[u8], at: usize) -> i64 {
    i64::from_be_bytes(bytes[at..at + 8].try_into().expect("eight bytes"))
}

fn is_zero(bytes: &[u8]) -> bool {
    bytes.iter().all(|byte| *byte == 0)
}

/// HELLO body (§5.5): the first 9 bytes; the rest is padding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Hello {
    pub viewer_send_us: i64,
    pub attempt: u8,
}

impl Hello {
    pub fn encode(&self) -> [u8; 9] {
        let mut out = [0u8; 9];
        out[..8].copy_from_slice(&self.viewer_send_us.to_be_bytes());
        out[8] = self.attempt;
        out
    }

    pub fn decode(body: &[u8]) -> Option<Self> {
        if body.len() < 9 || body[8] >= HELLO_ATTEMPTS {
            return None;
        }
        Some(Self {
            viewer_send_us: i64_at(body, 0),
            attempt: body[8],
        })
    }
}

/// CHALLENGE body (§5.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Challenge {
    pub token: [u8; 16],
    pub echoed_viewer_send_us: i64,
    pub host_send_us: i64,
}

impl Challenge {
    pub fn encode(&self) -> [u8; CHALLENGE_BODY] {
        let mut out = [0u8; CHALLENGE_BODY];
        out[..16].copy_from_slice(&self.token);
        out[16..24].copy_from_slice(&self.echoed_viewer_send_us.to_be_bytes());
        out[24..32].copy_from_slice(&self.host_send_us.to_be_bytes());
        out
    }

    pub fn decode(body: &[u8]) -> Option<Self> {
        (body.len() == CHALLENGE_BODY).then(|| Self {
            token: body[..16].try_into().expect("16 bytes"),
            echoed_viewer_send_us: i64_at(body, 16),
            host_send_us: i64_at(body, 24),
        })
    }
}

pub(crate) const KIND_IDR: u8 = 1;
pub(crate) const KIND_P: u8 = 2;

/// Frame blob prefix (§5.10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FramePrefix {
    pub capture_us: i64,
    pub encoded_us: i64,
    /// The codec of the access unit, which is the attempt's: the one the answer named.
    pub codec: VideoCodec,
    pub key: bool,
    pub layout_gen: u16,
}

impl FramePrefix {
    pub fn encode(&self) -> [u8; PREFIX_LEN] {
        let mut out = [0u8; PREFIX_LEN];
        out[..8].copy_from_slice(&self.capture_us.to_be_bytes());
        out[8..16].copy_from_slice(&self.encoded_us.to_be_bytes());
        out[16] = self.codec.id();
        out[17] = if self.key { KIND_IDR } else { KIND_P };
        out[18..20].copy_from_slice(&self.layout_gen.to_be_bytes());
        out
    }

    /// None when the prefix breaks §5.10 or disagrees with the KEY flag.
    pub fn decode(blob: &[u8], key_flag: bool) -> Option<Self> {
        if blob.len() < PREFIX_LEN || !is_zero(&blob[20..24]) {
            return None;
        }
        let codec = VideoCodec::from_id(blob[16])?;
        let key = match blob[17] {
            KIND_IDR => true,
            KIND_P => false,
            _ => return None,
        };
        (key == key_flag).then(|| Self {
            capture_us: i64_at(blob, 0),
            encoded_us: i64_at(blob, 8),
            codec,
            key,
            layout_gen: u16_at(blob, 18),
        })
    }
}

/// NACK body (§5.17): the shards of one frame the viewer asks for again, as runs of indices; no run asks for the
/// whole frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Nack {
    pub frame_id: u32,
    /// (first index, count).
    pub runs: Vec<(u16, u16)>,
}

impl Nack {
    /// The body; runs past NACK_RUNS are left out, and the caller never makes more.
    pub fn encode(&self) -> [u8; NACK_BODY] {
        debug_assert!(self.runs.len() <= NACK_RUNS);
        let runs = &self.runs[..self.runs.len().min(NACK_RUNS)];
        let mut out = [0u8; NACK_BODY];
        out[..4].copy_from_slice(&self.frame_id.to_be_bytes());
        out[4] = runs.len() as u8;
        for (slot, (first, count)) in runs.iter().enumerate() {
            let at = 8 + 4 * slot;
            out[at..at + 2].copy_from_slice(&first.to_be_bytes());
            out[at + 2..at + 4].copy_from_slice(&count.to_be_bytes());
        }
        out
    }

    /// The body with every §5.17 rule checked: a frame id, at most NACK_RUNS runs in ascending order with a gap
    /// between each two, none empty or past MAX_SHARDS, and zeros everywhere else.
    pub fn decode(body: &[u8]) -> Option<Self> {
        if body.len() != NACK_BODY || !is_zero(&body[5..8]) {
            return None;
        }
        let (frame_id, count) = (u32_at(body, 0), body[4] as usize);
        if frame_id == 0 || count > NACK_RUNS || !is_zero(&body[8 + 4 * count..]) {
            return None;
        }
        let mut runs = Vec::with_capacity(count);
        let mut next_free = 0usize;
        for slot in 0..count {
            let (first, length) = (u16_at(body, 8 + 4 * slot), u16_at(body, 10 + 4 * slot));
            let end = first as usize + length as usize;
            let is_after = slot == 0 || first as usize > next_free;
            if length == 0 || end > MAX_SHARDS || !is_after {
                return None;
            }
            next_free = end;
            runs.push((first, length));
        }
        Some(Self { frame_id, runs })
    }
}

/// One INPUT item (§5.13).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InputItem<'a> {
    pub class: InputClass,
    pub order: u32,
    pub lane_seq: u32,
    pub packet: &'a [u8],
}

pub(crate) const INPUT_ITEM_HEADER: usize = 10;
const MAX_RELIABLE_ITEMS: usize = 16;

/// Appends one item to an INPUT body under construction.
pub(crate) fn push_input_item(
    body: &mut Vec<u8>,
    class: InputClass,
    order: u32,
    lane_seq: u32,
    packet: &[u8],
) {
    body.push(class as u8);
    body.extend_from_slice(&order.to_be_bytes());
    body.extend_from_slice(&lane_seq.to_be_bytes());
    body.push(packet.len() as u8);
    body.extend_from_slice(packet);
}

/// Starts an INPUT body; `finish_input` writes the item count.
pub(crate) fn start_input(body: &mut Vec<u8>) {
    body.clear();
    body.extend_from_slice(&[0, 0]);
}

pub(crate) fn finish_input(body: &mut [u8], count: usize) {
    body[0] = count as u8;
}

/// Structural INPUT parse (§5.13): counts, classes, ascending orders, lane_seq rules and exact length. The RDXI
/// framing of each packet is checked by the lane receiver, where a violation has its own consequence (§10.4).
pub(crate) fn decode_input(body: &[u8]) -> Option<Vec<InputItem<'_>>> {
    if body.len() < 2 || body.len() > INPUT_BODY_MAX || body[1] != 0 {
        return None;
    }
    let count = body[0] as usize;
    if !(1..=INPUT_ITEMS_MAX).contains(&count) {
        return None;
    }
    let mut items = Vec::with_capacity(count);
    let (mut at, mut reliable, mut latest) = (2usize, 0usize, 0usize);
    let mut previous_order: Option<u32> = None;
    for _ in 0..count {
        if body.len() < at + INPUT_ITEM_HEADER {
            return None;
        }
        let class = InputClass::from_code(body[at])?;
        let order = u32_at(body, at + 1);
        let lane_seq = u32_at(body, at + 5);
        let length = body[at + 9] as usize;
        if !(rdxi::MIN_LEN..=rdxi::MAX_LEN).contains(&length)
            || body.len() < at + INPUT_ITEM_HEADER + length
        {
            return None;
        }
        if previous_order.is_some_and(|previous| order <= previous) || order == 0 {
            return None;
        }
        match class {
            InputClass::Reliable if lane_seq == 0 => return None,
            InputClass::Latest if lane_seq != 0 => return None,
            InputClass::Reliable => reliable += 1,
            InputClass::Latest => latest += 1,
        }
        let packet = &body[at + INPUT_ITEM_HEADER..at + INPUT_ITEM_HEADER + length];
        items.push(InputItem {
            class,
            order,
            lane_seq,
            packet,
        });
        previous_order = Some(order);
        at += INPUT_ITEM_HEADER + length;
    }
    (at == body.len() && reliable <= MAX_RELIABLE_ITEMS && latest <= 1).then_some(items)
}

/// HOST_ACK body (§5.14).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HostAck {
    pub acked_lane_seq: u32,
    pub acked_order: u32,
    pub host_recv_us: i64,
    pub last_sent_frame_id: u32,
    pub backpressure: bool,
}

impl HostAck {
    pub fn encode(&self) -> [u8; HOST_ACK_BODY] {
        let mut out = [0u8; HOST_ACK_BODY];
        out[..4].copy_from_slice(&self.acked_lane_seq.to_be_bytes());
        out[4..8].copy_from_slice(&self.acked_order.to_be_bytes());
        out[8..16].copy_from_slice(&self.host_recv_us.to_be_bytes());
        out[16..20].copy_from_slice(&self.last_sent_frame_id.to_be_bytes());
        out[20] = u8::from(self.backpressure);
        out
    }

    pub fn decode(body: &[u8]) -> Option<Self> {
        if body.len() != HOST_ACK_BODY || body[20] > 1 {
            return None;
        }
        Some(Self {
            acked_lane_seq: u32_at(body, 0),
            acked_order: u32_at(body, 4),
            host_recv_us: i64_at(body, 8),
            last_sent_frame_id: u32_at(body, 16),
            backpressure: body[20] == 1,
        })
    }
}

/// CLOSE body (§5.15).
pub(crate) fn encode_close(reason: Reason) -> [u8; CLOSE_BODY] {
    [reason.code(), 0, 0, 0]
}

pub(crate) fn decode_close(body: &[u8]) -> Option<Reason> {
    if body.len() != CLOSE_BODY || !is_zero(&body[1..4]) {
        return None;
    }
    Reason::from_code(body[0])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> PacketKey {
        PacketKey::new(crate::v2::DmVersion::V1, &[3; 32], &[5; 12])
    }

    fn sealed(packet_type: u8, conn_id: u32, pn: u64, body: &[u8], body_len: usize) -> Vec<u8> {
        let mut out = Vec::new();
        seal_packet(
            &key(),
            Header {
                packet_type,
                conn_id,
                pn,
            },
            body,
            body_len,
            &mut out,
        );
        out
    }

    #[test]
    fn header_layout_and_round_trip() {
        let header = Header {
            packet_type: VIDEO,
            conn_id: 0x0102_0304,
            pn: 0x0000_0a0b_0c0d_0e0f,
        };
        assert_eq!(
            header.encode(VFLAGS_V1),
            [0x40, 0x10, 1, 2, 3, 4, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f]
        );
        let packet = sealed(
            VIDEO,
            0x0102_0304,
            0x0a0b_0c0d_0e0f,
            &[1, 2, 3],
            1400 - OVERHEAD,
        );
        assert_eq!(packet.len(), 1400);
        assert_eq!(
            precheck(&packet, Direction::HostToViewer, 0x0102_0304, 1400),
            Some(header)
        );
    }

    #[test]
    fn precheck_applies_every_step_in_order() {
        let pong = sealed(PONG, 9, 1, &[], 1200 - OVERHEAD);
        assert!(precheck(&pong, Direction::HostToViewer, 9, 1200).is_some());
        assert!(
            precheck(&pong, Direction::ViewerToHost, 9, 1200).is_none(),
            "wrong direction"
        );
        assert!(
            precheck(&pong, Direction::HostToViewer, 8, 1200).is_none(),
            "conn id"
        );
        assert!(
            precheck(&pong[..1199], Direction::HostToViewer, 9, 1200).is_none(),
            "size"
        );
        assert!(
            precheck(&pong, Direction::HostToViewer, 9, 1100).is_none(),
            "above datagram size"
        );
        let mut vflags = pong.clone();
        vflags[0] = 0x60;
        assert!(
            precheck(&vflags, Direction::HostToViewer, 9, 1200).is_none(),
            "key phase set"
        );
        let mut reserved_type = pong.clone();
        reserved_type[1] = 0x12;
        assert!(
            precheck(&reserved_type, Direction::HostToViewer, 9, 1200).is_none(),
            "a reserved type"
        );
        let close = sealed(CLOSE, 9, 2, &encode_close(Reason::UserStopped), CLOSE_BODY);
        assert_eq!(close.len(), 32);
        assert!(precheck(&close, Direction::HostToViewer, 9, 1200).is_some());
        assert!(precheck(&close, Direction::ViewerToHost, 9, 1200).is_some());
        let input = sealed(INPUT, 9, 3, &[1, 0], 846 - OVERHEAD);
        assert!(precheck(&input, Direction::ViewerToHost, 9, 1400).is_some());
        let too_big = sealed(INPUT, 9, 3, &[1, 0], 847 - OVERHEAD);
        assert!(precheck(&too_big, Direction::ViewerToHost, 9, 1400).is_none());
        assert!(precheck(&[0x40; 27], Direction::ViewerToHost, 9, 1400).is_none());
    }

    /// AUDIO (the Direct audio design, §4.1): host to viewer, in a version 2 attempt whose session settled
    /// `audio`, 49 to 848 bytes whatever the datagram size. Everywhere else it is a type the checks do not know,
    /// and so are the types reserved beside it.
    #[test]
    fn audio_passes_the_checks_only_where_its_session_takes_it() {
        let v2 = PacketKey::new(crate::v2::DmVersion::V2, &[3; 32], &[5; 12]);
        let audio = |packet_type: u8, length: usize| {
            let mut out = Vec::new();
            let header = Header {
                packet_type,
                conn_id: 9,
                pn: 1,
            };
            seal_packet(&v2, header, &[], length - OVERHEAD, &mut out);
            out
        };
        let check = |bytes: &[u8], receiving: Direction, takes_audio: bool| {
            precheck_marked(crate::v2::VFLAGS_V2, bytes, receiving, 9, 1400, takes_audio).is_some()
        };
        let to_viewer = Direction::HostToViewer;
        for length in [49, 50, 400, 847, 848] {
            assert!(check(&audio(AUDIO, length), to_viewer, true), "{length}");
        }
        for length in [28, 48, 849, 1200, 1400] {
            assert!(!check(&audio(AUDIO, length), to_viewer, true), "{length}");
        }
        let packet = audio(AUDIO, 368);
        assert!(!check(&packet, to_viewer, false), "a session without audio");
        assert!(
            !check(&packet, Direction::ViewerToHost, true),
            "toward the host"
        );
        for reserved in crate::v2::RESERVED_AUDIO_PACKETS {
            assert!(
                !check(&audio(reserved, 368), to_viewer, true),
                "{reserved:#x}"
            );
            assert!(!check(&audio(reserved, 368), Direction::ViewerToHost, true));
        }
        let version_1 = sealed(AUDIO, 9, 1, &[], 368 - OVERHEAD);
        assert!(
            precheck_marked(VFLAGS_V1, &version_1, to_viewer, 9, 1400, true).is_none(),
            "a version 1 attempt"
        );
    }

    /// MIC_AUDIO (0x31): viewer to host, V2 only, 49..=848 B, dropped pre-AEAD unless `takes_mic`.
    #[test]
    fn mic_audio_passes_precheck_only_when_v2_viewer_to_host_and_takes_mic() {
        let v2 = PacketKey::new(crate::v2::DmVersion::V2, &[3; 32], &[5; 12]);
        let make = |length: usize| {
            let mut out = Vec::new();
            let header = Header {
                packet_type: MIC_AUDIO,
                conn_id: 9,
                pn: 1,
            };
            seal_packet(&v2, header, &[], length - OVERHEAD, &mut out);
            out
        };
        let check = |vflags: u8, bytes: &[u8], receiving: Direction, takes_mic: bool| {
            let table = Table {
                vflags,
                receiving,
                options: WireOptions {
                    takes_mic,
                    ..WireOptions::default()
                },
            };
            rdx_datagram::precheck(bytes, vflags, &table, 9, 1400).is_some()
        };
        for length in [49, 50, 128, 847, 848] {
            assert!(
                check(
                    crate::v2::VFLAGS_V2,
                    &make(length),
                    Direction::ViewerToHost,
                    true
                ),
                "length {length}"
            );
        }
        for length in [28, 48, 849, 1200] {
            assert!(
                !check(
                    crate::v2::VFLAGS_V2,
                    &make(length),
                    Direction::ViewerToHost,
                    true
                ),
                "length {length}"
            );
        }
        let valid = make(128);
        assert!(!check(
            crate::v2::VFLAGS_V2,
            &valid,
            Direction::ViewerToHost,
            false
        ));
        assert!(!check(
            crate::v2::VFLAGS_V2,
            &valid,
            Direction::HostToViewer,
            true
        ));
        let v1_pkt = sealed(MIC_AUDIO, 9, 1, &[], 128 - OVERHEAD);
        assert!(!check(VFLAGS_V1, &v1_pkt, Direction::ViewerToHost, true));
    }

    #[test]
    fn bodies_round_trip() {
        let hello = Hello {
            viewer_send_us: -5,
            attempt: 9,
        };
        assert_eq!(
            Hello::decode(&[hello.encode().as_slice(), &[0; 100]].concat()),
            Some(hello)
        );
        assert_eq!(Hello::decode(&[0, 0, 0, 0, 0, 0, 0, 0, 10]), None);
        let challenge = Challenge {
            token: [7; 16],
            echoed_viewer_send_us: 11,
            host_send_us: 12,
        };
        assert_eq!(Challenge::decode(&challenge.encode()), Some(challenge));
        let ack = HostAck {
            acked_lane_seq: 1,
            acked_order: 2,
            host_recv_us: 3,
            last_sent_frame_id: 4,
            backpressure: true,
        };
        assert_eq!(HostAck::decode(&ack.encode()), Some(ack));
        assert_eq!(
            decode_close(&encode_close(Reason::LossStorm)),
            Some(Reason::LossStorm)
        );
        assert_eq!(decode_close(&[26, 0, 0, 0]), None);
    }

    /// §5.17, §5.18: VIDEO_RETX is a VIDEO-sized host-to-viewer datagram; NACK an exact-size viewer-to-host one.
    #[test]
    fn retransmission_types_pass_the_checks_in_their_direction() {
        let retx = sealed(VIDEO_RETX, 9, 1, &[], 1400 - OVERHEAD);
        assert!(precheck(&retx, Direction::HostToViewer, 9, 1400).is_some());
        assert!(precheck(&retx, Direction::ViewerToHost, 9, 1400).is_none());
        assert!(precheck(&retx[..1399], Direction::HostToViewer, 9, 1400).is_none());
        let nack = sealed(NACK, 9, 2, &[], NACK_BODY);
        assert_eq!(nack.len(), 100);
        assert!(precheck(&nack, Direction::ViewerToHost, 9, 1200).is_some());
        assert!(precheck(&nack, Direction::HostToViewer, 9, 1200).is_none());
        let longer = sealed(NACK, 9, 3, &[], NACK_BODY + 1);
        assert!(precheck(&longer, Direction::ViewerToHost, 9, 1200).is_none());
    }

    #[test]
    fn nack_round_trip_and_rules() {
        let nack = Nack {
            frame_id: 7,
            runs: vec![(0, 2), (5, 1), (4094, 2)],
        };
        let encoded = nack.encode();
        assert_eq!(&encoded[..8], &[0, 0, 0, 7, 3, 0, 0, 0]);
        assert_eq!(&encoded[8..12], &[0, 0, 0, 2]);
        assert_eq!(Nack::decode(&encoded), Some(nack.clone()));
        let whole = Nack {
            frame_id: 1,
            runs: Vec::new(),
        };
        assert_eq!(Nack::decode(&whole.encode()), Some(whole));
        let full = Nack {
            frame_id: 2,
            runs: (0..16).map(|run| (run * 3, 2)).collect(),
        };
        assert_eq!(Nack::decode(&full.encode()), Some(full));
        let with = |runs: &[(u16, u16)]| {
            Nack {
                frame_id: 3,
                runs: runs.to_vec(),
            }
            .encode()
        };
        for (bad, why) in [
            (with(&[(2, 1), (1, 1)]), "descending"),
            (with(&[(1, 2), (2, 1)]), "overlapping"),
            (with(&[(1, 1), (2, 1)]), "adjacent runs are one"),
            (with(&[(1, 0)]), "an empty run"),
            (with(&[(4095, 2)]), "past the last shard"),
            (
                Nack {
                    frame_id: 0,
                    runs: Vec::new(),
                }
                .encode(),
                "frame 0",
            ),
        ] {
            assert_eq!(Nack::decode(&bad), None, "{why}");
        }
        let mut reserved = with(&[(1, 1)]);
        reserved[6] = 1;
        assert_eq!(Nack::decode(&reserved), None, "reserved bytes");
        let mut stray = with(&[(1, 1)]);
        stray[NACK_BODY - 1] = 1;
        assert_eq!(Nack::decode(&stray), None, "an unused slot");
        let mut too_many = with(&[(1, 1)]);
        too_many[4] = 17;
        assert_eq!(Nack::decode(&too_many), None, "more than 16 runs");
        assert_eq!(Nack::decode(&with(&[(1, 1)])[..NACK_BODY - 1]), None);
    }

    #[test]
    fn frame_prefix_rules() {
        let prefix = FramePrefix {
            capture_us: 5,
            encoded_us: 6,
            codec: VideoCodec::H264,
            key: true,
            layout_gen: 3,
        };
        let blob = [prefix.encode().as_slice(), b"\0\0\0\x01"].concat();
        assert_eq!(FramePrefix::decode(&blob, true), Some(prefix));
        for codec in [VideoCodec::Hevc, VideoCodec::Av1, VideoCodec::Hevc444] {
            let other = FramePrefix { codec, ..prefix };
            let encoded = other.encode();
            assert_eq!(encoded[16], codec.id());
            assert_eq!(FramePrefix::decode(&encoded, true), Some(other));
        }
        assert_eq!(
            FramePrefix::decode(&blob, false),
            None,
            "kind must match KEY"
        );
        for unknown in [0, 4, 6] {
            let mut codec = blob.clone();
            codec[16] = unknown;
            assert_eq!(FramePrefix::decode(&codec, true), None, "codec {unknown}");
        }
        let mut reserved = blob.clone();
        reserved[23] = 1;
        assert_eq!(FramePrefix::decode(&reserved, true), None);
        let mut ltr = blob;
        ltr[17] = 3;
        assert_eq!(FramePrefix::decode(&ltr, true), None);
    }

    #[test]
    fn input_items_round_trip_and_rules() {
        let key_down = rdxi::packet(6, 1);
        let moved = rdxi::packet(4, 2);
        let mut body = Vec::new();
        start_input(&mut body);
        push_input_item(&mut body, InputClass::Reliable, 5, 1, &key_down);
        push_input_item(&mut body, InputClass::Latest, 6, 0, &moved);
        finish_input(&mut body, 2);
        let items = decode_input(&body).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(
            items[0],
            InputItem {
                class: InputClass::Reliable,
                order: 5,
                lane_seq: 1,
                packet: &key_down
            }
        );
        assert_eq!(items[1].class, InputClass::Latest);
        let mut descending = Vec::new();
        start_input(&mut descending);
        push_input_item(&mut descending, InputClass::Reliable, 5, 1, &key_down);
        push_input_item(&mut descending, InputClass::Reliable, 5, 2, &key_down);
        finish_input(&mut descending, 2);
        assert_eq!(decode_input(&descending), None);
        let mut latest_with_seq = Vec::new();
        start_input(&mut latest_with_seq);
        push_input_item(&mut latest_with_seq, InputClass::Latest, 1, 3, &moved);
        finish_input(&mut latest_with_seq, 1);
        assert_eq!(decode_input(&latest_with_seq), None);
        let mut trailing = body.clone();
        trailing.push(0);
        assert_eq!(decode_input(&trailing), None);
        let mut two_latest = Vec::new();
        start_input(&mut two_latest);
        push_input_item(&mut two_latest, InputClass::Latest, 1, 0, &moved);
        push_input_item(&mut two_latest, InputClass::Latest, 2, 0, &moved);
        finish_input(&mut two_latest, 2);
        assert_eq!(decode_input(&two_latest), None);
        let mut full = Vec::new();
        start_input(&mut full);
        for order in 1..=16 {
            push_input_item(
                &mut full,
                InputClass::Reliable,
                order,
                order,
                &rdxi::packet(7, 0),
            );
        }
        push_input_item(&mut full, InputClass::Latest, 17, 0, &rdxi::packet(4, 0));
        finish_input(&mut full, 17);
        assert_eq!(full.len(), 2 + 16 * 48 + 44);
        assert!(full.len() <= INPUT_BODY_MAX);
        assert_eq!(decode_input(&full).unwrap().len(), 17);
    }
}
