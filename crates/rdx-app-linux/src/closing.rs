//! A session window's way from the person's close to its end: the session is closed, and the
//! window waits at most 5 s for the core to report the end before it goes anyway, which the
//! hand form then says in a line and an exit status of 1 (`docs/native-viewer.md`).

/// How long closing waits for the core to say that the session is over.
pub const CLOSE_BOUND_MS: u64 = 5000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseStep {
    /// Give input up and call the session's `close`.
    EndSession,
    /// Take the presenter down and destroy the window. `is_timed_out` when the core did not
    /// report the session's end within the bound.
    Finish { is_timed_out: bool },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Open,
    Waiting {
        deadline_ms: u64,
    },
    Finished,
}

#[derive(Debug, Default)]
pub struct Closing {
    phase: Phase,
}

impl Closing {
    /// The person asked for the window to close. `is_over` says that the session failed or
    /// ended already.
    pub fn request(&mut self, now_ms: u64, has_session: bool, is_over: bool) -> Vec<CloseStep> {
        if self.phase != Phase::Open {
            return Vec::new();
        }
        let finish = CloseStep::Finish {
            is_timed_out: false,
        };
        if !has_session {
            self.phase = Phase::Finished;
            return vec![finish];
        }
        if is_over {
            self.phase = Phase::Finished;
            return vec![CloseStep::EndSession, finish];
        }
        self.phase = Phase::Waiting {
            deadline_ms: now_ms + CLOSE_BOUND_MS,
        };
        vec![CloseStep::EndSession]
    }

    /// The core reported that the session failed or ended. A window that was not asked to
    /// close stays, to say why.
    pub fn session_over(&mut self) -> Option<CloseStep> {
        if !matches!(self.phase, Phase::Waiting { .. }) {
            return None;
        }
        self.phase = Phase::Finished;
        Some(CloseStep::Finish {
            is_timed_out: false,
        })
    }

    pub fn tick(&mut self, now_ms: u64) -> Option<CloseStep> {
        match self.phase {
            Phase::Waiting { deadline_ms } if now_ms >= deadline_ms => {
                self.phase = Phase::Finished;
                Some(CloseStep::Finish { is_timed_out: true })
            }
            _ => None,
        }
    }

    pub fn is_closing(&self) -> bool {
        self.phase != Phase::Open
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DONE: CloseStep = CloseStep::Finish {
        is_timed_out: false,
    };

    #[test]
    fn closing_waits_for_the_core_at_most_five_seconds() {
        let mut closing = Closing::default();
        assert_eq!(
            closing.session_over(),
            None,
            "a failed session's window stays"
        );
        assert!(!closing.is_closing());
        assert_eq!(closing.request(1_000, true, false), [CloseStep::EndSession]);
        assert!(closing.is_closing());
        assert_eq!(closing.request(1_100, true, false), [], "asked once");
        assert_eq!(closing.tick(5_999), None);
        assert_eq!(closing.session_over(), Some(DONE));
        assert_eq!(closing.tick(9_000), None, "finished once");

        let mut silent = Closing::default();
        silent.request(1_000, true, false);
        assert_eq!(
            silent.tick(6_000),
            Some(CloseStep::Finish { is_timed_out: true })
        );
        assert_eq!(silent.session_over(), None);

        let mut over = Closing::default();
        assert_eq!(over.request(0, true, true), [CloseStep::EndSession, DONE]);
        let mut empty = Closing::default();
        assert_eq!(empty.request(0, false, false), [DONE]);
    }
}
