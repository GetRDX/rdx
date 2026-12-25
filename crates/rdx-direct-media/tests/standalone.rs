//! Direct version 2 over real loopback UDP, through the public API only and in the order a session without a
//! WebRTC peer uses it: the host sets its binding and its addresses, its DM_PATHS reaches the viewer with the
//! viewer's word on every entry, and offer, answer and state messages are relayed as the `direct` signal would
//! carry them. The two loopback addresses stand for a host's addresses; a harness may list them.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rdx_direct_media::host::{EncodedFrame, FrameSink, HostAction, HostConfig, HostController};
use rdx_direct_media::viewer::{DmError, ViewerEndpoint, ALLOW_LOOPBACK};
use rdx_direct_media::{
    decode_paths, is_dm_control, is_dm_paths, CodecPreference, CodecSet, DmVersion, PathClass,
    PathEntry, PathsError, Reason, VideoCodec,
};

const BINDING: [u8; 32] = [0xb1; 32];
const KIND_ANSWER: u8 = 0x85;
const KIND_PATHS: u8 = 0x87;
const STATUS_ACCEPTED: u8 = 0;
const STATUS_UNSUPPORTED: u8 = 1;
const STATUS_BIND_FAILED: u8 = 2;
const STATE_ACTIVE: u32 = 3;
const STATE_PRESENTING: u32 = 4;
const STATE_FAILED: u32 = 5;
const DATAGRAM_CAP: u16 = 1400;

fn four() -> IpAddr {
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

fn six() -> IpAddr {
    IpAddr::V6(Ipv6Addr::LOCALHOST)
}

fn entry(class: PathClass, address: IpAddr) -> PathEntry {
    PathEntry { class, address }
}

/// A host of `version` that may use loopback, with its binding when it speaks version 2. It has no list yet.
fn host(version: DmVersion) -> HostController {
    host_encoding(version, CodecSet::H264_ONLY)
}

/// [`host`], with the codecs its encoder has.
fn host_encoding(version: DmVersion, encoders: CodecSet) -> HostController {
    let mut host = HostController::new_for(
        version,
        HostConfig {
            enabled: true,
            preferred_port: 0,
            ephemeral_fallback: true,
            wake: Arc::new(|| {}),
            admission: Arc::new(|| {}),
            input: None,
            encoders,
        },
    )
    .expect("a controller of this version");
    host.set_allow_loopback(true);
    match version {
        DmVersion::V1 => host.allow_target(four()),
        DmVersion::V2 => host.set_binding(BINDING).expect("binding"),
    }
    host
}

enum Note {
    Frame(u32, VideoCodec),
}

fn viewer(version: DmVersion) -> (ViewerEndpoint, Receiver<Note>) {
    let (frames, notes) = channel::<Note>();
    let frames: Mutex<Sender<Note>> = Mutex::new(frames);
    let viewer = ViewerEndpoint::new_for(
        version,
        ALLOW_LOOPBACK,
        Box::new(move |frame| {
            let _ = frames
                .lock()
                .unwrap()
                .send(Note::Frame(frame.frame_id, frame.codec));
        }),
        Box::new(|_, _| {}),
    )
    .expect("an endpoint of this version");
    (viewer, notes)
}

/// A 60 fps synthetic encoder behind the admission gate (§7.4), as `tests/loopback.rs` has.
struct Encoder {
    running: Arc<AtomicBool>,
    force_key: Arc<AtomicBool>,
    /// The id of the codec StartCapture named.
    codec: Arc<AtomicU8>,
}

impl Encoder {
    fn start(sink: FrameSink) -> Self {
        let running = Arc::new(AtomicBool::new(false));
        let force_key = Arc::new(AtomicBool::new(true));
        let codec = Arc::new(AtomicU8::new(VideoCodec::H264.id()));
        let encoder = Self {
            running: running.clone(),
            force_key: force_key.clone(),
            codec: codec.clone(),
        };
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(20);
            while Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(16));
                if !running.load(Ordering::Acquire) || !sink.ready() {
                    continue;
                }
                let key = force_key.swap(false, Ordering::AcqRel);
                let mut data = vec![0x5au8; if key { 60_000 } else { 5_000 }];
                data[..4].copy_from_slice(&[0, 0, 0, 1]);
                let now = rdx_direct_media::now_us();
                let frame = EncodedFrame {
                    data,
                    codec: VideoCodec::from_id(codec.load(Ordering::Acquire)).expect("a codec"),
                    key,
                    recovery: false,
                    capture_us: now - 3000,
                    encoded_us: now,
                    width: 1280,
                    height: 800,
                };
                if !sink.submit(frame) && key {
                    force_key.store(true, Ordering::Release);
                }
            }
        });
        encoder
    }
}

/// The viewer's word on one entry: the local address it sends from, None to skip the entry.
type Word = Box<dyn Fn(&PathEntry) -> Option<IpAddr>>;

/// The signaling between one host and one viewer endpoint: every DM message relayed, in order, with the
/// viewer's word on each entry of a DM_PATHS.
struct Session {
    host: HostController,
    viewer: ViewerEndpoint,
    notes: Receiver<Note>,
    encoder: Encoder,
    /// The local address the viewer names for an entry, None to skip it.
    eligible: Word,
    /// Every DM message relayed: (to the viewer, bytes).
    relayed: Vec<(bool, Vec<u8>)>,
    frames: usize,
    /// The codec of every frame delivered.
    codecs: Vec<VideoCodec>,
    /// A codec the encoder fails to start in: StartCapture naming it is an encoder failure before any frame, as a
    /// hardware session of that codec that does not open.
    unopened: Option<VideoCodec>,
}

impl Session {
    fn new(
        host: HostController,
        eligible: impl Fn(&PathEntry) -> Option<IpAddr> + 'static,
    ) -> Self {
        let (viewer, notes) = viewer(DmVersion::V2);
        let encoder = Encoder::start(host.frame_sink());
        Self {
            host,
            viewer,
            notes,
            encoder,
            eligible: Box::new(eligible),
            relayed: Vec::new(),
            frames: 0,
            codecs: Vec::new(),
            unopened: None,
        }
    }

    /// One round: the host's actions, the viewer's messages and its frames.
    fn turn(&mut self) {
        while let Some(action) = self.host.poll() {
            match action {
                HostAction::SendControl(bytes) => self.relay_to_viewer(bytes),
                HostAction::StartCapture { codec } if self.unopened == Some(codec) => {
                    self.host.encoder_failed();
                }
                HostAction::StartCapture { codec } => {
                    self.encoder.codec.store(codec.id(), Ordering::Release);
                    self.encoder.running.store(true, Ordering::Release);
                }
                HostAction::StopCapture => self.encoder.running.store(false, Ordering::Release),
                HostAction::RequestKeyframe => {
                    self.encoder.force_key.store(true, Ordering::Release)
                }
                _ => {}
            }
        }
        while let Some(message) = self.viewer.take_control() {
            assert!(is_dm_control(&message));
            self.host.control(&message);
            self.relayed.push((false, message));
        }
        while let Ok(Note::Frame(id, codec)) = self.notes.recv_timeout(Duration::from_millis(2)) {
            self.frames += 1;
            self.codecs.push(codec);
            let _ = self.viewer.decoded(id, rdx_direct_media::now_us(), false);
            let _ = self.viewer.presented(id, rdx_direct_media::now_us(), 0);
        }
    }

    fn relay_to_viewer(&mut self, bytes: Vec<u8>) {
        if is_dm_paths(&bytes) {
            self.give_list(&bytes);
        } else {
            self.viewer.control(&bytes).expect("a DM message");
        }
        self.relayed.push((true, bytes));
    }

    /// Gives the endpoint a list with the viewer's word on each entry.
    fn give_list(&self, list: &[u8]) {
        let entries = decode_paths(list, true).expect("a list within the rules");
        let word: Vec<Option<IpAddr>> =
            entries.iter().map(|entry| (self.eligible)(entry)).collect();
        self.viewer.paths(list, &word).expect("the list");
    }

    /// The viewer's next attempt once its last one ended: a new endpoint that decodes `decoders` is given the newest
    /// list the host sent and offers, no sooner than the host takes a next offer (100 ms after the last).
    fn retry(&mut self, decoders: CodecSet) {
        std::thread::sleep(Duration::from_millis(150));
        (self.viewer, self.notes) = viewer(DmVersion::V2);
        let list = self
            .relayed
            .iter()
            .rev()
            .find(|(to_viewer, message)| *to_viewer && is_dm_paths(message))
            .map(|(_, list)| list.clone())
            .expect("a list");
        self.give_list(&list);
        self.viewer
            .set_codecs(decoders, CodecPreference::Automatic)
            .expect("codecs before the offer");
        self.frames = 0;
        self.codecs.clear();
        self.offer(BINDING);
    }

    /// The codec the newest accepted answer named.
    fn answered(&self) -> Option<VideoCodec> {
        let answer = self
            .relayed
            .iter()
            .rev()
            .find(|(_, message)| message[5] == KIND_ANSWER && message[7] == STATUS_ACCEPTED)?;
        VideoCodec::from_id(answer.1[53])
    }

    fn pump(&mut self, limit: Duration, done: impl Fn(&Self) -> bool) -> bool {
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            self.turn();
            if done(self) {
                return true;
            }
        }
        false
    }

    /// The viewer's offer, relayed.
    fn offer(&mut self, binding: [u8; 32]) -> Vec<u8> {
        let offer = self
            .viewer
            .offer_standalone(binding, DATAGRAM_CAP)
            .expect("offer");
        self.host.control(&offer);
        self.relayed.push((false, offer.clone()));
        offer
    }

    /// The accepted answer's UDP port.
    fn port(&self) -> u16 {
        let answer = self
            .relayed
            .iter()
            .rev()
            .find(|(_, message)| message[5] == KIND_ANSWER && message[7] == STATUS_ACCEPTED)
            .expect("an accepted answer");
        u16::from_be_bytes([answer.1[48], answer.1[49]])
    }
}

/// Whether nothing holds UDP `port` on `address`.
fn is_free(address: IpAddr, port: u16) -> bool {
    UdpSocket::bind((address, port)).is_ok()
}

fn both() -> [PathEntry; 2] {
    [
        entry(PathClass::Wired, six()),
        entry(PathClass::Tailscale, four()),
    ]
}

/// The whole of a version 2 attempt over real sockets. The list is the session's first DM message, the host
/// listens on every address of it and on no other, the viewer takes the cheaper address that answers, both
/// ends use its datagram size, video is presented, and every DM message either end sends carries dm_version 2.
#[test]
fn a_version_2_attempt_presents_on_the_cheaper_of_its_listed_addresses() {
    let mut host = host(DmVersion::V2);
    host.set_paths(&both()).expect("a list");
    let mut session = Session::new(host, |entry| Some(entry.address));
    session.turn();
    assert_eq!(session.relayed.len(), 1, "the list, before anything else");
    assert_eq!(session.relayed[0].1[5], KIND_PATHS);
    assert_eq!(session.relayed[0].1.len(), 14 + 19 * 2);
    assert_eq!(session.viewer.selected_path(), None);
    assert_eq!(session.viewer.datagram_size(), None);

    let offer = session.offer(BINDING);
    assert_eq!(&offer[..7], b"RDXI\x01\x42\x02");
    assert_eq!(&offer[48..52], &[0, 0, 0x05, 0x78], "no family, the cap");
    assert!(offer[52..68].iter().all(|byte| *byte == 0), "no target");
    let presented = session.pump(Duration::from_secs(5), |session| {
        session.viewer.state() == STATE_PRESENTING && session.frames >= 20
    });
    assert!(presented, "{:?}", session.viewer.stats());
    assert_eq!(session.viewer.selected_path(), Some(PathClass::Wired));
    assert_eq!(session.viewer.datagram_size(), Some(1200), "loopback");
    let stats = session.host.stats();
    assert_eq!((stats.attempts, stats.validated), (1, 1));
    let port = session.port();
    assert!(
        !is_free(six(), port) && !is_free(four(), port),
        "a listener on each"
    );
    for (to_viewer, message) in &session.relayed {
        assert_eq!(
            message[6], 2,
            "to the viewer: {to_viewer}, kind {:#04x}",
            message[5]
        );
    }
    assert!(session
        .relayed
        .iter()
        .any(|(to_viewer, m)| !to_viewer && m[5] == 0x43));
    assert!(session
        .relayed
        .iter()
        .any(|(to_viewer, m)| *to_viewer && m[5] == 0x86));

    session.viewer.stop(Reason::UserStopped);
    let ended = session.pump(Duration::from_secs(2), |session| {
        session.host.stats().last_reason != 0
    });
    assert!(
        ended,
        "the viewer's stop, marked with its version, reached the host"
    );
    session.turn();
    assert!(
        is_free(six(), port) && is_free(four(), port),
        "every listener closed"
    );
}

/// The owner's codec decision (2026-10-19) over real sockets: the viewer offers what it decodes with its
/// preference, the host answers with the codec it chose, starts its encoder in that codec, and every frame the
/// viewer is given names it. A preference the host cannot encode falls back to the best both ends have, and the
/// answer says so. A frame of another codec than the attempt's is refused at the host's sink.
#[test]
fn the_host_encodes_the_codec_it_chose_and_every_frame_names_it() {
    use CodecPreference::{Automatic, Prefer};
    use VideoCodec::{Av1, Hevc, H264};
    let mac_host = CodecSet::of(&[H264, Hevc]);
    let all_host = CodecSet::of(&[H264, Hevc, Av1]);
    let every_decoder = CodecSet::of(&[H264, Hevc, Av1]);
    let cases = [
        (mac_host, Automatic, Hevc),
        (mac_host, Prefer(H264), H264),
        (mac_host, Prefer(Av1), Hevc),
        (all_host, Automatic, Av1),
        (all_host, Prefer(Hevc), Hevc),
    ];
    for (encoders, preference, chosen) in cases {
        let mut host = host_encoding(DmVersion::V2, encoders);
        host.set_paths(&both()).expect("a list");
        let mut session = Session::new(host, |entry| Some(entry.address));
        session
            .viewer
            .set_codecs(every_decoder, preference)
            .expect("codecs before the offer");
        session.turn();
        session.offer(BINDING);
        let presented = session.pump(Duration::from_secs(5), |session| {
            session.viewer.state() == STATE_PRESENTING && session.frames >= 5
        });
        assert!(presented, "{preference:?}: {:?}", session.viewer.stats());
        let answer = session
            .relayed
            .iter()
            .find(|(_, message)| message[5] == KIND_ANSWER)
            .expect("an answer");
        assert_eq!(answer.1[53], chosen.id(), "{preference:?}");
        assert_eq!(session.viewer.codec(), Some(chosen));
        assert!(
            session.codecs.iter().all(|codec| *codec == chosen),
            "{preference:?}: {:?}",
            session.codecs
        );
        // With the encoder stopped and what it sent gone out, the same key frame in each codec: only the codec
        // decides which is admitted.
        session.encoder.running.store(false, Ordering::Release);
        session.pump(Duration::from_millis(100), |_| false);
        let key_frame = |codec| EncodedFrame {
            data: vec![0, 0, 0, 1, 0x40],
            codec,
            key: true,
            recovery: false,
            capture_us: rdx_direct_media::now_us(),
            encoded_us: rdx_direct_media::now_us(),
            width: 1280,
            height: 800,
        };
        let other = if chosen == H264 { Hevc } else { H264 };
        let sink = session.host.frame_sink();
        assert!(
            !sink.submit(key_frame(other)),
            "{preference:?}: a frame of {other:?}"
        );
        assert!(
            sink.submit(key_frame(chosen)),
            "{preference:?}: a frame of {chosen:?}"
        );
        assert_eq!(
            session.viewer.set_codecs(every_decoder, Automatic),
            Err(DmError::InvalidState),
            "an offer's codecs are settled"
        );
    }
}

/// "Codec fallback" (§3.3) over real sockets: an encoder that fails in an attempt before it gave the attempt one
/// frame of the answered codec cannot encode that codec here, so the host names it in no later answer of the session
/// and the viewer's next attempt runs in H.264. A failure once frames of the codec went out is an ordinary encoder
/// failure, after which the next offer is answered in the same codec.
#[test]
fn a_codec_whose_encoder_fails_before_its_first_frame_is_not_answered_again() {
    use VideoCodec::{Hevc, H264};
    let decoders = CodecSet::of(&[H264, Hevc]);
    let mut host = host_encoding(DmVersion::V2, decoders);
    host.set_paths(&both()).expect("a list");
    let mut session = Session::new(host, |entry| Some(entry.address));
    session
        .viewer
        .set_codecs(decoders, CodecPreference::Automatic)
        .expect("codecs before the offer");
    session.turn();
    session.offer(BINDING);
    let presents = |session: &mut Session| {
        session.pump(Duration::from_secs(5), |session| {
            session.viewer.state() == STATE_PRESENTING && session.frames >= 5
        })
    };
    let fails = |session: &mut Session| {
        session.pump(Duration::from_secs(5), |session| {
            session.viewer.state() == STATE_FAILED
        })
    };
    assert!(presents(&mut session), "{:?}", session.viewer.stats());
    assert_eq!(session.answered(), Some(Hevc));

    session.host.encoder_failed();
    assert!(fails(&mut session), "{:?}", session.viewer.stats());
    session.retry(decoders);
    assert!(presents(&mut session), "{:?}", session.viewer.stats());
    assert_eq!(session.answered(), Some(Hevc), "a failure after frames");

    session.unopened = Some(Hevc);
    session.viewer.stop(Reason::UserStopped);
    session.pump(Duration::from_millis(50), |_| false);
    session.retry(decoders);
    assert!(fails(&mut session), "{:?}", session.viewer.stats());
    assert_eq!(session.answered(), Some(Hevc), "the attempt that failed");
    assert_eq!(
        session.host.stats().last_reason,
        Reason::EncoderFailure.code()
    );
    session.retry(decoders);
    assert!(presents(&mut session), "{:?}", session.viewer.stats());
    assert_eq!(session.answered(), Some(H264));
    assert_eq!(session.viewer.codec(), Some(H264));
    assert!(session.codecs.iter().all(|codec| *codec == H264));
}

/// "Binding", over real sockets: with one binding the handshake validates; a viewer that holds another gets
/// the same accepted answer and then no CHALLENGE on any address. Its failure reaches the host as a DM_STATE of
/// version 2, and the host's attempt ends with it.
#[test]
fn version_2_ends_validate_over_loopback_only_with_one_binding() {
    let mut other = BINDING;
    other[31] ^= 1;
    for (viewer_binding, validates) in [(BINDING, true), (other, false)] {
        let mut host = host(DmVersion::V2);
        host.set_paths(&both()).expect("a list");
        let mut session = Session::new(host, |entry| Some(entry.address));
        session.turn();
        session.offer(viewer_binding);
        let ended = session.pump(Duration::from_secs(5), |session| {
            (session.host.stats().validated == 1 && session.viewer.state() >= STATE_ACTIVE)
                || (session.viewer.state() == STATE_FAILED && session.host.stats().last_reason != 0)
        });
        assert!(ended, "viewer state {}", session.viewer.state());
        let stats = session.host.stats();
        assert_eq!(stats.attempts, 1, "the host accepted the offer");
        if validates {
            assert_eq!(stats.validated, 1);
            assert!(session.viewer.state() >= STATE_ACTIVE);
        } else {
            assert_eq!(stats.validated, 0);
            let viewer = session.viewer.stats();
            assert_eq!(viewer.reason, u32::from(Reason::NoHello.code()));
            assert_eq!(viewer.packets_received, 0);
            assert_eq!(session.viewer.selected_path(), None);
            assert_eq!(stats.last_reason, Reason::NoHello.code());
        }
    }
}

/// The endpoint honours its owner's word on each entry at the socket: an entry it may not send to is not
/// probed, and one whose socket would send from another local address than the one named is skipped too. With
/// none left the attempt fails `socket_error` without a single datagram.
#[test]
fn the_viewer_probes_only_the_entries_it_may_and_only_from_the_named_address() {
    let mut host = host(DmVersion::V2);
    host.set_paths(&both()).expect("a list");
    let mut session = Session::new(host, |entry| {
        entry.address.is_ipv4().then_some(entry.address)
    });
    session.turn();
    session.offer(BINDING);
    let active = session.pump(Duration::from_secs(5), |session| {
        session.viewer.state() >= STATE_ACTIVE
    });
    assert!(active, "{:?}", session.viewer.stats());
    assert_eq!(session.viewer.selected_path(), Some(PathClass::Tailscale));

    // No socket to a loopback address sends from this one: both entries are skipped at the socket.
    let elsewhere = |entry: &PathEntry| match entry.address {
        IpAddr::V4(_) => Some(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2))),
        IpAddr::V6(_) => Some(IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 2))),
    };
    let mut session = Session::new(host_with(&both()), elsewhere);
    session.turn();
    session.offer(BINDING);
    let failed = session.pump(Duration::from_secs(5), |session| {
        session.viewer.state() == STATE_FAILED && session.host.stats().last_reason != 0
    });
    assert!(failed, "{:?}", session.viewer.stats());
    assert_eq!(
        session.viewer.stats().reason,
        u32::from(Reason::SocketError.code())
    );
    let stats = session.host.stats();
    assert_eq!((stats.attempts, stats.validated), (1, 0));
    assert_eq!(stats.last_reason, Reason::SocketError.code());
}

fn host_with(entries: &[PathEntry]) -> HostController {
    let mut host = host(DmVersion::V2);
    host.set_paths(entries).expect("a list");
    host
}

/// "It never binds or answers on an address outside that list", at the sockets. The host holds its port on the
/// one address it listed and not on the other. A newer list takes its withdrawn address away at once, when it
/// is set; the address it adds gets its listener, on the same port, when the list has gone out 5 s after the
/// first.
#[test]
fn the_host_holds_its_port_on_listed_addresses_only_also_after_a_newer_list() {
    // The DM messages the host has queued. No viewer answers here: the attempt only has to wait for its HELLO.
    let messages = |host: &mut HostController| -> Vec<Vec<u8>> {
        std::iter::from_fn(|| host.poll())
            .filter_map(|action| match action {
                HostAction::SendControl(bytes) => Some(bytes),
                _ => None,
            })
            .collect()
    };
    let started = Instant::now();
    let mut host = host_with(&[entry(PathClass::Tailscale, four())]);
    assert_eq!(messages(&mut host).len(), 1, "the list");
    // Late enough that the attempt, which waits 5 s for a HELLO, outlives the 5 s between two lists.
    std::thread::sleep(Duration::from_millis(1500));
    let (viewer, _notes) = viewer(DmVersion::V2);
    let offer = viewer
        .offer_standalone(BINDING, DATAGRAM_CAP)
        .expect("offer");
    host.control(&offer);
    let answer = messages(&mut host).remove(0);
    assert_eq!((answer[5], answer[7]), (KIND_ANSWER, STATUS_ACCEPTED));
    let port = u16::from_be_bytes([answer[48], answer[49]]);
    assert!(!is_free(four(), port), "the listed address");
    assert!(is_free(six(), port), "no socket on any other");

    host.set_paths(&[entry(PathClass::Wired, six())])
        .expect("a newer list");
    assert!(messages(&mut host).is_empty(), "it waits");
    assert!(host.next_deadline().is_some(), "and the owner is told when");
    // Where the receive thread still waits on the closed socket (Linux), the port is let go when it wakes.
    let closed = (0..50).any(|_| {
        std::thread::sleep(Duration::from_millis(10));
        is_free(four(), port)
    });
    assert!(closed, "the withdrawn address is closed now, not in 5 s");
    assert!(started.elapsed() < Duration::from_secs(4));
    assert!(is_free(six(), port), "the added one waits for its list");

    let deadline = Instant::now() + Duration::from_secs(6);
    let mut sent = Vec::new();
    while sent.is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
        sent = messages(&mut host);
    }
    assert_eq!(sent.len(), 1, "the newer list and nothing else");
    assert_eq!(sent[0][5], KIND_PATHS);
    assert!(
        started.elapsed() >= Duration::from_secs(5),
        "at most once per 5 s"
    );
    assert_eq!(host.stats().last_reason, 0, "the attempt goes on");
    assert!(
        !is_free(six(), port),
        "the added one listens on the attempt's port"
    );
    assert!(is_free(four(), port), "and the withdrawn one stays closed");
}

/// A list outside the rules is refused by the host that would send it and fails the viewer that receives it,
/// and a host without one sent takes no offer.
#[test]
fn a_list_outside_the_rules_is_refused_on_each_side() {
    let mut host = host(DmVersion::V2);
    let global = entry(PathClass::Wired, IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)));
    assert_eq!(host.set_paths(&[global]), Err(PathsError::Address));
    assert_eq!(
        host.set_paths(&[both()[1], both()[0]]),
        Err(PathsError::Order)
    );
    assert_eq!(
        host.set_paths(&[both()[0], both()[0]]),
        Err(PathsError::Repeated)
    );
    assert!(host.poll().is_none(), "nothing was sent");

    let mut session = Session::new(host, |entry| Some(entry.address));
    session.offer(BINDING);
    session.turn();
    let refusal = &session.relayed.last().expect("an answer").1;
    assert_eq!((refusal[5], refusal[7]), (KIND_ANSWER, STATUS_BIND_FAILED));

    let good = {
        let mut host = host_with(&both());
        match host.poll() {
            Some(HostAction::SendControl(bytes)) => bytes,
            other => panic!("the list first: {other:?}"),
        }
    };
    let word = [Some(six()), Some(four())];
    let mut repeated = good.clone();
    repeated[33] = 6;
    repeated[36..52].copy_from_slice(&good[17..33]);
    let mut cost = good.clone();
    cost[16] = 10;
    let mut count = good.clone();
    count[12] = 3;
    for (what, bad) in [("repeated", repeated), ("cost", cost), ("count", count)] {
        assert!(decode_paths(&bad, true).is_err(), "{what}");
        let (viewer, _notes) = viewer(DmVersion::V2);
        assert_eq!(
            viewer.paths(&bad, &word),
            Err(DmError::InvalidArgument),
            "{what}"
        );
        assert_eq!(viewer.state(), STATE_FAILED, "{what}");
        assert_eq!(
            viewer.stats().reason,
            u32::from(Reason::InvalidAnswer.code()),
            "{what}"
        );
    }
    let (version_1, _notes) = viewer(DmVersion::V1);
    assert_eq!(version_1.paths(&good, &word), Err(DmError::InvalidState));
    assert_eq!(version_1.control(&good), Err(DmError::InvalidArgument));
    let (version_2, _notes) = viewer(DmVersion::V2);
    assert_eq!(
        version_2.control(&good),
        Err(DmError::InvalidArgument),
        "a list is not taken without its owner's word"
    );
}

/// The one answer to `offer` among the host's actions.
fn answer_to(host: &mut HostController, offer: &[u8]) -> Vec<u8> {
    let mut answers: Vec<Vec<u8>> = std::iter::from_fn(|| host.poll())
        .filter_map(|action| match action {
            HostAction::SendControl(bytes) => Some(bytes),
            _ => None,
        })
        .filter(|message| message[5] == KIND_ANSWER && message[8..12] == offer[8..12])
        .collect();
    assert_eq!(answers.len(), 1, "one answer to the offer");
    answers.remove(0)
}

/// "No downgrade": a host answers an offer of the other version `unsupported`, in its own version, starts
/// nothing for it and goes on serving its own; the endpoint that offered ends `unsupported`.
#[test]
fn an_offer_of_the_other_version_is_unsupported_and_the_host_goes_on() {
    for (host_version, dm_version, other_version) in [
        (DmVersion::V2, 2, DmVersion::V1),
        (DmVersion::V1, 1, DmVersion::V2),
    ] {
        let mut host = host(host_version);
        let mut list = Vec::new();
        if host_version == DmVersion::V2 {
            host.set_paths(&both()[1..]).expect("a list");
            match host.poll() {
                Some(HostAction::SendControl(bytes)) => list = bytes,
                other => panic!("the list first: {other:?}"),
            }
        }
        // Each endpoint offers by the call of its own version, after the other version's call was refused.
        let offer = |viewer: &ViewerEndpoint, version: DmVersion| match version {
            DmVersion::V1 => {
                assert_eq!(
                    viewer.offer_standalone(BINDING, DATAGRAM_CAP),
                    Err(DmError::InvalidState)
                );
                viewer.offer(four(), 0).expect("offer")
            }
            DmVersion::V2 => {
                assert_eq!(viewer.offer(four(), 0), Err(DmError::InvalidState));
                viewer
                    .offer_standalone(BINDING, DATAGRAM_CAP)
                    .expect("offer")
            }
        };
        let (stranger, _notes) = viewer(other_version);
        let refused_offer = offer(&stranger, other_version);
        host.control(&refused_offer);
        let refusal = answer_to(&mut host, &refused_offer);
        assert_eq!(refusal[7], STATUS_UNSUPPORTED, "{host_version:?} host");
        assert_eq!(refusal[6], dm_version);
        assert!(refusal[12..].iter().all(|byte| *byte == 0));
        assert_eq!(host.stats().attempts, 0);
        stranger.control(&refusal).expect("a DM message");
        assert_eq!(stranger.state(), STATE_FAILED);
        assert_eq!(
            stranger.stats().reason,
            u32::from(Reason::Unsupported.code())
        );

        let (own, _notes) = viewer(host_version);
        if host_version == DmVersion::V2 {
            own.paths(&list, &[Some(four())]).expect("the list");
        }
        let own_offer = offer(&own, host_version);
        host.control(&own_offer);
        let accepted = answer_to(&mut host, &own_offer);
        assert_eq!(accepted[7], STATUS_ACCEPTED, "{host_version:?} host");
        assert_eq!(accepted[6], dm_version);
        assert_eq!(host.stats().attempts, 1);
    }
}

/// "Codec negotiation" (§3.3): a host answers an offer whose codecs its encoder has none of `unsupported` in either
/// version and starts nothing for it; the same viewer's offer with H.264 among its codecs is accepted.
#[test]
fn an_offer_that_shares_no_codec_with_the_encoder_is_unsupported() {
    use VideoCodec::{Av1, Hevc, H264};
    for version in [DmVersion::V1, DmVersion::V2] {
        let mut host = host(version);
        let mut list = Vec::new();
        if version == DmVersion::V2 {
            host.set_paths(&both()[1..]).expect("a list");
            match host.poll() {
                Some(HostAction::SendControl(bytes)) => list = bytes,
                other => panic!("the list first: {other:?}"),
            }
        }
        for (decoders, status) in [
            (CodecSet::of(&[Hevc, Av1]), STATUS_UNSUPPORTED),
            (CodecSet::of(&[Hevc, H264]), STATUS_ACCEPTED),
        ] {
            let (endpoint, _notes) = viewer(version);
            endpoint
                .set_codecs(decoders, CodecPreference::Automatic)
                .expect("codecs before the offer");
            let offer = match version {
                DmVersion::V1 => endpoint.offer(four(), 0),
                DmVersion::V2 => {
                    endpoint.paths(&list, &[Some(four())]).expect("the list");
                    endpoint.offer_standalone(BINDING, DATAGRAM_CAP)
                }
            };
            let offer = offer.expect("offer");
            host.control(&offer);
            let answer = answer_to(&mut host, &offer);
            assert_eq!(answer[7], status, "{version:?}: {decoders:?}");
        }
        assert_eq!(
            host.stats().attempts,
            1,
            "{version:?}: the offer with H.264"
        );
    }
}
