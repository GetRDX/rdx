//! The session's numbers (the standalone Direct session design, the table of
//! `SessionStats`): read from the Direct endpoint every 250 ms, with rates over the second
//! before a report. An endpoint counts for one attempt, so the session's totals are those
//! of the attempts that ended and of the one that runs.

use crate::facade::{PathClass, SessionStats, TailscalePath};
use crate::frame_sink::{DelaySample, Picture};
use rdx_direct_media::viewer::ViewerStats;
use std::time::Duration;

/// The shell is given the numbers once per this many samples: once a second.
const SAMPLES_PER_REPORT: u32 = 4;

/// Fewer shards expected than this in an interval say nothing about loss: one lost shard
/// would read as a large fraction.
const MIN_SHARDS_FOR_LOSS: u64 = 50;

/// The counts a rate is taken between.
#[derive(Clone, Copy)]
struct Mark {
    at: Duration,
    bytes: u64,
    frames: u64,
    presented: u64,
    decoded: u64,
    shards_received: u64,
    shards_expected: u64,
}

/// The picture delay of an interval: the median of its samples, and the largest clock
/// error among them, which bounds every one.
#[derive(Clone, Copy)]
struct Delay {
    median_us: u32,
    clock_error_us: u32,
}

#[derive(Clone, Copy, Default)]
struct Rates {
    bitrate_bps: Option<u64>,
    frames_received: Option<f64>,
    frames_presented: Option<f64>,
    loss_fraction: Option<f64>,
    decoded_not_presented: Option<u64>,
    delay: Option<Delay>,
}

fn delay_of(samples: &mut [DelaySample]) -> Option<Delay> {
    let clock_error_us = samples.iter().map(|sample| sample.clock_error_us).max()?;
    samples.sort_unstable_by_key(|sample| sample.delay_us);
    let median_us = samples[samples.len() / 2].delay_us;
    Some(Delay {
        median_us,
        clock_error_us,
    })
}

/// 1 - received / expected over the shards since `mark`; None where too few were
/// expected. A late shard counted after its stripe was given up can make received exceed
/// expected, which is no negative loss.
fn loss_fraction(mark: &Mark, endpoint: &ViewerStats) -> Option<f64> {
    let expected = endpoint
        .shards_expected
        .saturating_sub(mark.shards_expected);
    if expected < MIN_SHARDS_FOR_LOSS {
        return None;
    }
    let received = endpoint
        .shards_received
        .saturating_sub(mark.shards_received);
    Some((1.0 - received as f64 / expected as f64).clamp(0.0, 1.0))
}

/// One sample of the session's numbers.
pub(crate) struct Sample {
    pub stats: SessionStats,
    /// The sample is one the shell is given: true once per second.
    pub is_reported: bool,
}

#[derive(Default)]
pub(crate) struct Sampler {
    /// Loss events, frames recovered and frames dropped of the attempts that ended.
    ended: (u64, u64, u64),
    /// The counts at the start of the second that is being measured. None between attempts.
    mark: Option<Mark>,
    rates: Rates,
    /// The picture delays reported since the last report.
    delays: Vec<DelaySample>,
    samples: u32,
}

impl Sampler {
    /// Counts a sample. True for the one in [`SAMPLES_PER_REPORT`] that is reported.
    ///
    /// The answer is returned and kept nowhere. It was once also stored for the caller to
    /// take, and rustc 1.92.0 for aarch64-apple-darwin compiled that, at opt-level 2 and 3,
    /// to a store of `false` wherever this was inlined into a caller that branches on it:
    /// a release build then reported no sample at all, while every debug build did.
    fn count(&mut self) -> bool {
        self.samples += 1;
        self.samples.is_multiple_of(SAMPLES_PER_REPORT)
    }

    /// An attempt ended: its counts go into the session's totals, and the rates stop.
    /// Takes the picture delays reported since the last call, from `drain`. Called before
    /// each sample, so that the buffer is the interval's so far.
    pub(crate) fn take_delays(&mut self, drain: impl FnOnce(&mut Vec<DelaySample>)) {
        drain(&mut self.delays);
    }

    pub(crate) fn attempt_ended(&mut self, endpoint: &ViewerStats) {
        self.ended.0 += endpoint.loss_events;
        self.ended.1 += endpoint.frames_recovered;
        self.ended.2 += endpoint.frames_dropped_waiting;
        self.mark = None;
        self.rates = Rates::default();
        self.delays.clear();
    }

    /// The numbers while no attempt runs: the totals, and nothing that needs a path.
    pub(crate) fn idle(
        &mut self,
        picture: Picture,
        tailscale_path: Option<TailscalePath>,
    ) -> Sample {
        let is_reported = self.count();
        self.delays.clear();
        let (loss_events, frames_recovered, frames_dropped) = self.ended;
        let stats = SessionStats {
            loss_events,
            frames_recovered,
            frames_dropped,
            encoded_width: Some(picture.width).filter(|width| *width != 0),
            encoded_height: Some(picture.height).filter(|height| *height != 0),
            tailscale_path,
            ..SessionStats::default()
        };
        Sample { stats, is_reported }
    }

    /// The numbers of the attempt that runs. `presented` is the presenter's reports since
    /// the session started; `path` is the attempt's path class and datagram size.
    pub(crate) fn running(
        &mut self,
        now: Duration,
        endpoint: &ViewerStats,
        presented: u64,
        picture: Picture,
        path: (Option<PathClass>, Option<u32>),
        tailscale_path: Option<TailscalePath>,
    ) -> Sample {
        let here = Mark {
            at: now,
            bytes: endpoint.bytes_received,
            frames: endpoint.frames_complete,
            presented,
            decoded: picture.decoded,
            shards_received: endpoint.shards_received,
            shards_expected: endpoint.shards_expected,
        };
        let mark = *self.mark.get_or_insert(here);
        let is_reported = self.count();
        if is_reported {
            let seconds = now.saturating_sub(mark.at).as_secs_f64();
            if seconds > 0.0 {
                let per_second =
                    |later: u64, earlier: u64| later.saturating_sub(earlier) as f64 / seconds;
                self.rates = Rates {
                    bitrate_bps: Some((per_second(here.bytes, mark.bytes) * 8.0) as u64),
                    frames_received: Some(per_second(here.frames, mark.frames)),
                    frames_presented: Some(per_second(here.presented, mark.presented)),
                    loss_fraction: loss_fraction(&mark, endpoint),
                    decoded_not_presented: Some(
                        (here.decoded.saturating_sub(mark.decoded))
                            .saturating_sub(here.presented.saturating_sub(mark.presented)),
                    ),
                    delay: delay_of(&mut self.delays),
                };
                self.delays.clear();
            }
            self.mark = Some(here);
        }
        let known = |value: u32| Some(value).filter(|value| *value != 0);
        let stats = SessionStats {
            rtt_us: known(endpoint.srtt_us),
            rtt_min_us: known(endpoint.min_rtt_us),
            bitrate_received_bps: self.rates.bitrate_bps,
            frames_received_per_second: self.rates.frames_received,
            frames_presented_per_second: self.rates.frames_presented,
            loss_fraction: self.rates.loss_fraction,
            frames_decoded_not_presented: self.rates.decoded_not_presented,
            picture_delay_us: self.rates.delay.map(|delay| delay.median_us),
            picture_delay_clock_error_us: self.rates.delay.map(|delay| delay.clock_error_us),
            receive_to_decode_us: picture.receive_to_decode_us,
            receive_to_present_us: picture.receive_to_present_us,
            loss_events: self.ended.0 + endpoint.loss_events,
            frames_recovered: self.ended.1 + endpoint.frames_recovered,
            frames_dropped: self.ended.2 + endpoint.frames_dropped_waiting,
            encoded_width: known(picture.width),
            encoded_height: known(picture.height),
            datagram_size: path.1,
            selected_path: path.0,
            tailscale_path,
            ..SessionStats::default()
        };
        Sample { stats, is_reported }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame_sink::DelaySample;

    const SAMPLE: Duration = Duration::from_millis(250);

    /// Samples every 250 ms from `second` until one is the report, and returns the report's
    /// numbers. Every sample has `picture`'s counts; only the first has `delays`.
    fn one_second_with(
        sampler: &mut Sampler,
        second: u64,
        endpoint: &ViewerStats,
        presented: u64,
        picture: Picture,
        delays: &[DelaySample],
    ) -> SessionStats {
        for index in 0..8 {
            let now = Duration::from_secs(second) + SAMPLE * index;
            sampler.take_delays(|out| {
                if index == 0 {
                    out.extend_from_slice(delays);
                }
            });
            let sample = sampler.running(now, endpoint, presented, picture, (None, None), None);
            if sample.is_reported {
                return sample.stats;
            }
        }
        panic!("one sample in four is the report")
    }

    fn one_second(
        sampler: &mut Sampler,
        second: u64,
        endpoint: &ViewerStats,
        presented: u64,
        picture: Picture,
    ) -> SessionStats {
        one_second_with(sampler, second, endpoint, presented, picture, &[])
    }

    fn shards(received: u64, expected: u64) -> ViewerStats {
        ViewerStats {
            shards_received: received,
            shards_expected: expected,
            ..ViewerStats::default()
        }
    }

    /// 1 - delta received / delta expected between two reports, absent below 50 shards
    /// expected, and never negative.
    #[test]
    fn loss_fraction_is_taken_between_reports_and_absent_for_too_few_shards() {
        let mut sampler = Sampler::default();
        let intervals = [
            // (cumulative received, cumulative expected) -> loss fraction
            ((0, 0), None),
            ((950, 1000), Some(0.05)),
            ((990, 1040), None),
            ((1090, 1140), Some(0.0)),
            // More received than expected (a late shard counted twice) is no negative loss.
            ((1250, 1240), Some(0.0)),
            ((1250, 1340), Some(1.0)),
        ];
        for (second, ((received, expected), loss)) in intervals.into_iter().enumerate() {
            let stats = one_second(
                &mut sampler,
                second as u64,
                &shards(received, expected),
                0,
                Picture::default(),
            );
            match (stats.loss_fraction, loss) {
                (Some(got), Some(want)) => {
                    assert!((got - want).abs() < 1e-9, "second {second}: {got}")
                }
                (got, want) => assert_eq!(got, want, "second {second}"),
            }
        }
    }

    /// An attempt's shard counts start over at 0: the next attempt's first report is
    /// measured from its own start, not from the attempt before.
    #[test]
    fn a_new_attempts_loss_is_measured_from_its_own_counts() {
        let mut sampler = Sampler::default();
        one_second(&mut sampler, 0, &shards(0, 0), 0, Picture::default());
        let first = one_second(&mut sampler, 1, &shards(900, 1000), 0, Picture::default());
        assert!(first
            .loss_fraction
            .is_some_and(|loss| (loss - 0.1).abs() < 1e-9));
        sampler.attempt_ended(&shards(900, 1000));
        one_second(&mut sampler, 2, &shards(0, 0), 0, Picture::default());
        let next = one_second(&mut sampler, 3, &shards(190, 200), 0, Picture::default());
        assert!(next
            .loss_fraction
            .is_some_and(|loss| (loss - 0.05).abs() < 1e-9));
    }

    /// Frames decoded minus frames presented in the interval; a frame presented from the
    /// interval before is no negative count.
    #[test]
    fn decoded_not_presented_counts_the_interval_and_never_goes_below_zero() {
        let mut sampler = Sampler::default();
        let at = |decoded| Picture {
            decoded,
            ..Picture::default()
        };
        let endpoint = ViewerStats::default();
        let stats = one_second(&mut sampler, 0, &endpoint, 0, at(0));
        assert_eq!(stats.frames_decoded_not_presented, Some(0));
        let stats = one_second(&mut sampler, 1, &endpoint, 60, at(100));
        assert_eq!(stats.frames_decoded_not_presented, Some(40));
        let stats = one_second(&mut sampler, 2, &endpoint, 130, at(160));
        assert_eq!(
            stats.frames_decoded_not_presented,
            Some(0),
            "70 shown, 60 decoded"
        );
    }

    /// The median of the interval's delays, with the largest clock error among them, held
    /// until the next report, and absent for an interval nothing was presented in.
    #[test]
    fn picture_delay_is_the_interval_median_with_the_largest_clock_error() {
        let mut sampler = Sampler::default();
        let delays = |delays: &[(u32, u32)]| {
            delays
                .iter()
                .map(|&(delay_us, clock_error_us)| DelaySample {
                    delay_us,
                    clock_error_us,
                })
                .collect::<Vec<_>>()
        };
        let endpoint = ViewerStats::default();
        let stats = one_second_with(
            &mut sampler,
            0,
            &endpoint,
            0,
            Picture::default(),
            &delays(&[
                (9_000, 300),
                (1_000, 700),
                (5_000, 200),
                (50_000, 100),
                (4_000, 100),
            ]),
        );
        assert_eq!(stats.picture_delay_us, Some(5_000));
        assert_eq!(stats.picture_delay_clock_error_us, Some(700));
        // Between reports the last answer stays.
        let held = sampler.running(
            Duration::from_secs(1),
            &endpoint,
            0,
            Picture::default(),
            (None, None),
            None,
        );
        assert!(!held.is_reported);
        assert_eq!(held.stats.picture_delay_us, Some(5_000));
        let stats = one_second(&mut sampler, 2, &endpoint, 0, Picture::default());
        assert_eq!(
            (stats.picture_delay_us, stats.picture_delay_clock_error_us),
            (None, None)
        );
    }
}
