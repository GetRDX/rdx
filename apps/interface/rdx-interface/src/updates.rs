//! The updater's surface in the interface, apart from GPUI: the timed checks' cadence, the
//! update card's faces, what the window's told line says of a check, and Settings' Check for
//! Updates… button. The state machine is the shells' own (`rdx_app_chrome::updater`,
//! `docs/superpowers/specs/2026-10-28-app-updater-design.md`, "The GPUI interface").
//!
//! The interface asks the trusted `rdx` (`Request::UpdateCheck`) and never reads a feed itself.
//! What it offers is the update of RDX, this window included: the interface lives in the RDX
//! app's own tree, so the update names this process (`--reopen-app`), `rdx update` closes this
//! window with the rest of the app, and the new build opens it again. The card says so before
//! and while it runs. An answer that comes while this window is still open (nothing newer, or
//! this window could not be closed) is told as `rdx` words it, and never claims a restart. An
//! update that fails after this window closed for it opens the window again on the build in
//! place with the failure's kind (`--update-failed`): that window checks at once, as a check on
//! request does, and where it finds the build its card is the offer with the failure inside, as
//! an update that failed in the window leaves it; where it finds nothing newer, or fails, it is
//! that check and nothing more.
//!
//! A timed check is ambient: it says nothing unless it finds a build, and its card is no live
//! region. A check the person asked for tells its progress and end on the told line, and a card
//! it puts up is a told live region ([`CardVoice`]). A timed check that comes while an offer
//! stands is held: it still runs, the card stays as it is, and its result applies once the offer
//! goes. An update that went through, or a check the person asks for, makes it moot. The asking
//! runs in [`ask`], the GPUI side in [`runner`], the card's drawing in [`paint`].

pub mod ask;
pub mod paint;
pub mod runner;
#[cfg(test)]
mod tests;

use crate::commands;
use crate::faults::Faults;
use crate::kit::Voice;
use crate::live::{HeldWords, Moment, Speak};
use rdx_app_chrome::hub::Mark;
use rdx_app_chrome::updater::{
    EVERY_MS, FIRST_CHECK_MS, Phase, Updater, install_sentence, refused_install_sentence,
};
use rdx_control::app_bridge::{Answer, Fault, Request, UpdateCheck};
use rdx_control::interface::UpdateFailure;
use rdx_words::{app_bridge, app_shell, interface};
use std::time::Duration;

/// What a timed tick does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tick {
    /// The saved preferences are not read yet: decide once they are.
    Wait,
    /// The switch is off: no request, and no `rdx` is started.
    Skip,
    Check,
}

/// What a timed tick does, by the switch as it stands now.
pub fn tick(has_read_prefs: bool, is_on: bool) -> Tick {
    match (has_read_prefs, is_on) {
        (false, _) => Tick::Wait,
        (true, false) => Tick::Skip,
        (true, true) => Tick::Check,
    }
}

/// The log line of a tick the switch skipped.
pub const SKIPPED_LOG: &str = "[interface update] timed check skipped: off";

/// The timed checks' first wait after the home window opens, and their period.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timing {
    pub first_ms: u64,
    pub every_ms: u64,
}

impl Timing {
    /// The shells' cadence, or the `update-timer` fault's.
    pub fn of(faults: &Faults) -> Timing {
        let (first_ms, every_ms) = faults
            .update_timer()
            .unwrap_or((u64::from(FIRST_CHECK_MS), u64::from(EVERY_MS)));
        Timing { first_ms, every_ms }
    }
}

/// What the update card shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Face {
    /// A newer build, with the update button (not on Linux) and Later. `failure`: the update
    /// just failed, said inside the card; its button is the retry.
    Offer {
        title: String,
        failure: Option<String>,
    },
    /// The update runs: no buttons.
    Installing { title: String },
    /// A check the person asked for got no answer, with Retry and Dismiss.
    CheckFailed { sentence: &'static str },
}

impl Face {
    /// The sentence under the title, which the painter draws where there is one: an offer says
    /// what the update changes. Mid-install the card is a status display with no actions, so it
    /// holds the installing line alone, and a failed check's card holds only its failure.
    pub fn note(&self) -> Option<&'static str> {
        match self {
            Face::Offer { .. } => Some(note()),
            Face::Installing { .. } | Face::CheckFailed { .. } => None,
        }
    }
}

/// The update card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Card {
    pub face: Face,
    /// The card answers something the person did (a check they asked for, the update they
    /// pressed), so its news is said; a card a timed check put up is ambient.
    pub is_asked: bool,
}

impl Card {
    /// The card's news, the line said where it is asked for: what went wrong, the update under
    /// way, or the offer.
    pub fn news(&self) -> &str {
        match &self.face {
            Face::Offer {
                failure: Some(failure),
                ..
            } => failure,
            Face::Offer { title, .. } => title,
            Face::Installing { .. } => interface::UPDATE_INSTALLING,
            Face::CheckFailed { sentence } => sentence,
        }
    }
}

/// The sentence under an offer: what the update changes, or on Linux how to update instead.
pub fn note() -> &'static str {
    if commands::can_update_app() {
        interface::UPDATE_NOTE
    } else {
        interface::UPDATE_NOTE_PACKAGE
    }
}

/// The sentence under Settings' switch: the cadence, and where the card can install, that an
/// install waits for the person. On Linux the card has no update button, so the note stops at
/// the checks.
pub fn switch_note() -> &'static str {
    if commands::can_update_app() {
        app_shell::AUTO_UPDATE_CHECK_NOTE
    } else {
        interface::AUTO_UPDATE_CHECK_NOTE_PACKAGE
    }
}

/// Settings' button: its words, and whether it can be pressed.
pub fn check_button(updates: &Updates) -> (&'static str, bool) {
    if updates.is_busy() {
        (app_shell::CHECKING_FOR_UPDATES, false)
    } else {
        (app_shell::CHECK_FOR_UPDATES, true)
    }
}

/// A check that started.
#[derive(Debug, PartialEq, Eq)]
pub struct Started {
    /// The request to send; None where the check under way answers this one.
    pub request: Option<Request>,
    /// The check is the person's: "Checking for updates…" is told.
    pub tells_progress: bool,
    /// A timed check that came while an offer stands: its answer goes to
    /// [`Updates::held_checked`], not [`Updates::checked`].
    pub is_held: bool,
}

/// What came of an answer.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    /// Told on the line of the place on screen.
    pub told: Option<(String, Mark)>,
    /// The check's "Checking for updates…" goes from the line that holds it.
    pub ends_progress: bool,
    /// The line on standard error; None for an answer nothing waited for.
    pub log: Option<String>,
    /// The update failed in this window: its card is the offer again, with the failure inside
    /// and the button that is the remedy.
    pub is_install_failed: bool,
}

/// What went wrong, said on the card.
#[derive(Debug)]
enum Failure {
    Check(&'static str),
    Install(String),
}

/// A timed check that came while an offer stands. It runs, but its answer waits until the offer
/// goes, so the card the person is deciding on is never hidden or replaced under them.
#[derive(Debug, Default)]
enum Held {
    /// No timed check is held.
    #[default]
    None,
    /// It asked while the offer stood; its answer has not come.
    Asking,
    /// Its answer, which applies once the offer goes.
    Answered(Result<Answer, Fault>),
    /// It asked, but its answer will go nowhere when it comes: the person asked for a check
    /// themselves, or the update that went through replaced the `rdx` it asked.
    Moot,
}

impl Held {
    /// A held request is in flight, so no second one is sent.
    fn is_out(&self) -> bool {
        matches!(self, Held::Asking | Held::Moot)
    }

    /// What this holds once its answer can no longer apply: a request in flight still has an
    /// answer to drop, and a stored answer goes at once.
    fn moot(&self) -> Held {
        if self.is_out() {
            Held::Moot
        } else {
            Held::None
        }
    }
}

#[derive(Debug, Default)]
pub struct Updates {
    updater: Updater,
    failure: Option<Failure>,
    is_asked: bool,
    held: Held,
    /// The update that did not go through before `rdx update` opened this window again, which
    /// the first check's answer puts inside the offer where it finds the build, and drops
    /// otherwise ([`Self::after_failed_update`]).
    carried: Option<UpdateFailure>,
}

impl Updates {
    /// The card, or None where it shows nothing (also while a check runs, as in the shells).
    pub fn card(&self) -> Option<Card> {
        let face = match (self.updater.phase(), &self.failure) {
            (Phase::Installing(check), _) => Face::Installing {
                title: title(check),
            },
            (_, Some(Failure::Check(sentence))) => Face::CheckFailed { sentence },
            (Phase::Available(check), failure) => Face::Offer {
                title: title(check),
                failure: match failure {
                    Some(Failure::Install(words)) => Some(words.clone()),
                    _ => None,
                },
            },
            (Phase::Idle | Phase::Checking { .. }, _) => return None,
        };
        Some(Card {
            face,
            is_asked: self.is_asked,
        })
    }

    /// A check the person asked for, or the update, is under way.
    pub fn is_busy(&self) -> bool {
        matches!(
            self.updater.phase(),
            Phase::Checking { on_request: true } | Phase::Installing(_)
        )
    }

    /// An offer stands: the card is the offer, whether or not an update failed inside it.
    fn is_offer_standing(&self) -> bool {
        matches!(
            self.card(),
            Some(Card {
                face: Face::Offer { .. },
                ..
            })
        )
    }

    /// Starts a check (`on_request`: the person asked). A new check takes the card's failure
    /// away; one the person asks during a timed check is answered by that one.
    ///
    /// A timed check that comes while an offer stands is held: it still runs, but the card stays
    /// as it is and its result applies once the offer goes, since an offer is a decision the
    /// person is making. An update that went through, or a check the person asks for, makes the
    /// held check moot. One held check is out at a time.
    pub fn check(&mut self, on_request: bool) -> Started {
        if !on_request && (self.held.is_out() || self.is_offer_standing()) {
            return self.hold_check();
        }
        let request = self.updater.check(on_request);
        let Phase::Checking { on_request: asked } = *self.updater.phase() else {
            return Started {
                request,
                tells_progress: false,
                is_held: false,
            };
        };
        if request.is_some() || asked {
            self.failure = None;
        }
        self.is_asked = asked;
        if asked {
            self.held = self.held.moot();
        }
        Started {
            request,
            tells_progress: on_request,
            is_held: false,
        }
    }

    /// The check of a window that `rdx update` opened again after the update it asked for did
    /// not go through (`--update-failed`): it starts at once and is the person's, as a check on
    /// request is, since it goes on with the install they asked for.
    pub fn after_failed_update(&mut self, failure: UpdateFailure) -> Started {
        let started = self.check(true);
        // Where the card cannot install (Linux), it has no button to retry with, so it offers
        // the build as any check on request does.
        if commands::can_update_app() {
            self.carried = Some(failure);
        }
        started
    }

    /// A timed check beside the offer: the request, unless a held one is out. The updater, the
    /// failure and the card stay as they are, and a held answer an older check left is replaced
    /// by this newer check's.
    fn hold_check(&mut self) -> Started {
        let request = if self.held.is_out() {
            None
        } else {
            self.held = Held::Asking;
            Some(Request::UpdateCheck)
        };
        Started {
            request,
            tells_progress: false,
            is_held: true,
        }
    }

    /// What a held check answered. It applies at once where the offer has gone meanwhile (Later),
    /// is kept where the offer or the update still stands, and is dropped where it went moot.
    pub fn held_checked(&mut self, answer: Result<Answer, Fault>) -> Outcome {
        let kind = check_kind(&answer);
        let end = match self.held {
            Held::Asking if matches!(self.updater.phase(), Phase::Idle) => {
                self.held = Held::None;
                return self.apply_as_timed(answer);
            }
            Held::Asking => {
                self.held = Held::Answered(answer);
                "held"
            }
            Held::Moot => {
                self.held = Held::None;
                "dropped"
            }
            Held::None | Held::Answered(_) => "dropped",
        };
        Outcome {
            log: Some(format!("[interface update] check timed: {kind}, {end}")),
            ..Outcome::default()
        }
    }

    /// An answer of a held check, taken as the timed check it was.
    fn apply_as_timed(&mut self, answer: Result<Answer, Fault>) -> Outcome {
        self.updater.check(false);
        self.is_asked = false;
        self.checked(answer)
    }

    /// What a check answered.
    pub fn checked(&mut self, answer: Result<Answer, Fault>) -> Outcome {
        let Phase::Checking { on_request: asked } = *self.updater.phase() else {
            return Outcome::default();
        };
        let failure = check_failure(&answer);
        let kind = check_kind(&answer);
        let carried = self.carried.take();
        self.updater.checked(answer);
        let log = Some(format!(
            "[interface update] check {}: {kind}",
            if asked { "asked" } else { "timed" }
        ));
        if !asked {
            return Outcome {
                log,
                ..Outcome::default()
            };
        }
        let mut is_install_failed = false;
        let told = match failure {
            Some(sentence) => {
                self.failure = Some(Failure::Check(sentence));
                None
            }
            None if self.updater.offer().is_some() => {
                // The offer again with the failure inside, as an update that failed in this
                // window leaves it.
                if let Some(carried) = carried {
                    self.failure = Some(Failure::Install(carried.sentence().to_owned()));
                    is_install_failed = true;
                }
                None
            }
            None => Some((app_bridge::UPDATED.to_owned(), Mark::Ok)),
        };
        Outcome {
            told,
            ends_progress: true,
            log,
            is_install_failed,
        }
    }

    /// Later: the offer goes until a check finds another build, or the person asks. A held
    /// result applies now, as the timed check it was.
    pub fn later(&mut self) {
        self.updater.later();
        self.failure = None;
        match std::mem::take(&mut self.held) {
            // Its answer was logged as it came.
            Held::Answered(answer) => {
                self.apply_as_timed(answer);
            }
            out => self.held = out,
        }
    }

    /// Dismiss on a failed check: the card goes.
    pub fn dismiss(&mut self) {
        if matches!(self.failure, Some(Failure::Check(_))) {
            self.failure = None;
        }
    }

    /// The update of RDX, this window included: the request to send, naming this process so
    /// that `rdx update` closes this window with the app and opens it again from the new build
    /// once this process has ended. None where nothing is on offer, an update runs or the
    /// platform has none.
    pub fn install(&mut self) -> Option<Request> {
        if !commands::can_update_app() {
            return None;
        }
        let request = self.updater.install(std::process::id())?;
        self.failure = None;
        self.is_asked = true;
        Some(request)
    }

    /// What the update answered: one that went through is told, one that failed is said on the
    /// card, which offers the build again.
    pub fn installed(&mut self, answer: Result<Answer, Fault>) -> Outcome {
        if !matches!(self.updater.phase(), Phase::Installing(_)) {
            return Outcome::default();
        }
        let (words, mark, kind) = install_words(&answer);
        self.updater.installed(answer);
        let is_install_failed = mark != Mark::Ok;
        let told = if is_install_failed {
            self.failure = Some(Failure::Install(words));
            None
        } else {
            self.held = self.held.moot();
            Some((words, mark))
        };
        Outcome {
            told,
            ends_progress: false,
            log: Some(format!("[interface update] install: {kind}")),
            is_install_failed,
        }
    }
}

fn title(check: &UpdateCheck) -> String {
    app_shell::update_available(
        check.published.as_deref().unwrap_or_default(),
        &check.current,
    )
}

/// The card's sentence for a check that got no build list, or None for one that did: a fault of
/// the bridge in the interface's words, anything else the app's check sentence. Whatever `rdx`
/// answered names files and commands, so none of it is shown.
fn check_failure(answer: &Result<Answer, Fault>) -> Option<&'static str> {
    match answer {
        Ok(Answer::UpdateCheck(_)) => None,
        Err(fault) => Some(fault_words(fault)),
        Ok(_) => Some(app_bridge::UPDATE_CHECK_FAILED),
    }
}

fn check_kind(answer: &Result<Answer, Fault>) -> &'static str {
    match answer {
        Ok(Answer::UpdateCheck(check)) if check.published.is_some() => "available",
        Ok(Answer::UpdateCheck(_)) => "up_to_date",
        Ok(_) => "failed",
        Err(_) => "fault",
    }
}

/// How the update ended, in words a window shows, with its mark and its log word. Only known
/// `rdx_words::app_bridge` sentences pass through; raw CLI output falls back to generic copy.
fn install_words(answer: &Result<Answer, Fault>) -> (String, Mark, &'static str) {
    match answer {
        Ok(Answer::Done(done)) if done.ok => (
            install_sentence(true, &done.lines).to_owned(),
            Mark::Ok,
            "updated",
        ),
        Ok(Answer::Done(done)) => (
            install_sentence(false, &done.lines).to_owned(),
            Mark::Failure,
            "failed",
        ),
        Ok(Answer::Refused { sentence }) => (
            refused_install_sentence(sentence).to_owned(),
            Mark::Failure,
            "failed",
        ),
        Ok(_) => (
            app_bridge::UPDATE_FAILED.to_owned(),
            Mark::Failure,
            "failed",
        ),
        Err(fault) => (fault_words(fault).to_owned(), Mark::Failure, "fault"),
    }
}

/// A fault of running an operational request, as Paste Guest Link and a join say it.
fn fault_words(fault: &Fault) -> &'static str {
    match fault {
        Fault::Failed => interface::HELPER_FAILED,
    }
}

/// How the card's news reaches a screen reader: one card a drawing.
#[derive(Default)]
pub struct CardVoice {
    words: HeldWords,
    /// The news drawn last, to tell new news from news already drawn.
    drawn: Option<String>,
}

impl CardVoice {
    /// How this drawing at `at` says `card`'s news, and how much later the window is woken for
    /// news that waits on the keyboard. An ambient card is read where the reader comes to it. A
    /// card the person asked for is a told live region whose new news is held its first drawing,
    /// since the drawing that shows it may move the keyboard, and then waits until the keyboard
    /// has settled (`crate::live`).
    pub fn voice(&mut self, card: Option<&Card>, at: Moment) -> (Voice, Option<Duration>) {
        let Some(card) = card.filter(|card| card.is_asked) else {
            self.drawn = None;
            self.words.speak(None, at);
            return (Voice::Plain, None);
        };
        let news = card.news();
        let is_new = self.drawn.as_deref() != Some(news);
        self.drawn = Some(news.to_owned());
        let at = if is_new { Moment::moving(at.now) } else { at };
        match self.words.speak(Some(news), at) {
            Speak::Later(left) => (Voice::Held, (!is_new).then_some(left)),
            Speak::Now => (Voice::Told, None),
        }
    }
}
