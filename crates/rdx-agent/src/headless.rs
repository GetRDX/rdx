//! The headless driver: a viewer core session of its own, with no window. It decodes the
//! host's pictures with OpenH264 (`picture`), keeps the host's clipboard text in memory
//! (`services`) and sends the agent's input as the app sends a person's.
//!
//! Only hosts that serve Direct sessions can be driven: the core has no other kind.

pub(crate) mod decode;
mod events;
mod failure;
mod picture;
mod services;
mod still;
mod target;

#[cfg(test)]
mod tests;

use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rdx_viewer_core::facade::{
    display_label, AppWindow, AppWindowEnd, AppWindowPhase, ClipboardDirection, ClipboardStatus,
    DisplayAvailability, DisplayError, FailReason, HostPlatform, InputState, KeyTransition,
    SessionState, StartExtras, StartOptions, ViewerSession,
};
use rdx_viewer_core::frame_sink::{
    rdx_viewer_session_attach_frame_sink, rdx_viewer_session_detach_frame_sink,
    rdx_viewer_session_release_presenter_port, retain_session, RdxViewerSession,
};

use crate::driver::{
    AppWindowInfo, Button, ConnectInfo, ConnectRequest, DisplayInfo, Driver, DriverError,
    DriverErrorKind, Frame, HostPlatformKind, LeaseView, SessionInfo, StillTarget, Stills,
};
use crate::held_keys::HeldKeys;
use crate::input_note::{input_note, InputPhase, SessionPhase};
use events::Events;
use picture::FrameSink;
use services::{AgentServices, MemoryClipboard};
pub use target::{default_resolve, Resolve, Target};

/// How long `connect` waits for a picture the agent can act on.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a clipboard action may take; the core's own deadline for one is shorter.
const CLIPBOARD_TIMEOUT: Duration = Duration::from_secs(15);
/// After a clipboard action timed out, how long its cancel may take to be told.
const CLIPBOARD_CANCEL_WAIT: Duration = Duration::from_secs(2);
/// The core gives up a display the host has not switched to in 3 s.
const DISPLAY_SWITCH_TIMEOUT: Duration = Duration::from_millis(3500);
/// How often a wait reads again what the session says of itself.
const POLL: Duration = Duration::from_millis(50);

/// What the CLI hands the headless driver.
pub struct HeadlessOptions {
    /// Turns the host an agent names into the target the core joins.
    pub resolve: Resolve,
    /// The LAN pairing store to join by, in place of the installed one: the CLI's own while
    /// `RDX_STATE_DIR` names a state directory.
    pub pairing_store_root: Option<String>,
}

impl Default for HeadlessOptions {
    fn default() -> Self {
        Self {
            resolve: Box::new(default_resolve),
            pairing_store_root: None,
        }
    }
}

/// One open session and what hangs on it, taken down in the frame sink header's order.
struct Connection {
    session: Arc<ViewerSession>,
    events: Arc<Events>,
    clipboard: Arc<MemoryClipboard>,
    sink: FrameSink,
    /// The session's handle for the frame sink, as a number: it is never dereferenced.
    port: usize,
}

impl Connection {
    fn port(&self) -> *mut RdxViewerSession {
        self.port as *mut RdxViewerSession
    }

    /// What keeps the agent's input from the host now, None while it reaches the host.
    fn input_note(&self, input: Option<InputState>) -> Option<&'static str> {
        let session = &self.session;
        input_note(
            session_phase(&session.state()),
            input.map(input_phase),
            session.displays().switching,
        )
    }

    /// An error once the pictures no longer follow the host's screen.
    fn check_picture(&self) -> Result<(), DriverError> {
        if !self.sink.is_stopped() {
            return Ok(());
        }
        Err(DriverError::new(
            DriverErrorKind::Failed,
            "The decoder stopped, so the picture no longer follows the host's screen: \
             disconnect, then connect again.",
        ))
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.session.focus(false);
        self.session.close();
        // The reports are good only while the sink is attached: they stop first.
        self.sink.close();
        let port = self.port();
        // SAFETY: the handle this connection took from its session, detached once and not
        // from inside a sink call.
        unsafe { rdx_viewer_session_detach_frame_sink(port) };
        let _ = rdx_viewer_session_release_presenter_port(port);
        // The sink itself goes after the detach, with the other fields.
    }
}

pub struct HeadlessDriver {
    options: HeadlessOptions,
    connection: Option<Connection>,
    /// The keys the agent pressed and the host was sent, for the release chord.
    held: HeldKeys,
    /// How many native screenshots were asked for, which numbers the next.
    stills_asked: u64,
}

impl HeadlessDriver {
    pub fn new(options: HeadlessOptions) -> Self {
        Self {
            options,
            connection: None,
            held: HeldKeys::default(),
            stills_asked: 0,
        }
    }

    fn connection(&self) -> Result<&Connection, DriverError> {
        self.connection.as_ref().ok_or_else(|| {
            DriverError::new(
                DriverErrorKind::NotConnected,
                "No session is open: connect first.",
            )
        })
    }

    /// The session, while what is sent reaches the host. Otherwise nothing is sent, and the
    /// refusal (`NoInput`) says what keeps input from the host and what brings it back, which
    /// the tools frame by how much of the action went out; a session that is over says why
    /// in its own words.
    fn live(&self) -> Result<&Connection, DriverError> {
        let connection = self.connection()?;
        let input = connection.events.read(|seen| seen.input);
        if input == Some(InputState::Controlling) {
            return Ok(connection);
        }
        if let Some(error) = session_error(&connection.session) {
            return Err(error);
        }
        let note = connection
            .input_note(input)
            .unwrap_or(rdx_words::agent::input::NOT_YET_KNOWN);
        Err(DriverError::new(DriverErrorKind::NoInput, note))
    }

    fn open(&self, request: &ConnectRequest) -> Result<Connection, DriverError> {
        let target = (self.options.resolve)(&request.host)
            .map_err(|message| DriverError::new(DriverErrorKind::Invalid, message))?;
        let clipboard = Arc::new(MemoryClipboard::default());
        let services = AgentServices::new(
            Arc::clone(&clipboard),
            self.options.pairing_store_root.clone(),
        )
        .map_err(|message| DriverError::new(DriverErrorKind::Unavailable, message))?;
        let options = start_options(request);
        let events = Arc::new(Events::default());
        // Native screenshots are the headless agent's alone: the app never asks the host for them.
        let extras = StartExtras { stills: true };
        let session = ViewerSession::start_with_extras(
            target,
            options,
            extras,
            Arc::new(services),
            events.clone(),
        )
        .map_err(|error| DriverError::new(DriverErrorKind::Invalid, error.to_string()))?;
        // The agent's keys are the usages it means: `cmd` is the host's Command, also from a
        // viewer that is no Mac.
        session.set_modifier_swap(false);
        // Held by the core until the host grants `viewport`, and sent to no other host.
        session.viewport(request.width, request.height);
        let sink = FrameSink::new()
            .map_err(|message| DriverError::new(DriverErrorKind::Failed, message))?;
        let port = retain_session(&session);
        let connection = Connection {
            session,
            events,
            clipboard,
            sink,
            port: port as usize,
        };
        let c_sink = connection.sink.c_sink();
        // SAFETY: the session's own handle, and a sink that outlives its detach (`Drop`).
        if unsafe { rdx_viewer_session_attach_frame_sink(port, &c_sink) } != 0 {
            return Err(DriverError::new(
                DriverErrorKind::Failed,
                "The decoder could not be attached to the session.",
            ));
        }
        Ok(connection)
    }

    fn clipboard_action(
        connection: &Connection,
        direction: ClipboardDirection,
    ) -> Result<(), DriverError> {
        let session = &connection.session;
        if !session
            .features()
            .iter()
            .any(|feature| feature == "clipboard")
        {
            return Err(DriverError::new(
                DriverErrorKind::Unavailable,
                "The host does not share its clipboard in this session.",
            ));
        }
        let events = &connection.events;
        let before = events.read(|seen| seen.clipboard_ends);
        let ended = |seen: &events::Seen| {
            (seen.clipboard_ends > before)
                .then_some(seen.clipboard_end)
                .flatten()
                .filter(|(ended, _)| *ended == direction)
                .map(|(_, status)| status)
        };
        match direction {
            ClipboardDirection::Send => session.clipboard_send(),
            ClipboardDirection::Receive => session.clipboard_receive(),
        }
        match events.wait_for(Instant::now() + CLIPBOARD_TIMEOUT, POLL, ended) {
            Some(status) => clipboard_outcome(direction, status),
            None => {
                // The action's end is waited for here, so it is not taken for the next one's.
                session.clipboard_cancel();
                let _ = events.wait_for(Instant::now() + CLIPBOARD_CANCEL_WAIT, POLL, ended);
                Err(DriverError::new(
                    DriverErrorKind::Timeout,
                    "The clipboard action did not end in time.",
                ))
            }
        }
    }
}

impl Drop for HeadlessDriver {
    fn drop(&mut self) {
        self.disconnect();
    }
}

impl Driver for HeadlessDriver {
    fn connect(&mut self, request: ConnectRequest) -> Result<ConnectInfo, DriverError> {
        self.disconnect();
        let connection = self.open(&request)?;
        let picture = wait_until_ready(&connection)?;
        let session = &connection.session;
        let info = ConnectInfo {
            picture_width: picture.width,
            picture_height: picture.height,
            host_platform: session
                .host_platform()
                .map(|host| platform_name(host).to_owned()),
            features: session.features(),
            app: session.app_stream_id(),
        };
        self.connection = Some(connection);
        Ok(info)
    }

    fn disconnect(&mut self) {
        self.held.clear();
        self.connection = None;
    }

    fn info(&self) -> SessionInfo {
        let Some(connection) = &self.connection else {
            return SessionInfo {
                state: "disconnected".into(),
                ..SessionInfo::default()
            };
        };
        let session = &connection.session;
        let stats = session.stats();
        let input = connection.events.read(|seen| seen.input);
        SessionInfo {
            state: state_name(&session.state()).into(),
            input_state: input.map(|state| input_name(Some(state)).to_owned()),
            input_note: connection.input_note(input).map(str::to_owned),
            host_platform: session
                .host_platform()
                .map(|host| platform_name(host).to_owned()),
            features: session.features(),
            displays: self.displays().unwrap_or_default(),
            rtt_ms: stats.rtt_us.map(SessionInfo::rtt_ms_of),
            fps: stats.frames_presented_per_second.map(|fps| fps as f32),
            bitrate_kbps: stats
                .bitrate_received_bps
                .map(|bps| u32::try_from(bps / 1000).unwrap_or(u32::MAX)),
            error: connection.check_picture().err().map(|error| error.message),
            app: session.app_stream_id(),
            app_window: session.app_window().map(|window| app_window_info(&window)),
        }
    }

    fn frame(&self) -> Result<Option<Frame>, DriverError> {
        let Some(connection) = self.connection.as_ref() else {
            return Ok(None);
        };
        connection.check_picture()?;
        Ok(connection.sink.latest().map(frame_of))
    }

    fn wait_frame(&self, after_id: u64, timeout: Duration) -> Result<Option<Frame>, DriverError> {
        let Some(connection) = self.connection.as_ref() else {
            return Ok(None);
        };
        connection.check_picture()?;
        let picture = connection.sink.wait_newer(after_id, timeout);
        connection.check_picture()?;
        Ok(picture.map(frame_of))
    }

    fn pointer(&mut self, x: u16, y: u16) -> Result<(), DriverError> {
        self.live()?.session.pointer(x, y);
        Ok(())
    }

    fn button(&mut self, button: Button, is_down: bool, x: u16, y: u16) -> Result<(), DriverError> {
        self.live()?.session.button(button, is_down, x, y);
        Ok(())
    }

    fn wheel(&mut self, x: u16, y: u16, dx: i16, dy: i16) -> Result<(), DriverError> {
        self.live()?.session.wheel(x, y, dx, dy);
        Ok(())
    }

    fn key(&mut self, usage: u16, is_down: bool) -> Result<(), DriverError> {
        self.held.check(usage, is_down)?;
        let transition = if is_down {
            KeyTransition::Down
        } else {
            KeyTransition::Up
        };
        let sent = self.live().map(|live| live.session.key(usage, transition));
        self.held.settle(usage, is_down, sent.is_ok());
        sent
    }

    fn clipboard_write(&mut self, text: String) -> Result<(), DriverError> {
        let connection = self.connection()?;
        connection.clipboard.put(text);
        let sent = Self::clipboard_action(connection, ClipboardDirection::Send);
        // The text was the agent's for this one action.
        connection.clipboard.clear();
        sent
    }

    fn clipboard_read(&mut self) -> Result<String, DriverError> {
        let connection = self.connection()?;
        connection.clipboard.clear();
        Self::clipboard_action(connection, ClipboardDirection::Receive)?;
        connection.clipboard.take().ok_or_else(|| {
            DriverError::new(
                DriverErrorKind::Failed,
                "The host's clipboard text did not arrive.",
            )
        })
    }

    fn displays(&self) -> Result<Vec<DisplayInfo>, DriverError> {
        let list = self.connection()?.session.displays();
        if list.availability != DisplayAvailability::Available {
            return Err(DriverError::new(
                DriverErrorKind::Unavailable,
                DisplayError::HostUnsupported.to_string(),
            ));
        }
        Ok(list
            .displays
            .into_iter()
            .map(|display| DisplayInfo {
                id: u32::from(display.id),
                width: u32::from(display.pixel_width),
                height: u32::from(display.pixel_height),
                is_main: display.is_main,
                name: Some(display_label(display)),
            })
            .collect())
    }

    fn select_display(&mut self, id: u32) -> Result<(), DriverError> {
        let session = &self.connection()?.session;
        let id = u8::try_from(id).map_err(|_| {
            DriverError::new(
                DriverErrorKind::Invalid,
                DisplayError::UnknownDisplay.to_string(),
            )
        })?;
        session.select_display(id).map_err(display_error)?;
        wait_for_display(session, id)
    }

    fn host_platform(&self) -> Option<HostPlatformKind> {
        let host = self.connection.as_ref()?.session.host_platform()?;
        Some(match host {
            HostPlatform::Macos => HostPlatformKind::MacOs,
            HostPlatform::Windows => HostPlatformKind::Windows,
            HostPlatform::Linux => HostPlatformKind::Linux,
        })
    }

    fn rtt(&self) -> Option<Duration> {
        let rtt_us = self.connection.as_ref()?.session.stats().rtt_us?;
        Some(Duration::from_micros(u64::from(rtt_us)))
    }

    fn stills(&mut self, target: StillTarget) -> Result<Stills, DriverError> {
        self.connection()?;
        let operation = NonZeroU64::MIN.saturating_add(self.stills_asked);
        self.stills_asked += 1;
        still::take(&self.connection()?.session, operation, target)
    }

    fn input_lease(&self) -> LeaseView {
        let lease = self
            .connection
            .as_ref()
            .and_then(|connection| connection.session.input_lease());
        match lease {
            Some(lease) => LeaseView::Held {
                epoch: lease.epoch,
                token: lease.token,
            },
            None => LeaseView::NotHeld,
        }
    }
}

/// The window as the agent is told of it: no title, which can hold what the person is
/// working on.
/// What a session is started with for `request`: the agent's quality settings are never saved
/// for the host, and the display and application are the ones the request names.
fn start_options(request: &ConnectRequest) -> StartOptions {
    StartOptions {
        forget_quality: true,
        display: request.display,
        app: request.app.clone(),
        ..StartOptions::default()
    }
}

fn app_window_info(window: &AppWindow) -> AppWindowInfo {
    let (phase, reason) = match window.phase {
        AppWindowPhase::Opening => ("opening", None),
        AppWindowPhase::Shown => ("shown", None),
        AppWindowPhase::Ended { reason } => ("ended", Some(app_window_end_name(reason))),
    };
    AppWindowInfo {
        phase: phase.into(),
        reason: reason.map(str::to_owned),
        width_pt: u32::from(window.width_pt),
        height_pt: u32::from(window.height_pt),
        scale_percent: u32::from(window.scale_percent),
    }
}

fn app_window_end_name(end: AppWindowEnd) -> &'static str {
    match end {
        AppWindowEnd::WindowClosed => "window_closed",
        AppWindowEnd::AppQuit => "app_quit",
        AppWindowEnd::OpenFailed => "open_failed",
        AppWindowEnd::NoWindow => "no_window",
        AppWindowEnd::CaptureFailed => "capture_failed",
        AppWindowEnd::Other => "other",
    }
}

fn frame_of(picture: picture::Picture) -> Frame {
    Frame {
        id: picture.id,
        width: picture.width,
        height: picture.height,
        rgba: picture.rgba,
    }
}

/// Waits for a picture and for input to reach the host, or for the session to fail. A host
/// that let this device in without input is ready once it shows a picture: the agent can
/// look, and its actions are refused with the reason.
fn wait_until_ready(connection: &Connection) -> Result<picture::Picture, DriverError> {
    let session = &connection.session;
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    let ready = connection.events.wait_for(deadline, POLL, |seen| {
        if let Some(error) = session_error(session) {
            return Some(Err(error));
        }
        if let Err(error) = connection.check_picture() {
            return Some(Err(error));
        }
        let is_input_known = matches!(
            seen.input,
            Some(InputState::Controlling | InputState::ViewOnly)
        );
        let picture = connection.sink.latest().filter(|_| is_input_known)?;
        Some(Ok(picture))
    });
    ready.unwrap_or_else(|| {
        let seen = seen(session);
        Err(failure::timed_out(&seen, CONNECT_TIMEOUT.as_secs()))
    })
}

/// What the agent is told of a session that failed or is over, None while it runs.
fn session_error(session: &ViewerSession) -> Option<DriverError> {
    failure::ended(&seen(session))
}

/// What `session` says of itself, as `connect` judges it.
fn seen(session: &ViewerSession) -> failure::Seen {
    failure::Seen {
        state: session.state(),
        retrying: session.retrying(),
        unanswered: session.unanswered(),
        // The settled features are empty until the host answered the join.
        is_admitted: !session.features().is_empty(),
        told: told(session),
    }
}

/// The core's sentence for the session's state, except where it names a path, an address or
/// a command of this computer's: the agent's words leave this computer and reach the action
/// log ([`told_in_place`]).
fn told(session: &ViewerSession) -> Option<String> {
    match told_in_place(session.state()) {
        Some(told) => Some(told.to_owned()),
        None => session.told(),
    }
}

/// What the agent is told of `state` in place of the core's sentence: of a Tailscale program
/// RDX does not ask, whose sentence names its path, and of a join refused by a saved host
/// key, whose sentence names the host's address and the command that clears the key, which
/// an agent could run and so believe whatever answered next. None where the core's sentence
/// is said.
fn told_in_place(state: SessionState) -> Option<&'static str> {
    match state {
        SessionState::Failed {
            reason: FailReason::TailscaleRefused,
        } => Some(
            "RDX found a Tailscale on this computer and does not ask it; `rdx list` in a \
             terminal says why.",
        ),
        SessionState::Failed {
            reason:
                FailReason::HostKeyMismatch
                | FailReason::HostKeysUnreadable
                | FailReason::HostKeysUnprotected,
        } => Some(rdx_words::agent::HOST_KEY_REFUSED),
        _ => None,
    }
}

fn clipboard_outcome(
    direction: ClipboardDirection,
    status: ClipboardStatus,
) -> Result<(), DriverError> {
    let (kind, message) = match (status, direction) {
        (ClipboardStatus::Success, _) => return Ok(()),
        (ClipboardStatus::NoText, ClipboardDirection::Receive) => (
            DriverErrorKind::Failed,
            "The host's clipboard holds no text.",
        ),
        (ClipboardStatus::Denied | ClipboardStatus::SetupRequired, _) => (
            DriverErrorKind::Refused,
            "The host's clipboard refused the action.",
        ),
        (ClipboardStatus::TooLarge, _) => (
            DriverErrorKind::Invalid,
            "The text is larger than the 256 KiB the clipboard carries.",
        ),
        _ => (
            DriverErrorKind::Failed,
            "The clipboard action did not succeed.",
        ),
    };
    Err(DriverError::new(kind, message))
}

fn display_error(error: DisplayError) -> DriverError {
    let kind = match error {
        DisplayError::HostUnsupported => DriverErrorKind::Unavailable,
        DisplayError::NotPresenting => DriverErrorKind::Failed,
        DisplayError::UnknownDisplay | DisplayError::NotSelectable => DriverErrorKind::Invalid,
    };
    DriverError::new(kind, error.to_string())
}

/// Waits until the switch to `id` ended. The display already shown is asked for nothing,
/// so it is done at once.
fn wait_for_display(session: &ViewerSession, id: u8) -> Result<(), DriverError> {
    let deadline = Instant::now() + DISPLAY_SWITCH_TIMEOUT;
    loop {
        let list = session.displays();
        if !list.switching {
            return if list.current == Some(id) {
                Ok(())
            } else {
                Err(DriverError::new(
                    DriverErrorKind::Failed,
                    "The host did not switch to that display.",
                ))
            };
        }
        if Instant::now() >= deadline {
            return Err(DriverError::new(
                DriverErrorKind::Timeout,
                "The host did not switch displays in time.",
            ));
        }
        std::thread::sleep(POLL);
    }
}

fn session_phase(state: &SessionState) -> SessionPhase {
    match state {
        SessionState::Connecting => SessionPhase::Connecting,
        SessionState::Presenting => SessionPhase::Presenting,
        SessionState::Recovering { .. } => SessionPhase::Recovering,
        SessionState::Failed { .. } | SessionState::Ended { .. } => SessionPhase::Over,
    }
}

fn input_phase(state: InputState) -> InputPhase {
    match state {
        InputState::ViewOnly => InputPhase::ViewOnly,
        InputState::Released => InputPhase::Released,
        InputState::Controlling => InputPhase::Controlling,
        InputState::Paused => InputPhase::Paused,
    }
}

fn state_name(state: &SessionState) -> &'static str {
    match state {
        SessionState::Connecting => "connecting",
        SessionState::Presenting => "presenting",
        SessionState::Recovering { .. } => "recovering",
        SessionState::Failed { .. } => "failed",
        SessionState::Ended { .. } => "ended",
    }
}

fn input_name(state: Option<InputState>) -> &'static str {
    match state {
        None => "not yet known",
        Some(InputState::ViewOnly) => "view_only",
        Some(InputState::Released) => "released",
        Some(InputState::Controlling) => "controlling",
        Some(InputState::Paused) => "paused",
    }
}

fn platform_name(host: HostPlatform) -> &'static str {
    match host {
        HostPlatform::Macos => "macos",
        HostPlatform::Windows => "windows",
        HostPlatform::Linux => "linux",
    }
}
