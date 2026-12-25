//! The pairing sheets as the home window keeps them, from the core's states alone.
//!
//! One sheet is shown at a time. The core's states name no sheet, so a sheet the person closed
//! is kept, hidden, until the core has ended it ([`PairingSheet::blocks_new_sheet`]): a sheet
//! begun earlier would take the first one's `Cancelled` for its own end. A Pair pressed
//! meanwhile shows a sheet that could not begin, whose Retry begins it once the first has ended.
//!
//! Each begun sheet has a number of its own, which its entry's thread names when the core
//! refused to begin it, so that word reaches only that sheet. Nothing here waits or reads a
//! clock.

use super::{KEY_MOST_BYTES, PASTE_MOST_BYTES};
use rdx_app_chrome::pairing::PairingSheet;
use rdx_viewer_core::facade::PairingState;
use rdx_words::app;
use zeroize::Zeroizing;

/// The code is printed as its length only, as the core's `PairingState` prints it.
impl std::fmt::Debug for Face<'_> {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.debug_struct("Face")
            .field("name", &self.name)
            .field("shown", &format_args!("<{} hidden>", self.shown.len()))
            .field("is_complete", &self.is_complete)
            .field("has_typed", &self.has_typed)
            .field("is_name_held", &self.held_name.is_some())
            .field("accepts_input", &self.accepts_input)
            .field("can_submit", &self.can_submit)
            .field("is_pairing", &self.is_pairing)
            .field("failure", &self.failure)
            .field("is_not_started", &self.is_not_started)
            .finish()
    }
}

/// What the person asked of the field, to pass to the core's entry.
pub enum Typing {
    Key(Zeroizing<String>),
    Paste(Zeroizing<String>),
    Backspace,
    Submit,
}

/// One sheet, from the press of Pair until the core ends it.
struct Sheet {
    row_id: String,
    /// HOST-SUPPLIED: the computer's name as its row named it at the press.
    name: String,
    sheet: PairingSheet,
    /// Whether the code the core last reported is complete; the sheet's rules keep it only as
    /// whether it can be sent.
    is_complete: bool,
    /// The core said the code was sent and has said nothing since: it is with the host.
    is_with_host: bool,
    /// The core reported a typed character since the sheet began or the host last refused a
    /// code: the field's progress is announced from then on.
    has_typed: bool,
    /// SECRET (it holds the code typed so far): the code field's name as it took the keyboard,
    /// held while it has it.
    held_name: Option<Zeroizing<String>>,
    /// The number of the entry begun for it; None for a sheet that could not begin, which
    /// takes nothing and to which the core says nothing.
    begun: Option<u64>,
}

/// What the shown sheet draws. Its `Debug` leaves the code out.
#[derive(PartialEq, Eq)]
pub struct Face<'a> {
    /// HOST-SUPPLIED.
    pub name: &'a str,
    /// The code so far as the core reports the field shows it (`XXXX-XXXX`). SECRET: drawn
    /// and spoken only.
    pub shown: &'a str,
    pub is_complete: bool,
    /// Something was typed since the sheet began or the host last refused a code.
    pub has_typed: bool,
    /// SECRET: the code field's name as it took the keyboard, while it has it.
    pub held_name: Option<&'a str>,
    pub accepts_input: bool,
    pub can_submit: bool,
    /// The code is with the host.
    pub is_pairing: bool,
    /// The core's sentence for a code the host did not take, or that pairing could not begin.
    pub failure: Option<&'a str>,
    /// Pairing could not begin: the sheet offers Retry.
    pub is_not_started: bool,
}

/// How a sheet ended, as the core ended it.
#[derive(Debug, PartialEq, Eq)]
pub struct Ended {
    pub generation: u64,
    pub row_id: String,
    /// HOST-SUPPLIED.
    pub name: String,
    /// The core said `Paired`: the host took the code and the pairing is saved.
    pub is_paired: bool,
    /// The sheet was on screen as it ended, rather than closed by the person before.
    pub was_shown: bool,
}

/// What the core's state did.
#[derive(Debug, PartialEq, Eq)]
pub enum Told {
    /// No begun sheet waits for the core: nothing changed.
    Ignored,
    Changed,
    Ended(Ended),
}

/// The person closed the shown sheet.
#[derive(Debug, PartialEq, Eq)]
pub struct Dismissed {
    pub row_id: String,
    /// The entry to cancel, where one was begun and the core has not ended it.
    pub cancel: Option<u64>,
}

/// The sheets of one home window.
#[derive(Default)]
pub struct Pairings {
    shown: Option<Sheet>,
    /// A sheet the person closed whose entry the core has not ended yet.
    closing: Option<Sheet>,
    last_generation: u64,
}

impl Sheet {
    fn new(row_id: &str, name: &str, begun: Option<u64>) -> Self {
        Self {
            row_id: row_id.to_owned(),
            name: name.to_owned(),
            sheet: PairingSheet::new(),
            is_complete: false,
            is_with_host: false,
            has_typed: false,
            held_name: None,
            begun,
        }
    }

    fn receive(&mut self, state: PairingState) {
        match &state {
            PairingState::Entering { shown, is_complete } => {
                self.is_complete = *is_complete;
                self.is_with_host = false;
                self.has_typed |= !shown.is_empty();
            }
            PairingState::Pairing => self.is_with_host = true,
            PairingState::Failed { .. } => {
                self.is_complete = false;
                self.is_with_host = false;
                self.has_typed = false;
            }
            PairingState::Paired | PairingState::Cancelled => self.is_with_host = false,
        }
        self.sheet.receive(state);
    }

    fn face(&self) -> Face<'_> {
        let is_not_started = self.begun.is_none();
        let failure = if is_not_started {
            Some(app::PAIRING_NOT_STARTED)
        } else {
            self.sheet.failure()
        };
        Face {
            name: &self.name,
            shown: self.sheet.shown(),
            is_complete: self.is_complete,
            has_typed: self.has_typed,
            held_name: self.held_name.as_deref().map(String::as_str),
            accepts_input: !is_not_started && self.sheet.accepts_input(),
            can_submit: !is_not_started && self.sheet.can_submit(),
            is_pairing: self.is_pairing(),
            failure,
            is_not_started,
        }
    }

    /// The code is with the host: sent, and neither answered nor ended.
    fn is_pairing(&self) -> bool {
        self.begun.is_some() && !self.sheet.is_over() && self.is_with_host
    }
}

impl Pairings {
    /// Whether a sheet is on screen.
    pub fn is_open(&self) -> bool {
        self.shown.is_some()
    }

    pub fn face(&self) -> Option<Face<'_>> {
        self.shown.as_ref().map(Sheet::face)
    }

    /// Whether the shown sheet's code field has the keyboard as the window draws: as focus
    /// comes, the field's name is held at the progress it has then, until focus has left
    /// ([`super::field_name`]). Told on every drawing, so a focus that left and came back
    /// between two drawings of the sheet is one that stayed.
    pub fn note_focus(&mut self, is_field_focused: bool) {
        let Some(sheet) = self.shown.as_mut() else {
            return;
        };
        if !is_field_focused {
            sheet.held_name = None;
        } else if sheet.held_name.is_none() {
            let name = super::field_name(&sheet.face());
            sheet.held_name = Some(Zeroizing::new(name));
        }
    }

    /// The row the shown sheet was opened for.
    pub fn shown_row(&self) -> Option<&str> {
        self.shown.as_ref().map(|sheet| sheet.row_id.as_str())
    }

    /// A press of Pair on the row `row_id`, named `name`. Where a sheet is shown already,
    /// nothing changes. Otherwise the sheet is shown, and the number of the entry to begin for
    /// it is given, unless `can_begin` is false or a closed sheet still waits for the core: the
    /// sheet then could not begin and says so.
    pub fn open(&mut self, row_id: &str, name: &str, can_begin: bool) -> Option<u64> {
        if self.shown.is_some() {
            return None;
        }
        let begun = self.next_generation(can_begin);
        self.shown = Some(Sheet::new(row_id, name, begun));
        begun
    }

    /// The Retry of a sheet that could not begin: the number of the entry to begin, as
    /// [`Self::open`] gives it.
    pub fn retry(&mut self, can_begin: bool) -> Option<u64> {
        let is_unstarted = self
            .shown
            .as_ref()
            .is_some_and(|sheet| sheet.begun.is_none());
        if !is_unstarted {
            return None;
        }
        let begun = self.next_generation(can_begin)?;
        let sheet = self.shown.as_mut()?;
        *sheet = Sheet::new(&sheet.row_id, &sheet.name, Some(begun));
        Some(begun)
    }

    /// A new entry's number, where one may begin now.
    fn next_generation(&mut self, can_begin: bool) -> Option<u64> {
        let is_blocked = self
            .closing
            .as_ref()
            .is_some_and(|sheet| sheet.sheet.blocks_new_sheet());
        if !can_begin || is_blocked {
            return None;
        }
        self.last_generation += 1;
        Some(self.last_generation)
    }

    /// Whether a paste pressed while the entry numbered `pressed` was shown may go to the shown
    /// sheet's entry now that the clipboard answered: only to that same entry, as
    /// [`Self::allows`] says.
    pub fn allows_paste_from(&self, pressed: u64, typing: &Typing) -> bool {
        self.shown_generation() == Some(pressed) && self.allows(typing)
    }

    /// The number of the shown sheet's entry, where it was begun.
    pub fn shown_generation(&self) -> Option<u64> {
        self.shown.as_ref().and_then(|sheet| sheet.begun)
    }

    /// Whether `typing` may go to the shown sheet's entry now. A key or paste longer than its
    /// bound is refused, and nothing goes while the field does not take input.
    pub fn allows(&self, typing: &Typing) -> bool {
        let Some(face) = self.face() else {
            return false;
        };
        match typing {
            Typing::Key(text) => face.accepts_input && text.len() <= KEY_MOST_BYTES,
            Typing::Paste(text) => face.accepts_input && text.len() <= PASTE_MOST_BYTES,
            Typing::Backspace => face.accepts_input,
            Typing::Submit => face.can_submit,
        }
    }

    /// The core told `state` of the entry that is open: a closed sheet's, while one waits for
    /// its end, else the shown one's, where it was begun.
    pub fn told(&mut self, state: PairingState) -> Told {
        let is_paired = state == PairingState::Paired;
        let (live, was_shown) = match (&mut self.closing, &mut self.shown) {
            (Some(closing), _) => (closing, false),
            (None, Some(shown)) if shown.begun.is_some() => (shown, true),
            _ => return Told::Ignored,
        };
        live.receive(state);
        if !live.sheet.is_over() {
            return Told::Changed;
        }
        let ended = if was_shown {
            self.shown.take()
        } else {
            self.closing.take()
        };
        let Some(ended) = ended else {
            return Told::Ignored;
        };
        Told::Ended(Ended {
            generation: ended.begun.unwrap_or_default(),
            row_id: ended.row_id,
            name: ended.name,
            is_paired,
            was_shown,
        })
    }

    /// The entry numbered `generation` could not begin: no word of the core comes for it. A
    /// shown sheet says so; a closed one no longer blocks the next.
    pub fn refused(&mut self, generation: u64) {
        let is_it = |sheet: &Option<Sheet>| {
            sheet
                .as_ref()
                .is_some_and(|sheet| sheet.begun == Some(generation))
        };
        if is_it(&self.closing) {
            self.closing = None;
        }
        if is_it(&self.shown)
            && let Some(sheet) = self.shown.as_mut()
        {
            *sheet = Sheet::new(&sheet.row_id, &sheet.name, None);
        }
    }

    /// The person closed the shown sheet: it is hidden at once, and kept until the core has
    /// ended its entry.
    pub fn dismiss(&mut self) -> Option<Dismissed> {
        let mut sheet = self.shown.take()?;
        let row_id = sheet.row_id.clone();
        let Some(generation) = sheet.begun else {
            return Some(Dismissed {
                row_id,
                cancel: None,
            });
        };
        sheet.sheet.dismiss();
        self.closing = Some(sheet);
        Some(Dismissed {
            row_id,
            cancel: Some(generation),
        })
    }

    /// Forgets every sheet, as when the directory they belong to is replaced: the row of the
    /// sheet that was shown, if one was.
    pub fn clear(&mut self) -> Option<String> {
        self.closing = None;
        self.shown.take().map(|sheet| sheet.row_id)
    }
}
