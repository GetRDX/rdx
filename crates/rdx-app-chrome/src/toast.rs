//! When the poor-connection toast shows and when it leaves (viewer shell design, section 5).
//!
//! One at a time: a newer one replaces the shown one. It waits while a mouse button is held
//! and appears at the release, it stays 8 s of the time the pointer is not over it, and the
//! core withdrawing the condition removes it. Times are the shell's monotonic milliseconds.

/// How long a toast stays, not counting the time the pointer is over it.
pub const SHOWN_FOR_MS: u64 = 8000;

#[derive(Debug, Default)]
pub struct ToastRules {
    visible: Option<u64>,
    pending: Option<u64>,
    shown_for_ms: u64,
    last: Option<(u64, bool)>,
}

impl ToastRules {
    /// The toast that shows now.
    pub fn visible(&self) -> Option<u64> {
        self.visible
    }

    /// Whether a toast shows or waits to: time still moves it.
    pub fn is_active(&self) -> bool {
        self.pending.is_some() || self.visible.is_some()
    }

    /// A toast to show, at the next release of the mouse buttons.
    pub fn show(&mut self, id: u64) {
        self.pending = Some(id);
    }

    /// The core no longer holds the condition: the toast goes, shown or not yet.
    pub fn withdraw(&mut self) {
        self.pending = None;
        self.visible = None;
    }

    pub fn update(&mut self, now_ms: u64, is_pointer_over: bool, is_button_held: bool) {
        // Time counts while the pointer was not over it; a clock that went back adds none.
        if let (Some(_), Some((last, false))) = (self.visible, self.last) {
            self.shown_for_ms += now_ms.saturating_sub(last);
        }
        self.last = Some((now_ms, is_pointer_over));
        if self.visible.is_some() && self.shown_for_ms >= SHOWN_FOR_MS {
            self.visible = None;
        }
        if let Some(id) = self.pending.filter(|_| !is_button_held) {
            self.visible = Some(id);
            self.pending = None;
            self.shown_for_ms = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules_after(steps: &[(u64, bool, bool)], show: Option<u64>) -> ToastRules {
        let mut toast = ToastRules::default();
        if let Some(id) = show {
            toast.show(id);
        }
        for (now, over, held) in steps {
            toast.update(*now, *over, *held);
        }
        toast
    }

    /// A drag belongs to the remote desktop, so the toast waits for the release; it then
    /// stays eight seconds of the time the pointer is not over it.
    #[test]
    fn a_toast_waits_for_a_release_stays_eight_seconds_and_is_held_by_the_pointer() {
        let mut toast = ToastRules::default();
        toast.show(1);
        toast.update(10, false, true);
        assert_eq!(
            toast.visible(),
            None,
            "a drag belongs to the remote desktop"
        );
        toast.update(1000, false, false);
        assert_eq!(toast.visible(), Some(1));
        toast.update(5000, true, false);
        toast.update(9000, true, false);
        assert_eq!(toast.visible(), Some(1), "the pointer over it holds it");
        toast.update(9500, false, false);
        toast.update(13_499, false, false);
        assert_eq!(toast.visible(), Some(1));
        toast.update(13_501, false, false);
        assert_eq!(toast.visible(), None);
    }

    #[test]
    fn a_toast_is_active_from_its_request_until_it_has_stayed_its_time_or_is_withdrawn() {
        let mut toast = ToastRules::default();
        assert!(!toast.is_active());
        toast.show(1);
        assert!(toast.is_active());
        toast.update(0, false, false);
        toast.update(7000, false, false);
        assert!(toast.is_active());
        toast.update(8100, false, false);
        assert!(!toast.is_active());
        toast.show(2);
        toast.withdraw();
        assert!(!toast.is_active());
    }

    #[test]
    fn a_newer_toast_replaces_the_shown_one_and_starts_its_time_again() {
        let mut toast = rules_after(&[(0, false, false), (7000, false, false)], Some(1));
        toast.show(2);
        toast.update(7100, false, false);
        assert_eq!(toast.visible(), Some(2));
        toast.update(14_000, false, false);
        assert_eq!(toast.visible(), Some(2));
        toast.withdraw();
        assert_eq!(toast.visible(), None);
    }

    #[test]
    fn a_withdrawn_toast_that_was_waiting_never_shows() {
        let mut toast = ToastRules::default();
        toast.show(3);
        toast.update(0, false, true);
        toast.withdraw();
        toast.update(100, false, false);
        assert_eq!(toast.visible(), None);
    }

    #[test]
    fn a_clock_that_runs_backwards_adds_no_time() {
        let mut toast = rules_after(&[(5000, false, false), (4000, false, false)], Some(1));
        toast.update(11_999, false, false);
        assert_eq!(
            toast.visible(),
            Some(1),
            "7999 ms since the clock went back"
        );
        toast.update(12_001, false, false);
        assert_eq!(toast.visible(), None);
    }
}
