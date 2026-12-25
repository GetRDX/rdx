//! What the pairing sheet shows and allows, from the states the core reports.
//!
//! The core's states name no sheet. So a sheet that was dismissed is kept until the core has
//! ended it ([`PairingSheet::blocks_new_sheet`]): beginning the next one earlier would let
//! the first one's `cancelled` end the second.

use rdx_viewer_core::facade::PairingState;
use std::fmt;
use zeroize::{Zeroize, Zeroizing};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// The sheet is made; the field has not reported itself.
    Opening,
    Entering,
    /// The code is with the host.
    Pairing,
    /// The host did not take the code; the field is empty and takes another.
    Failed,
    Over,
}

#[derive(Clone, PartialEq, Eq)]
pub struct PairingSheet {
    phase: Phase,
    /// SECRET: the typed pairing code, wiped on failure, completion, dismiss, or drop.
    shown: Zeroizing<String>,
    is_complete: bool,
    failure: Option<String>,
    is_dismissed: bool,
}

impl fmt::Debug for PairingSheet {
    /// The typed pairing code is redacted so it never leaks into logs or panic messages.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairingSheet")
            .field("phase", &self.phase)
            .field("shown", &"<secret>")
            .field("is_complete", &self.is_complete)
            .field("failure", &self.failure)
            .field("is_dismissed", &self.is_dismissed)
            .finish()
    }
}

impl PairingSheet {
    pub fn new() -> PairingSheet {
        PairingSheet {
            phase: Phase::Opening,
            shown: Zeroizing::new(String::new()),
            is_complete: false,
            failure: None,
            is_dismissed: false,
        }
    }

    pub fn shown(&self) -> &str {
        &self.shown
    }

    pub fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }

    /// Keys are sent to the core only once the field has said it is open, and not while a
    /// code is with the host.
    pub fn accepts_input(&self) -> bool {
        matches!(self.phase, Phase::Entering | Phase::Failed)
    }

    /// Only a code the core calls complete, and only from a field that reported it.
    pub fn can_submit(&self) -> bool {
        self.phase == Phase::Entering && self.is_complete
    }

    pub fn is_over(&self) -> bool {
        self.phase == Phase::Over
    }

    pub fn is_visible(&self) -> bool {
        !self.is_over() && !self.is_dismissed
    }

    pub fn blocks_new_sheet(&self) -> bool {
        !self.is_over()
    }

    pub fn receive(&mut self, state: PairingState) {
        if self.is_over() {
            return;
        }
        match state {
            PairingState::Entering { shown, is_complete } => {
                self.shown.zeroize();
                self.shown = Zeroizing::new(shown);
                self.is_complete = is_complete;
                self.failure = None;
                self.phase = Phase::Entering;
            }
            PairingState::Pairing => self.phase = Phase::Pairing,
            PairingState::Failed { sentence } => {
                self.shown.zeroize();
                self.is_complete = false;
                self.failure = Some(sentence);
                self.phase = Phase::Failed;
            }
            PairingState::Paired | PairingState::Cancelled => {
                self.shown.zeroize();
                self.is_complete = false;
                self.phase = Phase::Over;
            }
        }
    }

    pub fn dismiss(&mut self) {
        self.shown.zeroize();
        self.is_complete = false;
        self.is_dismissed = true;
    }
}

impl Default for PairingSheet {
    fn default() -> Self {
        PairingSheet::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entering(shown: &str, is_complete: bool) -> PairingState {
        PairingState::Entering {
            shown: shown.to_owned(),
            is_complete,
        }
    }

    #[test]
    fn nothing_is_sent_before_the_field_has_reported_itself() {
        let mut sheet = PairingSheet::new();
        assert!(!sheet.accepts_input());
        assert!(!sheet.can_submit());
        sheet.receive(entering("", false));
        assert!(sheet.accepts_input());
        assert!(!sheet.can_submit());
    }

    #[test]
    fn only_a_complete_code_can_be_sent_and_the_host_is_then_waited_for() {
        let mut sheet = PairingSheet::new();
        sheet.receive(entering("ABCD-EFGH", true));
        assert!(sheet.can_submit());
        assert_eq!(sheet.shown(), "ABCD-EFGH");
        sheet.receive(PairingState::Pairing);
        assert!(!sheet.can_submit());
        assert!(!sheet.accepts_input());
    }

    #[test]
    fn a_failed_code_leaves_an_empty_field_that_takes_another_and_the_sentence_until_it_is_typed() {
        let mut sheet = PairingSheet::new();
        sheet.receive(entering("ABCD-EFGH", true));
        sheet.receive(PairingState::Pairing);
        sheet.receive(PairingState::Failed {
            sentence: "It failed".to_owned(),
        });
        assert_eq!(sheet.failure(), Some("It failed"));
        assert_eq!(sheet.shown(), "");
        assert!(sheet.accepts_input());
        assert!(
            !sheet.can_submit(),
            "the old code is gone; nothing is complete until the core says so"
        );
        sheet.receive(entering("A", false));
        assert_eq!(sheet.failure(), None);
    }

    #[test]
    fn paired_and_cancelled_end_the_sheet_and_nothing_after_them_reopens_it() {
        for end in [PairingState::Paired, PairingState::Cancelled] {
            let mut sheet = PairingSheet::new();
            sheet.receive(entering("", false));
            sheet.receive(end);
            assert!(sheet.is_over());
            assert!(!sheet.is_visible());
            sheet.receive(entering("A", false));
            assert!(sheet.is_over());
            assert!(!sheet.accepts_input());
        }
    }

    /// The core's events name no sheet, so the next one waits until the dismissed one has
    /// ended: its `cancelled` would otherwise end the new sheet.
    #[test]
    fn a_dismissed_sheet_hides_at_once_but_blocks_the_next_until_the_core_has_ended_it() {
        let mut sheet = PairingSheet::new();
        sheet.receive(entering("AB", false));
        assert!(sheet.is_visible());
        sheet.dismiss();
        assert!(!sheet.is_visible());
        assert!(sheet.blocks_new_sheet());
        sheet.receive(PairingState::Cancelled);
        assert!(!sheet.blocks_new_sheet());
    }

    #[test]
    fn debug_redacts_the_code_and_end_or_dismiss_clears_it() {
        for end in [PairingState::Paired, PairingState::Cancelled] {
            let mut sheet = PairingSheet::new();
            sheet.receive(entering("ABCD-EFGH", true));
            let formatted = format!("{sheet:?}");
            assert!(!formatted.contains("ABCD"), "{formatted}");
            assert!(!formatted.contains("EFGH"), "{formatted}");
            sheet.receive(end);
            assert!(sheet.shown().is_empty());
            assert!(!sheet.can_submit());
        }
        let mut dismissed = PairingSheet::new();
        dismissed.receive(entering("WXYZ-2345", true));
        dismissed.dismiss();
        assert!(dismissed.shown().is_empty());
        assert!(!dismissed.can_submit());
    }
}
