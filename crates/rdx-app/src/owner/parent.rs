//! Where the Electron parent stood: the owner's events, read as soon as they are sent, and
//! the windows they ask the shell for.
//!
//! The owner ends itself when its event queue (32 deep) is full, so every event is read
//! here at once and nothing that can wait is done on the way: the shell is told on a
//! thread of its own ([`Intents`]), and the only lock taken is the app's own state, for
//! bookkeeping, with nothing called and nothing dropped under it that runs code of anyone
//! else.

use super::Shared;
use crate::app::SessionWindows;
use rdx_control::client_owner::wire::{ParentCommand, ParentEvent};
use rdx_control::client_owner::{AttemptKey, OwnerInstance, RequestId, WindowBinding};
use rdx_session::Session;
use std::collections::HashMap;
use std::io;
use std::sync::{mpsc as std_mpsc, Arc};
use tokio::sync::{mpsc, oneshot};

/// What the app knows of the owner's attempts and its windows.
#[derive(Default)]
pub(super) struct State {
    pub instance: Option<OwnerInstance>,
    next_window: u64,
    /// The window of each request: an attempt the owner joins again for the same request
    /// comes back to the window it had.
    by_request: HashMap<RequestId, u64>,
    windows: HashMap<u64, Window>,
    /// Admitted sessions that wait for their window to take them.
    pub waiting: HashMap<AttemptKey, Waiting>,
    /// The windows agents may drive, and which they do.
    #[cfg(feature = "agent-mcp")]
    pub agents: super::agent::Seats,
}

/// One window, with the attempt it shows now.
struct Window {
    attempt: AttemptKey,
    binding: WindowBinding,
    /// The shell was asked to show this attempt.
    is_shown: bool,
    is_attached: bool,
    /// The attempt that was offered to this window, once one was: the window keeps its
    /// session from then on, and the attempts that recover it share that origin.
    offered: Option<AttemptKey>,
    /// How long a recovery of the session it takes may last, in seconds (0 until it is
    /// closed), as the viewer's settings said when it took it; None where the app keeps no
    /// settings, which the owner takes for its default.
    reconnect_for_secs: Option<u32>,
}

/// An admitted session, until its window takes it.
pub(super) struct Waiting {
    pub session: Session,
    pub attached: oneshot::Sender<super::runner::Attached>,
    /// The display the terminal's open named, which the window's session starts on.
    pub display: Option<u8>,
    /// The application the terminal's open named, whose window alone the session shows.
    pub app: Option<String>,
}

impl Waiting {
    /// Ends the session that no window took. The owner's attempt goes on to its end.
    pub async fn close(mut self) {
        let _ = self.session.close().await;
    }
}

/// Any foreign shell removed with a forgotten window, held until the state lock drops so
/// its `Drop`/`deinit` cannot re-enter [`State`].
#[must_use]
#[derive(Default)]
pub(super) struct DroppedShell {
    #[cfg(feature = "agent-mcp")]
    _shell: Option<Arc<dyn crate::app::AgentWindow>>,
}

impl DroppedShell {
    /// Lets go of any removed shell outside the state lock.
    pub(super) fn release(self) {}
}

impl State {
    /// The owner opened a window for `attempt`: its number, and whether the shell is to show
    /// it now, which it is once the attempt's session also waits for it.
    fn opened(&mut self, attempt: AttemptKey, binding: WindowBinding) -> Option<u64> {
        let next = &mut self.next_window;
        let number = *self.by_request.entry(attempt.request).or_insert_with(|| {
            *next += 1;
            *next
        });
        let offered = self.windows.get(&number).and_then(|window| window.offered);
        let is_shown = self.waiting.contains_key(&attempt);
        let window = Window {
            attempt,
            binding,
            is_shown,
            is_attached: false,
            offered,
            reconnect_for_secs: None,
        };
        self.windows.insert(number, window);
        is_shown.then_some(number)
    }

    /// The admitted session of `attempt` waits for its window: the window's number where the
    /// shell is to show it now, which it is once the owner also opened the window.
    pub fn wait(&mut self, attempt: AttemptKey, waiting: Waiting) -> Option<u64> {
        self.waiting.insert(attempt, waiting);
        let number = self.showing(attempt)?;
        let window = self.windows.get_mut(&number)?;
        let is_new = !std::mem::replace(&mut window.is_shown, true);
        is_new.then_some(number)
    }

    /// The window `number` takes the session that waits for it, with the recovery limit it
    /// names when it is offered the session: its attempt, its binding and the session. None
    /// where it shows no attempt with a waiting session.
    pub fn attach(
        &mut self,
        number: u64,
        reconnect_for_secs: Option<u32>,
    ) -> Option<(AttemptKey, WindowBinding, Waiting)> {
        let window = self.windows.get_mut(&number)?;
        let waiting = self.waiting.remove(&window.attempt)?;
        window.is_attached = true;
        window.reconnect_for_secs = reconnect_for_secs;
        Some((window.attempt, window.binding, waiting))
    }

    /// The window that shows `attempt`, by its number.
    fn showing(&self, attempt: AttemptKey) -> Option<u64> {
        let mut windows = self.windows.iter();
        windows
            .find(|(_, window)| window.attempt == attempt)
            .map(|(number, _)| *number)
    }

    fn forget(&mut self, number: u64) -> Option<(Window, DroppedShell)> {
        let window = self.windows.remove(&number)?;
        self.by_request.retain(|_, known| *known != number);
        #[cfg(feature = "agent-mcp")]
        let shell = self.agents.forget(number);
        Some((
            window,
            DroppedShell {
                #[cfg(feature = "agent-mcp")]
                _shell: shell,
            },
        ))
    }

    /// The person closed the window `number`: what the owner is told, and any shell to drop
    /// after releasing the state lock.
    pub fn closed(&mut self, number: u64) -> (Vec<ParentCommand>, DroppedShell) {
        let Some((window, shell)) = self.forget(number) else {
            return (Vec::new(), DroppedShell::default());
        };
        let mut commands = vec![ParentCommand::WindowClosed {
            attempt: window.attempt,
            window: window.binding,
        }];
        if let Some(origin) = window.offered {
            commands.push(ParentCommand::CancelRecovery { origin });
        }
        (commands, shell)
    }
}

/// What the shell is asked to do with a window.
enum Intent {
    Open(u64),
    Close(u64),
}

/// The shell's windows, called on a thread of their own and in order, so that a shell that
/// takes its time never holds up the owner's events.
pub(super) struct Intents(std_mpsc::Sender<Intent>);

impl Intents {
    pub fn start(windows: Arc<dyn SessionWindows>) -> io::Result<Self> {
        let (intents, asked) = std_mpsc::channel();
        let thread = move || {
            for intent in asked {
                match intent {
                    Intent::Open(window) => windows.open_session(window),
                    Intent::Close(window) => windows.close_session(window),
                }
            }
        };
        std::thread::Builder::new()
            .name("rdx-app-windows".into())
            .spawn(thread)?;
        Ok(Self(intents))
    }

    pub fn open(&self, window: u64) {
        let _ = self.0.send(Intent::Open(window));
    }

    fn close(&self, window: u64) {
        let _ = self.0.send(Intent::Close(window));
    }
}

/// Reads every event the owner sends, until it closes.
pub(super) async fn drain(shared: Arc<Shared>, mut events: mpsc::Receiver<ParentEvent>) {
    while let Some(event) = events.recv().await {
        on_event(&shared, event);
    }
}

fn on_event(shared: &Arc<Shared>, event: ParentEvent) {
    match event {
        ParentEvent::OwnerReady { owner } => {
            shared.state().instance = Some(owner);
            shared.ready.notify_all();
        }
        ParentEvent::OpenWindow { attempt, window } => {
            let shown = shared.state().opened(attempt, window);
            if let Some(number) = shown {
                shared.intents.open(number);
            }
        }
        ParentEvent::OfferOwnership {
            attempt,
            window,
            transfer,
        } => {
            // A window takes the session only while it shows it: one that was closed, or
            // never took the session, accepts nothing, and the terminal keeps it.
            let accepts = {
                let mut state = shared.state();
                let number = state.showing(attempt);
                let shown = number.and_then(|number| state.windows.get_mut(&number));
                let shown = shown.filter(|shown| shown.binding == window && shown.is_attached);
                shown.map(|shown| {
                    shown.offered = Some(attempt);
                    shown.reconnect_for_secs
                })
            };
            if let Some(reconnect_for_secs) = accepts {
                let accept = ParentCommand::AcceptOwnership {
                    attempt,
                    window,
                    transfer,
                    reconnect_for_secs,
                };
                let _ = shared.to_owner.send(accept);
            }
        }
        ParentEvent::AttemptClosed { attempt, .. } => {
            let (closes, shell) = {
                let mut state = shared.state();
                let number = state.showing(attempt);
                let (window, shell) = match number.and_then(|number| state.forget(number)) {
                    Some((window, shell)) => (Some(window), shell),
                    None => (None, DroppedShell::default()),
                };
                // A window that was handed its session keeps it, and says why it ended; one
                // the shell never showed has nothing to close.
                let closes =
                    window.is_some_and(|window| window.is_shown && window.offered.is_none());
                (number.filter(|_| closes), shell)
            };
            shell.release();
            if let Some(number) = closes {
                shared.intents.close(number);
            }
        }
        ParentEvent::RecoveryEnded { origin, .. } => {
            let shell = {
                let mut state = shared.state();
                let number = state
                    .windows
                    .iter()
                    .find(|(_, window)| window.offered == Some(origin))
                    .map(|(number, _)| *number);
                number
                    .and_then(|number| state.forget(number))
                    .map_or_else(DroppedShell::default, |(_, shell)| shell)
            };
            shell.release();
        }
        #[cfg(feature = "agent-mcp")]
        ParentEvent::AgentCall {
            call,
            agent,
            request,
        } => super::agent::call(shared, call, agent, request),
        #[cfg(feature = "agent-mcp")]
        ParentEvent::AgentGone { agent } => super::agent::gone(shared, agent),
        #[cfg(feature = "agent-mcp")]
        ParentEvent::AgentTarget {
            attempt, target, ..
        } => {
            let mut state = shared.state();
            if let Some(number) = state.showing(attempt) {
                state.agents.set_target(number, target);
            }
        }
        // The core does a session's signaling itself, and the app's owner brokers no
        // clipboard: nothing else is the app's to answer.
        _ => {}
    }
}
