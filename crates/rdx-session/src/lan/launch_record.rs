//! `interface-launch.json`: how the last launch of the RDX app's window (the GPUI interface)
//! went, so that a launch that showed nothing still leaves a fact behind (issue #722). The app
//! that starts the interface writes `started` just before it starts it, and `failed` where the
//! system did not start it or it ended before its window opened; the interface writes `opened`
//! once its first window is open, or once its launch handed over to an interface that already
//! runs. `rdx doctor` and `rdx tui` read it.
//!
//! Kept beside the LAN store in the installed channel directory as the other small files are:
//! this user's alone, read only where no other user could have written it, and replaced in one
//! step. It names no path, no user and no device: a state, its time and the writer's build.
//! The file decides nothing about who is let in.

use super::sibling;
use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const FILE: &str = "interface-launch.json";
const SCHEMA_VERSION: u8 = 1;
const LIMIT: usize = 4096;
/// The longest build line a record holds: a version and a development revision fit many times.
const BUILD_LIMIT: usize = 200;

/// Why a launch showed no window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// No interface in the app's tree, or the app runs from no tree that holds one.
    Missing,
    /// The system did not start the interface.
    NotStarted,
    /// The interface ended before its window opened.
    Ended,
}

/// Where the last launch got to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// The app is about to start the interface.
    Started,
    /// The interface's window is open, or its launch handed over to one that runs.
    Opened,
    Failed(Failure),
}

/// How a repair the app ran just before this state ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Repair {
    Done,
    Failed,
}

/// One record, as read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchRecord {
    pub state: State,
    /// When the state was written, in Unix seconds.
    pub at: u64,
    /// The writer's build line, such as `rdx-interface 0.2.0 (development 0123456789ab)`.
    pub build: String,
    pub repair: Option<Repair>,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum StateWord {
    Started,
    Opened,
    Failed,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum FailureWord {
    Missing,
    NotStarted,
    Ended,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum RepairWord {
    Done,
    Failed,
}

/// `{"schema_version":1,"state":"failed","kind":"ended","at":1700000000,"build":"rdx-app
/// 0.2.0","repair":"done"}`: `kind` only with `failed`, `repair` only where one ran.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    schema_version: u8,
    state: StateWord,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kind: Option<FailureWord>,
    at: u64,
    build: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    repair: Option<RepairWord>,
}

/// Saves `state` for this channel's app, stamped now, with the writer's `build` line and the
/// outcome of a repair run just before it. The channel directory is made where it is missing.
pub fn write(state: State, build: &str, repair: Option<Repair>) -> io::Result<()> {
    write_in(&sibling::create_channel_directory()?, state, build, repair)
}

/// The last launch's record. None where none was saved; an error where the file cannot be
/// read or is not one this build reads, which a reader says is unreadable.
pub fn read() -> io::Result<Option<LaunchRecord>> {
    read_in(&sibling::channel_directory()?)
}

/// The installed channel directory the record is kept in, made where it is missing: for a
/// launcher that writes several states of one launch to the one place.
pub fn directory() -> io::Result<PathBuf> {
    sibling::create_channel_directory()
}

/// [`write`] into `directory`, which must be private as the channel directory is.
pub fn write_in(
    directory: &Path,
    state: State,
    build: &str,
    repair: Option<Repair>,
) -> io::Result<()> {
    if !is_build_line(build) {
        return Err(unreadable("the build line is not one short line"));
    }
    let at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| unreadable("the clock is before 1970"))?
        .as_secs();
    let (state, kind) = match state {
        State::Started => (StateWord::Started, None),
        State::Opened => (StateWord::Opened, None),
        State::Failed(failure) => (StateWord::Failed, Some(failure_word(failure))),
    };
    let document = Document {
        schema_version: SCHEMA_VERSION,
        state,
        kind,
        at,
        build: build.to_owned(),
        repair: repair.map(repair_word),
    };
    sibling::replace(directory, FILE, &serde_json::to_vec(&document)?)
}

/// [`read`] from `directory`.
pub fn read_in(directory: &Path) -> io::Result<Option<LaunchRecord>> {
    let Some(bytes) = sibling::read_private(directory, FILE, LIMIT)? else {
        return Ok(None);
    };
    let unread = || unreadable("the launch record is not one this build reads");
    let document = serde_json::from_slice::<Document>(&bytes).map_err(|_| unread())?;
    if document.schema_version != SCHEMA_VERSION || !is_build_line(&document.build) {
        return Err(unread());
    }
    let state = match (document.state, document.kind) {
        (StateWord::Started, None) => State::Started,
        (StateWord::Opened, None) => State::Opened,
        (StateWord::Failed, Some(kind)) => State::Failed(failure(kind)),
        _ => return Err(unread()),
    };
    Ok(Some(LaunchRecord {
        state,
        at: document.at,
        build: document.build,
        repair: document.repair.map(repair),
    }))
}

/// One line of text a surface may show as it is: not empty, not long, no control character.
fn is_build_line(build: &str) -> bool {
    !build.is_empty() && build.len() <= BUILD_LIMIT && !build.chars().any(char::is_control)
}

fn unreadable(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn failure_word(failure: Failure) -> FailureWord {
    match failure {
        Failure::Missing => FailureWord::Missing,
        Failure::NotStarted => FailureWord::NotStarted,
        Failure::Ended => FailureWord::Ended,
    }
}

fn failure(word: FailureWord) -> Failure {
    match word {
        FailureWord::Missing => Failure::Missing,
        FailureWord::NotStarted => Failure::NotStarted,
        FailureWord::Ended => Failure::Ended,
    }
}

fn repair_word(repair: Repair) -> RepairWord {
    match repair {
        Repair::Done => RepairWord::Done,
        Repair::Failed => RepairWord::Failed,
    }
}

fn repair(word: RepairWord) -> Repair {
    match word {
        RepairWord::Done => Repair::Done,
        RepairWord::Failed => Repair::Failed,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    const BUILD: &str = "rdx-app 0.2.0 (development 0123456789ab)";

    /// Each state reads back as it was written, with its build, its repair and a time of its
    /// writing, and each write replaces the one before: the launcher's `started` leaves no
    /// earlier `opened` to be read as this launch's.
    #[test]
    fn each_state_reads_back_as_written_and_replaces_the_one_before() {
        let directory = sibling::PrivateTestDirectory::new();
        assert_eq!(read_in(directory.path()).unwrap(), None);
        for (state, repair) in [
            (State::Opened, None),
            (State::Started, None),
            (State::Started, Some(Repair::Done)),
            (State::Failed(Failure::Missing), None),
            (State::Failed(Failure::NotStarted), Some(Repair::Failed)),
            (State::Failed(Failure::Ended), Some(Repair::Done)),
            (State::Opened, None),
        ] {
            let before = now();
            write_in(directory.path(), state, BUILD, repair).unwrap();
            let read = read_in(directory.path()).unwrap().expect("a record");
            assert_eq!(read.state, state);
            assert_eq!(read.build, BUILD);
            assert_eq!(read.repair, repair);
            assert!((before..=now()).contains(&read.at), "{read:?}");
        }
    }

    /// A file this build did not write, or that holds a build line no surface may show, is an
    /// error, never a record: a reader says it is unreadable rather than what it seems to say.
    #[test]
    fn a_record_this_build_does_not_read_is_an_error() {
        let directory = sibling::PrivateTestDirectory::new();
        for text in [
            r#"{"schema_version":2,"state":"opened","at":1,"build":"rdx-app 0.2.0"}"#,
            r#"{"schema_version":1,"state":"opened","at":1,"build":"rdx-app 0.2.0","path":"x"}"#,
            r#"{"schema_version":1,"state":"started","kind":"ended","at":1,"build":"rdx-app 0.2.0"}"#,
            r#"{"schema_version":1,"state":"failed","at":1,"build":"rdx-app 0.2.0"}"#,
            r#"{"schema_version":1,"state":"failed","kind":"crashed","at":1,"build":"b"}"#,
            r#"{"schema_version":1,"state":"closed","at":1,"build":"rdx-app 0.2.0"}"#,
            r#"{"schema_version":1,"state":"opened","at":1,"build":"rdx-app 0.2.0","repair":"maybe"}"#,
            r#"{"schema_version":1,"state":"opened","at":1,"build":""}"#,
            r#"{"schema_version":1,"state":"opened","at":1,"build":"rdx-app\n0.2.0"}"#,
            r#"{"schema_version":1,"state":"opened","at":1,"build":"rdx-app \u001b[31m0.2.0"}"#,
            r#"{"schema_version":1,"state":"opened","build":"rdx-app 0.2.0"}"#,
            "not json",
        ] {
            sibling::replace(directory.path(), FILE, text.as_bytes()).unwrap();
            let read = read_in(directory.path());
            assert_eq!(
                read.map_err(|error| error.kind()),
                Err(io::ErrorKind::InvalidData),
                "{text}"
            );
        }
    }

    /// A build line that is not one short line of text is refused as it is written, and the
    /// record before it stays.
    #[test]
    fn a_build_line_that_is_not_one_short_line_is_never_written() {
        let directory = sibling::PrivateTestDirectory::new();
        write_in(directory.path(), State::Started, BUILD, None).unwrap();
        let long = "b".repeat(BUILD_LIMIT + 1);
        for build in ["", "rdx-app\n0.2.0", "rdx-app\t0.2.0", long.as_str()] {
            assert!(
                write_in(directory.path(), State::Opened, build, None).is_err(),
                "{build:?}"
            );
        }
        let kept = read_in(directory.path()).unwrap().expect("a record");
        assert_eq!((kept.state, kept.build.as_str()), (State::Started, BUILD));
    }
}
