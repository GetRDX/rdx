//! The home window's told lines outside a hub surface: each Computers row's one join line (its
//! connecting, opened or failure sentence) and the pairing sheet's working or failure line.
//! Each is held as every live region is ([`crate::live`]): drawn at once, and given to the
//! accessibility tree only once the keyboard has settled after its last move, so a line that
//! appears as the keyboard moves is not lost behind the move. They are judged as the window
//! draws, before it paints, and the painter reads what was judged.

use super::Home;
use crate::kit::Voice;
use crate::list::ListView;
use crate::live::{self, HeldLines, HeldWords, Keyboard, Speak};
use gpui::{Context, Window};
use rdx_app_chrome::connect::{self, RowShows};
use rdx_app_chrome::home::action_for;
use rdx_words::app_shell;
use std::collections::HashMap;

/// What the home window's told lines last gave the reader, and how this drawing voices them.
#[derive(Default)]
pub(super) struct ToldLines {
    rows: HeldLines<String>,
    /// HOST-SUPPLIED in part (a failure sentence); never logged.
    pairing: HeldWords,
    row_voices: HashMap<String, Voice>,
    pairing_voice: Option<Voice>,
}

impl ToldLines {
    /// How this drawing voices the join line under the row `row_id`.
    pub(super) fn row(&self, row_id: &str) -> Voice {
        self.row_voices.get(row_id).copied().unwrap_or(Voice::Held)
    }

    /// How this drawing voices the pairing sheet's working or failure line.
    pub(super) fn pairing(&self) -> Voice {
        self.pairing_voice.unwrap_or(Voice::Held)
    }
}

/// The words of a row's join line, the one `join_line` draws: its progress, the line of a join
/// handed to its session window, or its failure; None where it draws none.
pub(super) fn join_words(shows: &RowShows) -> Option<&str> {
    shows.connecting.or(shows.opened).or_else(|| {
        shows
            .failure
            .as_ref()
            .map(|failure| failure.sentence.as_str())
    })
}

/// The words of the pairing sheet's told line: the core's failure sentence, else Working while
/// the code is with the host. The two do not stand together (a failure ends the wait, and only
/// a new entry, which clears the failure, sends a code again).
pub(super) fn pairing_words(failure: Option<&str>, is_pairing: bool) -> Option<&str> {
    failure.or(is_pairing.then_some(app_shell::WORKING))
}

fn voice_of(speak: Option<&Speak>) -> Voice {
    match speak {
        Some(Speak::Now) => Voice::Told,
        Some(Speak::Later(_)) | None => Voice::Held,
    }
}

impl Home {
    /// Judges this drawing's told lines once whatever this drawing does to the keyboard is
    /// done, and wakes the window for those that wait. `view` is what the Computers list draws;
    /// a row it does not draw, and a sheet that is closed, are forgotten.
    pub(super) fn judge_told_lines(
        &mut self,
        view: &ListView,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let at = Keyboard::moment(window, cx);
        let is_list_drawn =
            super::paint::shows_computers(self.page) && matches!(view, ListView::Sections { .. });
        let shown: Vec<(String, RowShows)> = if is_list_drawn {
            self.list
                .shown()
                .iter()
                .flat_map(|section| &section.rows)
                .map(|row| {
                    let shows = connect::row_shows(&action_for(row), self.connects.state(&row.id));
                    (row.id.clone(), shows)
                })
                .collect()
        } else {
            Vec::new()
        };
        let lines = shown
            .iter()
            .filter_map(|(id, shows)| Some((id.clone(), join_words(shows)?)));
        let judged = self.told_lines.rows.speak(lines, at);
        live::wake(&judged.wake(), at, window, cx);
        let row_voices = shown
            .iter()
            .map(|(id, _)| (id.clone(), voice_of(judged.of(id))))
            .collect();
        let face = self.pairings.face();
        let words = face
            .as_ref()
            .and_then(|face| pairing_words(face.failure, face.is_pairing));
        let spoken = self.told_lines.pairing.speak(words, at);
        live::wake(&spoken, at, window, cx);
        self.told_lines.row_voices = row_voices;
        self.told_lines.pairing_voice = Some(voice_of(Some(&spoken)));
    }
}
