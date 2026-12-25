//! Input in a Direct version 2 session over real loopback UDP, through the public API and with the two real
//! ends of the lease: `rdx_input::Controller` behind the host's input lane, as the host's session loop holds
//! it, and `rdx_input::viewer::Scheduler` in front of the viewer's, as the viewer's session core holds it.
//! Grants travel as GRANT packets and nowhere else.
//!
//! The harness plays both owners by the calling rules on `HostController` and `ViewerEndpoint`: the host
//! revokes its lease at every `StopCapture`; the viewer gives its scheduler a grant only while the lane is
//! ready, and tells it `revoked` when an attempt ends.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rdx_direct_media::host::{
    EncodedFrame, FrameSink, HostAction, HostConfig, HostController, HostInputSink,
};
use rdx_direct_media::viewer::{
    DmError, ViewerEndpoint, ALLOW_LOOPBACK, EVENT_GRANT, EVENT_INPUT, WANT_INPUT_LANE,
};
use rdx_direct_media::{is_dm_paths, DmVersion, GrantError, PathClass, PathEntry, Reason};
use rdx_input::viewer::{encode, parse_grant, Scheduler};
use rdx_input::{
    Action, Controller, Grant, InputSink, KeyTransition, Message, PhysicalKey, SessionEpoch,
};

const BINDING: [u8; 32] = [0xb1; 32];
const DATAGRAM_CAP: u16 = 1400;
const STATE_PRESENTING: u32 = 4;
/// Detail of an INPUT event: the lane is ready (§13.2).
const INPUT_READY: u32 = 1;
/// The lane's own limit without acknowledgement progress (§10.3).
const INPUT_LANE_FAIL: Duration = Duration::from_secs(3);
const PATIENCE: Duration = Duration::from_secs(5);

fn loopback() -> IpAddr {
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

/// The host's input sink: every RDXI packet the lane forwarded, in lane order.
#[derive(Default)]
struct Lane(Mutex<Vec<Vec<u8>>>);

impl HostInputSink for Lane {
    fn forward(&self, rdxi: &[u8], _latest: bool) -> bool {
        self.0.lock().expect("lane").push(rdxi.to_vec());
        true
    }
}

/// What the host's `Controller` did to the desktop.
#[derive(Clone, Default)]
struct Desktop(Arc<Mutex<Vec<Action>>>);

impl InputSink for Desktop {
    type Error = ();

    fn emit(&mut self, action: Action) -> Result<(), ()> {
        self.0.lock().expect("desktop").push(action);
        Ok(())
    }
}

/// A 60 fps synthetic encoder behind the admission gate (§7.4), as `tests/standalone.rs` has.
struct Encoder {
    is_running: Arc<AtomicBool>,
    wants_key: Arc<AtomicBool>,
    is_done: Arc<AtomicBool>,
}

impl Encoder {
    fn start(sink: FrameSink) -> Self {
        let encoder = Self {
            is_running: Arc::new(AtomicBool::new(false)),
            wants_key: Arc::new(AtomicBool::new(true)),
            is_done: Arc::new(AtomicBool::new(false)),
        };
        let (is_running, wants_key, is_done) = (
            encoder.is_running.clone(),
            encoder.wants_key.clone(),
            encoder.is_done.clone(),
        );
        std::thread::spawn(move || {
            while !is_done.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(16));
                if !is_running.load(Ordering::Acquire) || !sink.ready() {
                    continue;
                }
                let key = wants_key.swap(false, Ordering::AcqRel);
                let mut data = vec![0x5au8; if key { 60_000 } else { 5_000 }];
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
                    wants_key.store(true, Ordering::Release);
                }
            }
        });
        encoder
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        self.is_done.store(true, Ordering::Release);
    }
}

enum Note {
    Frame(u32),
    Event(u32, u32),
}

fn endpoint() -> (ViewerEndpoint, Receiver<Note>) {
    let (frames, notes) = channel::<Note>();
    let events = frames.clone();
    let viewer = ViewerEndpoint::new_for(
        DmVersion::V2,
        ALLOW_LOOPBACK | WANT_INPUT_LANE,
        Box::new(move |frame| {
            let _ = frames.send(Note::Frame(frame.frame_id));
        }),
        Box::new(move |kind, detail| {
            let _ = events.send(Note::Event(kind, detail));
        }),
    )
    .expect("a version 2 endpoint");
    (viewer, notes)
}

/// One signaling session with both of its owners: the host's loop and the viewer's core.
struct Session {
    clock: Instant,
    host: HostController,
    encoder: Encoder,
    lane: Arc<Lane>,
    /// Packets of `lane` the host's `Controller` has been given.
    lane_taken: usize,
    input: Controller<Desktop>,
    desktop: Desktop,
    /// Whether the host's loop runs its `Controller`'s grant schedule yet.
    is_granting: bool,
    /// `StopCapture` actions, each of which revoked the lease.
    stops: usize,
    /// The newest DM_PATHS, which every new endpoint is given.
    list: Option<Vec<u8>>,
    viewer: ViewerEndpoint,
    notes: Receiver<Note>,
    is_lane_ready: bool,
    grant_events: usize,
    scheduler: Scheduler,
    /// Every grant the scheduler was given, in order.
    granted: Vec<Grant>,
}

impl Session {
    fn new() -> Self {
        let lane = Arc::new(Lane::default());
        let input: Arc<dyn HostInputSink> = lane.clone();
        let mut host = HostController::new_for(
            DmVersion::V2,
            HostConfig {
                enabled: true,
                preferred_port: 0,
                ephemeral_fallback: true,
                wake: Arc::new(|| {}),
                admission: Arc::new(|| {}),
                input: Some(input),
                encoders: rdx_direct_media::CodecSet::H264_ONLY,
            },
        )
        .expect("a version 2 controller");
        host.set_allow_loopback(true);
        host.set_binding(BINDING).expect("binding");
        let entry = PathEntry {
            class: PathClass::Tailscale,
            address: loopback(),
        };
        host.set_paths(&[entry]).expect("a list");
        let encoder = Encoder::start(host.frame_sink());
        let desktop = Desktop::default();
        let epoch = SessionEpoch::new(0x5eed).expect("a nonzero epoch");
        let (viewer, notes) = endpoint();
        Self {
            clock: Instant::now(),
            host,
            encoder,
            lane,
            lane_taken: 0,
            input: Controller::new(epoch, desktop.clone()),
            desktop,
            is_granting: false,
            stops: 0,
            list: None,
            viewer,
            notes,
            is_lane_ready: false,
            grant_events: 0,
            scheduler: Scheduler::new(),
            granted: Vec::new(),
        }
    }

    fn now(&self) -> Duration {
        self.clock.elapsed()
    }

    fn desktop(&self) -> Vec<Action> {
        self.desktop.0.lock().expect("desktop").clone()
    }

    fn forwarded(&self) -> usize {
        self.lane.0.lock().expect("lane").len()
    }

    /// The session's next attempt: a new endpoint, given the newest list, offers.
    fn next_attempt(&mut self) {
        let (viewer, notes) = endpoint();
        (self.viewer, self.notes, self.is_lane_ready) = (viewer, notes, false);
        let list = self.list.as_ref().expect("the host's list");
        self.viewer
            .paths(list, &[Some(loopback())])
            .expect("the list");
        self.offer();
    }

    /// The endpoint's offer, handed to the host. The session's first one goes out before the host's list was
    /// relayed, which then arrives ahead of the answer.
    fn offer(&mut self) {
        let offer = self
            .viewer
            .offer_standalone(BINDING, DATAGRAM_CAP)
            .expect("offer");
        self.host.control(&offer);
    }

    /// The host's session loop, one turn: its actions, the lane's packets, and a grant when one is due.
    fn host_turn(&mut self) {
        let now = self.now();
        while let Some(action) = self.host.poll() {
            match action {
                HostAction::SendControl(bytes) if is_dm_paths(&bytes) => {
                    let _ = self.viewer.paths(&bytes, &[Some(loopback())]);
                    self.list = Some(bytes);
                }
                HostAction::SendControl(bytes) => {
                    let _ = self.viewer.control(&bytes);
                }
                HostAction::StartCapture { .. } => {
                    self.encoder.is_running.store(true, Ordering::Release)
                }
                HostAction::StopCapture => {
                    self.encoder.is_running.store(false, Ordering::Release);
                    self.stops += 1;
                    self.input.revoke_lease(now).expect("held input released");
                }
                HostAction::RequestKeyframe => {
                    self.encoder.wants_key.store(true, Ordering::Release)
                }
                _ => {}
            }
        }
        let forwarded: Vec<Vec<u8>> = self.lane.0.lock().expect("lane")[self.lane_taken..].to_vec();
        self.lane_taken += forwarded.len();
        for packet in forwarded {
            self.input
                .receive(&packet, now)
                .expect("a well-formed packet");
        }
        if self.is_granting {
            if let Some(grant) = self.input.tick(now).expect("a grant schedule") {
                // A grant that is not sent is not missed: the next one is 250 ms away.
                let _ = self.host.send_grant(grant.encode());
            }
        }
    }

    /// The viewer's session core, one turn: its messages, frames and events, a grant for the scheduler while
    /// the lane is ready, and what the scheduler has to send.
    fn viewer_turn(&mut self) {
        while let Some(message) = self.viewer.take_control() {
            self.host.control(&message);
        }
        while let Ok(note) = self.notes.recv_timeout(Duration::from_millis(2)) {
            match note {
                Note::Frame(id) => {
                    let now = rdx_direct_media::now_us();
                    let _ = self.viewer.decoded(id, now, false);
                    let _ = self.viewer.presented(id, now, 0);
                }
                Note::Event(EVENT_GRANT, _) => self.grant_events += 1,
                Note::Event(EVENT_INPUT, detail) => self.is_lane_ready = detail == INPUT_READY,
                Note::Event(..) => {}
            }
        }
        if !self.is_lane_ready {
            return;
        }
        let now = self.now();
        if let Some(bytes) = self.viewer.take_grant() {
            let grant = parse_grant(&bytes).expect("a grant as the host's Controller made it");
            self.scheduler.granted(grant, now);
            self.granted.push(grant);
        }
        while let Some(packet) = self.scheduler.poll(now) {
            self.viewer
                .send_input(packet.as_bytes())
                .expect("input on a ready lane");
        }
    }

    /// Turns until `done` holds; false when `limit` passed first.
    fn pump(&mut self, limit: Duration, done: impl Fn(&Self) -> bool) -> bool {
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            self.host_turn();
            self.viewer_turn();
            if done(self) {
                return true;
            }
        }
        false
    }
}

fn key(usage: u16) -> PhysicalKey {
    PhysicalKey::new(usage).expect("a key the wire carries")
}

fn down(key: PhysicalKey) -> Action {
    Action::Key {
        key,
        transition: KeyTransition::Down,
    }
}

fn up(key: PhysicalKey) -> Action {
    Action::Key {
        key,
        transition: KeyTransition::Up,
    }
}

/// "The viewer sends input only while an attempt is validated and it holds a grant, never replays
/// unacknowledged items into a new attempt", and "at every attempt end the host revokes the lease, which
/// releases held keys and buttons and starts a new epoch":
///
/// - a key pressed before any GRANT arrived reaches nothing, and the lane that idled meanwhile is not taken
///   for a stalled one when the first input does go out;
/// - with a GRANT taken, the press reaches the host's desktop;
/// - when the attempt ends with that key held, the host lets go of it, and what the viewer had made and not
///   sent is gone;
/// - the next attempt carries input only under a new epoch: the host refuses to send the old epoch's grant
///   again, a packet stamped under it is forwarded and applies nothing, and the desktop sees each press once.
#[test]
fn input_crosses_only_under_a_grant_and_resumes_only_under_the_next_attempts_epoch() {
    let (key_a, key_b, key_c, key_d) = (key(0x04), key(0x05), key(0x06), key(0x07));
    let mut session = Session::new();
    session.offer();
    let presents = session.pump(PATIENCE, |session| {
        session.viewer.state() == STATE_PRESENTING && session.is_lane_ready
    });
    assert!(presents, "{:?}", session.viewer.stats());

    let now = session.now();
    session.scheduler.key(key_a, KeyTransition::Down, now);
    session.pump(INPUT_LANE_FAIL + Duration::from_millis(200), |_| false);
    assert_eq!(session.grant_events, 0, "the host granted nothing yet");
    assert_eq!(session.forwarded(), 0, "nothing left the viewer");
    assert!(session.desktop().is_empty());
    let now = session.now();
    session.scheduler.key(key_a, KeyTransition::Up, now);

    session.is_granting = true;
    let armed = session.pump(PATIENCE, |session| session.input.is_armed());
    assert!(armed, "the host's Controller took the Reset");
    assert!(
        session.grant_events >= 1,
        "the endpoint announced its grant"
    );
    let first = *session.granted.last().expect("a grant from a GRANT");
    let now = session.now();
    session.scheduler.key(key_a, KeyTransition::Down, now);
    let pressed = session.pump(PATIENCE, |session| !session.desktop().is_empty());
    assert!(pressed, "{:?}", session.viewer.stats());
    assert_eq!(session.desktop(), [down(key_a)]);
    assert_eq!(session.viewer.state(), STATE_PRESENTING);

    // The attempt ends with the key held, and with a press made and not yet sent.
    let now = session.now();
    session.scheduler.key(key_c, KeyTransition::Down, now);
    session.viewer.stop(Reason::UserStopped);
    session.scheduler.revoked();
    let now = session.now();
    assert!(session.scheduler.poll(now).is_none(), "discarded");
    assert_eq!(
        session.viewer.take_grant(),
        None,
        "an ended attempt's grant"
    );
    assert_eq!(
        session.viewer.take_unacked_input(),
        Err(DmError::InvalidState),
        "nothing is kept for a replay"
    );
    let stopped = session.pump(PATIENCE, |session| session.stops == 1);
    assert!(stopped, "the host's attempt ended");
    assert_eq!(
        session.desktop(),
        [down(key_a), up(key_a)],
        "the host let go of the held key"
    );

    let granted_before = session.granted.len();
    session.next_attempt();
    let resumed = session.pump(PATIENCE, |session| {
        session.viewer.state() == STATE_PRESENTING
            && session.granted.len() > granted_before
            && session.input.is_armed()
    });
    assert!(resumed, "{:?}", session.viewer.stats());
    for grant in &session.granted[granted_before..] {
        assert!(grant.epoch.get() > first.epoch.get(), "a new epoch only");
    }
    assert_eq!(
        session.host.send_grant(first.encode()),
        Err(GrantError::EpochEnded)
    );
    let stale = encode(first, 1_000, Message::Input(down(key_d))).expect("a packet");
    session
        .viewer
        .send_input(stale.as_bytes())
        .expect("the lane carries any RDXI packet");
    let now = session.now();
    session.scheduler.key(key_b, KeyTransition::Down, now);
    let pressed = session.pump(PATIENCE, |session| session.desktop().len() >= 3);
    assert!(pressed, "{:?}", session.viewer.stats());
    assert_eq!(
        session.desktop(),
        [down(key_a), up(key_a), down(key_b)],
        "no press of the first attempt again, and none under its epoch"
    );
    let lane = session.lane.0.lock().expect("lane");
    assert!(
        lane.iter().any(|packet| packet == stale.as_bytes()),
        "the stale packet did reach the host's Controller"
    );
    drop(lane);
    assert_eq!(session.stops, 1);
}
