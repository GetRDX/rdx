//! Web Connect on this computer (`docs/web-connect.md`): the owner's saved "RDX Hosted" choice,
//! and the identity the host registers with the account service.
//!
//! The setting can only take a way in away: it admits nobody, and the host's standby checks every
//! grant whatever it says. A command on the host saves it ([`set_installed`]); a host that goes
//! by it reads it every few seconds ([`installed`]) and says in its report what it did
//! (`access::report_web_hosting`). A missing file is on, the default once the computer is
//! linked to an account (owner decision, 2026-10-29). A file that cannot be read is off.
//!
//! The identity (`web-host.json`) is the computer's host id at the account service and the
//! private half of the X25519 key the browser's handshake is made with. It is made once, the
//! first time a host goes by the setting, and kept: a new one makes the computer a new entry on
//! the account page. Both files are this user's alone, read only where no other user could have
//! written them, never through a link, and replaced in one step.

use crate::lan::sibling;
use serde::{Deserialize, Serialize};
use std::{io, path::Path};
use zeroize::Zeroizing;

/// Beside `lan-hosting.json` in the channel directory.
pub const FILE_NAME: &str = "web-hosting.json";
pub const IDENTITY_FILE_NAME: &str = "web-host.json";
pub const SCHEMA_VERSION: u8 = 1;
/// The optional word in `host-access-report.json` by which a host says where Web Connect stands
/// in it, with the words of `access::WebState`.
pub const REPORT_FIELD: &str = "web_hosting";
const LIMIT: usize = 4096;

/// `{"schema_version":1,"web":true}`
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Document {
    pub schema_version: u8,
    pub web: bool,
}

/// What the saved setting says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebSetting {
    /// No file, or one that says on.
    On,
    /// The file says off.
    Off,
    /// The file exists and could not be read. Hosts do not stand by.
    Unreadable,
}

impl WebSetting {
    /// Whether a host stands by for Web Connect by this setting. An unreadable one does not.
    pub fn stands_by(self) -> bool {
        self == Self::On
    }
}

/// The installed channel's setting, as the file says it now. The read never waits for what
/// stands in the file's place.
pub fn installed() -> WebSetting {
    match sibling::channel_directory() {
        Ok(directory) => read_in(&directory),
        Err(_) => WebSetting::Unreadable,
    }
}

/// Saves the installed channel's setting. A save can fail with the new setting in place: its
/// last step is the flush that makes it outlast a power cut.
pub fn set_installed(web: bool) -> io::Result<()> {
    write_in(&sibling::create_channel_directory()?, web)
}

fn read_in(directory: &Path) -> WebSetting {
    let bytes = match sibling::read_private(directory, FILE_NAME, LIMIT) {
        Ok(None) => return WebSetting::On,
        Ok(Some(bytes)) => bytes,
        Err(_) => return WebSetting::Unreadable,
    };
    match serde_json::from_slice::<Document>(&bytes) {
        Ok(Document {
            schema_version: SCHEMA_VERSION,
            web,
        }) => {
            if web {
                WebSetting::On
            } else {
                WebSetting::Off
            }
        }
        _ => WebSetting::Unreadable,
    }
}

fn write_in(directory: &Path, web: bool) -> io::Result<()> {
    let bytes = serde_json::to_vec(&Document {
        schema_version: SCHEMA_VERSION,
        web,
    })?;
    sibling::replace(directory, FILE_NAME, &bytes)
}

/// This computer's Web Connect identity.
pub struct WebIdentity {
    /// Its host id at the account service, a random UUID (version 4).
    pub host_id: [u8; 16],
    /// The private half of its X25519 key, as Noise takes it.
    pub key: Zeroizing<[u8; 32]>,
}

/// `{"schema_version":1,"host_id":"<uuid>","key":"<64 hex digits>"}`
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct IdentityDocument {
    schema_version: u8,
    host_id: String,
    key: String,
}

impl Drop for IdentityDocument {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.key);
    }
}

/// The installed channel's saved Web Connect host id, None where there is none or it cannot
/// be read. Creates nothing.
pub fn saved_host_id() -> Option<String> {
    let directory = sibling::channel_directory().ok()?;
    saved_host_id_in(&directory)
}

fn saved_host_id_in(directory: &Path) -> Option<String> {
    let bytes = sibling::read_secret(directory, IDENTITY_FILE_NAME, LIMIT).ok()??;
    let bytes = Zeroizing::new(bytes);
    let identity = parse_identity(&bytes)?;
    Some(uuid_text(&identity.host_id))
}

/// The installed channel's identity, made and saved first if there is none. An identity file
/// that cannot be read is an error, never replaced: replacing it would leave the account page
/// with a computer that can no longer be reached, and the owner removes it by hand.
pub fn installed_identity() -> io::Result<WebIdentity> {
    identity_in(&sibling::create_channel_directory()?)
}

fn identity_in(directory: &Path) -> io::Result<WebIdentity> {
    if let Some(bytes) = sibling::read_secret(directory, IDENTITY_FILE_NAME, LIMIT)? {
        let bytes = Zeroizing::new(bytes);
        return parse_identity(&bytes)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "unreadable web-host.json"));
    }
    let mut host_id = [0u8; 16];
    let mut key = Zeroizing::new([0u8; 32]);
    getrandom::getrandom(&mut host_id).map_err(io::Error::other)?;
    getrandom::getrandom(key.as_mut()).map_err(io::Error::other)?;
    host_id[6] = (host_id[6] & 0x0f) | 0x40;
    host_id[8] = (host_id[8] & 0x3f) | 0x80;
    let document = IdentityDocument {
        schema_version: SCHEMA_VERSION,
        host_id: uuid_text(&host_id),
        key: hex(key.as_ref()),
    };
    let bytes = Zeroizing::new(serde_json::to_vec(&document)?);
    sibling::replace(directory, IDENTITY_FILE_NAME, &bytes)?;
    Ok(WebIdentity { host_id, key })
}

fn parse_identity(bytes: &[u8]) -> Option<WebIdentity> {
    let document: IdentityDocument = serde_json::from_slice(bytes).ok()?;
    if document.schema_version != SCHEMA_VERSION {
        return None;
    }
    let host_id = uuid_bytes(&document.host_id)?;
    let key = Zeroizing::new(unhex::<32>(&document.key)?);
    Some(WebIdentity { host_id, key })
}

/// A UUID in its lower-case canonical spelling.
pub fn uuid_text(id: &[u8; 16]) -> String {
    let hex = hex(id);
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

fn uuid_bytes(text: &str) -> Option<[u8; 16]> {
    let dashes = [8, 13, 18, 23];
    if text.len() != 36
        || dashes.iter().any(|&at| text.as_bytes()[at] != b'-')
        || text.chars().any(|c| c.is_ascii_uppercase())
    {
        return None;
    }
    let digits: String = text.chars().filter(|c| *c != '-').collect();
    unhex::<16>(&digits)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != N * 2 || !text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let mut out = [0u8; N];
    for (index, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lan::sibling::PrivateTestDirectory;
    use WebSetting::{Off, On, Unreadable};

    #[test]
    fn a_missing_setting_stands_by_and_saved_choices_round_trip() {
        let directory = PrivateTestDirectory::new();
        assert_eq!(read_in(directory.path()), On);
        assert_eq!(read_in(&directory.path().join("missing")), On);
        write_in(directory.path(), false).unwrap();
        assert_eq!(read_in(directory.path()), Off);
        assert!(!Off.stands_by());
        let saved = std::fs::read(directory.path().join(FILE_NAME)).unwrap();
        assert_eq!(saved, br#"{"schema_version":1,"web":false}"#);
        write_in(directory.path(), true).unwrap();
        assert_eq!(read_in(directory.path()), On);
        assert!(On.stands_by());
    }

    /// Read as on, any of these would put back a way in that the owner turned off.
    #[test]
    fn a_setting_that_cannot_be_understood_does_not_stand_by() {
        let directory = PrivateTestDirectory::new();
        for damaged in [
            &b"not json"[..],
            b"",
            br#"{"schema_version":2,"web":true}"#,
            br#"{"schema_version":1,"web":true,"extra":1}"#,
            br#"{"schema_version":1,"web":"on"}"#,
            br#"{"schema_version":1}"#,
            &[b' '; LIMIT + 1],
        ] {
            sibling::replace(directory.path(), FILE_NAME, damaged).unwrap();
            let read = read_in(directory.path());
            assert_eq!(read, Unreadable);
            assert!(!read.stands_by());
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_setting_another_user_could_have_put_there_does_not_stand_by() {
        use std::os::unix::fs::PermissionsExt;
        let directory = PrivateTestDirectory::new();
        write_in(directory.path(), true).unwrap();
        let path = directory.path().join(FILE_NAME);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o620)).unwrap();
        assert_eq!(read_in(directory.path()), Unreadable);
    }

    #[test]
    fn an_identity_is_made_once_and_kept() {
        let directory = PrivateTestDirectory::new();
        assert_eq!(saved_host_id_in(directory.path()), None);
        let made = identity_in(directory.path()).unwrap();
        assert_eq!(
            saved_host_id_in(directory.path()),
            Some(uuid_text(&made.host_id))
        );
        // A version 4 UUID.
        assert_eq!(made.host_id[6] >> 4, 4);
        assert_eq!(made.host_id[8] >> 6, 2);
        let again = identity_in(directory.path()).unwrap();
        assert_eq!(again.host_id, made.host_id);
        assert_eq!(*again.key, *made.key);
        let other = PrivateTestDirectory::new();
        assert_ne!(identity_in(other.path()).unwrap().host_id, made.host_id);
    }

    /// A damaged identity is never replaced by a new one.
    #[test]
    fn an_identity_that_cannot_be_read_is_an_error_and_stays() {
        let directory = PrivateTestDirectory::new();
        let damaged = br#"{"schema_version":1,"host_id":"ABC","key":"00"}"#;
        sibling::replace(directory.path(), IDENTITY_FILE_NAME, damaged).unwrap();
        assert!(identity_in(directory.path()).is_err());
        let kept = std::fs::read(directory.path().join(IDENTITY_FILE_NAME)).unwrap();
        assert_eq!(kept, damaged);
    }

    #[test]
    fn a_uuid_reads_only_in_its_canonical_spelling() {
        let id = [
            0xff, 0xee, 0xdd, 0xcc, 0xbb, 0xaa, 0x49, 0x88, 0x97, 0x66, 0x55, 0x44, 0x33, 0x22,
            0x11, 0x00,
        ];
        let text = uuid_text(&id);
        assert_eq!(text, "ffeeddcc-bbaa-4988-9766-554433221100");
        assert_eq!(uuid_bytes(&text), Some(id));
        assert_eq!(uuid_bytes(&text.to_uppercase()), None);
        assert_eq!(uuid_bytes(&text.replace('-', "")), None);
    }
}
