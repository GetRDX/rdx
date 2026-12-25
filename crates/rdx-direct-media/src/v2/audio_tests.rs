//! AUDIO of Direct version 2 on the fake clock (the Direct audio design, §4.1-4.5, §8 rows "Only to the validated
//! source" and "Fail closed", and its test rows "AUDIO admission on the wire" and "Audio never waits for video").
//! Most tests carry each datagram themselves, so that they can keep, replay and alter them; the last runs both
//! engines over the simulator's links with a key frame paced at the floor.
//!
//! An AUDIO body is opaque to this crate: the bodies here are bytes of the lengths the packet table allows.

use super::grant_tests::{actions, feed, grant};
use super::sim_tests::{new_host, viewer_source, Pair};
use super::testkit::{entry, wired, world, BINDING};
use crate::consts::*;
use crate::host::engine::{HostEngine, Outgoing};
use crate::host::AudioSendError;
use crate::reason::Reason;
use crate::sim::link::{Impairment, Link};
use crate::sim::world::{viewer_address, World};
use crate::v2::{DmVersion, PathClass, AUDIO_PACKET_MAX_LEN, AUDIO_PACKET_MIN_LEN};
use crate::viewer::engine::{ApiError, State, ViewerEngine};
use crate::wire::{AUDIO, CHALLENGE, VIDEO};

/// The body of a 368-byte AUDIO, a full frame with its redundant one (§4.4).
const BODY_LEN: usize = 340;

fn body(fill: u8, length: usize) -> Vec<u8> {
    vec![fill; length]
}

/// A host whose session settled `audio`.
fn audio_host(version: DmVersion) -> HostEngine {
    let mut host = new_host(version);
    host.enable_audio();
    host
}

fn enable(viewer: &mut ViewerEngine) {
    viewer.enable_audio().expect("audio before the offer");
}

/// A version 2 pair whose ends both settled `audio`, after its handshake, with the host's actions of it taken.
fn audio_pair() -> Pair {
    let mut pair = Pair::start_with(DmVersion::V2, audio_host(DmVersion::V2), 2 * SECOND, enable);
    pair.validate();
    actions(&mut pair.host);
    pair
}

/// The host seals one AUDIO for the attempt it names; the caller sends it, so nothing is queued.
fn seal(pair: &mut Pair, body: &[u8]) -> Outgoing {
    let serial = pair
        .host
        .audio_attempt(pair.now)
        .expect("an attempt that takes audio");
    let outgoing = pair
        .host
        .send_audio(pair.now, serial, body)
        .expect("an AUDIO sealed");
    assert!(pair.host.out.datagrams.is_empty(), "never queued");
    outgoing
}

/// Why the host sealed nothing for attempt `serial`.
fn refused(pair: &mut Pair, serial: u64, body: &[u8]) -> AudioSendError {
    let refusal = pair.host.send_audio(pair.now, serial, body).err();
    assert!(pair.host.out.datagrams.is_empty());
    refusal.expect("refused")
}

/// The AUDIO bodies the viewer opened since the last call.
fn heard(pair: &mut Pair) -> Vec<Vec<u8>> {
    std::mem::take(&mut pair.viewer.out.audio)
        .into_iter()
        .map(|(_, body)| body)
        .collect()
}

fn packet_number(datagram: &[u8]) -> u64 {
    let mut bytes = [0u8; 8];
    bytes[2..].copy_from_slice(&datagram[6..12]);
    u64::from_be_bytes(bytes)
}

/// "Fail closed": where either end did not settle `audio`, no AUDIO is sealed or opened. A viewer that did not
/// drops one before the open like any type it does not know, also when it is sealed with the attempt's own
/// keys; a host that did not seals none and names no attempt for it; version 1 has no AUDIO at all. A viewer
/// settles it once, before its offer.
#[test]
fn where_an_end_did_not_settle_audio_none_is_sealed_or_opened() {
    let mut pair = Pair::start(DmVersion::V2, audio_host(DmVersion::V2), 2 * SECOND);
    pair.validate();
    let packet = seal(&mut pair, &body(1, BODY_LEN)).bytes;
    let before = pair.digest();
    assert!(pair.give_viewer(&packet).is_empty());
    assert_eq!(pair.digest(), before, "dropped before the open");
    assert!(heard(&mut pair).is_empty());
    assert_eq!(pair.viewer.counters.audio_packets, 0);

    let mut pair = Pair::start_with(DmVersion::V2, new_host(DmVersion::V2), 2 * SECOND, enable);
    pair.validate();
    assert_eq!(pair.host.audio_attempt(pair.now), None);
    let serial = pair.serial;
    assert_eq!(
        refused(&mut pair, serial, &body(1, BODY_LEN)),
        AudioSendError::Unsupported
    );
    assert_eq!(
        pair.host.stats(pair.now).audio_dropped,
        0,
        "not the attempt's"
    );

    let mut pair = Pair::start_with(
        DmVersion::V1,
        audio_host(DmVersion::V1),
        2 * SECOND,
        |viewer| assert_eq!(viewer.enable_audio(), Err(ApiError::InvalidState)),
    );
    pair.validate();
    assert_eq!(pair.host.audio_attempt(pair.now), None);
    let serial = pair.serial;
    assert_eq!(
        refused(&mut pair, serial, &body(1, BODY_LEN)),
        AudioSendError::Unsupported
    );
    let attempt = pair.host.attempt().expect("a live attempt");
    let packet = attempt
        .seal_as_host(AUDIO, &body(1, BODY_LEN), BODY_LEN)
        .expect("sealed with the attempt's keys");
    let before = pair.digest();
    assert!(pair.give_viewer(&packet).is_empty());
    assert_eq!(pair.digest(), before, "a version 1 viewer");

    let mut viewer = ViewerEngine::standalone(false, false);
    assert_eq!(viewer.enable_audio(), Ok(()));
    assert_eq!(viewer.enable_audio(), Err(ApiError::InvalidState), "twice");
    let mut pair = Pair::start(DmVersion::V2, audio_host(DmVersion::V2), 2 * SECOND);
    assert_eq!(
        pair.viewer.enable_audio(),
        Err(ApiError::InvalidState),
        "after the offer"
    );
}

/// An AUDIO is opened once and handed over as it was sealed, with no reply: a replay of it is not. Its packet
/// number is the next of the one host to viewer counter, which every other type the host seals draws on too,
/// so no two of the attempt's packets share one (§4.2).
#[test]
fn an_audio_is_opened_once_and_draws_on_the_one_packet_number_counter() {
    let mut pair = audio_pair();
    feed(&mut pair);
    assert_eq!(pair.host.send_grant(pair.now, grant(7, 1)), Ok(()));
    let granted = std::mem::take(&mut pair.host.out.datagrams).remove(0).bytes;
    let bodies: Vec<Vec<u8>> = (0..3).map(|n| body(n, 21 + 399 * n as usize)).collect();
    let packets: Vec<Vec<u8>> = bodies
        .iter()
        .map(|body| seal(&mut pair, body).bytes)
        .collect();
    pair.run(30 * MS);
    let lengths: u64 = packets.iter().map(|packet| packet.len() as u64).sum();
    for packet in &packets {
        assert!(pair.give_viewer(packet).is_empty(), "no reply");
    }
    assert_eq!(heard(&mut pair), bodies);
    assert_eq!(pair.viewer.counters.audio_packets, 3);
    assert_eq!(pair.viewer.counters.audio_bytes, lengths);
    assert_eq!(pair.viewer.state, State::Active);

    let before = pair.digest();
    assert!(pair.give_viewer(&packets[1]).is_empty());
    assert_eq!(pair.digest(), before, "a replay");
    assert!(heard(&mut pair).is_empty());

    let mut numbers: Vec<u64> = pair
        .sent
        .iter()
        .filter(|(from_viewer, _)| !from_viewer)
        .map(|(_, datagram)| packet_number(datagram))
        .chain(packets.iter().map(|packet| packet_number(packet)))
        .chain([packet_number(&granted)])
        .collect();
    let count = numbers.len();
    numbers.sort_unstable();
    numbers.dedup();
    assert_eq!(numbers.len(), count, "no packet number twice");
    assert!(packets
        .windows(2)
        .all(|two| packet_number(&two[1]) == packet_number(&two[0]) + 1));
    let stats = pair.host.stats(pair.now);
    assert_eq!(
        (stats.audio_sent, stats.audio_bytes, stats.audio_dropped),
        (3, lengths, 0)
    );
}

/// "Only to the validated source": the host seals AUDIO for the validated address of the live attempt alone,
/// from the attempt's listener and at once, never to a source that is only being challenged; before
/// validation, and for an attempt it does not name, it seals none and counts each refusal.
#[test]
fn the_host_seals_audio_only_for_the_validated_source_of_the_live_attempt() {
    let mut pair = Pair::start_with(DmVersion::V2, audio_host(DmVersion::V2), 2 * SECOND, enable);
    let serial = pair.serial;
    assert_eq!(pair.host.audio_attempt(pair.now), None);
    let audio = body(1, BODY_LEN);
    assert_eq!(
        refused(&mut pair, serial, &audio),
        AudioSendError::NoAttempt,
        "accepted, and no HELLO yet"
    );
    let hello = pair.viewer_out();
    let challenge = pair.give_host(&hello[0]);
    assert_eq!(challenge[0][1], CHALLENGE);
    assert_eq!(pair.host.audio_attempt(pair.now), None);
    assert_eq!(
        refused(&mut pair, serial, &audio),
        AudioSendError::NoAttempt,
        "challenged, and not validated"
    );
    pair.waiting = pair.give_viewer(&challenge[0]);
    pair.validate();
    actions(&mut pair.host);
    assert_eq!(pair.host.audio_attempt(pair.now), Some(serial));
    assert_eq!(
        refused(&mut pair, serial + 1, &audio),
        AudioSendError::Stale,
        "an attempt it does not name"
    );

    // Another source sends with the attempt's keys (a viewer that rebound, §6.3): it is challenged, and is
    // not where audio goes.
    let mut ping = pair.next_ping();
    let elsewhere = viewer_address(50_001);
    let now = pair.now;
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
    assert_eq!(challenges[0].destination, elsewhere);

    let outgoing = seal(&mut pair, &audio);
    assert_eq!(outgoing.destination, viewer_source());
    assert_eq!(outgoing.local, Some(wired()), "from the attempt's listener");
    assert_eq!(outgoing.serial, serial);
    assert_eq!(outgoing.not_before, pair.now, "at once");
    assert_eq!(outgoing.bytes.len(), OVERHEAD + BODY_LEN);
    assert_eq!(
        (outgoing.bytes[0], outgoing.bytes[1]),
        (crate::v2::VFLAGS_V2, crate::v2::PACKET_AUDIO)
    );
    pair.give_viewer(&outgoing.bytes);
    assert_eq!(heard(&mut pair), vec![audio]);
    let stats = pair.host.stats(pair.now);
    assert_eq!((stats.audio_sent, stats.audio_dropped), (1, 3));
}

/// No AUDIO while the attempt is consent-paused (§6.4): from HOST_CONSENT_PAUSE without an authenticated packet
/// from the validated address, whether or not the host's timer has marked the pause yet, until the next one.
#[test]
fn the_host_seals_no_audio_while_consent_paused() {
    let mut pair = audio_pair();
    let serial = pair.serial;
    feed(&mut pair);
    let heard_at = pair.now;
    let audio = body(1, BODY_LEN);

    pair.now = heard_at + HOST_CONSENT_PAUSE - 1;
    seal(&mut pair, &audio);

    pair.now = heard_at + HOST_CONSENT_PAUSE;
    assert_eq!(pair.host.audio_attempt(pair.now), None);
    assert_eq!(
        refused(&mut pair, serial, &audio),
        AudioSendError::Paused,
        "before the timer ran"
    );
    pair.host.on_timer(pair.now);
    assert!(pair.host.attempt().expect("a live attempt").paused);
    assert_eq!(refused(&mut pair, serial, &audio), AudioSendError::Paused);
    pair.host.out.datagrams.clear();

    feed(&mut pair);
    assert_eq!(pair.host.audio_attempt(pair.now), Some(serial));
    seal(&mut pair, &audio);
}

/// Every end of an attempt ends its audio: the host names no attempt for it and refuses the ended one as
/// stale. A later attempt of the session has its own id and keys, so an AUDIO of the ended one, replayed to
/// it, is not opened.
#[test]
fn every_end_of_an_attempt_ends_its_audio_and_a_later_attempt_opens_none_of_it() {
    type End = fn(&mut Pair);
    let ends: [(&str, End); 5] = [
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
    ];
    for (what, end) in ends {
        let mut pair = audio_pair();
        let serial = pair.serial;
        seal(&mut pair, &body(1, BODY_LEN));
        end(&mut pair);
        assert_ne!(pair.host.live_serial(), Some(serial), "{what}");
        assert_eq!(pair.host.audio_attempt(pair.now), None, "{what}");
        pair.host.out.datagrams.clear();
        assert_eq!(
            refused(&mut pair, serial, &body(2, BODY_LEN)),
            AudioSendError::Stale,
            "{what}"
        );
    }

    let mut first = audio_pair();
    let old = seal(&mut first, &body(1, BODY_LEN));
    first.viewer.stop(first.now, Reason::UserStopped);
    first.exchange();
    let later = first.now + OFFER_SPACING;
    let mut second = Pair::start_with(DmVersion::V2, first.host, later, enable);
    second.validate();
    assert_ne!(second.serial, old.serial);
    assert_eq!(second.host.audio_attempt(second.now), Some(second.serial));
    assert_eq!(
        refused(&mut second, old.serial, &body(2, BODY_LEN)),
        AudioSendError::Stale
    );
    let before = second.digest();
    assert!(second.give_viewer(&old.bytes).is_empty());
    assert_eq!(second.digest(), before, "an ended attempt's AUDIO");
    assert!(heard(&mut second).is_empty());
    let new = seal(&mut second, &body(3, BODY_LEN));
    second.give_viewer(&new.bytes);
    assert_eq!(heard(&mut second), vec![body(3, BODY_LEN)]);
}

/// The packet table's lengths (§4.1, §5.4 check 5): the host seals bodies of 21 to 820 bytes, packets of 49 to
/// 848, and refuses every other length before it takes a packet number; a viewer drops a packet outside 49 to
/// 848 before the open, also when it is sealed with the attempt's keys and fits the datagram.
#[test]
fn audio_outside_the_packet_tables_lengths_is_neither_sealed_nor_opened() {
    let mut pair = audio_pair();
    let serial = pair.serial;
    for length in [0, 1, 20, 821, 1200] {
        assert_eq!(
            refused(&mut pair, serial, &body(1, length)),
            AudioSendError::Malformed,
            "{length}"
        );
    }
    let shortest = seal(&mut pair, &body(1, 21)).bytes;
    assert_eq!(shortest.len(), AUDIO_PACKET_MIN_LEN);
    for length in [20, 821] {
        refused(&mut pair, serial, &body(1, length));
    }
    let longest = seal(&mut pair, &body(2, 820)).bytes;
    assert_eq!(longest.len(), AUDIO_PACKET_MAX_LEN);
    assert_eq!(
        packet_number(&longest),
        packet_number(&shortest) + 1,
        "a refused body takes no packet number"
    );
    assert_eq!(pair.host.stats(pair.now).audio_dropped, 0);

    let attempt = pair.host.attempt().expect("a live attempt");
    let outside: Vec<Vec<u8>> = [20, 821]
        .into_iter()
        .map(|length| {
            attempt
                .seal_as_host(AUDIO, &body(3, length), length)
                .expect("sealed with the attempt's keys")
        })
        .collect();
    assert_eq!(
        (outside[0].len(), outside[1].len()),
        (AUDIO_PACKET_MIN_LEN - 1, AUDIO_PACKET_MAX_LEN + 1)
    );
    for packet in &outside {
        let before = pair.digest();
        assert!(pair.give_viewer(packet).is_empty());
        assert_eq!(pair.digest(), before, "{}", packet.len());
    }
    for packet in [&shortest, &longest] {
        pair.give_viewer(packet);
    }
    assert_eq!(heard(&mut pair), vec![body(1, 21), body(2, 820)]);
    assert_eq!(pair.viewer.state, State::Active);
}

/// A viewer that only hears AUDIO for a second: its PINGs reach the host, which stays in consent and seals an
/// AUDIO every 10 ms, and the host's PONGs are lost unless `pongs_arrive`. What the viewer opened, and the pair.
fn heard_for_a_second(pongs_arrive: bool) -> (Pair, usize) {
    let mut pair = audio_pair();
    let mut to_host = Vec::new();
    let mut opened = 0;
    for step in 0..1000 {
        pair.now += MS;
        pair.viewer.on_timer(pair.now);
        to_host.extend(pair.viewer_out());
        let mut to_viewer = Vec::new();
        for datagram in std::mem::take(&mut to_host) {
            to_viewer.extend(pair.give_host(&datagram));
        }
        pair.host.on_timer(pair.now);
        to_viewer.extend(pair.host.out.datagrams.drain(..).map(|out| out.bytes));
        if !pongs_arrive {
            to_viewer.clear();
        }
        if step % 10 == 0 {
            if let Some(serial) = pair.host.audio_attempt(pair.now) {
                let sealed = pair.host.send_audio(pair.now, serial, &body(1, BODY_LEN));
                to_viewer.push(sealed.expect("an AUDIO sealed").bytes);
            }
        }
        for datagram in to_viewer {
            to_host.extend(pair.give_viewer(&datagram));
        }
        opened += heard(&mut pair).len();
        if pair.viewer.state.is_terminal() {
            break;
        }
    }
    (pair, opened)
}

/// AUDIO is media but no liveness (§4.5, §6.4): only VIDEO and PONG are the full-size traffic that keeps a
/// viewer, so one that hears only AUDIO fails `liveness_timeout` at VIEWER_SILENCE_FAIL, while the same
/// exchange with its PONGs goes on.
#[test]
fn audio_gives_the_viewer_no_liveness() {
    let (pair, opened) = heard_for_a_second(false);
    assert_eq!(pair.viewer.state, State::Failed);
    assert_eq!(pair.viewer.reason, Reason::LivenessTimeout);
    assert!(opened >= 50, "{opened}");
    let started = 2 * SECOND;
    assert!(
        pair.viewer.terminal_us - started <= VIEWER_SILENCE_FAIL + 20 * MS,
        "{}",
        pair.viewer.terminal_us - started
    );

    let (pair, opened) = heard_for_a_second(true);
    assert_eq!(pair.viewer.state, State::Active, "{:?}", pair.viewer.reason);
    assert!(opened >= 90, "{opened}");
}

/// AUDIO is not a reply (§4.5): its bytes leave the reply budget of §6.4, which PONG, HOST_ACK and GRANT draw
/// on, as it was. Fifty full AUDIO, far more than the validated address sent, are sealed, and as many grants
/// fit after them as without them.
#[test]
fn audio_draws_on_no_reply_budget() {
    let grants_that_fit = |audio_before: usize| {
        let mut pair = audio_pair();
        feed(&mut pair);
        for n in 0..audio_before {
            seal(&mut pair, &body(n as u8, 820));
        }
        let mut fits = 0;
        while pair.host.send_grant(pair.now, grant(7, fits + 1)).is_ok() {
            fits += 1;
            assert!(fits < 100);
        }
        fits
    };
    let without = grants_that_fit(0);
    assert!(without >= 1);
    assert_eq!(grants_that_fit(50), without);
}

/// "Audio never waits for video": a key frame of the largest size an attempt admits at its datagram size (about
/// 3.4 MB: a 4 MiB one passes MAX_K shards) is paced near PACE_MIN behind a bottleneck, which takes well
/// over a second. Every AUDIO sent meanwhile leaves the host at its call, in the middle of the frame's shards,
/// and reaches the viewer.
#[test]
fn audio_leaves_at_its_call_while_a_large_key_frame_is_paced_near_the_floor() {
    let mut world = world(&[entry(PathClass::Wired, wired())]);
    // 0.9 of this link is just above PACE_MIN, so the pace settles at the floor without a loss storm.
    let link_bps = 22_300_000;
    let link = Impairment {
        rate_bps: Some(link_bps),
        queue_bytes: (link_bps / 8 / 5) as usize,
        delay_us: 2 * MS,
        ..Impairment::default()
    };
    world.h2v = Link::new(link, 0x2222);
    world.encoder.follows_bitrate = true;
    world.host.enable_audio();
    world.viewer.enable_audio().expect("before the offer");
    world.offer_standalone(BINDING, DATAGRAM_DEFAULT);
    let paced = world.run_while(20 * SECOND, |world| {
        world.state() == State::Presenting
            && world.host.stats(world.now).pace_bps <= PACE_MIN * 5 / 4
    });
    let pace = world.host.stats(world.now).pace_bps;
    assert!(
        paced,
        "{:?} {:?} at {pace}",
        world.state(),
        world.viewer.reason
    );

    world.encoder.follows_bitrate = false;
    world.encoder.key_bytes = 3_400_000;
    world.encoder.force_key = true;
    let admitted = world.admitted.len();
    let heard_before = world.heard_audio.len();
    let mut calls = Vec::new();
    for _ in 0..80 {
        world.run_for(10 * MS);
        calls.push((world.now, world.send_audio(&body(1, BODY_LEN))));
    }
    let (start, ..) = *world.admitted[admitted..]
        .iter()
        .find(|(_, _, key, k, ..)| *key && *k > 2_900)
        .expect("the large key frame was admitted");
    let video = |from: i64, to: i64| -> Vec<(i64, usize)> {
        sent(&world, VIDEO)
            .into_iter()
            .filter(|(at, _)| (from..=to).contains(at))
            .collect()
    };
    let window = start + 50 * MS..=start + 700 * MS;
    let paced_bytes: usize = video(start, *window.end()).iter().map(|(_, len)| len).sum();
    assert!(
        paced_bytes < 2_500_000,
        "still pacing the frame: {paced_bytes}"
    );
    let during: Vec<&(i64, Result<(), AudioSendError>)> =
        calls.iter().filter(|(at, _)| window.contains(at)).collect();
    assert!(during.len() >= 60, "{}", during.len());
    let audio = sent(&world, AUDIO);
    for (at, result) in during {
        assert_eq!(*result, Ok(()), "at {at}");
        assert!(
            audio.iter().any(|(left, _)| left == at),
            "left at its call, {at}"
        );
        assert!(
            !video(at - 10 * MS, at - 1).is_empty(),
            "shards before {at}"
        );
        assert!(!video(at + 1, at + 10 * MS).is_empty(), "shards after {at}");
    }
    world.run_for(SECOND);
    let sent_ok = calls.iter().filter(|(_, result)| result.is_ok()).count();
    assert_eq!(
        world.heard_audio.len() - heard_before,
        sent_ok,
        "all reached the viewer"
    );
}

/// (time, length) of every datagram of `packet_type` the host sent.
fn sent(world: &World, packet_type: u8) -> Vec<(i64, usize)> {
    world
        .host_sent
        .iter()
        .filter(|(_, _, kind, _)| *kind == packet_type)
        .map(|(at, _, _, length)| (*at, *length))
        .collect()
}

/// AUDIO is opened only from ACTIVE on: a viewer still validating drops one before the open, also when it is
/// sealed with the attempt's own keys and given to the attempt's own entry for datagrams, so it changes no state
/// and nothing is handed over.
#[test]
fn a_viewer_still_validating_opens_no_audio() {
    let mut pair = Pair::start_with(DmVersion::V2, audio_host(DmVersion::V2), 2 * SECOND, enable);
    assert_eq!(pair.viewer.state, State::Validating);
    let packet = pair
        .host
        .attempt()
        .expect("a live attempt")
        .seal_as_host(AUDIO, &body(1, BODY_LEN), BODY_LEN)
        .expect("sealed with the attempt's keys");
    let before = pair.digest();
    let mut bytes = packet;
    pair.viewer.on_datagram(pair.now, pair.now, &mut bytes);
    assert_eq!(pair.digest(), before);
    assert!(heard(&mut pair).is_empty());
    assert_eq!(pair.viewer.counters.audio_packets, 0);
}

/// The simulator sends an AUDIO as the runtime does (§4.5): one try that never waits, retried only for a pending
/// ICMP error; a full socket buffer is `WouldBlock` and any other socket error `SendFailed`. What no socket took
/// is counted as dropped, not sent, and never reaches the viewer.
#[test]
fn an_audio_no_socket_took_is_refused_counted_as_dropped_and_never_heard() {
    use crate::net::SendErrorClass::{self, Icmp, Overflow, Temporary};
    use crate::sim::world::Side;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;

    let mut world = world(&[entry(PathClass::Wired, wired())]);
    world.host.enable_audio();
    world.viewer.enable_audio().expect("before the offer");
    world.offer_standalone(BINDING, DATAGRAM_DEFAULT);
    assert!(world.run_while(5 * SECOND, |world| world
        .host
        .audio_attempt(world.now)
        .is_some()));
    let errors: Rc<RefCell<VecDeque<SendErrorClass>>> = Rc::default();
    let pending = errors.clone();
    world.send_errors = Some(Box::new(move |_, side, _| {
        (side == Side::Host)
            .then(|| pending.borrow_mut().pop_front())
            .flatten()
    }));
    let icmp = Icmp {
        is_too_large: false,
    };
    for (refusals, expected) in [
        (vec![], Ok(())),
        (vec![Overflow], Err(AudioSendError::WouldBlock)),
        (vec![Temporary], Err(AudioSendError::SendFailed)),
        (vec![icmp], Ok(())),
        (vec![icmp, icmp], Err(AudioSendError::SendFailed)),
    ] {
        let case = format!("{refusals:?}");
        let stats = world.host.stats(world.now);
        let heard_before = world.heard_audio.len();
        errors.borrow_mut().extend(refusals);
        assert_eq!(world.send_audio(&body(1, BODY_LEN)), expected, "{case}");
        assert!(errors.borrow().is_empty(), "{case}: every try was made");
        world.run_for(50 * MS);
        let after = world.host.stats(world.now);
        let is_sent = u64::from(expected.is_ok());
        assert_eq!(after.audio_sent - stats.audio_sent, is_sent, "{case}");
        assert_eq!(
            after.audio_dropped - stats.audio_dropped,
            1 - is_sent,
            "{case}"
        );
        assert_eq!(
            (world.heard_audio.len() - heard_before) as u64,
            is_sent,
            "{case}"
        );
    }
}
