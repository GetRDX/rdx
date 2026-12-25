//! Direct media helpers of the Windows host that need no platform code (docs/direct.md):
//! the dm input queue (§10.4), the development fault preference (§8.7), the refresh
//! schedule and heartbeat (§8.3) and the capture rate (§8.6). Times are host-clock
//! microseconds.
//!
//! The fault parser, fault timer and refresh schedule follow the macOS host's
//! `rdx-host/src/direct_media.rs` rule for rule; both must change together.

use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

/// Queued dm-lane packets at which the sink applies backpressure (docs/direct.md §10.4).
pub const DM_INPUT_QUEUE_LIMIT: usize = 24;
/// Larger packets are no RDXI input; they are accepted and dropped, as on the SCTP path.
pub const MAX_INPUT_PACKET_BYTES: usize = 256;
const RDXI_TYPE_OFFSET: usize = 5;
const RDXI_TYPE_HEARTBEAT: u8 = 2;

struct QueuedInput {
    bytes: Vec<u8>,
    latest: bool,
}

/// The Windows dm input sink's own queue. The Direct media receive thread pushes without
/// blocking; the media thread pops in order and hands each packet to
/// `PublicInputWorker::enqueue`, which waits for the worker's reply. The queue's limit
/// only refuses packets (the lane resends them); it never ends the session.
pub struct DmInputQueue {
    entries: Mutex<VecDeque<QueuedInput>>,
    wake: Box<dyn Fn() + Send + Sync>,
}

impl DmInputQueue {
    /// `wake` tells the media thread that packets are waiting; it must not block.
    pub fn new(wake: Box<dyn Fn() + Send + Sync>) -> Self {
        Self {
            entries: Mutex::new(VecDeque::with_capacity(DM_INPUT_QUEUE_LIMIT)),
            wake,
        }
    }

    /// Queues a packet and wakes the media thread. A latest packet (Move or Heartbeat)
    /// arriving while the tail is a latest packet coalesces: a Move replaces the tail, a
    /// Heartbeat is accepted and dropped. Returns false, queuing nothing, at the limit.
    pub fn push(&self, rdxi: &[u8], latest: bool) -> bool {
        if rdxi.len() > MAX_INPUT_PACKET_BYTES {
            return true;
        }
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let full = entries.len() == DM_INPUT_QUEUE_LIMIT;
        match entries.back_mut() {
            Some(tail) if latest && tail.latest => {
                if rdxi.get(RDXI_TYPE_OFFSET) != Some(&RDXI_TYPE_HEARTBEAT) {
                    tail.bytes.clear();
                    tail.bytes.extend_from_slice(rdxi);
                }
            }
            _ if full => return false,
            _ => entries.push_back(QueuedInput {
                bytes: rdxi.to_vec(),
                latest,
            }),
        }
        drop(entries);
        (self.wake)();
        true
    }

    /// The oldest queued packet. The lock is released before the caller forwards it.
    pub fn pop(&self) -> Option<Vec<u8>> {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        entries.pop_front().map(|entry| entry.bytes)
    }

    pub fn len(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Drops every queued packet, when input closes or the session ends.
    pub fn clear(&self) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}

/// Development fault injection (docs/direct.md §8.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultKind {
    /// The integration reports an encoder failure.
    EncoderFail,
    /// The encoder discards its outputs, so its watchdog fires.
    EncoderStall,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fault {
    pub kind: FaultKind,
    /// After the attempt started presenting.
    pub after_us: i64,
}

/// The environment variable holding the Windows host's fault, `<kind>:<after_ms>`.
pub const FAULT_VARIABLE: &str = "RDX_DIRECT_MEDIA_FAULT";

/// Parses `<kind>:<after_ms>` with `after_ms` in decimal digits. Anything else is None.
pub fn parse_fault(value: &str) -> Option<Fault> {
    let (kind, after) = value.split_once(':')?;
    let kind = match kind {
        "encoder_fail" => FaultKind::EncoderFail,
        "encoder_stall" => FaultKind::EncoderStall,
        _ => return None,
    };
    if after.is_empty() || !after.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let after_ms: u32 = after.parse().ok()?;
    Some(Fault {
        kind,
        after_us: i64::from(after_ms) * 1_000,
    })
}

/// The fault preference from an environment value: None when unset or empty, Err with
/// the value when it does not parse (the caller logs that once and ignores it).
pub fn fault_from(value: Option<&str>) -> Option<Result<Fault, String>> {
    let value = value.filter(|value| !value.is_empty())?;
    Some(parse_fault(value).ok_or_else(|| value.to_owned()))
}

/// Fires a fault once per attempt, its delay after the attempt started presenting.
pub struct FaultTimer {
    fault: Fault,
    due_us: Option<i64>,
    presenting: bool,
}

impl FaultTimer {
    pub fn new(fault: Fault) -> Self {
        Self {
            fault,
            due_us: None,
            presenting: false,
        }
    }

    /// Follows the controller's presenting state; returns the fault when it is due.
    pub fn poll(&mut self, now_us: i64, presenting: bool) -> Option<FaultKind> {
        if presenting && !self.presenting {
            self.due_us = Some(now_us.saturating_add(self.fault.after_us));
        } else if !presenting {
            self.due_us = None;
        }
        self.presenting = presenting;
        self.due_us.filter(|due| now_us >= *due)?;
        self.due_us = None;
        Some(self.fault.kind)
    }

    pub fn deadline(&self) -> Option<i64> {
        self.due_us
    }
}

/// First re-encode of the newest buffer after a capture (docs/direct.md §8.3).
const REFRESH_FIRST_US: i64 = 100_000;
/// Later re-encodes, until `REFRESH_SPAN_US` after the last capture.
const REFRESH_INTERVAL_US: i64 = 200_000;
const REFRESH_SPAN_US: i64 = 5_000_000;
/// Re-encode while presenting when no frame was accepted for this long.
const HEARTBEAT_INTERVAL_US: i64 = 1_000_000;

/// Which re-encode of the newest buffer is due.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refresh {
    /// The post-capture schedule, which sharpens a still screen.
    Schedule,
    /// Lets the viewer tell a stalled host from an idle desktop.
    Heartbeat,
}

/// The refresh schedule and heartbeat of docs/direct.md §8.3, driven from the media
/// thread's `poll_within`.
#[derive(Default)]
pub struct RefreshSchedule {
    next_us: Option<i64>,
    until_us: i64,
    /// The newest accepted frame or heartbeat attempt.
    heartbeat_from_us: Option<i64>,
    heartbeat_retry_us: Option<i64>,
}

impl RefreshSchedule {
    /// A capture was submitted, or the constrained state ended: re-encode at +100 ms,
    /// then every 200 ms until 5 s after this.
    pub fn captured(&mut self, now_us: i64) {
        self.next_us = Some(now_us + REFRESH_FIRST_US);
        self.until_us = now_us + REFRESH_SPAN_US;
    }

    /// The controller accepted a frame at `at_us`.
    pub fn accepted(&mut self, at_us: i64) {
        if self.heartbeat_from_us.is_none_or(|from| at_us > from) {
            self.heartbeat_from_us = Some(at_us);
            self.heartbeat_retry_us = None;
        }
    }

    /// A heartbeat found the encoder busy or the gate closed: retry at the next tick.
    pub fn heartbeat_busy(&mut self, now_us: i64) {
        self.heartbeat_retry_us = Some(now_us + REFRESH_INTERVAL_US);
    }

    /// Capture stopped: nothing is scheduled until the next capture.
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    fn heartbeat_at(&self, presenting: bool) -> Option<i64> {
        let from = self.heartbeat_from_us.filter(|_| presenting)?;
        Some(
            self.heartbeat_retry_us
                .unwrap_or(from + HEARTBEAT_INTERVAL_US),
        )
    }

    pub fn next_deadline(&self, presenting: bool) -> Option<i64> {
        [self.next_us, self.heartbeat_at(presenting)]
            .into_iter()
            .flatten()
            .min()
    }

    /// The refresh due at `now_us`, if any, with the schedule advanced past it. A due
    /// schedule tick comes first; a heartbeat due at the same time follows on the next call.
    pub fn due(&mut self, now_us: i64, presenting: bool) -> Option<Refresh> {
        if let Some(next) = self.next_us.filter(|next| now_us >= *next) {
            let missed = (now_us - next) / REFRESH_INTERVAL_US + 1;
            let following = next + missed * REFRESH_INTERVAL_US;
            self.next_us = (following < self.until_us).then_some(following);
            return Some(Refresh::Schedule);
        }
        if self
            .heartbeat_at(presenting)
            .is_some_and(|due| now_us >= due)
        {
            self.heartbeat_from_us = Some(now_us);
            self.heartbeat_retry_us = None;
            return Some(Refresh::Heartbeat);
        }
        None
    }
}

/// Whether a new QP cap ends the constrained state (44 back to 36, docs/direct.md §7.7),
/// which re-arms the refresh schedule.
pub fn leaves_constrained(previous: Option<u8>, next: u8) -> bool {
    previous.is_some_and(|previous| previous > next)
}

/// Direct media's capture rate on an output whose refresh is unknown (docs/direct.md §8.6).
pub const DIRECT_STANDARD_FPS: u32 = 60;
/// The most frames a second Direct media captures: the highest `max_fps` of the quality
/// controls.
pub const DIRECT_MAX_FPS: u32 = rdx_input::quality::MAX_FPS as u32;

/// Direct media's capture rate (docs/direct.md §8.6): the captured output's refresh,
/// `refresh_hz`, [`DIRECT_STANDARD_FPS`] while that is unknown (0), at most
/// [`DIRECT_MAX_FPS`] and at most the quality controls' cap `max_fps` (0 for none).
pub fn direct_frame_rate(refresh_hz: u32, max_fps: u32) -> u32 {
    let rate = match refresh_hz {
        0 => DIRECT_STANDARD_FPS,
        hz => hz.min(DIRECT_MAX_FPS),
    };
    match max_fps {
        0 => rate,
        cap => rate.min(cap),
    }
}

/// How long one frame lasts at `rate` frames a second: the least time between two pictures
/// the encoder gets only because the pointer moved.
pub fn direct_frame_period(rate: u32) -> Duration {
    Duration::from_micros(1_000_000 / u64::from(rate.max(1)))
}

/// How long the capture worker waits after a new frame before it asks for the next one at
/// `rate`: 90 % of a frame, so the next acquire is already waiting when the next frame is
/// presented, while a faster display is still held to `rate`.
pub fn direct_acquire_gap(rate: u32) -> Duration {
    Duration::from_micros(900_000 / u64::from(rate.max(1)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    const KEY: u8 = 6;
    const MOVE: u8 = 4;
    const HEARTBEAT: u8 = 2;
    const MS: i64 = 1_000;

    /// An RDXI packet of `kind` with a zero header and a tag byte; the queue reads only the kind.
    fn rdxi(kind: u8, tag: u8) -> Vec<u8> {
        let mut bytes = b"RDXI\x01".to_vec();
        bytes.push(kind);
        bytes.extend_from_slice(&[0; 24]);
        bytes.push(tag);
        bytes
    }

    fn queue() -> (DmInputQueue, Arc<AtomicUsize>) {
        let wakes = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&wakes);
        let queue = DmInputQueue::new(Box::new(move || {
            counter.fetch_add(1, Ordering::Relaxed);
        }));
        (queue, wakes)
    }

    fn drained(queue: &DmInputQueue) -> Vec<(u8, u8)> {
        std::iter::from_fn(|| queue.pop())
            .map(|bytes| (bytes[5], bytes[30]))
            .collect()
    }

    #[test]
    fn the_queue_refuses_beyond_its_limit_and_frees_slots_as_it_drains() {
        let (queue, wakes) = queue();
        for tag in 0..DM_INPUT_QUEUE_LIMIT as u8 {
            assert!(queue.push(&rdxi(KEY, tag), false));
        }
        assert!(!queue.push(&rdxi(KEY, 99), false), "backpressure");
        assert_eq!(queue.len(), DM_INPUT_QUEUE_LIMIT);
        assert_eq!(wakes.load(Ordering::Relaxed), DM_INPUT_QUEUE_LIMIT);
        assert_eq!(queue.pop().unwrap()[30], 0);
        assert!(queue.push(&rdxi(KEY, 24), false));
        let order: Vec<u8> = drained(&queue).into_iter().map(|(_, tag)| tag).collect();
        assert_eq!(order, (1..=24).collect::<Vec<u8>>());
        assert!(queue.is_empty());
    }

    #[test]
    fn latest_packets_coalesce_only_into_a_latest_tail() {
        let (queue, _) = queue();
        assert!(queue.push(&rdxi(MOVE, 1), true));
        assert!(queue.push(&rdxi(MOVE, 2), true));
        assert!(queue.push(&rdxi(HEARTBEAT, 3), true));
        assert!(queue.push(&rdxi(KEY, 4), false));
        assert!(queue.push(&rdxi(HEARTBEAT, 5), true));
        assert!(queue.push(&rdxi(MOVE, 6), true));
        assert_eq!(
            drained(&queue),
            vec![(MOVE, 2), (KEY, 4), (MOVE, 6)],
            "a Move replaces a latest tail, a Heartbeat behind one is dropped"
        );
    }

    #[test]
    fn a_full_queue_still_coalesces_a_move_into_its_latest_tail() {
        let (queue, _) = queue();
        for tag in 0..(DM_INPUT_QUEUE_LIMIT - 1) as u8 {
            assert!(queue.push(&rdxi(KEY, tag), false));
        }
        assert!(queue.push(&rdxi(MOVE, 50), true));
        assert!(
            queue.push(&rdxi(MOVE, 51), true),
            "coalesced, nothing queued"
        );
        assert!(!queue.push(&rdxi(KEY, 52), false));
        assert_eq!(queue.len(), DM_INPUT_QUEUE_LIMIT);
        assert_eq!(drained(&queue).last(), Some(&(MOVE, 51)));
    }

    #[test]
    fn oversized_packets_are_accepted_and_dropped_and_clear_empties_the_queue() {
        let (queue, wakes) = queue();
        assert!(queue.push(&[0; MAX_INPUT_PACKET_BYTES + 1], false));
        assert!(queue.is_empty());
        assert_eq!(wakes.load(Ordering::Relaxed), 0);
        assert!(queue.push(&rdxi(KEY, 1), false));
        queue.clear();
        assert_eq!(queue.pop(), None);
    }

    #[test]
    fn pushing_never_waits_for_the_media_thread() {
        let (queue, _) = queue();
        let queue = Arc::new(queue);
        let receive = {
            let queue = Arc::clone(&queue);
            std::thread::spawn(move || {
                let started = std::time::Instant::now();
                let accepted = (0..100u8)
                    .filter(|tag| queue.push(&rdxi(KEY, *tag), false))
                    .count();
                (accepted, started.elapsed())
            })
        };
        let (accepted, elapsed) = receive.join().unwrap();
        assert_eq!(accepted, DM_INPUT_QUEUE_LIMIT);
        assert!(elapsed < std::time::Duration::from_millis(100));
    }

    #[test]
    fn fault_values_parse_kind_and_delay_and_reject_everything_else() {
        assert_eq!(
            parse_fault("encoder_fail:1500"),
            Some(Fault {
                kind: FaultKind::EncoderFail,
                after_us: 1_500_000
            })
        );
        assert_eq!(
            parse_fault("encoder_stall:0"),
            Some(Fault {
                kind: FaultKind::EncoderStall,
                after_us: 0
            })
        );
        for bad in [
            "",
            "encoder_fail",
            "encoder_fail:",
            "encoder_fail:-1",
            "encoder_fail:+5",
            "encoder_fail:1.5",
            "encoder_fail:4294967296",
            "drop_all:100",
            "ENCODER_FAIL:100",
            " encoder_fail:100",
        ] {
            assert_eq!(parse_fault(bad), None, "{bad:?}");
        }
        assert_eq!(fault_from(None), None);
        assert_eq!(fault_from(Some("")), None);
        assert_eq!(fault_from(Some("bogus")), Some(Err("bogus".into())));
        assert!(matches!(fault_from(Some("encoder_stall:5")), Some(Ok(_))));
    }

    #[test]
    fn a_fault_fires_once_its_delay_after_each_attempt_starts_presenting() {
        let mut timer = FaultTimer::new(Fault {
            kind: FaultKind::EncoderFail,
            after_us: 300 * MS,
        });
        assert_eq!(timer.poll(0, false), None);
        assert_eq!(timer.poll(1_000 * MS, true), None);
        assert_eq!(timer.deadline(), Some(1_300 * MS));
        assert_eq!(timer.poll(1_299 * MS, true), None);
        assert_eq!(timer.poll(1_300 * MS, true), Some(FaultKind::EncoderFail));
        assert_eq!(timer.poll(2_000 * MS, true), None, "once per attempt");
        assert_eq!(timer.poll(3_000 * MS, false), None);
        assert_eq!(timer.poll(4_000 * MS, true), None);
        assert_eq!(
            timer.poll(4_300 * MS, true),
            Some(FaultKind::EncoderFail),
            "the next attempt fires again"
        );
        let mut left = FaultTimer::new(Fault {
            kind: FaultKind::EncoderStall,
            after_us: 500 * MS,
        });
        assert_eq!(left.poll(0, true), None);
        assert_eq!(left.poll(100 * MS, false), None);
        assert_eq!(
            left.deadline(),
            None,
            "an attempt that stopped early never fires"
        );
    }

    #[test]
    fn captures_schedule_refreshes_at_100_ms_then_every_200_ms_for_5_s() {
        let mut schedule = RefreshSchedule::default();
        schedule.captured(0);
        assert_eq!(schedule.next_deadline(false), Some(100 * MS));
        assert_eq!(schedule.due(99 * MS, false), None);
        assert_eq!(schedule.due(100 * MS, false), Some(Refresh::Schedule));
        assert_eq!(schedule.next_deadline(false), Some(300 * MS));
        assert_eq!(schedule.due(750 * MS, false), Some(Refresh::Schedule));
        assert_eq!(
            schedule.next_deadline(false),
            Some(900 * MS),
            "missed ticks are skipped"
        );
        let mut ticks = 0;
        let mut now = 900 * MS;
        while let Some(due) = schedule.next_deadline(false) {
            now = now.max(due);
            assert_eq!(schedule.due(now, false), Some(Refresh::Schedule));
            ticks += 1;
        }
        assert!(now < 5_000 * MS);
        assert_eq!(ticks, 21);
    }

    #[test]
    fn heartbeats_run_only_while_presenting_and_restart_on_accepted_frames() {
        let mut schedule = RefreshSchedule::default();
        schedule.accepted(0);
        assert_eq!(schedule.next_deadline(false), None);
        assert_eq!(schedule.next_deadline(true), Some(1_000 * MS));
        schedule.accepted(600 * MS);
        assert_eq!(schedule.due(1_000 * MS, true), None);
        assert_eq!(schedule.due(1_600 * MS, true), Some(Refresh::Heartbeat));
        assert_eq!(schedule.next_deadline(true), Some(2_600 * MS));
        schedule.heartbeat_busy(2_600 * MS);
        assert_eq!(schedule.next_deadline(true), Some(2_800 * MS));
        schedule.accepted(2_700 * MS);
        assert_eq!(schedule.next_deadline(true), Some(3_700 * MS));
        schedule.clear();
        assert_eq!(schedule.next_deadline(true), None);
    }

    /// Capture follows the output's refresh, so a 144 or 240 Hz display is sampled at its rate,
    /// within the highest `max_fps` and under the session's own cap.
    #[test]
    fn the_capture_rate_follows_the_refresh_within_the_maximum_and_the_quality_cap() {
        let cases = [
            ((60, 0), 60),
            ((59, 0), 59),
            ((144, 0), 144),
            ((165, 0), 165),
            ((240, 0), 240),
            ((360, 0), 240),
            ((0, 0), 60),
            ((144, 30), 30),
            ((240, 120), 120),
            ((60, 120), 60),
            ((0, 30), 30),
        ];
        for ((refresh_hz, max_fps), rate) in cases {
            assert_eq!(
                direct_frame_rate(refresh_hz, max_fps),
                rate,
                "{refresh_hz} Hz under a cap of {max_fps}"
            );
        }
    }

    /// The acquire waits a little less than a frame at the chosen rate, so it is ready for the
    /// next present and never asks twice in one frame.
    #[test]
    fn the_acquire_gap_and_pointer_period_follow_the_rate() {
        assert_eq!(direct_frame_period(144), Duration::from_micros(6_944));
        assert_eq!(direct_acquire_gap(60), Duration::from_micros(15_000));
        assert_eq!(direct_acquire_gap(240), Duration::from_micros(3_750));
        for rate in [30, 60, 120, 144, 165, 240] {
            let period = direct_frame_period(rate);
            assert!(direct_acquire_gap(rate) < period, "{rate}");
            assert!(direct_acquire_gap(rate) * 5 >= period * 4, "{rate}");
        }
    }

    #[test]
    fn leaving_the_constrained_cap_rearms_the_schedule() {
        assert!(leaves_constrained(Some(44), 36));
        assert!(!leaves_constrained(Some(36), 44));
        assert!(!leaves_constrained(Some(36), 36));
        assert!(!leaves_constrained(None, 36));
    }
}
