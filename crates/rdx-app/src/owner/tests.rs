//! The app's owner at its two edges: a terminal on the real socket, and the session runner
//! the owner hands admitted sessions to, with sessions a host end in this process admitted
//! over loopback. A terminal's LAN target must be a private address on the public port, so
//! no attempt here goes from a terminal to a host: the owner's own tests cover that path,
//! and these start where it hands over.
//!
//! Loopback media is refused outside the core's own tests, so no session here presents: the
//! host end admits it and answers nothing else.

use super::*;
use crate::test_support::{Asked, Root, Services, Windows, WAIT};
use rdx_client_owner::{SessionOutput, SessionRun};
use rdx_control::client_owner::wire::{read_terminal_event, ParentEvent, TerminalEvent};
use rdx_control::client_owner::{AttemptKey, RendererEpoch, TransferId, WindowBinding, WindowId};
use rdx_control::ViewerOutcome;
use rdx_input::displays::{
    decode_select, encode_state, Entry, PictureReason, Select, SelectResult, State as DisplayState,
};
use rdx_session::lan::{
    ExperimentalLanHelper, ExperimentalLanHost, ExperimentalStoreChannel, LanIngress, PairingCode,
};
use rdx_session::peer_name::Sharing;
use rdx_session::{AuthenticatedIntent, DesktopService, Features, HostInstance, Session};
#[cfg(not(feature = "bindings"))]
use rdx_viewer_core::facade::DisplayList;
use rdx_viewer_core::facade::{
    AudioState, ClipboardEvent, CursorEvent, EndedReason, FailReason, InputState, PathInfo,
    QualityNotice, QualityStatus, SessionState, SessionStats,
};
use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc as std_mpsc;
use tokio::sync::{oneshot, Semaphore};
use tokio::time::Instant;

const CODE: &[u8; 8] = b"ABCD2345";

/// The pairing library turns a third password computation away as busy, and a host's store
/// and a pairing each make some, so the tests with a host end take turns.
static HOSTS: Mutex<()> = Mutex::new(());

fn until() -> Instant {
    Instant::now() + WAIT
}

/// A window's session events: the states, and the host's display lists, as the shell would
/// see them.
#[derive(Default)]
struct Seen {
    states: Mutex<Vec<SessionState>>,
    #[cfg(not(feature = "bindings"))]
    lists: Mutex<Vec<DisplayList>>,
    changed: Condvar,
}

impl Seen {
    fn wait_for(&self, state: SessionState) {
        let states = self.states.lock().unwrap();
        let waited = self
            .changed
            .wait_timeout_while(states, WAIT, |states| !states.contains(&state));
        let (states, _) = waited.unwrap();
        assert!(states.contains(&state), "never {state:?}, only {states:?}");
    }

    fn states(&self) -> Vec<SessionState> {
        self.states.lock().unwrap().clone()
    }

    /// The ids of the displays in the first list that named any (the core also gives the
    /// empty list it holds before the host answers), once there is one.
    #[cfg(not(feature = "bindings"))]
    fn first_listed_ids(&self) -> Option<Vec<u8>> {
        let deadline = until();
        while Instant::now() < deadline {
            let lists = self.lists.lock().unwrap();
            if let Some(list) = lists.iter().find(|list| !list.displays.is_empty()) {
                return Some(list.displays.iter().map(|display| display.id).collect());
            }
            drop(lists);
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    }
}

impl SessionEvents for Seen {
    fn on_state(&self, state: SessionState) {
        self.states.lock().unwrap().push(state);
        self.changed.notify_all();
    }
    fn on_stats(&self, _stats: SessionStats) {}
    fn on_cursor(&self, _event: CursorEvent) {}
    fn on_clipboard(&self, _event: ClipboardEvent) {}
    fn on_input(&self, _state: InputState) {}
    fn on_path(&self, _path: PathInfo) {}
    fn on_quality(&self, _status: QualityStatus) {}
    fn on_notice(&self, _notice: Option<QualityNotice>) {}
    fn on_audio(&self, _state: AudioState) {}
    #[cfg(not(feature = "bindings"))]
    fn on_displays(&self, list: DisplayList) {
        self.lists.lock().unwrap().push(list);
    }
}

/// A host end on loopback, on a runtime of its own: it pairs with the code [`CODE`], admits
/// every desktop request it is asked with `service`, and answers nothing else.
struct Host {
    route: SocketAddr,
    stops: mpsc::UnboundedSender<()>,
    done: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Host {
    fn start(root: PathBuf, service: DesktopService) -> Self {
        Self::start_with(root, service, None)
    }

    /// As `start`, and each session it admits is sent a list of two displays, the main one
    /// shown; every display the viewer then asks for goes to `selects`.
    fn start_with(
        root: PathBuf,
        service: DesktopService,
        selects: Option<std_mpsc::Sender<Select>>,
    ) -> Self {
        let (started, route) = std_mpsc::channel();
        let (stops, stopping) = mpsc::unbounded_channel();
        let (done, is_done) = oneshot::channel();
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let serving = serve_host(root, service, started, stopping, is_done, selects);
            runtime.block_on(serving);
        });
        let route = route.recv_timeout(WAIT).unwrap();
        Self {
            route,
            stops,
            done: Some(done),
            thread: Some(thread),
        }
    }

    /// Every session the host admitted is told that the host stops.
    fn stop_sessions(&self) {
        self.stops.send(()).unwrap();
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        drop(self.done.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

async fn serve_host(
    root: PathBuf,
    service: DesktopService,
    started: std_mpsc::Sender<SocketAddr>,
    mut stopping: mpsc::UnboundedReceiver<()>,
    mut is_done: oneshot::Receiver<()>,
    selects: Option<std_mpsc::Sender<Select>>,
) {
    let channel = ExperimentalStoreChannel::Development;
    let host = ExperimentalLanHost::open(root, channel, until()).await;
    let host = Arc::new(host.unwrap());
    let code = PairingCode::parse(CODE).unwrap();
    host.open_invitation(code).await.unwrap();
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    started.send(listener.local_addr().unwrap()).unwrap();
    let service = Arc::new(service);
    let (admitted, mut sessions) = mpsc::unbounded_channel::<Session>();
    let mut held = Vec::new();
    let mut receipts = Vec::new();
    loop {
        tokio::select! {
            _ = &mut is_done => break,
            Ok((socket, _)) = listener.accept() => {
                let (host, service, admitted) = (host.clone(), service.clone(), admitted.clone());
                tokio::spawn(async move {
                    let instance: HostInstance = "a".repeat(64).parse().unwrap();
                    let ingress = host.ingress(socket, &instance, until()).await;
                    if let Ok(LanIngress::AuthenticatedIntent(AuthenticatedIntent::Desktop(asked))) =
                        ingress
                    {
                        if let Ok(session) = asked.desktop(&service).await {
                            let _ = admitted.send(session);
                        }
                    }
                });
            }
            Some(mut session) = sessions.recv() => {
                if selects.is_some() {
                    // Kept until written: a receipt dropped before then fails the session.
                    let receipt = session.enqueue_control(&two_displays()).unwrap();
                    receipts.extend(receipt);
                }
                held.push(session);
            }
            () = tokio::time::sleep(Duration::from_millis(5)), if selects.is_some() => {
                for session in &mut held {
                    let heard = session.receive(Duration::from_millis(1)).await;
                    if let Ok(Some(rdx_session::Signal::Control { message })) = heard {
                        if let (Some(selects), Ok(select)) = (&selects, decode_select(&message)) {
                            let _ = selects.send(select);
                        }
                    }
                }
            }
            Some(()) = stopping.recv() => {
                for session in &mut held {
                    // A receipt dropped before its frame was written fails the session, so
                    // the word is waited for.
                    let mut said = session.enqueue_host_stopped().unwrap();
                    let deadline = until();
                    while said.try_complete().unwrap().is_none() {
                        assert!(Instant::now() < deadline, "the host's word was never written");
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                }
            }
        }
    }
    for mut session in held {
        let _ = session.close().await;
    }
}

/// A DISPLAY_STATE of a host with two displays side by side, its main one shown. Their ids,
/// 5 and 9, are not their places 1 and 2, so a test tells a place from the host's id.
fn two_displays() -> Vec<u8> {
    let display = |id: u8, x: i32| Entry {
        id,
        is_main: id == 5,
        is_built_in: id == 5,
        is_mirrored: false,
        is_selectable: true,
        pixel_width: 2560,
        pixel_height: 1440,
        scale_percent: 100,
        x,
        y: 0,
        width: 2560,
        height: 1440,
        refresh_hz: 60,
        rotation: 0,
    };
    let state = DisplayState {
        is_input_held: false,
        has_more_displays: false,
        list_rev: 1,
        picture_gen: 1,
        layout_gen: 1,
        select_serial: 0,
        select_result: SelectResult::Applied,
        reason: PictureReason::SessionStart,
        current_display: 5,
        displays: vec![display(5, 0), display(9, 2560)],
    };
    encode_state(&state).unwrap()
}

/// A session the host at `route` admitted for this viewer, as the owner's join makes one:
/// paired with the code, under the store at `root`, with `request`, what the app asks a host
/// for. The helper is the store's role, which the session rests on while it lasts.
async fn admitted(
    root: PathBuf,
    route: SocketAddr,
    request: rdx_session::DesktopRequest,
) -> (ExperimentalLanHelper, Session) {
    let channel = ExperimentalStoreChannel::Development;
    let helper = ExperimentalLanHelper::open(root, channel, until()).await;
    let helper = helper.unwrap();
    let code = PairingCode::parse(CODE).unwrap();
    let paired = helper.pair(route, code, until()).await.unwrap();
    let sharing = Sharing::Unavailable;
    let session = helper
        .connect_desktop_with(paired.handle(), route, None, &sharing, request, until())
        .await
        .unwrap();
    (helper, session)
}

/// The owner's run of `session` for `attempt`, as its job hands one over, with the stop the
/// owner keeps and the window's input, which stays open while the run lasts.
fn session_run(
    attempt: AttemptKey,
    session: Session,
    display: Option<u8>,
) -> (
    SessionRun,
    watch::Sender<bool>,
    mpsc::Sender<Result<rdx_client_owner::Input, ()>>,
) {
    let (stop, stopped) = watch::channel(false);
    let (input, kept_input) = mpsc::channel(1);
    let output = SessionOutput {
        immediate: Arc::new(|_| Ok(())),
        signaling: Arc::new(|_| Box::pin(async { Ok(()) })),
    };
    let run = SessionRun {
        attempt,
        session,
        input: kept_input,
        output,
        clipboard: Arc::new(Semaphore::new(1)),
        native: None,
        public: true,
        stop: Some(stopped),
        display,
        app: None,
    };
    (run, stop, input)
}

/// The owner's side of the runner: the app's shared state as `start` makes it, with the
/// commands the app sends the owner, and the owner's events going in through the app's own
/// drain.
///
/// Its fields are dropped in order: the viewer's end first, then its runtime, the host end,
/// the directories, and last the turn.
struct Runner {
    app: AppOwner,
    commands: mpsc::UnboundedReceiver<ParentCommand>,
    events: mpsc::Sender<ParentEvent>,
    asked: std_mpsc::Receiver<Asked>,
    attempt: AttemptKey,
    binding: WindowBinding,
    stop: watch::Sender<bool>,
    finished: Option<tokio::task::JoinHandle<Result<ViewerOutcome, String>>>,
    run: Option<SessionRun>,
    _input: mpsc::Sender<Result<rdx_client_owner::Input, ()>>,
    /// Kept for the session's life, as the owner keeps its job's.
    _helper: ExperimentalLanHelper,
    runtime: tokio::runtime::Runtime,
    host: Host,
    _roots: (Root, Root),
    _turn: MutexGuard<'static, ()>,
}

impl Runner {
    /// A session admitted by a host that serves `service`, not yet given to the runner.
    fn new(service: DesktopService) -> Self {
        Self::with_host(service, None, None)
    }

    /// As `new`, by a host that lists two displays and tells `selects` of each display
    /// asked for, for an attempt whose open named `display`.
    fn with_host(
        service: DesktopService,
        selects: Option<std_mpsc::Sender<Select>>,
        display: Option<u8>,
    ) -> Self {
        Self::build(service, selects, display, None, None)
    }

    /// As `new`, for an app that keeps the viewer's settings in `settings`.
    fn with_settings(service: DesktopService, settings: &Root) -> Self {
        Self::build(service, None, None, None, Some(settings.path()))
    }

    /// As `new`, beside the app's owner serving the terminal socket in `directory` as
    /// [`start`] makes it: what the app sends the owner goes to that owner, so `commands`
    /// hears nothing, and the owner's events still reach the app through its own drain.
    #[cfg(feature = "agent-mcp")]
    fn served(service: DesktopService, directory: &Root) -> Self {
        Self::build(service, None, None, Some(directory), None)
    }

    fn build(
        service: DesktopService,
        selects: Option<std_mpsc::Sender<Select>>,
        display: Option<u8>,
        served: Option<&Root>,
        settings: Option<String>,
    ) -> Self {
        let turn = HOSTS.lock().unwrap_or_else(PoisonError::into_inner);
        let roots = (Root::new("host"), Root::new("viewer"));
        let host = Host::start_with(roots.0 .0.clone(), service, selects);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let services: Arc<dyn PlatformServices> = Arc::new(Services {
            root: roots.1.path(),
            settings,
        });
        let request = app_request(services.as_ref());
        let (helper, session) = runtime.block_on(admitted(roots.1 .0.clone(), host.route, request));
        let (windows, asked) = Windows::new();
        let (to_owner, commands) = mpsc::unbounded_channel();
        let app = match served {
            Some(directory) => {
                let owner = rdx_client_owner::acquire_in(&directory.0).unwrap();
                start(owner, services, windows).unwrap()
            }
            None => AppOwner {
                shared: Arc::new(Shared {
                    to_owner,
                    kept: watch::channel(false).0,
                    idle: Arc::default(),
                    services,
                    intents: parent::Intents::start(windows).unwrap(),
                    state: Mutex::default(),
                    ready: Condvar::new(),
                    is_closed: Mutex::new(false),
                    closed: Condvar::new(),
                    is_closing: AtomicBool::new(false),
                }),
                thread: None,
            },
        };
        let (events, drained) = mpsc::channel(32);
        runtime.spawn(parent::drain(app.shared.clone(), drained));
        let attempt = serde_json::from_value(serde_json::json!({
            "owner": "a".repeat(64), "request": "b".repeat(64), "number": 1
        }))
        .unwrap();
        let binding = WindowBinding {
            window: WindowId::new().unwrap(),
            renderer: RendererEpoch(1),
        };
        let (run, stop, input) = session_run(attempt, session, display);
        Self {
            runtime,
            app,
            commands,
            events,
            asked,
            attempt,
            binding,
            stop,
            finished: None,
            _turn: turn,
            run: Some(run),
            _helper: helper,
            _input: input,
            host,
            _roots: roots,
        }
    }

    /// The owner hands the session to the runner, as its job does once the host admitted it.
    fn hand_over(&mut self) {
        let run = self.run.take().unwrap();
        let running = runner::runner(self.app.shared.clone())(run);
        let finishing = async move {
            let outcome = running.await;
            outcome.map_err(|error| format!("{:?} {:?}", error.code, error.outcome))
        };
        self.finished = Some(self.runtime.spawn(finishing));
    }

    /// The owner sends the app an event, in the order it sends them.
    fn owner_says(&self, event: ParentEvent) {
        self.runtime.block_on(self.events.send(event)).unwrap();
    }

    fn open_window(&self) {
        self.owner_says(ParentEvent::OpenWindow {
            attempt: self.attempt,
            window: self.binding,
        });
    }

    fn next_asked(&self) -> Asked {
        self.asked.recv_timeout(WAIT).unwrap()
    }

    fn next_command(&mut self) -> ParentCommand {
        let command = async { tokio::time::timeout(WAIT, self.commands.recv()).await };
        self.runtime.block_on(command).unwrap().unwrap()
    }

    /// What the runner returned to the owner.
    fn finished(&mut self) -> Result<ViewerOutcome, String> {
        let finished = self.finished.take().unwrap();
        let finished = async { tokio::time::timeout(WAIT, finished).await };
        self.runtime.block_on(finished).unwrap().unwrap()
    }
}

/// The owner asks a host for what the app's own window asks for: sound on macOS and Windows,
/// whose apps play it, and none elsewhere (the Linux app plays none yet). A host that offers
/// sound settles it for the session the owner joins for a terminal only then.
#[test]
fn the_owners_join_asks_for_sound_where_the_app_plays_it() {
    let _turn = HOSTS.lock().unwrap_or_else(PoisonError::into_inner);
    let roots = (Root::new("host"), Root::new("viewer"));
    let offers = Features::new(vec![rdx_session::FEATURE_AUDIO.to_owned()]).unwrap();
    let host = Host::start(roots.0 .0.clone(), DesktopService::with_direct(offers));
    let services = Services {
        root: roots.1.path(),
        settings: None,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let request = app_request(&services);
    let (_helper, mut session) =
        runtime.block_on(admitted(roots.1 .0.clone(), host.route, request));
    let settled = session.features().contains(rdx_session::FEATURE_AUDIO);
    assert_eq!(
        settled,
        cfg!(any(target_os = "macos", windows)),
        "{:?}",
        session.features().names()
    );
    let _ = runtime.block_on(session.close());
}

/// The window the owner opened takes the session the host admitted: the owner hears that
/// the window is ready, and the core runs the session in it. When the owner stops the
/// attempt, the core closes the session and the runner returns only after it closed.
#[test]
fn an_admitted_session_runs_in_the_window_that_takes_it_until_the_owner_stops_it() {
    let mut runner = Runner::new(DesktopService::with_direct(Features::default()));
    runner.open_window();
    runner.hand_over();
    let Asked::Open(window) = runner.next_asked() else {
        panic!("the shell was not asked for a window");
    };
    let seen = Arc::new(Seen::default());
    let session = runner
        .app
        .attach(window, StartOptions::default(), seen.clone());
    assert!(session.is_some(), "the window took no session");
    assert!(matches!(
        runner.next_command(),
        ParentCommand::WindowReady { attempt, window } if attempt == runner.attempt && window == runner.binding
    ));
    runner.stop.send_replace(true);
    assert_eq!(runner.finished(), Ok(ViewerOutcome::IntentionalDisconnect));
    let closed = SessionState::Ended {
        reason: EndedReason::Closed,
    };
    assert!(seen.states().contains(&closed), "{:?}", seen.states());
    assert!(!seen.states().contains(&SessionState::Presenting));
    assert!(
        runner.commands.try_recv().is_err(),
        "no first frame was presented"
    );
    let again = runner.app.attach(window, StartOptions::default(), seen);
    assert!(again.is_none(), "a session is taken once");
}

/// The display a terminal's open named reaches the window's session, whose own options
/// name none, as the window starts it: the core asks for that display of the host's first
/// list, whose second place is its display 9. (That a session started for no display asks for none is the core's own test.)
#[test]
fn the_display_the_open_named_is_asked_for_in_the_window_that_takes_the_session() {
    let offers = Features::new(vec![rdx_session::FEATURE_DISPLAYS.to_owned()]).unwrap();
    let (selects, asked) = std_mpsc::channel();
    let service = DesktopService::with_direct(offers);
    let mut runner = Runner::with_host(service, Some(selects), Some(2));
    runner.open_window();
    runner.hand_over();
    let Asked::Open(window) = runner.next_asked() else {
        panic!("the shell was not asked for a window");
    };
    let seen = Arc::new(Seen::default());
    let session = runner.app.attach(window, StartOptions::default(), seen);
    let session = session.expect("the window took no session");
    let chosen = asked.recv_timeout(WAIT).ok().map(|select| select.display);
    assert_eq!(chosen, Some(9), "{:?}", session.displays());
    runner.stop.send_replace(true);
    assert_eq!(runner.finished(), Ok(ViewerOutcome::IntentionalDisconnect));
}

/// The application a terminal's open named reaches the window's session, whose own options
/// name none, as the window starts it. This session was admitted without `app-window`, so the
/// core fails it before anything of the desktop shows, which only a session for an application
/// does (that the core asks for the application on a host that agreed is its own test).
#[test]
fn the_app_the_open_named_reaches_the_window_that_takes_the_session() {
    let mut runner = Runner::new(DesktopService::with_direct(Features::default()));
    runner.run.as_mut().unwrap().app = Some("com.apple.TextEdit".to_owned());
    runner.open_window();
    runner.hand_over();
    let Asked::Open(window) = runner.next_asked() else {
        panic!("the shell was not asked for a window");
    };
    let seen = Arc::new(Seen::default());
    let session = runner
        .app
        .attach(window, StartOptions::default(), seen.clone());
    assert!(session
        .as_ref()
        .is_some_and(|session| session.is_app_stream()));
    let reason = FailReason::AppWindowUnavailable;
    seen.wait_for(SessionState::Failed { reason });
    assert!(!seen.states().contains(&SessionState::Presenting));
    assert!(runner.finished().is_err());
}

/// The host's list of displays reaches the window's own events, not only the session's
/// state: without it a window opened through the owner has no list to show.
#[cfg(not(feature = "bindings"))]
#[test]
fn the_hosts_display_list_reaches_the_events_of_the_window_that_takes_the_session() {
    let offers = Features::new(vec![rdx_session::FEATURE_DISPLAYS.to_owned()]).unwrap();
    let (selects, _asked) = std_mpsc::channel();
    let service = DesktopService::with_direct(offers);
    let mut runner = Runner::with_host(service, Some(selects), None);
    runner.open_window();
    runner.hand_over();
    let Asked::Open(window) = runner.next_asked() else {
        panic!("the shell was not asked for a window");
    };
    let seen = Arc::new(Seen::default());
    let session = runner
        .app
        .attach(window, StartOptions::default(), seen.clone());
    assert!(session.is_some(), "the window took no session");
    assert_eq!(seen.first_listed_ids(), Some(vec![5, 9]));
    runner.stop.send_replace(true);
    assert_eq!(runner.finished(), Ok(ViewerOutcome::IntentionalDisconnect));
}

/// A session the owner stops before any window took it is closed by the runner, whichever
/// of the session and the owner's window came first, and the window is closed when the
/// attempt is: the shell was asked to show it once, and there is nothing left to attach.
#[test]
fn a_session_stopped_before_its_window_took_it_is_closed_and_its_window_with_the_attempt() {
    let mut runner = Runner::new(DesktopService::with_direct(Features::default()));
    runner.hand_over();
    let attempt = runner.attempt;
    let is_waiting = || runner.app.shared.state().waiting.contains_key(&attempt);
    let deadline = std::time::Instant::now() + WAIT;
    while !is_waiting() {
        assert!(
            std::time::Instant::now() < deadline,
            "the session never waited"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    runner.open_window();
    let Asked::Open(window) = runner.next_asked() else {
        panic!("the shell was not asked for a window");
    };
    runner.stop.send_replace(true);
    assert_eq!(runner.finished(), Ok(ViewerOutcome::IntentionalDisconnect));
    let seen = Arc::new(Seen::default());
    let late = runner.app.attach(window, StartOptions::default(), seen);
    assert!(
        late.is_none(),
        "a stopped attempt's session was handed to its window"
    );
    runner.owner_says(ParentEvent::AttemptClosed {
        attempt,
        outcome: ViewerOutcome::IntentionalDisconnect,
        reason: None,
    });
    assert_eq!(runner.next_asked(), Asked::Close(window));
    assert!(
        runner.asked.try_recv().is_err(),
        "the window was asked for twice"
    );
}

/// A session the host ends returns to the owner on its own, as ended by the remote end: the
/// owner did not stop it, and the window's own events said why.
#[test]
fn a_session_the_host_ends_returns_to_the_owner_as_ended_by_the_host() {
    let mut runner = Runner::new(DesktopService::with_direct(Features::default()));
    runner.open_window();
    runner.hand_over();
    let Asked::Open(window) = runner.next_asked() else {
        panic!("the shell was not asked for a window");
    };
    let seen = Arc::new(Seen::default());
    let session = runner
        .app
        .attach(window, StartOptions::default(), seen.clone());
    assert!(session.is_some());
    runner.host.stop_sessions();
    let finished = runner.finished();
    assert_eq!(
        finished,
        Ok(ViewerOutcome::RemoteEnded),
        "{:?}",
        seen.states()
    );
    seen.wait_for(SessionState::Ended {
        reason: EndedReason::HostStopped,
    });
}

/// The window accepts the owner's offer of the session only for the window that shows it,
/// naming the reconnect limit the viewer's settings held when it took the session, and a
/// window that took its session calls off the attempt's recovery when it is closed.
#[test]
fn a_window_accepts_only_the_offer_for_itself_and_its_close_calls_off_the_recovery() {
    let settings = Root::new("settings");
    let saved = rdx_devices::settings::ViewerSettings {
        reconnect_for_secs: 0,
        ..Default::default()
    };
    rdx_devices::settings::save(&settings.0, &saved).unwrap();
    let service = DesktopService::with_direct(Features::default());
    let mut runner = Runner::with_settings(service, &settings);
    runner.open_window();
    runner.hand_over();
    let Asked::Open(window) = runner.next_asked() else {
        panic!("the shell was not asked for a window");
    };
    let seen = Arc::new(Seen::default());
    let session = runner.app.attach(window, StartOptions::default(), seen);
    assert!(session.is_some());
    assert!(matches!(
        runner.next_command(),
        ParentCommand::WindowReady { .. }
    ));
    let (attempt, binding) = (runner.attempt, runner.binding);
    let elsewhere = WindowBinding {
        window: WindowId::new().unwrap(),
        renderer: RendererEpoch(1),
    };
    let (wrong, right) = (TransferId::new().unwrap(), TransferId::new().unwrap());
    for (window, transfer) in [(elsewhere, wrong), (binding, right)] {
        runner.owner_says(ParentEvent::OfferOwnership {
            attempt,
            window,
            transfer,
        });
    }
    assert!(matches!(
        runner.next_command(),
        ParentCommand::AcceptOwnership { attempt: a, window: w, transfer: t, reconnect_for_secs }
            if a == attempt && w == binding && t == right && reconnect_for_secs == Some(0)
    ));
    runner.app.window_closed(window);
    assert!(matches!(
        runner.next_command(),
        ParentCommand::WindowClosed { attempt: a, window: w } if a == attempt && w == binding
    ));
    assert!(matches!(
        runner.next_command(),
        ParentCommand::CancelRecovery { origin } if origin == attempt
    ));
    runner.stop.send_replace(true);
    assert_eq!(runner.finished(), Ok(ViewerOutcome::IntentionalDisconnect));
}

/// The app's owner, serving the terminal socket in a private runtime directory.
fn served(directory: &Root) -> (AppOwner, std_mpsc::Receiver<Asked>, Root) {
    let owner = rdx_client_owner::acquire_in(&directory.0).unwrap();
    let store = Root::new("viewer");
    let services = Arc::new(Services {
        root: store.path(),
        settings: None,
    });
    let (windows, asked) = Windows::new();
    let app = start(owner, services, windows).unwrap();
    (app, asked, store)
}

/// A terminal on the owner's socket, as `rdx join` connects: its first frame is the
/// owner's hello.
fn terminal(directory: &Root) -> (UnixStream, TerminalEvent) {
    let mut stream = UnixStream::connect(directory.0.join("client-owner.sock")).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    let hello = read_terminal_event(&mut stream).unwrap();
    (stream, hello)
}

/// A terminal reaches the app's owner as it reaches any owner: hello names the owner the
/// app answers a CLI's bootstrap with. The lock is the owner's while it serves, and once
/// the terminal left and the app keeps no window, it is let go of for the next owner.
#[test]
fn a_terminal_reaches_the_apps_owner_which_lets_go_of_the_lock_once_idle() {
    let directory = Root::short("owner");
    let (app, _asked, _store) = served(&directory);
    let (stream, hello) = terminal(&directory);
    let TerminalEvent::Hello { owner } = hello else {
        panic!("the first frame was no hello");
    };
    let instance = app.bootstrap(WAIT);
    assert_eq!(instance, Some(owner), "the owner never said it was ready");
    assert!(rdx_client_owner::acquire_in(&directory.0).is_err());
    drop(stream);
    assert!(app.wait_closed(WAIT), "the idle owner kept the lock");
    assert!(app.is_closed());
    let next = rdx_client_owner::acquire_in(&directory.0);
    assert!(next.is_ok(), "the lock was not let go of");
}

/// While the app keeps windows, its owner does not idle out: it holds the lock past the
/// five idle seconds after its last terminal left, and closes when the app shuts it down.
/// From the shutdown on it is never named in a bootstrap answer, though it has not closed.
#[test]
fn an_app_that_keeps_windows_keeps_its_owner_until_it_shuts_it_down() {
    let directory = Root::short("kept");
    let (app, _asked, _store) = served(&directory);
    app.keep(true);
    let (stream, _hello) = terminal(&directory);
    drop(stream);
    let idle_and_more = Duration::from_secs(7);
    assert!(!app.wait_closed(idle_and_more), "a kept owner idled out");
    assert!(rdx_client_owner::acquire_in(&directory.0).is_err());
    app.shutdown();
    assert_eq!(app.bootstrap(WAIT), None, "a closing owner was named");
    assert!(app.wait_closed(WAIT), "the owner did not shut down");
    let next = rdx_client_owner::acquire_in(&directory.0);
    assert!(next.is_ok(), "the lock was not let go of");
}

/// Dropping an `AppOwner` without calling `shutdown` tears down its background thread and
/// releases the channel's owner lock rather than leaking it forever while kept.
#[test]
fn dropping_an_owner_without_shutdown_releases_the_lock() {
    let directory = Root::short("drop-owner");
    let (app, _asked, _store) = served(&directory);
    app.keep(true);
    assert!(app.bootstrap(WAIT).is_some());
    assert!(rdx_client_owner::acquire_in(&directory.0).is_err());
    drop(app);
    assert!(
        rdx_client_owner::acquire_in(&directory.0).is_ok(),
        "dropping AppOwner leaked the owner lock"
    );
}

/// The headed agent, at the app's two edges: the owner's events and the app's answers to
/// them, and a terminal on the real socket. No session here presents, so an agent's input
/// is refused as not presenting wherever it passed every other check.
#[cfg(feature = "agent-mcp")]
mod agent {
    use super::*;
    use crate::app::{AgentFrame, AgentWindow as Shell};
    use rdx_control::client_owner::wire::{
        write_terminal_command, AgentCall, AgentId, AgentInput, AgentMatrix, AgentRefusal,
        AgentReply, AgentRequest, AgentSessionState, AgentWindow, TerminalCommand,
    };
    use rdx_viewer_core::facade::AgentPill;
    use std::sync::atomic::{AtomicU64, AtomicUsize};

    const KEY_A: AgentInput = AgentInput::Key {
        usage: 4,
        down: true,
    };

    fn refused(reason: AgentRefusal) -> AgentReply {
        AgentReply::Refused { reason }
    }

    impl Runner {
        /// A window the owner opened shows the session, which its shell took: its number.
        fn shown(&mut self) -> u64 {
            self.open_window();
            self.hand_over();
            let Asked::Open(window) = self.next_asked() else {
                panic!("the shell was not asked for a window");
            };
            let seen = Arc::new(Seen::default());
            let session = self.app.attach(window, StartOptions::default(), seen);
            assert!(session.is_some(), "the window took no session");
            window
        }

        /// What the app answers `agent`'s `request`, as the owner relays it.
        fn agent_asks(&mut self, agent: AgentId, request: AgentRequest) -> AgentReply {
            let call = self.agent_sends(agent, request);
            self.answer(call)
        }

        /// The owner relays `agent`'s `request`: the call the app answers.
        fn agent_sends(&self, agent: AgentId, request: AgentRequest) -> AgentCall {
            static CALLS: AtomicU64 = AtomicU64::new(0);
            let call = AgentCall(CALLS.fetch_add(1, Ordering::Relaxed) + 1);
            self.owner_says(ParentEvent::AgentCall {
                call,
                agent,
                request,
            });
            call
        }

        /// The app's answer to `call`: a screenshot's as its header, with planes of its size.
        fn answer(&mut self, call: AgentCall) -> AgentReply {
            loop {
                match self.next_command() {
                    ParentCommand::AgentReply {
                        call: answered,
                        reply,
                    } if answered == call => return reply,
                    ParentCommand::AgentScreenshot {
                        call: answered,
                        screenshot,
                        planes,
                    } if answered == call => {
                        assert_eq!(planes.as_bytes().len(), screenshot.planes_len());
                        return AgentReply::Screenshot { screenshot };
                    }
                    ParentCommand::WindowReady { .. } => {}
                    other => panic!("{other:?}"),
                }
            }
        }

        fn stop_session(&mut self) {
            self.stop.send_replace(true);
            assert_eq!(self.finished(), Ok(ViewerOutcome::IntentionalDisconnect));
        }

        /// The owner recovers the session of `window`, whose run ended: a host admits the
        /// next attempt of the same origin, the owner opens it in the same window, and the
        /// window takes its session.
        fn recovers(&mut self, window: u64) -> Recovery {
            let roots = (Root::new("host"), Root::new("viewer"));
            let service = DesktopService::with_direct(Features::default());
            let host = Host::start(roots.0 .0.clone(), service);
            let request = app_request(self.app.shared.services.as_ref());
            let admitting = admitted(roots.1 .0.clone(), host.route, request);
            let (helper, session) = self.runtime.block_on(admitting);
            let mut next = serde_json::to_value(self.attempt).unwrap();
            next["number"] = (self.attempt.number.get() + 1).into();
            self.attempt = serde_json::from_value(next).unwrap();
            let (run, stop, input) = session_run(self.attempt, session, None);
            (self.run, self.stop, self._input) = (Some(run), stop, input);
            self.open_window();
            self.hand_over();
            let Asked::Open(shown) = self.next_asked() else {
                panic!("the shell was not asked for the window");
            };
            assert_eq!(shown, window, "the recovery opened another window");
            let seen = Arc::new(Seen::default());
            let session = self.app.attach(window, StartOptions::default(), seen);
            assert!(session.is_some(), "the window took no recovered session");
            Recovery {
                _helper: helper,
                _host: host,
                _roots: roots,
            }
        }
    }

    /// What a recovered session rests on while it runs, dropped in order: the viewer's role,
    /// the host end that admitted it, and their directories.
    struct Recovery {
        _helper: ExperimentalLanHelper,
        _host: Host,
        _roots: (Root, Root),
    }

    fn agents() -> (AgentId, AgentId) {
        (AgentId::new().unwrap(), AgentId::new().unwrap())
    }

    /// A window's shell, as the agent sees it: each grab gives `frame`, after a word on
    /// `hold` where one is set, and says which thread asked and for how long.
    #[derive(Default)]
    struct Window {
        frame: Mutex<Option<AgentFrame>>,
        hold: Mutex<Option<std_mpsc::Receiver<()>>>,
        grabs: Mutex<Vec<(Option<String>, u32)>>,
        changes: AtomicUsize,
    }

    impl Window {
        fn shows(&self, frame: Option<AgentFrame>) {
            *self.frame.lock().unwrap() = frame;
        }

        fn grabs(&self) -> Vec<(Option<String>, u32)> {
            self.grabs.lock().unwrap().clone()
        }

        fn changes(&self) -> usize {
            self.changes.load(Ordering::SeqCst)
        }
    }

    impl Shell for Window {
        fn grab(&self, timeout_ms: u32) -> Option<AgentFrame> {
            let thread = std::thread::current().name().map(str::to_owned);
            self.grabs.lock().unwrap().push((thread, timeout_ms));
            if let Some(hold) = self.hold.lock().unwrap().as_ref() {
                let _ = hold.recv_timeout(WAIT);
            }
            self.frame.lock().unwrap().clone()
        }

        fn agent_changed(&self) {
            self.changes.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// A picture of `width` by `height` whose every byte says where it is.
    fn picture(width: u32, height: u32) -> AgentFrame {
        let (w, h) = (width as usize, height as usize);
        let y = (0..w * h).map(|index| (index % 251) as u8).collect();
        let uv = (0..h.div_ceil(2) * w.div_ceil(2) * 2).map(|index| (index % 241) as u8);
        AgentFrame {
            frame_id: 42,
            width,
            height,
            matrix: 1,
            full_range: false,
            y,
            uv: uv.collect(),
        }
    }

    /// An agent attaches to a window the owner opened, and the window is then its alone: the
    /// list says so, a second attach of its own and any other agent's are refused, and what
    /// another agent sends is not attached anywhere. Its input passes to the session, which
    /// presents nothing here. Once it detaches the window is free for another.
    #[test]
    fn an_agent_drives_one_window_alone_until_it_detaches() {
        let mut runner = Runner::new(DesktopService::with_direct(Features::default()));
        let window = runner.shown();
        let (first, second) = agents();
        let listed = |has_agent| AgentReply::Windows {
            windows: vec![AgentWindow {
                window,
                target: None,
                state: AgentSessionState::Connecting,
                has_agent,
            }],
        };
        assert_eq!(
            runner.agent_asks(first, AgentRequest::Windows {}),
            listed(false)
        );
        let attach = AgentRequest::Attach { window };
        let attached = AgentReply::Attached { window };
        assert_eq!(runner.agent_asks(first, attach.clone()), attached);
        assert_eq!(
            runner.agent_asks(first, AgentRequest::Windows {}),
            listed(true)
        );
        let again = runner.agent_asks(first, attach.clone());
        assert_eq!(again, refused(AgentRefusal::AlreadyAttached));
        let taken = runner.agent_asks(second, attach.clone());
        assert_eq!(taken, refused(AgentRefusal::WindowTaken));
        let input = AgentRequest::Input { input: KEY_A };
        let elsewhere = runner.agent_asks(second, input.clone());
        assert_eq!(elsewhere, refused(AgentRefusal::NotAttached));
        let passed = runner.agent_asks(first, input);
        assert_eq!(passed, refused(AgentRefusal::NotPresenting));
        let unknown = AgentRequest::Attach { window: window + 1 };
        let unknown = runner.agent_asks(second, unknown);
        assert_eq!(unknown, refused(AgentRefusal::NoSuchWindow));
        assert_eq!(
            runner.agent_asks(first, AgentRequest::Detach {}),
            AgentReply::Done {}
        );
        assert_eq!(runner.agent_asks(second, attach), attached);
        runner.stop_session();
    }

    /// A window that shows one application of the host takes no agent: the list leaves it
    /// out and an attach is refused as no such window, while its session is still held, and
    /// its pill shows no agent.
    #[test]
    fn a_window_that_shows_one_application_takes_no_agent() {
        let mut runner = Runner::new(DesktopService::with_direct(Features::default()));
        runner.run.as_mut().unwrap().app = Some("com.apple.TextEdit".to_owned());
        runner.open_window();
        runner.hand_over();
        let Asked::Open(window) = runner.next_asked() else {
            panic!("the shell was not asked for a window");
        };
        // Held to the end, so that the window's session lasts while the agent asks.
        let session = runner
            .app
            .attach(window, StartOptions::default(), Arc::new(Seen::default()));
        assert!(session
            .as_ref()
            .is_some_and(|session| session.is_app_stream()));
        let (agent, _) = agents();
        let listed = runner.agent_asks(agent, AgentRequest::Windows {});
        assert_eq!(listed, AgentReply::Windows { windows: vec![] });
        let attach = runner.agent_asks(agent, AgentRequest::Attach { window });
        assert_eq!(attach, refused(AgentRefusal::NoSuchWindow));
        assert_eq!(runner.app.agent(window), None);
        assert!(runner.finished().is_err());
    }

    /// Once the window's owner typed, clicked or scrolled in it, the agent that drives it is
    /// refused input and a display until the owner resumes it, and says it is paused. A mark
    /// on a window no agent drives pauses nobody who attaches later.
    #[test]
    fn the_owners_own_input_pauses_the_agent_until_they_resume_it() {
        let mut runner = Runner::new(DesktopService::with_direct(Features::default()));
        let window = runner.shown();
        let (agent, _) = agents();
        runner.app.mark_local_input(window);
        let attach = AgentRequest::Attach { window };
        assert_eq!(
            runner.agent_asks(agent, attach),
            AgentReply::Attached { window }
        );
        let input = AgentRequest::Input { input: KEY_A };
        let passed = runner.agent_asks(agent, input.clone());
        assert_eq!(passed, refused(AgentRefusal::NotPresenting));
        runner.app.mark_local_input(window);
        let paused = refused(AgentRefusal::PausedByOwner);
        assert_eq!(runner.agent_asks(agent, input.clone()), paused);
        let display = AgentRequest::SelectDisplay { id: 1 };
        assert_eq!(runner.agent_asks(agent, display), paused);
        let info = runner.agent_asks(agent, AgentRequest::Info {});
        let AgentReply::Info { info } = info else {
            panic!("{info:?}");
        };
        assert!(info.paused_by_owner);
        assert_eq!(info.window, window);
        runner.app.resume(window);
        let resumed = runner.agent_asks(agent, input);
        assert_eq!(resumed, refused(AgentRefusal::NotPresenting));
        runner.stop_session();
    }

    /// The owner's pause is the window's: the agent that leaves and comes back, and another
    /// agent after its connection closed, find it paused and are refused input, and the pill
    /// shows it paused while no agent drives it. Only the owner's Resume ends it.
    #[test]
    fn a_paused_window_stays_paused_for_any_agent_until_its_owner_resumes_it() {
        let mut runner = Runner::new(DesktopService::with_direct(Features::default()));
        let window = runner.shown();
        let (first, second) = agents();
        let attach = AgentRequest::Attach { window };
        let attached = AgentReply::Attached { window };
        assert_eq!(runner.agent_asks(first, attach.clone()), attached);
        runner.app.mark_local_input(window);
        let detached = runner.agent_asks(first, AgentRequest::Detach {});
        assert_eq!(detached, AgentReply::Done {});
        assert_eq!(runner.app.agent(window), Some(AgentPill::Paused));
        let input = AgentRequest::Input { input: KEY_A };
        let paused = refused(AgentRefusal::PausedByOwner);
        assert_eq!(runner.agent_asks(first, attach.clone()), attached);
        assert_eq!(runner.agent_asks(first, input.clone()), paused);
        runner.owner_says(ParentEvent::AgentGone { agent: first });
        assert_eq!(runner.agent_asks(second, attach), attached);
        assert_eq!(runner.agent_asks(second, input.clone()), paused);
        assert_eq!(runner.app.agent(window), Some(AgentPill::Paused));
        runner.app.resume(window);
        assert_eq!(runner.app.agent(window), Some(AgentPill::Controlling));
        let resumed = runner.agent_asks(second, input);
        assert_eq!(resumed, refused(AgentRefusal::NotPresenting));
        runner.stop_session();
    }

    /// What `stream`, a terminal on the owner's socket, is answered for `request`.
    fn ask(stream: &mut UnixStream, request: AgentRequest) -> AgentReply {
        let command = TerminalCommand::Agent { request };
        write_terminal_command(stream, &command).unwrap();
        match read_terminal_event(stream).unwrap() {
            TerminalEvent::Agent { reply } => reply,
            _ => panic!("the owner's answer was not an agent's"),
        }
    }

    /// The agent of a terminal connection holds its window only while the connection
    /// lasts: over the owner's real socket a second terminal is refused the window, and once
    /// the first one's connection closed, the second one gets it.
    #[test]
    fn an_agents_window_is_free_once_its_terminal_connection_closes() {
        let directory = Root::short("agent");
        let service = DesktopService::with_direct(Features::default());
        let mut runner = Runner::served(service, &directory);
        // Kept, so that the owner waits for the first terminal however long the host took.
        runner.app.keep(true);
        let window = runner.shown();
        let attach = AgentRequest::Attach { window };
        let attached = AgentReply::Attached { window };
        let (mut first, _) = terminal(&directory);
        assert_eq!(ask(&mut first, attach.clone()), attached);
        let (mut second, _) = terminal(&directory);
        let taken = ask(&mut second, attach.clone());
        assert_eq!(taken, refused(AgentRefusal::WindowTaken));
        drop(first);
        let deadline = std::time::Instant::now() + WAIT;
        while ask(&mut second, attach.clone()) != attached {
            assert!(
                std::time::Instant::now() < deadline,
                "the closed terminal's agent kept the window"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(second);
        runner.stop.send_replace(true);
        assert_eq!(runner.finished(), Ok(ViewerOutcome::IntentionalDisconnect));
        runner.app.shutdown();
        assert!(runner.app.wait_closed(WAIT), "the owner did not shut down");
    }

    /// A screenshot reaches the agent's terminal over the owner's real socket as the header
    /// of the picture the window's shell grabbed, then the chunks of its planes in order, and
    /// the terminal goes on as before. The shell was asked once, for at least two seconds,
    /// and never on the owner's thread.
    #[test]
    fn a_screenshot_reaches_the_agents_terminal_as_its_header_then_the_chunks_of_its_planes() {
        let directory = Root::short("shot");
        let service = DesktopService::with_direct(Features::default());
        let mut runner = Runner::served(service, &directory);
        runner.app.keep(true);
        let window = runner.shown();
        let shell = Arc::new(Window::default());
        let frame = picture(160, 121);
        shell.shows(Some(frame.clone()));
        runner.app.agent_window(window, shell.clone());
        let (mut stream, _) = terminal(&directory);
        let attached = ask(&mut stream, AgentRequest::Attach { window });
        assert_eq!(attached, AgentReply::Attached { window });
        let header = match ask(&mut stream, AgentRequest::Screenshot {}) {
            AgentReply::Screenshot { screenshot } => screenshot,
            other => panic!("{other:?}"),
        };
        let said = (header.frame_id, header.width, header.height);
        assert_eq!(said, (42, 160, 121));
        assert_eq!(
            (header.matrix, header.full_range),
            (AgentMatrix::Bt709, false)
        );
        assert_eq!(header.chunks, 2);
        let mut planes = Vec::new();
        for expected in 0..header.chunks {
            match read_terminal_event(&mut stream).unwrap() {
                TerminalEvent::AgentChunk { index, bytes } => {
                    assert_eq!(index, expected);
                    planes.extend_from_slice(&bytes);
                }
                _ => panic!("chunk {expected} did not follow the header"),
            }
        }
        assert_eq!(planes, [frame.y, frame.uv].concat());
        let info = ask(&mut stream, AgentRequest::Info {});
        assert!(matches!(info, AgentReply::Info { .. }), "{info:?}");
        let grabs = shell.grabs();
        assert_eq!(grabs.len(), 1);
        let (thread, timeout_ms) = &grabs[0];
        assert_ne!(thread.as_deref(), Some("rdx-app-owner"));
        assert!(*timeout_ms >= 2000, "{timeout_ms}");
        drop(stream);
        runner.stop.send_replace(true);
        assert_eq!(runner.finished(), Ok(ViewerOutcome::IntentionalDisconnect));
        runner.app.shutdown();
        assert!(runner.app.wait_closed(WAIT), "the owner did not shut down");
    }

    /// A screenshot needs a window the agent drives whose shell grabs: one that has not said
    /// how, one that presented nothing in time, and a picture whose planes or matrix are not
    /// what a header can say are each no picture. A window grabs once at a time: while an
    /// agent that left still waits for its grab, the next agent of the window is told busy.
    #[test]
    fn a_screenshot_is_refused_without_a_picture_and_while_the_windows_last_grab_runs() {
        let mut runner = Runner::new(DesktopService::with_direct(Features::default()));
        let window = runner.shown();
        let (first, second) = agents();
        let shot = AgentRequest::Screenshot {};
        let not_attached = runner.agent_asks(first, shot.clone());
        assert_eq!(not_attached, refused(AgentRefusal::NotAttached));
        let attach = AgentRequest::Attach { window };
        let attached = AgentReply::Attached { window };
        assert_eq!(runner.agent_asks(first, attach.clone()), attached);
        let no_picture = refused(AgentRefusal::NoPicture);
        assert_eq!(runner.agent_asks(first, shot.clone()), no_picture);
        let shell = Arc::new(Window::default());
        runner.app.agent_window(window, shell.clone());
        assert_eq!(runner.agent_asks(first, shot.clone()), no_picture);
        let mut short = picture(4, 4);
        short.uv.pop();
        let mut unknown = picture(4, 4);
        unknown.matrix = 9;
        let mut empty = picture(4, 4);
        (empty.width, empty.y) = (0, Vec::new());
        for frame in [short, unknown, empty] {
            shell.shows(Some(frame));
            assert_eq!(runner.agent_asks(first, shot.clone()), no_picture);
        }
        let (release, hold) = std_mpsc::channel();
        *shell.hold.lock().unwrap() = Some(hold);
        shell.shows(Some(picture(4, 4)));
        let grabs = shell.grabs().len();
        let waiting = runner.agent_sends(first, shot.clone());
        let deadline = std::time::Instant::now() + WAIT;
        while shell.grabs().len() == grabs {
            assert!(
                std::time::Instant::now() < deadline,
                "the shell was never asked"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        runner.owner_says(ParentEvent::AgentGone { agent: first });
        assert_eq!(runner.agent_asks(second, attach), attached);
        let busy = runner.agent_asks(second, shot.clone());
        assert_eq!(busy, refused(AgentRefusal::ScreenshotBusy));
        release.send(()).unwrap();
        let late = runner.answer(waiting);
        assert!(matches!(late, AgentReply::Screenshot { .. }), "{late:?}");
        *shell.hold.lock().unwrap() = None;
        let next = runner.agent_asks(second, shot);
        assert!(matches!(next, AgentReply::Screenshot { .. }), "{next:?}");
        runner.stop_session();
    }

    /// The window's shell hears of every change of its agent, for the pill: an agent that
    /// attaches controls it, the owner's own input pauses it once and Resume hands it back,
    /// and its detach and its connection's end let it go. A paused agent may still look. A
    /// window no agent drives has nothing to show and hears nothing of a mark. Stop lets the
    /// agent go, paused or not, and no agent attaches to the window again in its session:
    /// the pill shows nothing and Resume has nothing to hand back.
    #[test]
    fn the_window_hears_of_each_change_of_its_agent_and_stop_keeps_every_agent_out() {
        let mut runner = Runner::new(DesktopService::with_direct(Features::default()));
        let window = runner.shown();
        let shell = Arc::new(Window::default());
        shell.shows(Some(picture(2, 2)));
        runner.app.agent_window(window, shell.clone());
        let (agent, _) = agents();
        assert_eq!(runner.app.agent(window), None);
        runner.app.mark_local_input(window);
        assert_eq!(shell.changes(), 0);
        let attach = AgentRequest::Attach { window };
        let attached = AgentReply::Attached { window };
        assert_eq!(runner.agent_asks(agent, attach.clone()), attached);
        assert_eq!(runner.app.agent(window), Some(AgentPill::Controlling));
        assert_eq!(shell.changes(), 1);
        runner.app.mark_local_input(window);
        runner.app.mark_local_input(window);
        assert_eq!(runner.app.agent(window), Some(AgentPill::Paused));
        assert_eq!(shell.changes(), 2);
        let look = runner.agent_asks(agent, AgentRequest::Screenshot {});
        assert!(matches!(look, AgentReply::Screenshot { .. }), "{look:?}");
        runner.app.resume(window);
        assert_eq!(runner.app.agent(window), Some(AgentPill::Controlling));
        assert_eq!(shell.changes(), 3);
        let detached = runner.agent_asks(agent, AgentRequest::Detach {});
        assert_eq!(detached, AgentReply::Done {});
        assert_eq!((runner.app.agent(window), shell.changes()), (None, 4));
        assert_eq!(runner.agent_asks(agent, attach.clone()), attached);
        assert_eq!(shell.changes(), 5);
        runner.owner_says(ParentEvent::AgentGone { agent });
        runner.agent_asks(agent, AgentRequest::Windows {});
        assert_eq!((runner.app.agent(window), shell.changes()), (None, 6));
        let (agent, other) = agents();
        assert_eq!(runner.agent_asks(agent, attach.clone()), attached);
        runner.app.mark_local_input(window);
        assert_eq!(
            (runner.app.agent(window), shell.changes()),
            (Some(AgentPill::Paused), 8)
        );
        runner.app.stop_agent(window);
        assert_eq!((runner.app.agent(window), shell.changes()), (None, 9));
        let input = AgentRequest::Input { input: KEY_A };
        let stopped = runner.agent_asks(agent, input);
        assert_eq!(stopped, refused(AgentRefusal::NotAttached));
        let kept_out = refused(AgentRefusal::StoppedByOwner);
        for anyone in [agent, other] {
            assert_eq!(runner.agent_asks(anyone, attach.clone()), kept_out);
        }
        runner.app.resume(window);
        assert_eq!((runner.app.agent(window), shell.changes()), (None, 9));
        assert_eq!(runner.agent_asks(other, attach), kept_out);
        runner.stop_session();
    }

    /// The owner's Stop holds for the window's session, which an automatic recovery goes on
    /// with: the next attempt of the same origin takes no agent either.
    #[test]
    fn stop_keeps_every_agent_out_of_the_attempt_that_recovers_the_session() {
        let mut runner = Runner::new(DesktopService::with_direct(Features::default()));
        let window = runner.shown();
        let (agent, _) = agents();
        let attach = AgentRequest::Attach { window };
        let attached = AgentReply::Attached { window };
        assert_eq!(runner.agent_asks(agent, attach.clone()), attached);
        runner.app.stop_agent(window);
        runner.stop_session();
        let _recovery = runner.recovers(window);
        let kept_out = refused(AgentRefusal::StoppedByOwner);
        assert_eq!(runner.agent_asks(agent, attach), kept_out);
        runner.stop_session();
    }

    /// Forgetting a window (via `window_closed` or `AttemptClosed`) drops its registered
    /// foreign `AgentWindow` shell only after releasing the `State` mutex so a re-entrant
    /// `Drop`/`deinit` cannot deadlock.
    #[test]
    fn forgetting_a_window_drops_its_shell_outside_the_state_lock() {
        struct LockCheckingShell {
            shared: Arc<Shared>,
            dropped: Arc<AtomicBool>,
        }

        impl Shell for LockCheckingShell {
            fn grab(&self, _timeout_ms: u32) -> Option<AgentFrame> {
                None
            }

            fn agent_changed(&self) {}
        }

        impl Drop for LockCheckingShell {
            fn drop(&mut self) {
                assert!(
                    self.shared.state.try_lock().is_ok(),
                    "state lock must not be held while dropping a foreign shell"
                );
                self.dropped.store(true, Ordering::SeqCst);
            }
        }

        let mut runner = Runner::new(DesktopService::with_direct(Features::default()));
        let window = runner.shown();
        let dropped = Arc::new(AtomicBool::new(false));
        runner.app.agent_window(
            window,
            Arc::new(LockCheckingShell {
                shared: runner.app.shared.clone(),
                dropped: dropped.clone(),
            }),
        );
        runner.app.window_closed(window);
        assert!(dropped.load(Ordering::SeqCst));
        runner.stop_session();

        let mut runner = Runner::new(DesktopService::with_direct(Features::default()));
        let window = runner.shown();
        let dropped = Arc::new(AtomicBool::new(false));
        runner.app.agent_window(
            window,
            Arc::new(LockCheckingShell {
                shared: runner.app.shared.clone(),
                dropped: dropped.clone(),
            }),
        );
        let attempt = runner.attempt;
        runner.owner_says(ParentEvent::AttemptClosed {
            attempt,
            outcome: ViewerOutcome::IntentionalDisconnect,
            reason: None,
        });
        let deadline = std::time::Instant::now() + WAIT;
        while !dropped.load(Ordering::SeqCst) {
            assert!(
                std::time::Instant::now() < deadline,
                "shell was never dropped after AttemptClosed"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        runner.stop_session();
    }

    /// Clicking Stop on a window that is still `Paused` after its agent detached or left
    /// clears `Paused` and notifies the shell outside the lock so the pill does not stay stuck.
    #[test]
    fn stopping_a_paused_window_with_no_agent_clears_the_pill_and_notifies_the_shell() {
        let mut runner = Runner::new(DesktopService::with_direct(Features::default()));
        let window = runner.shown();
        let shell = Arc::new(Window::default());
        runner.app.agent_window(window, shell.clone());
        let (agent, _) = agents();
        assert_eq!(
            runner.agent_asks(agent, AgentRequest::Attach { window }),
            AgentReply::Attached { window }
        );
        runner.app.mark_local_input(window);
        assert_eq!(
            runner.agent_asks(agent, AgentRequest::Detach {}),
            AgentReply::Done {}
        );
        assert_eq!(runner.app.agent(window), Some(AgentPill::Paused));
        let before = shell.changes();
        runner.app.stop_agent(window);
        assert_eq!(runner.app.agent(window), None);
        assert_eq!(shell.changes(), before + 1);
        runner.stop_session();
    }

    /// A panic inside `shell.grab` releases the window's grab slot and refuses that call with
    /// `NoPicture` instead of wedging subsequent screenshots with `ScreenshotBusy`.
    #[test]
    fn a_panic_in_shell_grab_does_not_wedge_future_screenshots() {
        struct PanicOnceShell {
            panicked: AtomicBool,
            frame: AgentFrame,
        }

        impl Shell for PanicOnceShell {
            fn grab(&self, _timeout_ms: u32) -> Option<AgentFrame> {
                if !self.panicked.swap(true, Ordering::SeqCst) {
                    panic!("simulated shell grab panic");
                }
                Some(self.frame.clone())
            }

            fn agent_changed(&self) {}
        }

        let mut runner = Runner::new(DesktopService::with_direct(Features::default()));
        let window = runner.shown();
        runner.app.agent_window(
            window,
            Arc::new(PanicOnceShell {
                panicked: AtomicBool::new(false),
                frame: picture(4, 4),
            }),
        );
        let (agent, _) = agents();
        assert_eq!(
            runner.agent_asks(agent, AgentRequest::Attach { window }),
            AgentReply::Attached { window }
        );
        assert_eq!(
            runner.agent_asks(agent, AgentRequest::Screenshot {}),
            refused(AgentRefusal::NoPicture)
        );
        let next = runner.agent_asks(agent, AgentRequest::Screenshot {});
        assert!(matches!(next, AgentReply::Screenshot { .. }), "{next:?}");
        runner.stop_session();
    }
}
