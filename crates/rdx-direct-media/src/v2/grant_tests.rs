//! The GRANT packet and the one input lane of Direct version 2 (the standalone Direct session design, "GRANT
//! packet", and its test row "GRANT"), on the fake clock. The grant tests carry each datagram themselves, so
//! that they can reorder, keep and alter them; the lane tests run both engines over the simulator's links.
//!
//! A GRANT's body is built here byte by byte and checked against `rdx_input`, which owns the format.

use super::sim_tests::{new_host, viewer_source, Pair};
use super::testkit::{three, wired, world, BINDING};
use crate::consts::*;
use crate::control::{mark_version, DmHostState, DmState, HostState, ViewerState};
use crate::host::engine::{HostEngine, Queued};
use crate::host::HostAction;
use crate::reason::Reason;
use crate::sim::world::{viewer_address, World};
use crate::v2::{
    DmVersion, GrantError, PathClass, EVENT_GRANT, GRANT_BODY_LEN, GRANT_PACKET_LEN, PACKET_GRANT,
    VFLAGS_V2,
};
use crate::viewer::engine::{
    ApiError, State, ViewerEngine, EVENT_INPUT, INPUT_FAILED, INPUT_FENCED,
};
use crate::wire::{
    self, Feedback, CHALLENGE, CHALLENGE_ACK, FEEDBACK, FEEDBACK_BODY, GRANT, PONG, VFLAGS_V1,
};

/// A grant as `rdx_input::Grant::encode` makes it: `"RDXI"`, 0x01, 0x80, the epoch, the lease token and a
/// lifetime of 1500 ms.
pub(super) fn grant(epoch: u64, token: u64) -> [u8; GRANT_BODY_LEN] {
    let mut bytes = [0u8; GRANT_BODY_LEN];
    bytes[..6].copy_from_slice(b"RDXI\x01\x80");
    bytes[6..14].copy_from_slice(&epoch.to_be_bytes());
    bytes[14..22].copy_from_slice(&token.to_be_bytes());
    bytes[22..].copy_from_slice(&1500u16.to_be_bytes());
    assert!(rdx_input::viewer::parse_grant(&bytes).is_ok());
    bytes
}

/// Bodies of the right length that are no grant.
fn bad_bodies() -> Vec<(&'static str, [u8; GRANT_BODY_LEN])> {
    let good = grant(7, 1);
    let altered = |at: usize, value: u8| {
        let mut bytes = good;
        bytes[at] = value;
        bytes
    };
    let mut no_epoch = good;
    no_epoch[6..14].fill(0);
    let mut no_token = good;
    no_token[14..22].fill(0);
    let bodies = vec![
        ("another prefix", altered(0, b'X')),
        ("another RDXI version", altered(4, 2)),
        ("another kind", altered(5, 0x81)),
        ("a zero epoch", no_epoch),
        ("a zero lease token", no_token),
        ("another lifetime", altered(23, 0xdd)),
    ];
    for (what, body) in &bodies {
        assert!(rdx_input::viewer::parse_grant(body).is_err(), "{what}");
    }
    bodies
}

/// A pair after its handshake, with the host's actions of it taken.
fn validated(version: DmVersion) -> Pair {
    let mut pair = Pair::start(version, new_host(version), 2 * SECOND);
    pair.validate();
    actions(&mut pair.host);
    pair
}

/// Every action the host queued, in order.
pub(super) fn actions(host: &mut HostEngine) -> Vec<HostAction> {
    std::iter::from_fn(|| host.pop())
        .filter_map(|item| match item {
            Queued::Action(action) => Some(action),
            Queued::Join(_) => None,
        })
        .collect()
}

/// One FEEDBACK from the viewer, which the host answers with nothing: its bytes are room in the reply budget.
pub(super) fn feed(pair: &mut Pair) -> usize {
    let feedback = pair
        .viewer
        .seal_as_viewer(FEEDBACK, &Feedback::default().encode(), FEEDBACK_BODY)
        .expect("a sealed FEEDBACK");
    assert!(pair.give_host(&feedback).is_empty());
    feedback.len()
}

/// The host sends one GRANT; its datagram.
fn sent(pair: &mut Pair, body: [u8; GRANT_BODY_LEN]) -> Vec<u8> {
    assert_eq!(pair.host.send_grant(pair.now, body), Ok(()));
    let mut datagrams = std::mem::take(&mut pair.host.out.datagrams);
    assert_eq!(datagrams.len(), 1, "one datagram for one grant");
    datagrams.remove(0).bytes
}

/// How often the viewer announced a grant since the last call.
fn announced(pair: &mut Pair) -> usize {
    std::mem::take(&mut pair.viewer.out.events)
        .into_iter()
        .filter(|(kind, _)| *kind == EVENT_GRANT)
        .count()
}

/// "Latest wins": the viewer keeps a GRANT only when its packet number is above that of the last one it kept,
/// whatever order they arrive in, announces it, and hands it out once.
#[test]
fn the_viewer_keeps_a_grant_only_when_it_is_newer_and_hands_it_out_once() {
    let mut pair = validated(DmVersion::V2);
    for _ in 0..3 {
        feed(&mut pair);
    }
    let bodies = [1, 2, 3, 4, 5].map(|token| grant(7, token));
    let datagrams = bodies.map(|body| sent(&mut pair, body));
    for datagram in &datagrams {
        assert_eq!(datagram.len(), GRANT_PACKET_LEN);
        assert_eq!((datagram[0], datagram[1]), (VFLAGS_V2, PACKET_GRANT));
    }
    announced(&mut pair);

    // The second overtakes the first.
    assert!(pair.give_viewer(&datagrams[1]).is_empty(), "no reply");
    assert_eq!(announced(&mut pair), 1);
    assert!(pair.give_viewer(&datagrams[0]).is_empty());
    assert_eq!(announced(&mut pair), 0, "an older one is not announced");
    assert_eq!(pair.viewer.take_grant(), Some(bodies[1]));
    assert_eq!(pair.viewer.take_grant(), None, "handed out once");

    // A newer one replaces one that still waits and is announced too, and an older one arriving after it
    // was taken is not kept.
    pair.give_viewer(&datagrams[2]);
    assert_eq!(announced(&mut pair), 1);
    pair.give_viewer(&datagrams[4]);
    assert_eq!(announced(&mut pair), 1);
    assert_eq!(pair.viewer.take_grant(), Some(bodies[4]));
    assert!(pair.give_viewer(&datagrams[3]).is_empty());
    assert_eq!(announced(&mut pair), 0);
    assert_eq!(pair.viewer.take_grant(), None);
    assert_eq!(pair.viewer.state, State::Active, "and the attempt goes on");
}

/// A body that fails to parse after a successful open fails the attempt with `internal_error`: the peer holds
/// the key, so it is a defect. The host refuses to send such a body in the first place.
#[test]
fn a_grant_whose_body_is_no_grant_fails_the_attempt_and_the_host_sends_none() {
    for (what, body) in bad_bodies() {
        let mut pair = validated(DmVersion::V2);
        feed(&mut pair);
        assert_eq!(
            pair.host.send_grant(pair.now, body),
            Err(GrantError::Malformed),
            "{what}"
        );
        assert!(pair.host.out.datagrams.is_empty(), "{what}");

        let attempt = pair.host.attempt().expect("a live attempt");
        let datagram = attempt
            .seal_as_host(GRANT, &body, GRANT_BODY_LEN)
            .expect("sealed with the attempt's keys");
        assert_eq!(datagram.len(), GRANT_PACKET_LEN);
        pair.give_viewer(&datagram);
        assert_eq!(pair.viewer.state, State::Failed, "{what}");
        assert_eq!(pair.viewer.reason, Reason::InternalError, "{what}");
        assert_eq!(pair.viewer.take_grant(), None, "{what}");
        assert_eq!(announced(&mut pair), 0, "{what}");
        let state = pair.viewer.take_control().expect("a DM_STATE for the host");
        assert_eq!(
            (state[5], state[7], state[12]),
            (KIND_DM_STATE, 2, Reason::InternalError.code()),
            "{what}: failed, internal_error"
        );
    }
}

/// A GRANT that fails a header check or the open changes no state and draws no reply (§5.4): the wrong length,
/// although sealed with the attempt's keys; the other version's vflags; another attempt's keys; a changed bit.
/// The GRANT these were made from is then taken, so nothing else about it was wrong. A host takes none at all.
#[test]
fn a_grant_that_fails_a_check_or_the_open_changes_nothing() {
    let mut pair = validated(DmVersion::V2);
    feed(&mut pair);
    let good = sent(&mut pair, grant(7, 1));

    let mut other = validated(DmVersion::V2);
    feed(&mut other);
    let mut other_keys = sent(&mut other, grant(7, 1));
    other_keys[2..6].copy_from_slice(&pair.offer[12..16]);
    let attempt = pair.host.attempt().expect("a live attempt");
    let seal = |body: &[u8], length: usize| {
        attempt
            .seal_as_host(GRANT, body, length)
            .expect("sealed with the attempt's keys")
    };
    let altered = |at: usize, value: u8| {
        let mut bytes = good.clone();
        bytes[at] ^= value;
        bytes
    };
    let cases = [
        ("one byte longer", seal(&grant(7, 2), GRANT_BODY_LEN + 1)),
        (
            "one byte shorter",
            seal(&grant(7, 2)[..23], GRANT_BODY_LEN - 1),
        ),
        (
            "the other version's vflags",
            altered(0, VFLAGS_V1 ^ VFLAGS_V2),
        ),
        ("another attempt's keys", other_keys),
        ("another connection id", altered(5, 1)),
        ("a changed body", altered(20, 1)),
        ("a changed tag", altered(GRANT_PACKET_LEN - 1, 1)),
    ];
    announced(&mut pair);
    for (what, datagram) in cases {
        let before = pair.digest();
        assert!(pair.give_viewer(&datagram).is_empty(), "{what}");
        assert_eq!(pair.digest(), before, "{what}");
        assert_eq!(pair.viewer.take_grant(), None, "{what}");
        assert_eq!(announced(&mut pair), 0, "{what}");
    }
    pair.give_viewer(&good);
    assert_eq!(pair.viewer.take_grant(), Some(grant(7, 1)));

    let to_host = pair
        .viewer
        .seal_as_viewer(GRANT, &grant(7, 3), GRANT_BODY_LEN)
        .expect("sealed with the attempt's keys");
    let before = pair.digest();
    assert!(pair.give_host(&to_host).is_empty());
    assert_eq!(
        pair.digest(),
        before,
        "viewer to host is no direction of it"
    );
}

/// Version 1 has no GRANT: its controller refuses to send one, and its endpoint drops type 0x25 before the
/// open like any type it does not know, also when the packet is sealed with the attempt's own keys.
#[test]
fn a_version_1_attempt_sends_and_takes_no_grant() {
    let mut pair = validated(DmVersion::V1);
    feed(&mut pair);
    assert_eq!(
        pair.host.send_grant(pair.now, grant(7, 1)),
        Err(GrantError::Unsupported)
    );
    assert!(pair.host.out.datagrams.is_empty());

    let attempt = pair.host.attempt().expect("a live attempt");
    let datagram = attempt
        .seal_as_host(GRANT, &grant(7, 1), GRANT_BODY_LEN)
        .expect("sealed with the attempt's keys");
    assert_eq!((datagram[0], datagram.len()), (VFLAGS_V1, GRANT_PACKET_LEN));
    let before = pair.digest();
    assert!(pair.give_viewer(&datagram).is_empty());
    assert_eq!(pair.digest(), before);
    assert_eq!(pair.viewer.take_grant(), None);
    assert_eq!(announced(&mut pair), 0);
}

/// The host sends a GRANT only to the validated address of a live attempt, from the attempt's own listener:
/// none without an attempt, none while the handshake runs, and none to a source that is only being challenged.
#[test]
fn the_host_sends_a_grant_only_to_the_validated_address() {
    let body = grant(7, 1);
    let mut idle = new_host(DmVersion::V2);
    assert_eq!(idle.send_grant(SECOND, body), Err(GrantError::NoAttempt));
    assert!(idle.out.datagrams.is_empty());

    let mut pair = Pair::start(DmVersion::V2, new_host(DmVersion::V2), 2 * SECOND);
    assert_eq!(
        pair.host.send_grant(pair.now, body),
        Err(GrantError::NoAttempt),
        "accepted, and no HELLO yet"
    );
    let hello = pair.viewer_out();
    let challenge = pair.give_host(&hello[0]);
    assert_eq!(challenge[0][1], CHALLENGE);
    assert_eq!(
        pair.host.send_grant(pair.now, body),
        Err(GrantError::NoAttempt),
        "challenged, and not validated"
    );
    assert!(pair.host.out.datagrams.is_empty());
    pair.waiting = pair.give_viewer(&challenge[0]);
    pair.validate();
    actions(&mut pair.host);

    // Another source sends with the attempt's keys (a viewer that rebound, §6.3): it is challenged, and is
    // not where a grant goes.
    let mut ping = pair.next_ping();
    let elsewhere = viewer_address(50_001);
    let (now, serial) = (pair.now, pair.serial);
    pair.host.on_datagram_on(
        now,
        now,
        serial,
        wired(),
        elsewhere,
        &mut ping,
        &pair.interfaces,
    );
    let challenges = std::mem::take(&mut pair.host.out.datagrams);
    assert_eq!(challenges.len(), 1);
    assert_eq!(
        (challenges[0].destination, challenges[0].bytes[1]),
        (elsewhere, CHALLENGE)
    );

    feed(&mut pair);
    assert_eq!(pair.host.send_grant(pair.now, body), Ok(()));
    let grants = std::mem::take(&mut pair.host.out.datagrams);
    assert_eq!(grants.len(), 1);
    assert_eq!(grants[0].destination, viewer_source());
    assert_eq!(
        grants[0].local,
        Some(wired()),
        "from the attempt's listener"
    );
    assert_eq!(grants[0].serial, pair.serial);
    assert_eq!(grants[0].not_before, pair.now, "at once");
    assert_eq!(grants[0].bytes.len(), GRANT_PACKET_LEN);
    assert!(pair.give_viewer(&grants[0].bytes).is_empty());
    assert_eq!(pair.viewer.take_grant(), Some(body));
}

/// No GRANT while the attempt is consent-paused (§6.4): from HOST_CONSENT_PAUSE without an authenticated packet
/// from the validated address, whether or not the host's timer has marked the pause yet, until the next one.
#[test]
fn the_host_sends_no_grant_while_consent_paused() {
    let mut pair = validated(DmVersion::V2);
    feed(&mut pair);
    let heard = pair.now;

    pair.now = heard + HOST_CONSENT_PAUSE - 1;
    assert_eq!(pair.host.send_grant(pair.now, grant(7, 1)), Ok(()));
    pair.host.out.datagrams.clear();

    pair.now = heard + HOST_CONSENT_PAUSE;
    assert_eq!(
        pair.host.send_grant(pair.now, grant(7, 2)),
        Err(GrantError::Paused),
        "before the timer ran"
    );
    pair.host.on_timer(pair.now);
    assert!(pair.host.attempt().expect("a live attempt").paused);
    assert_eq!(
        pair.host.send_grant(pair.now, grant(7, 2)),
        Err(GrantError::Paused)
    );
    assert!(pair.host.out.datagrams.is_empty());

    feed(&mut pair);
    assert_eq!(pair.host.send_grant(pair.now, grant(7, 2)), Ok(()));
}

/// What the reply budget of §6.4 leaves after the handshake: the bytes the host counted from its validated
/// address, which is everything after the validating CHALLENGE_ACK, less the PONGs it answered them with.
fn room_after_the_handshake(pair: &Pair) -> usize {
    let validating = pair
        .sent
        .iter()
        .position(|(from_viewer, datagram)| *from_viewer && datagram[1] == CHALLENGE_ACK)
        .expect("a CHALLENGE_ACK");
    let (mut counted, mut replied) = (0, 0);
    for (from_viewer, datagram) in &pair.sent[validating + 1..] {
        match (*from_viewer, datagram[1]) {
            (true, _) => counted += datagram.len(),
            (false, PONG) => replied += datagram.len(),
            (false, _) => {}
        }
    }
    counted - replied
}

/// GRANT bytes count toward the reply budget of §6.4, the one PONG and HOST_ACK draw on: the host sends
/// exactly as many as fit what its validated address sent in the last second and its PONGs left over, then
/// none until more arrives.
#[test]
fn grant_bytes_count_toward_the_reply_budget() {
    let mut pair = validated(DmVersion::V2);
    let mut room = room_after_the_handshake(&pair);
    assert!(room < 2 * GRANT_PACKET_LEN, "the PONGs took the rest");
    let mut token = 0;
    for round in 0..3 {
        room += feed(&mut pair);
        let fits = room / GRANT_PACKET_LEN;
        assert!(fits >= 1, "round {round}");
        for nth in 0..fits {
            token += 1;
            assert_eq!(
                pair.host.send_grant(pair.now, grant(7, token)),
                Ok(()),
                "round {round}, grant {nth} of {fits}"
            );
        }
        assert_eq!(
            pair.host.send_grant(pair.now, grant(7, token + 1)),
            Err(GrantError::OverBudget),
            "round {round}"
        );
        assert_eq!(pair.host.out.datagrams.len(), fits, "round {round}");
        pair.host.out.datagrams.clear();
        room -= fits * GRANT_PACKET_LEN;
    }
}

/// Every end of a validated attempt reaches the controller's owner as one `StopCapture`, which is where the
/// host revokes its lease, and from that end on no grant is sent.
#[test]
fn every_end_of_a_validated_attempt_is_one_stop_capture_and_ends_its_grants() {
    type End = fn(&mut Pair);
    let ends: [(&str, End); 6] = [
        ("the viewer closes", |pair| {
            pair.viewer.stop(pair.now, Reason::UserStopped);
            pair.exchange();
        }),
        ("the viewer goes silent", |pair| {
            pair.now += HOST_CONSENT_FAIL;
            pair.host.on_timer(pair.now);
        }),
        ("the session ends", |pair| pair.host.end_session(pair.now)),
        ("the encoder fails", |pair| {
            pair.host.encoder_failed(pair.now)
        }),
        ("a newer offer", |pair| {
            pair.now += OFFER_SPACING_V2;
            let offer = ViewerEngine::standalone(false, false)
                .offer_standalone(pair.now, BINDING, DATAGRAM_DEFAULT)
                .expect("offer");
            let _ = pair.host.control(pair.now, &offer, &pair.interfaces);
        }),
        ("the viewer's input lane failed", |pair| {
            let offer_id = pair.host.attempt().expect("a live attempt").offer_id;
            let mut failed = DmState {
                offer_id,
                state: ViewerState::Failed,
                reason: Reason::InputStalled,
            }
            .encode();
            mark_version(DmVersion::V2, &mut failed);
            let _ = pair.host.control(pair.now, &failed, &pair.interfaces);
        }),
    ];
    for (what, end) in ends {
        let mut pair = validated(DmVersion::V2);
        feed(&mut pair);
        feed(&mut pair);
        assert_eq!(
            pair.host.send_grant(pair.now, grant(7, 1)),
            Ok(()),
            "{what}"
        );
        pair.host.out.datagrams.clear();

        end(&mut pair);
        assert_eq!(pair.host.live_serial(), None, "{what}");
        let stops = actions(&mut pair.host)
            .into_iter()
            .filter(|action| *action == HostAction::StopCapture)
            .count();
        assert_eq!(stops, 1, "{what}");
        pair.host.out.datagrams.clear();
        assert_eq!(
            pair.host.send_grant(pair.now, grant(8, 1)),
            Err(GrantError::NoAttempt),
            "{what}"
        );
        assert!(pair.host.out.datagrams.is_empty(), "{what}");
    }
}

/// The host's latency line says which class of address its newest validated attempt used and how many times
/// the viewer moved on from an attempt (the standalone Direct session design, "Observability"). The viewer
/// moves with `superseded`; a viewer that stops for its user, and a host that replaces an attempt, are no
/// upgrade.
#[test]
fn the_host_counts_the_class_of_the_validated_address_and_the_viewers_upgrades() {
    let mut pair = validated(DmVersion::V2);
    let stats = pair.host.stats(pair.now);
    assert_eq!(
        (stats.path_class, stats.upgrades),
        (PathClass::Wired.code(), 0)
    );

    pair.viewer.stop(pair.now, Reason::UserStopped);
    pair.exchange();
    assert_eq!(pair.host.live_serial(), None);
    let stats = pair.host.stats(pair.now);
    assert_eq!(stats.upgrades, 0, "the user stopped");
    assert_eq!(
        stats.path_class,
        PathClass::Wired.code(),
        "the class of the last validated attempt stays"
    );

    let mut pair = validated(DmVersion::V2);
    pair.viewer.stop(pair.now, Reason::Superseded);
    pair.exchange();
    assert_eq!(pair.host.live_serial(), None);
    assert_eq!(pair.host.stats(pair.now).upgrades, 1, "the viewer moved");

    // The viewer's state message can come first, and its CLOSE can be lost: the move counts
    // all the same, and once.
    let mut pair = validated(DmVersion::V2);
    let offer_id = pair.host.attempt().expect("a live attempt").offer_id;
    let mut stopped = DmState {
        offer_id,
        state: ViewerState::Stopped,
        reason: Reason::Superseded,
    }
    .encode();
    mark_version(DmVersion::V2, &mut stopped);
    let _ = pair.host.control(pair.now, &stopped, &pair.interfaces);
    assert_eq!(pair.host.live_serial(), None);
    assert_eq!(
        pair.host.stats(pair.now).upgrades,
        1,
        "the viewer moved, by its state message"
    );
    pair.viewer.stop(pair.now, Reason::Superseded);
    pair.exchange();
    assert_eq!(
        pair.host.stats(pair.now).upgrades,
        1,
        "its CLOSE after that is not a second move"
    );

    let mut pair = validated(DmVersion::V2);
    pair.now += OFFER_SPACING_V2;
    let offer = ViewerEngine::standalone(false, false)
        .offer_standalone(pair.now, BINDING, DATAGRAM_DEFAULT)
        .expect("offer");
    let _ = pair.host.control(pair.now, &offer, &pair.interfaces);
    assert_eq!(
        pair.host.stats(pair.now).upgrades,
        0,
        "the host replaced it"
    );
}

/// "At every attempt end the host revokes the lease", held at the controller: an epoch that an ended attempt
/// was granted is never granted to a later one, so a host loop that did not revoke sends nothing until its
/// `Controller` has moved on. An epoch that never left the host stays good.
#[test]
fn a_later_attempt_takes_no_grant_of_an_epoch_an_ended_attempt_was_granted() {
    let mut first = validated(DmVersion::V2);
    feed(&mut first);
    sent(&mut first, grant(7, 1));
    first.viewer.stop(first.now, Reason::UserStopped);
    first.exchange();
    assert_eq!(first.host.live_serial(), None);

    let later = first.now + OFFER_SPACING;
    let mut second = Pair::start(DmVersion::V2, first.host, later);
    second.validate();
    actions(&mut second.host);
    feed(&mut second);
    feed(&mut second);
    for (epoch, token) in [(7, 2), (6, 1)] {
        assert_eq!(
            second.host.send_grant(second.now, grant(epoch, token)),
            Err(GrantError::EpochEnded),
            "epoch {epoch}"
        );
    }
    assert!(second.host.out.datagrams.is_empty());
    let datagram = sent(&mut second, grant(8, 1));
    second.give_viewer(&datagram);
    assert_eq!(second.viewer.take_grant(), Some(grant(8, 1)));

    // The second attempt ends having been granted epoch 8 only: a third takes 9, and not 8.
    second.viewer.stop(second.now, Reason::UserStopped);
    second.exchange();
    let mut third = Pair::start(DmVersion::V2, second.host, second.now + OFFER_SPACING);
    third.validate();
    feed(&mut third);
    assert_eq!(
        third.host.send_grant(third.now, grant(8, 2)),
        Err(GrantError::EpochEnded)
    );
    sent(&mut third, grant(9, 1));
}

/// A version 2 world whose attempt presents with its input lane ready.
fn presenting() -> World {
    let mut world = world(&three());
    world.offer_standalone(BINDING, DATAGRAM_LAN);
    let presented = world.run_while(3 * SECOND, |world| {
        world.state() == State::Presenting && world.host.is_presenting()
    });
    assert!(presented, "{:?} {:?}", world.state(), world.viewer.reason);
    world
}

fn key_packet(fill: u8) -> Vec<u8> {
    crate::rdxi::packet(6, fill)
}

fn input_events(world: &World, detail: u32) -> usize {
    world
        .events
        .iter()
        .filter(|(_, kind, what)| *kind == EVENT_INPUT && *what == detail)
        .count()
}

/// What a version 2 attempt looks like once its one lane has failed and the time of a re-arm has passed: both
/// ends are done with it, nothing was fenced or switched, nothing is kept for a replay, and nothing armed the
/// lane again.
fn assert_the_attempt_ended_with_its_lane(world: &mut World, reason: Reason) {
    assert_eq!(world.state(), State::Failed);
    assert_eq!(world.viewer.reason, reason);
    let inputs = |world: &World| {
        let sent = world.viewer_sent.iter();
        sent.filter(|(_, kind)| *kind == wire::INPUT).count()
    };
    let before = inputs(world);
    world.run_for(INPUT_REARM_DELAY + SECOND);
    assert_eq!(inputs(world), before, "no INPUT after the failure");
    assert_eq!(world.state(), State::Failed);

    assert_eq!(
        world.host.live_serial(),
        None,
        "the host's attempt ended too"
    );
    let stats = world.host.stats(world.now);
    assert_eq!((stats.failures, stats.input_lane_offs), (1, 0));
    assert_eq!(world.action_count(&HostAction::StopCapture), 1);
    assert_eq!(input_events(world, INPUT_FAILED), 1);
    assert_eq!(input_events(world, INPUT_FENCED), 0, "no fence");
    let lane_states = world
        .host_states()
        .into_iter()
        .filter(|(_, state, ..)| matches!(state, 3 | 4))
        .count();
    assert_eq!(lane_states, 0, "the host switched and re-armed no lane");
    assert_eq!(
        world.viewer.take_unacked_input(),
        Err(ApiError::InvalidState),
        "nothing is kept for a replay"
    );
}

/// "Input in v2 has one lane, with no switch, fence or re-arm: a lane failure ends the attempt", with the
/// reasons §3.7 names. A stalled lane (no acknowledgement progress for INPUT_LANE_FAIL while an item is
/// outstanding) and an overflowing one each fail the whole attempt.
///
/// An idle lane is not a stalled one: a viewer sends nothing while it holds no grant or its view has no
/// focus, and the first item after that must not find the time since the last acknowledgement already over.
#[test]
fn a_lane_failure_ends_a_version_2_attempt_and_an_idle_lane_is_no_failure() {
    let mut stalled = presenting();
    stalled.run_for(3 * SECOND);
    let now = stalled.now;
    stalled
        .viewer
        .send_input(now, &key_packet(1))
        .expect("input on a ready lane");
    stalled.run_for(100 * MS);
    assert_eq!(stalled.state(), State::Presenting);
    assert_eq!(input_events(&stalled, INPUT_FAILED), 0, "idle, not stalled");
    assert_eq!(stalled.sink.forwarded.lock().expect("sink").len(), 1);
    assert_eq!(stalled.viewer.lane().acked, 1);

    stalled.run_for(2 * SECOND);
    stalled.h2v.black_hole = Some(Box::new(|bytes| bytes[1] == wire::HOST_ACK));
    let now = stalled.now;
    stalled
        .viewer
        .send_input(now, &key_packet(2))
        .expect("input on a ready lane");
    stalled.run_for(INPUT_LANE_FAIL - 100 * MS);
    assert_eq!(stalled.state(), State::Presenting);
    stalled.run_for(200 * MS);
    assert_the_attempt_ended_with_its_lane(&mut stalled, Reason::InputStalled);

    let mut full = presenting();
    // The host's sink takes nothing, so nothing is acknowledged.
    *full.sink.limit.lock().expect("limit") = Some(0);
    let now = full.now;
    for index in 0..INPUT_OUTSTANDING + INPUT_WAITING {
        full.viewer
            .send_input(now, &key_packet(index as u8))
            .expect("the lane holds 16 sent and 64 waiting");
    }
    assert_eq!(
        full.viewer.send_input(now, &key_packet(0xff)),
        Err(ApiError::Limit)
    );
    full.drain();
    assert_the_attempt_ended_with_its_lane(&mut full, Reason::InputLimit);
}

/// Version 2 has no lane states. A host told that the viewer's lane is off ends the attempt with that reason
/// and switches nothing; a viewer told the same fails its attempt and fences nothing.
#[test]
fn a_version_2_end_takes_no_lane_switch_from_its_peer() {
    let mut world = presenting();
    let offer_id = world.host.attempt().expect("a live attempt").offer_id;
    let mut lane_off = DmState {
        offer_id,
        state: ViewerState::InputLaneOff,
        reason: Reason::InputStalled,
    }
    .encode();
    mark_version(DmVersion::V2, &mut lane_off);
    let now = world.now;
    let _ = world.host.control(now, &lane_off, &world.interfaces);
    assert_eq!(world.host.live_serial(), None);
    world.drain();
    let states = world.host_states();
    let (_, state, reason, _) = *states.last().expect("a DM_HOST_STATE");
    assert_eq!((state, reason), (2, Reason::InputStalled.code()), "stopped");
    assert!(states.iter().all(|(_, state, ..)| !matches!(state, 3 | 4)));
    assert_eq!(world.host.stats(now).input_lane_offs, 0);

    let mut world = presenting();
    let mut lane_off = DmHostState {
        offer_id: world.host.attempt().expect("a live attempt").offer_id,
        state: HostState::InputLaneOff,
        reason: Reason::InputStalled,
        input_last_order: 0,
    }
    .encode();
    mark_version(DmVersion::V2, &mut lane_off);
    let now = world.now;
    world.viewer.control(now, &lane_off).expect("a DM message");
    assert_eq!(world.state(), State::Failed);
    assert_eq!(world.viewer.reason, Reason::InvalidAnswer);
    world.drain();
    assert_eq!(input_events(&world, INPUT_FENCED), 0);
    assert_eq!(
        world.viewer.take_unacked_input(),
        Err(ApiError::InvalidState)
    );
}

/// How many datagrams of `packet_type` the list holds from `since` on.
fn count_since<T>(sent: &[T], since: i64, of: impl Fn(&T) -> (i64, u8), packet_type: u8) -> usize {
    sent.iter()
        .map(of)
        .filter(|(at, kind)| *at >= since && *kind == packet_type)
        .count()
}

/// The reply budget on a still screen. The host then encodes one frame a second (§8.3) and a viewer that
/// holds no lease sends no input, so all that arrives is PINGs, each answered by a PONG of its own size, and
/// the viewer's FEEDBACK. With one FEEDBACK per frame that was room for about one GRANT a second, so one lost
/// GRANT cost the viewer its lease of 1500 ms. A version 2 viewer therefore repeats its FEEDBACK while it
/// presents, as often as the host grants, and every grant then has its room: none is held back, and the
/// viewer never waits two grant intervals for one. The grants take nothing the attempt needs to live: it
/// goes on presenting, and every PING still has its PONG.
#[test]
fn a_still_screen_leaves_room_for_every_grant() {
    let mut world = presenting();
    world.encoder.frame_interval = SECOND;
    world.run_for(2 * SECOND);
    let started = world.now;
    let (mut arrivals, mut refused) = (vec![started], 0);
    for token in 1..=80 {
        let now = world.now;
        match world.host.send_grant(now, grant(7, token)) {
            Ok(()) => {}
            Err(GrantError::OverBudget) => refused += 1,
            Err(other) => panic!("{other:?}"),
        }
        world.run_for(250 * MS);
        if world.viewer.take_grant().is_some() {
            arrivals.push(world.now);
        }
    }
    arrivals.push(world.now);
    assert_eq!(
        world.state(),
        State::Presenting,
        "{:?}",
        world.viewer.reason
    );
    let longest = arrivals.windows(2).map(|pair| pair[1] - pair[0]).max();
    let pings = count_since(&world.viewer_sent, started, |sent| *sent, wire::PING);
    let pongs = count_since(&world.host_sent, started, |sent| (sent.0, sent.2), PONG);
    let feedbacks = count_since(&world.viewer_sent, started, |sent| *sent, FEEDBACK);
    let taken = arrivals.len() - 2;
    let numbers = format!(
        "of 80 grants in 20 s: {refused} held back, {taken} taken, longest wait {longest:?} us; \
         {feedbacks} FEEDBACKs, {pongs} PONGs for {pings} PINGs"
    );
    assert_eq!(refused, 0, "{numbers}");
    assert!(taken >= 79, "{numbers}");
    assert!(longest <= Some(500 * MS), "{numbers}");
    assert!(pongs + 1 >= pings, "{numbers}");
}

/// A version 1 viewer repeats nothing: its grants ride its WebRTC data channel, and what it sends is what
/// hosts in use were measured with.
#[test]
fn a_version_1_viewer_sends_one_feedback_for_each_frame_of_a_still_screen() {
    let mut still = World::clean(7);
    still.offer();
    let presented = still.run_while(3 * SECOND, |world| world.state() == State::Presenting);
    assert!(presented, "{:?}", still.viewer.reason);
    still.encoder.frame_interval = SECOND;
    still.run_for(2 * SECOND);
    let started = still.now;
    still.run_for(4 * SECOND);
    let feedbacks = count_since(&still.viewer_sent, started, |sent| *sent, FEEDBACK);
    assert!(
        feedbacks <= 5,
        "{feedbacks} FEEDBACKs in 4 s of one frame a second"
    );
}

/// How often the host lowered its bitrate target after `since`.
fn decreases_since(world: &World, since: i64) -> usize {
    let targets: Vec<(i64, u32)> = world
        .actions
        .iter()
        .filter_map(|(at, action)| match action {
            HostAction::SetBitrate { bps, .. } => Some((*at, *bps)),
            _ => None,
        })
        .collect();
    targets
        .windows(2)
        .filter(|pair| pair[1].0 > since && pair[1].1 < pair[0].1)
        .count()
}

/// The path's delay rises by 30 ms while the screen is busy, and the screen stays busy for `busy` more. The
/// host answers the rise by lowering its target, the first time about 200 ms after it.
fn delayed(mut world: World, busy: i64) -> World {
    world.run_for(3 * SECOND);
    world.h2v.impairment.delay_us += 30 * MS;
    world.run_for(busy);
    assert_eq!(decreases_since(&world, world.now - busy), 1);
    world
}

/// A delay sample is answered once (§7.7). A version 2 viewer repeats its FEEDBACK on a still screen, and a
/// repeat brings no new delay sample: the overuse that the last samples of a busy screen showed must not
/// lower the target again with every repeat, or a screen that goes still on a path that just slowed would
/// come back at about half its rate.
#[test]
fn a_repeated_feedback_lowers_the_bitrate_for_no_delay_sample_twice() {
    let mut world = delayed(presenting(), 230 * MS);
    world.encoder.frame_interval = SECOND;
    let still = world.now;
    world.run_for(900 * MS);
    let repeats = count_since(&world.viewer_sent, still + 100 * MS, |sent| *sent, FEEDBACK);
    let decreases = decreases_since(&world, still);
    assert!(repeats >= 2, "{repeats} repeated FEEDBACKs");
    // One more for the samples of the frames that were under way, and none for a repeat.
    assert!(
        decreases <= 1,
        "{decreases} decreases for {repeats} repeats"
    );
}

/// A version 1 viewer sends one FEEDBACK per frame, each with a delay sample of its own, so a host goes on
/// answering a delay that stays as it always did: DECREASE_SPACING after the first time, again.
#[test]
fn a_version_1_host_lowers_its_bitrate_again_while_the_delay_stays() {
    let mut busy = World::clean(7);
    busy.offer();
    let presented = busy.run_while(3 * SECOND, |world| world.state() == State::Presenting);
    assert!(presented, "{:?}", busy.viewer.reason);
    let mut busy = delayed(busy, 230 * MS);
    busy.run_for(200 * MS);
    assert_eq!(decreases_since(&busy, busy.now - 430 * MS), 2);
}

/// The longest time between two neighbours of `times`.
fn longest_gap(times: &[i64]) -> i64 {
    let gaps = times.windows(2).map(|pair| pair[1] - pair[0]);
    gaps.max().unwrap_or(0)
}

/// When the host sent each datagram of `packet_type` from `since` on, with `since` and `until` at its ends.
fn sent_times(world: &World, since: i64, until: i64, packet_type: u8) -> Vec<i64> {
    let sent = world.host_sent.iter();
    let kept = sent.filter(|sent| sent.0 >= since && sent.2 == packet_type);
    let mut times = vec![since];
    times.extend(kept.map(|sent| sent.0));
    times.push(until);
    times
}

/// The still screen again, now with a lease the viewer HOLDS: it sends a heartbeat every 250 ms for as long
/// as its newest grant has not run out, each is answered by a HOST_ACK, and the host offers a grant every
/// 250 ms. PONG, HOST_ACK and GRANT then draw on one budget, the bytes of the last second, and a GRANT that
/// went out on the room an older FEEDBACK left can stand in the way of a later PONG or HOST_ACK.
///
/// What the rule must leave whole: the lease is never left to run out (a grant within every 1500 ms), the
/// viewer never waits VIEWER_SILENCE_FAIL for a PONG, and the lane's heartbeats are acknowledged, so the
/// attempt goes on presenting for the whole half minute. The numbers are printed for the record.
#[test]
fn a_still_screen_with_a_held_lease_keeps_the_lease_its_pongs_and_its_lane() {
    const LEASE: i64 = 1500 * MS;
    let mut world = presenting();
    world.encoder.frame_interval = SECOND;
    world.run_for(2 * SECOND);
    let started = world.now;
    let (mut sent, mut refused, mut heartbeats) = (0, 0, 0);
    let (mut arrivals, mut lease_until) = (vec![started], None::<i64>);
    for token in 1..=120 {
        let now = world.now;
        match world.host.send_grant(now, grant(7, token)) {
            Ok(()) => sent += 1,
            Err(GrantError::OverBudget) => refused += 1,
            Err(other) => panic!("{other:?}"),
        }
        if lease_until.is_some_and(|until| now < until) {
            let heartbeat = crate::rdxi::packet(2, token as u8);
            world.viewer.send_input(now, &heartbeat).expect("a lane");
            heartbeats += 1;
        }
        world.run_for(250 * MS);
        if world.viewer.take_grant().is_some() {
            arrivals.push(world.now);
            lease_until = Some(world.now + LEASE);
        }
    }
    let ended = world.now;
    arrivals.push(ended);
    let pings = count_since(&world.viewer_sent, started, |sent| *sent, wire::PING);
    let pongs = sent_times(&world, started, ended, PONG);
    let acks = sent_times(&world, started, ended, wire::HOST_ACK);
    let (grant_gap, pong_gap) = (longest_gap(&arrivals), longest_gap(&pongs));
    println!(
        "held lease, 30 s still: grants sent {sent} refused {refused}, longest grant gap {} ms; \
         PINGs {pings} PONGs {}, longest PONG gap {} ms; heartbeats {heartbeats} HOST_ACKs {}",
        grant_gap / MS,
        pongs.len() - 2,
        pong_gap / MS,
        acks.len() - 2,
    );
    assert_eq!(
        world.state(),
        State::Presenting,
        "{:?}",
        world.viewer.reason
    );
    assert!(grant_gap <= LEASE, "the lease ran out: {grant_gap}");
    assert!(pong_gap < VIEWER_SILENCE_FAIL, "{pong_gap}");
    assert!(heartbeats >= 100, "the viewer held its lease: {heartbeats}");
    assert_eq!(input_events(&world, INPUT_FAILED), 0);
}
