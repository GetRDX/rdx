//! The host's displays against a host end in process (the display-switch design, section 10,
//! the core's rows): what a host with and without `displays` is sent, when DISPLAY_READY goes
//! out, that no input goes out while a switch is under way, how fast choices go out, what a
//! state this viewer cannot read does, and the display a session starts on.
//!
//! The host's states go out before the new picture's first frame (`host`), so a viewer that
//! answers a state rather than a shown frame is caught.

use super::host::{a_display, Command, Host, HostOptions};
use super::{pair, wait_for, Root, Shell, Viewer, DECODES_HIDDEN, DECODES_ONLY};
use crate::facade::*;
use rdx_input::displays::{
    encode_state, is_at_or_after, PictureReason, SelectResult, State, ENTRY_LEN, STATE_HEADER_LEN,
};
use rdx_input::{Action, Message, Packet};
use rdx_session::FEATURE_DISPLAYS;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A host of this step: it honours `displays` beside what every host honours, with the
/// displays `change` leaves it.
fn display_host(change: impl FnOnce(&mut HostOptions)) -> Host {
    let mut options = HostOptions::default();
    options.features.push(FEATURE_DISPLAYS);
    change(&mut options);
    Host::start(options)
}

/// Joins `host` from a store paired with it, with `options`.
fn join(host: &Host, options: StartOptions) -> Viewer {
    let root = Root::new("viewer");
    pair(&root, host.route);
    let shell = Shell {
        root: root.0.to_str().unwrap().to_owned(),
        lines: Arc::default(),
        has_interface: AtomicBool::new(true),
        observation: None,
        clipboard: None,
        settings: None,
        is_metered: AtomicBool::new(false),
    };
    Viewer::start_with(root, host, shell, options, |_| {})
}

/// Joins `host` and waits for its first list, showing display 1.
fn presenting(host: &Host) -> Viewer {
    let viewer = join(host, StartOptions::default());
    viewer.seen.wait_for_state(SessionState::Presenting);
    wait_for("the host's list", || {
        viewer.session.displays().current == Some(1)
    });
    viewer
}

fn is_input(packet: &[u8]) -> bool {
    Packet::decode(packet).is_ok_and(|packet| matches!(packet.message(), Message::Input(_)))
}

/// When the host took each input packet of the viewer's.
fn inputs(host: &Host) -> Vec<Instant> {
    let packets = host.seen.packets().into_iter();
    packets
        .filter(|(_, packet)| is_input(packet))
        .map(|(at, _)| at)
        .collect()
}

/// The row the pointer moves along while a switch is under way, and at no other time.
const SWITCH_ROW: u16 = 2001;

/// When the host took each move of the viewer's to a point of `row`, and the point's `x`.
fn moves_along(host: &Host, row: u16) -> Vec<(Instant, u16)> {
    let along = |packet: &[u8]| {
        let packet = Packet::decode(packet).ok()?;
        match packet.message() {
            Message::Input(Action::Move(point)) if point.y == row => Some(point.x),
            _ => None,
        }
    };
    let packets = host.seen.packets().into_iter();
    packets
        .filter_map(|(at, packet)| Some((at, along(&packet)?)))
        .collect()
}

/// Moves the pointer until the host takes an input packet after `since`.
fn control_after(viewer: &Viewer, host: &Host, since: Instant, what: &str) {
    let mut step = 0u16;
    wait_for(what, || {
        step = step.wrapping_add(1);
        viewer.session.pointer(1000 + step % 512, 2000);
        inputs(host).iter().any(|at| *at > since)
    });
}

/// The ends of switches the shell was told of. A binding's trait has no display callbacks, so
/// under `bindings` there are none.
fn switches(viewer: &Viewer) -> Vec<DisplaySwitch> {
    viewer.seen.switches.lock().unwrap().clone()
}

/// Whether a display's log line holds nothing but fixed words and numbers.
fn is_plain(line: &str) -> bool {
    let allowed = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || " :_,/".contains(c);
    line.chars().all(allowed)
}

/// "Core: list, select, ready": the list arrives, a choice goes out once, nothing of the
/// person's input goes out from the choice until the new display was shown, DISPLAY_READY
/// follows a shown frame of the new picture and not the state that announced it, and input
/// goes on after it. A choice of the display shown or of one the host does not list sends
/// nothing.
#[test]
fn a_switch_holds_input_until_the_new_display_is_shown_and_ready_follows_its_frame() {
    let host = display_host(|_| {});
    let viewer = presenting(&host);
    let list = viewer.session.displays();
    assert_eq!(list.availability, DisplayAvailability::Available);
    let ids: Vec<_> = list.displays.iter().map(|display| display.id).collect();
    assert_eq!(ids, [1, 2]);
    assert!(!list.switching);
    control_after(&viewer, &host, Instant::now(), "control before the switch");

    assert_eq!(viewer.session.select_display(1), Ok(()), "shown already");
    assert_eq!(
        viewer.session.select_display(9),
        Err(DisplayError::UnknownDisplay)
    );
    viewer.session.select_display(2).unwrap();
    assert!(viewer.session.displays().switching);
    // The person goes on moving the pointer through the switch, along a row of its own, each
    // move at a point of its own.
    let mut step = 0u16;
    wait_for("the switch", || {
        step += 1;
        viewer.session.pointer(step, SWITCH_ROW);
        let list = viewer.session.displays();
        list.current == Some(2) && !list.switching
    });
    wait_for("DISPLAY_READY", || !host.seen.display_readies().is_empty());
    let (ready_at, ready) = host.seen.display_readies()[0];
    control_after(&viewer, &host, ready_at, "control after the switch");

    let states = host.seen.display_states();
    let (_, switched) = states
        .iter()
        .find(|(_, state)| state.reason == PictureReason::Requested)
        .unwrap();
    assert_eq!(ready.picture_gen, switched.picture_gen);
    let first_shown = || {
        let shown = viewer.presenter.shown.lock().unwrap();
        shown
            .iter()
            .find(|(_, layout_gen)| is_at_or_after(*layout_gen, switched.layout_gen))
            .map(|(at, _)| *at)
    };
    wait_for("a frame of the new picture", || first_shown().is_some());
    let first_shown = first_shown().unwrap();
    assert!(
        first_shown <= ready_at,
        "DISPLAY_READY arrived before a frame of the new picture was shown"
    );
    // A move made before the choice may still be on its way, however long: what the host
    // took of the switch is told by its row, not by when it arrived. The move that found the
    // switch over is the exception: input is let go before the loop above reads the list, so
    // that move may have left, and the host may stamp it before the READY sent just after.
    let during = moves_along(&host, SWITCH_ROW)
        .into_iter()
        .filter(|(at, x)| *at < ready_at && *x != step)
        .count();
    assert_eq!(during, 0, "input packets reached the host while switching");
    let selects: Vec<_> = host.seen.display_selects();
    let chosen: Vec<_> = selects.iter().map(|(_, select)| select.display).collect();
    assert_eq!(chosen, [2], "one choice, and none of the display shown");
    if cfg!(not(feature = "bindings")) {
        let reasons: Vec<_> = switches(&viewer)
            .iter()
            .map(|switch| (switch.display, switch.reason, switch.refused))
            .collect();
        assert_eq!(
            reasons,
            [
                (Some(1), DisplayReason::Start, None),
                (Some(2), DisplayReason::Requested, None)
            ]
        );
        let lists = viewer.seen.displays.lock().unwrap().clone();
        assert!(lists.iter().any(|list| list.switching));
        assert_eq!(lists.last(), Some(&viewer.session.displays()));
    }
    assert_eq!(viewer.session.told(), None);
    let lines: Vec<_> = viewer
        .lines()
        .into_iter()
        .filter(|line| line.contains("display"))
        .collect();
    assert!(!lines.is_empty(), "the log says nothing of the switch");
    for line in lines {
        assert!(is_plain(&line), "{line}");
    }
}

/// "Core: list, select, ready": a host that did not answer `displays` is asked for nothing,
/// and a session started for another of its displays says why it shows the main one.
#[test]
fn a_host_without_the_feature_is_asked_for_no_display() {
    let host = Host::start(HostOptions::default());
    let options = StartOptions {
        display: Some(2),
        ..StartOptions::default()
    };
    let viewer = join(&host, options);
    viewer.seen.wait_for_state(SessionState::Presenting);
    wait_for("the answer", || {
        viewer.session.displays().availability == DisplayAvailability::HostUnsupported
    });
    assert_eq!(
        viewer.session.select_display(2),
        Err(DisplayError::HostUnsupported)
    );
    if cfg!(not(feature = "bindings")) {
        wait_for("the list given to the shell", || {
            let given = viewer.seen.displays.lock().unwrap();
            let last = given.last().map(|list| list.availability);
            last == Some(DisplayAvailability::HostUnsupported)
        });
    }
    assert_eq!(
        viewer.session.told().as_deref(),
        Some("That computer does not offer a choice of displays. Showing its main display.")
    );
    control_after(&viewer, &host, Instant::now(), "control");
    assert!(host.seen.display_selects().is_empty());
    assert_eq!(viewer.session.state(), SessionState::Presenting);
}

/// "Core: list, select, ready": a DISPLAY_STATE this viewer cannot read is the host breaking
/// the protocol.
#[test]
fn a_display_state_the_viewer_cannot_read_fails_the_session() {
    let host = display_host(|_| {});
    let viewer = join(&host, StartOptions::default());
    viewer.seen.wait_for_state(SessionState::Presenting);
    let state = State {
        is_input_held: false,
        has_more_displays: false,
        list_rev: 9,
        picture_gen: 1,
        layout_gen: 1,
        select_serial: 0,
        select_result: SelectResult::Applied,
        reason: PictureReason::SessionStart,
        current_display: 1,
        displays: vec![a_display(1, 0, 1512), a_display(2, 1512, 1280)],
    };
    let mut twice = encode_state(&state).unwrap();
    // The second entry takes the first one's id.
    twice[STATE_HEADER_LEN + ENTRY_LEN] = 1;
    host.send(Command::Control(twice));
    viewer.seen.wait_for_state(SessionState::Failed {
        reason: FailReason::Protocol,
    });
}

/// "Core: sender rate": a hundred choices in a second go out at most every 250 ms, and the
/// last of them always does. The bound is on the viewer's own sends, which arrive no closer
/// together than they went: N selects span at least N - 1 intervals.
#[test]
fn a_hundred_choices_in_a_second_go_out_as_few_selects_and_the_last_one_arrives() {
    let host = display_host(|options| {
        options.answers_selects = false;
        options.displays.push(a_display(3, 2792, 1280));
    });
    let viewer = presenting(&host);
    let started = Instant::now();
    for step in 0..100u8 {
        viewer.session.select_display(2 + step % 2).unwrap();
        std::thread::sleep(Duration::from_millis(10));
    }
    wait_for("the last choice", || {
        let selects = host.seen.display_selects();
        selects
            .last()
            .is_some_and(|(_, select)| select.serial == 100)
    });
    let selects = host.seen.display_selects();
    let (arrived_at, last) = *selects.last().unwrap();
    assert_eq!(last.display, 3);
    let span = arrived_at.duration_since(started).as_millis();
    let allowed = span / 250 + 1;
    assert!(
        (selects.len() as u128) <= allowed,
        "{} selects in {span} ms",
        selects.len()
    );
}

/// The shown display is unplugged: the host falls back to its main display, the session
/// stays and says so, and input goes on once the main display was shown.
#[test]
fn an_unplugged_display_falls_back_to_the_main_one_and_the_session_says_so() {
    let host = display_host(|_| {});
    let viewer = presenting(&host);
    viewer.session.select_display(2).unwrap();
    wait_for("the switch", || {
        let list = viewer.session.displays();
        list.current == Some(2) && !list.switching
    });
    host.send(Command::RemoveDisplay(2));
    wait_for("the fallback", || {
        let list = viewer.session.displays();
        list.current == Some(1) && !list.switching && list.displays.len() == 1
    });
    assert_eq!(
        viewer.session.told().as_deref(),
        Some("The host's display was disconnected. Showing its main display.")
    );
    wait_for("DISPLAY_READY of the fallback", || {
        host.seen.display_readies().len() == 2
    });
    let ready_at = host.seen.display_readies()[1].0;
    control_after(&viewer, &host, ready_at, "control after the fallback");
    assert_eq!(viewer.session.state(), SessionState::Presenting);
    if cfg!(not(feature = "bindings")) {
        let last = switches(&viewer).last().copied();
        let removed = DisplaySwitch {
            display: Some(1),
            reason: DisplayReason::DisplayRemoved,
            refused: None,
        };
        assert_eq!(last, Some(removed));
    }
}

/// `StartOptions::display`: the n-th display of the host's first list is asked for as soon
/// as that list arrives.
#[test]
fn a_session_started_for_a_display_asks_for_it_with_the_first_list() {
    let host = display_host(|_| {});
    let options = StartOptions {
        display: Some(2),
        ..StartOptions::default()
    };
    let viewer = join(&host, options);
    wait_for("the display asked for", || {
        let list = viewer.session.displays();
        list.current == Some(2) && !list.switching
    });
    let chosen: Vec<_> = host
        .seen
        .display_selects()
        .iter()
        .map(|(_, select)| select.display)
        .collect();
    assert_eq!(chosen, [2]);
    assert_eq!(viewer.session.told(), None);
}

/// `StartOptions::display` beyond the host's first list: the main display stays, and the
/// session says why.
#[test]
fn a_session_started_for_a_display_the_host_lacks_shows_the_main_one_and_says_so() {
    let host = display_host(|_| {});
    let options = StartOptions {
        display: Some(3),
        ..StartOptions::default()
    };
    let viewer = join(&host, options);
    viewer.seen.wait_for_state(SessionState::Presenting);
    wait_for("the sentence", || viewer.session.told().is_some());
    assert_eq!(
        viewer.session.told().as_deref(),
        Some("That computer has 2 displays. Showing display 1.")
    );
    assert_eq!(viewer.session.displays().current, Some(1));
    assert!(host.seen.display_selects().is_empty());
}

/// The host has no display to show: a picture of none has no frame to wait for, so no
/// DISPLAY_READY goes out for it, the host goes on holding input, and the session says why.
#[test]
fn a_host_with_no_display_to_show_is_sent_no_ready_and_input_stays_paused() {
    let host = display_host(|options| options.displays.truncate(1));
    let viewer = presenting(&host);
    control_after(&viewer, &host, Instant::now(), "control before");
    host.send(Command::RemoveDisplay(1));
    wait_for("the picture of no display", || {
        let list = viewer.session.displays();
        list.current.is_none() && list.displays.is_empty() && !list.switching
    });
    assert_eq!(
        viewer.session.told().as_deref(),
        Some("The host has no display to show.")
    );
    // A DISPLAY_READY would have gone out with the switch's end, ahead of this viewport.
    let viewports = host.seen.viewports().len();
    viewer.session.viewport(1000, 600);
    wait_for("the viewport", || host.seen.viewports().len() > viewports);
    assert!(
        host.seen.display_readies().is_empty(),
        "DISPLAY_READY for a picture of no display"
    );
    assert_eq!(viewer.seen.input().last(), Some(&InputState::Paused));
    assert_eq!(viewer.session.state(), SessionState::Presenting);
    if cfg!(not(feature = "bindings")) {
        let none = DisplaySwitch {
            display: None,
            reason: DisplayReason::DisplayRemoved,
            refused: None,
        };
        assert_eq!(switches(&viewer).last().copied(), Some(none));
    }
}

/// A choice the host never answers is given up 3 s after it was made, as a display the host
/// could not show: the switch ends and the session stays.
#[test]
fn a_choice_the_host_never_answers_is_given_up_after_three_seconds() {
    let host = display_host(|options| options.answers_selects = false);
    let viewer = presenting(&host);
    let asked = Instant::now();
    viewer.session.select_display(2).unwrap();
    wait_for("the choice given up", || {
        !viewer.session.displays().switching
    });
    assert!(asked.elapsed() >= Duration::from_secs(3), "given up early");
    assert_eq!(viewer.session.displays().current, Some(1));
    assert_eq!(
        viewer.session.told().as_deref(),
        Some("The host could not show that display.")
    );
    assert_eq!(viewer.session.state(), SessionState::Presenting);
    assert_eq!(host.seen.display_selects().len(), 1);
    if cfg!(not(feature = "bindings")) {
        let given_up = DisplaySwitch {
            display: Some(1),
            reason: DisplayReason::Start,
            refused: Some(DisplayRefusal::CaptureFailed),
        };
        assert_eq!(switches(&viewer).last().copied(), Some(given_up));
    }
}

/// Switches to display 2 under a presenter of `behaviour`, and waits for the switch's end:
/// when DISPLAY_READY reached the host, and when the presenter first decoded a frame of the
/// new picture.
fn switch_under(behaviour: u32) -> (Instant, Instant) {
    let host = display_host(|_| {});
    let viewer = presenting(&host);
    viewer
        .presenter
        .behaviour
        .store(behaviour, Ordering::Release);
    viewer.session.select_display(2).unwrap();
    wait_for("DISPLAY_READY", || !host.seen.display_readies().is_empty());
    wait_for("the switch's end", || !viewer.session.displays().switching);
    let (ready_at, _) = host.seen.display_readies()[0];
    let states = host.seen.display_states();
    let (_, switched) = states
        .iter()
        .find(|(_, state)| state.reason == PictureReason::Requested)
        .unwrap();
    let decoded = viewer.presenter.decoded.lock().unwrap();
    let first_decoded = decoded
        .iter()
        .find(|(_, layout_gen)| is_at_or_after(*layout_gen, switched.layout_gen))
        .map(|(at, _)| *at)
        .unwrap();
    (ready_at, first_decoded)
}

/// A presenter that reports frames decoded and never presented: a frame of the new picture
/// counts as shown 50 ms after its decode, not before.
#[test]
fn a_frame_only_decoded_counts_as_shown_fifty_ms_after_its_decode() {
    let (ready_at, decoded_at) = switch_under(DECODES_ONLY);
    assert!(
        ready_at >= decoded_at + Duration::from_millis(50),
        "DISPLAY_READY {:?} after the decode",
        ready_at.duration_since(decoded_at)
    );
}

/// A presenter whose layer is hidden shows nothing: a frame of the new picture decoded then
/// counts as shown at its decode, and the switch ends.
#[test]
fn a_frame_decoded_while_hidden_counts_as_shown_and_ends_the_switch() {
    let (ready_at, decoded_at) = switch_under(DECODES_HIDDEN);
    assert!(ready_at >= decoded_at);
}

/// A session that joins its host again after a lost connection asks the new connection for
/// the display it showed, from that connection's own first list, and takes nothing of the
/// lost connection's for a refusal: no switch after the loss is refused.
#[test]
fn a_session_that_joins_again_after_a_loss_asks_for_the_display_it_showed() {
    let host = display_host(|_| {});
    let root = Root::new("viewer");
    pair(&root, host.route);
    let settings = Root::new("settings");
    rdx_devices::settings::save(&settings.0, &Default::default()).unwrap();
    let shell = Shell {
        root: root.0.to_str().unwrap().to_owned(),
        lines: Arc::default(),
        has_interface: AtomicBool::new(true),
        observation: None,
        clipboard: None,
        settings: Some(settings.0.to_str().unwrap().to_owned()),
        is_metered: AtomicBool::new(false),
    };
    let viewer = Viewer::start_with(root, &host, shell, StartOptions::default(), |_| {});
    viewer.seen.wait_for_state(SessionState::Presenting);
    wait_for("the host's list", || {
        viewer.session.displays().current == Some(1)
    });
    viewer.session.select_display(2).unwrap();
    wait_for("the switch", || {
        let list = viewer.session.displays();
        list.current == Some(2) && !list.switching
    });
    let switches_before = switches(&viewer).len();
    let lost_at = Instant::now();
    host.send(Command::LoseConnection);
    wait_for("display 2 asked for again", || {
        let selects = host.seen.display_selects();
        selects
            .iter()
            .any(|(at, select)| *at > lost_at && select.display == 2)
    });
    wait_for("display 2 shown again", || {
        let list = viewer.session.displays();
        viewer.session.state() == SessionState::Presenting
            && list.current == Some(2)
            && !list.switching
    });
    let switches = switches(&viewer)[switches_before..].to_vec();
    assert!(
        switches.iter().all(|switch| switch.refused.is_none()),
        "{switches:?}"
    );
    assert_eq!(viewer.session.told(), None);
}
