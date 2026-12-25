//! The tools that open, describe and close a session, and its clipboard.

use serde::Deserialize;
use serde_json::{json, Value};

use super::{ToolOutput, ToolResult, Tools};
use crate::driver::{ConnectRequest, DriverError, DriverErrorKind, HostView};

/// The viewport asked for when the agent names none: big enough to read, small enough that
/// a screenshot needs little downscaling.
const DEFAULT_WIDTH: u16 = 1280;
const DEFAULT_HEIGHT: u16 = 800;
const VIEWPORT_RANGE: std::ops::RangeInclusive<u16> = 64..=8192;
pub(super) const MAX_HOST_CHARS: usize = 255;
/// What the session's clipboard carries at most.
pub(super) const MAX_CLIPBOARD_BYTES: usize = 256 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ListHostsArgs {
    #[serde(default)]
    all: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ConnectArgs {
    host: String,
    display: Option<u8>,
    width: Option<u16>,
    height: Option<u16>,
    app: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DisplayArgs {
    id: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ClipboardArgs {
    text: String,
}

impl Tools {
    pub(super) fn list_hosts(&mut self, args: ListHostsArgs) -> ToolResult {
        let view = if args.all {
            HostView::All
        } else {
            HostView::Hosts
        };
        let mut listing = self.hosts.list(view)?;
        self.policy.mark_allowed(&mut listing);
        Ok(ToolOutput::json(&listing))
    }

    pub(super) fn connect(&mut self, args: ConnectArgs) -> ToolResult {
        let host = args.host.trim().to_owned();
        if host.is_empty() || host.chars().count() > MAX_HOST_CHARS {
            return Err(
                "host is a paired LAN host's row id, or a name or join target, from list_hosts"
                    .into(),
            );
        }
        let join = self.policy.admit(&host, self.hosts.as_ref())?;
        let typed = Self::typed_app(args.app.as_deref(), args.display)?;
        let width = args.width.unwrap_or(DEFAULT_WIDTH);
        let height = args.height.unwrap_or(DEFAULT_HEIGHT);
        if !VIEWPORT_RANGE.contains(&width) || !VIEWPORT_RANGE.contains(&height) {
            return Err(format!(
                "width and height are from {} to {} pixels",
                VIEWPORT_RANGE.start(),
                VIEWPORT_RANGE.end()
            ));
        }
        let app = self.app_to_open(&join, typed)?;
        // An application named without a size is asked for at its window's own: 0 by 0.
        let is_native = app.is_some() && args.width.is_none() && args.height.is_none();
        let (width, height) = if is_native { (0, 0) } else { (width, height) };
        // A new session shows a new picture: coordinates of an old screenshot mean nothing.
        self.seen = None;
        let request = ConnectRequest {
            host: join,
            display: args.display,
            app,
            width,
            height,
        };
        let info = self.driver.connect(request).map_err(connect_failure)?;
        let mut answer = serde_json::to_value(&info).map_err(|e| e.to_string())?;
        answer["ready"] = Value::Bool(true);
        Ok(ToolOutput::json(&answer))
    }

    pub(super) fn session_info(&mut self) -> ToolOutput {
        match serde_json::to_value(self.driver.info()) {
            Ok(info) => ToolOutput::json(&info),
            Err(error) => ToolOutput::error(error.to_string()),
        }
    }

    pub(super) fn disconnect(&mut self) -> ToolOutput {
        self.driver.disconnect();
        self.seen = None;
        ToolOutput::json(&json!({"closed": true}))
    }

    pub(super) fn list_displays(&mut self) -> ToolResult {
        let displays = self.driver.displays().map_err(|e| e.message)?;
        let listed = serde_json::to_value(displays).map_err(|e| e.to_string())?;
        Ok(ToolOutput::json(&json!({ "displays": listed })))
    }

    pub(super) fn select_display(&mut self, args: DisplayArgs) -> ToolResult {
        self.driver.select_display(args.id).map_err(|e| e.message)?;
        self.seen = None;
        Ok(ToolOutput::json(&json!({"done": true})))
    }

    pub(super) fn clipboard_write(&mut self, args: ClipboardArgs) -> ToolResult {
        check_clipboard_size(&args.text)?;
        self.driver
            .clipboard_write(args.text)
            .map_err(|e| e.message)?;
        Ok(ToolOutput::json(&json!({"sent": true})))
    }

    pub(super) fn clipboard_read(&mut self) -> ToolResult {
        let text = self.driver.clipboard_read().map_err(|e| e.message)?;
        Ok(ToolOutput::text(text))
    }
}

/// What the agent is told of a connect whose session could not be made: its kind's word
/// first, then what the driver said, and for the kinds an agent could otherwise retry wrongly
/// what to do about it.
fn connect_failure(error: DriverError) -> String {
    use rdx_words::agent::connect as words;
    let advice = match error.kind {
        DriverErrorKind::Busy => Some(words::BUSY),
        DriverErrorKind::InUse => Some(words::IN_USE),
        DriverErrorKind::Unreachable => Some(words::UNREACHABLE),
        DriverErrorKind::Blocked => Some(words::BLOCKED),
        DriverErrorKind::Refused
        | DriverErrorKind::Unavailable
        | DriverErrorKind::Invalid
        | DriverErrorKind::NoInput
        | DriverErrorKind::Local
        | DriverErrorKind::Failed
        | DriverErrorKind::Timeout
        | DriverErrorKind::NotConnected => None,
    };
    let said = format!("{}: {}", error.kind.word(), error.message);
    match advice {
        Some(advice) => format!("{said} {advice}"),
        None => said,
    }
}

/// The message names the size only: it reaches the action log, which never holds the text.
pub(super) fn check_clipboard_size(text: &str) -> Result<(), String> {
    if text.len() > MAX_CLIPBOARD_BYTES {
        return Err(format!(
            "The text is {} bytes; the clipboard carries at most {MAX_CLIPBOARD_BYTES}.",
            text.len()
        ));
    }
    Ok(())
}
