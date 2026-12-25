//! The saved pairings the command palette offers after `/forget ` and `/name `.
//!
//! Both commands take a pairing's id, which says nothing to a person. So the palette lists
//! the pairings as the interface calls them, and what is typed narrows the list: by the
//! beginning of an id, or by any part of a name. Choosing one puts its id where the command
//! needs it and runs nothing. The command is still read by the CLI's own parser and its id
//! resolved by the CLI's own matching, so every refusal stays what it was. A name here is
//! for a person to read and chooses nothing by itself: the id that is filled in does.
//!
//! Tab and Enter choose after both commands, and Enter on either command alone goes on to
//! the list. That is safe because nothing is changed by the Enter after a choice: an id
//! that was filled in leads `/forget` to the card that asks first, and `/name` to the card
//! that asks for the name. A name is cleared only by `/name <id> --clear`, or in that card
//! by a field a person emptied.
use super::names;
use super::palette;
use super::state::{PaletteState, State};
use crate::devices::{is_id_prefix, Status};

/// One saved pairing as the palette offers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    /// The id the command takes.
    pub id: String,
    /// What a card calls the pairing: its name, or the label of one without a name.
    pub name: String,
    /// Which way the pairing goes, in the Pairings tab's short words. A computer that is
    /// saved both ways has one id, and so one choice, which says [`BOTH_WAYS`].
    pub direction: &'static str,
}

/// The direction of a computer that controls this one and is also a host this one joins.
/// The tab has a row for each; one row here has no room for both of their words.
pub const BOTH_WAYS: &str = "both ways";

/// The pairings a command can still act on, each id once, in the Pairings tab's order. None
/// while the tab has no list that a command would go by.
fn live(state: &State) -> Vec<Choice> {
    let load = &state.pairings.load;
    if load.error.is_some() || !load.is_loaded {
        return Vec::new();
    }
    let mut choices: Vec<Choice> = Vec::new();
    let rows = state.pairings.items.iter();
    for row in rows.filter(|row| row.saved.status != Status::Forgotten) {
        match choices.iter_mut().find(|choice| choice.id == row.id) {
            Some(listed) => listed.direction = BOTH_WAYS,
            None => choices.push(Choice {
                id: row.id.clone(),
                name: names::called(state, &row.id).unwrap_or_default(),
                direction: row.role(),
            }),
        }
    }
    choices
}

/// The pairings the palette offers for `input`: those that fit what is typed for a pairing
/// there. None where the input is not at the place for one (`palette::pairing_place`).
pub fn offered(state: &State, input: &str) -> Vec<Choice> {
    let Some(place) = palette::pairing_place(input) else {
        return Vec::new();
    };
    let typed = place.typed.to_lowercase();
    let fits = |choice: &Choice| {
        choice.id.starts_with(&typed) || choice.name.to_lowercase().contains(&typed)
    };
    live(state).into_iter().filter(fits).collect()
}

/// What Enter does in the palette.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Enter {
    /// Runs what is typed, or the highlighted command.
    Runs,
    /// The command takes a saved pairing and none is typed: the prompt goes on to this
    /// input, behind which the pairings are listed.
    Lists(String),
    /// Puts the id of the highlighted pairing in the prompt.
    FillsIn,
}

/// What Enter does with `palette` as it stands, where `offered` are the pairings offered
/// for its input. On a command that takes a pairing, typed alone or highlighted, it goes on
/// to the pairings in place of answering with the usage, while there are any to list.
pub fn enter(state: &State, offered: &[Choice], palette: &PaletteState) -> Enter {
    if fills_in(offered, &palette.input) {
        return Enter::FillsIn;
    }
    let listing = palette::before_pairing(&palette.input, palette.selected);
    let listing = listing.filter(|input| !self::offered(state, input).is_empty());
    listing.map_or(Enter::Runs, Enter::Lists)
}

/// Whether Enter takes the highlighted one of `offered`, the pairings offered for `input`,
/// in place of running what is typed. It does while what is typed is not the id of a
/// pairing that is offered: nothing, part of a name, or too little to be an id as
/// `rdx devices` takes one. A name can be made of the characters an id is made of ("Cafe"),
/// so what is typed counts as an id only where the id of an offered pairing begins with it.
/// Such an id is run as it stands, as it always was, and so is one that fits no pairing,
/// for which nothing is offered: an id that fits none or several is still answered so.
fn fills_in(offered: &[Choice], input: &str) -> bool {
    let is_offered_id = |place: palette::PairingPlace| {
        let typed = place.typed.to_lowercase();
        is_id_prefix(&typed) && offered.iter().any(|choice| choice.id.starts_with(&typed))
    };
    let place = palette::pairing_place(input);
    !offered.is_empty() && !place.is_some_and(is_offered_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::{Pairing, Relationship};
    use crate::tui::model::PairingRow;
    use ratatui::layout::Size;
    use std::time::Instant;

    fn pairing(id: &str, relationship: Relationship, name: Option<&str>) -> PairingRow {
        PairingRow::from_pairing(&Pairing {
            id: id.into(),
            relationship,
            status: Status::Paired,
            address: None,
            name: name.map(str::to_owned),
            name_kind: None,
            reported_name: None,
            handle: None,
        })
    }

    /// Two hosts whose ids begin alike, a computer saved both ways, and a pairing that was
    /// forgotten.
    fn state() -> State {
        use Relationship::{ControlsThisComputer, JoinableHost};
        let mut state = State::new(Instant::now(), Size::new(80, 24));
        let mut forgotten = pairing("dddd00000000", JoinableHost, None);
        forgotten.saved.status = Status::Forgotten;
        state.pairings.items = vec![
            pairing("a1b2c3d4e5f6", JoinableHost, Some("Studio")),
            pairing("a1b2ffff0000", JoinableHost, None),
            pairing("77aa00000000", ControlsThisComputer, Some("Synthetic den")),
            pairing("77aa00000000", JoinableHost, Some("Synthetic den")),
            forgotten,
        ];
        state.pairings.load.is_loaded = true;
        state
    }

    fn offered_ids(state: &State, input: &str) -> Vec<String> {
        let choices = offered(state, input);
        choices.into_iter().map(|choice| choice.id).collect()
    }

    #[test]
    fn the_saved_pairings_are_offered_once_each_with_their_name_and_which_way_they_go() {
        let state = state();
        for input in ["forget ", "/name "] {
            let shown: Vec<(String, String, &str)> = offered(&state, input)
                .into_iter()
                .map(|choice| (choice.id, choice.name, choice.direction))
                .collect();
            let row = |id: &str, name: &str, direction| (id.to_owned(), name.to_owned(), direction);
            assert_eq!(
                shown,
                [
                    row("a1b2c3d4e5f6", "Studio", "joined host"),
                    row("a1b2ffff0000", "Unnamed host", "joined host"),
                    row("77aa00000000", "Synthetic den", "both ways"),
                ],
                "{input}"
            );
        }
    }

    #[test]
    fn what_is_typed_narrows_the_pairings_by_the_beginning_of_an_id_or_by_part_of_a_name() {
        let state = state();
        let both = ["a1b2c3d4e5f6", "a1b2ffff0000"];
        for (input, expected) in [
            ("forget a1", &both[..]),
            ("forget A1B2", &both[..]),
            ("forget a1b2c", &both[..1]),
            ("name stu", &both[..1]),
            ("forget DEN", &["77aa00000000"][..]),
            ("forget unnamed", &both[1..]),
            ("forget zzzz", &[][..]),
            // `/forget` takes nothing but the pairing, so a name is typed with its spaces.
            ("forget synthetic den", &["77aa00000000"][..]),
            ("forget Synthetic  DEN ", &["77aa00000000"][..]),
            ("forget a1b2 ", &both[..]),
            ("forget synthetic studio", &[][..]),
            // Not at the place for a pairing: the command is still typed, or the nickname
            // that `/name` goes on to has begun.
            ("forge", &[][..]),
            ("forget", &[][..]),
            ("name a1b2 ", &[][..]),
            ("name synthetic den", &[][..]),
            ("name a1b2c3d4e5f6 Loft", &[][..]),
            ("untrack a1", &[][..]),
        ] {
            assert_eq!(offered_ids(&state, input), expected, "{input:?}");
        }
    }

    #[test]
    fn nothing_is_offered_while_the_saved_pairings_are_not_what_a_command_would_go_by() {
        let mut loading = state();
        loading.pairings.load.is_loaded = false;
        assert!(offered(&loading, "forget ").is_empty());
        let mut failed = state();
        failed.pairings.load.error = Some("Synthetic failure.".into());
        assert!(offered(&failed, "forget ").is_empty());
    }

    /// What Enter does for `input` with the first row highlighted.
    fn enter_on(state: &State, input: &str) -> Enter {
        let palette = PaletteState {
            input: input.into(),
            selected: 0,
        };
        enter(state, &offered(state, input), &palette)
    }

    #[test]
    fn enter_takes_the_highlighted_pairing_while_no_id_is_typed_and_runs_an_id() {
        let mut state = state();
        let cafe = pairing("0e0e00000000", Relationship::JoinableHost, Some("Cafe"));
        state.pairings.items.push(cafe);
        for (input, expected) in [
            ("forget ", Enter::FillsIn),
            ("forget stu", Enter::FillsIn),
            ("forget synthetic den", Enter::FillsIn),
            ("forget a1", Enter::FillsIn),
            ("name ", Enter::FillsIn),
            ("name stu", Enter::FillsIn),
            ("name a1", Enter::FillsIn),
            // A name made of the characters of an id is a name still: no offered id begins
            // with it, and run as an id it would fit no pairing.
            ("forget cafe", Enter::FillsIn),
            ("name CAFE", Enter::FillsIn),
            // An id is run as typed, whether it names one pairing, several or none.
            ("forget a1b2", Enter::Runs),
            ("name A1B2", Enter::Runs),
            ("forget a1b2c3d4e5f6", Enter::Runs),
            ("forget ffff", Enter::Runs),
            // Nothing is offered, so there is nothing to take.
            ("forget zzzz", Enter::Runs),
            ("name a1b2c3 Loft", Enter::Runs),
        ] {
            assert_eq!(enter_on(&state, input), expected, "{input:?}");
        }
        // Where the id of another pairing does begin so, what is typed is that id.
        let by_id = pairing("cafe00000000", Relationship::JoinableHost, None);
        state.pairings.items.push(by_id);
        assert_eq!(offered(&state, "forget cafe").len(), 2);
        assert_eq!(enter_on(&state, "forget cafe"), Enter::Runs);
    }

    /// Enter goes on to the pairings for the command it would otherwise run, and for no
    /// other. The reducer's tests hold what the keys then do.
    #[test]
    fn enter_goes_on_to_the_pairings_only_for_the_command_it_would_run() {
        let state = state();
        let on = |input: &str, selected| {
            let input = input.to_owned();
            enter(&state, &[], &PaletteState { input, selected })
        };
        // A command named in full is the one Enter runs, whichever row is highlighted.
        for selected in [0, 1] {
            assert_eq!(on("name", selected), Enter::Lists("name ".into()));
        }
        // A command that takes something else answers with its usage, as before.
        assert_eq!(on("untrack", 0), Enter::Runs);
        // An empty prompt runs nothing, also with the row of `/forget` highlighted.
        let rows = palette::matches("");
        let forget = rows.iter().position(|entry| entry.name == "forget");
        assert_eq!(on("", forget.unwrap()), Enter::Runs);
    }
}
