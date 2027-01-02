//! The lane's packets (§5) on the packet core: vflags 0xC0, the guest's types and lengths per direction, the receive
//! checks in §5.3's order, the forgery bound, and the bodies that are the guest's own (PING's frame id, PONG's
//! layout, the frame blob's prefix).

#[cfg(not(target_arch = "wasm32"))]
use rdx_datagram::aead::Ring as DatagramAead;
#[cfg(target_arch = "wasm32")]
use rdx_datagram::aead::RustCrypto as DatagramAead;
use rdx_datagram::{
    precheck, Header, PacketTable, PnCounter, ReplayWindow, FEEDBACK_BODY, HEADER_LEN, MAX_SHARDS,
    OVERHEAD, RECOVER_BODY,
};

use super::input::{INPUT_ACK_BODY, INPUT_MIN_BODY};
use crate::{VideoCodec, MAX_VIDEO};

/// Every guest packet's first byte: version 0b11, key phase 0, nothing else (§5.1).
pub const GUEST_VFLAGS: u8 = 0xC0;

pub const PING: u8 = 0x08;
pub const PONG: u8 = 0x09;
pub const VIDEO: u8 = 0x10;
pub const VIDEO_RETX: u8 = 0x11;
pub const NACK: u8 = 0x12;
pub const FEEDBACK: u8 = 0x20;
pub const INPUT: u8 = 0x21;
pub const INPUT_ACK: u8 = 0x22;
pub const RECOVER: u8 = 0x24;
pub const AUDIO: u8 = 0x30;
pub const MIC_AUDIO: u8 = 0x31;

/// Maximum shard indices carried in one [`GuestNack`] body (aligned with host `RETX_MAX_PER_NACK`).
pub(crate) const NACK_MAX_INDICES: usize = 32;
/// Minimum `NACK` body: 4-byte `frame_id` + 2-byte `count` + 1 × 2-byte shard index.
pub(crate) const NACK_MIN_BODY: usize = 8;
/// Maximum `NACK` body: 4-byte `frame_id` + 2-byte `count` + `NACK_MAX_INDICES` × 2 bytes.
pub(crate) const NACK_MAX_BODY: usize = 6 + 2 * NACK_MAX_INDICES;
/// Magic prefix in `GuestPong`'s `last_sent_frame_id` advertising page datagram extensions
/// (ignored as padding by older hosts).
pub(crate) const PONG_CAP_MAGIC: u32 = 0x5244_0000;
/// Bit 0 of `GuestPong` capabilities: page understands bundled `[seq-1, seq]` `AUDIO` datagrams.
pub(crate) const PONG_CAP_AUDIO_RED: u32 = 0x0001;
/// Bit 1 of `GuestPong` capabilities: page accepts and mirrors compact 64-byte post-probe PING/PONGs.
pub(crate) const PONG_CAP_COMPACT_PING: u32 = 0x0002;
/// Negotiated compact post-probe PING/PONG wire size (12 B header + 36 B body + 16 B tag = 64 B),
/// matching Direct v2 and preserving strict 1:1 anti-amplification (`PONG_len <= PING_len`).
pub const COMPACT_PING_LEN: usize = 64;
/// Plaintext body length of a compact PING/PONG (36 bytes: fits 20 B `GuestPing` and 32 B `GuestPong`).
pub(crate) const COMPACT_PING_BODY: usize = COMPACT_PING_LEN - OVERHEAD;
const _: () = assert!(COMPACT_PING_BODY >= 32);

/// Coordinated minimum and maximum frame retention depth for host NACK history and page reassembly.
pub(crate) const RECOVERY_FRAMES_MIN: usize = 8;
pub(crate) const RECOVERY_FRAMES_MAX: usize = 24;
/// Cadence estimator bounds: ignore sub-4 ms synthetic bursts (>250 fps) and >250 ms idle pauses (<4 fps).
const MIN_FRAME_INTERVAL_US: u64 = 4_000;
const MAX_FRAME_INTERVAL_US: u64 = 250_000;

/// Smooths observed inter-frame interval in µs, ignoring sub-4 ms bursts and >250 ms idle pauses.
pub(crate) fn observe_frame_interval(prev: Option<u64>, delta_us: u64) -> Option<u64> {
    if !(MIN_FRAME_INTERVAL_US..=MAX_FRAME_INTERVAL_US).contains(&delta_us) {
        return prev;
    }
    Some(match prev {
        None => delta_us,
        Some(old) => {
            let diff = delta_us as i64 - old as i64;
            (old as i64 + diff / 8)
                .clamp(MIN_FRAME_INTERVAL_US as i64, MAX_FRAME_INTERVAL_US as i64)
                as u64
        }
    })
}

/// Minimum safety margin (15 ms) added on top of `2 * jitter` for 1-round NACK return horizons.
pub(crate) fn recovery_return_margin_us(jitter_us: u64) -> u64 {
    jitter_us.saturating_mul(2).max(15_000)
}

/// Coordinated frame retention depth (`8..=24` frames) shared by host `RETX_HISTORY_FRAMES` and
/// receiver `REASSEMBLY_FRAMES`, scaled from `srtt + jitter` and observed frame cadence while each
/// side independently enforces its hard byte cap (`2 MiB` host, `8 MiB` receiver).
pub(crate) fn coordinated_recovery_frames(
    srtt_us: Option<u64>,
    jitter_us: u64,
    frame_interval_us: Option<u64>,
) -> usize {
    let (Some(srtt), Some(interval)) = (srtt_us, frame_interval_us) else {
        return RECOVERY_FRAMES_MIN;
    };
    if srtt == 0 || interval == 0 {
        return RECOVERY_FRAMES_MIN;
    }
    let grace = (srtt / 4)
        .saturating_add(jitter_us.saturating_mul(2))
        .clamp(15_000, 120_000);
    let horizon_us = grace
        .saturating_add(srtt)
        .saturating_add(recovery_return_margin_us(jitter_us));
    let frames = usize::try_from(horizon_us.div_ceil(interval).saturating_add(2))
        .unwrap_or(RECOVERY_FRAMES_MAX);
    frames.clamp(RECOVERY_FRAMES_MIN, RECOVERY_FRAMES_MAX)
}

/// The frame blob's prefix (§5.6).
pub const PREFIX_LEN: usize = 16;
/// The most a frame blob holds: the prefix and the largest access unit a host sends.
pub const MAX_BLOB: usize = MAX_VIDEO + PREFIX_LEN;
/// More packets than this that fail to open end an attempt (§5.5).
pub const FORGERY_LIMIT: u32 = 64;
/// AUDIO's least body: the sound header and one byte of Opus (§5.2).
const AUDIO_LEAST_BODY: usize = 18;
/// MIC_AUDIO's least body: the 17-byte tag-38 header and one byte of Opus.
const MIC_AUDIO_LEAST_BODY: usize = 18;

/// The ChaCha20-Poly1305 key of one direction of one attempt, on RustCrypto, always under [`GUEST_VFLAGS`].
pub(crate) type PacketKey = rdx_datagram::PacketKey<DatagramAead>;

/// A VIDEO shard's bytes in an attempt of datagram `size` (§5.4).
pub fn shard_size(size: u16) -> usize {
    usize::from(size) - OVERHEAD - rdx_datagram::SHARD_HEADER_LEN
}

/// What the page takes: PING, VIDEO and AUDIO, host to page (§5.2).
#[derive(Debug, Clone, Copy)]
pub(crate) struct PageReceives;

/// What the host takes: PONG, FEEDBACK, RECOVER, NACK, INPUT, and MIC_AUDIO (when active).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct HostReceives {
    pub(crate) takes_mic: bool,
}

impl PacketTable for PageReceives {
    fn takes(&self, packet_type: u8) -> bool {
        matches!(packet_type, PING | VIDEO | VIDEO_RETX | AUDIO | INPUT_ACK)
    }

    fn length_ok(&self, packet_type: u8, length: usize, size: usize) -> bool {
        match packet_type {
            PING => length == size || length == COMPACT_PING_LEN,
            VIDEO | VIDEO_RETX => length == size,
            AUDIO => (OVERHEAD + AUDIO_LEAST_BODY..=size).contains(&length),
            INPUT_ACK => length == OVERHEAD + INPUT_ACK_BODY,
            _ => false,
        }
    }
}

impl PacketTable for HostReceives {
    fn takes(&self, packet_type: u8) -> bool {
        matches!(packet_type, PONG | FEEDBACK | RECOVER | NACK | INPUT)
            || (self.takes_mic && packet_type == MIC_AUDIO)
    }

    fn length_ok(&self, packet_type: u8, length: usize, size: usize) -> bool {
        match packet_type {
            PONG => length == size || length == COMPACT_PING_LEN,
            FEEDBACK => length == OVERHEAD + FEEDBACK_BODY,
            RECOVER => length == OVERHEAD + RECOVER_BODY,
            NACK => {
                (OVERHEAD + NACK_MIN_BODY..=(OVERHEAD + NACK_MAX_BODY).min(size)).contains(&length)
            }
            INPUT => (OVERHEAD + INPUT_MIN_BODY..=size).contains(&length),
            MIC_AUDIO if self.takes_mic => {
                (OVERHEAD + MIC_AUDIO_LEAST_BODY..=size).contains(&length)
            }
            _ => false,
        }
    }
}

/// What one datagram came to (§5.3).
#[derive(Debug)]
pub(crate) enum Received<'a> {
    /// Dropped by steps 1-6, before AEAD: changes nothing.
    Dropped,
    /// Failed step 7: counts toward the forgery bound and changes nothing else.
    Forged,
    /// Opened, and its packet number taken (step 8).
    Opened(Header, &'a [u8]),
}

/// One direction's receiving end: the key, the attempt's channel id and size, the replay window and the count of
/// packets that failed to open.
pub(crate) struct Receiver<T> {
    key: PacketKey,
    channel: u32,
    size: usize,
    replay: ReplayWindow,
    forgeries: u32,
    table: T,
}

impl<T: PacketTable> Receiver<T> {
    pub(crate) fn new(key: PacketKey, channel: u32, size: u16, table: T) -> Self {
        Self {
            key,
            channel,
            size: usize::from(size),
            replay: ReplayWindow::default(),
            forgeries: 0,
            table,
        }
    }

    /// §5.3's checks in order. Nothing in steps 1-7 is answered or logged.
    pub(crate) fn open<'a>(&mut self, bytes: &'a mut [u8]) -> Received<'a> {
        let Some(header) = precheck(
            bytes,
            self.key.vflags(),
            &self.table,
            self.channel,
            self.size,
        ) else {
            return Received::Dropped;
        };
        if !self.replay.check(header.pn) {
            return Received::Dropped;
        }
        let (clear, sealed) = bytes.split_at_mut(HEADER_LEN);
        match self.key.open(header.pn, clear, sealed) {
            Some(plain) => {
                self.replay.update(header.pn);
                Received::Opened(header, plain)
            }
            None => {
                self.forgeries += 1;
                Received::Forged
            }
        }
    }

    /// Whether more than [`FORGERY_LIMIT`] packets failed to open (§5.5).
    pub(crate) fn is_forged(&self) -> bool {
        self.forgeries > FORGERY_LIMIT
    }

    pub(crate) fn table(&self) -> &T {
        &self.table
    }

    pub(crate) fn table_mut(&mut self) -> &mut T {
        &mut self.table
    }
}

/// One direction's sending end: the key, the channel id and the packet numbers from 0.
pub(crate) struct Sender {
    key: PacketKey,
    channel: u32,
    numbers: PnCounter,
}

impl Sender {
    pub(crate) fn new(key: PacketKey, channel: u32) -> Self {
        Self {
            key,
            channel,
            numbers: PnCounter::default(),
        }
    }

    /// The packet of `packet_type` carrying `body` padded with zeros to `body_len`, under the next packet number;
    /// None once the next number would be 2^48 − 1, which ends the attempt (§5.1).
    pub(crate) fn seal(&self, packet_type: u8, body: &[u8], body_len: usize) -> Option<Vec<u8>> {
        let pn = self.numbers.next()?;
        let header = Header {
            packet_type,
            conn_id: self.channel,
            pn,
        };
        let mut out = Vec::with_capacity(OVERHEAD + body_len);
        rdx_datagram::seal(&self.key, header, body, body_len, &mut out);
        Some(out)
    }

    pub(crate) fn seal_into(
        &self,
        packet_type: u8,
        body_len: usize,
        out: &mut Vec<u8>,
        write_body: impl FnOnce(&mut Vec<u8>),
    ) -> Option<()> {
        let pn = self.numbers.next()?;
        let header = Header {
            packet_type,
            conn_id: self.channel,
            pn,
        };
        out.clear();
        let total_len = OVERHEAD + body_len;
        if out.capacity() < total_len {
            out.reserve(total_len);
        }
        out.extend_from_slice(&header.encode(self.key.vflags()));
        write_body(out);
        debug_assert!(out.len() <= HEADER_LEN + body_len);
        out.resize(HEADER_LEN + body_len, 0);
        let tag = {
            let (clear, plain) = out.split_at_mut(HEADER_LEN);
            self.key.seal(pn, clear, plain)
        };
        out.extend_from_slice(&tag);
        Some(())
    }

    pub(crate) fn seal_parts(
        &self,
        packet_type: u8,
        part1: &[u8],
        part2: &[u8],
    ) -> Option<Vec<u8>> {
        let body_len = part1.len() + part2.len();
        let mut out = Vec::with_capacity(OVERHEAD + body_len);
        self.seal_into(packet_type, body_len, &mut out, |buf| {
            buf.extend_from_slice(part1);
            buf.extend_from_slice(part2);
        })?;
        Some(out)
    }
}

/// PING (§5.8): the host's clock at sealing, the probe's sequence, the highest frame whose every
/// shard went to the lane writer, and optional host-measured `srtt_us` in bytes `16..20` (ignored
/// as padding by older pages).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GuestPing {
    pub(crate) t1: i64,
    pub(crate) seq: u32,
    pub(crate) last_sent_frame_id: u32,
    pub(crate) srtt_us: u32,
}

impl GuestPing {
    pub(crate) fn encode(&self) -> [u8; 20] {
        let mut out = [0u8; 20];
        out[..12].copy_from_slice(
            &rdx_datagram::Ping {
                t1: self.t1,
                seq: self.seq,
            }
            .encode(),
        );
        out[12..16].copy_from_slice(&self.last_sent_frame_id.to_be_bytes());
        out[16..20].copy_from_slice(&self.srtt_us.to_be_bytes());
        out
    }

    /// The rest of the body is padding, ignored on receipt.
    pub(crate) fn decode(body: &[u8]) -> Option<Self> {
        let ping = rdx_datagram::Ping::decode(body)?;
        let last = body.get(12..16)?;
        let srtt_us = body
            .get(16..20)
            .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
            .unwrap_or(0);
        Some(Self {
            t1: ping.t1,
            seq: ping.seq,
            last_sent_frame_id: u32::from_be_bytes(last.try_into().ok()?),
            srtt_us,
        })
    }
}

/// PONG (§5.8): the PING's t1 and seq echoed, the page's clock at the PING's arrival and at
/// sealing, and optional capability bits in `Pong::last_sent_frame_id` (ignored by older hosts).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GuestPong {
    pub(crate) t1: i64,
    pub(crate) seq: u32,
    pub(crate) t2: i64,
    pub(crate) t3: i64,
    pub(crate) caps: u32,
}

impl GuestPong {
    pub(crate) fn encode(&self) -> [u8; 32] {
        let tag = if self.caps != 0 {
            PONG_CAP_MAGIC | (self.caps & 0xFFFF)
        } else {
            0
        };
        rdx_datagram::Pong {
            t1: self.t1,
            seq: self.seq,
            t2: self.t2,
            t3: self.t3,
            last_sent_frame_id: tag,
        }
        .encode()
    }

    pub(crate) fn decode(body: &[u8]) -> Option<Self> {
        let pong = rdx_datagram::Pong::decode(body)?;
        let caps = if pong.last_sent_frame_id & 0xFFFF_0000 == PONG_CAP_MAGIC {
            pong.last_sent_frame_id & 0xFFFF
        } else {
            0
        };
        Some(Self {
            t1: pong.t1,
            seq: pong.seq,
            t2: pong.t2,
            t3: pong.t3,
            caps,
        })
    }
}

/// Page-to-host 1-round shard NACK for a single tracked frame (`packet::NACK`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GuestNack {
    pub(crate) frame_id: u32,
    pub(crate) indices: Vec<u16>,
}

impl GuestNack {
    pub(crate) fn encode(&self) -> Option<Vec<u8>> {
        if self.frame_id == 0 || self.indices.is_empty() || self.indices.len() > NACK_MAX_INDICES {
            return None;
        }
        let mut out = Vec::with_capacity(6 + 2 * self.indices.len());
        out.extend_from_slice(&self.frame_id.to_be_bytes());
        out.extend_from_slice(&(self.indices.len() as u16).to_be_bytes());
        for &index in &self.indices {
            out.extend_from_slice(&index.to_be_bytes());
        }
        Some(out)
    }

    pub(crate) fn decode(body: &[u8]) -> Option<Self> {
        if body.len() < NACK_MIN_BODY || body.len() > NACK_MAX_BODY {
            return None;
        }
        let frame_id = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
        let count = usize::from(u16::from_be_bytes([body[4], body[5]]));
        if frame_id == 0 || count == 0 || count > NACK_MAX_INDICES || body.len() != 6 + 2 * count {
            return None;
        }
        let mut indices = Vec::with_capacity(count);
        let mut prev: Option<u16> = None;
        let (pairs, _) = body[6..].as_chunks::<2>();
        for chunk in pairs {
            let index = u16::from_be_bytes(*chunk);
            if usize::from(index) >= MAX_SHARDS {
                return None;
            }
            if prev.is_some_and(|p| index <= p) {
                return None;
            }
            prev = Some(index);
            indices.push(index);
        }
        Some(Self { frame_id, indices })
    }
}

/// The frame blob's 16-byte prefix (§5.6): what tag 10's header carries besides the number, and the capture time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FramePrefix {
    pub width: u16,
    pub height: u16,
    pub codec: VideoCodec,
    pub key: bool,
    /// The host's clock in µs at the picture's capture, 0 where it has none.
    pub capture_us: u64,
}

impl FramePrefix {
    pub fn encode(&self) -> [u8; PREFIX_LEN] {
        let mut out = [0u8; PREFIX_LEN];
        out[..2].copy_from_slice(&self.width.to_be_bytes());
        out[2..4].copy_from_slice(&self.height.to_be_bytes());
        out[4] = self.codec.byte();
        out[5] = u8::from(self.key);
        out[8..].copy_from_slice(&self.capture_us.to_be_bytes());
        out
    }

    /// The prefix of `blob` with every rule of §5.6, its key flag equal to the shards' `key`.
    pub(crate) fn decode(blob: &[u8], key: bool) -> Option<Self> {
        let bytes = blob.get(..PREFIX_LEN)?;
        let width = u16::from_be_bytes([bytes[0], bytes[1]]);
        let height = u16::from_be_bytes([bytes[2], bytes[3]]);
        let codec = VideoCodec::of_byte(bytes[4])?;
        let valid = width != 0 && height != 0 && bytes[5] == u8::from(key) && bytes[6..8] == [0, 0];
        valid.then(|| Self {
            width,
            height,
            codec,
            key,
            capture_us: u64::from_be_bytes(bytes[8..16].try_into().expect("eight bytes")),
        })
    }
}
