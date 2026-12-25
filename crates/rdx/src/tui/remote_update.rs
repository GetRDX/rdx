//! `/update <machine> [--check]` and `U`: another computer's host is asked which build it
//! runs, or to update itself, beside every other command (`docs/superpowers/specs/2026-10-19-remote-update-design.md`).
//!
//! The question is not the command worker's: an update's answer is said as soon as it comes,
//! and the host's build reports that show how the update ended are asked for afterwards, now
//! and then, for a bounded time, while other commands run. Each question is one job on a
//! thread of its own that posts its answer, so none of them holds anything once the interface
//! has gone. A host reached through this computer's saved pairings (an address on this network
//! or a saved host's id) is asked with LAN discovery paused, because the interface's own viewer
//! holds those pairings: only for the question itself, never between the looks.
use super::app::Effect;
use super::commands::CommandOutcome;
use super::model::Tone;
use super::overlays::{DISCONNECT_FIRST, LISTENING_STARTS};
use super::session::SessionCommand;
use super::state::{LogEntry, State};
use crate::update::{Following, FIRST_LOOK, LOOK_EVERY, LOOK_FOR};
use std::time::Instant;

/// What the activity log calls these questions.
const LABEL: &str = "update";
/// The one question a computer is asked at a time.
const ASKING_ALREADY: &str =
    "Another computer is being asked about its update. Try again when it has answered.";

/// The question about another computer's update that is under way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteUpdate {
    /// The computer as the person typed it.
    machine: String,
    /// Whether it is reached through this computer's saved pairings.
    reads_pairings: bool,
    /// A question to its host runs now.
    is_asking: bool,
    /// The update its host began, while its end is looked for.
    follow: Option<Follow>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Follow {
    following: Following,
    next_look: Instant,
    until: Instant,
}

impl RemoteUpdate {
    /// Whether discovery is paused for a question to its host now.
    pub fn holds_pairings(&self) -> bool {
        self.reads_pairings && self.is_asking
    }
}

/// The computer and the `--check` that `argv` asks of another computer's host, where it does.
pub fn asked_of(argv: &[String]) -> Option<(String, bool)> {
    match crate::parse(argv) {
        Ok(crate::Action::Update(crate::update::Command::Remote { machine, is_check })) => {
            Some((machine, is_check))
        }
        _ => None,
    }
}

/// Starts the question about `machine`. Only one is asked at a time; one that reads the saved
/// pairings waits, as a forget does, for no session or listening to hold them.
pub fn start(state: &mut State, machine: String, is_check: bool) -> Vec<Effect> {
    if state.remote_update.is_some() {
        state.notify(ASKING_ALREADY, Tone::Warn);
        return Vec::new();
    }
    let reads_pairings = crate::installed_viewer::reads_saved_pairings(&machine);
    if reads_pairings && refuses_pairings(state) {
        return Vec::new();
    }
    state.notify(format!("Asking {machine}…"), Tone::Muted);
    state.remote_update = Some(RemoteUpdate {
        machine: machine.clone(),
        reads_pairings,
        is_asking: true,
        follow: None,
    });
    let mut effects = release(reads_pairings);
    effects.push(Effect::AskRemoteUpdate { machine, is_check });
    effects
}

/// Says why the saved pairings cannot be let go of now, where they cannot.
fn refuses_pairings(state: &mut State) -> bool {
    let refusal = if state.session.is_active() {
        DISCONNECT_FIRST
    } else if state.listen_request.is_some() {
        LISTENING_STARTS
    } else {
        return false;
    };
    state.notify(refusal, Tone::Warn);
    true
}

fn release(reads_pairings: bool) -> Vec<Effect> {
    if reads_pairings {
        vec![Effect::Session(SessionCommand::ReleaseDiscovery)]
    } else {
        Vec::new()
    }
}

/// The question's end: discovery starts again where it was paused for it and nothing else
/// still needs the pairings.
fn asked(state: &mut State) -> Vec<Effect> {
    let Some(update) = state.remote_update.as_mut() else {
        return Vec::new();
    };
    let had_paused = update.holds_pairings();
    update.is_asking = false;
    if had_paused && !state.is_store_released() {
        vec![Effect::Session(SessionCommand::RestartDiscovery)]
    } else {
        Vec::new()
    }
}

/// The host answered the question, or it could not be asked. Its answer is said now; an update
/// the host began is looked at again after [`FIRST_LOOK`].
pub fn answered(
    state: &mut State,
    outcome: CommandOutcome,
    following: Option<Following>,
) -> Vec<Effect> {
    let effects = asked(state);
    let now = state.now;
    let Some(update) = state.remote_update.as_mut() else {
        return effects;
    };
    update.follow = following.map(|following| Follow {
        following,
        next_look: now + FIRST_LOOK,
        until: now + LOOK_FOR,
    });
    if update.follow.is_none() {
        state.remote_update = None;
    }
    say(state, outcome, Tone::Good);
    effects
}

/// Looks at the host's report again once it is due. A host reached through the saved
/// pairings is not asked while a session or listening holds them: that look is passed over.
pub fn on_tick(state: &mut State) -> Vec<Effect> {
    // Leaving asks nothing more of the host.
    if state.is_shutting_down() {
        state.remote_update = None;
        return Vec::new();
    }
    let now = state.now;
    let Some(update) = state.remote_update.as_ref() else {
        return Vec::new();
    };
    let Some(follow) = update.follow.as_ref() else {
        return Vec::new();
    };
    if update.is_asking || now < follow.next_look {
        return Vec::new();
    }
    let reads_pairings = update.reads_pairings;
    let following = follow.following.clone();
    let is_held = state.session.is_active() || state.listen_request.is_some();
    if reads_pairings && is_held {
        nothing_yet(state);
        return Vec::new();
    }
    if let Some(update) = state.remote_update.as_mut() {
        update.is_asking = true;
    }
    let mut effects = release(reads_pairings);
    effects.push(Effect::LookRemoteUpdate {
        following: Box::new(following),
    });
    effects
}

/// One look ended: with how the update ended, or with nothing yet (None).
pub fn looked(state: &mut State, seen: Option<CommandOutcome>) -> Vec<Effect> {
    let effects = asked(state);
    if state.remote_update.is_none() {
        return effects;
    }
    match seen {
        Some(outcome) => {
            state.remote_update = None;
            say(state, outcome, Tone::Good);
        }
        None => nothing_yet(state),
    }
    effects
}

/// The look showed nothing: the next is due after [`LOOK_EVERY`], unless that would pass the
/// time it is waited for, and then the person is told how to ask again.
fn nothing_yet(state: &mut State) {
    let now = state.now;
    let Some(update) = state.remote_update.as_mut() else {
        return;
    };
    let Some(follow) = update.follow.as_mut() else {
        return;
    };
    if now + LOOK_EVERY <= follow.until {
        follow.next_look = now + LOOK_EVERY;
        return;
    }
    let machine = update.machine.clone();
    state.remote_update = None;
    let line = rdx_words::update::not_seen_yet(&machine, &machine);
    let outcome = CommandOutcome {
        lines: vec![line],
        error: None,
        was_redacted: false,
    };
    say(state, outcome, Tone::Warn);
}

/// Says `outcome` as a finished command is said: its last line (in `tone`) or its error is
/// the notice, and all of it goes to the activity log, in the interface's words.
fn say(state: &mut State, outcome: CommandOutcome, tone: Tone) {
    let lines: Vec<String> = outcome
        .lines
        .iter()
        .map(|line| in_interface(line))
        .collect();
    let error = outcome.error.as_deref().map(in_interface);
    let (text, tone) = match (&error, lines.last()) {
        (Some(error), _) => (format!("{LABEL} failed: {error}"), Tone::Bad),
        (None, Some(line)) => (line.clone(), tone),
        (None, None) => (format!("{LABEL}: done"), tone),
    };
    state.notify(text, tone);
    let has_succeeded = error.is_none();
    let mut logged = lines;
    logged.extend(error);
    state.record(LogEntry {
        label: LABEL.into(),
        has_succeeded,
        lines: logged,
    });
}

/// The CLI's sentences name `rdx update`; here it is typed as `/update`.
fn in_interface(line: &str) -> String {
    line.replace("rdx update", "/update")
}

/// Why a join cannot start while a question to a computer's host holds the saved pairings.
pub const ASKING_HOLDS_PAIRINGS: &str =
    "Another computer is being asked about its update. Try again in a moment.";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::{init, update, Msg};
    use crate::tui::state::{Session, ANSWER_GUARD};
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::layout::Size;
    use rdx_session::BuildReport;

    /// A saved host's id: reaching it reads the saved pairings.
    const SAVED: &str = "a1b2c3d4e5f6";
    /// A name that Tailscale resolves: reaching it reads nothing saved.
    const NAMED: &str = "studio";
    const STARTED: &str = "studio has started updating; its host may restart.";
    const RELEASE: Effect = Effect::Session(SessionCommand::ReleaseDiscovery);
    const RESTART: Effect = Effect::Session(SessionCommand::RestartDiscovery);

    fn start() -> State {
        init(Instant::now(), Size::new(100, 30)).0
    }

    fn key(state: &mut State, code: KeyCode) -> Vec<Effect> {
        let msg = Msg::Key {
            key: KeyEvent::new(code, KeyModifiers::NONE),
            at: state.now,
        };
        update(state, msg)
    }

    /// Types `/input`, presses Enter, and answers yes to the card where one asks.
    fn command(state: &mut State, input: &str) -> Vec<Effect> {
        key(state, KeyCode::Char('/'));
        for c in input.chars() {
            key(state, KeyCode::Char(c));
        }
        let effects = key(state, KeyCode::Enter);
        if state.overlay.is_none() {
            return effects;
        }
        state.now += ANSWER_GUARD;
        key(state, KeyCode::Char('y'))
    }

    fn notice(state: &State) -> &str {
        &state.notice.as_ref().expect("a notice").text
    }

    fn said(line: &str) -> CommandOutcome {
        CommandOutcome {
            lines: vec![line.into()],
            error: None,
            was_redacted: false,
        }
    }

    fn following(machine: &str) -> Following {
        let before = BuildReport {
            channel: "development".into(),
            version: "0.2.0".into(),
            revision: None,
            committed: None,
            platform: "macos".into(),
            architecture: "aarch64".into(),
            session_protocol: 1,
            control_protocol: 1,
            media_abi: 1,
            last_update: None,
        };
        Following {
            name: machine.into(),
            before: Box::new(before),
        }
    }

    fn answered(state: &mut State, machine: &str) -> Vec<Effect> {
        let message = Msg::RemoteUpdateAnswered {
            outcome: said(STARTED),
            following: Some(following(machine)),
        };
        update(state, message)
    }

    fn tick(state: &mut State, after: std::time::Duration) -> Vec<Effect> {
        let at = state.now + after;
        update(state, Msg::Tick(at))
    }

    fn is_look(effect: &Effect) -> bool {
        matches!(effect, Effect::LookRemoteUpdate { .. })
    }

    /// `/update` of a computer reached through the saved pairings pauses discovery for its
    /// question and for each look, and starts it again after each: never across the wait
    /// between them. The answer that the update began is said as soon as it comes, and other
    /// commands run meanwhile.
    #[test]
    fn a_computer_reached_through_the_saved_pairings_is_asked_with_discovery_paused_only_for_each_question(
    ) {
        let mut state = start();
        let asked = command(&mut state, &format!("update {SAVED}"));
        let ask = Effect::AskRemoteUpdate {
            machine: SAVED.into(),
            is_check: false,
        };
        assert_eq!(asked, [RELEASE, ask]);
        assert!(state.is_store_released());
        assert!(state.running.is_none());

        assert_eq!(answered(&mut state, SAVED), [RESTART]);
        assert!(!state.is_store_released());
        assert_eq!(notice(&state), STARTED);
        // Another command is not turned away while the update is followed.
        let check = command(&mut state, "update --check");
        assert!(
            matches!(check.as_slice(), [Effect::RunCommand { .. }]),
            "{check:?}"
        );
        let finished = Msg::CommandDone(said("rdx is up to date."));
        update(&mut state, finished);

        let early = tick(&mut state, FIRST_LOOK - std::time::Duration::from_millis(1));
        assert!(!early.iter().any(is_look), "{early:?}");
        let looks = tick(&mut state, std::time::Duration::from_millis(1));
        assert_eq!(looks.iter().filter(|effect| is_look(effect)).count(), 1);
        assert!(looks.contains(&RELEASE), "{looks:?}");
        assert!(state.is_store_released());
        assert_eq!(update(&mut state, Msg::RemoteUpdateLooked(None)), [RESTART]);
        assert!(!state.is_store_released());

        let looks = tick(&mut state, LOOK_EVERY);
        assert!(looks.iter().any(is_look), "{looks:?}");
        let ended = said("studio now runs rdx 0.3.0.");
        assert_eq!(
            update(&mut state, Msg::RemoteUpdateLooked(Some(ended))),
            [RESTART]
        );
        assert_eq!(notice(&state), "studio now runs rdx 0.3.0.");
        assert!(state.remote_update.is_none());
        assert!(!tick(&mut state, LOOK_EVERY).iter().any(is_look));
    }

    /// A computer reached over Tailscale reads nothing saved: discovery is left as it is, and
    /// it is asked while a session is open. One reached through the saved pairings is not,
    /// and the reason is said.
    #[test]
    fn only_a_question_that_reads_the_saved_pairings_waits_for_the_session_to_end() {
        let mut state = start();
        state.session = Session::Connected {
            label: "Synthetic".into(),
        };
        let asked = command(&mut state, &format!("update {NAMED} --check"));
        let ask = Effect::AskRemoteUpdate {
            machine: NAMED.into(),
            is_check: true,
        };
        assert_eq!(asked, [ask]);
        assert!(!state.is_store_released());
        update(
            &mut state,
            Msg::RemoteUpdateAnswered {
                outcome: said("studio runs rdx 0.2.0."),
                following: None,
            },
        );
        assert!(state.remote_update.is_none());

        assert!(command(&mut state, &format!("update {SAVED}")).is_empty());
        assert_eq!(notice(&state), DISCONNECT_FIRST);
        assert!(state.remote_update.is_none());
    }

    /// A look that would read the saved pairings while a session holds them is passed over,
    /// and the next is due as usual.
    #[test]
    fn a_look_is_passed_over_while_a_session_holds_the_saved_pairings() {
        let mut state = start();
        command(&mut state, &format!("update {SAVED}"));
        answered(&mut state, SAVED);
        state.session = Session::Connected {
            label: "Synthetic".into(),
        };
        let passed = tick(&mut state, FIRST_LOOK);
        assert!(passed.is_empty(), "{passed:?}");
        assert!(!state.is_store_released());
        state.session = Session::Idle;
        assert!(tick(&mut state, LOOK_EVERY).iter().any(is_look));
    }

    /// An update whose end the host's reports do not show in time is not given up on in
    /// words: the person is told how to ask again, as the interface types it. Leaving asks
    /// nothing more.
    #[test]
    fn an_update_whose_end_is_not_seen_in_time_says_how_to_ask_again() {
        let mut state = start();
        command(&mut state, &format!("update {NAMED}"));
        answered(&mut state, NAMED);
        let mut looks = 0;
        let mut wait = FIRST_LOOK;
        while state.remote_update.is_some() {
            if tick(&mut state, wait).iter().any(is_look) {
                looks += 1;
                update(&mut state, Msg::RemoteUpdateLooked(None));
            }
            wait = LOOK_EVERY;
            assert!(looks < 100, "never ended");
        }
        assert!(looks >= 2, "{looks}");
        let told = notice(&state);
        assert!(told.contains("/update studio --check"), "{told}");
        assert!(!told.contains("rdx update"), "{told}");

        let mut state = start();
        command(&mut state, &format!("update {NAMED}"));
        answered(&mut state, NAMED);
        state.quit();
        assert!(!tick(&mut state, FIRST_LOOK).iter().any(is_look));
    }

    /// One computer is asked at a time; a second question is turned away until the first
    /// has ended, with nothing asked.
    #[test]
    fn a_second_computer_is_not_asked_while_the_first_is_followed() {
        let mut state = start();
        command(&mut state, &format!("update {NAMED}"));
        answered(&mut state, NAMED);
        assert!(command(&mut state, "update other --check").is_empty());
        assert_eq!(notice(&state), ASKING_ALREADY);
    }
}
