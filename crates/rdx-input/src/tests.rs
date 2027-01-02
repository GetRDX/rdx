use super::*;

#[derive(Default)]
struct Sink {
    actions: Vec<Action>,
    failures: BTreeSet<usize>,
}
impl InputSink for Sink {
    type Error = usize;
    fn emit(&mut self, action: Action) -> Result<(), Self::Error> {
        self.actions.push(action);
        let count = self.actions.len();
        if self.failures.contains(&count) {
            Err(count)
        } else {
            Ok(())
        }
    }
}

/// Records the two paths apart: viewer input goes through `emit`, and a lease end's releases
/// through `released`.
#[derive(Default)]
struct ReleaseSink {
    emitted: Vec<Action>,
    released: Vec<Action>,
}

impl InputSink for ReleaseSink {
    type Error = ();
    fn emit(&mut self, action: Action) -> Result<(), Self::Error> {
        self.emitted.push(action);
        Ok(())
    }
    fn released(&mut self, action: Action) -> Result<(), Self::Error> {
        self.released.push(action);
        Ok(())
    }
}

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}
fn wire(grant: Grant, sequence: u64, kind: u8, body: &[u8]) -> Vec<u8> {
    let mut bytes = b"RDXI\x01".to_vec();
    bytes.push(kind);
    bytes.extend_from_slice(&grant.epoch.0.to_be_bytes());
    bytes.extend_from_slice(&grant.token.0.to_be_bytes());
    bytes.extend_from_slice(&sequence.to_be_bytes());
    bytes.extend_from_slice(body);
    bytes
}
fn active() -> (Controller<Sink>, Grant) {
    let mut controller = Controller::new(SessionEpoch::new(42).unwrap(), Sink::default());
    let grant = controller.tick(ms(0)).unwrap().unwrap();
    controller.receive(&wire(grant, 1, 1, &[]), ms(0)).unwrap();
    (controller, grant)
}
fn key(transition: KeyTransition) -> Action {
    Action::Key {
        key: PhysicalKey::new(4).unwrap(),
        transition,
    }
}

/// A lease end posts the held key's release through `released`, never `emit`: a host that
/// counts input must not count its own release as input the viewer sent.
#[test]
fn a_lease_end_releases_held_input_through_the_release_path() {
    let mut controller = Controller::new(SessionEpoch::new(42).unwrap(), ReleaseSink::default());
    // Arm the lease and press a key the viewer sent.
    let grant = controller.tick(ms(0)).unwrap().unwrap();
    controller.receive(&wire(grant, 1, 1, &[]), ms(0)).unwrap();
    controller
        .receive(&wire(grant, 2, 6, &[0, 4, 1]), ms(0))
        .unwrap();

    controller.revoke_lease(ms(10)).unwrap();

    assert_eq!(controller.sink.emitted, [key(KeyTransition::Down)]);
    assert_eq!(controller.sink.released, [key(KeyTransition::Up)]);
}

fn unhex(value: &str) -> Vec<u8> {
    value
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}
fn event_point(event: &serde_json::Value) -> Point {
    Point {
        x: event["x"].as_u64().unwrap().try_into().unwrap(),
        y: event["y"].as_u64().unwrap().try_into().unwrap(),
    }
}
fn event_button(event: &serde_json::Value) -> Button {
    match event["button"].as_u64().unwrap() {
        0 => Button::Primary,
        1 => Button::Secondary,
        2 => Button::Middle,
        3 => Button::Back,
        4 => Button::Forward,
        _ => panic!(),
    }
}
fn event_transition(event: &serde_json::Value) -> KeyTransition {
    match event["transition"].as_str().unwrap() {
        "up" => KeyTransition::Up,
        "down" => KeyTransition::Down,
        "repeat" => KeyTransition::Repeat,
        _ => panic!(),
    }
}
fn expected_message(event: &serde_json::Value) -> Message {
    match event["kind"].as_str().unwrap() {
        "reset" => Message::Reset,
        "heartbeat" => Message::Heartbeat,
        "release" => Message::Release,
        "move" => Message::Input(Action::Move(event_point(event))),
        "button" => Message::Input(Action::Button {
            button: event_button(event),
            edge: if event["down"].as_bool().unwrap() {
                Edge::Down
            } else {
                Edge::Up
            },
            point: event_point(event),
        }),
        "key" => Message::Input(Action::Key {
            key: PhysicalKey::new(event["usage"].as_u64().unwrap().try_into().unwrap()).unwrap(),
            transition: event_transition(event),
        }),
        "wheel" => Message::Input(Action::Wheel {
            point: event_point(event),
            horizontal: event["dx"].as_i64().unwrap().try_into().unwrap(),
            vertical: event["dy"].as_i64().unwrap().try_into().unwrap(),
        }),
        _ => panic!(),
    }
}

#[test]
fn shared_wire_vectors_preserve_u64_and_exact_shapes() {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../fixtures/input-wire.json")).unwrap();
    let epoch = fixture["epoch"].as_str().unwrap().parse().unwrap();
    let token = fixture["token"].as_str().unwrap().parse().unwrap();
    let grant = Grant {
        epoch: SessionEpoch(epoch),
        token: LeaseToken(token),
    };
    assert_eq!(
        grant.encode().as_slice(),
        unhex(fixture["grant_hex"].as_str().unwrap())
    );
    for vector in fixture["vectors"].as_array().unwrap() {
        let bytes = unhex(vector["hex"].as_str().unwrap());
        let packet = Packet::decode(&bytes).unwrap();
        assert_eq!(packet.epoch().get(), epoch);
        assert_eq!(packet.token().get(), token);
        assert_eq!(
            packet.sequence(),
            vector["sequence"].as_str().unwrap().parse::<u64>().unwrap()
        );
        let event = &vector["event"];
        let expected = expected_message(event);
        assert_eq!(packet.message(), expected);
        for length in 0..bytes.len() {
            assert!(Packet::decode(&bytes[..length]).is_err());
        }
        let mut extra = bytes.clone();
        extra.push(0);
        assert!(Packet::decode(&extra).is_err());
    }
}

#[test]
fn rejects_untrusted_fields_before_dispatch() {
    let (_, grant) = active();
    for (kind, body) in [
        (5, vec![5, 1, 0, 0, 0, 0]),
        (5, vec![0, 2, 0, 0, 0, 0]),
        (6, vec![0, 3, 1]),
        (6, vec![0, 0x74, 1]),
        (6, vec![0, 4, 3]),
        (7, vec![0, 0, 0, 0, 0x10, 1, 0, 0]),
    ] {
        assert!(matches!(
            Packet::decode(&wire(grant, 1, kind, &body)),
            Err(ParseError::Field)
        ));
    }
    assert!(Packet::decode(&wire(grant, 0, 1, &[])).is_err());
    let mut bytes = wire(grant, 1, 1, &[]);
    bytes[4] = 2;
    assert!(matches!(Packet::decode(&bytes), Err(ParseError::Header)));
}

#[test]
fn taps_repeats_and_duplicates_have_precise_edges() {
    let (mut controller, grant) = active();
    for (sequence, body) in [
        (2, [0, 4, 2]),
        (3, [0, 4, 1]),
        (4, [0, 4, 1]),
        (5, [0, 4, 2]),
        (6, [0, 4, 0]),
        (7, [0, 4, 0]),
    ] {
        controller
            .receive(&wire(grant, sequence, 6, &body), ms(10))
            .unwrap();
    }
    assert_eq!(
        controller.sink.actions,
        [
            key(KeyTransition::Down),
            key(KeyTransition::Repeat),
            key(KeyTransition::Up)
        ]
    );
    assert_eq!(
        controller.receive(&wire(grant, 3, 6, &[0, 4, 1]), ms(20)),
        Ok(ReceiveOutcome::Ignored)
    );
    controller.close().unwrap();
    assert_eq!(controller.sink.actions.len(), 3);
}

#[test]
fn fixed_expiry_beats_same_token_heartbeats_and_ten_second_backlog() {
    let (mut controller, grant) = active();
    controller
        .receive(&wire(grant, 2, 6, &[0, 4, 1]), ms(0))
        .unwrap();
    controller
        .receive(&wire(grant, 3, 2, &[]), ms(900))
        .unwrap();
    assert_eq!(
        controller.receive(&wire(grant, 4, 2, &[]), ms(1500)),
        Ok(ReceiveOutcome::Ignored)
    );
    assert_eq!(
        controller.sink.actions,
        [key(KeyTransition::Down), key(KeyTransition::Up)]
    );
    assert!(!controller.is_armed());
    assert_eq!(
        controller.receive(&wire(grant, 5, 6, &[0, 4, 1]), ms(10000)),
        Ok(ReceiveOutcome::Ignored)
    );
    let fresh = controller.tick(ms(10000)).unwrap().unwrap();
    assert_ne!(fresh.epoch, grant.epoch);
    assert_eq!(
        controller.receive(&wire(fresh, 1, 6, &[0, 4, 1]), ms(10000)),
        Ok(ReceiveOutcome::Ignored)
    );
    controller
        .receive(&wire(fresh, 1, 1, &[]), ms(10000))
        .unwrap();
    controller
        .receive(&wire(fresh, 2, 6, &[0, 4, 1]), ms(10000))
        .unwrap();
    assert_eq!(controller.sink.actions.len(), 3);
}

#[test]
fn inactivity_is_checked_before_queued_heartbeat() {
    let (mut controller, grant) = active();
    controller
        .receive(&wire(grant, 2, 6, &[0, 4, 1]), ms(0))
        .unwrap();
    assert_eq!(
        controller.receive(&wire(grant, 3, 2, &[]), ms(1000)),
        Ok(ReceiveOutcome::Ignored)
    );
    assert_eq!(
        controller.sink.actions.last(),
        Some(&key(KeyTransition::Up))
    );
}

#[test]
fn release_revokes_epoch_and_active_reset_cannot_interrupt_typing() {
    let (mut controller, grant) = active();
    controller
        .receive(&wire(grant, 2, 6, &[0, 4, 1]), ms(10))
        .unwrap();
    assert_eq!(
        controller.receive(&wire(grant, 3, 1, &[]), ms(20)),
        Ok(ReceiveOutcome::Ignored)
    );
    assert_eq!(controller.sink.actions.len(), 1);
    controller.receive(&wire(grant, 4, 3, &[]), ms(30)).unwrap();
    assert_eq!(
        controller.receive(&wire(grant, 5, 6, &[0, 4, 1]), ms(30)),
        Ok(ReceiveOutcome::Ignored)
    );
    assert_eq!(
        controller.sink.actions.last(),
        Some(&key(KeyTransition::Up))
    );
}

/// The sink is reached only while no lease is armed: a host re-points it after it revoked the
/// lease (the display-switch design, section 5), never under input the viewer holds.
#[test]
fn the_sink_is_reachable_only_while_no_lease_is_armed() {
    let (mut controller, _) = active();
    assert!(controller.sink_mut().is_none(), "armed");
    controller.revoke_lease(ms(10)).unwrap();
    assert!(controller.sink_mut().is_some(), "after the lease ended");
    let next = controller.tick(ms(10)).unwrap().unwrap();
    controller.receive(&wire(next, 1, 1, &[]), ms(10)).unwrap();
    assert!(controller.sink_mut().is_none(), "armed again");
}

/// A host that ends a Direct attempt revokes the lease itself, with no Release from the viewer:
/// what was held is let go, nothing stamped under the old epoch applies any more, and the very
/// next tick grants under a new epoch, so the next attempt does not wait out a grant interval.
#[test]
fn revoking_the_lease_releases_held_input_and_grants_under_a_new_epoch_at_once() {
    let (mut controller, grant) = active();
    controller
        .receive(&wire(grant, 2, 6, &[0, 4, 1]), ms(10))
        .unwrap();
    assert_eq!(controller.revoke_lease(ms(20)), Ok(()));
    assert_eq!(
        controller.sink.actions,
        [key(KeyTransition::Down), key(KeyTransition::Up)]
    );
    assert!(!controller.is_armed());
    for (sequence, kind, body) in [(3, 1, &[][..]), (4, 6, &[0, 5, 1][..]), (5, 2, &[][..])] {
        assert_eq!(
            controller.receive(&wire(grant, sequence, kind, body), ms(20)),
            Ok(ReceiveOutcome::Ignored),
            "kind {kind} under the revoked epoch"
        );
    }
    let next = controller
        .tick(ms(20))
        .unwrap()
        .expect("a grant at once, not a grant interval later");
    assert_eq!(next.epoch.get(), grant.epoch.get() + 1);
    assert_eq!(
        controller.receive(&wire(next, 1, 1, &[]), ms(20)),
        Ok(ReceiveOutcome::Applied)
    );
    assert_eq!(
        controller.receive(&wire(next, 2, 6, &[0, 5, 1]), ms(21)),
        Ok(ReceiveOutcome::Applied)
    );
    assert_eq!(controller.sink.actions.len(), 3);

    // A lease nobody armed is revoked too: the epoch a viewer may still hold a grant of ends.
    let mut idle = Controller::new(SessionEpoch::new(42).unwrap(), Sink::default());
    let unused = idle.tick(ms(0)).unwrap().unwrap();
    assert_eq!(idle.revoke_lease(ms(5)), Ok(()));
    assert_eq!(
        idle.receive(&wire(unused, 1, 1, &[]), ms(5)),
        Ok(ReceiveOutcome::Ignored)
    );
    assert_eq!(idle.tick(ms(5)).unwrap().unwrap().epoch.get(), 43);
    assert_eq!(idle.close(), Ok(()));
    assert_eq!(idle.revoke_lease(ms(6)), Err(ControlError::Closed));

    // A lease that ran out before the host heard of the attempt's end is revoked once, not twice.
    let (mut expired, grant) = active();
    assert_eq!(expired.revoke_lease(ms(5000)), Ok(()));
    let next = expired.tick(ms(5000)).unwrap().unwrap();
    assert_eq!(next.epoch.get(), grant.epoch.get() + 1);
}

#[test]
fn failed_down_is_released_and_failed_cleanup_attempts_every_held_input() {
    let (mut controller, grant) = active();
    controller.sink.failures.insert(1);
    assert_eq!(
        controller.receive(&wire(grant, 2, 6, &[0, 4, 1]), ms(10)),
        Err(ControlError::Sink(1))
    );
    assert_eq!(
        controller.sink.actions,
        [key(KeyTransition::Down), key(KeyTransition::Up)]
    );
    assert_eq!(controller.tick(ms(20)), Err(ControlError::Closed));
    let (mut controller, grant) = active();
    controller
        .receive(&wire(grant, 2, 6, &[0, 4, 1]), ms(10))
        .unwrap();
    controller
        .receive(&wire(grant, 3, 6, &[0, 0xe1, 1]), ms(10))
        .unwrap();
    controller
        .receive(&wire(grant, 4, 5, &[0, 1, 0, 8, 0, 9]), ms(10))
        .unwrap();
    controller.sink.failures.insert(4);
    assert_eq!(controller.close(), Err(ControlError::Sink(4)));
    assert_eq!(controller.sink.actions.len(), 6);
    assert_eq!(controller.sink.actions[3], key(KeyTransition::Up));
    assert_eq!(
        controller.sink.actions[4],
        Action::Button {
            button: Button::Primary,
            edge: Edge::Up,
            point: Point { x: 8, y: 9 },
        }
    );
    assert_eq!(
        controller.sink.actions[5],
        Action::Key {
            key: PhysicalKey::new(0xe1).unwrap(),
            transition: KeyTransition::Up,
        }
    );
    assert!(controller.cleanup_uncertain());
    controller.close().unwrap();
    assert!(controller.cleanup_uncertain());
}

#[test]
fn malformed_packet_clock_rewind_and_held_limit_close_and_release() {
    let (mut controller, grant) = active();
    controller
        .receive(&wire(grant, 2, 6, &[0, 4, 1]), ms(10))
        .unwrap();
    assert!(matches!(
        controller.receive(b"bad", ms(10)),
        Err(ControlError::Protocol(_))
    ));
    assert_eq!(
        controller.sink.actions.last(),
        Some(&key(KeyTransition::Up))
    );
    let (mut controller, grant) = active();
    controller
        .receive(&wire(grant, 2, 6, &[0, 4, 1]), ms(10))
        .unwrap();
    assert_eq!(controller.tick(ms(9)), Err(ControlError::ClockReversed));
    assert_eq!(
        controller.sink.actions.last(),
        Some(&key(KeyTransition::Up))
    );
    let (mut controller, grant) = active();
    for usage in 4..68 {
        controller
            .receive(&wire(grant, u64::from(usage), 6, &[0, usage, 1]), ms(0))
            .unwrap();
    }
    assert_eq!(
        controller.receive(&wire(grant, 68, 6, &[0, 68, 1]), ms(0)),
        Err(ControlError::HeldKeyLimit)
    );
    assert_eq!(controller.sink.actions.len(), 128);
}

#[test]
fn grants_remain_bounded_and_drop_releases_held_input() {
    let mut controller = Controller::new(SessionEpoch::new(1).unwrap(), Sink::default());
    for time in (0..10000).step_by(250) {
        controller.tick(ms(time)).unwrap();
        assert!(controller.grants.len() <= 6);
    }
    use std::{cell::RefCell, rc::Rc};
    struct Shared(Rc<RefCell<Vec<Action>>>);
    impl InputSink for Shared {
        type Error = ();
        fn emit(&mut self, action: Action) -> Result<(), ()> {
            self.0.borrow_mut().push(action);
            Ok(())
        }
    }
    let actions = Rc::new(RefCell::new(Vec::new()));
    {
        let mut controller =
            Controller::new(SessionEpoch::new(1).unwrap(), Shared(actions.clone()));
        let grant = controller.tick(ms(0)).unwrap().unwrap();
        controller.receive(&wire(grant, 1, 1, &[]), ms(0)).unwrap();
        controller
            .receive(&wire(grant, 2, 6, &[0, 4, 1]), ms(0))
            .unwrap();
    }
    assert_eq!(
        *actions.borrow(),
        [key(KeyTransition::Down), key(KeyTransition::Up)]
    );
}

#[test]
fn duplicate_button_down_does_not_relocate_cleanup() {
    let (mut controller, grant) = active();
    controller
        .receive(&wire(grant, 2, 5, &[0, 1, 0, 12, 0, 34]), ms(10))
        .unwrap();
    controller
        .receive(&wire(grant, 3, 5, &[0, 1, 0, 99, 0, 88]), ms(20))
        .unwrap();
    controller.close().unwrap();
    assert_eq!(
        controller.sink.actions,
        [
            Action::Button {
                button: Button::Primary,
                edge: Edge::Down,
                point: Point { x: 12, y: 34 }
            },
            Action::Button {
                button: Button::Primary,
                edge: Edge::Up,
                point: Point { x: 12, y: 34 }
            },
        ]
    );
}

#[derive(Default)]
struct DeadlineSink {
    authority: Vec<Authority>,
    scoped: Vec<(Action, Duration)>,
    cleanup: Vec<Action>,
    reject_authority: bool,
}
impl InputSink for DeadlineSink {
    type Error = ();
    fn emit(&mut self, action: Action) -> Result<(), ()> {
        self.cleanup.push(action);
        Ok(())
    }
    fn authority(&mut self, authority: Authority) -> Result<(), ()> {
        if self.reject_authority && !matches!(authority, Authority::Revoked) {
            return Err(());
        }
        self.authority.push(authority);
        Ok(())
    }
    fn emit_before(&mut self, action: Action, deadline: Duration) -> Result<(), ()> {
        self.scoped.push((action, deadline));
        Ok(())
    }
}

#[test]
fn accepted_authority_and_heartbeat_forward_actual_clipped_deadlines() {
    let mut controller = Controller::new(SessionEpoch::new(42).unwrap(), DeadlineSink::default());
    let grant = controller.tick(ms(0)).unwrap().unwrap();
    controller.receive(&wire(grant, 1, 1, &[]), ms(0)).unwrap();
    controller
        .receive(&wire(grant, 2, 6, &[0, 4, 1]), ms(100))
        .unwrap();
    controller
        .receive(&wire(grant, 3, 2, &[]), ms(1000))
        .unwrap();
    assert_eq!(
        controller.sink.authority,
        [
            Authority::Reset { deadline: ms(1000) },
            Authority::Renew { deadline: ms(1100) },
            Authority::Renew { deadline: ms(1500) }
        ]
    );
    assert_eq!(
        controller.sink.scoped,
        [(key(KeyTransition::Down), ms(1100))]
    );
    assert_eq!(
        controller
            .receive(&wire(grant, 3, 2, &[]), ms(1100))
            .unwrap(),
        ReceiveOutcome::Ignored
    );
    assert_eq!(controller.sink.authority.len(), 3);
    controller.tick(ms(1500)).unwrap();
    assert_eq!(controller.sink.cleanup, [key(KeyTransition::Up)]);
    assert_eq!(controller.sink.authority.last(), Some(&Authority::Revoked));
}

#[test]
fn rejected_native_authority_closes_and_releases_without_scoped_cleanup() {
    let mut controller = Controller::new(SessionEpoch::new(42).unwrap(), DeadlineSink::default());
    let grant = controller.tick(ms(0)).unwrap().unwrap();
    controller.receive(&wire(grant, 1, 1, &[]), ms(0)).unwrap();
    controller
        .receive(&wire(grant, 2, 6, &[0, 4, 1]), ms(1))
        .unwrap();
    controller.sink.reject_authority = true;
    assert_eq!(
        controller.receive(&wire(grant, 3, 2, &[]), ms(2)),
        Err(ControlError::Sink(()))
    );
    assert_eq!(controller.sink.cleanup, [key(KeyTransition::Up)]);
    assert_eq!(controller.sink.scoped.len(), 1);
    assert!(!controller.is_armed());
}

#[test]
fn older_valid_grant_shortens_authority_and_empty_release_allows_fresh_reset() {
    let mut controller = Controller::new(SessionEpoch::new(42).unwrap(), DeadlineSink::default());
    let older = controller.tick(ms(0)).unwrap().unwrap();
    controller.receive(&wire(older, 1, 1, &[]), ms(0)).unwrap();
    let newer = controller.tick(ms(700)).unwrap().unwrap();
    controller
        .receive(&wire(newer, 2, 2, &[]), ms(700))
        .unwrap();
    controller
        .receive(&wire(older, 3, 2, &[]), ms(800))
        .unwrap();
    assert_eq!(
        controller.sink.authority.last(),
        Some(&Authority::Renew { deadline: ms(1500) })
    );
    assert_eq!(
        controller.sink.authority[1],
        Authority::Renew { deadline: ms(1700) }
    );
    controller
        .receive(&wire(newer, 4, 3, &[]), ms(810))
        .unwrap();
    assert_eq!(controller.sink.authority.last(), Some(&Authority::Revoked));
    let fresh = controller.tick(ms(810)).unwrap().unwrap();
    controller
        .receive(&wire(fresh, 1, 1, &[]), ms(810))
        .unwrap();
    assert_eq!(
        controller.sink.authority.last(),
        Some(&Authority::Reset { deadline: ms(1810) })
    );
}

#[test]
fn back_and_forward_buttons_round_trip_and_release_on_expiry() {
    let mut controller = Controller::new(SessionEpoch::new(42).unwrap(), ReleaseSink::default());
    let grant = controller.tick(ms(0)).unwrap().unwrap();
    controller.receive(&wire(grant, 1, 1, &[]), ms(0)).unwrap();

    let point = Point { x: 1200, y: 3400 };
    let back_down = crate::viewer::encode(
        grant,
        2,
        Message::Input(Action::Button {
            button: Button::Back,
            edge: Edge::Down,
            point,
        }),
    )
    .unwrap();
    assert_eq!(back_down.as_bytes()[30], 3);
    assert_eq!(
        Packet::decode(back_down.as_bytes()).unwrap().message(),
        Message::Input(Action::Button {
            button: Button::Back,
            edge: Edge::Down,
            point,
        })
    );
    controller.receive(back_down.as_bytes(), ms(10)).unwrap();

    let forward_down = crate::viewer::encode(
        grant,
        3,
        Message::Input(Action::Button {
            button: Button::Forward,
            edge: Edge::Down,
            point,
        }),
    )
    .unwrap();
    assert_eq!(forward_down.as_bytes()[30], 4);
    assert_eq!(
        Packet::decode(forward_down.as_bytes()).unwrap().message(),
        Message::Input(Action::Button {
            button: Button::Forward,
            edge: Edge::Down,
            point,
        })
    );
    controller.receive(forward_down.as_bytes(), ms(20)).unwrap();

    let unknown = wire(grant, 4, 5, &[5, 1, 0, 10, 0, 20]);
    assert_eq!(Packet::decode(&unknown).err(), Some(ParseError::Field));

    controller.tick(ms(2000)).unwrap();
    assert_eq!(
        controller.sink.released,
        [
            Action::Button {
                button: Button::Back,
                edge: Edge::Up,
                point,
            },
            Action::Button {
                button: Button::Forward,
                edge: Edge::Up,
                point,
            },
        ]
    );
}
