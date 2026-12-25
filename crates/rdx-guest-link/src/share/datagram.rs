//! A guest link session's datagram lane on the host (§8-§10 and §14 of
//! `docs/superpowers/specs/2026-11-18-guest-datagram-lane-design.md`): it opens the lane once an
//! offer is held, answers the page's HELLO and SILENT through `rdx_guest`'s [`HostLane`], drives
//! the attempt's probe, switches and leaving rules, routes each frame and sound packet to the path
//! video is on, and paces a frame's shards at the capacity estimate.
//!
//! The datagram rules run on the link's clock, in µs from the link's [`DatagramRecord`]; only the
//! spacing of a frame's bursts runs on the runtime's timer. A datagram failure never ends a
//! session: everything here ends an attempt, and only a malformed stream message (the stream's
//! own rule) does more.

use std::{
    collections::VecDeque,
    net::SocketAddr,
    sync::{atomic::AtomicBool, Arc},
    time::{Duration, Instant},
};

use rdx_guest::{
    datagram::{
        Fallback, FramePrefix, FrameShards, Grounds, Hello, HostEvent, HostLane, KeyAsk, Record,
        Silenced, Silent, Verdict, CARRIER_DIRECT_UDP, KEY_WAIT, MAX_DATAGRAM,
    },
    p2p::PunchKeys,
    LinkId, PaceLaneKind, VideoCodec,
};
use tokio::{net::UdpSocket, time::Instant as TimerInstant};

use super::{
    capacity::{self, Capacity},
    lane_link::{LaneEnd, LaneEvent, LaneKind, LaneLink, WsLaneFallback as LinkWsFallback},
    pace::{Pace, Room},
    summary::DatagramTally,
};
use crate::{dial::PipeLine, relay_claim::RelaySigner};

/// How soon the pacer looks again while the lane's writer is full.
const WRITER_FULL_WAIT: Duration = Duration::from_millis(1);
/// How soon a PING that found the writer full is tried again: the probe's interval between PINGs.
const PING_FULL_WAIT: Duration = Duration::from_millis(20);
/// Conservative starting rate cap for WebRTC DataChannels (`Capacity::seeded` doubles this to
/// 12 Mbps max) so frame 0 never floods `str0m`'s SCTP queue at 200 Mbps before spread feedback.
const WEBRTC_SEED_RATE_BPS: u64 = 6_000_000;
/// Maximum queued `VIDEO_RETX` packets awaiting paced transmission through `room_for_bdp`.
const RETX_QUEUE_MAX: usize = 32;
/// How long an attached direct P2P lane (`DirectUdp` / `WebRtcDc`) waits for the guest's
/// `DATAGRAM_HELLO` before tearing itself down so relayed or retried offers are not blocked.
const DIRECT_HELLO_WAIT: Duration = Duration::from_secs(6);
/// Maximum pacing debt accumulated from high-priority audio/control debits so video never stalls.
const MAX_PACE_DEBT: Duration = Duration::from_millis(150);
/// Rolling window over which control wire overhead (`PING`, `VIDEO_RETX`, `INPUT_ACK`) is
/// tracked for the encoder's bitrate budget.
const CONTROL_WIRE_WINDOW: Duration = Duration::from_secs(1);
/// Baseline datagram control reserve (keepalive + PMTUD PINGs) while video is on datagrams.
const MIN_DATAGRAM_CONTROL_BPS: u32 = 8_000;

/// A link's record of datagram attempts (§9.2, §9.4): its fallbacks, the earliest next attempt
/// and Off, kept by `run_link` across the link's sessions and reconnects, lent to each session and
/// never written anywhere. Its times are µs from the link's start on the link's clock.
pub(crate) struct DatagramRecord {
    record: Record,
    origin: Instant,
}

impl DatagramRecord {
    pub(crate) fn new(origin: Instant) -> Self {
        Self {
            record: Record::default(),
            origin,
        }
    }

    fn us(&self, at: Instant) -> u64 {
        u64::try_from(at.saturating_duration_since(self.origin).as_micros()).unwrap_or(u64::MAX)
    }

    /// The seam a later unit narrows (§15): whether the link may attach a lane now.
    fn may_attach(&self, holds_offer: bool) -> bool {
        self.record.may_attach(holds_offer)
    }
}

/// Guest-link TCP/WS lane fallback credentials (`/g/<id>?side=lane`), omitted on Web Connect.
pub(crate) struct WsLaneFallback<'a> {
    pub(crate) url: &'a str,
    pub(crate) id: LinkId,
    pub(crate) generation: u64,
    pub(crate) signer: &'a RelaySigner,
}

/// What a session is lent to open its lane: its attempt record, the relay URL (for loopback P2P
/// policy), optional guest-link WS lane fallback credentials, and the live Direct P2P consent
/// switch.
pub(crate) struct LaneLend<'a> {
    pub(crate) record: &'a mut DatagramRecord,
    pub(crate) relay_url: &'a str,
    pub(crate) ws_fallback: Option<WsLaneFallback<'a>>,
    pub(crate) direct_p2p: Arc<AtomicBool>,
}

impl<'a> LaneLend<'a> {
    /// Guest-link lane lending: prefers QUIC `/h/<token>` and falls back to `/g/<id>?side=lane`.
    pub(crate) fn guest_link(
        record: &'a mut DatagramRecord,
        url: &'a str,
        id: LinkId,
        generation: u64,
        signer: &'a RelaySigner,
        direct_p2p: Arc<AtomicBool>,
    ) -> Self {
        Self {
            record,
            relay_url: url,
            ws_fallback: Some(WsLaneFallback {
                url,
                id,
                generation,
                signer,
            }),
            direct_p2p,
        }
    }

    /// Web Connect lane lending: dials QUIC `/h/<token>` directly (`ws_fallback: None`), leaving
    /// the WS stream intact when QUIC is unavailable.
    pub(crate) fn web_connect(
        record: &'a mut DatagramRecord,
        relay_url: &'a str,
        direct_p2p: Arc<AtomicBool>,
    ) -> Self {
        Self {
            record,
            relay_url,
            ws_fallback: None,
            direct_p2p,
        }
    }
}

/// Where the attempt stands between the stream and datagrams.
#[derive(Clone, Copy)]
enum Switching {
    /// Nothing waits for a switch's frame.
    Settled,
    /// The probe passed: the key frame F that the SWITCH to datagrams names is owed.
    Passed,
    /// Video leaves datagrams for `reason`, decided at `since`: F' is owed.
    Leaving {
        reason: Fallback,
        since: Instant,
        counts: bool,
    },
}

/// What the session's next ask carries for the lane.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct LaneAsk {
    /// A key frame is owed: a switch's frame, a RECOVER's or the one after a JPEG F'.
    pub(super) key: bool,
    /// The ask passes the pace's room: the frame a switch waits for, which goes by the other path
    /// than the ledger that would hold it, or a RECOVER's key frame, which passes the hold.
    pub(super) passes_room: bool,
    /// Leaving, KEY_WAIT passed without a key frame: ask for JPEG.
    pub(super) jpeg: bool,
    /// A RECOVER lost a key frame: ask with the constrained quality cap.
    pub(super) constrained: bool,
    /// A frame's shards are still going to the lane: a picture is asked only once they are all
    /// with the writer (§8.3).
    pub(super) is_sending: bool,
    /// While video is on datagrams, the non-key parity ratio per mille: the picture's target is
    /// the rate ÷ (1 + r).
    pub(super) parity_permille: Option<u64>,
    /// While video is on datagrams, the negotiated sealed datagram size in bytes (`attempt.size()`).
    pub(super) datagram_size: Option<u16>,
    /// While video is on datagrams, whether `[seq-1, seq]` audio redundancy is currently active.
    pub(super) audio_redundant: bool,
    /// Rolling 1 s control wire rate (`PING`, `VIDEO_RETX`, `INPUT_ACK`) in bits/s while on
    /// datagrams, floored at [`MIN_DATAGRAM_CONTROL_BPS`].
    pub(super) control_wire_bps: u32,
}

/// A frame that came back from the desktop, as the lane routes it.
pub(super) struct Framed<'a> {
    pub(super) number: u32,
    pub(super) is_video: bool,
    pub(super) is_key: bool,
    pub(super) size: (u16, u16),
    pub(super) codec: Option<VideoCodec>,
    pub(super) captured: Option<Instant>,
    pub(super) access_unit: &'a [u8],
}

/// Where a frame goes, and the stream message that goes before it.
pub(super) enum Route {
    /// On the stream, after the message (an OVER or the SWITCH back) when there is one.
    Stream(Option<Vec<u8>>),
    /// As datagrams, after the SWITCH to datagrams when this frame is F.
    Datagrams(Option<Vec<u8>>),
    /// Not sent: it takes no number, and the key frame it was asked as stays owed.
    Drop,
}

/// One guest link session's datagram lane.
pub(super) struct SessionLane<'a> {
    lend: LaneLend<'a>,
    lane: HostLane,
    link: Option<LaneLink>,
    /// The `max` of the offer the open lane was attached with.
    max: u16,
    switching: Switching,
    sending: Option<FrameShards>,
    retx_queue: VecDeque<Vec<u8>>,
    /// Single shared `Capacity` pacing clock across `VIDEO` and `VIDEO_RETX`, also debited by
    /// high-priority `AUDIO`, `PING`, and `INPUT_ACK` wire bytes so traffic classes share one
    /// byte budget instead of bursting on top of each other.
    pace_next_at: Option<TimerInstant>,
    capacity: Capacity,
    recover: Option<KeyAsk>,
    /// Rolling 1 s window of `(at, wire_bytes)` for datagram `PING`, `VIDEO_RETX`, and `INPUT_ACK`.
    control_wire: VecDeque<(Instant, u64)>,
    /// The frame the stream's next delta would refer to never went: a JPEG F', or a delta dropped
    /// during a pass. Video frames that are not key frames are dropped until one, which is owed.
    is_delta_held: bool,
    /// Such a frame was dropped: the frame due goes as JPEG, and the ask after it asks a key
    /// frame again (§9.2).
    is_jpeg_due: bool,
    /// Whether the session is currently in Manual quality mode (prevents `Capacity` from
    /// imposing a stale `carry_cap` onto Manual presets).
    is_manual: bool,
    /// Deadline for the guest to send `HELLO` after a direct P2P lane attaches, preventing an
    /// abandoned punch/channel from holding `self.link` and blocking future offers.
    direct_hello_deadline: Option<TimerInstant>,
    tally: DatagramTally,
}

impl<'a> SessionLane<'a> {
    pub(super) fn new(lend: LaneLend<'a>) -> Self {
        Self {
            lend,
            lane: HostLane::default(),
            link: None,
            max: 0,
            switching: Switching::Settled,
            sending: None,
            retx_queue: VecDeque::new(),
            pace_next_at: None,
            capacity: Capacity::default(),
            recover: None,
            control_wire: VecDeque::new(),
            is_delta_held: false,
            is_jpeg_due: false,
            is_manual: false,
            direct_hello_deadline: None,
            tally: DatagramTally::default(),
        }
    }

    fn is_webrtc(&self) -> bool {
        self.link
            .as_ref()
            .is_some_and(|link| link.kind() == LaneKind::WebRtcDc)
    }

    pub(super) fn is_direct(&self) -> bool {
        self.link.as_ref().is_some_and(LaneLink::is_direct)
    }

    pub(super) fn is_leaving(&self) -> bool {
        matches!(self.switching, Switching::Leaving { .. })
    }

    /// Whether spread-based carry capping is disabled (Manual presets must never be throttled by
    /// stale Auto spread estimates; WebRTC DataChannels keep bounded `Capacity` pacing + `carry_cap`
    /// so SCTP congestion cannot build multi-second queues).
    fn bypasses_carry_cap(&self) -> bool {
        self.is_manual
    }

    /// Active attached datagram carrier kind for live `PaceStats` diagnostics.
    pub(super) fn active_lane_kind(&self) -> PaceLaneKind {
        self.link
            .as_ref()
            .filter(|link| link.is_attached())
            .map_or(PaceLaneKind::None, |link| pace_lane_kind(link.kind()))
    }

    /// Updates Manual mode state; clears any active `carry_cap` while in Manual so spread
    /// estimates never trap Manual presets.
    pub(super) fn set_manual(&mut self, is_manual: bool, now: Instant, pace: &mut Pace) {
        self.is_manual = is_manual;
        if is_manual {
            pace.set_carry_cap(None, now);
        }
    }

    /// Lifts/resets `Capacity` and clears `carry_cap` when entering Manual mode or raising
    /// Manual's bitrate/scale so `is_sending` never serializes camera pans at a stale Auto cap.
    pub(super) fn lift_for_manual(
        &mut self,
        floor_bps: u64,
        user_cap_bps: Option<u64>,
        now: Instant,
        pace: &mut Pace,
    ) {
        self.is_manual = true;
        self.capacity.lift_for_manual(floor_bps, user_cap_bps);
        self.pace_next_at = None;
        pace.set_carry_cap(None, now);
    }

    fn us(&self, at: Instant) -> u64 {
        self.lend.record.us(at)
    }

    pub(super) fn direct_p2p(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.lend.direct_p2p)
    }

    pub(super) fn lane_url(&self) -> &str {
        self.lend.relay_url
    }

    /// Attaches a punched bilateral Direct UDP socket as the session's datagram lane, ending any
    /// prior relayed attempt without counting a transport fallback.
    pub(super) fn attach_direct_udp(
        &mut self,
        socket: Arc<UdpSocket>,
        peer: SocketAddr,
        punch_keys: PunchKeys,
        attempt_id: u8,
        now: Instant,
        pace: &mut Pace,
    ) -> Option<Vec<u8>> {
        let over = self.end_attempt(Fallback::Host, false, now, pace);
        self.reset_lane_pacing();
        self.link = Some(LaneLink::open_udp(socket, peer, punch_keys, attempt_id));
        self.max = MAX_DATAGRAM;
        self.direct_hello_deadline = Some(TimerInstant::now() + DIRECT_HELLO_WAIT);
        over
    }

    /// Attaches an open browser WebRTC DataChannel (`str0m`) session as the session's datagram
    /// lane, ending any prior relayed attempt without counting a transport fallback.
    #[cfg(feature = "webrtc-p2p")]
    pub(super) fn attach_webrtc_dc(
        &mut self,
        session: crate::p2p_webrtc::WebRtcP2pSession,
        now: Instant,
        pace: &mut Pace,
    ) -> Option<Vec<u8>> {
        let over = self.end_attempt(Fallback::Host, false, now, pace);
        self.reset_lane_pacing();
        self.link = Some(LaneLink::open_webrtc(session));
        self.max = MAX_DATAGRAM;
        self.direct_hello_deadline = Some(TimerInstant::now() + DIRECT_HELLO_WAIT);
        over
    }

    /// Immediately tears down an active Direct UDP or WebRTC DataChannel lane (on host or guest
    /// 1-click revoke) and reverts any open datagram attempt cleanly to the relayed stream without
    /// dropping the session or counting a transport fallback. Returns `(over_message, key_frame_owed)`.
    pub(super) fn revoke_direct_udp(
        &mut self,
        now: Instant,
        pace: &mut Pace,
    ) -> (Option<Vec<u8>>, bool) {
        let was_direct = self.link.as_ref().is_some_and(LaneLink::is_direct);
        if !was_direct {
            return (None, false);
        }
        self.link = None;
        self.direct_hello_deadline = None;
        self.reset_lane_pacing();
        let was_on_datagrams = self
            .lane
            .attempt()
            .is_some_and(|attempt| attempt.is_on_datagrams());
        let over = self.end_attempt(Fallback::Host, false, now, pace);
        (over, was_on_datagrams)
    }

    /// Opens the lane once an offer is held and the record allows it (§10.3, §15); the session
    /// calls it only once its desktop began. One lane at a time; each offer opens one. The dial
    /// runs on the lane's own task.
    pub(super) fn open_when_offered(&mut self, line: &mut PipeLine<'_>) {
        if self.link.is_some() || !self.lend.record.may_attach(line.has_offer()) {
            return;
        }
        let Some(offer) = line.take_offer() else {
            return;
        };
        let ws_fallback = self.lend.ws_fallback.as_ref().map(|fb| {
            let proof = fb.signer.lane_proof(fb.id, fb.generation, &offer.nonce);
            LinkWsFallback {
                url: fb.url.to_owned(),
                proof,
            }
        });
        if ws_fallback.is_none() && offer.quic.is_none() {
            return;
        }
        let allow_cert_pinning = crate::p2p::is_loopback_relay(self.lend.relay_url);
        self.link = Some(LaneLink::open(ws_fallback, offer.quic, allow_cert_pinning));
        self.max = offer.max;
    }

    /// The lane's next word; never, without a lane.
    pub(super) async fn next_event(&mut self) -> LaneEvent {
        match self.link.as_mut() {
            Some(link) => link.next().await,
            None => std::future::pending().await,
        }
    }

    /// Answers a HELLO (§3.1, §3.2): the ANSWER for the stream behind every queued frame message.
    /// `Err` for a HELLO the stream's rules make malformed, which ends the session as damaged.
    pub(super) fn hello(
        &mut self,
        hello: Hello,
        binding: [u8; 32],
        is_video: bool,
        pace_rate_bps: u64,
        now: Instant,
    ) -> Result<Vec<u8>, ()> {
        let now_us = self.us(now);
        if let Some(link) = self.link.as_mut() {
            link.settle();
        }
        let record = &self.lend.record.record;
        let wants_direct_udp = hello.carrier == CARRIER_DIRECT_UDP;
        let wants_webrtc_dc = hello.carrier == rdx_guest::CARRIER_WEBRTC_DC;
        let is_direct_carrier = wants_direct_udp || wants_webrtc_dc;
        let grounds = Grounds {
            is_off: record.is_off(),
            // Direct P2P upgrades (`DirectUdp` / `WebRtcDc`) attach a distinct peer-to-peer
            // transport and must not be rejected by a prior relayed carrier's 9s `Early` backoff.
            is_early: !is_direct_carrier && record.is_early(now_us),
            lane_max: self
                .link
                .as_ref()
                .filter(|link| {
                    link.is_attached()
                        && match link.kind() {
                            LaneKind::DirectUdp => wants_direct_udp,
                            LaneKind::WebRtcDc => wants_webrtc_dc,
                            LaneKind::Relayed => !wants_direct_udp && !wants_webrtc_dc,
                        }
                })
                .map(|_| self.max),
            is_video,
            binding,
        };
        let answered = self.lane.hello(hello, now_us, grounds).map_err(|_| ())?;
        self.tally.attempts += 1;
        match answered.refusal {
            Some(refusal) => {
                self.tally.refused += u64::from(refusal != rdx_guest::datagram::Refusal::Early);
                if is_direct_carrier
                    && self.is_direct()
                    && !matches!(
                        refusal,
                        rdx_guest::datagram::Refusal::Early | rdx_guest::datagram::Refusal::NoLane
                    )
                {
                    self.link = None;
                    self.direct_hello_deadline = None;
                    self.reset_lane_pacing();
                }
                if refusal.counts_fallback() {
                    self.count_fallback(now_us);
                }
            }
            None => {
                self.direct_hello_deadline = None;
                self.switching = Switching::Settled;
                self.reset_lane_pacing();
                // Manual presets must never be burst-throttled by a stale Auto spread estimate;
                // WebRTC DataChannels seed conservatively (<= 12 Mbps) instead of 200 Mbps so
                // str0m's SCTP queue cannot bloat on cold start.
                self.capacity = if self.is_manual {
                    Capacity::default()
                } else if self.is_webrtc() {
                    Capacity::seeded(pace_rate_bps.min(WEBRTC_SEED_RATE_BPS))
                } else {
                    Capacity::seeded(pace_rate_bps)
                };
                self.tally.carrier = self
                    .link
                    .as_ref()
                    .map(|link| pace_lane_kind(link.kind()).as_str());
                self.tally.size = self.lane.attempt().map_or(0, |attempt| attempt.size());
                self.tally.pace_least(self.capacity.least_bps());
            }
        }
        Ok(answered.message)
    }

    /// Reads a SILENT (§3.5): the OVER to queue when it ended a probing attempt. `Err` for one the
    /// stream's rules make malformed.
    pub(super) fn silent(
        &mut self,
        silent: Silent,
        now: Instant,
        pace: &mut Pace,
    ) -> Result<Option<Vec<u8>>, ()> {
        match self.lane.silent(silent).map_err(|_| ())? {
            Silenced::Ignore => Ok(None),
            Silenced::End(reason) => Ok(self.end_attempt(reason, true, now, pace)),
        }
    }

    pub(super) fn set_takes_mic(&mut self, takes: bool) {
        self.lane.set_takes_mic(takes);
    }

    /// The lane's word that it attached, carried a datagram or ended.
    pub(super) fn lane_event(
        &mut self,
        event: LaneEvent,
        now: Instant,
        pace: &mut Pace,
    ) -> LaneHeard {
        match event {
            LaneEvent::Attached => LaneHeard::Nothing,
            LaneEvent::Datagram(mut bytes) => self.take(&mut bytes, now, pace),
            LaneEvent::Ended(end) => {
                self.link = None;
                self.direct_hello_deadline = None;
                self.reset_lane_pacing();
                let reason = match end {
                    LaneEnd::WriterFailed => Fallback::Host,
                    LaneEnd::Unopened | LaneEnd::Closed => Fallback::Carrier,
                };
                match self.end_attempt(reason, true, now, pace) {
                    Some(over) => LaneHeard::Send(over),
                    None => LaneHeard::Nothing,
                }
            }
        }
    }

    fn take(&mut self, bytes: &mut [u8], now: Instant, pace: &mut Pace) -> LaneHeard {
        let now_us = self.us(now);
        let Some(attempt) = self.lane.attempt() else {
            return LaneHeard::Nothing;
        };
        let size = attempt.size();
        match attempt.take(bytes, now_us) {
            HostEvent::RoundTrip(trip) => {
                pace.datagram_round_trip(Duration::from_micros(trip), now)
            }
            HostEvent::Feedback(signals) => {
                pace.datagram_feedback(signals, now);
                self.tally.loss_events = signals.feedback.loss_events;
                if self.bypasses_carry_cap() {
                    // Manual presets must never be throttled or burst-serialized by spread probes.
                    pace.set_carry_cap(None, now);
                } else {
                    let jitter_us = pace.jitter_us();
                    let is_clean = signals.new_loss_events == 0
                        && !pace.is_after_loss_cut(now)
                        && pace.is_queue_clean()
                        && !pace.is_datagram_held();
                    let ceiling_bps = pace.ceiling().map_or(capacity::PACE_MAX, u64::from);
                    let spread_clean = match signals.spread {
                        Some(spread) => self.capacity.sample(spread, size, jitter_us, now_us),
                        None => {
                            if !is_clean {
                                self.capacity
                                    .track_rate(u64::from(pace.rate().bits_per_second));
                            }
                            true
                        }
                    };
                    self.capacity.observe_clean_feedback(
                        is_clean && spread_clean,
                        ceiling_bps,
                        now_us,
                    );
                    self.tally.pace_least(self.capacity.least_bps());
                    pace.set_carry_cap(Some(self.capacity.pace_bps()), now);
                }
            }
            HostEvent::Recover {
                answered_through,
                ask,
            } => {
                pace.datagram_recovered(answered_through);
                if let Some(ask) = ask {
                    // Abort pacing any doomed older frame so the session can ask the desktop for
                    // the recovery keyframe immediately without blocking on `is_sending`, and
                    // evict the aborted frame from `Pace`'s ledger so untransmitted bytes are
                    // neither falsely credited nor left to trigger stall cuts.
                    if let Some(aborted) = self.sending.take() {
                        pace.datagram_abort(aborted.id());
                    }
                    self.retx_queue.clear();
                    self.pace_next_at = None;
                    self.recover = Some(ask);
                    return LaneHeard::KeyOwed;
                }
            }
            HostEvent::Retransmit(packets) => {
                for pkt in packets {
                    if self.retx_queue.len() >= RETX_QUEUE_MAX {
                        break;
                    }
                    self.retx_queue.push_back(pkt);
                }
                self.flush_retx(pace.active_least_round_trip(), now, pace);
            }
            HostEvent::Input { items, ack } => {
                let sent_len = self
                    .link
                    .as_ref()
                    .filter(|link| link.room() > 0)
                    .and_then(|link| {
                        let len = ack.len();
                        link.send(ack).then_some(len)
                    })
                    .unwrap_or(0);
                if sent_len > 0 {
                    self.account_control_wire(sent_len, now, pace);
                }
                if !items.is_empty() {
                    return LaneHeard::Input(items);
                }
            }
            HostEvent::MicAudio(audio) => return LaneHeard::MicAudio(audio),
            HostEvent::Dropped | HostEvent::Heard => {}
        }
        LaneHeard::Nothing
    }

    /// The attempt's rules at `now`, once a turn of the session's loop (§9.2, §9.3): the probe and
    /// its pass, the ends of an attempt, the leaving rules, the session turning to JPEG, PINGs and
    /// the next burst of a frame's shards. What it gives goes on the stream behind the frames.
    pub(super) fn turn(&mut self, is_video: bool, now: Instant, pace: &mut Pace) -> Turned {
        let now_us = self.us(now);
        let mut turned = Turned::default();
        if self.is_direct()
            && self.lane.attempt().is_none()
            && self
                .direct_hello_deadline
                .is_some_and(|at| TimerInstant::now() >= at)
        {
            self.link = None;
            self.direct_hello_deadline = None;
            self.reset_lane_pacing();
        }
        let is_open = self.lane.attempt().is_some();
        if is_open && !is_video {
            turned.send = self.end_attempt(Fallback::Host, true, now, pace);
        }
        let least = pace
            .least_round_trip()
            .map(|trip| u64::try_from(trip.as_micros()).unwrap_or(u64::MAX));
        let verdict = self
            .lane
            .attempt()
            .and_then(|attempt| attempt.poll(now_us, least));
        match verdict {
            Some(Verdict::Pass) => {
                self.switching = Switching::Passed;
                turned.key_owed = true;
            }
            // A pass that got no key frame within KEY_WAIT counts no fallback (§9.2).
            Some(Verdict::Over(reason)) => {
                let is_key_wait =
                    matches!(self.switching, Switching::Passed) && reason == Fallback::Host;
                turned.send = self.end_attempt(reason, !is_key_wait, now, pace);
            }
            Some(Verdict::Leave(reason)) => {
                self.leave(reason, now, pace);
                turned.key_owed = true;
            }
            None => {}
        }
        let ping_sent = match (self.lane.attempt(), self.link.as_ref()) {
            (Some(attempt), Some(link)) if link.room() > 0 => {
                attempt.next_ping(now_us).and_then(|ping| {
                    let on_dg = attempt.is_on_datagrams();
                    let len = ping.len();
                    (link.send(ping) && on_dg).then_some(len)
                })
            }
            _ => None,
        };
        if let Some(len) = ping_sent {
            self.account_control_wire(len, now, pace);
        }
        let active_rtt = pace.active_least_round_trip();
        self.flush_retx(active_rtt, now, pace);
        self.burst(now_us, active_rtt, now, pace);
        turned.wake_at = self.wake_at(now);
        turned
    }

    fn reset_lane_pacing(&mut self) {
        self.retx_queue.clear();
        self.pace_next_at = None;
        self.control_wire.clear();
    }

    /// Debits `bytes` transmitted on the lane against the single shared `Capacity` pacing clock,
    /// capped at [`MAX_PACE_DEBT`] so bursts of audio/control traffic never stall video.
    fn debit_pace(&mut self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let timer_now = TimerInstant::now();
        let gap = self.capacity.gap(bytes);
        let base = self.pace_next_at.map_or(timer_now, |at| at.max(timer_now));
        let cap = timer_now + MAX_PACE_DEBT;
        self.pace_next_at = Some(base.checked_add(gap).unwrap_or(cap).min(cap));
    }

    /// Accounts transmitted datagram control wire bytes (`PING`, `VIDEO_RETX`, `INPUT_ACK`)
    /// across `Load`, the shared pacing clock, and the 1 s control-wire reserve window.
    fn account_control_wire(&mut self, bytes: usize, now: Instant, pace: &mut Pace) {
        if bytes == 0 {
            return;
        }
        pace.datagram_wire_sent(bytes as u64);
        self.debit_pace(bytes);
        self.control_wire.push_back((now, bytes as u64));
        self.prune_control_wire(now);
    }

    fn prune_control_wire(&mut self, now: Instant) {
        while self
            .control_wire
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) > CONTROL_WIRE_WINDOW)
        {
            self.control_wire.pop_front();
        }
    }

    /// Drains queued `VIDEO_RETX` packets through `room_for_bdp` and the shared `Capacity` pacing
    /// clock so NACK responses never burst on top of video or bypass BDP bounds.
    fn flush_retx(&mut self, rtt: Option<Duration>, now: Instant, pace: &mut Pace) {
        if self.retx_queue.is_empty() {
            return;
        }
        let Some(link) = self.link.as_ref() else {
            self.reset_lane_pacing();
            return;
        };
        let timer_now = TimerInstant::now();
        if self.pace_next_at.is_some_and(|at| timer_now < at) {
            return;
        }
        let pace_bps = self.capacity.pace_bps();
        let limit = capacity::burst_shards(pace_bps);
        let room = link.room_for_bdp(pace_bps, rtt);
        if room == 0 {
            self.pace_next_at = Some(timer_now + WRITER_FULL_WAIT);
            return;
        }
        let count = self.retx_queue.len().min(limit).min(room);
        let mut bytes = 0usize;
        for _ in 0..count {
            let Some(pkt) = self.retx_queue.pop_front() else {
                break;
            };
            let len = pkt.len();
            if link.send(pkt) {
                bytes = bytes.saturating_add(len);
            } else {
                self.pace_next_at = Some(timer_now + WRITER_FULL_WAIT);
                break;
            }
        }
        if bytes > 0 {
            self.account_control_wire(bytes, now, pace);
        }
    }

    /// Seals and hands the lane the next burst of the frame being sent, when the shared pacing
    /// clock allows and the writer has room for it (§8.3).
    fn burst(&mut self, now_us: u64, rtt: Option<Duration>, now: Instant, pace: &mut Pace) {
        let timer_now = TimerInstant::now();
        if self.pace_next_at.is_some_and(|at| timer_now < at) {
            return;
        }
        let (Some(sending), Some(link)) = (self.sending.as_mut(), self.link.as_ref()) else {
            return;
        };
        let (k, _) = sending.shards();
        let left = sending.remaining_shards();
        let pace_bps = self.capacity.pace_bps();
        let limit = capacity::burst_shards(pace_bps);
        if link.room_for_bdp(pace_bps, rtt) < left.min(limit) {
            self.pace_next_at = Some(timer_now + WRITER_FULL_WAIT);
            return;
        }
        let Some(attempt) = self.lane.attempt() else {
            self.sending = None;
            return;
        };
        let prev_sealed = sending.sealed_shards();
        let burst = attempt.seal_burst_limit(sending, limit, now_us);
        let now_sealed = sending.sealed_shards();
        if prev_sealed < k && now_sealed >= k {
            let completing_shards = k - prev_sealed;
            let completing_bytes = (completing_shards as u64) * u64::from(sending.datagram_size());
            pace.datagram_completing_burst(sending.id(), completing_bytes, now);
        }
        let mut bytes = 0usize;
        for datagram in burst {
            let len = datagram.len();
            if link.send(datagram) {
                bytes = bytes.saturating_add(len);
            }
        }
        let finished = bytes == 0 || sending.is_sent();
        if finished {
            self.sending = None;
        }
        self.debit_pace(bytes);
    }

    fn wake_at(&mut self, now: Instant) -> Option<TimerInstant> {
        let now_us = self.us(now);
        let timer_now = TimerInstant::now();
        // A PING due with the writer full waits for a PING's interval, not the writer's.
        let is_full = self.link.as_ref().is_some_and(|link| link.room() == 0);
        let attempt = self.lane.attempt().map(|attempt| {
            let wake = attempt.next_wake(now_us).saturating_sub(now_us);
            let least = if is_full && wake == 0 {
                PING_FULL_WAIT
            } else {
                WRITER_FULL_WAIT
            };
            timer_now + Duration::from_micros(wake).max(least)
        });
        let paced = (!self.retx_queue.is_empty() || self.sending.is_some())
            .then_some(self.pace_next_at)
            .flatten();
        let direct_wait = (self.is_direct() && self.lane.attempt().is_none())
            .then_some(self.direct_hello_deadline)
            .flatten();
        attempt.into_iter().chain(paced).chain(direct_wait).min()
    }

    /// A sound message (tag 11) to send as AUDIO while video is on datagrams: true when the lane
    /// took it, or dropped it with its writer full; false when it goes on the stream.
    ///
    /// High-priority audio always sends immediately when writer room exists (never held behind
    /// video pacing) while debiting its encrypted wire bytes against the shared pacing clock and
    /// `Load`. Any local drop notifies `HostAttempt::note_audio_drop` so `[seq-1, seq]` redundancy
    /// re-enables immediately.
    pub(super) fn audio(&mut self, sound_message: &[u8], now: Instant, pace: &mut Pace) -> bool {
        let now_us = self.us(now);
        let mut sent_len = 0usize;
        {
            let (Some(attempt), Some(link)) = (self.lane.attempt(), self.link.as_ref()) else {
                return false;
            };
            if !attempt.is_on_datagrams() {
                return false;
            }
            if link.room() == 0 {
                attempt.note_audio_drop(now_us);
            } else if let Some(sealed) = attempt.audio_at(sound_message, now_us) {
                let len = sealed.len();
                if link.send(sealed) {
                    sent_len = len;
                } else {
                    attempt.note_audio_drop(now_us);
                }
            }
        }
        if sent_len > 0 {
            pace.datagram_wire_sent(sent_len as u64);
            self.debit_pace(sent_len);
        }
        true
    }

    /// What the session's next ask carries for the lane.
    pub(super) fn ask(&mut self, now: Instant) -> LaneAsk {
        let now_us = self.us(now);
        self.prune_control_wire(now);
        let is_switching = !matches!(self.switching, Switching::Settled);
        let jpeg = self.is_jpeg_due
            || matches!(
                self.switching,
                Switching::Leaving { since, .. }
                    if now.saturating_duration_since(since) >= Duration::from_micros(KEY_WAIT)
            );
        let on_datagrams = self
            .lane
            .attempt()
            .filter(|attempt| attempt.is_on_datagrams())
            .map(|attempt| {
                (
                    attempt.ratio_permille(now_us, false),
                    attempt.size(),
                    attempt.is_audio_redundant(now_us),
                )
            });
        let (parity_permille, datagram_size, audio_redundant, control_wire_bps) = match on_datagrams
        {
            Some((parity, size, audio_redundant)) => {
                let control_bytes: u64 = self.control_wire.iter().map(|(_, b)| *b).sum();
                let control_bps = u32::try_from(control_bytes.saturating_mul(8))
                    .unwrap_or(u32::MAX)
                    .max(MIN_DATAGRAM_CONTROL_BPS);
                (Some(parity), Some(size), audio_redundant, control_bps)
            }
            None => (None, None, false, 0),
        };
        LaneAsk {
            key: is_switching || self.recover.is_some() || self.is_delta_held,
            passes_room: is_switching || self.recover.is_some(),
            jpeg,
            constrained: self.recover.is_some_and(|ask| ask.constrained),
            is_sending: self.sending.is_some(),
            parity_permille,
            datagram_size,
            audio_redundant,
            control_wire_bps,
        }
    }

    /// The session asked its desktop for a picture with what [`Self::ask`] said.
    pub(super) fn asked(&mut self) {
        if self.recover.take().is_some() {
            if let Some(attempt) = self.lane.attempt() {
                attempt.key_asked();
            }
        }
    }

    /// Where a frame the desktop sent goes, and what goes before it (§9.2's waits, §9.3).
    pub(super) fn route(&mut self, frame: &Framed<'_>, now: Instant, pace: &mut Pace) -> Route {
        let is_on_datagrams = self
            .lane
            .attempt()
            .is_some_and(|attempt| attempt.is_on_datagrams());
        match self.switching {
            Switching::Passed if frame.is_video && frame.is_key => self.switch(frame, now, pace),
            // Only the pass's key frame goes past the stream's rules: a frame that is not one
            // goes on the stream, so it waits for the stream's room as any frame does, and once
            // one is dropped so, no delta after it goes until a key frame.
            Switching::Passed
                if frame.is_video && (self.is_delta_held || pace.room() != Room::Yes) =>
            {
                self.is_delta_held = true;
                Route::Drop
            }
            // The session turned to JPEG during the pass: OVER `host`, then the frame.
            Switching::Passed if !frame.is_video => {
                Route::Stream(self.end_attempt(Fallback::Host, true, now, pace))
            }
            Switching::Leaving { .. } if frame.is_video && !frame.is_key => Route::Drop,
            Switching::Leaving { .. } => {
                self.is_delta_held = !frame.is_video;
                Route::Stream(self.finish_leaving(frame.number, now, pace))
            }
            _ if is_on_datagrams && frame.is_video => self.shard(frame, now, pace, None),
            // The source failed on datagrams: leave for `host`, and this JPEG is F'.
            _ if is_on_datagrams => {
                self.leave(Fallback::Host, now, pace);
                self.is_delta_held = true;
                Route::Stream(self.finish_leaving(frame.number, now, pace))
            }
            _ if self.is_delta_held && frame.is_video && !frame.is_key => {
                self.is_jpeg_due = true;
                Route::Drop
            }
            _ => {
                if frame.is_video && frame.is_key {
                    self.is_delta_held = false;
                }
                if !frame.is_video {
                    self.is_jpeg_due = false;
                }
                Route::Stream(None)
            }
        }
    }

    /// The key frame the pass waited for: SWITCH to datagrams from it, and it goes as datagrams.
    fn switch(&mut self, frame: &Framed<'_>, now: Instant, pace: &mut Pace) -> Route {
        let now_us = self.us(now);
        let Some(switch) = self
            .lane
            .attempt()
            .and_then(|attempt| attempt.switch_to_datagrams(frame.number, now_us))
        else {
            return Route::Stream(None);
        };
        self.switching = Switching::Settled;
        // Video leaves the stream from a key frame, and comes back to it only from one.
        self.is_delta_held = false;
        self.is_jpeg_due = false;
        self.reset_lane_pacing();
        let size = self
            .lane
            .attempt()
            .map_or(self.max, |attempt| attempt.size());
        let carry_cap = (!self.bypasses_carry_cap()).then(|| self.capacity.pace_bps());
        pace.move_to_datagrams(frame.number, size, carry_cap, now);
        self.tally.on_since = Some(now);
        self.shard(frame, now, pace, Some(switch))
    }

    fn shard(
        &mut self,
        frame: &Framed<'_>,
        now: Instant,
        pace: &mut Pace,
        switch: Option<Vec<u8>>,
    ) -> Route {
        let now_us = self.us(now);
        let capture_us = frame.captured.map_or(0, |captured| self.us(captured));
        let shards = frame.codec.and_then(|codec| {
            let prefix = FramePrefix {
                width: frame.size.0,
                height: frame.size.1,
                codec,
                key: frame.is_key,
                capture_us,
            };
            self.lane
                .attempt()
                .and_then(|attempt| attempt.frame(frame.number, prefix, frame.access_unit, now_us))
        });
        let Some(shards) = shards else {
            // Frame F is named and owed as datagrams: the page's loss rules recover it.
            return match switch {
                Some(switch) => Route::Datagrams(Some(switch)),
                None => Route::Drop,
            };
        };
        let wire_bytes = shards.wire_bytes();
        let completing_burst = completing_burst_bytes(&shards, self.capacity.pace_bps());
        pace.datagram_sent(
            frame.number,
            wire_bytes,
            completing_burst,
            frame.is_key,
            now,
        );
        self.sending = Some(shards);
        self.burst(now_us, pace.active_least_round_trip(), now, pace);
        Route::Datagrams(switch)
    }

    /// Ends the open attempt for `reason`: OVER while video is on the stream, or leaving while it
    /// is on datagrams. `counts` says whether the record counts it.
    fn end_attempt(
        &mut self,
        reason: Fallback,
        counts: bool,
        now: Instant,
        pace: &mut Pace,
    ) -> Option<Vec<u8>> {
        let attempt = self.lane.attempt()?;
        let ended = attempt.counts();
        if attempt.is_on_datagrams() {
            self.leave_with(reason, counts, now, pace);
            return None;
        }
        let over = self.lane.over(reason)?;
        self.reset_lane_pacing();
        if self.is_direct() {
            // Connectionless Direct UDP (and torn-down direct lanes) do not emit `LaneEvent::Ended`
            // on timeout/SILENT fallback; drop the lane so relayed or retried P2P offers can attach.
            self.link = None;
            self.direct_hello_deadline = None;
        }
        self.tally.ended(reason, ended);
        self.switching = Switching::Settled;
        if counts {
            self.count_fallback(self.us(now));
        }
        Some(over)
    }

    /// Leaves Datagram (§9.3): no more datagrams, no FEEDBACK or RECOVER applied, the datagram
    /// ledger cleared and its hold lifted, then F' is owed.
    fn leave(&mut self, reason: Fallback, now: Instant, pace: &mut Pace) {
        self.leave_with(reason, true, now, pace);
    }

    fn leave_with(&mut self, reason: Fallback, counts: bool, now: Instant, pace: &mut Pace) {
        let Some(attempt) = self.lane.attempt() else {
            return;
        };
        if !attempt.is_on_datagrams() {
            return;
        }
        attempt.leave();
        pace.leave_datagrams();
        self.sending = None;
        self.reset_lane_pacing();
        self.recover = None;
        if self.is_direct() {
            self.link = None;
            self.direct_hello_deadline = None;
        }
        self.switching = Switching::Leaving {
            reason,
            since: now,
            counts,
        };
    }

    /// F' came back: SWITCH to the stream from it, counted when `counts`, and video is back on the
    /// stream.
    fn finish_leaving(&mut self, number: u32, now: Instant, pace: &mut Pace) -> Option<Vec<u8>> {
        let Switching::Leaving { reason, counts, .. } = self.switching else {
            return None;
        };
        let ended = self.lane.attempt().map(|attempt| attempt.counts())?;
        let switch = self.lane.switch_to_stream(number, reason)?;
        self.switching = Switching::Settled;
        self.tally.ended(reason, ended);
        self.tally.off_datagrams(now);
        pace.back_to_stream(number, now);
        if counts {
            self.count_fallback(self.us(now));
        }
        Some(switch)
    }

    /// A fallback counts toward Off; at Off the lane closes and no other attaches (§9.2).
    fn count_fallback(&mut self, now_us: u64) {
        self.lend.record.record.count_fallback(now_us);
        if self.lend.record.record.is_off() {
            self.link = None;
        }
    }

    /// The session ended: an open attempt's counts join the summary's, and it counts as nothing.
    pub(super) fn finish(&mut self, end: Instant) -> DatagramTally {
        if let Some(attempt) = self.lane.attempt() {
            self.tally.add(attempt.counts());
        }
        self.tally.off_datagrams(end);
        self.tally.clone()
    }
}

fn completing_burst_bytes(shards: &FrameShards, pace_bps: u64) -> u64 {
    let (k, _) = shards.shards();
    let limit = capacity::burst_shards(pace_bps).max(1);
    let completing_shards = ((k.saturating_sub(1)) % limit) + 1;
    (completing_shards as u64) * u64::from(shards.datagram_size())
}

fn pace_lane_kind(kind: LaneKind) -> PaceLaneKind {
    match kind {
        LaneKind::WebRtcDc => PaceLaneKind::WebRtc,
        LaneKind::DirectUdp => PaceLaneKind::Udp,
        LaneKind::Relayed => PaceLaneKind::Wt,
    }
}

/// What a lane message came to for the session.
pub(super) enum LaneHeard {
    Nothing,
    /// A RECOVER that asks for a key frame now.
    KeyOwed,
    /// Ordered/deduplicated guest input actions decoded from an `INPUT` datagram.
    Input(Vec<rdx_guest::Media>),
    /// Validated viewer-to-host `MIC_AUDIO` (`0x31`) Opus frame.
    MicAudio(rdx_guest::MicAudio),
    /// An OVER for the stream.
    Send(Vec<u8>),
}

/// What a turn of the lane gave the session.
#[derive(Default)]
pub(super) struct Turned {
    /// An OVER for the stream.
    pub(super) send: Option<Vec<u8>>,
    /// A switch's key frame became owed: ask now.
    pub(super) key_owed: bool,
    /// When the lane next needs a turn.
    pub(super) wake_at: Option<TimerInstant>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_guest::datagram::stream::{
        Silence, ANSWER, ANSWER_LEN, CARRIER_WEBTRANSPORT, REFUSAL_LEN, VERSION,
    };

    #[tokio::test]
    async fn direct_udp_upgrade_exempt_from_relayed_early_backoff_and_clears_link_on_fallback() {
        let origin = Instant::now();
        let mut record = DatagramRecord::new(origin);
        let now = origin + Duration::from_millis(50);
        // Simulate a recent relayed fallback that armed the 9s `Early` backoff window.
        record.record.count_fallback(record.us(now));
        assert!(record.record.is_early(record.us(now)));

        let lend = LaneLend::web_connect(
            &mut record,
            "wss://relay.example.test",
            Arc::new(AtomicBool::new(true)),
        );
        let mut lane = SessionLane::new(lend);
        let mut pace = Pace::new(None);
        let (_, guest_pub) = rdx_guest::web_keypair().expect("x25519 keypair");
        let binding = [0x42u8; 32];

        // Relayed HELLO during the 9s backoff window is still refused as `Early`.
        let relayed_reply = lane
            .hello(
                Hello {
                    attempt: 1,
                    carrier: CARRIER_WEBTRANSPORT,
                    size: MAX_DATAGRAM,
                    public: guest_pub,
                },
                binding,
                true,
                10_000_000,
                now,
            )
            .expect("relayed hello answered");
        assert_eq!(
            relayed_reply,
            vec![
                ANSWER,
                VERSION,
                1,
                rdx_guest::datagram::Refusal::Early as u8
            ]
        );
        assert_eq!(relayed_reply.len(), REFUSAL_LEN);

        // Attaching Direct UDP and sending a Direct UDP HELLO inside the same 9s window succeeds.
        let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.expect("bind udp"));
        let peer = sock.local_addr().expect("local addr");
        let punch_keys = PunchKeys::derive(&binding, 1);
        let _ = lane.attach_direct_udp(sock, peer, punch_keys, 1, now, &mut pace);
        assert!(lane.is_direct());

        let direct_reply = lane
            .hello(
                Hello {
                    attempt: 2,
                    carrier: CARRIER_DIRECT_UDP,
                    size: MAX_DATAGRAM,
                    public: guest_pub,
                },
                binding,
                true,
                10_000_000,
                now,
            )
            .expect("direct hello answered");
        assert_eq!(direct_reply.len(), ANSWER_LEN);
        assert_eq!(direct_reply[0], ANSWER);
        assert_eq!(direct_reply[3], 0);

        // A Direct UDP fallback via SILENT tears down `self.link` so future offers are not blocked.
        let over = lane
            .silent(
                Silent {
                    attempt: 2,
                    reason: Silence::Quiet,
                },
                now + Duration::from_millis(10),
                &mut pace,
            )
            .expect("silent handled");
        assert!(over.is_some());
        assert!(
            !lane.is_direct(),
            "DirectUdp link must clear on fallback instead of blocking future offers"
        );
    }

    struct DatagramPair {
        page: rdx_guest::PageSession,
        outgoing: tokio::sync::mpsc::Receiver<Vec<u8>>,
    }

    impl DatagramPair {
        fn drain_into_host(
            &mut self,
            lane: &mut SessionLane<'_>,
            pace: &mut Pace,
            host_now: Instant,
            page_now_us: u64,
        ) -> Vec<usize> {
            let mut sizes = Vec::new();
            while let Ok(mut pkt) = self.outgoing.try_recv() {
                sizes.push(pkt.len());
                let out = self.page.datagram(&mut pkt, page_now_us);
                for mut reply in out.datagrams {
                    let _ = lane.lane_event(
                        LaneEvent::Datagram(std::mem::take(&mut reply)),
                        host_now,
                        pace,
                    );
                }
            }
            sizes
        }
    }

    async fn setup_datagram_session<'a>(
        record: &'a mut DatagramRecord,
        origin: Instant,
        pace_rate_bps: u32,
    ) -> (SessionLane<'a>, Pace, DatagramPair, Instant) {
        let (host_priv, host_pub) = rdx_guest::web_keypair().expect("host keypair");
        let (page_priv, page_pub) = rdx_guest::web_keypair().expect("page keypair");
        let psk = rdx_guest::NO_PASSWORD;
        let grant = [0x33u8; 32];
        let page_keys = rdx_guest::WebKeys {
            own_private: &page_priv,
            peer_public: &host_pub,
            psk: &psk,
            grant: &grant,
        };
        let host_keys = rdx_guest::WebKeys {
            own_private: &host_priv,
            peer_public: &page_pub,
            psk: &psk,
            grant: &grant,
        };
        let (mut page, m1) =
            rdx_guest::PageSession::start_web(page_keys, rdx_guest::GuestRequest::new(true))
                .expect("page start");
        let instance = "1111111111111111111111111111111111111111111111111111111111111111"
            .parse()
            .expect("host instance");
        let host_hello = rdx_guest::HostHello::with_capabilities(
            instance,
            [0u8; 32],
            rdx_guest::HOST_CAP_DIRECT_P2P
                | rdx_guest::HOST_CAP_DATAGRAM_NACK
                | rdx_guest::HOST_CAP_DATAGRAM_INPUT,
        );
        let (answering, m2) = rdx_guest::answer_web(&m1, host_keys, &host_hello).expect("answer");
        let rdx_guest::PageStep::Send(m3) = page.take(&m2).expect("m2") else {
            panic!("expected proof");
        };
        let (mut host_ch, _) = answering.confirm(&m3).expect("confirm");
        let accepted = host_ch
            .seal(&rdx_guest::GuestAnswer::Accepted { input: true }.bytes())
            .expect("seal accepted");
        assert!(matches!(
            page.take(&accepted),
            Ok(rdx_guest::PageStep::Answer(_))
        ));
        let offer = host_ch
            .seal(
                &rdx_guest::encode_offer(rdx_guest::KNOWN_CODECS | rdx_guest::OFFERS_SOUND)
                    .expect("offer"),
            )
            .expect("seal offer");
        assert!(page.take(&offer).is_ok());
        let choose = page
            .seal(&rdx_guest::Media::Choose(rdx_guest::Codec::H264))
            .expect("choose");
        let _ = host_ch.open(&choose).expect("open choose");
        let listen = page.seal(&rdx_guest::Media::Listen).expect("listen");
        let _ = host_ch.open(&listen).expect("open listen");
        for chunk in rdx_guest::encode_video(1280, 720, 1, true, VideoCodec::H264, &[0x65u8; 256])
            .expect("encode stream frame 1")
        {
            let sealed = host_ch.seal(&chunk).expect("seal stream frame 1");
            assert!(page.take(&sealed).is_ok());
        }

        let lend = LaneLend::web_connect(
            record,
            "wss://relay.example.test",
            Arc::new(AtomicBool::new(true)),
        );
        let mut lane = SessionLane::new(lend);
        let mut pace = Pace::new(None);
        let mut now = origin + Duration::from_millis(50);
        pace.limit(pace_rate_bps / 1000, now);
        // Seed one stream round-trip sample (20 ms) so HostAttempt::poll can judge the probe.
        pace.sent(1, 1000, 1000, true, now);
        pace.handed_off(1, now);
        now += Duration::from_millis(20);
        pace.shown(1, now);

        let (link, outgoing) = LaneLink::in_memory();
        lane.link = Some(link);
        lane.max = MAX_DATAGRAM;
        let binding = host_ch.binding();

        let hello_sealed = page.datagram_hello_direct(1, MAX_DATAGRAM).expect("hello");
        let hello_plain = host_ch.open(&hello_sealed).expect("open hello");
        let rdx_guest::GuestMessage::Datagram(rdx_guest::datagram::FromPage::Hello(hello)) =
            rdx_guest::decode_message(&hello_plain).expect("decode hello")
        else {
            panic!("expected hello");
        };
        let answer_plain = lane
            .hello(hello, binding, true, u64::from(pace_rate_bps), now)
            .expect("lane hello");
        let answer_sealed = host_ch.seal(&answer_plain).expect("seal answer");
        assert!(matches!(
            page.take(&answer_sealed).expect("take answer"),
            rdx_guest::PageStep::Datagram(rdx_guest::LaneStep::Answered)
        ));

        let mut pair = DatagramPair { page, outgoing };
        // Drive the 5-PING probe to Pass, then switch to datagrams with keyframe 2.
        let mut passed = false;
        for _ in 0..10 {
            now += Duration::from_millis(25);
            let turned = lane.turn(true, now, &mut pace);
            if turned.key_owed {
                passed = true;
                break;
            }
            let page_us = lane.us(now);
            pair.drain_into_host(&mut lane, &mut pace, now, page_us);
        }
        assert!(passed, "5-PING probe must pass");

        let key_frame = Framed {
            number: 2,
            is_video: true,
            is_key: true,
            size: (1280, 720),
            codec: Some(VideoCodec::H264),
            captured: Some(now),
            access_unit: &[0x65u8; 400],
        };
        let Route::Datagrams(Some(switch_plain)) = lane.route(&key_frame, now, &mut pace) else {
            panic!("expected switch to datagrams on keyframe 2");
        };
        let switch_sealed = host_ch.seal(&switch_plain).expect("seal switch");
        assert!(matches!(
            pair.page.take(&switch_sealed).expect("take switch"),
            rdx_guest::PageStep::Datagram(rdx_guest::LaneStep::Switched { from: 2 })
        ));
        for _ in 0..4 {
            now += Duration::from_millis(20);
            let _ = lane.turn(true, now, &mut pace);
            let page_us = lane.us(now);
            pair.drain_into_host(&mut lane, &mut pace, now, page_us);
        }

        (lane, pace, pair, now)
    }

    fn sound_packet(seq: u32, payload_len: usize) -> Vec<u8> {
        rdx_guest::encode_sound(&rdx_guest::Sound {
            seq,
            capture_us: u64::from(seq) * 10_000,
            reset: seq == 1,
            pause: false,
            opus: vec![0x5Au8; payload_len],
        })
        .expect("encode sound")
    }

    #[tokio::test(start_paused = true)]
    async fn shared_pacer_serializes_retx_and_video_while_prioritizing_and_debiting_audio() {
        let origin = Instant::now();
        let mut record = DatagramRecord::new(origin);
        // 500 kbps seed -> Capacity seeded at 1 Mbps -> burst_shards = 2, 2*1148 B = 18.4 ms gap.
        let (mut lane, mut pace, mut pair, mut now) =
            setup_datagram_session(&mut record, origin, 500_000).await;
        // Trigger and flush the 50 ms tail PING on keyframe 2, then let its pacing gap elapse.
        now += Duration::from_millis(60);
        tokio::time::advance(Duration::from_millis(60)).await;
        let _ = lane.turn(true, now, &mut pace);
        now += Duration::from_millis(30);
        tokio::time::advance(Duration::from_millis(30)).await;
        while pair.outgoing.try_recv().is_ok() {}

        // 1. Queue 2 VIDEO_RETX packets and route a multi-burst VIDEO frame in the same turn.
        // With a shared Capacity pacing clock, flush_retx sends the 2 RETX shards and advances the
        // shared clock (~18.4 ms), so VIDEO must NOT burst on top of VIDEO_RETX at 2x pace_bps.
        lane.retx_queue
            .push_back(vec![0xAA; usize::from(MAX_DATAGRAM)]);
        lane.retx_queue
            .push_back(vec![0xBB; usize::from(MAX_DATAGRAM)]);
        let frame = Framed {
            number: 3,
            is_video: true,
            is_key: false,
            size: (1280, 720),
            codec: Some(VideoCodec::H264),
            captured: Some(now),
            access_unit: &[0x41u8; 6_000],
        };
        let _ = lane.turn(true, now, &mut pace);
        assert!(lane.retx_queue.is_empty(), "RETX burst should have drained");
        let _ = lane.route(&frame, now, &mut pace);
        let video_sealed_immediately = lane
            .sending
            .as_ref()
            .map_or(usize::MAX, FrameShards::sealed_shards);
        assert_eq!(
            video_sealed_immediately, 0,
            "VIDEO must yield to the shared Capacity clock right after a VIDEO_RETX burst instead of firing at 2x pace_bps"
        );

        // 2. AUDIO must STILL go immediately (never delayed behind VIDEO/RETX) while debiting
        // the shared clock further.
        let pace_before_audio = lane
            .pace_next_at
            .expect("shared pacer deadline scheduled while VIDEO is pending");
        let wake_before_audio = lane
            .wake_at(now)
            .expect("shared pacer wake scheduled while VIDEO is pending");
        let audio_msg = sound_packet(1, 160);
        assert!(lane.audio(&audio_msg, now, &mut pace));
        let pace_after_audio = lane
            .pace_next_at
            .expect("shared pacer deadline still scheduled");
        let wake_after_audio = lane
            .wake_at(now)
            .expect("shared pacer wake still scheduled");
        assert!(
            pace_after_audio > pace_before_audio && wake_after_audio > wake_before_audio,
            "AUDIO must debit its encrypted wire bytes against the shared pacing clock so VIDEO yields"
        );
        let mut received = Vec::new();
        while let Ok(pkt) = pair.outgoing.try_recv() {
            received.push(pkt.len());
        }
        assert!(
            received.iter().any(|&n| n < usize::from(MAX_DATAGRAM)),
            "AUDIO packet must transmit immediately without waiting on video pacing timer (received sizes: {received:?})"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn local_audio_drop_when_writer_full_reenables_audio_redundancy() {
        let origin = Instant::now();
        let mut record = DatagramRecord::new(origin);
        let (mut lane, mut pace, mut pair, mut now) =
            setup_datagram_session(&mut record, origin, 4_000_000).await;

        // Build >4 s of sustained clean feedback (with original video shards) so HostAttempt
        // disables [seq-1, seq] audio redundancy.
        for frame_id in 3..=13u32 {
            now += Duration::from_millis(450);
            tokio::time::advance(Duration::from_millis(450)).await;
            let frame = Framed {
                number: frame_id,
                is_video: true,
                is_key: false,
                size: (1280, 720),
                codec: Some(VideoCodec::H264),
                captured: Some(now),
                access_unit: &[0x41u8; 400],
            };
            let _ = lane.route(&frame, now, &mut pace);
            for _ in 0..3 {
                now += Duration::from_millis(4);
                tokio::time::advance(Duration::from_millis(4)).await;
                let _ = lane.turn(true, now, &mut pace);
                let page_us = lane.us(now);
                pair.drain_into_host(&mut lane, &mut pace, now, page_us);
            }
            let out = pair
                .page
                .datagram_timer(lane.us(now + Duration::from_millis(50)));
            for mut reply in out.datagrams {
                let _ = lane.lane_event(
                    LaneEvent::Datagram(std::mem::take(&mut reply)),
                    now + Duration::from_millis(50),
                    &mut pace,
                );
            }
        }

        // Send seq 1 and seq 2 on the clean path: seq 2 must go as a single copy (redundancy OFF).
        assert!(
            !lane.ask(now).audio_redundant,
            "LaneAsk must report audio redundancy OFF once HostAttempt reaches proven-clean state"
        );
        let a1 = sound_packet(1, 80);
        let a2 = sound_packet(2, 80);
        assert!(lane.audio(&a1, now, &mut pace));
        assert!(lane.audio(&a2, now, &mut pace));
        let page_us = lane.us(now);
        let sizes_before_drop = pair.drain_into_host(&mut lane, &mut pace, now, page_us);
        let single_len = a2.len() + 28; // 17 header + 80 opus + 28 AEAD/header
        assert!(
            sizes_before_drop.contains(&single_len),
            "clean path should disable audio redundancy (expected single len {single_len}, got {sizes_before_drop:?})"
        );

        // Saturate the lane writer channel so link.room() == 0, then send seq 3 so
        // SessionLane::audio drops it locally.
        now += Duration::from_millis(10);
        {
            let link = lane.link.as_ref().expect("link open");
            while link.room() > 0 {
                assert!(link.send(vec![0u8; 16]));
            }
            assert_eq!(link.room(), 0);
        }
        let a3 = sound_packet(3, 80);
        assert!(lane.audio(&a3, now, &mut pace));
        assert!(
            lane.ask(now).audio_redundant,
            "LaneAsk must report audio redundancy ON immediately after local audio drop"
        );

        // Drain the filler packets, then send seq 4 and seq 5.
        while pair.outgoing.try_recv().is_ok() {}
        now += Duration::from_millis(10);
        let a4 = sound_packet(4, 80);
        let a5 = sound_packet(5, 80);
        assert!(lane.audio(&a4, now, &mut pace));
        assert!(lane.audio(&a5, now, &mut pace));
        let mut sizes_after_drop = Vec::new();
        while let Ok(pkt) = pair.outgoing.try_recv() {
            sizes_after_drop.push(pkt.len());
        }
        let bundled_len = a4.len() + a5.len() + 28;
        assert!(
            sizes_after_drop.contains(&bundled_len),
            "local audio drop on full writer must call note_audio_drop and re-enable [seq-1, seq] bundling (expected bundled len {bundled_len}, got {sizes_after_drop:?})"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn datagram_wire_accounting_credits_audio_and_ping_so_narrow_load_allows_queue_cut() {
        let origin = Instant::now();
        let mut record = DatagramRecord::new(origin);
        // 1 Mbps link: LOWER_SPENT = 50% = 500 kbps = 62.5 KB/s.
        let (mut lane, mut pace, mut pair, mut now) =
            setup_datagram_session(&mut record, origin, 1_000_000).await;
        let mut frame_id = 3u32;
        let start = now;
        // Drive 600 ms of light video (~275 kbps wire < 500 kbps) + 100 pps redundant audio
        // (~300 kbps wire) so total wire > 575 kbps (> 50% of 1 Mbps), while video alone < 50%.
        for tick in 0..60u32 {
            now = start + Duration::from_millis(u64::from(tick + 1) * 10);
            tokio::time::advance(Duration::from_millis(10)).await;
            pace.turn(now, false);
            let audio_msg = sound_packet(tick + 1, 160);
            assert!(lane.audio(&audio_msg, now, &mut pace));
            if tick % 10 == 0 {
                let frame = Framed {
                    number: frame_id,
                    is_video: true,
                    is_key: false,
                    size: (1280, 720),
                    codec: Some(VideoCodec::H264),
                    captured: Some(now),
                    access_unit: &[0x41u8; 300],
                };
                frame_id += 1;
                let _ = lane.route(&frame, now, &mut pace);
            }
            let _ = lane.turn(true, now, &mut pace);
            let page_us = lane.us(now);
            pair.drain_into_host(&mut lane, &mut pace, now, page_us);
            if tick % 10 == 5 {
                let out = pair.page.datagram_timer(lane.us(now));
                for mut reply in out.datagrams {
                    let _ = lane.lane_event(
                        LaneEvent::Datagram(std::mem::take(&mut reply)),
                        now,
                        &mut pace,
                    );
                }
            }
        }
        // Let accumulated synthetic-burst pacing debt drain before sending the 4 delayed frames
        // whose authentic PageSession FEEDBACK reports a real +60 ms OWD queue.
        let drain_wait = MAX_PACE_DEBT + Duration::from_millis(10);
        now += drain_wait;
        tokio::time::advance(drain_wait).await;
        let rate_before = pace.rate().bits_per_second;
        for _ in 0..4 {
            now += Duration::from_millis(100);
            tokio::time::advance(Duration::from_millis(100)).await;
            pace.turn(now, false);
            let _ = lane.route(
                &Framed {
                    number: frame_id,
                    is_video: true,
                    is_key: false,
                    size: (1280, 720),
                    codec: Some(VideoCodec::H264),
                    captured: Some(now),
                    access_unit: &[0x41u8; 300],
                },
                now,
                &mut pace,
            );
            frame_id += 1;
            let mut burst_now = now;
            for _ in 0..3 {
                let _ = lane.turn(true, burst_now, &mut pace);
                if lane.sending.is_none() {
                    break;
                }
                burst_now += Duration::from_millis(20);
                tokio::time::advance(Duration::from_millis(20)).await;
            }
            let delayed_page_us = lane.us(now) + 60_000;
            pair.drain_into_host(
                &mut lane,
                &mut pace,
                now + Duration::from_millis(60),
                delayed_page_us,
            );
            let out = pair.page.datagram_timer(delayed_page_us + 40_000);
            for mut reply in out.datagrams {
                let _ = lane.lane_event(
                    LaneEvent::Datagram(std::mem::take(&mut reply)),
                    now + Duration::from_millis(100),
                    &mut pace,
                );
            }
        }
        assert!(
            pace.rate().bits_per_second < rate_before,
            "wire-byte accounting for video+audio+ping must allow Load::can_be_cause() to cut on 60 ms queue (before={rate_before}, after={})",
            pace.rate().bits_per_second
        );
    }
}
