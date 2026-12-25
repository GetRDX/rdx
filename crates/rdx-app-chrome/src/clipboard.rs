//! Where the pill's clipboard menu stands, from the events the core gave and from the end of
//! the session. The text never comes here.

use rdx_viewer_core::facade::{ClipboardEvent, ClipboardStatus};

pub use rdx_viewer_core::facade::ClipboardDirection as Direction;

/// How a clipboard action ended. `direction` is None for the answer to a request for access.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub direction: Option<Direction>,
    pub status: ClipboardStatus,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClipboardProgress {
    running: Option<Direction>,
    /// The number of the action under way, as its `Started` gave it.
    running_operation: u64,
    needs_access: bool,
    outcome: Option<Outcome>,
}

impl ClipboardProgress {
    pub fn running(&self) -> Option<Direction> {
        self.running
    }

    pub fn is_running(&self) -> bool {
        self.running().is_some()
    }

    pub fn needs_access(&self) -> bool {
        self.needs_access
    }

    pub fn outcome(&self) -> Option<Outcome> {
        self.outcome
    }

    pub fn apply(&mut self, event: ClipboardEvent) {
        match event {
            ClipboardEvent::Started {
                direction,
                operation,
            } => {
                self.running = Some(direction);
                self.running_operation = operation;
                // What the last action came to is not this one's result.
                self.outcome = None;
            }
            ClipboardEvent::Ended {
                direction,
                status,
                operation,
                ..
            } => {
                // The end of another action, such as an agent's ask refused while this one
                // runs, is not this one's.
                if self.running.is_some() && operation != self.running_operation {
                    return;
                }
                self.running = None;
                self.outcome = Some(Outcome {
                    direction: Some(direction),
                    status,
                });
                if status == ClipboardStatus::SetupRequired {
                    self.needs_access = true;
                }
                if status == ClipboardStatus::Success {
                    self.needs_access = false;
                }
            }
            // The window shows these as toasts of their own.
            ClipboardEvent::KeysNotice { .. } => {}
            ClipboardEvent::Access { status } => {
                self.outcome = Some(Outcome {
                    direction: None,
                    status,
                });
                self.needs_access = status != ClipboardStatus::Success;
            }
        }
    }

    /// An action under way when the session ends gets no `Ended` from the core, and it is
    /// not known whether the destination's clipboard changed.
    pub fn session_ended(&mut self) {
        if let Some(direction) = self.running.take() {
            self.outcome = Some(Outcome {
                direction: Some(direction),
                status: ClipboardStatus::Unknown,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ended(direction: Direction, status: ClipboardStatus) -> ClipboardEvent {
        ClipboardEvent::Ended {
            direction,
            status,
            bytes: 0,
            operation: 0,
        }
    }

    #[test]
    fn a_clipboard_action_is_running_from_its_start_to_its_end() {
        let mut clipboard = ClipboardProgress::default();
        clipboard.apply(ClipboardEvent::Started {
            direction: Direction::Send,
            operation: 0,
        });
        assert_eq!(clipboard.running(), Some(Direction::Send));
        clipboard.apply(ClipboardEvent::Ended {
            direction: Direction::Send,
            status: ClipboardStatus::Success,
            bytes: 12,
            operation: 0,
        });
        assert_eq!(clipboard.running(), None);
        assert_eq!(
            clipboard.outcome(),
            Some(Outcome {
                direction: Some(Direction::Send),
                status: ClipboardStatus::Success
            })
        );
        assert!(!clipboard.needs_access());
        clipboard.apply(ClipboardEvent::Started {
            direction: Direction::Receive,
            operation: 0,
        });
        assert_eq!(
            clipboard.outcome(),
            None,
            "the last result is not the running action's"
        );
    }

    #[test]
    fn an_action_that_needs_access_keeps_offering_it_until_access_is_there() {
        let mut clipboard = ClipboardProgress::default();
        clipboard.apply(ClipboardEvent::Started {
            direction: Direction::Receive,
            operation: 0,
        });
        clipboard.apply(ended(Direction::Receive, ClipboardStatus::SetupRequired));
        assert!(clipboard.needs_access());
        clipboard.apply(ClipboardEvent::Access {
            status: ClipboardStatus::Denied,
        });
        assert!(clipboard.needs_access());
        clipboard.apply(ClipboardEvent::Access {
            status: ClipboardStatus::Success,
        });
        assert!(!clipboard.needs_access());
        assert_eq!(clipboard.running(), None);
    }

    #[test]
    fn any_end_of_the_session_ends_the_action_under_way() {
        let mut clipboard = ClipboardProgress::default();
        clipboard.apply(ClipboardEvent::Started {
            direction: Direction::Send,
            operation: 0,
        });
        clipboard.session_ended();
        assert_eq!(clipboard.running(), None);
        let unknown = Some(Outcome {
            direction: Some(Direction::Send),
            status: ClipboardStatus::Unknown,
        });
        assert_eq!(clipboard.outcome(), unknown);
        clipboard.session_ended();
        assert_eq!(clipboard.outcome(), unknown);
    }

    #[test]
    fn an_action_that_could_not_start_ends_without_ever_running() {
        let mut clipboard = ClipboardProgress::default();
        clipboard.apply(ended(Direction::Send, ClipboardStatus::Failed));
        assert_eq!(clipboard.running(), None);
        assert_eq!(
            clipboard.outcome(),
            Some(Outcome {
                direction: Some(Direction::Send),
                status: ClipboardStatus::Failed
            })
        );
    }

    /// An agent's ask refused while the person's action runs ends with the agent's number: it
    /// is not the end of the person's, which runs on to its own end. An agent's own action is
    /// shown from its start to its end as any other.
    #[test]
    fn an_end_of_another_action_does_not_end_the_one_under_way() {
        let mut clipboard = ClipboardProgress::default();
        let started = |direction, operation| ClipboardEvent::Started {
            direction,
            operation,
        };
        let ended = |direction, status, operation| ClipboardEvent::Ended {
            direction,
            status,
            bytes: 3,
            operation,
        };
        let success = ClipboardStatus::Success;
        clipboard.apply(started(Direction::Send, 0));
        clipboard.apply(ended(Direction::Receive, ClipboardStatus::Failed, 4));
        assert_eq!(clipboard.running(), Some(Direction::Send), "still runs");
        assert_eq!(clipboard.outcome(), None);
        clipboard.apply(ended(Direction::Send, success, 0));
        assert_eq!(clipboard.running(), None);
        let sent = Outcome {
            direction: Some(Direction::Send),
            status: success,
        };
        assert_eq!(clipboard.outcome(), Some(sent));

        clipboard.apply(started(Direction::Receive, 5));
        assert_eq!(clipboard.running(), Some(Direction::Receive));
        clipboard.apply(ended(Direction::Receive, success, 5));
        assert_eq!(clipboard.running(), None);
        let received = Outcome {
            direction: Some(Direction::Receive),
            status: success,
        };
        assert_eq!(clipboard.outcome(), Some(received));
    }
}
