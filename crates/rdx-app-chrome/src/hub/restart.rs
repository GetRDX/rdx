//! Restart Hosting on the Settings page, which disconnects whoever is connected, so it is
//! asked twice. A restart goes by This PC's Restart Hosting path, whose start follows only its
//! own stop's good answer; what it came to is said from the answers to its own stop and start
//! and from the statuses after them. All times are the hub's clock ([`Hub::set_clock`]).
//!
//! A restart is possible only while the last good status read shows a host started in the
//! background, the status read has not failed, and no change or restart is under way.
//!
//! - **What arms:** the first press, [`Act::ArmRestart`], while a restart is possible. It asks
//!   the bridge nothing. Pressed again while armed, it opens the window again from then.
//! - **What disarms:** a page shown ([`Hub::opened`], Settings included) or left
//!   ([`Hub::left`]); any other control, [`Act::CancelRestart`] among them; a password or a
//!   pairing name saved; a full, quick, watched or failed status read that leaves no restart
//!   possible; a press of Restart Now before [`RESTART_ARM_SETTLE_MS`] has passed; Restart Now
//!   pressed at all, since it fires once at most; and the window of [`ARM_WINDOW_MS`]
//!   running out, or the clock going back below the first press. An arm that went never comes
//!   back. Of these only the window running out is told, once, as the hub first notices the
//!   clock past it and while a restart could still be had: "Hosting was not restarted.", an
//!   ambient toast with the idle mark ([`LiveClass::Ambient`], issue 710).
//! - **What fires:** Restart Now, [`Act::ConfirmRestart`], while armed, from the settle's end
//!   to just before the window's end, with a restart still possible as it is pressed. It sends
//!   the stop alone; the start follows only the stop's good answer.
//! - **What can never fire:** Restart Now with no arm, inside the settle, at or after the
//!   window's end, or while a restart is not possible; a host started in a terminal, stopping,
//!   or not read; a start after a stop that failed, was refused or never answered, also behind a
//!   later change that went through. Start Hosting Again ([`Act::RestartStartAgain`]) sends
//!   only the restart's own start, only after that start failed, and only while the last good
//!   status says no host runs and nothing is under way.
//! - **What the app's end leaves:** the start is sent by this hub once the stop's good answer
//!   reaches it. If the app quits or its window closes after Restart Now and before that answer,
//!   the stop still goes through and the start is never sent, so hosting stays off until it is
//!   started again. This PC's one-press Restart Hosting ([`Act::RestartHosting`]) leaves it the
//!   same way.
//!
//! In a hub made [`Hub::with_host_arming`], This PC's Restart Hosting is this same arm, with the
//! same rules, drawn as an armed block on that page (`hub::host_arm`), and the one-press act does
//! nothing from any page; Restart Now reaches its request directly.

use super::*;

/// What a hosting change's answer came to: done, or why not in the app's words, as the change's
/// own card says it.
pub(super) fn hosting_result(answer: &Result<Answer, Fault>) -> Result<(), String> {
    match answer {
        Ok(Answer::Hosting { fault: None }) => Ok(()),
        Ok(Answer::Hosting { fault: Some(fault) }) => {
            Err(rdx_words::app_bridge::host_fault((*fault).into()).to_owned())
        }
        Ok(Answer::Refused { sentence }) => Err(sentence.clone()),
        Ok(_) => Err(Fault::Failed.sentence()),
        Err(fault) => Err(fault.sentence()),
    }
}

/// The hosting change among `jobs`, as it was sent.
pub(super) fn host_action(jobs: &[Job]) -> Option<HostAction> {
    jobs.iter().find_map(|job| match job {
        Job::Ask(Request::Host { action }) => Some(action.clone()),
        _ => None,
    })
}

/// Why no restart can be had for `host`; None for a host started in the background.
fn unavailable(host: &HostState) -> Option<&'static str> {
    match host {
        HostState::NotRunning => Some(words::RESTART_NO_HOST),
        HostState::Unreadable | HostState::Isolated => Some(words::RESTART_HOST_NOT_READ),
        HostState::Running(running) => match running.start {
            HostStart::Background => None,
            HostStart::Foreground => Some(words::RESTART_IN_A_TERMINAL),
            HostStart::Stopping | HostStart::Unknown => Some(words::RESTART_HOST_SETTLING),
        },
    }
}

fn mark(host: &HostState) -> Mark {
    match host {
        HostState::NotRunning | HostState::Isolated => Mark::Idle,
        HostState::Unreadable => Mark::Failure,
        HostState::Running(running) if running.start == HostStart::Stopping => Mark::Progress,
        HostState::Running(_) => Mark::Ok,
    }
}

impl Hub {
    /// The page on screen became one the hub does not open, or none is: Restart Hosting's
    /// arm, a guest link's, a host act's and Reset All's go, and so do a finished restart's and
    /// reset's results. A restart or reset under way stays, and nothing is read.
    pub fn left(&mut self) {
        self.armed_at.set(None);
        self.guest_arm.set(None);
        self.host_arm.set(None);
        self.reset_all_left();
        self.editing_password = false;
        self.renaming = None;
        if !self.run_in_flight() {
            self.run = None;
        }
    }

    /// What the Settings page's Restart Hosting draws now, by the hub's clock.
    pub fn restart_view(&self) -> RestartView {
        if let Some(view) = self.run_view() {
            return view;
        }
        let status = match self.status_view() {
            Reading::Quiet => return RestartView::Quiet,
            Reading::Waiting => return RestartView::Waiting,
            Reading::Still => {
                return RestartView::Still {
                    retry: Act::Refresh,
                }
            }
            Reading::Failed { sentence, .. } => {
                return RestartView::ReadFailed {
                    sentence,
                    retry: Act::Refresh,
                }
            }
            Reading::Got(status) => status,
        };
        if let Some(reason) = unavailable(&status.host) {
            return RestartView::Unavailable { reason };
        }
        if self.restartable().is_none() {
            return RestartView::Busy;
        }
        if self.armed_at.get().is_some() {
            RestartView::Armed
        } else {
            RestartView::Ready
        }
    }

    /// Whether the arm button may be used now: beside a restart whose stop failed, it is the
    /// retry.
    pub fn can_arm_restart(&self) -> bool {
        self.restartable().is_some()
    }

    /// The Hosting section's status line, from the last status read: a failed read keeps the
    /// last line where there is one.
    pub fn host_line(&self) -> Reading<HostLine> {
        map_reading(self.status_view(), |status| HostLine {
            mark: mark(&status.host),
            words: host_lead(&status.host).0,
        })
    }

    /// Who is signed in, for the Account page's status line: the email with its domain
    /// hidden, or None when no one is.
    pub fn signed_in(&self) -> Reading<Option<String>> {
        map_reading(self.status_view(), |status| {
            status.account.email.as_deref().map(words::masked_email)
        })
    }

    /// The start a restart would use, where one may be had now: the last good status shows a
    /// host started in the background, nothing else is under way, and the status read has
    /// not failed.
    pub(super) fn restartable(&self) -> Option<Act> {
        let idle = self.controls_idle() && !self.is_changing() && !self.run_in_flight();
        if idle {
            self.restart_start()
        } else {
            None
        }
    }

    /// Whether Restart Hosting is currently armed for confirmation.
    pub(super) fn is_restart_armed(&self) -> bool {
        self.armed_at.get().is_some()
    }

    fn past_back(&self, since: u64) -> bool {
        self.clock.get().saturating_sub(since) >= RESTART_BACK_MS
    }

    /// A restart is stopping or starting the host, or waiting for it inside its deadline.
    pub(super) fn run_in_flight(&self) -> bool {
        match self.run.as_ref().map(|run| &run.stage) {
            Some(RunStage::Stopping | RunStage::Starting { .. }) => true,
            Some(RunStage::AwaitingHost { since }) => !self.past_back(*since),
            Some(RunStage::Back | RunStage::Failed { .. }) | None => false,
        }
    }

    pub(super) fn arm_restart(&mut self) -> Vec<Job> {
        if self.restartable().is_some() {
            self.armed_at.set(Some(self.clock.get()));
            self.run = None;
        }
        Vec::new()
    }

    /// Restart Now: consumes the arm and restarts while a restart is still possible.
    pub(super) fn confirm_restart(&mut self, page: Page) -> Vec<Job> {
        let was_armed = self.armed_at.replace(None).is_some();
        if !was_armed {
            return Vec::new();
        }
        let Some(start) = self.restartable() else {
            return Vec::new();
        };
        let jobs = self.perform(page, Act::RestartHosting, "", "");
        if host_action(&jobs).is_some() {
            self.run = Some(RestartRun {
                stage: RunStage::Stopping,
                start,
            });
        }
        jobs
    }

    /// The start a restart whose start failed would run again: while no host runs, as the
    /// last good status says, and nothing is under way.
    fn start_again_act(&self) -> Option<Act> {
        let run = self.run.as_ref()?;
        let start_failed = matches!(
            run.stage,
            RunStage::Failed {
                at: words::RestartStep::Start,
                ..
            }
        );
        let idle = self.controls_idle() && !self.is_changing();
        (start_failed && self.status_says_not_running() && idle).then(|| run.start.clone())
    }

    fn status_says_not_running(&self) -> bool {
        matches!(
            self.status.got().map(|status| &status.host),
            Some(HostState::NotRunning)
        )
    }

    pub(super) fn start_again(&mut self, page: Page) -> Vec<Job> {
        let Some(start) = self.start_again_act() else {
            return Vec::new();
        };
        let jobs = self.act_one(page, start.clone(), "", "");
        if let Some(action) = host_action(&jobs) {
            self.run = Some(RestartRun {
                stage: RunStage::Starting { action },
                start,
            });
        }
        jobs
    }

    /// The step of the restart under way that `request`'s answer ends: the stop's answer, or
    /// the answer to the start exactly as it was sent.
    pub(super) fn run_step(&self, request: &Request) -> Option<words::RestartStep> {
        let Request::Host { action } = request else {
            return None;
        };
        match &self.run.as_ref()?.stage {
            RunStage::Stopping if *action == HostAction::Stop => Some(words::RestartStep::Stop),
            RunStage::Starting { action: sent } if action == sent => {
                Some(words::RestartStep::Start)
            }
            _ => None,
        }
    }

    /// The restart's stop or start answered; `jobs` are what followed the answer, among them
    /// the start after a stop that went through.
    pub(super) fn run_answered(
        &mut self,
        step: words::RestartStep,
        result: Result<(), String>,
        jobs: &[Job],
    ) {
        let now = self.clock.get();
        let Some(run) = self.run.as_mut() else {
            return;
        };
        let failed = |at, reason: String| RunStage::Failed { at, reason };
        run.stage = match (step, result) {
            (words::RestartStep::Stop, Ok(())) => match host_action(jobs) {
                Some(action) => RunStage::Starting { action },
                None => failed(words::RestartStep::Start, Fault::Failed.sentence()),
            },
            (words::RestartStep::Start, Ok(())) => RunStage::AwaitingHost { since: now },
            (at, Err(reason)) => failed(at, reason),
            (words::RestartStep::NotBack, Ok(())) => return,
        };
    }

    /// A full, quick or watched status landed. One that shows the host running says a restart
    /// that waits for it, or whose start's answer failed, did restart: outcomes reach the hub
    /// in the order they came, so it was read after that answer. The arm goes where no restart
    /// could be had now.
    pub(super) fn restart_status_landed(&mut self) {
        let is_running = matches!(
            self.status.got().map(|status| &status.host),
            Some(HostState::Running(host)) if host.start != HostStart::Stopping
        );
        if let Some(run) = self.run.as_mut() {
            let is_waiting = matches!(
                run.stage,
                RunStage::AwaitingHost { .. }
                    | RunStage::Failed {
                        at: words::RestartStep::Start,
                        ..
                    }
            );
            if is_running && is_waiting {
                run.stage = RunStage::Back;
            }
        }
        if self.restartable().is_none() {
            self.armed_at.set(None);
        }
    }

    fn run_view(&self) -> Option<RestartView> {
        let run = self.run.as_ref()?;
        Some(match &run.stage {
            RunStage::Stopping => RestartView::Running(RestartStage::Stopping),
            RunStage::Starting { .. } => RestartView::Running(RestartStage::Starting),
            RunStage::AwaitingHost { since } if self.past_back(*since) => RestartView::Failed {
                at: words::RestartStep::NotBack,
                sentence: words::restart_failed(words::RestartStep::NotBack, None, false),
                retry: Some(Act::Refresh),
            },
            RunStage::AwaitingHost { .. } => RestartView::Running(RestartStage::AwaitingHost),
            RunStage::Back => RestartView::Back,
            RunStage::Failed { at, reason } => RestartView::Failed {
                at: *at,
                sentence: words::restart_failed(*at, Some(reason), self.status_says_not_running()),
                retry: match at {
                    words::RestartStep::Stop => None,
                    words::RestartStep::Start => {
                        self.start_again_act().map(|_| Act::RestartStartAgain)
                    }
                    words::RestartStep::NotBack => Some(Act::Refresh),
                },
            },
        })
    }

    /// How soon the wait for the restarted host reaches its deadline.
    pub(super) fn restart_wake_in(&self, now: u64) -> Option<u64> {
        match self.run.as_ref().map(|run| &run.stage) {
            Some(RunStage::AwaitingHost { since }) => {
                let elapsed = now.saturating_sub(*since);
                (elapsed < RESTART_BACK_MS).then(|| RESTART_BACK_MS - elapsed)
            }
            _ => None,
        }
    }
}
