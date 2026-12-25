//! The owner's session runner in the app: an admitted session waits for its window, then
//! runs as a core session there until it ends.
//!
//! The owner gives the runner a session a host admitted for an attempt. It waits here
//! until the shell's window takes it ([`attach`]), which tells the owner the window is
//! ready and starts the core session over the admitted signaling; the core's first
//! `Presenting` is the window's first frame. The runner returns once the core session has
//! reached its end: the owner's stop asks the core to close it, and a close the core does
//! not confirm within five seconds is `cleanup_uncertain`, so the owner keeps that host
//! fenced.

use super::parent::Waiting;
use super::Shared;
use rdx_client_owner::{wait_for_stop, SessionError, SessionFuture, SessionRun, SessionRunner};
use rdx_control::client_owner::wire::{ErrorCode, ParentCommand};
use rdx_control::client_owner::{AttemptKey, WindowBinding};
use rdx_control::ViewerOutcome;
use rdx_viewer_core::facade::{
    AudioState, ClipboardEvent, CursorEvent, EndedReason, FailReason, InputState, PathInfo,
    QualityNotice, QualityStatus, SessionEvents, SessionState, SessionStats, StartOptions,
    ViewerSession,
};
#[cfg(not(feature = "bindings"))]
use rdx_viewer_core::facade::{DisplayList, DisplaySwitch, MicUiState};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::oneshot;

/// How long a core session has to confirm that it closed.
const CLOSES_WITHIN: Duration = Duration::from_secs(5);

/// A session the window took: the core's, and its end.
pub(super) struct Attached {
    viewer: Arc<ViewerSession>,
    ended: oneshot::Receiver<SessionState>,
}

pub(super) fn runner(shared: Arc<Shared>) -> SessionRunner {
    Arc::new(move |run| -> SessionFuture { Box::pin(run_session(shared.clone(), run)) })
}

async fn run_session(shared: Arc<Shared>, run: SessionRun) -> Result<ViewerOutcome, SessionError> {
    // The window's input stays open while the session runs: the app's owner sends none, and
    // an input that closed would read as a window that went away.
    let SessionRun {
        attempt,
        session,
        input: _input,
        mut stop,
        display,
        app,
        ..
    } = run;
    let (attached, mut on_attach) = oneshot::channel();
    let waiting = Waiting {
        session,
        attached,
        display,
        app,
    };
    let shown = shared.state().wait(attempt, waiting);
    if let Some(window) = shown {
        shared.intents.open(window);
    }
    let attached = tokio::select! {
        biased;
        attached = &mut on_attach => attached,
        () = wait_for_stop(&mut stop) => {
            let waiting = shared.state().waiting.remove(&attempt);
            if let Some(waiting) = waiting {
                waiting.close().await;
                return Ok(ViewerOutcome::IntentionalDisconnect);
            }
            // The window took it meanwhile, and gives it here as soon as the core has it:
            // it is closed below like any other. A start that never says how it went leaves
            // the session's close unconfirmed.
            match tokio::time::timeout(CLOSES_WITHIN, on_attach).await {
                Ok(attached) => attached,
                Err(_) => return Ok(ViewerOutcome::CleanupUncertain),
            }
        }
    };
    // A window that took the session and could not start it dropped it with the start.
    let Ok(attached) = attached else {
        return Err(SessionError {
            code: ErrorCode::Internal,
            outcome: ViewerOutcome::Fatal,
        });
    };
    let Attached { viewer, mut ended } = attached;
    let end = tokio::select! {
        biased;
        end = &mut ended => end.ok(),
        () = wait_for_stop(&mut stop) => None,
    };
    let end = match end {
        Some(end) => Some(end),
        None => {
            viewer.close();
            let confirmed = tokio::time::timeout(CLOSES_WITHIN, ended).await;
            confirmed.ok().and_then(Result::ok)
        }
    };
    // The core's last reference may wait for its journals: never on the owner's thread.
    let _ = tokio::task::spawn_blocking(move || drop(viewer)).await;
    match end {
        Some(end) => outcome(end),
        None => Ok(ViewerOutcome::CleanupUncertain),
    }
}

/// What the owner is told of a core session's end. A host that refuses this device, or took
/// its access away, ends it as a failed authentication, as the owner reports a refusal at
/// admission: a terminal then asks the host itself why (`rdx` `refusal`).
fn outcome(end: SessionState) -> Result<ViewerOutcome, SessionError> {
    let failed = |code, outcome| Err(SessionError { code, outcome });
    match end {
        SessionState::Ended {
            reason: EndedReason::Closed,
        } => Ok(ViewerOutcome::IntentionalDisconnect),
        SessionState::Ended {
            reason: EndedReason::SignalingLost,
        } => Ok(ViewerOutcome::ConnectionLost),
        SessionState::Ended {
            reason: EndedReason::AccessRemoved,
        }
        | SessionState::Failed {
            reason: FailReason::NotPermitted | FailReason::Unauthorized,
        } => failed(ErrorCode::AuthenticationFailed, ViewerOutcome::Fatal),
        SessionState::Ended { .. } => Ok(ViewerOutcome::RemoteEnded),
        SessionState::Failed {
            reason: FailReason::Attempt(_) | FailReason::NoPresentation | FailReason::Unreachable,
        } => failed(ErrorCode::ConnectionFailed, ViewerOutcome::ConnectionLost),
        SessionState::Failed {
            reason: FailReason::DirectUnavailable,
        } => failed(ErrorCode::DirectUnavailable, ViewerOutcome::Fatal),
        SessionState::Failed { .. } => failed(ErrorCode::Internal, ViewerOutcome::Fatal),
        // Never an end: the core gives none of these as its last state.
        SessionState::Connecting | SessionState::Presenting | SessionState::Recovering { .. } => {
            Ok(ViewerOutcome::CleanupUncertain)
        }
    }
}

/// The window `window` takes the session waiting for it. See [`super::AppOwner::attach`].
pub(super) fn attach(
    shared: &Arc<Shared>,
    window: u64,
    mut options: StartOptions,
    events: Arc<dyn SessionEvents>,
) -> Option<Arc<ViewerSession>> {
    // Read before the state's lock is taken: it reads a file. The core session reads the same
    // settings as it starts.
    let reconnect_for_secs = shared
        .services
        .settings_root()
        .map(|root| rdx_devices::settings::load(std::path::Path::new(&root)).reconnect_for_secs);
    let (attempt, binding, waiting) = shared.state().attach(window, reconnect_for_secs)?;
    let ready = ParentCommand::WindowReady {
        attempt,
        window: binding,
    };
    let _ = shared.to_owner.send(ready);
    let (ends, ended) = oneshot::channel();
    let tee = Arc::new(Tee {
        shared: shared.clone(),
        #[cfg(feature = "agent-mcp")]
        window,
        attempt,
        binding,
        events,
        is_presented: Mutex::new(false),
        ends: Mutex::new(Some(ends)),
    });
    let Waiting {
        session,
        attached,
        display,
        app,
    } = waiting;
    // The window builds its options without the terminal's open, which named the display or
    // the application.
    if display.is_some() {
        options.display = display;
    }
    if app.is_some() {
        options.app = app;
    }
    let services = shared.services.clone();
    // Before the session starts, so that nothing it says of itself is missed. A window that
    // shows one application of the host takes no agent: the headed mode's screenshot, points
    // and takeover are the desktop's, so it is never seated and no agent sees it.
    #[cfg(feature = "agent-mcp")]
    if options.app.is_none() {
        super::agent::seat(shared, window, attempt);
    }
    let Ok(viewer) = rdx_viewer_core::start_admitted(session, options, services, tee) else {
        let closed = ParentCommand::WindowClosed {
            attempt,
            window: binding,
        };
        let _ = shared.to_owner.send(closed);
        return None;
    };
    #[cfg(feature = "agent-mcp")]
    super::agent::seated(shared, window, attempt, &viewer);
    let given = Attached {
        viewer: viewer.clone(),
        ended,
    };
    if let Err(given) = attached.send(given) {
        // The attempt ended meanwhile: nobody waits for this session any more. Drop the
        // session off the caller's UI thread since the last reference may wait for the core.
        viewer.close();
        drop(given);
        super::release_viewer(viewer);
        return None;
    }
    Some(viewer)
}

/// The window's events, with what the owner learns of them on the way: the first frame,
/// and the session's end. It calls no core and holds its locks only to take a value out.
struct Tee {
    shared: Arc<Shared>,
    /// The window's number, for the agent that may drive it.
    #[cfg(feature = "agent-mcp")]
    window: u64,
    attempt: AttemptKey,
    binding: WindowBinding,
    events: Arc<dyn SessionEvents>,
    is_presented: Mutex<bool>,
    ends: Mutex<Option<oneshot::Sender<SessionState>>>,
}

impl Tee {
    fn first_frame(&self) {
        let is_first = {
            let mut is_presented = self
                .is_presented
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            !std::mem::replace(&mut *is_presented, true)
        };
        if is_first {
            let first = ParentCommand::FirstFrame {
                attempt: self.attempt,
                window: self.binding,
            };
            let _ = self.shared.to_owner.send(first);
        }
    }

    fn ended(&self, end: SessionState) {
        let ends = self
            .ends
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(ends) = ends {
            let _ = ends.send(end);
        }
    }
}

impl SessionEvents for Tee {
    fn on_state(&self, state: SessionState) {
        match state {
            SessionState::Presenting => self.first_frame(),
            SessionState::Failed { .. } | SessionState::Ended { .. } => self.ended(state),
            SessionState::Connecting | SessionState::Recovering { .. } => {}
        }
        self.events.on_state(state);
    }

    fn on_stats(&self, stats: SessionStats) {
        self.events.on_stats(stats);
    }

    fn on_cursor(&self, event: CursorEvent) {
        self.events.on_cursor(event);
    }

    fn on_clipboard(&self, event: ClipboardEvent) {
        #[cfg(feature = "agent-mcp")]
        super::agent::clipboard_changed(&self.shared, self.window, self.attempt, event);
        self.events.on_clipboard(event);
    }

    fn on_input(&self, state: InputState) {
        #[cfg(feature = "agent-mcp")]
        super::agent::input_changed(&self.shared, self.window, self.attempt, state);
        self.events.on_input(state);
    }

    fn on_path(&self, path: PathInfo) {
        self.events.on_path(path);
    }

    fn on_quality(&self, status: QualityStatus) {
        self.events.on_quality(status);
    }

    fn on_notice(&self, notice: Option<QualityNotice>) {
        self.events.on_notice(notice);
    }

    fn on_audio(&self, state: AudioState) {
        self.events.on_audio(state);
    }

    #[cfg(not(feature = "bindings"))]
    fn on_displays(&self, list: DisplayList) {
        self.events.on_displays(list);
    }

    #[cfg(not(feature = "bindings"))]
    fn on_display_switched(&self, switch: DisplaySwitch) {
        self.events.on_display_switched(switch);
    }

    #[cfg(not(feature = "bindings"))]
    fn on_mic(&self, state: MicUiState) {
        self.events.on_mic(state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A host that refuses this device is told to a terminal in the codes the owner gives for
    /// a refusal at admission (`rdx_client_owner`'s `session_error`), whether the core heard
    /// it as a failed connection or as the host's word that the access was removed: a
    /// terminal asks the host itself on that code, and says why. A host that could not judge
    /// the access took nothing away, and ends the session as before.
    #[test]
    fn a_refusal_the_core_heard_ends_as_a_failed_authentication() {
        let refused = [
            SessionState::Failed {
                reason: FailReason::NotPermitted,
            },
            SessionState::Failed {
                reason: FailReason::Unauthorized,
            },
            SessionState::Ended {
                reason: EndedReason::AccessRemoved,
            },
        ];
        for end in refused {
            let told = outcome(end).map_err(|error| (error.code, error.outcome));
            let failed = (ErrorCode::AuthenticationFailed, ViewerOutcome::Fatal);
            assert_eq!(told, Err(failed), "{end:?}");
        }
        let unverified = SessionState::Ended {
            reason: EndedReason::AccessUnverified,
        };
        let told = outcome(unverified).map_err(|error| (error.code, error.outcome));
        assert_eq!(told, Ok(ViewerOutcome::RemoteEnded));
    }
}
