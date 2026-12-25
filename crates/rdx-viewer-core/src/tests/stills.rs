//! Stills through the facade against the host end in process (`ViewerSession::still_for`). The
//! host's side is the session crate's `StillHost` with PNGs of its display list
//! (`host::still_of`); nothing stands in for the core.

use super::host::{still_of, Command, Host, HostOptions, Stills};
use super::{pair, wait_for, Root, Shell, Viewer};
use crate::facade::*;
use std::num::NonZeroU64;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

type Outcome = Result<Vec<Still>, StillError>;

/// What one call heard, and, where it is told to, a sink that holds its thread until let go.
#[derive(Default)]
struct Heard {
    outcomes: Mutex<Vec<Outcome>>,
    arrived: Condvar,
    holds: Mutex<bool>,
    let_go: Condvar,
}

impl StillSink for Heard {
    fn outcome(&self, outcome: Outcome) {
        self.outcomes.lock().unwrap().push(outcome);
        self.arrived.notify_all();
        let mut holds = self.holds.lock().unwrap();
        while *holds {
            holds = self.let_go.wait(holds).unwrap();
        }
    }
}

impl Heard {
    fn holding() -> Arc<Self> {
        let heard = Self::default();
        *heard.holds.lock().unwrap() = true;
        Arc::new(heard)
    }

    fn release(&self) {
        *self.holds.lock().unwrap() = false;
        self.let_go.notify_all();
    }

    /// The one outcome, once it arrived.
    fn outcome(&self) -> Outcome {
        let patience = Duration::from_secs(20);
        let held = self.outcomes.lock().unwrap();
        let (held, waited) = self
            .arrived
            .wait_timeout_while(held, patience, |held| held.is_empty())
            .unwrap();
        assert!(!waited.timed_out(), "waited too long for an outcome");
        assert_eq!(held.len(), 1, "one outcome a call");
        held[0].clone()
    }
}

fn operation(number: u64) -> NonZeroU64 {
    NonZeroU64::new(number).unwrap()
}

fn still_host(stills: Stills) -> Host {
    let mut options = HostOptions {
        stills,
        ..HostOptions::default()
    };
    options.features.push(rdx_session::FEATURE_STILLS);
    Host::start(options)
}

/// Pairs with `host` and joins it, asking for stills where `asks`, and waits for its answer.
fn join(host: &Host, asks: bool) -> Viewer {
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
    let target = Target::lan(host.route.to_string());
    let asked = (StartOptions::default(), StartExtras { stills: asks });
    let viewer = Viewer::start_asking(root, target, shell, asked, |_| {}, 1 << 1);
    wait_for("the host's answer", || {
        !viewer.session.features().is_empty()
    });
    viewer
}

/// Asks for a still and waits for its outcome.
fn still(viewer: &Viewer, number: u64, target: StillTarget) -> Outcome {
    let heard = Arc::new(Heard::default());
    viewer
        .session
        .still_for(operation(number), target, heard.clone());
    heard.outcome()
}

/// What the host took of its display list, as the viewer is to receive it.
fn taken_of(displays: &[u8]) -> Vec<Still> {
    let entries = HostOptions::default().displays;
    let taken = |id: &u8| {
        let entry = entries.iter().find(|entry| entry.id == *id).unwrap();
        Still {
            display: Some(entry.id),
            width: u32::from(entry.pixel_width),
            height: u32::from(entry.pixel_height),
            png: still_of(entry),
        }
    };
    displays.iter().map(taken).collect()
}

/// The host's images reach the caller byte for byte, each with the display it shows and its
/// size, several chunks each; what the host cannot take, it says why.
#[test]
fn every_display_and_one_display_arrive_whole_and_exactly_as_the_host_took_them() {
    let host = still_host(Stills::Takes);
    let viewer = join(&host, true);
    assert!(viewer.session.has_stills());
    assert_eq!(
        still(&viewer, 1, StillTarget::Displays {}),
        Ok(taken_of(&[1, 2]))
    );
    let second = StillTarget::Display { display: 2 };
    assert_eq!(still(&viewer, 2, second), Ok(taken_of(&[2])));
    let window = still(&viewer, 3, StillTarget::Window {});
    assert_eq!(window, Err(StillError::Host(StillReason::NoWindow)));
    let unknown = still(&viewer, 4, StillTarget::Display { display: 9 });
    assert_eq!(unknown, Err(StillError::Host(StillReason::UnknownDisplay)));
    let state = viewer.session.state();
    let is_on = matches!(state, SessionState::Connecting | SessionState::Presenting);
    assert!(is_on, "no still ended the session: {state:?}");
}

/// A session asks for `stills` only where its caller did, and a host that does not offer them
/// is not asked for one: either way every call hears that the session did not settle them.
#[test]
fn a_session_that_did_not_settle_stills_says_so_to_every_call() {
    let host = still_host(Stills::Takes);
    let viewer = join(&host, false);
    assert!(!viewer
        .session
        .features()
        .iter()
        .any(|name| name == "stills"));
    assert!(!viewer.session.has_stills());
    let outcome = still(&viewer, 1, StillTarget::Displays {});
    assert_eq!(outcome, Err(StillError::NotSettled));
    drop(viewer);
    drop(host);

    let host = Host::start(HostOptions::default());
    let viewer = join(&host, true);
    assert!(!viewer.session.has_stills());
    let outcome = still(&viewer, 1, StillTarget::Displays {});
    assert_eq!(outcome, Err(StillError::NotSettled));
    assert!(host.seen.still_messages().is_empty(), "nothing was sent");
}

/// One still at a time: a second call is busy and the first goes on; cancelling the first tells
/// it so and the host, and once the host's end of it arrived the next still is taken.
#[test]
fn a_still_under_way_makes_another_busy_until_it_is_cancelled_and_the_host_ended_it() {
    let host = still_host(Stills::HoldsTheFirst);
    let viewer = join(&host, true);
    let first = Arc::new(Heard::default());
    let held = StillTarget::Displays {};
    viewer.session.still_for(operation(1), held, first.clone());
    wait_for("the request", || host.seen.still_messages() == ["request"]);
    let busy = still(&viewer, 2, StillTarget::Display { display: 1 });
    assert_eq!(busy, Err(StillError::Busy));
    viewer.session.still_cancel_for(operation(2));
    viewer.session.still_cancel_for(operation(1));
    assert_eq!(first.outcome(), Err(StillError::Cancelled));
    wait_for("the cancel", || host.seen.still_messages().len() == 2);
    // The host's end of the first may still be on its way: until then the next is busy. A host
    // that never ends it fails the test here rather than holding it up.
    let patience = std::time::Instant::now() + Duration::from_secs(20);
    let mut number = 3;
    let next = loop {
        let outcome = still(&viewer, number, StillTarget::Display { display: 1 });
        if outcome != Err(StillError::Busy) {
            break outcome;
        }
        let is_waiting_on = std::time::Instant::now() < patience;
        assert!(is_waiting_on, "the host never ended the first still");
        std::thread::sleep(Duration::from_millis(10));
        number += 1;
    };
    assert_eq!(next, Ok(taken_of(&[1])));
    let sent = host.seen.still_messages();
    assert_eq!(
        sent[..2],
        ["request", "cancel"],
        "a busy call sends nothing"
    );
}

/// A still under way when the session ends hears that it ended: when it is closed, and when the
/// host stops.
#[test]
fn a_still_under_way_when_the_session_ends_hears_that_it_ended() {
    for is_closed_here in [true, false] {
        let host = still_host(Stills::HoldsTheFirst);
        let viewer = join(&host, true);
        let heard = Arc::new(Heard::default());
        viewer
            .session
            .still_for(operation(1), StillTarget::Displays {}, heard.clone());
        wait_for("the request", || host.seen.still_messages() == ["request"]);
        if is_closed_here {
            viewer.session.close();
        } else {
            host.send(Command::Stop);
        }
        assert_eq!(heard.outcome(), Err(StillError::SessionEnded));
        let after = still(&viewer, 2, StillTarget::Displays {});
        assert_eq!(after, Err(StillError::SessionEnded), "a call after the end");
    }
}

/// A host that sends more of an image than it declared breaks the still's rules: the call hears
/// so, and the session fails for it.
#[test]
fn a_host_that_breaks_a_stills_rules_fails_the_session_and_the_call_hears_why() {
    let host = still_host(Stills::Breaks);
    let viewer = join(&host, true);
    let outcome = still(&viewer, 1, StillTarget::Display { display: 1 });
    assert_eq!(outcome, Err(StillError::Protocol));
    let failed = SessionState::Failed {
        reason: FailReason::Protocol,
    };
    viewer.seen.wait_for_state(failed);
}

/// A caller's sink that does not return holds no one up: the session goes on and the next still
/// arrives meanwhile.
#[test]
fn a_sink_that_does_not_return_holds_up_neither_the_session_nor_the_next_still() {
    let host = still_host(Stills::Takes);
    let viewer = join(&host, true);
    let stuck = Heard::holding();
    let first = StillTarget::Display { display: 1 };
    viewer.session.still_for(operation(1), first, stuck.clone());
    assert_eq!(stuck.outcome(), Ok(taken_of(&[1])));
    assert_eq!(
        still(&viewer, 2, StillTarget::Display { display: 2 }),
        Ok(taken_of(&[2]))
    );
    stuck.release();
}
