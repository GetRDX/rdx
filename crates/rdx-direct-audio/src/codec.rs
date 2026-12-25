//! The Opus encoder and decoder (§3): the reference libopus 1.6.1, linked statically through
//! `opus` on `opusic-sys`, at 48 kHz stereo in 10 ms frames, `RESTRICTED_LOWDELAY` (CELT only,
//! 2.5 ms look-ahead), music, fullband, constant rate, complexity
//! [`AUDIO_COMPLEXITY`](crate::AUDIO_COMPLEXITY), in-band FEC and DTX off.
//!
//! The decoder's calls run in the output device's callback: none of them allocates or locks
//! (probe P2 counted no allocator or lock call in 10 000 decodes of the bundled build,
//! concealment and resets included). Nothing here logs a sample or a frame.

use opus::{Application, Bandwidth, Bitrate, Channels, ErrorCode, Signal};

use crate::body::PRIMARY_MAX_LEN;
use crate::{
    AUDIO_BITRATE_BPS, AUDIO_COMPLEXITY, AUDIO_LOW_DATA_BITRATE_BPS, FRAME_LEN, FRAME_SAMPLES,
    LOW_DATA_FRAME_LEN, LOW_DATA_FRAME_SAMPLES, SAMPLE_RATE,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodecError {
    /// libopus refused, with its error code.
    Opus(i32),
    /// The frame does not decode to the expected frame duration.
    Duration,
    /// The packet carries no SILK/Hybrid in-band LBRR FEC data.
    NoFec,
}

/// libopus's error, by its code alone (the crate's error also names the C function).
fn refused(error: opus::Error) -> CodecError {
    CodecError::Opus(error.code() as i32)
}

/// The host's encoder of one attempt (§5.2: a fresh encoder for each attempt).
pub struct Encoder {
    opus: opus::Encoder,
}

impl Encoder {
    /// An encoder at the full point.
    pub fn new() -> Result<Self, CodecError> {
        let mut opus = opus::Encoder::new(SAMPLE_RATE, Channels::Stereo, Application::LowDelay)
            .map_err(refused)?;
        let complexity = i32::from(AUDIO_COMPLEXITY);
        opus.set_vbr(false).map_err(refused)?;
        opus.set_signal(Signal::Music).map_err(refused)?;
        opus.set_bandwidth(Bandwidth::Fullband).map_err(refused)?;
        opus.set_inband_fec(false).map_err(refused)?;
        opus.set_dtx(false).map_err(refused)?;
        opus.set_complexity(complexity).map_err(refused)?;
        let mut encoder = Self { opus };
        encoder.set_bitrate(AUDIO_BITRATE_BPS)?;
        Ok(encoder)
    }

    /// Negotiated low-data 20 ms encoder for metered / cellular / low-rate links: 48 kHz stereo
    /// at [`AUDIO_LOW_DATA_BITRATE_BPS`] (40 kbps, configurable 32–48 kbps) in SILK Wideband with
    /// Opus in-band LBRR FEC enabled (`Application::Voip` + `Signal::Voice` + `Bandwidth::Wideband`
    /// ensures libopus stays in SILK mode `< 16` and actually embeds LBRR rather than switching to
    /// CELT-only on tones or music).
    pub fn new_low_data() -> Result<Self, CodecError> {
        let mut opus = opus::Encoder::new(SAMPLE_RATE, Channels::Stereo, Application::Voip)
            .map_err(refused)?;
        let complexity = i32::from(AUDIO_COMPLEXITY);
        opus.set_vbr(true).map_err(refused)?;
        opus.set_signal(Signal::Voice).map_err(refused)?;
        opus.set_bandwidth(Bandwidth::Wideband).map_err(refused)?;
        opus.set_inband_fec(true).map_err(refused)?;
        opus.set_packet_loss_perc(10).map_err(refused)?;
        opus.set_dtx(false).map_err(refused)?;
        opus.set_complexity(complexity).map_err(refused)?;
        let mut encoder = Self { opus };
        encoder.set_bitrate(AUDIO_LOW_DATA_BITRATE_BPS)?;
        Ok(encoder)
    }

    /// Encodes one capture block of interleaved PCM16 into `out` and gives the frame's
    /// length, 1 to [`PRIMARY_MAX_LEN`]: at constant rate, the bitrate's share of 10 ms.
    pub fn encode(
        &mut self,
        block: &[i16; FRAME_SAMPLES],
        out: &mut [u8; PRIMARY_MAX_LEN],
    ) -> Result<usize, CodecError> {
        self.opus.encode(block, out).map_err(refused)
    }

    /// Encodes one 20 ms low-data block (two 10 ms capture blocks concatenated) into `out`.
    pub fn encode_20ms(
        &mut self,
        block: &[i16; LOW_DATA_FRAME_SAMPLES],
        out: &mut [u8; PRIMARY_MAX_LEN],
    ) -> Result<usize, CodecError> {
        self.opus.encode(block, out).map_err(refused)
    }

    /// The bitrate from the next frame on, with no reset, so the stream stays continuous
    /// (§5.5).
    pub fn set_bitrate(&mut self, bps: u32) -> Result<(), CodecError> {
        let bps = i32::try_from(bps).map_err(|_| CodecError::Opus(ErrorCode::BadArg as i32))?;
        self.opus.set_bitrate(Bitrate::Bits(bps)).map_err(refused)
    }

    /// Updates expected packet loss percentage (0..=100) for Opus in-band LBRR FEC tuning.
    pub fn set_packet_loss_perc(&mut self, percent: i32) -> Result<(), CodecError> {
        self.opus
            .set_packet_loss_perc(percent.clamp(0, 100))
            .map_err(refused)
    }
}

/// Reads one RFC 6716 §3.2.1 Opus frame length coding at `*pos` and advances `*pos`.
fn read_opus_frame_len(packet: &[u8], pos: &mut usize) -> Option<usize> {
    let first = *packet.get(*pos)?;
    *pos += 1;
    if first < 252 {
        Some(usize::from(first))
    } else {
        let second = *packet.get(*pos)?;
        *pos += 1;
        Some(usize::from(first) + 4 * usize::from(second))
    }
}

/// Returns the payload slice of the first Opus frame inside `packet` per RFC 6716 §3.2, without
/// allocating. Returns `None` if `packet` is empty or structurally truncated.
fn first_opus_frame(packet: &[u8]) -> Option<&[u8]> {
    let &toc = packet.first()?;
    match toc & 0x03 {
        // Code 0: 1 frame in packet (§3.2.2).
        0 => Some(&packet[1..]),
        // Code 1: 2 equal-size frames (§3.2.3).
        1 => {
            let payload = &packet[1..];
            if !payload.len().is_multiple_of(2) {
                return None;
            }
            Some(&payload[..payload.len() / 2])
        }
        // Code 2: 2 different-size frames (§3.2.4).
        2 => {
            let mut pos = 1;
            let len0 = read_opus_frame_len(packet, &mut pos)?;
            let end = pos.checked_add(len0)?;
            (end <= packet.len()).then(|| &packet[pos..end])
        }
        // Code 3: arbitrary frame count M (§3.2.5).
        _ => {
            let count_byte = *packet.get(1)?;
            let count = usize::from(count_byte & 0x3f);
            if count == 0 {
                return None;
            }
            let vbr = (count_byte & 0x80) != 0;
            let padded = (count_byte & 0x40) != 0;
            let mut pos = 2;
            let mut padding = 0usize;
            if padded {
                loop {
                    let p = *packet.get(pos)?;
                    pos += 1;
                    if p == 255 {
                        padding = padding.checked_add(254)?;
                    } else {
                        padding = padding.checked_add(usize::from(p))?;
                        break;
                    }
                }
            }
            let payload_end = packet.len().checked_sub(padding)?;
            if pos > payload_end {
                return None;
            }
            if vbr {
                if count == 1 {
                    return Some(&packet[pos..payload_end]);
                }
                let mut len0 = 0usize;
                let mut total_explicit = 0usize;
                for idx in 0..(count - 1) {
                    let len = read_opus_frame_len(packet, &mut pos)?;
                    if idx == 0 {
                        len0 = len;
                    }
                    total_explicit = total_explicit.checked_add(len)?;
                }
                if pos.checked_add(total_explicit)? > payload_end {
                    return None;
                }
                let end = pos.checked_add(len0)?;
                Some(&packet[pos..end])
            } else {
                let avail = payload_end - pos;
                if !avail.is_multiple_of(count) {
                    return None;
                }
                Some(&packet[pos..pos + avail / count])
            }
        }
    }
}

/// Returns whether `packet` is a valid SILK or Hybrid Opus packet (RFC 6716 §3.1 TOC config
/// `< 16`) whose first frame carries an active RFC 6716 §4.2.3 LBRR flag. Runs lock-free and
/// allocation-free so the audio output callback can avoid misclassifying libopus PLC as FEC.
pub fn packet_has_lbrr(packet: &[u8]) -> bool {
    let Some(&toc) = packet.first() else {
        return false;
    };
    let config = toc >> 3;
    // Configs 16..=31 are CELT-only (RFC 6716 §3.1) and never carry SILK LBRR.
    if config >= 16 {
        return false;
    }
    let stereo = (toc & 0x04) != 0;
    let Some(first_frame) = first_opus_frame(packet) else {
        return false;
    };
    let Some(&header_byte) = first_frame.first() else {
        return false;
    };
    // Number of 10/20 ms SILK frames inside one Opus frame (RFC 6716 §3.1 Table 2):
    // SILK-only (0..12): 10ms->1, 20ms->1, 40ms->2, 60ms->3; Hybrid (12..16): 10ms/20ms->1.
    let silk_frames: u32 = if config < 12 {
        match config & 0x03 {
            0 | 1 => 1,
            2 => 2,
            _ => 3,
        }
    } else {
        1
    };
    // RFC 6716 §4.2.3 MSB-first header bits:
    //   mono:   [silk_frames VAD bits][1 LBRR bit]
    //   stereo: [silk_frames mid VAD][1 mid LBRR][silk_frames side VAD][1 side LBRR]
    let mid_lbrr = 0x80u8 >> silk_frames;
    let mask = if stereo {
        mid_lbrr | (0x80u8 >> (2 * silk_frames + 1))
    } else {
        mid_lbrr
    };
    (header_byte & mask) != 0
}

/// Whether an AUDIO packet should carry a redundant copy of the previous frame:
/// - On lossless paths (`p_level <= 0.0`), skips full-frame duplication to save bandwidth.
/// - In low-data 20 ms mode (which already embeds Opus in-band LBRR FEC), adds conditional
///   1-frame duplication once loss reaches 1 %.
/// - In 10 ms full mode, enables 1-frame redundancy as soon as any loss is observed (`p_level > 0.0`).
pub fn should_send_redundant(p_level: f64, low_data: bool) -> bool {
    if low_data {
        p_level >= 0.01
    } else {
        p_level > 0.0
    }
}

/// The viewer's decoder of one session. Its calls run in the output device's callback, so
/// none may allocate or lock (§13; probe P2 checked the bundled build).
pub struct Decoder {
    opus: opus::Decoder,
}

impl Decoder {
    pub fn new() -> Result<Self, CodecError> {
        let opus = opus::Decoder::new(SAMPLE_RATE, Channels::Stereo).map_err(refused)?;
        Ok(Self { opus })
    }

    /// Decodes one frame into one frame of interleaved `f32`; `None` conceals a lost one.
    /// A frame that is not one 10 ms frame is refused before the decoder reads it, so the
    /// stream is as it was; after any error `out` is not a frame to play.
    pub fn decode(
        &mut self,
        frame: Option<&[u8]>,
        out: &mut [f32; FRAME_SAMPLES],
    ) -> Result<(), CodecError> {
        let input = match frame {
            Some(frame) => {
                let samples = opus::packet::get_nb_samples(frame, SAMPLE_RATE).map_err(refused)?;
                if samples != FRAME_LEN {
                    return Err(CodecError::Duration);
                }
                frame
            }
            // The crate conceals for an empty input; a frame is never empty (it was refused
            // above), so only `None` reaches this.
            None => &[],
        };
        match self.opus.decode_float(input, out, false).map_err(refused)? {
            FRAME_LEN => Ok(()),
            _ => Err(CodecError::Duration),
        }
    }

    /// Decodes one negotiated 20 ms frame into interleaved `f32`; `None` conceals a lost 20 ms frame.
    pub fn decode_20ms(
        &mut self,
        frame: Option<&[u8]>,
        out: &mut [f32; LOW_DATA_FRAME_SAMPLES],
    ) -> Result<(), CodecError> {
        let input = match frame {
            Some(frame) => {
                let samples = opus::packet::get_nb_samples(frame, SAMPLE_RATE).map_err(refused)?;
                if samples != LOW_DATA_FRAME_LEN {
                    return Err(CodecError::Duration);
                }
                frame
            }
            None => &[],
        };
        match self.opus.decode_float(input, out, false).map_err(refused)? {
            LOW_DATA_FRAME_LEN => Ok(()),
            _ => Err(CodecError::Duration),
        }
    }

    /// Recovers a lost 20 ms frame using the in-band LBRR FEC embedded in the following 20 ms packet.
    /// Returns [`CodecError::NoFec`] without calling libopus when `next_frame` is CELT-only or has
    /// no active RFC 6716 §4.2.3 LBRR flag (so callers never misclassify libopus PLC as FEC).
    pub fn decode_20ms_fec(
        &mut self,
        next_frame: &[u8],
        out: &mut [f32; LOW_DATA_FRAME_SAMPLES],
    ) -> Result<(), CodecError> {
        let samples = opus::packet::get_nb_samples(next_frame, SAMPLE_RATE).map_err(refused)?;
        if samples != LOW_DATA_FRAME_LEN {
            return Err(CodecError::Duration);
        }
        let is_20ms_silk_or_hybrid = next_frame
            .first()
            .is_some_and(|&toc| matches!(toc >> 3, 1 | 5 | 9 | 13 | 15));
        if !is_20ms_silk_or_hybrid || !packet_has_lbrr(next_frame) {
            return Err(CodecError::NoFec);
        }
        match self
            .opus
            .decode_float(next_frame, out, true)
            .map_err(refused)?
        {
            LOW_DATA_FRAME_LEN => Ok(()),
            _ => Err(CodecError::Duration),
        }
    }

    /// RESET, and unmute (§6.1, §6.4): the decoder forgets the stream, so what it conceals
    /// next is silence.
    pub fn reset(&mut self) -> Result<(), CodecError> {
        self.opus.reset_state().map_err(refused)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::body::{decode_body, encode_body, AudioBody, BodyPoint, Flags, BODY_MAX_LEN};
    use crate::{AUDIO_BITRATE_BPS, AUDIO_REDUCED_BITRATE_BPS, FRAME_LEN, SAMPLE_RATE};
    use opus::packet;
    use std::f64::consts::TAU;

    /// The two points' frame sizes: 160 and 80 bytes (§3.2, §5.5).
    const POINTS: [(u32, usize); 2] = [(AUDIO_BITRATE_BPS, 160), (AUDIO_REDUCED_BITRATE_BPS, 80)];
    /// The tone challenge's frequencies (`scripts/audio_challenge.mjs`), left then right.
    const LEFT_HZ: [f64; 6] = [523.0, 659.0, 823.0, 997.0, 1213.0, 1451.0];
    const RIGHT_HZ: [f64; 6] = [1747.0, 1999.0, 2251.0, 2539.0, 2801.0, 3163.0];
    /// The challenge's level, 0.025 of full scale.
    const CHALLENGE_LEVEL: f64 = 0.025 * 32767.0;

    /// One block of a tone on each channel, the block's first sample being `first` of the
    /// stream.
    fn tone(first: usize, left_hz: f64, right_hz: f64, level: f64) -> [i16; FRAME_SAMPLES] {
        let mut block = [0i16; FRAME_SAMPLES];
        for (offset, pair) in block.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let at = (first + offset) as f64 / f64::from(SAMPLE_RATE);
            pair[0] = (level * (TAU * left_hz * at).sin()).round() as i16;
            pair[1] = (level * (TAU * right_hz * at).sin()).round() as i16;
        }
        block
    }

    fn noise(seed: u32) -> [i16; FRAME_SAMPLES] {
        let mut state = seed.wrapping_mul(2_654_435_761) | 1;
        let mut block = [0i16; FRAME_SAMPLES];
        for sample in &mut block {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            *sample = (state >> 16) as i16;
        }
        block
    }

    fn encode(encoder: &mut Encoder, block: &[i16; FRAME_SAMPLES]) -> Vec<u8> {
        let mut out = [0u8; PRIMARY_MAX_LEN];
        let len = encoder.encode(block, &mut out).expect("a block encodes");
        out[..len].to_vec()
    }

    fn decode(decoder: &mut Decoder, frame: Option<&[u8]>) -> [f32; FRAME_SAMPLES] {
        let mut out = [f32::NAN; FRAME_SAMPLES];
        decoder.decode(frame, &mut out).expect("a frame decodes");
        out
    }

    fn channel(samples: &[f32], side: usize) -> Vec<f32> {
        samples.iter().skip(side).step_by(2).copied().collect()
    }

    /// The power of one frequency in a channel (Goertzel).
    fn power_at(samples: &[f32], hz: f64) -> f64 {
        let coefficient = 2.0 * (TAU * hz / f64::from(SAMPLE_RATE)).cos();
        let (mut previous, mut before) = (0.0, 0.0);
        for &sample in samples {
            let current = f64::from(sample) + coefficient * previous - before;
            before = previous;
            previous = current;
        }
        previous * previous + before * before - coefficient * previous * before
    }

    fn rms(samples: &[f32]) -> f64 {
        let sum: f64 = samples
            .iter()
            .map(|&sample| f64::from(sample).powi(2))
            .sum();
        (sum / samples.len() as f64).sqrt()
    }

    /// Every frame is one 10 ms CELT-only fullband stereo frame (RFC 6716 §3.1: TOC
    /// configurations 16-31 are CELT-only) of the point's constant size, whatever the block
    /// holds, so a frame's size says nothing of the sound. A new bitrate holds from the next
    /// block.
    #[test]
    fn a_frame_has_its_points_size_whatever_it_holds() {
        let mut encoder = Encoder::new().expect("an encoder");
        let blocks = [
            [0i16; FRAME_SAMPLES],
            tone(0, 440.0, 3000.0, 20_000.0),
            noise(7),
        ];
        for (bitrate, size) in POINTS {
            encoder.set_bitrate(bitrate).expect("the point's bitrate");
            for index in 0..30 {
                let frame = encode(&mut encoder, &blocks[index % blocks.len()]);
                assert_eq!(frame.len(), size, "frame {index} at {bitrate}");
                assert!(frame[0] >> 3 >= 16, "frame {index}: TOC {:#04x}", frame[0]);
                assert_eq!(
                    packet::get_nb_samples(&frame, SAMPLE_RATE).expect("a frame"),
                    FRAME_LEN
                );
                assert_eq!(
                    packet::get_bandwidth(&frame).expect("a frame"),
                    opus::Bandwidth::Fullband
                );
                assert_eq!(
                    packet::get_nb_channels(&frame).expect("a frame"),
                    opus::Channels::Stereo
                );
            }
        }
    }

    /// Full to reduced and back between two blocks (§5.5): the new size holds from the next
    /// block and the waveform goes on through both switches, each 2.5 ms of it within 15 dB
    /// of the tone 2.5 ms earlier (the look-ahead, §3.2). An encoder reset or made anew at a
    /// switch starts its overlap from nothing and falls to about 5 dB there (measured on the
    /// build Mac; a continuous one stays above 25 dB).
    #[test]
    fn a_bitrate_switch_keeps_the_waveform_continuous() {
        const LOOK_AHEAD: usize = 120 * 2;
        const WINDOW: usize = 120 * 2;
        let mut encoder = Encoder::new().expect("an encoder");
        let mut decoder = Decoder::new().expect("a decoder");
        let (mut sent, mut decoded) = (Vec::new(), Vec::new());
        for index in 0..40 {
            match index {
                15 => encoder
                    .set_bitrate(AUDIO_REDUCED_BITRATE_BPS)
                    .expect("reduced"),
                28 => encoder.set_bitrate(AUDIO_BITRATE_BPS).expect("full"),
                _ => {}
            }
            let block = tone(index * FRAME_LEN, 997.0, 1747.0, 8000.0);
            let frame = encode(&mut encoder, &block);
            let expected = if (15..28).contains(&index) { 80 } else { 160 };
            assert_eq!(frame.len(), expected, "frame {index}");
            sent.extend(block.iter().map(|&sample| f64::from(sample) / 32768.0));
            decoded.extend(decode(&mut decoder, Some(&frame)).map(f64::from));
        }
        // From the third frame on: the first ones hold the codec's start from silence.
        let windows = (3 * FRAME_SAMPLES..decoded.len()).step_by(WINDOW);
        for (window, start) in windows.enumerate() {
            let (mut signal, mut error) = (0.0, 0.0);
            for at in start..start + WINDOW {
                let expected = sent[at - LOOK_AHEAD];
                signal += expected * expected;
                error += (decoded[at] - expected).powi(2);
            }
            let snr_db = 10.0 * (signal / error).log10();
            assert!(snr_db > 15.0, "window {window}: {snr_db:.1} dB");
        }
    }

    /// The tone challenge's six steps through encoder, body and decoder at both points: each
    /// channel carries its own step's frequency, at least ten times the power of every other
    /// challenge frequency, so channels are neither swapped nor mixed. Steps 1, 3 and 4 put
    /// the high frequency on the left, as the challenge's random sides may.
    #[test]
    fn stereo_steps_come_out_on_their_own_channels() {
        const STEP_FRAMES: usize = 15;
        let steps: Vec<(f64, f64)> = (0..6)
            .map(|step| match step {
                1 | 3 | 4 => (RIGHT_HZ[step], LEFT_HZ[step]),
                _ => (LEFT_HZ[step], RIGHT_HZ[step]),
            })
            .collect();
        let all_hz: Vec<f64> = LEFT_HZ.iter().chain(&RIGHT_HZ).copied().collect();
        for (bitrate, _) in POINTS {
            let point = match bitrate {
                AUDIO_BITRATE_BPS => BodyPoint::Full,
                _ => BodyPoint::Reduced,
            };
            let mut encoder = Encoder::new().expect("an encoder");
            encoder.set_bitrate(bitrate).expect("the point's bitrate");
            let mut decoder = Decoder::new().expect("a decoder");
            let mut decoded = Vec::new();
            let mut body_bytes = [0u8; BODY_MAX_LEN];
            for (step, &(left_hz, right_hz)) in steps.iter().enumerate() {
                for frame_in_step in 0..STEP_FRAMES {
                    let first = (step * STEP_FRAMES + frame_in_step) * FRAME_LEN;
                    let frame = encode(
                        &mut encoder,
                        &tone(first, left_hz, right_hz, CHALLENGE_LEVEL),
                    );
                    let body = AudioBody {
                        seq: (first / FRAME_LEN) as u32,
                        capture_us: (first / FRAME_LEN) as i64 * 10_000,
                        flags: Flags {
                            reset: first == 0,
                            pause: false,
                            point,
                        },
                        primary: &frame,
                        redundant: &[],
                    };
                    let len = encode_body(&body, &mut body_bytes).expect("a body");
                    let received = decode_body(&body_bytes[..len]).expect("the body");
                    decoded.extend_from_slice(&decode(&mut decoder, Some(received.primary)));
                }
            }
            for (step, &(left_hz, right_hz)) in steps.iter().enumerate() {
                // Frames 3 to 12 of the step: past the change and the codec's delay.
                let start = (step * STEP_FRAMES + 3) * FRAME_SAMPLES;
                let part = &decoded[start..start + 10 * FRAME_SAMPLES];
                for (side, expected_hz) in [(0, left_hz), (1, right_hz)] {
                    let samples = channel(part, side);
                    let mut powers: Vec<(f64, f64)> = all_hz
                        .iter()
                        .map(|&hz| (hz, power_at(&samples, hz)))
                        .collect();
                    powers.sort_by(|a, b| b.1.total_cmp(&a.1));
                    assert_eq!(
                        powers[0].0, expected_hz,
                        "{bitrate} bps, step {step}, channel {side}: {powers:?}"
                    );
                    assert!(
                        powers[0].1 > 10.0 * powers[1].1,
                        "{bitrate} bps, step {step}, channel {side}: {powers:?}"
                    );
                }
            }
        }
    }

    /// A lost frame is concealed from what came before, not played as silence; a decoder
    /// that was reset has nothing before, so it conceals with zeros: nothing of the earlier
    /// stream is played after RESET or an unmute.
    #[test]
    fn a_lost_frame_is_concealed_and_reset_forgets_the_stream() {
        let mut encoder = Encoder::new().expect("an encoder");
        let mut decoder = Decoder::new().expect("a decoder");
        let level = 0.25 * 32767.0;
        for index in 0..10 {
            let frame = encode(&mut encoder, &tone(index * FRAME_LEN, 997.0, 1747.0, level));
            decode(&mut decoder, Some(&frame));
        }
        let concealed = decode(&mut decoder, None);
        assert!(rms(&concealed) > 0.01, "concealed rms {}", rms(&concealed));
        decoder.reset().expect("reset");
        let after_reset = decode(&mut decoder, None);
        assert!(after_reset.iter().all(|&sample| sample == 0.0));
    }

    /// Codec 1's frames are 10 ms. One that is not, or is no frame at all, is refused and
    /// leaves the stream as it was, so a 5 ms frame cannot leave half a block of stale
    /// samples behind.
    #[test]
    fn a_frame_that_is_not_ten_ms_is_refused() {
        let mut other = opus::Encoder::new(
            SAMPLE_RATE,
            opus::Channels::Stereo,
            opus::Application::LowDelay,
        )
        .expect("an encoder");
        let mut out = [0u8; PRIMARY_MAX_LEN];
        let five_ms = {
            let len = other
                .encode(&[0i16; FRAME_SAMPLES / 2], &mut out)
                .expect("5 ms");
            out[..len].to_vec()
        };
        let twenty_ms = {
            let len = other
                .encode(&[0i16; FRAME_SAMPLES * 2], &mut out)
                .expect("20 ms");
            out[..len].to_vec()
        };
        let mut decoder = Decoder::new().expect("a decoder");
        let cases: [(&str, &[u8]); 3] = [("5 ms", &five_ms), ("20 ms", &twenty_ms), ("empty", &[])];
        for (case, frame) in cases {
            let mut out = [7.0f32; FRAME_SAMPLES];
            let result = decoder.decode(Some(frame), &mut out);
            match case {
                "empty" => assert!(result.is_err(), "{case}: {result:?}"),
                _ => assert_eq!(result, Err(CodecError::Duration), "{case}"),
            }
            assert!(
                out.iter().all(|&sample| sample == 7.0),
                "{case} wrote samples"
            );
        }
        let mut encoder = Encoder::new().expect("an encoder");
        let frame = encode(&mut encoder, &tone(0, 997.0, 1747.0, 8000.0));
        assert!(decode(&mut decoder, Some(&frame))
            .iter()
            .all(|sample| sample.is_finite()));
    }

    #[test]
    fn low_data_20ms_opus_round_trips_and_recovers_loss_with_lbrr_fec() {
        let mut encoder = Encoder::new_low_data().expect("low-data 20 ms encoder");
        encoder.set_packet_loss_perc(10).expect("packet loss perc");
        let mut decoder = Decoder::new().expect("decoder");
        let mut packets = Vec::new();
        for frame_idx in 0..8usize {
            let first = frame_idx * LOW_DATA_FRAME_LEN;
            let mut pcm = [0i16; LOW_DATA_FRAME_SAMPLES];
            for sample in 0..LOW_DATA_FRAME_LEN {
                let t = (first + sample) as f64 / SAMPLE_RATE as f64;
                let left = (2.0 * std::f64::consts::PI * 440.0 * t).sin() * 12_000.0;
                let right = (2.0 * std::f64::consts::PI * 880.0 * t).sin() * 12_000.0;
                pcm[2 * sample] = left.round() as i16;
                pcm[2 * sample + 1] = right.round() as i16;
            }
            let mut out = [0u8; PRIMARY_MAX_LEN];
            let len = encoder.encode_20ms(&pcm, &mut out).expect("encode 20 ms");
            assert!(len > 0 && len <= PRIMARY_MAX_LEN);
            packets.push(out[..len].to_vec());
        }
        let mut pcm_out = [0.0f32; LOW_DATA_FRAME_SAMPLES];
        // Prove packets actually use SILK/Hybrid (config < 16) with the RFC 6716 §4.2.3 LBRR bit set.
        assert!(
            (packets[5][0] >> 3) < 16,
            "low-data 20 ms packet must be SILK/Hybrid, got TOC config {}",
            packets[5][0] >> 3
        );
        assert!(
            packet_has_lbrr(&packets[5]),
            "low-data 20 ms packet must carry real SILK LBRR"
        );
        // Decode frames 0..3 normally, simulate loss of frame 4, recover frame 4 from frame 5's LBRR FEC.
        for packet in &packets[..4] {
            decoder
                .decode_20ms(Some(packet), &mut pcm_out)
                .expect("decode 20 ms");
            assert!(pcm_out.iter().all(|s| s.is_finite()));
        }
        decoder
            .decode_20ms_fec(&packets[5], &mut pcm_out)
            .expect("decode 20 ms LBRR FEC");
        let energy: f32 = pcm_out.iter().map(|s| s * s).sum();
        assert!(energy > 0.0, "LBRR FEC produced non-silent recovery");

        // Negative control 1 (H17): identical SILK 20 ms encoder with `inband_fec = false` MUST
        // NOT pass `packet_has_lbrr` or `decode_20ms_fec` (must fail with `CodecError::NoFec`).
        let mut no_fec =
            opus::Encoder::new(SAMPLE_RATE, Channels::Stereo, Application::Voip).unwrap();
        no_fec.set_vbr(true).unwrap();
        no_fec.set_signal(Signal::Voice).unwrap();
        no_fec.set_bandwidth(Bandwidth::Wideband).unwrap();
        no_fec.set_inband_fec(false).unwrap();
        no_fec.set_packet_loss_perc(10).unwrap();
        no_fec.set_dtx(false).unwrap();
        no_fec.set_complexity(i32::from(AUDIO_COMPLEXITY)).unwrap();
        no_fec
            .set_bitrate(Bitrate::Bits(AUDIO_LOW_DATA_BITRATE_BPS as i32))
            .unwrap();
        let mut no_fec_packets = Vec::new();
        for frame_idx in 0..8usize {
            let first = frame_idx * LOW_DATA_FRAME_LEN;
            let mut pcm = [0i16; LOW_DATA_FRAME_SAMPLES];
            for sample in 0..LOW_DATA_FRAME_LEN {
                let t = (first + sample) as f64 / SAMPLE_RATE as f64;
                pcm[2 * sample] =
                    ((2.0 * std::f64::consts::PI * 440.0 * t).sin() * 12_000.0).round() as i16;
                pcm[2 * sample + 1] =
                    ((2.0 * std::f64::consts::PI * 880.0 * t).sin() * 12_000.0).round() as i16;
            }
            let mut out = [0u8; PRIMARY_MAX_LEN];
            let len = no_fec.encode(&pcm, &mut out).unwrap();
            no_fec_packets.push(out[..len].to_vec());
        }
        assert!(
            (no_fec_packets[5][0] >> 3) < 16,
            "negative control should stay in SILK/Hybrid mode"
        );
        assert!(
            !packet_has_lbrr(&no_fec_packets[5]),
            "packet encoded with inband_fec = false must not report LBRR"
        );
        let mut untouched = [7.0f32; LOW_DATA_FRAME_SAMPLES];
        assert_eq!(
            decoder.decode_20ms_fec(&no_fec_packets[5], &mut untouched),
            Err(CodecError::NoFec)
        );
        assert!(untouched.iter().all(|&s| s == 7.0));

        // Negative control 2 (H17): CELT-only 20 ms packet (config >= 16) must return `NoFec`.
        let mut celt =
            opus::Encoder::new(SAMPLE_RATE, Channels::Stereo, Application::LowDelay).unwrap();
        celt.set_bitrate(Bitrate::Bits(AUDIO_LOW_DATA_BITRATE_BPS as i32))
            .unwrap();
        let pcm = [4000i16; LOW_DATA_FRAME_SAMPLES];
        let mut celt_buf = [0u8; PRIMARY_MAX_LEN];
        let celt_len = celt.encode(&pcm, &mut celt_buf).unwrap();
        let celt_pkt = &celt_buf[..celt_len];
        assert!((celt_pkt[0] >> 3) >= 16);
        assert!(!packet_has_lbrr(celt_pkt));
        assert_eq!(
            decoder.decode_20ms_fec(celt_pkt, &mut untouched),
            Err(CodecError::NoFec)
        );

        // RFC 6716 §4.2.3 boundary checks on malformed / mono / stereo headers.
        assert!(!packet_has_lbrr(&[]));
        assert!(!packet_has_lbrr(&[9 << 3])); // header missing payload byte
        assert!(packet_has_lbrr(&[9 << 3, 0x40])); // mono 20 ms SILK, LBRR bit (bit 6) set
        assert!(!packet_has_lbrr(&[9 << 3, 0x80])); // mono 20 ms SILK, only VAD bit (bit 7) set
        assert!(packet_has_lbrr(&[(9 << 3) | 0x04, 0x10])); // stereo 20 ms SILK, side LBRR bit (bit 4) set
        assert!(!packet_has_lbrr(&[(9 << 3) | 0x04, 0xa0])); // stereo 20 ms SILK, only mid+side VAD set

        assert!(!should_send_redundant(0.0, true));
        assert!(!should_send_redundant(0.002, true));
        assert!(should_send_redundant(0.01, true));
        assert!(!should_send_redundant(0.0, false));
        assert!(should_send_redundant(0.002, false));
    }
}
