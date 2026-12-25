//! The Mac's permissions: each card's state as a status mark and its word with the remedy
//! beside it, System Settings opened at a pane whatever is under way, the Welcome's Host step
//! showing This Mac's permission section, its Network step showing what macOS answered, and
//! RDX Host's own permission window offered once after Start Hosting.

use super::*;

/// The two cards of This Mac's permission section, as drawn.
fn permission_rows(blocks: &[Block]) -> Vec<(Option<CardState>, Vec<Control>)> {
    let section = blocks
        .iter()
        .position(
            |block| matches!(block, Block::Heading(text) if text == words::SECTION_PERMISSIONS),
        )
        .expect("the permission section");
    blocks[section + 1..]
        .iter()
        .map_while(|block| match block {
            Block::Card {
                state, controls, ..
            } => Some((state.clone(), controls.clone())),
            _ => None,
        })
        .collect()
}

/// A permission's state is drawn as a mark and its word: allowed is the world being right,
/// not allowed waits on the person and offers Allow (the host's own permission window, where
/// macOS asks), and a state the host does not know offers that pane of System Settings. Before
/// a host reports, nothing is said and nothing offered.
#[test]
fn each_permission_card_marks_its_state_and_offers_the_remedy_for_it() {
    let allow = Control::button(Act::PermissionSetup, words::ALLOW_IN_HOST, true);
    let open = |pane, label| Control::button(Act::OpenPrivacy(pane), label, true);
    let cases = [
        (
            Grant::Granted,
            Some(CardState::marked(words::GRANTED, Mark::Ok)),
            [Vec::new(), Vec::new()],
        ),
        (
            Grant::NotGranted,
            Some(CardState::marked(words::NOT_GRANTED, Mark::Warning)),
            [vec![allow.clone()], vec![allow.clone()]],
        ),
        (
            Grant::Unknown,
            Some(CardState::marked(words::GRANT_UNKNOWN, Mark::Idle)),
            [
                vec![open(
                    PrivacyPane::ScreenRecording,
                    words::OPEN_SCREEN_RECORDING_SETTINGS,
                )],
                // The pane's name as this Mac shows it, as the card's title has it.
                vec![open(
                    PrivacyPane::Accessibility,
                    words::open_control_settings(rdx_control::running_control_pane()),
                )],
            ],
        ),
    ];
    for (grant, state, [screen, input]) in cases {
        let hub = with(Page::ThisPc, mac_status(mac_host(grant, grant)));
        assert_eq!(
            permission_rows(&hub.blocks(Page::ThisPc)),
            [(state.clone(), screen), (state, input)],
            "{grant:?}"
        );
    }
    let stopped = with(Page::ThisPc, mac_status(HostState::NotRunning));
    assert_eq!(
        permission_rows(&stopped.blocks(Page::ThisPc)),
        [(None, Vec::new()), (None, Vec::new())]
    );
}

/// Opening a pane of System Settings changes nothing, so it is never held up: while Allow's
/// ask is out it still opens its pane, beside the Allow that waits, and the ask stays out.
#[test]
fn a_privacy_pane_opens_at_once_while_a_change_is_under_way() {
    let mut hub = with(
        Page::ThisPc,
        mac_status(mac_host(Grant::Unknown, Grant::NotGranted)),
    );
    hub.act(Page::ThisPc, Act::PermissionSetup, "", "");
    let rows = permission_rows(&hub.blocks(Page::ThisPc));
    assert!(is_enabled(rows[0].1.first()), "{rows:?}");
    assert!(!is_enabled(rows[1].1.first()), "{rows:?}");
    let panes = [
        (
            PrivacyPane::ScreenRecording,
            words::SCREEN_RECORDING_SETTINGS_URL,
        ),
        (
            PrivacyPane::Accessibility,
            words::ACCESSIBILITY_SETTINGS_URL,
        ),
        (
            PrivacyPane::LocalNetwork,
            rdx_words::LOCAL_NETWORK_SETTINGS_URL,
        ),
    ];
    for (pane, url) in panes {
        assert_eq!(
            hub.act(Page::ThisPc, Act::OpenPrivacy(pane), "", ""),
            [Job::Open(url)],
            "{pane:?}"
        );
    }
    assert!(!hub.is_changing());
    assert!(
        hub.act(Page::ThisPc, Act::PermissionSetup, "", "")
            .is_empty(),
        "Allow's ask is still out"
    );
}

/// The Welcome's Host step on a Mac shows This Mac's permission section cards and note, plus
/// Restart Hosting (whereas This Mac puts Restart Hosting in its lead banner without duplicating
/// it in the permissions section). Where This PC has no such section, the step has none either.
#[test]
fn the_welcomes_host_step_shows_this_macs_permission_section() {
    let to_host = |status: Status| {
        let mut hub = with(Page::Welcome, status);
        for _ in 0..3 {
            hub.act(Page::Welcome, Act::WelcomeNext, "", "");
        }
        assert_eq!(hub.step(), Step::Host);
        hub
    };
    let hub = to_host(mac_status(mac_host(Grant::Granted, Grant::NotGranted)));
    let this_mac = hub.this_pc();
    let from = this_mac
        .iter()
        .position(
            |block| matches!(block, Block::Heading(text) if text == words::SECTION_PERMISSIONS),
        )
        .expect("This Mac's permission section");
    let to = this_mac[from + 1..]
        .iter()
        .position(|block| matches!(block, Block::Heading(_)))
        .map_or(this_mac.len(), |at| from + 1 + at);
    let section = &this_mac[from..to];
    assert_eq!(
        restart_button(section),
        None,
        "This Mac does not duplicate Restart Hosting inside the permissions section"
    );
    assert_eq!(
        restart_button(&this_mac),
        Some(true),
        "This Mac places Restart Hosting in the lead banner"
    );
    let welcome = hub.blocks(Page::Welcome);
    let shown_at = welcome
        .windows(section.len())
        .position(|shown| shown == section);
    assert_eq!(restart_button(&welcome), Some(true));
    let hosting = welcome.iter().position(|block| {
        matches!(block, Block::Buttons(controls) if button(controls, words::STOP_HOSTING).is_some())
    });
    assert!(
        matches!((hosting, shown_at), (Some(hosting), Some(at)) if hosting < at),
        "{welcome:?}"
    );

    let other = Status {
        platform: "windows".to_owned(),
        ..mac_status(mac_host(Grant::NotGranted, Grant::NotGranted))
    };
    assert!(!texts(&to_host(other).blocks(Page::Welcome))
        .contains(&words::SECTION_PERMISSIONS.to_owned()));
}

/// The Welcome's Network step on a Mac: what the computer list says of the local network, as
/// one card with its mark and the way to System Settings where macOS refused or was not
/// answered; allowed only once a pass has read the list. It says nothing of the host, so no
/// wait for it or failure of it shows there.
#[cfg(target_os = "macos")]
#[test]
fn the_macs_network_step_shows_what_macos_answered_and_nothing_of_the_host() {
    use LocalNetworkAccess::{Denied, Unanswered};
    let settings = Control::button(
        Act::OpenPrivacy(PrivacyPane::LocalNetwork),
        rdx_words::OPEN_LOCAL_NETWORK_SETTINGS,
        true,
    );
    let card = |note: &str, state: Option<CardState>, controls: Vec<Control>| Block::Card {
        title: rdx_words::LOCAL_NETWORK_ALERT_TITLE.to_owned(),
        spoken_title: None,
        note: Some(note.to_owned()),
        state,
        controls,
    };
    let waiting = card(words::STEP_NETWORK_WAITING, None, Vec::new());
    let denied = card(
        rdx_words::LOCAL_NETWORK_DENIED,
        Some(CardState::marked(words::NOT_GRANTED, Mark::Warning)),
        vec![settings.clone()],
    );
    let cases = [
        (ListRead::Waiting, None, waiting.clone(), false),
        (ListRead::Failed, None, waiting, false),
        (
            ListRead::Read,
            None,
            card(
                words::STEP_NETWORK_ALLOWED,
                Some(CardState::marked(words::GRANTED, Mark::Ok)),
                Vec::new(),
            ),
            true,
        ),
        (ListRead::Read, Some(Denied), denied.clone(), true),
        (ListRead::Waiting, Some(Denied), denied, false),
        (
            ListRead::Read,
            Some(Unanswered),
            card(
                rdx_words::LOCAL_NETWORK_UNANSWERED,
                Some(CardState::marked(words::GRANT_UNKNOWN, Mark::Idle)),
                vec![settings],
            ),
            true,
        ),
    ];
    let mut hub = Hub::new();
    hub.opened(Page::Welcome);
    hub.act(Page::Welcome, Act::WelcomeNext, "", "");
    assert_eq!(hub.step(), Step::Network);
    // The status read has run long enough to say it is still loading anywhere it is drawn.
    hub.set_clock(STILL_MS + 1);
    let shape = |hub: &Hub| {
        let blocks = hub.blocks(Page::Welcome);
        assert!(
            matches!(blocks.first(), Some(Block::Hero { .. })),
            "{blocks:?}"
        );
        assert!(
            matches!(blocks.last(), Some(Block::Buttons(controls)) if button(controls, words::BACK).is_some()),
            "{blocks:?}"
        );
        blocks[1..blocks.len() - 1].to_vec()
    };
    for (read, access, drawn, changed) in cases {
        assert_eq!(
            hub.set_local_network(read, access),
            changed,
            "{read:?} {access:?}"
        );
        assert_eq!(shape(&hub), [drawn], "{read:?} {access:?}");
    }
    hub.outcome(
        Page::Welcome,
        Outcome::Answer(Request::Status, Err(Fault::Failed)),
    );
    assert_eq!(shape(&hub).len(), 1, "no failure of the host's read");
}

/// Elsewhere the Network step keeps what it shows of the host (Windows' firewall, Linux's
/// sentence), and what the computer list says of a local network changes nothing it draws.
#[cfg(not(target_os = "macos"))]
#[test]
fn the_network_step_elsewhere_shows_nothing_of_macos() {
    let mut hub = with(Page::Welcome, status(HostState::NotRunning, None));
    hub.act(Page::Welcome, Act::WelcomeNext, "", "");
    assert_eq!(hub.step(), Step::Network);
    let before = hub.blocks(Page::Welcome);
    assert!(!hub.set_local_network(ListRead::Read, Some(LocalNetworkAccess::Denied)));
    assert_eq!(hub.blocks(Page::Welcome), before);
}

fn start() -> Request {
    Request::Host {
        action: HostAction::Background {
            flags: StartFlags::default(),
        },
    }
}

fn setup() -> Request {
    Request::Host {
        action: HostAction::PermissionSetup,
    }
}

fn hosted(request: Request, fault: Option<HostFault>) -> Outcome {
    Outcome::Answer(request, Ok(Answer::Hosting { fault }))
}

fn read(status: Status) -> Outcome {
    Outcome::Answer(Request::Status, Ok(Answer::Status(Box::new(status))))
}

fn lacking() -> Status {
    mac_status(mac_host(Grant::Granted, Grant::NotGranted))
}

fn setups(jobs: &[Job]) -> usize {
    jobs.iter().filter(|job| **job == Job::Ask(setup())).count()
}

/// This Mac with no host running, and Start Hosting pressed.
fn started() -> Hub {
    let mut hub = with(Page::ThisPc, mac_status(HostState::NotRunning));
    assert_eq!(
        hub.act(Page::ThisPc, Act::StartHosting, "", ""),
        [Job::Ask(start())]
    );
    hub
}

/// A host started in the background keeps its permission window hidden, so after Start Hosting
/// the first status that shows the host running decides once: lacking a permission, the hub
/// asks the host for that window as Allow does. A status read before the start answered asks
/// nothing, and a later status asks nothing again. The window's answer is Allow's: the host is
/// read again, nothing is toasted, and the start's card stays as it ended.
#[test]
fn start_hosting_offers_the_hosts_permission_window_once_the_host_shows_one_lacking() {
    let mut hub = started();
    assert_eq!(
        setups(&hub.outcome(Page::ThisPc, read(lacking()))),
        0,
        "before the answer"
    );
    let jobs = hub.outcome(Page::ThisPc, hosted(start(), None));
    assert_eq!(setups(&jobs), 0, "{jobs:?}");
    assert_eq!(setups(&hub.outcome(Page::ThisPc, read(lacking()))), 1);
    assert_eq!(
        setups(&hub.outcome(Page::ThisPc, read(lacking()))),
        0,
        "once"
    );

    let card = |hub: &Hub| {
        hub.blocks(Page::ThisPc)
            .into_iter()
            .filter(|block| matches!(block, Block::Progress { .. }))
            .collect::<Vec<_>>()
    };
    let before = card(&hub);
    assert!(
        matches!(
            before.as_slice(),
            [Block::Progress {
                state: Progress::Done,
                ..
            }]
        ),
        "{before:?}"
    );
    assert!(
        hub.act(Page::ThisPc, Act::PermissionSetup, "", "")
            .is_empty(),
        "the ask is out"
    );
    let jobs = hub.outcome(Page::ThisPc, hosted(setup(), None));
    assert_eq!(jobs, [Job::Ask(Request::Status)]);
    assert!(told_of(&mut hub).is_empty());
    assert_eq!(card(&hub), before);
    let failed = {
        let mut hub = started();
        hub.outcome(Page::ThisPc, hosted(start(), None));
        hub.outcome(Page::ThisPc, read(lacking()));
        hub.outcome(Page::ThisPc, hosted(setup(), Some(HostFault::StartFailed)));
        hub
    };
    assert_eq!(
        card(&failed),
        before,
        "a window that failed leaves the start's card"
    );
}

/// The read that decides may be one the watch tells, which carries the host's permissions as
/// a full read does.
#[test]
fn a_watched_read_after_the_start_decides_the_offer() {
    let mut hub = started();
    hub.outcome(Page::ThisPc, hosted(start(), None));
    assert!(hub.follow(Page::ThisPc).contains(&Job::Watch {
        sign_in_startup: SignInStartup::Off
    }));
    let watched = |host| Outcome::Watched {
        sign_in_startup: SignInStartup::Off,
        quick: Box::new(quick(host)),
    };
    let jobs = hub.outcome(
        Page::ThisPc,
        watched(mac_host(Grant::NotGranted, Grant::Granted)),
    );
    assert_eq!(setups(&jobs), 1, "{jobs:?}");
    let jobs = hub.outcome(
        Page::ThisPc,
        watched(mac_host(Grant::NotGranted, Grant::NotGranted)),
    );
    assert_eq!(setups(&jobs), 0, "{jobs:?}");
}

/// A status that lands while another change is under way waits, as Allow would: the next one
/// after that change answered decides.
#[test]
fn the_offer_waits_for_a_change_under_way_to_answer() {
    let mut hub = started();
    hub.outcome(Page::ThisPc, hosted(start(), None));
    let lan = Request::Setting {
        setting: HostSetting::Lan,
        on: true,
    };
    assert_eq!(
        hub.act(Page::ThisPc, Act::Lan(true), "", ""),
        [Job::Ask(lan.clone())]
    );
    assert_eq!(setups(&hub.outcome(Page::ThisPc, read(lacking()))), 0);
    hub.outcome(
        Page::ThisPc,
        Outcome::Answer(
            lan,
            Ok(Answer::Setting {
                took: HostTook::Confirmed,
            }),
        ),
    );
    assert_eq!(setups(&hub.outcome(Page::ThisPc, read(lacking()))), 1);
}

/// No offer follows a start that failed, a host that has both permissions or does not know,
/// one that reports none, a Windows or Linux status, Restart Hosting's start or sign-in
/// startup; and once a status decided, a later one lacking a permission asks nothing.
#[test]
fn no_offer_follows_anything_but_a_start_that_went_through_to_a_mac_host_lacking_one() {
    let unreported = {
        let mut host = mac_host(Grant::Granted, Grant::Granted);
        if let HostState::Running(running) = &mut host {
            running.permissions = None;
        }
        mac_status(host)
    };
    let decided = [
        mac_status(mac_host(Grant::Granted, Grant::Granted)),
        mac_status(mac_host(Grant::Unknown, Grant::Unknown)),
        unreported,
        Status {
            platform: "windows".to_owned(),
            ..lacking()
        },
        Status {
            platform: "linux".to_owned(),
            ..lacking()
        },
    ];
    for first in decided {
        let mut hub = started();
        hub.outcome(Page::ThisPc, hosted(start(), None));
        assert_eq!(
            setups(&hub.outcome(Page::ThisPc, read(first.clone()))),
            0,
            "{first:?}"
        );
        assert_eq!(
            setups(&hub.outcome(Page::ThisPc, read(lacking()))),
            0,
            "after {first:?}"
        );
    }

    for answer in [
        Ok(Answer::Hosting {
            fault: Some(HostFault::StartFailed),
        }),
        Ok(Answer::Refused {
            sentence: "refused".to_owned(),
        }),
        Err(Fault::Failed),
    ] {
        let mut hub = started();
        hub.outcome(Page::ThisPc, Outcome::Answer(start(), answer.clone()));
        assert_eq!(
            setups(&hub.outcome(Page::ThisPc, read(lacking()))),
            0,
            "{answer:?}"
        );
    }

    let mut restarted = with(Page::ThisPc, lacking());
    restarted.act(Page::ThisPc, Act::RestartHosting, "", "");
    let jobs = restarted.outcome(
        Page::ThisPc,
        hosted(
            Request::Host {
                action: HostAction::Stop,
            },
            None,
        ),
    );
    assert!(jobs.contains(&Job::Ask(start())), "{jobs:?}");
    restarted.outcome(Page::ThisPc, hosted(start(), None));
    assert_eq!(
        setups(&restarted.outcome(Page::ThisPc, read(lacking()))),
        0,
        "a restart"
    );

    let at_sign_in = Request::Host {
        action: HostAction::SignInStartup {
            flags: StartFlags::default(),
            elevated: None,
        },
    };
    let mut hub = with(Page::ThisPc, mac_status(HostState::NotRunning));
    assert_eq!(
        hub.act(Page::ThisPc, Act::SignInStartup(true), "", ""),
        [Job::Ask(at_sign_in.clone())]
    );
    hub.outcome(Page::ThisPc, hosted(at_sign_in, None));
    assert_eq!(
        setups(&hub.outcome(Page::ThisPc, read(lacking()))),
        0,
        "sign-in startup"
    );
}

/// The status read asked last, landing as a window tags it ([`Outcome::from_ask`]).
fn read_asked(hub: &Hub, status: Status) -> Outcome {
    Outcome::from_ask(
        Some(hub.status_round()),
        Request::Status,
        Ok(Answer::Status(Box::new(status))),
    )
}

fn watched(host: HostState) -> Outcome {
    Outcome::Watched {
        sign_in_startup: SignInStartup::Off,
        quick: Box::new(quick(host)),
    }
}

fn stopping() -> HostState {
    let mut host = mac_host(Grant::Granted, Grant::NotGranted);
    if let HostState::Running(running) = &mut host {
        running.start = HostStart::Stopping;
    }
    host
}

/// Start Hosting, its answer that went through, and the watch that follows.
fn start_answered() -> Hub {
    let mut hub = started();
    let jobs = hub.outcome(Page::ThisPc, hosted(start(), None));
    assert!(jobs.contains(&Job::Ask(Request::Status)), "{jobs:?}");
    hub.follow(Page::ThisPc);
    hub
}

/// Any other hosting change pressed after the start's answer, Stop Hosting or Allow, takes
/// the offer away: once its own answer is in, a status lacking a permission asks nothing.
#[test]
fn another_hosting_change_after_the_start_takes_the_offer_away() {
    for (act, action) in [
        (Act::StopHosting, HostAction::Stop),
        (Act::PermissionSetup, HostAction::PermissionSetup),
    ] {
        let mut hub = started();
        hub.outcome(Page::ThisPc, hosted(start(), None));
        let asked = Request::Host { action };
        assert_eq!(
            hub.act(Page::ThisPc, act.clone(), "", ""),
            [Job::Ask(asked.clone())]
        );
        hub.outcome(Page::ThisPc, hosted(asked, None));
        assert_eq!(
            setups(&hub.outcome(Page::ThisPc, read(lacking()))),
            0,
            "{act:?}"
        );
    }
}

/// Before the full read asked after the start's answer, a watched status that shows no host
/// running yet, or one stopping, leaves the offer waiting, and a running one decides.
#[test]
fn a_watched_host_not_running_yet_or_stopping_leaves_the_offer_waiting() {
    let mut hub = start_answered();
    for host in [HostState::NotRunning, stopping()] {
        assert_eq!(
            setups(&hub.outcome(Page::ThisPc, watched(host.clone()))),
            0,
            "{host:?}"
        );
    }
    let jobs = hub.outcome(
        Page::ThisPc,
        watched(mac_host(Grant::Granted, Grant::NotGranted)),
    );
    assert_eq!(setups(&jobs), 1, "{jobs:?}");
}

/// The full read asked after the start's answer decides for good, as the Mac app decides on
/// the status right after its start: one that shows no host running, or one stopping, ends
/// the offer, so a host started later outside the app (Terminal, the TUI, a remote update)
/// that lacks a permission is never sent its window unbidden.
#[test]
fn the_full_read_after_the_starts_answer_decides_even_with_no_host_running() {
    for host in [HostState::NotRunning, stopping()] {
        let mut hub = start_answered();
        let landed = read_asked(&hub, mac_status(host.clone()));
        assert_eq!(setups(&hub.outcome(Page::ThisPc, landed)), 0, "{host:?}");
        let later = mac_host(Grant::Granted, Grant::NotGranted);
        assert_eq!(
            setups(&hub.outcome(Page::ThisPc, watched(later))),
            0,
            "{host:?}"
        );
        let full = read_asked(&hub, lacking());
        assert_eq!(setups(&hub.outcome(Page::ThisPc, full)), 0, "{host:?}");
    }
}

/// A full read asked before the start's answer does not decide when it lands after it: one a
/// window tagged is older than the read the answer asked, and one that carries no round cannot
/// be placed after the answer, so it decides only as a watched one does. A running host then
/// still decides.
#[test]
fn a_full_read_asked_before_the_starts_answer_does_not_decide() {
    let mut hub = started();
    let jobs = hub.act(Page::ThisPc, Act::Refresh, "", "");
    assert!(jobs.contains(&Job::Ask(Request::Status)), "{jobs:?}");
    let before = hub.status_round();
    hub.outcome(Page::ThisPc, hosted(start(), None));
    let older = Outcome::from_ask(
        Some(before),
        Request::Status,
        Ok(Answer::Status(Box::new(mac_status(HostState::NotRunning)))),
    );
    assert_eq!(setups(&hub.outcome(Page::ThisPc, older)), 0);
    let unplaced = read(mac_status(HostState::NotRunning));
    assert_eq!(setups(&hub.outcome(Page::ThisPc, unplaced)), 0);
    assert_eq!(setups(&hub.outcome(Page::ThisPc, read(lacking()))), 1);
}

/// The unified Remote microphone card sits right beside Share sound (never split below Web Connect
/// under Permissions), shows driver setup actions without a misleading ON switch until ready,
/// omits Remove on Welcome, runs Install/Remove through the live Grid Progress card with GUI-safe
/// error fallbacks, and toggles HostSetting::Mic with unreadable settings failing closed off.
#[test]
fn remote_microphone_card_shows_live_driver_states_and_install_remove_progress() {
    use rdx_control::app_bridge::{VirtualMicDoctorState as State, VirtualMicStatus};
    use rdx_words::mic as mic_words;

    let vm = |state: State| {
        Some(VirtualMicStatus {
            state,
            driver_version: None,
            setting_on: Some(true),
            active_session: false,
        })
    };
    let mic_switch_on = Control::Switch {
        act: Act::Mic(true),
        on: true,
        enabled: true,
    };
    let mic_cards = |blocks: &[Block]| -> Vec<_> {
        blocks
            .iter()
            .filter_map(|block| match block {
                Block::Card {
                    title,
                    note,
                    state,
                    controls,
                    ..
                } if title == mic_words::HOST_MIC_SETTING => {
                    Some((note.clone(), state.clone(), controls.clone()))
                }
                _ => None,
            })
            .collect()
    };
    let mic_card = |blocks: &[Block]| {
        let cards = mic_cards(blocks);
        assert_eq!(
            cards.len(),
            1,
            "expected exactly one unified Remote microphone card"
        );
        cards.into_iter().next().unwrap()
    };
    let to_welcome_host = |status: Status| {
        let mut hub = with(Page::Welcome, status);
        for _ in 0..3 {
            hub.act(Page::Welcome, Act::WelcomeNext, "", "");
        }
        assert_eq!(hub.step(), Step::Host);
        hub
    };

    // macOS states: unified top card directly after Share sound; Permissions keeps only Screen
    // Recording + Accessibility; no misleading ON switch while setup is incomplete.
    let mac_cases = [
        (
            State::NotInstalled,
            Mark::Warning,
            mic_words::HOST_MIC_NOT_INSTALLED,
            vec![Control::button(
                Act::InstallVirtualMic,
                mic_words::HOST_MIC_INSTALL_ACTION,
                true,
            )],
            vec![Control::button(
                Act::InstallVirtualMic,
                mic_words::HOST_MIC_INSTALL_ACTION,
                true,
            )],
            mic_words::HOST_MIC_DRIVER_NOTE,
        ),
        (
            State::Outdated,
            Mark::Warning,
            mic_words::HOST_MIC_OUTDATED,
            vec![Control::button(
                Act::InstallVirtualMic,
                mic_words::HOST_MIC_UPDATE_BUTTON,
                true,
            )],
            vec![Control::button(
                Act::InstallVirtualMic,
                mic_words::HOST_MIC_UPDATE_BUTTON,
                true,
            )],
            mic_words::doctor::DoctorState::Outdated.summary(),
        ),
        (
            State::NotVerified,
            Mark::Warning,
            mic_words::HOST_MIC_NOT_VERIFIED,
            vec![Control::button(
                Act::InstallVirtualMic,
                mic_words::HOST_MIC_REINSTALL_BUTTON,
                true,
            )],
            vec![Control::button(
                Act::InstallVirtualMic,
                mic_words::HOST_MIC_REINSTALL_BUTTON,
                true,
            )],
            mic_words::doctor::DoctorState::NotVerified.summary(),
        ),
        (
            State::RestartRequired,
            Mark::Warning,
            mic_words::HOST_MIC_RESTART_STATE,
            Vec::new(),
            Vec::new(),
            mic_words::HOST_MIC_RESTART_MAC,
        ),
        (
            State::Ready,
            Mark::Ok,
            mic_words::HOST_MIC_READY,
            vec![
                Control::button(
                    Act::UninstallVirtualMic,
                    mic_words::HOST_MIC_REMOVE_ACTION,
                    true,
                ),
                mic_switch_on.clone(),
            ],
            vec![mic_switch_on.clone()],
            mic_words::HOST_MIC_SETTING_NOTE,
        ),
    ];
    for (state, mark, word, expected_this_pc, expected_welcome, expected_note) in mac_cases {
        let st = Status {
            virtual_mic: vm(state),
            ..mac_status(mac_host(Grant::Granted, Grant::Granted))
        };
        let hub = with(Page::ThisPc, st.clone());
        let blocks = hub.blocks(Page::ThisPc);
        let rows = permission_rows(&blocks);
        assert_eq!(
            rows.len(),
            2,
            "Permissions holds Screen Recording and Accessibility only"
        );
        // Verify Remote microphone sits immediately after Share sound (before Web Connect).
        let share_idx = blocks
            .iter()
            .position(|b| matches!(b, Block::Card { title, .. } if title == words::SHARE_SOUND))
            .expect("Share sound");
        let mic_idx = blocks
            .iter()
            .position(
                |b| matches!(b, Block::Card { title, .. } if title == mic_words::HOST_MIC_SETTING),
            )
            .expect("Remote microphone");
        assert_eq!(
            mic_idx,
            share_idx + 1,
            "{state:?}: Remote microphone follows Share sound"
        );

        let (note, card_state, controls) = mic_card(&blocks);
        assert_eq!(note.as_deref(), Some(expected_note));
        assert_eq!(card_state, Some(CardState::marked(word, mark)));
        assert_eq!(controls, expected_this_pc, "{state:?}");

        let welcome_hub = to_welcome_host(st);
        let (_, _, welcome_controls) = mic_card(&welcome_hub.blocks(Page::Welcome));
        assert_eq!(welcome_controls, expected_welcome, "Welcome {state:?}");
    }

    // Windows (ThirdPartyAvailable -> Install + switch, no Permissions heading) and Linux (Ready -> switch only).
    let win_third_party = Status {
        virtual_mic: vm(State::ThirdPartyAvailable),
        ..status(HostState::NotRunning, None)
    };
    let win_welcome = to_welcome_host(win_third_party);
    let win_blocks = win_welcome.blocks(Page::Welcome);
    assert!(!texts(&win_blocks).contains(&words::SECTION_PERMISSIONS.to_owned()));
    assert_eq!(
        mic_card(&win_blocks).2,
        vec![
            Control::button(
                Act::InstallVirtualMic,
                mic_words::HOST_MIC_INSTALL_ACTION,
                true
            ),
            mic_switch_on.clone(),
        ]
    );

    let linux_ready = Status {
        platform: "linux".to_owned(),
        elevated: None,
        firewall: None,
        virtual_mic: vm(State::Ready),
        ..status(HostState::NotRunning, None)
    };
    let linux_hub = with(Page::ThisPc, linux_ready);
    let (linux_note, linux_state, linux_controls) = mic_card(&linux_hub.blocks(Page::ThisPc));
    assert_eq!(
        linux_note.as_deref(),
        Some(mic_words::HOST_MIC_LINUX_READY_NOTE)
    );
    assert_eq!(
        linux_state,
        Some(CardState::marked(mic_words::HOST_MIC_READY, Mark::Ok))
    );
    assert_eq!(linux_controls, vec![mic_switch_on]);

    // Live Progress card for InstallVirtualMic (working -> Done -> RestartRequired -> Failed / Declined) + Remove.
    let mut hub = with(
        Page::ThisPc,
        Status {
            virtual_mic: vm(State::NotInstalled),
            ..mac_status(mac_host(Grant::Granted, Grant::Granted))
        },
    );
    assert_eq!(
        hub.act(Page::ThisPc, Act::InstallVirtualMic, "", ""),
        [Job::Ask(Request::InstallVirtualMic)]
    );
    assert!(hub.is_changing());
    let progress = hub
        .blocks(Page::ThisPc)
        .into_iter()
        .find_map(|block| match block {
            Block::Progress {
                title, note, state, ..
            } => Some((title, note, state)),
            _ => None,
        });
    assert_eq!(
        progress,
        Some((
            mic_words::HOST_MIC_INSTALLING.to_owned(),
            Some(
                words::change_note(words::Change::InstallVirtualMic, crate::words::PLATFORM)
                    .to_owned()
            ),
            Progress::Working,
        ))
    );
    // While installing, the Install button is disabled.
    assert!(!is_enabled(mic_card(&hub.blocks(Page::ThisPc)).2.first()));

    // Raw CLI/stderr failure falls back to GUI-safe sentence, never raw output.
    let follow = hub.outcome(
        Page::ThisPc,
        Outcome::Answer(
            Request::InstallVirtualMic,
            Ok(Answer::Done(Done {
                ok: false,
                lines: vec!["rdx host mic install --force failed".to_owned()],
            })),
        ),
    );
    assert!(follow.contains(&Job::Ask(Request::Status)));
    let failed_card = hub
        .blocks(Page::ThisPc)
        .into_iter()
        .find_map(|block| match block {
            Block::Progress {
                title, note, state, ..
            } => Some((title, note, state)),
            _ => None,
        });
    assert_eq!(
        failed_card,
        Some((
            mic_words::HOST_MIC_INSTALL_FAILED_TITLE.to_owned(),
            Some(mic_words::HOST_MIC_INSTALL_FAILED.to_owned()),
            Progress::Failed,
        ))
    );

    // RestartRequired success attaches restart note onto Progress::Done.
    hub.act(Page::ThisPc, Act::InstallVirtualMic, "", "");
    hub.outcome(
        Page::ThisPc,
        Outcome::Answer(
            Request::InstallVirtualMic,
            Ok(Answer::Done(Done {
                ok: true,
                lines: vec![mic_words::HOST_MIC_RESTART_NEEDED.to_owned()],
            })),
        ),
    );
    let restart_card = hub
        .blocks(Page::ThisPc)
        .into_iter()
        .find_map(|block| match block {
            Block::Progress {
                title, note, state, ..
            } => Some((title, note, state)),
            _ => None,
        });
    assert_eq!(
        restart_card,
        Some((
            mic_words::HOST_MIC_INSTALLED.to_owned(),
            Some(mic_words::HOST_MIC_RESTART_NEEDED.to_owned()),
            Progress::Done,
        ))
    );

    // Navigating away before RestartRequired completes preserves the restart note in the toast.
    hub.act(Page::ThisPc, Act::InstallVirtualMic, "", "");
    hub.outcome(
        Page::Settings,
        Outcome::Answer(
            Request::InstallVirtualMic,
            Ok(Answer::Done(Done {
                ok: true,
                lines: vec![mic_words::HOST_MIC_RESTART_NEEDED.to_owned()],
            })),
        ),
    );
    assert_eq!(
        told_of(&mut hub),
        [(
            format!(
                "{}. {}",
                mic_words::HOST_MIC_INSTALLED,
                mic_words::HOST_MIC_RESTART_NEEDED
            ),
            true
        )]
    );

    // UninstallVirtualMic RestartRequired uses the removal-specific restart note on card and toast.
    hub.act(Page::ThisPc, Act::UninstallVirtualMic, "", "");
    hub.outcome(
        Page::Settings,
        Outcome::Answer(
            Request::UninstallVirtualMic,
            Ok(Answer::Done(Done {
                ok: true,
                lines: vec![mic_words::HOST_MIC_UNINSTALL_RESTART_NEEDED.to_owned()],
            })),
        ),
    );
    assert_eq!(
        told_of(&mut hub),
        [(
            format!(
                "{}. {}",
                mic_words::HOST_MIC_UNINSTALLED,
                mic_words::HOST_MIC_UNINSTALL_RESTART_NEEDED
            ),
            true
        )]
    );

    // UninstallVirtualMic declined preserves GUI-safe declined message.
    hub.act(Page::ThisPc, Act::UninstallVirtualMic, "", "");
    hub.outcome(
        Page::ThisPc,
        Outcome::Answer(
            Request::UninstallVirtualMic,
            Ok(Answer::Done(Done {
                ok: false,
                lines: vec![mic_words::HOST_MIC_UNINSTALL_DECLINED.to_owned()],
            })),
        ),
    );
    let declined_card = hub
        .blocks(Page::ThisPc)
        .into_iter()
        .find_map(|block| match block {
            Block::Progress {
                title, note, state, ..
            } => Some((title, note, state)),
            _ => None,
        });
    assert_eq!(
        declined_card,
        Some((
            mic_words::HOST_MIC_UNINSTALL_FAILED_TITLE.to_owned(),
            Some(mic_words::HOST_MIC_UNINSTALL_DECLINED.to_owned()),
            Progress::Failed,
        ))
    );

    // HostSetting::Mic switch: unreadable fails closed off, toggling sends Setting and toasts.
    let mut unreadable_hub = with(
        Page::ThisPc,
        Status {
            host_mic: Some(setting(None)),
            ..status(HostState::NotRunning, None)
        },
    );
    let mic_switch = unreadable_hub
        .blocks(Page::ThisPc)
        .into_iter()
        .find_map(|block| match block {
            Block::Card {
                title,
                note,
                controls,
                ..
            } if title == mic_words::HOST_MIC_SETTING => Some((note, controls)),
            _ => None,
        })
        .expect("Remote microphone switch");
    assert_eq!(mic_switch.0.as_deref(), Some(words::SETTING_UNREADABLE));
    assert_eq!(
        mic_switch.1,
        vec![Control::Switch {
            act: Act::Mic(false),
            on: false,
            enabled: true,
        }]
    );
    assert_eq!(
        unreadable_hub.act(Page::ThisPc, Act::Mic(false).turned(true), "", ""),
        [Job::Ask(Request::Setting {
            setting: HostSetting::Mic,
            on: true,
        })]
    );
    let follow = unreadable_hub.outcome(
        Page::ThisPc,
        Outcome::Answer(
            Request::Setting {
                setting: HostSetting::Mic,
                on: true,
            },
            Ok(Answer::Setting {
                took: HostTook::NoHost,
            }),
        ),
    );
    assert!(follow.contains(&Job::Ask(Request::Status)));
    assert_eq!(
        told_of(&mut unreadable_hub),
        vec![(
            words::setting_told(words::Change::MicOn, Ok(words::HostTook::NoHost)),
            true
        )]
    );
}

/// When a Windows host reports neither virtual_mic nor host_mic, neither This PC nor Welcome's
/// Host step emits a Remote microphone card, Install/Remove button, or microphone switch.
#[test]
fn windows_status_without_host_mic_hides_remote_microphone_card_on_host_and_welcome() {
    use rdx_words::mic as mic_words;

    let win_no_mic = Status {
        platform: "windows".to_owned(),
        host_mic: None,
        virtual_mic: None,
        ..status(HostState::NotRunning, None)
    };
    let assert_no_host_mic = |blocks: &[Block], surface: &str| {
        let has_mic_card = blocks.iter().any(
            |block| matches!(block, Block::Card { title, .. } if title == mic_words::HOST_MIC_SETTING),
        );
        assert!(
            !has_mic_card,
            "{surface}: expected zero Remote microphone cards"
        );
        let has_mic_control = controls(blocks).iter().any(|control| {
            matches!(
                control.act(),
                Act::Mic(_) | Act::InstallVirtualMic | Act::UninstallVirtualMic
            )
        });
        assert!(
            !has_mic_control,
            "{surface}: expected zero host microphone controls"
        );
    };

    let host_hub = with(Page::ThisPc, win_no_mic.clone());
    assert_no_host_mic(&host_hub.blocks(Page::ThisPc), "ThisPc");

    let mut welcome_hub = with(Page::Welcome, win_no_mic);
    for _ in 0..3 {
        welcome_hub.act(Page::Welcome, Act::WelcomeNext, "", "");
    }
    assert_eq!(welcome_hub.step(), Step::Host);
    assert_no_host_mic(&welcome_hub.blocks(Page::Welcome), "Welcome");
}
