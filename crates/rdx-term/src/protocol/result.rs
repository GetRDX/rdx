//! The `result` frame: an accepted request, with the fields `TmuxV2ResultPayloadByAction`
//! gives its action and no others.

use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize, Serializer};

use super::bytes::{encode, Base64Bytes};

/// Every request type but `attach` and `refresh`, as written in a result's `action`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    PaneSelect,
    PaneDeselect,
    PaneInput,
    PanePaste,
    PaneResize,
    ClientResize,
    ClientResizeRelease,
    WindowResize,
    WorkspaceCreate,
    WorkspaceRename,
    WorkspaceClose,
    TabCreate,
    TabRename,
    TabClose,
    PaneCreate,
    PaneRename,
    PaneClose,
    PaneZoomToggle,
    TabLayout,
    PaneSwap,
    TabSwap,
    PaneMove,
    PaneBreak,
    TabMove,
    TabLink,
    PaneRespawn,
    PaneCloseOthers,
    TabCloseOthers,
    WorkspaceCloseOthers,
    TabSynchronize,
    PaneCapture,
    PaneNativeTitle,
}

/// What a result carries for its action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResultPayload {
    PaneSelect {
        pane_id: String,
    },
    PaneDeselect {
        pane_id: String,
    },
    PaneInput,
    PanePaste,
    PaneResize {
        pane_id: String,
    },
    ClientResize {
        pane_id: String,
    },
    ClientResizeRelease {
        pane_id: String,
    },
    WindowResize {
        pane_id: String,
    },
    WorkspaceCreate {
        workspace_id: String,
        tab_id: String,
        pane_id: String,
    },
    WorkspaceRename {
        workspace_id: String,
    },
    WorkspaceClose {
        workspace_id: String,
    },
    TabCreate {
        tab_id: String,
        pane_id: String,
    },
    TabRename {
        tab_id: String,
    },
    TabClose {
        workspace_id: String,
        tab_id: String,
    },
    PaneCreate {
        pane_id: String,
    },
    PaneRename {
        pane_id: String,
    },
    PaneClose {
        pane_id: String,
    },
    PaneZoomToggle {
        pane_id: String,
    },
    TabLayout {
        workspace_id: String,
        tab_id: String,
    },
    PaneSwap {
        workspace_id: String,
        tab_id: String,
        pane_id: String,
    },
    TabSwap {
        workspace_id: String,
        tab_id: String,
    },
    PaneMove {
        workspace_id: String,
        tab_id: String,
        pane_id: String,
    },
    PaneBreak {
        workspace_id: String,
        tab_id: String,
        pane_id: String,
    },
    TabMove {
        workspace_id: String,
        tab_id: String,
    },
    TabLink {
        workspace_id: String,
        tab_id: String,
    },
    PaneRespawn {
        pane_id: String,
    },
    PaneCloseOthers {
        workspace_id: String,
        tab_id: String,
        pane_id: String,
    },
    TabCloseOthers {
        workspace_id: String,
        tab_id: String,
    },
    WorkspaceCloseOthers {
        workspace_id: String,
    },
    TabSynchronize {
        workspace_id: String,
        tab_id: String,
    },
    PaneCapture {
        pane_id: String,
        captured_data: Vec<u8>,
        captured_line_count: u32,
        capture_truncated: bool,
    },
    PaneNativeTitle {
        pane_id: String,
    },
}

/// An accepted request. `accepted` is always `true` on the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResultFrame {
    pub request_id: String,
    pub server_epoch: String,
    pub revision: u64,
    pub payload: ResultPayload,
}

/// The optional fields of a result, borrowed from its payload.
#[derive(Default)]
struct OutFields<'a> {
    workspace_id: Option<&'a str>,
    tab_id: Option<&'a str>,
    pane_id: Option<&'a str>,
    capture: Option<(&'a [u8], u32, bool)>,
}

impl<'a> OutFields<'a> {
    fn pane(pane_id: &'a str) -> Self {
        Self {
            pane_id: Some(pane_id),
            ..Self::default()
        }
    }

    fn workspace(workspace_id: &'a str) -> Self {
        Self {
            workspace_id: Some(workspace_id),
            ..Self::default()
        }
    }

    fn tab(tab_id: &'a str) -> Self {
        Self {
            tab_id: Some(tab_id),
            ..Self::default()
        }
    }

    fn workspace_tab(workspace_id: &'a str, tab_id: &'a str) -> Self {
        Self {
            workspace_id: Some(workspace_id),
            tab_id: Some(tab_id),
            ..Self::default()
        }
    }

    fn workspace_tab_pane(workspace_id: &'a str, tab_id: &'a str, pane_id: &'a str) -> Self {
        Self {
            workspace_id: Some(workspace_id),
            tab_id: Some(tab_id),
            pane_id: Some(pane_id),
            ..Self::default()
        }
    }
}

impl ResultPayload {
    /// The action this payload answers.
    pub fn action(&self) -> Action {
        self.wire().0
    }

    fn wire(&self) -> (Action, OutFields<'_>) {
        use OutFields as F;
        match self {
            Self::PaneSelect { pane_id } => (Action::PaneSelect, F::pane(pane_id)),
            Self::PaneDeselect { pane_id } => (Action::PaneDeselect, F::pane(pane_id)),
            Self::PaneInput => (Action::PaneInput, F::default()),
            Self::PanePaste => (Action::PanePaste, F::default()),
            Self::PaneResize { pane_id } => (Action::PaneResize, F::pane(pane_id)),
            Self::ClientResize { pane_id } => (Action::ClientResize, F::pane(pane_id)),
            Self::ClientResizeRelease { pane_id } => {
                (Action::ClientResizeRelease, F::pane(pane_id))
            }
            Self::WindowResize { pane_id } => (Action::WindowResize, F::pane(pane_id)),
            Self::WorkspaceCreate {
                workspace_id,
                tab_id,
                pane_id,
            } => (
                Action::WorkspaceCreate,
                F::workspace_tab_pane(workspace_id, tab_id, pane_id),
            ),
            Self::WorkspaceRename { workspace_id } => {
                (Action::WorkspaceRename, F::workspace(workspace_id))
            }
            Self::WorkspaceClose { workspace_id } => {
                (Action::WorkspaceClose, F::workspace(workspace_id))
            }
            Self::TabCreate { tab_id, pane_id } => (
                Action::TabCreate,
                F {
                    tab_id: Some(tab_id),
                    pane_id: Some(pane_id),
                    ..F::default()
                },
            ),
            Self::TabRename { tab_id } => (Action::TabRename, F::tab(tab_id)),
            Self::TabClose {
                workspace_id,
                tab_id,
            } => (Action::TabClose, F::workspace_tab(workspace_id, tab_id)),
            Self::PaneCreate { pane_id } => (Action::PaneCreate, F::pane(pane_id)),
            Self::PaneRename { pane_id } => (Action::PaneRename, F::pane(pane_id)),
            Self::PaneClose { pane_id } => (Action::PaneClose, F::pane(pane_id)),
            Self::PaneZoomToggle { pane_id } => (Action::PaneZoomToggle, F::pane(pane_id)),
            Self::TabLayout {
                workspace_id,
                tab_id,
            } => (Action::TabLayout, F::workspace_tab(workspace_id, tab_id)),
            Self::PaneSwap {
                workspace_id,
                tab_id,
                pane_id,
            } => (
                Action::PaneSwap,
                F::workspace_tab_pane(workspace_id, tab_id, pane_id),
            ),
            Self::TabSwap {
                workspace_id,
                tab_id,
            } => (Action::TabSwap, F::workspace_tab(workspace_id, tab_id)),
            Self::PaneMove {
                workspace_id,
                tab_id,
                pane_id,
            } => (
                Action::PaneMove,
                F::workspace_tab_pane(workspace_id, tab_id, pane_id),
            ),
            Self::PaneBreak {
                workspace_id,
                tab_id,
                pane_id,
            } => (
                Action::PaneBreak,
                F::workspace_tab_pane(workspace_id, tab_id, pane_id),
            ),
            Self::TabMove {
                workspace_id,
                tab_id,
            } => (Action::TabMove, F::workspace_tab(workspace_id, tab_id)),
            Self::TabLink {
                workspace_id,
                tab_id,
            } => (Action::TabLink, F::workspace_tab(workspace_id, tab_id)),
            Self::PaneRespawn { pane_id } => (Action::PaneRespawn, F::pane(pane_id)),
            Self::PaneCloseOthers {
                workspace_id,
                tab_id,
                pane_id,
            } => (
                Action::PaneCloseOthers,
                F::workspace_tab_pane(workspace_id, tab_id, pane_id),
            ),
            Self::TabCloseOthers {
                workspace_id,
                tab_id,
            } => (
                Action::TabCloseOthers,
                F::workspace_tab(workspace_id, tab_id),
            ),
            Self::WorkspaceCloseOthers { workspace_id } => {
                (Action::WorkspaceCloseOthers, F::workspace(workspace_id))
            }
            Self::TabSynchronize {
                workspace_id,
                tab_id,
            } => (
                Action::TabSynchronize,
                F::workspace_tab(workspace_id, tab_id),
            ),
            Self::PaneCapture {
                pane_id,
                captured_data,
                captured_line_count,
                capture_truncated,
            } => (
                Action::PaneCapture,
                F {
                    pane_id: Some(pane_id),
                    capture: Some((captured_data, *captured_line_count, *capture_truncated)),
                    ..F::default()
                },
            ),
            Self::PaneNativeTitle { pane_id } => (Action::PaneNativeTitle, F::pane(pane_id)),
        }
    }
}

/// Bytes borrowed for writing as canonical base64.
struct BorrowedBase64<'a>(&'a [u8]);

impl Serialize for BorrowedBase64<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&encode(self.0))
    }
}

#[derive(Serialize)]
struct ResultOut<'a> {
    request_id: &'a str,
    server_epoch: &'a str,
    revision: u64,
    action: Action,
    accepted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tab_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pane_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    captured_data: Option<BorrowedBase64<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    captured_line_count: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    capture_truncated: Option<bool>,
}

impl Serialize for ResultFrame {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let (action, fields) = self.payload.wire();
        let capture = fields.capture;
        ResultOut {
            request_id: &self.request_id,
            server_epoch: &self.server_epoch,
            revision: self.revision,
            action,
            accepted: true,
            workspace_id: fields.workspace_id,
            tab_id: fields.tab_id,
            pane_id: fields.pane_id,
            captured_data: capture.map(|(data, _, _)| BorrowedBase64(data)),
            captured_line_count: capture.map(|(_, count, _)| count),
            capture_truncated: capture.map(|(_, _, truncated)| truncated),
        }
        .serialize(serializer)
    }
}

/// The optional fields of a result as read; each is taken once by the payload that has it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResultIn {
    request_id: String,
    server_epoch: String,
    revision: u64,
    action: Action,
    accepted: bool,
    #[serde(default)]
    workspace_id: Option<String>,
    #[serde(default)]
    tab_id: Option<String>,
    #[serde(default)]
    pane_id: Option<String>,
    #[serde(default)]
    captured_data: Option<Base64Bytes>,
    #[serde(default)]
    captured_line_count: Option<u32>,
    #[serde(default)]
    capture_truncated: Option<bool>,
}

const MISSING_FIELD: &str = "result is missing a field its action carries";
const EXTRA_FIELD: &str = "result carries a field its action does not";

impl ResultIn {
    fn workspace(&mut self) -> Result<String, &'static str> {
        self.workspace_id.take().ok_or(MISSING_FIELD)
    }

    fn tab(&mut self) -> Result<String, &'static str> {
        self.tab_id.take().ok_or(MISSING_FIELD)
    }

    fn pane(&mut self) -> Result<String, &'static str> {
        self.pane_id.take().ok_or(MISSING_FIELD)
    }

    fn is_drained(&self) -> bool {
        self.workspace_id.is_none()
            && self.tab_id.is_none()
            && self.pane_id.is_none()
            && self.captured_data.is_none()
            && self.captured_line_count.is_none()
            && self.capture_truncated.is_none()
    }

    fn capture(&mut self) -> Result<ResultPayload, &'static str> {
        Ok(ResultPayload::PaneCapture {
            pane_id: self.pane()?,
            captured_data: self.captured_data.take().ok_or(MISSING_FIELD)?.0,
            captured_line_count: self.captured_line_count.take().ok_or(MISSING_FIELD)?,
            capture_truncated: self.capture_truncated.take().ok_or(MISSING_FIELD)?,
        })
    }

    fn take_payload(&mut self) -> Result<ResultPayload, &'static str> {
        use ResultPayload as P;
        Ok(match self.action {
            Action::PaneSelect => P::PaneSelect {
                pane_id: self.pane()?,
            },
            Action::PaneDeselect => P::PaneDeselect {
                pane_id: self.pane()?,
            },
            Action::PaneInput => P::PaneInput,
            Action::PanePaste => P::PanePaste,
            Action::PaneResize => P::PaneResize {
                pane_id: self.pane()?,
            },
            Action::ClientResize => P::ClientResize {
                pane_id: self.pane()?,
            },
            Action::ClientResizeRelease => P::ClientResizeRelease {
                pane_id: self.pane()?,
            },
            Action::WindowResize => P::WindowResize {
                pane_id: self.pane()?,
            },
            Action::WorkspaceCreate => P::WorkspaceCreate {
                workspace_id: self.workspace()?,
                tab_id: self.tab()?,
                pane_id: self.pane()?,
            },
            Action::WorkspaceRename => P::WorkspaceRename {
                workspace_id: self.workspace()?,
            },
            Action::WorkspaceClose => P::WorkspaceClose {
                workspace_id: self.workspace()?,
            },
            Action::TabCreate => P::TabCreate {
                tab_id: self.tab()?,
                pane_id: self.pane()?,
            },
            Action::TabRename => P::TabRename {
                tab_id: self.tab()?,
            },
            Action::TabClose => P::TabClose {
                workspace_id: self.workspace()?,
                tab_id: self.tab()?,
            },
            Action::PaneCreate => P::PaneCreate {
                pane_id: self.pane()?,
            },
            Action::PaneRename => P::PaneRename {
                pane_id: self.pane()?,
            },
            Action::PaneClose => P::PaneClose {
                pane_id: self.pane()?,
            },
            Action::PaneZoomToggle => P::PaneZoomToggle {
                pane_id: self.pane()?,
            },
            Action::TabLayout => P::TabLayout {
                workspace_id: self.workspace()?,
                tab_id: self.tab()?,
            },
            Action::PaneSwap => P::PaneSwap {
                workspace_id: self.workspace()?,
                tab_id: self.tab()?,
                pane_id: self.pane()?,
            },
            Action::TabSwap => P::TabSwap {
                workspace_id: self.workspace()?,
                tab_id: self.tab()?,
            },
            Action::PaneMove => P::PaneMove {
                workspace_id: self.workspace()?,
                tab_id: self.tab()?,
                pane_id: self.pane()?,
            },
            Action::PaneBreak => P::PaneBreak {
                workspace_id: self.workspace()?,
                tab_id: self.tab()?,
                pane_id: self.pane()?,
            },
            Action::TabMove => P::TabMove {
                workspace_id: self.workspace()?,
                tab_id: self.tab()?,
            },
            Action::TabLink => P::TabLink {
                workspace_id: self.workspace()?,
                tab_id: self.tab()?,
            },
            Action::PaneRespawn => P::PaneRespawn {
                pane_id: self.pane()?,
            },
            Action::PaneCloseOthers => P::PaneCloseOthers {
                workspace_id: self.workspace()?,
                tab_id: self.tab()?,
                pane_id: self.pane()?,
            },
            Action::TabCloseOthers => P::TabCloseOthers {
                workspace_id: self.workspace()?,
                tab_id: self.tab()?,
            },
            Action::WorkspaceCloseOthers => P::WorkspaceCloseOthers {
                workspace_id: self.workspace()?,
            },
            Action::TabSynchronize => P::TabSynchronize {
                workspace_id: self.workspace()?,
                tab_id: self.tab()?,
            },
            Action::PaneCapture => self.capture()?,
            Action::PaneNativeTitle => P::PaneNativeTitle {
                pane_id: self.pane()?,
            },
        })
    }
}

impl<'de> Deserialize<'de> for ResultFrame {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut wire = ResultIn::deserialize(deserializer)?;
        if !wire.accepted {
            return Err(de::Error::custom("result must be accepted"));
        }
        let payload = wire.take_payload().map_err(de::Error::custom)?;
        if !wire.is_drained() {
            return Err(de::Error::custom(EXTRA_FIELD));
        }
        Ok(Self {
            request_id: wire.request_id,
            server_epoch: wire.server_epoch,
            revision: wire.revision,
            payload,
        })
    }
}
