//! The host controller and the viewer endpoint over real loopback UDP, through the public API only.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rdx_direct_media::host::{
    EncodedFrame, FrameSink, HostAction, HostConfig, HostController, HostInputSink,
};
use rdx_direct_media::viewer::{ViewerEndpoint, ALLOW_LOOPBACK, WANT_INPUT_LANE};
use rdx_direct_media::{is_dm_control, Reason};

const STATE_PRESENTING: u32 = 4;
const STATE_STOPPED: u32 = 6;
const EVENT_CONTROL: u32 = 1;
const EVENT_STATE: u32 = 2;
const EVENT_INPUT: u32 = 3;
const INPUT_READY: u32 = 1;
/// The size of the synthetic encoder's frames between key frames.
const DELTA_BYTES: usize = 5_000;

#[derive(Default)]
struct Sink {
    packets: Mutex<Vec<Vec<u8>>>,
}

impl HostInputSink for Sink {
    fn forward(&self, rdxi: &[u8], _latest: bool) -> bool {
        self.packets.lock().unwrap().push(rdxi.to_vec());
        true
    }
}

enum Note {
    Frame { id: u32, key: bool, length: usize },
    Event(u32, u32),
}

struct Encoder {
    running: Arc<AtomicBool>,
    force_key: Arc<AtomicBool>,
}

impl Encoder {
    /// A 60 fps synthetic encoder that starts encodes only when the admission gate is open (§7.4); every frame but the
    /// key frame is `delta_bytes` long.
    fn start(sink: FrameSink, delta_bytes: usize) -> (Self, std::thread::JoinHandle<()>) {
        let running = Arc::new(AtomicBool::new(false));
        let worker_running = Arc::downgrade(&running);
        let force_key = Arc::new(AtomicBool::new(true));
        let encoder = Self {
            running,
            force_key: force_key.clone(),
        };
        let thread = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(20);
            let frame_interval = Duration::from_millis(16);
            let mut next_frame = Instant::now() + frame_interval;
            while Instant::now() < deadline {
                let Some(running) = worker_running.upgrade() else {
                    break;
                };
                let max_sleep = if cfg!(target_os = "macos") && running.load(Ordering::Acquire) {
                    Duration::from_micros(500)
                } else {
                    frame_interval
                };
                while let Some(left) = next_frame.checked_duration_since(Instant::now()) {
                    std::thread::sleep(left.min(max_sleep));
                }
                next_frame = Instant::now() + frame_interval;
                if !running.load(Ordering::Acquire) || !sink.ready() {
                    continue;
                }
                let key = force_key.swap(false, Ordering::AcqRel);
                let size = if key { 60_000 } else { delta_bytes };
                let mut data = vec![0x5au8; size];
                data[..4].copy_from_slice(&[0, 0, 0, 1]);
                let now = rdx_direct_media::now_us();
                let frame = EncodedFrame {
                    codec: rdx_direct_media::VideoCodec::H264,
                    data,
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
        (encoder, thread)
    }
}

fn loopback() -> IpAddr {
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

fn key_down_packet() -> Vec<u8> {
    let mut packet = b"RDXI\x01\x06".to_vec();
    packet.resize(33, 1);
    packet
}

struct Harness {
    host: HostController,
    viewer: ViewerEndpoint,
    notes: Receiver<Note>,
    encoder: Encoder,
    actions: Vec<HostAction>,
    state: u32,
    input_ready: bool,
    /// Whether the viewer's DM_STATE messages reach the host, as the session's signalling would carry them.
    relays_viewer_control: bool,
    frames: Vec<(u32, bool, usize)>,
}

impl Harness {
    fn new(sink: Arc<Sink>) -> Self {
        Self::on(sink, loopback())
    }

    /// A harness whose host accepts `address` (IPv4 or IPv6 loopback) as its target.
    fn on(sink: Arc<Sink>, address: IpAddr) -> Self {
        Self::with_wake(sink, address, Arc::new(|| {}))
    }

    /// A harness whose host calls `wake` wherever a session's host would wake its owner.
    fn with_wake(sink: Arc<Sink>, address: IpAddr, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self::streaming(sink, address, wake, DELTA_BYTES)
    }

    /// A harness whose encoder makes frames of `delta_bytes` bytes (the key frame excepted).
    fn streaming(
        sink: Arc<Sink>,
        address: IpAddr,
        wake: Arc<dyn Fn() + Send + Sync>,
        delta_bytes: usize,
    ) -> Self {
        let config = HostConfig {
            enabled: true,
            preferred_port: 0,
            ephemeral_fallback: true,
            wake,
            admission: Arc::new(|| {}),
            input: Some(sink),
            encoders: rdx_direct_media::CodecSet::H264_ONLY,
        };
        let mut host = HostController::new(config);
        host.set_allow_loopback(true);
        host.allow_target(address);
        let (tx, notes) = channel::<Note>();
        let frame_tx: Mutex<Sender<Note>> = Mutex::new(tx.clone());
        let event_tx: Mutex<Sender<Note>> = Mutex::new(tx);
        let viewer = ViewerEndpoint::new(
            WANT_INPUT_LANE | ALLOW_LOOPBACK,
            Box::new(move |frame| {
                let note = Note::Frame {
                    id: frame.frame_id,
                    key: frame.key,
                    length: frame.data.len(),
                };
                let _ = frame_tx.lock().unwrap().send(note);
            }),
            Box::new(move |kind, detail| {
                let _ = event_tx.lock().unwrap().send(Note::Event(kind, detail));
            }),
        )
        .unwrap();
        let (encoder, _thread) = Encoder::start(host.frame_sink(), delta_bytes);
        Self {
            host,
            viewer,
            notes,
            encoder,
            actions: Vec::new(),
            state: 0,
            input_ready: false,
            relays_viewer_control: true,
            frames: Vec::new(),
        }
    }

    /// One round of the owner's `poll`, with every action it gives run.
    fn poll_host(&mut self) {
        while let Some(action) = self.host.poll() {
            match &action {
                HostAction::SendControl(bytes) => self.viewer.control(bytes).unwrap(),
                HostAction::StartCapture { .. } => {
                    self.encoder.running.store(true, Ordering::Release)
                }
                HostAction::StopCapture => self.encoder.running.store(false, Ordering::Release),
                HostAction::RequestKeyframe => {
                    self.encoder.force_key.store(true, Ordering::Release)
                }
                _ => {}
            }
            self.actions.push(action);
        }
    }

    /// Relays DM messages both ways, runs host actions and plays the addon (presented on every frame).
    fn pump(&mut self, until: impl Fn(&Self) -> bool, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            self.poll_host();
            let wait = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(2));
            for note in self
                .notes
                .recv_timeout(wait)
                .into_iter()
                .chain(self.notes.try_iter())
                .take(32)
            {
                match note {
                    Note::Frame { id, key, length } => {
                        self.frames.push((id, key, length));
                        let _ = self.viewer.decoded(id, rdx_direct_media::now_us(), false);
                        let _ = self.viewer.presented(id, rdx_direct_media::now_us(), 0);
                    }
                    Note::Event(EVENT_CONTROL, _) => {
                        while let Some(message) = self.viewer.take_control() {
                            assert!(is_dm_control(&message));
                            if self.relays_viewer_control {
                                self.host.control(&message);
                            }
                        }
                    }
                    Note::Event(EVENT_STATE, detail) => self.state = detail & 0xff,
                    Note::Event(EVENT_INPUT, INPUT_READY) => self.input_ready = true,
                    Note::Event(..) => {}
                }
            }
            if until(self) {
                return Instant::now() < deadline;
            }
        }
        false
    }
}

#[test]
fn offer_answer_handshake_presenting_input_and_stop_over_loopback() {
    let sink = Arc::new(Sink::default());
    let mut harness = Harness::new(sink.clone());
    let offer = harness.viewer.offer(loopback(), 0).unwrap();
    assert_eq!(offer.len(), 72);
    harness.host.control(&offer);
    assert!(
        harness.pump(
            |h| h.state == STATE_PRESENTING && h.input_ready,
            Duration::from_secs(5)
        ),
        "presenting: state {} stats {:?}",
        harness.state,
        harness.viewer.stats()
    );
    assert!(harness.pump(
        |h| h.actions.contains(&HostAction::PauseWebrtcVideo),
        Duration::from_secs(2)
    ));
    assert!(harness.host.is_presenting());
    let first = harness.frames[0];
    assert_eq!(
        (first.0, first.1),
        (1, true),
        "the first frame is id 1 and a key frame"
    );
    assert_eq!(first.2, 60_000);
    harness.viewer.send_input(&key_down_packet()).unwrap();
    assert!(harness.pump(
        |_| !sink.packets.lock().unwrap().is_empty(),
        Duration::from_secs(2)
    ));
    assert_eq!(sink.packets.lock().unwrap()[0], key_down_packet());
    assert!(harness.pump(|h| h.frames.len() >= 20, Duration::from_secs(5)));
    let ids: Vec<u32> = harness.frames.iter().map(|frame| frame.0).collect();
    assert!(
        ids.windows(2).all(|pair| pair[1] > pair[0]),
        "strictly ordered delivery"
    );
    let stats = harness.host.stats();
    assert_eq!(stats.attempts, 1);
    assert_eq!(stats.validated, 1);
    assert!(stats.frames >= 20);
    harness.viewer.stop(Reason::UserStopped);
    assert!(harness.pump(
        |h| h.actions.contains(&HostAction::ResumeWebrtcVideo),
        Duration::from_secs(2)
    ));
    let resume = harness
        .actions
        .iter()
        .position(|a| *a == HostAction::ResumeWebrtcVideo)
        .unwrap();
    let stop = harness
        .actions
        .iter()
        .position(|a| *a == HostAction::StopCapture)
        .unwrap();
    let stopped = harness.actions.iter().rposition(
        |a| matches!(a, HostAction::SendControl(bytes) if bytes[5] == 0x86 && bytes[7] == 2),
    );
    assert!(
        resume < stop && stop < stopped.expect("DM_HOST_STATE stopped"),
        "{:?}",
        harness.actions
    );
    assert_eq!(harness.state, STATE_STOPPED);
    assert!(!harness.host.is_presenting());
}

/// docs/direct.md §6.4: consent is judged by what has arrived. The host's receive thread stands still for
/// 300 ms outside the engine (here in the wake callback, where a session's host would stand in a slow send or
/// on a loaded machine) while the viewer's PINGs go on arriving in the socket. The owner's `poll` then
/// reaches the consent timer first and must read what arrived before it judges: no pause, no key frame for
/// one, and the frames go on.
///
/// Only where the kernel stamps arrivals: elsewhere a datagram read late counts from its reading, and such a
/// host pauses as it did.
///
/// It runs on the real clock. A machine so loaded that the 300 ms came out as 500 ms or more has stalled the
/// viewer too, and then the silence may be real, so such a run decides nothing and the test tries again, three
/// times in all.
#[cfg(target_vendor = "apple")]
#[test]
fn a_host_that_stalled_judges_consent_by_what_arrived_meanwhile() {
    const TRIES: usize = 3;
    let stalls: Vec<Duration> = (0..TRIES)
        .map_while(|_| stall_too_long_to_judge())
        .collect();
    assert!(
        stalls.len() < TRIES,
        "no run kept the stall under {STALL_LIMIT:?} ({stalls:?}): rerun this test alone"
    );
}

#[cfg(target_vendor = "apple")]
const STALL_LIMIT: Duration = Duration::from_millis(500);

/// One run of the stalled host. None when it was judged (and its assertions held); the stall's length when
/// that was `STALL_LIMIT` or more, which decides nothing.
#[cfg(target_vendor = "apple")]
fn stall_too_long_to_judge() -> Option<Duration> {
    const RECOVER_DECODE_ERROR: u32 = 3;
    const STALL: Duration = Duration::from_millis(300);

    let armed = Arc::new(AtomicBool::new(false));
    let (entered_tx, entered) = channel::<()>();
    let (release, release_rx) = channel::<()>();
    let gate = Mutex::new((entered_tx, release_rx));
    let wake = {
        let armed = armed.clone();
        Arc::new(move || {
            let on_receive_thread = std::thread::current().name() == Some("rdx-dm-host-recv");
            if on_receive_thread && armed.swap(false, Ordering::AcqRel) {
                let gate = gate.lock().unwrap();
                let _ = gate.0.send(());
                let _ = gate.1.recv_timeout(Duration::from_secs(5));
            }
        })
    };
    let mut harness = Harness::with_wake(Arc::new(Sink::default()), loopback(), wake);
    let offer = harness.viewer.offer(loopback(), 0).unwrap();
    harness.host.control(&offer);
    assert!(harness.pump(
        |h| h.state == STATE_PRESENTING && h.frames.len() >= 10,
        Duration::from_secs(5)
    ));

    // A RECOVER makes the receive thread queue an action and wake the owner, and there it stands still.
    let newest = harness.frames.last().expect("a frame").0;
    armed.store(true, Ordering::Release);
    harness
        .viewer
        .request_keyframe(newest, RECOVER_DECODE_ERROR)
        .unwrap();
    entered
        .recv_timeout(Duration::from_secs(2))
        .expect("the receive thread stands still");
    let stalled = Instant::now();
    std::thread::sleep(STALL);
    harness.poll_host();
    let stalled = stalled.elapsed();
    release.send(()).unwrap();
    if stalled >= STALL_LIMIT {
        return Some(stalled);
    }

    let seen = harness.frames.len();
    assert!(
        harness.pump(|h| h.frames.len() >= seen + 10, Duration::from_secs(5)),
        "frames go on: state {} stats {:?}",
        harness.state,
        harness.viewer.stats()
    );
    let stats = harness.host.stats();
    assert_eq!(
        (stats.consent_pauses, stats.unpause_keys),
        (0, 0),
        "{stats:?}"
    );
    assert_eq!(harness.state, STATE_PRESENTING);
    None
}

/// The same path through `sim::UdpProxy` with 5 % random loss each way: the answer names the proxy's port, the
/// keys still agree, FEC and key-frame recovery keep delivery strictly ordered.
#[cfg(feature = "sim")]
#[test]
fn streams_in_order_through_a_lossy_udp_proxy() {
    use rdx_direct_media::sim::{Impairment, UdpProxy};

    let sink = Arc::new(Sink::default());
    let mut harness = Harness::new(sink);
    let proxy = UdpProxy::start(
        loopback(),
        Impairment::random(0.05),
        Impairment::random(0.05),
        0x5eed,
    )
    .unwrap();
    harness
        .host
        .set_advertised_port(Some(proxy.address().port()));
    let offer = harness.viewer.offer(loopback(), 0).unwrap();
    harness.host.control(&offer);
    let bound = harness.host.bound_port().expect("the host bound a port");
    assert_ne!(bound, proxy.address().port());
    proxy.set_upstream(std::net::SocketAddr::new(loopback(), bound));
    assert!(
        harness.pump(|h| h.frames.len() >= 60, Duration::from_secs(10)),
        "frames {} state {} stats {:?}",
        harness.frames.len(),
        harness.state,
        harness.viewer.stats()
    );
    let ids: Vec<u32> = harness.frames.iter().map(|frame| frame.0).collect();
    assert!(ids.windows(2).all(|pair| pair[1] > pair[0]));
    let (up, down) = proxy.stats();
    assert!(up.dropped > 0 && down.dropped > 0, "{up:?} {down:?}");
    assert_eq!(harness.state, STATE_PRESENTING);
}

/// The local addresses of this process's UDP sockets of `address`'s family bound to `port`, as `lsof -iUDP` would
/// list the host's sockets on the Direct media port. A wildcard of that family is listed too.
#[cfg(all(feature = "sim", target_os = "macos"))]
fn udp_sockets_on(address: IpAddr, port: u16) -> Vec<std::net::SocketAddr> {
    let mut found = Vec::new();
    for fd in 0..4096 {
        let mut kind: libc::c_int = 0;
        let mut length = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: SO_TYPE writes one c_int; an fd that is not a socket fails without effect.
        let is_socket = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_TYPE,
                (&mut kind as *mut libc::c_int).cast(),
                &mut length,
            )
        } == 0;
        if !is_socket || kind != libc::SOCK_DGRAM {
            continue;
        }
        // SAFETY: borrows an open socket for this iteration without closing it.
        let borrowed = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
        let socket = socket2::SockRef::from(&borrowed);
        if let Some(local) = socket.local_addr().ok().and_then(|a| a.as_socket()) {
            if local.port() == port && local.is_ipv4() == address.is_ipv4() {
                found.push(local);
            }
        }
    }
    found
}

/// §5.3, §6.3 round 6 (macOS): a viewer that rebinds mid-stream, closing its old port first, is revalidated within
/// one challenge round trip and keeps the attempt; the host's datagrams to the closed port meet ICMP port unreachable
/// on its connected socket without ending anything. Before and after, the host holds exactly a listener and one
/// connected socket on the Direct media port, both on the exact target address, and once the attempt is joined its
/// port binds again without SO_REUSEPORT: no socket of the attempt outlives it.
#[cfg(all(feature = "sim", target_os = "macos"))]
#[test]
fn a_viewer_that_rebinds_mid_stream_is_revalidated_on_exact_sockets() {
    use rdx_direct_media::sim::{Impairment, UdpProxy};
    use std::net::{Ipv6Addr, SocketAddr, UdpSocket};

    for address in [loopback(), IpAddr::V6(Ipv6Addr::LOCALHOST)] {
        let mut harness = Harness::on(Arc::new(Sink::default()), address);
        let proxy = UdpProxy::start(address, Impairment::clean(), Impairment::clean(), 7).unwrap();
        harness
            .host
            .set_advertised_port(Some(proxy.address().port()));
        let offer = harness.viewer.offer(address, 0).unwrap();
        harness.host.control(&offer);
        let port = harness.host.bound_port().expect("bound");
        let target = SocketAddr::new(address, port);
        proxy.set_upstream(target);
        assert!(
            harness.pump(
                |h| h.state == STATE_PRESENTING && h.frames.len() >= 10,
                Duration::from_secs(5)
            ),
            "{address}: presenting"
        );
        assert_eq!(udp_sockets_on(address, port), vec![target; 2], "{address}");
        let seen = harness.frames.len();
        let rebound = Instant::now();
        proxy.rebind_upstream().unwrap();
        assert!(
            harness.pump(|h| h.frames.len() > seen + 2, Duration::from_millis(600)),
            "{address}: frames resume after the rebind"
        );
        eprintln!(
            "{address}: video resumed {:?} after the rebind; host send errors {}",
            rebound.elapsed(),
            harness.host.stats().send_errors
        );
        assert!(harness.pump(|h| h.frames.len() > seen + 30, Duration::from_secs(2)));
        assert_eq!(harness.state, STATE_PRESENTING, "{address}");
        let stats = harness.host.stats();
        assert_eq!((stats.attempts, stats.failures), (1, 0), "{address}");
        assert_eq!(udp_sockets_on(address, port), vec![target; 2], "{address}");
        harness.viewer.stop(Reason::UserStopped);
        assert!(harness.pump(
            |h| h.actions.contains(&HostAction::ResumeWebrtcVideo),
            Duration::from_secs(2)
        ));
        assert!(udp_sockets_on(address, port).is_empty(), "{address}");
        assert!(
            UdpSocket::bind(target).is_ok(),
            "{address}: the port binds again without SO_REUSEPORT"
        );
    }
}

impl Harness {
    /// Offers, relays the answer and pumps until the viewer presents.
    fn connect(&mut self) {
        self.connect_over(0);
    }

    /// [`Self::connect`] for a path whose ICE round trip was `ice_rtt_us`, which sets the attempt's RTT gate.
    fn connect_over(&mut self, ice_rtt_us: u32) {
        let offer = self.viewer.offer(loopback(), ice_rtt_us).unwrap();
        self.host.control(&offer);
        assert!(
            self.pump(|h| h.state == STATE_PRESENTING, Duration::from_secs(10)),
            "presenting: state {} stats {:?}",
            self.state,
            self.viewer.stats()
        );
    }
}

/// Quality controls §9: the loss fraction comes from the cumulative shard counts that FEEDBACK carries, and the
/// endpoint's stats must carry them too. Both stayed 0 until the stats read them from the reassembly.
#[test]
fn the_stats_count_the_shards_received_and_expected() {
    let mut harness = Harness::new(Arc::new(Sink::default()));
    harness.connect();
    assert!(harness.pump(|h| h.frames.len() >= 40, Duration::from_secs(10)));
    let stats = harness.viewer.stats();
    assert!(
        stats.shards_received >= 40 && stats.shards_received <= stats.shards_expected,
        "{stats:?}"
    );
}

/// §14: `set_impair` passes the endpoint's datagrams through the simulator's link. At 5 % loss each way the shard
/// counts show the gap the lost datagrams leave: the share the viewer missed is the loss fraction the core
/// reports (§9), here read from the endpoint under its own session.
#[cfg(feature = "impair")]
#[test]
fn shards_lost_on_the_impaired_link_show_in_the_counters() {
    let mut harness = Harness::new(Arc::new(Sink::default()));
    harness.viewer.set_impair(0, "loss5").unwrap();
    harness.connect();
    assert!(
        harness.pump(|h| h.frames.len() >= 80, Duration::from_secs(20)),
        "frames {} stats {:?}",
        harness.frames.len(),
        harness.viewer.stats()
    );
    let stats = harness.viewer.stats();
    let missed = 1.0 - stats.shards_received as f64 / stats.shards_expected as f64;
    assert!(
        (0.01..0.15).contains(&missed),
        "missed {missed:.3} of {} shards: {stats:?}",
        stats.shards_expected
    );
}

/// §14: a `rate8` link on the endpoint's path caps what the viewer takes in at 8 Mbps with a 100 ms queue, whatever
/// the host sends. This host sends about 20 Mbps and does not adapt, which no real host does: its bitrate follows
/// the feedback. The attempt then ends in a loss storm once the queue overflows, so the bytes are counted from the
/// call to the end of the window whether or not it lasts. What the engine took stays under what 8 Mbps and a full
/// queue deliver, and over what the queue holds, so the link neither lets the traffic past nor drops all of it.
#[cfg(feature = "impair")]
#[test]
fn a_rate8_link_caps_what_the_endpoint_receives() {
    const WINDOW: Duration = Duration::from_secs(2);
    const QUEUE_BYTES: u64 = 8_000_000 / 8 / 10;
    // What the receive thread takes between the stats read and the call, before the link is in force.
    const SLACK_BYTES: u64 = 30_000;
    let mut harness = Harness::streaming(
        Arc::new(Sink::default()),
        loopback(),
        Arc::new(|| {}),
        40_000,
    );
    harness.connect();
    let before = harness.viewer.stats().bytes_received;
    let started = Instant::now();
    harness.viewer.set_impair(0, "rate8").unwrap();
    harness.pump(|_| false, WINDOW);
    let taken = harness.viewer.stats().bytes_received - before;
    let cap = (8_000_000 / 8) as f64 * started.elapsed().as_secs_f64();
    let cap = cap as u64 + QUEUE_BYTES + SLACK_BYTES;
    assert!(taken <= cap, "took {taken} bytes in {WINDOW:?}, cap {cap}");
    assert!(
        taken >= QUEUE_BYTES,
        "took {taken} bytes: {:?}",
        harness.viewer.stats()
    );
}

/// §14: `relay` holds a datagram 60 ms each way, so the shortest round trip the viewer measures cannot be under
/// 120 ms. A link on one direction only would leave it near 60, and none at all at the loopback's 0.2.
#[cfg(feature = "impair")]
#[test]
fn a_relay_link_delays_both_directions_of_the_endpoint() {
    let mut harness = Harness::new(Arc::new(Sink::default()));
    harness.viewer.set_impair(0, "relay").unwrap();
    harness.connect_over(125_000);
    assert!(harness.pump(|h| h.frames.len() >= 10, Duration::from_secs(10)));
    let stats = harness.viewer.stats();
    assert!(
        stats.min_rtt_us >= 119_000,
        "shortest round trip {} us: {stats:?}",
        stats.min_rtt_us
    );
}

/// §14: an orderly stop under a delaying profile still reaches the host. The CLOSE copies wait out `relay`'s 60 ms
/// in the link, and the socket closes once the last copy is sent: what the link still holds then is sent first, so
/// the host ends the attempt as `closed_by_peer` at once, not after its liveness timeout.
#[cfg(feature = "impair")]
#[test]
fn a_stop_under_a_delaying_link_still_closes_the_host_side() {
    let mut harness = Harness::new(Arc::new(Sink::default()));
    harness.viewer.set_impair(0, "relay").unwrap();
    harness.connect_over(125_000);
    harness.relays_viewer_control = false;
    harness.viewer.stop(Reason::UserStopped);
    let ended = |action: &HostAction| matches!(action, HostAction::SendControl(bytes) if bytes[5] == 0x86 && bytes[7] == 2);
    assert!(
        harness.pump(|h| h.actions.iter().any(ended), Duration::from_millis(1500)),
        "the host did not end the attempt: {:?}",
        harness.actions
    );
    let HostAction::SendControl(state) = harness.actions.iter().rfind(|a| ended(a)).unwrap() else {
        unreachable!()
    };
    assert_eq!(state[12], Reason::ClosedByPeer.code());
}
