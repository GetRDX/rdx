//! Automatic's picture size by the encoder's measured time: the picture is sized down when the
//! encoder persistently takes more than the frame budget and back up once there is clear headroom,
//! because the session asks for one picture at a time and its frame rate is capped by that time
//! (docs/guest-latency.md, "Automatic adaptation and manual overrides"). It reads no clock: every
//! call is given `now`.

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use rdx_input::quality::Settings;

use super::{
    pace::asked_fps,
    summary::{nearest_rank, Kept, MEDIAN},
};

/// How many frames at one size the decision looks at.
const WINDOW: usize = 30;
/// The median encode time, as a share (numerator, denominator) of the frame interval, above which
/// the size is cut.
const CUT_ABOVE: (u32, u32) = (60, 100);
/// The share of the interval a cut aims the encode time at, which time ∝ pixels turns into a size.
const CUT_AIM: (u32, u32) = (50, 100);
/// A cut is at most this share (numerator, denominator) of the size it was measured at.
const CUT_LEAST_STEP: (u32, u32) = (6, 10);
/// A rise is predicted to leave the median encode time within this share of the interval.
const RISE_FITS: (u32, u32) = (45, 100);
/// A rise is this step (numerator, denominator) of the cap, so the pixels, which the time follows,
/// grow by its square, [`RISE_PIXELS`].
const RISE_STEP: (u32, u32) = (12, 10);
const RISE_PIXELS: (u32, u32) = (144, 100);
/// The least time between a change of the cap and the next cut.
const CUT_EVERY: Duration = Duration::from_secs(4);
/// The least time between a change of the cap and the next rise.
const RISE_EVERY: Duration = Duration::from_secs(30);
const FULL: u16 = 1000;
/// How far the size a frame was sent at may fall short of the cap, in thousandths, for rounding
/// to even sides, and the cap still be what bound it.
const BINDING_SLACK: u16 = 2;

/// What one session's encoder time did to its picture size, kept by its loop.
#[derive(Debug)]
pub(super) struct Sizer {
    /// The most of the screen's long edge a picture is asked for, in thousandths.
    cap: u16,
    least_cap: u16,
    cuts: u64,
    raises: u64,
    /// The size the window's samples were measured at, in thousandths of the screen's long edge.
    measured: Option<u16>,
    window: VecDeque<Duration>,
    last_change: Option<Instant>,
    /// Every video frame's encode time, key or not, for the session's summary.
    encodes: Kept,
    /// Most recent video frame encode time, for live `PaceStats` diagnostics.
    last_encode: Option<Duration>,
}

impl Default for Sizer {
    fn default() -> Self {
        Self {
            cap: FULL,
            least_cap: FULL,
            cuts: 0,
            raises: 0,
            measured: None,
            window: VecDeque::new(),
            last_change: None,
            encodes: Kept::default(),
            last_encode: None,
        }
    }
}

/// The time between two frames at the frame rate the guest asked for: its own limit, 60 when it
/// names none, held to what the session sends at all.
pub(super) fn frame_interval(settings: Settings) -> Duration {
    Duration::from_secs(1) / asked_fps(settings)
}

/// The long edge of a picture of `size` as thousandths of the long edge of the screen it was made
/// of, `native`.
pub(super) fn long_edge_permille(size: (u16, u16), native: (u16, u16)) -> u16 {
    let long = u32::from(native.0.max(native.1)).max(1);
    let permille = u32::from(size.0.max(size.1)) * 1000 / long;
    u16::try_from(permille).unwrap_or(FULL)
}

impl Sizer {
    /// The most of the screen's long edge a picture is asked for now, in thousandths.
    pub(super) fn cap(&self) -> u16 {
        self.cap
    }

    pub(super) fn cuts(&self) -> u64 {
        self.cuts
    }

    pub(super) fn raises(&self) -> u64 {
        self.raises
    }

    /// The least cap reached, and the cap now.
    pub(super) fn caps(&self) -> [u16; 2] {
        [self.least_cap, self.cap]
    }

    /// The median, 90th percentile and greatest encode time of every video frame, in
    /// milliseconds.
    pub(super) fn encode_ms(&self) -> [u32; 3] {
        self.encodes.upper_ms()
    }

    /// A video frame of any kind was encoded in `encode`.
    pub(super) fn encoded(&mut self, encode: Duration) {
        self.encodes.push(encode);
        self.last_encode = Some(encode);
    }

    /// Recent median encode time (from the active window when populated, else the last frame),
    /// in milliseconds, for live `PaceStats` diagnostics.
    pub(super) fn recent_encode_ms(&self) -> u32 {
        let duration = if !self.window.is_empty() {
            self.median()
        } else {
            self.last_encode.unwrap_or_default()
        };
        u32::try_from(duration.as_millis()).unwrap_or(u32::MAX)
    }

    /// A video frame that was not a key frame and showed a changed picture took `encode`, made at
    /// `measured_permille` of the screen's long edge, with `interval` between frames, in a session
    /// whose least size is `floor_permille`. Unchanged and key frames say nothing of what a frame
    /// of new content costs, and the caller leaves them out.
    pub(super) fn observe(
        &mut self,
        encode: Duration,
        measured_permille: u16,
        interval: Duration,
        floor_permille: u16,
        now: Instant,
    ) {
        if self.measured != Some(measured_permille) {
            self.measured = Some(measured_permille);
            self.window.clear();
        }
        if self.window.len() == WINDOW {
            self.window.pop_front();
        }
        self.window.push_back(encode);
        if self.window.len() < WINDOW {
            return;
        }
        let median = self.median();
        let since_change = self.last_change.map(|at| now.saturating_duration_since(at));
        let is_over = median.as_nanos() * u128::from(CUT_ABOVE.1)
            > interval.as_nanos() * u128::from(CUT_ABOVE.0);
        if is_over {
            if since_change.is_none_or(|since| since >= CUT_EVERY) {
                self.cut(median, (measured_permille, floor_permille), interval, now);
            }
        } else if since_change.is_none_or(|since| since >= RISE_EVERY)
            && self.is_binding(measured_permille)
            && Self::fits_larger(median, interval)
        {
            let raised = u32::from(self.cap) * RISE_STEP.0 / RISE_STEP.1;
            self.change(u16::try_from(raised).map_or(FULL, |cap| cap.min(FULL)), now);
            self.raises += 1;
        }
    }

    /// The nearest-rank median of the window.
    fn median(&self) -> Duration {
        let mut sorted: Vec<Duration> = self.window.iter().copied().collect();
        sorted.sort_unstable();
        nearest_rank(&sorted, MEDIAN)
    }

    /// Cuts the cap to the size time proportional to pixels says takes [`CUT_AIM`] of `interval`
    /// at a median of `median`, which is the long edge's square root of the ratio, by no more than
    /// [`CUT_LEAST_STEP`] and no lower than the floor; nothing when that is not below the size the
    /// frames were made at, as at the floor. A size less than a rise step above the floor goes to
    /// the floor: a rise from the floor reaches exactly that step, so a size between is reachable
    /// only by a cut, and a second cut from there costs a key frame and a new encoder session for
    /// little encode time.
    fn cut(
        &mut self,
        median: Duration,
        (measured, floor): (u16, u16),
        interval: Duration,
        now: Instant,
    ) {
        let aim = interval.as_secs_f64() * f64::from(CUT_AIM.0) / f64::from(CUT_AIM.1);
        let aimed = f64::from(measured) * (aim / median.as_secs_f64()).sqrt();
        let step = u32::from(measured) * CUT_LEAST_STEP.0 / CUT_LEAST_STEP.1;
        let target = (aimed as u16)
            .max(u16::try_from(step).unwrap_or(measured))
            .max(floor);
        let target = if u32::from(target) * RISE_STEP.1 < u32::from(floor) * RISE_STEP.0 {
            floor
        } else {
            target
        };
        if target < measured {
            self.change(target, now);
            self.cuts += 1;
        }
    }

    /// Whether the cap is what held the frames' size: they were made within rounding of it.
    fn is_binding(&self, measured: u16) -> bool {
        self.cap < FULL && measured + BINDING_SLACK >= self.cap
    }

    /// Whether the median is predicted to fit [`RISE_FITS`] of `interval` at the size a rise
    /// gives, whose pixels are [`RISE_PIXELS`] of the size measured.
    fn fits_larger(median: Duration, interval: Duration) -> bool {
        median.as_nanos() * u128::from(RISE_PIXELS.0 * RISE_FITS.1)
            <= interval.as_nanos() * u128::from(RISE_FITS.0 * RISE_PIXELS.1)
    }

    /// The cap is now `cap`; the next size's frames start a window of their own.
    fn change(&mut self, cap: u16, now: Instant) {
        self.cap = cap;
        self.least_cap = self.least_cap.min(cap);
        self.window.clear();
        self.last_change = Some(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 60 frames a second.
    const INTERVAL: Duration = Duration::from_micros(16_667);
    /// Low enough that a cut's aim is not within a rise step of it, which `Sizer::cut` snaps.
    const FLOOR: u16 = 400;

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    /// `count` samples of `(encode, measured)`, all taken `at` seconds past `start`.
    fn feed(
        sizer: &mut Sizer,
        start: Instant,
        at: u64,
        count: usize,
        (encode, measured): (Duration, u16),
    ) {
        let now = start + Duration::from_secs(at);
        for _ in 0..count {
            sizer.observe(encode, measured, INTERVAL, FLOOR, now);
        }
    }

    /// An encoder that persistently overruns the frame budget gets one cut, once the window is
    /// full, to the size time-proportional-to-pixels says would take half the budget, and one slow
    /// frame in a few does not make a cut.
    #[test]
    fn a_persistent_overrun_cuts_once_to_the_size_that_halves_the_budget() {
        let start = Instant::now();
        let mut sizer = Sizer::default();
        feed(&mut sizer, start, 0, 29, (ms(18), 850));
        assert_eq!(
            (sizer.cap(), sizer.cuts()),
            (1000, 0),
            "no decision before 30 frames"
        );
        feed(&mut sizer, start, 0, 1, (ms(18), 850));
        // 850 * sqrt(8.33 / 18) is 578, above the 0.6 step's 510.
        assert!((577..=579).contains(&sizer.cap()), "cap {}", sizer.cap());
        assert_eq!(
            (sizer.cuts(), sizer.caps()),
            (1, [sizer.cap(), sizer.cap()])
        );

        let mut spiky = Sizer::default();
        feed(&mut spiky, start, 0, 16, (ms(5), 850));
        feed(&mut spiky, start, 0, 14, (ms(18), 850));
        assert_eq!(
            spiky.cuts(),
            0,
            "the median of the window is not over the budget"
        );
    }

    /// A cut that would land less than a rise step above the floor goes to the floor, since a
    /// rise from the floor reaches exactly that step and a second cut would cost a key frame and
    /// a new encoder session for little encode time; one at or above the margin is as aimed.
    #[test]
    fn a_cut_landing_within_a_rise_step_of_the_floor_goes_to_the_floor() {
        let start = Instant::now();
        let run = |encode: Duration, measured: u16| {
            let mut sizer = Sizer::default();
            for _ in 0..30 {
                sizer.observe(encode, measured, INTERVAL, 500, start);
            }
            sizer
        };

        // 850 * sqrt(8.33 / 20.6) is 540, under the margin of 600.
        let snapped = run(Duration::from_micros(20_600), 850);
        assert_eq!((snapped.cap(), snapped.cuts()), (500, 1));

        // 850 * sqrt(8.33 / 14) is 656, past the margin.
        let aimed = run(ms(14), 850);
        assert!((655..=657).contains(&aimed.cap()), "cap {}", aimed.cap());

        // Exactly the margin is not snapped: the 0.6 step of 1000 is 600.
        let edge = run(ms(100), 1000);
        assert_eq!(edge.cap(), 600);

        // At the floor the next over-budget window cuts nothing and counts nothing.
        let mut sizer = snapped;
        for _ in 0..30 {
            sizer.observe(ms(100), 500, INTERVAL, 500, start + CUT_EVERY);
        }
        assert_eq!((sizer.cap(), sizer.cuts()), (500, 1));
    }

    /// A cut is at most a 0.6 step and never below the floor, and at the floor there is nothing
    /// to cut and nothing is counted.
    #[test]
    fn a_cut_is_at_most_a_step_and_stops_at_the_floor() {
        let start = Instant::now();
        for (measured, floor, cap, cuts) in
            [(850, 400, 510, 1), (850, 600, 600, 1), (500, 500, 1000, 0)]
        {
            let mut sizer = Sizer::default();
            for _ in 0..30 {
                sizer.observe(ms(100), measured, INTERVAL, floor, start);
            }
            assert_eq!(
                (sizer.cap(), sizer.cuts()),
                (cap, cuts),
                "measured {measured}, floor {floor}"
            );
        }
    }

    /// A second cut waits four seconds after the last change, and is made of frames at the size
    /// the first left.
    #[test]
    fn a_second_cut_waits_four_seconds_and_is_made_at_the_new_size() {
        let start = Instant::now();
        let mut sizer = Sizer::default();
        feed(&mut sizer, start, 0, 30, (ms(18), 850));
        let first = sizer.cap();
        feed(&mut sizer, start, 1, 29, (ms(18), first));
        feed(&mut sizer, start, 3, 1, (ms(18), first));
        assert_eq!(
            sizer.cuts(),
            1,
            "still over budget, but not four seconds since the cut"
        );
        feed(&mut sizer, start, 4, 1, (ms(18), first));
        assert_eq!(sizer.cuts(), 2);
        assert!(sizer.cap() < first, "{} after {first}", sizer.cap());
    }

    /// A cap that binds rises by a fifth only thirty seconds after the last change and only when
    /// the time at the larger size is predicted to fit; never above full, and not when the size
    /// the frames were made at is below the cap, since something else bound it.
    #[test]
    fn a_binding_cap_rises_only_after_thirty_seconds_and_when_the_prediction_fits() {
        let start = Instant::now();
        let cut = |sizer: &mut Sizer| feed(sizer, start, 0, 30, (ms(18), 850));

        let mut sizer = Sizer::default();
        cut(&mut sizer);
        let low = sizer.cap();
        feed(&mut sizer, start, 29, 30, (ms(5), low));
        assert_eq!(sizer.raises(), 0, "not thirty seconds since the cut");
        feed(&mut sizer, start, 30, 1, (ms(5), low));
        assert_eq!((sizer.raises(), sizer.cap()), (1, low * 12 / 10));

        // 8 ms at 578 would be 11.5 ms at 694: over 45% of the interval.
        let mut tight = Sizer::default();
        cut(&mut tight);
        feed(&mut tight, start, 31, 30, (ms(8), low));
        assert_eq!(tight.raises(), 0);

        // The pictures were made smaller than the cap by something else.
        let mut other = Sizer::default();
        cut(&mut other);
        feed(&mut other, start, 31, 30, (ms(5), 400));
        assert_eq!(other.raises(), 0);

        // 899 * 1.2 is past full.
        let mut near = Sizer::default();
        feed(
            &mut near,
            start,
            0,
            30,
            (Duration::from_micros(10_300), 1000),
        );
        assert!((898..=900).contains(&near.cap()), "cap {}", near.cap());
        let cap = near.cap();
        feed(&mut near, start, 30, 30, (ms(3), cap));
        assert_eq!(near.cap(), 1000);
    }

    /// Frames at another size start the window again: the samples of the size before say nothing
    /// of this one.
    #[test]
    fn a_change_of_measured_size_restarts_the_window() {
        let start = Instant::now();
        let mut sizer = Sizer::default();
        feed(&mut sizer, start, 0, 29, (ms(18), 850));
        feed(&mut sizer, start, 0, 29, (ms(18), 700));
        assert_eq!(sizer.cuts(), 0);
        feed(&mut sizer, start, 0, 1, (ms(18), 700));
        assert_eq!(sizer.cuts(), 1);
    }
}
