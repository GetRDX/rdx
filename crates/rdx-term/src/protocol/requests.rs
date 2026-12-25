use serde_json::Value;

use super::fields::{required_string, Fields};
use super::limits::{MAX_CAPTURE_LINES, MAX_HISTORY_LINES, MAX_REQUEST_ID_BYTES};
use super::{ErrorCode, ProtocolError, PROTOCOL_NAME, PROTOCOL_VERSION};

/// Which split boundary `pane_resize` moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

/// `horizontal` puts panes side by side, `vertical` stacks them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Split {
    Horizontal,
    Vertical,
}

/// A preset tmux layout, or a step through them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    EvenHorizontal,
    EvenVertical,
    MainHorizontal,
    MainVertical,
    Tiled,
    Next,
    Previous,
}

/// A validated client request, one variant per request type.
///
/// Ids are exact tmux ids, epochs and subscriptions are 43 base64url characters, titles are
/// nonempty and control-free, and `cwd` is absolute with `~` already expanded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    Attach {
        request_id: String,
        accept_pane_reset_chunks: bool,
    },
    Refresh {
        request_id: String,
        server_epoch: String,
    },
    PaneSelect {
        request_id: String,
        server_epoch: String,
        pane_id: String,
        history_line_limit: Option<u32>,
    },
    PaneDeselect {
        request_id: String,
        server_epoch: String,
        pane_id: String,
        subscription_id: String,
    },
    PaneInput {
        request_id: String,
        server_epoch: String,
        pane_id: String,
        subscription_id: String,
        data: Vec<u8>,
    },
    PanePaste {
        request_id: String,
        server_epoch: String,
        pane_id: String,
        subscription_id: String,
        data: Vec<u8>,
    },
    PaneResize {
        request_id: String,
        server_epoch: String,
        pane_id: String,
        direction: Direction,
        cells: u32,
    },
    ClientResize {
        request_id: String,
        server_epoch: String,
        pane_id: String,
        subscription_id: String,
        columns: u32,
        rows: u32,
    },
    ClientResizeRelease {
        request_id: String,
        server_epoch: String,
        pane_id: String,
        subscription_id: String,
    },
    WindowResize {
        request_id: String,
        server_epoch: String,
        pane_id: String,
        columns: u32,
        rows: u32,
    },
    WorkspaceCreate {
        request_id: String,
        server_epoch: String,
        title: String,
        cwd: Option<String>,
    },
    WorkspaceRename {
        request_id: String,
        server_epoch: String,
        workspace_id: String,
        title: String,
    },
    WorkspaceClose {
        request_id: String,
        server_epoch: String,
        workspace_id: String,
    },
    TabCreate {
        request_id: String,
        server_epoch: String,
        workspace_id: String,
        title: Option<String>,
        cwd: Option<String>,
    },
    TabRename {
        request_id: String,
        server_epoch: String,
        tab_id: String,
        title: String,
    },
    TabClose {
        request_id: String,
        server_epoch: String,
        workspace_id: String,
        tab_id: String,
    },
    PaneCreate {
        request_id: String,
        server_epoch: String,
        tab_id: String,
        target_pane_id: Option<String>,
        split: Split,
        cwd: Option<String>,
        title: Option<String>,
        split_percent: Option<u32>,
    },
    PaneRename {
        request_id: String,
        server_epoch: String,
        pane_id: String,
        title: String,
    },
    PaneClose {
        request_id: String,
        server_epoch: String,
        pane_id: String,
    },
    PaneZoomToggle {
        request_id: String,
        server_epoch: String,
        pane_id: String,
    },
    TabLayout {
        request_id: String,
        server_epoch: String,
        workspace_id: String,
        tab_id: String,
        layout: Layout,
    },
    PaneSwap {
        request_id: String,
        server_epoch: String,
        source_workspace_id: String,
        source_tab_id: String,
        pane_id: String,
        target_pane_id: String,
    },
    TabSwap {
        request_id: String,
        server_epoch: String,
        workspace_id: String,
        tab_id: String,
        target_tab_id: String,
    },
    PaneMove {
        request_id: String,
        server_epoch: String,
        source_workspace_id: String,
        source_tab_id: String,
        pane_id: String,
        destination_workspace_id: String,
        destination_tab_id: String,
        target_pane_id: String,
        split: Split,
        split_percent: Option<u32>,
    },
    PaneBreak {
        request_id: String,
        server_epoch: String,
        source_workspace_id: String,
        source_tab_id: String,
        pane_id: String,
        destination_workspace_id: String,
        title: Option<String>,
    },
    TabMove {
        request_id: String,
        server_epoch: String,
        source_workspace_id: String,
        tab_id: String,
        destination_workspace_id: String,
    },
    TabLink {
        request_id: String,
        server_epoch: String,
        source_workspace_id: String,
        tab_id: String,
        destination_workspace_id: String,
    },
    PaneRespawn {
        request_id: String,
        server_epoch: String,
        pane_id: String,
        cwd: Option<String>,
        shell: Option<bool>,
    },
    PaneCloseOthers {
        request_id: String,
        server_epoch: String,
        workspace_id: String,
        tab_id: String,
        pane_id: String,
    },
    TabCloseOthers {
        request_id: String,
        server_epoch: String,
        workspace_id: String,
        tab_id: String,
    },
    WorkspaceCloseOthers {
        request_id: String,
        server_epoch: String,
        workspace_id: String,
    },
    TabSynchronize {
        request_id: String,
        server_epoch: String,
        workspace_id: String,
        tab_id: String,
        enabled: bool,
    },
    PaneCapture {
        request_id: String,
        server_epoch: String,
        pane_id: String,
        line_count: u32,
    },
    PaneNativeTitle {
        request_id: String,
        server_epoch: String,
        pane_id: String,
        title: String,
    },
}

impl Request {
    /// The request's `type` as written on the wire.
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Attach { .. } => "attach",
            Self::Refresh { .. } => "refresh",
            Self::PaneSelect { .. } => "pane_select",
            Self::PaneDeselect { .. } => "pane_deselect",
            Self::PaneInput { .. } => "pane_input",
            Self::PanePaste { .. } => "pane_paste",
            Self::PaneResize { .. } => "pane_resize",
            Self::ClientResize { .. } => "client_resize",
            Self::ClientResizeRelease { .. } => "client_resize_release",
            Self::WindowResize { .. } => "window_resize",
            Self::WorkspaceCreate { .. } => "workspace_create",
            Self::WorkspaceRename { .. } => "workspace_rename",
            Self::WorkspaceClose { .. } => "workspace_close",
            Self::TabCreate { .. } => "tab_create",
            Self::TabRename { .. } => "tab_rename",
            Self::TabClose { .. } => "tab_close",
            Self::PaneCreate { .. } => "pane_create",
            Self::PaneRename { .. } => "pane_rename",
            Self::PaneClose { .. } => "pane_close",
            Self::PaneZoomToggle { .. } => "pane_zoom_toggle",
            Self::TabLayout { .. } => "tab_layout",
            Self::PaneSwap { .. } => "pane_swap",
            Self::TabSwap { .. } => "tab_swap",
            Self::PaneMove { .. } => "pane_move",
            Self::PaneBreak { .. } => "pane_break",
            Self::TabMove { .. } => "tab_move",
            Self::TabLink { .. } => "tab_link",
            Self::PaneRespawn { .. } => "pane_respawn",
            Self::PaneCloseOthers { .. } => "pane_close_others",
            Self::TabCloseOthers { .. } => "tab_close_others",
            Self::WorkspaceCloseOthers { .. } => "workspace_close_others",
            Self::TabSynchronize { .. } => "tab_synchronize",
            Self::PaneCapture { .. } => "pane_capture",
            Self::PaneNativeTitle { .. } => "pane_native_title",
        }
    }

    /// The request's `request_id`.
    pub fn request_id(&self) -> &str {
        match self {
            Self::Attach { request_id, .. }
            | Self::Refresh { request_id, .. }
            | Self::PaneSelect { request_id, .. }
            | Self::PaneDeselect { request_id, .. }
            | Self::PaneInput { request_id, .. }
            | Self::PanePaste { request_id, .. }
            | Self::PaneResize { request_id, .. }
            | Self::ClientResize { request_id, .. }
            | Self::ClientResizeRelease { request_id, .. }
            | Self::WindowResize { request_id, .. }
            | Self::WorkspaceCreate { request_id, .. }
            | Self::WorkspaceRename { request_id, .. }
            | Self::WorkspaceClose { request_id, .. }
            | Self::TabCreate { request_id, .. }
            | Self::TabRename { request_id, .. }
            | Self::TabClose { request_id, .. }
            | Self::PaneCreate { request_id, .. }
            | Self::PaneRename { request_id, .. }
            | Self::PaneClose { request_id, .. }
            | Self::PaneZoomToggle { request_id, .. }
            | Self::TabLayout { request_id, .. }
            | Self::PaneSwap { request_id, .. }
            | Self::TabSwap { request_id, .. }
            | Self::PaneMove { request_id, .. }
            | Self::PaneBreak { request_id, .. }
            | Self::TabMove { request_id, .. }
            | Self::TabLink { request_id, .. }
            | Self::PaneRespawn { request_id, .. }
            | Self::PaneCloseOthers { request_id, .. }
            | Self::TabCloseOthers { request_id, .. }
            | Self::WorkspaceCloseOthers { request_id, .. }
            | Self::TabSynchronize { request_id, .. }
            | Self::PaneCapture { request_id, .. }
            | Self::PaneNativeTitle { request_id, .. } => request_id,
        }
    }
}

/// Parses one request line the way `parseTmuxV2Request` does.
///
/// `home` is the remote account's home directory, which `~` and `~/...` in a `cwd` expand
/// against; the caller finds it once (the Node helper asked `os.homedir()`).
pub fn parse_request(line: &str, home: &str) -> Result<Request, ProtocolError> {
    let value: Value = serde_json::from_str(line)
        .map_err(|_| ProtocolError::new(ErrorCode::InvalidJson, "Request is not valid JSON"))?;
    let Value::Object(object) = value else {
        return Err(ProtocolError::new(
            ErrorCode::InvalidRequest,
            "Request must be a JSON object",
        ));
    };
    let request_id = required_string(object.get("request_id"), MAX_REQUEST_ID_BYTES)
        .ok_or_else(|| ProtocolError::new(ErrorCode::InvalidRequest, "request_id is invalid"))?;
    let is_protocol = object.get("protocol").and_then(Value::as_str) == Some(PROTOCOL_NAME);
    let is_version = object
        .get("version")
        .and_then(Value::as_f64)
        .is_some_and(|version| version == f64::from(PROTOCOL_VERSION));
    if !is_protocol || !is_version {
        return Err(ProtocolError::for_request(
            ErrorCode::UnsupportedProtocol,
            format!("Expected {PROTOCOL_NAME} protocol version {PROTOCOL_VERSION}"),
            Some(&request_id),
        ));
    }
    let request_type = object
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let fields = Fields::new(&object, &request_id);
    parse_typed(request_type, &fields, home)?.ok_or_else(|| {
        ProtocolError::for_request(
            ErrorCode::UnsupportedRequest,
            "Unsupported request type",
            Some(&request_id),
        )
    })
}

/// The request of `request_type`, or `None` for a type this helper does not serve. Fields are
/// read in the Node helper's order, so the first broken one names the refusal.
fn parse_typed(
    request_type: &str,
    f: &Fields<'_>,
    home: &str,
) -> Result<Option<Request>, ProtocolError> {
    let request_id = f.request_id().to_owned();
    let request = match request_type {
        "attach" | "refresh" | "pane_select" | "pane_deselect" | "pane_input" | "pane_paste" => {
            parse_session_request(request_type, f, request_id)?
        }
        "pane_resize" | "client_resize" | "client_resize_release" | "window_resize" => {
            parse_sizing_request(request_type, f, request_id)?
        }
        "workspace_create" | "workspace_rename" | "workspace_close" | "tab_create"
        | "tab_rename" | "tab_close" | "pane_create" | "pane_rename" | "pane_close"
        | "pane_native_title" => parse_lifecycle_request(request_type, f, request_id, home)?,
        "pane_zoom_toggle" | "tab_layout" | "pane_swap" | "tab_swap" | "pane_move"
        | "pane_break" | "tab_move" | "tab_link" => {
            parse_arrangement_request(request_type, f, request_id)?
        }
        "pane_respawn"
        | "pane_close_others"
        | "tab_close_others"
        | "workspace_close_others"
        | "tab_synchronize"
        | "pane_capture" => parse_pane_request(request_type, f, request_id, home)?,
        _ => return Ok(None),
    };
    Ok(Some(request))
}

fn parse_session_request(
    request_type: &str,
    f: &Fields<'_>,
    request_id: String,
) -> Result<Request, ProtocolError> {
    Ok(match request_type {
        "attach" => {
            f.only(&["accept_pane_reset_chunks"])?;
            Request::Attach {
                request_id,
                accept_pane_reset_chunks: f
                    .optional_boolean("accept_pane_reset_chunks")?
                    .unwrap_or(false),
            }
        }
        "refresh" => {
            f.only(&["server_epoch"])?;
            Request::Refresh {
                request_id,
                server_epoch: f.epoch()?,
            }
        }
        "pane_select" => {
            f.only(&["server_epoch", "pane_id", "history_line_limit"])?;
            let history_line_limit =
                f.optional_integer("history_line_limit", 1, MAX_HISTORY_LINES)?;
            Request::PaneSelect {
                request_id,
                server_epoch: f.epoch()?,
                pane_id: f.pane("pane_id")?,
                history_line_limit,
            }
        }
        "pane_deselect" => {
            f.only(&["server_epoch", "pane_id", "subscription_id"])?;
            Request::PaneDeselect {
                request_id,
                server_epoch: f.epoch()?,
                pane_id: f.pane("pane_id")?,
                subscription_id: f.subscription()?,
            }
        }
        "pane_input" => {
            f.only(&["server_epoch", "pane_id", "subscription_id", "data"])?;
            Request::PaneInput {
                request_id,
                server_epoch: f.epoch()?,
                pane_id: f.pane("pane_id")?,
                subscription_id: f.subscription()?,
                data: f.data()?,
            }
        }
        _ => {
            f.only(&["server_epoch", "pane_id", "subscription_id", "data"])?;
            Request::PanePaste {
                request_id,
                server_epoch: f.epoch()?,
                pane_id: f.pane("pane_id")?,
                subscription_id: f.subscription()?,
                data: f.data()?,
            }
        }
    })
}

fn parse_sizing_request(
    request_type: &str,
    f: &Fields<'_>,
    request_id: String,
) -> Result<Request, ProtocolError> {
    Ok(match request_type {
        "pane_resize" => {
            f.only(&["server_epoch", "pane_id", "direction", "cells"])?;
            let direction = f.direction()?;
            Request::PaneResize {
                request_id,
                server_epoch: f.epoch()?,
                pane_id: f.pane("pane_id")?,
                direction,
                cells: f.dimension("cells")?,
            }
        }
        "client_resize" => {
            f.only(&[
                "server_epoch",
                "pane_id",
                "subscription_id",
                "columns",
                "rows",
            ])?;
            Request::ClientResize {
                request_id,
                server_epoch: f.epoch()?,
                pane_id: f.pane("pane_id")?,
                subscription_id: f.subscription()?,
                columns: f.dimension("columns")?,
                rows: f.dimension("rows")?,
            }
        }
        "client_resize_release" => {
            f.only(&["server_epoch", "pane_id", "subscription_id"])?;
            Request::ClientResizeRelease {
                request_id,
                server_epoch: f.epoch()?,
                pane_id: f.pane("pane_id")?,
                subscription_id: f.subscription()?,
            }
        }
        _ => {
            f.only(&["server_epoch", "pane_id", "columns", "rows"])?;
            Request::WindowResize {
                request_id,
                server_epoch: f.epoch()?,
                pane_id: f.pane("pane_id")?,
                columns: f.dimension("columns")?,
                rows: f.dimension("rows")?,
            }
        }
    })
}

fn parse_lifecycle_request(
    request_type: &str,
    f: &Fields<'_>,
    request_id: String,
    home: &str,
) -> Result<Request, ProtocolError> {
    Ok(match request_type {
        "workspace_create" => {
            f.only(&["server_epoch", "title", "cwd"])?;
            Request::WorkspaceCreate {
                request_id,
                server_epoch: f.epoch()?,
                title: f.title()?,
                cwd: f.optional_cwd(home)?,
            }
        }
        "workspace_rename" => {
            f.only(&["server_epoch", "workspace_id", "title"])?;
            Request::WorkspaceRename {
                request_id,
                server_epoch: f.epoch()?,
                workspace_id: f.workspace("workspace_id")?,
                title: f.title()?,
            }
        }
        "workspace_close" => {
            f.only(&["server_epoch", "workspace_id"])?;
            Request::WorkspaceClose {
                request_id,
                server_epoch: f.epoch()?,
                workspace_id: f.workspace("workspace_id")?,
            }
        }
        "tab_create" => {
            f.only(&["server_epoch", "workspace_id", "title", "cwd"])?;
            Request::TabCreate {
                request_id,
                server_epoch: f.epoch()?,
                workspace_id: f.workspace("workspace_id")?,
                title: f.optional_title()?,
                cwd: f.optional_cwd(home)?,
            }
        }
        "tab_rename" => {
            f.only(&["server_epoch", "tab_id", "title"])?;
            Request::TabRename {
                request_id,
                server_epoch: f.epoch()?,
                tab_id: f.tab("tab_id")?,
                title: f.title()?,
            }
        }
        "tab_close" => {
            f.only(&["server_epoch", "workspace_id", "tab_id"])?;
            Request::TabClose {
                request_id,
                server_epoch: f.epoch()?,
                workspace_id: f.workspace("workspace_id")?,
                tab_id: f.tab("tab_id")?,
            }
        }
        "pane_create" => {
            f.only(&[
                "server_epoch",
                "tab_id",
                "target_pane_id",
                "split",
                "cwd",
                "title",
                "split_percent",
            ])?;
            Request::PaneCreate {
                request_id,
                server_epoch: f.epoch()?,
                tab_id: f.tab("tab_id")?,
                target_pane_id: f.optional_pane("target_pane_id")?,
                split: f.split()?,
                cwd: f.optional_cwd(home)?,
                title: f.optional_title()?,
                split_percent: f.optional_split_percent()?,
            }
        }
        "pane_rename" => {
            f.only(&["server_epoch", "pane_id", "title"])?;
            Request::PaneRename {
                request_id,
                server_epoch: f.epoch()?,
                pane_id: f.pane("pane_id")?,
                title: f.title()?,
            }
        }
        "pane_close" => {
            f.only(&["server_epoch", "pane_id"])?;
            Request::PaneClose {
                request_id,
                server_epoch: f.epoch()?,
                pane_id: f.pane("pane_id")?,
            }
        }
        _ => {
            f.only(&["server_epoch", "pane_id", "title"])?;
            Request::PaneNativeTitle {
                request_id,
                server_epoch: f.epoch()?,
                pane_id: f.pane("pane_id")?,
                title: f.title()?,
            }
        }
    })
}

fn parse_arrangement_request(
    request_type: &str,
    f: &Fields<'_>,
    request_id: String,
) -> Result<Request, ProtocolError> {
    Ok(match request_type {
        "pane_zoom_toggle" => {
            f.only(&["server_epoch", "pane_id"])?;
            Request::PaneZoomToggle {
                request_id,
                server_epoch: f.epoch()?,
                pane_id: f.pane("pane_id")?,
            }
        }
        "tab_layout" => {
            f.only(&["server_epoch", "workspace_id", "tab_id", "layout"])?;
            Request::TabLayout {
                request_id,
                server_epoch: f.epoch()?,
                workspace_id: f.workspace("workspace_id")?,
                tab_id: f.tab("tab_id")?,
                layout: f.layout()?,
            }
        }
        "pane_swap" => {
            f.only(&[
                "server_epoch",
                "source_workspace_id",
                "source_tab_id",
                "pane_id",
                "target_pane_id",
            ])?;
            Request::PaneSwap {
                request_id,
                server_epoch: f.epoch()?,
                source_workspace_id: f.workspace("source_workspace_id")?,
                source_tab_id: f.tab("source_tab_id")?,
                pane_id: f.pane("pane_id")?,
                target_pane_id: f.pane("target_pane_id")?,
            }
        }
        "tab_swap" => {
            f.only(&["server_epoch", "workspace_id", "tab_id", "target_tab_id"])?;
            Request::TabSwap {
                request_id,
                server_epoch: f.epoch()?,
                workspace_id: f.workspace("workspace_id")?,
                tab_id: f.tab("tab_id")?,
                target_tab_id: f.tab("target_tab_id")?,
            }
        }
        "pane_move" => {
            f.only(&[
                "server_epoch",
                "source_workspace_id",
                "source_tab_id",
                "pane_id",
                "destination_workspace_id",
                "destination_tab_id",
                "target_pane_id",
                "split",
                "split_percent",
            ])?;
            Request::PaneMove {
                request_id,
                server_epoch: f.epoch()?,
                source_workspace_id: f.workspace("source_workspace_id")?,
                source_tab_id: f.tab("source_tab_id")?,
                pane_id: f.pane("pane_id")?,
                destination_workspace_id: f.workspace("destination_workspace_id")?,
                destination_tab_id: f.tab("destination_tab_id")?,
                target_pane_id: f.pane("target_pane_id")?,
                split: f.split()?,
                split_percent: f.optional_split_percent()?,
            }
        }
        "pane_break" => {
            f.only(&[
                "server_epoch",
                "source_workspace_id",
                "source_tab_id",
                "pane_id",
                "destination_workspace_id",
                "title",
            ])?;
            Request::PaneBreak {
                request_id,
                server_epoch: f.epoch()?,
                source_workspace_id: f.workspace("source_workspace_id")?,
                source_tab_id: f.tab("source_tab_id")?,
                pane_id: f.pane("pane_id")?,
                destination_workspace_id: f.workspace("destination_workspace_id")?,
                title: f.optional_title()?,
            }
        }
        "tab_move" => {
            f.only(&TAB_TRANSFER_FIELDS)?;
            Request::TabMove {
                request_id,
                server_epoch: f.epoch()?,
                source_workspace_id: f.workspace("source_workspace_id")?,
                tab_id: f.tab("tab_id")?,
                destination_workspace_id: f.workspace("destination_workspace_id")?,
            }
        }
        _ => {
            f.only(&TAB_TRANSFER_FIELDS)?;
            Request::TabLink {
                request_id,
                server_epoch: f.epoch()?,
                source_workspace_id: f.workspace("source_workspace_id")?,
                tab_id: f.tab("tab_id")?,
                destination_workspace_id: f.workspace("destination_workspace_id")?,
            }
        }
    })
}

const TAB_TRANSFER_FIELDS: [&str; 4] = [
    "server_epoch",
    "source_workspace_id",
    "tab_id",
    "destination_workspace_id",
];

fn parse_pane_request(
    request_type: &str,
    f: &Fields<'_>,
    request_id: String,
    home: &str,
) -> Result<Request, ProtocolError> {
    Ok(match request_type {
        "pane_respawn" => {
            f.only(&["server_epoch", "pane_id", "cwd", "shell"])?;
            Request::PaneRespawn {
                request_id,
                server_epoch: f.epoch()?,
                pane_id: f.pane("pane_id")?,
                cwd: f.optional_cwd(home)?,
                shell: f.optional_boolean("shell")?,
            }
        }
        "pane_close_others" => {
            f.only(&["server_epoch", "workspace_id", "tab_id", "pane_id"])?;
            Request::PaneCloseOthers {
                request_id,
                server_epoch: f.epoch()?,
                workspace_id: f.workspace("workspace_id")?,
                tab_id: f.tab("tab_id")?,
                pane_id: f.pane("pane_id")?,
            }
        }
        "tab_close_others" => {
            f.only(&["server_epoch", "workspace_id", "tab_id"])?;
            Request::TabCloseOthers {
                request_id,
                server_epoch: f.epoch()?,
                workspace_id: f.workspace("workspace_id")?,
                tab_id: f.tab("tab_id")?,
            }
        }
        "workspace_close_others" => {
            f.only(&["server_epoch", "workspace_id"])?;
            Request::WorkspaceCloseOthers {
                request_id,
                server_epoch: f.epoch()?,
                workspace_id: f.workspace("workspace_id")?,
            }
        }
        "tab_synchronize" => {
            f.only(&["server_epoch", "workspace_id", "tab_id", "enabled"])?;
            Request::TabSynchronize {
                request_id,
                server_epoch: f.epoch()?,
                workspace_id: f.workspace("workspace_id")?,
                tab_id: f.tab("tab_id")?,
                enabled: f.boolean("enabled")?,
            }
        }
        _ => {
            f.only(&["server_epoch", "pane_id", "line_count"])?;
            Request::PaneCapture {
                request_id,
                server_epoch: f.epoch()?,
                pane_id: f.pane("pane_id")?,
                line_count: f.integer("line_count", 1, MAX_CAPTURE_LINES)?,
            }
        }
    })
}
