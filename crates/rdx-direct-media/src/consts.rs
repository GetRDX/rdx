//! Constants and timers of docs/direct.md §17. Times are microseconds unless the name says otherwise.

/// DM control message version (§3.2).
pub const DM_VERSION: u8 = 1;
pub const KIND_DM_OFFER: u8 = 0x42;
pub const KIND_DM_STATE: u8 = 0x43;
pub const KIND_DM_ANSWER: u8 = 0x85;
pub const KIND_DM_HOST_STATE: u8 = 0x86;

pub(crate) const DM_PREFIX_LEN: usize = 12;
pub(crate) const DM_MIN_LEN: usize = 12;
pub(crate) const DM_MAX_LEN: usize = 128;
pub(crate) const DM_OFFER_LEN: usize = 72;
pub(crate) const DM_ANSWER_LEN: usize = 56;
pub(crate) const DM_STATE_LEN: usize = 16;
pub(crate) const DM_HOST_STATE_LEN: usize = 20;

/// The fixed UDP port (`rdx_control::PUBLIC_PORT`), §3.9.
pub const PUBLIC_PORT: u16 = 49379;

pub(crate) const DATAGRAM_LAN: u16 = 1400;
pub(crate) const DATAGRAM_DEFAULT: u16 = 1200;
pub const DATAGRAM_TAILSCALE_STEP_1: u16 = 1100;
pub const DATAGRAM_TAILSCALE_MIN: u16 = 1024;
pub const DATAGRAM_MTU_RUNGS: [u16; 3] = [
    DATAGRAM_DEFAULT,
    DATAGRAM_TAILSCALE_STEP_1,
    DATAGRAM_TAILSCALE_MIN,
];

pub(crate) const MTU_BLACKHOLE_MIN_WAIT: i64 = 250 * MS;
pub(crate) const MTU_BLACKHOLE_MAX_WAIT: i64 = 800 * MS;
pub(crate) const MTU_BLACKHOLE_MIN_SHARDS: u64 = 6;

pub(crate) fn next_datagram_rung(current: usize) -> Option<usize> {
    DATAGRAM_MTU_RUNGS
        .iter()
        .copied()
        .map(usize::from)
        .find(|&rung| rung < current)
}

pub(crate) fn is_stepped_datagram_rung(length: usize, max_datagram: usize) -> bool {
    length <= max_datagram
        && DATAGRAM_MTU_RUNGS
            .iter()
            .any(|&rung| usize::from(rung) == length)
}

/// The packet layer's sizes and limits (§4, §5.1, §5.9, §7.2), from the core RDX Direct shares with the guest's
/// datagram lane.
pub(crate) use rdx_datagram::{
    HEADER_LEN, MAX_K, MAX_M, MAX_SHARDS, MIN_M, OVERHEAD, SHARD_HEADER_LEN, TAG_LEN,
};
pub(crate) const PREFIX_LEN: usize = 24;
pub(crate) const MAX_ACCESS_UNIT: usize = 4 * 1024 * 1024;
pub(crate) const MAX_BLOB: usize = MAX_ACCESS_UNIT + PREFIX_LEN;

pub(crate) const MS: i64 = 1000;
pub(crate) const SECOND: i64 = 1_000_000;

pub(crate) const SEND_ERROR_FAIL: i64 = 200 * MS;
pub(crate) const SEND_RETRY_WAIT: i64 = 500;
pub(crate) const OVERFLOW_WINDOW: i64 = 100 * MS;
pub(crate) const OVERFLOW_COUNT: usize = 3;
pub(crate) const UNREACHABLE_REOPEN: i64 = 50 * MS;
pub(crate) const MAX_REOPENS: u32 = 3;

pub(crate) const HELLO_INTERVAL: i64 = 50 * MS;
pub(crate) const HELLO_ATTEMPTS: u8 = 10;
pub(crate) const HANDSHAKE_TIMEOUT: i64 = 600 * MS;
pub(crate) const PING_BURST: u32 = 5;
pub(crate) const PING_BURST_INTERVAL: i64 = 10 * MS;
pub(crate) const PING_INTERVAL: i64 = 100 * MS;
pub(crate) const RTT_GATE_MIN: i64 = 50 * MS;
pub(crate) const RTT_GATE_DECIDE: i64 = 100 * MS;
pub(crate) const ANSWER_TIMEOUT: i64 = 3 * SECOND;
pub(crate) const HOST_HELLO_WAIT: i64 = 5 * SECOND;

pub(crate) const CHALLENGE_SPACING: i64 = 20 * MS;
pub(crate) const CHALLENGES_BEFORE_VALIDATION: u32 = 20;
pub(crate) const TOKEN_LIFETIME: i64 = SECOND;
pub(crate) const TOKENS_KEPT: usize = 4;
pub(crate) const REVALIDATION_SPACING: i64 = 50 * MS;
pub(crate) const REVALIDATIONS_PER_MINUTE: usize = 10;

pub(crate) const CLOCK_WINDOW: i64 = 2 * SECOND;
pub(crate) const VIEWER_SILENCE_FAIL: i64 = 600 * MS;
pub(crate) const VIEWER_SILENCE_FAIL_MAX: i64 = 3 * SECOND;
pub(crate) const HOST_CONSENT_PAUSE: i64 = 250 * MS;
pub(crate) const HOST_CONSENT_PAUSE_MAX: i64 = 600 * MS;
pub(crate) const HOST_CONSENT_FAIL: i64 = 750 * MS;
pub(crate) const HOST_CONSENT_FAIL_MAX: i64 = 3 * SECOND;
pub(crate) const FEEDBACK_SILENCE_FAIL: i64 = SECOND;
pub(crate) const PONGS_PER_SECOND: usize = 50;
/// Negotiated compact PING/PONG wire size (header 12 + body 36 + tag 16 = 64 B); preserves strict
/// 1:1 anti-amplification (`PONG_len <= PING_len`) while cutting idle keepalive burn by ~95 %.
pub(crate) const COMPACT_PING_LEN: usize = 64;
pub(crate) const COMPACT_PING_BODY: usize = COMPACT_PING_LEN - OVERHEAD;
/// Full-MTU PMTUD probe cadence when compact PING/PONG is negotiated and no full-size VIDEO flowed.
pub(crate) const PMTUD_PROBE_INTERVAL: i64 = 5 * SECOND;

pub(crate) const NO_VIDEO_TIMEOUT: i64 = 1500 * MS;
pub(crate) const KEY_WAIT_TIMEOUT: i64 = 700 * MS;
pub(crate) const FRAME_SILENCE_FAIL: i64 = 2500 * MS;
pub(crate) const REORDER_GRACE: i64 = 2 * MS;
/// Upper cap for jitter-adaptive reorder grace (`clamp(REORDER_GRACE + 2 * jitter, REORDER_GRACE, REORDER_GRACE_MAX)`).
pub(crate) const REORDER_GRACE_MAX: i64 = 20 * MS;
/// Bounded viewer wait for an RPI `FLAG_RECOVERY` P-frame after immediate FEEDBACK before escalating to RECOVER.
pub(crate) const RPI_GRACE_MIN: i64 = 35 * MS;
pub(crate) const RPI_GRACE_MAX: i64 = 200 * MS;
pub(crate) const RPI_GRACE_MARGIN: i64 = 30 * MS;
/// NACK (§7.6): a frame is asked for at most NACK_ROUNDS times, each NACK waiting one round trip plus jitter,
/// the asked shards' arrival and NACK_MARGIN for its answer, within NACK_WAIT_MIN and an RTT-scaled cap up to
/// NACK_WAIT_CAP; at most NACK_FRAMES frames are asked for at once.
pub(crate) const NACK_ROUNDS: u8 = 2;
pub(crate) const NACK_WAIT_MIN: i64 = 3 * MS;
pub(crate) const NACK_WAIT_MAX: i64 = 150 * MS;
pub(crate) const NACK_WAIT_CAP: i64 = 400 * MS;
pub(crate) const NACK_MARGIN: i64 = 2 * MS;
pub(crate) const NACK_FRAMES: usize = 4;
/// The host holds a frame it finished sending for NACK_RETAIN (scaled with RTT up to NACK_RETAIN_MAX), within
/// NACK_RETAIN_FRAMES and NACK_RETAIN_BYTES (§6.5, §7.6): longer than a frame lost at the backstop takes to be
/// asked for twice.
pub(crate) const NACK_RETAIN: i64 = 500 * MS;
pub(crate) const NACK_RETAIN_MAX: i64 = SECOND;
pub(crate) const NACK_RETAIN_FRAMES: usize = 64;
pub(crate) const NACK_RETAIN_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const SILENCE_MIN: i64 = 20 * MS;
/// A frame with no shard for this long is lost even without a PONG (§7.6); below KEY_WAIT_TIMEOUT.
pub(crate) const TAIL_PROBE_BACKSTOP: i64 = 200 * MS;
const _: () = assert!(TAIL_PROBE_BACKSTOP < KEY_WAIT_TIMEOUT);
const _: () = assert!(TAIL_PROBE_BACKSTOP + NACK_ROUNDS as i64 * NACK_WAIT_MAX <= NACK_RETAIN);
const _: () = assert!(TAIL_PROBE_BACKSTOP + NACK_ROUNDS as i64 * NACK_WAIT_CAP <= NACK_RETAIN_MAX);
/// Probe PINGs: never within this of another PING, from a bucket of PROBE_PING_BURST refilled at
/// PROBE_PINGS_PER_SECOND (§7.6).
pub(crate) const PROBE_PING_SPACING: i64 = 5 * MS;
pub(crate) const PROBE_PING_BURST: f64 = 3.0;
pub(crate) const PROBE_PINGS_PER_SECOND: f64 = 30.0;
/// A lost frame's retiring entry credits late shards this long (§7.5).
pub(crate) const LOST_RETIRE_AFTER: i64 = 100 * MS;
pub(crate) const GAP_COUNTED_BELOW: i64 = 50 * MS;
pub(crate) const REORDER_HOLD_OFF: i64 = 5 * SECOND;
pub(crate) const REASSEMBLY_FRAMES: usize = 8;
/// Upper cap on dynamically scaled viewer reassembly slots so 60–120 fps WAN/cellular paths can
/// complete 1-round NACKs while `REASSEMBLY_BYTES` (8 MiB) remains the hard memory ceiling.
pub(crate) const REASSEMBLY_FRAMES_MAX: usize = 24;
/// Slots reserved for the missing frame, the frame triggering reorder grace, and one frame of
/// arrival jitter when sizing adaptive NACK retention horizons.
pub(crate) const REASSEMBLY_NACK_HEADROOM: usize = 3;
/// Lower clamp on observed inter-frame cadence (4 ms = 250 fps, just above 240 Hz capture).
pub(crate) const MIN_CADENCE_INTERVAL: i64 = 4 * MS;
pub(crate) const REASSEMBLY_BYTES: usize = 8 * 1024 * 1024;
/// A frame whose first shard arrived this long ago is lost, whether or not its shards still arrive (§7.5): the hard
/// cap of the memory bound, with REASSEMBLY_FRAMES and REASSEMBLY_BYTES. A frame whose shards stop is lost by the
/// backstop (§7.6 rule 3), so a large frame on a slow link is not cut off while it arrives, and a stream that trickles
/// shards holds what it sent for no longer than this. Nothing newer is delivered while a frame is tracked, so a
/// presenting attempt fails for FRAME_SILENCE_FAIL no later than the cap could end its frame. Until issue #169 it
/// was 500 ms, which at a 7 Mbps pace lost every frame above about 420 kB, the hardware's key frames among them
/// (docs/latency.md, the issue #169 rerun).
pub(crate) const REASSEMBLY_AGE: i64 = FRAME_SILENCE_FAIL;
pub(crate) const RETIRE_AFTER_NEWER: i64 = 2 * MS;
/// A completed frame with no newer frame retires this long after completing, so parity held behind a link
/// blackout of up to about 95 ms still counts as received (§7.5).
pub(crate) const RETIRE_AFTER_COMPLETE: i64 = 100 * MS;
pub(crate) const FEEDBACK_MIN_INTERVAL: i64 = 4 * MS;
pub(crate) const RECOVER_COPY_GAP: i64 = MS;
pub(crate) const RECOVER_RESEND_MIN: i64 = 50 * MS;
pub(crate) const RECOVER_RESEND_MAX: i64 = 200 * MS;
pub(crate) const DEFAULT_FRAME_INTERVAL: i64 = 16_700;
pub(crate) const RECOVER_KEYS_PER_SECOND: usize = 10;
pub(crate) const STORM_WINDOW: i64 = 250 * MS;
pub(crate) const STORM_WINDOW_MAX: i64 = 1500 * MS;
pub(crate) const STORM_FAIL_MIN_V2: i64 = 4 * SECOND;
pub(crate) const STORM_FAIL_MAX_V2: i64 = 6 * SECOND;
pub(crate) const STORM_MIN_ENTRIES: usize = 8;
pub(crate) const DECODE_FAILURES: u32 = 3;

pub(crate) const FEC_WINDOW: i64 = 200 * MS;
pub(crate) const FEC_HISTORY: i64 = 10 * SECOND;
pub(crate) const FEC_MIN_EXPECTED: u64 = 50;
/// Negotiated adaptive FEC: zero non-key parity (for k > 2) after this long with zero loss while SRTT
/// fits inside the NACK budget.
pub(crate) const ADAPTIVE_FEC_CLEAN_HOLD: i64 = 2 * SECOND;
pub(crate) const ADAPTIVE_FEC_MAX_SRTT_US: i64 = 200 * MS;

pub(crate) const PACE_START: u64 = 300_000_000;
pub(crate) const PACE_MIN: u64 = 20_000_000;
pub(crate) const PACE_MAX_LAN: u64 = 900_000_000;
pub(crate) const PACE_MAX_DEFAULT: u64 = 400_000_000;
pub(crate) const BURST_SHARDS: usize = 16;
/// Below this pace, burst size scales down toward 1.5 ms of wire time (min 2 shards) to avoid microbursts.
pub(crate) const LOW_RATE_BURST_BELOW_BPS: u64 = 30_000_000;
pub(crate) const LOW_RATE_BURST_MIN_SHARDS: usize = 2;
pub(crate) const BURST_BYTES: usize = 64 * 1024;
/// Minimum shards in a spread sample for low-bitrate downward bottleneck detection (lowered from
/// 8 to 4 so small ~4–5 KB P-frames on 1–4 Mbps links still drive capacity cuts).
pub(crate) const PACER_MIN_SAMPLE_SHARDS: u16 = 4;
/// Standard minimum shards for full jitter tracking, up-probe evaluation, and normal bottleneck runs.
pub(crate) const PACER_PROBE_MIN_SHARDS: u16 = 8;
pub(crate) const BOTTLENECK_RATIO: f64 = 1.30;
pub(crate) const BOTTLENECK_SAMPLES: usize = 3;
/// Severe single-sample bottleneck trigger for immediate 1-sample pace cut.
pub(crate) const EMERGENCY_BOTTLENECK_RATIO: f64 = 2.5;
pub(crate) const EMERGENCY_BOTTLENECK_EXCESS_MIN: i64 = 10 * MS;
/// A bottleneck run raises the pace only when each of its samples is within this factor of its median (§7.3): the
/// shards of a small frame that a jittery link bunched behind one it held back read a different, higher rate each
/// time, while a link that got faster reads its rate in each sample.
pub(crate) const BOTTLENECK_AGREEMENT: f64 = 1.25;
/// A bottleneck run raises the pace by at most this factor, the up-probe's step (§7.3): a link that got faster shows
/// it run after run, while bunched samples agree only by chance.
pub(crate) const BOTTLENECK_RAISE_MAX: f64 = 1.25;
/// A bottleneck sample's receive spread exceeds its send spread by at least this much: below it, ordinary jitter on
/// a frame of a few bursts reads as a high ratio (§7.3).
pub(crate) const BOTTLENECK_EXCESS_MIN: i64 = 2 * MS;
/// A bottleneck cut marks the path constrained (§7.7) only when it leaves the pace below this.
pub(crate) const CONSTRAINED_BELOW_PACE: u64 = 150_000_000;
/// Arrival gaps that exceed their send gaps by more than this may be link stalls or jitter, trimmed from the receive
/// spread as §5.11 says.
pub(crate) const STALL_EXCESS_MIN: i64 = 3 * MS;
/// A frame's excesses that are no stall are jitter alone, and trimmed too, when what is left of its spread is less
/// than this many times the longest of them (§5.11).
pub(crate) const STALL_JITTER_SPREAD: i64 = 3;
pub(crate) const PROBE_RATIO: f64 = 1.10;
/// A multi-burst sample above PROBE_RATIO spoils its up-probe window only when its receive spread exceeds its send
/// spread by at least this much (§7.3, round 6).
pub(crate) const PROBE_EXCESS_MIN: i64 = 400;
/// Samples of at most this many shards (three bursts) tell the path's jitter (§7.3): too short for a pace above
/// capacity to show much in their excess, which grows with the frame, while the capacities they read scatter on a
/// jittery path. Longer frames read the pace, jitter or not.
pub(crate) const JITTER_SAMPLE_SHARDS: usize = 3 * BURST_SHARDS;
/// The jitter is told from the newest JITTER_SAMPLES such samples, none older than JITTER_HISTORY, and only from
/// JITTER_SAMPLES_MIN of them on (§7.3).
pub(crate) const JITTER_SAMPLES: usize = 16;
pub(crate) const JITTER_SAMPLES_MIN: usize = 8;
pub(crate) const JITTER_HISTORY: i64 = 30 * SECOND;
pub(crate) const PROBE_WINDOW: i64 = 2 * SECOND;
pub(crate) const PROBE_SAMPLES: usize = 5;
pub(crate) const CONSTRAINED_HOLD: i64 = 10 * SECOND;
/// A path is quiet for the pacer (§7.3) only when it lost nothing, no shard before FEC and no loss event, in this
/// long: the span of p_level (§7.2).
pub(crate) const QUIET_LOSS_FREE: i64 = FEC_HISTORY;
/// A path is quiet for the pacer (§7.3) only when its newest delay sample (§7.7), no older than this, met no queue.
pub(crate) const QUIET_DELAY_AGE: i64 = SECOND;
/// A quiet path's clean multi-burst sample takes a bottleneck cut back by this factor, the up-probe's step, up to
/// the pace the cut lowered (§7.3).
pub(crate) const RECOVERY_STEP: f64 = 1.25;
/// A cut is taken back no higher than the highest pace the path was seen to keep up with in this long (§7.3).
pub(crate) const KEPT_UP_HISTORY: i64 = 30 * SECOND;
/// How long what an ended attempt learned of its path (its pace and its bitrate target) is kept for the next
/// attempt of a `quality` session on the same path (§7.3, §7.7): the native viewer's retry ladder gives up a
/// session that has not presented for this long.
pub(crate) const LEARNED_KEPT: i64 = 30 * SECOND;
/// The longest a `quality` session's validated attempt goes on reading after the viewer's DM_STATE said it failed,
/// for the FEEDBACK still on the media path behind it, when the viewer's CLOSE does not end it first (§7.3).
pub(crate) const QUALITY_CLOSE_WAIT: i64 = 250 * MS;
/// Pacing waits (§7.3) sleep on the timer until this long before their deadline and spin the rest.
pub(crate) const SPIN_BELOW: i64 = 200;
/// Maximum shards popped in a single host batch (bounded by `BURST_BYTES / DATAGRAM_DEFAULT`).
pub(crate) const MAX_BATCH_SHARDS: usize = BURST_BYTES / DATAGRAM_DEFAULT as usize;
/// §6.5. Average wire rate cap (200 Mbps) with a tenth-of-a-second burst bucket.
pub(crate) const AVERAGE_RATE_BPS: u64 = 200_000_000;
pub(crate) const AVERAGE_BUCKET_BITS: u64 = 20_000_000;
/// Bits reserved in the average-rate bucket for AUDIO so video bursts never starve audio into OverBudget drops.
pub(crate) const AUDIO_BUCKET_RESERVE: f64 = 64_000.0;

/// A spread sample is judged by the share of its shards that arrived only when the path lost at least this many of
/// those sent in its spread (§7.3), and at least 1 in JUDGED_LOSS_SHARE_IN of them. Random loss of a few percent, in
/// bursts of a few packets as `bursty3`'s, loses fewer from a sample; a queue that overflows under a pace a tenth or
/// more above its rate loses more from any frame of a few bursts.
pub(crate) const JUDGED_LOSS_MIN: u64 = BURST_SHARDS as u64;
pub(crate) const JUDGED_LOSS_SHARE_IN: u64 = 10;
/// How long an attempt keeps the send times of a frame of more than one burst, from its first shard, to judge the
/// spread sample the viewer gives of it (§7.3), besides two smoothed round trips: the viewer gives the sample when the
/// frame completes or is lost, at most REASSEMBLY_AGE after its first shard arrived, and a healthy attempt hears
/// FEEDBACK at least every FEEDBACK_SILENCE_FAIL.
pub(crate) const SENT_KEPT_FOR: i64 = REASSEMBLY_AGE + FEEDBACK_SILENCE_FAIL;
/// The most send times an attempt keeps (4 bytes each, 1 MiB): at a 900 Mbps pace, about 2.9 s of shards. Past it the
/// oldest frames go first, and a sample of a frame no longer kept is judged by the viewer's spread alone.
pub(crate) const SENT_SHARDS_KEPT: usize = 1 << 18;
pub(crate) const HOST_UNSENT_FRAMES: usize = 2;
pub(crate) const HOST_UNSENT_BYTES: usize = 8 * 1024 * 1024;
/// Below this pace, close pre-encode admission while a frame is already queued/pacing to break
/// `KeySource::Drop` -> full-IDR amplification cascades on congested links.
pub(crate) const LOW_PACE_ADMIT_BPS: u64 = 12_000_000;

pub(crate) const VIEWER_PACKETS_PER_SECOND: u64 = 2000;
pub(crate) const VIEWER_PACKET_BUCKET: u64 = 200;

pub(crate) const OFFER_SPACING: i64 = 2 * SECOND;
pub(crate) const OFFER_BUCKET: u32 = 8;
pub(crate) const OFFER_REFILL: i64 = 60 * SECOND;
/// Version 2 offers (the standalone Direct session design, "Failure states and retry"): a session without a
/// WebRTC peer retries on a schedule that starts at 150 ms, so its offers may come closer and its bucket
/// refills faster.
pub(crate) const OFFER_SPACING_V2: i64 = 100 * MS;
pub(crate) const OFFER_BUCKET_V2: u32 = 12;
pub(crate) const OFFER_REFILL_V2: i64 = 5 * SECOND;

/// Version 2 ("Media path without ICE"): the host sends a changed address list at most this often.
pub(crate) const PATHS_SEND_SPACING: i64 = 5 * SECOND;
/// How long the viewer waits, from the first valid CHALLENGE, for a cheaper address to answer.
pub(crate) const PATH_WINDOW: i64 = 100 * MS;
/// HELLOs of one attempt's handshake over all its addresses: HELLO_ATTEMPTS to each of at most six.
pub(crate) const HELLOS_PER_ATTEMPT: u32 = 60;
/// Upgrade probes: one HELLO per round to each of at most UPGRADE_CANDIDATES strictly cheaper addresses. One
/// that answered UPGRADE_ROUNDS rounds in a row is reachable, and the attempt then moves once it is
/// UPGRADE_MIN_AGE old and no upgrade happened in the last UPGRADE_SPACING.
pub(crate) const UPGRADE_INTERVAL: i64 = 15 * SECOND;
pub(crate) const UPGRADE_CANDIDATES: usize = 2;
pub(crate) const UPGRADE_ROUNDS: u32 = 2;
pub(crate) const UPGRADE_MIN_AGE: i64 = 5 * SECOND;
pub(crate) const UPGRADE_SPACING: i64 = 60 * SECOND;

pub(crate) const BITRATE_START: u32 = 25_000_000;
pub(crate) const BITRATE_FLOOR: u32 = 4_000_000;
/// The ceiling of every path when the viewer asked for none, whatever its address family or datagram size (§7.7;
/// owner decision, issue #166): on a wired LAN 100 Mbps cost 13-20 ms on busy screens against it (docs/latency.md).
pub(crate) const BITRATE_CEILING: u32 = 50_000_000;
/// The most a `quality` request's `max_bitrate_kbps` raises a path's ceiling to, by what its datagrams carry.
/// Below either, the codec's encoder takes at most [`BITRATE_CEILING_MAX_ENCODER`].
pub const BITRATE_CEILING_MAX_LAN: u32 = 1_000_000_000;
pub(crate) const BITRATE_CEILING_MAX_DEFAULT: u32 = 200_000_000;
/// The most the hardware encoders (H.264, HEVC and AV1, on every host) are given: VideoToolbox's, Media
/// Foundation's and VA-API's sessions are held to it.
pub(crate) const BITRATE_CEILING_MAX_ENCODER: u32 = 200_000_000;
/// The least rate a host's Direct encoder takes (the Windows encoder's kMinBitrate, the macOS one's
/// RDX_DE_MIN_BITRATE): a lower one is refused and the old one kept.
pub(crate) const ENCODER_MIN_BPS: u32 = 100_000;
pub(crate) const BITRATE_CONSTRAINED_BELOW: u32 = 8_000_000;
pub(crate) const DECREASE_FACTOR: f64 = 0.85;
pub(crate) const DECREASE_SPACING: i64 = 150 * MS;
pub(crate) const INCREASE_FACTOR: f64 = 1.08;
pub(crate) const INCREASE_SPACING: i64 = 500 * MS;
pub(crate) const QD_HIGH: i64 = 8 * MS;
pub(crate) const QD_LOW: i64 = 3 * MS;
pub(crate) const OVERUSE_WINDOW: i64 = 300 * MS;
pub(crate) const UNDERUSE_WINDOW: i64 = 500 * MS;
pub(crate) const DELAY_HISTORY: i64 = 10 * SECOND;
pub(crate) const OVERUSE_EVALUATIONS: u32 = 3;
pub(crate) const SET_BITRATE_STEP: f64 = 0.05;
pub(crate) const MAX_QP: u8 = 36;
pub(crate) const MAX_QP_CONSTRAINED: u8 = 44;

pub(crate) const INPUT_OUTSTANDING: usize = 16;
pub(crate) const INPUT_WAITING: usize = 64;
pub(crate) const INPUT_RETRANSMIT_MIN: i64 = 3 * MS;
pub(crate) const INPUT_RETRANSMIT_MAX: i64 = 500 * MS;
pub(crate) const INPUT_LANE_FAIL: i64 = 3 * SECOND;
pub(crate) const POINTER_INTERVAL: i64 = 2 * MS;
pub(crate) const POINTER_REPEATS: [i64; 2] = [4 * MS, 16 * MS];
pub(crate) const HOST_ACK_SPACING: i64 = MS;
pub(crate) const INPUT_REARM_DELAY: i64 = 5 * SECOND;
pub(crate) const INPUT_REARMS: u32 = 3;
pub(crate) const INPUT_ITEMS_MAX: usize = 17;
pub(crate) const INPUT_BODY_MAX: usize = 818;
pub(crate) const INPUT_PACKET_MAX: usize = INPUT_BODY_MAX + OVERHEAD;

pub(crate) const CLOSE_COPIES: u32 = 3;
pub(crate) const CLOSE_SPACING: i64 = 10 * MS;

// Quality controls (docs/superpowers/specs/2026-10-07-quality-controls-design.md): the numbers the spec names,
// at its initial values. They are public so that the viewer core (the notice), the presenter's measurements and
// the acceptance tooling read the same values; the acceptance runs confirm or change them, and a change after a
// decision run needs a new run. The policy's other numbers are unit q3's to declare beside these.

/// Size steps down below this many bits per second per megapixel of the current size, by priority 0 to 4
/// ("Auto policy", the bias table).
pub const QUALITY_DOWN_BPS_PER_MP: [u32; 5] =
    [4_000_000, 3_500_000, 3_000_000, 2_500_000, 2_000_000];
/// A step up needs this many bits per second per megapixel of the next rung, by priority 0 to 4.
pub const QUALITY_UP_BPS_PER_MP: [u32; 5] = [8_000_000, 7_000_000, 6_000_000, 5_000_000, 4_000_000];
/// Auto makes at most this many size changes in any 60 s, then holds the lower rung for 60 s ("Thrash").
pub const QUALITY_MAX_SIZE_CHANGES_PER_MIN: u32 = 6;
/// The FEC ratio r of the key frame at a size change; other key frames keep theirs.
pub const QUALITY_SWITCH_KEY_FEC: f64 = 0.50;
/// Cap on switch-key FEC when negotiated adaptive FEC is active on a bandwidth-limited link.
pub(crate) const QUALITY_SWITCH_KEY_FEC_LIMITED: f64 = 0.25;
/// The bitrate floor of a `quality` session, in place of `BITRATE_FLOOR` ("Floors").
pub const QUALITY_BITRATE_FLOOR: u32 = 300_000;
/// The pace floor of a `quality` session, in place of `PACE_MIN`.
pub const QUALITY_PACE_MIN: u64 = 500_000;
/// Sound is reduced while the video target is below this for 3 s ("Sound on a poor connection").
pub const QUALITY_AUDIO_REDUCE_BELOW: u32 = 4_000_000;
/// While p_level is at least 1 %, sound is reduced only below this, since the carried frame repairs loss.
pub(crate) const QUALITY_AUDIO_REDUCE_BELOW_LOSSY: u32 = 3_000_000;
/// How long the target stays below the reduce threshold before sound is reduced.
pub(crate) const QUALITY_AUDIO_REDUCE_HOLD: i64 = 3 * SECOND;
/// Reduced sound returns to full once the target has been at least this for QUALITY_AUDIO_RESTORE_HOLD.
pub(crate) const QUALITY_AUDIO_RESTORE_ABOVE: u32 = 6_000_000;
pub(crate) const QUALITY_AUDIO_RESTORE_HOLD: i64 = 10 * SECOND;
/// Sound pauses once the target has been at the floor, with size and frame rate at their lowest rungs, this long.
pub(crate) const QUALITY_AUDIO_PAUSE_HOLD: i64 = 5 * SECOND;

// The quality policy's other numbers ("Auto policy"), at the spec's initial values. Priority-indexed tables run
// from 0 (performance) to 4 (quality).

/// The capture's healthy long-edge floor, or the display's when smaller: the host's
/// `RDX_VIEWPORT_MIN_LONG_EDGE` (`rdx_capture_size_for_viewport`), which the owner's fit applies.
pub(crate) const QUALITY_FLOOR_LONG_EDGE: u32 = 960;
/// Congestion floor for auto size step-down when `target_bps < QUALITY_CONGESTED_BELOW_BPS`.
pub(crate) const QUALITY_CONGESTED_FLOOR_LONG_EDGE: u32 = 640;
pub(crate) const QUALITY_CONGESTED_BELOW_BPS: u32 = 1_500_000;
/// Below this bitrate target, auto interleaves a 60 -> 30 fps step after the first size step
/// before shrinking resolution further (preserving readable text).
pub(crate) const QUALITY_INTERLEAVE_FPS_BELOW_BPS: u32 = 6_000_000;
/// Size rungs as fractions of the fitted long edge; rungs within QUALITY_RUNG_MERGE of each other merge.
pub(crate) const QUALITY_SIZE_RUNGS: [f64; 5] = [1.00, 0.85, 0.70, 0.60, 0.50];
pub(crate) const QUALITY_RUNG_MERGE: f64 = 0.08;
/// Frame-rate rungs, never above the capture rate, `max_fps` or the viewer's refresh.
pub(crate) const QUALITY_FPS_RUNGS: [u8; 4] = [120, 60, 30, 15];
/// The policy is evaluated at every FEEDBACK evaluation and at least this often.
pub(crate) const QUALITY_EVALUATION_INTERVAL: i64 = 100 * MS;
/// A receive report older than this counts as absent.
pub(crate) const QUALITY_REPORT_FRESH: i64 = 3 * SECOND;
/// `viewer_busy`: decode p90 above QUALITY_HOST_BUSY_ENCODE (75%) of the frame interval in
/// QUALITY_BUSY_REPORTS reports in a row, or a decode-backlog key request in the last QUALITY_DECODE_BACKLOG_WINDOW.
pub(crate) const QUALITY_BUSY_REPORTS: usize = 3;
pub(crate) const QUALITY_DECODE_BACKLOG_WINDOW: i64 = 5 * SECOND;
/// `viewer_busy`: fewer than this share of decoded frames presented in QUALITY_BUSY_REPORTS reports caps the frame
/// rate at the display's rung; the cap goes once the share is at least QUALITY_PRESENTED_OK for
/// QUALITY_PRESENTED_OK_HOLD.
pub(crate) const QUALITY_PRESENTED_BUSY: f64 = 0.8;
pub(crate) const QUALITY_PRESENTED_OK: f64 = 0.95;
pub(crate) const QUALITY_PRESENTED_OK_HOLD: i64 = 10 * SECOND;
/// `host_busy`: capture to encoded p90 or median over QUALITY_HOST_BUSY_WINDOW above this share of the frame interval,
/// or, once QUALITY_HOST_BUSY_WINDOW has passed since the newest encoder session opened, more than
/// QUALITY_HOST_BUSY_REPLACED of the captures since that opening replaced while pending, while the pace is not the
/// limit. Both leave out the encode that opens an encoder session, the captures taken before it was out, and each
/// capture's wait at the closed admission gate; in the p90 an encode that no capture waited behind counts as none, and
/// the median needs QUALITY_HOST_BUSY_MIN_ENCODES encodes.
pub(crate) const QUALITY_HOST_BUSY_WINDOW: i64 = 2 * SECOND;
pub(crate) const QUALITY_HOST_BUSY_ENCODE: f64 = 0.75;
pub(crate) const QUALITY_HOST_BUSY_REPLACED: f64 = 0.20;
/// Fewer captures than this in the window say nothing about the share replaced.
pub(crate) const QUALITY_HOST_BUSY_MIN_CAPTURES: u64 = 10;
/// Fewer encodes than this in the window say nothing about the typical one.
pub(crate) const QUALITY_HOST_BUSY_MIN_ENCODES: usize = 10;
/// `limited`: a decrease or a carry-cap clamp in the last QUALITY_LIMITED_WINDOW (`bitrate.rs`).
pub(crate) const QUALITY_LIMITED_WINDOW: i64 = 3 * SECOND;
/// `bandwidth_limited` holds once its inputs have held this long.
pub(crate) const QUALITY_BANDWIDTH_HOLD: i64 = 1500 * MS;
/// `relayed`: the start, the ceiling and the frame-rate cap; its step-up dwell is doubled.
pub(crate) const QUALITY_RELAYED_START: u32 = 8_000_000;
pub(crate) const QUALITY_RELAYED_CEILING: u32 = 20_000_000;
pub(crate) const QUALITY_RELAYED_FPS: u8 = 60;
pub(crate) const QUALITY_PEER_RELAY_START: u32 = 16_000_000;
/// `metered`, network expensive: the ceiling and the frame-rate cap.
pub(crate) const QUALITY_EXPENSIVE_CEILING: u32 = 10_000_000;
pub(crate) const QUALITY_EXPENSIVE_FPS: u8 = 60;
/// `metered`, network constrained: the ceiling, the frame-rate cap and the longest long edge.
pub(crate) const QUALITY_CONSTRAINED_CEILING: u32 = 4_000_000;
pub(crate) const QUALITY_CONSTRAINED_FPS: u8 = 30;
pub(crate) const QUALITY_CONSTRAINED_LONG_EDGE: u32 = 1280;
/// `lossy`: p_level at least this without `limited`. Size changes wait while p_level is at least
/// QUALITY_LOSS_SIZE_WAIT, unless `bandwidth_limited` held QUALITY_LOSS_SIZE_OVERRIDE.
pub(crate) const QUALITY_LOSSY: f64 = 0.01;
pub(crate) const QUALITY_LOSS_SIZE_WAIT: f64 = 0.03;
pub(crate) const QUALITY_LOSS_SIZE_OVERRIDE: i64 = 3 * SECOND;
/// `high_jitter`: jitter J at least this; no step-up is tried.
pub(crate) const QUALITY_HIGH_JITTER: i64 = 20 * MS;
/// The screen is active when changed captures a second over this window reach the priority's threshold.
pub(crate) const QUALITY_ACTIVITY_WINDOW: i64 = 2 * SECOND;
/// Changed captures a second at which the screen is active, by priority: 0 always, 4 never.
pub(crate) const QUALITY_ACTIVE_CAPTURES: [u32; 5] = [0, 12, 24, 48, u32::MAX];
/// Encoder counts that reach the policy this long or longer after the ones before follow a gap in the reports: the
/// host reports them every 100 ms while capture runs and none between attempts, whose retry waits run 150 ms to 5 s.
/// What they grew by across the gap counts for `host_busy` and is no activity: it came over the whole gap, which the
/// activity would read as captures of its own window. A second keeps the captures of a report the media worker was
/// late with, and still leaves out the gap of a retry wait long enough to fill the window.
pub(crate) const QUALITY_ENCODER_LOAD_GAP: i64 = SECOND;
/// On a quiet screen, the frame rate gives way down to this before size does, by priority (0: none, since
/// priority 0 is always active).
pub(crate) const QUALITY_QUIET_FPS_FLOOR: [u8; 5] = [0, 60, 30, 30, 15];
/// The top frame-rate rung, by priority ("Controls", frame-rate target).
pub(crate) const QUALITY_TOP_FPS: [u8; 5] = [120, 120, 120, 60, 60];
/// The quantiser caps, free and constrained, by priority. Priority 2 is §7.7's MAX_QP and MAX_QP_CONSTRAINED.
pub(crate) const QUALITY_MAX_QP: [(u8, u8); 5] = [(42, 48), (39, 46), (36, 44), (33, 42), (30, 40)];
/// The bitrate ceiling as a share of the path ceiling (§7.7), by priority.
pub(crate) const QUALITY_CEILING_FACTOR: [f64; 5] = [0.5, 0.75, 1.0, 1.0, 1.0];
/// The non-key FEC ratio's floor, by priority; §7.2's table applies above it.
pub(crate) const QUALITY_FEC_FLOOR: [f64; 5] = [0.20, 0.20, 0.10, 0.10, 0.10];
/// Auto's step-downs are at least this far apart.
pub(crate) const QUALITY_STEP_DOWN_SPACING: i64 = 2 * SECOND;
/// The step-up dwell: it starts here, doubles at each revert up to QUALITY_DWELL_MAX, and returns here after
/// QUALITY_DWELL_RESET without one. A step-up undone by its step-down's condition within QUALITY_REVERT_WINDOW is
/// reverted.
pub(crate) const QUALITY_DWELL: i64 = 10 * SECOND;
pub(crate) const QUALITY_DWELL_MAX: i64 = 80 * SECOND;
pub(crate) const QUALITY_DWELL_RESET: i64 = 300 * SECOND;
pub(crate) const QUALITY_REVERT_WINDOW: i64 = 5 * SECOND;
/// The window of QUALITY_MAX_SIZE_CHANGES_PER_MIN. Auto holds its rung while the window is full, so for at most
/// this long after the oldest change in it.
pub(crate) const QUALITY_SIZE_CHANGE_WINDOW: i64 = 60 * SECOND;
/// QUALITY_STATE goes out on a change at most this often, and at least once in QUALITY_STATE_MAX_SPACING; the
/// target counts as a change once it moved QUALITY_STATE_TARGET_STEP from the value sent.
pub(crate) const QUALITY_STATE_MIN_SPACING: i64 = 500 * MS;
pub(crate) const QUALITY_STATE_MAX_SPACING: i64 = SECOND;
pub(crate) const QUALITY_STATE_TARGET_STEP: f64 = 0.10;
/// The constrained quantiser cap armed for a size change's key frame lasts until a key frame of the new size, or
/// this long after it was armed, whichever comes first.
pub(crate) const QUALITY_SWITCH_WAIT: i64 = SECOND;
/// The `sharp` filter's budget, `dm_decoded_to_present` p90 against bilinear ("Viewer presentation").
pub const SHARP_FILTER_BUDGET_MS: f64 = 1.0;
/// RCAS's sharpness, in stops.
pub const RCAS_SHARPNESS: f64 = 0.2;
/// A condition other than `good` or `metered` holds this long, with visible harm, before a notice is raised
/// ("Poor-connection notice").
pub const NOTICE_HOLD: i64 = 5 * SECOND;
/// Picture delay p50 at or above this is visible harm.
pub const NOTICE_DELAY_MS: u32 = 150;
/// No notice within this of the first presented frame.
pub const NOTICE_GRACE: i64 = 10 * SECOND;
