//! This computer's Web Connect registration (`docs/web-connect.md`, "Endpoints"): the host tells
//! the service's `web-hosts` function, with the account's access token, that it is this account's
//! computer under its host id and key, about every minute, and gets back the seat ticket its
//! standby waits at the relay with. Registering admits nobody: the host checks every grant
//! itself, and the service signs grants only for computers registered this way.

use std::time::{Duration, SystemTime};

use serde_json::{json, Value};

use crate::http::{self, Unreached};
use crate::{store, Account, Lock, Service};

const FUNCTION: &str = "web-hosts";
/// The base64url spelling of a 121-byte seat ticket.
const SEAT_TEXT: usize = 162;

/// What a host registers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebHostRegistration<'a> {
    /// The host id, a UUID in lower case.
    pub host: &'a str,
    /// The public half of its X25519 key, 32 bytes.
    pub key: &'a [u8; 32],
    /// The name it shares, or None while it shares none.
    pub name: Option<&'a str>,
    /// `macos`, `windows` or `linux`.
    pub platform: &'a str,
    /// Whether a connection password is set.
    pub password: bool,
    /// Whether "RDX Hosted" is on.
    pub enabled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebHostError {
    /// No access token could be had, the sign-in ended, or the service failed or answered in a
    /// way this build cannot read.
    Account(Lock),
    /// The account holds as many computers as it may (`409 too_many`).
    TooMany,
    /// The service turned the registration down as unreadable (`400`).
    Refused,
}

impl Account {
    /// The account this computer is signed in to, as the 16 bytes grants and seats name it by.
    /// Reads only the saved sign-in.
    pub fn holder(&self) -> Result<[u8; 16], Lock> {
        let session = store::read_session(&self.dir)
            .map_err(|_| Lock::SignInEnded)?
            .ok_or(Lock::SignedOut)?;
        session.holder().ok_or(Lock::SignInEnded)
    }

    /// Registers this computer for Web Connect, and gives the seat ticket the service signed for
    /// it. Blocks for one request, or two where the access token is renewed.
    pub fn register_web_host(
        &self,
        registration: &WebHostRegistration<'_>,
        now: SystemTime,
    ) -> Result<String, WebHostError> {
        let body = json!({
            "op": "register",
            "host": registration.host,
            "key": base64url(registration.key),
            "name": registration.name,
            "platform": registration.platform,
            "password": registration.password,
            "enabled": registration.enabled,
        })
        .to_string();
        let answer = self.web_post(&body, now)?;
        match answer.status {
            200 => parse_seat(&answer.body).ok_or(WebHostError::Account(Lock::Unchecked)),
            409 => Err(WebHostError::TooMany),
            400 => Err(WebHostError::Refused),
            _ => Err(WebHostError::Account(Lock::Unreachable)),
        }
    }

    /// Takes this computer off the account's Web Connect list. Blocks. Ok also when the account
    /// held no such computer.
    pub fn forget_web_host(&self, host: &str, now: SystemTime) -> Result<(), WebHostError> {
        let body = forget_body(host);
        let answer = self.web_post(&body, now)?;
        match answer.status {
            200 | 404 => Ok(()),
            400 => Err(WebHostError::Refused),
            _ => Err(WebHostError::Account(Lock::Unreachable)),
        }
    }

    fn web_post(&self, body: &str, now: SystemTime) -> Result<http::Answer, WebHostError> {
        let url = self.service.function(FUNCTION);
        let call = |token: &str| -> Result<http::Answer, Unreached> {
            http::post(&self.service, &url, Some(token), body.as_bytes())
        };
        self.with_token(now, call).map_err(WebHostError::Account)
    }
}

pub(crate) fn forget_within(
    service: &Service,
    token: &str,
    host: &str,
    within: Duration,
) -> Result<http::Answer, Unreached> {
    let url = service.function(FUNCTION);
    let body = forget_body(host);
    http::post_within(service, &url, Some(token), body.as_bytes(), within)
}

fn forget_body(host: &str) -> String {
    json!({ "op": "forget", "host": host }).to_string()
}

/// The seat of `{"result": "registered", "seat": <base64url>}`, checked only for its form: the
/// relay checks its signature.
fn parse_seat(body: &[u8]) -> Option<String> {
    let body: Value = serde_json::from_slice(body).ok()?;
    if body["result"] != "registered" {
        return None;
    }
    let seat = body["seat"].as_str()?;
    let is_base64url = seat
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
    (seat.len() == SEAT_TEXT && is_base64url).then(|| seat.to_owned())
}

fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (index, byte)| {
            n | u32::from(*byte) << (16 - 8 * index)
        });
        for index in 0..=chunk.len() {
            out.push(char::from(
                ALPHABET[(n >> (18 - 6 * index) & 0x3f) as usize],
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_spelled_as_the_service_reads_it() {
        assert_eq!(base64url(&[0xff; 32]).len(), 43);
        assert_eq!(base64url(b"\xfb\xff"), "-_8");
        assert_eq!(base64url(b"any carnal pleas"), "YW55IGNhcm5hbCBwbGVhcw");
    }

    #[test]
    fn only_a_registered_answer_with_a_seat_of_its_form_gives_a_seat() {
        let seat = "A".repeat(SEAT_TEXT);
        let answer = |body: Value| parse_seat(body.to_string().as_bytes());
        assert_eq!(
            answer(json!({"result": "registered", "seat": seat})),
            Some(seat.clone())
        );
        assert_eq!(answer(json!({"result": "registered"})), None);
        assert_eq!(answer(json!({"result": "other", "seat": seat})), None);
        assert_eq!(
            answer(json!({"result": "registered", "seat": "A".repeat(SEAT_TEXT - 1)})),
            None
        );
        let bad = format!("{}=", "A".repeat(SEAT_TEXT - 1));
        assert_eq!(answer(json!({"result": "registered", "seat": bad})), None);
    }
}
