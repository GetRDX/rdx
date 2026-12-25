//! The viewer owner's terminal socket, leases, pairing and transfer ledger.
//! The bridge and the app supply their session runner and window controller.
//! Owner wire 2 and bootstrap 5 are unchanged. Normal dependencies never enable host admission.

pub mod native_clipboard;
mod owner;

#[cfg(any(target_os = "macos", target_os = "linux"))]
use owner::io::BoundListener as OwnerListener;
#[cfg(target_os = "windows")]
use owner::io::Listener as OwnerListener;
use rdx_control::client_owner::wire::{Channel, ErrorCode, ParentCommand, ParentEvent};
use rdx_control::ViewerOutcome;
use rdx_session::{
    clipboard::Direction, lan::ExperimentalLanHelper, DesktopRequest, Session, Signal,
};
use std::{
    future::Future,
    io,
    pin::Pin,
    sync::{atomic::AtomicBool, Arc},
    time::Duration,
};
use tokio::sync::{mpsc, watch, OnceCell, Semaphore};

pub type EventSink = Arc<dyn Fn(serde_json::Value) -> Result<(), ()> + Send + Sync>;
pub type SignalingFuture = Pin<Box<dyn Future<Output = Result<(), ()>> + Send>>;
pub type SignalingSink = Arc<dyn Fn(serde_json::Value) -> SignalingFuture + Send + Sync>;

pub struct SessionOutput {
    pub immediate: EventSink,
    pub signaling: SignalingSink,
}

pub enum Input {
    Signal(Signal),
    MediaState(bool),
    ClipboardStart(Direction),
    ClipboardCancel,
    ClipboardSetup,
}

/// The admitted session and its bounded window input and output.
pub struct SessionRun {
    /// The attempt the session was admitted for, as `ParentEvent::OpenWindow` named it.
    pub attempt: rdx_control::client_owner::AttemptKey,
    pub session: Session,
    pub input: mpsc::Receiver<Result<Input, ()>>,
    pub output: SessionOutput,
    pub clipboard: Arc<Semaphore>,
    pub native: Option<native_clipboard::Endpoint>,
    pub public: bool,
    pub stop: Option<watch::Receiver<bool>>,
    /// The display the window starts on, as the terminal's open named it (`rdx join
    /// --display`): its place in the host's first list, 1 being the main display. None for
    /// the main display, and for every attempt that no such open made.
    pub display: Option<u8>,
    /// The application whose window alone the session shows, as the terminal's open named it
    /// (`rdx stream`): a bundle identifier. The attempt asked the host for `app-window`. None
    /// for the desktop, and for every attempt that no such open made.
    pub app: Option<String>,
}

pub struct SessionError {
    pub code: ErrorCode,
    pub outcome: ViewerOutcome,
}

pub type SessionFuture = Pin<Box<dyn Future<Output = Result<ViewerOutcome, SessionError>> + Send>>;
/// Returns only after the session and its workers have closed. An unconfirmed close must
/// return `ViewerOutcome::CleanupUncertain`, so the owner keeps that host fenced.
pub type SessionRunner = Arc<dyn Fn(SessionRun) -> SessionFuture + Send + Sync>;
pub type SharedHelper = Arc<OnceCell<Arc<ExperimentalLanHelper>>>;

/// Where the app's owner takes its uses of the pairing store's outbound role: the
/// process's one holder, which the app's sessions and home window share. A use lets nobody
/// in anywhere; it is the store's helper, for one join, list or probe.
pub trait StoreSource: Send + Sync {
    /// A use of the role, opening the store where nobody in this process holds it. One that
    /// another process holds fails within `within`.
    fn take(
        &self,
        within: Duration,
    ) -> Pin<Box<dyn Future<Output = Result<LentStore, ()>> + Send + '_>>;
    /// Whether the role is held now.
    fn is_held(&self) -> bool;
}

/// One use of the store's role: the helper, and what keeps the use until this is dropped.
pub struct LentStore {
    pub helper: Arc<ExperimentalLanHelper>,
    pub keep: Box<dyn Send + Sync>,
}

/// What the app's owner serves with beyond the bridge's: its admission request, its store
/// and its two words about itself.
pub struct App {
    /// What the app asks a host for: the core's request (`rdx_viewer_core::desktop_request`).
    pub request: DesktopRequest,
    pub store: Arc<dyn StoreSource>,
    /// True while the app keeps windows open: the owner then never idles out, and goes on
    /// holding the channel's lock.
    pub kept: watch::Receiver<bool>,
    /// Set by the owner while it has nothing to do (no terminal, no attempt, no list or
    /// probe): what would let it idle out, windows apart.
    pub idle: Arc<AtomicBool>,
}
type ControlFuture<'a, T> = Pin<Box<dyn Future<Output = io::Result<T>> + Send + 'a>>;

trait ReadCommands: Send {
    fn recv(&mut self) -> ControlFuture<'_, ParentCommand>;
}

trait WriteEvents: Send {
    fn send<'a>(&'a mut self, event: &'a ParentEvent) -> ControlFuture<'a, ()>;
}

pub struct ControllerReader(Box<dyn ReadCommands>);
pub struct ControllerWriter(Box<dyn WriteEvents>);

impl ControllerReader {
    pub async fn recv(&mut self) -> io::Result<ParentCommand> {
        self.0.recv().await
    }
}

impl ControllerWriter {
    pub async fn send(&mut self, event: &ParentEvent) -> io::Result<()> {
        self.0.send(event).await
    }
}

impl ReadCommands for owner::io::ControllerReader {
    fn recv(&mut self) -> ControlFuture<'_, ParentCommand> {
        Box::pin(self.recv())
    }
}

impl WriteEvents for owner::io::ControllerWriter {
    fn send<'a>(&'a mut self, event: &'a ParentEvent) -> ControlFuture<'a, ()> {
        Box::pin(self.send(event))
    }
}

impl ReadCommands for mpsc::Receiver<ParentCommand> {
    fn recv(&mut self) -> ControlFuture<'_, ParentCommand> {
        Box::pin(async {
            self.recv()
                .await
                .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))
        })
    }
}

impl WriteEvents for mpsc::Sender<ParentEvent> {
    fn send<'a>(&'a mut self, event: &'a ParentEvent) -> ControlFuture<'a, ()> {
        Box::pin(async move {
            mpsc::Sender::send(self, event.clone())
                .await
                .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))
        })
    }
}

/// The owner's controller, either the bridge's inherited pipes or the app's channels.
pub struct Controller(ControllerReader, ControllerWriter);

impl Controller {
    fn from_platform(controller: owner::io::Controller) -> Self {
        let (reader, writer) = controller.into_split();
        Self(
            ControllerReader(Box::new(reader)),
            ControllerWriter(Box::new(writer)),
        )
    }

    pub fn inherited() -> io::Result<Self> {
        owner::io::Controller::inherited().map(Self::from_platform)
    }

    #[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
    pub fn from_stream(stream: tokio::net::UnixStream) -> io::Result<Self> {
        rdx_control::same_user(&stream)?;
        owner::io::Controller::from_stream(stream.into_std()?).map(Self::from_platform)
    }

    #[cfg(target_os = "linux")]
    pub fn clipboard_pipe() -> io::Result<Self> {
        owner::io::Controller::clipboard_pipe().map(Self::from_platform)
    }

    pub fn into_split(self) -> (ControllerReader, ControllerWriter) {
        (self.0, self.1)
    }
}

/// The app's end of the controller. It uses the same typed commands as the bridge wire.
pub struct Control {
    pub commands: mpsc::Sender<ParentCommand>,
    pub events: mpsc::Receiver<ParentEvent>,
}

pub fn controller() -> (Controller, Control) {
    let (commands, receive) = mpsc::channel(32);
    let (events, output) = mpsc::channel(32);
    (
        Controller(
            ControllerReader(Box::new(receive)),
            ControllerWriter(Box::new(events)),
        ),
        Control {
            commands,
            events: output,
        },
    )
}

/// A channel's owner, holding its account's singleton lock and terminal listener.
pub struct Owner {
    listener: OwnerListener,
}

fn channel() -> io::Result<Channel> {
    match rdx_control::CHANNEL {
        "development" => Ok(Channel::Development),
        "release" => Ok(Channel::Release),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported owner channel",
        )),
    }
}

/// Holds the channel's lock before the app starts serving terminal requests.
pub fn acquire() -> io::Result<Owner> {
    Ok(Owner {
        listener: OwnerListener::acquire(channel()?)?,
    })
}

/// Acquires an owner in a private runtime directory, with the same account checks: the
/// directory is this account's own and no one else's, and the lock in it decides. The app
/// names its runtime directory once, for the owner and for its single-instance hand-over.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn acquire_in(directory: &std::path::Path) -> io::Result<Owner> {
    channel()?;
    Ok(Owner {
        listener: OwnerListener::acquire_in(directory)?,
    })
}

impl Owner {
    /// Serves the terminal wire until shutdown and all sessions have drained.
    pub async fn serve(
        self,
        controller: Controller,
        runner: SessionRunner,
        helper: SharedHelper,
    ) -> io::Result<()> {
        let store = helper.into();
        self.serve_with_request(controller, runner, store, DesktopRequest::default(), None)
            .await
    }

    /// Serves the terminal wire for the app: in one process with its windows, with the
    /// core's admission request and uses of the process's one store holder. A terminal is
    /// told `direct_unavailable` for a host that offers no Direct session.
    pub async fn serve_app(
        self,
        controller: Controller,
        runner: SessionRunner,
        app: App,
    ) -> io::Result<()> {
        let rules = owner::AppRules {
            kept: app.kept,
            idle: app.idle,
        };
        let store = owner::session::Store::Lent(app.store);
        self.serve_with_request(controller, runner, store, app.request, Some(rules))
            .await
    }

    /// Uses the caller's transport and features in the host's existing admission handshake.
    async fn serve_with_request(
        self,
        controller: Controller,
        runner: SessionRunner,
        store: owner::session::Store,
        request: DesktopRequest,
        app: Option<owner::AppRules>,
    ) -> io::Result<()> {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let listener = self.listener.into_async()?;
        #[cfg(target_os = "windows")]
        let listener = self.listener;
        owner::run_controller(
            controller,
            owner::Environment::Acquired((listener, store, app)),
            runner,
            request,
        )
        .await
    }
}

/// The bridge acquires its lock only after its parent has initialized it.
pub async fn run_inherited(runner: SessionRunner) -> io::Result<()> {
    owner::run(runner).await
}

pub async fn wait_for_stop(stop: &mut Option<watch::Receiver<bool>>) {
    let Some(stop) = stop else {
        return std::future::pending().await;
    };
    loop {
        if *stop.borrow_and_update() || stop.changed().await.is_err() {
            return;
        }
    }
}
