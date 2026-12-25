//! The owner's saved local-only choice to allow direct peer-to-peer upgrades for guest links.
//!
//! The setting admits nobody and never bypasses guest-link admission: a guest still connects
//! through a live guest link and both sides must explicitly agree before a direct upgrade is
//! attempted.
//!
//! A command or surface on the host saves the file ([`set_installed`]). A host that goes by the
//! setting reads it beside the LAN hosting setting ([`installed`]) and says in its report what
//! it went by (`access::report_guest_direct_p2p`). A missing file is off (fail-closed), and a
//! file that cannot be read is unreadable, which also disallows direct peer-to-peer.
//!
//! The file is this user's alone, as the other host settings are: it is read only where no other
//! user could have written it or put it there, never through a link, and replaced in one step.
//! Whatever else is found in its place is unreadable, which keeps guest links relayed.

use crate::lan::sibling;
use std::{io, path::Path};

/// Beside `lan-hosting.json` in the channel directory.
pub const FILE_NAME: &str = "guest-direct-p2p.json";
pub const SCHEMA_VERSION: u8 = 1;
const LIMIT: usize = 4096;

/// The optional word in `host-access-report.json` by which a host says that it went by the
/// setting: [`REPORT_ON`] or [`REPORT_OFF`], the words of `access::GuestDirectP2pState`.
pub const REPORT_FIELD: &str = "guest_direct_p2p";
pub const REPORT_ON: &str = "on";
pub const REPORT_OFF: &str = "off";

/// `{"schema_version":1,"allow":true}`
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Document {
    pub schema_version: u8,
    pub allow: bool,
}

/// What the saved setting says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestDirectP2pSetting {
    /// No file, or one that says off.
    Off,
    /// The file says on.
    On,
    /// The file exists and could not be read, or the channel directory could not be checked.
    /// Hosts keep guest links relayed.
    Unreadable,
}

impl GuestDirectP2pSetting {
    /// Whether a host allows direct peer-to-peer upgrades for guest links by this setting.
    /// Missing and unreadable settings both fail closed (`false`).
    pub fn is_allowed(self) -> bool {
        matches!(self, Self::On)
    }
}

/// The installed channel's setting, as the file says it now. The read never waits for what
/// stands in the file's place.
pub fn installed() -> GuestDirectP2pSetting {
    match sibling::channel_directory() {
        Ok(directory) => read(&directory),
        Err(_) => GuestDirectP2pSetting::Unreadable,
    }
}

/// Saves the installed channel's setting, for every later host start and for the host that runs
/// and goes by it. A save can fail with the new setting in place: its last step is the flush
/// that makes the setting outlast a power cut.
pub fn set_installed(allow: bool) -> io::Result<()> {
    write(&sibling::create_channel_directory()?, allow)
}

/// Reads the setting from `dir`. A missing directory or missing file is [`GuestDirectP2pSetting::Off`];
/// anything corrupt, unknown, oversized, or not private to this user is
/// [`GuestDirectP2pSetting::Unreadable`].
pub fn read(dir: &Path) -> GuestDirectP2pSetting {
    let bytes = match sibling::read_private(dir, FILE_NAME, LIMIT) {
        Ok(None) => return GuestDirectP2pSetting::Off,
        Ok(Some(bytes)) => bytes,
        Err(_) => return GuestDirectP2pSetting::Unreadable,
    };
    match serde_json::from_slice::<Document>(&bytes) {
        Ok(Document {
            schema_version: SCHEMA_VERSION,
            allow: true,
        }) => GuestDirectP2pSetting::On,
        Ok(Document {
            schema_version: SCHEMA_VERSION,
            allow: false,
        }) => GuestDirectP2pSetting::Off,
        _ => GuestDirectP2pSetting::Unreadable,
    }
}

/// Writes the setting into `dir` atomically, subject to the same private-directory rules as
/// [`read`].
pub fn write(dir: &Path, allow: bool) -> io::Result<()> {
    let bytes = serde_json::to_vec(&Document {
        schema_version: SCHEMA_VERSION,
        allow,
    })?;
    sibling::replace(dir, FILE_NAME, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lan::sibling::PrivateTestDirectory;
    use GuestDirectP2pSetting::{Off, On, Unreadable};

    #[test]
    fn a_missing_setting_is_off_and_saved_choices_round_trip() {
        let directory = PrivateTestDirectory::new();
        assert_eq!(read(directory.path()), Off);
        assert!(!Off.is_allowed());
        // A computer on which RDX never ran has no channel directory either.
        assert_eq!(read(&directory.path().join("missing")), Off);
        write(directory.path(), true).unwrap();
        assert_eq!(read(directory.path()), On);
        assert!(On.is_allowed());
        // The bytes are what a host of another build reads.
        let saved = std::fs::read(directory.path().join(FILE_NAME)).unwrap();
        assert_eq!(saved, br#"{"schema_version":1,"allow":true}"#);
        write(directory.path(), false).unwrap();
        assert_eq!(read(directory.path()), Off);
        assert!(!Off.is_allowed());
        let saved = std::fs::read(directory.path().join(FILE_NAME)).unwrap();
        assert_eq!(saved, br#"{"schema_version":1,"allow":false}"#);
    }

    /// Each is saved the way the setting is, so that only what it holds is wrong with it.
    /// Read as on, any of them would expose IP addresses without an explicit owner opt-in.
    #[test]
    fn a_setting_that_cannot_be_understood_is_unreadable_and_disallowed() {
        let directory = PrivateTestDirectory::new();
        let saved = |bytes: &[u8]| sibling::replace(directory.path(), FILE_NAME, bytes);
        for damaged in [
            &b"not json"[..],
            b"",
            br#"{"schema_version":2,"allow":true}"#,
            br#"{"schema_version":1,"allow":true,"extra":1}"#,
            br#"{"schema_version":1,"allow":"on"}"#,
            br#"{"schema_version":1}"#,
            &[b' '; LIMIT + 1],
        ] {
            saved(damaged).unwrap();
            let got = read(directory.path());
            let shown = String::from_utf8_lossy(&damaged[..damaged.len().min(64)]);
            assert_eq!(got, Unreadable, "{shown}");
            assert!(!got.is_allowed(), "{shown}");
        }
        // Saving it again is what repairs it.
        write(directory.path(), true).unwrap();
        assert_eq!(read(directory.path()), On);
    }

    /// A file that says on is believed only where no other user could have written it or put it
    /// there, never through a link, and only when it is a plain file. Anything else in its place
    /// fails closed as unreadable.
    #[cfg(unix)]
    #[test]
    fn a_setting_another_user_could_have_put_there_or_no_plain_file_is_unreadable() {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        const ON: &[u8] = br#"{"schema_version":1,"allow":true}"#;
        let directory = PrivateTestDirectory::new();
        let path = directory.path().join(FILE_NAME);
        let mode = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        // A link to a file that says on.
        let elsewhere = directory.path().join("elsewhere");
        std::fs::write(&elsewhere, ON).unwrap();
        mode(&elsewhere, 0o600);
        std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
        assert_eq!(read(directory.path()), Unreadable);
        std::fs::remove_file(&path).unwrap();
        std::fs::rename(&elsewhere, &path).unwrap();
        assert_eq!(read(directory.path()), On);
        // A file, and a directory, that others may write to.
        mode(&path, 0o620);
        assert_eq!(read(directory.path()), Unreadable);
        mode(&path, 0o600);
        mode(directory.path(), 0o702);
        assert_eq!(read(directory.path()), Unreadable);
        assert!(write(directory.path(), true).is_err());
        // Only a directory that is not there is no setting. One that cannot be opened is
        // unreadable.
        mode(directory.path(), 0o000);
        if unsafe { libc::geteuid() } != 0 {
            assert_eq!(read(directory.path()), Unreadable);
        }
        mode(directory.path(), 0o700);
        assert_eq!(read(directory.path()), On);
        // A FIFO in the file's place.
        std::fs::remove_file(&path).unwrap();
        let name = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let (answer, answered) = std::sync::mpsc::channel();
        let reading = directory.path().to_path_buf();
        std::thread::spawn(move || answer.send(read(&reading)));
        let setting = answered.recv_timeout(std::time::Duration::from_secs(5));
        let other_end = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path);
        drop(other_end);
        assert_eq!(setting, Ok(Unreadable));
    }
}
