//! `/auth login [<email>]`: the interface's counterpart of `rdx auth login`. A card
//! asks for the email of the RDX account (unless it was typed), RDX emails a code, and the card
//! asks for that code; no password is ever asked for. Each request to the account service runs
//! on a thread of its own (`Effect::SendAccountCode`, `Effect::SignInAccount`), and what comes
//! back is said in `rdx auth`'s words. `/auth status` and `/auth logout` run the
//! CLI's commands.
use super::app::Effect;
use super::model::Tone;
use super::state::{Overlay, State};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::fmt;
use zeroize::Zeroizing;

/// What the interface calls the command that signs in.
pub const LOGIN: &str = "/auth login";
/// The longest email address there is, and the longest code the service is set to send.
const MAX_EMAIL: usize = 254;
const MAX_CODE: usize = 10;

/// Where the card is: typing the email, waiting for the code to be sent, typing the code, or
/// waiting for it to be checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Email,
    Sending { email: String },
    Code { email: String },
    Checking { email: String },
}

#[derive(PartialEq, Eq)]
pub struct SignInCard {
    pub step: Step,
    /// What is typed: the email, then the code.
    pub input: Zeroizing<String>,
    /// Why the last step went back, in the CLI's words.
    pub problem: Option<String>,
}

/// The code a person typed, which is never printed.
#[derive(Clone, PartialEq, Eq)]
pub struct Code(pub Zeroizing<String>);

impl fmt::Debug for Code {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("Code")
    }
}

impl fmt::Debug for SignInCard {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("SignInCard")
            .field("step", &self.step)
            .field("problem", &self.problem)
            .finish_non_exhaustive()
    }
}

/// Opens the card: at the email, or, with one typed, already asking for its code.
pub fn open(state: &mut State, email: Option<String>) -> Vec<Effect> {
    let mut card = SignInCard {
        step: Step::Email,
        input: Zeroizing::new(String::new()),
        problem: None,
    };
    let effects = match email {
        Some(email) => send(&mut card, email),
        None => Vec::new(),
    };
    state.overlay = Some(Overlay::SignIn(card));
    effects
}

fn send(card: &mut SignInCard, email: String) -> Vec<Effect> {
    card.step = Step::Sending {
        email: email.clone(),
    };
    card.input = Zeroizing::new(String::new());
    card.problem = None;
    vec![Effect::SendAccountCode { email }]
}

/// A key while the card is open. Esc closes it at any step; nothing is sent until Enter.
pub fn on_key(state: &mut State, mut card: SignInCard, key: KeyEvent) -> Vec<Effect> {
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
        KeyCode::Char(typed) if is_plain => {
            type_in(&mut card, &typed.to_string());
            Vec::new()
        }
        _ => Vec::new(),
    };
    state.overlay = Some(Overlay::SignIn(card));
    effects
}

/// Pasted text goes into the field as typed text does.
pub fn on_paste(card: &mut SignInCard, pasted: &str) {
    let first_line = pasted.split(['\r', '\n']).next().unwrap_or_default();
    type_in(card, first_line);
}

/// Adds what the field takes of `text`: an email's characters, or a code's digits.
fn type_in(card: &mut SignInCard, text: &str) {
    let (room, takes): (usize, fn(char) -> bool) = match card.step {
        Step::Email => (MAX_EMAIL, |c| !c.is_whitespace() && !c.is_control()),
        Step::Code { .. } => (MAX_CODE, |c| c.is_ascii_digit()),
        Step::Sending { .. } | Step::Checking { .. } => return,
    };
    let room = room.saturating_sub(card.input.chars().count());
    card.input
        .extend(text.chars().filter(|c| takes(*c)).take(room));
}

fn submit(card: &mut SignInCard) -> Vec<Effect> {
    if card.input.is_empty() {
        return Vec::new();
    }
    match &card.step {
        Step::Email => {
            let email = card.input.to_string();
            send(card, email)
        }
        Step::Code { email } => {
            let email = email.clone();
            let code = Code(std::mem::take(&mut card.input));
            card.step = Step::Checking {
                email: email.clone(),
            };
            card.problem = None;
            vec![Effect::SignInAccount { email, code }]
        }
        Step::Sending { .. } | Step::Checking { .. } => Vec::new(),
    }
}

/// The card this answer is for: open, waiting at `waits`, for `email`.
fn waiting<'a>(state: &'a mut State, email: &str, is_checking: bool) -> Option<&'a mut SignInCard> {
    let Some(Overlay::SignIn(card)) = &mut state.overlay else {
        return None;
    };
    let is_for = match &card.step {
        Step::Sending { email: asked } => !is_checking && asked == email,
        Step::Checking { email: asked } => is_checking && asked == email,
        Step::Email | Step::Code { .. } => false,
    };
    is_for.then_some(card)
}

/// The service sent the code, or says why not. An answer for a card that closed, or moved
/// on, changes nothing.
pub fn on_code_sent(state: &mut State, email: String, result: Result<(), String>) {
    let Some(card) = waiting(state, &email, false) else {
        return;
    };
    match result {
        Ok(()) => card.step = Step::Code { email },
        Err(sentence) => {
            card.input = Zeroizing::new(email);
            card.step = Step::Email;
            card.problem = Some(sentence);
        }
    }
}

/// Signed in, with what `rdx auth status` says; or why not, back at the code.
pub fn on_signed_in(state: &mut State, email: String, result: Result<Vec<String>, String>) {
    let Some(card) = waiting(state, &email, true) else {
        return;
    };
    match result {
        Ok(lines) => {
            state.overlay = None;
            state.notify(lines.join(" "), Tone::Good);
        }
        Err(sentence) => {
            card.step = Step::Code { email };
            card.problem = Some(sentence);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::{init, update, Msg};
    use ratatui::layout::Size;
    use std::time::Instant;

    const EMAIL: &str = "owner@example.com";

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

    fn card(state: &State) -> &SignInCard {
        match &state.overlay {
            Some(Overlay::SignIn(card)) => card,
            other => panic!("no sign-in card: {other:?}"),
        }
    }

    /// The whole sign-in: the email typed in the card, the code asked for on a worker, only
    /// digits taken for the code, the code checked on a worker, and the card closing with
    /// what the CLI says of the account.
    #[test]
    fn the_card_asks_for_the_email_then_the_emailed_code() {
        let mut state = fresh();
        assert!(palette(&mut state, "auth login").is_empty());
        assert_eq!(card(&state).step, Step::Email);
        type_text(&mut state, EMAIL);
        let sent = key(&mut state, KeyCode::Enter);
        assert_eq!(
            sent,
            [Effect::SendAccountCode {
                email: EMAIL.into()
            }]
        );
        let effects = update(
            &mut state,
            Msg::AccountCodeSent {
                email: EMAIL.into(),
                result: Ok(()),
            },
        );
        assert!(effects.is_empty());
        type_text(&mut state, "12x3 456");
        assert_eq!(card(&state).input.as_str(), "123456");
        let checked = key(&mut state, KeyCode::Enter);
        let code = Code(Zeroizing::new("123456".into()));
        assert_eq!(
            checked,
            [Effect::SignInAccount {
                email: EMAIL.into(),
                code
            }]
        );
        let lines = vec![
            "Signed in as owner@example.com.".into(),
            "Plan: RDX Standard.".into(),
        ];
        update(
            &mut state,
            Msg::AccountSignedIn {
                email: EMAIL.into(),
                result: Ok(lines),
            },
        );
        assert!(state.overlay.is_none());
        let notice = state.notice.as_ref().expect("a notice");
        assert_eq!(
            notice.text,
            "Signed in as owner@example.com. Plan: RDX Standard."
        );
    }

    /// An email typed after the command asks at once; a refusal goes back a step and says why;
    /// an answer that comes after the card closed opens nothing.
    #[test]
    fn a_refusal_goes_back_a_step_and_a_late_answer_changes_nothing() {
        let mut state = fresh();
        let sent = palette(&mut state, &format!("auth login {EMAIL}"));
        assert_eq!(
            sent,
            [Effect::SendAccountCode {
                email: EMAIL.into()
            }]
        );
        let refusal = rdx_words::account::sign_in::NOT_SENT.to_owned();
        update(
            &mut state,
            Msg::AccountCodeSent {
                email: EMAIL.into(),
                result: Err(refusal.clone()),
            },
        );
        assert_eq!(card(&state).step, Step::Email);
        assert_eq!(card(&state).input.as_str(), EMAIL);
        assert_eq!(card(&state).problem, Some(refusal));
        assert!(key(&mut state, KeyCode::Esc).is_empty());
        update(
            &mut state,
            Msg::AccountCodeSent {
                email: EMAIL.into(),
                result: Ok(()),
            },
        );
        assert!(state.overlay.is_none());
    }
}
