//! What the lane guarantees against those on its path: a relay holding every lane byte opens nothing, and no input,
//! authentic or not, makes either end panic or hold more than its bounds.

use rdx_datagram::OVERHEAD;

use super::keys::{Ephemeral, Schedule};
use super::packet::{self, HostReceives, PageReceives, Received, Receiver, Sender, GUEST_VFLAGS};
use super::page::{PageAttempt, PageOutput};
use super::stream::{self, Answer, ANSWER_LEN};
use super::testutil::Rng;

const SIZE: u16 = 1148;

/// A page attempt keyed with a host's schedule, and the host's sealing end.
fn keyed_pair() -> (PageAttempt, Sender, [u8; 32], Vec<u8>, Vec<u8>) {
    let (mut page, hello) = PageAttempt::start(0, 1211, 1148).expect("a HELLO");
    let host = Ephemeral::generate().expect("random source");
    let page_public: [u8; 32] = hello[6..].try_into().expect("32 bytes");
    let shared = host.agree(&page_public).expect("not all zero");
    let answer = Answer::Accepted {
        attempt: 0,
        channel: 0x0102_0304,
        size: SIZE,
        public: host.public(),
    };
    let answer_bytes: [u8; ANSWER_LEN] = answer.encode().expect("accepted").try_into().expect("42");
    let binding = [0x5a; 32];
    page.answered(&answer_bytes, 0x0102_0304, SIZE, &host.public(), &binding)
        .expect("keys");
    let schedule = Schedule::derive(&binding, &hello, &answer_bytes, &shared);
    let host_send = Sender::new(schedule.host().send, 0x0102_0304);
    (
        page,
        host_send,
        binding,
        hello.to_vec(),
        answer_bytes.to_vec(),
    )
}

/// §16, the relay's row: a stand-in that holds every lane byte both ways, and even the HELLO, the ANSWER and the
/// stream's binding (which it never sees), opens none of them with any key it can make without a private key:
/// all-zero or public keys as the secret, the transcript itself as a key, or Direct's version byte.
#[test]
fn a_relay_holding_every_lane_byte_opens_nothing() {
    let (mut page, host_send, binding, hello, answer) = keyed_pair();
    let mut lane = Vec::new();
    for seq in 0..4u32 {
        let ping = packet::GuestPing {
            t1: 1_000 + i64::from(seq),
            seq,
            last_sent_frame_id: 0,
            srtt_us: 0,
        };
        let sealed = host_send
            .seal(packet::PING, &ping.encode(), usize::from(SIZE) - OVERHEAD)
            .expect("a number");
        let mut output = PageOutput::default();
        page.datagram(&mut sealed.clone(), 5_000, &mut output);
        lane.push(sealed);
        lane.extend(output.datagrams);
    }
    assert_eq!(lane.len(), 8, "four PINGs and their PONGs");
    let hello: [u8; 38] = hello.try_into().expect("38");
    let answer: [u8; 42] = answer.try_into().expect("42");
    let page_public: [u8; 32] = hello[6..].try_into().expect("32");
    let host_public: [u8; 32] = answer[10..].try_into().expect("32");
    let opens_any = |make: &dyn Fn() -> packet::PacketKey| {
        lane.iter().any(|bytes| {
            let mut page_side = Receiver::new(make(), 0x0102_0304, SIZE, PageReceives);
            let mut host_side = Receiver::new(make(), 0x0102_0304, SIZE, HostReceives::default());
            matches!(page_side.open(&mut bytes.clone()), Received::Opened(..))
                || matches!(host_side.open(&mut bytes.clone()), Received::Opened(..))
        })
    };
    for secret in [[0u8; 32], page_public, host_public, binding] {
        let schedule = Schedule::derive(&binding, &hello, &answer, &secret);
        assert!(
            !opens_any(&|| schedule.page().receive),
            "a schedule without the secret"
        );
        assert!(!opens_any(&|| schedule.page().send));
    }
    use sha2::{Digest, Sha256};
    let transcript: [u8; 32] = Sha256::digest([&hello[..], &answer, &binding].concat()).into();
    assert!(!opens_any(&|| packet::PacketKey::new(
        GUEST_VFLAGS,
        &transcript,
        &[0; 12]
    )));
    assert!(!opens_any(&|| packet::PacketKey::new(
        0x80,
        &transcript,
        &[0; 12]
    )));
}

/// A seeded fuzz of everything a page can be sent on its carrier: random bytes, genuine packets with bits flipped,
/// and genuine packets with random bodies, which pass AEAD and test the body parsers and the reassembly. Nothing
/// panics, nothing opens that was not sealed, and a body that breaks §5 ends the attempt with SILENT `damaged`.
#[test]
fn the_page_survives_any_datagram() {
    let mut rng = Rng::new(0xfeed_5eed);
    for round in 0..40 {
        let (mut page, host_send, ..) = keyed_pair();
        let mut output = PageOutput::default();
        page.switched(0, 1, &mut output);
        let mut now = 0;
        for _ in 0..200 {
            now += rng.below(20_000) as u64;
            let mut bytes = match rng.below(4) {
                0 => {
                    let length = rng.below(1300);
                    rng.bytes(length)
                }
                1 => {
                    let mut sealed = host_send
                        .seal(packet::PING, &rng.bytes(16), usize::from(SIZE) - OVERHEAD)
                        .expect("a number");
                    let at = rng.below(sealed.len());
                    sealed[at] ^= 1 << rng.below(8);
                    sealed
                }
                _ => {
                    let packet_type = [
                        packet::PING,
                        packet::VIDEO,
                        packet::VIDEO_RETX,
                        packet::AUDIO,
                        packet::INPUT_ACK,
                    ][rng.below(5)];
                    let body_len = match packet_type {
                        packet::AUDIO => 18 + rng.below(usize::from(SIZE) - OVERHEAD - 18),
                        packet::INPUT_ACK => 12,
                        _ => usize::from(SIZE) - OVERHEAD,
                    };
                    let mut body = rng.bytes(body_len);
                    if matches!(packet_type, packet::VIDEO | packet::VIDEO_RETX)
                        && rng.below(2) == 0
                    {
                        // Often a well-formed shard header, so the reassembly sees bodies, not just refusals.
                        let k = 1 + rng.below(4) as u16;
                        let header = rdx_datagram::ShardHeader {
                            frame_id: 1 + rng.below(12) as u32,
                            flags: 0,
                            discarded_before: 0,
                            index: rng.below(usize::from(k)) as u16,
                            k,
                            m: 2,
                            frame_bytes: u32::from(k) * 1100,
                            send_us: 0,
                        };
                        body[..20].copy_from_slice(&header.encode());
                    }
                    host_send
                        .seal(packet_type, &body, body_len)
                        .expect("a number")
                }
            };
            let mut step = PageOutput::default();
            page.datagram(&mut bytes, now, &mut step);
            page.timer(now, &mut step);
            if let Some(reason) = step.silent {
                assert!(
                    matches!(reason, super::Silence::Damaged | super::Silence::Forged),
                    "{round}"
                );
                break;
            }
        }
    }
}

/// The host end under the same fuzz: random lane messages and the page's genuine packets with bits flipped are all
/// dropped, never answered.
#[test]
fn the_host_drops_anything_it_did_not_get_from_the_page() {
    let mut rng = Rng::new(0x5eed_f00d);
    let (page_send, receive_key) = page_to_host();
    let mut receiver = Receiver::new(receive_key, 0x0a0b_0c0d, SIZE, HostReceives::default());
    for _ in 0..2000 {
        let mut bytes = if rng.below(2) == 0 {
            let length = rng.below(1300);
            rng.bytes(length)
        } else {
            let pong = packet::GuestPong {
                t1: 1,
                seq: 2,
                t2: 3,
                t3: 4,
                caps: 0,
            };
            let mut sealed = page_send
                .seal(packet::PONG, &pong.encode(), usize::from(SIZE) - OVERHEAD)
                .expect("a number");
            let at = rng.below(sealed.len());
            sealed[at] ^= 1 << rng.below(8);
            sealed
        };
        assert!(!matches!(receiver.open(&mut bytes), Received::Opened(..)));
    }
}

fn page_to_host() -> (Sender, packet::PacketKey) {
    let schedule = Schedule::derive(&[1; 32], &[2; 38], &[3; 42], &[4; 32]);
    (
        Sender::new(schedule.page().send, 0x0a0b_0c0d),
        schedule.host().receive,
    )
}

/// Every stream message of §3 decodes only from exactly its layout, and what decodes encodes back to the same bytes.
#[test]
fn stream_messages_decode_only_their_exact_layout() {
    let mut rng = Rng::new(0x57_4ea4);
    for _ in 0..20_000 {
        let tag = 21 + rng.below(5) as u8;
        let length = rng.below(45);
        let mut bytes = rng.bytes(length);
        if bytes.is_empty() {
            continue;
        }
        bytes[0] = tag;
        if rng.below(2) == 0 && bytes.len() > 1 {
            bytes[1] = 1;
        }
        let page = stream::decode_from_page(&bytes);
        let host = stream::decode_from_host(&bytes);
        match tag {
            21 | 24 => assert!(host.is_none()),
            _ => assert!(page.is_none()),
        }
        if let Some(Ok(message)) = page {
            assert_eq!(message.encode().expect("encodes"), bytes);
        }
        if let Some(Ok(message)) = host {
            assert_eq!(message.encode().expect("encodes"), bytes);
        }
    }
}
