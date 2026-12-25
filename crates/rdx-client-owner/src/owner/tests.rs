use super::*;

pub(super) fn runner() -> SessionRunner {
    Arc::new(|_| Box::pin(async { panic!("unexpected admitted session in owner unit test") }))
}

struct Fixture {
    runtime: Runtime,
    first: AttemptKey,
    second: AttemptKey,
    window: WindowBinding,
    peer: PeerIdentity,
    input: mpsc::Receiver<Result<Input, ()>>,
    parent: mpsc::Receiver<Outbound<ParentEvent>>,
}

fn attempt(
    connection: ConnectionId,
    peer: PeerIdentity,
) -> (Attempt, mpsc::Receiver<Result<Input, ()>>) {
    let (input, receive) = mpsc::channel(QUEUE);
    let (stop, _) = watch::channel(false);
    (
        Attempt {
            origin: AttemptOrigin::Terminal(connection),
            input: Some(input),
            code: None,
            stop,
            peer: Some(peer),
            instance: None,
            authentication_failed: false,
            window: None,
            stopping: false,
            native: None,
            step: None,
        },
        receive,
    )
}

impl Fixture {
    fn expired_before_reconciliation() -> Self {
        let start = Instant::now() - Duration::from_secs(6);
        Self::new(start, start + Duration::from_secs(4), RequestMode::Direct)
    }

    fn new(start: Instant, later: Instant, mode: RequestMode) -> Self {
        let mut owner = Owner::new().unwrap();
        let connection = owner.accept_terminal(start).unwrap();
        let first = owner
            .open(connection, RequestId::new().unwrap(), mode, start)
            .unwrap();
        let window = WindowBinding {
            window: WindowId::new().unwrap(),
            renderer: RendererEpoch(1),
        };
        owner
            .authenticated_admission(first, window, start + Duration::from_secs(45), start)
            .unwrap();
        let other = owner.accept_terminal(later).unwrap();
        let second = owner
            .open(other, RequestId::new().unwrap(), RequestMode::Direct, later)
            .unwrap();
        let peer = synthetic_tailscale_peer();
        let (mut first_attempt, input) = attempt(connection, peer.clone());
        first_attempt.window = Some(window);
        let (second_attempt, _) = attempt(other, peer.clone());
        let (events, _) = mpsc::channel(128);
        let (session_events, _) = mpsc::channel(64);
        let (parent_send, parent) = mpsc::channel(QUEUE);
        let (parent_stop, _) = watch::channel(false);
        let runtime = Runtime {
            owner,
            terminals: HashMap::new(),
            attempts: HashMap::from([(first, first_attempt), (second, second_attempt)]),
            direct: HashMap::new(),
            tasks: JoinSet::new(),
            kinds: HashMap::new(),
            events,
            session_events,
            parent: parent_send,
            parent_stop,
            parent_alive: true,
            final_sent: false,
            accepted: true,
            helper: Arc::new(OnceCell::new()).into(),
            clipboard: Arc::new(Semaphore::new(1)),
            native: None,
            discovery: Default::default(),
            runner: runner(),
            request: DesktopRequest::default(),
            app: None,
            #[cfg(feature = "agent-mcp")]
            agents: Default::default(),
        };
        Self {
            runtime,
            first,
            second,
            window,
            peer,
            input,
            parent,
        }
    }

    fn managed_active() -> (Self, mpsc::Receiver<Outbound<TerminalEvent>>) {
        let now = Instant::now();
        let mut fixture = Self::new(now, now, RequestMode::Managed);
        fixture
            .runtime
            .owner
            .window_ready(fixture.first, fixture.window, now)
            .unwrap();
        fixture
            .runtime
            .owner
            .first_frame(fixture.first, fixture.window, now)
            .unwrap();
        assert_eq!(
            fixture.runtime.owner.snapshot(fixture.first).unwrap().phase,
            AttemptPhase::Active
        );
        let connection = fixture.runtime.attempts[&fixture.first]
            .origin
            .terminal()
            .unwrap();
        let (output, terminal) = mpsc::channel(QUEUE);
        let (stop, _) = watch::channel(false);
        fixture.runtime.terminals.insert(
            connection,
            Terminal {
                output,
                stop,
                expires: now + Duration::from_secs(30),
                request: None,
                one_shot: false,
                result_query: false,
                has_steps: false,
            },
        );
        (fixture, terminal)
    }

    fn assert_closed(
        &mut self,
        terminal: &mut mpsc::Receiver<Outbound<TerminalEvent>>,
        expected: ViewerOutcome,
    ) {
        let TerminalEvent::Ended { attempt, outcome } = terminal.try_recv().unwrap().message else {
            panic!("expected terminal Ended event");
        };
        assert_eq!(attempt, self.first);
        assert_eq!(outcome, expected);
        let ParentEvent::AttemptClosed {
            attempt,
            outcome,
            reason,
        } = self.parent.try_recv().unwrap().message
        else {
            panic!("expected parent AttemptClosed event");
        };
        assert_eq!(attempt, self.first);
        assert_eq!(outcome, expected);
        assert_eq!(reason, None);
        assert!(terminal.try_recv().is_err());
        assert!(self.parent.try_recv().is_err());
    }
}

fn synthetic_tailscale_peer() -> PeerIdentity {
    PeerIdentity::Tailscale(rdx_session::NodeId::try_from("synthetic-node".to_string()).unwrap())
}

fn synthetic_lan_peer(byte: u8) -> PeerIdentity {
    let mut spki = [byte; 44];
    spki[..12].copy_from_slice(&[
        0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
    ]);
    serde_json::from_value(serde_json::json!({ "lan": spki.to_vec() })).unwrap()
}

fn direct_terminal_fixture() -> (
    Fixture,
    ConnectionId,
    mpsc::Receiver<Outbound<TerminalEvent>>,
) {
    let now = Instant::now();
    let mut fixture = Fixture::new(now, now, RequestMode::Direct);
    let connection = fixture.runtime.attempts[&fixture.second]
        .origin
        .terminal()
        .unwrap();
    let (output, terminal) = mpsc::channel(QUEUE);
    let (stop, _) = watch::channel(false);
    fixture.runtime.terminals.insert(
        connection,
        Terminal {
            output,
            stop,
            expires: now + Duration::from_secs(30),
            request: None,
            one_shot: false,
            result_query: false,
            has_steps: false,
        },
    );
    (fixture, connection, terminal)
}

#[tokio::test]
async fn unknown_lan_route_does_not_request_code_before_saved_pairing_lookup() {
    let (mut fixture, connection, mut terminal) = direct_terminal_fixture();
    fixture.runtime.start(
        AttemptOrigin::Terminal(connection),
        fixture.second,
        Target::Lan {
            route: "192.0.2.7:49379".into(),
            saved: None,
            expected_instance: None,
        },
        None,
    );
    while let Ok(message) = terminal.try_recv() {
        assert!(!matches!(message.message, TerminalEvent::NeedCode { .. }));
    }
}

#[tokio::test]
async fn pairing_decision_requests_one_code_from_live_terminal() {
    let (mut fixture, _, mut terminal) = direct_terminal_fixture();
    let (answer, result) = oneshot::channel();
    fixture
        .runtime
        .session_event(fixture.second, SessionEvent::PairingRequired(answer));
    assert!(result.await.unwrap());
    assert!(matches!(
        terminal.try_recv().unwrap().message,
        TerminalEvent::NeedCode { attempt, .. } if attempt == fixture.second
    ));
    assert!(terminal.try_recv().is_err());
}

fn direct_lan_fixture() -> (
    Fixture,
    mpsc::Receiver<Outbound<TerminalEvent>>,
    rdx_control::HostInstance,
) {
    let (mut fixture, terminal, instance, connection) = direct_lan_fixture_open_terminal();
    fixture
        .runtime
        .owner
        .terminal_eof(connection, Instant::now());
    fixture.runtime.terminals.remove(&connection);
    (fixture, terminal, instance)
}

fn direct_lan_fixture_open_terminal() -> (
    Fixture,
    mpsc::Receiver<Outbound<TerminalEvent>>,
    rdx_control::HostInstance,
    ConnectionId,
) {
    let target = Target::Lan {
        route: "192.0.2.7:49379".into(),
        saved: None,
        expected_instance: None,
    };
    direct_fixture_open_terminal(target, synthetic_lan_peer(7), None, None)
}

/// A window that owns its session with the host `peer` at `target`, opened for `display`: the
/// terminal that opened the attempt has released it to the window, and is still connected.
fn direct_fixture_open_terminal(
    target: Target,
    peer: PeerIdentity,
    display: Option<u8>,
    app: Option<String>,
) -> (
    Fixture,
    mpsc::Receiver<Outbound<TerminalEvent>>,
    rdx_control::HostInstance,
    ConnectionId,
) {
    let now = Instant::now();
    let mut fixture = Fixture::new(now, now, RequestMode::Direct);
    let connection = fixture.runtime.attempts[&fixture.first]
        .origin
        .terminal()
        .unwrap();
    let instance: rdx_control::HostInstance = "07".repeat(32).parse().unwrap();
    fixture.peer = peer;
    fixture
        .runtime
        .attempts
        .get_mut(&fixture.first)
        .unwrap()
        .peer = Some(fixture.peer.clone());
    fixture
        .runtime
        .attempts
        .get_mut(&fixture.first)
        .unwrap()
        .instance = Some(instance.clone());
    let (output, terminal) = mpsc::channel(QUEUE);
    let (stop, _) = watch::channel(false);
    fixture.runtime.terminals.insert(
        connection,
        Terminal {
            output,
            stop,
            expires: now + Duration::from_secs(30),
            request: Some(Request {
                key: fixture.first,
                target,
                baseline: None,
                display,
                app,
            }),
            one_shot: false,
            result_query: false,
            has_steps: false,
        },
    );
    fixture
        .runtime
        .session_event(fixture.first, SessionEvent::Saved([8; 16]));
    fixture
        .runtime
        .owner
        .window_ready(fixture.first, fixture.window, now)
        .unwrap();
    fixture
        .runtime
        .owner
        .first_frame(fixture.first, fixture.window, now)
        .unwrap();
    let transfer = fixture
        .runtime
        .owner
        .propose_transfer(fixture.first, now)
        .unwrap();
    fixture
        .runtime
        .owner
        .window_accepts_ownership(
            fixture.first,
            fixture.window,
            transfer,
            RecoveryLimit::default(),
            now,
        )
        .unwrap();
    fixture.runtime.terminal_command(
        connection,
        TerminalCommand::Release {
            attempt: fixture.first,
            transfer,
        },
    );
    assert_eq!(
        fixture
            .runtime
            .owner
            .snapshot(fixture.first)
            .unwrap()
            .ownership,
        Ownership::GuiOwned
    );
    (fixture, terminal, instance, connection)
}

fn finish_direct_loss(fixture: &mut Fixture) {
    fixture.runtime.parent_command(ParentCommand::WindowInput {
        attempt: fixture.first,
        window: fixture.window,
        input: WindowInput::ConnectionLost {},
    });
    fixture.runtime.finished(TaskResult::Session(
        fixture.first,
        ViewerOutcome::IntentionalDisconnect,
        None,
    ));
    assert!(matches!(
        fixture.parent.try_recv().unwrap().message,
        ParentEvent::RecoveryWaiting { origin, attempt }
            if origin == fixture.first && attempt == fixture.first
    ));
    assert!(fixture.parent.try_recv().is_err());
}

#[test]
fn adapter_fences_observation_and_admission_after_reducer_expiry_before_reconcile() {
    for admitted in [false, true] {
        let mut fixture = Fixture::expired_before_reconciliation();
        let (answer, mut receive) = oneshot::channel();
        let event = if admitted {
            SessionEvent::Admitted {
                peer: fixture.peer.clone(),
                answer,
            }
        } else {
            SessionEvent::Observed {
                instance: "a".repeat(64).parse().unwrap(),
                peer: fixture.peer.clone(),
                answer,
            }
        };
        assert!(!fixture.runtime.attempts[&fixture.first].stopping);
        assert_ne!(
            fixture.runtime.owner.snapshot(fixture.first).unwrap().phase,
            AttemptPhase::Stopping
        );
        fixture.runtime.session_event(fixture.second, event);
        assert_eq!(receive.try_recv(), Ok(false));
        let second = fixture.runtime.owner.snapshot(fixture.second).unwrap();
        assert_ne!(second.phase, AttemptPhase::Stopping);
        assert_eq!(second.window, None);
        assert_eq!(
            fixture.runtime.owner.snapshot(fixture.first).unwrap().phase,
            AttemptPhase::Stopping
        );
        assert!(!fixture.runtime.attempts[&fixture.first].stopping);
        assert!(fixture.parent.try_recv().is_err());
        assert!(!fixture.runtime.helper.is_held());
        assert!(fixture.runtime.tasks.is_empty());
    }
}

#[test]
fn adapter_does_not_queue_clipboard_or_media_input_after_terminal_lease_expiry() {
    for input in [
        WindowInput::ClipboardStart {
            direction: ClipboardDirection::Send,
        },
        WindowInput::MediaState { connected: true },
    ] {
        let mut fixture = Fixture::expired_before_reconciliation();
        fixture.runtime.parent_command(ParentCommand::WindowInput {
            attempt: fixture.first,
            window: fixture.window,
            input,
        });
        assert_eq!(
            fixture.runtime.owner.snapshot(fixture.first).unwrap().phase,
            AttemptPhase::Stopping
        );
        assert!(matches!(
            fixture.input.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert!(fixture.runtime.attempts[&fixture.first].input.is_some());
        assert!(!fixture.runtime.helper.is_held());
        assert!(fixture.runtime.tasks.is_empty());
    }
}

#[test]
fn adapter_reports_connection_loss_after_owner_requested_cleanup_and_then_allows_retry() {
    let (mut fixture, mut terminal) = Fixture::managed_active();
    let connection = fixture.runtime.attempts[&fixture.first]
        .origin
        .terminal()
        .unwrap();
    let stop = fixture.runtime.attempts[&fixture.first].stop.subscribe();
    fixture.runtime.parent_command(ParentCommand::WindowInput {
        attempt: fixture.first,
        window: fixture.window,
        input: WindowInput::ConnectionLost {},
    });
    assert_eq!(
        fixture
            .runtime
            .owner
            .snapshot(fixture.first)
            .unwrap()
            .stop_reason,
        Some(StopReason::AdmissionLost)
    );
    assert!(fixture.runtime.peer_fenced(fixture.second, &fixture.peer));
    fixture.runtime.reconcile();
    assert!(*stop.borrow());
    assert!(fixture.runtime.attempts[&fixture.first].input.is_none());
    assert!(matches!(
        terminal.try_recv().unwrap().message,
        TerminalEvent::Progress { attempt, phase: AttemptPhase::Stopping }
            if attempt == fixture.first
    ));
    assert!(terminal.try_recv().is_err());
    assert!(fixture.parent.try_recv().is_err());
    assert_eq!(
        fixture
            .runtime
            .owner
            .managed_retry(connection, fixture.first, Instant::now()),
        Err(Error::State)
    );

    fixture.runtime.finished(TaskResult::Session(
        fixture.first,
        ViewerOutcome::IntentionalDisconnect,
        None,
    ));
    fixture.assert_closed(&mut terminal, ViewerOutcome::ConnectionLost);
    assert!(!fixture.runtime.attempts.contains_key(&fixture.first));
    assert!(fixture.runtime.owner.snapshot(fixture.first).is_none());
    assert!(!fixture.runtime.peer_fenced(fixture.second, &fixture.peer));
    let retry = fixture
        .runtime
        .owner
        .managed_retry(connection, fixture.first, Instant::now())
        .unwrap();
    assert_ne!(retry, fixture.first);
}

#[test]
fn adapter_preserves_session_outcomes_after_owner_requested_connection_loss() {
    for outcome in [
        ViewerOutcome::RemoteEnded,
        ViewerOutcome::ConnectionLost,
        ViewerOutcome::Fatal,
        ViewerOutcome::CleanupUncertain,
    ] {
        let (mut fixture, mut terminal) = Fixture::managed_active();
        let connection = fixture.runtime.attempts[&fixture.first]
            .origin
            .terminal()
            .unwrap();
        fixture.runtime.parent_command(ParentCommand::WindowInput {
            attempt: fixture.first,
            window: fixture.window,
            input: WindowInput::ConnectionLost {},
        });
        fixture.runtime.reconcile();
        assert!(matches!(
            terminal.try_recv().unwrap().message,
            TerminalEvent::Progress {
                phase: AttemptPhase::Stopping,
                ..
            }
        ));
        fixture
            .runtime
            .finished(TaskResult::Session(fixture.first, outcome, None));
        fixture.assert_closed(&mut terminal, outcome);
        let uncertain = outcome == ViewerOutcome::CleanupUncertain;
        assert_eq!(
            fixture.runtime.attempts.contains_key(&fixture.first),
            uncertain
        );
        assert_eq!(
            fixture.runtime.peer_fenced(fixture.second, &fixture.peer),
            uncertain
        );
        if uncertain {
            assert_eq!(
                fixture.runtime.owner.snapshot(fixture.first).unwrap().phase,
                AttemptPhase::Stopping
            );
            assert_eq!(
                fixture
                    .runtime
                    .owner
                    .managed_retry(connection, fixture.first, Instant::now()),
                Err(Error::State)
            );
        }
    }
}

#[test]
fn adapter_preserves_intentional_disconnect_without_owner_connection_loss() {
    for disconnect in [false, true] {
        let (mut fixture, mut terminal) = Fixture::managed_active();
        if disconnect {
            fixture.runtime.parent_command(ParentCommand::WindowInput {
                attempt: fixture.first,
                window: fixture.window,
                input: WindowInput::Disconnect {},
            });
            fixture.runtime.reconcile();
            assert_eq!(
                fixture
                    .runtime
                    .owner
                    .snapshot(fixture.first)
                    .unwrap()
                    .stop_reason,
                Some(StopReason::WindowClosed)
            );
            assert!(matches!(
                terminal.try_recv().unwrap().message,
                TerminalEvent::Progress {
                    phase: AttemptPhase::Stopping,
                    ..
                }
            ));
        }
        fixture.runtime.finished(TaskResult::Session(
            fixture.first,
            ViewerOutcome::IntentionalDisconnect,
            None,
        ));
        fixture.assert_closed(&mut terminal, ViewerOutcome::IntentionalDisconnect);
        assert!(!fixture.runtime.attempts.contains_key(&fixture.first));
    }
}

#[tokio::test]
async fn direct_gui_retry_keeps_saved_lan_authority_after_terminal_eof_without_code_prompt() {
    let (mut fixture, mut terminal, instance) = direct_lan_fixture();
    assert!(matches!(
        terminal.try_recv().unwrap().message,
        TerminalEvent::Transferred { .. }
    ));
    let context = &fixture.runtime.direct[&fixture.first];
    assert_eq!(context.peer, fixture.peer);
    assert_eq!(context.instance, instance);
    assert!(matches!(
        &context.target,
        Target::Lan {
            saved,
            expected_instance: Some(expected),
            ..
        } if saved == &Some([8; 16]) && expected == &instance
    ));
    finish_direct_loss(&mut fixture);
    let waiting = fixture
        .runtime
        .owner
        .direct_recovery_snapshot(fixture.first, Instant::now())
        .unwrap();
    assert_eq!(waiting.phase, DirectRecoveryPhase::Waiting);
    fixture.runtime.recovery_tick(waiting.retry_after.unwrap());
    let retry = fixture
        .runtime
        .owner
        .direct_recovery_snapshot(fixture.first, waiting.retry_after.unwrap())
        .unwrap()
        .current;
    assert_ne!(retry, fixture.first);
    assert!(matches!(
        fixture.runtime.attempts[&retry].origin,
        AttemptOrigin::DirectGui(origin) if origin == fixture.first
    ));
    assert!(terminal.try_recv().is_err());
    let (observed, mut observed_result) = oneshot::channel();
    fixture.runtime.session_event(
        retry,
        SessionEvent::Observed {
            peer: fixture.peer.clone(),
            instance,
            answer: observed,
        },
    );
    assert_eq!(observed_result.try_recv(), Ok(true));
    let (admitted, mut admitted_result) = oneshot::channel();
    fixture.runtime.session_event(
        retry,
        SessionEvent::Admitted {
            peer: fixture.peer.clone(),
            answer: admitted,
        },
    );
    assert_eq!(admitted_result.try_recv(), Ok(true));
    let ParentEvent::OpenWindow { attempt, window } = fixture.parent.try_recv().unwrap().message
    else {
        panic!("expected a fresh retry window");
    };
    assert_eq!(attempt, retry);
    assert_ne!(window.window, fixture.window.window);
    fixture.runtime.parent_command(ParentCommand::WindowReady {
        attempt: retry,
        window,
    });
    assert_eq!(
        fixture.runtime.owner.snapshot(retry).unwrap().phase,
        AttemptPhase::Negotiating
    );
    fixture.runtime.parent_command(ParentCommand::FirstFrame {
        attempt: retry,
        window,
    });
    assert_eq!(
        fixture.runtime.owner.snapshot(retry).unwrap().phase,
        AttemptPhase::Active
    );
    assert!(fixture.parent.try_recv().is_err());
}

#[tokio::test]
async fn direct_gui_retry_rejects_changed_peer_or_instance_before_open_window() {
    for changed_peer in [false, true] {
        let (mut fixture, mut terminal, instance) = direct_lan_fixture();
        terminal.try_recv().unwrap();
        finish_direct_loss(&mut fixture);
        let retry_at = fixture
            .runtime
            .owner
            .direct_recovery_snapshot(fixture.first, Instant::now())
            .unwrap()
            .retry_after
            .unwrap();
        fixture.runtime.recovery_tick(retry_at);
        let retry = fixture
            .runtime
            .owner
            .direct_recovery_snapshot(fixture.first, retry_at)
            .unwrap()
            .current;
        let (answer, mut receive) = oneshot::channel();
        fixture.runtime.session_event(
            retry,
            SessionEvent::Observed {
                peer: if changed_peer {
                    synthetic_lan_peer(9)
                } else {
                    fixture.peer.clone()
                },
                instance: if changed_peer {
                    instance.clone()
                } else {
                    "09".repeat(32).parse().unwrap()
                },
                answer,
            },
        );
        assert_eq!(receive.try_recv(), Ok(false));
        assert!(fixture.runtime.attempts[&retry].authentication_failed);
        fixture.runtime.finished(TaskResult::Session(
            retry,
            ViewerOutcome::IntentionalDisconnect,
            Some(ErrorCode::Cancelled.into()),
        ));
        fixture.runtime.reconcile();
        assert!(matches!(
            fixture.parent.try_recv().unwrap().message,
            ParentEvent::RecoveryEnded { origin, outcome: ViewerOutcome::Fatal, reason: None }
                if origin == fixture.first
        ));
        assert!(fixture.parent.try_recv().is_err());
        assert!(!fixture.runtime.attempts.contains_key(&retry));
    }
}

#[tokio::test]
async fn direct_gui_retry_failed_before_window_waits_again_after_cleanup() {
    let (mut fixture, mut terminal, _) = direct_lan_fixture();
    terminal.try_recv().unwrap();
    finish_direct_loss(&mut fixture);
    let retry_at = fixture
        .runtime
        .owner
        .direct_recovery_snapshot(fixture.first, Instant::now())
        .unwrap()
        .retry_after
        .unwrap();
    fixture.runtime.recovery_tick(retry_at);
    let retry = fixture
        .runtime
        .owner
        .direct_recovery_snapshot(fixture.first, retry_at)
        .unwrap()
        .current;
    assert!(fixture.runtime.attempts[&retry].window.is_none());
    fixture.runtime.finished(TaskResult::Session(
        retry,
        ViewerOutcome::ConnectionLost,
        Some(ErrorCode::ConnectionFailed.into()),
    ));
    assert!(matches!(
        fixture.parent.try_recv().unwrap().message,
        ParentEvent::RecoveryWaiting { origin, attempt }
            if origin == fixture.first && attempt == retry
    ));
    assert!(fixture.parent.try_recv().is_err());
    assert_eq!(
        fixture
            .runtime
            .owner
            .direct_recovery_snapshot(fixture.first, Instant::now())
            .unwrap()
            .phase,
        DirectRecoveryPhase::Waiting
    );
}

/// `rdx join --display 2` hands its window over and goes. The window's recovery asks the host
/// again with no terminal left to say which display, so the owner keeps the open's display
/// for every attempt the window makes: its retry starts on display 2 as its first did.
#[tokio::test]
async fn a_window_that_recovers_its_session_starts_again_on_the_display_its_open_named() {
    let target = Target::Lan {
        route: "192.0.2.7:49379".into(),
        saved: None,
        expected_instance: None,
    };
    let (mut fixture, mut terminal, _, connection) =
        direct_fixture_open_terminal(target, synthetic_lan_peer(7), Some(2), None);
    terminal.try_recv().unwrap();
    fixture
        .runtime
        .owner
        .terminal_eof(connection, Instant::now());
    fixture.runtime.terminals.remove(&connection);
    assert_eq!(fixture.runtime.direct[&fixture.first].display, Some(2));
    finish_direct_loss(&mut fixture);
    let retry_at = fixture
        .runtime
        .owner
        .direct_recovery_snapshot(fixture.first, Instant::now())
        .unwrap()
        .retry_after
        .unwrap();
    fixture.runtime.recovery_tick(retry_at);
    let retry = fixture
        .runtime
        .owner
        .direct_recovery_snapshot(fixture.first, retry_at)
        .unwrap()
        .current;
    assert!(matches!(
        fixture.runtime.attempts[&retry].origin,
        AttemptOrigin::DirectGui(origin) if origin == fixture.first
    ));
    assert_eq!(fixture.runtime.direct[&fixture.first].display, Some(2));
}

/// `rdx stream` hands its window over and goes, as `rdx join --display` does: the window's
/// recovery shows the same application, which the owner keeps for it.
#[tokio::test]
async fn a_window_that_recovers_its_session_shows_the_app_its_open_named() {
    let target = Target::Lan {
        route: "192.0.2.7:49379".into(),
        saved: None,
        expected_instance: None,
    };
    let app = Some(APP.to_owned());
    let (mut fixture, mut terminal, _, connection) =
        direct_fixture_open_terminal(target, synthetic_lan_peer(7), None, app.clone());
    terminal.try_recv().unwrap();
    fixture
        .runtime
        .owner
        .terminal_eof(connection, Instant::now());
    fixture.runtime.terminals.remove(&connection);
    assert_eq!(fixture.runtime.direct[&fixture.first].app, app);
}

/// What an attempt's task ends on when the host said that it does not allow this device.
const REFUSED: session::Failure = session::Failure {
    code: ErrorCode::AuthenticationFailed,
    reason: Some(EndReason::NotPermitted),
};

/// A window that owns its session lost it and asks for it again, and the host, which has
/// taken this device's access away, refuses the first try. The window has no terminal that
/// could ask the host why, so the recovery's end carries the reason for it to show. No other
/// try follows, and the terminal that handed the session over is told nothing.
#[tokio::test]
async fn a_window_whose_recovery_the_host_refuses_is_told_why_and_is_not_tried_again() {
    let target = synthetic_tailscale_target();
    let (mut fixture, mut terminal, _, _) =
        direct_fixture_open_terminal(target, synthetic_tailscale_peer(), None, None);
    assert!(matches!(
        terminal.try_recv().unwrap().message,
        TerminalEvent::Transferred { .. }
    ));
    finish_direct_loss(&mut fixture);
    let recovery = fixture
        .runtime
        .owner
        .direct_recovery_snapshot(fixture.first, Instant::now());
    let retry_at = recovery.unwrap().retry_after.unwrap();
    fixture.runtime.recovery_tick(retry_at);
    let recovery = fixture
        .runtime
        .owner
        .direct_recovery_snapshot(fixture.first, retry_at);
    let retry = recovery.unwrap().current;
    assert_ne!(retry, fixture.first);

    let refused = TaskResult::Session(retry, ViewerOutcome::Fatal, Some(REFUSED));
    fixture.runtime.finished(refused);
    fixture.runtime.reconcile();
    let ParentEvent::RecoveryEnded {
        origin,
        outcome,
        reason,
    } = fixture.parent.try_recv().unwrap().message
    else {
        panic!("the recovery did not end");
    };
    assert_eq!(origin, fixture.first);
    assert_eq!(outcome, ViewerOutcome::Fatal);
    assert_eq!(reason, Some(EndReason::NotPermitted));

    fixture
        .runtime
        .recovery_tick(retry_at + DIRECT_RECOVERY_DEADLINE);
    assert!(fixture.parent.try_recv().is_err());
    assert!(fixture.runtime.direct.is_empty());
    assert!(!fixture.runtime.attempts.contains_key(&retry));
    assert!(terminal.try_recv().is_err());
}

fn attempt_json(key: AttemptKey) -> String {
    format!(
        r#"{{"owner":"{}","request":"{}","number":{}}}"#,
        hex(key.owner.as_bytes()),
        hex(key.request.as_bytes()),
        key.number.get()
    )
}

/// A terminal decodes strictly and is installed apart from the viewer. An attempt the host
/// refuses ends for it in the frames a failed authentication always ended in, byte for byte.
/// Only the viewer is sent the reason, though no window was opened that could show it.
#[tokio::test]
async fn a_terminal_whose_attempt_the_host_refuses_reads_the_frames_it_always_read() {
    for mode in [RequestMode::Managed, RequestMode::Direct] {
        let mut join = Join::open(Asks::Nothing, mode);
        join.connecting();
        join.sent();
        let key = join.key;
        let refused = TaskResult::Session(key, ViewerOutcome::Fatal, Some(REFUSED));
        join.fixture.runtime.finished(refused);
        let expected = [
            r#"{"kind":"error","code":"authentication_failed"}"#.to_owned(),
            format!(
                r#"{{"kind":"ended","attempt":{},"outcome":"fatal"}}"#,
                attempt_json(key)
            ),
        ];
        assert_eq!(join.sent(), expected, "{mode:?}");
        let closed = join.fixture.parent.try_recv().unwrap().message;
        let refusal = Some(EndReason::NotPermitted);
        assert!(matches!(
            closed,
            ParentEvent::AttemptClosed { attempt, outcome: ViewerOutcome::Fatal, reason }
                if attempt == key && reason == refusal
        ));
    }
}

/// The app's rules for a runtime that keeps no windows.
fn app_rules() -> AppRules {
    AppRules {
        kept: watch::channel(false).1,
        idle: Arc::default(),
    }
}

/// `rdx join --display` is for the app, whose window starts on that display. The bridge's
/// window shows the host's main display only, so its owner refuses the open rather than show
/// the main display unsaid; the same open without a display it takes.
#[tokio::test]
async fn only_the_apps_owner_takes_an_open_that_names_a_display() {
    for (is_app, display, is_taken) in [
        (false, Some(2), false),
        (false, None, true),
        (true, Some(2), true),
    ] {
        let now = Instant::now();
        let mut fixture = Fixture::new(now, now, RequestMode::Direct);
        if is_app {
            fixture.runtime.app = Some(app_rules());
        }
        let runtime = &mut fixture.runtime;
        let connection = runtime.owner.accept_terminal(now).unwrap();
        let (output, mut heard) = mpsc::channel(QUEUE);
        let terminal = Terminal {
            output,
            stop: watch::channel(false).0,
            expires: now + Duration::from_secs(30),
            request: None,
            one_shot: false,
            result_query: false,
            has_steps: false,
        };
        runtime.terminals.insert(connection, terminal);
        let open = TerminalCommand::Open {
            request: RequestId::new().unwrap(),
            mode: RequestMode::Direct,
            target: synthetic_tailscale_target(),
            detail: None,
            display,
            app: None,
        };
        runtime.terminal_command(connection, open);
        let first = heard.try_recv().unwrap().message;
        let case = format!("app {is_app}, display {display:?}");
        assert_eq!(
            runtime.terminals[&connection].request.is_some(),
            is_taken,
            "{case}"
        );
        if is_taken {
            assert!(matches!(first, TerminalEvent::Bound { .. }), "{case}");
        } else {
            let refused = ErrorCode::InvalidRequest;
            assert!(
                matches!(first, TerminalEvent::Error { code } if code == refused),
                "{case}"
            );
        }
    }
}

const APP: &str = "com.apple.TextEdit";

/// `rdx stream` is for the app, whose window shows that one application. The bridge's window
/// shows the host's main display, so its owner refuses the open rather than show the desktop
/// unsaid; the app's owner takes it, and its attempts show the application.
#[tokio::test]
async fn only_the_apps_owner_takes_an_open_that_names_an_app() {
    for is_app in [false, true] {
        let now = Instant::now();
        let mut fixture = Fixture::new(now, now, RequestMode::Direct);
        if is_app {
            fixture.runtime.app = Some(app_rules());
        }
        let runtime = &mut fixture.runtime;
        let connection = runtime.owner.accept_terminal(now).unwrap();
        let (output, mut heard) = mpsc::channel(QUEUE);
        let terminal = Terminal {
            output,
            stop: watch::channel(false).0,
            expires: now + Duration::from_secs(30),
            request: None,
            one_shot: false,
            result_query: false,
            has_steps: false,
        };
        runtime.terminals.insert(connection, terminal);
        let open = TerminalCommand::Open {
            request: RequestId::new().unwrap(),
            mode: RequestMode::Direct,
            target: synthetic_tailscale_target(),
            detail: None,
            display: None,
            app: Some(APP.to_owned()),
        };
        runtime.terminal_command(connection, open);
        let first = heard.try_recv().unwrap().message;
        let request = runtime.terminals[&connection].request.as_ref();
        if is_app {
            assert!(matches!(first, TerminalEvent::Bound { .. }));
            assert_eq!(
                request.and_then(|request| request.app.as_deref()),
                Some(APP)
            );
        } else {
            let refused = ErrorCode::InvalidRequest;
            assert!(matches!(first, TerminalEvent::Error { code } if code == refused));
            assert!(request.is_none());
        }
    }
}

/// An attempt for one application's window asks the host for `app-window` beside what the app
/// asks for every session; a host that does not answer it is then refused by the viewer.
#[test]
fn an_attempt_for_an_app_asks_for_app_window_beside_the_apps_request() {
    let names = |request: &DesktopRequest| request.features.names().to_vec();
    let request = DesktopRequest {
        transport: rdx_session::Transport::Direct,
        features: rdx_session::Features::new(vec!["input".into(), "viewport".into()]).unwrap(),
    };
    let asked = showing_app(&request);
    assert_eq!(asked.transport, rdx_session::Transport::Direct);
    assert_eq!(names(&asked), ["input", "viewport", "app-window"]);
    assert_eq!(names(&showing_app(&asked)), names(&asked), "asked once");
}

/// What the task of attempt `key` ends on when the host answered and offers no Direct
/// session.
fn direct_unavailable(key: AttemptKey) -> TaskResult {
    let failure = session::Failure::from(ErrorCode::DirectUnavailable);
    TaskResult::Session(key, ViewerOutcome::Fatal, Some(failure))
}

/// A terminal of the app's owner is told, for the attempt it opened, that the host offers no
/// Direct session, whoever launched the app: the word comes before the attempt's end, so the
/// CLI reads it, and says how to fix that on the host, before it is done.
#[tokio::test]
async fn a_terminal_of_the_app_reads_direct_unavailable_before_its_attempt_ends() {
    let now = Instant::now();
    let mut fixture = Fixture::new(now, now, RequestMode::Direct);
    fixture.runtime.app = Some(app_rules());
    let target = synthetic_tailscale_target();
    let mut join = Join::open_on(fixture, Asks::Nothing, RequestMode::Direct, target);
    join.connecting();
    join.sent();
    let key = join.key;
    join.fixture.runtime.finished(direct_unavailable(key));
    let expected = [
        r#"{"kind":"error","code":"direct_unavailable"}"#.to_owned(),
        format!(
            r#"{{"kind":"ended","attempt":{},"outcome":"fatal"}}"#,
            attempt_json(key)
        ),
    ];
    assert_eq!(join.sent(), expected);
}

/// An attempt that met a host other than the one it was pinned to ends on
/// `authentication_failed` alone, whatever its task ended on: its terminal is not told that
/// the host offers no Direct session.
#[tokio::test]
async fn a_failed_authentication_outranks_direct_unavailable() {
    let now = Instant::now();
    let mut fixture = Fixture::new(now, now, RequestMode::Direct);
    fixture.runtime.app = Some(app_rules());
    let target = synthetic_tailscale_target();
    let mut join = Join::open_on(fixture, Asks::Nothing, RequestMode::Direct, target);
    join.connecting();
    join.sent();
    let key = join.key;
    let attempt = join.fixture.runtime.attempts.get_mut(&key).unwrap();
    attempt.authentication_failed = true;
    join.fixture.runtime.finished(direct_unavailable(key));
    let expected = [
        r#"{"kind":"error","code":"authentication_failed"}"#.to_owned(),
        format!(
            r#"{{"kind":"ended","attempt":{},"outcome":"fatal"}}"#,
            attempt_json(key)
        ),
    ];
    assert_eq!(join.sent(), expected);
}

/// The bridge's owner never has the word: its terminal reads the failed connection an owner
/// from before the app sent.
#[tokio::test]
async fn a_terminal_of_the_bridge_reads_a_failed_connection_for_a_host_without_direct() {
    let now = Instant::now();
    let fixture = Fixture::new(now, now, RequestMode::Direct);
    let target = synthetic_tailscale_target();
    let mut join = Join::open_on(fixture, Asks::Nothing, RequestMode::Direct, target);
    join.connecting();
    join.sent();
    let key = join.key;
    join.fixture.runtime.finished(direct_unavailable(key));
    let expected = [
        r#"{"kind":"error","code":"connection_failed"}"#.to_owned(),
        format!(
            r#"{{"kind":"ended","attempt":{},"outcome":"connection_lost"}}"#,
            attempt_json(key)
        ),
    ];
    assert_eq!(join.sent(), expected);
}

#[test]
fn direct_gui_uncertain_cleanup_never_offers_another_attempt() {
    let (mut fixture, mut terminal, _) = direct_lan_fixture();
    terminal.try_recv().unwrap();
    fixture.runtime.parent_command(ParentCommand::WindowInput {
        attempt: fixture.first,
        window: fixture.window,
        input: WindowInput::ConnectionLost {},
    });
    fixture.runtime.finished(TaskResult::Session(
        fixture.first,
        ViewerOutcome::CleanupUncertain,
        Some(ErrorCode::CleanupUncertain.into()),
    ));
    assert!(matches!(
        fixture.parent.try_recv().unwrap().message,
        ParentEvent::AttemptClosed { attempt, outcome: ViewerOutcome::CleanupUncertain, reason: None }
            if attempt == fixture.first
    ));
    fixture
        .runtime
        .recovery_tick(Instant::now() + DIRECT_RECOVERY_DEADLINE);
    assert!(fixture.parent.try_recv().is_err());
    assert!(fixture.runtime.direct.is_empty());
    assert!(fixture.runtime.attempts.contains_key(&fixture.first));
}

#[tokio::test]
async fn direct_gui_cancel_stops_retry_before_or_after_first_frame() {
    for active in [false, true] {
        let (mut fixture, mut terminal, _) = direct_lan_fixture();
        terminal.try_recv().unwrap();
        finish_direct_loss(&mut fixture);
        let retry_at = fixture
            .runtime
            .owner
            .direct_recovery_snapshot(fixture.first, Instant::now())
            .unwrap()
            .retry_after
            .unwrap();
        fixture.runtime.recovery_tick(retry_at);
        let retry = fixture
            .runtime
            .owner
            .direct_recovery_snapshot(fixture.first, retry_at)
            .unwrap()
            .current;
        if active {
            let next_window = WindowBinding {
                window: WindowId::new().unwrap(),
                renderer: RendererEpoch(1),
            };
            fixture
                .runtime
                .owner
                .authenticated_admission(
                    retry,
                    next_window,
                    retry_at + Duration::from_secs(10),
                    retry_at,
                )
                .unwrap();
            fixture
                .runtime
                .owner
                .window_ready(retry, next_window, retry_at)
                .unwrap();
            fixture
                .runtime
                .owner
                .first_frame(retry, next_window, retry_at)
                .unwrap();
            assert_eq!(
                fixture.runtime.owner.snapshot(retry).unwrap().phase,
                AttemptPhase::Active
            );
        }
        fixture
            .runtime
            .parent_command(ParentCommand::CancelRecovery {
                origin: fixture.first,
            });
        assert_eq!(
            fixture.runtime.owner.snapshot(retry).unwrap().stop_reason,
            Some(StopReason::Cancelled)
        );
        fixture.runtime.finished(TaskResult::Session(
            retry,
            ViewerOutcome::IntentionalDisconnect,
            Some(ErrorCode::Cancelled.into()),
        ));
        fixture.runtime.reconcile();
        assert!(matches!(
            fixture.parent.try_recv().unwrap().message,
            ParentEvent::RecoveryEnded {
                origin,
                outcome: ViewerOutcome::IntentionalDisconnect,
                reason: None,
            } if origin == fixture.first
        ));
        assert!(fixture.parent.try_recv().is_err());
        assert!(fixture.runtime.direct.is_empty());
        assert!(fixture.runtime.owner.snapshot(retry).is_none());
    }
}

#[tokio::test]
async fn direct_gui_abort_reports_fatal_after_cleanup_and_never_retries() {
    for active in [false, true] {
        let (mut fixture, mut terminal, _) = direct_lan_fixture();
        terminal.try_recv().unwrap();
        finish_direct_loss(&mut fixture);
        let retry_at = fixture
            .runtime
            .owner
            .direct_recovery_snapshot(fixture.first, Instant::now())
            .unwrap()
            .retry_after
            .unwrap();
        fixture.runtime.recovery_tick(retry_at);
        let retry = fixture
            .runtime
            .owner
            .direct_recovery_snapshot(fixture.first, retry_at)
            .unwrap()
            .current;
        if active {
            let next_window = WindowBinding {
                window: WindowId::new().unwrap(),
                renderer: RendererEpoch(1),
            };
            fixture
                .runtime
                .owner
                .authenticated_admission(
                    retry,
                    next_window,
                    retry_at + Duration::from_secs(10),
                    retry_at,
                )
                .unwrap();
            fixture
                .runtime
                .owner
                .window_ready(retry, next_window, retry_at)
                .unwrap();
            fixture
                .runtime
                .owner
                .first_frame(retry, next_window, retry_at)
                .unwrap();
        }
        fixture
            .runtime
            .parent_command(ParentCommand::AbortRecovery {
                origin: fixture.first,
            });
        fixture.runtime.reconcile();
        assert_eq!(
            fixture.runtime.owner.snapshot(retry).unwrap().stop_reason,
            Some(StopReason::Cancelled)
        );
        assert!(fixture.parent.try_recv().is_err());
        fixture.runtime.finished(TaskResult::Session(
            retry,
            ViewerOutcome::IntentionalDisconnect,
            Some(ErrorCode::Cancelled.into()),
        ));
        fixture.runtime.reconcile();
        assert!(matches!(
            fixture.parent.try_recv().unwrap().message,
            ParentEvent::RecoveryEnded {
                origin,
                outcome: ViewerOutcome::Fatal,
                reason: None,
            } if origin == fixture.first
        ));
        fixture
            .runtime
            .recovery_tick(retry_at + DIRECT_RETRY_SPACING);
        assert!(fixture.parent.try_recv().is_err());
        assert!(fixture.runtime.direct.is_empty());
        assert!(fixture.runtime.owner.snapshot(retry).is_none());
    }
}

#[test]
fn direct_gui_expiry_stays_nonidle_until_recovery_ended_is_sent() {
    let (mut fixture, mut terminal, _) = direct_lan_fixture();
    terminal.try_recv().unwrap();
    finish_direct_loss(&mut fixture);
    let deadline = fixture
        .runtime
        .owner
        .direct_recovery_snapshot(fixture.first, Instant::now())
        .unwrap()
        .deadline
        .unwrap();
    fixture.runtime.recovery_tick(deadline);
    assert!(!fixture.runtime.owner.can_idle_exit());
    fixture.runtime.recovery_tick(deadline);
    assert!(matches!(
        fixture.parent.try_recv().unwrap().message,
        ParentEvent::RecoveryEnded {
            origin,
            outcome: ViewerOutcome::ConnectionLost,
            reason: None,
        } if origin == fixture.first
    ));
    assert!(fixture.parent.try_recv().is_err());
    assert!(fixture.runtime.owner.take_direct_recovery_ends().is_empty());
}

#[test]
fn native_clipboard_broker_is_offered_only_where_the_parent_brokers_text() {
    let (parent, mut output) = mpsc::channel(QUEUE);
    let access = Arc::new(Semaphore::new(1));
    assert!(native_broker(false, access.clone(), parent.clone()).is_none());
    let broker = native_broker(true, access.clone(), parent);
    if !cfg!(any(target_os = "linux", target_os = "windows")) {
        assert!(broker.is_none());
        return;
    }
    let broker = broker.expect("parent-brokered clipboard");
    let attempt: AttemptKey = serde_json::from_value(
        serde_json::json!({"owner":"01".repeat(32), "request":"02".repeat(32), "number":1}),
    )
    .unwrap();
    let window: WindowBinding =
        serde_json::from_value(serde_json::json!({"window":"03".repeat(32),"renderer":1})).unwrap();
    let endpoint = broker.endpoint(attempt);
    endpoint.window.set(window).unwrap();
    let id = NativeOperationId::parse(&"04".repeat(16)).unwrap();
    let _done = endpoint
        .start(NativeRequest::Read {
            id: id.clone(),
            deadline_ns: "1".into(),
        })
        .unwrap();
    assert_eq!(access.available_permits(), 0);
    let Outbound { message, last } = output.try_recv().unwrap();
    assert!(!last);
    assert!(matches!(
        message,
        ParentEvent::NativeClipboard { attempt: a, window: w, request: NativeRequest::Read { id: r, .. } }
            if a == attempt && w == window && r == id
    ));
}

/// How a terminal asks for the steps of its attempts, when it does.
#[derive(Clone, Copy, PartialEq)]
enum Asks {
    Nothing,
    /// With its discovery start, as `rdx tui` does for the joins it manages on that watch.
    WithWatch,
    /// With the open, as `rdx tui` does for a window of its own.
    WithOpen,
}

/// A terminal's attempt as the owner runs it, from the open to the desktop.
struct Join {
    fixture: Fixture,
    connection: ConnectionId,
    key: AttemptKey,
    heard: mpsc::Receiver<Outbound<TerminalEvent>>,
    /// Whether the terminal reads what it is sent as it arrives, which keeps its queue empty.
    is_reading: bool,
    /// The frames it has read and nobody asked about yet, as JSON.
    read: Vec<String>,
}

fn synthetic_tailscale_target() -> Target {
    let address = std::net::Ipv4Addr::new(100, 64, 0, 1);
    Target::Tailscale {
        target: rdx_control::viewer::Target::Literal {
            address: format!("{address}:49379"),
        },
        expected_instance: Some("a".repeat(64).parse().unwrap()),
    }
}

impl Join {
    /// Accepts a terminal and has it open an attempt in `mode`. The attempt's own task is
    /// never run: the tests say what it would.
    fn open(asks: Asks, mode: RequestMode) -> Self {
        let now = Instant::now();
        let fixture = Fixture::new(now, now, RequestMode::Direct);
        Self::open_on(fixture, asks, mode, synthetic_tailscale_target())
    }

    /// As `open`, on a runtime the caller prepared and to `target`.
    fn open_on(mut fixture: Fixture, asks: Asks, mode: RequestMode, target: Target) -> Self {
        let now = Instant::now();
        let runtime = &mut fixture.runtime;
        let connection = runtime.owner.accept_terminal(now).unwrap();
        let (output, heard) = mpsc::channel(QUEUE);
        let (stop, _) = watch::channel(false);
        let terminal = Terminal {
            output,
            stop,
            expires: now + Duration::from_secs(30),
            request: None,
            one_shot: false,
            result_query: false,
            has_steps: false,
        };
        runtime.terminals.insert(connection, terminal);
        let steps = Some(AttemptDetail::Steps);
        if asks == Asks::WithWatch {
            let mode = Some(DiscoveryMode::Browse);
            runtime.discovery.watch_for_test(connection, true, now);
            let (detail, list) = (steps, None);
            let start = TerminalCommand::DiscoverStart { mode, detail, list };
            runtime.terminal_command(connection, start);
        }
        let open = TerminalCommand::Open {
            request: RequestId::new().unwrap(),
            mode,
            target,
            detail: steps.filter(|_| asks == Asks::WithOpen),
            display: None,
            app: None,
        };
        runtime.terminal_command(connection, open);
        let request = runtime.terminals[&connection].request.as_ref();
        let key = request.expect("the open was refused").key;
        let mut join = Self {
            fixture,
            connection,
            key,
            heard,
            is_reading: true,
            read: Vec::new(),
        };
        join.read_queue();
        join
    }

    fn read_queue(&mut self) {
        let frames = std::iter::from_fn(|| self.heard.try_recv().ok());
        let json = |frame: Outbound<TerminalEvent>| {
            let mut bytes = Vec::new();
            write_terminal_event(&mut bytes, &frame.message).unwrap();
            String::from_utf8(bytes.split_off(6)).unwrap()
        };
        self.read.extend(frames.map(json));
    }

    /// What the attempt's own task tells the runtime.
    fn job(&mut self, event: SessionEvent) {
        self.fixture.runtime.session_event(self.key, event);
        if self.is_reading {
            self.read_queue();
        }
    }

    fn job_step(&mut self, step: AttemptStep) {
        self.job(SessionEvent::Step(step));
    }

    fn connecting(&mut self) {
        let (answer, mut permitted) = oneshot::channel();
        self.job(SessionEvent::Connecting(answer));
        assert_eq!(permitted.try_recv(), Ok(true));
    }

    /// The host is observed and admits the session: the window the desktop opens in.
    fn admitted(&mut self) -> WindowBinding {
        let peer = synthetic_lan_peer(9);
        let instance = "a".repeat(64).parse().unwrap();
        let (answer, _observed) = oneshot::channel();
        self.job(SessionEvent::Observed {
            peer: peer.clone(),
            instance,
            answer,
        });
        let (answer, mut permitted) = oneshot::channel();
        self.job(SessionEvent::Admitted { peer, answer });
        assert_eq!(permitted.try_recv(), Ok(true));
        let ParentEvent::OpenWindow { window, .. } =
            self.fixture.parent.try_recv().unwrap().message
        else {
            panic!("no window was opened");
        };
        window
    }

    fn parent(&mut self, command: ParentCommand) {
        self.fixture.runtime.parent_command(command);
        if self.is_reading {
            self.read_queue();
        }
    }

    fn window_input(&mut self, window: WindowBinding, input: WindowInput) {
        let attempt = self.key;
        self.parent(ParentCommand::WindowInput {
            attempt,
            window,
            input,
        });
    }

    /// Everything that has a step, in the order a join takes it: what the attempt's task
    /// says on the way to the host, then what the window reports until the first frame.
    fn walk_to_first_frame(&mut self) {
        self.job_step(AttemptStep::OpeningPairingStore);
        self.job_step(AttemptStep::CheckingSavedPairings);
        self.connecting();
        self.job_step(AttemptStep::CheckingStatus);
        self.job_step(AttemptStep::RequestingDesktop);
        let window = self.admitted();
        let attempt = self.key;
        self.parent(ParentCommand::WindowReady { attempt, window });
        let sdp = "v=0\r\n".to_owned();
        self.window_input(window, WindowInput::Offer { sdp: sdp.clone() });
        self.job(SessionEvent::Window(WindowEvent::Answer { sdp }));
        let connected = true;
        self.window_input(window, WindowInput::MediaState { connected });
        self.parent(ParentCommand::FirstFrame { attempt, window });
    }

    /// The frames the terminal was sent since this was last asked, as JSON.
    fn sent(&mut self) -> Vec<String> {
        self.read_queue();
        std::mem::take(&mut self.read)
    }

    /// The steps among them, by their wire names.
    fn steps_sent(&mut self) -> Vec<String> {
        let name = |frame: String| {
            let value: serde_json::Value = serde_json::from_str(&frame).unwrap();
            value["step"].as_str().map(str::to_owned)
        };
        self.sent().into_iter().filter_map(name).collect()
    }

    fn is_open(&self) -> bool {
        let terminal = &self.fixture.runtime.terminals[&self.connection];
        !*terminal.stop.borrow()
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A terminal from before steps existed decodes strictly: one `step` frame would end its
/// join as an owner it cannot understand. `rdx join` and `rdx join --listen` never ask.
#[tokio::test]
async fn a_terminal_that_did_not_ask_is_sent_the_frames_it_was_always_sent_and_no_step() {
    for mode in [RequestMode::Managed, RequestMode::Direct] {
        let mut join = Join::open(Asks::Nothing, mode);
        join.walk_to_first_frame();
        let key = join.key;
        let owner = hex(key.owner.as_bytes());
        let attempt = format!(
            r#"{{"owner":"{owner}","request":"{}","number":{}}}"#,
            hex(key.request.as_bytes()),
            key.number.get()
        );
        let progress =
            |phase| format!(r#"{{"kind":"progress","attempt":{attempt},"phase":"{phase}"}}"#);
        // A managed desktop is active at its first frame; one `rdx join` opened is offered
        // to the viewer then.
        let shown = match mode {
            RequestMode::Managed => "active",
            RequestMode::Direct => "transfer_pending",
        };
        let expected = [
            format!(r#"{{"kind":"bound","owner":"{owner}","attempt":{attempt}}}"#),
            progress("starting"),
            progress("connecting"),
            progress("negotiating"),
            progress(shown),
        ];
        assert_eq!(join.sent(), expected, "{mode:?}");
    }
}

#[tokio::test]
async fn a_terminal_that_asked_hears_each_step_once_and_in_the_order_they_are_taken() {
    let all = [
        "opening_pairing_store",
        "checking_saved_pairings",
        "checking_status",
        "requesting_desktop",
        "window_loaded",
        "offer_sent",
        "answer_received",
        "media_connected",
    ];
    for (asks, mode) in [
        (Asks::WithWatch, RequestMode::Managed),
        (Asks::WithOpen, RequestMode::Direct),
    ] {
        let mut join = Join::open(asks, mode);
        join.walk_to_first_frame();
        assert_eq!(join.steps_sent(), all, "{mode:?}");
    }

    // A step said again, or one that comes before another already sent, is not repeated: the
    // window sends a second offer when media is negotiated again.
    let mut join = Join::open(Asks::WithWatch, RequestMode::Managed);
    join.connecting();
    for step in [
        AttemptStep::RequestingDesktop,
        AttemptStep::RequestingDesktop,
        AttemptStep::CheckingStatus,
        AttemptStep::Unknown,
    ] {
        join.job_step(step);
    }
    let window = join.admitted();
    for _ in 0..2 {
        let sdp = "v=0\r\n".to_owned();
        join.window_input(window, WindowInput::Offer { sdp });
    }
    assert_eq!(join.steps_sent(), ["requesting_desktop", "offer_sent"]);
}

/// Media connects again during a session, and a step can be read from the queue after its
/// attempt has moved on: neither is a step of a join any more.
#[tokio::test]
async fn no_step_is_sent_once_the_attempt_has_left_the_phases_that_have_steps() {
    type Leave = fn(&mut Join, WindowBinding);
    let show: Leave = |join, window| {
        let attempt = join.key;
        join.parent(ParentCommand::WindowReady { attempt, window });
        join.parent(ParentCommand::FirstFrame { attempt, window });
    };
    let cancel: Leave = |join, _| {
        let (connection, attempt) = (join.connection, join.key);
        let cancel = TerminalCommand::Cancel { attempt };
        join.fixture.runtime.terminal_command(connection, cancel);
    };
    let end: Leave = |join, _| {
        let outcome = ViewerOutcome::ConnectionLost;
        let ended = TaskResult::Session(join.key, outcome, None);
        join.fixture.runtime.finished(ended);
    };
    let lose_cleanup: Leave = |join, _| {
        let outcome = ViewerOutcome::CleanupUncertain;
        let ended = TaskResult::Session(join.key, outcome, None);
        join.fixture.runtime.finished(ended);
    };
    let (watch, open) = (Asks::WithWatch, Asks::WithOpen);
    let (managed, direct) = (RequestMode::Managed, RequestMode::Direct);
    // An attempt that ended with its cleanup confirmed is gone altogether.
    let cases: [(Asks, RequestMode, Leave, Option<AttemptPhase>); 5] = [
        (watch, managed, show, Some(AttemptPhase::Active)),
        (open, direct, show, Some(AttemptPhase::TransferPending)),
        (watch, managed, cancel, Some(AttemptPhase::Stopping)),
        (watch, managed, lose_cleanup, Some(AttemptPhase::Stopping)),
        (watch, managed, end, None),
    ];
    for (asks, mode, leave, phase) in cases {
        let mut join = Join::open(asks, mode);
        join.connecting();
        let window = join.admitted();
        leave(&mut join, window);
        let snapshot = join.fixture.runtime.owner.snapshot(join.key);
        assert_eq!(snapshot.map(|snapshot| snapshot.phase), phase);
        join.sent();
        let connected = true;
        join.window_input(window, WindowInput::MediaState { connected });
        let sdp = "v=0\r\n".to_owned();
        join.job(SessionEvent::Window(WindowEvent::Answer { sdp }));
        join.job_step(AttemptStep::MediaConnected);
        assert!(join.sent().is_empty(), "{phase:?}");
    }
}

/// What the attempt's own task says before it asks for a pairing code.
#[cfg(any(target_os = "macos", target_os = "linux"))]
async fn said_before_the_code(said: &mut mpsc::Receiver<SessionMessage>) -> Vec<AttemptStep> {
    let mut steps = Vec::new();
    loop {
        let next = tokio::time::timeout(Duration::from_secs(10), said.recv()).await;
        match next.expect("the task asked for no code").unwrap().event {
            SessionEvent::Step(step) => steps.push(step),
            SessionEvent::PairingRequired(_) => return steps,
            _ => panic!("the task said something else before it asked for a code"),
        }
    }
}

/// The attempt's own task says a step only when the runtime tells it that its terminal
/// asked. The task is run here, which the tests above do not do, on a pairing store of its
/// own with nothing saved in it and only up to the code it asks for: it sends nothing to the
/// address before it has one.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn the_attempts_own_task_says_its_steps_only_when_its_terminal_asked() {
    let (_root, helper) = session::lan_rejoin_tests::empty_helper("job-steps").await;
    let address = std::net::Ipv4Addr::new(10, 0, 0, 7);
    for (asks, steps) in [
        (Asks::WithOpen, vec![AttemptStep::CheckingSavedPairings]),
        (Asks::Nothing, Vec::new()),
    ] {
        let now = Instant::now();
        let mut fixture = Fixture::new(now, now, RequestMode::Direct);
        let (session_events, mut said) = mpsc::channel(64);
        fixture.runtime.session_events = session_events;
        fixture.runtime.helper = Arc::new(OnceCell::new_with(Some(helper.clone()))).into();
        let target = Target::Lan {
            route: format!("{address}:49379"),
            saved: None,
            expected_instance: None,
        };
        let _join = Join::open_on(fixture, asks, RequestMode::Direct, target);
        assert_eq!(said_before_the_code(&mut said).await, steps);
    }
}

/// A step is put only into the first four of the eight places in a terminal's queue, so at
/// least four stay for what the terminal cannot do without, and a queue that is too full for
/// a step ends nothing.
#[tokio::test]
async fn a_step_is_dropped_while_four_frames_wait_and_the_terminal_stays_open() {
    let mut join = Join::open(Asks::WithOpen, RequestMode::Managed);
    join.sent();
    join.is_reading = false;
    join.connecting();
    join.job_step(AttemptStep::CheckingStatus);
    join.job_step(AttemptStep::RequestingDesktop);
    let window = join.admitted();
    // Two phases and two steps wait: the window's steps find no room.
    let attempt = join.key;
    join.parent(ParentCommand::WindowReady { attempt, window });
    let sdp = "v=0\r\n".to_owned();
    join.window_input(window, WindowInput::Offer { sdp: sdp.clone() });
    assert!(join.is_open());
    let phase = join.fixture.runtime.owner.snapshot(join.key).unwrap().phase;
    assert_eq!(phase, AttemptPhase::Negotiating);
    let sent = join.sent();
    assert_eq!(sent.len(), 4, "{sent:?}");
    assert!(sent[3].contains(r#""phase":"negotiating""#), "{sent:?}");
    // A step that found no room is not sent late, and does not hold up the next.
    join.job(SessionEvent::Window(WindowEvent::Answer { sdp }));
    assert_eq!(join.steps_sent(), ["answer_received"]);
}

/// A retry the app's own window makes is not a terminal's: a host without Direct sessions
/// ends it as a failed connection, as an owner from before the app said, and the window goes
/// on recovering as it does after any lost connection.
#[tokio::test]
async fn a_window_retry_of_the_app_reads_a_failed_connection_for_a_host_without_direct() {
    let (mut fixture, mut terminal, _) = direct_lan_fixture();
    fixture.runtime.app = Some(app_rules());
    terminal.try_recv().unwrap();
    finish_direct_loss(&mut fixture);
    let retry_at = fixture
        .runtime
        .owner
        .direct_recovery_snapshot(fixture.first, Instant::now())
        .unwrap()
        .retry_after
        .unwrap();
    fixture.runtime.recovery_tick(retry_at);
    let retry = fixture
        .runtime
        .owner
        .direct_recovery_snapshot(fixture.first, retry_at)
        .unwrap()
        .current;
    fixture.runtime.finished(direct_unavailable(retry));
    assert!(matches!(
        fixture.parent.try_recv().unwrap().message,
        ParentEvent::RecoveryWaiting { origin, attempt }
            if origin == fixture.first && attempt == retry
    ));
    assert!(terminal.try_recv().is_err());
}
