//! The page's reassembly of datagram frames (§6): shards into frames within 8 frames and 8 MiB, the five expiry rules,
//! delivery in frame-id order, the drop until a key frame after a loss, and Direct's shard accounting and sample
//! rule for FEEDBACK (docs/direct.md §5.11, §7.2, §7.5). Sans IO: the page's clock in µs comes in.

use std::collections::{BTreeMap, VecDeque};

use rdx_datagram::{fec::RsDecoder, ShardHeader};

use super::packet::{
    coordinated_recovery_frames, observe_frame_interval, recovery_return_margin_us, FramePrefix,
    MAX_BLOB, NACK_MAX_INDICES, PREFIX_LEN, RECOVERY_FRAMES_MAX, RECOVERY_FRAMES_MIN,
};

pub(crate) const REASSEMBLY_FRAMES: usize = RECOVERY_FRAMES_MIN;
pub(crate) const REASSEMBLY_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const REORDER_GRACE: u64 = 5_000;
/// Cold-start reorder grace used before enough OWD jitter samples or an SRTT sample arrive,
/// preventing premature 5 ms expiry of initial frames on WAN/Wi-Fi/cellular paths.
pub(crate) const REORDER_GRACE_INITIAL: u64 = 15_000;
pub(crate) const REORDER_GRACE_MAX: u64 = 30_000;
/// Upper ceiling for SRTT+jitter-scaled reorder grace on high-RTT WAN/WebRTC paths.
pub(crate) const REORDER_GRACE_CEIL: u64 = 120_000;
/// Jitter observations required before cold-start grace relaxes below [`REORDER_GRACE_INITIAL`]
/// (matched by the 5-PING datagram probe, which produces 4 OWD deltas before `SWITCH`).
const JITTER_WARMUP_SAMPLES: u32 = 4;
pub(crate) const FRAME_SILENCE: u64 = 100_000;
pub(crate) const REASSEMBLY_AGE: u64 = 1_000_000;
/// Upper SRTT limit (120 ms) below which 1-round shard NACK is issued before falling back to
/// `RECOVER`. Above ~120 ms RTT a NACK + retransmit round costs as much as a direct recovery.
pub(crate) const NACK_MAX_SRTT_US: u64 = 120_000;
/// Minimum tail-loss probe delay (20 ms floor respects Wi-Fi AWDL blackout non-regression).
pub(crate) const TAIL_PROBE_MIN_US: u64 = 20_000;
/// Maximum tail-loss probe delay so a lost tail shard does not sit for `FRAME_SILENCE = 100 ms`.
pub(crate) const TAIL_PROBE_MAX_US: u64 = 45_000;
/// Minimum wait after sending a 1-round shard NACK before declaring the frame lost.
const NACK_WAIT_MIN_US: u64 = 25_000;
/// Maximum wait after sending a 1-round shard NACK before declaring the frame lost.
const NACK_WAIT_MAX_US: u64 = 180_000;
const RETIRE_AFTER_COMPLETE: u64 = 100_000;
const LOST_RETIRE_AFTER: u64 = 100_000;
/// The most frame ids one jump may open: a host numbers datagram frames one after another, so a larger jump is a
/// defect (§5.3 step 9).
const MAX_OPEN_IDS: u32 = 1024;
/// A frame gives a spread sample from this many shards (Direct §5.11).
const SAMPLE_LEAST_SHARDS: usize = 8;
/// Direct §5.11's stall trim.
const STALL_EXCESS_MIN: i64 = 3_000;
const STALL_JITTER_SPREAD: i64 = 3;

/// An authenticated body that breaks §5's rules: the attempt ends as `damaged` (§5.3 step 9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Damaged;

/// A frame that completed, passed the prefix check and reached its turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Delivered {
    pub(crate) id: u32,
    pub(crate) prefix: FramePrefix,
    pub(crate) access_unit: Vec<u8>,
}

/// One lost frame id, in delivery order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Loss {
    pub(crate) id: u32,
    pub(crate) had_shards: bool,
    /// False when the id extends a run of lost ids of which no shard arrived: one loss event (Direct §7.6).
    pub(crate) new_event: bool,
}

/// FEEDBACK's spread sample (§5.9, Direct §5.11).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Spread {
    pub(crate) id: u32,
    pub(crate) shards: u16,
    pub(crate) recv_spread_us: u32,
    pub(crate) send_spread_us: u32,
}

/// What one call decided.
#[derive(Debug, Default)]
pub(crate) struct Output {
    pub(crate) delivered: Vec<Delivered>,
    pub(crate) losses: Vec<Loss>,
    /// 1-round shard NACKs `(frame_id, missing_indices)` to send immediately.
    pub(crate) nacks: Vec<(u32, Vec<u16>)>,
    /// A frame completed in this call.
    pub(crate) completed: bool,
    /// The sample of the frame decided last; a lost frame's replaces a completion's within one call.
    pub(crate) sample: Option<Spread>,
    sample_is_loss: bool,
    /// The newest completion's (frame, owd_us).
    pub(crate) owd: Option<(u32, i32)>,
}

impl Output {
    fn sample(&mut self, spread: Spread, is_loss: bool) {
        if is_loss || !self.sample_is_loss {
            self.sample = Some(spread);
            self.sample_is_loss |= is_loss;
        }
    }
}

const SLAB_POOL_MAX_SINGLE: usize = 2 * 1024 * 1024;
const SLAB_POOL_MAX_BYTES: usize = 2 * 1024 * 1024;

struct SlabPool {
    slabs: Vec<Vec<u8>>,
    retained_bytes: usize,
    max_retained: usize,
}

impl Default for SlabPool {
    fn default() -> Self {
        Self {
            slabs: Vec::new(),
            retained_bytes: 0,
            max_retained: SLAB_POOL_MAX_BYTES,
        }
    }
}

impl SlabPool {
    fn acquire(&mut self, min_bytes: usize, max_bytes: usize) -> Vec<u8> {
        let pick = self
            .slabs
            .iter()
            .enumerate()
            .filter(|(_, buf)| {
                let cap = buf.capacity();
                cap >= min_bytes && cap <= max_bytes
            })
            .min_by_key(|(_, buf)| buf.capacity())
            .map(|(i, _)| i)
            .or_else(|| {
                self.slabs
                    .iter()
                    .enumerate()
                    .filter(|(_, buf)| buf.capacity() <= max_bytes)
                    .max_by_key(|(_, buf)| buf.capacity())
                    .map(|(i, _)| i)
            });
        if let Some(index) = pick {
            let buf = self.slabs.swap_remove(index);
            self.retained_bytes = self.retained_bytes.saturating_sub(buf.capacity());
            buf
        } else {
            Vec::new()
        }
    }

    fn release(&mut self, buf: Vec<u8>) {
        let cap = buf.capacity();
        if cap == 0 || cap > SLAB_POOL_MAX_SINGLE {
            return;
        }
        if self.slabs.len() >= RECOVERY_FRAMES_MAX
            || self.retained_bytes.saturating_add(cap) > self.max_retained
        {
            return;
        }
        self.retained_bytes += cap;
        self.slabs.push(buf);
    }

    fn set_max_retained(&mut self, max_retained: usize) {
        self.max_retained = max_retained.min(SLAB_POOL_MAX_BYTES);
        while self.retained_bytes > self.max_retained {
            let Some(buf) = self.slabs.pop() else {
                self.retained_bytes = 0;
                break;
            };
            self.retained_bytes = self.retained_bytes.saturating_sub(buf.capacity());
        }
    }
}

#[inline]
fn bitset(bits: usize) -> Vec<u64> {
    vec![0u64; bits.div_ceil(64)]
}

#[inline]
fn has_bit(bits: &[u64], index: usize) -> bool {
    let (word, bit) = (index / 64, 1u64 << (index % 64));
    bits.get(word).is_some_and(|w| w & bit != 0)
}

#[inline]
fn set_bit(bits: &mut [u64], index: usize) {
    let (word, bit) = (index / 64, 1u64 << (index % 64));
    if let Some(w) = bits.get_mut(word) {
        *w |= bit;
    }
}

struct Asm {
    first: ShardHeader,
    slab: Vec<u8>,
    present: Vec<u64>,
    shard_indices: Vec<u16>,
    in_order_data: bool,
    received: usize,
    /// Unique non-retransmitted (`VIDEO`) shards received, reported in `FEEDBACK` so `Parity`
    /// adapts to real pre-FEC packet loss instead of being blinded by `VIDEO_RETX` shards.
    original_received: usize,
    highest_index: usize,
    first_arrival: u64,
    last_arrival: u64,
    newer_at: Option<u64>,
    /// Timestamp when the single 1-round shard NACK was issued for this frame, if any.
    nacked_at: Option<u64>,
    /// True if any shard arrived via `VIDEO_RETX` (suppresses spread/OWD distortion).
    had_retx: bool,
    first_send_us: u32,
    last_send_us: u32,
    excesses: Vec<i64>,
}

impl Asm {
    fn new(
        first: ShardHeader,
        now: u64,
        newer_at: Option<u64>,
        shard_size: usize,
        pool: &mut SlabPool,
    ) -> Self {
        let total = usize::from(first.k) + usize::from(first.m);
        let expected_bytes = usize::from(first.k).saturating_mul(shard_size);
        let max_slab = expected_bytes.saturating_mul(2).max(64 * 1024);
        Self {
            first,
            slab: pool.acquire(expected_bytes, max_slab),
            present: bitset(total),
            shard_indices: Vec::new(),
            in_order_data: true,
            received: 0,
            original_received: 0,
            highest_index: 0,
            first_arrival: now,
            last_arrival: now,
            newer_at,
            nacked_at: None,
            had_retx: false,
            first_send_us: first.send_us,
            last_send_us: first.send_us,
            excesses: Vec::new(),
        }
    }

    #[inline]
    fn has_shard(&self, index: usize) -> bool {
        has_bit(&self.present, index)
    }

    fn write_shard(&mut self, index: usize, shard_size: usize, shard: &[u8]) {
        let slot = self.shard_indices.len();
        let end = (slot + 1) * shard_size;
        let cap = self.slab.capacity();
        if cap < end {
            let max_needed = usize::from(self.first.k)
                .saturating_mul(shard_size)
                .max(end);
            let target_cap = if cap == 0 {
                end
            } else {
                cap.saturating_mul(2).max(end).min(max_needed)
            };
            let additional = target_cap.saturating_sub(self.slab.len());
            self.slab.reserve_exact(additional);
        }
        if self.slab.len() < end {
            self.slab.resize(end, 0);
        }
        if index != slot || index >= usize::from(self.first.k) {
            self.in_order_data = false;
        }
        self.shard_indices.push(index as u16);
        set_bit(&mut self.present, index);
        let start = slot * shard_size;
        let copy_len = shard.len().min(shard_size);
        self.slab[start..start + copy_len].copy_from_slice(&shard[..copy_len]);
        if copy_len < shard_size {
            self.slab[start + copy_len..end].fill(0);
        }
    }

    fn has_all_data_shards(&self) -> bool {
        let k = usize::from(self.first.k);
        let full_words = k / 64;
        if self.present[..full_words].iter().any(|&w| w != u64::MAX) {
            return false;
        }
        let rem = k % 64;
        if rem != 0 {
            let mask = (1u64 << rem) - 1;
            if self.present[full_words] & mask != mask {
                return false;
            }
        }
        true
    }

    fn reorder_data_in_place(&mut self, shard_size: usize) {
        let k = usize::from(self.first.k);
        if self.shard_indices.len() != k || self.slab.len() < k.saturating_mul(shard_size) {
            return;
        }
        for slot in 0..k {
            loop {
                let target = usize::from(self.shard_indices[slot]);
                if target == slot || target >= k {
                    break;
                }
                if usize::from(self.shard_indices[target]) == target {
                    break;
                }
                let (lo, hi) = if slot < target {
                    (slot, target)
                } else {
                    (target, slot)
                };
                let (left, right) = self.slab.split_at_mut(hi * shard_size);
                left[lo * shard_size..(lo + 1) * shard_size]
                    .swap_with_slice(&mut right[..shard_size]);
                self.shard_indices.swap(slot, target);
            }
        }
        self.in_order_data = true;
    }

    /// Whether this frame is eligible for a 1-round shard NACK (incomplete and missing at most
    /// `NACK_MAX_INDICES` shards).
    fn is_nackable(&self) -> bool {
        let need = usize::from(self.first.k).saturating_sub(self.received);
        need > 0 && need <= NACK_MAX_INDICES
    }

    /// Missing data shard indices needed to complete this frame (capped at `NACK_MAX_INDICES`),
    /// or `None` if already complete or more than `NACK_MAX_INDICES` shards are missing.
    fn missing_for_nack(&self) -> Option<Vec<u16>> {
        let k = usize::from(self.first.k);
        let need = k.saturating_sub(self.received);
        if need == 0 || need > NACK_MAX_INDICES {
            return None;
        }
        let indices: Vec<u16> = (0..k)
            .filter(|&i| !self.has_shard(i))
            .take(need)
            .map(|i| i as u16)
            .collect();
        (!indices.is_empty()).then_some(indices)
    }

    /// Direct §5.11: the arrival spread to `last_arrival` less the frame's stall time, at least 1.
    fn recv_spread(&self, last_arrival: u64) -> u32 {
        let spread = last_arrival.saturating_sub(self.first_arrival) as i64;
        let mut longest = self.excesses.clone();
        longest.sort_unstable_by(|a, b| b.cmp(a));
        let mut rest = spread;
        let mut stalls = 0;
        while stalls < longest.len() && longest[stalls] > rest - longest[stalls] {
            rest -= longest[stalls];
            stalls += 1;
        }
        let is_jitter_alone = longest
            .get(stalls)
            .is_some_and(|first| rest < STALL_JITTER_SPREAD * first);
        let trimmed: i64 = if is_jitter_alone {
            longest.iter().sum()
        } else {
            longest[..stalls].iter().sum()
        };
        (spread - trimmed).clamp(1, i64::from(u32::MAX)) as u32
    }

    fn spread(&self, last_arrival: u64, last_send_us: u32) -> Option<Spread> {
        (self.received >= SAMPLE_LEAST_SHARDS).then(|| Spread {
            id: self.first.frame_id,
            shards: self.received.min(usize::from(u16::MAX)) as u16,
            recv_spread_us: self.recv_spread(last_arrival),
            send_spread_us: last_send_us.wrapping_sub(self.first_send_us),
        })
    }

    fn held_bytes(&self, shard_size: usize) -> usize {
        self.received * shard_size
    }
}

struct Done {
    frame: Delivered,
    key: bool,
}

enum Slot {
    Tracking(Box<Asm>),
    Complete(Box<Done>),
    Lost { had_shards: bool },
    Unseen { newer_at: Option<u64> },
}

/// A resolved frame whose late shards are still credited (Direct §7.2, §7.5).
struct Retiring {
    id: u32,
    /// The frame's first shard header, which every late shard must agree with (§5.4).
    first: ShardHeader,
    seen: Vec<u64>,
    received: u32,
    expected: u32,
    highest_index: usize,
    retire_at: u64,
    lost: bool,
}

impl Retiring {
    fn counted_expected(&self) -> u32 {
        (self.highest_index as u32 + 1)
            .min(self.expected)
            .max(self.received)
    }
}

/// Every count FEEDBACK carries that the reassembly keeps (§5.9).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Counts {
    pub(crate) last_complete_frame_id: u32,
    pub(crate) highest_seen_frame_id: u32,
    pub(crate) frames_complete: u32,
    pub(crate) frames_recovered: u32,
    pub(crate) loss_events: u32,
    pub(crate) shards_received: u32,
    pub(crate) shards_expected: u32,
}

pub(crate) struct Reassembly {
    shard_size: usize,
    slab_pool: SlabPool,
    rs_decoder: RsDecoder,
    /// The SWITCH's F once read; before it frames are held and nothing is lost or delivered (§12.2).
    from: Option<u32>,
    next_expected: u32,
    exhausted: bool,
    slots: BTreeMap<u32, Slot>,
    known_upto: u32,
    host_sent: Option<(u32, u64)>,
    retiring: VecDeque<Retiring>,
    /// The lost id a wait for a key frame started from.
    waiting_after: Option<u32>,
    last_lost_unseen: Option<u32>,
    /// Adaptive reorder grace in µs, starting at [`REORDER_GRACE_INITIAL`] until jitter warms up
    /// or SRTT is known, then bounded to `[REORDER_GRACE, reorder_grace_max()]`.
    reorder_grace_us: u64,
    /// Smoothed arrival/OWD jitter in µs (RFC 3550-style EWMA) used to scale `reorder_grace_us`.
    jitter_us: u64,
    jitter_samples: u32,
    last_owd_us: Option<i32>,
    last_ping_owd_us: Option<i64>,
    /// Authenticated end-to-end smoothed RTT in µs.
    srtt_us: Option<u64>,
    /// Single-leg carrier RTT in µs; never overwrites E2E `srtt_us` or lowers cold-start grace.
    carrier_rtt_us: Option<u64>,
    /// Highest non-retx frame id and arrival time observed post-SWITCH for cadence estimation.
    last_frame_seen: Option<(u32, u64)>,
    /// Smoothed inter-frame interval in µs for coordinated recovery horizon sizing.
    frame_interval_us: Option<u64>,
    nack_enabled: bool,
    pub(crate) counts: Counts,
}

impl Reassembly {
    pub(crate) fn new(shard_size: usize) -> Self {
        Self {
            shard_size,
            slab_pool: SlabPool::default(),
            rs_decoder: RsDecoder::new(),
            from: None,
            next_expected: 0,
            exhausted: false,
            slots: BTreeMap::new(),
            known_upto: 0,
            host_sent: None,
            retiring: VecDeque::new(),
            waiting_after: None,
            last_lost_unseen: None,
            reorder_grace_us: REORDER_GRACE_INITIAL,
            jitter_us: 0,
            jitter_samples: 0,
            last_owd_us: None,
            last_ping_owd_us: None,
            srtt_us: None,
            carrier_rtt_us: None,
            last_frame_seen: None,
            frame_interval_us: None,
            nack_enabled: false,
            counts: Counts::default(),
        }
    }

    /// Enables or disables 1-round shard NACK and tail-loss probes (gated by `HOST_CAP_DATAGRAM_NACK`).
    pub(crate) fn set_nack_enabled(&mut self, enabled: bool) {
        self.nack_enabled = enabled;
    }

    /// Coordinated frame retention depth (`8..=24` frames post-SWITCH, matching host `RETX_HISTORY_FRAMES`),
    /// while `REASSEMBLY_BYTES = 8 MiB` stays strictly enforced.
    pub(crate) fn max_frames(&self) -> usize {
        if self.from.is_none() {
            return REASSEMBLY_FRAMES;
        }
        coordinated_recovery_frames(self.srtt_us, self.jitter_us, self.frame_interval_us)
    }

    fn can_nack(&self) -> bool {
        if !self.nack_enabled || self.waiting_after.is_some() {
            return false;
        }
        let Some(srtt) = self.srtt_us else {
            return false;
        };
        if srtt >= NACK_MAX_SRTT_US {
            return false;
        }
        if let Some(interval) = self.frame_interval_us {
            let retention_frames = self.max_frames();
            let horizon_us = (retention_frames.saturating_sub(1) as u64).saturating_mul(interval);
            let expected_return_us = self
                .reorder_grace()
                .saturating_add(srtt)
                .saturating_add(recovery_return_margin_us(self.jitter_us));
            if expected_return_us > horizon_us {
                return false;
            }
        }
        true
    }

    fn tail_probe_after(&self) -> u64 {
        self.jitter_us
            .saturating_mul(2)
            .saturating_add(15_000)
            .clamp(TAIL_PROBE_MIN_US, TAIL_PROBE_MAX_US)
            .max(self.reorder_grace())
    }

    fn nack_wait(&self) -> u64 {
        let srtt = self.srtt_us.unwrap_or(50_000);
        srtt.saturating_mul(3)
            .saturating_div(2)
            .saturating_add(self.jitter_us.saturating_mul(2))
            .saturating_add(10_000)
            .clamp(NACK_WAIT_MIN_US, NACK_WAIT_MAX_US)
    }

    /// Current RTT/jitter-adaptive reorder grace in µs (`[REORDER_GRACE, reorder_grace_max()]`).
    pub(crate) fn reorder_grace(&self) -> u64 {
        self.reorder_grace_us
    }

    /// Smoothed arrival/OWD jitter in µs.
    pub(crate) fn jitter_us(&self) -> u64 {
        self.jitter_us
    }

    /// Most recently supplied authenticated E2E smoothed RTT in µs, if any.
    pub(crate) fn srtt_us(&self) -> Option<u64> {
        self.srtt_us
    }

    /// Effective RTT in µs: authenticated E2E `srtt_us` once known, else single-leg `carrier_rtt_us`
    /// as a pre-probe lower bound.
    pub(crate) fn effective_rtt_us(&self) -> Option<u64> {
        self.srtt_us.or(self.carrier_rtt_us)
    }

    /// Dynamic upper bound for reorder grace: `clamp(rtt/2 + 2*jitter, 30 ms, 120 ms)`, so
    /// high-RTT or jittery WAN paths (e.g. Starlink / WebRTC SCTP bursts) do not prematurely
    /// expire frames at 30 ms while LAN stays tightly bounded.
    fn reorder_grace_max(&self) -> u64 {
        let from_rtt = self.effective_rtt_us().map_or(0, |srtt| srtt / 2);
        let from_jitter = self.jitter_us.saturating_mul(2);
        from_rtt
            .saturating_add(from_jitter)
            .clamp(REORDER_GRACE_MAX, REORDER_GRACE_CEIL)
    }

    /// Feeds an authenticated E2E smoothed RTT sample in µs to adapt the reorder grace. Zero is
    /// ignored as unmeasured.
    pub(crate) fn set_srtt_us(&mut self, srtt_us: u64) {
        if srtt_us == 0 {
            return;
        }
        self.srtt_us = Some(srtt_us);
        self.recompute_reorder_grace();
    }

    /// Feeds a single-leg carrier RTT sample in µs. Used only as a pre-probe lower bound before
    /// any E2E `srtt_us` exists; NEVER overwrites E2E `srtt_us` or relaxes cold-start grace.
    pub(crate) fn set_carrier_rtt_us(&mut self, rtt_us: u64) {
        if rtt_us == 0 {
            return;
        }
        self.carrier_rtt_us = Some(rtt_us);
        if self.srtt_us.is_none() {
            self.recompute_reorder_grace();
        }
    }

    /// Records one PING's one-way delay reading (`page_now - host_t1`, clock offset cancels in
    /// consecutive deltas) so probe and keepalive PINGs warm up [`Self::reorder_grace`] before
    /// video arrives.
    pub(crate) fn on_ping_owd(&mut self, owd_us: i64) {
        if let Some(prev) = self.last_ping_owd_us {
            let delta = owd_us.wrapping_sub(prev).unsigned_abs();
            self.observe_jitter(delta);
        }
        self.last_ping_owd_us = Some(owd_us);
    }

    fn observe_jitter(&mut self, delta_us: u64) {
        let sample = delta_us.min(REORDER_GRACE_CEIL);
        if self.jitter_samples == 0 {
            self.jitter_us = sample;
        } else {
            let diff = sample as i64 - self.jitter_us as i64;
            self.jitter_us = (self.jitter_us as i64 + diff / 8).max(0) as u64;
        }
        self.jitter_samples = self.jitter_samples.saturating_add(1);
        self.recompute_reorder_grace();
    }

    fn recompute_reorder_grace(&mut self) {
        let from_rtt = self.effective_rtt_us().map_or(0, |srtt| srtt / 4);
        let from_jitter = self.jitter_us.saturating_mul(2);
        // Only authenticated E2E `srtt_us` (or warmed-up OWD jitter) may relax cold-start grace
        // below `REORDER_GRACE_INITIAL`; a tiny 1-leg PoP carrier RTT cannot drop it to 5 ms.
        let floor = if self.srtt_us.is_some() || self.jitter_samples >= JITTER_WARMUP_SAMPLES {
            REORDER_GRACE
        } else {
            REORDER_GRACE_INITIAL
        };
        let max = self.reorder_grace_max();
        self.reorder_grace_us = from_rtt.saturating_add(from_jitter).clamp(floor, max);
    }

    /// Whether the page waits for a key frame above a lost one (§6.3).
    pub(crate) fn is_waiting_for_key(&self) -> bool {
        self.waiting_after.is_some()
    }

    /// A decoder failure while video is on datagrams: frames are dropped until a key frame above `frame` (§6.4).
    pub(crate) fn wait_for_key_after(&mut self, frame: u32) {
        self.waiting_after = Some(self.waiting_after.map_or(frame, |after| after.max(frame)));
    }

    /// The SWITCH to datagrams from `from` was read: frames below it are dropped, and the loss rules and delivery
    /// start now, with every time held so far counted from now.
    pub(crate) fn start(
        &mut self,
        now: u64,
        from: u32,
        output: &mut Output,
    ) -> Result<(), Damaged> {
        self.from = Some(from);
        self.next_expected = from;
        self.exhausted = false;
        self.known_upto = from.saturating_sub(1);
        self.host_sent = self.host_sent.map(|(id, at)| (id, at.max(now)));
        let kept = self.slots.split_off(&from);
        let dropped = std::mem::replace(&mut self.slots, kept);
        for (_, slot) in dropped {
            if let Slot::Tracking(asm) = slot {
                self.slab_pool.release(asm.slab);
            }
        }
        for slot in self.slots.values_mut() {
            if let Slot::Tracking(asm) = slot {
                asm.first_arrival = asm.first_arrival.max(now);
                asm.last_arrival = asm.last_arrival.max(now);
                asm.newer_at = asm.newer_at.map(|at| at.max(now));
            }
        }
        // The newest frame known: the newest held, or one a PING said went (§6.2 rule 2).
        let held = self.slots.keys().next_back().copied().unwrap_or(0);
        let upto = held.max(self.host_sent());
        if upto >= from {
            self.open_ids_below(upto.saturating_add(1), now)?;
            self.known_upto = upto;
        }
        self.advance(now, output);
        Ok(())
    }

    fn open_ids_below(&mut self, id: u32, now: u64) -> Result<(), Damaged> {
        if self.from.is_none() {
            return Ok(());
        }
        if id.saturating_sub(self.next_expected) > MAX_OPEN_IDS {
            return Err(Damaged);
        }
        let start = self.next_expected.max(self.known_upto.saturating_add(1));
        for unseen in start..id {
            self.slots.entry(unseen).or_insert(Slot::Unseen {
                newer_at: Some(now),
            });
        }
        Ok(())
    }

    fn mark_newer(&mut self, below: u32, now: u64) {
        for slot in self.slots.range_mut(..below).map(|(_, slot)| slot) {
            match slot {
                Slot::Tracking(asm) if asm.newer_at.is_none() => asm.newer_at = Some(now),
                Slot::Unseen { newer_at } if newer_at.is_none() => *newer_at = Some(now),
                _ => {}
            }
        }
    }

    /// Frames and bytes held: every shard of a tracked frame and every complete blob (§6.1).
    fn held(&self) -> (usize, usize) {
        self.slots
            .values()
            .fold((0, 0), |(frames, bytes), slot| match slot {
                Slot::Tracking(asm) => (frames + 1, bytes + asm.held_bytes(self.shard_size)),
                Slot::Complete(done) => (
                    frames + 1,
                    bytes + done.frame.access_unit.len() + PREFIX_LEN,
                ),
                _ => (frames, bytes),
            })
    }

    /// §6.1: past either bound the oldest incomplete frame is lost, as often as it takes; false when none is left
    /// and the shard still does not fit.
    fn make_room(&mut self, now: u64, is_new_frame: bool, output: &mut Output) -> bool {
        let max_frames = self.max_frames();
        loop {
            let (frames, bytes) = self.held();
            let has_frame_room = !is_new_frame || frames < max_frames;
            if has_frame_room && bytes + self.shard_size <= REASSEMBLY_BYTES {
                self.slab_pool
                    .set_max_retained(REASSEMBLY_BYTES.saturating_sub(bytes + self.shard_size));
                return true;
            }
            let oldest = self
                .slots
                .iter()
                .find_map(|(id, slot)| matches!(slot, Slot::Tracking(_)).then_some(*id));
            let Some(oldest) = oldest else {
                return false;
            };
            self.lose(oldest, now, output);
            self.advance(now, output);
        }
    }

    /// One VIDEO shard whose header passed §5.4 and the guest's rules (test convenience wrapper).
    #[cfg(test)]
    pub(crate) fn on_shard(
        &mut self,
        now: u64,
        header: ShardHeader,
        shard: &[u8],
        output: &mut Output,
    ) -> Result<(), Damaged> {
        self.on_shard_with_retx(now, header, shard, false, output)
    }

    /// One shard with explicit `is_retx` flag (`true` for `VIDEO_RETX` retransmissions, which do
    /// not emit spread or OWD samples so 1-RTT recovery delays never fool capacity probing).
    pub(crate) fn on_shard_with_retx(
        &mut self,
        now: u64,
        header: ShardHeader,
        shard: &[u8],
        is_retx: bool,
        output: &mut Output,
    ) -> Result<(), Damaged> {
        let id = header.frame_id;
        if self.exhausted || (self.from.is_some() && id < self.next_expected) {
            return self.late_shard(&header, is_retx);
        }
        if !is_retx && self.from.is_some() {
            match self.last_frame_seen {
                Some((prev_id, prev_at)) if id > prev_id => {
                    let gap = u64::from(id - prev_id);
                    let per_frame = now.saturating_sub(prev_at) / gap;
                    self.frame_interval_us =
                        observe_frame_interval(self.frame_interval_us, per_frame);
                    self.last_frame_seen = Some((id, now));
                }
                None => {
                    self.last_frame_seen = Some((id, now));
                }
                _ => {}
            }
        }
        if id > self.counts.highest_seen_frame_id {
            self.open_ids_below(id, now)?;
            self.mark_newer(id, now);
            self.counts.highest_seen_frame_id = id;
            self.known_upto = self.known_upto.max(id);
        }
        match self.slots.get_mut(&id) {
            Some(Slot::Lost { .. } | Slot::Complete(_)) => {
                return self.late_shard(&header, is_retx)
            }
            Some(Slot::Tracking(asm)) => {
                if !asm.first.same_frame(&header) {
                    return Err(Damaged);
                }
            }
            Some(Slot::Unseen { .. }) | None => {
                if !self.make_room(now, true, output) || !self.is_open(id) {
                    return Ok(());
                }
                let newer_at = self.newer_at_for(id, now);
                let asm = Asm::new(header, now, newer_at, self.shard_size, &mut self.slab_pool);
                self.slots.insert(id, Slot::Tracking(Box::new(asm)));
            }
        }
        self.add_shard(now, header, shard, is_retx, output)?;
        self.advance(now, output);
        Ok(())
    }

    fn is_open(&self, id: u32) -> bool {
        !self.exhausted
            && self.from.is_none_or(|_| id >= self.next_expected)
            && matches!(self.slots.get(&id), None | Some(Slot::Unseen { .. }))
    }

    fn newer_at_for(&self, id: u32, now: u64) -> Option<u64> {
        let next = id.checked_add(1)?;
        let has_newer = self
            .slots
            .range(next..)
            .any(|(_, slot)| matches!(slot, Slot::Tracking(_) | Slot::Complete(_)));
        has_newer.then_some(now)
    }

    fn add_shard(
        &mut self,
        now: u64,
        header: ShardHeader,
        shard: &[u8],
        is_retx: bool,
        output: &mut Output,
    ) -> Result<(), Damaged> {
        let id = header.frame_id;
        let index = usize::from(header.index);
        let is_duplicate =
            matches!(self.slots.get(&id), Some(Slot::Tracking(asm)) if asm.has_shard(index));
        if is_duplicate || !self.make_room(now, false, output) {
            return Ok(());
        }
        let Some(Slot::Tracking(asm)) = self.slots.get_mut(&id) else {
            return Ok(());
        };
        if is_retx {
            asm.had_retx = true;
        } else {
            if asm.received > 0 {
                let gap = now.saturating_sub(asm.last_arrival) as i64;
                let send_gap =
                    i64::from((header.send_us.wrapping_sub(asm.last_send_us) as i32).max(0));
                if gap - send_gap > STALL_EXCESS_MIN {
                    asm.excesses.push(gap - send_gap);
                }
            }
            asm.original_received += 1;
        }
        asm.last_send_us = header.send_us;
        asm.last_arrival = now;
        asm.highest_index = asm.highest_index.max(index);
        asm.write_shard(index, self.shard_size, shard);
        asm.received += 1;
        if asm.received >= usize::from(asm.first.k) {
            return self.complete(now, id, header, output);
        }
        Ok(())
    }

    fn complete(
        &mut self,
        now: u64,
        id: u32,
        last: ShardHeader,
        output: &mut Output,
    ) -> Result<(), Damaged> {
        let Some(Slot::Tracking(mut asm)) = self.slots.remove(&id) else {
            return Ok(());
        };
        let (k, m) = (usize::from(asm.first.k), usize::from(asm.first.m));
        let key = asm.first.is_key();
        let data_bytes = k.checked_mul(self.shard_size).ok_or(Damaged)?;
        let recovered_from_parity = !asm.has_all_data_shards();
        let mut blob = if !recovered_from_parity {
            if !asm.in_order_data {
                asm.reorder_data_in_place(self.shard_size);
            }
            if asm.slab.len() < data_bytes {
                self.slab_pool.release(asm.slab);
                return Err(Damaged);
            }
            std::mem::take(&mut asm.slab)
        } else {
            let max_index = asm
                .shard_indices
                .iter()
                .copied()
                .max()
                .map(usize::from)
                .ok_or(Damaged)?;
            let scratch_shards = max_index.checked_add(1).map(|n| n.max(k)).ok_or(Damaged)?;
            let scratch_bytes = scratch_shards.checked_mul(self.shard_size).ok_or(Damaged)?;
            let max_scratch = scratch_bytes.saturating_mul(2).max(64 * 1024);
            let mut scratch = self.slab_pool.acquire(scratch_bytes, max_scratch);
            if scratch.len() < scratch_bytes {
                scratch.resize(scratch_bytes, 0);
            }
            for (slot, &index) in asm.shard_indices.iter().enumerate() {
                let src_start = slot * self.shard_size;
                let src_end = src_start + self.shard_size;
                let dst_start = usize::from(index) * self.shard_size;
                let dst_end = dst_start + self.shard_size;
                if src_end > asm.slab.len() || dst_end > scratch.len() {
                    self.slab_pool.release(std::mem::take(&mut asm.slab));
                    self.slab_pool.release(scratch);
                    return Err(Damaged);
                }
                scratch[dst_start..dst_end].copy_from_slice(&asm.slab[src_start..src_end]);
            }
            self.slab_pool.release(std::mem::take(&mut asm.slab));
            if self
                .rs_decoder
                .reconstruct_in_place(k, m, self.shard_size, &mut scratch, &asm.present)
                .is_none()
            {
                self.slab_pool.release(scratch);
                return Err(Damaged);
            }
            scratch
        };
        let frame_bytes = (asm.first.frame_bytes as usize).min(data_bytes);
        debug_assert!(frame_bytes <= MAX_BLOB);
        let Some(prefix) = FramePrefix::decode(&blob[..frame_bytes], key) else {
            self.slab_pool.release(blob);
            return Err(Damaged);
        };
        if frame_bytes <= PREFIX_LEN {
            self.slab_pool.release(blob);
            return Err(Damaged);
        }
        self.counts.frames_complete = self.counts.frames_complete.wrapping_add(1);
        if recovered_from_parity || asm.had_retx {
            self.counts.frames_recovered = self.counts.frames_recovered.wrapping_add(1);
        }
        self.counts.last_complete_frame_id = self.counts.last_complete_frame_id.max(id);
        output.completed = true;
        if !asm.had_retx {
            let owd_us = (now as u32).wrapping_sub(last.send_us) as i32;
            if let Some(prev) = self.last_owd_us {
                let delta = u64::from(owd_us.wrapping_sub(prev).unsigned_abs());
                self.observe_jitter(delta);
            }
            self.last_owd_us = Some(owd_us);
            output.owd = Some((id, owd_us));
            if let Some(spread) = asm.spread(now, last.send_us) {
                output.sample(spread, false);
            }
        }
        self.retiring.push_back(Retiring {
            id,
            first: asm.first,
            seen: asm.present,
            received: asm.original_received as u32,
            expected: (k + m) as u32,
            highest_index: asm.highest_index,
            retire_at: now + RETIRE_AFTER_COMPLETE,
            lost: false,
        });
        let access_len = frame_bytes - PREFIX_LEN;
        let access_unit = if blob.capacity() <= access_len.saturating_mul(2).max(64 * 1024) {
            blob.copy_within(PREFIX_LEN..frame_bytes, 0);
            blob.truncate(access_len);
            blob
        } else {
            let out = blob[PREFIX_LEN..frame_bytes].to_vec();
            self.slab_pool.release(blob);
            out
        };
        let frame = Delivered {
            id,
            prefix,
            access_unit,
        };
        self.slots
            .insert(id, Slot::Complete(Box::new(Done { frame, key })));
        Ok(())
    }

    /// Declares `id` lost: a tracked frame counts its shards now and gives its sample (Direct §7.2, §5.11). Before
    /// the SWITCH no frame is lost (§12.2): one that makes room is dropped, and nothing is kept of it.
    fn lose(&mut self, id: u32, now: u64, output: &mut Output) {
        if self.from.is_none() {
            if let Some(Slot::Tracking(asm)) = self.slots.remove(&id) {
                self.slab_pool.release(asm.slab);
            }
            return;
        }
        let Some(slot) = self.slots.get_mut(&id) else {
            return;
        };
        let had_shards = match slot {
            Slot::Tracking(asm) => {
                if !asm.had_retx {
                    if let Some(spread) = asm.spread(asm.last_arrival, asm.last_send_us) {
                        output.sample(spread, true);
                    }
                }
                let entry = Retiring {
                    id,
                    first: asm.first,
                    seen: std::mem::take(&mut asm.present),
                    received: asm.original_received as u32,
                    expected: (usize::from(asm.first.k) + usize::from(asm.first.m)) as u32,
                    highest_index: asm.highest_index,
                    retire_at: now + LOST_RETIRE_AFTER,
                    lost: true,
                };
                self.slab_pool.release(std::mem::take(&mut asm.slab));
                self.counts.shards_received =
                    self.counts.shards_received.wrapping_add(entry.received);
                self.counts.shards_expected = self
                    .counts
                    .shards_expected
                    .wrapping_add(entry.counted_expected());
                self.retiring.push_back(entry);
                true
            }
            Slot::Unseen { .. } => false,
            _ => return,
        };
        *slot = Slot::Lost { had_shards };
    }

    /// A shard of a resolved frame whose entry still retires, credited once (excluding
    /// `VIDEO_RETX` shards so `Parity` sees true pre-FEC loss); one that disagrees with the
    /// frame is damage (§5.4).
    fn late_shard(&mut self, header: &ShardHeader, is_retx: bool) -> Result<(), Damaged> {
        let (id, index) = (header.frame_id, usize::from(header.index));
        let Some(entry) = self.retiring.iter_mut().find(|entry| entry.id == id) else {
            return Ok(());
        };
        if !entry.first.same_frame(header) {
            return Err(Damaged);
        }
        if is_retx || index >= entry.expected as usize || has_bit(&entry.seen, index) {
            return Ok(());
        }
        set_bit(&mut entry.seen, index);
        let before = entry.counted_expected();
        entry.received += 1;
        entry.highest_index = entry.highest_index.max(index);
        if entry.lost {
            self.counts.shards_received = self.counts.shards_received.wrapping_add(1);
            self.counts.shards_expected = self
                .counts
                .shards_expected
                .wrapping_add(entry.counted_expected() - before);
        }
        Ok(())
    }

    /// A PING's last_sent_frame_id (§6.2 rule 2).
    pub(crate) fn on_host_sent(&mut self, now: u64, last_sent: u32) -> Result<(), Damaged> {
        if last_sent == 0 || self.host_sent.is_some_and(|(id, _)| id >= last_sent) {
            return Ok(());
        }
        self.host_sent = Some((last_sent, now));
        if self.from.is_some() && last_sent >= self.next_expected {
            self.open_ids_below(last_sent.saturating_add(1), now)?;
            self.known_upto = self.known_upto.max(last_sent);
        }
        Ok(())
    }

    /// The highest last_sent_frame_id a PING carried, 0 when none.
    pub(crate) fn host_sent(&self) -> u32 {
        self.host_sent.map_or(0, |(id, _)| id)
    }

    /// When a rule may next NACK, lose a frame, or retire an entry.
    pub(crate) fn next_deadline(&self) -> Option<u64> {
        let mut next = self.retiring.iter().map(|entry| entry.retire_at).min();
        if self.from.is_none() {
            return next;
        }
        let grace = self.reorder_grace();
        let silence = FRAME_SILENCE.max(grace);
        let can_nack = self.can_nack();
        let tail_probe = self.tail_probe_after();
        let nack_wait = self.nack_wait();
        let mut consider = |at: u64| next = Some(next.map_or(at, |current: u64| current.min(at)));
        let by_host = self.host_sent.map(|(id, at)| (id, at + grace));
        for (id, slot) in &self.slots {
            if let Some((_, at)) = by_host.filter(|(sent, _)| id <= sent) {
                match slot {
                    Slot::Tracking(asm) if asm.nacked_at.is_none() => consider(at),
                    Slot::Unseen { .. } => consider(at),
                    _ => {}
                }
            }
            match slot {
                Slot::Tracking(asm) => {
                    if let Some(nacked_at) = asm.nacked_at {
                        consider(nacked_at + nack_wait);
                    } else {
                        if let Some(at) = asm.newer_at {
                            consider(at + grace);
                        } else if can_nack && asm.is_nackable() {
                            consider(asm.last_arrival + tail_probe);
                        }
                        consider(asm.last_arrival + silence);
                    }
                    consider(asm.first_arrival + REASSEMBLY_AGE);
                }
                Slot::Unseen { newer_at: Some(at) } => consider(at + grace),
                _ => {}
            }
        }
        next
    }

    /// §6.2's rules 1 to 4, 1-round shard NACK + tail-loss probe, and retirement at `now`, then
    /// delivery.
    pub(crate) fn on_timer(&mut self, now: u64, output: &mut Output) {
        if self.from.is_some() {
            let grace = self.reorder_grace();
            let silence = FRAME_SILENCE.max(grace);
            let can_nack = self.can_nack();
            let tail_probe = self.tail_probe_after();
            let nack_wait = self.nack_wait();
            let host_sent = self
                .host_sent
                .filter(|(_, at)| now.saturating_sub(*at) >= grace)
                .map(|(id, _)| id);

            if can_nack {
                for (&id, slot) in &mut self.slots {
                    let Slot::Tracking(asm) = slot else { continue };
                    if asm.nacked_at.is_some() {
                        continue;
                    }
                    let by_host = host_sent.is_some_and(|sent| id <= sent);
                    let is_newer = asm
                        .newer_at
                        .is_some_and(|at| now.saturating_sub(at) >= grace);
                    let is_tail_probe = asm.newer_at.is_none()
                        && now.saturating_sub(asm.last_arrival) >= tail_probe;
                    if by_host || is_newer || is_tail_probe {
                        if let Some(indices) = asm.missing_for_nack() {
                            asm.nacked_at = Some(now);
                            output.nacks.push((id, indices));
                        }
                    }
                }
            }

            let expired: Vec<u32> = self
                .slots
                .iter()
                .filter(|(id, slot)| {
                    let by_host = host_sent.is_some_and(|sent| **id <= sent);
                    let is_newer =
                        |at: &Option<u64>| at.is_some_and(|at| now.saturating_sub(at) >= grace);
                    match slot {
                        Slot::Tracking(asm) => {
                            if now.saturating_sub(asm.first_arrival) >= REASSEMBLY_AGE {
                                return true;
                            }
                            if let Some(nacked_at) = asm.nacked_at {
                                return now.saturating_sub(nacked_at) >= nack_wait;
                            }
                            by_host
                                || is_newer(&asm.newer_at)
                                || now.saturating_sub(asm.last_arrival) >= silence
                        }
                        Slot::Unseen { newer_at } => by_host || is_newer(newer_at),
                        _ => false,
                    }
                })
                .map(|(id, _)| *id)
                .collect();
            for id in expired {
                self.lose(id, now, output);
            }
            self.advance(now, output);
        }
        let (mut received, mut expected) = (0u32, 0u32);
        self.retiring.retain(|entry| {
            let due = entry.retire_at <= now;
            if due && !entry.lost {
                received = received.wrapping_add(entry.received);
                expected = expected.wrapping_add(entry.expected);
            }
            !due
        });
        self.counts.shards_received = self.counts.shards_received.wrapping_add(received);
        self.counts.shards_expected = self.counts.shards_expected.wrapping_add(expected);
    }

    /// Delivers in frame-id order (§6.3); while waiting for a key frame, skips unresolved older
    /// P-frames as soon as a newer recovery key frame is complete (matching Direct Media's
    /// `skip_to_key`).
    fn advance(&mut self, now: u64, output: &mut Output) {
        if self.from.is_none() || self.exhausted {
            return;
        }
        loop {
            let id = self.next_expected;
            if id > self.known_upto && !self.slots.contains_key(&id) {
                break;
            }
            match self
                .slots
                .remove(&id)
                .unwrap_or(Slot::Unseen { newer_at: None })
            {
                Slot::Complete(done) => {
                    self.last_lost_unseen = None;
                    let ends_wait = self
                        .waiting_after
                        .is_none_or(|after| done.key && id > after);
                    if ends_wait {
                        self.waiting_after = None;
                        output.delivered.push(done.frame);
                    }
                }
                Slot::Lost { had_shards } => {
                    let extends = !had_shards && self.last_lost_unseen == Some(id.wrapping_sub(1));
                    if !extends {
                        self.counts.loss_events = self.counts.loss_events.wrapping_add(1);
                    }
                    output.losses.push(Loss {
                        id,
                        had_shards,
                        new_event: !extends,
                    });
                    self.last_lost_unseen = (!had_shards).then_some(id);
                    self.waiting_after = Some(self.waiting_after.map_or(id, |after| after.max(id)));
                }
                unresolved => {
                    self.slots.insert(id, unresolved);
                    if !self.skip_to_key(now, output) {
                        break;
                    }
                    continue;
                }
            }
            match id.checked_add(1) {
                Some(next) => self.next_expected = next,
                None => {
                    self.exhausted = true;
                    break;
                }
            }
        }
    }

    /// While waiting for a key frame above `waiting_after`, jumps `next_expected` directly to the
    /// first complete key frame above `waiting_after`, discarding unresolved older P-frames so
    /// recovery is never stalled for up to `FRAME_SILENCE` / `reorder_grace`.
    fn skip_to_key(&mut self, now: u64, output: &mut Output) -> bool {
        let Some(after) = self.waiting_after else {
            return false;
        };
        let key_id = self.slots.iter().find_map(|(&id, slot)| match slot {
            Slot::Complete(done) if done.key && id > after => Some(id),
            _ => None,
        });
        let Some(key_id) = key_id else {
            return false;
        };
        let skipped: Vec<u32> = self.slots.range(..key_id).map(|(&id, _)| id).collect();
        for id in skipped {
            if matches!(self.slots.get(&id), Some(Slot::Tracking(_))) {
                self.lose(id, now, output);
            }
            self.slots.remove(&id);
        }
        self.next_expected = key_id;
        self.last_lost_unseen = None;
        true
    }
}

#[cfg(test)]
mod tests {
    use rdx_datagram::{fec::encode_parity, FLAG_KEY, FLAG_PARITY};

    use super::*;
    use crate::datagram::testutil::Rng;
    use crate::VideoCodec;

    const SHARD: usize = 1100;
    const MS: u64 = 1_000;

    fn unit(id: u32, bytes: usize) -> Vec<u8> {
        (0..bytes).map(|at| (at as u32 ^ id) as u8).collect()
    }

    /// Frame `id`'s shards with real parity: the prefix, `bytes` of access unit, `m` parity shards.
    fn frame(id: u32, key: bool, bytes: usize, m: usize) -> Vec<(ShardHeader, Vec<u8>)> {
        let prefix = FramePrefix {
            width: 8,
            height: 8,
            codec: VideoCodec::H264,
            key,
            capture_us: 0,
        };
        let mut blob = prefix.encode().to_vec();
        blob.extend(unit(id, bytes));
        let frame_bytes = blob.len();
        let k = frame_bytes.div_ceil(SHARD);
        blob.resize(k * SHARD, 0);
        let parity = encode_parity(&blob, k, m, SHARD);
        blob.extend_from_slice(&parity);
        (0..k + m)
            .map(|index| {
                let key_flag = if key { FLAG_KEY } else { 0 };
                let header = ShardHeader {
                    frame_id: id,
                    flags: key_flag | if index >= k { FLAG_PARITY } else { 0 },
                    discarded_before: 0,
                    index: index as u16,
                    k: k as u16,
                    m: m as u16,
                    frame_bytes: frame_bytes as u32,
                    send_us: 0,
                };
                (header, blob[index * SHARD..(index + 1) * SHARD].to_vec())
            })
            .collect()
    }

    fn started(from: u32) -> Reassembly {
        let mut reassembly = Reassembly::new(SHARD);
        reassembly
            .start(0, from, &mut Output::default())
            .expect("starts");
        reassembly
    }

    fn feed(reassembly: &mut Reassembly, now: u64, shards: &[(ShardHeader, Vec<u8>)]) -> Output {
        let mut output = Output::default();
        for (header, shard) in shards {
            reassembly
                .on_shard(now, *header, shard, &mut output)
                .expect("a good shard");
        }
        output
    }

    fn timer(reassembly: &mut Reassembly, now: u64) -> Output {
        let mut output = Output::default();
        reassembly.on_timer(now, &mut output);
        output
    }

    fn ids(output: &Output) -> Vec<u32> {
        output.delivered.iter().map(|frame| frame.id).collect()
    }

    fn lost(output: &Output) -> Vec<u32> {
        output.losses.iter().map(|loss| loss.id).collect()
    }

    /// §6.3: frames are delivered in id order, a complete frame waiting for an older one; parity rebuilds a frame;
    /// after a loss, frames that are not key frames are dropped until a complete key frame above the lost one.
    #[test]
    fn frames_go_in_order_and_after_a_loss_only_from_a_key_frame() {
        let mut r = started(1);
        let two = frame(2, false, 3000, 2);
        assert!(
            ids(&feed(&mut r, 0, &two)).is_empty(),
            "frame 2 waits for 1"
        );
        let one = frame(1, true, 3000, 2);
        let output = feed(&mut r, 1, &one[2..]);
        assert_eq!(ids(&output), [1, 2], "1 rebuilt from parity, then 2");
        assert_eq!(output.delivered[0].access_unit, unit(1, 3000));

        feed(&mut r, 10 * MS, &frame(3, false, 3000, 2)[..1]);
        feed(&mut r, 11 * MS, &frame(4, false, 3000, 2));
        let output = timer(&mut r, 11 * MS + REORDER_GRACE_INITIAL);
        assert_eq!(lost(&output), [3]);
        assert!(ids(&output).is_empty(), "4 is not a key frame");
        assert!(r.is_waiting_for_key());
        assert!(ids(&feed(&mut r, 30 * MS, &frame(5, false, 100, 2))).is_empty());
        assert_eq!(ids(&feed(&mut r, 31 * MS, &frame(6, true, 100, 2))), [6]);
        assert!(!r.is_waiting_for_key());
        assert_eq!(ids(&feed(&mut r, 32 * MS, &frame(7, false, 100, 2))), [7]);
    }

    /// §6.2's four timed rules, each at its bound and not before, with the page's clock injected.
    #[test]
    fn each_expiry_rule_loses_a_frame_at_its_bound() {
        let partial = |id| frame(id, true, 3000, 2)[..1].to_vec();
        // 1: a newer frame's shard REORDER_GRACE_INITIAL ago on cold start, relaxing to
        // REORDER_GRACE (5 ms) once clean LAN probe PINGs confirm low jitter.
        let mut r = started(1);
        feed(&mut r, 0, &partial(1));
        feed(&mut r, MS, &partial(2));
        assert!(lost(&timer(&mut r, MS + REORDER_GRACE_INITIAL - 1)).is_empty());
        assert_eq!(lost(&timer(&mut r, MS + REORDER_GRACE_INITIAL)), [1]);
        let mut lan = started(1);
        for _ in 0..=JITTER_WARMUP_SAMPLES {
            lan.on_ping_owd(5_000);
        }
        feed(&mut lan, 0, &partial(1));
        feed(&mut lan, MS, &partial(2));
        assert!(lost(&timer(&mut lan, MS + REORDER_GRACE - 1)).is_empty());
        assert_eq!(lost(&timer(&mut lan, MS + REORDER_GRACE)), [1]);
        // 2: a PING saying the frame went, cold-start grace ago; it reaches a frame no shard of which came.
        let mut r = started(1);
        feed(&mut r, 0, &partial(1));
        r.on_host_sent(2 * MS, 2).expect("in bounds");
        assert!(lost(&timer(&mut r, 2 * MS + REORDER_GRACE_INITIAL - 1)).is_empty());
        assert_eq!(lost(&timer(&mut r, 2 * MS + REORDER_GRACE_INITIAL)), [1, 2]);
        // 2, for a PING read before the SWITCH: its grace counts from the SWITCH (§12.2).
        let mut r = Reassembly::new(SHARD);
        feed(&mut r, 0, &partial(1));
        r.on_host_sent(0, 2).expect("in bounds");
        r.start(10 * MS, 1, &mut Output::default()).expect("starts");
        assert!(lost(&timer(&mut r, 10 * MS + REORDER_GRACE_INITIAL - 1)).is_empty());
        assert_eq!(
            lost(&timer(&mut r, 10 * MS + REORDER_GRACE_INITIAL)),
            [1, 2]
        );
        // 3: no shard for FRAME_SILENCE, counted from the newest.
        let mut r = started(1);
        let shards = frame(1, true, 5000, 2);
        feed(&mut r, 0, &shards[..1]);
        feed(&mut r, 60 * MS, &shards[1..2]);
        assert!(lost(&timer(&mut r, 60 * MS + FRAME_SILENCE - 1)).is_empty());
        assert_eq!(lost(&timer(&mut r, 60 * MS + FRAME_SILENCE)), [1]);
        // 4: REASSEMBLY_AGE after the first shard, however it trickles.
        let mut r = started(1);
        let shards = frame(1, true, 40 * SHARD, 2);
        for (index, shard) in shards.iter().take(21).enumerate() {
            let now = index as u64 * 50 * MS;
            feed(&mut r, now, std::slice::from_ref(shard));
            if now < REASSEMBLY_AGE {
                assert!(lost(&timer(&mut r, now)).is_empty(), "{now}");
            }
        }
        assert!(lost(&timer(&mut r, REASSEMBLY_AGE - 1)).is_empty());
        assert_eq!(lost(&timer(&mut r, REASSEMBLY_AGE)), [1]);
    }

    /// §6.1: a ninth frame loses the oldest incomplete one, before the SWITCH too; a shard past 8 MiB also does.
    #[test]
    fn the_bounds_lose_the_oldest_incomplete_frame() {
        for is_started in [true, false] {
            let mut r = if is_started {
                started(1)
            } else {
                Reassembly::new(SHARD)
            };
            for id in 1..=8 {
                feed(&mut r, 0, &frame(id, true, 3000, 2)[..1]);
            }
            assert_eq!(r.held().0, 8);
            let output = feed(&mut r, 0, &frame(9, true, 3000, 2)[..1]);
            assert_eq!(r.held().0, 8, "started {is_started}");
            assert_eq!(lost(&output), if is_started { vec![1] } else { vec![] });
            if !is_started {
                assert!(!r.slots.contains_key(&1), "dropped, not held as lost");
                assert_eq!(r.slots.len(), REASSEMBLY_FRAMES);
            }
        }
        let mut r = started(1);
        let big = |id| frame(id, true, 3000 * SHARD, 2);
        let (one, two, three) = (big(1), big(2), big(3));
        feed(&mut r, 0, &one[..2600]);
        feed(&mut r, 0, &two[..2600]);
        let output = feed(&mut r, 0, &three[..2600]);
        assert_eq!(lost(&output), [1], "three frames of 2600 shards pass 8 MiB");
        assert!(r.held().1 <= REASSEMBLY_BYTES);
    }

    /// The accounting is Direct's: a lost frame counts at its loss through its highest index seen, a late shard
    /// adds to it, and a completed frame counts k + m when it retires.
    #[test]
    fn shards_are_counted_as_direct_counts_them() {
        let mut r = started(1);
        let one = frame(1, true, 3000, 2);
        feed(&mut r, 0, &[one[0].clone(), one[2].clone()]);
        timer(&mut r, FRAME_SILENCE);
        assert_eq!((r.counts.shards_received, r.counts.shards_expected), (2, 3));
        feed(&mut r, FRAME_SILENCE + 1, &one[3..4]);
        assert_eq!(
            (r.counts.shards_received, r.counts.shards_expected),
            (3, 4),
            "a late shard"
        );
        feed(&mut r, FRAME_SILENCE + 2, &frame(2, true, 100, 2)[..1]);
        assert_eq!(r.counts.shards_expected, 4, "counted when it retires");
        timer(&mut r, FRAME_SILENCE + 2 + RETIRE_AFTER_COMPLETE);
        assert_eq!((r.counts.shards_received, r.counts.shards_expected), (4, 7));
        assert_eq!((r.counts.loss_events, r.counts.frames_complete), (1, 1));
    }

    /// §12.2: frames that complete before the SWITCH is read are held and delivered once it is; those below its
    /// frame are dropped.
    #[test]
    fn frames_before_the_switch_are_held_and_delivered_from_it() {
        let mut r = Reassembly::new(SHARD);
        feed(&mut r, 0, &frame(4, true, 100, 2));
        feed(&mut r, 0, &frame(5, true, 100, 2));
        assert!(ids(&feed(&mut r, 0, &frame(6, false, 100, 2))).is_empty());
        let mut output = Output::default();
        r.start(10 * MS, 5, &mut output).expect("starts");
        assert_eq!(ids(&output), [5, 6]);
    }

    /// Authenticated shards that break §5.4 end the attempt: one disagreeing with its frame, a prefix that breaks
    /// §5.6, a jump past what one attempt can number.
    #[test]
    fn a_shard_that_breaks_the_frame_is_damage() {
        let mut r = started(1);
        let one = frame(1, true, 3000, 2);
        feed(&mut r, 0, &one[..1]);
        let mut other = one[1].clone();
        other.0.frame_bytes -= 1;
        assert_eq!(
            r.on_shard(0, other.0, &other.1, &mut Output::default()),
            Err(Damaged)
        );
        let mut r = started(1);
        let mut bad = frame(1, true, 100, 2);
        bad[0].1[5] = 0;
        assert_eq!(
            r.on_shard(0, bad[0].0, &bad[0].1, &mut Output::default()),
            Err(Damaged),
            "the prefix's key flag is not the shards'"
        );
        let mut r = started(1);
        let far = frame(2 + MAX_OPEN_IDS, true, 100, 2);
        assert_eq!(
            r.on_shard(0, far[0].0, &far[0].1, &mut Output::default()),
            Err(Damaged)
        );
        let mut r = started(1);
        let empty = frame(1, true, 0, 2);
        assert_eq!(
            r.on_shard(0, empty[0].0, &empty[0].1, &mut Output::default()),
            Err(Damaged),
            "a prefix and no access unit"
        );
        for resolve_by_loss in [false, true] {
            let mut r = started(1);
            let one = frame(1, true, 3000, 2);
            if resolve_by_loss {
                feed(&mut r, 0, &one[..1]);
                assert_eq!(lost(&timer(&mut r, FRAME_SILENCE)), [1]);
            } else {
                assert_eq!(ids(&feed(&mut r, 0, &one)), [1]);
            }
            let mut other = one[1].clone();
            other.0.k += 1;
            assert_eq!(
                r.on_shard(FRAME_SILENCE, other.0, &other.1, &mut Output::default()),
                Err(Damaged),
                "lost {resolve_by_loss}"
            );
        }
    }

    /// §16: before the SWITCH, a host that sends one shard each of ever new frames holds the page to §6.1's
    /// bound, in what it holds and in what it keeps about frames it dropped.
    #[test]
    fn a_flood_of_frame_ids_before_the_switch_stays_in_bounds() {
        let mut r = Reassembly::new(SHARD);
        for id in 1..=3_000 {
            feed(&mut r, 0, &frame(id, true, 3000, 2)[..1]);
            assert!(r.slots.len() <= REASSEMBLY_FRAMES, "{id}");
            assert!(r.retiring.len() <= REASSEMBLY_FRAMES, "{id}");
        }
    }

    /// A seeded stream of shards from many frames, out of order, lost and late, at random times: the bounds always
    /// hold, delivery only rises, and every frame delivered is the one sent.
    #[test]
    fn random_arrivals_keep_every_bound_and_deliver_only_whole_frames() {
        let mut rng = Rng::new(0x0dd_ba11);
        for round in 0..20 {
            let mut r = started(1);
            let mut now = 0;
            let mut newest = 0;
            let mut pending: Vec<(ShardHeader, Vec<u8>)> = Vec::new();
            for id in 1..60u32 {
                let size = 1 + rng.below(12 * SHARD);
                let mut shards = frame(id, rng.below(4) == 0, size, 2 + rng.below(3));
                shards.retain(|_| rng.below(10) != 0);
                pending.extend(shards);
                let keep = rng.below(30);
                while pending.len() > keep {
                    let (header, shard) = pending.swap_remove(rng.below(pending.len()));
                    now += rng.below(3000) as u64;
                    let mut output = Output::default();
                    r.on_shard(now, header, &shard, &mut output)
                        .expect("good shards");
                    if rng.below(3) == 0 {
                        r.on_timer(now, &mut output);
                    }
                    for delivered in &output.delivered {
                        assert!(delivered.id > newest, "round {round}");
                        newest = delivered.id;
                        let bytes = &delivered.access_unit;
                        assert_eq!(bytes, &unit(delivered.id, bytes.len()));
                    }
                    let (frames, bytes) = r.held();
                    assert!(frames <= REASSEMBLY_FRAMES && bytes <= REASSEMBLY_BYTES);
                }
            }
        }
    }

    /// Cold start holds reorder grace at 15 ms so initial frames survive WAN/Wi-Fi jitter before
    /// OWD samples warm up; clean probe PINGs relax to 5 ms on LAN, jittery PINGs/frames and SRTT
    /// raise grace up to 30 ms.
    #[test]
    fn reorder_grace_adapts_to_cellular_jitter_and_rtt_within_bounds() {
        // Cold start starts at REORDER_GRACE_INITIAL (15 ms): frame 1 arriving 10 ms behind frame 2
        // does not prematurely expire at 5 ms before OWD jitter warms up.
        let mut cold = started(1);
        assert_eq!(cold.reorder_grace(), REORDER_GRACE_INITIAL);
        let c1 = frame(1, true, 3000, 2);
        let c2 = frame(2, false, 3000, 2);
        feed(&mut cold, 0, &c1[..1]);
        feed(&mut cold, MS, &c2);
        assert!(lost(&timer(&mut cold, 11 * MS)).is_empty());
        assert_eq!(ids(&feed(&mut cold, 11 * MS, &c1[1..])), [1, 2]);

        // Clean LAN probe PINGs (5 PINGs -> 4 low-jitter deltas) relax grace to REORDER_GRACE (5 ms).
        let mut lan = started(1);
        for owd in [4_000, 4_100, 4_050, 4_150, 4_100] {
            lan.on_ping_owd(owd);
        }
        assert_eq!(lan.reorder_grace(), REORDER_GRACE);

        // Jittery WAN probe PINGs warm grace up above REORDER_GRACE_INITIAL before frame 1 arrives.
        let mut wan = started(1);
        for owd in [20_000, 32_000, 20_000, 32_000, 20_000] {
            wan.on_ping_owd(owd);
        }
        assert_eq!(wan.reorder_grace(), 24_000);

        // Two frames with 12 ms OWD jump -> jitter = 12 ms -> grace = 24 ms (clamped to [5, 30] ms).
        let mut r = started(1);
        let mut f1 = frame(1, true, 100, 1);
        f1.iter_mut().for_each(|(h, _)| h.send_us = 10_000);
        let mut f2 = frame(2, false, 100, 1);
        f2.iter_mut().for_each(|(h, _)| h.send_us = 20_000);
        feed(&mut r, 30_000, &f1);
        feed(&mut r, 52_000, &f2);
        assert_eq!(r.reorder_grace(), 24_000);

        // Frame 3 arrives partially, frame 4 arrives 1 ms later: at +10 ms (past old 5 ms grace)
        // frame 3 must NOT be lost yet; once its remaining shard arrives at +15 ms, both deliver.
        let f3 = frame(3, false, 3000, 2);
        let f4 = frame(4, false, 3000, 2);
        feed(&mut r, 100 * MS, &f3[..1]);
        feed(&mut r, 101 * MS, &f4);
        assert!(lost(&timer(&mut r, 111 * MS)).is_empty());
        let delivered = feed(&mut r, 116 * MS, &f3[1..]);
        assert_eq!(ids(&delivered), [3, 4]);

        // SRTT=0 is ignored; low LAN SRTT relaxes to 5 ms; WAN SRTT scales srtt/4; high SRTT +
        // jitter scales up to reorder_grace_max = clamp(srtt/2 + 2*jitter, 30 ms, 120 ms).
        let mut rtt = started(1);
        rtt.set_srtt_us(0);
        assert_eq!(rtt.reorder_grace(), REORDER_GRACE_INITIAL);
        rtt.set_srtt_us(4_000);
        assert_eq!(rtt.reorder_grace(), REORDER_GRACE);
        rtt.set_srtt_us(80_000);
        assert_eq!(rtt.reorder_grace(), 20_000);
        rtt.set_srtt_us(400_000);
        assert_eq!(rtt.reorder_grace(), 100_000);
        rtt.set_srtt_us(600_000);
        assert_eq!(rtt.reorder_grace(), REORDER_GRACE_CEIL);

        // WAN + Starlink jitter (50 ms SRTT, 15 ms jitter): grace rises above the old 30 ms cap
        // (`srtt/4 + 2*jitter = 42.5 ms <= clamp(srtt/2 + 2*jitter, 30 ms, 120 ms) = 55 ms`).
        let mut starlink = started(1);
        starlink.set_srtt_us(50_000);
        for owd in [25_000, 40_000, 25_000, 40_000, 25_000] {
            starlink.on_ping_owd(owd);
        }
        assert_eq!(starlink.reorder_grace(), 42_500);
    }

    /// While waiting for a recovery keyframe, completing keyframe `K` immediately skips any
    /// unresolved older P-frame `< K` with 0 ms stall (Direct Media's `skip_to_key` parity).
    #[test]
    fn skip_to_key_delivers_complete_recovery_keyframe_past_incomplete_older_pframe() {
        let mut r = started(1);
        assert_eq!(ids(&feed(&mut r, 0, &frame(1, true, 500, 1))), [1]);
        // Frame 2 is lost via decode error / wait_for_key_after(2).
        r.wait_for_key_after(1);
        // Frame 2 (older incomplete P-frame) receives 1 of 3 shards and would otherwise stall
        // `next_expected = 2` for up to 100 ms (`FRAME_SILENCE`) / `reorder_grace`.
        let f2 = frame(2, false, 3000, 1);
        let f3_key = frame(3, true, 2000, 1);
        assert!(ids(&feed(&mut r, 10 * MS, &f2[..1])).is_empty());
        // Recovery keyframe 3 arrives complete at +11 ms: must skip incomplete P-frame 2 immediately.
        let delivered = feed(&mut r, 11 * MS, &f3_key);
        assert_eq!(ids(&delivered), [3]);
        assert!(!r.is_waiting_for_key());
        assert_eq!(r.next_expected, 4);
    }

    /// 1-round shard NACK + tail-loss probe recovers a dropped tail shard under low SRTT
    /// (`< 120 ms`) without triggering IDR loss or polluting spread samples, stays `>= 20 ms`
    /// (AWDL safety), and skips NACK when `srtt >= 120 ms`.
    #[test]
    fn nack_and_tail_probe_recover_missing_shard_under_low_srtt_and_skip_above_120ms() {
        let mut r = started(1);
        r.set_nack_enabled(true);
        r.set_srtt_us(30 * MS);
        assert_eq!(ids(&feed(&mut r, 0, &frame(1, true, 500, 1))), [1]);

        // Frame 2 has k=3 data shards, m=0 parity: deliver shards 0 and 1, drop tail shard 2.
        let f2 = frame(2, false, 3000, 0);
        assert_eq!(f2.len(), 3);
        let out = feed(&mut r, 10 * MS, &f2[..2]);
        assert!(out.delivered.is_empty() && out.nacks.is_empty());

        // Before 20 ms tail-probe floor (AWDL safe), no NACK fires yet.
        assert!(timer(&mut r, 25 * MS).nacks.is_empty());
        // At +20 ms (`tail_probe_after() == 20 ms` on clean 30 ms SRTT), NACK fires for shard 2
        // without declaring loss (well before `FRAME_SILENCE = 100 ms`).
        let probe = timer(&mut r, 30 * MS);
        assert_eq!(probe.nacks, vec![(2, vec![2])]);
        assert!(probe.losses.is_empty());

        // Retransmitted shard 2 completes frame 2 with `is_retx = true` (zero spread pollution).
        let mut retx_out = Output::default();
        r.on_shard_with_retx(60 * MS, f2[2].0, &f2[2].1, true, &mut retx_out)
            .expect("retx shard");
        assert_eq!(ids(&retx_out), [2]);
        assert!(retx_out.losses.is_empty());
        assert!(retx_out.sample.is_none(), "retx must not pollute spread");

        // M15: after retirement, `shards_received` credits only original `VIDEO` shards (2 for
        // frame 1 + 2 original for frame 2 = 4), NOT the `VIDEO_RETX` shard (5 expected total).
        timer(&mut r, 60 * MS + RETIRE_AFTER_COMPLETE);
        assert_eq!(r.counts.shards_received, 4);
        assert_eq!(r.counts.shards_expected, 5);

        // High SRTT (>= 120 ms): NACK is skipped and frame expires directly to loss after grace.
        let mut high = started(1);
        high.set_nack_enabled(true);
        high.set_srtt_us(NACK_MAX_SRTT_US);
        let h1 = frame(1, true, 3000, 0);
        feed(&mut high, 0, &h1[..2]);
        let after = timer(&mut high, 120 * MS);
        assert!(after.nacks.is_empty());
        assert_eq!(lost(&after), [1]);
    }

    /// H22 + M14: when a frame is missing more than `NACK_MAX_INDICES` (32) shards under low SRTT,
    /// `next_deadline` omits `tail_probe` (avoiding a 0 ms CPU spin until `FRAME_SILENCE`) and
    /// reorder grace escalates immediately instead of stalling `nack_wait` on an unrecoverable NACK.
    #[test]
    fn unrecoverable_missing_count_skips_tail_probe_deadline_and_escalates_without_nack() {
        let mut r = started(1);
        r.set_nack_enabled(true);
        r.set_srtt_us(30 * MS);
        // k = 41 data shards, m = 0 parity.
        let big = frame(1, true, 40 * SHARD, 0);
        assert_eq!(big.len(), 41);

        // Deliver only 1 shard (missing 40 > NACK_MAX_INDICES = 32) at 10 ms.
        feed(&mut r, 10 * MS, &big[..1]);
        assert_eq!(
            r.next_deadline(),
            Some(10 * MS + FRAME_SILENCE),
            "next_deadline must skip tail_probe when missing > NACK_MAX_INDICES"
        );
        // Firing timer at `last_arrival + tail_probe` must emit no NACK and keep deadline > now.
        let at_probe = 10 * MS + r.tail_probe_after();
        let probe_out = timer(&mut r, at_probe);
        assert!(probe_out.nacks.is_empty());
        assert!(r.next_deadline().is_some_and(|d| d > at_probe));

        // Missing 33 shards (8 of 41 received; > aligned NACK_MAX_INDICES = 32): once newer frame
        // arrives and grace passes, escalate directly to loss without issuing a doomed NACK.
        feed(&mut r, at_probe + MS, &big[1..8]);
        let newer_at = at_probe + 2 * MS;
        feed(&mut r, newer_at, &frame(2, false, 100, 0));
        let grace = r.reorder_grace();
        let escalated = timer(&mut r, newer_at + grace);
        assert!(escalated.nacks.is_empty());
        assert_eq!(lost(&escalated), [1]);
    }

    #[test]
    fn frame_id_u32_max_pre_and_post_switch_never_overflows() {
        let mut r = Reassembly::new(SHARD);
        let max_frame = frame(u32::MAX, true, 100, 0);
        // Pre-SWITCH shard at u32::MAX must not panic in `newer_at_for`.
        let pre = feed(&mut r, 10 * MS, &max_frame);
        assert!(pre.delivered.is_empty());

        let mut started_out = Output::default();
        r.start(20 * MS, u32::MAX, &mut started_out).unwrap();
        assert_eq!(started_out.delivered.len(), 1);
        assert_eq!(started_out.delivered[0].id, u32::MAX);
        // Subsequent timers and late shards after u32::MAX completes must not wrap or re-deliver.
        let after = timer(&mut r, 100 * MS);
        assert!(after.delivered.is_empty());
        assert!(after.losses.is_empty());
        let dup = feed(&mut r, 110 * MS, &max_frame);
        assert!(dup.delivered.is_empty());
    }

    /// Item #2 + Item #8: coordinated reassembly retention expands dynamically above 8 (up to 24
    /// frames) under WAN RTT at 60 fps while preserving `REASSEMBLY_BYTES = 8 MiB`, `can_nack`
    /// escalates doomed NACKs immediately to loss when expected repair return exceeds the
    /// coordinated horizon, and 1-leg `carrier_rtt_us` never overwrites E2E `srtt_us` or relaxes
    /// cold-start grace.
    #[test]
    fn adaptive_recovery_horizon_doomed_nack_escalation_and_carrier_rtt_isolation() {
        // (a) Carrier RTT isolation: 2 ms PoP carrier RTT must NOT drop cold-start 15 ms grace to
        // 5 ms and must NOT enable NACK; 120 ms carrier RTT acts as a pre-probe lower bound (30 ms
        // grace), and once 90 ms E2E SRTT arrives, subsequent 2 ms carrier updates never clobber it.
        let mut r = started(1);
        r.set_nack_enabled(true);
        r.set_carrier_rtt_us(2 * MS);
        assert_eq!(r.srtt_us(), None);
        assert_eq!(r.reorder_grace(), REORDER_GRACE_INITIAL);
        assert!(
            !r.can_nack(),
            "1-leg carrier RTT alone must not enable NACK"
        );
        r.set_carrier_rtt_us(120 * MS);
        assert_eq!(r.reorder_grace(), 30 * MS);
        r.set_srtt_us(90 * MS);
        assert_eq!(r.srtt_us(), Some(90 * MS));
        r.set_carrier_rtt_us(2 * MS);
        assert_eq!(
            r.srtt_us(),
            Some(90 * MS),
            "carrier RTT must never overwrite E2E SRTT"
        );
        assert_eq!(r.reorder_grace(), 22_500);

        // (b) 60 fps (16.67 ms interval) + 80 ms E2E RTT + 10 ms jitter: retention expands above 8
        // frames (to 11), holding frame 10 while 9 newer incomplete frames arrive without eviction.
        let mut wan = started(1);
        wan.set_nack_enabled(true);
        wan.set_srtt_us(80 * MS);
        for owd in [20_000, 30_000, 20_000, 30_000, 20_000] {
            wan.on_ping_owd(owd);
        }
        let mut t = 0u64;
        for id in 1..=9u32 {
            t += 16_667;
            feed(&mut wan, t, &frame(id, id == 1, 500, 0));
        }
        assert!(wan.max_frames() > REASSEMBLY_FRAMES && wan.max_frames() <= 24);
        assert!(
            wan.can_nack(),
            "60 fps @ 80 ms fits inside expanded horizon"
        );
        // Hold 10 partial frames simultaneously (would have evicted frame 10 at fixed limit 8).
        for id in 10..=19u32 {
            t += 16_667;
            let out = feed(&mut wan, t, &frame(id, false, 3000, 0)[..1]);
            assert!(
                out.losses.is_empty(),
                "frame {id} must not evict older frame under expanded limit"
            );
        }
        assert_eq!(wan.held().0, 10);

        // (c) High-fps doomed NACK escalation: 120 fps (8.33 ms interval) + 110 ms SRTT + 35 ms
        // jitter -> max_frames caps at 24 (horizon ~192 ms), while expected repair return
        // (grace + srtt + margin) > 250 ms -> `can_nack()` is false and missing frame escalates
        // directly to loss without wasting an RTT on NACK.
        let mut doomed = started(1);
        doomed.set_nack_enabled(true);
        doomed.set_srtt_us(110 * MS);
        for owd in [10_000, 45_000, 10_000, 45_000, 10_000] {
            doomed.on_ping_owd(owd);
        }
        let mut dt = 0u64;
        for id in 1..=8u32 {
            dt += 8_333;
            feed(&mut doomed, dt, &frame(id, id == 1, 500, 0));
        }
        assert_eq!(doomed.max_frames(), 24);
        assert!(!doomed.can_nack(), "doomed NACK must immediately escalate");
        dt += 8_333;
        let f9 = frame(9, false, 3000, 0);
        feed(&mut doomed, dt, &f9[..2]);
        dt += 8_333;
        feed(&mut doomed, dt, &frame(10, false, 500, 0));
        let grace = doomed.reorder_grace();
        let escalated = timer(&mut doomed, dt + grace);
        assert!(escalated.nacks.is_empty(), "must not emit doomed NACK");
        assert_eq!(
            lost(&escalated),
            [9],
            "must escalate immediately to loss/RECOVER"
        );
    }
}
