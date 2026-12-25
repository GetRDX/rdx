//! The key the running host signs its Tailscale acceptances with, for the commands on its own
//! computer to draw the code-free QR code (`RDX://HOST/1/`) with.
//!
//! The host saves which key it holds as it starts, before it listens on Tailscale, and saves
//! that it holds none once it lets go of it. The record names its hosting instance, which every
//! host process makes anew, so a record that names the instance a running host answers with
//! was written by that very host, and a command draws nothing from a record left by another
//! one. The record decides nothing: a host admits by its rule alone and reads this file for
//! nothing, and a phone that scans the key pins it, so a key the host does not sign with ends
//! the phone's join and lets nothing in.
#[cfg(feature = "host")]
use super::{off_loop, SAVE_WAIT};
use crate::{lan::sibling, HostInstance};
use base64::{engine::general_purpose::STANDARD, Engine};
use rdx_protocol::qr_invitation::validate_host_key;
use serde::{Deserialize, Serialize};
use std::{io, path::Path};
#[cfg(feature = "host")]
use std::{
    path::PathBuf,
    sync::{Mutex, MutexGuard, PoisonError},
};
#[cfg(feature = "host")]
use tokio::time::Instant;

pub(super) const FILE_NAME: &str = "host-key.json";
const SCHEMA_VERSION: u8 = 1;
/// Room for the instance and the key's text, several times over.
const LIMIT: usize = 512;

/// What the host that answers with `instance` says of the key it signs with: None where it
/// signs with none, and a phone could not tell it is this computer over Tailscale.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostKey {
    pub instance: HostInstance,
    pub key: Option<[u8; 44]>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    schema_version: u8,
    instance: HostInstance,
    /// Standard base64 of the key's 44-byte SubjectPublicKeyInfo form. None where the host
    /// signs with no key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    host_key: Option<String>,
}

/// What the host of the installed channel last said of its key. None when there is no
/// record. An error when what is in the record's place is nothing this program wrote, or
/// could have been put there by another user.
pub fn host_key() -> io::Result<Option<HostKey>> {
    read_in(&sibling::channel_directory()?)
}

fn read_in(directory: &Path) -> io::Result<Option<HostKey>> {
    // Read under the rule a save holds the directory to: a command draws the key it names
    // for a phone to pin.
    match sibling::read_private(directory, FILE_NAME, LIMIT)? {
        None => Ok(None),
        Some(bytes) => parse(&bytes)
            .map(Some)
            .ok_or_else(|| io::ErrorKind::InvalidData.into()),
    }
}

fn parse(bytes: &[u8]) -> Option<HostKey> {
    let document: Document = serde_json::from_slice(bytes).ok()?;
    if document.schema_version != SCHEMA_VERSION {
        return None;
    }
    let key = match document.host_key {
        None => None,
        Some(text) => {
            let key: [u8; 44] = STANDARD.decode(text).ok()?.try_into().ok()?;
            if !validate_host_key(&key) {
                return None;
            }
            Some(key)
        }
    };
    Some(HostKey {
        instance: document.instance,
        key,
    })
}

/// Saves which key the host with this instance signs with, as it starts, and waits for that
/// save no longer than a host waits for its report. Whether it was saved by then. A save
/// still going then goes on by itself, and writes the last word noted by the time it is
/// written, never this one over a later one.
#[cfg(feature = "host")]
#[must_use]
pub async fn announce_host_key(instance: &HostInstance, key: Option<&[u8; 44]>) -> bool {
    WRITER.note(instance, key);
    let saved = off_loop(Instant::now() + SAVE_WAIT, || {
        WRITER.save_latest(sibling::create_channel_directory)
    })
    .await;
    matches!(saved, Some(Ok(())))
}

/// Saves which key the host with this instance signs with now. Returns at once: the save
/// runs on a thread of its own, and is not waited for.
#[cfg(feature = "host")]
pub fn note_host_key(instance: &HostInstance, key: Option<&[u8; 44]>) {
    WRITER.note(instance, key);
    // A save that cannot start leaves the word noted, for the next save to write. Until one
    // does, the record may name a key the host no longer signs with: a phone that pins it is
    // refused by the host's TLS, and nothing is let in by it.
    let _ = std::thread::Builder::new()
        .name("rdx-host-key".into())
        .spawn(|| WRITER.save_latest(sibling::create_channel_directory));
}

/// The one writer of this process's record.
#[cfg(feature = "host")]
static WRITER: Writer = Writer::new();

/// Holds the last word noted, and lets one save at a time write it. A save takes the word
/// under the lock it writes under, so a word noted while another is written is taken by the
/// save after it: the file ends with the last one noted.
#[cfg(feature = "host")]
struct Writer {
    latest: Mutex<Option<Document>>,
    turn: Mutex<()>,
}

/// What is under these locks is replaced whole, so a poisoned one is still good.
#[cfg(feature = "host")]
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(feature = "host")]
impl Writer {
    const fn new() -> Self {
        Self {
            latest: Mutex::new(None),
            turn: Mutex::new(()),
        }
    }

    fn note(&self, instance: &HostInstance, key: Option<&[u8; 44]>) {
        *lock(&self.latest) = Some(Document {
            schema_version: SCHEMA_VERSION,
            instance: instance.clone(),
            host_key: key.map(|key| STANDARD.encode(key)),
        });
    }

    /// Writes the last word noted in the directory `place` gives, if no save wrote it yet. A
    /// word whose write failed is put back, unless a later one was noted meanwhile.
    fn save_latest(&self, place: impl Fn() -> io::Result<PathBuf>) -> io::Result<()> {
        let _turn = lock(&self.turn);
        let Some(document) = lock(&self.latest).take() else {
            return Ok(());
        };
        let saved = serde_json::to_vec(&document)
            .map_err(io::Error::from)
            .and_then(|bytes| sibling::replace(&place()?, FILE_NAME, &bytes));
        if saved.is_err() {
            lock(&self.latest).get_or_insert(document);
        }
        saved
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lan::sibling::PrivateTestDirectory;
    use serde_json::json;

    const INSTANCE: &str = "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1";
    /// The key `KEY`'s text in a record, standard base64 of its 44 bytes.
    const KEY_TEXT: &str = "MCowBQYDK2VwAyEAWGZmZmZmZmZmZmZmZmZmZmZmZmZmZmZmZmZmZmZmZmY=";

    fn instance() -> HostInstance {
        INSTANCE.parse().unwrap()
    }

    fn key() -> [u8; 44] {
        let mut key = [0x66; 44];
        key[..12].copy_from_slice(&[0x30, 0x2a, 0x30, 5, 6, 3, 0x2b, 0x65, 0x70, 3, 0x21, 0]);
        key[12] = 0x58;
        key
    }

    fn save(writer: &Writer, directory: &PrivateTestDirectory) -> io::Result<()> {
        writer.save_latest(|| Ok(directory.path().to_path_buf()))
    }

    fn saved(directory: &PrivateTestDirectory, document: serde_json::Value) {
        let bytes = serde_json::to_vec(&document).unwrap();
        // Saved as a host saves it: a file written any other way is one a read refuses for
        // that alone on Windows, where an elevated process owns what it makes as
        // Administrators and not as this user.
        sibling::replace(directory.path(), FILE_NAME, &bytes).unwrap();
    }

    /// The record says the key the host holds, in the form a command of another build reads,
    /// and that a host holds none once it said so. No record is no word of any key.
    #[test]
    fn a_hosts_key_is_saved_and_a_host_that_holds_none_says_so() {
        let directory = PrivateTestDirectory::new();
        let writer = Writer::new();
        assert_eq!(read_in(directory.path()).unwrap(), None);
        writer.note(&instance(), Some(&key()));
        save(&writer, &directory).unwrap();
        let signs = HostKey {
            instance: instance(),
            key: Some(key()),
        };
        assert_eq!(read_in(directory.path()).unwrap(), Some(signs));
        let text = std::fs::read_to_string(directory.path().join(FILE_NAME)).unwrap();
        let written =
            format!(r#"{{"schema_version":1,"instance":"{INSTANCE}","host_key":"{KEY_TEXT}"}}"#);
        assert_eq!(text, written);
        writer.note(&instance(), None);
        save(&writer, &directory).unwrap();
        let none = HostKey {
            instance: instance(),
            key: None,
        };
        assert_eq!(read_in(directory.path()).unwrap(), Some(none));
    }

    /// A host that lets go of its key while the save of the key it started with still waits
    /// must not be left saying it signs with that key: the last word noted is the one saved,
    /// whichever save gets there, and a save that finds nothing new to write leaves it.
    #[test]
    fn the_last_word_noted_is_the_one_the_record_is_left_with() {
        let directory = PrivateTestDirectory::new();
        let writer = Writer::new();
        writer.note(&instance(), Some(&key()));
        writer.note(&instance(), None);
        save(&writer, &directory).unwrap();
        save(&writer, &directory).unwrap();
        let none = HostKey {
            instance: instance(),
            key: None,
        };
        assert_eq!(read_in(directory.path()).unwrap(), Some(none));
    }

    /// A record is taken only as a host of this build writes one: its schema, an instance, and
    /// an Ed25519 key in its 44-byte SubjectPublicKeyInfo form in standard base64, or none.
    #[test]
    fn a_record_this_program_did_not_write_is_an_error() {
        let directory = PrivateTestDirectory::new();
        let mut foreign = key();
        foreign[3] ^= 1;
        let foreign = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, foreign);
        let short = &KEY_TEXT[..KEY_TEXT.len() - 4];
        for hostile in [
            json!({"schema_version": 2, "instance": INSTANCE, "host_key": KEY_TEXT}),
            json!({"schema_version": 1, "instance": "not an instance", "host_key": KEY_TEXT}),
            json!({"schema_version": 1, "instance": INSTANCE, "host_key": "not base64"}),
            json!({"schema_version": 1, "instance": INSTANCE, "host_key": short}),
            json!({"schema_version": 1, "instance": INSTANCE, "host_key": foreign}),
            json!({"schema_version": 1, "instance": INSTANCE, "host_key": 7}),
            json!({"schema_version": 1, "instance": INSTANCE, "host_key": KEY_TEXT, "more": 1}),
            json!({"schema_version": 1, "host_key": KEY_TEXT}),
        ] {
            saved(&directory, hostile.clone());
            assert!(read_in(directory.path()).is_err(), "{hostile}");
        }
        sibling::replace(directory.path(), FILE_NAME, &[b' '; 4096]).unwrap();
        assert!(read_in(directory.path()).is_err());
    }
}
