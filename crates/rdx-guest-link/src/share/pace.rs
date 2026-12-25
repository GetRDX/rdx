use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

mod datagram;
mod load;

use super::{
    ceiling::REFERENCE_PIXELS, summary::Counted, VideoRate, MAX_VIDEO_FPS, MAX_VIDEO_SIDE,
};
use datagram::Datagrams;
use load::Load;
use rdx_guest::{GuestViewport, HandshakeError, PaceCutReason, ReceiveProgress};
use rdx_input::quality::Settings;

const BASE_FRAME_WINDOW: usize = 3;
/// The most frames a session ever has unshown. A guest's ledger (`MOST_PENDING` in
/// `rdx-viewer-core`) holds up to 16 frames pending and refuses its host for the one that would
/// be a seventeenth; the frames a guest holds pending are some of those its host has unshown,
/// never more, so fifteen leaves one to spare. The two are changed together.
const MOST_UNSHOWN: usize = 15;
/// Minimum frame-count cap on proxied TCP (just above `BASE_FRAME_WINDOW`, so slow start is
/// unaffected while low-bandwidth/short-RTT streams cap at 4–6 frames instead of piling 15 tiny
/// deltas into proxy buffers).
const PROXIED_MIN_FRAME_WINDOW: usize = 4;
/// The window is this many times what the path holds (the greatest rate by the least round trip),
/// so frames follow each other while one is shown, and no more queue than that.
const WINDOW_GAIN: u128 = 2;
/// Tighter window gain (`3/2 = 1.5x` BDP) used on short-RTT (`< PROXIED_HIGH_RTT`) proxied TCP
/// once `busy_rates` has populated, reducing proxy bufferbloat without starving high-RTT WAN links
/// where `actual_rtt / least_rtt` routinely approaches `1.4x`.
const PROXIED_BUSY_WINDOW_GAIN: (u128, u128) = (3, 2);
/// At or above this least RTT on proxied TCP, restore `WINDOW_GAIN` (`2x` BDP) so routine WAN
/// jitter spikes do not starve the flight window into `Room::Window` hitches.
const PROXIED_HIGH_RTT: Duration = Duration::from_millis(60);
/// How long a delivery rate counts toward the greatest.
const RATE_SPAN: Duration = Duration::from_secs(2);
/// How long a round trip counts toward the least.
const ROUND_TRIP_SPAN: Duration = Duration::from_secs(10);
/// The most samples of either kind kept; past it the oldest goes first.
const MOST_SAMPLES: usize = MAX_VIDEO_FPS as usize * ROUND_TRIP_SPAN.as_secs() as usize;
/// Floor for the jitter-aware low-queue threshold below which the path keeps up and may raise.
const QUEUE_LOW: Duration = Duration::from_millis(10);
/// Cap for the jitter-aware low-queue threshold so sustained congestion is never misread as low.
const MAX_QUEUE_LOW: Duration = Duration::from_millis(35);
/// Floor for the jitter-aware high-queue threshold above which the rate may fall.
const QUEUE_HIGH: Duration = Duration::from_millis(40);
/// Minimum margin between `queue_low` and `queue_high`.
const QUEUE_BAND: Duration = Duration::from_millis(30);
/// Cap for the jitter-aware high-queue threshold so real bufferbloat always triggers cuts.
const MAX_QUEUE_HIGH: Duration = Duration::from_millis(85);
/// Tighter jitter-aware queue thresholds on the datagram lane (15–25 ms high-water) so UDP/QUIC
/// and WebRTC P2P paths cut rate before multi-frame queue bloat accrues.
const DG_QUEUE_LOW: Duration = Duration::from_millis(6);
const DG_MAX_QUEUE_LOW: Duration = Duration::from_millis(12);
const DG_QUEUE_HIGH: Duration = Duration::from_millis(15);
const DG_QUEUE_BAND: Duration = Duration::from_millis(9);
const DG_MAX_QUEUE_HIGH: Duration = Duration::from_millis(25);
/// Window length for each uncongested RTT-spread sampling bucket.
const JITTER_BUCKET_SPAN: Duration = Duration::from_millis(200);
/// Idle gap past which a single-sample jitter bucket restarts fresh.
const JITTER_STALE_GAP: Duration = Duration::from_secs(2);
/// Cap on a single bucket's observed delay spread so sudden congestion steps do not inflate jitter.
const MAX_JITTER_SAMPLE: Duration = Duration::from_millis(45);
/// Each completed jitter bucket moves the smoothed spread by `1 / JITTER_WEIGHT`.
const JITTER_WEIGHT: i128 = 3;
/// Each queue sample moves the mean by `1 / QUEUE_WEIGHT` of the difference.
const QUEUE_WEIGHT: i128 = 4;
/// The rate a session asks first on a reference desktop viewport. Smaller viewports scale down
/// proportionally via [`start_rate_for_pixels`].
pub(super) const START_RATE: u32 = 8_000_000;
/// Starting rate floor when entering Manual high-priority modes (`priority >= 3`, Native/SharpText),
/// capped by the guest's explicit bitrate limit.
pub(super) const MANUAL_HIGH_PRIORITY_RATE: u32 = 12_000_000;
const MIN_START_RATE: u32 = 1_500_000;
pub(super) const MOST_RATE: u32 = 120_000_000;
pub(super) const LEAST_RATE: u32 = 500_000;
/// Sustained clean low-queue span required before a calm/app-limited stream below
/// `viewport_start_rate` recovers one step toward its viewport starting rate.
const CALM_RECOVER_EVERY: Duration = Duration::from_millis(1500);
/// Minimum clean acknowledgements inside a [`CALM_RECOVER_EVERY`] window before calm recovery steps.
const CALM_RECOVER_ACKS: u32 = 2;
/// Minimum recovery step in bits/s so narrow crushed rates leave Tier 0 cleanly.
const CALM_RECOVER_MIN_STEP: u32 = 250_000;
/// Automatic QP cap when uncongested and at or above [`AUTO_FREE_MIN_RATE`] (matches Direct).
const AUTO_FREE_MAX_QP: u8 = 36;
/// Automatic QP cap when constrained (`< AUTO_FREE_MIN_RATE`, high queue, or stalled).
const AUTO_CONSTRAINED_MAX_QP: u8 = 44;
/// Keyframe QP floor for mid-session keyframes on narrow (`< 2 Mbit/s`) proxied TCP paths so
/// replacement IDRs stay compact instead of burying 4 KiB audio/cursor interleaving in proxy buffers.
pub(super) const NARROW_KEYFRAME_MAX_QP: u8 = 48;
/// Desktop bitrate threshold at or above which uncongested Automatic uses [`AUTO_FREE_MAX_QP`].
const AUTO_FREE_MIN_RATE: u32 = 4_000_000;
/// The share (numerator, denominator) of the rate that would just fit a frame too large for the
/// wire that the rate is lowered to, so the frame made again fits with room to spare.
const OVERSIZED_MARGIN: (u128, u128) = (3, 4);
const LOWER_EVERY: Duration = Duration::from_millis(200);
/// The rate rises by an eighth when the queue has been low this long since it last changed or was
/// last judged, and the guest was shown at least [`SPENT`] of the rate meanwhile.
const RAISE_EVERY: Duration = Duration::from_millis(500);
/// The share of the rate (numerator, denominator) a session must have had shown over a
/// [`RAISE_EVERY`] for the rate to rise: a rate it does not spend says nothing of the path.
const SPENT: (u128, u128) = (3, 4);
/// Bit budget per frame before lowering the frame rate on a constrained path (reference desktop).
pub(super) const BITS_PER_FRAME: u32 = 100_000;
const MIN_BITS_PER_FRAME: u32 = 15_000;
pub(super) const LEAST_FPS: u32 = 15;
/// The frame rate of a guest that names no limit: the most `expected_fps` its encoder is given.
const UNLIMITED_FPS: u32 = 60;

/// Area-scaled initial video rate in bits/s: matches [`START_RATE`] (8 Mbit/s) at the 1554×1004
/// reference picture and scales down smoothly by `(pixels / REFERENCE_PIXELS)^(2/3)` for phones
/// and smaller viewports (floor [`MIN_START_RATE`]).
pub(super) fn start_rate_for_pixels(pixels: u64) -> u32 {
    if pixels == 0 {
        return START_RATE;
    }
    let ratio = (pixels as f64 / REFERENCE_PIXELS).clamp(0.01, 1.0);
    let scaled = (f64::from(START_RATE) * ratio.powf(2.0 / 3.0)).round() as u32;
    scaled.clamp(MIN_START_RATE, START_RATE)
}

/// Area-scaled bit budget per frame so small phone viewports keep smooth frame rates without
/// requiring 6–10 Mbit/s.
pub(super) fn bits_per_frame_for_pixels(pixels: u64) -> u32 {
    if pixels == 0 {
        return BITS_PER_FRAME;
    }
    let ratio = (pixels as f64 / REFERENCE_PIXELS).clamp(0.15, 1.0);
    ((f64::from(BITS_PER_FRAME) * ratio).round() as u32).clamp(MIN_BITS_PER_FRAME, BITS_PER_FRAME)
}

/// The frame rate the guest asked for: its own limit, [`UNLIMITED_FPS`] when it names none, held
/// to what the session sends at all. The rate Automatic's ceiling and sizer are worked out at.
pub(super) fn asked_fps(settings: Settings) -> u32 {
    match settings.max_fps {
        0 => UNLIMITED_FPS,
        named => u32::from(named),
    }
    .clamp(LEAST_FPS, MAX_VIDEO_FPS)
}
const ACK_GRACE: Duration = Duration::from_millis(500);
const RETIRE_GRACE: Duration = Duration::from_secs(5);
/// Ceiling on idle retirement grace so a background-throttled tab's long progress gap cannot
/// inflate dead-peer retirement to tens of seconds.
const MAX_RETIRE_GRACE: Duration = Duration::from_secs(12);
const FIRST_FEEDBACK_GRACE: Duration = Duration::from_secs(30);
const PROGRESS_GAP_SPAN: Duration = Duration::from_secs(60);
const BYTE_WINDOW_SPAN: Duration = Duration::from_millis(250);
/// Tighter floor for `byte_window()` on proxied TCP (`125 ms` vs `250 ms`) so short-RTT proxied
/// sessions cannot accumulate 250 ms of frames in proxy/TCP send buffers.
const PROXIED_BYTE_WINDOW_SPAN: Duration = Duration::from_millis(125);
const MOST_UNSHOWN_BYTES: u64 = 4 * 1024 * 1024;

/// A frame sent and not yet shown.
struct Unshown {
    number: u32,
    bytes: u64,
    payload_bytes: u32,
    received: u32,
    received_at: Option<Instant>,
    is_key: bool,
    sent_at: Instant,
    ack_deadline: Instant,
    /// A key frame was unshown when it was sent, or it is one: its round trip holds a key frame's
    /// time on the path, which is no queue.
    behind_key: bool,
    /// Expected wire serialization time for this frame, including any still-serializing bytes
    /// ahead of it in the same burst (Lindley queue at the path's effective rate).
    wire: Duration,
    /// This frame's own wire serialization time (`bytes / effective_rate`), used as a floor when
    /// [`Pace::handed_off`] shifts `sent_at` forward past host outbox wait.
    own_wire: Duration,
    /// Whether at least [`BASE_FRAME_WINDOW`] frames were in flight when this frame was sent
    /// (not purely app-limited idle traffic).
    was_busy: bool,
    /// The bytes shown, and when the last were, as it was sent.
    delivered: u64,
    delivered_at: Instant,
}

/// Samples of the last span, oldest first.
struct Samples<T> {
    span: Duration,
    kept: VecDeque<(Instant, T)>,
}

impl<T: Copy + Ord> Samples<T> {
    fn new(span: Duration) -> Self {
        Self {
            span,
            kept: VecDeque::new(),
        }
    }

    fn prune(&mut self, now: Instant) {
        while self
            .kept
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) > self.span)
        {
            self.kept.pop_front();
        }
    }

    fn push(&mut self, now: Instant, sample: T) {
        self.prune(now);
        while self.kept.len() >= MOST_SAMPLES {
            self.kept.pop_front();
        }
        self.kept.push_back((now, sample));
    }

    fn least(&self) -> Option<T> {
        self.kept.iter().map(|(_, sample)| *sample).min()
    }

    fn greatest(&self) -> Option<T> {
        self.kept.iter().map(|(_, sample)| *sample).max()
    }
}

/// Tracks uncongested delay spread over short windows so `queue_low` / `queue_high` adapt above
/// natural Starlink/WAN jitter without masking sustained one-sided congestion.
#[derive(Default)]
struct Jitter {
    /// Smoothed uncongested delay spread, in nanoseconds.
    spread_ns: i128,
    /// Current sampling bucket: `(started_at, min_ns, max_ns, count)`.
    bucket: Option<(Instant, i128, i128, u32)>,
}

impl Jitter {
    fn observe(&mut self, now: Instant, sample_ns: i128) {
        match self.bucket {
            None => {
                self.bucket = Some((now, sample_ns, sample_ns, 1));
            }
            Some((started, min_ns, max_ns, count)) => {
                let elapsed = now.saturating_duration_since(started);
                if count == 1 && elapsed > JITTER_STALE_GAP {
                    self.bucket = Some((now, sample_ns, sample_ns, 1));
                    return;
                }
                let min_ns = min_ns.min(sample_ns);
                let max_ns = max_ns.max(sample_ns);
                let count = count.saturating_add(1);
                if elapsed >= JITTER_BUCKET_SPAN && count >= 2 {
                    let spread = (max_ns - min_ns).clamp(0, nanos(MAX_JITTER_SAMPLE));
                    self.spread_ns += (spread - self.spread_ns) / JITTER_WEIGHT;
                    self.bucket = None;
                } else {
                    self.bucket = Some((started, min_ns, max_ns, count));
                }
            }
        }
    }

    fn reset_bucket(&mut self) {
        self.bucket = None;
    }

    fn spread_duration(&self) -> Duration {
        Duration::from_nanos(u64::try_from(self.spread_ns.max(0)).unwrap_or(u64::MAX))
    }
}

struct Stalled {
    through: u32,
}

/// Whether another frame may be sent now, or which rule of [`Pace::room`] holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Room {
    Yes,
    Stalled,
    /// The unshown bytes are at or over the byte window.
    Bytes,
    /// [`MOST_UNSHOWN`] frames are unshown.
    Most,
    /// Three or more frames are unshown, the mean queue is over [`QUEUE_HIGH`], and the unshown
    /// bytes are at or over what the path holds ([`Pace::path_holds`]), or that is not measured
    /// yet.
    Queue,
    /// The unshown bytes are at or over the window, or there is no window yet.
    Window,
    /// Video is on datagrams and a datagram frame went unanswered past its ack deadline: the
    /// datagram ledger's hold, which is not the stream's stall (§8.1).
    Held,
}

#[derive(Clone, Copy)]
pub(crate) struct PathSeed {
    rate: u32,
    round_trip: Option<(Instant, Duration)>,
}

pub(super) struct Pace {
    unshown: VecDeque<Unshown>,
    unshown_bytes: u64,
    delivered: u64,
    delivered_at: Option<Instant>,
    /// Bytes a second.
    rates: Samples<u64>,
    /// Delivery rate samples from non-app-limited flights (>= [`BASE_FRAME_WINDOW`] frames in
    /// flight), keeping `window()` responsive after calm/idle periods without bypassing
    /// slow-start on active paths.
    busy_rates: Samples<u64>,
    round_trips: Samples<Duration>,
    /// The moving mean of the queue, in nanoseconds.
    queue: i128,
    /// Uncongested delay-spread estimator for jitter-aware queue thresholds.
    jitter: Jitter,
    rate: u32,
    /// The guest's own cap on the rate, [`MOST_RATE`] when it names none.
    max_bitrate: u32,
    /// Automatic's ceiling on the rate (`share/ceiling.rs`), kept apart from the guest's cap.
    ceiling: Option<u32>,
    /// Since when, and from what count of bytes shown, the rate's use is measured: from its last
    /// change or the last judgement of a rise.
    measured_from: Option<(Instant, u64)>,
    /// Uninterrupted low-queue window `(started_at, clean_acks)` while `rate < viewport_start_rate`,
    /// allowing calm/app-limited streams (e.g. static AV1 desktop) to recover resolution cleanly.
    calm_clean: Option<(Instant, u32)>,
    lowered_at: Option<Instant>,
    /// When a cut for a high queue was last withheld, for the summary's count alone.
    withheld_at: Option<Instant>,
    stalled: Option<Stalled>,
    sound_recovered: bool,
    progress_enabled: bool,
    received_at: Option<Instant>,
    progress_gaps: Samples<Duration>,
    last_sent: u32,
    last_shown: u32,
    /// What the pace did, for the session's summary; it decides nothing.
    counted: Counted,
    load: Load,
    /// While video goes on datagrams: their ledger, and the stream ledger judges nothing.
    datagrams: Option<Datagrams>,
    /// The PING round trips of the last ten seconds, the datagram ack deadline's baseline.
    datagram_round_trips: Samples<Duration>,
    /// Receive progress for a frame below this, which the stream ledger dropped unshown at a
    /// switch back from datagrams, is no fault.
    dropped_below: u32,
    /// Area-scaled bit budget per frame for the current fitted picture size.
    bits_per_frame: u32,
    /// Area-scaled starting bitrate for the current fitted viewport (`START_RATE` on full desktop).
    viewport_start_rate: u32,
    /// True only while `rate` is held below `START_RATE` solely by `seed_viewport` (not a
    /// `PathSeed`, user bitrate cap, or observed congestion).
    viewport_seeded: bool,
    /// Virtual finish time of serialized bytes already placed on the stream wire.
    wire_free_at: Option<Instant>,
    /// Whether this session runs over a proxied TCP relay (tightens busy window gain to 1.5x BDP).
    is_proxied: bool,
}

impl Pace {
    #[cfg(test)]
    pub(super) fn new(seed: Option<PathSeed>) -> Self {
        Self::new_for_route(seed, false)
    }

    pub(super) fn new_for_route(seed: Option<PathSeed>, is_proxied: bool) -> Self {
        let mut round_trips = Samples::new(ROUND_TRIP_SPAN);
        if let Some((at, round_trip)) = seed.and_then(|seed| seed.round_trip) {
            round_trips.push(at, round_trip);
        }
        let rate = seed.map_or(START_RATE, |seed| seed.rate.min(START_RATE));
        Self {
            unshown: VecDeque::new(),
            unshown_bytes: 0,
            delivered: 0,
            delivered_at: None,
            rates: Samples::new(RATE_SPAN),
            busy_rates: Samples::new(RATE_SPAN),
            round_trips,
            queue: 0,
            jitter: Jitter::default(),
            rate,
            max_bitrate: MOST_RATE,
            ceiling: None,
            measured_from: None,
            calm_clean: None,
            lowered_at: None,
            withheld_at: None,
            stalled: None,
            sound_recovered: false,
            progress_enabled: false,
            received_at: None,
            progress_gaps: Samples::new(PROGRESS_GAP_SPAN),
            last_sent: 0,
            last_shown: 0,
            counted: Counted::new(rate),
            load: Load::default(),
            datagrams: None,
            datagram_round_trips: Samples::new(ROUND_TRIP_SPAN),
            dropped_below: 0,
            bits_per_frame: BITS_PER_FRAME,
            viewport_start_rate: START_RATE,
            viewport_seeded: false,
            wire_free_at: None,
            is_proxied,
        }
    }

    /// Scales the cold-start rate and per-frame budget to the initial viewport's displayed pixel
    /// area (never raising above an existing `PathSeed`).
    pub(super) fn seed_viewport(&mut self, vp: GuestViewport) {
        let w = (u64::from(vp.width) * u64::from(vp.dpr_permille) / 1000)
            .clamp(1, u64::from(MAX_VIDEO_SIDE));
        let h = (u64::from(vp.height) * u64::from(vp.dpr_permille) / 1000)
            .clamp(1, u64::from(MAX_VIDEO_SIDE));
        let pixels = w.saturating_mul(h);
        self.bits_per_frame = bits_per_frame_for_pixels(pixels);
        let scaled = start_rate_for_pixels(pixels);
        self.viewport_start_rate = scaled;
        if scaled < self.rate {
            self.rate = scaled;
            self.viewport_seeded = true;
            self.counted.limited(self.rate);
        }
    }

    /// Updates the area-scaled per-frame bit budget and initial start-rate reference when a
    /// fitted/scaled picture size is active; restores desktop defaults on unscaled full view.
    /// If the viewport grew while `rate` was only held down by `seed_viewport` (before any
    /// congestion, user cap, or `PathSeed`), lifts `rate` up to the new viewport's area-scaled
    /// starting rate (bounded by cap & ceiling).
    pub(super) fn set_viewport_picture(&mut self, width: u16, height: u16, fitted_viewport: bool) {
        let pixels = u64::from(width) * u64::from(height);
        if fitted_viewport {
            self.bits_per_frame = bits_per_frame_for_pixels(pixels);
            self.viewport_start_rate = start_rate_for_pixels(pixels);
        } else {
            self.bits_per_frame = BITS_PER_FRAME;
            self.viewport_start_rate = START_RATE;
        }
        if self.viewport_seeded && self.lowered_at.is_none() && self.rate < self.viewport_start_rate
        {
            let target = self.viewport_start_rate.min(self.bound());
            if target > self.rate {
                self.rate = target;
                self.counted.limited(self.rate);
            }
            if self.rate >= START_RATE {
                self.viewport_seeded = false;
            }
        }
    }

    pub(super) fn viewport_start_rate(&self) -> u32 {
        self.viewport_start_rate
    }

    /// Whether every stream frame sent so far has been acknowledged as `Shown`.
    pub(super) fn all_shown(&self) -> bool {
        self.unshown.is_empty()
    }

    /// Greatest recently measured delivery throughput in bits/s, once at least one frame has been
    /// acknowledged.
    pub(super) fn measured_bps(&self) -> Option<u64> {
        self.rates.greatest().map(|bps| bps.saturating_mul(8))
    }

    /// Live measured delivery throughput in bits/s for diagnostics, covering both datagrams and
    /// the stream.
    pub(super) fn live_measured_bps(&self, now: Instant) -> Option<u64> {
        self.datagram_measured_bps(now)
            .or_else(|| self.measured_bps())
    }

    /// Smoothed uncongested delay spread in µs, for jitter-aware capacity probes and diagnostics.
    pub(in crate::share) fn jitter_us(&self) -> u64 {
        u64::try_from(self.jitter.spread_duration().as_micros()).unwrap_or(u64::MAX)
    }

    /// Whether the moving mean queue is at or below the jitter-aware low-queue threshold.
    pub(in crate::share) fn is_queue_clean(&self) -> bool {
        self.queue <= self.queue_low_ns()
    }

    /// Whether the moving mean queue exceeds the jitter-aware high-queue threshold.
    pub(super) fn is_queue_high(&self) -> bool {
        self.queue > self.queue_high_ns()
    }

    /// Current moving mean queue in milliseconds.
    pub(super) fn queue_ms(&self) -> u32 {
        let nanos = u64::try_from(self.queue.max(0)).unwrap_or(u64::MAX);
        u32::try_from(Duration::from_nanos(nanos).as_millis()).unwrap_or(u32::MAX)
    }

    /// Most recent measured RTT in milliseconds (datagram PONGs while on datagrams, else stream).
    pub(super) fn latest_rtt_ms(&self) -> u16 {
        let sample = self
            .is_on_datagrams()
            .then(|| self.datagram_round_trips.kept.back())
            .flatten()
            .or_else(|| self.round_trips.kept.back())
            .map(|(_, rtt)| *rtt);
        duration_ms_u16(sample)
    }

    /// Active path's least round trip over ten seconds: live datagram PONGs while on datagrams
    /// (falling back to stream RTT only before a datagram sample arrives), else stream RTT.
    pub(in crate::share) fn active_least_round_trip(&self) -> Option<Duration> {
        self.is_on_datagrams()
            .then(|| self.datagram_round_trips.least())
            .flatten()
            .or_else(|| self.round_trips.least())
    }

    /// Minimum measured RTT over the last ten seconds, in milliseconds.
    pub(super) fn min_rtt_ms(&self) -> u16 {
        duration_ms_u16(self.active_least_round_trip())
    }

    /// Frames currently unacknowledged on the active path.
    pub(super) fn in_flight(&self) -> usize {
        self.datagram_in_flight().unwrap_or(self.unshown.len())
    }

    /// Whether the datagram carry cap is actively constraining `self.rate` below user/ceiling bounds.
    pub(super) fn is_carry_cap_binding(&self) -> bool {
        self.carry_cap()
            .is_some_and(|cap| self.rate >= cap && cap < self.rate_bound())
    }

    /// Whether the guest's explicit bitrate limit is actively constraining `self.rate`.
    pub(super) fn is_user_cap_binding(&self) -> bool {
        self.max_bitrate < MOST_RATE
            && self.rate >= self.max_bitrate
            && self
                .ceiling
                .is_none_or(|ceiling| self.max_bitrate <= ceiling)
    }

    /// Whether Automatic's resolution/rate ceiling is actively constraining `self.rate`.
    pub(super) fn is_ceiling_binding(&self) -> bool {
        self.ceiling
            .is_some_and(|ceiling| self.rate >= ceiling && ceiling <= self.max_bitrate)
    }

    /// Whether the most recently acknowledged stream frame completed cleanly within [`ACK_GRACE`]
    /// without stalling.
    pub(super) fn completed_within_ack_grace(&self) -> bool {
        !self.is_stalled()
            && self
                .round_trips
                .kept
                .back()
                .is_some_and(|(_, rtt)| *rtt <= ACK_GRACE)
    }

    /// Jitter-aware low-queue threshold, in nanoseconds: adapts above natural Starlink/WAN delay
    /// spread (`[QUEUE_LOW, MAX_QUEUE_LOW]` on stream; `[DG_QUEUE_LOW, DG_MAX_QUEUE_LOW]` on datagrams).
    fn queue_low_ns(&self) -> i128 {
        if self.is_on_datagrams() {
            self.jitter
                .spread_ns
                .clamp(nanos(DG_QUEUE_LOW), nanos(DG_MAX_QUEUE_LOW))
        } else {
            self.jitter
                .spread_ns
                .clamp(nanos(QUEUE_LOW), nanos(MAX_QUEUE_LOW))
        }
    }

    /// Jitter-aware high-queue threshold, in nanoseconds: `[QUEUE_HIGH, MAX_QUEUE_HIGH]` on stream
    /// (`40–85 ms`), tightened to `[DG_QUEUE_HIGH, DG_MAX_QUEUE_HIGH]` (`15–25 ms`) on datagrams.
    fn queue_high_ns(&self) -> i128 {
        if self.is_on_datagrams() {
            (self.queue_low_ns() + nanos(DG_QUEUE_BAND))
                .clamp(nanos(DG_QUEUE_HIGH), nanos(DG_MAX_QUEUE_HIGH))
        } else {
            (self.queue_low_ns() + nanos(QUEUE_BAND))
                .clamp(nanos(QUEUE_HIGH), nanos(MAX_QUEUE_HIGH))
        }
    }

    /// Quickly lowers the cold-start rate when the first frame's delivery throughput proves a
    /// narrow link, avoiding 2+ seconds of 200 ms step-downs.
    pub(super) fn adapt_startup(&mut self, measured_bps: u64, now: Instant) {
        let target = u32::try_from(measured_bps)
            .unwrap_or(u32::MAX)
            .clamp(LEAST_RATE, self.bound());
        if target < self.rate {
            self.rate = target;
            self.lowered_at = Some(now);
            self.calm_clean = None;
            self.measured_from = Some((now, self.delivered));
            self.counted.startup_cut(self.rate);
        }
    }

    /// Lifts a previously crushed rate on entering Manual mode or raising Manual's bitrate/scale,
    /// bypassing and clearing any stale datagram `carry_cap` and Auto congestion history so Manual
    /// encodes cleanly at its target floor.
    pub(super) fn lift_for_manual(&mut self, min_rate: u32, now: Instant) {
        self.clear_datagram_for_manual();
        let target = min_rate.clamp(LEAST_RATE, self.rate_bound());
        if target > self.rate {
            self.rate = target;
            self.counted.limited(self.rate);
        }
        self.counted.clear_cut_reason();
        self.queue = 0;
        self.busy_rates.kept.clear();
        self.lowered_at = None;
        self.calm_clean = None;
        self.viewport_seeded = false;
        self.measured_from = Some((now, self.delivered));
    }

    /// One turn of the session's loop at `now` on the link's clock, and whether the path holds
    /// back a frame the session wants: the frame before is not all with the writer, or a rule of
    /// [`Pace::room`] holds it.
    pub(super) fn turn(&mut self, now: Instant, is_path_held: bool) {
        self.load.turn(now, is_path_held);
    }

    pub(super) fn counted(&self) -> &Counted {
        &self.counted
    }

    pub(super) fn path_seed(&self) -> PathSeed {
        PathSeed {
            rate: self.rate,
            round_trip: self.round_trips.kept.back().copied(),
        }
    }

    pub(super) fn enable_progress(&mut self) -> Result<(), HandshakeError> {
        if self.progress_enabled {
            return Err(HandshakeError::Malformed);
        }
        self.progress_enabled = true;
        Ok(())
    }

    pub(super) fn received_through(
        &mut self,
        receipt: ReceiveProgress,
        now: Instant,
    ) -> Result<(), HandshakeError> {
        if !self.progress_enabled || receipt.frame == 0 || receipt.frame > self.last_sent {
            return Err(HandshakeError::Malformed);
        }
        if receipt.frame <= self.last_shown {
            return Ok(());
        }
        let Some(frame) = self
            .unshown
            .iter_mut()
            .find(|frame| frame.number == receipt.frame)
        else {
            if receipt.frame < self.dropped_below {
                return Ok(());
            }
            return Err(HandshakeError::Malformed);
        };
        if receipt.received > frame.payload_bytes {
            return Err(HandshakeError::Malformed);
        }
        if receipt.received <= frame.received {
            return Ok(());
        }
        let gap = now.saturating_duration_since(frame.received_at.unwrap_or(frame.sent_at));
        if !gap.is_zero() {
            self.progress_gaps.push(now, gap);
        }
        frame.received = receipt.received;
        frame.received_at = Some(now);
        self.received_at = Some(now);
        for earlier in self
            .unshown
            .iter_mut()
            .take_while(|frame| frame.number < receipt.frame)
        {
            if earlier.received < earlier.payload_bytes {
                earlier.received = earlier.payload_bytes;
                earlier.received_at = Some(now);
            }
        }
        Ok(())
    }

    /// Automatic's ceiling in force, in bits a second; `None` in Manual or while no screen size
    /// is known.
    pub(super) fn ceiling(&self) -> Option<u32> {
        self.ceiling
    }

    /// Sets Automatic's ceiling, or takes it off with `None`. The rate is bounded by the lower of
    /// it and the guest's own cap.
    pub(super) fn set_ceiling(&mut self, ceiling: Option<u32>, now: Instant) {
        if self.ceiling != ceiling {
            self.ceiling = ceiling;
            self.rebound(now);
        }
    }

    pub(super) fn limit(&mut self, max_bitrate_kbps: u32, now: Instant) {
        let limit = if max_bitrate_kbps == 0 {
            MOST_RATE
        } else {
            max_bitrate_kbps.saturating_mul(1000).min(MOST_RATE)
        };
        if self.max_bitrate != limit {
            self.max_bitrate = limit;
            self.rebound(now);
        }
    }

    /// The lower of the guest's own cap and Automatic's ceiling (excluding datagram `carry_cap`).
    fn rate_bound(&self) -> u32 {
        self.ceiling
            .map_or(self.max_bitrate, |ceiling| ceiling.min(self.max_bitrate))
    }

    /// The most the rate may be: the lower of the guest's own cap and Automatic's ceiling, and
    /// while video is on datagrams the capacity estimate too (§8.3's carry cap).
    fn bound(&self) -> u32 {
        let bound = self.rate_bound();
        self.carry_cap().map_or(bound, |cap| cap.min(bound))
    }

    /// A bound changed: a rate above it falls to it at once, one below it stays and climbs by
    /// the normal raises, and either way the rate's use is measured afresh.
    fn rebound(&mut self, now: Instant) {
        let rate_bound = self.rate_bound();
        let bound = self.bound();
        if self.rate > bound {
            self.rate = bound;
            self.viewport_seeded = false;
            let reason = if bound < rate_bound {
                PaceCutReason::CarryCap
            } else {
                PaceCutReason::Cap
            };
            self.counted.cap_cut(reason, self.rate);
        } else {
            self.counted.limited(self.rate);
        }
        self.measured_from = Some((now, self.delivered));
    }

    /// Takes the word that the encoder made a frame of `bytes`, past the wire's `limit`, at `now`:
    /// the rate falls in proportion to the overshoot, with [`OVERSIZED_MARGIN`] to spare, and to
    /// no more than [`START_RATE`], as a cut lowers it, to no less than [`LEAST_RATE`] and never
    /// above the rate now. A frame's size is capped by its picture as well as by the rate, so from
    /// a high rate the proportion alone can make the same frame again; at the starting rate the
    /// same encoder's largest frame fits. False when the rate was at its least already, so nothing
    /// is left to lower.
    pub(super) fn oversized(&mut self, bytes: usize, limit: usize, now: Instant) -> bool {
        if self.rate <= LEAST_RATE {
            self.counted.oversized(self.rate);
            return false;
        }
        let (keep, of) = OVERSIZED_MARGIN;
        let fitted = u128::from(self.rate) * limit as u128 / bytes.max(1) as u128 * keep / of;
        self.rate = u32::try_from(fitted)
            .unwrap_or(u32::MAX)
            .clamp(LEAST_RATE, START_RATE)
            .min(self.rate);
        self.lowered_at = Some(now);
        self.calm_clean = None;
        self.measured_from = Some((now, self.delivered));
        self.counted.oversized(self.rate);
        true
    }

    /// Whether another frame may be sent now.
    #[cfg(test)]
    pub(super) fn has_room(&self) -> bool {
        self.room() == Room::Yes
    }

    /// Whether another frame may be sent now, or the first rule that holds it (using the pace's
    /// own target frame rate).
    pub(super) fn room(&self) -> Room {
        self.room_for_fps(self.rate().frames_per_second)
    }

    /// Whether another frame may be sent now, or the first rule that holds it, sized for the
    /// session's effective target `target_fps` (respecting Manual 60+ fps overrides).
    pub(super) fn room_for_fps(&self, target_fps: u32) -> Room {
        if let Some(room) = self.datagram_room() {
            return room;
        }
        let count = self.unshown.len();
        if count == 0 {
            return Room::Yes;
        }
        if self.is_stalled() {
            return Room::Stalled;
        }
        if self.unshown_bytes >= self.byte_window() {
            return Room::Bytes;
        }
        if count < BASE_FRAME_WINDOW {
            return Room::Yes;
        }
        if count >= self.most_unshown_for_fps(target_fps) {
            return Room::Most;
        }
        let is_under_path = self
            .path_holds()
            .is_some_and(|holds| self.unshown_bytes < holds);
        if self.queue > self.queue_high_ns() && !is_under_path {
            return Room::Queue;
        }
        if self
            .window()
            .is_some_and(|window| self.unshown_bytes < window)
        {
            Room::Yes
        } else {
            Room::Window
        }
    }

    pub(super) fn is_stalled(&self) -> bool {
        self.stalled.is_some()
    }

    /// Judged on the stream alone, and only while video is on it.
    pub(super) fn retirement_due(&self, now: Instant) -> bool {
        if self.is_on_datagrams() {
            return false;
        }
        let Some(oldest) = self.unshown.front().filter(|_| self.progress_enabled) else {
            return false;
        };
        let idle = self
            .progress_gaps
            .greatest()
            .unwrap_or_default()
            .saturating_mul(4)
            .clamp(RETIRE_GRACE, MAX_RETIRE_GRACE);
        let progress = if oldest.received == oldest.payload_bytes {
            oldest.received_at
        } else {
            self.received_at.filter(|at| *at >= oldest.sent_at)
        };
        match progress {
            Some(at) => now.saturating_duration_since(at) >= idle,
            None => {
                let allowance = if self.last_shown == 0 && self.received_at.is_none() {
                    FIRST_FEEDBACK_GRACE
                } else {
                    idle
                };
                now.saturating_duration_since(oldest.sent_at) >= allowance
            }
        }
    }

    pub(super) fn sound_recovered(&self) -> bool {
        self.sound_recovered
    }

    /// The ack deadline of the oldest frame: on the stream its stall, and while video is on
    /// datagrams the datagram ledger's hold instead.
    pub(super) fn advance(&mut self, now: Instant) {
        if self.datagram_advance(now) {
            return;
        }
        let Some(oldest) = self.unshown.front() else {
            return;
        };
        let ack_deadline = oldest.ack_deadline;
        if now < ack_deadline {
            return;
        }
        if self.stalled.is_none() {
            self.stalled = self.unshown.back().map(|frame| Stalled {
                through: frame.number,
            });
            self.rates.kept.clear();
            self.busy_rates.kept.clear();
            self.calm_clean = None;
            self.counted.stalled();
        }
        self.sound_recovered = false;
        self.fall_since(ack_deadline, now);
    }

    /// The rate falls by a quarter for each [`LOWER_EVERY`] since `ack_deadline` passed, or since
    /// it last fell after that.
    fn fall_since(&mut self, ack_deadline: Instant, now: Instant) {
        let elapsed = match self.lowered_at.filter(|at| *at >= ack_deadline) {
            Some(at) => now.saturating_duration_since(at),
            None => now.saturating_duration_since(ack_deadline) + LOWER_EVERY,
        };
        let steps = (elapsed.as_nanos() / LOWER_EVERY.as_nanos()).min(64);
        for _ in 0..steps {
            self.rate = (self.rate / 4 * 3).max(LEAST_RATE).min(self.bound());
        }
        if steps > 0 {
            self.lowered_at = Some(now);
            self.calm_clean = None;
            self.measured_from = Some((now, self.delivered));
            self.counted
                .stall_cut(u64::try_from(steps).unwrap_or(u64::MAX), self.rate);
        }
    }

    /// Maximum unshown frames permitted for this session at its pace-computed frame rate.
    #[cfg(test)]
    fn most_unshown(&self) -> usize {
        self.most_unshown_for_fps(self.rate().frames_per_second)
    }

    /// Maximum unshown frames permitted for this session at `target_fps`.
    ///
    /// On proxied TCP, scales to `~1.5× (least_rtt + jitter)` worth of frames at `target_fps`,
    /// clamped to `[PROXIED_MIN_FRAME_WINDOW, MOST_UNSHOWN]` (4–6 frames on low-bandwidth 15–30 fps
    /// or short-RTT links, while Manual 60 fps and high-RTT WAN links keep full flight depth).
    fn most_unshown_for_fps(&self, target_fps: u32) -> usize {
        if !self.is_proxied {
            return MOST_UNSHOWN;
        }
        let Some(rtt) = self.round_trips.least() else {
            return PROXIED_MIN_FRAME_WINDOW;
        };
        let effective_rtt = rtt.saturating_add(self.jitter.spread_duration());
        let fps = u128::from(target_fps.clamp(1, MAX_VIDEO_FPS));
        let bdp_frames = (effective_rtt.as_nanos() * fps * 3).div_ceil(2_000_000_000);
        usize::try_from(bdp_frames)
            .unwrap_or(MOST_UNSHOWN)
            .clamp(PROXIED_MIN_FRAME_WINDOW, MOST_UNSHOWN)
    }

    fn byte_window(&self) -> u64 {
        let floor = if self.is_proxied {
            PROXIED_BYTE_WINDOW_SPAN
        } else {
            BYTE_WINDOW_SPAN
        };
        let span = self
            .round_trips
            .least()
            .unwrap_or_default()
            .saturating_mul(2)
            .clamp(floor, ACK_GRACE);
        let bytes = u128::from(self.rate) * span.as_nanos() / 8_000_000_000;
        u64::try_from(bytes)
            .unwrap_or(u64::MAX)
            .min(MOST_UNSHOWN_BYTES)
    }

    /// The rate the video source is asked for.
    pub(super) fn rate(&self) -> VideoRate {
        let desktop_fps = fps_for_rate(self.rate);
        let viewport_fps = (self.rate / self.bits_per_frame.max(1)).clamp(LEAST_FPS, MAX_VIDEO_FPS);
        let free_floor = AUTO_FREE_MIN_RATE.min(self.viewport_start_rate);
        let max_qp = if !self.is_stalled()
            && self.queue <= self.queue_high_ns()
            && self.rate >= free_floor
        {
            AUTO_FREE_MAX_QP
        } else {
            AUTO_CONSTRAINED_MAX_QP
        };
        VideoRate {
            bits_per_second: self.rate,
            frames_per_second: desktop_fps.max(viewport_fps),
            max_qp,
        }
    }

    /// Counts frame `number`, of `bytes`, as sent at `now`.
    pub(super) fn sent(
        &mut self,
        number: u32,
        bytes: u64,
        payload_bytes: u32,
        is_key: bool,
        now: Instant,
    ) {
        // A frame sent into an empty path starts a new measure of what it delivers.
        if self.unshown.is_empty() {
            self.delivered_at = Some(now);
        }
        let behind_key = is_key || self.unshown.iter().any(|frame| frame.is_key);
        let per_second = (u64::from(self.rate) / 8).max(1);
        let wire = Duration::from_nanos(
            u64::try_from(
                u128::from(self.unshown_bytes.saturating_add(bytes)) * 1_000_000_000
                    / u128::from(per_second),
            )
            .unwrap_or(u64::MAX),
        );
        // Track expected serialization delay across back-to-back burst frames using the greater of
        // measured delivery rate and the controller's own target rate: healthy bursts do not read
        // their own cumulative wire time as congestion, while a path slower than `self.rate` still
        // shows excess delay above `expected_wire`.
        let effective_rate = self.rates.greatest().unwrap_or(0).max(per_second);
        let own_wire = Duration::from_nanos(
            u64::try_from(u128::from(bytes) * 1_000_000_000 / u128::from(effective_rate))
                .unwrap_or(u64::MAX),
        );
        let wire_start = self.wire_free_at.map_or(now, |free| free.max(now));
        let wire_finish = wire_start.checked_add(own_wire).unwrap_or(wire_start);
        self.wire_free_at = Some(wire_finish);
        let expected_wire = wire_finish.saturating_duration_since(now);
        let baseline = self.round_trips.least().unwrap_or(LOWER_EVERY);
        let ack_deadline = now + ACK_GRACE.max(baseline.saturating_mul(4).saturating_add(wire));
        // Only treat a flight as non-app-limited (`was_busy`) when in-flight bytes fill at least
        // half a BDP at `self.rate`: tiny idle cursor ticks at 100–140 ms RTT routinely have >= 3
        // frames in flight without testing path capacity and must not pollute `busy_rates`.
        let in_flight_bytes = self.unshown_bytes.saturating_add(bytes);
        let bdp_rtt = self
            .round_trips
            .least()
            .unwrap_or(Duration::from_millis(40));
        let target_bdp = u128::from(per_second) * bdp_rtt.as_nanos() / 1_000_000_000;
        let was_busy = self.unshown.len() + 1 >= BASE_FRAME_WINDOW
            && u128::from(in_flight_bytes) * 2 >= target_bdp;
        self.unshown.push_back(Unshown {
            number,
            bytes,
            payload_bytes,
            received: 0,
            received_at: None,
            is_key,
            sent_at: now,
            ack_deadline,
            behind_key,
            wire: expected_wire,
            own_wire,
            was_busy,
            delivered: self.delivered,
            delivered_at: self.delivered_at.unwrap_or(now),
        });
        self.unshown_bytes = self.unshown_bytes.saturating_add(bytes);
        self.load.sent(bytes);
        self.last_sent = number;
        if let Some(stalled) = self.stalled.as_mut() {
            stalled.through = number;
        }
    }

    /// Stamps the actual moment frame `number`'s last message was handed to the socket writer,
    /// keeping host outbox drain time out of measured RTT and queue estimates.
    pub(super) fn handed_off(&mut self, number: u32, now: Instant) {
        let is_oldest = self
            .unshown
            .front()
            .is_some_and(|frame| frame.number == number);
        let Some(frame) = self
            .unshown
            .iter_mut()
            .rev()
            .find(|frame| frame.number == number)
        else {
            return;
        };
        let shift = now.saturating_duration_since(frame.sent_at);
        if shift.is_zero() {
            return;
        }
        frame.sent_at = now;
        frame.ack_deadline += shift;
        frame.wire = frame.wire.saturating_sub(shift).max(frame.own_wire);
        if is_oldest && frame.delivered == self.delivered {
            frame.delivered_at = frame.delivered_at.max(now);
            self.delivered_at = self.delivered_at.map(|at| at.max(now));
        }
    }

    /// Takes the guest's word, already checked against the frames sent, that it is done with
    /// every frame up to `frame`, and adapts the rate to what it says of the path.
    pub(super) fn shown(&mut self, frame: u32, now: Instant) {
        self.advance(now);
        if self.shown_on_datagrams(frame) {
            return;
        }
        let mut newest = None;
        while self
            .unshown
            .front()
            .is_some_and(|sent| sent.number <= frame)
        {
            let Some(sent) = self.unshown.pop_front() else {
                break;
            };
            self.unshown_bytes = self.unshown_bytes.saturating_sub(sent.bytes);
            self.delivered = self.delivered.saturating_add(sent.bytes);
            newest = Some(sent);
        }
        let Some(newest) = newest else {
            return;
        };
        let gap = now.saturating_duration_since(newest.received_at.unwrap_or(newest.sent_at));
        if !gap.is_zero() {
            self.progress_gaps.push(now, gap);
        }
        self.last_shown = frame;
        self.delivered_at = Some(now);
        if let Some(stalled) = &self.stalled {
            if newest.number >= stalled.through {
                self.stalled = None;
                self.queue = 0;
                self.measured_from = Some((now, self.delivered));
            }
            return;
        }
        let round_trip = now.saturating_duration_since(newest.sent_at);
        self.take_sound(round_trip, newest.bytes);
        if !newest.behind_key {
            self.take_queue(round_trip, newest.wire, now);
            self.counted.queue(self.queue);
        }
        self.round_trips.push(now, round_trip);
        self.counted.round_trip(round_trip);
        let span = now.saturating_duration_since(newest.delivered_at);
        if !span.is_zero() {
            let bytes = u128::from(self.delivered - newest.delivered);
            let per_second = bytes * 1_000_000_000 / span.as_nanos();
            let sample = u64::try_from(per_second).unwrap_or(u64::MAX);
            self.rates.push(now, sample);
            self.busy_rates.prune(now);
            if newest.was_busy {
                self.busy_rates.push(now, sample);
            }
        }
        if !newest.behind_key {
            self.adapt(now);
        }
    }

    /// What the path holds times the BDP gain, in bytes; `None` before both a rate and a round
    /// trip were measured. Uses `1.5x` gain only on short-RTT (`< PROXIED_HIGH_RTT`) proxied TCP
    /// with active `busy_rates`, restores `2x` BDP gain on high-RTT (`>= 60 ms`) WAN links, and
    /// always floors rate at `measured.max(self.rate / 8)` while `queue <= queue_high` so
    /// idle-to-scroll transitions never hitch into `Room::Window`.
    fn window(&self) -> Option<u64> {
        let least_rtt = self.round_trips.least()?;
        let round_trip = least_rtt.as_nanos();
        let (measured, gain_num, gain_den) = match self.busy_rates.greatest() {
            Some(busy) if self.is_proxied && least_rtt < PROXIED_HIGH_RTT => (
                u128::from(busy),
                PROXIED_BUSY_WINDOW_GAIN.0,
                PROXIED_BUSY_WINDOW_GAIN.1,
            ),
            Some(busy) => (u128::from(busy), WINDOW_GAIN, 1),
            None => (u128::from(self.rates.greatest()?), WINDOW_GAIN, 1),
        };
        let rate = if self.queue <= self.queue_high_ns() {
            measured.max(u128::from(self.rate) / 8)
        } else {
            measured
        };
        let bytes = rate * round_trip * gain_num / (1_000_000_000 * gain_den);
        Some(u64::try_from(bytes).unwrap_or(u64::MAX))
    }

    /// What the path holds, in bytes: the greatest measured rate by the least round trip. `None`
    /// before both were measured.
    fn path_holds(&self) -> Option<u64> {
        let rate = u128::from(self.rates.greatest()?);
        let round_trip = self.round_trips.least()?.as_nanos();
        let bytes = rate * round_trip / 1_000_000_000;
        Some(u64::try_from(bytes).unwrap_or(u64::MAX))
    }

    /// Moves the mean queue toward this round trip's: what it has above the least round trip,
    /// less its expected wire serialization time (`wire`, including prior burst frames).
    fn take_queue(&mut self, round_trip: Duration, wire: Duration, now: Instant) {
        let net_rtt = round_trip.saturating_sub(wire);
        self.jitter.observe(now, nanos(net_rtt));
        let least = self.round_trips.least().unwrap_or(round_trip);
        let queue = nanos(round_trip.saturating_sub(least))
            .saturating_sub(nanos(wire))
            .max(0);
        self.queue += (queue - self.queue) / QUEUE_WEIGHT;
    }

    fn take_sound(&mut self, round_trip: Duration, bytes: u64) {
        let least = self.round_trips.least().unwrap_or(round_trip);
        let on_path = u128::from(bytes) * 8_000_000_000 / u128::from(self.rate.max(1));
        let queue = nanos(round_trip.saturating_sub(least))
            .saturating_sub(i128::try_from(on_path).unwrap_or(i128::MAX))
            .max(0);
        if queue < self.queue_low_ns() {
            self.sound_recovered = true;
        } else if queue > self.queue_high_ns() {
            self.sound_recovered = false;
        }
    }

    fn adapt(&mut self, now: Instant) {
        if self.queue > self.queue_high_ns() {
            self.calm_clean = None;
            self.lower_for_queue(now);
        } else if self.queue < self.queue_low_ns() {
            if self.try_raise(now) {
                self.calm_clean = Some((now, 0));
            } else {
                self.try_calm_recover(now);
            }
        } else {
            self.calm_clean = None;
        }
    }

    /// Raises `self.rate` by 1/8 when sustained delivery over [`RAISE_EVERY`] spent at least
    /// [`SPENT`] of the current rate. Returns `true` if the rate actually increased.
    fn try_raise(&mut self, now: Instant) -> bool {
        let Some((from, delivered)) = self.measured_from else {
            // The first prompt shown starts the measure.
            self.measured_from = Some((now, self.delivered));
            return false;
        };
        let span = now.saturating_duration_since(from);
        if span < RAISE_EVERY {
            return false;
        }
        // The average shown over the span, not a burst's: a short round trip delivers each small
        // frame at the path's speed.
        let bits = u128::from(self.delivered.saturating_sub(delivered)) * 8;
        let spent = bits * 1_000_000_000 / span.as_nanos();
        let mut raised = false;
        if spent * SPENT.1 >= u128::from(self.rate) * SPENT.0 {
            let before = self.rate;
            self.rate = before.saturating_add(before / 8).min(self.bound());
            if self.rate > before {
                self.counted.raised(self.rate);
                raised = true;
            }
        }
        self.measured_from = Some((now, self.delivered));
        raised
    }

    /// Calm/app-limited recovery: when a previous transient cut left `self.rate` below
    /// `viewport_start_rate`, gradually step back toward `viewport_start_rate.min(bound)` across
    /// sustained clean ACK windows so an idle AV1 desktop is never trapped at Tier 0.
    fn try_calm_recover(&mut self, now: Instant) {
        let recover_cap = self.viewport_start_rate.min(self.bound());
        if self.rate >= recover_cap {
            self.calm_clean = None;
            return;
        }
        let (since, acks) = match self.calm_clean {
            Some((since, acks)) => (since, acks.saturating_add(1)),
            None => (now, 1),
        };
        self.calm_clean = Some((since, acks));
        let cooled = self
            .lowered_at
            .is_none_or(|at| now.saturating_duration_since(at) >= CALM_RECOVER_EVERY);
        if cooled
            && acks >= CALM_RECOVER_ACKS
            && now.saturating_duration_since(since) >= CALM_RECOVER_EVERY
        {
            let before = self.rate;
            let step = (before / 4).max(CALM_RECOVER_MIN_STEP);
            self.rate = before.saturating_add(step).min(recover_cap);
            if self.rate > before {
                self.counted.raised(self.rate);
            }
            self.calm_clean = Some((now, 0));
            self.measured_from = Some((now, self.delivered));
        }
    }

    /// Lowers the rate by a quarter for a high queue, at most once each [`LOWER_EVERY`] or least
    /// round trip, but only when the session's own load can be the queue's cause
    /// ([`Load::can_be_cause`]); a cut it is not is withheld, and counted at most once a hold,
    /// without holding back the next cut. Lowering the rate lowers
    /// what is sent only for a session that sends near its rate: a calm one sends what its screen
    /// changes, and a cut costs it only a smaller picture and a key frame. A session the path
    /// holds back most of the time still falls though it sends little, since its encoder sizes
    /// each frame for the rate and the frames, not their number, are what the path cannot take.
    fn lower_for_queue(&mut self, now: Instant) {
        let hold = LOWER_EVERY.max(self.active_least_round_trip().unwrap_or_default());
        let is_held =
            |at: Option<Instant>| at.is_some_and(|at| now.saturating_duration_since(at) < hold);
        if is_held(self.lowered_at) {
            return;
        }
        if !self.load.can_be_cause(self.rate, now) {
            // Counted once a hold, as a cut would be; it starts no hold for a cut, which may come
            // as soon as the load can be the cause.
            if !is_held(self.withheld_at) {
                self.withheld_at = Some(now);
                self.counted.withheld();
            }
            return;
        }
        self.rate = (self.rate / 4 * 3).max(LEAST_RATE).min(self.bound());
        self.lowered_at = Some(now);
        self.calm_clean = None;
        self.measured_from = Some((now, self.delivered));
        self.counted.cut(self.rate);
    }
}

/// Target frame rate for `bits_per_second`: holds 60 fps down to 2.5 Mbit/s so QP and resolution
/// tiers absorb moderate congestion before cutting frame rate, ramps smoothly to [`LEAST_FPS`] at
/// 1 Mbit/s and below, and scales up to [`MAX_VIDEO_FPS`] above 6 Mbit/s.
fn fps_for_rate(bits_per_second: u32) -> u32 {
    const HOLD_60_FLOOR: u32 = 2_500_000;
    const HOLD_60_CEIL: u32 = 6_000_000;
    const FLOOR_RATE: u32 = 1_000_000;
    if bits_per_second >= HOLD_60_CEIL {
        (bits_per_second / BITS_PER_FRAME).clamp(UNLIMITED_FPS, MAX_VIDEO_FPS)
    } else if bits_per_second >= HOLD_60_FLOOR {
        UNLIMITED_FPS
    } else if bits_per_second <= FLOOR_RATE {
        LEAST_FPS
    } else {
        LEAST_FPS
            + (bits_per_second - FLOOR_RATE) * (UNLIMITED_FPS - LEAST_FPS)
                / (HOLD_60_FLOOR - FLOOR_RATE)
    }
}

fn nanos(duration: Duration) -> i128 {
    i128::try_from(duration.as_nanos()).unwrap_or(i128::MAX)
}

fn duration_ms_u16(duration: Option<Duration>) -> u16 {
    duration.map_or(0, |d| u16::try_from(d.as_millis()).unwrap_or(u16::MAX))
}

#[cfg(test)]
mod tests {
    use super::super::sizer::Sizer;
    use super::*;

    /// A key frame takes longer on the path than the frames around it, and so do the frames sent
    /// behind it: their late shown is no queue, and lowers neither the rate nor the window, while
    /// the same late shown of a frame that is not a key frame lowers both.
    #[test]
    fn a_late_shown_lowers_the_rate_only_when_no_key_frame_explains_it() {
        // (whether the late frames are a key frame and one behind it, whether the rate falls)
        for (behind_key, falls) in [(true, false), (false, true)] {
            let start = Instant::now();
            let mut pace = Pace::new(None);
            let mut number = 0;
            let mut at = start;
            let mut round = |pace: &mut Pace, is_key: bool, round_trip: Duration| {
                number += 1;
                pace.sent(number, 10_000, 10_000, is_key, at);
                number += 1;
                pace.sent(number, 10_000, 10_000, false, at);
                at += round_trip;
                pace.shown(number, at);
            };
            for _ in 0..3 {
                round(&mut pace, false, Duration::from_millis(50));
            }
            for _ in 0..3 {
                round(&mut pace, behind_key, Duration::from_millis(400));
            }
            let rate = pace.rate().bits_per_second;
            assert_eq!(rate < START_RATE, falls, "behind a key frame: {behind_key}");
            assert_eq!(
                pace.queue > nanos(QUEUE_HIGH),
                falls,
                "behind a key frame: {behind_key}"
            );
        }
    }

    /// A session that sends little, as typing or a still screen's refresh does, is not raised
    /// however promptly its frames are shown: a rate it does not use says nothing of the path, and
    /// raised it would flood a slower path at the first busy moment. One that spends its rate is.
    #[test]
    fn the_rate_rises_only_while_the_session_spends_it() {
        // (bytes a frame, whether ten seconds of prompt shown raise the rate)
        for (bytes, rises) in [(200, false), (u64::from(START_RATE) / 60 / 8, true)] {
            let start = Instant::now();
            let mut pace = Pace::new(None);
            for number in 1..=600 {
                let at = start + Duration::from_millis(16) * number;
                pace.sent(number, bytes, bytes as u32, false, at);
                pace.shown(number, at + Duration::from_millis(20));
            }
            let rate = pace.rate().bits_per_second;
            assert_eq!(rate > START_RATE, rises, "{bytes} bytes a frame: {rate}");
        }
    }
    #[test]
    fn a_busy_fast_path_reaches_high_refresh_without_exceeding_its_budget() {
        let mut pace = Pace::new(None);
        let mut at = Instant::now();
        for number in 1..=8_000 {
            let rate = pace.rate();
            let period = Duration::from_secs(1) / rate.frames_per_second;
            let bytes = u64::from(rate.bits_per_second / rate.frames_per_second / 8);
            at += period;
            pace.sent(number, bytes, bytes as u32, false, at);
            pace.shown(number, at + Duration::from_millis(1));
            assert!(pace.rate().bits_per_second <= MOST_RATE);
            assert!(pace.rate().frames_per_second <= 240);
        }
        assert_eq!(pace.rate().frames_per_second, 240);
        assert_eq!(pace.rate().bits_per_second, MOST_RATE);
    }

    /// A path that shows every frame a millisecond after it is sent, and a session whose encoder
    /// spends what it is given (`busy`) or sends next to nothing (`calm`).
    struct FastPath {
        at: Instant,
        number: u32,
    }

    impl FastPath {
        fn new() -> Self {
            Self {
                at: Instant::now(),
                number: 0,
            }
        }

        /// Runs `frames` frames, each of `bytes_of` the rate the pace asks, at its frame rate,
        /// and gives the rate asked for after each.
        fn run(
            &mut self,
            pace: &mut Pace,
            frames: u32,
            bytes_of: impl Fn(VideoRate) -> u64,
        ) -> Vec<u32> {
            (0..frames)
                .map(|_| {
                    let rate = pace.rate();
                    let bytes = bytes_of(rate);
                    self.at += Duration::from_secs(1) / rate.frames_per_second;
                    self.number += 1;
                    pace.sent(self.number, bytes, bytes as u32, false, self.at);
                    pace.shown(self.number, self.at + Duration::from_millis(1));
                    pace.rate().bits_per_second
                })
                .collect()
        }

        fn run_busy(&mut self, pace: &mut Pace, frames: u32) -> Vec<u32> {
            self.run(pace, frames, |rate| {
                u64::from(rate.bits_per_second / rate.frames_per_second / 8)
            })
        }

        fn run_calm(&mut self, pace: &mut Pace, frames: u32) -> Vec<u32> {
            self.run(pace, frames, |_| 200)
        }
    }

    const CEILING: u32 = 24_000_000;
    const FRAMES: u32 = 4_000;

    /// An Automatic session on a busy fast path, whose encoder spends whatever it is given, rises
    /// to its ceiling and holds it there, where it would otherwise climb to the pace's most.
    #[test]
    fn a_busy_fast_path_rises_to_the_ceiling_and_holds_it() {
        let mut pace = Pace::new(None);
        let mut path = FastPath::new();
        pace.set_ceiling(Some(CEILING), path.at);
        let rates = path.run_busy(&mut pace, FRAMES);
        assert_eq!(rates.iter().max(), Some(&CEILING));
        assert!(
            rates[rates.len() - 200..]
                .iter()
                .all(|rate| *rate == CEILING),
            "held at the ceiling"
        );
        assert_eq!(pace.ceiling(), Some(CEILING));
    }

    /// A judgement at the ceiling leaves the rate where it is, and the summary does not count it
    /// as a raise: its raises are the times the rate rose.
    #[test]
    fn a_rate_held_at_the_ceiling_counts_no_raise() {
        let mut pace = Pace::new(None);
        let mut path = FastPath::new();
        pace.set_ceiling(Some(CEILING), path.at);
        let mut rates = vec![pace.rate().bits_per_second];
        rates.extend(path.run_busy(&mut pace, FRAMES));
        let rose = rates.windows(2).filter(|pair| pair[1] > pair[0]).count();
        let summary =
            super::super::summary::Tally::default().summary(&pace, &Sizer::default(), path.at);
        assert_eq!(summary.raises, rose as u64);
    }

    /// A ceiling set below the rate the session has reached lowers the rate at once, and the
    /// session's summary counts that rate as its least.
    #[test]
    fn a_ceiling_below_the_rate_lowers_it_at_once() {
        let mut pace = Pace::new(None);
        let mut path = FastPath::new();
        path.run_busy(&mut pace, 8_000);
        assert_eq!(pace.rate().bits_per_second, MOST_RATE);
        pace.set_ceiling(Some(CEILING), path.at);
        assert_eq!(pace.rate().bits_per_second, CEILING);
        let summary =
            super::super::summary::Tally::default().summary(&pace, &Sizer::default(), path.at);
        assert_eq!(summary.rate_kbps[3], CEILING / 1000);
        assert_eq!(summary.ceiling_kbps, CEILING / 1000);
    }

    /// A ceiling raised later keeps the rate where it is, and the rate climbs on only as the
    /// session spends it, as it does after the guest's own cap is lifted.
    #[test]
    fn a_raised_ceiling_keeps_the_rate_and_it_climbs_only_by_spending() {
        let mut pace = Pace::new(None);
        let mut path = FastPath::new();
        pace.set_ceiling(Some(CEILING), path.at);
        path.run_busy(&mut pace, FRAMES);
        let raised = 60_000_000;
        pace.set_ceiling(Some(raised), path.at);
        assert_eq!(pace.rate().bits_per_second, CEILING);
        let calm = path.run_calm(&mut pace, 600);
        assert!(
            calm.iter().all(|rate| *rate == CEILING),
            "a session that sends little is not raised"
        );
        let busy = path.run_busy(&mut pace, FRAMES);
        assert!(busy.iter().all(|rate| *rate <= raised));
        assert_eq!(busy.last(), Some(&raised));
    }

    /// The lower of the guest's own cap and Automatic's ceiling bounds the rate, whichever was
    /// set first, and lifting the cap leaves the ceiling.
    #[test]
    fn the_lower_of_the_guests_cap_and_the_ceiling_bounds_the_rate() {
        // (the guest's cap in kbit/s, 0 for none; Automatic's ceiling; the rate it holds)
        for (cap, ceiling, held) in [
            (12_000, Some(CEILING), 12_000_000),
            (60_000, Some(CEILING), CEILING),
            (0, Some(CEILING), CEILING),
            (12_000, None, 12_000_000),
            (0, None, MOST_RATE),
        ] {
            for is_ceiling_first in [true, false] {
                let mut pace = Pace::new(None);
                let mut path = FastPath::new();
                if is_ceiling_first {
                    pace.set_ceiling(ceiling, path.at);
                    pace.limit(cap, path.at);
                } else {
                    pace.limit(cap, path.at);
                    pace.set_ceiling(ceiling, path.at);
                }
                let rates = path.run_busy(&mut pace, 8_000);
                let case =
                    format!("cap {cap}, ceiling {ceiling:?}, ceiling first {is_ceiling_first}");
                assert!(rates.iter().all(|rate| *rate <= held), "{case}");
                assert_eq!(rates.last(), Some(&held), "{case}");
            }
        }
        let mut pace = Pace::new(None);
        let mut path = FastPath::new();
        pace.set_ceiling(Some(CEILING), path.at);
        pace.limit(12_000, path.at);
        path.run_busy(&mut pace, FRAMES);
        assert_eq!(pace.rate().bits_per_second, 12_000_000);
        pace.limit(0, path.at);
        let rates = path.run_busy(&mut pace, FRAMES);
        assert!(rates.iter().all(|rate| *rate <= CEILING));
        assert_eq!(rates.last(), Some(&CEILING));
    }

    /// The round trip of the path [`Stream`] runs on, and how much later its late frames are shown.
    const PATH_ROUND_TRIP: Duration = Duration::from_millis(170);
    const LATE_BY: Duration = Duration::from_millis(150);
    /// Every this many frames a frame is shown late, and the [`LATE_RUN`] after it too.
    const LATE_EVERY: u32 = 40;
    const LATE_RUN: u32 = 4;
    const CALM_PERIOD: Duration = Duration::from_millis(23);
    const CALM_BYTES: u64 = 4_500;

    /// A stream of frames on the link's clock over a path with a long round trip, whose
    /// acknowledgements now and then come late: every [`LATE_EVERY`]th frame and those after it
    /// in its [`LATE_RUN`] are shown [`LATE_BY`] late, and no frame is shown before the one ahead
    /// of it, as one late acknowledgement holds back those behind it on an ordered stream.
    struct Stream {
        at: Instant,
        number: u32,
        due: VecDeque<(u32, Instant)>,
        last_due: Instant,
        /// How much later than the path's round trip [`Stream::run`] has a frame shown, by its
        /// number: [`now_and_then`] unless a test chooses otherwise.
        late: fn(u32) -> Duration,
    }

    /// Every [`LATE_EVERY`]th frame and the [`LATE_RUN`] after it are shown [`LATE_BY`] late.
    fn now_and_then(number: u32) -> Duration {
        if number % LATE_EVERY < LATE_RUN {
            LATE_BY
        } else {
            Duration::ZERO
        }
    }

    impl Stream {
        fn new() -> Self {
            let at = Instant::now();
            Self {
                at,
                number: 0,
                due: VecDeque::new(),
                last_due: at,
                late: now_and_then,
            }
        }

        /// Runs the stream for `span`: each frame's period and bytes come from the rate the pace
        /// asks for then, and the session's turn at each frame says whether the path holds it.
        fn run(
            &mut self,
            pace: &mut Pace,
            span: Duration,
            frame: impl Fn(VideoRate) -> (Duration, u64),
            is_path_held: impl Fn(u32) -> bool,
        ) {
            let end = self.at + span;
            while self.at < end {
                self.show_due(pace);
                pace.advance(self.at);
                self.number += 1;
                pace.turn(self.at, is_path_held(self.number));
                let (period, bytes) = frame(pace.rate());
                self.send(pace, bytes, (self.late)(self.number));
                self.at += period;
            }
        }

        /// Runs a calm stream for `span` that sends a frame each period only while the pace has
        /// room, every frame shown `late` after the path's round trip. `watch` sees the pace at
        /// each chance to send. Returns how many frames were sent.
        fn run_while_room(
            &mut self,
            pace: &mut Pace,
            span: Duration,
            late: Duration,
            mut watch: impl FnMut(&Pace),
        ) -> u32 {
            let end = self.at + span;
            let mut sent = 0;
            while self.at < end {
                self.show_due(pace);
                pace.advance(self.at);
                watch(pace);
                if pace.has_room() {
                    self.number += 1;
                    sent += 1;
                    self.send(pace, CALM_BYTES, late);
                }
                self.at += CALM_PERIOD;
            }
            sent
        }

        fn show_due(&mut self, pace: &mut Pace) {
            while let Some((number, due)) = self.due.front().copied() {
                if due > self.at {
                    break;
                }
                self.due.pop_front();
                pace.shown(number, due);
            }
        }

        /// Sends frame `self.number` of `bytes`, to be shown `late` after the path's round trip.
        fn send(&mut self, pace: &mut Pace, bytes: u64, late: Duration) {
            pace.sent(self.number, bytes, bytes as u32, false, self.at);
            self.last_due = (self.at + PATH_ROUND_TRIP + late).max(self.last_due);
            self.due.push_back((self.number, self.last_due));
        }
    }

    /// How long a [`Stream`] runs on its path before a spell of late shown, and the spell.
    const SETTLED: Duration = Duration::from_secs(5);
    const SPELL: Duration = Duration::from_secs(2);

    /// A calm stream on a long path keeps sending through a spell of late shown while what it has
    /// unshown is below what the path holds: the high queue holds it to the path, not to three
    /// frames a round trip, which would make each late spell a hitch longer than the spell.
    #[test]
    fn a_calm_stream_keeps_sending_through_late_shown_while_under_what_the_path_holds() {
        let mut pace = Pace::new(None);
        let mut stream = Stream::new();
        stream.run_while_room(&mut pace, SETTLED, Duration::ZERO, |_| {});
        // The chances to send while the queue was high, and the frames sent at them.
        let (mut chances, mut sent) = (0u32, 0u32);
        stream.run_while_room(&mut pace, SPELL, LATE_BY, |pace| {
            if pace.queue > nanos(QUEUE_HIGH) {
                chances += 1;
                sent += u32::from(pace.has_room());
            }
        });
        assert!(chances > 0, "the spell made the queue high");
        let high_for = CALM_PERIOD * chances;
        let round_trips = high_for.as_millis() / (PATH_ROUND_TRIP + LATE_BY).as_millis();
        let three_a_round_trip = 3 * (round_trips as u32 + 1);
        assert!(
            sent > three_a_round_trip,
            "{sent} frames while the queue was high, three a round trip would be \
             {three_a_round_trip}"
        );
    }

    /// While the queue is high, a stream with three or more frames unshown whose unshown bytes are
    /// at or over what the path holds is held.
    #[test]
    fn a_high_queue_holds_a_stream_whose_unshown_bytes_fill_what_the_path_holds() {
        let mut pace = Pace::new(None);
        let mut stream = Stream::new();
        stream.run_while_room(&mut pace, SETTLED, Duration::ZERO, |_| {});
        let mut held = 0;
        stream.run_while_room(&mut pace, SPELL, LATE_BY, |pace| {
            let is_full = pace
                .path_holds()
                .is_some_and(|holds| pace.unshown_bytes >= holds);
            if pace.queue > nanos(QUEUE_HIGH) && pace.unshown.len() >= BASE_FRAME_WINDOW && is_full
            {
                assert!(!pace.has_room(), "{} bytes unshown", pace.unshown_bytes);
                held += 1;
            }
        });
        assert!(held > 0, "the spell filled what the path holds");
    }

    /// A pace never has a sixteenth frame unshown, whatever its window and queue allow: a guest
    /// holds up to sixteen frames it has received and not done and refuses its host for a
    /// seventeenth (`MOST_PENDING` in `rdx-viewer-core`'s guest ledger), and those are never more
    /// than its host has unshown, so fifteen keeps one to spare.
    #[test]
    fn a_pace_never_admits_a_sixteenth_unshown_frame() {
        let mut pace = Pace::new(None);
        let mut at = Instant::now();
        // A fast, prompt path: the window is far above what fifteen small frames hold.
        for number in 1..=8_000 {
            at += Duration::from_millis(4);
            pace.sent(number, 100_000, 100_000, false, at);
            pace.shown(number, at + Duration::from_millis(2));
        }
        at += Duration::from_millis(10);
        for number in 8_001..=8_015 {
            assert!(pace.has_room(), "frame {number} may be sent");
            pace.sent(number, 100, 100, false, at);
        }
        assert!(!pace.has_room(), "a sixteenth frame unshown");
    }

    /// A frame too large for the wire from a rate far above where a session starts lowers the rate
    /// at least to where it starts, where the same encoder's largest frame fits: a frame's size is
    /// capped by its picture as much as by the rate, so the rate the overshoot alone gives would
    /// make the same frame again.
    #[test]
    fn an_oversized_frame_at_a_high_rate_lowers_the_rate_at_least_to_where_it_starts() {
        let limit = 2 * 1024 * 1024;
        let mut pace = Pace::new(None);
        let mut at = Instant::now();
        for number in 1..=8_000 {
            let rate = pace.rate();
            let bytes = u64::from(rate.bits_per_second / rate.frames_per_second / 8);
            at += Duration::from_secs(1) / rate.frames_per_second;
            pace.sent(number, bytes, bytes as u32, false, at);
            pace.shown(number, at + Duration::from_millis(1));
        }
        assert!(pace.rate().bits_per_second > 4 * START_RATE);
        assert!(pace.oversized(limit + limit / 4, limit, at));
        assert!(pace.rate().bits_per_second <= START_RATE);
    }

    fn calm(_rate: VideoRate) -> (Duration, u64) {
        (CALM_PERIOD, CALM_BYTES)
    }

    /// A frame of the rate's share of each frame period, as a busy screen's encoder spends it.
    fn busy(rate: VideoRate) -> (Duration, u64) {
        let period = Duration::from_secs(1) / rate.frames_per_second;
        (
            period,
            u64::from(rate.bits_per_second / rate.frames_per_second / 8),
        )
    }

    fn withheld(pace: &Pace, at: Instant) -> u64 {
        super::super::summary::Tally::default()
            .summary(pace, &Sizer::default(), at)
            .withheld
    }

    /// A calm stream, far below its rate, keeps the rate through acknowledgements that come late
    /// now and then: lowering the rate could not lower what it sends, and only costs it a smaller
    /// picture. The cuts the high queue asked for are withheld.
    #[test]
    fn a_calm_stream_keeps_its_rate_through_late_shown() {
        let mut pace = Pace::new(None);
        let mut stream = Stream::new();
        stream.run(&mut pace, Duration::from_secs(30), calm, |_| false);
        assert_eq!(pace.rate().bits_per_second, START_RATE);
        assert!(withheld(&pace, stream.at) > 0);
    }

    /// A stream that spends its rate falls on the same late acknowledgements, also right after
    /// its cuts were withheld while it was calm.
    #[test]
    fn a_stream_that_spends_its_rate_falls_on_late_shown() {
        let mut pace = Pace::new(None);
        let mut stream = Stream::new();
        stream.run(&mut pace, Duration::from_secs(10), calm, |_| false);
        assert_eq!(pace.rate().bits_per_second, START_RATE);
        assert!(
            withheld(&pace, stream.at) > 0,
            "the calm cuts were withheld"
        );
        stream.run(&mut pace, Duration::from_secs(10), busy, |_| false);
        assert!(pace.rate().bits_per_second < START_RATE);
    }

    /// A high queue a calm stream is not the cause of counts as a withheld cut at most once a
    /// hold, as often as it could have lowered the rate, not once each frame shown.
    #[test]
    fn a_withheld_cut_is_counted_once_a_hold_through_a_spell_of_late_shown() {
        let mut pace = Pace::new(None);
        let mut stream = Stream::new();
        stream.late = |_| Duration::ZERO;
        stream.run(&mut pace, SETTLED, calm, |_| false);
        let before = withheld(&pace, stream.at);
        stream.late = |_| LATE_BY;
        stream.run(&mut pace, SPELL, calm, |_| false);
        let counted = withheld(&pace, stream.at) - before;
        assert_eq!(pace.rate().bits_per_second, START_RATE);
        let holds = SPELL.as_millis() / LOWER_EVERY.max(PATH_ROUND_TRIP).as_millis();
        assert!(
            (1..=holds as u64 + 1).contains(&counted),
            "{counted} withheld cuts in a spell of {holds} holds"
        );
    }

    /// A cut withheld holds back no cut: once a stream's own load can be the high queue's cause,
    /// the next late shown lowers its rate, though a cut was withheld a moment before. The stream
    /// turns busy at moments spread over a whole hold, so a withheld cut falls just before the
    /// load becomes the cause in some of them.
    #[test]
    fn a_withheld_cut_holds_back_no_cut_once_the_load_can_be_the_cause() {
        let hold = LOWER_EVERY.max(PATH_ROUND_TRIP);
        for offset in (0..10).map(|step| hold * step / 10) {
            let mut pace = Pace::new(None);
            let mut stream = Stream::new();
            stream.late = |_| Duration::ZERO;
            stream.run(&mut pace, SETTLED, calm, |_| false);
            stream.late = |_| LATE_BY;
            stream.run(&mut pace, SPELL + offset, calm, |_| false);
            assert!(withheld(&pace, stream.at) > 0);
            let (mut cause_from, mut frame_at) = (None, stream.at);
            let deadline = stream.at + SPELL;
            while pace.rate().bits_per_second == START_RATE {
                assert!(stream.at < deadline, "the busy stream's rate never fell");
                if cause_from.is_none() && pace.load.can_be_cause(pace.rate, stream.at) {
                    cause_from = Some(stream.at);
                }
                frame_at = stream.at;
                // One frame.
                stream.run(&mut pace, Duration::from_nanos(1), busy, |_| false);
            }
            // The cut came in the last frame run, from `frame_at`; none before it. A load that
            // became the cause within that frame's run is no later.
            let late_by = cause_from.map_or(Duration::ZERO, |from| frame_at - from);
            assert!(
                late_by < hold / 4,
                "turning busy {offset:?} later, the cut came {late_by:?} after the load could \
                 be the cause"
            );
        }
    }

    /// A session's first moments, with too little history to judge its load, lower the rate on a
    /// high queue as they always did, though it sends far below half its rate: it may have met a
    /// congested path at once, and a cut withheld then would cost it a second of queue.
    #[test]
    fn a_session_whose_first_shown_come_late_lowers_its_rate_though_it_sends_little() {
        let mut pace = Pace::new(None);
        let start = Instant::now();
        let mut due = VecDeque::new();
        let mut last_due = start;
        let (mut at, mut number) = (start, 0);
        // A frame of 1000 bytes each 10 ms, 0.8 Mbit/s; the first five shown in 20 ms, the rest
        // 150 ms after they were sent.
        while at < start + Duration::from_millis(240) {
            while let Some(&(shown, when)) = due.front() {
                if when > at {
                    break;
                }
                due.pop_front();
                pace.shown(shown, when);
            }
            pace.advance(at);
            pace.turn(at, false);
            number += 1;
            pace.sent(number, 1_000, 1_000, false, at);
            let late = if number <= 5 { 20 } else { 150 };
            last_due = (at + Duration::from_millis(late)).max(last_due);
            due.push_back((number, last_due));
            at += Duration::from_millis(10);
        }
        assert!(
            pace.rate().bits_per_second < START_RATE,
            "{} cuts withheld",
            withheld(&pace, at)
        );
    }

    /// A stream the path holds back most of the time falls though it sends little: its encoder
    /// sizes each frame for the rate, and the frames, not their number, are what the path cannot
    /// take.
    #[test]
    fn a_stream_the_path_holds_back_falls_though_it_sends_little() {
        let mut pace = Pace::new(None);
        let mut stream = Stream::new();
        // An eighth of the rate, in frames of the calm period.
        let small = |rate: VideoRate| {
            let bits = u128::from(rate.bits_per_second) * CALM_PERIOD.as_nanos() / 1_000_000_000;
            (
                CALM_PERIOD,
                u64::try_from(bits / 8 / 8).expect("a frame's bytes"),
            )
        };
        // Held at three turns of every four.
        stream.run(&mut pace, Duration::from_secs(30), small, |number| {
            number % 4 != 0
        });
        assert!(pace.rate().bits_per_second < START_RATE);
    }

    /// A long progress gap (as when a browser tab's JS is throttled in the background) cannot
    /// inflate retirement past [`MAX_RETIRE_GRACE`]: a peer that stops answering afterwards is
    /// still retired within the cap rather than waiting 4× the throttled gap.
    #[test]
    fn retirement_grace_stays_bounded_after_a_long_progress_gap() {
        let mut pace = Pace::new(None);
        pace.enable_progress().expect("progress");
        let t0 = Instant::now();
        pace.sent(1, 10_000, 10_000, true, t0);
        // A 10s throttled progress gap (4× would be 40s without the cap).
        let t1 = t0 + Duration::from_secs(10);
        pace.received_through(
            ReceiveProgress {
                frame: 1,
                received: 10_000,
            },
            t1,
        )
        .expect("progress recorded");
        pace.shown(1, t1);
        pace.sent(2, 10_000, 10_000, false, t1);
        assert!(
            !pace.retirement_due(t1 + MAX_RETIRE_GRACE - Duration::from_millis(1)),
            "retired before MAX_RETIRE_GRACE"
        );
        assert!(
            pace.retirement_due(t1 + MAX_RETIRE_GRACE),
            "not retired at MAX_RETIRE_GRACE despite bounded cap"
        );
    }

    #[test]
    fn viewport_scaled_start_rate_and_narrow_startup_adaptation() {
        let phone_vp = GuestViewport::new(390, 844, 1500, 60).unwrap();
        let desktop_vp = GuestViewport::new(1920, 1080, 1000, 60).unwrap();
        let mut phone_pace = Pace::new(None);
        phone_pace.seed_viewport(phone_vp);
        let phone_start = phone_pace.rate().bits_per_second;
        assert!(
            (MIN_START_RATE..START_RATE).contains(&phone_start),
            "phone viewport scales START_RATE below 8 Mbps, got {phone_start}"
        );
        // Full desktop viewport keeps START_RATE (8 Mbps).
        let mut desktop_pace = Pace::new(None);
        desktop_pace.seed_viewport(desktop_vp);
        assert_eq!(desktop_pace.rate().bits_per_second, START_RATE);
        // Narrow first-ACK throughput snaps startup rate down immediately without 200 ms steps.
        let now = Instant::now();
        phone_pace.adapt_startup(650_000, now);
        assert_eq!(phone_pace.rate().bits_per_second, 650_000);
        // After congestion adaptation, growing the viewport does not override measured rate.
        phone_pace.set_viewport_picture(1920, 1080, false);
        assert_eq!(phone_pace.rate().bits_per_second, 650_000);
    }

    /// After an idle/calm spell (> 2 s) collapses measured delivery rate, starting a motion burst
    /// on a low-queue path does not collapse `window()` into `Room::Window` stalls.
    #[test]
    fn idle_spell_does_not_collapse_window_on_scroll_start() {
        let start = Instant::now();
        let mut pace = Pace::new(None);
        let mut at = start;
        let mut number = 0u32;
        // 3 seconds of tiny 500-byte cursor ticks at 80 ms RTT -> `rates` collapses to ~6 KB/s.
        for _ in 0..6 {
            number += 1;
            pace.sent(number, 500, 500, false, at);
            pace.shown(number, at + Duration::from_millis(80));
            at += Duration::from_millis(500);
        }
        // Start scrolling: 6 consecutive 20 KB frames at 16 ms intervals (120 KB < 2x BDP at 8 Mbps).
        for _ in 0..6 {
            assert_eq!(
                pace.room(),
                Room::Yes,
                "idle rates must not throttle scroll"
            );
            number += 1;
            pace.sent(number, 20_000, 20_000, false, at);
            at += Duration::from_millis(16);
        }
    }

    /// `fps_for_rate` holds 60 fps down to 2.5 Mbit/s, ramps smoothly to 15 fps at <= 1 Mbit/s,
    /// and scales up to 240 fps at >= 24 Mbit/s.
    #[test]
    fn fps_curve_holds_sixty_fps_through_moderate_cuts_and_keeps_narrow_floor() {
        assert_eq!(fps_for_rate(500_000), 15);
        assert_eq!(fps_for_rate(1_000_000), 15);
        assert_eq!(fps_for_rate(2_000_000), 45);
        assert_eq!(fps_for_rate(2_500_000), 60);
        assert_eq!(fps_for_rate(4_000_000), 60);
        assert_eq!(fps_for_rate(6_000_000), 60);
        assert_eq!(fps_for_rate(8_000_000), 80);
        assert_eq!(fps_for_rate(24_000_000), 240);
    }

    /// Back-to-back burst frames on a healthy path at `self.rate` do not falsely trip `QUEUE_HIGH`
    /// from their cumulative wire serialization time, and `handed_off` excludes outbox drain delay.
    #[test]
    fn healthy_burst_wire_time_and_outbox_drain_do_not_inflate_queue() {
        let start = Instant::now();
        let mut pace = Pace::new(None);
        // Seed 20 ms base RTT.
        pace.sent(1, 2_000, 2_000, false, start);
        pace.shown(1, start + Duration::from_millis(20));

        // Frame 2 queued at t=100ms, drained outbox at t=160ms, shown at t=190ms (30ms network RTT,
        // 10ms wire time at 8 Mbps -> 0 ms queue, NOT 60 ms queue).
        let t2 = start + Duration::from_millis(100);
        pace.sent(2, 10_000, 10_000, false, t2);
        pace.handed_off(2, t2 + Duration::from_millis(60));
        pace.shown(2, t2 + Duration::from_millis(90));
        assert!(
            pace.queue < nanos(QUEUE_LOW),
            "outbox drain must not inflate queue: {}",
            pace.queue
        );

        // 3 back-to-back 35 KB frames (35 ms wire each at 8 Mbps = 1 MB/s) sent 16 ms apart.
        let base = start + Duration::from_millis(300);
        for i in 0..3u32 {
            let sent = base + Duration::from_millis(u64::from(i) * 16);
            pace.sent(3 + i, 35_000, 35_000, false, sent);
        }
        // Wire finishes at base + 105 ms; shown at base + 105 ms + 20 ms RTT = base + 125 ms.
        // Frame 5 waited 125 - 32 = 93 ms, of which 73 ms is cumulative wire serialization.
        pace.shown(5, base + Duration::from_millis(125));
        assert!(
            pace.queue < nanos(QUEUE_LOW),
            "burst serialization must not read as congestion: {}",
            pace.queue
        );
    }

    /// When a pipelined frame sits in `Outbox` behind a prior frame, `handed_off` shifts `sent_at`
    /// forward and trims `wire` by the same shift (down to `own_wire`) so real network queue is
    /// never double-subtracted or masked.
    #[test]
    fn pipelined_handed_off_does_not_mask_real_network_queue() {
        let start = Instant::now();
        let mut pace = Pace::new(None);
        // Seed 20 ms base RTT.
        pace.sent(1, 2_000, 2_000, false, start);
        pace.shown(1, start + Duration::from_millis(20));

        // Repeat 8 pipelined pairs under a real 60 ms network queue: without trimming `wire` on
        // `handed_off`, each Frame B's stale 64 ms `wire` would mask 34 ms of real queue (leaving
        // each sample at 26 ms, so the EWMA could never cross `QUEUE_HIGH = 40 ms` or cut rate).
        let mut number = 1u32;
        let mut peak_queue = 0i128;
        for round in 0..8u64 {
            let t = start + Duration::from_millis(100 + round * 300);
            number += 1;
            pace.sent(number, 50_000, 50_000, false, t);
            pace.handed_off(number, t);

            number += 1;
            pace.sent(number, 30_000, 30_000, false, t + Duration::from_millis(16));
            pace.handed_off(number, t + Duration::from_millis(50));

            // Shown at handoff (50 ms) + base RTT (20 ms) + own wire (30 ms) + real queue (60 ms).
            pace.shown(number, t + Duration::from_millis(160));
            peak_queue = peak_queue.max(pace.queue);
        }
        assert!(
            peak_queue > nanos(QUEUE_HIGH),
            "real congestion behind a pipelined frame must cross QUEUE_HIGH: peak {peak_queue} ns"
        );
        assert!(
            pace.rate().bits_per_second < START_RATE,
            "real congestion behind a pipelined frame must cut rate (stayed {})",
            pace.rate().bits_per_second
        );
    }

    /// On short-RTT (`< 60 ms`) proxied TCP, once `busy_rates` is populated, `window()` tightens
    /// from `2x` to `1.5x` BDP to curb proxy bufferbloat; on high-RTT (`>= 60 ms`) proxied links
    /// it restores `2x` BDP gain so WAN jitter does not starve the window.
    #[test]
    fn proxied_tcp_tightens_busy_window_gain_to_one_point_five_bdp() {
        let start = Instant::now();
        let mut proxied = Pace::new_for_route(None, true);
        let mut direct = Pace::new_for_route(None, false);
        for pace in [&mut proxied, &mut direct] {
            // Send 3 busy frames at 40 ms RTT (`30 KB >= target_bdp/2 = 20 KB`) so `busy_rates`
            // populates.
            for i in 1..=3u32 {
                pace.sent(i, 10_000, 10_000, false, start);
            }
            pace.shown(3, start + Duration::from_millis(40));
        }
        let w_proxied = proxied.window().expect("proxied window");
        let w_direct = direct.window().expect("direct window");
        assert_eq!(w_proxied * 4, w_direct * 3, "{w_proxied} vs {w_direct}");

        // At >= 60 ms RTT (e.g. 100 ms WAN), proxied TCP restores 2x BDP gain.
        let mut wan_proxied = Pace::new_for_route(None, true);
        let mut wan_direct = Pace::new_for_route(None, false);
        for pace in [&mut wan_proxied, &mut wan_direct] {
            for i in 1..=3u32 {
                pace.sent(i, 30_000, 30_000, false, start);
            }
            pace.shown(3, start + Duration::from_millis(100));
        }
        assert_eq!(
            wan_proxied.window().expect("wan proxied window"),
            wan_direct.window().expect("wan direct window")
        );
    }

    /// On proxied TCP, low-bandwidth / short-RTT sessions cap in-flight frames at 4–6 frames and
    /// halve the short-RTT `byte_window()` floor to 125 ms so tiny deltas cannot burst in
    /// fast-forward, while high-RTT 60 fps sessions still reach `MOST_UNSHOWN`.
    #[test]
    fn proxied_tcp_caps_low_bandwidth_frame_window_and_short_rtt_byte_window() {
        let start = Instant::now();
        let mut proxied = Pace::new_for_route(None, true);
        let mut direct = Pace::new_for_route(None, false);
        for pace in [&mut proxied, &mut direct] {
            pace.sent(1, 5_000, 5_000, false, start);
            pace.shown(1, start + Duration::from_millis(40));
        }
        // Short-RTT byte window floor: 125 ms proxied vs 250 ms direct.
        assert_eq!(proxied.byte_window() * 2, direct.byte_window());
        // Low-bandwidth 1.5 Mbit/s (30 fps) at 40 ms RTT -> 4 frames (not 15).
        proxied.rate = 1_500_000;
        assert_eq!(proxied.most_unshown(), 4);
        assert_eq!(direct.most_unshown(), MOST_UNSHOWN);
        // 1.5 Mbit/s (30 fps) at 120 ms RTT -> ceil(1.5 * 0.12 * 30) = 6 frames.
        let mut mid = Pace::new_for_route(None, true);
        mid.rate = 1_500_000;
        mid.sent(1, 5_000, 5_000, false, start);
        mid.shown(1, start + Duration::from_millis(120));
        assert_eq!(mid.most_unshown(), 6);
        // High-RTT 8 Mbit/s (60 fps) at 200 ms RTT still reaches MOST_UNSHOWN (15).
        let mut wide = Pace::new_for_route(None, true);
        wide.sent(1, 5_000, 5_000, false, start);
        wide.shown(1, start + Duration::from_millis(200));
        assert_eq!(wide.most_unshown(), MOST_UNSHOWN);
    }

    /// Uncongested Starlink/WAN jitter (40 ms avg, 17–35 ms spread, periodic 69 ms spikes) must
    /// neither false-trip queue cuts nor lock out calm AV1 recovery back to full resolution, and
    /// idle cursor traffic at 120 ms RTT must not pollute `busy_rates` into `Room::Window` stalls.
    #[test]
    fn starlink_jitter_spikes_and_calm_av1_never_trap_at_tier_zero() {
        use super::super::summary::{held_by, Wait};

        let start = Instant::now();
        let mut pace = Pace::new_for_route(None, true);
        assert_eq!(
            pace.rate().max_qp,
            36,
            "uncongested Auto at START_RATE uses sharp QP 36"
        );

        // Realistic Starlink + Cloudflare uncongested RTT profile: 23 ms Starlink min + 60 ms
        // relay base = 83 ms floor, typical 17–35 ms spread (100–118 ms), periodic 69 ms Starlink
        // spikes (129 ms = +46 ms above min). Run 8 seconds of calm 0.2 Mbps AV1 desktop updates.
        let rtts_ms: [u64; 16] = [
            83, 102, 114, 96, 118, 89, 108, 129, 129, 98, 115, 91, 107, 118, 94, 105,
        ];
        let mut at = start;
        let mut due: VecDeque<(u32, Instant)> = VecDeque::new();
        let mut last_due = start;
        let mut number = 0u32;
        while at < start + Duration::from_secs(8) {
            while let Some(&(frame, when)) = due.front() {
                if when > at {
                    break;
                }
                due.pop_front();
                pace.shown(frame, when);
            }
            pace.advance(at);
            let room = pace.room();
            let held = held_by(false, false, room, false);
            pace.turn(at, held.is_some_and(Wait::is_path));
            if room == Room::Yes {
                number += 1;
                // 2 KB cursor/UI deltas at 30 fps (~480 kbps, well below 8 Mbps).
                pace.sent(number, 2_000, 2_000, false, at);
                let rtt = Duration::from_millis(rtts_ms[(number as usize) % rtts_ms.len()]);
                last_due = (at + rtt).max(last_due);
                due.push_back((number, last_due));
            }
            at += Duration::from_millis(33);
        }
        assert!(
            pace.rate().bits_per_second >= START_RATE,
            "uncongested Starlink jitter + 69 ms spikes must not cut rate (got {})",
            pace.rate().bits_per_second
        );

        // Scroll burst immediately after idle cursor traffic at 100+ ms RTT must not slam into
        // `Room::Window` because tiny cursor frames must not pollute `busy_rates`.
        while let Some((frame, when)) = due.pop_front() {
            at = at.max(when);
            pace.shown(frame, at);
        }
        for _ in 0..5 {
            assert_eq!(
                pace.room(),
                Room::Yes,
                "idle cursor frames at 100+ ms RTT must not stall scroll burst"
            );
            number += 1;
            pace.sent(number, 20_000, 20_000, false, at);
            at += Duration::from_millis(16);
        }
        while let Some((frame, when)) = due.pop_front() {
            at = at.max(when);
            pace.shown(frame, at);
        }
        pace.shown(number, at + Duration::from_millis(100));
        at += Duration::from_millis(100);

        // Even if a transient previously crushed rate to Tier 0 (1 Mbps), a calm ~0.2 Mbps AV1
        // desktop under Starlink jitter must recover back above Tier 3 full-res (6.875 Mbps) and
        // toward START_RATE instead of staying trapped at 1280x720 forever.
        pace.adapt_startup(1_000_000, at);
        assert_eq!(pace.rate().max_qp, 44, "constrained <4 Mbps uses QP 44");
        let recover_end = at + Duration::from_secs(20);
        while at < recover_end {
            number += 1;
            // ~0.2 Mbps calm AV1 stream (2.5 KB every 100 ms).
            pace.sent(number, 2_500, 2_500, false, at);
            let rtt = Duration::from_millis(rtts_ms[(number as usize) % rtts_ms.len()]);
            pace.shown(number, at + rtt);
            at += Duration::from_millis(100);
        }
        assert!(
            pace.rate().bits_per_second >= 6_875_000,
            "calm 0.2 Mbps AV1 desktop must recover out of Tier 0 under Starlink jitter (stuck at {})",
            pace.rate().bits_per_second
        );
        assert_eq!(
            pace.rate().max_qp,
            36,
            "recovered uncongested rate restores QP 36"
        );
    }

    /// Entering Manual mode lifts a crushed Auto bitrate (respecting any explicit Manual cap),
    /// clears stale queue/busy history, and `most_unshown_for_fps` / `room_for_fps` honor Manual
    /// 60 fps instead of capping to Auto's low-rate 15 fps floor (4 frames).
    #[test]
    fn manual_lift_recovers_crushed_rate_and_frame_window_respects_manual_fps() {
        let start = Instant::now();
        let mut pace = Pace::new_for_route(None, true);
        // Simulate 120 ms proxied RTT and crushed 1 Mbps rate (`fps_for_rate == 15`).
        pace.sent(1, 5_000, 5_000, false, start);
        pace.shown(1, start + Duration::from_millis(120));
        pace.adapt_startup(1_000_000, start + Duration::from_millis(120));
        pace.queue = nanos(Duration::from_millis(60));
        assert_eq!(pace.rate().bits_per_second, 1_000_000);
        assert_eq!(pace.most_unshown(), PROXIED_MIN_FRAME_WINDOW);
        // Manual 60 fps at 120 ms RTT needs ceil(1.5 * 0.12 * 60) = 11 frames, not 4.
        assert_eq!(pace.most_unshown_for_fps(60), 11);

        // Lifting for Manual (balanced -> START_RATE) restores 8 Mbps and clears stale queue.
        let now = start + Duration::from_millis(200);
        pace.lift_for_manual(START_RATE, now);
        assert_eq!(pace.rate().bits_per_second, START_RATE);
        assert_eq!(pace.queue, 0);
        assert!(pace.lowered_at.is_none());

        // Lifting for Native/SharpText (`priority >= 3`) reaches 12 Mbps when uncapped, and
        // respects an explicit lower user cap when set.
        pace.lift_for_manual(MANUAL_HIGH_PRIORITY_RATE, now);
        assert_eq!(pace.rate().bits_per_second, MANUAL_HIGH_PRIORITY_RATE);

        pace.limit(4_000, now);
        assert_eq!(pace.rate().bits_per_second, 4_000_000);
        pace.lift_for_manual(MANUAL_HIGH_PRIORITY_RATE, now);
        assert_eq!(pace.rate().bits_per_second, 4_000_000);

        // Verify `room_for_fps(60)` actually admits > 4 frames in flight at 120 ms RTT even if
        // `pace.rate()` is later constrained.
        pace.limit(1_000, now);
        for i in 2..=7u32 {
            assert_eq!(
                pace.room_for_fps(60),
                Room::Yes,
                "Manual 60 fps frame {i} must not hit Room::Most at 4 frames"
            );
            pace.sent(i, 2_000, 2_000, false, now);
        }
    }
}
