//! Caps how often large captures reach the encoder when the host samples above 60 fps.
//!
//! A host may sample the display at its refresh, up to the library's cap. Captures
//! above [`HIGH_RATE_MAX_PIXELS`] encode too slowly for that rate, so they are held to
//! 60 fps. Smaller captures are never held: the host never samples faster than the
//! library encodes (`rdx_capture_frame_rate` in the host's `capture_rate.h` clamps the
//! rate), so a cap there could only turn delivery jitter into holds. Nothing is held
//! until the host reports a sampling rate above 60 fps, so hosts sampling at 60 are
//! unchanged.
//!
//! A capture that comes too soon is left in the host's newest-frame mailbox, where
//! newer captures replace it, and taken at its release time, so the newest one wins.
//!
//! Releases follow a one-frame token bucket rather than the time of the last take:
//! `release = max(previous release + interval, take)`. A capture delivered up to one
//! interval late therefore delays none after it, where counting from the take would add
//! that lateness to every later capture until motion stopped. Lateness beyond one
//! interval carries the excess until the next quiet interval. The price is that a run
//! of motion may send its first two captures at the sampling rate. A capture after a
//! quiet interval is never held.

use super::idle_refresh::limiter_interval_ns;
use std::{
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

/// The largest capture, in pixels, sent at the library's full rate. It should be the
/// largest size whose encode p90 stays at or below 6.5 ms, inside a 120 fps frame
/// interval; 1.6 MP is the starting estimate until measured encode times retune it.
pub const HIGH_RATE_MAX_PIXELS: u64 = 1_600_000;
/// The rate larger captures and every capture on a 60 fps library are sent at.
pub const STANDARD_RATE_FPS: u32 = 60;

/// The capture's sampling rate, which the host sets once it has chosen it. Cloning
/// shares the value. Zero means unknown.
#[derive(Clone, Default)]
pub struct SamplingRate(Arc<AtomicU32>);

impl SamplingRate {
    pub fn set(&self, fps: u32) {
        self.0.store(fps, Ordering::Relaxed);
    }

    pub fn get(&self) -> u32 {
        self.0.load(Ordering::Relaxed)
    }
}

pub struct CapturePacing {
    max_fps: u32,
    sampling: SamplingRate,
    /// The earliest time the next capture may be taken, while pacing holds captures.
    release: Option<Instant>,
}

impl CapturePacing {
    /// Pacing for a library that encodes at up to `max_fps`. At or below 60 fps, or
    /// until the host sets a sampling rate above 60 through [`Self::sampling_rate`],
    /// nothing is held and captures go out as today.
    pub fn new(max_fps: u32) -> Self {
        Self {
            max_fps,
            sampling: SamplingRate::default(),
            release: None,
        }
    }

    /// Nothing is ever held.
    pub fn disabled() -> Self {
        Self::new(STANDARD_RATE_FPS)
    }

    /// The handle the host sets the capture's sampling rate through.
    pub fn sampling_rate(&self) -> SamplingRate {
        self.sampling.clone()
    }

    /// Whether large captures are held: the library encodes and the host samples above
    /// 60 fps.
    pub fn is_active(&self) -> bool {
        self.max_fps > STANDARD_RATE_FPS && self.sampling.get() > STANDARD_RATE_FPS
    }

    /// The minimum average time between captures of `pixels`, or zero when they are
    /// never held.
    pub fn interval(&self, pixels: u64) -> Duration {
        if !self.is_active() || pixels <= HIGH_RATE_MAX_PIXELS {
            return Duration::ZERO;
        }
        Duration::from_nanos(limiter_interval_ns(STANDARD_RATE_FPS).unsigned_abs())
    }

    /// The earliest time the next capture may be taken.
    pub fn release_at(&self) -> Option<Instant> {
        self.release
    }

    /// Whether a capture waiting now must stay in the mailbox until `release_at`.
    pub fn holds(&self, now: Instant) -> bool {
        self.release.is_some_and(|release| now < release)
    }

    /// Records a capture taken for submission.
    pub fn taken(&mut self, now: Instant, width: u32, height: u32) {
        let interval = self.interval(u64::from(width) * u64::from(height));
        self.release = (!interval.is_zero()).then(|| {
            self.release
                .map_or(now, |release| (release + interval).max(now))
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SMALL: (u32, u32) = (1600, 1000);
    const LARGE: (u32, u32) = (1602, 1000);
    const GRID_120: u64 = 8_333_333;
    const GRID_60: u64 = 16_666_666;

    fn pacing(max_fps: u32, sampling_fps: u32) -> CapturePacing {
        let pacing = CapturePacing::new(max_fps);
        pacing.sampling_rate().set(sampling_fps);
        pacing
    }

    /// Captures published every `period_ns` with a newest-frame mailbox between the
    /// publisher and the sender, as in the host: each capture is taken when it is
    /// published unless pacing holds it, and a held capture is taken at its release
    /// unless a newer one replaced it first. `late` delays one delivery. Returns each
    /// capture's wait from publish to take, or `None` when a newer one replaced it.
    fn simulate(
        pacing: &mut CapturePacing,
        (width, height): (u32, u32),
        period_ns: u64,
        count: usize,
        (late_index, late_ns): (usize, u64),
    ) -> Vec<Option<Duration>> {
        let start = Instant::now();
        let published: Vec<Instant> = (0..count)
            .map(|index| {
                let late = if index == late_index { late_ns } else { 0 };
                start + Duration::from_nanos(period_ns * index as u64 + late)
            })
            .collect();
        let mut waits = vec![None; count];
        let mut held = None;
        // At a tie the newer capture replaces the held one.
        let mut take = |pacing: &mut CapturePacing, index: usize, at: Instant| {
            pacing.taken(at, width, height);
            waits[index] = Some(at - published[index]);
        };
        for (index, &at) in published.iter().enumerate() {
            if let (Some(waiting), Some(release)) = (held, pacing.release_at()) {
                if release < at {
                    take(pacing, waiting, release);
                }
            }
            if pacing.holds(at) {
                held = Some(index);
            } else {
                take(pacing, index, at);
                held = None;
            }
        }
        if let (Some(waiting), Some(release)) = (held, pacing.release_at()) {
            take(pacing, waiting, release);
        }
        waits
    }

    fn max_wait(waits: &[Option<Duration>]) -> Duration {
        waits.iter().flatten().copied().max().unwrap_or_default()
    }

    #[test]
    fn a_60_fps_library_never_holds_a_capture() {
        let start = Instant::now();
        let mut pacing = pacing(60, 60);
        assert!(!pacing.is_active());
        pacing.taken(start, 3456, 2234);
        assert_eq!(pacing.release_at(), None);
        assert!(!pacing.holds(start));
        assert_eq!(CapturePacing::disabled().interval(u64::MAX), Duration::ZERO);
    }

    #[test]
    fn nothing_is_held_until_the_host_reports_a_sampling_rate_above_60() {
        let start = Instant::now();
        for sampling_fps in [0, 60] {
            let mut pacing = pacing(120, sampling_fps);
            assert!(!pacing.is_active(), "sampling at {sampling_fps}");
            pacing.taken(start, LARGE.0, LARGE.1);
            assert_eq!(pacing.release_at(), None, "sampling at {sampling_fps}");
        }
    }

    #[test]
    fn the_first_capture_is_never_held() {
        let pacing = pacing(120, 120);
        assert_eq!(pacing.release_at(), None);
        assert!(!pacing.holds(Instant::now()));
    }

    /// Sampling never exceeds the library's rate (`rdx_capture_frame_rate` clamps it),
    /// so a cap at that rate for small captures could only turn delivery jitter into
    /// holds.
    #[test]
    fn small_captures_are_never_held_and_large_ones_go_at_60() {
        let start = Instant::now();
        let mut pacing = pacing(120, 120);
        assert_eq!(
            u64::from(SMALL.0) * u64::from(SMALL.1),
            HIGH_RATE_MAX_PIXELS
        );
        assert_eq!(pacing.interval(HIGH_RATE_MAX_PIXELS), Duration::ZERO);
        pacing.taken(start, SMALL.0, SMALL.1);
        pacing.taken(start + Duration::from_micros(1), SMALL.0, SMALL.1);
        assert_eq!(pacing.release_at(), None);
        let large = Duration::from_nanos(GRID_60);
        assert_eq!(pacing.interval(HIGH_RATE_MAX_PIXELS + 1), large);
        let mut waits = Vec::new();
        for frame in 0..8u32 {
            let at = start + Duration::from_millis(1) * frame;
            if !pacing.holds(at) {
                pacing.taken(at, LARGE.0, LARGE.1);
                waits.push(frame);
            }
        }
        assert_eq!(waits, [0, 1], "a run's second capture may follow the first");
        assert_eq!(
            pacing.release_at(),
            Some(start + large),
            "counted from the first"
        );
    }

    #[test]
    fn a_capture_after_a_quiet_interval_is_not_held() {
        let start = Instant::now();
        let mut pacing = pacing(120, 120);
        pacing.taken(start, LARGE.0, LARGE.1);
        pacing.taken(start + Duration::from_millis(1), LARGE.0, LARGE.1);
        assert!(!pacing.holds(start + Duration::from_millis(500)));
    }

    /// One capture delivered most of an interval late must not delay the captures after
    /// it: small ones at 120 fps, large ones on a 60 Hz display, and large ones changing
    /// at 60 fps on a 120 Hz display.
    #[test]
    fn one_late_delivery_delays_no_later_capture() {
        let cases = [
            (
                "small at 120",
                pacing(120, 120),
                (1236, 798),
                GRID_120,
                7_500_000,
            ),
            (
                "large at 60 Hz",
                pacing(120, 60),
                (2560, 1440),
                GRID_60,
                15_000_000,
            ),
            (
                "large at 60 of 120",
                pacing(120, 120),
                (2560, 1440),
                GRID_60,
                15_000_000,
            ),
        ];
        for (name, mut pacing, size, period_ns, late_ns) in cases {
            let waits = simulate(&mut pacing, size, period_ns, 120, (10, late_ns));
            assert!(
                waits.iter().all(Option::is_some),
                "{name}: every capture is sent"
            );
            assert_eq!(max_wait(&waits), Duration::ZERO, "{name}: {waits:?}");
        }
    }

    /// Large captures sampled at 120 fps go at 60 on average and wait at most one
    /// sampling interval, and a late delivery leaves the later waits as they were.
    #[test]
    fn large_captures_sampled_at_120_keep_their_pattern_after_a_late_delivery() {
        let count = 240;
        let steady = simulate(&mut pacing(120, 120), LARGE, GRID_120, count, (0, 0));
        let late = simulate(
            &mut pacing(120, 120),
            LARGE,
            GRID_120,
            count,
            (100, 7_500_000),
        );
        assert_eq!(steady[110..], late[110..]);
        for waits in [&steady, &late] {
            let taken = waits.iter().flatten().count();
            assert!(taken <= count / 2 + 2, "{taken} of {count} taken");
            assert!(max_wait(waits) <= Duration::from_nanos(GRID_120));
        }
    }
}
