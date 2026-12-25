//! Asking billing's `issue-plan` for a plan (`docs/superpowers/specs/2026-10-20-guest-billing-ticket.md`,
//! "The usage key"): only the usage key's public half is sent, with the owner's access token.
//! The development tool `rdx-guest-plan fetch` keeps the private half beside the plan in a file;
//! `rdx host guest` without `--plan` keeps the two in memory for one link.

use reqwest::{
    header::{HeaderValue, AUTHORIZATION, CONTENT_TYPE},
    StatusCode,
};
use serde_json::{json, Value};
use std::time::SystemTime;
use tokio::time::Duration;
use zeroize::Zeroizing;

use crate::{plan::PlanFile, UsageKey};

const CONNECT_LIMIT: Duration = Duration::from_secs(5);
const ISSUE_LIMIT: Duration = Duration::from_secs(20);
/// More than a plan or a refusal takes.
const ANSWER_LIMIT: usize = 1024;
/// The longest refusal code said back to the owner.
const LONGEST_CODE: usize = 32;

/// A plan the issuer signed, and the kind it named.
pub struct Issued {
    pub plan: Zeroizing<Vec<u8>>,
    pub kind: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IssueError {
    /// Not `https://`, or `http://` on a loopback address.
    Address,
    /// Not reached, no answer in time, or an answer that is neither a plan nor a refusal.
    Failed,
    /// The issuer's own code: `unentitled`, `capped`, and so on.
    Refused(String),
}

/// The code a refusal of the owner's token is read as, whoever answered it: the function's own
/// `signed_out`, or the gateway in front of it, which turns an expired token down in words of
/// its own.
pub const SIGNED_OUT: &str = "signed_out";

/// Asks `issuer` for a plan bound to `usage`, with the owner's `token`, ending no later than
/// `ends` where it is given. Blocks; run it where nothing else waits.
pub fn issue_plan(
    issuer: &str,
    token: &Zeroizing<String>,
    usage: &UsageKey,
    ends: Option<SystemTime>,
) -> Result<Issued, IssueError> {
    let url = crate::billing::address(issuer).ok_or(IssueError::Address)?;
    let bearer = Zeroizing::new(format!("Bearer {}", token.as_str()));
    let mut bearer = HeaderValue::from_str(&bearer).map_err(|_| IssueError::Failed)?;
    bearer.set_sensitive(true);
    let client =
        crate::wire::billing_client(CONNECT_LIMIT, ISSUE_LIMIT).map_err(|_| IssueError::Failed)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| IssueError::Failed)?;
    let mut body = json!({ "usage_key": usage.public_text() });
    if let Some(ends) = ends {
        body["ends_at"] = crate::billing::rfc3339(ends).into();
    }
    runtime.block_on(async move {
        let response = client
            .post(url)
            .header(AUTHORIZATION, bearer)
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_err(|_| IssueError::Failed)?;
        let status = response.status();
        let kind = match response.headers().get("x-rdx-plan-kind") {
            Some(kind) if kind == "subscription" => Some("subscription"),
            Some(kind) if kind == "pass" => Some("pass"),
            _ => None,
        };
        let answer = crate::wire::bounded_body(response, ANSWER_LIMIT)
            .await
            .map(Zeroizing::new)
            .ok_or(IssueError::Failed)?;
        if status == StatusCode::OK {
            let is_plan = PlanFile::read(&answer).is_ok_and(|file| file.usage().is_none());
            return if is_plan {
                Ok(Issued { plan: answer, kind })
            } else {
                Err(IssueError::Failed)
            };
        }
        if status == StatusCode::UNAUTHORIZED {
            return Err(IssueError::Refused(SIGNED_OUT.to_owned()));
        }
        Err(refusal(&answer))
    })
}

/// The issuer's code, if it is one: a short word of lowercase letters and underscores.
fn refusal(answer: &[u8]) -> IssueError {
    let body: Value = serde_json::from_slice(answer).unwrap_or(Value::Null);
    match body["error"].as_str() {
        Some(code)
            if !code.is_empty()
                && code.len() <= LONGEST_CODE
                && code
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte == b'_') =>
        {
            IssueError::Refused(code.to_owned())
        }
        _ => IssueError::Failed,
    }
}
