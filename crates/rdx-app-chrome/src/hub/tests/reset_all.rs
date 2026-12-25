//! Reset Quality for Every Device asked twice on the Settings page: arming opens inline
//! confirmation immediately and asks the bridge nothing; confirming sends the reset once; Cancel,
//! leaving the page, or any other action disarms; the one-press act does nothing in such a hub;
//! and what the reset came to is the page's to say, never a toast. A plain hub keeps the question
//! and the toast.

use super::*;

const PAGE: Page = Page::Settings;

/// A Settings hub that asks twice before it resets, whose status shows a host, at clock 0.
pub(super) fn resets() -> Hub {
    let mut hub = Hub::with_settings_hosting().with_reset_all_arming();
    hub.opened(PAGE);
    hub.outcome(
        PAGE,
        Outcome::Answer(
            Request::Status,
            Ok(Answer::Status(Box::new(status(running("vacant"), None)))),
        ),
    );
    hub
}

fn press(hub: &mut Hub, at: u64, act: Act) -> Vec<Job> {
    hub.set_clock(at);
    hub.act(PAGE, act, "", "")
}

fn arm(hub: &mut Hub, at: u64) {
    assert!(
        press(hub, at, Act::ArmResetAll).is_empty(),
        "arming asks nothing"
    );
}

fn reset() -> Job {
    Job::Ask(Request::QualityResetAll)
}

fn resets_quality(jobs: &[Job]) -> bool {
    jobs.contains(&reset())
}

fn idle(can_arm: bool) -> ResetAllView {
    ResetAllView {
        stage: ResetAllStage::Idle { can_arm },
        result: None,
    }
}

fn done(ok: bool, lines: &[&str]) -> Result<Answer, Fault> {
    Ok(Answer::Done(Done {
        ok,
        lines: lines.iter().map(|line| (*line).to_owned()).collect(),
    }))
}

/// A hub whose reset was sent and answered with `answer`.
fn answered(answer: Result<Answer, Fault>) -> Hub {
    let mut hub = resets();
    arm(&mut hub, 0);
    assert_eq!(press(&mut hub, 0, Act::ConfirmResetAll), [reset()]);
    hub.outcome(PAGE, Outcome::Answer(Request::QualityResetAll, answer));
    hub
}

/// The first press sends nothing and shows inline confirmation immediately (no settle lockout and
/// no timeout); confirming sends the reset once.
#[test]
fn arming_sends_nothing_and_confirming_resets_immediately_once() {
    let mut hub = resets();
    assert_eq!(hub.reset_all_view(), idle(true));
    arm(&mut hub, 1_000);
    let armed = ResetAllView {
        stage: ResetAllStage::Armed,
        result: None,
    };
    assert_eq!(hub.reset_all_view(), armed);
    assert_eq!(hub.wake_in(1_000), None);
    assert_eq!(press(&mut hub, 1_000, Act::ConfirmResetAll), [reset()]);
    assert_eq!(
        hub.reset_all_view(),
        ResetAllView {
            stage: ResetAllStage::Resetting,
            result: None
        }
    );
    assert!(
        press(&mut hub, 1_000, Act::ConfirmResetAll).is_empty(),
        "one shot"
    );

    // Confirmation does not time out if the user takes their time.
    let mut patient = resets();
    arm(&mut patient, 0);
    patient.set_clock(60_000);
    assert_eq!(patient.reset_all_view(), armed);
    assert_eq!(press(&mut patient, 60_000, Act::ConfirmResetAll), [reset()]);
}

/// Something that happens to an armed hub, by name, and whether that hub also asks twice before
/// its host acts: a host act's first press arms nothing in a hub that does not.
type Disarm = (&'static str, bool, Box<dyn Fn(&mut Hub)>);

/// Everything that takes the arm away leaves a later second press sending nothing: Cancel, any
/// other control (Restart Hosting's, a guest link's and a host act's arms among them, Set
/// Password…'s included), a page shown or left, and a password or a pairing name saved.
#[test]
fn every_disarm_leaves_a_later_second_press_sending_nothing() {
    let disarms: Vec<Disarm> = vec![
        (
            "Cancel",
            false,
            Box::new(|hub| drop(press(hub, 100, Act::CancelResetAll))),
        ),
        (
            "Refresh",
            false,
            Box::new(|hub| drop(press(hub, 100, Act::Refresh))),
        ),
        (
            "Restart Hosting's arm",
            false,
            Box::new(|hub| drop(press(hub, 100, Act::ArmRestart))),
        ),
        (
            "a guest link's arm",
            false,
            Box::new(|hub| drop(press(hub, 100, Act::ArmRevoke("g1".to_owned())))),
        ),
        (
            "a host act's arm",
            true,
            Box::new(|hub| drop(press(hub, 100, Act::ArmHost(HostArm::StopHosting)))),
        ),
        ("opened", false, Box::new(|hub| drop(hub.opened(PAGE)))),
        ("left", false, Box::new(|hub| hub.left())),
        (
            "a password saved",
            false,
            Box::new(|hub| {
                let sent = hub.set_password(PAGE, "secret", "secret");
                let [Job::Ask(request)] = sent.as_slice() else {
                    panic!("{sent:?}");
                };
                drop(hub.outcome(PAGE, Outcome::Answer(request.clone(), done(true, &[]))));
            }),
        ),
        (
            "a pairing name saved",
            false,
            Box::new(|hub| drop(hub.set_pairing_name("Desk"))),
        ),
    ];
    let mut control = resets();
    arm(&mut control, 0);
    assert!(resets_quality(&press(
        &mut control,
        0,
        Act::ConfirmResetAll
    )));
    for (name, is_host_armed, disarm) in disarms {
        let mut hub = if is_host_armed {
            resets().with_host_arming()
        } else {
            resets()
        };
        arm(&mut hub, 0);
        disarm(&mut hub);
        assert_eq!(
            hub.reset_all_view().stage,
            ResetAllStage::Idle { can_arm: true },
            "{name}"
        );
        let jobs = press(&mut hub, 100, Act::ConfirmResetAll);
        assert!(!resets_quality(&jobs), "{name}: {jobs:?}");
    }
}

/// Arming Reset All takes a standing Restart Hosting, guest link or host act arm away, as any
/// other control does.
#[test]
fn arming_the_reset_takes_the_other_arms_away() {
    let mut hub = Hub::with_settings_hosting()
        .with_guest_arming()
        .with_host_arming()
        .with_reset_all_arming();
    hub.opened(PAGE);
    let signed_in = status(running("vacant"), Some("owner@example.com"));
    hub.outcome(
        PAGE,
        Outcome::Answer(Request::Status, Ok(Answer::Status(Box::new(signed_in)))),
    );
    hub.outcome(
        PAGE,
        Outcome::Answer(
            Request::GuestLinks,
            Ok(Answer::GuestLinks(GuestLinks {
                links: vec![GuestLinkRow {
                    id: "g1".to_owned(),
                    computer: "Desk g1".to_owned(),
                    access: "View".to_owned(),
                    made: "today".to_owned(),
                    expires: "in 1 hour".to_owned(),
                    last_used: "-".to_owned(),
                    status: "Active".to_owned(),
                    is_live: true,
                }],
                lines: Vec::new(),
            })),
        ),
    );

    assert!(press(&mut hub, 0, Act::ArmRestart).is_empty());
    assert_eq!(hub.restart_view(), RestartView::Armed);
    arm(&mut hub, 100);
    assert_eq!(hub.restart_view(), RestartView::Ready);
    assert!(press(&mut hub, 100, Act::ConfirmRestart).is_empty());

    assert!(press(&mut hub, 1_000, Act::ArmRevoke("g1".to_owned())).is_empty());
    assert!(hub.guest_view().arm.is_some());
    arm(&mut hub, 1_100);
    assert_eq!(hub.guest_view().arm, None);
    let jobs = press(&mut hub, 1_100, Act::ConfirmRevoke("g1".to_owned()));
    assert!(
        !jobs
            .iter()
            .any(|job| matches!(job, Job::Ask(Request::GuestRevoke { .. }))),
        "{jobs:?}"
    );

    let stands = |hub: &Hub| {
        hub.blocks(Page::ThisPc)
            .iter()
            .any(|block| matches!(block, Block::Armed(_)))
    };
    let stop = HostArm::StopHosting;
    assert!(press(&mut hub, 2_000, Act::ArmHost(stop.clone())).is_empty());
    assert!(stands(&hub));
    arm(&mut hub, 2_100);
    assert!(!stands(&hub));
    let jobs = press(&mut hub, 2_100, Act::ConfirmHost(stop));
    assert!(
        !jobs
            .iter()
            .any(|job| matches!(job, Job::Ask(Request::Host { .. }))),
        "{jobs:?}"
    );
}

/// Nothing arms or resets while another change is under way, and while the reset is under way
/// nothing arms again and other changes wait for it. A second press that was never armed sends
/// nothing.
#[test]
fn nothing_arms_or_resets_beside_another_change() {
    let mut hub = resets();
    assert!(press(&mut hub, 0, Act::ConfirmResetAll).is_empty());

    let lan = Request::Setting {
        setting: HostSetting::Lan,
        on: true,
    };
    let mut busy = resets();
    assert_eq!(press(&mut busy, 0, Act::Lan(true)), [Job::Ask(lan.clone())]);
    assert_eq!(busy.reset_all_view(), idle(false));
    arm(&mut busy, 0);
    assert_eq!(busy.reset_all_view(), idle(false));
    let took = Answer::Setting {
        took: HostTook::Confirmed,
    };
    busy.outcome(PAGE, Outcome::Answer(lan, Ok(took)));
    assert!(press(&mut busy, 0, Act::ConfirmResetAll).is_empty());

    let mut resetting = resets();
    arm(&mut resetting, 0);
    assert_eq!(press(&mut resetting, 0, Act::ConfirmResetAll), [reset()]);
    arm(&mut resetting, 1_000);
    assert_eq!(resetting.reset_all_view().stage, ResetAllStage::Resetting);
    assert!(press(&mut resetting, 1_000, Act::ConfirmResetAll).is_empty());
    assert!(press(&mut resetting, 2_000, Act::Lan(true)).is_empty());
}

/// In a hub that asks twice the one-press Reset Quality for Every Device does nothing; a plain
/// hub keeps it behind its question, tells its answer in a toast, and takes the two presses as
/// nothing.
#[test]
fn the_one_press_reset_does_nothing_where_the_hub_asks_twice() {
    let mut hub = resets();
    assert!(press(&mut hub, 0, Act::ResetAllQuality).is_empty());
    assert_eq!(hub.reset_all_view(), idle(true));

    for mut plain in [Hub::new(), Hub::with_settings_hosting()] {
        assert!(Hub::question(&Act::ResetAllQuality).is_some());
        assert!(plain.act(PAGE, Act::ArmResetAll, "", "").is_empty());
        assert!(plain.act(PAGE, Act::ConfirmResetAll, "", "").is_empty());
        assert_eq!(plain.act(PAGE, Act::ResetAllQuality, "", ""), [reset()]);
        plain.outcome(
            PAGE,
            Outcome::Answer(Request::QualityResetAll, done(true, &["Reset."])),
        );
        assert_eq!(
            told_of(&mut plain),
            [(words::RESET_ALL_QUALITY_DONE.to_owned(), true)]
        );
        assert_eq!(plain.reset_all_view().result, None);
    }
}

/// Whatever the reset's answer, it is the page's result in the app's own words (never raw CLI
/// lines), said once there and never in a toast, and the next change may go.
#[test]
fn the_answer_is_the_pages_result_and_is_not_told() {
    let cases = [
        (
            done(true, &["One.", "Two."]),
            true,
            words::RESET_ALL_QUALITY_DONE.to_owned(),
        ),
        (
            done(false, &["Not reset."]),
            false,
            words::RESET_ALL_QUALITY_FAILED.to_owned(),
        ),
        // A reset that said nothing is still said in one sentence: done, or that it failed.
        (
            done(true, &[]),
            true,
            words::RESET_ALL_QUALITY_DONE.to_owned(),
        ),
        (
            done(false, &[]),
            false,
            words::RESET_ALL_QUALITY_FAILED.to_owned(),
        ),
        (
            Ok(Answer::Refused {
                sentence: "Refused here.".to_owned(),
            }),
            false,
            "Refused here.".to_owned(),
        ),
        (
            Ok(Answer::Hosting { fault: None }),
            false,
            Fault::Failed.sentence(),
        ),
        (Err(Fault::Failed), false, Fault::Failed.sentence()),
    ];
    for (answer, ok, sentence) in cases {
        let mut hub = answered(answer);
        assert_eq!(
            hub.reset_all_view(),
            ResetAllView {
                stage: ResetAllStage::Idle { can_arm: true },
                result: Some(ResetAllResult {
                    ok,
                    sentence: sentence.clone()
                }),
            },
            "{sentence}"
        );
        assert!(told_of(&mut hub).is_empty(), "{sentence}");
        let jobs = press(&mut hub, 20_000, Act::Lan(true));
        assert!(!jobs.is_empty(), "{sentence}: the next change goes");
    }
}

/// The result stays beside other controls, and goes with a new arm or a page shown or left.
#[test]
fn the_result_stays_until_a_new_arm_or_the_page_changes() {
    let has_result = |hub: &Hub| hub.reset_all_view().result.is_some();
    let mut hub = answered(done(true, &["Reset."]));
    press(&mut hub, 20_000, Act::Refresh);
    assert!(has_result(&hub), "Refresh keeps it");
    arm(&mut hub, 20_000);
    assert!(!has_result(&hub), "a new arm");

    let mut opened = answered(done(true, &["Reset."]));
    opened.opened(PAGE);
    assert!(!has_result(&opened), "opened");

    let mut left = answered(done(true, &["Reset."]));
    left.left();
    assert!(!has_result(&left), "left");
}
