//! What a development terminal (`rdx mcp --headed`) asks of a window the app's owner opened,
//! and what it is answered (`docs/superpowers/specs/2026-10-17-agent-mcp-design.md`, "Headed
//! mode"). Only a build with the `agent-mcp` feature reads or writes these words; any other
//! refuses each of them as it refuses every frame it cannot read ([`agent_words`]), and an
//! owner then closes that one terminal. The owner wire's number stays 2.
//!
//! The types are in every build, so that a crate matching the wire's messages compiles the
//! same whichever crates turned the feature on: a feature that added cases to them would
//! break every crate in the build that matches them without it.
//!
//! A terminal names no agent: the owner gives each terminal connection that asks one name of
//! its own ([`AgentId`]), and every request it relays to the app is that agent's. The app
//! decides which window an agent drives, at most one agent per window, and whether the owner
//! of the window paused it.

use super::invalid;
use crate::client_owner::types::hex_id;
use serde::{Deserialize, Serialize};
use std::{fmt, io, sync::Arc};

/// The most a text may take on the wire, as JSON with its escapes, so that any reply that
/// carries one fits a terminal frame of 16 KiB with room for the rest of the frame.
pub const MAX_AGENT_TEXT: usize = 12 * 1024;
/// The most windows an answer lists, and the most displays.
pub const MAX_AGENT_WINDOWS: usize = 16;
pub const MAX_AGENT_DISPLAYS: usize = 16;
/// The most a window's target may take: a Tailscale name or address, or a LAN route.
pub const MAX_AGENT_TARGET: usize = 256;
/// The most features an answer names, and the most bytes one name takes.
pub const MAX_AGENT_FEATURES: usize = 16;
pub const MAX_AGENT_FEATURE: usize = 32;
/// The most pixels a screenshot has on a side.
pub const MAX_AGENT_SIDE: u32 = 8192;
/// The most bytes of a screenshot's planes one chunk frame carries: a terminal frame less its
/// tag, its protocol and the chunk's number.
pub const MAX_AGENT_CHUNK: usize = super::MAX_TERMINAL_FRAME - 2 - 4;

/// One agent: a terminal connection that asked for one, named by the owner and never by the
/// terminal. It lasts as long as that connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AgentId([u8; 16]);

impl AgentId {
    pub fn new() -> io::Result<Self> {
        let mut bytes = [0; 16];
        getrandom::getrandom(&mut bytes).map_err(|_| invalid())?;
        Ok(Self(bytes))
    }

    pub fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }
}

impl Serialize for AgentId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        hex_id::serialize(&self.0, serializer)
    }
}

impl<'de> Deserialize<'de> for AgentId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        hex_id::deserialize(deserializer).map(Self)
    }
}

/// One request the owner relayed to the app, answered once by the reply that names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AgentCall(pub u64);

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AgentRequest {
    /// The windows that show a session the owner opened.
    Windows {},
    /// Drive `window` from now on. One agent per window, one window per agent.
    Attach {
        window: u64,
    },
    Input {
        input: AgentInput,
    },
    /// Gives the host `text` as its clipboard, without this computer's clipboard.
    ClipboardWrite {
        text: String,
    },
    /// The host's clipboard text, without this computer's clipboard.
    ClipboardRead {},
    Displays {},
    SelectDisplay {
        id: u8,
    },
    Info {},
    Detach {},
    /// The next picture the window presents, as NV12 planes after the reply's header
    /// ([`AgentScreenshot`]).
    Screenshot {},
}

impl fmt::Debug for AgentRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Windows {} => f.debug_struct("Windows").finish(),
            Self::Attach { window } => f.debug_struct("Attach").field("window", window).finish(),
            Self::Input { input } => f.debug_struct("Input").field("input", input).finish(),
            Self::ClipboardWrite { text: _ } => f
                .debug_struct("ClipboardWrite")
                .field("text", &"<redacted>")
                .finish(),
            Self::ClipboardRead {} => f.debug_struct("ClipboardRead").finish(),
            Self::Displays {} => f.debug_struct("Displays").finish(),
            Self::SelectDisplay { id } => f.debug_struct("SelectDisplay").field("id", id).finish(),
            Self::Info {} => f.debug_struct("Info").finish(),
            Self::Detach {} => f.debug_struct("Detach").finish(),
            Self::Screenshot {} => f.debug_struct("Screenshot").finish(),
        }
    }
}

/// Input in the wire's terms: a key by its HID usage, a point from 0 to 65535 across the
/// window's picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AgentInput {
    Key {
        usage: u16,
        down: bool,
    },
    Pointer {
        x: u16,
        y: u16,
    },
    Button {
        button: AgentButton,
        down: bool,
        x: u16,
        y: u16,
    },
    Wheel {
        x: u16,
        y: u16,
        dx: i16,
        dy: i16,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentButton {
    Primary,
    Secondary,
    Middle,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AgentReply {
    Windows {
        windows: Vec<AgentWindow>,
    },
    Attached {
        window: u64,
    },
    /// The request was carried out: input was handed to the session, a text reached the
    /// host's clipboard, a display was asked for, the agent was detached.
    Done {},
    Clipboard {
        text: String,
    },
    Displays {
        displays: AgentDisplays,
    },
    Info {
        info: AgentInfo,
    },
    /// A picture of the window: the binary chunk frames of its planes follow this event, and
    /// nothing comes between them on the terminal.
    Screenshot {
        screenshot: AgentScreenshot,
    },
    Refused {
        reason: AgentRefusal,
    },
}

impl fmt::Debug for AgentReply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Windows { windows } => {
                f.debug_struct("Windows").field("windows", windows).finish()
            }
            Self::Attached { window } => {
                f.debug_struct("Attached").field("window", window).finish()
            }
            Self::Done {} => f.debug_struct("Done").finish(),
            Self::Clipboard { text: _ } => f
                .debug_struct("Clipboard")
                .field("text", &"<redacted>")
                .finish(),
            Self::Displays { displays } => f
                .debug_struct("Displays")
                .field("displays", displays)
                .finish(),
            Self::Info { info } => f.debug_struct("Info").field("info", info).finish(),
            Self::Screenshot { screenshot } => f
                .debug_struct("Screenshot")
                .field("screenshot", screenshot)
                .finish(),
            Self::Refused { reason } => f.debug_struct("Refused").field("reason", reason).finish(),
        }
    }
}

/// What a screenshot is and how many chunk frames ([`super::TerminalEvent::AgentChunk`])
/// follow it, numbered from 0. The planes are NV12 and packed: `height` rows of `width` luma
/// bytes, then `(height + 1) / 2` rows of `(width + 1) / 2` Cb and Cr pairs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentScreenshot {
    /// The presenter's number of the picture, which rises with each one it presents.
    pub frame_id: u64,
    pub width: u32,
    pub height: u32,
    pub matrix: AgentMatrix,
    /// Luma from 0 to 255 rather than 16 to 235.
    pub full_range: bool,
    pub chunks: u32,
}

/// The Y'CbCr matrix of the picture, as the presenters number it from 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentMatrix {
    Bt601,
    Bt709,
    Bt2020,
    Smpte240,
}

impl AgentMatrix {
    /// The presenters' `RDX_PRESENTER_MATRIX_*` number; None for one this build does not know.
    pub fn from_code(code: u32) -> Option<Self> {
        match code {
            0 => Some(Self::Bt601),
            1 => Some(Self::Bt709),
            2 => Some(Self::Bt2020),
            3 => Some(Self::Smpte240),
            _ => None,
        }
    }
}

impl AgentScreenshot {
    /// The header of a picture of `width` by `height`, or None for a size no screenshot has.
    pub fn new(
        frame_id: u64,
        width: u32,
        height: u32,
        matrix: AgentMatrix,
        full_range: bool,
    ) -> Option<Self> {
        let mut screenshot = Self {
            frame_id,
            width,
            height,
            matrix,
            full_range,
            chunks: 0,
        };
        if !screenshot.has_size() {
            return None;
        }
        let planes_len = screenshot.checked_planes_len()?;
        screenshot.chunks = u32::try_from(planes_len.div_ceil(MAX_AGENT_CHUNK)).ok()?;
        Some(screenshot)
    }

    fn checked_planes_len(&self) -> Option<usize> {
        let width = usize::try_from(self.width).ok()?;
        let height = usize::try_from(self.height).ok()?;
        let y = width.checked_mul(height)?;
        let uv_rows = height.div_ceil(2);
        let uv_cols = width.div_ceil(2);
        let uv = uv_rows.checked_mul(uv_cols)?.checked_mul(2)?;
        y.checked_add(uv)
    }

    /// How many bytes its planes take.
    pub fn planes_len(&self) -> usize {
        self.checked_planes_len().unwrap_or(usize::MAX)
    }

    fn has_size(&self) -> bool {
        let sides = 1..=MAX_AGENT_SIDE;
        sides.contains(&self.width) && sides.contains(&self.height)
    }

    pub fn validate(&self) -> io::Result<()> {
        if !self.has_size() {
            return Err(invalid());
        }
        let Some(planes_len) = self.checked_planes_len() else {
            return Err(invalid());
        };
        let chunks = planes_len.div_ceil(MAX_AGENT_CHUNK);
        if self.chunks as usize == chunks {
            Ok(())
        } else {
            Err(invalid())
        }
    }
}

/// A screenshot's planes on their way from the app to its owner in the same process, which
/// never serializes them. Cloning shares them.
#[derive(Clone, PartialEq, Eq)]
pub struct AgentPlanes(Arc<[u8]>);

impl AgentPlanes {
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl From<Vec<u8>> for AgentPlanes {
    fn from(bytes: Vec<u8>) -> Self {
        Self(bytes.into())
    }
}

impl fmt::Debug for AgentPlanes {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "AgentPlanes({} bytes)", self.0.len())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentWindow {
    pub window: u64,
    /// What the window was joined at, as the owner was asked: a Tailscale name or address,
    /// or a LAN route. None where the owner did not say.
    pub target: Option<String>,
    pub state: AgentSessionState,
    /// An agent drives the window.
    pub has_agent: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentSessionState {
    Connecting,
    Presenting,
    Recovering,
    Failed,
    Ended,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentInputState {
    /// The host lets this device look and not act.
    ViewOnly,
    /// The window does not hold input: its owner's focus is elsewhere.
    Released,
    Controlling,
    /// The window holds input and no grant is held.
    Paused,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentInfo {
    pub window: u64,
    pub state: AgentSessionState,
    /// None until the session said.
    pub input: Option<AgentInputState>,
    /// The window's owner took over: input is refused until they resume the agent.
    pub paused_by_owner: bool,
    pub stats: AgentStats,
    /// The host's platform, as the window's session has it: None until the host said. An
    /// answer without it is an older app's.
    #[serde(default)]
    pub host_platform: Option<AgentHostPlatform>,
    /// The features the host answered at admission, as the window's session names them;
    /// empty until it answered.
    #[serde(default)]
    pub features: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentHostPlatform {
    Macos,
    Windows,
    Linux,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentStats {
    pub rtt_us: Option<u32>,
    pub frames_presented_per_second: Option<f64>,
    pub bitrate_received_bps: Option<u64>,
    pub encoded_width: Option<u32>,
    pub encoded_height: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentDisplays {
    /// The host offers a choice of displays. False also while it has not answered.
    pub available: bool,
    pub current: Option<u8>,
    pub switching: bool,
    pub displays: Vec<AgentDisplay>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentDisplay {
    pub id: u8,
    pub is_main: bool,
    pub is_selectable: bool,
    pub pixel_width: u16,
    pub pixel_height: u16,
}

/// Why the app did not do what an agent asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRefusal {
    /// No window of that number shows a session, or the agent's window closed.
    NoSuchWindow,
    /// Another agent drives that window.
    WindowTaken,
    /// This agent drives a window already: it detaches first.
    AlreadyAttached,
    NotAttached,
    /// The window's owner used it: input waits until they resume the agent.
    PausedByOwner,
    /// The session is not presenting, so nothing would reach the host.
    NotPresenting,
    /// The window does not hold input, or the host gives none: nothing would reach the host.
    NoInput,
    /// The session offers no clipboard.
    NoClipboard,
    /// A clipboard action is under way in the window.
    ClipboardBusy,
    /// The host's clipboard holds no text.
    NoText,
    /// The text does not fit an answer.
    TooLarge,
    /// The clipboard action did not end in time.
    TimedOut,
    /// The clipboard action ended without success.
    ClipboardFailed,
    /// The host offers no choice of displays.
    HostUnsupported,
    UnknownDisplay,
    NotSelectable,
    /// A screenshot of this agent's is under way.
    ScreenshotBusy,
    /// The window presented no picture in time, or its shell cannot grab one.
    NoPicture,
    /// The window's owner pressed Stop: no agent drives the window for the rest of its
    /// session, the attempts that recover it included.
    StoppedByOwner,
}

/// Refuses an agent's word in a build without the `agent-mcp` feature, on every stream and in
/// both directions.
pub(super) fn agent_words() -> io::Result<()> {
    if cfg!(feature = "agent-mcp") {
        Ok(())
    } else {
        Err(invalid())
    }
}

/// Whether `name` is a feature an agent's info may name: 1 to [`MAX_AGENT_FEATURE`] bytes
/// of lowercase ASCII letters, digits, `_` and `-`.
pub fn agent_feature(name: &str) -> bool {
    (1..=MAX_AGENT_FEATURE).contains(&name.len())
        && name
            .bytes()
            .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
}

/// Whether `text` fits where a request or a reply carries one.
pub fn agent_text_fits(text: &str) -> bool {
    let mut counted = crate::Counted(0);
    serde_json::to_writer(&mut counted, text).is_ok() && counted.0 <= MAX_AGENT_TEXT
}

fn fits(text: &str) -> io::Result<()> {
    if agent_text_fits(text) {
        Ok(())
    } else {
        Err(invalid())
    }
}

impl AgentRequest {
    pub fn validate(&self) -> io::Result<()> {
        match self {
            Self::Attach { window } if *window == 0 => Err(invalid()),
            Self::SelectDisplay { id } if *id == 0 => Err(invalid()),
            Self::ClipboardWrite { text } => fits(text),
            _ => Ok(()),
        }
    }
}

impl AgentReply {
    pub fn validate(&self) -> io::Result<()> {
        match self {
            Self::Attached { window } if *window == 0 => Err(invalid()),
            Self::Windows { windows } => {
                if windows.len() > MAX_AGENT_WINDOWS {
                    return Err(invalid());
                }
                for window in windows {
                    if window.window == 0 {
                        return Err(invalid());
                    }
                    if let Some(target) = &window.target {
                        agent_target(target)?;
                    }
                }
                Ok(())
            }
            Self::Clipboard { text } => fits(text),
            Self::Info { info } => {
                let features = &info.features;
                let is_named = features.iter().all(|name| agent_feature(name));
                let valid_fps = info
                    .stats
                    .frames_presented_per_second
                    .is_none_or(|fps| fps.is_finite() && fps >= 0.0);
                if info.window != 0 && valid_fps && features.len() <= MAX_AGENT_FEATURES && is_named
                {
                    Ok(())
                } else {
                    Err(invalid())
                }
            }
            Self::Screenshot { screenshot } => screenshot.validate(),
            Self::Displays { displays } => {
                let valid = displays.displays.len() <= MAX_AGENT_DISPLAYS
                    && displays.current != Some(0)
                    && displays.displays.iter().all(|display| display.id != 0);
                if valid {
                    Ok(())
                } else {
                    Err(invalid())
                }
            }
            _ => Ok(()),
        }
    }
}

/// A window's target: printable, and short enough for a list of all of them.
pub fn agent_target(target: &str) -> io::Result<()> {
    if target.is_empty() || target.len() > MAX_AGENT_TARGET || target.contains(char::is_control) {
        Err(invalid())
    } else {
        Ok(())
    }
}

pub(super) fn agent_call(call: AgentCall) -> io::Result<()> {
    if call.0 == 0 {
        Err(invalid())
    } else {
        Ok(())
    }
}
