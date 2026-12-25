use super::*;
use crate::own_host::{Detail, Elevation, Start};

const OWN: &str = "0.2.0 0123456789ab";

fn host(start: Start, elevation: Option<Elevation>) -> (String, Detail) {
    (
        "a".repeat(64),
        Detail {
            instance: String::new(),
            start,
            occupancy: "vacant".into(),
            session: None,
            permissions: None,
            elevation,
            guest_links: None,
        },
    )
}

fn need(
    after: After,
    running: Option<&(String, Detail)>,
    earlier: bool,
    started_by: Option<&str>,
    absent: bool,
) -> Need {
    need_of(
        after,
        running,
        || earlier,
        || false,
        || started_by.map(str::to_owned),
        OWN,
        || absent,
    )
}

/// A background host is moved after an install whatever started it, and when nothing newer
/// was published only where another build, or nothing known, started it: a host this build
/// started is not restarted for nothing.
#[test]
fn a_background_host_is_moved_unless_this_build_started_it() {
    let background = host(Start::Background, None);
    let running = Some(&background);
    assert_eq!(
        need(After::Installed, running, false, Some(OWN), false),
        Need::Move
    );
    assert_eq!(
        need(After::Unchanged, running, false, Some(OWN), false),
        Need::Nothing
    );
    assert_eq!(
        need(After::Unchanged, running, false, Some("0.1.0"), false),
        Need::Move
    );
    assert_eq!(
        need(After::Unchanged, running, false, None, false),
        Need::Move
    );
}

/// A host of a build from before the per-account endpoints, which this build cannot reach,
/// is moved; one whose sign-in task has administrator rights is left, and said to be.
#[test]
fn a_host_of_an_earlier_build_is_moved_unless_it_runs_with_administrator_rights() {
    for after in [After::Installed, After::Unchanged] {
        assert_eq!(need(after, None, true, Some(OWN), true), Need::Move);
        let elevated = need_of(after, None, || true, || true, || None, OWN, || true);
        assert_eq!(elevated, Need::Left(words::ELEVATED));
    }
}

/// Nothing runs: nothing is moved. A host that is there and cannot be read is not taken for
/// none, and is said to be left.
#[test]
fn nothing_is_moved_where_no_host_runs_and_an_unread_one_is_left() {
    assert_eq!(
        need(After::Installed, None, false, None, true),
        Need::Nothing
    );
    assert_eq!(
        need(After::Installed, None, false, None, false),
        Need::Left(words::UNKNOWN)
    );
}

/// A host in a terminal is its terminal's, and one with administrator rights (or rights
/// that cannot be read) needs Windows' approval: both are left, each with its own line.
#[test]
fn a_terminal_or_elevated_host_is_left_with_a_line_that_says_why() {
    let foreground = host(Start::Foreground, None);
    assert_eq!(
        need(After::Installed, Some(&foreground), false, None, false),
        Need::Left(words::FOREGROUND)
    );
    for elevation in [Elevation::Elevated, Elevation::Unread] {
        let elevated = host(Start::Background, Some(elevation));
        assert_eq!(
            need(After::Installed, Some(&elevated), false, None, false),
            Need::Left(words::ELEVATED)
        );
    }
    let stopping = host(Start::Stopping, None);
    assert_eq!(
        need(After::Installed, Some(&stopping), false, None, false),
        Need::Left(words::UNKNOWN)
    );
}

fn receipt(outcome: &str, step: Option<&str>, requested: u64) -> LastUpdate {
    LastUpdate {
        outcome: outcome.into(),
        step: step.map(str::to_owned),
        finished: Some(1),
        requested: Some(requested),
    }
}

/// Only the receipt of this move ends the wait: one of another request, or this one's
/// `started`, does not. A move that never says it began is waited for briefly, and one that
/// began for as long as a stop and two starts may take.
#[test]
fn the_wait_ends_on_this_moves_own_end_and_is_bounded() {
    let mut reads = vec![
        None,
        Some(receipt("updated", None, 6)),
        Some(receipt("started", None, 7)),
        Some(receipt("updated", None, 7)),
    ]
    .into_iter();
    let mut slept = Duration::ZERO;
    let ended = wait_for_receipt(7, || reads.next().flatten(), |pause| slept += pause);
    assert_eq!(ended, Some(receipt("updated", None, 7)));
    assert_eq!(slept, POLL * 3);

    let mut slept = Duration::ZERO;
    assert_eq!(wait_for_receipt(7, || None, |pause| slept += pause), None);
    assert_eq!(slept, BEGIN_WAIT);

    let mut slept = Duration::ZERO;
    let begun = || Some(receipt("started", None, 7));
    assert_eq!(wait_for_receipt(7, begun, |pause| slept += pause), None);
    assert_eq!(slept, END_WAIT);
}

/// Each way a move ends has its own line, and none tells a person to run a kept copy.
#[test]
fn each_end_of_a_move_has_its_own_line() {
    let line = |outcome, step| line_of(Some(&receipt(outcome, step, 7)));
    assert_eq!(line("updated", None), words::MOVED);
    assert_eq!(line("up_to_date", None), words::NOTHING_RUNNING);
    assert_eq!(line("failed", Some("restart")), words::STARTED_EARLIER);
    assert_eq!(line("failed", Some("start")), words::NOT_STARTED);
    assert_eq!(
        line("failed", Some("start_without_install")),
        words::NOT_STARTED
    );
    assert_eq!(line("failed", Some("stop")), words::NOT_STOPPED);
    assert_eq!(
        line("failed", Some("stop_without_install")),
        words::NOT_STOPPED
    );
    assert_eq!(line_of(None), words::STILL_GOING);
    for said in [
        words::MOVING,
        words::MOVED,
        words::NOT_STOPPED,
        words::STARTED_EARLIER,
        words::NOT_STARTED,
        words::STILL_GOING,
        words::NOT_BEGUN,
        words::NO_DESKTOP,
        words::FOREGROUND,
        words::ELEVATED,
        words::UNKNOWN,
        words::ANOTHER_COPY,
        words::NOTHING_RUNNING,
    ] {
        assert!(!said.contains("previous"), "{said}");
    }
}

/// A host is moved only onto the `rdx` that started it: one saved for another copy, or a
/// record that cannot be read, keeps the host where it is. Nothing saved is no other copy.
#[test]
fn a_host_another_copy_started_is_not_taken_over() {
    let program = Path::new("/opt/rdx/bin/rdx");
    assert!(!started_elsewhere(program, || Ok(None)));
    assert!(!started_elsewhere(program, || Ok(Some(
        program.to_path_buf()
    ))));
    assert!(started_elsewhere(program, || {
        Ok(Some(PathBuf::from("/opt/throwaway/rdx")))
    }));
    assert!(started_elsewhere(program, || {
        Err(std::io::Error::other("unreadable"))
    }));
}
