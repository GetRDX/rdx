//! The owner's saved choice to allow connected viewers to forward microphone audio to this
//! computer's virtual microphone (`host-mic.json`).
//!
//! The setting can only take microphone forwarding away: it admits nobody, on either side, and
//! no admission decision reads it. A missing file is on (the default); an unreadable or damaged
//! file fails closed to off so an owner who turned it off never unexpectedly accepts mic audio.

use crate::lan::sibling;
use std::{io, path::Path};

/// Beside `host-audio.json` in the channel directory.
pub const FILE_NAME: &str = "host-mic.json";
pub const SCHEMA_VERSION: u8 = 1;
const LIMIT: usize = 4096;

/// Optional field in `host-access-report.json` (`access::HostMic`).
pub const REPORT_FIELD: &str = "host_mic";
pub const REPORT_ON: &str = "on";
pub const REPORT_OFF: &str = "off";

/// `{"schema_version":1,"mic":true}`
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Document {
    pub schema_version: u8,
    pub mic: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicSetting {
    /// No file, or one that says on.
    On,
    /// The file says off.
    Off,
    /// The file exists and could not be read. Hosts accept no viewer microphone audio.
    Unreadable,
}

impl MicSetting {
    /// Whether a host allows viewer microphone forwarding by this setting. Unreadable fails closed.
    pub fn allows(self) -> bool {
        self == Self::On
    }
}

pub fn installed() -> MicSetting {
    match sibling::channel_directory() {
        Ok(directory) => read_in(&directory),
        Err(_) => MicSetting::Unreadable,
    }
}

pub fn set_installed(mic: bool) -> io::Result<()> {
    write_in(&sibling::create_channel_directory()?, mic)
}

fn read_in(directory: &Path) -> MicSetting {
    let bytes = match sibling::read_private(directory, FILE_NAME, LIMIT) {
        Ok(None) => return MicSetting::On,
        Ok(Some(bytes)) => bytes,
        Err(_) => return MicSetting::Unreadable,
    };
    match serde_json::from_slice::<Document>(&bytes) {
        Ok(Document {
            schema_version: SCHEMA_VERSION,
            mic: true,
        }) => MicSetting::On,
        Ok(Document {
            schema_version: SCHEMA_VERSION,
            mic: false,
        }) => MicSetting::Off,
        _ => MicSetting::Unreadable,
    }
}

fn write_in(directory: &Path, mic: bool) -> io::Result<()> {
    let bytes = serde_json::to_vec(&Document {
        schema_version: SCHEMA_VERSION,
        mic,
    })?;
    sibling::replace(directory, FILE_NAME, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lan::sibling::PrivateTestDirectory;
    use MicSetting::{Off, On, Unreadable};

    #[test]
    fn missing_setting_allows_mic_and_saved_choices_round_trip() {
        let directory = PrivateTestDirectory::new();
        assert_eq!(read_in(directory.path()), On);
        assert_eq!(read_in(&directory.path().join("missing")), On);

        write_in(directory.path(), false).unwrap();
        assert_eq!(read_in(directory.path()), Off);
        assert!(!Off.allows());
        let saved = std::fs::read(directory.path().join(FILE_NAME)).unwrap();
        assert_eq!(saved, br#"{"schema_version":1,"mic":false}"#);

        write_in(directory.path(), true).unwrap();
        assert_eq!(read_in(directory.path()), On);
        assert!(On.allows());
        let saved = std::fs::read(directory.path().join(FILE_NAME)).unwrap();
        assert_eq!(saved, br#"{"schema_version":1,"mic":true}"#);
    }

    #[test]
    fn damaged_setting_fails_closed() {
        let directory = PrivateTestDirectory::new();
        let saved = |bytes: &[u8]| sibling::replace(directory.path(), FILE_NAME, bytes);
        for damaged in [
            &b"not json"[..],
            b"",
            br#"{"schema_version":2,"mic":true}"#,
            br#"{"schema_version":1,"mic":true,"extra":1}"#,
            br#"{"schema_version":1,"mic":"on"}"#,
            br#"{"schema_version":1}"#,
            &[b' '; LIMIT + 1],
        ] {
            saved(damaged).unwrap();
            let read = read_in(directory.path());
            let shown = String::from_utf8_lossy(&damaged[..damaged.len().min(64)]);
            assert_eq!(read, Unreadable, "{shown}");
            assert!(!read.allows(), "{shown}");
        }
        write_in(directory.path(), true).unwrap();
        assert_eq!(read_in(directory.path()), On);
    }

    #[cfg(unix)]
    #[test]
    fn untrusted_or_non_plain_file_fails_closed() {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        const ON: &[u8] = br#"{"schema_version":1,"mic":true}"#;
        let directory = PrivateTestDirectory::new();
        let path = directory.path().join(FILE_NAME);
        let mode = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };

        let elsewhere = directory.path().join("elsewhere");
        std::fs::write(&elsewhere, ON).unwrap();
        mode(&elsewhere, 0o600);
        std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
        assert_eq!(read_in(directory.path()), Unreadable);
        std::fs::remove_file(&path).unwrap();
        std::fs::rename(&elsewhere, &path).unwrap();
        assert_eq!(read_in(directory.path()), On);

        mode(&path, 0o620);
        assert_eq!(read_in(directory.path()), Unreadable);
        mode(&path, 0o600);
        mode(directory.path(), 0o702);
        assert_eq!(read_in(directory.path()), Unreadable);
        assert!(write_in(directory.path(), true).is_err());

        mode(directory.path(), 0o700);
        std::fs::remove_file(&path).unwrap();
        let name = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let (answer, answered) = std::sync::mpsc::channel();
        let reading = directory.path().to_path_buf();
        std::thread::spawn(move || answer.send(read_in(&reading)));
        let setting = answered.recv_timeout(std::time::Duration::from_secs(5));
        let other_end = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path);
        drop(other_end);
        assert_eq!(setting, Ok(Unreadable));
    }
}
