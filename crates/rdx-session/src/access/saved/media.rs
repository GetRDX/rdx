//! The owner's saved choice to keep an admitted Tailscale session's media inside Tailscale
//! (the standalone Direct session design, "Route rule").
//!
//! The setting routes media for a session that was already let in. It can only take
//! addresses away from what a host offers: it admits nobody, on either side, and says
//! nothing of who may connect over LAN.
//!
//! A command on the host saves the file ([`set_installed`]). A host that goes by the setting
//! reads it each second beside the LAN hosting setting ([`installed`]) and says in its
//! report what it went by (`access::report_tailscale_media`). A missing file is off. A file
//! that cannot be read is on, the narrower route: the LAN hosting setting reads an
//! unreadable file as off, and both fail toward less exposure.
//!
//! The file is this user's alone, as the host's report is: it is read only where no other
//! user could have written it or put it there, never through a link, and replaced in one
//! step. Whatever else is found in its place is unreadable, which keeps media inside.

use crate::{access::MediaState, lan::sibling};
use serde::{Deserialize, Serialize};
use std::{io, path::Path};

/// Beside `lan-hosting.json` in the channel directory.
pub const FILE_NAME: &str = "tailscale-media.json";
pub const SCHEMA_VERSION: u8 = 1;
const LIMIT: usize = 4096;

/// The optional word in `host-access-report.json` by which a host says that it went by the
/// setting: [`REPORT_INSIDE`] or [`REPORT_ANY`], which are the words of [`MediaState`]. The
/// report's reader rejects fields it does not know, so the field stands in the report's own
/// form together with its reader.
pub const REPORT_FIELD: &str = "tailscale_media";
pub const REPORT_INSIDE: &str = "inside";
pub const REPORT_ANY: &str = "any";

/// `{"schema_version":1,"inside_tailscale":true}`
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Document {
    pub schema_version: u8,
    pub inside_tailscale: bool,
}

/// What the saved setting says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaRoute {
    /// No file, or one that says off: media may use the host's LAN addresses, protected by
    /// the session's own keys.
    Any,
    /// Media of a Tailscale-admitted session stays on tailnet addresses.
    InsideTailscale,
    /// The file exists and could not be read. Hosts keep media inside Tailscale.
    Unreadable,
}

impl MediaRoute {
    /// Whether a host offers a Tailscale-admitted session its tailnet addresses only. An
    /// unreadable setting narrows.
    pub fn keeps_inside(self) -> bool {
        self != Self::Any
    }

    /// The word a host that went by this setting says in its report.
    pub fn reported(self) -> MediaState {
        if self.keeps_inside() {
            MediaState::Inside
        } else {
            MediaState::Any
        }
    }
}

/// The installed channel's setting, as the file says it now. A host reads this over and
/// over: where the file is kept is found once per process, and the read never waits for
/// what stands in the file's place.
pub fn installed() -> MediaRoute {
    match sibling::channel_directory() {
        Ok(directory) => read_in(&directory),
        Err(_) => MediaRoute::Unreadable,
    }
}

/// Saves the installed channel's setting, for every later host start and for the host that
/// runs and goes by it. A save can fail with the new setting in place: its last step is
/// the flush that makes the setting outlast a power cut.
pub fn set_installed(inside_tailscale: bool) -> io::Result<()> {
    write_in(&sibling::create_channel_directory()?, inside_tailscale)
}

fn read_in(directory: &Path) -> MediaRoute {
    let bytes = match sibling::read_private(directory, FILE_NAME, LIMIT) {
        Ok(None) => return MediaRoute::Any,
        Ok(Some(bytes)) => bytes,
        Err(_) => return MediaRoute::Unreadable,
    };
    match serde_json::from_slice::<Document>(&bytes) {
        Ok(Document {
            schema_version: SCHEMA_VERSION,
            inside_tailscale,
        }) => {
            if inside_tailscale {
                MediaRoute::InsideTailscale
            } else {
                MediaRoute::Any
            }
        }
        _ => MediaRoute::Unreadable,
    }
}

fn write_in(directory: &Path, inside_tailscale: bool) -> io::Result<()> {
    let bytes = serde_json::to_vec(&Document {
        schema_version: SCHEMA_VERSION,
        inside_tailscale,
    })?;
    sibling::replace(directory, FILE_NAME, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lan::sibling::PrivateTestDirectory;
    use MediaRoute::{Any, InsideTailscale, Unreadable};

    #[test]
    fn a_missing_setting_is_off_and_saved_choices_round_trip() {
        let directory = PrivateTestDirectory::new();
        assert_eq!(read_in(directory.path()), Any);
        // A computer on which RDX never ran has no channel directory either.
        assert_eq!(read_in(&directory.path().join("missing")), Any);
        write_in(directory.path(), true).unwrap();
        assert_eq!(read_in(directory.path()), InsideTailscale);
        // The bytes are what a host of another build reads.
        let saved = std::fs::read(directory.path().join(FILE_NAME)).unwrap();
        assert_eq!(saved, br#"{"schema_version":1,"inside_tailscale":true}"#);
        write_in(directory.path(), false).unwrap();
        assert_eq!(read_in(directory.path()), Any);
    }

    /// Each is saved the way the setting is, so that only what it holds is wrong with it.
    /// Read as off, any of them would widen the route of an owner who had turned it on.
    #[test]
    fn a_setting_that_cannot_be_understood_keeps_media_inside() {
        let directory = PrivateTestDirectory::new();
        let saved = |bytes: &[u8]| sibling::replace(directory.path(), FILE_NAME, bytes);
        for damaged in [
            &b"not json"[..],
            b"",
            br#"{"schema_version":2,"inside_tailscale":false}"#,
            br#"{"schema_version":1,"inside_tailscale":false,"extra":1}"#,
            br#"{"schema_version":1,"inside_tailscale":"off"}"#,
            br#"{"schema_version":1}"#,
            &[b' '; LIMIT + 1],
        ] {
            saved(damaged).unwrap();
            let read = read_in(directory.path());
            let shown = String::from_utf8_lossy(&damaged[..damaged.len().min(64)]);
            assert_eq!(read, Unreadable, "{shown}");
            assert!(read.keeps_inside(), "{shown}");
        }
        // Saving it again is what repairs it.
        write_in(directory.path(), false).unwrap();
        assert_eq!(read_in(directory.path()), Any);
    }

    /// A file that says off is believed only where no other user could have written it or
    /// put it there, and never through a link. Anything else in its place keeps media
    /// inside, and nothing is saved where it would not be read.
    #[cfg(unix)]
    #[test]
    fn a_setting_another_user_could_have_put_there_keeps_media_inside() {
        use std::os::unix::fs::PermissionsExt;
        const OFF: &[u8] = br#"{"schema_version":1,"inside_tailscale":false}"#;
        let directory = PrivateTestDirectory::new();
        let path = directory.path().join(FILE_NAME);
        let mode = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        // A link to a file that says off, then that file under a second name.
        let elsewhere = directory.path().join("elsewhere");
        std::fs::write(&elsewhere, OFF).unwrap();
        mode(&elsewhere, 0o600);
        std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
        assert_eq!(read_in(directory.path()), Unreadable);
        std::fs::remove_file(&path).unwrap();
        std::fs::hard_link(&elsewhere, &path).unwrap();
        assert_eq!(read_in(directory.path()), Unreadable);
        std::fs::remove_file(&elsewhere).unwrap();
        assert_eq!(read_in(directory.path()), Any);
        // A file, and a directory, that others may write to.
        for shared in [0o620, 0o602] {
            mode(&path, shared);
            assert_eq!(read_in(directory.path()), Unreadable, "file {shared:o}");
        }
        mode(&path, 0o600);
        for shared in [0o720, 0o702] {
            mode(directory.path(), shared);
            assert_eq!(
                read_in(directory.path()),
                Unreadable,
                "directory {shared:o}"
            );
            assert!(write_in(directory.path(), false).is_err(), "{shared:o}");
        }
        // Only a directory that is not there is no setting. One that cannot be opened may
        // hold a setting that says on.
        // The system lets root open any directory, so there is nothing to see as root.
        mode(directory.path(), 0o000);
        if unsafe { libc::geteuid() } != 0 {
            assert_eq!(read_in(directory.path()), Unreadable);
        }
        mode(directory.path(), 0o700);
        assert_eq!(read_in(directory.path()), Any);
    }

    /// A host reads the setting each second. Opening a FIFO waits for whoever writes to it,
    /// and a host that waited there would stop answering.
    #[cfg(unix)]
    #[test]
    fn a_setting_that_is_no_plain_file_keeps_media_inside_without_being_waited_for() {
        use std::os::unix::fs::OpenOptionsExt;
        let directory = PrivateTestDirectory::new();
        let path = directory.path().join(FILE_NAME);
        let name = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let (answer, answered) = std::sync::mpsc::channel();
        let reading = directory.path().to_path_buf();
        std::thread::spawn(move || answer.send(read_in(&reading)));
        let setting = answered.recv_timeout(std::time::Duration::from_secs(5));
        // Opening the other end lets go a read that did wait, so its thread ends with the test.
        let other_end = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path);
        drop(other_end);
        assert_eq!(setting, Ok(Unreadable));
    }
}
