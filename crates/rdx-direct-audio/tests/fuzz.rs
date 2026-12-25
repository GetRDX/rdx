//! AUDIO bodies from a host the viewer cannot trust (the release review's M2): every build of
//! the RDX app links libopus, so 100 000 random and mutated bodies go the way a session's do,
//! in the style of `rdx-direct-media`'s parser fuzzing (`src/sim/fuzz.rs`): the body parser,
//! the receive thread's queue, the buffer and its Opus decoder, and the device's pull. Nothing
//! may panic, the parser must accept exactly what the encoder writes, and the device must get
//! every frame it asks for as finite samples. Most bodies are well formed around a frame that is
//! not, so that the frames reach libopus rather than stopping at the header.

use rdx_direct_audio::body::{
    decode_body, encode_body, AudioBody, BodyPoint, Flags, BODY_HEADER_LEN, BODY_MAX_LEN,
    PRIMARY_MAX_LEN,
};
use rdx_direct_audio::queue::queue;
use rdx_direct_audio::{
    render, Buffer, Decoder, Encoder, PlayoutTarget, AUDIO_REDUCED_BITRATE_BPS, FRAME_LEN,
    FRAME_SAMPLES,
};

const INPUTS: usize = 100_000;
/// The viewer's clock minus the host's.
const OFFSET_US: i64 = 3_000_000_000;
const TRANSIT_US: i64 = 20_000;
/// The device's output time is this long after its call.
const LEAD_US: i64 = 12_000;
/// The table of contents bytes (RFC 6716 §3.1) of one 10 ms frame in each mode and bandwidth
/// that has one: SILK, hybrid and CELT. Others say another duration or more frames, which
/// the decoder refuses before libopus reads them.
const TEN_MS_TOCS: [u8; 9] = [0, 4, 8, 12, 14, 18, 22, 26, 30];

/// xorshift64*, seeded, so a failure repeats.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next() as u8).collect()
    }

    /// One to eight bit flips, byte replacements, deletions and insertions, from `from` on.
    fn mutate(&mut self, bytes: &mut Vec<u8>, from: usize) {
        for _ in 0..1 + self.below(8) {
            if bytes.len() <= from {
                bytes.push(self.next() as u8);
                continue;
            }
            let at = from + self.below(bytes.len() - from);
            match self.below(4) {
                0 => bytes[at] ^= 1 << self.below(8),
                1 => bytes[at] = self.next() as u8,
                2 => {
                    bytes.remove(at);
                }
                _ => bytes.insert(at, self.next() as u8),
            }
        }
    }
}

/// Frames as the host's encoder makes them, of noise over a tone, at both points.
fn real_frames(rng: &mut Rng) -> Vec<Vec<u8>> {
    let mut encoder = Encoder::new().expect("an encoder");
    let mut frames = Vec::new();
    for index in 0..64 {
        if index == 32 {
            encoder
                .set_bitrate(AUDIO_REDUCED_BITRATE_BPS)
                .expect("the reduced point");
        }
        let block: [i16; FRAME_SAMPLES] = std::array::from_fn(|at| {
            let tone = ((at + index * FRAME_SAMPLES) as f64 * 0.05).sin() * 6000.0;
            tone as i16 / 2 + (rng.next() as i16) / 8
        });
        let mut frame = [0u8; PRIMARY_MAX_LEN];
        let len = encoder.encode(&block, &mut frame).expect("a frame");
        frames.push(frame[..len].to_vec());
    }
    frames
}

fn body(seq: u32, capture_us: i64, flags: Flags, primary: &[u8], redundant: &[u8]) -> Vec<u8> {
    let mut out = [0u8; BODY_MAX_LEN];
    let fields = AudioBody {
        seq,
        capture_us,
        flags,
        primary,
        redundant,
    };
    match encode_body(&fields, &mut out) {
        Ok(len) => out[..len].to_vec(),
        // A frame outside the table's lengths: the bytes a host could still send.
        Err(_) => {
            let mut bytes = vec![0u8; BODY_HEADER_LEN];
            bytes[..4].copy_from_slice(&seq.to_be_bytes());
            bytes.extend_from_slice(primary);
            bytes
        }
    }
}

/// What the next input is: random bytes, a real body mutated anywhere, or a well-formed body
/// around a frame of random bytes or a mutated real frame.
fn input(rng: &mut Rng, seq: u32, capture_us: i64, frames: &[Vec<u8>]) -> Vec<u8> {
    let real = &frames[rng.below(frames.len())];
    let flags = Flags {
        reset: rng.below(200) == 0,
        pause: rng.below(100) == 0,
        point: if rng.below(4) == 0 {
            BodyPoint::Reduced
        } else {
            BodyPoint::Full
        },
    };
    match rng.below(8) {
        0 => {
            let len = rng.below(BODY_MAX_LEN + 16);
            rng.bytes(len)
        }
        1 | 2 => {
            let previous = &frames[rng.below(frames.len())];
            let mut bytes = body(seq, capture_us, flags, real, previous);
            rng.mutate(&mut bytes, 0);
            bytes
        }
        3..=5 => {
            let mut frame =
                vec![TEN_MS_TOCS[rng.below(TEN_MS_TOCS.len())] << 3 | (rng.below(2) as u8) << 2];
            let len = rng.below(PRIMARY_MAX_LEN);
            frame.extend(rng.bytes(len));
            let redundant = if rng.below(2) == 0 {
                real.clone()
            } else {
                Vec::new()
            };
            body(seq, capture_us, flags, &frame, &redundant)
        }
        _ => {
            let mut frame = real.clone();
            rng.mutate(&mut frame, 1);
            let mut redundant = frames[rng.below(frames.len())].clone();
            rng.mutate(&mut redundant, 0);
            body(seq, capture_us, flags, &frame, &redundant)
        }
    }
}

#[test]
fn random_and_mutated_audio_bodies_reach_the_decoder_and_the_device_gets_finite_sound() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let frames = real_frames(&mut rng);
    let (mut producer, consumer) = queue();
    let decoder = Decoder::new().expect("a decoder");
    let mut buffer = Buffer::new(consumer, decoder, PlayoutTarget::default());
    let mut out = [0f32; FRAME_LEN * 2];
    let mut parsed = 0;
    for index in 0..INPUTS {
        let capture_us = index as i64 * 10_000;
        let bytes = input(&mut rng, index as u32, capture_us, &frames);
        if let Ok(body) = decode_body(&bytes) {
            parsed += 1;
            let mut again = [0u8; BODY_MAX_LEN];
            let len = encode_body(&body, &mut again).expect("what was parsed is a body");
            assert_eq!(
                &again[..len],
                &bytes[..],
                "input {index} parsed into another body"
            );
            // A full queue refuses the frame; the next body's redundant copy may still bring it.
            let _ = producer.push_body(&body, OFFSET_US + capture_us + TRANSIT_US);
        }
        let output_time_us = OFFSET_US + capture_us + TRANSIT_US + LEAD_US;
        // The device asks for whatever its period is, not only 10 ms.
        let frames_asked = [FRAME_LEN, FRAME_LEN / 2, 1, 0][rng.below(4)];
        let pulled = &mut out[..frames_asked * 2];
        assert_eq!(render(&mut buffer, pulled, output_time_us), frames_asked);
        assert!(
            pulled.iter().all(|sample| sample.is_finite()),
            "input {index}"
        );
    }
    let stats = buffer.stats();
    assert!(parsed > INPUTS / 2, "only {parsed} bodies parsed");
    assert!(stats.received > (INPUTS / 4) as u64, "{stats:?}");
    assert!(
        stats.rejected > 0,
        "no frame was refused: none reached the decoder? {stats:?}"
    );
}
