//! Signing in with the code the account service emails: `otp` sends it to the address, making
//! the account on first use as the site does, and `verify` takes it for a session. The site's
//! magic link is the same sign-in; the email carries both.

use std::fmt;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use zeroize::Zeroize;

use crate::http::{self, Answer};
use crate::store::{self, Session};
use crate::Account;

/// The longest email address there is.
const MAX_EMAIL: usize = 254;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignInError {
    NotAnEmail,
    NotACode,
    /// The service would not send a code to that address.
    NotSent,
    /// The code was wrong or ran out.
    WrongCode,
    /// A code was sent to this address within the last minute, the service's limit for one
    /// address: the code in that email is the one to use.
    JustSent,
    /// The service's limit on codes or sign-ins was reached.
    TooMany,
    Unreachable,
    /// Signed in, and the session could not be saved.
    NotSaved,
}

impl fmt::Display for SignInError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        use rdx_words::account::sign_in as words;
        out.write_str(match self {
            Self::NotAnEmail => words::NOT_AN_EMAIL,
            Self::NotACode => words::NOT_A_CODE,
            Self::NotSent => words::NOT_SENT,
            Self::WrongCode => words::WRONG_CODE,
            Self::JustSent => words::JUST_SENT,
            Self::TooMany => words::TOO_MANY,
            Self::Unreachable => words::UNREACHABLE,
            Self::NotSaved => words::NOT_SAVED,
        })
    }
}

impl std::error::Error for SignInError {}

/// An address with one `@`, something on either side and no space or control character.
fn is_email(text: &str) -> bool {
    let Some((local, domain)) = text.split_once('@') else {
        return false;
    };
    text.len() <= MAX_EMAIL
        && !local.is_empty()
        && domain.contains('.')
        && !domain.contains('@')
        && !text.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// The digits the email gives: six by default, up to ten where the service is set to more.
fn is_code(text: &str) -> bool {
    (6..=10).contains(&text.len()) && text.bytes().all(|byte| byte.is_ascii_digit())
}

impl Account {
    /// Asks the service to email a sign-in code to `email`; an address with no account gets
    /// one, made when its code is taken, as on the site.
    pub fn send_code(&self, email: &str) -> Result<(), SignInError> {
        if !is_email(email) {
            return Err(SignInError::NotAnEmail);
        }
        let body = json!({ "email": email, "create_user": true }).to_string();
        let answer = http::post(
            &self.service,
            &self.service.auth("otp"),
            None,
            body.as_bytes(),
        )
        .map_err(|_| SignInError::Unreachable)?;
        match answer.status {
            200..=299 => Ok(()),
            429 if asked_within_the_minute(&answer) => Err(SignInError::JustSent),
            429 => Err(SignInError::TooMany),
            400..=499 => Err(SignInError::NotSent),
            _ => Err(SignInError::Unreachable),
        }
    }

    /// Takes the emailed `code` for a session, saved in place of any other; the plan of
    /// the account signed in before is forgotten.
    pub fn sign_in(&self, email: &str, code: &str, now: SystemTime) -> Result<(), SignInError> {
        if !is_email(email) {
            return Err(SignInError::NotAnEmail);
        }
        if !is_code(code) {
            return Err(SignInError::NotACode);
        }
        #[derive(Serialize)]
        struct VerifyBody<'a> {
            #[serde(rename = "type")]
            kind: &'static str,
            email: &'a str,
            token: &'a str,
        }
        let body = http::json_bytes(&VerifyBody {
            kind: "email",
            email,
            token: code,
        })
        .map_err(|_| SignInError::Unreachable)?;
        let answer = http::post(&self.service, &self.service.auth("verify"), None, &body)
            .map_err(|_| SignInError::Unreachable)?;
        let session = match answer.status {
            200..=299 => session_of(&answer, now).ok_or(SignInError::Unreachable)?,
            429 => return Err(SignInError::TooMany),
            400..=499 => return Err(SignInError::WrongCode),
            _ => return Err(SignInError::Unreachable),
        };
        // After any refresh under way, so the session it saves does not replace this one.
        let _lock = store::lock_refresh(&self.dir).map_err(|_| SignInError::NotSaved)?;
        store::remove(&self.dir, store::PLAN_FILE).map_err(|_| SignInError::NotSaved)?;
        store::save_session(&self.dir, &session).map_err(|_| SignInError::NotSaved)?;
        self.remember_refresh(&session.refresh_token);
        Ok(())
    }
}

/// Whether a `429` from `otp` is the service's one-code-a-minute limit for an address, which
/// says when the next may be asked for ("you can only request this after 47 seconds"), rather
/// than the project's hourly limit on emails.
fn asked_within_the_minute(answer: &Answer) -> bool {
    serde_json::from_slice::<Value>(&answer.body)
        .ok()
        .and_then(|body| body["msg"].as_str().map(str::to_owned))
        .is_some_and(|msg| msg.contains("request this after"))
}

/// The session in a `verify` or `token` answer: the tokens, how long the access token lasts
/// from `now`, and the user it is of.
pub(crate) fn session_of(answer: &Answer, now: SystemTime) -> Option<Session> {
    #[derive(Deserialize)]
    struct SessionAnswer {
        user: SessionUser,
        access_token: String,
        refresh_token: String,
        expires_in: u64,
    }
    impl Drop for SessionAnswer {
        fn drop(&mut self) {
            self.access_token.zeroize();
            self.refresh_token.zeroize();
        }
    }
    #[derive(Deserialize)]
    struct SessionUser {
        email: String,
        id: String,
    }
    let mut parsed: SessionAnswer = serde_json::from_slice(&answer.body).ok()?;
    if parsed.user.email.is_empty()
        || parsed.user.id.is_empty()
        || parsed.access_token.is_empty()
        || parsed.refresh_token.is_empty()
    {
        return None;
    }
    let session = Session {
        email: std::mem::take(&mut parsed.user.email),
        user_id: std::mem::take(&mut parsed.user.id),
        access_token: std::mem::take(&mut parsed.access_token),
        refresh_token: std::mem::take(&mut parsed.refresh_token),
        expires_at: store::unix(now).saturating_add(parsed.expires_in),
    };
    session.holder().map(|_| session)
}
