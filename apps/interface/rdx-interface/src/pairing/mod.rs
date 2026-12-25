//! The pairing sheet: the one-time code another computer's host shows, typed after a press of
//! that computer's Pair in the home list.
//!
//! The viewer core owns the pairing store and the interface only borrows it (binding design
//! D-2, `docs/superpowers/specs/CONTRACTS.md`): nothing here opens, reads, writes or keeps the
//! store or any pairing, and nothing here decides that a pairing happened. Every key goes to the
//! core's [`PairingEntry`](rdx_viewer_core::facade::PairingEntry), on a thread of its own
//! ([`entry`]), and the sheet shows only what the core reports
//! ([`PairingState`](rdx_viewer_core::facade::PairingState)), read by the shared rules of
//! [`rdx_app_chrome::pairing::PairingSheet`] ([`state`]). Nothing typed is logged, kept beyond
//! what the core reports the field shows, or put anywhere but those calls.

pub mod entry;
pub mod hold;
pub mod paint;
pub mod paired;
pub mod state;
#[cfg(test)]
mod tests;

use crate::a11y::spelled;
use rdx_app_chrome::connect::ConnectState;
use rdx_app_chrome::home::RowAction;
use rdx_words::{app, app_shell, interface};
use state::Face;

/// The most bytes of one typed key's text, and of a paste, the sheet passes to the core.
pub const KEY_MOST_BYTES: usize = 64;
pub const PASTE_MOST_BYTES: usize = 256;

/// The hyphen the core puts into the field by itself: not a character the person typed.
const SEPARATOR: char = '-';

/// What a screen reader is told the field holds: the characters typed, spelled out, then how
/// many there are, in the core's words; the hyphen is not counted. The code is no secret from
/// the person typing it: the host shows it on its screen to be read.
pub fn spoken_code(shown: &str, is_complete: bool) -> String {
    let entered = shown.chars().filter(|&c| c != SEPARATOR).count();
    let progress = app_shell::code_entry_progress(entered, is_complete);
    if entered == 0 {
        return progress;
    }
    format!("{}, {progress}", spelled(shown))
}

/// What a press of Pair finds of its row as the directory has it now (`None`: the row is gone):
/// a row to pair, or why it no longer is one, said on the row's line as a refused Connect is.
/// None of these lines offers Retry: the row's button is what the person presses again.
pub fn to_pair(action: Option<&RowAction>) -> Result<(), ConnectState> {
    let refused = |sentence: &str| ConnectState::Failed {
        sentence: sentence.to_owned(),
        can_retry: false,
    };
    match action {
        Some(RowAction::Pair) => Ok(()),
        None => Err(refused(interface::ROW_GONE)),
        Some(RowAction::ShowRefusal(sentence)) => Err(refused(sentence)),
        Some(RowAction::Connect(_)) => Err(refused(interface::ALREADY_PAIRED)),
        Some(RowAction::None) => Err(refused(app::PAIRING_NOT_STARTED)),
    }
}

/// The code field's name: the sheet's title, then what [`spoken_code`] says it holds.
///
/// The field stays a `Role::Group` (on macOS an AXGroup), not a text field, so that no screen
/// reader's own text editing (its key echo, its caret commands, a value it would try to set)
/// works against the sheet's key handling, which hands every key to the core. VoiceOver reads
/// no group's AXValue, though, so with the progress as the field's value it heard only the
/// title on focus (the sheet's first focus, Tab back to it). A name is read on focus by
/// VoiceOver, Narrator and Orca alike, so the progress is in the name, and the field carries no
/// value of its own, which UIA's Value pattern would read a second time. Each change while
/// typing is announced by [`announced_progress`].
///
/// One channel per moment: while the field has the keyboard its name holds the progress it had
/// as focus came ([`state::Pairings::note_focus`]), because Orca (and Narrator) speak a focused
/// element's new name, which said each key a second time after the live region. Focus that
/// leaves and comes back (Tab, the sheet reopening) takes the progress again. After a refusal
/// empties the field the held name stays until focus moves; the refusal's sentence is heard.
pub fn field_name(face: &Face) -> String {
    if let Some(held) = face.held_name {
        return held.to_owned();
    }
    format!(
        "{}, {}",
        app::enter_code(face.name),
        spoken_code(face.shown, face.is_complete)
    )
}

/// What the field's told live region says (assertive on AT-SPI and UIA; macOS says every live
/// region at high priority, `vendor/PATCHES.md`): the progress once a key was typed into this
/// sheet, so each key, Backspace and paste is heard as it changes. None, and so no region, as the
/// sheet opens, where the field's name says it as focus lands and an announcement would cut that
/// off, and after the host refused a code, where the refusal's own live sentence is what is heard.
/// The region is the field's own child, so the code is announced only while the sheet is open.
pub fn announced_progress(face: &Face) -> Option<String> {
    face.has_typed
        .then(|| spoken_code(face.shown, face.is_complete))
}
