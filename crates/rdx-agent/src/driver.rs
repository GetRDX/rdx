//! What the tools ask of a session. The headless driver answers it with a viewer session of
//! its own; a later driver answers it through the RDX app's window. The tools never see
//! which, so the policy, the pacing and the coordinate rules hold for both.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;

pub use rdx_input::Button;

/// Why a driver could not do what it was asked. The message is what the agent reads.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DriverError {
    pub kind: DriverErrorKind,
    pub message: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DriverErrorKind {
    /// No session is open.
    NotConnected,
    /// The host turned the session down.
    Refused,
    /// The host cannot serve what was asked, such as a session kind it does not offer.
    Unavailable,
    Timeout,
    /// The request itself was wrong.
    Invalid,
    /// Input does not reach the host now, so this packet was not sent. The message says only
    /// what keeps input from the host and what brings it back: the tools say how much of the
    /// action had gone out before.
    NoInput,
    Failed,
    /// The host took the connection or answered, and then too little reached this computer in
    /// time: it may be under heavy load, or the network losing packets. Trying again in a
    /// few seconds may work.
    Busy,
    /// The host said it is already in use.
    InUse,
    /// Nothing answered: no connection to the host was made, or it was closed before the
    /// host's answer.
    Unreachable,
    /// The network between the two computers does not carry the session's media, such as a
    /// firewall that blocks its UDP port. Trying again does not help until that changes.
    Blocked,
    /// This computer could not do its part: its own Tailscale, network connection, decoder or
    /// saved pairings.
    Local,
}

impl DriverErrorKind {
    /// The kind as a connect failure names it first, as `busy: ...`.
    pub fn word(self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::InUse => "in_use",
            Self::Unreachable => "unreachable",
            Self::Blocked => "blocked",
            Self::Refused => "refused",
            Self::Unavailable => "unavailable",
            Self::Invalid => "invalid",
            Self::NoInput => "no_input",
            Self::Local => "local",
            Self::Failed => "failed",
            Self::Timeout => "timeout",
            Self::NotConnected => "not_connected",
        }
    }
}

impl DriverError {
    pub fn new(kind: DriverErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl fmt::Display for DriverError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for DriverError {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConnectRequest {
    /// A Tailscale name or a saved LAN pairing's target, as `rdx join` takes it.
    pub host: String,
    pub display: Option<u8>,
    /// The identifier of the one application whose window alone the session shows, already
    /// settled by [`HostDirectory::app_to_open`]; None shows the desktop.
    pub app: Option<String>,
    /// The viewport the host is asked to capture at. With an application, `0 x 0` asks for
    /// the window's own size, as the core's `viewport` does; `connect` makes it only for an
    /// application named without a size.
    pub width: u16,
    pub height: u16,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct ConnectInfo {
    pub picture_width: u32,
    pub picture_height: u32,
    pub host_platform: Option<String>,
    pub features: Vec<String>,
    /// The application whose window the session shows; none for the desktop.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct SessionInfo {
    pub state: String,
    pub input_state: Option<String>,
    pub host_platform: Option<String>,
    pub features: Vec<String>,
    pub displays: Vec<DisplayInfo>,
    pub rtt_ms: Option<u32>,
    pub fps: Option<f32>,
    pub bitrate_kbps: Option<u32>,
    /// What keeps the open session from being used, such as a decoder that stopped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// What keeps input from the host and what brings it back: whenever `input_state` is not
    /// `controlling`, and for a session that failed or ended whatever it says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_note: Option<String>,
    /// The application whose window the session shows; none for the desktop.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    /// Where that window stands, as the host last described it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_window: Option<AppWindowInfo>,
}

/// An application's window as the host described it. The window's title is left out: it can
/// hold what the person is working on, and an agent's results may reach logs.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct AppWindowInfo {
    /// `opening`, `shown` or `ended`.
    pub phase: String,
    /// Why the window ended, only then: `window_closed`, `app_quit`, `open_failed`,
    /// `no_window`, `capture_failed` or `other`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The window's size in points and its backing pixels per point in hundredths (0 when
    /// unknown): the picture is the window in pixels.
    pub width_pt: u32,
    pub height_pt: u32,
    pub scale_percent: u32,
}

impl SessionInfo {
    /// A round trip of `rtt_us` in whole milliseconds, to the nearest: one under a
    /// millisecond, as a wired path has, is 1, since 0 would read as none.
    pub fn rtt_ms_of(rtt_us: u32) -> u32 {
        (rtt_us / 1000 + u32::from(rtt_us % 1000 >= 500)).max(1)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct DisplayInfo {
    pub id: u32,
    pub width: u32,
    pub height: u32,
    pub is_main: bool,
    pub name: Option<String>,
}

/// A decoded picture: `rgba` holds `width * height` pixels of four bytes, row by row.
#[derive(Clone, Debug, PartialEq)]
pub struct Frame {
    /// Grows with every new picture, so a caller can wait for one newer than it has seen.
    pub id: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: Arc<Vec<u8>>,
}

/// The input lease a session holds, as far as its driver can tell.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LeaseView {
    /// The driver cannot tell: input is answered as sent, unconfirmed.
    Unknown,
    /// No lease is held: nothing sent now reaches the host.
    NotHeld,
    /// The host's lease `epoch` and the token of its newest grant, which rises with each
    /// renewal; a new epoch means the host ended the lease and began another.
    Held { epoch: u64, token: u64 },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostPlatformKind {
    MacOs,
    Windows,
    Linux,
}

/// What a native screenshot is of.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StillTarget {
    /// The application window the session shows.
    App,
    /// One display of the session's list: its id, or None for the display shown now.
    Display(Option<u32>),
    /// Every display of the session's list.
    AllDisplays,
}

/// One native screenshot as the host took it: lossless PNG bytes at the target's own pixels.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Still {
    /// The display it shows, None for an application's window.
    pub display: Option<u32>,
    /// The picture's size in pixels, as the PNG's header declares it.
    pub width: u32,
    pub height: u32,
    pub png: Vec<u8>,
}

/// What [`Driver::stills`] hands back.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Stills {
    pub images: Vec<Still>,
    /// From the request to the last byte.
    pub elapsed: Duration,
}

/// What a driver whose host did not offer native screenshots says to `native_screenshot`.
pub(crate) const NO_NATIVE_STILLS: &str =
    "The host did not offer native screenshots in this session: use screenshot.";

/// A session the tools drive. Positions are the wire's: 0 to 65535 across the picture.
/// Keys are HID usages of the keyboard page.
pub trait Driver: Send {
    fn connect(&mut self, request: ConnectRequest) -> Result<ConnectInfo, DriverError>;
    fn disconnect(&mut self);
    fn info(&self) -> SessionInfo;
    /// The newest decoded picture, None before the first. An error once the pictures no longer
    /// follow the host's screen, so a frozen picture is never taken for a still screen.
    fn frame(&self) -> Result<Option<Frame>, DriverError>;
    /// The first picture newer than `after_id`, or None when none came within `timeout`.
    fn wait_frame(&self, after_id: u64, timeout: Duration) -> Result<Option<Frame>, DriverError>;
    fn pointer(&mut self, x: u16, y: u16) -> Result<(), DriverError>;
    fn button(&mut self, button: Button, is_down: bool, x: u16, y: u16) -> Result<(), DriverError>;
    fn wheel(&mut self, x: u16, y: u16, dx: i16, dy: i16) -> Result<(), DriverError>;
    fn key(&mut self, usage: u16, is_down: bool) -> Result<(), DriverError>;
    fn clipboard_write(&mut self, text: String) -> Result<(), DriverError>;
    fn clipboard_read(&mut self) -> Result<String, DriverError>;
    fn displays(&self) -> Result<Vec<DisplayInfo>, DriverError>;
    fn select_display(&mut self, id: u32) -> Result<(), DriverError>;
    /// Which paste chord the host takes.
    fn host_platform(&self) -> Option<HostPlatformKind>;
    /// The session's current round trip, None while it is not known. Input is paced by it.
    fn rtt(&self) -> Option<Duration>;
    /// The host's own pixels of `target` as lossless PNGs, waiting for the last byte. A driver
    /// whose host cannot take them says so, as the default does.
    fn stills(&mut self, _target: StillTarget) -> Result<Stills, DriverError> {
        Err(DriverError::new(
            DriverErrorKind::Unavailable,
            NO_NATIVE_STILLS,
        ))
    }

    /// The input lease held now, by which an input action confirms that the host went on
    /// taking input after it. A driver that cannot tell keeps the default.
    fn input_lease(&self) -> LeaseView {
        LeaseView::Unknown
    }
}

/// Which devices `list_hosts` shows: the hosts RDX knows, or every device the directory has.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum HostView {
    /// The devices known to host RDX; a count of the others tells the agent more exist.
    #[default]
    Hosts,
    /// Every device, such as a tailnet's TVs and phones that can never host RDX.
    All,
}

/// The hosts `list_hosts` shows. The CLI answers it from its own device listing, so the
/// rows are the ones `rdx list --json` prints.
pub trait HostDirectory: Send {
    /// The listing for `view`.
    fn list(&self, view: HostView) -> Result<serde_json::Value, String>;

    /// The one device `host`, as the agent wrote it, names: the row the allowlist is read
    /// against and what the session joins. Text that names no device, or more than one, is
    /// no device.
    fn device(&self, host: &str) -> Result<NamedDevice, Unnamed>;

    /// The applications the device joined at `join` can show alone, as `list_apps` answers:
    /// `{"apps": [{"id", "name", "running"}], "has_more": bool}`. `join` is what
    /// [`Self::device`] gave for a device the allowlist allows.
    fn apps(&self, _join: &str) -> Result<serde_json::Value, String> {
        Err(NO_APP_WINDOWS.into())
    }

    /// The identifier `connect` names to the device joined at `join` for what the agent
    /// typed: an identifier, or a name the host lists. Asked only once the allowlist let the
    /// device be joined.
    fn app_to_open(&self, _join: &str, _typed: &str) -> Result<String, String> {
        Err(NO_APP_WINDOWS.into())
    }
}

/// What a directory that cannot open an application's window says to `connect` and
/// `list_apps`.
const NO_APP_WINDOWS: &str = "This server opens no single application's window.";

/// The one device a host the agent named is, as `connect` joins it.
#[derive(Clone, Debug, PartialEq)]
pub struct NamedDevice {
    /// Its row as `list_hosts` shows it: what the allowlist is read against.
    pub row: serde_json::Value,
    /// What the session joins: names this device and no other.
    pub join: String,
}

/// Why a host the agent named is not one device.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Unnamed {
    /// No device `list_hosts` shows is named so.
    NoDevice,
    /// The text names more than one device.
    Ambiguous,
    /// It could not be looked up, or is not taken, for the reason this sentence gives.
    Refused(String),
}
