//! The viewer owner inside the app: `rdx-client-owner`'s terminal side with the app's
//! windows where the Electron parent stood. A terminal gets the frames it gets today, so
//! `rdx join` and `rdx tui` need not know which viewer answered them. One owner error is
//! the app's alone, `direct_unavailable`, and it is sent to a terminal's attempts alone.
//!
//! One process: the owner serves the terminal socket on a thread of its own, and the
//! session it admits for an attempt becomes a core session in the shell's window
//! (`rdx_viewer_core::start_admitted`). The transfer to the window follows the five
//! conditions of `docs/client-owner.md`, with "the window presented the first frame" read
//! as the core session's own `Presenting`. Nobody is let in from here: an attempt is
//! admitted by the host over one of the two ways in, by the owner's own code, before the
//! app sees it, and the app adds no way for a terminal to reach a host or a pairing.
//!
//! The pairing store's outbound role is taken from the process's one holder
//! (`rdx_viewer_core::store`), which the app's sessions and the interface's home window share: each join,
//! list and probe takes a use and gives it back, so the role is let go of five seconds after
//! the app's last use, and `rdx tui` can then forget a pairing.

#[cfg(feature = "agent-mcp")]
mod agent;
mod parent;
mod runner;
#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests;

use crate::app::SessionWindows;
use rdx_client_owner::{LentStore, StoreSource};
use rdx_control::client_owner::wire::{Channel, ParentCommand};
use rdx_control::client_owner::OwnerInstance;
#[cfg(feature = "agent-mcp")]
use rdx_viewer_core::facade::AgentPill;
use rdx_viewer_core::facade::{PlatformServices, SessionEvents, StartOptions, ViewerSession};
use rdx_viewer_core::store::{pairing_store, PairingStore};
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::{mpsc, watch};

/// Takes the channel's owner lock in this account's runtime directory, where the CLI looks
/// for the owner's socket. Whoever holds it is the channel's one viewer owner.
pub fn acquire() -> io::Result<rdx_client_owner::Owner> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    return rdx_client_owner::acquire_in(&rdx_control::runtime_dir()?);
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    return rdx_client_owner::acquire();
}

/// The app's owner, serving the channel's terminal socket from this process.
pub struct AppOwner {
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// What the owner's thread, the shell's calls and the sessions' events share.
struct Shared {
    /// Commands to the owner, as the Electron parent sent them, in order.
    to_owner: mpsc::UnboundedSender<ParentCommand>,
    kept: watch::Sender<bool>,
    /// What the owner says after every turn: true while it has nothing to do.
    idle: Arc<AtomicBool>,
    services: Arc<dyn PlatformServices>,
    /// The shell's windows, asked on a thread of their own.
    intents: parent::Intents,
    state: Mutex<parent::State>,
    /// Told when the owner says it is ready, and when it closes, under `state`.
    ready: Condvar,
    is_closed: Mutex<bool>,
    closed: Condvar,
    /// Set once the app asked the owner to shut down: from then on it is never named to a
    /// CLI, though it has not closed yet.
    is_closing: AtomicBool,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, parent::State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Lets go of a session where waiting is allowed: it may be the last reference, whose drop
/// waits for the core's journals. Off a Tokio runtime (a shell's UI thread) that is a thread
/// of its own.
pub(super) fn release_viewer(viewer: Arc<ViewerSession>) {
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) => drop(runtime.spawn_blocking(move || drop(viewer))),
        Err(_) => {
            let releasing = std::thread::Builder::new().name("rdx-app-session-release".into());
            // A thread that could not start drops the session here, as any caller would.
            drop(releasing.spawn(move || drop(viewer)));
        }
    }
}

/// The process's one holder of the pairing store, as the owner takes its uses.
struct Holder(Arc<PairingStore>);

impl StoreSource for Holder {
    fn take(
        &self,
        within: Duration,
    ) -> Pin<Box<dyn Future<Output = Result<LentStore, ()>> + Send + '_>> {
        let store = self.0.clone();
        Box::pin(async move {
            let held = store.take(within).await.map_err(drop)?;
            let helper = held.helper().clone();
            let keep = Box::new(held);
            Ok(LentStore { helper, keep })
        })
    }

    fn is_held(&self) -> bool {
        self.0.is_held()
    }
}

/// The owner's channel, by the build's.
fn channel() -> io::Result<Channel> {
    match rdx_control::CHANNEL {
        "development" => Ok(Channel::Development),
        "release" => Ok(Channel::Release),
        _ => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this build has no viewer owner channel",
        )),
    }
}

/// Serves the terminal socket of `owner`, whose lock this process holds ([`acquire`]), on
/// a thread of its own. `services` are the core's for this computer, and their pairing
/// store root names the store every user in this process shares. `windows` is the shell's.
pub fn start(
    owner: rdx_client_owner::Owner,
    services: Arc<dyn PlatformServices>,
    windows: Arc<dyn SessionWindows>,
) -> io::Result<AppOwner> {
    let channel = channel()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let intents = parent::Intents::start(windows)?;
    let (to_owner, commands) = mpsc::unbounded_channel();
    // The owner waits five seconds for this and ends without it.
    let native_clipboard = false;
    let initialize = ParentCommand::Initialize {
        channel,
        native_clipboard,
    };
    to_owner
        .send(initialize)
        .map_err(|_| io::ErrorKind::BrokenPipe)?;
    let store = pairing_store(services.pairing_store_root());
    let (kept, keeps) = watch::channel(false);
    let shared = Arc::new(Shared {
        to_owner,
        kept,
        // Nothing to do until the owner has said otherwise.
        idle: Arc::new(AtomicBool::new(true)),
        services,
        intents,
        state: Mutex::default(),
        ready: Condvar::new(),
        is_closed: Mutex::new(false),
        closed: Condvar::new(),
        is_closing: AtomicBool::new(false),
    });
    let app = rdx_client_owner::App {
        request: app_request(shared.services.as_ref()),
        store: Arc::new(Holder(store.clone())),
        kept: keeps,
        idle: shared.idle.clone(),
    };
    let serving = shared.clone();
    let thread = move || {
        runtime.block_on(serve(owner, serving.clone(), app, commands));
        // Nothing of this owner uses the store any more: it is let go of now, unless a
        // session or the interface's home window has it.
        store.let_go_if_idle();
        *serving
            .is_closed
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = true;
        serving.closed.notify_all();
        // Under `state`, so that a bootstrap that found the owner open is waiting by now.
        let _state = serving.state();
        serving.ready.notify_all();
    };
    let thread = std::thread::Builder::new()
        .name("rdx-app-owner".into())
        .spawn(thread)?;
    Ok(AppOwner {
        shared,
        thread: Some(thread),
    })
}

/// What the app's owner asks a host for when it joins one for a terminal: the core's request,
/// as the app's own window asks it (its session window starts with `StartOptions::audio`).
/// Sound on macOS and Windows, whose apps play it; the Linux app plays none yet, so it asks
/// for none and its host sends none.
fn app_request(services: &dyn PlatformServices) -> rdx_session::DesktopRequest {
    let plays_sound = cfg!(any(target_os = "macos", windows));
    let clipboard = services.clipboard();
    let has_pictures = clipboard
        .as_ref()
        .is_some_and(|clipboard| clipboard.pictures());
    rdx_viewer_core::desktop_request(clipboard.is_some(), has_pictures, plays_sound)
}

/// The owner's thread: it forwards the shell's commands, drains the owner's events and
/// serves the terminal socket until the owner closes.
async fn serve(
    owner: rdx_client_owner::Owner,
    shared: Arc<Shared>,
    app: rdx_client_owner::App,
    mut commands: mpsc::UnboundedReceiver<ParentCommand>,
) {
    let (controller, control) = rdx_client_owner::controller();
    let rdx_client_owner::Control {
        commands: to_owner,
        events,
    } = control;
    tokio::spawn(async move {
        while let Some(command) = commands.recv().await {
            if to_owner.send(command).await.is_err() {
                break;
            }
        }
    });
    tokio::spawn(parent::drain(shared.clone(), events));
    let runner = runner::runner(shared.clone());
    // An owner that failed is closed all the same: the shell learns it from `is_closed`.
    let _ = owner.serve_app(controller, runner, app).await;
    // Sessions no window took are closed here, on the runtime that serves them, and dropped
    // with no lock held.
    let waiting = std::mem::take(&mut shared.state().waiting);
    for (_, waiting) in waiting {
        waiting.close().await;
    }
}

impl AppOwner {
    /// The window `window` is open and shows the session the owner admitted for it, with
    /// `events` the window's own. None where no admitted session waits for that window: it
    /// was closed meanwhile, or the attempt ended. The session is the window's from here,
    /// and the shell closes it with the window. A display the terminal's open named
    /// (`rdx join --display`) takes the place of `options.display`.
    pub fn attach(
        &self,
        window: u64,
        options: StartOptions,
        events: Arc<dyn SessionEvents>,
    ) -> Option<Arc<ViewerSession>> {
        runner::attach(&self.shared, window, options, events)
    }

    /// The window's owner typed, clicked or scrolled in the window `window` themselves: an
    /// agent that drives it is refused every act from now on, until they resume it. A window
    /// no agent drives is not marked.
    #[cfg(feature = "agent-mcp")]
    pub fn mark_local_input(&self, window: u64) {
        agent::mark_local_input(&self.shared, window);
    }

    /// The window's owner lets the agent that drives the window `window` act again.
    #[cfg(feature = "agent-mcp")]
    pub fn resume(&self, window: u64) {
        agent::resume(&self.shared, window);
    }

    /// The window's owner pressed Stop: the agent that drives the window `window` lets go of
    /// it, and is refused as not attached from its next request on.
    #[cfg(feature = "agent-mcp")]
    pub fn stop_agent(&self, window: u64) {
        agent::stop(&self.shared, window);
    }

    /// Where the agent of the window `window` stands, for its pill: None while no agent
    /// drives it.
    #[cfg(feature = "agent-mcp")]
    pub fn agent(&self, window: u64) -> Option<AgentPill> {
        agent::pill(&self.shared, window)
    }

    /// The shell of the window `window`, which took its session: what grabs its pictures for
    /// an agent and hears of its agent's changes. It lasts until the window closes; a later
    /// call replaces it, and one for a window the owner does not show is not kept.
    #[cfg(feature = "agent-mcp")]
    pub fn agent_window(&self, window: u64, shell: Arc<dyn crate::app::AgentWindow>) {
        agent::register(&self.shared, window, shell);
    }

    /// The person closed the window `window`: its attempt ends, and a recovery that
    /// waited for it is called off.
    pub fn window_closed(&self, window: u64) {
        let (commands, shell) = {
            let mut state = self.shared.state();
            state.closed(window)
        };
        shell.release();
        for command in commands {
            let _ = self.shared.to_owner.send(command);
        }
    }

    /// Whether the app keeps the owner: windows are open, or a CLI it was named to has yet to
    /// reach it. While it does the owner never idles out and goes on holding the channel's
    /// lock.
    pub fn keep(&self, is_kept: bool) {
        self.shared.kept.send_replace(is_kept);
    }

    /// The app answers a CLI's bootstrap: gives the owner's incarnation for the answer, once
    /// the owner is ready, waiting up to `within` for that. None where the owner closed, is
    /// shutting down or was not ready in time: then no answer goes to the CLI.
    pub fn bootstrap(&self, within: Duration) -> Option<OwnerInstance> {
        let state = self.shared.state();
        let waited = self
            .shared
            .ready
            .wait_timeout_while(state, within, |state| {
                state.instance.is_none() && !self.is_closing() && !self.is_closed()
            });
        let (state, _) = waited.unwrap_or_else(PoisonError::into_inner);
        // Read under `state`, which `shutdown` takes to set it: an owner is named before its
        // shutdown or never.
        let instance = state
            .instance
            .filter(|_| !self.is_closing() && !self.is_closed());
        drop(state);
        instance
    }

    /// Whether the owner has nothing to do: no terminal is connected and no attempt, list
    /// or probe runs. Windows the app keeps do not count, nor do sessions windows took.
    pub fn is_idle(&self) -> bool {
        self.shared.idle.load(Ordering::Acquire)
    }

    /// Asks the owner to drain its sessions and close. It is never named to a CLI again.
    pub fn shutdown(&self) {
        let was_closing = {
            let _state = self.shared.state();
            let was_closing = self.shared.is_closing.swap(true, Ordering::AcqRel);
            // A bootstrap that waits for the owner to be ready gives up now.
            self.shared.ready.notify_all();
            was_closing
        };
        if !was_closing {
            let _ = self.shared.to_owner.send(ParentCommand::Shutdown {});
        }
    }

    fn is_closing(&self) -> bool {
        self.shared.is_closing.load(Ordering::Acquire)
    }

    /// Whether the owner has closed: it serves no terminal and holds no lock any more.
    pub fn is_closed(&self) -> bool {
        *self
            .shared
            .is_closed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits up to `within` for the owner to close. Says whether it did.
    pub fn wait_closed(&self, within: Duration) -> bool {
        let is_closed = self
            .shared
            .is_closed
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let waited = self
            .shared
            .closed
            .wait_timeout_while(is_closed, within, |is_closed| !*is_closed);
        let (is_closed, _) = waited.unwrap_or_else(PoisonError::into_inner);
        *is_closed
    }
}

impl Drop for AppOwner {
    fn drop(&mut self) {
        self.shutdown();
        if let Some(thread) = self
            .thread
            .take()
            .filter(|thread| thread.thread().id() != std::thread::current().id())
        {
            let _ = thread.join();
        }
    }
}
