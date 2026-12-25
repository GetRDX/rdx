//! The viewer's adaptive buffer (§6.1, §6.2), on the output callback's side of the queue:
//! sequence accounting, the jitter window and its target, slips, burst and late drops,
//! RESET and PAUSE, and concealment of at most
//! [`AUDIO_CONCEAL_MAX_MS`](crate::AUDIO_CONCEAL_MAX_MS) before silence. Everything it
//! needs is allocated in [`Buffer::new`]; a render takes no lock, allocates and frees
//! nothing and never waits.
//!
//! The level. Each device call stamps its output time; the viewer's clock less a lead
//! learnt from arrivals gives when the call happens. The level is how much later than its
//! frame's smallest transit the end of the call's output is played:
//! `call − call's length − capture of the sample at the playout point − smallest transit`,
//! on the same scale as the jitter d, so a frame whose d is at most the level arrives before
//! a call needs it. It does not see when packets bunch, only the playout's delay, so it is
//! compared with the target directly:
//! - below the target, a 5 ms segment is repeated, at most once per 100 ms;
//! - above the target by more than 6 ms at every call for a second, a segment is removed,
//!   at most once per 100 ms;
//! - past the target by 60 ms, or with more than the target's most held (by default
//!   [`AUDIO_QUEUE_MAX_MS`](crate::AUDIO_QUEUE_MAX_MS)), the oldest
//!   frames are dropped down to the target at once;
//! - after the buffer ran dry or paused, playback starts again when starting with the first
//!   frame held would put the level at the target.
//!
//! Two stops are not underruns. A host that says it stopped (AUDIO_STATE off or paused,
//! [`Control::set_host_sending`]) drains as after PAUSE, also when no PAUSE packet came: one
//! concealed frame fades the sound out and silence follows. A device whose output time
//! jumps by more than the burst rule's 60 ms from where its last call ended changed or
//! stalled (a change of the default output, probe P5): the lead is learnt anew, the sound
//! that plays fades out over 5 ms (one concealed frame carries the fade when the frame is
//! nearly played) and starts over from silence at the target, as after a drain, with the
//! target kept. A move of more than a frame but at most 60 ms is a step of the device's
//! latency: the lead is learnt anew at once and the sound plays on.
//!
//! The decoder is made by the caller, off the device callback, and kept for the buffer's
//! life: RESET, an unmute and sound after silence reset it, which allocates nothing (probe
//! P2). Make and drop a `Buffer` off the callback.

pub(crate) mod slip;
mod store;
pub(crate) mod window;

use crate::body::AudioCodec;
use crate::codec::Decoder;
use crate::queue::{is_after, Consumer, QueuedFrame, QUEUE_FRAMES};
use crate::{
    AUDIO_CELLULAR_QUEUE_MAX_MS, AUDIO_CELLULAR_TARGET_MAX_MS, AUDIO_CONCEAL_MAX_MS,
    AUDIO_FRAME_MS, AUDIO_LOW_DATA_FRAME_MS, AUDIO_QUEUE_MAX_MS, AUDIO_TARGET_MAX_MS,
    AUDIO_TARGET_MIN_MS, AUDIO_TARGET_START_MS, FRAME_LEN, FRAME_SAMPLES, LOW_DATA_FRAME_LEN,
    LOW_DATA_FRAME_SAMPLES, SAMPLE_RATE,
};
use slip::Slip;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use store::{Store, STORE_FRAMES};
use window::{Lead, Window};

const FRAME_US: i64 = AUDIO_FRAME_MS as i64 * 1000;
const LOW_DATA_FRAME_US: i64 = AUDIO_LOW_DATA_FRAME_MS as i64 * 1000;
/// How long an underrun's raised target holds before decaying back to the live jitter window.
const RAISE_HOLD_US: i64 = 2_500_000;
/// An underrun raises the target by this much at once (§6.1).
const RAISE_US: i64 = 10_000;
/// The level above the target that removes a segment once it has lasted [`SECOND_PAIRS`].
const ABOVE_US: i64 = 6_000;
/// Larger excess above the target (> 1 device period) that drains promptly after [`DRAIN_HOLD_PAIRS`]
/// once a jitter spike collapses, without slipping on normal 6–11 ms startup quantization.
const FAST_DRAIN_ABOVE_US: i64 = 12_000;
/// The level above the target that drops frames at once.
const BURST_US: i64 = 60_000;
/// A device whose output time moves by more than this from where its last call ended has
/// changed its latency.
const STEP_US: i64 = FRAME_US;
const SECOND_PAIRS: u64 = SAMPLE_RATE as u64;
/// How long level must stay above `target + FAST_DRAIN_ABOVE_US` before removing a 5 ms segment (300 ms).
const DRAIN_HOLD_PAIRS: u64 = SECOND_PAIRS * 3 / 10;
/// Maximum downward target decay rate (45 ms/s), strictly below the 50 ms/s crossfaded slip
/// drain rate so a post-spike drop in p95 drains smoothly via slips without tripping `burst()`.
const TARGET_DECAY_US_PER_SEC: i64 = 45_000;
/// At most one slip per 100 ms.
const SLIP_GAP_PAIRS: u64 = SECOND_PAIRS / 10;
/// Volume and fades move over 5 ms.
const RAMP_PAIRS: usize = SAMPLE_RATE as usize / 200;
const FADE_STEP: f32 = 1.0 / RAMP_PAIRS as f32;
const NO_OFFSET: i64 = i64::MIN;

/// The buffer's target delay (§6.1): its floor, the value it starts at, its ceiling, and the
/// most audio held before the oldest is dropped, in milliseconds. Made only in that order and
/// with no more held than the buffer has room for, so every rule of the level holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlayoutTarget {
    min_ms: u32,
    start_ms: u32,
    max_ms: u32,
    queue_max_ms: u32,
}

impl PlayoutTarget {
    /// The target of these numbers, or None where they are out of order or hold more than
    /// the buffer's 32 frames.
    pub fn new(min_ms: u32, start_ms: u32, max_ms: u32, queue_max_ms: u32) -> Option<Self> {
        let room_ms = STORE_FRAMES * AUDIO_FRAME_MS;
        let is_kept = min_ms <= start_ms
            && start_ms <= max_ms
            && max_ms <= queue_max_ms
            && queue_max_ms <= room_ms;
        is_kept.then_some(Self {
            min_ms,
            start_ms,
            max_ms,
            queue_max_ms,
        })
    }

    /// High-jitter / cellular playout target: scales max delay up to 180 ms (queue 240 ms)
    /// to avoid 60 ms burst-drop loops on LTE/5G links.
    pub fn cellular() -> Self {
        Self {
            min_ms: 20,
            start_ms: 40,
            max_ms: AUDIO_CELLULAR_TARGET_MAX_MS,
            queue_max_ms: AUDIO_CELLULAR_QUEUE_MAX_MS,
        }
    }

    fn min_us(self) -> i64 {
        i64::from(self.min_ms) * 1000
    }

    fn start_us(self) -> i64 {
        i64::from(self.start_ms) * 1000
    }

    fn max_us(self) -> i64 {
        i64::from(self.max_ms) * 1000
    }

    fn held_max_us(self) -> i64 {
        i64::from(self.queue_max_ms) * 1000
    }
}

impl Default for PlayoutTarget {
    /// The spec's numbers: [`AUDIO_TARGET_MIN_MS`] and the constants beside it.
    fn default() -> Self {
        Self {
            min_ms: AUDIO_TARGET_MIN_MS,
            start_ms: AUDIO_TARGET_START_MS,
            max_ms: AUDIO_TARGET_MAX_MS,
            queue_max_ms: AUDIO_QUEUE_MAX_MS,
        }
    }
}

// The default fits the buffer's room, so `default` makes what `new` would.
const _: () = assert!(AUDIO_QUEUE_MAX_MS <= STORE_FRAMES * AUDIO_FRAME_MS);

/// The buffer's numbers since it was made, for the session's statistics (§7).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BufferStats {
    /// Primary frames that reached the buffer.
    pub received: u64,
    /// Places played without their frame (concealed or silent).
    pub lost: u64,
    /// Frames played from the redundant copy in the next packet.
    pub recovered: u64,
    /// Frames that came after their place was played.
    pub late: u64,
    pub concealed_ms: u64,
    pub underruns: u64,
    pub slips: u64,
    pub target_delay_us: u32,
    /// The level at the newest call.
    pub current_delay_us: u32,
    /// Frames held and dropped: by the burst rule, or when a new stream began.
    pub dropped: u64,
    /// Frames the decoder refused, each concealed as a lost one.
    pub rejected: u64,
    /// The newest call's output time (viewer clock) less the capture time (host clock) of
    /// its first sample, while sound plays: capture to playout before the clocks' offset.
    pub output_minus_capture_us: Option<i64>,
}

/// What the session's other threads share with the buffer: mute and volume in, the
/// statistics out. Cloning it allocates nothing.
#[derive(Clone)]
pub struct Control {
    shared: Arc<Shared>,
}

impl Control {
    /// Muted, the buffer outputs zeros from its next call and decodes nothing, while it goes
    /// on taking and counting frames; unmuting resets the decoder and fades in (§6.4).
    pub fn set_muted(&self, muted: bool) {
        self.shared.muted.store(muted, Ordering::Relaxed);
    }

    /// A linear gain of 0 to 1 (outside it, the nearest end; not a number, 0), reached with
    /// a 5 ms ramp from the next call (§6.4).
    pub fn set_volume(&self, volume: f32) {
        let volume = if volume.is_nan() {
            0.0
        } else {
            volume.clamp(0.0, 1.0)
        };
        self.shared
            .volume_bits
            .store(volume.to_bits(), Ordering::Relaxed);
    }

    /// The host's word on its sound (AUDIO_STATE, §5.5 and §5.6): false while it says it
    /// is off or paused. A buffer that runs dry then drains to silence as after PAUSE,
    /// without an underrun, whether or not a PAUSE packet arrived. Sending until told
    /// otherwise.
    pub fn set_host_sending(&self, is_sending: bool) {
        self.shared
            .is_host_sending
            .store(is_sending, Ordering::Relaxed);
    }

    pub fn stats(&self) -> BufferStats {
        self.shared.load()
    }
}

struct Shared {
    muted: AtomicBool,
    is_host_sending: AtomicBool,
    volume_bits: AtomicU32,
    received: AtomicU64,
    lost: AtomicU64,
    recovered: AtomicU64,
    late: AtomicU64,
    concealed_ms: AtomicU64,
    underruns: AtomicU64,
    slips: AtomicU64,
    target_delay_us: AtomicU32,
    current_delay_us: AtomicU32,
    dropped: AtomicU64,
    rejected: AtomicU64,
    output_minus_capture_us: AtomicI64,
}

impl Shared {
    fn new() -> Self {
        Self {
            muted: AtomicBool::new(false),
            is_host_sending: AtomicBool::new(true),
            volume_bits: AtomicU32::new(1.0f32.to_bits()),
            received: AtomicU64::new(0),
            lost: AtomicU64::new(0),
            recovered: AtomicU64::new(0),
            late: AtomicU64::new(0),
            concealed_ms: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
            slips: AtomicU64::new(0),
            target_delay_us: AtomicU32::new(0),
            current_delay_us: AtomicU32::new(0),
            dropped: AtomicU64::new(0),
            rejected: AtomicU64::new(0),
            output_minus_capture_us: AtomicI64::new(NO_OFFSET),
        }
    }

    fn store(&self, stats: &BufferStats) {
        let relaxed = Ordering::Relaxed;
        self.received.store(stats.received, relaxed);
        self.lost.store(stats.lost, relaxed);
        self.recovered.store(stats.recovered, relaxed);
        self.late.store(stats.late, relaxed);
        self.concealed_ms.store(stats.concealed_ms, relaxed);
        self.underruns.store(stats.underruns, relaxed);
        self.slips.store(stats.slips, relaxed);
        self.target_delay_us.store(stats.target_delay_us, relaxed);
        self.current_delay_us.store(stats.current_delay_us, relaxed);
        self.dropped.store(stats.dropped, relaxed);
        self.rejected.store(stats.rejected, relaxed);
        let offset = stats.output_minus_capture_us.unwrap_or(NO_OFFSET);
        self.output_minus_capture_us.store(offset, relaxed);
    }

    fn load(&self) -> BufferStats {
        let relaxed = Ordering::Relaxed;
        let offset = self.output_minus_capture_us.load(relaxed);
        BufferStats {
            received: self.received.load(relaxed),
            lost: self.lost.load(relaxed),
            recovered: self.recovered.load(relaxed),
            late: self.late.load(relaxed),
            concealed_ms: self.concealed_ms.load(relaxed),
            underruns: self.underruns.load(relaxed),
            slips: self.slips.load(relaxed),
            target_delay_us: self.target_delay_us.load(relaxed),
            current_delay_us: self.current_delay_us.load(relaxed),
            dropped: self.dropped.load(relaxed),
            rejected: self.rejected.load(relaxed),
            output_minus_capture_us: (offset != NO_OFFSET).then_some(offset),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Nothing plays: the buffer conceals what it can, then plays silence, until starting
    /// would put the level at the target.
    Waiting,
    Playing,
}

/// The newest seq of the stream and the latest capture time in it.
#[derive(Clone, Copy)]
struct Stream {
    newest: u32,
    capture_us: i64,
}

/// The samples being played: a decoded, concealed or silent frame, perhaps slipped.
struct Pcm {
    samples: [f32; 2 * slip::LONGEST],
    /// Frames of two samples, and how many were played.
    len: usize,
    played: usize,
    capture_us: i64,
    /// Capture duration represented by this frame (10 ms or 20 ms), preserved across slips.
    span_us: i64,
}

impl Pcm {
    /// The capture time of the next sample: a slipped frame still spans its full capture duration.
    fn next_capture_us(&self) -> i64 {
        match self.len {
            0 => self.capture_us,
            len => self
                .capture_us
                .saturating_add(self.played as i64 * self.span_us / len as i64),
        }
    }

    fn remaining_us(&self) -> i64 {
        pairs_us(self.len - self.played)
    }
}

fn pairs_us(pairs: usize) -> i64 {
    pairs as i64 * 1_000_000 / i64::from(SAMPLE_RATE)
}

/// One session's buffer.
pub struct Buffer {
    consumer: Consumer,
    decoder: Decoder,
    target: PlayoutTarget,
    shared: Arc<Shared>,
    store: Box<Store>,
    window: Box<Window>,
    lead: Lead,
    pcm: Box<Pcm>,
    decoded: Box<[f32; FRAME_SAMPLES]>,
    decoded_20ms: Box<[f32; LOW_DATA_FRAME_SAMPLES]>,
    frame_codec: AudioCodec,
    mode: Mode,
    stream: Option<Stream>,
    /// The next place to play.
    next: u32,
    /// A place of this stream has been played.
    is_started: bool,
    /// Silence was played since the last decoded frame: the next one resets the decoder
    /// and fades in.
    is_silent: bool,
    concealed_ms_run: u32,
    last_was_pause: bool,
    /// A jump of the device's timeline stopped sound that plays: the restart waits until its
    /// fade-out has ended.
    is_fading_out_after_jump: bool,
    fade: f32,
    fade_target: f32,
    /// A burst skip happened while playing: the next decoded frame crossfades from the last
    /// pre-skip sample over [`RAMP_PAIRS`] (5 ms) so the jump does not click.
    burst_skipped: bool,
    last_pcm: [f32; 2],
    crossfade_from: [f32; 2],
    crossfade_left: usize,
    volume: f32,
    volume_target: f32,
    volume_step: f32,
    volume_left: usize,
    /// Output frames played since the buffer was made: the clock of the slip rules.
    clock: u64,
    /// Where the last call's output ended on the device's timeline.
    next_output_us: Option<i64>,
    /// The host's word, read at the start of each call.
    is_host_sending: bool,
    above_since: Option<u64>,
    above_fast_since: Option<u64>,
    last_slip: Option<u64>,
    pending: Option<Slip>,
    /// An underrun's raised target and the window time it lasts until.
    raise: Option<(i64, i64)>,
    /// Slew-limited target delay (instant rise, smooth downward decay at [`TARGET_DECAY_US_PER_SEC`]).
    smoothed_target_us: i64,
    stats: BufferStats,
}

impl Buffer {
    pub fn new(consumer: Consumer, decoder: Decoder, target: PlayoutTarget) -> Self {
        Self {
            consumer,
            decoder,
            target,
            shared: Arc::new(Shared::new()),
            store: Store::new(),
            window: Window::new(),
            lead: Lead::new(),
            pcm: Box::new(Pcm {
                samples: [0.0; 2 * slip::LONGEST],
                len: 0,
                played: 0,
                capture_us: 0,
                span_us: FRAME_US,
            }),
            decoded: Box::new([0.0; FRAME_SAMPLES]),
            decoded_20ms: Box::new([0.0; LOW_DATA_FRAME_SAMPLES]),
            frame_codec: AudioCodec::Opus10ms,
            mode: Mode::Waiting,
            stream: None,
            next: 0,
            is_started: false,
            is_silent: true,
            concealed_ms_run: 0,
            last_was_pause: false,
            is_fading_out_after_jump: false,
            fade: 0.0,
            fade_target: 0.0,
            burst_skipped: false,
            last_pcm: [0.0, 0.0],
            crossfade_from: [0.0, 0.0],
            crossfade_left: 0,
            volume: 1.0,
            volume_target: 1.0,
            volume_step: 0.0,
            volume_left: 0,
            clock: 0,
            next_output_us: None,
            is_host_sending: true,
            above_since: None,
            above_fast_since: None,
            last_slip: None,
            pending: None,
            raise: None,
            smoothed_target_us: target.start_us(),
            stats: BufferStats::default(),
        }
    }

    /// The handle for mute, volume and the statistics.
    pub fn control(&self) -> Control {
        Control {
            shared: Arc::clone(&self.shared),
        }
    }

    pub fn stats(&self) -> BufferStats {
        self.shared.load()
    }

    /// One device call: `out` is a whole number of frames of two samples, all of which are
    /// written.
    pub(crate) fn render_into(&mut self, out: &mut [f32], output_time_us: i64) {
        let is_muted = self.shared.muted.load(Ordering::Relaxed);
        let volume = f32::from_bits(self.shared.volume_bits.load(Ordering::Relaxed));
        self.is_host_sending = self.shared.is_host_sending.load(Ordering::Relaxed);
        self.follow_volume(volume);
        let pairs = out.as_chunks_mut::<2>().0;
        self.follow_device(output_time_us, pairs.len());
        self.lead.roll(self.clock);
        self.take_arrivals(output_time_us);
        self.window.refresh();
        self.plan(output_time_us, pairs.len());
        for pair in pairs {
            if self.pcm.played >= self.pcm.len {
                self.produce(is_muted);
            }
            let at = 2 * self.pcm.played;
            let (mut left, mut right) = (self.pcm.samples[at], self.pcm.samples[at + 1]);
            self.pcm.played += 1;
            if self.crossfade_left > 0 {
                let old_gain = (self.crossfade_left - 1) as f32 / RAMP_PAIRS as f32;
                let new_gain = 1.0 - old_gain;
                left = self.crossfade_from[0] * old_gain + left * new_gain;
                right = self.crossfade_from[1] * old_gain + right * new_gain;
                self.crossfade_left -= 1;
            }
            let gain = self.next_gain();
            *pair = if is_muted {
                self.last_pcm = [0.0, 0.0];
                [0.0, 0.0]
            } else {
                self.last_pcm = [left, right];
                [left * gain, right * gain]
            };
            self.clock += 1;
        }
        self.shared.store(&self.stats);
    }

    /// The device's timeline (probe P5: a change of the default output leaves about 336 ms
    /// without a call, and the new device has a latency of its own). A jump past
    /// [`BURST_US`] from where the last call ended means the plan no longer holds: what the
    /// queue refused while no call came leaves the place at the target empty, which playing
    /// on would take for an underrun, and the lead is the old device's, which a smallest gap
    /// over two seconds would keep for that long after a latency that grew. The lead is learnt
    /// anew, and sound that plays fades out and starts over at the target, as after a drain.
    /// The frame in hand plays on under the fade; if it ends first, one concealed frame
    /// carries the rest of it, as when the host stops without a PAUSE. The restart waits for
    /// the fade: a frame started at once would take the place of what is fading and cut it.
    /// A move of the output time by more than a frame but at most the burst rule's 60 ms is a
    /// step of the device's latency: only the lead is learnt anew, the sound plays on.
    fn follow_device(&mut self, output_time_us: i64, pairs: usize) {
        let expected = self.next_output_us;
        self.next_output_us = Some(output_time_us.saturating_add(pairs_us(pairs)));
        let Some(expected) = expected else {
            return;
        };
        let moved = output_time_us.abs_diff(expected);
        if moved <= STEP_US.unsigned_abs() {
            return;
        }
        // The lead is the smallest gap over two seconds: after a step it would count the old
        // latency, which is audio that is not held, until the old gaps are forgotten.
        self.lead = Lead::new();
        self.above_since = None;
        self.above_fast_since = None;
        if moved <= BURST_US.unsigned_abs() {
            return;
        }
        if self.mode != Mode::Playing {
            return;
        }
        self.mode = Mode::Waiting;
        self.burst_skipped = false;
        self.crossfade_left = 0;
        self.fade_target = 0.0;
        if self.fade > 0.0 {
            self.concealed_ms_run = self
                .concealed_ms_run
                .max(AUDIO_CONCEAL_MAX_MS.saturating_sub(self.current_frame_ms()));
            self.is_fading_out_after_jump = true;
        } else {
            // Nothing is audible (the tail of a PAUSE frame): the next sound starts anew.
            self.is_silent = true;
        }
    }

    /// At most a queue's worth per call, so a producer that never stops cannot hold the call.
    fn take_arrivals(&mut self, output_time_us: i64) {
        let mut newest_arrival: Option<i64> = None;
        for _ in 0..QUEUE_FRAMES {
            let Some(frame) = self.consumer.pop() else {
                break;
            };
            newest_arrival =
                Some(newest_arrival.map_or(frame.arrival_us, |at| at.max(frame.arrival_us)));
            self.ingest(&frame);
        }
        if let Some(arrival_us) = newest_arrival {
            self.lead.note(output_time_us.saturating_sub(arrival_us));
        }
    }

    fn ingest(&mut self, frame: &QueuedFrame) {
        // Each frame's jitter is that of the copy that came: a redundant one arrived with the
        // packet after its own.
        self.window.add(frame.arrival_us, frame.capture_us);
        if !frame.redundant {
            self.stats.received += 1;
        }
        let is_new_stream = self.stream.is_some_and(|stream| {
            !is_after(frame.seq, stream.newest) && frame.capture_us > stream.capture_us
        });
        if is_new_stream {
            self.begin_stream();
        }
        if self.stream.is_none() {
            self.next = frame.seq;
            self.is_started = false;
        } else if is_after(self.next, frame.seq) {
            // Before the next place: late, unless nothing of the stream was played yet and
            // the window can reach back to it.
            let reaches = self
                .store
                .last(self.next)
                .is_none_or(|last| last.wrapping_sub(frame.seq) < STORE_FRAMES);
            if self.is_started || !reaches {
                self.stats.late += 1;
                return;
            }
            self.next = frame.seq;
        }
        let ahead = frame.seq.wrapping_sub(self.next);
        if ahead >= STORE_FRAMES {
            self.skip(ahead - (STORE_FRAMES - 1));
        }
        let stream = self.stream.get_or_insert(Stream {
            newest: frame.seq,
            capture_us: frame.capture_us,
        });
        if is_after(frame.seq, stream.newest) {
            stream.newest = frame.seq;
        }
        stream.capture_us = stream.capture_us.max(frame.capture_us);
        self.store.put(frame);
    }

    /// The host counts anew (a new attempt): what is held of the old stream is dropped and
    /// the new one starts from silence.
    fn begin_stream(&mut self) {
        self.stats.dropped += self.store.clear();
        self.stream = None;
        self.is_started = false;
        self.mode = Mode::Waiting;
        self.is_silent = true;
        self.burst_skipped = false;
        self.crossfade_left = 0;
        self.last_pcm = [0.0, 0.0];
        self.last_was_pause = false;
        self.above_since = None;
        self.above_fast_since = None;
        self.smoothed_target_us = self.raw_target_us();
    }

    /// Passes over the next `count` places: frames held there are dropped, places without
    /// one are lost.
    fn skip(&mut self, count: u32) {
        if count > 0 && self.mode == Mode::Playing && !self.is_silent {
            self.burst_skipped = true;
        }
        let skipped = self.store.skip(self.next, count);
        self.stats.dropped += skipped.held;
        if self.is_started {
            self.stats.lost += skipped.missing;
        }
        self.next = self.next.wrapping_add(count);
    }

    fn raw_target_us(&self) -> i64 {
        let now = self.window.now_us();
        let raised = match self.raise {
            Some((value, until)) if now.is_some_and(|now| now < until) => value,
            _ => 0,
        };
        self.window
            .wanted_us(self.target.start_us())
            .max(raised)
            .clamp(self.target.min_us(), self.target.max_us())
    }

    /// Updates the playout target: rises immediately on jitter spikes, decays smoothly at
    /// [`TARGET_DECAY_US_PER_SEC`] (45 ms/s < 50 ms/s slip rate) so post-spike collapse drains
    /// via crossfaded 5 ms slips instead of tripping `burst()` hard frame drops.
    fn update_target(&mut self, pairs: usize) -> i64 {
        let raw = self.raw_target_us();
        if raw >= self.smoothed_target_us {
            self.smoothed_target_us = raw;
        } else {
            let max_drop = (pairs as i64 * TARGET_DECAY_US_PER_SEC) / i64::from(SAMPLE_RATE);
            self.smoothed_target_us = self
                .smoothed_target_us
                .saturating_sub(max_drop.max(1))
                .max(raw);
        }
        self.smoothed_target_us
    }

    fn current_frame_ms(&self) -> u32 {
        match self.frame_codec {
            AudioCodec::Opus10ms => AUDIO_FRAME_MS,
            AudioCodec::Opus20ms => AUDIO_LOW_DATA_FRAME_MS,
        }
    }

    fn current_frame_us(&self) -> i64 {
        i64::from(self.current_frame_ms()) * 1000
    }

    fn raise_target(&mut self) {
        if let Some(now) = self.window.now_us() {
            let value = self
                .smoothed_target_us
                .max(self.raw_target_us())
                .saturating_add(RAISE_US)
                .clamp(self.target.min_us(), self.target.max_us());
            self.smoothed_target_us = value;
            self.raise = Some((value, now.saturating_add(RAISE_HOLD_US)));
        }
    }

    /// At the start of a call: the target, the level, the burst rule, a restart, and the
    /// slip the call's next decoded frame takes.
    fn plan(&mut self, output_time_us: i64, pairs: usize) {
        self.pending = None;
        self.stats.output_minus_capture_us = None;
        let target = self.update_target(pairs);
        self.stats.target_delay_us = clamp_u32(target);
        let (Some(min_transit), Some(lead)) = (self.window.min_transit_us(), self.lead.get())
        else {
            self.stats.current_delay_us = 0;
            return;
        };
        let call_end_us = output_time_us
            .saturating_sub(lead)
            .saturating_sub(pairs_us(pairs));
        let level_from = |capture_us: i64| {
            call_end_us
                .saturating_sub(capture_us)
                .saturating_sub(min_transit)
        };
        let level = match self.mode {
            Mode::Playing => {
                let frame_us = self.current_frame_us();
                let level = level_from(self.pcm.next_capture_us());
                let held = held_us(&self.store, self.next, frame_us) + self.pcm.remaining_us();
                let (drop, dropped_us) = burst(
                    &self.store,
                    self.next,
                    level,
                    held,
                    target,
                    self.target.held_max_us(),
                    frame_us,
                );
                self.skip(drop);
                let level = level.saturating_sub(dropped_us);
                self.plan_slip(level, target);
                level
            }
            Mode::Waiting => {
                self.above_since = None;
                self.above_fast_since = None;
                let Some(mut first) = self.store.first(self.next) else {
                    self.stats.current_delay_us = 0;
                    return;
                };
                let frame_us = self
                    .store
                    .get(first)
                    .map_or(FRAME_US, QueuedFrame::frame_us);
                let mut level = level_from(capture_of(&self.store, first));
                let held = held_us(&self.store, first, frame_us);
                let (drop, _) = burst(
                    &self.store,
                    first,
                    level,
                    held,
                    target,
                    self.target.held_max_us(),
                    frame_us,
                );
                if drop > 0 {
                    // The places before `first` held nothing, so each place is counted once:
                    // lost when nothing came for it, dropped when its frame did.
                    self.skip(first.wrapping_sub(self.next).wrapping_add(drop));
                    let Some(seq) = self.store.first(self.next) else {
                        self.stats.current_delay_us = 0;
                        return;
                    };
                    first = seq;
                    level = level_from(capture_of(&self.store, first));
                }
                let is_fading_out = self.is_fading_out_after_jump && self.fade > 0.0;
                if level >= target && !is_fading_out {
                    self.restart(first);
                }
                level
            }
        };
        self.stats.current_delay_us = clamp_u32(level);
        self.stats.output_minus_capture_us = (self.mode == Mode::Playing)
            .then(|| output_time_us.saturating_sub(self.pcm.next_capture_us()));
    }

    fn plan_slip(&mut self, level: i64, target: i64) {
        if level > target + ABOVE_US {
            self.above_since.get_or_insert(self.clock);
        } else {
            self.above_since = None;
        }
        if level > target + FAST_DRAIN_ABOVE_US {
            self.above_fast_since.get_or_insert(self.clock);
        } else {
            self.above_fast_since = None;
        }
        let may_slip = self
            .last_slip
            .is_none_or(|at| self.clock - at >= SLIP_GAP_PAIRS);
        let held_above = self
            .above_since
            .is_some_and(|since| self.clock - since >= SECOND_PAIRS)
            || self
                .above_fast_since
                .is_some_and(|since| self.clock - since >= DRAIN_HOLD_PAIRS);
        self.pending = match (may_slip, level < target, held_above) {
            (false, _, _) => None,
            (true, true, _) => Some(Slip::Repeat),
            (true, false, true) => Some(Slip::Remove),
            (true, false, false) => None,
        };
    }

    /// Plays from `first` on: places before it were lost. What the call was filling plays no
    /// further, so the frame starts at once.
    fn restart(&mut self, first: u32) {
        if self.is_started {
            self.stats.lost += u64::from(first.wrapping_sub(self.next));
        }
        let (codec, frame_us, frame_len, capture_us) = match self.store.get(first) {
            Some(frame) => (
                frame.codec,
                frame.frame_us(),
                match frame.codec {
                    AudioCodec::Opus10ms => FRAME_LEN,
                    AudioCodec::Opus20ms => LOW_DATA_FRAME_LEN,
                },
                frame.capture_us,
            ),
            None => (AudioCodec::Opus10ms, FRAME_US, FRAME_LEN, 0),
        };
        self.next = first;
        self.mode = Mode::Playing;
        self.frame_codec = codec;
        self.pcm.capture_us = capture_us.saturating_sub(frame_us);
        self.pcm.span_us = frame_us;
        self.pcm.len = frame_len;
        self.pcm.played = frame_len;
        self.above_since = None;
        self.above_fast_since = None;
        self.burst_skipped = false;
        self.crossfade_left = 0;
        if self.is_fading_out_after_jump {
            // The fade ended: the new frame starts from silence with a decoder of its own.
            self.is_fading_out_after_jump = false;
            self.is_silent = true;
        }
    }

    /// The next frame of samples.
    fn produce(&mut self, is_muted: bool) {
        let follows = self.pcm.capture_us.saturating_add(self.pcm.span_us);
        if self.mode == Mode::Waiting {
            self.conceal(is_muted, follows);
            return;
        }
        if let Some(frame) = self.store.take(self.next) {
            self.next = self.next.wrapping_add(1);
            self.is_started = true;
            self.decode(&frame, is_muted);
        } else if self.store.held() > 0 {
            if self.try_recover_20ms_fec(is_muted) {
                return;
            }
            self.stats.lost += 1;
            self.next = self.next.wrapping_add(1);
            self.is_started = true;
            self.conceal(is_muted, follows);
        } else if self.last_was_pause {
            // Drained after PAUSE: silence, and no underrun.
            self.mode = Mode::Waiting;
            self.is_silent = true;
            self.conceal(is_muted, follows);
        } else if !self.is_host_sending {
            // Drained after the host said it stopped, with no PAUSE to fade the last frame:
            // one concealed frame fades the sound out, and no underrun.
            self.mode = Mode::Waiting;
            self.concealed_ms_run = self
                .concealed_ms_run
                .max(AUDIO_CONCEAL_MAX_MS.saturating_sub(self.current_frame_ms()));
            self.conceal(is_muted, follows);
        } else {
            self.stats.underruns += 1;
            self.raise_target();
            self.mode = Mode::Waiting;
            self.conceal(is_muted, follows);
        }
    }

    /// When `self.next` is missing in 20 ms low-data mode and `self.next + 1` is already held
    /// (without `FLAG_RESET`), decodes the lost frame from the successor's Opus in-band LBRR FEC.
    fn try_recover_20ms_fec(&mut self, is_muted: bool) -> bool {
        if is_muted || self.is_silent {
            return false;
        }
        let Some(next) = self.store.get(self.next.wrapping_add(1)) else {
            return false;
        };
        if next.codec != AudioCodec::Opus20ms
            || next.flags.reset
            || !crate::codec::packet_has_lbrr(next.frame())
        {
            return false;
        }
        let recovered_capture_us = next.capture_us.saturating_sub(LOW_DATA_FRAME_US);
        if self
            .decoder
            .decode_20ms_fec(next.frame(), &mut self.decoded_20ms)
            .is_err()
        {
            return false;
        }
        let slip = self.pending.take();
        if std::mem::take(&mut self.burst_skipped) {
            self.crossfade_from = self.last_pcm;
            self.crossfade_left = RAMP_PAIRS;
        }
        self.frame_codec = AudioCodec::Opus20ms;
        self.next = self.next.wrapping_add(1);
        self.is_started = true;
        self.concealed_ms_run = 0;
        self.fade_target = 1.0;
        self.stats.recovered += 1;
        self.load_pcm(AudioCodec::Opus20ms, slip, recovered_capture_us);
        true
    }

    fn decode(&mut self, frame: &QueuedFrame, is_muted: bool) {
        let slip = self.pending.take();
        let had_burst_skip = std::mem::take(&mut self.burst_skipped);
        self.frame_codec = frame.codec;
        if is_muted {
            match frame.codec {
                AudioCodec::Opus10ms => self.decoded.fill(0.0),
                AudioCodec::Opus20ms => self.decoded_20ms.fill(0.0),
            }
            self.is_silent = true;
            self.crossfade_left = 0;
        } else {
            let was_silent = self.is_silent;
            let reset = if was_silent || frame.flags.reset {
                self.decoder.reset()
            } else {
                Ok(())
            };
            let decoded = reset.and_then(|()| match frame.codec {
                AudioCodec::Opus10ms => self.decoder.decode(Some(frame.frame()), &mut self.decoded),
                AudioCodec::Opus20ms => self
                    .decoder
                    .decode_20ms(Some(frame.frame()), &mut self.decoded_20ms),
            });
            if decoded.is_err() {
                // A lost frame: what the decoder left in `decoded` is never played.
                self.burst_skipped = had_burst_skip;
                self.stats.rejected += 1;
                self.conceal(is_muted, frame.capture_us);
                return;
            }
            if was_silent {
                self.fade = 0.0;
                self.crossfade_left = 0;
            } else if had_burst_skip {
                self.crossfade_from = self.last_pcm;
                self.crossfade_left = RAMP_PAIRS;
            }
            self.is_silent = false;
            self.concealed_ms_run = 0;
            // After PAUSE no packet follows until sound resumes: the drain fades out over this
            // frame instead of cutting the sound off.
            self.fade_target = if frame.flags.pause { 0.0 } else { 1.0 };
        }
        if frame.redundant {
            self.stats.recovered += 1;
        }
        self.last_was_pause = frame.flags.pause;
        self.load_pcm(frame.codec, slip, frame.capture_us);
    }

    /// Libopus's concealment for a place without a frame, at most
    /// [`AUDIO_CONCEAL_MAX_MS`] in a row and fading out over the last frame of it; then, or
    /// while muted, silence.
    fn conceal(&mut self, is_muted: bool, capture_us: i64) {
        let frame_ms = self.current_frame_ms();
        let fade_done = self.is_fading_out_after_jump && self.fade == 0.0;
        let may_conceal = !is_muted
            && !self.is_silent
            && !fade_done
            && self.concealed_ms_run < AUDIO_CONCEAL_MAX_MS;
        let concealed = may_conceal
            && match self.frame_codec {
                AudioCodec::Opus10ms => self.decoder.decode(None, &mut self.decoded).is_ok(),
                AudioCodec::Opus20ms => self
                    .decoder
                    .decode_20ms(None, &mut self.decoded_20ms)
                    .is_ok(),
            };
        if concealed {
            self.stats.concealed_ms += u64::from(frame_ms);
            self.concealed_ms_run = self.concealed_ms_run.saturating_add(frame_ms);
            if self.concealed_ms_run >= AUDIO_CONCEAL_MAX_MS {
                self.fade_target = 0.0;
                self.is_silent = true;
            }
        } else {
            match self.frame_codec {
                AudioCodec::Opus10ms => self.decoded.fill(0.0),
                AudioCodec::Opus20ms => self.decoded_20ms.fill(0.0),
            }
            self.is_silent = true;
        }
        self.load_pcm(self.frame_codec, None, capture_us);
    }

    fn load_pcm(&mut self, codec: AudioCodec, slip: Option<Slip>, capture_us: i64) {
        let (src, frame_len, span_us): (&[f32], usize, i64) = match codec {
            AudioCodec::Opus10ms => (&self.decoded[..], FRAME_LEN, FRAME_US),
            AudioCodec::Opus20ms => (
                &self.decoded_20ms[..],
                LOW_DATA_FRAME_LEN,
                LOW_DATA_FRAME_US,
            ),
        };
        self.pcm.len = match slip {
            None => {
                self.pcm.samples[..src.len()].copy_from_slice(src);
                frame_len
            }
            Some(slip) => slip::apply(slip, src, frame_len, &mut self.pcm.samples),
        };
        self.pcm.played = 0;
        self.pcm.capture_us = capture_us;
        self.pcm.span_us = span_us;
        if slip.is_some() {
            self.stats.slips += 1;
            self.last_slip = Some(self.clock);
        }
    }

    fn follow_volume(&mut self, volume: f32) {
        if volume != self.volume_target {
            self.volume_target = volume;
            self.volume_left = RAMP_PAIRS;
            self.volume_step = (volume - self.volume) / RAMP_PAIRS as f32;
        }
    }

    fn next_gain(&mut self) -> f32 {
        if self.volume_left > 0 {
            self.volume_left -= 1;
            self.volume = match self.volume_left {
                0 => self.volume_target,
                _ => self.volume + self.volume_step,
            };
        }
        self.fade = if self.fade < self.fade_target {
            (self.fade + FADE_STEP).min(self.fade_target)
        } else {
            (self.fade - FADE_STEP).max(self.fade_target)
        };
        self.volume * self.fade
    }
}

fn capture_of(store: &Store, seq: u32) -> i64 {
    store.get(seq).map_or(0, |frame| frame.capture_us)
}

/// The audio held from `from` to the newest frame, summing each queued frame's actual duration
/// (`frame_us()`) so mid-stream 10 ms <-> 20 ms codec switches never miscompute buffer fill.
fn held_us(store: &Store, from: u32, fallback_frame_us: i64) -> i64 {
    let Some(last) = store.last(from) else {
        return 0;
    };
    let count = last.wrapping_sub(from) + 1;
    let mut total = 0i64;
    let mut slot_us = fallback_frame_us;
    for offset in 0..count.min(STORE_FRAMES) {
        let seq = from.wrapping_add(offset);
        if let Some(frame) = store.get(seq) {
            slot_us = frame.frame_us();
        }
        total = total.saturating_add(slot_us);
    }
    total
}

/// Places to drop at once and their summed duration in µs: down to the target when the level
/// passes it by 60 ms, or down to `held_max` when more than `held_max` is held. Walks each
/// queued slot's actual `frame_us()` across 10 ms <-> 20 ms codec transitions.
fn burst(
    store: &Store,
    from: u32,
    level: i64,
    held: i64,
    target: i64,
    held_max: i64,
    fallback_frame_us: i64,
) -> (u32, i64) {
    let over = level.saturating_sub(target);
    let excess_held = held.saturating_sub(held_max);
    if over <= BURST_US && excess_held <= 0 {
        return (0, 0);
    }
    let mut drop = 0u32;
    let mut dropped_us = 0i64;
    let mut slot_us = fallback_frame_us;
    while drop < STORE_FRAMES {
        let seq = from.wrapping_add(drop);
        if let Some(frame) = store.get(seq) {
            slot_us = frame.frame_us();
        }
        let needs_for_limit = dropped_us < excess_held;
        let fits_for_target = over > 0 && dropped_us.saturating_add(slot_us) <= over;
        if !needs_for_limit && !fits_for_target {
            break;
        }
        dropped_us = dropped_us.saturating_add(slot_us);
        drop += 1;
    }
    (drop, dropped_us)
}

fn clamp_u32(value: i64) -> u32 {
    value.clamp(0, i64::from(u32::MAX)) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cellular_playout_target_fits_store_and_expands_headroom() {
        let lan = PlayoutTarget::default();
        let cell = PlayoutTarget::cellular();
        assert!(cell.max_ms > lan.max_ms);
        assert!(cell.queue_max_ms > lan.queue_max_ms);
        assert!(
            i64::from(cell.queue_max_ms) * 1_000 <= i64::from(STORE_FRAMES) * FRAME_US,
            "cellular queue cap must fit STORE_FRAMES ring"
        );
    }

    /// When a burst skip drops buffered frames while playing, the transition onto the post-skip
    /// frame crossfades over 5 ms (`RAMP_PAIRS`) instead of jumping abruptly.
    #[test]
    fn burst_skip_while_playing_crossfades_smoothly_over_five_milliseconds() {
        use crate::body::PRIMARY_MAX_LEN;
        use crate::codec::Encoder;
        use crate::queue::queue;
        use crate::{AudioBody, BodyPoint, Flags};

        let mut encoder = Encoder::new().expect("opus encoder");
        let decoder = Decoder::new().expect("opus decoder");
        let (mut producer, consumer) = queue();
        let mut buffer = Buffer::new(consumer, decoder, PlayoutTarget::default());

        // Encode 25 frames of a low-frequency 200 Hz sine wave (smooth), then 15 frames of an
        // inverted-phase high-amplitude tone so an un-crossfaded jump creates a huge click.
        let mut packets: Vec<(u32, i64, Vec<u8>)> = Vec::new();
        let mut encoded = [0u8; PRIMARY_MAX_LEN];
        for seq in 0..40u32 {
            let mut block = [0i16; FRAME_SAMPLES];
            let polarity = if seq < 15 { 1.0f32 } else { -1.0f32 };
            for pair in 0..FRAME_LEN {
                let t = (seq as usize * FRAME_LEN + pair) as f32 / SAMPLE_RATE as f32;
                let sample = (polarity
                    * 0.75
                    * (2.0 * std::f32::consts::PI * 200.0 * t).sin()
                    * i16::MAX as f32) as i16;
                block[pair * 2] = sample;
                block[pair * 2 + 1] = sample;
            }
            let len = encoder.encode(&block, &mut encoded).expect("encode");
            packets.push((seq, i64::from(seq) * FRAME_US, encoded[..len].to_vec()));
        }

        let flags = Flags {
            reset: false,
            pause: false,
            point: BodyPoint::Full,
        };
        let mut out = [0.0f32; FRAME_SAMPLES];

        // Start playback steadily on frames 0..8 (10 ms cadence, 40 ms lead -> Mode::Playing).
        for (seq, cap, bytes) in &packets[..8] {
            let body = AudioBody {
                seq: *seq,
                capture_us: *cap,
                flags,
                primary: bytes,
                redundant: &[],
            };
            producer.push_body(&body, *cap).unwrap();
            buffer.render_into(&mut out, *cap + 40_000);
        }
        assert_eq!(buffer.mode, Mode::Playing);
        assert_eq!(buffer.stats().dropped, 0);

        // Now deliver a large delayed burst (frames 8..28 arriving together) to force a burst skip
        // while `Mode::Playing`, and render the next frame across the skip boundary.
        let burst_arrival = 27 * FRAME_US;
        for (seq, cap, bytes) in &packets[8..28] {
            let body = AudioBody {
                seq: *seq,
                capture_us: *cap,
                flags,
                primary: bytes,
                redundant: &[],
            };
            producer.push_body(&body, burst_arrival).unwrap();
        }
        let mut prev_l = out[FRAME_SAMPLES - 2];
        let mut max_step = 0.0f32;
        for step in 0..3 {
            let out_time = (28 + step) * FRAME_US + 40_000;
            buffer.render_into(&mut out, out_time);
            for &[left, _] in out.as_chunks::<2>().0 {
                max_step = max_step.max((left - prev_l).abs());
                prev_l = left;
            }
        }
        assert!(
            buffer.stats().dropped > 0,
            "expected a burst skip while playing"
        );
        // Crossfade arms and runs to completion across the burst skip;
        // sample-to-sample step stays smooth (a raw polarity flip at 0.75 amplitude jumps ~1.5).
        assert!(
            max_step < 0.25,
            "un-crossfaded discontinuity detected across burst skip: max_step={max_step}"
        );
    }

    /// Negotiated 20 ms low-data mode recovers a dropped packet from the successor packet's Opus
    /// in-band LBRR FEC without counting a loss or falling back to concealment.
    #[test]
    fn low_data_20ms_recovers_dropped_packet_via_inband_lbrr_fec() {
        use crate::body::PRIMARY_MAX_LEN;
        use crate::codec::Encoder;
        use crate::queue::queue;
        use crate::{AudioBody, BodyPoint, Flags};

        let mut encoder = Encoder::new_low_data().expect("low-data opus encoder");
        encoder.set_packet_loss_perc(20).unwrap();
        let decoder = Decoder::new().expect("opus decoder");
        let (mut producer, consumer) = queue();
        let mut buffer = Buffer::new(consumer, decoder, PlayoutTarget::default());

        let mut encoded = [0u8; PRIMARY_MAX_LEN];
        let mut packets = Vec::new();
        for seq in 0..12u32 {
            let mut block = [0i16; LOW_DATA_FRAME_SAMPLES];
            for pair in 0..LOW_DATA_FRAME_LEN {
                let t = (seq as usize * LOW_DATA_FRAME_LEN + pair) as f32 / SAMPLE_RATE as f32;
                let sample =
                    (0.5 * (2.0 * std::f32::consts::PI * 440.0 * t).sin() * i16::MAX as f32) as i16;
                block[pair * 2] = sample;
                block[pair * 2 + 1] = sample;
            }
            let len = encoder
                .encode_20ms(&block, &mut encoded)
                .expect("encode 20ms");
            packets.push((
                seq,
                i64::from(seq) * LOW_DATA_FRAME_US,
                encoded[..len].to_vec(),
            ));
        }

        let flags = Flags {
            reset: false,
            pause: false,
            point: BodyPoint::Reduced,
        };
        let mut out = [0.0f32; FRAME_SAMPLES];
        // Feed packets 0..11 while dropping packet 5 (with 60 ms device lead so seq 6 is already
        // buffered when seq 5's playout turn arrives around seq 7).
        for &(seq, cap, ref bytes) in &packets {
            if seq != 5 {
                let body = AudioBody {
                    seq,
                    capture_us: cap,
                    flags: Flags {
                        reset: seq == 0,
                        ..flags
                    },
                    primary: bytes,
                    redundant: &[],
                };
                producer
                    .push_body_with_codec(&body, AudioCodec::Opus20ms, cap)
                    .unwrap();
            }
            for half in 0..2 {
                buffer.render_into(&mut out, cap + half * FRAME_US + 60_000);
            }
        }
        let stats = buffer.stats();
        assert!(
            crate::codec::packet_has_lbrr(&packets[6].2),
            "successor packet 6 must carry real SILK LBRR"
        );
        assert_eq!(
            stats.recovered, 1,
            "seq 5 must recover via LBRR FEC: {stats:?}"
        );
        assert_eq!(
            stats.lost, 0,
            "LBRR recovery must not count as lost: {stats:?}"
        );
        assert_eq!(
            stats.concealed_ms, 0,
            "LBRR recovery must not fall back to PLC: {stats:?}"
        );
    }

    /// H17: when a 20 ms successor packet carries NO SILK LBRR (e.g. `inband_fec = false` or
    /// CELT-only), `Buffer` MUST NOT credit `stats.recovered` or bypass PLC concealment; it must
    /// fall through to normal PLC (incrementing `lost` and `concealed_ms`).
    #[test]
    fn low_data_20ms_without_lbrr_falls_back_to_plc_not_recovered() {
        use crate::body::PRIMARY_MAX_LEN;
        use crate::queue::queue;
        use crate::{AudioBody, BodyPoint, Flags, AUDIO_LOW_DATA_BITRATE_BPS};

        let mut encoder =
            opus::Encoder::new(SAMPLE_RATE, opus::Channels::Stereo, opus::Application::Voip)
                .expect("opus encoder");
        encoder.set_vbr(true).unwrap();
        encoder.set_signal(opus::Signal::Voice).unwrap();
        encoder.set_bandwidth(opus::Bandwidth::Wideband).unwrap();
        encoder.set_inband_fec(false).unwrap();
        encoder.set_packet_loss_perc(20).unwrap();
        encoder.set_dtx(false).unwrap();
        encoder
            .set_bitrate(opus::Bitrate::Bits(AUDIO_LOW_DATA_BITRATE_BPS as i32))
            .unwrap();

        let decoder = Decoder::new().expect("opus decoder");
        let (mut producer, consumer) = queue();
        let mut buffer = Buffer::new(consumer, decoder, PlayoutTarget::default());

        let mut encoded = [0u8; PRIMARY_MAX_LEN];
        let mut packets = Vec::new();
        for seq in 0..12u32 {
            let mut block = [0i16; LOW_DATA_FRAME_SAMPLES];
            for pair in 0..LOW_DATA_FRAME_LEN {
                let t = (seq as usize * LOW_DATA_FRAME_LEN + pair) as f32 / SAMPLE_RATE as f32;
                let sample =
                    (0.5 * (2.0 * std::f32::consts::PI * 440.0 * t).sin() * i16::MAX as f32) as i16;
                block[pair * 2] = sample;
                block[pair * 2 + 1] = sample;
            }
            let len = encoder.encode(&block, &mut encoded).expect("encode 20ms");
            packets.push((
                seq,
                i64::from(seq) * LOW_DATA_FRAME_US,
                encoded[..len].to_vec(),
            ));
        }
        assert!(!crate::codec::packet_has_lbrr(&packets[6].2));

        let flags = Flags {
            reset: false,
            pause: false,
            point: BodyPoint::Reduced,
        };
        let mut out = [0.0f32; FRAME_SAMPLES];
        for &(seq, cap, ref bytes) in &packets {
            if seq != 5 {
                let body = AudioBody {
                    seq,
                    capture_us: cap,
                    flags: Flags {
                        reset: seq == 0,
                        ..flags
                    },
                    primary: bytes,
                    redundant: &[],
                };
                producer
                    .push_body_with_codec(&body, AudioCodec::Opus20ms, cap)
                    .unwrap();
            }
            for half in 0..2 {
                buffer.render_into(&mut out, cap + half * FRAME_US + 60_000);
            }
        }
        let stats = buffer.stats();
        assert_eq!(
            stats.recovered, 0,
            "packet without LBRR must NOT be credited as FEC recovery: {stats:?}"
        );
        assert_eq!(
            stats.lost, 1,
            "lost packet without LBRR successor must count as lost: {stats:?}"
        );
        assert_eq!(
            stats.concealed_ms,
            u64::from(AUDIO_LOW_DATA_FRAME_MS),
            "lost 20 ms packet without LBRR must fall through to 20 ms PLC: {stats:?}"
        );
    }

    /// M11: `held_us` and `burst` sum each queued frame's actual `frame_us()` instead of
    /// multiplying by uniform `current_frame_us()`, preventing 2x overestimation (spurious hard
    /// drops on 20 ms -> 10 ms switches) and 2x underestimation (on 10 ms -> 20 ms switches).
    #[test]
    fn mixed_10ms_and_20ms_codec_switch_computes_exact_held_and_burst() {
        let make_queued = |seq: u32, codec: AudioCodec| QueuedFrame {
            seq,
            codec,
            ..QueuedFrame::EMPTY
        };

        // 20 ms -> 10 ms: currently playing 20 ms frame (fallback 20 ms), 12 x 10 ms queued = 120 ms.
        let mut store_to_10 = Store::new();
        for seq in 10..22u32 {
            store_to_10.put(&make_queued(seq, AudioCodec::Opus10ms));
        }
        let held = held_us(&store_to_10, 10, LOW_DATA_FRAME_US);
        assert_eq!(held, 120_000, "12 x 10 ms frames hold 120 ms, not 240 ms");
        assert_eq!(
            burst(
                &store_to_10,
                10,
                40_000,
                held + 10_000,
                30_000,
                200_000,
                LOW_DATA_FRAME_US
            ),
            (0, 0),
            "20 ms -> 10 ms transition under held_max must not spuriously burst-drop"
        );

        // 10 ms -> 20 ms: currently playing 10 ms frame (fallback 10 ms), 12 x 20 ms queued = 240 ms.
        let mut store_to_20 = Store::new();
        for seq in 10..22u32 {
            store_to_20.put(&make_queued(seq, AudioCodec::Opus20ms));
        }
        let held = held_us(&store_to_20, 10, FRAME_US);
        assert_eq!(held, 240_000, "12 x 20 ms frames hold 240 ms, not 120 ms");
        assert_eq!(
            burst(&store_to_20, 10, 40_000, held, 30_000, 200_000, FRAME_US),
            (2, 40_000),
            "40 ms excess across 20 ms frames must drop exactly 2 frames (40 ms), not 0 or 4"
        );

        // Mixed boundary: 2 x 10 ms + 10 x 20 ms = 220 ms queued; 20 ms excess drops only the 2 x 10 ms frames.
        let mut store_mixed = Store::new();
        store_mixed.put(&make_queued(10, AudioCodec::Opus10ms));
        store_mixed.put(&make_queued(11, AudioCodec::Opus10ms));
        for seq in 12..22u32 {
            store_mixed.put(&make_queued(seq, AudioCodec::Opus20ms));
        }
        let held = held_us(&store_mixed, 10, FRAME_US);
        assert_eq!(held, 220_000);
        assert_eq!(
            burst(&store_mixed, 10, 40_000, held, 30_000, 200_000, FRAME_US),
            (2, 20_000)
        );
    }

    /// Dual-window jitter decay + 300 ms drain hold: after a brief 80 ms jitter burst ends, the
    /// target collapses back to the floor within ~3 s instead of staying pinned for 10 s, and
    /// playout delay drains back toward the target promptly via 5 ms slips.
    #[test]
    fn jitter_spike_decays_within_three_seconds_and_drains_promptly() {
        use crate::body::PRIMARY_MAX_LEN;
        use crate::codec::Encoder;
        use crate::queue::queue;
        use crate::{AudioBody, BodyPoint, Flags};

        let mut encoder = Encoder::new().expect("opus encoder");
        let decoder = Decoder::new().expect("opus decoder");
        let (mut producer, consumer) = queue();
        let mut buffer = Buffer::new(consumer, decoder, PlayoutTarget::default());

        let mut encoded = [0u8; PRIMARY_MAX_LEN];
        let mut block = [0i16; FRAME_SAMPLES];
        for pair in 0..FRAME_LEN {
            let s = (0.2
                * (2.0 * std::f32::consts::PI * 300.0 * pair as f32 / SAMPLE_RATE as f32).sin()
                * i16::MAX as f32) as i16;
            block[pair * 2] = s;
            block[pair * 2 + 1] = s;
        }
        let len = encoder.encode(&block, &mut encoded).unwrap();
        let bytes = encoded[..len].to_vec();
        let flags = Flags {
            reset: false,
            pause: false,
            point: BodyPoint::Full,
        };
        let mut out = [0.0f32; FRAME_SAMPLES];

        // Build causal arrival schedule: 0..1.5 s calm, 1.5..1.8 s +80 ms delay spike,
        // 1.8..6.3 s calm again.
        let mut arrivals: Vec<(i64, u32, i64)> = (0..630u32)
            .map(|seq| {
                let cap = i64::from(seq) * FRAME_US;
                let jitter = if (150..180).contains(&seq) { 80_000 } else { 0 };
                (cap + jitter, seq, cap)
            })
            .collect();
        arrivals.sort_by_key(|&(arrival, seq, _)| (arrival, seq));

        let mut cursor = 0usize;
        let mut peak_target = 0u32;
        let mut after_decay = BufferStats::default();
        for tick in 0..630i64 {
            let now = tick * FRAME_US;
            while cursor < arrivals.len() && arrivals[cursor].0 <= now {
                let (arrival, seq, cap) = arrivals[cursor];
                cursor += 1;
                let body = AudioBody {
                    seq,
                    capture_us: cap,
                    flags: Flags {
                        reset: seq == 0,
                        ..flags
                    },
                    primary: &bytes,
                    redundant: &[],
                };
                let _ = producer.push_body(&body, arrival);
            }
            buffer.render_into(&mut out, now + 10_000);
            let stats = buffer.stats();
            peak_target = peak_target.max(stats.target_delay_us);
            if tick == 610 {
                after_decay = stats;
            }
        }
        assert!(
            peak_target >= 75_000,
            "jitter spike should raise target above 75 ms, peaked at {peak_target} us"
        );
        assert_eq!(
            after_decay.target_delay_us,
            AUDIO_TARGET_MIN_MS * 1000,
            "target must decay back to floor well before legacy 10 s window, got {after_decay:?}"
        );
        assert_eq!(
            after_decay.dropped, 0,
            "slew-limited target decay must drain via slips without triggering burst hard drops: {after_decay:?}"
        );
        assert!(
            after_decay.slips > 0,
            "300 ms drain hold should actively slip playout delay back down: {after_decay:?}"
        );
    }
}
