//! Direct version 2 on the fake clock (the standalone Direct session design, "Direct version 2: key binding",
//! and its test rows "Binding", "UDP injection without keys" and "Replay of an old attempt"): both engines over
//! the simulator's links, and a pair of engines whose datagrams the test carries itself, so it can keep them.
//! The pair also carries the host's consent rule (docs/direct.md §6.4) for both versions, to the microsecond.
//!
//! The address list reaches both engines the way a session gives it: `HostEngine::set_paths` on the host, and
//! on the viewer `ViewerEngine::paths` with the DM_PATHS bytes.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use super::testkit::{
    control_messages, entry, host, lists, tailnet, viewer_local, wifi, wired, BINDING, ENABLED,
};
use crate::consts::*;
use crate::host::engine::{ControlOutcome, HostEngine};
use crate::host::{EncodedFrame, HostAction, HostInputSink, VideoStep};
use crate::reason::Reason;
use crate::sim::world::{host_address, viewer_address, FakeInterfaces, World};
use crate::v2::{paths, BindingError, DmVersion, PathClass, PathEntry, PathsError, VFLAGS_V2};
use crate::viewer::engine::{State, ViewerEngine};
use crate::wire::{
    Feedback, CHALLENGE, CHALLENGE_ACK, FEEDBACK, FEEDBACK_BODY, HELLO, PING, PONG, VFLAGS_V1,
};

const STATUS_ACCEPTED: u8 = 0;
const STATUS_UNSUPPORTED: u8 = 1;
const STATUS_BIND_FAILED: u8 = 2;

pub(super) fn viewer_source() -> SocketAddr {
    viewer_address(50_000)
}

/// The status of the one DM_ANSWER among the host's queued messages.
fn answer_status(host: &mut HostEngine) -> u8 {
    let answers: Vec<Vec<u8>> = control_messages(host)
        .into_iter()
        .filter(|message| message[5] == KIND_DM_ANSWER)
        .collect();
    assert_eq!(answers.len(), 1, "one answer");
    answers[0][7]
}

/// A version 2 offer from a new endpoint, which is what a retry is.
fn standalone_offer(now: i64) -> Vec<u8> {
    ViewerEngine::standalone(false, false)
        .offer_standalone(now, BINDING, DATAGRAM_DEFAULT)
        .expect("offer")
        .to_vec()
}

fn on_wire(address: IpAddr) -> PathEntry {
    entry(PathClass::Wired, address)
}

/// The simulator's world with version 2 engines. The host holds `host_binding` and has sent `host_list`. The
/// viewer holds `viewer_list`, of which it may send to the wired address only, and offers with `viewer_binding`.
/// Where the lists differ, the viewer's is what someone between the two would have made of the host's.
fn standalone_world(
    host_binding: [u8; 32],
    viewer_binding: [u8; 32],
    host_list: &[PathEntry],
    viewer_list: &[PathEntry],
) -> World {
    let mut world = World::clean(7);
    world.standalone = true;
    let input: Arc<dyn HostInputSink> = world.sink.clone();
    world.host = HostEngine::standalone(ENABLED, Some(input));
    world.host.set_binding(host_binding).expect("binding");
    world.interfaces = FakeInterfaces(host_list.iter().map(|entry| entry.address).collect());
    world
        .host
        .set_paths(world.now, host_list)
        .expect("the host's list");
    assert_eq!(lists(&control_messages(&mut world.host)).len(), 1);
    world.viewer = ViewerEngine::standalone(true, false);
    let bytes = paths::encode(viewer_list, false).expect("the viewer's list");
    let eligible: Vec<Option<IpAddr>> = viewer_list
        .iter()
        .map(|entry| (entry.address == wired()).then(viewer_local))
        .collect();
    world
        .viewer
        .paths(world.now, &bytes, &eligible)
        .expect("list");
    world.offer_standalone(viewer_binding, DATAGRAM_DEFAULT);
    world
}

/// "Binding": the keys are bound to the admitted connection and to the address list, so ends that differ in
/// either complete no handshake. The host accepted each offer and listens on the very address the viewer sends
/// to, so what fails is the keyed handshake itself: the viewer's HELLOs open with no key the host has, and the
/// host sends nothing at all.
#[test]
fn ends_with_another_binding_or_another_list_complete_no_handshake() {
    let both = [on_wire(wired()), entry(PathClass::Tailscale, tailnet())];
    let mut alike = standalone_world(BINDING, BINDING, &both, &both);
    assert!(
        alike.run_while(3 * SECOND, |world| {
            world.state() == State::Presenting && world.host.is_presenting()
        }),
        "state {:?} reason {:?}",
        alike.state(),
        alike.viewer.reason
    );
    alike.run_for(SECOND);
    assert!(alike.delivered.len() >= 30, "{}", alike.delivered.len());
    assert_eq!(alike.viewer.counters.loss_events, 0);

    let mut other_binding = BINDING;
    other_binding[0] ^= 1;
    let other_tailnet = IpAddr::from([100, 64, 0, 11]);
    let unlike: [(&str, [u8; 32], Vec<PathEntry>); 4] = [
        ("another binding", other_binding, both.to_vec()),
        (
            "another address in the list",
            BINDING,
            vec![on_wire(wired()), entry(PathClass::Tailscale, other_tailnet)],
        ),
        (
            "a longer list",
            BINDING,
            vec![both[0], entry(PathClass::Wifi, wifi()), both[1]],
        ),
        ("a shorter list", BINDING, vec![both[0]]),
    ];
    for (what, viewer_binding, viewer_list) in unlike {
        let mut world = standalone_world(BINDING, viewer_binding, &both, &viewer_list);
        world.run_for(HOST_HELLO_WAIT + SECOND);
        assert_eq!(world.state(), State::Failed, "{what}");
        assert_eq!(world.viewer.reason, Reason::NoHello, "{what}");
        assert!(
            world
                .viewer_sent_to
                .iter()
                .all(|(_, to, ..)| *to == wired()),
            "{what}"
        );
        assert!(world.v2h.stats.delivered > 0, "{what}: HELLOs did arrive");
        assert!(world.host_sent.is_empty(), "{what}: {:?}", world.host_sent);
        assert!(world.delivered.is_empty(), "{what}");
        let stats = world.host.stats(world.now);
        assert_eq!((stats.attempts, stats.validated), (1, 0), "{what}");
        assert_eq!(stats.last_reason, Reason::NoHello.code(), "{what}");
        assert_eq!(
            world.action_count(&HostAction::StartCapture {
                codec: crate::VideoCodec::H264
            }),
            0,
            "{what}"
        );
    }
}

/// "Media path without ICE": version 2 has no RTT gate, since a session without a WebRTC peer has nothing to
/// fall back to. A path on which a version 1 attempt ends `rtt_too_high` (§6.1) presents.
#[test]
fn a_version_2_attempt_has_no_rtt_gate() {
    let list = [on_wire(wired())];
    let mut world = standalone_world(BINDING, BINDING, &list, &list);
    world.v2h.impairment.delay_us = 30 * MS;
    world.h2v.impairment.delay_us = 30 * MS;
    let presents = world.run_while(3 * SECOND, |world| world.state() == State::Presenting);
    assert!(presents, "{:?} {:?}", world.state(), world.viewer.reason);
    let min_rtt = world.viewer.min_rtt_us().expect("a measured round trip");
    assert!(min_rtt > RTT_GATE_MIN, "{min_rtt}");
    assert_eq!(world.viewer.rtt_gate_us(), 0, "no gate to report");
}

/// "Fail closed": a version 2 host derives no keys that are bound to nothing. Without its binding it is
/// `unsupported`; with it but with no list sent, or with no address of its list assigned, `bind_failed`; and
/// the binding is set once. A version 1 host has neither.
#[test]
fn a_version_2_host_starts_no_attempt_without_its_binding_or_its_list() {
    let mut now = SECOND;
    let interfaces = FakeInterfaces(vec![wired()]);
    let mut host = HostEngine::standalone(ENABLED, None);
    let refused = |host: &mut HostEngine, now: i64| {
        assert!(matches!(
            host.control(now, &standalone_offer(now), &interfaces),
            ControlOutcome::Done
        ));
        answer_status(host)
    };
    assert_eq!(refused(&mut host, now), STATUS_UNSUPPORTED, "no binding");

    assert_eq!(host.set_binding(BINDING), Ok(()));
    assert_eq!(host.set_binding(BINDING), Err(BindingError::AlreadySet));
    assert_eq!(refused(&mut host, now), STATUS_BIND_FAILED, "no list");

    host.set_paths(now, &[entry(PathClass::Wifi, wifi())])
        .expect("a list");
    assert_eq!(lists(&control_messages(&mut host)).len(), 1);
    assert_eq!(
        refused(&mut host, now),
        STATUS_BIND_FAILED,
        "no assigned address"
    );
    assert_eq!(host.stats(now).attempts, 0);

    now += PATHS_SEND_SPACING;
    host.set_paths(now, &[on_wire(wired()), entry(PathClass::Wifi, wifi())])
        .expect("a list");
    assert_eq!(lists(&control_messages(&mut host)).len(), 1);
    let ControlOutcome::Bind(pending) = host.control(now, &standalone_offer(now), &interfaces)
    else {
        panic!("a host with its binding and its list takes the offer");
    };
    assert_eq!(pending.targets, vec![wired()], "the assigned address only");
    assert!(host
        .complete_offer(now, *pending, Some(PUBLIC_PORT))
        .is_some());
    assert_eq!(answer_status(&mut host), STATUS_ACCEPTED);

    let mut version_1 = HostEngine::new(ENABLED, None);
    assert_eq!(
        version_1.set_binding(BINDING),
        Err(BindingError::Unsupported)
    );
    assert_eq!(
        version_1.set_paths(now, &[on_wire(wired())]),
        Err(PathsError::Unsupported)
    );
    assert!(control_messages(&mut version_1).is_empty());
}

/// "Fail closed", the viewer's side: an accepted answer that finds no address list has nothing to bind the keys
/// to. The attempt fails before a socket is asked for or a packet is sealed.
#[test]
fn a_version_2_viewer_derives_no_keys_without_the_address_list() {
    let now = SECOND;
    let interfaces = FakeInterfaces(vec![wired()]);
    let mut host = host(None);
    host.set_paths(now, &[on_wire(wired())]).expect("a list");
    let mut viewer = ViewerEngine::standalone(false, false);
    let offer = viewer
        .offer_standalone(now, BINDING, DATAGRAM_DEFAULT)
        .expect("offer");
    let ControlOutcome::Bind(pending) = host.control(now, &offer, &interfaces) else {
        panic!("the host takes the offer");
    };
    host.complete_offer(now, *pending, Some(PUBLIC_PORT))
        .expect("an attempt");
    let answer = control_messages(&mut host)
        .into_iter()
        .find(|message| message[5] == KIND_DM_ANSWER)
        .expect("an answer");
    assert_eq!(answer[7], STATUS_ACCEPTED);

    viewer.control(now, &answer).expect("a DM message");
    assert_eq!(viewer.state, State::Failed);
    assert_eq!(viewer.reason, Reason::InvalidAnswer);
    assert!(viewer.out.socket.is_none());
    assert!(viewer.out.open.is_empty());
    assert!(viewer.out.datagrams.is_empty() && viewer.out.probes.is_empty());
}

/// §3.4: the answer names one codec the viewer offered. An answer that names another, or none, fails the attempt
/// with `invalid_answer` before a socket is asked for; the host's own answer to the same offer is taken.
#[test]
fn a_viewer_fails_an_answer_that_names_a_codec_it_did_not_offer() {
    let now = SECOND;
    for (codec, is_taken) in [(1u8, true), (0, false), (2, false), (3, false), (4, false)] {
        let mut host = new_host(DmVersion::V2);
        let list = paths::encode(&[on_wire(wired())], false).expect("a list");
        let mut viewer = ViewerEngine::standalone(false, false);
        viewer
            .paths(now, &list, &[Some(viewer_local())])
            .expect("list");
        let offer = viewer
            .offer_standalone(now, BINDING, DATAGRAM_DEFAULT)
            .expect("offer");
        let interfaces = FakeInterfaces(vec![wired()]);
        let ControlOutcome::Bind(pending) = host.control(now, &offer, &interfaces) else {
            panic!("the host takes the offer");
        };
        host.complete_offer(now, *pending, Some(PUBLIC_PORT))
            .expect("an attempt");
        let mut answer = control_messages(&mut host)
            .into_iter()
            .find(|message| message[5] == KIND_DM_ANSWER)
            .expect("an answer");
        assert_eq!(answer[53], 1, "an offer of H.264 alone is answered with it");
        answer[53] = codec;
        viewer.control(now, &answer).expect("a DM message");
        if is_taken {
            assert_eq!(viewer.state, State::Validating);
        } else {
            assert_eq!(
                (viewer.state, viewer.reason),
                (State::Failed, Reason::InvalidAnswer),
                "codec {codec}"
            );
            assert!(viewer.out.open.is_empty() && viewer.out.probes.is_empty());
        }
    }
}

/// A host engine and a viewer engine of one version after DM_OFFER and DM_ANSWER, whose datagrams the test
/// carries from one to the other and keeps.
pub(super) struct Pair {
    pub version: DmVersion,
    pub now: i64,
    pub host: HostEngine,
    pub viewer: ViewerEngine,
    pub interfaces: FakeInterfaces,
    pub serial: u64,
    pub offer: Vec<u8>,
    pub answer: Vec<u8>,
    /// Viewer datagrams a test took and gives back to be carried.
    pub waiting: Vec<Vec<u8>>,
    /// Every datagram either end sent, in order: (from the viewer, bytes).
    pub sent: Vec<(bool, Vec<u8>)>,
}

/// The one address a pair's host has: the simulator's for version 1, a wired one for version 2, whose list
/// names no other kind.
pub(super) fn pair_address(version: DmVersion) -> IpAddr {
    match version {
        DmVersion::V1 => host_address().ip(),
        DmVersion::V2 => wired(),
    }
}

pub(super) fn new_host(version: DmVersion) -> HostEngine {
    match version {
        DmVersion::V1 => {
            let mut host = HostEngine::new(ENABLED, None);
            host.allow_target(pair_address(version));
            host
        }
        DmVersion::V2 => {
            let mut host = host(None);
            host.set_paths(SECOND, &[on_wire(wired())]).expect("a list");
            host
        }
    }
}

impl Pair {
    /// A new viewer endpoint offers to `host`, which answers; the viewer's first HELLO waits to be carried.
    pub fn start(version: DmVersion, host: HostEngine, now: i64) -> Self {
        Self::start_with(version, host, now, |_| {})
    }

    /// `start`, with `prepare` run on the new endpoint before it offers.
    pub fn start_with(
        version: DmVersion,
        mut host: HostEngine,
        now: i64,
        prepare: impl FnOnce(&mut ViewerEngine),
    ) -> Self {
        let address = pair_address(version);
        let mut viewer = match version {
            DmVersion::V1 => ViewerEngine::new(false, false),
            DmVersion::V2 => ViewerEngine::standalone(false, false),
        };
        prepare(&mut viewer);
        let offer = match version {
            DmVersion::V1 => viewer.offer(now, address, 0),
            DmVersion::V2 => {
                // The list the host sent, which it does not send again to a later attempt of the session.
                let list = paths::encode(&[on_wire(wired())], false).expect("a list");
                for sent in lists(&control_messages(&mut host)) {
                    assert_eq!(sent, list);
                }
                viewer
                    .paths(now, &list, &[Some(viewer_local())])
                    .expect("list");
                viewer.offer_standalone(now, BINDING, DATAGRAM_DEFAULT)
            }
        }
        .expect("offer")
        .to_vec();
        let interfaces = FakeInterfaces(vec![address]);
        let ControlOutcome::Bind(pending) = host.control(now, &offer, &interfaces) else {
            panic!("the host takes the offer");
        };
        assert_eq!(pending.targets, vec![address]);
        let serial = host
            .complete_offer(now, *pending, Some(PUBLIC_PORT))
            .expect("an attempt");
        let answer = control_messages(&mut host)
            .into_iter()
            .find(|message| message[5] == KIND_DM_ANSWER)
            .expect("answer");
        viewer.control(now, &answer).expect("a DM message");
        match version {
            DmVersion::V1 => {
                assert!(viewer.out.socket.take().is_some(), "{:?}", viewer.reason);
                viewer.socket_opened(now, true);
            }
            DmVersion::V2 => {
                let opened = std::mem::take(&mut viewer.out.open);
                assert_eq!(opened.len(), 1, "{:?}", viewer.reason);
                viewer.probe_opened(now, opened[0].slot, true);
            }
        }
        Self {
            version,
            now,
            host,
            viewer,
            interfaces,
            serial,
            offer,
            answer,
            waiting: Vec::new(),
            sent: Vec::new(),
        }
    }

    /// Hands `datagram` to the host as if it came from the viewer's address; what the host sent in answer.
    pub fn give_host(&mut self, datagram: &[u8]) -> Vec<Vec<u8>> {
        self.give_host_arrived(datagram, self.now)
    }

    /// `give_host` for a datagram that reached the host's socket at `arrival` and is read only now.
    pub fn give_host_arrived(&mut self, datagram: &[u8], arrival: i64) -> Vec<Vec<u8>> {
        let mut bytes = datagram.to_vec();
        let (now, serial) = (self.now, self.serial);
        match self.version {
            DmVersion::V1 => {
                self.host
                    .on_datagram(now, arrival, serial, viewer_source(), &mut bytes)
            }
            DmVersion::V2 => self.host.on_datagram_on(
                now,
                arrival,
                serial,
                wired(),
                viewer_source(),
                &mut bytes,
                &self.interfaces,
            ),
        }
        std::mem::take(&mut self.host.out.datagrams)
            .into_iter()
            .map(|outgoing| outgoing.bytes)
            .collect()
    }

    /// Everything the viewer has to send. A version 2 viewer's one probe socket becomes its own on the way.
    pub fn viewer_out(&mut self) -> Vec<Vec<u8>> {
        let mut datagrams = std::mem::take(&mut self.waiting);
        let probes = std::mem::take(&mut self.viewer.out.probes);
        datagrams.extend(probes.into_iter().map(|(_, bytes)| bytes));
        self.viewer.out.adopt = None;
        datagrams.append(&mut self.viewer.out.datagrams);
        datagrams
    }

    /// Hands `datagram` to the viewer, on the socket it has; what the viewer sent in answer.
    pub fn give_viewer(&mut self, datagram: &[u8]) -> Vec<Vec<u8>> {
        let mut bytes = datagram.to_vec();
        if self.viewer.state == State::Validating && self.version == DmVersion::V2 {
            self.viewer
                .on_probe_datagram(self.now, self.now, 0, &mut bytes);
        } else {
            self.viewer.on_datagram(self.now, self.now, &mut bytes);
        }
        self.viewer_out()
    }

    /// Carries every waiting datagram to the other end, and the answers, until neither end has one.
    pub fn exchange(&mut self) {
        let mut from_viewer = self.viewer_out();
        let mut from_host = Vec::new();
        for _ in 0..64 {
            if from_viewer.is_empty() && from_host.is_empty() {
                return;
            }
            for datagram in std::mem::take(&mut from_viewer) {
                from_host.extend(self.give_host(&datagram));
                self.sent.push((true, datagram));
            }
            for datagram in std::mem::take(&mut from_host) {
                from_viewer.extend(self.give_viewer(&datagram));
                self.sent.push((false, datagram));
            }
        }
        panic!("the ends never stop answering each other");
    }

    /// Lets `duration` pass a millisecond at a time, with both ends' timers and the exchange.
    pub fn run(&mut self, duration: i64) {
        for _ in 0..duration / MS {
            self.now += MS;
            self.viewer.on_timer(self.now);
            self.host.on_timer(self.now);
            self.exchange();
        }
    }

    /// The handshake, to a validated source on the host and an active viewer.
    pub fn validate(&mut self) {
        self.exchange();
        assert_eq!(self.viewer.state, State::Active, "{:?}", self.viewer.reason);
        assert_eq!(self.validated(), Some(viewer_source()));
    }

    pub fn validated(&self) -> Option<SocketAddr> {
        self.host.attempt().expect("a live attempt").validated
    }

    /// The viewer's next PING, not yet carried.
    pub fn next_ping(&mut self) -> Vec<u8> {
        for _ in 0..200 {
            self.now += MS;
            self.viewer.on_timer(self.now);
            let mut waiting = self.viewer_out();
            if let Some(at) = waiting.iter().position(|datagram| datagram[1] == PING) {
                return waiting.swap_remove(at);
            }
        }
        panic!("the viewer sent no PING");
    }

    /// What a datagram may change: both ends' state, and nothing waiting to be sent or done.
    pub fn digest(&self) -> (String, String, usize, usize, usize) {
        (
            self.host.attempt().expect("a live attempt").digest(),
            self.viewer.digest(),
            self.host.out.datagrams.len(),
            self.host.action_len(),
            self.viewer.out.datagrams.len() + self.viewer.out.probes.len(),
        )
    }
}

/// A packet marked for the other Direct version fails the header checks of an attempt (§5.4 step 2), in both
/// directions and for both versions: it changes no state and draws no reply. The same packet with its own
/// vflags is taken, so nothing else about it was wrong.
#[test]
fn a_packet_with_the_other_versions_vflags_changes_nothing() {
    for (version, own, other) in [
        (DmVersion::V1, VFLAGS_V1, VFLAGS_V2),
        (DmVersion::V2, VFLAGS_V2, VFLAGS_V1),
    ] {
        let mut pair = Pair::start(version, new_host(version), 2 * SECOND);
        pair.validate();
        pair.run(20 * MS);
        assert!(pair.sent.len() >= 5, "{version:?}: {}", pair.sent.len());
        for (from_viewer, datagram) in &pair.sent {
            assert_eq!(
                datagram[0], own,
                "{version:?}, from the viewer: {from_viewer}"
            );
        }
        while pair.host.pop().is_some() {}

        let ping = pair.next_ping();
        let mut marked = ping.clone();
        marked[0] = other;
        let before = pair.digest();
        assert!(pair.give_host(&marked).is_empty(), "{version:?}");
        assert_eq!(pair.digest(), before, "{version:?}: the host");
        let pongs = pair.give_host(&ping);
        assert_eq!(pongs.len(), 1, "{version:?}: the PING itself is answered");
        assert_eq!(pongs[0][1], PONG);

        let mut marked = pongs[0].clone();
        marked[0] = other;
        let before = pair.digest();
        assert!(pair.give_viewer(&marked).is_empty(), "{version:?}");
        assert_eq!(pair.digest(), before, "{version:?}: the viewer");
        pair.give_viewer(&pongs[0]);
        assert_ne!(
            pair.digest(),
            before,
            "{version:?}: the PONG itself is taken"
        );
    }
}

/// "UDP injection without keys" and "Replay of an old attempt": datagrams recorded from one version 2 attempt,
/// handed to the next attempt of the same session before and after its own handshake, as they were and with the
/// new attempt's connection id written in. None changes state or draws a reply, and the new attempt goes on.
#[test]
fn datagrams_of_an_earlier_attempt_change_nothing_in_the_next() {
    let mut first = Pair::start(DmVersion::V2, new_host(DmVersion::V2), 2 * SECOND);
    first.validate();
    first.run(30 * MS);
    let recorded = std::mem::take(&mut first.sent);
    for (from_viewer, kind) in [
        (true, HELLO),
        (false, CHALLENGE),
        (true, CHALLENGE_ACK),
        (true, PING),
        (false, PONG),
    ] {
        assert!(
            recorded
                .iter()
                .any(|(sender, datagram)| *sender == from_viewer && datagram[1] == kind),
            "the recording holds type {kind:#04x}"
        );
    }

    let later = first.now + OFFER_SPACING;
    let mut second = Pair::start(DmVersion::V2, first.host, later);
    assert_ne!(second.offer, first.offer);
    let hello = second.viewer_out();
    assert_eq!(hello.len(), 1, "the next attempt's first HELLO");
    while second.host.pop().is_some() {}
    // The ids the next attempt's packets carry: the host's from its answer, the viewer's from its offer.
    let host_conn_id: [u8; 4] = second.answer[12..16].try_into().expect("four bytes");
    let viewer_conn_id: [u8; 4] = second.offer[12..16].try_into().expect("four bytes");
    let replay = |pair: &mut Pair, when: &str| {
        let before = pair.digest();
        for (from_viewer, datagram) in &recorded {
            let mut readdressed = datagram.clone();
            let conn_id = if *from_viewer {
                host_conn_id
            } else {
                viewer_conn_id
            };
            readdressed[2..6].copy_from_slice(&conn_id);
            for bytes in [datagram, &readdressed] {
                let answers = if *from_viewer {
                    pair.give_host(bytes)
                } else {
                    pair.give_viewer(bytes)
                };
                assert!(answers.is_empty(), "{when}: type {:#04x}", bytes[1]);
            }
        }
        assert_eq!(pair.digest(), before, "{when}");
    };
    replay(&mut second, "before the handshake");
    assert_eq!(second.validated(), None);

    second.waiting = hello;
    second.validate();
    second.run(30 * MS);
    while second.host.pop().is_some() {}
    replay(&mut second, "after the handshake");

    let ping = second.next_ping();
    assert_eq!(second.give_host(&ping).len(), 1, "the attempt goes on");
}

/// "UDP injection without keys" (§5.4, §14) for a presenting version 2 attempt, as for version 1: random datagrams
/// and forgeries that only the AEAD open refuses, at its own listener and from its validated source, change
/// nothing at either end (`sim::tests::forgeries_change_nothing`).
#[test]
fn packets_that_fail_authentication_change_nothing_in_a_version_2_attempt() {
    let mut world = super::testkit::world(&[on_wire(wired())]);
    world.offer_standalone(BINDING, DATAGRAM_LAN);
    let presented = world.run_while(3 * SECOND, |world| {
        world.state() == State::Presenting && world.host.is_presenting()
    });
    assert!(presented, "{:?} {:?}", world.state(), world.viewer.reason);
    world.run_for(100 * MS);
    let serial = world.host.live_serial().unwrap();
    let source = world.host.attempt().unwrap().validated.expect("validated");
    crate::sim::tests::forgeries_change_nothing(
        &mut world,
        VFLAGS_V2,
        "no_state_change_inputs_v2",
        |world, bytes| {
            let now = world.now;
            world
                .host
                .on_datagram_on(now, now, serial, wired(), source, bytes, &world.interfaces);
        },
    );
}

/// The release review's L5 on a version 2 host's other listeners: a copy of the viewer's packet that reaches
/// another of the host's addresses first, from the validated source itself, is recorded for other listeners and
/// sources only, so the genuine packet on the attempt's own listener is still answered there.
#[test]
fn copies_on_another_listener_never_shadow_the_attempts_own() {
    let mut world = super::testkit::world(&super::testkit::three());
    world.offer_standalone(BINDING, DATAGRAM_LAN);
    let presented = world.run_while(3 * SECOND, |world| {
        world.state() == State::Presenting && world.host.is_presenting()
    });
    assert!(presented, "{:?} {:?}", world.state(), world.viewer.reason);
    world.run_for(100 * MS);
    let serial = world.host.live_serial().unwrap();
    let source = world.host.attempt().unwrap().validated.expect("validated");
    let full = world.viewer.datagram_size() as usize - OVERHEAD;
    for seq in 0..3 {
        world.host.out.datagrams.clear();
        let ping = crate::wire::Ping { t1: world.now, seq };
        let genuine = world
            .viewer
            .seal_as_viewer(PING, &ping.encode(), full)
            .expect("sealed");
        for local in [wifi(), wired()] {
            let now = world.now;
            world.host.on_datagram_on(
                now,
                now,
                serial,
                local,
                source,
                &mut genuine.clone(),
                &world.interfaces,
            );
        }
        let pongs = world
            .host
            .out
            .datagrams
            .iter()
            .filter(|out| out.destination == source && out.bytes[1] == PONG)
            .map(|out| out.local)
            .collect::<Vec<_>>();
        assert_eq!(pongs, [Some(wired())], "PING {seq}");
        world.now += 10 * MS;
    }
}

/// Gives the host one key frame of about fifty shards to send.
fn queue_key_frame(pair: &mut Pair) {
    while pair.host.pop().is_some() {}
    let mut data = vec![0x5a; 60_000];
    data[..4].copy_from_slice(&[0, 0, 0, 1]);
    let frame = EncodedFrame {
        codec: crate::VideoCodec::H264,
        data,
        key: true,
        recovery: false,
        capture_us: pair.now,
        encoded_us: pair.now,
        width: 1280,
        height: 800,
    };
    assert!(pair.host.submit_now(pair.now, &frame, 0), "the key frame");
}

/// A validated pair whose host has one key frame waiting to be sent.
fn sending(version: DmVersion) -> Pair {
    let mut pair = Pair::start(version, new_host(version), 2 * SECOND);
    pair.validate();
    queue_key_frame(&mut pair);
    pair
}

/// One authentic packet of the viewer that the host answers with nothing.
fn authentic(pair: &mut Pair) -> Vec<u8> {
    pair.viewer
        .seal_as_viewer(FEEDBACK, &Feedback::default().encode(), FEEDBACK_BODY)
        .expect("a sealed FEEDBACK")
}

/// A copy of an authentic packet that no longer authenticates.
fn altered(pair: &mut Pair) -> Vec<u8> {
    let mut packet = authentic(pair);
    *packet.last_mut().expect("a tag") ^= 1;
    packet
}

/// Whether the host's send thread is given a video datagram now.
fn sends_video(pair: &mut Pair) -> bool {
    matches!(
        pair.host.next_video(pair.now, pair.serial),
        VideoStep::Packet(_)
    )
}

/// Video goes out until one microsecond before `bound` and not from `bound` on, with no timer run.
fn assert_video_stops_at(pair: &mut Pair, bound: i64, what: &str) {
    pair.now = bound - 1;
    assert!(sends_video(pair), "{what}: within the bound");
    pair.now = bound;
    assert!(!sends_video(pair), "{what}: before a timer ran");
}

/// §6.4, the anti-amplification bound: from HOST_CONSENT_PAUSE after the newest authenticated packet from the
/// validated address ARRIVED, the host gives its send thread no video datagram, whether or not a timer has run
/// by then, and sends nothing at all until the attempt fails. A packet read late counts from its arrival, not
/// from its reading. What does not authenticate (an altered copy, a replay) is no consent, and neither is an
/// authentic packet whose arrival is older than one already counted.
#[test]
fn no_video_leaves_from_the_consent_bound_on_whether_or_not_a_timer_ran() {
    for version in [DmVersion::V1, DmVersion::V2] {
        for read_late_by in [0, 100 * MS] {
            let what = format!("{version:?}, read {read_late_by} us late");
            let mut pair = sending(version);
            let heard = pair.now;
            let packet = authentic(&mut pair);
            pair.now = heard + read_late_by;
            assert!(pair.give_host_arrived(&packet, heard).is_empty());

            pair.now = heard + 200 * MS;
            let forged = altered(&mut pair);
            for no_consent in [&forged, &packet] {
                assert!(pair.give_host(no_consent).is_empty(), "{what}");
            }
            let old = authentic(&mut pair);
            assert!(pair.give_host_arrived(&old, heard - 2 * SECOND).is_empty());

            assert_video_stops_at(&mut pair, heard + HOST_CONSENT_PAUSE, &what);
            pair.host.on_timer(pair.now);
            assert!(pair.host.attempt().expect("a live attempt").paused);
            while pair.now < heard + HOST_CONSENT_FAIL - MS {
                pair.now += MS;
                pair.host.on_timer(pair.now);
                assert!(!sends_video(&mut pair), "{what}");
            }
            assert!(pair.host.out.datagrams.is_empty(), "{what}: nothing more");
            assert_eq!(pair.host.stats(pair.now).consent_pauses, 1, "{what}");
        }
    }
}

/// What a packet read late does to an attempt, by when it arrived.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Late {
    GoesOn,
    Paused,
    Ended,
}

/// A host that read nothing for a while (its own stall) judges consent by when a packet arrived, whenever it
/// reads it. One that arrived within HOST_CONSENT_PAUSE of the last keeps the attempt sending. One that arrived
/// at or after that bound does not undo the pause that was due: the waiting frames are discarded and the
/// viewer, which is heard again, gets a key frame. One that arrived HOST_CONSENT_FAIL or more after the last
/// came after the attempt's end was due, and the attempt ends with `liveness_timeout`, as it would have had a
/// timer run in time.
#[test]
fn a_packet_that_arrived_after_a_consent_bound_does_not_undo_what_was_due() {
    for version in [DmVersion::V1, DmVersion::V2] {
        for (arrived_after, expected) in [
            (HOST_CONSENT_PAUSE - 1, Late::GoesOn),
            (HOST_CONSENT_PAUSE, Late::Paused),
            (HOST_CONSENT_PAUSE + 10 * MS, Late::Paused),
            (HOST_CONSENT_FAIL - 1, Late::Paused),
            (HOST_CONSENT_FAIL, Late::Ended),
        ] {
            let what = format!("{version:?}, arrived after {arrived_after} us");
            let mut pair = sending(version);
            let heard = pair.now;
            let first = authentic(&mut pair);
            assert!(pair.give_host(&first).is_empty());

            let late = authentic(&mut pair);
            pair.now = heard + arrived_after + 50 * MS;
            pair.give_host_arrived(&late, heard + arrived_after);
            pair.host.on_timer(pair.now);

            let stats = pair.host.stats(pair.now);
            if expected == Late::Ended {
                assert!(pair.host.attempt().is_none(), "{what}");
                assert_eq!(stats.last_reason, Reason::LivenessTimeout.code());
                continue;
            }
            let pauses = u64::from(expected == Late::Paused);
            assert_eq!(stats.consent_pauses, pauses, "{what}");
            assert_eq!(stats.unpause_keys, pauses, "{what}");
            assert!(!pair.host.attempt().expect("a live attempt").paused);
            assert_eq!(sends_video(&mut pair), pauses == 0, "{what}");
        }
    }
}

/// §6.4: a source counts from its own packets. The first validation counts from when its CHALLENGE_ACK
/// arrived, not from when the host read it.
#[test]
fn a_validated_source_is_heard_from_the_arrival_of_its_challenge_ack() {
    for version in [DmVersion::V1, DmVersion::V2] {
        let what = format!("{version:?}");
        let mut pair = Pair::start(version, new_host(version), 2 * SECOND);
        let hello = pair.viewer_out();
        let challenge = pair.give_host(&hello[0]);
        let ack = pair.give_viewer(&challenge[0]);
        let arrived = pair.now;
        pair.now += 100 * MS;
        pair.give_host_arrived(&ack[0], arrived);
        assert_eq!(pair.validated(), Some(viewer_source()), "{what}");
        queue_key_frame(&mut pair);
        assert_video_stops_at(&mut pair, arrived + HOST_CONSENT_PAUSE, &what);
    }
}

/// §6.3, §6.4: a source that takes over (a viewer that rebound) counts from the arrival of its own
/// CHALLENGE_ACK. What the source before it was heard for is not credited to it.
#[test]
fn a_rebound_source_is_not_credited_with_the_old_sources_consent() {
    let mut pair = sending(DmVersion::V1);
    let start = pair.now;
    let elsewhere = viewer_address(50_001);
    let serial = pair.serial;
    let mut probe = authentic(&mut pair);
    pair.host
        .on_datagram(start, start, serial, elsewhere, &mut probe);
    let challenge = std::mem::take(&mut pair.host.out.datagrams);
    assert_eq!(challenge.len(), 1, "the new source is challenged");
    let mut ack = pair.give_viewer(&challenge[0].bytes).remove(0);

    // The old source is heard 240 ms on; the new one's CHALLENGE_ACK arrived at 100 ms and is read at 245 ms.
    pair.now = start + 240 * MS;
    let fresh = authentic(&mut pair);
    assert!(pair.give_host(&fresh).is_empty());
    pair.now = start + 245 * MS;
    let (now, arrived) = (pair.now, start + 100 * MS);
    pair.host
        .on_datagram(now, arrived, serial, elsewhere, &mut ack);
    assert_eq!(pair.validated(), Some(elsewhere));
    assert_video_stops_at(&mut pair, arrived + HOST_CONSENT_PAUSE, "the new source");
}

/// A runtime runs the consent timer for the instant up to which it has read its sockets (`heard`), which is
/// before the instant it runs it at. What it had not read by `heard` is not silence yet: the timer acts only
/// once `heard` itself is HOST_CONSENT_PAUSE after the newest arrival.
#[test]
fn the_consent_timer_judges_at_the_instant_the_runtime_has_read_up_to() {
    let mut pair = sending(DmVersion::V1);
    let heard = pair.now;
    let first = authentic(&mut pair);
    assert!(pair.give_host(&first).is_empty());
    pair.now = heard + HOST_CONSENT_PAUSE + 10 * MS;
    pair.host
        .on_timer_heard(pair.now, heard + HOST_CONSENT_PAUSE - 1);
    assert!(!pair.host.attempt().expect("a live attempt").paused);
    pair.host
        .on_timer_heard(pair.now, heard + HOST_CONSENT_PAUSE);
    assert!(pair.host.attempt().expect("a live attempt").paused);
}

/// A reader hands over at most 256 datagrams of a socket before the timers run. When those are all
/// unauthenticated and the viewer's packet waits behind them, the host pauses although the packet arrived in
/// time: it fails closed. The packet then unpauses the attempt, with its key frame, and is no second pause.
#[test]
fn unauthenticated_datagrams_ahead_of_a_real_packet_still_let_the_pause_happen() {
    let mut pair = sending(DmVersion::V1);
    let heard = pair.now;
    let first = authentic(&mut pair);
    assert!(pair.give_host(&first).is_empty());
    let waiting = authentic(&mut pair);

    pair.now = heard + HOST_CONSENT_PAUSE;
    for _ in 0..256 {
        let forged = altered(&mut pair);
        assert!(pair.give_host(&forged).is_empty());
    }
    pair.host.on_timer(pair.now);
    assert!(pair.host.attempt().expect("a live attempt").paused);

    pair.now += MS;
    pair.give_host_arrived(&waiting, heard + 200 * MS);
    let stats = pair.host.stats(pair.now);
    assert_eq!((stats.consent_pauses, stats.unpause_keys), (1, 1));
    assert!(!pair.host.attempt().expect("a live attempt").paused);
}

/// The bits a second of the newest SetBitrate the host queued.
fn last_set_bitrate(world: &World) -> u32 {
    world
        .actions
        .iter()
        .rev()
        .find_map(|(_, action)| match action {
            HostAction::SetBitrate { bps, .. } => Some(*bps),
            _ => None,
        })
        .expect("a SetBitrate")
}

/// §7.2 and §7.7 at an attempt's boundary: the bitrate target counts what goes on the wire (media + FEC parity +
/// datagram headers). Loss of 5 % of the shards raises p_level past 3 % and the non-key FEC ratio from 0.10 to
/// 0.50; the wire target holds, and the encoder is given less media bitrate so the wire still respects the target.
#[test]
fn loss_that_raises_the_parity_gives_the_encoder_less() {
    use crate::codec::{CodecPreference, CodecSet, VideoCodec};
    use crate::host::engine::EngineConfig;
    let list = [on_wire(wired())];
    let mut world = World::clean(13);
    world.standalone = true;
    let input: Arc<dyn HostInputSink> = world.sink.clone();
    let config = EngineConfig {
        encoders: CodecSet::of(&[VideoCodec::H264, VideoCodec::Hevc]),
        ..ENABLED
    };
    world.host = HostEngine::standalone(config, Some(input));
    world.host.set_binding(BINDING).expect("binding");
    world.interfaces = FakeInterfaces(vec![wired()]);
    world.host.set_paths(world.now, &list).expect("the list");
    assert_eq!(lists(&control_messages(&mut world.host)).len(), 1);
    world.viewer = ViewerEngine::standalone(true, false);
    let bytes = paths::encode(&list, false).expect("the viewer's list");
    world
        .viewer
        .paths(world.now, &bytes, &[Some(viewer_local())])
        .expect("list");
    world
        .viewer
        .set_codecs(
            CodecSet::of(&[VideoCodec::H264, VideoCodec::Hevc]),
            CodecPreference::Prefer(VideoCodec::Hevc),
        )
        .expect("codecs");
    world.encoder.follows_bitrate = true;
    world.offer_standalone(BINDING, DATAGRAM_DEFAULT);
    assert!(
        world.run_while(3 * SECOND, |world| {
            world.state() == State::Presenting && world.host.is_presenting()
        }),
        "state {:?} reason {:?}",
        world.state(),
        world.viewer.reason
    );
    assert_eq!(world.viewer.codec(), Some(VideoCodec::Hevc));
    world.run_for(20 * SECOND);
    let target = world.host.stats(world.now).bitrate_bps;
    let clean = last_set_bitrate(&world);

    world.h2v.impairment.loss = 0.05;
    world.run_for(2 * SECOND);
    assert_eq!(
        world.state(),
        State::Presenting,
        "{:?}",
        world.viewer.reason
    );
    assert_eq!(
        world.host.stats(world.now).bitrate_bps,
        target,
        "the target holds"
    );
    let lossy = last_set_bitrate(&world);
    assert!(
        f64::from(lossy) < 0.85 * f64::from(clean),
        "the encoder was given {clean}, then {lossy} under loss"
    );
}

/// Helper: presents a Direct v2 `World` with optional negotiated v2 features enabled before offer.
fn v2_world_with(
    impairment: crate::sim::Impairment,
    seed: u64,
    configure: impl FnOnce(&mut HostEngine, &mut ViewerEngine),
) -> World {
    let mut world = World::new(seed, impairment.clone(), impairment);
    world.standalone = true;
    let input: Arc<dyn HostInputSink> = world.sink.clone();
    world.host = HostEngine::standalone(ENABLED, Some(input));
    world.host.set_binding(BINDING).expect("binding");
    let list = [PathEntry {
        class: PathClass::Wired,
        address: wired(),
    }];
    world.interfaces = FakeInterfaces(vec![wired()]);
    world.host.set_paths(world.now, &list).expect("the list");
    let _ = control_messages(&mut world.host);
    world.viewer = ViewerEngine::standalone(true, false);
    let bytes = paths::encode(&list, false).expect("the viewer's list");
    world
        .viewer
        .paths(world.now, &bytes, &[Some(viewer_local())])
        .expect("list");
    configure(&mut world.host, &mut world.viewer);
    world.offer_standalone(BINDING, DATAGRAM_DEFAULT);
    assert!(
        world.run_while(4 * SECOND, |world| {
            world.state() == State::Presenting && world.host.is_presenting()
        }),
        "state {:?} reason {:?}",
        world.state(),
        world.viewer.reason
    );
    world
}

/// Negotiated compact PING/PONG sends ~64 B keepalives with strict `PONG_len <= PING_len`
/// anti-amplification and still sends periodic full-MTU PMTUD probes every `PMTUD_PROBE_INTERVAL` (5 s).
#[test]
fn negotiated_compact_ping_enforces_anti_amplification_and_periodic_pmtud() {
    let mut world = v2_world_with(
        crate::sim::Impairment::clean(),
        0xC049_AC71,
        |host, viewer| {
            host.enable_compact_ping();
            host.enable_unpadded_shards();
            host.enable_adaptive_fec();
            viewer.enable_compact_ping();
            viewer.enable_unpadded_shards();
            viewer.enable_adaptive_fec();
        },
    );
    let full_len = world.viewer.datagram_size() as usize;
    let serial = world.host.live_serial().expect("live");
    let source = world.host.attempt().unwrap().validated.expect("validated");
    // Step the viewer/host manually for 6.5 s, sending a small unpadded P-frame every 1 s so
    // FRAME_SILENCE_FAIL stays alive without refreshing `last_fullsize_at` (testing the 5 s PMTUD probe).
    let mut compact_pings = 0usize;
    let mut pmtud_pings = 0usize;
    let start = world.now;
    let mut next_frame = start + SECOND;
    world.viewer.out.datagrams.clear();
    world.host.out.datagrams.clear();
    while world.now < start + 6_500 * MS {
        world.now += 50 * MS;
        let now = world.now;
        if now >= next_frame {
            next_frame += SECOND;
            let frame = EncodedFrame {
                codec: crate::VideoCodec::H264,
                data: vec![0, 0, 0, 1, 0x41, 0x9a, 0x00, 0x01],
                key: false,
                recovery: false,
                capture_us: now,
                encoded_us: now,
                width: 1280,
                height: 720,
            };
            let _ = world.host.submit_now(now, &frame, 0);
            let mut saw_unpadded = false;
            while let VideoStep::Packet(mut out) = world.host.next_video(now, serial) {
                if out.bytes[1] == crate::wire::VIDEO && out.bytes.len() < full_len {
                    // Deliver only the unpadded data shard (k = 1 completes immediately; skip
                    // full-size parity so `last_fullsize_at` is only refreshed by the 5 s PMTUD probe).
                    saw_unpadded = true;
                    world.viewer.on_datagram(now, now, &mut out.bytes);
                }
            }
            assert!(saw_unpadded, "expected unpadded single-shard data packet");
            world.viewer.out.frames.clear();
        }
        world.viewer.on_timer(now);
        for mut pkt in std::mem::take(&mut world.viewer.out.datagrams) {
            let ptype = pkt[1];
            let ping_len = pkt.len();
            world.host.on_datagram_on(
                now,
                now,
                serial,
                wired(),
                source,
                &mut pkt,
                &world.interfaces,
            );
            let replies = std::mem::take(&mut world.host.out.datagrams);
            if ptype == PING {
                if ping_len == COMPACT_PING_LEN {
                    compact_pings += 1;
                } else if ping_len == full_len {
                    pmtud_pings += 1;
                } else {
                    panic!("unexpected PING length {ping_len}");
                }
                let pongs: Vec<_> = replies.iter().filter(|out| out.bytes[1] == PONG).collect();
                assert_eq!(pongs.len(), 1, "each PING must produce one PONG");
                assert!(
                    pongs[0].bytes.len() <= ping_len,
                    "strict anti-amplification violated: PONG {} > PING {}",
                    pongs[0].bytes.len(),
                    ping_len
                );
                assert_eq!(pongs[0].bytes.len(), ping_len);
            }
            for mut reply in replies {
                world.viewer.on_datagram(now, now, &mut reply.bytes);
            }
        }
        world.host.on_timer(now);
    }
    assert!(
        compact_pings >= 15,
        "expected compact 64 B PINGs during steady state, got {compact_pings}"
    );
    assert!(
        pmtud_pings >= 1,
        "expected at least one full-MTU PMTUD probe over 6.5 s, got {pmtud_pings}"
    );
    assert_eq!(
        world.state(),
        State::Presenting,
        "{:?}",
        world.viewer.reason
    );
}

/// Negotiated adaptive FEC + unpadded single/last data shards deliver small frames unpadded,
/// drop parity to `m = 0` on a 0%-loss NACK path after `ADAPTIVE_FEC_CLEAN_HOLD`, and recover
/// cleanly when random loss starts (restoring parity + RS-FEC reconstruction on zero-padded tail shards).
#[test]
fn negotiated_adaptive_fec_and_unpadded_shards_deliver_and_recover() {
    let mut world = v2_world_with(
        crate::sim::Impairment::clean(),
        0xAFEC_0001,
        |host, viewer| {
            host.enable_adaptive_fec();
            host.enable_unpadded_shards();
            viewer.enable_adaptive_fec();
            viewer.enable_unpadded_shards();
        },
    );
    // Send multi-shard frames (~4 KB => k = 4) for 4 s on a 0%-loss path so adaptive FEC drops m to 0.
    world.encoder.p_bytes = 4_000;
    world.run_for(4 * SECOND);
    assert_eq!(
        world.state(),
        State::Presenting,
        "{:?}",
        world.viewer.reason
    );
    assert!(
        world
            .admitted
            .iter()
            .rev()
            .take(10)
            .any(|&(_, _, is_key, k, m, _, _)| !is_key && k > 2 && m == 0),
        "clean NACK path should drop non-key parity to m = 0 after ADAPTIVE_FEC_CLEAN_HOLD"
    );

    // Introduce 5% loss: parity must immediately ramp back above 0 and session stays Presenting.
    world.h2v.impairment.loss = 0.05;
    let before = world.admitted.len();
    world.run_for(3 * SECOND);
    assert_eq!(
        world.state(),
        State::Presenting,
        "{:?}",
        world.viewer.reason
    );
    assert!(
        world.admitted[before..]
            .iter()
            .any(|&(_, _, is_key, _, m, _, _)| !is_key && m > 0),
        "loss must immediately restore parity above 0"
    );
}

/// RTT-scaled Direct v2 cellular resilience: on a 150 ms RTT link, a 1.0 s transient fade
/// (exceeding legacy 600 ms viewer silence / 750 ms host consent fail) must NOT tear down
/// the session, while sustained silence (> 3 s) still ends cleanly with `LivenessTimeout`.
#[test]
fn v2_cellular_rtt_survives_1s_fade_and_fails_on_sustained_silence() {
    let mut cellular = crate::sim::Impairment::clean();
    cellular.delay_us = 75 * MS; // 150 ms RTT
    let mut world = v2_world_with(cellular, 0xCE11_0150, |_, _| {});
    // Let PING/PONG establish 150 ms SRTT.
    world.run_for(1500 * MS);
    assert_eq!(world.state(), State::Presenting);
    assert!(
        world.viewer.srtt_us().is_some_and(|srtt| srtt >= 120 * MS),
        "expected ~150 ms SRTT, got {:?}",
        world.viewer.srtt_us()
    );

    // 1.0 s full fade (both directions): must NOT fail at legacy 600 ms / 750 ms timers.
    world.h2v.black_hole = Some(Box::new(|_| true));
    world.v2h.black_hole = Some(Box::new(|_| true));
    world.run_for(SECOND);
    assert_eq!(
        world.state(),
        State::Presenting,
        "1 s cellular fade must not tear down v2 session at 150 ms RTT: {:?}",
        world.viewer.reason
    );
    assert!(
        world.host.attempt().is_some(),
        "host must not tear down v2 attempt during 1 s cellular fade"
    );

    // Lift fade: session recovers and continues presenting.
    world.h2v.black_hole = None;
    world.v2h.black_hole = None;
    world.run_for(2 * SECOND);
    assert_eq!(
        world.state(),
        State::Presenting,
        "{:?}",
        world.viewer.reason
    );

    // Sustained silence (> 3 s): both viewer and host must tear down cleanly (either the viewer
    // times out locally or the host hits consent LivenessTimeout first and sends ClosedByPeer).
    world.h2v.black_hole = Some(Box::new(|_| true));
    world.v2h.black_hole = Some(Box::new(|_| true));
    world.run_for(4 * SECOND);
    let host_reason = world.host.stats(world.now).last_reason;
    assert!(
        matches!(
            world.viewer.reason,
            Reason::LivenessTimeout | Reason::NoVideo
        ) || (world.viewer.reason == Reason::ClosedByPeer
            && host_reason == Reason::LivenessTimeout.code()),
        "expected LivenessTimeout, NoVideo, or host-initiated ClosedByPeer(LivenessTimeout), got viewer={:?} host_reason={host_reason}",
        world.viewer.reason
    );
    assert!(world.host.attempt().is_none());
}

/// End-to-end Direct v2 RPI/LTR recovery: when a P-frame is dropped past parity and NACK on an
/// RPI-capable codec, the viewer sends immediate FEEDBACK and waits the bounded RPI grace window
/// instead of firing RECOVER immediately; the host emits `InvalidateAfter`, accepts the non-key
/// `EncodedFrame { key: false, recovery: true }` with `FLAG_RECOVERY`, and the viewer resumes
/// ordered delivery with zero `RECOVER` requests and zero forced IDR keyframes.
#[test]
fn v2_frame_loss_recovers_via_rpi_without_idr_or_recover_request() {
    let mut world = v2_world_with(crate::sim::Impairment::clean(), 0x5250_4901, |_, _| {});
    world.encoder.supports_rpi = true;
    world.run_for(500 * MS);
    assert_eq!(world.state(), State::Presenting);

    let keys_before = world.host.stats(world.now).forced_key_frames;
    let recovers_before = world.viewer.counters.recover_requests;
    let delivered_before = world.delivered.len();

    // Drop every shard of one frame + any NACK retransmissions for it so the viewer declares it lost.
    let drop_at = world.now;
    world.h2v.black_hole = Some(Box::new(|bytes| {
        bytes[1] == crate::wire::VIDEO || bytes[1] == crate::wire::VIDEO_RETX
    }));
    world.run_for(25 * MS);
    world.h2v.black_hole = Some(Box::new(|bytes| bytes[1] == crate::wire::VIDEO_RETX));
    world.run_for(120 * MS);
    world.h2v.black_hole = None;
    world.run_for(400 * MS);

    assert_eq!(
        world.state(),
        State::Presenting,
        "{:?}",
        world.viewer.reason
    );
    assert!(
        world.viewer.counters.loss_events >= 1,
        "expected at least one lost frame to trigger RPI"
    );
    assert_eq!(
        world.viewer.counters.recover_requests, recovers_before,
        "RPI must recover without escalating to full-IDR RECOVER"
    );
    assert_eq!(
        world.host.stats(world.now).forced_key_frames,
        keys_before,
        "RPI must recover without forcing a full IDR keyframe"
    );
    assert!(
        world
            .actions
            .iter()
            .any(|(at, action)| *at >= drop_at
                && matches!(action, HostAction::InvalidateAfter { .. })),
        "host must emit InvalidateAfter on immediate loss FEEDBACK"
    );
    assert!(
        world.delivered.len() > delivered_before + 15,
        "ordered delivery must resume after non-key FLAG_RECOVERY frame"
    );
}
