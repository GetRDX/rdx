//! The host's side of the lane, sans IO (§3, §5, §7, §9.2-§9.4): [`HostLane`] holds the stream's rules for one
//! stream connection and its one open [`HostAttempt`]; [`Record`] is the link's count of fallbacks across
//! reconnects. Times are the host's clock in µs, which the caller keeps; nothing here sleeps, reads a clock or
//! opens a socket.
//!
//! What a session does with them (U5): read HELLO and SILENT with [`crate::decode_message`] and hand them to
//! [`HostLane::hello`] and [`HostLane::silent`]; seal [`HostLane`]'s stream messages through its Noise channel, behind
//! a frame's messages; call [`HostAttempt::poll`] and [`HostAttempt::next_ping`] at [`HostAttempt::next_wake`];
//! hand each lane message to [`HostAttempt::take`]; seal frames with [`HostAttempt::frame`] and
//! [`HostAttempt::seal_burst`], sound with [`HostAttempt::audio`]. The pace (§8.1, §8.2) is the session's: the
//! events carry the signals it needs as plain values.

use std::{collections::VecDeque, sync::Arc};

use rdx_datagram::{
    fec::RsEncoder, Feedback, Recover, ShardHeader, FLAG_KEY, FLAG_PARITY, FLAG_RECOVERY, MAX_K,
    OVERHEAD, SHARD_HEADER_LEN,
};

use super::input::{decode_input_body, InputReceiver, INPUT_ACK_BODY};
use super::keys::{Ephemeral, Schedule};
use super::packet::{
    self, coordinated_recovery_frames, observe_frame_interval, shard_size, FramePrefix, GuestNack,
    GuestPing, GuestPong, HostReceives, Received, Receiver, Sender, COMPACT_PING_BODY, MAX_BLOB,
    PONG_CAP_AUDIO_RED, PONG_CAP_COMPACT_PING, PREFIX_LEN, RECOVERY_FRAMES_MIN,
};
use super::parity::Parity;
use super::stream::{
    Answer, Fallback, Hello, Over, Path, Refusal, Silent, Switch, HELLO_LEN, MIN_DATAGRAM,
};
use crate::{decode_mic_audio, HandshakeError, Media, MicAudio};

const MS: u64 = 1_000;
const SECOND: u64 = 1_000_000;
pub const PROBE_PING_EVERY: u64 = 20 * MS;
pub const PROBE_PONGS: usize = 5;
pub const PROBE_SPAN: u64 = SECOND;
pub const PROBE_MARGIN: u64 = 50 * MS;
pub const PROBE_LIMIT: u64 = 3 * SECOND;
pub const KEY_WAIT: u64 = SECOND;
pub const KEEPALIVE: u64 = 250 * MS;
pub const TAIL_PING_AFTER: u64 = 50 * MS;
/// Full-MTU PMTUD probe cadence when compact PING/PONG is negotiated and no full-size VIDEO flowed.
pub const PMTUD_PROBE_INTERVAL: u64 = 5 * SECOND;
/// Compact E2E RTT refresh PING cadence during steady >= 21 fps video (where `TAIL_PING_AFTER`
/// never fires), keeping authenticated E2E `srtt_us` fresh without carrier-RTT clobbering.
pub const E2E_RTT_PING_INTERVAL: u64 = 1_500 * MS;
/// Sustained proven-clean feedback duration before disabling `[seq-1, seq]` audio redundancy.
const AUDIO_RED_CLEAN_HOLD: u64 = 4 * SECOND;
/// Maximum feedback age for proven-clean audio gating (still screen -> stale -> redundancy ON).
const AUDIO_RED_FEEDBACK_STALE: u64 = 2 * SECOND;
/// Unanswered post-probe PING age bounds before declaring a PING lost (forces audio redundancy ON).
const PING_LOSS_MIN_US: u64 = 250 * MS;
const PING_LOSS_MAX_US: u64 = 2 * SECOND;
const PING_REORDER_MARGIN_US: u64 = 40 * MS;
/// Base silence timeout (2 s); scales with RTT as `clamp(8 * srtt, SILENCE, SILENCE_MAX)` so
/// high-RTT WAN/cellular links are not falsely kicked off datagrams.
pub const SILENCE: u64 = 2 * SECOND;
/// Ceiling for RTT-scaled silence timeout (8 s).
pub const SILENCE_MAX: u64 = 8 * SECOND;
pub const RECOVER_KEYS: usize = 10;
/// Honoured RECOVER key frames within [`STORM_WINDOW`] tolerated before falling back as `Storm`.
/// Raised from 3-in-2s to 8-in-4s (while staying below `RECOVER_KEYS = 10/s` so real decode-error
/// storms still trip promptly) so transient bursty 2–5% WAN loss stays on datagrams with NACK and
/// parity adaptation instead of being banished to TCP WebSocket.
pub const STORM_KEYS: usize = 8;
pub const STORM_WINDOW: u64 = 4 * SECOND;
pub const RETRY_FIRST: u64 = 10 * SECOND;
pub const RETRY_SECOND: u64 = 60 * SECOND;
/// Periodic backoff cap after repeated fallbacks (2 min), replacing permanent disable so a link
/// recovers back to datagrams once poor-network conditions clear.
pub const RETRY_MAX: u64 = 120 * SECOND;
pub const RETRY_SLACK: u64 = SECOND;
/// The quality cap of a key frame asked after a lost key frame (§6.4).
pub const CONSTRAINED_MAX_QP: u8 = 44;
/// Frames whose shards go in one burst at most (§8.3).
pub const BURST_SHARDS: usize = 16;
/// Key frame ids kept to tell whether a lost frame was one.
const KEYS_KEPT: usize = 32;
/// Minimum recent frames kept in the host shard history ring for 1-round `NACK` -> `VIDEO_RETX`
/// (scales dynamically from 8 up to 24 frames with `srtt + jitter` and observed frame cadence).
const RETX_HISTORY_FRAMES: usize = RECOVERY_FRAMES_MIN;
/// Maximum retained shard bytes across the host NACK history ring (2 MiB).
const RETX_HISTORY_BYTES: usize = 2 * 1024 * 1024;
/// Maximum retransmitted shards emitted in response to one `NACK` packet (aligned with `NACK_MAX_INDICES`).
const RETX_MAX_PER_NACK: usize = packet::NACK_MAX_INDICES;
/// Maximum total retransmitted shards ever emitted for a single retained frame.
const RETX_MAX_PER_FRAME: usize = RETX_MAX_PER_NACK;
/// Minimum length of a tag-11 sound message header + 1 Opus byte.
const SOUND_HEADER_LEN: usize = 17;
const SOUND_TAG: u8 = 11;
const SOUND_RESET: u8 = 1;
const SOUND_PAUSE: u8 = 2;

/// The link's record of datagram attempts, kept across the link's sessions and reconnects (§9.2, §9.4).
#[derive(Debug, Default, Clone)]
pub struct Record {
    fallbacks: u8,
    /// The earliest time of the next attempt, after a fallback.
    earliest: Option<u64>,
}

impl Record {
    /// Periodic backoff replaces permanent disable: a link always remains eligible to retry after
    /// its backoff elapses (`is_early` enforces the wait).
    pub fn is_off(&self) -> bool {
        false
    }

    /// Whether a HELLO at `now` is sooner than the record allows, by the wait less RETRY_SLACK (§9.4).
    pub fn is_early(&self, now: u64) -> bool {
        self.earliest.is_some_and(|earliest| now < earliest)
    }

    /// Counts a fallback at `now`: waits `RETRY_FIRST` (10 s), `RETRY_SECOND` (60 s), then caps
    /// at periodic `RETRY_MAX` (120 s) so transient poor-network episodes recover automatically.
    pub fn count_fallback(&mut self, now: u64) {
        self.fallbacks = self.fallbacks.saturating_add(1);
        let wait = match self.fallbacks {
            1 => RETRY_FIRST,
            2 => RETRY_SECOND,
            _ => RETRY_MAX,
        };
        self.earliest = Some((now + wait).saturating_sub(RETRY_SLACK));
    }

    /// The seam a later unit narrows (§15): the link may attach a lane when it is not Off and holds an offer.
    pub fn may_attach(&self, holds_offer: bool) -> bool {
        !self.is_off() && holds_offer
    }

    pub fn fallbacks(&self) -> u8 {
        self.fallbacks
    }
}

/// What the host knows when a HELLO comes, to answer it (§3.2).
#[derive(Debug, Clone, Copy)]
pub struct Grounds {
    /// The link's record says Off.
    pub is_off: bool,
    /// The HELLO is sooner than the record allows ([`Record::is_early`]).
    pub is_early: bool,
    /// The attached lane's offer `max`, or None with no attached lane for this pipe.
    pub lane_max: Option<u16>,
    /// The session sends video: a video codec was chosen and it has not turned to JPEG.
    pub is_video: bool,
    /// [`crate::Channel::binding`] of the stream the HELLO came on.
    pub binding: [u8; 32],
}

/// The host's answer to one HELLO.
pub struct Answered {
    /// The ANSWER's plaintext, for the stream's Noise channel.
    pub message: Vec<u8>,
    /// The refusal it carries, or None when the attempt was accepted (it is then [`HostLane::attempt`]).
    pub refusal: Option<Refusal>,
}

/// What a SILENT asks of the host (§3.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Silenced {
    /// End the open attempt for this reason: OVER from Probing, the SWITCH to the stream from Datagram.
    End(Fallback),
    /// It crossed the attempt's end, or came while the host already leaves Datagram: nothing to do.
    Ignore,
}

/// The stream's datagram rules for one stream connection (§3), and its open attempt.
#[derive(Default)]
pub struct HostLane {
    last_hello: Option<u8>,
    attempt: Option<HostAttempt>,
    /// The attempt ended last, and whether a SILENT for it was read.
    ended: Option<(u8, bool)>,
    /// Whether the active attempt accepts viewer-to-host `MIC_AUDIO` (`0x31`) datagrams.
    takes_mic: bool,
}

impl HostLane {
    /// The open, accepted attempt.
    pub fn attempt(&mut self) -> Option<&mut HostAttempt> {
        self.attempt.as_mut()
    }

    /// Enables or disables accepting `0x31` `MIC_AUDIO` datagrams on the current and future
    /// attempts of this lane (default `false`; dropped pre-AEAD unless active).
    pub fn set_takes_mic(&mut self, takes: bool) {
        self.takes_mic = takes;
        if let Some(attempt) = self.attempt.as_mut() {
            attempt.set_takes_mic(takes);
        }
    }

    pub fn takes_mic(&self) -> bool {
        self.takes_mic
    }

    /// Answers a HELLO (§3.1, §3.2). Malformed, which ends the session, while an attempt is open or for an attempt
    /// that is not the previous one's + 1 (the first of a stream connection may be any). A refusal ends the attempt
    /// at once, so it is the one ended last: a SILENT the page sent before it read the refusal crosses it (§3.5).
    pub fn hello(
        &mut self,
        hello: Hello,
        now: u64,
        grounds: Grounds,
    ) -> Result<Answered, HandshakeError> {
        let is_next = self
            .last_hello
            .is_none_or(|last| last.wrapping_add(1) == hello.attempt);
        if self.attempt.is_some() || !is_next {
            return Err(HandshakeError::Malformed);
        }
        self.last_hello = Some(hello.attempt);
        // A SILENT for an attempt before this HELLO came ahead of it on the stream, or never comes.
        self.ended = None;
        let answered = self.answer(hello, now, grounds)?;
        if answered.refusal.is_some() {
            self.ended = Some((hello.attempt, false));
        }
        Ok(answered)
    }

    fn answer(
        &mut self,
        hello: Hello,
        now: u64,
        grounds: Grounds,
    ) -> Result<Answered, HandshakeError> {
        let refuse = |refusal| {
            let message = Answer::Refused {
                attempt: hello.attempt,
                refusal,
            }
            .encode()?;
            Ok(Answered {
                message,
                refusal: Some(refusal),
            })
        };
        let size = grounds.lane_max.map(|max| hello.size.min(max) & !1);
        let refusal = if grounds.is_off {
            Some(Refusal::Off)
        } else if grounds.is_early {
            Some(Refusal::Early)
        } else if size.is_none() {
            Some(Refusal::NoLane)
        } else if !grounds.is_video {
            Some(Refusal::NotVideo)
        } else if size.is_some_and(|size| size < MIN_DATAGRAM) {
            Some(Refusal::Size)
        } else {
            None
        };
        if let Some(refusal) = refusal {
            return refuse(refusal);
        }
        let Some(size) = size else {
            return refuse(Refusal::NoLane);
        };
        // A random source that fails refuses this attempt and leaves the session on the stream (§9.3): no lane
        // this time, and no fallback counted, since nothing about the path failed.
        let Ok(own) = Ephemeral::generate() else {
            return refuse(Refusal::NoLane);
        };
        let Some(shared) = own.agree(&hello.public) else {
            return refuse(Refusal::BadKey);
        };
        let Ok(channel) = random_channel() else {
            return refuse(Refusal::NoLane);
        };
        let message = Answer::Accepted {
            attempt: hello.attempt,
            channel,
            size,
            public: own.public(),
        }
        .encode()?;
        let hello_bytes: [u8; HELLO_LEN] = hello.encode()?;
        let answer_bytes = message.as_slice().try_into().expect("an accepted answer");
        let schedule = Schedule::derive(&grounds.binding, &hello_bytes, answer_bytes, &shared);
        let mut attempt = HostAttempt::new(hello.attempt, channel, size, schedule, now);
        attempt.set_takes_mic(self.takes_mic);
        self.attempt = Some(attempt);
        Ok(Answered {
            message,
            refusal: None,
        })
    }

    /// Reads a SILENT (§3.5). Malformed for one that names no attempt ever, an older one, or a second for one.
    pub fn silent(&mut self, silent: Silent) -> Result<Silenced, HandshakeError> {
        if let Some(open) = self
            .attempt
            .as_mut()
            .filter(|open| open.attempt == silent.attempt)
        {
            if open.silent_read {
                return Err(HandshakeError::Malformed);
            }
            open.silent_read = true;
            return Ok(if open.is_leaving() {
                Silenced::Ignore
            } else {
                Silenced::End(silent.reason.fallback())
            });
        }
        match &mut self.ended {
            Some((attempt, read)) if *attempt == silent.attempt && !*read => {
                *read = true;
                Ok(Silenced::Ignore)
            }
            _ => Err(HandshakeError::Malformed),
        }
    }

    /// Ends the open attempt while video is on the stream (§3.4): the OVER's plaintext, None with no such attempt.
    /// The attempt's keys are dropped here.
    pub fn over(&mut self, reason: Fallback) -> Option<Vec<u8>> {
        if self.attempt.as_ref()?.is_switched() {
            return None;
        }
        let attempt = self.attempt.take()?;
        self.ended = Some((attempt.attempt, attempt.silent_read));
        Some(
            Over {
                attempt: attempt.attempt,
                reason,
            }
            .encode()
            .to_vec(),
        )
    }

    /// Ends the open attempt that sent video on datagrams (§3.3): the SWITCH to the stream from `from`, the next
    /// frame's number. None with no such attempt, or for a frame not above its SWITCH to datagrams. The keys are
    /// dropped here.
    pub fn switch_to_stream(&mut self, from: u32, reason: Fallback) -> Option<Vec<u8>> {
        let switched = self.attempt.as_ref()?.switched_from()?;
        if from <= switched {
            return None;
        }
        let attempt = self.attempt.take()?;
        self.ended = Some((attempt.attempt, attempt.silent_read));
        Switch {
            attempt: attempt.attempt,
            to: Path::Stream(reason),
            from,
        }
        .encode()
        .ok()
        .map(|bytes| bytes.to_vec())
    }
}

fn random_channel() -> Result<u32, HandshakeError> {
    loop {
        let mut bytes = [0u8; 4];
        getrandom::getrandom(&mut bytes).map_err(|_| HandshakeError::Failed)?;
        let channel = u32::from_be_bytes(bytes);
        if channel != 0 {
            return Ok(channel);
        }
    }
}

/// What [`HostAttempt::poll`] decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// The probe passed: ask a key frame now and keep it owed until one comes back (§9.2).
    Pass,
    /// End the attempt while video is on the stream: [`HostLane::over`].
    Over(Fallback),
    /// Leave Datagram for this reason (§9.3): stop sending datagrams, ask F' and then
    /// [`HostLane::switch_to_stream`].
    Leave(Fallback),
}

/// The pace's signals from one applied FEEDBACK (§8.1, §8.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeedbackSignals {
    pub feedback: Feedback,
    /// The page saw a shard of every frame up to here, or of a newer one: these count as delivered.
    pub seen_through: u32,
    /// Every frame up to here is answered (seen, or counted lost after a PING said it went).
    pub answered_through: u32,
    /// (frame, owd_us) from the first FEEDBACK naming this frame as owd_frame_id.
    pub owd: Option<(u32, i32)>,
    /// Loss events since the FEEDBACK applied before.
    pub new_loss_events: u32,
    /// The spread sample, the first time FEEDBACK carries it.
    pub spread: Option<SpreadSample>,
}

impl FeedbackSignals {
    /// Highest video frame completely reassembled by the page (authoritative completion boundary).
    pub fn last_complete_frame_id(&self) -> u32 {
        self.feedback.last_complete_frame_id
    }

    /// Cumulative completed video frames reported by the page.
    pub fn frames_complete(&self) -> u32 {
        self.feedback.frames_complete
    }
}

/// FEEDBACK's spread sample (Direct §5.11, for §8.3's capacity estimate).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpreadSample {
    pub frame: u32,
    pub shards: u16,
    pub recv_spread_us: u32,
    pub send_spread_us: u32,
}

/// A key frame a RECOVER asks for (§6.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyAsk {
    /// The lost frame was a key frame: ask with [`CONSTRAINED_MAX_QP`].
    pub constrained: bool,
}

/// What one lane message from the page came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostEvent {
    /// Dropped before AEAD or failed to open; counted, nothing else changes.
    Dropped,
    /// Opened, and nothing the session acts on.
    Heard,
    /// A PONG for one of this attempt's PINGs: its round trip in µs.
    RoundTrip(u64),
    Feedback(FeedbackSignals),
    /// A RECOVER, which answers every frame up to `answered_through`; `ask` when it is honoured.
    Recover {
        answered_through: u32,
        ask: Option<KeyAsk>,
    },
    /// Sealed `VIDEO_RETX` packets answering a page shard `NACK`.
    Retransmit(Vec<Vec<u8>>),
    /// Decoded guest input actions from an `INPUT` datagram and the sealed `INPUT_ACK` reply.
    Input {
        items: Vec<Media>,
        ack: Vec<u8>,
    },
    /// Validated viewer-to-host `MIC_AUDIO` (`0x31`) Opus frame opened while microphone forwarding
    /// is active.
    MicAudio(MicAudio),
}

/// The counts `guest_session` takes from an attempt (§14).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HostCounts {
    pub bytes: u64,
    pub video_bytes: u64,
    pub parity_bytes: u64,
    pub retx_bytes: u64,
    pub ping_bytes: u64,
    pub audio_bytes: u64,
    pub input_ack_bytes: u64,
    pub dropped: u64,
    pub recovers: u64,
    pub recover_keys: u64,
    pub loss_events: u32,
}

enum Phase {
    Probing,
    /// The probe passed at this time: a key frame is owed.
    Passed(u64),
    /// SWITCH to datagrams from this frame was queued at this time.
    Datagram {
        from: u32,
        since: u64,
    },
    /// Leaving Datagram after a SWITCH to datagrams from this frame.
    Leaving {
        from: u32,
    },
}

#[derive(Clone)]
struct ShardData {
    id: u32,
    flags: u8,
    k: usize,
    m: usize,
    frame_bytes: u32,
    shard: usize,
    bytes: Arc<Vec<u8>>,
}

struct RetainedFrame {
    data: ShardData,
    /// Number of shards already sealed and handed to the writer (`<= k + m`).
    sealed: usize,
    /// Per-shard flags preventing any shard index from being retransmitted more than once per frame.
    retransmitted: Vec<bool>,
    /// Remaining per-frame retransmit budget (`<= RETX_MAX_PER_FRAME`).
    retx_remaining: usize,
}

/// One accepted attempt on the host: its keys, the probe, the frames it seals and what it hears.
pub struct HostAttempt {
    attempt: u8,
    size: u16,
    started: u64,
    /// Monotonic host clock in µs observed across calls (for `audio()` callers without a timestamp).
    last_clock_us: u64,
    phase: Phase,
    send: Sender,
    receive: Receiver<HostReceives>,
    silent_read: bool,
    /// PINGs of the last PROBE_SPAN: (seq, t1, expected_body_len).
    pings: VecDeque<(u32, i64, usize)>,
    /// Unanswered post-probe PINGs `(seq, sent_at)` tracked for lost-PING detection.
    datagram_pings_in_flight: VecDeque<(u32, u64)>,
    ping_seq: u32,
    /// Round trips of distinct PINGs answered: (seq, t1, rtt).
    answered: VecDeque<(u32, i64, u64)>,
    /// Host-measured smoothed RTT in µs from PING/PONG exchanges.
    srtt_us: Option<u64>,
    /// Smoothed RTT variation in µs from PING/PONG exchanges (for coordinated recovery horizon).
    rtt_jitter_us: u64,
    /// Whether the page advertised support for bundled `[seq-1, seq]` `AUDIO` redundancy in PONG.
    peer_supports_audio_red: bool,
    /// Whether the page advertised support for compact 64-byte post-probe PING/PONG in PONG.
    peer_supports_compact_ping: bool,
    /// Most recent audio packet `(seq, is_pause, raw_tag11_bytes)` for `seq-1` redundancy.
    last_audio: Option<(u32, bool, Vec<u8>)>,
    /// When the most recent applied `FEEDBACK` arrived (stale/absent -> audio redundancy ON).
    last_feedback_at: Option<u64>,
    /// Start of uninterrupted proven-clean feedback (`None` forces audio redundancy ON).
    audio_clean_since: Option<u64>,
    /// Clean original shards accounted since `audio_clean_since` (must be `> 0` before disabling).
    audio_clean_shards: u64,
    last_ping_at: Option<u64>,
    last_video_at: Option<u64>,
    /// Most recent full-MTU packet sealed (probe/PMTUD PING or VIDEO shard).
    last_fullsize_at: Option<u64>,
    /// Most recent video frame timestamp and smoothed inter-frame interval in µs.
    last_frame_at: Option<u64>,
    frame_interval_us: Option<u64>,
    /// The last frame whose every shard was sealed, and when, until a tail PING went for it.
    tail: Option<(u32, u64)>,
    last_sent_frame_id: u32,
    last_heard: Option<u64>,
    parity: Parity,
    rs_encoder: RsEncoder,
    last_feedback_pn: Option<u64>,
    last_feedback: Feedback,
    keys_sent: VecDeque<u32>,
    key_unasked: bool,
    recovery_owed: bool,
    honoured: VecDeque<u64>,
    /// Bounded shard history ring for 1-round `NACK` -> `VIDEO_RETX`.
    history: VecDeque<RetainedFrame>,
    history_bytes: usize,
    /// Ordered/deduplicated receiver for `INPUT` datagrams.
    input: InputReceiver,
    counts: HostCounts,
    failed: Option<Fallback>,
}

impl HostAttempt {
    fn new(attempt: u8, channel: u32, size: u16, schedule: Schedule, now: u64) -> Self {
        let keys = schedule.host();
        Self {
            attempt,
            size,
            started: now,
            last_clock_us: now,
            phase: Phase::Probing,
            send: Sender::new(keys.send, channel),
            receive: Receiver::new(keys.receive, channel, size, HostReceives::default()),
            silent_read: false,
            pings: VecDeque::new(),
            datagram_pings_in_flight: VecDeque::new(),
            ping_seq: 0,
            answered: VecDeque::new(),
            srtt_us: None,
            rtt_jitter_us: 0,
            peer_supports_audio_red: false,
            peer_supports_compact_ping: false,
            last_audio: None,
            last_feedback_at: None,
            audio_clean_since: None,
            audio_clean_shards: 0,
            last_ping_at: None,
            last_video_at: None,
            last_fullsize_at: None,
            last_frame_at: None,
            frame_interval_us: None,
            tail: None,
            last_sent_frame_id: 0,
            last_heard: None,
            parity: Parity::default(),
            rs_encoder: RsEncoder::new(),
            last_feedback_pn: None,
            last_feedback: Feedback::default(),
            keys_sent: VecDeque::new(),
            key_unasked: false,
            recovery_owed: false,
            honoured: VecDeque::new(),
            history: VecDeque::with_capacity(RETX_HISTORY_FRAMES),
            history_bytes: 0,
            input: InputReceiver::default(),
            counts: HostCounts::default(),
            failed: None,
        }
    }

    /// RTT-scaled silence timeout: `clamp(8 * srtt, SILENCE (2 s), SILENCE_MAX (8 s))`.
    pub fn silence_timeout(&self) -> u64 {
        self.srtt_us
            .unwrap_or(0)
            .saturating_mul(8)
            .clamp(SILENCE, SILENCE_MAX)
    }

    /// The datagram size the ANSWER named.
    pub fn size(&self) -> u16 {
        self.size
    }

    pub fn counts(&self) -> HostCounts {
        self.counts
    }

    /// Enables or disables accepting `0x31` `MIC_AUDIO` datagrams on this attempt (dropped
    /// pre-AEAD when `false`).
    pub fn set_takes_mic(&mut self, takes: bool) {
        self.receive.table_mut().takes_mic = takes;
    }

    pub fn takes_mic(&self) -> bool {
        self.receive.table().takes_mic
    }

    /// Current coordinated NACK shard-history frame limit (`8..=24` frames, matching page
    /// reassembly's retention depth while preserving `RETX_HISTORY_BYTES = 2 MiB`).
    pub fn retx_history_limit(&self) -> usize {
        coordinated_recovery_frames(self.srtt_us, self.rtt_jitter_us, self.frame_interval_us)
    }

    /// Whether `[seq-1, seq]` audio redundancy is currently active at host clock `now` in µs.
    pub fn is_audio_redundant(&self, now: u64) -> bool {
        self.should_bundle_audio(now)
    }

    /// Records a local audio send drop (e.g. `link.room() == 0` in `SessionLane::audio`) and
    /// immediately forces `[seq-1, seq]` audio redundancy ON until sustained clean feedback returns.
    pub fn note_audio_drop(&mut self, now_us: u64) {
        self.last_clock_us = self.last_clock_us.max(now_us);
        self.mark_audio_impairment();
    }

    fn mark_audio_impairment(&mut self) {
        self.audio_clean_since = None;
        self.audio_clean_shards = 0;
    }

    fn ping_loss_timeout(&self) -> u64 {
        self.srtt_us
            .unwrap_or(100 * MS)
            .saturating_mul(2)
            .clamp(PING_LOSS_MIN_US, PING_LOSS_MAX_US)
    }

    fn has_lost_ping(&self, now: u64) -> bool {
        let timeout = self.ping_loss_timeout();
        self.datagram_pings_in_flight
            .front()
            .is_some_and(|(_, sent)| now.saturating_sub(*sent) >= timeout)
    }

    fn prune_lost_pings(&mut self, now: u64) {
        let timeout = self.ping_loss_timeout();
        let mut lost = false;
        while self
            .datagram_pings_in_flight
            .front()
            .is_some_and(|(_, sent)| now.saturating_sub(*sent) >= timeout)
        {
            self.datagram_pings_in_flight.pop_front();
            lost = true;
        }
        if lost {
            self.mark_audio_impairment();
        }
    }

    fn should_bundle_audio(&self, now: u64) -> bool {
        if !self.peer_supports_audio_red {
            return false;
        }
        let proven_clean = !self.has_lost_ping(now)
            && self
                .last_feedback_at
                .is_some_and(|at| now.saturating_sub(at) <= AUDIO_RED_FEEDBACK_STALE)
            && self
                .audio_clean_since
                .is_some_and(|since| now.saturating_sub(since) >= AUDIO_RED_CLEAN_HOLD)
            && self.audio_clean_shards > 0;
        !proven_clean
    }

    /// Whether video goes on datagrams: SWITCH to datagrams was queued and the host is not leaving.
    pub fn is_on_datagrams(&self) -> bool {
        matches!(self.phase, Phase::Datagram { .. })
    }

    fn is_leaving(&self) -> bool {
        matches!(self.phase, Phase::Leaving { .. })
    }

    fn is_switched(&self) -> bool {
        self.switched_from().is_some()
    }

    fn switched_from(&self) -> Option<u32> {
        match self.phase {
            Phase::Datagram { from, .. } | Phase::Leaving { from } => Some(from),
            _ => None,
        }
    }

    /// The parity rule's r for a frame, per mille: the picture's target is the rate ÷ (1 + r) (§8.2).
    pub fn ratio_permille(&self, now: u64, key: bool) -> u64 {
        self.parity.ratio_permille(now, key)
    }

    /// The rules that end or move the attempt at `now` (§5.5, §9.2, §9.3). `stream_least_rtt` is the stream's
    /// least round trip over ten seconds of Shown, None while none is measured.
    pub fn poll(&mut self, now: u64, stream_least_rtt: Option<u64>) -> Option<Verdict> {
        self.last_clock_us = self.last_clock_us.max(now);
        if self.is_on_datagrams() {
            self.prune_lost_pings(now);
        }
        let failed = self
            .failed
            .or_else(|| self.receive.is_forged().then_some(Fallback::Forged));
        match self.phase {
            Phase::Probing | Phase::Passed(_) if failed.is_some() => failed.map(Verdict::Over),
            Phase::Probing if now.saturating_sub(self.started) >= PROBE_LIMIT => {
                Some(Verdict::Over(Fallback::Probe))
            }
            Phase::Probing => {
                let least = stream_least_rtt?;
                let passed = self.probe_median(now)? <= least + PROBE_MARGIN;
                if passed {
                    self.phase = Phase::Passed(now);
                }
                passed.then_some(Verdict::Pass)
            }
            Phase::Passed(at) if now.saturating_sub(at) >= KEY_WAIT => {
                Some(Verdict::Over(Fallback::Host))
            }
            Phase::Datagram { since, .. } => {
                let quiet_from = self.last_heard.map_or(since, |heard| heard.max(since));
                let silence = self.silence_timeout();
                let reason = failed
                    .or_else(|| self.is_storm(now).then_some(Fallback::Storm))
                    .or_else(|| {
                        (now.saturating_sub(quiet_from) >= silence).then_some(Fallback::Quiet)
                    });
                reason.map(Verdict::Leave)
            }
            _ => None,
        }
    }

    /// The median round trip of distinct PINGs sent within PROBE_SPAN, once PROBE_PONGS came back.
    fn probe_median(&mut self, now: u64) -> Option<u64> {
        let since = now.saturating_sub(PROBE_SPAN) as i64;
        self.answered.retain(|(_, t1, _)| *t1 >= since);
        if self.answered.len() < PROBE_PONGS {
            return None;
        }
        let mut trips: Vec<u64> = self.answered.iter().map(|(_, _, rtt)| *rtt).collect();
        trips.sort_unstable();
        Some(trips[trips.len() / 2])
    }

    fn is_storm(&mut self, now: u64) -> bool {
        let since = now.saturating_sub(STORM_WINDOW);
        self.honoured.retain(|at| *at >= since);
        self.honoured.len() > STORM_KEYS
    }

    /// The key frame owed since the pass came back as frame `from`: SWITCH to datagrams from it (§3.3, §9.2). Its
    /// plaintext, for the stream behind every queued frame message; the frame then goes as datagrams. None unless
    /// the probe passed.
    pub fn switch_to_datagrams(&mut self, from: u32, now: u64) -> Option<Vec<u8>> {
        if !matches!(self.phase, Phase::Passed(_)) {
            return None;
        }
        let message = Switch {
            attempt: self.attempt,
            to: Path::Datagrams,
            from,
        }
        .encode()
        .ok()?;
        self.last_clock_us = self.last_clock_us.max(now);
        self.phase = Phase::Datagram { from, since: now };
        Some(message.to_vec())
    }

    /// Leaves Datagram (§9.3): from here no datagram goes and no FEEDBACK or RECOVER is applied, until
    /// [`HostLane::switch_to_stream`] ends the attempt.
    pub fn leave(&mut self) {
        if let Phase::Datagram { from, .. } = self.phase {
            self.phase = Phase::Leaving { from };
            self.history.clear();
            self.history_bytes = 0;
            self.datagram_pings_in_flight.clear();
        }
    }

    /// The session asked its desktop for the key frame a RECOVER asked for (§6.4).
    pub fn key_asked(&mut self) {
        self.key_unasked = false;
    }

    /// When [`Self::poll`] or [`Self::next_ping`] next has something to do.
    pub fn next_wake(&self, now: u64) -> u64 {
        let ping = self.ping_due_at();
        let mut wake = ping.unwrap_or(now + SECOND);
        match self.phase {
            Phase::Probing => wake = wake.min(self.started + PROBE_LIMIT),
            Phase::Passed(at) => wake = wake.min(at + KEY_WAIT),
            Phase::Datagram { since, .. } => {
                let quiet_from = self.last_heard.map_or(since, |heard| heard.max(since));
                wake = wake.min(quiet_from + self.silence_timeout());
            }
            Phase::Leaving { .. } => {}
        }
        wake.max(now)
    }

    fn ping_due_at(&self) -> Option<u64> {
        match self.phase {
            Phase::Probing | Phase::Passed(_) => Some(
                self.last_ping_at
                    .map_or(self.started, |at| at + PROBE_PING_EVERY),
            ),
            Phase::Datagram { since, .. } => {
                let last = [self.last_ping_at, self.last_video_at]
                    .into_iter()
                    .flatten()
                    .fold(since, u64::max);
                let keepalive = last + KEEPALIVE;
                let e2e_refresh =
                    self.last_ping_at.map_or(since, |at| at.max(since)) + E2E_RTT_PING_INTERVAL;
                let mut due = keepalive.min(e2e_refresh);
                if let Some((_, sealed)) = self.tail {
                    due = due.min(sealed + TAIL_PING_AFTER);
                }
                Some(due)
            }
            Phase::Leaving { .. } => None,
        }
    }

    /// A PING due at `now`, sealed: full-MTU every PROBE_PING_EVERY while probing; in Datagram a
    /// keepalive after KEEPALIVE without VIDEO or PING, a tail PING TAIL_PING_AFTER after a frame
    /// no VIDEO followed (§8.3), and an E2E RTT refresh every E2E_RTT_PING_INTERVAL during steady
    /// video. Uses compact 64 B packets once negotiated, with 1 full-MTU PMTUD probe every 5 s
    /// when no full-size VIDEO shard has flowed.
    pub fn next_ping(&mut self, now: u64) -> Option<Vec<u8>> {
        self.last_clock_us = self.last_clock_us.max(now);
        if now < self.ping_due_at()? {
            return None;
        }
        let is_post_probe = matches!(self.phase, Phase::Datagram { .. });
        if is_post_probe {
            self.prune_lost_pings(now);
        }
        let seq = self.ping_seq;
        self.ping_seq = self.ping_seq.wrapping_add(1);
        let t1 = now as i64;
        let ping = GuestPing {
            t1,
            seq,
            last_sent_frame_id: self.last_sent_frame_id,
            srtt_us: self.srtt_us.unwrap_or(0).min(u64::from(u32::MAX)) as u32,
        };
        let needs_pmtud = !is_post_probe
            || !self.peer_supports_compact_ping
            || self
                .last_fullsize_at
                .is_none_or(|at| now.saturating_sub(at) >= PMTUD_PROBE_INTERVAL);
        let body_len = if needs_pmtud {
            self.body_len()
        } else {
            COMPACT_PING_BODY
        };
        let sealed = self.seal(packet::PING, &ping.encode(), body_len)?;
        if needs_pmtud {
            self.last_fullsize_at = Some(now);
        }
        self.last_ping_at = Some(now);
        self.tail = None;
        self.pings.push_back((seq, t1, body_len));
        let since = now.saturating_sub(PROBE_SPAN) as i64;
        self.pings.retain(|(_, sent, _)| *sent >= since);
        if is_post_probe {
            if self.datagram_pings_in_flight.len() >= 32 {
                self.datagram_pings_in_flight.pop_front();
                self.mark_audio_impairment();
            }
            self.datagram_pings_in_flight.push_back((seq, now));
        }
        Some(sealed)
    }

    fn body_len(&self) -> usize {
        usize::from(self.size) - OVERHEAD
    }

    fn record_sealed(&mut self, packet_type: u8, len: u64) {
        self.counts.bytes += len;
        match packet_type {
            packet::VIDEO => self.counts.video_bytes += len,
            packet::VIDEO_RETX => self.counts.retx_bytes += len,
            packet::PING => self.counts.ping_bytes += len,
            packet::AUDIO => self.counts.audio_bytes += len,
            packet::INPUT_ACK => self.counts.input_ack_bytes += len,
            _ => {}
        }
    }

    fn seal(&mut self, packet_type: u8, body: &[u8], body_len: usize) -> Option<Vec<u8>> {
        let sealed = self.send.seal(packet_type, body, body_len);
        match &sealed {
            Some(bytes) => self.record_sealed(packet_type, bytes.len() as u64),
            None => self.failed = Some(Fallback::Damaged),
        }
        sealed
    }

    fn seal_parts(&mut self, packet_type: u8, part1: &[u8], part2: &[u8]) -> Option<Vec<u8>> {
        let sealed = self.send.seal_parts(packet_type, part1, part2);
        match &sealed {
            Some(bytes) => self.record_sealed(packet_type, bytes.len() as u64),
            None => self.failed = Some(Fallback::Damaged),
        }
        sealed
    }

    fn seal_shard(
        &mut self,
        packet_type: u8,
        data: &ShardData,
        index: usize,
        now: u64,
    ) -> Option<Vec<u8>> {
        let is_parity = index >= data.k;
        let shard_header = ShardHeader {
            frame_id: data.id,
            flags: data.flags | if is_parity { FLAG_PARITY } else { 0 },
            discarded_before: 0,
            index: index as u16,
            k: data.k as u16,
            m: data.m as u16,
            frame_bytes: data.frame_bytes,
            send_us: now as u32,
        }
        .encode();
        let shard_slice = &data.bytes[index * data.shard..(index + 1) * data.shard];
        self.seal_parts(packet_type, &shard_header, shard_slice)
    }

    /// The sound message (tag 11, as [`crate::encode_sound`] makes it) as an AUDIO packet; None,
    /// and counted, when it is larger than the packet holds, and None outside Datagram (§5.7).
    ///
    /// Uses the latest host clock seen by this attempt to gate adaptive `[seq-1, seq]` audio
    /// redundancy (see [`Self::audio_at`]).
    pub fn audio(&mut self, sound_message: &[u8]) -> Option<Vec<u8>> {
        let now = self.last_clock_us;
        self.audio_at(sound_message, now)
    }

    /// Same as [`Self::audio`] with an explicit host clock `now` in µs for gating adaptive
    /// `[seq-1, seq]` audio redundancy: defaults ON whenever feedback is absent/stale or on any
    /// shard loss, lost PING, NACK, RECOVER, or local audio send drop, and disables only after
    /// sustained proven-clean feedback.
    pub fn audio_at(&mut self, sound_message: &[u8], now: u64) -> Option<Vec<u8>> {
        self.last_clock_us = self.last_clock_us.max(now);
        if !self.is_on_datagrams() {
            return None;
        }
        self.prune_lost_pings(now);
        if sound_message.len() > self.body_len() {
            self.counts.dropped += 1;
            self.mark_audio_impairment();
            return None;
        }
        let parsed = (sound_message.len() > SOUND_HEADER_LEN && sound_message[0] == SOUND_TAG)
            .then(|| {
                let seq = u32::from_be_bytes([
                    sound_message[1],
                    sound_message[2],
                    sound_message[3],
                    sound_message[4],
                ]);
                let flags = sound_message[14];
                (seq, flags & SOUND_RESET != 0, flags & SOUND_PAUSE != 0)
            });
        let bundle_prev = match (
            self.should_bundle_audio(now),
            parsed,
            self.last_audio.as_ref(),
        ) {
            (true, Some((seq, false, _)), Some((prev_seq, false, prev_bytes)))
                if seq == prev_seq.wrapping_add(1)
                    && prev_bytes.len() + sound_message.len() <= self.body_len() =>
            {
                Some(prev_bytes.as_slice())
            }
            _ => None,
        };
        let sealed = match bundle_prev {
            Some(prev_bytes) => {
                let sealed = self
                    .send
                    .seal_parts(packet::AUDIO, prev_bytes, sound_message);
                match &sealed {
                    Some(bytes) => self.record_sealed(packet::AUDIO, bytes.len() as u64),
                    None => self.failed = Some(Fallback::Damaged),
                }
                sealed
            }
            None => self.seal(packet::AUDIO, sound_message, sound_message.len()),
        };
        if let Some((seq, _, is_pause)) = parsed {
            self.last_audio = Some((seq, is_pause, sound_message.to_vec()));
        }
        sealed
    }

    /// A frame's shards to seal (§5.4, §5.6, §7.1): the prefix and the access unit cut into k data shards, the last
    /// zero-padded, and m parity shards by the parity rule. A key frame that follows an honoured RECOVER carries the
    /// RECOVERY flag. None outside Datagram, and for a frame larger than [`MAX_BLOB`].
    pub fn frame(
        &mut self,
        id: u32,
        prefix: FramePrefix,
        access_unit: &[u8],
        now: u64,
    ) -> Option<FrameShards> {
        self.last_clock_us = self.last_clock_us.max(now);
        let shard = shard_size(self.size);
        let frame_bytes = PREFIX_LEN + access_unit.len();
        if !self.is_on_datagrams() || id == 0 || access_unit.is_empty() || frame_bytes > MAX_BLOB {
            if self.is_on_datagrams()
                && prefix.key
                && (access_unit.is_empty() || frame_bytes > MAX_BLOB)
            {
                self.recovery_owed = false;
            }
            return None;
        }
        if let Some(prev_at) = self.last_frame_at {
            let delta = now.saturating_sub(prev_at);
            self.frame_interval_us = observe_frame_interval(self.frame_interval_us, delta);
        }
        self.last_frame_at = Some(now);
        let k = frame_bytes.div_ceil(shard);
        debug_assert!(k <= MAX_K);
        let m = self.parity.parity_shards(now, k, prefix.key);
        let mut data = Vec::with_capacity((k + m) * shard);
        data.extend_from_slice(&prefix.encode());
        data.extend_from_slice(access_unit);
        data.resize(k * shard, 0);
        if m > 0 {
            let parity = self.rs_encoder.encode_parity(&data, k, m, shard);
            data.extend_from_slice(&parity);
        }
        let mut flags = if prefix.key { FLAG_KEY } else { 0 };
        if prefix.key {
            if std::mem::take(&mut self.recovery_owed) {
                flags |= FLAG_RECOVERY;
            }
            if self.keys_sent.len() == KEYS_KEPT {
                self.keys_sent.pop_front();
            }
            self.keys_sent.push_back(id);
        }
        let data = ShardData {
            id,
            flags,
            k,
            m,
            frame_bytes: frame_bytes as u32,
            shard,
            bytes: Arc::new(data),
        };
        let total_shards = k + m;
        self.retain_frame(RetainedFrame {
            data: data.clone(),
            sealed: 0,
            retransmitted: vec![false; total_shards],
            retx_remaining: total_shards.min(RETX_MAX_PER_FRAME),
        });
        Some(FrameShards { data, next: 0 })
    }

    fn retain_frame(&mut self, entry: RetainedFrame) {
        let len = entry.data.bytes.len();
        if len > RETX_HISTORY_BYTES {
            return;
        }
        let max_frames = self.retx_history_limit();
        while self.history.len() >= max_frames
            || self.history_bytes.saturating_add(len) > RETX_HISTORY_BYTES
        {
            let Some(oldest) = self.history.pop_front() else {
                break;
            };
            self.history_bytes = self.history_bytes.saturating_sub(oldest.data.bytes.len());
        }
        self.history_bytes = self.history_bytes.saturating_add(len);
        self.history.push_back(entry);
    }

    /// Seals the next burst of `frame`'s shards at `now`, data by index then parity by index, at most
    /// [`BURST_SHARDS`] (§8.3). Each takes its packet number and send time as it is sealed. Empty once all went,
    /// or outside Datagram.
    pub fn seal_burst(&mut self, frame: &mut FrameShards, now: u64) -> Vec<Vec<u8>> {
        self.seal_burst_limit(frame, BURST_SHARDS, now)
    }

    /// Seals at most `max_shards` (clamped to `1..=BURST_SHARDS`) of `frame`'s remaining shards at `now`.
    pub fn seal_burst_limit(
        &mut self,
        frame: &mut FrameShards,
        max_shards: usize,
        now: u64,
    ) -> Vec<Vec<u8>> {
        self.last_clock_us = self.last_clock_us.max(now);
        if !self.is_on_datagrams() {
            return Vec::new();
        }
        let limit = max_shards.clamp(1, BURST_SHARDS);
        let total = frame.data.k + frame.data.m;
        let mut burst = Vec::with_capacity(limit.min(total.saturating_sub(frame.next)));
        while frame.next < total && burst.len() < limit {
            let index = frame.next;
            let Some(sealed) = self.seal_shard(packet::VIDEO, &frame.data, index, now) else {
                return burst;
            };
            if index >= frame.data.k {
                self.counts.parity_bytes += sealed.len() as u64;
            }
            burst.push(sealed);
            frame.next += 1;
        }
        if !burst.is_empty() {
            self.last_video_at = Some(now);
            self.last_fullsize_at = Some(now);
            self.tail = None;
            if let Some(entry) = self
                .history
                .iter_mut()
                .rev()
                .find(|f| f.data.id == frame.data.id)
            {
                entry.sealed = entry.sealed.max(frame.next);
            }
        }
        if frame.next == total && !burst.is_empty() {
            self.last_sent_frame_id = self.last_sent_frame_id.max(frame.data.id);
            self.tail = Some((frame.data.id, now));
        }
        burst
    }

    /// One lane message from the page (§5.3, §5.8, §5.9, §6.4).
    pub fn take(&mut self, bytes: &mut [u8], now: u64) -> HostEvent {
        self.last_clock_us = self.last_clock_us.max(now);
        let (packet_type, pn, body) = match self.receive.open(bytes) {
            Received::Opened(header, plain) => (header.packet_type, header.pn, plain),
            Received::Dropped | Received::Forged => {
                self.counts.dropped += 1;
                return HostEvent::Dropped;
            }
        };
        self.last_heard = Some(now);
        let event = match packet_type {
            packet::PONG => GuestPong::decode(body).map(|pong| self.pong(pong, body.len(), now)),
            packet::FEEDBACK => {
                Feedback::decode(body).map(|feedback| self.feedback(feedback, pn, now))
            }
            packet::RECOVER => Recover::decode(body).map(|recover| self.recover(recover, now)),
            packet::NACK => GuestNack::decode(body).map(|nack| self.nack(nack, now)),
            packet::INPUT => decode_input_body(body).map(|items| self.input_items(items)),
            packet::MIC_AUDIO => decode_mic_audio(body).ok().map(|mic| self.mic_audio(mic)),
            _ => None,
        };
        event.unwrap_or_else(|| {
            self.failed = Some(Fallback::Damaged);
            HostEvent::Heard
        })
    }

    fn pong(&mut self, pong: GuestPong, body_len: usize, now: u64) -> HostEvent {
        if pong.caps & PONG_CAP_AUDIO_RED != 0 {
            self.peer_supports_audio_red = true;
        }
        if pong.caps & PONG_CAP_COMPACT_PING != 0 {
            self.peer_supports_compact_ping = true;
        }
        let is_ours = self.pings.iter().any(|(seq, t1, expected_len)| {
            *seq == pong.seq && *t1 == pong.t1 && body_len == *expected_len
        });
        let held = pong.t3.saturating_sub(pong.t2).max(0);
        let trip = (now as i64).saturating_sub(pong.t1).saturating_sub(held);
        if !is_ours || trip < 0 {
            return HostEvent::Heard;
        }
        if let Some(pos) = self
            .datagram_pings_in_flight
            .iter()
            .position(|(seq, _)| *seq == pong.seq)
        {
            let mut lost_earlier = false;
            for _ in 0..pos {
                if let Some((_, sent)) = self.datagram_pings_in_flight.pop_front() {
                    if now.saturating_sub(sent) >= PING_REORDER_MARGIN_US {
                        lost_earlier = true;
                    }
                }
            }
            self.datagram_pings_in_flight.pop_front();
            if lost_earlier {
                self.mark_audio_impairment();
            }
        }
        self.prune_lost_pings(now);
        let trip = trip as u64;
        if let Some(prev) = self.srtt_us {
            let abs_diff = trip.abs_diff(prev);
            self.rtt_jitter_us = (self
                .rtt_jitter_us
                .saturating_mul(3)
                .saturating_add(abs_diff))
                / 4;
            let diff = trip as i64 - prev as i64;
            self.srtt_us = Some((prev as i64 + diff / 8).max(0) as u64);
        } else {
            self.srtt_us = Some(trip);
        }
        let since = now.saturating_sub(PROBE_SPAN) as i64;
        self.answered.retain(|(_, t1, _)| *t1 >= since);
        if !self.answered.iter().any(|(seq, _, _)| *seq == pong.seq) {
            self.answered.push_back((pong.seq, pong.t1, trip));
        }
        HostEvent::RoundTrip(trip)
    }

    fn evict_history_through(&mut self, frame_id: u32) {
        let mut evicted = 0usize;
        self.history.retain(|entry| {
            if entry.data.id <= frame_id {
                evicted = evicted.saturating_add(entry.data.bytes.len());
                false
            } else {
                true
            }
        });
        self.history_bytes = self.history_bytes.saturating_sub(evicted);
    }

    fn nack(&mut self, nack: GuestNack, now: u64) -> HostEvent {
        if !self.is_on_datagrams() {
            return HostEvent::Heard;
        }
        self.mark_audio_impairment();
        let Some(pos) = self.history.iter().position(|f| f.data.id == nack.frame_id) else {
            return HostEvent::Heard;
        };
        let (data, selected) = {
            let entry = &mut self.history[pos];
            let limit = nack
                .indices
                .len()
                .min(RETX_MAX_PER_NACK)
                .min(entry.retx_remaining);
            if limit == 0 {
                return HostEvent::Heard;
            }
            let mut selected = Vec::with_capacity(limit);
            for index in nack.indices {
                if selected.len() >= limit {
                    break;
                }
                let idx = usize::from(index);
                if idx >= entry.sealed
                    || idx >= entry.retransmitted.len()
                    || entry.retransmitted[idx]
                {
                    continue;
                }
                entry.retransmitted[idx] = true;
                entry.retx_remaining -= 1;
                selected.push(idx);
            }
            if selected.is_empty() {
                return HostEvent::Heard;
            }
            (entry.data.clone(), selected)
        };
        let mut packets = Vec::with_capacity(selected.len());
        for idx in selected {
            let Some(pkt) = self.seal_shard(packet::VIDEO_RETX, &data, idx, now) else {
                break;
            };
            packets.push(pkt);
        }
        if packets.is_empty() {
            HostEvent::Heard
        } else {
            HostEvent::Retransmit(packets)
        }
    }

    fn input_items(&mut self, decoded: Vec<super::input::DecodedInput>) -> HostEvent {
        if !self.is_on_datagrams() {
            return HostEvent::Heard;
        }
        let (items, ack) = self.input.process(decoded);
        let Some(sealed_ack) = self.seal(packet::INPUT_ACK, &ack.encode(), INPUT_ACK_BODY) else {
            return HostEvent::Heard;
        };
        HostEvent::Input {
            items,
            ack: sealed_ack,
        }
    }

    fn mic_audio(&mut self, mic: MicAudio) -> HostEvent {
        if !self.is_on_datagrams() {
            return HostEvent::Heard;
        }
        HostEvent::MicAudio(mic)
    }

    fn feedback(&mut self, feedback: Feedback, pn: u64, now: u64) -> HostEvent {
        let is_newer = self.last_feedback_pn.is_none_or(|last| pn > last);
        if !self.is_on_datagrams() || !is_newer {
            return HostEvent::Heard;
        }
        self.last_feedback_pn = Some(pn);
        self.last_feedback_at = Some(now);
        let before = std::mem::replace(&mut self.last_feedback, feedback);
        self.parity
            .feedback(now, feedback.shards_received, feedback.shards_expected);
        self.counts.loss_events = feedback.loss_events;
        let new_loss_events = feedback.loss_events.wrapping_sub(before.loss_events);
        let new_recovered = feedback
            .frames_recovered
            .wrapping_sub(before.frames_recovered);
        let new_received = feedback
            .shards_received
            .wrapping_sub(before.shards_received);
        let new_expected = feedback
            .shards_expected
            .wrapping_sub(before.shards_expected);
        self.prune_lost_pings(now);
        let lost_shards = new_expected.saturating_sub(new_received);
        if new_loss_events > 0 || new_recovered > 0 || lost_shards > 0 {
            self.mark_audio_impairment();
        } else {
            self.audio_clean_since.get_or_insert(now);
            self.audio_clean_shards = self
                .audio_clean_shards
                .saturating_add(u64::from(new_received));
        }
        let owd = (feedback.owd_frame_id != 0 && feedback.owd_frame_id != before.owd_frame_id)
            .then_some((feedback.owd_frame_id, feedback.owd_us));
        let spread = (feedback.sample_frame_id != 0
            && feedback.sample_frame_id != before.sample_frame_id)
            .then_some(SpreadSample {
                frame: feedback.sample_frame_id,
                shards: feedback.sample_shards,
                recv_spread_us: feedback.sample_recv_spread_us,
                send_spread_us: feedback.sample_send_spread_us,
            });
        HostEvent::Feedback(FeedbackSignals {
            feedback,
            seen_through: feedback.highest_seen_frame_id,
            answered_through: feedback
                .highest_seen_frame_id
                .max(feedback.host_sent_frame_id),
            owd,
            new_loss_events,
            spread,
        })
    }

    fn recover(&mut self, recover: Recover, now: u64) -> HostEvent {
        if !self.is_on_datagrams() {
            return HostEvent::Heard;
        }
        self.mark_audio_impairment();
        self.counts.recovers += 1;
        let lost = recover.lost_frame_id;
        let newer_key_sent = self.keys_sent.back().is_some_and(|key| *key > lost);
        let since = now.saturating_sub(SECOND);
        let in_last_second = self.honoured.iter().filter(|at| **at >= since).count();
        let ask = if self.key_unasked
            || self.recovery_owed
            || newer_key_sent
            || in_last_second >= RECOVER_KEYS
        {
            None
        } else {
            self.key_unasked = true;
            self.recovery_owed = true;
            self.honoured.push_back(now);
            self.counts.recover_keys += 1;
            Some(KeyAsk {
                constrained: self.keys_sent.contains(&lost),
            })
        };
        if ask.is_some() {
            self.history.clear();
            self.history_bytes = 0;
        } else {
            self.evict_history_through(lost);
        }
        HostEvent::Recover {
            answered_through: lost,
            ask,
        }
    }
}

/// A frame's shards, sealed burst by burst with [`HostAttempt::seal_burst`].
pub struct FrameShards {
    data: ShardData,
    next: usize,
}

impl FrameShards {
    pub fn id(&self) -> u32 {
        self.data.id
    }

    /// Data and parity shards.
    pub fn shards(&self) -> (usize, usize) {
        (self.data.k, self.data.m)
    }

    /// Exact sealed wire size in bytes of each shard datagram (`attempt.size()`).
    pub fn datagram_size(&self) -> u16 {
        (OVERHEAD + SHARD_HEADER_LEN + self.data.shard) as u16
    }

    /// Exact total sealed wire bytes for this frame (`(k + m) * datagram_size`).
    pub fn wire_bytes(&self) -> u64 {
        (self.data.k + self.data.m) as u64 * u64::from(self.datagram_size())
    }

    /// Number of shards already sealed via [`HostAttempt::seal_burst`] / `seal_burst_limit`.
    pub fn sealed_shards(&self) -> usize {
        self.next
    }

    /// Number of shards still remaining to be sealed.
    pub fn remaining_shards(&self) -> usize {
        (self.data.k + self.data.m).saturating_sub(self.next)
    }

    /// Whether every shard was sealed.
    pub fn is_sent(&self) -> bool {
        self.next == self.data.k + self.data.m
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::datagram::page::{PageAttempt, PageOutput};
    use crate::datagram::stream::{
        decode_from_host, decode_from_page, FromHost, FromPage, ANSWER_LEN,
    };

    /// §16: the host keeps the round trips of the last PROBE_SPAN only, however long video stays on datagrams and
    /// its keepalive PINGs draw PONGs.
    #[test]
    fn the_round_trips_kept_stay_within_the_probe_s_span() {
        let (mut page, hello) = PageAttempt::start(0, 1211, 1148).expect("a HELLO");
        let Some(Ok(FromPage::Hello(hello))) = decode_from_page(&hello) else {
            panic!("a HELLO");
        };
        let binding = [7; 32];
        let grounds = Grounds {
            is_off: false,
            is_early: false,
            lane_max: Some(1148),
            is_video: true,
            binding,
        };
        let mut lane = HostLane::default();
        let answered = lane.hello(hello, 0, grounds).expect("answered");
        let Some(Ok(FromHost::Answer(Answer::Accepted {
            channel,
            size,
            public,
            ..
        }))) = decode_from_host(&answered.message)
        else {
            panic!("accepted");
        };
        let bytes: [u8; ANSWER_LEN] = answered.message.as_slice().try_into().expect("42 bytes");
        page.answered(&bytes, channel, size, &public, &binding)
            .expect("keys");
        let mut now = 0;
        for _ in 0..250 {
            now += 20 * MS;
            let attempt = lane.attempt().expect("open");
            let mut ping = attempt.next_ping(now).expect("a PING");
            let mut output = PageOutput::default();
            page.datagram(&mut ping, now, &mut output);
            let mut pong = output.datagrams.pop().expect("a PONG");
            assert!(matches!(
                attempt.take(&mut pong, now + MS),
                HostEvent::RoundTrip(_)
            ));
        }
        let kept = lane.attempt().expect("open").answered.len();
        assert!(kept <= 51, "{kept} round trips kept");
    }

    /// H20: `HostAttempt::nack` retransmits each shard index at most once per frame, enforces the
    /// per-frame retx budget (`RETX_MAX_PER_FRAME`), and evicts retained shard history on `RECOVER`.
    #[test]
    fn nack_enforces_per_shard_dedup_per_frame_budget_and_evicts_history_on_recover() {
        use crate::datagram::packet::{FramePrefix, GuestNack};
        use crate::VideoCodec;
        use rdx_datagram::{Recover, RecoverReason};

        let (mut page, hello) = PageAttempt::start(0, 1211, 1148).expect("a HELLO");
        let Some(Ok(FromPage::Hello(hello_msg))) = decode_from_page(&hello) else {
            panic!("a HELLO");
        };
        let binding = [7; 32];
        let grounds = Grounds {
            is_off: false,
            is_early: false,
            lane_max: Some(1148),
            is_video: true,
            binding,
        };
        let mut lane = HostLane::default();
        let answered = lane.hello(hello_msg, 0, grounds).expect("answered");
        let Some(Ok(FromHost::Answer(Answer::Accepted {
            channel,
            size,
            public,
            ..
        }))) = decode_from_host(&answered.message)
        else {
            panic!("accepted");
        };
        let answer_bytes: [u8; ANSWER_LEN] =
            answered.message.as_slice().try_into().expect("42 bytes");
        page.answered(&answer_bytes, channel, size, &public, &binding)
            .expect("keys");
        let mut now = 0u64;
        for _ in 0..PROBE_PONGS {
            now += PROBE_PING_EVERY;
            let attempt = lane.attempt().expect("open");
            let mut ping = attempt.next_ping(now).expect("ping");
            let mut out = PageOutput::default();
            page.datagram(&mut ping, now, &mut out);
            let mut pong = out.datagrams.pop().expect("pong");
            assert!(matches!(
                attempt.take(&mut pong, now + MS),
                HostEvent::RoundTrip(_)
            ));
        }
        let attempt = lane.attempt().expect("open");
        assert_eq!(attempt.poll(now, Some(40 * MS)), Some(Verdict::Pass));
        assert!(attempt.switch_to_datagrams(1, now).is_some());

        // Frame 1 has > RETX_MAX_PER_FRAME (32) data shards so we can probe dedup + budget.
        let prefix = FramePrefix {
            width: 64,
            height: 48,
            codec: VideoCodec::H264,
            key: true,
            capture_us: 0,
        };
        let unit = vec![0x5a; 45 * shard_size(size)];
        let mut shards = attempt.frame(1, prefix, &unit, now).expect("frame 1");
        while !shards.is_sent() {
            let _ = attempt.seal_burst(&mut shards, now);
        }
        assert!(shards.shards().0 > RETX_MAX_PER_FRAME);

        // Helper sealing an authenticated NACK from the page's send key via direct call to `nack`.
        // Note: use `attempt.nack(...)` directly (owner boundary) after validating `GuestNack` wire bounds.
        let first_half: Vec<u16> = (0..20).collect();
        let nack1 = GuestNack::decode(
            &GuestNack {
                frame_id: 1,
                indices: first_half.clone(),
            }
            .encode()
            .expect("nack1"),
        )
        .expect("decode1");
        let HostEvent::Retransmit(retx1) = attempt.nack(nack1, now + MS) else {
            panic!("first NACK emits retransmits");
        };
        assert_eq!(retx1.len(), 20);

        // Repeating the same 20 shard indices emits zero retransmits (strict per-shard 1x dedup).
        let dup = GuestNack {
            frame_id: 1,
            indices: first_half,
        };
        assert_eq!(attempt.nack(dup, now + 2 * MS), HostEvent::Heard);

        // Requesting 20 fresh shard indices (20..40) is capped by remaining per-frame budget (32 - 20 = 12).
        let second_half: Vec<u16> = (20..40).collect();
        let nack2 = GuestNack {
            frame_id: 1,
            indices: second_half,
        };
        let HostEvent::Retransmit(retx2) = attempt.nack(nack2, now + 3 * MS) else {
            panic!("remaining budget emits 12 retransmits");
        };
        assert_eq!(retx2.len(), RETX_MAX_PER_FRAME - 20);

        // Budget is now exhausted for frame 1: even unseen shard 40 emits zero retransmits.
        let over = GuestNack {
            frame_id: 1,
            indices: vec![40],
        };
        assert_eq!(attempt.nack(over, now + 4 * MS), HostEvent::Heard);

        // Frame 2 is retained, then RECOVER evicts shard history so NACKing frame 2 emits nothing.
        let mut shards2 = attempt
            .frame(2, prefix, &[0x11; 4000], now + 5 * MS)
            .expect("frame 2");
        while !shards2.is_sent() {
            let _ = attempt.seal_burst(&mut shards2, now + 5 * MS);
        }
        let rec = Recover {
            last_good_frame_id: 1,
            lost_frame_id: 2,
            reason: RecoverReason::FrameLost,
        };
        let HostEvent::Recover { ask, .. } = attempt.recover(rec, now + 6 * MS) else {
            panic!("recover");
        };
        assert!(ask.is_some());
        assert_eq!(
            attempt.nack(
                GuestNack {
                    frame_id: 2,
                    indices: vec![0],
                },
                now + 7 * MS,
            ),
            HostEvent::Heard,
            "RECOVER must evict retained shard history"
        );
    }

    /// Item #4 legacy fallback: a peer whose `GuestPong` omits `PONG_CAP_COMPACT_PING` keeps
    /// receiving full-MTU (`size`) PINGs post-probe instead of 64-byte compact PINGs.
    #[test]
    fn legacy_peer_without_compact_ping_cap_keeps_full_mtu_post_probe_pings() {
        let (_, hello) = PageAttempt::start(0, 1211, 1148).expect("a HELLO");
        let Some(Ok(FromPage::Hello(hello_msg))) = decode_from_page(&hello) else {
            panic!("a HELLO");
        };
        let grounds = Grounds {
            is_off: false,
            is_early: false,
            lane_max: Some(1148),
            is_video: true,
            binding: [7; 32],
        };
        let mut lane = HostLane::default();
        let answered = lane.hello(hello_msg, 0, grounds).expect("answered");
        let Some(Ok(FromHost::Answer(Answer::Accepted { size, .. }))) =
            decode_from_host(&answered.message)
        else {
            panic!("accepted");
        };
        let mut now = 0u64;
        let full_body_len = usize::from(size) - OVERHEAD;
        for seq in 0..PROBE_PONGS as u32 {
            now += PROBE_PING_EVERY;
            let attempt = lane.attempt().expect("open");
            let ping = attempt.next_ping(now).expect("probe PING");
            assert_eq!(ping.len(), usize::from(size));
            let legacy_pong = GuestPong {
                t1: now as i64,
                seq,
                t2: (now + MS) as i64,
                t3: (now + MS) as i64,
                caps: 0,
            };
            // A compact PONG must never satisfy a full-MTU PMTU probe PING.
            assert!(matches!(
                attempt.pong(legacy_pong, COMPACT_PING_BODY, now + MS),
                HostEvent::Heard
            ));
            assert!(matches!(
                attempt.pong(legacy_pong, full_body_len, now + 2 * MS),
                HostEvent::RoundTrip(_)
            ));
        }
        let attempt = lane.attempt().expect("open");
        assert_eq!(attempt.poll(now, Some(40 * MS)), Some(Verdict::Pass));
        assert!(attempt.switch_to_datagrams(1, now).is_some());
        let keepalive = attempt
            .next_ping(now + KEEPALIVE)
            .expect("post-probe keepalive PING");
        assert_eq!(
            keepalive.len(),
            usize::from(size),
            "legacy peer without PONG_CAP_COMPACT_PING must keep full-MTU PINGs"
        );
    }

    #[test]
    fn mic_audio_datagram_is_dropped_pre_aead_until_takes_mic_is_enabled() {
        let (mut page, hello) = PageAttempt::start(0, 1211, 1148).expect("HELLO");
        page.set_capabilities(false, false, true);
        let Some(Ok(FromPage::Hello(hello_msg))) = decode_from_page(&hello) else {
            panic!("HELLO");
        };
        let binding = [9; 32];
        let grounds = Grounds {
            is_off: false,
            is_early: false,
            lane_max: Some(1148),
            is_video: true,
            binding,
        };
        let mut lane = HostLane::default();
        let answered = lane.hello(hello_msg, 0, grounds).expect("answered");
        let Some(Ok(FromHost::Answer(Answer::Accepted {
            channel,
            size,
            public,
            ..
        }))) = decode_from_host(&answered.message)
        else {
            panic!("accepted");
        };
        let answer_bytes: [u8; ANSWER_LEN] = answered.message.as_slice().try_into().unwrap();
        page.answered(&answer_bytes, channel, size, &public, &binding)
            .expect("keys");

        let mut now = 0u64;
        for _ in 0..PROBE_PONGS {
            now += PROBE_PING_EVERY;
            let attempt = lane.attempt().expect("open");
            let mut ping = attempt.next_ping(now).expect("ping");
            let mut out = PageOutput::default();
            page.datagram(&mut ping, now, &mut out);
            let mut pong = out.datagrams.pop().expect("pong");
            assert!(matches!(
                attempt.take(&mut pong, now + MS),
                HostEvent::RoundTrip(_)
            ));
        }
        let attempt = lane.attempt().expect("open");
        assert_eq!(attempt.poll(now, Some(40 * MS)), Some(Verdict::Pass));
        assert!(attempt.switch_to_datagrams(1, now).is_some());
        let mut out = PageOutput::default();
        page.switched(now, 1, &mut out);

        let frame = MicAudio {
            seq: 1,
            capture_us: 20_000,
            codec: crate::MIC_CODEC_OPUS_MONO_20MS,
            reset: true,
            pause: false,
            opus: vec![0x55; 80],
        };
        let mut pkt = page
            .send_mic_audio(&frame)
            .expect("valid mic audio")
            .expect("sealed datagram");

        // Dropped pre-AEAD while takes_mic is false (replay window not consumed, dropped counted).
        assert!(!attempt.takes_mic());
        assert_eq!(attempt.take(&mut pkt.clone(), now + MS), HostEvent::Dropped);
        assert_eq!(attempt.counts().dropped, 1);

        // Once enabled, the same packet opens cleanly and returns HostEvent::MicAudio.
        attempt.set_takes_mic(true);
        assert_eq!(
            attempt.take(&mut pkt, now + 2 * MS),
            HostEvent::MicAudio(frame)
        );
    }
}
