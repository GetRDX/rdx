//! The still signal on the session: which sessions carry it and from which end, its lane's
//! place, its one slot and the wake a write gives, the bound a host holds a viewer to, and a
//! viewer that takes a still's chunks more slowly than they arrive.

use super::*;
use crate::still::{StillId, StillMessage, StillTarget, CHUNK_BYTES, MAX_IMAGE_BYTES};
use crate::FEATURE_STILLS;
use std::sync::atomic::{AtomicU32, Ordering};

fn still_id() -> StillId {
    StillId::try_from("5".repeat(32)).unwrap()
}

/// A viewer's request for every display.
fn still_request() -> StillMessage {
    StillMessage::Request {
        id: still_id(),
        target: StillTarget::Displays {},
    }
}

/// A host's chunk of `len` bytes, of the last image a still may have and ending at its cap.
fn still_chunk(len: usize) -> StillMessage {
    StillMessage::Chunk {
        id: still_id(),
        image: 15,
        offset: MAX_IMAGE_BYTES - len,
        bytes: vec![0xa5; len],
    }
}

fn is_still(received: &Signal, sender: Role) -> bool {
    matches!(received, Signal::Still { message } if message.sender() == sender)
}

/// A still signal rides only a `direct` session that settled `stills`, and only from the end
/// whose message it is: the viewer's request and the host's chunk. Anything else is refused
/// where it would be sent, sending nothing, and ends the session where it arrives.
#[tokio::test(start_paused = true)]
async fn still_signals_ride_only_a_direct_session_that_settled_stills_from_their_own_end() {
    let others = [FEATURE_CLIPBOARD, FEATURE_DISPLAYS, FEATURE_APP_WINDOW];
    for transport in [Transport::Direct, Transport::Webrtc] {
        for (settled, names) in [
            ("none", &[][..]),
            ("others", &others[..]),
            ("stills", &[FEATURE_STILLS][..]),
        ] {
            for (message, owner) in [
                (still_request(), Role::Viewer),
                (still_chunk(1), Role::Host),
            ] {
                for sender in [Role::Host, Role::Viewer] {
                    let accepted =
                        transport == Transport::Direct && settled == "stills" && sender == owner;
                    let case = format!("{transport:?} {settled} {owner:?}'s from {sender:?}");
                    let (mut sending, mut peer) = end_of(transport, sender, names);
                    let sent = sending.enqueue_still(message.clone());
                    if accepted {
                        let sent = sent.unwrap().unwrap();
                        let received = read_envelope(&mut peer).await;
                        assert!(is_still(&received.signal, owner), "{case} sent");
                        sent.complete().await.unwrap();
                    } else {
                        assert_eq!(sent.map(drop), Err(Error::InvalidProtocol), "{case} sent");
                        sending.send(Signal::Disconnect).await.unwrap();
                        let first = read_envelope(&mut peer).await;
                        assert_eq!((first.sequence, kind_of(&first.signal)), (1, "disconnect"));
                    }
                    let own_lane = Signal::Still {
                        message: message.clone(),
                    };
                    assert_eq!(
                        sending.enqueue(own_lane).map(drop),
                        Err(Error::InvalidProtocol),
                        "{case}: a still has a lane of its own"
                    );
                    sending.close().await.unwrap();

                    let (mut receiving, mut peer) = end_of(transport, other(sender), names);
                    let still = Signal::Still {
                        message: message.clone(),
                    };
                    write_packet(&mut peer, &frame(1, still)).await.unwrap();
                    let received = receiving.receive(Duration::from_secs(1)).await;
                    if accepted {
                        let received = received.unwrap().unwrap();
                        assert!(is_still(&received, owner), "{case} received");
                        receiving.close().await.unwrap();
                    } else {
                        assert!(
                            matches!(received, Err(Error::InvalidProtocol)),
                            "{case} received"
                        );
                    }
                }
            }
        }
    }
}

/// A still waits behind every other lane: the disconnect, `direct`, `control` and the
/// clipboard all go first.
#[tokio::test]
async fn the_writer_takes_a_still_after_every_other_lane() {
    let names = ["input", FEATURE_VIEWPORT, FEATURE_CLIPBOARD, FEATURE_STILLS];
    let (mut viewer, mut peer) = end_of(Transport::Direct, Role::Viewer, &names);
    let still = viewer.enqueue_still(still_request());
    let clipboard = viewer.enqueue_clipboard(clipboard_chunk(vec![1]));
    let control = viewer.enqueue_control(&rdxi(VIEWPORT, 10));
    let direct = viewer.enqueue_direct(&rdxi(DM_OFFER, 72));
    let disconnect = viewer.enqueue(Signal::Disconnect).unwrap();
    let mut written = Vec::new();
    for sequence in 1..=5 {
        let frame = read_envelope(&mut peer).await;
        assert_eq!(frame.sequence, sequence);
        written.push(kind_of(&frame.signal));
    }
    assert_eq!(
        written,
        ["disconnect", "direct", "control", "clipboard", "still"]
    );
    disconnect.complete().await.unwrap();
    for receipt in [direct, control, clipboard, still] {
        receipt.unwrap().unwrap().complete().await.unwrap();
    }
    viewer.close().await.unwrap();
}

/// The lane holds one signal until its write was seen through, and each write of it wakes
/// whoever asked to be woken, once the receipt can be seen through: a host's loop sends a
/// still's chunks one after another on that wake, with no timer.
#[tokio::test(start_paused = true)]
async fn the_still_lane_holds_one_signal_and_wakes_its_sender_once_it_is_written() {
    let (mut host, mut peer) = end_of(Transport::Direct, Role::Host, &[FEATURE_STILLS]);
    let woken = Arc::new(tokio::sync::Notify::new());
    let wakes = Arc::new(AtomicU32::new(0));
    let (wake, count) = (woken.clone(), wakes.clone());
    host.wake_on_still_written(Arc::new(move || {
        count.fetch_add(1, Ordering::AcqRel);
        wake.notify_one();
    }));
    for chunk in 0..3 {
        let mut receipt = host
            .enqueue_still(still_chunk(CHUNK_BYTES))
            .unwrap()
            .unwrap();
        assert!(
            host.enqueue_still(still_chunk(CHUNK_BYTES))
                .unwrap()
                .is_none(),
            "one slot"
        );
        let waited = timeout(Duration::from_secs(5), woken.notified()).await;
        assert!(waited.is_ok(), "chunk {chunk}: no wake");
        assert_eq!(receipt.try_complete(), Ok(Some(())), "chunk {chunk}");
        assert!(matches!(
            read_envelope(&mut peer).await.signal,
            Signal::Still { .. }
        ));
    }
    assert_eq!(wakes.load(Ordering::Acquire), 3, "one wake a write");
    // The other lanes wake nobody.
    let answer = host.enqueue_direct(&rdxi(DM_ANSWER, 56)).unwrap().unwrap();
    answer.complete().await.unwrap();
    assert_eq!(wakes.load(Ordering::Acquire), 3);
    host.close().await.unwrap();
}

/// A host takes 32 still signals from its viewer in one second, and one more ends the
/// session. A viewer counts none: it is the host that must not be kept busy.
#[tokio::test(start_paused = true)]
async fn a_host_ends_a_session_that_floods_it_with_still_signals() {
    let request = || Signal::Still {
        message: still_request(),
    };
    let (mut host, mut peer) = end_of(Transport::Direct, Role::Host, &[FEATURE_STILLS]);
    let mut sent = 0;
    assert_eq!(
        taken(&mut host, &mut peer, &mut sent, 32, request).await,
        Ok(())
    );
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(
        taken(&mut host, &mut peer, &mut sent, 32, request).await,
        Ok(())
    );
    assert_eq!(
        taken(&mut host, &mut peer, &mut sent, 1, request).await,
        Err(Error::LimitExceeded)
    );

    let chunk = || Signal::Still {
        message: still_chunk(1),
    };
    let (mut viewer, mut peer) = end_of(Transport::Direct, Role::Viewer, &[FEATURE_STILLS]);
    let mut sent = 0;
    assert_eq!(
        taken(&mut viewer, &mut peer, &mut sent, 40, chunk).await,
        Ok(())
    );
}

/// A still's chunks can arrive faster than the viewer takes them, and more than its
/// signals' memory holds. The session then stops reading until the viewer takes some, and
/// goes on: it neither ends the session nor counts the wait against the next frame's time.
#[tokio::test(start_paused = true)]
async fn still_chunks_beyond_what_a_viewer_holds_wait_for_it_to_take_them() {
    let (mut viewer, peer) = end_of(Transport::Direct, Role::Viewer, &[FEATURE_STILLS]);
    let chunk = encode_packet(&frame(
        1,
        Signal::Still {
            message: still_chunk(CHUNK_BYTES),
        },
    ))
    .unwrap();
    // Twice what the session holds of signals that are not yet taken.
    let count = 2 * INBOUND_BYTES / chunk.len() + 1;
    let writer = tokio::spawn(async move {
        let mut peer = peer;
        for sequence in 1..=count as u64 {
            let signal = Signal::Still {
                message: still_chunk(CHUNK_BYTES),
            };
            write_packet(&mut peer, &frame(sequence, signal))
                .await
                .unwrap();
        }
        peer
    });
    // Nothing is taken for longer than a frame may take: the clock moves only once every task
    // waits, the session's reader included.
    tokio::time::sleep(FRAME_DEADLINE + Duration::from_secs(1)).await;
    assert_eq!(*viewer.failure.borrow(), None, "the session stays open");
    for taken in 0..count {
        let received = viewer.receive(Duration::from_secs(1)).await;
        assert!(
            matches!(received, Ok(Some(Signal::Still { .. }))),
            "chunk {taken} of {count}"
        );
    }
    let _peer = writer.await.unwrap();
    viewer.close().await.unwrap();
}

/// Still frames a viewer has not taken never crowd out its other signals: with the stills'
/// room full and nothing taken, the other signals still find the whole of theirs, by bytes (the
/// longest chunks, then the longest `control` messages, as many as each room holds) and by
/// count (the shortest of each, as many as each has places for).
#[tokio::test(start_paused = true)]
async fn still_frames_a_viewer_holds_leave_room_for_its_other_signals() {
    for (chunk, control) in [(CHUNK_BYTES, MAX_CONTROL_MESSAGE), (1, MIN_CONTROL_MESSAGE)] {
        let still = move || Signal::Still {
            message: still_chunk(chunk),
        };
        let shape = move || Signal::Control {
            message: rdxi(0x82, control),
        };
        let fill = |signal: Signal, bytes: usize, places: usize| {
            let size = encode_packet(&frame(1, signal)).unwrap().len();
            (bytes / size).min(places)
        };
        let stills = fill(still(), STILL_INBOUND_BYTES, STILL_INBOUND_CAPACITY);
        let others = fill(shape(), INBOUND_BYTES, INBOUND_CAPACITY);
        let features = [FEATURE_STILLS, FEATURE_CURSOR];
        let (mut viewer, peer) = end_of(Transport::Direct, Role::Viewer, &features);
        let writer = tokio::spawn(async move {
            let mut peer = peer;
            let signals = (0..stills)
                .map(|_| still())
                .chain((0..others).map(|_| shape()));
            for (sequence, signal) in (1..).zip(signals) {
                write_packet(&mut peer, &frame(sequence, signal))
                    .await
                    .unwrap();
            }
            peer
        });
        let case = format!("{stills} stills of {chunk}, {others} others of {control}");
        // Read whole without the viewer taking any, or the session ended, or it waits.
        let written = tokio::time::timeout(FRAME_DEADLINE, writer).await;
        let _peer = written.expect(&case).expect(&case);
        tokio::time::sleep(FRAME_DEADLINE + Duration::from_secs(1)).await;
        assert_eq!(
            *viewer.failure.borrow(),
            None,
            "{case}: the session stays open"
        );
        for taken in 0..stills + others {
            let received = viewer.receive(Duration::from_secs(1)).await;
            let is_in_order = match received {
                Ok(Some(Signal::Still { .. })) => taken < stills,
                Ok(Some(Signal::Control { .. })) => taken >= stills,
                _ => false,
            };
            assert!(is_in_order, "{case}: signal {taken}: {:?}", received.err());
        }
        viewer.close().await.unwrap();
    }
}

/// More of a still's shortest chunks than the session has places for, then a `control`
/// message: the reader waits on the stills and the message after them is taken in its turn,
/// rather than finding every place of the session taken by stills.
#[tokio::test(start_paused = true)]
async fn a_message_behind_more_still_chunks_than_the_stills_have_places_for_is_taken() {
    let features = [FEATURE_STILLS, FEATURE_CURSOR];
    let (mut viewer, peer) = end_of(Transport::Direct, Role::Viewer, &features);
    let stills = INBOUND_CAPACITY + STILL_INBOUND_CAPACITY;
    let writer = tokio::spawn(async move {
        let mut peer = peer;
        for sequence in 1..=stills as u64 {
            let still = Signal::Still {
                message: still_chunk(1),
            };
            write_packet(&mut peer, &frame(sequence, still))
                .await
                .unwrap();
        }
        let shape = Signal::Control {
            message: rdxi(0x82, MAX_CONTROL_MESSAGE),
        };
        let last = frame(stills as u64 + 1, shape);
        write_packet(&mut peer, &last).await.unwrap();
        peer
    });
    tokio::time::sleep(FRAME_DEADLINE + Duration::from_secs(1)).await;
    assert_eq!(*viewer.failure.borrow(), None, "the session stays open");
    for taken in 0..stills {
        let received = viewer.receive(Duration::from_secs(1)).await;
        let is_still = matches!(received, Ok(Some(Signal::Still { .. })));
        assert!(is_still, "chunk {taken}: {:?}", received.err());
    }
    let received = viewer.receive(Duration::from_secs(1)).await;
    let is_shape = matches!(received, Ok(Some(Signal::Control { .. })));
    assert!(is_shape, "the message: {:?}", received.err());
    let _peer = writer.await.unwrap();
    viewer.close().await.unwrap();
}

/// The longest chunk, at the longest offset and sequence, fits the frame a still may take;
/// a frame padded past that bound ends the session, as a clipboard frame's does.
#[tokio::test]
async fn a_still_frame_is_held_to_its_bound_both_ways() {
    let longest = Envelope {
        version: VERSION,
        session: [255; 32],
        sequence: u64::MAX,
        signal: Signal::Still {
            message: still_chunk(CHUNK_BYTES),
        },
    };
    let bytes = encode_packet(&longest).unwrap();
    assert!(
        bytes.len() <= crate::still::MAX_ENCODED_FRAME,
        "{}",
        bytes.len()
    );

    let (mut viewer, mut peer) = end_of(Transport::Direct, Role::Viewer, &[FEATURE_STILLS]);
    let still = Signal::Still {
        message: still_chunk(1),
    };
    let mut payload = serde_json::to_vec(&frame(1, still)).unwrap();
    payload.resize(crate::still::MAX_ENCODED_FRAME + 1, b' ');
    peer.write_all(&(payload.len() as u32).to_be_bytes())
        .await
        .unwrap();
    peer.write_all(&payload).await.unwrap();
    assert!(matches!(
        viewer.receive(Duration::from_secs(1)).await,
        Err(Error::LimitExceeded)
    ));
}
