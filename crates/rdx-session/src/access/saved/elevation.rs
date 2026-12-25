//! The file admits nobody. No admission decision reads it. Plain `rdx host --detach` and
//! `rdx host --daemon` do not read it.
//!
//! The file is this user's alone: it is read only where no other user could have written it
//! or put it there, never through a link.

use crate::lan::sibling;
use std::{io, path::Path};

pub const FILE_NAME: &str = "host-elevation.json";
pub const SCHEMA_VERSION: u8 = 1;
const LIMIT: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Document {
    pub schema_version: u8,
    pub elevated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElevationSetting {
    Absent,
    On,
    Off,
    Unreadable,
}

pub fn installed() -> ElevationSetting {
    match sibling::channel_directory() {
        Ok(directory) => read_in(&directory),
        Err(_) => ElevationSetting::Absent,
    }
}

/// A save can fail with the new setting in place: its last step is the flush that makes
/// the setting outlast a power cut.
pub fn set_installed(elevated: bool) -> io::Result<()> {
    write_in(&sibling::create_channel_directory()?, elevated)
}

fn read_in(directory: &Path) -> ElevationSetting {
    let bytes = match sibling::read_private(directory, FILE_NAME, LIMIT) {
        Ok(None) => return ElevationSetting::Absent,
        Ok(Some(bytes)) => bytes,
        Err(_) => return ElevationSetting::Unreadable,
    };
    match serde_json::from_slice::<Document>(&bytes) {
        Ok(Document {
            schema_version: SCHEMA_VERSION,
            elevated: true,
        }) => ElevationSetting::On,
        Ok(Document {
            schema_version: SCHEMA_VERSION,
            elevated: false,
        }) => ElevationSetting::Off,
        _ => ElevationSetting::Unreadable,
    }
}

fn write_in(directory: &Path, elevated: bool) -> io::Result<()> {
    let bytes = serde_json::to_vec(&Document {
        schema_version: SCHEMA_VERSION,
        elevated,
    })?;
    sibling::replace(directory, FILE_NAME, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lan::sibling::PrivateTestDirectory;
    use ElevationSetting::{Absent, Off, On, Unreadable};

    #[test]
    fn a_missing_setting_is_no_preference_and_saved_choices_round_trip() {
        let directory = PrivateTestDirectory::new();
        assert_eq!(read_in(directory.path()), Absent);
        assert_eq!(read_in(&directory.path().join("missing")), Absent);
        write_in(directory.path(), true).unwrap();
        assert_eq!(read_in(directory.path()), On);
        let saved = std::fs::read(directory.path().join(FILE_NAME)).unwrap();
        assert_eq!(saved, br#"{"schema_version":1,"elevated":true}"#);
        write_in(directory.path(), false).unwrap();
        assert_eq!(read_in(directory.path()), Off);
        let saved = std::fs::read(directory.path().join(FILE_NAME)).unwrap();
        assert_eq!(saved, br#"{"schema_version":1,"elevated":false}"#);
    }

    #[test]
    fn a_setting_that_cannot_be_understood_does_not_elevate() {
        let directory = PrivateTestDirectory::new();
        let saved = |bytes: &[u8]| sibling::replace(directory.path(), FILE_NAME, bytes);
        for damaged in [
            &b"not json"[..],
            b"",
            br#"{"schema_version":2,"elevated":true}"#,
            br#"{"schema_version":1,"elevated":true,"extra":1}"#,
            br#"{"schema_version":1,"elevated":"on"}"#,
            br#"{"schema_version":1}"#,
            &[b' '; LIMIT + 1],
        ] {
            saved(damaged).unwrap();
            let read = read_in(directory.path());
            let shown = String::from_utf8_lossy(&damaged[..damaged.len().min(64)]);
            assert_eq!(read, Unreadable, "{shown}");
        }
        write_in(directory.path(), true).unwrap();
        assert_eq!(read_in(directory.path()), On);
    }

    #[cfg(unix)]
    #[test]
    fn a_setting_another_user_could_have_put_there_does_not_elevate() {
        use std::os::unix::fs::PermissionsExt;
        const ON: &[u8] = br#"{"schema_version":1,"elevated":true}"#;
        let directory = PrivateTestDirectory::new();
        let path = directory.path().join(FILE_NAME);
        let mode = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        std::fs::write(&path, ON).unwrap();
        mode(&path, 0o600);
        assert_eq!(read_in(directory.path()), On);
        mode(&path, 0o620);
        assert_eq!(read_in(directory.path()), Unreadable);
        mode(&path, 0o600);
        mode(directory.path(), 0o702);
        assert_eq!(read_in(directory.path()), Unreadable);
        assert!(write_in(directory.path(), true).is_err());
        mode(directory.path(), 0o700);
        assert_eq!(read_in(directory.path()), On);
    }
}
