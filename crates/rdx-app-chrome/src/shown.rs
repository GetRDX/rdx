//! What the app tells its single instance of the windows it shows (`rdx_app::instance`): how
//! many are open, which keeps the app, and how many show a session that has not ended, which
//! also keeps it from giving way to another build's launch. The macOS app counts the same
//! (`AppShell.swift`, `openGuestWindow`).

/// The windows the app shows now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Shown {
    /// Session windows, and those of them whose session has not ended.
    pub sessions: usize,
    pub running_sessions: usize,
    /// Guest windows, and those of them whose session is not over.
    pub guests: usize,
    pub running_guests: usize,
    /// A guest link's questions.
    pub prompts: usize,
}

impl Shown {
    /// How many windows are open, and how many of them show a session that has not ended.
    pub fn counts(&self) -> (u32, u32) {
        let open = self
            .sessions
            .saturating_add(self.guests)
            .saturating_add(self.prompts);
        let running = self.running_sessions.saturating_add(self.running_guests);
        (counted(open), counted(running))
    }
}

fn counted(windows: usize) -> u32 {
    u32::try_from(windows).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A guest window whose session is not over is a running session, as a session window's
    /// is: an app showing only that does not give way to another build's launch, which would
    /// end the guest's session. One whose session ended and a question keep the app
    /// only as open windows.
    #[test]
    fn a_live_guest_window_counts_as_a_running_session() {
        let guest = |running_guests| Shown {
            guests: 1,
            running_guests,
            ..Shown::default()
        };
        assert_eq!(guest(1).counts(), (1, 1), "a live guest window");
        assert_eq!(
            guest(0).counts(),
            (1, 0),
            "a guest window whose session ended"
        );
        let prompt = Shown {
            prompts: 1,
            ..Shown::default()
        };
        assert_eq!(prompt.counts(), (1, 0), "a question");
        let all = Shown {
            sessions: 2,
            running_sessions: 1,
            guests: 2,
            running_guests: 1,
            prompts: 1,
        };
        assert_eq!(all.counts(), (5, 2));
    }
}
