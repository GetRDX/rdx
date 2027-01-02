//! Reset Quality for Every Device asked twice, in a hub made [`Hub::with_reset_all_arming`]:
//! it forgets the quality settings the app keeps for every device at once
//! (`rdx quality reset --all`), so the Settings page takes it as a first press that arms and a
//! second that acts, as Restart Hosting beside it. [`Hub::new`] keeps the one-press act behind
//! its question ([`Hub::question`]) and tells its answer in a toast. All times are the hub's
//! clock ([`Hub::set_clock`]).
//!
//! A reset is possible while no other change is under way and no reset is. It does not depend
//! on the host or the status read: the quality records are this viewer's own, and `rdx` resets
//! them with no host running.
//!
//! - **What arms:** the first press, [`Act::ArmResetAll`], while a reset is possible. It asks
//!   the bridge nothing, and takes away what the last reset came to. Pressed again while armed,
//!   it opens the window again from then.
//! - **What disarms:** [`Act::CancelResetAll`]; any other act, Restart Hosting's, a guest
//!   link's and a host act's (`hub::host_arm`, Set Password…'s first press included) among
//!   them; a page shown ([`Hub::opened`]) or left ([`Hub::left`]); a password or a
//!   pairing name saved; Reset Now pressed at all, since it fires once at most, and so also one
//!   inside [`RESET_ALL_ARM_SETTLE_MS`]; the window of [`ARM_WINDOW_MS`] running out,
//!   or the clock going back below the first press. An arm that went never comes back. Of
//!   these only the window running out is told, once, as the hub first notices the clock past
//!   it and while a reset could still be had: that the quality settings were not reset, an
//!   ambient toast with the idle mark ([`LiveClass::Ambient`], issue 710).
//! - **What fires:** Reset Now, [`Act::ConfirmResetAll`], while armed, from the settle's end to
//!   just before the window's end, with a reset still possible as it is pressed. It sends one
//!   `rdx quality reset --all` and holds every other change until its answer, as any change
//!   does.
//! - **What can never fire:** the first press; Reset Now with no arm, inside the settle, at or
//!   after the window's end, or while a reset is not possible; and any read, watch, timer,
//!   Retry or Refresh, hover or focus. The one-press [`Act::ResetAllQuality`] does nothing in
//!   such a hub.
//! - **What the result is:** the reset's answer, as whether it went well and one sentence (its
//!   lines, a refusal's sentence, or why `rdx` could not be asked), which the page shows once
//!   and no toast repeats. It stays until a page is shown or left or a new arm begins.

use super::*;

/// What the Settings page draws for Reset Quality for Every Device ([`Hub::reset_all_view`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResetAllView {
    pub stage: ResetAllStage,
    /// What the last reset came to, until a page is shown or left or a new arm begins.
    pub result: Option<ResetAllResult>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResetAllStage {
    /// The first press can be made (`can_arm`), or not while another change is under way.
    Idle { can_arm: bool },
    /// Armed: inline confirmation showing Cancel and Reset Now.
    Armed,
    /// The reset was sent and not yet answered.
    Resetting,
}

/// What a reset came to: whether it went well, and the one sentence that says so.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResetAllResult {
    pub ok: bool,
    pub sentence: String,
}

/// The reset Reset Now sent: under way, or what came of it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum ResetAllRun {
    #[default]
    None,
    Resetting,
    Done(ResetAllResult),
}

/// The page's result for the reset's answer, in the app's own words (never raw CLI lines).
fn result_of(answer: Result<Answer, Fault>) -> ResetAllResult {
    match answer {
        Ok(Answer::Done(done)) if done.ok => ResetAllResult {
            ok: true,
            sentence: words::RESET_ALL_QUALITY_DONE.to_owned(),
        },
        Ok(Answer::Done(_)) => ResetAllResult {
            ok: false,
            sentence: words::RESET_ALL_QUALITY_FAILED.to_owned(),
        },
        Ok(Answer::Refused { sentence }) => ResetAllResult {
            ok: false,
            sentence,
        },
        Ok(_) => ResetAllResult {
            ok: false,
            sentence: Fault::Failed.sentence(),
        },
        Err(fault) => ResetAllResult {
            ok: false,
            sentence: fault.sentence(),
        },
    }
}

impl Hub {
    /// This hub asks twice before it resets every device's quality: the interface makes
    /// `Hub::with_settings_hosting()`, then `.with_guest_arming()`, `.with_host_arming()` and
    /// `.with_reset_all_arming()`.
    pub fn with_reset_all_arming(self) -> Hub {
        Hub {
            reset_all_arming: true,
            ..self
        }
    }

    /// What the Settings page's Reset Quality for Every Device draws now.
    pub fn reset_all_view(&self) -> ResetAllView {
        let stage = if self.is_resetting_all() {
            ResetAllStage::Resetting
        } else if self.reset_all_arm.get().is_some() && self.can_reset_all() {
            ResetAllStage::Armed
        } else {
            ResetAllStage::Idle {
                can_arm: self.can_reset_all(),
            }
        };
        let result = match &self.reset_all {
            ResetAllRun::Done(result) => Some(result.clone()),
            ResetAllRun::None | ResetAllRun::Resetting => None,
        };
        ResetAllView { stage, result }
    }

    fn is_resetting_all(&self) -> bool {
        matches!(self.reset_all, ResetAllRun::Resetting)
    }

    /// Whether a reset may be armed or fired now. Only a hub that asks twice has one.
    fn can_reset_all(&self) -> bool {
        self.reset_all_arming && self.busy.is_none() && !self.is_resetting_all()
    }

    /// A page was shown or left: the arm goes, and so does a finished reset's result. A reset
    /// under way stays.
    pub(super) fn reset_all_left(&mut self) {
        self.reset_all_arm.set(None);
        if !self.is_resetting_all() {
            self.reset_all = ResetAllRun::None;
        }
    }

    /// Reset All's first press, second press, Cancel or one-press act; None for any other act.
    /// Every arm but this one's was already taken away. A hub that does not ask twice takes the
    /// two presses and Cancel and does nothing, and keeps its one-press act.
    pub(super) fn reset_all_act(&mut self, act: &Act) -> Option<Vec<Job>> {
        match act {
            Act::ArmResetAll => Some(self.arm_reset_all()),
            Act::ConfirmResetAll => Some(self.confirm_reset_all()),
            Act::CancelResetAll => {
                self.reset_all_arm.set(None);
                Some(Vec::new())
            }
            Act::ResetAllQuality if self.reset_all_arming => Some(Vec::new()),
            _ => None,
        }
    }

    fn arm_reset_all(&mut self) -> Vec<Job> {
        if self.can_reset_all() {
            self.reset_all_arm.set(Some(self.clock.get()));
            self.reset_all = ResetAllRun::None;
        }
        Vec::new()
    }

    /// Reset Now: consumes the arm and resets while possible.
    fn confirm_reset_all(&mut self) -> Vec<Job> {
        let was_armed = self.reset_all_arm.replace(None).is_some();
        if !was_armed || !self.can_reset_all() {
            return Vec::new();
        }
        self.reset_all = ResetAllRun::Resetting;
        self.busy = Some(Act::ResetAllQuality);
        self.said = None;
        vec![Job::Ask(Request::QualityResetAll)]
    }

    /// Whether `request`'s answer is the one to the reset Reset Now sent.
    pub(super) fn is_reset_all_answer(&self, request: &Request) -> bool {
        *request == Request::QualityResetAll && self.is_resetting_all()
    }

    /// That answer becomes the page's result, told in no toast. As after any change, the next
    /// may go and the host is read again.
    pub(super) fn reset_all_answered(&mut self, answer: Result<Answer, Fault>) -> Vec<Job> {
        self.busy = None;
        self.reset_all = ResetAllRun::Done(result_of(answer));
        self.read(Request::Status, true).into_iter().collect()
    }
}
