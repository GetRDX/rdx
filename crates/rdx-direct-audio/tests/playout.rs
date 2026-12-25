//! The viewer's buffer and the device pull (§6.1, §6.2, §6.4), fed as a session feeds them:
//! a real encoder makes the host's packets, a simulated link gives each an arrival time on
//! the viewer's clock (or loses it), the receive thread's end parses each body and puts its
//! frames in the queue, and a simulated output device calls `render` at its own pace with
//! an output time a fixed lead after the call. Time is the simulation's: nothing here reads
//! a clock.
//!
//! Where a stretch of output is checked "verbatim", it must equal, sample for sample, what a
//! decoder of its own gives for the same frames in order: anything the buffer dropped,
//! repeated, concealed or reset there would show.

use rdx_direct_audio::body::PRIMARY_MAX_LEN;
use rdx_direct_audio::body::{decode_body, encode_body, AudioBody, BodyPoint, Flags, BODY_MAX_LEN};
use rdx_direct_audio::queue::queue;
use rdx_direct_audio::{
    render, Buffer, BufferStats, Control, Decoder, Encoder, PlayoutTarget, AUDIO_BITRATE_BPS,
    AUDIO_CONCEAL_MAX_MS, AUDIO_QUEUE_MAX_MS, AUDIO_REDUCED_BITRATE_BPS, AUDIO_TARGET_MAX_MS,
    AUDIO_TARGET_MIN_MS, AUDIO_TARGET_START_MS, FRAME_LEN, FRAME_SAMPLES, SAMPLE_RATE,
};
use std::f64::consts::TAU;
use std::ops::Range;

/// The viewer's clock minus the host's: the buffer must never need it.
const OFFSET_US: i64 = 7_000_000_000;
/// The link's smallest transit.
const TRANSIT_US: i64 = 20_000;
/// The device's output time is this long after its call.
const LEAD_US: i64 = 12_000;
/// The device's usual period: 512 frames.
const PERIOD: usize = 512;
const LEVEL: f64 = 0.25 * 32767.0;
/// The tone most of the stream carries, left and right. Not whole hertz: a whole-hertz
/// tone repeats every second exactly, and so would its frames.
const TONE_A: (f64, f64) = (997.13, 1747.37);
/// A tone no frame near it carries.
const TONE_B: (f64, f64) = (3001.0, 3989.0);

fn pairs(seconds: f64) -> usize {
    (seconds * f64::from(SAMPLE_RATE)) as usize
}

#[derive(Clone, Copy)]
struct Block {
    hz: (f64, f64),
    point: BodyPoint,
    pause: bool,
    /// The host made a new encoder for this block (a new attempt, or sound after a pause).
    reset: bool,
    capture_us: i64,
}

/// `count` blocks of tone A at the full point, 10 ms apart from capture time 0.
fn blocks(count: usize) -> Vec<Block> {
    (0..count)
        .map(|index| Block {
            hz: TONE_A,
            point: BodyPoint::Full,
            pause: false,
            reset: index == 0,
            capture_us: index as i64 * 10_000,
        })
        .collect()
}

struct Packet {
    seq: u32,
    capture_us: i64,
    reset: bool,
    primary: Vec<u8>,
    body: Vec<u8>,
}

/// One block of the two tones, its first sample at `capture_us` of a continuous signal.
fn tone(block: &Block) -> [i16; FRAME_SAMPLES] {
    let first = block.capture_us * i64::from(SAMPLE_RATE) / 1_000_000;
    let mut pcm = [0i16; FRAME_SAMPLES];
    for (offset, pair) in pcm.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        let at = (first + offset as i64) as f64 / f64::from(SAMPLE_RATE);
        pair[0] = (LEVEL * (TAU * block.hz.0 * at).sin()).round() as i16;
        pair[1] = (LEVEL * (TAU * block.hz.1 * at).sin()).round() as i16;
    }
    pcm
}

/// The host's packets: one per block, seq counting from 0, the previous frame carried at
/// the full point when it was captured exactly 10 ms earlier by the same encoder (§4.1).
fn send(blocks: &[Block]) -> Vec<Packet> {
    let mut encoder: Option<Encoder> = None;
    let mut previous: Option<(i64, Vec<u8>)> = None;
    let mut packets = Vec::new();
    for (seq, block) in blocks.iter().enumerate() {
        if block.reset || encoder.is_none() {
            encoder = Some(Encoder::new().expect("an encoder"));
            previous = None;
        }
        let encoder = encoder.as_mut().expect("made above");
        let bitrate = match block.point {
            BodyPoint::Full => AUDIO_BITRATE_BPS,
            BodyPoint::Reduced => AUDIO_REDUCED_BITRATE_BPS,
        };
        encoder.set_bitrate(bitrate).expect("the point's bitrate");
        let mut frame = [0u8; PRIMARY_MAX_LEN];
        let len = encoder.encode(&tone(block), &mut frame).expect("a block");
        let primary = frame[..len].to_vec();
        let redundant = match (&previous, block.point) {
            (Some((capture_us, frame)), BodyPoint::Full)
                if *capture_us == block.capture_us - 10_000 =>
            {
                frame.clone()
            }
            _ => Vec::new(),
        };
        let flags = Flags {
            reset: block.reset,
            pause: block.pause,
            point: block.point,
        };
        let mut body = [0u8; BODY_MAX_LEN];
        let body_len = encode_body(
            &AudioBody {
                seq: seq as u32,
                capture_us: block.capture_us,
                flags,
                primary: &primary,
                redundant: &redundant,
            },
            &mut body,
        )
        .expect("a body");
        packets.push(Packet {
            seq: seq as u32,
            capture_us: block.capture_us,
            reset: block.reset,
            primary: primary.clone(),
            body: body[..body_len].to_vec(),
        });
        previous = Some((block.capture_us, primary));
    }
    packets
}

/// When each packet reaches the viewer, by the link's `delay` beyond the smallest transit
/// (None: lost), in order of arrival.
fn arrive(packets: &[Packet], delay: impl Fn(&Packet) -> Option<i64>) -> Vec<(i64, usize)> {
    let mut arrivals: Vec<(i64, usize)> = packets
        .iter()
        .enumerate()
        .filter_map(|(index, packet)| {
            delay(packet).map(|delay| (packet.capture_us + OFFSET_US + TRANSIT_US + delay, index))
        })
        .collect();
    arrivals.sort();
    arrivals
}

/// A decoder of its own through `packets` in order, reset where the host reset, concealing
/// at the seqs in `concealed`.
fn reference(packets: &[Packet], concealed: &[u32]) -> Vec<f32> {
    let mut decoder = Decoder::new().expect("a decoder");
    let mut out = Vec::new();
    let mut frame = [0f32; FRAME_SAMPLES];
    for packet in packets {
        if packet.reset {
            decoder.reset().expect("reset");
        }
        let input = (!concealed.contains(&packet.seq)).then_some(&packet.primary[..]);
        decoder.decode(input, &mut frame).expect("a frame");
        out.extend_from_slice(&frame);
    }
    out
}

struct Render {
    /// The render's first sample in the output.
    at: usize,
    stats: BufferStats,
}

struct Played {
    out: Vec<f32>,
    renders: Vec<Render>,
    /// The seqs of the bodies the full queue refused, which only a device switch allows.
    refused: Vec<u32>,
    /// The seqs no copy of which reached the queue: refused, and not carried by the next
    /// body the queue took.
    missing: Vec<u32>,
}

impl Played {
    /// The statistics after the render that played output pair `pair`.
    fn stats_at(&self, pair: usize) -> BufferStats {
        let index = self
            .renders
            .partition_point(|render| render.at <= pair * 2)
            .saturating_sub(1);
        self.renders[index].stats
    }

    fn last(&self) -> BufferStats {
        self.renders.last().expect("a render").stats
    }
}

struct Device {
    /// Frames asked for by the call with this index.
    period: fn(usize) -> usize,
    /// How much slower than the host's clock the device's clock runs, in parts per million:
    /// a positive value takes longer than the host for the same frames.
    ppm: f64,
    switch: Option<Switch>,
}

/// The default output device changes (probe P5): from output pair `at` on the calls come
/// `stall_us` later than before, after a gap with no call at all, and from `step_after`
/// pairs after that the output time is `lead_us` further after the call (the new device's
/// latency, which the shell reads on its own queue after the change, so calls may resume
/// with the old one). From `at` on the queue may be full: its refusals are the receive
/// thread's to count.
#[derive(Clone, Copy)]
struct Switch {
    at: usize,
    stall_us: i64,
    lead_us: i64,
    step_after: usize,
}

const STEADY: Device = Device {
    period: |_| PERIOD,
    ppm: 0.0,
    switch: None,
};

/// Plays `total` output frames. Before each device call, every packet that has arrived is
/// parsed and put in the queue as the receive thread does, and `before` sees the call's time
/// and the buffer's control.
fn play(
    packets: &[Packet],
    arrivals: &[(i64, usize)],
    total: usize,
    device: &Device,
    before: impl FnMut(i64, &Control),
) -> Played {
    let target = PlayoutTarget::default();
    play_to(target, packets, arrivals, total, device, before)
}

/// As [`play`], with a buffer made for `target`.
fn play_to(
    target: PlayoutTarget,
    packets: &[Packet],
    arrivals: &[(i64, usize)],
    total: usize,
    device: &Device,
    mut before: impl FnMut(i64, &Control),
) -> Played {
    let (mut producer, consumer) = queue();
    let mut buffer = Buffer::new(consumer, Decoder::new().expect("a decoder"), target);
    let control = buffer.control();
    let mut next = 0;
    let mut played = Played {
        out: Vec::with_capacity(total * 2),
        renders: Vec::new(),
        refused: Vec::new(),
        missing: Vec::new(),
    };
    // The seqs a copy of which the queue took. A refused body put in nothing: the queue was
    // full before it, and nothing is taken out between the pushes before one call.
    let mut entered = std::collections::HashSet::new();
    let mut call = 0;
    while played.out.len() < total * 2 {
        let done = played.out.len() / 2;
        let elapsed = done as f64 * 1e6 / f64::from(SAMPLE_RATE) * (1.0 + device.ppm * 1e-6);
        let switched = device.switch.filter(|switch| done >= switch.at);
        let time = OFFSET_US + elapsed.round() as i64 + switched.map_or(0, |s| s.stall_us);
        while let Some(&(arrival, index)) = arrivals.get(next).filter(|(at, _)| *at <= time) {
            let body = decode_body(&packets[index].body).expect("the host's body");
            if producer.push_body(&body, arrival).is_ok() {
                entered.insert(body.seq);
                if !body.redundant.is_empty() {
                    entered.insert(body.seq.wrapping_sub(1));
                }
            } else {
                assert!(switched.is_some(), "the queue has room at pair {done}");
                played.refused.push(body.seq);
            }
            next += 1;
        }
        before(time, &control);
        let frames = (device.period)(call);
        call += 1;
        let mut out = vec![f32::NAN; frames * 2];
        let stepped = switched.filter(|s| done >= s.at + s.step_after);
        let lead = LEAD_US + stepped.map_or(0, |s| s.lead_us);
        assert_eq!(render(&mut buffer, &mut out, time + lead), frames);
        assert!(out.iter().all(|sample| sample.is_finite()), "call {call}");
        played.renders.push(Render {
            at: played.out.len(),
            stats: buffer.stats(),
        });
        played.out.extend_from_slice(&out);
    }
    played.missing = played
        .refused
        .iter()
        .copied()
        .filter(|seq| !entered.contains(seq))
        .collect();
    played
}

/// `out[from..from + len]` (in samples) is, sample for sample, a stretch of `reference`.
fn assert_verbatim(out: &[f32], from: usize, len: usize, reference: &[f32]) {
    const PROBE: usize = 64;
    let probe = &out[from..from + PROBE];
    let start = (0..reference.len() - PROBE)
        .step_by(2)
        .find(|&at| &reference[at..at + PROBE] == probe)
        .unwrap_or_else(|| panic!("the output at sample {from} is in no stretch of the reference"));
    assert!(start + len <= reference.len(), "the reference ends first");
    if let Some(offset) = (0..len).find(|&offset| out[from + offset] != reference[start + offset]) {
        panic!(
            "the output leaves the reference {offset} samples after sample {from} \
             (frame {} of the reference)",
            (start + offset) / FRAME_SAMPLES
        );
    }
}

/// From pair `from` on the output is silent until a decoder started anew at one of the frames
/// `packets[firsts]` plays, faded in (§6.1, §6.4): over its first 5 ms each sample is the new
/// decoder's times (k + 1) / 240, and after them the new decoder's exactly. Gives the pair
/// where it starts.
fn assert_fades_in(out: &[f32], from: usize, packets: &[Packet], firsts: Range<usize>) -> usize {
    let ramp = pairs(0.005);
    // Past the ramp, where the gain is 1 again, to the end of the frame: no slip touches the
    // first frame a new decoder plays.
    let exact = ramp + 10..FRAME_LEN;
    // The first sample of the fade is 1/240 of the decoder's, which may be very near zero.
    let sound = (from..out.len() / 2)
        .find(|&pair| out[pair * 2..pair * 2 + 2] != [0.0, 0.0])
        .unwrap_or_else(|| panic!("no sound after pair {from}"));
    let (start, fresh) = firsts
        .filter(|&first| first + 3 <= packets.len())
        .find_map(|first| {
            let fresh = reference(&packets[first..first + 3], &[]);
            (sound.saturating_sub(4).max(from)..=sound)
                .find(|&start| {
                    out[(start + exact.start) * 2..(start + exact.end) * 2]
                        == fresh[exact.start * 2..exact.end * 2]
                })
                .map(|start| (start, fresh))
        })
        .unwrap_or_else(|| panic!("no new decoder's output after pair {from}"));
    assert!(
        out[from * 2..start * 2].iter().all(|&sample| sample == 0.0),
        "sound between pair {from} and the new decoder's at {start}"
    );
    let mut checked = 0;
    for k in 0..ramp {
        for side in 0..2 {
            let new = fresh[k * 2 + side];
            // A new decoder's first frame starts quietly; the ratio of two floats stays exact
            // well below this.
            if new.abs() < 0.001 {
                continue;
            }
            checked += 1;
            let gain = f64::from(out[(start + k) * 2 + side]) / f64::from(new);
            let expected = (k + 1) as f64 / ramp as f64;
            assert!(
                (gain - expected).abs() < 0.01,
                "pair {k} of the fade-in: gain {gain}, expected {expected}"
            );
        }
    }
    // Most of the ramp is louder than the skip threshold: silence would check nothing.
    assert!(checked > ramp, "{checked} samples of the fade-in checked");
    start
}

/// The first pair at or after `from` where at least `len` pairs of exact zeros begin.
fn silence_start(samples: &[f32], from: usize, len: usize) -> Option<usize> {
    let pairs = samples.as_chunks::<2>().0;
    let mut run = 0;
    for (index, pair) in pairs.iter().enumerate().skip(from) {
        run = if *pair == [0.0, 0.0] { run + 1 } else { 0 };
        if run == len {
            return Some(index + 1 - len);
        }
    }
    None
}

fn channel(samples: &[f32], side: usize) -> Vec<f32> {
    samples.iter().skip(side).step_by(2).copied().collect()
}

/// The power of one frequency (Goertzel).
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

/// The largest difference between two neighbouring samples of one channel.
fn largest_step(samples: &[f32]) -> f32 {
    (0..2)
        .flat_map(|side| {
            let one = channel(samples, side);
            one.windows(2)
                .map(|pair| (pair[1] - pair[0]).abs())
                .collect::<Vec<_>>()
        })
        .fold(0.0, f32::max)
}

/// The longest run of exact zeros in `samples`, in frames.
fn longest_silence(samples: &[f32]) -> usize {
    let (mut longest, mut run) = (0, 0);
    for pair in samples.as_chunks::<2>().0 {
        run = if *pair == [0.0, 0.0] { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    longest
}

/// Redundancy (§4.4): a single lost packet is filled from its successor, so the tone plays
/// on as if nothing was lost: no concealment, no gap, not a sample different.
#[test]
fn a_single_lost_packet_is_filled_from_its_successor() {
    let packets = send(&blocks(800));
    let is_lost = |seq: u32| (250..750).contains(&seq) && seq.is_multiple_of(37);
    let arrivals = arrive(&packets, |packet| (!is_lost(packet.seq)).then_some(0));
    let played = play(&packets, &arrivals, pairs(7.8), &STEADY, |_, _| {});
    let lost = (0..800).filter(|&seq| is_lost(seq)).count() as u64;
    let stats = played.last();
    assert_eq!(stats.recovered, lost, "{stats:?}");
    assert_eq!(
        (stats.lost, stats.concealed_ms, stats.underruns),
        (0, 0, 0),
        "{stats:?}"
    );
    let (from, to) = (pairs(3.0), pairs(7.5));
    assert_eq!(
        played.stats_at(from).slips,
        stats.slips,
        "a slip in the stretch checked"
    );
    assert_verbatim(
        &played.out,
        from * 2,
        (to - from) * 2,
        &reference(&packets, &[]),
    );
}

/// A burst longer than the buffer holds (§4.4, §6.1): tone B sits in seven frames that are
/// lost with the packet after them, and comes late, after its place was played. The buffer
/// conceals for 50 ms, then plays silence until it has the target again, restarts at the
/// frame the next packet carries, and never plays the late frames: no tone B comes out.
#[test]
fn a_burst_is_concealed_then_silent_and_its_late_frames_are_not_played() {
    let mut blocks = blocks(700);
    for block in &mut blocks[400..407] {
        block.hz = TONE_B;
    }
    let packets = send(&blocks);
    let arrivals = arrive(&packets, |packet| match packet.seq {
        400..=407 => Some(300_000),
        _ => Some(0),
    });
    let played = play(&packets, &arrivals, pairs(6.8), &STEADY, |_, _| {});
    let stats = played.last();
    assert_eq!(stats.underruns, 1, "{stats:?}");
    assert_eq!(
        stats.concealed_ms,
        u64::from(AUDIO_CONCEAL_MAX_MS),
        "{stats:?}"
    );
    assert_eq!(
        (stats.lost, stats.late, stats.recovered),
        (7, 7, 1),
        "{stats:?}"
    );
    let gap = &played.out[pairs(3.9) * 2..pairs(4.5) * 2];
    assert!(
        longest_silence(gap) >= pairs(0.02),
        "no silence after concealment"
    );
    for side in 0..2 {
        let samples = channel(&played.out[pairs(3.5) * 2..], side);
        let tone_a = power_at(&samples, [TONE_A.0, TONE_A.1][side]);
        let tone_b = power_at(&samples, [TONE_B.0, TONE_B.1][side]);
        assert!(
            tone_b < tone_a * 1e-4,
            "channel {side}: B {tone_b:e}, A {tone_a:e}"
        );
    }
}

/// An Opus frame the decoder refuses is a lost frame (§4.1): it is concealed, and what the
/// decoder left in its output is never played.
#[test]
fn a_frame_the_decoder_refuses_is_concealed() {
    let mut packets = send(&blocks(600));
    // A 5 ms frame in seq 400, which the decoder refuses before reading it.
    let mut five_ms = opus::Encoder::new(
        SAMPLE_RATE,
        opus::Channels::Stereo,
        opus::Application::LowDelay,
    )
    .expect("an encoder");
    let mut frame = [0u8; PRIMARY_MAX_LEN];
    let len = five_ms
        .encode(&[0i16; FRAME_SAMPLES / 2], &mut frame)
        .expect("5 ms");
    let bad = &mut packets[400];
    let mut body = [0u8; BODY_MAX_LEN];
    let body_len = encode_body(
        &AudioBody {
            seq: 400,
            capture_us: bad.capture_us,
            flags: Flags {
                reset: false,
                pause: false,
                point: BodyPoint::Full,
            },
            primary: &frame[..len],
            redundant: &[],
        },
        &mut body,
    )
    .expect("a body");
    bad.body = body[..body_len].to_vec();
    let arrivals = arrive(&packets, |_| Some(0));
    let played = play(&packets, &arrivals, pairs(5.8), &STEADY, |_, _| {});
    let stats = played.last();
    assert_eq!((stats.rejected, stats.concealed_ms), (1, 10), "{stats:?}");
    let (from, to) = (pairs(3.0), pairs(5.0));
    assert_eq!(
        played.stats_at(from).slips,
        stats.slips,
        "a slip in the stretch checked"
    );
    assert_verbatim(
        &played.out,
        from * 2,
        (to - from) * 2,
        &reference(&packets, &[400]),
    );
}

/// A packet's delay beyond the smallest transit, drawn for each packet by its seq.
type Jitter = fn(&mut Rng, u32) -> i64;
/// A packet's delay by its seq; None: lost.
type Link = fn(u32) -> Option<i64>;

/// splitmix64: the same link on every run.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }
}

/// The target follows the jitter (§6.1): the start value until the window holds a second,
/// then the floor on a steady link, the p95 and margin on a jittery one, the ceiling when a
/// tenth of the frames come 300 ms late (in runs, so the next packet's redundant copy is late
/// too). Whatever the link, no render finds the buffer's delay past the target by more than
/// the burst rule allows, nor the target past the ceiling. A buffer made with another target
/// (the viewer's audio delay) holds to its own start, floor and ceiling.
#[test]
fn the_target_follows_the_jitter_between_floor_and_ceiling() {
    let targets = [
        (
            AUDIO_TARGET_MIN_MS,
            AUDIO_TARGET_START_MS,
            AUDIO_TARGET_MAX_MS,
            AUDIO_QUEUE_MAX_MS,
        ),
        (10, 20, 60, 140),
    ];
    let packets = send(&blocks(1500));
    for (min_ms, start_ms, max_ms, queue_max_ms) in targets {
        let made = PlayoutTarget::new(min_ms, start_ms, max_ms, queue_max_ms).expect("a target");
        let (floor, start, ceiling) = (
            i64::from(min_ms) * 1000,
            i64::from(start_ms) * 1000,
            i64::from(max_ms) * 1000,
        );
        // (link, the target's range once the window holds the link)
        let links: [(&str, Jitter, (i64, i64)); 3] = [
            ("steady", |_, _| 0, (floor, floor)),
            // A frame comes by the earlier of its packet and the next one's redundant copy,
            // 10 ms later: P(d > x) = (60 - x)(70 - x) / 3600 is 5 % at x = 50.7 ms, so the
            // target is about 55.7 ms, where the ceiling allows it.
            (
                "uniform 0-60 ms",
                |rng, _| rng.below(60_000) as i64,
                (51_000.min(ceiling), 61_000.min(ceiling)),
            ),
            (
                "a tenth late by 300 ms, in runs of ten",
                |_, seq| match Rng(u64::from(seq / 10)).below(10) {
                    0 => 300_000,
                    _ => 0,
                },
                (ceiling, ceiling),
            ),
        ];
        for (name, delay, (low, high)) in links {
            let name = format!("{name}, target {min_ms}-{max_ms} ms");
            let mut rng = Rng(7);
            let delays: Vec<i64> = packets
                .iter()
                .map(|packet| delay(&mut rng, packet.seq))
                .collect();
            let arrivals = arrive(&packets, |packet| Some(delays[packet.seq as usize]));
            let played = play_to(made, &packets, &arrivals, pairs(14.5), &STEADY, |_, _| {});
            let first = played.renders[0].stats;
            assert_eq!(i64::from(first.target_delay_us), start, "{name}: {first:?}");
            for render in &played.renders {
                let stats = render.stats;
                let (target, current) = (
                    i64::from(stats.target_delay_us),
                    i64::from(stats.current_delay_us),
                );
                assert!(target <= ceiling, "{name}: {stats:?}");
                assert!(current <= target + 60_000, "{name}: {stats:?}");
            }
            let target = i64::from(played.stats_at(pairs(14.0)).target_delay_us);
            assert!((low..=high).contains(&target), "{name}: target {target}");
        }
    }
}

/// A target is made only of numbers the buffer can keep (§6.1): floor, start, ceiling and
/// the most held in that order, and no more held than the buffer has room for (32 frames).
#[test]
fn a_target_out_of_order_or_past_the_buffers_room_is_refused() {
    assert_eq!(
        PlayoutTarget::new(
            AUDIO_TARGET_MIN_MS,
            AUDIO_TARGET_START_MS,
            AUDIO_TARGET_MAX_MS,
            AUDIO_QUEUE_MAX_MS
        ),
        Some(PlayoutTarget::default())
    );
    assert!(PlayoutTarget::new(10, 10, 10, 320).is_some());
    for (min, start, max, queue_max) in [
        (31, 30, 120, 200),
        (15, 121, 120, 200),
        (15, 30, 201, 200),
        (15, 30, 120, 330),
    ] {
        assert_eq!(
            PlayoutTarget::new(min, start, max, queue_max),
            None,
            "{min} {start} {max} {queue_max}"
        );
    }
}

/// A buffer that ran dry starts again only once it holds the target, and a stall that
/// releases its packets all at once is dropped down to the target in one step (§6.1). Each
/// place is counted once: lost when nothing came for it, dropped when it came and was not
/// played. While nothing plays the buffer reports no output-minus-capture, and sound starts
/// again with a new decoder, faded in.
#[test]
fn a_drained_buffer_restarts_at_the_target_and_a_released_stall_drops_to_it() {
    let packets = send(&blocks(800));
    // (case, the link, places lost, frames dropped at least)
    let cases: [(&str, Link, u64, u64); 2] = [
        (
            "300 ms lost",
            // 429 comes as the redundant frame of 430.
            |seq| (!(400..430).contains(&seq)).then_some(0),
            29,
            0,
        ),
        (
            "300 ms held, then released",
            |seq| match seq {
                400..430 => Some(i64::from(430 - seq) * 10_000),
                _ => Some(0),
            },
            0,
            // Single release step drops floor((289.3 ms - 95 ms) / 10 ms) = 19 frames down to
            // target; slew-limited post-spike target decay then drains smoothly via 5 ms slips
            // without a second mid-playback hard burst drop.
            19,
        ),
    ];
    for (name, link, lost, dropped) in cases {
        let arrivals = arrive(&packets, |packet| link(packet.seq));
        let played = play(&packets, &arrivals, pairs(7.8), &STEADY, |_, _| {});
        let stats = played.last();
        assert_eq!(
            (stats.underruns, stats.lost),
            (1, lost),
            "{name}: {stats:?}"
        );
        assert!(stats.dropped >= dropped, "{name}: {stats:?}");
        // The first render that plays sound again after the silence.
        let silent = (pairs(4.0)..pairs(5.0))
            .find(|&pair| played.out[pair * 2..pair * 2 + 2] == [0.0, 0.0])
            .expect("silence after the underrun");
        let resumed = (silent..pairs(6.0))
            .find(|&pair| played.out[pair * 2] != 0.0)
            .expect("sound again");
        let restart = played.stats_at(resumed);
        let target = restart.target_delay_us;
        assert!(restart.current_delay_us >= target, "{name}: {restart:?}");
        // One device period at most past it: the level grows by a period between calls.
        assert!(
            restart.current_delay_us <= target + 11_000,
            "{name}: {restart:?}"
        );
        assert!(
            restart.output_minus_capture_us.is_some(),
            "{name}: {restart:?}"
        );
        let waiting = played.stats_at(resumed - 1);
        assert_eq!(waiting.output_minus_capture_us, None, "{name}: {waiting:?}");
        assert_eq!(
            assert_fades_in(&played.out, silent, &packets, 400..440),
            resumed,
            "{name}"
        );
    }
}

/// A new attempt (§4.1, §6.1): the host counts from 0 again, a second later in capture, while
/// the end of the old attempt is still held, here because the link held the old attempt's
/// last 100 ms and let it go just before the new attempt's first packet. The new attempt's
/// RESET packet is lost and its seq 0 comes as the redundant frame of seq 1. What is held of
/// the old attempt is dropped, no frame of the new one is taken for late, and sound resumes at
/// the target from the new attempt's first frame, with a new decoder, faded in.
#[test]
fn a_new_attempt_drops_what_is_held_of_the_old_one_and_plays_from_its_first_frame() {
    let mut packets = send(&blocks(300));
    let old_len = packets.len();
    let mut attempt = blocks(300);
    for block in &mut attempt {
        block.capture_us += 4_000_000;
    }
    packets.extend(send(&attempt));
    // The new attempt's seq 1 arrives at this capture time's usual arrival.
    let seq_one_us = 4_010_000;
    let arrivals = arrive(&packets, |packet| match packet.capture_us {
        4_000_000 => None,
        capture_us @ 2_900_000..3_000_000 => Some(seq_one_us - 1 - capture_us),
        _ => Some(0),
    });
    let played = play(&packets, &arrivals, pairs(6.5), &STEADY, |_, _| {});
    let stats = played.last();
    assert_eq!(
        (
            stats.late,
            stats.lost,
            stats.dropped,
            stats.recovered,
            stats.underruns
        ),
        (0, 0, 10, 1, 1),
        "{stats:?}"
    );
    let silent = silence_start(&played.out, pairs(2.5), pairs(0.5)).expect("silence");
    let new = &packets[old_len..];
    let resumed = assert_fades_in(&played.out, silent, new, 0..1);
    let restart = played.stats_at(resumed);
    let target = restart.target_delay_us;
    assert!(restart.current_delay_us >= target, "{restart:?}");
    assert!(restart.current_delay_us <= target + 11_000, "{restart:?}");
    let (from, to) = (resumed + pairs(0.01), resumed + pairs(1.0));
    assert_eq!(
        played.stats_at(from).slips,
        played.stats_at(to).slips,
        "a slip in the stretch checked"
    );
    assert_verbatim(&played.out, from * 2, (to - from) * 2, &reference(new, &[]));
}

/// Clock drift (§6.2): a device 2000 ppm slower or faster than the host's clock is followed
/// by 5 ms slips, at most one per 100 ms, with no underrun and no loss, and each slip is
/// crossfaded: the tone never jumps.
#[test]
fn drift_is_absorbed_by_crossfaded_slips() {
    let packets = send(&blocks(2200));
    let arrivals = arrive(&packets, |_| Some(0));
    for ppm in [2000.0, -2000.0] {
        let device = Device {
            period: |_| PERIOD,
            ppm,
            switch: None,
        };
        let played = play(&packets, &arrivals, pairs(21.0), &device, |_, _| {});
        let stats = played.last();
        assert_eq!((stats.underruns, stats.lost), (0, 0), "{ppm}: {stats:?}");
        let slips = stats.slips - played.stats_at(pairs(4.0)).slips;
        // 2 ms a second over 17 s is about seven 5 ms slips.
        assert!((4..=12).contains(&slips), "{ppm}: {slips} slips");
        let target = i64::from(stats.target_delay_us);
        let current = i64::from(stats.current_delay_us);
        assert!(
            (target - 5_000..=target + 15_000).contains(&current),
            "{ppm}: {stats:?}"
        );
        let largest_step = played.out[pairs(2.0) * 2..]
            .as_chunks::<2>()
            .0
            .windows(2)
            .map(|pairs| {
                (pairs[1][0] - pairs[0][0])
                    .abs()
                    .max((pairs[1][1] - pairs[0][1]).abs())
            })
            .fold(0.0f32, f32::max);
        assert!(largest_step < 0.2, "{ppm}: a step of {largest_step}");
    }
}

/// A change of the default output device (probe P5): about 336 ms without a call, while the
/// queue fills and refuses what comes after, then calls whose output time is the new
/// device's latency after them: the same, 40 ms less or more, 150 ms more (built-in speakers
/// to Bluetooth), and 150 ms more only some calls after they resumed (the shell reads the new
/// latency after the change). Over a link with up to 8 ms of jitter, the target at its floor.
/// What the full queue refused and no later body carried is lost, and nothing else: no
/// underrun, nothing late, the target not raised, the stale frames held at the stall dropped
/// and none more, and sound again within 100 ms of the calls' return.
#[test]
fn a_change_of_output_device_loses_only_what_the_queue_refused() {
    let packets = send(&blocks(800));
    let mut rng = Rng(11);
    let delays: Vec<i64> = packets.iter().map(|_| rng.below(8_000) as i64).collect();
    let arrivals = arrive(&packets, |packet| Some(delays[packet.seq as usize]));
    let cases = [
        ("the same latency", 0, 0),
        ("40 ms less", -40_000, 0),
        ("40 ms more", 40_000, 0),
        ("150 ms more", 150_000, 0),
        ("150 ms more, after five calls", 150_000, 5 * PERIOD),
    ];
    for (name, lead_us, step_after) in cases {
        let device = Device {
            period: |_| PERIOD,
            ppm: 0.0,
            switch: Some(Switch {
                at: pairs(4.0),
                stall_us: 336_000,
                lead_us,
                step_after,
            }),
        };
        let played = play(&packets, &arrivals, pairs(7.0), &device, |_, _| {});
        let stats = played.last();
        let before = played.stats_at(pairs(3.9));
        assert!(
            !played.missing.is_empty(),
            "{name}: the queue refused nothing"
        );
        assert_eq!(
            (stats.underruns, stats.late, stats.lost),
            (0, 0, played.missing.len() as u64),
            "{name}: {stats:?}, refused {:?}",
            played.refused
        );
        // What the queue held at the stall is stale: all of it is dropped but what the target
        // keeps (at most three frames at 15 ms), and what the store held before it (at most
        // three).
        assert_eq!(before.dropped, 0, "{name}: {before:?}");
        assert!((29..=35).contains(&stats.dropped), "{name}: {stats:?}");
        assert_eq!(
            stats.target_delay_us, before.target_delay_us,
            "{name}: {stats:?}"
        );
        let after = &played.out[pairs(4.1) * 2..pairs(6.9) * 2];
        assert!(
            longest_silence(after) < pairs(0.01),
            "{name}: a gap after the switch"
        );
    }
}

/// A jump of the output time past the burst rule's 60 ms with the same latency (the device
/// stalled and came back, or restarted on the same output) fades the playing sound out over
/// 5 ms instead of cutting it, wherever in a frame the jump falls: the call's output time
/// moves 15 frames of 32 samples, so the jump meets every phase of the 10 ms frame in turn.
#[test]
fn a_jump_restart_on_the_same_device_fades_the_sound_out() {
    let packets = send(&blocks(800));
    let arrivals = arrive(&packets, |_| Some(0));
    for phase in 0..FRAME_LEN / 32 {
        let device = Device {
            period: |_| PERIOD,
            ppm: 0.0,
            switch: Some(Switch {
                at: pairs(4.0) + phase * PERIOD,
                stall_us: 100_000,
                lead_us: 0,
                step_after: 0,
            }),
        };
        let played = play(&packets, &arrivals, pairs(6.0), &device, |_, _| {});
        let around = &played.out[pairs(3.9) * 2..pairs(5.0) * 2];
        let step = largest_step(around);
        // The tones' own steepest slope is 0.057 per sample; a cut at full gain is up to 0.25.
        assert!(
            step < 0.08,
            "phase {phase}: the jump cuts the sound by {step}"
        );
        let after = &played.out[pairs(4.5) * 2..pairs(5.9) * 2];
        assert!(
            longest_silence(after) < pairs(0.01),
            "phase {phase}: no sound"
        );
    }
}

/// A jump that lands in the silent tail of a PAUSE frame (its fade is over, its samples are
/// not) has nothing to fade: no concealed frame is played for it, as the pause's own drain
/// plays none. The pause is tried at frames whose ends meet the device's calls at every phase;
/// some of them put a call's start in that tail.
#[test]
fn a_jump_in_the_tail_of_a_pause_frame_conceals_nothing() {
    let mut hits = 0;
    for pause_at in 900..930 {
        let mut blocks = blocks(pause_at + 1);
        blocks[pause_at].pause = true;
        let packets = send(&blocks);
        let arrivals = arrive(&packets, |_| Some(0));
        let steady = play(&packets, &arrivals, pairs(10.0), &STEADY, |_, _| {});
        let quiet = silence_start(&steady.out, pairs(8.0), pairs(0.5)).expect("the pause");
        let call = quiet.div_ceil(PERIOD) * PERIOD;
        // The frame's fade ends at `quiet` and the frame 240 pairs later.
        if call - quiet >= FRAME_LEN / 2 {
            continue;
        }
        hits += 1;
        let device = Device {
            period: |_| PERIOD,
            ppm: 0.0,
            switch: Some(Switch {
                at: call,
                stall_us: 100_000,
                lead_us: 0,
                step_after: 0,
            }),
        };
        let played = play(&packets, &arrivals, pairs(10.0), &device, |_, _| {});
        let stats = played.last();
        assert_eq!(
            (stats.concealed_ms, stats.underruns, stats.lost),
            (0, 0, 0),
            "pause at block {pause_at}: {stats:?}"
        );
    }
    assert!(hits > 0, "no pause met a call's start in its tail");
}

/// A step of the device's latency of 60 ms or less with no stall (a change of the output's
/// route, an effect switched on): the output time of the calls moves by the step at once. It
/// is not a restart, so the level rules take it, and what the new latency adds to the level
/// is audio that is not held: nothing is dropped, lost, removed or concealed for it, the
/// target is not raised by an underrun, and the level stays within the slip rule's 10 ms of
/// the target. The lead is learnt in one-second buckets, so the step is tried at ten offsets
/// over a second, which meet the buckets' rolls at every phase.
#[test]
fn a_latency_step_of_up_to_60_ms_is_absorbed_by_the_level_rules() {
    let packets = send(&blocks(1200));
    let mut rng = Rng(11);
    let delays: Vec<i64> = packets.iter().map(|_| rng.below(8_000) as i64).collect();
    let arrivals = arrive(&packets, |packet| Some(delays[packet.seq as usize]));
    for offset in 0..10 {
        for lead_us in [-59_000, -45_000, 45_000, 50_000, 55_000, 59_000] {
            let at = pairs(4.0) + pairs(0.1 * f64::from(offset));
            let device = Device {
                period: |_| PERIOD,
                ppm: 0.0,
                switch: Some(Switch {
                    at,
                    stall_us: 0,
                    lead_us,
                    step_after: 0,
                }),
            };
            let played = play(&packets, &arrivals, pairs(10.0), &device, |_, _| {});
            let name = format!("a step of {} ms at {at}", lead_us / 1000);
            let stats = played.last();
            assert_eq!(
                (stats.underruns, stats.lost, stats.late, stats.concealed_ms),
                (0, 0, 0, 0),
                "{name}: {stats:?}"
            );
            let before = played.stats_at(at - PERIOD);
            assert_eq!(stats.target_delay_us, before.target_delay_us, "{name}");
            assert!(stats.slips <= before.slips + 2, "{name}: {stats:?}");
            let settled = played.stats_at(at + pairs(3.0));
            assert!(
                settled.current_delay_us <= settled.target_delay_us + 10_000,
                "{name}: {settled:?}"
            );
            let around = &played.out[(at - PERIOD) * 2..pairs(9.9) * 2];
            assert!(longest_silence(around) < pairs(0.001), "{name}: a gap");
            let step = largest_step(around);
            assert!(step < 0.08, "{name}: the sound jumps by {step}");
        }
    }
}

/// The operating points, viewer half (§5.5): full to reduced (no redundancy) and back
/// plays every frame through one decoder, without a reset; then the host pauses with three
/// PAUSE packets and sends nothing for a second, which drains to silence without an
/// underrun or a loss, and sound resumes with RESET.
#[test]
fn a_point_switch_keeps_every_frame_and_a_pause_is_not_loss() {
    let mut blocks = blocks(1100);
    for block in &mut blocks[500..700] {
        block.point = BodyPoint::Reduced;
    }
    for block in &mut blocks[900..903] {
        block.pause = true;
    }
    for block in &mut blocks[903..] {
        block.capture_us += 1_000_000;
    }
    blocks[903].reset = true;
    let packets = send(&blocks);
    let arrivals = arrive(&packets, |_| Some(0));
    let played = play(&packets, &arrivals, pairs(11.8), &STEADY, |_, _| {});
    let stats = played.last();
    assert_eq!(
        (
            stats.lost,
            stats.concealed_ms,
            stats.underruns,
            stats.rejected
        ),
        (0, 0, 0, 0),
        "{stats:?}"
    );
    let reference = reference(&packets, &[]);
    let (from, to) = (pairs(3.0), pairs(8.8));
    assert_eq!(
        played.stats_at(from).slips,
        played.stats_at(to).slips,
        "a slip in the stretch checked"
    );
    assert_verbatim(&played.out, from * 2, (to - from) * 2, &reference);
    let pause = &played.out[pairs(9.0) * 2..pairs(10.2) * 2];
    assert!(
        longest_silence(pause) >= pairs(0.95),
        "the pause is not silent"
    );
    // The drain fades out: the last 0.25 ms before the pause's silence is near silent.
    let quiet = silence_start(&played.out, pairs(9.0), pairs(0.5)).expect("the pause");
    let tail = &played.out[(quiet - pairs(0.00025)) * 2..quiet * 2];
    let peak = tail
        .iter()
        .fold(0.0f32, |peak, &sample| peak.max(sample.abs()));
    assert!(peak < 0.03, "the pause cuts off at {peak}");
    let (from, to) = (pairs(10.5), pairs(11.5));
    assert_eq!(
        played.stats_at(from).slips,
        played.stats_at(to).slips,
        "a slip in the stretch checked"
    );
    assert_verbatim(&played.out, from * 2, (to - from) * 2, &reference);
}

/// The host turns sound off (§5.6) or pauses it with every PAUSE packet lost (§5.5): no PAUSE
/// reaches the buffer, only AUDIO_STATE, and the stream stops. The buffer drains to silence
/// as after PAUSE: no underrun, no loss, its target not raised, at most one concealed frame,
/// which fades the sound out over 5 ms. Said as the last packet arrives, or ahead of the last
/// three, which then still play. Sound resumes a second of capture later with RESET and the
/// next seq, a little before the host says it sends again, faded in.
#[test]
fn a_host_that_says_it_stopped_drains_to_silence_without_an_underrun() {
    let mut blocks = blocks(900);
    for block in &mut blocks[600..] {
        block.capture_us += 1_000_000;
    }
    blocks[600].reset = true;
    let packets = send(&blocks);
    let arrivals = arrive(&packets, |_| Some(0));
    let arrival = |seq: usize| arrivals[seq].0;
    for (name, off_at) in [
        ("said with the last packet", arrival(599)),
        ("said ahead of the last three", arrival(596) + 1),
    ] {
        let on_at = arrival(602);
        let played = play(&packets, &arrivals, pairs(9.5), &STEADY, |time, control| {
            control.set_host_sending(!(off_at..on_at).contains(&time));
        });
        let stats = played.last();
        assert_eq!(
            (stats.underruns, stats.lost, stats.late, stats.rejected),
            (0, 0, 0, 0),
            "{name}: {stats:?}"
        );
        assert!(stats.concealed_ms <= 10, "{name}: {stats:?}");
        let before = played.stats_at(pairs(5.9)).target_delay_us;
        assert_eq!(
            played.stats_at(pairs(6.5)).target_delay_us,
            before,
            "{name}: the target was raised"
        );
        let off = &played.out[pairs(6.2) * 2..pairs(6.9) * 2];
        assert_eq!(longest_silence(off), pairs(0.7), "{name}: sound while off");
        let quiet = silence_start(&played.out, pairs(5.9), pairs(0.5)).expect("the stop");
        let tail = &played.out[(quiet - pairs(0.00025)) * 2..quiet * 2];
        let peak = tail
            .iter()
            .fold(0.0f32, |peak, &sample| peak.max(sample.abs()));
        assert!(peak < 0.03, "{name}: the stop cuts off at {peak}");
        assert_fades_in(&played.out, quiet, &packets, 600..603);
    }
}

/// Mute (§6.4): exact zeros from the next render on while packets go on being counted; on
/// unmute the decoder starts over, so what plays is what a new decoder gives from some frame
/// on, faded in from silence.
#[test]
fn mute_plays_zeros_and_unmute_starts_the_decoder_over() {
    let packets = send(&blocks(700));
    let arrivals = arrive(&packets, |_| Some(0));
    let (mute_at, unmute_at) = (OFFSET_US + 3_000_000, OFFSET_US + 4_000_000);
    let played = play(&packets, &arrivals, pairs(6.0), &STEADY, |time, control| {
        if time >= mute_at {
            control.set_muted(time < unmute_at);
        }
    });
    let (muted, unmuted) = (pairs(3.0), pairs(4.0));
    let first_muted = played
        .renders
        .iter()
        .find(|render| render.at >= muted * 2)
        .expect("a render");
    let first_unmuted = played
        .renders
        .iter()
        .find(|render| render.at >= unmuted * 2)
        .expect("a render");
    assert!(
        played.out[first_muted.at..first_unmuted.at]
            .iter()
            .all(|&sample| sample == 0.0),
        "muted output is not silent"
    );
    let counted = first_unmuted.stats.received - first_muted.stats.received;
    assert!(
        (95..=105).contains(&counted),
        "{counted} packets counted while muted"
    );
    // What plays after the zeros left of the frame muted is a new decoder's, started at a
    // frame near the unmute and faded in.
    let unmuted_at = first_unmuted.at / 2;
    let start = assert_fades_in(&played.out, unmuted_at, &packets, 380..440);
    assert!(
        start - unmuted_at <= FRAME_LEN,
        "{} zeros after unmute",
        start - unmuted_at
    );
}

/// Volume (§6.4): a change ramps linearly over 5 ms, never as a step. Two runs that differ
/// only by a volume change at 3 s give, sample by sample, the ramp as their ratio.
#[test]
fn a_volume_change_ramps_over_five_ms() {
    let packets = send(&blocks(500));
    let arrivals = arrive(&packets, |_| Some(0));
    let change_at = OFFSET_US + 3_000_000;
    let full = play(&packets, &arrivals, pairs(4.0), &STEADY, |_, _| {});
    let quarter = play(&packets, &arrivals, pairs(4.0), &STEADY, |time, control| {
        if time >= change_at {
            control.set_volume(0.25);
        }
    });
    let start = full
        .renders
        .iter()
        .find(|render| render.at >= pairs(3.0) * 2)
        .expect("a render")
        .at;
    let ramp = pairs(0.005);
    let span = start / 2 - 10..start / 2 + ramp + 50;
    let mut checked = 0;
    for pair in span.clone() {
        let (a, b) = (full.out[pair * 2], quarter.out[pair * 2]);
        if a.abs() < 0.01 {
            continue;
        }
        checked += 1;
        let gain = f64::from(b) / f64::from(a);
        let expected = if pair < start / 2 {
            1.0
        } else if pair >= start / 2 + ramp {
            0.25
        } else {
            1.0 - 0.75 * (pair - start / 2 + 1) as f64 / ramp as f64
        };
        assert!(
            (gain - expected).abs() < 0.01,
            "pair {pair}: gain {gain}, expected {expected}"
        );
    }
    // Most of the span is louder than the skip threshold: silence would check nothing.
    assert!(checked > span.len() / 2, "{checked} samples checked");
    assert!(full.out[..start]
        .iter()
        .zip(&quarter.out[..start])
        .all(|(a, b)| a == b));
}

/// The device asks for any number of frames per call (probe P5: 557 and 558 when it
/// converts to 44.1 kHz, and others), and each call is filled whole; a buffer with half a
/// frame at its end gets that sample zeroed. The tone plays on without loss.
#[test]
fn a_render_of_any_size_is_filled_whole() {
    let packets = send(&blocks(600));
    let arrivals = arrive(&packets, |_| Some(0));
    let device = Device {
        period: |call| [557, 558, 1, 0, 333, 480, 512, 2, 557][call % 9],
        ppm: 0.0,
        switch: None,
    };
    let played = play(&packets, &arrivals, pairs(5.8), &device, |_, _| {});
    let stats = played.last();
    assert_eq!(
        (
            stats.lost,
            stats.concealed_ms,
            stats.underruns,
            stats.rejected
        ),
        (0, 0, 0, 0),
        "{stats:?}"
    );
    for window in played.out[pairs(1.0) * 2..].chunks_exact(pairs(0.005) * 2) {
        let rms = (window.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>() / window.len() as f64)
            .sqrt();
        assert!(rms > 0.05, "a gap: rms {rms}");
    }
    let (_producer, consumer) = queue();
    let mut buffer = Buffer::new(
        consumer,
        Decoder::new().expect("a decoder"),
        PlayoutTarget::default(),
    );
    let mut odd = [f32::NAN; 7];
    assert_eq!(render(&mut buffer, &mut odd, 0), 3);
    assert!(odd.iter().all(|&sample| sample == 0.0));
}

/// The host's capture times are the host's to choose: a stream whose capture times end
/// 5 ms short of the clock's last value plays to its end, and times that then jump about
/// the clock's range never stop the device's pull, which keeps filling every frame.
#[test]
fn capture_times_at_the_ends_of_the_clock_never_stop_the_pull() {
    const FRAMES: i64 = 100;
    let mut encoder = Encoder::new().expect("an encoder");
    let mut frame = [0u8; PRIMARY_MAX_LEN];
    let block = Block {
        hz: TONE_A,
        point: BodyPoint::Full,
        pause: false,
        reset: true,
        capture_us: 0,
    };
    let len = encoder.encode(&tone(&block), &mut frame).expect("a block");
    let (mut producer, consumer) = queue();
    let mut buffer = Buffer::new(
        consumer,
        Decoder::new().expect("a decoder"),
        PlayoutTarget::default(),
    );
    let last_capture = i64::MAX - 5_000;
    let jumps = [i64::MAX, i64::MIN, i64::MIN + 3, 0, i64::MAX - 1];
    let mut sent = 0;
    let mut sound = 0;
    for call in 0..300i64 {
        let now = OFFSET_US + call * 10_000;
        while sent < FRAMES + 20 && OFFSET_US + sent * 10_000 + TRANSIT_US <= now {
            let capture_us = match sent {
                0..FRAMES => last_capture - (FRAMES - 1 - sent) * 10_000,
                _ => jumps[sent as usize % jumps.len()],
            };
            let body = AudioBody {
                seq: sent as u32,
                capture_us,
                flags: Flags {
                    reset: sent == 0,
                    pause: false,
                    point: BodyPoint::Full,
                },
                primary: &frame[..len],
                redundant: &[],
            };
            let _ = producer.push_body(&body, OFFSET_US + sent * 10_000 + TRANSIT_US);
            sent += 1;
        }
        let mut out = [f32::NAN; 2 * 480];
        assert_eq!(render(&mut buffer, &mut out, now + LEAD_US), 480);
        assert!(out.iter().all(|sample| sample.is_finite()), "call {call}");
        sound += usize::from(out.iter().any(|&sample| sample != 0.0));
    }
    assert!(
        sound > 50,
        "the stream at the clock's end did not play: {sound} calls"
    );
}
