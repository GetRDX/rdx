//! The audio challenge's sound, for the tests that play it (`scripts/audio_challenge.mjs`):
//! what `encodeAudioChallengeWav` writes, as fractions of full scale.

use std::f64::consts::TAU;

/// Frames at 48 kHz: the lead, one tone, the gap between tones, the tail, and the ramp
/// in and out of a tone.
const LEAD: usize = 14_400;
const TONE: usize = 31_200;
const GAP: usize = 7_200;
const TAIL: usize = 14_400;
const RAMP: usize = 384;
const AMPLITUDE: f64 = 0.025;

/// The left and right samples of the challenge of `steps` (left then right frequency in
/// Hz), rounded to 16 bits as the script rounds them.
pub(crate) fn pcm(steps: &[(u16, u16)]) -> (Vec<f32>, Vec<f32>) {
    let frames = LEAD + TAIL + steps.len() * TONE + (steps.len() - 1) * GAP;
    let (mut left, mut right) = (vec![0.0f32; frames], vec![0.0f32; frames]);
    for (index, &(left_hz, right_hz)) in steps.iter().enumerate() {
        let first = LEAD + index * (TONE + GAP);
        for frame in 0..TONE {
            let ramp = (frame as f64 / RAMP as f64).min(((TONE - 1 - frame) as f64) / RAMP as f64);
            let scale = ramp.min(1.0) * AMPLITUDE * 32767.0;
            let phase = TAU * frame as f64 / 48_000.0;
            let sample =
                |hz: u16| ((scale * (phase * f64::from(hz)).sin()).round() / 32768.0) as f32;
            left[first + frame] = sample(left_hz);
            right[first + frame] = sample(right_hz);
        }
    }
    (left, right)
}
