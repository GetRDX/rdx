use super::*;
use rdx_session::{
    lan::{
        ExperimentalLanHelper, ExperimentalLanHost, ExperimentalStoreChannel, HostHandled,
        LanIngress,
    },
    AuthenticatedIntent, HostInstance, HostStatus, Session,
};
use std::{
    ffi::CStr,
    fs::{DirBuilder, File},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt},
    },
    path::PathBuf,
};
use tokio::{net::TcpListener, time::timeout};

const STEP: Duration = Duration::from_secs(10);
const CODE: &[u8; 8] = b"23456789";

#[derive(Clone, Copy)]
enum RetryCase {
    SameInstance,
    ChangedInstance,
}

fn fixture_root() -> PathBuf {
    let root = PathBuf::from(std::env::var_os("RDX_RECOVERY_ROOT").expect("fixture root required"));
    assert!(root.is_absolute(), "fixture root must be absolute");
    assert!(root.canonicalize().expect("canonical fixture root") == root);
    let directory = File::open(&root).expect("existing fixture root");
    let metadata = directory.metadata().expect("fixture metadata");
    assert!(metadata.is_dir());
    assert!(
        metadata.uid() == unsafe { libc::geteuid() },
        "fixture owner"
    );
    assert_eq!(metadata.mode() & 0o7777, 0o700);
    assert!(std::fs::read_dir(&root)
        .expect("read fixture root")
        .next()
        .is_none());
    let mut filesystem = std::mem::MaybeUninit::<libc::statfs>::uninit();
    assert_eq!(
        unsafe { libc::fstatfs(directory.as_raw_fd(), filesystem.as_mut_ptr()) },
        0
    );
    let filesystem = unsafe { filesystem.assume_init() };
    assert!(unsafe { CStr::from_ptr(filesystem.f_fstypename.as_ptr()) }.to_bytes() == b"apfs");
    assert_ne!(filesystem.f_flags & libc::MNT_LOCAL as u32, 0);
    for role in ["host", "helper"] {
        DirBuilder::new()
            .mode(0o700)
            .create(root.join(role))
            .expect("new fixture directory");
    }
    root
}

enum HostEvent {
    Admitted,
    Disconnect,
    Closed,
}

async fn host_session(
    mut session: Session,
    events: mpsc::Sender<HostEvent>,
    release: Option<oneshot::Receiver<()>>,
) {
    let exchange = async {
        assert!(
            matches!(session.receive(STEP).await.expect("host offer"), Some(Signal::Offer { sdp }) if sdp == "synthetic-offer")
        );
        session
            .send(Signal::Answer {
                sdp: "synthetic-answer".into(),
            })
            .await
            .expect("host answer");
        assert!(
            matches!(session.receive(STEP).await.expect("host ICE"), Some(Signal::Ice { candidate, .. }) if candidate == "synthetic-ice")
        );
        session
            .send(Signal::Ice {
                mid: "synthetic".into(),
                mline: 0,
                candidate: "synthetic-ice".into(),
            })
            .await
            .expect("host ICE reply");
        assert!(matches!(
            session.receive(STEP).await.expect("host disconnect"),
            Some(Signal::Disconnect)
        ));
        events
            .send(HostEvent::Disconnect)
            .await
            .expect("disconnect observation");
        if let Some(release) = release {
            release.await.expect("disconnect gate");
        }
        session
            .send(Signal::Disconnect)
            .await
            .expect("disconnect acknowledgement");
    };
    let result = timeout(STEP, exchange).await;
    timeout(STEP, session.close())
        .await
        .expect("host close deadline")
        .expect("host closed");
    result.expect("host exchange deadline");
}

async fn host(
    listener: TcpListener,
    host: ExperimentalLanHost,
    mut instance: HostInstance,
    events: mpsc::Sender<HostEvent>,
    release: oneshot::Receiver<()>,
    case: RetryCase,
) {
    let local_ip = listener
        .local_addr()
        .expect("fixture listener address")
        .ip();
    let mut release = Some(release);
    let mut peer = None;
    let mut admitted = 0;
    let mut statuses = 0;
    let mut prepared = 0;
    let mut approved = 0;
    let mut sessions = JoinSet::new();
    while admitted < 2 {
        let (socket, peer_address) = timeout(STEP, listener.accept())
            .await
            .expect("accept deadline")
            .expect("accept");
        if peer_address.ip() != local_ip {
            continue;
        }
        let ingress = timeout(
            STEP,
            host.ingress(socket, &instance, tokio::time::Instant::now() + STEP),
        )
        .await
        .expect("ingress deadline")
        .expect("authenticated ingress");
        match ingress {
            LanIngress::PairingHandled(HostHandled::Prepared) => prepared += 1,
            LanIngress::PairingHandled(HostHandled::Approved) => approved += 1,
            LanIngress::PairingHandled(HostHandled::Recovered) => {
                panic!("unexpected pairing recovery")
            }
            LanIngress::AuthenticatedIntent(AuthenticatedIntent::Status(request)) => {
                timeout(
                    STEP,
                    request.status(HostStatus {
                        availability: Default::default(),
                        listener: "listening".into(),
                        screen_capture: "unverified".into(),
                        accessibility: "unverified".into(),
                        desktop: "unverified".into(),
                        occupancy: "idle".into(),
                    }),
                )
                .await
                .expect("status deadline")
                .expect("authenticated status");
                statuses += 1;
                if matches!(case, RetryCase::ChangedInstance) && statuses == 2 {
                    break;
                }
            }
            LanIngress::AuthenticatedIntent(AuthenticatedIntent::Desktop(request)) => {
                assert!(
                    matches!(case, RetryCase::SameInstance) || admitted == 0,
                    "changed-instance host must not admit a second desktop"
                );
                let features = rdx_session::Features::default();
                let service = rdx_session::DesktopService::with_direct(features);
                let session = timeout(STEP, request.desktop(&service))
                    .await
                    .expect("admission deadline")
                    .expect("authenticated desktop");
                assert!(matches!(session.peer_identity(), PeerIdentity::Lan(_)));
                if let Some(peer) = &peer {
                    assert!(
                        session.peer_identity() == peer,
                        "retry retains helper identity"
                    );
                } else {
                    peer = Some(session.peer_identity().clone());
                }
                admitted += 1;
                events
                    .send(HostEvent::Admitted)
                    .await
                    .expect("admission observation");
                sessions.spawn(host_session(session, events.clone(), release.take()));
                timeout(STEP, sessions.join_next())
                    .await
                    .expect("host session join deadline")
                    .expect("host session task")
                    .expect("host session joined");
                assert!(sessions.is_empty());
                events
                    .send(HostEvent::Closed)
                    .await
                    .expect("close observation");
                if matches!(case, RetryCase::ChangedInstance) {
                    instance = "b"
                        .repeat(64)
                        .parse()
                        .expect("changed synthetic host instance");
                }
            }
            _ => panic!("unexpected ingress in recovery fixture"),
        }
    }
    assert_eq!(
        admitted,
        if matches!(case, RetryCase::SameInstance) {
            2
        } else {
            1
        }
    );
    assert_eq!(statuses, 2);
    assert_eq!(prepared, 1);
    assert_eq!(approved, 1);
    timeout(STEP, host.close_invitation())
        .await
        .expect("invitation close deadline")
        .expect("invitation closed");
}

struct Harness {
    runtime: Runtime,
    connection: ConnectionId,
    sessions: mpsc::Receiver<SessionMessage>,
    terminal: mpsc::Receiver<Outbound<TerminalEvent>>,
    parent: mpsc::Receiver<Outbound<ParentEvent>>,
    host_events: mpsc::Receiver<HostEvent>,
    hosts: JoinSet<()>,
    instance: HostInstance,
    bound: Vec<AttemptKey>,
    windows: Vec<WindowBinding>,
    observed: Vec<PeerIdentity>,
    ended: Vec<(AttemptKey, ViewerOutcome)>,
    closed: Vec<(AttemptKey, ViewerOutcome)>,
    completed: Vec<(AttemptKey, ViewerOutcome, Option<ErrorCode>)>,
    errors: Vec<ErrorCode>,
    host_admitted: usize,
    host_disconnects: usize,
    host_closed: usize,
    answers: usize,
    ice: usize,
    joined: usize,
    renewals: u64,
}

impl Harness {
    fn new(
        helper: ExperimentalLanHelper,
        instance: HostInstance,
        host_events: mpsc::Receiver<HostEvent>,
    ) -> Self {
        let mut owner = Owner::new().expect("owner");
        let connection = owner.accept_terminal(Instant::now()).expect("terminal");
        let (events, _) = mpsc::channel(128);
        let (session_events, sessions) = mpsc::channel(64);
        let (parent_send, parent) = mpsc::channel(QUEUE);
        let (parent_stop, _) = watch::channel(false);
        let (output, terminal) = mpsc::channel(QUEUE);
        let (stop, _) = watch::channel(false);
        let helper = OnceCell::new_with(Some(Arc::new(helper)));
        Self {
            runtime: Runtime {
                owner,
                terminals: HashMap::from([(
                    connection,
                    Terminal {
                        output,
                        stop,
                        expires: Instant::now() + TERMINAL_LEASE,
                        request: None,
                        one_shot: false,
                        result_query: false,
                        has_steps: false,
                    },
                )]),
                attempts: HashMap::new(),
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
                helper: Arc::new(helper).into(),
                clipboard: Arc::new(Semaphore::new(1)),
                discovery: Default::default(),
                native: None,
                runner: recovery_runner(),
                request: DesktopRequest {
                    transport: rdx_session::Transport::Direct,
                    features: rdx_session::Features::default(),
                },
                app: None,
                #[cfg(feature = "agent-mcp")]
                agents: Default::default(),
            },
            connection,
            sessions,
            terminal,
            parent,
            host_events,
            hosts: JoinSet::new(),
            instance,
            bound: Vec::new(),
            windows: Vec::new(),
            observed: Vec::new(),
            ended: Vec::new(),
            closed: Vec::new(),
            completed: Vec::new(),
            errors: Vec::new(),
            host_admitted: 0,
            host_disconnects: 0,
            host_closed: 0,
            answers: 0,
            ice: 0,
            joined: 0,
            renewals: 0,
        }
    }

    fn command(&mut self, command: TerminalCommand) {
        self.runtime.terminal_command(self.connection, command);
    }

    fn input(&mut self, index: usize, input: WindowInput) {
        self.runtime.parent_command(ParentCommand::WindowInput {
            attempt: self.bound[index],
            window: self.windows[index],
            input,
        });
    }

    async fn until(&mut self, label: &str, done: impl Fn(&Self) -> bool) {
        timeout(STEP, async {
            while !done(self) {
                self.pump().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!(
            "{label} deadline: bound={} windows={} observed={} answers={} ice={} admitted={} disconnects={} host_closed={} joined={} ended={} closed={} errors={:?}",
            self.bound.len(), self.windows.len(), self.observed.len(), self.answers, self.ice,
            self.host_admitted, self.host_disconnects, self.host_closed, self.joined,
            self.ended.len(), self.closed.len(), self.errors
        ));
        println!("recovery step passed: {label}");
    }

    async fn pump(&mut self) {
        let current = self
            .runtime
            .terminals
            .get(&self.connection)
            .and_then(|terminal| terminal.request.as_ref())
            .map(|request| request.key);
        if let Some(attempt) = self
            .bound
            .last()
            .copied()
            .filter(|key| Some(*key) == current)
        {
            self.renewals += 1;
            self.command(TerminalCommand::Renew {
                attempt,
                sequence: self.renewals,
            });
        }
        tokio::select! {
            Some(message) = self.sessions.recv() => {
                if let SessionEvent::Observed { peer, instance, .. } = &message.event {
                    assert!(instance == &self.instance, "authenticated instance retained");
                    assert!(matches!(peer, PeerIdentity::Lan(_)));
                    self.observed.push(peer.clone());
                }
                self.runtime.session_event(message.key, message.event);
            }
            result = self.runtime.tasks.join_next_with_id(), if !self.runtime.tasks.is_empty() => {
                let (id, result) = result.expect("owner task").expect("owner task joined");
                self.runtime.kinds.remove(&id);
                if let TaskResult::Session(attempt, outcome, failure) = &result {
                    let error = failure.map(|failure| failure.code);
                    println!("recovery joined session outcome={outcome:?} error={error:?}");
                    self.completed.push((*attempt, *outcome, error));
                } else {
                    panic!("expected real session task");
                }
                self.joined += 1;
                self.runtime.finished(result);
            }
            Some(output) = self.terminal.recv() => match output.message {
                TerminalEvent::Bound { attempt, .. } => self.bound.push(attempt),
                TerminalEvent::NeedCode { attempt, prompt, .. } => {
                    self.command(TerminalCommand::Code {
                        attempt, prompt, code: PairingCode::parse(CODE).expect("synthetic code"),
                    });
                },
                TerminalEvent::Ended { attempt, outcome } => self.ended.push((attempt, outcome)),
                TerminalEvent::Error { code } => self.errors.push(code),
                _ => {},
            },
            Some(output) = self.parent.recv() => match output.message {
                ParentEvent::OpenWindow { attempt, window } => {
                    assert!(self.runtime.terminals[&self.connection].request.as_ref().is_some_and(|request| request.key == attempt));
                    self.windows.push(window);
                    self.runtime.parent_command(ParentCommand::WindowReady { attempt, window });
                    self.runtime.parent_command(ParentCommand::FirstFrame { attempt, window });
                    self.runtime.parent_command(ParentCommand::WindowInput {
                        attempt, window, input: WindowInput::Offer { sdp: "synthetic-offer".into() },
                    });
                    self.runtime.parent_command(ParentCommand::WindowInput {
                        attempt, window, input: WindowInput::Ice {
                            mid: "synthetic".into(), mline: 0, candidate: "synthetic-ice".into(),
                        },
                    });
                }
                ParentEvent::AttemptClosed { attempt, outcome, .. } => self.closed.push((attempt, outcome)),
                ParentEvent::WindowEvent { event: WindowEvent::Answer { sdp }, .. } => {
                    assert_eq!(sdp, "synthetic-answer"); self.answers += 1;
                }
                ParentEvent::WindowEvent { event: WindowEvent::Ice { candidate, .. }, .. } => {
                    assert_eq!(candidate, "synthetic-ice"); self.ice += 1;
                }
                _ => {},
            },
            Some(event) = self.host_events.recv() => match event {
                HostEvent::Admitted => self.host_admitted += 1,
                HostEvent::Disconnect => self.host_disconnects += 1,
                HostEvent::Closed => self.host_closed += 1,
            },
            _ = tokio::time::sleep(Duration::from_millis(250)) => {},
        }
        self.runtime.reconcile();
    }
}

async fn recovery_case(case: RetryCase) {
    timeout(Duration::from_secs(60), async {
        let route = std::env::var("RDX_RECOVERY_ADDRESS").expect("explicit private IPv4 route required");
        let address = validate_lan_route(&route).expect("production private IPv4 route and public port required");
        assert_eq!(address.port(), rdx_control::PUBLIC_PORT);
        let root = fixture_root();
        let listener = timeout(STEP, TcpListener::bind(address)).await.expect("bind deadline").expect("exclusive fixture listener");
        let host_owner = timeout(STEP, ExperimentalLanHost::open(root.join("host"), ExperimentalStoreChannel::Development, tokio::time::Instant::now() + STEP)).await.expect("host open deadline").expect("disposable host store");
        let helper = timeout(STEP, ExperimentalLanHelper::open(root.join("helper"), ExperimentalStoreChannel::Development, tokio::time::Instant::now() + STEP)).await.expect("helper open deadline").expect("disposable helper store");
        timeout(STEP, host_owner.open_invitation(rdx_session::lan::PairingCode::parse(CODE).expect("synthetic invitation"))).await.expect("invitation deadline").expect("fixture invitation");
        let instance: HostInstance = "a".repeat(64).parse().expect("synthetic host instance");
        let (events, host_events) = mpsc::channel(8);
        let (release, gate) = oneshot::channel();
        let mut fixture = Harness::new(helper, instance.clone(), host_events);
        fixture.hosts.spawn(host(listener, host_owner, instance.clone(), events, gate, case));
        fixture.command(TerminalCommand::Open {
            request: RequestId::new().expect("request"), mode: RequestMode::Managed,
            target: Target::Lan { route, saved: None, expected_instance: Some(instance) },
            detail: None,
            display: None,
            app: None,
        });
        fixture.until("first admission", |f| f.windows.len() == 1 && f.answers == 1 && f.ice == 1 && f.host_admitted == 1).await;
        let first = fixture.bound[0];
        assert_eq!(fixture.runtime.owner.snapshot(first).expect("first attempt").phase, AttemptPhase::Active);
        let peer = fixture.observed[0].clone();
        let other = AttemptKey { request: RequestId::new().expect("fence probe"), ..first };
        fixture.input(0, WindowInput::ConnectionLost {});
        assert_eq!(fixture.runtime.owner.snapshot(first).expect("stopping attempt").stop_reason, Some(StopReason::AdmissionLost));
        assert!(fixture.runtime.peer_fenced(other, &peer));
        fixture.runtime.reconcile();
        fixture.until("first disconnect received", |f| f.host_disconnects == 1).await;
        fixture.command(TerminalCommand::Retry { attempt: first });
        fixture.until("premature retry rejected", |f| !f.errors.is_empty()).await;
        assert_eq!(fixture.errors, vec![ErrorCode::InvalidRequest]);
        fixture.errors.clear();
        assert_eq!(fixture.bound.len(), 1);
        assert_eq!(fixture.host_admitted, 1);
        assert_eq!(fixture.host_closed, 0);
        assert_eq!(fixture.joined, 0);
        assert!(fixture.runtime.peer_fenced(other, &peer));
        release.send(()).expect("release first disconnect acknowledgement");
        fixture.until("first cleanup", |f| f.ended.len() == 1 && f.closed.len() == 1 && f.host_closed == 1).await;
        assert_eq!(fixture.completed[0], (first, ViewerOutcome::IntentionalDisconnect, None));
        assert_eq!(fixture.ended[0], (first, ViewerOutcome::ConnectionLost));
        assert_eq!(fixture.closed[0], (first, ViewerOutcome::ConnectionLost));
        assert_eq!(fixture.joined, 1);
        assert!(fixture.runtime.tasks.is_empty());
        assert!(fixture.runtime.kinds.is_empty());
        assert!(!fixture.runtime.attempts.contains_key(&first));
        assert!(fixture.runtime.owner.snapshot(first).is_none());
        assert!(!fixture.runtime.peer_fenced(other, &peer));
        fixture.command(TerminalCommand::Retry { attempt: first });
        let (retry_outcome, retry_error, admissions) = match case {
            RetryCase::SameInstance => {
                fixture.until("second admission", |f| f.bound.len() == 2 && f.windows.len() == 2 && f.answers == 2 && f.ice == 2 && f.host_admitted == 2).await;
                assert!(fixture.observed[1] == peer, "retry retains host identity");
                let second = fixture.bound[1];
                assert_eq!(fixture.runtime.owner.snapshot(second).expect("retry attempt").phase, AttemptPhase::Active);
                fixture.input(1, WindowInput::Disconnect {});
                fixture.runtime.reconcile();
                fixture.until("second cleanup", |f| f.ended.len() == 2 && f.closed.len() == 2 && f.host_closed == 2).await;
                (ViewerOutcome::IntentionalDisconnect, None, 2)
            }
            RetryCase::ChangedInstance => {
                fixture.until("changed-instance retry cleanup", |f| f.ended.len() == 2 && f.closed.len() == 2).await;
                (ViewerOutcome::Fatal, Some(ErrorCode::AuthenticationFailed), 1)
            }
        };
        let second = fixture.bound[1];
        assert_ne!(first, second);
        assert_eq!(fixture.bound.len(), 2);
        assert_eq!(fixture.observed.len(), admissions);
        assert_eq!(fixture.windows.len(), admissions);
        assert_eq!(fixture.answers, admissions);
        assert_eq!(fixture.ice, admissions);
        assert_eq!(fixture.host_admitted, admissions);
        assert_eq!(fixture.host_closed, admissions);
        assert_eq!(fixture.joined, 2);
        assert_eq!(fixture.completed.len(), 2);
        assert!(fixture.runtime.tasks.is_empty());
        assert!(fixture.runtime.kinds.is_empty());
        assert!(fixture.runtime.attempts.is_empty());
        assert!(fixture.runtime.owner.snapshot(second).is_none());
        assert!(!fixture.runtime.peer_fenced(other, &peer));
        fixture.runtime.parent_command(ParentCommand::Shutdown {});
        fixture.runtime.owner.terminal_eof(fixture.connection, Instant::now());
        fixture.runtime.terminals.remove(&fixture.connection);
        fixture.runtime.reconcile();
        assert_eq!(fixture.runtime.owner.phase(), OwnerPhase::Closed);
        timeout(STEP, fixture.hosts.join_next()).await.expect("host join deadline").expect("host task").expect("host joined");
        assert!(fixture.hosts.is_empty());
        assert_eq!(fixture.completed[1], (second, retry_outcome, retry_error));
        assert_eq!(fixture.ended[1], (second, retry_outcome));
        assert_eq!(fixture.closed[1], (second, retry_outcome));
        assert_eq!(fixture.errors, retry_error.into_iter().collect::<Vec<_>>());
        println!("authenticated recovery passed: attempts=2 sessions={admissions} status=2 pairing=1 cleanups=2 retry_blocked=1 retry_outcome={retry_outcome:?}");
    }).await.expect("authenticated recovery overall deadline");
}

#[tokio::test]
#[ignore = "opt-in private LAN authenticated recovery; requires RDX_RECOVERY_ADDRESS and empty APFS RDX_RECOVERY_ROOT"]
async fn authenticated_owner_recovery_retries_only_after_joined_cleanup() {
    recovery_case(RetryCase::SameInstance).await;
}

#[tokio::test]
#[ignore = "opt-in private LAN authenticated recovery; requires RDX_RECOVERY_ADDRESS and empty APFS RDX_RECOVERY_ROOT"]
async fn authenticated_owner_recovery_rejects_changed_instance_as_fatal() {
    recovery_case(RetryCase::ChangedInstance).await;
}

fn recovery_runner() -> SessionRunner {
    Arc::new(|run| Box::pin(recovery_session(run)))
}

// The owner supplies the runner in production. This fixture exchanges real session
// signals and waits for the host's acknowledgement before its cleanup can be joined.
async fn recovery_session(run: crate::SessionRun) -> Result<ViewerOutcome, crate::SessionError> {
    let crate::SessionRun {
        attempt: _,
        mut session,
        mut input,
        output,
        mut stop,
        clipboard: _,
        native: _,
        public: _,
        display: _,
        app: _,
    } = run;
    let exchange = async {
        loop {
            let signal = tokio::select! {
                biased;
                _ = crate::wait_for_stop(&mut stop) => Signal::Disconnect,
                command = input.recv() => match command {
                    Some(Ok(Input::Signal(signal))) => signal,
                    Some(Ok(Input::MediaState(_))) => continue,
                    Some(Ok(Input::ClipboardStart(_) | Input::ClipboardCancel | Input::ClipboardSetup))
                    | Some(Err(())) => return Err(()),
                    None => Signal::Disconnect,
                },
                incoming = session.receive(STEP) => {
                    let event = match incoming.map_err(|_| ())? {
                        Some(Signal::Answer { sdp }) => WindowEvent::Answer { sdp },
                        Some(Signal::Ice { mid, mline, candidate }) => {
                            WindowEvent::Ice { mid, mline: mline.try_into().map_err(|_| ())?, candidate }
                        }
                        Some(Signal::Disconnect) => {
                            session.send(Signal::Disconnect).await.map_err(|_| ())?;
                            return Ok(ViewerOutcome::RemoteEnded);
                        }
                        Some(Signal::Offer { .. } | Signal::Clipboard { .. } | Signal::Still { .. }
                            | Signal::Direct { .. } | Signal::Control { .. } | Signal::Ended { .. }) => return Err(()),
                        None => continue,
                    };
                    (output.signaling)(event.to_renderer_json().map_err(|_| ())?).await?;
                    continue;
                },
            };
            match signal {
                Signal::Offer { .. } | Signal::Ice { .. } => {
                    session.send(signal).await.map_err(|_| ())?;
                }
                Signal::Disconnect => {
                    session.send(signal).await.map_err(|_| ())?;
                    timeout(STEP, async {
                        for _ in 0..256 {
                            match session.receive(STEP).await.map_err(|_| ())? {
                                Some(Signal::Disconnect) => return Ok(()),
                                Some(Signal::Ice { .. } | Signal::Answer { .. } | Signal::Clipboard { .. }
                                    | Signal::Still { .. }) | None => {},
                                Some(Signal::Offer { .. } | Signal::Direct { .. }
                                    | Signal::Control { .. } | Signal::Ended { .. }) => return Err(()),
                            }
                        }
                        Err(())
                    }).await.map_err(|_| ())??;
                    return Ok(ViewerOutcome::IntentionalDisconnect);
                }
                Signal::Answer { .. } | Signal::Clipboard { .. } | Signal::Still { .. }
                | Signal::Direct { .. } | Signal::Control { .. } | Signal::Ended { .. } => return Err(()),
            }
        }
    }.await;
    if session.close().await.is_err() {
        return Ok(ViewerOutcome::CleanupUncertain);
    }
    exchange.map_err(|()| crate::SessionError {
        code: ErrorCode::Internal,
        outcome: ViewerOutcome::Fatal,
    })
}
