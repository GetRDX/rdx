//! What a home row shows for its Connect: the button, a refusing host's sentence, the
//! progress line, the line of a join handed to its session window, and the failure line. The
//! join that moves the state is not here; the interface's connector owns it and sets the
//! [`ConnectState`].

use rdx_words::app as app_words;
use rdx_words::app_shell;
use rdx_words::interface;

use crate::home::RowAction;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureAction {
    OpenTailscaleAcls,
    CopyJsonGrant,
    ClearSavedKey,
}

impl FailureAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::OpenTailscaleAcls => interface::OPEN_TAILSCALE_ACLS,
            Self::CopyJsonGrant => interface::COPY_JSON_GRANT,
            Self::ClearSavedKey => "Clear Saved Key",
        }
    }
}

/// Where a row's Connect stands. The join that drives it is not here.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum ConnectState {
    #[default]
    Idle,
    Connecting,
    Preparing,
    Launching,
    /// The join handed its session to the session window, which shows it; the row says so for
    /// a moment, and its button stays idle meanwhile.
    Opened,
    Failed {
        sentence: String,
        can_retry: bool,
        actions: Vec<FailureAction>,
    },
}

impl ConnectState {
    pub fn failed(sentence: impl Into<String>, can_retry: bool) -> Self {
        Self::Failed {
            sentence: sentence.into(),
            can_retry,
            actions: Vec::new(),
        }
    }

    pub fn failed_with_actions(
        sentence: impl Into<String>,
        can_retry: bool,
        actions: Vec<FailureAction>,
    ) -> Self {
        Self::Failed {
            sentence: sentence.into(),
            can_retry,
            actions,
        }
    }

    pub fn is_connecting(&self) -> bool {
        matches!(self, Self::Connecting | Self::Preparing | Self::Launching)
    }

    pub fn connecting_label(&self) -> Option<&'static str> {
        match self {
            Self::Connecting => Some(app_shell::PALETTE_SESSION_CONNECTING),
            Self::Preparing => Some(interface::CONNECTING_PREPARING),
            Self::Launching => Some(interface::CONNECTING_LAUNCHING),
            Self::Idle | Self::Opened | Self::Failed { .. } => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowButton {
    pub label: &'static str,
    /// The row connects: the button keeps its place, its Tab stop and the keyboard, is said to
    /// be busy rather than unavailable, and does nothing when pressed. Never disabled, so a
    /// screen reader's keyboard does not fall to the row.
    pub is_busy: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub sentence: String,
    pub can_retry: bool,
    pub actions: Vec<FailureAction>,
}

/// What one row shows for its action and its Connect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowShows {
    /// Connect or Pair at the row's end; busy, not disabled, while connecting.
    pub button: Option<RowButton>,
    /// A refusing host's sentence in the button's place.
    pub refusal: Option<String>,
    /// The progress line under the row ("Connecting…"); the row is busy.
    pub connecting: Option<&'static str>,
    /// The line of a join handed to its session window ("Opened in a new window").
    pub opened: Option<&'static str>,
    /// The failure line under the row: the sentence, with Retry when it helps, and Dismiss.
    pub failure: Option<Failure>,
}

pub fn row_shows(action: &RowAction, state: &ConnectState) -> RowShows {
    let is_connecting = state.is_connecting();
    let button = |label| {
        Some(RowButton {
            label,
            is_busy: is_connecting,
        })
    };
    let (button, refusal) = match action {
        RowAction::Connect(_) => (button(app_shell::CONNECT), None),
        RowAction::Pair => (button(app_words::PAIR), None),
        RowAction::ShowRefusal(sentence) => (None, Some(sentence.clone())),
        RowAction::None => (None, None),
    };
    RowShows {
        button,
        refusal,
        connecting: state.connecting_label(),
        opened: (*state == ConnectState::Opened).then_some(interface::OPENED_IN_NEW_WINDOW),
        failure: match state {
            ConnectState::Failed {
                sentence,
                can_retry,
                actions,
            } => Some(Failure {
                sentence: sentence.clone(),
                can_retry: *can_retry,
                actions: actions.clone(),
            }),
            _ => None,
        },
    }
}

/// The word on a failure line's Retry.
pub fn retry_label() -> &'static str {
    app_shell::RETRY
}

/// The word on a failure line's Dismiss.
pub fn dismiss_label() -> &'static str {
    app_shell::DISMISS
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_viewer_core::facade::Target;

    fn button(label: &'static str, is_busy: bool) -> Option<RowButton> {
        Some(RowButton { label, is_busy })
    }

    fn shows_nothing() -> RowShows {
        RowShows {
            button: None,
            refusal: None,
            connecting: None,
            opened: None,
            failure: None,
        }
    }

    fn failed(can_retry: bool) -> ConnectState {
        ConnectState::failed("Sentence", can_retry)
    }

    fn failure(can_retry: bool) -> Option<Failure> {
        Some(Failure {
            sentence: "Sentence".to_owned(),
            can_retry,
            actions: Vec::new(),
        })
    }

    #[test]
    fn a_row_shows_its_button_and_its_connect_line() {
        let connect = RowAction::Connect(Target::Tailscale {
            device: "device".to_owned(),
        });
        let refusal = RowAction::ShowRefusal("Refused".to_owned());
        let busy = Some(app_shell::PALETTE_SESSION_CONNECTING);
        let refused = || Some("Refused".to_owned());
        let opened = Some(interface::OPENED_IN_NEW_WINDOW);

        let cases = [
            (
                &connect,
                ConnectState::Idle,
                RowShows {
                    button: button(app_shell::CONNECT, false),
                    ..shows_nothing()
                },
            ),
            (
                &connect,
                ConnectState::Connecting,
                RowShows {
                    button: button(app_shell::CONNECT, true),
                    connecting: busy,
                    ..shows_nothing()
                },
            ),
            (
                &connect,
                failed(true),
                RowShows {
                    button: button(app_shell::CONNECT, false),
                    failure: failure(true),
                    ..shows_nothing()
                },
            ),
            (
                &connect,
                failed(false),
                RowShows {
                    button: button(app_shell::CONNECT, false),
                    failure: failure(false),
                    ..shows_nothing()
                },
            ),
            // A join handed over leaves the button idle: Connect again opens another session.
            (
                &connect,
                ConnectState::Opened,
                RowShows {
                    button: button(app_shell::CONNECT, false),
                    opened,
                    ..shows_nothing()
                },
            ),
            (
                &RowAction::Pair,
                ConnectState::Idle,
                RowShows {
                    button: button(app_words::PAIR, false),
                    ..shows_nothing()
                },
            ),
            (
                &RowAction::Pair,
                ConnectState::Connecting,
                RowShows {
                    button: button(app_words::PAIR, true),
                    connecting: busy,
                    ..shows_nothing()
                },
            ),
            (
                &RowAction::Pair,
                failed(true),
                RowShows {
                    button: button(app_words::PAIR, false),
                    failure: failure(true),
                    ..shows_nothing()
                },
            ),
            (
                &refusal,
                ConnectState::Idle,
                RowShows {
                    refusal: refused(),
                    ..shows_nothing()
                },
            ),
            (
                &refusal,
                ConnectState::Connecting,
                RowShows {
                    refusal: refused(),
                    connecting: busy,
                    ..shows_nothing()
                },
            ),
            (
                &refusal,
                failed(false),
                RowShows {
                    refusal: refused(),
                    failure: failure(false),
                    ..shows_nothing()
                },
            ),
            (
                &refusal,
                ConnectState::Opened,
                RowShows {
                    refusal: refused(),
                    opened,
                    ..shows_nothing()
                },
            ),
            (&RowAction::None, ConnectState::Idle, shows_nothing()),
            (
                &RowAction::None,
                ConnectState::Connecting,
                RowShows {
                    connecting: busy,
                    ..shows_nothing()
                },
            ),
            (
                &RowAction::None,
                failed(true),
                RowShows {
                    failure: failure(true),
                    ..shows_nothing()
                },
            ),
        ];
        for (action, state, expected) in cases {
            assert_eq!(row_shows(action, &state), expected, "{state:?}");
        }
    }
}
