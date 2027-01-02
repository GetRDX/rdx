//! The viewer endpoint's state machine (§6.1, §6.4, §7.5-§7.8, §10.3, §11, §12.1), without sockets or threads.

use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

use ring::agreement::EphemeralPrivateKey;
use ring::rand::SystemRandom;
use zeroize::Zeroizing;

use super::clock::ClockSync;
use super::lane::{LaneEvent, LaneSender, LaneState, SendRefusal};
use super::reassembly::{CompleteFrame, Output, PendingFec, Reassembly};
use super::storm::{LossStorm, StormV2};
use crate::addr::{datagram_size_for, is_valid_target};
use crate::codec::{CodecPreference, CodecSet, VideoCodec};
use crate::consts::*;
use crate::control::*;
use crate::crypto::ReplayWindow;
use crate::crypto::{
    agree, derive_keys, derive_keys_v2, random_nonzero_u32, EndpointKeys, Ephemeral, PacketKey,
    PnCounter,
};
use crate::net::{Ecn, SendErrorClass, SendReport};
use crate::rdxi;
use crate::reason::Reason;
use crate::rng::Rng;
use crate::v2::{DmVersion, EVENT_GRANT, GRANT_BODY_LEN};
use crate::wire::{self, *};
use probing::{Chosen, Listed, Probing, Upgrade};

mod probing;

/// The longest a key-wait hold keeps KEY_WAIT_TIMEOUT from running, from the hold's start (the display-switch
/// design, section 5, "Timers a switch crosses"): the host's own 1.5 s bound on a switch and its return to the
/// display it left fit inside it.
const KEY_WAIT_HOLD_MAX: i64 = 2 * SECOND;

/// RDX_DM_STATE_* values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u32)]
pub(crate) enum State {
    Idle = 0,
    Offered = 1,
    Validating = 2,
    Active = 3,
    Presenting = 4,
    Failed = 5,
    Stopped = 6,
}

impl State {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Failed | Self::Stopped)
    }
}

pub(crate) const EVENT_CONTROL: u32 = 1;
pub(crate) const EVENT_STATE: u32 = 2;
pub(crate) const EVENT_INPUT: u32 = 3;
pub(crate) const INPUT_READY: u32 = 1;
pub(crate) const INPUT_FAILED: u32 = 2;
pub(crate) const INPUT_FENCED: u32 = 3;

/// How long a version 2 viewer that presents lets its last FEEDBACK stand before it repeats it: the interval
/// of the host's grants (`rdx_input::HEARTBEAT_INTERVAL`), so that each has its room in the reply budget.
const FEEDBACK_REPEAT: i64 = 250 * MS;

pub(crate) const FAULT_NONE: u32 = 0;
pub(crate) const FAULT_DROP_ALL: u32 = 1;
pub(crate) const FAULT_DROP_RATIO: u32 = 2;
pub(crate) const FAULT_SIZE_CEILING: u32 = 3;

/// API errors (RDX_DM_* codes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApiError {
    InvalidArgument,
    InvalidState,
    #[cfg_attr(not(test), allow(dead_code))]
    Limit,
}

/// A delivered frame with its timeline on the viewer clock (§11.2).
#[derive(Debug, Clone)]
pub(crate) struct Delivered {
    pub frame: CompleteFrame,
    pub host_times: Option<HostTimes>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Host times converted to the viewer clock (§11.2).
pub struct HostTimes {
    pub clock_error_us: u32,
    pub capture_us: i64,
    pub encoded_us: i64,
    pub sent_first_us: i64,
    pub sent_last_us: i64,
}

/// A socket the runtime must open (connect) to the host.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct SocketRequest {
    pub target: SocketAddr,
    pub reopen: bool,
    /// Version 2: the local address the socket must report once connected. One that reports another would send
    /// by another route than the one its entry was found eligible for, and is not used.
    pub local: Option<IpAddr>,
    /// Version 2, for an address a router stands before: the interface the socket is bound to before it is
    /// connected, so that nothing it sends can leave by another.
    pub interface: Option<u32>,
}

/// Version 2: one more socket the runtime must open, for one offered address. `slot` names it from then on.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProbeSocket {
    pub slot: u8,
    pub target: SocketAddr,
    /// As `SocketRequest::local`.
    pub local: IpAddr,
    /// As `SocketRequest::interface`.
    pub interface: Option<u32>,
}

/// Addresses go to no log: these say that there is one, and nothing of it.
impl std::fmt::Debug for SocketRequest {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(out, "SocketRequest(reopen: {})", self.reopen)
    }
}

impl std::fmt::Debug for ProbeSocket {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(out, "ProbeSocket({})", self.slot)
    }
}

#[derive(Debug, Default)]
pub(crate) struct ViewerOutput {
    pub datagrams: Vec<Vec<u8>>,
    pub frames: Vec<Delivered>,
    pub events: Vec<(u32, u32)>,
    pub socket: Option<SocketRequest>,
    /// The runtime may close every socket.
    pub close_socket: bool,
    /// Version 2: probe sockets to open, in order.
    pub open: Vec<ProbeSocket>,
    /// Version 2: datagrams for a probe socket, by its slot.
    pub probes: Vec<(u8, Vec<u8>)>,
    /// Version 2: the probe socket of the chosen address becomes the attempt's socket, before anything in
    /// `datagrams` is sent, and every other probe socket closes.
    pub adopt: Option<u8>,
    /// Version 2: probe sockets to close.
    pub close: Vec<u8>,
    /// Version 2, a session that settled `audio`: each AUDIO body opened, with its packet's arrival time.
    pub audio: Vec<(i64, Vec<u8>)>,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct Counters {
    pub packets_received: u64,
    pub packets_rejected: u64,
    pub frames_dropped_waiting: u64,
    pub loss_events: u64,
    pub recover_requests: u64,
    pub bytes_received: u64,
    pub send_errors: u64,
    pub input_lane_offs: u64,
    pub decoded: u64,
    pub presented: u64,
    /// Tail-loss PINGs sent (§7.6 rule 3).
    pub probe_pings: u64,
    /// NACKs sent, frames a NACK brought back, and frames lost although a NACK asked for them (§7.6).
    pub nacks_sent: u64,
    pub nack_recovered: u64,
    pub nack_expired: u64,
    /// AUDIO opened, and their packet bytes.
    pub audio_packets: u64,
    pub audio_bytes: u64,
    /// Authenticated VIDEO / VIDEO_RETX datagrams with ECN ECT(1) or CE markings (Direct v2 RFC 9331).
    pub ecn_ect1: u64,
    pub ecn_ce: u64,
}

struct Offer {
    id: u32,
    bytes: [u8; DM_OFFER_LEN],
    private: Option<EphemeralPrivateKey>,
    viewer_conn_id: u32,
    /// Version 1: the target the offer names. A version 2 offer names none.
    target: Option<IpAddr>,
    /// Version 2: the binding of the admitted connection, which the attempt's keys are bound to.
    binding: Option<Zeroizing<[u8; 32]>>,
    max_datagram: u16,
    /// The codecs the offer named: the answer's must be one of them.
    codecs: CodecSet,
    want_input: bool,
    ice_rtt_us: i64,
    sent_at: i64,
}

/// Token bucket enforcing the viewer send cap (§6.5), shared between the receive thread and the
/// lock-free UI-thread `send_input` fast path.
struct SendTokens {
    tokens: f64,
    at: i64,
}

impl Default for SendTokens {
    fn default() -> Self {
        Self {
            tokens: VIEWER_PACKET_BUCKET as f64,
            at: 0,
        }
    }
}

/// Immutable per-attempt sealing material published once the answer arrives.
#[derive(Clone)]
pub(crate) struct SendSeal {
    pub(crate) host_conn_id: u32,
    pub(crate) send_key: Arc<PacketKey>,
    pub(crate) pn: Arc<PnCounter>,
}

pub(crate) enum SealResult {
    Sealed(Vec<u8>),
    RateLimited,
    NoSession,
    PnExhausted,
}

/// Why sending a viewer-to-host MIC_AUDIO datagram sent nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicSendError {
    /// The endpoint was not made for Direct version 2.
    Unsupported,
    /// The body's length is outside MIC_AUDIO's 21 to 820 bytes.
    Malformed,
    /// No active attempt with a connected main socket is ready to send.
    NoSession,
    /// The viewer packet send bucket fell below the Tier 1 mic reserve (16 tokens).
    RateLimited,
    /// The socket buffer is full; this frame was dropped.
    WouldBlock,
    /// The socket refused the datagram for another reason.
    SendFailed,
}

/// Token reserve by traffic tier under the viewer send cap (§6.5):
/// Tier 0 (`INPUT` non-retransmit, `PING`, `FEEDBACK`, `CLOSE`, `CHALLENGE_ACK`, `HELLO`, `RECOVER`) >
/// Tier 1 (`MIC_AUDIO`) > Tier 2 (`INPUT` retransmits and `NACK`).
const TIER0_TOKEN_RESERVE: f64 = 1.0;
const TIER1_MIC_TOKEN_RESERVE: f64 = 16.0;
const TIER2_LOW_TOKEN_RESERVE: f64 = 50.0;

fn token_reserve(packet_type: u8, is_retransmit: bool) -> f64 {
    if is_retransmit || packet_type == NACK {
        TIER2_LOW_TOKEN_RESERVE
    } else if packet_type == MIC_AUDIO {
        TIER1_MIC_TOKEN_RESERVE
    } else {
        TIER0_TOKEN_RESERVE
    }
}

/// Lock-free / leaf-lock packet sealer shared between `ViewerEngine` and the caller-thread
/// `send_input` / `send_mic_audio` fast paths so neither acquires `Mutex<ViewerEngine>`.
pub(crate) struct SendHandle {
    version: DmVersion,
    seal: RwLock<Option<SendSeal>>,
    tokens: Mutex<SendTokens>,
    /// Smoothed RTT in microseconds; `< 0` means unknown (`None`).
    srtt_us: AtomicI64,
    /// RFC 6298 RTT variance in microseconds; `< 0` means unknown (`None`).
    rtt_var_us: AtomicI64,
}

impl SendHandle {
    pub(crate) fn new(version: DmVersion) -> Self {
        Self {
            version,
            seal: RwLock::new(None),
            tokens: Mutex::new(SendTokens::default()),
            srtt_us: AtomicI64::new(-1),
            rtt_var_us: AtomicI64::new(-1),
        }
    }

    pub(crate) fn version(&self) -> DmVersion {
        self.version
    }

    pub(crate) fn has_seal(&self) -> bool {
        self.seal
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some()
    }

    pub(crate) fn set_seal(&self, seal: Option<SendSeal>) {
        *self
            .seal
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = seal;
    }

    pub(crate) fn set_rtt(&self, srtt: Option<i64>, rtt_var: Option<i64>) {
        self.srtt_us
            .store(srtt.map_or(-1, |v| v.max(0)), Ordering::Release);
        self.rtt_var_us
            .store(rtt_var.map_or(-1, |v| v.max(0)), Ordering::Release);
    }

    pub(crate) fn srtt(&self) -> Option<i64> {
        let value = self.srtt_us.load(Ordering::Acquire);
        (value >= 0).then_some(value)
    }

    pub(crate) fn rtt(&self) -> (Option<i64>, Option<i64>) {
        let srtt = self.srtt_us.load(Ordering::Acquire);
        let rtt_var = self.rtt_var_us.load(Ordering::Acquire);
        (
            (srtt >= 0).then_some(srtt),
            (rtt_var >= 0).then_some(rtt_var),
        )
    }

    /// Seals one packet under the viewer send cap (§6.5), taking its packet number from the
    /// shared atomic `PnCounter`. Encryption runs outside every mutex.
    pub(crate) fn seal_packet(
        &self,
        now: i64,
        packet_type: u8,
        body: &[u8],
        body_len: usize,
        is_retransmit: bool,
    ) -> SealResult {
        let seal = {
            let guard = self
                .seal
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(seal) = guard.as_ref() else {
                return SealResult::NoSession;
            };
            seal.clone()
        };
        let pn = {
            let mut bucket = self
                .tokens
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let elapsed = (now - bucket.at).max(0) as f64;
            bucket.at = now;
            bucket.tokens = (bucket.tokens + elapsed * VIEWER_PACKETS_PER_SECOND as f64 / 1e6)
                .min(VIEWER_PACKET_BUCKET as f64);
            let reserve = token_reserve(packet_type, is_retransmit);
            if bucket.tokens < reserve {
                return SealResult::RateLimited;
            }
            let Some(pn) = seal.pn.next() else {
                return SealResult::PnExhausted;
            };
            bucket.tokens -= 1.0;
            pn
        };
        let header = Header {
            packet_type,
            conn_id: seal.host_conn_id,
            pn,
        };
        let mut packet = Vec::with_capacity(HEADER_LEN + body_len + TAG_LEN);
        seal_packet(&seal.send_key, header, body, body_len, &mut packet);
        SealResult::Sealed(packet)
    }
}

struct Session {
    keys: EndpointKeys,
    replay: ReplayWindow,
    /// Version 2, until an address is chosen: the cap the answer gave. Then the chosen address's size.
    datagram_size: usize,
    negotiated_datagram_size: usize,
    /// Where the attempt's socket is connected. Version 2: none until an address is chosen.
    target: Option<SocketAddr>,
    /// Version 2: the local address the attempt's socket must report, also when it is opened again.
    local: Option<IpAddr>,
    /// Version 2: the interface the attempt's socket is bound to, also when it is opened again.
    bound: Option<u32>,
    /// The codec the answer named, which every frame of the attempt is in.
    codec: VideoCodec,
}

#[derive(Debug, Default)]
struct Handshake {
    hello_count: u8,
    first_hello_at: i64,
    next_hello_at: i64,
    token: Option<[u8; 16]>,
    active_at: i64,
    /// Every PING's sequence number: periodic and probe PINGs share it.
    pings_sent: u32,
    /// Periodic PINGs only: the burst of §6.1, then one every PING_INTERVAL.
    periodic_pings: u32,
    next_ping_at: i64,
    last_ping_at: Option<i64>,
    pong_seen: bool,
    /// True once a compact-sized PONG arrived (proves peer accepts compact PINGs).
    compact_pong_seen: bool,
    /// Consecutive periodic compact PINGs sent before any compact PONG was observed.
    compact_pings_unanswered: u8,
    /// Timestamp of the first unanswered periodic compact PING; fallback waits at least one RTT.
    first_compact_ping_at: Option<i64>,
    /// Defense-in-depth fallback: stops *sending* compact PINGs if a peer silently drops them,
    /// while leaving `ViewerEngine::compact_ping` enabled so in-flight 64 B PONGs still open.
    compact_ping_send_disabled: bool,
    /// Bitmask of distinct `PING_BURST` sequence numbers (`0..PING_BURST`) answered so duplicate
    /// PONGs for the same sequence number cannot prematurely decide the RTT gate.
    burst_pongs_mask: u32,
    min_rtt: Option<i64>,
    gate_us: i64,
    gate_decided: bool,
    gate_passed: bool,
}

/// Tail-loss PINGs (§7.6 rule 3): their own token bucket, and never within PROBE_PING_SPACING of another PING.
#[derive(Debug)]
struct ProbePings {
    tokens: f64,
    refilled_at: i64,
    /// A silent frame asked for a PING that has not gone out yet.
    requested: bool,
}

impl Default for ProbePings {
    fn default() -> Self {
        Self {
            tokens: PROBE_PING_BURST,
            refilled_at: 0,
            requested: false,
        }
    }
}

impl ProbePings {
    fn refill(&mut self, now: i64) {
        let elapsed = (now - self.refilled_at).max(0) as f64;
        self.tokens = (self.tokens + elapsed * PROBE_PINGS_PER_SECOND / 1e6).min(PROBE_PING_BURST);
        self.refilled_at = now;
    }

    /// When the requested PING may go out: PROBE_PING_SPACING after the last PING, once a token is there.
    fn due(&self, last_ping_at: Option<i64>) -> Option<i64> {
        if !self.requested {
            return None;
        }
        let spaced = last_ping_at.map_or(i64::MIN, |at| at + PROBE_PING_SPACING);
        let missing = (1.0 - self.tokens).max(0.0);
        let token_at = self.refilled_at + (missing * 1e6 / PROBE_PINGS_PER_SECOND).ceil() as i64;
        Some(spaced.max(token_at))
    }
}

#[derive(Debug, Default)]
struct Recovery {
    waiting_since: Option<i64>,
    /// True while waiting a bounded RPI grace window for a non-key `FLAG_RECOVERY` P-frame before
    /// escalating to a full-IDR `RECOVER`.
    rpi_waiting: bool,
    /// Of this wait, the time a hold that has ended kept from counting toward KEY_WAIT_TIMEOUT.
    held_us: i64,
    resend_at: i64,
    lost_id: u32,
    reason: Option<RecoverReason>,
    second_copy_at: Option<(i64, Recover)>,
}

struct Fault {
    kind: u32,
    after_us: i64,
    param: u32,
    onset: Option<i64>,
}

pub(crate) struct ViewerEngine {
    /// The one Direct version this endpoint speaks.
    version: DmVersion,
    /// Version 2: the newest address list. The endpoint sends to no address outside it.
    paths: Option<Listed>,
    /// Version 2, VALIDATING: the addresses being probed.
    probing: Option<Probing>,
    /// Version 2, from ACTIVE on: the address in use.
    chosen: Option<Chosen>,
    /// Version 2, PRESENTING: probes of cheaper addresses.
    upgrade: Upgrade,
    want_input: bool,
    allow_loopback: bool,
    /// What the offer says the viewer decodes, and the codec it asks for (`set_codecs`).
    decoders: CodecSet,
    preference: CodecPreference,
    pub state: State,
    pub reason: Reason,
    pub host_reason: Reason,
    random: SystemRandom,
    offer: Option<Offer>,
    session: Option<Session>,
    handshake: Handshake,
    clock: ClockSync,
    reassembly: Option<Reassembly>,
    recovery: Recovery,
    /// When the key-wait hold began (`hold_key_wait`); None while there is none.
    key_wait_hold: Option<i64>,
    probes: ProbePings,
    decode_failures: u32,
    last_good_frame: u32,
    key_delivered: bool,
    last_delivered_at: i64,
    last_fullsize_at: i64,
    /// When the host last sent any authenticated PONG, VIDEO, or VIDEO_RETX (including compact
    /// PONGs and unpadded shards when negotiated), for viewer silence liveness.
    last_host_at: i64,
    /// When a Direct v2 sustained loss storm began; cleared once the storm abates.
    storm_since: Option<i64>,
    /// When a send last met EMSGSIZE raised by an ICMP error, whatever its retry did (§5.16).
    too_large_at: Option<i64>,
    presented_or_hidden: bool,
    presenting_at: Option<i64>,
    feedback_pending: bool,
    last_feedback_at: i64,
    host_sent_frame_id: u32,
    /// The latest completed frame that gave a delay sample, for FEEDBACK's owd fields (§5.11).
    last_completion: Option<super::reassembly::Completion>,
    last_sample: Option<super::reassembly::Spread>,
    /// True while `last_sample` has not yet been transmitted in a FEEDBACK packet.
    last_sample_unsent: bool,
    storm: LossStorm,
    lane: Arc<Mutex<LaneSender>>,
    send_handle: Arc<SendHandle>,
    /// Version 2: the newest GRANT body kept and not yet taken.
    grant: Option<[u8; GRANT_BODY_LEN]>,
    /// Version 2: the packet number of the last GRANT kept. One that does not exceed it is not kept.
    grant_pn: Option<u64>,
    /// Version 2: the session settled `audio`, and AUDIO is opened from ACTIVE on (`enable_audio`).
    audio: bool,
    /// Version 2: the session settled `ecn`, so authenticated VIDEO / VIDEO_RETX ECN markings are
    /// counted and echoed in FEEDBACK (`enable_ecn`).
    ecn_enabled: bool,
    /// Version 2: negotiated compact PING/PONG (strict PONG_len <= PING_len + periodic full-MTU PMTUD).
    compact_ping: bool,
    /// Version 2: negotiated adaptive zero/low FEC on 0%-loss NACK paths.
    adaptive_fec: bool,
    /// Version 2: negotiated unpadded single/last data shard.
    unpadded_shards: bool,
    /// Version 2: negotiated 20 ms low-data Opus mode for metered/low-rate links.
    audio_low_data: bool,
    control: VecDeque<Vec<u8>>,
    control_event_pending: bool,
    close_copies: Vec<i64>,
    close_reason: Reason,
    fault: Fault,
    fault_rng: Rng,
    pub fault_onset_us: i64,
    pub terminal_us: i64,
    failing_since: Option<i64>,
    unreachable_since: Option<i64>,
    reopens: u32,
    pub counters: Counters,
    pub out: ViewerOutput,
    /// Tests: drop every KEY shard after decryption (IDR-only loss, §16.4).
    #[cfg(test)]
    pub drop_key_shards: bool,
    /// Tests: drop every shard of frames whose id is a multiple of this (whole-frame loss events, §7.8).
    #[cfg(test)]
    pub drop_frame_period: Option<u32>,
    /// Tests: (frame id, n): drop every shard of that frame from index n on (a black-holed tail, §16.4).
    #[cfg(test)]
    pub drop_tail: Option<(u32, u16)>,
    /// Tests: when the last shard of the `drop_tail` frame that was kept arrived.
    #[cfg(test)]
    pub tail_kept_at: Option<i64>,
}

impl ViewerEngine {
    /// A version 1 engine.
    pub fn new(want_input: bool, allow_loopback: bool) -> Self {
        Self::speaking(DmVersion::V1, want_input, allow_loopback)
    }

    /// A version 2 engine, for a session without a WebRTC peer.
    pub fn standalone(want_input: bool, allow_loopback: bool) -> Self {
        Self::speaking(DmVersion::V2, want_input, allow_loopback)
    }

    /// An engine speaks one version for as long as it lives; nothing changes `version` afterwards.
    fn speaking(version: DmVersion, want_input: bool, allow_loopback: bool) -> Self {
        Self {
            version,
            paths: None,
            probing: None,
            chosen: None,
            upgrade: Upgrade::default(),
            want_input,
            allow_loopback,
            decoders: CodecSet::H264_ONLY,
            preference: CodecPreference::Automatic,
            state: State::Idle,
            reason: Reason::None,
            host_reason: Reason::None,
            random: SystemRandom::new(),
            offer: None,
            session: None,
            handshake: Handshake::default(),
            clock: ClockSync::default(),
            reassembly: None,
            recovery: Recovery::default(),
            key_wait_hold: None,
            probes: ProbePings::default(),
            decode_failures: 0,
            last_good_frame: 0,
            key_delivered: false,
            last_delivered_at: 0,
            last_fullsize_at: 0,
            last_host_at: 0,
            storm_since: None,
            too_large_at: None,
            presented_or_hidden: false,
            presenting_at: None,
            feedback_pending: false,
            last_feedback_at: i64::MIN / 2,
            host_sent_frame_id: 0,
            last_completion: None,
            last_sample: None,
            last_sample_unsent: false,
            storm: LossStorm::default(),
            lane: Arc::new(Mutex::new(LaneSender::new(false))),
            send_handle: Arc::new(SendHandle::new(version)),
            grant: None,
            grant_pn: None,
            audio: false,
            ecn_enabled: false,
            compact_ping: false,
            adaptive_fec: false,
            unpadded_shards: false,
            audio_low_data: false,
            control: VecDeque::new(),
            control_event_pending: false,
            close_copies: Vec::new(),
            close_reason: Reason::None,
            fault: Fault {
                kind: FAULT_NONE,
                after_us: 0,
                param: 0,
                onset: None,
            },
            fault_rng: Rng::from_system(),
            fault_onset_us: 0,
            terminal_us: 0,
            failing_since: None,
            unreachable_since: None,
            reopens: 0,
            counters: Counters::default(),
            out: ViewerOutput::default(),
            #[cfg(test)]
            drop_key_shards: false,
            #[cfg(test)]
            drop_frame_period: None,
            #[cfg(test)]
            drop_tail: None,
            #[cfg(test)]
            tail_kept_at: None,
        }
    }

    // ---- control plane -------------------------------------------------------------------------------------------

    /// The codecs the offer says the viewer decodes and the one it asks for (§3.3); H.264 alone and Automatic
    /// until set. Before the offer only; an empty set is no offer at all.
    pub fn set_codecs(
        &mut self,
        decoders: CodecSet,
        preference: CodecPreference,
    ) -> Result<(), ApiError> {
        if self.state != State::Idle || self.offer.is_some() {
            return Err(ApiError::InvalidState);
        }
        if decoders == CodecSet::empty() {
            return Err(ApiError::InvalidArgument);
        }
        self.decoders = decoders;
        self.preference = preference;
        Ok(())
    }

    /// The codec the answer named, from the answer on.
    pub fn codec(&self) -> Option<VideoCodec> {
        self.session.as_ref().map(|session| session.codec)
    }

    /// Builds DM_OFFER toward the target (§3.3, §3.8); once per endpoint.
    pub fn offer(
        &mut self,
        now: i64,
        target: IpAddr,
        ice_rtt_us: u32,
    ) -> Result<[u8; DM_OFFER_LEN], ApiError> {
        if self.version != DmVersion::V1 || self.state != State::Idle || self.offer.is_some() {
            return Err(ApiError::InvalidState);
        }
        if !is_valid_target(target, self.allow_loopback) {
            return Err(ApiError::InvalidArgument);
        }
        let ephemeral = Ephemeral::generate(&self.random).ok_or(ApiError::InvalidState)?;
        let offer = DmOffer {
            offer_id: random_nonzero_u32(&self.random),
            want_input: self.want_input,
            viewer_conn_id: random_nonzero_u32(&self.random),
            public_key: ephemeral.public,
            target,
            max_datagram: datagram_size_for(target),
            codecs: self.decoders,
            preference: self.preference,
        };
        let bytes = offer.encode();
        self.offer = Some(Offer {
            id: offer.offer_id,
            bytes,
            private: Some(ephemeral.private),
            viewer_conn_id: offer.viewer_conn_id,
            target: Some(target),
            binding: None,
            max_datagram: offer.max_datagram,
            codecs: offer.codecs,
            want_input: offer.want_input,
            ice_rtt_us: ice_rtt_us as i64,
            sent_at: now,
        });
        self.state = State::Offered;
        Ok(bytes)
    }

    /// Builds the DM_OFFER of a version 2 attempt (the standalone Direct session design, "Direct version 2:
    /// key binding"); once per endpoint. It names no target, and `datagram_cap` is the largest datagram the
    /// attempt may use. The keys the answer gives are bound to `binding` and to the address list.
    pub fn offer_standalone(
        &mut self,
        now: i64,
        binding: [u8; 32],
        datagram_cap: u16,
    ) -> Result<[u8; DM_OFFER_LEN], ApiError> {
        if self.version != DmVersion::V2 || self.state != State::Idle || self.offer.is_some() {
            return Err(ApiError::InvalidState);
        }
        if !matches!(datagram_cap, DATAGRAM_LAN | DATAGRAM_DEFAULT) {
            return Err(ApiError::InvalidArgument);
        }
        let ephemeral = Ephemeral::generate(&self.random).ok_or(ApiError::InvalidState)?;
        let offer = DmStandaloneOffer {
            offer_id: random_nonzero_u32(&self.random),
            want_input: self.want_input,
            viewer_conn_id: random_nonzero_u32(&self.random),
            public_key: ephemeral.public,
            max_datagram: datagram_cap,
            codecs: self.decoders,
            preference: self.preference,
        };
        let bytes = offer.encode();
        self.offer = Some(Offer {
            id: offer.offer_id,
            bytes,
            private: Some(ephemeral.private),
            viewer_conn_id: offer.viewer_conn_id,
            target: None,
            binding: Some(Zeroizing::new(binding)),
            max_datagram: datagram_cap,
            codecs: offer.codecs,
            want_input: offer.want_input,
            ice_rtt_us: 0,
            sent_at: now,
        });
        self.state = State::Offered;
        Ok(bytes)
    }

    fn offer_id(&self) -> Option<u32> {
        self.offer.as_ref().map(|offer| offer.id)
    }

    /// A DM_ANSWER or DM_HOST_STATE exactly as received on rdx-control (§3.2 viewer parse order).
    pub fn control(&mut self, now: i64, message: &[u8]) -> Result<(), ApiError> {
        let parsed = match self.version {
            DmVersion::V1 => parse_host_message(message),
            DmVersion::V2 => parse_host_message_v2(message),
        }
        .ok_or(ApiError::InvalidArgument)?;
        let current = self.offer_id();
        match parsed {
            ViewerMessage::AnswerOtherVersion { offer_id } if Some(offer_id) == current => {
                if self.state == State::Offered {
                    self.fail(now, Reason::Unsupported, false);
                }
            }
            ViewerMessage::Malformed { offer_id } if Some(offer_id) == current => {
                if !self.state.is_terminal() {
                    self.fail(now, Reason::InvalidAnswer, true);
                }
            }
            ViewerMessage::Answer(answer)
                if Some(answer.offer_id) == current && self.state == State::Offered =>
            {
                self.on_answer(now, answer, message);
            }
            ViewerMessage::HostState(state) if Some(state.offer_id) == current => {
                self.on_host_state(now, state)
            }
            _ => {}
        }
        Ok(())
    }

    fn on_answer(&mut self, now: i64, answer: DmAnswer, bytes: &[u8]) {
        if answer.status != AnswerStatus::Accepted {
            self.fail(now, answer.status.reason(), false);
            return;
        }
        let offer = self.offer.as_mut().expect("offered");
        let codec = VideoCodec::from_id(answer.codec).filter(|codec| offer.codecs.contains(*codec));
        let consistent = answer.host_conn_id != 0
            && answer.udp_port != 0
            && matches!(answer.datagram_size, DATAGRAM_LAN | DATAGRAM_DEFAULT)
            && answer.datagram_size <= offer.max_datagram
            && (offer.want_input || !answer.input_accepted);
        let shared = offer
            .private
            .take()
            .and_then(|private| agree(private, &answer.public_key));
        // The attempt's keys, and for version 1 where it sends. A version 2 answer that finds no address list
        // has nothing to bind its keys to, so it fails the attempt like any other inconsistency.
        let route = shared.and_then(|shared| match &offer.binding {
            None => {
                let material = derive_keys(&shared, &offer.bytes, bytes);
                offer.target.map(|target| (Some(target), material))
            }
            Some(binding) => {
                let listed = self.paths.as_ref()?;
                // The transcript's parts must not run into each other, so the answer enters it at its one
                // length.
                let answer_bytes = <&[u8; DM_ANSWER_LEN]>::try_from(bytes).ok()?;
                let material =
                    derive_keys_v2(&shared, binding, &listed.bytes, &offer.bytes, answer_bytes);
                Some((None, material))
            }
        });
        let (true, Some(codec), Some((target, material))) = (consistent, codec, route) else {
            self.fail(now, Reason::InvalidAnswer, true);
            return;
        };
        let datagram_size = answer.datagram_size as usize;
        let keys = EndpointKeys::viewer(&material);
        self.send_handle.set_seal(Some(SendSeal {
            host_conn_id: answer.host_conn_id,
            send_key: Arc::clone(&keys.send),
            pn: Arc::new(PnCounter::default()),
        }));
        self.session = Some(Session {
            keys,
            replay: ReplayWindow::default(),
            datagram_size,
            negotiated_datagram_size: datagram_size,
            target: target.map(|target| SocketAddr::new(target, answer.udp_port)),
            local: None,
            bound: None,
            codec,
        });
        *self.lock_lane() = LaneSender::new(answer.input_accepted);
        let Some(target) = target else {
            self.start_probing(now, answer.udp_port, answer.datagram_size);
            if self.session.is_none() {
                self.send_handle.set_seal(None);
            }
            return;
        };
        let target = SocketAddr::new(target, answer.udp_port);
        let mut reassembly = Reassembly::new(datagram_size - OVERHEAD - SHARD_HEADER_LEN, codec);
        reassembly.require_initial_idr();
        self.reassembly = Some(reassembly);
        self.set_state(now, State::Validating, Reason::None);
        self.out.socket = Some(SocketRequest {
            target,
            reopen: false,
            local: None,
            interface: None,
        });
    }

    /// The runtime opened (or failed to open) the requested socket.
    pub fn socket_opened(&mut self, now: i64, ok: bool) {
        if !ok {
            self.fail(now, Reason::SocketError, true);
            return;
        }
        if self.state == State::Validating && self.handshake.hello_count == 0 {
            self.handshake.first_hello_at = now;
            self.send_hello(now);
        }
    }

    fn on_host_state(&mut self, now: i64, state: DmHostState) {
        match state.state {
            HostState::WebrtcPaused => {}
            HostState::Stopped => {
                self.host_reason = state.reason;
                if !self.state.is_terminal() {
                    self.fail(now, Reason::ClosedByPeer, false);
                }
                // A fence orders a replay on the other lane. Version 2 has no other lane and replays nothing.
                let fenced = {
                    let mut lane = self.lock_lane();
                    if lane.used && self.version == DmVersion::V1 {
                        lane.fence(now, state.input_last_order);
                        true
                    } else {
                        false
                    }
                };
                if fenced {
                    self.event(EVENT_INPUT, INPUT_FENCED);
                }
            }
            // Version 2 has one lane, which lives and ends with its attempt: a host that switches it off
            // or on speaks of something this attempt does not have.
            HostState::InputLaneOff | HostState::InputLaneOn if self.version == DmVersion::V2 => {
                if !self.state.is_terminal() {
                    self.fail(now, Reason::InvalidAnswer, true);
                }
            }
            HostState::InputLaneOff => {
                let failed = {
                    let mut lane = self.lock_lane();
                    let failed = lane.fail();
                    lane.fence(now, state.input_last_order);
                    failed
                };
                if failed {
                    self.event(EVENT_INPUT, INPUT_FAILED);
                }
                self.event(EVENT_INPUT, INPUT_FENCED);
            }
            HostState::InputLaneOn => {
                if self.state == State::Presenting && self.lock_lane().rearmed(now) {
                    self.event(EVENT_INPUT, INPUT_READY);
                }
            }
        }
    }

    pub fn take_control(&mut self) -> Option<Vec<u8>> {
        let message = self.control.pop_front();
        if message.is_none() {
            self.control_event_pending = false;
        }
        message
    }

    fn queue_state(&mut self, state: ViewerState, reason: Reason) {
        let Some(offer_id) = self.offer_id() else {
            return;
        };
        let mut message = DmState {
            offer_id,
            state,
            reason,
        }
        .encode();
        mark_version(self.version, &mut message);
        self.control.push_back(message.to_vec());
        if !self.control_event_pending {
            self.control_event_pending = true;
            self.out.events.push((EVENT_CONTROL, 0));
        }
    }

    fn event(&mut self, kind: u32, detail: u32) {
        self.out.events.push((kind, detail));
    }

    fn set_state(&mut self, now: i64, state: State, reason: Reason) {
        self.state = state;
        if state.is_terminal() {
            self.reason = reason;
            self.terminal_us = now;
            self.recovery.second_copy_at = None;
            self.end_probes();
            // A grant is for the attempt it arrived in: an ended one hands none out.
            self.grant = None;
            if self.close_copies.is_empty() {
                self.send_handle.set_seal(None);
            }
        }
        self.event(EVENT_STATE, state as u32 | (reason.code() as u32) << 8);
    }

    /// FAILED (§12.1): CLOSE from ACTIVE or PRESENTING, DM_STATE failed when `report`.
    fn fail(&mut self, now: i64, reason: Reason, report: bool) {
        if self.state.is_terminal() {
            return;
        }
        if matches!(self.state, State::Active | State::Presenting) {
            self.start_close(now, reason);
        }
        if report {
            self.queue_state(ViewerState::Failed, reason);
        }
        self.end_lane();
        self.set_state(now, State::Failed, reason);
    }

    /// Orderly stop (§12.1): CLOSE if a socket exists, DM_STATE stopped.
    pub fn stop(&mut self, now: i64, reason: Reason) {
        self.stop_with(now, reason, true);
    }

    /// `stop`, with CLOSE only where `may_close`: an attempt that leaves an address it may no longer send to
    /// sends no CLOSE there either, and its socket closes at once.
    fn stop_with(&mut self, now: i64, reason: Reason, may_close: bool) {
        if self.state.is_terminal() {
            return;
        }
        // A version 2 attempt that is still probing has no socket of its own and nothing validated to close.
        let has_socket = self.session.is_some() && self.state >= State::Validating;
        if has_socket && self.probing.is_none() && may_close {
            self.start_close(now, reason);
        } else if !may_close {
            self.out.close_socket = true;
        }
        if self.state != State::Idle {
            self.queue_state(ViewerState::Stopped, reason);
        }
        self.end_lane();
        self.set_state(now, State::Stopped, reason);
    }

    fn end_lane(&mut self) {
        let was_ready = {
            let mut lane = self.lock_lane();
            let was_ready = lane.state == LaneState::Ready;
            lane.stop();
            if self.version == DmVersion::V2 {
                // Nothing is replayed into another attempt, so nothing unacknowledged is kept for one.
                lane.discard_held();
            }
            was_ready
        };
        if was_ready {
            self.event(EVENT_INPUT, INPUT_FAILED);
        }
    }

    fn start_close(&mut self, now: i64, reason: Reason) {
        self.close_reason = reason;
        self.close_copies = (0..CLOSE_COPIES)
            .map(|copy| now + copy as i64 * CLOSE_SPACING)
            .collect();
        self.send_due_closes(now);
    }

    fn send_due_closes(&mut self, now: i64) {
        let due: Vec<i64> = self
            .close_copies
            .iter()
            .copied()
            .filter(|at| *at <= now)
            .collect();
        self.close_copies.retain(|at| *at > now);
        for _ in due {
            let body = encode_close(self.close_reason);
            self.emit(now, CLOSE, &body, CLOSE_BODY, false);
        }
        if self.close_copies.is_empty() && self.state.is_terminal() {
            self.send_handle.set_seal(None);
            self.out.close_socket = true;
        }
    }

    // ---- sending --------------------------------------------------------------------------------------------------

    /// Seals and queues one packet for the attempt's socket under the viewer send cap (§6.5); retransmissions
    /// yield first.
    fn emit(
        &mut self,
        now: i64,
        packet_type: u8,
        body: &[u8],
        body_len: usize,
        is_retransmit: bool,
    ) {
        if let Some(packet) = self.seal(now, packet_type, body, body_len, is_retransmit) {
            self.out.datagrams.push(packet);
        }
    }

    /// One sealed packet under the viewer send cap, for whichever socket the caller sends it on. Every packet of
    /// an attempt takes its number from the one counter, whatever socket it leaves by (§4.4).
    fn seal(
        &mut self,
        now: i64,
        packet_type: u8,
        body: &[u8],
        body_len: usize,
        is_retransmit: bool,
    ) -> Option<Vec<u8>> {
        self.session.as_ref()?;
        match self
            .send_handle
            .seal_packet(now, packet_type, body, body_len, is_retransmit)
        {
            SealResult::Sealed(packet) => Some(packet),
            SealResult::RateLimited | SealResult::NoSession => None,
            SealResult::PnExhausted => {
                self.fail(now, Reason::InternalError, true);
                None
            }
        }
    }

    fn full_size(&self) -> usize {
        self.session
            .as_ref()
            .map_or(DATAGRAM_DEFAULT as usize, |session| session.datagram_size)
            - OVERHEAD
    }

    fn send_hello(&mut self, now: i64) {
        let hello = Hello {
            viewer_send_us: now,
            attempt: self.handshake.hello_count,
        };
        self.handshake.hello_count += 1;
        self.handshake.next_hello_at = now + HELLO_INTERVAL;
        let size = self.full_size();
        self.emit(now, HELLO, &hello.encode(), size, false);
    }

    fn send_challenge_ack(&mut self, now: i64, token: [u8; 16]) {
        self.emit(now, CHALLENGE_ACK, &token, CHALLENGE_ACK_BODY, false);
    }

    /// A periodic PING (§6.1, §6.4). It also answers a pending tail-loss probe.
    fn send_periodic_ping(&mut self, now: i64) {
        self.handshake.periodic_pings += 1;
        let interval = if self.handshake.periodic_pings < PING_BURST {
            PING_BURST_INTERVAL
        } else {
            PING_INTERVAL
        };
        self.handshake.next_ping_at = now + interval;
        self.probes.requested = false;
        self.send_ping(now, true);
    }

    /// A requested tail-loss PING once it is due (§7.6 rule 3); it never moves the periodic schedule.
    fn send_due_probe(&mut self, now: i64) {
        self.probes.refill(now);
        if self
            .probes
            .due(self.handshake.last_ping_at)
            .is_none_or(|at| at > now)
        {
            return;
        }
        self.probes.tokens -= 1.0;
        self.probes.requested = false;
        self.counters.probe_pings += 1;
        self.send_ping(now, false);
    }

    fn send_ping(&mut self, now: i64, is_periodic: bool) {
        if !self.handshake.pong_seen {
            if let Some(token) = self.handshake.token {
                self.send_challenge_ack(now, token);
            }
        }
        let ping = Ping {
            t1: now,
            seq: self.handshake.pings_sent,
        };
        self.handshake.pings_sent += 1;
        self.handshake.last_ping_at = Some(now);
        if self.compact_ping
            && !self.handshake.compact_pong_seen
            && !self.handshake.compact_ping_send_disabled
            && self.handshake.compact_pings_unanswered >= 2
        {
            let wait_us = self
                .clock
                .srtt_us()
                .unwrap_or(PING_INTERVAL)
                .saturating_add(2 * self.clock.rtt_var_us().unwrap_or(0))
                .max(PING_INTERVAL);
            if self
                .handshake
                .first_compact_ping_at
                .is_some_and(|at| now - at >= wait_us)
            {
                self.handshake.compact_ping_send_disabled = true;
            }
        }
        let needs_pmtud = !self.compact_ping
            || self.handshake.compact_ping_send_disabled
            || !self.handshake.pong_seen
            || self.handshake.periodic_pings <= PING_BURST
            || now - self.last_fullsize_at >= PMTUD_PROBE_INTERVAL
            || self
                .too_large_at
                .is_some_and(|at| at >= self.last_fullsize_at);
        let size = if needs_pmtud {
            self.full_size()
        } else {
            if is_periodic && !self.handshake.compact_pong_seen {
                self.handshake.first_compact_ping_at.get_or_insert(now);
                self.handshake.compact_pings_unanswered =
                    self.handshake.compact_pings_unanswered.saturating_add(1);
            }
            COMPACT_PING_BODY
        };
        self.emit(now, PING, &ping.encode(), size, false);
    }

    fn send_recover(&mut self, now: i64, lost_id: u32, reason: RecoverReason) {
        let recover = Recover {
            last_good_frame_id: self.last_good_frame,
            lost_frame_id: lost_id,
            reason,
        };
        self.counters.recover_requests += 1;
        self.emit(now, RECOVER, &recover.encode(), RECOVER_BODY, false);
        self.recovery.second_copy_at = Some((now + RECOVER_COPY_GAP, recover));
    }

    /// Version 2, while presenting: when the FEEDBACK is repeated although nothing asked for one. The host's
    /// GRANTs draw on the reply budget of §6.4, which only bytes from the viewer fill: every PING is used up
    /// by its PONG, and on a still screen one FEEDBACK a second left room for one GRANT a second, so a single
    /// lost GRANT ended the viewer's lease. Repeated once per grant interval, the FEEDBACK is room for every
    /// GRANT. It carries the counts of the last one, which a host takes as it takes any FEEDBACK: its totals
    /// move by differences. Version 1 sends none: its grants do not ride UDP.
    fn feedback_repeat_at(&self) -> Option<i64> {
        let repeats = self.version == DmVersion::V2 && self.state == State::Presenting;
        repeats.then(|| self.last_feedback_at + FEEDBACK_REPEAT)
    }

    fn feedback(&mut self, now: i64) {
        if now - self.last_feedback_at < FEEDBACK_MIN_INTERVAL {
            self.feedback_pending = true;
            return;
        }
        self.send_feedback_now(now);
    }

    /// Emits `FEEDBACK` immediately without waiting for `FEEDBACK_MIN_INTERVAL`, used when a fresh
    /// frame loss kicks off an RPI wait so the host receives `last_complete_frame_id` right away.
    fn send_feedback_now(&mut self, now: i64) {
        let Some(reassembly) = self.reassembly.as_ref() else {
            return;
        };
        let owd = self.last_completion.unwrap_or_default();
        let sample = self.last_sample.unwrap_or_default();
        let body = Feedback {
            last_complete_frame_id: reassembly.last_delivered_id,
            highest_seen_frame_id: reassembly.highest_seen,
            host_sent_frame_id: self.host_sent_frame_id,
            frames_complete: reassembly.frames_complete as u32,
            frames_recovered: reassembly.frames_recovered as u32,
            loss_events: self.counters.loss_events as u32,
            shards_received: reassembly.shards_received as u32,
            shards_expected: reassembly.shards_expected as u32,
            owd_frame_id: owd.id,
            owd_us: owd.owd_us.unwrap_or(0),
            sample_frame_id: sample.id,
            sample_shards: sample.shards,
            sample_recv_spread_us: sample.recv_spread_us,
            sample_send_spread_us: sample.send_spread_us,
            srtt_us: self.clock.srtt_us().unwrap_or(0).clamp(0, u32::MAX as i64) as u32,
            presenting: self.state == State::Presenting,
        };
        self.feedback_pending = false;
        self.last_sample_unsent = false;
        self.last_feedback_at = now;
        let encoded = if self.ecn_enabled {
            body.encode_with_ecn(Some(EcnFeedback {
                ect1: self.counters.ecn_ect1 as u16,
                ce: self.counters.ecn_ce as u16,
            }))
        } else {
            body.encode()
        };
        self.emit(now, FEEDBACK, &encoded, FEEDBACK_BODY, false);
    }

    /// §6.3: when the local address went away, reopen the socket (new port), up to 3 times per attempt.
    fn reopen(&mut self, now: i64) {
        let Some((target, local, interface)) = self
            .session
            .as_ref()
            .and_then(|session| Some((session.target?, session.local, session.bound)))
        else {
            return;
        };
        if self.reopens >= MAX_REOPENS {
            self.fail(now, Reason::SocketError, true);
            return;
        }
        self.reopens += 1;
        self.unreachable_since = None;
        // Version 2: the new socket must still report the local address its entry was found eligible for. One
        // that would now send by another route is not used, and the attempt fails with socket_error.
        self.out.socket = Some(SocketRequest {
            target,
            reopen: true,
            local,
            interface,
        });
    }

    /// §5.16 for the viewer's sends.
    pub fn on_send_report(&mut self, now: i64, report: SendReport, bytes: usize) {
        if self.state.is_terminal() {
            return;
        }
        for _ in report.errors.iter().flatten() {
            self.counters.send_errors += 1;
        }
        self.note_too_large(now, &report);
        let saw_unreachable = report
            .errors
            .iter()
            .flatten()
            .any(|class| *class == SendErrorClass::Unreachable);
        match report.final_error() {
            Some(SendErrorClass::TooLarge) => {
                if self.maybe_step_down_on_too_large(now, bytes) {
                    self.failing_since = None;
                    return;
                }
                return self.fail(now, Reason::PathMtu, true);
            }
            Some(SendErrorClass::Other) => return self.fail(now, Reason::SocketError, true),
            Some(SendErrorClass::AddressGone) => {
                self.failing_since.get_or_insert(now);
                return self.reopen(now);
            }
            // Forgeable ICMP errors on both tries: while the host's packets arrive they are no evidence of
            // a dead path, and liveness ends an attempt whose host is really gone. The host's pause, as on its side.
            Some(SendErrorClass::IcmpDropped)
                if now - self.last_host_at < self.host_consent_pause() => {}
            Some(_) => {
                self.failing_since.get_or_insert(now);
            }
            None => self.failing_since = None,
        }
        if saw_unreachable {
            let since = *self.unreachable_since.get_or_insert(now);
            if now - since >= UNREACHABLE_REOPEN {
                self.reopen(now);
            }
        } else if report.delivered {
            self.unreachable_since = None;
        }
    }

    fn maybe_step_down_on_too_large(&mut self, now: i64, bytes: usize) -> bool {
        if !matches!(self.state, State::Active | State::Presenting)
            || bytes <= usize::from(DATAGRAM_TAILSCALE_MIN)
        {
            return false;
        }
        let Some(session) = self.session.as_mut() else {
            return false;
        };
        if bytes > session.datagram_size {
            return true;
        }
        let Some(next) = next_datagram_rung(session.datagram_size) else {
            return false;
        };
        session.datagram_size = next;
        if let Some(reassembly) = self.reassembly.as_mut() {
            reassembly.set_shard_size(next - OVERHEAD - SHARD_HEADER_LEN);
        }
        self.send_ping(now, false);
        true
    }

    // ---- receiving ------------------------------------------------------------------------------------------------

    fn fault_drops(&mut self, now: i64, length: usize) -> bool {
        let Some(onset) = self.fault.onset.filter(|onset| now >= *onset) else {
            return false;
        };
        if self.fault_onset_us == 0 {
            self.fault_onset_us = onset;
        }
        match self.fault.kind {
            FAULT_DROP_ALL => true,
            FAULT_DROP_RATIO => self.fault_rng.below(100) < self.fault.param as usize,
            FAULT_SIZE_CEILING => length > self.fault.param as usize,
            _ => false,
        }
    }

    /// One received datagram (§5.4) that arrived at `arrival` (§11.2): arrival times of shards, PONGs and acks
    /// and liveness use it; everything sent or rate-limited in answer uses `now`. Completes any lossy RS-FEC
    /// synchronously (for simulator, fuzz, and unit tests).
    pub fn on_datagram(&mut self, now: i64, arrival: i64, bytes: &mut [u8]) {
        let _ = self.on_datagram_inner(now, arrival, bytes, Ecn::NotEct, false);
    }

    /// Two-phase `on_datagram` for the live receive loop: returns `Some(PendingFec)` when a lossy video frame
    /// has >= k shards and needs off-lock RS-FEC reconstruction via [`PendingFec::reconstruct`] followed by
    /// [`Self::finish_reconstruct`]. `ecn` is counted only after AEAD + replay verification passes and only
    /// for `VIDEO | VIDEO_RETX` packets.
    pub fn on_datagram_async(
        &mut self,
        now: i64,
        arrival: i64,
        bytes: &mut [u8],
        ecn: Ecn,
    ) -> Option<PendingFec> {
        self.on_datagram_inner(now, arrival, bytes, ecn, true)
    }

    /// Second phase of off-lock RS-FEC reconstruction: installs the reconstructed frame (or marks it lost) and
    /// applies its reassembly output (deliveries, completions, losses, feedback).
    pub fn finish_reconstruct(&mut self, now: i64, pending: PendingFec, ok: bool) {
        if self.state.is_terminal() {
            return;
        }
        let Some(reassembly) = self.reassembly.as_mut() else {
            return;
        };
        let output = reassembly.finish_reconstruct(now, pending, ok);
        self.apply(now, output);
    }

    fn on_datagram_inner(
        &mut self,
        now: i64,
        arrival: i64,
        bytes: &mut [u8],
        ecn: Ecn,
        async_fec: bool,
    ) -> Option<PendingFec> {
        if self.state.is_terminal()
            || self.state < State::Validating
            || self.fault_drops(now, bytes.len())
        {
            return None;
        }
        let length = bytes.len();
        let session = self.session.as_mut().expect("validating has a session");
        let viewer_conn_id = self.offer.as_ref().expect("offered").viewer_conn_id;
        // The host seals AUDIO only for a validated source, which an attempt still validating is not.
        let options = WireOptions {
            takes_audio: self.audio && self.state >= State::Active,
            takes_mic: false,
            compact_ping: self.compact_ping,
            unpadded_video: self.unpadded_shards,
            allow_stepped_mtu: self.state >= State::Active,
        };
        let opened = open_packet_with(
            bytes,
            Direction::HostToViewer,
            viewer_conn_id,
            session.negotiated_datagram_size,
            &session.keys.receive,
            &mut session.replay,
            options,
        );
        let Some((header, body)) = opened else {
            self.counters.packets_rejected += 1;
            return None;
        };
        self.counters.packets_received += 1;
        self.counters.bytes_received += length as u64;
        // Security invariant: ECN markings are counted ONLY AFTER AEAD + replay verification passes,
        // and only for VIDEO / VIDEO_RETX datagrams.
        if self.ecn_enabled && matches!(header.packet_type, VIDEO | VIDEO_RETX) {
            match ecn {
                Ecn::Ect1 => self.counters.ecn_ect1 += 1,
                Ecn::Ce => self.counters.ecn_ce += 1,
                Ecn::NotEct | Ecn::Ect0 => {}
            }
        }
        let mut pending = None;
        let result = match header.packet_type {
            CHALLENGE => {
                Challenge::decode(body).map(|challenge| self.on_challenge(now, arrival, challenge))
            }
            PONG => Pong::decode(body).map(|pong| self.on_pong(now, arrival, length, pong)),
            VIDEO => self
                .on_video(now, arrival, length, body, async_fec)
                .map(|p| {
                    pending = p;
                }),
            VIDEO_RETX => self
                .on_retx_video(now, arrival, length, body, async_fec)
                .map(|p| {
                    pending = p;
                }),
            wire::HOST_ACK => HostAck::decode(body).map(|ack| self.on_host_ack(now, arrival, ack)),
            wire::GRANT => self.on_grant(header.pn, body),
            wire::AUDIO => {
                self.on_audio(arrival, length, body);
                Some(())
            }
            CLOSE => decode_close(body).map(|reason| {
                if self.host_reason == Reason::None {
                    self.host_reason = reason;
                }
                self.fail(now, Reason::ClosedByPeer, false);
            }),
            _ => Some(()),
        };
        if result.is_none() {
            self.fail(now, Reason::InternalError, true);
            return None;
        }
        pending
    }

    /// A GRANT (the standalone Direct session design, "GRANT packet"), which only a version 2 attempt
    /// opens. Latest wins: it is kept only when its packet number exceeds that of the last one kept, so one
    /// that was overtaken on the path never replaces a newer one, also not after that one was taken. Every
    /// kept one is announced, also when it replaces one that still waits: an owner that lets a grant wait
    /// until its lane is ready is then told of the next. None for a body that is no grant, which fails the
    /// attempt.
    fn on_grant(&mut self, pn: u64, body: &[u8]) -> Option<()> {
        let grant = <[u8; GRANT_BODY_LEN]>::try_from(body).ok()?;
        rdxi::grant_epoch(&grant)?;
        if self.grant_pn.is_some_and(|kept| pn <= kept) {
            return Some(());
        }
        self.grant_pn = Some(pn);
        self.grant = Some(grant);
        self.event(EVENT_GRANT, 0);
        Some(())
    }

    /// An AUDIO (the Direct audio design, §4.1), whose body is for the session's audio to read. It is media but
    /// no liveness: only VIDEO and PONG are the full-size traffic of §6.4.
    fn on_audio(&mut self, arrival: i64, length: usize, body: &[u8]) {
        self.counters.audio_packets += 1;
        self.counters.audio_bytes += length as u64;
        self.out.audio.push((arrival, body.to_vec()));
    }

    fn on_challenge(&mut self, now: i64, arrival: i64, challenge: Challenge) {
        self.send_challenge_ack(now, challenge.token);
        let rtt = arrival.checked_sub(challenge.echoed_viewer_send_us);
        if let Some(rtt) = rtt.filter(|rtt| !self.handshake.gate_decided && *rtt >= 0) {
            self.rtt_sample(rtt);
        }
        if self.state == State::Validating {
            self.handshake.token = Some(challenge.token);
            self.handshake.active_at = now;
            self.last_fullsize_at = arrival;
            self.last_host_at = arrival;
            self.set_state(now, State::Active, Reason::None);
            self.send_periodic_ping(now);
        } else if !self.handshake.pong_seen {
            self.handshake.token = Some(challenge.token);
        }
    }

    fn rtt_sample(&mut self, rtt: i64) {
        let rtt = rtt.max(0);
        self.handshake.min_rtt = Some(self.handshake.min_rtt.map_or(rtt, |min| min.min(rtt)));
    }

    /// `arrival` is t4 (§11.1).
    fn on_pong(&mut self, now: i64, arrival: i64, length: usize, pong: Pong) {
        if self.state < State::Active {
            return;
        }
        self.last_host_at = arrival;
        if let Some(session) = self.session.as_mut() {
            if length < session.datagram_size
                && is_stepped_datagram_rung(length, session.negotiated_datagram_size)
            {
                session.datagram_size = length;
                if let Some(reassembly) = self.reassembly.as_mut() {
                    reassembly.set_shard_size(length - OVERHEAD - SHARD_HEADER_LEN);
                }
            }
            if length >= session.datagram_size {
                self.last_fullsize_at = arrival;
            }
        }
        if self.compact_ping && length == COMPACT_PING_LEN {
            self.handshake.compact_pong_seen = true;
            self.handshake.compact_pings_unanswered = 0;
            self.handshake.first_compact_ping_at = None;
            self.handshake.compact_ping_send_disabled = false;
        }
        self.handshake.pong_seen = true;
        let rtt = self.clock.add(pong.t1, pong.t2, pong.t3, arrival);
        self.send_handle
            .set_rtt(self.clock.srtt_us(), self.clock.rtt_var_us());
        const _: () = assert!(PING_BURST <= 32);
        let is_burst = pong.seq < PING_BURST && !self.handshake.gate_decided;
        if let Some(rtt) = rtt.filter(|_| is_burst) {
            let bit = 1u32 << pong.seq;
            if self.handshake.burst_pongs_mask & bit == 0 {
                self.handshake.burst_pongs_mask |= bit;
                self.rtt_sample(rtt);
                if self.handshake.burst_pongs_mask.count_ones() >= PING_BURST {
                    self.decide_gate(now);
                }
            }
        }
        self.on_host_sent(arrival, pong.last_sent_frame_id);
    }

    fn on_host_ack(&mut self, now: i64, arrival: i64, ack: HostAck) {
        let srtt = self.clock.srtt_us();
        let rtt_var = self.clock.rtt_var_us();
        let body = {
            let mut lane = self.lock_lane();
            lane.on_ack(now, &ack, srtt, rtt_var);
            if lane.has_unsent() {
                lane.flush(now, srtt, rtt_var)
            } else {
                None
            }
        };
        if let Some(body) = body {
            self.emit(now, INPUT, &body, body.len(), false);
        }
        self.on_host_sent(arrival, ack.last_sent_frame_id);
    }

    fn on_host_sent(&mut self, now: i64, last_sent: u32) {
        self.host_sent_frame_id = self.host_sent_frame_id.max(last_sent);
        let Some(reassembly) = self.reassembly.as_mut() else {
            return;
        };
        if reassembly.on_host_sent(now, last_sent).is_err() {
            self.fail(now, Reason::InternalError, true);
        }
    }

    /// §6.1 step 3. Version 2 has no gate: a session without a WebRTC peer has nothing to fall back to, so its
    /// round trip is measured and reported and `rtt_too_high` is never produced.
    fn decide_gate(&mut self, now: i64) {
        if self.handshake.gate_decided || self.state.is_terminal() {
            return;
        }
        let offer = self.offer.as_ref().expect("offered");
        let gate = match self.version {
            DmVersion::V1 => Some(RTT_GATE_MIN.max(offer.ice_rtt_us * 3 / 2)),
            DmVersion::V2 => None,
        };
        self.handshake.gate_decided = true;
        self.handshake.gate_us = gate.unwrap_or(0);
        if gate.is_some_and(|gate| self.handshake.min_rtt.is_some_and(|min| min > gate)) {
            self.fail(now, Reason::RttTooHigh, true);
            return;
        }
        self.handshake.gate_passed = true;
        self.maybe_present(now);
    }

    fn decode_video_shard(&self, body: &[u8]) -> Option<(ShardHeader, usize)> {
        let session = self.session.as_ref()?;
        let current = session.datagram_size;
        let current_shard = current - OVERHEAD - SHARD_HEADER_LEN;
        if let Some(header) = ShardHeader::decode_with_options(
            body,
            current_shard,
            MAX_BLOB,
            self.adaptive_fec,
            self.unpadded_shards,
        ) {
            return Some((header, current));
        }
        for &rung in &DATAGRAM_MTU_RUNGS {
            let datagram = usize::from(rung);
            if datagram == current || datagram > session.negotiated_datagram_size {
                continue;
            }
            let shard_size = datagram - OVERHEAD - SHARD_HEADER_LEN;
            if let Some(header) = ShardHeader::decode_with_options(
                body,
                shard_size,
                MAX_BLOB,
                self.adaptive_fec,
                self.unpadded_shards,
            ) {
                return Some((header, datagram));
            }
        }
        if session.negotiated_datagram_size != current {
            let shard_size = session.negotiated_datagram_size - OVERHEAD - SHARD_HEADER_LEN;
            if let Some(header) = ShardHeader::decode_with_options(
                body,
                shard_size,
                MAX_BLOB,
                self.adaptive_fec,
                self.unpadded_shards,
            ) {
                return Some((header, session.negotiated_datagram_size));
            }
        }
        None
    }

    fn adopt_video_datagram_size(&mut self, datagram_size: usize) {
        if let Some(session) = self.session.as_mut() {
            if datagram_size < session.datagram_size
                && is_stepped_datagram_rung(datagram_size, session.negotiated_datagram_size)
            {
                session.datagram_size = datagram_size;
                if let Some(reassembly) = self.reassembly.as_mut() {
                    reassembly.set_shard_size(datagram_size - OVERHEAD - SHARD_HEADER_LEN);
                }
            }
        }
    }

    fn on_video(
        &mut self,
        now: i64,
        arrival: i64,
        length: usize,
        body: &[u8],
        async_fec: bool,
    ) -> Option<Option<PendingFec>> {
        self.last_host_at = arrival;
        let (header, datagram_size) = self.decode_video_shard(body)?;
        self.adopt_video_datagram_size(datagram_size);
        let session = self.session.as_ref()?;
        if length >= session.datagram_size {
            self.last_fullsize_at = arrival;
        }
        let shard_size = datagram_size - OVERHEAD - SHARD_HEADER_LEN;
        #[cfg(test)]
        if self.drops(&header) {
            return Some(None);
        }
        #[cfg(test)]
        if self.drop_tail.is_some_and(|(id, _)| id == header.frame_id) {
            self.tail_kept_at = Some(arrival);
        }
        let mut output = Output::default();
        let srtt = self.clock.srtt_us();
        let rtt_var = self.clock.rtt_var_us();
        let reassembly = self.reassembly.as_mut()?;
        reassembly.set_round_trip(srtt);
        reassembly.set_rtt_var(rtt_var);
        let pending = if async_fec {
            reassembly
                .on_shard_async_sized(
                    arrival,
                    header,
                    &body[SHARD_HEADER_LEN..],
                    shard_size,
                    &mut output,
                )
                .ok()?
        } else {
            reassembly
                .on_shard_sized(
                    arrival,
                    header,
                    &body[SHARD_HEADER_LEN..],
                    shard_size,
                    &mut output,
                )
                .ok()?;
            None
        };
        self.apply(now, output);
        Some(pending)
    }

    /// A VIDEO_RETX (§5.18): a shard the host sent again in answer to a NACK. It is full-size traffic like VIDEO.
    fn on_retx_video(
        &mut self,
        now: i64,
        arrival: i64,
        length: usize,
        body: &[u8],
        async_fec: bool,
    ) -> Option<Option<PendingFec>> {
        self.last_host_at = arrival;
        let (header, datagram_size) = self.decode_video_shard(body)?;
        self.adopt_video_datagram_size(datagram_size);
        let session = self.session.as_ref()?;
        if length >= session.datagram_size {
            self.last_fullsize_at = arrival;
        }
        let shard_size = datagram_size - OVERHEAD - SHARD_HEADER_LEN;
        #[cfg(test)]
        if self.drops(&header) {
            return Some(None);
        }
        let mut output = Output::default();
        let reassembly = self.reassembly.as_mut()?;
        let pending = if async_fec {
            reassembly.on_retx_shard_async_sized(
                arrival,
                header,
                &body[SHARD_HEADER_LEN..],
                shard_size,
                &mut output,
            )
        } else {
            reassembly.on_retx_shard_sized(
                arrival,
                header,
                &body[SHARD_HEADER_LEN..],
                shard_size,
                &mut output,
            );
            None
        };
        self.apply(now, output);
        Some(pending)
    }

    /// Tests: whether the path loses this shard, in VIDEO and in VIDEO_RETX alike.
    #[cfg(test)]
    fn drops(&self, header: &ShardHeader) -> bool {
        let is_tail = self
            .drop_tail
            .is_some_and(|(id, keep)| id == header.frame_id && header.index >= keep);
        (self.drop_key_shards && header.is_key())
            || self
                .drop_frame_period
                .is_some_and(|period| header.frame_id.is_multiple_of(period))
            || is_tail
    }

    /// Delivered frames, losses and completions from reassembly (§7.5-§7.8).
    fn apply(&mut self, now: i64, output: Output) {
        self.counters.frames_dropped_waiting += output.dropped_waiting;
        let sends = !self.state.is_terminal();
        for nack in output.nacks.iter().filter(|_| sends) {
            if let Some(packet) = self.seal(now, NACK, &nack.encode(), NACK_BODY, false) {
                self.out.datagrams.push(packet);
                self.counters.nacks_sent += 1;
            }
        }
        if let Some(reassembly) = self.reassembly.as_ref() {
            self.counters.nack_recovered = reassembly.nack_recovered;
            self.counters.nack_expired = reassembly.nack_expired;
        }
        if output.probe_ping {
            self.probes.refill(now);
            self.probes.requested = true;
        }
        for completion in &output.completions {
            if completion.owd_us.is_some() {
                self.last_completion = Some(*completion);
            }
            self.record_sample(completion.spread());
            self.storm_entry(now, false);
            self.feedback(now);
        }
        // A frame lost in transit measured the link too; the FEEDBACK its loss sends carries it (§5.11).
        for spread in &output.spreads {
            self.record_sample(*spread);
        }
        if self.state.is_terminal() {
            return;
        }
        let mut newest_loss: Option<(u32, bool)> = None;
        let mut new_events = 0;
        for loss in &output.losses {
            if loss.new_event {
                new_events += 1;
                self.counters.loss_events += 1;
                self.storm_entry(now, true);
            }
            newest_loss = Some((loss.id, loss.had_shards));
        }
        if self.state.is_terminal() {
            return;
        }
        // Deliver completed frames before arming any new recovery wait so `key_delivered` and
        // `last_good_frame` reflect frame K when K completes and K+1 is lost in the same pass.
        for frame in output.delivered {
            self.deliver(now, frame);
        }
        if output.key_arrived {
            self.recovery = Recovery::default();
        }
        // Only arm/update a wait when reassembly is actually still waiting (i.e. not already
        // cleared by a key or recovery frame that completed later in the same `advance()` pass).
        let still_waiting = self.reassembly.as_ref().is_some_and(Reassembly::is_waiting);
        if let Some((lost_id, had_shards)) = newest_loss.filter(|_| still_waiting) {
            let reason = if had_shards {
                RecoverReason::FrameLost
            } else {
                RecoverReason::FrameGap
            };
            if self.recovery.waiting_since.is_none() && self.can_wait_for_rpi() {
                self.enter_rpi_wait(now, lost_id, reason);
            } else if self.recovery.rpi_waiting {
                self.recovery.lost_id = self.recovery.lost_id.max(lost_id);
                self.recovery.reason = Some(reason);
                if new_events > 0 {
                    self.feedback(now);
                }
            } else {
                self.enter_wait(now, lost_id, reason);
                if new_events > 0 {
                    self.feedback(now);
                }
            }
        }
    }

    fn deliver(&mut self, now: i64, frame: CompleteFrame) {
        if frame.key {
            self.key_delivered = true;
        }
        self.last_good_frame = frame.id;
        self.last_delivered_at = now;
        let host_times = self.clock.offset().map(|(offset, error)| {
            let capture_host = frame.prefix.capture_us;
            let extend = |send_us: u32| send_time_near(capture_host, send_us);
            HostTimes {
                clock_error_us: error.clamp(0, u32::MAX as i64 - 1) as u32,
                capture_us: capture_host - offset,
                encoded_us: frame.prefix.encoded_us - offset,
                sent_first_us: extend(frame.send_first_us) - offset,
                sent_last_us: extend(frame.send_last_us) - offset,
            }
        });
        self.out.frames.push(Delivered { frame, host_times });
    }

    /// Records a spread sample for the next FEEDBACK while keeping an unsent multi-burst sample
    /// (`>= PACER_PROBE_MIN_SHARDS`) from being overwritten by a smaller 4–7 shard frame.
    fn record_sample(&mut self, sample: super::reassembly::Spread) {
        if sample.shards < PACER_MIN_SAMPLE_SHARDS {
            return;
        }
        if sample.shards < PACER_PROBE_MIN_SHARDS
            && self.last_sample_unsent
            && self
                .last_sample
                .is_some_and(|prev| prev.shards >= PACER_PROBE_MIN_SHARDS)
        {
            return;
        }
        self.last_sample = Some(sample);
        self.last_sample_unsent = true;
    }

    /// Whether this attempt can wait a bounded RPI window for a non-key `FLAG_RECOVERY` P-frame
    /// before escalating to a full-IDR `RECOVER`.
    fn can_wait_for_rpi(&self) -> bool {
        self.version == DmVersion::V2
            && self.key_delivered
            && self.last_good_frame > 0
            && self
                .session
                .as_ref()
                .is_some_and(|session| session.codec.supports_rpi())
    }

    /// Bounded RPI wait window (`2 * srtt + 30 ms`, clamped to `[35 ms, 200 ms]`) before escalating
    /// from immediate `FEEDBACK` to a full-IDR `RECOVER`.
    fn rpi_grace(&self) -> i64 {
        let srtt = self.clock.srtt_us().unwrap_or(0);
        (2 * srtt + RPI_GRACE_MARGIN).clamp(RPI_GRACE_MIN, RPI_GRACE_MAX)
    }

    /// Direct v2 RPI-first recovery: reports `last_complete_frame_id` + `loss_events` via immediate
    /// `FEEDBACK` and waits `rpi_grace()` for a non-key `FLAG_RECOVERY` P-frame before escalating
    /// to `RECOVER`.
    fn enter_rpi_wait(&mut self, now: i64, lost_id: u32, reason: RecoverReason) {
        if let Some(reassembly) = self.reassembly.as_mut() {
            reassembly.wait_for_key();
        }
        self.recovery.waiting_since = Some(now);
        self.recovery.rpi_waiting = true;
        self.recovery.lost_id = self.recovery.lost_id.max(lost_id);
        self.recovery.reason = Some(reason);
        self.recovery.resend_at = now + self.rpi_grace();
        self.send_feedback_now(now);
    }

    /// §7.6: the first loss starts the wait and a RECOVER; while waiting, each new loss event sends one at once.
    fn enter_wait(&mut self, now: i64, lost_id: u32, reason: RecoverReason) {
        let effective_reason = if self.recovery.waiting_since.is_some()
            && self.recovery.reason.is_some_and(reason_requires_idr)
            && !reason_requires_idr(reason)
        {
            self.recovery.reason.expect("existing IDR-requiring reason")
        } else {
            reason
        };
        let needs_idr = !self.key_delivered || reason_requires_idr(effective_reason);
        if let Some(reassembly) = self.reassembly.as_mut() {
            if needs_idr {
                reassembly.wait_for_idr();
            } else {
                reassembly.wait_for_key();
            }
        }
        if self.recovery.waiting_since.is_none() {
            self.recovery.waiting_since = Some(now);
        }
        self.recovery.rpi_waiting = false;
        self.recovery.lost_id = self.recovery.lost_id.max(lost_id);
        self.recovery.reason = Some(effective_reason);
        self.send_recover(now, lost_id, effective_reason);
        self.recovery.resend_at = now + self.recover_interval();
    }

    /// When the running key-frame wait fails the attempt (§7.6): KEY_WAIT_TIMEOUT after it began, not counting
    /// the time a hold kept it from running. The hold in force is counted to its bound, which is what it keeps
    /// unless it is released first.
    fn key_wait_deadline(&self) -> Option<i64> {
        let since = self.recovery.waiting_since?;
        let deadline = since + KEY_WAIT_TIMEOUT + self.recovery.held_us;
        Some(match self.key_wait_hold {
            Some(start) => deadline + self.held_span(start, start + KEY_WAIT_HOLD_MAX),
            None => deadline,
        })
    }

    /// When the running wait fails the attempt (§7.6): at its deadline, or while a key frame that would end it is
    /// still arriving, REASSEMBLY_AGE after the wait began, not counting the time a hold kept it from running. On a
    /// slow link the key frame takes longer to send than KEY_WAIT_TIMEOUT leaves, and a new attempt would only send
    /// the same picture's key frame again at the same pace; a display switch's hold must not use up that time. A key
    /// frame whose shards stop is lost by the backstop, and one that trickles by the memory bound; the cap also bounds
    /// a chain of key frames that each arrive and never complete, in ACTIVE, where neither NO_VIDEO_TIMEOUT (a key
    /// frame was delivered) nor FRAME_SILENCE_FAIL runs: to REASSEMBLY_AGE, and KEY_WAIT_HOLD_MAX more under a hold.
    fn key_wait_fails_at(&self) -> Option<i64> {
        let deadline = self.key_wait_deadline()?;
        Some(if self.is_key_arriving() {
            deadline.max(deadline - KEY_WAIT_TIMEOUT + REASSEMBLY_AGE)
        } else {
            deadline
        })
    }

    /// A key frame with an id above the lost one is being received (§7.6).
    fn is_key_arriving(&self) -> bool {
        self.reassembly
            .as_ref()
            .is_some_and(|reassembly| reassembly.is_receiving_key_after(self.recovery.lost_id))
    }

    /// How much of the running wait the hold from `start` to `end` keeps from counting: the part of it after
    /// the wait began, and nothing of a wait whose time ran out before the hold began.
    fn held_span(&self, start: i64, end: i64) -> i64 {
        let Some(since) = self.recovery.waiting_since else {
            return 0;
        };
        if since + KEY_WAIT_TIMEOUT + self.recovery.held_us <= start {
            return 0;
        }
        (end - since.max(start)).max(0)
    }

    /// The display-switch design, section 6: while the viewer knows a switch of the host's display is in
    /// progress, a key-frame wait does not count toward KEY_WAIT_TIMEOUT, so a loss just before or during the
    /// switch does not fail the attempt `no_video` before the new display's key frame can land. A hold lasts
    /// until it is released, and keeps the timer from running for at most KEY_WAIT_HOLD_MAX from its start;
    /// then the timer runs as usual, also for a wait that began under it. Holding again while held changes
    /// nothing, so the bound counts from the first call. Releasing lets the running wait go on with the held
    /// time left out. No other timer is held.
    pub fn hold_key_wait(&mut self, now: i64, held: bool) {
        match (held, self.key_wait_hold) {
            (true, None) => self.key_wait_hold = Some(now),
            (false, Some(start)) => {
                let end = now.min(start + KEY_WAIT_HOLD_MAX);
                self.recovery.held_us += self.held_span(start, end);
                self.key_wait_hold = None;
            }
            _ => {}
        }
    }

    fn recover_interval(&self) -> i64 {
        let srtt = self.clock.srtt_us().unwrap_or(0);
        let interval = self
            .reassembly
            .as_ref()
            .map_or(DEFAULT_FRAME_INTERVAL, Reassembly::frame_interval);
        (3 * srtt + 2 * interval).clamp(RECOVER_RESEND_MIN, RECOVER_RESEND_MAX)
    }

    /// RTT-scaled viewer silence timeout: unchanged on v1 (600 ms); on v2 scales up to 3 s on
    /// high-RTT cellular paths so transient fades do not drop the session.
    fn viewer_silence_fail(&self) -> i64 {
        if self.version == DmVersion::V2 {
            self.clock.srtt_us().map_or(VIEWER_SILENCE_FAIL, |srtt| {
                (15 * srtt).clamp(VIEWER_SILENCE_FAIL, VIEWER_SILENCE_FAIL_MAX)
            })
        } else {
            VIEWER_SILENCE_FAIL
        }
    }

    /// RTT-scaled consent pause used to ignore forged ICMP errors while the host is still heard.
    fn host_consent_pause(&self) -> i64 {
        if self.version == DmVersion::V2 {
            self.clock.srtt_us().map_or(HOST_CONSENT_PAUSE, |srtt| {
                (3 * srtt).clamp(HOST_CONSENT_PAUSE, HOST_CONSENT_PAUSE_MAX)
            })
        } else {
            HOST_CONSENT_PAUSE
        }
    }

    /// Sustained loss-storm teardown threshold for Direct v2 (4 s - 6 s, RTT-scaled).
    fn storm_fail_v2(&self) -> i64 {
        self.clock.srtt_us().map_or(STORM_FAIL_MIN_V2, |srtt| {
            (15 * srtt).clamp(STORM_FAIL_MIN_V2, STORM_FAIL_MAX_V2)
        })
    }

    fn storm_entry(&mut self, now: i64, is_loss: bool) {
        if self.version == DmVersion::V2 {
            match self
                .storm
                .record_v2(now, is_loss, self.clock.srtt_us().unwrap_or(0))
            {
                StormV2::Storm => {
                    let first = self.storm_since.is_none();
                    let since = *self.storm_since.get_or_insert(now);
                    if first {
                        // Alert the host immediately so rate control cuts bitrate before teardown.
                        self.feedback(now);
                    }
                    if now - since >= self.storm_fail_v2() {
                        self.fail(now, Reason::LossStorm, true);
                    }
                }
                StormV2::SparseLoss => {
                    if let Some(since) = self.storm_since {
                        if is_loss && now - since >= self.storm_fail_v2() {
                            self.fail(now, Reason::LossStorm, true);
                        }
                    }
                }
                StormV2::Clear => {
                    self.storm_since = None;
                }
            }
            return;
        }
        if self.storm.record(now, is_loss) {
            self.fail(now, Reason::LossStorm, true);
        }
    }

    // ---- decoder reports -----------------------------------------------------------------------------------------

    fn maybe_present(&mut self, now: i64) {
        if self.state != State::Active || !self.handshake.gate_passed || !self.presented_or_hidden {
            return;
        }
        self.presenting_at = Some(now);
        self.set_state(now, State::Presenting, Reason::None);
        self.queue_state(ViewerState::Presenting, Reason::None);
        self.last_feedback_at = i64::MIN / 2;
        self.feedback(now);
        if self.lock_lane().make_ready(now) {
            self.event(EVENT_INPUT, INPUT_READY);
        }
        self.arm_fault();
        self.plan_upgrades(now);
    }

    fn arm_fault(&mut self) {
        if self.fault.kind != FAULT_NONE && self.fault.onset.is_none() {
            if let Some(presenting_at) = self.presenting_at {
                self.fault.onset = Some(presenting_at + self.fault.after_us);
            }
        }
    }

    fn is_receiving(&self) -> bool {
        matches!(self.state, State::Active | State::Presenting)
    }

    pub fn decoded(&mut self, now: i64, _frame_id: u32, hidden: bool) -> Result<(), ApiError> {
        if !self.is_receiving() {
            return Err(ApiError::InvalidState);
        }
        self.counters.decoded += 1;
        self.decode_failures = 0;
        if hidden {
            self.presented_or_hidden = true;
            self.maybe_present(now);
        }
        Ok(())
    }

    pub fn presented(&mut self, now: i64) -> Result<(), ApiError> {
        if !self.is_receiving() {
            return Err(ApiError::InvalidState);
        }
        self.counters.presented += 1;
        self.presented_or_hidden = true;
        self.maybe_present(now);
        Ok(())
    }

    pub fn decode_failed(&mut self, now: i64, frame_id: u32) -> Result<(), ApiError> {
        if !self.is_receiving() {
            return Err(ApiError::InvalidState);
        }
        self.decode_failures += 1;
        if self.decode_failures >= DECODE_FAILURES {
            self.fail(now, Reason::DecodeFailure, true);
        } else {
            self.enter_wait(now, frame_id, RecoverReason::DecodeError);
        }
        Ok(())
    }

    pub fn decode_stalled(&mut self, now: i64) -> Result<(), ApiError> {
        if !self.is_receiving() {
            return Err(ApiError::InvalidState);
        }
        self.fail(now, Reason::DecodeFailure, true);
        Ok(())
    }

    pub fn request_keyframe(
        &mut self,
        now: i64,
        frame_id: u32,
        reason: u32,
    ) -> Result<(), ApiError> {
        let reason = u8::try_from(reason)
            .ok()
            .and_then(RecoverReason::from_code)
            .filter(|reason| *reason != RecoverReason::FrameLost)
            .ok_or(ApiError::InvalidArgument)?;
        if !self.is_receiving() {
            return Err(ApiError::InvalidState);
        }
        self.enter_wait(now, frame_id, reason);
        Ok(())
    }

    // ---- input ----------------------------------------------------------------------------------------------------

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn send_input(&mut self, now: i64, packet: &[u8]) -> Result<(), ApiError> {
        let srtt = self.clock.srtt_us();
        let rtt_var = self.clock.rtt_var_us();
        let (result, was_ready) = {
            let mut lane = self.lock_lane();
            let was_ready = lane.state == LaneState::Ready;
            (lane.send(now, packet, srtt, rtt_var), was_ready)
        };
        match result {
            Ok(Some(body)) => {
                self.emit(now, INPUT, &body, body.len(), false);
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(SendRefusal::Invalid) => Err(ApiError::InvalidArgument),
            Err(SendRefusal::Limit) => {
                if was_ready {
                    self.lane_failed(now, Reason::InputLimit);
                }
                Err(ApiError::Limit)
            }
        }
    }

    /// The lane failed (§10.3). A version 1 attempt goes on without it, and its owner moves input to the
    /// other lane. Version 2 has no other lane, so the attempt ends with the lane's reason: `input_stalled`
    /// or `input_limit`.
    pub(crate) fn lane_failed(&mut self, now: i64, reason: Reason) {
        if self.version == DmVersion::V2 {
            self.fail(now, reason, true);
            return;
        }
        if self.lock_lane().fail() {
            self.counters.input_lane_offs += 1;
            self.queue_state(ViewerState::InputLaneOff, reason);
            self.event(EVENT_INPUT, INPUT_FAILED);
        }
    }

    /// Fails the attempt with `internal_error` (e.g. PN exhaustion detected by the lock-free `SendHandle`).
    pub(crate) fn fail_internal(&mut self, now: i64) {
        self.fail(now, Reason::InternalError, true);
    }

    /// Version 2: the session settled `audio`, so AUDIO is opened from here (the Direct audio design, §4.3).
    /// Once, before the offer: INVALID_STATE on a version 1 engine, a second time, and after the offer.
    pub fn enable_audio(&mut self) -> Result<(), ApiError> {
        if self.version != DmVersion::V2 || self.audio || self.state != State::Idle {
            return Err(ApiError::InvalidState);
        }
        self.audio = true;
        Ok(())
    }

    /// Version 2: the session settled `ecn` (RFC 9331 L4S), so authenticated VIDEO / VIDEO_RETX ECN
    /// markings are counted and echoed in FEEDBACK. Ignored on a version 1 engine.
    pub fn enable_ecn(&mut self) {
        if self.version == DmVersion::V2 && self.state == State::Idle {
            self.ecn_enabled = true;
        }
    }

    /// Version 2: enable negotiated compact PING/PONG (~64 B keepalive + periodic 5 s full-MTU PMTUD).
    pub fn enable_compact_ping(&mut self) {
        if self.version == DmVersion::V2 && self.state == State::Idle {
            self.compact_ping = true;
        }
    }

    /// Version 2: enable negotiated adaptive zero/low FEC on 0%-loss NACK paths.
    pub fn enable_adaptive_fec(&mut self) {
        if self.version == DmVersion::V2 && self.state == State::Idle {
            self.adaptive_fec = true;
        }
    }

    /// Version 2: enable negotiated unpadded single/last data shards.
    pub fn enable_unpadded_shards(&mut self) {
        if self.version == DmVersion::V2 && self.state == State::Idle {
            self.unpadded_shards = true;
        }
    }

    /// Version 2: enable negotiated 20 ms low-data Opus mode for metered/low-rate links.
    pub fn enable_audio_low_data(&mut self) {
        if self.version == DmVersion::V2 && self.state == State::Idle {
            self.audio_low_data = true;
        }
    }

    /// Whether 20 ms low-data Opus mode has been negotiated for this endpoint.
    pub fn audio_low_data_enabled(&self) -> bool {
        self.audio_low_data
    }

    /// The session's audio refused an AUDIO body that was opened: as for a malformed body of every type, the
    /// attempt fails with `internal_error` (§4.1).
    pub fn audio_refused(&mut self, now: i64) {
        self.fail(now, Reason::InternalError, true);
    }

    /// The newest GRANT body kept and not yet taken, once.
    pub fn take_grant(&mut self) -> Option<[u8; GRANT_BODY_LEN]> {
        self.grant.take()
    }

    /// After INPUT FENCED, the next held item the host did not forward. A version 2 attempt is never fenced
    /// and holds nothing: its unacknowledged input ends with it.
    pub fn take_unacked_input(&mut self) -> Result<Option<(u32, Vec<u8>)>, ApiError> {
        if self.version == DmVersion::V2 {
            return Err(ApiError::InvalidState);
        }
        self.lock_lane()
            .take_unacked()
            .ok_or(ApiError::InvalidState)
    }

    // ---- faults ---------------------------------------------------------------------------------------------------

    pub fn set_fault(&mut self, kind: u32, after_ms: u32, param: u32) -> Result<(), ApiError> {
        if kind > FAULT_SIZE_CEILING || (kind == FAULT_DROP_RATIO && param > 100) {
            return Err(ApiError::InvalidArgument);
        }
        self.fault = Fault {
            kind,
            after_us: after_ms as i64 * MS,
            param,
            onset: None,
        };
        self.arm_fault();
        Ok(())
    }

    /// A receive error other than a temporary one (§5.16).
    pub fn socket_failed(&mut self, now: i64) {
        if self.state >= State::Validating {
            self.fail(now, Reason::SocketError, true);
        }
    }

    /// Puts an item taken by `take_unacked_input` back when the caller's buffer was too small.
    pub fn untake_unacked_input(&mut self, order: u32, packet: Vec<u8>) {
        self.lock_lane().untake(order, packet);
    }

    /// Tests: what a silent frame's reassembly output does (§7.6 rule 3), at any rate.
    #[cfg(test)]
    pub fn request_probe_ping(&mut self, now: i64) {
        self.apply(
            now,
            Output {
                probe_ping: true,
                ..Output::default()
            },
        );
    }

    pub fn peek_control_len(&self) -> Option<usize> {
        self.control.front().map(Vec::len)
    }

    // ---- timers ---------------------------------------------------------------------------------------------------

    pub fn next_timer(&self) -> Option<i64> {
        struct MinDeadline(Option<i64>);
        impl MinDeadline {
            #[inline]
            fn push(&mut self, at: i64) {
                self.0 = Some(self.0.map_or(at, |cur| cur.min(at)));
            }
            #[inline]
            fn extend(&mut self, at: Option<i64>) {
                if let Some(at) = at {
                    self.push(at);
                }
            }
        }

        let mut next = MinDeadline(None);
        next.extend(self.close_copies.iter().min().copied());
        next.extend(self.recovery.second_copy_at.map(|(at, _)| at));
        match self.state {
            State::Offered => next.extend(
                self.offer
                    .as_ref()
                    .map(|offer| offer.sent_at + ANSWER_TIMEOUT),
            ),
            State::Validating if self.probing.is_some() => next.extend(self.probing_deadline()),
            State::Validating if self.handshake.hello_count > 0 => {
                next.push(self.handshake.first_hello_at + HANDSHAKE_TIMEOUT);
                if self.handshake.hello_count < HELLO_ATTEMPTS {
                    next.push(self.handshake.next_hello_at);
                }
            }
            State::Active | State::Presenting => {
                next.push(self.handshake.next_ping_at);
                next.extend(self.probes.due(self.handshake.last_ping_at));
                next.push(self.last_host_at + self.viewer_silence_fail());
                if !self.handshake.gate_decided {
                    next.push(self.handshake.active_at + RTT_GATE_DECIDE);
                }
                if self.state == State::Active && !self.key_delivered {
                    next.push(self.handshake.active_at + NO_VIDEO_TIMEOUT);
                }
                if self.state == State::Presenting {
                    next.push(
                        self.last_delivered_at.max(self.presenting_at.unwrap_or(0))
                            + FRAME_SILENCE_FAIL,
                    );
                }
                if self.recovery.waiting_since.is_some() {
                    next.extend(self.key_wait_fails_at());
                    next.push(self.recovery.resend_at);
                }
                if self.feedback_pending {
                    next.push(self.last_feedback_at + FEEDBACK_MIN_INTERVAL);
                }
                next.extend(self.feedback_repeat_at());
                next.extend(self.reassembly.as_ref().and_then(Reassembly::next_deadline));
                next.extend(self.lock_lane().next_deadline());
                next.extend(self.failing_since.map(|since| since + SEND_ERROR_FAIL));
                next.extend(self.fault.onset.filter(|_| self.fault_onset_us == 0));
                next.extend(self.upgrade_deadline());
            }
            _ => {}
        }
        next.0
    }

    pub fn on_timer(&mut self, now: i64) {
        self.send_due_closes(now);
        if !self.state.is_terminal() {
            if let Some((at, recover)) = self.recovery.second_copy_at {
                if now >= at {
                    self.recovery.second_copy_at = None;
                    self.emit(now, RECOVER, &recover.encode(), RECOVER_BODY, false);
                }
            }
        }
        match self.state {
            State::Offered => {
                if self
                    .offer
                    .as_ref()
                    .is_some_and(|offer| now - offer.sent_at >= ANSWER_TIMEOUT)
                {
                    self.fail(now, Reason::AnswerTimeout, true);
                }
            }
            State::Validating if self.probing.is_some() => self.probing_timers(now),
            State::Validating if self.handshake.hello_count > 0 => {
                if now - self.handshake.first_hello_at >= HANDSHAKE_TIMEOUT {
                    self.fail(now, self.silent_path(Reason::HandshakeTimeout), true);
                } else if self.handshake.hello_count < HELLO_ATTEMPTS
                    && now >= self.handshake.next_hello_at
                {
                    self.send_hello(now);
                }
            }
            State::Active | State::Presenting => self.receiving_timers(now),
            _ => {}
        }
    }

    fn receiving_timers(&mut self, now: i64) {
        if self.fault.onset.is_some_and(|onset| now >= onset) && self.fault_onset_us == 0 {
            self.fault_onset_us = self.fault.onset.expect("onset");
        }
        if let Some(reason) = self.liveness_failure(now) {
            self.fail(now, reason, true);
            return;
        }
        if !self.handshake.gate_decided && now - self.handshake.active_at >= RTT_GATE_DECIDE {
            self.decide_gate(now);
            if self.state.is_terminal() {
                return;
            }
        }
        if now >= self.handshake.next_ping_at {
            self.send_periodic_ping(now);
        }
        let mut output = Output::default();
        let srtt = self.clock.srtt_us();
        let rtt_var = self.clock.rtt_var_us();
        if let Some(reassembly) = self.reassembly.as_mut() {
            reassembly.set_round_trip(srtt);
            reassembly.set_rtt_var(rtt_var);
            reassembly.on_timer(now, &mut output);
        }
        self.apply(now, output);
        if self.state.is_terminal() {
            return;
        }
        self.send_due_probe(now);
        if self.recovery.waiting_since.is_some() && now >= self.recovery.resend_at {
            let reason = self.recovery.reason.unwrap_or(RecoverReason::FrameLost);
            let lost = self.recovery.lost_id;
            self.recovery.rpi_waiting = false;
            self.send_recover(now, lost, reason);
            self.recovery.resend_at = now + self.recover_interval();
        }
        if self.feedback_pending && now - self.last_feedback_at >= FEEDBACK_MIN_INTERVAL {
            self.feedback(now);
        }
        if self.feedback_repeat_at().is_some_and(|at| now >= at) {
            self.feedback(now);
        }
        self.input_timers(now);
        self.upgrade_timers(now);
    }

    /// A send whose first try met EMSGSIZE raised by an ICMP error (§5.16): the router's fragmentation needed, or
    /// a forgery. The immediate retry sent the datagram, so it ends nothing by itself.
    pub(super) fn note_too_large(&mut self, now: i64, report: &SendReport) {
        if report.errors[0] == Some(SendErrorClass::Icmp { is_too_large: true }) {
            self.too_large_at = Some(now);
        }
    }

    /// The reason an attempt whose path fell silent ends with: path_mtu when a send met a fragmentation needed
    /// since the host's last full-size packet (or in the handshake, before any), so the retry takes the smaller
    /// cap as it did when that error was fatal; `silence` otherwise. A forged error can only relabel a silence.
    pub(super) fn silent_path(&self, silence: Reason) -> Reason {
        if self
            .too_large_at
            .is_some_and(|at| at >= self.last_fullsize_at)
        {
            Reason::PathMtu
        } else {
            silence
        }
    }

    fn liveness_failure(&self, now: i64) -> Option<Reason> {
        if now - self.last_host_at >= self.viewer_silence_fail() {
            return Some(self.silent_path(Reason::LivenessTimeout));
        }
        if self
            .failing_since
            .is_some_and(|since| now - since >= SEND_ERROR_FAIL)
        {
            return Some(Reason::SocketError);
        }
        if self.state == State::Active
            && !self.key_delivered
            && now - self.handshake.active_at >= NO_VIDEO_TIMEOUT
        {
            return Some(Reason::NoVideo);
        }
        if self.key_wait_fails_at().is_some_and(|at| now >= at) {
            return Some(Reason::NoVideo);
        }
        let last_frame = self.last_delivered_at.max(self.presenting_at.unwrap_or(0));
        if self.state == State::Presenting && now - last_frame >= FRAME_SILENCE_FAIL {
            return Some(Reason::NoVideo);
        }
        None
    }

    fn input_timers(&mut self, now: i64) {
        let srtt = self.clock.srtt_us();
        let rtt_var = self.clock.rtt_var_us();
        let step = self.lock_lane().on_timer(now, srtt, rtt_var);
        match step {
            Ok(Some((body, retransmit))) => self.emit(now, INPUT, &body, body.len(), retransmit),
            Ok(None) => {}
            Err(LaneEvent::Failed(reason)) => self.lane_failed(now, reason),
        }
        if self.state == State::Presenting && self.lock_lane().rearm_now(now) {
            self.queue_state(ViewerState::InputLaneOn, Reason::None);
        }
    }

    // ---- stats ----------------------------------------------------------------------------------------------------

    pub fn is_send_failing(&self) -> bool {
        self.failing_since.is_some() || self.unreachable_since.is_some()
    }

    /// The attempt's datagram size, 0 while it has none: a version 2 attempt takes the size of the address it
    /// chooses, and has none while it probes.
    pub fn datagram_size(&self) -> u32 {
        self.session
            .as_ref()
            .filter(|_| self.probing.is_none())
            .map_or(0, |session| session.datagram_size as u32)
    }

    pub fn srtt_us(&self) -> Option<i64> {
        self.clock.srtt_us()
    }

    pub fn min_rtt_us(&self) -> Option<i64> {
        self.handshake.min_rtt
    }

    pub fn rtt_gate_us(&self) -> i64 {
        if self.handshake.gate_decided {
            self.handshake.gate_us
        } else {
            0
        }
    }

    pub fn clock(&self) -> Option<(i64, i64)> {
        self.clock.offset()
    }

    fn lock_lane(&self) -> MutexGuard<'_, LaneSender> {
        self.lane
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn shared_lane(&self) -> Arc<Mutex<LaneSender>> {
        Arc::clone(&self.lane)
    }

    pub(crate) fn send_handle(&self) -> Arc<SendHandle> {
        Arc::clone(&self.send_handle)
    }

    pub fn lane(&self) -> MutexGuard<'_, LaneSender> {
        self.lock_lane()
    }

    #[cfg(test)]
    pub fn lane_mut(&mut self) -> MutexGuard<'_, LaneSender> {
        self.lock_lane()
    }

    /// Tests: a viewer → host packet sealed with this attempt's keys, as a key-holding peer could send.
    #[cfg(test)]
    pub fn seal_as_viewer(&self, packet_type: u8, body: &[u8], body_len: usize) -> Option<Vec<u8>> {
        let guard = self
            .send_handle
            .seal
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let seal = guard.as_ref()?;
        let header = Header {
            packet_type,
            conn_id: seal.host_conn_id,
            pn: seal.pn.next()?,
        };
        let mut packet = Vec::with_capacity(HEADER_LEN + body_len + TAG_LEN);
        seal_packet(&seal.send_key, header, body, body_len, &mut packet);
        Some(packet)
    }

    /// What a received packet may change, for the "no state change before AEAD" tests.
    #[cfg(test)]
    pub fn digest(&self) -> String {
        format!(
            "{:?}{:?}{:?}{}{}{:?}{:?}{:?}{:?}{:?}{}{}",
            self.state,
            self.session.as_ref().map(|session| &session.replay),
            self.reassembly.as_ref().map(Reassembly::digest),
            self.last_fullsize_at,
            self.last_host_at,
            self.handshake.token,
            self.counters.packets_received,
            self.probing_digest(),
            self.grant_pn,
            self.grant,
            self.counters.ecn_ect1,
            self.counters.ecn_ce
        )
    }

    pub fn reassembly(&self) -> Option<&Reassembly> {
        self.reassembly.as_ref()
    }
}

/// Whether a recovery reason requires a full IDR (`FLAG_KEY`) rather than a non-key `FLAG_RECOVERY` P-frame.
fn reason_requires_idr(reason: RecoverReason) -> bool {
    matches!(
        reason,
        RecoverReason::DecodeError | RecoverReason::DecodeBacklog | RecoverReason::StreamError
    )
}

/// A shard's 32-bit send time on the host clock, extended to the full host time closest to the
/// frame's capture. Send times normally follow capture, but a host capture stamp can land a
/// little after the encode and send it describes, so the difference is signed.
fn send_time_near(capture_host_us: i64, send_us: u32) -> i64 {
    capture_host_us + i64::from(send_us.wrapping_sub(capture_host_us as u32) as i32)
}

#[cfg(test)]
mod send_time_tests {
    use super::send_time_near;

    #[test]
    fn a_send_time_extends_to_the_host_time_nearest_the_capture() {
        let capture = (5_i64 << 32) + 1_000;
        assert_eq!(send_time_near(capture, 1_500), capture + 500);
        // The low 32 bits wrapped between capture and send.
        let late = (5_i64 << 32) + i64::from(u32::MAX) - 10;
        assert_eq!(send_time_near(late, 20), late + 31);
        // A capture stamped just after the send it describes stays just after it, not 2^32 us later.
        assert_eq!(send_time_near(capture, 600), capture - 400);
        assert_eq!(
            send_time_near(5_i64 << 32, u32::MAX - 99),
            (5_i64 << 32) - 100
        );
    }
}

/// The key-wait hold (the display-switch design, section 5, "Timers a switch crosses"), on the simulator's clock.
/// At 20 fps a 250 ms window holds too few entries for the loss storm, so with every key frame lost only
/// KEY_WAIT_TIMEOUT and FRAME_SILENCE_FAIL can end the attempt, and the cases keep the two apart.
#[cfg(test)]
mod key_wait_hold_tests {
    use super::State;
    use crate::consts::{KEY_WAIT_TIMEOUT, MS, REASSEMBLY_AGE, SECOND};
    use crate::reason::Reason;
    use crate::rng::Rng;
    use crate::sim::world::World;
    use crate::wire;

    /// How late after its deadline the simulator may see a failure (one frame interval and the loss rules).
    const SLACK: i64 = 120 * MS;

    fn presenting(label: &str) -> World {
        let mut world = World::clean(Rng::from_env(label).next_u64());
        world.encoder.frame_interval = 50 * MS;
        world.present();
        world.run_for(300 * MS);
        world
    }

    /// Every key frame from here on is lost, so a key-frame wait starts and never ends by a key frame. The frames
    /// lost in the hole are not brought back by NACK.
    fn lose_every_key_frame(world: &mut World) {
        world.viewer.drop_key_shards = true;
        world.h2v.black_hole = Some(Box::new(crate::sim::world::carries_video));
        world.run_for(60 * MS);
        world.h2v.black_hole = Some(Box::new(crate::sim::world::is_retransmission));
    }

    /// A wait that begins under a hold does not count until the hold's 2 s are up, and then counts as usual:
    /// the attempt fails `no_video` KEY_WAIT_TIMEOUT after the bound, not at the wait's own deadline and not
    /// at the frame silence a hold without a bound would leave to end it. Asking for the hold again while it
    /// holds does not restart the bound.
    #[test]
    fn a_hold_pauses_the_key_wait_for_at_most_two_seconds() {
        let mut world = presenting("key_wait_hold_bound");
        let held_at = world.now;
        world.viewer.hold_key_wait(world.now, true);
        world.run_for(1500 * MS);
        assert!(
            !world.viewer.state.is_terminal(),
            "{:?}",
            world.viewer.reason
        );
        world.viewer.hold_key_wait(world.now, true);
        lose_every_key_frame(&mut world);
        world.run_for(3 * SECOND);
        assert_eq!(world.viewer.reason, Reason::NoVideo);
        let bound_ends = held_at + 2 * SECOND;
        let failed = world.viewer.terminal_us;
        assert!(
            (bound_ends + KEY_WAIT_TIMEOUT..=bound_ends + KEY_WAIT_TIMEOUT + SLACK)
                .contains(&failed),
            "failed {} ms after the hold",
            (failed - held_at) / MS
        );
    }

    /// An ACTIVE attempt whose first key frame was delivered and that never presents (no decode finishes), so that
    /// neither NO_VIDEO_TIMEOUT nor FRAME_SILENCE_FAIL runs, and the id of that key frame.
    fn active_with_a_key_frame(label: &str) -> (World, u32) {
        let mut world = World::clean(Rng::from_env(label).next_u64());
        world.decoder.decode_us = 3600 * SECOND;
        world.encoder.key_bytes = 2_000_000;
        world.offer();
        let delivered = world.run_while(3 * SECOND, |world| world.viewer.key_delivered);
        assert!(delivered, "{:?}", world.viewer.reason);
        assert_eq!(world.viewer.state, State::Active);
        let first = world.viewer.last_good_frame;
        (world, first)
    }

    /// Until `until` or the attempt ends, every frame after `first` is a 2 MB key frame whose last data shard and
    /// parity are dropped, sent back to back, so each is lost only once the next one's shards arrive (and no copy
    /// a NACK asks for arrives) and a key frame is always arriving.
    fn arrive_key_frames_that_never_complete(world: &mut World, first: u32, until: i64) {
        world.h2v.black_hole = Some(Box::new(crate::sim::world::is_retransmission));
        let k = world.admitted[0].3 as u16;
        while !world.viewer.state.is_terminal() && world.now < until {
            world.encoder.force_key = true;
            let newest = world
                .viewer
                .reassembly
                .as_ref()
                .map_or(0, |r| r.highest_seen);
            if newest > first {
                world.viewer.drop_tail = Some((newest, k - 1));
            }
            world.run_for(MS);
        }
    }

    /// §7.6: a chain of key frames that each arrive and never complete holds a wait for at most REASSEMBLY_AGE
    /// from its start, in an ACTIVE attempt where no other timer ends it. A decode error starts the wait.
    #[test]
    fn a_chain_of_arriving_key_frames_holds_a_wait_for_at_most_the_reassembly_age() {
        let (mut world, first) = active_with_a_key_frame("key_wait_chain");
        let decode_error = wire::RecoverReason::DecodeError as u32;
        let now = world.now;
        world
            .viewer
            .request_keyframe(now, first, decode_error)
            .expect("receiving");
        let since = world.viewer.recovery.waiting_since.expect("waiting");
        arrive_key_frames_that_never_complete(&mut world, first, since + REASSEMBLY_AGE + SECOND);
        assert_eq!(world.viewer.reason, Reason::NoVideo);
        assert!(world.viewer.presenting_at.is_none());
        let failed = world.viewer.terminal_us - since;
        assert!(
            (REASSEMBLY_AGE..=REASSEMBLY_AGE + SLACK).contains(&failed),
            "failed {} ms into the wait",
            failed / MS
        );
    }

    /// §7.6 and the display-switch design: a wait that began under a hold counts REASSEMBLY_AGE from its running
    /// start, so the hold does not use up the time an arriving key frame is given, and the cap still holds. The
    /// chain above, with the wait begun under a hold that is released 1.8 s later: the attempt fails REASSEMBLY_AGE
    /// after the release. Before, the cap counted from the wait's start, which the hold had used, and the attempt
    /// failed `no_video` KEY_WAIT_TIMEOUT after the release with a key frame still arriving.
    #[test]
    fn a_held_wait_gives_an_arriving_key_frame_the_reassembly_age_from_its_release() {
        let (mut world, first) = active_with_a_key_frame("key_wait_held_chain");
        let decode_error = wire::RecoverReason::DecodeError as u32;
        let now = world.now;
        world.viewer.hold_key_wait(now, true);
        world
            .viewer
            .request_keyframe(now, first, decode_error)
            .expect("receiving");
        arrive_key_frames_that_never_complete(&mut world, first, now + 1800 * MS);
        assert!(
            !world.viewer.state.is_terminal(),
            "{:?}",
            world.viewer.reason
        );
        let released = world.now;
        world.viewer.hold_key_wait(released, false);
        arrive_key_frames_that_never_complete(
            &mut world,
            first,
            released + REASSEMBLY_AGE + SECOND,
        );
        assert_eq!(world.viewer.reason, Reason::NoVideo);
        assert!(world.viewer.presenting_at.is_none());
        let failed = world.viewer.terminal_us - released;
        assert!(
            (REASSEMBLY_AGE..=REASSEMBLY_AGE + SLACK).contains(&failed),
            "failed {} ms after the release",
            failed / MS
        );
    }

    /// A released hold lets the wait run on with the time it held left out: the wait outlives its own
    /// KEY_WAIT_TIMEOUT under the hold, and the attempt fails KEY_WAIT_TIMEOUT after the release of a hold that
    /// covered the whole wait so far.
    #[test]
    fn a_released_hold_lets_the_key_wait_run_on() {
        let mut world = presenting("key_wait_hold_release");
        world.viewer.hold_key_wait(world.now, true);
        world.run_for(300 * MS);
        lose_every_key_frame(&mut world);
        world.run_for(KEY_WAIT_TIMEOUT + 200 * MS);
        assert!(
            !world.viewer.state.is_terminal(),
            "{:?}",
            world.viewer.reason
        );
        let released_at = world.now;
        world.viewer.hold_key_wait(world.now, false);
        world.run_for(2 * SECOND);
        assert_eq!(world.viewer.reason, Reason::NoVideo);
        let failed = world.viewer.terminal_us;
        assert!(
            (released_at + KEY_WAIT_TIMEOUT..=released_at + KEY_WAIT_TIMEOUT + SLACK)
                .contains(&failed),
            "failed {} ms after the release",
            (failed - released_at) / MS
        );
    }

    fn video_shard_body(
        viewer: &super::ViewerEngine,
        frame_id: u32,
        flags: u8,
        index: u16,
        k: u16,
        now: i64,
    ) -> (usize, Vec<u8>) {
        let session = viewer.session.as_ref().expect("active session");
        let datagram_size = session.datagram_size;
        let shard_size = datagram_size - crate::consts::OVERHEAD - crate::consts::SHARD_HEADER_LEN;
        let frame_bytes = if k == 1 {
            64
        } else {
            (k as u32 - 1) * shard_size as u32 + 64
        };
        let header = wire::ShardHeader {
            frame_id,
            flags,
            discarded_before: 0,
            index,
            k,
            m: crate::consts::MIN_M as u16,
            frame_bytes,
            send_us: now as u32,
        };
        let mut body = Vec::with_capacity(crate::consts::SHARD_HEADER_LEN + shard_size);
        body.extend_from_slice(&header.encode());
        let mut payload = vec![0x55u8; shard_size];
        if index == 0 {
            let prefix = wire::FramePrefix {
                capture_us: now,
                encoded_us: now,
                codec: session.codec,
                key: flags & wire::FLAG_KEY != 0,
                layout_gen: 0,
            };
            payload[..crate::consts::PREFIX_LEN].copy_from_slice(&prefix.encode());
        }
        body.extend_from_slice(&payload);
        (datagram_size, body)
    }

    /// C3 (part 1): when frame N is declared lost and frame N+1 (key/recovery) completes in the
    /// same `advance()` pass, `apply()` must NOT re-arm `waiting_for_key` after `key_arrived`
    /// cleared it; subsequent normal P-frames must deliver instead of freezing.
    #[test]
    fn c3_same_pass_loss_then_key_does_not_rearm_waiting_for_key() {
        let mut world = presenting("c3_same_pass_recovery");
        let mut now = world.now;
        let n = world
            .viewer
            .reassembly
            .as_ref()
            .expect("reassembly")
            .digest()
            .0;
        world.viewer.out.frames.clear();

        // Deliver frame n+1 (FLAG_KEY) while frame n is unseen: n stays Unseen, n+1 completes.
        let (len, key_body) = video_shard_body(&world.viewer, n + 1, wire::FLAG_KEY, 0, 1, now);
        assert!(world
            .viewer
            .on_video(now, now, len, &key_body, false)
            .is_some());
        assert!(world.viewer.out.frames.is_empty());

        // Step viewer timers (without host retx) until frame n exhausts NACK and is declared lost
        // in the same `advance()` pass that delivers key frame n+1.
        for _ in 0..40 {
            now += 15 * MS;
            world.viewer.on_timer(now);
            if !world.viewer.out.frames.is_empty() {
                break;
            }
        }
        assert_eq!(world.viewer.out.frames.len(), 1);
        assert_eq!(world.viewer.out.frames[0].frame.id, n + 1);
        assert!(world.viewer.recovery.waiting_since.is_none());
        assert!(
            !world
                .viewer
                .reassembly
                .as_ref()
                .expect("reassembly")
                .is_waiting(),
            "same-pass key completion must leave reassembly out of key-wait"
        );

        // Next normal P-frame n+2 must deliver cleanly (pre-fix dropped it forever).
        world.viewer.out.frames.clear();
        now += 16 * MS;
        let (len, p_body) = video_shard_body(&world.viewer, n + 2, 0, 0, 1, now);
        assert!(world
            .viewer
            .on_video(now, now, len, &p_body, false)
            .is_some());
        assert_eq!(world.viewer.out.frames.len(), 1);
        assert_eq!(world.viewer.out.frames[0].frame.id, n + 2);
    }

    /// C3 (part 2): when frame 1 (key) completes and frame 2 is declared lost in the same
    /// `advance()` pass, `apply()` delivers frame 1 BEFORE entering recovery wait so
    /// `key_delivered` and `RECOVER.last_good_frame_id` accurately report frame 1.
    #[test]
    fn c3_same_pass_key_delivery_updates_last_good_frame_before_entering_wait() {
        let mut world = World::clean(Rng::from_env("c3_deliver_before_wait").next_u64());
        world.h2v.black_hole = Some(Box::new(crate::sim::world::carries_video));
        world.offer();
        let active = world.run_while(2 * SECOND, |w| w.viewer.state == State::Active);
        assert!(active);
        assert!(!world.viewer.key_delivered);
        assert_eq!(world.viewer.last_good_frame, 0);

        let now = world.now;
        // Shard 0 of 2 for frame 1 (FLAG_KEY): keeps next_expected pinned at 1.
        let (len, f1_s0) = video_shard_body(&world.viewer, 1, wire::FLAG_KEY, 0, 2, now);
        assert!(world
            .viewer
            .on_video(now, now, len, &f1_s0, false)
            .is_some());
        // Frame 2 completes with a mismatched prefix codec so reassembly marks slot 2 as
        // `Slot::Lost { had_shards: true }` immediately while frame 1 still blocks `advance()`.
        let (len, mut f2) = video_shard_body(&world.viewer, 2, 0, 0, 1, now + 5 * MS);
        f2[crate::consts::SHARD_HEADER_LEN + 16] = 0xff;
        assert!(world
            .viewer
            .on_video(now + 5 * MS, now + 5 * MS, len, &f2, false)
            .is_some());
        assert!(world.viewer.out.frames.is_empty());
        assert!(world.viewer.recovery.waiting_since.is_none());

        // Complete frame 1: advance() delivers frame 1 AND processes Slot::Lost(2) in one pass.
        let (len, f1_s1) = video_shard_body(&world.viewer, 1, wire::FLAG_KEY, 1, 2, now + 10 * MS);
        assert!(world
            .viewer
            .on_video(now + 10 * MS, now + 10 * MS, len, &f1_s1, false)
            .is_some());
        assert!(world.viewer.key_delivered);
        assert_eq!(world.viewer.last_good_frame, 1);
        let recover = world
            .viewer
            .recovery
            .second_copy_at
            .expect("RECOVER armed for lost frame 2")
            .1;
        assert_eq!(recover.lost_frame_id, 2);
        assert_eq!(
            recover.last_good_frame_id, 1,
            "RECOVER must report delivered frame 1, not stale 0"
        );
    }

    /// H15: after `decode_failed()`, an in-flight non-key `FLAG_RECOVERY` P-frame must NOT clear
    /// `self.recovery` or deliver; only a full `FLAG_KEY` IDR satisfies the wait.
    #[test]
    fn h15_decode_failed_ignores_non_key_recovery_frame_until_idr() {
        let mut world = presenting("h15_decode_failed_idr");
        let now = world.now;
        let last = world.viewer.last_good_frame;
        let next_id = world
            .viewer
            .reassembly
            .as_ref()
            .expect("reassembly")
            .digest()
            .0;
        world.viewer.out.frames.clear();

        world.viewer.decode_failed(now, last).expect("receiving");
        assert!(world.viewer.recovery.waiting_since.is_some());

        // In-flight non-key FLAG_RECOVERY P-frame must be dropped and keep recovery armed.
        let (len, rec_body) = video_shard_body(
            &world.viewer,
            next_id,
            wire::FLAG_RECOVERY,
            0,
            1,
            now + 10 * MS,
        );
        assert!(world
            .viewer
            .on_video(now + 10 * MS, now + 10 * MS, len, &rec_body, false)
            .is_some());
        assert!(world.viewer.out.frames.is_empty());
        assert!(
            world.viewer.recovery.waiting_since.is_some(),
            "non-key FLAG_RECOVERY must not wipe DecodeError recovery wait"
        );
        assert!(world
            .viewer
            .reassembly
            .as_ref()
            .expect("reassembly")
            .is_waiting());

        // Full IDR satisfies the wait and resumes delivery.
        let (len, idr_body) = video_shard_body(
            &world.viewer,
            next_id + 1,
            wire::FLAG_KEY,
            0,
            1,
            now + 20 * MS,
        );
        assert!(world
            .viewer
            .on_video(now + 20 * MS, now + 20 * MS, len, &idr_body, false)
            .is_some());
        assert_eq!(world.viewer.out.frames.len(), 1);
        assert_eq!(world.viewer.out.frames[0].frame.id, next_id + 1);
        assert!(world.viewer.recovery.waiting_since.is_none());
    }

    /// H14: compact PING fallback waits >= 1 RTT, ignores 5 ms probe bursts, and keeps accepting
    /// in-flight 64 B PONGs even if compact sending was disabled.
    #[test]
    fn h14_compact_ping_survives_high_rtt_and_probes_and_accepts_inflight_pong() {
        let mut world = presenting("h14_compact_ping");
        let mut now = world.now;
        world.viewer.compact_ping = true;
        world.viewer.handshake.pong_seen = true;
        world.viewer.handshake.periodic_pings = crate::consts::PING_BURST + 1;
        world.viewer.handshake.compact_pong_seen = false;
        world.viewer.handshake.compact_pings_unanswered = 0;
        world.viewer.handshake.first_compact_ping_at = None;
        world.viewer.handshake.compact_ping_send_disabled = false;
        world.viewer.last_fullsize_at = now;
        // Establish a steady 250 ms RTT (~0 ms variance) in ClockSync.
        world.viewer.clock = super::ClockSync::default();
        for _ in 0..21 {
            world
                .viewer
                .clock
                .add(now - 250 * MS, now - 125 * MS, now - 125 * MS, now);
        }

        // Two periodic pings at 0 ms and +100 ms plus two 5 ms probe pings (< 250 ms RTT):
        // compact sending must remain enabled and all emitted pings must be 64 B.
        world.viewer.out.datagrams.clear();
        world.viewer.send_ping(now, true);
        world.viewer.send_ping(now + 5 * MS, false);
        world.viewer.send_ping(now + 10 * MS, false);
        world.viewer.send_ping(now + 100 * MS, true);
        world.viewer.send_ping(now + 200 * MS, true);
        assert!(!world.viewer.handshake.compact_ping_send_disabled);
        assert!(world
            .viewer
            .out
            .datagrams
            .iter()
            .all(|d| d.len() == crate::consts::COMPACT_PING_LEN));

        // Past >= 1 RTT (300 ms) with unanswered periodic compact PINGs: sending falls back to full-size.
        now += 300 * MS;
        world.viewer.out.datagrams.clear();
        world.viewer.send_ping(now, true);
        assert!(world.viewer.handshake.compact_ping_send_disabled);
        assert_eq!(
            world.viewer.out.datagrams.last().unwrap().len(),
            world.viewer.session.as_ref().unwrap().datagram_size
        );

        // An in-flight 64 B PONG arriving after send fallback must STILL be accepted cleanly.
        let rejected_before = world.viewer.counters.packets_rejected;
        let conn_id = world.viewer.offer.as_ref().unwrap().viewer_conn_id;
        let pong = wire::Pong {
            t1: now - 250 * MS,
            seq: 99,
            t2: now - 125 * MS,
            t3: now - 125 * MS,
            last_sent_frame_id: world.viewer.last_good_frame,
        };
        let mut pkt = Vec::new();
        wire::seal_packet(
            &world.viewer.session.as_ref().unwrap().keys.receive,
            wire::Header {
                packet_type: wire::PONG,
                conn_id,
                pn: 1_000_000,
            },
            &pong.encode(),
            crate::consts::COMPACT_PING_BODY,
            &mut pkt,
        );
        assert_eq!(pkt.len(), crate::consts::COMPACT_PING_LEN);
        world.viewer.on_datagram(now + MS, now + MS, &mut pkt);
        assert_eq!(world.viewer.counters.packets_rejected, rejected_before);
        assert!(world.viewer.handshake.compact_pong_seen);
        assert!(!world.viewer.handshake.compact_ping_send_disabled);
    }

    /// M5: once `send_feedback_now` transmits a `>= 8` shard sample, a subsequent fresh 4–7 shard
    /// sample arriving while `feedback_pending == true` must be recorded rather than dropped.
    #[test]
    fn m5_sent_large_sample_does_not_drop_fresh_four_shard_sample() {
        let mut world = presenting("m5_sample_sent");
        let now = world.now;
        let big = super::super::reassembly::Spread {
            id: 100,
            shards: 10,
            recv_spread_us: 2_000,
            send_spread_us: 1_500,
        };
        let small = super::super::reassembly::Spread {
            id: 101,
            shards: 5,
            recv_spread_us: 8_000,
            send_spread_us: 2_000,
        };

        // While the 10-shard sample is still unsent, a 5-shard sample must not overwrite it.
        world.viewer.record_sample(big);
        world.viewer.record_sample(small);
        assert_eq!(world.viewer.last_sample, Some(big));

        // After `send_feedback_now` transmits `big`, a pending feedback window from a small
        // completion must NOT block a fresh 5-shard sample from being recorded.
        world.viewer.send_feedback_now(now);
        world.viewer.feedback_pending = true;
        world.viewer.record_sample(small);
        assert_eq!(
            world.viewer.last_sample,
            Some(small),
            "fresh 4-7 shard sample must not be dropped after previous large sample was sent"
        );
    }

    #[test]
    fn apply_keeps_large_lost_spread_when_trailing_small_spread_is_lost_in_same_pass() {
        use super::super::reassembly::{Output, Spread};

        let mut world = presenting("lost_spread_large_kept");
        let now = world.now;
        world.viewer.last_sample = None;
        world.viewer.last_sample_unsent = false;

        let small_before = Spread {
            id: 2211,
            shards: 7,
            recv_spread_us: 8_400,
            send_spread_us: 7_860,
        };
        let large = Spread {
            id: 2209,
            shards: 29,
            recv_spread_us: 40_600,
            send_spread_us: 26_724,
        };
        let small_after = Spread {
            id: 2210,
            shards: 7,
            recv_spread_us: 8_400,
            send_spread_us: 7_860,
        };
        let output = Output {
            spreads: vec![small_before, large, small_after],
            ..Default::default()
        };
        world.viewer.apply(now, output);
        assert_eq!(
            world.viewer.last_sample,
            Some(large),
            "a 4-7 shard lost spread must not shadow a >= 8 shard lost spread in the same pass"
        );
    }

    /// M6: entering a terminal state (`Stopped`/`Failed`) clears `second_copy_at` so `on_timer`
    /// never seals or emits a duplicate `RECOVER` after `CLOSE`.
    #[test]
    fn m6_terminal_state_clears_second_recover_copy() {
        let mut world = presenting("m6_second_copy_cleared");
        let now = world.now;
        world
            .viewer
            .send_recover(now, 10, wire::RecoverReason::FrameLost);
        assert!(world.viewer.recovery.second_copy_at.is_some());

        world.viewer.stop(now + MS, Reason::None);
        assert!(world.viewer.state.is_terminal());
        assert!(world.viewer.recovery.second_copy_at.is_none());

        world.viewer.out.datagrams.clear();
        world.viewer.close_copies.clear();
        world
            .viewer
            .on_timer(now + crate::consts::RECOVER_COPY_GAP + MS);
        assert!(
            world.viewer.out.datagrams.is_empty(),
            "RECOVER must not be sent after terminal state"
        );
    }

    /// M10: duplicate PONGs carrying the same `PING_BURST` sequence number must not prematurely
    /// satisfy the burst count and decide the RTT gate.
    #[test]
    fn m10_duplicate_burst_pong_seq_does_not_decide_rtt_gate() {
        let mut world = presenting("m10_dedup_burst_pong");
        let now = world.now;
        let datagram_size = world.viewer.session.as_ref().unwrap().datagram_size;
        world.viewer.handshake.gate_decided = false;
        world.viewer.handshake.burst_pongs_mask = 0;

        let dup = wire::Pong {
            t1: now - 10 * MS,
            seq: 0,
            t2: now - 5 * MS,
            t3: now - 5 * MS,
            last_sent_frame_id: world.viewer.last_good_frame,
        };
        for step in 0..crate::consts::PING_BURST {
            world.viewer.on_pong(
                now + step as i64 * MS,
                now + step as i64 * MS,
                datagram_size,
                dup,
            );
        }
        assert!(
            !world.viewer.handshake.gate_decided,
            "repeated seq=0 PONGs must not close the RTT gate"
        );

        for seq in 1..crate::consts::PING_BURST {
            let pong = wire::Pong { seq, ..dup };
            world.viewer.on_pong(
                now + 20 * MS + seq as i64 * MS,
                now + 20 * MS + seq as i64 * MS,
                datagram_size,
                pong,
            );
        }
        assert!(
            world.viewer.handshake.gate_decided,
            "all distinct PING_BURST seqs decide the RTT gate"
        );
    }

    #[test]
    fn send_tokens_prioritize_tier0_over_mic_over_retransmit_and_nack() {
        use super::{
            DmVersion, PacketKey, PnCounter, SealResult, SendHandle, SendSeal, CHALLENGE_ACK,
            CLOSE, FEEDBACK, INPUT, MIC_AUDIO, NACK, NACK_BODY, PING,
        };
        use std::sync::Arc;

        let handle = SendHandle::new(DmVersion::V2);
        handle.set_seal(Some(SendSeal {
            host_conn_id: 7,
            send_key: Arc::new(PacketKey::new(DmVersion::V2, &[1; 32], &[2; 12])),
            pn: Arc::new(PnCounter::default()),
        }));
        let body = [0u8; 32];
        let mut pn_seen = 0u64;
        // Drain bucket from 200 down to 50 with NACK (Tier 2, reserve 50).
        while matches!(
            handle.seal_packet(0, NACK, &body, NACK_BODY, false),
            SealResult::Sealed(_)
        ) {
            pn_seen += 1;
        }
        assert_eq!(pn_seen, 151);
        assert!(matches!(
            handle.seal_packet(0, INPUT, &body, body.len(), true),
            SealResult::RateLimited
        ));

        // Tier 1 (MIC_AUDIO, reserve 16) still sends from 49 down to 16 (34 packets).
        let mut mic_sent = 0u64;
        while matches!(
            handle.seal_packet(0, MIC_AUDIO, &body, body.len(), false),
            SealResult::Sealed(_)
        ) {
            mic_sent += 1;
        }
        assert_eq!(mic_sent, 34);

        // Tier 0 (INPUT non-retransmit, PING, FEEDBACK, CLOSE, CHALLENGE_ACK; reserve 1)
        // still gets the final 15 tokens even after MIC_AUDIO yields.
        let mut tier0_sent = 0u64;
        for &kind in &[INPUT, PING, FEEDBACK, CLOSE, CHALLENGE_ACK] {
            for _ in 0..3 {
                assert!(matches!(
                    handle.seal_packet(0, kind, &body, body.len(), false),
                    SealResult::Sealed(_)
                ));
                tier0_sent += 1;
            }
        }
        assert_eq!(tier0_sent, 15);
        assert!(matches!(
            handle.seal_packet(0, INPUT, &body, body.len(), false),
            SealResult::RateLimited
        ));
    }
}
