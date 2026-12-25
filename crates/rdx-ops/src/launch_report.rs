//! What `rdx doctor` and the Doctor tab of `rdx tui` say of the RDX window's last launch (issue
//! #722): the launch record the RDX app and its interface keep (`rdx_session::lan::launch_record`),
//! read and put in words. One place holds the words, so the two surfaces cannot differ.
//!
//! Reading only: nothing here writes the record or starts anything. The record names no path,
//! no user and no device, and neither do these words. The time is said as `rdx host guest list`
//! says one, from now ("3 min ago"), since the crate has no local-clock formatter for a moment
//! that is not now.

use crate::owner_table;
use rdx_session::lan::launch_record::{self, Failure, LaunchRecord, Repair, State};
use serde::Serialize;
use std::io;

/// Why a launch failed.
#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Missing,
    NotStarted,
    Ended,
}

/// How the repair run just before the record's state ended.
#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Repaired {
    Done,
    Failed,
}

/// The launch record as doctor reports it: `state`, and where there is a record its `at` (Unix
/// seconds) and the writer's `build` line, with a failure's `kind` and the outcome of a
/// `repair` that ran just before it.
#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum LaunchReport {
    /// No record: no build that keeps one has launched the window.
    None,
    /// A file this build does not read.
    Unreadable,
    Started {
        at: u64,
        build: String,
    },
    Opened {
        at: u64,
        build: String,
    },
    Failed {
        kind: Kind,
        at: u64,
        build: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        repair: Option<Repaired>,
    },
}

impl LaunchReport {
    /// The record this account's channel directory holds.
    pub fn read() -> Self {
        Self::of(launch_record::read())
    }

    /// A record that was read: none, one, or a file this build does not read.
    pub fn of(read: io::Result<Option<LaunchRecord>>) -> Self {
        let record = match read {
            Ok(None) => return Self::None,
            Err(_) => return Self::Unreadable,
            Ok(Some(record)) => record,
        };
        let LaunchRecord {
            state,
            at,
            build,
            repair,
        } = record;
        match state {
            State::Started => Self::Started { at, build },
            State::Opened => Self::Opened { at, build },
            State::Failed(failure) => Self::Failed {
                kind: kind_of(failure),
                at,
                build,
                repair: repair.map(repaired_of),
            },
        }
    }

    /// What the launch came to, in a sentence or two, said from the moment `now` (Unix
    /// seconds). Only a launch that failed names a repair.
    pub fn sentence(&self, now: i64) -> String {
        let when = |at: &u64| {
            let at = i64::try_from(*at).unwrap_or(i64::MAX);
            owner_table::when(at, now)
        };
        match self {
            Self::None => "No launch recorded yet.".to_owned(),
            Self::Unreadable => "The record of the last launch could not be read.".to_owned(),
            Self::Started { at, .. } => {
                format!("Started {} and has not been seen open.", when(at))
            }
            Self::Opened { at, .. } => format!("Opened {}.", when(at)),
            Self::Failed {
                kind, at, repair, ..
            } => {
                let cause = cause(*kind);
                let tried = repair.map_or("", tried);
                format!(
                    "Failed to open {}: {cause}.{tried} Run rdx update --repair, or open RDX and press Repair.",
                    when(at)
                )
            }
        }
    }
}

fn kind_of(failure: Failure) -> Kind {
    match failure {
        Failure::Missing => Kind::Missing,
        Failure::NotStarted => Kind::NotStarted,
        Failure::Ended => Kind::Ended,
    }
}

fn repaired_of(repair: Repair) -> Repaired {
    match repair {
        Repair::Done => Repaired::Done,
        Repair::Failed => Repaired::Failed,
    }
}

/// Why the window did not open, after the colon.
fn cause(kind: Kind) -> &'static str {
    match kind {
        Kind::Missing => "the RDX app holds no window program",
        Kind::NotStarted => "the system did not start it",
        Kind::Ended => "it ended before its window opened",
    }
}

/// What a repair the app ran just before the failure came to.
fn tried(repair: Repaired) -> &'static str {
    match repair {
        Repaired::Done => " A repair finished just before, and it still did not open.",
        Repaired::Failed => " A repair was tried just before and failed.",
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const BUILD: &str = "rdx-app 0.2.0 (development 0123456789ab)";
    const ADVICE: &str = "Run rdx update --repair, or open RDX and press Repair.";

    /// A directory of the test's own that is private as the channel directory is, so the
    /// record is written and read by the real code and never in the real channel directory.
    struct Private(PathBuf);

    impl Private {
        fn new(label: &str) -> Self {
            use std::os::unix::fs::DirBuilderExt;
            let path = std::env::temp_dir()
                .join(format!("rdx-launch-report-{label}-{}", std::process::id()));
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .unwrap();
            Self(path)
        }
    }

    impl Drop for Private {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The time a record says it was written, in Unix seconds.
    fn written(report: &LaunchReport) -> u64 {
        match report {
            LaunchReport::Started { at, .. }
            | LaunchReport::Opened { at, .. }
            | LaunchReport::Failed { at, .. } => *at,
            LaunchReport::None | LaunchReport::Unreadable => panic!("no record: {report:?}"),
        }
    }

    /// The report of one record written and read back through the record's own code, and its
    /// sentence three minutes after it was written.
    fn said(label: &str, state: State, repair: Option<Repair>) -> (LaunchReport, String) {
        let directory = Private::new(label);
        launch_record::write_in(&directory.0, state, BUILD, repair).unwrap();
        let report = LaunchReport::of(launch_record::read_in(&directory.0));
        let now = i64::try_from(written(&report)).unwrap() + 180;
        let sentence = report.sentence(now);
        (report, sentence)
    }

    /// Each state of the record is said in its own words, a failure with its cause and the
    /// repair that was tried, and every failure names the two ways to repair.
    #[test]
    fn each_state_of_the_record_is_said_in_its_own_words() {
        let advice = |text: &str| format!("{text} {ADVICE}");
        for (label, state, repair, expected) in [
            (
                "started",
                State::Started,
                None,
                "Started 3 min ago and has not been seen open.".to_owned(),
            ),
            (
                "opened",
                State::Opened,
                None,
                "Opened 3 min ago.".to_owned(),
            ),
            (
                "missing",
                State::Failed(Failure::Missing),
                None,
                advice("Failed to open 3 min ago: the RDX app holds no window program."),
            ),
            (
                "not-started",
                State::Failed(Failure::NotStarted),
                None,
                advice("Failed to open 3 min ago: the system did not start it."),
            ),
            (
                "ended",
                State::Failed(Failure::Ended),
                None,
                advice("Failed to open 3 min ago: it ended before its window opened."),
            ),
            (
                "repair-done",
                State::Failed(Failure::Ended),
                Some(Repair::Done),
                advice(
                    "Failed to open 3 min ago: it ended before its window opened. A repair finished just before, and it still did not open.",
                ),
            ),
            (
                "repair-failed",
                State::Failed(Failure::Missing),
                Some(Repair::Failed),
                advice(
                    "Failed to open 3 min ago: the RDX app holds no window program. A repair was tried just before and failed.",
                ),
            ),
        ] {
            let (_, sentence) = said(label, state, repair);
            assert_eq!(sentence, expected, "{label}");
        }
    }

    /// No record, and a record this build cannot read, are each said as what they are: neither
    /// is taken for a launch that went well or one that failed.
    #[test]
    fn no_record_and_an_unreadable_one_are_said_as_they_are() {
        let directory = Private::new("none");
        let none = LaunchReport::of(launch_record::read_in(&directory.0));
        assert_eq!(none, LaunchReport::None);
        assert_eq!(none.sentence(0), "No launch recorded yet.");

        std::fs::write(directory.0.join(launch_record::FILE), b"not json").unwrap();
        let unreadable = LaunchReport::of(launch_record::read_in(&directory.0));
        assert_eq!(unreadable, LaunchReport::Unreadable);
        assert_eq!(
            unreadable.sentence(0),
            "The record of the last launch could not be read."
        );
    }

    /// The JSON names the state and what the record holds, and for no record only the state.
    #[test]
    fn the_json_holds_the_state_and_what_the_record_says() {
        let (report, _) = said(
            "json",
            State::Failed(Failure::NotStarted),
            Some(Repair::Failed),
        );
        assert_eq!(
            serde_json::to_value(&report).unwrap(),
            serde_json::json!({
                "state": "failed",
                "kind": "not_started",
                "at": written(&report),
                "build": BUILD,
                "repair": "failed",
            })
        );
        let (opened, _) = said("json-opened", State::Opened, None);
        assert_eq!(
            serde_json::to_value(&opened).unwrap(),
            serde_json::json!({ "state": "opened", "at": written(&opened), "build": BUILD })
        );
        assert_eq!(
            serde_json::to_value(LaunchReport::None).unwrap(),
            serde_json::json!({ "state": "none" })
        );
    }
}
