//! Cadence for re-sending the latest desktop frame while the screen is still.
//!
//! Capture delivers nothing for an unchanged screen, so the encoder would keep
//! its first, coarse picture. Repeating the frame lets it refine text until
//! the picture converges.
//!
//! Every submission also passes libwebrtc's frame-rate limiter
//! (`FramerateController::ShouldDropFrame`), which drops a frame stamped before its
//! next slot. Captures carry ScreenCaptureKit presentation stamps and repeats carry
//! stamps derived from elapsed time, so a capture that lands just after a repeat used
//! to be stamped into the repeat's slot and dropped. Every stamp is therefore floored
//! one limiter interval after the previous one (see [`IdleRefresh::captured`]). The
//! encoder can still drop frames without telling the sender, and adaptation under
//! congestion can lower the limiter's rate below the floor's, so dropped frames are
//! retried shortly after and the first repeat after a change comes early.

use std::time::{Duration, Instant};

/// Repeat period right after a change, while the encoder is still refining.
const SETTLING_PERIOD: Duration = Duration::from_millis(200);
const SETTLING_WINDOW: Duration = Duration::from_secs(5);
/// Repeat period once settled; keeps late refinement and loss recovery alive.
const SETTLED_PERIOD: Duration = Duration::from_secs(1);
/// Delay before re-submitting a frame the native sender dropped; later than the
/// limiter's next slot at 60 fps and above. Retries are cheap because the source
/// adapter drops them before any pixel conversion.
pub const DROPPED_RETRY: Duration = Duration::from_millis(20);
/// Delay from a capture to its first repeat, which covers encoder-level drops.
pub const FIRST_REPEAT: Duration = Duration::from_millis(100);
/// Retries per captured frame before only the repeat cadence remains.
const MAX_RETRIES: u32 = 10;
/// The limiter rate assumed when the media library does not report its own.
pub const DEFAULT_LIMITER_FPS: u32 = 60;
const NANOS_PER_MICRO: i64 = 1000;
/// How far ahead of its real time a stamp may be floored. Two intervals leave room for
/// a capture whose presentation stamp lags up to one interval behind a repeat.
const MAX_LEAD_INTERVALS: i64 = 2;

/// libwebrtc's limiter interval for an integer frame rate: whole nanoseconds, truncated
/// (16,666,666 ns at 60 fps, 8,333,333 ns at 120).
pub fn limiter_interval_ns(fps: u32) -> i64 {
    let fps = if fps == 0 { DEFAULT_LIMITER_FPS } else { fps };
    1_000_000_000 / i64::from(fps)
}

/// Keeps every stamp at or after the limiter's next slot.
///
/// The floor is kept in nanoseconds and advances by exactly one limiter interval from
/// each submitted stamp, before that stamp is rounded up to whole microseconds. Once
/// the limiter keeps a frame at stamp `s`, its next slot is at most `s + interval`, and
/// every later stamp is at least the floor, so no floored frame is dropped while the
/// limiter runs at this rate. Rounding up adds under 1 us per stamp without
/// accumulating, so continuous capture at the limiter rate does not drift ahead of real
/// time. A real stamp later than the floor re-anchors it. A stamp is ahead of its real
/// time only by the part of one interval its predecessor left, so as long as
/// submissions come no faster than the limiter's rate the lead stays under one interval.
/// Submissions that do come faster, which capture pacing and the sampling rate rule
/// out on macOS, are never stamped more than `MAX_LEAD_INTERVALS` ahead of the real
/// timeline (the latest real stamp advanced by wall time, which floored stamps never
/// feed); the limiter may drop those, and the retry covers them.
struct LimiterFloor {
    interval_ns: i64,
    next_ns: Option<i64>,
    floored: u64,
}

impl LimiterFloor {
    fn new(fps: u32) -> Self {
        Self {
            interval_ns: limiter_interval_ns(fps),
            next_ns: None,
            floored: 0,
        }
    }

    /// Stamps a submission whose own stamp is `timestamp_us`, strictly after `after_us`,
    /// and at most `MAX_LEAD_INTERVALS` ahead of the real timeline's `now_us`.
    fn stamp(&mut self, timestamp_us: i64, after_us: i64, now_us: i64) -> i64 {
        let real_ns = timestamp_us.saturating_mul(NANOS_PER_MICRO);
        let lead_limit = now_us
            .saturating_mul(NANOS_PER_MICRO)
            .saturating_add(MAX_LEAD_INTERVALS * self.interval_ns);
        let floored_ns = match self.next_ns {
            Some(floor) if floor > real_ns => floor.min(lead_limit).max(real_ns),
            _ => real_ns,
        };
        let at_ns = floored_ns.max(after_us.saturating_add(1).saturating_mul(NANOS_PER_MICRO));
        if at_ns > real_ns {
            self.floored = self.floored.saturating_add(1);
        }
        self.next_ns = Some(at_ns.saturating_add(self.interval_ns));
        at_ns / NANOS_PER_MICRO + i64::from(at_ns % NANOS_PER_MICRO != 0)
    }
}

/// Stamps captured and repeated frames with strictly increasing timestamps.
pub struct IdleRefresh {
    changed_at: Option<Instant>,
    submitted_at: Option<Instant>,
    last_timestamp_us: i64,
    /// The real timeline at the latest submission: capture stamps, advanced by wall
    /// time, never raised by the floor.
    real_us: i64,
    /// A repeat has been due since the latest capture.
    repeated: bool,
    retry_pending: bool,
    retries: u32,
    floor: LimiterFloor,
}

impl Default for IdleRefresh {
    fn default() -> Self {
        Self::new(DEFAULT_LIMITER_FPS)
    }
}

impl IdleRefresh {
    /// A cadence whose stamps respect libwebrtc's limiter at `limiter_fps`, the media
    /// library's source cap (60 when zero).
    pub fn new(limiter_fps: u32) -> Self {
        Self {
            changed_at: None,
            submitted_at: None,
            last_timestamp_us: 0,
            real_us: 0,
            repeated: false,
            retry_pending: false,
            retries: 0,
            floor: LimiterFloor::new(limiter_fps),
        }
    }

    /// The limiter interval the stamps are floored by, in nanoseconds.
    pub fn limiter_interval_ns(&self) -> i64 {
        self.floor.interval_ns
    }

    /// How many submissions were stamped later than their real time to reach the
    /// limiter's next slot.
    pub fn floored_stamps(&self) -> u64 {
        self.floor.floored
    }

    /// Microseconds since the latest submission.
    fn elapsed_us(&self, now: Instant) -> Option<i64> {
        let elapsed = now.saturating_duration_since(self.submitted_at?);
        Some(i64::try_from(elapsed.as_micros()).unwrap_or(i64::MAX))
    }

    fn stamp(&mut self, timestamp_us: i64, now: Instant) -> i64 {
        self.last_timestamp_us =
            self.floor
                .stamp(timestamp_us, self.last_timestamp_us, self.real_us);
        self.submitted_at = Some(now);
        self.last_timestamp_us
    }

    /// Records a newly captured frame and returns the timestamp to submit it with.
    /// It replaces the retained frame, so any retry of the previous one is cancelled.
    pub fn captured(&mut self, timestamp_us: i64, now: Instant) -> i64 {
        self.real_us = self.elapsed_us(now).map_or(timestamp_us, |elapsed_us| {
            self.real_us.saturating_add(elapsed_us).max(timestamp_us)
        });
        self.changed_at = Some(now);
        self.repeated = false;
        self.retry_pending = false;
        self.retries = 0;
        self.stamp(timestamp_us, now)
    }

    /// Records whether the native sender accepted the frame just submitted. A dropped
    /// frame is retried after `DROPPED_RETRY` while the frame's retry budget lasts.
    pub fn submitted(&mut self, accepted: bool) {
        self.retry_pending = !accepted && self.retries < MAX_RETRIES;
    }

    /// Whether the next due submission retries a dropped frame rather than repeating it.
    pub fn is_retry_pending(&self) -> bool {
        self.retry_pending
    }

    /// When a retry or repeat is next due, as the first time [`Self::due`] returns one.
    pub fn next_due(&self) -> Option<Instant> {
        let (changed_at, submitted_at) = (self.changed_at?, self.submitted_at?);
        Some(if self.retry_pending {
            submitted_at + DROPPED_RETRY
        } else if !self.repeated {
            (changed_at + FIRST_REPEAT).max(submitted_at + DROPPED_RETRY)
        } else if submitted_at + SETTLING_PERIOD < changed_at + SETTLING_WINDOW {
            submitted_at + SETTLING_PERIOD
        } else {
            submitted_at + SETTLED_PERIOD
        })
    }

    /// Returns the timestamp for re-sending the latest frame when a retry or repeat is due.
    pub fn due(&mut self, now: Instant) -> Option<i64> {
        let (elapsed_us, due_at) = (self.elapsed_us(now)?, self.next_due()?);
        if now < due_at {
            return None;
        }
        if self.retry_pending {
            self.retry_pending = false;
            self.retries += 1;
        } else {
            self.repeated = true;
        }
        self.real_us = self.real_us.saturating_add(elapsed_us);
        let timestamp_us = self.last_timestamp_us.saturating_add(elapsed_us);
        Some(self.stamp(timestamp_us, now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: i64 = 1_000_000;

    fn captured(now: Instant) -> IdleRefresh {
        let mut refresh = IdleRefresh::default();
        assert_eq!(refresh.captured(START, now), START);
        refresh
    }

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    /// `FramerateController::ShouldDropFrame` from the pinned libwebrtc, fed as
    /// `VideoAdapter` feeds it: microsecond stamps times 1000 and an integer frame rate.
    struct Limiter {
        interval_ns: i64,
        next_ns: Option<i64>,
        drops: u32,
    }

    impl Limiter {
        fn new(fps: u32) -> Self {
            Self {
                interval_ns: (1e9 / f64::from(fps)) as i64,
                next_ns: None,
                drops: 0,
            }
        }

        fn submit(&mut self, timestamp_us: i64) -> bool {
            let in_ns = timestamp_us * 1000;
            if let Some(next) = &mut self.next_ns {
                let until_next = *next - in_ns;
                if until_next.abs() < 2 * self.interval_ns {
                    if until_next > 0 {
                        self.drops += 1;
                        return false;
                    }
                    *next += self.interval_ns;
                    return true;
                }
            }
            self.next_ns = Some(in_ns + self.interval_ns / 2);
            true
        }
    }

    /// A small deterministic generator, so failures reproduce from the seed.
    struct Random(u64);

    impl Random {
        fn below(&mut self, bound: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % bound
        }

        fn between(&mut self, low: i64, high: i64) -> i64 {
            low + self.below((high - low + 1) as u64) as i64
        }
    }

    #[test]
    fn the_limiter_interval_truncates_like_libwebrtc() {
        for fps in [1, 24, 30, 60, 90, 120, 144, 240] {
            assert_eq!(
                limiter_interval_ns(fps),
                Limiter::new(fps).interval_ns,
                "{fps}"
            );
        }
        assert_eq!(limiter_interval_ns(60), 16_666_666);
        assert_eq!(limiter_interval_ns(120), 8_333_333);
        assert_eq!(IdleRefresh::default().limiter_interval_ns(), 16_666_666);
        assert_eq!(IdleRefresh::new(0).limiter_interval_ns(), 16_666_666);
    }

    #[test]
    fn nothing_is_repeated_before_the_first_capture() {
        let mut refresh = IdleRefresh::default();
        assert_eq!(refresh.next_due(), None);
        assert_eq!(refresh.due(Instant::now() + Duration::from_secs(60)), None);
    }

    #[test]
    fn a_still_screen_repeats_after_100_ms_then_five_times_a_second_while_settling() {
        let start = Instant::now();
        let mut refresh = captured(start);
        assert_eq!(refresh.next_due(), Some(start + ms(100)));
        assert_eq!(refresh.due(start + ms(99)), None);
        assert_eq!(refresh.due(start + ms(100)), Some(START + 100_000));
        assert_eq!(refresh.next_due(), Some(start + ms(300)));
        assert_eq!(refresh.due(start + ms(299)), None);
        assert_eq!(refresh.due(start + ms(300)), Some(START + 300_000));
        assert_eq!(refresh.due(start + ms(499)), None);
        assert_eq!(refresh.due(start + ms(500)), Some(START + 500_000));
    }

    #[test]
    fn a_settled_screen_repeats_once_a_second() {
        let start = Instant::now();
        let mut refresh = captured(start);
        let settled = start + Duration::from_secs(5);
        assert_eq!(refresh.due(settled), Some(START + 5_000_000));
        assert_eq!(refresh.next_due(), Some(settled + Duration::from_secs(1)));
        assert_eq!(refresh.due(settled + ms(999)), None);
        assert_eq!(
            refresh.due(settled + Duration::from_secs(1)),
            Some(START + 6_000_000)
        );
    }

    #[test]
    fn the_next_due_time_is_when_a_repeat_or_retry_first_becomes_due() {
        let start = Instant::now();
        let mut refresh = captured(start);
        // Settling ends 5 s after the change: a repeat at 4.9 s is followed a second later.
        let mut at = start;
        while let Some(due) = refresh.next_due() {
            if due > start + Duration::from_secs(8) {
                break;
            }
            assert_eq!(refresh.due(due - Duration::from_micros(1)), None);
            assert!(refresh.due(due).is_some());
            assert!(due > at);
            at = due;
            refresh.submitted(true);
        }
        assert_eq!(at, start + ms(7_900));
        refresh.submitted(false);
        assert_eq!(refresh.next_due(), Some(at + DROPPED_RETRY));
    }

    #[test]
    fn a_new_capture_restarts_the_settling_cadence() {
        let start = Instant::now();
        let mut refresh = captured(start);
        let later = start + Duration::from_secs(10);
        assert_eq!(refresh.due(later), Some(START + 10_000_000));
        assert_eq!(
            refresh.captured(START + 10_500_000, later),
            START + 10_500_000
        );
        assert_eq!(refresh.due(later + ms(99)), None);
        assert_eq!(refresh.due(later + ms(100)), Some(START + 10_600_000));
        assert_eq!(refresh.due(later + ms(299)), None);
        assert_eq!(refresh.due(later + ms(300)), Some(START + 10_800_000));
    }

    #[test]
    fn a_capture_stamped_before_the_next_limiter_slot_is_moved_into_it() {
        let start = Instant::now();
        let mut refresh = captured(start);
        let repeat = refresh.due(start + Duration::from_secs(1)).unwrap();
        // One limiter interval after the repeat, rounded up to a whole microsecond.
        assert_eq!(
            refresh.captured(repeat - 50_000, start + Duration::from_secs(1)),
            repeat + 16_667
        );
        assert_eq!(
            refresh.captured(repeat, start + Duration::from_secs(1)),
            repeat + 33_334
        );
        assert_eq!(refresh.floored_stamps(), 2);
        // A capture later than the floor keeps its own stamp and re-anchors the floor.
        assert_eq!(
            refresh.captured(repeat + 100_000, start + Duration::from_secs(1)),
            repeat + 100_000
        );
        assert_eq!(refresh.floored_stamps(), 2);
    }

    #[test]
    fn retries_and_repeats_are_floored_the_same_way() {
        // At 30 fps the limiter's slot is later than the 20 ms retry.
        let start = Instant::now();
        let mut refresh = IdleRefresh::new(30);
        assert_eq!(refresh.captured(START, start), START);
        refresh.submitted(false);
        assert_eq!(refresh.due(start + ms(20)), Some(START + 33_334));
        refresh.submitted(false);
        // The retry cadence keeps its elapsed time from the floored stamp.
        assert_eq!(refresh.due(start + ms(40)), Some(START + 66_667));
        refresh.submitted(true);
        assert_eq!(refresh.floored_stamps(), 2);
    }

    #[test]
    fn a_dropped_capture_is_retried_after_20_ms_and_first_repeat_keeps_its_time() {
        let start = Instant::now();
        let mut refresh = captured(start);
        refresh.submitted(false);
        assert!(refresh.is_retry_pending());
        assert_eq!(refresh.next_due(), Some(start + ms(20)));
        assert_eq!(refresh.due(start + ms(19)), None);
        assert_eq!(refresh.due(start + ms(20)), Some(START + 20_000));
        refresh.submitted(true);
        assert!(!refresh.is_retry_pending());
        assert_eq!(refresh.due(start + ms(99)), None);
        assert_eq!(refresh.due(start + ms(100)), Some(START + 100_000));
        refresh.submitted(true);
        assert_eq!(refresh.due(start + ms(299)), None);
        assert_eq!(refresh.due(start + ms(300)), Some(START + 300_000));
    }

    #[test]
    fn a_dropped_repeat_is_retried_after_20_ms() {
        let start = Instant::now();
        let mut refresh = captured(start);
        refresh.submitted(true);
        assert_eq!(refresh.due(start + ms(100)), Some(START + 100_000));
        refresh.submitted(false);
        assert!(refresh.is_retry_pending());
        assert_eq!(refresh.due(start + ms(119)), None);
        assert_eq!(refresh.due(start + ms(120)), Some(START + 120_000));
        refresh.submitted(true);
        assert_eq!(refresh.due(start + ms(319)), None);
        assert_eq!(refresh.due(start + ms(320)), Some(START + 320_000));
    }

    #[test]
    fn retries_stop_after_ten_attempts_and_the_normal_cadence_resumes() {
        let start = Instant::now();
        let mut refresh = captured(start);
        refresh.submitted(false);
        let mut at = start;
        let mut last = START;
        for _ in 0..MAX_RETRIES {
            assert!(refresh.is_retry_pending());
            at += DROPPED_RETRY;
            let timestamp = refresh.due(at).expect("retry due");
            assert!(timestamp > last);
            last = timestamp;
            refresh.submitted(false);
        }
        assert!(!refresh.is_retry_pending());
        // The first repeat was due during the retries, so it follows the last retry.
        assert_eq!(refresh.due(at + ms(19)), None);
        assert!(refresh.due(at + ms(20)).unwrap() > last);
        refresh.submitted(false);
        assert!(!refresh.is_retry_pending());
        assert_eq!(refresh.due(at + ms(219)), None);
        assert!(refresh.due(at + ms(220)).is_some());
    }

    #[test]
    fn a_new_capture_cancels_a_pending_retry_and_restores_the_budget() {
        let start = Instant::now();
        let mut refresh = captured(start);
        refresh.submitted(false);
        let mut at = start;
        for _ in 0..MAX_RETRIES {
            at += DROPPED_RETRY;
            refresh.due(at).expect("retry due");
            refresh.submitted(false);
        }
        // The last retry was stamped START + 200 ms, so the capture takes the next slot.
        assert_eq!(refresh.captured(START, at + ms(5)), START + 216_667);
        refresh.submitted(true);
        assert!(!refresh.is_retry_pending());
        assert_eq!(refresh.due(at + ms(25)), None);
        assert_eq!(refresh.due(at + ms(104)), None);
        assert_eq!(refresh.due(at + ms(105)), Some(START + 316_667));
        refresh.submitted(false);
        assert!(
            refresh.is_retry_pending(),
            "a new capture has a fresh budget"
        );
        let mut pending = captured(start);
        pending.submitted(false);
        assert_eq!(
            pending.captured(START + 20_000, start + ms(10)),
            START + 20_000
        );
        assert!(!pending.is_retry_pending());
        pending.submitted(true);
        assert_eq!(pending.due(start + ms(30)), None);
        assert_eq!(pending.due(start + ms(110)), Some(START + 120_000));
    }

    /// A capture that lands 0.5-16 ms after an idle repeat, whatever its presentation
    /// stamp's lag, is never dropped by the limiter at 60 or 120 fps.
    #[test]
    fn a_capture_shortly_after_a_repeat_is_never_dropped() {
        let mut random = Random(0x9e37_79b9_7f4a_7c15);
        for limiter_fps in [60, 120] {
            for offset_us in (500..=16_000).step_by(250) {
                let start = Instant::now();
                let mut refresh = IdleRefresh::new(limiter_fps);
                let mut limiter = Limiter::new(limiter_fps);
                let first = random.between(1_000_000, 2_000_000);
                assert!(limiter.submit(refresh.captured(first, start)));
                let repeat_at = start + ms(100 + random.below(2_000));
                let repeat = refresh.due(repeat_at).expect("repeat due");
                refresh.submitted(limiter.submit(repeat));
                // The capture's presentation stamp lags its delivery by up to 3 ms, so it
                // can precede the repeat's stamp.
                let lag_us = random.between(0, 3_000);
                let real = repeat + offset_us - lag_us;
                let at = repeat_at + Duration::from_micros(offset_us as u64);
                let stamp = refresh.captured(real, at);
                refresh.submitted(limiter.submit(stamp));
                assert!(stamp - real.max(repeat) <= refresh.limiter_interval_ns() / 1000 + 1);
                let next = refresh.captured(real + 16_667, at + ms(17));
                refresh.submitted(limiter.submit(next));
                assert_eq!(limiter.drops, 0, "fps {limiter_fps} offset {offset_us}");
                assert!(!refresh.is_retry_pending());
            }
        }
    }

    /// Ten seconds of continuous capture with +/-2 ms presentation jitter, at or below the
    /// limiter's rate: no drops, stamps never more than one interval ahead of their
    /// presentation time, and no accumulated drift. The +/-3.5 ms case drops frames
    /// without the floor.
    #[test]
    fn continuous_capture_at_the_limiter_rate_is_never_dropped_and_does_not_drift() {
        for (capture_fps, limiter_fps, jitter_ns) in [
            (60u32, 60u32, 2_000_000i64),
            (60, 120, 2_000_000),
            (120, 120, 2_000_000),
            (120, 120, 3_500_000),
        ] {
            for seed in 1..=8u64 {
                let mut random = Random(seed.wrapping_mul(0x2545_f491_4f6c_dd1d));
                let start = Instant::now();
                let mut refresh = IdleRefresh::new(limiter_fps);
                let mut limiter = Limiter::new(limiter_fps);
                let interval_us = refresh.limiter_interval_ns() / 1000 + 1;
                let base_ns = random.between(1_000_000_000, 9_000_000_000);
                let period_ns = 1_000_000_000 / i64::from(capture_fps);
                let frames = 10 * capture_fps as i64;
                let (mut previous, mut max_lead) = (0, 0);
                for frame in 0..frames {
                    let ideal_ns =
                        base_ns + frame * period_ns + random.between(-jitter_ns, jitter_ns);
                    let real = (ideal_ns / 1000).max(previous + 1);
                    previous = real;
                    let at = start + Duration::from_nanos((frame * period_ns) as u64);
                    let stamp = refresh.captured(real, at);
                    assert!(refresh.next_due().is_some());
                    refresh.submitted(limiter.submit(stamp));
                    max_lead = max_lead.max(stamp - real);
                }
                assert_eq!(limiter.drops, 0, "{capture_fps}/{limiter_fps} seed {seed}");
                assert!(max_lead <= interval_us, "lead {max_lead} us");
                // Jitter alone bounds the lead: stamps do not creep ahead of real time.
                assert!(
                    max_lead <= 2 * jitter_ns / 1000 + 2,
                    "{capture_fps}/{limiter_fps} lead {max_lead} us"
                );
            }
        }
    }

    /// Captures faster than the limiter's rate, which capture pacing and the sampling
    /// rate rule out on macOS but a lowered limiter or another capture source can
    /// produce, never push stamps more than two intervals ahead of real time; the
    /// limiter may then drop frames, and the retry covers them.
    #[test]
    fn captures_faster_than_the_limiter_never_run_stamps_away_from_real_time() {
        let start = Instant::now();
        let mut refresh = IdleRefresh::new(60);
        let limit_us = (2 * refresh.limiter_interval_ns() + 999) / 1000;
        let mut max_lead = 0;
        for frame in 0..600i64 {
            let real = START + frame * 8_333;
            let stamp = refresh.captured(real, start + Duration::from_micros(frame as u64 * 8_333));
            max_lead = max_lead.max(stamp - real);
        }
        assert!(max_lead <= limit_us, "lead {max_lead} us");
        assert!(max_lead >= limit_us - 8_334, "the floor still applied");
    }

    /// Without jitter the floor keeps exact nanosecond steps, so 120 fps stamps neither
    /// drift ahead nor get dropped over ten seconds.
    #[test]
    fn floored_stamps_follow_the_nanosecond_grid_without_drift() {
        let start = Instant::now();
        let mut refresh = IdleRefresh::new(120);
        let mut limiter = Limiter::new(120);
        // Every capture is stamped at or before its slot, so every stamp comes from the floor.
        let first = refresh.captured(START, start);
        assert!(limiter.submit(first));
        let mut last = first;
        for frame in 1..1200u64 {
            last = refresh.captured(START + 1, start + Duration::from_nanos(frame * 8_333_333));
            assert!(limiter.submit(last));
        }
        assert_eq!(limiter.drops, 0);
        // 1199 intervals of 8_333_333 ns, rounded up once: no per-frame rounding creep.
        assert_eq!(last, START + (1199 * 8_333_333 + 999) / 1000);
    }
}
