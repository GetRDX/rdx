//! The AUDIO body (§4.1), the plaintext of a packet of type 0x30 that
//! `rdx-direct-media` seals and opens without reading it. Integers are big-endian, as in
//! every Direct body.
//!
//! | Offset | Size | Field |
//! | --- | --- | --- |
//! | 0 | 4 | seq: 0 for the attempt's first AUDIO, then +1 per packet |
//! | 4 | 8 | capture_us: host clock, first sample of the primary frame |
//! | 12 | 1 | codec: [`CODEC_OPUS`] |
//! | 13 | 1 | flags: [`FLAG_RESET`], [`FLAG_PAUSE`], the point in bits 2-3, bits 4-7 zero |
//! | 14 | 2 | primary_len, [`PRIMARY_MIN_LEN`] to [`PRIMARY_MAX_LEN`] |
//! | 16 | 2 | redundant_len, 0 to [`REDUNDANT_MAX_LEN`] |
//! | 18 | 2 | reserved, 0 |
//! | 20 | primary_len | the primary Opus frame |
//! | 20 + primary_len | redundant_len | the frame of seq − 1, captured 10 000 µs earlier |
//!
//! The body is exactly 20 + primary_len + redundant_len bytes. Anything else is
//! [`Malformed`], and a malformed body after a successful open fails the attempt. Each
//! body has one encoding: what [`decode_body`] accepts is byte for byte what
//! [`encode_body`] writes for the body it gives.

use std::fmt;

pub const BODY_HEADER_LEN: usize = 20;
pub const PRIMARY_MIN_LEN: usize = 1;
pub const PRIMARY_MAX_LEN: usize = 400;
pub const REDUNDANT_MAX_LEN: usize = 400;
/// The body lengths of §4.1's packet table (21-820), which are the packet lengths 49-848
/// less the 28 bytes of header and tag (`rdx_direct_media::v2::AUDIO_PACKET_*_LEN`).
pub const BODY_MIN_LEN: usize = BODY_HEADER_LEN + PRIMARY_MIN_LEN;
pub const BODY_MAX_LEN: usize = BODY_HEADER_LEN + PRIMARY_MAX_LEN + REDUNDANT_MAX_LEN;

/// codec 1: Opus, 48 kHz stereo, 10 ms frames. A later codec is a new value.
pub const CODEC_OPUS: u8 = 1;
/// codec 2: Negotiated low-data Opus, 48 kHz stereo, 20 ms frames (50 pps, LBRR FEC + conditional dup).
pub const CODEC_OPUS_20MS: u8 = 2;
/// codec 3: Viewer-to-host microphone Opus, 48 kHz mono, 20 ms frames (50 pps, VoIP Superwideband CBR + LBRR).
pub const CODEC_OPUS_MONO_20MS: u8 = 3;
/// codec 4: Optional low-latency viewer-to-host microphone Opus, 48 kHz mono, 10 ms frames (100 pps).
pub const CODEC_OPUS_MONO_10MS: u8 = 4;

/// Negotiated audio frame codec carried in byte 12 of a host-to-viewer AUDIO body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum AudioCodec {
    Opus10ms = CODEC_OPUS,
    Opus20ms = CODEC_OPUS_20MS,
}

/// Negotiated microphone frame codec carried in byte 12 of a viewer-to-host MIC_AUDIO body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MicCodec {
    OpusMono20ms = CODEC_OPUS_MONO_20MS,
    OpusMono10ms = CODEC_OPUS_MONO_10MS,
}

impl MicCodec {
    pub const fn frame_ms(self) -> u32 {
        match self {
            Self::OpusMono20ms => crate::MIC_FRAME_MS,
            Self::OpusMono10ms => crate::MIC_10MS_FRAME_MS,
        }
    }

    pub const fn frame_len(self) -> usize {
        match self {
            Self::OpusMono20ms => crate::MIC_FRAME_LEN,
            Self::OpusMono10ms => crate::MIC_10MS_FRAME_LEN,
        }
    }

    pub const fn frame_us(self) -> i64 {
        self.frame_ms() as i64 * 1_000
    }

    pub const fn from_byte(byte: u8, allow_10ms: bool) -> Option<Self> {
        match byte {
            CODEC_OPUS_MONO_20MS => Some(Self::OpusMono20ms),
            CODEC_OPUS_MONO_10MS if allow_10ms => Some(Self::OpusMono10ms),
            _ => None,
        }
    }
}
/// The encoder was reset before the primary frame.
pub const FLAG_RESET: u8 = 0x01;
/// No packet follows until sound resumes.
pub const FLAG_PAUSE: u8 = 0x02;
/// Bits 2-3: the operating point, 0 full and 1 reduced; 2 and 3 are invalid.
pub const POINT_SHIFT: u32 = 2;
pub const POINT_MASK: u8 = 0x0c;
/// Bits 4-7 of flags, zero in this version.
const FLAGS_UNUSED: u8 = 0xf0;

const _: () = assert!(BODY_MIN_LEN == 21 && BODY_MAX_LEN == 820);

/// The bytes are not an AUDIO body this version accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Malformed;

/// The point bits: the two operating points at which frames are sent (§5.5). Paused sends
/// none, so a body never says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyPoint {
    Full,
    Reduced,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Flags {
    pub reset: bool,
    pub pause: bool,
    pub point: BodyPoint,
}

impl Flags {
    fn to_byte(self) -> u8 {
        let point = match self.point {
            BodyPoint::Full => 0,
            BodyPoint::Reduced => 1,
        };
        let reset = if self.reset { FLAG_RESET } else { 0 };
        let pause = if self.pause { FLAG_PAUSE } else { 0 };
        reset | pause | (point << POINT_SHIFT)
    }

    fn from_byte(byte: u8) -> Result<Self, Malformed> {
        if byte & FLAGS_UNUSED != 0 {
            return Err(Malformed);
        }
        let point = match (byte & POINT_MASK) >> POINT_SHIFT {
            0 => BodyPoint::Full,
            1 => BodyPoint::Reduced,
            _ => return Err(Malformed),
        };
        Ok(Self {
            reset: byte & FLAG_RESET != 0,
            pause: byte & FLAG_PAUSE != 0,
            point,
        })
    }
}

/// One AUDIO body. `primary` and `redundant` borrow the packet's plaintext.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct AudioBody<'a> {
    pub seq: u32,
    /// Host clock, microseconds, of the primary frame's first sample.
    pub capture_us: i64,
    pub flags: Flags,
    pub primary: &'a [u8],
    /// The frame of `seq - 1`, or empty.
    pub redundant: &'a [u8],
}

/// The header's numbers and the frames' lengths, never the frames: nothing logged holds
/// anything of the sound (§7).
impl fmt::Debug for AudioBody<'_> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("AudioBody")
            .field("seq", &self.seq)
            .field("capture_us", &self.capture_us)
            .field("flags", &self.flags)
            .field("primary_len", &self.primary.len())
            .field("redundant_len", &self.redundant.len())
            .finish()
    }
}

/// Writes `body` into the start of `out` and gives its length. `out` holds at least
/// [`BODY_MAX_LEN`] bytes, or at least the body's length. A body outside the table, or an
/// `out` too short for it, is [`Malformed`] and nothing is written.
pub fn encode_body(body: &AudioBody<'_>, out: &mut [u8]) -> Result<usize, Malformed> {
    encode_body_with_codec(body, AudioCodec::Opus10ms, out)
}

/// Writes `body` with an explicit negotiated [`AudioCodec`] into `out`.
pub fn encode_body_with_codec(
    body: &AudioBody<'_>,
    codec: AudioCodec,
    out: &mut [u8],
) -> Result<usize, Malformed> {
    encode_raw(body, codec as u8, out)
}

/// Writes a viewer-to-host microphone `body` with `codec` into `out`.
pub fn encode_mic_body(
    body: &AudioBody<'_>,
    codec: MicCodec,
    out: &mut [u8],
) -> Result<usize, Malformed> {
    encode_raw(body, codec as u8, out)
}

fn encode_raw(body: &AudioBody<'_>, codec_byte: u8, out: &mut [u8]) -> Result<usize, Malformed> {
    let primary_len = frame_len(body.primary, PRIMARY_MIN_LEN, PRIMARY_MAX_LEN)?;
    let redundant_len = frame_len(body.redundant, 0, REDUNDANT_MAX_LEN)?;
    let len = BODY_HEADER_LEN + body.primary.len() + body.redundant.len();
    let out = out.get_mut(..len).ok_or(Malformed)?;
    let (header, frames) = out.split_at_mut(BODY_HEADER_LEN);
    header[..4].copy_from_slice(&body.seq.to_be_bytes());
    header[4..12].copy_from_slice(&body.capture_us.to_be_bytes());
    header[12] = codec_byte;
    header[13] = body.flags.to_byte();
    header[14..16].copy_from_slice(&primary_len.to_be_bytes());
    header[16..18].copy_from_slice(&redundant_len.to_be_bytes());
    header[18..].fill(0);
    let (primary, redundant) = frames.split_at_mut(body.primary.len());
    primary.copy_from_slice(body.primary);
    redundant.copy_from_slice(body.redundant);
    Ok(len)
}

/// A frame's length for the header, when it is within `min..=max`.
fn frame_len(frame: &[u8], min: usize, max: usize) -> Result<u16, Malformed> {
    if (min..=max).contains(&frame.len()) {
        u16::try_from(frame.len()).map_err(|_| Malformed)
    } else {
        Err(Malformed)
    }
}

/// Parses an opened AUDIO body: every field of the table is checked, and the frames
/// borrow `bytes`. Accepts only [`CODEC_OPUS`] (10 ms) for legacy compatibility.
pub fn decode_body(bytes: &[u8]) -> Result<AudioBody<'_>, Malformed> {
    decode_body_negotiated(bytes, false).map(|(body, _)| body)
}

/// Parses an opened AUDIO body, accepting [`CODEC_OPUS_20MS`] (20 ms low-data mode) only when
/// `allow_20ms` was negotiated by both ends.
pub fn decode_body_negotiated(
    bytes: &[u8],
    allow_20ms: bool,
) -> Result<(AudioBody<'_>, AudioCodec), Malformed> {
    decode_raw(bytes, |codec_byte| match codec_byte {
        CODEC_OPUS => Some(AudioCodec::Opus10ms),
        CODEC_OPUS_20MS if allow_20ms => Some(AudioCodec::Opus20ms),
        _ => None,
    })
}

/// Parses an opened viewer-to-host MIC_AUDIO body, accepting [`CODEC_OPUS_MONO_10MS`] only when
/// `allow_10ms` was negotiated by both ends. Stereo host codecs (`1` and `2`) are rejected.
pub fn decode_mic_body(
    bytes: &[u8],
    allow_10ms: bool,
) -> Result<(AudioBody<'_>, MicCodec), Malformed> {
    decode_raw(bytes, |codec_byte| {
        MicCodec::from_byte(codec_byte, allow_10ms)
    })
}

fn decode_raw<C>(
    bytes: &[u8],
    parse_codec: impl FnOnce(u8) -> Option<C>,
) -> Result<(AudioBody<'_>, C), Malformed> {
    let (header, frames) = bytes
        .split_first_chunk::<BODY_HEADER_LEN>()
        .ok_or(Malformed)?;
    let [s0, s1, s2, s3, t0, t1, t2, t3, t4, t5, t6, t7, codec_byte, flags, p0, p1, r0, r1, z0, z1] =
        *header;
    let codec = parse_codec(codec_byte).ok_or(Malformed)?;
    let primary_len = usize::from(u16::from_be_bytes([p0, p1]));
    let redundant_len = usize::from(u16::from_be_bytes([r0, r1]));
    let lengths_fit = (PRIMARY_MIN_LEN..=PRIMARY_MAX_LEN).contains(&primary_len)
        && redundant_len <= REDUNDANT_MAX_LEN
        && frames.len() == primary_len + redundant_len;
    if [z0, z1] != [0, 0] || !lengths_fit {
        return Err(Malformed);
    }
    let (primary, redundant) = frames.split_at(primary_len);
    Ok((
        AudioBody {
            seq: u32::from_be_bytes([s0, s1, s2, s3]),
            capture_us: i64::from_be_bytes([t0, t1, t2, t3, t4, t5, t6, t7]),
            flags: Flags::from_byte(flags)?,
            primary,
            redundant,
        },
        codec,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// splitmix64: the same inputs on every run.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }

        fn below(&mut self, bound: usize) -> usize {
            (self.next() % bound as u64) as usize
        }

        fn fill(&mut self, out: &mut [u8]) {
            for byte in out {
                *byte = self.next() as u8;
            }
        }

        fn flags(&mut self) -> Flags {
            let bits = self.next();
            Flags {
                reset: bits & 1 != 0,
                pause: bits & 2 != 0,
                point: if bits & 4 != 0 {
                    BodyPoint::Reduced
                } else {
                    BodyPoint::Full
                },
            }
        }
    }

    const FULL: Flags = Flags {
        reset: false,
        pause: false,
        point: BodyPoint::Full,
    };

    /// A valid body's bytes with its header's lengths set as given and the frames' bytes
    /// after it, so that a case breaks exactly the field it names.
    fn raw_body(primary_len: u16, redundant_len: u16) -> Vec<u8> {
        let mut bytes = vec![0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0x27, 0x10, CODEC_OPUS, 0];
        bytes.extend_from_slice(&primary_len.to_be_bytes());
        bytes.extend_from_slice(&redundant_len.to_be_bytes());
        bytes.extend_from_slice(&[0, 0]);
        let frames = usize::from(primary_len) + usize::from(redundant_len);
        bytes.extend((0..frames).map(|index| index as u8 | 0x80));
        bytes
    }

    fn encoded(body: &AudioBody<'_>) -> Vec<u8> {
        let mut out = [0u8; BODY_MAX_LEN];
        let len = encode_body(body, &mut out).expect("a body in the table encodes");
        out[..len].to_vec()
    }

    #[test]
    fn a_body_is_laid_out_as_the_table_says() {
        let primary = [0xa1, 0xa2, 0xa3];
        let redundant = [0xb1, 0xb2];
        let body = AudioBody {
            seq: 0x0102_0304,
            capture_us: 0x1112_1314_1516_1718,
            flags: Flags {
                reset: true,
                pause: false,
                point: BodyPoint::Reduced,
            },
            primary: &primary,
            redundant: &redundant,
        };
        let expected = [
            0x01, 0x02, 0x03, 0x04, // seq
            0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, // capture_us
            0x01, // codec: Opus
            0x05, // flags: RESET, point 1 (reduced)
            0x00, 0x03, // primary_len
            0x00, 0x02, // redundant_len
            0x00, 0x00, // reserved
            0xa1, 0xa2, 0xa3, // primary
            0xb1, 0xb2, // redundant
        ];
        assert_eq!(encoded(&body), expected);
        assert_eq!(decode_body(&expected), Ok(body));
    }

    #[test]
    fn each_flag_has_its_bit() {
        let cases = [
            (false, false, BodyPoint::Full, 0x00),
            (true, false, BodyPoint::Full, 0x01),
            (false, true, BodyPoint::Full, 0x02),
            (true, true, BodyPoint::Full, 0x03),
            (false, false, BodyPoint::Reduced, 0x04),
            (true, false, BodyPoint::Reduced, 0x05),
            (false, true, BodyPoint::Reduced, 0x06),
            (true, true, BodyPoint::Reduced, 0x07),
        ];
        for (reset, pause, point, byte) in cases {
            let flags = Flags {
                reset,
                pause,
                point,
            };
            let body = AudioBody {
                seq: 1,
                capture_us: 2,
                flags,
                primary: &[9],
                redundant: &[],
            };
            let bytes = encoded(&body);
            assert_eq!(bytes[13], byte, "{flags:?}");
            assert_eq!(decode_body(&bytes).map(|body| body.flags), Ok(flags));
        }
    }

    #[test]
    fn the_extremes_of_the_table_are_bodies() {
        let long = [0x5a; PRIMARY_MAX_LEN];
        let cases: [(&[u8], &[u8], u32, i64); 4] = [
            (&long[..PRIMARY_MIN_LEN], &[], 0, 0),
            (
                &long[..PRIMARY_MIN_LEN],
                &long[..REDUNDANT_MAX_LEN],
                u32::MAX,
                i64::MAX,
            ),
            (&long, &[], u32::MAX, i64::MIN),
            (&long, &long[..REDUNDANT_MAX_LEN], 0, -1),
        ];
        for (primary, redundant, seq, capture_us) in cases {
            let body = AudioBody {
                seq,
                capture_us,
                flags: FULL,
                primary,
                redundant,
            };
            let bytes = encoded(&body);
            assert_eq!(
                bytes.len(),
                BODY_HEADER_LEN + primary.len() + redundant.len()
            );
            assert_eq!(decode_body(&bytes), Ok(body), "{body:?}");
        }
    }

    fn body_at(seq: u32) -> AudioBody<'static> {
        AudioBody {
            seq,
            capture_us: 0,
            flags: FULL,
            primary: &[1],
            redundant: &[],
        }
    }

    #[test]
    fn a_body_outside_the_table_does_not_parse() {
        let valid = raw_body(3, 2);
        assert!(decode_body(&valid).is_ok(), "the cases start from a body");
        let with = |at: usize, byte: u8| {
            let mut bytes = valid.clone();
            bytes[at] = byte;
            bytes
        };
        let mut longer = valid.clone();
        longer.push(0);
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("empty", Vec::new()),
            (
                "shorter than the header",
                valid[..BODY_HEADER_LEN - 1].to_vec(),
            ),
            ("the header alone", valid[..BODY_HEADER_LEN].to_vec()),
            ("one byte short", valid[..valid.len() - 1].to_vec()),
            ("one byte long", longer),
            ("codec 0", with(12, 0)),
            ("codec 2", with(12, 2)),
            ("codec 255", with(12, 0xff)),
            ("flags bit 4", with(13, 0x10)),
            ("flags bit 5", with(13, 0x20)),
            ("flags bit 6", with(13, 0x40)),
            ("flags bit 7", with(13, 0x80)),
            ("point 2", with(13, 0x08)),
            ("point 3", with(13, 0x0c)),
            ("reserved low byte", with(19, 1)),
            ("reserved high byte", with(18, 1)),
            ("no primary frame", raw_body(0, 2)),
            ("primary frame of 401", raw_body(401, 0)),
            ("redundant frame of 401", raw_body(1, 401)),
            ("both frames over", raw_body(401, 401)),
        ];
        for (case, bytes) in cases {
            assert_eq!(decode_body(&bytes), Err(Malformed), "{case}");
        }
    }

    #[test]
    fn a_body_outside_the_table_is_not_written() {
        let long = [0u8; PRIMARY_MAX_LEN + 1];
        let cases: [(&str, &[u8], &[u8]); 3] = [
            ("no primary frame", &[], &[]),
            ("primary frame of 401", &long, &[]),
            ("redundant frame of 401", &[1], &long),
        ];
        for (case, primary, redundant) in cases {
            let body = AudioBody {
                primary,
                redundant,
                ..body_at(1)
            };
            let mut out = [0u8; BODY_MAX_LEN + 8];
            assert_eq!(encode_body(&body, &mut out), Err(Malformed), "{case}");
        }
        let mut exact = [0u8; BODY_MIN_LEN];
        assert_eq!(encode_body(&body_at(1), &mut exact), Ok(BODY_MIN_LEN));
        let mut short = [0u8; BODY_MIN_LEN - 1];
        assert_eq!(
            encode_body(&body_at(1), &mut short),
            Err(Malformed),
            "an out one byte too short for the body"
        );
    }

    fn random_body<'a>(
        rng: &mut Rng,
        primary: &'a mut [u8],
        redundant: &'a mut [u8],
    ) -> AudioBody<'a> {
        let primary = &mut primary[..PRIMARY_MIN_LEN + rng.below(PRIMARY_MAX_LEN)];
        let redundant = &mut redundant[..rng.below(REDUNDANT_MAX_LEN + 1)];
        rng.fill(primary);
        rng.fill(redundant);
        AudioBody {
            seq: rng.next() as u32,
            capture_us: rng.next() as i64,
            flags: rng.flags(),
            primary,
            redundant,
        }
    }

    #[test]
    fn every_body_in_the_table_round_trips() {
        let mut rng = Rng(0x0a1b_0d1e_5eed_0001);
        let (mut primary, mut redundant) = ([0u8; PRIMARY_MAX_LEN], [0u8; REDUNDANT_MAX_LEN]);
        for _ in 0..20_000 {
            let body = random_body(&mut rng, &mut primary, &mut redundant);
            let bytes = encoded(&body);
            assert_eq!(
                bytes.len(),
                BODY_HEADER_LEN + body.primary.len() + body.redundant.len()
            );
            assert_eq!(decode_body(&bytes), Ok(body));
        }
    }

    /// The parser over random bytes and over bodies broken a little: it never panics, and
    /// what it accepts is exactly what the encoder writes for the body it read, so no
    /// header byte, length or trailing byte goes unchecked.
    #[test]
    fn the_parser_accepts_only_what_the_encoder_writes() {
        let mut rng = Rng(0x0a1b_0d1e_f022_0002);
        let (mut primary, mut redundant) = ([0u8; PRIMARY_MAX_LEN], [0u8; REDUNDANT_MAX_LEN]);
        let mut input = Vec::with_capacity(BODY_MAX_LEN + 64);
        let (mut accepted, mut rejected) = (0u32, 0u32);
        for _ in 0..200_000 {
            input.clear();
            if rng.below(4) == 0 {
                input.resize(rng.below(BODY_MAX_LEN + 64), 0);
                rng.fill(&mut input);
            } else {
                let body = random_body(&mut rng, &mut primary, &mut redundant);
                input.extend_from_slice(&encoded(&body));
                for _ in 0..rng.below(4) {
                    match rng.below(4) {
                        0 => {
                            let at = rng.below(input.len());
                            input[at] ^= 1u8 << rng.below(8);
                        }
                        1 => {
                            let at = rng.below(input.len().min(BODY_HEADER_LEN));
                            input[at] = rng.next() as u8;
                        }
                        2 => input.truncate(rng.below(input.len() + 1)),
                        _ => input.push(rng.next() as u8),
                    }
                    if input.is_empty() {
                        break;
                    }
                }
            }
            match decode_body(&input) {
                Ok(body) => {
                    accepted += 1;
                    assert_eq!(
                        encoded(&body),
                        input,
                        "{body:?} re-encodes to what was read"
                    );
                }
                Err(Malformed) => rejected += 1,
            }
        }
        assert!(
            accepted > 10_000 && rejected > 10_000,
            "accepted {accepted}, rejected {rejected}"
        );
    }

    #[test]
    fn a_body_prints_its_lengths_and_none_of_its_sound() {
        let body = AudioBody {
            primary: &[0xab; 3],
            redundant: &[0xcd; 2],
            ..body_at(5)
        };
        let printed = format!("{body:?}");
        assert!(
            printed.contains("primary_len: 3") && printed.contains("redundant_len: 2"),
            "{printed}"
        );
        assert!(
            !printed.contains("171") && !printed.contains("205"),
            "{printed}"
        );
    }

    #[test]
    fn negotiated_20ms_codec_rejected_when_unnegotiated_and_round_trips_when_enabled() {
        let primary = [0x42u8; 100];
        let body = AudioBody {
            seq: 11,
            capture_us: 20_000,
            flags: Flags {
                reset: true,
                pause: false,
                point: BodyPoint::Reduced,
            },
            primary: &primary,
            redundant: &[],
        };
        let mut out = [0u8; BODY_MAX_LEN];
        let len = encode_body_with_codec(&body, AudioCodec::Opus20ms, &mut out)
            .expect("20 ms body encodes");
        assert_eq!(out[12], CODEC_OPUS_20MS);
        // Legacy decoder and unnegotiated decoder must both reject codec 2.
        assert_eq!(decode_body(&out[..len]), Err(Malformed));
        assert_eq!(decode_body_negotiated(&out[..len], false), Err(Malformed));
        // Negotiated decoder accepts codec 2 and returns (body, AudioCodec::Opus20ms).
        let (decoded, codec) =
            decode_body_negotiated(&out[..len], true).expect("negotiated 20 ms decodes");
        assert_eq!(codec, AudioCodec::Opus20ms);
        assert_eq!(decoded, body);
    }

    #[test]
    fn mic_codecs_round_trip_and_stay_disjoint_from_forward_audio_codecs() {
        let primary = [0x33u8; 80];
        let redundant = [0x22u8; 80];
        let body = AudioBody {
            seq: 42,
            capture_us: 840_000,
            flags: Flags {
                reset: false,
                pause: false,
                point: BodyPoint::Full,
            },
            primary: &primary,
            redundant: &redundant,
        };
        let mut out = [0u8; BODY_MAX_LEN];

        let len_20 = encode_mic_body(&body, MicCodec::OpusMono20ms, &mut out).expect("20 ms mono");
        assert_eq!(out[12], CODEC_OPUS_MONO_20MS);
        assert_eq!(decode_body(&out[..len_20]), Err(Malformed));
        assert_eq!(decode_body_negotiated(&out[..len_20], true), Err(Malformed));
        assert_eq!(
            decode_mic_body(&out[..len_20], false),
            Ok((body, MicCodec::OpusMono20ms))
        );

        let len_10 = encode_mic_body(&body, MicCodec::OpusMono10ms, &mut out).expect("10 ms mono");
        assert_eq!(out[12], CODEC_OPUS_MONO_10MS);
        assert_eq!(decode_body_negotiated(&out[..len_10], true), Err(Malformed));
        assert_eq!(decode_mic_body(&out[..len_10], false), Err(Malformed));
        assert_eq!(
            decode_mic_body(&out[..len_10], true),
            Ok((body, MicCodec::OpusMono10ms))
        );

        let len_stereo = encode_body_with_codec(&body, AudioCodec::Opus10ms, &mut out).unwrap();
        assert_eq!(decode_mic_body(&out[..len_stereo], true), Err(Malformed));
        let len_stereo_20 = encode_body_with_codec(&body, AudioCodec::Opus20ms, &mut out).unwrap();
        assert_eq!(decode_mic_body(&out[..len_stereo_20], true), Err(Malformed));
    }
}
