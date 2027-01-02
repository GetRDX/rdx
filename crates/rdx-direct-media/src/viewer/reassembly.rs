//! Receiver reassembly, FEC reconstruction, strictly ordered delivery and loss detection (§7.5, §7.6).

use std::collections::{BTreeMap, VecDeque};
use std::ops::Deref;
use std::sync::{Arc, Mutex};

use crate::codec::VideoCodec;
use crate::consts::*;
use crate::fec::RsDecoder;
use crate::wire::{FramePrefix, Nack, ShardHeader, FLAG_KEY, FLAG_RECOVERY};

/// The most frame ids a jump may open at once; a larger jump is one lost run.
const MAX_OPEN_IDS: u32 = 1024;
/// Delivery spacing samples kept for the frame interval (§7.6).
const INTERVAL_SAMPLES: usize = 16;
/// Frames lost with shards whose highest shard index is kept, to recognize their late shards as reordering.
const LOST_HIGHEST_KEPT: usize = 32;
/// Largest single slab retained in [`SlabPool`]; giant keyframes are dropped on return so they never pin 32 MiB.
const SLAB_POOL_MAX_SINGLE: usize = 2 * 1024 * 1024;
/// Largest total bytes retained across idle slabs in [`SlabPool`]; trimmed further when active slots fill
/// [`REASSEMBLY_BYTES`].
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
    /// Returns the smallest cached slab with capacity in `min_bytes..=max_bytes`, or the largest available
    /// cached slab with capacity `<= max_bytes`, or an empty `Vec` that grows lazily as shards arrive.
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

    /// Returns a slab to the pool without `clear()`, preserving initialized bytes so the next acquire avoids `memset`.
    fn release(&mut self, buf: Vec<u8>) {
        let cap = buf.capacity();
        if cap == 0 || cap > SLAB_POOL_MAX_SINGLE {
            return;
        }
        if self.slabs.len() >= REASSEMBLY_FRAMES_MAX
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

/// RAII frame slab backed by [`SlabPool`]. Derefs to the trimmed `&[u8]` frame slice; on drop returns the
/// backing buffer to its pool without zeroing it.
pub(crate) struct PooledSlab {
    buf: Vec<u8>,
    len: usize,
    pool: Arc<Mutex<SlabPool>>,
}

impl PooledSlab {
    fn acquire(pool: &Arc<Mutex<SlabPool>>, min_bytes: usize, max_bytes: usize) -> Self {
        let buf = pool
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .acquire(min_bytes, max_bytes);
        Self {
            buf,
            len: 0,
            pool: Arc::clone(pool),
        }
    }

    pub(crate) fn as_slice(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    #[inline]
    fn allocated_bytes(&self) -> usize {
        self.buf.capacity()
    }
}

impl Deref for PooledSlab {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl AsRef<[u8]> for PooledSlab {
    fn as_ref(&self) -> &[u8] {
        self
    }
}

impl Clone for PooledSlab {
    fn clone(&self) -> Self {
        let max_bytes = self.len.saturating_mul(2).max(64 * 1024);
        let mut copy = Self::acquire(&self.pool, self.len, max_bytes);
        if copy.buf.len() < self.len {
            copy.buf.resize(self.len, 0);
        }
        copy.buf[..self.len].copy_from_slice(&self.buf[..self.len]);
        copy.len = self.len;
        copy
    }
}

impl std::fmt::Debug for PooledSlab {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PooledSlab")
            .field("len", &self.len)
            .field("cap", &self.buf.capacity())
            .finish()
    }
}

impl Drop for PooledSlab {
    fn drop(&mut self) {
        let buf = std::mem::take(&mut self.buf);
        self.pool
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .release(buf);
    }
}

/// A frame that completed and passed the prefix check.
#[derive(Debug, Clone)]
pub(crate) struct CompleteFrame {
    pub id: u32,
    pub key: bool,
    pub recovery: bool,
    pub prefix: FramePrefix,
    /// The blob trimmed to frame_bytes: prefix, then the access unit.
    pub blob: PooledSlab,
    pub recv_first_us: i64,
    pub recv_last_us: i64,
    pub complete_us: i64,
    pub send_first_us: u32,
    pub send_last_us: u32,
}

/// What a completed frame contributes to FEEDBACK (§5.11).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Completion {
    pub id: u32,
    /// The delay sample (§5.11).
    pub owd_us: Option<i32>,
    pub shards: u16,
    pub recv_spread_us: u32,
    pub send_spread_us: u32,
}

/// A FEEDBACK spread sample (§5.11): a completed frame's, or a frame's lost in transit, from the shards that
/// arrived.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Spread {
    pub id: u32,
    pub shards: u16,
    pub recv_spread_us: u32,
    pub send_spread_us: u32,
}

impl Completion {
    pub(crate) fn spread(&self) -> Spread {
        Spread {
            id: self.id,
            shards: self.shards,
            recv_spread_us: self.recv_spread_us,
            send_spread_us: self.send_spread_us,
        }
    }
}

/// One lost frame id, reported in delivery order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Loss {
    pub id: u32,
    pub had_shards: bool,
    /// False when the id extends a run of lost ids of which no shard arrived (one loss event, §7.6).
    pub new_event: bool,
}

#[derive(Debug, Default)]
pub(crate) struct Output {
    pub delivered: Vec<CompleteFrame>,
    pub losses: Vec<Loss>,
    pub completions: Vec<Completion>,
    /// The spread samples of frames lost in transit, at their loss (§5.11).
    pub spreads: Vec<Spread>,
    pub dropped_waiting: u64,
    /// A complete key frame ended the wait for one.
    pub key_arrived: bool,
    /// A frame went silent: the endpoint sends a tail-loss PING (§7.6 rule 3).
    pub probe_ping: bool,
    /// The NACKs to send (§7.6).
    pub nacks: Vec<Nack>,
}

/// A frame id jump that would open more than MAX_OPEN_IDS ids at once.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct JumpTooLarge;

struct FrameAsm {
    first: ShardHeader,
    shard_size: usize,
    slab: PooledSlab,
    /// Bitset of shard indices `0..k+m` stored in `slab.buf`.
    present: Vec<u64>,
    /// Wire shard index stored at each dense slot `0..shard_indices.len()` in `slab.buf`.
    /// Storing shards densely prevents sparse high-index shards (e.g. `index = 4095`) from
    /// allocating `(index + 1) * shard_size` heap bytes for a single packet.
    shard_indices: Vec<u16>,
    /// True while every stored shard `slot` holds data shard `index == slot` (`< k`), so
    /// `slab.buf[..k * shard_size]` is already in wire order for the zero-copy fast path.
    in_order_data: bool,
    received: usize,
    highest_index: usize,
    first_arrival: i64,
    first_send_us: u32,
    index0_send_us: Option<u32>,
    last_arrival: i64,
    newer_at: Option<i64>,
    /// send_us of the latest shard to arrive.
    last_send_us: u32,
    /// The excesses of arrival gaps over their send gaps that are above STALL_EXCESS_MIN (§5.11).
    excesses: Vec<i64>,
    /// A tail-loss PING was asked for since the last shard (§7.6 rule 3).
    probed: bool,
    /// Shards that came in VIDEO_RETX, and which indices they hold: they complete the frame but measure nothing
    /// (§7.2, §5.11).
    retransmitted: usize,
    from_retx: Vec<u64>,
}

impl FrameAsm {
    fn new(
        header: ShardHeader,
        now: i64,
        newer_at: Option<i64>,
        shard_size: usize,
        max_slab_bytes: usize,
        pool: &Arc<Mutex<SlabPool>>,
    ) -> Self {
        let total = header.k as usize + header.m as usize;
        let expected_bytes = (header.k as usize).saturating_mul(shard_size);
        Self {
            first: header,
            shard_size,
            slab: PooledSlab::acquire(pool, expected_bytes, max_slab_bytes),
            present: bitset(total),
            shard_indices: Vec::new(),
            in_order_data: true,
            received: 0,
            highest_index: 0,
            first_arrival: now,
            first_send_us: header.send_us,
            index0_send_us: None,
            last_arrival: now,
            newer_at,
            last_send_us: header.send_us,
            excesses: Vec::new(),
            probed: false,
            retransmitted: 0,
            from_retx: Vec::new(),
        }
    }

    #[inline]
    fn total_shards(&self) -> usize {
        self.first.k as usize + self.first.m as usize
    }

    #[inline]
    fn allocated_bytes(&self) -> usize {
        self.slab.allocated_bytes()
    }

    #[inline]
    fn min_growth_for_next_shard(&self, shard_size: usize) -> usize {
        let end = (self.shard_indices.len() + 1).saturating_mul(shard_size);
        end.saturating_sub(self.slab.buf.capacity())
    }

    #[inline]
    fn target_capacity_for(&self, end: usize, shard_size: usize) -> usize {
        let cap = self.slab.buf.capacity();
        if cap >= end {
            return cap;
        }
        let max_needed = (self.first.k as usize).saturating_mul(shard_size).max(end);
        if cap == 0 {
            end
        } else {
            cap.saturating_mul(2).max(end).min(max_needed)
        }
    }

    #[inline]
    fn has_shard(&self, index: usize) -> bool {
        let (word, bit) = (index / 64, 1u64 << (index % 64));
        self.present.get(word).is_some_and(|bits| bits & bit != 0)
    }

    /// Writes `shard` into `slab.buf`, using dense slots `0..shard_indices.len()` so high sparse shard
    /// indices cannot amplify heap allocations past [`REASSEMBLY_BYTES`]. Shorter (unpadded) final data
    /// shards are zero-padded to `shard_size` so RS-FEC sees full-size shards.
    fn write_shard(&mut self, index: usize, shard_size: usize, shard: &[u8], headroom: usize) {
        let slot = if self.has_shard(index) {
            match self
                .shard_indices
                .iter()
                .position(|&stored| usize::from(stored) == index)
            {
                Some(slot) => slot,
                None => return,
            }
        } else {
            let slot = self.shard_indices.len();
            let end = (slot + 1) * shard_size;
            let cap = self.slab.buf.capacity();
            if cap < end {
                let target_cap = self
                    .target_capacity_for(end, shard_size)
                    .min(cap.saturating_add(headroom))
                    .max(end);
                let additional = target_cap.saturating_sub(self.slab.buf.len());
                self.slab.buf.reserve_exact(additional);
            }
            if self.slab.buf.len() < end {
                self.slab.buf.resize(end, 0);
            }
            if index != slot || index >= self.first.k as usize {
                self.in_order_data = false;
            }
            self.shard_indices.push(index as u16);
            test_and_set(&mut self.present, index);
            slot
        };
        let start = slot * shard_size;
        let end = start + shard_size;
        let copy_len = shard.len().min(shard_size);
        self.slab.buf[start..start + copy_len].copy_from_slice(&shard[..copy_len]);
        if copy_len < shard_size {
            self.slab.buf[start + copy_len..end].fill(0);
        }
    }

    /// Permutes dense out-of-order data shards `0..k` into wire order in-place without reallocating.
    fn reorder_data_in_place(&mut self, shard_size: usize) {
        let k = self.first.k as usize;
        if self.shard_indices.len() != k || self.slab.buf.len() < k.saturating_mul(shard_size) {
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
                let (left, right) = self.slab.buf.split_at_mut(hi * shard_size);
                left[lo * shard_size..(lo + 1) * shard_size]
                    .swap_with_slice(&mut right[..shard_size]);
                self.shard_indices.swap(slot, target);
            }
        }
        self.in_order_data = true;
    }

    /// True when every data shard `0..k` is present in `slab.buf` (lossless fast path).
    fn has_all_data_shards(&self) -> bool {
        let k = self.first.k as usize;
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

    /// Whether a copy filled `index`; it no longer counts as one, since its original arrived (§7.2).
    fn take_copy(&mut self, index: usize) -> bool {
        let Some(bits) = self.from_retx.get_mut(index / 64) else {
            return false;
        };
        let bit = 1u64 << (index % 64);
        let was_copy = *bits & bit != 0;
        *bits &= !bit;
        self.retransmitted -= usize::from(was_copy);
        was_copy
    }

    /// The indices that arrived in the frame's own transmission.
    fn seen_originals(&self) -> Vec<u64> {
        if self.from_retx.is_empty() {
            return self.present.clone();
        }
        self.present
            .iter()
            .enumerate()
            .map(|(word, &bits)| bits & !self.from_retx.get(word).copied().unwrap_or(0))
            .collect()
    }

    /// sample_recv_spread_us (§5.11): from the first arrival to the one at `last_arrival`, less the frame's stall
    /// time, and at least 1.
    fn recv_spread(&self, last_arrival: i64) -> u32 {
        let spread = last_arrival - self.first_arrival;
        (spread - self.stall_time(spread)).clamp(1, u32::MAX as i64) as u32
    }

    /// An excess longer than what is left of the frame's arrival without it is a stall, as a link that holds
    /// datagrams for 80-95 ms gives; they are taken longest first. The excesses left are jitter. Behind a bottleneck
    /// each shard waits its turn, and one that jitter holds back is made up by those queued behind it, which then
    /// arrive together: there they are a small part of a long spread and stay in, since taking them out would count
    /// that time twice and read the link faster than it is. When they make up much of what is left (that is less
    /// than STALL_JITTER_SPREAD times the longest of them), the spread is jitter alone and they are taken out too.
    fn stall_time(&self, spread: i64) -> i64 {
        let mut longest = self.excesses.clone();
        longest.sort_unstable_by(|a, b| b.cmp(a));
        let mut rest = spread;
        let mut stalls = 0;
        while stalls < longest.len() && longest[stalls] > rest - longest[stalls] {
            rest -= longest[stalls];
            stalls += 1;
        }
        let (stalled, jitter) = longest.split_at(stalls);
        let is_jitter_alone = jitter
            .first()
            .is_some_and(|first| rest < STALL_JITTER_SPREAD * first);
        let trimmed = if is_jitter_alone {
            &longest[..]
        } else {
            stalled
        };
        trimmed.iter().sum()
    }
}

struct Retiring {
    id: u32,
    seen: Vec<u64>,
    received: u32,
    /// k + m.
    expected: u32,
    retire_at: i64,
    /// Lost, not completed: counted when lost, expecting only the shards up to the highest index seen (§7.2).
    lost: bool,
    highest_index: usize,
}

impl Retiring {
    /// What a lost frame counts as expected in shards_expected: its shards up to the highest index seen, never
    /// fewer than it received (§7.2).
    fn counted_expected(&self) -> u32 {
        let through_highest = (self.highest_index as u32 + 1).min(self.expected);
        through_highest.max(self.received)
    }
}

/// A frame awaiting off-lock Reed-Solomon reconstruction. Held outside `Shared::engine` while
/// [`PendingFec::reconstruct`] runs on the receive thread's reusable [`RsDecoder`], then passed back to
/// [`Reassembly::finish_reconstruct`].
pub(crate) struct PendingFec {
    id: u32,
    arrival: i64,
    last: ShardHeader,
    by_copy: bool,
    shard_size: usize,
    asm: Box<FrameAsm>,
}

impl PendingFec {
    /// Reconstructs missing data shards into `self.asm.slab.buf[..k * shard_size]` using `decoder`.
    pub(crate) fn reconstruct(&mut self, decoder: &mut RsDecoder) -> bool {
        let (k, m) = (self.asm.first.k as usize, self.asm.first.m as usize);
        let shard_size = self.shard_size;
        let Some(data_bytes) = k.checked_mul(shard_size) else {
            return false;
        };
        let Some(max_index) = self
            .asm
            .shard_indices
            .iter()
            .copied()
            .max()
            .map(usize::from)
        else {
            return false;
        };
        let Some(scratch_shards) = max_index.checked_add(1).map(|n| n.max(k)) else {
            return false;
        };
        let Some(scratch_bytes) = scratch_shards.checked_mul(shard_size) else {
            return false;
        };
        let mut scratch = vec![0u8; scratch_bytes];
        for (slot, &index) in self.asm.shard_indices.iter().enumerate() {
            let src_start = slot * shard_size;
            let src_end = src_start + shard_size;
            let dst_start = usize::from(index) * shard_size;
            let dst_end = dst_start + shard_size;
            if src_end > self.asm.slab.buf.len() || dst_end > scratch.len() {
                return false;
            }
            scratch[dst_start..dst_end].copy_from_slice(&self.asm.slab.buf[src_start..src_end]);
        }
        if decoder
            .reconstruct_in_place(k, m, shard_size, &mut scratch, &self.asm.present)
            .is_none()
        {
            return false;
        }
        if self.asm.slab.buf.len() < data_bytes {
            self.asm.slab.buf.resize(data_bytes, 0);
        }
        self.asm.slab.buf[..data_bytes].copy_from_slice(&scratch[..data_bytes]);
        true
    }
}

enum Slot {
    Tracking(Box<FrameAsm>),
    /// Placeholder while `PendingFec::reconstruct` runs outside the engine lock, keeping `tracked()`,
    /// `bookkeeping()`, and `is_receiving_key_after()` accurate.
    Reconstructing {
        key: bool,
        recovery: bool,
        first_arrival: i64,
        bytes: usize,
    },
    Complete {
        frame: Box<CompleteFrame>,
        seen: Vec<u64>,
        received: u32,
        expected: u32,
        newer_at: Option<i64>,
    },
    Lost {
        had_shards: bool,
    },
    Discarded,
    Unseen {
        newer_at: Option<i64>,
    },
}

/// A frame a NACK asked for: how many times, and when the latest NACK's wait ends (§7.6).
#[derive(Debug, Clone, Copy)]
struct Nacked {
    rounds: u8,
    deadline: i64,
}

/// What the timer does with an unresolved frame.
enum Verdict {
    Lose,
    /// Ask for it again, or lose it when it may not be asked for.
    Nack,
}

fn bitset(bits: usize) -> Vec<u64> {
    vec![0u64; bits.div_ceil(64)]
}

/// Whether any index above `index` is set.
fn has_bit_above(seen: &[u64], index: usize) -> bool {
    let (word, bit) = (index / 64, index % 64);
    let above_in_word = if bit == 63 { 0 } else { u64::MAX << (bit + 1) };
    seen[word] & above_in_word != 0 || seen[word + 1..].iter().any(|bits| *bits != 0)
}

fn test_and_set(seen: &mut [u64], index: usize) -> bool {
    let (word, bit) = (index / 64, 1u64 << (index % 64));
    let was = seen[word] & bit != 0;
    seen[word] |= bit;
    was
}

pub(crate) struct Reassembly {
    shard_size: usize,
    /// The codec the answer named: a frame whose prefix names another is lost (§5.10).
    codec: VideoCodec,
    pool: Arc<Mutex<SlabPool>>,
    /// Reusable RS decoder for the synchronous `on_shard` / `on_retx_shard` helpers (simulator & unit tests).
    sync_decoder: RsDecoder,
    next_expected: u32,
    slots: BTreeMap<u32, Slot>,
    known_upto: u32,
    pub highest_seen: u32,
    host_sent: Option<(u32, i64)>,
    gap_ewma: f64,
    last_reorder_at: i64,
    retiring: VecDeque<Retiring>,
    waiting_for_key: bool,
    /// True while only a full IDR (`FLAG_KEY`) may satisfy the wait; non-key `FLAG_RECOVERY`
    /// P-frames are dropped (decode/stream error recovery or initial pre-IDR startup).
    waiting_for_idr: bool,
    last_lost_unseen: Option<u32>,
    /// (id, highest shard index seen) of the last frames lost with shards: a later shard below that index was
    /// reordered, which the speculative rule must see although its frame is already resolved (§7.6 rule 2).
    lost_highest: VecDeque<(u32, usize)>,
    arrivals: VecDeque<i64>,
    /// The smoothed round trip; without one no frame is asked for again (§7.6).
    srtt: Option<i64>,
    /// Smoothed RTT variation (`rtt_var`, RFC 6298), microseconds; None until measured.
    rtt_var: Option<i64>,
    /// k of the latest frame that began to arrive: what a frame asked for whole is counted as (§7.6).
    recent_k: usize,
    nacked: BTreeMap<u32, Nacked>,
    pub shards_received: u64,
    pub shards_expected: u64,
    pub frames_complete: u64,
    pub frames_recovered: u64,
    pub last_complete_id: u32,
    /// Highest frame id actually delivered in order to the decoder (never incremented for
    /// out-of-order frames dropped while `waiting_for_key`).
    pub last_delivered_id: u32,
    pub nacks_sent: u64,
    pub nack_recovered: u64,
    pub nack_expired: u64,
}

impl Reassembly {
    pub fn new(shard_size: usize, codec: VideoCodec) -> Self {
        Self {
            shard_size,
            codec,
            pool: Arc::new(Mutex::new(SlabPool::default())),
            sync_decoder: RsDecoder::new(),
            next_expected: 1,
            slots: BTreeMap::new(),
            known_upto: 0,
            highest_seen: 0,
            host_sent: None,
            gap_ewma: 0.0,
            last_reorder_at: i64::MIN / 2,
            retiring: VecDeque::new(),
            waiting_for_key: false,
            waiting_for_idr: false,
            last_lost_unseen: None,
            lost_highest: VecDeque::new(),
            arrivals: VecDeque::new(),
            srtt: None,
            rtt_var: None,
            recent_k: 0,
            nacked: BTreeMap::new(),
            shards_received: 0,
            shards_expected: 0,
            frames_complete: 0,
            frames_recovered: 0,
            last_complete_id: 0,
            last_delivered_id: 0,
            nacks_sent: 0,
            nack_recovered: 0,
            nack_expired: 0,
        }
    }

    /// The smoothed round trip, None before one is known (§7.6).
    pub fn set_round_trip(&mut self, srtt: Option<i64>) {
        self.srtt = srtt;
    }

    /// Smoothed RTT variation (RFC 6298), used in `nack_answer_time`.
    pub fn set_rtt_var(&mut self, rtt_var: Option<i64>) {
        self.rtt_var = rtt_var.map(|v| v.max(0));
    }

    pub fn set_shard_size(&mut self, shard_size: usize) {
        self.shard_size = shard_size;
    }

    #[cfg(any(test, feature = "sim"))]
    pub fn on_retx_shard(
        &mut self,
        now: i64,
        header: ShardHeader,
        shard: &[u8],
        output: &mut Output,
    ) {
        self.on_retx_shard_sized(now, header, shard, self.shard_size, output);
    }

    pub fn on_retx_shard_sized(
        &mut self,
        now: i64,
        header: ShardHeader,
        shard: &[u8],
        shard_size: usize,
        output: &mut Output,
    ) {
        if let Some(mut pending) =
            self.on_retx_shard_async_sized(now, header, shard, shard_size, output)
        {
            let ok = pending.reconstruct(&mut self.sync_decoder);
            self.finish_reconstruct_into(now, pending, ok, output);
        }
    }

    pub fn on_retx_shard_async_sized(
        &mut self,
        now: i64,
        header: ShardHeader,
        shard: &[u8],
        shard_size: usize,
        output: &mut Output,
    ) -> Option<PendingFec> {
        let id = header.frame_id;
        if !self.nacked.contains_key(&id) {
            return None;
        }
        self.mark_discarded(&header);
        // Making room can lose this frame too, or deliver past it.
        if matches!(self.slots.get(&id), Some(Slot::Unseen { .. }))
            && self.make_room(now, true, shard_size, output)
            && self.nacked.contains_key(&id)
            && self.is_open(id)
        {
            let max_slab = self.max_slab_for_new_frame(header.k as usize, shard_size);
            let asm = FrameAsm::new(
                header,
                now,
                self.newer_at_for(id),
                shard_size,
                max_slab,
                &self.pool,
            );
            self.slots.insert(id, Slot::Tracking(Box::new(asm)));
        }
        let pending = self.add_copy(now, header, shard, shard_size, output);
        self.advance(now, output);
        self.sync_pool_budget();
        pending
    }

    /// A copy of a shard of a tracked frame: it fills a missing index and completes the frame like any other shard,
    /// and measures nothing (§7.6).
    fn add_copy(
        &mut self,
        now: i64,
        header: ShardHeader,
        shard: &[u8],
        shard_size: usize,
        output: &mut Output,
    ) -> Option<PendingFec> {
        let id = header.frame_id;
        let index = header.index as usize;
        let Some(Slot::Tracking(asm)) = self.slots.get(&id) else {
            return None;
        };
        if !asm.first.same_frame(&header) || asm.shard_size != shard_size {
            self.lose(id, now, output);
            return None;
        }
        if asm.has_shard(index) {
            return None;
        }
        let needed = asm.min_growth_for_next_shard(asm.shard_size);
        if needed > 0 && !self.make_room(now, false, needed, output) {
            return None;
        }
        let headroom = REASSEMBLY_BYTES.saturating_sub(self.tracked().1);
        if needed > 0 {
            self.sync_pool_budget();
        }
        let Some(Slot::Tracking(asm)) = self.slots.get_mut(&id) else {
            return None;
        };
        let frame_shard_size = asm.shard_size;
        asm.write_shard(index, frame_shard_size, shard, headroom);
        asm.retransmitted += 1;
        if asm.from_retx.is_empty() {
            asm.from_retx = bitset(asm.total_shards());
        }
        test_and_set(&mut asm.from_retx, index);
        if asm.received + asm.retransmitted >= asm.first.k as usize {
            return self.complete(now, id, header, true, output);
        }
        None
    }

    /// When a NACK's answer could have arrived: one round trip plus jitter (`2 * rtt_var`, falling
    /// back to `srtt / 2` per RFC 6298 before a second RTT sample arrives), the asked shards'
    /// arrival at the frames' shard gap, and a margin.
    fn nack_answer_time(&self, srtt: i64, shards: usize) -> i64 {
        let arrival = (shards as f64 * self.gap_ewma.max(0.0)) as i64;
        let rtt_var = self.rtt_var.unwrap_or(srtt / 2).max(0);
        srtt.max(0) + 2 * rtt_var + arrival + NACK_MARGIN
    }

    /// RTT-adaptive NACK wait cap: stays at `NACK_WAIT_MAX` (150 ms) on low-RTT paths and scales up
    /// to `NACK_WAIT_CAP` (400 ms) so WAN/LTE/5G/relayed links retain 1-RTT NACK recovery.
    fn nack_wait_max(&self, srtt: i64) -> i64 {
        (2 * srtt + 50 * MS).clamp(NACK_WAIT_MAX, NACK_WAIT_CAP)
    }

    /// The NACK for `id` and the shards it counts on: the whole frame when no shard of it arrived, counted as the
    /// shards of the latest frame that began to arrive (the host sends a frame asked for whole as its k data
    /// shards); else its missing indices from the lowest, as many as it lacks and a margin of the frame's parity
    /// share, in at most NACK_RUNS runs.
    fn nack_for(&self, id: u32) -> Option<(Nack, usize)> {
        let asm = match self.slots.get(&id)? {
            Slot::Unseen { .. } => {
                let whole = Nack {
                    frame_id: id,
                    runs: Vec::new(),
                };
                return Some((whole, self.recent_k));
            }
            Slot::Tracking(asm) => asm,
            _ => return None,
        };
        let (k, m) = (asm.first.k as usize, asm.first.m as usize);
        let lacking = k.saturating_sub(asm.received + asm.retransmitted);
        let wanted = lacking + (lacking * m).div_ceil(k);
        let mut runs: Vec<(u16, u16)> = Vec::new();
        let mut asked = 0;
        for index in (0..k + m).filter(|index| !asm.has_shard(*index)) {
            if asked == wanted {
                break;
            }
            let is_full = runs.len() == crate::wire::NACK_RUNS;
            match runs.last_mut() {
                Some((first, count)) if *first as usize + *count as usize == index => *count += 1,
                _ if is_full => break,
                _ => runs.push((index as u16, 1)),
            }
            asked += 1;
        }
        (asked > 0).then_some((Nack { frame_id: id, runs }, asked))
    }

    fn frame_satisfies_wait(&self, is_key: bool, is_recovery: bool) -> bool {
        is_key || (is_recovery && !self.waiting_for_idr)
    }

    /// The conditions for asking for `id` that cost nothing to check (§7.6): the round trip is known, it was asked
    /// for fewer than NACK_ROUNDS times, fewer than NACK_FRAMES other frames are asked for, and while the viewer
    /// waits for a key frame, it is one (or a non-key recovery frame when a full IDR is not required).
    fn may_ask(&self, id: u32) -> bool {
        let rounds = self.nacked.get(&id).map_or(0, |nacked| nacked.rounds);
        let has_room = rounds > 0 || self.nacked.len() < NACK_FRAMES;
        let is_awaited = !self.waiting_for_key
            || matches!(
                self.slots.get(&id),
                Some(Slot::Tracking(asm))
                    if self.frame_satisfies_wait(asm.first.is_key(), asm.first.is_recovery())
            );
        self.srtt.is_some() && rounds < NACK_ROUNDS && has_room && is_awaited
    }

    /// Median observed inter-frame spacing, clamped to physical capture bounds.
    fn cadence_interval_us(&self) -> i64 {
        crate::stats::cadence_interval_us(
            &self.arrivals,
            DEFAULT_FRAME_INTERVAL,
            MIN_CADENCE_INTERVAL,
            SECOND,
        )
    }

    /// Dynamic frame-slot budget in `[REASSEMBLY_FRAMES, REASSEMBLY_FRAMES_MAX]`, scaled from
    /// `srtt + jitter` and observed cadence so 1-round NACKs on 60/120 fps WAN paths survive
    /// without frame-slot eviction while `REASSEMBLY_BYTES` (8 MiB) stays hard-capped.
    fn effective_max_frames(&self) -> usize {
        let Some(srtt) = self.srtt else {
            return REASSEMBLY_FRAMES;
        };
        let interval = self.cadence_interval_us();
        let rtt_var = self.rtt_var.unwrap_or(srtt / 2).max(0);
        let needed_us = self
            .reorder_grace()
            .saturating_add(srtt.max(0))
            .saturating_add(2 * rtt_var)
            .saturating_add(NACK_MARGIN);
        let frames = (needed_us.max(0) as u128)
            .div_ceil(interval as u128)
            .saturating_add(REASSEMBLY_NACK_HEADROOM as u128);
        let frames = usize::try_from(frames).unwrap_or(REASSEMBLY_FRAMES_MAX);
        frames.clamp(REASSEMBLY_FRAMES, REASSEMBLY_FRAMES_MAX)
    }

    /// Remaining time before incoming frames at observed cadence evict `id` from the reassembly
    /// buffer's `effective_max_frames()` budget.
    fn nack_retention_horizon_us(&self, id: u32) -> i64 {
        let max_frames = self.effective_max_frames();
        let (tracked, _) = self.tracked();
        let needs_slot = usize::from(matches!(self.slots.get(&id), Some(Slot::Unseen { .. })));
        let remaining_frames = max_frames.saturating_sub(tracked.saturating_add(needs_slot));
        (remaining_frames as i64).saturating_mul(self.cadence_interval_us())
    }

    /// The NACK to send for `id` and how long to wait for its answer, None when it may not be asked for (§7.6):
    /// besides `may_ask`, a frame a loss already cuts off is not, and a frame whose answer could not arrive within
    /// the adaptive NACK wait cap or before frame-slot eviction is not: skip doomed NACKs and escalate immediately.
    fn nack_to_send(&self, id: u32) -> Option<(Nack, i64)> {
        let srtt = self.srtt?;
        if !self.may_ask(id) || self.is_cut_off(id) {
            return None;
        }
        let (nack, shards) = self.nack_for(id)?;
        let answer = self.nack_answer_time(srtt, shards);
        let horizon = self.nack_retention_horizon_us(id);
        (answer <= self.nack_wait_max(srtt) && answer <= horizon)
            .then_some((nack, answer.max(NACK_WAIT_MIN)))
    }

    /// Asks for `id` again instead of declaring it lost when it may be (§7.6); else declares it lost.
    fn nack_or_lose(&mut self, id: u32, now: i64, output: &mut Output) {
        let Some((nack, wait)) = self.nack_to_send(id) else {
            self.lose(id, now, output);
            return;
        };
        let rounds = self.nacked.get(&id).map_or(0, |nacked| nacked.rounds);
        self.nacked.insert(
            id,
            Nacked {
                rounds: rounds + 1,
                deadline: now + wait,
            },
        );
        if let Some(Slot::Tracking(asm)) = self.slots.get_mut(&id) {
            asm.probed = true;
        }
        self.nacks_sent += 1;
        output.nacks.push(nack);
    }

    /// A frame loss: drop ordinary P-frames until a complete key frame or non-key `FLAG_RECOVERY`
    /// frame arrives (§7.5, §7.6). Preserves an active full-IDR requirement (`waiting_for_idr`).
    pub fn wait_for_key(&mut self) {
        self.waiting_for_key = true;
    }

    /// A decode or stream error, or a loss before any key frame was delivered: drop all non-key
    /// frames (including non-key `FLAG_RECOVERY` P-frames) until a full IDR (`FLAG_KEY`) completes.
    pub fn wait_for_idr(&mut self) {
        self.waiting_for_key = true;
        self.waiting_for_idr = true;
    }

    /// Initial startup before the first IDR arrives: keeps `waiting_for_key` false so an unseen
    /// frame 1 can still be whole-frame NACKed, while forbidding any non-key (or non-key
    /// `FLAG_RECOVERY`) frame from completing or ending a startup loss wait before a true IDR.
    pub fn require_initial_idr(&mut self) {
        self.waiting_for_idr = true;
    }

    /// Whether reassembly is currently waiting for a key or recovery frame to clear a loss/error wait.
    pub fn is_waiting(&self) -> bool {
        self.waiting_for_key
    }

    /// A key (or accepted recovery) frame with an id above `id` is being received: its shards still
    /// arrive, and neither a newer frame, the backstop nor the memory bound has lost it (§7.6).
    pub fn is_receiving_key_after(&self, id: u32) -> bool {
        self.slots
            .range(id.saturating_add(1)..)
            .any(|(_, slot)| match slot {
                Slot::Tracking(asm) => {
                    self.frame_satisfies_wait(asm.first.is_key(), asm.first.is_recovery())
                }
                Slot::Reconstructing { key, recovery, .. } => {
                    self.frame_satisfies_wait(*key, *recovery)
                }
                _ => false,
            })
    }

    /// The frame interval from the last 16 frames' arrival spacing, else 16.7 ms (§7.6).
    pub fn frame_interval(&self) -> i64 {
        if self.arrivals.len() < 2 {
            return DEFAULT_FRAME_INTERVAL;
        }
        let span = self.arrivals.back().expect("two") - self.arrivals.front().expect("two");
        (span / (self.arrivals.len() as i64 - 1)).max(1)
    }

    fn silence(&self) -> i64 {
        SILENCE_MIN.max((4.0 * self.gap_ewma) as i64)
    }

    /// Jitter-adaptive reorder grace before NACK/loss rules declare an out-of-order frame missing:
    /// stays at `REORDER_GRACE` (2 ms) on calm LAN paths and widens up to `REORDER_GRACE_MAX`
    /// (20 ms) when RTT variance rises on Wi-Fi/cellular links. Complete in-order frames still
    /// deliver immediately with zero added delay.
    fn reorder_grace(&self) -> i64 {
        let jitter = self.rtt_var.unwrap_or(0).max(0);
        (REORDER_GRACE + 2 * jitter).clamp(REORDER_GRACE, REORDER_GRACE_MAX)
    }

    pub(crate) fn tracked(&self) -> (usize, usize) {
        let mut frames = 0;
        let mut bytes = 0;
        for slot in self.slots.values() {
            match slot {
                Slot::Tracking(asm) => {
                    frames += 1;
                    bytes += asm.allocated_bytes();
                }
                Slot::Reconstructing { bytes: held, .. } => {
                    frames += 1;
                    bytes += *held;
                }
                Slot::Complete { frame, .. } => {
                    frames += 1;
                    bytes += frame.blob.allocated_bytes();
                }
                _ => {}
            }
        }
        (frames, bytes)
    }

    fn max_slab_for_new_frame(&self, k: usize, shard_size: usize) -> usize {
        let expected = k.saturating_mul(shard_size);
        let headroom = REASSEMBLY_BYTES.saturating_sub(self.tracked().1);
        headroom.min(expected.saturating_mul(2).max(64 * 1024))
    }

    fn sync_pool_budget(&self) {
        let max_retained =
            SLAB_POOL_MAX_BYTES.min(REASSEMBLY_BYTES.saturating_sub(self.tracked().1));
        self.pool
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .set_max_retained(max_retained);
    }

    /// Opens Unseen slots up to `id` (exclusive) for ids never mentioned. Err when more than MAX_OPEN_IDS ids
    /// would then be unresolved: the host sends ids in order and liveness ends an attempt long before a real
    /// outage spans that many, so such a jump breaks an invariant (§5.4 step 9). The bound is on the whole span
    /// from the expected id, so repeated jumps before any timer runs cannot grow the bookkeeping either.
    fn open_ids_below(&mut self, id: u32) -> Result<(), JumpTooLarge> {
        let start = self.next_expected.max(self.known_upto.saturating_add(1));
        if id > self.next_expected && id - self.next_expected > MAX_OPEN_IDS {
            return Err(JumpTooLarge);
        }
        for unseen in start..id {
            self.slots
                .entry(unseen)
                .or_insert(Slot::Unseen { newer_at: None });
        }
        self.known_upto = self.known_upto.max(id.saturating_sub(1));
        Ok(())
    }

    fn mark_newer(&mut self, below: u32, now: i64) {
        for entry in self.retiring.iter_mut() {
            if !entry.lost && entry.id < below {
                entry.retire_at = entry.retire_at.min(now + RETIRE_AFTER_NEWER);
            }
        }
        for (_, slot) in self.slots.range_mut(..below) {
            match slot {
                Slot::Tracking(asm) if asm.newer_at.is_none() => asm.newer_at = Some(now),
                Slot::Unseen { newer_at } if newer_at.is_none() => *newer_at = Some(now),
                Slot::Complete { newer_at, .. } if newer_at.is_none() => *newer_at = Some(now),
                _ => {}
            }
        }
    }

    #[cfg(any(test, feature = "sim"))]
    pub fn on_shard(
        &mut self,
        now: i64,
        header: ShardHeader,
        shard: &[u8],
        output: &mut Output,
    ) -> Result<(), JumpTooLarge> {
        self.on_shard_sized(now, header, shard, self.shard_size, output)
    }

    pub fn on_shard_sized(
        &mut self,
        now: i64,
        header: ShardHeader,
        shard: &[u8],
        shard_size: usize,
        output: &mut Output,
    ) -> Result<(), JumpTooLarge> {
        if let Some(mut pending) =
            self.on_shard_async_sized(now, header, shard, shard_size, output)?
        {
            let ok = pending.reconstruct(&mut self.sync_decoder);
            self.finish_reconstruct_into(now, pending, ok, output);
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn on_shard_async(
        &mut self,
        now: i64,
        header: ShardHeader,
        shard: &[u8],
        output: &mut Output,
    ) -> Result<Option<PendingFec>, JumpTooLarge> {
        self.on_shard_async_sized(now, header, shard, self.shard_size, output)
    }

    pub fn on_shard_async_sized(
        &mut self,
        now: i64,
        header: ShardHeader,
        shard: &[u8],
        shard_size: usize,
        output: &mut Output,
    ) -> Result<Option<PendingFec>, JumpTooLarge> {
        let id = header.frame_id;
        let index = header.index as usize;
        if self
            .lost_highest
            .iter()
            .any(|&(lost, highest)| lost == id && index < highest)
        {
            self.last_reorder_at = now;
        }
        if id < self.next_expected {
            self.late_shard(id, index);
            return Ok(None);
        }
        if id < self.highest_seen {
            self.last_reorder_at = now;
        }
        if id > self.highest_seen {
            self.open_ids_below(id)?;
            self.mark_newer(id, now);
            self.highest_seen = id;
            self.known_upto = self.known_upto.max(id);
        }
        self.mark_discarded(&header);
        match self.slots.get_mut(&id) {
            Some(Slot::Lost { .. }) => {
                self.late_shard(id, index);
                return Ok(None);
            }
            Some(Slot::Discarded | Slot::Reconstructing { .. }) => return Ok(None),
            Some(Slot::Complete {
                seen,
                received,
                expected,
                ..
            }) => {
                // A shard that disagrees with the completed frame (an index past its shard count) is ignored. A
                // missing shard arriving after parity completed the frame was reordered.
                if index < *expected as usize && !test_and_set(seen, index) {
                    *received += 1;
                    if has_bit_above(seen, index) {
                        self.last_reorder_at = now;
                    }
                }
                return Ok(None);
            }
            Some(Slot::Tracking(_)) => {}
            Some(Slot::Unseen { .. }) | None => {
                // Making room can lose this frame too, or deliver past it.
                if !self.make_room(now, true, shard_size, output) || !self.is_open(id) {
                    self.sync_pool_budget();
                    return Ok(None);
                }
                self.recent_k = header.k as usize;
                let max_slab = self.max_slab_for_new_frame(header.k as usize, shard_size);
                let asm = FrameAsm::new(
                    header,
                    now,
                    self.newer_at_for(id),
                    shard_size,
                    max_slab,
                    &self.pool,
                );
                self.slots.insert(id, Slot::Tracking(Box::new(asm)));
            }
        }
        let pending = self.add_shard(now, header, shard, shard_size, output);
        self.advance(now, output);
        self.sync_pool_budget();
        Ok(pending)
    }

    /// A key or recovery frame with discarded_before d marks ids F − d … F − 1 as discarded: not lost, not counted,
    /// not asked for (§7.5).
    fn mark_discarded(&mut self, header: &ShardHeader) {
        if !(header.is_key() || header.is_recovery()) || header.discarded_before == 0 {
            return;
        }
        let id = header.frame_id;
        let first = id
            .saturating_sub(header.discarded_before as u32)
            .max(self.next_expected);
        for discarded in first..id {
            let slot = self.slots.entry(discarded).or_insert(Slot::Discarded);
            if matches!(slot, Slot::Unseen { .. } | Slot::Tracking(_)) {
                *slot = Slot::Discarded;
            }
            self.nacked.remove(&discarded);
        }
    }

    /// Whether frame `id` may begin to be tracked: delivery has not passed it and it is not resolved.
    fn is_open(&self, id: u32) -> bool {
        id >= self.next_expected && matches!(self.slots.get(&id), None | Some(Slot::Unseen { .. }))
    }

    /// When a shard of a newer frame already arrived, a new frame's rule-1 clock starts from it.
    fn newer_at_for(&self, id: u32) -> Option<i64> {
        self.slots.range(id + 1..).find_map(|(_, slot)| match slot {
            Slot::Tracking(asm) => Some(asm.first_arrival),
            Slot::Reconstructing { first_arrival, .. } => Some(*first_arrival),
            Slot::Complete { frame, .. } => Some(frame.recv_first_us),
            _ => None,
        })
    }

    /// The dynamic frame-slot (`[REASSEMBLY_FRAMES, REASSEMBLY_FRAMES_MAX]`) and 8 MiB bound (§7.5):
    /// a new frame beyond either, or a shard beyond the bytes, makes the oldest incomplete frame lost,
    /// as often as it takes. False when no incomplete frame is left to lose and it still does not fit:
    /// the shard is dropped.
    fn make_room(
        &mut self,
        now: i64,
        is_new_frame: bool,
        needed_bytes: usize,
        output: &mut Output,
    ) -> bool {
        let max_frames = self.effective_max_frames();
        loop {
            let (frames, bytes) = self.tracked();
            let has_frame_room = !is_new_frame || frames < max_frames;
            if has_frame_room && bytes.saturating_add(needed_bytes) <= REASSEMBLY_BYTES {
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

    fn add_shard(
        &mut self,
        now: i64,
        header: ShardHeader,
        shard: &[u8],
        shard_size: usize,
        output: &mut Output,
    ) -> Option<PendingFec> {
        let id = header.frame_id;
        let Some(Slot::Tracking(asm)) = self.slots.get_mut(&id) else {
            return None;
        };
        if !asm.first.same_frame(&header) || asm.shard_size != shard_size {
            self.lose(id, now, output);
            return None;
        }
        let index = header.index as usize;
        // An original of an index a copy filled still arrived in its own transmission: it counts as received
        // (§7.2), and its bytes take no more room.
        let was_copy = asm.take_copy(index);
        let needed = if was_copy {
            0
        } else if asm.has_shard(index) {
            return None;
        } else {
            asm.min_growth_for_next_shard(asm.shard_size)
        };
        if needed > 0 && !self.make_room(now, false, needed, output) {
            return None;
        }
        let headroom = REASSEMBLY_BYTES.saturating_sub(self.tracked().1);
        if needed > 0 {
            self.sync_pool_budget();
        }
        let Some(Slot::Tracking(asm)) = self.slots.get_mut(&id) else {
            return None;
        };
        let frame_shard_size = asm.shard_size;
        if index < asm.highest_index {
            self.last_reorder_at = now;
        }
        let gap = now.saturating_sub(asm.last_arrival).max(0);
        if asm.received > 0 && gap < GAP_COUNTED_BELOW {
            self.gap_ewma = (self.gap_ewma + (gap as f64 - self.gap_ewma) / 16.0).max(0.0);
        }
        if asm.received > 0 {
            let send_gap = (header.send_us.wrapping_sub(asm.last_send_us) as i32).max(0);
            let excess = gap - send_gap as i64;
            if excess > STALL_EXCESS_MIN {
                asm.excesses.push(excess);
            }
        }
        asm.last_send_us = header.send_us;
        asm.probed = false;
        asm.last_arrival = asm.last_arrival.max(now);
        asm.highest_index = asm.highest_index.max(index);
        if index == 0 {
            asm.index0_send_us = Some(header.send_us);
        }
        asm.write_shard(index, frame_shard_size, shard, headroom);
        asm.received += 1;
        let (k, m) = (asm.first.k as usize, asm.first.m as usize);
        let have = asm.received + asm.retransmitted;
        if have >= k {
            return self.complete(now, id, header, false, output);
        }
        // A frame that may be asked for, by the conditions that cost nothing to check, is left to rules 1 and 4,
        // which find it once its sending has ended and the host holds all of it (§7.6).
        let cannot_complete = have + (k + m - 1 - asm.highest_index) < k;
        if cannot_complete
            && now - self.last_reorder_at >= REORDER_HOLD_OFF
            && !(self.nacked.contains_key(&id) || self.may_ask(id))
        {
            self.lose(id, now, output);
        }
        None
    }

    /// Completes frame `id` at its completing shard `last`, a copy when `by_copy`: a copy's send_us is when the
    /// host sent it again, so it gives no delay sample (§5.11).
    ///
    /// On the lossless fast path (all `k` data shards present), finishes inline with zero allocation and zero
    /// memcpy by handing the slab straight into `CompleteFrame`. On the lossy path, inserts a
    /// `Slot::Reconstructing` placeholder and returns `Some(PendingFec)` for off-lock RS-FEC reconstruction.
    fn complete(
        &mut self,
        now: i64,
        id: u32,
        last: ShardHeader,
        by_copy: bool,
        output: &mut Output,
    ) -> Option<PendingFec> {
        let Some(Slot::Tracking(mut asm)) = self.slots.remove(&id) else {
            return None;
        };
        let frame_shard_size = asm.shard_size;
        if asm.has_all_data_shards() {
            if !asm.in_order_data {
                asm.reorder_data_in_place(frame_shard_size);
            }
            self.finalize_complete(now, now, id, asm, last, by_copy, false, true, output);
            return None;
        }
        let bytes = asm.allocated_bytes();
        self.slots.insert(
            id,
            Slot::Reconstructing {
                key: asm.first.is_key(),
                recovery: asm.first.is_recovery(),
                first_arrival: asm.first_arrival,
                bytes,
            },
        );
        Some(PendingFec {
            id,
            arrival: now,
            last,
            by_copy,
            shard_size: frame_shard_size,
            asm,
        })
    }

    /// Second phase of off-lock RS-FEC reconstruction: installs the reconstructed frame (or marks it lost on
    /// failure / prefix mismatch) and advances in-order delivery.
    pub fn finish_reconstruct(&mut self, now: i64, pending: PendingFec, ok: bool) -> Output {
        let mut output = Output::default();
        self.finish_reconstruct_into(now, pending, ok, &mut output);
        output
    }

    fn finish_reconstruct_into(
        &mut self,
        now: i64,
        pending: PendingFec,
        ok: bool,
        output: &mut Output,
    ) {
        let id = pending.id;
        if !matches!(self.slots.get(&id), Some(Slot::Reconstructing { .. })) {
            return;
        }
        self.slots.remove(&id);
        self.finalize_complete(
            pending.arrival,
            now,
            id,
            pending.asm,
            pending.last,
            pending.by_copy,
            true,
            ok,
            output,
        );
        self.advance(now, output);
        self.sync_pool_budget();
    }

    #[allow(clippy::too_many_arguments)]
    fn finalize_complete(
        &mut self,
        arrival: i64,
        complete_now: i64,
        id: u32,
        mut asm: Box<FrameAsm>,
        last: ShardHeader,
        by_copy: bool,
        missing_data: bool,
        reconstruct_ok: bool,
        output: &mut Output,
    ) {
        let (k, m) = (asm.first.k as usize, asm.first.m as usize);
        let frame_bytes = asm.first.frame_bytes as usize;
        let key = asm.first.flags & FLAG_KEY != 0;
        // A frame of another codec than the attempt's is lost, never handed to a decoder (§5.10).
        let prefix = if reconstruct_ok && asm.slab.buf.len() >= frame_bytes {
            asm.slab.len = frame_bytes;
            FramePrefix::decode(&asm.slab, key).filter(|prefix| prefix.codec == self.codec)
        } else {
            None
        };
        let was_nacked = self.nacked.remove(&id).is_some();
        let Some(prefix) = prefix else {
            self.nack_expired += u64::from(was_nacked);
            self.slots.insert(id, Slot::Lost { had_shards: true });
            return;
        };
        self.nack_recovered += u64::from(was_nacked);
        let seen = asm.seen_originals();
        self.frames_complete += 1;
        if missing_data {
            self.frames_recovered += 1;
        }
        self.last_complete_id = self.last_complete_id.max(id);
        if asm.received > 0 {
            if self.arrivals.len() == INTERVAL_SAMPLES {
                self.arrivals.pop_front();
            }
            self.arrivals.push_back(asm.first_arrival);
        }
        // A frame a retransmission completed is measured by its own transmission, as a lost frame is (§5.11).
        let (spread_end, send_end) = if asm.retransmitted > 0 {
            (asm.last_arrival, asm.last_send_us)
        } else {
            (arrival, last.send_us)
        };
        output.completions.push(Completion {
            id,
            owd_us: (!by_copy).then(|| (arrival as u32).wrapping_sub(last.send_us) as i32),
            shards: asm.received.min(u16::MAX as usize) as u16,
            recv_spread_us: asm.recv_spread(spread_end),
            send_spread_us: send_end.wrapping_sub(asm.first_send_us),
        });
        let frame = CompleteFrame {
            id,
            key,
            recovery: asm.first.flags & FLAG_RECOVERY != 0,
            prefix,
            blob: asm.slab,
            recv_first_us: asm.first_arrival,
            recv_last_us: arrival,
            complete_us: complete_now,
            send_first_us: asm.index0_send_us.unwrap_or(asm.first_send_us),
            send_last_us: last.send_us,
        };
        self.slots.insert(
            id,
            Slot::Complete {
                frame: Box::new(frame),
                seen,
                received: asm.received as u32,
                expected: (k + m) as u32,
                newer_at: asm.newer_at,
            },
        );
    }

    /// Declares `id` lost. A frame that had shards gives the spread sample of those that arrived (§5.11): a link
    /// that loses every frame it is sent, as a shallow bottleneck does a burst far above its rate, is measured all
    /// the same.
    ///
    /// A loss costs a key frame, so no frame before it, and no frame after it that no key frame precedes, can be
    /// delivered any more: the frames a NACK asked for are lost with it rather than holding the RECOVER back
    /// (§7.6).
    fn lose(&mut self, id: u32, now: i64, output: &mut Output) {
        self.lose_one(id, now, output);
        let futile: Vec<u32> = self
            .nacked
            .keys()
            .copied()
            .filter(|nacked| self.is_cut_off_by(id, *nacked))
            .collect();
        for nacked in futile {
            self.lose_one(nacked, now, output);
        }
    }

    /// Whether frame `id` can no longer be delivered once frame `lost` is lost: it comes before it, or after it with
    /// no key frame known in between (§7.6).
    fn is_cut_off_by(&self, lost: u32, id: u32) -> bool {
        id < lost || !self.has_key_in(lost.saturating_add(1)..=id)
    }

    /// Whether a frame lost and not yet passed by delivery cuts `id` off (`is_cut_off_by`): every lost frame after
    /// it does, and of those before it the nearest decides, since a key frame after it is after the others too.
    fn is_cut_off(&self, id: u32) -> bool {
        let is_lost = |(_, slot): &(&u32, &Slot)| matches!(slot, Slot::Lost { .. });
        let lost_after = self
            .slots
            .range(id.saturating_add(1)..)
            .any(|entry| is_lost(&entry));
        let lost_before = self.slots.range(..id).rev().find(is_lost);
        lost_after || lost_before.is_some_and(|(lost, _)| self.is_cut_off_by(*lost, id))
    }

    /// Whether a frame known to be a key or recovery frame, complete or tracked, has an id in `ids`.
    fn has_key_in(&self, ids: std::ops::RangeInclusive<u32>) -> bool {
        self.slots.range(ids).any(|(_, slot)| match slot {
            Slot::Tracking(asm) => asm.first.is_key() || asm.first.is_recovery(),
            Slot::Reconstructing { key, recovery, .. } => *key || *recovery,
            Slot::Complete { frame, .. } => frame.key || frame.recovery,
            _ => false,
        })
    }

    /// Declares `id` lost by itself. A NACK for it that this pass made is withdrawn: it was never sent, and only a
    /// frame asked for before counts as lost although a NACK asked for it.
    fn lose_one(&mut self, id: u32, now: i64, output: &mut Output) {
        let nacked = self.nacked.remove(&id);
        let Some(slot) = self.slots.get_mut(&id) else {
            return;
        };
        let retiring = match slot {
            Slot::Tracking(asm) => {
                output.spreads.push(Spread {
                    id,
                    shards: asm.received.min(u16::MAX as usize) as u16,
                    recv_spread_us: asm.recv_spread(asm.last_arrival),
                    send_spread_us: asm.last_send_us.wrapping_sub(asm.first_send_us),
                });
                if self.lost_highest.len() == LOST_HIGHEST_KEPT {
                    self.lost_highest.pop_front();
                }
                self.lost_highest.push_back((id, asm.highest_index));
                let total = asm.first.k as usize + asm.first.m as usize;
                Some(Retiring {
                    id,
                    seen: asm.seen_originals(),
                    received: asm.received as u32,
                    expected: total as u32,
                    retire_at: now + LOST_RETIRE_AFTER,
                    lost: true,
                    highest_index: asm.highest_index,
                })
            }
            Slot::Unseen { .. } => None,
            _ => return,
        };
        let withdrawn = output.nacks.iter().position(|nack| nack.frame_id == id);
        if let Some(at) = withdrawn {
            output.nacks.remove(at);
            self.nacks_sent -= 1;
        }
        let was_asked = nacked.is_some_and(|nacked| nacked.rounds > u8::from(withdrawn.is_some()));
        self.nack_expired += u64::from(was_asked);
        *slot = Slot::Lost {
            had_shards: retiring.is_some(),
        };
        if let Some(retiring) = retiring {
            // Counted at once, so the FEC ratio reacts to the loss now; late shards add to the counts (§7.2).
            self.shards_received += retiring.received as u64;
            self.shards_expected += retiring.counted_expected() as u64;
            self.retiring.push_back(retiring);
        }
    }

    /// A shard of a resolved frame whose entry still retires: credited once (§7.5). A lost frame's counts were
    /// taken at the loss, so its late shard adds to them directly.
    fn late_shard(&mut self, id: u32, index: usize) {
        let Some(entry) = self.retiring.iter_mut().find(|entry| entry.id == id) else {
            return;
        };
        if index >= entry.expected as usize || test_and_set(&mut entry.seen, index) {
            return;
        }
        let expected_before = entry.counted_expected();
        entry.received += 1;
        entry.highest_index = entry.highest_index.max(index);
        if entry.lost {
            self.shards_received += 1;
            self.shards_expected += (entry.counted_expected() - expected_before) as u64;
        }
    }

    /// PONG or HOST_ACK: the host's last_sent_frame_id (§7.6 rule 4).
    pub fn on_host_sent(&mut self, now: i64, last_sent: u32) -> Result<(), JumpTooLarge> {
        if last_sent == 0 || self.host_sent.is_some_and(|(id, _)| id >= last_sent) {
            return Ok(());
        }
        self.host_sent = Some((last_sent, now));
        if last_sent >= self.next_expected {
            self.open_ids_below(last_sent.saturating_add(1))?;
        }
        Ok(())
    }

    /// The deadline at which a rule may declare an unresolved frame lost, or a frame retires.
    pub fn next_deadline(&self) -> Option<i64> {
        let silence = self.silence();
        let grace = self.reorder_grace();
        let host_rule = self.host_sent.map(|(id, at)| (id, at + grace));
        let mut next: Option<i64> = self.retiring.iter().map(|entry| entry.retire_at).min();
        let mut consider = |at: i64| next = Some(next.map_or(at, |current| current.min(at)));
        for (id, slot) in &self.slots {
            // A frame a NACK asked for waits for the answer, within the memory bound's age.
            if let Some(nacked) = self.nacked.get(id) {
                consider(nacked.deadline);
                if let Slot::Tracking(asm) = slot {
                    consider(asm.first_arrival + REASSEMBLY_AGE);
                }
                continue;
            }
            if let Some((_, at)) = host_rule.filter(|(sent, _)| id <= sent) {
                if matches!(slot, Slot::Tracking(_) | Slot::Unseen { .. }) {
                    consider(at);
                }
            }
            match slot {
                Slot::Tracking(asm) => {
                    if let Some(at) = asm.newer_at {
                        consider(at + grace);
                    }
                    if !asm.probed {
                        consider(asm.last_arrival + silence);
                    }
                    consider(asm.last_arrival + TAIL_PROBE_BACKSTOP);
                    consider(asm.first_arrival + REASSEMBLY_AGE);
                }
                Slot::Reconstructing { first_arrival, .. } => {
                    consider(first_arrival + REASSEMBLY_AGE);
                }
                Slot::Unseen { newer_at: Some(at) } => consider(at + grace),
                _ => {}
            }
        }
        next
    }

    /// Applies loss rules 1, 4 and 5, the tail-loss probe of rule 3 with its backstop, and retirement at `now`,
    /// then delivers what became deliverable. Rules 1 and 4 ask for a frame again where it may be (§7.6); a frame
    /// asked for waits for the answer until its deadline, and is then asked for again or lost.
    pub fn on_timer(&mut self, now: i64, output: &mut Output) {
        let silence = self.silence();
        let grace = self.reorder_grace();
        let host_sent = self
            .host_sent
            .filter(|(_, at)| now - at >= grace)
            .map(|(id, _)| id);
        let mut verdicts = Vec::new();
        for (id, slot) in self.slots.iter_mut() {
            let by_host = host_sent.is_some_and(|sent| *id <= sent);
            let nacked = self.nacked.get(id);
            let is_answer_due = nacked.is_some_and(|nacked| now >= nacked.deadline);
            let verdict = match slot {
                Slot::Tracking(asm) if now - asm.first_arrival >= REASSEMBLY_AGE => {
                    Some(Verdict::Lose)
                }
                Slot::Tracking(_) | Slot::Unseen { .. } if nacked.is_some() => {
                    is_answer_due.then_some(Verdict::Nack)
                }
                Slot::Tracking(asm) => {
                    let quiet = now - asm.last_arrival;
                    if quiet >= silence && !asm.probed {
                        asm.probed = true;
                        output.probe_ping = true;
                    }
                    // Shards that stopped with no answer to the probe: the path, not the frame, is in doubt.
                    if quiet >= TAIL_PROBE_BACKSTOP {
                        Some(Verdict::Lose)
                    } else {
                        let is_newer = asm.newer_at.is_some_and(|at| now - at >= grace);
                        (by_host || is_newer).then_some(Verdict::Nack)
                    }
                }
                Slot::Unseen { newer_at } => {
                    let is_newer = newer_at.is_some_and(|at| now - at >= grace);
                    (by_host || is_newer).then_some(Verdict::Nack)
                }
                _ => None,
            };
            verdicts.extend(verdict.map(|verdict| (*id, verdict)));
        }
        for (id, verdict) in verdicts {
            match verdict {
                Verdict::Lose => self.lose(id, now, output),
                Verdict::Nack => self.nack_or_lose(id, now, output),
            }
        }
        self.advance(now, output);
        self.retire(now);
        self.sync_pool_budget();
    }

    /// Entries are pushed in resolution order, not retirement order, so every due entry is taken.
    fn retire(&mut self, now: i64) {
        let (mut received, mut expected) = (0u64, 0u64);
        self.retiring.retain(|entry| {
            let due = entry.retire_at <= now;
            if due && !entry.lost {
                received += entry.received as u64;
                expected += entry.expected as u64;
            }
            !due
        });
        self.shards_received += received;
        self.shards_expected += expected;
    }

    /// (slots, retiring entries, bytes held): the bookkeeping beyond tracked frames, and actual allocated
    /// heap bytes across active frames and idle pooled slabs, for the fuzz bounds.
    #[cfg(any(test, feature = "sim"))]
    pub(crate) fn bookkeeping(&self) -> (usize, usize, usize) {
        let (_, active) = self.tracked();
        let pooled = self
            .pool
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retained_bytes;
        (self.slots.len(), self.retiring.len(), active + pooled)
    }

    #[cfg(test)]
    pub fn digest(&self) -> (u32, usize, u32, u64, usize) {
        (
            self.next_expected,
            self.slots.len(),
            self.highest_seen,
            self.frames_complete,
            self.retiring.len(),
        )
    }

    /// Delivers in frame_id order; a complete key frame ends a wait for one and may skip unresolved ids (§7.5).
    fn advance(&mut self, now: i64, output: &mut Output) {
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
                Slot::Complete {
                    frame,
                    seen,
                    received,
                    expected,
                    newer_at,
                } => {
                    self.resolve_complete(now, *frame, seen, received, expected, newer_at, output);
                    self.last_lost_unseen = None;
                }
                Slot::Lost { had_shards } => {
                    let extends = !had_shards && self.last_lost_unseen == Some(id.wrapping_sub(1));
                    output.losses.push(Loss {
                        id,
                        had_shards,
                        new_event: !extends,
                    });
                    self.last_lost_unseen = if had_shards { None } else { Some(id) };
                    self.waiting_for_key = true;
                }
                Slot::Discarded => self.last_lost_unseen = None,
                unresolved => {
                    self.slots.insert(id, unresolved);
                    if !self.skip_to_key(now, output) {
                        break;
                    }
                    continue;
                }
            }
            self.next_expected = id + 1;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_complete(
        &mut self,
        now: i64,
        frame: CompleteFrame,
        seen: Vec<u64>,
        received: u32,
        expected: u32,
        newer_at: Option<i64>,
        output: &mut Output,
    ) {
        let retire_at = newer_at
            .map_or(frame.complete_us + RETIRE_AFTER_COMPLETE, |at| {
                (at + RETIRE_AFTER_NEWER).min(frame.complete_us + RETIRE_AFTER_COMPLETE)
            })
            .max(now);
        self.retiring.push_back(Retiring {
            id: frame.id,
            seen,
            received,
            expected,
            retire_at,
            lost: false,
            highest_index: 0,
        });
        if (self.waiting_for_key || self.waiting_for_idr)
            && !self.frame_satisfies_wait(frame.key, frame.recovery)
        {
            output.dropped_waiting += 1;
            return;
        }
        if self.waiting_for_key {
            self.waiting_for_key = false;
            self.waiting_for_idr = false;
            output.key_arrived = true;
        } else if frame.key {
            self.waiting_for_idr = false;
        }
        self.last_delivered_id = self.last_delivered_id.max(frame.id);
        output.delivered.push(frame);
    }

    /// While waiting for a key frame, a complete key (or accepted recovery) frame above unresolved
    /// ids resets the expected id.
    fn skip_to_key(&mut self, now: i64, output: &mut Output) -> bool {
        if !self.waiting_for_key {
            return false;
        }
        let key_id = self.slots.iter().find_map(|(id, slot)| match slot {
            Slot::Complete { frame, .. }
                if self.frame_satisfies_wait(frame.key, frame.recovery) =>
            {
                Some(*id)
            }
            _ => None,
        });
        let Some(key_id) = key_id else { return false };
        let skipped: Vec<u32> = self.slots.range(..key_id).map(|(id, _)| *id).collect();
        for id in skipped {
            match self.slots.remove(&id) {
                Some(Slot::Complete {
                    frame,
                    seen,
                    received,
                    expected,
                    newer_at,
                }) => {
                    self.resolve_complete(now, *frame, seen, received, expected, newer_at, output);
                }
                Some(tracking @ Slot::Tracking(_)) => {
                    self.slots.insert(id, tracking);
                    self.lose(id, now, output);
                    self.slots.remove(&id);
                    output.dropped_waiting += 1;
                }
                Some(Slot::Reconstructing { .. }) => {
                    output.dropped_waiting += 1;
                }
                _ => {}
            }
        }
        self.next_expected = key_id;
        self.last_lost_unseen = None;
        self.nacked.retain(|id, _| *id >= key_id);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::VideoCodec;
    use crate::wire::{Nack, FLAG_PARITY};

    const SHARD: usize = 1152;
    fn simple(id: u32, index: u16, k: u16, m: u16) -> ShardHeader {
        ShardHeader {
            frame_id: id,
            flags: if index >= k {
                FLAG_KEY | FLAG_PARITY
            } else {
                FLAG_KEY
            },
            discarded_before: 0,
            index,
            k,
            m,
            frame_bytes: (k as u32 - 1) * SHARD as u32 + 100,
            send_us: 0,
        }
    }

    fn valid_shard(header: &ShardHeader) -> Vec<u8> {
        let mut data = vec![0u8; SHARD];
        if header.index == 0 {
            let prefix = FramePrefix {
                capture_us: 1,
                encoded_us: 2,
                codec: VideoCodec::H264,
                key: header.is_key(),
                layout_gen: 0,
            };
            data[..PREFIX_LEN].copy_from_slice(&prefix.encode());
        }
        data
    }

    /// §5.10: a frame is decoded only by the codec the answer named; a frame whose prefix names another is lost
    /// (and the wait for a key frame recovers), never handed to a decoder that cannot read it.
    #[test]
    fn a_frame_of_another_codec_than_the_answer_named_is_lost() {
        let header = simple(1, 0, 1, 1);
        let session_of = |codec| {
            let mut reassembly = Reassembly::new(SHARD, codec);
            let mut output = Output::default();
            reassembly
                .on_shard(0, header, &valid_shard(&header), &mut output)
                .unwrap();
            output
        };
        let same = session_of(VideoCodec::H264);
        assert_eq!(same.delivered.len(), 1);
        assert_eq!(same.delivered[0].prefix.codec, VideoCodec::H264);
        let other = session_of(VideoCodec::Hevc);
        assert!(other.delivered.is_empty());
        assert_eq!(other.losses.len(), 1, "{:?}", other.losses);
    }

    /// A shard that disagrees with a frame that completed and waits behind an older one (a larger k, so an
    /// index past its shard count) is ignored, not indexed out of bounds.
    #[test]
    fn a_disagreeing_shard_of_a_waiting_complete_frame_is_ignored() {
        let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
        let mut output = Output::default();
        let older = simple(1, 1, 2, 2);
        reassembly
            .on_shard(0, older, &valid_shard(&older), &mut output)
            .unwrap();
        let complete = simple(2, 0, 1, 2);
        reassembly
            .on_shard(1, complete, &valid_shard(&complete), &mut output)
            .unwrap();
        assert!(output.delivered.is_empty(), "frame 2 waits for frame 1");
        let disagreeing = simple(2, 100, 90, 20);
        reassembly
            .on_shard(2, disagreeing, &[0u8; SHARD], &mut output)
            .unwrap();
        assert!(matches!(
            reassembly.slots.get(&2),
            Some(Slot::Complete { received: 1, .. })
        ));
    }

    fn shard_of(id: u32, index: u16) -> ShardHeader {
        let (k, m) = (4u16, 2u16);
        ShardHeader {
            frame_id: id,
            flags: if index >= k { FLAG_PARITY } else { 0 },
            discarded_before: 0,
            index,
            k,
            m,
            frame_bytes: 3 * SHARD as u32 + 100,
            send_us: 0,
        }
    }

    /// §7.6 rule 2: a shard below the highest index of a frame the speculative rule already declared lost is
    /// reordering, and holds the rule off for the next frames, as it would for a frame still being assembled.
    #[test]
    fn a_late_shard_of_a_speculatively_lost_frame_holds_the_speculative_rule_off() {
        let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
        let mut output = Output::default();
        let data = [0u8; SHARD];
        let t = 10 * REORDER_HOLD_OFF;
        reassembly
            .on_shard(t, shard_of(1, 0), &data, &mut output)
            .unwrap();
        reassembly
            .on_shard(t + 10, shard_of(1, 4), &data, &mut output)
            .unwrap();
        assert!(
            matches!(reassembly.slots.get(&1), Some(Slot::Lost { .. }) | None),
            "frame 1 cannot complete"
        );
        // Frame 1's shard 1 was only reordered.
        reassembly
            .on_shard(t + 3_000, shard_of(1, 1), &data, &mut output)
            .unwrap();
        reassembly
            .on_shard(t + 16_000, shard_of(2, 0), &data, &mut output)
            .unwrap();
        reassembly
            .on_shard(t + 16_010, shard_of(2, 4), &data, &mut output)
            .unwrap();
        assert!(
            matches!(reassembly.slots.get(&2), Some(Slot::Tracking(_))),
            "frame 2 waits for its reordered shards"
        );
    }

    /// Feeds frame 1 (k = 10, m = 2) data shards sent 100 µs apart and arriving after `arrival_gaps`; returns its
    /// completion.
    fn complete_with_gaps(arrival_gaps: [i64; 9]) -> Completion {
        let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
        let mut output = Output::default();
        let mut now = 1_000_000;
        for index in 0..10u16 {
            if index > 0 {
                now += arrival_gaps[index as usize - 1];
            }
            let mut header = simple(1, index, 10, 2);
            header.send_us = 5_000 + index as u32 * 100;
            reassembly
                .on_shard(now, header, &valid_shard(&header), &mut output)
                .unwrap();
        }
        assert_eq!(output.completions.len(), 1);
        output.completions[0]
    }

    /// §5.11: an arrival gap that exceeds its send gap by more than STALL_EXCESS_MIN (a link holding datagrams) is
    /// trimmed from the receive spread; smaller excesses (jitter) are kept.
    #[test]
    fn a_link_stall_is_trimmed_from_the_receive_spread() {
        let steady = complete_with_gaps([100; 9]);
        assert_eq!((steady.recv_spread_us, steady.send_spread_us), (900, 900));
        let mut held = [100; 9];
        held[4] = 90_100;
        let stalled = complete_with_gaps(held);
        assert_eq!(stalled.recv_spread_us, 900, "the 90 ms hold is trimmed");
        assert_eq!(stalled.send_spread_us, 900);
        let mut jittered = [100; 9];
        jittered[2] = 2_900;
        jittered[6] = 3_100;
        let jitter = complete_with_gaps(jittered);
        assert_eq!(
            jitter.recv_spread_us,
            900 + 2_800 + 3_000,
            "excesses of 3 ms or less are kept"
        );
        let mut two = [100; 9];
        two[1] = 20_100;
        two[7] = 40_100;
        assert_eq!(complete_with_gaps(two).recv_spread_us, 900);
    }

    /// §5.11: a frame whose spread is a few long gaps, as jitter without a bottleneck gives it (`jitter30`: each
    /// shard that comes later than all before it opens a gap, and the rest arrive together), is jitter and not the
    /// link's rate: its gaps are taken out though none outlasts the rest of the frame's arrival.
    #[test]
    fn jitter_that_makes_up_a_frames_spread_is_trimmed() {
        let mut jumps = [100; 9];
        jumps[1] = 10_100;
        jumps[3] = 9_100;
        jumps[5] = 8_100;
        assert_eq!(complete_with_gaps(jumps).recv_spread_us, 900);
    }

    /// Frame 1 of 40 data shards sent 40 µs apart through a bottleneck that passes one shard every 1.4 ms (8 Mbps
    /// at 1400 bytes), then up to 10 ms of jitter that keeps their order, as the `relay` profile's link adds it: a
    /// shard held back holds back the ones queued behind it, which then arrive together. With `hold`, the link also
    /// holds every shard due from shard 20 on by that long. Returns the completion and the arrival times.
    fn complete_through_a_bottleneck(hold: i64) -> (Completion, Vec<i64>) {
        const JITTER: [i64; 40] = [
            3_100, 9_200, 400, 7_600, 1_800, 8_800, 2_500, 6_100, 300, 9_700, 5_200, 800, 7_000,
            4_400, 9_900, 1_200, 6_600, 3_300, 8_100, 500, 9_400, 2_900, 7_300, 1_500, 8_600,
            4_000, 600, 9_100, 3_700, 7_800, 2_200, 9_500, 1_000, 6_900, 4_800, 8_300, 200, 9_800,
            5_600, 2_700,
        ];
        let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
        let mut output = Output::default();
        let start = 1_000_000;
        let mut arrivals: Vec<i64> = Vec::new();
        for (index, jitter) in JITTER.iter().enumerate() {
            let held = if index >= 20 { hold } else { 0 };
            let due = start + index as i64 * 1_400 + jitter + held;
            let arrival = arrivals.last().map_or(due, |last| due.max(*last));
            arrivals.push(arrival);
            let mut header = simple(1, index as u16, 40, 0);
            header.send_us = 5_000 + index as u32 * 40;
            reassembly
                .on_shard(arrival, header, &valid_shard(&header), &mut output)
                .unwrap();
        }
        assert_eq!(output.completions.len(), 1);
        (output.completions[0], arrivals)
    }

    /// §5.11: at a bottleneck, the time a jittered shard was held back is made up by the shards behind it, so it
    /// is no stall: the receive spread is the frame's own, and gives the link's rate, not several times that.
    /// A hold that outlasts the rest of the frame's arrival is still taken out there.
    #[test]
    fn jitter_at_a_bottleneck_stays_in_the_receive_spread() {
        let (jittered, arrivals) = complete_through_a_bottleneck(0);
        let spread = arrivals[39] - arrivals[0];
        assert_eq!(jittered.recv_spread_us as i64, spread);
        assert_eq!(jittered.send_spread_us, 39 * 40);
        let (held, arrivals) = complete_through_a_bottleneck(90_000);
        let hold = arrivals[20] - arrivals[19] - 40;
        assert!(hold > 80_000, "{hold}");
        assert_eq!(
            held.recv_spread_us as i64,
            arrivals[39] - arrivals[0] - hold,
            "the hold is trimmed"
        );
    }

    /// Frame 1 of k = 10, m = 2, with data shards `indices` arriving 100 µs apart from `start`; returns the time of
    /// the last one.
    fn partial(reassembly: &mut Reassembly, start: i64, indices: std::ops::Range<u16>) -> i64 {
        let mut output = Output::default();
        let mut now = start;
        for index in indices {
            let header = simple(1, index, 10, 2);
            reassembly
                .on_shard(now, header, &valid_shard(&header), &mut output)
                .unwrap();
            now += 100;
        }
        assert!(output.losses.is_empty() && output.delivered.is_empty());
        now - 100
    }

    fn timer(reassembly: &mut Reassembly, now: i64) -> Output {
        let mut output = Output::default();
        reassembly.on_timer(now, &mut output);
        output
    }

    fn is_tracking(reassembly: &Reassembly, id: u32) -> bool {
        matches!(reassembly.slots.get(&id), Some(Slot::Tracking(_)))
    }

    /// §7.6 rule 3: silence asks for one tail-loss PING per silence and never declares the frame lost by itself.
    #[test]
    fn silence_asks_for_one_probe_and_never_loses_the_frame() {
        let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
        let last = partial(&mut reassembly, 1_000_000, 0..4);
        let silence = reassembly.silence();
        assert_eq!(silence, SILENCE_MIN);
        assert!(!timer(&mut reassembly, last + silence - 1).probe_ping);
        assert_eq!(reassembly.next_deadline(), Some(last + silence));
        assert!(timer(&mut reassembly, last + silence).probe_ping);
        assert_eq!(
            reassembly.next_deadline(),
            Some(last + TAIL_PROBE_BACKSTOP),
            "once probed, only the backstop remains"
        );
        for at in [last + 2 * silence, last + TAIL_PROBE_BACKSTOP - 1] {
            let output = timer(&mut reassembly, at);
            assert!(!output.probe_ping, "one probe per silence");
            assert!(output.losses.is_empty());
            assert!(is_tracking(&reassembly, 1));
        }
    }

    /// §7.6 rule 4 after a probe: the PONG naming the frame declares it lost REORDER_GRACE after its arrival.
    #[test]
    fn a_probed_frame_is_lost_at_the_pong_plus_grace() {
        let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
        let last = partial(&mut reassembly, 1_000_000, 0..4);
        assert!(timer(&mut reassembly, last + SILENCE_MIN).probe_ping);
        let pong = last + SILENCE_MIN + 3_000;
        reassembly.on_host_sent(pong, 1).unwrap();
        assert!(timer(&mut reassembly, pong + REORDER_GRACE - 1)
            .losses
            .is_empty());
        let output = timer(&mut reassembly, pong + REORDER_GRACE);
        assert_eq!(output.losses.len(), 1);
        assert_eq!(output.losses[0].id, 1);
    }

    /// §7.6: without a PONG the backstop declares the frame lost TAIL_PROBE_BACKSTOP after its last shard, before
    /// KEY_WAIT_TIMEOUT.
    #[test]
    fn without_a_pong_the_backstop_loses_the_frame() {
        let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
        let last = partial(&mut reassembly, 1_000_000, 0..4);
        assert!(timer(&mut reassembly, last + SILENCE_MIN).probe_ping);
        assert!(timer(&mut reassembly, last + TAIL_PROBE_BACKSTOP - 1)
            .losses
            .is_empty());
        assert_eq!(
            timer(&mut reassembly, last + TAIL_PROBE_BACKSTOP)
                .losses
                .len(),
            1
        );
    }

    /// A late shard clears the probe mark: the frame completes, and a later silence would probe again.
    #[test]
    fn a_late_shard_clears_the_probe_and_completes_the_frame() {
        let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
        let last = partial(&mut reassembly, 1_000_000, 0..4);
        assert!(timer(&mut reassembly, last + SILENCE_MIN).probe_ping);
        let resumed = last + 90_000;
        let next = partial(&mut reassembly, resumed, 4..6);
        assert_eq!(reassembly.next_deadline(), Some(next + SILENCE_MIN));
        assert!(
            timer(&mut reassembly, next + SILENCE_MIN).probe_ping,
            "probed again"
        );
        let mut output = Output::default();
        for index in 6..10 {
            let header = simple(1, index, 10, 2);
            reassembly
                .on_shard(next + 30_000, header, &valid_shard(&header), &mut output)
                .unwrap();
        }
        assert_eq!(output.delivered.len(), 1);
        assert!(output.losses.is_empty());
    }

    /// §7.2, §7.5: a lost frame's late shards are credited for LOST_RETIRE_AFTER, and it counts as expected only the
    /// shards up to its highest index seen.
    #[test]
    fn late_shards_of_a_frame_lost_at_the_backstop_are_counted() {
        let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
        let last = partial(&mut reassembly, 1_000_000, 0..5);
        let lost_at = last + TAIL_PROBE_BACKSTOP;
        timer(&mut reassembly, last + SILENCE_MIN);
        assert_eq!(timer(&mut reassembly, lost_at).losses.len(), 1);
        assert_eq!(
            (reassembly.shards_received, reassembly.shards_expected),
            (5, 5),
            "counted at the loss"
        );
        let mut output = Output::default();
        for (step, index) in (5..8u16).enumerate() {
            let header = simple(1, index, 10, 2);
            reassembly
                .on_shard(
                    lost_at + 10_000 + step as i64,
                    header,
                    &[0u8; SHARD],
                    &mut output,
                )
                .unwrap();
        }
        timer(&mut reassembly, lost_at + LOST_RETIRE_AFTER);
        assert_eq!(reassembly.shards_received, 8);
        assert_eq!(
            reassembly.shards_expected, 8,
            "indices 0-7; the unsent tail is not expected"
        );
        let header = simple(1, 8, 10, 2);
        reassembly
            .on_shard(
                lost_at + LOST_RETIRE_AFTER + 1,
                header,
                &[0u8; SHARD],
                &mut output,
            )
            .unwrap();
        timer(&mut reassembly, lost_at + 2 * LOST_RETIRE_AFTER);
        assert_eq!(
            reassembly.shards_received, 8,
            "shards of a retired frame are ignored"
        );
    }

    /// §7.5: parity held behind a link blackout of up to 95 ms after its frame completed still counts as received.
    #[test]
    fn parity_held_by_a_blackout_counts_as_received() {
        let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
        let completed = partial_complete(&mut reassembly);
        timer(&mut reassembly, completed + 60_000);
        let mut output = Output::default();
        for index in 10..12u16 {
            let header = simple(1, index, 10, 2);
            reassembly
                .on_shard(completed + 95_000, header, &[0u8; SHARD], &mut output)
                .unwrap();
        }
        timer(&mut reassembly, completed + RETIRE_AFTER_COMPLETE);
        assert_eq!(
            (reassembly.shards_received, reassembly.shards_expected),
            (12, 12)
        );
    }

    /// §7.5: a frame delivered before any newer shard arrived still retires RETIRE_AFTER_NEWER after the next
    /// frame's first shard, so its counts reach FEEDBACK promptly.
    #[test]
    fn a_delivered_frame_retires_soon_after_a_newer_frame_starts() {
        let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
        let completed = partial_complete(&mut reassembly);
        let newer = completed + 16_000;
        let header = simple(2, 0, 10, 2);
        reassembly
            .on_shard(newer, header, &valid_shard(&header), &mut Output::default())
            .unwrap();
        assert_eq!(reassembly.next_deadline(), Some(newer + RETIRE_AFTER_NEWER));
        timer(&mut reassembly, newer + RETIRE_AFTER_NEWER);
        assert_eq!(
            (reassembly.shards_received, reassembly.shards_expected),
            (10, 12)
        );
    }

    /// Frame 1's ten data shards; returns when it completed.
    fn partial_complete(reassembly: &mut Reassembly) -> i64 {
        let mut output = Output::default();
        for index in 0..10u16 {
            let header = simple(1, index, 10, 2);
            reassembly
                .on_shard(
                    1_000_000 + index as i64,
                    header,
                    &valid_shard(&header),
                    &mut output,
                )
                .unwrap();
        }
        assert_eq!(output.delivered.len(), 1);
        1_000_009
    }

    /// §7.2: the tail the host abandoned after an honored RECOVER, or never sent, is not counted as network loss.
    #[test]
    fn an_abandoned_tail_is_not_expected() {
        let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
        let last = partial(&mut reassembly, 1_000_000, 0..3);
        reassembly.on_host_sent(last + 1_000, 1).unwrap();
        let lost_at = last + 1_000 + REORDER_GRACE;
        assert_eq!(timer(&mut reassembly, lost_at).losses.len(), 1);
        timer(&mut reassembly, lost_at + LOST_RETIRE_AFTER);
        assert_eq!(
            (reassembly.shards_received, reassembly.shards_expected),
            (3, 3)
        );
    }

    /// Feeds frame 1 (k = 20, m = 2) data shards `indices`, sent 100 µs apart from 5 ms and arriving after
    /// `gap(index)` each; returns the output and the time of the last arrival.
    fn arrive(
        reassembly: &mut Reassembly,
        indices: impl IntoIterator<Item = u16>,
        gap: impl Fn(u16) -> i64,
    ) -> (Output, i64) {
        let mut output = Output::default();
        let mut now = 1_000_000;
        for (count, index) in indices.into_iter().enumerate() {
            if count > 0 {
                now += gap(index);
            }
            let mut header = simple(1, index, 20, 2);
            header.send_us = 5_000 + u32::from(index) * 100;
            reassembly
                .on_shard(now, header, &valid_shard(&header), &mut output)
                .unwrap();
        }
        (output, now)
    }

    /// §5.11: a frame lost in transit still measures the link. The shards that arrived give its spread sample as a
    /// completed frame's would, from the first arrival to the last with a link stall trimmed, whichever rule lost
    /// it: here the backstop after 12 of 20 data shards, one gap of them a 90 ms hold.
    #[test]
    fn a_frame_lost_in_transit_gives_the_spread_of_what_arrived() {
        let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
        let (output, last) = arrive(&mut reassembly, 0..12, |index| {
            if index == 6 {
                91_000
            } else {
                1_000
            }
        });
        assert!(output.spreads.is_empty() && output.losses.is_empty());
        let output = timer(&mut reassembly, last + TAIL_PROBE_BACKSTOP);
        assert_eq!(output.losses.len(), 1, "lost at the backstop");
        assert_eq!(
            output.spreads,
            vec![Spread {
                id: 1,
                shards: 12,
                recv_spread_us: 10_100,
                send_spread_us: 1_100,
            }]
        );
        assert!(
            output.completions.is_empty(),
            "no completion: no delay sample"
        );
    }

    /// §7.6 rule 2 loses a frame while its shards still arrive: the sample is what had arrived at the loss. A
    /// bottleneck that dropped the middle of the frame shows as a receive spread far wider than the send spread.
    #[test]
    fn a_speculatively_lost_frame_gives_the_spread_up_to_its_loss() {
        let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
        let (output, _) = arrive(&mut reassembly, (0..10).chain([21]), |_| 1_200);
        assert_eq!(output.losses.len(), 1, "frame 1 can no longer complete");
        assert_eq!(
            output.spreads,
            vec![Spread {
                id: 1,
                shards: 11,
                recv_spread_us: 12_000,
                send_spread_us: 2_100,
            }]
        );
        // A late shard of the lost frame adds no second sample.
        let mut late = simple(1, 12, 20, 2);
        late.send_us = 6_200;
        let mut output = Output::default();
        reassembly
            .on_shard(1_013_200, late, &valid_shard(&late), &mut output)
            .unwrap();
        assert!(output.spreads.is_empty());
    }

    /// A completed frame's sample is its completion, never a second one.
    #[test]
    fn a_completed_frame_gives_no_lost_frame_sample() {
        let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
        let (output, last) = arrive(&mut reassembly, 0..20, |_| 1_000);
        assert_eq!(output.completions.len(), 1);
        assert!(output.spreads.is_empty());
        assert!(timer(&mut reassembly, last + SECOND).spreads.is_empty());
    }

    /// §7.5, §7.6: a frame whose shards keep arriving is not given up for its age. Here a key frame of 553 kB at
    /// about 6.6 Mbps, whose last data shard comes 670 ms after its first, as the busy screen's key frames did on
    /// hardware behind a 7 Mbps pace (docs/latency.md, the issue #169 rerun).
    #[test]
    fn a_frame_whose_shards_keep_arriving_outlives_500_ms_and_completes() {
        let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
        let mut output = Output::default();
        let (k, gap) = (480u16, 1_400);
        for index in 0..k {
            let now = 1_000_000 + i64::from(index) * gap;
            let header = simple(1, index, k, 2);
            reassembly
                .on_shard(now, header, &valid_shard(&header), &mut output)
                .unwrap();
            reassembly.on_timer(now, &mut output);
        }
        assert!(output.losses.is_empty(), "{:?}", output.losses);
        assert_eq!(output.delivered.len(), 1);
    }

    /// §7.5: the memory bound holds against a frame that never completes. Its shards trickle in, one every 150 ms,
    /// so the backstop never loses it, and it is lost REASSEMBLY_AGE after its first shard.
    #[test]
    fn a_trickling_frame_is_lost_at_the_reassembly_age() {
        let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
        let start = 1_000_000;
        let (mut now, mut index) = (start, 0u16);
        while now < start + REASSEMBLY_AGE {
            let header = simple(1, index, 400, 2);
            reassembly
                .on_shard(now, header, &valid_shard(&header), &mut Output::default())
                .unwrap();
            assert!(timer(&mut reassembly, now).losses.is_empty(), "at {now}");
            (now, index) = (now + 150 * MS, index + 1);
        }
        assert!(timer(&mut reassembly, start + REASSEMBLY_AGE - 1)
            .losses
            .is_empty());
        assert_eq!(
            timer(&mut reassembly, start + REASSEMBLY_AGE).losses.len(),
            1
        );
    }

    /// Frame 1 (k = 10, m = 2) with data shards 0-5, then frame 2's first shard 1 ms later, on a path whose
    /// round trip is 1 ms; returns when frame 2's shard arrived.
    fn missing_the_tail_of_frame_1(reassembly: &mut Reassembly) -> i64 {
        reassembly.set_round_trip(Some(MS));
        let last = partial(reassembly, 1_000_000, 0..6);
        let newer = simple(2, 0, 10, 2);
        let mut output = Output::default();
        reassembly
            .on_shard(last + MS, newer, &valid_shard(&newer), &mut output)
            .unwrap();
        assert!(output.nacks.is_empty() && output.losses.is_empty());
        last + MS
    }

    fn retransmit(reassembly: &mut Reassembly, now: i64, header: ShardHeader) -> Output {
        let mut output = Output::default();
        reassembly.on_retx_shard(now, header, &valid_shard(&header), &mut output);
        output
    }

    /// §7.6: a frame the rules find missing shards is asked for again instead of lost, from the lowest missing
    /// index, for what it lacks and a margin; it completes from the retransmission and is delivered in order,
    /// with no loss, while what it measures comes from its first transmission only (§7.2, §5.11).
    #[test]
    fn a_frame_missing_shards_is_nacked_and_completes_from_the_retransmission() {
        let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
        let newer_at = missing_the_tail_of_frame_1(&mut reassembly);
        assert!(timer(&mut reassembly, newer_at + REORDER_GRACE - 1)
            .nacks
            .is_empty());
        let output = timer(&mut reassembly, newer_at + REORDER_GRACE);
        assert!(output.losses.is_empty(), "{:?}", output.losses);
        assert_eq!(
            output.nacks,
            vec![Nack {
                frame_id: 1,
                runs: vec![(6, 5)],
            }],
            "4 missing and a margin of 1"
        );
        assert!(is_tracking(&reassembly, 1));
        let unknown = simple(5, 0, 10, 2);
        let ignored = retransmit(&mut reassembly, newer_at + 3 * MS, unknown);
        assert!(ignored.delivered.is_empty() && ignored.losses.is_empty());
        assert_eq!(reassembly.digest().1, 2, "nothing opened for frame 5");
        let mut output = Output::default();
        for index in 6..10 {
            let mut header = simple(1, index, 10, 2);
            header.send_us = 900_000;
            let more = retransmit(&mut reassembly, newer_at + 3 * MS, header);
            output.delivered.extend(more.delivered);
            output.completions.extend(more.completions);
            output.losses.extend(more.losses);
        }
        assert!(output.losses.is_empty());
        assert_eq!(
            output.delivered.iter().map(|f| f.id).collect::<Vec<_>>(),
            vec![1]
        );
        assert_eq!(output.completions.len(), 1);
        assert_eq!(
            output.completions[0].shards, 6,
            "the sample is the first transmission's"
        );
        assert_eq!((reassembly.nack_recovered, reassembly.nack_expired), (1, 0));
        // Frame 1 retires within RETIRE_AFTER_COMPLETE, before frame 2's one shard goes silent for the backstop.
        timer(&mut reassembly, newer_at + 150 * MS);
        assert_eq!(
            (reassembly.shards_received, reassembly.shards_expected),
            (6, 12),
            "the shards lost in transit still count as lost"
        );
    }

    /// §7.6: a NACK that brings nothing is repeated once at its deadline, then the frame is lost as before.
    #[test]
    fn an_unanswered_nack_is_repeated_once_then_the_frame_is_lost() {
        let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
        let newer_at = missing_the_tail_of_frame_1(&mut reassembly);
        let first = newer_at + REORDER_GRACE;
        assert_eq!(timer(&mut reassembly, first).nacks.len(), 1);
        let deadline = reassembly.next_deadline().expect("the NACK's deadline");
        assert!(deadline > first && deadline <= first + NACK_WAIT_MAX);
        let quiet = timer(&mut reassembly, deadline - 1);
        assert!(quiet.nacks.is_empty() && quiet.losses.is_empty() && !quiet.probe_ping);
        let again = timer(&mut reassembly, deadline);
        assert_eq!(again.nacks.len(), 1, "asked again");
        assert!(again.losses.is_empty());
        let deadline = reassembly.next_deadline().expect("the second deadline");
        let lost = timer(&mut reassembly, deadline);
        assert!(lost.nacks.is_empty());
        assert_eq!(lost.losses.len(), 1);
        assert_eq!(lost.losses[0].id, 1);
        assert_eq!((reassembly.nacks_sent, reassembly.nack_expired), (2, 1));
    }

    /// §7.6: a frame that lacks more shards than could come back within NACK_WAIT_MAX is lost instead of asked
    /// for, and its loss loses at once the older frame a NACK is waiting on: that frame could no longer be
    /// delivered, so waiting for its answer would only hold the RECOVER back.
    #[test]
    fn a_loss_ends_the_wait_for_an_older_nacked_frame() {
        let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
        reassembly.set_round_trip(Some(40 * MS));
        let last = partial(&mut reassembly, 1_000_000, 0..6);
        let mut output = Output::default();
        let large = simple(2, 0, 4000, 96);
        reassembly
            .on_shard(last + MS, large, &valid_shard(&large), &mut output)
            .unwrap();
        let asked = timer(&mut reassembly, last + MS + REORDER_GRACE);
        assert_eq!(
            asked
                .nacks
                .iter()
                .map(|nack| nack.frame_id)
                .collect::<Vec<_>>(),
            vec![1]
        );
        assert!(asked.losses.is_empty());
        let newer = simple(3, 0, 10, 2);
        let newer_at = last + 4 * MS;
        reassembly
            .on_shard(newer_at, newer, &valid_shard(&newer), &mut output)
            .unwrap();
        let lost = timer(&mut reassembly, newer_at + REORDER_GRACE);
        assert!(lost.nacks.is_empty(), "{:?}", lost.nacks);
        assert_eq!(
            lost.losses.iter().map(|loss| loss.id).collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(reassembly.nack_expired, 1);
    }

    /// §7.6: an id of which no shard arrived is asked for whole, and its retransmission is delivered before the
    /// frame that revealed the gap.
    #[test]
    fn a_frame_never_seen_is_nacked_whole_and_delivered_in_order() {
        let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
        reassembly.set_round_trip(Some(MS));
        let mut output = Output::default();
        for index in 0..2 {
            let header = simple(2, index, 2, 2);
            reassembly
                .on_shard(1_000_000, header, &valid_shard(&header), &mut output)
                .unwrap();
        }
        assert!(output.delivered.is_empty(), "frame 2 waits for frame 1");
        let output = timer(&mut reassembly, 1_000_000 + REORDER_GRACE);
        assert!(output.losses.is_empty());
        assert_eq!(
            output.nacks,
            vec![Nack {
                frame_id: 1,
                runs: Vec::new(),
            }]
        );
        let mut delivered = Vec::new();
        for index in 0..2 {
            let header = simple(1, index, 2, 2);
            let more = retransmit(&mut reassembly, 1_003_000, header);
            assert!(more.losses.is_empty());
            delivered.extend(more.delivered.iter().map(|frame| frame.id));
        }
        assert_eq!(delivered, vec![1, 2]);
    }

    /// §7.6: one timer pass that finds more frames missing than may be asked for loses them all, and sends no NACK
    /// for a frame it then loses, before or after the loss: the host would only queue copies nobody can use ahead
    /// of the live frames.
    #[test]
    fn a_pass_sends_no_nack_for_a_frame_it_then_loses() {
        let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
        reassembly.set_round_trip(Some(MS));
        let mut output = Output::default();
        reassembly
            .on_shard(1_000_000, shard_of(11, 0), &[0u8; SHARD], &mut output)
            .unwrap();
        let output = timer(&mut reassembly, 1_000_000 + REORDER_GRACE);
        assert!(output.nacks.is_empty(), "{:?}", output.nacks);
        assert_eq!(
            output.losses.iter().map(|loss| loss.id).collect::<Vec<_>>(),
            (1..=10).collect::<Vec<_>>()
        );
        assert_eq!((reassembly.nacks_sent, reassembly.nack_expired), (0, 0));
    }

    /// §7.6: a frame found missing behind a frame already lost is not asked for: the loss costs a key frame, and
    /// its NACK would only hold the RECOVER back.
    #[test]
    fn a_frame_older_than_a_loss_is_not_asked_for() {
        let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
        reassembly.set_round_trip(Some(MS));
        let mut output = Output::default();
        let data = [0u8; SHARD];
        let start = 10 * REORDER_HOLD_OFF;
        for index in 0..2 {
            reassembly
                .on_shard(start, shard_of(1, index), &data, &mut output)
                .unwrap();
        }
        reassembly
            .on_shard(start + 100, shard_of(2, 0), &data, &mut output)
            .unwrap();
        let mut disagreeing = shard_of(2, 1);
        disagreeing.k = 5;
        reassembly
            .on_shard(start + 200, disagreeing, &data, &mut output)
            .unwrap();
        assert!(matches!(reassembly.slots.get(&2), Some(Slot::Lost { .. })));
        let output = timer(&mut reassembly, start + 100 + REORDER_GRACE);
        assert!(output.nacks.is_empty(), "{:?}", output.nacks);
        assert_eq!(
            output.losses.iter().map(|loss| loss.id).collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    /// §7.5: a key frame completed from copies alone marks the frames its discarded_before names as discarded,
    /// as its own shards would have: they are not asked for again, not lost, and it is delivered at once.
    #[test]
    fn a_key_frame_completed_from_copies_discards_the_frames_before_it() {
        let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
        reassembly.set_round_trip(Some(MS));
        let mut output = Output::default();
        let first = simple(1, 0, 1, 1);
        reassembly
            .on_shard(1_000_000, first, &valid_shard(&first), &mut output)
            .unwrap();
        let newer = simple(5, 0, 2, 2);
        reassembly
            .on_shard(1_001_000, newer, &valid_shard(&newer), &mut output)
            .unwrap();
        let asked = timer(&mut reassembly, 1_001_000 + REORDER_GRACE);
        assert_eq!(
            asked
                .nacks
                .iter()
                .map(|nack| nack.frame_id)
                .collect::<Vec<_>>(),
            vec![2, 3, 4]
        );
        let mut delivered = Vec::new();
        for index in 0..2 {
            let mut header = simple(4, index, 2, 2);
            header.discarded_before = 2;
            let more = retransmit(&mut reassembly, 1_004_000, header);
            assert!(more.losses.is_empty(), "{:?}", more.losses);
            delivered.extend(more.delivered.iter().map(|frame| frame.id));
        }
        assert_eq!(delivered, vec![4]);
    }

    /// §6.5, §7.5: the 8 MiB bound holds for shards that came as copies and for frames that grow after they began:
    /// three frames asked for whole and filled by copies to nearly 3.5 MiB each never hold more than the bound.
    #[test]
    fn copies_count_toward_the_memory_bound() {
        let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
        reassembly.set_round_trip(Some(MS));
        let mut output = Output::default();
        reassembly
            .on_shard(1_000_000, shard_of(4, 0), &[0u8; SHARD], &mut output)
            .unwrap();
        let asked = timer(&mut reassembly, 1_000_000 + REORDER_GRACE);
        assert_eq!(asked.nacks.len(), 3);
        let k = 3_000u16;
        let data = [0u8; SHARD];
        for id in 1..=3 {
            for index in 0..k - 1 {
                let header = ShardHeader {
                    frame_id: id,
                    flags: 0,
                    discarded_before: 0,
                    index,
                    k,
                    m: 2,
                    frame_bytes: u32::from(k) * SHARD as u32,
                    send_us: 0,
                };
                reassembly.on_retx_shard(1_003_000, header, &data, &mut output);
                let held = reassembly.bookkeeping().2;
                assert!(held <= REASSEMBLY_BYTES, "{held} bytes held");
            }
        }
    }

    /// §7.6, §5.11: a frame A NACK brought back gives no delay sample from a copy: owd_us is the completing shard's
    /// one-way delay, and a copy was sent long after the frame. An original shard that comes after a copy of its
    /// index still counts as received.
    #[test]
    fn a_frame_completed_by_a_copy_gives_no_delay_sample_and_credits_late_originals() {
        let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
        let newer_at = missing_the_tail_of_frame_1(&mut reassembly);
        assert_eq!(
            timer(&mut reassembly, newer_at + REORDER_GRACE).nacks.len(),
            1
        );
        let copy = |index| {
            let mut header = simple(1, index, 10, 2);
            header.send_us = 900_000;
            header
        };
        retransmit(&mut reassembly, newer_at + 3 * MS, copy(6));
        let late = simple(1, 6, 10, 2);
        let mut output = Output::default();
        reassembly
            .on_shard(newer_at + 4 * MS, late, &valid_shard(&late), &mut output)
            .unwrap();
        for index in 7..10 {
            let more = retransmit(&mut reassembly, newer_at + 5 * MS, copy(index));
            output.completions.extend(more.completions);
        }
        assert_eq!(output.completions.len(), 1);
        assert_eq!(output.completions[0].owd_us, None, "no sample from a copy");
        timer(&mut reassembly, newer_at + 150 * MS);
        assert_eq!(
            (reassembly.shards_received, reassembly.shards_expected),
            (7, 12),
            "the late original of index 6 was received"
        );
    }

    /// §7.6: a frame of which nothing arrived is asked for whole, and its wait counts the shards of the latest
    /// frame that began to arrive at the shard gap, as a frame of that size would take to come back.
    #[test]
    fn a_whole_frame_nack_waits_for_a_frame_of_the_latest_size() {
        let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
        reassembly.set_round_trip(Some(MS));
        let mut output = Output::default();
        let mut now = 1_000_000;
        for index in 0..10 {
            let header = simple(2, index, 40, 4);
            reassembly
                .on_shard(now, header, &valid_shard(&header), &mut output)
                .unwrap();
            now += 500;
        }
        let asked = timer(&mut reassembly, now + REORDER_GRACE);
        assert_eq!(
            asked.nacks,
            vec![Nack {
                frame_id: 1,
                runs: Vec::new(),
            }]
        );
        let wait = reassembly.nacked[&1].deadline - (now + REORDER_GRACE);
        let shards_time = (40.0 * reassembly.gap_ewma) as i64;
        assert!(shards_time > 0);
        assert_eq!(wait, 2 * MS + shards_time + NACK_MARGIN);
    }

    /// Unresolved ids are bounded in total, not per jump: repeated jumps before any timer runs end the attempt
    /// instead of growing the bookkeeping.
    #[test]
    fn repeated_jumps_cannot_open_more_than_the_bound() {
        let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
        let mut output = Output::default();
        let mut id = 1;
        let refused = (0..8).any(|_| {
            id += MAX_OPEN_IDS - 10;
            let header = simple(id, 1, 2, 2);
            reassembly
                .on_shard(0, header, &[0u8; SHARD], &mut output)
                .is_err()
        });
        assert!(refused, "a second jump past the bound is refused");
        assert!(reassembly.slots.len() <= MAX_OPEN_IDS as usize + 1);
    }

    /// Cellular RTT NACK recovery: at 100 ms SRTT + 10 ms rtt_var (previously blacked out >= 74 ms
    /// when `2 * srtt + margin > 150 ms`), `nack_answer_time` uses `srtt + 2 * rtt_var` against
    /// adaptive `nack_wait_max` (up to 400 ms), so 1-RTT NACK still fires and recovers the frame.
    #[test]
    fn cellular_rtt_nack_remains_active_at_100ms_srtt() {
        let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
        reassembly.set_round_trip(Some(100 * MS));
        reassembly.set_rtt_var(Some(10 * MS));
        let mut output = Output::default();
        let now = 1_000_000;
        // Frame 1 has k = 4, m = 1; shard 1 and parity 4 are missing (needs 1 shard via NACK).
        for index in [0u16, 2, 3] {
            let header = simple(1, index, 4, 1);
            reassembly
                .on_shard(
                    now + i64::from(index) * 500,
                    header,
                    &valid_shard(&header),
                    &mut output,
                )
                .unwrap();
        }
        // Frame 2 arrives to trigger reorder grace on frame 1.
        let f2 = simple(2, 0, 2, 1);
        reassembly
            .on_shard(now + 10 * MS, f2, &valid_shard(&f2), &mut output)
            .unwrap();
        let grace = reassembly.reorder_grace();
        assert_eq!(grace, REORDER_GRACE_MAX);
        let asked = timer(&mut reassembly, now + 10 * MS + grace);
        assert_eq!(asked.nacks.len(), 1, "NACK must fire at 100 ms SRTT");
        assert_eq!(asked.nacks[0].frame_id, 1);
        let wait = reassembly.nacked[&1].deadline - (now + 10 * MS + grace);
        assert!(
            (120 * MS..=250 * MS).contains(&wait),
            "wait should reflect srtt + 2*rtt_var + arrival + margin, got {wait} us"
        );
    }

    /// Jitter-adaptive reorder grace: with 6 ms RTT variance, NACK waits `2 ms + 2*6 ms = 14 ms`
    /// so mildly reordered Wi-Fi/cellular shards do not trigger false NACKs, while complete
    /// in-order frames still deliver immediately with 0 ms added latency.
    #[test]
    fn jitter_adaptive_reorder_grace_waits_for_reordered_shards_without_delaying_in_order() {
        let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
        reassembly.set_round_trip(Some(40 * MS));
        reassembly.set_rtt_var(Some(6 * MS));
        let now = 1_000_000;

        // Frame 1 arrives in-order: delivered immediately at 0 ms.
        let mut out = Output::default();
        let f1 = simple(1, 0, 1, 1);
        reassembly
            .on_shard(now, f1, &valid_shard(&f1), &mut out)
            .unwrap();
        assert_eq!(out.delivered.len(), 1);
        assert_eq!(out.delivered[0].id, 1);

        // Frame 2 loses shard 1 temporarily; frame 3 arrives 10 ms later.
        let mut out = Output::default();
        let f2_0 = simple(2, 0, 2, 1);
        reassembly
            .on_shard(now + 16 * MS, f2_0, &valid_shard(&f2_0), &mut out)
            .unwrap();
        let f3 = simple(3, 0, 1, 1);
        let newer_at = now + 26 * MS;
        reassembly
            .on_shard(newer_at, f3, &valid_shard(&f3), &mut out)
            .unwrap();

        // At legacy 2 ms grace (and up to 13 ms), no spurious NACK fires.
        assert!(timer(&mut reassembly, newer_at + REORDER_GRACE)
            .nacks
            .is_empty());
        assert!(timer(&mut reassembly, newer_at + 13 * MS).nacks.is_empty());
        // At adaptive 14 ms grace (`2 ms + 2 * 6 ms`), NACK fires.
        let asked = timer(&mut reassembly, newer_at + 14 * MS);
        assert_eq!(asked.nacks.len(), 1);
        assert_eq!(asked.nacks[0].frame_id, 2);
    }

    /// IDR-free recovery (RPI/LTR): a non-key frame carrying `FLAG_RECOVERY` clears `waiting_for_key`,
    /// sets `output.key_arrived`, and resumes delivery without requiring a full IDR key frame.
    #[test]
    fn recovery_frame_clears_waiting_for_key_without_idr() {
        let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
        reassembly.wait_for_key();
        let mut output = Output::default();
        // Frame 1 is a normal P-frame: dropped while waiting for recovery.
        let mut p1 = simple(1, 0, 1, 1);
        p1.flags = 0;
        reassembly
            .on_shard(1_000, p1, &valid_shard(&p1), &mut output)
            .unwrap();
        assert!(output.delivered.is_empty());
        assert!(!output.key_arrived);

        // Frame 2 is a non-key recovery frame (`FLAG_RECOVERY`, NOT `FLAG_KEY`): clears wait and delivers.
        let mut output = Output::default();
        let mut rec = simple(2, 0, 1, 1);
        rec.flags = FLAG_RECOVERY;
        rec.discarded_before = 1;
        reassembly
            .on_shard(20_000, rec, &valid_shard(&rec), &mut output)
            .unwrap();
        assert!(
            output.key_arrived,
            "FLAG_RECOVERY must clear waiting_for_key"
        );
        assert_eq!(output.delivered.len(), 1);
        assert_eq!(output.delivered[0].id, 2);
        assert!(!output.delivered[0].key);
        assert!(output.delivered[0].recovery);

        // Subsequent normal P-frame 3 delivers cleanly.
        let mut output = Output::default();
        let mut p3 = simple(3, 0, 1, 1);
        p3.flags = 0;
        reassembly
            .on_shard(40_000, p3, &valid_shard(&p3), &mut output)
            .unwrap();
        assert_eq!(output.delivered.len(), 1);
        assert_eq!(output.delivered[0].id, 3);
    }

    /// Full-IDR wait (H15: `DecodeError`/`DecodeBacklog`/`StreamError` or pre-IDR startup):
    /// an in-flight non-key `FLAG_RECOVERY` P-frame must NOT clear `waiting_for_key`, must NOT
    /// count as an arriving key frame or be NACKed, and must NOT skip unresolved frames; only a
    /// true `FLAG_KEY` IDR clears the wait (even if `wait_for_key` is called again mid-wait).
    #[test]
    fn idr_wait_rejects_non_key_recovery_frame_until_true_idr() {
        let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
        reassembly.set_round_trip(Some(10 * MS));
        reassembly.wait_for_idr();
        // A subsequent frame-loss wait must preserve the stricter full-IDR requirement.
        reassembly.wait_for_key();

        // Incomplete non-key FLAG_RECOVERY frame 1 must not be NACKed or counted as arriving key.
        let mut rec1_s0 = simple(1, 0, 2, 1);
        rec1_s0.flags = FLAG_RECOVERY;
        let mut output = Output::default();
        reassembly
            .on_shard(1_000, rec1_s0, &valid_shard(&rec1_s0), &mut output)
            .unwrap();
        assert!(
            !reassembly.is_receiving_key_after(0),
            "non-key FLAG_RECOVERY must not extend full-IDR key wait"
        );
        assert!(
            !reassembly.may_ask(1),
            "non-key FLAG_RECOVERY must not be NACKed during full-IDR wait"
        );

        // Completing non-key FLAG_RECOVERY frame 2 ahead of unresolved frame 1 must NOT skip_to_key
        // or satisfy the full-IDR wait.
        let mut rec2 = simple(2, 0, 1, 1);
        rec2.flags = FLAG_RECOVERY;
        let mut output = Output::default();
        reassembly
            .on_shard(10_000, rec2, &valid_shard(&rec2), &mut output)
            .unwrap();
        assert!(output.delivered.is_empty());
        assert!(!output.key_arrived);
        assert!(reassembly.is_waiting());

        // Completing frame 1 as non-key FLAG_RECOVERY drops both frame 1 and frame 2 while staying in wait.
        let mut rec1_s1 = simple(1, 1, 2, 1);
        rec1_s1.flags = FLAG_RECOVERY;
        let mut output = Output::default();
        reassembly
            .on_shard(12_000, rec1_s1, &valid_shard(&rec1_s1), &mut output)
            .unwrap();
        assert!(output.delivered.is_empty());
        assert!(!output.key_arrived);
        assert_eq!(output.dropped_waiting, 2);
        assert!(reassembly.is_waiting());

        // Only a true FLAG_KEY IDR clears the wait and resumes delivery.
        let mut idr = simple(3, 0, 1, 1);
        idr.flags = FLAG_KEY;
        let mut output = Output::default();
        reassembly
            .on_shard(20_000, idr, &valid_shard(&idr), &mut output)
            .unwrap();
        assert!(output.key_arrived);
        assert!(!reassembly.is_waiting());
        assert_eq!(output.delivered.len(), 1);
        assert_eq!(output.delivered[0].id, 3);
        assert!(output.delivered[0].key);
    }

    /// Regression for S2#4: 8 single high-index parity packets (`k = 3072, m = 1024, index = 4095`)
    /// previously allocated `8 * 4096 * 1352 = 44.3 MiB` (~5.3× `REASSEMBLY_BYTES`) because `slab.buf`
    /// resized to `(index + 1) * shard_size` while `tracked()`/`bookkeeping()` counted only received
    /// shards. Dense slot storage plus actual-capacity accounting keeps both active slots and `SlabPool`
    /// strictly within `REASSEMBLY_BYTES`.
    #[test]
    fn sparse_high_index_shards_cannot_exceed_reassembly_bytes_cap() {
        const LARGE_SHARD: usize = 1352;
        let mut reassembly = Reassembly::new(LARGE_SHARD, VideoCodec::H264);
        // Active Direct sessions have an RTT estimate, so speculative loss rule 2 defers to NACK
        // and all 8 frames stay tracked simultaneously (matching the 8-packet OOM trigger).
        reassembly.set_round_trip(Some(10 * MS));
        let payload = vec![0xA5u8; LARGE_SHARD];
        let mut output = Output::default();
        for frame_id in 1..=(REASSEMBLY_FRAMES as u32) {
            let header = ShardHeader {
                frame_id,
                flags: FLAG_KEY | FLAG_PARITY,
                discarded_before: 0,
                index: 4095,
                k: 3072,
                m: 1024,
                frame_bytes: 3072 * LARGE_SHARD as u32,
                send_us: frame_id * 100,
            };
            reassembly
                .on_shard(i64::from(frame_id) * 100, header, &payload, &mut output)
                .unwrap();
        }
        let (frames, tracked_bytes) = reassembly.tracked();
        let (_, _, total_held) = reassembly.bookkeeping();
        assert_eq!(frames, REASSEMBLY_FRAMES);
        assert!(
            tracked_bytes <= REASSEMBLY_BYTES,
            "tracked bytes {tracked_bytes} exceeded REASSEMBLY_BYTES ({REASSEMBLY_BYTES})"
        );
        assert!(
            total_held <= REASSEMBLY_BYTES,
            "total allocated bytes {total_held} exceeded REASSEMBLY_BYTES ({REASSEMBLY_BYTES})"
        );
        // Each single-shard frame must allocate only ~1 shard, not 4096 shards (5.54 MiB).
        assert_eq!(
            tracked_bytes,
            REASSEMBLY_FRAMES * LARGE_SHARD,
            "sparse high-index shards must not amplify slab allocation"
        );

        // Rotating medium-high indices (previously pinning 8 MiB in SlabPool) also stays bounded.
        for frame_id in (REASSEMBLY_FRAMES as u32 + 1)..=(REASSEMBLY_FRAMES as u32 + 16) {
            let header = ShardHeader {
                frame_id,
                flags: FLAG_KEY | FLAG_PARITY,
                discarded_before: 0,
                index: 1550,
                k: 1200,
                m: 400,
                frame_bytes: 1200 * LARGE_SHARD as u32,
                send_us: frame_id * 100,
            };
            reassembly
                .on_shard(i64::from(frame_id) * 100, header, &payload, &mut output)
                .unwrap();
            let (live_frames, _) = reassembly.tracked();
            let (_, _, held) = reassembly.bookkeeping();
            assert_eq!(live_frames, REASSEMBLY_FRAMES);
            assert!(held <= REASSEMBLY_BYTES, "frame {frame_id}: held {held}");
        }
    }

    /// Out-of-order lossless data shards stored densely must still reassemble into exact wire order.
    #[test]
    fn out_of_order_lossless_shards_deliver_exact_payload() {
        let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
        let k = 5usize;
        let frame_bytes = (k - 1) * SHARD + 123;
        let mut expected = vec![0u8; k * SHARD];
        let prefix = FramePrefix {
            capture_us: 10,
            encoded_us: 20,
            codec: VideoCodec::H264,
            key: true,
            layout_gen: 1,
        };
        expected[..PREFIX_LEN].copy_from_slice(&prefix.encode());
        for (i, byte) in expected[PREFIX_LEN..frame_bytes].iter_mut().enumerate() {
            *byte = ((i * 17 + 3) & 0xff) as u8;
        }
        let mut output = Output::default();
        // Start with index 2 so rule 2 (`cannot_complete`) does not immediately declare the frame
        // lost before reordering is observed on index 1, then deliver the remaining shards out of order.
        for (step, &index) in [2usize, 1, 4, 0, 3].iter().enumerate() {
            let header = ShardHeader {
                frame_id: 1,
                flags: FLAG_KEY,
                discarded_before: 0,
                index: index as u16,
                k: k as u16,
                m: 2,
                frame_bytes: frame_bytes as u32,
                send_us: step as u32 * 50,
            };
            reassembly
                .on_shard(
                    step as i64 * 100,
                    header,
                    &expected[index * SHARD..(index + 1) * SHARD],
                    &mut output,
                )
                .unwrap();
        }
        assert_eq!(output.delivered.len(), 1);
        assert_eq!(
            output.delivered[0].blob.as_slice(),
            &expected[..frame_bytes]
        );
    }

    #[test]
    fn non_monotonic_arrival_never_drives_gap_ewma_negative() {
        let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
        let mut output = Output::default();
        let make = |index: u16, send_us: u32| ShardHeader {
            frame_id: 1,
            flags: FLAG_KEY,
            discarded_before: 0,
            index,
            k: 4,
            m: 1,
            frame_bytes: (3 * SHARD + 100) as u32,
            send_us,
        };
        let shard = vec![0u8; SHARD];
        // Shard 0 arrives at t=1_000_000 (dequeued fallback), shard 1 arrives with an earlier
        // kernel timestamp t=990_000 (-10 ms delta): gap_ewma must stay >= 0.
        reassembly
            .on_shard(1_000_000, make(0, 0), &shard, &mut output)
            .unwrap();
        reassembly
            .on_shard(990_000, make(1, 50), &shard, &mut output)
            .unwrap();
        assert!(
            reassembly.gap_ewma >= 0.0,
            "gap_ewma went negative: {}",
            reassembly.gap_ewma
        );
        assert!(reassembly.nack_answer_time(20 * MS, 10) >= 20 * MS);
    }

    /// Item #2 (part 1): at 60 fps / 150 ms RTT and 120 fps / 100 ms RTT, dynamic frame-slot
    /// retention keeps frame N alive long enough for a 1-round NACK reply to arrive instead of
    /// evicting it at the legacy 8-frame ceiling, while staying strictly within `REASSEMBLY_FRAMES_MAX`
    /// and `REASSEMBLY_BYTES`.
    #[test]
    fn sixty_fps_150ms_rtt_nack_completes_without_eviction() {
        let cases = [
            // (frame_interval_us, srtt_us, rtt_var_us, buffered_frames_during_nack)
            (16_667i64, 150 * MS, 10 * MS, 10u32), // 60 fps @ 150 ms RTT
            (8_333i64, 100 * MS, 5 * MS, 12u32),   // 120 fps @ 100 ms RTT
        ];
        for (interval_us, srtt_us, rtt_var_us, buffered) in cases {
            let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
            reassembly.set_round_trip(Some(srtt_us));
            reassembly.set_rtt_var(Some(rtt_var_us));
            let mut now = 1_000_000i64;
            for id in 1..=6u32 {
                let mut out = Output::default();
                let header = simple(id, 0, 1, 1);
                reassembly
                    .on_shard(now, header, &valid_shard(&header), &mut out)
                    .unwrap();
                assert_eq!(out.delivered.len(), 1);
                now += interval_us;
            }
            // Frame 7 loses shard 1 of 2 (m = 0 adaptive FEC scenario).
            let mut out = Output::default();
            let f7_s0 = simple(7, 0, 2, 0);
            reassembly
                .on_shard(now, f7_s0, &valid_shard(&f7_s0), &mut out)
                .unwrap();
            let f7_at = now;
            let mut nacked_at = None;
            let last_buffered = 7 + buffered;
            for id in 8..=last_buffered {
                now += interval_us;
                let mut out = Output::default();
                let header = simple(id, 0, 1, 0);
                reassembly
                    .on_shard(now, header, &valid_shard(&header), &mut out)
                    .unwrap();
                assert!(
                    out.losses.is_empty(),
                    "interval={interval_us} srtt={srtt_us}: frame 7 evicted at frame {id} ({} ms after f7): {:?}",
                    (now - f7_at) / MS,
                    out.losses
                );
                let (tracked_frames, tracked_bytes) = reassembly.tracked();
                assert!(tracked_frames <= REASSEMBLY_FRAMES_MAX);
                assert!(tracked_bytes <= REASSEMBLY_BYTES);
                let t_out = timer(&mut reassembly, now);
                assert!(
                    t_out.losses.is_empty(),
                    "interval={interval_us} srtt={srtt_us}: timer lost frame 7 during 1-RTT NACK: {:?}",
                    t_out.losses
                );
                if t_out.nacks.iter().any(|n| n.frame_id == 7) {
                    nacked_at = Some(now);
                }
            }
            let nacked_at = nacked_at.expect("NACK should fire for frame 7");
            let retx = retransmit(&mut reassembly, nacked_at + srtt_us, simple(7, 1, 2, 0));
            assert!(retx.losses.is_empty());
            assert_eq!(
                retx.delivered.iter().map(|f| f.id).collect::<Vec<_>>(),
                (7..=last_buffered).collect::<Vec<_>>()
            );
        }
    }

    /// Item #2 (part 2): at 120 fps and 200 ms RTT, even the max frame-slot cap (24 frames -> ~200 ms
    /// total, ~167 ms left after reorder grace) cannot outlive a 230+ ms NACK round trip; the viewer
    /// must skip the doomed NACK and declare loss immediately for RPI/RECOVER escalation.
    #[test]
    fn doomed_nack_at_120fps_200ms_rtt_skips_nack_and_escalates_immediately() {
        let mut reassembly = Reassembly::new(SHARD, VideoCodec::H264);
        reassembly.set_round_trip(Some(200 * MS));
        reassembly.set_rtt_var(Some(15 * MS));
        let mut now = 1_000_000i64;
        // Establish 120 fps cadence (8.33 ms/frame).
        for id in 1..=8u32 {
            let mut out = Output::default();
            let header = simple(id, 0, 1, 1);
            reassembly
                .on_shard(now, header, &valid_shard(&header), &mut out)
                .unwrap();
            assert_eq!(out.delivered.len(), 1);
            now += 8_333;
        }
        // Frame 9 misses shard 1 of 2; frames 10..=12 arrive across reorder_grace (20 ms).
        let mut out = Output::default();
        let f9 = simple(9, 0, 2, 0);
        reassembly
            .on_shard(now, f9, &valid_shard(&f9), &mut out)
            .unwrap();
        let grace = reassembly.reorder_grace();
        let mut first_newer = None;
        for id in 10..=12u32 {
            now += 8_333;
            first_newer.get_or_insert(now);
            let mut out = Output::default();
            let header = simple(id, 0, 1, 0);
            reassembly
                .on_shard(now, header, &valid_shard(&header), &mut out)
                .unwrap();
        }
        let result = timer(&mut reassembly, first_newer.unwrap() + grace);
        assert!(
            result.nacks.is_empty(),
            "doomed NACK must be skipped when answer exceeds retention horizon: {:?}",
            result.nacks
        );
        assert_eq!(
            result.losses.iter().map(|l| l.id).collect::<Vec<_>>(),
            vec![9],
            "doomed frame must declare loss immediately to trigger RPI/RECOVER"
        );
    }
}
