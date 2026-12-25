//! Restart Hosting on the Settings page: two presses, with confirmation immediately available
//! while a restart may be had now. Arming asks the bridge nothing; Cancel, leaving the page, any
//! other action, or a status that makes a restart impossible disarms; and the restart's stages
//! are said from the answers to its own stop and start and from the statuses after them.

use super::*;

fn stop() -> Request {
    Request::Host {
        action: HostAction::Stop,
    }
}

fn start() -> Request {
    Request::Host {
        action: HostAction::Background {
            flags: StartFlags::default(),
        },
    }
}

fn host(start: HostStart) -> HostState {
    let mut state = running("vacant");
    if let HostState::Running(host) = &mut state {
        host.start = start;
    }
    state
}

fn read(state: HostState) -> Outcome {
    Outcome::Answer(
        Request::Status,
        Ok(Answer::Status(Box::new(status(state, None)))),
    )
}

/// A read the watch tells, asked with the status's sign-in startup.
fn watched(state: HostState) -> Outcome {
    Outcome::Watched {
        sign_in_startup: SignInStartup::Off,
        quick: Box::new(quick(state)),
    }
}

/// A Settings hub whose restart was confirmed and whose stop went through: it is starting.
fn starting() -> Hub {
    let mut hub = settings(host(HostStart::Background));
    arm(&mut hub, 0);
    assert_eq!(press(&mut hub, 0, Act::ConfirmRestart), [Job::Ask(stop())]);
    assert!(answer(&mut hub, stop(), hosting(None)).contains(&Job::Ask(start())));
    hub
}

/// A hub whose Settings reads the host, with a status that shows `state`, at clock 0.
fn settings(state: HostState) -> Hub {
    let mut hub = Hub::with_settings_hosting();
    assert_eq!(hub.opened(Page::Settings), [Job::Ask(Request::Status)]);
    hub.outcome(Page::Settings, read(state));
    hub
}

fn press(hub: &mut Hub, at: u64, act: Act) -> Vec<Job> {
    hub.set_clock(at);
    hub.act(Page::Settings, act, "", "")
}

fn arm(hub: &mut Hub, at: u64) {
    assert!(
        press(hub, at, Act::ArmRestart).is_empty(),
        "arming asks nothing"
    );
}

fn answer(hub: &mut Hub, request: Request, answer: Result<Answer, Fault>) -> Vec<Job> {
    hub.outcome(Page::Settings, Outcome::Answer(request, answer))
}

fn hosting(fault: Option<HostFault>) -> Result<Answer, Fault> {
    Ok(Answer::Hosting { fault })
}

fn asks_host(jobs: &[Job]) -> bool {
    jobs.iter()
        .any(|job| matches!(job, Job::Ask(Request::Host { .. })))
}

/// The first press sends nothing and shows the inline confirmation; confirming immediately (or
/// after an arbitrary wait, with no timeout) sends the stop alone, and the start follows the
/// stop's good answer. The section says each stage, and that the host is back once a status
/// shows it running.
#[test]
fn arming_sends_nothing_and_a_confirmation_stops_then_starts_the_host() {
    let mut hub = settings(host(HostStart::Background));
    assert_eq!(hub.restart_view(), RestartView::Ready);
    arm(&mut hub, 1_000);
    assert_eq!(hub.restart_view(), RestartView::Armed);

    assert_eq!(
        press(&mut hub, 1_000, Act::ConfirmRestart),
        [Job::Ask(stop())]
    );
    assert_eq!(
        hub.restart_view(),
        RestartView::Running(RestartStage::Stopping)
    );
    assert!(
        press(&mut hub, 1_000, Act::ConfirmRestart).is_empty(),
        "one shot"
    );

    let jobs = answer(&mut hub, stop(), hosting(None));
    assert!(jobs.contains(&Job::Ask(start())), "{jobs:?}");
    assert_eq!(
        hub.restart_view(),
        RestartView::Running(RestartStage::Starting)
    );
    answer(&mut hub, start(), hosting(None));
    assert_eq!(
        hub.restart_view(),
        RestartView::Running(RestartStage::AwaitingHost)
    );
    hub.outcome(Page::Settings, read(host(HostStart::Stopping)));
    assert_eq!(
        hub.restart_view(),
        RestartView::Running(RestartStage::AwaitingHost),
        "a host still stopping is not back"
    );
    hub.outcome(Page::Settings, read(host(HostStart::Background)));
    assert_eq!(hub.restart_view(), RestartView::Back);

    // Confirmation does not time out if the user takes their time.
    let mut patient = settings(host(HostStart::Background));
    arm(&mut patient, 1_000);
    patient.set_clock(1_000 + 60_000);
    assert_eq!(patient.restart_view(), RestartView::Armed);
    assert_eq!(
        press(&mut patient, 1_000 + 60_000, Act::ConfirmRestart),
        [Job::Ask(stop())]
    );
}

/// Something that happens to an armed hub, by name.
type Disarm = (&'static str, Box<dyn Fn(&mut Hub)>);

/// Everything that takes the arm away leaves a later confirmation sending nothing, also once
/// a restart could be had again: a page shown or left, any other control, Cancel, a password
/// or a pairing name saved, and a status that lands (full, quick or watched) where no restart
/// could be had.
#[test]
fn every_disarm_leaves_a_later_confirmation_sending_nothing() {
    let not_running = || quick(HostState::NotRunning);
    let disarms: Vec<Disarm> = vec![
        (
            "opened Settings",
            Box::new(|hub| drop(hub.opened(Page::Settings))),
        ),
        (
            "opened This PC",
            Box::new(|hub| drop(hub.opened(Page::ThisPc))),
        ),
        ("left", Box::new(|hub| hub.left())),
        (
            "Refresh",
            Box::new(|hub| drop(press(hub, 100, Act::Refresh))),
        ),
        (
            "Dismiss",
            Box::new(|hub| drop(press(hub, 100, Act::DismissChange))),
        ),
        (
            "Cancel",
            Box::new(|hub| drop(press(hub, 100, Act::CancelRestart))),
        ),
        (
            "not running",
            Box::new(|hub| drop(hub.outcome(Page::Settings, read(HostState::NotRunning)))),
        ),
        (
            "in a terminal",
            Box::new(|hub| drop(hub.outcome(Page::Settings, read(host(HostStart::Foreground))))),
        ),
        (
            "stopping",
            Box::new(|hub| drop(hub.outcome(Page::Settings, read(host(HostStart::Stopping))))),
        ),
        (
            "a failed read",
            Box::new(|hub| drop(answer(hub, Request::Status, Err(Fault::Failed)))),
        ),
        (
            "a quick read",
            Box::new(move |hub| {
                let request = Request::QuickStatus {
                    sign_in_startup: SignInStartup::Off,
                };
                let quick = Answer::QuickStatus(Box::new(not_running()));
                drop(answer(hub, request, Ok(quick)));
            }),
        ),
        (
            "a watched read",
            Box::new(|hub| drop(hub.outcome(Page::Settings, watched(HostState::NotRunning)))),
        ),
        (
            "a password saved",
            Box::new(|hub| {
                let sent = hub.set_password(Page::Settings, "secret", "secret");
                let [Job::Ask(request)] = sent.as_slice() else {
                    panic!("{sent:?}");
                };
                let done = Done {
                    ok: true,
                    lines: Vec::new(),
                };
                drop(answer(hub, request.clone(), Ok(Answer::Done(done))));
            }),
        ),
        (
            "a pairing name saved",
            Box::new(|hub| drop(hub.set_pairing_name("Desk"))),
        ),
    ];
    for (name, disarm) in disarms {
        let mut hub = settings(host(HostStart::Background));
        arm(&mut hub, 0);
        disarm(&mut hub);
        hub.outcome(Page::Settings, read(host(HostStart::Background)));
        assert_eq!(hub.restart_view(), RestartView::Ready, "{name}");
        assert!(press(&mut hub, 0, Act::ConfirmRestart).is_empty(), "{name}");
    }
}

/// A confirmation that was never armed sends nothing; a host started in a terminal cannot be
/// armed; and nothing arms while another change is under way.
#[test]
fn nothing_restarts_unarmed_from_a_terminal_or_beside_another_change() {
    let mut hub = settings(host(HostStart::Background));
    assert!(press(&mut hub, 0, Act::ConfirmRestart).is_empty());

    let mut terminal = settings(host(HostStart::Foreground));
    assert_eq!(
        terminal.restart_view(),
        RestartView::Unavailable {
            reason: words::RESTART_IN_A_TERMINAL
        }
    );
    arm(&mut terminal, 0);
    assert!(press(&mut terminal, 0, Act::ConfirmRestart).is_empty());

    let lan = Request::Setting {
        setting: HostSetting::Lan,
        on: true,
    };
    let mut busy = settings(host(HostStart::Background));
    assert_eq!(press(&mut busy, 0, Act::Lan(true)), [Job::Ask(lan.clone())]);
    assert_eq!(busy.restart_view(), RestartView::Busy);
    arm(&mut busy, 0);
    let took = Answer::Setting {
        took: HostTook::Confirmed,
    };
    answer(&mut busy, lan, Ok(took));
    assert!(press(&mut busy, 0, Act::ConfirmRestart).is_empty());
}

/// A restart that does not go through says at which step, in the app's words, with what the
/// section offers: after a stop that failed, the arm button again; after a start that failed,
/// Start Hosting Again while no host runs, which sends the restart's own start; after a host
/// that did not report back in time, Check Again.
#[test]
fn a_restart_that_fails_says_where_and_offers_its_own_retry() {
    let refused = Ok(Answer::Refused {
        sentence: "Refused here.".to_owned(),
    });
    let stops = [
        (
            hosting(Some(HostFault::StopFailed)),
            rdx_words::app_bridge::host_fault(HostFault::StopFailed.into()).to_owned(),
        ),
        (refused, "Refused here.".to_owned()),
        (Err(Fault::Failed), Fault::Failed.sentence()),
    ];
    for (failure, reason) in stops {
        let mut hub = settings(host(HostStart::Background));
        arm(&mut hub, 0);
        press(&mut hub, 0, Act::ConfirmRestart);
        assert!(!asks_host(&answer(&mut hub, stop(), failure)));
        assert_eq!(
            hub.restart_view(),
            RestartView::Failed {
                at: words::RestartStep::Stop,
                sentence: words::restart_failed(words::RestartStep::Stop, Some(&reason), false),
                retry: None,
            }
        );
    }

    let mut hub = starting();
    answer(&mut hub, start(), hosting(Some(HostFault::StartFailed)));
    let failed = |is_not_hosting, retry| RestartView::Failed {
        at: words::RestartStep::Start,
        sentence: words::restart_failed(
            words::RestartStep::Start,
            Some(rdx_words::app_bridge::host_fault(
                HostFault::StartFailed.into(),
            )),
            is_not_hosting,
        ),
        retry,
    };
    assert_eq!(
        hub.restart_view(),
        failed(false, None),
        "no status says nothing hosts"
    );
    hub.outcome(Page::Settings, read(HostState::NotRunning));
    assert_eq!(
        hub.restart_view(),
        failed(true, Some(Act::RestartStartAgain))
    );
    assert_eq!(
        press(&mut hub, 0, Act::RestartStartAgain),
        [Job::Ask(start())]
    );
    assert_eq!(
        hub.restart_view(),
        RestartView::Running(RestartStage::Starting)
    );

    // A start whose answer failed may still have started the host: a status that shows it
    // running says the restart happened, and nothing is started again.
    for shown in [
        read(host(HostStart::Background)),
        watched(host(HostStart::Background)),
    ] {
        let mut running = starting();
        answer(&mut running, start(), Err(Fault::Failed));
        running.outcome(Page::Settings, shown);
        assert_eq!(running.restart_view(), RestartView::Back);
        assert!(press(&mut running, 0, Act::RestartStartAgain).is_empty());
    }

    let mut slow = settings(host(HostStart::Background));
    arm(&mut slow, 0);
    press(&mut slow, 0, Act::ConfirmRestart);
    answer(&mut slow, stop(), hosting(None));
    slow.set_clock(1_000);
    answer(&mut slow, start(), hosting(None));
    slow.set_clock(1_000 + RESTART_BACK_MS - 1);
    assert_eq!(
        slow.restart_view(),
        RestartView::Running(RestartStage::AwaitingHost)
    );
    slow.set_clock(1_000 + RESTART_BACK_MS);
    assert_eq!(
        slow.restart_view(),
        RestartView::Failed {
            at: words::RestartStep::NotBack,
            sentence: words::restart_failed(words::RestartStep::NotBack, None, false),
            retry: Some(Act::Refresh),
        }
    );
    slow.outcome(Page::Settings, read(host(HostStart::Background)));
    assert_eq!(slow.restart_view(), RestartView::Back);
}

/// A restart Restart Now started whose stop did not go through starts nothing behind a later
/// hosting change that did, as This PC's Restart Hosting does.
#[test]
fn a_confirmed_restart_whose_stop_failed_starts_nothing_after_a_later_change() {
    let failures = [
        Err(Fault::Failed),
        Ok(Answer::Refused {
            sentence: "refused".to_owned(),
        }),
        hosting(Some(HostFault::StopFailed)),
    ];
    for failure in failures {
        let mut hub = settings(host(HostStart::Background));
        arm(&mut hub, 0);
        assert_eq!(press(&mut hub, 0, Act::ConfirmRestart), [Job::Ask(stop())]);
        answer(&mut hub, stop(), failure.clone());
        assert_eq!(press(&mut hub, 0, Act::StopHosting), [Job::Ask(stop())]);
        let jobs = answer(&mut hub, stop(), hosting(None));
        assert!(!asks_host(&jobs), "{failure:?}: {jobs:?}");
    }
}

/// Only a hub made to read the host for Settings reads and follows it there; the shells that
/// make a plain hub get no jobs for Settings, as before.
#[test]
fn settings_reads_and_follows_the_host_only_where_the_shell_asks() {
    let mut hub = settings(host(HostStart::Background));
    assert!(matches!(
        hub.follow(Page::Settings).as_slice(),
        [Job::Watch { .. }]
    ));

    let mut plain = Hub::new();
    assert!(plain.opened(Page::Settings).is_empty());
    assert!(plain.follow(Page::Settings).is_empty());
    assert_eq!(plain.restart_view(), RestartView::Quiet);
}

/// Armed confirmation needs no timer wake; once awaiting the restarted host, the window wakes
/// at the deadline.
#[test]
fn the_restart_wakes_only_while_awaiting_the_host() {
    let mut hub = settings(host(HostStart::Background));
    arm(&mut hub, 1_000);
    assert_eq!(hub.wake_in(1_000), None);

    press(&mut hub, 1_000, Act::ConfirmRestart);
    answer(&mut hub, stop(), hosting(None));
    hub.set_clock(15_000);
    answer(&mut hub, start(), hosting(None));
    assert_eq!(hub.wake_in(15_000 + RESTART_BACK_MS - 10), Some(10));
}

/// A watched read says the host is back too, once the start answered: the watch may be the
/// only status that comes after the start's own read. A read the watch told while the start
/// was still under way counts for nothing.
#[test]
fn a_watched_read_after_the_start_says_the_host_is_back() {
    let mut hub = starting();
    hub.outcome(Page::Settings, watched(host(HostStart::Background)));
    assert_eq!(
        hub.restart_view(),
        RestartView::Running(RestartStage::Starting)
    );
    answer(&mut hub, start(), hosting(None));
    assert_eq!(
        hub.restart_view(),
        RestartView::Running(RestartStage::AwaitingHost)
    );
    hub.outcome(Page::Settings, watched(host(HostStart::Background)));
    assert_eq!(hub.restart_view(), RestartView::Back);
}

/// Only the answer to the restart's own start ends its start: an answer to any other hosting
/// change, such as a late one, leaves it starting.
#[test]
fn only_the_answer_to_the_restarts_own_start_ends_it() {
    let mut hub = starting();
    let other = Request::Host {
        action: HostAction::RemoveSignInStartup,
    };
    answer(&mut hub, other, hosting(Some(HostFault::SignInOffFailed)));
    assert_eq!(
        hub.restart_view(),
        RestartView::Running(RestartStage::Starting)
    );
    answer(&mut hub, start(), hosting(None));
    assert_eq!(
        hub.restart_view(),
        RestartView::Running(RestartStage::AwaitingHost)
    );
}

/// The section's status line is a mark and words for every host state.
#[test]
fn the_hosting_line_marks_each_host_state() {
    let platform = crate::words::PLATFORM;
    let cases = [
        (
            HostState::NotRunning,
            Mark::Idle,
            words::host_lead_not_hosting(platform),
        ),
        (
            host(HostStart::Background),
            Mark::Ok,
            words::host_lead_ready(platform),
        ),
        (
            host(HostStart::Stopping),
            Mark::Progress,
            words::STOPPING.to_owned(),
        ),
        (
            HostState::Unreadable,
            Mark::Failure,
            words::HOST_UNREADABLE.to_owned(),
        ),
        (
            HostState::Isolated,
            Mark::Idle,
            words::HOST_ISOLATED.to_owned(),
        ),
    ];
    for (state, mark, said) in cases {
        let hub = settings(state.clone());
        assert_eq!(
            hub.host_line(),
            Reading::Got(HostLine { mark, words: said }),
            "{state:?}"
        );
    }
}

/// Account's status line: the masked email when someone is signed in, None when no one is,
/// a placeholder while the status is read, and the read's failure.
#[test]
fn signed_in_says_who_with_the_domain_hidden() {
    let account = with(
        Page::Account,
        status(HostState::NotRunning, Some("dana@example.com")),
    );
    assert_eq!(
        account.signed_in(),
        Reading::Got(Some(words::masked_email("dana@example.com")))
    );
    let nobody = with(Page::Account, status(HostState::NotRunning, None));
    assert_eq!(nobody.signed_in(), Reading::Got(None));

    let mut waiting = Hub::new();
    waiting.opened(Page::Account);
    waiting.set_clock(300);
    assert_eq!(waiting.signed_in(), Reading::Waiting);
    waiting.set_clock(600);
    waiting.outcome(
        Page::Account,
        Outcome::Answer(Request::Status, Err(Fault::Failed)),
    );
    assert!(matches!(
        waiting.signed_in(),
        Reading::Failed { stale: None, .. }
    ));
}
