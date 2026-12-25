//! The datagram lane at its real boundaries: a page's [`PageSession`] and a host's [`HostLane`] over one real Noise
//! session, the lane messages sealed in the stream and the packets handed across as a relay would.

use std::time::{Duration, Instant, SystemTime};

use rdx_guest::datagram::{
    Answer, Fallback, FramePrefix, FromPage, Grounds, Hello, HostEvent, HostLane, Record, Refusal,
    Silence, Silenced, Verdict, COMPACT_PING_LEN, E2E_RTT_PING_INTERVAL, KEEPALIVE, KEY_WAIT,
    PROBE_LIMIT, RETRY_MAX, SILENCE, STORM_KEYS, TAIL_PING_AFTER,
};
use rdx_guest::{
    decode_message, encode_jpeg, encode_offer, encode_sound, encode_video, host, judge,
    ButtonPointer, Buttons, Channel, Codec, Control, Deadline, GuestAnswer, GuestLink,
    GuestMessage, GuestRequest, HandshakeError, HostHello, Key, LaneOutput, LaneStep, LiveLink,
    Media, Now, PageSession, PageStep, Psk, Sound, VideoCodec, HOST_CAP_DATAGRAM_INPUT,
    HOST_CAP_DATAGRAM_NACK, OFFERS_KEYS, OFFERS_POINTER, OFFERS_SOUND,
};
use rdx_input::{KeyTransition, PhysicalKey};

const MS: u64 = 1_000;
const LEAST_RTT: u64 = 40 * MS;

/// A page and a host after the handshake, the host's offer of H.264 and sound, the page's choice and listen.
struct Rig {
    page: PageSession,
    host: Channel,
    lane: HostLane,
    now: u64,
    /// The number the next frame takes in the session's one sequence.
    next_frame: u32,
}

fn session_with_caps(caps: u16) -> (PageSession, Channel) {
    let link = GuestLink::mint().expect("random source");
    let (mut page, message1) = PageSession::start(
        link.id().text().as_bytes(),
        link.fragment().as_bytes(),
        GuestRequest::new(true),
    )
    .expect("the link parses");
    let now = Now {
        mono: Instant::now(),
        wall: SystemTime::now(),
    };
    let hour = Duration::from_secs(3600);
    let deadline = Deadline::new(now.mono + hour, now.wall + hour);
    let judged = judge(
        Some(&LiveLink::new(Psk::of(&link), Control::Input, deadline)),
        now,
    )
    .expect("held");
    let host_hello = if caps == 0 {
        HostHello {
            instance: "ab".repeat(32).parse().expect("64 hex characters"),
            session: [9; 32],
        }
    } else {
        HostHello::with_capabilities(
            "ab".repeat(32).parse().expect("64 hex characters"),
            [9; 32],
            caps,
        )
    };
    let (answering, message2) = host::Hello::read(&message1)
        .expect("message 1")
        .answer(&judged, &host_hello)
        .expect("message 2");
    let PageStep::Send(proof) = page.take(&message2).expect("message 2") else {
        panic!("message 3");
    };
    let (mut host, asked) = answering.confirm(&proof).expect("message 3");
    let answer = GuestAnswer::settle(Control::Input, asked);
    page.take(&host.seal(&answer.bytes()).expect("seal"))
        .expect("the answer");
    (page, host)
}

impl Rig {
    fn new() -> Self {
        Self::with_caps(0)
    }

    fn with_caps(caps: u16) -> Self {
        let (page, host) = session_with_caps(caps);
        let mut rig = Self {
            page,
            host,
            lane: HostLane::default(),
            now: 1_000_000,
            next_frame: 1,
        };
        let offer =
            encode_offer(VideoCodec::H264.bit() | OFFERS_SOUND | OFFERS_KEYS | OFFERS_POINTER)
                .expect("an offer");
        rig.send_page(&offer).expect("the offer");
        for media in [Media::Choose(Codec::H264), Media::Listen] {
            let sealed = rig.page.seal(&media).expect("seal");
            rig.host.open(&sealed).expect("open");
        }
        rig
    }

    fn send_page(&mut self, plain: &[u8]) -> Result<PageStep, HandshakeError> {
        let sealed = self.host.seal(plain).expect("seal");
        self.page.take(&sealed)
    }

    fn send_host(&mut self, sealed: &[u8]) -> Result<GuestMessage, HandshakeError> {
        decode_message(&self.host.open(sealed).expect("open"))
    }

    fn grounds(&self) -> Grounds {
        Grounds {
            is_off: false,
            is_early: false,
            lane_max: Some(1148),
            is_video: true,
            binding: self.host.binding(),
        }
    }

    fn hello(&mut self, attempt: u8) -> Hello {
        let sealed = self
            .page
            .datagram_hello(attempt, 1211, 1148)
            .expect("a HELLO");
        match self.send_host(&sealed).expect("decodes") {
            GuestMessage::Datagram(FromPage::Hello(hello)) => hello,
            other => panic!("{other:?}"),
        }
    }

    /// HELLO and the host's answer to it under `grounds`.
    fn answer_with(&mut self, attempt: u8, grounds: Grounds) -> LaneStep {
        let hello = self.hello(attempt);
        let answered = self.lane.hello(hello, self.now, grounds).expect("answered");
        match self.send_page(&answered.message).expect("the answer") {
            PageStep::Datagram(step) => step,
            other => panic!("{other:?}"),
        }
    }

    fn answer(&mut self, attempt: u8) -> LaneStep {
        let grounds = self.grounds();
        self.answer_with(attempt, grounds)
    }

    fn page_datagram(&mut self, bytes: &[u8]) -> LaneOutput {
        self.page.datagram(&mut bytes.to_vec(), self.now)
    }

    /// One PING and its PONG, 20 ms on.
    fn ping_pong(&mut self) -> HostEvent {
        self.now += 20 * MS;
        let attempt = self.lane.attempt().expect("an attempt");
        let ping = attempt.next_ping(self.now).expect("a PING is due");
        let pong = self.page_datagram(&ping).datagrams.pop().expect("a PONG");
        self.now += 2 * MS;
        let now = self.now;
        self.lane
            .attempt()
            .expect("an attempt")
            .take(&mut pong.clone(), now)
    }

    fn probe(&mut self) {
        for _ in 0..5 {
            assert!(matches!(self.ping_pong(), HostEvent::RoundTrip(_)));
        }
        let now = self.now;
        let verdict = self
            .lane
            .attempt()
            .expect("an attempt")
            .poll(now, Some(LEAST_RTT));
        assert_eq!(verdict, Some(Verdict::Pass));
    }

    fn stream_frame(&mut self, key: bool) -> Result<PageStep, HandshakeError> {
        let frame = self.next_frame;
        self.next_frame += 1;
        let messages = encode_video(64, 48, frame, key, VideoCodec::H264, &[0, 0, 0, 1, 0x65, 9])
            .expect("a frame");
        let mut last = None;
        for message in messages {
            last = Some(self.send_page(&message)?);
        }
        Ok(last.expect("a header and a chunk"))
    }

    /// The SWITCH to datagrams from the next frame, read by the page.
    fn switch(&mut self) -> u32 {
        let from = self.next_frame;
        let now = self.now;
        let message = self
            .lane
            .attempt()
            .expect("an attempt")
            .switch_to_datagrams(from, now)
            .expect("the probe passed");
        let step = self.send_page(&message).expect("the SWITCH");
        assert_eq!(step_of(step), LaneStep::Switched { from });
        let output = self.page.datagram_timer(self.now);
        assert!(output.frames.is_empty());
        from
    }

    /// A frame sealed as datagrams; the shards that `keep` keeps reach the page. What the page gave back.
    fn datagram_frame(&mut self, key: bool, keep: impl Fn(usize) -> bool) -> LaneOutput {
        let frame = self.next_frame;
        self.next_frame += 1;
        let prefix = FramePrefix {
            width: 64,
            height: 48,
            codec: VideoCodec::H264,
            key,
            capture_us: 7,
        };
        let unit = vec![frame as u8; 3000];
        let now = self.now;
        let attempt = self.lane.attempt().expect("an attempt");
        let mut shards = attempt
            .frame(frame, prefix, &unit, now)
            .expect("on datagrams");
        let mut sealed = Vec::new();
        while !shards.is_sent() {
            sealed.extend(attempt.seal_burst(&mut shards, now));
        }
        let mut output = LaneOutput::default();
        for (index, packet) in sealed.iter().enumerate().filter(|(index, _)| keep(*index)) {
            self.now += 100;
            let _ = index;
            let mut got = self.page_datagram(packet);
            output.datagrams.append(&mut got.datagrams);
            output.frames.append(&mut got.frames);
            output.stream = output.stream.or(got.stream);
        }
        output
    }
}

/// A case's lane message, after whatever it first does to the rig.
type MakeMessage = fn(&mut Rig) -> Vec<u8>;

fn step_of(step: PageStep) -> LaneStep {
    match step {
        PageStep::Datagram(step) => step,
        other => panic!("{other:?}"),
    }
}

/// The whole path: a HELLO answered, five PONGs pass the probe, frames from F go as datagrams and reach the page's
/// decoder in order with the stream's facts, FEEDBACK answers them on the host, and the SWITCH back to the stream
/// from F' hands the stream exactly that frame.
#[test]
fn frames_go_by_datagram_from_the_switch_and_come_back_on_the_stream() {
    let mut rig = Rig::new();
    for key in [true, false] {
        assert!(matches!(
            rig.stream_frame(key),
            Ok(PageStep::Media(Media::Video(_)))
        ));
    }
    assert_eq!(rig.answer(0), LaneStep::Answered);
    rig.probe();
    let from = rig.switch();
    assert_eq!(from, 3);
    let key = rig.datagram_frame(true, |_| true);
    assert_eq!(key.frames.len(), 1);
    let video = &key.frames[0];
    assert_eq!(
        (video.frame, video.key, video.width, video.height),
        (3, true, 64, 48)
    );
    assert_eq!(video.bytes, vec![3u8; 3000]);
    // A data shard lost: parity rebuilds the frame.
    let delta = rig.datagram_frame(false, |index| index != 1);
    assert_eq!(delta.frames.len(), 1);
    assert_eq!(delta.frames[0].frame, 4);
    assert_eq!(delta.frames[0].bytes, vec![4u8; 3000]);
    let feedback = key
        .datagrams
        .iter()
        .chain(&delta.datagrams)
        .map(|packet| {
            let now = rig.now;
            rig.lane
                .attempt()
                .expect("open")
                .take(&mut packet.clone(), now)
        })
        .filter_map(|event| match event {
            HostEvent::Feedback(signals) => Some(signals),
            _ => None,
        })
        .last()
        .expect("FEEDBACK after a completed frame");
    assert!(feedback.seen_through >= 3, "{feedback:?}");
    assert!(feedback.feedback.frames_complete >= 1);

    rig.lane.attempt().expect("open").leave();
    let back = rig.next_frame;
    let message = rig
        .lane
        .switch_to_stream(back, Fallback::Quiet)
        .expect("leaving Datagram");
    assert_eq!(
        step_of(rig.send_page(&message).expect("the SWITCH back")),
        LaneStep::Ended {
            reason: Fallback::Quiet,
            from: Some(back)
        }
    );
    assert!(rig.lane.attempt().is_none(), "the host's keys are gone");
    assert!(
        matches!(rig.stream_frame(true), Ok(PageStep::Media(Media::Video(v))) if v.frame == back)
    );
    assert!(matches!(
        rig.stream_frame(false),
        Ok(PageStep::Media(Media::Video(_)))
    ));
}

/// §12.1: the reader takes exactly the jump a SWITCH announced, once, and refuses every other gap or order.
#[test]
fn the_reader_takes_the_announced_jump_once_and_refuses_any_other() {
    let switched = || {
        let mut rig = Rig::new();
        rig.stream_frame(true).expect("frame 1");
        assert_eq!(rig.answer(0), LaneStep::Answered);
        rig.probe();
        rig.switch();
        rig
    };
    let switch = |attempt: u8, to: u8, reason: u8, from: u32| {
        let mut bytes = vec![23, attempt, to, reason];
        bytes.extend_from_slice(&from.to_be_bytes());
        bytes
    };
    let header = |frame: u32, key: bool| {
        encode_video(64, 48, frame, key, VideoCodec::H264, &[1; 10]).expect("a frame")[0].clone()
    };

    // In Elsewhere: no stream frame header, no second SWITCH to datagrams, no return to a frame not above F.
    let mut rig = switched();
    assert!(
        rig.send_page(&header(2, true)).is_err(),
        "a stream frame while video is away"
    );
    let mut rig2 = switched();
    assert!(
        rig2.send_page(&switch(0, 1, 0, 2)).is_err(),
        "a second SWITCH to datagrams"
    );
    let mut rig3 = switched();
    assert!(rig3.send_page(&switch(0, 2, 1, 2)).is_err(), "F' = F");
    let mut rig4 = switched();
    assert!(
        rig4.send_page(&switch(1, 2, 1, 5)).is_err(),
        "another attempt's SWITCH"
    );

    // In Expect(F'): only F', and only a key video frame or a JPEG frame.
    let back = |rig: &mut Rig| {
        rig.send_page(&switch(0, 2, 1, 5))
            .expect("the SWITCH back to 5");
    };
    let mut rig = switched();
    back(&mut rig);
    assert!(
        rig.send_page(&header(6, true)).is_err(),
        "a header other than F'"
    );
    let mut rig = switched();
    back(&mut rig);
    assert!(
        rig.send_page(&header(5, false)).is_err(),
        "a frame at F' that is not a key frame"
    );
    let mut rig = switched();
    back(&mut rig);
    let jpeg = encode_jpeg(64, 48, 5, &[0xff, 0xd8]).expect("a JPEG")[0].clone();
    assert!(
        matches!(rig.send_page(&jpeg), Ok(PageStep::Pending)),
        "a JPEG frame is F'"
    );
    let mut rig = switched();
    back(&mut rig);
    rig.next_frame = 5;
    rig.stream_frame(true).expect("F'");
    rig.stream_frame(false).expect("F' + 1");
    assert!(
        rig.send_page(&header(8, false)).is_err(),
        "and no gap after it"
    );

    // Before any attempt, a SWITCH is refused, and so is one numbered other than the next frame.
    let mut rig = Rig::new();
    assert!(
        rig.send_page(&switch(0, 1, 0, 1)).is_err(),
        "no accepted attempt"
    );
    let mut rig = Rig::new();
    rig.stream_frame(true).expect("frame 1");
    assert_eq!(rig.answer(0), LaneStep::Answered);
    assert!(
        rig.send_page(&switch(0, 1, 0, 3)).is_err(),
        "F is not the next frame"
    );
    // A SWITCH while a frame's chunks are read.
    let mut rig = Rig::new();
    assert_eq!(rig.answer(0), LaneStep::Answered);
    let messages = encode_video(64, 48, 1, true, VideoCodec::H264, &[1; 5000]).expect("two chunks");
    rig.send_page(&messages[0]).expect("header");
    rig.send_page(&messages[1]).expect("first chunk");
    assert!(
        rig.send_page(&switch(0, 1, 0, 2)).is_err(),
        "between a frame's chunks"
    );
}

/// §3's order for every lane message on the page: an ANSWER with no HELLO, of another attempt, a second one, a
/// status past 6; OVER with no open attempt, after a SWITCH to datagrams or between chunks; each ends the session.
#[test]
fn the_page_refuses_every_lane_message_out_of_order() {
    let accepted = |rig: &mut Rig| assert_eq!(rig.answer(0), LaneStep::Answered);
    let cases: [(&str, MakeMessage); 7] = [
        ("an ANSWER with no HELLO", |_| vec![22, 1, 0, 1]),
        ("an ANSWER of another attempt", |rig| {
            rig.hello(0);
            vec![22, 1, 1, 1]
        }),
        ("a second ANSWER", |rig| {
            rig.answer(0);
            vec![22, 1, 0, 1]
        }),
        ("a status past 6", |rig| {
            rig.hello(0);
            vec![22, 1, 0, 7]
        }),
        ("an OVER with no attempt", |_| vec![25, 0, 7]),
        ("an OVER after the SWITCH to datagrams", |rig| {
            rig.answer(0);
            rig.probe();
            rig.switch();
            vec![25, 0, 7]
        }),
        ("an OVER of a refused attempt", |rig| {
            let mut grounds = rig.grounds();
            grounds.lane_max = None;
            assert_eq!(
                rig.answer_with(0, grounds),
                LaneStep::Refused(Refusal::NoLane)
            );
            vec![25, 0, 7]
        }),
    ];
    for (name, make) in cases {
        let mut rig = Rig::new();
        let message = make(&mut rig);
        assert!(rig.send_page(&message).is_err(), "{name}");
    }
    let mut rig = Rig::new();
    accepted(&mut rig);
    let messages = encode_video(64, 48, 1, true, VideoCodec::H264, &[1; 5000]).expect("two chunks");
    rig.send_page(&messages[0]).expect("header");
    assert!(
        rig.send_page(&[25, 0, 7]).is_err(),
        "an OVER between chunks"
    );
    // An OVER for the open attempt in Probing ends it: a new HELLO may follow.
    let mut rig = Rig::new();
    accepted(&mut rig);
    let over = rig.lane.over(Fallback::Probe).expect("open");
    assert_eq!(
        step_of(rig.send_page(&over).expect("OVER")),
        LaneStep::Ended {
            reason: Fallback::Probe,
            from: None
        }
    );
    assert_eq!(rig.answer(1), LaneStep::Answered);
}

/// §3.1 and §3.5 on the host: a HELLO while an attempt is open or of an attempt that is not the previous + 1, a
/// SILENT for no attempt, an older one or a second; and the crossings it ignores.
#[test]
fn the_host_refuses_hello_and_silent_out_of_order_and_ignores_crossings() {
    let mut rig = Rig::new();
    let grounds = rig.grounds();
    let hello = |attempt| Hello::new(attempt, 1148, [9; 32]);
    assert!(
        rig.lane.silent(silent(0, Silence::Quiet)).is_err(),
        "no attempt ever"
    );
    let refused = rig.lane.hello(
        hello(7),
        0,
        Grounds {
            lane_max: None,
            ..grounds
        },
    );
    assert_eq!(refused.expect("answered").refusal, Some(Refusal::NoLane));
    assert_eq!(
        rig.lane
            .silent(silent(7, Silence::Carrier))
            .expect("crossing the refusal"),
        Silenced::Ignore
    );
    assert!(
        rig.lane.silent(silent(7, Silence::Carrier)).is_err(),
        "a second one"
    );
    assert!(
        rig.lane.hello(hello(9), 0, grounds).is_err(),
        "not the previous + 1"
    );
    assert!(rig
        .lane
        .hello(hello(8), 0, grounds)
        .expect("8")
        .refusal
        .is_none());
    assert!(
        rig.lane.hello(hello(9), 0, grounds).is_err(),
        "while 8 is open"
    );
    assert!(
        rig.lane.silent(silent(7, Silence::Quiet)).is_err(),
        "an older attempt"
    );
    assert_eq!(
        rig.lane.silent(silent(8, Silence::Carrier)).expect("8"),
        Silenced::End(Fallback::Carrier)
    );
    assert!(
        rig.lane.silent(silent(8, Silence::Quiet)).is_err(),
        "a second SILENT"
    );
    rig.lane.over(Fallback::Carrier).expect("8 ended");

    // A SILENT that crosses the host's OVER is ignored, once.
    assert!(rig
        .lane
        .hello(hello(9), 0, grounds)
        .expect("9")
        .refusal
        .is_none());
    rig.lane.over(Fallback::Probe).expect("9 ended");
    assert_eq!(
        rig.lane
            .silent(silent(9, Silence::Quiet))
            .expect("crossing"),
        Silenced::Ignore
    );
    assert!(
        rig.lane.silent(silent(9, Silence::Quiet)).is_err(),
        "a second one is not"
    );

    // Malformed HELLOs end the session in decoding: another version, unknown carrier or a size under 1024.
    for bytes in [
        [&[21, 2, 0, 1, 4, 0x7c][..], &[0; 32]].concat(),
        [&[21, 1, 0, 0, 4, 0x7c][..], &[0; 32]].concat(),
        [&[21, 1, 0, 4, 4, 0x7c][..], &[0; 32]].concat(),
        [&[21, 1, 0, 1, 3, 0xff][..], &[0; 32]].concat(),
        vec![21, 1, 0, 1, 4, 0x7c],
        vec![24, 0, 6],
        vec![24, 0, 1, 0],
    ] {
        assert!(decode_message(&bytes).is_err(), "{bytes:?}");
    }
}

fn silent(attempt: u8, reason: Silence) -> rdx_guest::datagram::Silent {
    rdx_guest::datagram::Silent { attempt, reason }
}

/// §3.4: OVER ends an attempt only while video is on the stream. Once video went by datagram, asking the host
/// for one changes nothing: the attempt keeps its keys and ends with the SWITCH back that the page waits for.
#[test]
fn an_over_once_video_went_by_datagram_changes_nothing() {
    let mut rig = Rig::new();
    assert_eq!(rig.answer(0), LaneStep::Answered);
    rig.probe();
    rig.switch();
    assert_eq!(rig.datagram_frame(true, |_| true).frames.len(), 1);
    assert!(rig.lane.over(Fallback::Probe).is_none());
    assert!(
        rig.lane.attempt().is_some(),
        "the attempt and its keys stay"
    );
    rig.lane.attempt().expect("open").leave();
    let back = rig.next_frame;
    let message = rig
        .lane
        .switch_to_stream(back, Fallback::Quiet)
        .expect("the SWITCH back");
    assert_eq!(
        step_of(rig.send_page(&message).expect("the SWITCH back")),
        LaneStep::Ended {
            reason: Fallback::Quiet,
            from: Some(back)
        }
    );
    assert!(matches!(
        rig.stream_frame(true),
        Ok(PageStep::Media(Media::Video(v))) if v.frame == back
    ));
}

/// §3.2: an accepted ANSWER's size is at most its HELLO's; a larger one is malformed.
#[test]
fn an_answer_larger_than_the_hello_is_malformed() {
    for (size, is_taken) in [(1148, true), (1150, false)] {
        let mut rig = Rig::new();
        rig.hello(0);
        let answer = Answer::Accepted {
            attempt: 0,
            channel: 7,
            size,
            public: [9; 32],
        }
        .encode()
        .expect("an answer");
        assert_eq!(rig.send_page(&answer).is_ok(), is_taken, "size {size}");
    }
}

/// §3.5's crossing of a SWITCH to datagrams: a page that sent SILENT in Probing takes nothing more, so the frames
/// it held before the SWITCH are not handed on and no FEEDBACK goes when the SWITCH is read.
#[test]
fn after_a_silent_the_switch_to_datagrams_releases_nothing() {
    let mut rig = Rig::new();
    assert_eq!(rig.answer(0), LaneStep::Answered);
    rig.probe();
    let from = rig.next_frame;
    let now = rig.now;
    let switch = rig
        .lane
        .attempt()
        .expect("open")
        .switch_to_datagrams(from, now)
        .expect("the probe passed");
    let early = rig.datagram_frame(true, |_| true);
    assert!(early.frames.is_empty(), "held until the SWITCH is read");
    rig.page
        .datagram_silent(Silence::Quiet)
        .expect("the SILENT");
    assert_eq!(
        step_of(rig.send_page(&switch).expect("the SWITCH")),
        LaneStep::Switched { from }
    );
    let output = rig.page.datagram_timer(rig.now + 10 * MS);
    assert!(output.frames.is_empty(), "no frame after the SILENT");
    assert!(output.datagrams.is_empty(), "no FEEDBACK after the SILENT");
}

/// A SILENT that comes while the host already leaves Datagram is ignored, and the reason stays the host's.
#[test]
fn a_silent_while_leaving_is_ignored() {
    let mut rig = Rig::new();
    assert_eq!(rig.answer(0), LaneStep::Answered);
    rig.probe();
    rig.switch();
    rig.datagram_frame(true, |_| true);
    rig.lane.attempt().expect("open").leave();
    assert_eq!(
        rig.lane.silent(silent(0, Silence::Quiet)).expect("leaving"),
        Silenced::Ignore
    );
    let back = rig.next_frame;
    assert!(rig.lane.switch_to_stream(back, Fallback::Storm).is_some());
}

/// §3.2: each refusal the grounds call for, and what each costs (§9.4).
#[test]
fn the_host_answers_each_refusal_and_counts_only_the_counted_ones() {
    let base = Rig::new().grounds();
    for (grounds, refusal, counts) in [
        (
            Grounds {
                is_off: true,
                ..base
            },
            Refusal::Off,
            true,
        ),
        (
            Grounds {
                is_early: true,
                ..base
            },
            Refusal::Early,
            false,
        ),
        (
            Grounds {
                lane_max: None,
                ..base
            },
            Refusal::NoLane,
            false,
        ),
        (
            Grounds {
                is_video: false,
                ..base
            },
            Refusal::NotVideo,
            true,
        ),
        (
            Grounds {
                lane_max: Some(1023),
                ..base
            },
            Refusal::Size,
            true,
        ),
    ] {
        let mut rig = Rig::new();
        let grounds = Grounds {
            binding: rig.host.binding(),
            ..grounds
        };
        assert_eq!(rig.answer_with(0, grounds), LaneStep::Refused(refusal));
        assert_eq!(refusal.counts_fallback(), counts);
        assert!(rig.lane.attempt().is_none());
    }
    // An all-zero exchange: a HELLO carrying a small-order point.
    let mut rig = Rig::new();
    let grounds = rig.grounds();
    let mut hello = rig.hello(0);
    hello.public = [0; 32];
    let answered = rig.lane.hello(hello, 0, grounds).expect("answered");
    assert_eq!(answered.refusal, Some(Refusal::BadKey));
    // The size answered is the smaller of the two, rounded down to even.
    let mut rig = Rig::new();
    let grounds = Grounds {
        lane_max: Some(1101),
        ..rig.grounds()
    };
    assert_eq!(rig.answer_with(0, grounds), LaneStep::Answered);
    assert_eq!(rig.lane.attempt().expect("open").size(), 1100);
}

/// §9.4 (softened): the record backs off 10 s, then 60 s, then periodically at 120 s instead of
/// permanently disabling datagrams after transient poor-network bursts.
#[test]
fn the_record_waits_10_then_60_seconds_and_recovers_with_periodic_backoff() {
    let second = 1_000_000;
    let mut record = Record::default();
    assert!(record.may_attach(true) && !record.may_attach(false));
    record.count_fallback(100 * second);
    assert!(
        record.is_early(108 * second) && !record.is_early(109 * second),
        "10 s less 1 s"
    );
    record.count_fallback(200 * second);
    assert!(
        record.is_early(258 * second) && !record.is_early(259 * second),
        "60 s less 1 s"
    );
    assert!(!record.is_off());
    record.count_fallback(300 * second);
    assert!(!record.is_off() && record.may_attach(true));
    assert!(
        record.is_early(300 * second + RETRY_MAX - 2 * second)
            && !record.is_early(300 * second + RETRY_MAX - second),
        "120 s less 1 s periodic recovery"
    );
}

/// §5.7 across a switch both ways: datagram sound never moves the stream's order, an older seq by either path is
/// handed on for playout to drop, and after the switch back the stream's order is the stream's alone.
#[test]
fn sound_by_either_path_never_ends_the_session() {
    let sound = |seq| {
        encode_sound(&Sound {
            seq,
            capture_us: 1,
            reset: false,
            pause: false,
            opus: vec![1, 2, 3],
        })
        .expect("sound")
    };
    let mut rig = Rig::new();
    rig.stream_frame(true).expect("frame 1");
    assert!(matches!(rig.send_page(&sound(5)), Ok(PageStep::Media(Media::Sound(s))) if s.seq == 5));
    assert_eq!(rig.answer(0), LaneStep::Answered);
    rig.probe();
    rig.switch();
    rig.datagram_frame(true, |_| true);
    let now = rig.now;
    let audio = |rig: &mut Rig, seq| {
        rig.lane
            .attempt()
            .expect("open")
            .audio(&sound(seq))
            .expect("an AUDIO packet")
    };
    let packet = audio(&mut rig, 7);
    let heard = rig.page_datagram(&packet);
    assert_eq!(heard.sounds.iter().map(|s| s.seq).collect::<Vec<_>>(), [7]);
    assert!(heard.stream.is_none());
    // The stream's 6 is above the stream's last (5): taken, for playout to drop.
    assert!(matches!(rig.send_page(&sound(6)), Ok(PageStep::Media(Media::Sound(s))) if s.seq == 6));
    // A datagram's older seq is handed on too, never an error.
    let packet = audio(&mut rig, 4);
    assert_eq!(rig.page_datagram(&packet).sounds.len(), 1);
    let late = audio(&mut rig, 9);
    // Back on the stream: the stream's order goes on from 6, and a datagram still on its way opens nothing.
    rig.lane.attempt().expect("open").leave();
    let back = rig.next_frame;
    let message = rig
        .lane
        .switch_to_stream(back, Fallback::Quiet)
        .expect("leaving");
    rig.send_page(&message).expect("the SWITCH back");
    assert!(rig.page.datagram(&mut late.clone(), now).sounds.is_empty());
    assert!(matches!(
        rig.send_page(&sound(8)),
        Ok(PageStep::Media(Media::Sound(_)))
    ));
    assert!(
        rig.send_page(&sound(8)).is_err(),
        "the stream's own order still holds"
    );
}

/// The probe passes on five PONGs within a second whose median is within the stream's least round trip + 50 ms
/// (§9.2): two slow ones of five pass, three do not. It waits for a stream round trip, and ends with OVER `probe`
/// at PROBE_LIMIT. A pass that gets no key frame within KEY_WAIT ends with OVER `host`.
#[test]
fn the_probe_passes_on_the_median_and_fails_at_its_limit() {
    let probe = |slow: usize| {
        let mut rig = Rig::new();
        assert_eq!(rig.answer(0), LaneStep::Answered);
        for index in 0..5 {
            let held = if index < slow { 200 * MS } else { 0 };
            rig.now += 20 * MS;
            let now = rig.now;
            let ping = rig
                .lane
                .attempt()
                .expect("open")
                .next_ping(now)
                .expect("a PING");
            let pong = rig.page_datagram(&ping).datagrams.pop().expect("a PONG");
            let back = now + 2 * MS + held;
            let event = rig
                .lane
                .attempt()
                .expect("open")
                .take(&mut pong.clone(), back);
            assert!(matches!(event, HostEvent::RoundTrip(_)));
            if index == 3 {
                assert_eq!(
                    rig.lane.attempt().expect("open").poll(now, Some(LEAST_RTT)),
                    None,
                    "four"
                );
            }
        }
        rig
    };
    let mut rig = probe(2);
    let now = rig.now;
    let attempt = rig.lane.attempt().expect("open");
    assert_eq!(attempt.poll(now, None), None, "no stream round trip yet");
    assert_eq!(
        attempt.poll(now, Some(LEAST_RTT)),
        Some(Verdict::Pass),
        "the median is 2 ms"
    );
    assert_eq!(
        attempt.poll(now + KEY_WAIT, Some(LEAST_RTT)),
        Some(Verdict::Over(Fallback::Host)),
        "no key frame within KEY_WAIT of the pass"
    );
    let mut rig = probe(3);
    let start = rig.now - 5 * 20 * MS;
    let attempt = rig.lane.attempt().expect("open");
    assert_eq!(
        attempt.poll(rig.now, Some(LEAST_RTT)),
        None,
        "the median is 202 ms"
    );
    assert_eq!(attempt.poll(start + PROBE_LIMIT - 1, Some(LEAST_RTT)), None);
    assert_eq!(
        attempt.poll(start + PROBE_LIMIT, Some(LEAST_RTT)),
        Some(Verdict::Over(Fallback::Probe))
    );
}

/// §5.3 on both ends: a reflected packet, another session's, another version's, a replay and a stale packet are all
/// dropped, and none changes what the receiver does next.
#[test]
fn reflected_foreign_relabelled_replayed_and_stale_packets_are_refused() {
    let mut rig = Rig::new();
    assert_eq!(rig.answer(0), LaneStep::Answered);
    let mut other = Rig::new();
    assert_eq!(other.answer(0), LaneStep::Answered);
    rig.now += 20 * MS;
    let now = rig.now;
    let ping = rig
        .lane
        .attempt()
        .expect("open")
        .next_ping(now)
        .expect("a PING");
    let foreign = other
        .lane
        .attempt()
        .expect("open")
        .next_ping(now)
        .expect("a PING");
    let pong = rig.page_datagram(&ping).datagrams.pop().expect("a PONG");
    let host = rig.lane.attempt().expect("open");
    assert_eq!(
        host.take(&mut ping.clone(), now),
        HostEvent::Dropped,
        "the host's own PING reflected"
    );
    let mut relabelled = pong.clone();
    relabelled[0] = 0x80;
    assert_eq!(
        host.take(&mut relabelled, now),
        HostEvent::Dropped,
        "Direct's version byte"
    );
    assert!(matches!(
        host.take(&mut pong.clone(), now),
        HostEvent::RoundTrip(_)
    ));
    assert_eq!(
        host.take(&mut pong.clone(), now),
        HostEvent::Dropped,
        "a replay"
    );
    assert!(
        rig.page_datagram(&pong).datagrams.is_empty(),
        "the page's own PONG reflected"
    );
    assert!(
        rig.page_datagram(&foreign).datagrams.is_empty(),
        "another session's PING"
    );
    assert!(
        rig.page_datagram(&ping).datagrams.is_empty(),
        "a replayed PING draws no PONG"
    );
    // A packet 4096 numbers behind the newest is stale: drawn from the same attempt, sealed long before.
    let mut held = Vec::new();
    for _ in 0..4097 {
        rig.now += 20 * MS;
        let now = rig.now;
        held.push(
            rig.lane
                .attempt()
                .expect("open")
                .next_ping(now)
                .expect("a PING"),
        );
    }
    assert!(
        !rig.page_datagram(&held[4096]).datagrams.is_empty(),
        "the newest opens"
    );
    assert!(
        rig.page_datagram(&held[0]).datagrams.is_empty(),
        "pn + 4096 ≤ the newest"
    );
    assert!(
        !rig.page_datagram(&held[1]).datagrams.is_empty(),
        "inside the window"
    );
}

/// §4.2: a new attempt in the same stream makes new keys: its numbers start again from 0, so the same packet
/// number under the same key would repeat the keystream; the padding of two PINGs of packet number 0, one from each
/// attempt, shows two keystreams.
#[test]
fn a_new_attempt_never_reuses_a_key() {
    let mut rig = Rig::new();
    assert_eq!(rig.answer(0), LaneStep::Answered);
    rig.now += 20 * MS;
    let now = rig.now;
    let old = rig
        .lane
        .attempt()
        .expect("open")
        .next_ping(now)
        .expect("a PING");
    let over = rig.lane.over(Fallback::Probe).expect("open");
    rig.send_page(&over).expect("OVER");
    assert_eq!(rig.answer(1), LaneStep::Answered);
    rig.now += 20 * MS;
    let now = rig.now;
    let new = rig
        .lane
        .attempt()
        .expect("open")
        .next_ping(now)
        .expect("a PING");
    assert_eq!(new[6..12], old[6..12], "both are packet number 0");
    // A PING's body is a few dozen bytes padded with zeros to the datagram size: past them the ciphertext is the
    // keystream itself.
    let padding = 12 + 200..12 + 264;
    assert_ne!(old[padding.clone()], new[padding], "the keystreams differ");
    assert!(
        !rig.page_datagram(&new).datagrams.is_empty(),
        "the new key's own"
    );
}

/// The page's failures (§3.5, §9.1): datagrams that fail to open past the forgery bound send SILENT `forged`;
/// no datagram for a second in Datagram sends SILENT `quiet`; each once, and the host ends the attempt for it.
#[test]
fn the_page_goes_silent_once_for_forgeries_and_for_quiet() {
    let mut rig = Rig::new();
    assert_eq!(rig.answer(0), LaneStep::Answered);
    rig.now += 20 * MS;
    let now = rig.now;
    let ping = rig
        .lane
        .attempt()
        .expect("open")
        .next_ping(now)
        .expect("a PING");
    let mut forged = ping.clone();
    let last = forged.len() - 1;
    for count in 1..=65u32 {
        forged[11] = count as u8;
        forged[10] = (count >> 8) as u8;
        forged[last] ^= 0x55;
        let output = rig.page_datagram(&forged);
        if count <= 64 {
            assert!(output.stream.is_none(), "{count}");
        } else {
            let sealed = output.stream.expect("SILENT forged at the 65th");
            let message = rig.send_host(&sealed).expect("decodes");
            let GuestMessage::Datagram(FromPage::Silent(silent)) = message else {
                panic!("{message:?}");
            };
            assert_eq!(silent.reason, Silence::Forged);
            assert_eq!(
                rig.lane.silent(silent).expect("open"),
                Silenced::End(Fallback::Forged)
            );
        }
    }
    assert!(
        rig.page_datagram(&ping).datagrams.is_empty(),
        "the attempt takes nothing more"
    );

    let mut rig = Rig::new();
    assert_eq!(rig.answer(0), LaneStep::Answered);
    rig.probe();
    rig.switch();
    let quiet_from = rig.now;
    assert!(rig
        .page
        .datagram_timer(quiet_from + SILENCE - MS)
        .stream
        .is_none());
    let output = rig.page.datagram_timer(quiet_from + SILENCE);
    let message = rig
        .send_host(&output.stream.expect("SILENT quiet"))
        .expect("decodes");
    assert!(matches!(
        message,
        GuestMessage::Datagram(FromPage::Silent(s)) if s.reason == Silence::Quiet
    ));
    assert!(
        rig.page
            .datagram_timer(quiet_from + SILENCE + 1_000 * MS)
            .stream
            .is_none(),
        "once"
    );
    assert!(
        rig.page.datagram_silent(Silence::Carrier).is_err(),
        "no second SILENT"
    );

    // High-RTT links scale page silence to clamp(8 * srtt, 2 s, 8 s).
    let mut wan = Rig::new();
    assert_eq!(wan.answer(0), LaneStep::Answered);
    wan.probe();
    wan.switch();
    wan.page.set_datagram_srtt_us(400 * MS);
    let wan_from = wan.now;
    assert!(wan
        .page
        .datagram_timer(wan_from + 3_199 * MS)
        .stream
        .is_none());
    assert!(wan
        .page
        .datagram_timer(wan_from + 3_200 * MS)
        .stream
        .is_some());
}

/// §9.3 (softened): in Datagram, RTT-scaled silence (`max(2 s, 8 * srtt)`) with nothing from the
/// page leaves as `quiet`; in Probing, forgeries past the bound end the attempt as `forged`.
#[test]
fn the_host_leaves_on_quiet_and_ends_on_forgeries() {
    let mut rig = Rig::new();
    assert_eq!(rig.answer(0), LaneStep::Answered);
    rig.probe();
    rig.switch();
    let since = rig.now;
    let attempt = rig.lane.attempt().expect("open");
    assert_eq!(attempt.poll(since + SILENCE - MS, Some(LEAST_RTT)), None);
    assert_eq!(
        attempt.poll(since + SILENCE, Some(LEAST_RTT)),
        Some(Verdict::Leave(Fallback::Quiet))
    );

    let mut rig = Rig::new();
    assert_eq!(rig.answer(0), LaneStep::Answered);
    rig.now += 20 * MS;
    let now = rig.now;
    let ping = rig
        .lane
        .attempt()
        .expect("open")
        .next_ping(now)
        .expect("a PING");
    let pong = rig.page_datagram(&ping).datagrams.pop().expect("a PONG");
    let attempt = rig.lane.attempt().expect("open");
    let mut forged = pong.clone();
    for count in 0..65u32 {
        forged[10..12].copy_from_slice(&(count as u16 + 1).to_be_bytes());
        assert_eq!(attempt.take(&mut forged.clone(), now), HostEvent::Dropped);
        let expected = (count == 64).then_some(Verdict::Over(Fallback::Forged));
        assert_eq!(attempt.poll(now, Some(LEAST_RTT)), expected, "{count}");
    }
}

/// The host's frame sealing reaches the page whole: with every data shard lost but within parity it still
/// rebuilds, and the PING the host sends after a frame's tail tells the page a wholly lost frame went (§6.2 rule 2),
/// so the page asks for a key frame.
#[test]
fn a_wholly_lost_frame_is_found_by_the_tail_ping_and_recovered() {
    let mut rig = Rig::new();
    assert_eq!(rig.answer(0), LaneStep::Answered);
    rig.probe();
    rig.switch();
    assert_eq!(rig.datagram_frame(true, |_| true).frames.len(), 1);
    let lost = rig.next_frame;
    assert!(rig.datagram_frame(false, |_| false).frames.is_empty());
    rig.now += 50 * MS;
    let now = rig.now;
    let tail = rig
        .lane
        .attempt()
        .expect("open")
        .next_ping(now)
        .expect("the tail PING");
    rig.page_datagram(&tail);
    let output = rig.page.datagram_timer(rig.now + 5 * MS);
    let now = rig.now + 5 * MS;
    let events: Vec<HostEvent> = output
        .datagrams
        .iter()
        .map(|packet| {
            rig.lane
                .attempt()
                .expect("open")
                .take(&mut packet.clone(), now)
        })
        .collect();
    let asks: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            HostEvent::Recover {
                answered_through,
                ask,
            } => Some((*answered_through, *ask)),
            _ => None,
        })
        .collect();
    assert!(!asks.is_empty(), "{events:?}");
    assert_eq!(asks[0].0, lost);
    assert!(asks[0].1.is_some(), "the first RECOVER is honoured");
    // A frame that is not a key frame is dropped until a key frame above the lost one.
    assert!(rig.datagram_frame(false, |_| true).frames.is_empty());
    let key = rig.datagram_frame(true, |_| true);
    assert_eq!(key.frames.len(), 1);
    assert!(key.frames[0].key);
}

/// A datagram whose body breaks §5 after it opened sends SILENT `damaged`: here a frame the reader refuses, in a
/// codec the host never offered.
#[test]
fn a_frame_the_reader_refuses_ends_the_attempt_not_the_session() {
    let mut rig = Rig::new();
    assert_eq!(rig.answer(0), LaneStep::Answered);
    rig.probe();
    rig.switch();
    let frame = rig.next_frame;
    let prefix = FramePrefix {
        width: 64,
        height: 48,
        codec: VideoCodec::Av1,
        key: true,
        capture_us: 0,
    };
    let now = rig.now;
    let attempt = rig.lane.attempt().expect("open");
    let mut shards = attempt
        .frame(frame, prefix, &[1; 100], now)
        .expect("on datagrams");
    let burst = attempt.seal_burst(&mut shards, now);
    let mut silent = None;
    for packet in burst {
        silent = silent.or(rig.page_datagram(&packet).stream);
    }
    let message = rig
        .send_host(&silent.expect("SILENT damaged"))
        .expect("decodes");
    assert!(matches!(
        message,
        GuestMessage::Datagram(FromPage::Silent(s)) if s.reason == Silence::Damaged
    ));
    // The session goes on: a JPEG on the stream after the host's SWITCH back.
    rig.lane.attempt().expect("open").leave();
    let back = rig.next_frame + 1;
    let message = rig
        .lane
        .switch_to_stream(back, Fallback::Damaged)
        .expect("leaving");
    rig.send_page(&message).expect("the SWITCH back");
    let jpeg = encode_jpeg(64, 48, back, &[0xff, 0xd8]).expect("a JPEG");
    assert!(rig.send_page(&jpeg[0]).is_ok());
}

/// §6.4 on the host: a RECOVER is honoured once its key frame was asked of the desktop, a lost key frame asks the
/// constrained cap, and more than three RECOVER-driven key frames in 2 s leave as `storm`.
#[test]
fn recovers_are_honoured_by_direct_s_rules_and_a_storm_leaves() {
    let mut rig = Rig::new();
    assert_eq!(rig.answer(0), LaneStep::Answered);
    rig.probe();
    rig.switch();
    let take_recover = |rig: &mut Rig, packets: &[Vec<u8>]| {
        let now = rig.now;
        packets
            .iter()
            .find_map(|packet| {
                match rig
                    .lane
                    .attempt()
                    .expect("open")
                    .take(&mut packet.clone(), now)
                {
                    HostEvent::Recover { ask, .. } => Some(ask),
                    _ => None,
                }
            })
            .expect("a RECOVER")
    };
    let key = rig.next_frame;
    assert_eq!(rig.datagram_frame(true, |_| true).frames.len(), 1);
    let output = rig.page.datagram_decode_failed(key, rig.now);
    let ask = take_recover(&mut rig, &output.datagrams).expect("honoured");
    assert!(ask.constrained, "the lost frame was a key frame");
    rig.now += 2 * MS;
    let copy = rig.page.datagram_timer(rig.now);
    assert_eq!(
        take_recover(&mut rig, &copy.datagrams),
        None,
        "its key frame is not yet asked"
    );
    for round in 0..STORM_KEYS {
        rig.lane.attempt().expect("open").key_asked();
        rig.now += 100 * MS;
        assert_eq!(
            rig.datagram_frame(true, |_| true).frames.len(),
            1,
            "the key frame ends the wait"
        );
        let lost = rig.next_frame;
        assert_eq!(rig.datagram_frame(false, |_| true).frames.len(), 1);
        let output = rig.page.datagram_decode_failed(lost, rig.now);
        let ask = take_recover(&mut rig, &output.datagrams);
        assert!(ask.is_some_and(|ask| !ask.constrained), "round {round}");
    }
    let now = rig.now;
    assert_eq!(
        rig.lane.attempt().expect("open").poll(now, Some(LEAST_RTT)),
        Some(Verdict::Leave(Fallback::Storm)),
        "more than STORM_KEYS RECOVER-driven key frames within STORM_WINDOW"
    );
}

/// The page answers at most 50 PINGs a second (§5.8): sixty within one second of its clock draw fifty PONGs.
#[test]
fn the_page_answers_at_most_50_pings_a_second() {
    let mut rig = Rig::new();
    assert_eq!(rig.answer(0), LaneStep::Answered);
    let page_start = rig.now;
    let mut pongs = 0;
    for index in 0..60u64 {
        rig.now += 20 * MS;
        let now = rig.now;
        let ping = rig
            .lane
            .attempt()
            .expect("open")
            .next_ping(now)
            .expect("a PING");
        let page_now = page_start + index * 10 * MS;
        pongs += rig
            .page
            .datagram(&mut ping.clone(), page_now)
            .datagrams
            .len();
    }
    assert_eq!(pongs, 50);
}

/// `CARRIER_DIRECT_UDP` (carrier byte 2) encodes/decodes cleanly, binds the carrier type into the
/// HKDF key schedule, and completes a full datagram video attempt over direct UDP.
#[test]
fn direct_udp_carrier_binds_keys_and_carries_datagram_video() {
    use rdx_guest::{
        datagram::{CARRIER_DIRECT_UDP, CARRIER_WEBTRANSPORT},
        HOST_CAP_DIRECT_P2P, HOST_CAP_VIEWPORT,
    };

    let link = GuestLink::mint().expect("random");
    let (mut page, m1) = PageSession::start(
        link.id().text().as_bytes(),
        link.fragment().as_bytes(),
        GuestRequest::new(true),
    )
    .unwrap();
    let now = Now {
        mono: Instant::now(),
        wall: SystemTime::now(),
    };
    let hour = Duration::from_secs(3600);
    let deadline = Deadline::new(now.mono + hour, now.wall + hour);
    let judged = judge(
        Some(&LiveLink::new(Psk::of(&link), Control::Input, deadline)),
        now,
    )
    .unwrap();
    let host_hello = HostHello::with_capabilities(
        "ab".repeat(32).parse().unwrap(),
        [9; 32],
        HOST_CAP_VIEWPORT | HOST_CAP_DIRECT_P2P,
    );
    let (answering, m2) = host::Hello::read(&m1)
        .unwrap()
        .answer(&judged, &host_hello)
        .unwrap();
    let PageStep::Send(m3) = page.take(&m2).unwrap() else {
        panic!("m3");
    };
    let (mut host, asked) = answering.confirm(&m3).unwrap();
    let answer = GuestAnswer::settle(Control::Input, asked);
    page.take(&host.seal(&answer.bytes()).unwrap()).unwrap();
    let offer = encode_offer(VideoCodec::H264.bit()).unwrap();
    page.take(&host.seal(&offer).unwrap()).unwrap();
    let choose = page.seal(&Media::Choose(Codec::H264)).unwrap();
    host.open(&choose).unwrap();

    // Direct UDP HELLO carries carrier = CARRIER_DIRECT_UDP (2) and binds it into the keys.
    let sealed_hello = page.datagram_hello_direct(0, 1148).expect("direct hello");
    let GuestMessage::Datagram(FromPage::Hello(hello)) =
        decode_message(&host.open(&sealed_hello).unwrap()).unwrap()
    else {
        panic!("expected HELLO");
    };
    assert_eq!(hello.carrier, CARRIER_DIRECT_UDP);

    // A host that substituted CARRIER_WEBTRANSPORT derives different keys and fails to open PINGs.
    let mut wrong_lane = HostLane::default();
    let mut wrong_hello = hello;
    wrong_hello.carrier = CARRIER_WEBTRANSPORT;
    let grounds = Grounds {
        is_off: false,
        is_early: false,
        lane_max: Some(1148),
        is_video: true,
        binding: host.binding(),
    };
    let _ = wrong_lane.hello(wrong_hello, 1_000_000, grounds).unwrap();

    let mut lane = HostLane::default();
    let answered = lane.hello(hello, 1_000_000, grounds).unwrap();
    assert!(answered.refusal.is_none());
    assert!(matches!(
        page.take(&host.seal(&answered.message).unwrap()),
        Ok(PageStep::Datagram(LaneStep::Answered))
    ));

    // Wrong-carrier ping cannot open on page.
    let mut bad_ping = wrong_lane
        .attempt()
        .unwrap()
        .next_ping(1_000_000)
        .expect("wrong ping");
    assert!(page.datagram(&mut bad_ping, 1_000_000).datagrams.is_empty());

    // Genuine CARRIER_DIRECT_UDP PING -> PONG probe passes and switches to datagram video.
    let mut t = 1_000_000u64;
    for _ in 0..5 {
        let mut ping = lane.attempt().unwrap().next_ping(t).expect("ping");
        let out = page.datagram(&mut ping, t + 5 * MS);
        assert_eq!(out.datagrams.len(), 1);
        let mut pong = out.datagrams[0].clone();
        assert!(matches!(
            lane.attempt().unwrap().take(&mut pong, t + 10 * MS),
            HostEvent::RoundTrip(_)
        ));
        t += 20 * MS;
    }
    assert_eq!(
        lane.attempt().unwrap().poll(t, Some(LEAST_RTT)),
        Some(Verdict::Pass)
    );
    let switch = lane.attempt().unwrap().switch_to_datagrams(1, t).unwrap();
    assert!(matches!(
        page.take(&host.seal(&switch).unwrap()),
        Ok(PageStep::Datagram(LaneStep::Switched { from: 1 }))
    ));
    let mut shards = lane
        .attempt()
        .unwrap()
        .frame(
            1,
            FramePrefix {
                width: 64,
                height: 64,
                codec: VideoCodec::H264,
                key: true,
                capture_us: t,
            },
            &[0, 0, 0, 1, 0x65, 0xaa, 0xbb],
            t,
        )
        .expect("shards");
    let burst = lane.attempt().unwrap().seal_burst(&mut shards, t);
    let mut delivered = Vec::new();
    for mut dg in burst {
        delivered.extend(page.datagram(&mut dg, t + MS).frames);
    }
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].frame, 1);
    assert_eq!(delivered[0].bytes, vec![0, 0, 0, 1, 0x65, 0xaa, 0xbb]);
}

/// Probe PING OWD jitter and `PageSession::set_datagram_srtt_us` both warm up reassembly's
/// reorder grace before frame 1 arrives so WAN/cellular shard reordering (> 5 ms) on initial
/// frames reassembles cleanly instead of firing RECOVER and dropping subsequent deltas.
#[test]
fn probe_ping_jitter_and_srtt_protect_initial_datagram_frames_from_5ms_expiry() {
    let seal_frame = |rig: &mut Rig, key: bool| {
        let id = rig.next_frame;
        rig.next_frame += 1;
        let prefix = FramePrefix {
            width: 64,
            height: 48,
            codec: VideoCodec::H264,
            key,
            capture_us: rig.now,
        };
        let unit = vec![id as u8; 3000];
        let now = rig.now;
        let attempt = rig.lane.attempt().expect("open");
        let mut shards = attempt.frame(id, prefix, &unit, now).expect("on datagrams");
        let mut packets = Vec::new();
        while !shards.is_sent() {
            packets.extend(attempt.seal_burst(&mut shards, now));
        }
        (id, packets)
    };

    // (a) Jittery WAN probe PINGs (10 ms OWD swings) warm reorder grace before SWITCH.
    let mut wan = Rig::new();
    assert_eq!(wan.answer(0), LaneStep::Answered);
    for (idx, owd_jitter) in [0, 10 * MS, 0, 10 * MS, 0].into_iter().enumerate() {
        wan.now += 20 * MS;
        let sent_at = wan.now;
        let mut ping = wan
            .lane
            .attempt()
            .expect("open")
            .next_ping(sent_at)
            .expect("probe PING");
        let mut pong = wan
            .page
            .datagram(&mut ping, sent_at + owd_jitter)
            .datagrams
            .pop()
            .expect("probe PONG");
        assert!(
            matches!(
                wan.lane
                    .attempt()
                    .expect("open")
                    .take(&mut pong, sent_at + owd_jitter + 2 * MS),
                HostEvent::RoundTrip(_)
            ),
            "probe {idx}"
        );
    }
    assert_eq!(
        wan.lane
            .attempt()
            .expect("open")
            .poll(wan.now, Some(LEAST_RTT)),
        Some(Verdict::Pass)
    );
    wan.switch();
    let (f1_id, f1_packets) = seal_frame(&mut wan, true);
    let (f2_id, f2_packets) = seal_frame(&mut wan, false);
    // First shard of frame 1 arrives, then all of frame 2 arrives 1 ms later.
    let t0 = wan.now;
    wan.page.datagram(&mut f1_packets[0].clone(), t0);
    for pkt in &f2_packets {
        wan.page.datagram(&mut pkt.clone(), t0 + MS);
    }
    // At +12 ms (well past the 5 ms LAN floor), frame 1 must NOT expire or emit RECOVER.
    let tick = wan.page.datagram_timer(t0 + 12 * MS);
    assert!(
        tick.datagrams.is_empty(),
        "frame 1 must not expire at 12 ms under 10 ms probe jitter"
    );
    let mut delivered = Vec::new();
    for pkt in &f1_packets[1..] {
        delivered.extend(wan.page.datagram(&mut pkt.clone(), t0 + 12 * MS).frames);
    }
    let ids: Vec<u32> = delivered.iter().map(|v| v.frame).collect();
    assert_eq!(ids, [f1_id, f2_id]);

    // (b) Calm 80 ms probe PINGs + 80 ms SRTT fed via PageSession::set_datagram_srtt_us (before
    // hello!) hold 20 ms grace and protect initial frame 1 across a 12 ms reorder.
    let mut high_rtt = Rig::new();
    high_rtt.page.set_datagram_srtt_us(80 * MS);
    assert_eq!(high_rtt.answer(0), LaneStep::Answered);
    for _ in 0..5 {
        high_rtt.now += 20 * MS;
        let sent_at = high_rtt.now;
        let mut ping = high_rtt
            .lane
            .attempt()
            .expect("open")
            .next_ping(sent_at)
            .expect("probe PING");
        let mut pong = high_rtt
            .page
            .datagram(&mut ping, sent_at + 40 * MS)
            .datagrams
            .pop()
            .expect("probe PONG");
        high_rtt.now = sent_at + 80 * MS;
        let recv_at = high_rtt.now;
        assert!(matches!(
            high_rtt
                .lane
                .attempt()
                .expect("open")
                .take(&mut pong, recv_at),
            HostEvent::RoundTrip(rtt) if rtt == 80 * MS
        ));
    }
    let poll_now = high_rtt.now;
    assert_eq!(
        high_rtt
            .lane
            .attempt()
            .expect("open")
            .poll(poll_now, Some(80 * MS)),
        Some(Verdict::Pass)
    );
    high_rtt.switch();
    let (f1_id, f1_packets) = seal_frame(&mut high_rtt, true);
    let (f2_id, f2_packets) = seal_frame(&mut high_rtt, false);
    let t0 = high_rtt.now;
    high_rtt.page.datagram(&mut f1_packets[0].clone(), t0);
    for pkt in &f2_packets {
        high_rtt.page.datagram(&mut pkt.clone(), t0 + MS);
    }
    let tick = high_rtt.page.datagram_timer(t0 + 12 * MS);
    assert!(
        tick.datagrams.is_empty(),
        "80 ms SRTT holds 20 ms reorder grace even after calm probe PINGs"
    );
    let mut delivered = Vec::new();
    for pkt in &f1_packets[1..] {
        delivered.extend(
            high_rtt
                .page
                .datagram(&mut pkt.clone(), t0 + 12 * MS)
                .frames,
        );
    }
    let ids: Vec<u32> = delivered.iter().map(|v| v.frame).collect();
    assert_eq!(ids, [f1_id, f2_id]);
}

/// 1-round shard NACK / `VIDEO_RETX` recovers a dropped shard exceeding parity under low SRTT
/// (`< 120 ms`) without emitting a `RECOVER` IDR request.
#[test]
fn datagram_nack_recovers_missing_shard_via_host_video_retx_without_idr() {
    let mut rig = Rig::with_caps(HOST_CAP_DATAGRAM_NACK);
    rig.page.set_datagram_srtt_us(30 * MS);
    assert_eq!(rig.answer(0), LaneStep::Answered);
    rig.probe();
    rig.switch();
    assert_eq!(rig.datagram_frame(true, |_| true).frames.len(), 1);

    // Seal a 5-data-shard P-frame and drop `m + 1` shards (data shard 1 plus all `m` parity
    // shards) so RS-FEC alone cannot rebuild it (`k - 1` received < `k`), exercising 1-round NACK.
    let frame_id = rig.next_frame;
    rig.next_frame += 1;
    let prefix = FramePrefix {
        width: 64,
        height: 48,
        codec: VideoCodec::H264,
        key: false,
        capture_us: 0,
    };
    let now = rig.now;
    let attempt = rig.lane.attempt().expect("open");
    let mut shards = attempt
        .frame(frame_id, prefix, &[0x22; 4500], now)
        .expect("shards");
    let (k, m) = shards.shards();
    let mut packets = Vec::new();
    while !shards.is_sent() {
        packets.extend(attempt.seal_burst(&mut shards, now));
    }
    assert_eq!(packets.len(), k + m);
    assert!(k >= 3 && m >= 1);
    for (idx, pkt) in packets.iter().enumerate() {
        if idx == 1 || idx >= k {
            continue;
        }
        assert!(rig.page_datagram(pkt).frames.is_empty());
    }

    // Past the 20 ms tail-loss probe floor (well before 100 ms FRAME_SILENCE), page sends NACK.
    rig.now += 25 * MS;
    let probe = rig.page.datagram_timer(rig.now);
    assert!(
        !probe.datagrams.is_empty(),
        "tail probe should emit a NACK datagram"
    );
    let now = rig.now;
    let mut retx_packets = Vec::new();
    for pkt in &probe.datagrams {
        match rig
            .lane
            .attempt()
            .expect("open")
            .take(&mut pkt.clone(), now)
        {
            HostEvent::Retransmit(list) => retx_packets.extend(list),
            HostEvent::Recover { .. } => panic!("must NACK before requesting IDR RECOVER"),
            _ => {}
        }
    }
    assert!(
        !retx_packets.is_empty(),
        "host must answer NACK with VIDEO_RETX"
    );

    rig.now += 20 * MS;
    let mut delivered = Vec::new();
    for pkt in &retx_packets {
        delivered.extend(rig.page_datagram(pkt).frames);
    }
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].frame, frame_id);
    assert_eq!(rig.page.datagram_stats().loss_events, 0);
    assert_eq!(rig.page.datagram_stats().recovers_sent, 0);
}

/// Guest datagram `AUDIO` bundles `[seq-1, seq]` once the page advertises `PONG_CAP_AUDIO_RED`,
/// recovering a dropped single audio packet in ascending order without emitting duplicates.
#[test]
fn datagram_audio_seq_minus_one_recovers_single_dropped_packet_in_order_without_duplicates() {
    let sound = |seq| {
        encode_sound(&Sound {
            seq,
            capture_us: u64::from(seq) * 10 * MS,
            reset: seq == 1,
            pause: false,
            opus: vec![seq as u8; 40],
        })
        .expect("sound")
    };
    let mut rig = Rig::new();
    assert_eq!(rig.answer(0), LaneStep::Answered);
    rig.probe();
    rig.switch();
    rig.datagram_frame(true, |_| true);

    let p1 = rig.lane.attempt().unwrap().audio(&sound(1)).expect("p1");
    let p2 = rig.lane.attempt().unwrap().audio(&sound(2)).expect("p2");
    let p3 = rig.lane.attempt().unwrap().audio(&sound(3)).expect("p3");
    let p4 = rig.lane.attempt().unwrap().audio(&sound(4)).expect("p4");

    // Deliver p1, drop p2, deliver p3 (recovers [2, 3] in order), deliver p4 (emits only [4]).
    assert_eq!(
        rig.page_datagram(&p1)
            .sounds
            .iter()
            .map(|s| s.seq)
            .collect::<Vec<_>>(),
        [1]
    );
    drop(p2);
    assert_eq!(
        rig.page_datagram(&p3)
            .sounds
            .iter()
            .map(|s| s.seq)
            .collect::<Vec<_>>(),
        [2, 3]
    );
    assert_eq!(
        rig.page_datagram(&p4)
            .sounds
            .iter()
            .map(|s| s.seq)
            .collect::<Vec<_>>(),
        [4]
    );
}

/// L4 datagram input piggybacks reliable discrete actions with cumulative `INPUT_ACK` across lost
/// packets and silently replays unacked reliable actions onto the ordered Noise stream on stall.
#[test]
fn datagram_input_round_trips_with_ack_and_falls_back_to_stream_on_stall() {
    let mut rig = Rig::with_caps(HOST_CAP_DATAGRAM_INPUT);
    assert_eq!(rig.answer(0), LaneStep::Answered);
    rig.probe();
    rig.switch();
    assert!(rig.page.can_send_datagram_input());

    let click = Media::ButtonPointer(ButtonPointer {
        x: 320,
        y: 240,
        buttons: Buttons::PRIMARY,
    });
    let key_down = Media::Key(Key {
        key: PhysicalKey::new(0x04).unwrap(),
        transition: KeyTransition::Down,
    });
    let key_up = Media::Key(Key {
        key: PhysicalKey::new(0x04).unwrap(),
        transition: KeyTransition::Up,
    });

    // Drop the first INPUT packet (click); the second packet (key_down) piggybacks both in order.
    let out1 = rig
        .page
        .datagram_send_input(click.clone(), rig.now)
        .expect("click");
    assert_eq!(out1.datagrams.len(), 1);
    assert!(out1.stream_inputs.is_empty());
    rig.now += 2 * MS;
    let out2 = rig
        .page
        .datagram_send_input(key_down.clone(), rig.now)
        .expect("key_down");
    assert_eq!(out2.datagrams.len(), 1);
    assert!(out2.stream_inputs.is_empty());

    let now = rig.now;
    let HostEvent::Input { items, ack } = rig
        .lane
        .attempt()
        .expect("open")
        .take(&mut out2.datagrams[0].clone(), now)
    else {
        panic!("expected host input event");
    };
    assert_eq!(items, vec![click, key_down]);
    rig.now += 5 * MS;
    assert!(rig.page_datagram(&ack).stream.is_none());

    // Drop key_up and let input stall (1.5 s < 2 s lane silence): key_up silently replays on stream
    // without ending the datagram attempt or session.
    rig.now += 10 * MS;
    let out3 = rig
        .page
        .datagram_send_input(key_up.clone(), rig.now)
        .expect("key_up");
    assert_eq!(out3.datagrams.len(), 1);
    rig.now += 1_600 * MS;
    let stalled = rig.page.datagram_timer(rig.now);
    assert!(
        stalled.stream.is_none(),
        "input stall must not end session or send SILENT"
    );
    assert_eq!(stalled.stream_inputs.len(), 1);
    assert_eq!(
        rig.send_host(&stalled.stream_inputs[0])
            .expect("stream fallback"),
        GuestMessage::Media(key_up)
    );
}

/// H19: `HostAttempt::recover` suppresses the page's mandatory 2 ms duplicate `RECOVER` even after
/// `share.rs` immediately calls `key_asked()` before the encoder finishes the IDR, so single losses
/// are neither double-honoured nor halve `STORM_KEYS`.
#[test]
fn duplicate_recover_copy_after_key_asked_is_not_double_honoured() {
    let mut rig = Rig::new();
    assert_eq!(rig.answer(0), LaneStep::Answered);
    rig.probe();
    rig.switch();
    let take_recover = |rig: &mut Rig, packets: &[Vec<u8>]| {
        let now = rig.now;
        packets
            .iter()
            .find_map(|packet| {
                match rig
                    .lane
                    .attempt()
                    .expect("open")
                    .take(&mut packet.clone(), now)
                {
                    HostEvent::Recover { ask, .. } => Some(ask),
                    _ => None,
                }
            })
            .expect("a RECOVER")
    };

    for round in 0..STORM_KEYS {
        assert_eq!(rig.datagram_frame(true, |_| true).frames.len(), 1);
        let lost = rig.next_frame;
        assert_eq!(rig.datagram_frame(false, |_| true).frames.len(), 1);
        let first = rig.page.datagram_decode_failed(lost, rig.now);
        assert!(
            take_recover(&mut rig, &first.datagrams).is_some(),
            "first copy honoured on round {round}"
        );
        // Host asks desktop immediately before the keyframe is produced (`key_unasked = false`,
        // `recovery_owed` still `true`).
        rig.lane.attempt().expect("open").key_asked();
        rig.now += 2 * MS;
        let second = rig.page.datagram_timer(rig.now);
        assert_eq!(
            take_recover(&mut rig, &second.datagrams),
            None,
            "mandatory 2 ms duplicate copy must not be double-honoured on round {round}"
        );
        rig.now += 50 * MS;
    }
    let attempt = rig.lane.attempt().expect("open");
    assert_eq!(attempt.counts().recover_keys, STORM_KEYS as u64);
    let now = rig.now;
    assert_eq!(
        attempt.poll(now, Some(LEAST_RTT)),
        None,
        "STORM_KEYS single losses must not trip Fallback::Storm prematurely"
    );
}

/// H21: live host `PING.srtt_us` updates `PageSession` SRTT both downward (150 ms handshake seed
/// -> 2 ms P2P path enabling 1-round shard NACK) and upward (10 ms seed -> 400 ms WAN path
/// scaling `silence_timeout` to 3.2 s).
#[test]
fn live_host_ping_srtt_updates_seeded_handshake_rtt_for_nack_and_silence() {
    // (a) Downward update: 150 ms handshake seed (>= 120 ms NACK cutoff) -> 2 ms probe RTT enables NACK.
    let mut p2p = Rig::with_caps(HOST_CAP_DATAGRAM_NACK);
    p2p.page.set_datagram_srtt_us(150 * MS);
    assert_eq!(p2p.answer(0), LaneStep::Answered);
    p2p.probe();
    p2p.switch();
    assert_eq!(p2p.page.datagram_stats().srtt_us, 2 * MS);
    assert_eq!(p2p.datagram_frame(true, |_| true).frames.len(), 1);

    let frame_id = p2p.next_frame;
    p2p.next_frame += 1;
    let now = p2p.now;
    let attempt = p2p.lane.attempt().expect("open");
    let mut shards = attempt
        .frame(
            frame_id,
            FramePrefix {
                width: 64,
                height: 48,
                codec: VideoCodec::H264,
                key: false,
                capture_us: 0,
            },
            &[0x33; 4500],
            now,
        )
        .expect("shards");
    let (k, _) = shards.shards();
    let mut packets = Vec::new();
    while !shards.is_sent() {
        packets.extend(attempt.seal_burst(&mut shards, now));
    }
    for (idx, pkt) in packets.iter().enumerate() {
        if idx == 1 || idx >= k {
            continue;
        }
        assert!(p2p.page_datagram(pkt).frames.is_empty());
    }
    p2p.now += 25 * MS;
    let probe = p2p.page.datagram_timer(p2p.now);
    let now = p2p.now;
    let got_retx = probe.datagrams.iter().any(|pkt| {
        matches!(
            p2p.lane
                .attempt()
                .expect("open")
                .take(&mut pkt.clone(), now),
            HostEvent::Retransmit(_)
        )
    });
    assert!(
        got_retx,
        "live 2 ms PING.srtt_us must override 150 ms handshake seed and enable NACK"
    );

    // (b) Upward update: 10 ms seed -> 400 ms live host PING.srtt_us scales silence timeout to 3.2 s.
    let mut wan = Rig::new();
    wan.page.set_datagram_srtt_us(10 * MS);
    assert_eq!(wan.answer(0), LaneStep::Answered);
    let base = wan.now;
    let mut pings = Vec::new();
    for i in 0..5u64 {
        let sent = base + i * 20 * MS;
        let ping = wan
            .lane
            .attempt()
            .expect("open")
            .next_ping(sent)
            .expect("probe PING");
        pings.push((sent, ping));
    }
    let mut pongs = Vec::new();
    for (sent, mut ping) in pings {
        let pong = wan
            .page
            .datagram(&mut ping, sent + 200 * MS)
            .datagrams
            .pop()
            .expect("probe PONG");
        pongs.push((sent, pong));
    }
    for (sent, mut pong) in pongs {
        assert!(matches!(
            wan.lane
                .attempt()
                .expect("open")
                .take(&mut pong, sent + 400 * MS),
            HostEvent::RoundTrip(rtt) if rtt == 400 * MS
        ));
    }
    wan.now = base + 480 * MS;
    let poll_now = wan.now;
    assert_eq!(
        wan.lane
            .attempt()
            .expect("open")
            .poll(poll_now, Some(400 * MS)),
        Some(Verdict::Pass)
    );
    wan.switch();
    // Keepalive PING carries host's measured 400 ms srtt_us to page.
    let keepalive_at = wan.now + 250 * MS;
    let mut keepalive = wan
        .lane
        .attempt()
        .expect("open")
        .next_ping(keepalive_at)
        .expect("keepalive PING");
    let page_recv = keepalive_at + 200 * MS;
    let _ = wan.page.datagram(&mut keepalive, page_recv);
    assert_eq!(wan.page.datagram_stats().srtt_us, 400 * MS);
    assert!(
        wan.page
            .datagram_timer(page_recv + 2_500 * MS)
            .stream
            .is_none(),
        "400 ms live srtt must extend silence timeout past 2 s"
    );
    assert!(
        wan.page
            .datagram_timer(page_recv + 3_200 * MS)
            .stream
            .is_some(),
        "silence must fire at 8 * 400 ms = 3.2 s"
    );
}

/// M23: bundled `[seq-1, seq]` audio deduplicates reordered pairs without duplicating `rest` or
/// dropping missing `seq-1`, and honours `SOUND_FLAG_RESET` when the solo reset packet was dropped.
#[test]
fn datagram_audio_dedup_handles_reordered_pairs_and_dropped_solo_reset() {
    let sound = |seq, capture_us, reset| {
        encode_sound(&Sound {
            seq,
            capture_us,
            reset,
            pause: false,
            opus: vec![seq as u8; 40],
        })
        .expect("sound")
    };
    let mut rig = Rig::new();
    assert_eq!(rig.answer(0), LaneStep::Answered);
    rig.probe();
    rig.switch();
    rig.datagram_frame(true, |_| true);

    let p1 = rig
        .lane
        .attempt()
        .unwrap()
        .audio(&sound(1, 10 * MS, true))
        .unwrap();
    let p2 = rig
        .lane
        .attempt()
        .unwrap()
        .audio(&sound(2, 20 * MS, false))
        .unwrap();
    let p3 = rig
        .lane
        .attempt()
        .unwrap()
        .audio(&sound(3, 30 * MS, false))
        .unwrap();
    let p4 = rig
        .lane
        .attempt()
        .unwrap()
        .audio(&sound(4, 40 * MS, false))
        .unwrap();
    let p5 = rig
        .lane
        .attempt()
        .unwrap()
        .audio(&sound(5, 50 * MS, false))
        .unwrap();
    let p6 = rig
        .lane
        .attempt()
        .unwrap()
        .audio(&sound(6, 60 * MS, false))
        .unwrap();

    assert_eq!(
        rig.page_datagram(&p1)
            .sounds
            .iter()
            .map(|s| s.seq)
            .collect::<Vec<_>>(),
        [1]
    );
    assert_eq!(
        rig.page_datagram(&p2)
            .sounds
            .iter()
            .map(|s| s.seq)
            .collect::<Vec<_>>(),
        [2]
    );
    assert_eq!(
        rig.page_datagram(&p3)
            .sounds
            .iter()
            .map(|s| s.seq)
            .collect::<Vec<_>>(),
        [3]
    );
    // Drop p4 ([3, 4]); deliver p6 ([5, 6]) BEFORE p5 ([4, 5]).
    drop(p4);
    assert_eq!(
        rig.page_datagram(&p6)
            .sounds
            .iter()
            .map(|s| s.seq)
            .collect::<Vec<_>>(),
        [5, 6]
    );
    assert_eq!(
        rig.page_datagram(&p5)
            .sounds
            .iter()
            .map(|s| s.seq)
            .collect::<Vec<_>>(),
        [4],
        "reordered [4, 5] must recover missing 4 without duplicating 5"
    );

    // Drop solo reset packet (seq=1, new capture_us epoch); bundled [1(reset), 2] must emit both.
    let r1 = rig
        .lane
        .attempt()
        .unwrap()
        .audio(&sound(1, 900 * MS, true))
        .unwrap();
    let r2 = rig
        .lane
        .attempt()
        .unwrap()
        .audio(&sound(2, 910 * MS, false))
        .unwrap();
    drop(r1);
    let out = rig.page_datagram(&r2);
    assert_eq!(out.sounds.iter().map(|s| s.seq).collect::<Vec<_>>(), [1, 2]);
    assert!(out.sounds[0].reset);
    assert!(!out.sounds[1].reset);
}

/// M20: passing a non-input `Media` to `datagram_send_input` returns `Err` without stalling the
/// datagram input lane or poisoning `pending_input_fallback`.
#[test]
fn datagram_send_input_rejects_non_input_media_without_stalling_or_poisoning() {
    let mut rig = Rig::with_caps(HOST_CAP_DATAGRAM_INPUT);
    assert_eq!(rig.answer(0), LaneStep::Answered);
    rig.probe();
    rig.switch();
    assert!(rig.page.can_send_datagram_input());

    assert!(rig
        .page
        .datagram_send_input(Media::Listen, rig.now)
        .is_err());
    assert!(rig.page.can_send_datagram_input());
    assert!(!rig.page.has_input_fallback());

    let key = Media::Key(Key {
        key: PhysicalKey::new(0x04).unwrap(),
        transition: KeyTransition::Down,
    });
    let out = rig
        .page
        .datagram_send_input(key, rig.now)
        .expect("real input still sends");
    assert_eq!(out.datagrams.len(), 1);
    assert!(out.stream_inputs.is_empty());
}

/// Item #4: initial probe PING/PONG remain full-MTU; post-probe keepalive, tail (`50 ms`), and
/// steady-video E2E RTT refresh (`1.5 s`) PING/PONGs negotiate compact 64 B packets preserving
/// strict `PONG_len <= PING_len`, with a full-MTU PMTUD probe every `5 s` when idle and fresh E2E
/// `srtt_us` updates during continuous >= 21 fps video.
#[test]
fn compact_post_probe_ping_pong_with_5s_pmtud_and_steady_video_e2e_rtt_refresh() {
    let mut rig = Rig::new();
    assert_eq!(rig.answer(0), LaneStep::Answered);
    let mtu = usize::from(rig.lane.attempt().expect("open").size());

    // 1) Initial 5 probe PINGs and PONGs stay full-MTU to validate PMTU.
    for _ in 0..5 {
        rig.now += 20 * MS;
        let now = rig.now;
        let ping = rig
            .lane
            .attempt()
            .unwrap()
            .next_ping(now)
            .expect("probe PING");
        assert_eq!(ping.len(), mtu, "probe PING must stay full-MTU");
        let pong = rig
            .page_datagram(&ping)
            .datagrams
            .pop()
            .expect("probe PONG");
        assert_eq!(pong.len(), mtu, "probe PONG mirrors full-MTU PING");
        rig.now += 2 * MS;
        let recv = rig.now;
        assert!(matches!(
            rig.lane.attempt().unwrap().take(&mut pong.clone(), recv),
            HostEvent::RoundTrip(_)
        ));
    }
    let poll_now = rig.now;
    assert_eq!(
        rig.lane.attempt().unwrap().poll(poll_now, Some(LEAST_RTT)),
        Some(Verdict::Pass)
    );
    rig.switch();

    // 2) Post-probe keepalive uses compact 64 B PING and 64 B PONG (PONG_len <= PING_len).
    rig.now += KEEPALIVE;
    let keepalive_at = rig.now;
    let keepalive = rig
        .lane
        .attempt()
        .unwrap()
        .next_ping(keepalive_at)
        .expect("keepalive PING");
    assert_eq!(keepalive.len(), COMPACT_PING_LEN);
    let keepalive_pong = rig
        .page_datagram(&keepalive)
        .datagrams
        .pop()
        .expect("compact PONG");
    assert_eq!(keepalive_pong.len(), COMPACT_PING_LEN);
    assert!(keepalive_pong.len() <= keepalive.len());
    assert!(matches!(
        rig.lane
            .attempt()
            .unwrap()
            .take(&mut keepalive_pong.clone(), keepalive_at + 2 * MS),
        HostEvent::RoundTrip(_)
    ));

    // 3) Idle for 5 s (PMTUD_PROBE_INTERVAL) triggers 1 full-MTU PMTUD probe PING + full-MTU PONG,
    // then immediately returns to compact 64 B keepalives.
    let mut fullsize_probes = 0usize;
    let mut compact_keepalives = 0usize;
    for _ in 0..22 {
        rig.now += KEEPALIVE;
        let t = rig.now;
        let ping = rig.lane.attempt().unwrap().next_ping(t).expect("PING");
        let pong = rig.page_datagram(&ping).datagrams.pop().expect("PONG");
        assert!(pong.len() <= ping.len(), "anti-amplification invariant");
        assert_eq!(pong.len(), ping.len());
        if ping.len() == mtu {
            fullsize_probes += 1;
        } else {
            assert_eq!(ping.len(), COMPACT_PING_LEN);
            compact_keepalives += 1;
        }
        assert!(matches!(
            rig.lane
                .attempt()
                .unwrap()
                .take(&mut pong.clone(), t + 2 * MS),
            HostEvent::RoundTrip(_)
        ));
    }
    assert_eq!(
        fullsize_probes, 1,
        "exactly one 5 s PMTUD full-MTU probe over 5.5 s idle"
    );
    assert!(compact_keepalives >= 20);

    // 4) Tail PING (`TAIL_PING_AFTER = 50 ms`) after a frame is compact 64 B.
    assert_eq!(rig.datagram_frame(true, |_| true).frames.len(), 1);
    rig.now += TAIL_PING_AFTER;
    let tail_at = rig.now;
    let tail_ping = rig
        .lane
        .attempt()
        .unwrap()
        .next_ping(tail_at)
        .expect("tail PING");
    assert_eq!(tail_ping.len(), COMPACT_PING_LEN);
    let tail_pong = rig
        .page_datagram(&tail_ping)
        .datagrams
        .pop()
        .expect("tail PONG");
    assert_eq!(tail_pong.len(), COMPACT_PING_LEN);
    assert!(matches!(
        rig.lane
            .attempt()
            .unwrap()
            .take(&mut tail_pong.clone(), tail_at + 2 * MS),
        HostEvent::RoundTrip(_)
    ));

    // 5) Steady 30 fps video (every 33 ms < 50 ms TAIL_PING_AFTER) still fires compact 64 B
    // E2E RTT refresh PINGs every 1.5 s (no full-MTU PMTUD PING since VIDEO flows) and updates
    // the page's E2E `srtt_us` when true network RTT shifts from 2 ms -> 80 ms.
    let mut steady_pings = 0usize;
    for _ in 0..180 {
        rig.now += 33 * MS;
        assert_eq!(rig.datagram_frame(false, |_| true).frames.len(), 1);
        let t = rig.now;
        if let Some(ping) = rig.lane.attempt().unwrap().next_ping(t) {
            assert_eq!(
                ping.len(),
                COMPACT_PING_LEN,
                "steady video refresh PING must stay compact 64 B while VIDEO shards flow"
            );
            steady_pings += 1;
            let pong = rig
                .page
                .datagram(&mut ping.clone(), t + 40 * MS)
                .datagrams
                .pop()
                .expect("compact refresh PONG");
            assert_eq!(pong.len(), COMPACT_PING_LEN);
            assert!(matches!(
                rig.lane
                    .attempt()
                    .unwrap()
                    .take(&mut pong.clone(), t + 80 * MS),
                HostEvent::RoundTrip(rtt) if rtt == 80 * MS
            ));
        }
    }
    assert!(
        (3..=5).contains(&steady_pings),
        "expected ~4 E2E refresh PINGs over ~6 s at {E2E_RTT_PING_INTERVAL} us interval (got {steady_pings})"
    );
    assert!(
        rig.page.datagram_stats().srtt_us > 15 * MS,
        "steady-video compact PINGs must refresh page E2E srtt_us upward toward 80 ms (got {})",
        rig.page.datagram_stats().srtt_us
    );
}

/// Item #8 + Item #2: 1-leg carrier RTT (`set_datagram_carrier_rtt_us`) stays strictly isolated
/// from E2E `srtt_us`, `INPUT_ACK` refreshes E2E `srtt_us`, and host + page coordinate NACK
/// retention past 8 frames at 60 fps WAN while preserving `RETX_HISTORY_BYTES = 2 MiB`.
#[test]
fn carrier_rtt_isolated_from_e2e_input_refreshes_srtt_and_coordinated_nack_survives_wan_60fps() {
    let mut rig = Rig::with_caps(HOST_CAP_DATAGRAM_INPUT | HOST_CAP_DATAGRAM_NACK);
    assert_eq!(rig.answer(0), LaneStep::Answered);

    // Probe at 80 ms E2E RTT.
    for _ in 0..5 {
        rig.now += 20 * MS;
        let sent = rig.now;
        let ping = rig.lane.attempt().unwrap().next_ping(sent).expect("probe");
        let pong = rig
            .page
            .datagram(&mut ping.clone(), sent + 40 * MS)
            .datagrams
            .pop()
            .expect("pong");
        assert!(matches!(
            rig.lane
                .attempt()
                .unwrap()
                .take(&mut pong.clone(), sent + 80 * MS),
            HostEvent::RoundTrip(80_000)
        ));
    }
    rig.now += 80 * MS;
    let poll_now = rig.now;
    assert_eq!(
        rig.lane.attempt().unwrap().poll(poll_now, Some(80 * MS)),
        Some(Verdict::Pass)
    );
    rig.switch();
    assert_eq!(rig.page.datagram_stats().srtt_us, 80 * MS);

    // 1-leg carrier RTT (4 ms to relay PoP) must NEVER overwrite established 80 ms E2E srtt_us!
    rig.page.set_datagram_carrier_rtt_us(4 * MS);
    assert_eq!(rig.page.datagram_carrier_rtt_us(), Some(4 * MS));
    assert_eq!(
        rig.page.datagram_stats().srtt_us,
        80 * MS,
        "1-leg carrier RTT must not clobber E2E srtt_us"
    );

    // Sending an input and receiving INPUT_ACK after 64 ms refreshes E2E srtt_us from InputSender.
    let key = Media::Key(Key {
        key: PhysicalKey::new(0x04).unwrap(),
        transition: KeyTransition::Down,
    });
    let sent_at = rig.now;
    let out = rig.page.datagram_send_input(key, sent_at).expect("input");
    let HostEvent::Input { ack, .. } = rig
        .lane
        .attempt()
        .unwrap()
        .take(&mut out.datagrams[0].clone(), sent_at + 32 * MS)
    else {
        panic!("expected HostEvent::Input");
    };
    rig.now = sent_at + 64 * MS;
    rig.page_datagram(&ack);
    assert_eq!(
        rig.page.datagram_stats().srtt_us,
        64 * MS,
        "INPUT_ACK must refresh E2E srtt_us"
    );

    // Coordinated 60 fps WAN recovery (set back to 80 ms E2E + establish 16.67 ms cadence):
    // both host retx_history_limit and page reassembly expand > 8 frames so dropping shard 1 of
    // frame `target` still gets repaired by host VIDEO_RETX even after 9 newer frames were sent!
    rig.page.set_datagram_srtt_us(80 * MS);
    let prefix = |key| FramePrefix {
        width: 64,
        height: 48,
        codec: VideoCodec::H264,
        key,
        capture_us: 0,
    };
    for i in 0..8 {
        rig.now += 16_667;
        let id = rig.next_frame;
        rig.next_frame += 1;
        let now = rig.now;
        let attempt = rig.lane.attempt().unwrap();
        let mut shards = attempt
            .frame(id, prefix(i == 0), &[id as u8; 2500], now)
            .unwrap();
        let mut pkts = Vec::new();
        while !shards.is_sent() {
            pkts.extend(attempt.seal_burst(&mut shards, now));
        }
        for pkt in pkts {
            let _ = rig.page.datagram(&mut pkt.clone(), now);
        }
    }
    assert!(
        rig.lane.attempt().unwrap().retx_history_limit() > 8,
        "host NACK history limit must expand past 8 frames at 60 fps @ 80 ms RTT"
    );

    // Send target frame with shard 1 + parity dropped, then send 8 newer frames (total 9 frames
    // in host history and page reassembly — would have been evicted at the old fixed 8-frame cap!).
    rig.now += 16_667;
    let target_id = rig.next_frame;
    rig.next_frame += 1;
    let target_t = rig.now;
    let (target_k, target_pkts) = {
        let attempt = rig.lane.attempt().unwrap();
        let mut shards = attempt
            .frame(target_id, prefix(false), &[0x77; 4500], target_t)
            .unwrap();
        let (k, _) = shards.shards();
        let mut pkts = Vec::new();
        while !shards.is_sent() {
            pkts.extend(attempt.seal_burst(&mut shards, target_t));
        }
        (k, pkts)
    };
    for (idx, pkt) in target_pkts.iter().enumerate() {
        if idx == 1 || idx >= target_k {
            continue;
        }
        let _ = rig.page.datagram(&mut pkt.clone(), target_t);
    }
    for _ in 0..8 {
        rig.now += 16_667;
        let id = rig.next_frame;
        rig.next_frame += 1;
        let now = rig.now;
        let pkts = {
            let attempt = rig.lane.attempt().unwrap();
            let mut shards = attempt
                .frame(id, prefix(false), &[0x11; 2500], now)
                .unwrap();
            let mut pkts = Vec::new();
            while !shards.is_sent() {
                pkts.extend(attempt.seal_burst(&mut shards, now));
            }
            pkts
        };
        for pkt in pkts {
            let _ = rig.page.datagram(&mut pkt.clone(), now);
        }
    }
    // Page timer emits NACK for `target_id` -> host still retains `target_id` and sends VIDEO_RETX!
    let timer_out = rig.page.datagram_timer(rig.now);
    let now = rig.now;
    let mut retx = Vec::new();
    for pkt in &timer_out.datagrams {
        if let HostEvent::Retransmit(list) = rig.lane.attempt().unwrap().take(&mut pkt.clone(), now)
        {
            retx.extend(list);
        }
    }
    assert!(
        !retx.is_empty(),
        "coordinated >8-frame retention must keep target frame in host history for 1-round NACK"
    );
    let mut recovered_ids = Vec::new();
    for pkt in &retx {
        recovered_ids.extend(
            rig.page
                .datagram(&mut pkt.clone(), now + 40 * MS)
                .frames
                .into_iter()
                .map(|v| v.frame),
        );
    }
    assert!(
        recovered_ids.contains(&target_id),
        "target frame {target_id} must complete via VIDEO_RETX without IDR (got {recovered_ids:?})"
    );
    assert_eq!(rig.page.datagram_stats().loss_events, 0);
}

/// Item #6 + Item #14: `FrameShards` & `HostCounts` report exact sealed wire bytes per category,
/// `FeedbackSignals` exposes completion/shard-byte accessors, and `[seq-1, seq]` audio redundancy
/// defaults ON, disables only after >= 4 s of fresh proven-clean feedback, and immediately turns
/// back ON on stale feedback (still screen), lost shards, lost PING, NACK, RECOVER, or
/// `note_audio_drop`.
#[test]
fn exact_wire_bytes_feedback_accessors_and_adaptive_audio_redundancy() {
    let sound = |seq: u32| {
        encode_sound(&Sound {
            seq,
            capture_us: u64::from(seq) * 20 * MS,
            reset: seq == 1,
            pause: false,
            opus: vec![seq as u8; 40],
        })
        .expect("sound")
    };
    let mut rig = Rig::with_caps(HOST_CAP_DATAGRAM_NACK);
    assert_eq!(rig.answer(0), LaneStep::Answered);
    rig.probe();
    rig.switch();
    let mtu = rig.lane.attempt().unwrap().size();

    // 1) Exact sealed wire bytes on FrameShards & HostCounts.
    let prefix = FramePrefix {
        width: 64,
        height: 48,
        codec: VideoCodec::H264,
        key: true,
        capture_us: 0,
    };
    let id = rig.next_frame;
    rig.next_frame += 1;
    let now = rig.now;
    let mut shards = rig
        .lane
        .attempt()
        .unwrap()
        .frame(id, prefix, &[0x55; 3000], now)
        .unwrap();
    let (k, m) = shards.shards();
    assert_eq!(shards.datagram_size(), mtu);
    assert_eq!(shards.wire_bytes(), (k + m) as u64 * u64::from(mtu));
    assert_eq!(shards.sealed_shards(), 0);
    assert_eq!(shards.remaining_shards(), k + m);
    let burst = rig.lane.attempt().unwrap().seal_burst(&mut shards, now);
    let burst_bytes: u64 = burst.iter().map(|p| p.len() as u64).sum();
    assert_eq!(burst_bytes, shards.wire_bytes());
    assert_eq!(shards.sealed_shards(), k + m);
    assert_eq!(
        rig.lane.attempt().unwrap().counts().video_bytes,
        burst_bytes
    );
    assert_eq!(
        rig.lane.attempt().unwrap().counts().parity_bytes,
        m as u64 * u64::from(mtu)
    );
    for pkt in &burst {
        let _ = rig.page_datagram(pkt);
    }

    // 2) Audio redundancy is ON by default before proven-clean feedback.
    let s1 = sound(1);
    let s2 = sound(2);
    let solo_expected_len = s2.len() + 28; // OVERHEAD = 28
    let p1 = rig.lane.attempt().unwrap().audio_at(&s1, rig.now).unwrap();
    let p2 = rig.lane.attempt().unwrap().audio_at(&s2, rig.now).unwrap();
    assert_eq!(p1.len(), s1.len() + 28, "reset packet is always solo");
    assert_eq!(
        p2.len(),
        s1.len() + s2.len() + 28,
        "default ON bundles [seq-1, seq]"
    );

    // 3) Feed 5 s of clean frames + retiring FEEDBACK (zero loss, zero lost PINGs).
    // Verify `FeedbackSignals` exposes `last_complete_frame_id` & `frames_complete`.
    let drive_clean_5s = |rig: &mut Rig| {
        let mut last_signals = None;
        for _ in 0..25 {
            rig.now += 200 * MS;
            let out = rig.datagram_frame(false, |_| true);
            let timer = rig.page.datagram_timer(rig.now);
            let t = rig.now;
            for pkt in out.datagrams.iter().chain(&timer.datagrams) {
                if let HostEvent::Feedback(sig) =
                    rig.lane.attempt().unwrap().take(&mut pkt.clone(), t)
                {
                    last_signals = Some(sig);
                }
            }
            // Keep PINGs answered so no lost PING triggers impairment.
            if let Some(ping) = rig.lane.attempt().unwrap().next_ping(t) {
                if let Some(pong) = rig.page_datagram(&ping).datagrams.pop() {
                    let _ = rig
                        .lane
                        .attempt()
                        .unwrap()
                        .take(&mut pong.clone(), t + 2 * MS);
                }
            }
        }
        last_signals
    };
    let mut seq = 3u32;
    let sig = drive_clean_5s(&mut rig).expect("clean feedback applied");
    assert!(sig.last_complete_frame_id() >= 10);
    assert!(sig.frames_complete() >= 10);
    // After >= 4 s of fresh proven-clean feedback, audio redundancy turns OFF (solo packet!).
    assert!(!rig.lane.attempt().unwrap().is_audio_redundant(rig.now));
    let clean_pkt = rig
        .lane
        .attempt()
        .unwrap()
        .audio_at(&sound(seq), rig.now)
        .unwrap();
    seq += 1;
    assert_eq!(
        clean_pkt.len(),
        solo_expected_len,
        "proven-clean link (>= 4 s fresh feedback, zero loss) must disable audio bundling"
    );
    // Double check consecutive packet is ALSO solo while still clean.
    let clean_pkt2 = rig
        .lane
        .attempt()
        .unwrap()
        .audio_at(&sound(seq), rig.now + 20 * MS)
        .unwrap();
    seq += 1;
    assert_eq!(clean_pkt2.len(), solo_expected_len);

    // 4) Local audio send drop (`note_audio_drop`) immediately forces redundancy back ON!
    rig.lane
        .attempt()
        .unwrap()
        .note_audio_drop(rig.now + 25 * MS);
    let after_drop = rig
        .lane
        .attempt()
        .unwrap()
        .audio_at(&sound(seq), rig.now + 40 * MS)
        .unwrap();
    seq += 1;
    assert!(
        after_drop.len() > solo_expected_len,
        "note_audio_drop must immediately force [seq-1, seq] audio bundling ON"
    );

    // 5) Re-establish proven-clean state (5 s), verify a single lost shard (even RS-FEC recovered!)
    // immediately forces redundancy back ON; then re-establish clean state and verify lost PING
    // and stale feedback (still screen > 2 s) each force redundancy back ON!
    drive_clean_5s(&mut rig);
    let clean_again = rig
        .lane
        .attempt()
        .unwrap()
        .audio_at(&sound(seq), rig.now)
        .unwrap();
    seq += 1;
    assert_eq!(clean_again.len(), solo_expected_len);

    // 5a) Drop 1 data shard (RS-FEC recovers the frame, `frames_recovered` increments) -> feedback
    // immediately forces audio bundling back ON.
    rig.now += 200 * MS;
    let recovered = rig.datagram_frame(false, |idx| idx != 0);
    assert_eq!(recovered.frames.len(), 1);
    let t = rig.now;
    for pkt in &recovered.datagrams {
        let _ = rig.lane.attempt().unwrap().take(&mut pkt.clone(), t);
    }
    let after_lost_shard = rig
        .lane
        .attempt()
        .unwrap()
        .audio_at(&sound(seq), t + 20 * MS)
        .unwrap();
    seq += 1;
    assert!(
        after_lost_shard.len() > solo_expected_len,
        "lost shard (even RS-FEC recovered) must immediately force audio bundling ON"
    );

    // 5b) Re-establish clean state, drop one post-probe PING -> after ping_loss_timeout (250 ms)
    // audio bundling immediately turns back ON.
    drive_clean_5s(&mut rig);
    let clean_before_ping = rig
        .lane
        .attempt()
        .unwrap()
        .audio_at(&sound(seq), rig.now)
        .unwrap();
    seq += 1;
    assert_eq!(clean_before_ping.len(), solo_expected_len);
    let dropped_ping_at = rig.now + KEEPALIVE;
    assert!(
        rig.lane
            .attempt()
            .unwrap()
            .next_ping(dropped_ping_at)
            .is_some(),
        "keepalive PING sent and intentionally dropped"
    );
    assert!(
        rig.lane
            .attempt()
            .unwrap()
            .is_audio_redundant(dropped_ping_at + 300 * MS),
        "is_audio_redundant must reflect timed-out post-probe PING immediately"
    );
    let after_lost_ping = rig
        .lane
        .attempt()
        .unwrap()
        .audio_at(&sound(seq), dropped_ping_at + 300 * MS)
        .unwrap();
    seq += 1;
    assert!(
        after_lost_ping.len() > solo_expected_len,
        "unanswered/lost post-probe PING must force audio bundling ON"
    );

    // 5c) Re-establish clean state, then go idle > 2 s (still screen -> stale feedback) -> ON.
    drive_clean_5s(&mut rig);
    let clean_before_idle = rig
        .lane
        .attempt()
        .unwrap()
        .audio_at(&sound(seq), rig.now)
        .unwrap();
    seq += 1;
    assert_eq!(clean_before_idle.len(), solo_expected_len);
    let stale_pkt = rig
        .lane
        .attempt()
        .unwrap()
        .audio_at(&sound(seq), rig.now + 2_500 * MS)
        .unwrap();
    seq += 1;
    assert!(
        stale_pkt.len() > solo_expected_len,
        "stale feedback (still screen) must force audio bundling ON"
    );

    // 6) Verify HostCounts invariant: total bytes == sum of all per-category sealed wire bytes.
    let counts = rig.lane.attempt().unwrap().counts();
    assert_eq!(
        counts.bytes,
        counts.video_bytes
            + counts.retx_bytes
            + counts.ping_bytes
            + counts.audio_bytes
            + counts.input_ack_bytes
    );
    assert!(counts.audio_bytes > 0 && counts.ping_bytes > 0);
    let _ = seq;
}
