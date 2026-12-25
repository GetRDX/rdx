//! The Connect seam: what the home window asks when a row's Connect (or the Retry on its failure
//! line) is pressed, and what it is told back. The home window sends a typed [`ConnectRequest`]
//! through the [`Connector`] the app was built with and draws the row as connecting; the
//! connector tells each change of the row as a [`ConnectUpdate`] on the channel the home window
//! drains on the main thread. Dismiss returns a failed row to idle.
//!
//! Each press is one attempt with its own number, which every update for it carries: a late
//! word from an earlier attempt (a Retry's predecessor) never overwrites the row's current one.
//! A request also carries what the join holds of the directory
//! ([`DeviceDirectory::hold_for_join`]), taken before the row was read; the connector keeps it
//! until the join has ended, whichever way.
//!
//! The connector the app runs with is the app bridge's typed join ([`join::connector`]), on
//! every platform. A development build's `connect-spawn` and `connect-bridge` faults point it
//! at a program that cannot start and at one that starts and says nothing.

mod failure;
pub mod join;
mod target;

use failure::failed;
use gpui::App;
use rdx_app_chrome::connect::ConnectState;
use rdx_app_chrome::home::RowAction;
use rdx_control::app_bridge::AppId;
#[cfg(doc)]
use rdx_viewer_core::facade::DeviceDirectory;
use rdx_viewer_core::facade::{JoinHold, Target};
use rdx_words::interface as words;
use std::collections::HashMap;

/// A press of a row's Connect, or of the Retry on its failure line.
pub struct ConnectRequest {
    /// The row's id, which every update for this join names.
    pub row_id: String,
    /// This attempt's number, which every update for this join carries.
    pub attempt: u64,
    pub target: Target,
    /// The one application whose window the session shows alone, as `rdx stream` opens it.
    /// None shows the host's screen. What fills it is an identifier the host's own list gave
    /// (or one the app browser's `typed_identifier` accepted), never a name typed or shown:
    /// the bridge sends it unchanged to the host's open.
    pub app: Option<AppId>,
    /// What the join holds of the directory, until it is dropped as the join ends. None where
    /// no directory runs.
    pub hold: Option<JoinHold>,
}

/// What became of one attempt of a row's join. `Idle` ends it with nothing left to show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectUpdate {
    pub row_id: String,
    pub attempt: u64,
    pub state: ConnectState,
}

/// Starts joins. It is called on the main thread and must return at once; it tells what
/// becomes of each request on the updates channel it was made with, from any thread.
///
/// It is given the app (an extension of the shell's seam, made with the join) so that it can
/// count the join into the interface's slot (`slot::adjust_pending_joins`) before it starts
/// anything, on the main thread.
pub trait Connector {
    fn connect(&self, request: ConnectRequest, cx: &mut App);
    fn cancel(&self, _row_id: &str, _attempt: u64) {}
}

/// Each row's connect state by row id. A row with no entry is idle.
#[derive(Default)]
pub struct Connects {
    states: HashMap<String, ConnectState>,
    /// Each row's latest attempt, kept after the row is idle again, so that a late update of
    /// an earlier attempt is still known as one.
    attempts: HashMap<String, u64>,
    /// The number the last attempt took; every attempt takes a new one.
    last_attempt: u64,
    /// The application each row's latest attempt asked for, where it named one: the Retry on
    /// that row's failure line asks for it again.
    apps: HashMap<String, AppId>,
}

const IDLE: ConnectState = ConnectState::Idle;

/// What a press of Connect or Retry finds of its row as the directory has it now (`None`: the
/// row is gone): the target to join, or the row's failure where no join can start. An extension
/// of the shell's seam: a press on a row that changed since it was drawn said nothing before.
pub fn to_join(action: Option<&RowAction>) -> Result<Target, ConnectState> {
    match action {
        Some(RowAction::Connect(target)) => Ok(target.clone()),
        None => Err(failed(words::ROW_GONE, true)),
        Some(RowAction::ShowRefusal(sentence)) => Err(failed(sentence, false)),
        Some(RowAction::Pair) => Err(failed(words::NEEDS_PAIRING, false)),
        Some(RowAction::None) => Err(failed(words::JOIN_FAILED, true)),
    }
}

impl Connects {
    pub fn state(&self, row_id: &str) -> &ConnectState {
        self.states.get(row_id).unwrap_or(&IDLE)
    }

    /// A press of Connect or Retry: the row is connecting, and the request to send, for `app`'s
    /// window alone where it names one. None while the row is already connecting, so a second
    /// press starts no second join. `hold` goes with the request, or is let go of with it.
    pub fn start(
        &mut self,
        row_id: &str,
        target: Target,
        app: Option<AppId>,
        hold: Option<JoinHold>,
    ) -> Option<ConnectRequest> {
        if self.state(row_id).is_connecting() {
            return None;
        }
        self.last_attempt += 1;
        let attempt = self.last_attempt;
        self.attempts.insert(row_id.to_owned(), attempt);
        self.remember_app(row_id, app.clone());
        self.states
            .insert(row_id.to_owned(), ConnectState::Connecting);
        Some(ConnectRequest {
            row_id: row_id.to_owned(),
            attempt,
            target,
            app,
            hold,
        })
    }

    /// A press on a row no join can start for (for `app`'s window alone where it names one):
    /// the row shows `failed` at once, with no request sent. It takes an attempt as [`Self::start`] does, so a late word of an earlier attempt
    /// never overwrites it. A row that is connecting stays so. An extension of the shell's
    /// seam, made with [`to_join`].
    pub fn refuse(&mut self, row_id: &str, failed: ConnectState, app: Option<AppId>) {
        if self.state(row_id).is_connecting() {
            return;
        }
        self.remember_app(row_id, app);
        self.last_attempt += 1;
        self.attempts.insert(row_id.to_owned(), self.last_attempt);
        self.states.insert(row_id.to_owned(), failed);
    }

    /// What the connector told of a row's attempt. Only the row's latest attempt speaks for it.
    /// True when the row's state changed (its line appeared, changed or went), so the list can
    /// keep the row in view; false for an earlier attempt's late word or news of the same state.
    pub fn apply(&mut self, update: ConnectUpdate) -> bool {
        if self.attempts.get(&update.row_id) != Some(&update.attempt) {
            return false;
        }
        match update.state {
            ConnectState::Idle => self.states.remove(&update.row_id).is_some(),
            state => self.states.insert(update.row_id, state.clone()) != Some(state),
        }
    }

    /// What the Retry on a row's failure line asks for: the application its latest attempt
    /// asked for, or None for the host's screen.
    pub fn retry_app(&self, row_id: &str) -> Option<AppId> {
        self.apps.get(row_id).cloned()
    }

    fn remember_app(&mut self, row_id: &str, app: Option<AppId>) {
        match app {
            Some(app) => self.apps.insert(row_id.to_owned(), app),
            None => self.apps.remove(row_id),
        };
    }

    /// Cancels an active join on `row_id`, advancing the attempt counter so any late failure from
    /// the cancelled worker is ignored, and returns the cancelled attempt number to stop.
    pub fn cancel(&mut self, row_id: &str) -> Option<u64> {
        if !self.state(row_id).is_connecting() {
            return None;
        }
        let cancelled = self.attempts.get(row_id).copied()?;
        self.last_attempt += 1;
        self.attempts.insert(row_id.to_owned(), self.last_attempt);
        self.states.remove(row_id);
        Some(cancelled)
    }

    /// The row's failure was dismissed: the row is idle again. A row that is connecting stays
    /// so: its join is cancelled through [`Self::cancel`].
    pub fn dismiss(&mut self, row_id: &str) {
        if matches!(self.state(row_id), ConnectState::Failed { .. }) {
            self.states.remove(row_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_words::interface;

    const ROW: &str = "tailscale:studio";

    fn target() -> Target {
        Target::Tailscale {
            device: "studio".to_owned(),
        }
    }

    fn failed() -> ConnectState {
        ConnectState::Failed {
            sentence: interface::JOIN_FAILED.to_owned(),
            can_retry: true,
        }
    }

    /// A press, and the attempt it sends.
    fn press(connects: &mut Connects) -> u64 {
        let request = connects
            .start(ROW, target(), None, None)
            .expect("a request");
        assert_eq!((request.row_id.as_str(), &request.target), (ROW, &target()));
        assert_eq!(request.app, None);
        request.attempt
    }

    fn told(attempt: u64, state: ConnectState) -> ConnectUpdate {
        ConnectUpdate {
            row_id: ROW.to_owned(),
            attempt,
            state,
        }
    }

    #[test]
    fn a_press_starts_one_join_and_the_row_connects_until_it_is_told_otherwise() {
        let mut connects = Connects::default();
        assert_eq!(connects.state(ROW), &ConnectState::Idle);
        press(&mut connects);
        assert_eq!(connects.state(ROW), &ConnectState::Connecting);
        // A second press while connecting sends nothing.
        assert!(connects.start(ROW, target(), None, None).is_none());
        assert_eq!(connects.state("tailscale:other"), &ConnectState::Idle);
    }

    /// A Retry asks for what the attempt it retries asked for: the same application's window,
    /// also after a Retry that was refused at its press; a Connect press asks for the host's
    /// screen, and so does its Retry.
    #[test]
    fn a_retry_asks_for_the_same_app_as_the_attempt_it_retries() {
        let mut connects = Connects::default();
        let app: AppId = "com.example.Notes".to_owned().try_into().unwrap();
        let streamed = connects.start(ROW, target(), Some(app.clone()), None);
        let streamed = streamed.expect("a request");
        assert_eq!(streamed.app, Some(app.clone()));
        connects.apply(told(streamed.attempt, failed()));
        let retry = connects.start(ROW, target(), connects.retry_app(ROW), None);
        let retry = retry.expect("a request");
        assert_eq!(retry.app, Some(app.clone()));
        connects.apply(told(retry.attempt, failed()));
        let gone = ConnectState::Failed {
            sentence: interface::ROW_GONE.to_owned(),
            can_retry: true,
        };
        connects.refuse(ROW, gone, connects.retry_app(ROW));
        assert_eq!(connects.retry_app(ROW), Some(app));

        let whole = press(&mut connects);
        connects.apply(told(whole, failed()));
        assert_eq!(connects.retry_app(ROW), None);
        assert_eq!(connects.retry_app("tailscale:other"), None);
    }

    #[test]
    fn a_failure_is_shown_until_dismissed_or_retried() {
        let mut connects = Connects::default();
        let first = press(&mut connects);
        connects.apply(told(first, failed()));
        assert_eq!(connects.state(ROW), &failed());
        // Retry on the failure line is a press like Connect.
        let retry = press(&mut connects);
        assert_eq!(connects.state(ROW), &ConnectState::Connecting);
        connects.apply(told(retry, failed()));
        connects.dismiss(ROW);
        assert_eq!(connects.state(ROW), &ConnectState::Idle);
    }

    /// Cancelling an active join returns the row to Idle immediately and ignores any late failure
    /// or progress update from the cancelled attempt.
    #[test]
    fn cancelling_a_join_resets_the_row_and_ignores_late_updates() {
        let mut connects = Connects::default();
        assert_eq!(connects.cancel(ROW), None);
        let attempt = press(&mut connects);
        connects.apply(told(attempt, ConnectState::Preparing));
        assert_eq!(connects.state(ROW), &ConnectState::Preparing);
        assert_eq!(connects.cancel(ROW), Some(attempt));
        assert_eq!(connects.state(ROW), &ConnectState::Idle);
        assert!(!connects.apply(told(attempt, failed())));
        assert_eq!(connects.state(ROW), &ConnectState::Idle);
        // A fresh connect attempt after cancel starts normally.
        let next = press(&mut connects);
        assert!(next > attempt);
        assert_eq!(connects.state(ROW), &ConnectState::Connecting);
    }

    /// A Retry's join is the row's: what an earlier attempt says late, its end or a failure,
    /// changes nothing, also once the Retry's own join has ended.
    #[test]
    fn a_late_word_of_an_earlier_attempt_never_overwrites_the_current_one() {
        let mut connects = Connects::default();
        let first = press(&mut connects);
        connects.apply(told(first, failed()));
        let retry = press(&mut connects);
        connects.apply(told(first, ConnectState::Idle));
        connects.apply(told(first, failed()));
        assert_eq!(connects.state(ROW), &ConnectState::Connecting);
        connects.apply(told(retry, ConnectState::Idle));
        connects.apply(told(first, failed()));
        assert_eq!(connects.state(ROW), &ConnectState::Idle);
    }

    /// The list keeps a row in view only when news changed what the row shows.
    #[test]
    fn an_update_says_whether_it_changed_the_row() {
        let mut connects = Connects::default();
        let first = press(&mut connects);
        assert!(connects.apply(told(first, failed())));
        assert!(!connects.apply(told(first, failed())));
        let retry = press(&mut connects);
        assert!(!connects.apply(told(first, ConnectState::Idle)));
        assert!(connects.apply(told(retry, ConnectState::Opened)));
        assert!(connects.apply(told(retry, ConnectState::Idle)));
    }

    /// A press on a row that changed since it was drawn: gone, refused, to be paired or with
    /// nothing to do.
    #[test]
    fn a_press_joins_only_a_row_the_directory_still_has_as_one_to_connect() {
        let refused = |sentence: &str, can_retry| ConnectState::Failed {
            sentence: sentence.to_owned(),
            can_retry,
        };
        let refusal = "This computer is not allowed.".to_owned();
        let cases = [
            (Some(RowAction::Connect(target())), Ok(target())),
            (None, Err(refused(interface::ROW_GONE, true))),
            (
                Some(RowAction::ShowRefusal(refusal.clone())),
                Err(refused(&refusal, false)),
            ),
            (
                Some(RowAction::Pair),
                Err(refused(interface::NEEDS_PAIRING, false)),
            ),
            (
                Some(RowAction::None),
                Err(refused(interface::JOIN_FAILED, true)),
            ),
        ];
        for (index, (action, expected)) in cases.into_iter().enumerate() {
            assert!(to_join(action.as_ref()) == expected, "case {index}");
        }
    }

    /// A refused press shows its failure at once, and an earlier attempt that was still to
    /// speak cannot take it back.
    #[test]
    fn a_refused_press_shows_its_failure_over_any_earlier_attempt() {
        let mut connects = Connects::default();
        let first = press(&mut connects);
        connects.apply(told(first, failed()));
        let gone = ConnectState::Failed {
            sentence: interface::ROW_GONE.to_owned(),
            can_retry: true,
        };
        connects.refuse(ROW, gone.clone(), None);
        assert_eq!(connects.state(ROW), &gone);
        connects.apply(told(first, ConnectState::Idle));
        assert_eq!(connects.state(ROW), &gone);
    }

    /// A refused press while the row connects leaves that join the row's.
    #[test]
    fn a_refused_press_leaves_a_join_under_way_alone() {
        let mut connects = Connects::default();
        let attempt = press(&mut connects);
        connects.refuse(ROW, failed(), None);
        assert_eq!(connects.state(ROW), &ConnectState::Connecting);
        connects.apply(told(attempt, ConnectState::Opened));
        assert_eq!(connects.state(ROW), &ConnectState::Opened);
    }

    #[test]
    fn dismiss_leaves_a_join_under_way_alone() {
        let mut connects = Connects::default();
        let attempt = press(&mut connects);
        connects.dismiss(ROW);
        assert_eq!(connects.state(ROW), &ConnectState::Connecting);
        connects.apply(told(attempt, ConnectState::Idle));
        assert_eq!(connects.state(ROW), &ConnectState::Idle);
    }
}
