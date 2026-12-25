//! The two small files of a host's update, kept beside the LAN store in the installed channel
//! directory as the access files are: each is this user's alone, read only where no other
//! user could have written it or put it there, never through a link, and replaced in one step.
//!
//! | File | Saved by | Read by |
//! | --- | --- | --- |
//! | `host-cli.json` | the CLI, whenever it starts a host | the host, to hand an update to |
//! | `remote-update.json` | the CLI that ran an update a host handed it, or a move of this computer's host | the host, in its build report |
//! | `host-build.json` | the CLI, whenever it starts a host | `rdx update`, to tell whether the host runs another build |
//!
//! None decides who is let in: the host answers maintenance only to a peer it let in, and
//! reads them only then. Neither names a person, a computer or an address. The CLI's path is
//! where this account installed it.

use super::{is_word, LastUpdate};
use crate::lan::sibling;
use serde::{Deserialize, Serialize};
use std::{
    io,
    path::{Path, PathBuf},
};

/// Beside `lan-hosting.json` in the channel directory.
pub const CLI_FILE: &str = "host-cli.json";
/// Beside it too.
pub const RECEIPT_FILE: &str = "remote-update.json";
/// Beside it too.
pub const BUILD_FILE: &str = "host-build.json";
pub const SCHEMA_VERSION: u8 = 1;
const LIMIT: usize = 4096;

/// `{"schema_version":1,"cli":"/Users/…/rdx"}`
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CliDocument {
    schema_version: u8,
    cli: String,
}

/// `{"schema_version":1,"outcome":"failed","step":"install","finished":1700000000,"requested":1699999990}`
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReceiptDocument {
    schema_version: u8,
    outcome: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    step: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    finished: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    requested: Option<u64>,
}

/// `{"schema_version":1,"build":"0.2.0 0123456789ab"}`
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BuildDocument {
    schema_version: u8,
    build: String,
}

/// The most a saved build's words may be.
const BUILD_LIMIT: usize = 128;

fn invalid(what: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

/// Saves `cli`, the CLI that starts a host, for that host to hand an update to. Only an
/// absolute path that is text is saved.
pub fn save_cli(cli: &Path) -> io::Result<()> {
    write_cli_in(&sibling::create_channel_directory()?, cli)
}

/// The CLI the last host start saved. None where none was saved. A file that cannot be read,
/// or that names no absolute path, is an error, and nothing is handed to it.
pub fn cli() -> io::Result<Option<PathBuf>> {
    read_cli_in(&sibling::channel_directory()?)
}

/// Whether `program` is a CLI a host may start: an absolute path to a plain file, no link and
/// no link on the way to it, that nobody but this user, the system and (on Windows) its
/// administrators can change, in a folder that nobody but they can change either. A check
/// that cannot be made refuses. A host starts nothing else it reads from [`cli`].
pub fn is_trusted_cli(program: &Path) -> bool {
    program.is_absolute() && sibling::is_kept_program(program)
}

/// Saves `build`, the build of the CLI that starts a host, for `rdx update` to tell whether
/// the host that runs is of another build than the CLI now installed. Only printable text of
/// at most 128 bytes is saved.
pub fn save_host_build(build: &str) -> io::Result<()> {
    write_build_in(&sibling::create_channel_directory()?, build)
}

/// The build of the CLI that started a host last. None where none was saved or the file
/// cannot be read: nothing is then known of the host's build.
pub fn host_build() -> Option<String> {
    read_build_in(&sibling::channel_directory().ok()?)
}

fn is_build_text(build: &str) -> bool {
    !build.is_empty()
        && build.len() <= BUILD_LIMIT
        && build.bytes().all(|byte| (b' '..=b'~').contains(&byte))
}

fn write_build_in(directory: &Path, build: &str) -> io::Result<()> {
    if !is_build_text(build) {
        return Err(invalid("the build is not short printable text"));
    }
    let document = BuildDocument {
        schema_version: SCHEMA_VERSION,
        build: build.to_owned(),
    };
    sibling::replace(directory, BUILD_FILE, &serde_json::to_vec(&document)?)
}

fn read_build_in(directory: &Path) -> Option<String> {
    let bytes = sibling::read_private(directory, BUILD_FILE, LIMIT).ok()??;
    match serde_json::from_slice::<BuildDocument>(&bytes).ok()? {
        BuildDocument {
            schema_version: SCHEMA_VERSION,
            build,
        } if is_build_text(&build) => Some(build),
        _ => None,
    }
}

/// Saves how the update a host handed over ended, or that it began.
pub fn save_receipt(last: &LastUpdate) -> io::Result<()> {
    write_receipt_in(&sibling::create_channel_directory()?, last)
}

/// How the last update a host handed over ended. None where none ended yet, and where the
/// receipt cannot be read: a host then says nothing of it.
pub fn receipt() -> Option<LastUpdate> {
    read_receipt_in(&sibling::channel_directory().ok()?)
}

fn write_cli_in(directory: &Path, cli: &Path) -> io::Result<()> {
    let text = cli
        .to_str()
        .ok_or_else(|| invalid("the CLI's path is not text"))?;
    if !cli.is_absolute() {
        return Err(invalid("the CLI's path is not absolute"));
    }
    let document = CliDocument {
        schema_version: SCHEMA_VERSION,
        cli: text.to_owned(),
    };
    sibling::replace(directory, CLI_FILE, &serde_json::to_vec(&document)?)
}

fn read_cli_in(directory: &Path) -> io::Result<Option<PathBuf>> {
    let Some(bytes) = sibling::read_private(directory, CLI_FILE, LIMIT)? else {
        return Ok(None);
    };
    match serde_json::from_slice::<CliDocument>(&bytes) {
        Ok(CliDocument {
            schema_version: SCHEMA_VERSION,
            cli,
        }) if Path::new(&cli).is_absolute() => Ok(Some(PathBuf::from(cli))),
        _ => Err(invalid("the saved CLI is not one this build reads")),
    }
}

fn write_receipt_in(directory: &Path, last: &LastUpdate) -> io::Result<()> {
    let is_carried = is_word(&last.outcome) && last.step.as_deref().is_none_or(is_word);
    if !is_carried {
        return Err(invalid(
            "the receipt holds a word outside the exchange's rules",
        ));
    }
    let document = ReceiptDocument {
        schema_version: SCHEMA_VERSION,
        outcome: last.outcome.clone(),
        step: last.step.clone(),
        finished: last.finished,
        requested: last.requested,
    };
    sibling::replace(directory, RECEIPT_FILE, &serde_json::to_vec(&document)?)
}

fn read_receipt_in(directory: &Path) -> Option<LastUpdate> {
    let bytes = sibling::read_private(directory, RECEIPT_FILE, LIMIT).ok()??;
    match serde_json::from_slice::<ReceiptDocument>(&bytes).ok()? {
        ReceiptDocument {
            schema_version: SCHEMA_VERSION,
            outcome,
            step,
            finished,
            requested,
        } if is_word(&outcome) && step.as_deref().is_none_or(is_word) => Some(LastUpdate {
            outcome,
            step,
            finished,
            requested,
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lan::sibling::PrivateTestDirectory;

    fn absolute(name: &str) -> PathBuf {
        std::env::temp_dir().join(name)
    }

    /// What is saved is what a host of another build reads.
    #[test]
    fn the_cli_round_trips_and_only_an_absolute_path_is_kept() {
        let directory = PrivateTestDirectory::new();
        assert_eq!(read_cli_in(directory.path()).unwrap(), None);
        let cli = absolute("rdx");
        write_cli_in(directory.path(), &cli).unwrap();
        assert_eq!(read_cli_in(directory.path()).unwrap(), Some(cli.clone()));
        let saved = std::fs::read(directory.path().join(CLI_FILE)).unwrap();
        let expected = serde_json::json!({"schema_version": 1, "cli": cli.to_str().unwrap()});
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&saved).unwrap(),
            expected
        );
        let relative = write_cli_in(directory.path(), Path::new("bin/rdx"));
        assert_eq!(relative.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(read_cli_in(directory.path()).unwrap(), Some(cli));
    }

    /// The build a host start saved is read back as it was, and nothing else is: no file, a
    /// damaged one or words outside short printable text say nothing of the host's build.
    #[test]
    fn the_host_build_round_trips_and_nothing_else_is_read_as_one() {
        let directory = PrivateTestDirectory::new();
        assert_eq!(read_build_in(directory.path()), None);
        write_build_in(directory.path(), "0.2.0-rc.1 0123456789ab").unwrap();
        assert_eq!(
            read_build_in(directory.path()).as_deref(),
            Some("0.2.0-rc.1 0123456789ab")
        );
        for refused in ["", "line\nbreak", "x".repeat(BUILD_LIMIT + 1).as_str()] {
            assert!(
                write_build_in(directory.path(), refused).is_err(),
                "{refused:?}"
            );
        }
        for damaged in [
            &b"not json"[..],
            br#"{"schema_version":2,"build":"0.2.0"}"#,
            br#"{"schema_version":1,"build":""}"#,
            br#"{"schema_version":1,"build":"0.2.0","cli":"/rdx"}"#,
        ] {
            sibling::replace(directory.path(), BUILD_FILE, damaged).unwrap();
            assert_eq!(read_build_in(directory.path()), None);
        }
    }

    /// A host hands its update to nothing it cannot read as a CLI this build saved.
    #[test]
    fn a_saved_cli_that_cannot_be_understood_is_an_error() {
        let directory = PrivateTestDirectory::new();
        let saved = |bytes: &[u8]| sibling::replace(directory.path(), CLI_FILE, bytes);
        for damaged in [
            &b"not json"[..],
            br#"{"schema_version":2,"cli":"/rdx"}"#,
            br#"{"schema_version":1,"cli":"rdx"}"#,
            br#"{"schema_version":1,"cli":"/rdx","args":["x"]}"#,
            &[b' '; LIMIT + 1],
        ] {
            saved(damaged).unwrap();
            let shown = String::from_utf8_lossy(&damaged[..damaged.len().min(64)]);
            assert!(read_cli_in(directory.path()).is_err(), "{shown}");
        }
    }

    /// A host starts only a CLI that nobody but this account or the system can have changed,
    /// at the path itself: not one that another account may write, by its mode or by an
    /// access list, not one in a folder another account may write, not one behind a link,
    /// and not one named by a relative path.
    #[cfg(unix)]
    #[test]
    fn only_a_cli_that_only_this_account_can_change_is_trusted() {
        use std::os::unix::fs::PermissionsExt;
        let directory = PrivateTestDirectory::new();
        let folder = std::fs::canonicalize(directory.path()).unwrap();
        let program = folder.join("rdx");
        std::fs::write(&program, b"").unwrap();
        let mode = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        mode(&program, 0o755);
        assert!(is_trusted_cli(&program));
        mode(&program, 0o775);
        assert!(!is_trusted_cli(&program), "group may write the program");
        mode(&program, 0o757);
        assert!(!is_trusted_cli(&program), "anybody may write the program");
        mode(&program, 0o755);
        mode(&folder, 0o777);
        assert!(!is_trusted_cli(&program), "anybody may write the folder");
        mode(&folder, 0o700);
        let link = folder.join("rdx-link");
        std::os::unix::fs::symlink(&program, &link).unwrap();
        assert!(!is_trusted_cli(&link), "a link was followed");
        let linked_folder = folder.join("folder-link");
        std::os::unix::fs::symlink(&folder, &linked_folder).unwrap();
        let through = linked_folder.join("rdx");
        assert!(!is_trusted_cli(&through), "a linked folder was followed");
        assert!(
            !is_trusted_cli(Path::new("rdx")),
            "a relative path was taken"
        );
        assert!(!is_trusted_cli(&folder), "a folder was taken for a program");
        assert!(!is_trusted_cli(&folder.join("missing")));
        #[cfg(target_os = "macos")]
        {
            let grant = |path: &Path| {
                let status = std::process::Command::new("/bin/chmod")
                    .args(["+a", "everyone allow write"])
                    .arg(path)
                    .status()
                    .unwrap();
                assert!(status.success());
            };
            assert!(is_trusted_cli(&program));
            grant(&program);
            assert!(
                !is_trusted_cli(&program),
                "an access list lets others write"
            );
        }
    }

    #[test]
    fn a_receipt_round_trips_and_one_outside_the_rules_is_none() {
        let directory = PrivateTestDirectory::new();
        assert_eq!(read_receipt_in(directory.path()), None);
        let last = LastUpdate {
            outcome: "failed".into(),
            step: Some("restart".into()),
            finished: Some(1_700_000_000),
            requested: Some(1_699_999_990),
        };
        write_receipt_in(directory.path(), &last).unwrap();
        assert_eq!(read_receipt_in(directory.path()), Some(last));
        let saved = std::fs::read(directory.path().join(RECEIPT_FILE)).unwrap();
        assert_eq!(
            saved,
            br#"{"schema_version":1,"outcome":"failed","step":"restart","finished":1700000000,"requested":1699999990}"#
        );
        let unruly = LastUpdate {
            outcome: "failed\n".into(),
            step: None,
            finished: None,
            requested: None,
        };
        assert!(write_receipt_in(directory.path(), &unruly).is_err());
        let saved = |bytes: &[u8]| sibling::replace(directory.path(), RECEIPT_FILE, bytes);
        for damaged in [
            &br#"{"schema_version":1,"outcome":"Updated"}"#[..],
            br#"{"schema_version":2,"outcome":"updated"}"#,
            br#"{"schema_version":1,"outcome":"updated","from":"x"}"#,
            b"",
        ] {
            saved(damaged).unwrap();
            let shown = String::from_utf8_lossy(damaged);
            assert_eq!(read_receipt_in(directory.path()), None, "{shown}");
        }
    }
}
