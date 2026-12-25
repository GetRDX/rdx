use super::*;

/// A PNG as the rules read one: the signature, IHDR of `width` by `height`, an IDAT of
/// `padding` bytes and IEND.
fn png(width: u32, height: u32, padding: usize) -> Vec<u8> {
    let mut bytes = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
    let mut chunk = |name: &[u8; 4], body: &[u8]| {
        bytes.extend_from_slice(&(body.len() as u32).to_be_bytes());
        bytes.extend_from_slice(name);
        bytes.extend_from_slice(body);
        bytes.extend_from_slice(&0u32.to_be_bytes());
    };
    let mut header = Vec::new();
    header.extend_from_slice(&width.to_be_bytes());
    header.extend_from_slice(&height.to_be_bytes());
    header.extend_from_slice(&[8, 6, 0, 0, 0]);
    chunk(b"IHDR", &header);
    chunk(b"IDAT", &vec![0x5a; padding]);
    chunk(b"IEND", &[]);
    bytes
}

fn id() -> StillId {
    StillId::try_from("ab".repeat(16)).unwrap()
}

fn image(display: Option<u8>, bytes: usize) -> StillImage {
    StillImage {
        display,
        width: 4,
        height: 3,
        bytes,
    }
}

fn taken(display: Option<u8>, png: Vec<u8>) -> TakenImage {
    TakenImage { display, png }
}

/// Everything the host has for the lane, in order.
fn drain(host: &mut StillHost) -> Vec<StillMessage> {
    std::iter::from_fn(|| host.next_message()).collect()
}

/// Gives the viewer every message, and what the last one ended with.
fn deliver(viewer: &mut StillViewer, messages: Vec<StillMessage>) -> Option<Received> {
    let mut ended = None;
    for message in messages {
        assert!(ended.is_none(), "nothing follows a still's end");
        ended = viewer.receive(message).unwrap();
    }
    ended
}

/// A viewer that asked for `target` and the host that took the request.
fn asked(target: StillTarget) -> (StillViewer, StillHost, Take) {
    let mut viewer = StillViewer::new();
    let mut host = StillHost::new();
    let request = viewer.request(target).unwrap();
    let take = host.receive(request).unwrap().expect("a still to take");
    assert_eq!(take.target, target);
    (viewer, host, take)
}

#[test]
fn each_target_is_answered_with_its_images_whole_in_order_and_as_the_host_sent_them() {
    let large = png(3456, 2234, 3 * CHUNK_BYTES + 17);
    let small = png(1, 1, 0);
    let cases = [
        (StillTarget::Window {}, vec![(None, large.clone())]),
        (
            StillTarget::Display { display: 7 },
            vec![(Some(7), small.clone())],
        ),
        (
            StillTarget::Displays {},
            vec![(Some(1), large.clone()), (Some(2), small.clone())],
        ),
    ];
    for (target, images) in cases {
        let (mut viewer, mut host, take) = asked(target);
        let images_taken = images
            .iter()
            .map(|(display, bytes)| taken(*display, bytes.clone()))
            .collect();
        host.taken(&take.id, Ok(images_taken));
        let messages = drain(&mut host);
        let chunks: Vec<usize> = messages
            .iter()
            .filter_map(|message| match message {
                StillMessage::Chunk { bytes, .. } => Some(bytes.len()),
                _ => None,
            })
            .collect();
        let expected: usize = images
            .iter()
            .map(|(_, bytes)| bytes.len().div_ceil(CHUNK_BYTES))
            .sum();
        assert_eq!(chunks.len(), expected, "{target:?}");
        assert!(chunks.iter().all(|&len| (1..=CHUNK_BYTES).contains(&len)));
        let Some(Received::Stills(stills)) = deliver(&mut viewer, messages) else {
            panic!("{target:?}: no stills");
        };
        let got: Vec<(Option<u8>, Vec<u8>)> = stills
            .iter()
            .map(|still| (still.display, still.png.clone()))
            .collect();
        assert_eq!(got, images, "{target:?}");
        assert_eq!((stills[0].width, stills[0].height), {
            let first = &images[0].1;
            png_size(first, MAX_IMAGE_BYTES).unwrap()
        });
        assert!(!viewer.is_open() && host.open().is_none());
        assert!(
            viewer.request(target).is_ok(),
            "the next still may be asked"
        );
    }
}

#[test]
fn a_message_is_held_to_its_bounds_whatever_still_it_names() {
    let begin = |images: Vec<StillImage>| StillMessage::Begin { id: id(), images };
    let chunk = |image: u8, offset: usize, len: usize| StillMessage::Chunk {
        id: id(),
        image,
        offset,
        bytes: vec![1; len],
    };
    let request = |target| StillMessage::Request { id: id(), target };
    let sized = |width, height| StillImage {
        display: None,
        width,
        height,
        bytes: 1,
    };
    let within = [
        begin(vec![image(None, 1)]),
        begin(vec![
            image(Some(1), MAX_TOTAL_BYTES / MAX_IMAGES);
            MAX_IMAGES
        ]),
        begin(vec![
            image(None, MAX_IMAGE_BYTES),
            image(None, MAX_IMAGE_BYTES),
        ]),
        begin(vec![sized(MAX_SIDE, MAX_SIDE)]),
        chunk(0, 0, 1),
        chunk(
            (MAX_IMAGES - 1) as u8,
            MAX_IMAGE_BYTES - CHUNK_BYTES,
            CHUNK_BYTES,
        ),
        request(StillTarget::Display { display: 255 }),
        request(StillTarget::Display { display: 1 }),
    ];
    for message in within {
        assert_eq!(message.validate(), Ok(()));
    }
    let beyond = [
        begin(Vec::new()),
        begin(vec![image(Some(1), 1); MAX_IMAGES + 1]),
        begin(vec![image(Some(0), 1)]),
        begin(vec![image(None, 0)]),
        begin(vec![image(None, MAX_IMAGE_BYTES + 1)]),
        begin(vec![image(None, MAX_IMAGE_BYTES); 3]),
        begin(vec![sized(0, 1)]),
        begin(vec![sized(1, 0)]),
        begin(vec![sized(MAX_SIDE + 1, 1)]),
        begin(vec![sized(1, MAX_SIDE + 1)]),
        chunk(0, 0, 0),
        chunk(0, 0, CHUNK_BYTES + 1),
        chunk(MAX_IMAGES as u8, 0, 1),
        chunk(0, MAX_IMAGE_BYTES, 1),
        chunk(0, usize::MAX, 1),
        request(StillTarget::Display { display: 0 }),
    ];
    for message in beyond {
        assert_eq!(message.validate(), Err(Error::InvalidProtocol));
    }
}

#[test]
fn the_wire_has_one_encoding_and_refuses_what_it_does_not_know() {
    let message = |value: serde_json::Value| serde_json::from_value::<StillMessage>(value);
    let hex = "ab".repeat(16);
    let chunk = |bytes: &str| serde_json::json!({"kind": "chunk", "id": hex, "image": 0, "offset": 0, "bytes": bytes});
    assert!(message(chunk("Zg==")).is_ok());
    for bytes in ["Zg", "Zh==", "Zg==\n", "====", " Zg=="] {
        assert!(message(chunk(bytes)).is_err(), "{bytes:?}");
    }
    let full = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        vec![0; CHUNK_BYTES + 1],
    );
    assert!(message(chunk(&full)).is_err(), "a chunk past its limit");
    let refused = [
        serde_json::json!({"kind": "request", "id": hex, "target": {"kind": "window", "x": 1}}),
        serde_json::json!({"kind": "request", "id": hex, "target": {"kind": "display", "display": 256}}),
        serde_json::json!({"kind": "request", "id": hex, "target": {"kind": "screen"}}),
        serde_json::json!({"kind": "request", "id": hex, "target": {"kind": "displays"}, "x": 1}),
        serde_json::json!({"kind": "begin", "id": hex, "images": [{"display": null, "width": 1, "height": 1, "bytes": 1}]}),
        serde_json::json!({"kind": "begin", "id": hex, "images": [{"width": 1, "height": 1, "bytes": 1, "name": "x"}]}),
        serde_json::json!({"kind": "failed", "id": hex, "reason": "no_reason"}),
        serde_json::json!({"kind": "complete", "id": "AB".repeat(16)}),
        serde_json::json!({"kind": "complete", "id": "ab".repeat(15)}),
    ];
    for value in refused {
        assert!(message(value.clone()).is_err(), "{value}");
    }
    let window = StillMessage::Request {
        id: id(),
        target: StillTarget::Window {},
    };
    assert_eq!(
        serde_json::to_value(window).unwrap(),
        serde_json::json!({"kind": "request", "id": hex, "target": {"kind": "window"}})
    );
    let begin = StillMessage::Begin {
        id: id(),
        images: vec![image(None, 9), image(Some(2), 9)],
    };
    let written = serde_json::to_value(begin).unwrap();
    assert_eq!(
        written["images"][0],
        serde_json::json!({"width": 4, "height": 3, "bytes": 9}),
        "a window's image names no display"
    );
    assert!(message(written).is_ok());
}

/// One message of a host's answer, for the still that `id` names.
#[derive(Clone, Copy)]
enum Step {
    Begin,
    Chunk(u8, usize, usize),
    Complete,
}

impl Step {
    /// A begin of two images, 20 and 10 bytes long.
    fn message(self, id: &StillId) -> StillMessage {
        let id = id.clone();
        match self {
            Self::Begin => StillMessage::Begin {
                id,
                images: vec![image(Some(1), 20), image(Some(2), 10)],
            },
            Self::Chunk(image, offset, len) => StillMessage::Chunk {
                id,
                image,
                offset,
                bytes: vec![1; len],
            },
            Self::Complete => StillMessage::Complete { id },
        }
    }
}

#[test]
fn the_viewer_takes_a_stills_messages_only_in_order_and_adding_up() {
    use Step::{Begin, Chunk, Complete};
    let broken: [&[Step]; 12] = [
        &[Chunk(0, 0, 20)],
        &[Complete],
        &[Begin, Begin],
        &[Begin, Chunk(1, 0, 10)],
        &[Begin, Chunk(0, 1, 19)],
        &[Begin, Chunk(0, 0, 21)],
        &[Begin, Chunk(0, 0, 10), Chunk(0, 0, 10)],
        &[Begin, Chunk(0, 0, 20), Chunk(1, 0, 11)],
        &[Begin, Chunk(0, 0, 20), Chunk(0, 20, 1)],
        &[Begin, Chunk(0, 0, 20), Complete],
        &[Begin, Chunk(0, 0, 20), Chunk(1, 0, 10), Chunk(1, 10, 1)],
        &[Begin, Chunk(2, 0, 1)],
    ];
    for steps in broken {
        let (mut viewer, _, take) = asked(StillTarget::Displays {});
        let (last, before) = steps.split_last().unwrap();
        for step in before {
            assert_eq!(viewer.receive(step.message(&take.id)), Ok(None));
        }
        let refused = viewer.receive(last.message(&take.id));
        assert_eq!(refused, Err(Error::InvalidProtocol));
        assert!(!viewer.is_open(), "the still is let go of");
    }
}

#[test]
fn the_viewer_takes_nothing_it_did_not_ask_for() {
    let other = StillId::try_from("cd".repeat(16)).unwrap();
    let mut idle = StillViewer::new();
    let failed = |id: StillId| StillMessage::Failed {
        id,
        reason: StillReason::Busy,
    };
    assert_eq!(idle.receive(failed(id())), Err(Error::InvalidProtocol));

    let (mut viewer, _, _) = asked(StillTarget::Window {});
    assert_eq!(viewer.receive(failed(other)), Err(Error::InvalidProtocol));

    let (mut viewer, _, take) = asked(StillTarget::Window {});
    let cancel = StillMessage::Cancel { id: take.id };
    assert_eq!(viewer.receive(cancel), Err(Error::InvalidProtocol));

    // A begin whose images do not answer what was asked.
    let not_answering = [
        (StillTarget::Window {}, vec![Some(1)]),
        (StillTarget::Window {}, vec![None, None]),
        (StillTarget::Display { display: 2 }, vec![Some(1)]),
        (StillTarget::Display { display: 2 }, vec![None]),
        (StillTarget::Displays {}, vec![Some(1), Some(1)]),
        (StillTarget::Displays {}, vec![Some(1), None]),
    ];
    for (target, displays) in not_answering {
        let (mut viewer, _, take) = asked(target);
        let images = displays.iter().map(|&display| image(display, 1)).collect();
        let begin = StillMessage::Begin {
            id: take.id,
            images,
        };
        assert_eq!(
            viewer.receive(begin),
            Err(Error::InvalidProtocol),
            "{target:?} {displays:?}"
        );
    }
}

#[test]
fn at_its_end_each_image_must_be_a_png_of_the_declared_size_and_nothing_more() {
    let mut trailing = png(4, 3, 8);
    trailing.push(0);
    let mut no_end = png(4, 3, 8);
    no_end.truncate(no_end.len() - 12);
    let not_png = vec![0x5a; 64];
    let cases = [
        (png(4, 3, 8), true),
        (png(5, 3, 8), false),
        (png(4, 4, 8), false),
        (trailing, false),
        (no_end, false),
        (not_png, false),
    ];
    for (bytes, is_taken) in cases {
        let (mut viewer, _, take) = asked(StillTarget::Window {});
        let begin = StillMessage::Begin {
            id: take.id.clone(),
            images: vec![image(None, bytes.len())],
        };
        let chunk = StillMessage::Chunk {
            id: take.id.clone(),
            image: 0,
            offset: 0,
            bytes: bytes.clone(),
        };
        assert_eq!(viewer.receive(begin), Ok(None));
        assert_eq!(viewer.receive(chunk), Ok(None));
        let ended = viewer.receive(StillMessage::Complete { id: take.id });
        if is_taken {
            let still = Still {
                display: None,
                width: 4,
                height: 3,
                png: bytes,
            };
            assert_eq!(ended, Ok(Some(Received::Stills(vec![still]))));
        } else {
            assert_eq!(ended, Err(Error::InvalidProtocol));
        }
    }
}

#[test]
fn a_host_takes_one_still_at_a_time_and_turns_the_others_away_as_busy() {
    let (_, mut host, take) = asked(StillTarget::Window {});
    let other = StillId::try_from("cd".repeat(16)).unwrap();
    let request = |id: StillId| StillMessage::Request {
        id,
        target: StillTarget::Displays {},
    };
    assert_eq!(host.receive(request(other.clone())), Ok(None));
    assert_eq!(
        host.receive(request(take.id.clone())),
        Err(Error::InvalidProtocol),
        "the open still asked again"
    );
    let busy = drain(&mut host);
    assert!(
        matches!(&busy[..], [StillMessage::Failed { id, reason: StillReason::Busy }] if *id == other)
    );
    assert!(host.is_taking(), "the open still goes on");
    host.taken(&take.id, Ok(vec![taken(None, png(2, 2, 0))]));
    assert!(matches!(
        host.next_message(),
        Some(StillMessage::Begin { id, .. }) if id == take.id
    ));

    let mut host = StillHost::new();
    let from_a_host = StillMessage::Complete { id: id() };
    assert_eq!(host.receive(from_a_host), Err(Error::InvalidProtocol));
}

/// A host holds at most 16 `failed` answers it has not sent, `busy` and `cancelled` alike, and
/// the open still's own end counts among them: a viewer that asks and cancels faster than the
/// host sends ends the session, whichever way it piles them up.
#[test]
fn a_host_holds_at_most_sixteen_unsent_answers_of_any_reason() {
    let numbered = |index: usize| StillId::try_from(format!("{index:032x}")).unwrap();
    let request = |id: StillId| StillMessage::Request {
        id,
        target: StillTarget::Displays {},
    };

    // Asked and cancelled, again and again.
    let mut host = StillHost::new();
    for index in 0..MAX_ANSWERS {
        let take = host.receive(request(numbered(index))).unwrap();
        assert!(take.is_some(), "still {index} is taken");
        let cancel = StillMessage::Cancel {
            id: numbered(index),
        };
        assert_eq!(host.receive(cancel), Ok(None));
    }
    let one_more = host.receive(request(numbered(MAX_ANSWERS)));
    assert_eq!(one_more.map(|_| ()), Err(Error::LimitExceeded));

    // Turned away while one is open, whose end is still to come.
    let mut host = StillHost::new();
    assert!(host.receive(request(numbered(0))).unwrap().is_some());
    for index in 1..MAX_ANSWERS {
        assert_eq!(host.receive(request(numbered(index))), Ok(None));
    }
    let one_more = host.receive(request(numbered(MAX_ANSWERS)));
    assert_eq!(one_more.map(|_| ()), Err(Error::LimitExceeded));
    let cancel = StillMessage::Cancel { id: numbered(0) };
    assert_eq!(host.receive(cancel), Ok(None));
    let answers = drain(&mut host);
    assert_eq!(answers.len(), MAX_ANSWERS);
    let is_failed = |message: &StillMessage| matches!(message, StillMessage::Failed { .. });
    assert!(answers.iter().all(is_failed));

    // Sent, they make room again.
    assert!(host.receive(request(numbered(99))).unwrap().is_some());
}

#[test]
fn a_cancel_ends_the_open_still_and_the_answer_that_comes_after_it_is_let_go_of() {
    let other = StillId::try_from("cd".repeat(16)).unwrap();
    let (_, mut host, take) = asked(StillTarget::Window {});
    assert_eq!(host.receive(StillMessage::Cancel { id: other }), Ok(None));
    assert!(host.is_taking(), "a cancel of another still is ignored");
    assert_eq!(
        host.receive(StillMessage::Cancel {
            id: take.id.clone()
        }),
        Ok(None)
    );
    host.taken(&take.id, Ok(vec![taken(None, png(2, 2, 0))]));
    let messages = drain(&mut host);
    assert!(matches!(
        &messages[..],
        [StillMessage::Failed { id, reason: StillReason::Cancelled }] if *id == take.id
    ));
    assert!(host.open().is_none());

    // A cancel in the middle of the chunks takes the place of the rest of them.
    let (_, mut host, take) = asked(StillTarget::Window {});
    host.taken(&take.id, Ok(vec![taken(None, png(2, 2, 3 * CHUNK_BYTES))]));
    assert!(matches!(
        host.next_message(),
        Some(StillMessage::Begin { .. })
    ));
    assert!(matches!(
        host.next_message(),
        Some(StillMessage::Chunk { .. })
    ));
    let cancel = StillMessage::Cancel {
        id: take.id.clone(),
    };
    assert_eq!(host.receive(cancel.clone()), Ok(None));
    let messages = drain(&mut host);
    assert!(matches!(
        &messages[..],
        [StillMessage::Failed {
            reason: StillReason::Cancelled,
            ..
        }]
    ));
    // The cancel crossed the end: the still is no longer open, and nothing is said.
    assert_eq!(host.receive(cancel), Ok(None));
    assert!(drain(&mut host).is_empty());
}

#[test]
fn a_host_ends_a_still_it_cannot_send_with_its_reason_in_place_of_the_images() {
    let over = vec![taken(Some(1), vec![0; MAX_IMAGE_BYTES + 1])];
    let too_many = (1..=MAX_IMAGES as u8 + 1)
        .map(|display| taken(Some(display), png(1, 1, 0)))
        .collect();
    let cases: Vec<(
        StillTarget,
        Result<Vec<TakenImage>, StillReason>,
        StillReason,
    )> = vec![
        (StillTarget::Displays {}, Ok(over), StillReason::TooLarge),
        (
            StillTarget::Displays {},
            Ok(too_many),
            StillReason::TooLarge,
        ),
        (
            StillTarget::Window {},
            Ok(vec![taken(Some(1), png(1, 1, 0))]),
            StillReason::CaptureFailed,
        ),
        (
            StillTarget::Display { display: 3 },
            Ok(vec![taken(Some(3), vec![0x5a; 64])]),
            StillReason::CaptureFailed,
        ),
        (
            StillTarget::Displays {},
            Ok(Vec::new()),
            StillReason::CaptureFailed,
        ),
        (
            StillTarget::Window {},
            Err(StillReason::NoWindow),
            StillReason::NoWindow,
        ),
    ];
    for (target, result, expected) in cases {
        let (mut viewer, mut host, take) = asked(target);
        host.taken(&take.id, result);
        let ended = deliver(&mut viewer, drain(&mut host));
        assert_eq!(ended, Some(Received::Failed(expected)), "{target:?}");
    }

    let (mut viewer, mut host, take) = asked(StillTarget::Window {});
    host.fail(&take.id, StillReason::TimedOut);
    host.taken(&take.id, Ok(vec![taken(None, png(1, 1, 0))]));
    let ended = deliver(&mut viewer, drain(&mut host));
    assert_eq!(ended, Some(Received::Failed(StillReason::TimedOut)));
}

#[test]
fn a_viewer_that_cancelled_lets_the_rest_go_until_the_hosts_end_and_only_then_asks_again() {
    for crosses_complete in [false, true] {
        let (mut viewer, mut host, take) = asked(StillTarget::Window {});
        host.taken(&take.id, Ok(vec![taken(None, png(2, 2, 2 * CHUNK_BYTES))]));
        let begin = host.next_message().unwrap();
        assert_eq!(viewer.receive(begin), Ok(None));
        let cancel = viewer.cancel().expect("a cancel to send");
        assert!(viewer.cancel().is_none(), "said once");
        assert_eq!(
            viewer.request(StillTarget::Window {}).map(drop),
            Err(RequestError::Busy)
        );
        let in_flight = host.next_message().unwrap();
        if crosses_complete {
            let rest = drain(&mut host);
            assert!(matches!(rest.last(), Some(StillMessage::Complete { .. })));
            assert_eq!(host.receive(cancel), Ok(None));
            assert!(drain(&mut host).is_empty());
            assert_eq!(deliver(&mut viewer, [vec![in_flight], rest].concat()), None);
        } else {
            assert_eq!(host.receive(cancel), Ok(None));
            let rest = drain(&mut host);
            assert_eq!(deliver(&mut viewer, [vec![in_flight], rest].concat()), None);
        }
        assert!(!viewer.is_open());
        assert!(viewer.request(StillTarget::Window {}).is_ok());
    }

    let mut viewer = StillViewer::new();
    viewer.request(StillTarget::Window {}).unwrap();
    viewer.withdraw();
    assert!(!viewer.is_open() && viewer.cancel().is_none());
    assert_eq!(
        viewer
            .request(StillTarget::Display { display: 0 })
            .map(drop),
        Err(RequestError::InvalidTarget)
    );
}
