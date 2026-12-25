//! The host's side of "Media path without ICE" on the fake clock (the standalone Direct session design, test row
//! "Offered addresses", and the offer caps of "Failure states and retry"): when the host sends its list, which
//! list an attempt's keys and listeners belong to, where it answers, and how often it takes an offer.

use std::net::{IpAddr, SocketAddr};

use super::testkit::{
    control_messages, entry, host, lists, sent_to, tailnet, tailnet_six, three, viewer_local_for,
    wifi, wifi_two, wired, wired_two, world, BINDING,
};
use crate::consts::*;
use crate::host::engine::{ControlOutcome, HostEngine, Outgoing, Queued};
use crate::host::HostAction;
use crate::reason::Reason;
use crate::sim::world::{viewer_address, FakeInterfaces, World};
use crate::v2::{paths, PathClass, PathEntry, PathsError, KIND_DM_PATHS};
use crate::viewer::engine::{State, ViewerEngine};
use crate::wire::{CHALLENGE, CHALLENGE_ACK, HELLO};

const STATUS_ACCEPTED: u8 = 0;
const STATUS_RATE_LIMITED: u8 = 3;
const HOST_STATE_STOPPED: u8 = 2;

fn list_of(entries: &[PathEntry]) -> Vec<u8> {
    paths::encode(entries, false).expect("a list within the rules")
}

/// "The host sends DM_PATHS as the session's first `direct` signal and again when the set changes, at most once
/// per 5 s." A list outside the rules is refused and changes nothing, and so is every list on a host that does
/// not speak version 2 (`a_version_2_host_starts_no_attempt_without_its_binding_or_its_list`).
#[test]
fn the_host_sends_its_list_at_once_and_a_changed_one_no_sooner_than_5_s_later() {
    let start = SECOND;
    let mut host = host(None);
    assert_eq!(host.paths_due(), None);
    host.set_paths(start, &three()).expect("a list");
    let first = control_messages(&mut host);
    assert_eq!(first, vec![list_of(&three())], "the first, at once");
    assert_eq!((first[0][5], first[0][6]), (KIND_DM_PATHS, 2));

    let global = entry(PathClass::Wired, IpAddr::from([192, 0, 2, 10]));
    assert_eq!(host.set_paths(start, &[global]), Err(PathsError::Address));
    assert_eq!(host.set_paths(start, &[]), Err(PathsError::Count));
    let unordered = [three()[2], three()[0]];
    assert_eq!(host.set_paths(start, &unordered), Err(PathsError::Order));
    assert_eq!(host.paths_due(), None, "a refused list changes nothing");

    host.set_paths(start + SECOND, &three()).expect("the same");
    assert!(control_messages(&mut host).is_empty(), "not sent again");

    let all = three();
    let (fewer, fewest) = (&all[1..], &all[2..]);
    host.set_paths(start + SECOND, fewer)
        .expect("a changed list");
    assert!(control_messages(&mut host).is_empty(), "it waits");
    assert_eq!(host.paths_due(), Some(start + PATHS_SEND_SPACING));
    host.send_paths(start + PATHS_SEND_SPACING - 1);
    assert!(control_messages(&mut host).is_empty());

    // Back to the list that was sent: nothing is left to send.
    host.set_paths(start + 2 * SECOND, &three())
        .expect("the first");
    assert_eq!(host.paths_due(), None);
    host.send_paths(start + PATHS_SEND_SPACING);
    assert!(control_messages(&mut host).is_empty());

    // Two changes while one waits: only the newest goes out.
    host.set_paths(start + 3 * SECOND, fewer).expect("a list");
    host.set_paths(start + 4 * SECOND, fewest).expect("a list");
    host.send_paths(start + PATHS_SEND_SPACING);
    assert_eq!(control_messages(&mut host), vec![list_of(fewest)]);
    assert_eq!(host.paths_due(), None);

    // And the limit counts from that one.
    host.set_paths(start + PATHS_SEND_SPACING + SECOND, fewer)
        .expect("a list");
    assert_eq!(host.paths_due(), Some(start + 2 * PATHS_SEND_SPACING));
}

/// A version 2 host and viewer engine after DM_OFFER and DM_ANSWER, whose datagrams the test hands over itself,
/// to whichever listener it names.
struct Wire {
    now: i64,
    host: HostEngine,
    viewer: ViewerEngine,
    interfaces: FakeInterfaces,
    serial: u64,
    /// The addresses the runtime was told to bind.
    targets: Vec<IpAddr>,
    /// The host address of each of the viewer's probe sockets, by slot.
    sockets: Vec<(u8, IpAddr)>,
}

impl Wire {
    /// The host is assigned `assigned` and has sent `entries`; the viewer may send to `eligible`.
    fn start(entries: &[PathEntry], assigned: &[IpAddr], eligible: &[IpAddr]) -> Self {
        let now = SECOND;
        let interfaces = FakeInterfaces(assigned.to_vec());
        let mut host = host(None);
        host.set_paths(now, entries).expect("a list");
        let list = lists(&control_messages(&mut host)).remove(0);
        let mut viewer = ViewerEngine::standalone(false, false);
        let word: Vec<Option<IpAddr>> = entries
            .iter()
            .map(|entry| {
                eligible
                    .contains(&entry.address)
                    .then(|| viewer_local_for(entry.address))
            })
            .collect();
        viewer.paths(now, &list, &word).expect("the list");
        let offer = viewer
            .offer_standalone(now, BINDING, DATAGRAM_LAN)
            .expect("offer");
        let ControlOutcome::Bind(pending) = host.control(now, &offer, &interfaces) else {
            panic!("the host takes the offer");
        };
        let targets = pending.targets.clone();
        let serial = host
            .complete_offer(now, *pending, Some(PUBLIC_PORT))
            .expect("an attempt");
        let answer = control_messages(&mut host)
            .into_iter()
            .find(|message| message[5] == KIND_DM_ANSWER)
            .expect("an answer");
        assert_eq!(answer[7], STATUS_ACCEPTED);
        viewer.control(now, &answer).expect("a DM message");
        let mut sockets = Vec::new();
        for socket in std::mem::take(&mut viewer.out.open) {
            sockets.push((socket.slot, socket.target.ip()));
            viewer.probe_opened(now, socket.slot, true);
        }
        Self {
            now,
            host,
            viewer,
            interfaces,
            serial,
            targets,
            sockets,
        }
    }

    /// The viewer's own address on the socket to `address`.
    fn source(address: IpAddr) -> SocketAddr {
        viewer_address(52_000 + sum(address))
    }

    /// The viewer's waiting HELLO to `address`.
    fn hello(&mut self, address: IpAddr) -> Vec<u8> {
        let slot = self.slot(address);
        let at = self
            .viewer
            .out
            .probes
            .iter()
            .position(|(other, bytes)| *other == slot && bytes[1] == HELLO)
            .expect("a HELLO to that address");
        self.viewer.out.probes.remove(at).1
    }

    fn slot(&self, address: IpAddr) -> u8 {
        let socket = self.sockets.iter().find(|(_, to)| *to == address);
        socket.expect("a probe socket to that address").0
    }

    /// Hands `datagram` to the host as what reached its listener on `local` from the viewer's socket to
    /// `address`; what the host sent in answer.
    fn hand_host(&mut self, local: IpAddr, address: IpAddr, datagram: &[u8]) -> Vec<Outgoing> {
        let mut bytes = datagram.to_vec();
        self.host.on_datagram_on(
            self.now,
            self.now,
            self.serial,
            local,
            Self::source(address),
            &mut bytes,
            &self.interfaces,
        );
        std::mem::take(&mut self.host.out.datagrams)
    }

    /// Hands the host's CHALLENGE to the viewer's socket to `address`; what the viewer then sends on the
    /// attempt's own socket.
    fn hand_viewer(&mut self, address: IpAddr, datagram: &[u8]) -> Vec<Vec<u8>> {
        let mut bytes = datagram.to_vec();
        let slot = self.slot(address);
        self.viewer
            .on_probe_datagram(self.now, self.now, slot, &mut bytes);
        std::mem::take(&mut self.viewer.out.datagrams)
    }

    fn validated(&self) -> Option<SocketAddr> {
        self.host.attempt().expect("a live attempt").validated
    }

    fn digest(&self) -> String {
        self.host.attempt().expect("a live attempt").digest()
    }
}

/// A number of an address's own, so every socket of the simulated viewer has its own port.
fn sum(address: IpAddr) -> u16 {
    match address {
        IpAddr::V4(v4) => v4.octets().iter().map(|octet| u16::from(*octet)).sum(),
        IpAddr::V6(v6) => v6.octets().iter().map(|octet| u16::from(*octet)).sum(),
    }
}

/// "Offered addresses": the host binds the addresses of its sent list that are still assigned and no other, and
/// answers a datagram only where it arrived on an address of that list. A HELLO that reaches it anywhere else
/// changes nothing and draws no reply, and every reply leaves from the listener its HELLO reached.
#[test]
fn the_host_binds_and_answers_only_on_assigned_addresses_of_its_sent_list() {
    let all = [wired(), wifi(), tailnet()];
    let mut wire = Wire::start(&three(), &[wired(), tailnet(), wired_two()], &all);
    assert_eq!(
        wire.targets,
        vec![wired(), tailnet()],
        "not the unassigned one"
    );

    let hello = wire.hello(wired());
    let before = wire.digest();
    for elsewhere in [wired_two(), IpAddr::from([192, 0, 2, 10])] {
        assert!(wire.hand_host(elsewhere, wired(), &hello).is_empty());
        assert_eq!(wire.digest(), before, "an address outside the list");
    }
    let answers = wire.hand_host(wired(), wired(), &hello);
    assert_eq!(answers.len(), 1, "the same HELLO on its own listener");
    assert_eq!(answers[0].bytes[1], CHALLENGE);
    assert_eq!(answers[0].local, Some(wired()));
    assert_eq!(answers[0].destination, Wire::source(wired()));

    let hello = wire.hello(tailnet());
    let answers = wire.hand_host(tailnet(), tailnet(), &hello);
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0].local, Some(tailnet()), "from where it arrived");
    assert_eq!(wire.validated(), None, "a CHALLENGE validates nothing");
}

/// "...and is checked again before a source is validated": an address that was assigned when the listeners were
/// bound and has gone since validates no source. The same CHALLENGE_ACK does once the address is back, and the
/// address it arrived on is then the attempt's local address.
#[test]
fn a_source_is_validated_only_on_an_address_that_is_still_assigned() {
    let all = [wired(), wifi(), tailnet()];
    let mut wire = Wire::start(&three(), &all, &[wifi()]);
    let hello = wire.hello(wifi());
    let challenge = wire.hand_host(wifi(), wifi(), &hello).remove(0).bytes;
    let chosen = wire.hand_viewer(wifi(), &challenge);
    let ack = chosen
        .iter()
        .find(|datagram| datagram[1] == CHALLENGE_ACK)
        .expect("the viewer chose its only address");

    wire.interfaces = FakeInterfaces(vec![wired(), tailnet()]);
    assert!(wire.hand_host(wifi(), wifi(), ack).is_empty());
    assert_eq!(wire.validated(), None, "the address is gone");
    assert!(control_messages(&mut wire.host).is_empty());
    let attempt = wire.host.attempt().expect("a live attempt");
    assert_eq!(attempt.local, None);

    // The viewer repeats its CHALLENGE_ACK before each PING until a PONG arrives (§6.1).
    wire.now += 20 * MS;
    wire.viewer.on_timer(wire.now);
    let repeated = std::mem::take(&mut wire.viewer.out.datagrams)
        .into_iter()
        .find(|datagram| datagram[1] == CHALLENGE_ACK)
        .expect("a repeated CHALLENGE_ACK");
    wire.interfaces = FakeInterfaces(all.to_vec());
    wire.hand_host(wifi(), wifi(), &repeated);
    assert_eq!(wire.validated(), Some(Wire::source(wifi())));
    let attempt = wire.host.attempt().expect("a live attempt");
    assert_eq!(attempt.local, Some(wifi()));
    let started = std::iter::from_fn(|| wire.host.pop())
        .filter(|item| {
            *item
                == Queued::Action(HostAction::StartCapture {
                    codec: crate::VideoCodec::H264,
                })
        })
        .count();
    assert_eq!(started, 1);
}

/// "Host caps for v2 offers: at least 100 ms apart, a bucket of 12 refilled at one per 5 s."
#[test]
fn version_2_offers_are_taken_100_ms_apart_from_a_bucket_of_12() {
    let interfaces = FakeInterfaces(vec![wired()]);
    let mut host = host(None);
    let mut now = SECOND;
    host.set_paths(now, &three()[..1]).expect("a list");
    control_messages(&mut host);
    let offer = |host: &mut HostEngine, now: i64| {
        let offer = ViewerEngine::standalone(false, false)
            .offer_standalone(now, BINDING, DATAGRAM_LAN)
            .expect("offer");
        if let ControlOutcome::Bind(pending) = host.control(now, &offer, &interfaces) {
            host.complete_offer(now, *pending, Some(PUBLIC_PORT));
        }
        let answers: Vec<u8> = control_messages(host)
            .iter()
            .filter(|message| message[5] == KIND_DM_ANSWER)
            .map(|message| message[7])
            .collect();
        assert_eq!(answers.len(), 1);
        answers[0]
    };
    assert_eq!(offer(&mut host, now), STATUS_ACCEPTED);
    assert_eq!(
        offer(&mut host, now + OFFER_SPACING_V2 - 1),
        STATUS_RATE_LIMITED,
        "too close"
    );
    for nth in 2..=OFFER_BUCKET_V2 {
        now += OFFER_SPACING_V2;
        assert_eq!(offer(&mut host, now), STATUS_ACCEPTED, "offer {nth}");
    }
    now += OFFER_SPACING_V2;
    assert_eq!(offer(&mut host, now), STATUS_RATE_LIMITED, "the bucket");
    assert_eq!(host.stats(now).attempts, u64::from(OFFER_BUCKET_V2));
    now += OFFER_REFILL_V2;
    assert_eq!(offer(&mut host, now), STATUS_ACCEPTED, "one refilled");
    now += OFFER_SPACING_V2;
    assert_eq!(offer(&mut host, now), STATUS_RATE_LIMITED);
}

/// A token belongs to the listener its HELLO reached (§6.2 with several listeners): a CHALLENGE_ACK that carries
/// it on another listener validates nothing, sets no local address and starts no capture. On its own listener
/// the same token still validates.
#[test]
fn a_challenge_ack_with_another_listeners_token_validates_nothing() {
    let all = [wired(), wifi(), tailnet()];
    let mut wire = Wire::start(&three(), &all, &all);
    let hello = wire.hello(wired());
    let challenge = wire.hand_host(wired(), wired(), &hello).remove(0).bytes;
    let acks: Vec<Vec<u8>> = wire
        .hand_viewer(wired(), &challenge)
        .into_iter()
        .filter(|datagram| datagram[1] == CHALLENGE_ACK)
        .collect();
    assert_eq!(
        acks.len(),
        2,
        "the CHALLENGE_ACK and its copy before the PING"
    );
    for (ack, elsewhere) in acks.iter().zip([wifi(), tailnet()]) {
        assert!(wire.hand_host(elsewhere, wired(), ack).is_empty());
        assert_eq!(wire.validated(), None, "on another listener");
        assert_eq!(wire.host.attempt().expect("a live attempt").local, None);
    }
    let started = |wire: &mut Wire| {
        std::iter::from_fn(|| wire.host.pop())
            .filter(|item| {
                *item
                    == Queued::Action(HostAction::StartCapture {
                        codec: crate::VideoCodec::H264,
                    })
            })
            .count()
    };
    assert_eq!(started(&mut wire), 0);

    wire.now += 20 * MS;
    wire.viewer.on_timer(wire.now);
    let repeated = std::mem::take(&mut wire.viewer.out.datagrams)
        .into_iter()
        .find(|datagram| datagram[1] == CHALLENGE_ACK)
        .expect("a repeated CHALLENGE_ACK");
    wire.hand_host(wired(), wired(), &repeated);
    assert_eq!(wire.validated(), Some(Wire::source(wired())));
    assert_eq!(started(&mut wire), 1);
}

/// "Host challenges: at most 20 per attempt before validation" (§6.5) holds over all of an attempt's listeners
/// together, not for each: a viewer that probes six addresses and never acknowledges draws 20 CHALLENGEs.
#[test]
fn six_listeners_send_at_most_20_challenges_before_validation() {
    let six = [
        entry(PathClass::Wired, wired()),
        entry(PathClass::Wired, wired_two()),
        entry(PathClass::Wifi, wifi()),
        entry(PathClass::Wifi, wifi_two()),
        entry(PathClass::Tailscale, tailnet()),
        entry(PathClass::Tailscale, tailnet_six()),
    ];
    let all: Vec<IpAddr> = six.iter().map(|entry| entry.address).collect();
    let mut wire = Wire::start(&six, &all, &all);
    let (mut hellos, mut challenges) = (0, 0);
    for _ in 0..HELLO_ATTEMPTS {
        for (slot, hello) in std::mem::take(&mut wire.viewer.out.probes) {
            let address = wire.sockets.iter().find(|(other, _)| *other == slot);
            let address = address.expect("a probe socket").1;
            let answers = wire.hand_host(address, address, &hello);
            assert!(answers.iter().all(|answer| answer.bytes[1] == CHALLENGE));
            hellos += 1;
            challenges += answers.len();
        }
        wire.now += HELLO_INTERVAL;
        wire.viewer.on_timer(wire.now);
    }
    assert_eq!(hellos, 60, "every HELLO arrived");
    assert_eq!(challenges, CHALLENGES_BEFORE_VALIDATION as usize);
    assert_eq!(wire.validated(), None);
}

/// A host action goes to logs by its `Debug` form at most, and a DM_PATHS holds the host's addresses: an
/// action prints its message's kind and length, never its bytes.
#[test]
fn a_host_action_prints_the_kind_and_length_of_its_message_never_its_bytes() {
    let list = list_of(&three());
    let action = HostAction::SendControl(list);
    assert_eq!(format!("{action:?}"), "SendControl(kind 0x87, 71 bytes)");
    let queued = format!("{:?}", Queued::Action(action));
    assert_eq!(queued, "Action(SendControl(kind 0x87, 71 bytes))");
    let other = HostAction::SetBitrate { bps: 1, max_qp: 2 };
    assert_eq!(format!("{other:?}"), "SetBitrate { bps: 1, max_qp: 2 }");
}

fn presents(world: &mut World) {
    let presented = world.run_while(2 * SECOND, |world| {
        world.state() == State::Presenting && world.host.is_presenting()
    });
    assert!(presented, "{:?} {:?}", world.state(), world.viewer.reason);
}

/// THE KEYS ARE BOUND TO THE LIST AS SENT, NOT AS SET. A newer list that still waits out the 5 s is a list the
/// viewer does not have: an offer accepted meanwhile hashes the bytes of the list that was sent, and the
/// handshake completes. What the waiting list withdraws is withdrawn all the same: the host listens on the
/// sent list's addresses less those, so the viewer's probe of the withdrawn one goes unanswered. The newer
/// list then follows the answer, and an attempt on an address both lists hold goes on.
///
/// A list that withdraws the attempt's own address ends the attempt when it is set, with `superseded`, though
/// the list itself waits; and the next attempt is again bound to the list the viewer has.
#[test]
fn an_offer_is_bound_to_the_list_the_viewer_received_while_a_newer_one_waits() {
    let mut world = world(&three());
    let sent_at = world.now;
    world.run_for(SECOND);
    let all = three();
    let (newer, fewest) = (&all[1..], &all[2..]);
    world.host.set_paths(world.now, newer).expect("a list");
    world.run_for(SECOND);
    assert_eq!(world.last_paths, Some(list_of(&three())), "it waits");

    world.offer_standalone(BINDING, DATAGRAM_LAN);
    presents(&mut world);
    assert!(world.now < sent_at + PATHS_SEND_SPACING);
    assert_eq!(
        world.listening,
        vec![wifi(), tailnet()],
        "not the withdrawn one"
    );
    let attempt = world.host.attempt().expect("a live attempt");
    assert_eq!(attempt.local, Some(wifi()));
    assert!(
        !sent_to(&world, wired(), HELLO).is_empty(),
        "the viewer holds the list as sent, and probed all of it"
    );

    world.run_until(sent_at + PATHS_SEND_SPACING + SECOND);
    let kinds: Vec<(i64, u8)> = world
        .actions
        .iter()
        .filter_map(|(at, action)| match action {
            HostAction::SendControl(bytes) => Some((*at, bytes[5])),
            _ => None,
        })
        .filter(|(_, kind)| [KIND_DM_PATHS, KIND_DM_ANSWER].contains(kind))
        .collect();
    assert_eq!(kinds.len(), 3, "{kinds:?}");
    assert_eq!(kinds[0], (sent_at, KIND_DM_PATHS));
    assert_eq!(
        kinds[1].1, KIND_DM_ANSWER,
        "the answer before the newer list"
    );
    assert_eq!(kinds[2], (sent_at + PATHS_SEND_SPACING, KIND_DM_PATHS));
    assert_eq!(world.last_paths, Some(list_of(newer)));
    assert_eq!(
        world.state(),
        State::Presenting,
        "{:?}",
        world.viewer.reason
    );
    assert!(
        world.host.live_serial().is_some(),
        "both lists hold its address"
    );

    let withdrawn_at = world.now;
    world.host.set_paths(world.now, fewest).expect("a list");
    world.run_for(SECOND);
    assert_eq!(world.last_paths, Some(list_of(newer)), "it waits");
    let states = world.host_states();
    let (at, state, reason, _) = states[states.len() - 1];
    assert_eq!(
        (at, state, reason),
        (withdrawn_at, HOST_STATE_STOPPED, Reason::Superseded.code()),
        "the attempt on the withdrawn address, at once"
    );
    assert_eq!(world.host.live_serial(), None);
    assert_eq!(world.host.stats(world.now).failures, 0);
    assert_eq!(world.state(), State::Failed);
    assert_eq!(world.viewer.reason, Reason::ClosedByPeer);
    assert_eq!(world.viewer.host_reason, Reason::Superseded);

    world.new_standalone_viewer();
    world.offer_standalone(BINDING, DATAGRAM_LAN);
    presents(&mut world);
    assert_eq!(world.listening, vec![tailnet()]);
    let attempt = world.host.attempt().expect("a live attempt");
    assert_eq!(attempt.local, Some(tailnet()));
}

/// A list takes away at once and adds only when it has gone out. When a newer list is set during an attempt,
/// the attempt answers from that moment on the sent list's addresses less the withdrawn ones: a HELLO on a
/// withdrawn address draws no reply, and the runtime is told which listeners remain, although the list still
/// waits. Going back to the sent list gives the address back. An attempt whose own address is withdrawn stops
/// with `superseded` there and then.
#[test]
fn a_newer_list_closes_the_attempt_to_the_addresses_it_withdraws_at_once() {
    let all = [wired(), wifi(), tailnet()];
    let mut wire = Wire::start(&three(), &all, &all);
    let hello = wire.hello(wired());
    let challenge = wire.hand_host(wired(), wired(), &hello).remove(0).bytes;
    let ack = wire.hand_viewer(wired(), &challenge).remove(0);
    assert_eq!(ack[1], CHALLENGE_ACK);
    wire.hand_host(wired(), wired(), &ack);
    assert_eq!(wire.validated(), Some(Wire::source(wired())));
    let wifi_hello = wire.hello(wifi());
    control_messages(&mut wire.host);

    wire.now += SECOND;
    let without_wifi = [three()[0], three()[2]];
    let with_another = [three()[0], entry(PathClass::Wired, wired_two()), three()[2]];
    wire.host
        .set_paths(wire.now, &with_another)
        .expect("a list");
    assert!(
        control_messages(&mut wire.host).is_empty(),
        "the list waits"
    );
    assert_eq!(
        wire.host.out.relisted.take(),
        Some((wire.serial, vec![wired(), tailnet()])),
        "Wi-Fi is withdrawn now; the added address is not listened on yet"
    );
    assert!(wire.hand_host(wifi(), wifi(), &wifi_hello).is_empty());
    assert!(wire.hand_host(wired_two(), wifi(), &wifi_hello).is_empty());
    assert_eq!(wire.host.live_serial(), Some(wire.serial), "it goes on");

    wire.host
        .set_paths(wire.now, &three())
        .expect("the list as sent");
    assert_eq!(
        wire.host.out.relisted.take(),
        Some((wire.serial, all.to_vec())),
        "nothing is withdrawn any more"
    );
    assert_eq!(wire.hand_host(wifi(), wifi(), &wifi_hello).len(), 1);

    wire.now += PATHS_SEND_SPACING;
    wire.host
        .set_paths(wire.now, &without_wifi)
        .expect("a list");
    assert_eq!(
        lists(&control_messages(&mut wire.host)).len(),
        1,
        "it is due"
    );
    assert_eq!(
        wire.host.out.relisted.take(),
        Some((wire.serial, vec![wired(), tailnet()]))
    );

    wire.now += SECOND;
    wire.host
        .set_paths(wire.now, &three()[2..])
        .expect("a list");
    assert_eq!(wire.host.live_serial(), None, "its own address is gone");
    let messages = control_messages(&mut wire.host);
    assert_eq!(messages.len(), 1, "the stop; the list itself still waits");
    assert_eq!(
        (messages[0][5], messages[0][7], messages[0][12]),
        (
            KIND_DM_HOST_STATE,
            HOST_STATE_STOPPED,
            Reason::Superseded.code()
        )
    );
    assert_eq!(wire.host.stats(wire.now).failures, 0);
}
