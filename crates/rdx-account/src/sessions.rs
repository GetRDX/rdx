//! The devices the account is signed in on (`docs/account-sessions.md`): the service's
//! `account-sessions` function lists them, signs one out, or signs out all but the one asking,
//! with the account's access token. A token it turns down is renewed once and the request made
//! again; a second refusal is a sign-in that has ended.

use std::time::SystemTime;

use serde_json::{json, Value};

use crate::http::{self, Answer, Unreached};
use crate::{Account, Lock};

const FUNCTION: &str = "account-sessions";
/// More than the hundred sessions the service lists at most, with all their fields.
const LIST_LIMIT: usize = 128 * 1024;
/// A UUID: 32 hex digits, in groups of 8, 4, 4, 4 and 12.
const UUID_DASHES: [usize; 4] = [8, 13, 18, 23];
const UUID_LENGTH: usize = 36;

/// One device signed in to the account, as the service lists it. Times are seconds since 1970.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedInDevice {
    /// The session's id, a UUID in lower case.
    pub id: String,
    pub signed_in: i64,
    /// When it last renewed its sign-in; None where the service sent no time it could read.
    pub last_active: Option<i64>,
    pub ip: Option<String>,
    /// The service's name for it, such as `rdx on macOS` or `Safari on iPhone`.
    pub device: String,
    /// The session that asked: this computer.
    pub is_current: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DevicesError {
    /// No access token could be had, the service turned a renewed one down too
    /// (`SignInEnded`), it was not reached or failed (`Unreachable`), or it answered in a way
    /// this build cannot read (`Unchecked`).
    Account(Lock),
    /// A revoke of a device the account does not hold.
    Missing,
    /// A revoke of an id that is no UUID; nothing is sent for one.
    BadId,
}

impl Account {
    /// The devices signed in to the account, last used first. Blocks.
    pub fn devices(&self, now: SystemTime) -> Result<Vec<SignedInDevice>, DevicesError> {
        let url = self.service.function(FUNCTION);
        let answer = self.authorised(now, |token| {
            http::get(&self.service, &url, Some(token), LIST_LIMIT)
        })?;
        match answer.status {
            200 => parse_list(&answer.body).ok_or(DevicesError::Account(Lock::Unchecked)),
            status => Err(refusal(status)),
        }
    }

    /// Signs out the device `id`, a whole UUID in either case. Blocks.
    pub fn revoke_device(&self, id: &str, now: SystemTime) -> Result<(), DevicesError> {
        if !is_uuid(id) {
            return Err(DevicesError::BadId);
        }
        let body = json!({ "op": "revoke", "id": id.to_ascii_lowercase() }).to_string();
        let answer = self.post(&body, now)?;
        match answer.status {
            200 => Ok(()),
            status => Err(refusal(status)),
        }
    }

    /// Signs out every device of the account but this computer; how many were. Blocks.
    pub fn revoke_other_devices(&self, now: SystemTime) -> Result<u64, DevicesError> {
        let body = json!({ "op": "revoke_others" }).to_string();
        let answer = self.post(&body, now)?;
        match answer.status {
            200 => serde_json::from_slice::<Value>(&answer.body)
                .ok()
                .and_then(|body| body["count"].as_u64())
                .ok_or(DevicesError::Account(Lock::Unchecked)),
            status => Err(refusal(status)),
        }
    }

    fn post(&self, body: &str, now: SystemTime) -> Result<Answer, DevicesError> {
        let url = self.service.function(FUNCTION);
        self.authorised(now, |token| {
            http::post(&self.service, &url, Some(token), body.as_bytes())
        })
    }

    fn authorised(
        &self,
        now: SystemTime,
        call: impl Fn(&str) -> Result<Answer, Unreached>,
    ) -> Result<Answer, DevicesError> {
        self.with_token(now, call).map_err(DevicesError::Account)
    }
}

/// What a status other than 200 comes to: `404` a device the account does not hold, `400` an
/// id the service does not take, anything else a service that failed.
fn refusal(status: u16) -> DevicesError {
    match status {
        404 => DevicesError::Missing,
        400 => DevicesError::BadId,
        _ => DevicesError::Account(Lock::Unreachable),
    }
}

/// The devices of a 200 answer `{sessions: [...]}`. A row that lacks what a device needs makes
/// the answer unreadable, rather than leaving a device out of the owner's list.
fn parse_list(body: &[u8]) -> Option<Vec<SignedInDevice>> {
    let body: Value = serde_json::from_slice(body).ok()?;
    body["sessions"].as_array()?.iter().map(parse_row).collect()
}

fn parse_row(row: &Value) -> Option<SignedInDevice> {
    let text = |field: &str| row[field].as_str();
    let time = |field: &str| text(field).and_then(rdx_guest_link::rfc3339::unix_seconds);
    let id = text("id").filter(|id| is_uuid(id))?;
    Some(SignedInDevice {
        id: id.to_ascii_lowercase(),
        signed_in: time("created_at")?,
        last_active: time("last_used_at"),
        ip: text("ip").map(str::to_owned),
        device: text("device")?.to_owned(),
        is_current: row["current"].as_bool()?,
    })
}

fn is_uuid(text: &str) -> bool {
    text.len() == UUID_LENGTH
        && text.bytes().enumerate().all(|(at, byte)| {
            if UUID_DASHES.contains(&at) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A row without an id that is a UUID, a time it was signed in, a name or whether it is
    /// this computer makes the whole answer unreadable: the list is never shorter than the
    /// account's, and this computer is never mistaken for another.
    #[test]
    fn an_unreadable_list_is_refused_whole() {
        let row = |patch: &dyn Fn(&mut Value)| {
            let mut row = json!({
                "id": "0a1b2c3d-0000-4000-8000-000000000001",
                "created_at": "2026-10-22T10:00:00Z", "last_used_at": null, "ip": null,
                "device": "rdx on Linux", "kind": "app", "current": false,
            });
            patch(&mut row);
            json!({ "sessions": [row] }).to_string().into_bytes()
        };
        assert!(parse_list(&row(&|_| {})).is_some());
        let unreadable: [&dyn Fn(&mut Value); 5] = [
            &|row| row["id"] = json!("0a1b2c3d"),
            &|row| row["created_at"] = json!("yesterday"),
            &|row| row["device"] = Value::Null,
            &|row| row["current"] = json!("yes"),
            &|row| row.as_object_mut().unwrap().clear(),
        ];
        for patch in unreadable {
            assert_eq!(parse_list(&row(patch)), None);
        }
        assert_eq!(parse_list(br#"{"error":"signed_out"}"#), None);
        assert_eq!(parse_list(br#"{"sessions":[]}"#), Some(vec![]));
    }
}
