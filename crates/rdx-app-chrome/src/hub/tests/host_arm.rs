//! This PC and Computers asked twice for destructive actions: stopping hosting, forgetting a
//! pairing, resetting a paired host's quality or updating its RDX, and removing the connection
//! password require an inline confirmation (immediately enabled, no timeout) while the last good
//! reads make the action possible. Setting a connection password acts directly. Arming asks the
//! bridge nothing, Cancel/leaving/any other action/impossible target disarms, and destructive
//! one-press acts do nothing in such a hub. A Computers row's Update Its RDX… and Reset Quality
//! Settings…, in its device sheet, follow the same rules by the machine's names on the tailnet.

use rdx_control::app_bridge::Pairing;
use rdx_viewer_core::facade::{DeviceGlyph, DeviceGroup, DeviceRow, DeviceStatus, Target};

use super::*;

const PAGE: Page = Page::ThisPc;
const PASSWORD: &str = "correct horse";

/// The hub the interface makes.
fn arming() -> Hub {
    Hub::with_settings_hosting()
        .with_guest_arming()
        .with_host_arming()
        .with_reset_all_arming()
}

/// A signed-in status with Web Connect on and the connection password `set` or not.
fn web(host: HostState, set: bool) -> Status {
    let mut state = status(host, Some("owner@example.com"));
    state.web_password = Some(WebPasswordState {
        set,
        line: "A password is set.".to_owned(),
    });
    state
}

fn read(status: Status) -> Outcome {
    Outcome::Answer(Request::Status, Ok(Answer::Status(Box::new(status))))
}

fn listed(pairings: Vec<Pairing>) -> Outcome {
    Outcome::Answer(
        Request::Pairings,
        Ok(Answer::Pairings(Pairings {
            pairings,
            lines: Vec::new(),
        })),
    )
}

/// A device that joins this computer, a host this computer joins, one whose pairing did not
/// finish, and one that was forgotten.
fn pairings() -> Vec<Pairing> {
    vec![
        pairing("v1", "controls_this_computer", "paired"),
        pairing("h1", "joinable_host", "paired"),
        pairing("h2", "joinable_host", "pending"),
        pairing("f1", "joinable_host", "forgotten"),
    ]
}

fn stopping() -> HostState {
    let mut state = running("vacant");
    if let HostState::Running(host) = &mut state {
        host.start = HostStart::Stopping;
    }
    state
}

/// An arming hub on This PC whose host runs with a password set and whose pairings are
/// [`pairings`], at clock 0.
fn this_pc() -> Hub {
    let mut hub = arming();
    hub.opened(PAGE);
    hub.outcome(PAGE, read(web(running("vacant"), true)));
    hub.outcome(PAGE, listed(pairings()));
    hub
}

/// The name a Computers row shows for its machine: one given on this computer.
const SHOWN: &str = "Desk";

/// A Computers row of a Tailscale machine that a click joins as `studio-ts` and `rdx quality`
/// knows by its own name, `studio`.
fn tailscale_row() -> DeviceRow {
    DeviceRow {
        id: "tailscale:node-a".to_owned(),
        name: "studio".to_owned(),
        group: DeviceGroup::Tailscale,
        glyph: DeviceGlyph::Mac,
        status: DeviceStatus::Available,
        status_label: "Available".to_owned(),
        route: None,
        note: None,
        refusal: None,
        addresses: Vec::new(),
        target: Some(Target::Tailscale {
            device: "studio-ts".to_owned(),
        }),
        can_pair: false,
    }
}

/// [`tailscale_row`]'s Update Its RDX… and Reset Quality Settings….
fn update_device() -> HostArm {
    HostArm::UpdateDevice("studio-ts".to_owned())
}

fn reset_device() -> HostArm {
    HostArm::ResetDeviceQuality("studio".to_owned())
}

fn is_device(target: &HostArm) -> bool {
    matches!(
        target,
        HostArm::UpdateDevice(_) | HostArm::ResetDeviceQuality(_)
    )
}

/// Where `target`'s armed block stands: a Computers row's in its device sheet, the rest on This
/// PC.
fn shown_blocks(hub: &Hub, target: &HostArm) -> Vec<Block> {
    if is_device(target) {
        hub.device_blocks(&tailscale_row(), SHOWN)
    } else {
        hub.blocks(PAGE)
    }
}

fn targets() -> Vec<HostArm> {
    vec![
        HostArm::StopHosting,
        HostArm::Forget("v1".to_owned()),
        HostArm::Forget("h1".to_owned()),
        HostArm::ResetQuality("h1".to_owned()),
        HostArm::UpdateHost("h1".to_owned()),
        HostArm::RemovePassword,
        update_device(),
        reset_device(),
    ]
}

fn press(hub: &mut Hub, at: u64, act: Act) -> Vec<Job> {
    hub.set_clock(at);
    hub.act(PAGE, act, "", "")
}

/// A first press of `target` at `at`, as the window sends it.
fn arm_at(hub: &mut Hub, at: u64, target: &HostArm) -> Vec<Job> {
    press(hub, at, Act::ArmHost(target.clone()))
}

fn arm(hub: &mut Hub, at: u64, target: &HostArm) {
    assert!(arm_at(hub, at, target).is_empty(), "arming asks nothing");
}

/// A second press of `target` at `at`, as the window sends it.
fn confirm(hub: &mut Hub, at: u64, target: &HostArm) -> Vec<Job> {
    press(hub, at, Act::ConfirmHost(target.clone()))
}

/// The request `target`'s second press sends.
fn request_of(target: &HostArm) -> Request {
    match target {
        HostArm::StopHosting => Request::Host {
            action: HostAction::Stop,
        },
        HostArm::Forget(id) => Request::PairingForget { id: id.clone() },
        HostArm::ResetQuality(id) => Request::QualityReset { device: id.clone() },
        HostArm::UpdateHost(id) => Request::RemoteUpdate {
            machine: id.clone(),
            check: false,
        },
        HostArm::RemovePassword => Request::WebPasswordClear,
        HostArm::UpdateDevice(device) => Request::RemoteUpdate {
            machine: device.clone(),
            check: false,
        },
        HostArm::ResetDeviceQuality(name) => Request::QualityReset {
            device: name.clone(),
        },
    }
}

fn fired(jobs: &[Job], target: &HostArm) -> bool {
    jobs.contains(&Job::Ask(request_of(target)))
}

/// The armed block of `blocks` and where it stands.
fn armed(blocks: &[Block]) -> Option<(usize, &Armed)> {
    blocks
        .iter()
        .enumerate()
        .find_map(|(at, block)| match block {
            Block::Armed(armed) => Some((at, &**armed)),
            _ => None,
        })
}

fn acts_of(block: &Block) -> Vec<Act> {
    let controls: Vec<Control> = match block {
        Block::Card { controls, .. }
        | Block::Buttons(controls)
        | Block::Progress { controls, .. } => controls.clone(),
        Block::Armed(armed) => armed.controls.to_vec(),
        _ => Vec::new(),
    };
    controls
        .into_iter()
        .map(|control| match control {
            Control::Switch { act, .. }
            | Control::Button { act, .. }
            | Control::Menu { act, .. } => act,
        })
        .collect()
}

/// The first press sends nothing; confirming immediately (or after a long wait, with no timeout)
/// sends its own request once. One with no arm sends nothing, and a second press fires once at
/// most.
#[test]
fn each_destructive_act_is_sent_once_by_an_immediate_second_press() {
    for target in targets() {
        let mut hub = this_pc();
        arm(&mut hub, 1_000, &target);
        assert_eq!(hub.wake_in(1_000), None, "{target:?}");
        assert_eq!(
            confirm(&mut hub, 1_000, &target),
            [Job::Ask(request_of(&target))],
            "{target:?}"
        );
        assert!(
            confirm(&mut hub, 1_000, &target).is_empty(),
            "{target:?}: one shot"
        );

        let mut patient = this_pc();
        arm(&mut patient, 1_000, &target);
        patient.set_clock(1_000 + 60_000);
        assert!(
            armed(&shown_blocks(&patient, &target)).is_some(),
            "{target:?}: no timeout"
        );
        assert!(
            fired(&confirm(&mut patient, 1_000 + 60_000, &target), &target),
            "{target:?}"
        );

        let mut unarmed = this_pc();
        assert!(confirm(&mut unarmed, 0, &target).is_empty(), "{target:?}");
    }
}

/// A second press acts only for the target that was armed: one for another target, or for the
/// same act on another pairing, sends nothing and takes the arm away.
#[test]
fn a_second_press_acts_only_for_the_target_that_was_armed() {
    for armed_target in targets() {
        for pressed in targets() {
            if pressed == armed_target {
                continue;
            }
            let mut hub = this_pc();
            arm(&mut hub, 0, &armed_target);
            let jobs = confirm(&mut hub, 0, &pressed);
            assert!(
                jobs.is_empty(),
                "{armed_target:?} then {pressed:?}: {jobs:?}"
            );
            let jobs = confirm(&mut hub, 0, &armed_target);
            assert!(
                jobs.is_empty(),
                "{armed_target:?} then {pressed:?}: {jobs:?}"
            );
        }
    }
}

/// Something that happens to an armed hub, by name.
type Disarm = (&'static str, Box<dyn Fn(&mut Hub)>);

/// What takes any arm away: a page shown or left, any other control (a guest link's, Restart
/// Hosting's and Reset All's among them, and another first press), Cancel, a password or a
/// pairing name saved.
fn disarms(target: &HostArm) -> Vec<Disarm> {
    let other = if *target == HostArm::StopHosting {
        HostArm::Forget("h1".to_owned())
    } else {
        HostArm::StopHosting
    };
    vec![
        ("opened This PC", Box::new(|hub| drop(hub.opened(PAGE)))),
        (
            "opened Computers",
            Box::new(|hub| drop(hub.opened(Page::Devices))),
        ),
        ("left", Box::new(|hub| hub.left())),
        (
            "Refresh",
            Box::new(|hub| drop(press(hub, 1_100, Act::Refresh))),
        ),
        (
            "Cancel",
            Box::new(|hub| drop(press(hub, 1_100, Act::CancelHostArm))),
        ),
        (
            "a guest link's first press",
            Box::new(|hub| drop(press(hub, 1_100, Act::ArmRevoke("g1".to_owned())))),
        ),
        (
            "Restart Hosting's first press",
            Box::new(|hub| drop(press(hub, 1_100, Act::ArmRestart))),
        ),
        (
            "Restart Hosting's Cancel",
            Box::new(|hub| drop(press(hub, 1_100, Act::CancelRestart))),
        ),
        (
            "Reset All's first press",
            Box::new(|hub| drop(press(hub, 1_100, Act::ArmResetAll))),
        ),
        (
            "another first press",
            Box::new(move |hub| drop(press(hub, 1_100, Act::ArmHost(other.clone())))),
        ),
        (
            "a rename shown",
            Box::new(|hub| drop(press(hub, 1_100, Act::RenamePairing("v1".to_owned())))),
        ),
        (
            "a pairing name saved",
            Box::new(|hub| drop(hub.set_pairing_name("Desk"))),
        ),
        (
            "a password saved",
            Box::new(|hub| {
                let sent = hub.set_password(PAGE, PASSWORD, PASSWORD);
                let [Job::Ask(request)] = sent.as_slice() else {
                    panic!("{sent:?}");
                };
                drop(hub.outcome(PAGE, Outcome::Answer(request.clone(), done())));
            }),
        ),
    ]
}

/// What makes `target` impossible for a moment, by name: a read that, once undone by one that
/// makes it possible again, must still leave no arm.
fn impossible(target: &HostArm) -> Vec<Disarm> {
    let failed_status: Disarm = (
        "a failed status read",
        Box::new(|hub| {
            drop(hub.outcome(PAGE, Outcome::Answer(Request::Status, Err(Fault::Failed))))
        }),
    );
    let failed_pairings: Disarm = (
        "a failed pairings read",
        Box::new(|hub| {
            drop(hub.outcome(PAGE, Outcome::Answer(Request::Pairings, Err(Fault::Failed))))
        }),
    );
    let without = |id: &str| -> Disarm {
        let id = id.to_owned();
        (
            "the pairing left the list",
            Box::new(move |hub| {
                let rest = pairings().into_iter().filter(|p| p.id != id).collect();
                drop(hub.outcome(PAGE, listed(rest)));
            }),
        )
    };
    let as_status = |name: &'static str, id: &str, status: &'static str| -> Disarm {
        let id = id.to_owned();
        (
            name,
            Box::new(move |hub| {
                let changed = pairings()
                    .into_iter()
                    .map(|mut p| {
                        if p.id == id {
                            p.status = status.to_owned();
                        }
                        p
                    })
                    .collect();
                drop(hub.outcome(PAGE, listed(changed)));
            }),
        )
    };
    let shows = |name: &'static str, status: fn() -> Status| -> Disarm {
        (
            name,
            Box::new(move |hub| drop(hub.outcome(PAGE, read(status())))),
        )
    };
    match target {
        HostArm::StopHosting => vec![
            shows("not hosting", || web(HostState::NotRunning, true)),
            shows("stopping", || web(stopping(), true)),
            failed_status,
        ],
        HostArm::Forget(id) => vec![
            without(id),
            as_status("forgotten", id, "forgotten"),
            failed_pairings,
            failed_status,
        ],
        HostArm::ResetQuality(id) | HostArm::UpdateHost(id) => vec![
            without(id),
            as_status("pending", id, "pending"),
            failed_pairings,
            failed_status,
        ],
        HostArm::RemovePassword => vec![
            shows("no password", || web(running("vacant"), false)),
            shows("no Web Connect", || {
                let mut state = web(running("vacant"), true);
                state.web = None;
                state
            }),
            failed_status,
        ],
        // A row's acts rest on no read of this computer's host, a failed one included.
        HostArm::UpdateDevice(_) | HostArm::ResetDeviceQuality(_) => Vec::new(),
    }
}

/// Whatever takes the arm away leaves a later second press sending nothing, also once the
/// target is possible again: the shared disarms for every target, and for each the reads that
/// made it impossible for a moment.
#[test]
fn every_disarm_leaves_a_later_second_press_doing_nothing() {
    for target in targets() {
        let mut control = this_pc();
        arm(&mut control, 1_000, &target);
        assert!(
            fired(&confirm(&mut control, 1_000, &target), &target),
            "{target:?} without a disarm fires"
        );
        for (name, disarm) in disarms(&target).into_iter().chain(impossible(&target)) {
            let mut hub = this_pc();
            arm(&mut hub, 1_000, &target);
            drop(shown_blocks(&hub, &target));
            disarm(&mut hub);
            // What was taken away is possible again.
            hub.outcome(PAGE, read(web(running("vacant"), true)));
            hub.outcome(PAGE, listed(pairings()));
            // Another first press leaves its own arm standing, never this one.
            let second = Act::ConfirmHost(target.clone());
            let blocks = shown_blocks(&hub, &target);
            let stands =
                armed(&blocks).is_some_and(|(_, block)| block.controls[1].act() == &second);
            assert!(!stands, "{target:?}: {name}");
            let jobs = confirm(&mut hub, 1_100, &target);
            assert!(!fired(&jobs, &target), "{target:?}: {name}: {jobs:?}");
        }
    }
}

/// Nothing arms while a read it rests on failed, also where the failed read left its last
/// value standing: a stale value never makes a target possible. A Computers row's acts are the
/// exception, as they rest on no read of this computer's host (see
/// `a_failed_status_read_holds_neither_of_a_rows_acts`).
#[test]
fn a_failed_read_refuses_the_arm_while_it_stands() {
    for target in targets().into_iter().filter(|target| !is_device(target)) {
        let mut hub = this_pc();
        hub.outcome(PAGE, Outcome::Answer(Request::Status, Err(Fault::Failed)));
        arm(&mut hub, 0, &target);
        assert!(armed(&shown_blocks(&hub, &target)).is_none(), "{target:?}");
        assert!(confirm(&mut hub, 0, &target).is_empty(), "{target:?}");
    }
    for target in [
        HostArm::Forget("v1".to_owned()),
        HostArm::ResetQuality("h1".to_owned()),
        HostArm::UpdateHost("h1".to_owned()),
    ] {
        let mut hub = this_pc();
        hub.outcome(PAGE, Outcome::Answer(Request::Pairings, Err(Fault::Failed)));
        arm(&mut hub, 0, &target);
        assert!(armed(&hub.blocks(PAGE)).is_none(), "{target:?}");
        assert!(confirm(&mut hub, 0, &target).is_empty(), "{target:?}");
    }
}

/// Nothing arms beside a change under way: a request out holds every target, and its own arm
/// waits for its answer.
#[test]
fn nothing_arms_beside_a_change_under_way() {
    let lan = Request::Setting {
        setting: HostSetting::Lan,
        on: true,
    };
    let mut hub = this_pc();
    assert_eq!(press(&mut hub, 0, Act::Lan(true)), [Job::Ask(lan)]);
    for target in targets() {
        arm(&mut hub, 0, &target);
        assert!(armed(&shown_blocks(&hub, &target)).is_none(), "{target:?}");
        assert!(confirm(&mut hub, 0, &target).is_empty(), "{target:?}");
    }
}

/// The destructive acts a page could once send in one press.
fn one_press_acts() -> Vec<Act> {
    vec![
        Act::StopHosting,
        Act::Forget("v1".to_owned()),
        Act::Forget("h1".to_owned()),
        Act::ResetQuality("h1".to_owned()),
        Act::UpdateHost("h1".to_owned()),
        Act::UpdateHost("studio-ts".to_owned()),
        Act::ResetQuality("studio".to_owned()),
        Act::ClearPassword,
        Act::RestartHosting,
    ]
}

/// In a hub that asks twice, destructive one-press acts send nothing from any page; a plain hub
/// with the same reads sends each, as before.
#[test]
fn the_one_press_acts_do_nothing_where_the_hub_asks_twice() {
    let plain = || {
        let mut hub = Hub::new();
        hub.opened(PAGE);
        hub.outcome(PAGE, read(web(running("vacant"), true)));
        hub.outcome(PAGE, listed(pairings()));
        hub
    };
    for act in one_press_acts() {
        for page in Page::PANE {
            let mut hub = this_pc();
            let jobs = hub.act(page, act.clone(), "", "");
            assert!(jobs.is_empty(), "{act:?} on {page:?}: {jobs:?}");
        }
        let mut before = plain();
        let jobs = before.act(PAGE, act.clone(), "", "");
        assert!(
            jobs.iter().any(|job| matches!(job, Job::Ask(_))),
            "{act:?} in a plain hub: {jobs:?}"
        );
    }
}

/// Setting or changing the connection password acts directly even with `with_host_arming()`
/// (no second confirmation), validates matching non-empty fields, and labels the direct button
/// `Change Password` when one is already set vs `Set Password` when none is set.
#[test]
fn set_password_acts_directly_with_matching_fields_in_an_arming_hub() {
    for (is_set, expected_label) in [(true, words::CHANGE_PASSWORD), (false, words::SET_PASSWORD)] {
        let mut hub = arming();
        hub.opened(PAGE);
        hub.outcome(PAGE, read(web(running("vacant"), is_set)));
        assert!(hub.act(PAGE, Act::EditPassword, "", "").is_empty());
        let shown = controls(&hub.blocks(PAGE));
        assert!(
            matches!(
                button(&shown, expected_label),
                Some(Control::Button {
                    act: Act::SetPassword,
                    is_accent: true,
                    enabled: true,
                    ..
                })
            ),
            "is_set={is_set}: {shown:?}"
        );

        assert!(hub.set_password(PAGE, PASSWORD, "correct hose").is_empty());
        assert_eq!(
            told_of(&mut hub),
            [(words::PASSWORD_MISMATCH.to_owned(), false)]
        );
        for (first, again) in [("", ""), (PASSWORD, ""), ("", PASSWORD)] {
            assert!(hub.set_password(PAGE, first, again).is_empty());
            assert!(told_of(&mut hub).is_empty());
        }
        assert_eq!(
            hub.set_password(PAGE, PASSWORD, PASSWORD),
            [Job::Ask(Request::WebPassword {
                password: Secret::new(PASSWORD),
            })]
        );
        assert!(armed(&hub.blocks(PAGE)).is_none());
    }
}

/// A running host started `start` whose Screen Recording is not allowed, so This PC offers
/// Restart Hosting on a Mac.
fn lacking(start: HostStart) -> HostState {
    let mut state = running("vacant");
    if let HostState::Running(host) = &mut state {
        host.start = start;
        host.permissions = Some(HostPermissions {
            screen_recording: Grant::NotGranted,
            accessibility: Grant::Granted,
        });
    }
    state
}

/// A Mac's status, signed in, with Web Connect on and the password `password` (None: no state).
fn mac(host: HostState, password: Option<bool>) -> Status {
    let mut state = status(host, Some("owner@example.com"));
    state.platform = "macos".to_owned();
    state.web_password = password.map(|set| WebPasswordState {
        set,
        line: "A password is set.".to_owned(),
    });
    state
}

/// The arm a sweep leaves standing.
#[derive(Clone, Debug, PartialEq)]
enum Standing {
    Nothing,
    Host(HostArm),
    Restart,
}

/// An arming hub on This PC with `status` and [`pairings`] read, the fields shown where
/// `editing`, and `standing` pressed at clock 0.
fn swept(status: &Status, editing: bool, standing: &Standing) -> Hub {
    let mut hub = arming();
    hub.opened(PAGE);
    hub.outcome(PAGE, read(status.clone()));
    hub.outcome(PAGE, listed(pairings()));
    if editing {
        hub.act(PAGE, Act::EditPassword, "", "");
    }
    match standing {
        Standing::Nothing => {}
        Standing::Host(target) => drop(arm_at(&mut hub, 0, target)),
        Standing::Restart => drop(press(&mut hub, 0, Act::ArmRestart)),
    }
    hub
}

/// Whether `standing` may stand on a page of `status`, as This PC's rules give it: from the
/// reads alone, with nothing under way. Restart Hosting's stands in This PC's lead banner
/// whenever a background host runs.
fn may_stand(standing: &Standing, status: &Status, editing: bool) -> bool {
    let host = match &status.host {
        HostState::Running(host) => Some(host.start),
        _ => None,
    };
    let password = status.web_password.as_ref().map(|state| state.set);
    match standing {
        Standing::Nothing => false,
        Standing::Host(HostArm::StopHosting) => {
            host.is_some_and(|start| start != HostStart::Stopping)
        }
        Standing::Host(HostArm::Forget(_) | HostArm::ResetQuality(_) | HostArm::UpdateHost(_)) => {
            true
        }
        Standing::Host(HostArm::RemovePassword) => password == Some(true) && !editing,
        // A Computers row's acts stand only in that row's device sheet.
        Standing::Host(HostArm::UpdateDevice(_) | HostArm::ResetDeviceQuality(_)) => false,
        Standing::Restart => host == Some(HostStart::Background),
    }
}

/// The first press a standing arm came from.
fn arm_act(standing: &Standing) -> Act {
    match standing {
        Standing::Host(target) => Act::ArmHost(target.clone()),
        Standing::Restart => Act::ArmRestart,
        Standing::Nothing => unreachable!("nothing stands"),
    }
}

/// The destructive acts no control of an arming hub's This PC or Computers may carry.
fn is_one_press(act: &Act) -> bool {
    matches!(
        act,
        Act::StopHosting
            | Act::Forget(_)
            | Act::ResetQuality(_)
            | Act::UpdateHost(_)
            | Act::ClearPassword
            | Act::RestartHosting
    )
}

/// Across hosts that run, stop or are off, a password set, not set or not reported, its fields
/// shown or not, and each arm pressed, This PC and the Computers block of an arming hub offer no
/// destructive one-press act; an armed block stands only while its arm may, with Cancel and an
/// immediately enabled accent Confirm; and it stands in place of a single-button row or right
/// after a multi-button row / card, with nothing else on the page changed.
#[test]
fn the_pages_offer_no_one_press_act_and_an_armed_block_stands_where_its_press_was() {
    let hosts = [
        running("vacant"),
        lacking(HostStart::Background),
        lacking(HostStart::Foreground),
        stopping(),
        HostState::NotRunning,
    ];
    let mut standings = vec![Standing::Nothing, Standing::Restart];
    standings.extend(targets().into_iter().map(Standing::Host));
    let mut stood = 0;
    for host in hosts {
        for password in [None, Some(false), Some(true)] {
            let status = mac(host.clone(), password);
            for editing in [false, true] {
                for standing in &standings {
                    let case = format!("{host:?} {password:?} editing {editing} {standing:?}");
                    let stands = may_stand(standing, &status, editing);
                    stood += usize::from(stands);
                    let hub = swept(&status, editing, standing);
                    let this_pc = hub.blocks(PAGE);
                    let host_blocks = hub.host_blocks();
                    for block in this_pc.iter().chain(&host_blocks) {
                        let acts = acts_of(block);
                        assert!(!acts.iter().any(is_one_press), "{case}: {acts:?}");
                    }
                    let is_armed = |block: &Block| matches!(block, Block::Armed(_));
                    let shown = this_pc.iter().filter(|block| is_armed(block)).count();
                    assert_eq!(shown, usize::from(stands), "{case}");
                    let is_lead = *standing == Standing::Host(HostArm::StopHosting);
                    assert_eq!(
                        host_blocks.iter().any(is_armed),
                        stands && is_lead,
                        "{case}"
                    );
                    let plain = swept(&status, editing, &Standing::Nothing);
                    let unarmed = plain.blocks(PAGE);
                    let Some((at_block, block)) = armed(&this_pc) else {
                        assert_eq!(this_pc, unarmed, "{case}: nothing else changes");
                        continue;
                    };
                    check_armed(&case, standing, block);
                    let first = arm_act(standing);
                    let replaces = matches!(
                        &unarmed[at_block],
                        Block::Buttons(row) if row.len() == 1
                    ) && acts_of(&unarmed[at_block]) == [first.clone()];
                    assert_eq!(this_pc[..at_block], unarmed[..at_block], "{case}");
                    if replaces {
                        assert_eq!(this_pc[at_block + 1..], unarmed[at_block + 1..], "{case}");
                    } else {
                        assert!(acts_of(&unarmed[at_block - 1]).contains(&first), "{case}");
                        assert_eq!(this_pc[at_block + 1..], unarmed[at_block..], "{case}");
                    }
                    // On This PC, a foreground host's lead row has only Stop Hosting… (replaces);
                    // a background host's lead row has both Restart Hosting… and Stop Hosting… (inserts).
                    let holds_one = matches!(standing, Standing::Host(HostArm::StopHosting))
                        && matches!(&status.host, HostState::Running(h) if h.start != HostStart::Background);
                    assert_eq!(replaces, holds_one, "{case}: which rows hold one control");
                }
            }
        }
    }
    assert!(stood > 40, "the sweep reaches standing arms: {stood}");
}

/// An armed block's two controls: plain Cancel, then an immediately enabled accent Confirm.
fn check_armed(case: &str, standing: &Standing, block: &Armed) {
    let (cancel, second) = match standing {
        Standing::Restart => (Act::CancelRestart, Act::ConfirmRestart),
        Standing::Host(target) => (Act::CancelHostArm, Act::ConfirmHost(target.clone())),
        Standing::Nothing => unreachable!("nothing stands"),
    };
    let [Control::Button {
        act: cancel_act,
        label: cancel_label,
        is_accent: false,
        enabled: true,
        ..
    }, Control::Button {
        act: second_act,
        is_accent: true,
        enabled: true,
        ..
    }] = &block.controls
    else {
        panic!("{case}: {:?}", block.controls);
    };
    assert_eq!(cancel_act, &cancel, "{case}");
    assert_eq!(cancel_label, rdx_words::app::CANCEL, "{case}");
    assert_eq!(second_act, &second, "{case}");
}

/// Each armed block asks its own question in plain words and says what its second press does:
/// forgetting says which computer can no longer join the other, and Update names the host it
/// asks. The screen reader is told the question, the effect, and the confirm button; and no
/// native question stands in front of either press.
#[test]
fn each_armed_block_says_what_its_second_press_does() {
    let viewer = "label v1";
    let host = "label h1";
    let cases = [
        (
            HostArm::StopHosting,
            words::STOP_HOSTING_QUESTION.to_owned(),
            words::stop_hosting_effect(crate::words::PLATFORM).to_owned(),
            words::STOP_NOW,
        ),
        (
            HostArm::Forget("v1".to_owned()),
            words::forget_question(viewer),
            words::forget_viewer_effect(viewer),
            words::FORGET_NOW,
        ),
        (
            HostArm::Forget("h1".to_owned()),
            words::forget_question(host),
            words::forget_host_effect(host),
            words::FORGET_NOW,
        ),
        (
            HostArm::ResetQuality("h1".to_owned()),
            words::reset_quality_question(host),
            words::RESET_QUALITY_EFFECT.to_owned(),
            words::RESET_NOW,
        ),
        (
            HostArm::UpdateHost("h1".to_owned()),
            words::update_host_question(host),
            words::UPDATE_HOST_EFFECT.to_owned(),
            words::UPDATE_NOW,
        ),
        (
            HostArm::RemovePassword,
            words::REMOVE_PASSWORD_QUESTION.to_owned(),
            words::REMOVE_PASSWORD_EFFECT.to_owned(),
            words::REMOVE_NOW,
        ),
        // A row's acts name the machine as the row shows it.
        (
            update_device(),
            words::update_host_question(SHOWN),
            words::UPDATE_HOST_EFFECT.to_owned(),
            words::UPDATE_NOW,
        ),
        (
            reset_device(),
            words::reset_quality_question(SHOWN),
            words::RESET_QUALITY_EFFECT.to_owned(),
            words::RESET_NOW,
        ),
    ];
    for (target, question, effect, second) in cases {
        let mut hub = this_pc();
        arm(&mut hub, 0, &target);
        let blocks = shown_blocks(&hub, &target);
        let (_, block) = armed(&blocks).expect("armed");
        assert_eq!(block.question, question, "{target:?}");
        assert_eq!(block.effect, effect, "{target:?}");
        assert!(
            matches!(
                &block.controls[1],
                Control::Button {
                    label,
                    is_accent: true,
                    enabled: true,
                    ..
                } if label == second
            ),
            "{target:?}: {:?}",
            block.controls
        );
        assert_eq!(
            block.announcement,
            words::armed_announcement(&question, &effect, second),
            "{target:?}"
        );
        assert!(Hub::question(&Act::ArmHost(target.clone())).is_none());
        assert!(Hub::question(&Act::ConfirmHost(target.clone())).is_none());
    }
}

/// An armed block names a pairing as the page draws it, hint mark and all, while what a screen
/// reader is told as the arm begins names it without the mark, which would be read as "tilde".
#[test]
fn an_arms_announcement_names_a_hinted_pairing_without_its_mark() {
    let mut hinted = pairing("h1", "joinable_host", "paired");
    hinted.label = "~Placeholder laptop".to_owned();
    let mut hub = arming();
    hub.opened(PAGE);
    hub.outcome(PAGE, read(web(running("vacant"), true)));
    hub.outcome(PAGE, listed(vec![hinted]));
    let target = HostArm::Forget("h1".to_owned());
    arm(&mut hub, 0, &target);
    let blocks = hub.blocks(PAGE);
    let (_, block) = armed(&blocks).expect("armed");
    assert_eq!(
        block.question,
        words::forget_question("~Placeholder laptop")
    );
    assert_eq!(
        block.announcement,
        words::armed_announcement(
            &words::forget_question("Placeholder laptop"),
            &words::forget_host_effect("Placeholder laptop"),
            words::FORGET_NOW,
        )
    );
}

/// On This PC, an arming hub's Restart Hosting appears once in the lead banner (never duplicated
/// in permissions) and is asked twice by the restart's own arm: its first press arms, its armed
/// block asks Restart Hosting's question, and Restart Now immediately stops the host and then
/// starts it again.
#[test]
fn this_pcs_restart_hosting_is_asked_twice_in_an_arming_hub() {
    let mut hub = arming();
    hub.opened(PAGE);
    hub.outcome(PAGE, read(mac(lacking(HostStart::Background), None)));
    let shown = controls(&hub.blocks(PAGE));
    assert_eq!(
        shown
            .iter()
            .filter(|c| matches!(c.act(), Act::ArmRestart))
            .count(),
        1,
        "Restart Hosting… appears once on This PC (in the lead banner)"
    );
    assert!(
        matches!(
            button(&shown, words::RESTART_HOSTING_ARM),
            Some(Control::Button {
                act: Act::ArmRestart,
                enabled: true,
                ..
            })
        ),
        "{shown:?}"
    );
    assert!(button(&shown, words::RESTART_HOSTING).is_none());

    assert!(press(&mut hub, 1_000, Act::ArmRestart).is_empty());
    let blocks = hub.blocks(PAGE);
    let (_, block) = armed(&blocks).expect("armed");
    assert_eq!(block.question, words::RESTART_CONFIRM_TITLE);
    assert_eq!(block.effect, words::RESTART_CONFIRM_BODY);
    assert_eq!(
        block.announcement,
        words::armed_announcement(
            words::RESTART_CONFIRM_TITLE,
            words::RESTART_CONFIRM_BODY,
            words::RESTART_NOW,
        )
    );
    assert!(matches!(
        &block.controls[1],
        Control::Button {
            label,
            is_accent: true,
            enabled: true,
            ..
        } if label == words::RESTART_NOW
    ));

    let stop = Request::Host {
        action: HostAction::Stop,
    };
    assert_eq!(
        press(&mut hub, 1_000, Act::ConfirmRestart),
        [Job::Ask(stop.clone())]
    );
    let stopped = Outcome::Answer(stop, Ok(Answer::Hosting { fault: None }));
    let jobs = hub.outcome(PAGE, stopped);
    let start = Request::Host {
        action: HostAction::Background {
            flags: StartFlags::default(),
        },
    };
    assert!(jobs.contains(&Job::Ask(start)), "{jobs:?}");
}

/// The Welcome's Host step shows a Mac's permission section as This PC draws it, so an arming
/// hub's Restart Hosting there is the same arm: its first press, never the one-press act the
/// hub refuses, and once pressed its armed block in the section.
#[test]
fn the_welcomes_restart_hosting_is_restart_hostings_own_arm() {
    let mut hub = arming();
    hub.opened(Page::Welcome);
    let status = read(mac(lacking(HostStart::Background), None));
    hub.outcome(Page::Welcome, status);
    for _ in 0..3 {
        hub.act(Page::Welcome, Act::WelcomeNext, "", "");
    }
    assert_eq!(hub.step(), crate::hub::Step::Host);
    let shown = hub.blocks(Page::Welcome);
    let acts: Vec<Act> = shown.iter().flat_map(acts_of).collect();
    assert!(acts.contains(&Act::ArmRestart), "{shown:?}");
    assert!(!acts.contains(&Act::RestartHosting), "{shown:?}");

    hub.set_clock(1_000);
    assert!(hub.act(Page::Welcome, Act::ArmRestart, "", "").is_empty());
    let shown = hub.blocks(Page::Welcome);
    let (_, block) = armed(&shown).expect("the armed block on the Welcome");
    assert_eq!(block.question, words::RESTART_CONFIRM_TITLE);
    assert_eq!(
        acts_of(&Block::Armed(Box::new(block.clone())))[0],
        Act::CancelRestart
    );
}

/// Computers' host block as blocks, for each reading of the status: nothing before the wait
/// has lasted, the block's own placeholder, "Still loading…" with Retry, the failure with Check
/// Again, and once read the lead with its one action, Stop Hosting's first press while a host
/// runs, which the inverted block carries too; a failed read keeps the last block, says so under
/// it and takes the arm away.
#[test]
fn the_host_blocks_follow_the_status_reading() {
    let mut hub = arming();
    hub.opened(Page::Devices);
    assert!(hub.host_blocks().is_empty());
    hub.set_clock(300);
    assert_eq!(
        hub.host_blocks(),
        [Block::Loading(words::checking_host(crate::words::PLATFORM))]
    );
    hub.set_clock(STILL_MS);
    assert_eq!(
        hub.host_blocks(),
        [
            Block::Paragraph {
                text: words::STILL_LOADING.to_owned(),
                tone: Tone::Secondary,
            },
            Block::Buttons(vec![Control::button(Act::Refresh, words::RETRY, true)]),
        ]
    );

    let mut failed = arming();
    failed.opened(Page::Devices);
    let failed_status = Outcome::Answer(Request::Status, Err(Fault::Failed));
    failed.outcome(Page::Devices, failed_status);
    assert_eq!(
        failed.host_blocks(),
        failure_blocks(rdx_words::app_bridge::CLI_FAILED, false, None)
    );

    let (title, body) = lead(running("vacant"));
    let hero = Block::Hero { title, body };
    let stop_arm = |enabled| {
        Control::accent(
            Act::ArmHost(HostArm::StopHosting),
            words::STOP_HOSTING_ARM,
            enabled,
        )
    };
    let mut hub = arming();
    hub.opened(Page::Devices);
    hub.outcome(Page::Devices, read(web(running("vacant"), true)));
    assert_eq!(
        hub.host_blocks(),
        [hero.clone(), Block::Buttons(vec![stop_arm(true)])]
    );
    let Reading::Got(block) = hub.host_block() else {
        panic!("the host was read");
    };
    assert_eq!(block.control, stop_arm(true));

    hub.set_clock(1_000);
    let arm_stop = Act::ArmHost(HostArm::StopHosting);
    assert!(hub.act(Page::Devices, arm_stop, "", "").is_empty());
    assert!(matches!(
        hub.host_blocks().as_slice(),
        [Block::Hero { .. }, Block::Armed(_)]
    ));

    let failure = Outcome::Answer(Request::Status, Err(Fault::Failed));
    hub.outcome(Page::Devices, failure);
    let mut stale = vec![hero, Block::Buttons(vec![stop_arm(false)])];
    stale.extend(failure_blocks(
        &Fault::Failed.sentence(),
        true,
        hub.read_at[0],
    ));
    assert_eq!(hub.host_blocks(), stale);
}

/// In an arming hub a hosting change started from Computers ends in its card under the host
/// block, as on This PC, and in no toast; a plain hub still tells it in a toast there. The card
/// stands under the lead's armed block too, on both pages.
#[test]
fn a_hosting_change_on_computers_stands_in_its_card_in_an_arming_hub() {
    let start = Request::Host {
        action: HostAction::Background {
            flags: StartFlags::default(),
        },
    };
    let done = || Ok(Answer::Hosting { fault: None });
    let mut hub = arming();
    hub.opened(Page::Devices);
    hub.outcome(Page::Devices, read(web(HostState::NotRunning, true)));
    assert_eq!(
        hub.act(Page::Devices, Act::StartHosting, "", ""),
        [Job::Ask(start.clone())]
    );
    assert!(matches!(
        hub.host_blocks().as_slice(),
        [
            Block::Hero { .. },
            Block::Buttons(_),
            Block::Progress {
                state: Progress::Working,
                ..
            }
        ]
    ));
    hub.outcome(Page::Devices, Outcome::Answer(start.clone(), done()));
    assert!(told_of(&mut hub).is_empty());
    hub.outcome(Page::Devices, read(web(running("vacant"), true)));
    hub.set_clock(1_000);
    let arm_stop = Act::ArmHost(HostArm::StopHosting);
    assert!(hub.act(Page::Devices, arm_stop, "", "").is_empty());
    assert!(matches!(
        hub.host_blocks().as_slice(),
        [
            Block::Hero { .. },
            Block::Armed(_),
            Block::Progress {
                state: Progress::Done,
                ..
            }
        ]
    ));
    let this_pc = hub.blocks(PAGE);
    let first_card = this_pc
        .iter()
        .position(|block| matches!(block, Block::Card { .. }))
        .unwrap_or(this_pc.len());
    let lead = &this_pc[..first_card];
    assert!(
        lead.iter().any(|block| matches!(block, Block::Armed(_)))
            && lead.iter().any(|block| matches!(
                block,
                Block::Progress {
                    state: Progress::Done,
                    ..
                }
            )),
        "lead holds both the armed block and the finished change card: {lead:?}"
    );

    let mut plain = with(Page::Devices, web(HostState::NotRunning, true));
    plain.act(Page::Devices, Act::StartHosting, "", "");
    plain.outcome(Page::Devices, Outcome::Answer(start, done()));
    let said = words::change_words(words::Change::StartHosting);
    assert_eq!(told_of(&mut plain), [(said.done.to_owned(), true)]);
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
    Forward(u64),
    Back(u64),
    Outcome(fn() -> Outcome),
    Opened(Page),
    Left,
    SetPassword,
    PairingName,
}

fn done() -> Result<Answer, Fault> {
    Ok(Answer::Done(Done {
        ok: true,
        lines: Vec::new(),
    }))
}

fn steps() -> Vec<Step> {
    let mut acts = vec![
        Act::CancelHostArm,
        Act::Refresh,
        Act::EditPassword,
        Act::CancelPassword,
        Act::RenamePairing("v1".to_owned()),
        Act::ArmRestart,
        Act::ArmRevoke("g1".to_owned()),
        Act::ArmResetAll,
        Act::ConfirmResetAll,
        Act::DismissChange,
        Act::StartHosting,
        Act::Lan(true),
    ];
    acts.extend(one_press_acts());
    for target in targets() {
        acts.push(Act::ArmHost(target.clone()));
        acts.push(Act::ConfirmHost(target));
    }
    let outcomes: [fn() -> Outcome; 13] = [
        || read(web(running("vacant"), true)),
        || read(web(running("vacant"), false)),
        || read(web(HostState::NotRunning, true)),
        || read(web(stopping(), true)),
        || Outcome::Answer(Request::Status, Err(Fault::Failed)),
        || listed(pairings()),
        || listed(vec![pairing("h1", "joinable_host", "pending")]),
        || Outcome::Answer(Request::Pairings, Err(Fault::Failed)),
        || {
            let stop = Request::Host {
                action: HostAction::Stop,
            };
            Outcome::Answer(stop, Ok(Answer::Hosting { fault: None }))
        },
        || {
            let forget = Request::PairingForget {
                id: "v1".to_owned(),
            };
            Outcome::Answer(forget, done())
        },
        || Outcome::Answer(Request::WebPasswordClear, done()),
        || Outcome::Answer(Request::QualityResetAll, done()),
        || {
            let lan = Request::Setting {
                setting: HostSetting::Lan,
                on: true,
            };
            let took = Answer::Setting {
                took: HostTook::Confirmed,
            };
            Outcome::Answer(lan, Ok(took))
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
        Step::Opened(Page::Devices),
        Step::Left,
        Step::SetPassword,
        Step::PairingName,
    ]);
    steps
}

/// One step, or, as often, a first press, maybe something else, and a second press (now and then
/// of another target), so the sequences reach fires.
fn pick(dice: &mut Dice, steps: &[Step]) -> Vec<Step> {
    if dice.below(2) == 0 {
        return vec![steps[dice.below(steps.len())].clone()];
    }
    let all = targets();
    let target = all[dice.below(all.len())].clone();
    let second = if dice.below(5) == 0 {
        all[dice.below(all.len())].clone()
    } else {
        target.clone()
    };
    let mut picked = vec![Step::Act(Act::ArmHost(target))];
    if dice.below(2) == 0 {
        picked.push(steps[dice.below(steps.len())].clone());
    }
    picked.push(Step::Act(Act::ConfirmHost(second)));
    picked
}

/// The request of a job that stops hosting, forgets, resets, updates, or removes the password, if
/// `job` is one.
fn acted_on(job: &Job) -> Option<&Request> {
    let Job::Ask(request) = job else {
        return None;
    };
    matches!(
        request,
        Request::Host {
            action: HostAction::Stop,
        } | Request::PairingForget { .. }
            | Request::QualityReset { .. }
            | Request::RemoteUpdate { check: false, .. }
            | Request::WebPasswordClear
    )
    .then_some(request)
}

/// The trust rule, over many generated sequences of presses, reads, answers, page changes,
/// saved fields and clock moves: nothing stops hosting, forgets a pairing, resets or updates a
/// paired host, or removes the password except the confirmation of its own target, with a
/// standing first press and no disarming act, page change or saved field since.
#[test]
fn nothing_destructive_acts_but_by_its_own_confirmation() {
    let steps = steps();
    let mut dice = Dice(0x5eed_1234_9e37_79b9);
    let mut fired_count = 0;
    for run in 0..400 {
        let mut hub = this_pc();
        let mut now: u64 = 0;
        let mut pressed: Option<HostArm> = None;
        let picked: Vec<Step> = (0..40).flat_map(|_| pick(&mut dice, &steps)).collect();
        for (turn, step) in picked.into_iter().enumerate() {
            hub.set_clock(now);
            let jobs = match &step {
                Step::Act(act) => hub.act(PAGE, act.clone(), "", ""),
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
                Step::SetPassword => hub.set_password(PAGE, PASSWORD, PASSWORD),
                Step::PairingName => hub.set_pairing_name("Desk"),
            };
            let what = format!("run {run} turn {turn}: {step:?} gave {jobs:?}");
            for request in jobs.iter().filter_map(acted_on) {
                let Step::Act(Act::ConfirmHost(target)) = &step else {
                    panic!("only a second press acts: {what}");
                };
                assert_eq!(request_of(target), *request, "its own request: {what}");
                let Some(armed) = &pressed else {
                    panic!("no first press stood: {what}");
                };
                assert_eq!(armed, target, "{what}");
                fired_count += 1;
            }
            pressed = match &step {
                Step::Act(Act::ArmHost(target)) => {
                    assert!(jobs.is_empty(), "a first press asks nothing: {what}");
                    Some(target.clone())
                }
                Step::Forward(_) | Step::Back(_) | Step::Outcome(_) => pressed,
                _ => None,
            };
        }
    }
    assert!(
        fired_count > 50,
        "the sequences reach a fire: {fired_count}"
    );
}

/// An arming hub on Computers whose host runs, at clock 0.
fn computers() -> Hub {
    let mut hub = arming();
    hub.opened(Page::Devices);
    hub.outcome(Page::Devices, read(web(running("vacant"), true)));
    hub
}

/// A Tailscale row's sheet offers Update Its RDX… and Reset Quality Settings… as two rows of one
/// first press each, by the names `rdx update` and `rdx quality` take; while one stands, its armed
/// block stands in its row's place and the other row stays. A LAN row, a row with nothing to join
/// and a hub that does not ask twice offer neither, and nothing is enabled beside a change under
/// way.
#[test]
fn a_rows_sheet_offers_its_two_first_presses_and_its_armed_block_in_their_place() {
    let update = Block::Buttons(vec![Control::button(
        Act::ArmHost(update_device()),
        words::UPDATE_THAT_COMPUTER,
        true,
    )]);
    let reset = Block::Buttons(vec![Control::button(
        Act::ArmHost(reset_device()),
        words::RESET_QUALITY_ARM,
        true,
    )]);
    let mut hub = computers();
    let row = tailscale_row();
    assert_eq!(
        hub.device_blocks(&row, SHOWN),
        [update.clone(), reset.clone()]
    );

    arm(&mut hub, 0, &update_device());
    let blocks = hub.device_blocks(&row, SHOWN);
    let Some((0, block)) = armed(&blocks) else {
        panic!("{blocks:?}");
    };
    check_armed("update", &Standing::Host(update_device()), block);
    assert_eq!(blocks[1], reset);
    assert_eq!(blocks.len(), 2);

    arm(&mut hub, 1_000, &reset_device());
    let blocks = hub.device_blocks(&row, SHOWN);
    assert_eq!(blocks[0], update);
    let Some((1, block)) = armed(&blocks) else {
        panic!("{blocks:?}");
    };
    check_armed("reset", &Standing::Host(reset_device()), block);
    assert_eq!(blocks.len(), 2);

    let lan = DeviceRow {
        id: "lan:0a1b".to_owned(),
        target: Some(Target::Lan {
            address: "192.0.2.7".to_owned(),
            pairing: Some("0a1b".to_owned()),
        }),
        ..tailscale_row()
    };
    let nothing = DeviceRow {
        target: None,
        ..tailscale_row()
    };
    assert!(hub.device_blocks(&lan, SHOWN).is_empty());
    assert!(hub.device_blocks(&nothing, SHOWN).is_empty());
    let mut plain = Hub::with_settings_hosting();
    plain.opened(Page::Devices);
    plain.outcome(Page::Devices, read(web(running("vacant"), true)));
    assert!(plain.device_blocks(&row, SHOWN).is_empty());

    let mut busy = computers();
    press(&mut busy, 0, Act::Lan(true));
    let blocks = busy.device_blocks(&row, SHOWN);
    let enabled: Vec<bool> = blocks
        .iter()
        .flat_map(|block| match block {
            Block::Buttons(row) => row.clone(),
            _ => Vec::new(),
        })
        .map(|control| matches!(control, Control::Button { enabled: true, .. }))
        .collect();
    assert_eq!(enabled, [false, false]);
}

/// A row's acts update and reset another machine, so they rest on no read of this computer's
/// host: with its status not read yet, or no host running here, the second press on Computers
/// still sends its request. One for another machine, or for another of its names, sends nothing
/// and takes the arm away.
#[test]
fn a_rows_second_press_acts_for_its_own_machine_whatever_this_computer_hosts() {
    let not_read = || {
        let mut hub = arming();
        hub.opened(Page::Devices);
        hub
    };
    let not_hosting = || {
        let mut hub = not_read();
        hub.outcome(Page::Devices, read(web(HostState::NotRunning, false)));
        hub
    };
    for (case, make) in [
        ("not read", &not_read as &dyn Fn() -> Hub),
        ("not hosting", &not_hosting),
    ] {
        for target in [update_device(), reset_device()] {
            let mut hub = make();
            hub.set_clock(0);
            let jobs = hub.act(Page::Devices, Act::ArmHost(target.clone()), "", "");
            assert!(jobs.is_empty(), "{case} {target:?}");
            let jobs = hub.act(Page::Devices, Act::ConfirmHost(target.clone()), "", "");
            assert_eq!(jobs, [Job::Ask(request_of(&target))], "{case} {target:?}");
        }
    }
    let others = [
        HostArm::UpdateDevice("other-ts".to_owned()),
        // The machine's own name is not the name a click joins.
        HostArm::UpdateDevice("studio".to_owned()),
        HostArm::ResetDeviceQuality("other".to_owned()),
        reset_device(),
    ];
    for other in others {
        let mut hub = computers();
        arm(&mut hub, 0, &update_device());
        assert!(confirm(&mut hub, 0, &other).is_empty(), "{other:?}");
        assert!(
            confirm(&mut hub, 0, &update_device()).is_empty(),
            "{other:?}: the arm went"
        );
    }
}

/// Computers hubs whose status read failed: one that never read, and one that read well first,
/// so a stale value stands.
fn computers_with_failed_status() -> Vec<(&'static str, Hub)> {
    let failed = || Outcome::Answer(Request::Status, Err(Fault::Failed));
    let mut never = arming();
    never.opened(Page::Devices);
    never.outcome(Page::Devices, failed());
    let mut stale = computers();
    stale.outcome(Page::Devices, failed());
    vec![("never read", never), ("stale", stale)]
}

/// A row's acts update and reset another machine, so this computer's failed status read holds
/// neither: the sheet offers both first presses, each arms, its second press sends its request,
/// and the answer, a refusal or a failure lands on the told line. Check Its RDX Version, which
/// this read never held, does the same.
#[test]
fn a_failed_status_read_holds_neither_of_a_rows_acts() {
    let enabled_firsts = [
        Block::Buttons(vec![Control::button(
            Act::ArmHost(update_device()),
            words::UPDATE_THAT_COMPUTER,
            true,
        )]),
        Block::Buttons(vec![Control::button(
            Act::ArmHost(reset_device()),
            words::RESET_QUALITY_ARM,
            true,
        )]),
    ];
    for (case, hub) in computers_with_failed_status() {
        assert_eq!(
            hub.device_blocks(&tailscale_row(), SHOWN),
            enabled_firsts,
            "{case}"
        );
    }
    for (target, done_sentence) in [
        (update_device(), words::REMOTE_UPDATE_DONE),
        (reset_device(), words::QUALITY_RESET_DONE),
    ] {
        let answers = [
            (
                Ok(Answer::Done(Done {
                    ok: true,
                    lines: vec!["Up to date.".to_owned()],
                })),
                (done_sentence.to_owned(), true),
            ),
            (
                Ok(Answer::Refused {
                    sentence: "Not allowed.".to_owned(),
                }),
                ("Not allowed.".to_owned(), false),
            ),
            (Err(Fault::Failed), (Fault::Failed.sentence(), false)),
        ];
        for (case, mut hub) in computers_with_failed_status() {
            arm(&mut hub, 0, &target);
            let blocks = hub.device_blocks(&tailscale_row(), SHOWN);
            assert!(armed(&blocks).is_some(), "{case} {target:?}: {blocks:?}");
            assert_eq!(
                confirm(&mut hub, 0, &target),
                [Job::Ask(request_of(&target))],
                "{case} {target:?}"
            );
        }
        for (answer, told) in &answers {
            for (case, mut hub) in computers_with_failed_status() {
                arm(&mut hub, 0, &target);
                assert!(fired(&confirm(&mut hub, 0, &target), &target));
                assert!(told_of(&mut hub).is_empty(), "{case} {target:?}");
                hub.outcome(
                    Page::Devices,
                    Outcome::Answer(request_of(&target), answer.clone()),
                );
                assert_eq!(
                    told_of(&mut hub),
                    std::slice::from_ref(told),
                    "{case} {target:?}"
                );
            }
        }
    }
    let check = Request::RemoteUpdate {
        machine: "studio-ts".to_owned(),
        check: true,
    };
    for (case, mut hub) in computers_with_failed_status() {
        let act = Act::CheckHost("studio-ts".to_owned());
        assert_eq!(
            hub.act(Page::Devices, act, "", ""),
            [Job::Ask(check.clone())],
            "{case}"
        );
        hub.outcome(
            Page::Devices,
            Outcome::Answer(check.clone(), Err(Fault::Failed)),
        );
        assert_eq!(
            told_of(&mut hub),
            [(Fault::Failed.sentence(), false)],
            "{case}"
        );
    }
}

/// An arm of a row's act that stands when the status read fails meanwhile is not taken away by
/// that failure: its armed block stays and its second press still sends its request.
#[test]
fn a_status_read_failing_meanwhile_leaves_a_rows_arm_standing() {
    for target in [update_device(), reset_device()] {
        let mut hub = computers();
        arm(&mut hub, 0, &target);
        hub.outcome(
            Page::Devices,
            Outcome::Answer(Request::Status, Err(Fault::Failed)),
        );
        let blocks = hub.device_blocks(&tailscale_row(), SHOWN);
        assert!(armed(&blocks).is_some(), "{target:?}: {blocks:?}");
        assert_eq!(
            confirm(&mut hub, 0, &target),
            [Job::Ask(request_of(&target))],
            "{target:?}"
        );
    }
}

/// What a row's device sheet takes away as it closes is only an arm of a row's own acts: a Stop
/// Hosting… armed on Computers' host block before More… was pressed stands under the sheet and is
/// not the sheet's.
#[test]
fn only_a_rows_own_arm_stands_for_its_sheet() {
    for target in [update_device(), reset_device()] {
        let mut hub = computers();
        assert!(!hub.is_device_arm_standing(), "{target:?} before its press");
        arm(&mut hub, 0, &target);
        hub.set_clock(60_000);
        assert!(hub.is_device_arm_standing(), "{target:?}: no timeout");
        press(&mut hub, 60_000, Act::CancelHostArm);
        assert!(!hub.is_device_arm_standing(), "{target:?} after Cancel");
    }
    let mut hub = computers();
    arm(&mut hub, 0, &HostArm::StopHosting);
    assert!(armed(&hub.host_blocks()).is_some(), "Stop Hosting… stands");
    assert!(!hub.is_device_arm_standing());
}
