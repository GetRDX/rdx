//! A slip (§6.1): one 5 ms segment of a decoded frame removed or repeated, joined with a
//! 2.5 ms crossfade where the frame is quietest.

use crate::{FRAME_LEN, LOW_DATA_FRAME_LEN};

/// 5 ms and 2.5 ms, in frames of two samples.
const SEGMENT: usize = FRAME_LEN / 2;
const CROSSFADE: usize = FRAME_LEN / 4;

/// The longest frame a slip gives: a repeated 5 ms segment on a 20 ms frame.
pub(crate) const LONGEST: usize = LOW_DATA_FRAME_LEN + SEGMENT;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Slip {
    /// The level is too high: the frame plays 5 ms short.
    Remove,
    /// The level is too low: the frame plays 5 ms long.
    Repeat,
}

fn energy(frame: &[f32], at: usize) -> f64 {
    f64::from(frame[2 * at]).powi(2) + f64::from(frame[2 * at + 1]).powi(2)
}

/// Where the two stretches the crossfade joins, `at..at + 2.5 ms` and the same 5 ms later,
/// hold the least energy together.
fn quietest(frame: &[f32], frame_len: usize) -> usize {
    let last_start = frame_len - SEGMENT - CROSSFADE;
    let joined = |at: usize| energy(frame, at) + energy(frame, at + SEGMENT);
    let mut sum: f64 = (0..CROSSFADE).map(joined).sum();
    let (mut best, mut best_at) = (sum, 0);
    for at in 1..=last_start {
        sum += joined(at + CROSSFADE - 1) - joined(at - 1);
        if sum < best {
            (best, best_at) = (sum, at);
        }
    }
    best_at
}

/// Writes `frame` (`frame_len` stereo pairs: 10 ms or 20 ms) into `out` changed by `slip`, and
/// gives its length in frames of two.
pub(super) fn apply(
    slip: Slip,
    frame: &[f32],
    frame_len: usize,
    out: &mut [f32; 2 * LONGEST],
) -> usize {
    let at = quietest(frame, frame_len);
    // `from` fades out into `into` over the crossfade, written at `out_at`.
    let mut fade = |out_at: usize, from: usize, into: usize| {
        for index in 0..CROSSFADE {
            let weight = (index as f32 + 0.5) / CROSSFADE as f32;
            for side in 0..2 {
                out[2 * (out_at + index) + side] = frame[2 * (from + index) + side]
                    * (1.0 - weight)
                    + frame[2 * (into + index) + side] * weight;
            }
        }
    };
    match slip {
        Slip::Remove => {
            fade(at, at, at + SEGMENT);
            let tail = &frame[2 * (at + SEGMENT + CROSSFADE)..2 * frame_len];
            out[..2 * at].copy_from_slice(&frame[..2 * at]);
            out[2 * (at + CROSSFADE)..2 * (at + CROSSFADE) + tail.len()].copy_from_slice(tail);
            frame_len - SEGMENT
        }
        Slip::Repeat => {
            fade(at + SEGMENT, at + SEGMENT, at);
            let tail = &frame[2 * (at + CROSSFADE)..2 * frame_len];
            let tail_at = 2 * (at + SEGMENT + CROSSFADE);
            out[..2 * (at + SEGMENT)].copy_from_slice(&frame[..2 * (at + SEGMENT)]);
            out[tail_at..tail_at + tail.len()].copy_from_slice(tail);
            frame_len + SEGMENT
        }
    }
}

fn quietest_mono(frame: &[f32], frame_len: usize) -> usize {
    let last_start = frame_len - SEGMENT - CROSSFADE;
    let joined = |at: usize| f64::from(frame[at]).powi(2) + f64::from(frame[at + SEGMENT]).powi(2);
    let mut sum: f64 = (0..CROSSFADE).map(joined).sum();
    let (mut best, mut best_at) = (sum, 0);
    for at in 1..=last_start {
        sum += joined(at + CROSSFADE - 1) - joined(at - 1);
        if sum < best {
            (best, best_at) = (sum, at);
        }
    }
    best_at
}

pub(crate) fn apply_mono(
    slip: Slip,
    frame: &[f32],
    frame_len: usize,
    out: &mut [f32; LONGEST],
) -> usize {
    let at = quietest_mono(frame, frame_len);
    let mut fade = |out_at: usize, from: usize, into: usize| {
        for index in 0..CROSSFADE {
            let weight = (index as f32 + 0.5) / CROSSFADE as f32;
            out[out_at + index] =
                frame[from + index] * (1.0 - weight) + frame[into + index] * weight;
        }
    };
    match slip {
        Slip::Remove => {
            fade(at, at, at + SEGMENT);
            let tail = &frame[at + SEGMENT + CROSSFADE..frame_len];
            out[..at].copy_from_slice(&frame[..at]);
            out[at + CROSSFADE..at + CROSSFADE + tail.len()].copy_from_slice(tail);
            frame_len - SEGMENT
        }
        Slip::Repeat => {
            fade(at + SEGMENT, at + SEGMENT, at);
            let tail = &frame[at + CROSSFADE..frame_len];
            let tail_at = at + SEGMENT + CROSSFADE;
            out[..at + SEGMENT].copy_from_slice(&frame[..at + SEGMENT]);
            out[tail_at..tail_at + tail.len()].copy_from_slice(tail);
            frame_len + SEGMENT
        }
    }
}

pub(crate) fn rms_mono(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let energy: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    (energy / samples.len() as f64).sqrt() as f32
}
