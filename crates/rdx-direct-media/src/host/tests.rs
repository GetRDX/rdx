//! Host controller tests on real loopback sockets: acceptance in the order of §3.9, the exclusive bind,
//! the quality policy's switch at the controller's boundary, and the layout generation of submitted frames.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rdx_input::quality::Request;
use ring::rand::SystemRandom;

use super::{
    Capture, EncodedFrame, FrameSink, HostAction, HostConfig, HostController, QualityStats,
};
use crate::consts::{DATAGRAM_LAN, OFFER_SPACING};
use crate::control::DmOffer;
use crate::crypto::Ephemeral;
use crate::viewer::{ViewerEndpoint, ALLOW_LOOPBACK};

const STATUS_ACCEPTED: u8 = 0;
const STATUS_BIND_FAILED: u8 = 2;
const STATUS_TARGET_REFUSED: u8 = 5;
const KIND_ANSWER: u8 = 0x85;
const KIND_HOST_STATE: u8 = 0x86;
const HOST_STATE_STOPPED: u8 = 2;
const REASON_SUPERSEDED: u8 = 17;

fn loopback() -> IpAddr {
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

/// A port that was free a moment ago; never the public port, which a running host may hold.
fn free_port() -> u16 {
    let probe = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("probe bind");
    probe.local_addr().expect("probe address").port()
}

fn controller(port: u16, ephemeral_fallback: bool) -> HostController {
    let mut controller = HostController::new(HostConfig {
        enabled: true,
        preferred_port: port,
        ephemeral_fallback,
        wake: Arc::new(|| {}),
        admission: Arc::new(|| {}),
        input: None,
        encoders: crate::CodecSet::H264_ONLY,
    });
    controller.set_allow_loopback(true);
    controller
}

fn offer(offer_id: u32, target: IpAddr) -> Vec<u8> {
    let ephemeral = Ephemeral::generate(&SystemRandom::new()).expect("ephemeral key");
    DmOffer {
        offer_id,
        want_input: false,
        viewer_conn_id: 0x0102_0304,
        public_key: ephemeral.public,
        target,
        max_datagram: DATAGRAM_LAN,
        codecs: crate::CodecSet::H264_ONLY,
        preference: crate::CodecPreference::Automatic,
    }
    .encode()
    .to_vec()
}

/// Every DM message the controller queued, in order.
fn messages(controller: &mut HostController) -> Vec<Vec<u8>> {
    std::iter::from_fn(|| controller.poll())
        .filter_map(|action| match action {
            HostAction::SendControl(bytes) => Some(bytes),
            _ => None,
        })
        .collect()
}

/// The single DM_ANSWER among `messages` for `offer_id`: (status, udp_port).
fn answer(messages: &[Vec<u8>], offer_id: u32) -> (u8, u16) {
    let answers: Vec<&Vec<u8>> = messages
        .iter()
        .filter(|m| m[5] == KIND_ANSWER && m[8..12] == offer_id.to_be_bytes())
        .collect();
    assert_eq!(answers.len(), 1, "one answer for offer {offer_id}");
    let bytes = answers[0];
    (bytes[7], u16::from_be_bytes([bytes[48], bytes[49]]))
}

/// §6.4: for consent a datagram is heard at its kernel receive time however old that is, so one that waited
/// through a stall of more than a second is not credited as if it had just arrived; a stamp from the future is
/// held to the time it was read, and without a stamp that time is all there is.
#[test]
fn a_datagram_is_heard_for_consent_at_its_kernel_time_however_old() {
    use super::runtime::consent_time;
    let read = 5_000_000;
    assert_eq!(consent_time(Some(read - 2_000_000), read), read - 2_000_000);
    assert_eq!(consent_time(Some(read - 10_000), read), read - 10_000);
    assert_eq!(consent_time(Some(read + 1), read), read);
    assert_eq!(consent_time(None, read), read);
}

#[test]
fn target_refused_for_an_address_outside_the_allow_set() {
    let mut host = controller(free_port(), true);
    host.control(&offer(11, loopback()));
    assert_eq!(answer(&messages(&mut host), 11).0, STATUS_TARGET_REFUSED);
    assert_eq!(host.stats().attempts, 0);
}

#[test]
fn target_refused_for_an_allowed_address_no_interface_holds() {
    // A documentation address (RFC 5737): passes the class rules of §3.8 but is assigned nowhere.
    let unassigned = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 77));
    let mut host = controller(free_port(), true);
    host.allow_target(unassigned);
    host.control(&offer(12, unassigned));
    assert_eq!(answer(&messages(&mut host), 12).0, STATUS_TARGET_REFUSED);
}

#[test]
fn bind_failed_without_ephemeral_fallback_when_the_port_is_taken() {
    let taken = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("occupy a port");
    let port = taken.local_addr().expect("address").port();
    let mut host = controller(port, false);
    host.allow_target(loopback());
    host.control(&offer(13, loopback()));
    assert_eq!(answer(&messages(&mut host), 13).0, STATUS_BIND_FAILED);
}

#[test]
fn ephemeral_fallback_binds_another_port_when_allowed() {
    let taken = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("occupy a port");
    let port = taken.local_addr().expect("address").port();
    let mut host = controller(port, true);
    host.allow_target(loopback());
    host.control(&offer(14, loopback()));
    let (status, udp_port) = answer(&messages(&mut host), 14);
    assert_eq!(status, STATUS_ACCEPTED);
    assert_ne!(udp_port, port);
    assert_ne!(udp_port, 0);
}

#[test]
fn an_accepted_attempt_holds_its_port_exclusively() {
    let port = free_port();
    let mut host = controller(port, false);
    host.allow_target(loopback());
    host.control(&offer(15, loopback()));
    assert_eq!(answer(&messages(&mut host), 15), (STATUS_ACCEPTED, port));
    assert!(
        UdpSocket::bind((Ipv4Addr::LOCALHOST, port)).is_err(),
        "no other socket shares the attempt's port"
    );
    let mut second = controller(port, false);
    second.allow_target(loopback());
    second.control(&offer(16, loopback()));
    assert_eq!(answer(&messages(&mut second), 16).0, STATUS_BIND_FAILED);
}

/// §3.9, §12.2: accepting a newer offer closes the old socket and joins its threads before the new bind, so a
/// retry in the same session binds the same port again even without the ephemeral fallback.
#[test]
fn a_superseded_attempt_releases_its_port_before_the_retry_binds() {
    let port = free_port();
    let mut host = controller(port, false);
    host.allow_target(loopback());
    host.control(&offer(21, loopback()));
    assert_eq!(answer(&messages(&mut host), 21), (STATUS_ACCEPTED, port));
    std::thread::sleep(std::time::Duration::from_micros(
        (OFFER_SPACING + 100_000) as u64,
    ));
    host.control(&offer(22, loopback()));
    let sent = messages(&mut host);
    let stopped = sent
        .iter()
        .position(|m| m[5] == KIND_HOST_STATE && m[8..12] == 21u32.to_be_bytes())
        .expect("the superseded attempt reports stopped");
    assert_eq!(sent[stopped][7], HOST_STATE_STOPPED);
    assert_eq!(sent[stopped][12], REASON_SUPERSEDED);
    assert_eq!(answer(&sent, 22), (STATUS_ACCEPTED, port));
    let accepted = sent
        .iter()
        .position(|m| m[5] == KIND_ANSWER)
        .expect("answer");
    assert!(stopped < accepted, "stopped precedes the new answer");
    assert_eq!(host.stats().attempts, 2);
}

fn display() -> Capture {
    Capture {
        native_width: 2560,
        native_height: 1600,
        fit_width: 2560,
        fit_height: 1600,
        width: 2560,
        height: 1600,
        rate_hz: 120,
    }
}

/// Every action the controller has queued, in order.
fn actions(controller: &mut HostController) -> Vec<HostAction> {
    std::iter::from_fn(|| controller.poll()).collect()
}

fn is_quality(action: &HostAction) -> bool {
    matches!(
        action,
        HostAction::SetQuality { .. } | HostAction::SetAudioPoint(_) | HostAction::QualityState(_)
    )
}

/// Spec §13 and §15 "Host bounds": a session that did not settle `quality` is step 1 whatever its owner
/// passes on, and once it settled, a request beyond every bound is clamped to the host's and reported so,
/// with the request's serial echoed.
#[test]
fn quality_is_inert_until_the_session_settles_it_and_then_clamps_the_request() {
    let mut controller = controller(free_port(), true);
    let beyond = Request {
        manual: false,
        network_expensive: false,
        network_constrained: false,
        sound_may_reduce: true,
        serial: 7,
        scale_permille: 1,
        priority: 0,
        max_fps: 240,
        max_bitrate_kbps: 1_000_000,
        report: None,
    };
    controller.set_quality(beyond);
    controller.set_capture(display());
    controller.set_audio(true);
    controller.encoder_load(100, 50);
    let before = actions(&mut controller);
    assert!(!before.iter().any(is_quality), "{before:?}");
    assert_eq!(controller.stats().quality, QualityStats::default());

    controller.enable_quality();
    let after: Vec<HostAction> = actions(&mut controller)
        .into_iter()
        .filter(is_quality)
        .collect();
    let sizes: Vec<(u16, u8)> = after
        .iter()
        .filter_map(|action| match action {
            HostAction::SetQuality {
                long_edge_permille,
                max_fps,
            } => Some((*long_edge_permille, *max_fps)),
            _ => None,
        })
        .collect();
    assert_eq!(
        sizes,
        [(375, 0)],
        "the floor of 960 of 2560, and no cap below 120 fps"
    );
    let state = after
        .iter()
        .find_map(|action| match action {
            HostAction::QualityState(state) => Some(*state),
            _ => None,
        })
        .expect("a QUALITY_STATE");
    assert!(state.size_clamped && state.fps_clamped, "{state:?}");
    assert_eq!(state.serial, 7);
    assert_eq!(state.max_qp, 42, "priority 0's quantiser cap");
    assert_eq!(
        state.ceiling_kbps, 500_000,
        "before any attempt, priority 0's half of the gigabit asked, which a LAN path carries"
    );
    assert_eq!((state.floor_long_edge, state.fps_bound), (960, 120));
    assert_eq!((state.native_width, state.native_height), (2560, 1600));
}

/// A host controller and a viewer endpoint over loopback, with the test thread as the host's encoder. Every
/// frame it submits is a small key frame whose byte after the start code names the phase it belongs to, so
/// what the viewer delivers says which submission each `layout_gen` came with.
struct Streaming {
    host: HostController,
    sink: FrameSink,
    viewer: ViewerEndpoint,
    delivered: Receiver<(u8, u16)>,
    capturing: bool,
    /// The quantiser cap of the newest SetBitrate.
    max_qp: Option<u8>,
}

impl Streaming {
    fn start() -> Self {
        let mut host = controller(free_port(), true);
        host.allow_target(loopback());
        let (frames, delivered) = channel();
        let frames = Mutex::new(frames);
        let viewer = ViewerEndpoint::new(
            ALLOW_LOOPBACK,
            Box::new(move |frame| {
                let phase = frame.data[4];
                let _ = frames.lock().unwrap().send((phase, frame.layout_gen));
            }),
            Box::new(|_, _| {}),
        )
        .expect("viewer endpoint");
        let offer = viewer.offer(loopback(), 0).expect("offer");
        host.control(&offer);
        let sink = host.frame_sink();
        Self {
            host,
            sink,
            viewer,
            delivered,
            capturing: false,
            max_qp: None,
        }
    }

    /// Carries the control messages both ways and follows the host's capture actions.
    fn relay(&mut self) {
        while let Some(action) = self.host.poll() {
            match action {
                HostAction::SendControl(bytes) => {
                    let _ = self.viewer.control(&bytes);
                }
                HostAction::StartCapture { .. } => self.capturing = true,
                HostAction::StopCapture => self.capturing = false,
                HostAction::SetBitrate { max_qp, .. } => self.max_qp = Some(max_qp),
                _ => {}
            }
        }
        while let Some(message) = self.viewer.take_control() {
            self.host.control(&message);
        }
    }

    /// Submits one key frame of `phase` at `size` once the admission gate takes it.
    fn submit(&mut self, phase: u8, size: (u32, u32)) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.relay();
            if self.capturing && self.sink.ready() {
                let now = crate::time::now_us();
                let mut data = vec![0x5a; 2_000];
                data[..5].copy_from_slice(&[0, 0, 0, 1, phase]);
                let frame = EncodedFrame {
                    codec: crate::VideoCodec::H264,
                    data,
                    key: true,
                    recovery: false,
                    capture_us: now - 1_000,
                    encoded_us: now,
                    width: size.0,
                    height: size.1,
                };
                if self.sink.submit(frame) {
                    return;
                }
            }
            assert!(Instant::now() < deadline, "phase {phase}: no frame taken");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// The `layout_gen` values the viewer delivered for each phase, once a frame of phase `last` arrived.
    fn delivered_through(&mut self, last: u8) -> BTreeMap<u8, BTreeSet<u16>> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut phases: BTreeMap<u8, BTreeSet<u16>> = BTreeMap::new();
        while !phases.contains_key(&last) && Instant::now() < deadline {
            self.relay();
            while let Ok((phase, layout_gen)) =
                self.delivered.recv_timeout(Duration::from_millis(5))
            {
                phases.entry(phase).or_default().insert(layout_gen);
            }
        }
        phases
    }
}

/// The display-switch design, section 4: `begin_layout` gives the value the next submitted frame carries
/// whatever its size, so a switch between two displays of one size is told apart, and the size rule does not
/// count the frame that follows it a second time; a later size change still counts.
#[test]
fn begin_layout_names_the_next_frame_whatever_its_size() {
    const SMALL: (u32, u32) = (1280, 800);
    const LARGE: (u32, u32) = (1920, 1080);
    const FRAMES: usize = 3;
    let mut streaming = Streaming::start();
    for _ in 0..FRAMES {
        streaming.submit(0, SMALL);
    }
    let same_size = streaming.host.begin_layout();
    for _ in 0..FRAMES {
        streaming.submit(1, SMALL);
    }
    let new_size = streaming.host.begin_layout();
    for _ in 0..FRAMES {
        streaming.submit(2, LARGE);
    }
    for _ in 0..FRAMES {
        streaming.submit(3, SMALL);
    }
    let phases = streaming.delivered_through(3);
    let only = |phase: u8| -> u16 {
        let values = phases
            .get(&phase)
            .unwrap_or_else(|| panic!("phase {phase}: {phases:?}"));
        assert_eq!(values.len(), 1, "phase {phase}: {phases:?}");
        *values.first().expect("one value")
    };
    let before = only(0);
    assert_ne!(same_size, before, "begin_layout gives a new value");
    assert_eq!(
        only(1),
        same_size,
        "the next frame of the same size carries begin_layout's value"
    );
    assert_eq!(new_size, same_size.wrapping_add(1));
    assert_eq!(
        only(2),
        new_size,
        "a new size right after begin_layout is not counted again"
    );
    assert_eq!(
        only(3),
        new_size.wrapping_add(1),
        "a later size change still counts"
    );
}

/// Issue #814: a frame refused by `admit` (for example wrong codec, paused, or non-key while awaiting key)
/// must not advance `layout_gen` or consume a pending `begin_layout`.
#[test]
fn a_rejected_frame_does_not_mutate_layout_generation() {
    const SMALL: (u32, u32) = (1280, 800);
    const LARGE: (u32, u32) = (1920, 1080);
    let mut streaming = Streaming::start();
    streaming.submit(0, SMALL);
    let before = *streaming
        .delivered_through(0)
        .get(&0)
        .unwrap()
        .iter()
        .next()
        .unwrap();
    // Submit a frame of a different size with a mismatched codec (HEVC on an H.264 attempt) so admit refuses it.
    let now = crate::time::now_us();
    assert!(
        !streaming.sink.submit(EncodedFrame {
            codec: crate::VideoCodec::Hevc,
            key: true,
            recovery: false,
            capture_us: now,
            encoded_us: now,
            width: LARGE.0,
            height: LARGE.1,
            data: vec![0x99; 512],
        }),
        "wrong-codec frame must be refused"
    );
    // Submit a valid key frame at the original SMALL size: its layout_gen must equal phase 0's!
    streaming.submit(1, SMALL);
    let after = *streaming
        .delivered_through(1)
        .get(&1)
        .unwrap()
        .iter()
        .next()
        .unwrap();
    assert_eq!(
        after, before,
        "refused frame must not bump layout_gen for the original size"
    );
    // A refused frame right after begin_layout must not consume is_begun either.
    let begun = streaming.host.begin_layout();
    assert!(
        !streaming.sink.submit(EncodedFrame {
            codec: crate::VideoCodec::Hevc,
            key: true,
            recovery: false,
            capture_us: now + 1_000,
            encoded_us: now + 1_000,
            width: SMALL.0,
            height: SMALL.1,
            data: vec![0x99; 512],
        }),
        "wrong-codec frame after begin_layout must be refused"
    );
    streaming.submit(2, LARGE);
    let after_begun = *streaming
        .delivered_through(2)
        .get(&2)
        .unwrap()
        .iter()
        .next()
        .unwrap();
    assert_eq!(
        after_begun, begun,
        "refused frame must not consume begin_layout before the real new-size frame arrives"
    );
}

fn capture_of(size: (u32, u32)) -> Capture {
    Capture {
        native_width: size.0,
        native_height: size.1,
        fit_width: size.0,
        fit_height: size.1,
        width: size.0,
        height: size.1,
        rate_hz: 60,
    }
}

/// A key frame of a new picture at the same size (`begin_layout`, a display switch) is no size change: it
/// must not release the quantiser cap a `quality` session armed for a size change, so the key frame of the
/// new size, which comes after it, still goes out under the cap, and the cap ends with that frame.
#[test]
fn a_same_size_new_picture_leaves_the_size_switch_cap_to_the_new_size() {
    const SMALL: (u32, u32) = (1280, 800);
    const LARGE: (u32, u32) = (1920, 1080);
    let mut streaming = Streaming::start();
    streaming.submit(0, SMALL);
    streaming.host.enable_quality();
    streaming.host.set_capture(capture_of(SMALL));
    streaming.relay();
    let free = streaming.max_qp.expect("a SetBitrate at StartCapture");
    streaming.host.set_capture(capture_of(LARGE));
    streaming.relay();
    let capped = streaming.max_qp.expect("a SetBitrate");
    assert_ne!(capped, free, "the size change armed the cap");
    streaming.host.begin_layout();
    streaming.submit(1, SMALL);
    streaming.relay();
    assert_eq!(
        streaming.max_qp,
        Some(capped),
        "the same-size key frame of a new picture keeps the cap"
    );
    streaming.submit(2, LARGE);
    streaming.relay();
    assert_ne!(
        streaming.max_qp,
        Some(capped),
        "the new size's key frame releases the cap"
    );
}

#[test]
fn submit_slice_delivers_borrowed_frames_without_vec_copy() {
    let mut streaming = Streaming::start();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut payload = vec![0x3c; 2_000];
    for phase in 1u8..=4 {
        payload[..5].copy_from_slice(&[0, 0, 0, 1, phase]);
        loop {
            streaming.relay();
            if streaming.capturing && streaming.sink.ready() {
                let now = crate::time::now_us();
                let meta = crate::host::EncodedFrameMeta {
                    codec: crate::VideoCodec::H264,
                    key: true,
                    recovery: false,
                    capture_us: now - 1_000,
                    encoded_us: now,
                    width: 1280,
                    height: 800,
                };
                if streaming.sink.submit_slice(&payload, meta) {
                    break;
                }
            }
            assert!(Instant::now() < deadline, "phase {phase}: no slice taken");
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    let phases = streaming.delivered_through(4);
    for phase in 1u8..=4 {
        assert!(
            phases.contains_key(&phase),
            "missing phase {phase}: {phases:?}"
        );
    }
}
