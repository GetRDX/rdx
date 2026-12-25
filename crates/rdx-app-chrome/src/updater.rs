//! The app's updater, as the macOS app has it (`docs/superpowers/specs/2026-10-28-app-updater-design.md`):
//! it asks the trusted `rdx` whether its channel has a newer build, offers it on a card, and
//! on request has `rdx update` install it. When the update closes this app (its copy is older
//! than the one the new `rdx` pins), the new `rdx` opens the new app (`rdx update
//! --reopen-app`); when it leaves it open, only the CLI changed and the card says the CLI's
//! last line. Plain Rust: the window runs the requests off its thread and hands back the
//! answers, and keeps the clock.

use rdx_control::app_bridge::{Answer, Fault, Request, UpdateCheck};

/// How long after the home window first opens the first timed check runs.
pub const FIRST_CHECK_MS: u32 = 5_000;
/// How often the timed checks run after that.
pub const EVERY_MS: u32 = 6 * 60 * 60 * 1000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Checking { on_request: bool },
    Available(UpdateCheck),
    Installing(UpdateCheck),
}

#[derive(Debug)]
pub struct Updater {
    phase: Phase,
    /// What the phase was before the check under way, to go back to.
    before: Option<Phase>,
    /// The build the person chose Later for.
    dismissed: Option<String>,
}

impl Default for Updater {
    fn default() -> Updater {
        Updater {
            phase: Phase::Idle,
            before: None,
            dismissed: None,
        }
    }
}

/// What came of a check or an install, for the window's toasts: a sentence and whether it
/// went well.
pub type Said = Vec<(String, bool)>;

impl Updater {
    pub fn phase(&self) -> &Phase {
        &self.phase
    }

    /// The build on offer, and whether it is being installed.
    pub fn offer(&self) -> Option<(&UpdateCheck, bool)> {
        match &self.phase {
            Phase::Available(check) => Some((check, false)),
            Phase::Installing(check) => Some((check, true)),
            Phase::Idle | Phase::Checking { .. } => None,
        }
    }

    /// A check: the request to send, or None while a check or an install is under way. A check
    /// the person asks for during a timed one is answered by that one.
    pub fn check(&mut self, on_request: bool) -> Option<Request> {
        match &mut self.phase {
            Phase::Checking { on_request: asked } => {
                *asked |= on_request;
                return None;
            }
            Phase::Installing(_) => return None,
            Phase::Idle | Phase::Available(_) => {}
        }
        self.before = Some(std::mem::replace(
            &mut self.phase,
            Phase::Checking { on_request },
        ));
        Some(Request::UpdateCheck)
    }

    /// What the check found. A check the person asked for says what it found, even nothing;
    /// a timed one is quiet unless it has a build to offer.
    pub fn checked(&mut self, answer: Result<Answer, Fault>) -> Said {
        let Phase::Checking { on_request } = self.phase else {
            return Vec::new();
        };
        let before = self.before.take().unwrap_or(Phase::Idle);
        match answer {
            Ok(Answer::UpdateCheck(check)) => {
                let offers =
                    check.published.is_some() && (on_request || check.published != self.dismissed);
                if offers {
                    self.phase = Phase::Available(check);
                    return Vec::new();
                }
                self.phase = if check.published.is_none() {
                    Phase::Idle
                } else {
                    before
                };
                // Nothing newer is said in the app's words: whatever `rdx` sent is its own.
                let lines = match check.published {
                    None => vec![rdx_words::app_bridge::UPDATED.to_owned()],
                    Some(_) => Vec::new(),
                };
                said(on_request, lines, true)
            }
            other => {
                self.phase = before;
                said(on_request, check_failure_lines(other), false)
            }
        }
    }

    /// Hides the offer until a check finds another build, or the person asks.
    pub fn later(&mut self) {
        if let Phase::Available(check) = &self.phase {
            self.dismissed = check.published.clone();
            self.phase = Phase::Idle;
        }
    }

    /// Installs the offered build: the request to send, naming the process of the window that
    /// asks (the app's own, or the interface's, which `rdx update` closes with the app and
    /// opens again), or None where nothing is on offer or an install is under way.
    pub fn install(&mut self, app_pid: u32) -> Option<Request> {
        let Phase::Available(check) = &self.phase else {
            return None;
        };
        self.phase = Phase::Installing(check.clone());
        Some(Request::Update {
            app_pid: Some(app_pid),
        })
    }

    /// What the install answered. Where `rdx update` closed this app, this never runs. Both
    /// success and failure map through the known `rdx-words::app_bridge` sentences so raw CLI
    /// output never reaches a window.
    pub fn installed(&mut self, answer: Result<Answer, Fault>) -> Said {
        let Phase::Installing(check) = std::mem::replace(&mut self.phase, Phase::Idle) else {
            return Vec::new();
        };
        match answer {
            Ok(Answer::Done(done)) if done.ok => said(
                true,
                vec![install_sentence(true, &done.lines).to_owned()],
                true,
            ),
            other => {
                self.phase = Phase::Available(check);
                said(true, failure_lines(other), false)
            }
        }
    }
}

/// Maps an update install's `Answer::Done` lines to one known `rdx_words::app_bridge` sentence,
/// discarding any raw CLI output.
pub fn install_sentence(ok: bool, lines: &[String]) -> &'static str {
    use rdx_words::app_bridge;
    if ok {
        const OK_SENTENCES: [&str; 4] = [
            app_bridge::UPDATED,
            app_bridge::UPDATED_HOSTING_RESTARTED,
            app_bridge::UPDATED_HOSTING_NOT_RESTARTED,
            app_bridge::UPDATED_HOSTING_ELEVATED,
        ];
        lines
            .last()
            .and_then(|last| OK_SENTENCES.into_iter().find(|&known| known == last))
            .unwrap_or(app_bridge::UPDATED)
    } else {
        const FAIL_SENTENCES: [&str; 4] = [
            app_bridge::UPDATE_APP_FOLDER_LOCKED,
            app_bridge::UPDATE_WINDOW_BUSY,
            app_bridge::UPDATE_FAILED,
            app_bridge::NOT_ON_THIS_PLATFORM,
        ];
        lines
            .iter()
            .rev()
            .find_map(|line| FAIL_SENTENCES.into_iter().find(|&known| known == line))
            .unwrap_or(app_bridge::UPDATE_FAILED)
    }
}

/// Maps an update install's `Answer::Refused` sentence to a known `rdx_words::app_bridge` failure
/// sentence so raw CLI output never reaches a window.
pub fn refused_install_sentence(sentence: &str) -> &'static str {
    use rdx_words::app_bridge;
    const FAIL_SENTENCES: [&str; 4] = [
        app_bridge::UPDATE_APP_FOLDER_LOCKED,
        app_bridge::UPDATE_WINDOW_BUSY,
        app_bridge::UPDATE_FAILED,
        app_bridge::NOT_ON_THIS_PLATFORM,
    ];
    FAIL_SENTENCES
        .into_iter()
        .find(|&known| known == sentence)
        .unwrap_or(app_bridge::UPDATE_FAILED)
}

fn said(is_said: bool, lines: Vec<String>, ok: bool) -> Said {
    if !is_said || lines.is_empty() {
        return Vec::new();
    }
    vec![(lines.join("\n"), ok)]
}

/// What a check that got no build list says: the bridge's own sentence for a fault of the
/// bridge, else the app's one sentence. Whatever `rdx` answered names files and commands
/// (an unsigned manifest, a channel it could not read), so none of it reaches a window.
fn check_failure_lines(answer: Result<Answer, Fault>) -> Vec<String> {
    match answer {
        Err(fault) => vec![fault.sentence()],
        Ok(_) => vec![rdx_words::app_bridge::UPDATE_CHECK_FAILED.to_owned()],
    }
}

fn failure_lines(answer: Result<Answer, Fault>) -> Vec<String> {
    match answer {
        Ok(Answer::Done(done)) => vec![install_sentence(false, &done.lines).to_owned()],
        Ok(Answer::Refused { sentence }) => vec![refused_install_sentence(&sentence).to_owned()],
        Ok(_) => vec![rdx_words::app_bridge::UPDATE_FAILED.to_owned()],
        Err(fault) => vec![fault.sentence()],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_control::app_bridge::Done;

    fn found(published: Option<&str>) -> Result<Answer, Fault> {
        Ok(Answer::UpdateCheck(UpdateCheck {
            current: "rdx 0.1.0 (a)".into(),
            published: published.map(str::to_owned),
            sentence: match published {
                Some(_) => "rdx 0.1.0 (a) → rdx 0.1.0 (b)".into(),
                // What `rdx update --check` prints, which the app does not show.
                None => "rdx 0.1.0 (a) is the newest build of this channel.".into(),
            },
        }))
    }

    fn done(ok: bool, lines: &[&str]) -> Result<Answer, Fault> {
        Ok(Answer::Done(Done {
            ok,
            lines: lines.iter().map(|line| (*line).to_owned()).collect(),
        }))
    }

    #[test]
    fn a_timed_check_is_quiet_unless_it_finds_a_build_and_a_requested_one_says_what_it_found() {
        let mut updater = Updater::default();
        assert_eq!(updater.check(false), Some(Request::UpdateCheck));
        assert!(updater.checked(found(None)).is_empty());
        assert_eq!(updater.phase(), &Phase::Idle);

        updater.check(false);
        assert!(updater.checked(Err(Fault::Failed)).is_empty());

        updater.check(true);
        assert_eq!(
            updater.checked(found(None)),
            vec![(rdx_words::app_bridge::UPDATED.to_owned(), true)]
        );
        assert_eq!(updater.phase(), &Phase::Idle);
    }

    /// A check that did not get through says so in the app's own sentence: never what `rdx`
    /// printed (on hardware, "The published build … has no signature, so this rdx does not
    /// trust it. Nothing was installed."), whatever form the answer took. A fault of the
    /// bridge itself says the bridge's sentence, which is the app's too.
    #[test]
    fn a_check_that_failed_says_the_apps_sentence_never_the_clis() {
        let printed = "The published build v0.2.0-rc.1-x has no signature, so this rdx does not trust it. Nothing was installed.";
        for answer in [
            Ok(Answer::Refused {
                sentence: printed.into(),
            }),
            done(false, &[printed]),
        ] {
            let mut updater = Updater::default();
            updater.check(true);
            assert_eq!(
                updater.checked(answer),
                vec![(rdx_words::app_bridge::UPDATE_CHECK_FAILED.to_owned(), false)]
            );
            assert_eq!(updater.phase(), &Phase::Idle);
        }
        let mut updater = Updater::default();
        updater.check(true);
        assert_eq!(
            updater.checked(Err(Fault::Failed)),
            vec![(Fault::Failed.sentence(), false)]
        );
    }

    #[test]
    fn a_check_asked_for_during_a_timed_one_is_answered_by_it() {
        let mut updater = Updater::default();
        assert_eq!(updater.check(false), Some(Request::UpdateCheck));
        assert_eq!(
            updater.check(true),
            None,
            "a second check waits for the first"
        );
        assert_eq!(
            updater.checked(found(None)),
            vec![(rdx_words::app_bridge::UPDATED.to_owned(), true)]
        );

        // After Later, the timed check under way offers the hidden build to the person who asked.
        updater.check(false);
        updater.checked(found(Some("rdx 0.1.0 (b)")));
        updater.later();
        updater.check(false);
        updater.check(true);
        updater.checked(found(Some("rdx 0.1.0 (b)")));
        assert!(
            updater.offer().is_some(),
            "the build stayed hidden from the person who asked"
        );
    }

    #[test]
    fn later_hides_a_build_from_timed_checks_until_another_is_found_or_the_person_asks() {
        let mut updater = Updater::default();
        updater.check(false);
        assert!(updater.checked(found(Some("rdx 0.1.0 (b)"))).is_empty());
        assert!(updater.offer().is_some());
        updater.later();
        assert!(updater.offer().is_none());

        updater.check(false);
        updater.checked(found(Some("rdx 0.1.0 (b)")));
        assert!(updater.offer().is_none(), "the build Later hid came back");

        updater.check(true);
        updater.checked(found(Some("rdx 0.1.0 (b)")));
        assert!(
            updater.offer().is_some(),
            "a check on request offers it again"
        );
        updater.later();

        updater.check(false);
        updater.checked(found(Some("rdx 0.1.0 (c)")));
        assert_eq!(
            updater
                .offer()
                .and_then(|(check, _)| check.published.as_deref()),
            Some("rdx 0.1.0 (c)")
        );
    }

    #[test]
    fn an_install_names_this_app_maps_to_app_words_and_offers_the_build_again_on_failure() {
        use rdx_words::app_bridge;
        let mut updater = Updater::default();
        assert_eq!(updater.install(7), None, "nothing is on offer");
        updater.check(false);
        updater.checked(found(Some("rdx 0.1.0 (b)")));
        assert_eq!(
            updater.install(7),
            Some(Request::Update { app_pid: Some(7) })
        );
        assert!(matches!(updater.offer(), Some((_, true))));
        assert_eq!(updater.install(7), None, "an install takes no second click");
        assert_eq!(updater.check(true), None, "no check while it installs");

        // Raw CLI output never leaks into GUI copy on failure.
        assert_eq!(
            updater.installed(done(false, &["Downloading.", "The signature is wrong."])),
            vec![(app_bridge::UPDATE_FAILED.to_owned(), false)]
        );
        assert!(matches!(updater.offer(), Some((_, false))));

        // Known app-bridge failure sentences pass through cleanly.
        updater.install(7);
        assert_eq!(
            updater.installed(done(false, &[app_bridge::UPDATE_WINDOW_BUSY])),
            vec![(app_bridge::UPDATE_WINDOW_BUSY.to_owned(), false)]
        );

        // Raw CLI output on success falls back to UPDATED; known app-bridge sentences pass through.
        updater.install(7);
        assert_eq!(
            updater.installed(done(true, &["Downloading.", "Updated to rdx 0.1.0 (b)."])),
            vec![(app_bridge::UPDATED.to_owned(), true)]
        );
        assert_eq!(updater.phase(), &Phase::Idle);

        updater.check(false);
        updater.checked(found(Some("rdx 0.1.0 (c)")));
        updater.install(7);
        assert_eq!(
            updater.installed(done(true, &[app_bridge::UPDATED_HOSTING_RESTARTED])),
            vec![(app_bridge::UPDATED_HOSTING_RESTARTED.to_owned(), true)]
        );
        assert_eq!(updater.phase(), &Phase::Idle);
    }
}
