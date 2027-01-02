//! The viewer's side of "Media path without ICE" on the fake clock (the standalone Direct session design, test
//! rows "Path choice and bounds" and "On-link rule" as far as this crate carries them): which addresses a
//! version 2 endpoint sends to, how often, which one it takes, at what datagram size, and when it moves to a
//! cheaper one. Each host address has its own path in the simulator, which a test delays or blocks.

use std::net::IpAddr;

use super::testkit::{
    all_blocked, entry, sent_to, tailnet, tailnet_six, three, viewer_local, wifi, wifi_two, wired,
    wired_two, world, BINDING,
};
use crate::consts::*;
use crate::net::SendErrorClass;
use crate::reason::Reason;
use crate::sim::world::{Side, World, ROUTED_INTERFACE};
use crate::v2::{paths, PathClass, PathEntry, Via};
use crate::viewer::engine::{ApiError, State, ViewerEngine, EVENT_STATE};
use crate::wire::{CHALLENGE, CHALLENGE_ACK, HELLO};

/// When the viewer last entered `state`.
fn entered(world: &World, state: State) -> i64 {
    world
        .events
        .iter()
        .rev()
        .find(|(_, kind, detail)| *kind == EVENT_STATE && detail & 0xff == state as u32)
        .map(|(at, ..)| *at)
        .unwrap_or_else(|| panic!("the viewer never was {state:?}"))
}

/// The newest list again, with the viewer's owner now saying only `eligible` may be sent to.
fn narrow(world: &mut World, eligible: &[IpAddr]) {
    world
        .eligible
        .retain(|(address, _)| eligible.contains(address));
    let list = world.last_paths.clone().expect("a list");
    world.give_viewer_paths(list);
}

fn presents(world: &mut World) {
    let presented = world.run_while(3 * SECOND, |world| {
        world.state() == State::Presenting && world.host.is_presenting()
    });
    assert!(
        presented,
        "state {:?} reason {:?}",
        world.state(),
        world.viewer.reason
    );
}

/// "Probe": HELLO to each eligible entry every 50 ms, at most 10 to one address and 60 in an attempt, each of
/// its address's size, and to nothing else: no skipped entry and no address outside the list. With no answer
/// from any of them the attempt ends `no_hello` when HANDSHAKE_TIMEOUT is over, and sends nothing after.
#[test]
fn the_handshake_sends_to_eligible_entries_only_and_within_its_bounds() {
    let six = [
        entry(PathClass::Wired, wired()),
        entry(PathClass::Wired, wired_two()),
        entry(PathClass::Wifi, wifi()),
        entry(PathClass::Wifi, wifi_two()),
        entry(PathClass::Tailscale, tailnet()),
        entry(PathClass::Tailscale, tailnet_six()),
    ];
    let skipped = [wired_two(), wifi(), tailnet_six()];
    for skips in [&[][..], &skipped[..]] {
        let mut world = world(&six);
        world.paths = all_blocked(&six);
        let eligible: Vec<IpAddr> = six
            .iter()
            .map(|entry| entry.address)
            .filter(|address| !skips.contains(address))
            .collect();
        narrow(&mut world, &eligible);
        let started = world.now;
        world.offer_standalone(BINDING, DATAGRAM_LAN);
        world.run_for(3 * SECOND);

        assert_eq!(world.state(), State::Failed, "{skips:?}");
        assert_eq!(world.viewer.reason, Reason::NoHello);
        assert_eq!(world.viewer.terminal_us - started, HANDSHAKE_TIMEOUT);
        let every_50_ms: Vec<i64> = (0..i64::from(HELLO_ATTEMPTS))
            .map(|nth| nth * HELLO_INTERVAL)
            .collect();
        for entry in &six {
            let hellos = sent_to(&world, entry.address, HELLO);
            if skips.contains(&entry.address) {
                assert!(hellos.is_empty(), "a skipped entry was sent to");
                continue;
            }
            let times: Vec<i64> = hellos.iter().map(|(at, _)| at - started).collect();
            assert_eq!(times, every_50_ms, "{:?}", entry.class);
            let size = match entry.class {
                PathClass::Tailscale => DATAGRAM_DEFAULT,
                _ => DATAGRAM_LAN,
            };
            assert!(
                hellos.iter().all(|(_, length)| *length == size as usize),
                "{:?}: {hellos:?}",
                entry.class
            );
        }
        let sent = world.viewer_sent_to.len();
        assert_eq!(sent, eligible.len() * usize::from(HELLO_ATTEMPTS));
        assert!(sent <= HELLOS_PER_ATTEMPT as usize);
        assert!(
            world
                .viewer_sent_to
                .iter()
                .all(|(_, to, kind, _)| *kind == HELLO && eligible.contains(to)),
            "only HELLOs, and only to eligible entries of the list"
        );
        assert!(world.host_sent.is_empty());
    }
}

/// §5.16 on a probe socket: a router below the address's datagram size answers each HELLO with a fragmentation
/// needed. The immediate retry sends the HELLO anyway, so the address keeps its probing (a forged error could
/// otherwise drop it), and when nothing answered the attempt ends with path_mtu instead of no_hello, for the retry
/// at the smaller cap.
#[cfg(unix)]
#[test]
fn a_router_below_the_probes_size_ends_the_handshake_with_path_mtu() {
    let wired = [entry(PathClass::Wired, wired())];
    let mut world = world(&wired);
    world.paths = all_blocked(&wired);
    world.send_errors = Some(crate::sim::world::router_mtu(1000));
    let started = world.now;
    world.offer_standalone(BINDING, DATAGRAM_LAN);
    world.run_for(3 * SECOND);
    assert_eq!(world.state(), State::Failed);
    assert_eq!(world.viewer.reason, Reason::PathMtu);
    assert_eq!(world.viewer.terminal_us - started, HANDSHAKE_TIMEOUT);
    let hellos = sent_to(&world, wired[0].address, HELLO);
    assert_eq!(hellos.len(), usize::from(HELLO_ATTEMPTS));
}

/// §5.16 and "Upgrade": a fragmentation needed on a spare's probe says nothing of the route the attempt
/// presents on. When that route then falls silent the attempt ends with liveness_timeout, not path_mtu, which
/// would cap the session's next attempts at 1200 bytes for a limit only the cheaper route has.
#[cfg(unix)]
#[test]
fn a_spares_fragmentation_needed_leaves_the_main_routes_silence_its_own() {
    let mut world = world(&three());
    world.paths = vec![(wired(), None), (wifi(), None)];
    world.offer_standalone(BINDING, DATAGRAM_LAN);
    presents(&mut world);
    assert_eq!(world.viewer.selected_path(), Some(PathClass::Tailscale));
    let presenting = entered(&world, State::Presenting);
    // A router below the spares' 1400-byte datagrams: each spare HELLO's first try meets the EMSGSIZE the one
    // before raised on that socket, and its retry goes out. The attempt's own datagrams are smaller.
    let mut is_first_try = true;
    world.send_errors = Some(Box::new(move |_, side, length| {
        if side != Side::Viewer || length <= 1_300 {
            return None;
        }
        let raised = is_first_try;
        is_first_try = !is_first_try;
        raised.then(|| crate::net::viewer_send_class(Some(libc::EMSGSIZE)))
    }));
    // The main route falls silent just before the spares' next round.
    let silent = presenting + UPGRADE_INTERVAL - 300 * MS;
    world.run_until(silent);
    set_path(&mut world, tailnet(), None);
    world.run_for(2 * SECOND);
    assert_eq!(world.state(), State::Failed);
    let in_silence = probes_since(&world, wired(), silent);
    assert!(
        in_silence
            .first()
            .is_some_and(|at| silent + at < world.viewer.terminal_us),
        "a spare HELLO went out in the silence: {in_silence:?}"
    );
    assert_eq!(world.viewer.reason, Reason::LivenessTimeout);
}

/// An attempt with no entry it may send to sends nothing: no socket is asked for and no packet is sealed. It
/// fails with `socket_error`, at once, and the host is told and stops its own half. The same when every probe
/// socket would send from another local address than its entry was found eligible for.
#[test]
fn an_attempt_with_no_eligible_entry_sends_nothing() {
    for is_refused_at_the_socket in [false, true] {
        let mut world = world(&three());
        if is_refused_at_the_socket {
            world.unopenable = vec![wired(), wifi(), tailnet()];
        } else {
            narrow(&mut world, &[]);
        }
        let started = world.now;
        world.offer_standalone(BINDING, DATAGRAM_LAN);
        world.run_for(SECOND);
        assert_eq!(world.state(), State::Failed);
        assert_eq!(world.viewer.reason, Reason::SocketError);
        assert_eq!(world.viewer.terminal_us, started, "at the answer");
        assert!(
            world.viewer_sent_to.is_empty(),
            "{:?}",
            world.viewer_sent_to
        );
        assert!(world.viewer_sent.is_empty());
        assert_eq!(world.host.live_serial(), None, "the host was told");
        let stats = world.host.stats(world.now);
        assert_eq!((stats.attempts, stats.validated), (1, 0));
        assert_eq!(stats.last_reason, Reason::SocketError.code());
    }
}

/// "On-link rule", the part this crate carries: an entry the viewer's owner skips, or whose socket would not
/// send from the local address its owner named, is not an error. The attempt uses what is left, and nothing
/// at all goes to the skipped addresses.
#[test]
fn skipped_entries_leave_the_attempt_to_the_others() {
    for by_the_socket in [false, true] {
        let mut world = world(&three());
        if by_the_socket {
            world.unopenable = vec![wired(), wifi()];
        } else {
            narrow(&mut world, &[tailnet()]);
        }
        world.offer_standalone(BINDING, DATAGRAM_LAN);
        presents(&mut world);
        assert_eq!(world.viewer.selected_path(), Some(PathClass::Tailscale));
        assert!(
            world
                .viewer_sent_to
                .iter()
                .all(|(_, to, ..)| *to == tailnet()),
            "by the socket: {by_the_socket}"
        );
    }
}

struct Choice {
    what: &'static str,
    /// One-way delay of each host address's path, None when nothing gets through.
    paths: [(IpAddr, Option<i64>); 4],
    chosen: (PathClass, IpAddr),
    /// When the choice is made, after the first HELLO.
    after: i64,
    /// HELLOs sent to each address, in the list's order.
    hellos: [usize; 4],
}

/// "Choice": at once when the list's cheapest eligible entry answered, otherwise when PATH_WINDOW has passed
/// since the first valid CHALLENGE: then the lowest cost among the answered, and among equal costs the lower
/// round trip. HELLOs to an address stop with its CHALLENGE. The CHALLENGE_ACK goes to the chosen address and
/// to no other, and everything after it too.
#[test]
fn the_cheapest_answered_address_is_chosen_at_once_or_at_the_windows_end() {
    let list = [
        entry(PathClass::Wired, wired()),
        entry(PathClass::Wifi, wifi()),
        entry(PathClass::Wifi, wifi_two()),
        entry(PathClass::Tailscale, tailnet()),
    ];
    let addresses = [wired(), wifi(), wifi_two(), tailnet()];
    let on = |delays: [Option<i64>; 4]| {
        let mut paths = [(wired(), None); 4];
        for (path, (address, delay)) in paths.iter_mut().zip(addresses.iter().zip(delays)) {
            *path = (*address, delay.map(|ms| ms * MS));
        }
        paths
    };
    let cases = [
        Choice {
            what: "the cheapest answers, after the others: at once",
            paths: on([Some(5), Some(1), Some(1), Some(1)]),
            chosen: (PathClass::Wired, wired()),
            after: 10 * MS,
            hellos: [1, 1, 1, 1],
        },
        Choice {
            what: "the cheapest is silent: the lowest cost at the window's end",
            paths: on([None, Some(20), None, Some(1)]),
            chosen: (PathClass::Wifi, wifi()),
            after: 2 * MS + PATH_WINDOW,
            hellos: [3, 1, 3, 1],
        },
        Choice {
            what: "equal costs: the lower round trip, not the earlier entry",
            paths: on([None, Some(30), Some(10), Some(1)]),
            chosen: (PathClass::Wifi, wifi_two()),
            after: 2 * MS + PATH_WINDOW,
            hellos: [3, 2, 1, 1],
        },
        Choice {
            what: "only the costliest answers: still the whole window",
            paths: on([None, None, None, Some(3)]),
            chosen: (PathClass::Tailscale, tailnet()),
            after: 6 * MS + PATH_WINDOW,
            hellos: [3, 3, 3, 1],
        },
        Choice {
            what: "an answer after the window comes too late",
            paths: on([Some(60), None, None, Some(1)]),
            chosen: (PathClass::Tailscale, tailnet()),
            after: 2 * MS + PATH_WINDOW,
            hellos: [3, 3, 3, 1],
        },
    ];
    for case in cases {
        let what = case.what;
        let mut world = world(&list);
        world.paths = case.paths.to_vec();
        let started = world.now;
        world.offer_standalone(BINDING, DATAGRAM_LAN);
        let (class, chosen) = case.chosen;
        assert!(
            world.run_while(SECOND, |world| world.state() >= State::Active),
            "{what}: {:?}",
            world.viewer.reason
        );
        assert_eq!(
            entered(&world, State::Active) - started,
            case.after,
            "{what}"
        );
        assert_eq!(world.viewer.selected_path(), Some(class), "{what}");
        for (address, hellos) in addresses.iter().zip(case.hellos) {
            let sent = sent_to(&world, *address, HELLO).len();
            assert_eq!(sent, hellos, "{what}: HELLOs to entry {address:?}");
        }
        presents(&mut world);
        let presenting = entered(&world, State::Presenting);
        for (at, to, kind, _) in &world.viewer_sent_to {
            // From PRESENTING on, a HELLO is an upgrade probe, which has its own test.
            if *kind == HELLO {
                let is_after_the_choice = *at > started + case.after && *at < presenting;
                assert!(!is_after_the_choice, "{what}: a HELLO after the choice");
            } else {
                assert_eq!(*to, chosen, "{what}: type {kind:#04x}");
            }
        }
        assert_eq!(
            sent_to(&world, chosen, CHALLENGE_ACK)[0].0 - started,
            case.after
        );
        let attempt = world.host.attempt().expect("a live attempt");
        assert_eq!(attempt.local, Some(chosen), "{what}");
        let size = match class {
            PathClass::Tailscale => DATAGRAM_DEFAULT,
            _ => DATAGRAM_LAN,
        };
        assert_eq!(world.viewer.datagram_size(), u32::from(size), "{what}");
        assert_eq!(attempt.datagram_size, usize::from(size), "{what}");
    }
}

/// "Datagram size is per address": 1400 on a private address and 1200 on a tailnet one, and never above the
/// offer's cap. A HELLO has its address's size, the attempt takes the chosen address's on both ends, and the
/// endpoint reports none before the choice.
#[test]
fn the_datagram_size_is_the_chosen_addresss_under_the_offers_cap() {
    let cases = [
        (DATAGRAM_LAN, wired(), DATAGRAM_LAN),
        (DATAGRAM_DEFAULT, wired(), DATAGRAM_DEFAULT),
        (DATAGRAM_LAN, tailnet(), DATAGRAM_DEFAULT),
    ];
    for (cap, only, size) in cases {
        let mut world = world(&three());
        narrow(&mut world, &[only]);
        world.paths = vec![(only, Some(5 * MS))];
        world.offer_standalone(BINDING, cap);
        world.run_for(5 * MS);
        assert_eq!(world.state(), State::Validating);
        assert_eq!(world.viewer.datagram_size(), 0, "none before the choice");
        assert_eq!(world.viewer.selected_path(), None);
        presents(&mut world);
        let hellos = sent_to(&world, only, HELLO);
        assert_eq!(hellos[0].1, usize::from(size), "cap {cap}");
        assert_eq!(world.viewer.datagram_size(), u32::from(size), "cap {cap}");
        let attempt = world.host.attempt().expect("a live attempt");
        assert_eq!(attempt.datagram_size, usize::from(size), "cap {cap}");
        world.run_for(SECOND);
        assert!(world.delivered.len() >= 30, "{}", world.delivered.len());
        assert_eq!(world.viewer.counters.loss_events, 0);
    }
}

/// Sets what the path of `address` does from now on.
fn set_path(world: &mut World, address: IpAddr, effect: Option<i64>) {
    world.paths.retain(|(other, _)| *other != address);
    world.paths.push((address, effect));
}

/// HELLOs the viewer sent to `address` from `since` on, as times after `since`.
fn probes_since(world: &World, address: IpAddr, since: i64) -> Vec<i64> {
    sent_to(world, address, HELLO)
        .into_iter()
        .filter(|(at, _)| *at >= since)
        .map(|(at, _)| at - since)
        .collect()
}

/// "Upgrade": while it presents, the viewer sends one HELLO every 15 s to each strictly cheaper eligible address
/// and to no other, from a socket of its own, and never acknowledges there. An address that answered two rounds
/// in a row is reachable, one that missed a round in between is not, and the attempt then stops with
/// `superseded`, which its owner follows with a new one. It does not move again within 60 s of the last
/// upgrade. An attempt on the cheapest address probes nothing.
#[test]
fn the_attempt_moves_to_a_cheaper_address_only_when_reachable_and_damped() {
    let mut world = world(&three());
    world.paths = vec![(wired(), None), (wifi(), None)];
    world.offer_standalone(BINDING, DATAGRAM_LAN);
    presents(&mut world);
    assert_eq!(world.viewer.selected_path(), Some(PathClass::Tailscale));
    let presenting = entered(&world, State::Presenting);
    let validated = world.host.attempt().expect("a live attempt").validated;

    // Wi-Fi answers the round at 15 s, misses the one at 30 s and answers those at 45 s and 60 s. Wired never does.
    for (until, effect) in [(10, Some(0)), (20, None), (40, Some(0))] {
        world.run_until(presenting + until * SECOND);
        assert_eq!(world.state(), State::Presenting, "after {until} s");
        set_path(&mut world, wifi(), effect);
    }
    world.run_until(presenting + 70 * SECOND);
    assert_eq!(world.state(), State::Stopped);
    assert_eq!(world.viewer.reason, Reason::Superseded);
    let moved = world.viewer.terminal_us;
    let second_answer = 4 * UPGRADE_INTERVAL + 100 * MS;
    assert_eq!(moved - presenting, second_answer, "not at 45 s");
    let rounds: Vec<i64> = (0..5).map(|round| round * UPGRADE_INTERVAL).collect();
    assert_eq!(probes_since(&world, wired(), presenting), rounds);
    let staggered: Vec<i64> = rounds.iter().map(|at| at + 100 * MS).collect();
    assert_eq!(probes_since(&world, wifi(), presenting), staggered);
    assert!(probes_since(&world, tailnet(), presenting).is_empty());
    assert!(
        world
            .viewer_sent_to
            .iter()
            .all(|(_, to, kind, _)| *to == tailnet() || *kind == HELLO),
        "a probe socket sends HELLOs and nothing else"
    );
    let answered = world
        .host_sent_from
        .iter()
        .filter(|(at, local, _, kind)| *at >= presenting && *local == wifi() && *kind == CHALLENGE)
        .count();
    assert_eq!(
        answered, 3,
        "the host answers a probe from where it arrived"
    );
    assert_eq!(
        world.host.live_serial(),
        None,
        "the viewer's stop reached it"
    );
    let stats = world.host.stats(world.now);
    assert_eq!(
        (stats.validated, stats.failures),
        (1, 0),
        "an upgrade is no failure, and no probe moved the attempt from {validated:?}"
    );

    // The next attempt, with wired still silent: Wi-Fi. Then wired answers every round, and the attempt moves
    // only when 60 s have passed since the last upgrade.
    world.new_standalone_viewer();
    world
        .viewer
        .upgraded_at(moved)
        .expect("a version 2 endpoint");
    world.offer_standalone(BINDING, DATAGRAM_LAN);
    presents(&mut world);
    assert_eq!(world.viewer.selected_path(), Some(PathClass::Wifi));
    let presenting = entered(&world, State::Presenting);
    set_path(&mut world, wired(), Some(0));
    world.run_until(moved + UPGRADE_SPACING - MS);
    assert_eq!(world.state(), State::Presenting, "reachable, and held back");
    assert!(probes_since(&world, wired(), presenting).len() >= 4);
    world.run_until(moved + UPGRADE_SPACING + SECOND);
    assert_eq!(world.state(), State::Stopped);
    assert_eq!(world.viewer.reason, Reason::Superseded);
    assert_eq!(world.viewer.terminal_us, moved + UPGRADE_SPACING);
    assert!(probes_since(&world, tailnet(), presenting).is_empty());

    // On the cheapest address there is nothing to move to.
    world.new_standalone_viewer();
    world.offer_standalone(BINDING, DATAGRAM_LAN);
    presents(&mut world);
    assert_eq!(world.viewer.selected_path(), Some(PathClass::Wired));
    let presenting = entered(&world, State::Presenting);
    world.run_for(40 * SECOND);
    assert_eq!(world.state(), State::Presenting);
    for address in [wired(), wifi(), tailnet()] {
        assert!(probes_since(&world, address, presenting).is_empty());
    }
}

fn list_of(entries: &[PathEntry]) -> Vec<u8> {
    paths::encode(entries, false).expect("a list within the rules")
}

/// A list outside the rules fails the attempt with `invalid_answer` in whatever state it arrives, and the host
/// is told once there is an offer to name. A word on the entries that does not fit the list leaves every entry
/// skipped. An endpoint of version 1, and one that has ended, take no list.
#[test]
fn a_list_outside_the_rules_or_a_word_that_does_not_fit_is_refused() {
    let now = SECOND;
    let good = list_of(&three());
    let all = [Some(viewer_local()); 3];
    let mut repeated = good.clone();
    repeated[33..52].copy_from_slice(&good[14..33]);
    let mut costlier = good.clone();
    costlier[16] = 50;
    let mut cut = good.clone();
    cut.truncate(good.len() - 1);
    for (what, bad) in [("repeated", &repeated), ("cost", &costlier), ("cut", &cut)] {
        let mut idle = ViewerEngine::standalone(false, false);
        assert_eq!(
            idle.paths(now, bad, &all),
            Err(ApiError::InvalidArgument),
            "{what}"
        );
        assert_eq!(
            (idle.state, idle.reason),
            (State::Failed, Reason::InvalidAnswer)
        );
        assert_eq!(
            idle.offer_standalone(now, BINDING, DATAGRAM_LAN),
            Err(ApiError::InvalidState),
            "{what}: no offer follows"
        );

        let mut offered = ViewerEngine::standalone(false, false);
        offered.paths(now, &good, &all).expect("the list");
        offered
            .offer_standalone(now, BINDING, DATAGRAM_LAN)
            .expect("offer");
        assert_eq!(
            offered.paths(now, bad, &all),
            Err(ApiError::InvalidArgument)
        );
        assert_eq!(offered.reason, Reason::InvalidAnswer, "{what}");
        let told = offered.take_control().expect("DM_STATE failed");
        assert_eq!(
            (told[6], told[7], told[12]),
            (2, 2, Reason::InvalidAnswer.code())
        );

        let mut world = world(&three());
        world.offer_standalone(BINDING, DATAGRAM_LAN);
        presents(&mut world);
        world.give_viewer_paths((*bad).clone());
        assert_eq!(world.state(), State::Failed, "{what}");
        assert_eq!(world.viewer.reason, Reason::InvalidAnswer, "{what}");
        assert_eq!(
            world.viewer.paths(world.now, &good, &all),
            Err(ApiError::InvalidState),
            "an endpoint that ended takes no list"
        );
    }

    let mut version_1 = ViewerEngine::new(false, false);
    assert_eq!(
        version_1.paths(now, &good, &all),
        Err(ApiError::InvalidState)
    );
    assert_eq!(version_1.state, State::Idle);

    // Another count, a local address of another family, and a tailnet address called routed: only an address
    // of a local network has a router of its site before it.
    let direct = |local: IpAddr| Some(Via::direct(local));
    let two = [direct(viewer_local()); 2];
    let other_family = [direct(viewer_local()), direct(tailnet_six()), None];
    let tailnet_routed = [
        direct(viewer_local()),
        direct(viewer_local()),
        Some(Via::routed(viewer_local(), ROUTED_INTERFACE)),
    ];
    for unfitting in [&two[..], &other_family[..], &tailnet_routed[..]] {
        let mut world = world(&three());
        assert_eq!(
            world.viewer.paths_via(world.now, &good, unfitting),
            Err(ApiError::InvalidArgument)
        );
        assert_eq!(world.state(), State::Idle, "the host did nothing wrong");
        world.offer_standalone(BINDING, DATAGRAM_LAN);
        world.run_for(SECOND);
        assert_eq!(world.viewer.reason, Reason::SocketError);
        assert!(world.viewer_sent_to.is_empty());
    }
}

/// A list that arrives after the answer: the endpoint stops sending to what the list no longer offers at once.
/// While it probes, the addresses that are gone or skipped get no further HELLO and none is added; with none
/// left it stops with `superseded`. While it presents, it stops with `superseded` when its own address is gone.
#[test]
fn a_newer_list_ends_what_it_no_longer_offers() {
    let mut world = world(&three());
    world.paths = all_blocked(&three());
    let started = world.now;
    world.offer_standalone(BINDING, DATAGRAM_LAN);
    world.run_until(started + 60 * MS);
    let fewer = [
        entry(PathClass::Wired, wired()),
        entry(PathClass::Wired, wired_two()),
        entry(PathClass::Tailscale, tailnet()),
    ];
    world.eligible.push((wired_two(), viewer_local()));
    world.give_viewer_paths(list_of(&fewer));
    world.run_until(started + 260 * MS);
    assert_eq!(world.state(), State::Validating);
    assert_eq!(
        sent_to(&world, wifi(), HELLO).len(),
        2,
        "none after the list"
    );
    assert_eq!(sent_to(&world, wired(), HELLO).len(), 6);
    assert_eq!(sent_to(&world, tailnet(), HELLO).len(), 6);
    assert!(
        sent_to(&world, wired_two(), HELLO).is_empty(),
        "none is added"
    );

    world.give_viewer_paths(list_of(&[entry(PathClass::Wifi, wifi_two())]));
    assert_eq!(world.state(), State::Stopped);
    assert_eq!(world.viewer.reason, Reason::Superseded);
    let sent = world.viewer_sent_to.len();
    world.run_for(SECOND);
    assert_eq!(world.viewer_sent_to.len(), sent, "nothing after the stop");

    // The same list with another local address named for an address: the socket that was opened for it sends
    // from the one named before, so it is not that route's any more. While probing, and while presenting.
    let mut world = super::testkit::world(&three());
    world.paths = all_blocked(&three());
    let started = world.now;
    world.offer_standalone(BINDING, DATAGRAM_LAN);
    world.run_until(started + 60 * MS);
    rename_local(&mut world, wifi());
    world.run_until(started + 260 * MS);
    assert_eq!(
        sent_to(&world, wifi(), HELLO).len(),
        2,
        "none after the word"
    );
    assert_eq!(sent_to(&world, wired(), HELLO).len(), 6);
}

/// From PRESENTING, an attempt whose address the newest list withdraws, its owner now skips, or its owner names
/// another local address for, sends NOTHING more there: no CLOSE either, since a CLOSE is a datagram to an
/// address the endpoint may no longer send to. It stops with `superseded`, and the host learns of it from the
/// DM_STATE on the signaling connection and stops its own half without counting a failure.
#[test]
fn leaving_a_withdrawn_or_skipped_address_sends_nothing_there() {
    type Leave = fn(&mut World);
    let leaves: [(&str, Leave); 3] = [
        ("withdrawn by the list", |world| {
            world.give_viewer_paths(list_of(&three()[1..]))
        }),
        ("skipped by the owner", |world| {
            narrow(world, &[wifi(), tailnet()])
        }),
        ("another local address", |world| {
            rename_local(world, wired())
        }),
    ];
    for (what, leave) in leaves {
        let mut world = world_presenting_on_wired();
        let sent = world.viewer_sent_to.len();
        leave(&mut world);
        assert_eq!(world.state(), State::Stopped, "{what}");
        assert_eq!(world.viewer.reason, Reason::Superseded, "{what}");
        world.run_for(SECOND);
        let after = &world.viewer_sent_to[sent..];
        assert!(after.is_empty(), "{what}: sent {} more", after.len());
        assert_eq!(world.host.live_serial(), None, "{what}: the host was told");
        let stats = world.host.stats(world.now);
        assert_eq!(stats.failures, 0, "{what}");
        assert_eq!(stats.last_reason, Reason::Superseded.code(), "{what}");
    }
}

/// "Upgrade probes are at most two addresses per 15 s", whatever the list does. A host that keeps changing its
/// list while the attempt presents, each time with other cheaper addresses, draws no more HELLOs than that in
/// any 15 s: an address a list change adds waits until its lane's 15 s are over. And the probing goes on.
#[test]
fn list_flapping_in_presenting_stays_within_the_upgrade_bound() {
    let one = three();
    let other = [
        entry(PathClass::Wired, wired_two()),
        entry(PathClass::Wifi, wifi_two()),
        entry(PathClass::Tailscale, tailnet()),
    ];
    let mut world = world(&one);
    world.eligible.push((wired_two(), viewer_local()));
    world.eligible.push((wifi_two(), viewer_local()));
    world.paths = vec![
        (wired(), None),
        (wifi(), None),
        (wired_two(), None),
        (wifi_two(), None),
    ];
    world.offer_standalone(BINDING, DATAGRAM_LAN);
    presents(&mut world);
    assert_eq!(world.viewer.selected_path(), Some(PathClass::Tailscale));
    let presenting = entered(&world, State::Presenting);

    let rounds = 3;
    let mut flips = 0;
    while world.now < presenting + rounds * UPGRADE_INTERVAL - 400 * MS {
        world.run_for(300 * MS);
        flips += 1;
        let list = if flips % 2 == 1 { &other[..] } else { &one[..] };
        world.give_viewer_paths(list_of(list));
        assert_eq!(world.state(), State::Presenting, "flip {flips}");
    }
    assert!(flips > 100, "{flips}");
    let probes: Vec<i64> = world
        .viewer_sent_to
        .iter()
        .filter(|(at, to, kind, _)| *at >= presenting && *kind == HELLO && *to != tailnet())
        .map(|(at, ..)| at - presenting)
        .collect();
    for from in &probes {
        let within = *from..from + UPGRADE_INTERVAL;
        let together = probes.iter().filter(|at| within.contains(at)).count();
        assert!(
            together <= UPGRADE_CANDIDATES,
            "{together} HELLOs in 15 s from {from}, of {} in all",
            probes.len()
        );
    }
    for round in 0..rounds {
        let in_round = round * UPGRADE_INTERVAL..(round + 1) * UPGRADE_INTERVAL;
        assert!(
            probes.iter().any(|at| in_round.contains(at)),
            "round {round}: the probes themselves still go out"
        );
    }
}

/// The newest list again, with the viewer's owner now saying a router stands before each of `routed` and
/// before no other entry.
fn route(world: &mut World, routed: &[IpAddr]) {
    world.routed = routed.to_vec();
    let list = world.last_paths.clone().expect("a list");
    world.give_viewer_paths(list);
}

/// The host's two wired addresses, its Wi-Fi address and its tailnet address.
fn four() -> [PathEntry; 4] {
    [
        entry(PathClass::Wired, wired()),
        entry(PathClass::Wired, wired_two()),
        entry(PathClass::Wifi, wifi()),
        entry(PathClass::Tailscale, tailnet()),
    ]
}

struct Routed {
    what: &'static str,
    routed: &'static [fn() -> IpAddr],
    /// One-way delay of the path of each of `four`, None when nothing gets through.
    delays: [Option<i64>; 4],
    chosen: fn() -> IpAddr,
    is_routed: bool,
    /// When the choice is made, after the first HELLO.
    after: i64,
}

/// An entry its owner calls routed (a private address behind a router of the site) is probed like any other
/// and taken only when the host answers on it. It costs more than an entry of its class without a router, so
/// that one wins whatever the round trips, and less than the next class, so it wins over Wi-Fi and over the
/// tailnet address. One that stays silent costs the attempt PATH_WINDOW, as any silent entry does, and no more.
/// The socket of a routed entry, and of no other, is asked for bound to the interface its owner named.
#[test]
fn a_routed_entry_ranks_behind_its_class_and_before_the_next() {
    let cases = [
        Routed {
            what: "one of its class without a router wins, though it answers later",
            routed: &[wired],
            delays: [Some(1), Some(20), None, Some(1)],
            chosen: wired_two,
            is_routed: false,
            after: 40 * MS,
        },
        Routed {
            what: "the routed one alone answers of its class: the window's end, then before Wi-Fi and the tailnet",
            routed: &[wired],
            delays: [Some(1), None, Some(1), Some(1)],
            chosen: wired,
            is_routed: true,
            after: 2 * MS + PATH_WINDOW,
        },
        Routed {
            what: "nothing cheaper is probed: at once, before Wi-Fi that answered sooner",
            routed: &[wired, wired_two],
            delays: [Some(10), None, Some(1), Some(1)],
            chosen: wired,
            is_routed: true,
            after: 20 * MS,
        },
        Routed {
            what: "silent routed entries cost the window and no more",
            routed: &[wired, wired_two],
            delays: [None, None, None, Some(3)],
            chosen: tailnet,
            is_routed: false,
            after: 6 * MS + PATH_WINDOW,
        },
    ];
    for case in cases {
        let what = case.what;
        let list = four();
        let mut world = world(&list);
        let routed: Vec<IpAddr> = case.routed.iter().map(|address| address()).collect();
        route(&mut world, &routed);
        let delays = case.delays.map(|delay| delay.map(|ms| ms * MS));
        world.paths = list.iter().map(|entry| entry.address).zip(delays).collect();
        let started = world.now;
        world.offer_standalone(BINDING, DATAGRAM_LAN);
        assert!(
            world.run_while(SECOND, |world| world.state() >= State::Active),
            "{what}: {:?}",
            world.viewer.reason
        );
        assert_eq!(
            entered(&world, State::Active) - started,
            case.after,
            "{what}"
        );
        presents(&mut world);
        let chosen = (case.chosen)();
        let attempt = world.host.attempt().expect("a live attempt");
        assert_eq!(attempt.local, Some(chosen), "{what}");
        assert_eq!(world.viewer.selected_is_routed(), case.is_routed, "{what}");
        let (class, size) = if chosen == tailnet() {
            (PathClass::Tailscale, DATAGRAM_DEFAULT)
        } else {
            (PathClass::Wired, DATAGRAM_LAN)
        };
        assert_eq!(world.viewer.selected_path(), Some(class), "{what}");
        assert_eq!(world.viewer.datagram_size(), u32::from(size), "{what}");
        assert!(
            world
                .viewer_sent_to
                .iter()
                .all(|(_, to, kind, _)| *kind == HELLO || *to == chosen),
            "{what}: everything but a probe goes to the chosen address"
        );
        assert!(world.asked_sockets.len() >= list.len(), "{what}");
        for (address, interface) in &world.asked_sockets {
            let bound = routed.contains(address).then_some(ROUTED_INTERFACE);
            assert_eq!(*interface, bound, "{what}: the socket's interface");
        }
    }
}

/// "Upgrade" counts a router too. An attempt on a routed address probes the entry of its class that has none
/// and moves to it once it is reachable, and probes nothing that costs more: not Wi-Fi, not the tailnet address.
/// When its own route is named again without a router, the attempt stops `superseded` and sends nothing more:
/// its socket is bound to an interface, and a route is its local address and its interface together.
#[test]
fn an_attempt_on_a_routed_address_moves_only_to_what_is_cheaper_than_it() {
    let list = four();
    let mut world = world(&list);
    route(&mut world, &[wired()]);
    world.paths = vec![(wired_two(), None)];
    world.offer_standalone(BINDING, DATAGRAM_LAN);
    presents(&mut world);
    assert_eq!(
        world.host.attempt().expect("an attempt").local,
        Some(wired())
    );
    assert!(world.viewer.selected_is_routed());
    let presenting = entered(&world, State::Presenting);
    world.run_until(presenting + 10 * SECOND);
    assert_eq!(world.state(), State::Presenting);
    set_path(&mut world, wired_two(), Some(0));
    world.run_until(presenting + 40 * SECOND);
    assert_eq!(world.state(), State::Stopped);
    assert_eq!(world.viewer.reason, Reason::Superseded);
    assert_eq!(
        world.viewer.terminal_us - presenting,
        2 * UPGRADE_INTERVAL,
        "the second round in a row that was answered"
    );
    assert_eq!(probes_since(&world, wired_two(), presenting).len(), 3);
    for costlier in [wifi(), tailnet()] {
        assert!(probes_since(&world, costlier, presenting).is_empty());
    }

    let mut world = super::testkit::world(&list);
    route(&mut world, &[wired()]);
    world.paths = vec![(wired_two(), None)];
    world.offer_standalone(BINDING, DATAGRAM_LAN);
    presents(&mut world);
    let sent = world.viewer_sent_to.len();
    route(&mut world, &[wired()]);
    assert_eq!(world.state(), State::Presenting, "the same word again");
    route(&mut world, &[]);
    assert_eq!(world.state(), State::Stopped, "the router is gone");
    assert_eq!(world.viewer.reason, Reason::Superseded);
    world.run_for(SECOND);
    assert_eq!(world.viewer_sent_to.len(), sent, "nothing after the stop");
}

/// A routed address that never answers gets the handshake's HELLOs and two upgrade HELLOs, and then nothing
/// for the rest of the attempt: a viewer away from the host's site would otherwise go on sending into a network
/// that is not the host's. The endpoint names it to its owner then, and at the attempt's end every routed
/// address that never answered, so that the session's later attempts leave it alone too. An address without a
/// router that is as silent goes on being probed, and a routed one that answers is not named.
#[test]
fn a_routed_address_that_stays_silent_is_left_alone() {
    let mut world = world(&three());
    route(&mut world, &[wired()]);
    world.paths = vec![(wired(), None), (wifi(), None)];
    let started = world.now;
    world.offer_standalone(BINDING, DATAGRAM_LAN);
    presents(&mut world);
    assert_eq!(world.viewer.selected_path(), Some(PathClass::Tailscale));
    let presenting = entered(&world, State::Presenting);
    let in_the_handshake = sent_to(&world, wired(), HELLO)
        .iter()
        .filter(|(at, _)| *at < presenting)
        .count();
    assert!((1..=usize::from(HELLO_ATTEMPTS)).contains(&in_the_handshake));

    world.run_until(presenting + 2 * UPGRADE_INTERVAL - SECOND);
    assert!(world.viewer.silent_routed().is_empty(), "two rounds first");
    world.run_until(presenting + 5 * UPGRADE_INTERVAL);
    assert_eq!(world.state(), State::Presenting);
    assert_eq!(world.viewer.silent_routed(), [(wired(), ROUTED_INTERFACE)]);
    assert_eq!(
        probes_since(&world, wired(), presenting),
        [0, UPGRADE_INTERVAL],
        "two upgrade HELLOs and no more"
    );
    assert!(probes_since(&world, wifi(), presenting).len() >= 5);
    assert_eq!(
        sent_to(&world, wired(), HELLO).len(),
        in_the_handshake + 2,
        "in all, since {started}"
    );

    // Through another card it is another route, with two HELLOs of its own.
    let other_card = world.now;
    world.routed_interface = ROUTED_INTERFACE + 1;
    route(&mut world, &[wired()]);
    world.run_for(4 * UPGRADE_INTERVAL);
    assert_eq!(world.state(), State::Presenting);
    assert_eq!(probes_since(&world, wired(), other_card).len(), 2);
    let both = [(wired(), ROUTED_INTERFACE), (wired(), ROUTED_INTERFACE + 1)];
    assert_eq!(world.viewer.silent_routed(), both);

    // An attempt that ends before its upgrade rounds names what the handshake found silent.
    let mut world = super::testkit::world(&three());
    route(&mut world, &[wired(), wifi()]);
    world.paths = vec![(wired(), None)];
    world.offer_standalone(BINDING, DATAGRAM_LAN);
    presents(&mut world);
    assert!(
        world.viewer.selected_is_routed(),
        "on the routed Wi-Fi address"
    );
    assert!(world.viewer.silent_routed().is_empty());
    world.viewer.stop(world.now, Reason::UserStopped);
    assert_eq!(world.viewer.silent_routed(), [(wired(), ROUTED_INTERFACE)]);
}

/// An attempt on the tailnet address whose list has the host's wired address behind a router, where nothing
/// answers. Wi-Fi is on-link and as silent.
fn world_with_a_silent_routed_address() -> World {
    let mut world = world(&three());
    route(&mut world, &[wired()]);
    world.paths = vec![(wired(), None), (wifi(), None)];
    world.offer_standalone(BINDING, DATAGRAM_LAN);
    presents(&mut world);
    assert_eq!(world.viewer.selected_path(), Some(PathClass::Tailscale));
    world
}

/// Quiet is a route's, not an address's: when a card on the host's own network comes up while the attempt
/// runs, the address that was silent behind a router is on-link, and it is probed as any on-link address is.
/// The attempt moves to it after two answered rounds.
#[test]
fn an_address_that_was_silent_behind_a_router_is_probed_again_on_link() {
    let mut world = world_with_a_silent_routed_address();
    let presenting = entered(&world, State::Presenting);
    world.run_until(presenting + 5 * UPGRADE_INTERVAL);
    assert_eq!(probes_since(&world, wired(), presenting).len(), 2);
    assert_eq!(world.state(), State::Presenting);

    let on_link = world.now;
    set_path(&mut world, wired(), Some(0));
    route(&mut world, &[]);
    world.run_for(3 * UPGRADE_INTERVAL);
    assert_eq!(world.state(), State::Stopped);
    assert_eq!(world.viewer.reason, Reason::Superseded);
    assert_eq!(
        probes_since(&world, wired(), on_link).len(),
        2,
        "the second answered round moves the attempt"
    );
}

/// The two upgrade HELLOs are a route's for the attempt, whatever the list does: a host that keeps taking the
/// address out of its list and putting it back draws no third.
#[test]
fn a_silent_routed_address_that_is_listed_again_and_again_gets_no_more_hellos() {
    let mut world = world_with_a_silent_routed_address();
    let presenting = entered(&world, State::Presenting);
    let without = [
        entry(PathClass::Wifi, wifi()),
        entry(PathClass::Tailscale, tailnet()),
    ];
    let mut flips = 0;
    while world.now < presenting + 6 * UPGRADE_INTERVAL {
        world.run_for(SECOND);
        flips += 1;
        let with = three();
        let list = if flips % 2 == 1 {
            &without[..]
        } else {
            &with[..]
        };
        world.give_viewer_paths(list_of(list));
    }
    assert_eq!(world.state(), State::Presenting);
    assert_eq!(probes_since(&world, wired(), presenting).len(), 2);
    assert!(probes_since(&world, wifi(), presenting).len() >= 4);
    assert_eq!(world.viewer.silent_routed(), [(wired(), ROUTED_INTERFACE)]);
}

/// The socket of an attempt on a routed address is bound to its interface also when it is opened again: a
/// socket opened anew without it would send by whatever route the system has then.
#[test]
fn a_routed_attempts_socket_is_bound_again_when_it_is_opened_again() {
    let mut world = world(&four());
    route(&mut world, &[wired()]);
    world.paths = vec![(wired_two(), None)];
    world.offer_standalone(BINDING, DATAGRAM_LAN);
    presents(&mut world);
    assert!(world.viewer.selected_is_routed());
    let onset = world.now;
    world.send_errors = Some(Box::new(move |now, side, _| {
        let is_failing = side == Side::Viewer && now - onset < 100 * MS;
        is_failing.then_some(SendErrorClass::Unreachable)
    }));
    world.run_for(2 * SECOND);
    assert_eq!(world.state(), State::Presenting);
    assert_eq!(
        world.main_sockets.last(),
        Some(&(true, Some(ROUTED_INTERFACE)))
    );
}

/// The newest list again, with the viewer's owner now naming another local address for `address`.
fn rename_local(world: &mut World, address: IpAddr) {
    for (entry, local) in &mut world.eligible {
        if *entry == address {
            *local = IpAddr::from([192, 0, 2, 21]);
        }
    }
    let list = world.last_paths.clone().expect("a list");
    world.give_viewer_paths(list);
}

fn world_presenting_on_wired() -> World {
    let mut world = world(&three());
    world.offer_standalone(BINDING, DATAGRAM_LAN);
    presents(&mut world);
    assert_eq!(world.viewer.selected_path(), Some(PathClass::Wired));
    world
}

#[test]
fn dm_offer_and_answer_remain_strictly_1400_and_1200_only() {
    let entries = [entry(PathClass::Tailscale, tailnet())];
    let mut w = world(&entries);
    for invalid in [
        DATAGRAM_TAILSCALE_STEP_1,
        DATAGRAM_TAILSCALE_MIN,
        1150,
        1500,
    ] {
        assert_eq!(
            w.viewer.offer_standalone(w.now, BINDING, invalid),
            Err(ApiError::InvalidArgument),
            "viewer offer cap {invalid}"
        );
    }

    let offer = w
        .viewer
        .offer_standalone(w.now, BINDING, DATAGRAM_DEFAULT)
        .expect("1200 offer");
    let mut tampered_offer = offer;
    tampered_offer[50..52].copy_from_slice(&DATAGRAM_TAILSCALE_STEP_1.to_be_bytes());
    let interfaces = crate::sim::world::FakeInterfaces(vec![tailnet()]);
    let _ = w.host.control(w.now, &tampered_offer, &interfaces);
    let mut refused = None;
    while let Some(item) = w.host.pop() {
        if let crate::host::engine::Queued::Action(crate::host::HostAction::SendControl(bytes)) =
            item
        {
            if bytes.get(5) == Some(&KIND_DM_ANSWER) {
                refused = Some(bytes);
            }
        }
    }
    let answer_bytes = refused.expect("refused answer");
    assert_eq!(
        answer_bytes[7],
        crate::control::AnswerStatus::InvalidOffer as u8
    );

    let mut w2 = world(&entries);
    let offer2 = w2
        .viewer
        .offer_standalone(w2.now, BINDING, DATAGRAM_DEFAULT)
        .expect("1200 offer");
    let mut answer = crate::control::DmAnswer {
        offer_id: u32::from_be_bytes(offer2[8..12].try_into().expect("offer_id")),
        status: crate::control::AnswerStatus::Accepted,
        host_conn_id: 7,
        public_key: [3u8; 32],
        udp_port: PUBLIC_PORT,
        datagram_size: DATAGRAM_TAILSCALE_STEP_1,
        input_accepted: false,
        codec: crate::VideoCodec::H264.id(),
    }
    .encode();
    answer[6] = crate::v2::DM_VERSION_2;
    w2.viewer.control(w2.now, &answer).expect("control");
    assert_eq!(w2.state(), State::Failed);
    assert_eq!(w2.viewer.reason, Reason::InvalidAnswer);
}

#[test]
fn tailscale_emsgsize_steps_down_1200_to_1100_and_1024_without_killing_session() {
    for (mtu_cap, expected_datagram, expected_steps, use_v2_opts) in [
        (1120usize, u32::from(DATAGRAM_TAILSCALE_STEP_1), 1u64, false),
        (1060usize, u32::from(DATAGRAM_TAILSCALE_MIN), 2u64, false),
        (1060usize, u32::from(DATAGRAM_TAILSCALE_MIN), 2u64, true),
    ] {
        let entries = [entry(PathClass::Tailscale, tailnet())];
        let mut w = world(&entries);
        if use_v2_opts {
            w.host.enable_compact_ping();
            w.host.enable_unpadded_shards();
            w.host.enable_adaptive_fec();
            w.viewer.enable_compact_ping();
            w.viewer.enable_unpadded_shards();
            w.viewer.enable_adaptive_fec();
        }
        w.offer_standalone(BINDING, DATAGRAM_LAN);
        presents(&mut w);
        assert_eq!(w.viewer.selected_path(), Some(PathClass::Tailscale));
        assert_eq!(
            w.host.stats(w.now).datagram_size,
            u32::from(DATAGRAM_DEFAULT)
        );
        assert_eq!(w.viewer.datagram_size(), u32::from(DATAGRAM_DEFAULT));

        let delivered_before = w.delivered.len();
        w.send_errors = Some(Box::new(move |_, side, length| {
            (side == Side::Host && length > mtu_cap).then_some(SendErrorClass::TooLarge)
        }));
        w.run_for(2 * SECOND);

        assert_eq!(
            w.state(),
            State::Presenting,
            "mtu={mtu_cap} opts={use_v2_opts}: reason={:?}",
            w.viewer.reason
        );
        let stats = w.host.stats(w.now);
        assert_eq!(stats.datagram_size, expected_datagram, "mtu={mtu_cap}");
        assert_eq!(stats.mtu_step_downs, expected_steps, "mtu={mtu_cap}");
        assert_eq!(w.viewer.datagram_size(), expected_datagram, "mtu={mtu_cap}");
        assert!(
            w.delivered.len() > delivered_before + 30,
            "mtu={mtu_cap}: delivered={} before={delivered_before}",
            w.delivered.len()
        );
    }
}

#[test]
fn tailscale_emsgsize_below_1024_still_fails_with_path_mtu() {
    let entries = [entry(PathClass::Tailscale, tailnet())];
    let mut w = world(&entries);
    w.offer_standalone(BINDING, DATAGRAM_LAN);
    presents(&mut w);
    w.send_errors = Some(Box::new(|_, side, length| {
        (side == Side::Host && length > 1000).then_some(SendErrorClass::TooLarge)
    }));
    w.run_for(SECOND);
    let stats = w.host.stats(w.now);
    assert_eq!(stats.datagram_size, u32::from(DATAGRAM_TAILSCALE_MIN));
    assert_eq!(stats.mtu_step_downs, 2);
    assert_eq!(stats.last_reason, Reason::PathMtu.code());
}

#[test]
fn viewer_emsgsize_steps_down_and_converges_host_or_fails_below_1024() {
    let entries = [entry(PathClass::Tailscale, tailnet())];
    let mut w = world(&entries);
    w.offer_standalone(BINDING, DATAGRAM_LAN);
    presents(&mut w);
    let delivered_before = w.delivered.len();
    w.send_errors = Some(Box::new(|_, side, length| {
        (side == Side::Viewer && length > 1120).then_some(SendErrorClass::TooLarge)
    }));
    w.run_for(2 * SECOND);
    assert_eq!(w.state(), State::Presenting, "reason={:?}", w.viewer.reason);
    assert_eq!(
        w.viewer.datagram_size(),
        u32::from(DATAGRAM_TAILSCALE_STEP_1)
    );
    assert_eq!(
        w.host.stats(w.now).datagram_size,
        u32::from(DATAGRAM_TAILSCALE_STEP_1)
    );
    assert!(w.delivered.len() > delivered_before + 30);

    let mut w_fail = world(&entries);
    w_fail.offer_standalone(BINDING, DATAGRAM_LAN);
    presents(&mut w_fail);
    w_fail.send_errors = Some(Box::new(|_, side, length| {
        (side == Side::Viewer && length > 1000).then_some(SendErrorClass::TooLarge)
    }));
    w_fail.run_for(SECOND);
    assert_eq!(w_fail.state(), State::Failed);
    assert_eq!(w_fail.viewer.reason, Reason::PathMtu);
}

#[test]
fn tailscale_silent_large_datagram_blackhole_steps_down_and_recovers() {
    for (ceiling, expected_datagram, expected_steps) in [
        (1120usize, u32::from(DATAGRAM_TAILSCALE_STEP_1), 1u64),
        (1060usize, u32::from(DATAGRAM_TAILSCALE_MIN), 2u64),
    ] {
        let entries = [entry(PathClass::Tailscale, tailnet())];
        let mut w = world(&entries);
        w.host.enable_compact_ping();
        w.viewer.enable_compact_ping();
        w.offer_standalone(BINDING, DATAGRAM_LAN);
        presents(&mut w);
        w.run_for(300 * MS);
        let delivered_before = w.delivered.len();
        w.h2v.impairment.ceiling = Some(ceiling);
        w.run_for(3 * SECOND);

        assert_eq!(
            w.state(),
            State::Presenting,
            "ceiling={ceiling}: reason={:?}",
            w.viewer.reason
        );
        let stats = w.host.stats(w.now);
        assert_eq!(stats.datagram_size, expected_datagram, "ceiling={ceiling}");
        assert_eq!(stats.mtu_step_downs, expected_steps, "ceiling={ceiling}");
        assert_eq!(
            w.viewer.datagram_size(),
            expected_datagram,
            "ceiling={ceiling}"
        );
        assert!(
            w.delivered.len() > delivered_before + 30,
            "ceiling={ceiling}: delivered={} before={delivered_before}",
            w.delivered.len()
        );
    }
}

#[test]
fn host_observed_tailscale_derp_engages_relayed_profile_for_pinned_viewer_without_reports() {
    let entries = [entry(PathClass::Tailscale, tailnet())];
    let mut w = world(&entries);
    w.host.enable_quality(w.now);
    w.host.set_capture(
        w.now,
        crate::host::Capture {
            native_width: 2560,
            native_height: 1600,
            fit_width: 2560,
            fit_height: 1600,
            width: 2560,
            height: 1600,
            rate_hz: 120,
        },
    );
    w.host.set_quality(
        w.now,
        rdx_input::quality::Request {
            manual: false,
            network_expensive: false,
            network_constrained: false,
            sound_may_reduce: false,
            serial: 1,
            scale_permille: 1000,
            priority: 2,
            max_fps: 0,
            max_bitrate_kbps: 0,
            report: None,
        },
    );
    w.host
        .set_host_tailscale_route(w.now, Some(crate::host::TailscaleRoute::Relayed));
    w.offer_standalone(BINDING, DATAGRAM_LAN);
    presents(&mut w);
    w.run_for(2 * SECOND);

    let last_quality_state = |w: &World| {
        w.actions
            .iter()
            .rev()
            .find_map(|(_, action)| match action {
                crate::host::HostAction::QualityState(state) => Some(*state),
                _ => None,
            })
            .expect("quality state")
    };

    let relayed_state = last_quality_state(&w);
    assert_eq!(
        relayed_state.condition,
        rdx_input::quality::Condition::Relayed
    );
    assert!(relayed_state.ceiling_kbps <= QUALITY_RELAYED_CEILING / 1000);
    assert!(relayed_state.fps_cap <= QUALITY_RELAYED_FPS);

    w.host
        .set_host_tailscale_route(w.now, Some(crate::host::TailscaleRoute::PeerRelay));
    w.run_for(2 * SECOND);
    let peer_relay_state = last_quality_state(&w);
    assert_ne!(
        peer_relay_state.condition,
        rdx_input::quality::Condition::Relayed
    );
    assert!(peer_relay_state.ceiling_kbps > QUALITY_RELAYED_CEILING / 1000);
    assert_eq!(peer_relay_state.fps_cap, 120);
}
