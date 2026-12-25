//! The host's silence rule (§5.3): after [`AUDIO_SILENCE_HOLD_MS`] of silent blocks the
//! encoder thread sends three PAUSE packets and then neither encodes nor sends, until the
//! first block that is not silent, which resumes with RESET.
//!
//! A block is silent when no sample's magnitude is above [`AUDIO_SILENCE_PEAK`]: all zeros,
//! while the peak is 0. [`Silence`] judges each block and counts the run; the encoder thread
//! keeps the packets: the blocks for which it first answers paused are the three sent with
//! PAUSE (still encoded, so seq goes on through them), the ones after are neither encoded
//! nor sent, and the first block it answers not paused for after a pause is sent with RESET.

use crate::{AUDIO_FRAME_MS, AUDIO_SILENCE_HOLD_MS, AUDIO_SILENCE_PEAK, FRAME_SAMPLES};

/// The hold in blocks: 20 of 10 ms.
const HOLD_BLOCKS: u32 = AUDIO_SILENCE_HOLD_MS / AUDIO_FRAME_MS;

#[derive(Debug, Default)]
pub struct Silence {
    /// Silent blocks in a row up to the last one taken, saturating.
    silent_blocks: u32,
}

impl Silence {
    pub fn new() -> Self {
        Self::default()
    }

    /// Takes the next capture block, and says whether the thread is paused from it on: the
    /// block is silent and so were the [`AUDIO_SILENCE_HOLD_MS`] of blocks before it.
    pub fn is_paused_after(&mut self, block: &[i16; FRAME_SAMPLES]) -> bool {
        let is_silent = !block
            .iter()
            .any(|sample| sample.unsigned_abs() > AUDIO_SILENCE_PEAK);
        self.silent_blocks = if is_silent {
            self.silent_blocks.saturating_add(1)
        } else {
            0
        };
        self.silent_blocks > HOLD_BLOCKS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SILENT: [i16; FRAME_SAMPLES] = [0; FRAME_SAMPLES];
    /// Blocks in the hold: 200 ms of 10 ms blocks.
    const HOLD: usize = 20;

    fn with_sample(value: i16) -> [i16; FRAME_SAMPLES] {
        let mut block = SILENT;
        block[FRAME_SAMPLES / 2 + 1] = value;
        block
    }

    #[test]
    fn the_hold_of_silent_blocks_is_sent_and_the_block_after_it_pauses() {
        let mut silence = Silence::new();
        for block in 1..=HOLD {
            assert!(
                !silence.is_paused_after(&SILENT),
                "silent block {block} is in the hold"
            );
        }
        for block in HOLD + 1..HOLD + 50 {
            assert!(
                silence.is_paused_after(&SILENT),
                "silent block {block} is past the hold"
            );
        }
    }

    #[test]
    fn the_first_block_with_sound_resumes_and_the_hold_starts_over() {
        let mut silence = Silence::new();
        for _ in 0..HOLD + 10 {
            silence.is_paused_after(&SILENT);
        }
        let sound = AUDIO_SILENCE_PEAK as i16 + 1;
        assert!(
            !silence.is_paused_after(&with_sample(sound)),
            "the first sound is sent"
        );
        for block in 1..=HOLD {
            assert!(
                !silence.is_paused_after(&SILENT),
                "silent block {block} after sound"
            );
        }
        assert!(silence.is_paused_after(&SILENT));
    }

    #[test]
    fn dither_at_or_below_silence_peak_stays_silent_and_sound_above_resumes() {
        let peak = AUDIO_SILENCE_PEAK as i16;
        for dither in [0, 1, -1, peak, -peak] {
            let mut silence = Silence::new();
            for _ in 0..HOLD {
                assert!(
                    !silence.is_paused_after(&with_sample(dither)),
                    "dither {dither}"
                );
            }
            assert!(
                silence.is_paused_after(&with_sample(dither)),
                "dither {dither} within AUDIO_SILENCE_PEAK must still pause"
            );
        }
        for value in [peak + 1, -(peak + 1), i16::MAX, i16::MIN] {
            let mut silence = Silence::new();
            for _ in 0..HOLD {
                silence.is_paused_after(&SILENT);
            }
            assert!(
                !silence.is_paused_after(&with_sample(value)),
                "sample {value}"
            );
            for _ in 0..HOLD {
                assert!(
                    !silence.is_paused_after(&SILENT),
                    "sample {value} restarted the hold"
                );
            }
            assert!(
                silence.is_paused_after(&SILENT),
                "sample {value}: the new hold ends"
            );
        }
    }
}
