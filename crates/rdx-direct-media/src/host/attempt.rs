//! One host attempt's data plane (sans-IO): path validation, consent, video admission, FEC, pacing, feedback,
//! recovery, bitrate and the input lane (§5-§7, §10.4, §12.2). The engine owns it under its lock.

use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use ring::rand::SystemRandom;

use super::bitrate::{Bitrate, BitrateLearned};
use super::engine::{Ctx, Outgoing};
use super::lane::LaneReceiver;
use super::pacer::{PaceChange, PaceLearned, Pacer, PathState, SpreadSample};
use super::quality::{Limits, Live, Reduction};
use super::{AudioSendError, BottleneckCut, HostAction};
use crate::codec::VideoCodec;
use crate::consts::*;
use crate::control::{DmHostState, HostState};
use crate::crypto::{random_bytes, EndpointKeys, PacketKey, PnCounter, ReplayWindow};
use crate::fec::{
    adaptive_parity_count, adaptive_zero_fec_fits_nack_horizon, frame_ratio, parity_count,
    LossLevel,
};
use crate::net::{SendErrorClass, SendReport};
use crate::reason::Reason;
use crate::stats::{RateWindow, SecondCounter};
use crate::v2::paths::datagram_size_on;
use crate::v2::{GrantError, GRANT_BODY_LEN, GRANT_PACKET_LEN};
use crate::wire::{self, *};

/// What an accepted frame gives its caller: the frame id, its parity shard count `m` and the frame's shared blob.
pub(super) type Admitted = (u32, usize, Arc<Vec<u8>>);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Phase {
    AwaitingHello,
    Challenging,
    Validated,
    Presenting,
}

#[derive(Clone, Copy)]
struct Token {
    value: [u8; 16],
    source: SocketAddr,
    /// Version 2: the listener the HELLO arrived on, which is where its CHALLENGE_ACK must arrive too.
    local: Option<IpAddr>,
    expires: i64,
}

/// Where a version 2 attempt may be reached: the addresses of the newest list the host sent, and the datagram
/// cap its offer and answer agreed. A version 1 attempt has one listener, the offer's target, and no list.
#[derive(Clone)]
pub(crate) struct Listed {
    pub addresses: Vec<IpAddr>,
    pub cap: u16,
}

struct QueuedFrame {
    id: u32,
    flags: u8,
    blob: Arc<Vec<u8>>,
    frame_bytes: u32,
    k: usize,
    m: usize,
    parity: Option<Arc<Vec<u8>>>,
    next_index: usize,
    started_at: Option<i64>,
    discarded_before: u8,
    encoded_us: i64,
}

/// A frame whose sending completed, held for NACKs (§7.6): what it takes to send any of its shards again, and
/// how many more it may still send.
struct Retained {
    id: u32,
    flags: u8,
    discarded_before: u8,
    blob: Arc<Vec<u8>>,
    parity: Arc<Vec<u8>>,
    frame_bytes: u32,
    k: usize,
    m: usize,
    ended_at: i64,
    /// Shards it may still send again: its own k + m in all, however often it is asked for.
    budget: usize,
    /// The indices queued to be sent again.
    queued: Vec<u64>,
}

impl Retained {
    fn bytes(&self) -> usize {
        self.blob.len() + self.parity.len()
    }
}

/// Sets bit `index`; whether it was set already.
fn test_and_set(bits: &mut [u64], index: usize) -> bool {
    let (word, bit) = (index / 64, 1u64 << (index % 64));
    let was = bits[word] & bit != 0;
    bits[word] |= bit;
    was
}

/// When each shard of a frame of more than one burst was sent, in the order sent (§7.3): what the spread sample a
/// viewer gives of the frame is judged against.
struct SentShards {
    id: u32,
    /// Host clock when its first shard was sent.
    first_at: i64,
    /// The frame's shards, what the record counts towards SENT_SHARDS_KEPT.
    shards: usize,
    send_us: Vec<u32>,
}

/// One first encode's sample for `host_busy` (`Attempt::measures_encoder`).
struct EncodeSample {
    /// When the attempt saw it.
    at: i64,
    /// Its capture to encoded, less its capture's wait at the closed admission gate.
    time: i64,
    /// When it came out of the encoder, on the host clock.
    encoded_us: i64,
    /// Whether a capture came while it ran, and so waited behind it.
    waited: bool,
}

impl EncodeSample {
    /// What it says of the encoder's load: its time when a capture waited behind it, and none otherwise. A long
    /// encode that no capture waited behind, such as a full-screen change on a quiet page, held up nothing.
    fn load(&self) -> i64 {
        if self.waited {
            self.time
        } else {
            0
        }
    }
}

/// Why the host requests a key frame; HostStats counts each (§13.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeySource {
    /// StartCapture when the attempt validates (§6.2).
    Start,
    /// Unpausing after a consent pause (§6.4).
    Unpause,
    /// An honored RECOVER (§7.6).
    Recover(RecoverReason),
    /// An admission rule-2 refusal (§7.4).
    Drop,
    /// A frame above the size caps was refused (§7.4).
    Oversize,
}

/// What the send thread does next (single-packet path, kept for simulator/unit tests).
#[derive(Debug)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum VideoStep {
    Packet(Outgoing),
    /// Nothing may go out before this time.
    Wait(i64),
    /// Nothing to send until a wake.
    Idle,
}

/// One VIDEO or VIDEO_RETX shard popped under the engine lock for off-lock sealing and sending.
pub(crate) struct PendingShard {
    pub pn: u64,
    pub packet_type: u8,
    pub shard_header: ShardHeader,
    pub source: Arc<Vec<u8>>,
    pub offset: usize,
    pub len: usize,
}

/// Shared metadata for a burst of `PendingShard` descriptors popped from one attempt.
pub(crate) struct VideoBatch {
    pub key: Arc<PacketKey>,
    pub viewer_conn_id: u32,
    pub destination: SocketAddr,
    pub local: Option<IpAddr>,
}

/// What the send thread does next for a batch pop.
pub(crate) enum VideoBatchStep {
    /// One or more shards were pushed to `out`; seal and send them off-lock.
    Batch(VideoBatch),
    /// Nothing may go out before this time.
    Wait(i64),
    /// Nothing to send until a wake.
    Idle,
}

/// When a datagram reached this host, as two rules count it. A simulator has one time for both.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Arrival {
    /// §11.2: the arrival time of PONG's t2 and HOST_ACK's host_recv_us.
    pub at: i64,
    /// §6.4: when the datagram counts as heard for consent. Never credited later than it arrived.
    pub heard: i64,
}

/// The path an attempt validated on: its datagram size, the host address it sends from (version 2) and the viewer's
/// address. A new viewer endpoint has a new port, so the port is not part of it.
#[derive(Clone, Copy, PartialEq, Eq)]
struct LearnedPath {
    datagram_size: usize,
    local: Option<IpAddr>,
    viewer: IpAddr,
}

/// What a validated attempt of a `quality` session learned of its path when it ended (§7.3, §7.7): the next
/// attempt that validates on the same path within LEARNED_KEPT of that end starts from it.
#[derive(Clone)]
pub(crate) struct Learned {
    path: LearnedPath,
    ended_at: i64,
    pace: PaceLearned,
    bitrate: BitrateLearned,
}

pub(crate) struct AttemptSetup {
    pub serial: u64,
    pub offer_id: u32,
    pub host_conn_id: u32,
    pub viewer_conn_id: u32,
    pub keys: EndpointKeys,
    pub datagram_size: usize,
    pub input_accepted: bool,
    pub now: i64,
    /// Version 2 only.
    pub listed: Option<Listed>,
    /// The session's transport bounds: step 1's, or a `quality` session's.
    pub limits: Limits,
    /// What the session's last validated attempt learned of its path; None outside a `quality` session.
    pub learned: Option<Learned>,
    /// The size reduction the `quality` policy gave and the owner has not applied yet.
    pub reduction: Option<Reduction>,
    /// The codec the answer named.
    pub codec: VideoCodec,
    /// Direct v2: whether the session settled `ecn` (RFC 9331 L4S).
    pub ecn_enabled: bool,
    /// Direct v2: negotiated compact PING/PONG (~64 B with strict `PONG_len <= PING_len`).
    pub compact_ping: bool,
    /// Direct v2: negotiated adaptive zero/low FEC on 0%-loss NACK paths.
    pub adaptive_fec: bool,
    /// Direct v2: negotiated unpadded single/last data shard.
    pub unpadded_shards: bool,
    /// Direct v2: accept viewer-to-host MIC_AUDIO (0x31) datagrams.
    pub takes_mic: bool,
    pub is_tailscale: bool,
}

pub(crate) struct Attempt {
    pub serial: u64,
    pub offer_id: u32,
    host_conn_id: u32,
    viewer_conn_id: u32,
    keys: EndpointKeys,
    pn: PnCounter,
    /// The validated source's packets on the attempt's own listener, and every packet before validation.
    replay: ReplayWindow,
    /// After validation, the packets of every other source and listener (§6.3): a copy from elsewhere is
    /// recorded here, never in `replay`.
    foreign_replay: ReplayWindow,
    pub datagram_size: usize,
    negotiated_datagram_size: usize,
    pub shard_size: usize,
    is_tailscale: bool,
    blackhole_since: Option<i64>,
    blackhole_full_shards: u64,
    blackhole_control_heard: bool,
    /// The codec the answer named: StartCapture runs the encoder in it, and every frame's prefix names it.
    pub codec: VideoCodec,
    started_at: i64,
    pub phase: Phase,
    pub any_hello: bool,
    /// The reason a received CLOSE carried (§5.15), so an orderly viewer stop is not a failure.
    pub peer_close_reason: Option<Reason>,
    tokens: Vec<Option<Token>>,
    next_token: usize,
    challenges_sent: u32,
    recent_challenges: Vec<(Option<IpAddr>, SocketAddr, i64)>,
    revalidations: RateWindow,
    last_revalidation: i64,
    pub validated: Option<SocketAddr>,
    /// Version 2: where the attempt may be reached. None for version 1.
    listed: Option<Listed>,
    /// Version 2: the listener address the validating CHALLENGE_ACK arrived on, the attempt's local address.
    /// Everything for the validated source leaves from it.
    pub local: Option<IpAddr>,
    /// When the newest authenticated packet from the validated address arrived (§6.4, §11.2): consent is
    /// counted from arrivals, so a packet this host read late neither loses nor gains time.
    consent_at: i64,
    pub paused: bool,
    dm_presenting: bool,
    feedback_presenting: bool,
    pub webrtc_paused: bool,
    pub capture_started: bool,
    /// The encoder handed the attempt a frame of its codec, admitted or not.
    has_encoded: bool,
    /// A capture at or before this host time was taken before the attempt started its encoder, or the attempt has
    /// encoded it already, so encoding it again is a re-encode (§8.3, §11.4). i64::MAX until StartCapture.
    encoded_through_us: i64,
    pub presenting_since: Option<i64>,
    next_frame_id: u32,
    queue: VecDeque<QueuedFrame>,
    unsent_bytes: usize,
    awaiting_key: bool,
    key_requested: bool,
    recovery_pending: bool,
    /// True when `HostAction::InvalidateAfter` was emitted and we can recover with a non-key
    /// `frame.recovery == true` P-frame instead of forcing an IDR.
    rpi_pending: bool,
    /// True when a true IDR keyframe is mandatory (start, unpause, oversize, decode error, or
    /// escalated RECOVER after RPI failed).
    require_idr: bool,
    /// Consecutive non-recovery P-frames dropped while `awaiting_key && rpi_pending && !key_requested`;
    /// escalates to `RequestKeyframe` after 2 misses so non-RPI encoders cannot stall.
    rpi_drop_misses: u8,
    /// Original trigger for the pending RPI attempt so escalation preserves the exact `KeySource`.
    rpi_source: Option<KeySource>,
    last_key_id: u32,
    /// Frame id of the newest admitted non-key `FLAG_RECOVERY` P-frame, used to ignore late or
    /// crossed `RECOVER(FrameLost | FrameGap)` naming an older lost frame without aborting it.
    last_recovery_id: u32,
    discarded_run: u32,
    pub last_sent_frame_id: u32,
    key_history: VecDeque<(u32, bool)>,
    /// Recently admitted `(frame_id, capture_us)` pairs for Reference Picture Invalidation (RPI).
    frame_captures: VecDeque<(u32, i64)>,
    /// Recent host admission timestamps (`now`) for median frame-cadence estimation (up to 16).
    admit_times: VecDeque<i64>,
    /// Last host time `HostAction::InvalidateAfter` was emitted (per-RTT throttle).
    last_invalidate_at: Option<i64>,
    /// Highest `last_complete_frame_id` confirmed complete by the viewer via FEEDBACK.
    last_acked_frame_id: u32,
    /// Highest `last_complete_frame_id` for which `InvalidateAfter` was emitted.
    last_invalidated_acked_id: u32,
    ended: VecDeque<(u32, i64)>,
    /// The frames of more than one burst sent within SENT_KEPT_FOR and two round trips, oldest first, and how many
    /// send times they hold (at most SENT_SHARDS_KEPT).
    sent_shards: VecDeque<SentShards>,
    sent_shards_held: usize,
    /// The frames whose sending completed within NACK_RETAIN, oldest first, within NACK_RETAIN_FRAMES and
    /// NACK_RETAIN_BYTES (§6.5), and the shards NACKs asked for, (frame id, index) in the order asked (§7.6).
    retained: VecDeque<Retained>,
    retained_bytes: usize,
    retx: VecDeque<(u32, u16)>,
    /// The viewer's newest smoothed round trip from FEEDBACK, 0 before one.
    srtt_us: u32,
    pacer: Pacer,
    bitrate: Bitrate,
    loss: LossLevel,
    recover_keys: RateWindow,
    /// A rate-limited RECOVER's key frame: when it may be requested and the RECOVER's reason.
    deferred_recover: Option<(i64, RecoverReason)>,
    pub lane: LaneReceiver,
    /// Version 2: the highest epoch of a grant this attempt sent, 0 when it sent none. Its lease ends with
    /// the attempt.
    pub granted_epoch: u64,
    received: SecondCounter,
    replied: SecondCounter,
    pongs: RateWindow,
    ack_pending: bool,
    ack_recv_us: i64,
    ack_backpressure: bool,
    last_ack_at: i64,
    failing_since: Option<i64>,
    /// The newest frame a delay sample came from, 0 for none (§7.7).
    last_owd_frame: u32,
    /// Which of the 64 frames before `last_owd_frame` gave a delay sample: bit i is frame last_owd_frame − 1 − i.
    owd_frames_before: u64,
    last_sample_frame: u32,
    last_loss_events: u32,
    /// When a FEEDBACK last reported a new loss event (§7.6) or a shard lost before FEC (§7.2), None before any.
    last_loss_at: Option<i64>,
    /// The packet number of the newest FEEDBACK applied; an older one arriving later is ignored (§5.11).
    last_feedback_pn: Option<u64>,
    last_recovered: u32,
    constrained_since: Option<i64>,
    constrained_total: i64,
    /// The session's transport bounds (`quality::Limits`), applied to the bitrate and the pacer.
    limits: Limits,
    /// FEEDBACK evaluations of the bitrate so far; a new attempt's first target stands until the first.
    pub feedback_evaluations: u64,
    /// The layout generation of the newest admitted frame: a key frame of another one starts a new picture, a
    /// new size or a new source (`HostController::begin_layout`).
    last_layout: Option<u16>,
    /// The encoded size of the newest admitted frame: only a key frame of another size is a size change's.
    last_size: Option<(u32, u32)>,
    /// When the constrained quantiser cap was armed for a size change's key frame.
    switch_armed_at: Option<i64>,
    /// The samples of the first encodes of the last QUALITY_HOST_BUSY_WINDOW that measure the encoder
    /// (`measures_encoder`).
    encode_times: VecDeque<EncodeSample>,
    /// The size of the newest encode the attempt saw: the attempt's first encode, and the first of another size,
    /// open an encoder session.
    encoder_size: Option<(u32, u32)>,
    /// When the encoder session of the newest encode had opened, on the host clock: the encode that opened it.
    session_opened_us: i64,
    /// The spans the admission gate was closed (§7.4), on the host clock: (closed at, opened at), the newest
    /// still open when it has no end. A capture that waited at the closed gate waited for the pace, and that wait
    /// is left out of its encode time (`gate_closed_between`). Spans that ended a QUALITY_HOST_BUSY_WINDOW ago go.
    gate_closed: VecDeque<(i64, Option<i64>)>,
    /// The newest RECOVER for a decode backlog.
    decode_backlog_at: Option<i64>,
    /// What the last attempt learned of its path, taken up at validation on the same path.
    resume: Option<Learned>,
    /// The policy's size reduction that the owner has not applied yet, as the policy last said.
    reduction: Option<Reduction>,
    /// From validation while a reduction is pending: no key frame of the size it replaces is admitted.
    start_hold: Option<Reduction>,
    /// The failure the viewer's DM_STATE told while its CLOSE was still on the way, and when the wait for that
    /// CLOSE ends (§7.3). The attempt sends nothing meanwhile.
    viewer_failed: Option<(Reason, i64)>,
    /// Direct v2 ECN (RFC 9331 L4S) state.
    ecn_enabled: bool,
    /// Direct v2 negotiated transport optimizations (default false for backward compatibility).
    compact_ping: bool,
    adaptive_fec: bool,
    unpadded_shards: bool,
    takes_mic: bool,
    ecn_active: bool,
    ecn_blackholed: bool,
    ecn_last_ect1: u16,
    ecn_last_ce: u16,
    ecn_last_shards_received: u32,
    ecn_bleach_shards: u64,
    random: SystemRandom,
    loads_scratch: Vec<i64>,
    times_scratch: Vec<i64>,
}

impl Attempt {
    pub fn new(setup: AttemptSetup) -> Self {
        let now = setup.now;
        let limits = setup.limits;
        let mut attempt = Self {
            serial: setup.serial,
            offer_id: setup.offer_id,
            host_conn_id: setup.host_conn_id,
            viewer_conn_id: setup.viewer_conn_id,
            keys: setup.keys,
            pn: PnCounter::default(),
            replay: ReplayWindow::default(),
            foreign_replay: ReplayWindow::default(),
            datagram_size: setup.datagram_size,
            negotiated_datagram_size: setup.datagram_size,
            shard_size: setup.datagram_size - OVERHEAD - SHARD_HEADER_LEN,
            is_tailscale: setup.is_tailscale,
            blackhole_since: None,
            blackhole_full_shards: 0,
            blackhole_control_heard: false,
            codec: setup.codec,
            started_at: now,
            phase: Phase::AwaitingHello,
            any_hello: false,
            peer_close_reason: None,
            // A viewer probes every listed address at once, so a version 2 attempt keeps the tokens of §6.2
            // for each of them: the CHALLENGE to the address the viewer chooses is never pushed out by the
            // CHALLENGEs to the others. It is more than the CHALLENGEs an attempt sends before validation.
            tokens: vec![
                None;
                if setup.listed.is_some() {
                    TOKENS_KEPT * crate::v2::DM_PATHS_MAX_ENTRIES
                } else {
                    TOKENS_KEPT
                }
            ],
            next_token: 0,
            challenges_sent: 0,
            recent_challenges: Vec::new(),
            revalidations: RateWindow::default(),
            last_revalidation: i64::MIN / 2,
            validated: None,
            listed: setup.listed,
            local: None,
            consent_at: now,
            paused: false,
            dm_presenting: false,
            feedback_presenting: false,
            webrtc_paused: false,
            capture_started: false,
            has_encoded: false,
            encoded_through_us: i64::MAX,
            presenting_since: None,
            next_frame_id: 1,
            queue: VecDeque::new(),
            unsent_bytes: 0,
            awaiting_key: true,
            key_requested: false,
            recovery_pending: false,
            rpi_pending: false,
            require_idr: true,
            rpi_drop_misses: 0,
            rpi_source: None,
            last_key_id: 0,
            last_recovery_id: 0,
            discarded_run: 0,
            last_sent_frame_id: 0,
            key_history: VecDeque::new(),
            frame_captures: VecDeque::new(),
            admit_times: VecDeque::new(),
            last_invalidate_at: None,
            last_acked_frame_id: 0,
            last_invalidated_acked_id: 0,
            ended: VecDeque::new(),
            sent_shards: VecDeque::new(),
            sent_shards_held: 0,
            retained: VecDeque::new(),
            retained_bytes: 0,
            retx: VecDeque::new(),
            srtt_us: 0,
            pacer: Pacer::new(now, setup.datagram_size),
            bitrate: Bitrate::new(setup.datagram_size, setup.codec),
            loss: LossLevel::default(),
            recover_keys: RateWindow::default(),
            deferred_recover: None,
            lane: LaneReceiver::new(setup.input_accepted),
            granted_epoch: 0,
            received: SecondCounter::default(),
            replied: SecondCounter::default(),
            pongs: RateWindow::default(),
            ack_pending: false,
            ack_recv_us: 0,
            ack_backpressure: false,
            last_ack_at: i64::MIN / 2,
            failing_since: None,
            last_owd_frame: 0,
            owd_frames_before: 0,
            last_sample_frame: 0,
            last_loss_events: 0,
            last_loss_at: None,
            last_feedback_pn: None,
            last_recovered: 0,
            constrained_since: None,
            constrained_total: 0,
            limits,
            feedback_evaluations: 0,
            last_layout: None,
            last_size: None,
            switch_armed_at: None,
            encode_times: VecDeque::new(),
            encoder_size: None,
            session_opened_us: i64::MIN,
            // Not validated: the gate is closed from the start.
            gate_closed: VecDeque::from([(now, None)]),
            decode_backlog_at: None,
            resume: setup.learned,
            reduction: setup.reduction,
            start_hold: None,
            viewer_failed: None,
            ecn_enabled: setup.ecn_enabled,
            compact_ping: setup.compact_ping,
            adaptive_fec: setup.adaptive_fec,
            unpadded_shards: setup.unpadded_shards,
            takes_mic: setup.takes_mic,
            ecn_active: false,
            ecn_blackholed: false,
            ecn_last_ect1: 0,
            ecn_last_ce: 0,
            ecn_last_shards_received: 0,
            ecn_bleach_shards: 0,
            random: SystemRandom::new(),
            loads_scratch: Vec::new(),
            times_scratch: Vec::new(),
        };
        attempt.apply_limits(now);
        attempt
    }

    /// The bounds to the bitrate and the pacer; the start target and startup pace too while no FEEDBACK was evaluated.
    fn apply_limits(&mut self, now: i64) {
        self.bitrate.set_limits(&self.limits);
        self.bitrate.set_non_key_ratio(self.non_key_ratio(now));
        self.pacer.pace_min = self.limits.pace_min;
        self.pacer.pace_bps = self.pacer.pace_bps.max(self.limits.pace_min);
        if self.feedback_evaluations == 0 {
            self.bitrate.start_at(self.limits.start_bps);
            self.seed_startup_pace(now);
        }
    }

    /// Seeds the initial pacer rate from active policy caps (relayed/metered/constrained/user cap)
    /// or non-LAN Direct v2 paths (Tailscale/WAN) instead of blindly blasting at 300 Mbps.
    fn seed_startup_pace(&mut self, now: i64) {
        if self.limits.ceiling_cap.is_some() || self.limits.start_bps < BITRATE_START {
            let policy_bps = self
                .limits
                .ceiling_cap
                .map_or(self.limits.start_bps, |cap| cap.min(self.limits.start_bps));
            let seed = u64::from(policy_bps)
                .saturating_mul(3)
                .clamp(self.limits.pace_min, PACE_START);
            self.pacer.seed_pace(now, seed);
        } else if self
            .local
            .is_some_and(|ip| !crate::addr::is_local_network(ip))
            && self.limits.ceiling_raise.is_none()
            && self.limits.pace_min < PACE_MIN
        {
            // Tailscale / public WAN quality session without an explicit raised ceiling:
            // seed below 300 Mbps to prevent initial IDR queue overflow on cellular/WAN links.
            self.pacer.seed_pace(now, 60_000_000);
        }
    }

    /// The policy's bounds at one of its evaluations, and whether a size change was given or applied: its key
    /// frame then goes under the constrained quantiser cap (`QUALITY_SWITCH_WAIT`).
    pub fn set_limits(&mut self, ctx: &mut Ctx<'_>, now: i64, limits: Limits, is_switch: bool) {
        if limits != self.limits {
            self.limits = limits;
            self.apply_limits(now);
        }
        if is_switch && limits.switch_key_fec > 0.0 {
            self.bitrate.switch_qp_override = true;
            self.switch_armed_at = Some(now);
        }
        if self
            .switch_armed_at
            .is_some_and(|at| now - at >= QUALITY_SWITCH_WAIT)
        {
            self.release_switch();
        }
        self.emit_bitrate(ctx, now);
    }

    /// The policy's pending size reduction, at each of its evaluations.
    pub fn set_reduction(&mut self, reduction: Option<Reduction>) {
        self.reduction = reduction;
    }

    /// Whether `frame` is the start key frame at the size a pending reduction replaces, which the attempt does not
    /// send: the owner's next encoder session starts at the new size with a key frame. A key frame of another size
    /// ends the hold, and so does the end of the reduction's wait.
    fn is_held_back(&mut self, now: i64, frame: &AdmitFrame) -> bool {
        let Some(hold) = self.start_hold.filter(|hold| now < hold.until) else {
            self.start_hold = None;
            return false;
        };
        if !frame.key {
            return false;
        }
        if (frame.width, frame.height) != hold.from {
            self.start_hold = None;
            return false;
        }
        true
    }

    fn release_switch(&mut self) {
        self.bitrate.switch_qp_override = false;
        self.switch_armed_at = None;
    }

    /// SetBitrate when one is due, from validation on: the first goes out with StartCapture.
    fn emit_bitrate(&mut self, ctx: &mut Ctx<'_>, now: i64) {
        if !self.capture_started {
            return;
        }
        if let Some((bps, max_qp)) = self.bitrate.emission(now, self.pacer.constrained_until) {
            ctx.action(HostAction::SetBitrate { bps, max_qp });
        }
    }

    /// Observed median host frame admission spacing, clamped to physical capture bounds.
    fn cadence_interval_us(&self) -> i64 {
        crate::stats::cadence_interval_us(
            &self.admit_times,
            DEFAULT_FRAME_INTERVAL,
            MIN_CADENCE_INTERVAL,
            SECOND,
        )
    }

    /// Whether the negotiated adaptive-FEC mode sees a clean, lossless path whose 1-round NACK
    /// repair fits inside both `ADAPTIVE_FEC_MAX_SRTT_US` and the receiver's frame-retention horizon.
    fn is_clean_nack_path(&self, now: i64) -> bool {
        self.adaptive_fec
            && self.feedback_evaluations > 0
            && self.loss.p_level(now) <= 0.0
            && self
                .last_loss_at
                .is_none_or(|at| now - at >= ADAPTIVE_FEC_CLEAN_HOLD)
            && adaptive_zero_fec_fits_nack_horizon(
                i64::from(self.srtt_us),
                self.bitrate.jitter_us(),
                self.cadence_interval_us(),
            )
    }

    /// The non-key FEC ratio r: §7.2's table, never below the session's floor (0.0 when negotiated
    /// adaptive FEC is active on a clean NACK path so the encoder reclaims the saved bandwidth).
    fn non_key_ratio(&self, now: i64) -> f64 {
        if self.is_clean_nack_path(now) {
            return 0.0;
        }
        frame_ratio(self.loss.p_level(now), false, 1).max(self.limits.fec_floor)
    }

    /// Whether this attempt speaks Direct version 2 (standalone, no WebRTC peer).
    fn is_v2(&self) -> bool {
        self.listed.is_some()
    }

    /// RTT-scaled consent pause for Direct v2 cellular resilience (250 ms..600 ms); v1 keeps 250 ms.
    fn consent_pause(&self) -> i64 {
        if self.is_v2() {
            (3 * i64::from(self.srtt_us)).clamp(HOST_CONSENT_PAUSE, HOST_CONSENT_PAUSE_MAX)
        } else {
            HOST_CONSENT_PAUSE
        }
    }

    /// RTT-scaled consent fail for Direct v2 cellular resilience (750 ms..3 s); v1 keeps 750 ms.
    fn consent_fail(&self) -> i64 {
        if self.is_v2() {
            (15 * i64::from(self.srtt_us)).clamp(HOST_CONSENT_FAIL, HOST_CONSENT_FAIL_MAX)
        } else {
            HOST_CONSENT_FAIL
        }
    }

    /// RTT-scaled feedback silence fail for Direct v2 (1 s..3 s); v1 keeps 1 s.
    fn feedback_silence_fail(&self) -> i64 {
        if self.is_v2() {
            (15 * i64::from(self.srtt_us)).clamp(FEEDBACK_SILENCE_FAIL, HOST_CONSENT_FAIL_MAX)
        } else {
            FEEDBACK_SILENCE_FAIL
        }
    }

    /// RTT-scaled NACK retention window (500 ms..1 s, still bounded by frame and byte caps).
    fn nack_retain(&self) -> i64 {
        (4 * i64::from(self.srtt_us)).clamp(NACK_RETAIN, NACK_RETAIN_MAX)
    }

    /// Payload length for shard `index` of a `k`-data-shard frame: unpadded on the last data shard
    /// when `unpadded_shards` is negotiated, full `shard_size` otherwise.
    fn shard_payload_len(&self, frame_bytes: u32, k: usize, index: usize) -> usize {
        if self.unpadded_shards && index + 1 == k {
            (frame_bytes as usize)
                .saturating_sub((k - 1) * self.shard_size)
                .clamp(1, self.shard_size)
        } else {
            self.shard_size
        }
    }

    /// What the pace carries in the bitrate target's terms, the carry cap (§7.7).
    fn carry_bps(&self) -> f64 {
        self.bitrate.carry_bps(self.pacer.pace_bps)
    }

    /// Keeps the samples of the last QUALITY_HOST_BUSY_WINDOW, at every admission, so a session
    /// whose policy never reads them holds no more.
    fn prune_encode_times(&mut self, now: i64) {
        while self
            .encode_times
            .front()
            .is_some_and(|sample| now - sample.at > QUALITY_HOST_BUSY_WINDOW)
        {
            self.encode_times.pop_front();
        }
        while self
            .gate_closed
            .front()
            .is_some_and(|(_, opened)| opened.is_some_and(|at| now - at > QUALITY_HOST_BUSY_WINDOW))
        {
            self.gate_closed.pop_front();
        }
    }

    /// The gate's state after a step at `now` (the engine asks after every one): a gate that closed starts a span,
    /// and one that opened ends it.
    pub fn note_gate(&mut self, now: i64) {
        let is_closed = self
            .gate_closed
            .back()
            .is_some_and(|(_, opened)| opened.is_none());
        match (self.is_ready(), is_closed) {
            (true, true) => {
                if let Some((_, opened)) = self.gate_closed.back_mut() {
                    *opened = Some(now);
                }
            }
            (false, false) => self.gate_closed.push_back((now, None)),
            _ => {}
        }
    }

    /// How long the gate was closed between `from` and `to`.
    fn gate_closed_between(&self, from: i64, to: i64) -> i64 {
        self.gate_closed
            .iter()
            .map(|(closed, opened)| (opened.unwrap_or(to).min(to) - (*closed).max(from)).max(0))
            .sum()
    }

    /// A first encode's capture, taken at `capture_us` before the newest sample's encode was out, came while that
    /// encode ran and waited behind it, since the encoder takes one capture at a time: that sample is load. It is
    /// seen as the next first encode comes out, which for an encoder slower than the captures is one encode later.
    fn note_waiting(&mut self, capture_us: i64) {
        if let Some(newest) = self.encode_times.back_mut() {
            newest.waited |= capture_us < newest.encoded_us;
        }
    }

    /// Whether `frame`'s capture to encoded measures the encoder, for `host_busy`, at every encode the attempt
    /// sees. The encode that opens an encoder session (the attempt's first, and the first of a new size) takes the
    /// opening's time, and a capture taken before it was out waited for the opening: neither says how fast the
    /// encoder is, and a window of a few captures would read either as an encoder too slow for the rate.
    fn measures_encoder(&mut self, frame: &AdmitFrame) -> bool {
        let size = (frame.width, frame.height);
        if self.encoder_size != Some(size) {
            self.encoder_size = Some(size);
            self.session_opened_us = frame.encoded_us;
        }
        frame.capture_us >= self.session_opened_us
    }

    /// The quality policy's signals of this attempt.
    pub fn quality_live(&mut self, now: i64) -> Live {
        self.prune_encode_times(now);
        self.loads_scratch.clear();
        self.loads_scratch
            .extend(self.encode_times.iter().map(EncodeSample::load));
        self.times_scratch.clear();
        self.times_scratch
            .extend(self.encode_times.iter().map(|sample| sample.time));
        let typical = if self.times_scratch.len() >= QUALITY_HOST_BUSY_MIN_ENCODES {
            crate::stats::percentile(&mut self.times_scratch, 0.5).unwrap_or(0)
        } else {
            0
        };
        let capture_to_encoded_p90_us =
            crate::stats::percentile(&mut self.loads_scratch, 0.9).unwrap_or(0);
        let fec_ratio = self.non_key_ratio(now);
        Live {
            target_bps: self.bitrate.target_bps(),
            limited: self.bitrate.is_limited(now),
            carry_cap_bps: self.carry_bps() as u64,
            constrained: self
                .bitrate
                .is_constrained(now, self.pacer.constrained_until),
            p_level: self.loss.p_level(now),
            fec_ratio,
            jitter_us: self.bitrate.jitter_us(),
            capture_to_encoded_p90_us,
            encode_p50_us: typical,
            encoder_opened_us: self.encoder_size.map(|_| self.session_opened_us),
            decode_backlog_at_us: self.decode_backlog_at,
            max_qp: self.max_qp(now),
            ceiling_bps: self.bitrate.ceiling_bps(),
            path_ceiling_bps: self.bitrate.path_ceiling_bps(),
        }
    }

    /// FrameSink::ready (§7.4): validated, not paused, and room in the unsent queue.
    /// Below `LOW_PACE_ADMIT_BPS` (12 Mbps), close pre-encode admission as soon as one frame is
    /// queued/pacing so congested links do not encode ahead into `HOST_UNSENT_FRAMES` and trigger
    /// `KeySource::Drop` full-IDR cascades.
    pub fn is_ready(&self) -> bool {
        let max_queued = if self.pacer.pace_bps < LOW_PACE_ADMIT_BPS {
            0
        } else {
            1
        };
        self.validated.is_some() && !self.paused && self.queue.len() <= max_queued
    }

    pub fn p_level(&self, now: i64) -> f64 {
        self.loss.p_level(now)
    }

    pub fn is_send_failing(&self) -> bool {
        self.failing_since.is_some()
    }

    pub fn pace_bps(&self) -> u64 {
        self.pacer.pace_bps
    }

    pub fn bitrate_bps(&self) -> u32 {
        self.bitrate.target_bps()
    }

    pub fn max_qp(&self, now: i64) -> u8 {
        self.bitrate.max_qp(now, self.pacer.constrained_until)
    }

    /// Milliseconds spent constrained up to `now`.
    pub fn constrained_ms(&self, now: i64) -> u64 {
        let open = self
            .constrained_since
            .map_or(0, |since| (now - since).max(0));
        ((self.constrained_total + open) / MS) as u64
    }

    fn seal(&mut self, packet_type: u8, body: &[u8], body_len: usize) -> Result<Vec<u8>, Reason> {
        let pn = self.pn.next().ok_or(Reason::InternalError)?;
        let header = Header {
            packet_type,
            conn_id: self.viewer_conn_id,
            pn,
        };
        let mut out = Vec::with_capacity(HEADER_LEN + body_len + TAG_LEN);
        seal_packet(&self.keys.send, header, body, body_len, &mut out);
        Ok(out)
    }

    /// Queues a datagram for the validated source, from the attempt's local address.
    fn push(&self, ctx: &mut Ctx<'_>, destination: SocketAddr, bytes: Vec<u8>, not_before: i64) {
        self.push_from(ctx, self.local, destination, bytes, not_before);
    }

    fn push_from(
        &self,
        ctx: &mut Ctx<'_>,
        local: Option<IpAddr>,
        destination: SocketAddr,
        bytes: Vec<u8>,
        not_before: i64,
    ) {
        ctx.out.datagrams.push(Outgoing {
            serial: self.serial,
            local,
            destination,
            bytes,
            not_before,
        });
    }

    /// Whether a version 2 attempt's frames can be built yet: its datagram size is its local address's, known
    /// from validation on. A version 1 attempt's is fixed by its answer.
    pub fn is_sized(&self) -> bool {
        self.listed.is_none() || self.local.is_some()
    }

    /// The size of a full-size packet on the listener `local` (§3.8, per address in version 2).
    fn size_on(&self, local: Option<IpAddr>) -> usize {
        match (&self.listed, local) {
            (Some(listed), Some(local)) => datagram_size_on(local, listed.cap) as usize,
            _ => self.datagram_size,
        }
    }

    fn negotiated_size_on(&self, local: Option<IpAddr>) -> usize {
        match (&self.listed, local) {
            (Some(listed), Some(local)) => datagram_size_on(local, listed.cap) as usize,
            _ => self.negotiated_datagram_size,
        }
    }

    fn mtu_blackhole_wait(&self) -> i64 {
        (2 * i64::from(self.srtt_us) + 150 * MS)
            .clamp(MTU_BLACKHOLE_MIN_WAIT, MTU_BLACKHOLE_MAX_WAIT)
    }

    fn step_down_mtu(&mut self, ctx: &mut Ctx<'_>, now: i64, next: usize) {
        if next >= self.datagram_size {
            return;
        }
        self.datagram_size = next;
        self.shard_size = next - OVERHEAD - SHARD_HEADER_LEN;
        self.pacer.set_datagram_size(next);
        self.bitrate.set_datagram_size(next);
        self.failing_since = None;
        self.blackhole_since = None;
        self.blackhole_full_shards = 0;
        self.blackhole_control_heard = false;
        ctx.stats.mtu_step_downs += 1;
        if self
            .queue
            .front()
            .is_some_and(|frame| frame.started_at.is_some())
        {
            self.end_front(ctx, now);
        }
        self.discard_unsent_after(0);
        self.drop_retained();
        self.ended.clear();
        self.awaiting_key = true;
        self.rpi_pending = false;
        self.require_idr = true;
        self.rpi_drop_misses = 0;
        if !self.key_requested {
            self.request_keyframe(ctx, KeySource::Drop);
        }
        self.emit_bitrate(ctx, now);
        ctx.out.wake_sender = true;
    }

    fn maybe_step_down_on_too_large(&mut self, ctx: &mut Ctx<'_>, now: i64, bytes: usize) -> bool {
        if bytes <= usize::from(DATAGRAM_TAILSCALE_MIN) {
            return false;
        }
        if bytes > self.datagram_size {
            return true;
        }
        let Some(next) = next_datagram_rung(self.datagram_size) else {
            return false;
        };
        self.step_down_mtu(ctx, now, next);
        true
    }

    fn maybe_step_down_on_blackhole(&mut self, ctx: &mut Ctx<'_>, now: i64) {
        if !self.is_tailscale || self.validated.is_none() || self.paused {
            return;
        }
        let Some(since) = self.blackhole_since else {
            return;
        };
        if !self.blackhole_control_heard
            || now - self.consent_at >= self.consent_pause()
            || self.blackhole_full_shards < MTU_BLACKHOLE_MIN_SHARDS
            || now - since < self.mtu_blackhole_wait()
        {
            return;
        }
        let Some(next) = next_datagram_rung(self.datagram_size) else {
            return;
        };
        self.step_down_mtu(ctx, now, next);
    }

    /// Version 2: the attempt takes the datagram size of the address it validated on, once, before any frame
    /// is admitted or any full-size packet is sent.
    fn settle_on(&mut self, now: i64, local: IpAddr) {
        let size = self.size_on(Some(local));
        self.local = Some(local);
        self.is_tailscale = crate::addr::is_tailnet(local);
        self.datagram_size = size;
        self.negotiated_datagram_size = size;
        self.shard_size = size - OVERHEAD - SHARD_HEADER_LEN;
        self.pacer = Pacer::new(now, size);
        self.bitrate = Bitrate::new(size, self.codec);
        self.apply_limits(now);
    }

    /// Version 2: the host sent a newer list. The attempt is from now on reachable on that list's addresses
    /// only. False when its own local address is no longer among them: the attempt must stop.
    pub fn relist(&mut self, addresses: &[IpAddr]) -> bool {
        let Some(listed) = self.listed.as_mut() else {
            return true;
        };
        listed.addresses = addresses.to_vec();
        self.local.is_none_or(|local| addresses.contains(&local))
    }

    /// Version 2: the addresses the attempt may be reached on.
    pub fn listed(&self) -> Option<&[IpAddr]> {
        self.listed.as_ref().map(|listed| &listed.addresses[..])
    }

    // ---- receive -------------------------------------------------------------------------------------------------

    /// §5.4 and the host source rule. Err ends the attempt with that reason. `arrival.at` (§11.2) is the PONG's t2
    /// and HOST_ACK's host_recv_us; `arrival.heard` is when the datagram counts for consent (§6.4).
    ///
    /// `local` is the listener the datagram arrived on: None for a version 1 attempt, which has one. A version 2
    /// attempt takes a datagram only from a listener on an address of the newest list the host sent, so it
    /// never answers on any other address, whatever socket handed the datagram over.
    pub fn on_datagram(
        &mut self,
        ctx: &mut Ctx<'_>,
        now: i64,
        arrival: Arrival,
        local: Option<IpAddr>,
        source: SocketAddr,
        bytes: &mut [u8],
    ) -> Result<(), Reason> {
        let length = bytes.len();
        let heard = arrival.heard.min(now);
        let local = match &self.listed {
            None => None,
            Some(listed) => {
                let Some(local) = local.filter(|local| listed.addresses.contains(local)) else {
                    ctx.stats.packets_rejected += 1;
                    return Ok(());
                };
                Some(local)
            }
        };
        // After validation a packet from any other source, or on another listener, is foreign: it must be new to
        // both windows and is recorded in the foreign one alone, so a copy sent from elsewhere first never makes
        // the validated source's genuine packet a replay (§6.3). The validated source is held to its own window. A
        // foreign CHALLENGE_ACK is recorded only once its token proved it the answer to this source's CHALLENGE
        // (below): a copy sent first from a third address matches nothing there, and must not stop the move.
        let is_foreign = self
            .validated
            .is_some_and(|validated| validated != source || local != self.local);
        let (replay, foreign_replay) = (&self.replay, &self.foreign_replay);
        let options = WireOptions {
            takes_audio: false,
            takes_mic: self.takes_mic && self.validated.is_some(),
            compact_ping: self.compact_ping,
            unpadded_video: false,
            allow_stepped_mtu: self.validated.is_some(),
        };
        let Some((header, body)) = open_packet_checked_with(
            bytes,
            Direction::ViewerToHost,
            self.host_conn_id,
            self.negotiated_size_on(local),
            &self.keys.receive,
            options,
            |pn| replay.check(pn) && (!is_foreign || foreign_replay.check(pn)),
        ) else {
            ctx.stats.packets_rejected += 1;
            return Ok(());
        };
        if !is_foreign {
            self.replay.update(header.pn);
        } else if header.packet_type != CHALLENGE_ACK {
            self.foreign_replay.update(header.pn);
        }
        match self.validated {
            None => match header.packet_type {
                HELLO => self.on_hello(ctx, now, local, source, body),
                CHALLENGE_ACK => self
                    .on_challenge_ack(ctx, now, heard, local, source, body)
                    .map(|_| ()),
                _ => Ok(()),
            },
            // Not the validated source on the attempt's own listener: a viewer that rebound (§6.3), or a version 2
            // viewer's probe of another of the attempt's addresses.
            Some(validated) if validated != source || local != self.local => {
                match header.packet_type {
                    // One whose token is this source's and listener's is the viewer's own answer: recorded in
                    // both windows, so it can be replayed from nowhere.
                    CHALLENGE_ACK => {
                        if self.on_challenge_ack(ctx, now, heard, local, source, body)? {
                            self.replay.update(header.pn);
                            self.foreign_replay.update(header.pn);
                        }
                        Ok(())
                    }
                    _ if length >= 40 => {
                        let echo = match header.packet_type {
                            HELLO => {
                                Hello::decode(body)
                                    .ok_or(Reason::InternalError)?
                                    .viewer_send_us
                            }
                            PING => Ping::decode(body).ok_or(Reason::InternalError)?.t1,
                            _ => 0,
                        };
                        self.revalidate(ctx, now, local, source, echo)
                    }
                    _ => Ok(()),
                }
            }
            Some(_) => {
                self.hear(ctx, now, heard)?;
                self.handle_validated(ctx, now, arrival.at, &header, body, length)
            }
        }
    }

    fn on_hello(
        &mut self,
        ctx: &mut Ctx<'_>,
        now: i64,
        local: Option<IpAddr>,
        source: SocketAddr,
        body: &[u8],
    ) -> Result<(), Reason> {
        let hello = Hello::decode(body).ok_or(Reason::InternalError)?;
        self.any_hello = true;
        if self.phase == Phase::AwaitingHello {
            self.phase = Phase::Challenging;
        }
        self.recent_challenges
            .retain(|(_, _, at)| now - at < CHALLENGE_SPACING);
        let recently = self
            .recent_challenges
            .iter()
            .any(|(on, to, _)| *on == local && *to == source);
        if recently || self.challenges_sent >= CHALLENGES_BEFORE_VALIDATION {
            return Ok(());
        }
        self.challenges_sent += 1;
        self.recent_challenges.push((local, source, now));
        self.send_challenge(ctx, now, local, source, hello.viewer_send_us)
    }

    /// §6.3: a packet of at least 40 bytes from a new source after validation, rate-limited. A version 2
    /// viewer's upgrade probes, HELLOs to the attempt's other listeners, are answered here and within the
    /// same limit.
    fn revalidate(
        &mut self,
        ctx: &mut Ctx<'_>,
        now: i64,
        local: Option<IpAddr>,
        source: SocketAddr,
        echo: i64,
    ) -> Result<(), Reason> {
        if now - self.last_revalidation < REVALIDATION_SPACING
            || self.revalidations.count(now, 60 * SECOND) >= REVALIDATIONS_PER_MINUTE
        {
            return Ok(());
        }
        self.last_revalidation = now;
        self.revalidations.push(now);
        self.send_challenge(ctx, now, local, source, echo)
    }

    /// A CHALLENGE to `source`, from the listener its packet arrived on.
    fn send_challenge(
        &mut self,
        ctx: &mut Ctx<'_>,
        now: i64,
        local: Option<IpAddr>,
        source: SocketAddr,
        echo: i64,
    ) -> Result<(), Reason> {
        let token: [u8; 16] = random_bytes(&self.random);
        self.tokens[self.next_token] = Some(Token {
            value: token,
            source,
            local,
            expires: now + TOKEN_LIFETIME,
        });
        self.next_token = (self.next_token + 1) % self.tokens.len();
        let body = Challenge {
            token,
            echoed_viewer_send_us: echo,
            host_send_us: now,
        }
        .encode();
        let packet = self.seal(CHALLENGE, &body, CHALLENGE_BODY)?;
        self.push_from(ctx, local, source, packet, now);
        Ok(())
    }

    fn on_challenge_ack(
        &mut self,
        ctx: &mut Ctx<'_>,
        now: i64,
        heard: i64,
        local: Option<IpAddr>,
        source: SocketAddr,
        body: &[u8],
    ) -> Result<bool, Reason> {
        if body.len() != CHALLENGE_ACK_BODY {
            return Err(Reason::InternalError);
        }
        let valid = self.tokens.iter().flatten().any(|token| {
            token.source == source
                && token.local == local
                && token.expires > now
                && token.value[..] == body[..16]
        });
        if !valid {
            return Ok(false);
        }
        match (self.validated, local) {
            (None, None) => self.validate(ctx, now, heard, source),
            (None, Some(local)) => {
                // "One of the addresses offered in this session and still assigned", checked again before a
                // source is validated: the listener exists, and the address may have gone since it was bound.
                // An attempt that cannot ask validates nothing.
                if !ctx
                    .interfaces
                    .is_some_and(|interfaces| interfaces.is_assigned(local))
                {
                    return Ok(true);
                }
                self.settle_on(now, local);
                self.validate(ctx, now, heard, source);
            }
            // After validation only the attempt's own local address takes a new source (§6.3). A CHALLENGE_ACK
            // on another listener would move a running attempt to another address and datagram size; a
            // viewer moves by starting a new attempt.
            (Some(current), _) if current != source && local == self.local => {
                // What was due by the silence before this packet happens first. Then the new source counts
                // from its own packet: what the old source was heard for is not credited to it.
                self.silence_until(ctx, now, heard)?;
                // What the new source sent before the move was recorded as foreign alone; from now on it is held
                // to the main window, which must know those packets too.
                self.replay.absorb(&self.foreign_replay);
                self.validated = Some(source);
                self.consent_at = heard;
                ctx.out.validated = Some((self.serial, self.local, source));
                if self.ecn_active {
                    ctx.out.ecn_mark = Some((self.serial, self.local, true));
                }
            }
            (Some(_), _) => {}
        }
        Ok(true)
    }

    /// The first validation. The source is heard from `heard`, when its CHALLENGE_ACK arrived.
    fn validate(&mut self, ctx: &mut Ctx<'_>, now: i64, heard: i64, source: SocketAddr) {
        self.resume_on(now, source);
        if self.pacer.pace_bps == PACE_START && self.feedback_evaluations == 0 {
            self.seed_startup_pace(now);
        }
        self.validated = Some(source);
        ctx.out.validated = Some((self.serial, self.local, source));
        if self.ecn_enabled && !self.ecn_blackholed {
            self.ecn_active = true;
            ctx.out.ecn_mark = Some((self.serial, self.local, true));
        }
        self.phase = Phase::Validated;
        self.consent_at = heard;
        self.capture_started = true;
        self.encoded_through_us = now;
        self.awaiting_key = true;
        self.rpi_pending = false;
        self.require_idr = true;
        self.rpi_drop_misses = 0;
        self.start_hold = self.reduction.filter(|reduction| now < reduction.until);
        ctx.stats.validated += 1;
        if let Some((bps, max_qp)) = self.bitrate.emission(now, self.pacer.constrained_until) {
            ctx.action(HostAction::SetBitrate { bps, max_qp });
        }
        ctx.action(HostAction::StartCapture { codec: self.codec });
        self.request_keyframe(ctx, KeySource::Start);
        ctx.out.wake_sender = true;
    }

    /// The attempt's codec while its encoder runs and has not yet handed it a frame of that codec.
    pub fn unencoded_codec(&self) -> Option<VideoCodec> {
        (self.capture_started && !self.has_encoded).then_some(self.codec)
    }

    /// The path the attempt validated on, from `source`.
    fn path(&self, source: SocketAddr) -> LearnedPath {
        LearnedPath {
            datagram_size: self.datagram_size,
            local: self.local,
            viewer: source.ip(),
        }
    }

    /// At validation, before the first target goes out: what the last attempt learned, when it learned it on this
    /// path and ended no more than LEARNED_KEPT ago.
    fn resume_on(&mut self, now: i64, source: SocketAddr) {
        let path = self.path(source);
        let Some(learned) = self
            .resume
            .take()
            .filter(|learned| learned.path == path && now - learned.ended_at <= LEARNED_KEPT)
        else {
            return;
        };
        self.pacer.resume(&learned.pace);
        self.bitrate.resume(&learned.bitrate, self.limits.start_bps);
    }

    /// What this attempt learned of its path, as it ends at `now`; None when it never validated.
    pub fn learned(&self, now: i64) -> Option<Learned> {
        let source = self.validated?;
        Some(Learned {
            path: self.path(source),
            ended_at: now,
            pace: self.pacer.learned(),
            bitrate: self.bitrate.learned(),
        })
    }

    fn request_keyframe(&mut self, ctx: &mut Ctx<'_>, source: KeySource) {
        self.key_requested = true;
        self.rpi_pending = false;
        self.require_idr = true;
        self.rpi_drop_misses = 0;
        self.rpi_source = None;
        let stats = &mut *ctx.stats;
        stats.forced_key_frames += 1;
        match source {
            KeySource::Start => stats.start_keys += 1,
            KeySource::Unpause => stats.unpause_keys += 1,
            KeySource::Recover(reason) => {
                self.recovery_pending = true;
                stats.recover_keys[reason as usize - 1] += 1;
            }
            KeySource::Drop => stats.drop_keys += 1,
            KeySource::Oversize => stats.oversize_keys += 1,
        }
        ctx.action(HostAction::RequestKeyframe);
    }

    /// Emits `HostAction::InvalidateAfter` for `acked_id` if its capture timestamp is still in
    /// `frame_captures`, updating the shared RPI tracking state. When `source` is `Some`, also
    /// arms `rpi_source` and clears `require_idr` so a non-key recovery frame can satisfy the wait.
    fn try_invalidate_after(
        &mut self,
        ctx: &mut Ctx<'_>,
        now: i64,
        acked_id: u32,
        source: Option<KeySource>,
    ) -> bool {
        let Some(&(_, acked_capture_us)) = self
            .frame_captures
            .iter()
            .rev()
            .find(|&&(id, _)| id == acked_id)
        else {
            return false;
        };
        self.last_invalidate_at = Some(now);
        self.last_invalidated_acked_id = acked_id;
        self.rpi_pending = true;
        self.recovery_pending = true;
        self.rpi_drop_misses = 0;
        if source.is_some() {
            self.require_idr = false;
            self.rpi_source = source;
        }
        ctx.action(HostAction::InvalidateAfter { acked_capture_us });
        true
    }

    fn request_or_defer_recover(&mut self, ctx: &mut Ctx<'_>, now: i64, reason: RecoverReason) {
        if self.recover_keys.count(now, SECOND) < RECOVER_KEYS_PER_SECOND {
            self.recover_keys.push(now);
            self.deferred_recover = None;
            self.request_keyframe(ctx, KeySource::Recover(reason));
        } else {
            self.deferred_recover = self.recover_keys.next_expiry(SECOND).map(|at| (at, reason));
        }
    }

    /// Whether consent has run out at `at` (§6.4): no authenticated packet from the validated address arrived in
    /// `consent_pause` before it.
    fn is_unheard_at(&self, at: i64) -> bool {
        at - self.consent_at >= self.consent_pause()
    }

    /// What the silence up to `heard`, when an authenticated packet arrived, had made due (§6.4), whoever reads
    /// that packet and however late. `consent_fail` or more after the last arrival the attempt's end was
    /// due, and it ends; `consent_pause` or more the pause was, and it is made. Nothing read afterwards takes
    /// back what an address's silence earned, so no consent rule is decided by how the threads were scheduled.
    fn silence_until(&mut self, ctx: &mut Ctx<'_>, now: i64, heard: i64) -> Result<(), Reason> {
        if heard - self.consent_at >= self.consent_fail() {
            return Err(Reason::LivenessTimeout);
        }
        if !self.paused && self.is_unheard_at(heard) {
            self.pause(ctx, now);
        }
        // The send thread stopped by itself when consent ran out (`next_video`) and waits for this.
        ctx.out.wake_sender |= self.is_unheard_at(now);
        Ok(())
    }

    /// An authenticated packet from the validated address that counts from `heard` (at most `now`) and is
    /// handled at `now` (§6.4): first what the silence before it made due, then it is consent from `heard` on.
    /// An older arrival than one already counted changes nothing.
    fn hear(&mut self, ctx: &mut Ctx<'_>, now: i64, heard: i64) -> Result<(), Reason> {
        self.silence_until(ctx, now, heard)?;
        self.consent_at = self.consent_at.max(heard);
        Ok(())
    }

    fn handle_validated(
        &mut self,
        ctx: &mut Ctx<'_>,
        now: i64,
        arrival: i64,
        header: &Header,
        body: &[u8],
        length: usize,
    ) -> Result<(), Reason> {
        self.received.add(now, length as u64);
        if self.paused && self.viewer_failed.is_none() {
            self.paused = false;
            ctx.out.wake_sender = true;
            self.awaiting_key = true;
            self.rpi_pending = false;
            self.require_idr = true;
            if !self.key_requested {
                self.request_keyframe(ctx, KeySource::Unpause);
            }
        }
        if self
            .blackhole_since
            .is_some_and(|since| now - since >= i64::from(self.srtt_us).max(0))
        {
            self.blackhole_control_heard = true;
            self.maybe_step_down_on_blackhole(ctx, now);
        }
        match header.packet_type {
            HELLO => Hello::decode(body).map(|_| ()).ok_or(Reason::InternalError),
            CHALLENGE_ACK => (body.len() == CHALLENGE_ACK_BODY)
                .then_some(())
                .ok_or(Reason::InternalError),
            PING => {
                let ping = Ping::decode(body).ok_or(Reason::InternalError)?;
                self.pong(ctx, now, arrival, ping, length)
            }
            FEEDBACK => {
                let (feedback, ecn) = Feedback::decode_with_ecn(body, self.ecn_enabled)
                    .ok_or(Reason::InternalError)?;
                // Its counts are cumulative: one overtaken by a newer FEEDBACK would rewind them.
                if self
                    .last_feedback_pn
                    .is_some_and(|newest| header.pn < newest)
                {
                    return Ok(());
                }
                self.last_feedback_pn = Some(header.pn);
                self.on_feedback(ctx, now, feedback, ecn);
                Ok(())
            }
            // An attempt the viewer said failed sends no more video and takes no more input or mic audio.
            RECOVER | NACK | INPUT | MIC_AUDIO if self.viewer_failed.is_some() => Ok(()),
            RECOVER => {
                let recover = Recover::decode(body).ok_or(Reason::InternalError)?;
                self.on_recover(ctx, now, recover);
                Ok(())
            }
            NACK => {
                let nack = Nack::decode(body).ok_or(Reason::InternalError)?;
                self.on_nack(ctx, now, &nack);
                Ok(())
            }
            INPUT => self.on_input(ctx, now, arrival, body),
            MIC_AUDIO => {
                self.on_mic_audio(ctx, arrival, length, body);
                Ok(())
            }
            CLOSE => {
                self.peer_close_reason = Some(decode_close(body).ok_or(Reason::InternalError)?);
                Err(Reason::ClosedByPeer)
            }
            _ => Ok(()),
        }
    }

    pub fn set_takes_mic(&mut self, takes: bool) {
        self.takes_mic = takes;
    }

    fn on_mic_audio(&mut self, ctx: &mut Ctx<'_>, arrival: i64, length: usize, body: &[u8]) {
        ctx.stats.mic_packets += 1;
        ctx.stats.mic_bytes += length as u64;
        if let Some(mic) = ctx.mic.as_deref_mut() {
            if mic.push(arrival, body) {
                ctx.out.wake_mic = true;
            } else {
                ctx.stats.mic_dropped += 1;
            }
        }
    }

    /// Whether a reply of `bytes` fits the budget: bytes received in the last second, this packet included (§6.4).
    fn reply_fits(&mut self, now: i64, bytes: usize) -> bool {
        self.replied.total(now) + bytes as u64 <= self.received.total(now)
    }

    fn pong(
        &mut self,
        ctx: &mut Ctx<'_>,
        now: i64,
        arrival: i64,
        ping: Ping,
        ping_len: usize,
    ) -> Result<(), Reason> {
        if ping_len < self.datagram_size
            && is_stepped_datagram_rung(ping_len, self.negotiated_datagram_size)
        {
            self.step_down_mtu(ctx, now, ping_len);
        }
        // Security invariant: strict 1:1 anti-amplification (`pong_len <= ping_len`).
        let pong_len = ping_len.min(self.datagram_size);
        if pong_len < COMPACT_PING_LEN
            || pong_len > ping_len
            || self.pongs.count(now, SECOND) >= PONGS_PER_SECOND
            || !self.reply_fits(now, pong_len)
        {
            return Ok(());
        }
        self.pongs.push(now);
        self.replied.add(now, pong_len as u64);
        let body = Pong {
            t1: ping.t1,
            seq: ping.seq,
            t2: arrival,
            t3: now,
            last_sent_frame_id: self.last_sent_frame_id,
        }
        .encode();
        let packet = self.seal(PONG, &body, pong_len - OVERHEAD)?;
        let destination = self.validated.expect("validated");
        self.push(ctx, destination, packet, now);
        Ok(())
    }

    fn on_feedback(&mut self, ctx: &mut Ctx<'_>, now: i64, feedback: Feedback, ecn: EcnFeedback) {
        if feedback.presenting && !self.feedback_presenting {
            self.feedback_presenting = true;
            self.maybe_pause_webrtc(ctx, now);
        }
        let acked = feedback
            .last_complete_frame_id
            .max(feedback.host_sent_frame_id);
        while self.ended.front().is_some_and(|(id, _)| *id <= acked) {
            self.ended.pop_front();
        }
        let new_loss_events = feedback.loss_events.wrapping_sub(self.last_loss_events);
        ctx.stats.loss_events += new_loss_events as u64;
        self.last_loss_events = feedback.loss_events;
        ctx.stats.recovered_frames +=
            feedback.frames_recovered.wrapping_sub(self.last_recovered) as u64;
        self.last_recovered = feedback.frames_recovered;
        if feedback.srtt_us > 0 {
            ctx.reservoirs.rtt.record(feedback.srtt_us as i64);
            self.srtt_us = feedback.srtt_us;
        }
        let d_shards = feedback
            .shards_received
            .wrapping_sub(self.ecn_last_shards_received);
        self.ecn_last_shards_received = feedback.shards_received;
        if d_shards > 0 {
            self.blackhole_since = None;
            self.blackhole_full_shards = 0;
            self.blackhole_control_heard = false;
            self.bitrate
                .on_delivered(now, u64::from(d_shards) * self.datagram_size as u64);
        }
        if self.ecn_enabled {
            let d_ect1 = ecn.ect1.wrapping_sub(self.ecn_last_ect1);
            let d_ce = ecn.ce.wrapping_sub(self.ecn_last_ce);
            self.ecn_last_ect1 = ecn.ect1;
            self.ecn_last_ce = ecn.ce;
            ctx.stats.ecn_ect1 += u64::from(d_ect1);
            ctx.stats.ecn_ce += u64::from(d_ce);
            if self.ecn_active {
                if d_ect1 == 0 && d_ce == 0 {
                    self.ecn_bleach_shards =
                        self.ecn_bleach_shards.saturating_add(u64::from(d_shards));
                    if self.ecn_bleach_shards >= 50 {
                        // Path middlebox bleached ECT(1) to Not-ECT: stop marking for this attempt.
                        self.ecn_active = false;
                        ctx.out.ecn_mark = Some((self.serial, self.local, false));
                    }
                } else {
                    self.ecn_bleach_shards = 0;
                }
            }
            if d_ect1 > 0 || d_ce > 0 {
                let reaction = self.bitrate.on_ecn(now, self.srtt_us, d_ect1, d_ce);
                if reaction.window_closed {
                    if reaction.window_had_ce {
                        if reaction.decreased {
                            ctx.stats.ecn_decreases += 1;
                        }
                        self.pacer.on_ecn_ce(
                            now,
                            reaction.alpha,
                            u64::from(self.bitrate.target_bps()),
                        );
                    } else {
                        self.pacer.on_ecn_clean();
                    }
                }
            }
        }
        let has_lost_shard =
            self.loss
                .on_feedback(now, feedback.shards_received, feedback.shards_expected);
        let has_loss = new_loss_events > 0 || has_lost_shard;
        if has_loss {
            self.last_loss_at = Some(now);
            self.pacer.on_loss();
        }
        self.last_acked_frame_id = self
            .last_acked_frame_id
            .max(feedback.last_complete_frame_id);
        // Proactive Reference Picture Invalidation (RPI): fire ONLY on unrecovered frame loss
        // (`new_loss_events > 0`), never on pre-FEC `has_lost_shard` alone (FEC-healed frames
        // still keep the reference chain intact).
        let latest_frame_id = self
            .last_sent_frame_id
            .max(self.next_frame_id.saturating_sub(1));
        if new_loss_events > 0
            && self.listed.is_some()
            && self.codec.supports_rpi()
            && feedback.last_complete_frame_id > 0
            && feedback.last_complete_frame_id >= self.last_key_id
            && feedback.last_complete_frame_id < latest_frame_id
            && !self.require_idr
            && !self.key_requested
        {
            let rtt = i64::from(self.srtt_us).max(20 * MS);
            let unthrottled = self.last_invalidate_at.is_none_or(|at| now - at >= rtt)
                || feedback.last_complete_frame_id > self.last_invalidated_acked_id;
            if unthrottled {
                self.try_invalidate_after(ctx, now, feedback.last_complete_frame_id, None);
            }
        }
        self.bitrate
            .on_counts(now, feedback.frames_complete, feedback.loss_events);
        if self.takes_delay_sample(feedback.owd_frame_id) {
            self.bitrate.on_delay(now, feedback.owd_us);
        }
        if feedback.sample_frame_id != 0 && feedback.sample_frame_id != self.last_sample_frame {
            self.last_sample_frame = feedback.sample_frame_id;
            let (send_spread_us, loss_scaled) = self.judged_send_spread_with_overflow(&feedback);
            let sample = SpreadSample {
                shards: feedback.sample_shards,
                recv_spread_us: feedback.sample_recv_spread_us,
                send_spread_us,
            };
            let path = self.path_state(now, feedback.sample_frame_id);
            if let PaceChange::Cut { pace_before_bps } =
                self.pacer
                    .on_sample_with_overflow(now, sample, path, loss_scaled)
            {
                ctx.stats.record_cut(BottleneckCut {
                    at_us: now,
                    shards: sample.shards,
                    recv_spread_us: sample.recv_spread_us,
                    send_spread_us: feedback.sample_send_spread_us,
                    judged_send_spread_us: sample.send_spread_us,
                    pace_before_bps,
                    pace_after_bps: self.pacer.pace_bps,
                    target_bps: self.bitrate.target_bps() as u64,
                });
            }
        }
        let recent_loss = self.loss.loss_since(now - SECOND);
        self.bitrate.set_non_key_ratio(self.non_key_ratio(now));
        let carry_bps = self.carry_bps();
        self.feedback_evaluations += 1;
        if let Some((bps, max_qp)) =
            self.bitrate
                .evaluate(now, recent_loss, self.pacer.constrained_until, carry_bps)
        {
            ctx.action(HostAction::SetBitrate { bps, max_qp });
        }
        self.track_constrained(now);
    }

    /// Whether a FEEDBACK naming `frame_id` gives a delay sample (§7.7): once per frame this attempt numbered.
    /// A frame that completes after a newer one still gives its own, as long as it is one of the 64 before the
    /// newest that gave one, so an honest viewer's samples are those a sample per change of the id gave. A frame
    /// named again, or never numbered, gives none: a viewer that alternates two ids, or counts up past the frames
    /// sent, cannot make one per packet.
    fn takes_delay_sample(&mut self, frame_id: u32) -> bool {
        if frame_id == 0 || frame_id >= self.next_frame_id {
            return false;
        }
        let newest = self.last_owd_frame;
        if frame_id > newest {
            let shift = frame_id - newest;
            let newest_bit = if newest == 0 {
                0
            } else {
                1u64.checked_shl(shift - 1).unwrap_or(0)
            };
            self.owd_frames_before =
                self.owd_frames_before.checked_shl(shift).unwrap_or(0) | newest_bit;
            self.last_owd_frame = frame_id;
            return true;
        }
        if frame_id == newest {
            return false;
        }
        let Some(bit) = 1u64.checked_shl(newest - frame_id - 1) else {
            return false;
        };
        let is_new = self.owd_frames_before & bit == 0;
        self.owd_frames_before |= bit;
        is_new
    }

    /// What the pacer is told of the path with a spread sample (§7.3): quiet when the path lost nothing in the last
    /// QUIET_LOSS_FREE, no shard before FEC (p_level, and any shard a FEEDBACK counted lost however few its window
    /// expected) and no loss event, and the newest frame's completing shard met no queue, its one-way delay within
    /// QD_LOW of the path's minimum. Without a delay sample from the last QUIET_DELAY_AGE, or without the send record
    /// of the sample's frame `frame_id`, the path is not quiet.
    fn path_state(&self, now: i64, frame_id: u32) -> PathState {
        let is_loss_free = self.loss.p_level(now) <= 0.0
            && self
                .last_loss_at
                .is_none_or(|at| now - at > QUIET_LOSS_FREE);
        let is_unqueued = self
            .bitrate
            .queue_delay_us(now, QUIET_DELAY_AGE)
            .is_some_and(|delay| delay <= QD_LOW);
        let sent_at = self
            .sent_shards
            .iter()
            .rev()
            .find(|frame| frame.id == frame_id)
            .map(|frame| frame.first_at);
        match sent_at {
            Some(sent_at) if is_loss_free && is_unqueued => PathState::Quiet { sent_at },
            _ => PathState::Unsettled,
        }
    }

    /// The send spread a FEEDBACK's sample is judged by (§7.3): the viewer's, scaled by the share of the shards sent
    /// in its spread that arrived. The sample's n shards arrived from its first to its last, and the shards the path
    /// lost between those two were sent in that spread too. A link's queue that overflows lets through about a link's
    /// worth of a frame sent above its rate, so the receive spread of what arrived matches the send spread of all that
    /// was sent, and the ratio reads the pace as no faster than the link. Scaled, the send spread is the time those n
    /// shards would have taken at the pace, and the ratio reads the pace against the link: a queue that drops a third
    /// reads 1.5. Scaled for random loss, it would read loss as a pace above the link: the shards that arrive after a
    /// lost one keep their places, and the last burst's arrivals are the link's serialization, not the pace, so a
    /// 17-shard sample that lost one at 45 Mbps read 1.12 and spoiled the up-probe's window. So it is scaled only for
    /// a loss of JUDGED_LOSS_MIN shards and 1 in JUDGED_LOSS_SHARE_IN or more. The shards sent in the spread are
    /// counted from the frame's first to the first sent at the spread's end; a frame not kept keeps the viewer's
    /// spread.
    #[cfg_attr(not(test), allow(dead_code))]
    fn judged_send_spread(&self, feedback: &Feedback) -> u32 {
        self.judged_send_spread_with_overflow(feedback).0
    }

    fn judged_send_spread_with_overflow(&self, feedback: &Feedback) -> (u32, bool) {
        let reported = feedback.sample_send_spread_us;
        let n = u64::from(feedback.sample_shards);
        let Some(sent) = self
            .sent_shards
            .iter()
            .rev()
            .find(|frame| frame.id == feedback.sample_frame_id)
        else {
            return (reported, false);
        };
        let Some(&first) = sent.send_us.first() else {
            return (reported, false);
        };
        // Count every shard sent through `first + reported`, including burst-mates sent in the same
        // microsecond (batch-pop bursts share one `now`), and clamp to `sent.send_us.len()` so a
        // `reported` past the end never adds a phantom shard. Because `JUDGED_LOSS_MIN == BURST_SHARDS`,
        // at most `BURST_SHARDS - 1` trailing burst-mates of a lossless completing shard never trigger scaling.
        let in_spread = (sent
            .send_us
            .partition_point(|at| at.wrapping_sub(first) <= reported)
            as u64)
            .min(sent.send_us.len() as u64);
        let lost = in_spread.saturating_sub(n);
        if n < 2 || lost < JUDGED_LOSS_MIN || lost * JUDGED_LOSS_SHARE_IN < in_spread {
            return (reported, false);
        }
        (
            (u64::from(reported) * (n - 1) / (in_spread - 1)) as u32,
            true,
        )
    }

    /// Starts the send-time record of frame `id` of `shards` shards, first dropping the records older than
    /// SENT_KEPT_FOR and two round trips, and the oldest beyond SENT_SHARDS_KEPT.
    fn keep_sent_shards(&mut self, now: i64, id: u32, shards: usize) {
        let kept_since = now - SENT_KEPT_FOR - 2 * i64::from(self.srtt_us);
        while self.sent_shards.front().is_some_and(|frame| {
            frame.first_at < kept_since || self.sent_shards_held + shards > SENT_SHARDS_KEPT
        }) {
            let dropped = self.sent_shards.pop_front().expect("front");
            self.sent_shards_held -= dropped.shards;
        }
        self.sent_shards_held += shards;
        self.sent_shards.push_back(SentShards {
            id,
            first_at: now,
            shards,
            send_us: Vec::with_capacity(shards),
        });
    }

    fn track_constrained(&mut self, now: i64) {
        let constrained = self
            .bitrate
            .is_constrained(now, self.pacer.constrained_until);
        match (constrained, self.constrained_since) {
            (true, None) => self.constrained_since = Some(now),
            (false, Some(since)) => {
                self.constrained_total += now - since;
                self.constrained_since = None;
            }
            _ => {}
        }
    }

    /// §2.4 and §12.2: both the DM_STATE presenting and an authenticated presenting FEEDBACK.
    fn maybe_pause_webrtc(&mut self, ctx: &mut Ctx<'_>, now: i64) {
        if self.phase != Phase::Validated || !self.dm_presenting || !self.feedback_presenting {
            return;
        }
        self.phase = Phase::Presenting;
        self.webrtc_paused = true;
        self.presenting_since = Some(now);
        ctx.action(HostAction::PauseWebrtcVideo);
        let state = DmHostState {
            offer_id: self.offer_id,
            state: HostState::WebrtcPaused,
            reason: Reason::None,
            input_last_order: 0,
        };
        ctx.action(HostAction::SendControl(state.encode().to_vec()));
    }

    pub fn on_dm_presenting(&mut self, ctx: &mut Ctx<'_>, now: i64) {
        self.dm_presenting = true;
        self.maybe_pause_webrtc(ctx, now);
    }

    /// §7.6 host rules 1-3.
    fn on_recover(&mut self, ctx: &mut Ctx<'_>, now: i64, recover: Recover) {
        ctx.stats.recover_requests += 1;
        if recover.reason == RecoverReason::DecodeBacklog {
            self.decode_backlog_at = Some(now);
        }
        let lost = recover.lost_frame_id;
        // The viewer can deliver none of the frames up to the lost one, also when recovery is already under way.
        self.drop_retained_through(lost);
        let lost_was_key = self.key_history.iter().any(|(id, key)| *id == lost && *key);
        let needs_idr = lost_was_key
            || matches!(
                recover.reason,
                RecoverReason::DecodeError
                    | RecoverReason::DecodeBacklog
                    | RecoverReason::StreamError
            );
        if self.key_requested
            || self.last_key_id > lost
            || (!needs_idr && self.last_recovery_id > lost)
        {
            return;
        }
        // The frame being sent is L or, after a decode error naming the last frame delivered, a newer one; not a key
        // frame (that would be K > L above), so the waiting viewer would drop it, and its rest would hold the key
        // frame back (§7.6 host rule 2).
        if let Some(front) = self.queue.front() {
            if front.id >= lost && front.started_at.is_some() {
                self.end_front(ctx, now);
            }
        }
        self.discard_unsent_after(lost);
        // The viewer waits for a key frame and drops every frame before it: nothing held is of use to it.
        self.drop_retained();
        self.awaiting_key = true;
        if lost_was_key {
            self.bitrate.key_qp_override = true;
            if let Some((bps, max_qp)) = self.bitrate.emission(now, self.pacer.constrained_until) {
                ctx.action(HostAction::SetBitrate { bps, max_qp });
            }
        }
        // Try Reference Picture Invalidation (RPI) first on Direct v2 frame loss/gap when the codec
        // supports RPI, `last_good_frame_id` is still in `frame_captures` (at or after the last key
        // frame so SPS/size match), the lost frame was not a key frame, and RPI has not already
        // been attempted for this `last_good_frame_id`. Escalate to full IDR `RequestKeyframe` if
        // RPI is unavailable, already tried, or RECOVER repeats.
        let can_try_rpi = self.listed.is_some()
            && self.codec.supports_rpi()
            && matches!(
                recover.reason,
                RecoverReason::FrameLost | RecoverReason::FrameGap
            )
            && !lost_was_key
            && recover.last_good_frame_id > 0
            && recover.last_good_frame_id >= self.last_key_id
            && self.last_invalidated_acked_id != recover.last_good_frame_id;
        if can_try_rpi
            && self.try_invalidate_after(
                ctx,
                now,
                recover.last_good_frame_id,
                Some(KeySource::Recover(recover.reason)),
            )
        {
            return;
        }
        self.rpi_pending = false;
        self.require_idr = true;
        self.rpi_source = None;
        self.request_or_defer_recover(ctx, now, recover.reason);
    }

    /// A NACK (§7.6): queues the shards it names of a frame the host still holds, each at most once at a time and
    /// within the frame's budget of its own k + m shards; a NACK without runs names its k data shards, which leaves
    /// m for a second round. A frame no longer held is ignored.
    fn on_nack(&mut self, ctx: &mut Ctx<'_>, now: i64, nack: &Nack) {
        ctx.stats.nacks += 1;
        self.prune_retained(now);
        let Some(frame) = self
            .retained
            .iter_mut()
            .find(|frame| frame.id == nack.frame_id)
        else {
            ctx.stats.nack_unheld += 1;
            return;
        };
        let total = frame.k + frame.m;
        let whole = [(0, frame.k as u16)];
        let runs = if nack.runs.is_empty() {
            &whole[..]
        } else {
            &nack.runs[..]
        };
        let indices = runs
            .iter()
            .flat_map(|&(first, count)| first as usize..first as usize + count as usize)
            .filter(|index| *index < total);
        let queued_before = self.retx.len();
        for index in indices {
            if frame.budget == 0 {
                break;
            }
            if !test_and_set(&mut frame.queued, index) {
                frame.budget -= 1;
                self.retx.push_back((frame.id, index as u16));
            }
        }
        if self.retx.len() > queued_before {
            ctx.out.wake_sender = true;
        }
    }

    /// Holds a frame whose sending completed for NACKs (§7.6).
    fn retain(&mut self, now: i64, frame: QueuedFrame) {
        let Some(parity) = frame.parity else {
            return;
        };
        let total = frame.k + frame.m;
        let retained = Retained {
            id: frame.id,
            flags: frame.flags,
            discarded_before: frame.discarded_before,
            blob: frame.blob,
            parity,
            frame_bytes: frame.frame_bytes,
            k: frame.k,
            m: frame.m,
            ended_at: now,
            budget: total,
            queued: vec![0; total.div_ceil(64)],
        };
        self.retained_bytes += retained.bytes();
        self.retained.push_back(retained);
        self.prune_retained(now);
    }

    /// Lets go of the frames held longer than `nack_retain`, and of the oldest beyond NACK_RETAIN_FRAMES or
    /// NACK_RETAIN_BYTES (§6.5), with the shards queued of them.
    fn prune_retained(&mut self, now: i64) {
        let retain = self.nack_retain();
        let mut pruned = false;
        while let Some(oldest) = self.retained.front() {
            let is_over = self.retained.len() > NACK_RETAIN_FRAMES
                || self.retained_bytes > NACK_RETAIN_BYTES
                || now - oldest.ended_at > retain;
            if !is_over {
                break;
            }
            let gone = self.retained.pop_front().expect("oldest");
            self.retained_bytes -= gone.bytes();
            pruned = true;
        }
        if pruned {
            let oldest = self.retained.front().map_or(u32::MAX, |frame| frame.id);
            self.retx.retain(|(id, _)| *id >= oldest);
        }
    }

    /// Lets go of the held frames up to `id` and of the copies queued of them.
    fn drop_retained_through(&mut self, id: u32) {
        while self.retained.front().is_some_and(|frame| frame.id <= id) {
            let gone = self.retained.pop_front().expect("front");
            self.retained_bytes -= gone.bytes();
        }
        self.retx.retain(|(frame, _)| *frame > id);
    }

    fn drop_retained(&mut self) {
        self.retained.clear();
        self.retained_bytes = 0;
        self.retx.clear();
    }

    fn discard_unsent_after(&mut self, after: u32) {
        let before = self.queue.len();
        let mut kept = VecDeque::with_capacity(before);
        for frame in self.queue.drain(..) {
            if frame.started_at.is_none() && frame.id > after {
                self.unsent_bytes -= frame.blob.len();
                self.discarded_run += 1;
            } else {
                kept.push_back(frame);
            }
        }
        self.queue = kept;
    }

    fn on_input(
        &mut self,
        ctx: &mut Ctx<'_>,
        now: i64,
        arrival: i64,
        body: &[u8],
    ) -> Result<(), Reason> {
        let items = decode_input(body).ok_or(Reason::InternalError)?;
        let Some(sink) = ctx.input else { return Ok(()) };
        if !self.lane.on {
            return Ok(());
        }
        let result = self
            .lane
            .process(&items, sink)
            .map_err(|_| Reason::InternalError)?;
        ctx.stats.input_items += result.forwarded as u64;
        if result.backpressure {
            ctx.stats.input_backpressure += 1;
        }
        if result.advanced {
            self.ack_recv_us = arrival;
        }
        self.ack_backpressure = result.backpressure;
        self.ack_pending = true;
        if now - self.last_ack_at >= HOST_ACK_SPACING {
            self.send_ack(ctx, now)?;
        }
        Ok(())
    }

    fn send_ack(&mut self, ctx: &mut Ctx<'_>, now: i64) -> Result<(), Reason> {
        self.ack_pending = false;
        let size = OVERHEAD + HOST_ACK_BODY;
        if !self.reply_fits(now, size) {
            return Ok(());
        }
        self.replied.add(now, size as u64);
        self.last_ack_at = now;
        let body = HostAck {
            acked_lane_seq: self.lane.acked_lane_seq(),
            acked_order: self.lane.last_order(),
            host_recv_us: self.ack_recv_us,
            last_sent_frame_id: self.last_sent_frame_id,
            backpressure: self.ack_backpressure,
        }
        .encode();
        let packet = self.seal(wire::HOST_ACK, &body, HOST_ACK_BODY)?;
        let destination = self.validated.expect("validated");
        self.push(ctx, destination, packet, now);
        Ok(())
    }

    /// One GRANT (the standalone Direct session design, "GRANT packet") with this body, whose epoch is `epoch`:
    /// only to the validated address, from the attempt's own listener, not while consent-paused, and within
    /// the reply budget of §6.4, which PONG and HOST_ACK draw on too. None is queued or resent: a grant that
    /// is not sent now is replaced by the next one.
    ///
    /// The inner result says why nothing was sent. The outer one ends the attempt, as for every packet whose
    /// number cannot be had.
    pub fn send_grant(
        &mut self,
        ctx: &mut Ctx<'_>,
        now: i64,
        grant: &[u8; GRANT_BODY_LEN],
        epoch: u64,
    ) -> Result<Result<(), GrantError>, Reason> {
        let Some(destination) = self.validated else {
            return Ok(Err(GrantError::NoAttempt));
        };
        // The pause is marked by the timer, on another thread than the owner's: a grant made between the
        // moment consent ran out and that timer must not go out either.
        if self.paused || self.is_unheard_at(now) {
            return Ok(Err(GrantError::Paused));
        }
        if !self.reply_fits(now, GRANT_PACKET_LEN) {
            return Ok(Err(GrantError::OverBudget));
        }
        let packet = self.seal(wire::GRANT, grant, GRANT_BODY_LEN)?;
        self.replied.add(now, GRANT_PACKET_LEN as u64);
        self.granted_epoch = self.granted_epoch.max(epoch);
        self.push(ctx, destination, packet, now);
        Ok(Ok(()))
    }

    /// Whether an AUDIO may go now: the source is validated and the attempt is not consent-paused (§6.4).
    pub fn takes_audio(&self, now: i64) -> bool {
        self.validated.is_some() && !self.paused && !self.is_unheard_at(now)
    }

    /// One AUDIO for the validated address (the Direct audio design, §4.5), to be sent at once: by the consent
    /// VIDEO is bound by, debited from the average-rate bucket without waiting, and outside the pace, the
    /// bitrate controller and the reply budget. Its packet number is the next of the one host to viewer
    /// counter. The body is the caller's; its length is already checked.
    pub fn seal_audio(
        &mut self,
        now: i64,
        body: &[u8],
    ) -> Result<Result<Outgoing, AudioSendError>, Reason> {
        let Some(destination) = self.validated else {
            return Ok(Err(AudioSendError::NoAttempt));
        };
        // As for a grant: the pause can be due before the timer has marked it.
        if self.paused || self.is_unheard_at(now) {
            return Ok(Err(AudioSendError::Paused));
        }
        if !self.pacer.debit(now, OVERHEAD + body.len()) {
            return Ok(Err(AudioSendError::OverBudget));
        }
        let bytes = self.seal(wire::AUDIO, body, body.len())?;
        Ok(Ok(Outgoing {
            serial: self.serial,
            local: self.local,
            destination,
            bytes,
            not_before: now,
        }))
    }

    // ---- timers ---------------------------------------------------------------------------------------------------

    pub fn next_timer(&self) -> Option<i64> {
        let mut next = match self.validated {
            None => self.started_at + HOST_HELLO_WAIT,
            Some(_) if self.paused => self.consent_at + self.consent_fail(),
            Some(_) => self.consent_at + self.consent_pause(),
        };
        if let Some((_, at)) = self.ended.front() {
            next = next.min(at + self.feedback_silence_fail() + 1);
        }
        if self.ack_pending {
            next = next.min(self.last_ack_at + HOST_ACK_SPACING);
        }
        if let Some((at, _)) = self.deferred_recover {
            next = next.min(at);
        }
        if let Some(hold) = self.start_hold {
            next = next.min(hold.until);
        }
        if let Some(since) = self.failing_since {
            next = next.min(since + SEND_ERROR_FAIL);
        }
        if let Some((_, until)) = self.viewer_failed {
            next = next.min(until);
        }
        if let Some(since) = self.blackhole_since {
            if self.is_tailscale
                && self.validated.is_some()
                && !self.paused
                && self.blackhole_control_heard
                && self.blackhole_full_shards >= MTU_BLACKHOLE_MIN_SHARDS
                && next_datagram_rung(self.datagram_size).is_some()
            {
                let due = since + self.mtu_blackhole_wait();
                if due < self.consent_at + self.consent_pause() {
                    next = next.min(due);
                }
            }
        }
        Some(next)
    }

    /// Whether the consent timer has something to do at `now` (§6.4): the pause, or the failure. Whoever runs
    /// the timer then must first have read what arrived until `now`.
    pub fn is_consent_due(&self, now: i64) -> bool {
        self.validated.is_some()
            && (now - self.consent_at >= self.consent_fail()
                || (!self.paused && self.is_unheard_at(now)))
    }

    /// The timers at `now`. Consent is judged at `heard`, the latest instant up to which the caller has handed
    /// over every datagram that had arrived: a packet in a socket that nobody has read yet is not silence.
    pub fn on_timer(&mut self, ctx: &mut Ctx<'_>, now: i64, heard: i64) -> Result<(), Reason> {
        if let Some((reason, until)) = self.viewer_failed {
            if now >= until {
                return Err(reason);
            }
        }
        if self.validated.is_none() && now - self.started_at >= HOST_HELLO_WAIT {
            return Err(if self.any_hello {
                Reason::HandshakeTimeout
            } else {
                Reason::NoHello
            });
        }
        if self.validated.is_some() {
            if heard - self.consent_at >= self.consent_fail() {
                return Err(Reason::LivenessTimeout);
            }
            if !self.paused && self.is_unheard_at(heard) {
                self.pause(ctx, now);
            }
        }
        let feedback_fail = self.feedback_silence_fail();
        if self
            .ended
            .front()
            .is_some_and(|(_, at)| now - at > feedback_fail)
        {
            return Err(Reason::LivenessTimeout);
        }
        if self.ack_pending && now - self.last_ack_at >= HOST_ACK_SPACING {
            self.send_ack(ctx, now)?;
        }
        if self.start_hold.is_some_and(|hold| now >= hold.until) {
            // The owner did not apply the size in time: the attempt starts at the size it has.
            self.start_hold = None;
            let key_queued = self.queue.iter().any(|queued| queued.flags & FLAG_KEY != 0);
            if self.awaiting_key && !self.key_requested && !key_queued {
                self.request_keyframe(ctx, KeySource::Start);
            }
        }
        if let Some((_, reason)) = self.deferred_recover.filter(|(at, _)| now >= *at) {
            self.deferred_recover = None;
            if self.recover_keys.count(now, SECOND) < RECOVER_KEYS_PER_SECOND && !self.key_requested
            {
                self.recover_keys.push(now);
                self.request_keyframe(ctx, KeySource::Recover(reason));
            }
        }
        if self
            .failing_since
            .is_some_and(|since| now - since >= SEND_ERROR_FAIL)
        {
            return Err(Reason::SocketError);
        }
        self.maybe_step_down_on_blackhole(ctx, now);
        Ok(())
    }

    /// HOST_CONSENT_PAUSE: abandon the frame being sent, discard unsent frames, close admission (§6.4).
    /// If ECT(1) was enabled after validation and zero FEEDBACK arrived before consent pause, disable
    /// ECT(1) on the video socket (ECN blackhole protection).
    fn pause(&mut self, ctx: &mut Ctx<'_>, now: i64) {
        ctx.stats.consent_pauses += 1;
        if self.ecn_active && self.feedback_evaluations == 0 {
            self.ecn_active = false;
            self.ecn_blackholed = true;
            ctx.out.ecn_mark = Some((self.serial, self.local, false));
        }
        self.halt(ctx, now);
    }

    /// Whether the viewer's DM_STATE saying the attempt failed is to wait for its CLOSE (§7.3): a validated
    /// attempt reads FEEDBACK that the viewer sent before it failed and that may still be on the media path.
    pub fn awaits_close(&self) -> bool {
        self.validated.is_some() && self.viewer_failed.is_none()
    }

    /// The viewer's DM_STATE said the attempt failed with `reason` (§7.3): the attempt sends nothing more and
    /// goes on reading until the viewer's CLOSE arrives or QUALITY_CLOSE_WAIT passes, and then ends with it.
    pub fn await_close(&mut self, ctx: &mut Ctx<'_>, now: i64, reason: Reason) {
        self.viewer_failed = Some((reason, now + QUALITY_CLOSE_WAIT));
        self.halt(ctx, now);
    }

    /// The failure the viewer's DM_STATE told, once [`Self::await_close`] took it.
    pub fn viewer_failure(&self) -> Option<Reason> {
        self.viewer_failed.map(|(reason, _)| reason)
    }

    /// Abandons the frame being sent, discards unsent frames and closes admission.
    fn halt(&mut self, ctx: &mut Ctx<'_>, now: i64) {
        self.paused = true;
        if self
            .queue
            .front()
            .is_some_and(|frame| frame.started_at.is_some())
        {
            self.end_front(ctx, now);
        }
        self.discard_unsent_after(0);
        self.drop_retained();
    }

    // ---- video ----------------------------------------------------------------------------------------------------

    /// §7.4 rule 2, and any refusal of a frame already encoded: the reference chain breaks, so the controller waits
    /// for a key frame and requests one unless a key frame is already requested, unsent or being sent.
    fn refuse_encoded(&mut self, ctx: &mut Ctx<'_>, source: KeySource) {
        ctx.stats.host_drops += 1;
        self.awaiting_key = true;
        self.rpi_pending = false;
        self.require_idr = true;
        self.rpi_drop_misses = 0;
        let key_queued = self.queue.iter().any(|queued| queued.flags & FLAG_KEY != 0);
        if !self.key_requested && !key_queued {
            self.request_keyframe(ctx, source);
        }
    }

    /// §7.4 submit rules; Some((frame_id, m)) when accepted.
    pub fn admit(
        &mut self,
        ctx: &mut Ctx<'_>,
        now: i64,
        mut frame: AdmitFrame,
        track_layout: bool,
    ) -> Result<Option<Admitted>, Reason> {
        // A frame of another codec than the answer named would be refused by the viewer: the encoder has not
        // switched yet, and its next frame of the attempt's codec is a key frame.
        if self.validated.is_none()
            || frame.codec != self.codec
            || frame.shard_size != self.shard_size
        {
            return Ok(None);
        }
        self.has_encoded = true;
        // Every encode the attempt sees marks its capture encoded, admitted or not.
        let is_first_encode = frame.capture_us > self.encoded_through_us;
        self.encoded_through_us = self.encoded_through_us.max(frame.capture_us);
        let measures_encoder = self.measures_encoder(&frame);
        if is_first_encode {
            self.note_waiting(frame.capture_us);
        }
        if self.paused {
            if frame.key {
                // This key frame answered the pending request; dropping it while paused spends that
                // request so unpause or a subsequent RECOVER can request a fresh IDR.
                self.key_requested = false;
            }
            return Ok(None);
        }
        if self.queue.len() >= HOST_UNSENT_FRAMES
            || self.unsent_bytes + frame.blob.len() > HOST_UNSENT_BYTES
        {
            if frame.key {
                // This key frame answered the pending request; refusing it spends that request so
                // `refuse_encoded` can request a replacement IDR instead of freezing permanently.
                self.key_requested = false;
            }
            // On congested low-pace links (< 12 Mbps), avoid cascading `KeySource::Drop` -> full-IDR
            // storms ONLY when we hold a viewer-acknowledged reference frame (`last_acked_frame_id`)
            // in the current key-frame epoch; never invalidate against an unacknowledged queued frame.
            let key_queued = self.queue.iter().any(|queued| queued.flags & FLAG_KEY != 0);
            let acked_id = self.last_acked_frame_id;
            if self.listed.is_some()
                && self.codec.supports_rpi()
                && self.pacer.pace_bps < LOW_PACE_ADMIT_BPS
                && !frame.key
                && !self.require_idr
                && !self.key_requested
                && !key_queued
                && acked_id > 0
                && acked_id >= self.last_key_id
                && acked_id != self.last_invalidated_acked_id
                && self.try_invalidate_after(ctx, now, acked_id, Some(KeySource::Drop))
            {
                ctx.stats.host_drops += 1;
                self.awaiting_key = true;
                return Ok(None);
            }
            self.refuse_encoded(ctx, KeySource::Drop);
            return Ok(None);
        }
        let has_acked_rpi = self.last_invalidated_acked_id > 0
            && self.last_invalidated_acked_id >= self.last_key_id;
        let accepts_recovery = frame.key
            || (frame.recovery && !self.require_idr && self.last_key_id > 0 && has_acked_rpi);
        if self.awaiting_key && !accepts_recovery {
            if self.rpi_pending && !self.key_requested {
                self.rpi_drop_misses = self.rpi_drop_misses.saturating_add(1);
                if self.rpi_drop_misses >= 2 {
                    self.rpi_pending = false;
                    self.require_idr = true;
                    match self.rpi_source.take().unwrap_or(KeySource::Drop) {
                        KeySource::Recover(reason) => {
                            self.request_or_defer_recover(ctx, now, reason);
                        }
                        source => self.request_keyframe(ctx, source),
                    }
                }
            }
            return Ok(None);
        }
        if self.is_held_back(now, &frame) {
            // This key frame answered the start request; the new size's first frame is the attempt's key frame.
            self.key_requested = false;
            return Ok(None);
        }
        if frame.is_oversized() {
            if frame.key {
                // This key frame answered the pending request; refusing it spends that request.
                self.key_requested = false;
            }
            self.refuse_encoded(ctx, KeySource::Oversize);
            return Ok(None);
        }
        let id = self.next_frame_id;
        if id == u32::MAX {
            return Err(Reason::InternalError);
        }
        self.next_frame_id += 1;
        if track_layout {
            let actual = ctx.layout.of_frame(frame.width, frame.height);
            if actual != frame.layout_gen {
                frame.set_layout_gen(actual);
            }
        }
        // A key frame of a new layout starts a new picture (Auto policy): in a `quality` session it carries the
        // switch ratio, whether the size changed or only the source (`begin_layout`). Only one of a new size
        // releases the quantiser cap armed for a size change: a same-size new picture before it leaves the cap
        // to the new size's key frame.
        let is_switch = frame.key
            && self.limits.switch_key_fec > 0.0
            && self
                .last_layout
                .is_some_and(|layout| layout != frame.layout_gen);
        let size = (frame.width, frame.height);
        let is_resized = self.last_size.is_some_and(|last| last != size);
        self.last_layout = Some(frame.layout_gen);
        self.last_size = Some(size);
        const ADMIT_TIMES_KEPT: usize = 16;
        if self.admit_times.len() == ADMIT_TIMES_KEPT {
            self.admit_times.pop_front();
        }
        self.admit_times.push_back(now);
        let is_recovery = frame.key || frame.recovery;
        let clean_nack = !is_recovery && self.is_clean_nack_path(now);
        let ratio = if frame.key {
            let switch_ratio = if is_switch {
                if self.adaptive_fec && self.bitrate.is_limited(now) {
                    self.limits
                        .switch_key_fec
                        .min(QUALITY_SWITCH_KEY_FEC_LIMITED)
                } else {
                    self.limits.switch_key_fec
                }
            } else {
                0.0
            };
            frame_ratio(self.loss.p_level(now), true, frame.k).max(switch_ratio)
        } else if frame.recovery {
            frame_ratio(self.loss.p_level(now), true, frame.k).max(self.limits.fec_floor)
        } else if clean_nack {
            0.0
        } else {
            frame_ratio(self.loss.p_level(now), false, frame.k).max(self.limits.fec_floor)
        };
        let m = if clean_nack {
            adaptive_parity_count(frame.k, ratio, true)
        } else {
            parity_count(frame.k, ratio)
        };
        let mut flags = 0;
        if frame.key {
            flags |= FLAG_KEY;
            if self.recovery_pending || frame.recovery {
                flags |= FLAG_RECOVERY;
                self.recovery_pending = false;
            }
            self.awaiting_key = false;
            self.key_requested = false;
            self.rpi_pending = false;
            self.require_idr = false;
            self.rpi_drop_misses = 0;
            self.rpi_source = None;
            self.last_key_id = id;
            ctx.stats.key_frames += 1;
            let releases_switch = is_switch && is_resized && self.switch_armed_at.is_some();
            if self.bitrate.key_qp_override || releases_switch {
                self.bitrate.key_qp_override = false;
                if releases_switch {
                    self.release_switch();
                }
                self.emit_bitrate(ctx, now);
            }
        } else if frame.recovery && has_acked_rpi && self.listed.is_some() {
            flags |= FLAG_RECOVERY;
            self.recovery_pending = false;
            self.awaiting_key = false;
            self.rpi_pending = false;
            self.rpi_drop_misses = 0;
            self.rpi_source = None;
            self.last_recovery_id = id;
        }
        if self.key_history.len() == 256 {
            self.key_history.pop_front();
        }
        self.key_history.push_back((id, frame.key));
        const FRAME_CAPTURES_KEPT: usize = 64;
        if self.frame_captures.len() == FRAME_CAPTURES_KEPT {
            self.frame_captures.pop_front();
        }
        self.frame_captures.push_back((id, frame.capture_us));
        ctx.stats.frames += 1;
        if is_first_encode {
            ctx.reservoirs
                .capture_to_encoded
                .record(frame.encoded_us - frame.capture_us);
            if measures_encoder {
                // What the capture waited at the closed gate is the pace's, not the encoder's.
                let held = self.gate_closed_between(frame.capture_us, frame.encoded_us);
                self.encode_times.push_back(EncodeSample {
                    at: now,
                    time: frame.encoded_us - frame.capture_us - held,
                    encoded_us: frame.encoded_us,
                    waited: false,
                });
                self.prune_encode_times(now);
            }
        } else {
            ctx.stats.reencodes += 1;
        }
        self.bitrate.on_media(now, frame.frame_bytes as usize);
        let blob = Arc::new(frame.blob);
        self.unsent_bytes += blob.len();
        self.queue.push_back(QueuedFrame {
            id,
            flags,
            blob: Arc::clone(&blob),
            frame_bytes: frame.frame_bytes,
            k: frame.k,
            m,
            parity: (m == 0).then(|| Arc::new(Vec::new())),
            next_index: 0,
            started_at: None,
            discarded_before: 0,
            encoded_us: frame.encoded_us,
        });
        ctx.out.wake_sender = true;
        Ok(Some((id, m, blob)))
    }

    pub fn attach_parity(&mut self, id: u32, parity: Vec<u8>) -> bool {
        match self.queue.iter_mut().find(|frame| frame.id == id) {
            Some(frame) => {
                frame.parity = Some(Arc::new(parity));
                true
            }
            None => false,
        }
    }

    /// The next VIDEO shard, sealed immediately before its send (§7.3). Kept for simulator/unit tests.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn next_video(&mut self, ctx: &mut Ctx<'_>, now: i64) -> Result<VideoStep, Reason> {
        let Some(destination) = self.validated.filter(|_| !self.paused) else {
            return Ok(VideoStep::Idle);
        };
        // §6.4: the pause is marked by a timer, on another thread. No video leaves between the moment consent
        // ran out and that timer, however late it runs; the next packet heard wakes this thread again.
        if self.is_unheard_at(now) {
            return Ok(VideoStep::Idle);
        }
        if !self.retx.is_empty() {
            self.prune_retained(now);
        }
        let has_frame = self
            .queue
            .front()
            .is_some_and(|frame| frame.next_index < frame.k || frame.parity.is_some());
        if !has_frame && self.retx.is_empty() {
            return Ok(VideoStep::Idle);
        }
        let at = self.pacer.ready_at(now, self.datagram_size);
        if at > now {
            return Ok(VideoStep::Wait(at));
        }
        // What a NACK asked for goes first: the viewer holds the frames behind it until it arrives (§7.6).
        let pending = match self.pop_retransmit_shard(ctx, now)? {
            Some(pending) => pending,
            None => {
                if !has_frame {
                    return Ok(VideoStep::Idle);
                }
                self.pop_video_shard(ctx, now)?
            }
        };
        let header = Header {
            packet_type: pending.packet_type,
            conn_id: self.viewer_conn_id,
            pn: pending.pn,
        };
        let body_len = SHARD_HEADER_LEN + pending.len;
        let mut packet = Vec::with_capacity(OVERHEAD + body_len);
        wire::seal_shard(
            &self.keys.send,
            header,
            &pending.shard_header,
            &pending.source[pending.offset..pending.offset + pending.len],
            body_len,
            &mut packet,
        );
        Ok(VideoStep::Packet(Outgoing {
            serial: self.serial,
            local: self.local,
            destination,
            bytes: packet,
            not_before: now,
        }))
    }

    /// Pops up to `max_packets` VIDEO / VIDEO_RETX shard descriptors for off-lock sealing and sending (§7.3).
    /// Clears `out` before populating it; returns `VideoBatchStep::Batch` only when `out` is non-empty.
    pub fn next_video_batch(
        &mut self,
        ctx: &mut Ctx<'_>,
        now: i64,
        max_packets: usize,
        out: &mut Vec<PendingShard>,
    ) -> Result<VideoBatchStep, Reason> {
        out.clear();
        let Some(destination) = self.validated.filter(|_| !self.paused) else {
            return Ok(VideoBatchStep::Idle);
        };
        // §6.4: the pause is marked by a timer, on another thread. No video leaves between the moment consent
        // ran out and that timer, however late it runs; the next packet heard wakes this thread again.
        if self.is_unheard_at(now) {
            return Ok(VideoBatchStep::Idle);
        }
        if max_packets == 0 {
            return Ok(VideoBatchStep::Idle);
        }
        if !self.retx.is_empty() {
            self.prune_retained(now);
        }
        let mut wait_until = None;
        while out.len() < max_packets {
            let has_frame = self
                .queue
                .front()
                .is_some_and(|frame| frame.next_index < frame.k || frame.parity.is_some());
            if !has_frame && self.retx.is_empty() {
                break;
            }
            let at = self.pacer.ready_at(now, self.datagram_size);
            if at > now {
                wait_until = Some(at);
                break;
            }
            // What a NACK asked for goes first: the viewer holds the frames behind it until it arrives (§7.6).
            if let Some(pending) = self.pop_retransmit_shard(ctx, now)? {
                out.push(pending);
                continue;
            }
            if !has_frame {
                break;
            }
            out.push(self.pop_video_shard(ctx, now)?);
        }
        if !out.is_empty() {
            return Ok(VideoBatchStep::Batch(VideoBatch {
                key: Arc::clone(&self.keys.send),
                viewer_conn_id: self.viewer_conn_id,
                destination,
                local: self.local,
            }));
        }
        Ok(match wait_until {
            Some(at) => VideoBatchStep::Wait(at),
            None => VideoBatchStep::Idle,
        })
    }

    /// Pops the front frame's next shard descriptor, allocating its packet number and charging the pacer.
    fn pop_video_shard(&mut self, ctx: &mut Ctx<'_>, now: i64) -> Result<PendingShard, Reason> {
        let shard_size = self.shard_size;
        let frame = self.queue.front_mut().expect("front");
        if frame.started_at.is_none() {
            frame.started_at = Some(now);
            frame.discarded_before = self.discarded_run.min(255) as u8;
            self.discarded_run = 0;
            ctx.reservoirs.queue.record(now - frame.encoded_us);
            let (id, shards) = (frame.id, frame.k + frame.m);
            if shards > self.pacer.multi_burst_threshold() {
                self.keep_sent_shards(now, id, shards);
            }
        }
        let pn = self.pn.next().ok_or(Reason::InternalError)?;
        let frame = self.queue.front_mut().expect("front");
        let index = frame.next_index;
        let is_parity = index >= frame.k;
        let (source, offset) = if is_parity {
            let parity = frame.parity.as_ref().expect("parity attached");
            (Arc::clone(parity), (index - frame.k) * shard_size)
        } else {
            (Arc::clone(&frame.blob), index * shard_size)
        };
        let shard_header = ShardHeader {
            frame_id: frame.id,
            flags: frame.flags | if is_parity { FLAG_PARITY } else { 0 },
            discarded_before: frame.discarded_before,
            index: index as u16,
            k: frame.k as u16,
            m: frame.m as u16,
            frame_bytes: frame.frame_bytes,
            send_us: now as u32,
        };
        if let Some(sent) = self
            .sent_shards
            .back_mut()
            .filter(|sent| sent.id == frame.id)
        {
            sent.send_us.push(shard_header.send_us);
        }
        let done = index + 1 == frame.k + frame.m;
        let (frame_bytes, frame_k) = (frame.frame_bytes, frame.k);
        frame.next_index += 1;
        let payload_len = self.shard_payload_len(frame_bytes, frame_k, index);
        let wire_len = OVERHEAD + SHARD_HEADER_LEN + payload_len;
        if self.is_tailscale
            && wire_len >= self.datagram_size
            && next_datagram_rung(self.datagram_size).is_some()
        {
            self.blackhole_since.get_or_insert(now);
            self.blackhole_full_shards = self.blackhole_full_shards.saturating_add(1);
        }
        self.pacer.on_sent(now, wire_len);
        ctx.stats.bytes += wire_len as u64;
        if is_parity {
            ctx.stats.parity_bytes += wire_len as u64;
        }
        if done {
            if let Some(frame) = self.end_front(ctx, now) {
                self.retain(now, frame);
            }
        }
        Ok(PendingShard {
            pn,
            packet_type: VIDEO,
            shard_header,
            source,
            offset,
            len: payload_len,
        })
    }

    /// One shard a NACK asked for, allocated under a new packet number as VIDEO_RETX (§5.18) and counted against
    /// the pace and the rate cap like any VIDEO; None when none is queued.
    fn pop_retransmit_shard(
        &mut self,
        ctx: &mut Ctx<'_>,
        now: i64,
    ) -> Result<Option<PendingShard>, Reason> {
        let shard_size = self.shard_size;
        let (frame, index) = loop {
            let Some((id, index)) = self.retx.pop_front() else {
                return Ok(None);
            };
            if let Some(frame) = self.retained.iter_mut().find(|frame| frame.id == id) {
                break (frame, index);
            }
        };
        let index = index as usize;
        frame.queued[index / 64] &= !(1u64 << (index % 64));
        let is_parity = index >= frame.k;
        let (source, offset) = if is_parity {
            (Arc::clone(&frame.parity), (index - frame.k) * shard_size)
        } else {
            (Arc::clone(&frame.blob), index * shard_size)
        };
        let shard_header = ShardHeader {
            frame_id: frame.id,
            flags: frame.flags | if is_parity { FLAG_PARITY } else { 0 },
            discarded_before: frame.discarded_before,
            index: index as u16,
            k: frame.k as u16,
            m: frame.m as u16,
            frame_bytes: frame.frame_bytes,
            send_us: now as u32,
        };
        let (frame_bytes, frame_k) = (frame.frame_bytes, frame.k);
        let payload_len = self.shard_payload_len(frame_bytes, frame_k, index);
        let wire_len = OVERHEAD + SHARD_HEADER_LEN + payload_len;
        if self.is_tailscale
            && wire_len >= self.datagram_size
            && next_datagram_rung(self.datagram_size).is_some()
        {
            self.blackhole_since.get_or_insert(now);
            self.blackhole_full_shards = self.blackhole_full_shards.saturating_add(1);
        }
        let pn = self.pn.next().ok_or(Reason::InternalError)?;
        self.pacer.on_sent(now, wire_len);
        ctx.stats.bytes += wire_len as u64;
        ctx.stats.retx_shards += 1;
        Ok(Some(PendingShard {
            pn,
            packet_type: VIDEO_RETX,
            shard_header,
            source,
            offset,
            len: payload_len,
        }))
    }

    /// The front frame's sending ended (completed or abandoned); the frame.
    fn end_front(&mut self, ctx: &mut Ctx<'_>, now: i64) -> Option<QueuedFrame> {
        let frame = self.queue.pop_front()?;
        self.unsent_bytes -= frame.blob.len();
        self.last_sent_frame_id = frame.id;
        if self.ended.len() == 1024 {
            self.ended.pop_front();
        }
        self.ended.push_back((frame.id, now));
        if let Some(started) = frame.started_at {
            ctx.reservoirs.send.record(now - started);
        }
        Some(frame)
    }

    /// §5.16 handling of one datagram's send outcome.
    pub fn on_send_report(
        &mut self,
        ctx: &mut Ctx<'_>,
        now: i64,
        report: SendReport,
        bytes: usize,
    ) -> Result<(), Reason> {
        for class in report.errors.iter().flatten() {
            ctx.stats.send_errors += 1;
            if *class == SendErrorClass::Overflow && self.pacer.on_overflow(now) {
                self.track_constrained(now);
                if let Some((bps, max_qp)) =
                    self.bitrate.emission(now, self.pacer.constrained_until)
                {
                    ctx.action(HostAction::SetBitrate { bps, max_qp });
                }
            }
        }
        match report.final_error() {
            Some(SendErrorClass::TooLarge) => {
                if self.maybe_step_down_on_too_large(ctx, now, bytes) {
                    Ok(())
                } else {
                    Err(Reason::PathMtu)
                }
            }
            Some(SendErrorClass::Other) => Err(Reason::SocketError),
            // Forgeable ICMP errors on both tries: while the viewer's authenticated packets arrive they are no
            // evidence of a dead path, and consent (§6.4) ends an attempt whose viewer is really gone.
            Some(SendErrorClass::IcmpDropped) if now - self.consent_at < self.consent_pause() => {
                Ok(())
            }
            Some(_) => {
                self.failing_since.get_or_insert(now);
                Ok(())
            }
            None => {
                self.failing_since = None;
                Ok(())
            }
        }
    }

    /// The CLOSE copies sent when the host ends a validated attempt (§5.15).
    pub fn close_packets(&mut self, now: i64, reason: Reason) -> Vec<Outgoing> {
        let Some(destination) = self.validated else {
            return Vec::new();
        };
        (0..CLOSE_COPIES)
            .filter_map(|copy| {
                let packet = self.seal(CLOSE, &encode_close(reason), CLOSE_BODY).ok()?;
                Some(Outgoing {
                    serial: self.serial,
                    local: self.local,
                    destination,
                    bytes: packet,
                    not_before: now + copy as i64 * CLOSE_SPACING,
                })
            })
            .collect()
    }
}

impl Attempt {
    /// Tests: a host → viewer packet sealed with this attempt's keys, as a key-holding peer could send.
    #[cfg(test)]
    pub fn seal_as_host(&self, packet_type: u8, body: &[u8], body_len: usize) -> Option<Vec<u8>> {
        let header = Header {
            packet_type,
            conn_id: self.viewer_conn_id,
            pn: self.pn.next()?,
        };
        let mut out = Vec::with_capacity(HEADER_LEN + body_len + TAG_LEN);
        seal_packet(&self.keys.send, header, body, body_len, &mut out);
        Some(out)
    }

    /// Accepted frames whose sending has not ended (§7.4).
    #[cfg(test)]
    pub fn unsent(&self) -> usize {
        self.queue.len()
    }

    /// The capture-to-encoded samples kept for `host_busy`.
    #[cfg(test)]
    pub fn encode_samples(&self) -> usize {
        self.encode_times.len()
    }

    /// What a received packet may change, for the "no state change before AEAD" tests.
    #[cfg(test)]
    pub fn digest(&self) -> String {
        format!(
            "{:?}{:?}{:?}{:?}{}{}{}{}{}",
            self.replay,
            self.foreign_replay,
            self.validated,
            self.phase,
            self.any_hello,
            self.consent_at,
            self.challenges_sent,
            self.paused,
            self.lane.last_order()
        )
    }
}

/// The layout generation of submitted frames (§5.10): it rises when the encoded size changes, and at
/// `begin_layout`, which names the next frame whatever its size.
#[derive(Default)]
pub(crate) struct Layout {
    /// The size of the last frame the generation was given to; 0 × 0 before the first.
    width: u32,
    height: u32,
    generation: u16,
    /// `begin_layout` raised the generation and no frame has taken it yet: the next one carries it at any
    /// size, and its size does not count as a change.
    is_begun: bool,
}

impl Layout {
    pub fn begin(&mut self) -> u16 {
        self.generation = self.generation.wrapping_add(1);
        self.is_begun = true;
        self.generation
    }

    pub fn peek(&self, width: u32, height: u32) -> u16 {
        let is_resized = (self.width, self.height) != (width, height);
        if is_resized && !self.is_begun {
            self.generation.wrapping_add(1)
        } else {
            self.generation
        }
    }

    pub fn of_frame(&mut self, width: u32, height: u32) -> u16 {
        let generation = self.peek(width, height);
        (self.width, self.height, self.generation, self.is_begun) =
            (width, height, generation, false);
        generation
    }
}

/// One frame for `admit`, with its blob already built and padded.
pub(crate) struct AdmitFrame {
    pub key: bool,
    pub recovery: bool,
    /// The layout generation of the frame's prefix (§5.10).
    pub layout_gen: u16,
    /// The codec the encoder ran in, which the prefix names.
    pub codec: VideoCodec,
    pub blob: Vec<u8>,
    pub frame_bytes: u32,
    pub k: usize,
    pub shard_size: usize,
    pub capture_us: i64,
    pub encoded_us: i64,
    /// The encoded picture's size.
    pub width: u32,
    pub height: u32,
}

impl AdmitFrame {
    /// The blob (§5.10): the prefix and the access unit, zero-padded to k data shards.
    pub fn build(frame: &super::EncodedFrame, shard_size: usize, layout_gen: u16) -> Self {
        let prefix = FramePrefix {
            capture_us: frame.capture_us,
            encoded_us: frame.encoded_us,
            codec: frame.codec,
            key: frame.key,
            layout_gen,
        };
        let frame_bytes = PREFIX_LEN + frame.data.len();
        let k = frame_bytes.div_ceil(shard_size);
        // An oversized frame is refused by admit (§7.4); its data is never copied.
        let mut blob = Vec::new();
        if frame_bytes <= MAX_BLOB && k <= MAX_K {
            blob.reserve_exact(k * shard_size);
            blob.extend_from_slice(&prefix.encode());
            blob.extend_from_slice(&frame.data);
            blob.resize(k * shard_size, 0);
        }
        Self {
            key: frame.key,
            recovery: frame.recovery,
            layout_gen,
            codec: frame.codec,
            blob,
            frame_bytes: u32::try_from(frame_bytes).unwrap_or(u32::MAX),
            k,
            shard_size,
            capture_us: frame.capture_us,
            encoded_us: frame.encoded_us,
            width: frame.width,
            height: frame.height,
        }
    }

    /// Updates `layout_gen` in the built prefix if a concurrent `begin_layout` or earlier frame changed it
    /// between `Layout::peek` and admission.
    fn set_layout_gen(&mut self, layout_gen: u16) {
        self.layout_gen = layout_gen;
        if self.blob.len() >= PREFIX_LEN {
            let prefix = FramePrefix {
                capture_us: self.capture_us,
                encoded_us: self.encoded_us,
                codec: self.codec,
                key: self.key,
                layout_gen,
            };
            self.blob[..PREFIX_LEN].copy_from_slice(&prefix.encode());
        }
    }

    /// Above the blob cap of §5.10 or the shard count of §5.9.
    pub fn is_oversized(&self) -> bool {
        self.frame_bytes as usize > MAX_BLOB || self.k > MAX_K
    }
}

#[cfg(test)]
mod tests {
    use super::super::engine::{Counters, EngineOutput, Queued, Reservoirs};
    use super::*;
    use crate::v2::DmVersion;

    #[test]
    fn judged_send_spread_counts_same_microsecond_burst_mates_and_clamps_to_sent_len() {
        let datagram_size = DATAGRAM_LAN as usize;
        let shard_size = datagram_size - OVERHEAD - SHARD_HEADER_LEN;
        let mut attempt = Attempt::new(AttemptSetup {
            serial: 1,
            offer_id: 1,
            host_conn_id: 1,
            viewer_conn_id: 2,
            keys: EndpointKeys {
                send: Arc::new(PacketKey::new(DmVersion::V1, &[1; 32], &[2; 12])),
                receive: PacketKey::new(DmVersion::V1, &[3; 32], &[4; 12]),
            },
            datagram_size,
            input_accepted: false,
            now: 0,
            listed: None,
            limits: Limits::STEP1,
            learned: None,
            reduction: None,
            codec: VideoCodec::H264,
            ecn_enabled: false,
            compact_ping: false,
            adaptive_fec: false,
            unpadded_shards: false,
            takes_mic: false,
            is_tailscale: false,
        });
        attempt.validated = Some(SocketAddr::from(([192, 0, 2, 1], 40_000)));
        attempt.consent_at = 0;

        let mut actions: VecDeque<Queued> = VecDeque::new();
        let mut out = EngineOutput::default();
        let mut stats = Counters::default();
        let mut reservoirs = Reservoirs::default();
        let mut layout = Layout::default();
        let mut ctx = Ctx {
            actions: &mut actions,
            out: &mut out,
            stats: &mut stats,
            reservoirs: &mut reservoirs,
            input: None,
            interfaces: None,
            layout: &mut layout,
            mic: None,
        };

        // 37 data + 12 parity = 49 shards: three full 16-shard bursts plus one trailing shard.
        let k = 37usize;
        let encoded = super::super::EncodedFrame {
            data: vec![0x5a; k * shard_size - PREFIX_LEN],
            codec: VideoCodec::H264,
            key: true,
            recovery: false,
            capture_us: 0,
            encoded_us: 500,
            width: 1920,
            height: 1080,
        };
        let admit = AdmitFrame::build(&encoded, shard_size, 0);
        assert_eq!(admit.k, k);
        let (frame_id, m, _blob) = attempt
            .admit(&mut ctx, 500, admit, false)
            .expect("admit")
            .expect("accepted");
        assert_eq!(m, 12);
        assert!(attempt.attach_parity(frame_id, vec![0u8; m * shard_size]));

        let mut batch = Vec::with_capacity(BURST_SHARDS);
        let mut expected_pn = 0u64;
        let mut popped_counts = Vec::new();
        for &now in &[1_000i64, 2_000, 3_000, 4_000] {
            let step = attempt
                .next_video_batch(&mut ctx, now, BURST_SHARDS, &mut batch)
                .expect("batch");
            assert!(matches!(step, VideoBatchStep::Batch(_)));
            for shard in &batch {
                assert_eq!(shard.pn, expected_pn);
                assert_eq!(shard.shard_header.send_us, now as u32);
                expected_pn += 1;
            }
            popped_counts.push(batch.len());
        }
        assert_eq!(popped_counts, [16, 16, 16, 1]);
        assert!(matches!(
            attempt
                .next_video_batch(&mut ctx, 5_000, BURST_SHARDS, &mut batch)
                .expect("idle"),
            VideoBatchStep::Idle
        ));

        let feedback = |sample_shards: u16, sample_send_spread_us: u32| Feedback {
            sample_frame_id: frame_id,
            sample_shards,
            sample_send_spread_us,
            ..Feedback::default()
        };

        // 16 of the 48 shards sent through burst 2 (t = 3_000, offset 2_000) were lost.
        // Counting same-microsecond burst-mates at `first + reported` finds in_spread = 48 (lost = 16).
        assert_eq!(
            attempt.judged_send_spread(&feedback(32, 2_000)),
            (2_000u64 * 31 / 47) as u32,
            "burst-mates at first + reported count toward JUDGED_LOSS_MIN"
        );

        // Lossless frame completing on burst 2's first shard leaves 15 trailing burst-mates (< 16): unscaled.
        assert_eq!(
            attempt.judged_send_spread(&feedback(33, 2_000)),
            2_000,
            "15 trailing burst-mates do not trigger scaling"
        );

        // Reported spread past the last recorded shard clamps in_spread to 49 (never adds a phantom shard).
        assert_eq!(
            attempt.judged_send_spread(&feedback(33, 5_000)),
            (5_000u64 * 32 / 48) as u32,
            "reported spread past end clamps to sent.send_us.len()"
        );
    }

    #[test]
    fn feedback_loss_emits_invalidate_after_for_last_complete_frame_while_recover_requests_keyframe(
    ) {
        let datagram_size = DATAGRAM_LAN as usize;
        let shard_size = datagram_size - OVERHEAD - SHARD_HEADER_LEN;
        let mut attempt = Attempt::new(AttemptSetup {
            serial: 1,
            offer_id: 1,
            host_conn_id: 1,
            viewer_conn_id: 2,
            keys: EndpointKeys {
                send: Arc::new(PacketKey::new(DmVersion::V2, &[1; 32], &[2; 12])),
                receive: PacketKey::new(DmVersion::V2, &[3; 32], &[4; 12]),
            },
            datagram_size,
            input_accepted: false,
            now: 0,
            listed: Some(Listed {
                addresses: vec![IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 1))],
                cap: datagram_size as u16,
            }),
            limits: Limits::STEP1,
            learned: None,
            reduction: None,
            codec: VideoCodec::H264,
            ecn_enabled: false,
            compact_ping: false,
            adaptive_fec: false,
            unpadded_shards: false,
            takes_mic: false,
            is_tailscale: false,
        });
        attempt.validated = Some(SocketAddr::from(([192, 0, 2, 1], 40_000)));
        attempt.consent_at = 0;

        let mut actions: VecDeque<Queued> = VecDeque::new();
        let mut out = EngineOutput::default();
        let mut stats = Counters::default();
        let mut reservoirs = Reservoirs::default();
        let mut layout = Layout::default();
        let mut ctx = Ctx {
            actions: &mut actions,
            out: &mut out,
            stats: &mut stats,
            reservoirs: &mut reservoirs,
            input: None,
            interfaces: None,
            layout: &mut layout,
            mic: None,
        };

        // Admit 4 frames (key + 3 deltas) with distinct capture_us timestamps, draining each
        // through the send path so the queue stays open and `last_sent_frame_id` advances.
        let captures = [10_000i64, 26_667, 43_333, 60_000];
        let mut batch = Vec::with_capacity(BURST_SHARDS);
        let mut now = 10_000i64;
        for (idx, &capture_us) in captures.iter().enumerate() {
            let encoded = super::super::EncodedFrame {
                data: vec![0x42; 256],
                codec: VideoCodec::H264,
                key: idx == 0,
                recovery: false,
                capture_us,
                encoded_us: capture_us + 500,
                width: 1920,
                height: 1080,
            };
            let admit = AdmitFrame::build(&encoded, shard_size, 0);
            let (id, m, _) = attempt
                .admit(&mut ctx, capture_us + 500, admit, false)
                .expect("admit")
                .expect("accepted");
            assert_eq!(id, (idx + 1) as u32);
            assert!(attempt.attach_parity(id, vec![0u8; m * shard_size]));
            now = capture_us + 1_000;
            while matches!(
                attempt
                    .next_video_batch(&mut ctx, now, BURST_SHARDS, &mut batch)
                    .expect("batch"),
                VideoBatchStep::Batch(_)
            ) {
                now += 1_000;
            }
        }
        ctx.actions.clear();

        // Lossless feedback up to frame 2 must not emit InvalidateAfter.
        attempt.on_feedback(
            &mut ctx,
            now,
            Feedback {
                last_complete_frame_id: 2,
                highest_seen_frame_id: 2,
                host_sent_frame_id: 2,
                frames_complete: 2,
                shards_received: 10,
                shards_expected: 10,
                srtt_us: 30_000,
                presenting: true,
                ..Feedback::default()
            },
            EcnFeedback::default(),
        );
        assert!(
            !ctx.actions
                .iter()
                .any(|a| matches!(a, Queued::Action(HostAction::InvalidateAfter { .. }))),
            "lossless feedback must not invalidate: {:?}",
            ctx.actions
        );

        // Pre-FEC shard loss healed by RS-FEC (shards_received < shards_expected, loss_events == 0)
        // preserves the decode reference chain and must NOT emit InvalidateAfter.
        now += 5_000;
        attempt.on_feedback(
            &mut ctx,
            now,
            Feedback {
                last_complete_frame_id: 2,
                highest_seen_frame_id: 3,
                host_sent_frame_id: 4,
                frames_complete: 2,
                frames_recovered: 1,
                loss_events: 0,
                shards_received: 11,
                shards_expected: 12,
                srtt_us: 30_000,
                presenting: true,
                ..Feedback::default()
            },
            EcnFeedback::default(),
        );
        assert!(
            !ctx.actions
                .iter()
                .any(|a| matches!(a, Queued::Action(HostAction::InvalidateAfter { .. }))),
            "FEC-healed shard loss must not emit InvalidateAfter: {:?}",
            ctx.actions
        );

        // Loss reported on frame 3 while last_complete_frame_id == 2 must emit InvalidateAfter
        // with the exact capture_us of frame 2 (26_667), without emitting RequestKeyframe.
        now += 10_000;
        attempt.on_feedback(
            &mut ctx,
            now,
            Feedback {
                last_complete_frame_id: 2,
                highest_seen_frame_id: 4,
                host_sent_frame_id: 4,
                frames_complete: 2,
                loss_events: 1,
                shards_received: 12,
                shards_expected: 15,
                srtt_us: 30_000,
                presenting: true,
                ..Feedback::default()
            },
            EcnFeedback::default(),
        );
        assert!(
            ctx.actions
                .contains(&Queued::Action(HostAction::InvalidateAfter {
                    acked_capture_us: captures[1],
                })),
            "expected InvalidateAfter for frame 2 capture_us {}: {:?}",
            captures[1],
            ctx.actions
        );
        assert!(
            !ctx.actions
                .contains(&Queued::Action(HostAction::RequestKeyframe)),
            "FEEDBACK loss must not force a keyframe: {:?}",
            ctx.actions
        );
        ctx.actions.clear();

        // Duplicate loss feedback within the same RTT for the same last_complete_frame_id is throttled.
        now += 5_000;
        attempt.on_feedback(
            &mut ctx,
            now,
            Feedback {
                last_complete_frame_id: 2,
                highest_seen_frame_id: 4,
                host_sent_frame_id: 4,
                frames_complete: 2,
                loss_events: 2,
                shards_received: 13,
                shards_expected: 17,
                srtt_us: 30_000,
                presenting: true,
                ..Feedback::default()
            },
            EcnFeedback::default(),
        );
        assert!(
            !ctx.actions
                .iter()
                .any(|a| matches!(a, Queued::Action(HostAction::InvalidateAfter { .. }))),
            "repeat loss within one RTT should be throttled: {:?}",
            ctx.actions
        );

        // Explicit RECOVER must still emit RequestKeyframe and suppress subsequent InvalidateAfter
        // while awaiting the recovery key frame.
        now += 50_000;
        attempt.on_recover(
            &mut ctx,
            now,
            Recover {
                last_good_frame_id: 2,
                lost_frame_id: 3,
                reason: RecoverReason::FrameLost,
            },
        );
        assert!(
            ctx.actions
                .contains(&Queued::Action(HostAction::RequestKeyframe)),
            "RECOVER must emit RequestKeyframe: {:?}",
            ctx.actions
        );
        ctx.actions.clear();

        attempt.on_feedback(
            &mut ctx,
            now + 50_000,
            Feedback {
                last_complete_frame_id: 2,
                highest_seen_frame_id: 4,
                host_sent_frame_id: 4,
                frames_complete: 2,
                loss_events: 3,
                shards_received: 13,
                shards_expected: 19,
                srtt_us: 30_000,
                presenting: true,
                ..Feedback::default()
            },
            EcnFeedback::default(),
        );
        assert!(
            !ctx.actions
                .iter()
                .any(|a| matches!(a, Queued::Action(HostAction::InvalidateAfter { .. }))),
            "InvalidateAfter must not collide with pending RECOVER keyframe: {:?}",
            ctx.actions
        );
    }

    /// End-to-end host RPI recovery contract:
    /// - A fresh `on_recover` with a known `last_good_frame_id` emits `InvalidateAfter` first (no IDR),
    /// - accepts a non-key `EncodedFrame { key: false, recovery: true }` while `awaiting_key`,
    /// - stamps `FLAG_RECOVERY` (without `FLAG_KEY`) on wire shards,
    /// - and escalates a repeated `on_recover` for the same `last_good_frame_id` to `RequestKeyframe`.
    #[test]
    fn recover_tries_rpi_first_accepts_non_key_recovery_frame_and_escalates_on_repeat() {
        let datagram_size = DATAGRAM_LAN as usize;
        let shard_size = datagram_size - OVERHEAD - SHARD_HEADER_LEN;
        let mut attempt = Attempt::new(AttemptSetup {
            serial: 1,
            offer_id: 1,
            host_conn_id: 1,
            viewer_conn_id: 2,
            keys: EndpointKeys {
                send: Arc::new(PacketKey::new(DmVersion::V2, &[1; 32], &[2; 12])),
                receive: PacketKey::new(DmVersion::V2, &[3; 32], &[4; 12]),
            },
            datagram_size,
            input_accepted: false,
            now: 0,
            listed: Some(Listed {
                addresses: vec![IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 1))],
                cap: datagram_size as u16,
            }),
            limits: Limits::STEP1,
            learned: None,
            reduction: None,
            codec: VideoCodec::Hevc,
            ecn_enabled: false,
            compact_ping: false,
            adaptive_fec: false,
            unpadded_shards: false,
            takes_mic: false,
            is_tailscale: false,
        });
        attempt.validated = Some(SocketAddr::from(([192, 0, 2, 1], 40_000)));
        attempt.consent_at = 0;

        let mut actions: VecDeque<Queued> = VecDeque::new();
        let mut out = EngineOutput::default();
        let mut stats = Counters::default();
        let mut reservoirs = Reservoirs::default();
        let mut layout = Layout::default();
        let mut ctx = Ctx {
            actions: &mut actions,
            out: &mut out,
            stats: &mut stats,
            reservoirs: &mut reservoirs,
            input: None,
            interfaces: None,
            layout: &mut layout,
            mic: None,
        };

        let mut batch = Vec::with_capacity(BURST_SHARDS);
        let captures = [10_000i64, 26_667, 43_333];
        let mut now = 10_000i64;
        for (idx, &capture_us) in captures.iter().enumerate() {
            let encoded = super::super::EncodedFrame {
                data: vec![0x42; 256],
                codec: VideoCodec::Hevc,
                key: idx == 0,
                recovery: false,
                capture_us,
                encoded_us: capture_us + 500,
                width: 1920,
                height: 1080,
            };
            let (id, m, _) = attempt
                .admit(
                    &mut ctx,
                    capture_us + 500,
                    AdmitFrame::build(&encoded, shard_size, 0),
                    false,
                )
                .unwrap()
                .unwrap();
            assert!(attempt.attach_parity(id, vec![0u8; m * shard_size]));
            now = capture_us + 1_000;
            while matches!(
                attempt
                    .next_video_batch(&mut ctx, now, BURST_SHARDS, &mut batch)
                    .unwrap(),
                VideoBatchStep::Batch(_)
            ) {
                now += 1_000;
            }
        }
        ctx.actions.clear();

        // First RECOVER for lost frame 3 with last_good_frame_id == 2 tries InvalidateAfter first.
        now += 10_000;
        attempt.on_recover(
            &mut ctx,
            now,
            Recover {
                last_good_frame_id: 2,
                lost_frame_id: 3,
                reason: RecoverReason::FrameLost,
            },
        );
        assert!(ctx
            .actions
            .contains(&Queued::Action(HostAction::InvalidateAfter {
                acked_capture_us: captures[1],
            })));
        assert!(!ctx
            .actions
            .contains(&Queued::Action(HostAction::RequestKeyframe)));
        assert!(attempt.awaiting_key);
        ctx.actions.clear();

        // Non-key recovery P-frame is admitted while awaiting_key and stamped with FLAG_RECOVERY only.
        let rpi = super::super::EncodedFrame {
            data: vec![0x77; 256],
            codec: VideoCodec::Hevc,
            key: false,
            recovery: true,
            capture_us: 60_000,
            encoded_us: 60_500,
            width: 1920,
            height: 1080,
        };
        let (rpi_id, rpi_m, _) = attempt
            .admit(
                &mut ctx,
                60_500,
                AdmitFrame::build(&rpi, shard_size, 0),
                false,
            )
            .unwrap()
            .expect("non-key recovery frame must be admitted while awaiting RPI");
        assert!(!attempt.awaiting_key);
        assert!(attempt.attach_parity(rpi_id, vec![0u8; rpi_m * shard_size]));
        let step = attempt
            .next_video_batch(&mut ctx, 61_000, BURST_SHARDS, &mut batch)
            .unwrap();
        assert!(matches!(step, VideoBatchStep::Batch(_)));
        assert!(!batch.is_empty());
        assert_eq!(batch[0].shard_header.flags & FLAG_RECOVERY, FLAG_RECOVERY);
        assert_eq!(batch[0].shard_header.flags & FLAG_KEY, 0);

        // Repeated RECOVER for the same already-invalidated last_good_frame_id escalates to IDR.
        attempt.on_recover(
            &mut ctx,
            80_000,
            Recover {
                last_good_frame_id: 2,
                lost_frame_id: 4,
                reason: RecoverReason::FrameLost,
            },
        );
        assert!(ctx
            .actions
            .contains(&Queued::Action(HostAction::RequestKeyframe)));
    }

    /// Below `LOW_PACE_ADMIT_BPS` (12 Mbps), pre-encode admission closes with 1 frame queued so
    /// congested links avoid `KeySource::Drop` IDR cascades.
    #[test]
    fn low_pace_closes_admission_gate_when_one_frame_is_queued() {
        let datagram_size = DATAGRAM_DEFAULT as usize;
        let shard_size = datagram_size - OVERHEAD - SHARD_HEADER_LEN;
        let mut attempt = Attempt::new(AttemptSetup {
            serial: 1,
            offer_id: 1,
            host_conn_id: 1,
            viewer_conn_id: 2,
            keys: EndpointKeys {
                send: Arc::new(PacketKey::new(DmVersion::V2, &[1; 32], &[2; 12])),
                receive: PacketKey::new(DmVersion::V2, &[3; 32], &[4; 12]),
            },
            datagram_size,
            input_accepted: false,
            now: 0,
            listed: Some(Listed {
                addresses: vec![IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 1))],
                cap: datagram_size as u16,
            }),
            limits: Limits::STEP1,
            learned: None,
            reduction: None,
            codec: VideoCodec::Hevc,
            ecn_enabled: false,
            compact_ping: false,
            adaptive_fec: false,
            unpadded_shards: false,
            takes_mic: false,
            is_tailscale: false,
        });
        attempt.validated = Some(SocketAddr::from(([192, 0, 2, 1], 40_000)));
        attempt.pacer.pace_min = QUALITY_PACE_MIN;
        attempt.pacer.pace_bps = 4_000_000;
        assert!(attempt.is_ready(), "empty queue is ready at 4 Mbps");

        let mut actions: VecDeque<Queued> = VecDeque::new();
        let mut out = EngineOutput::default();
        let mut stats = Counters::default();
        let mut reservoirs = Reservoirs::default();
        let mut layout = Layout::default();
        let mut ctx = Ctx {
            actions: &mut actions,
            out: &mut out,
            stats: &mut stats,
            reservoirs: &mut reservoirs,
            input: None,
            interfaces: None,
            layout: &mut layout,
            mic: None,
        };
        let key = super::super::EncodedFrame {
            data: vec![0x42; 256],
            codec: VideoCodec::Hevc,
            key: true,
            recovery: false,
            capture_us: 10_000,
            encoded_us: 10_500,
            width: 1280,
            height: 720,
        };
        let _ = attempt
            .admit(
                &mut ctx,
                10_500,
                AdmitFrame::build(&key, shard_size, 0),
                false,
            )
            .unwrap()
            .expect("first frame admitted");
        assert!(
            !attempt.is_ready(),
            "gate must close at 4 Mbps while 1 frame is still queued/pacing"
        );
    }

    fn v2_hevc_attempt(listed: Option<Listed>) -> Attempt {
        let datagram_size = DATAGRAM_LAN as usize;
        let version = if listed.is_some() {
            DmVersion::V2
        } else {
            DmVersion::V1
        };
        let mut attempt = Attempt::new(AttemptSetup {
            serial: 1,
            offer_id: 1,
            host_conn_id: 1,
            viewer_conn_id: 2,
            keys: EndpointKeys {
                send: Arc::new(PacketKey::new(version, &[1; 32], &[2; 12])),
                receive: PacketKey::new(version, &[3; 32], &[4; 12]),
            },
            datagram_size,
            input_accepted: false,
            now: 0,
            listed,
            limits: Limits::STEP1,
            learned: None,
            reduction: None,
            codec: VideoCodec::Hevc,
            ecn_enabled: false,
            compact_ping: false,
            adaptive_fec: false,
            unpadded_shards: false,
            takes_mic: false,
            is_tailscale: false,
        });
        attempt.validated = Some(SocketAddr::from(([192, 0, 2, 1], 40_000)));
        attempt.consent_at = 0;
        attempt
    }

    /// H11: when a requested IDR is refused during `paused` or queue-full (`refuse_encoded`),
    /// `key_requested` MUST clear so the host can request a replacement IDR instead of freezing.
    #[test]
    fn h11_refused_requested_idr_during_pause_or_queue_full_clears_key_requested() {
        let datagram_size = DATAGRAM_LAN as usize;
        let shard_size = datagram_size - OVERHEAD - SHARD_HEADER_LEN;
        let make_frame = |key: bool, capture_us: i64| super::super::EncodedFrame {
            data: vec![0x42; 256],
            codec: VideoCodec::Hevc,
            key,
            recovery: false,
            capture_us,
            encoded_us: capture_us + 500,
            width: 1920,
            height: 1080,
        };

        // Case 1: requested IDR arrives while consent-paused.
        let mut paused_attempt = v2_hevc_attempt(Some(Listed {
            addresses: vec![IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 1))],
            cap: datagram_size as u16,
        }));
        let mut actions = VecDeque::new();
        let mut out = EngineOutput::default();
        let mut stats = Counters::default();
        let mut reservoirs = Reservoirs::default();
        let mut layout = Layout::default();
        let mut ctx = Ctx {
            actions: &mut actions,
            out: &mut out,
            stats: &mut stats,
            reservoirs: &mut reservoirs,
            input: None,
            interfaces: None,
            layout: &mut layout,
            mic: None,
        };
        paused_attempt.key_requested = true;
        paused_attempt.paused = true;
        assert!(paused_attempt
            .admit(
                &mut ctx,
                10_500,
                AdmitFrame::build(&make_frame(true, 10_000), shard_size, 0),
                false,
            )
            .unwrap()
            .is_none());
        assert!(
            !paused_attempt.key_requested,
            "IDR refused while paused must clear key_requested"
        );

        // Case 2: requested IDR arrives while queue is full (`HOST_UNSENT_FRAMES` queued, none key).
        let mut full_attempt = v2_hevc_attempt(Some(Listed {
            addresses: vec![IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 1))],
            cap: datagram_size as u16,
        }));
        let mut batch = Vec::with_capacity(BURST_SHARDS);
        // Admit and drain initial key frame 1 so P-frames can fill the queue.
        let (id1, m1, _) = full_attempt
            .admit(
                &mut ctx,
                10_500,
                AdmitFrame::build(&make_frame(true, 10_000), shard_size, 0),
                false,
            )
            .unwrap()
            .unwrap();
        assert!(full_attempt.attach_parity(id1, vec![0u8; m1 * shard_size]));
        while matches!(
            full_attempt
                .next_video_batch(&mut ctx, 11_000, BURST_SHARDS, &mut batch)
                .unwrap(),
            VideoBatchStep::Batch(_)
        ) {}
        // Fill queue to HOST_UNSENT_FRAMES (2) with non-key P-frames.
        for i in 1..=HOST_UNSENT_FRAMES {
            let ts = 20_000 + i as i64 * 16_000;
            assert!(full_attempt
                .admit(
                    &mut ctx,
                    ts + 500,
                    AdmitFrame::build(&make_frame(false, ts), shard_size, 0),
                    false,
                )
                .unwrap()
                .is_some());
        }
        ctx.actions.clear();
        full_attempt.key_requested = true;
        // Requested IDR hits queue-full -> must clear key_requested and immediately re-request IDR.
        assert!(full_attempt
            .admit(
                &mut ctx,
                80_500,
                AdmitFrame::build(&make_frame(true, 80_000), shard_size, 0),
                false,
            )
            .unwrap()
            .is_none());
        assert!(
            ctx.actions
                .contains(&Queued::Action(HostAction::RequestKeyframe)),
            "queue-full refusal of requested IDR must re-request a replacement IDR"
        );
        assert!(full_attempt.key_requested);
    }

    /// H12 & M3: a late/crossed `RECOVER(FrameLost)` for `lost < last_recovery_id` must NOT abort
    /// the in-flight/retained non-key `FLAG_RECOVERY` frame or force an IDR, whereas
    /// `RECOVER(DecodeError)` MUST still escalate to full IDR; and Direct v1 (`listed: None`)
    /// must not trigger proactive RPI in `on_feedback`.
    #[test]
    fn h12_late_recover_preserves_inflight_recovery_frame_and_m3_gates_v1_rpi() {
        let datagram_size = DATAGRAM_LAN as usize;
        let shard_size = datagram_size - OVERHEAD - SHARD_HEADER_LEN;
        let mut attempt = v2_hevc_attempt(Some(Listed {
            addresses: vec![IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 1))],
            cap: datagram_size as u16,
        }));
        let mut actions = VecDeque::new();
        let mut out = EngineOutput::default();
        let mut stats = Counters::default();
        let mut reservoirs = Reservoirs::default();
        let mut layout = Layout::default();
        let mut ctx = Ctx {
            actions: &mut actions,
            out: &mut out,
            stats: &mut stats,
            reservoirs: &mut reservoirs,
            input: None,
            interfaces: None,
            layout: &mut layout,
            mic: None,
        };
        let mut batch = Vec::with_capacity(BURST_SHARDS);
        let captures = [10_000i64, 26_667, 43_333];
        for (idx, &capture_us) in captures.iter().enumerate() {
            let encoded = super::super::EncodedFrame {
                data: vec![0x42; 256],
                codec: VideoCodec::Hevc,
                key: idx == 0,
                recovery: false,
                capture_us,
                encoded_us: capture_us + 500,
                width: 1920,
                height: 1080,
            };
            let (id, m, _) = attempt
                .admit(
                    &mut ctx,
                    capture_us + 500,
                    AdmitFrame::build(&encoded, shard_size, 0),
                    false,
                )
                .unwrap()
                .unwrap();
            assert!(attempt.attach_parity(id, vec![0u8; m * shard_size]));
            while matches!(
                attempt
                    .next_video_batch(&mut ctx, capture_us + 1_000, BURST_SHARDS, &mut batch)
                    .unwrap(),
                VideoBatchStep::Batch(_)
            ) {}
        }
        ctx.actions.clear();

        // Proactive RPI triggered by FEEDBACK reporting loss after frame 2.
        attempt.on_feedback(
            &mut ctx,
            50_000,
            Feedback {
                last_complete_frame_id: 2,
                highest_seen_frame_id: 3,
                host_sent_frame_id: 3,
                frames_complete: 2,
                frames_recovered: 0,
                loss_events: 1,
                shards_received: 6,
                shards_expected: 9,
                owd_frame_id: 0,
                owd_us: 0,
                sample_frame_id: 0,
                sample_shards: 0,
                sample_recv_spread_us: 0,
                sample_send_spread_us: 0,
                srtt_us: 20_000,
                presenting: true,
            },
            EcnFeedback::default(),
        );
        assert!(ctx
            .actions
            .contains(&Queued::Action(HostAction::InvalidateAfter {
                acked_capture_us: captures[1],
            })));
        ctx.actions.clear();

        // Encoder emits non-key recovery frame 4 (`last_recovery_id = 4`), still queued/pacing.
        let rpi = super::super::EncodedFrame {
            data: vec![0x77; shard_size * 3],
            codec: VideoCodec::Hevc,
            key: false,
            recovery: true,
            capture_us: 60_000,
            encoded_us: 60_500,
            width: 1920,
            height: 1080,
        };
        let (rpi_id, rpi_m, _) = attempt
            .admit(
                &mut ctx,
                60_500,
                AdmitFrame::build(&rpi, shard_size, 0),
                false,
            )
            .unwrap()
            .expect("RPI recovery frame admitted");
        assert_eq!(rpi_id, 4);
        assert!(attempt.attach_parity(rpi_id, vec![0u8; rpi_m * shard_size]));
        // Start pacing frame 4 (pop 1 shard so it is actively in flight).
        assert!(matches!(
            attempt
                .next_video_batch(&mut ctx, 61_000, 1, &mut batch)
                .unwrap(),
            VideoBatchStep::Batch(_)
        ));
        assert_eq!(attempt.queue.front().map(|f| f.id), Some(4));

        // Late/crossed RECOVER(lost=3 < last_recovery_id=4, FrameLost) must be ignored:
        // mid-pacing frame 4 remains queued and no RequestKeyframe is emitted.
        attempt.on_recover(
            &mut ctx,
            62_000,
            Recover {
                last_good_frame_id: 2,
                lost_frame_id: 3,
                reason: RecoverReason::FrameLost,
            },
        );
        assert_eq!(
            attempt.queue.front().map(|f| f.id),
            Some(4),
            "mid-pacing frame 4 must not be aborted"
        );
        assert!(!ctx
            .actions
            .contains(&Queued::Action(HostAction::RequestKeyframe)));

        // Contrast: RECOVER(lost=3, DecodeError) MUST still force full IDR even with last_recovery_id=4.
        attempt.on_recover(
            &mut ctx,
            63_000,
            Recover {
                last_good_frame_id: 2,
                lost_frame_id: 3,
                reason: RecoverReason::DecodeError,
            },
        );
        assert!(ctx
            .actions
            .contains(&Queued::Action(HostAction::RequestKeyframe)));

        // M3: Direct v1 (`listed: None`) must NOT emit proactive `InvalidateAfter` in `on_feedback`.
        let mut v1 = v2_hevc_attempt(None);
        ctx.actions.clear();
        for (idx, &capture_us) in captures.iter().enumerate() {
            let encoded = super::super::EncodedFrame {
                data: vec![0x42; 256],
                codec: VideoCodec::Hevc,
                key: idx == 0,
                recovery: false,
                capture_us,
                encoded_us: capture_us + 500,
                width: 1920,
                height: 1080,
            };
            let (id, m, _) = v1
                .admit(
                    &mut ctx,
                    capture_us + 500,
                    AdmitFrame::build(&encoded, shard_size, 0),
                    false,
                )
                .unwrap()
                .unwrap();
            assert!(v1.attach_parity(id, vec![0u8; m * shard_size]));
            while matches!(
                v1.next_video_batch(&mut ctx, capture_us + 1_000, BURST_SHARDS, &mut batch)
                    .unwrap(),
                VideoBatchStep::Batch(_)
            ) {}
        }
        ctx.actions.clear();
        v1.on_feedback(
            &mut ctx,
            50_000,
            Feedback {
                last_complete_frame_id: 2,
                highest_seen_frame_id: 3,
                host_sent_frame_id: 3,
                frames_complete: 2,
                frames_recovered: 0,
                loss_events: 1,
                shards_received: 6,
                shards_expected: 9,
                owd_frame_id: 0,
                owd_us: 0,
                sample_frame_id: 0,
                sample_shards: 0,
                sample_recv_spread_us: 0,
                sample_send_spread_us: 0,
                srtt_us: 20_000,
                presenting: true,
            },
            EcnFeedback::default(),
        );
        assert!(
            !ctx.actions
                .iter()
                .any(|q| matches!(q, Queued::Action(HostAction::InvalidateAfter { .. }))),
            "Direct v1 must not trigger proactive RPI in on_feedback"
        );
    }

    /// Item #2 (part 3): negotiated adaptive FEC must refuse `m = 0` at 120 fps / 180 ms RTT where
    /// expected NACK repair cannot fit inside the receiver's frame-retention horizon, while still
    /// allowing `m = 0` on a clean 60 fps / 100 ms RTT link where NACK survives.
    #[test]
    fn adaptive_fec_refuses_zero_parity_when_nack_exceeds_receiver_horizon() {
        let datagram_size = DATAGRAM_DEFAULT as usize;
        let shard_size = datagram_size - OVERHEAD - SHARD_HEADER_LEN;
        let make_attempt = || {
            let mut attempt = Attempt::new(AttemptSetup {
                serial: 1,
                offer_id: 1,
                host_conn_id: 1,
                viewer_conn_id: 2,
                keys: EndpointKeys {
                    send: Arc::new(PacketKey::new(DmVersion::V2, &[1; 32], &[2; 12])),
                    receive: PacketKey::new(DmVersion::V2, &[3; 32], &[4; 12]),
                },
                datagram_size,
                input_accepted: false,
                now: 0,
                listed: Some(Listed {
                    addresses: vec![IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 1))],
                    cap: datagram_size as u16,
                }),
                limits: Limits::STEP1,
                learned: None,
                reduction: None,
                codec: VideoCodec::Hevc,
                ecn_enabled: false,
                compact_ping: false,
                adaptive_fec: true,
                unpadded_shards: false,
                takes_mic: false,
                is_tailscale: false,
            });
            attempt.validated = Some(SocketAddr::from(([192, 0, 2, 1], 40_000)));
            attempt.consent_at = 0;
            attempt
        };

        let run_cadence = |interval_us: i64, srtt_us: u32| -> usize {
            let mut attempt = make_attempt();
            let mut actions = VecDeque::new();
            let mut out = EngineOutput::default();
            let mut stats = Counters::default();
            let mut reservoirs = Reservoirs::default();
            let mut layout = Layout::default();
            let mut ctx = Ctx {
                actions: &mut actions,
                out: &mut out,
                stats: &mut stats,
                reservoirs: &mut reservoirs,
                input: None,
                interfaces: None,
                layout: &mut layout,
                mic: None,
            };
            let mut batch = Vec::with_capacity(BURST_SHARDS);
            let mut now = 10_000i64;
            let mut last_m = usize::MAX;
            for idx in 0..16u32 {
                let encoded = super::super::EncodedFrame {
                    data: vec![0x42; shard_size * 4],
                    codec: VideoCodec::Hevc,
                    key: idx == 0,
                    recovery: false,
                    capture_us: now,
                    encoded_us: now + 500,
                    width: 1920,
                    height: 1080,
                };
                let (id, m, _) = attempt
                    .admit(
                        &mut ctx,
                        now + 500,
                        AdmitFrame::build(&encoded, shard_size, 0),
                        false,
                    )
                    .unwrap()
                    .unwrap();
                last_m = m;
                if m > 0 {
                    assert!(attempt.attach_parity(id, vec![0u8; m * shard_size]));
                }
                while matches!(
                    attempt
                        .next_video_batch(&mut ctx, now + 1_000, BURST_SHARDS, &mut batch)
                        .unwrap(),
                    VideoBatchStep::Batch(_)
                ) {}
                attempt.on_feedback(
                    &mut ctx,
                    now + 1_000,
                    Feedback {
                        last_complete_frame_id: id,
                        highest_seen_frame_id: id,
                        host_sent_frame_id: id,
                        frames_complete: id,
                        shards_received: id * 4,
                        shards_expected: id * 4,
                        srtt_us,
                        presenting: true,
                        ..Feedback::default()
                    },
                    EcnFeedback::default(),
                );
                now += interval_us;
            }
            last_m
        };

        assert!(
            run_cadence(8_333, 180_000) > 0,
            "120 fps @ 180 ms SRTT exceeds receiver retention horizon and must keep protective FEC (m > 0)"
        );
        assert_eq!(
            run_cadence(16_667, 100_000),
            0,
            "clean 60 fps @ 100 ms SRTT fits inside receiver retention horizon and may use m = 0"
        );
    }

    #[test]
    fn mic_audio_enforces_takes_mic_consent_viewer_failed_and_foreign_challenge() {
        let local = IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 1));
        let validated = SocketAddr::from(([192, 0, 2, 10], 40_000));
        let foreign = SocketAddr::from(([192, 0, 2, 20], 40_001));
        let viewer_send_key = PacketKey::new(DmVersion::V2, &[3; 32], &[4; 12]);
        let pn = PnCounter::default();
        let mut attempt = v2_hevc_attempt(Some(Listed {
            addresses: vec![local],
            cap: DATAGRAM_LAN,
        }));
        attempt.local = Some(local);
        attempt.validated = Some(validated);
        attempt.consent_at = 1_000;

        let (mut mic_tx, mut mic_rx) = super::super::mic::mic_channel();
        let mut actions = VecDeque::new();
        let mut out = EngineOutput::default();
        let mut stats = Counters::default();
        let mut reservoirs = Reservoirs::default();
        let mut layout = Layout::default();
        let mut ctx = Ctx {
            actions: &mut actions,
            out: &mut out,
            stats: &mut stats,
            reservoirs: &mut reservoirs,
            input: None,
            interfaces: None,
            layout: &mut layout,
            mic: Some(&mut mic_tx),
        };

        let make_mic = |pn: &PnCounter, fill: u8| {
            let body = [fill; 32];
            let mut pkt = Vec::new();
            seal_packet(
                &viewer_send_key,
                Header {
                    packet_type: MIC_AUDIO,
                    conn_id: 1,
                    pn: pn.next().unwrap(),
                },
                &body,
                body.len(),
                &mut pkt,
            );
            pkt
        };

        // 1. Rejected pre-AEAD when takes_mic == false.
        let mut pkt = make_mic(&pn, 0x11);
        attempt
            .on_datagram(
                &mut ctx,
                2_000,
                Arrival {
                    at: 2_000,
                    heard: 2_000,
                },
                Some(local),
                validated,
                &mut pkt,
            )
            .unwrap();
        assert_eq!(ctx.stats.packets_rejected, 1);
        assert!(mic_rx.pop().is_none());
        assert_eq!(attempt.consent_at, 1_000);

        // 2. Accepted once takes_mic == true: refreshes consent_at, credits received bytes, delivers to ring.
        attempt.set_takes_mic(true);
        let mut pkt = make_mic(&pn, 0x22);
        let pkt_len = pkt.len() as u64;
        attempt
            .on_datagram(
                &mut ctx,
                5_000,
                Arrival {
                    at: 4_900,
                    heard: 4_800,
                },
                Some(local),
                validated,
                &mut pkt,
            )
            .unwrap();
        assert_eq!(attempt.consent_at, 4_800);
        assert_eq!(attempt.received.total(5_000), pkt_len);
        assert!(ctx.out.wake_mic);
        let got = mic_rx.pop().expect("mic packet delivered");
        assert_eq!(got.arrival_us, 4_900);
        assert_eq!(got.as_bytes(), &[0x22; 32]);

        // 3. Foreign source triggers rate-limited CHALLENGE and delivers nothing.
        ctx.out.datagrams.clear();
        ctx.out.wake_mic = false;
        let mut pkt = make_mic(&pn, 0x33);
        attempt
            .on_datagram(
                &mut ctx,
                6_000,
                Arrival {
                    at: 6_000,
                    heard: 6_000,
                },
                Some(local),
                foreign,
                &mut pkt,
            )
            .unwrap();
        assert_eq!(ctx.out.datagrams.len(), 1);
        assert_eq!(ctx.out.datagrams[0].destination, foreign);
        assert_eq!(ctx.out.datagrams[0].bytes[1], CHALLENGE);
        assert!(mic_rx.pop().is_none());

        // 4. Dropped when viewer_failed is set.
        attempt.viewer_failed = Some((Reason::NoVideo, 100_000));
        let mut pkt = make_mic(&pn, 0x44);
        attempt
            .on_datagram(
                &mut ctx,
                7_000,
                Arrival {
                    at: 7_000,
                    heard: 7_000,
                },
                Some(local),
                validated,
                &mut pkt,
            )
            .unwrap();
        assert!(mic_rx.pop().is_none());
    }
}
