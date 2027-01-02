//! The host controller's state machine (§3.2, §3.9, §12.2), without sockets or threads. The runtime drives it under
//! one lock; the simulator drives it with a fake clock and link.

use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use ring::rand::SystemRandom;
use zeroize::Zeroizing;

use super::attempt::{
    AdmitFrame, Admitted, Arrival, Attempt, AttemptSetup, Layout, Learned, Listed, PendingShard,
    VideoBatchStep, VideoStep,
};
use super::mic::{mic_channel, MicReceiver, MicSender};
use super::quality::{Capture, Inputs, QualityPolicy};
use super::{AudioSendError, BottleneckCut, HostAction, HostInputSink, HostStats, Summary};
use crate::addr::{is_valid_target, Interfaces};
use crate::codec::{choose_codec_for_link, CodecPreference, CodecSet, VideoCodec};
use crate::consts::*;
use crate::control::*;
use crate::crypto::{
    agree, derive_keys, derive_keys_v2, random_nonzero_u32, EndpointKeys, Ephemeral,
};
use crate::net::SendReport;
use crate::rdxi;
use crate::reason::Reason;
use crate::stats::Reservoir;
use crate::v2::{
    paths, BindingError, DmVersion, GrantError, PathEntry, PathsError, GRANT_BODY_LEN,
};

/// The lengths an AUDIO body may have: its packet's less the clear header and the tag.
const AUDIO_BODY: std::ops::RangeInclusive<usize> =
    crate::v2::AUDIO_PACKET_MIN_LEN - OVERHEAD..=crate::v2::AUDIO_PACKET_MAX_LEN - OVERHEAD;

/// A datagram for the attempt with `serial`, not to be sent before `not_before`.
#[derive(Clone)]
pub(crate) struct Outgoing {
    pub serial: u64,
    /// Version 2: the listener it leaves from, so a reply carries the address its packet was sent to. None is
    /// the one listener of a version 1 attempt.
    pub local: Option<IpAddr>,
    pub destination: SocketAddr,
    pub bytes: Vec<u8>,
    pub not_before: i64,
}

/// What it is and how long, never where from or where to: an address goes to no log.
impl std::fmt::Debug for Outgoing {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let packet_type = self.bytes.get(1).copied().unwrap_or(0);
        write!(
            out,
            "Outgoing(attempt {}, type {packet_type:#04x}, {} bytes)",
            self.serial,
            self.bytes.len()
        )
    }
}

/// The action queue: host actions, and the point at which the runtime closes the stopped attempt's socket and
/// joins its threads (§12.2: before the DM_HOST_STATE stopped that follows it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Queued {
    Action(HostAction),
    Join(u64),
}

#[derive(Default)]
pub(crate) struct EngineOutput {
    pub datagrams: Vec<Outgoing>,
    /// FrameSink::ready turned true (§7.4): the runtime calls HostConfig::admission.
    pub admission_opened: bool,
    /// Video may be sendable now: the runtime wakes the send thread.
    pub wake_sender: bool,
    /// The attempt with this serial validated this source (§6.2, §6.3), on this listener when it has several: a
    /// macOS runtime connects a socket to it.
    pub validated: Option<(u64, Option<IpAddr>, SocketAddr)>,
    /// Version 2: the host sent a newer list, and the attempt with this serial is from now on reachable on
    /// exactly these addresses. The runtime closes its listeners on every other address and binds the ones it
    /// lacks.
    pub relisted: Option<(u64, Vec<IpAddr>)>,
    /// Direct v2 ECN: enable (`true`, after validation) or disable (`false`, blackhole protection on
    /// consent pause with zero feedback) outgoing ECT(1) marking on the attempt's video socket.
    pub ecn_mark: Option<(u64, Option<IpAddr>, bool)>,
    /// One or more MIC_AUDIO packets were pushed into the lock-free receiver queue.
    pub wake_mic: bool,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct Counters {
    pub attempts: u64,
    pub validated: u64,
    pub frames: u64,
    pub reencodes: u64,
    pub key_frames: u64,
    pub forced_key_frames: u64,
    pub recover_keys: [u64; 5],
    pub unpause_keys: u64,
    pub consent_pauses: u64,
    pub drop_keys: u64,
    pub start_keys: u64,
    pub oversize_keys: u64,
    pub bottleneck_cuts: u64,
    pub bottlenecks: VecDeque<BottleneckCut>,
    pub recover_requests: u64,
    pub host_drops: u64,
    pub loss_events: u64,
    pub recovered_frames: u64,
    pub bytes: u64,
    pub parity_bytes: u64,
    pub nacks: u64,
    pub nack_unheld: u64,
    pub retx_shards: u64,
    pub send_errors: u64,
    pub input_items: u64,
    pub input_backpressure: u64,
    pub input_lane_offs: u64,
    pub failures: u64,
    pub packets_rejected: u64,
    /// Validated attempts the viewer ended with `superseded`.
    pub upgrades: u64,
    /// The class code of the newest validated version 2 attempt's address.
    pub path_class: u8,
    /// AUDIO sealed, and their packet bytes; of those, the ones no socket took, and theirs; and the sends refused
    /// before a seal for an attempt that could not take them (the Direct audio design, §4.5).
    pub audio_sealed: u64,
    pub audio_sealed_bytes: u64,
    pub audio_unsent: u64,
    pub audio_unsent_bytes: u64,
    pub audio_refused: u64,
    /// Direct v2 ECN totals echoed from FEEDBACK and ECN-driven bitrate reductions.
    pub ecn_ect1: u64,
    pub ecn_ce: u64,
    pub ecn_decreases: u64,
    /// Direct v2 viewer-to-host MIC_AUDIO (0x31) totals.
    pub mic_packets: u64,
    pub mic_bytes: u64,
    pub mic_dropped: u64,
    pub mtu_step_downs: u64,
}

pub(crate) struct Reservoirs {
    pub capture_to_encoded: Reservoir,
    pub queue: Reservoir,
    pub send: Reservoir,
    pub rtt: Reservoir,
}

impl Default for Reservoirs {
    fn default() -> Self {
        Self {
            capture_to_encoded: Reservoir::new(1024),
            queue: Reservoir::new(1024),
            send: Reservoir::new(1024),
            rtt: Reservoir::new(1024),
        }
    }
}

/// What an attempt method may touch outside the attempt.
pub(crate) struct Ctx<'a> {
    pub actions: &'a mut VecDeque<Queued>,
    pub out: &'a mut EngineOutput,
    pub stats: &'a mut Counters,
    pub reservoirs: &'a mut Reservoirs,
    pub input: Option<&'a dyn HostInputSink>,
    /// Which addresses are assigned now, where the caller can say: a version 2 attempt asks before it validates
    /// a source, and validates none without an answer.
    pub interfaces: Option<&'a dyn Interfaces>,
    /// The layout generation of admitted frames (§5.10), mutated only after admission succeeds.
    pub layout: &'a mut Layout,
    /// Lock-free producer end of the host's MIC_AUDIO receiver queue.
    pub mic: Option<&'a mut MicSender>,
}

impl Ctx<'_> {
    pub fn action(&mut self, action: HostAction) {
        self.actions.push_back(Queued::Action(action));
    }
}

/// The bottleneck cuts HostStats keeps (§13.1).
const BOTTLENECKS_KEPT: usize = 16;

impl Counters {
    pub fn record_cut(&mut self, cut: BottleneckCut) {
        self.bottleneck_cuts += 1;
        if self.bottlenecks.len() == BOTTLENECKS_KEPT {
            self.bottlenecks.pop_front();
        }
        self.bottlenecks.push_back(cut);
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct EngineConfig {
    pub enabled: bool,
    pub allow_loopback: bool,
    /// The codecs the host's encoder has.
    pub encoders: CodecSet,
}

/// An offer that passed checks 1-4 of §3.9; the runtime binds and then calls `complete_offer`.
pub(crate) struct PendingOffer {
    /// What the runtime binds: the offer's target (version 1), or every address of the newest list the host
    /// sent that is still assigned (version 2), each of which gets a listener on one port.
    pub targets: Vec<IpAddr>,
    offer_id: u32,
    viewer_conn_id: u32,
    want_input: bool,
    max_datagram: u16,
    /// The codec the answer names (§3.4).
    codec: VideoCodec,
    offer_bytes: [u8; DM_OFFER_LEN],
    host_public: [u8; 32],
    shared: Zeroizing<[u8; 32]>,
    /// Version 2 only: what the attempt's keys are bound to beside the two messages.
    bound: Option<Bound>,
}

impl PendingOffer {
    /// A version 2 offer: one listener per address of `targets`, not one for a target the viewer named.
    pub fn is_listed(&self) -> bool {
        self.bound.is_some()
    }
}

/// The session's binding and the address list as they were when the offer was accepted: the list the host had
/// SENT by then, which is the one the viewer holds when the answer reaches it. A list sent later belongs to the
/// next attempt's keys.
struct Bound {
    binding: Zeroizing<[u8; 32]>,
    paths: Vec<u8>,
    addresses: Vec<IpAddr>,
}

pub(crate) enum ControlOutcome {
    Done,
    Bind(Box<PendingOffer>),
}

/// One address list, with its DM_PATHS bytes.
struct Listing {
    addresses: Vec<IpAddr>,
    /// The class code of each address, in the list's order.
    classes: Vec<u8>,
    bytes: Vec<u8>,
}

/// Version 2: the session's address lists. Two are kept apart on purpose. The viewer's keys are bound to the
/// list it received, so an accepted offer is bound to `sent` and never to `waiting`: a list the host holds
/// but has not sent yet is a list the viewer does not have.
#[derive(Default)]
struct OfferedPaths {
    /// The newest list queued for the viewer, and when.
    sent: Option<(Listing, i64)>,
    /// A newer list that waits out PATHS_SEND_SPACING.
    waiting: Option<Listing>,
}

/// The session's offer budget (§3.9, §6.5): version 1 offers 2 s apart from a bucket of 8 refilled at 1 per
/// 60 s, version 2 offers 100 ms apart from a bucket of 12 refilled at 1 per 5 s.
#[derive(Debug)]
struct OfferBudget {
    spacing: i64,
    bucket: u32,
    refill: i64,
    tokens: f64,
    refilled_at: Option<i64>,
    last_accepted: Option<i64>,
}

impl OfferBudget {
    fn of(version: DmVersion) -> Self {
        let (spacing, bucket, refill) = match version {
            DmVersion::V1 => (OFFER_SPACING, OFFER_BUCKET, OFFER_REFILL),
            DmVersion::V2 => (OFFER_SPACING_V2, OFFER_BUCKET_V2, OFFER_REFILL_V2),
        };
        Self {
            spacing,
            bucket,
            refill,
            tokens: bucket as f64,
            refilled_at: None,
            last_accepted: None,
        }
    }

    fn refill(&mut self, now: i64) {
        let at = *self.refilled_at.get_or_insert(now);
        self.tokens =
            (self.tokens + (now - at) as f64 / self.refill as f64).min(self.bucket as f64);
        self.refilled_at = Some(now);
    }

    fn allows(&mut self, now: i64) -> bool {
        self.refill(now);
        self.last_accepted.is_none_or(|at| now - at >= self.spacing) && self.tokens >= 1.0
    }

    fn consume(&mut self, now: i64) {
        self.refill(now);
        self.tokens -= 1.0;
        self.last_accepted = Some(now);
    }
}

pub(crate) struct HostEngine {
    /// The one Direct version this controller speaks. An offer of the other is answered `unsupported`.
    version: DmVersion,
    /// Version 2: the binding of the admitted connection. None starts no attempt.
    binding: Option<Zeroizing<[u8; 32]>>,
    /// Version 2: the address lists of the session.
    paths: OfferedPaths,
    config: EngineConfig,
    input: Option<Arc<dyn HostInputSink>>,
    off: bool,
    allowed: Vec<IpAddr>,
    offers: OfferBudget,
    current_offer_id: Option<u32>,
    attempt: Option<Attempt>,
    /// What the newest validated attempt of a `quality` session learned of its path as it ended.
    learned: Option<Learned>,
    /// Version 2: the highest epoch an attempt that has ended was granted. No later attempt is granted it.
    ended_epoch: u64,
    next_serial: u64,
    actions: VecDeque<Queued>,
    pub out: EngineOutput,
    counters: Counters,
    reservoirs: Reservoirs,
    presenting_ms: u64,
    constrained_ms: u64,
    last_reason: Reason,
    last_bitrate: (u32, u8, u64),
    last_datagram_size: u32,
    /// The codec of the newest accepted offer.
    last_codec: Option<VideoCodec>,
    ready: bool,
    random: SystemRandom,
    /// The quality policy: idle until the session settles `quality` (`enable_quality`).
    quality: QualityPolicy,
    /// Version 2: the session settled `audio`, so AUDIO may be sealed (`enable_audio`).
    audio: bool,
    /// Version 2: the session settled `ecn`, so validated video sockets mark ECT(1) and FEEDBACK
    /// carries ECN counts (`enable_ecn`).
    ecn_enabled: bool,
    /// Version 2: negotiated compact PING/PONG (strict PONG_len <= PING_len + periodic full-MTU PMTUD).
    compact_ping: bool,
    /// Version 2: negotiated adaptive zero/low FEC on 0%-loss NACK paths.
    adaptive_fec: bool,
    /// Version 2: negotiated unpadded single/last data shard.
    unpadded_shards: bool,
    /// Version 2: negotiated 20 ms low-data Opus mode for metered/low-rate links.
    audio_low_data: bool,
    /// Version 2: host accepts viewer-to-host MIC_AUDIO (0x31) datagrams (set once MIC_STATE::Active).
    takes_mic: bool,
    /// Producer end of the bounded lock-free MIC_AUDIO receiver queue.
    mic_tx: MicSender,
    /// Consumer end of the MIC_AUDIO queue until taken by the host's mic receiver thread.
    mic_rx: Option<MicReceiver>,
    /// The layout generation of admitted frames (§5.10).
    layout: Layout,
}

const ALLOWED_TARGETS_MAX: usize = 64;

impl HostEngine {
    /// A version 1 engine.
    pub fn new(config: EngineConfig, input: Option<Arc<dyn HostInputSink>>) -> Self {
        Self::speaking(DmVersion::V1, config, input)
    }

    /// A version 2 engine, for a session without a WebRTC peer.
    pub fn standalone(config: EngineConfig, input: Option<Arc<dyn HostInputSink>>) -> Self {
        Self::speaking(DmVersion::V2, config, input)
    }

    /// An engine speaks one version for as long as it lives; nothing changes `version` afterwards.
    fn speaking(
        version: DmVersion,
        config: EngineConfig,
        input: Option<Arc<dyn HostInputSink>>,
    ) -> Self {
        let (mic_tx, mic_rx) = mic_channel();
        Self {
            version,
            binding: None,
            paths: OfferedPaths::default(),
            config,
            input,
            off: false,
            allowed: Vec::new(),
            offers: OfferBudget::of(version),
            current_offer_id: None,
            attempt: None,
            learned: None,
            ended_epoch: 0,
            next_serial: 1,
            actions: VecDeque::new(),
            out: EngineOutput::default(),
            counters: Counters::default(),
            reservoirs: Reservoirs::default(),
            presenting_ms: 0,
            constrained_ms: 0,
            last_reason: Reason::None,
            last_bitrate: (BITRATE_START, MAX_QP, PACE_START),
            last_datagram_size: 0,
            last_codec: None,
            ready: false,
            random: SystemRandom::new(),
            quality: QualityPolicy::default(),
            audio: false,
            ecn_enabled: false,
            compact_ping: false,
            adaptive_fec: false,
            unpadded_shards: false,
            audio_low_data: false,
            takes_mic: false,
            mic_tx,
            mic_rx: Some(mic_rx),
            layout: Layout::default(),
        }
    }

    /// The session settled `audio` (the Direct audio design, §4.3). A version 1 engine seals no AUDIO, so it
    /// stays as it was.
    pub fn enable_audio(&mut self) {
        self.audio = self.version == DmVersion::V2;
    }

    /// The session settled `ecn` (Direct v2 RFC 9331 L4S). A version 1 engine ignores this call.
    pub fn enable_ecn(&mut self) {
        self.ecn_enabled = self.version == DmVersion::V2;
    }

    /// Direct v2: negotiated compact PING/PONG (~64 B with strict `PONG_len <= PING_len`).
    pub fn enable_compact_ping(&mut self) {
        self.compact_ping = self.version == DmVersion::V2;
    }

    /// Direct v2: negotiated adaptive low/zero FEC on 0%-loss NACK paths.
    pub fn enable_adaptive_fec(&mut self) {
        self.adaptive_fec = self.version == DmVersion::V2;
    }

    /// Direct v2: negotiated unpadded single/last data shard on VIDEO / VIDEO_RETX.
    pub fn enable_unpadded_shards(&mut self) {
        self.unpadded_shards = self.version == DmVersion::V2;
    }

    /// Direct v2: negotiated 20 ms low-data Opus audio mode for metered/low-rate links.
    pub fn enable_audio_low_data(&mut self) {
        self.audio_low_data = self.version == DmVersion::V2;
    }

    pub fn audio_low_data_enabled(&self) -> bool {
        self.audio_low_data
    }

    /// Direct v2: enables or disables accepting `0x31` MIC_AUDIO datagrams. Ignored on version 1.
    pub fn set_takes_mic(&mut self, takes: bool) {
        self.takes_mic = takes && self.version == DmVersion::V2;
        if let Some(attempt) = self.attempt.as_mut() {
            attempt.set_takes_mic(self.takes_mic);
        }
    }

    pub fn takes_mic(&self) -> bool {
        self.takes_mic
    }

    pub fn take_mic_receiver(&mut self) -> Option<MicReceiver> {
        self.mic_rx.take()
    }

    /// Pre-FEC shard loss level (`p_level`) of the active attempt, or `0.0` when idle.
    pub fn audio_loss_level(&self, now: i64) -> f64 {
        self.attempt
            .as_ref()
            .map_or(0.0, |attempt| attempt.p_level(now))
    }

    /// The attempt AUDIO may go to now: the live one, validated and not consent-paused, of a session that
    /// settled `audio`.
    pub fn audio_attempt(&self, now: i64) -> Option<u64> {
        let attempt = self.attempt.as_ref().filter(|_| self.audio)?;
        attempt.takes_audio(now).then_some(attempt.serial)
    }

    /// One AUDIO with `body` for attempt `serial`, to be sent at once by the caller (the Direct audio design,
    /// §4.5). Refused, and nothing sealed, when it may not go now.
    pub fn send_audio(
        &mut self,
        now: i64,
        serial: u64,
        body: &[u8],
    ) -> Result<Outgoing, AudioSendError> {
        if !self.audio {
            return Err(AudioSendError::Unsupported);
        }
        if !AUDIO_BODY.contains(&body.len()) {
            return Err(AudioSendError::Malformed);
        }
        let sealed = self
            .with_attempt(now, Some(serial), |attempt, _| {
                attempt.seal_audio(now, body)
            })
            .unwrap_or(Err(AudioSendError::Stale));
        match &sealed {
            Ok(outgoing) => {
                self.counters.audio_sealed += 1;
                self.counters.audio_sealed_bytes += outgoing.bytes.len() as u64;
            }
            Err(_) => self.counters.audio_refused += 1,
        }
        sealed
    }

    /// A sealed AUDIO of `bytes` that no socket took.
    pub fn audio_unsent(&mut self, bytes: usize) {
        self.counters.audio_unsent += 1;
        self.counters.audio_unsent_bytes += bytes as u64;
    }

    /// The session settled `quality` ("Negotiation"): the policy runs from here, and the transport takes a
    /// `quality` session's bounds, the running attempt's included.
    pub fn enable_quality(&mut self, now: i64) {
        self.quality.enable();
        self.quality_step(now);
    }

    /// The newest QUALITY_REQUEST. Kept, and applied once the session settled `quality`.
    pub fn set_quality(&mut self, now: i64, request: rdx_input::quality::Request) {
        self.quality.request(request, now);
        self.quality_step(now);
    }

    pub fn set_host_tailscale_route(
        &mut self,
        now: i64,
        route: Option<rdx_input::quality::TailscaleRoute>,
    ) {
        self.quality.set_host_tailscale_route(route);
        self.quality_step(now);
    }

    /// The capture the owner applied.
    pub fn set_capture(&mut self, now: i64, capture: Capture) {
        self.quality.set_capture(now, capture);
        self.quality_step(now);
    }

    /// Whether the session settled `audio` and the host shares sound.
    pub fn set_audio(&mut self, now: i64, shared: bool) {
        self.quality.set_audio(shared);
        self.quality_step(now);
    }

    /// The Direct encoder's counts since it was made.
    pub fn encoder_load(&mut self, now: i64, submitted: u64, replaced_pending: u64) {
        self.quality.encoder_load(now, submitted, replaced_pending);
    }

    /// One policy evaluation: the bounds reach the attempt, and its SetBitrate is queued, before the policy's
    /// own actions, so a size change's quantiser cap is in force before the owner applies the size.
    fn quality_step(&mut self, now: i64) {
        if !self.quality.is_enabled() {
            return;
        }
        let live = self
            .attempt
            .as_mut()
            .filter(|attempt| attempt.capture_started)
            .map(|attempt| attempt.quality_live(now));
        let inputs = Inputs {
            now_us: now,
            changed_captures: self.counters.frames - self.counters.reencodes,
            path_class: self.counters.path_class,
            live,
        };
        self.quality.evaluate(&inputs);
        let limits = self.quality.limits();
        let is_switch = self.quality.take_switch();
        let reduction = self.quality.reduction();
        let (mut ctx, attempt) = self.split();
        if let Some(attempt) = attempt {
            attempt.set_limits(&mut ctx, now, limits, is_switch);
            attempt.set_reduction(reduction);
        }
        while let Some(action) = self.quality.poll() {
            self.actions.push_back(Queued::Action(action));
        }
    }

    pub fn set_allow_loopback(&mut self, allow: bool) {
        self.config.allow_loopback = allow;
    }

    pub fn allow_target(&mut self, address: IpAddr) {
        if !self.allowed.contains(&address) && self.allowed.len() < ALLOWED_TARGETS_MAX {
            self.allowed.push(address);
        }
    }

    /// The binding of the admitted connection this controller serves, once. Every version 2 attempt's keys
    /// are bound to it, and without it no attempt starts.
    pub fn set_binding(&mut self, binding: [u8; 32]) -> Result<(), BindingError> {
        if self.version != DmVersion::V2 {
            return Err(BindingError::Unsupported);
        }
        if self.binding.is_some() {
            return Err(BindingError::AlreadySet);
        }
        self.binding = Some(Zeroizing::new(binding));
        Ok(())
    }

    /// The addresses this session's media may use ("Media path without ICE"). The list is checked and encoded
    /// here, by the rules the viewer reads it by, and goes out as DM_PATHS: at once when it is the session's
    /// first, otherwise no sooner than PATHS_SEND_SPACING after the last one (`send_paths`). Setting the list
    /// that is already sent drops a list that was waiting.
    ///
    /// What the new list withdraws is withdrawn now, whenever the list itself goes out (`reachable`).
    pub fn set_paths(&mut self, now: i64, entries: &[PathEntry]) -> Result<(), PathsError> {
        if self.version != DmVersion::V2 {
            return Err(PathsError::Unsupported);
        }
        let bytes = paths::encode(entries, self.config.allow_loopback)?;
        let is_sent = matches!(&self.paths.sent, Some((sent, _)) if sent.bytes == bytes);
        self.paths.waiting = (!is_sent).then(|| Listing {
            addresses: entries.iter().map(|entry| entry.address).collect(),
            classes: entries.iter().map(|entry| entry.class.code()).collect(),
            bytes,
        });
        self.send_paths(now);
        self.hold_attempt_to_list(now);
        Ok(())
    }

    /// Queues a waiting list as DM_PATHS once it is due. From that moment it is the list the host has sent: the
    /// next accepted offer's keys are bound to it, and its additions become addresses the host listens on.
    ///
    /// Only the controller's owner calls this, never a protocol thread: an offer is accepted in one call and
    /// its DM_ANSWER queued in another, and a list queued between the two would reach the viewer before the
    /// answer although the attempt's keys are bound to the list before it.
    pub fn send_paths(&mut self, now: i64) {
        if self.paths_due().is_some_and(|at| at > now) {
            return;
        }
        let Some(listing) = self.paths.waiting.take() else {
            return;
        };
        self.actions
            .push_back(Queued::Action(HostAction::SendControl(
                listing.bytes.clone(),
            )));
        self.paths.sent = Some((listing, now));
        self.hold_attempt_to_list(now);
    }

    /// The addresses the host may bind and answer on now: those of the list it sent that a newer list, set
    /// and still waiting to go out, does not withdraw. The two ways a list changes take effect at different
    /// times on purpose. A withdrawal counts from the moment it is set, so the host never goes on answering
    /// on an address its owner has taken out, however long the list waits. An addition counts only once its
    /// list went out: the viewer cannot use an address it has not been told.
    fn reachable(&self) -> Vec<IpAddr> {
        let Some((sent, _)) = &self.paths.sent else {
            return Vec::new();
        };
        let is_kept = |address: &IpAddr| {
            let waiting = self.paths.waiting.as_ref();
            waiting.is_none_or(|waiting| waiting.addresses.contains(address))
        };
        sent.addresses.iter().copied().filter(is_kept).collect()
    }

    /// Holds a running attempt to the addresses the host may answer on now. The runtime closes its listeners
    /// on every other address, and an attempt whose own local address is no longer among them stops with
    /// `superseded`.
    fn hold_attempt_to_list(&mut self, now: i64) {
        let reachable = self.reachable();
        let live = self
            .attempt
            .as_mut()
            .filter(|attempt| attempt.listed().is_some())
            .map(|attempt| (attempt.serial, attempt.relist(&reachable)));
        match live {
            Some((serial, true)) => self.out.relisted = Some((serial, reachable)),
            Some((_, false)) => self.stop_attempt(now, Reason::Superseded, true, true),
            None => {}
        }
    }

    /// When a waiting list may go out, for the owner's deadline. None when none waits.
    pub fn paths_due(&self) -> Option<i64> {
        self.paths.waiting.as_ref()?;
        Some(
            self.paths
                .sent
                .as_ref()
                .map_or(i64::MIN, |(_, at)| at + PATHS_SEND_SPACING),
        )
    }

    fn answer(&mut self, answer: DmAnswer) {
        self.actions
            .push_back(Queued::Action(HostAction::SendControl(
                answer.encode().to_vec(),
            )));
    }

    fn refuse(&mut self, offer_id: u32, status: AnswerStatus) {
        self.answer(DmAnswer::refused(offer_id, status));
    }

    /// A message for which `is_dm_control` is true (§3.2 host intercept). Never ends the session.
    pub fn control(
        &mut self,
        now: i64,
        message: &[u8],
        interfaces: &dyn Interfaces,
    ) -> ControlOutcome {
        let parsed = match self.version {
            DmVersion::V1 => parse_viewer_message(message),
            DmVersion::V2 => parse_viewer_message_v2(message),
        };
        let outcome = match parsed {
            HostMessage::TurnOff => {
                self.turn_off(now);
                ControlOutcome::Done
            }
            HostMessage::OtherVersion { is_offer, offer_id } => {
                if is_offer {
                    self.refuse(offer_id, AnswerStatus::Unsupported);
                }
                ControlOutcome::Done
            }
            HostMessage::Malformed { is_offer, offer_id } => {
                if is_offer {
                    let status = if self.is_answering() {
                        AnswerStatus::InvalidOffer
                    } else {
                        AnswerStatus::Unsupported
                    };
                    self.refuse(offer_id, status);
                }
                self.turn_off(now);
                ControlOutcome::Done
            }
            HostMessage::Offer(offer) if self.version == DmVersion::V1 => {
                self.offer(now, offer, message, interfaces)
            }
            HostMessage::StandaloneOffer(offer) if self.version == DmVersion::V2 => {
                self.standalone_offer(now, offer, message, interfaces)
            }
            // A parse gives only its own version's offer. Should that ever change, the other version's
            // offer is still never taken.
            HostMessage::Offer(DmOffer { offer_id, .. })
            | HostMessage::StandaloneOffer(DmStandaloneOffer { offer_id, .. }) => {
                self.refuse(offer_id, AnswerStatus::Unsupported);
                ControlOutcome::Done
            }
            HostMessage::State(state) => {
                self.viewer_state(now, state);
                ControlOutcome::Done
            }
        };
        self.refresh_ready(now);
        outcome
    }

    fn is_answering(&self) -> bool {
        self.config.enabled && !self.off
    }

    /// Direct media off for the session (§3.2).
    fn turn_off(&mut self, now: i64) {
        self.off = true;
        self.stop_attempt(now, Reason::InvalidOffer, true, true);
    }

    fn offer(
        &mut self,
        now: i64,
        offer: DmOffer,
        bytes: &[u8],
        interfaces: &dyn Interfaces,
    ) -> ControlOutcome {
        if self.current_offer_id == Some(offer.offer_id) {
            return ControlOutcome::Done;
        }
        let id = offer.offer_id;
        let Some(codec) = self.codec_for(offer.codecs, offer.preference, offer.max_datagram) else {
            self.refuse(id, AnswerStatus::Unsupported);
            return ControlOutcome::Done;
        };
        let datagram_ok = matches!(offer.max_datagram, DATAGRAM_LAN | DATAGRAM_DEFAULT);
        if !is_valid_target(offer.target, self.config.allow_loopback) || !datagram_ok {
            self.refuse(id, AnswerStatus::InvalidOffer);
            return ControlOutcome::Done;
        }
        if !self.offers.allows(now) {
            self.refuse(id, AnswerStatus::RateLimited);
            return ControlOutcome::Done;
        }
        if !self.allowed.contains(&offer.target) || !interfaces.is_assigned(offer.target) {
            self.refuse(id, AnswerStatus::TargetRefused);
            return ControlOutcome::Done;
        }
        let targets = vec![offer.target];
        let offer = DmStandaloneOffer {
            offer_id: id,
            want_input: offer.want_input,
            viewer_conn_id: offer.viewer_conn_id,
            public_key: offer.public_key,
            max_datagram: offer.max_datagram,
            codecs: offer.codecs,
            preference: offer.preference,
        };
        self.agree_and_bind(now, offer, codec, targets, bytes, None)
    }

    /// A version 2 offer (the standalone Direct session design, "Direct version 2: key binding" and "Media path
    /// without ICE"), checked in the order of §3.9. It names no target: the attempt's keys are bound to the
    /// session's binding and to the bytes of the newest list the host SENT, which is the list the viewer has;
    /// one that still waits to be sent is not hashed. The host binds that list's addresses that are still
    /// assigned and that a waiting list has not withdrawn (`reachable`). Fails closed: without a binding the
    /// host is `unsupported`, since it never derives keys that are bound to nothing, and without a sent list,
    /// or with none of its addresses left to bind, it answers `bind_failed`.
    fn standalone_offer(
        &mut self,
        now: i64,
        offer: DmStandaloneOffer,
        bytes: &[u8],
        interfaces: &dyn Interfaces,
    ) -> ControlOutcome {
        if self.current_offer_id == Some(offer.offer_id) {
            return ControlOutcome::Done;
        }
        let id = offer.offer_id;
        let binding = self.binding.clone();
        let codec = self.codec_for(offer.codecs, offer.preference, offer.max_datagram);
        let (Some(binding), Some(codec)) = (binding, codec) else {
            self.refuse(id, AnswerStatus::Unsupported);
            return ControlOutcome::Done;
        };
        if !matches!(offer.max_datagram, DATAGRAM_LAN | DATAGRAM_DEFAULT) {
            self.refuse(id, AnswerStatus::InvalidOffer);
            return ControlOutcome::Done;
        }
        if !self.offers.allows(now) {
            self.refuse(id, AnswerStatus::RateLimited);
            return ControlOutcome::Done;
        }
        // The keys are bound to the list as sent. The listeners are that list's addresses less what a waiting
        // list has withdrawn since, and less what is no longer assigned.
        let addresses = self.reachable();
        let targets: Vec<IpAddr> = addresses
            .iter()
            .copied()
            .filter(|address| interfaces.is_assigned(*address))
            .collect();
        let sent = self.paths.sent.as_ref().map(|(sent, _)| sent.bytes.clone());
        let Some(paths) = sent.filter(|_| !targets.is_empty()) else {
            self.refuse(id, AnswerStatus::BindFailed);
            return ControlOutcome::Done;
        };
        let bound = Bound {
            binding,
            paths,
            addresses,
        };
        self.agree_and_bind(now, offer, codec, targets, bytes, Some(bound))
    }

    /// Whether the path or session history favours a codec with hardware Reference Picture
    /// Invalidation (HEVC over AV1) so packet loss recovers without full IDR cascades.
    fn prefers_rpi_codec(&self, max_datagram: u16) -> bool {
        let non_lan_only = self.paths.sent.as_ref().is_some_and(|(listing, _)| {
            !listing.classes.is_empty()
                && listing
                    .classes
                    .iter()
                    .all(|&code| code >= crate::v2::PathClass::Tailscale.code())
        });
        let learned_constrained = self.last_bitrate.0 < 12_000_000 && self.counters.attempts > 0;
        self.counters.loss_events > 0
            || learned_constrained
            || non_lan_only
            || max_datagram < DATAGRAM_LAN
    }

    /// The codec an answer names: one the offer and the encoder share (§3.4). None when the host is not
    /// answering or they share none, which is `unsupported`.
    fn codec_for(
        &self,
        offered: CodecSet,
        preference: CodecPreference,
        max_datagram: u16,
    ) -> Option<VideoCodec> {
        if !self.is_answering() {
            return None;
        }
        choose_codec_for_link(
            offered,
            self.config.encoders,
            preference,
            self.prefers_rpi_codec(max_datagram),
        )
    }

    /// The last step of an offer of either version: a fresh X25519 key pair and the agreement (§4.1), then the
    /// running attempt stops and the runtime binds `targets`.
    fn agree_and_bind(
        &mut self,
        now: i64,
        offer: DmStandaloneOffer,
        codec: VideoCodec,
        targets: Vec<IpAddr>,
        bytes: &[u8],
        bound: Option<Bound>,
    ) -> ControlOutcome {
        let id = offer.offer_id;
        // The transcript's parts must not run into each other, so the offer enters it at its one length.
        let Ok(offer_bytes) = <[u8; DM_OFFER_LEN]>::try_from(bytes) else {
            self.refuse(id, AnswerStatus::InvalidOffer);
            return ControlOutcome::Done;
        };
        let Some(ephemeral) = Ephemeral::generate(&self.random) else {
            self.refuse(id, AnswerStatus::BindFailed);
            return ControlOutcome::Done;
        };
        let host_public = ephemeral.public;
        let Some(shared) = agree(ephemeral.private, &offer.public_key) else {
            self.refuse(id, AnswerStatus::InvalidOffer);
            return ControlOutcome::Done;
        };
        self.stop_attempt(now, Reason::Superseded, true, true);
        ControlOutcome::Bind(Box::new(PendingOffer {
            targets,
            offer_id: id,
            viewer_conn_id: offer.viewer_conn_id,
            want_input: offer.want_input,
            max_datagram: offer.max_datagram,
            codec,
            offer_bytes,
            host_public,
            shared,
            bound,
        }))
    }

    /// After the bind: DM_ANSWER accepted and a new attempt, or bind_failed. Returns the new attempt's serial.
    pub fn complete_offer(
        &mut self,
        now: i64,
        pending: PendingOffer,
        bound_port: Option<u16>,
    ) -> Option<u64> {
        let offer = &pending;
        let Some(port) = bound_port else {
            self.refuse(offer.offer_id, AnswerStatus::BindFailed);
            return None;
        };
        self.offers.consume(now);
        let datagram_size = offer.max_datagram.min(DATAGRAM_LAN);
        let input_accepted = offer.want_input && self.input.is_some();
        let host_conn_id = random_nonzero_u32(&self.random);
        let answer = DmAnswer {
            offer_id: offer.offer_id,
            status: AnswerStatus::Accepted,
            host_conn_id,
            public_key: pending.host_public,
            udp_port: port,
            datagram_size,
            input_accepted,
            codec: offer.codec.id(),
        };
        let mut answer_bytes = answer.encode();
        mark_version(self.version, &mut answer_bytes);
        let material = match (self.version, &pending.bound) {
            (DmVersion::V1, None) => {
                derive_keys(&pending.shared, &pending.offer_bytes, &answer_bytes)
            }
            (DmVersion::V2, Some(bound)) => derive_keys_v2(
                &pending.shared,
                &bound.binding,
                &bound.paths,
                &pending.offer_bytes,
                &answer_bytes,
            ),
            // An engine makes pending offers of its own version only. Should that ever change, no attempt
            // starts on the other version's key schedule.
            (DmVersion::V1, Some(_)) | (DmVersion::V2, None) => {
                self.refuse(offer.offer_id, AnswerStatus::Unsupported);
                return None;
            }
        };
        let serial = self.next_serial;
        self.next_serial += 1;
        self.attempt = Some(Attempt::new(AttemptSetup {
            serial,
            offer_id: offer.offer_id,
            host_conn_id,
            viewer_conn_id: offer.viewer_conn_id,
            keys: EndpointKeys::host(&material),
            datagram_size: datagram_size as usize,
            input_accepted,
            now,
            listed: pending.bound.as_ref().map(|bound| Listed {
                addresses: bound.addresses.clone(),
                cap: datagram_size,
            }),
            limits: self.quality.limits(),
            learned: self.learned.clone().filter(|_| self.quality.is_enabled()),
            reduction: self.quality.reduction(),
            codec: pending.codec,
            ecn_enabled: self.ecn_enabled,
            compact_ping: self.compact_ping,
            adaptive_fec: self.adaptive_fec,
            unpadded_shards: self.unpadded_shards,
            takes_mic: self.takes_mic,
            is_tailscale: pending.bound.is_none()
                && pending
                    .targets
                    .first()
                    .copied()
                    .is_some_and(crate::addr::is_tailnet),
        }));
        self.last_codec = Some(pending.codec);
        self.current_offer_id = Some(offer.offer_id);
        self.counters.attempts += 1;
        // The viewer derives its keys from the answer it receives, so these very bytes are what is sent.
        self.actions
            .push_back(Queued::Action(HostAction::SendControl(
                answer_bytes.to_vec(),
            )));
        self.refresh_ready(now);
        Some(serial)
    }

    fn viewer_state(&mut self, now: i64, state: DmState) {
        if !self.is_answering() || self.current_offer_id != Some(state.offer_id) {
            return;
        }
        let Some(attempt) = self.attempt.as_mut() else {
            return;
        };
        match state.state {
            ViewerState::Presenting => {
                let (mut ctx, attempt) = self.split();
                if let Some(attempt) = attempt {
                    attempt.on_dm_presenting(&mut ctx, now);
                }
            }
            ViewerState::Failed | ViewerState::Stopped => {
                let reason = match state.reason {
                    Reason::HandshakeTimeout if !attempt.any_hello => Reason::NoHello,
                    // A version 2 viewer says no_hello when none of its addresses answered. HELLOs that did
                    // arrive here make that a handshake that did not complete (§6.2).
                    Reason::NoHello if self.version == DmVersion::V2 && attempt.any_hello => {
                        Reason::HandshakeTimeout
                    }
                    reason => reason,
                };
                // What the viewer measured before it failed is on the media path behind this message, and on a path
                // slower than the session's control it is still on its way: a `quality` session reads it until
                // the viewer's CLOSE, for the next attempt to start from (§7.3).
                if state.state == ViewerState::Failed
                    && self.quality.is_enabled()
                    && attempt.awaits_close()
                {
                    let (mut ctx, attempt) = self.split();
                    if let Some(attempt) = attempt {
                        attempt.await_close(&mut ctx, now, reason);
                    }
                    self.refresh_ready(now);
                    return;
                }
                // The viewer moves to a cheaper address by stopping with `superseded`, and says
                // so by its CLOSE or by this message, whichever the host reads first: the move
                // counts here as it does in `stop_attempt` for the CLOSE. Only a viewer's
                // message is a move; the host's own replacement of an attempt is none.
                let is_viewer_move = self.version == DmVersion::V2
                    && state.state == ViewerState::Stopped
                    && state.reason == Reason::Superseded
                    && attempt.capture_started;
                self.stop_attempt(now, reason, false, true);
                if is_viewer_move {
                    self.counters.upgrades += 1;
                }
            }
            // Version 2 has one lane and no switch (the standalone Direct session design, "GRANT packet"):
            // a lane that failed is the attempt's end, which a viewer reports as `failed`. One that reports
            // the lane alone gets the same end, and nothing arms a lane again.
            ViewerState::InputLaneOff if self.version == DmVersion::V2 => {
                let reason = match state.reason {
                    Reason::InputStalled | Reason::InputLimit => state.reason,
                    _ => Reason::InternalError,
                };
                self.stop_attempt(now, reason, true, true);
            }
            ViewerState::InputLaneOn if self.version == DmVersion::V2 => {}
            ViewerState::InputLaneOff => {
                let last_order = attempt.lane.stop();
                let offer_id = attempt.offer_id;
                self.counters.input_lane_offs += 1;
                let message = DmHostState {
                    offer_id,
                    state: HostState::InputLaneOff,
                    reason: state.reason,
                    input_last_order: last_order,
                };
                self.actions
                    .push_back(Queued::Action(HostAction::SendControl(
                        message.encode().to_vec(),
                    )));
            }
            ViewerState::InputLaneOn => {
                if attempt.lane.rearm() {
                    let message = DmHostState {
                        offer_id: attempt.offer_id,
                        state: HostState::InputLaneOn,
                        reason: Reason::None,
                        input_last_order: 0,
                    };
                    self.actions
                        .push_back(Queued::Action(HostAction::SendControl(
                            message.encode().to_vec(),
                        )));
                }
            }
        }
    }

    fn split(&mut self) -> (Ctx<'_>, Option<&mut Attempt>) {
        let Self {
            attempt,
            actions,
            out,
            counters,
            reservoirs,
            input,
            layout,
            mic_tx,
            ..
        } = self;
        let ctx = Ctx {
            actions,
            out,
            stats: counters,
            reservoirs,
            input: input.as_deref(),
            interfaces: None,
            layout,
            mic: Some(mic_tx),
        };
        (ctx, attempt.as_mut())
    }

    /// Runs `step` on the live attempt with `serial` (any attempt when None); an Err stops it.
    fn with_attempt<R>(
        &mut self,
        now: i64,
        serial: Option<u64>,
        step: impl FnOnce(&mut Attempt, &mut Ctx<'_>) -> Result<R, Reason>,
    ) -> Option<R> {
        self.with_attempt_on(now, serial, None, step)
    }

    /// `with_attempt` for a step that may validate a source: it can ask `interfaces` what is assigned.
    fn with_attempt_on<R>(
        &mut self,
        now: i64,
        serial: Option<u64>,
        interfaces: Option<&dyn Interfaces>,
        step: impl FnOnce(&mut Attempt, &mut Ctx<'_>) -> Result<R, Reason>,
    ) -> Option<R> {
        let validated_before = self.counters.validated;
        let result = {
            let (mut ctx, attempt) = self.split();
            ctx.interfaces = interfaces;
            let attempt =
                attempt.filter(|attempt| serial.is_none_or(|serial| attempt.serial == serial))?;
            step(attempt, &mut ctx)
        };
        if self.counters.validated != validated_before {
            self.note_path_class();
            self.quality_step(now);
        }
        let value = match result {
            Ok(value) => Some(value),
            Err(reason) => {
                let viewer_closed = reason == Reason::ClosedByPeer;
                self.stop_attempt(now, reason, !viewer_closed, true);
                None
            }
        };
        self.refresh_ready(now);
        value
    }

    /// An attempt just validated its source: the class of the address it did so on, for the session's totals.
    /// A version 1 attempt has one address and no class.
    fn note_path_class(&mut self) {
        let Some((_, Some(local), _)) = self.out.validated else {
            return;
        };
        let Some((listing, _)) = &self.paths.sent else {
            return;
        };
        let class = listing
            .addresses
            .iter()
            .position(|address| *address == local)
            .and_then(|index| listing.classes.get(index));
        // An address the newest list left out has no class to name.
        self.counters.path_class = class.copied().unwrap_or(0);
    }

    /// §12.2 last row: stop the lane, resume WebRTC video, stop capture, join, DM_HOST_STATE stopped.
    ///
    /// This is the one place an attempt ends. An attempt that validated a source ends with `StopCapture`,
    /// whatever ended it, and that action is where a version 2 owner revokes its lease.
    fn stop_attempt(&mut self, now: i64, reason: Reason, send_close: bool, send_state: bool) {
        let Some(mut attempt) = self.attempt.take() else {
            return;
        };
        // An attempt the viewer said failed ends with that failure, whatever ended its wait for the CLOSE (§7.3).
        let told = attempt.viewer_failure();
        let reason = told.unwrap_or(reason);
        let last_order = attempt.lane.stop();
        self.ended_epoch = self.ended_epoch.max(attempt.granted_epoch);
        if send_close && told.is_none() && reason != Reason::Superseded {
            let closes = attempt.close_packets(now, reason);
            self.out.datagrams.extend(closes);
        }
        if attempt.webrtc_paused {
            self.actions
                .push_back(Queued::Action(HostAction::ResumeWebrtcVideo));
        }
        if attempt.capture_started {
            self.actions
                .push_back(Queued::Action(HostAction::StopCapture));
        }
        self.actions.push_back(Queued::Join(attempt.serial));
        if send_state {
            let message = DmHostState {
                offer_id: attempt.offer_id,
                state: HostState::Stopped,
                reason,
                input_last_order: last_order,
            };
            self.actions
                .push_back(Queued::Action(HostAction::SendControl(
                    message.encode().to_vec(),
                )));
        }
        let orderly_peer_close = reason == Reason::ClosedByPeer
            && attempt.peer_close_reason.is_some_and(is_orderly_stop);
        if !is_orderly_stop(reason) && !orderly_peer_close {
            self.counters.failures += 1;
        }
        // The viewer moves to a cheaper address by stopping its attempt with `superseded`.
        if self.version == DmVersion::V2
            && orderly_peer_close
            && attempt.capture_started
            && attempt.peer_close_reason == Some(Reason::Superseded)
        {
            self.counters.upgrades += 1;
        }
        self.last_reason = reason;
        if let Some(since) = attempt.presenting_since {
            self.presenting_ms += ((now - since).max(0) / MS) as u64;
        }
        self.constrained_ms += attempt.constrained_ms(now);
        // Step 1's attempts start fresh (quality controls §1); one that never validated learned nothing.
        if self.quality.is_enabled() {
            if let Some(learned) = attempt.learned(now) {
                self.learned = Some(learned);
            }
        }
        self.last_bitrate = (
            attempt.bitrate_bps(),
            attempt.max_qp(now),
            attempt.pace_bps(),
        );
        if attempt.is_sized() {
            self.last_datagram_size = attempt.datagram_size as u32;
        }
        self.refresh_ready(now);
    }

    /// A datagram a runtime read at `now`, with its two arrival times. `local` is the listener it reached:
    /// None for the one listener of a version 1 attempt, and the address of a version 2 attempt's listener,
    /// which must know which of its listeners a datagram reached. `interfaces` tells whether that address is
    /// still assigned, which a version 2 attempt asks before it validates a source.
    #[allow(clippy::too_many_arguments)]
    pub fn on_received(
        &mut self,
        now: i64,
        arrival: Arrival,
        serial: u64,
        local: Option<IpAddr>,
        source: SocketAddr,
        bytes: &mut [u8],
        interfaces: &dyn Interfaces,
    ) {
        let evaluations = self.feedback_evaluations();
        self.with_attempt_on(now, Some(serial), Some(interfaces), |attempt, ctx| {
            attempt.on_datagram(ctx, now, arrival, local, source, bytes)
        });
        if self.feedback_evaluations() != evaluations {
            self.quality_step(now);
        }
    }

    fn feedback_evaluations(&self) -> Option<(u64, u64)> {
        self.attempt
            .as_ref()
            .map(|attempt| (attempt.serial, attempt.feedback_evaluations))
    }

    /// A datagram that arrived at `arrival` on the one listener of a version 1 attempt, handled at `now`, for
    /// the simulator, which has one arrival time for §11.2 and for consent.
    #[cfg(test)]
    pub fn on_datagram(
        &mut self,
        now: i64,
        arrival: i64,
        serial: u64,
        source: SocketAddr,
        bytes: &mut [u8],
    ) {
        let arrival = Arrival {
            at: arrival,
            heard: arrival,
        };
        let evaluations = self.feedback_evaluations();
        self.with_attempt(now, Some(serial), |attempt, ctx| {
            attempt.on_datagram(ctx, now, arrival, None, source, bytes)
        });
        if self.feedback_evaluations() != evaluations {
            self.quality_step(now);
        }
    }

    /// `on_datagram` for a datagram that reached the listener on `local` of a version 2 attempt.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn on_datagram_on(
        &mut self,
        now: i64,
        arrival: i64,
        serial: u64,
        local: IpAddr,
        source: SocketAddr,
        bytes: &mut [u8],
        interfaces: &dyn Interfaces,
    ) {
        let arrival = Arrival {
            at: arrival,
            heard: arrival,
        };
        self.on_received(now, arrival, serial, Some(local), source, bytes, interfaces);
    }

    /// The timers at `now`, for a caller with nothing unread: every datagram that arrived by `now` was handed
    /// over before this call. That is the simulator; a runtime with sockets says how far it has read.
    #[cfg(test)]
    pub fn on_timer(&mut self, now: i64) {
        self.on_timer_heard(now, now);
    }

    /// The timers at `now`, with consent (§6.4) judged at `heard`: the latest instant up to which the caller has
    /// handed over every datagram that had arrived. A runtime runs its timers on two threads, and one of them
    /// may be behind with its reading, so the thread that finds the consent timer due reads what waits first.
    pub fn on_timer_heard(&mut self, now: i64, heard: i64) {
        self.with_attempt(now, None, |attempt, ctx| attempt.on_timer(ctx, now, heard));
        if self.quality.next_due().is_some_and(|at| at <= now) {
            self.quality_step(now);
        }
    }

    /// The live attempt, when its consent timer has something to do at `now`.
    pub fn consent_due(&self, now: i64) -> Option<u64> {
        self.attempt
            .as_ref()
            .filter(|attempt| attempt.is_consent_due(now))
            .map(|attempt| attempt.serial)
    }

    pub fn next_timer(&self) -> Option<i64> {
        let attempt = self.attempt.as_ref().and_then(Attempt::next_timer);
        [attempt, self.quality.next_due()]
            .into_iter()
            .flatten()
            .min()
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn next_video(&mut self, now: i64, serial: u64) -> VideoStep {
        self.with_attempt(now, Some(serial), |attempt, ctx| {
            attempt.next_video(ctx, now)
        })
        .unwrap_or(VideoStep::Idle)
    }

    pub fn next_video_batch(
        &mut self,
        now: i64,
        serial: u64,
        out: &mut Vec<PendingShard>,
    ) -> VideoBatchStep {
        self.with_attempt(now, Some(serial), |attempt, ctx| {
            attempt.next_video_batch(ctx, now, MAX_BATCH_SHARDS, out)
        })
        .unwrap_or_else(|| {
            out.clear();
            VideoBatchStep::Idle
        })
    }

    pub fn on_send_report(&mut self, now: i64, serial: u64, report: SendReport, bytes: usize) {
        self.with_attempt(now, Some(serial), |attempt, ctx| {
            attempt.on_send_report(ctx, now, report, bytes)
        });
    }

    /// The live attempt's shard size, for building a blob before `admit`. None while a version 2 attempt has
    /// not validated: its datagram size is its local address's, and a blob built for another size would be
    /// admitted the moment it validates.
    pub fn shard_size(&self) -> Option<(u64, usize)> {
        self.attempt
            .as_ref()
            .filter(|attempt| attempt.is_sized())
            .map(|attempt| (attempt.serial, attempt.shard_size))
    }

    /// As [`Self::shard_size`], plus the layout generation a frame of `(width, height)` would take without
    /// mutating the layout state before admission.
    pub fn shard_size_and_layout(&self, width: u32, height: u32) -> Option<(u64, usize, u16)> {
        let (serial, shard_size) = self.shard_size()?;
        Some((serial, shard_size, self.layout.peek(width, height)))
    }

    pub fn begin_layout(&mut self) -> u16 {
        self.layout.begin()
    }

    #[cfg(test)]
    pub fn admit(&mut self, now: i64, serial: u64, frame: AdmitFrame) -> Option<Admitted> {
        self.with_attempt(now, Some(serial), |attempt, ctx| {
            attempt.admit(ctx, now, frame, false)
        })
        .flatten()
    }

    /// Admits `frame` and commits its layout generation only after every admission check succeeds.
    pub fn admit_with_layout(
        &mut self,
        now: i64,
        serial: u64,
        frame: AdmitFrame,
    ) -> Option<Admitted> {
        self.with_attempt(now, Some(serial), |attempt, ctx| {
            attempt.admit(ctx, now, frame, true)
        })
        .flatten()
    }

    /// admit, FEC and attach in one step, for the simulator.
    #[cfg(test)]
    pub fn submit_now(&mut self, now: i64, frame: &super::EncodedFrame, layout_gen: u16) -> bool {
        let Some((serial, shard_size)) = self.shard_size() else {
            return false;
        };
        let admit = AdmitFrame::build(frame, shard_size, layout_gen);
        let k = admit.k;
        let Some((id, m, blob)) = self.admit(now, serial, admit) else {
            return false;
        };
        let parity = crate::fec::encode_parity(&blob, k, m, shard_size);
        self.attach_parity(serial, id, parity);
        true
    }

    pub fn attach_parity(&mut self, serial: u64, id: u32, parity: Vec<u8>) {
        if let Some(attempt) = self
            .attempt
            .as_mut()
            .filter(|attempt| attempt.serial == serial)
        {
            self.out.wake_sender |= attempt.attach_parity(id, parity);
        }
    }

    /// One GRANT for the live attempt's validated address (the standalone Direct session design, "GRANT
    /// packet"); an Err says why none was sent. The body must be a grant, since a viewer fails its attempt on
    /// any other, and its epoch must be above every epoch an ended attempt was granted: the lease ends with
    /// its attempt, so an owner that did not revoke it at that end sends nothing until it has.
    pub fn send_grant(&mut self, now: i64, grant: [u8; GRANT_BODY_LEN]) -> Result<(), GrantError> {
        if self.version != DmVersion::V2 {
            return Err(GrantError::Unsupported);
        }
        let epoch = rdxi::grant_epoch(&grant).ok_or(GrantError::Malformed)?;
        if epoch <= self.ended_epoch {
            return Err(GrantError::EpochEnded);
        }
        self.with_attempt(now, None, |attempt, ctx| {
            attempt.send_grant(ctx, now, &grant, epoch)
        })
        .unwrap_or(Err(GrantError::NoAttempt))
    }

    /// The attempt stops with encoder_failure. An encoder that failed before it handed the running attempt a frame
    /// of the attempt's codec cannot encode that codec here (it refused the codec, or its session did not open), so
    /// no later answer of the session names it (§3.3) and the viewer's next offer is answered in another codec it
    /// offered rather than failing the same way. H.264, which every host encodes, is never left out.
    pub fn encoder_failed(&mut self, now: i64) {
        let unencoded = self.attempt.as_ref().and_then(Attempt::unencoded_codec);
        if let Some(codec) = unencoded.filter(|codec| *codec != VideoCodec::H264) {
            self.config.encoders = self.config.encoders.without(codec);
        }
        self.stop_attempt(now, Reason::EncoderFailure, true, true);
    }

    /// HostController::stop: the session is ending; no DM_HOST_STATE (§13.1).
    pub fn end_session(&mut self, now: i64) {
        self.off = true;
        self.stop_attempt(now, Reason::SessionEnding, true, false);
    }

    /// The next queued item. Every DM message leaves marked with this controller's version, wherever it was
    /// encoded.
    pub fn pop(&mut self) -> Option<Queued> {
        let mut item = self.actions.pop_front()?;
        if let Queued::Action(HostAction::SendControl(message)) = &mut item {
            mark_version(self.version, message);
        }
        Some(item)
    }

    pub fn has_actions(&self) -> bool {
        !self.actions.is_empty()
    }

    pub fn action_len(&self) -> usize {
        self.actions.len()
    }

    /// A runtime failure (socket, thread) of the attempt with `serial`.
    pub fn fail_attempt(&mut self, now: i64, serial: u64, reason: Reason) {
        if self.live_serial() == Some(serial) {
            self.stop_attempt(now, reason, true, true);
        }
    }

    /// Whether the attempt with `serial` cannot go on without its listener on `local`: the one listener of a
    /// version 1 attempt, or the address a version 2 attempt validated on.
    pub fn is_attempt_local(&self, serial: u64, local: Option<IpAddr>) -> bool {
        self.attempt
            .as_ref()
            .filter(|attempt| attempt.serial == serial)
            .is_some_and(|attempt| attempt.listed().is_none() || attempt.local == local)
    }

    pub fn is_presenting(&self) -> bool {
        self.attempt
            .as_ref()
            .is_some_and(|attempt| attempt.webrtc_paused)
    }

    pub fn is_ready(&self) -> bool {
        self.ready
    }

    pub fn is_send_failing(&self) -> bool {
        self.attempt.as_ref().is_some_and(Attempt::is_send_failing)
    }

    #[cfg(test)]
    pub fn attempt(&self) -> Option<&Attempt> {
        self.attempt.as_ref()
    }

    pub fn live_serial(&self) -> Option<u64> {
        self.attempt.as_ref().map(|attempt| attempt.serial)
    }

    fn refresh_ready(&mut self, now: i64) {
        if let Some(attempt) = self.attempt.as_mut() {
            attempt.note_gate(now);
        }
        let ready = self.attempt.as_ref().is_some_and(Attempt::is_ready);
        if ready && !self.ready {
            self.out.admission_opened = true;
        }
        self.ready = ready;
    }

    pub fn stats(&self, now: i64) -> HostStats {
        let c = &self.counters;
        let live = self.attempt.as_ref();
        let (bitrate_bps, max_qp, pace_bps) = live
            .map(|attempt| {
                (
                    attempt.bitrate_bps(),
                    attempt.max_qp(now),
                    attempt.pace_bps(),
                )
            })
            .unwrap_or(self.last_bitrate);
        let presenting_now = live
            .and_then(|attempt| attempt.presenting_since)
            .map_or(0, |since| ((now - since).max(0) / MS) as u64);
        let summary = |reservoir: &Reservoir| {
            let (count, p50_us, p90_us, max_us) = reservoir.summary();
            Summary {
                count,
                p50_us,
                p90_us,
                max_us,
            }
        };
        HostStats {
            codec: self.last_codec,
            attempts: c.attempts,
            validated: c.validated,
            presenting_ms: self.presenting_ms + presenting_now,
            frames: c.frames,
            reencodes: c.reencodes,
            key_frames: c.key_frames,
            forced_key_frames: c.forced_key_frames,
            recover_keys: c.recover_keys,
            unpause_keys: c.unpause_keys,
            consent_pauses: c.consent_pauses,
            drop_keys: c.drop_keys,
            start_keys: c.start_keys,
            oversize_keys: c.oversize_keys,
            bottleneck_cuts: c.bottleneck_cuts,
            bottlenecks: c.bottlenecks.iter().copied().collect(),
            recover_requests: c.recover_requests,
            host_drops: c.host_drops,
            loss_events: c.loss_events,
            recovered_frames: c.recovered_frames,
            bytes: c.bytes,
            parity_bytes: c.parity_bytes,
            nacks: c.nacks,
            nack_unheld: c.nack_unheld,
            retx_shards: c.retx_shards,
            constrained_ms: self.constrained_ms
                + live.map_or(0, |attempt| attempt.constrained_ms(now)),
            send_errors: c.send_errors,
            input_items: c.input_items,
            input_backpressure: c.input_backpressure,
            input_lane_offs: c.input_lane_offs,
            failures: c.failures,
            last_reason: self.last_reason.code(),
            path_class: c.path_class,
            upgrades: c.upgrades,
            bitrate_bps,
            max_qp,
            pace_bps,
            capture_to_encoded: summary(&self.reservoirs.capture_to_encoded),
            queue: summary(&self.reservoirs.queue),
            send: summary(&self.reservoirs.send),
            rtt: summary(&self.reservoirs.rtt),
            quality: self.quality.stats(),
            audio_sent: c.audio_sealed - c.audio_unsent,
            audio_bytes: c.audio_sealed_bytes - c.audio_unsent_bytes,
            audio_dropped: c.audio_refused + c.audio_unsent,
            ecn_ect1: c.ecn_ect1,
            ecn_ce: c.ecn_ce,
            ecn_decreases: c.ecn_decreases,
            packets_rejected: c.packets_rejected,
            mic_packets_received: c.mic_packets,
            mic_bytes_received: c.mic_bytes,
            mic_packets_dropped: c.mic_dropped,
            datagram_size: live
                .filter(|attempt| attempt.is_sized())
                .map_or(self.last_datagram_size, |attempt| {
                    attempt.datagram_size as u32
                }),
            mtu_step_downs: c.mtu_step_downs,
        }
    }
}

/// Stops that end an attempt on purpose rather than because something broke (§3.7).
fn is_orderly_stop(reason: Reason) -> bool {
    matches!(
        reason,
        Reason::Superseded | Reason::SessionEnding | Reason::UserStopped
    )
}
