//! Show Who Has Access on This PC (issue #618): the hub asks the bridge for the access list as
//! data and draws it in the app's own words, never what `rdx host access` prints, and draws a
//! list only while it can be what the host does now.

use rdx_control::app_bridge::{AccessDevice, AccessGrant, AccessList, AccessRule, TailscaleUnread};

use super::*;

fn list(
    rule: AccessRule,
    devices: &[(&str, AccessGrant, Option<u64>)],
    unread: Option<TailscaleUnread>,
) -> AccessList {
    AccessList {
        rule,
        devices: devices
            .iter()
            .map(|(name, grant, refused_secs_ago)| AccessDevice {
                name: Some((*name).to_owned()),
                grant: *grant,
                refused_secs_ago: *refused_secs_ago,
            })
            .collect(),
        unread,
        refused_unreadable: false,
    }
}

/// This PC with `host` and its pairings read, so that only the access list can be out.
fn this_pc(host: HostState) -> Hub {
    let mut hub = with(Page::ThisPc, status(host, None));
    let pairings = Pairings {
        pairings: Vec::new(),
        lines: Vec::new(),
    };
    hub.outcome(
        Page::ThisPc,
        Outcome::Answer(Request::Pairings, Ok(Answer::Pairings(pairings))),
    );
    hub
}

fn answer(hub: &mut Hub, answer: Result<Answer, Fault>) -> Vec<Job> {
    hub.outcome(Page::ThisPc, Outcome::Answer(Request::AccessList, answer))
}

fn shown(hub: &mut Hub, access: AccessList) {
    assert_eq!(
        hub.act(Page::ThisPc, Act::ShowAccess, "", ""),
        [Job::Ask(Request::AccessList)]
    );
    assert!(answer(hub, Ok(Answer::AccessList(access))).is_empty());
}

/// The blocks under Who has access, its heading first, up to the next heading.
fn section(hub: &Hub) -> Vec<Block> {
    let blocks = hub.blocks(Page::ThisPc);
    let Some(at) = blocks
        .iter()
        .position(|block| matches!(block, Block::Heading(text) if text == words::WHO_HAS_ACCESS))
    else {
        return Vec::new();
    };
    let after = blocks[at + 1..]
        .iter()
        .position(|block| matches!(block, Block::Heading(_)))
        .map_or(blocks.len(), |end| at + 1 + end);
    blocks[at..after].to_vec()
}

fn retries(blocks: &[Block]) -> bool {
    controls(blocks).iter().any(|control| {
        matches!(control, Control::Button { act: Act::ShowAccess, label, enabled: true, .. } if label == words::RETRY)
    })
}

/// The section's one list of devices: its name and what each row is read as. None where the
/// section draws no list; a section that draws a device as a card of its own fails.
fn listed(blocks: &[Block]) -> Option<(String, Vec<String>)> {
    assert!(
        !blocks
            .iter()
            .any(|block| matches!(block, Block::Card { .. })),
        "{blocks:?}"
    );
    let mut lists = blocks.iter().filter_map(|block| match block {
        Block::List { name, rows } => Some((
            name.clone(),
            rows.iter().map(|row| row.spoken.clone()).collect(),
        )),
        _ => None,
    });
    let list = lists.next();
    assert!(lists.next().is_none(), "one list: {blocks:?}");
    list
}

fn lead(rule: AccessRule) -> String {
    words::access_rule_lead(rule.into()).to_owned()
}

/// The button asks the bridge for the list as data, even while a change runs, and the list
/// is drawn in the app's words: the rule, then the allowed devices, then the rest, each with
/// its state and when the host turned it away; a device with no name of its own in the app's
/// word for that. The devices are one list named as its heading, each row read as one item:
/// its name, its state, then its note (issue 708). The press's answer is told once, as a count
/// of the devices listed. Nothing on the page or in a toast is a command.
#[test]
fn show_who_has_access_draws_the_list_in_the_apps_words() {
    let mut hub = this_pc(running("vacant"));
    let _ = hub.act(Page::ThisPc, Act::StopHosting, "", "");
    assert!(hub.busy.is_some());
    let mut access = list(
        AccessRule::GrantedOnly,
        &[
            ("Den Phone", AccessGrant::NotGranted, Some(300)),
            ("Garden Tablet", AccessGrant::NotUnderstood, Some(7_300)),
            ("Office Desktop", AccessGrant::Unknown, None),
            ("Studio Laptop", AccessGrant::Granted, None),
        ],
        None,
    );
    let unnamed = AccessDevice {
        name: None,
        grant: AccessGrant::NotGranted,
        refused_secs_ago: Some(86_400),
    };
    access.devices.insert(0, unnamed);
    shown(&mut hub, access);
    assert!(hub.busy.is_some(), "a read does not end the change");
    let not_understood = format!(
        "{} · {}",
        words::ACCESS_NOT_UNDERSTOOD,
        words::access_refused(7_300)
    );
    assert_eq!(
        texts(&section(&hub)),
        [
            words::WHO_HAS_ACCESS.to_owned(),
            lead(AccessRule::GrantedOnly),
            "Studio Laptop".to_owned(),
            words::GRANTED.to_owned(),
            words::UNNAMED_DEVICE.to_owned(),
            words::access_refused(86_400),
            words::NOT_GRANTED.to_owned(),
            "Den Phone".to_owned(),
            words::access_refused(300),
            words::NOT_GRANTED.to_owned(),
            "Garden Tablet".to_owned(),
            not_understood.clone(),
            words::NOT_GRANTED.to_owned(),
            "Office Desktop".to_owned(),
            words::GRANT_UNKNOWN.to_owned(),
        ]
    );
    let unnamed = format!(
        "{}, {}, {}",
        words::UNNAMED_DEVICE,
        words::NOT_GRANTED,
        words::access_refused(86_400)
    );
    let den = format!(
        "Den Phone, {}, {}",
        words::NOT_GRANTED,
        words::access_refused(300)
    );
    let garden = format!("Garden Tablet, {}, {not_understood}", words::NOT_GRANTED);
    assert_eq!(
        listed(&section(&hub)),
        Some((
            words::WHO_HAS_ACCESS.to_owned(),
            vec![
                format!("Studio Laptop, {}", words::GRANTED),
                unnamed,
                den,
                garden,
                format!("Office Desktop, {}", words::GRANT_UNKNOWN),
            ]
        ))
    );
    let page = texts(&hub.blocks(Page::ThisPc));
    assert!(!page.iter().any(|text| text.contains("rdx ")), "{page:?}");
    assert_eq!(
        told_of(&mut hub),
        [(words::who_has_access_told(5), true)],
        "the press's answer is told"
    );
    let _ = hub.blocks(Page::ThisPc);
    assert!(told_of(&mut hub).is_empty(), "and told once");
}

/// Asked, the list waits behind the hold, then says Working, then Still loading with a Retry
/// that starts the wait again and asks nothing more while the ask is out.
#[test]
fn who_has_access_waits_then_says_still_loading_and_retry_asks_once() {
    let mut hub = this_pc(HostState::NotRunning);
    let _ = hub.act(Page::ThisPc, Act::ShowAccess, "", "");
    assert_eq!(texts(&section(&hub)), [words::WHO_HAS_ACCESS]);
    hub.set_clock(crate::hold::HOLD_MS);
    assert_eq!(
        texts(&section(&hub)),
        [words::WHO_HAS_ACCESS, words::WORKING]
    );
    assert_eq!(
        hub.wake_in(crate::hold::HOLD_MS),
        Some(STILL_MS - crate::hold::HOLD_MS)
    );
    hub.set_clock(STILL_MS);
    let still = section(&hub);
    assert_eq!(texts(&still), [words::WHO_HAS_ACCESS, words::STILL_LOADING]);
    assert!(retries(&still));
    assert!(hub.act(Page::ThisPc, Act::ShowAccess, "", "").is_empty());
    assert_eq!(texts(&section(&hub)), [words::WHO_HAS_ACCESS]);
}

/// A list with nothing allowed says so where Tailscale was read, and never says no one else
/// has access of a host that may let in more (an older one, or one not checked) or of a host
/// it did not read (isolated), nor while a device's grant is not known. Where Tailscale was
/// not read the list says why and offers Retry, and says nothing of who is allowed.
#[test]
fn an_empty_or_unread_list_says_so_and_never_narrower_than_the_host_may_be() {
    let none_allowed = [
        ("Den Phone", AccessGrant::NotGranted, Some(300)),
        ("Garden Tablet", AccessGrant::NotUnderstood, None),
    ];
    let one_unknown = [
        ("Den Phone", AccessGrant::NotGranted, Some(300)),
        ("Studio Laptop", AccessGrant::Unknown, None),
    ];
    type Empty = Option<fn(words::AccessRule) -> &'static str>;
    let (no_devices, nothing_allowed): (Empty, Empty) = (
        Some(words::access_no_devices),
        Some(words::access_none_allowed),
    );
    let cases: [(AccessRule, &[_], Empty); 9] = [
        (AccessRule::GrantedOnly, &[][..], no_devices),
        (AccessRule::Older, &[][..], no_devices),
        (AccessRule::Isolated, &[][..], no_devices),
        (AccessRule::GrantedOnly, &none_allowed[..], nothing_allowed),
        (AccessRule::Older, &none_allowed[..], nothing_allowed),
        (AccessRule::Unchecked, &none_allowed[..], nothing_allowed),
        (AccessRule::Isolated, &none_allowed[..], nothing_allowed),
        // A grant not known may be a grant: nothing is said of who has access.
        (AccessRule::GrantedOnly, &one_unknown[..], None),
        (AccessRule::NoHost, &one_unknown[..], None),
    ];
    for (rule, devices, empty) in cases {
        let mut hub = this_pc(running("vacant"));
        shown(&mut hub, list(rule, devices, None));
        let said = texts(&section(&hub));
        assert_eq!(said[1], lead(rule), "{rule:?}");
        let last = said.last().unwrap();
        match empty {
            Some(empty) => assert_eq!(last, empty(rule.into()), "{rule:?}"),
            None => assert_eq!(last, words::GRANT_UNKNOWN, "{rule:?}: {said:?}"),
        }
        let narrower = said
            .iter()
            .any(|text| text.to_lowercase().contains("no one else has access"));
        let may_let_in_more = matches!(
            rule,
            AccessRule::Older | AccessRule::Unchecked | AccessRule::Isolated
        );
        let says_no_one = empty.is_some() && !may_let_in_more;
        assert_eq!(narrower, says_no_one, "{rule:?}: {said:?}");
    }
    let mut hub = this_pc(HostState::NotRunning);
    let mut unread = list(
        AccessRule::NoHost,
        &[("Den Phone", AccessGrant::Unknown, Some(300))],
        Some(TailscaleUnread::NoAnswer),
    );
    unread.refused_unreadable = true;
    shown(&mut hub, unread);
    assert!(
        told_of(&mut hub).is_empty(),
        "a list Tailscale did not read tells no count"
    );
    let blocks = section(&hub);
    assert_eq!(
        texts(&blocks),
        [
            words::WHO_HAS_ACCESS.to_owned(),
            lead(AccessRule::NoHost),
            "Den Phone".to_owned(),
            words::access_refused(300),
            words::GRANT_UNKNOWN.to_owned(),
            words::access_unread(words::TailscaleUnread::NoAnswer).to_owned(),
            words::ACCESS_REFUSED_UNREADABLE.to_owned(),
        ]
    );
    assert!(retries(&blocks));
}

/// An ask that failed says so in the app's words over the fault's own sentence, with a Retry
/// that asks again; it neither ends a change under way nor makes a toast.
#[test]
fn a_failed_ask_says_so_and_retry_asks_again() {
    let mut hub = this_pc(running("vacant"));
    let _ = hub.act(Page::ThisPc, Act::StopHosting, "", "");
    for (failed, sentence) in [
        (
            Err(Fault::Failed),
            rdx_words::app_bridge::CLI_FAILED.to_owned(),
        ),
        (
            Ok(Answer::Refused {
                sentence: "Not on this computer.".to_owned(),
            }),
            "Not on this computer.".to_owned(),
        ),
        (
            Ok(Answer::Done(Done {
                ok: true,
                lines: vec!["rdx host access snippet <device>".to_owned()],
            })),
            Fault::Failed.sentence(),
        ),
    ] {
        assert_eq!(
            hub.act(Page::ThisPc, Act::ShowAccess, "", ""),
            [Job::Ask(Request::AccessList)]
        );
        assert!(answer(&mut hub, failed).is_empty());
        let blocks = section(&hub);
        assert_eq!(
            blocks[1],
            Block::Paragraph {
                text: format!("{}\n{sentence}", words::ACCESS_FAILED),
                tone: Tone::Failure,
            }
        );
        assert!(retries(&blocks));
        assert!(hub.busy.is_some());
        assert!(told_of(&mut hub).is_empty());
    }
}

/// After any answer to a hosting change, a shown list is asked again: the host may have
/// changed, also where the change was refused. The status is read again with it.
#[test]
fn a_shown_list_is_asked_again_after_a_hosting_change() {
    let mut hub = this_pc(running("vacant"));
    shown(&mut hub, list(AccessRule::GrantedOnly, &[], None));
    let stop = Request::Host {
        action: HostAction::Stop,
    };
    let _ = hub.act(Page::ThisPc, Act::StopHosting, "", "");
    let refused = Answer::Refused {
        sentence: "No.".to_owned(),
    };
    let jobs = hub.outcome(Page::ThisPc, Outcome::Answer(stop, Ok(refused)));
    assert!(jobs.contains(&Job::Ask(Request::AccessList)), "{jobs:?}");
    assert!(jobs.contains(&Job::Ask(Request::Status)), "{jobs:?}");
    assert_eq!(texts(&section(&hub)), [words::WHO_HAS_ACCESS]);
}

fn status_landed(hub: &mut Hub, host: HostState) -> Vec<Job> {
    let full = Ok(Answer::Status(Box::new(status(host, None))));
    hub.outcome(Page::ThisPc, Outcome::Answer(Request::Status, full))
}

fn watched(hub: &mut Hub, host: HostState) -> Vec<Job> {
    let quick = Box::new(quick(host));
    hub.outcome(
        Page::ThisPc,
        Outcome::Watched {
            sign_in_startup: SignInStartup::Off,
            quick,
        },
    )
}

/// The list is asked again when a status lands whose hosting differs from the last status's
/// (a host started or stopped outside the app), whatever the list is doing then: one shown is
/// asked again, and the answer of one being asked is not drawn and the list is asked once
/// more. A status that says the same, or nothing of hosting, asks nothing, also while it
/// disagrees with the list's own rule, which another read gave: the list is not asked again
/// and again.
#[test]
fn the_list_is_asked_again_only_when_the_statuss_hosting_changes() {
    let mut hub = this_pc(running("vacant"));
    // The list's rule says no host ran, the statuses that a host runs: they keep disagreeing.
    shown(&mut hub, list(AccessRule::NoHost, &[], None));
    assert_eq!(told_of(&mut hub), [(words::who_has_access_told(0), true)]);
    let quick_read = Request::QuickStatus {
        sign_in_startup: SignInStartup::Off,
    };
    let quick_answer = Ok(Answer::QuickStatus(Box::new(quick(running("in_use")))));
    let jobs = hub.outcome(Page::ThisPc, Outcome::Answer(quick_read, quick_answer));
    assert!(jobs.is_empty(), "{jobs:?}");
    for host in [
        running("vacant"),
        HostState::Unreadable,
        HostState::Isolated,
        running("vacant"),
    ] {
        let jobs = status_landed(&mut hub, host);
        assert!(!jobs.contains(&Job::Ask(Request::AccessList)), "{jobs:?}");
        assert!(watched(&mut hub, running("vacant")).is_empty());
    }
    assert_eq!(texts(&section(&hub))[1], lead(AccessRule::NoHost));
    // The host stopped: the shown list is asked again.
    let jobs = status_landed(&mut hub, HostState::NotRunning);
    assert_eq!(jobs, [Job::Ask(Request::AccessList)]);
    // It started again while that ask is out: its answer is not drawn, and the list is asked
    // once more.
    assert!(
        watched(&mut hub, running("vacant")).is_empty(),
        "one ask at a time"
    );
    let before = list(AccessRule::NoHost, &[], None);
    assert_eq!(
        answer(&mut hub, Ok(Answer::AccessList(before))),
        [Job::Ask(Request::AccessList)]
    );
    assert_eq!(texts(&section(&hub)), [words::WHO_HAS_ACCESS]);
    let after = list(AccessRule::GrantedOnly, &[], None);
    assert!(answer(&mut hub, Ok(Answer::AccessList(after))).is_empty());
    assert_eq!(texts(&section(&hub))[1], lead(AccessRule::GrantedOnly));
    assert!(
        told_of(&mut hub).is_empty(),
        "an ask the hub made by itself tells nothing"
    );
}

/// The answer to an ask made before a hosting change ended is not drawn: the list is asked
/// once more as that answer lands, and only the answer to that ask is drawn, which is told as
/// the answer to the press that started the ask.
#[test]
fn an_answer_to_an_ask_made_before_a_host_change_is_not_drawn() {
    let mut hub = this_pc(running("vacant"));
    let _ = hub.act(Page::ThisPc, Act::ShowAccess, "", "");
    let _ = hub.act(Page::ThisPc, Act::StopHosting, "", "");
    let stop = Request::Host {
        action: HostAction::Stop,
    };
    let done = Ok(Answer::Hosting { fault: None });
    let jobs = hub.outcome(Page::ThisPc, Outcome::Answer(stop, done));
    assert!(
        !jobs.contains(&Job::Ask(Request::AccessList)),
        "one ask at a time"
    );
    let before = list(
        AccessRule::GrantedOnly,
        &[("Den Phone", AccessGrant::Granted, None)],
        None,
    );
    assert_eq!(
        answer(&mut hub, Ok(Answer::AccessList(before))),
        [Job::Ask(Request::AccessList)]
    );
    assert_eq!(texts(&section(&hub)), [words::WHO_HAS_ACCESS]);
    assert!(
        told_of(&mut hub).is_empty(),
        "an answer not drawn is not told"
    );
    assert!(answer(
        &mut hub,
        Ok(Answer::AccessList(list(AccessRule::NoHost, &[], None)))
    )
    .is_empty());
    assert_eq!(texts(&section(&hub))[1], lead(AccessRule::NoHost));
    assert_eq!(told_of(&mut hub), [(words::who_has_access_told(0), true)]);
}

/// A page shown again never shows an old list, nor the answer to an ask made before it was
/// shown; Refresh keeps the list's place and asks it again.
#[test]
fn the_list_goes_when_the_page_opens_and_refresh_asks_it_again() {
    let mut hub = this_pc(running("vacant"));
    shown(&mut hub, list(AccessRule::GrantedOnly, &[], None));
    let _ = told_of(&mut hub);
    let jobs = hub.act(Page::ThisPc, Act::Refresh, "", "");
    assert!(jobs.contains(&Job::Ask(Request::AccessList)), "{jobs:?}");
    assert_eq!(texts(&section(&hub)), [words::WHO_HAS_ACCESS]);
    assert!(answer(
        &mut hub,
        Ok(Answer::AccessList(list(AccessRule::GrantedOnly, &[], None)))
    )
    .is_empty());
    assert_eq!(texts(&section(&hub))[1], lead(AccessRule::GrantedOnly));
    assert!(told_of(&mut hub).is_empty(), "Refresh's ask tells nothing");
    let _ = hub.opened(Page::ThisPc);
    assert!(section(&hub).is_empty());
    let _ = hub.act(Page::ThisPc, Act::ShowAccess, "", "");
    let _ = hub.opened(Page::Devices);
    let _ = hub.opened(Page::ThisPc);
    assert!(answer(
        &mut hub,
        Ok(Answer::AccessList(list(AccessRule::GrantedOnly, &[], None)))
    )
    .is_empty());
    assert!(
        section(&hub).is_empty(),
        "the answer of an ask before the page opened"
    );
    assert!(told_of(&mut hub).is_empty(), "nor is it told");
}

#[test]
fn welcome_tailscale_step_guides_missing_grant_and_flips_ready_when_granted() {
    let mut ready_status = status(HostState::NotRunning, None);
    ready_status.tailscale.found = true;
    ready_status.tailscale.running = true;
    ready_status.tailscale.lines = Vec::new();
    let mut hub = with(Page::Welcome, ready_status.clone());
    hub.act(Page::Welcome, Act::WelcomeNext, "", "");
    hub.act(Page::Welcome, Act::WelcomeNext, "", "");
    assert_eq!(hub.step(), Step::Tailscale);

    assert!(hub.set_tailscale_health(TailscaleHealthInfo {
        found: true,
        running: true,
        causes: Vec::new(),
        shields_up: Some(false),
        route_all: Some(false),
        exit_node_active: false,
        peer_count: Some(2),
        granted_peer_count: Some(0),
        delegated_opt_in: false,
        lines: Vec::new(),
    }));
    let missing_blocks = hub.blocks(Page::Welcome);
    let missing_texts = texts(&missing_blocks);
    assert!(missing_texts
        .iter()
        .any(|t| t == rdx_words::interface::TAILSCALE_GRANTS_MISSING));
    let missing_controls = controls(&missing_blocks);
    assert!(missing_controls.iter().any(|c| matches!(
        c,
        Control::Button {
            act: Act::CopyAccessSnippet,
            label,
            ..
        } if label == rdx_words::interface::COPY_JSON_GRANT
    )));
    assert!(missing_controls.iter().any(|c| matches!(
        c,
        Control::Button {
            act: Act::OpenTailscaleAcls,
            label,
            ..
        } if label == rdx_words::interface::OPEN_TAILSCALE_ACLS
    )));
    assert_eq!(
        hub.act(Page::Welcome, Act::OpenTailscaleAcls, "", ""),
        [Job::Open(rdx_words::TAILSCALE_ACLS_URL)]
    );

    assert!(hub.set_tailscale_health(TailscaleHealthInfo {
        found: true,
        running: true,
        causes: Vec::new(),
        shields_up: Some(false),
        route_all: Some(false),
        exit_node_active: false,
        peer_count: Some(2),
        granted_peer_count: Some(1),
        delegated_opt_in: false,
        lines: Vec::new(),
    }));
    let ready_blocks = hub.blocks(Page::Welcome);
    let ready_texts = texts(&ready_blocks);
    assert!(ready_texts.contains(&words::STEP_TAILSCALE_READY.to_owned()));
    assert!(!ready_texts
        .iter()
        .any(|t| t == rdx_words::interface::TAILSCALE_GRANTS_MISSING));
}

#[test]
fn welcome_tailscale_step_surfaces_tagged_shared_key_expired_and_shields_up() {
    let mut running_status = status(HostState::NotRunning, None);
    running_status.tailscale.found = true;
    running_status.tailscale.running = true;
    running_status.tailscale.lines = Vec::new();
    let mut hub = with(Page::Welcome, running_status);
    hub.act(Page::Welcome, Act::WelcomeNext, "", "");
    hub.act(Page::Welcome, Act::WelcomeNext, "", "");
    assert_eq!(hub.step(), Step::Tailscale);

    for (cause, expected) in [
        (
            TailscaleCause::Tagged,
            rdx_words::interface::JOIN_TAILSCALE_TAGGED,
        ),
        (
            TailscaleCause::Shared,
            rdx_words::interface::JOIN_TAILSCALE_SHARED,
        ),
        (
            TailscaleCause::KeyExpired,
            rdx_words::interface::JOIN_TAILSCALE_KEY_EXPIRED,
        ),
        (
            TailscaleCause::SignedOut,
            rdx_words::interface::JOIN_TAILSCALE_SIGNED_OUT,
        ),
        (
            TailscaleCause::WaitingForApproval,
            rdx_words::interface::JOIN_TAILSCALE_WAITING_APPROVAL,
        ),
    ] {
        hub.set_tailscale_health(TailscaleHealthInfo {
            found: true,
            running: true,
            causes: vec![cause],
            shields_up: Some(false),
            ..TailscaleHealthInfo::default()
        });
        let shown_texts = texts(&hub.blocks(Page::Welcome));
        assert!(
            shown_texts.iter().any(|t| t == expected),
            "missing {cause:?}: {shown_texts:?}"
        );
    }

    hub.set_tailscale_health(TailscaleHealthInfo {
        found: true,
        running: true,
        causes: Vec::new(),
        shields_up: Some(true),
        ..TailscaleHealthInfo::default()
    });
    let shields_texts = texts(&hub.blocks(Page::Welcome));
    assert!(shields_texts
        .iter()
        .any(|t| t == rdx_words::TAILSCALE_SHIELDS_UP));
}

#[test]
fn this_pc_access_rows_offer_per_device_grant_copy_and_admin_console_link() {
    let mut hub = this_pc(running("vacant"));
    let page_controls = controls(&hub.blocks(Page::ThisPc));
    assert!(page_controls.iter().any(|c| matches!(
        c,
        Control::Button {
            act: Act::OpenTailscaleAcls,
            label,
            enabled: true,
            ..
        } if label == rdx_words::interface::OPEN_TAILSCALE_ACLS
    )));
    assert_eq!(
        hub.act(Page::ThisPc, Act::OpenTailscaleAcls, "", ""),
        [Job::Open(rdx_words::TAILSCALE_ACLS_URL)]
    );

    shown(
        &mut hub,
        list(
            AccessRule::GrantedOnly,
            &[
                ("Den Phone", AccessGrant::NotGranted, None),
                ("studio-mbp (Studio)", AccessGrant::Granted, None),
            ],
            None,
        ),
    );
    let access_controls = controls(&section(&hub));
    assert!(access_controls.iter().any(|c| matches!(
        c,
        Control::Button {
            act: Act::CopyDeviceAccessSnippet(device),
            label,
            enabled: true,
            ..
        } if device == "Den Phone" && label == "Copy Device Grant"
    )));
    assert!(access_controls.iter().any(|c| matches!(
        c,
        Control::Button {
            act: Act::CopyDeviceAccessSnippet(device),
            label,
            enabled: true,
            ..
        } if device == "studio-mbp" && label == "Copy Device Grant"
    )));

    let request = Request::AccessSnippet {
        devices: vec!["studio-mbp".to_owned()],
        all: false,
    };
    assert_eq!(
        hub.act(
            Page::ThisPc,
            Act::CopyDeviceAccessSnippet("studio-mbp".to_owned()),
            "",
            ""
        ),
        [Job::Ask(request.clone())]
    );
    let json_lines = vec![
        "{".to_owned(),
        "  \"grants\": [{\"src\": [\"studio-mbp\"], \"dst\": [\"autogroup:self\"], \"app\": {\"getrdx.io/cap/rdx\": [{}]}}]".to_owned(),
        "}".to_owned(),
    ];
    let follow = hub.outcome(
        Page::ThisPc,
        Outcome::Answer(
            request,
            Ok(Answer::Done(Done {
                ok: true,
                lines: json_lines.clone(),
            })),
        ),
    );
    assert_eq!(follow[0], Job::Copy(Zeroizing::new(json_lines.join("\n"))));
}
