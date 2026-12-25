//! `/host web password`: the interface's counterpart of `rdx host web password`. A card asks for
//! the connection password twice, showing a dot for each character, and a worker saves it
//! (`Effect::SaveWebPassword`), with the CLI's words for what it did. `/host web password clear`
//! and `/host web password reset-attempts` run the CLI's commands.
use super::app::Effect;
use super::model::Tone;
use super::state::{Overlay, State};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::fmt;
use zeroize::Zeroizing;

const MAX: usize = rdx_guest_link::MAX_WEB_PASSWORD;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    First,
    /// The first one, to be typed again.
    Again,
    Saving,
}

#[derive(PartialEq, Eq)]
pub struct PasswordCard {
    pub step: Step,
    pub input: Zeroizing<String>,
    first: Zeroizing<String>,
    pub problem: Option<String>,
}

impl fmt::Debug for PasswordCard {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("PasswordCard")
            .field("step", &self.step)
            .field("problem", &self.problem)
            .finish_non_exhaustive()
    }
}

/// The password a person typed, which is never printed.
#[derive(Clone, PartialEq, Eq)]
pub struct Typed(pub Zeroizing<String>);

impl fmt::Debug for Typed {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("Typed")
    }
}

/// A field's buffer, the size of the longest password up front, so that typing never moves
/// what was typed and leaves a copy behind.
fn buffer() -> Zeroizing<String> {
    Zeroizing::new(String::with_capacity(MAX))
}

pub fn open(state: &mut State) {
    state.overlay = Some(Overlay::WebPassword(PasswordCard {
        step: Step::First,
        input: buffer(),
        first: buffer(),
        problem: None,
    }));
}

/// A key while the card is open. Esc closes it; nothing is saved until the second Enter.
pub fn on_key(state: &mut State, mut card: PasswordCard, key: KeyEvent) -> Vec<Effect> {
    let is_plain = !key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);
    let effects = match key.code {
        KeyCode::Esc => return Vec::new(),
        KeyCode::Enter => submit(&mut card),
        KeyCode::Backspace => {
            card.input.pop();
            Vec::new()
        }
        KeyCode::Char(typed) if is_plain || key.modifiers == KeyModifiers::SHIFT => {
            type_in(&mut card, &typed.to_string());
            Vec::new()
        }
        _ => Vec::new(),
    };
    state.overlay = Some(Overlay::WebPassword(card));
    effects
}

pub fn on_paste(card: &mut PasswordCard, pasted: &str) {
    let first_line = pasted.split(['\r', '\n']).next().unwrap_or_default();
    type_in(card, first_line);
}

fn type_in(card: &mut PasswordCard, text: &str) {
    if card.step == Step::Saving {
        return;
    }
    let room = MAX.saturating_sub(card.input.len());
    let mut taken = 0;
    for c in text.chars().filter(|c| !c.is_control()) {
        taken += c.len_utf8();
        if taken > room {
            break;
        }
        card.input.push(c);
    }
}

fn submit(card: &mut PasswordCard) -> Vec<Effect> {
    match card.step {
        Step::First => {
            let length = card.input.len();
            if !(rdx_guest_link::MIN_WEB_PASSWORD..=MAX).contains(&length) {
                card.problem = Some(crate::host_web_password::LENGTH.into());
                return Vec::new();
            }
            card.first = std::mem::replace(&mut card.input, buffer());
            card.step = Step::Again;
            card.problem = None;
            Vec::new()
        }
        Step::Again => {
            if *card.input != *card.first {
                card.input = buffer();
                card.first = buffer();
                card.step = Step::First;
                card.problem = Some(crate::host_web_password::MISMATCH.into());
                return Vec::new();
            }
            card.input = buffer();
            card.step = Step::Saving;
            card.problem = None;
            let password = Typed(std::mem::replace(&mut card.first, buffer()));
            vec![Effect::SaveWebPassword(password)]
        }
        Step::Saving => Vec::new(),
    }
}

/// The worker saved the password, or says why not.
pub fn on_saved(state: &mut State, result: Result<&'static str, String>) {
    let Some(Overlay::WebPassword(card)) = &mut state.overlay else {
        return;
    };
    if card.step != Step::Saving {
        return;
    }
    match result {
        Ok(said) => {
            state.overlay = None;
            state.notify(said.replace("rdx host web", "/host web"), Tone::Good);
        }
        Err(sentence) => {
            card.step = Step::First;
            card.problem = Some(sentence.replace("rdx host web", "/host web"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::{init, update, Msg};
    use ratatui::layout::Size;
    use std::time::Instant;

    fn fresh() -> State {
        init(Instant::now(), Size::new(80, 24)).0
    }

    fn key(state: &mut State, code: KeyCode) -> Vec<Effect> {
        let key = KeyEvent::new(code, KeyModifiers::NONE);
        update(state, Msg::Key { key, at: state.now })
    }

    fn type_text(state: &mut State, text: &str) {
        for letter in text.chars() {
            assert!(key(state, KeyCode::Char(letter)).is_empty());
        }
    }

    fn palette(state: &mut State, line: &str) -> Vec<Effect> {
        assert!(key(state, KeyCode::Char('/')).is_empty());
        type_text(state, line);
        key(state, KeyCode::Enter)
    }

    fn card(state: &State) -> &PasswordCard {
        match &state.overlay {
            Some(Overlay::WebPassword(card)) => card,
            other => panic!("no password card: {other:?}"),
        }
    }

    /// The password is asked twice and saved on a worker only when both are the same; a short
    /// one or two that differ go back to the first with the CLI's words.
    #[test]
    fn the_card_asks_twice_and_saves_only_the_same_password() {
        let mut state = fresh();
        assert!(palette(&mut state, "host web password").is_empty());
        assert_eq!(card(&state).step, Step::First);
        type_text(&mut state, "short");
        assert!(key(&mut state, KeyCode::Enter).is_empty());
        assert_eq!(card(&state).step, Step::First);
        assert!(card(&state).problem.is_some());
        for _ in 0..5 {
            key(&mut state, KeyCode::Backspace);
        }
        type_text(&mut state, "correct horse");
        assert!(key(&mut state, KeyCode::Enter).is_empty());
        assert_eq!(card(&state).step, Step::Again);
        type_text(&mut state, "correct horsf");
        assert!(key(&mut state, KeyCode::Enter).is_empty());
        assert_eq!(card(&state).step, Step::First);
        assert_eq!(
            card(&state).problem.as_deref(),
            Some(crate::host_web_password::MISMATCH)
        );
        type_text(&mut state, "correct horse");
        key(&mut state, KeyCode::Enter);
        type_text(&mut state, "correct horse");
        let saved = key(&mut state, KeyCode::Enter);
        assert_eq!(
            saved,
            [Effect::SaveWebPassword(Typed(Zeroizing::new(
                "correct horse".into()
            )))]
        );
        assert!(!format!("{:?}", saved).contains("horse"));
        update(&mut state, Msg::WebPasswordSaved(Ok("Saved.")));
        assert!(state.overlay.is_none());
        assert_eq!(state.notice.as_ref().expect("a notice").text, "Saved.");
    }

    /// `clear` and `reset-attempts` run the CLI's commands.
    #[test]
    fn clear_and_reset_attempts_run_the_command() {
        for words in ["clear", "reset-attempts"] {
            let mut state = fresh();
            let effects = palette(&mut state, &format!("host web password {words}"));
            let ran = format!("{effects:?}");
            assert!(ran.contains(words), "{ran}");
            assert!(!matches!(state.overlay, Some(Overlay::WebPassword(_))));
        }
    }
}
