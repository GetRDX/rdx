use std::time::{Duration, Instant, SystemTime};

use rdx_guest::{
    answer_web, guest::Dial, host::Hello, judge, refusal_frame, web_keypair, Control, Deadline,
    GuestAnswer, GuestLink, GuestRefusal, GuestRequest, GuestViewport, HandshakeError, HostHello,
    Judgment, LinkId, LiveLink, Now, Psk, WebKeys, HOST_CAP_VIEWPORT, MAX_MESSAGE, NO_PASSWORD,
};
use rdx_protocol::HostInstance;

const BASE32: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

fn instance() -> HostInstance {
    "ab".repeat(32).parse().expect("64 hex characters")
}

fn hello(session: u8) -> HostHello {
    HostHello {
        instance: instance(),
        session: [session; 32],
    }
}

fn request(input: bool) -> GuestRequest {
    GuestRequest::new(input)
}

fn wall() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000)
}

/// A link that ends 60 seconds after `start` on both clocks.
fn held(link: &GuestLink, control: Control, start: Instant) -> LiveLink {
    let deadline = Deadline::new(
        start + Duration::from_secs(60),
        wall() + Duration::from_secs(60),
    );
    LiveLink::new(Psk::of(link), control, deadline)
}

fn judged(link: &GuestLink) -> Judgment {
    let start = Instant::now();
    let live = held(link, Control::Input, start);
    judge(
        Some(&live),
        Now {
            mono: start,
            wall: wall(),
        },
    )
    .expect("a live link")
}

/// What a dialler who saw the id in a path but not the fragment can send.
fn message_1_without_the_secret(link: &GuestLink) -> Vec<u8> {
    let guess = GuestLink::mint().expect("random source");
    let forged = GuestLink::parse(link.id().text().as_bytes(), guess.fragment().as_bytes())
        .expect("a well-formed link");
    Dial::start(&forged).unwrap().1
}

#[test]
fn the_path_id_is_the_segment_and_nothing_around_it() {
    let link = GuestLink::mint().expect("random source");
    let text = link.id().text();
    assert_eq!(LinkId::parse(text.as_bytes()).unwrap(), link.id());
    let url = format!("https://getrdx.io/g/{text}");
    assert!(LinkId::parse(url.as_bytes()).is_err());
    assert_eq!(link.id().short().as_str(), &text[..4]);

    let mut padded = text.clone().into_bytes();
    let last = padded.last_mut().unwrap();
    let value = BASE32.iter().position(|byte| byte == last).unwrap();
    *last = BASE32[value | 1];
    for other in [
        padded,
        Vec::new(),
        text.as_bytes()[..25].to_vec(),
        format!("{text}A").into_bytes(),
        text.to_ascii_lowercase().into_bytes(),
    ] {
        assert!(LinkId::parse(&other).is_err(), "{other:?}");
    }
}

#[test]
fn a_fragment_is_only_the_secret() {
    let link = GuestLink::mint().expect("random source");
    let fragment = link.fragment();
    let parsed = GuestLink::parse(link.id().text().as_bytes(), fragment.as_bytes()).unwrap();
    assert_eq!(parsed.id(), link.id());
    assert!(Hello::read(&Dial::start(&parsed).unwrap().1)
        .unwrap()
        .answer(&judged(&link), &hello(1))
        .is_ok());

    let lower = fragment.to_ascii_lowercase();
    assert!(GuestLink::parse(link.id().text().as_bytes(), lower.as_bytes()).is_err());
    let mut padded = fragment.to_string();
    padded.push('=');
    assert!(GuestLink::parse(link.id().text().as_bytes(), padded.as_bytes()).is_err());

    let mut trailing = fragment.to_string().into_bytes();
    let last = trailing.last_mut().unwrap();
    let value = BASE32.iter().position(|byte| byte == last).unwrap();
    *last = BASE32[value | 1];
    assert!(GuestLink::parse(link.id().text().as_bytes(), &trailing).is_err());

    let combined = format!("{}{}", link.id().text(), fragment.as_str());
    assert!(GuestLink::parse(link.id().text().as_bytes(), combined.as_bytes()).is_err());
}

#[test]
fn a_completed_handshake_binds_one_connection() {
    let link = GuestLink::mint().expect("random source");
    let (dial, message1) = Dial::start(&link).unwrap();
    let (answering, message2) = Hello::read(&message1)
        .unwrap()
        .answer(&judged(&link), &hello(4))
        .unwrap();
    let (mut guest, seen, proof) = dial.finish(&message2, request(true)).unwrap();
    assert_eq!(seen.instance, instance());
    assert_eq!(seen.session, [4; 32]);
    let (mut host, asked) = answering.confirm(&proof).unwrap();
    assert_eq!(asked, request(true));
    assert_eq!(guest.binding(), host.binding());
    let sealed = guest.seal(b"screen").unwrap();
    assert_eq!(host.open(&sealed).unwrap(), b"screen");
}

#[test]
fn a_replayed_message_1_completes_nothing() {
    let link = GuestLink::mint().expect("random source");
    let (dial, message1) = Dial::start(&link).unwrap();
    let (_first, message2) = Hello::read(&message1)
        .unwrap()
        .answer(&judged(&link), &hello(1))
        .unwrap();
    let (_guest, _, proof) = dial.finish(&message2, request(false)).unwrap();

    let (replay, replay_reply) = Hello::read(&message1)
        .unwrap()
        .answer(&judged(&link), &hello(2))
        .unwrap();
    assert!(matches!(
        replay.confirm(&proof),
        Err(HandshakeError::Failed)
    ));

    let (other, _) = Dial::start(&link).unwrap();
    assert!(other.finish(&replay_reply, request(false)).is_err());
}

#[test]
fn a_message_3_from_one_connection_fails_on_another() {
    let link = GuestLink::mint().expect("random source");
    let (dial_a, message_a) = Dial::start(&link).unwrap();
    let (dial_b, message_b) = Dial::start(&link).unwrap();
    let (answer_a, reply_a) = Hello::read(&message_a)
        .unwrap()
        .answer(&judged(&link), &hello(1))
        .unwrap();
    let (answer_b, reply_b) = Hello::read(&message_b)
        .unwrap()
        .answer(&judged(&link), &hello(2))
        .unwrap();
    let (_guest_a, _, proof_a) = dial_a.finish(&reply_a, request(false)).unwrap();
    let (_guest_b, _, proof_b) = dial_b.finish(&reply_b, request(true)).unwrap();
    assert!(matches!(
        answer_a.confirm(&proof_b),
        Err(HandshakeError::Failed)
    ));
    assert!(matches!(
        answer_b.confirm(&proof_a),
        Err(HandshakeError::Failed)
    ));
}

#[test]
fn a_wrong_secret_fails_at_message_1() {
    let link = GuestLink::mint().expect("random source");
    let other = GuestLink::mint().expect("random source");
    let (_dial, message1) = Dial::start(&link).unwrap();
    let opened = Hello::read(&message1)
        .unwrap()
        .answer(&judged(&other), &hello(1));
    assert!(matches!(opened, Err(GuestRefusal::Unproven)));
}

#[test]
fn a_changed_link_id_fails() {
    let link = GuestLink::mint().expect("random source");
    let other = GuestLink::mint().expect("random source");
    let (_dial, mut message1) = Dial::start(&link).unwrap();
    message1[1..17].copy_from_slice(&other.id().as_bytes());
    let hello_msg = Hello::read(&message1).unwrap();
    assert_eq!(hello_msg.link(), other.id());
    let opened = hello_msg.answer(&judged(&other), &hello(1));
    assert!(matches!(opened, Err(GuestRefusal::Unproven)));
}

#[test]
fn a_refusal_frame_opens_nothing() {
    let link = GuestLink::mint().expect("random source");
    let (dial, _) = Dial::start(&link).unwrap();
    let error = match dial.finish(refusal_frame(), request(false)) {
        Err(error) => error,
        Ok(_) => panic!("a refusal frame opened a channel"),
    };
    assert_eq!(error, HandshakeError::Refused);
    assert!(refusal_frame().len() < 48);
}

#[test]
fn a_guest_is_told_one_sentence_whatever_failed() {
    for error in [
        HandshakeError::Refused,
        HandshakeError::Malformed,
        HandshakeError::Failed,
    ] {
        assert_eq!(error.to_string(), rdx_words::guest::LINK_OPENS_NOTHING);
    }
}

#[test]
fn a_message_1_the_host_cannot_read_is_malformed() {
    let link = GuestLink::mint().expect("random source");
    let (_dial, message1) = Dial::start(&link).unwrap();
    let mut versioned = message1.clone();
    versioned[0] = 2;
    let mut oversize = message1.clone();
    oversize.resize(MAX_MESSAGE + 1, 0);
    for unreadable in [
        versioned,
        message1[..message1.len() - 1].to_vec(),
        oversize,
        Vec::new(),
    ] {
        assert!(matches!(
            Hello::read(&unreadable),
            Err(HandshakeError::Malformed)
        ));
    }
}

#[test]
fn view_only_clears_a_request_for_input() {
    let asked = request(true);
    assert_eq!(
        GuestAnswer::settle(Control::ViewOnly, asked),
        GuestAnswer::Accepted { input: false }
    );
    assert_eq!(
        GuestAnswer::settle(Control::Input, asked),
        GuestAnswer::Accepted { input: true }
    );
    assert_eq!(
        GuestAnswer::settle(Control::Input, request(false)),
        GuestAnswer::Accepted { input: false }
    );
    assert_eq!(GuestAnswer::Busy.bytes(), [1, 0]);
    assert!(GuestAnswer::read(&[1, 1]).is_err());
    assert_eq!(
        GuestAnswer::read(&GuestAnswer::Unavailable.bytes()).unwrap(),
        GuestAnswer::Unavailable
    );
}

#[test]
fn either_clock_passing_ends_the_link() {
    let link = GuestLink::mint().expect("random source");
    let start = Instant::now();
    let live = held(&link, Control::ViewOnly, start);
    let at = |mono: u64, wall_secs: u64| Now {
        mono: start + Duration::from_secs(mono),
        wall: wall() + Duration::from_secs(wall_secs),
    };
    for (now, expired) in [(at(59, 59), false), (at(60, 0), true), (at(0, 60), true)] {
        let judgment = judge(Some(&live), now).expect("a held link");
        assert_eq!(judgment.control(), Control::ViewOnly);
        let message1 = Dial::start(&link).unwrap().1;
        let opened = Hello::read(&message1).unwrap().answer(&judgment, &hello(9));
        assert_eq!(matches!(opened, Err(GuestRefusal::Expired)), expired);
        assert_eq!(opened.is_ok(), !expired);
    }
}

#[test]
fn only_a_dialler_who_holds_the_link_is_reported_as_trying_an_expired_one() {
    let link = GuestLink::mint().expect("random source");
    let start = Instant::now();
    let live = held(&link, Control::Input, start);
    let late = Now {
        mono: start + Duration::from_secs(61),
        wall: wall() + Duration::from_secs(61),
    };
    assert!(matches!(judge(None, late), Err(GuestRefusal::Unknown)));

    let junk = Hello::read(&message_1_without_the_secret(&link)).unwrap();
    let judgment = judge(Some(&live), late).expect("a held link is judged by message 1");
    assert!(matches!(
        junk.answer(&judgment, &hello(1)),
        Err(GuestRefusal::Unproven)
    ));

    let real = Hello::read(&Dial::start(&link).unwrap().1).unwrap();
    assert!(matches!(
        real.answer(&judgment, &hello(1)),
        Err(GuestRefusal::Expired)
    ));
}

/// All four combinations of Old/New Host x Old/New Viewer complete with zero extra round trips:
/// `HostHello` stays 96 bytes, a new viewer automatically downgrades to the 1-byte `GuestRequest`
/// against an older host (17-byte sealed message 3), and sends the 9-byte viewport payload
/// (25-byte sealed message 3) only when the host advertises `HOST_CAP_VIEWPORT`.
#[test]
fn viewport_capability_matrix_works_for_guest_and_web_handshakes() {
    let vp = GuestViewport::new(1440, 900, 2000, 120).expect("valid viewport");
    let old_hello = hello(4);
    let new_hello = HostHello::with_capabilities(instance(), [4; 32], HOST_CAP_VIEWPORT);
    assert!(!old_hello.supports_viewport());
    assert!(new_hello.supports_viewport());
    assert_eq!(&new_hello.session[..22], &[4; 22]);
    assert_eq!(&new_hello.session[22..30], b"RDX-CAP1");
    assert_eq!(new_hello.capabilities(), HOST_CAP_VIEWPORT);

    let old_req = GuestRequest::new(true);
    let new_req = GuestRequest {
        input: true,
        viewport: Some(vp),
        codecs: 0,
    };

    // (case, host_hello, viewer_request, expected_proof_len, expected_viewport_received)
    let cases = [
        ("old host x old viewer", &old_hello, old_req, 1 + 16, None),
        ("old host x new viewer", &old_hello, new_req, 1 + 16, None),
        ("new host x old viewer", &new_hello, old_req, 1 + 16, None),
        (
            "new host x new viewer",
            &new_hello,
            new_req,
            9 + 16,
            Some(vp),
        ),
    ];

    for (name, host_hello, viewer_req, proof_len, expected_vp) in cases {
        // Guest-link handshake.
        let link = GuestLink::mint().expect("random source");
        let (dial, message1) = Dial::start(&link).unwrap();
        let (answering, message2) = Hello::read(&message1)
            .unwrap()
            .answer(&judged(&link), host_hello)
            .unwrap();
        let (mut guest, seen, proof) = dial.finish(&message2, viewer_req).unwrap();
        assert_eq!(seen, *host_hello, "guest {name}");
        assert_eq!(proof.len(), proof_len, "guest {name}");
        let (mut host, asked) = answering.confirm(&proof).unwrap();
        assert_eq!(asked.input, viewer_req.input, "guest {name}");
        assert_eq!(asked.viewport, expected_vp, "guest {name}");
        let sealed = guest.seal(b"ok").unwrap();
        assert_eq!(host.open(&sealed).unwrap(), b"ok", "guest {name}");

        // Web Connect handshake.
        let (host_priv, host_pub) = web_keypair().unwrap();
        let (page_priv, page_pub) = web_keypair().unwrap();
        let grant = [9u8; 206];
        let page_keys = WebKeys {
            own_private: &page_priv,
            peer_public: &host_pub,
            psk: &NO_PASSWORD,
            grant: &grant,
        };
        let host_keys = WebKeys {
            own_private: &host_priv,
            peer_public: &page_pub,
            psk: &NO_PASSWORD,
            grant: &grant,
        };
        let (dial, first) = Dial::start_web(page_keys).unwrap();
        let (answering, reply) = answer_web(&first, host_keys, host_hello).unwrap();
        let (mut guest, seen, proof) = dial.finish(&reply, viewer_req).unwrap();
        assert_eq!(seen, *host_hello, "web {name}");
        assert_eq!(proof.len(), proof_len, "web {name}");
        let (mut host, asked) = answering.confirm(&proof).unwrap();
        assert_eq!(asked.input, viewer_req.input, "web {name}");
        assert_eq!(asked.viewport, expected_vp, "web {name}");
        let sealed = guest.seal(b"ok").unwrap();
        assert_eq!(host.open(&sealed).unwrap(), b"ok", "web {name}");
    }
}

/// Direct UDP P2P capability flag (`HOST_CAP_DIRECT_P2P`), authenticated 32-byte punch packets
/// (disjoint `0x00` leading byte, directional keys, single-bit tamper rejection), and reflexive
/// UDP probe codecs (strict `< 1.0x` amplification bound, constant-time token/nonce verification).
#[test]
fn direct_p2p_capability_punch_and_probe_codecs_enforce_wire_and_auth_contracts() {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

    use rdx_guest::{
        datagram::GUEST_VFLAGS,
        p2p::{
            decode_probe_request, encode_probe_request, encode_probe_response, is_probe_request,
            is_punch_packet, verify_probe_response, PunchDir, PunchKeys, PunchKind, PunchPacket,
            PROBE_REQ_LEN, PROBE_RESP_V4_LEN, PROBE_RESP_V6_LEN, PUNCH_PACKET_LEN,
        },
        HOST_CAP_DIRECT_P2P,
    };

    // HostHello capability bit isolation.
    let legacy = hello(1);
    assert!(!legacy.supports_direct_p2p());
    let viewport_only = HostHello::with_capabilities(instance(), [1; 32], HOST_CAP_VIEWPORT);
    assert!(!viewport_only.supports_direct_p2p());
    let with_p2p =
        HostHello::with_capabilities(instance(), [1; 32], HOST_CAP_VIEWPORT | HOST_CAP_DIRECT_P2P);
    assert!(with_p2p.supports_viewport());
    assert!(with_p2p.supports_direct_p2p());
    assert_eq!(
        with_p2p.capabilities(),
        HOST_CAP_VIEWPORT | HOST_CAP_DIRECT_P2P
    );

    // PunchKeys + authenticated 32-byte punch packet.
    let binding = [0x42; 32];
    let keys = PunchKeys::derive(&binding, 3);
    let other_binding = PunchKeys::derive(&[0x43; 32], 3);
    let other_attempt = PunchKeys::derive(&binding, 4);

    let g2h_ping = PunchPacket {
        kind: PunchKind::Ping,
        attempt_id: 3,
        dir: PunchDir::GuestToHost,
        nonce: *b"01234567",
    };
    let wire = keys.encode_punch(g2h_ping);
    assert_eq!(wire.len(), PUNCH_PACKET_LEN);
    assert_eq!(wire[0], 0x00);
    assert_ne!(wire[0], GUEST_VFLAGS);
    assert!(is_punch_packet(&wire));
    assert_eq!(
        keys.verify_punch(&wire, 3, PunchDir::GuestToHost),
        Some(g2h_ping)
    );
    // Directional, attempt, and binding isolation.
    assert!(keys.verify_punch(&wire, 3, PunchDir::HostToGuest).is_none());
    assert!(keys.verify_punch(&wire, 4, PunchDir::GuestToHost).is_none());
    assert!(other_binding
        .verify_punch(&wire, 3, PunchDir::GuestToHost)
        .is_none());
    assert!(other_attempt
        .verify_punch(&wire, 3, PunchDir::GuestToHost)
        .is_none());
    // Every single bit flip anywhere in the 32-byte packet fails verification.
    for byte_idx in 0..PUNCH_PACKET_LEN {
        let mut tampered = wire;
        tampered[byte_idx] ^= 0x01;
        assert!(
            keys.verify_punch(&tampered, 3, PunchDir::GuestToHost)
                .is_none(),
            "tampered byte {byte_idx} was accepted"
        );
    }

    // Reflexive UDP probe request/response codecs & strict amplification bound (< 1.0x).
    let token = [0x7a; 32];
    let other_token = [0x7b; 32];
    let nonce = [0x19; 16];
    let other_nonce = [0x1a; 16];
    let req = encode_probe_request(&token, &nonce);
    assert_eq!(req.len(), PROBE_REQ_LEN);
    assert!(is_probe_request(&req));
    let decoded = decode_probe_request(&req).expect("valid probe request");
    assert_eq!(decoded.token, token);
    assert_eq!(decoded.nonce, nonce);
    // Debug redacts raw token bytes.
    assert!(!format!("{decoded:?}").contains("122"));
    assert!(!format!("{keys:?}").contains("66"));

    // Non-zero trailing padding is rejected.
    let mut bad_pad = req;
    bad_pad[63] = 1;
    assert!(decode_probe_request(&bad_pad).is_none());

    // IPv4 and IPv6 responses stay strictly <= 64 bytes (amplification < 1.0x) and round-trip.
    let v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)), 41_000);
    let resp_v4 = encode_probe_response(&token, &nonce, v4);
    assert_eq!(resp_v4.len(), PROBE_RESP_V4_LEN);
    assert!(resp_v4.len() < req.len());
    assert_eq!(verify_probe_response(&resp_v4, &token, &nonce), Some(v4));
    assert!(verify_probe_response(&resp_v4, &other_token, &nonce).is_none());
    assert!(verify_probe_response(&resp_v4, &token, &other_nonce).is_none());
    for byte_idx in 0..resp_v4.len() {
        let mut tampered = resp_v4.clone();
        tampered[byte_idx] ^= 0x01;
        assert!(
            verify_probe_response(&tampered, &token, &nonce).is_none(),
            "tampered v4 probe response byte {byte_idx} accepted"
        );
    }

    let v6 = SocketAddr::new(
        IpAddr::V6(Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 9)),
        41_001,
    );
    let resp_v6 = encode_probe_response(&token, &nonce, v6);
    assert_eq!(resp_v6.len(), PROBE_RESP_V6_LEN);
    assert!(resp_v6.len() < req.len());
    assert_eq!(verify_probe_response(&resp_v6, &token, &nonce), Some(v6));

    // IPv4-mapped IPv6 normalizes to canonical IPv4 on encode.
    let mapped = SocketAddr::new(
        IpAddr::V6(Ipv4Addr::new(203, 0, 113, 7).to_ipv6_mapped()),
        41_000,
    );
    let resp_mapped = encode_probe_response(&token, &nonce, mapped);
    assert_eq!(resp_mapped.len(), PROBE_RESP_V4_LEN);
    assert_eq!(
        verify_probe_response(&resp_mapped, &token, &nonce),
        Some(v4)
    );
}

#[test]
fn codecs_capability_pre_negotiates_video_without_choose_round_trip() {
    use rdx_guest::{
        encode_offer, encode_video, Codec, Media, PageSession, PageStep, VideoCodec,
        HOST_CAP_CODECS, KNOWN_CODECS,
    };

    let vp = GuestViewport::new(1280, 720, 2000, 60).expect("valid viewport");
    let guest_codecs = Codec::H264.bit() | Codec::Hevc.bit();
    let req_with_codecs = GuestRequest {
        input: true,
        viewport: Some(vp),
        codecs: guest_codecs,
    };

    // 1. Older host without HOST_CAP_CODECS: guest omits codecs byte (stays backward-compatible).
    let link = GuestLink::mint().expect("random source");
    let old_host_hello = HostHello::with_capabilities(instance(), [5; 32], HOST_CAP_VIEWPORT);
    let (mut page, m1) = PageSession::start(
        link.id().text().as_bytes(),
        link.fragment().as_bytes(),
        req_with_codecs,
    )
    .unwrap();
    let (answering, m2) = Hello::read(&m1)
        .unwrap()
        .answer(&judged(&link), &old_host_hello)
        .unwrap();
    let PageStep::Send(m3) = page.take(&m2).unwrap() else {
        panic!("expected message 3");
    };
    assert_eq!(
        m3.len(),
        9 + 16,
        "older host receives 9-byte viewport request without codecs"
    );
    let (mut host, asked) = answering.confirm(&m3).unwrap();
    assert_eq!(asked.codecs, 0);
    assert!(!page.host_supports_codecs());
    let answer = host
        .seal(&GuestAnswer::Accepted { input: true }.bytes())
        .unwrap();
    assert!(matches!(page.take(&answer), Ok(PageStep::Answer(_))));
    let offer = host.seal(&encode_offer(KNOWN_CODECS).unwrap()).unwrap();
    assert!(matches!(
        page.take(&offer),
        Ok(PageStep::Media(Media::Offer(_)))
    ));
    assert_eq!(page.pre_negotiated_codec(), None);

    // 2. Host advertising HOST_CAP_CODECS: guest sends 10-byte message 3 and accepts immediate
    //    video keyframe after Offer with ZERO Choose round-trip.
    let link = GuestLink::mint().expect("random source");
    let new_host_hello =
        HostHello::with_capabilities(instance(), [6; 32], HOST_CAP_VIEWPORT | HOST_CAP_CODECS);
    let (mut page, m1) = PageSession::start(
        link.id().text().as_bytes(),
        link.fragment().as_bytes(),
        req_with_codecs,
    )
    .unwrap();
    let (answering, m2) = Hello::read(&m1)
        .unwrap()
        .answer(&judged(&link), &new_host_hello)
        .unwrap();
    let PageStep::Send(m3) = page.take(&m2).unwrap() else {
        panic!("expected message 3");
    };
    assert_eq!(
        m3.len(),
        10 + 16,
        "capable host receives 10-byte viewport+codecs request"
    );
    let (mut host, asked) = answering.confirm(&m3).unwrap();
    assert_eq!(asked.viewport, Some(vp));
    assert_eq!(asked.codecs, guest_codecs);
    assert!(page.host_supports_codecs());
    let answer = host
        .seal(&GuestAnswer::Accepted { input: true }.bytes())
        .unwrap();
    assert!(matches!(page.take(&answer), Ok(PageStep::Answer(_))));
    let offer = host
        .seal(&encode_offer(Codec::H264.bit() | Codec::Hevc.bit() | Codec::Av1.bit()).unwrap())
        .unwrap();
    assert!(matches!(
        page.take(&offer),
        Ok(PageStep::Media(Media::Offer(_)))
    ));
    assert_eq!(page.pre_negotiated_codec(), Some(Codec::Hevc));

    // Host immediately streams frame 1 as an HEVC keyframe without waiting for Media::Choose.
    let frames = encode_video(1280, 720, 1, true, VideoCodec::Hevc, &[0, 0, 0, 1, 0x40]).unwrap();
    let mut got_video = None;
    for part in frames {
        let sealed = host.seal(&part).unwrap();
        if let PageStep::Media(Media::Video(v)) = page.take(&sealed).unwrap() {
            got_video = Some(v);
        }
    }
    let video = got_video.expect("pre-negotiated HEVC keyframe accepted without Choose");
    assert_eq!(video.frame, 1);
    assert!(video.key);
    assert_eq!(video.codec, VideoCodec::Hevc);
}
