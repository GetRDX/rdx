//! The key-hint bar. It lists only keys that do something on the current screen.
use super::theme::Theme;
use crate::tui::{
    host_actions::host_actions,
    model::{StatusKind, Tone},
    pairing_choices::{self, Enter},
    state::{AccessShows, NameCard, Overlay, PaletteState, State, Tab},
    tracking,
};
use ratatui::{
    layout::Rect,
    text::{Line, Span},
    widgets::Paragraph,
    Frame,
};

const QUIT_PROMPT: &str = " Press again to quit";
const QUIT_RUNNING_PROMPT: &str = " A command is still running. Press again to quit anyway.";
const CLOSING_PROMPT: &str = " Closing session… please wait";
/// A quit that waits for the host started here to confirm that it stopped.
const STOPPING_HOST_PROMPT: &str = " Stopping hosting… please wait";
/// A quit that waits for the viewer start that listening asked for to be cancelled.
const CANCELLING_PROMPT: &str = " Stopping the viewer start… please wait";
/// What a key does with the pairing the palette highlights: its id goes where the command
/// needs it, and nothing is run.
const FILL_IN: &str = "fill in id";
/// What Enter does on a command that takes a saved pairing while none is typed: the list
/// above the prompt goes on from the commands to the pairings.
const LIST_PAIRINGS: &str = "list pairings";

/// A key and what it does. Essential hints stay when the terminal is narrow.
struct Hint {
    key: &'static str,
    action: &'static str,
    is_essential: bool,
}

const fn hint(key: &'static str, action: &'static str, is_essential: bool) -> Hint {
    Hint {
        key,
        action,
        is_essential,
    }
}

/// The palette's keys. Where it offers the saved pairings, Tab puts the id of the highlighted
/// one in the prompt, and so does Enter for as long as no id is typed there. On a command
/// that takes a pairing, Enter goes on to them.
fn palette_hints(state: &State, palette: &PaletteState) -> Vec<Hint> {
    let offered = pairing_choices::offered(state, &palette.input);
    let tab = if offered.is_empty() {
        "complete"
    } else {
        FILL_IN
    };
    let enter = match pairing_choices::enter(state, &offered, palette) {
        Enter::Runs => "run",
        Enter::Lists(_) => LIST_PAIRINGS,
        Enter::FillsIn => FILL_IN,
    };
    vec![
        hint("↑↓", "choose", false),
        hint("Tab", tab, false),
        hint("Enter", enter, true),
        hint("Esc", "close", true),
    ]
}

/// The keys an open overlay answers to.
fn overlay_hints(state: &State, overlay: &Overlay) -> Vec<Hint> {
    match overlay {
        Overlay::Help => vec![hint("Esc", "close", true)],
        Overlay::Palette(palette) => palette_hints(state, palette),
        Overlay::Name(card) => name_hints(card),
        Overlay::Track(_) => vec![
            hint("↑↓", "move", false),
            hint("a", "add", true),
            hint("r", "remove", true),
            hint("Space", "toggle", false),
            hint("Esc", "close", true),
        ],
        Overlay::Settings(_) => vec![
            hint("↑↓", "move", false),
            hint("Enter", "change", true),
            hint("Esc", "close", true),
        ],
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        Overlay::Apps(_) => vec![
            hint("↑↓", "move", false),
            hint("Enter", "open", true),
            hint("Esc", "close", true),
        ],
        Overlay::Access(card) => access_hints(card.shows),
        Overlay::Confirm(_) => vec![
            hint("↑↓", "choose", false),
            hint("Enter", "select", true),
            hint("y", "confirm", false),
            hint("Esc", "cancel", true),
        ],
        Overlay::QuitSession(_) | Overlay::QuitHosting(_) | Overlay::QuitGuest(_) => vec![
            hint("↑↓", "choose", false),
            hint("Enter", "select", true),
            hint("Esc", "cancel", true),
        ],
        Overlay::Log(_) => vec![hint("↑↓", "scroll", false), hint("Esc", "close", true)],
        Overlay::Picker(_) => vec![
            hint("1-9 ↑↓", "choose", false),
            hint("Enter", "join", true),
            hint("Esc", "skip all", true),
        ],
        Overlay::Code | Overlay::SignIn(_) | Overlay::WebPassword(_) => {
            vec![hint("Enter", "submit", true), hint("Esc", "cancel", true)]
        }
        Overlay::HostQr(_) => vec![hint("Esc", "close", true), hint("Enter", "close", false)],
        Overlay::Guest => vec![hint("x", "turn off", true), hint("Esc", "close", true)],
        Overlay::HostCode { qr, .. } => {
            let mut keys = vec![hint("Esc", "close", true), hint("Enter", "close", false)];
            if qr.is_some() {
                keys.push(hint("q", "QR code", false));
            }
            keys
        }
    }
}

/// The keys of the access card. Among the devices `s` shows the lines that grant the one
/// that is selected, `S` those for every member device, and from those lines `s` leads back
/// to the devices.
fn access_hints(shows: AccessShows) -> Vec<Hint> {
    let (steps, s) = match shows {
        AccessShows::Devices => ("select", "snippet"),
        AccessShows::Snippet | AccessShows::Waiting => ("scroll", "devices"),
    };
    let mut hints = vec![hint("↑↓", steps, false), hint("s", s, true)];
    match shows {
        AccessShows::Devices => hints.push(hint("w", "wait", false)),
        AccessShows::Snippet => {}
        AccessShows::Waiting => {
            hints.push(hint("Esc", "stop waiting", true));
            return hints;
        }
    }
    hints.push(hint("r", "refresh", false));
    // After the keys that were whole in the smallest window, which it must not push out.
    if shows == AccessShows::Devices {
        hints.push(hint("S", "all", false));
    }
    hints.push(hint("Esc", "close", true));
    hints
}

/// The keys of the name card. Leaving a card that opened after a pairing cancels nothing:
/// the pairing keeps the name it got, or the one that computer reported, or stays without one.
fn name_hints(card: &NameCard) -> Vec<Hint> {
    let leaves = match card.occasion.keeps_automatic() {
        None => "cancel",
        Some(false) => "leave unnamed",
        Some(true) if card.shows_reported => "keep reported name",
        Some(true) => "keep automatic name",
    };
    let mut hints = Vec::new();
    if let Some(action) = enter_in_name_card(card, leaves) {
        hints.push(hint("Enter", action, true));
    }
    hints.push(hint("Esc", leaves, true));
    hints
}

/// What Enter does in the name card as it stands, or None where it changes nothing. It saves
/// what a person typed, never the automatic name the field was given. In a card that opened
/// after a pairing, Enter on that name or on no name does what leaving does, which keeps
/// nothing where the pairing has no automatic name. In a card asked for with `n`, a field
/// without a name clears the saved one when the person emptied it, and otherwise asks for
/// nothing.
fn enter_in_name_card(card: &NameCard, leaves: &'static str) -> Option<&'static str> {
    let is_blank = card.input.trim().is_empty();
    let is_untyped = is_blank || card.holds_suggestion();
    match card.occasion.keeps_automatic() {
        Some(true) if is_untyped => Some("keep"),
        Some(false) if is_untyped => Some(leaves),
        None if card.holds_suggestion() => Some("keep"),
        None if is_blank => (card.has_saved_name && card.is_edited).then_some("clear"),
        _ => Some("save"),
    }
}

fn listen_hint(state: &State) -> Option<Hint> {
    let action = if state.listen.is_some() {
        "stop auto-join"
    } else {
        "auto-join"
    };
    state.is_join_available.then_some(hint("w", action, false))
}

/// What `d` and Ctrl+C do to the open session. A join that has not shown its desktop yet is
/// cancelled, which is the way out the progress line's reader looks for; a session that has
/// is disconnected, also while a lost connection is asked for again.
fn stop_word(state: &State) -> &'static str {
    if state.has_progress_line() && !state.clock.has_ever_displayed {
        "cancel join"
    } else {
        "disconnect"
    }
}

/// What Enter does on the selected row of the Devices tab. On the row of a host that does
/// not allow this device it asks the host again, which is all a join of it can do until
/// its owner allows the device.
fn enter_word(state: &State) -> &'static str {
    let selected = state.selected_device();
    if selected.is_some_and(|device| device.status == StatusKind::NotAllowed) {
        "ask again"
    } else {
        "join"
    }
}

/// Linux has no RDX app to show `/stream` in.
fn has_stream_hint() -> bool {
    crate::tui::overlays::HAS_STREAM_KEY
}

fn hints(state: &State) -> Vec<Hint> {
    if let Some(overlay) = &state.overlay {
        return overlay_hints(state, overlay);
    }
    let is_session_active = state.session.is_active();
    let mut hints = match state.tab {
        Tab::Devices => {
            let mut keys = vec![hint("↑↓", "select", false)];
            if state.is_join_available {
                keys.push(hint("Enter", enter_word(state), false));
            }
            if state.is_join_available && !is_session_active {
                keys.push(hint("o", "own window", false));
            }
            if state.is_join_available && is_session_active {
                keys.push(hint("d", stop_word(state), false));
            }
            keys.push(hint("t", "track", false));
            if tracking::is_selected_tracked(state) {
                keys.push(hint("u", "untrack", false));
            }
            if state.is_join_available && has_stream_hint() {
                keys.push(hint("s", "stream", false));
            }
            #[cfg(target_os = "macos")]
            if crate::tui::overlays::opens_local_network_settings(state) {
                keys.push(hint("N", "Local Network settings", false));
            }
            keys
        }
        Tab::Pairings => {
            let mut keys = vec![
                hint("↑↓", "select", false),
                hint("f", "forget", false),
                hint("n", "name", false),
            ];
            if state.is_join_available && !is_session_active {
                keys.push(hint("o", "own window", false));
            }
            if state.is_join_available && has_stream_hint() {
                keys.push(hint("s", "stream", false));
            }
            keys
        }
        Tab::Doctor => vec![hint("↑↓", "scroll", false)],
        Tab::Host => host_actions(state)
            .keys
            .iter()
            .map(|action| hint(action.key, action.hint, false))
            .collect(),
    };
    hints.extend(listen_hint(state));
    hints.extend([
        hint("←→", "tabs", false),
        hint("/", "commands", true),
        hint("r", "refresh", false),
    ]);
    // After the keys that were whole before it, which it must not push out.
    if state.tab == Tab::Devices && state.selected_device().is_some() {
        hints.push(hint("U", "update", false));
    }
    hints.extend([
        hint("?", "help", true),
        hint(
            "Ctrl+C",
            if state.is_join_available && is_session_active {
                stop_word(state)
            } else {
                "quit"
            },
            true,
        ),
    ]);
    hints
}

fn width_of<'a>(hints: impl Iterator<Item = &'a Hint>) -> usize {
    let widths: Vec<usize> = hints
        .map(|hint| hint.key.chars().count() + 1 + hint.action.chars().count())
        .collect();
    let separators = 3 * widths.len().saturating_sub(1);
    1 + widths.iter().sum::<usize>() + separators
}

/// Every hint that fits: the essential ones always, the rest in order while there is room.
fn fitted(hints: &[Hint], columns: usize) -> Vec<&Hint> {
    let mut keep: Vec<bool> = hints.iter().map(|hint| hint.is_essential).collect();
    for index in 0..hints.len() {
        if keep[index] {
            continue;
        }
        keep[index] = true;
        let chosen = hints.iter().zip(&keep).filter(|(_, kept)| **kept);
        if width_of(chosen.map(|(hint, _)| hint)) > columns {
            keep[index] = false;
        }
    }
    hints
        .iter()
        .zip(keep)
        .filter_map(|(hint, kept)| kept.then_some(hint))
        .collect()
}

/// What replaces the hints while the interface is leaving, or asks whether it should.
fn leaving_prompt(state: &State) -> Option<&'static str> {
    let is_closing = state.session.is_active();
    match (state.is_shutting_down(), state.is_quit_armed()) {
        (true, _) if is_closing => Some(CLOSING_PROMPT),
        (true, _) if state.foreground.is_owned() => Some(STOPPING_HOST_PROMPT),
        (true, _) => Some(CANCELLING_PROMPT),
        (false, true) if state.running.is_some() => Some(QUIT_RUNNING_PROMPT),
        (false, true) => Some(QUIT_PROMPT),
        (false, false) => None,
    }
}

pub fn render(frame: &mut Frame, area: Rect, state: &State, theme: Theme) {
    let line = if let Some(prompt) = leaving_prompt(state) {
        Line::styled(prompt, theme.tone(Tone::Warn))
    } else {
        let mut spans = vec![Span::raw(" ")];
        let all = hints(state);
        for (index, hint) in fitted(&all, usize::from(area.width))
            .into_iter()
            .enumerate()
        {
            if index > 0 {
                spans.push(Span::styled(" · ", theme.dim()));
            }
            spans.push(Span::styled(hint.key, theme.accent()));
            spans.push(Span::styled(format!(" {}", hint.action), theme.dim()));
        }
        Line::from(spans)
    };
    frame.render_widget(Paragraph::new(line), area);
}
