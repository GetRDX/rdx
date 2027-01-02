//! The pages' rules without a window: what each control asks the `rdx` for, what a page shows
//! of what it answered, and that a page says no more of the host than its last read.

use rdx_control::app_bridge::{
    AccountDevice, AccountDevices, AccountState, Done, FirewallState, Grant, GuestLinkRow,
    HostFault, HostPermissions, HostStart, HostTook, HostViewer, NotChanged, QuickStatus,
    RunningHost, SettingState, TailscaleState, ViewerRoute,
};

use super::*;

mod access;
mod guest;
mod host_arm;
mod permissions;
mod reset_all;
mod restart;

/// What the hub told since the last call, each press's outcome as its sentence and whether it
/// went well.
fn told_of(hub: &mut Hub) -> Vec<(String, bool)> {
    hub.take_told()
        .into_iter()
        .map(|toast| {
            assert_eq!(toast.class, LiveClass::Told, "{toast:?}");
            let ok = !toast.is_failure();
            (toast.text, ok)
        })
        .collect()
}

fn setting(saved: Option<bool>) -> SettingState {
    SettingState {
        saved,
        lines: Vec::new(),
    }
}

fn status(host: HostState, email: Option<&str>) -> Status {
    Status {
        platform: "windows".to_owned(),
        channel: "development".to_owned(),
        version: "rdx 0.2.0".to_owned(),
        can_host: true,
        can_mint_guest_links: true,
        host,
        sign_in_startup: SignInStartup::Off,
        host_lines: vec!["No host is running on this computer.".to_owned()],
        lan: setting(Some(false)),
        audio: Some(setting(Some(true))),
        host_mic: Some(setting(Some(true))),
        virtual_mic: None,
        media_inside_tailscale: Some(setting(None)),
        web: Some(setting(Some(true))),
        web_password: None,
        guest_direct_p2p: Some(setting(Some(false))),
        elevated: Some(setting(Some(false))),
        tailscale: TailscaleState {
            found: true,
            running: false,
            lines: vec![rdx_words::TAILSCALE_NOT_RUNNING.to_owned()],
        },
        account: AccountState {
            email: email.map(str::to_owned),
            lines: Vec::new(),
        },
        firewall: Some(FirewallState {
            in_place: false,
            public_network: false,
            can_allow: true,
            lines: vec!["Rules are missing.".to_owned()],
        }),
    }
}

fn running(occupancy: &str) -> HostState {
    HostState::Running(RunningHost {
        start: HostStart::Background,
        occupancy: occupancy.to_owned(),
        vacant: occupancy == "vacant",
        permissions: None,
        elevated: Some(false),
        guest_links: None,
        viewer: None,
    })
}

/// A hub on `page` whose status read gave `status`.
fn with(page: Page, status: Status) -> Hub {
    let mut hub = Hub::new();
    let jobs = hub.opened(page);
    assert!(jobs.contains(&Job::Ask(Request::Status)), "{jobs:?}");
    hub.outcome(
        page,
        Outcome::Answer(Request::Status, Ok(Answer::Status(Box::new(status)))),
    );
    hub
}

fn texts(blocks: &[Block]) -> Vec<String> {
    let mut out = Vec::new();
    for block in blocks {
        match block {
            Block::Hero { title, body } => out.extend([title.clone(), body.clone()]),
            Block::Heading(text) | Block::Paragraph { text, .. } => out.push(text.clone()),
            Block::Card {
                title, note, state, ..
            } => {
                out.push(title.clone());
                out.extend(note.clone());
                out.extend(state.as_ref().map(|state| state.word.clone()));
            }
            Block::List { rows, .. } => {
                for row in rows {
                    out.push(row.title.clone());
                    out.extend(row.note.clone());
                    out.extend(row.state.as_ref().map(|state| state.word.clone()));
                }
            }
            Block::Code { code, note, .. } => out.extend([code.clone(), note.clone()]),
            Block::Secret(url) => out.push(url.to_string()),
            Block::Field { label, .. } => out.push(label.clone()),
            Block::Meter {
                title,
                amount,
                note,
                ..
            } => {
                out.extend([title.clone(), amount.clone()]);
                out.extend(note.clone());
            }
            Block::Feature { title, .. } => out.push(title.clone()),
            Block::Loading(text) => out.push(text.clone()),
            Block::Progress {
                title,
                note,
                details,
                ..
            } => {
                out.push(title.clone());
                out.extend(note.clone());
                out.extend(details.iter().cloned());
            }
            Block::Armed(armed) => out.extend([armed.question.clone(), armed.effect.clone()]),
            Block::Buttons(_) => {}
        }
    }
    out
}

/// Every control of the page, in order.
fn controls(blocks: &[Block]) -> Vec<Control> {
    blocks
        .iter()
        .flat_map(|block| match block {
            Block::Card { controls, .. }
            | Block::Buttons(controls)
            | Block::Progress { controls, .. } => controls.clone(),
            Block::List { rows, .. } => rows.iter().flat_map(|row| row.controls.clone()).collect(),
            Block::Armed(armed) => armed.controls.to_vec(),
            _ => Vec::new(),
        })
        .collect()
}

fn button<'a>(controls: &'a [Control], label: &str) -> Option<&'a Control> {
    controls
        .iter()
        .find(|c| matches!(c, Control::Button { label: l, .. } if l == label))
}

fn is_enabled(control: Option<&Control>) -> bool {
    matches!(
        control,
        Some(
            Control::Button { enabled: true, .. }
                | Control::Switch { enabled: true, .. }
                | Control::Menu { enabled: true, .. }
        )
    )
}

/// The page that hosts this computer, and what a hosting change says while it runs, name the
/// platform this shell runs on: This PC on Windows, This Computer on Linux.
#[test]
fn this_computer_is_named_for_the_platform_the_shell_runs_on() {
    let expected = if cfg!(windows) {
        words::Platform::Windows
    } else if cfg!(target_os = "macos") {
        words::Platform::Mac
    } else {
        words::Platform::Linux
    };
    assert_eq!(Page::ThisPc.title(), words::this_computer(expected));
    let mut hub = with(Page::ThisPc, status(HostState::NotRunning, None));
    let _ = hub.act(Page::ThisPc, Act::StartHosting, "", "");
    let note = blocks_progress_note(&hub.blocks(Page::ThisPc));
    assert_eq!(
        note.as_deref(),
        Some(words::change_note(words::Change::StartHosting, expected))
    );
}

fn blocks_progress_note(blocks: &[Block]) -> Option<String> {
    blocks.iter().find_map(|block| match block {
        Block::Progress { note, .. } => note.clone(),
        _ => None,
    })
}

#[test]
fn a_page_that_has_no_status_yet_says_only_that_and_a_failed_read_offers_check_again() {
    let mut hub = Hub::new();
    hub.opened(Page::ThisPc);
    assert!(
        texts(&hub.blocks(Page::ThisPc)).is_empty(),
        "a fast open draws no spinner"
    );
    hub.set_clock(300);
    assert_eq!(texts(&hub.blocks(Page::ThisPc)), [words::WORKING]);
    hub.outcome(
        Page::ThisPc,
        Outcome::Answer(Request::Status, Err(Fault::Failed)),
    );
    assert_eq!(
        texts(&hub.blocks(Page::ThisPc)),
        [words::WORKING],
        "the spinner stays up for the wait after it appears"
    );
    hub.set_clock(600);
    let blocks = hub.blocks(Page::ThisPc);
    assert_eq!(texts(&blocks), [rdx_words::app_bridge::CLI_FAILED]);
    assert!(is_enabled(button(&controls(&blocks), words::CHECK_AGAIN)));
    assert!(told_of(&mut hub).is_empty(), "a failed read is not a toast");

    let mut kept = with(Page::ThisPc, status(HostState::NotRunning, None));
    kept.outcome(
        Page::ThisPc,
        Outcome::Answer(Request::Status, Err(Fault::Failed)),
    );
    let blocks = kept.blocks(Page::ThisPc);
    let said = texts(&blocks);
    assert!(
        said.iter().any(|line| line.contains(words::LAST_UPDATED)),
        "{said:?}"
    );
    assert!(said.iter().any(|line| line.contains(&not_hosting_lead())));
    assert!(is_enabled(button(&controls(&blocks), words::CHECK_AGAIN)));
    assert!(told_of(&mut kept).is_empty());
}

#[test]
fn starting_hosting_asks_for_a_background_host_and_the_page_waits_then_reads_the_host_again() {
    let mut hub = with(Page::ThisPc, status(HostState::NotRunning, None));
    let blocks = hub.blocks(Page::ThisPc);
    assert!(texts(&blocks).contains(&not_hosting_lead()));
    assert!(is_enabled(button(&controls(&blocks), words::START_HOSTING)));
    // No code is asked of a host that does not run.
    assert!(!is_enabled(button(
        &controls(&blocks),
        words::SHOW_PAIRING_CODE
    )));

    let jobs = hub.act(Page::ThisPc, Act::StartHosting, "", "");
    assert_eq!(
        jobs,
        [Job::Ask(Request::Host {
            action: HostAction::Background {
                flags: StartFlags::default()
            }
        })]
    );
    // A second change waits for the first.
    assert!(hub.act(Page::ThisPc, Act::Lan(true), "", "").is_empty());
    assert!(!is_enabled(button(
        &controls(&hub.blocks(Page::ThisPc)),
        words::START_HOSTING
    )));

    let follow = hub.outcome(
        Page::ThisPc,
        Outcome::Answer(
            Request::Host {
                action: HostAction::Background {
                    flags: StartFlags::default(),
                },
            },
            Ok(Answer::Hosting { fault: None }),
        ),
    );
    assert!(follow.contains(&Job::Ask(Request::Status)), "{follow:?}");
    // The change's card says it ended in a short title; nothing goes to a toast. The state is the host's own once read.
    assert!(told_of(&mut hub).is_empty());
    let said = texts(&hub.blocks(Page::ThisPc));
    let start = words::change_words(words::Change::StartHosting);
    assert!(said.contains(&start.done.to_owned()), "{said:?}");
    assert!(!said.contains(&"RDX is hosting in the background.".to_owned()));
    // Until the host is read again the page shows the last read, not what was asked for.
    assert!(said.contains(&not_hosting_lead()));
    assert!(
        button(&controls(&hub.blocks(Page::ThisPc)), words::STOP_HOSTING).is_none(),
        "not before the host says so"
    );
    hub.outcome(
        Page::ThisPc,
        Outcome::Answer(
            Request::Status,
            Ok(Answer::Status(Box::new(status(running("vacant"), None)))),
        ),
    );
    let blocks = hub.blocks(Page::ThisPc);
    let said = texts(&blocks);
    assert!(!said.contains(&not_hosting_lead()));
    assert!(said.contains(&ready_lead()));
    assert!(is_enabled(button(&controls(&blocks), words::STOP_HOSTING)));
    assert!(is_enabled(button(
        &controls(&blocks),
        words::SHOW_PAIRING_CODE
    )));
}

/// A running host whose occupancy is the bridge's sentence (`viewer_line`), as it fills it.
fn session(start: HostStart, viewer: Option<HostViewer>) -> HostState {
    HostState::Running(RunningHost {
        start,
        occupancy: "A viewer is connected.".to_owned(),
        vacant: false,
        permissions: None,
        elevated: Some(false),
        guest_links: None,
        viewer,
    })
}

fn viewer(name: Option<&str>, route: ViewerRoute) -> Option<HostViewer> {
    Some(HostViewer {
        name: name.map(str::to_owned),
        route,
    })
}

/// The lead and its note, which open This PC.
fn lead(host: HostState) -> (String, String) {
    let hub = with(Page::ThisPc, status(host, None));
    match hub.blocks(Page::ThisPc).first() {
        Some(Block::Hero { title, body }) => (title.clone(), body.clone()),
        other => panic!("This PC should open with its lead, not {other:?}"),
    }
}

/// The bridge words `occupancy` as a sentence, so the lead must rest on the host's `viewer`
/// record and never on the occupancy text.
#[test]
fn the_lead_names_the_device_in_a_session_from_the_host_record_not_the_occupancy_sentence() {
    let host = session(
        HostStart::Background,
        viewer(Some("desk-pc"), ViewerRoute::Tailscale),
    );
    let (title, note) = lead(host);
    assert_eq!(
        title,
        words::host_lead_viewing("desk-pc", crate::words::PLATFORM)
    );
    assert_eq!(note, words::IN_THE_BACKGROUND);
}

fn not_hosting_lead() -> String {
    words::host_lead_not_hosting(crate::words::PLATFORM)
}

fn ready_lead() -> String {
    words::host_lead_ready(crate::words::PLATFORM)
}

/// No device record says nothing of whether one is in: only the host's own `vacant` makes the
/// lead the ready one, and otherwise the lead is the host's own sentence, never a viewer.
#[test]
fn a_running_host_with_no_device_record_leads_with_its_own_sentence_unless_vacant() {
    let (title, note) = lead(session(HostStart::Foreground, None));
    assert_eq!(title, "A viewer is connected");
    assert_eq!(note, words::IN_A_TERMINAL);
}

#[test]
fn a_vacant_host_with_no_device_record_is_ready() {
    let (title, note) = lead(running("vacant"));
    assert_eq!(title, ready_lead());
    assert_eq!(note, words::IN_THE_BACKGROUND);
}

#[test]
fn a_device_the_host_names_no_one_for_is_said_by_how_it_joined() {
    for (route, subject) in [
        (ViewerRoute::Lan, words::VIEWER_ON_THIS_NETWORK),
        (ViewerRoute::Tailscale, words::VIEWER_OVER_TAILSCALE),
    ] {
        for name in [None, Some("")] {
            let (title, _) = lead(session(HostStart::Background, viewer(name, route)));
            assert_eq!(
                title,
                words::host_lead_viewing(subject, crate::words::PLATFORM)
            );
        }
    }
}

#[test]
fn the_lead_follows_a_host_that_is_stopping_not_running_or_unreadable() {
    let stopping = session(
        HostStart::Stopping,
        viewer(Some("desk-pc"), ViewerRoute::Lan),
    );
    assert_eq!(lead(stopping).0, words::STOPPING);
    for (host, expected) in [
        (HostState::NotRunning, not_hosting_lead()),
        (HostState::Unreadable, words::HOST_UNREADABLE.to_owned()),
        (HostState::Isolated, words::HOST_ISOLATED.to_owned()),
    ] {
        assert_eq!(lead(host), (expected, words::HOSTING_BLURB.to_owned()));
    }
}

/// Computers opens with this computer's block, so the page reads the host, and keeps it
/// followed while it is on screen.
#[test]
fn computers_reads_and_follows_the_host_for_its_block() {
    let mut hub = Hub::new();
    let jobs = hub.opened(Page::Devices);
    assert!(jobs.contains(&Job::Ask(Request::Status)), "{jobs:?}");
    assert!(jobs.contains(&Job::Ask(Request::AccountPlan)), "{jobs:?}");
    assert!(
        matches!(hub.host_block(), Reading::Quiet),
        "no placeholder before the wait has lasted"
    );
    hub.set_clock(300);
    assert!(
        matches!(hub.host_block(), Reading::Waiting),
        "a placeholder, not an empty block, before the host is read"
    );
    hub.outcome(
        Page::Devices,
        Outcome::Answer(
            Request::Status,
            Ok(Answer::Status(Box::new(status(
                HostState::NotRunning,
                None,
            )))),
        ),
    );
    assert_eq!(hub.follow(Page::Devices).len(), 1);
}

/// The block a status read gave, once it has.
fn read_block(hub: &Hub) -> HostBlock {
    match hub.host_block() {
        Reading::Got(block) => block,
        Reading::Quiet | Reading::Waiting | Reading::Still => panic!("the host was read"),
        Reading::Failed { sentence, .. } => panic!("{sentence}"),
    }
}

/// The block says what the host does now, with the live mark only while it runs, and its
/// one action is the accent's.
#[test]
fn the_computers_block_leads_with_the_host_and_its_one_action() {
    let block = read_block(&with(Page::Devices, status(HostState::NotRunning, None)));
    assert!(!block.is_live);
    assert_eq!(block.lead, not_hosting_lead());
    assert!(!block.lead.ends_with('.'));
    assert!(
        block.label.ends_with(&words::NOT_HOSTING.to_lowercase()),
        "{}",
        block.label
    );
    assert!(matches!(
        &block.control,
        Control::Button {
            act: Act::StartHosting,
            is_accent: true,
            ..
        }
    ));

    let host = session(
        HostStart::Background,
        viewer(Some("desk-pc"), ViewerRoute::Tailscale),
    );
    let block = read_block(&with(Page::Devices, status(host, None)));
    assert!(block.is_live);
    assert_eq!(
        block.lead,
        words::host_lead_viewing("desk-pc", crate::words::PLATFORM)
    );
    assert!(matches!(
        &block.control,
        Control::Button {
            act: Act::StopHosting,
            is_accent: true,
            ..
        }
    ));

    let stopping = with(
        Page::Devices,
        status(session(HostStart::Stopping, None), None),
    );
    assert!(!read_block(&stopping).is_live);
}

/// The host block waits for the status, then shows it, and steps aside with the failure's
/// sentence when the read fails. A missing block with nothing in its place, or a failure
/// drawn as waiting, is the bug.
#[test]
fn the_host_block_waits_for_the_status_and_steps_aside_when_it_fails() {
    let mut hub = Hub::new();
    hub.opened(Page::Devices);
    assert!(matches!(hub.host_block(), Reading::Quiet));
    hub.set_clock(300);
    assert!(matches!(hub.host_block(), Reading::Waiting));
    hub.outcome(
        Page::Devices,
        Outcome::Answer(
            Request::Status,
            Ok(Answer::Status(Box::new(status(
                HostState::NotRunning,
                None,
            )))),
        ),
    );
    assert!(
        matches!(hub.host_block(), Reading::Waiting),
        "the placeholder stays up for the wait after the host answers"
    );
    hub.set_clock(600);
    assert!(matches!(hub.host_block(), Reading::Got(_)));

    let mut failed = Hub::new();
    failed.opened(Page::Devices);
    failed.outcome(
        Page::Devices,
        Outcome::Answer(Request::Status, Err(Fault::Failed)),
    );
    assert_eq!(
        failed.host_block(),
        Reading::Failed {
            sentence: rdx_words::app_bridge::CLI_FAILED.to_owned(),
            stale: None,
        }
    );
}

fn failure_copies(blocks: &[Block]) -> (usize, usize) {
    let sentence = rdx_words::app_bridge::CLI_FAILED;
    let lines = texts(blocks)
        .into_iter()
        .filter(|text| text.contains(sentence))
        .count();
    let retries = controls(blocks)
        .into_iter()
        .filter(|control| {
            matches!(
                control,
                Control::Button {
                    act: Act::Refresh,
                    ..
                }
            )
        })
        .count();
    (lines, retries)
}

/// Check Again, a tab that asks again, and the follow read start their own wait. A
/// wait measured from the previous read shows Working at once.
#[test]
fn a_later_read_waits_from_when_it_was_asked() {
    let mut hub = Hub::new();
    hub.opened(Page::ThisPc);
    hub.set_clock(300);
    assert_eq!(texts(&hub.blocks(Page::ThisPc)), [words::WORKING]);
    hub.outcome(
        Page::ThisPc,
        Outcome::Answer(Request::Status, Err(Fault::Failed)),
    );
    hub.set_clock(5_000);
    let _ = hub.act(Page::ThisPc, Act::Refresh, "", "");
    let shown = texts(&hub.blocks(Page::ThisPc));
    assert!(
        !shown.iter().any(|line| line == words::WORKING),
        "the new wait has not reached 300 ms: {shown:?}"
    );
    hub.set_clock(5_300);
    assert_eq!(texts(&hub.blocks(Page::ThisPc)), [words::WORKING]);
}

/// A read that is still waiting after ten seconds says so and offers Retry.
/// Working is only the first stretch.
#[test]
fn a_read_that_runs_ten_seconds_says_it_is_still_loading() {
    let mut hub = Hub::new();
    hub.opened(Page::ThisPc);
    hub.set_clock(300);
    assert_eq!(texts(&hub.blocks(Page::ThisPc)), [words::WORKING]);
    assert_eq!(hub.wake_in(300), Some(10_000 - 300));
    hub.set_clock(10_000);
    let blocks = hub.blocks(Page::ThisPc);
    let shown = texts(&blocks);
    assert!(
        shown.contains(&words::STILL_LOADING.to_owned()),
        "{shown:?}"
    );
    assert!(
        !shown.iter().any(|line| line == words::WORKING),
        "{shown:?}"
    );
    assert!(is_enabled(button(&controls(&blocks), words::RETRY)));
}

#[test]
fn computers_says_still_loading_and_retry_does_not_ask_twice() {
    let mut hub = Hub::new();
    let first = hub.opened(Page::Devices);
    assert_eq!(
        first
            .iter()
            .filter(|job| matches!(job, Job::Ask(Request::Status)))
            .count(),
        1
    );
    hub.set_clock(300);
    assert!(matches!(hub.host_block(), Reading::Waiting));
    assert!(matches!(hub.live_links(), Reading::Waiting));
    hub.set_clock(STILL_MS);
    assert!(matches!(hub.host_block(), Reading::Still));
    assert!(matches!(hub.live_links(), Reading::Still));
    let again = hub.act(Page::Devices, Act::Refresh, "", "");
    assert!(
        !again.iter().any(|job| matches!(job, Job::Ask(_))),
        "{again:?}"
    );
    assert!(
        matches!(hub.host_block(), Reading::Quiet),
        "Retry starts the host's wait again"
    );
    assert!(matches!(hub.live_links(), Reading::Quiet));
    hub.outcome(
        Page::Devices,
        Outcome::Answer(Request::Status, Err(Fault::Failed)),
    );
    let retried = hub.act(Page::Devices, Act::Refresh, "", "");
    assert_eq!(
        retried
            .iter()
            .filter(|job| matches!(job, Job::Ask(Request::Status)))
            .count(),
        1,
        "{retried:?}"
    );
}

#[test]
fn a_failed_status_stays_failed_while_its_follow_read_is_out() {
    let mut hub = Hub::new();
    hub.opened(Page::Devices);
    hub.outcome(
        Page::Devices,
        Outcome::Answer(Request::Status, Err(Fault::Failed)),
    );
    assert!(matches!(
        hub.host_block(),
        Reading::Failed { stale: None, .. }
    ));
    let jobs = hub.follow(Page::Devices);
    assert!(
        jobs.iter()
            .any(|job| matches!(job, Job::Ask(Request::Status))),
        "{jobs:?}"
    );
    assert!(
        matches!(hub.host_block(), Reading::Failed { stale: None, .. }),
        "a follow read leaves the failure up, {:?}",
        hub.host_block()
    );
    assert!(
        hub.follow(Page::Devices).is_empty(),
        "the follow ask stays the one already out"
    );
}

/// Check Again while that follow is still out asks for the status again. The failure stays,
/// so Search, Show and Paste Guest Link stay off until the new read succeeds. An answer from
/// the follow that was already out does not replace it.
#[test]
fn check_again_asks_while_the_failed_status_follow_is_out() {
    let mut hub = Hub::new();
    hub.opened(Page::Devices);
    hub.outcome(
        Page::Devices,
        Outcome::Answer(Request::Status, Err(Fault::Failed)),
    );
    let follow = hub.follow(Page::Devices);
    assert!(
        follow
            .iter()
            .any(|job| matches!(job, Job::Ask(Request::Status))),
        "{follow:?}"
    );
    let followed = hub.status_round();
    let again = hub.act(Page::Devices, Act::Refresh, "", "");
    assert!(
        again
            .iter()
            .any(|job| matches!(job, Job::Ask(Request::Status))),
        "Check Again asks while the follow is out, {again:?}"
    );
    assert!(
        matches!(hub.host_block(), Reading::Failed { stale: None, .. }),
        "the failure stays until the new read succeeds, {:?}",
        hub.host_block()
    );
    let retried = hub.status_round();
    hub.outcome(
        Page::Devices,
        Outcome::from_ask(
            Some(followed),
            Request::Status,
            Ok(Answer::Status(Box::new(status(
                HostState::NotRunning,
                None,
            )))),
        ),
    );
    assert!(
        matches!(hub.host_block(), Reading::Failed { stale: None, .. }),
        "the follow's late answer is dropped, {:?}",
        hub.host_block()
    );
    hub.outcome(
        Page::Devices,
        Outcome::from_ask(
            Some(retried),
            Request::Status,
            Ok(Answer::Status(Box::new(status(
                HostState::NotRunning,
                None,
            )))),
        ),
    );
    assert!(
        matches!(hub.host_block(), Reading::Got(_)),
        "Check Again's own answer is the one that lands, {:?}",
        hub.host_block()
    );
}

#[test]
fn the_account_retry_on_settings_starts_the_status_wait_again() {
    let mut hub = Hub::new();
    hub.opened(Page::Devices);
    hub.set_clock(STILL_MS);
    assert!(matches!(hub.host_block(), Reading::Still));
    let jobs = hub.act(Page::Settings, Act::Refresh, "", "");
    assert!(
        !jobs.iter().any(|job| matches!(job, Job::Ask(_))),
        "{jobs:?}"
    );
    assert!(
        matches!(hub.host_block(), Reading::Quiet | Reading::Waiting),
        "Settings Retry starts the status wait again, {:?}",
        hub.host_block()
    );
}

#[test]
fn a_stop_that_is_still_waiting_retries_the_stop() {
    let mut hub = with(
        Page::GuestLinks,
        status(running("vacant"), Some("owner@example.com")),
    );
    hub.act(Page::GuestLinks, Act::CreateLink, "", "");
    hub.outcome(
        Page::GuestLinks,
        Outcome::Guest(GuestEvent::Ready {
            url: "https://relay.example/g/secret".to_owned(),
        }),
    );
    assert_eq!(
        hub.act(Page::GuestLinks, Act::TurnOffLink, "", ""),
        [Job::StopGuest]
    );
    hub.set_clock(STILL_MS);
    let blocks = hub.blocks(Page::GuestLinks);
    assert!(
        texts(&blocks).contains(&words::STILL_LOADING.to_owned()),
        "{:?}",
        texts(&blocks)
    );
    assert!(
        controls(&blocks).iter().any(|control| matches!(
            control,
            Control::Button {
                act: Act::TurnOffLink,
                label,
                ..
            } if label == words::RETRY
        )),
        "{:?}",
        controls(&blocks)
    );
    assert_eq!(
        hub.act(Page::GuestLinks, Act::TurnOffLink, "", ""),
        [Job::StopGuest]
    );
}

/// A link turned off while it was still being made stays off when its address lands: the page
/// never says it is live or shows the address, Copy or Turn Off Link again.
#[test]
fn an_address_that_lands_after_the_link_was_turned_off_is_not_shown() {
    let mut hub = with(
        Page::GuestLinks,
        status(running("vacant"), Some("owner@example.com")),
    );
    hub.act(Page::GuestLinks, Act::CreateLink, "", "");
    assert_eq!(
        hub.act(Page::GuestLinks, Act::TurnOffLink, "", ""),
        [Job::StopGuest]
    );
    let follow = hub.outcome(
        Page::GuestLinks,
        Outcome::Guest(GuestEvent::Ready {
            url: "https://relay.example/g/secret".to_owned(),
        }),
    );
    assert!(follow.is_empty(), "{follow:?}");
    assert!(
        matches!(hub.guest_view().link, LinkView::Stopping { .. }),
        "{:?}",
        hub.guest_view().link
    );
    let blocks = hub.blocks(Page::GuestLinks);
    let said = texts(&blocks);
    assert!(!said.contains(&words::LINK_LIVE.to_owned()), "{said:?}");
    assert!(
        !blocks.iter().any(|b| matches!(b, Block::Secret(_))),
        "{blocks:?}"
    );
    assert!(hub.act(Page::GuestLinks, Act::CopyLink, "", "").is_empty());
}

/// One missing rdx is one sentence and one Check Again, on Computers' reads and on
/// This PC, including after a host was known and every read then fails.
#[test]
fn a_missing_rdx_is_one_failure_with_one_retry() {
    let mut hub = Hub::new();
    hub.set_clock(600);
    hub.opened(Page::ThisPc);
    hub.outcome(
        Page::ThisPc,
        Outcome::Answer(Request::Status, Err(Fault::Failed)),
    );
    hub.outcome(
        Page::ThisPc,
        Outcome::Answer(Request::Pairings, Err(Fault::Failed)),
    );
    assert_eq!(failure_copies(&hub.blocks(Page::ThisPc)), (1, 1));

    let mut kept = with(Page::ThisPc, status(HostState::NotRunning, None));
    kept.outcome(
        Page::ThisPc,
        Outcome::Answer(Request::Status, Err(Fault::Failed)),
    );
    kept.outcome(
        Page::ThisPc,
        Outcome::Answer(Request::Pairings, Err(Fault::Failed)),
    );
    let kept_blocks = kept.blocks(Page::ThisPc);
    assert_eq!(
        failure_copies(&kept_blocks),
        (1, 1),
        "a known host keeps one failure and one retry"
    );
    assert!(
        texts(&kept_blocks).iter().any(|line| line.contains("UTC")),
        "last updated says when the host was read: {:?}",
        texts(&kept_blocks)
    );
    assert!(
        !is_enabled(button(&controls(&kept_blocks), words::START_HOSTING)),
        "a stale host cannot be started"
    );

    let mut links = with(Page::GuestLinks, status(HostState::NotRunning, None));
    links.outcome(
        Page::GuestLinks,
        Outcome::Answer(Request::Status, Err(Fault::Failed)),
    );
    links.outcome(
        Page::GuestLinks,
        Outcome::Answer(Request::GuestLinks, Err(Fault::Failed)),
    );
    links.outcome(
        Page::GuestLinks,
        Outcome::Answer(Request::AccountPlan, Err(Fault::Failed)),
    );
    assert_eq!(failure_copies(&links.blocks(Page::GuestLinks)), (1, 1));
}

/// Welcome lists what an account adds only once the host says nobody is signed in. Before
/// that, and once someone is signed in, the list is absent.
#[test]
fn the_welcome_lists_what_an_account_adds_only_to_someone_signed_out() {
    let mut hub = Hub::new();
    hub.opened(Page::Welcome);
    assert_eq!(hub.step(), Step::Account);
    let gains = words::ACCOUNT_GAINS_TITLE.to_owned();
    assert!(!texts(&hub.blocks(Page::Welcome)).contains(&gains));

    hub.outcome(
        Page::Welcome,
        Outcome::Answer(Request::Status, Err(Fault::Failed)),
    );
    assert!(!texts(&hub.blocks(Page::Welcome)).contains(&gains));

    let mut signed_out = Hub::new();
    signed_out.opened(Page::Welcome);
    signed_out.outcome(
        Page::Welcome,
        Outcome::Answer(
            Request::Status,
            Ok(Answer::Status(Box::new(status(
                HostState::NotRunning,
                None,
            )))),
        ),
    );
    assert!(texts(&signed_out.blocks(Page::Welcome)).contains(&gains));

    let signed_in = with(
        Page::Welcome,
        status(HostState::NotRunning, Some("dana@example.com")),
    );
    assert!(!texts(&signed_in.blocks(Page::Welcome)).contains(&gains));
}

/// The tabs are the pane without Account, which the email opens, and without the Welcome.
#[test]
fn the_tabs_leave_account_to_the_email() {
    assert_eq!(
        Page::TABS,
        [
            Page::Devices,
            Page::ThisPc,
            Page::GuestLinks,
            Page::Settings
        ]
    );
}

/// The word with the live dot stands only while the host runs and is not stopping.
#[test]
fn the_hosting_word_stands_only_while_the_host_runs_and_is_not_stopping() {
    let word = |host| with(Page::ThisPc, status(host, None)).hosting_word();
    assert_eq!(
        word(session(HostStart::Background, None)),
        Some(words::HOSTING)
    );
    assert_eq!(word(session(HostStart::Stopping, None)), None);
    assert_eq!(word(HostState::NotRunning), None);
    assert_eq!(word(HostState::Unreadable), None);
    assert_eq!(Hub::new().hosting_word(), None);
}

/// The lead, its button, then the four switches one after another with no heading between,
/// so the shell can draw them as one card; the Windows elevated card follows.
#[test]
fn this_pc_opens_with_the_lead_its_button_and_the_switch_cards_in_a_row() {
    let hub = with(Page::ThisPc, status(HostState::NotRunning, None));
    let blocks = hub.blocks(Page::ThisPc);
    assert!(matches!(blocks[0], Block::Hero { .. }));
    assert!(matches!(&blocks[1], Block::Buttons(c) if c.len() == 1));
    let switch_titles: Vec<&str> = blocks[2..]
        .iter()
        .take_while(|block| {
            matches!(block, Block::Card { controls, .. }
                if matches!(controls.as_slice(), [Control::Switch { .. }]))
        })
        .map(|block| match block {
            Block::Card { title, .. } => title.as_str(),
            _ => unreachable!(),
        })
        .collect();
    assert_eq!(
        switch_titles,
        [
            words::LAN_HOSTING,
            words::SHARE_SOUND,
            rdx_words::mic::HOST_MIC_SETTING,
            words::MEDIA_INSIDE_TAILSCALE,
            words::DIRECT_P2P,
            words::START_AT_SIGN_IN,
            words::ELEVATED,
        ]
    );
}

#[test]
fn a_switch_asks_for_the_state_it_was_turned_to() {
    let mut hub = with(Page::ThisPc, status(HostState::NotRunning, None));
    let lan = controls(&hub.blocks(Page::ThisPc))
        .into_iter()
        .find_map(|c| match c {
            Control::Switch {
                act: act @ Act::Lan(_),
                on,
                ..
            } => Some((act, on)),
            _ => None,
        })
        .expect("a LAN switch");
    assert_eq!(lan, (Act::Lan(false), false), "as the file holds it");
    let jobs = hub.act(Page::ThisPc, lan.0.turned(true), "", "");
    assert_eq!(
        jobs,
        [Job::Ask(Request::Setting {
            setting: HostSetting::Lan,
            on: true
        })]
    );
}

/// RDX Hosted is a switch as the file holds it, saved through `rdx host web`, and a platform
/// whose host takes no web session shows none.
#[test]
fn the_rdx_hosted_switch_asks_rdx_host_web_and_is_absent_where_the_host_takes_none() {
    let mut hub = with(Page::ThisPc, status(HostState::NotRunning, None));
    let blocks = hub.blocks(Page::ThisPc);
    assert!(texts(&blocks).contains(&words::RDX_HOSTED.to_owned()));
    let web = controls(&blocks)
        .into_iter()
        .find_map(|c| match c {
            Control::Switch {
                act: act @ Act::Web(_),
                on,
                ..
            } => Some((act, on)),
            _ => None,
        })
        .expect("an RDX Hosted switch");
    assert_eq!(web, (Act::Web(true), true), "as the file holds it");
    let jobs = hub.act(Page::ThisPc, web.0.turned(false), "", "");
    assert_eq!(
        jobs,
        [Job::Ask(Request::Setting {
            setting: HostSetting::Web,
            on: false
        })]
    );

    let mut without = status(HostState::NotRunning, None);
    without.web = None;
    let hub = with(Page::ThisPc, without);
    assert!(!texts(&hub.blocks(Page::ThisPc)).contains(&words::RDX_HOSTED.to_owned()));
}

/// Direct peer-to-peer is a switch as the file holds it, saved through `rdx host p2p`, and a
/// platform whose host does not follow it (Linux) shows none.
#[test]
fn the_direct_p2p_switch_asks_host_p2p_and_is_absent_where_the_host_takes_none() {
    let mut hub = with(Page::ThisPc, status(HostState::NotRunning, None));
    let blocks = hub.blocks(Page::ThisPc);
    assert!(texts(&blocks).contains(&words::DIRECT_P2P.to_owned()));
    assert!(texts(&blocks).contains(&words::DIRECT_P2P_NOTE.to_owned()));
    let p2p = controls(&blocks)
        .into_iter()
        .find_map(|c| match c {
            Control::Switch {
                act: act @ Act::GuestDirectP2p(_),
                on,
                ..
            } => Some((act, on)),
            _ => None,
        })
        .expect("a Direct P2P switch");
    assert_eq!(p2p, (Act::GuestDirectP2p(false), false), "off by default");
    let jobs = hub.act(Page::ThisPc, p2p.0.turned(true), "", "");
    assert_eq!(
        jobs,
        [Job::Ask(Request::Setting {
            setting: HostSetting::GuestDirectP2p,
            on: true,
        })]
    );

    let mut without = status(HostState::NotRunning, None);
    without.guest_direct_p2p = None;
    let hub = with(Page::ThisPc, without);
    assert!(!texts(&hub.blocks(Page::ThisPc)).contains(&words::DIRECT_P2P.to_owned()));
}

fn with_password(set: bool) -> Hub {
    let mut state = status(HostState::NotRunning, None);
    state.web_password = Some(WebPasswordState {
        set,
        line: "What rdx host web says of the password.".to_owned(),
    });
    with(Page::ThisPc, state)
}

fn fields(blocks: &[Block]) -> Vec<Field> {
    blocks
        .iter()
        .filter_map(|block| match block {
            Block::Field { field, .. } => Some(*field),
            _ => None,
        })
        .collect()
}

/// The connection password is set by typing it twice: the two fields show only once asked
/// for, two that differ send nothing, and the same two go to `rdx` as typed.
#[test]
fn the_connection_password_is_sent_only_when_both_fields_agree() {
    let mut hub = with_password(false);
    let blocks = hub.blocks(Page::ThisPc);
    assert!(texts(&blocks).contains(&"What rdx host web says of the password.".to_owned()));
    assert!(fields(&blocks).is_empty(), "no fields until asked for");
    assert!(button(&controls(&blocks), words::REMOVE_PASSWORD).is_none());
    assert_eq!(hub.act(Page::ThisPc, Act::EditPassword, "", ""), []);
    let blocks = hub.blocks(Page::ThisPc);
    assert_eq!(fields(&blocks), [Field::Password, Field::PasswordAgain]);

    assert_eq!(
        hub.set_password(Page::ThisPc, "correct horse", "correct hose"),
        []
    );
    assert_eq!(
        told_of(&mut hub),
        [(words::PASSWORD_MISMATCH.to_owned(), false)]
    );
    assert_eq!(
        hub.set_password(Page::ThisPc, "correct horse", "correct horse"),
        [Job::Ask(Request::WebPassword {
            password: Secret::new("correct horse")
        })]
    );
    assert!(
        fields(&hub.blocks(Page::ThisPc)).is_empty(),
        "the fields go once the password was handed over"
    );

    // Leaving the page closes the password fields.
    hub.outcome(
        Page::ThisPc,
        Outcome::Answer(
            Request::WebPassword {
                password: Secret::new("correct horse"),
            },
            Ok(Answer::Done(Done {
                ok: true,
                lines: Vec::new(),
            })),
        ),
    );
    assert_eq!(hub.act(Page::ThisPc, Act::EditPassword, "", ""), []);
    assert_eq!(
        fields(&hub.blocks(Page::ThisPc)),
        [Field::Password, Field::PasswordAgain]
    );
    hub.left();
    assert!(
        fields(&hub.blocks(Page::ThisPc)).is_empty(),
        "leaving the page resets editing_password"
    );
}

/// A saved password can be removed and its wrong tries reset, each through `rdx`.
#[test]
fn a_saved_connection_password_can_be_removed_or_its_tries_reset() {
    let mut hub = with_password(true);
    let blocks = hub.blocks(Page::ThisPc);
    assert!(is_enabled(button(
        &controls(&blocks),
        words::CHANGE_PASSWORD
    )));
    assert_eq!(
        hub.act(Page::ThisPc, Act::ClearPassword, "", ""),
        [Job::Ask(Request::WebPasswordClear)]
    );
    let mut hub = with_password(true);
    assert_eq!(
        hub.act(Page::ThisPc, Act::ResetPasswordTries, "", ""),
        [Job::Ask(Request::WebPasswordResetAttempts)]
    );
}

#[test]
fn the_firewall_card_offers_allow_until_the_rules_are_in_place() {
    let hub = with(Page::ThisPc, status(HostState::NotRunning, None));
    let blocks = hub.blocks(Page::ThisPc);
    assert!(texts(&blocks).contains(&"Rules are missing.".to_owned()));
    assert!(is_enabled(button(&controls(&blocks), crate::words::ALLOW)));

    let mut in_place = status(HostState::NotRunning, None);
    in_place.firewall = Some(FirewallState {
        in_place: true,
        public_network: false,
        can_allow: false,
        lines: Vec::new(),
    });
    let hub = with(Page::ThisPc, in_place);
    let blocks = hub.blocks(Page::ThisPc);
    assert!(texts(&blocks).contains(&words::FIREWALL_IN_PLACE.to_owned()));
    assert!(button(&controls(&blocks), crate::words::ALLOW).is_none());
}

#[test]
fn public_network_firewall_warns_on_this_pc_welcome_and_pairing_section() {
    let mut public_only = status(running("vacant"), None);
    public_only.firewall = Some(FirewallState {
        in_place: false,
        public_network: true,
        can_allow: false,
        lines: vec![rdx_words::FIREWALL_PUBLIC_NETWORK.to_owned()],
    });
    let mut hub = with(Page::ThisPc, public_only.clone());
    let this_pc = hub.blocks(Page::ThisPc);
    assert!(texts(&this_pc).contains(&words::FIREWALL_PUBLIC_NETWORK_TITLE.to_owned()));
    assert!(texts(&this_pc).contains(&rdx_words::FIREWALL_PUBLIC_NETWORK.to_owned()));
    assert!(texts(&this_pc).contains(&words::FIREWALL_PAIRING_PUBLIC_NOTE.to_owned()));
    assert!(is_enabled(button(
        &controls(&this_pc),
        rdx_words::OPEN_WINDOWS_NETWORK_SETTINGS
    )));
    assert!(button(&controls(&this_pc), crate::words::ALLOW).is_none());

    let pairing_blocks: Vec<Block> = this_pc
        .iter()
        .skip_while(|block| !matches!(block, Block::Heading(h) if h == words::SECTION_PAIRING))
        .skip(1)
        .take_while(|block| !matches!(block, Block::Heading(_)))
        .cloned()
        .collect();
    assert!(texts(&pairing_blocks).contains(&words::FIREWALL_PUBLIC_NETWORK_TITLE.to_owned()));
    assert!(texts(&pairing_blocks).contains(&words::FIREWALL_PAIRING_PUBLIC_NOTE.to_owned()));
    assert!(is_enabled(button(
        &controls(&pairing_blocks),
        rdx_words::OPEN_WINDOWS_NETWORK_SETTINGS
    )));

    assert_eq!(
        hub.act(Page::ThisPc, Act::OpenNetworkSettings, "", ""),
        [Job::Open(rdx_words::WINDOWS_NETWORK_SETTINGS_URL)]
    );

    if !cfg!(target_os = "macos") {
        let mut welcome_hub = with(Page::Welcome, public_only);
        welcome_hub.act(Page::Welcome, Act::WelcomeNext, "", "");
        assert_eq!(welcome_hub.step(), Step::Network);
        let welcome = welcome_hub.blocks(Page::Welcome);
        assert!(texts(&welcome).contains(&words::FIREWALL_PUBLIC_NETWORK_TITLE.to_owned()));
        assert!(texts(&welcome).contains(&rdx_words::FIREWALL_PUBLIC_NETWORK.to_owned()));
        assert!(is_enabled(button(
            &controls(&welcome),
            rdx_words::OPEN_WINDOWS_NETWORK_SETTINGS
        )));
        assert!(button(&controls(&welcome), crate::words::ALLOW).is_none());
    }

    let mut public_and_missing = status(running("vacant"), None);
    public_and_missing.firewall = Some(FirewallState {
        in_place: false,
        public_network: true,
        can_allow: true,
        lines: vec![rdx_words::FIREWALL_PUBLIC_NETWORK.to_owned()],
    });
    let mut hub = with(Page::ThisPc, public_and_missing);
    let blocks = hub.blocks(Page::ThisPc);
    assert!(is_enabled(button(
        &controls(&blocks),
        rdx_words::OPEN_WINDOWS_NETWORK_SETTINGS
    )));
    assert!(is_enabled(button(&controls(&blocks), crate::words::ALLOW)));
    let _ = hub.act(Page::ThisPc, Act::AllowFirewall, "", "");
    hub.outcome(
        Page::ThisPc,
        Outcome::Answer(
            Request::AllowFirewall,
            Ok(Answer::Done(Done {
                ok: false,
                lines: vec![rdx_words::FIREWALL_PUBLIC_NETWORK_AFTER_ALLOW.to_owned()],
            })),
        ),
    );
    let after = hub.blocks(Page::ThisPc);
    assert!(texts(&after).contains(&rdx_words::FIREWALL_PUBLIC_NETWORK_AFTER_ALLOW.to_owned()));
}

#[test]
fn firewall_card_hides_allow_button_when_non_public_cannot_be_allowed() {
    let mut shielded = status(running("vacant"), None);
    let detail = "Windows Defender Firewall blocks all incoming connections on the private LAN, so other devices there cannot connect. RDX does not change that setting.";
    shielded.firewall = Some(FirewallState {
        in_place: false,
        public_network: false,
        can_allow: false,
        lines: vec![detail.to_owned()],
    });
    let hub = with(Page::ThisPc, shielded);
    let blocks = hub.blocks(Page::ThisPc);
    assert!(texts(&blocks).contains(&words::FIREWALL.to_owned()));
    assert!(texts(&blocks).contains(&detail.to_owned()));
    assert!(button(&controls(&blocks), crate::words::ALLOW).is_none());
    assert!(button(&controls(&blocks), rdx_words::OPEN_WINDOWS_NETWORK_SETTINGS).is_none());
}

#[test]
fn a_pairing_code_shows_with_its_countdown_and_goes_when_it_ends() {
    let mut hub = with(Page::ThisPc, status(running("vacant"), None));
    assert_eq!(hub.act(Page::ThisPc, Act::ShowCode, "", ""), [Job::Code]);
    hub.outcome(
        Page::ThisPc,
        Outcome::Code(Ok(Answer::PairingCode(PairingCode {
            code: "ABCD-EFGH".to_owned(),
            expires_in_secs: 2,
            invitation: None,
            lines: Vec::new(),
        }))),
    );
    let said = texts(&hub.blocks(Page::ThisPc));
    assert!(said.contains(&"ABCD-EFGH".to_owned()));
    assert!(said.iter().any(|t| t.ends_with(&words::code_expires_in(2))));
    assert!(hub.tick());
    assert!(hub.code().is_some());
    assert!(hub.tick());
    assert!(hub.code().is_none(), "ended");
    assert!(!hub.tick(), "nothing to count");
}

/// A shown code carries the invitation a phone scans, and Done takes it off the page.
#[test]
fn a_shown_code_carries_its_invitation_and_done_takes_it_away() {
    let mut hub = with(Page::ThisPc, status(running("vacant"), None));
    hub.outcome(
        Page::ThisPc,
        Outcome::Code(Ok(Answer::PairingCode(PairingCode {
            code: "ABCD-EFGH".to_owned(),
            expires_in_secs: 60,
            invitation: Some("RDX://PAIR/1/EXAMPLE".to_owned()),
            lines: Vec::new(),
        }))),
    );
    let blocks = hub.blocks(Page::ThisPc);
    assert!(blocks.iter().any(|block| matches!(
        block,
        Block::Code { invitation: Some(text), .. } if text.as_str() == "RDX://PAIR/1/EXAMPLE"
    )));
    let shown = controls(&blocks);
    let Some(Control::Button { act, .. }) = button(&shown, words::DONE) else {
        panic!("a Done button");
    };
    assert!(hub.act(Page::ThisPc, act.clone(), "", "").is_empty());
    assert!(hub.code().is_none());
    let controls = controls(&hub.blocks(Page::ThisPc));
    assert!(button(&controls, words::DONE).is_none());
}

/// A code the host closed before the app's word that it drew it came is taken off the
/// page, and the page says why.
#[test]
fn a_code_the_host_closed_before_it_was_drawn_goes_and_the_page_says_so() {
    let mut hub = with(Page::ThisPc, status(running("vacant"), None));
    hub.outcome(
        Page::ThisPc,
        Outcome::Code(Ok(Answer::PairingCode(PairingCode {
            code: "ABCD-EFGH".to_owned(),
            expires_in_secs: 60,
            invitation: None,
            lines: Vec::new(),
        }))),
    );
    assert!(hub.code().is_some());
    hub.outcome(Page::ThisPc, Outcome::CodeNotShown);
    assert!(hub.code().is_none());
    assert!(!texts(&hub.blocks(Page::ThisPc)).contains(&"ABCD-EFGH".to_owned()));
    assert_eq!(
        told_of(&mut hub),
        [(rdx_words::app_bridge::CODE_NOT_SHOWN.to_owned(), false)]
    );
}

#[test]
fn signing_in_sends_a_code_to_the_email_typed_and_signs_in_with_the_code_typed() {
    let mut hub = with(Page::Account, status(HostState::NotRunning, None));
    let blocks = hub.blocks(Page::Account);
    assert!(blocks.contains(&Block::Field {
        field: Field::Email,
        label: words::EMAIL.to_owned()
    }));
    assert!(hub.act(Page::Account, Act::SendCode, "  ", "").is_empty());
    assert_eq!(
        told_of(&mut hub),
        [(words::ENTER_EMAIL.to_owned(), false)],
        "empty email explains what is missing"
    );
    assert!(
        hub.act(Page::Account, Act::ResendCode, "", "").is_empty(),
        "resend does nothing before a code was sent"
    );
    let send = Request::AccountSendCode {
        email: "owner@example.com".to_owned(),
    };
    assert_eq!(
        hub.act(Page::Account, Act::SendCode, " owner@example.com ", ""),
        [Job::Ask(send.clone())]
    );
    assert!(
        button(
            &controls(&hub.blocks(Page::Account)),
            rdx_words::interface::SENDING_CODE
        )
        .is_some(),
        "SendCode shows busy label while in flight"
    );
    hub.outcome(
        Page::Account,
        Outcome::Answer(
            send.clone(),
            Ok(Answer::Done(Done {
                ok: true,
                lines: Vec::new(),
            })),
        ),
    );
    let blocks = hub.blocks(Page::Account);
    assert!(texts(&blocks).contains(&words::code_sent_to("owner@example.com")));
    assert!(blocks.iter().any(|b| matches!(
        b,
        Block::Field {
            field: Field::Code,
            ..
        }
    )));
    assert!(is_enabled(button(
        &controls(&blocks),
        rdx_words::interface::RESEND_CODE
    )));

    // Submitting an empty sign-in code explains what is missing instead of silently ignoring it.
    assert!(hub.act(Page::Account, Act::SignIn, "", "   ").is_empty());
    assert_eq!(
        told_of(&mut hub),
        [(words::ENTER_SIGN_IN_CODE.to_owned(), false)]
    );

    // Resend Code re-asks AccountSendCode for the same email and shows its busy label while out.
    assert_eq!(
        hub.act(Page::Account, Act::ResendCode, "", ""),
        [Job::Ask(send.clone())]
    );
    assert!(button(
        &controls(&hub.blocks(Page::Account)),
        rdx_words::interface::SENDING_CODE
    )
    .is_some());
    hub.outcome(
        Page::Account,
        Outcome::Answer(
            send,
            Ok(Answer::Done(Done {
                ok: true,
                lines: Vec::new(),
            })),
        ),
    );

    // The email the code went to is the one signed in with, whatever the field holds now.
    assert_eq!(
        hub.act(Page::Account, Act::SignIn, "other@example.com", "123456"),
        [Job::Ask(Request::AccountSignIn {
            email: "owner@example.com".to_owned(),
            code: "123456".to_owned()
        })]
    );
    assert!(
        button(
            &controls(&hub.blocks(Page::Account)),
            rdx_words::interface::SIGNING_IN
        )
        .is_some(),
        "SignIn shows busy label while in flight"
    );
}

#[test]
fn a_refused_code_request_leaves_the_email_step_and_says_why() {
    let mut hub = with(Page::Account, status(HostState::NotRunning, None));
    let send = Request::AccountSendCode {
        email: "owner@example.com".to_owned(),
    };
    hub.act(Page::Account, Act::SendCode, "owner@example.com", "");
    hub.outcome(
        Page::Account,
        Outcome::Answer(
            send,
            Ok(Answer::Refused {
                sentence: "That email has no RDX account.".to_owned(),
            }),
        ),
    );
    let blocks = hub.blocks(Page::Account);
    // The sentence is a toast, not a line of the page.
    assert!(!texts(&blocks).contains(&"That email has no RDX account.".to_owned()));
    assert_eq!(
        told_of(&mut hub),
        [("That email has no RDX account.".to_owned(), false)]
    );
    assert!(told_of(&mut hub).is_empty(), "told once");
    assert!(blocks.iter().any(|b| matches!(
        b,
        Block::Field {
            field: Field::Email,
            ..
        }
    )));
}

#[test]
fn a_guest_link_needs_an_account_and_a_host_and_its_address_is_copied_never_said_elsewhere() {
    let hub = with(Page::GuestLinks, status(running("vacant"), None));
    let blocks = hub.blocks(Page::GuestLinks);
    assert!(texts(&blocks).contains(&words::GUEST_NEEDS_ACCOUNT.to_owned()));
    assert!(!is_enabled(button(&controls(&blocks), words::CREATE_LINK)));

    let hub = with(
        Page::GuestLinks,
        status(HostState::NotRunning, Some("owner@example.com")),
    );
    assert!(texts(&hub.blocks(Page::GuestLinks)).contains(&words::GUEST_NEEDS_HOSTING.to_owned()));

    let mut hub = with(
        Page::GuestLinks,
        status(running("vacant"), Some("owner@example.com")),
    );
    hub.act(Page::GuestLinks, Act::GuestDuration(0), "", "");
    hub.act(
        Page::GuestLinks,
        Act::GuestControl(false).turned(true),
        "",
        "",
    );
    assert_eq!(
        hub.act(Page::GuestLinks, Act::CreateLink, "", ""),
        [Job::Guest {
            seconds: Some(words::GUEST_DURATIONS[0]),
            input: true,
            audio: false,
            mic: false,
        }]
    );
    assert!(
        hub.act(Page::GuestLinks, Act::CreateLink, "", "")
            .is_empty(),
        "one link at a time"
    );
    // The choices stay as they were while the link lives.
    assert!(!controls(&hub.blocks(Page::GuestLinks))
        .iter()
        .any(|c| matches!(c, Control::Menu { enabled: true, .. })));
    let url = "https://relay.example/g/secret";
    hub.outcome(
        Page::GuestLinks,
        Outcome::Guest(GuestEvent::Ready {
            url: url.to_owned(),
        }),
    );
    let blocks = hub.blocks(Page::GuestLinks);
    assert_eq!(
        blocks
            .iter()
            .filter(|b| matches!(b, Block::Secret(shown) if shown.as_str() == url))
            .count(),
        1
    );
    assert_eq!(
        texts(&blocks)
            .iter()
            .filter(|t| t.contains("secret"))
            .count(),
        1,
        "the address is in no other block"
    );
    assert_eq!(
        hub.act(Page::GuestLinks, Act::CopyLink, "", ""),
        [Job::Copy(Zeroizing::new(url.to_owned()))]
    );
    assert_eq!(
        hub.act(Page::GuestLinks, Act::TurnOffLink, "", ""),
        [Job::StopGuest]
    );
    let follow = hub.outcome(
        Page::GuestLinks,
        Outcome::Guest(GuestEvent::Ended {
            ok: true,
            line: Some("The link is off.".to_owned()),
        }),
    );
    assert!(
        follow.contains(&Job::Ask(Request::GuestLinks)),
        "{follow:?}"
    );
    let said = texts(&hub.blocks(Page::GuestLinks));
    assert!(said.contains(&"The link is off.".to_owned()));
    assert!(
        !said.iter().any(|t| t.contains("secret")),
        "gone with the link"
    );
}

#[test]
fn a_live_link_in_the_list_can_be_revoked_and_the_list_is_read_again() {
    let mut hub = with(
        Page::GuestLinks,
        status(running("vacant"), Some("owner@example.com")),
    );
    hub.outcome(
        Page::GuestLinks,
        Outcome::Answer(
            Request::GuestLinks,
            Ok(Answer::GuestLinks(GuestLinks {
                links: vec![GuestLinkRow {
                    id: "g1".to_owned(),
                    computer: "Den".to_owned(),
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
    let revoke = Act::Revoke("g1".to_owned());
    assert!(
        controls(&hub.blocks(Page::GuestLinks)).contains(&Control::Button {
            act: revoke.clone(),
            label: words::REVOKE.to_owned(),
            is_accent: false,
            enabled: true,
            hint: None,
            spoken: None,
        })
    );
    let request = Request::GuestRevoke {
        id: "g1".to_owned(),
    };
    assert_eq!(
        hub.act(Page::GuestLinks, revoke, "", ""),
        [Job::Ask(request.clone())]
    );
    let follow = hub.outcome(
        Page::GuestLinks,
        Outcome::Answer(
            request,
            Ok(Answer::Done(Done {
                ok: true,
                lines: vec!["Revoked.".to_owned()],
            })),
        ),
    );
    assert!(
        follow.contains(&Job::Ask(Request::GuestLinks)),
        "{follow:?}"
    );
}

#[test]
fn the_access_snippet_goes_to_the_clipboard_and_not_onto_the_page() {
    let mut hub = with(Page::ThisPc, status(HostState::NotRunning, None));
    let request = Request::AccessSnippet {
        devices: Vec::new(),
        all: true,
    };
    assert_eq!(
        hub.act(Page::ThisPc, Act::CopyAccessSnippet, "", ""),
        [Job::Ask(request.clone())]
    );
    let follow = hub.outcome(
        Page::ThisPc,
        Outcome::Answer(
            request,
            Ok(Answer::Done(Done {
                ok: true,
                lines: vec!["\"grants\": [".to_owned()],
            })),
        ),
    );
    assert_eq!(
        follow[0],
        Job::Copy(Zeroizing::new("\"grants\": [".to_owned()))
    );
    assert!(!texts(&hub.blocks(Page::ThisPc))
        .iter()
        .any(|t| t.contains("grants")));
    // Said once the clipboard took it.
    hub.outcome(Page::ThisPc, Outcome::Copied(true));
    let told = told_of(&mut hub);
    assert_eq!(told, [(words::COPIED.to_owned(), true)]);
    assert!(!told.iter().any(|(t, _)| t.contains("grants")));
}

#[test]
fn the_welcome_starts_with_signing_in_walks_the_macos_apps_order_and_only_done_marks_it_seen() {
    let mut hub = Hub::new();
    hub.opened(Page::Welcome);
    assert_eq!(hub.step(), Step::Account);
    let mut seen = vec![hub.step()];
    for _ in 0..5 {
        let jobs = hub.act(Page::Welcome, Act::WelcomeNext, "", "");
        assert!(!jobs.contains(&Job::WelcomeSeen));
        seen.push(hub.step());
    }
    assert_eq!(
        seen,
        [
            Step::Account,
            Step::Network,
            Step::Tailscale,
            Step::Host,
            Step::Done,
            Step::Done
        ]
    );
    hub.act(Page::Welcome, Act::WelcomeBack, "", "");
    assert_eq!(hub.step(), Step::Host);
    hub.act(Page::Welcome, Act::WelcomeNext, "", "");
    assert_eq!(
        hub.act(Page::Welcome, Act::WelcomeDone, "", ""),
        [Job::WelcomeSeen]
    );
}

#[test]
fn the_welcomes_tailscale_step_offers_tailscale_until_it_runs() {
    let mut hub = with(Page::Welcome, status(HostState::NotRunning, None));
    hub.act(Page::Welcome, Act::WelcomeNext, "", "");
    hub.act(Page::Welcome, Act::WelcomeNext, "", "");
    assert_eq!(hub.step(), Step::Tailscale);
    hub.outcome(
        Page::Welcome,
        Outcome::Answer(
            Request::Status,
            Ok(Answer::Status(Box::new(status(
                HostState::NotRunning,
                None,
            )))),
        ),
    );
    let blocks = hub.blocks(Page::Welcome);
    assert!(texts(&blocks).contains(&rdx_words::TAILSCALE_NOT_RUNNING.to_owned()));
    let get = button(&controls(&blocks), words::GET_TAILSCALE).cloned();
    assert!(is_enabled(get.as_ref()));
    assert_eq!(
        hub.act(Page::Welcome, Act::GetTailscale, "", ""),
        [Job::Open(words::TAILSCALE_DOWNLOAD)]
    );
}

fn pairing(id: &str, relationship: &str, status: &str) -> rdx_control::app_bridge::Pairing {
    rdx_control::app_bridge::Pairing {
        id: id.to_owned(),
        relationship: relationship.to_owned(),
        status: status.to_owned(),
        label: format!("label {id}"),
        name: None,
        is_typed_name: false,
        address: None,
    }
}

/// `rdx devices` still lists a forgotten pairing, but nothing can be done with it here, so the
/// page leaves it out; a pairing that did not finish says so in the app's words, never the
/// file's.
#[test]
fn the_saved_pairings_leave_a_forgotten_one_out_and_say_a_pending_one_in_the_apps_words() {
    let mut hub = with(Page::ThisPc, status(running("vacant"), None));
    let pairings = Pairings {
        pairings: vec![
            pairing("aaaa", "joinable_host", "paired"),
            pairing("bbbb", "controls_this_computer", "pending"),
            pairing("cccc", "joinable_host", "forgotten"),
        ],
        lines: Vec::new(),
    };
    hub.outcome(
        Page::ThisPc,
        Outcome::Answer(Request::Pairings, Ok(Answer::Pairings(pairings))),
    );
    let said = texts(&hub.blocks(Page::ThisPc));
    assert!(said.contains(&"label aaaa".to_owned()));
    assert!(said.contains(&words::PAIRED_HOST.to_owned()));
    let pending = format!("{} · {}", words::PAIRED_VIEWER, words::PAIRING_PENDING);
    assert!(said.contains(&pending), "{said:?}");
    assert!(!said.contains(&"label cccc".to_owned()), "{said:?}");
    assert!(!said.iter().any(|text| text.contains("pending")));
}

/// The card the saved pairings list draws for `listed`, as (drawn title, spoken title).
fn pairing_card_titles(listed: rdx_control::app_bridge::Pairing) -> (String, Option<String>) {
    let mut hub = with(Page::ThisPc, status(running("vacant"), None));
    let pairings = Pairings {
        pairings: vec![listed],
        lines: Vec::new(),
    };
    hub.outcome(
        Page::ThisPc,
        Outcome::Answer(Request::Pairings, Ok(Answer::Pairings(pairings))),
    );
    hub.blocks(Page::ThisPc)
        .into_iter()
        .find_map(|block| match block {
            Block::Card {
                title,
                spoken_title,
                controls,
                ..
            } if button(&controls, words::FORGET).is_some() => Some((title, spoken_title)),
            _ => None,
        })
        .expect("the pairing's card")
}

/// A name nobody typed here is drawn with the hint mark, as `rdx tui` marks it, and said
/// without it: a screen reader reads the mark as "tilde".
#[test]
fn a_pairing_named_by_a_hint_is_drawn_with_the_mark_and_said_without_it() {
    let mut hinted = pairing("aaaa", "joinable_host", "paired");
    hinted.label = format!("{}Placeholder laptop", rdx_words::app::HINT_MARK);
    assert_eq!(
        pairing_card_titles(hinted),
        (
            "~Placeholder laptop".to_owned(),
            Some("Placeholder laptop".to_owned())
        )
    );
}

/// A name a person typed is theirs, whatever it starts with: it is drawn and said as it is.
#[test]
fn a_typed_pairing_name_that_starts_with_the_mark_keeps_it_and_has_no_spoken_title() {
    let mut typed = pairing("aaaa", "joinable_host", "paired");
    typed.label = "~Placeholder laptop".to_owned();
    typed.is_typed_name = true;
    assert_eq!(
        pairing_card_titles(typed),
        ("~Placeholder laptop".to_owned(), None)
    );
}

fn plan(tier: PlanTier, unlocked: bool) -> AccountPlan {
    AccountPlan {
        tier,
        lines: Vec::new(),
        usage: Some(GuestUsage {
            used_bytes: 12_400_000_000,
            cap_bytes: Some(50_000_000_000),
            fair_use: false,
            period_ends_at: 1_794_297_600,
            passes: 3,
        }),
        features: [PremiumFeature::AppStreaming, PremiumFeature::GuestLinks]
            .into_iter()
            .map(|feature| rdx_control::app_bridge::FeatureAccess { feature, unlocked })
            .collect(),
    }
}

/// The Account page asks for the plan as it opens and shows it with the period's guest link
/// data and what it includes; Guest Links greys Create Link with its hint where the plan does
/// not unlock links; a plan not yet known greys nothing; signing out asks for the plan again.
#[test]
fn the_plan_shows_on_the_account_page_and_a_locked_feature_is_greyed_with_its_hint() {
    let mut hub = Hub::new();
    let jobs = hub.opened(Page::Account);
    assert!(jobs.contains(&Job::Ask(Request::AccountPlan)), "{jobs:?}");
    hub.outcome(
        Page::Account,
        Outcome::Answer(
            Request::Status,
            Ok(Answer::Status(Box::new(status(
                running("vacant"),
                Some("owner@example.com"),
            )))),
        ),
    );
    hub.set_clock(300);
    assert!(texts(&hub.blocks(Page::Account)).contains(&words::WORKING.to_owned()));
    assert_eq!(hub.unlocks(PremiumFeature::GuestLinks), None);
    let create =
        |hub: &Hub| button(&controls(&hub.blocks(Page::GuestLinks)), words::CREATE_LINK).cloned();
    assert!(
        is_enabled(create(&hub).as_ref()),
        "an unknown plan greys nothing"
    );

    hub.outcome(
        Page::Account,
        Outcome::Answer(
            Request::AccountPlan,
            Ok(Answer::AccountPlan(plan(PlanTier::Free, false))),
        ),
    );
    hub.set_clock(600);
    let blocks = hub.blocks(Page::Account);
    let shown = texts(&blocks);
    for line in [
        words::PLAN_TITLE,
        words::PLAN_FREE,
        words::GUEST_USAGE_TITLE,
        "12.4 GB of 50 GB",
        "Resets 10 Nov 2026 · 3 guest passes left",
        words::FEATURE_APP_STREAMING,
    ] {
        assert!(shown.contains(&line.to_owned()), "{line} in {shown:?}");
    }
    assert!(blocks.contains(&Block::Meter {
        title: words::GUEST_USAGE_TITLE.to_owned(),
        amount: "12.4 GB of 50 GB".to_owned(),
        per_mille: Some(248),
        note: Some("Resets 10 Nov 2026 · 3 guest passes left".to_owned()),
    }));
    assert!(blocks.contains(&Block::Feature {
        title: words::FEATURE_GUEST_LINKS.to_owned(),
        unlocked: false,
        hint: words::GUEST_LINKS_LOCKED_HINT.to_owned(),
    }));
    assert_eq!(hub.unlocks(PremiumFeature::AppStreaming), Some(false));
    match create(&hub) {
        Some(Control::Button { enabled, hint, .. }) => {
            assert!(!enabled);
            assert_eq!(hint.as_deref(), Some(words::GUEST_LINKS_LOCKED_HINT));
        }
        other => panic!("no Create Link: {other:?}"),
    }

    let jobs = hub.act(Page::Account, Act::SignOut, "", "");
    assert_eq!(jobs, [Job::Ask(Request::AccountSignOut)]);
    let jobs = hub.outcome(
        Page::Account,
        Outcome::Answer(
            Request::AccountSignOut,
            Ok(Answer::Done(Done {
                ok: true,
                lines: Vec::new(),
            })),
        ),
    );
    assert!(jobs.contains(&Job::Ask(Request::AccountPlan)), "{jobs:?}");
}

/// Signed in, the Account page lists the devices the account is signed in on, each but this
/// computer with its own Sign Out, and Sign Out All Others, which asks first; signing one out
/// reads the list again, and signing out of the account forgets it. The welcome's account
/// step lists none.
#[test]
fn the_account_page_lists_the_signed_in_devices_and_signs_one_out() {
    let mut hub = Hub::new();
    hub.opened(Page::Account);
    hub.outcome(
        Page::Account,
        Outcome::Answer(
            Request::Status,
            Ok(Answer::Status(Box::new(status(
                running("vacant"),
                Some("owner@example.com"),
            )))),
        ),
    );
    assert!(button(
        &controls(&hub.blocks(Page::Account)),
        words::SIGNED_IN_DEVICES
    )
    .is_some());
    assert!(button(&controls(&hub.account(true)), words::SIGNED_IN_DEVICES).is_none());

    let jobs = hub.act(Page::Account, Act::ShowAccountDevices, "", "");
    assert_eq!(jobs, [Job::Ask(Request::AccountDeviceList)]);
    let device = |id: &str, name: &str, is_current: bool| AccountDevice {
        id: id.into(),
        name: name.into(),
        signed_in: "2 days ago".into(),
        last_active: Some("2 min ago".into()),
        ip: None,
        is_current,
    };
    hub.outcome(
        Page::Account,
        Outcome::Answer(
            Request::AccountDeviceList,
            Ok(Answer::AccountDevices(AccountDevices {
                devices: vec![
                    device("0a1b2c3d", "rdx on Windows", true),
                    device("4e5f6a7b", "rdx on macOS", false),
                ],
            })),
        ),
    );
    let blocks = hub.blocks(Page::Account);
    let shown = texts(&blocks);
    for line in [
        "rdx on Windows",
        "rdx on macOS",
        "Signed in 2 days ago · last active 2 min ago",
        words::SIGNED_IN_HERE,
    ] {
        assert!(shown.contains(&line.to_owned()), "{line}: {shown:?}");
    }
    let signs_out: Vec<Act> = controls(&blocks)
        .into_iter()
        .filter_map(|control| match control {
            Control::Button { act, label, .. } if label == words::SIGN_OUT => Some(act),
            _ => None,
        })
        .collect();
    assert_eq!(
        signs_out,
        [Act::SignOut, Act::RevokeDevice("4e5f6a7b".into())],
        "this computer is signed out only by Sign Out"
    );
    let others = button(&controls(&blocks), words::SIGN_OUT_OTHERS).cloned();
    assert!(matches!(
        others,
        Some(Control::Button {
            act: Act::SignOutOthers,
            ..
        })
    ));
    assert!(Hub::question(&Act::SignOutOthers).is_some());
    assert!(Hub::question(&Act::RevokeDevice("4e5f6a7b".into())).is_none());

    let jobs = hub.act(Page::Account, Act::RevokeDevice("4e5f6a7b".into()), "", "");
    assert_eq!(
        jobs,
        [Job::Ask(Request::AccountRevoke {
            id: "4e5f6a7b".into()
        })]
    );
    let jobs = hub.outcome(
        Page::Account,
        Outcome::Answer(
            Request::AccountRevoke {
                id: "4e5f6a7b".into(),
            },
            Ok(Answer::Done(Done {
                ok: true,
                lines: vec!["Signed out rdx on macOS.".into()],
            })),
        ),
    );
    assert!(
        jobs.contains(&Job::Ask(Request::AccountDeviceList)),
        "{jobs:?}"
    );
    assert_eq!(
        told_of(&mut hub),
        [("Signed out rdx on macOS.".to_owned(), true)]
    );

    hub.act(Page::Account, Act::SignOut, "", "");
    hub.outcome(
        Page::Account,
        Outcome::Answer(
            Request::AccountSignOut,
            Ok(Answer::Done(Done {
                ok: true,
                lines: Vec::new(),
            })),
        ),
    );
    let shown = texts(&hub.blocks(Page::Account));
    assert!(
        !shown.iter().any(|text| text.contains("rdx on macOS")),
        "signing out keeps another account's devices: {shown:?}"
    );
}

/// A paired host this computer joins offers its rdx and its quality on This PC by its pairing id,
/// never its address; updating it and
/// resetting every device's quality ask first, checking it and resetting one do not.
#[test]
fn a_joinable_pairing_offers_its_rdx_and_its_quality() {
    let mut hub = Hub::new();
    hub.opened(Page::ThisPc);
    hub.outcome(
        Page::ThisPc,
        Outcome::Answer(
            Request::Status,
            Ok(Answer::Status(Box::new(status(running("vacant"), None)))),
        ),
    );
    hub.outcome(
        Page::ThisPc,
        Outcome::Answer(
            Request::Pairings,
            Ok(Answer::Pairings(Pairings {
                pairings: vec![
                    rdx_control::app_bridge::Pairing {
                        address: Some("192.0.2.7".into()),
                        ..pairing("0a1b", "joinable_host", "paired")
                    },
                    pairing("4e5f", "controls_this_computer", "paired"),
                    // Unfinished: no quality is remembered for it, and it has no address.
                    pairing("9c8d", "joinable_host", "pending"),
                ],
                lines: Vec::new(),
            })),
        ),
    );
    let acts: Vec<Act> = controls(&hub.blocks(Page::ThisPc))
        .into_iter()
        .filter_map(|control| match control {
            Control::Button { act, .. } => Some(act),
            _ => None,
        })
        .filter(|act| {
            matches!(
                act,
                Act::CheckHost(_) | Act::UpdateHost(_) | Act::ResetQuality(_)
            )
        })
        .collect();
    assert_eq!(
        acts,
        [
            Act::CheckHost("0a1b".into()),
            Act::UpdateHost("0a1b".into()),
            Act::ResetQuality("0a1b".into()),
        ]
    );
    assert!(Hub::question(&Act::UpdateHost("192.0.2.7".into())).is_some());
    assert!(Hub::question(&Act::CheckHost("192.0.2.7".into())).is_none());
    assert!(Hub::question(&Act::ResetAllQuality).is_some());
    assert!(Hub::question(&Act::ResetQuality("0a1b".into())).is_none());
    assert_eq!(
        hub.act(Page::ThisPc, Act::UpdateHost("0a1b".into()), "", ""),
        [Job::Ask(Request::RemoteUpdate {
            machine: "0a1b".into(),
            check: false
        })]
    );
}

/// Every saved pairing's buttons say the same on screen, so each is named to a screen reader
/// by the device it acts on (issue 713): its own device for each of two, and the same name for
/// a first press that asks twice as for the one-press act. A device named by a hint is named
/// without its mark, as its card is said (issue 693).
#[test]
fn each_pairings_buttons_are_named_by_their_own_device() {
    let mut hinted = pairing("4e5f", "joinable_host", "paired");
    hinted.label = format!("{}label 4e5f", rdx_words::app::HINT_MARK);
    for is_arming in [false, true] {
        let mut hub = if is_arming {
            Hub::new().with_host_arming()
        } else {
            Hub::new()
        };
        hub.opened(Page::ThisPc);
        hub.outcome(
            Page::ThisPc,
            Outcome::Answer(
                Request::Status,
                Ok(Answer::Status(Box::new(status(running("vacant"), None)))),
            ),
        );
        hub.outcome(
            Page::ThisPc,
            Outcome::Answer(
                Request::Pairings,
                Ok(Answer::Pairings(Pairings {
                    pairings: vec![pairing("0a1b", "joinable_host", "paired"), hinted.clone()],
                    lines: Vec::new(),
                })),
            ),
        );
        let named: Vec<(String, String)> = controls(&hub.blocks(Page::ThisPc))
            .iter()
            .filter_map(|control| match control {
                Control::Button {
                    act:
                        Act::RenamePairing(_)
                        | Act::Forget(_)
                        | Act::CheckHost(_)
                        | Act::UpdateHost(_)
                        | Act::ResetQuality(_)
                        | Act::ArmHost(
                            HostArm::Forget(_) | HostArm::UpdateHost(_) | HostArm::ResetQuality(_),
                        ),
                    label,
                    ..
                } => Some((label.clone(), control.spoken()?.to_owned())),
                _ => None,
            })
            .collect();
        let (forget, reset) = if is_arming {
            (words::FORGET_ARM, words::RESET_QUALITY_ARM)
        } else {
            (words::FORGET, words::RESET_QUALITY)
        };
        let expected: Vec<(String, String)> = ["label 0a1b", "label 4e5f"]
            .into_iter()
            .flat_map(|device| {
                [
                    (words::RENAME, words::rename_device(device)),
                    (forget, words::forget_device(device)),
                    (words::CHECK_THAT_COMPUTER, words::check_rdx_of(device)),
                    (words::UPDATE_THAT_COMPUTER, words::update_rdx_on(device)),
                    (reset, words::reset_quality_for(device)),
                ]
            })
            .map(|(label, spoken)| (label.to_owned(), spoken))
            .collect();
        assert_eq!(named, expected, "asks twice: {is_arming}");
    }
}

/// The progress card of `blocks`, if one stands.
fn progress(blocks: &[Block]) -> Option<(String, Option<String>, Progress, Vec<String>)> {
    blocks.iter().find_map(|block| match block {
        Block::Progress {
            title,
            note,
            state,
            details,
            ..
        } => Some((title.clone(), note.clone(), *state, details.clone())),
        _ => None,
    })
}

fn sign_in_on() -> Request {
    Request::Host {
        action: HostAction::SignInStartup {
            flags: StartFlags::default(),
            elevated: Some(false),
        },
    }
}

#[test]
fn turning_administrator_rights_on_or_off_does_not_start_or_stop_hosting() {
    let mut elevated_host = running("vacant");
    if let HostState::Running(host) = &mut elevated_host {
        host.elevated = Some(true);
    }
    for host in [HostState::NotRunning, running("vacant"), elevated_host] {
        for on in [false, true] {
            let mut hub = with(Page::ThisPc, status(host.clone(), None));
            let jobs = hub.act(Page::ThisPc, Act::Elevated(on), "", "");
            assert_eq!(
                jobs,
                [Job::Ask(Request::Setting {
                    setting: HostSetting::Elevated,
                    on,
                })],
                "elevated {on} while {host:?}"
            );
        }
    }
}

#[test]
fn start_hosting_sends_the_saved_administrator_rights() {
    let flags = StartFlags::default();
    let detach = HostAction::Background { flags };
    let elevated = HostAction::SignInStartup {
        flags,
        elevated: Some(true),
    };
    let limited = HostAction::SignInStartup {
        flags,
        elevated: Some(false),
    };
    let cases = [
        (Some(false), SignInStartup::Off, detach.clone()),
        (Some(true), SignInStartup::Off, elevated.clone()),
        (Some(true), SignInStartup::On, elevated),
        (Some(false), SignInStartup::On, limited),
        (None, SignInStartup::On, detach.clone()),
        (None, SignInStartup::Off, detach),
    ];
    let mut missed = Vec::new();
    for (saved, startup, action) in cases {
        let mut page = status(HostState::NotRunning, None);
        page.elevated = Some(setting(saved));
        page.sign_in_startup = startup;
        let mut hub = with(Page::ThisPc, page);
        let jobs = hub.act(Page::ThisPc, Act::StartHosting, "", "");
        let expected = [Job::Ask(Request::Host { action })];
        if jobs != expected {
            missed.push(format!("{saved:?}/{startup:?} asked {jobs:?}"));
        }
    }
    assert!(missed.is_empty(), "{missed:#?}");
}

#[test]
fn the_administrator_rights_switch_shows_the_saved_choice_or_the_running_host() {
    let mut elevated_host = running("vacant");
    if let HostState::Running(host) = &mut elevated_host {
        host.elevated = Some(true);
    }
    let mut missed = Vec::new();
    for (saved, expect_on) in [(None, true), (Some(false), false)] {
        let mut page = status(elevated_host.clone(), None);
        page.elevated = Some(setting(saved));
        let hub = with(Page::ThisPc, page);
        let shown = hub
            .blocks(Page::ThisPc)
            .into_iter()
            .find_map(|block| match block {
                Block::Card {
                    title, controls, ..
                } if title == words::ELEVATED => {
                    controls.into_iter().find_map(|control| match control {
                        Control::Switch { on, .. } => Some(on),
                        _ => None,
                    })
                }
                _ => None,
            });
        if shown != Some(expect_on) {
            missed.push(format!("{saved:?} showed {shown:?}, want {expect_on}"));
        }
    }
    assert!(missed.is_empty(), "{missed:#?}");
}

#[test]
fn a_hosting_change_shows_a_card_while_it_runs_and_ends_in_one_title() {
    let mut hub = with(Page::Welcome, status(running("vacant"), None));
    for _ in 0..3 {
        hub.act(Page::Welcome, Act::WelcomeNext, "", "");
    }
    assert_eq!(hub.step(), Step::Host);
    assert!(progress(&hub.blocks(Page::Welcome)).is_none());

    assert_eq!(
        hub.act(Page::Welcome, Act::SignInStartup(true), "", ""),
        [Job::Ask(sign_in_on())]
    );
    assert!(hub.is_changing());
    let said = words::change_words(words::Change::SignInStartupOn);
    let blocks = hub.blocks(Page::Welcome);
    let (title, note, state, details) = progress(&blocks).expect("a card while it runs");
    assert_eq!(title, said.working);
    assert_eq!(state, Progress::Working);
    assert_eq!(
        note.as_deref(),
        Some(words::change_note(
            words::Change::SignInStartupOn,
            crate::words::PLATFORM
        ))
    );
    assert!(details.is_empty());
    // It stands above the step's buttons, and offers nothing to press while it runs.
    let at = blocks
        .iter()
        .position(|b| matches!(b, Block::Progress { .. }))
        .unwrap();
    assert!(matches!(blocks.last(), Some(Block::Buttons(_))));
    assert_eq!(at, blocks.len() - 2);
    assert!(matches!(&blocks[at], Block::Progress { controls, .. } if controls.is_empty()));

    hub.outcome(
        Page::Welcome,
        Outcome::Answer(sign_in_on(), Ok(Answer::Hosting { fault: None })),
    );
    assert!(!hub.is_changing());
    assert!(told_of(&mut hub).is_empty());
    let blocks = hub.blocks(Page::Welcome);
    let (title, note, state, details) = progress(&blocks).unwrap();
    assert_eq!(
        (title.as_str(), note, state),
        (said.done, None, Progress::Done)
    );
    assert!(details.is_empty());

    hub.act(Page::Welcome, Act::DismissChange, "", "");
    assert!(progress(&hub.blocks(Page::Welcome)).is_none());
}

/// A change that failed says so, with the app's sentence for its fault as why; a refusal of
/// one sentence is that sentence. Neither has details to show.
#[test]
fn a_hosting_change_that_failed_gives_the_apps_sentence_for_its_fault() {
    let mut hub = with(Page::ThisPc, status(HostState::NotRunning, None));
    hub.act(Page::ThisPc, Act::StartHosting, "", "");
    let request = Request::Host {
        action: HostAction::Background {
            flags: StartFlags::default(),
        },
    };
    hub.outcome(
        Page::ThisPc,
        Outcome::Answer(
            request.clone(),
            Ok(Answer::Hosting {
                fault: Some(HostFault::LoginItems),
            }),
        ),
    );
    let said = words::change_words(words::Change::StartHosting);
    let blocks = hub.blocks(Page::ThisPc);
    let (title, note, state, _) = progress(&blocks).unwrap();
    assert_eq!(title, said.failed);
    assert_eq!(
        note.as_deref(),
        Some(rdx_words::app_bridge::HOST_LOGIN_ITEMS)
    );
    assert_eq!(state, Progress::Failed);
    // The card stands directly under the lead and its button, above the switches.
    let at = blocks
        .iter()
        .position(|b| matches!(b, Block::Progress { .. }))
        .unwrap();
    assert!(matches!(blocks[0], Block::Hero { .. }));
    assert!(matches!(blocks[at - 1], Block::Buttons(_)));
    assert!(matches!(
        blocks.get(at + 1),
        Some(Block::Card { controls, .. }) if matches!(controls.as_slice(), [Control::Switch { .. }])
    ));
    assert!(told_of(&mut hub).is_empty());

    hub.act(Page::ThisPc, Act::DismissChange, "", "");
    hub.act(Page::ThisPc, Act::StartHosting, "", "");
    hub.outcome(Page::ThisPc, Outcome::Answer(request, Err(Fault::Failed)));
    let blocks = hub.blocks(Page::ThisPc);
    let (_, note, state, _) = progress(&blocks).unwrap();
    assert_eq!(state, Progress::Failed);
    assert_eq!(note.as_deref(), Some(rdx_words::app_bridge::CLI_FAILED));
}

/// A change that ends while another page is shown is told as a toast of its title alone.
#[test]
fn a_hosting_change_that_ends_on_another_page_is_told_in_its_title() {
    let mut hub = with(Page::ThisPc, status(running("vacant"), None));
    hub.act(Page::ThisPc, Act::StopHosting, "", "");
    hub.outcome(
        Page::Devices,
        Outcome::Answer(
            Request::Host {
                action: HostAction::Stop,
            },
            Ok(Answer::Hosting { fault: None }),
        ),
    );
    let said = words::change_words(words::Change::StopHosting);
    assert_eq!(told_of(&mut hub), [(said.done.to_owned(), true)]);
    // One that failed there is told with why under its title.
    hub.act(Page::ThisPc, Act::StopHosting, "", "");
    hub.outcome(
        Page::Devices,
        Outcome::Answer(
            Request::Host {
                action: HostAction::Stop,
            },
            Ok(Answer::Hosting {
                fault: Some(HostFault::StopFailed),
            }),
        ),
    );
    assert_eq!(
        told_of(&mut hub),
        [(
            format!(
                "{}\n{}",
                said.failed,
                rdx_words::app_bridge::HOST_STOP_FAILED
            ),
            false
        )]
    );
}

/// As the macOS app: the host step is put off with Not Now until this computer hosts, and
/// the account step skipped until it is signed in; once done, both go on with Continue.
#[test]
fn the_welcome_goes_on_with_continue_once_a_step_is_done() {
    let next = |hub: &Hub| {
        controls(&hub.blocks(Page::Welcome))
            .into_iter()
            .find_map(|control| match control {
                Control::Button {
                    act: Act::WelcomeNext,
                    label,
                    is_accent,
                    ..
                } => Some((label, is_accent)),
                _ => None,
            })
            .unwrap()
    };
    let answer = |hub: &mut Hub, status: Status| {
        hub.outcome(
            Page::Welcome,
            Outcome::Answer(Request::Status, Ok(Answer::Status(Box::new(status)))),
        );
    };
    let mut hub = with(Page::Welcome, status(HostState::NotRunning, None));
    assert_eq!(hub.step(), Step::Account);
    assert_eq!(next(&hub), (words::NEXT.to_owned(), false));
    answer(
        &mut hub,
        status(HostState::NotRunning, Some("me@example.com")),
    );
    assert_eq!(next(&hub), (words::CONTINUE_LABEL.to_owned(), true));

    for _ in 0..3 {
        hub.act(Page::Welcome, Act::WelcomeNext, "", "");
    }
    answer(&mut hub, status(HostState::NotRunning, None));
    assert_eq!(hub.step(), Step::Host);
    assert_eq!(next(&hub), (words::NEXT.to_owned(), false));
    answer(&mut hub, status(running("vacant"), None));
    assert_eq!(next(&hub), (words::CONTINUE_LABEL.to_owned(), true));
}

/// A setting's switch ends in a moment: no card, and a toast of its title alone where the
/// running host's own report shows it in effect (or no host runs). Where the host did not
/// confirm it, the toast says the setting was saved and what the host did, never that it is
/// in effect; a setting that was not saved gives the reason in the app's own words.
#[test]
fn a_settings_switch_is_told_by_what_the_running_host_did() {
    let mut hub = with(Page::ThisPc, status(running("vacant"), None));
    let lan = Request::Setting {
        setting: HostSetting::Lan,
        on: true,
    };
    assert_eq!(
        hub.act(Page::ThisPc, Act::Lan(true), "", ""),
        [Job::Ask(lan.clone())]
    );
    assert!(!hub.is_changing());
    assert!(progress(&hub.blocks(Page::ThisPc)).is_none());
    let jobs = hub.outcome(
        Page::ThisPc,
        Outcome::Answer(
            lan,
            Ok(Answer::Setting {
                took: HostTook::Confirmed,
            }),
        ),
    );
    let said = words::change_words(words::Change::LanOn);
    assert_eq!(told_of(&mut hub), [(said.done.to_owned(), true)]);
    assert!(progress(&hub.blocks(Page::ThisPc)).is_none());
    assert_eq!(
        jobs,
        [Job::Ask(Request::Status)],
        "the page reads the host again"
    );

    let audio = Request::Setting {
        setting: HostSetting::Audio,
        on: false,
    };
    hub.act(Page::ThisPc, Act::Audio(false), "", "");
    hub.outcome(
        Page::ThisPc,
        Outcome::Answer(
            audio.clone(),
            Ok(Answer::Setting {
                took: HostTook::NotConfirmed,
            }),
        ),
    );
    let told = told_of(&mut hub);
    let said = words::change_words(words::Change::AudioOff);
    assert_eq!(told.len(), 1);
    assert!(!told[0].0.contains(said.done), "{told:?}");
    assert!(told[0].0.starts_with(words::SETTING_SAVED), "{told:?}");
    assert!(told[0].1, "a saved setting is no failure");

    hub.act(Page::ThisPc, Act::Audio(false), "", "");
    hub.outcome(
        Page::ThisPc,
        Outcome::Answer(
            audio,
            Ok(Answer::NotChanged {
                reason: NotChanged::NotSaved,
            }),
        ),
    );
    assert_eq!(
        told_of(&mut hub),
        [(
            format!(
                "{}\n{}",
                said.failed,
                words::not_changed(words::NotChanged::NotSaved)
            ),
            false
        )]
    );

    // Web Connect's switch is a setting like the others.
    let web = Request::Setting {
        setting: HostSetting::Web,
        on: false,
    };
    hub.act(Page::ThisPc, Act::Web(false), "", "");
    hub.outcome(
        Page::ThisPc,
        Outcome::Answer(
            web,
            Ok(Answer::Setting {
                took: HostTook::NoHost,
            }),
        ),
    );
    let said = words::change_words(words::Change::WebOff);
    assert_eq!(told_of(&mut hub), [(said.done.to_owned(), true)]);

    // Direct P2P's switch is a setting like the others.
    let p2p = Request::Setting {
        setting: HostSetting::GuestDirectP2p,
        on: true,
    };
    hub.act(Page::ThisPc, Act::GuestDirectP2p(true), "", "");
    hub.outcome(
        Page::ThisPc,
        Outcome::Answer(
            p2p,
            Ok(Answer::Setting {
                took: HostTook::Confirmed,
            }),
        ),
    );
    let said = words::change_words(words::Change::DirectP2pOn);
    assert_eq!(told_of(&mut hub), [(said.done.to_owned(), true)]);
}

/// A plan that locks guest links says so on the page, not only in a hint, and offers the
/// plans; a person who is not signed in is sent to sign in instead, with no word of a plan.
#[test]
fn a_locked_create_link_says_why_on_the_page_and_offers_the_plans_or_sign_in() {
    let mut hub = with(
        Page::GuestLinks,
        status(running("vacant"), Some("owner@example.com")),
    );
    hub.outcome(
        Page::GuestLinks,
        Outcome::Answer(
            Request::AccountPlan,
            Ok(Answer::AccountPlan(plan(PlanTier::Free, false))),
        ),
    );
    let blocks = hub.blocks(Page::GuestLinks);
    let shown = texts(&blocks);
    assert!(shown.contains(&words::PREMIUM_ONLY.to_owned()), "{shown:?}");
    assert!(shown.contains(&words::GUEST_LINKS_LOCKED_HINT.to_owned()));
    assert!(!is_enabled(button(&controls(&blocks), words::CREATE_LINK)));
    assert!(is_enabled(button(&controls(&blocks), words::SEE_PLANS)));
    assert_eq!(
        hub.act(Page::GuestLinks, Act::SeePlans, "", ""),
        [Job::Open(words::PRICING_URL)]
    );

    let mut hub = with(Page::GuestLinks, status(running("vacant"), None));
    hub.outcome(
        Page::GuestLinks,
        Outcome::Answer(
            Request::AccountPlan,
            Ok(Answer::AccountPlan(plan(PlanTier::Unknown, false))),
        ),
    );
    let blocks = hub.blocks(Page::GuestLinks);
    let shown = texts(&blocks);
    assert!(shown.contains(&words::GUEST_NEEDS_ACCOUNT.to_owned()));
    assert!(
        !shown.contains(&words::PREMIUM_ONLY.to_owned()),
        "{shown:?}"
    );
    assert!(is_enabled(button(&controls(&blocks), words::SIGN_IN)));
    assert_eq!(
        hub.act(Page::GuestLinks, Act::GoToAccount, "", ""),
        [Job::ShowPage(Page::Account)]
    );
}

/// A plan that locks something offers the plans under what it includes on the Account page.
#[test]
fn the_account_page_offers_the_plans_only_while_something_is_locked() {
    let page = |unlocked: bool| {
        let mut hub = with(
            Page::Account,
            status(running("vacant"), Some("owner@example.com")),
        );
        hub.outcome(
            Page::Account,
            Outcome::Answer(
                Request::AccountPlan,
                Ok(Answer::AccountPlan(plan(PlanTier::Standard, unlocked))),
            ),
        );
        controls(&hub.blocks(Page::Account))
    };
    assert!(button(&page(false), words::SEE_PLANS).is_some());
    assert!(button(&page(true), words::SEE_PLANS).is_none());
}

/// Web Connect stands in a group of its own with its switch, and says that it needs a
/// signed-in computer, with the way to sign in, until this computer is signed in.
#[test]
fn web_connect_has_its_own_group_and_says_when_it_needs_signing_in() {
    let hub = with(Page::ThisPc, status(running("vacant"), None));
    let blocks = hub.blocks(Page::ThisPc);
    assert!(blocks.contains(&Block::Heading(words::SECTION_WEB_CONNECT.to_owned())));
    let shown = texts(&blocks);
    assert!(shown.contains(&words::RDX_HOSTED.to_owned()));
    assert!(shown.contains(&words::WEB_CONNECT_NEEDS_ACCOUNT.to_owned()));
    assert!(is_enabled(button(&controls(&blocks), words::SIGN_IN)));

    let hub = with(
        Page::ThisPc,
        status(running("vacant"), Some("owner@example.com")),
    );
    let shown = texts(&hub.blocks(Page::ThisPc));
    assert!(shown.contains(&words::RDX_HOSTED.to_owned()));
    assert!(!shown.contains(&words::WEB_CONNECT_NEEDS_ACCOUNT.to_owned()));
}

/// The Welcome's first step is signing in: what an account adds is listed under it until
/// this computer is signed in, and there is nothing to go back to.
#[test]
fn the_welcomes_sign_in_step_lists_what_an_account_adds() {
    let hub = with(Page::Welcome, status(running("vacant"), None));
    let blocks = hub.blocks(Page::Welcome);
    let shown = texts(&blocks);
    assert!(shown.contains(&words::STEP_ACCOUNT_TITLE.to_owned()));
    for (title, line) in words::ACCOUNT_GAINS {
        assert!(shown.contains(&title.to_owned()), "{title}");
        assert!(shown.contains(&line.to_owned()), "{line}");
    }
    assert!(button(&controls(&blocks), words::BACK).is_none());
    assert!(button(&controls(&blocks), words::NEXT).is_some());

    let hub = with(
        Page::Welcome,
        status(running("vacant"), Some("owner@example.com")),
    );
    let shown = texts(&hub.blocks(Page::Welcome));
    assert!(!shown.contains(&words::ACCOUNT_GAINS_TITLE.to_owned()));
}

/// A saved pairing can be given a name on This PC, and an empty name clears the one saved.
#[test]
fn a_saved_pairing_is_renamed_on_this_pc_and_an_empty_name_clears_it() {
    let mut hub = with(Page::ThisPc, status(running("vacant"), None));
    hub.outcome(
        Page::ThisPc,
        Outcome::Answer(
            Request::Pairings,
            Ok(Answer::Pairings(Pairings {
                pairings: vec![pairing("p1", "joinable_host", "paired")],
                lines: Vec::new(),
            })),
        ),
    );
    assert!(!fields(&hub.blocks(Page::ThisPc)).contains(&Field::PairingName));
    assert!(hub
        .act(Page::ThisPc, Act::RenamePairing("p1".to_owned()), "", "")
        .is_empty());
    assert!(fields(&hub.blocks(Page::ThisPc)).contains(&Field::PairingName));
    assert_eq!(
        hub.set_pairing_name("  Studio Mac "),
        [Job::Ask(Request::PairingName {
            id: "p1".to_owned(),
            name: Some("Studio Mac".to_owned()),
        })]
    );
    assert!(!fields(&hub.blocks(Page::ThisPc)).contains(&Field::PairingName));
    let jobs = hub.outcome(
        Page::ThisPc,
        Outcome::Answer(
            Request::PairingName {
                id: "p1".to_owned(),
                name: Some("Studio Mac".to_owned()),
            },
            Ok(Answer::Done(Done {
                ok: true,
                lines: Vec::new(),
            })),
        ),
    );
    assert!(jobs.contains(&Job::Ask(Request::Pairings)), "{jobs:?}");

    hub.act(Page::ThisPc, Act::RenamePairing("p1".to_owned()), "", "");
    assert_eq!(
        hub.set_pairing_name(""),
        [Job::Ask(Request::PairingName {
            id: "p1".to_owned(),
            name: None,
        })]
    );
    hub.outcome(
        Page::ThisPc,
        Outcome::Answer(
            Request::PairingName {
                id: "p1".to_owned(),
                name: None,
            },
            Ok(Answer::Done(Done {
                ok: true,
                lines: Vec::new(),
            })),
        ),
    );

    // Leaving the page clears an open rename field so a stale submit does nothing.
    hub.act(Page::ThisPc, Act::RenamePairing("p1".to_owned()), "", "");
    assert!(fields(&hub.blocks(Page::ThisPc)).contains(&Field::PairingName));
    hub.left();
    assert!(!fields(&hub.blocks(Page::ThisPc)).contains(&Field::PairingName));
    assert!(hub.set_pairing_name("Late").is_empty());
}

/// The Welcome's network step speaks of this platform: Windows' firewall only on Windows.
#[test]
fn the_welcomes_network_step_names_only_the_platform_the_shell_runs_on() {
    let mut hub = Hub::new();
    hub.opened(Page::Welcome);
    hub.act(Page::Welcome, Act::WelcomeNext, "", "");
    assert_eq!(hub.step(), Step::Network);
    let said = texts(&hub.blocks(Page::Welcome)).join(" ");
    assert_eq!(said.contains("Windows"), cfg!(windows), "{said}");
    assert_eq!(said.contains("macOS"), cfg!(target_os = "macos"), "{said}");
}

/// The Welcome's hosting step promises no permissions where it shows none: only the Mac asks
/// for any, and its app draws them itself.
#[test]
fn the_welcomes_hosting_step_names_no_permissions_it_does_not_show() {
    let mut hub = with(Page::Welcome, status(HostState::NotRunning, None));
    for _ in 0..3 {
        hub.act(Page::Welcome, Act::WelcomeNext, "", "");
    }
    assert_eq!(hub.step(), Step::Host);
    let hero = hub
        .blocks(Page::Welcome)
        .into_iter()
        .find_map(|block| match block {
            Block::Hero { body, .. } => Some(body),
            _ => None,
        });
    let hero = hero.expect("the step's hero");
    assert!(!hero.contains("permission"), "{hero}");
}

fn quick(host: HostState) -> QuickStatus {
    QuickStatus {
        host,
        host_lines: vec!["A host is running on this computer.".to_owned()],
        lan: setting(Some(true)),
        audio: Some(setting(Some(true))),
        host_mic: Some(setting(Some(true))),
        virtual_mic: None,
        media_inside_tailscale: Some(setting(None)),
        web: Some(setting(Some(true))),
        web_password: None,
        guest_direct_p2p: Some(setting(Some(false))),
        elevated: Some(setting(Some(false))),
    }
}

/// Puts the hub where no watch could be had, so the page is read every few seconds.
fn without_watch(hub: &mut Hub) {
    assert_eq!(
        hub.follow(Page::ThisPc),
        vec![Job::Watch {
            sign_in_startup: SignInStartup::Off
        }]
    );
    hub.outcome(
        Page::ThisPc,
        Outcome::WatchEnded {
            sign_in_startup: SignInStartup::Off,
        },
    );
}

/// Following a page watches the host, worded with sign-in startup as the last full read gave
/// it, asks nothing more while the watch runs, and asks a full read once a minute: the slow
/// reads (sign-in startup, Tailscale, the firewall) are not made every few seconds.
#[test]
fn following_a_page_watches_the_host_and_reads_it_fully_each_minute() {
    let mut hub = with(Page::ThisPc, status(HostState::NotRunning, None));
    assert_eq!(
        hub.follow(Page::ThisPc),
        vec![Job::Watch {
            sign_in_startup: SignInStartup::Off
        }]
    );
    hub.outcome(
        Page::ThisPc,
        Outcome::Watched {
            sign_in_startup: SignInStartup::Off,
            quick: Box::new(quick(running("in_use"))),
        },
    );
    assert!(hub.status.got().unwrap().host != HostState::NotRunning);
    for _ in 1..QUICK_READS_PER_FULL {
        assert_eq!(hub.follow(Page::ThisPc), Vec::new());
    }
    assert_eq!(
        hub.follow(Page::ThisPc).first(),
        Some(&Job::Ask(Request::Status))
    );
    // A page that asks the CLI nothing is not followed.
    assert!(hub.follow(Page::Devices).is_empty());
    // A watch that ended by its time, having told, is started again at the next follow.
    hub.outcome(
        Page::ThisPc,
        Outcome::WatchEnded {
            sign_in_startup: SignInStartup::Off,
        },
    );
    hub.outcome(
        Page::ThisPc,
        Outcome::Answer(
            Request::Status,
            Ok(Answer::Status(Box::new(status(
                HostState::NotRunning,
                None,
            )))),
        ),
    );
    assert_eq!(
        hub.follow(Page::ThisPc),
        vec![Job::Watch {
            sign_in_startup: SignInStartup::Off
        }]
    );
}

/// A watch that ended without a read (a bridge that could not watch) leaves the page read
/// every few seconds, and a watch is tried again only after the next full read.
#[test]
fn a_watch_that_ended_unheard_falls_back_to_quick_reads_until_a_full_read() {
    let mut hub = with(Page::ThisPc, status(HostState::NotRunning, None));
    without_watch(&mut hub);
    let quick_ask = Job::Ask(Request::QuickStatus {
        sign_in_startup: SignInStartup::Off,
    });
    let mut asked = Vec::new();
    for _ in 1..=QUICK_READS_PER_FULL {
        let jobs = hub.follow(Page::ThisPc);
        let Some(Job::Ask(request)) = jobs.first().cloned() else {
            panic!("{jobs:?}");
        };
        asked.push(jobs[0].clone());
        let answer = match request {
            Request::Status => Answer::Status(Box::new(status(HostState::NotRunning, None))),
            _ => Answer::QuickStatus(Box::new(quick(HostState::NotRunning))),
        };
        hub.outcome(Page::ThisPc, Outcome::Answer(request, Ok(answer)));
    }
    let quick_reads = asked.iter().filter(|job| **job == quick_ask).count();
    assert_eq!(quick_reads as u32, QUICK_READS_PER_FULL - 1, "{asked:?}");
    assert_eq!(asked.last(), Some(&Job::Ask(Request::Status)));
    assert_eq!(
        hub.follow(Page::ThisPc),
        vec![Job::Watch {
            sign_in_startup: SignInStartup::Off
        }]
    );
}

/// What the watch told while a full read was out is newer than that read's answer may be, so
/// it is laid over the answer; what only a full read reads comes from the answer.
#[test]
fn a_read_the_watch_told_while_a_full_read_was_out_stays_over_its_answer() {
    let mut hub = with(Page::ThisPc, status(HostState::NotRunning, None));
    assert_eq!(hub.follow(Page::ThisPc).len(), 1);
    while hub.follow(Page::ThisPc).is_empty() {}
    hub.outcome(
        Page::ThisPc,
        Outcome::Watched {
            sign_in_startup: SignInStartup::Off,
            quick: Box::new(quick(running("in_use"))),
        },
    );
    hub.outcome(
        Page::ThisPc,
        Outcome::Answer(
            Request::Status,
            Ok(Answer::Status(Box::new(status(
                HostState::NotRunning,
                Some("me@example.com"),
            )))),
        ),
    );
    let got = hub.status.got().unwrap();
    assert!(got.host != HostState::NotRunning, "{:?}", got.host);
    assert_eq!(got.account.email.as_deref(), Some("me@example.com"));
}

/// A watch asked with the sign-in startup a later full read changed words the host's lines
/// by the old one: its reads are left, the next follow starts a watch with the new one, and
/// the old watch's end does not end the new one.
#[test]
fn a_watch_of_an_older_sign_in_startup_is_left_for_a_new_one() {
    let mut hub = with(Page::ThisPc, status(HostState::NotRunning, None));
    let off = SignInStartup::Off;
    assert_eq!(
        hub.follow(Page::ThisPc),
        vec![Job::Watch {
            sign_in_startup: off
        }]
    );
    let mut now_on = status(HostState::NotRunning, None);
    now_on.sign_in_startup = SignInStartup::On;
    hub.outcome(
        Page::ThisPc,
        Outcome::Answer(Request::Status, Ok(Answer::Status(Box::new(now_on)))),
    );
    hub.outcome(
        Page::ThisPc,
        Outcome::Watched {
            sign_in_startup: off,
            quick: Box::new(quick(running("in_use"))),
        },
    );
    assert_eq!(
        hub.status.got().unwrap().host,
        HostState::NotRunning,
        "a read worded by the old startup is left"
    );
    assert_eq!(
        hub.follow(Page::ThisPc),
        vec![Job::Watch {
            sign_in_startup: SignInStartup::On
        }]
    );
    hub.outcome(
        Page::ThisPc,
        Outcome::WatchEnded {
            sign_in_startup: off,
        },
    );
    hub.outcome(
        Page::ThisPc,
        Outcome::Watched {
            sign_in_startup: SignInStartup::On,
            quick: Box::new(quick(running("in_use"))),
        },
    );
    assert!(hub.status.got().unwrap().host != HostState::NotRunning);
    assert!(
        hub.follow(Page::ThisPc).is_empty(),
        "the new watch still runs"
    );
}

/// Computers counts the guest links that are open, so it reads them as it opens and again
/// with each full read while it is on screen: a link that ends elsewhere stops being counted.
#[test]
fn computers_reads_the_guest_links_it_counts() {
    let mut hub = Hub::new();
    let jobs = hub.opened(Page::Devices);
    assert!(jobs.contains(&Job::Ask(Request::GuestLinks)), "{jobs:?}");
    hub.outcome(
        Page::Devices,
        Outcome::Answer(
            Request::GuestLinks,
            Ok(Answer::GuestLinks(GuestLinks {
                links: Vec::new(),
                lines: Vec::new(),
            })),
        ),
    );
    hub.outcome(
        Page::Devices,
        Outcome::Answer(
            Request::Status,
            Ok(Answer::Status(Box::new(status(
                HostState::NotRunning,
                None,
            )))),
        ),
    );
    let full = (0..=QUICK_READS_PER_FULL)
        .map(|_| hub.follow(Page::Devices))
        .find(|jobs| jobs.contains(&Job::Ask(Request::Status)))
        .expect("a full read within a minute");
    assert!(full.contains(&Job::Ask(Request::GuestLinks)), "{full:?}");
}

/// A quick read that is still out is not asked again, and a full read under way is not
/// doubled by one.
#[test]
fn a_followed_page_never_has_two_reads_of_the_status_out() {
    let mut hub = with(Page::ThisPc, status(HostState::NotRunning, None));
    without_watch(&mut hub);
    assert_eq!(hub.follow(Page::ThisPc).len(), 1);
    assert!(hub.follow(Page::ThisPc).is_empty());
}

/// What a quick read found is shown, and what only a full read reads is kept.
#[test]
fn a_quick_read_updates_the_host_and_keeps_the_rest() {
    let mut hub = with(
        Page::ThisPc,
        status(HostState::NotRunning, Some("me@example.com")),
    );
    without_watch(&mut hub);
    let request = Request::QuickStatus {
        sign_in_startup: SignInStartup::Off,
    };
    assert_eq!(hub.follow(Page::ThisPc), vec![Job::Ask(request.clone())]);
    hub.outcome(
        Page::ThisPc,
        Outcome::Answer(
            request,
            Ok(Answer::QuickStatus(Box::new(quick(running("in_use"))))),
        ),
    );
    let said = texts(&hub.blocks(Page::ThisPc));
    assert!(!said.contains(&not_hosting_lead()), "{said:?}");
    let got = hub.status.got().unwrap();
    assert_eq!(got.account.email.as_deref(), Some("me@example.com"));
    assert_eq!(got.lan.saved, Some(true));
}

/// While a pairing code is on screen the pairings are read with every quick read, so a device
/// that pairs shows at once; without one they wait for the full read.
#[test]
fn a_shown_pairing_code_reads_the_pairings_with_each_quick_read() {
    let mut hub = with(Page::ThisPc, status(HostState::NotRunning, None));
    without_watch(&mut hub);
    hub.outcome(
        Page::ThisPc,
        Outcome::Answer(
            Request::Pairings,
            Ok(Answer::Pairings(Pairings {
                pairings: Vec::new(),
                lines: Vec::new(),
            })),
        ),
    );
    let quick_ask = Job::Ask(Request::QuickStatus {
        sign_in_startup: SignInStartup::Off,
    });
    assert_eq!(hub.follow(Page::ThisPc), vec![quick_ask.clone()]);
    hub.outcome(
        Page::ThisPc,
        Outcome::Answer(
            Request::QuickStatus {
                sign_in_startup: SignInStartup::Off,
            },
            Ok(Answer::QuickStatus(Box::new(quick(HostState::NotRunning)))),
        ),
    );
    hub.outcome(
        Page::ThisPc,
        Outcome::Code(Ok(Answer::PairingCode(PairingCode {
            code: "ABCD-EFGH".to_owned(),
            expires_in_secs: 120,
            invitation: None,
            lines: Vec::new(),
        }))),
    );
    assert_eq!(
        hub.follow(Page::ThisPc),
        vec![quick_ask, Job::Ask(Request::Pairings)]
    );
}

fn mac_status(host: HostState) -> Status {
    Status {
        platform: "macos".to_owned(),
        elevated: None,
        firewall: None,
        ..status(host, None)
    }
}

fn mac_host(screen_recording: Grant, accessibility: Grant) -> HostState {
    HostState::Running(RunningHost {
        start: HostStart::Background,
        occupancy: "vacant".to_owned(),
        vacant: true,
        permissions: Some(HostPermissions {
            screen_recording,
            accessibility,
        }),
        elevated: None,
        guest_links: None,
        viewer: None,
    })
}

/// The cards of the permissions section: each title with its state word, and whether it
/// offers Allow and whether that is on.
fn permission_cards(blocks: &[Block]) -> Vec<(String, Option<String>, Option<bool>)> {
    let Some(start) = blocks.iter().position(
        |block| matches!(block, Block::Heading(text) if text == words::SECTION_PERMISSIONS),
    ) else {
        return Vec::new();
    };
    blocks[start + 1..]
        .iter()
        .map_while(|block| match block {
            Block::Card {
                title,
                state,
                controls,
                ..
            } => Some((
                title.clone(),
                state.as_ref().map(|state| state.word.clone()),
                button(controls, words::ALLOW_IN_HOST).map(|allow| is_enabled(Some(allow))),
            )),
            _ => None,
        })
        .collect()
}

/// A Mac's This Mac says what the running host reports of Screen Recording and
/// Accessibility, offers Allow beside one it lacks, and says whose permissions they are;
/// before a host runs it says that hosting shows them. Windows and Linux pages have no such
/// section.
#[test]
fn this_mac_shows_the_hosts_permissions_and_windows_and_linux_show_none() {
    let accessibility = rdx_control::running_control_pane().name().to_owned();
    let hub = with(
        Page::ThisPc,
        mac_status(mac_host(Grant::Granted, Grant::NotGranted)),
    );
    let blocks = hub.blocks(Page::ThisPc);
    assert_eq!(
        permission_cards(&blocks),
        [
            (
                words::SCREEN_RECORDING.to_owned(),
                Some(words::GRANTED.to_owned()),
                None
            ),
            (
                accessibility.clone(),
                Some(words::NOT_GRANTED.to_owned()),
                Some(true)
            ),
        ]
    );
    let all = texts(&blocks);
    assert!(all.contains(&words::PERMISSIONS_BELONG_TO_HOST.to_owned()));
    let pairing = all.iter().position(|text| text == words::SECTION_PAIRING);
    let permissions = all
        .iter()
        .position(|text| text == words::SECTION_PERMISSIONS);
    assert!(permissions.is_some() && permissions < pairing, "{all:?}");

    let unknown = with(
        Page::ThisPc,
        mac_status(mac_host(Grant::Unknown, Grant::Unknown)),
    );
    let cards = permission_cards(&unknown.blocks(Page::ThisPc));
    assert_eq!(cards.len(), 2);
    assert!(cards.iter().all(|(_, state, allow)| {
        state.as_deref() == Some(words::GRANT_UNKNOWN) && allow.is_none()
    }));

    let stopped = with(Page::ThisPc, mac_status(HostState::NotRunning));
    let blocks = stopped.blocks(Page::ThisPc);
    assert_eq!(
        permission_cards(&blocks),
        [
            (words::SCREEN_RECORDING.to_owned(), None, None),
            (accessibility, None, None),
        ]
    );
    assert!(texts(&blocks).contains(&words::PERMISSIONS_NEED_HOST.to_owned()));

    for platform in ["windows", "linux"] {
        let other = Status {
            platform: platform.to_owned(),
            ..mac_status(mac_host(Grant::NotGranted, Grant::NotGranted))
        };
        let blocks = with(Page::ThisPc, other).blocks(Page::ThisPc);
        assert!(
            !texts(&blocks).contains(&words::SECTION_PERMISSIONS.to_owned()),
            "{platform}"
        );
    }
}

/// Restart Hosting where This Mac draws it, and whether it may be used now.
fn restart_button(blocks: &[Block]) -> Option<bool> {
    blocks.iter().find_map(|block| match block {
        Block::Buttons(controls) => {
            button(controls, words::RESTART_HOSTING).map(|restart| is_enabled(Some(restart)))
        }
        _ => None,
    })
}

/// While a host started in the background runs, This PC offers Restart Hosting once in its lead
/// banner (never duplicated in the permissions section); when a permission is lacking on a Mac,
/// the permissions section still notes why a restart is needed. Restarting stops the host with
/// the stop's card and, once stopped, starts it as it was started: at sign-in where sign-in
/// startup is on, else in the background. A host started in a terminal offers no Restart Hosting,
/// and a stop that failed starts nothing.
#[test]
fn restart_hosting_is_offered_for_a_background_host_without_duplicating_in_permissions() {
    let lacking = mac_status(mac_host(Grant::Granted, Grant::NotGranted));
    let blocks = with(Page::ThisPc, lacking.clone()).blocks(Page::ThisPc);
    assert_eq!(restart_button(&blocks), Some(true));
    assert_eq!(
        controls(&blocks)
            .iter()
            .filter(|c| matches!(c.act(), Act::RestartHosting))
            .count(),
        1,
        "Restart Hosting appears once (in the lead banner), not duplicated in permissions"
    );
    assert!(texts(&blocks).contains(&words::RESTART_HOSTING_NOTE.to_owned()));

    let granted = with(
        Page::ThisPc,
        mac_status(mac_host(Grant::Granted, Grant::Granted)),
    );
    let granted_blocks = granted.blocks(Page::ThisPc);
    assert_eq!(
        restart_button(&granted_blocks),
        Some(true),
        "background host offers Restart Hosting in the lead banner even with every permission"
    );
    assert!(!texts(&granted_blocks).contains(&words::RESTART_HOSTING_NOTE.to_owned()));
    let mut foreground = mac_host(Grant::NotGranted, Grant::NotGranted);
    if let HostState::Running(host) = &mut foreground {
        host.start = HostStart::Foreground;
    }
    let in_terminal = with(Page::ThisPc, mac_status(foreground));
    assert_eq!(
        restart_button(&in_terminal.blocks(Page::ThisPc)),
        None,
        "a terminal's host"
    );

    let stop = Request::Host {
        action: HostAction::Stop,
    };
    let stopped = |ok: bool| {
        Outcome::Answer(
            stop.clone(),
            Ok(Answer::Hosting {
                fault: (!ok).then_some(HostFault::StopFailed),
            }),
        )
    };
    let mut hub = with(Page::ThisPc, lacking.clone());
    assert_eq!(
        hub.act(Page::ThisPc, Act::RestartHosting, "", ""),
        vec![Job::Ask(stop.clone())]
    );
    assert!(hub.is_changing());
    assert_eq!(
        restart_button(&hub.blocks(Page::ThisPc)),
        Some(false),
        "waits meanwhile"
    );
    let jobs = hub.outcome(Page::ThisPc, stopped(true));
    assert!(
        jobs.contains(&Job::Ask(Request::Host {
            action: HostAction::Background {
                flags: StartFlags::default()
            }
        })),
        "{jobs:?}"
    );
    assert!(hub.is_changing(), "the start's card");

    let mut at_sign_in = with(
        Page::ThisPc,
        Status {
            sign_in_startup: SignInStartup::On,
            ..lacking.clone()
        },
    );
    at_sign_in.act(Page::ThisPc, Act::RestartHosting, "", "");
    let jobs = at_sign_in.outcome(Page::ThisPc, stopped(true));
    assert!(
        jobs.contains(&Job::Ask(Request::Host {
            action: HostAction::SignInStartup {
                flags: StartFlags::default(),
                elevated: None
            }
        })),
        "{jobs:?}"
    );

    let mut failed = with(Page::ThisPc, lacking);
    failed.act(Page::ThisPc, Act::RestartHosting, "", "");
    let jobs = failed.outcome(Page::ThisPc, stopped(false));
    assert!(
        !jobs
            .iter()
            .any(|job| matches!(job, Job::Ask(Request::Host { .. }))),
        "{jobs:?}"
    );
    assert!(!failed.is_changing());
}

/// Restart Hosting's start follows only its own stop going through. A stop that never answered
/// (the `rdx` failed) or was refused disarms it, so a later hosting change that succeeds (Stop
/// Hosting, removing sign-in startup, the permission window) starts no host behind it.
#[test]
fn a_restart_whose_stop_did_not_go_through_starts_nothing_after_a_later_change() {
    let stop = Request::Host {
        action: HostAction::Stop,
    };
    let lacking = mac_status(mac_host(Grant::Granted, Grant::NotGranted));
    let failures = [
        Err(Fault::Failed),
        Ok(Answer::Refused {
            sentence: "refused".to_owned(),
        }),
    ];
    let later = [
        (Act::StopHosting, HostAction::Stop),
        (Act::SignInStartup(false), HostAction::RemoveSignInStartup),
        (Act::PermissionSetup, HostAction::PermissionSetup),
    ];
    for failure in failures {
        for (act, action) in later.clone() {
            let mut hub = with(Page::ThisPc, lacking.clone());
            hub.act(Page::ThisPc, Act::RestartHosting, "", "");
            hub.outcome(Page::ThisPc, Outcome::Answer(stop.clone(), failure.clone()));
            assert!(!hub.is_changing(), "{failure:?}");

            let request = Request::Host { action };
            assert_eq!(
                hub.act(Page::ThisPc, act, "", ""),
                vec![Job::Ask(request.clone())]
            );
            let jobs = hub.outcome(
                Page::ThisPc,
                Outcome::Answer(request.clone(), Ok(Answer::Hosting { fault: None })),
            );
            assert!(
                !jobs
                    .iter()
                    .any(|job| matches!(job, Job::Ask(Request::Host { .. }))),
                "{failure:?} then {request:?}: {jobs:?}"
            );
        }
    }
}

/// Allow asks the running host to show its own permission window, once: while that is under
/// way every Allow waits, and the host is read again after it answered.
#[test]
fn allow_asks_the_host_for_its_permission_window_once_and_waits_meanwhile() {
    let mut hub = with(
        Page::ThisPc,
        mac_status(mac_host(Grant::NotGranted, Grant::NotGranted)),
    );
    let setup = Request::Host {
        action: HostAction::PermissionSetup,
    };
    assert_eq!(
        hub.act(Page::ThisPc, Act::PermissionSetup, "", ""),
        vec![Job::Ask(setup.clone())]
    );
    assert!(hub
        .act(Page::ThisPc, Act::PermissionSetup, "", "")
        .is_empty());
    let waiting = permission_cards(&hub.blocks(Page::ThisPc));
    assert_eq!(waiting.len(), 2);
    assert!(waiting.iter().all(|(_, _, allow)| *allow == Some(false)));
    let jobs = hub.outcome(
        Page::ThisPc,
        Outcome::Answer(setup, Ok(Answer::Hosting { fault: None })),
    );
    assert_eq!(jobs, vec![Job::Ask(Request::Status)]);
    assert!(
        told_of(&mut hub).is_empty(),
        "a window shown is not a toast"
    );
    assert!(permission_cards(&hub.blocks(Page::ThisPc))
        .iter()
        .all(|(_, _, allow)| *allow == Some(true)));
}

/// Unreadable `media_inside_tailscale` fails closed ON in the host (`MediaRoute::Unreadable`),
/// so its switch must display ON rather than falsely showing OFF; other unreadable switches
/// fail closed OFF, and none display raw CLI lines.
#[test]
fn unreadable_media_inside_tailscale_shows_on_while_other_unreadable_settings_show_off() {
    let mut state = status(HostState::NotRunning, None);
    state.lan = SettingState {
        saved: None,
        lines: vec!["rdx host lan failed: Permission denied (os error 13)".to_owned()],
    };
    state.media_inside_tailscale = Some(SettingState {
        saved: None,
        lines: vec!["rdx host media: unreadable file".to_owned()],
    });
    let hub = with(Page::ThisPc, state);
    let blocks = hub.blocks(Page::ThisPc);
    let find_switch = |title: &str| {
        blocks.iter().find_map(|block| match block {
            Block::Card {
                title: card_title,
                note,
                controls,
                ..
            } if card_title == title => controls.iter().find_map(|control| match control {
                Control::Switch { on, .. } => Some((*on, note.clone())),
                _ => None,
            }),
            _ => None,
        })
    };
    assert_eq!(
        find_switch(words::MEDIA_INSIDE_TAILSCALE),
        Some((true, Some(words::SETTING_UNREADABLE.to_owned())))
    );
    assert_eq!(
        find_switch(words::LAN_HOSTING),
        Some((false, Some(words::SETTING_UNREADABLE.to_owned())))
    );
    let joined = texts(&blocks).join("\n");
    assert!(!joined.contains("os error 13"), "{joined}");
    assert!(!joined.contains("rdx host media"), "{joined}");
}

/// Raw CLI `status.host_lines` never appear on This PC, and `Done.lines` carrying raw CLI
/// commands or stderr are mapped to `rdx-words` sentences.
#[test]
fn raw_cli_host_lines_and_done_lines_never_appear_on_this_pc_or_in_toasts() {
    let mut state = status(HostState::NotRunning, Some("owner@example.com"));
    state.host_lines = vec!["Run `rdx host --daemon` to start.".to_owned()];
    let mut hub = with(Page::ThisPc, state);
    let blocks = hub.blocks(Page::ThisPc);
    let shown = texts(&blocks).join("\n");
    assert!(!shown.contains("rdx host --daemon"), "{shown}");
    assert!(!shown.contains(words::SECTION_STATUS), "{shown}");

    let check = Request::RemoteUpdate {
        machine: "studio".to_owned(),
        check: true,
    };
    hub.act(Page::ThisPc, Act::CheckHost("studio".to_owned()), "", "");
    hub.outcome(
        Page::ThisPc,
        Outcome::Answer(
            check,
            Ok(Answer::Done(Done {
                ok: true,
                lines: vec![
                    "studio is out of date. Update it with `rdx update studio`.".to_owned(),
                ],
            })),
        ),
    );
    assert_eq!(
        told_of(&mut hub),
        [(words::REMOTE_CHECK_AVAILABLE.to_owned(), true)]
    );

    let reset = Request::QualityReset {
        device: "studio".to_owned(),
    };
    hub.act(Page::ThisPc, Act::ResetQuality("studio".to_owned()), "", "");
    hub.outcome(
        Page::ThisPc,
        Outcome::Answer(
            reset,
            Ok(Answer::Done(Done {
                ok: false,
                lines: vec!["rdx quality reset: No such file or directory (os error 2)".to_owned()],
            })),
        ),
    );
    assert_eq!(
        told_of(&mut hub),
        [(words::QUALITY_RESET_FAILED.to_owned(), false)]
    );
}

/// On Windows, turning on sign-in startup and restarting a sign-in host must preserve the
/// saved administrator-rights choice instead of silently downgrading it to `elevated: None`.
#[test]
fn windows_sign_in_startup_and_restart_preserve_saved_elevated() {
    let mut state = status(running("vacant"), None);
    state.elevated = Some(setting(Some(true)));
    state.sign_in_startup = SignInStartup::On;
    let mut hub = with(Page::ThisPc, state.clone());
    assert_eq!(
        hub.act(Page::ThisPc, Act::SignInStartup(true), "", ""),
        [Job::Ask(Request::Host {
            action: HostAction::SignInStartup {
                flags: StartFlags::default(),
                elevated: Some(true),
            },
        })]
    );

    let mut restart_hub = with(Page::ThisPc, state);
    assert_eq!(
        restart_hub.act(Page::ThisPc, Act::RestartHosting, "", ""),
        [Job::Ask(Request::Host {
            action: HostAction::Stop,
        })]
    );
    let jobs = restart_hub.outcome(
        Page::ThisPc,
        Outcome::Answer(
            Request::Host {
                action: HostAction::Stop,
            },
            Ok(Answer::Hosting { fault: None }),
        ),
    );
    assert!(
        jobs.contains(&Job::Ask(Request::Host {
            action: HostAction::SignInStartup {
                flags: StartFlags::default(),
                elevated: Some(true),
            },
        })),
        "{jobs:?}"
    );
}

/// Signed-in devices is an independent read: while it is in flight, host changes still start,
/// its error does not corrupt `self.busy` or finish an unrelated switch change, and stale
/// prior-account answers are dropped after sign-out.
#[test]
fn account_device_list_does_not_block_or_corrupt_host_changes_and_drops_stale_rounds() {
    let mut hub = with(
        Page::Account,
        status(running("vacant"), Some("first@example.com")),
    );
    let first_gen = hub.account_gen();
    assert_eq!(
        hub.act(Page::Account, Act::ShowAccountDevices, "", ""),
        [Job::Ask(Request::AccountDeviceList)]
    );
    // Starting a host setting change must still succeed while AccountDeviceList is in flight.
    assert_eq!(
        hub.act(Page::ThisPc, Act::Lan(true), "", ""),
        [Job::Ask(Request::Setting {
            setting: HostSetting::Lan,
            on: true,
        })]
    );
    // A fault on AccountDeviceList must NOT clear `busy` or finish `quick` (`Act::Lan`).
    hub.outcome(
        Page::Account,
        Outcome::from_ask(
            Some(first_gen),
            Request::AccountDeviceList,
            Err(Fault::Failed),
        ),
    );
    assert_eq!(told_of(&mut hub), [(Fault::Failed.sentence(), false)]);
    assert!(
        hub.act(Page::ThisPc, Act::Audio(false), "", "").is_empty(),
        "Lan change is still busy"
    );
    // Finish Lan change, start another AccountDeviceList, then sign out before it lands.
    hub.outcome(
        Page::ThisPc,
        Outcome::Answer(
            Request::Setting {
                setting: HostSetting::Lan,
                on: true,
            },
            Ok(Answer::Setting {
                took: HostTook::Confirmed,
            }),
        ),
    );
    let _ = told_of(&mut hub);
    let pre_signout_gen = hub.account_gen();
    assert_eq!(
        hub.act(Page::Account, Act::ShowAccountDevices, "", ""),
        [Job::Ask(Request::AccountDeviceList)]
    );
    hub.act(Page::Account, Act::SignOut, "", "");
    hub.outcome(
        Page::Account,
        Outcome::Answer(
            Request::AccountSignOut,
            Ok(Answer::Done(Done {
                ok: true,
                lines: Vec::new(),
            })),
        ),
    );
    assert!(hub.account_gen() > pre_signout_gen);
    // Stale AccountDeviceList from before sign-out must be dropped.
    hub.outcome(
        Page::Account,
        Outcome::from_ask(
            Some(pre_signout_gen),
            Request::AccountDeviceList,
            Ok(Answer::AccountDevices(AccountDevices {
                devices: vec![AccountDevice {
                    id: "stale001".to_owned(),
                    name: "Old Account Mac".to_owned(),
                    signed_in: "1 day ago".to_owned(),
                    last_active: None,
                    ip: None,
                    is_current: false,
                }],
            })),
        ),
    );
    assert!(!texts(&hub.blocks(Page::Account))
        .iter()
        .any(|text| text.contains("Old Account Mac")));
}

/// Signing out or signing in clears cached and stale guest links and plan state and rejects
/// stale `Outcome::AccountRound` responses from the prior account.
#[test]
fn signing_out_and_in_clears_cached_and_stale_guest_links_and_plan() {
    let mut hub = Hub::new();
    hub.opened(Page::GuestLinks);
    hub.outcome(
        Page::GuestLinks,
        Outcome::Answer(
            Request::Status,
            Ok(Answer::Status(Box::new(status(
                running("vacant"),
                Some("alice@example.com"),
            )))),
        ),
    );
    let alice_gen = hub.account_gen();
    hub.outcome(
        Page::GuestLinks,
        Outcome::from_ask(
            Some(alice_gen),
            Request::GuestLinks,
            Ok(Answer::GuestLinks(GuestLinks {
                links: vec![GuestLinkRow {
                    id: "g-alice".to_owned(),
                    computer: "Alice Studio".to_owned(),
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
    hub.outcome(
        Page::GuestLinks,
        Outcome::from_ask(
            Some(alice_gen),
            Request::AccountPlan,
            Ok(Answer::AccountPlan(plan(PlanTier::Standard, true))),
        ),
    );
    // Fail both once so they sit in `Read::Failed { stale: Some(_) }` as well.
    hub.outcome(
        Page::GuestLinks,
        Outcome::from_ask(Some(alice_gen), Request::GuestLinks, Err(Fault::Failed)),
    );
    hub.outcome(
        Page::GuestLinks,
        Outcome::from_ask(Some(alice_gen), Request::AccountPlan, Err(Fault::Failed)),
    );
    assert!(matches!(
        hub.live_links(),
        Reading::Failed { stale: Some(1), .. }
    ));

    hub.act(Page::Account, Act::SignOut, "", "");
    let jobs = hub.outcome(
        Page::Account,
        Outcome::Answer(
            Request::AccountSignOut,
            Ok(Answer::Done(Done {
                ok: true,
                lines: Vec::new(),
            })),
        ),
    );
    assert!(jobs.contains(&Job::Ask(Request::AccountPlan)), "{jobs:?}");
    assert_eq!(hub.unlocks(PremiumFeature::GuestLinks), None);
    assert_eq!(hub.live_links(), Reading::Quiet);
    assert!(!texts(&hub.blocks(Page::GuestLinks))
        .iter()
        .any(|text| text.contains("Alice Studio")));

    // A late response from Alice's account generation must not repopulate links or plan.
    hub.outcome(
        Page::GuestLinks,
        Outcome::from_ask(
            Some(alice_gen),
            Request::GuestLinks,
            Ok(Answer::GuestLinks(GuestLinks {
                links: vec![GuestLinkRow {
                    id: "g-alice-late".to_owned(),
                    computer: "Alice Late".to_owned(),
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
    assert_eq!(hub.live_links(), Reading::Quiet);
}

/// Secret-bearing Chrome types (`Block`, `Job`, `Outcome`, `LinkState`) redact pairing codes,
/// invitations, sign-in codes, clipboard copy payloads, and guest link URLs in `Debug`.
#[test]
fn debug_output_of_block_job_outcome_and_link_state_redacts_secrets() {
    let block_code = format!(
        "{:?}",
        Block::Code {
            code: "WXYZ-9876".to_owned(),
            note: "note".to_owned(),
            invitation: Some(Zeroizing::new("RDX://PAIR/1/SECRETTOKEN".to_owned())),
        }
    );
    assert!(!block_code.contains("WXYZ-9876"), "{block_code}");
    assert!(!block_code.contains("SECRETTOKEN"), "{block_code}");
    assert!(block_code.contains("<secret>"), "{block_code}");

    let block_secret = format!(
        "{:?}",
        Block::Secret(Zeroizing::new(
            "https://relay.example/g/topsecret".to_owned()
        ))
    );
    assert!(!block_secret.contains("topsecret"), "{block_secret}");
    assert!(block_secret.contains("<secret>"), "{block_secret}");

    let job_copy = format!(
        "{:?}",
        Job::Copy(Zeroizing::new(
            "https://relay.example/g/copysecret".to_owned()
        ))
    );
    assert!(!job_copy.contains("copysecret"), "{job_copy}");

    let job_signin = format!(
        "{:?}",
        Job::Ask(Request::AccountSignIn {
            email: "owner@example.com".to_owned(),
            code: "739104".to_owned(),
        })
    );
    assert!(!job_signin.contains("739104"), "{job_signin}");
    assert!(job_signin.contains("<secret>"), "{job_signin}");

    let outcome_code = format!(
        "{:?}",
        Outcome::Code(Ok(Answer::PairingCode(PairingCode {
            code: "ABCD-1234".to_owned(),
            expires_in_secs: 60,
            invitation: Some("RDX://PAIR/1/INVITESECRET".to_owned()),
            lines: Vec::new(),
        })))
    );
    assert!(!outcome_code.contains("ABCD-1234"), "{outcome_code}");
    assert!(!outcome_code.contains("INVITESECRET"), "{outcome_code}");

    let outcome_guest = format!(
        "{:?}",
        Outcome::Guest(GuestEvent::Ready {
            url: "https://relay.example/g/guestbearer".to_owned(),
        })
    );
    assert!(!outcome_guest.contains("guestbearer"), "{outcome_guest}");

    let link_live = format!(
        "{:?}",
        LinkState::Live {
            url: Zeroizing::new("https://relay.example/g/statesecret".to_owned()),
            lines: Vec::new(),
        }
    );
    assert!(!link_live.contains("statesecret"), "{link_live}");
}

/// Closing the pairing code sheet (`Act::HideCode`) must not be blocked while a change or code
/// request is in flight (`self.busy.is_some()`).
#[test]
fn hide_code_runs_while_another_change_or_code_ask_is_busy() {
    let mut hub = with(Page::ThisPc, status(running("vacant"), None));
    hub.outcome(
        Page::ThisPc,
        Outcome::Code(Ok(Answer::PairingCode(PairingCode {
            code: "ABCD-EFGH".to_owned(),
            expires_in_secs: 60,
            invitation: None,
            lines: Vec::new(),
        }))),
    );
    assert!(hub.code().is_some());
    assert_eq!(
        hub.act(Page::ThisPc, Act::Lan(true), "", ""),
        [Job::Ask(Request::Setting {
            setting: HostSetting::Lan,
            on: true,
        })]
    );
    assert!(hub.act(Page::ThisPc, Act::HideCode, "", "").is_empty());
    assert!(hub.code().is_none());
}
