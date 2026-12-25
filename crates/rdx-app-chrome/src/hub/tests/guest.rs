//! Guest Links: Create Link acts directly on one click; destructive actions (turning off a live
//! link or revoking a listed link) require an inline confirmation that is immediately available
//! while the target remains possible. Arming asks the bridge nothing, Cancel/leaving/any other
//! action/an outcome making the target impossible disarms, and the destructive one-press acts do
//! nothing in such a hub.

use super::*;

const PAGE: Page = Page::GuestLinks;
const URL: &str = "https://relay.example/g/secret";

fn signed_in(host: HostState) -> Status {
    status(host, Some("owner@example.com"))
}

fn read(status: Status) -> Outcome {
    Outcome::Answer(Request::Status, Ok(Answer::Status(Box::new(status))))
}

fn row(id: &str, status: &str, is_live: bool) -> GuestLinkRow {
    GuestLinkRow {
        id: id.to_owned(),
        computer: format!("Desk {id}"),
        access: "View".to_owned(),
        made: "today".to_owned(),
        expires: "in 1 hour".to_owned(),
        last_used: "-".to_owned(),
        status: status.to_owned(),
        is_live,
    }
}

fn listed(rows: Vec<GuestLinkRow>) -> Outcome {
    Outcome::Answer(
        Request::GuestLinks,
        Ok(Answer::GuestLinks(GuestLinks {
            links: rows,
            lines: Vec::new(),
        })),
    )
}

/// The list the hub reads first: two live links and one that ended.
fn rows() -> Vec<GuestLinkRow> {
    vec![
        row("g1", "Active", true),
        row("g2", "In use", true),
        row("g3", "Revoked", false),
    ]
}

/// A Guest Links hub that asks twice, whose status shows a signed-in host that runs and whose
/// list holds [`rows`], at clock 0.
pub(super) fn guests() -> Hub {
    let mut hub = Hub::new().with_guest_arming();
    hub.opened(PAGE);
    hub.outcome(PAGE, read(signed_in(running("vacant"))));
    hub.outcome(PAGE, listed(rows()));
    let plan = Answer::AccountPlan(plan(PlanTier::Standard, true));
    hub.outcome(PAGE, Outcome::Answer(Request::AccountPlan, Ok(plan)));
    hub
}

fn press(hub: &mut Hub, at: u64, act: Act) -> Vec<Job> {
    hub.set_clock(at);
    hub.act(PAGE, act, "", "")
}

fn arm(hub: &mut Hub, at: u64, act: Act) {
    assert!(press(hub, at, act).is_empty(), "arming asks nothing");
}

fn creates(jobs: &[Job]) -> bool {
    jobs.iter().any(|job| matches!(job, Job::Guest { .. }))
}

fn stops(jobs: &[Job]) -> bool {
    jobs.contains(&Job::StopGuest)
}

fn revokes(jobs: &[Job]) -> bool {
    jobs.iter()
        .any(|job| matches!(job, Job::Ask(Request::GuestRevoke { .. })))
}

fn revoke_of(id: &str) -> Job {
    Job::Ask(Request::GuestRevoke { id: id.to_owned() })
}

/// What a second press of `target` sends, at `at`.
fn confirm(hub: &mut Hub, at: u64, target: &ArmTarget) -> Vec<Job> {
    let act = match target {
        ArmTarget::TurnOff => Act::ConfirmTurnOff,
        ArmTarget::Revoke(id) => Act::ConfirmRevoke(id.clone()),
    };
    press(hub, at, act)
}

fn arm_act(target: &ArmTarget) -> Act {
    match target {
        ArmTarget::TurnOff => Act::ArmTurnOff,
        ArmTarget::Revoke(id) => Act::ArmRevoke(id.clone()),
    }
}

/// Whether a second press of `target` acted.
fn fired(jobs: &[Job], target: &ArmTarget) -> bool {
    match target {
        ArmTarget::TurnOff => stops(jobs),
        ArmTarget::Revoke(id) => jobs.contains(&revoke_of(id)),
    }
}

/// A hub whose link is live, created directly from [`guests`], at clock 0.
fn live() -> Hub {
    let mut hub = guests();
    assert!(creates(&press(&mut hub, 0, Act::CreateLink)));
    hub.outcome(
        PAGE,
        Outcome::Guest(GuestEvent::Ready {
            url: URL.to_owned(),
        }),
    );
    hub.outcome(PAGE, listed(rows()));
    hub
}

/// Create Link acts directly on one click even with `with_guest_arming()`, using the current
/// duration and switches, and refuses a second create while a link is already preparing or live.
#[test]
fn create_link_acts_directly_even_with_guest_arming() {
    let mut hub = guests();
    press(&mut hub, 0, Act::GuestDuration(0));
    press(&mut hub, 0, Act::GuestControl(true));
    assert_eq!(
        press(&mut hub, 1_000, Act::CreateLink),
        [Job::Guest {
            seconds: Some(words::GUEST_DURATIONS[0]),
            input: true,
            audio: false,
            mic: false,
        }]
    );
    assert_eq!(hub.guest_view().arm, None);
    assert!(matches!(hub.guest_view().link, LinkView::Preparing { .. }));
    assert!(
        press(&mut hub, 1_000, Act::CreateLink).is_empty(),
        "cannot create a second link while one is preparing"
    );
}

/// A second press acts immediately and only for the target that was armed: Revoke Now of another
/// link revokes nothing and takes the arm away, and one of the armed link revokes it, after whose
/// answer the list is read again. Turn Off Now turns the live link off, and never revokes.
#[test]
fn a_second_press_acts_only_for_the_link_that_was_armed() {
    let mut hub = guests();
    arm(&mut hub, 0, Act::ArmRevoke("g1".to_owned()));
    assert_eq!(
        hub.guest_view().arm,
        Some(ArmView {
            target: ArmTarget::Revoke("g1".to_owned()),
        })
    );
    assert_eq!(hub.wake_in(0), None);
    let other = confirm(&mut hub, 0, &ArmTarget::Revoke("g2".to_owned()));
    assert!(!revokes(&other), "{other:?}");
    assert!(confirm(&mut hub, 0, &ArmTarget::Revoke("g1".to_owned())).is_empty());

    arm(&mut hub, 1_000, Act::ArmRevoke("g1".to_owned()));
    assert!(confirm(&mut hub, 1_000, &ArmTarget::TurnOff).is_empty());
    arm(&mut hub, 2_000, Act::ArmRevoke("g1".to_owned()));
    // Confirmation stays open without timing out.
    hub.set_clock(2_000 + 60_000);
    assert_eq!(
        hub.guest_view().arm,
        Some(ArmView {
            target: ArmTarget::Revoke("g1".to_owned()),
        })
    );
    assert_eq!(
        confirm(
            &mut hub,
            2_000 + 60_000,
            &ArmTarget::Revoke("g1".to_owned())
        ),
        [revoke_of("g1")]
    );
    let done = Done {
        ok: true,
        lines: Vec::new(),
    };
    let request = Request::GuestRevoke {
        id: "g1".to_owned(),
    };
    let follow = hub.outcome(PAGE, Outcome::Answer(request, Ok(Answer::Done(done))));
    assert!(
        follow.contains(&Job::Ask(Request::GuestLinks)),
        "{follow:?}"
    );

    let mut link = live();
    arm(&mut link, 1_000, Act::ArmTurnOff);
    assert!(!revokes(&confirm(
        &mut link,
        1_000,
        &ArmTarget::Revoke("g1".to_owned())
    )));
    arm(&mut link, 2_000, Act::ArmTurnOff);
    assert_eq!(
        confirm(&mut link, 2_000, &ArmTarget::TurnOff),
        [Job::StopGuest]
    );
}

/// A hub with the revoke of `g1` sent and unanswered: by the two presses where `is_two_press`,
/// else by the one-press Revoke of a hub that does not ask twice.
fn revoking(is_two_press: bool) -> Hub {
    if is_two_press {
        let mut hub = guests();
        arm(&mut hub, 0, Act::ArmRevoke("g1".to_owned()));
        let sent = confirm(&mut hub, 0, &ArmTarget::Revoke("g1".to_owned()));
        assert_eq!(sent, [revoke_of("g1")]);
        return hub;
    }
    let mut hub = with(PAGE, signed_in(running("vacant")));
    hub.outcome(PAGE, listed(rows()));
    assert_eq!(
        hub.act(PAGE, Act::Revoke("g1".to_owned()), "", ""),
        [revoke_of("g1")]
    );
    hub
}

/// However the revoke answers, the page's told line is one sentence of the app's own words,
/// never the CLI's lines: that the link to its computer (where the list holds the id) is
/// revoked, or that it was not, with why on the next line. The status and the list are read
/// again every time, a fault included, in both kinds of hub.
#[test]
fn a_revoke_is_told_in_one_sentence_and_both_reads_follow_whatever_it_answers() {
    let done = |ok: bool, lines: &[&str]| {
        Ok(Answer::Done(Done {
            ok,
            lines: lines.iter().map(|line| (*line).to_owned()).collect(),
        }))
    };
    let not_revoked = |computer: Option<&str>, reason: String| {
        (
            false,
            format!("{}\n{reason}", words::link_not_revoked(computer)),
        )
    };
    let cases = [
        (
            "g1",
            done(true, &["Revoked guest link g1. It stops working."]),
            (true, "The link to Desk g1 is revoked.".to_owned()),
        ),
        (
            "g1",
            done(true, &[]),
            (true, "The link to Desk g1 is revoked.".to_owned()),
        ),
        (
            "g1",
            done(false, &["Billing said no."]),
            not_revoked(Some("Desk g1"), words::LINK_REVOKE_FAILED_DETAIL.to_owned()),
        ),
        (
            "g1",
            done(false, &[rdx_words::guest::LINKS_UNREACHABLE]),
            not_revoked(
                Some("Desk g1"),
                rdx_words::guest::LINKS_UNREACHABLE.to_owned(),
            ),
        ),
        (
            "g1",
            done(false, &[]),
            not_revoked(Some("Desk g1"), words::LINK_REVOKE_FAILED_DETAIL.to_owned()),
        ),
        (
            "g1",
            Ok(Answer::Refused {
                sentence: "Sign in first.".to_owned(),
            }),
            not_revoked(Some("Desk g1"), "Sign in first.".to_owned()),
        ),
        (
            "g1",
            Ok(Answer::Hosting { fault: None }),
            not_revoked(Some("Desk g1"), Fault::Failed.sentence()),
        ),
        (
            "g1",
            Err(Fault::Failed),
            not_revoked(Some("Desk g1"), Fault::Failed.sentence()),
        ),
        (
            "gone",
            done(true, &["Revoked guest link gone."]),
            (true, "The link is revoked.".to_owned()),
        ),
        (
            "gone",
            Err(Fault::Failed),
            not_revoked(None, Fault::Failed.sentence()),
        ),
    ];
    for is_two_press in [true, false] {
        for (id, answer, (ok, told)) in &cases {
            let mut hub = revoking(is_two_press);
            let request = Request::GuestRevoke {
                id: (*id).to_owned(),
            };
            let jobs = hub.outcome(PAGE, Outcome::Answer(request, answer.clone()));
            assert_eq!(told_of(&mut hub), [(told.clone(), *ok)], "{id} {answer:?}");
            for read in [Request::Status, Request::GuestLinks] {
                assert!(
                    jobs.contains(&Job::Ask(read.clone())),
                    "{id} {answer:?}: {read:?}"
                );
            }
        }
    }
}

/// Something that happens to an armed hub, by name.
type Disarm = (&'static str, Box<dyn Fn(&mut Hub)>);

/// What takes any arm away: a page shown or left, any other control (Restart Hosting's and the
/// link's own options among them), Cancel, a password or a pairing name saved.
fn disarms() -> Vec<Disarm> {
    vec![
        ("opened", Box::new(|hub| drop(hub.opened(PAGE)))),
        ("left", Box::new(|hub| hub.left())),
        (
            "Refresh",
            Box::new(|hub| drop(press(hub, 1_100, Act::Refresh))),
        ),
        (
            "a duration",
            Box::new(|hub| drop(press(hub, 1_100, Act::GuestDuration(2)))),
        ),
        (
            "Restart Hosting's arm",
            Box::new(|hub| drop(press(hub, 1_100, Act::ArmRestart))),
        ),
        (
            "Cancel",
            Box::new(|hub| drop(press(hub, 1_100, Act::CancelGuestArm))),
        ),
        (
            "a password",
            Box::new(|hub| {
                let sent = hub.set_password(PAGE, "secret", "secret");
                let [Job::Ask(request)] = sent.as_slice() else {
                    panic!("{sent:?}");
                };
                let done = Done {
                    ok: true,
                    lines: Vec::new(),
                };
                drop(hub.outcome(
                    PAGE,
                    Outcome::Answer(request.clone(), Ok(Answer::Done(done))),
                ));
            }),
        ),
        (
            "a pairing name",
            Box::new(|hub| drop(hub.set_pairing_name("Desk"))),
        ),
    ]
}

/// What makes each target impossible for a moment, by name: a read or event that, once undone
/// by a read that makes it possible again, must still leave no arm.
fn impossible(target: &ArmTarget) -> Vec<Disarm> {
    match target {
        ArmTarget::TurnOff => vec![(
            "the link ended",
            Box::new(|hub| {
                let ended = GuestEvent::Ended {
                    ok: true,
                    line: None,
                };
                drop(hub.outcome(PAGE, Outcome::Guest(ended)));
            }),
        )],
        ArmTarget::Revoke(_) => vec![
            (
                "the link left the list",
                Box::new(|hub| drop(hub.outcome(PAGE, listed(vec![row("g2", "Active", true)])))),
            ),
            (
                "the link is no longer live",
                Box::new(|hub| drop(hub.outcome(PAGE, listed(vec![row("g1", "Expired", false)])))),
            ),
            (
                "a failed list read",
                Box::new(|hub| {
                    drop(hub.outcome(
                        PAGE,
                        Outcome::Answer(Request::GuestLinks, Err(Fault::Failed)),
                    ))
                }),
            ),
        ],
    }
}

/// Whatever takes the arm away leaves a later second press acting on nothing, also once the
/// target is possible again: the shared disarms for every target, and for each the reads and
/// events that made it impossible for a moment.
#[test]
fn every_disarm_leaves_a_later_second_press_doing_nothing() {
    let targets = [ArmTarget::TurnOff, ArmTarget::Revoke("g1".to_owned())];
    for target in targets {
        let hub_for = || match target {
            ArmTarget::TurnOff => live(),
            ArmTarget::Revoke(_) => guests(),
        };
        let mut control = hub_for();
        arm(&mut control, 1_000, arm_act(&target));
        assert!(
            fired(&confirm(&mut control, 1_000, &target), &target),
            "{target:?} without a disarm fires"
        );
        for (name, disarm) in disarms().into_iter().chain(impossible(&target)) {
            let mut hub = hub_for();
            arm(&mut hub, 1_000, arm_act(&target));
            disarm(&mut hub);
            // What was taken away is possible again.
            hub.outcome(PAGE, read(signed_in(running("vacant"))));
            hub.outcome(PAGE, listed(rows()));
            assert_eq!(hub.guest_view().arm, None, "{target:?}: {name}");
            let jobs = confirm(&mut hub, 1_100, &target);
            assert!(!fired(&jobs, &target), "{target:?}: {name}: {jobs:?}");
        }
    }
}

/// In a hub that asks twice, destructive one-press acts (Revoke and Turn Off Link) are refused
/// (except Turn Off Link as a stalled-stop retry), while Create Link acts directly; a plain hub
/// keeps all three one-press acts and ignores arm/confirm acts.
#[test]
fn the_one_press_acts_do_nothing_where_the_hub_asks_twice() {
    let mut hub = guests();
    assert!(press(&mut hub, 0, Act::Revoke("g1".to_owned())).is_empty());
    assert!(
        matches!(&hub.guest_view().list, Reading::Got(rows) if rows[0].can_arm_revoke),
        "nothing is under way"
    );

    let mut link = live();
    assert!(press(&mut link, 1_000, Act::TurnOffLink).is_empty());
    assert!(matches!(link.guest_view().link, LinkView::Live { .. }));
    arm(&mut link, 1_000, Act::ArmTurnOff);
    assert_eq!(
        confirm(&mut link, 1_000, &ArmTarget::TurnOff),
        [Job::StopGuest]
    );
    link.set_clock(1_000 + STILL_MS);
    assert_eq!(
        link.guest_view().link,
        LinkView::Stopping { is_stalled: true }
    );
    assert_eq!(press(&mut link, 20_000, Act::TurnOffLink), [Job::StopGuest]);

    let mut plain = with(PAGE, signed_in(running("vacant")));
    assert!(creates(&plain.act(PAGE, Act::CreateLink, "", "")));
    assert_eq!(plain.act(PAGE, Act::TurnOffLink, "", ""), [Job::StopGuest]);
    assert!(plain.act(PAGE, Act::ArmTurnOff, "", "").is_empty());
    assert!(plain.act(PAGE, Act::ConfirmTurnOff, "", "").is_empty());
}

/// A link that becomes live on Guest Links reads the list again, so its row shows; elsewhere,
/// and in a plain hub, it does not.
#[test]
fn a_live_link_reads_the_list_again_only_on_guest_links_of_a_hub_that_asks_twice() {
    let ready = || {
        Outcome::Guest(GuestEvent::Ready {
            url: URL.to_owned(),
        })
    };
    let mut hub = guests();
    assert!(creates(&press(&mut hub, 0, Act::CreateLink)));
    assert!(hub
        .outcome(PAGE, ready())
        .contains(&Job::Ask(Request::GuestLinks)));

    let mut elsewhere = guests();
    assert!(creates(&press(&mut elsewhere, 0, Act::CreateLink)));
    assert!(!elsewhere
        .outcome(Page::Devices, ready())
        .contains(&Job::Ask(Request::GuestLinks)));

    let mut plain = with(PAGE, signed_in(running("vacant")));
    plain.act(PAGE, Act::CreateLink, "", "");
    assert!(!plain
        .outcome(PAGE, ready())
        .contains(&Job::Ask(Request::GuestLinks)));
}

/// Each listed link is drawn with billing's word and a mark that follows whether it is live,
/// with its detail leaving out what billing left empty; a list whose last read failed keeps its
/// rows and offers no revoke on any.
#[test]
fn the_list_marks_live_links_and_a_stale_list_offers_no_revoke() {
    let mut hub = guests();
    let mut sparse = row("g4", "Expired", false);
    sparse.made = "-".to_owned();
    sparse.expires = String::new();
    let mut listed_rows = rows();
    listed_rows.push(sparse);
    hub.outcome(PAGE, listed(listed_rows));
    let Reading::Got(shown) = hub.guest_view().list else {
        panic!("the list was read");
    };
    let marks: Vec<(&str, Mark, &str, bool)> = shown
        .iter()
        .map(|row| {
            (
                row.id.as_str(),
                row.mark,
                row.status.as_str(),
                row.can_arm_revoke,
            )
        })
        .collect();
    assert_eq!(
        marks,
        [
            ("g1", Mark::Ok, "Active", true),
            ("g2", Mark::Ok, "In use", true),
            ("g3", Mark::Idle, "Revoked", false),
            ("g4", Mark::Idle, "Expired", false),
        ]
    );
    assert_eq!(shown[0].detail, "View · today · in 1 hour");
    assert_eq!(shown[3].detail, "View");

    hub.outcome(
        PAGE,
        Outcome::Answer(Request::GuestLinks, Err(Fault::Failed)),
    );
    let Reading::Failed {
        stale: Some(stale), ..
    } = hub.guest_view().list
    else {
        panic!("the failed read keeps its rows");
    };
    assert_eq!(stale.len(), 4);
    assert!(stale.iter().all(|row| !row.can_arm_revoke), "{stale:?}");
    arm(&mut hub, 1_000, Act::ArmRevoke("g1".to_owned()));
    let target = ArmTarget::Revoke("g1".to_owned());
    assert!(confirm(&mut hub, 1_000, &target).is_empty());
}

/// Why creating waits, in the page's order: the platform, then signing in, then the plan, then
/// hosting, then Screen Recording; and nothing where a link may be created. `NotHosting` and
/// `NeedsScreenRecording` carry `Act::GoToThisPc`, which opens This PC.
#[test]
fn the_gate_says_why_creating_waits_in_order() {
    let gate = |status: Status, plan_unlocked: Option<bool>| {
        let mut hub = Hub::new().with_guest_arming();
        hub.opened(PAGE);
        hub.outcome(PAGE, read(status));
        if let Some(unlocked) = plan_unlocked {
            let plan = Answer::AccountPlan(plan(PlanTier::Free, unlocked));
            hub.outcome(PAGE, Outcome::Answer(Request::AccountPlan, Ok(plan)));
        }
        let view = hub.guest_view();
        (view.gate, view.can_arm_create)
    };
    let mut no_mint = signed_in(HostState::NotRunning);
    no_mint.can_mint_guest_links = false;
    assert_eq!(
        gate(no_mint, Some(false)),
        (
            Some(GuestGate::NotOnThisPlatform {
                sentence: rdx_words::app_bridge::NOT_ON_THIS_PLATFORM
            }),
            false
        )
    );
    assert_eq!(
        gate(status(HostState::NotRunning, None), Some(false)),
        (
            Some(GuestGate::SignIn {
                sentence: words::GUEST_NEEDS_ACCOUNT,
                act: Act::GoToAccount
            }),
            false
        )
    );
    assert_eq!(
        gate(signed_in(HostState::NotRunning), Some(false)),
        (
            Some(GuestGate::Locked {
                hint: words::GUEST_LINKS_LOCKED_HINT,
                act: Act::SeePlans
            }),
            false
        )
    );
    assert_eq!(
        gate(signed_in(HostState::NotRunning), Some(true)),
        (
            Some(GuestGate::NotHosting {
                sentence: words::GUEST_NEEDS_HOSTING,
                act: Act::GoToThisPc
            }),
            false
        )
    );
    let mut no_screen = running("vacant");
    if let HostState::Running(host) = &mut no_screen {
        host.permissions = Some(HostPermissions {
            screen_recording: Grant::NotGranted,
            accessibility: Grant::Granted,
        });
    }
    assert_eq!(
        gate(signed_in(no_screen), Some(true)),
        (
            Some(GuestGate::NeedsScreenRecording {
                sentence: words::GUEST_NEEDS_SCREEN_RECORDING,
                act: Act::GoToThisPc
            }),
            false
        )
    );
    assert_eq!(gate(signed_in(running("vacant")), None), (None, true));

    let mut hub = guests();
    assert_eq!(
        hub.act(PAGE, Act::GoToThisPc, "", ""),
        [Job::ShowPage(Page::ThisPc)]
    );
}

/// A small, fixed pseudo-random sequence, so a failure replays.
struct Dice(u64);

impl Dice {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

/// One thing that can happen to the hub.
#[derive(Clone, Debug)]
enum Step {
    Act(Act),
    /// The clock moves on by this many milliseconds, or back.
    Forward(u64),
    Back(u64),
    Outcome(fn() -> Outcome),
    Opened(Page),
    Left,
    Password,
}

fn steps() -> Vec<Step> {
    let ids = ["g1", "g2", "g3"];
    let mut acts = vec![
        Act::ArmTurnOff,
        Act::ConfirmTurnOff,
        Act::CancelGuestArm,
        Act::CreateLink,
        Act::TurnOffLink,
        Act::Refresh,
        Act::GuestDuration(3),
        Act::GuestSound(true),
        Act::CopyLink,
        Act::ArmRestart,
        Act::ConfirmRestart,
    ];
    for id in ids {
        acts.push(Act::ArmRevoke(id.to_owned()));
        acts.push(Act::ConfirmRevoke(id.to_owned()));
        acts.push(Act::Revoke(id.to_owned()));
    }
    let outcomes: [fn() -> Outcome; 10] = [
        || read(signed_in(running("vacant"))),
        || read(signed_in(HostState::NotRunning)),
        || read(status(running("vacant"), None)),
        || Outcome::Answer(Request::Status, Err(Fault::Failed)),
        || listed(rows()),
        || listed(vec![row("g2", "Expired", false)]),
        || Outcome::Answer(Request::GuestLinks, Err(Fault::Failed)),
        || {
            Outcome::Guest(GuestEvent::Ready {
                url: URL.to_owned(),
            })
        },
        || {
            Outcome::Guest(GuestEvent::Ended {
                ok: true,
                line: None,
            })
        },
        || {
            Outcome::Answer(
                Request::GuestRevoke {
                    id: "g1".to_owned(),
                },
                Ok(Answer::Done(Done {
                    ok: true,
                    lines: Vec::new(),
                })),
            )
        },
    ];
    let mut steps: Vec<Step> = acts.into_iter().map(Step::Act).collect();
    for ms in [0, 1, 3_000, 30_000] {
        steps.push(Step::Forward(ms));
    }
    steps.extend([Step::Back(1), Step::Back(500)]);
    steps.extend(outcomes.into_iter().map(Step::Outcome));
    steps.extend([
        Step::Opened(PAGE),
        Step::Opened(Page::Settings),
        Step::Left,
        Step::Password,
    ]);
    steps
}

/// What the generator does next: one step, or, as often, a first press, maybe something else,
/// and a second press (now and then of another target), so the sequences reach fires.
fn pick(dice: &mut Dice, steps: &[Step]) -> Vec<Step> {
    if dice.below(2) == 0 {
        return vec![steps[dice.below(steps.len())].clone()];
    }
    let targets = [
        ArmTarget::TurnOff,
        ArmTarget::Revoke("g1".to_owned()),
        ArmTarget::Revoke("g2".to_owned()),
        ArmTarget::Revoke("g3".to_owned()),
    ];
    let target = targets[dice.below(targets.len())].clone();
    let second = if dice.below(5) == 0 {
        targets[dice.below(targets.len())].clone()
    } else {
        target.clone()
    };
    let mut picked = vec![Step::Act(arm_act(&target))];
    if dice.below(2) == 0 {
        picked.push(steps[dice.below(steps.len())].clone());
    }
    picked.push(Step::Act(match second {
        ArmTarget::TurnOff => Act::ConfirmTurnOff,
        ArmTarget::Revoke(id) => Act::ConfirmRevoke(id),
    }));
    picked
}

/// The target a destructive guest job acts on, if `job` is one.
fn acted_on(job: &Job) -> Option<ArmTarget> {
    match job {
        Job::StopGuest => Some(ArmTarget::TurnOff),
        Job::Ask(Request::GuestRevoke { id }) => Some(ArmTarget::Revoke(id.clone())),
        _ => None,
    }
}

/// The trust rule, over many generated sequences of acts, reads, events, page changes and clock
/// moves: no link is turned off or revoked except by the confirmation of its own target, with a
/// standing first press and no disarming act, page change or saved field since. The one exception
/// is the stalled stop's Retry (Turn Off Link while a turn-off already confirmed is under way),
/// which sends the stop again.
#[test]
fn no_link_is_turned_off_or_revoked_but_by_its_own_confirmation() {
    let steps = steps();
    let mut dice = Dice(0x5eed_9e37_79b9_7f4a);
    let mut fired_count = 0;
    for run in 0..400 {
        let mut hub = guests();
        let mut now: u64 = 0;
        let mut pressed: Option<ArmTarget> = None;
        let picked: Vec<Step> = (0..40).flat_map(|_| pick(&mut dice, &steps)).collect();
        for (turn, step) in picked.into_iter().enumerate() {
            let was_stopping = hub.is_stopping_link();
            let jobs = match &step {
                Step::Act(act) => {
                    hub.set_clock(now);
                    hub.act(PAGE, act.clone(), "", "")
                }
                Step::Forward(ms) => {
                    now += ms;
                    hub.set_clock(now);
                    Vec::new()
                }
                Step::Back(ms) => {
                    now = now.saturating_sub(*ms);
                    hub.set_clock(now);
                    Vec::new()
                }
                Step::Outcome(outcome) => hub.outcome(PAGE, outcome()),
                Step::Opened(page) => hub.opened(*page),
                Step::Left => {
                    hub.left();
                    Vec::new()
                }
                Step::Password => hub.set_password(PAGE, "secret", "secret"),
            };
            let what = format!("run {run} turn {turn}: {step:?} gave {jobs:?}");
            for target in jobs.iter().filter_map(acted_on) {
                let is_retry = target == ArmTarget::TurnOff
                    && matches!(step, Step::Act(Act::TurnOffLink))
                    && was_stopping;
                if is_retry {
                    continue;
                }
                let Step::Act(act) = &step else {
                    panic!("only a press acts: {what}");
                };
                let expected = match &target {
                    ArmTarget::TurnOff => Act::ConfirmTurnOff,
                    ArmTarget::Revoke(id) => Act::ConfirmRevoke(id.clone()),
                };
                assert_eq!(*act, expected, "{what}");
                let Some(armed) = &pressed else {
                    panic!("no first press stood: {what}");
                };
                assert_eq!(*armed, target, "{what}");
                fired_count += 1;
            }
            match &step {
                Step::Act(act) => {
                    pressed = match act {
                        Act::ArmTurnOff => Some(ArmTarget::TurnOff),
                        Act::ArmRevoke(id) => Some(ArmTarget::Revoke(id.clone())),
                        _ => None,
                    };
                    if pressed.is_some() || *act == Act::CancelGuestArm {
                        assert!(
                            jobs.is_empty(),
                            "a first press or Cancel asks nothing: {what}"
                        );
                    }
                }
                Step::Opened(_) | Step::Left | Step::Password => pressed = None,
                Step::Forward(_) | Step::Back(_) | Step::Outcome(_) => {}
            }
        }
    }
    assert!(
        fired_count > 50,
        "the sequences reach a fire: {fired_count}"
    );
}

/// Guest link microphone forwarding defaults off, cannot be enabled while Allow control is off,
/// resets to off whenever Allow control turns off, and forwards `mic: true` only when both
/// control and microphone are enabled.
#[test]
fn guest_microphone_toggle_requires_control_resets_when_control_turns_off_and_forwards_mic() {
    let mut hub = guests();
    assert_eq!(hub.guest_view().options.mic, Some(false));
    // Turning mic on while control is off has no effect.
    press(&mut hub, 0, Act::GuestMic(true));
    assert_eq!(hub.guest_view().options.mic, Some(false));
    let mic_block = hub
        .blocks(PAGE)
        .into_iter()
        .find_map(|block| match block {
            Block::Card {
                title,
                note,
                controls,
                ..
            } if title == rdx_words::mic::GUEST_MIC_LABEL => Some((note, controls)),
            _ => None,
        })
        .expect("guest mic switch");
    assert_eq!(mic_block.0.as_deref(), Some(rdx_words::mic::GUEST_MIC_NOTE));
    assert_eq!(
        mic_block.1,
        vec![Control::Switch {
            act: Act::GuestMic(false),
            on: false,
            enabled: false,
        }]
    );

    // Enable control, enable mic, verify disarming a standing arm on toggle and forwarding on create.
    press(&mut hub, 10, Act::GuestControl(true));
    arm(&mut hub, 20, Act::ArmRevoke("g1".to_owned()));
    assert!(hub.guest_view().arm.is_some());
    press(&mut hub, 30, Act::GuestMic(true));
    assert!(
        hub.guest_view().arm.is_none(),
        "toggling mic disarms any standing confirmation"
    );
    assert_eq!(hub.guest_view().options.mic, Some(true));

    assert_eq!(
        press(&mut hub, 100, Act::CreateLink),
        [Job::Guest {
            seconds: Some(words::GUEST_DURATIONS[1]),
            input: true,
            audio: false,
            mic: true,
        }]
    );

    // Unchecking control clears guest_mic so re-enabling control later keeps mic off.
    let mut reset_hub = guests();
    press(&mut reset_hub, 0, Act::GuestControl(true));
    press(&mut reset_hub, 10, Act::GuestMic(true));
    assert_eq!(reset_hub.guest_view().options.mic, Some(true));
    press(&mut reset_hub, 20, Act::GuestControl(false));
    assert_eq!(reset_hub.guest_view().options.mic, Some(false));
    press(&mut reset_hub, 30, Act::GuestControl(true));
    assert_eq!(
        reset_hub.guest_view().options.mic,
        Some(false),
        "re-enabling control must not silently re-enable microphone"
    );
}

/// When a host status reports neither virtual_mic nor host_mic (e.g. Windows), the Guest Links
/// microphone switch is hidden from both GuestView and blocks, Act::GuestMic cannot enable it,
/// and created guest links always send `mic: false`.
#[test]
fn guest_microphone_is_hidden_and_always_false_when_host_mic_is_unsupported() {
    let win_no_mic = Status {
        platform: "windows".to_owned(),
        host_mic: None,
        virtual_mic: None,
        ..signed_in(running("vacant"))
    };
    let mut hub = Hub::new().with_guest_arming();
    hub.opened(PAGE);
    hub.outcome(PAGE, read(win_no_mic.clone()));
    hub.outcome(PAGE, listed(rows()));
    let unlocked = Answer::AccountPlan(plan(PlanTier::Standard, true));
    hub.outcome(PAGE, Outcome::Answer(Request::AccountPlan, Ok(unlocked)));

    assert_eq!(hub.guest_view().options.mic, None);
    let blocks = hub.blocks(PAGE);
    assert!(
        !blocks
            .iter()
            .any(|block| matches!(block, Block::Card { title, .. } if title == rdx_words::mic::GUEST_MIC_LABEL)),
        "expected Guest microphone card to be omitted"
    );
    assert!(
        !controls(&blocks)
            .iter()
            .any(|control| matches!(control.act(), Act::GuestMic(_))),
        "expected no GuestMic switch control"
    );

    press(&mut hub, 0, Act::GuestControl(true));
    press(&mut hub, 10, Act::GuestMic(true));
    assert_eq!(hub.guest_view().options.mic, None);
    assert_eq!(
        press(&mut hub, 20, Act::CreateLink),
        [Job::Guest {
            seconds: Some(words::GUEST_DURATIONS[1]),
            input: true,
            audio: false,
            mic: false,
        }]
    );

    let mut plain = with(PAGE, win_no_mic);
    plain.act(PAGE, Act::GuestControl(true), "", "");
    plain.act(PAGE, Act::GuestMic(true), "", "");
    assert_eq!(
        plain.act(PAGE, Act::CreateLink, "", ""),
        [Job::Guest {
            seconds: Some(words::GUEST_DURATIONS[1]),
            input: true,
            audio: false,
            mic: false,
        }]
    );
}

/// An elevated Windows host cannot grant guest pointer/keyboard control, so the hub keeps control
/// and microphone off, explains why on the control card, and still lets a view-only (or sound)
/// link be created.
#[test]
fn elevated_host_disables_guest_control_and_allows_view_only_link() {
    let mut hub = guests();
    press(&mut hub, 0, Act::GuestControl(true));
    press(&mut hub, 10, Act::GuestMic(true));
    press(&mut hub, 20, Act::GuestSound(true));
    assert!(hub.guest_view().options.input);
    assert_eq!(hub.guest_view().options.mic, Some(true));

    let mut host = running("vacant");
    if let HostState::Running(running) = &mut host {
        running.elevated = Some(true);
    }
    hub.outcome(PAGE, read(signed_in(host)));

    let view = hub.guest_view();
    assert!(view.options.is_host_elevated);
    assert!(!view.options.input);
    assert_eq!(view.options.mic, Some(false));
    assert!(view.options.audio);
    assert!(view.can_arm_create);

    press(&mut hub, 30, Act::GuestControl(true));
    press(&mut hub, 40, Act::GuestMic(true));
    assert!(!hub.guest_view().options.input);
    assert_eq!(hub.guest_view().options.mic, Some(false));

    let control_block = hub
        .blocks(PAGE)
        .into_iter()
        .find_map(|block| match block {
            Block::Card {
                title,
                note,
                controls,
                ..
            } if title == words::GUEST_CONTROL => Some((note, controls)),
            _ => None,
        })
        .expect("guest control switch");
    assert_eq!(
        control_block.0.as_deref(),
        Some(words::GUEST_CONTROL_ELEVATED_NOTE)
    );
    assert_eq!(
        control_block.1,
        vec![Control::Switch {
            act: Act::GuestControl(false),
            on: false,
            enabled: false,
        }]
    );

    assert_eq!(
        press(&mut hub, 100, Act::CreateLink),
        [Job::Guest {
            seconds: Some(words::GUEST_DURATIONS[1]),
            input: false,
            audio: true,
            mic: false,
        }]
    );
}
