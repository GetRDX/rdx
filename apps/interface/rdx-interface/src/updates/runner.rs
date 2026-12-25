//! The updater's entity: one the home window makes as it opens and keeps, which the window's
//! card, its menu command and Settings' button share. It runs the timed checks on the window's
//! clock, asks off the main thread ([`super::ask`]), and tells the window what to say as
//! [`UpdateEvent`]s; the window decides where (`crate::told::route`). Each timed tick and each
//! answer logs one line on standard error.

use super::{Card, Outcome, Started, Tick, Timing, Updates, ask, tick};
use crate::appearance::Appearance;
use crate::faults::Faults;
use gpui::{Context, EventEmitter, Subscription, Task};
use rdx_app_chrome::hub::Mark;
use rdx_control::app_bridge::{Fault, Request};
use rdx_control::interface::UpdateFailure;
use rdx_words::app_shell;
use std::time::Duration;

/// What the runner tells the home window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateEvent {
    /// Said on the line of the place on screen, replacing what was there.
    Tell { words: String, mark: Mark },
    /// The check on request ended where no sentence replaces its "Checking for updates…": that
    /// line goes.
    EndProgress,
    /// The update failed in this window, or before `rdx update` opened this window again and
    /// its first check found the build: the card is the offer again with the failure inside,
    /// and the keyboard belongs on its button, where the remedy is.
    InstallFailed,
}

/// What a request asked, which decides where its answer goes.
#[derive(Clone, Copy)]
enum Asked {
    Check,
    /// A timed check beside an offer ([`Updates::held_checked`]).
    HeldCheck,
    Install,
}

pub struct UpdateRunner {
    updates: Updates,
    faults: Faults,
    /// A timed tick came before the saved preferences were read, and decides once they are.
    is_tick_waiting: bool,
    _timer: Task<()>,
    _prefs: Subscription,
}

impl EventEmitter<UpdateEvent> for UpdateRunner {}

impl UpdateRunner {
    /// Starts the timed checks: the first `Timing::first_ms` from now, then every
    /// `Timing::every_ms`.
    pub fn new(faults: Faults, cx: &mut Context<Self>) -> Self {
        let Timing { first_ms, every_ms } = Timing::of(&faults);
        let timer = cx.spawn(async move |runner, cx| {
            let mut wait = first_ms;
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(wait))
                    .await;
                if runner.update(cx, |runner, cx| runner.tick(cx)).is_err() {
                    break;
                }
                wait = every_ms;
            }
        });
        let prefs = cx.observe_global::<Appearance>(|runner, cx| {
            if runner.is_tick_waiting {
                runner.tick(cx);
            }
        });
        Self {
            updates: Updates::default(),
            faults,
            is_tick_waiting: false,
            _timer: timer,
            _prefs: prefs,
        }
    }

    pub fn card(&self) -> Option<Card> {
        self.updates.card()
    }

    /// What Settings' button says and whether it can be pressed.
    pub fn check_button(&self) -> (&'static str, bool) {
        super::check_button(&self.updates)
    }

    /// A check the person asked for or the update is under way.
    pub fn is_busy(&self) -> bool {
        self.updates.is_busy()
    }

    /// A timed tick: it reads the switch as it stands now.
    fn tick(&mut self, cx: &mut Context<Self>) {
        let appearance = cx.global::<Appearance>();
        let decided = tick(
            appearance.has_read_prefs(),
            appearance.prefs().check_for_updates,
        );
        self.is_tick_waiting = decided == Tick::Wait;
        match decided {
            Tick::Wait => {}
            Tick::Skip => eprintln!("{}", super::SKIPPED_LOG),
            Tick::Check => self.check(false, cx),
        }
    }

    /// A check (`on_request`: Check for Updates, or Retry on the card).
    pub fn check(&mut self, on_request: bool, cx: &mut Context<Self>) {
        let started = self.updates.check(on_request);
        self.start(started, cx);
    }

    /// The check of a window `rdx update` opened again after the update it asked for did not
    /// go through: at once, whatever the switch says, and told as a check on request is
    /// ([`Updates::after_failed_update`]).
    pub fn after_failed_update(&mut self, failure: UpdateFailure, cx: &mut Context<Self>) {
        let started = self.updates.after_failed_update(failure);
        self.start(started, cx);
    }

    /// Tells a check that started, and asks its request.
    fn start(&mut self, started: Started, cx: &mut Context<Self>) {
        if started.tells_progress {
            cx.emit(UpdateEvent::Tell {
                words: app_shell::CHECKING_FOR_UPDATES.to_owned(),
                mark: Mark::Progress,
            });
        }
        if let Some(request) = started.request {
            let asked = if started.is_held {
                Asked::HeldCheck
            } else {
                Asked::Check
            };
            self.ask(request, asked, cx);
        }
        cx.notify();
    }

    /// The update button.
    pub fn install(&mut self, cx: &mut Context<Self>) {
        if let Some(request) = self.updates.install() {
            self.ask(request, Asked::Install, cx);
        }
        cx.notify();
    }

    pub fn later(&mut self, cx: &mut Context<Self>) {
        self.updates.later();
        cx.notify();
    }

    pub fn dismiss(&mut self, cx: &mut Context<Self>) {
        self.updates.dismiss();
        cx.notify();
    }

    /// Asks `request` off this thread; its answer comes back to [`Self::answered`]. A thread
    /// that could not be made is answered as a bridge that failed.
    fn ask(&mut self, request: Request, asked: Asked, cx: &mut Context<Self>) {
        let (told, answered) = async_channel::bounded(1);
        if !ask::start(request, self.faults, told) {
            self.answered(asked, ask::Reply::answer(Err(Fault::Failed)), cx);
            return;
        }
        cx.spawn(async move |runner, cx| {
            let reply = answered
                .recv()
                .await
                .unwrap_or_else(|_| ask::Reply::answer(Err(Fault::Failed)));
            // The window may be gone by now; nothing is left to tell then.
            let _ = runner.update(cx, |runner, cx| runner.answered(asked, reply, cx));
        })
        .detach();
    }

    fn answered(&mut self, asked: Asked, reply: ask::Reply, cx: &mut Context<Self>) {
        if reply.should_exit {
            eprintln!("[interface update] install: quitting for relaunch");
            cx.quit();
            return;
        }
        let Outcome {
            told,
            ends_progress,
            log,
            is_install_failed,
        } = match asked {
            Asked::Check => self.updates.checked(reply.answer),
            Asked::HeldCheck => self.updates.held_checked(reply.answer),
            Asked::Install => self.updates.installed(reply.answer),
        };
        if let Some(log) = log {
            eprintln!("{log}");
        }
        if ends_progress {
            cx.emit(UpdateEvent::EndProgress);
        }
        if let Some((words, mark)) = told {
            cx.emit(UpdateEvent::Tell { words, mark });
        }
        if is_install_failed {
            cx.emit(UpdateEvent::InstallFailed);
        }
        cx.notify();
    }
}
