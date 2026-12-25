#[cfg(feature = "agent-mcp")]
mod agent;
mod discovery;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) mod io;
#[cfg(target_os = "windows")]
#[path = "owner/io_windows.rs"]
pub(super) mod io;
#[cfg(all(test, target_os = "macos"))]
mod recovery_tests;
#[cfg(all(test, target_os = "macos"))]
mod runtime_fixture_tests;
pub(crate) mod session;
#[cfg(test)]
mod tests;

use crate::{Controller, ControllerReader, ControllerWriter, Input, SessionRunner};
use rdx_control::client_owner::{wire::*, *};
use rdx_control::ViewerOutcome;
use rdx_session::{DesktopRequest, PeerIdentity, Signal};
use std::{
    collections::HashMap,
    future::Future,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot, watch, OnceCell, OwnedSemaphorePermit, Semaphore};
use tokio::task::{Id, JoinSet};

const QUEUE: usize = 32;
/// A step is sent to a terminal only while fewer frames than this wait in its output queue,
/// so steps take at most the first four of its eight places. At least four always stay for
/// what a terminal cannot do without. A terminal that asked for steps and does not read can
/// therefore be cut off after four such frames, where one that did not ask is after eight.
const STEP_BACKLOG: usize = 4;

enum Event {
    Terminal(ConnectionId, TerminalCommand, OwnedSemaphorePermit),
}

struct SessionMessage {
    key: AttemptKey,
    event: SessionEvent,
    _credit: OwnedSemaphorePermit,
}

enum Incoming {
    Parent(ParentCommand),
    Terminal(Event),
    Session(SessionMessage),
    Accepted(std::io::Result<io::Terminal>),
}

enum SessionEvent {
    Connecting(oneshot::Sender<bool>),
    Observed {
        peer: PeerIdentity,
        instance: rdx_control::HostInstance,
        answer: oneshot::Sender<bool>,
    },
    Admitted {
        peer: PeerIdentity,
        answer: oneshot::Sender<bool>,
    },
    Saved([u8; 16]),
    PairingRequired(oneshot::Sender<bool>),
    Window(WindowEvent),
    Step(AttemptStep),
}

enum TaskResult {
    Parent,
    Terminal(ConnectionId),
    Session(AttemptKey, ViewerOutcome, Option<session::Failure>),
    List(ConnectionId, TerminalEvent),
}

#[derive(Clone, Copy)]
enum TaskKind {
    Parent,
    Terminal(ConnectionId),
    Session(AttemptKey),
    List(ConnectionId),
}

struct Outbound<T> {
    message: T,
    last: bool,
}

struct Terminal {
    output: mpsc::Sender<Outbound<TerminalEvent>>,
    stop: watch::Sender<bool>,
    expires: Instant,
    request: Option<Request>,
    one_shot: bool,
    result_query: bool,
    /// The terminal asked for the steps of its attempts, with a discovery start or an open.
    /// It is never taken back: a later open without the request rides the same connection.
    has_steps: bool,
}

struct Request {
    key: AttemptKey,
    target: Target,
    baseline: Option<discovery::Baseline>,
    /// The display the open named for its window (`rdx join --display`), for every attempt
    /// of the request.
    display: Option<u8>,
    /// The application the open named for its window to show alone (`rdx stream`), for every
    /// attempt of the request.
    app: Option<String>,
}

#[derive(Clone, Copy)]
enum AttemptOrigin {
    Terminal(ConnectionId),
    DirectGui(AttemptKey),
}

impl AttemptOrigin {
    fn terminal(self) -> Option<ConnectionId> {
        match self {
            Self::Terminal(connection) => Some(connection),
            Self::DirectGui(_) => None,
        }
    }
}

struct DirectContext {
    target: Target,
    peer: PeerIdentity,
    instance: rdx_control::HostInstance,
    /// Why the host turned away the recovery's last attempt, kept from that attempt's end
    /// until the recovery's own end is sent. Only the viewer is told it.
    reason: Option<EndReason>,
    /// The display of the request the window was handed over from.
    display: Option<u8>,
    /// The application of the request the window was handed over from.
    app: Option<String>,
}

struct Attempt {
    origin: AttemptOrigin,
    input: Option<mpsc::Sender<Result<Input, ()>>>,
    code: Option<mpsc::Sender<PairingCode>>,
    stop: watch::Sender<bool>,
    peer: Option<PeerIdentity>,
    instance: Option<rdx_control::HostInstance>,
    authentication_failed: bool,
    window: Option<WindowBinding>,
    stopping: bool,
    native: Option<crate::native_clipboard::Endpoint>,
    /// The last step the terminal was sent, so each goes out once and none out of order.
    step: Option<AttemptStep>,
}

struct Runtime {
    owner: Owner,
    terminals: HashMap<ConnectionId, Terminal>,
    attempts: HashMap<AttemptKey, Attempt>,
    direct: HashMap<AttemptKey, DirectContext>,
    tasks: JoinSet<TaskResult>,
    kinds: HashMap<Id, TaskKind>,
    events: mpsc::Sender<Event>,
    session_events: mpsc::Sender<SessionMessage>,
    parent: mpsc::Sender<Outbound<ParentEvent>>,
    parent_stop: watch::Sender<bool>,
    parent_alive: bool,
    final_sent: bool,
    accepted: bool,
    helper: session::Store,
    clipboard: Arc<Semaphore>,
    discovery: discovery::Discovery,
    native: Option<crate::native_clipboard::Broker>,
    runner: SessionRunner,
    request: DesktopRequest,
    /// The app's rules where the app serves, and none for the bridge.
    app: Option<AppRules>,
    #[cfg(feature = "agent-mcp")]
    agents: agent::Relay,
}

/// What the app's owner does that the bridge's does not.
pub(crate) struct AppRules {
    /// True while the app keeps windows open: the owner then never idles out.
    pub kept: watch::Receiver<bool>,
    /// Told after every turn whether the owner has nothing to do, windows apart.
    pub idle: Arc<std::sync::atomic::AtomicBool>,
}

/// What an attempt for one application's window asks a host for: the app's request with
/// `app-window` after its other names. A request that cannot take one more name is asked as it
/// is, and the viewer then fails the session for the feature it lacks, showing nothing.
fn showing_app(request: &DesktopRequest) -> DesktopRequest {
    let features = &request.features;
    let mut names = features.names().to_vec();
    if !features.contains(rdx_session::FEATURE_APP_WINDOW) {
        names.push(rdx_session::FEATURE_APP_WINDOW.to_owned());
    }
    DesktopRequest {
        transport: request.transport,
        features: rdx_session::Features::new(names).unwrap_or_else(|_| features.clone()),
    }
}

pub(crate) enum Environment {
    Installed,
    Acquired((io::Listener, session::Store, Option<AppRules>)),
    #[cfg(all(test, target_os = "macos"))]
    Fixture {
        terminal_directory: std::path::PathBuf,
        helper: session::SharedHelper,
    },
}

pub(crate) async fn run(runner: SessionRunner) -> std::io::Result<()> {
    run_controller(
        Controller::inherited()?,
        Environment::Installed,
        runner,
        DesktopRequest::default(),
    )
    .await
}

/// On Linux and Windows a parent that asks for it reads and writes text for the owner; macOS keeps
/// its native worker.
fn native_broker(
    requested: bool,
    access: Arc<Semaphore>,
    output: mpsc::Sender<Outbound<ParentEvent>>,
) -> Option<crate::native_clipboard::Broker> {
    if !requested || !cfg!(any(target_os = "linux", target_os = "windows")) {
        return None;
    }
    Some(crate::native_clipboard::Broker::new(
        access,
        Arc::new(move |message| {
            output
                .try_send(Outbound {
                    message,
                    last: false,
                })
                .map_err(|_| ())
        }),
    ))
}

pub(crate) async fn run_controller(
    controller: Controller,
    environment: Environment,
    runner: SessionRunner,
    request: DesktopRequest,
) -> std::io::Result<()> {
    let (mut read, write) = controller.into_split();
    let initial = tokio::time::timeout(Duration::from_secs(5), read.recv())
        .await
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "controller initialization expired",
            )
        })??;
    let ParentCommand::Initialize {
        channel,
        native_clipboard,
    } = initial
    else {
        return Err(invalid());
    };
    if channel.as_str() != rdx_control::CHANNEL {
        return Err(invalid());
    }
    let (listener, helper, app) = match environment {
        Environment::Acquired(acquired) => acquired,
        Environment::Installed => {
            let helper = Arc::new(OnceCell::new()).into();
            (io::Listener::acquire(channel)?, helper, None)
        }
        #[cfg(all(test, target_os = "macos"))]
        Environment::Fixture {
            terminal_directory,
            helper,
        } => (
            io::Listener::acquire_in(&terminal_directory)?,
            helper.into(),
            None,
        ),
    };
    let owner = Owner::new().map_err(|_| invalid())?;
    let (events, mut receive) = mpsc::channel(128);
    let (session_events, mut sessions) = mpsc::channel(64);
    let (parent_commands, mut commands) = mpsc::channel(32);
    let (parent, output) = mpsc::channel(QUEUE);
    let (parent_stop, stopped) = watch::channel(false);
    let clipboard = Arc::new(Semaphore::new(1));
    let native = native_broker(native_clipboard, clipboard.clone(), parent.clone());
    let mut runtime = Runtime {
        owner,
        terminals: HashMap::new(),
        attempts: HashMap::new(),
        direct: HashMap::new(),
        tasks: JoinSet::new(),
        kinds: HashMap::new(),
        events,
        session_events,
        parent,
        parent_stop,
        parent_alive: true,
        final_sent: false,
        accepted: false,
        helper,
        clipboard,
        native,
        runner,
        request,
        app,
        discovery: Default::default(),
        #[cfg(feature = "agent-mcp")]
        agents: Default::default(),
    };
    runtime.spawn(
        TaskKind::Parent,
        parent_task(read, write, output, stopped, parent_commands),
    );
    runtime.parent(ParentEvent::OwnerReady {
        owner: runtime.owner.incarnation(),
    });
    let startup_deadline = Instant::now() + Duration::from_secs(5);
    let mut idle_since = None;
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            result = runtime.tasks.join_next_with_id(), if !runtime.tasks.is_empty() => {
                match result {
                    Some(Ok((id, result))) => { runtime.kinds.remove(&id); runtime.finished(result); }
                    Some(Err(error)) => {
                        if let Some(kind) = runtime.kinds.remove(&error.id()) { runtime.failed(kind); }
                    }
                    None => {}
                }
            }
            _ = tick.tick() => { runtime.owner.advance(Instant::now()); runtime.discovery.tick(&runtime.helper); }
            incoming = async {
                tokio::select! {
                    Some(command) = commands.recv(), if runtime.parent_alive => Incoming::Parent(command),
                    Some(event) = receive.recv() => Incoming::Terminal(event),
                    Some(message) = sessions.recv() => Incoming::Session(message),
                    accepted = listener.accept(), if runtime.owner.phase() == OwnerPhase::Accepting && runtime.terminals.len() < MAX_REQUESTS => Incoming::Accepted(accepted),
                }
            } => {
                match incoming {
                    Incoming::Parent(command) => runtime.parent_command(command),
                    Incoming::Terminal(event) => runtime.event(event),
                    Incoming::Session(message) => runtime.session_event(message.key, message.event),
                    Incoming::Accepted(Ok(terminal)) => runtime.accept(terminal),
                    Incoming::Accepted(Err(_)) => runtime.shutdown(),
                }
            }
        }
        runtime.reconcile();
        let is_kept = runtime.app.as_ref().is_some_and(|app| *app.kept.borrow());
        let no_work = runtime.owner.can_idle_exit()
            && runtime.terminals.is_empty()
            && !runtime
                .kinds
                .values()
                .any(|kind| matches!(kind, TaskKind::Session(_) | TaskKind::List(_)));
        if let Some(app) = &runtime.app {
            app.idle
                .store(no_work, std::sync::atomic::Ordering::Release);
        }
        if !no_work || is_kept {
            idle_since = None;
        }
        let idle_expired = no_work
            && Instant::now()
                .saturating_duration_since(*idle_since.get_or_insert_with(Instant::now))
                >= Duration::from_secs(5);
        if runtime.owner.phase() == OwnerPhase::Accepting
            && !is_kept
            && ((runtime.accepted && idle_expired)
                || (!runtime.accepted && Instant::now() >= startup_deadline))
        {
            runtime.shutdown();
        }
        let workers_done = !runtime
            .kinds
            .values()
            .any(|kind| !matches!(kind, TaskKind::Parent));
        if runtime.owner.phase() != OwnerPhase::Accepting && workers_done {
            if runtime.owner.phase() == OwnerPhase::Closed {
                if runtime.parent_alive && !runtime.final_sent {
                    runtime.final_sent = true;
                    if runtime
                        .parent
                        .try_send(Outbound {
                            message: ParentEvent::OwnerClosed {},
                            last: true,
                        })
                        .is_err()
                    {
                        let _ = runtime.parent_stop.send(true);
                    }
                } else if !runtime.parent_alive {
                    return Ok(());
                }
            } else {
                let _ = runtime.parent_stop.send(true);
                if !runtime.parent_alive {
                    return Err(std::io::Error::other("session cleanup uncertain"));
                }
            }
        }
    }
}

impl Runtime {
    fn spawn(&mut self, kind: TaskKind, future: impl Future<Output = TaskResult> + Send + 'static) {
        let task = self.tasks.spawn(future);
        self.kinds.insert(task.id(), kind);
    }

    fn accept(&mut self, socket: io::Terminal) {
        let now = Instant::now();
        let Ok(connection) = self.owner.accept_terminal(now) else {
            return;
        };
        let (output, receive) = mpsc::channel(8);
        let (stop, stopped) = watch::channel(false);
        #[cfg(feature = "agent-mcp")]
        let pictures = self.agents.accepted(connection);
        self.terminals.insert(
            connection,
            Terminal {
                output,
                stop,
                expires: now + TERMINAL_LEASE,
                request: None,
                one_shot: false,
                result_query: false,
                has_steps: false,
            },
        );
        self.accepted = true;
        self.spawn(
            TaskKind::Terminal(connection),
            terminal_task(
                connection,
                self.owner.incarnation(),
                socket,
                receive,
                stopped,
                self.events.clone(),
                #[cfg(feature = "agent-mcp")]
                pictures,
            ),
        );
    }

    fn parent(&mut self, message: ParentEvent) {
        if self.parent_alive
            && self
                .parent
                .try_send(Outbound {
                    message,
                    last: false,
                })
                .is_err()
        {
            let _ = self.parent_stop.send(true);
            self.shutdown();
        }
    }

    fn terminal(&mut self, connection: ConnectionId, message: TerminalEvent, last: bool) {
        if let Some(terminal) = self.terminals.get(&connection) {
            if terminal
                .output
                .try_send(Outbound { message, last })
                .is_err()
            {
                let _ = terminal.stop.send(true);
                self.owner.terminal_eof(connection, Instant::now());
            }
        }
    }

    fn error(&mut self, connection: ConnectionId, code: ErrorCode, last: bool) {
        self.terminal(connection, TerminalEvent::Error { code }, last);
    }

    fn shutdown(&mut self) {
        self.owner.parent_eof(Instant::now());
        for terminal in self.terminals.values() {
            let _ = terminal.stop.send(true);
        }
    }

    fn event(&mut self, event: Event) {
        match event {
            Event::Terminal(connection, command, _credit) => {
                self.terminal_command(connection, command)
            }
        }
    }

    fn terminal_command(&mut self, connection: ConnectionId, command: TerminalCommand) {
        let now = Instant::now();
        self.owner.advance(now);
        let Some(context) = self.terminals.get(&connection) else {
            return;
        };
        if context.expires <= now || context.one_shot || self.owner.phase() != OwnerPhase::Accepting
        {
            return;
        }
        if command.validate().is_err() {
            self.error(connection, ErrorCode::InvalidRequest, false);
            return;
        }
        match command {
            TerminalCommand::Open {
                request,
                mode,
                target,
                detail,
                display,
                app,
            } => {
                // Only the app's window starts on another display or shows one application;
                // the bridge's shows the host's main display only, and would show it unsaid.
                if (display.is_some() || app.is_some()) && self.app.is_none() {
                    self.error(connection, ErrorCode::InvalidRequest, false);
                    return;
                }
                if self.discovery.active(connection)
                    && (mode != RequestMode::Managed
                        || self.owner.finish_managed(connection).is_err())
                {
                    self.error(connection, ErrorCode::Busy, false);
                    return;
                }
                match self.owner.open(connection, request, mode, now) {
                    Ok(key) => {
                        let terminal = self.terminals.get_mut(&connection).unwrap();
                        terminal.has_steps |= detail.is_some();
                        terminal.request = Some(Request {
                            key,
                            target: target.clone(),
                            baseline: None,
                            display,
                            app,
                        });
                        self.terminal(
                            connection,
                            TerminalEvent::Bound {
                                owner: self.owner.incarnation(),
                                attempt: key,
                            },
                            false,
                        );
                        self.start(AttemptOrigin::Terminal(connection), key, target, None);
                    }
                    Err(error) => self.error(connection, reducer_error(error), false),
                }
            }
            TerminalCommand::Renew { attempt, sequence } => {
                match self.owner.renew(connection, attempt, sequence, now) {
                    Ok(()) => {
                        self.terminals.get_mut(&connection).unwrap().expires = now + TERMINAL_LEASE
                    }
                    Err(error) => self.error(connection, reducer_error(error), false),
                }
            }
            TerminalCommand::Code {
                attempt,
                prompt,
                code,
            } => match self.owner.code_supplied(connection, attempt, prompt, now) {
                Ok(()) => {
                    let sent = self
                        .attempts
                        .get_mut(&attempt)
                        .and_then(|context| context.code.take())
                        .is_some_and(|sender| sender.try_send(code).is_ok());
                    if sent {
                        self.progress(attempt);
                    } else {
                        let _ = self.owner.cancel(connection, attempt, now);
                    }
                }
                Err(error) => self.error(connection, reducer_error(error), false),
            },
            TerminalCommand::Release { attempt, transfer } => {
                let committing = self.owner.snapshot(attempt).is_some_and(|snapshot| {
                    snapshot.ownership == Ownership::TerminalOwned
                        && snapshot.phase == AttemptPhase::TransferPending
                });
                let candidate = self.direct_candidate(connection, attempt);
                if committing && candidate.is_none() {
                    self.error(connection, ErrorCode::Internal, false);
                    return;
                }
                match self.owner.release(connection, attempt, transfer, now) {
                    Ok(result) => {
                        if result == HistoricalResult::Committed {
                            if let Some(context) = candidate {
                                self.direct.insert(attempt, context);
                                if let Some(active) = self.attempts.get_mut(&attempt) {
                                    active.origin = AttemptOrigin::DirectGui(attempt);
                                }
                            }
                        }
                        let key = TransferKey {
                            owner: self.owner.incarnation(),
                            attempt,
                            transfer,
                        };
                        let event = if result == HistoricalResult::Committed {
                            TerminalEvent::Transferred { key }
                        } else {
                            TerminalEvent::TransferResult { key, result }
                        };
                        self.terminal(connection, event, false);
                    }
                    Err(error) => self.error(connection, reducer_error(error), false),
                }
            }
            #[cfg(feature = "agent-mcp")]
            TerminalCommand::Agent { request } => self.agent_command(connection, request, now),
            // An owner that serves no agent refuses one's words, as one outside a development
            // build does.
            #[cfg(not(feature = "agent-mcp"))]
            TerminalCommand::Agent { .. } => {
                self.error(connection, ErrorCode::InvalidRequest, false)
            }
            TerminalCommand::TransferStatus { key } => {
                match self.owner.transfer_status(connection, key, now) {
                    Ok(result) => self.terminal(
                        connection,
                        TerminalEvent::TransferResult { key, result },
                        false,
                    ),
                    Err(error) => self.error(connection, reducer_error(error), false),
                }
            }
            TerminalCommand::Cancel { attempt } => {
                if let Err(error) = self.owner.cancel(connection, attempt, now) {
                    self.error(connection, reducer_error(error), false);
                }
            }
            TerminalCommand::Retry { attempt } => {
                let target = self
                    .terminals
                    .get(&connection)
                    .and_then(|terminal| terminal.request.as_ref())
                    .filter(|request| request.key == attempt)
                    .map(|request| request.target.clone());
                let Some(target) = target else {
                    self.error(connection, ErrorCode::InvalidRequest, false);
                    return;
                };
                match self.owner.managed_retry(connection, attempt, now) {
                    Ok(key) => {
                        self.terminals
                            .get_mut(&connection)
                            .unwrap()
                            .request
                            .as_mut()
                            .unwrap()
                            .key = key;
                        self.terminal(
                            connection,
                            TerminalEvent::Bound {
                                owner: self.owner.incarnation(),
                                attempt: key,
                            },
                            false,
                        );
                        let baseline = self.terminals[&connection]
                            .request
                            .as_ref()
                            .and_then(|request| request.baseline.clone());
                        self.start(AttemptOrigin::Terminal(connection), key, target, baseline);
                    }
                    Err(error) => self.error(connection, reducer_error(error), false),
                }
            }
            TerminalCommand::ResultQuery { key, token } => {
                if context.request.is_some() {
                    self.error(connection, ErrorCode::InvalidRequest, true);
                    return;
                }
                if self
                    .terminals
                    .values()
                    .filter(|terminal| terminal.result_query)
                    .count()
                    >= MAX_RESULT_QUERIES
                {
                    self.error(connection, ErrorCode::Busy, true);
                    return;
                }
                self.owner.terminal_eof(connection, now);
                let result = self
                    .owner
                    .accept_result_query(now)
                    .and_then(|query| self.owner.result_query(query, key, &token, now));
                let context = self.terminals.get_mut(&connection).unwrap();
                context.one_shot = true;
                context.result_query = true;
                match result {
                    Ok(result) => self.terminal(
                        connection,
                        TerminalEvent::TransferResult { key, result },
                        true,
                    ),
                    Err(error) => self.error(connection, reducer_error(error), true),
                }
            }
            TerminalCommand::List { after } => {
                if context.request.is_some() {
                    self.error(connection, ErrorCode::InvalidRequest, true);
                    return;
                }
                if self
                    .kinds
                    .values()
                    .filter(|kind| matches!(kind, TaskKind::List(_)))
                    .count()
                    >= 8
                {
                    self.error(connection, ErrorCode::Busy, true);
                    return;
                }
                let deadline = context
                    .expires
                    .checked_sub(Duration::from_secs(1))
                    .unwrap_or(now);
                if deadline <= now {
                    self.error(connection, ErrorCode::Expired, true);
                    return;
                }
                self.terminals.get_mut(&connection).unwrap().one_shot = true;
                let helper = self.helper.clone();
                self.spawn(TaskKind::List(connection), async move {
                    TaskResult::List(
                        connection,
                        session::devices(helper, after, tokio::time::Instant::from_std(deadline))
                            .await,
                    )
                });
            }
            TerminalCommand::DiscoverStart { mode, detail, list } => {
                match self.discovery.start(connection, mode, list, now) {
                    Ok(watch) => {
                        let terminal = self.terminals.get_mut(&connection).unwrap();
                        terminal.has_steps |= detail.is_some();
                        self.discovery_snapshot(connection, watch, now)
                    }
                    Err(error) => self.error(connection, error, false),
                }
            }
            TerminalCommand::DiscoverPoll { watch } => {
                self.discovery_snapshot(connection, watch, now)
            }
            TerminalCommand::DiscoverStop { watch } => {
                match self.discovery.stop(connection, watch) {
                    Ok(()) => {
                        self.owner.terminal_eof(connection, now);
                        let _ = self.terminals[&connection].stop.send(true);
                    }
                    Err(error) => self.error(connection, error, false),
                }
            }
            TerminalCommand::DiscoverDismiss { watch, selection } => {
                if let Err(error) = self.discovery.dismiss(connection, watch, selection, now) {
                    self.error(connection, error, false);
                }
            }
            TerminalCommand::OpenObserved {
                watch,
                selection,
                request,
            } => {
                if self.owner.finish_managed(connection).is_err() {
                    self.error(connection, ErrorCode::Busy, false);
                    return;
                }
                match self.discovery.select(connection, watch, selection, now) {
                    Ok((target, baseline)) => {
                        match self
                            .owner
                            .open(connection, request, RequestMode::Managed, now)
                        {
                            Ok(key) => {
                                self.terminals.get_mut(&connection).unwrap().request =
                                    Some(Request {
                                        key,
                                        target: target.clone(),
                                        baseline: Some(baseline.clone()),
                                        display: None,
                                        app: None,
                                    });
                                self.terminal(
                                    connection,
                                    TerminalEvent::Bound {
                                        owner: self.owner.incarnation(),
                                        attempt: key,
                                    },
                                    false,
                                );
                                self.start(
                                    AttemptOrigin::Terminal(connection),
                                    key,
                                    target,
                                    Some(baseline),
                                );
                            }
                            Err(error) => self.error(connection, reducer_error(error), false),
                        }
                    }
                    Err(error) => self.error(connection, error, false),
                }
            }
        }
    }

    fn direct_candidate(&self, connection: ConnectionId, key: AttemptKey) -> Option<DirectContext> {
        let attempt = self.attempts.get(&key)?;
        if !matches!(attempt.origin, AttemptOrigin::Terminal(owner) if owner == connection) {
            return None;
        }
        let request = self.terminals.get(&connection)?.request.as_ref()?;
        if request.key != key || request.baseline.is_some() {
            return None;
        }
        let instance = attempt.instance.clone()?;
        let target = match &request.target {
            Target::Tailscale { target, .. } => Target::Tailscale {
                target: target.clone(),
                expected_instance: Some(instance.clone()),
            },
            Target::Lan {
                route,
                saved: Some(handle),
                ..
            } => Target::Lan {
                route: route.clone(),
                saved: Some(*handle),
                expected_instance: Some(instance.clone()),
            },
            Target::Lan { saved: None, .. } => return None,
        };
        Some(DirectContext {
            target,
            peer: attempt.peer.clone()?,
            instance,
            reason: None,
            display: request.display,
            app: request.app.clone(),
        })
    }

    /// Has discovery ask the host of a terminal's ended attempt again at once.
    fn recheck_host(&mut self, connection: ConnectionId, now: Instant) {
        let terminal = self.terminals.get(&connection);
        let request = terminal.and_then(|terminal| terminal.request.as_ref());
        if let Some(Target::Lan { route, .. }) = request.map(|request| &request.target) {
            if let Ok(route) = route.parse() {
                self.discovery.recheck(route, now);
            }
        }
    }

    fn discovery_snapshot(&mut self, connection: ConnectionId, watch: WatchId, now: Instant) {
        match self.discovery.snapshot(connection, watch, now) {
            Ok(snapshot) => {
                if self.owner.discovery_renew(connection, now).is_err() {
                    self.error(connection, ErrorCode::Expired, false);
                    return;
                }
                self.terminals.get_mut(&connection).unwrap().expires = now + TERMINAL_LEASE;
                self.terminal(connection, snapshot, false);
            }
            Err(error) => self.error(connection, error, false),
        }
    }

    fn start(
        &mut self,
        origin: AttemptOrigin,
        key: AttemptKey,
        target: Target,
        baseline: Option<discovery::Baseline>,
    ) {
        let (input, commands) = mpsc::channel(QUEUE);
        let (code, codes) = mpsc::channel(1);
        let (stop, stopped) = watch::channel(false);
        let native = self.native.as_ref().map(|broker| broker.endpoint(key));
        self.attempts.insert(
            key,
            Attempt {
                origin,
                input: Some(input),
                code: Some(code),
                stop,
                peer: None,
                instance: None,
                authentication_failed: false,
                window: None,
                stopping: false,
                native: native.clone(),
                step: None,
            },
        );
        self.progress(key);
        let ownership = self.owner.snapshot(key).map(|snapshot| snapshot.ownership);
        let terminal = origin.terminal().and_then(|from| self.terminals.get(&from));
        let (display, app) = match origin {
            AttemptOrigin::Terminal(_) => terminal
                .and_then(|terminal| terminal.request.as_ref())
                .filter(|request| request.key == key)
                .map_or((None, None), |request| {
                    (request.display, request.app.clone())
                }),
            AttemptOrigin::DirectGui(origin) => {
                self.direct.get(&origin).map_or((None, None), |context| {
                    (context.display, context.app.clone())
                })
            }
        };
        let request = match app {
            Some(_) => showing_app(&self.request),
            None => self.request.clone(),
        };
        let job = session::Job {
            key,
            is_managed: ownership == Some(Ownership::ManagedLease),
            has_steps: terminal.is_some_and(|terminal| terminal.has_steps),
            target,
            baseline,
            helper: self.helper.clone(),
            events: self.session_events.clone(),
            credits: Arc::new(Semaphore::new(8)),
            input: commands,
            code: codes,
            stop: stopped,
            clipboard: self.clipboard.clone(),
            native,
            runner: self.runner.clone(),
            request,
            display,
            app,
        };
        self.spawn(TaskKind::Session(key), async move {
            let (outcome, failure) = job.run().await;
            TaskResult::Session(key, outcome, failure)
        });
    }

    fn progress(&mut self, key: AttemptKey) {
        if let (Some(attempt), Some(snapshot)) = (self.attempts.get(&key), self.owner.snapshot(key))
        {
            if let Some(connection) = attempt.origin.terminal() {
                self.terminal(
                    connection,
                    TerminalEvent::Progress {
                        attempt: key,
                        phase: snapshot.phase,
                    },
                    false,
                );
            }
        }
    }

    /// Tells the terminal an attempt came from that it reached `step`, when that terminal
    /// asked for steps. This is the one place a `Step` frame is built: a terminal that did
    /// not ask decodes strictly and would take one for a broken owner. A step is best effort
    /// and is passed over when it is not to be sent, never kept for later.
    fn step(&mut self, key: AttemptKey, step: AttemptStep) {
        let Some(connection) = self.step_terminal(key, step) else {
            return;
        };
        if let Some(attempt) = self.attempts.get_mut(&key) {
            attempt.step = Some(step);
        }
        let message = TerminalEvent::Step { attempt: key, step };
        let last = false;
        // Not through `terminal`, which stops a terminal whose queue is full.
        let output = &self.terminals[&connection].output;
        let _ = output.try_send(Outbound { message, last });
    }

    /// The terminal `step` of an attempt is sent to, when it is to be sent: the attempt's own
    /// terminal asked for steps, the attempt is still in a phase that has steps (a step can
    /// be read from the queue after the attempt has moved on or ended), the step has a name
    /// and comes after the last one sent, and the terminal's queue is short.
    fn step_terminal(&self, key: AttemptKey, step: AttemptStep) -> Option<ConnectionId> {
        use AttemptPhase::{Connecting, Negotiating, Starting};
        let attempt = self.attempts.get(&key)?;
        let connection = attempt.origin.terminal()?;
        let terminal = self.terminals.get(&connection)?;
        let phase = self.owner.snapshot(key)?.phase;
        let is_in_phase = matches!(phase, Starting | Connecting | Negotiating);
        let is_next = step != AttemptStep::Unknown && attempt.step < Some(step);
        let queued = terminal.output.max_capacity() - terminal.output.capacity();
        let is_sent = terminal.has_steps && is_in_phase && is_next && queued < STEP_BACKLOG;
        is_sent.then_some(connection)
    }

    fn parent_command(&mut self, command: ParentCommand) {
        if !self.parent_alive {
            return;
        }
        let now = Instant::now();
        self.owner.advance(now);
        match command {
            ParentCommand::Initialize { .. } | ParentCommand::Shutdown {} => self.shutdown(),
            ParentCommand::NativeClipboard {
                attempt,
                window,
                completion,
            } => {
                if self
                    .native
                    .as_ref()
                    .is_none_or(|broker| broker.complete(attempt, window, completion).is_err())
                {
                    self.shutdown();
                }
            }
            ParentCommand::WindowReady { attempt, window } => {
                if self.owner.window_ready(attempt, window, now).is_ok() {
                    self.step(attempt, AttemptStep::WindowLoaded);
                    self.offer(attempt);
                }
            }
            #[cfg(feature = "agent-mcp")]
            ParentCommand::AgentReply { call, reply } => self.agent_reply(call, reply),
            #[cfg(feature = "agent-mcp")]
            ParentCommand::AgentScreenshot {
                call,
                screenshot,
                planes,
            } => self.agent_screenshot(call, screenshot, planes),
            // An answer to a call this owner never relays answers nobody.
            #[cfg(not(feature = "agent-mcp"))]
            ParentCommand::AgentReply { .. } | ParentCommand::AgentScreenshot { .. } => {}
            ParentCommand::FirstFrame { attempt, window } => {
                if self.owner.first_frame(attempt, window, now).is_ok() {
                    self.offer(attempt);
                }
            }
            ParentCommand::AcceptOwnership {
                attempt,
                window,
                transfer,
                reconnect_for_secs,
            } => {
                let recovery = RecoveryLimit::from_secs(reconnect_for_secs);
                if let Ok(ready) = self
                    .owner
                    .window_accepts_ownership(attempt, window, transfer, recovery, now)
                {
                    if let Some(context) = self.attempts.get(&attempt) {
                        if let Some(connection) = context.origin.terminal() {
                            self.terminal(
                                connection,
                                TerminalEvent::ReadyToTransfer {
                                    key: ready.key,
                                    token: ready.token,
                                    release_in_ms: ready
                                        .release_by
                                        .saturating_duration_since(now)
                                        .as_millis()
                                        as u64,
                                },
                                false,
                            );
                        }
                    }
                }
            }
            ParentCommand::CancelRecovery { origin } => {
                let _ = self.owner.cancel_direct_recovery(origin, now);
            }
            ParentCommand::AbortRecovery { origin } => {
                let _ = self.owner.abort_direct_recovery(origin, now);
            }
            ParentCommand::WindowClosed { attempt, window } => {
                let _ = self.owner.window_closed(attempt, window, now);
            }
            ParentCommand::WindowInput {
                attempt,
                window,
                input,
            } => {
                let Some(snapshot) = self.owner.snapshot(attempt) else {
                    return;
                };
                if snapshot.window != Some(window) || snapshot.phase == AttemptPhase::Stopping {
                    return;
                }
                let step = window_step(&input);
                let input = match input {
                    WindowInput::Disconnect {} => {
                        let _ = self.owner.window_closed(attempt, window, now);
                        return;
                    }
                    WindowInput::ConnectionLost {} => {
                        let _ = self.owner.admission_lost(attempt, now);
                        return;
                    }
                    WindowInput::Offer { sdp } => Input::Signal(Signal::Offer { sdp }),
                    WindowInput::Ice {
                        mid,
                        mline,
                        candidate,
                    } => Input::Signal(Signal::Ice {
                        mid,
                        mline: mline as i32,
                        candidate,
                    }),
                    WindowInput::MediaState { connected } => Input::MediaState(connected),
                    WindowInput::ClipboardStart { direction } => {
                        Input::ClipboardStart(match direction {
                            ClipboardDirection::Send => rdx_session::clipboard::Direction::Send,
                            ClipboardDirection::Receive => {
                                rdx_session::clipboard::Direction::Receive
                            }
                        })
                    }
                    WindowInput::ClipboardCancel {} => Input::ClipboardCancel,
                    WindowInput::ClipboardSetup {} => Input::ClipboardSetup,
                };
                let sent = self
                    .attempts
                    .get(&attempt)
                    .and_then(|attempt| attempt.input.as_ref())
                    .is_some_and(|sender| sender.try_send(Ok(input)).is_ok());
                if !sent {
                    let _ = self.owner.admission_lost(attempt, now);
                } else if let Some(step) = step {
                    self.step(attempt, step);
                }
            }
        }
    }

    fn offer(&mut self, key: AttemptKey) {
        if let Ok(transfer) = self.owner.propose_transfer(key, Instant::now()) {
            if let Some(window) = self.attempts.get(&key).and_then(|attempt| attempt.window) {
                self.parent(ParentEvent::OfferOwnership {
                    attempt: key,
                    window,
                    transfer,
                });
                self.progress(key);
            }
        } else if self
            .owner
            .snapshot(key)
            .is_some_and(|snapshot| snapshot.phase == AttemptPhase::Active)
        {
            self.progress(key);
        }
    }

    fn session_event(&mut self, key: AttemptKey, event: SessionEvent) {
        let now = Instant::now();
        self.owner.advance(now);
        let live = self
            .owner
            .snapshot(key)
            .is_some_and(|snapshot| snapshot.phase != AttemptPhase::Stopping);
        match event {
            SessionEvent::PairingRequired(answer) => {
                // The code is asked for only once a terminal that may enter it is known, so
                // the two are found in turn and never together.
                let terminal = self
                    .attempts
                    .get(&key)
                    .and_then(|attempt| attempt.origin.terminal())
                    .filter(|connection| live && self.terminals.contains_key(connection));
                let permitted = match terminal {
                    Some(connection) => self
                        .owner
                        .need_code(key, now + Duration::from_secs(120), now)
                        .ok()
                        .map(|prompt| (connection, prompt)),
                    None => None,
                };
                if let Some((connection, prompt)) = permitted {
                    self.terminal(
                        connection,
                        TerminalEvent::NeedCode {
                            attempt: key,
                            prompt,
                            expires_in_ms: 120_000,
                        },
                        false,
                    );
                    let _ = answer.send(true);
                } else {
                    let _ = answer.send(false);
                }
            }
            SessionEvent::Connecting(answer) => {
                let permitted = live
                    && self
                        .owner
                        .connecting(key, now + Duration::from_secs(15), now)
                        .is_ok();
                let _ = answer.send(permitted);
                if permitted {
                    self.progress(key);
                }
            }
            SessionEvent::Observed {
                peer,
                instance,
                answer,
            } => {
                let fenced = self.peer_fenced(key, &peer);
                let pinned = self
                    .attempts
                    .get(&key)
                    .is_some_and(|attempt| match attempt.origin {
                        AttemptOrigin::Terminal(_) => true,
                        AttemptOrigin::DirectGui(origin) => {
                            self.direct.get(&origin).is_some_and(|context| {
                                context.peer == peer && context.instance == instance
                            })
                        }
                    });
                let permitted = live && !fenced && pinned;
                if permitted {
                    if let Some(attempt) = self.attempts.get_mut(&key) {
                        if let Some(connection) = attempt.origin.terminal() {
                            self.discovery.authenticated(connection, &peer, &instance);
                        }
                        attempt.peer = Some(peer);
                        attempt.instance = Some(instance);
                    }
                } else if !pinned {
                    if let Some(attempt) = self.attempts.get_mut(&key) {
                        attempt.authentication_failed = true;
                    }
                }
                if fenced {
                    if let Some(connection) = self
                        .attempts
                        .get(&key)
                        .and_then(|attempt| attempt.origin.terminal())
                    {
                        self.error(connection, ErrorCode::CleanupUncertain, false);
                    }
                }
                let _ = answer.send(permitted);
            }
            SessionEvent::Admitted { peer, answer } => {
                let fenced = self.peer_fenced(key, &peer);
                let exact_peer = self
                    .attempts
                    .get(&key)
                    .is_some_and(|attempt| attempt.peer.as_ref() == Some(&peer));
                if !exact_peer {
                    if let Some(attempt) = self.attempts.get_mut(&key) {
                        attempt.authentication_failed = true;
                    }
                }
                let binding = WindowId::new().map(|window| WindowBinding {
                    window,
                    renderer: RendererEpoch(1),
                });
                let permitted = if let Ok(window) = binding {
                    if live
                        && !fenced
                        && exact_peer
                        && self
                            .owner
                            .authenticated_admission(
                                key,
                                window,
                                now + Duration::from_secs(45),
                                now,
                            )
                            .is_ok()
                    {
                        let attempt = self.attempts.get_mut(&key).unwrap();
                        attempt.window = Some(window);
                        if let Some(native) = &attempt.native {
                            let _ = native.window.set(window);
                        }
                        self.parent(ParentEvent::OpenWindow {
                            attempt: key,
                            window,
                        });
                        #[cfg(feature = "agent-mcp")]
                        self.tell_window_target(key, window);
                        self.progress(key);
                        self.owner
                            .snapshot(key)
                            .is_some_and(|snapshot| snapshot.phase != AttemptPhase::Stopping)
                    } else {
                        false
                    }
                } else {
                    false
                };
                let _ = answer.send(permitted);
            }
            SessionEvent::Saved(handle) => {
                let request = self
                    .attempts
                    .get(&key)
                    .and_then(|attempt| attempt.origin.terminal())
                    .and_then(|connection| self.terminals.get_mut(&connection))
                    .and_then(|terminal| terminal.request.as_mut())
                    .filter(|request| request.key == key);
                if let Some(request) = request {
                    if let Target::Lan { saved, .. } = &mut request.target {
                        *saved = Some(handle);
                    }
                }
            }
            SessionEvent::Window(event) => {
                if live {
                    if let Some(window) = self.attempts.get(&key).and_then(|attempt| attempt.window)
                    {
                        let is_answer = matches!(event, WindowEvent::Answer { .. });
                        self.parent(ParentEvent::WindowEvent {
                            attempt: key,
                            window,
                            event,
                        });
                        if is_answer {
                            self.step(key, AttemptStep::AnswerReceived);
                        }
                    }
                }
            }
            // Judged here, when it is read: a finished attempt is handled before what it
            // still had queued, so its end may already have been sent.
            SessionEvent::Step(step) => self.step(key, step),
        }
    }

    fn peer_fenced(&self, key: AttemptKey, peer: &PeerIdentity) -> bool {
        self.attempts.iter().any(|(other, attempt)| {
            *other != key
                && attempt.peer.as_ref() == Some(peer)
                && (attempt.stopping
                    || self
                        .owner
                        .snapshot(*other)
                        .is_some_and(|snapshot| snapshot.phase == AttemptPhase::Stopping))
        })
    }

    fn reconcile(&mut self) {
        let now = Instant::now();
        for connection in self.discovery.expire(now) {
            self.owner.terminal_eof(connection, now);
            if let Some(terminal) = self.terminals.get(&connection) {
                let _ = terminal.stop.send(true);
            }
        }
        for terminal in self.terminals.values() {
            if terminal.expires <= now {
                let _ = terminal.stop.send(true);
            }
        }
        #[cfg(feature = "agent-mcp")]
        self.agent_flush();
        for (key, _) in self.owner.stopping() {
            if let Some(attempt) = self.attempts.get_mut(&key) {
                if !attempt.stopping {
                    attempt.stopping = true;
                    let _ = attempt.stop.send(true);
                    attempt.input.take();
                    attempt.code.take();
                    self.progress(key);
                }
            }
        }
        self.recovery_tick(now);
    }

    fn recovery_tick(&mut self, now: Instant) {
        for ended in self.owner.take_direct_recovery_ends() {
            let context = self.direct.remove(&ended.origin);
            self.parent(ParentEvent::RecoveryEnded {
                origin: ended.origin,
                outcome: ended.outcome,
                reason: context.and_then(|context| context.reason),
            });
        }
        let origins: Vec<_> = self.direct.keys().copied().collect();
        for origin in origins {
            match self.owner.direct_recovery_snapshot(origin, now) {
                Some(snapshot) if snapshot.phase == DirectRecoveryPhase::Ready => {
                    let Some(context) = self.direct.get(&origin) else {
                        continue;
                    };
                    let target = context.target.clone();
                    if let Ok(key) = self.owner.direct_retry(origin, now) {
                        self.start(AttemptOrigin::DirectGui(origin), key, target, None);
                    }
                }
                None => {
                    self.direct.remove(&origin);
                }
                _ => {}
            }
        }
    }

    fn finished(&mut self, result: TaskResult) {
        match result {
            TaskResult::Parent => {
                self.parent_alive = false;
                self.shutdown();
            }
            TaskResult::Terminal(connection) => {
                self.terminals.remove(&connection);
                self.discovery.remove(connection);
                self.owner.terminal_eof(connection, Instant::now());
                #[cfg(feature = "agent-mcp")]
                self.agent_ended(connection);
            }
            TaskResult::List(connection, event) => self.terminal(connection, event, true),
            TaskResult::Session(key, outcome, failure) => {
                let Some(attempt) = self.attempts.get(&key) else {
                    return;
                };
                let origin = attempt.origin;
                let authentication_failed = attempt.authentication_failed;
                let now = Instant::now();
                let (outcome, failure) = if authentication_failed {
                    // A host that is not the one this attempt was pinned to refused nothing:
                    // the code stands alone, whatever the attempt's task ended on.
                    let code = ErrorCode::AuthenticationFailed;
                    (ViewerOutcome::Fatal, Some(session::Failure::from(code)))
                } else {
                    let (outcome, failure) = self.direct_unavailable(origin, outcome, failure);
                    if outcome == ViewerOutcome::IntentionalDisconnect
                        && self.owner.snapshot(key).is_some_and(|snapshot| {
                            snapshot.stop_reason == Some(StopReason::AdmissionLost)
                        })
                    {
                        (ViewerOutcome::ConnectionLost, failure)
                    } else {
                        (outcome, failure)
                    }
                };
                // The code is all a terminal is sent. The reason goes to the viewer alone.
                let error = failure.map(|failure| failure.code);
                let reason = failure.and_then(|failure| failure.reason);
                let reconnecting = match origin {
                    AttemptOrigin::Terminal(_) => false,
                    AttemptOrigin::DirectGui(lease) => self
                        .owner
                        .direct_recovery_snapshot(lease, now)
                        .is_some_and(|snapshot| snapshot.phase != DirectRecoveryPhase::Active),
                };
                let _ = self.owner.admission_lost(key, now);
                let recoverable = if matches!(origin, AttemptOrigin::DirectGui(_)) {
                    self.owner
                        .direct_recovery_outcome(key, outcome, error, now)
                        .unwrap_or(false)
                } else {
                    false
                };
                if let Some(connection) = origin.terminal() {
                    self.recheck_host(connection, now);
                    if let Some(error) = error {
                        self.error(connection, error, false);
                    }
                    self.terminal(
                        connection,
                        TerminalEvent::Ended {
                            attempt: key,
                            outcome,
                        },
                        false,
                    );
                }
                let cleaned = outcome != ViewerOutcome::CleanupUncertain
                    && self.owner.cleanup_complete(key).is_ok();
                if cleaned {
                    self.attempts.remove(&key);
                }
                if let AttemptOrigin::DirectGui(lease) = origin {
                    if recoverable && cleaned {
                        self.parent(ParentEvent::RecoveryWaiting {
                            origin: lease,
                            attempt: key,
                        });
                        return;
                    }
                    if !cleaned {
                        let _ = self.owner.direct_recovery_outcome(
                            key,
                            ViewerOutcome::CleanupUncertain,
                            Some(ErrorCode::CleanupUncertain),
                            now,
                        );
                        self.direct.remove(&lease);
                        self.parent(ParentEvent::AttemptClosed {
                            attempt: key,
                            outcome: ViewerOutcome::CleanupUncertain,
                            reason: None,
                        });
                        return;
                    }
                    if reconnecting {
                        // The recovery's end is sent once the owner gives it out, after this
                        // attempt's cleanup: the reason waits beside the request until then.
                        self.direct
                            .entry(lease)
                            .and_modify(|context| context.reason = reason);
                        return;
                    }
                    self.direct.remove(&lease);
                }
                self.parent(ParentEvent::AttemptClosed {
                    attempt: key,
                    outcome,
                    reason,
                });
            }
        }
    }

    /// What an attempt that the host answered without a Direct session ends on. A terminal
    /// of the app's owner, for the attempt it opened itself, is told so: it says how to fix
    /// that on the host. The app's own windows are told a failed connection, as an owner from
    /// before the app would have said, and the bridge never hears the answer at all, since it
    /// asks for no Direct session.
    fn direct_unavailable(
        &self,
        origin: AttemptOrigin,
        outcome: ViewerOutcome,
        failure: Option<session::Failure>,
    ) -> (ViewerOutcome, Option<session::Failure>) {
        let Some(failure) = failure.filter(|failure| failure.code == ErrorCode::DirectUnavailable)
        else {
            return (outcome, failure);
        };
        if matches!(origin, AttemptOrigin::Terminal(_)) && self.app.is_some() {
            return (outcome, Some(failure));
        }
        let code = ErrorCode::ConnectionFailed;
        let failure = session::Failure { code, ..failure };
        (ViewerOutcome::ConnectionLost, Some(failure))
    }

    fn failed(&mut self, kind: TaskKind) {
        self.finished(match kind {
            TaskKind::Parent => TaskResult::Parent,
            TaskKind::Terminal(connection) => TaskResult::Terminal(connection),
            TaskKind::Session(key) => TaskResult::Session(
                key,
                ViewerOutcome::CleanupUncertain,
                Some(ErrorCode::CleanupUncertain.into()),
            ),
            TaskKind::List(connection) => TaskResult::List(
                connection,
                TerminalEvent::Error {
                    code: ErrorCode::Internal,
                },
            ),
        });
    }
}

async fn terminal_task(
    connection: ConnectionId,
    owner: OwnerInstance,
    socket: io::Terminal,
    mut output: mpsc::Receiver<Outbound<TerminalEvent>>,
    mut stop: watch::Receiver<bool>,
    events: mpsc::Sender<Event>,
    #[cfg(feature = "agent-mcp")] mut pictures: mpsc::Receiver<AgentPlanes>,
) -> TaskResult {
    let (mut reader, mut writer) = socket.into_split();
    let greeting = TerminalEvent::Hello { owner };
    tokio::select! {
        biased;
        _ = stop.changed() => return TaskResult::Terminal(connection),
        result = writer.send(&greeting) => {
            if result.is_err() { return TaskResult::Terminal(connection); }
        }
    }
    let credits = Arc::new(Semaphore::new(8));
    let read = async {
        loop {
            let command = match reader.recv().await {
                Ok(Some(command)) => command,
                Ok(None) => continue,
                Err(error) => break Err::<(), _>(error),
            };
            let credit = credits
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| invalid())?;
            events
                .send(Event::Terminal(connection, command, credit))
                .await
                .map_err(|_| invalid())?;
        }
    };
    let write = async {
        while let Some(output) = output.recv().await {
            writer.send(&output.message).await?;
            // A screenshot's header is followed by its planes, which wait beside the queue.
            #[cfg(feature = "agent-mcp")]
            if let TerminalEvent::Agent {
                reply: AgentReply::Screenshot { .. },
            } = &output.message
            {
                let planes = pictures.try_recv().map_err(|_| invalid())?;
                for (index, bytes) in planes.as_bytes().chunks(MAX_AGENT_CHUNK).enumerate() {
                    let index = u32::try_from(index).map_err(|_| invalid())?;
                    let bytes = bytes.to_vec();
                    writer
                        .send(&TerminalEvent::AgentChunk { index, bytes })
                        .await?;
                }
            }
            if output.last {
                break;
            }
        }
        Ok::<(), std::io::Error>(())
    };
    tokio::select! { biased; _ = stop.changed() => {}, _ = read => {}, _ = write => {} }
    TaskResult::Terminal(connection)
}

async fn parent_task(
    mut reader: ControllerReader,
    mut writer: ControllerWriter,
    mut output: mpsc::Receiver<Outbound<ParentEvent>>,
    mut stop: watch::Receiver<bool>,
    events: mpsc::Sender<ParentCommand>,
) -> TaskResult {
    let read = async {
        loop {
            let command = match reader.recv().await {
                Ok(command) => command,
                Err(error) => break Err::<(), _>(error),
            };
            events.send(command).await.map_err(|_| invalid())?;
        }
    };
    let write = async {
        while let Some(output) = output.recv().await {
            writer.send(&output.message).await?;
            if output.last {
                break;
            }
        }
        Ok::<(), std::io::Error>(())
    };
    tokio::select! { biased; _ = stop.changed() => {}, _ = read => {}, _ = write => {} }
    TaskResult::Parent
}

/// The step an attempt has reached once this input from its window is passed on to it.
fn window_step(input: &WindowInput) -> Option<AttemptStep> {
    match input {
        WindowInput::Offer { .. } => Some(AttemptStep::OfferSent),
        WindowInput::MediaState { connected: true } => Some(AttemptStep::MediaConnected),
        _ => None,
    }
}

fn invalid() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid owner protocol")
}

fn reducer_error(error: Error) -> ErrorCode {
    match error {
        Error::Capacity => ErrorCode::Busy,
        Error::Expired => ErrorCode::Expired,
        Error::Draining => ErrorCode::Unavailable,
        Error::Entropy => ErrorCode::Internal,
        _ => ErrorCode::InvalidRequest,
    }
}
