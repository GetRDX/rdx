//! The owner's side of billing's `guest-links` (`supabase/functions/guest-links`): the signed-in
//! owner lists the links their hosts minted and revokes one, with the account's access token.
//! `rdx host guest list` and `rdx host guest revoke` are its callers.

use reqwest::{
    header::{HeaderValue, AUTHORIZATION, CONTENT_TYPE},
    StatusCode,
};
use serde_json::{json, Value};
use tokio::time::Duration;
use zeroize::Zeroizing;

use crate::rfc3339::unix_seconds;
use crate::Control;

const CONNECT_LIMIT: Duration = Duration::from_secs(5);
const ASK_LIMIT: Duration = Duration::from_secs(20);
/// More than the hundred links billing lists at most, with all their fields.
const LIST_LIMIT: usize = 256 * 1024;
/// More than a revoke's answer takes.
const REVOKE_ANSWER_LIMIT: usize = 1024;

/// One of the owner's links as billing lists it. Times are seconds since 1970; a time billing
/// sent that cannot be read is `None` (an end that cannot be read counts as past).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedLink {
    pub id: String,
    pub created: i64,
    pub expires: Option<i64>,
    pub control: Option<Control>,
    pub host_name: Option<String>,
    pub is_paired: bool,
    /// The later of the link's last pairing and its last relayed bytes.
    pub last_seen: Option<i64>,
    pub is_ended: bool,
    pub is_revoked: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkStatus {
    /// Live, and no guest has opened it yet.
    Active,
    /// Live, and a guest has opened it.
    InUse,
    /// Its computer turned it off.
    Ended,
    Revoked,
    Expired,
}

impl OwnedLink {
    /// The owner's choice (revoked) wins, then an end by its computer, then its deadline; a
    /// link whose deadline cannot be read is never offered as live.
    pub fn status(&self, now: i64) -> LinkStatus {
        if self.is_revoked {
            LinkStatus::Revoked
        } else if self.is_ended {
            LinkStatus::Ended
        } else if self.expires.is_none_or(|expires| expires <= now) {
            LinkStatus::Expired
        } else if self.is_paired {
            LinkStatus::InUse
        } else {
            LinkStatus::Active
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinksError {
    /// Not `https://`, or `http://` on a loopback address.
    Address,
    /// Not reached, or no answer in time.
    Unreachable,
    /// Billing turned the token down (`signed_out`, or its gateway's own refusal).
    SignedOut,
    /// A revoke of a link the account does not hold.
    Missing,
    /// A revoke billing took for a malformed id.
    BadId,
    /// An answer that is none billing gives.
    Unexpected,
}

/// The owner's links, newest first. Blocks; run it where nothing else waits.
pub fn list_links(billing: &str, token: &Zeroizing<String>) -> Result<Vec<OwnedLink>, LinksError> {
    let (status, body) = send(billing, token, None, LIST_LIMIT)?;
    match status {
        StatusCode::OK => parse_list(&body).ok_or(LinksError::Unexpected),
        StatusCode::UNAUTHORIZED => Err(LinksError::SignedOut),
        _ => Err(LinksError::Unexpected),
    }
}

/// Revokes the link `id`; revoking one already revoked is no error. Blocks.
pub fn revoke_link(billing: &str, token: &Zeroizing<String>, id: &str) -> Result<(), LinksError> {
    let body = json!({ "op": "revoke", "id": id }).to_string();
    let (status, _) = send(billing, token, Some(body), REVOKE_ANSWER_LIMIT)?;
    revoke_outcome(status.as_u16())
}

fn send(
    billing: &str,
    token: &Zeroizing<String>,
    body: Option<String>,
    limit: usize,
) -> Result<(StatusCode, Vec<u8>), LinksError> {
    let url = crate::billing::address(billing).ok_or(LinksError::Address)?;
    let bearer = Zeroizing::new(format!("Bearer {}", token.as_str()));
    let mut bearer = HeaderValue::from_str(&bearer).map_err(|_| LinksError::Unreachable)?;
    bearer.set_sensitive(true);
    let client = crate::wire::billing_client(CONNECT_LIMIT, ASK_LIMIT)
        .map_err(|_| LinksError::Unreachable)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| LinksError::Unreachable)?;
    runtime.block_on(async move {
        let request = match body {
            Some(body) => client
                .post(url)
                .header(CONTENT_TYPE, "application/json")
                .body(body),
            None => client.get(url),
        };
        let response = request
            .header(AUTHORIZATION, bearer)
            .send()
            .await
            .map_err(|_| LinksError::Unreachable)?;
        let status = response.status();
        let body = crate::wire::bounded_body(response, limit)
            .await
            .ok_or(LinksError::Unreachable)?;
        Ok((status, body))
    })
}

/// What billing's status for a revoke comes to: `200 revoked`, `404` for a link the account
/// does not hold, `400` for an id it does not take, `401` for a token it turned down.
fn revoke_outcome(status: u16) -> Result<(), LinksError> {
    match status {
        200 => Ok(()),
        404 => Err(LinksError::Missing),
        400 => Err(LinksError::BadId),
        401 => Err(LinksError::SignedOut),
        _ => Err(LinksError::Unexpected),
    }
}

/// The links of a 200 answer `{links: [...]}`. A row that lacks what a link needs makes the
/// answer unreadable, rather than leaving a link out of the owner's list.
pub fn parse_list(body: &[u8]) -> Option<Vec<OwnedLink>> {
    let body: Value = serde_json::from_slice(body).ok()?;
    body["links"].as_array()?.iter().map(parse_row).collect()
}

fn parse_row(row: &Value) -> Option<OwnedLink> {
    let text = |field: &str| row[field].as_str();
    let time = |field: &str| text(field).and_then(unix_seconds);
    let id = text("id").filter(|id| id.bytes().all(|byte| byte.is_ascii_alphanumeric()))?;
    let control = match text("control") {
        Some("view") => Some(Control::ViewOnly),
        Some("input") => Some(Control::Input),
        _ => None,
    };
    Some(OwnedLink {
        id: id.to_owned(),
        created: time("created_at")?,
        expires: time("expires_at"),
        control,
        host_name: text("host_name").map(str::to_owned),
        is_paired: text("paired_at").is_some(),
        last_seen: time("last_paired_at").max(time("last_used_at")),
        is_ended: text("ended_at").is_some(),
        is_revoked: text("revoked_at").is_some(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(patch: impl FnOnce(&mut OwnedLink)) -> OwnedLink {
        let mut link = OwnedLink {
            id: "A".repeat(26),
            created: 1_000,
            expires: Some(5_000),
            control: Some(Control::ViewOnly),
            host_name: None,
            is_paired: false,
            last_seen: None,
            is_ended: false,
            is_revoked: false,
        };
        patch(&mut link);
        link
    }

    /// A revoked link is revoked whatever else happened to it, then an end, then the deadline;
    /// a link with no readable deadline is never live.
    #[test]
    fn status_is_the_owners_choice_then_the_end_then_the_deadline() {
        let now = 2_000;
        let status = |patch: fn(&mut OwnedLink)| link(patch).status(now);
        assert_eq!(status(|_| {}), LinkStatus::Active);
        assert_eq!(status(|l| l.is_paired = true), LinkStatus::InUse);
        assert_eq!(status(|l| l.expires = Some(2_000)), LinkStatus::Expired);
        assert_eq!(status(|l| l.expires = None), LinkStatus::Expired);
        assert_eq!(
            status(|l| {
                l.is_ended = true;
                l.expires = Some(1_500);
            }),
            LinkStatus::Ended
        );
        assert_eq!(
            status(|l| {
                l.is_revoked = true;
                l.is_ended = true;
                l.is_paired = true;
            }),
            LinkStatus::Revoked
        );
    }

    /// Billing's rows become links: times read as RFC 3339 with any offset, a link's last
    /// activity is the later of its pairing and its relayed bytes, and extra fields (its
    /// `state`, the guest's addresses) are ignored.
    #[test]
    fn a_list_answer_becomes_links_with_their_times_read() {
        let body = br#"{"links":[
          {"id":"AAAAAAAAAAAAAAAAAAAAAAAAAA","kind":"pass","created_at":"2026-10-22T10:00:00+00:00",
           "expires_at":"2026-10-22T12:00:00.5+02:00","control":"input","host_name":"Studio",
           "paired_at":"2026-10-22T10:01:00Z","paired_ip":"203.0.113.9",
           "last_paired_at":"2026-10-22T10:01:00Z","last_paired_ip":null,
           "last_used_at":"2026-10-22T10:05:00Z","ended_at":null,"revoked_at":null,"state":"paired"},
          {"id":"BBBBBBBBBBBBBBBBBBBBBBBBBB","created_at":"2026-10-21T10:00:00Z",
           "expires_at":"2026-10-21T11:00:00Z","control":null,"host_name":null,"paired_at":null,
           "last_paired_at":null,"last_used_at":null,"ended_at":null,
           "revoked_at":"2026-10-21T10:30:00Z","state":"revoked"}]}"#;
        let links = parse_list(body).expect("two links");
        assert_eq!(
            links[0],
            OwnedLink {
                id: "A".repeat(26),
                created: 1_792_663_200,
                expires: Some(1_792_663_200),
                control: Some(Control::Input),
                host_name: Some("Studio".into()),
                is_paired: true,
                last_seen: Some(1_792_663_200 + 300),
                is_ended: false,
                is_revoked: false,
            }
        );
        assert_eq!(links[1].control, None);
        assert_eq!(links[1].last_seen, None);
        assert!(links[1].is_revoked && !links[1].is_paired);
        assert_eq!(parse_list(br#"{"links":[]}"#), Some(vec![]));
    }

    /// An answer that is not a list, or a row without an id or a time the list needs, is not
    /// read as a shorter list.
    #[test]
    fn an_unreadable_list_is_refused_whole() {
        for body in [
            &br#"{"error":"signed_out"}"#[..],
            br#"{"links":{}}"#,
            b"not json",
            br#"{"links":[{"created_at":"2026-10-21T10:00:00Z","expires_at":"2026-10-21T11:00:00Z"}]}"#,
            br#"{"links":[{"id":"AAAAAAAAAAAAAAAAAAAAAAAAAA","expires_at":"2026-10-21T11:00:00Z"}]}"#,
            br#"{"links":[{"id":"AAAAAAAAAAAAAAAAAAAAAAAAAA","created_at":"yesterday","expires_at":"2026-10-21T11:00:00Z"}]}"#,
        ] {
            assert_eq!(parse_list(body), None, "{}", String::from_utf8_lossy(body));
        }
    }

    /// Each status billing answers a revoke with has its own meaning to the owner.
    #[test]
    fn a_revokes_status_says_what_happened_to_the_link() {
        assert_eq!(revoke_outcome(200), Ok(()));
        assert_eq!(revoke_outcome(404), Err(LinksError::Missing));
        assert_eq!(revoke_outcome(400), Err(LinksError::BadId));
        assert_eq!(revoke_outcome(401), Err(LinksError::SignedOut));
        assert_eq!(revoke_outcome(500), Err(LinksError::Unexpected));
    }
}
