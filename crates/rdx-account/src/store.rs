//! The two small private files the account keeps in the state directory: the session
//! (`account-session.json`: the email, the user id, the tokens and when the access token runs
//! out) and the last app plan (`app-plan`, the file as the service signed it). Each is
//! readable by its owner alone and replaced in one step (`rdx_devices::state_file`). A refresh
//! of the session runs under `account-session.lock` beside it, since the service takes each
//! refresh token once.

use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime};

use rdx_devices::state_file;
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

use crate::app_plan::FILE;

pub(crate) const SESSION_FILE: &str = "account-session.json";
pub(crate) const PLAN_FILE: &str = "app-plan";
/// Beside the session: held while a refresh replaces it, by every process that refreshes.
const REFRESH_LOCK: &str = "account-session.lock";
/// More than a session's tokens take.
const MAX_SESSION: usize = 16 * 1024;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Session {
    pub email: String,
    pub user_id: String,
    pub access_token: String,
    pub refresh_token: String,
    /// When the access token runs out, in Unix seconds.
    pub expires_at: u64,
}

impl Session {
    /// Whether the access token is still good for a minute after `now`, so a request made
    /// with it does not arrive after it ran out.
    pub fn is_fresh_at(&self, now: SystemTime) -> bool {
        unix(now + Duration::from_secs(60)) < self.expires_at
    }

    /// The user id as the 16 bytes a plan names its holder by.
    pub fn holder(&self) -> Option<[u8; 16]> {
        let digits: Vec<u8> = self.user_id.bytes().filter(|byte| *byte != b'-').collect();
        if digits.len() != 32 || self.user_id.len() != 36 {
            return None;
        }
        let mut holder = [0u8; 16];
        for (index, byte) in holder.iter_mut().enumerate() {
            let pair = std::str::from_utf8(&digits[index * 2..index * 2 + 2]).ok()?;
            *byte = u8::from_str_radix(pair, 16).ok()?;
        }
        Some(holder)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.access_token.zeroize();
        self.refresh_token.zeroize();
    }
}

impl std::fmt::Debug for Session {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("Session")
    }
}

pub(crate) fn unix(time: SystemTime) -> u64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// The saved session, None where there is none. A file that cannot be read, or is not one
/// this program wrote, is an error.
pub(crate) fn read_session(dir: &Path) -> io::Result<Option<Session>> {
    let Some(bytes) = state_file::read_private(&dir.join(SESSION_FILE), MAX_SESSION)? else {
        return Ok(None);
    };
    let bytes = zeroize::Zeroizing::new(bytes);
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| io::ErrorKind::InvalidData.into())
}

pub(crate) fn save_session(dir: &Path, session: &Session) -> io::Result<()> {
    let bytes = crate::http::json_bytes(session)?;
    state_file::replace(dir, SESSION_FILE, &bytes)
}

/// Waits for, and holds until it is dropped, the lock every refresh of the session takes.
pub(crate) fn lock_refresh(dir: &Path) -> io::Result<std::fs::File> {
    state_file::lock(dir, REFRESH_LOCK)
}

/// The cached plan's bytes, unchecked; None where there is none or it cannot be read, since a
/// cache that cannot be read is asked for again.
pub(crate) fn read_plan(dir: &Path) -> Option<Vec<u8>> {
    state_file::read_plain(&dir.join(PLAN_FILE), FILE)
        .ok()
        .flatten()
}

/// When the cached plan was saved, as its file says; None where there is none.
pub(crate) fn plan_saved_at(dir: &Path) -> Option<SystemTime> {
    std::fs::symlink_metadata(dir.join(PLAN_FILE))
        .and_then(|metadata| metadata.modified())
        .ok()
}

pub(crate) fn save_plan(dir: &Path, plan: &[u8]) -> io::Result<()> {
    state_file::replace(dir, PLAN_FILE, plan)
}

/// Removes `name` from `dir`; whether it was there.
pub(crate) fn remove(dir: &Path, name: &str) -> io::Result<bool> {
    match std::fs::remove_file(dir.join(name)) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}
