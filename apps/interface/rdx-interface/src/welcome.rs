//! The Welcome: the hub's first-run steps (`rdx_app_chrome::hub::Step`), drawn as a cover over
//! the whole home window ([`crate::sheet::cover`]) through the block renderer, each step's Hero
//! its one level-1 heading. When it opens and where the keyboard goes as its step changes are
//! decided here in plain Rust; the home window carries them out.
//!
//! As the step changes, the new step's heading alone takes the keyboard, and the step's words
//! ([`step_words`]) are told once the keyboard has settled after that move (`crate::live`), so
//! a screen reader says the heading and then
//! what the step says and where it stands (issue #687). They are the outcome of the press that
//! changed the step, so they are told, never ambient (`crate::told`). Opening tells nothing: a
//! screen reader reads the dialog with its first step as the keyboard enters it.
//!
//! It opens by itself at launch until it was finished once (the preference
//! `rdx_app::prefs::AppPrefs::welcome_shown`, which the runner saves as it is finished), and
//! from Show Welcome. Nothing else closes it: it has no Escape,
//! and it ends with Done, which leads onto the computer list.
//!
//! The step's actions (Back, Next, Continue, Done, and Check Again where it is offered) are
//! pinned under its column ([`arrange`]), so a step taller than the window never looks finished
//! with its way on out of sight.

#[cfg(test)]
mod tests;

use crate::live::{HeldWords, Moment, Speak};
use rdx_app_chrome::hub::{Act, Block, Control, Step, Tone};
use rdx_words::app_shell;

/// Whether the Welcome opens by itself at launch, decided once, as soon as the preferences are
/// read.
#[derive(Default)]
pub struct AtLaunch {
    is_decided: bool,
}

impl AtLaunch {
    /// `welcome_shown` is the saved preference, None while the preferences are not read yet;
    /// `is_covered` says another sheet is open, which nothing opens over. True once, when the
    /// Welcome opens now.
    pub fn decide(&mut self, welcome_shown: Option<bool>, is_covered: bool) -> bool {
        let Some(welcome_shown) = welcome_shown else {
            return false;
        };
        if std::mem::replace(&mut self.is_decided, true) {
            return false;
        }
        !welcome_shown && !is_covered
    }
}

/// How one drawing of the Welcome stands to the one before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepDrawn {
    /// Its first drawing since it opened: its heading takes the keyboard, and nothing is told,
    /// since a screen reader reads the dialog with its step's words as it opens.
    Opened,
    /// Another step than the last drawing's: its heading alone takes the keyboard, now, and
    /// nothing is handed on to whatever stands where the pressed control stood; the step's
    /// words are told once the keyboard has settled ([`StepFocus::told`]).
    Changed,
    /// The same step: the keyboard stays where the person put it, or the renderer hands it on
    /// within the step.
    Same,
}

/// The step the keyboard last went to the heading of, and what is told of the step the
/// Welcome changed to.
#[derive(Default)]
pub struct StepFocus {
    shown: Option<Step>,
    /// HOST-SUPPLIED in part (a card's line, a failure sentence); never logged. The words of
    /// the step the Welcome last changed to, made as it changed, so a change of its state while
    /// it stands is not told; None since it opened.
    told: Option<String>,
    words: HeldWords,
}

impl StepFocus {
    /// The Welcome opened: its first drawing puts the keyboard on its heading and tells nothing.
    pub fn reset(&mut self) {
        self.shown = None;
        self.told = None;
        self.words = HeldWords::default();
    }

    /// The Welcome draws `step` with `blocks`: whether it opened, changed step or stays.
    pub fn moves_to(&mut self, step: Step, blocks: &[Block]) -> StepDrawn {
        match self.shown.replace(step) {
            None => {
                self.told = None;
                StepDrawn::Opened
            }
            Some(shown) if shown == step => StepDrawn::Same,
            Some(_) => {
                self.told = Some(step_words(blocks)).filter(|words| !words.is_empty());
                // Said again where a step's words are those of the step before.
                self.words = HeldWords::default();
                StepDrawn::Changed
            }
        }
    }

    /// The told words of this drawing, judged `at`, and whether they reach the reader in it:
    /// held until the keyboard has settled after its last move, such as the drawing of a step
    /// change makes. None: nothing is told.
    pub fn told(&mut self, at: Moment) -> Option<(String, Speak)> {
        let speak = self.words.speak(self.told.as_deref(), at);
        self.told.clone().map(|words| (words, speak))
    }
}

/// What is told of a step as the Welcome changes to it, from the step's blocks: its Hero's
/// sentence, then what the blocks before its first section heading say of where things stand
/// (a later Hero's title and sentence, a card's title, line and word of state, a hosting
/// change's title and line, a paragraph, a wait's sentence). Never a control's label, a field,
/// a code or a link. Each piece is a sentence: a full stop is added only where it has no end
/// of its own, and a piece already said is not said again. HOST-SUPPLIED in part; never logged.
pub fn step_words(blocks: &[Block]) -> String {
    let mut pieces: Vec<&str> = Vec::new();
    let mut is_first_hero = true;
    for (_, block) in told_blocks(blocks) {
        match block {
            Block::Hero { title, body } => {
                if !std::mem::replace(&mut is_first_hero, false) {
                    pieces.push(title);
                }
                pieces.push(body);
            }
            Block::Card {
                title, note, state, ..
            } => {
                pieces.push(title);
                pieces.extend(note.as_deref());
                pieces.extend(state.as_ref().map(|state| state.word.as_str()));
            }
            Block::Progress { title, note, .. } => {
                pieces.push(title);
                pieces.extend(note.as_deref());
            }
            Block::Paragraph { text, .. } | Block::Loading(text) => pieces.push(text),
            // A heading ends what is told ([`told_blocks`]).
            Block::Heading(_)
            | Block::Code { .. }
            | Block::Secret(_)
            | Block::Field { .. }
            | Block::Buttons(_)
            | Block::Meter { .. }
            | Block::Feature { .. }
            | Block::List { .. }
            | Block::Armed(_) => {}
        }
    }
    sentences(pieces)
}

/// The failure paragraphs a step change tells in [`step_words`], by their place among `blocks`
/// and with their words: the renderer draws them plain, so they are not told a second time by
/// their own region ([`crate::blocks::Blocks::say_failures`]).
pub fn said_failures(blocks: &[Block]) -> Vec<(usize, String)> {
    told_blocks(blocks)
        .filter_map(|(index, block)| match block {
            Block::Paragraph {
                text,
                tone: Tone::Failure,
            } => Some((index, text.clone())),
            _ => None,
        })
        .collect()
}

/// The blocks a step change tells, with their places: those before the step's first section
/// heading. [`step_words`] and [`said_failures`] both read them here, so the two cannot drift.
fn told_blocks(blocks: &[Block]) -> impl Iterator<Item = (usize, &Block)> {
    blocks
        .iter()
        .enumerate()
        .take_while(|(_, block)| !matches!(block, Block::Heading(_)))
}

/// `pieces` as sentences, a space apart: each trimmed, an empty one or one already said left
/// out, and a full stop added where it has no end of its own.
fn sentences(pieces: Vec<&str>) -> String {
    let mut said: Vec<&str> = Vec::with_capacity(pieces.len());
    for piece in pieces.into_iter().map(str::trim) {
        if !piece.is_empty() && !said.contains(&piece) {
            said.push(piece);
        }
    }
    said.into_iter()
        .map(|piece| {
            if ends_a_sentence(piece) {
                piece.to_owned()
            } else {
                format!("{piece}.")
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether `piece` ends as a sentence does, a closing quote or bracket after its end aside.
fn ends_a_sentence(piece: &str) -> bool {
    piece
        .trim_end_matches(['"', '\'', ')', ']', '\u{201d}', '\u{2019}'])
        .ends_with(['.', '!', '?', '\u{2026}'])
}

/// The Welcome's blocks as the cover draws them: `blocks[..footer_at]` scroll in the column and
/// `blocks[footer_at..]` stay in view under it.
pub struct Arranged {
    pub blocks: Vec<Block>,
    pub footer_at: usize,
}

/// Takes the step's actions out of the hub's blocks and puts them last, so the cover can keep
/// them in view whatever the step's length: Check Again, once (the hub offers it under a
/// failure sentence and on the Tailscale card, and one step can show both; two of one would
/// only confuse), then the step's own row (Back, Next, Continue, Done). Every other block
/// keeps its place and order. The footer's blocks stay in the one list, after the body, so
/// Tab, focus recovery and Enter in a field read the same places as for any other surface.
pub fn arrange(blocks: Vec<Block>) -> Arranged {
    let step_row = blocks.iter().rposition(|block| match block {
        Block::Buttons(controls) => controls.iter().any(is_step_action),
        _ => false,
    });
    let mut check_again = None;
    let mut body = Vec::with_capacity(blocks.len());
    let mut step_actions = None;
    for (index, block) in blocks.into_iter().enumerate() {
        if Some(index) == step_row {
            step_actions = Some(block);
            continue;
        }
        match block {
            Block::Buttons(controls) => {
                let rest = without_check_again(controls, &mut check_again);
                if !rest.is_empty() {
                    body.push(Block::Buttons(rest));
                }
            }
            Block::Card {
                title,
                spoken_title,
                note,
                state,
                controls,
            } => body.push(Block::Card {
                title,
                spoken_title,
                note,
                state,
                controls: without_check_again(controls, &mut check_again),
            }),
            Block::Progress {
                title,
                note,
                state,
                details,
                expanded,
                controls,
            } => body.push(Block::Progress {
                title,
                note,
                state,
                details,
                expanded,
                controls: without_check_again(controls, &mut check_again),
            }),
            other => body.push(other),
        }
    }
    let footer_at = body.len();
    body.extend(check_again.map(|control| Block::Buttons(vec![control])));
    body.extend(step_actions);
    Arranged {
        blocks: body,
        footer_at,
    }
}

fn is_step_action(control: &Control) -> bool {
    matches!(
        control,
        Control::Button {
            act: Act::WelcomeNext | Act::WelcomeBack | Act::WelcomeDone,
            ..
        }
    )
}

/// `controls` without Check Again, which is kept in `kept` when it is the first one met.
fn without_check_again(controls: Vec<Control>, kept: &mut Option<Control>) -> Vec<Control> {
    controls
        .into_iter()
        .filter_map(|control| {
            let is_check_again = matches!(
                &control,
                Control::Button { label, .. } if label == app_shell::CHECK_AGAIN
            );
            if !is_check_again {
                return Some(control);
            }
            kept.get_or_insert(control);
            None
        })
        .collect()
}

/// The Welcome's name: its step's title, from the step's Hero.
pub fn title(blocks: &[Block]) -> String {
    blocks
        .iter()
        .find_map(|block| match block {
            Block::Hero { title, .. } => Some(title.clone()),
            _ => None,
        })
        .unwrap_or_else(|| app_shell::WELCOME.to_owned())
}
