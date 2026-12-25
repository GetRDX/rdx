//! The queue between the receive thread and the output callback (§6.1), through its public
//! ends: a bound of 32 frames in order, every frame passed once and whole between two
//! threads, and the receive thread's choice of which frames of a body to put in.

use rdx_direct_audio::body::{AudioBody, AudioCodec, BodyPoint, Flags, PRIMARY_MAX_LEN};
use rdx_direct_audio::queue::{queue, Full, QueuedFrame, QUEUE_FRAMES};
use std::thread;

const PLAIN: Flags = Flags {
    reset: false,
    pause: false,
    point: BodyPoint::Full,
};

/// A frame whose every byte says its seq, so a frame read while it was being written, or
/// read twice, shows.
fn frame(seq: u32) -> QueuedFrame {
    let len = 1 + (seq as usize * 7) % PRIMARY_MAX_LEN;
    let mut bytes = [0u8; PRIMARY_MAX_LEN];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = (seq as usize).wrapping_mul(31).wrapping_add(index) as u8;
    }
    QueuedFrame {
        seq,
        capture_us: i64::from(seq) * 10_000,
        arrival_us: i64::from(seq) * 10_000 + 7,
        flags: PLAIN,
        codec: AudioCodec::Opus10ms,
        redundant: seq % 2 == 1,
        len: len as u16,
        bytes,
    }
}

fn assert_whole(got: &QueuedFrame, seq: u32) {
    let expected = frame(seq);
    assert_eq!(got.seq, seq);
    assert_eq!(got.capture_us, expected.capture_us, "seq {seq}");
    assert_eq!(got.arrival_us, expected.arrival_us, "seq {seq}");
    assert_eq!(got.redundant, expected.redundant, "seq {seq}");
    assert_eq!(got.frame(), expected.frame(), "seq {seq}");
    assert_eq!(got.bytes, expected.bytes, "seq {seq}");
}

#[test]
fn the_queue_holds_thirty_two_frames_in_order() {
    let (mut producer, mut consumer) = queue();
    assert!(consumer.pop().is_none());
    for seq in 0..QUEUE_FRAMES as u32 {
        producer.push(&frame(seq)).expect("room");
    }
    assert_eq!(producer.push(&frame(99)), Err(Full));
    assert_whole(&consumer.pop().expect("the first"), 0);
    producer.push(&frame(32)).expect("room again after a pop");
    assert_eq!(producer.push(&frame(99)), Err(Full));
    for seq in 1..=QUEUE_FRAMES as u32 {
        assert_whole(&consumer.pop().expect("in order"), seq);
    }
    assert!(consumer.pop().is_none());
}

/// The receive thread and the output callback on two threads: every frame comes out once,
/// in order and whole, through many laps of the 32 slots. The producer retries a full queue
/// and the consumer an empty one, so the run depends on no clock.
#[test]
fn two_threads_pass_every_frame_once_and_whole() {
    const FRAMES: u32 = 200_000;
    let (mut producer, mut consumer) = queue();
    let writer = thread::spawn(move || {
        for seq in 0..FRAMES {
            let frame = frame(seq);
            while producer.push(&frame).is_err() {
                thread::yield_now();
            }
        }
    });
    let mut next = 0;
    while next < FRAMES {
        match consumer.pop() {
            Some(got) => {
                assert_whole(&got, next);
                next += 1;
            }
            None => thread::yield_now(),
        }
    }
    writer.join().expect("the writer");
    assert!(consumer.pop().is_none());
}

struct Packet {
    seq: u32,
    flags: Flags,
    primary: Vec<u8>,
    redundant: Vec<u8>,
}

/// A body for `packet`, captured at its seq's 10 ms.
fn body(packet: &Packet) -> AudioBody<'_> {
    AudioBody {
        seq: packet.seq,
        capture_us: i64::from(packet.seq) * 10_000,
        flags: packet.flags,
        primary: &packet.primary,
        redundant: &packet.redundant,
    }
}

fn packet(seq: u32, reset: bool, redundant: bool) -> Packet {
    Packet {
        seq,
        flags: Flags { reset, ..PLAIN },
        primary: vec![seq as u8; 160],
        redundant: if redundant {
            vec![seq.wrapping_sub(1) as u8; 160]
        } else {
            Vec::new()
        },
    }
}

/// What the receive thread puts in for a run of packets: the primary unless its seq is
/// held, and before it the redundant frame when seq − 1 is not held, stamped 10 ms earlier.
/// A RESET body starts the reckoning over, so a new attempt's seq 0 is put in; so does a body
/// whose seq is not after the newest but whose capture is, when the RESET packet was lost.
#[test]
fn a_body_puts_in_only_the_frames_not_yet_held() {
    // (packet, the frames put in as (seq, redundant))
    let cases: [(Packet, &[(u32, bool)]); 10] = [
        (packet(0, true, false), &[(0, false)]),
        (packet(1, false, true), &[(1, false)]),
        // 2 is lost: 3 brings it.
        (packet(3, false, true), &[(2, true), (3, false)]),
        // 2 arrives late: held already.
        (packet(2, false, true), &[]),
        // 4 and 5 are lost, 6 brings only 5.
        (packet(6, false, true), &[(5, true), (6, false)]),
        // 4 arrives late: not held, put in (the buffer decides it is late).
        (packet(4, false, true), &[(4, false)]),
        // the same packet again holds nothing new.
        (packet(6, false, true), &[]),
        // a new attempt starts at seq 0 with RESET.
        (packet(0, true, false), &[(0, false)]),
        (packet(1, false, true), &[(1, false)]),
        // a third attempt whose RESET packet was lost: its seq 1 brings seq 0.
        (packet(1, false, true), &[(0, true), (1, false)]),
    ];
    let (mut producer, mut consumer) = queue();
    for (index, (packet, expected)) in cases.iter().enumerate() {
        // Capture follows seq within an attempt; each attempt starts a second after the last.
        let attempt_start = match index {
            0..7 => 1_000_000,
            7..9 => 2_000_000,
            _ => 3_000_000,
        };
        let capture_us = attempt_start + i64::from(packet.seq) * 10_000;
        let body = AudioBody {
            seq: packet.seq,
            capture_us,
            flags: packet.flags,
            primary: &packet.primary,
            redundant: &packet.redundant,
        };
        let arrival_us = 5_000_000 + capture_us;
        assert_eq!(
            producer.push_body(&body, arrival_us),
            Ok(expected.len()),
            "case {index}"
        );
        for &(seq, redundant) in expected.iter() {
            let got = consumer.pop().expect("a frame put in");
            assert_eq!((got.seq, got.redundant), (seq, redundant), "case {index}");
            assert_eq!(got.arrival_us, arrival_us, "case {index}");
            let (capture, bytes) = if redundant {
                (capture_us - 10_000, &packet.redundant)
            } else {
                (capture_us, &packet.primary)
            };
            assert_eq!(got.capture_us, capture, "case {index}");
            assert_eq!(got.frame(), &bytes[..], "case {index}");
            assert_eq!(got.flags.point, packet.flags.point, "case {index}");
        }
        assert!(
            consumer.pop().is_none(),
            "case {index}: more frames than expected"
        );
    }
}

/// A frame the full queue refused is not counted as held: the next packet's redundant copy
/// puts it in.
#[test]
fn a_frame_refused_by_a_full_queue_is_put_in_from_the_next_packet() {
    let (mut producer, mut consumer) = queue();
    for seq in 0..QUEUE_FRAMES as u32 {
        producer.push(&frame(1000 + seq)).expect("room");
    }
    let first = packet(7, true, false);
    assert_eq!(producer.push_body(&body(&first), 0), Err(Full));
    while consumer.pop().is_some() {}
    let next = packet(8, false, true);
    assert_eq!(producer.push_body(&body(&next), 0), Ok(2));
    assert_eq!(
        consumer.pop().map(|got| (got.seq, got.redundant)),
        Some((7, true))
    );
    assert_eq!(
        consumer.pop().map(|got| (got.seq, got.redundant)),
        Some((8, false))
    );
}
