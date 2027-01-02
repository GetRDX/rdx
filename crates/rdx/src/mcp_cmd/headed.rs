//! `rdx mcp --headed`: the agent drives a window the RDX app already has open, so the owner
//! watches it work and can take over (`docs/superpowers/specs/2026-10-17-agent-mcp-design.md`,
//! "Headed mode"). It reaches the app's owner as `rdx join` does, on the owner socket with the
//! same checks of who serves it, and asks through one terminal connection with the owner
//! wire's agent requests. Nothing new reaches a host: the window's own session, its lease and
//! its host's grants carry the agent's input.
//!
//! The tools in front of the driver keep the allowlist, the log and the pacing: while the
//! allowlist is missing or unreadable the app is asked nothing, and a host is admitted as the
//! default mode admits it, by the row of the one device the agent's text names, before a
//! window that shows that device is attached. The driver keeps the
//! release chord unsent and the terminal alive, and detaches the window when it disconnects,
//! when the agent's input ends and when it is dropped.

mod channel;

#[cfg(all(test, target_os = "macos"))]
mod tests;

use std::cell::Cell;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rdx_agent::nv12::{self, Matrix, Nv12};
use rdx_agent::{
    input_note, Button, ConnectInfo, ConnectRequest, DisplayInfo, Driver, DriverError,
    DriverErrorKind, Frame, HeldKeys, HostDirectory, HostPlatformKind, HostView, InputPhase,
    NamedDevice, SessionInfo, SessionPhase, StillTarget, Stills, Unnamed,
};
use rdx_control::client_owner::wire::{
    agent_text_fits, AgentButton, AgentDisplays, AgentHostPlatform, AgentInfo, AgentInput,
    AgentInputState, AgentMatrix, AgentRefusal, AgentReply, AgentRequest, AgentScreenshot,
    AgentSessionState, AgentWindow,
};
use rdx_devices::discovery::{tailscale_node, tailscale_rows, Unread};
use rdx_words::agent::headed as words;
use serde_json::{json, Map, Value};

use super::serve::{mark_ambiguous_names, named};
use crate::devices::HostById;
use crate::installed_viewer::without_default_port;
use crate::owner_client::Connection;
use channel::{Channel, Link, Shot};

/// Opens a terminal connection to the viewer owner that runs now.
pub(super) type OpenOwner = Arc<dyn Fn() -> io::Result<Connection> + Send + Sync>;

/// The core gives up a display the host has not switched to in 3 s.
const DISPLAY_SWITCH_TIMEOUT: Duration = Duration::from_millis(3500);
const DISPLAY_POLL: Duration = Duration::from_millis(50);
/// How long a wait for a newer picture rests before it asks again, where the window handed
/// back the picture it gave last. Each ask itself waits in the app for the window's next one.
const PICTURE_POLL: Duration = Duration::from_millis(50);

/// The owner of this computer's account, reached where it serves.
pub(super) fn running_owner() -> OpenOwner {
    Arc::new(|| {
        let mut go_on = || Ok(());
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            let path = rdx_control::runtime_dir()?.join("client-owner.sock");
            Connection::running(&path, &mut go_on)
        }
        #[cfg(target_os = "windows")]
        {
            Connection::running(&mut go_on)
        }
    })
}

pub(super) struct HeadedDriver {
    open: OpenOwner,
    link: Option<Link>,
    held: HeldKeys,
    /// The driver's number of the last picture, 0 before the first. A window's numbers start
    /// over with each presenter it makes, so the agent is given numbers that grow with every
    /// new picture instead, across connections too.
    picture_number: Cell<u64>,
    /// The window's number of the last picture on this connection: the same number again is
    /// the same picture, and any other is a new one, lower too, since a recovery's presenter
    /// numbers from the start. A new connection forgets it.
    last_frame_id: Cell<Option<u64>>,
}

impl HeadedDriver {
    pub(super) fn new(open: OpenOwner) -> Self {
        Self {
            open,
            link: None,
            held: HeldKeys::default(),
            picture_number: Cell::new(0),
            last_frame_id: Cell::new(None),
        }
    }

    fn ask(&self, request: AgentRequest) -> Result<AgentReply, DriverError> {
        self.link
            .as_ref()
            .ok_or_else(not_attached)?
            .channel()
            .ask(request)
    }

    /// Carries out `request`, which the app answers with done or a refusal.
    fn done(&self, request: AgentRequest) -> Result<(), DriverError> {
        match self.ask(request)? {
            AgentReply::Done {} => Ok(()),
            other => Err(unanswered(other)),
        }
    }

    fn input(&self, input: AgentInput) -> Result<(), DriverError> {
        self.done(AgentRequest::Input { input })
    }

    fn window_info(&self) -> Result<AgentInfo, DriverError> {
        match self.ask(AgentRequest::Info {})? {
            AgentReply::Info { info } => Ok(info),
            other => Err(unanswered(other)),
        }
    }

    fn display_list(&self) -> Result<AgentDisplays, DriverError> {
        match self.ask(AgentRequest::Displays {})? {
            AgentReply::Displays { displays } => Ok(displays),
            other => Err(unanswered(other)),
        }
    }

    /// The window's picture: the next it presents, or with `newer_than` the first one after
    /// that frame within `timeout`, asked again while the window hands back the last one. The
    /// window is always asked once, and an ask waits for its picture in the app, which may
    /// take a still screen's second or so past `timeout`.
    fn picture(
        &self,
        newer_than: Option<u64>,
        timeout: Duration,
    ) -> Result<Option<Frame>, DriverError> {
        let deadline = Instant::now() + timeout;
        loop {
            let frame = self.screenshot()?;
            let is_newer = match newer_than {
                Some(seen) => frame.id > seen,
                None => true,
            };
            if is_newer {
                return Ok(Some(frame));
            }
            if Instant::now() + PICTURE_POLL >= deadline {
                return Ok(None);
            }
            std::thread::sleep(PICTURE_POLL);
        }
    }

    /// One picture of the window, numbered by the driver.
    fn screenshot(&self) -> Result<Frame, DriverError> {
        let link = self.link.as_ref().ok_or_else(not_attached)?;
        let shot = link.channel().screenshot()?;
        let Shot { screenshot, planes } = shot.map_err(unanswered)?;
        let rgba = rgba(&screenshot, &planes)
            .ok_or_else(|| DriverError::new(DriverErrorKind::Failed, words::NO_PICTURE))?;
        Ok(Frame {
            id: self.numbered(screenshot.frame_id),
            width: screenshot.width,
            height: screenshot.height,
            rgba: Arc::new(rgba),
        })
    }

    /// The driver's number for the window's picture `frame_id`: the last one's again for
    /// the same picture on this connection, otherwise the next.
    fn numbered(&self, frame_id: u64) -> u64 {
        let last = self.last_frame_id.replace(Some(frame_id));
        if last != Some(frame_id) {
            self.picture_number.set(self.picture_number.get() + 1);
        }
        self.picture_number.get()
    }

    /// What `connect` does once the window is attached; a failure here detaches it again.
    fn settle(&mut self, request: &ConnectRequest) -> Result<ConnectInfo, DriverError> {
        if let Some(display) = request.display {
            self.select_display(u32::from(display))?;
        }
        let info = self.window_info()?;
        if matches!(
            info.state,
            AgentSessionState::Failed | AgentSessionState::Ended
        ) {
            return Err(DriverError::new(
                DriverErrorKind::Failed,
                words::WINDOW_CLOSED,
            ));
        }
        Ok(ConnectInfo {
            picture_width: info.stats.encoded_width.unwrap_or(0),
            picture_height: info.stats.encoded_height.unwrap_or(0),
            host_platform: info
                .host_platform
                .map(|platform| platform_name(platform).into()),
            features: info.features,
            app: None,
        })
    }
}

impl Drop for HeadedDriver {
    fn drop(&mut self) {
        self.disconnect();
    }
}

impl Driver for HeadedDriver {
    /// Attaches the app's window that shows `request.host`. The window keeps its own size,
    /// so the viewport asked for is not sent.
    fn connect(&mut self, request: ConnectRequest) -> Result<ConnectInfo, DriverError> {
        if request.app.is_some() {
            return Err(DriverError::new(
                DriverErrorKind::Unavailable,
                words::NO_APP_WINDOW,
            ));
        }
        self.disconnect();
        // The window may have made a new presenter meanwhile, which numbers from the start.
        self.last_frame_id.set(None);
        let mut channel = Channel::open(&self.open)?;
        let windows = match channel.ask(AgentRequest::Windows {})? {
            AgentReply::Windows { windows } => windows,
            other => return Err(unanswered(other)),
        };
        let window = window_for(&windows, &request.host)
            .ok_or_else(|| {
                DriverError::new(
                    DriverErrorKind::Invalid,
                    words::no_window_for(request.host.trim()),
                )
            })?
            .window;
        match channel.ask(AgentRequest::Attach { window })? {
            AgentReply::Attached { window: attached } if attached == window => {}
            other => return Err(unanswered(other)),
        }
        self.link = Some(Link::keep(channel)?);
        let settled = self.settle(&request);
        if settled.is_err() {
            self.disconnect();
        }
        settled
    }

    fn disconnect(&mut self) {
        self.held.clear();
        // Dropping the link detaches the window and closes the terminal.
        self.link = None;
    }

    fn info(&self) -> SessionInfo {
        if self.link.is_none() {
            return SessionInfo {
                state: "disconnected".into(),
                ..SessionInfo::default()
            };
        }
        let info = match self.window_info() {
            Ok(info) => info,
            Err(error) => {
                return SessionInfo {
                    state: "unknown".into(),
                    error: Some(error.message),
                    ..SessionInfo::default()
                }
            }
        };
        let stats = info.stats;
        SessionInfo {
            state: state_name(info.state).into(),
            input_state: info.input.map(|input| input_name(input).to_owned()),
            input_note: window_input_note(info.state, info.input).map(str::to_owned),
            host_platform: info
                .host_platform
                .map(|platform| platform_name(platform).into()),
            features: info.features,
            displays: self.displays().unwrap_or_default(),
            rtt_ms: stats.rtt_us.map(SessionInfo::rtt_ms_of),
            fps: stats.frames_presented_per_second.map(|fps| fps as f32),
            bitrate_kbps: stats
                .bitrate_received_bps
                .map(|bps| u32::try_from(bps / 1000).unwrap_or(u32::MAX)),
            error: info
                .paused_by_owner
                .then(|| words::PAUSED_BY_OWNER.to_owned()),
            ..SessionInfo::default()
        }
    }

    fn frame(&self) -> Result<Option<Frame>, DriverError> {
        self.link.as_ref().ok_or_else(not_attached)?;
        self.picture(None, Duration::ZERO)
    }

    fn wait_frame(&self, after_id: u64, timeout: Duration) -> Result<Option<Frame>, DriverError> {
        self.link.as_ref().ok_or_else(not_attached)?;
        self.picture(Some(after_id), timeout)
    }

    fn pointer(&mut self, x: u16, y: u16) -> Result<(), DriverError> {
        self.input(AgentInput::Pointer { x, y })
    }

    fn button(&mut self, button: Button, is_down: bool, x: u16, y: u16) -> Result<(), DriverError> {
        let button = match button {
            Button::Primary => AgentButton::Primary,
            Button::Secondary => AgentButton::Secondary,
            Button::Middle => AgentButton::Middle,
            Button::Back | Button::Forward => {
                return Err(DriverError::new(
                    DriverErrorKind::Invalid,
                    "headed agent supports primary, secondary, and middle buttons only",
                ));
            }
        };
        let down = is_down;
        self.input(AgentInput::Button { button, down, x, y })
    }

    fn wheel(&mut self, x: u16, y: u16, dx: i16, dy: i16) -> Result<(), DriverError> {
        self.input(AgentInput::Wheel { x, y, dx, dy })
    }

    fn key(&mut self, usage: u16, is_down: bool) -> Result<(), DriverError> {
        self.held.check(usage, is_down)?;
        let down = is_down;
        let sent = self.input(AgentInput::Key { usage, down });
        self.held.settle(usage, is_down, sent.is_ok());
        sent
    }

    fn clipboard_write(&mut self, text: String) -> Result<(), DriverError> {
        if !agent_text_fits(&text) {
            return Err(DriverError::new(
                DriverErrorKind::Invalid,
                words::TEXT_TOO_LARGE,
            ));
        }
        self.done(AgentRequest::ClipboardWrite { text })
    }

    fn clipboard_read(&mut self) -> Result<String, DriverError> {
        match self.ask(AgentRequest::ClipboardRead {})? {
            AgentReply::Clipboard { text } => Ok(text),
            other => Err(unanswered(other)),
        }
    }

    fn displays(&self) -> Result<Vec<DisplayInfo>, DriverError> {
        let list = self.display_list()?;
        if !list.available {
            return Err(refusal(AgentRefusal::HostUnsupported));
        }
        Ok(list
            .displays
            .into_iter()
            .map(|display| DisplayInfo {
                id: u32::from(display.id),
                width: u32::from(display.pixel_width),
                height: u32::from(display.pixel_height),
                is_main: display.is_main,
                name: None,
            })
            .collect())
    }

    /// Asks for display `id` and waits until the switch ended. The display already shown
    /// is done at once.
    fn select_display(&mut self, id: u32) -> Result<(), DriverError> {
        let id = u8::try_from(id)
            .ok()
            .filter(|id| *id != 0)
            .ok_or_else(|| refusal(AgentRefusal::UnknownDisplay))?;
        self.done(AgentRequest::SelectDisplay { id })?;
        let deadline = Instant::now() + DISPLAY_SWITCH_TIMEOUT;
        loop {
            let list = self.display_list()?;
            if !list.switching {
                if list.current == Some(id) {
                    return Ok(());
                }
                return Err(DriverError::new(
                    DriverErrorKind::Failed,
                    words::DISPLAY_NOT_SWITCHED,
                ));
            }
            if Instant::now() >= deadline {
                return Err(DriverError::new(
                    DriverErrorKind::Timeout,
                    words::DISPLAY_SWITCH_TIMED_OUT,
                ));
            }
            std::thread::sleep(DISPLAY_POLL);
        }
    }

    /// As the window's session has it from the host: a paste goes by Command+V on a Mac,
    /// and by Control+V where the window cannot say.
    fn host_platform(&self) -> Option<HostPlatformKind> {
        let platform = self.window_info().ok()?.host_platform?;
        Some(match platform {
            AgentHostPlatform::Macos => HostPlatformKind::MacOs,
            AgentHostPlatform::Windows => HostPlatformKind::Windows,
            AgentHostPlatform::Linux => HostPlatformKind::Linux,
        })
    }

    fn rtt(&self) -> Option<Duration> {
        self.link.as_ref()?.channel().rtt()
    }

    /// The app's windows take no stills: that would need owner wire commands and a handler
    /// in the app. Refused before the app is asked anything.
    fn stills(&mut self, _target: StillTarget) -> Result<Stills, DriverError> {
        Err(DriverError::new(
            DriverErrorKind::Unavailable,
            words::NO_NATIVE_SCREENSHOT,
        ))
    }

    // `input_lease` keeps the default: the app's agent wire carries no lease, so headed input
    // answers once it is handed to the window, unconfirmed.
}

/// The saved LAN pairing a host the agent typed names, as the default mode looks it up.
pub(super) type SavedHost = Box<dyn Fn(&str) -> HostById + Send>;

/// This computer's Tailscale status, read each time it is asked.
pub(super) type TailscaleStatus = Box<dyn Fn() -> Result<Vec<u8>, Unread> + Send>;

/// The windows `list_hosts` shows, asked on a terminal of their own, each as the device it
/// shows; and the device a host the agent names is, found as the default mode finds it
/// ([`named`]), from the same saved pairings and Tailscale status.
pub(super) struct HeadedHosts {
    open: OpenOwner,
    saved_host: SavedHost,
    status: TailscaleStatus,
}

impl HeadedHosts {
    pub(super) fn new(open: OpenOwner, saved_host: SavedHost, status: TailscaleStatus) -> Self {
        Self {
            open,
            saved_host,
            status,
        }
    }

    /// The rows of this computer's Tailscale machines in `status` as the list shows them; none
    /// where it cannot be read, so that no window is then any machine's.
    fn tailscale_devices(status: &[u8]) -> Vec<Value> {
        let Ok(rows) = tailscale_rows(status) else {
            return Vec::new();
        };
        rows.iter()
            .filter_map(|row| serde_json::to_value(row).ok())
            .collect()
    }

    /// The app's windows, asked on a terminal of their own.
    fn windows(&self) -> Result<Vec<AgentWindow>, String> {
        let mut channel = Channel::open(&self.open).map_err(|error| error.message)?;
        match channel.ask(AgentRequest::Windows {}) {
            Ok(AgentReply::Windows { windows }) => Ok(windows),
            Ok(other) => Err(unanswered(other).message),
            Err(error) => Err(error.message),
        }
    }
}

impl HostDirectory for HeadedHosts {
    /// Each window as the row of the device it shows ([`listed`]). This computer's Tailscale
    /// status is read once, and only where some window is not at a LAN route; the same read
    /// finds the rows whose names `connect` refuses as naming more than one host
    /// ([`mark_ambiguous_names`]), none where it cannot be read. Every row is an app window
    /// showing an RDX host, so the view changes nothing here and no row is left out.
    fn list(&self, _view: HostView) -> Result<Value, String> {
        let windows = self.windows()?;
        let is_tailscale = |window: &AgentWindow| {
            window
                .target
                .as_deref()
                .is_some_and(|target| lan_route(target).is_none())
        };
        let status = windows
            .iter()
            .any(is_tailscale)
            .then(|| (self.status)().ok())
            .flatten();
        let devices = status
            .as_deref()
            .map(Self::tailscale_devices)
            .unwrap_or_default();
        let rows: Vec<Value> = windows
            .iter()
            .map(|window| listed(window, &devices))
            .collect();
        let mut listing = json!({ "devices": rows });
        if let Some(status) = &status {
            mark_ambiguous_names(&mut listing, &*self.saved_host, status);
        }
        Ok(listing)
    }

    /// The one device `host` names, found as the default mode finds it, with the row the
    /// allowlist is read against there; it is joined at the exact target of a window that
    /// shows it ([`shows`]), one no other agent drives and that presents taken first. A
    /// device no window shows is no host here.
    fn device(&self, host: &str) -> Result<NamedDevice, Unnamed> {
        let windows = self.windows().map_err(Unnamed::Refused)?;
        let device = named(host, &*self.saved_host, || (self.status)())?;
        let window = windows
            .iter()
            .filter(|window| {
                window
                    .target
                    .as_deref()
                    .is_some_and(|target| shows(target, &device.row))
            })
            .min_by_key(|window| preference(window))
            .ok_or(Unnamed::NoDevice)?;
        let join = window.target.clone().ok_or(Unnamed::NoDevice)?;
        Ok(NamedDevice {
            row: device.row,
            join,
        })
    }

    /// The app's windows show a host's desktop, so no application is listed.
    fn apps(&self, _host: &str) -> Result<Value, String> {
        Err(words::NO_APP_WINDOW.into())
    }

    fn app_to_open(&self, _host: &str, _typed: &str) -> Result<String, String> {
        Err(words::NO_APP_WINDOW.into())
    }
}

/// A window as `list_hosts` shows it: the row of the device it shows ([`device_row`]), with
/// the window's own state, its number and whether an agent drives it. A window whose device is
/// not found (this computer's Tailscale status unread, a machine the list does not show, such
/// as this computer or a tagged one) is listed by the text it was joined at and no join
/// target, so no allowlist entry allows it.
fn listed(window: &AgentWindow, devices: &[Value]) -> Value {
    let device = window
        .target
        .as_deref()
        .and_then(|target| device_row(target, devices));
    let mut row = device.unwrap_or_else(|| json!({ "name": window.target }));
    row["status"] = state_name(window.state).into();
    row["window"] = window.window.into();
    row["has_agent"] = window.has_agent.into();
    row
}

/// The fields of a device's row that the allowlist is read against.
const IDENTITY: [&str; 5] = ["id", "name", "join_target", "addresses", "source"];

/// The device a window joined at `target` shows: at a LAN route, the host at that address and
/// port, written as [`named`] makes it for a typed route (without RDX's default port);
/// otherwise the one machine of `devices` it shows, by the fields of its row the allowlist
/// reads. None where no machine, or more than one, shows.
fn device_row(target: &str, devices: &[Value]) -> Option<Value> {
    if let Some(route) = lan_route(target) {
        let route = route.to_string();
        let address = without_default_port(&route);
        return Some(json!({ "name": address, "join_target": address }));
    }
    let mut showing = devices.iter().filter(|device| shows(target, device));
    let device = showing.next()?;
    if showing.next().is_some() {
        return None;
    }
    let identity: Map<String, Value> = IDENTITY
        .iter()
        .filter_map(|field| Some(((*field).to_owned(), device.get(*field)?.clone())))
        .collect();
    Some(Value::Object(identity))
}

/// Whether a window joined at `target` shows the device of `row`. A Tailscale machine's row is
/// shown at exactly its node id, as a window joined by name is, and at any of its addresses,
/// with or without a port, however the address is written; any other row is shown at the
/// socket address of its join target (RDX's port where it names none), unless it is a saved
/// pairing's. A row with no join target is shown in no window. Case is never folded. Both
/// `list_hosts` and `connect` ask this, so they cannot disagree.
fn shows(target: &str, row: &Value) -> bool {
    let field = |name: &str| row.get(name).and_then(Value::as_str);
    let Some(join_target) = field("join_target").filter(|target| !target.is_empty()) else {
        return false;
    };
    if field("source") != Some("tailscale") {
        // Only a saved pairing's row has an id here, and a window at its address does not say
        // which pairing it was joined by: another computer may answer there now, so no window
        // is known to show that pairing's host.
        let route = route_of(target);
        return field("id").is_none() && route.is_some() && route == route_of(join_target);
    }
    let address = target_address(target);
    let node = field("id").and_then(tailscale_node);
    let is_node = node.is_some_and(|node| !node.is_empty() && node == target);
    let mut addresses = row
        .get("addresses")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str);
    is_node || address.is_some_and(|address| addresses.any(|held| held.parse() == Ok(address)))
}

/// The IP address `text` is at: a socket address's, or a bare address, bracketed or not.
fn target_address(text: &str) -> Option<IpAddr> {
    if let Ok(socket) = text.parse::<SocketAddr>() {
        return Some(socket.ip());
    }
    let bare = text
        .strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .unwrap_or(text);
    bare.parse().ok()
}

/// The socket address `text` names: its own, or a bare address on RDX's port.
fn route_of(text: &str) -> Option<SocketAddr> {
    match text.parse::<SocketAddr>() {
        Ok(route) => Some(route),
        Err(_) => Some(SocketAddr::new(
            target_address(text)?,
            rdx_control::PUBLIC_PORT,
        )),
    }
}

/// The route of a window at a LAN route: one the default mode joins on the local network
/// (`default_resolve`, a private IPv4 address), as it does a typed one.
fn lan_route(target: &str) -> Option<SocketAddr> {
    let is_lan = matches!(
        rdx_agent::default_resolve(target),
        Ok(rdx_agent::Target::Lan { .. })
    );
    is_lan.then(|| route_of(target)).flatten()
}

/// The order windows that show one host are taken in: one no other agent drives first, then
/// one that presents.
fn preference(window: &AgentWindow) -> (bool, bool) {
    (
        window.has_agent,
        window.state != AgentSessionState::Presenting,
    )
}

/// The window joined at exactly `host`, the target admission handed the driver, both without
/// RDX's default port, taken in [`preference`] order. Case counts, so a window of another
/// host opened since admission is never the one attached.
fn window_for<'a>(windows: &'a [AgentWindow], host: &str) -> Option<&'a AgentWindow> {
    let host = without_default_port(host.trim());
    windows
        .iter()
        .filter(|window| {
            window
                .target
                .as_deref()
                .is_some_and(|target| without_default_port(target) == host)
        })
        .min_by_key(|window| preference(window))
}

/// The picture of `screenshot` as RGBA, from its `planes` as its header lays them out.
fn rgba(screenshot: &AgentScreenshot, planes: &[u8]) -> Option<Vec<u8>> {
    let width = screenshot.width as usize;
    let (y, uv) = planes.split_at_checked(width * screenshot.height as usize)?;
    let matrix = match screenshot.matrix {
        AgentMatrix::Bt601 => Matrix::Bt601,
        AgentMatrix::Bt709 => Matrix::Bt709,
        AgentMatrix::Bt2020 => Matrix::Bt2020,
        AgentMatrix::Smpte240 => Matrix::Smpte240,
    };
    nv12::to_rgba(&Nv12 {
        width: screenshot.width,
        height: screenshot.height,
        y,
        y_stride: width,
        uv,
        uv_stride: width.div_ceil(2) * 2,
        matrix,
        is_full_range: screenshot.full_range,
    })
}

fn not_attached() -> DriverError {
    DriverError::new(DriverErrorKind::NotConnected, words::NOT_ATTACHED)
}

/// The error for an answer that is not the one the request takes: a refusal, as the app
/// gave it, or an answer that does not belong.
fn unanswered(reply: AgentReply) -> DriverError {
    match reply {
        AgentReply::Refused { reason } => refusal(reason),
        _ => DriverError::new(
            DriverErrorKind::Failed,
            words::app_unreachable("it answered another request"),
        ),
    }
}

fn refusal(reason: AgentRefusal) -> DriverError {
    use DriverErrorKind::{Failed, Invalid, NotConnected, Refused, Timeout, Unavailable};
    let (kind, message) = match reason {
        AgentRefusal::NoSuchWindow => (Failed, words::WINDOW_CLOSED),
        AgentRefusal::WindowTaken => (Refused, words::WINDOW_TAKEN),
        AgentRefusal::AlreadyAttached => (Failed, words::ALREADY_ATTACHED),
        AgentRefusal::NotAttached => (NotConnected, words::NOT_ATTACHED),
        AgentRefusal::PausedByOwner => (Refused, words::PAUSED_BY_OWNER),
        AgentRefusal::NotPresenting => (Failed, words::NOT_PRESENTING),
        AgentRefusal::NoInput => (Failed, words::NO_INPUT),
        AgentRefusal::NoClipboard => (Unavailable, words::NO_CLIPBOARD),
        AgentRefusal::ClipboardBusy => (Failed, words::CLIPBOARD_BUSY),
        AgentRefusal::NoText => (Failed, words::NO_TEXT),
        AgentRefusal::TooLarge => (Invalid, words::TEXT_TOO_LARGE),
        AgentRefusal::TimedOut => (Timeout, words::CLIPBOARD_TIMED_OUT),
        AgentRefusal::ClipboardFailed => (Failed, words::CLIPBOARD_FAILED),
        AgentRefusal::HostUnsupported => (Unavailable, words::NO_DISPLAY_CHOICE),
        AgentRefusal::UnknownDisplay => (Invalid, words::UNKNOWN_DISPLAY),
        AgentRefusal::NotSelectable => (Invalid, words::NOT_SELECTABLE),
        AgentRefusal::ScreenshotBusy => (Failed, words::SCREENSHOT_BUSY),
        AgentRefusal::NoPicture => (Failed, words::NO_PICTURE),
        AgentRefusal::StoppedByOwner => (Refused, words::STOPPED_BY_OWNER),
    };
    DriverError::new(kind, message)
}

fn platform_name(platform: AgentHostPlatform) -> &'static str {
    match platform {
        AgentHostPlatform::Macos => "macos",
        AgentHostPlatform::Windows => "windows",
        AgentHostPlatform::Linux => "linux",
    }
}

/// What keeps the agent's input from the host, as the headless mode says it, except of a
/// window that does not hold input: in headed mode that is its owner's focus, not a release
/// of the agent's. The window's own display switch is not told apart.
fn window_input_note(
    state: AgentSessionState,
    input: Option<AgentInputState>,
) -> Option<&'static str> {
    let phase = match state {
        AgentSessionState::Connecting => SessionPhase::Connecting,
        AgentSessionState::Presenting => SessionPhase::Presenting,
        AgentSessionState::Recovering => SessionPhase::Recovering,
        AgentSessionState::Failed | AgentSessionState::Ended => SessionPhase::Over,
    };
    let input = input.map(|input| match input {
        AgentInputState::ViewOnly => InputPhase::ViewOnly,
        AgentInputState::Released => InputPhase::Released,
        AgentInputState::Controlling => InputPhase::Controlling,
        AgentInputState::Paused => InputPhase::Paused,
    });
    match (phase, input) {
        (SessionPhase::Over, _) => input_note(phase, input, false),
        (_, Some(InputPhase::Released)) => Some(words::NO_INPUT),
        _ => input_note(phase, input, false),
    }
}

fn state_name(state: AgentSessionState) -> &'static str {
    match state {
        AgentSessionState::Connecting => "connecting",
        AgentSessionState::Presenting => "presenting",
        AgentSessionState::Recovering => "recovering",
        AgentSessionState::Failed => "failed",
        AgentSessionState::Ended => "ended",
    }
}

fn input_name(state: AgentInputState) -> &'static str {
    match state {
        AgentInputState::ViewOnly => "view_only",
        AgentInputState::Released => "released",
        AgentInputState::Controlling => "controlling",
        AgentInputState::Paused => "paused",
    }
}
