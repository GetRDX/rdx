use crate::lan::sibling;
use std::{io, path::Path};

pub const FILE_NAME: &str = "delegated-access.json";
pub const SCHEMA_VERSION: u8 = 1;
const LIMIT: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Document {
    pub schema_version: u8,
    pub allow: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TailscaleDelegatedOptIn {
    Off,
    On,
    Unreadable,
}

impl TailscaleDelegatedOptIn {
    pub fn is_allowed(self) -> bool {
        matches!(self, Self::On)
    }
}

pub fn installed() -> TailscaleDelegatedOptIn {
    match sibling::channel_directory() {
        Ok(directory) => read(&directory),
        Err(_) => TailscaleDelegatedOptIn::Unreadable,
    }
}

pub fn set_installed(allow: bool) -> io::Result<()> {
    write(&sibling::create_channel_directory()?, allow)
}

pub fn read(dir: &Path) -> TailscaleDelegatedOptIn {
    let bytes = match sibling::read_private(dir, FILE_NAME, LIMIT) {
        Ok(None) => return TailscaleDelegatedOptIn::Off,
        Ok(Some(bytes)) => bytes,
        Err(_) => return TailscaleDelegatedOptIn::Unreadable,
    };
    match serde_json::from_slice::<Document>(&bytes) {
        Ok(Document {
            schema_version: SCHEMA_VERSION,
            allow: true,
        }) => TailscaleDelegatedOptIn::On,
        Ok(Document {
            schema_version: SCHEMA_VERSION,
            allow: false,
        }) => TailscaleDelegatedOptIn::Off,
        _ => TailscaleDelegatedOptIn::Unreadable,
    }
}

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
    use TailscaleDelegatedOptIn::{Off, On, Unreadable};

    #[test]
    fn missing_setting_fails_closed_and_round_trips() {
        let directory = PrivateTestDirectory::new();
        assert_eq!(read(directory.path()), Off);
        assert!(!Off.is_allowed());
        assert_eq!(read(&directory.path().join("missing")), Off);

        write(directory.path(), true).unwrap();
        assert_eq!(read(directory.path()), On);
        assert!(On.is_allowed());
        let saved = std::fs::read(directory.path().join(FILE_NAME)).unwrap();
        assert_eq!(saved, br#"{"schema_version":1,"allow":true}"#);

        write(directory.path(), false).unwrap();
        assert_eq!(read(directory.path()), Off);
        assert!(!Off.is_allowed());
        let saved = std::fs::read(directory.path().join(FILE_NAME)).unwrap();
        assert_eq!(saved, br#"{"schema_version":1,"allow":false}"#);
    }

    #[test]
    fn damaged_setting_fails_closed() {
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
            let state = read(directory.path());
            let shown = String::from_utf8_lossy(&damaged[..damaged.len().min(64)]);
            assert_eq!(state, Unreadable, "{shown}");
            assert!(!state.is_allowed(), "{shown}");
        }
        write(directory.path(), true).unwrap();
        assert_eq!(read(directory.path()), On);
    }

    #[cfg(unix)]
    #[test]
    fn untrusted_or_non_plain_file_fails_closed() {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        const ON: &[u8] = br#"{"schema_version":1,"allow":true}"#;
        let directory = PrivateTestDirectory::new();
        let path = directory.path().join(FILE_NAME);
        let mode = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };

        let elsewhere = directory.path().join("elsewhere");
        std::fs::write(&elsewhere, ON).unwrap();
        mode(&elsewhere, 0o600);
        std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
        assert_eq!(read(directory.path()), Unreadable);
        assert!(!read(directory.path()).is_allowed());
        std::fs::remove_file(&path).unwrap();
        std::fs::rename(&elsewhere, &path).unwrap();
        assert_eq!(read(directory.path()), On);

        mode(&path, 0o620);
        assert_eq!(read(directory.path()), Unreadable);
        mode(&path, 0o600);
        mode(directory.path(), 0o702);
        assert_eq!(read(directory.path()), Unreadable);
        assert!(write(directory.path(), true).is_err());

        mode(directory.path(), 0o700);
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
