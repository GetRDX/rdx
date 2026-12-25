//! Parser fuzzing (§16.2): each target runs random and mutated inputs through one parser family and panics on a
//! broken property. `cargo test` runs 100 000 per target; the loopback bench's `--fuzz N` runs N in release.

use std::net::{IpAddr, Ipv4Addr};
use std::time::Instant;

use crate::consts::*;
use crate::control::{
    is_dm_control, parse_host_message, parse_host_message_v2, parse_viewer_message,
    parse_viewer_message_v2, AnswerStatus, DmAnswer, DmHostState, DmOffer, DmState, HostState,
    ViewerState,
};
use crate::reason::Reason;
use crate::rng::Rng;
use crate::viewer::reassembly::{JumpTooLarge, Output, Reassembly};
use crate::wire::*;

/// One parser family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// The four DM control messages through `is_dm_control` and both parse orders, every length 0-200.
    DmControl,
    /// ICE candidate lines through `host_candidate_address`.
    Candidate,
    /// The 12-byte UDP header and the §5.4 pre-AEAD checks, both directions.
    Header,
    /// Every packet body parser after decryption, the shard header and the frame prefix.
    Bodies,
    /// INPUT bodies and their items.
    Input,
    /// Reassembly driven by arbitrary valid shard sequences and floods of large frames, with its memory bounds.
    Reassembly,
}

impl Target {
    pub const ALL: [Target; 6] = [
        Target::DmControl,
        Target::Candidate,
        Target::Header,
        Target::Bodies,
        Target::Input,
        Target::Reassembly,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Target::DmControl => "dm_control",
            Target::Candidate => "candidate",
            Target::Header => "udp_header",
            Target::Bodies => "bodies",
            Target::Input => "input",
            Target::Reassembly => "reassembly",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Report {
    pub target: Target,
    pub inputs: u64,
    /// Inputs some parser of the family accepted.
    pub accepted: u64,
    pub seconds: f64,
}

/// Runs `inputs` inputs through `target` from `seed`; panics when a property breaks.
pub fn run(target: Target, inputs: u64, seed: u64) -> Report {
    let mut rng = Rng::new(seed);
    let started = Instant::now();
    let accepted = match target {
        Target::DmControl => dm_control(&mut rng, inputs),
        Target::Candidate => candidate(&mut rng, inputs),
        Target::Header => header(&mut rng, inputs),
        Target::Bodies => bodies(&mut rng, inputs),
        Target::Input => input(&mut rng, inputs),
        Target::Reassembly => reassembly(&mut rng, inputs),
    };
    Report {
        target,
        inputs,
        accepted,
        seconds: started.elapsed().as_secs_f64(),
    }
}

fn mutated(rng: &mut Rng, seeds: &[Vec<u8>]) -> Vec<u8> {
    let mut bytes = seeds[rng.below(seeds.len())].clone();
    rng.mutate(&mut bytes);
    bytes
}

// ---- DM control ------------------------------------------------------------------------------------------------

fn dm_seeds() -> Vec<Vec<u8>> {
    let offer = DmOffer {
        offer_id: 0x0102_0304,
        want_input: true,
        viewer_conn_id: 0x0a0b_0c0d,
        public_key: [7; 32],
        target: IpAddr::V4(Ipv4Addr::new(192, 0, 2, 9)),
        max_datagram: DATAGRAM_LAN,
        codecs: crate::CodecSet::H264_ONLY,
        preference: crate::CodecPreference::Automatic,
    };
    let state = DmState {
        offer_id: 1,
        state: ViewerState::Stopped,
        reason: Reason::UserStopped,
    };
    let host_state = DmHostState {
        offer_id: 1,
        state: HostState::InputLaneOn,
        reason: Reason::None,
        input_last_order: 0,
    };
    vec![
        offer.encode().to_vec(),
        state.encode().to_vec(),
        DmAnswer::refused(1, AnswerStatus::Unsupported)
            .encode()
            .to_vec(),
        host_state.encode().to_vec(),
    ]
}

/// Half of the inputs are random of every length 0-200 (a quarter with a DM prefix and some dm_version), half
/// mutated valid messages.
fn dm_control(rng: &mut Rng, inputs: u64) -> u64 {
    let seeds = dm_seeds();
    let kinds = [
        KIND_DM_OFFER,
        KIND_DM_STATE,
        KIND_DM_ANSWER,
        KIND_DM_HOST_STATE,
    ];
    let mut accepted = 0;
    for round in 0..inputs {
        let bytes = if round % 2 == 0 {
            let length = ((round / 2) % 201) as usize;
            let mut bytes = rng.bytes(length);
            if length >= 7 && rng.below(2) == 0 {
                bytes[..4].copy_from_slice(b"RDXI");
                bytes[4] = 1;
                bytes[5] = kinds[rng.below(kinds.len())];
                bytes[6] = [DM_VERSION, 0, 2, 255][rng.below(4)];
            }
            bytes
        } else {
            mutated(rng, &seeds)
        };
        accepted += u64::from(is_dm_control(&bytes));
        let _ = parse_viewer_message(&bytes);
        let _ = parse_host_message(&bytes);
        let _ = parse_viewer_message_v2(&bytes);
        let _ = parse_host_message_v2(&bytes);
    }
    accepted
}

// ---- candidates ------------------------------------------------------------------------------------------------

fn candidate(rng: &mut Rng, inputs: u64) -> u64 {
    let seeds = [
        "candidate:1 1 udp 2122260223 192.0.2.10 49152 typ host generation 0",
        "a=candidate:1 1 udp 2122260223 2001:db8::5 49152 typ host",
        "candidate:2 1 udp 1686052607 198.51.100.4 49152 typ srflx raddr 192.0.2.10 rport 49152",
        "candidate:1 1 udp 2122260223 4f1c7a1e-0000-4000-8000-000000000000.local 49152 typ host",
    ];
    let alphabet: Vec<char> = "0123456789abcdef:. %typhostcandia=\t\u{a0}\u{3000}é"
        .chars()
        .collect();
    let mut accepted = 0;
    for round in 0..inputs {
        let line: String = if round % 2 == 0 {
            let mut chars: Vec<char> = seeds[rng.below(seeds.len())].chars().collect();
            for _ in 0..1 + rng.below(4) {
                let at = rng.below(chars.len() + 1);
                match rng.below(3) {
                    0 if at < chars.len() => {
                        chars.remove(at);
                    }
                    1 if at < chars.len() => chars[at] = alphabet[rng.below(alphabet.len())],
                    _ => chars.insert(at, alphabet[rng.below(alphabet.len())]),
                }
            }
            chars.into_iter().collect()
        } else {
            let length = rng.below(200);
            String::from_utf8_lossy(&rng.bytes(length)).into_owned()
        };
        if crate::addr::host_candidate_address(&line).is_some() {
            accepted += 1;
            let tokens: Vec<&str> = line.trim().split_ascii_whitespace().collect();
            let typed_host = tokens.windows(2).any(|pair| pair == ["typ", "host"]);
            assert!(line.contains("candidate:") && typed_host, "{line:?}");
        }
    }
    accepted
}

// ---- UDP header ------------------------------------------------------------------------------------------------

fn header(rng: &mut Rng, inputs: u64) -> u64 {
    let types = [
        HELLO,
        CHALLENGE,
        CHALLENGE_ACK,
        PING,
        PONG,
        VIDEO,
        FEEDBACK,
        INPUT,
        HOST_ACK,
        RECOVER,
        CLOSE,
        0x11,
        0x23,
        0x00,
        0xff,
    ];
    let mut accepted = 0;
    for _ in 0..inputs {
        let length = match rng.below(4) {
            0 => rng.below(40),
            1 => [44, 49, 60, 92, 40, 32, 846, 1200, 1400, 1401][rng.below(10)],
            _ => rng.below(1500),
        };
        let mut bytes = rng.bytes(length);
        if length >= HEADER_LEN && rng.below(2) == 0 {
            bytes[0] = [VFLAGS_V1, VFLAGS_V1 | 0x20, 0x80, 0][rng.below(4)];
            bytes[1] = types[rng.below(types.len())];
            bytes[2..6].copy_from_slice(&7u32.to_be_bytes());
        }
        for (direction, size) in [
            (Direction::ViewerToHost, 1400),
            (Direction::HostToViewer, 1200),
        ] {
            if let Some(parsed) = precheck(&bytes, direction, 7, size) {
                accepted += 1;
                assert!(
                    bytes.len() >= OVERHEAD && bytes.len() <= size,
                    "length rule"
                );
                assert_eq!(bytes[0], VFLAGS_V1, "vflags rule");
                assert_eq!(parsed.conn_id, 7, "conn_id rule");
            }
        }
    }
    accepted
}

// ---- bodies ----------------------------------------------------------------------------------------------------

const SHARD: usize = 1152;

fn body_seeds() -> Vec<Vec<u8>> {
    let mut input = Vec::new();
    start_input(&mut input);
    push_input_item(
        &mut input,
        crate::rdxi::InputClass::Reliable,
        1,
        1,
        &crate::rdxi::packet(5, 0),
    );
    finish_input(&mut input, 1);
    let shard = [
        ShardHeader {
            frame_id: 1,
            flags: FLAG_KEY,
            discarded_before: 0,
            index: 0,
            k: 1,
            m: 2,
            frame_bytes: 100,
            send_us: 0,
        }
        .encode()
        .as_slice(),
        &[0u8; SHARD],
    ]
    .concat();
    vec![
        Hello {
            viewer_send_us: 1,
            attempt: 0,
        }
        .encode()
        .to_vec(),
        Challenge {
            token: [1; 16],
            echoed_viewer_send_us: 2,
            host_send_us: 3,
        }
        .encode()
        .to_vec(),
        Pong {
            t1: 1,
            seq: 2,
            t2: 3,
            t3: 4,
            last_sent_frame_id: 5,
        }
        .encode()
        .to_vec(),
        Feedback::default().encode().to_vec(),
        Recover {
            last_good_frame_id: 1,
            lost_frame_id: 2,
            reason: RecoverReason::FrameLost,
        }
        .encode()
        .to_vec(),
        HostAck {
            acked_lane_seq: 1,
            acked_order: 1,
            host_recv_us: 1,
            last_sent_frame_id: 1,
            backpressure: false,
        }
        .encode()
        .to_vec(),
        encode_close(Reason::None).to_vec(),
        Nack {
            frame_id: 3,
            runs: vec![(0, 2), (5, 1)],
        }
        .encode()
        .to_vec(),
        input,
        shard,
        FramePrefix {
            capture_us: 1,
            encoded_us: 2,
            codec: crate::VideoCodec::H264,
            key: false,
            layout_gen: 1,
        }
        .encode()
        .to_vec(),
    ]
}

fn bodies(rng: &mut Rng, inputs: u64) -> u64 {
    let seeds = body_seeds();
    let mut accepted = 0;
    for round in 0..inputs {
        let bytes = if round % 2 == 0 {
            mutated(rng, &seeds)
        } else {
            let length = rng.below(1300);
            rng.bytes(length)
        };
        let parsed = [
            Hello::decode(&bytes).is_some(),
            Challenge::decode(&bytes).is_some(),
            Ping::decode(&bytes).is_some(),
            Pong::decode(&bytes).is_some(),
            Feedback::decode(&bytes).is_some(),
            Recover::decode(&bytes).is_some(),
            HostAck::decode(&bytes).is_some(),
            Nack::decode(&bytes).is_some(),
            decode_close(&bytes).is_some(),
            ShardHeader::decode(&bytes, SHARD, MAX_BLOB).is_some(),
            FramePrefix::decode(&bytes, rng.below(2) == 0).is_some(),
        ];
        accepted += u64::from(parsed.iter().any(|ok| *ok));
    }
    accepted
}

// ---- INPUT -----------------------------------------------------------------------------------------------------

fn input(rng: &mut Rng, inputs: u64) -> u64 {
    let mut accepted = 0;
    for round in 0..inputs {
        let mut body = Vec::new();
        start_input(&mut body);
        let count = 1 + rng.below(17);
        let mut order = rng.below(1000) as u32;
        for _ in 0..count {
            order += 1 + rng.below(3) as u32;
            let message_type = 1 + rng.below(7) as u8;
            let class = crate::rdxi::input_class(&crate::rdxi::packet(message_type, 0))
                .expect("a framed packet");
            push_input_item(
                &mut body,
                class,
                order,
                rng.below(5) as u32,
                &crate::rdxi::packet(message_type, 1),
            );
        }
        finish_input(&mut body, count);
        if round % 4 != 0 {
            rng.mutate(&mut body);
        }
        if let Some(items) = decode_input(&body) {
            accepted += 1;
            assert!((1..=17).contains(&items.len()), "item count");
            assert!(
                items.windows(2).all(|pair| pair[0].order < pair[1].order),
                "ascending orders"
            );
            assert!(body.len() <= INPUT_BODY_MAX, "INPUT at most 818 body bytes");
        }
    }
    accepted
}

// ---- reassembly ------------------------------------------------------------------------------------------------

/// Unseen, lost and discarded ids an authenticated sender can make the receiver hold at once.
const SLOT_BOUND: usize = 1024 + 2 * REASSEMBLY_FRAMES_MAX;

/// A header that passes §5.9 for `id`: mostly small frames, some large ones, any index and flags.
fn shard_header(rng: &mut Rng, id: u32) -> ShardHeader {
    let k = match rng.below(10) {
        0 => 1 + rng.below(MAX_K.min(MAX_BLOB / SHARD)),
        _ => 1 + rng.below(40),
    };
    let m = (MIN_M + rng.below(k.div_ceil(2) + 1))
        .min(MAX_M)
        .min(MAX_SHARDS - k);
    let index = rng.below(k + m);
    let last = 1 + rng.below(SHARD);
    let frame_bytes = ((k - 1) * SHARD + last).min(MAX_BLOB);
    let key = rng.below(4) == 0;
    let mut flags = if key { FLAG_KEY } else { 0 };
    if key && rng.below(2) == 0 {
        flags |= FLAG_RECOVERY;
    }
    if index >= k {
        flags |= FLAG_PARITY;
    }
    ShardHeader {
        frame_id: id,
        flags,
        discarded_before: if key { rng.below(4) as u8 } else { 0 },
        index: index as u16,
        k: k as u16,
        m: m as u16,
        frame_bytes: frame_bytes as u32,
        send_us: rng.next_u64() as u32,
    }
}

/// Shard bytes: a valid prefix at index 0 half of the time, so some frames complete and are delivered.
fn shard_bytes(rng: &mut Rng, header: &ShardHeader) -> Vec<u8> {
    let mut data = rng.bytes(SHARD);
    if header.index == 0 && rng.below(2) == 0 {
        let prefix = FramePrefix {
            capture_us: 1,
            encoded_us: 2,
            codec: crate::VideoCodec::H264,
            key: header.is_key(),
            layout_gen: 0,
        };
        data[..PREFIX_LEN].copy_from_slice(&prefix.encode());
    }
    data
}

/// One in FLOOD_EVERY reassembly inputs is a flood (`flood`).
const FLOOD_EVERY: usize = 4_000;

/// A flood: up to four large frames past the newest id, each filled to one shard short of completing, in its own
/// transmission or, after a timer asked for them, in copies (§7.6). Frames that grow until together they would hold
/// more than the 8 MiB bound (§7.5) are what an authenticated sender can make the receiver hold; the bytes it
/// holds, counted from its shards, are checked after each frame. Err when an id jump fails the attempt.
fn flood(
    rng: &mut Rng,
    reassembly: &mut Reassembly,
    now: i64,
    output: &mut Output,
) -> Result<(), JumpTooLarge> {
    let first = reassembly.highest_seen.saturating_add(1);
    let frames = 1 + rng.below(4) as u32;
    let as_copies = rng.below(2) == 0;
    let largest = MAX_K.min(MAX_BLOB / SHARD);
    let headers: Vec<ShardHeader> = (first..first + frames)
        .map(|id| {
            let k = (largest / 2 + rng.below(largest / 2)) as u16;
            ShardHeader {
                frame_id: id,
                // Key frames, so that a viewer waiting for one asks for them too.
                flags: if as_copies { FLAG_KEY } else { 0 },
                discarded_before: 0,
                index: 0,
                k,
                m: MIN_M as u16,
                frame_bytes: (k as u32 - 1) * SHARD as u32 + 1,
                send_us: rng.next_u64() as u32,
            }
        })
        .collect();
    let data = vec![0u8; SHARD];
    let mut sent_from = 0;
    if as_copies {
        // Each frame's first shard and a shard of the frame after them; then the timer finds them missing and asks.
        for header in &headers {
            reassembly.on_shard(now, *header, &data, output)?;
        }
        let after = shard_header(rng, first + frames);
        reassembly.on_shard(now, after, &shard_bytes(rng, &after), output)?;
        reassembly.set_round_trip(Some(1_000));
        reassembly.on_timer(now + REORDER_GRACE, output);
        sent_from = 1;
    }
    for mut header in headers {
        debug_assert!(ShardHeader::decode(
            &[&header.encode()[..], &data].concat(),
            SHARD,
            MAX_BLOB
        )
        .is_some());
        for index in sent_from..header.k - 1 {
            header.index = index;
            if as_copies {
                reassembly.on_retx_shard(now + REORDER_GRACE, header, &data, output);
            } else {
                reassembly.on_shard(now, header, &data, output)?;
            }
        }
        let held = reassembly.bookkeeping().2;
        assert!(held <= REASSEMBLY_BYTES, "{held} bytes held");
    }
    Ok(())
}

/// Duplicates, reordering, id jumps, frames whose shards disagree, floods of large frames, timers and host reports
/// in between: never a panic, at most 8 frames and 8 MiB held, bounded bookkeeping, strictly increasing delivery,
/// and after a loss or a wait for a key frame the first frame delivered is a key frame (§7.5).
fn reassembly(rng: &mut Rng, inputs: u64) -> u64 {
    let mut reassembly = Reassembly::new(SHARD, crate::VideoCodec::H264);
    let (mut now, mut base, mut last_delivered, mut delivered) = (0i64, 1u32, 0u32, 0u64);
    let mut awaits_key = false;
    for _ in 0..inputs {
        now += rng.below(3_000) as i64;
        let mut output = Output::default();
        let mut failed =
            rng.below(FLOOD_EVERY) == 0 && flood(rng, &mut reassembly, now, &mut output).is_err();
        let id = match rng.below(20) {
            0 => base.saturating_sub(rng.below(12) as u32).max(1),
            1 => base.saturating_add(rng.below(1_500) as u32),
            _ => base.saturating_add(rng.below(3) as u32),
        };
        let header = shard_header(rng, id);
        debug_assert!(ShardHeader::decode(
            &[&header.encode()[..], &[0; SHARD]].concat(),
            SHARD,
            MAX_BLOB
        )
        .is_some());
        let data = shard_bytes(rng, &header);
        // A path with a round trip asks for frames again; one in eight shards comes as a retransmission.
        reassembly.set_round_trip([None, Some(1_000), Some(40_000)][rng.below(3)]);
        if !failed {
            if rng.below(8) == 0 {
                reassembly.on_retx_shard(now, header, &data, &mut output);
            } else {
                failed = reassembly
                    .on_shard(now, header, &data, &mut output)
                    .is_err();
            }
        }
        let mut asked_key = false;
        match rng.below(40) {
            0..=3 if !failed => reassembly.on_timer(now, &mut output),
            4 if !failed => {
                let sent = reassembly.highest_seen.saturating_add(rng.below(3) as u32);
                failed = reassembly.on_host_sent(now, sent).is_err();
            }
            5 => {
                reassembly.wait_for_key();
                asked_key = true;
            }
            _ => {}
        }
        for frame in &output.delivered {
            assert!(
                frame.id > last_delivered,
                "strict order: {} after {last_delivered}",
                frame.id
            );
            last_delivered = frame.id;
            delivered += 1;
        }
        // Losses and deliveries both come in frame id order, so together by id they are in the order they happened.
        let mut events: Vec<(u32, Option<bool>)> = output
            .losses
            .iter()
            .map(|loss| (loss.id, None))
            .chain(
                output
                    .delivered
                    .iter()
                    .map(|frame| (frame.id, Some(frame.key))),
            )
            .collect();
        events.sort_unstable_by_key(|(id, _)| *id);
        for (id, delivered_key) in events {
            match delivered_key {
                None => awaits_key = true,
                Some(key) => {
                    assert!(
                        key || !awaits_key,
                        "frame {id}, the first after a loss, is not a key frame"
                    );
                    awaits_key = false;
                }
            }
        }
        awaits_key |= asked_key;
        if failed {
            // The engine fails the attempt with internal_error; a new attempt starts over.
            reassembly = Reassembly::new(SHARD, crate::VideoCodec::H264);
            (base, last_delivered, awaits_key) = (1, 0, false);
            continue;
        }
        let (frames, bytes) = reassembly.tracked();
        assert!(frames <= REASSEMBLY_FRAMES_MAX, "{frames} frames tracked");
        assert!(bytes <= REASSEMBLY_BYTES, "{bytes} bytes tracked");
        let (slots, retiring, held) = reassembly.bookkeeping();
        assert!(
            held <= REASSEMBLY_BYTES,
            "{held} allocated bytes held (active {bytes})"
        );
        assert!(slots <= SLOT_BOUND, "{slots} slots");
        assert!(retiring <= SLOT_BOUND, "{retiring} retiring");
        if rng.below(3) == 0 {
            base = base
                .max(reassembly.highest_seen)
                .saturating_add(rng.below(2) as u32);
        }
    }
    delivered
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fuzz(target: Target) {
        let seed = Rng::from_env(target.name()).next_u64();
        let report = run(target, 100_000, seed);
        assert_eq!(report.inputs, 100_000);
        assert!(
            report.accepted > 0,
            "{target:?} accepted nothing: the generator misses the parser"
        );
    }

    #[test]
    fn fuzz_dm_control() {
        fuzz(Target::DmControl);
    }

    #[test]
    fn fuzz_candidate_lines() {
        fuzz(Target::Candidate);
    }

    #[test]
    fn fuzz_udp_header() {
        fuzz(Target::Header);
    }

    #[test]
    fn fuzz_bodies() {
        fuzz(Target::Bodies);
    }

    #[test]
    fn fuzz_input() {
        fuzz(Target::Input);
    }

    #[test]
    fn fuzz_reassembly() {
        fuzz(Target::Reassembly);
    }
}
