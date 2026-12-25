//! Bytes from the server into 10 ms blocks on one timeline. Plain values in, so it is tested
//! anywhere.

/// Interleaved samples in one block: 10 ms of 48 kHz stereo, left then right.
pub const BLOCK_SAMPLES: usize = 960;

/// One block's length.
const BLOCK_US: i64 = 10_000;

/// Samples of one channel in a microsecond's worth, as a divisor: 48 kHz.
const FRAMES_PER_SECOND: i64 = 48_000;

/// How far the timeline may drift from what the clock says before it starts again from it.
const DRIFT_LIMIT_US: i64 = 40_000;

/// How long the server may give nothing before silence is filled in, and how far behind the
/// clock the fill stays. A sound server hands over what it recorded in pieces of its own
/// period (PipeWire's quantum: 512 to 2048 frames, up to about 43 ms at 48 kHz), and a turn
/// that comes between two pieces hears nothing although sound plays: filling then would put
/// zeros between the samples of one stream. Only a server that stayed silent longer than any
/// such period has stopped giving sound.
const FILL_LAG_US: i64 = 100_000;

/// How long silence is filled in after the server last gave sound: a monitor whose output
/// went idle gives nothing, and the lane takes a gap for a stall.
const SILENCE_LIMIT_US: i64 = 1_000_000;

/// Gathers the server's bytes (signed 16-bit little-endian, interleaved stereo) into blocks,
/// and stamps each with its first sample's time. The samples that arrive at `now` were
/// recorded just before it: the last of them at `now`, and every earlier one a sample's
/// length before the next, so the blocks a piece completes are placed back from `now`, the
/// samples left over for the next block included. The next block follows the one before on
/// the same timeline while the two agree within 40 ms, and none begins less than a block's
/// length before the clock. Times always increase.
#[derive(Default)]
pub struct BlockAssembler {
    samples: Vec<i16>,
    /// Incomplete bytes of a 4-byte interleaved stereo PCM16 frame (`[L_lo, L_hi, R_lo, R_hi]`)
    /// carried across chunk boundaries and silence gaps so the open stream stays aligned.
    tail: [u8; 4],
    tail_len: usize,
    /// Where the next block begins on the timeline.
    next_us: Option<i64>,
    last_us: Option<i64>,
    /// When the server last gave sound.
    heard_us: Option<i64>,
}

impl BlockAssembler {
    /// Takes `bytes` that arrived at `now_us`, and hands on every block they complete.
    pub fn push(
        &mut self,
        bytes: &[u8],
        now_us: i64,
        mut emit: impl FnMut(&[i16; BLOCK_SAMPLES], i64),
    ) {
        if bytes.is_empty() {
            return;
        }
        if self
            .heard_us
            .is_some_and(|prev| now_us.saturating_sub(prev) > SILENCE_LIMIT_US)
        {
            self.samples.clear();
            self.next_us = None;
        }
        self.heard_us = Some(now_us);
        let mut completed: Vec<[i16; BLOCK_SAMPLES]> = Vec::new();
        let mut bytes = bytes;
        if self.tail_len > 0 {
            let need = 4 - self.tail_len;
            let take = need.min(bytes.len());
            self.tail[self.tail_len..self.tail_len + take].copy_from_slice(&bytes[..take]);
            self.tail_len += take;
            bytes = &bytes[take..];
            if self.tail_len == 4 {
                let left = i16::from_le_bytes([self.tail[0], self.tail[1]]);
                let right = i16::from_le_bytes([self.tail[2], self.tail[3]]);
                self.tail_len = 0;
                self.take_sample(left, &mut completed);
                self.take_sample(right, &mut completed);
            }
        }
        let (frames, rest) = bytes.as_chunks::<4>();
        for frame in frames {
            let left = i16::from_le_bytes([frame[0], frame[1]]);
            let right = i16::from_le_bytes([frame[2], frame[3]]);
            self.take_sample(left, &mut completed);
            self.take_sample(right, &mut completed);
        }
        if !rest.is_empty() {
            self.tail[..rest.len()].copy_from_slice(rest);
            self.tail_len = rest.len();
        }
        // The samples after the last completed block were recorded last.
        let left_over_us = duration_us(self.samples.len());
        let count = completed.len() as i64;
        for (index, block) in completed.iter().enumerate() {
            let latest = now_us - left_over_us - (count - index as i64) * BLOCK_US;
            let at = self.stamp(latest, now_us);
            emit(block, at);
        }
    }

    fn take_sample(&mut self, sample: i16, completed: &mut Vec<[i16; BLOCK_SAMPLES]>) {
        self.samples.push(sample);
        if self.samples.len() == BLOCK_SAMPLES {
            completed.push(self.samples[..].try_into().expect("a block"));
            self.samples.clear();
        }
    }

    /// While the server has given nothing for longer than any period it hands sound over
    /// in, blocks of zeros go on from where it ended, up to that far behind `now_us`, for a
    /// second at most. A partial block is completed with zeros first.
    pub fn idle(&mut self, now_us: i64, mut emit: impl FnMut(&[i16; BLOCK_SAMPLES], i64)) {
        let (Some(heard), Some(next)) = (self.heard_us, self.next_us) else {
            return;
        };
        let silent_for = now_us.saturating_sub(heard);
        if silent_for > SILENCE_LIMIT_US {
            self.samples.clear();
            self.next_us = None;
            return;
        }
        if silent_for <= FILL_LAG_US {
            return;
        }
        let until = now_us - FILL_LAG_US;
        let mut at = next;
        while at + BLOCK_US <= until {
            self.samples.resize(BLOCK_SAMPLES, 0);
            let block: [i16; BLOCK_SAMPLES] = self.samples[..].try_into().expect("a block");
            self.samples.clear();
            self.next_us = Some(at + BLOCK_US);
            self.last_us = Some(at);
            emit(&block, at);
            at += BLOCK_US;
        }
    }

    /// The time of the next block, whose samples began about `latest` by the clock read at
    /// `now_us`. The timeline goes on while it agrees with that within the drift limit, so
    /// the jitter of the server's hand-over does not reach the stamps, and a block whose
    /// samples are all in hand began at least a block's length before `now_us`.
    fn stamp(&mut self, latest: i64, now_us: i64) -> i64 {
        let mut at = match self.next_us {
            Some(next) if (next - latest).abs() <= DRIFT_LIMIT_US => next,
            _ => latest,
        };
        at = at.min(now_us - BLOCK_US);
        if let Some(last) = self.last_us {
            at = at.max(last + 1);
        }
        self.next_us = Some(at + BLOCK_US);
        self.last_us = Some(at);
        at
    }
}

/// How long `samples` interleaved stereo samples last.
fn duration_us(samples: usize) -> i64 {
    (samples as i64 / 2) * 1_000_000 / FRAMES_PER_SECOND
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(samples: usize, value: i16) -> Vec<u8> {
        (0..samples).flat_map(|_| value.to_le_bytes()).collect()
    }

    fn collect(assembler: &mut BlockAssembler, chunk: &[u8], now: i64) -> Vec<(i16, i64)> {
        let mut out = Vec::new();
        assembler.push(chunk, now, |block, at| out.push((block[0], at)));
        out
    }

    fn idle(assembler: &mut BlockAssembler, now: i64) -> Vec<(bool, i64)> {
        let mut out = Vec::new();
        assembler.idle(now, |block, at| {
            out.push((block.iter().all(|sample| *sample == 0), at))
        });
        out
    }

    /// The pieces the server handed sound over in on the computer that showed the fault, in
    /// samples of interleaved stereo with how long each lasts: 960 frames, the capture
    /// stream's own period, and 512, the graph's (10.67 ms, rounded down to the clock's
    /// microsecond).
    const PIECES: [(usize, i64); 2] = [(1920, 20_000), (1024, 10_666)];

    /// A block that a split byte completes is stamped as it completes, and blocks handed
    /// over together are stamped back from the clock, 10 ms apart, never ahead of it.
    #[test]
    fn blocks_follow_one_timeline_and_never_lie_ahead_of_the_clock() {
        let mut assembler = BlockAssembler::default();
        // Half a block, then the rest with a byte split across two chunks.
        assert!(collect(&mut assembler, &bytes(480, 7), 1_000_000).is_empty());
        let mut rest = bytes(480, 7);
        let last = rest.pop().unwrap();
        assert!(collect(&mut assembler, &rest, 1_005_000).is_empty());
        assert_eq!(
            collect(&mut assembler, &[last], 1_010_000),
            [(7, 1_000_000)]
        );
        // The next block arrives a little late: it keeps the timeline.
        assert_eq!(
            collect(&mut assembler, &bytes(960, 9), 1_021_000),
            [(9, 1_010_000)]
        );
        // After a long gap, eight blocks at once: stamped back from the clock, 10 ms apart.
        let burst = collect(&mut assembler, &bytes(960 * 8, 4), 2_000_000);
        let times: Vec<i64> = burst.iter().map(|(_, at)| *at).collect();
        assert_eq!(
            times,
            (0..8).map(|i| 1_920_000 + i * 10_000).collect::<Vec<_>>()
        );
    }

    /// The fault heard on a Raspberry Pi: the server hands sound over in pieces of 512
    /// frames, and the capture loop's turns come between them. Not one block of zeros goes
    /// between the samples while sound plays, and the blocks keep one 10 ms timeline.
    #[test]
    fn turns_between_the_servers_pieces_put_no_silence_into_the_sound() {
        for (piece, piece_us) in PIECES {
            let mut assembler = BlockAssembler::default();
            let mut sent = Vec::new();
            let mut now = 1_000_000;
            for _ in 0..300 {
                now += piece_us;
                assembler.push(&bytes(piece, 3), now, |block, at| sent.push((block[0], at)));
                // Turns that heard nothing, between this piece and the next.
                for turn in [piece_us / 2, piece_us - 1] {
                    assembler.idle(now + turn, |block, at| sent.push((block[0], at)));
                }
            }
            let expected = 300 * piece / BLOCK_SAMPLES;
            assert_eq!(sent.len(), expected, "{piece}");
            assert!(
                sent.iter().all(|(sample, _)| *sample == 3),
                "zeros went in: {piece}"
            );
            // 10 ms apart, give or take the microsecond that rounding a piece's length to
            // the clock's leaves.
            let steps = sent.windows(2).map(|pair| pair[1].1 - pair[0].1);
            assert!(
                steps
                    .into_iter()
                    .all(|step| (9_990..=10_010).contains(&step)),
                "{piece}"
            );
        }
    }

    /// A server that stops giving sound is filled in with zeros once it has been silent
    /// longer than any period it hands sound over in, from where it ended, for a second.
    #[test]
    fn silence_fills_a_stopped_stream_for_a_second_and_then_stops() {
        let mut assembler = BlockAssembler::default();
        // Nothing heard yet: nothing to continue.
        assert!(idle(&mut assembler, 500_000).is_empty());
        collect(&mut assembler, &bytes(960, 5), 1_000_000);
        collect(&mut assembler, &bytes(100, 5), 1_000_000);
        // Within a period of the server's: nothing yet.
        assert!(idle(&mut assembler, 1_090_000).is_empty());
        // 125 ms later: the partial block and one more, up to 100 ms behind the clock.
        assert_eq!(
            idle(&mut assembler, 1_125_000),
            [(false, 1_000_000), (true, 1_010_000)]
        );
        // Long after the last sound: nothing more.
        assert!(idle(&mut assembler, 2_500_000).is_empty());
    }

    /// Resuming with a sub-block chunk after a long silence (whether or not `idle` ran during the
    /// gap) must never trigger a synchronous flood of backdated silence blocks.
    #[test]
    fn short_chunk_after_long_silence_does_not_flood_backdated_blocks() {
        for idle_during_gap in [true, false] {
            let mut assembler = BlockAssembler::default();
            assert_eq!(
                collect(&mut assembler, &bytes(960, 5), 1_000_000),
                [(5, 990_000)]
            );
            if idle_during_gap {
                assert!(idle(&mut assembler, 2_500_000).is_empty());
            }
            // One hour later, a 128-frame (256-sample) PipeWire quantum arrives (< 1 full block).
            let hour_later = 1_000_000 + 3_600_000_000;
            assert!(collect(&mut assembler, &bytes(256, 7), hour_later).is_empty());
            // 150 ms after the short chunk: must not flood ~360,000 backdated silence blocks.
            assert!(
                idle(&mut assembler, hour_later + 150_000).is_empty(),
                "idle_during_gap={idle_during_gap}"
            );
            // Completing the block stamps it on the current clock, strictly after the old block.
            let resumed = collect(&mut assembler, &bytes(960 - 256, 7), hour_later + 160_000);
            assert_eq!(resumed, [(7, hour_later + 150_000)]);
        }
    }

    /// Partial PCM16 bytes and stereo frames carried across silence fill or a long silence reset
    /// stay byte- and channel-aligned when the open stream resumes.
    #[test]
    fn silence_gaps_preserve_pcm16_byte_and_stereo_frame_alignment() {
        let stereo_frames = |count: usize, left: i16, right: i16| -> Vec<u8> {
            (0..count)
                .flat_map(|_| {
                    let [l0, l1] = left.to_le_bytes();
                    let [r0, r1] = right.to_le_bytes();
                    [l0, l1, r0, r1]
                })
                .collect()
        };

        for gap_us in [150_000_i64, 2_500_000_i64] {
            let mut assembler = BlockAssembler::default();
            assert_eq!(
                collect(
                    &mut assembler,
                    &stereo_frames(480, 0x1122, 0x3344),
                    1_000_000
                )
                .len(),
                1
            );
            // Push 10 complete stereo frames plus 3 bytes of the next frame (L + low byte of R).
            let mut split = stereo_frames(11, 0x1122, 0x3344);
            let missing_high = split.pop().unwrap();
            assert!(collect(&mut assembler, &split, 1_005_000).is_empty());
            let _ = idle(&mut assembler, 1_005_000 + gap_us);

            // Stream resumes with the remaining high byte of R, then 479 complete stereo frames.
            let mut resume = vec![missing_high];
            resume.extend_from_slice(&stereo_frames(479, 0x5566, 0x7788));
            let mut blocks = Vec::new();
            assembler.push(&resume, 1_005_000 + gap_us + 10_000, |block, at| {
                blocks.push((*block, at));
            });
            assert_eq!(blocks.len(), 1, "gap_us={gap_us}");
            let (block, _) = &blocks[0];
            assert_eq!((block[0], block[1]), (0x1122, 0x3344), "gap_us={gap_us}");
            assert_eq!((block[2], block[3]), (0x5566, 0x7788), "gap_us={gap_us}");
            assert_eq!(
                (block[BLOCK_SAMPLES - 2], block[BLOCK_SAMPLES - 1]),
                (0x5566, 0x7788),
                "gap_us={gap_us}"
            );
        }
    }
}
