use std::time::{Duration, Instant, SystemTime};

use rdx_guest::{
    decode, encode, encode_cursor, encode_cursor_mode, encode_offer_ext, host::Hello, judge,
    ButtonPointer, Buttons, Codec, Control, CursorKeyword, CursorMode, CursorShape, CursorUpdate,
    Deadline, FrameReader, GuestAnswer, GuestLink, GuestRequest, HandshakeError, HostHello,
    InFlight, Judgment, Key, LiveLink, Media, Motion, Now, PageSession, PageStep, Pointer, Psk,
    QualityAudio, QualityRequest, QualityState, ReceiveProgress, Sound, VideoCodec, Wheel,
    GUEST_REFUSAL, MAX_CURSOR_PNG_BYTES, MAX_MOTION, MAX_WHEEL, OFFERS_EXT_CURSOR, OFFERS_KEYS,
    OFFERS_POINTER, OFFERS_QUALITY, OFFERS_RECEIVE_PROGRESS, OFFER_EXT_MAGIC,
};
use rdx_input::{quality::Settings, KeyTransition, PhysicalKey};
use rdx_protocol::HostInstance;

fn accept(reader: &mut FrameReader, bytes: &[u8]) -> Result<Option<Media>, HandshakeError> {
    Ok(match rdx_guest::accept(reader, bytes)? {
        rdx_guest::FrameStep::Media(media) => Some(media),
        rdx_guest::FrameStep::Receiving(_)
        | rdx_guest::FrameStep::Pending
        | rdx_guest::FrameStep::Datagram(_) => None,
    })
}

/// The host's judgment of `link`, held and an hour from its end.
fn judged(link: &GuestLink) -> Judgment {
    let now = Now {
        mono: Instant::now(),
        wall: SystemTime::now(),
    };
    let hour = Duration::from_secs(3600);
    let deadline = Deadline::new(now.mono + hour, now.wall + hour);
    judge(
        Some(&LiveLink::new(Psk::of(link), Control::Input, deadline)),
        now,
    )
    .expect("held")
}

fn instance() -> HostInstance {
    "ab".repeat(32).parse().expect("64 hex characters")
}

#[test]
fn a_page_reads_the_answer_its_host_sealed_and_the_host_reads_its_pointer() {
    let link = GuestLink::mint().expect("random source");
    let fragment = link.fragment();
    let (mut page, message1) = PageSession::start(
        link.id().text().as_bytes(),
        fragment.as_bytes(),
        GuestRequest::new(true),
    )
    .expect("the link parses");
    let (answering, message2) = Hello::read(&message1)
        .expect("message 1")
        .answer(
            &judged(&link),
            &HostHello {
                instance: instance(),
                session: [9; 32],
            },
        )
        .expect("message 2");
    let PageStep::Send(proof) = page.take(&message2).expect("message 2 opens") else {
        panic!("the page answers message 2 with message 3");
    };
    let (mut host, asked) = answering.confirm(&proof).expect("message 3");
    assert!(asked.input);
    let answer = GuestAnswer::settle(rdx_guest::Control::ViewOnly, asked);
    let sealed = host.seal(&answer.bytes()).expect("answer");
    let PageStep::Answer(seen) = page.take(&sealed).expect("answer opens") else {
        panic!("the page reads the host answer before any frame");
    };
    assert_eq!(seen, GuestAnswer::Accepted { input: false });

    let pointer = Pointer {
        x: 3,
        y: 4,
        down: true,
    };
    let sealed = page.seal(&Media::Pointer(pointer)).expect("pointer");
    let Media::Pointer(opened) = decode(&host.open(&sealed).expect("open")).expect("pointer")
    else {
        panic!("the host reads a pointer");
    };
    assert_eq!(opened, pointer);
}

#[test]
fn a_refusal_frame_ends_the_page_with_the_one_sentence() {
    let link = GuestLink::mint().expect("random source");
    let fragment = link.fragment();
    let (mut page, _) = PageSession::start(
        link.id().text().as_bytes(),
        fragment.as_bytes(),
        GuestRequest::new(false),
    )
    .expect("the link parses");
    let err = page.take(rdx_guest::refusal_frame()).unwrap_err();
    assert!(matches!(err, HandshakeError::Refused));
    assert_eq!(err.to_string(), GUEST_REFUSAL);
}

#[test]
fn a_pointer_whose_button_is_neither_up_nor_down_is_rejected() {
    let mut pointer = encode(&Media::Pointer(Pointer {
        x: 1,
        y: 2,
        down: false,
    }))
    .expect("pointer");
    let last = pointer.len() - 1;
    pointer[last] = 2;
    assert!(matches!(decode(&pointer), Err(HandshakeError::Malformed)));
}

/// A guest's pointer with its buttons (tag 17), its movement (tag 18) and its wheel (tag 19)
/// are each their tag and big-endian fields in exactly their length: a byte short or a byte long
/// is refused, and a page takes none of them from its host, since they are a guest's words.
#[test]
fn a_pointer_with_buttons_a_movement_and_a_wheel_are_each_exactly_their_bytes() {
    let both = Buttons::new(0b101).expect("primary and middle");
    let secondary = Buttons::SECONDARY;
    let cases = [
        (
            Media::ButtonPointer(ButtonPointer {
                x: 0x0102,
                y: 0x0304,
                buttons: both,
            }),
            vec![17, 1, 2, 3, 4, 0b101],
        ),
        (
            Media::Motion(Motion::new(-2, 300, secondary).expect("in bounds")),
            vec![18, 0xff, 0xfe, 0x01, 0x2c, 0b010],
        ),
        (
            Media::Wheel(Wheel::new(-120, 0x0102).expect("in bounds")),
            vec![19, 0xff, 0x88, 1, 2],
        ),
    ];
    for (media, bytes) in cases {
        assert_eq!(encode(&media).expect("a guest's word"), bytes, "{media:?}");
        assert_eq!(decode(&bytes), Ok(media.clone()), "{media:?}");
        let short = &bytes[..bytes.len() - 1];
        let long = [&bytes[..], &[0]].concat();
        for wrong in [short, &long[..]] {
            assert!(
                matches!(decode(wrong), Err(HandshakeError::Malformed)),
                "{wrong:?}"
            );
        }
        let mut reader = FrameReader::default();
        accept(&mut reader, &offer(OFFERS_POINTER)).expect("an offer");
        assert!(
            matches!(accept(&mut reader, &bytes), Err(HandshakeError::Malformed)),
            "a page takes {media:?} from its host"
        );
    }
}

/// A movement is held to 16,384 counts and a wheel step to 4,096 pixels on each axis, both by
/// their constructors and on the wire, and a button set names only the primary, secondary and
/// middle buttons.
#[test]
fn a_movement_a_wheel_and_a_button_set_are_held_to_their_bounds() {
    let movement = |dx: i16, dy: i16, buttons: u8| {
        let [x0, x1] = dx.to_be_bytes();
        let [y0, y1] = dy.to_be_bytes();
        vec![18, x0, x1, y0, y1, buttons]
    };
    let wheel = |dx: i16, dy: i16| {
        let [x0, x1] = dx.to_be_bytes();
        let [y0, y1] = dy.to_be_bytes();
        vec![19, x0, x1, y0, y1]
    };
    // (dx, dy, whether a movement of it is taken)
    let moves = [
        (MAX_MOTION, -MAX_MOTION, true),
        (0, 0, true),
        (MAX_MOTION + 1, 0, false),
        (0, -MAX_MOTION - 1, false),
        (i16::MIN, 0, false),
        (0, i16::MIN, false),
    ];
    for (dx, dy, is_taken) in moves {
        let made = Motion::new(dx, dy, Buttons::NONE);
        assert_eq!(made.is_some(), is_taken, "({dx}, {dy})");
        let read = decode(&movement(dx, dy, 0));
        assert_eq!(read.ok(), made.map(Media::Motion), "({dx}, {dy})");
    }
    let steps = [
        (MAX_WHEEL, -MAX_WHEEL, true),
        (0, 0, true),
        (MAX_WHEEL + 1, 0, false),
        (0, -MAX_WHEEL - 1, false),
        (i16::MIN, 0, false),
    ];
    for (dx, dy, is_taken) in steps {
        let made = Wheel::new(dx, dy);
        assert_eq!(made.is_some(), is_taken, "({dx}, {dy})");
        assert_eq!(
            decode(&wheel(dx, dy)).ok(),
            made.map(Media::Wheel),
            "({dx}, {dy})"
        );
    }
    for bits in 0..=u8::MAX {
        let is_button = bits & !0b111 == 0;
        assert_eq!(Buttons::new(bits).is_some(), is_button, "{bits:#x}");
        let pointer = decode(&[17, 0, 1, 0, 1, bits]);
        assert_eq!(pointer.is_ok(), is_button, "{bits:#x}");
        assert_eq!(
            decode(&movement(1, 1, bits)).is_ok(),
            is_button,
            "{bits:#x}"
        );
    }
}

#[test]
fn quality_state_is_accepted_only_after_the_capability_and_matching_request() {
    let request = QualityRequest {
        serial: 7,
        settings: Settings::preset(rdx_input::quality::Preset::LowBandwidth),
    };
    let state = QualityState {
        serial: 7,
        native_width: 3840,
        native_height: 2160,
        width: 1920,
        height: 1080,
        fps: 30,
        bitrate_kbps: 4000,
        audio: QualityAudio::Reduced,
    };
    let state_bytes = rdx_guest::encode_quality_state(state).expect("valid state");
    let mut absent = FrameReader::default();
    absent.said(&Media::QualityRequest(request));
    assert_eq!(
        accept(&mut absent, &state_bytes),
        Err(HandshakeError::Malformed)
    );

    let mut reader = FrameReader::default();
    assert_eq!(
        accept(
            &mut reader,
            &rdx_guest::encode_offer(OFFERS_QUALITY).unwrap()
        ),
        Ok(Some(Media::Offer(OFFERS_QUALITY)))
    );
    reader.said(&Media::QualityRequest(request));
    assert_eq!(
        accept(&mut reader, &state_bytes),
        Ok(Some(Media::QualityState(state)))
    );
    let mut wrong = state;
    wrong.serial = 8;
    assert_eq!(
        accept(
            &mut reader,
            &rdx_guest::encode_quality_state(wrong).unwrap()
        ),
        Err(HandshakeError::Malformed)
    );

    for serial in [u16::MAX, 0] {
        reader.said(&Media::QualityRequest(QualityRequest { serial, ..request }));
    }
    for serial in [7, u16::MAX] {
        let older = QualityState { serial, ..state };
        assert_eq!(
            accept(
                &mut reader,
                &rdx_guest::encode_quality_state(older).unwrap()
            ),
            Ok(None),
            "an older request's in-flight state does not end the stream or replace current quality"
        );
    }
    let latest = QualityState { serial: 0, ..state };
    assert_eq!(
        accept(
            &mut reader,
            &rdx_guest::encode_quality_state(latest).unwrap()
        ),
        Ok(Some(Media::QualityState(latest)))
    );
    assert_eq!(
        accept(&mut reader, &state_bytes),
        Err(HandshakeError::Malformed),
        "a retired request cannot replace an acknowledged newer request"
    );
}

#[test]
fn quality_request_round_trips_only_valid_shared_settings() {
    let request = QualityRequest {
        serial: 0xffff,
        settings: Settings {
            manual: false,
            reduce_audio: true,
            ..Settings::preset(rdx_input::quality::Preset::SharpText)
        },
    };
    let bytes = encode(&Media::QualityRequest(request)).expect("valid request");
    assert_eq!(decode(&bytes), Ok(Media::QualityRequest(request)));
    let invalid = QualityRequest {
        settings: Settings {
            max_fps: 4,
            ..request.settings
        },
        ..request
    };
    assert_eq!(
        encode(&Media::QualityRequest(invalid)),
        Err(HandshakeError::Malformed)
    );
}

fn open_page() -> (PageSession, rdx_guest::Channel) {
    let link = GuestLink::mint().expect("random source");
    let fragment = link.fragment();
    let (mut page, message1) = PageSession::start(
        link.id().text().as_bytes(),
        fragment.as_bytes(),
        GuestRequest::new(false),
    )
    .expect("the link parses");
    let (answering, message2) = Hello::read(&message1)
        .expect("message 1")
        .answer(
            &judged(&link),
            &HostHello {
                instance: instance(),
                session: [9; 32],
            },
        )
        .expect("message 2");
    let PageStep::Send(proof) = page.take(&message2).expect("message 2 opens") else {
        panic!("the page answers message 2 with message 3");
    };
    let (mut host, _) = answering.confirm(&proof).expect("message 3");
    let answer = GuestAnswer::settle(rdx_guest::Control::ViewOnly, GuestRequest::new(false));
    let sealed = host.seal(&answer.bytes()).expect("answer");
    page.take(&sealed).expect("answer opens");
    (page, host)
}

#[test]
fn a_jpeg_larger_than_one_message_opens_as_one_frame() {
    let (width, height) = (200, 200);
    let jpeg: Vec<u8> = (0..rdx_guest::MAX_MESSAGE * 3)
        .map(|index| (index % 251) as u8)
        .collect();
    let messages = rdx_guest::encode_jpeg(width, height, 1, &jpeg).expect("chunks");
    assert!(messages.len() > 2, "the frame was not split");
    assert!(messages[1..]
        .iter()
        .all(|message| message.len() <= 4096 + 5));
    let (mut page, mut host) = open_page();
    let mut opened = None;
    for message in &messages {
        let sealed = host.seal(message).expect("chunk");
        match page.take(&sealed).expect("chunk opens") {
            PageStep::Pending => {}
            PageStep::Receiving(progress) => {
                assert_eq!(progress.frame(), Some(1));
                assert_eq!(progress.total_bytes() as usize, jpeg.len());
                assert!(progress.received_bytes() < progress.total_bytes());
            }
            PageStep::Media(Media::Jpeg(frame)) => opened = Some(frame),
            other => panic!("unexpected step {other:?}"),
        }
    }
    let frame = opened.expect("the page assembles the frame");
    assert_eq!(
        (frame.width, frame.height, frame.frame),
        (width, height, Some(1))
    );
    assert_eq!(frame.bytes, jpeg);
    assert!(
        !page.feedback_pending(),
        "an older host receives no new tags"
    );
    assert_eq!(page.take_feedback().unwrap(), None);

    let (mut old_page, mut old_host) = open_page();
    page_take(
        &mut old_page,
        &mut old_host,
        &jpeg_header(width, height, jpeg.len() as u32),
    )
    .unwrap();
    let old_chunk_size = rdx_guest::MAX_MESSAGE - 16 - 5;
    let mut last = None;
    for (index, payload) in jpeg.chunks(old_chunk_size).enumerate() {
        let step = page_take(
            &mut old_page,
            &mut old_host,
            &chunk((index * old_chunk_size) as u32, payload),
        )
        .unwrap();
        if let PageStep::Receiving(progress) = &step {
            assert_eq!(progress.frame(), None);
            assert_eq!(
                progress.received_bytes() as usize,
                index * old_chunk_size + payload.len()
            );
        }
        last = Some(step);
    }
    let Some(PageStep::Media(Media::Jpeg(frame))) = last else {
        panic!("old maximum-sized chunks still complete");
    };
    assert_eq!(frame.bytes, jpeg);
    assert_eq!(frame.frame, None);
    assert!(!old_page.feedback_pending());
}

/// What `accept` makes of a whole sequence of messages: the media it opened last, or the first
/// refusal.
fn accepted(messages: &[Vec<u8>]) -> Result<Option<Media>, HandshakeError> {
    let mut reader = FrameReader::default();
    let mut opened = None;
    for message in messages {
        if let Some(media) = accept(&mut reader, message)? {
            opened = Some(media);
        }
    }
    Ok(opened)
}

/// An older host's JPEG header (tag 5), which carries no frame number.
fn jpeg_header(width: u16, height: u16, declared: u32) -> Vec<u8> {
    let mut header = vec![5];
    header.extend_from_slice(&width.to_be_bytes());
    header.extend_from_slice(&height.to_be_bytes());
    header.extend_from_slice(&declared.to_be_bytes());
    header
}

/// A numbered JPEG header (tag 6) of a 2 by 2 frame, `declared` bytes long.
fn numbered_header(declared: u32, frame: u32) -> Vec<u8> {
    let mut header = jpeg_header(2, 2, declared);
    header[0] = 6;
    header.extend_from_slice(&frame.to_be_bytes());
    header
}

fn chunk(offset: u32, payload: &[u8]) -> Vec<u8> {
    let mut chunk = vec![4];
    chunk.extend_from_slice(&offset.to_be_bytes());
    chunk.extend_from_slice(payload);
    chunk
}

/// A JPEG frame is its header and its chunks, its length the compressed size, not the pixels'.
/// The page allocates what the header declares, so a header is held to `MAX_JPEG`. A host
/// numbers its frames 1, 2, 3 and on (tag 6), or not at all if it is older (tag 5); a page
/// refuses a number out of that order, and a session that mixes the two.
#[test]
fn a_jpeg_frame_opens_whole_with_its_number_and_one_out_of_bounds_or_order_is_refused() {
    let payload = vec![0xff, 0xd8, 0xff, 0xd9, 1, 2, 3, 4];
    let large = vec![0x7f; rdx_guest::MAX_MESSAGE * 2];
    let max = u32::try_from(rdx_guest::MAX_JPEG).expect("a u32");
    let framed = |frame, jpeg: &[u8]| rdx_guest::encode_jpeg(2, 2, frame, jpeg).expect("frame");
    let older = vec![jpeg_header(2, 2, 8), chunk(0, &payload)];
    let short_header = numbered_header(8, 1)[..12].to_vec();
    let long_header = [&numbered_header(8, 1)[..], &[0]].concat();
    // (name, the messages, the last frame they open to as its number and bytes, or none for a
    // refusal)
    type Case<'a> = (&'a str, Vec<Vec<u8>>, Option<(Option<u32>, &'a [u8])>);
    let cases: [Case; 17] = [
        ("short", framed(1, &payload), Some((Some(1), &payload))),
        (
            "several messages",
            framed(1, &large),
            Some((Some(1), &large)),
        ),
        (
            "the next frame",
            [framed(1, &large), framed(2, &payload)].concat(),
            Some((Some(2), &payload)),
        ),
        (
            "an older host's frame",
            older.clone(),
            Some((None, &payload)),
        ),
        (
            "an older host's frames",
            [older.clone(), older.clone()].concat(),
            Some((None, &payload)),
        ),
        ("declared empty", vec![jpeg_header(2, 2, 0)], None),
        ("declared too large", vec![jpeg_header(2, 2, max + 1)], None),
        (
            "numbered and declared too large",
            vec![numbered_header(max + 1, 1)],
            None,
        ),
        ("no width", vec![jpeg_header(0, 2, 8)], None),
        (
            "a chunk past the declared length",
            vec![jpeg_header(2, 2, 4), chunk(0, &payload)],
            None,
        ),
        ("a numbered header a byte short", vec![short_header], None),
        ("a numbered header a byte long", vec![long_header], None),
        ("frame 0", vec![numbered_header(8, 0)], None),
        ("a first frame past 1", framed(2, &payload), None),
        (
            "a number that skips one",
            [framed(1, &payload), framed(3, &payload)].concat(),
            None,
        ),
        (
            "an older host's frame after a numbered one",
            [framed(1, &payload), older.clone()].concat(),
            None,
        ),
        (
            "a numbered frame after an older host's",
            [older, framed(1, &payload)].concat(),
            None,
        ),
    ];
    for (name, messages, expected) in cases {
        match (accepted(&messages), expected) {
            (Ok(Some(Media::Jpeg(jpeg))), Some((frame, bytes))) => {
                assert_eq!((jpeg.width, jpeg.height), (2, 2), "{name}");
                assert_eq!(jpeg.frame, frame, "{name}");
                assert_eq!(jpeg.bytes, bytes, "{name}");
            }
            (Err(HandshakeError::Malformed), None) => {}
            (other, _) => panic!("{name}: {other:?}"),
        }
    }
    assert!(
        rdx_guest::encode_jpeg(2, 2, 0, &payload).is_err(),
        "a host numbers its first frame 1"
    );
}

/// A guest says it has shown a frame in exactly five bytes: tag 7 and the frame's number. A
/// host reads nothing else as one, and a page takes none from its host.
#[test]
fn a_shown_is_tag_7_and_a_frame_number_and_nothing_else_reads_as_one() {
    let shown = encode(&Media::Shown(258)).expect("a shown");
    assert_eq!(shown, [7, 0, 0, 1, 2]);
    assert!(matches!(decode(&shown), Ok(Media::Shown(258))));
    for (name, bytes) in [
        ("a byte short", vec![7, 0, 0, 1]),
        ("a byte long", vec![7, 0, 0, 1, 2, 0]),
        ("a frame header", numbered_header(8, 1)),
    ] {
        assert!(
            matches!(decode(&bytes), Err(HandshakeError::Malformed)),
            "{name}"
        );
    }
    assert!(matches!(
        accept(&mut FrameReader::default(), &shown),
        Err(HandshakeError::Malformed)
    ));
}

/// A host takes a guest's shown only for a frame it has sent and past the last one shown;
/// anything else, the same number again included, ends the session. A shown counts for every
/// frame up to it.
#[test]
fn a_host_takes_a_shown_only_for_a_frame_it_sent_past_the_last_shown() {
    // (name, frames sent, the shown numbers in turn, and how many frames are sent and not shown
    // once the last is taken, or none if it is refused)
    let cases: [(&str, u32, &[u32], Option<u32>); 8] = [
        ("before any frame", 0, &[1], None),
        ("frame 0", 2, &[0], None),
        ("past the last sent", 2, &[3], None),
        ("going back", 2, &[2, 1], None),
        ("the same again", 2, &[1, 1], None),
        ("the first of two", 2, &[1], Some(1)),
        ("the second after the first", 2, &[1, 2], Some(0)),
        ("every frame at once", 3, &[3], Some(0)),
    ];
    for (name, sent, shown, unshown) in cases {
        let mut frames = InFlight::default();
        for number in 1..=sent {
            assert_eq!(frames.next(), Some(number), "{name}");
            frames.sent();
        }
        let (last, earlier) = shown.split_last().expect("a shown");
        for number in earlier {
            frames.shown(*number).expect(name);
        }
        let taken = frames.shown(*last).map(|()| frames.unshown());
        assert_eq!(taken.ok(), unshown, "{name}");
    }
}

/// An offer (tag 8) of what a host can send besides JPEG: H.264 its bit 0, HEVC its bit 1, sound
/// its bit 7.
fn offer(bits: u8) -> Vec<u8> {
    vec![8, bits]
}

const H264: u8 = 1;
const HEVC: u8 = 2;
const AV1: u8 = 4;
const SOUND: u8 = 0x80;

/// A video header (tag 10) of a 2 by 2 frame, `declared` bytes long, with `flags` and the codec
/// byte `codec`.
fn video_header(declared: u32, frame: u32, flags: u8, codec: u8) -> Vec<u8> {
    let mut header = numbered_header(declared, frame);
    header[0] = 10;
    header.extend_from_slice(&[flags, codec]);
    header
}

/// A turn of a session as its reader sees it: a message from the host, or what the page sent.
#[derive(Clone)]
enum Turn {
    Host(Vec<u8>),
    Page(Media),
}

/// What a reader makes of a session's turns: the media it opened last, or the first refusal.
/// The reader is told every message the page sent, as `PageSession::seal` tells it.
fn read(turns: Vec<Turn>) -> Result<Option<Media>, HandshakeError> {
    let mut reader = FrameReader::default();
    let mut opened = None;
    for turn in turns {
        match turn {
            Turn::Host(message) => {
                if let Some(media) = accept(&mut reader, &message)? {
                    opened = Some(media);
                }
            }
            Turn::Page(media) => reader.said(&media),
        }
    }
    Ok(opened)
}

fn host(messages: Vec<Vec<u8>>) -> Vec<Turn> {
    messages.into_iter().map(Turn::Host).collect()
}

fn chose(codec: Codec) -> Vec<Turn> {
    vec![Turn::Page(Media::Choose(codec))]
}

/// A host offers once, before any frame, and a page reads what it offers, the bits it does not
/// know among them, so that a later host can offer more. An offer of nothing, a second offer, an
/// offer after a frame, or one of the wrong length is refused.
#[test]
fn an_offer_is_read_once_before_any_frame() {
    let payload = vec![0xff, 0xd8, 0xff, 0xd9];
    let jpeg = rdx_guest::encode_jpeg(2, 2, 1, &payload).expect("frame");
    // (name, the messages, the bits the last offer read says, or none for a refusal)
    type Case<'a> = (&'a str, Vec<Vec<u8>>, Option<u8>);
    let cases: [Case; 9] = [
        ("H.264", vec![offer(H264)], Some(H264)),
        (
            "HEVC, H.264, sound and a bit not known yet",
            vec![offer(0b1000_0111)],
            Some(0b1000_0111),
        ),
        ("sound alone", vec![offer(SOUND)], Some(SOUND)),
        (
            "the pointer, which an older page keeps unread",
            vec![offer(OFFERS_POINTER)],
            Some(OFFERS_POINTER),
        ),
        ("nothing", vec![offer(0)], None),
        ("twice", vec![offer(H264), offer(H264)], None),
        ("after a frame", [jpeg, vec![offer(H264)]].concat(), None),
        ("a byte short", vec![vec![8]], None),
        ("a byte long", vec![vec![8, 1, 0]], None),
    ];
    for (name, messages, expected) in cases {
        match (accepted(&messages), expected) {
            (Ok(Some(Media::Offer(bits))), Some(said)) => assert_eq!(bits, said, "{name}"),
            (Err(HandshakeError::Malformed), None) => {}
            (other, _) => panic!("{name}: {other:?}"),
        }
    }
    assert_eq!(
        rdx_guest::encode_offer(H264 | HEVC | SOUND).expect("an offer"),
        offer(0x83)
    );
    assert!(rdx_guest::encode_offer(0).is_err(), "an offer of nothing");
}

/// A video frame is a header (tag 10) that names its codec and chunks like a JPEG frame, held to
/// `MAX_VIDEO`. A reader takes one only in a codec its host offered, and only in the codec of the
/// stream it is reading or, as a key frame, in a codec its page chose that the host may not have
/// answered yet: so a frame in the old codec that was on its way when the page chose another is
/// taken, a key frame answering a choice the page has since changed is taken, the new codec
/// starts with a key frame, and the old codec and the choices made before the one answered are
/// refused from there on. Its number is in the one sequence a
/// host numbers its JPEG frames in. A number out of that order, a session of an older host's
/// frames, a flag or codec a page does not know, and a header of the wrong length are refused.
#[test]
fn a_video_frame_is_read_only_in_a_codec_offered_and_chosen_from_a_key_frame() {
    use VideoCodec::{Av1, Hevc, H264 as Avc};
    let payload = vec![0, 0, 0, 1, 0x65, 1, 2, 3];
    let large = vec![0x7f; rdx_guest::MAX_MESSAGE * 2];
    let max = u32::try_from(rdx_guest::MAX_VIDEO).expect("a u32");
    let video = |frame, key, codec, bytes: &[u8]| {
        let messages = rdx_guest::encode_video(2, 2, frame, key, codec, bytes).expect("frame");
        assert!(messages[1..]
            .iter()
            .all(|message| message.len() <= 4096 + 5));
        host(messages)
    };
    let h264 = |frame, key| video(frame, key, Avc, &payload);
    let hevc = |frame, key| video(frame, key, Hevc, &payload);
    let av1 = |frame, key| video(frame, key, Av1, &payload);
    let jpeg = |frame| host(rdx_guest::encode_jpeg(2, 2, frame, &payload).expect("frame"));
    let offered = |bits, turns: Vec<Vec<Turn>>| {
        [
            vec![Turn::Host(offer(bits))],
            turns.into_iter().flatten().collect(),
        ]
        .concat()
    };
    let on_h264 = |turns: Vec<Vec<Turn>>| offered(H264, [vec![chose(Codec::H264)], turns].concat());
    let header = |bytes: Vec<u8>| vec![Turn::Host(bytes)];
    let older = || host(vec![jpeg_header(2, 2, 4), chunk(0, &payload[..4])]);
    // (name, the turns, the last frame they open to as its number, whether it is a key frame,
    // its codec and its bytes, or none for a refusal)
    type Case<'a> = (
        &'a str,
        Vec<Turn>,
        Option<(u32, bool, VideoCodec, &'a [u8])>,
    );
    let cases: Vec<Case> = vec![
        (
            "a key frame",
            on_h264(vec![h264(1, true)]),
            Some((1, true, Avc, &payload)),
        ),
        (
            "a frame of several messages after a key frame",
            on_h264(vec![h264(1, true), video(2, false, Avc, &large)]),
            Some((2, false, Avc, &large)),
        ),
        (
            "after a JPEG frame",
            on_h264(vec![jpeg(1), h264(2, true)]),
            Some((2, true, Avc, &payload)),
        ),
        (
            "a JPEG frame between two",
            on_h264(vec![h264(1, true), jpeg(2), h264(3, false)]),
            Some((3, false, Avc, &payload)),
        ),
        (
            "HEVC offered and chosen",
            offered(H264 | HEVC, vec![chose(Codec::Hevc), hevc(1, true)]),
            Some((1, true, Hevc, &payload)),
        ),
        (
            "AV1 offered and chosen",
            offered(H264 | HEVC | AV1, vec![chose(Codec::Av1), av1(1, true)]),
            Some((1, true, Av1, &payload)),
        ),
        (
            "AV1 chosen but not offered",
            offered(H264 | HEVC, vec![chose(Codec::Av1), av1(1, true)]),
            None,
        ),
        (
            "the old codec on its way after a new choice, then the new from a key frame",
            offered(
                H264 | HEVC,
                vec![
                    chose(Codec::H264),
                    h264(1, true),
                    chose(Codec::Hevc),
                    h264(2, false),
                    hevc(3, true),
                ],
            ),
            Some((3, true, Hevc, &payload)),
        ),
        (
            "the stream's codec on its way after a choice of JPEG",
            on_h264(vec![h264(1, true), chose(Codec::Jpeg), h264(2, false)]),
            Some((2, false, Avc, &payload)),
        ),
        (
            "the stream's codec chosen again after JPEG",
            on_h264(vec![
                h264(1, true),
                chose(Codec::Jpeg),
                jpeg(2),
                chose(Codec::H264),
                h264(3, false),
            ]),
            Some((3, false, Avc, &payload)),
        ),
        (
            "a key frame answering a choice the page made another after",
            offered(
                H264 | HEVC,
                vec![chose(Codec::Hevc), chose(Codec::H264), hevc(1, true)],
            ),
            Some((1, true, Hevc, &payload)),
        ),
        (
            "a key frame answering a choice the page chose JPEG after",
            offered(
                H264 | HEVC,
                vec![chose(Codec::Hevc), chose(Codec::Jpeg), hevc(1, true)],
            ),
            Some((1, true, Hevc, &payload)),
        ),
        (
            "then a key frame answering the later choice",
            offered(
                H264 | HEVC,
                vec![
                    chose(Codec::Hevc),
                    chose(Codec::H264),
                    hevc(1, true),
                    h264(2, true),
                ],
            ),
            Some((2, true, Avc, &payload)),
        ),
        (
            "the old codec chosen again after the new one began, from a key frame",
            offered(
                H264 | HEVC,
                vec![
                    chose(Codec::H264),
                    h264(1, true),
                    chose(Codec::Hevc),
                    hevc(2, true),
                    chose(Codec::H264),
                    h264(3, true),
                ],
            ),
            Some((3, true, Avc, &payload)),
        ),
        (
            "before an offer",
            [chose(Codec::H264), h264(1, true)].concat(),
            None,
        ),
        ("never chosen", offered(H264, vec![h264(1, true)]), None),
        (
            "JPEG chosen",
            offered(H264, vec![chose(Codec::Jpeg), h264(1, true)]),
            None,
        ),
        (
            "a first frame that is not a key frame",
            on_h264(vec![h264(1, false)]),
            None,
        ),
        (
            "a codec not offered, though chosen",
            offered(H264, vec![chose(Codec::Hevc), hevc(1, true)]),
            None,
        ),
        (
            "a codec offered but not chosen",
            offered(H264 | HEVC, vec![chose(Codec::H264), hevc(1, true)]),
            None,
        ),
        (
            "a new codec that starts without a key frame",
            offered(
                H264 | HEVC,
                vec![
                    chose(Codec::H264),
                    h264(1, true),
                    chose(Codec::Hevc),
                    hevc(2, false),
                ],
            ),
            None,
        ),
        (
            "the old codec after the new one began",
            offered(
                H264 | HEVC,
                vec![
                    chose(Codec::H264),
                    h264(1, true),
                    chose(Codec::Hevc),
                    hevc(2, true),
                    h264(3, false),
                ],
            ),
            None,
        ),
        (
            "the old codec as a key frame after the new one began",
            offered(
                H264 | HEVC,
                vec![
                    chose(Codec::H264),
                    h264(1, true),
                    chose(Codec::Hevc),
                    hevc(2, true),
                    h264(3, true),
                ],
            ),
            None,
        ),
        (
            "the old codec chosen again after the new one began, without a key frame",
            offered(
                H264 | HEVC,
                vec![
                    chose(Codec::H264),
                    h264(1, true),
                    chose(Codec::Hevc),
                    hevc(2, true),
                    chose(Codec::H264),
                    h264(3, false),
                ],
            ),
            None,
        ),
        (
            "an earlier choice's key frame after the later choice's began a stream",
            offered(
                H264 | HEVC,
                vec![
                    chose(Codec::Hevc),
                    chose(Codec::H264),
                    h264(1, true),
                    hevc(2, true),
                ],
            ),
            None,
        ),
        (
            "another codec after a choice of JPEG",
            offered(
                H264 | HEVC,
                vec![
                    chose(Codec::H264),
                    h264(1, true),
                    chose(Codec::Jpeg),
                    hevc(2, true),
                ],
            ),
            None,
        ),
        ("a first frame past 1", on_h264(vec![h264(2, true)]), None),
        (
            "a number that skips one",
            on_h264(vec![jpeg(1), h264(3, true)]),
            None,
        ),
        (
            "after an older host's frame",
            on_h264(vec![older(), h264(1, true)]),
            None,
        ),
        (
            "declared empty",
            on_h264(vec![header(video_header(0, 1, 1, H264))]),
            None,
        ),
        (
            "declared too large",
            on_h264(vec![header(video_header(max + 1, 1, 1, H264))]),
            None,
        ),
        (
            "a flag not known",
            on_h264(vec![header(video_header(8, 1, 0b11, H264))]),
            None,
        ),
        (
            "the codec byte of JPEG",
            on_h264(vec![header(video_header(8, 1, 1, 0))]),
            None,
        ),
        (
            "a codec byte not known",
            on_h264(vec![header(video_header(8, 1, 1, 4))]),
            None,
        ),
        (
            "a header a byte short",
            on_h264(vec![header(video_header(8, 1, 1, H264)[..14].to_vec())]),
            None,
        ),
        (
            "a header a byte long",
            on_h264(vec![header(
                [&video_header(8, 1, 1, H264)[..], &[0]].concat(),
            )]),
            None,
        ),
        (
            "no width",
            on_h264(vec![header({
                let mut header = video_header(8, 1, 1, H264);
                header[1..3].copy_from_slice(&[0, 0]);
                header
            })]),
            None,
        ),
    ];
    for (name, turns, expected) in cases {
        match (read(turns), expected) {
            (Ok(Some(Media::Video(video))), Some((frame, key, codec, bytes))) => {
                assert_eq!((video.width, video.height), (2, 2), "{name}");
                assert_eq!(
                    (video.frame, video.key, video.codec),
                    (frame, key, codec),
                    "{name}"
                );
                assert_eq!(video.bytes, bytes, "{name}");
            }
            (Err(HandshakeError::Malformed), None) => {}
            (other, _) => panic!("{name}: {other:?}"),
        }
    }
    assert_eq!(
        rdx_guest::encode_video(2, 2, 1, true, Hevc, &payload).expect("frame")[0],
        video_header(8, 1, 1, HEVC),
        "the header a host frames"
    );
    assert_eq!(
        rdx_guest::encode_video(2, 2, 1, true, Av1, &payload).expect("frame")[0],
        video_header(8, 1, 1, 3),
        "AV1's codec byte is 3, its Direct codec id"
    );
    for (name, framed) in [
        (
            "frame 0",
            rdx_guest::encode_video(2, 2, 0, true, Avc, &payload),
        ),
        ("empty", rdx_guest::encode_video(2, 2, 1, true, Avc, &[])),
        (
            "too large",
            rdx_guest::encode_video(2, 2, 1, true, Avc, &vec![0; rdx_guest::MAX_VIDEO + 1]),
        ),
        (
            "no height",
            rdx_guest::encode_video(2, 0, 1, true, Avc, &payload),
        ),
    ] {
        assert!(framed.is_err(), "a host frames no video frame {name}");
    }
}

/// A guest chooses a codec in exactly two bytes: tag 9 and 0 for JPEG, 1 for H.264, 2 for
/// HEVC or 3 for AV1. A host reads no other codec and no other length as a choice, and a page takes none from
/// its host.
#[test]
fn a_choice_is_tag_9_and_a_known_codec() {
    for (codec, byte) in [
        (Codec::Jpeg, 0),
        (Codec::H264, 1),
        (Codec::Hevc, 2),
        (Codec::Av1, 3),
    ] {
        let choice = encode(&Media::Choose(codec)).expect("a choice");
        assert_eq!(choice, [9, byte]);
        assert_eq!(decode(&choice).expect("a choice"), Media::Choose(codec));
    }
    for (name, bytes) in [
        ("a codec not known", vec![9, 4]),
        ("a byte short", vec![9]),
        ("a byte long", vec![9, 1, 0]),
        ("an offer", offer(H264)),
    ] {
        assert!(
            matches!(decode(&bytes), Err(HandshakeError::Malformed)),
            "{name}"
        );
    }
    let mut reader = FrameReader::default();
    assert!(matches!(
        accept(&mut reader, &offer(H264)),
        Ok(Some(Media::Offer(H264)))
    ));
    assert!(matches!(
        accept(&mut reader, &[9, 1]),
        Err(HandshakeError::Malformed)
    ));
    assert!(Codec::H264.is_offered(H264) && !Codec::H264.is_offered(HEVC));
    assert!(Codec::Hevc.is_offered(HEVC) && !Codec::Hevc.is_offered(H264 | SOUND));
    assert!(Codec::Av1.is_offered(AV1) && !Codec::Av1.is_offered(H264 | HEVC | SOUND));
    assert!(Codec::Jpeg.is_offered(SOUND), "JPEG needs no offer");
}

/// A guest chooses AV1, then HEVC, then H.264, of what its host offered and it decodes, and JPEG
/// when they share none, as a Direct session's host chooses (`rdx_direct_media::choose_codec`).
#[test]
fn a_guest_chooses_av1_then_hevc_then_h264_then_jpeg() {
    // (offered, decoded, chosen)
    let cases = [
        (H264 | HEVC | AV1, H264 | HEVC | AV1, Codec::Av1),
        (AV1 | SOUND, AV1, Codec::Av1),
        (H264 | HEVC | AV1, H264 | HEVC, Codec::Hevc),
        (H264 | HEVC, H264 | HEVC | AV1, Codec::Hevc),
        (H264 | AV1, H264 | HEVC, Codec::H264),
        (AV1, H264 | HEVC, Codec::Jpeg),
        (H264 | HEVC, H264 | HEVC, Codec::Hevc),
        (H264 | HEVC | SOUND, HEVC, Codec::Hevc),
        (H264, H264 | HEVC, Codec::H264),
        (H264 | HEVC, H264, Codec::H264),
        (HEVC, H264, Codec::Jpeg),
        (SOUND, H264 | HEVC, Codec::Jpeg),
        (H264 | HEVC, 0, Codec::Jpeg),
    ];
    for (offered, decoded, chosen) in cases {
        assert_eq!(
            rdx_guest::choose_codec(offered, decoded),
            chosen,
            "offered {offered:#x}, decoded {decoded:#x}"
        );
    }
}

/// A sound packet (tag 11) as its fields lay it out: seq, capture time, codec, flags, length and
/// the Opus bytes.
fn sound_message(seq: u32, codec: u8, flags: u8, len: u16, opus: &[u8]) -> Vec<u8> {
    let mut message = vec![11];
    message.extend_from_slice(&seq.to_be_bytes());
    message.extend_from_slice(&7_000u64.to_be_bytes());
    message.extend_from_slice(&[codec, flags]);
    message.extend_from_slice(&len.to_be_bytes());
    message.extend_from_slice(opus);
    message
}

fn sound(seq: u32) -> Sound {
    Sound {
        seq,
        capture_us: 7_000,
        reset: false,
        pause: false,
        opus: vec![0xfc, 1, 2],
    }
}

/// A host sends sound (tag 11) in one message each, to a guest that it offered sound and that
/// said it listens (tag 12), and never otherwise; seq only rises, and a packet may come between
/// the chunks of a frame. A codec, a flag or a length the page does not know is refused, and so
/// is a packet of the wrong length.
#[test]
fn sound_is_read_only_after_an_offer_of_it_and_the_page_listening() {
    let framed = |seq| rdx_guest::encode_sound(&sound(seq)).expect("a packet");
    assert_eq!(
        framed(4),
        sound_message(4, 1, 0, 3, &[0xfc, 1, 2]),
        "the bytes a host frames"
    );
    let listening = |bits, messages: Vec<Vec<u8>>| {
        [
            vec![Turn::Host(offer(bits)), Turn::Page(Media::Listen)],
            host(messages),
        ]
        .concat()
    };
    let payload = vec![0xff, 0xd8, 0xff, 0xd9, 1, 2];
    let jpeg = rdx_guest::encode_jpeg(2, 2, 1, &payload).expect("frame");
    let largest = vec![0x55; rdx_guest::MAX_SOUND];
    let max = u16::try_from(rdx_guest::MAX_SOUND).expect("a u16");
    let past_largest = [largest.clone(), vec![0]].concat();
    let one = |codec, flags| sound_message(1, codec, flags, 1, &[1]);
    // (name, the turns, the seq of the last packet they open to, or none for a refusal)
    let cases: Vec<(&str, Vec<Turn>, Option<u32>)> = vec![
        ("one packet", listening(SOUND, vec![framed(0)]), Some(0)),
        (
            "seq rising with gaps",
            listening(SOUND, vec![framed(5), framed(9)]),
            Some(9),
        ),
        (
            "the largest Opus frame",
            listening(SOUND, vec![sound_message(1, 1, 0, max, &largest)]),
            Some(1),
        ),
        (
            "between a frame's header and its chunks",
            listening(SOUND | H264, vec![jpeg[0].clone(), framed(1)]),
            Some(1),
        ),
        (
            "before an offer",
            [vec![Turn::Page(Media::Listen)], host(vec![framed(0)])].concat(),
            None,
        ),
        (
            "an offer without sound",
            listening(H264, vec![framed(0)]),
            None,
        ),
        (
            "the page never listened",
            host(vec![offer(SOUND), framed(0)]),
            None,
        ),
        (
            "the same seq again",
            listening(SOUND, vec![framed(3), framed(3)]),
            None,
        ),
        (
            "seq going back",
            listening(SOUND, vec![framed(3), framed(2)]),
            None,
        ),
        ("codec 0", listening(SOUND, vec![one(0, 0)]), None),
        ("codec 2", listening(SOUND, vec![one(2, 0)]), None),
        ("a flag not known", listening(SOUND, vec![one(1, 4)]), None),
        (
            "no Opus bytes",
            listening(SOUND, vec![sound_message(1, 1, 0, 0, &[])]),
            None,
        ),
        (
            "past the largest Opus frame",
            listening(SOUND, vec![sound_message(1, 1, 0, max + 1, &past_largest)]),
            None,
        ),
        (
            "a byte short",
            listening(SOUND, vec![sound_message(1, 1, 0, 3, &[1, 2])]),
            None,
        ),
        (
            "a byte long",
            listening(SOUND, vec![sound_message(1, 1, 0, 3, &[1, 2, 3, 4])]),
            None,
        ),
        (
            "a header cut short",
            listening(SOUND, vec![one(1, 0)[..16].to_vec()]),
            None,
        ),
    ];
    for (name, turns, expected) in cases {
        match (read(turns), expected) {
            (Ok(Some(Media::Sound(opened))), Some(seq)) => {
                assert_eq!(opened.seq, seq, "{name}")
            }
            (Err(HandshakeError::Malformed), None) => {}
            (other, _) => panic!("{name}: {other:?}"),
        }
    }
    let around = listening(
        SOUND | H264,
        vec![jpeg[0].clone(), framed(1), jpeg[1].clone()],
    );
    assert!(
        matches!(read(around), Ok(Some(Media::Jpeg(_)))),
        "a frame with sound between its chunks still opens"
    );
    let flagged = Sound {
        reset: true,
        pause: true,
        ..sound(2)
    };
    let packet = rdx_guest::encode_sound(&flagged).expect("a packet");
    assert_eq!(packet[14], 0b11, "RESET and PAUSE");
    let opened = read(listening(SOUND, vec![packet])).expect("read");
    assert_eq!(opened, Some(Media::Sound(flagged)), "read back whole");
    for (name, refused) in [
        (
            "no Opus bytes",
            Sound {
                opus: Vec::new(),
                ..sound(1)
            },
        ),
        (
            "past the largest Opus frame",
            Sound {
                opus: past_largest.clone(),
                ..sound(1)
            },
        ),
    ] {
        assert!(
            rdx_guest::encode_sound(&refused).is_err(),
            "a host frames no packet with {name}"
        );
    }
}

/// A guest says it listens in exactly one byte, tag 12. A host reads nothing else as one, and a
/// page takes none from its host.
#[test]
fn a_listen_is_tag_12_alone() {
    let listen = encode(&Media::Listen).expect("a listen");
    assert_eq!(listen, [12]);
    assert_eq!(decode(&listen).expect("a listen"), Media::Listen);
    assert!(matches!(decode(&[12, 0]), Err(HandshakeError::Malformed)));
    let mut reader = FrameReader::default();
    accept(&mut reader, &offer(SOUND)).expect("an offer");
    assert!(matches!(
        accept(&mut reader, &listen),
        Err(HandshakeError::Malformed)
    ));
}

/// A guest's key is exactly four bytes: tag 20, the HID usage big-endian and the transition, 0
/// up, 1 down, 2 repeat, as RDXI's key body carries it. A host reads no other length, no usage
/// RDXI refuses and no other transition as a key, and a page takes none from its host.
#[test]
fn a_key_is_tag_20_a_usage_and_a_transition() {
    let usage = |value| PhysicalKey::new(value).expect("a usage RDXI carries");
    for (key, transition, byte) in [
        (usage(0x04), KeyTransition::Up, 0),
        (usage(0x52), KeyTransition::Down, 1),
        (usage(0xe7), KeyTransition::Repeat, 2),
    ] {
        let sent = Media::Key(Key { key, transition });
        let bytes = encode(&sent).expect("a key");
        let [high, low] = key.usage().to_be_bytes();
        assert_eq!(bytes, [20, high, low, byte]);
        assert_eq!(decode(&bytes).expect("a key"), sent);
    }
    for (name, bytes) in [
        ("a byte short", vec![20, 0, 0x04]),
        ("a byte long", vec![20, 0, 0x04, 1, 0]),
        ("a usage RDXI refuses", vec![20, 0, 0x03, 1]),
        ("a usage past the keys", vec![20, 0, 0xe8, 1]),
        ("a usage above a byte", vec![20, 1, 0x04, 1]),
        ("transition 3", vec![20, 0, 0x04, 3]),
    ] {
        assert!(
            matches!(decode(&bytes), Err(HandshakeError::Malformed)),
            "{name}"
        );
    }
    let mut reader = FrameReader::default();
    accept(&mut reader, &offer(OFFERS_KEYS)).expect("an offer");
    assert!(matches!(
        accept(&mut reader, &[20, 0, 0x04, 1]),
        Err(HandshakeError::Malformed)
    ));
}

/// Seals `message` on the host's channel and hands it to the page.
fn page_take(
    page: &mut PageSession,
    channel: &mut rdx_guest::Channel,
    message: &[u8],
) -> Result<PageStep, HandshakeError> {
    let sealed = channel.seal(message).expect("sealed");
    page.take(&sealed)
}

#[test]
fn receive_progress_uses_versioned_exact_length_guest_messages() {
    for (media, bytes) in [
        (Media::ReceiveProgressEnabled, vec![15, 1]),
        (
            Media::ReceiveProgress(ReceiveProgress {
                frame: 258,
                received: 65_536,
            }),
            vec![16, 1, 0, 0, 1, 2, 0, 1, 0, 0],
        ),
    ] {
        assert_eq!(encode(&media).unwrap(), bytes);
        assert_eq!(decode(&bytes), Ok(media));
        assert_eq!(
            accept(&mut FrameReader::default(), &bytes),
            Err(HandshakeError::Malformed)
        );
        let mut too_long = bytes.clone();
        too_long.push(0);
        let mut version = bytes.clone();
        version[1] = 2;
        for malformed in [&bytes[..bytes.len() - 1], &too_long, &version] {
            assert_eq!(decode(malformed), Err(HandshakeError::Malformed));
        }
    }
    for progress in [
        ReceiveProgress {
            frame: 0,
            received: 1,
        },
        ReceiveProgress {
            frame: 1,
            received: 0,
        },
    ] {
        assert_eq!(
            encode(&Media::ReceiveProgress(progress)),
            Err(HandshakeError::Malformed)
        );
        let bytes = [
            &[16, 1][..],
            &progress.frame.to_be_bytes(),
            &progress.received.to_be_bytes(),
        ]
        .concat();
        assert_eq!(decode(&bytes), Err(HandshakeError::Malformed));
    }
}

#[test]
fn receive_feedback_is_negotiated_coalesced_and_sealed_in_writer_order() {
    for capability in [OFFERS_QUALITY, OFFERS_RECEIVE_PROGRESS] {
        let (mut page, mut host) = open_page();
        page_take(&mut page, &mut host, &offer(capability | SOUND)).unwrap();
        let enabled = capability == OFFERS_RECEIVE_PROGRESS;
        assert_eq!(page.feedback_pending(), enabled);
        let listen = page.seal(&Media::Listen).unwrap();
        assert_eq!(decode(&host.open(&listen).unwrap()), Ok(Media::Listen));
        assert!(matches!(
            page_take(&mut page, &mut host, &numbered_header(6, 1)),
            Ok(PageStep::Pending)
        ));
        for (offset, received) in [(0, 2), (2, 4)] {
            let PageStep::Receiving(progress) =
                page_take(&mut page, &mut host, &chunk(offset, &[1, 2])).unwrap()
            else {
                panic!("a contiguous partial payload is progress");
            };
            assert_eq!(
                (
                    progress.frame(),
                    progress.received_bytes(),
                    progress.total_bytes()
                ),
                (Some(1), received, 6)
            );
        }
        let pointer = Media::Pointer(Pointer {
            x: 3,
            y: 4,
            down: false,
        });
        let sealed = page.seal(&pointer).unwrap();
        assert_eq!(decode(&host.open(&sealed).unwrap()), Ok(pointer));
        if enabled {
            let enable = page.take_feedback().unwrap().unwrap();
            assert_eq!(
                decode(&host.open(&enable).unwrap()),
                Ok(Media::ReceiveProgressEnabled)
            );
            let receipt = page.take_feedback().unwrap().unwrap();
            assert_eq!(
                decode(&host.open(&receipt).unwrap()),
                Ok(Media::ReceiveProgress(ReceiveProgress {
                    frame: 1,
                    received: 4
                }))
            );
        }
        assert_eq!(page.take_feedback().unwrap(), None);
        let packet = rdx_guest::encode_sound(&sound(0)).unwrap();
        assert!(matches!(
            page_take(&mut page, &mut host, &packet),
            Ok(PageStep::Media(Media::Sound(_)))
        ));
        assert!(!page.feedback_pending(), "sound earns no frame progress");
        assert!(matches!(
            page_take(&mut page, &mut host, &chunk(4, &[3, 4])),
            Ok(PageStep::Media(Media::Jpeg(_)))
        ));
        assert_eq!(page.feedback_pending(), enabled);
        if enabled {
            let receipt = page.take_feedback().unwrap().unwrap();
            assert_eq!(
                decode(&host.open(&receipt).unwrap()),
                Ok(Media::ReceiveProgress(ReceiveProgress {
                    frame: 1,
                    received: 6
                }))
            );
        }
        let shown = page.seal(&Media::Shown(1)).unwrap();
        assert_eq!(decode(&host.open(&shown).unwrap()), Ok(Media::Shown(1)));
        page_take(&mut page, &mut host, &numbered_header(2, 2)).unwrap();
        assert!(!page.feedback_pending(), "a header is not payload progress");
        page_take(&mut page, &mut host, &chunk(0, &[1, 2])).unwrap();
        let shown = page.seal(&Media::Shown(2)).unwrap();
        assert_eq!(decode(&host.open(&shown).unwrap()), Ok(Media::Shown(2)));
        assert!(
            !page.feedback_pending(),
            "Shown removes an obsolete unsealed receipt"
        );
        assert_eq!(page.take_feedback().unwrap(), None);
    }
}

#[test]
fn invalid_or_unauthenticated_chunks_never_advance_receive_feedback() {
    for (name, bytes, corrupt) in [
        ("repeated offset", chunk(0, &[3]), false),
        ("gap", chunk(3, &[3]), false),
        ("empty payload", chunk(2, &[]), false),
        ("past frame", chunk(2, &[3, 4, 5]), false),
        ("damaged Noise message", chunk(2, &[3]), true),
    ] {
        let (mut page, mut host) = open_page();
        page_take(&mut page, &mut host, &offer(OFFERS_RECEIVE_PROGRESS)).unwrap();
        let enabled = page.take_feedback().unwrap().unwrap();
        host.open(&enabled).unwrap();
        page_take(&mut page, &mut host, &numbered_header(4, 1)).unwrap();
        page_take(&mut page, &mut host, &chunk(0, &[1, 2])).unwrap();
        let receipt = page.take_feedback().unwrap().unwrap();
        assert_eq!(
            decode(&host.open(&receipt).unwrap()),
            Ok(Media::ReceiveProgress(ReceiveProgress {
                frame: 1,
                received: 2
            }))
        );
        let mut sealed = host.seal(&bytes).unwrap();
        if corrupt {
            sealed[0] ^= 1;
        }
        assert!(page.take(&sealed).is_err(), "{name}");
        assert!(!page.feedback_pending(), "{name}");
        assert_eq!(page.take_feedback().unwrap(), None, "{name}");
    }
}

/// What a page seals is what its reader is told: a page that chose H.264 and listens reads its
/// host's H.264 key frame and sound, with nobody telling the reader anything else.
#[test]
fn a_page_session_tells_its_reader_what_it_sealed() {
    let link = GuestLink::mint().expect("random source");
    let (mut page, hello) = PageSession::start(
        link.id().text().as_bytes(),
        link.fragment().as_bytes(),
        GuestRequest::new(false),
    )
    .expect("a page");
    let hello_from_host = HostHello {
        instance: instance(),
        session: [3; 32],
    };
    let (answering, reply) = Hello::read(&hello)
        .expect("a hello")
        .answer(&judged(&link), &hello_from_host)
        .expect("answered");
    let Ok(PageStep::Send(proof)) = page.take(&reply) else {
        panic!("the page sends its proof");
    };
    let (mut channel, _) = answering.confirm(&proof).expect("confirmed");
    let answer = GuestAnswer::Accepted { input: false }.bytes();
    page_take(&mut page, &mut channel, &answer).expect("the answer");
    assert!(matches!(
        page_take(&mut page, &mut channel, &offer(H264 | SOUND)),
        Ok(PageStep::Media(Media::Offer(_)))
    ));
    for media in [Media::Choose(Codec::H264), Media::Listen] {
        let sealed = page.seal(&media).expect("sealed");
        let opened = channel.open(&sealed).expect("opens");
        assert_eq!(decode(&opened).expect("reads"), media);
    }
    let key = rdx_guest::encode_video(2, 2, 1, true, VideoCodec::H264, &[0, 0, 0, 1, 0x65])
        .expect("frame");
    let mut last = None;
    for message in key {
        last = Some(page_take(&mut page, &mut channel, &message).expect("a frame"));
    }
    assert!(matches!(last, Some(PageStep::Media(Media::Video(_)))));
    let packet = rdx_guest::encode_sound(&sound(0)).expect("a packet");
    assert!(matches!(
        page_take(&mut page, &mut channel, &packet),
        Ok(PageStep::Media(Media::Sound(_)))
    ));
}

/// A Web Connect page dials with the keys its grant names, reads the host's web answer as a guest
/// link's page does, and a host holding any other key cannot read its first message.
#[test]
fn a_web_page_session_opens_with_the_grant_s_keys_and_no_other() {
    let (page_private, page_public) = rdx_guest::web_keypair().expect("random source");
    let (host_private, host_public) = rdx_guest::web_keypair().expect("random source");
    let grant = [7u8; 206];
    let (mut page, message1) = PageSession::start_web(
        rdx_guest::WebKeys {
            own_private: &page_private,
            peer_public: &host_public,
            psk: &rdx_guest::NO_PASSWORD,
            grant: &grant,
        },
        GuestRequest::new(true),
    )
    .expect("message 1");
    let hello = HostHello {
        instance: instance(),
        session: [9; 32],
    };
    let (stranger, _) = rdx_guest::web_keypair().expect("random source");
    let other = rdx_guest::WebKeys {
        own_private: &stranger,
        peer_public: &page_public,
        psk: &rdx_guest::NO_PASSWORD,
        grant: &grant,
    };
    assert!(rdx_guest::answer_web(&message1, other, &hello).is_err());
    let host_keys = rdx_guest::WebKeys {
        own_private: &host_private,
        peer_public: &page_public,
        psk: &rdx_guest::NO_PASSWORD,
        grant: &grant,
    };
    let (answering, message2) =
        rdx_guest::answer_web(&message1, host_keys, &hello).expect("message 2");
    let PageStep::Send(proof) = page.take(&message2).expect("message 2 opens") else {
        panic!("the page answers message 2 with message 3");
    };
    let (mut host, asked) = answering.confirm(&proof).expect("message 3");
    assert!(asked.input);
    let answer = GuestAnswer::settle(rdx_guest::Control::Input, asked);
    let sealed = host.seal(&answer.bytes()).expect("answer");
    let PageStep::Answer(seen) = page.take(&sealed).expect("answer opens") else {
        panic!("the page reads the host answer before any frame");
    };
    assert_eq!(seen, GuestAnswer::Accepted { input: true });
}

/// Tags 26 (`P2pConsent`) and 27 (`P2pCandidates`) enforce exact wire layout, address bounds, and
/// `HOST_CAP_DIRECT_P2P` gating so older hosts never receive P2P frames.
#[test]
fn p2p_consent_and_candidates_enforce_wire_bounds_and_capability_gating() {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

    use rdx_guest::{
        P2pCandidate, P2pCandidateKind, P2pCandidates, P2pConsent, HOST_CAP_DIRECT_P2P,
        HOST_CAP_VIEWPORT, MAX_P2P_CANDIDATES,
    };

    // Tag 26: exact 2-byte layout and reserved bit rejection.
    for (allow, can_probe, expected_flags) in [
        (false, false, 0x00),
        (true, false, 0x01),
        (false, true, 0x02),
        (true, true, 0x03),
    ] {
        let consent = P2pConsent { allow, can_probe };
        let wire = encode(&Media::P2pConsent(consent)).expect("encode consent");
        assert_eq!(wire, vec![26, expected_flags]);
        assert_eq!(decode(&wire).expect("decode"), Media::P2pConsent(consent));
        let mut reader = FrameReader::default();
        assert_eq!(
            accept(&mut reader, &wire).expect("accept"),
            Some(Media::P2pConsent(consent))
        );
    }
    for bad in [
        vec![26],
        vec![26, 0x04],
        vec![26, 0x80],
        vec![26, 0x01, 0x00],
    ] {
        assert_eq!(decode(&bad), Err(HandshakeError::Malformed), "{bad:?}");
        let mut reader = FrameReader::default();
        assert_eq!(
            accept(&mut reader, &bad),
            Err(HandshakeError::Malformed),
            "{bad:?}"
        );
    }

    // Tag 27: valid IPv4 + IPv6 candidates and empty list round-trip on both decode & accept.
    let valid_list = P2pCandidates {
        attempt_id: 2,
        candidates: vec![
            P2pCandidate {
                kind: P2pCandidateKind::HostLan,
                addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)), 50_000),
            },
            P2pCandidate {
                kind: P2pCandidateKind::Reflexive,
                addr: SocketAddr::new(
                    IpAddr::V6(Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 1)),
                    50_001,
                ),
            },
        ],
    };
    let wire = encode(&Media::P2pCandidates(valid_list.clone())).expect("encode candidates");
    assert_eq!(&wire[..4], &[27, 1, 2, 2]);
    assert_eq!(
        decode(&wire).expect("decode"),
        Media::P2pCandidates(valid_list.clone())
    );
    let mut reader = FrameReader::default();
    assert_eq!(
        accept(&mut reader, &wire).expect("accept"),
        Some(Media::P2pCandidates(valid_list))
    );

    let empty = P2pCandidates {
        attempt_id: 0,
        candidates: Vec::new(),
    };
    let empty_wire = encode(&Media::P2pCandidates(empty.clone())).expect("empty candidates");
    assert_eq!(empty_wire, vec![27, 1, 0, 0]);
    assert_eq!(
        decode(&empty_wire).expect("decode"),
        Media::P2pCandidates(empty)
    );

    // Over-limit count and invalid addresses rejected on both encode and decode.
    let too_many = P2pCandidates {
        attempt_id: 0,
        candidates: (0..=MAX_P2P_CANDIDATES)
            .map(|i| P2pCandidate {
                kind: P2pCandidateKind::HostLan,
                addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1 + i as u8)), 5000),
            })
            .collect(),
    };
    assert_eq!(
        encode(&Media::P2pCandidates(too_many)),
        Err(HandshakeError::Malformed)
    );

    for bad_addr in [
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), 0),
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 5000),
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(224, 0, 0, 1)), 5000),
        SocketAddr::new(IpAddr::V4(Ipv4Addr::BROADCAST), 5000),
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(169, 254, 1, 1)), 5000),
        SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 5000),
        SocketAddr::new(IpAddr::V6(Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1)), 5000),
        SocketAddr::new(IpAddr::V6(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1)), 5000),
        SocketAddr::new(
            IpAddr::V6(Ipv4Addr::new(192, 0, 2, 1).to_ipv6_mapped()),
            5000,
        ),
    ] {
        let bad_list = P2pCandidates {
            attempt_id: 0,
            candidates: vec![P2pCandidate {
                kind: P2pCandidateKind::HostLan,
                addr: bad_addr,
            }],
        };
        assert_eq!(
            encode(&Media::P2pCandidates(bad_list)),
            Err(HandshakeError::Malformed),
            "{bad_addr}"
        );
    }

    for bad_wire in [
        vec![27, 2, 0, 0],                                 // wrong version
        vec![27, 1, 0, 9],                                 // count > 8
        vec![27, 1, 0, 0, 0],                              // trailing byte
        vec![27, 1, 0, 1, 3, 4, 192, 0, 2, 1, 0x13, 0x88], // bad kind
        vec![27, 1, 0, 1, 1, 5, 192, 0, 2, 1, 0x13, 0x88], // bad family
        vec![27, 1, 0, 1, 1, 4, 192, 0, 2, 1, 0x00, 0x00], // port 0
        vec![27, 1, 0, 1, 1, 4, 0, 0, 0, 0, 0x13, 0x88],   // unspecified
    ] {
        assert_eq!(
            decode(&bad_wire),
            Err(HandshakeError::Malformed),
            "{bad_wire:?}"
        );
    }

    // PageSession refuses sealing Tag 26/27 or CARRIER_DIRECT_UDP against an older host (caps == 0).
    let open_session = |caps: Option<u16>| {
        let link = GuestLink::mint().expect("random");
        let (mut page, m1) = PageSession::start(
            link.id().text().as_bytes(),
            link.fragment().as_bytes(),
            GuestRequest::new(false),
        )
        .unwrap();
        let host_hello = match caps {
            Some(bits) => HostHello::with_capabilities(instance(), [5; 32], bits),
            None => HostHello {
                instance: instance(),
                session: [5; 32],
            },
        };
        let (answering, m2) = Hello::read(&m1)
            .unwrap()
            .answer(&judged(&link), &host_hello)
            .unwrap();
        let PageStep::Send(m3) = page.take(&m2).unwrap() else {
            panic!("m3");
        };
        let (mut host, _) = answering.confirm(&m3).unwrap();
        let ans = GuestAnswer::Accepted { input: false }.bytes();
        page.take(&host.seal(&ans).unwrap()).unwrap();
        (page, host)
    };

    let (mut old_page, _old_host) = open_session(None);
    assert_eq!(old_page.host_capabilities(), 0);
    assert!(!old_page.host_supports_direct_p2p());
    assert_eq!(
        old_page.seal(&Media::P2pConsent(P2pConsent {
            allow: true,
            can_probe: true,
        })),
        Err(HandshakeError::Failed)
    );
    assert_eq!(
        old_page.seal(&Media::P2pCandidates(P2pCandidates {
            attempt_id: 0,
            candidates: Vec::new(),
        })),
        Err(HandshakeError::Failed)
    );
    assert_eq!(
        old_page.datagram_hello_direct(0, 1148),
        Err(HandshakeError::Failed)
    );

    let (mut new_page, mut new_host) = open_session(Some(HOST_CAP_VIEWPORT | HOST_CAP_DIRECT_P2P));
    assert!(new_page.host_supports_direct_p2p());
    assert_eq!(new_page.binding(), Some(new_host.binding()));
    let consent = P2pConsent {
        allow: true,
        can_probe: true,
    };
    let sealed = new_page
        .seal(&Media::P2pConsent(consent))
        .expect("seal consent");
    assert_eq!(
        decode(&new_host.open(&sealed).unwrap()).unwrap(),
        Media::P2pConsent(consent)
    );
    let reply = new_host
        .seal(&encode(&Media::P2pConsent(consent)).unwrap())
        .unwrap();
    assert!(matches!(
        new_page.take(&reply),
        Ok(PageStep::Media(Media::P2pConsent(seen))) if seen == consent
    ));
}

#[test]
fn larger_adaptive_chunks_round_trip_through_noise_and_advance_receive_progress() {
    let payload: Vec<u8> = (0..100_000).map(|i| (i % 251) as u8).collect();
    for chunk_size in [16_384, 32_768, rdx_guest::MAX_CHUNK_PAYLOAD + 1024] {
        let (mut page, mut host) = open_page();
        let expected_offer = Codec::H264.bit() | OFFERS_RECEIVE_PROGRESS;
        let offer = rdx_guest::encode_offer(expected_offer).unwrap();
        assert!(matches!(
            page.take(&host.seal(&offer).unwrap()).unwrap(),
            PageStep::Media(Media::Offer(bits)) if bits == expected_offer
        ));
        let choose = page.seal(&Media::Choose(Codec::H264)).unwrap();
        assert_eq!(
            rdx_guest::decode(&host.open(&choose).unwrap()).unwrap(),
            Media::Choose(Codec::H264)
        );
        let video_messages = rdx_guest::encode_video_chunked(
            1280,
            720,
            1,
            true,
            VideoCodec::H264,
            &payload,
            chunk_size,
        )
        .expect("chunked video");
        assert!(video_messages
            .iter()
            .all(|msg| msg.len() <= rdx_guest::MAX_CHUNK_PAYLOAD + 5));
        let mut receiving = 0usize;
        let mut decoded_video = None;
        for msg in video_messages {
            let sealed = host.seal(&msg).expect("fits Noise limit");
            match page.take(&sealed).expect("valid video chunk") {
                PageStep::Pending => {}
                PageStep::Receiving(_) => receiving += 1,
                PageStep::Media(Media::Video(video)) => decoded_video = Some(video),
                other => panic!("unexpected step {other:?}"),
            }
        }
        assert!(
            receiving >= 1,
            "video progress steps emitted for {chunk_size}"
        );
        assert_eq!(decoded_video.expect("complete video frame").bytes, payload);

        let jpeg_messages =
            rdx_guest::encode_jpeg_chunked(1280, 720, 2, &payload, chunk_size).expect("jpeg");
        assert!(jpeg_messages
            .iter()
            .all(|msg| msg.len() <= rdx_guest::MAX_CHUNK_PAYLOAD + 5));
        let mut jpeg_receiving = 0usize;
        let mut decoded_jpeg = None;
        for msg in jpeg_messages {
            let sealed = host.seal(&msg).expect("fits Noise limit");
            match page.take(&sealed).expect("valid jpeg chunk") {
                PageStep::Pending => {}
                PageStep::Receiving(_) => jpeg_receiving += 1,
                PageStep::Media(Media::Jpeg(jpeg)) => decoded_jpeg = Some(jpeg),
                other => panic!("unexpected step {other:?}"),
            }
        }
        assert!(
            jpeg_receiving >= 1,
            "jpeg progress steps emitted for {chunk_size}"
        );
        assert_eq!(decoded_jpeg.expect("complete jpeg frame").bytes, payload);
    }
}

fn minimal_png(width: u32, height: u32) -> Vec<u8> {
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.extend_from_slice(&13u32.to_be_bytes());
    png.extend_from_slice(b"IHDR");
    png.extend_from_slice(&width.to_be_bytes());
    png.extend_from_slice(&height.to_be_bytes());
    png.extend_from_slice(&[8, 6, 0, 0, 0]);
    png.extend_from_slice(&[0, 0, 0, 0]); // placeholder CRC
    png
}

/// `OfferExt` travels in a tag-2 sentinel that older viewers decode as an ignored `Pointer`, while
/// newer viewers recognize it after `Offer` and before frame 1 and gate `CursorUpdate` messages
/// (including ones interleaved between video chunks) on `OFFERS_EXT_CURSOR` + `CursorMode::Local`.
#[test]
fn cursor_offer_ext_is_backward_compatible_and_gates_cursor_updates() {
    assert_eq!(encode_offer_ext(0), Err(HandshakeError::Malformed));
    let ext = encode_offer_ext(OFFERS_EXT_CURSOR).expect("valid ext offer");
    assert_eq!(ext, vec![2, b'R', b'D', 0x00, 0x01, 0x00]);
    // Older decoders that do not know OfferExt parse tag 2 as a harmless Pointer.
    assert_eq!(
        decode(&ext),
        Ok(Media::Pointer(Pointer {
            x: OFFER_EXT_MAGIC,
            y: OFFERS_EXT_CURSOR,
            down: false,
        }))
    );

    let keyword_bytes = encode_cursor(&CursorUpdate::Keyword(CursorKeyword::Pointer)).unwrap();
    // Unsolicited cursor update before OfferExt or before CursorMode::Local is rejected.
    let (mut unoffered, mut host0) = open_page();
    page_take(&mut unoffered, &mut host0, &offer(H264)).unwrap();
    assert_eq!(
        page_take(&mut unoffered, &mut host0, &keyword_bytes).unwrap_err(),
        HandshakeError::Malformed
    );

    let (mut unrequested, mut host1) = open_page();
    page_take(&mut unrequested, &mut host1, &offer(H264)).unwrap();
    assert!(matches!(
        page_take(&mut unrequested, &mut host1, &ext),
        Ok(PageStep::Media(Media::OfferExt(OFFERS_EXT_CURSOR)))
    ));
    assert_eq!(
        page_take(&mut unrequested, &mut host1, &keyword_bytes).unwrap_err(),
        HandshakeError::Malformed
    );

    // After OfferExt + CursorMode::Local, cursor updates work even mid-frame between chunks.
    let (mut page, mut host) = open_page();
    page_take(&mut page, &mut host, &offer(H264)).unwrap();
    assert!(matches!(
        page_take(&mut page, &mut host, &ext),
        Ok(PageStep::Media(Media::OfferExt(OFFERS_EXT_CURSOR)))
    ));
    let local = page.seal(&Media::CursorMode(CursorMode::Local)).unwrap();
    assert_eq!(
        decode(&host.open(&local).unwrap()),
        Ok(Media::CursorMode(CursorMode::Local))
    );
    let shape = CursorShape {
        id: 7,
        width: 32,
        height: 32,
        hotspot_x: 4,
        hotspot_y: 5,
        scale: 2,
        png: minimal_png(32, 32),
    };
    let shape_bytes = encode_cursor(&CursorUpdate::Shape(shape.clone())).unwrap();
    let use_bytes = encode_cursor(&CursorUpdate::Use(7)).unwrap();
    let hidden_bytes = encode_cursor(&CursorUpdate::Hidden).unwrap();

    // Start a 2-chunk JPEG frame, interleave all cursor updates between chunk 0 and chunk 1.
    page_take(&mut page, &mut host, &numbered_header(4, 1)).unwrap();
    page_take(&mut page, &mut host, &chunk(0, &[1, 2])).unwrap();
    for (bytes, expected) in [
        (
            &keyword_bytes,
            CursorUpdate::Keyword(CursorKeyword::Pointer),
        ),
        (&shape_bytes, CursorUpdate::Shape(shape)),
        (&use_bytes, CursorUpdate::Use(7)),
        (&hidden_bytes, CursorUpdate::Hidden),
    ] {
        let step = page_take(&mut page, &mut host, bytes).expect("cursor interleaves with chunks");
        assert!(matches!(step, PageStep::Media(Media::Cursor(ref got)) if got == &expected));
    }
    assert!(matches!(
        page_take(&mut page, &mut host, &chunk(2, &[3, 4])),
        Ok(PageStep::Media(Media::Jpeg(_)))
    ));

    // Switching back to Remote keeps accepting in-flight cursor updates without ending the session.
    let remote = page.seal(&Media::CursorMode(CursorMode::Remote)).unwrap();
    assert_eq!(
        decode(&host.open(&remote).unwrap()),
        Ok(Media::CursorMode(CursorMode::Remote))
    );
    assert!(matches!(
        page_take(&mut page, &mut host, &keyword_bytes),
        Ok(PageStep::Media(Media::Cursor(CursorUpdate::Keyword(
            CursorKeyword::Pointer
        ))))
    ));
}

/// Cursor wire tags 29-33 (disjoint from P2P tags 26-28) enforce exact lengths, keyword
/// allowlist, `id != 0`, physical/CSS dimension limits, hotspot bounds, `MAX_CURSOR_PNG_BYTES`,
/// PNG signature, and matching `IHDR`.
#[test]
fn cursor_wire_messages_and_png_ihdr_bounds_are_enforced() {
    assert_eq!(encode_cursor_mode(CursorMode::Remote), vec![29, 0]);
    assert_eq!(encode_cursor_mode(CursorMode::Local), vec![29, 1]);
    assert_eq!(
        encode(&Media::CursorMode(CursorMode::Remote)),
        Ok(vec![29, 0])
    );
    assert_eq!(
        encode(&Media::CursorMode(CursorMode::Local)),
        Ok(vec![29, 1])
    );
    for bad_mode in [&[29][..], &[29, 2][..], &[29, 1, 0][..]] {
        assert_eq!(decode(bad_mode), Err(HandshakeError::Malformed));
    }

    let keywords = [
        (CursorKeyword::Default, 0, "default"),
        (CursorKeyword::Text, 1, "text"),
        (CursorKeyword::Pointer, 2, "pointer"),
        (CursorKeyword::Crosshair, 3, "crosshair"),
        (CursorKeyword::EwResize, 4, "ew-resize"),
        (CursorKeyword::NsResize, 5, "ns-resize"),
        (CursorKeyword::NeswResize, 6, "nesw-resize"),
        (CursorKeyword::NwseResize, 7, "nwse-resize"),
        (CursorKeyword::Move, 8, "move"),
        (CursorKeyword::Grab, 9, "grab"),
        (CursorKeyword::Grabbing, 10, "grabbing"),
        (CursorKeyword::Wait, 11, "wait"),
        (CursorKeyword::Progress, 12, "progress"),
        (CursorKeyword::NotAllowed, 13, "not-allowed"),
        (CursorKeyword::None, 14, "none"),
    ];
    for (kw, byte, css) in keywords {
        assert_eq!(kw.byte(), byte);
        assert_eq!(CursorKeyword::of_byte(byte), Some(kw));
        assert_eq!(kw.css(), css);
        assert_eq!(
            encode_cursor(&CursorUpdate::Keyword(kw)),
            Ok(vec![30, byte])
        );
    }
    assert_eq!(CursorKeyword::of_byte(15), None);
    assert_eq!(
        encode_cursor(&CursorUpdate::Use(0)),
        Err(HandshakeError::Malformed)
    );
    assert_eq!(
        encode_cursor(&CursorUpdate::Use(0x0102_0304)),
        Ok(vec![32, 1, 2, 3, 4])
    );
    assert_eq!(encode_cursor(&CursorUpdate::Hidden), Ok(vec![33]));

    let valid = CursorShape {
        id: 1,
        width: 64,
        height: 64,
        hotspot_x: 0,
        hotspot_y: 63,
        scale: 2,
        png: minimal_png(64, 64),
    };
    assert!(valid.is_valid());
    let encoded_valid = encode_cursor(&CursorUpdate::Shape(valid.clone())).unwrap();
    assert_eq!(encoded_valid[0], 31);

    // Invalid shapes rejected both on encode and on wire decode.
    let mut oversized_png = minimal_png(64, 64);
    oversized_png.resize(MAX_CURSOR_PNG_BYTES + 1, 0);
    let mut bad_sig = minimal_png(64, 64);
    bad_sig[0] = 0;
    let mut bad_chunk = minimal_png(64, 64);
    bad_chunk[12..16].copy_from_slice(b"XXXX");
    let invalid_shapes = [
        CursorShape {
            id: 0,
            ..valid.clone()
        },
        CursorShape {
            scale: 0,
            ..valid.clone()
        },
        CursorShape {
            scale: 5,
            ..valid.clone()
        },
        CursorShape {
            width: 0,
            png: minimal_png(0, 64),
            ..valid.clone()
        },
        CursorShape {
            width: 257,
            png: minimal_png(257, 64),
            ..valid.clone()
        },
        // 200 physical px at scale 1 exceeds 128 CSS px
        CursorShape {
            width: 200,
            scale: 1,
            png: minimal_png(200, 64),
            ..valid.clone()
        },
        CursorShape {
            hotspot_x: 64,
            ..valid.clone()
        },
        CursorShape {
            hotspot_y: 64,
            ..valid.clone()
        },
        CursorShape {
            png: oversized_png,
            ..valid.clone()
        },
        CursorShape {
            png: bad_sig,
            ..valid.clone()
        },
        CursorShape {
            png: bad_chunk,
            ..valid.clone()
        },
        // IHDR dimension mismatch (PNG bomb)
        CursorShape {
            png: minimal_png(256, 256),
            ..valid.clone()
        },
    ];
    for bad in invalid_shapes {
        assert!(!bad.is_valid(), "{bad:?}");
        assert_eq!(
            encode_cursor(&CursorUpdate::Shape(bad)),
            Err(HandshakeError::Malformed)
        );
    }

    // Wire-level corruption checks through FrameReader::accept.
    let mut reader = FrameReader::default();
    accept(&mut reader, &offer(H264)).unwrap();
    accept(&mut reader, &encode_offer_ext(OFFERS_EXT_CURSOR).unwrap()).unwrap();
    reader.said(&Media::CursorMode(CursorMode::Local));
    assert_eq!(
        accept(&mut reader, &encoded_valid),
        Ok(Some(Media::Cursor(CursorUpdate::Shape(valid))))
    );
    let mut bomb = encoded_valid.clone();
    // Corrupt IHDR width inside wire payload to 256 while header says 64.
    bomb[16 + 16..16 + 20].copy_from_slice(&256u32.to_be_bytes());
    let mut bad_hotspot = encoded_valid.clone();
    bad_hotspot[9..11].copy_from_slice(&64u16.to_be_bytes());
    for bad_wire in [
        vec![30, 15],
        vec![30, 0, 0],
        vec![32, 0, 0, 0, 0],
        vec![32, 0, 0, 1],
        vec![33, 0],
        encoded_valid[..encoded_valid.len() - 1].to_vec(),
        bomb,
        bad_hotspot,
    ] {
        assert_eq!(
            accept(&mut reader, &bad_wire),
            Err(HandshakeError::Malformed),
            "{bad_wire:?}"
        );
    }
}
