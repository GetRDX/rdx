//! `/stream <target>` with no bundle identifier: the interface's counterpart of `rdx stream`
//! asking the host for its applications. The host is asked on a thread of its own
//! (`Effect::ListApps`); what the list and the typed words settle is `rdx stream`'s own
//! (`installed_viewer::decide`), so a name, an ambiguity, a host that cannot list and the local
//! network are judged by the same code. Where nothing was named a card shows the same finder
//! as the terminal's, and the application chosen is opened as `/stream <target> <bundle id>`.
use super::app::Effect;
use super::join;
use super::model::Tone;
use super::state::{AppsCard, Overlay, PendingApps, State, KEY_GUARD};
use crate::installed_viewer::{decide, settled, Answer, Decision};
use crate::stream_picker::{key_of, Picker};
use ratatui::crossterm::event::KeyEvent;
use rdx_session::AppsAnswer;

const ASKING: &str = "Asking for its applications…";
const CARD_IN_THE_WAY: &str =
    "Another card is open, so the applications were not shown. Run /stream again.";

/// `/stream <target> [app]`, where the application is no bundle identifier: asks the host for
/// its list. Refused as a join is, and as `rdx stream` refuses a target.
pub fn request(state: &mut State, value: String, typed: Option<String>) -> Vec<Effect> {
    if let Some(effects) = join::refuse(state) {
        return effects;
    }
    let asked = match join::target_text(state, value.clone()) {
        Ok(asked) => asked,
        Err(sentence) => {
            state.notify(sentence, Tone::Warn);
            return Vec::new();
        }
    };
    let seq = state.apps_ask.load.begin();
    state.apps_ask.pending = Some(PendingApps { value, typed });
    state.notify(ASKING, Tone::Muted);
    vec![Effect::ListApps { seq, value: asked }]
}

/// The host's answer, or why it gave none, to the latest question.
pub fn on_listed(
    state: &mut State,
    seq: u64,
    result: Result<Option<AppsAnswer>, String>,
) -> Vec<Effect> {
    if !state.apps_ask.load.accept(seq) {
        return Vec::new();
    }
    let Some(PendingApps { value, typed }) = state.apps_ask.pending.take() else {
        return Vec::new();
    };
    let listing = match result {
        Ok(listing) => listing,
        Err(sentence) => {
            state.notify(sentence, Tone::Warn);
            return Vec::new();
        }
    };
    match decide(listing, typed.as_deref()) {
        Err(error) => {
            state.notify(error.to_string(), Tone::Warn);
            Vec::new()
        }
        Ok(Decision::Open(id)) => open(state, value, id),
        Ok(Decision::Choose { apps, has_more }) => {
            // Nobody asked for the card where another one is open, and what is open is not
            // replaced.
            if state.overlay.is_some() {
                state.notify(CARD_IN_THE_WAY, Tone::Warn);
                return Vec::new();
            }
            state.notice = None;
            state.overlay = Some(Overlay::Apps(AppsCard {
                label: join::label_for(&value),
                value,
                finder: Picker::new(&apps, AppsCard::ROWS),
                has_more,
                opened_at: state.now,
                problem: None,
            }));
            Vec::new()
        }
    }
}

fn open(state: &mut State, value: String, id: String) -> Vec<Effect> {
    join::open_typed_on(state, value, None, Some(id))
}

/// A key while the card is open: the finder's, as in a terminal. Esc closes it; Enter opens
/// what the finder settles on, or says why it opens nothing and leaves the card open.
pub fn on_key(state: &mut State, mut card: AppsCard, event: KeyEvent) -> Vec<Effect> {
    let is_early = state.now < card.opened_at + KEY_GUARD;
    let Some(key) = key_of(event).filter(|_| !is_early) else {
        state.overlay = Some(Overlay::Apps(card));
        return Vec::new();
    };
    card.problem = None;
    match card.finder.press(key) {
        None => {}
        Some(Answer::Cancelled) => return Vec::new(),
        Some(answer) => match settled(card.finder.apps(), answer) {
            Ok(id) => return open(state, card.value, id),
            Err(error) => card.problem = Some(error.to_string()),
        },
    }
    state.overlay = Some(Overlay::Apps(card));
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::{init, update, Msg};
    use crate::tui::session::{JoinTarget, SessionCommand};
    use crate::tui::state::Session;
    use ratatui::crossterm::event::{KeyCode, KeyModifiers};
    use ratatui::layout::Size;
    use rdx_session::HostApp;
    use rdx_words::stream as words;
    use std::time::Instant;

    const HOST: &str = "synthetic-host";

    fn fresh() -> State {
        let (mut state, _) = init(Instant::now(), Size::new(80, 24));
        state.is_join_available = true;
        state
    }

    fn app(id: &str, name: &str, is_running: bool) -> HostApp {
        HostApp {
            id: id.into(),
            name: name.into(),
            is_running,
        }
    }

    /// Three apps with no digit in a name or an identifier, so that a typed number fits none.
    fn listed(has_more: bool) -> Option<AppsAnswer> {
        Some(AppsAnswer::Listed {
            apps: vec![
                app("com.apple.TextEdit", "TextEdit", true),
                app("com.apple.calculator", "Calculator", false),
                app("com.apple.Notes", "Notes", false),
            ],
            has_more,
        })
    }

    fn key(state: &mut State, code: KeyCode) -> Vec<Effect> {
        let key = KeyEvent::new(code, KeyModifiers::NONE);
        update(state, Msg::Key { key, at: state.now })
    }

    fn type_in(state: &mut State, text: &str) {
        for letter in text.chars() {
            assert!(key(state, KeyCode::Char(letter)).is_empty());
        }
    }

    fn arrive(state: &mut State, seq: u64, result: Result<Option<AppsAnswer>, String>) {
        let effects = update(state, Msg::StreamApps { seq, result });
        assert!(effects.is_empty(), "{effects:?}");
    }

    fn notice(state: &State) -> (&str, Tone) {
        let notice = state.notice.as_ref().expect("a notice");
        (&notice.text, notice.tone)
    }

    fn card(state: &State) -> &AppsCard {
        match &state.overlay {
            Some(Overlay::Apps(card)) => card,
            other => panic!("no apps card: {other:?}"),
        }
    }

    /// The effect that opens `id` of the host in the RDX app, as `/stream <host> <id>` does.
    fn opens(id: &str) -> Effect {
        Effect::Session(SessionCommand::JoinDirectOn {
            target: JoinTarget::Typed(HOST.into()),
            display: None,
            app: Some(id.into()),
        })
    }

    /// The card of the host's three apps, open and past the guard against early keys.
    fn open_card() -> State {
        let mut state = fresh();
        request(&mut state, HOST.into(), None);
        arrive(&mut state, 1, Ok(listed(false)));
        card(&state);
        state.now += KEY_GUARD;
        state
    }

    /// The host is asked off the interface's thread, and only the newest question counts:
    /// an answer to one that was replaced changes nothing.
    #[test]
    fn a_question_is_sent_to_a_worker_and_only_the_newest_answer_is_taken() {
        let mut state = fresh();
        let asked = request(&mut state, HOST.into(), None);
        let first = Effect::ListApps {
            seq: 1,
            value: HOST.into(),
        };
        assert_eq!(asked, vec![first]);
        assert_eq!(notice(&state), (ASKING, Tone::Muted));
        assert_eq!(state.overlay, None);
        let asked = request(&mut state, "other-host".into(), None);
        let second = Effect::ListApps {
            seq: 2,
            value: "other-host".into(),
        };
        assert_eq!(asked, vec![second]);
        arrive(&mut state, 1, Ok(listed(false)));
        assert_eq!(state.overlay, None);
        arrive(&mut state, 2, Ok(listed(false)));
        assert_eq!(card(&state).value, "other-host");
    }

    /// The refusals of a join apply before the host is asked anything.
    #[test]
    fn nothing_is_asked_where_a_join_is_refused() {
        let mut state = fresh();
        state.is_join_available = false;
        assert!(request(&mut state, HOST.into(), None).is_empty());
        assert_eq!(notice(&state).0, "Joining is not available in this build.");
        let mut state = fresh();
        state.session = Session::Preparing {
            label: "Synthetic".into(),
        };
        assert!(request(&mut state, HOST.into(), None).is_empty());
        assert_eq!(state.apps_ask.pending, None);
        assert_eq!(notice(&state).1, Tone::Warn);
    }

    /// The card is the terminal's finder over the host's list: early keys answer nothing,
    /// typing narrows, and Enter opens the application at the top as `/stream <host> <id>`.
    #[test]
    fn the_card_opens_the_app_the_finder_settles_on() {
        let mut state = fresh();
        request(&mut state, HOST.into(), None);
        arrive(&mut state, 1, Ok(listed(true)));
        assert_eq!(card(&state).finder.apps().len(), 3);
        assert!(card(&state).has_more);
        // Typed before the card could be read: neither a letter of the query nor an answer.
        for early in [KeyCode::Char('c'), KeyCode::Enter, KeyCode::Esc] {
            assert!(key(&mut state, early).is_empty());
        }
        assert_eq!(card(&state).finder.query(), "");
        state.now += KEY_GUARD;
        type_in(&mut state, "calc");
        assert_eq!(
            key(&mut state, KeyCode::Enter),
            vec![opens("com.apple.calculator")]
        );
        assert_eq!(state.overlay, None);
        assert!(matches!(state.session, Session::Preparing { .. }));
    }

    #[test]
    fn escape_closes_the_card_and_opens_nothing() {
        let mut state = open_card();
        assert!(key(&mut state, KeyCode::Esc).is_empty());
        assert_eq!(state.overlay, None);
        assert!(matches!(state.session, Session::Idle));
    }

    /// What the finder cannot place is refused in the CLI's words with the card left open, and
    /// the next key clears the words; a number places an app as in the printed list, and a
    /// bundle identifier the list lacks goes to the host as typed.
    #[test]
    fn an_answer_that_names_no_app_is_refused_in_the_card_and_a_number_or_identifier_opens() {
        let mut state = open_card();
        type_in(&mut state, "Pages");
        assert!(key(&mut state, KeyCode::Enter).is_empty());
        assert_eq!(card(&state).problem, Some(words::no_such_app("Pages")));
        assert!(key(&mut state, KeyCode::Backspace).is_empty());
        assert_eq!(card(&state).problem, None);
        for _ in 0..4 {
            key(&mut state, KeyCode::Backspace);
        }
        type_in(&mut state, "2");
        assert_eq!(
            key(&mut state, KeyCode::Enter),
            vec![opens("com.apple.calculator")]
        );

        let mut state = open_card();
        type_in(&mut state, "com.example.Editor");
        assert_eq!(
            key(&mut state, KeyCode::Enter),
            vec![opens("com.example.Editor")]
        );
    }

    /// A name typed with the command is judged against the list by `decide`, and opens without
    /// a card; what it refuses is shown as a warning (its cases are `decide`'s own tests).
    #[test]
    fn a_typed_name_is_judged_as_rdx_stream_judges_it() {
        let mut state = fresh();
        request(&mut state, HOST.into(), Some("CALCULATOR".into()));
        let answered = update(
            &mut state,
            Msg::StreamApps {
                seq: 1,
                result: Ok(listed(false)),
            },
        );
        assert_eq!(answered, vec![opens("com.apple.calculator")]);
        assert_eq!(state.overlay, None);

        let mut state = fresh();
        request(&mut state, HOST.into(), Some("Pages".into()));
        arrive(&mut state, 1, Ok(listed(false)));
        assert_eq!(state.overlay, None);
        assert_eq!(
            notice(&state),
            (words::no_such_app("Pages").as_str(), Tone::Warn)
        );
    }

    #[test]
    fn a_question_the_host_could_not_answer_says_why() {
        let mut state = fresh();
        request(&mut state, HOST.into(), None);
        arrive(&mut state, 1, Err("The host did not answer.".into()));
        assert_eq!(notice(&state), ("The host did not answer.", Tone::Warn));
        assert_eq!(state.overlay, None);
    }

    /// A list that arrives over a card the person has open does not replace it.
    #[test]
    fn a_list_does_not_replace_a_card_that_is_open() {
        let mut state = fresh();
        request(&mut state, HOST.into(), None);
        state.overlay = Some(Overlay::Help);
        arrive(&mut state, 1, Ok(listed(false)));
        assert_eq!(state.overlay, Some(Overlay::Help));
        assert_eq!(notice(&state), (CARD_IN_THE_WAY, Tone::Warn));
        assert_eq!(state.apps_ask.pending, None);
    }

    /// A name or bundle identifier typed with the command opens at once, with no card to
    /// replace, so another card being open does not refuse it; the id is the list's own.
    #[test]
    fn a_typed_app_opens_though_another_card_is_open() {
        let mut state = fresh();
        request(&mut state, HOST.into(), Some("com.apple.TEXTEDIT".into()));
        state.overlay = Some(Overlay::Help);
        let answered = update(
            &mut state,
            Msg::StreamApps {
                seq: 1,
                result: Ok(listed(false)),
            },
        );
        assert_eq!(answered, vec![opens("com.apple.TextEdit")]);
        assert_ne!(notice(&state).0, CARD_IN_THE_WAY);
    }

    /// The question's notice is gone once the card replaces it.
    #[test]
    fn the_card_clears_the_asking_notice() {
        let mut state = fresh();
        request(&mut state, HOST.into(), None);
        assert_eq!(notice(&state), (ASKING, Tone::Muted));
        arrive(&mut state, 1, Ok(listed(false)));
        card(&state);
        assert!(state.notice.is_none());
    }
}
