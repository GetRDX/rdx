//! The RDX account this computer is signed in to, and the app plan gate
//! (`docs/app-plans.md`). App streaming and the agent server come with an entitled Standard or
//! Unlimited subscription of that account; a guest pass does not unlock them.
//!
//! Signing in is the account service's own emailed code, the sign-in the site's magic link
//! makes: no password is ever asked for. The session it gives and the last app plan are two
//! private files of the state directory the caller names. The gate takes the cached plan for
//! five minutes after it was last asked for, and otherwise asks the service's `app-plan`
//! function, refreshing the access token first where it ran out; while the service cannot be
//! reached the cached plan stands until it ends. Anything else locks: no sign-in, a refused
//! sign-in, no plan, a service that cannot be reached with no plan cached, an answer this build
//! does not accept, or a build that names no service or plan key. Nothing here admits a
//! feature by default.
//!
//! The account's signed-in devices are listed and signed out through the service's
//! `account-sessions` function (`sessions`, `docs/account-sessions.md`).
#![forbid(unsafe_code)]

mod app_plan;
mod gate;
mod http;
mod service;
mod sessions;
mod sign_in;
mod store;
mod usage;
mod web_hosts;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use ed25519_dalek::VerifyingKey;
use zeroize::Zeroizing;

pub use app_plan::{AppPlan, Rejected, Tier};
pub use service::{Service, ServiceError};
pub use sessions::{DevicesError, SignedInDevice};
pub use sign_in::SignInError;
pub use usage::GuestUsage;
pub use web_hosts::{WebHostError, WebHostRegistration};

/// The account in a state directory, the service it signs in to, and the key its plans are
/// signed with.
pub struct Account {
    dir: PathBuf,
    service: Service,
    key: VerifyingKey,
    /// The refresh token of the session last given out by `access_token`, `renewed_access_token`
    /// or `sign_in` on this handle, so a following `renewed_access_token` after a 401 deduplicates
    /// under `REFRESH_LOCK` if another process already rotated it.
    last_refresh: Mutex<Option<Zeroizing<String>>>,
}

impl Account {
    pub fn new(dir: PathBuf, service: Service, key: VerifyingKey) -> Self {
        Self {
            dir,
            service,
            key,
            last_refresh: Mutex::new(None),
        }
    }

    pub(crate) fn remember_refresh(&self, token: &str) {
        *self
            .last_refresh
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Zeroizing::new(token.to_owned()));
    }

    pub(crate) fn last_refresh(&self) -> Option<Zeroizing<String>> {
        self.last_refresh
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The account in `dir` of the service and plan key this build was compiled with; a
    /// build without either checks no plan.
    pub fn built_in(dir: PathBuf) -> Result<Self, Lock> {
        let service = Service::built_in().map_err(|_| Lock::NoService)?;
        let bytes = rdx_control::built_in_key().map_err(|_| Lock::NoService)?;
        let key = VerifyingKey::from_bytes(&bytes).map_err(|_| Lock::NoService)?;
        Ok(Self::new(dir, service, key))
    }
}

/// Why a gated feature is locked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lock {
    /// The build names no account service, or no plan key.
    NoService,
    /// No account is signed in here.
    SignedOut,
    /// The saved sign-in was turned down when it was renewed, or cannot be read.
    SignInEnded,
    /// The account holds no entitled Standard or Unlimited subscription.
    NoPlan,
    /// The service was not reached, did not answer in time, or failed.
    Unreachable,
    /// The service answered with something that is not a current plan of this account, signed
    /// with this build's key.
    Unchecked,
}

/// A feature that needs the account, for the owner's sentences.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Feature {
    AppStreaming,
    /// Guest links, whose plans the account is asked for with its access token. Whether the
    /// account holds one is the issuer's answer, not the app plan's.
    GuestLinks,
}

impl Lock {
    /// What the owner reads; `sign_in` is the command that signs in where they read it.
    pub fn owner_sentence(self, feature: Feature, sign_in: &str) -> String {
        use rdx_words::account as words;
        let name = match feature {
            Feature::AppStreaming => words::APP_STREAMING,
            Feature::GuestLinks => return self.guest_link_sentence(sign_in),
        };
        match self {
            Self::NoService => words::no_service(&name.to_lowercase()),
            Self::SignedOut => words::signed_out(name, sign_in),
            Self::SignInEnded => words::sign_in_ended(name, sign_in),
            Self::NoPlan => words::NO_PLAN.to_owned(),
            Self::Unreachable => words::UNREACHABLE.to_owned(),
            Self::Unchecked => words::UNCHECKED.to_owned(),
        }
    }

    /// Why no guest plan could be asked for with the account.
    fn guest_link_sentence(self, sign_in: &str) -> String {
        use rdx_words::guest as words;
        match self {
            Self::NoService => words::ACCOUNT_NO_SERVICE.to_owned(),
            Self::SignedOut => words::account_signed_out(sign_in),
            Self::SignInEnded => words::account_sign_in_ended(sign_in),
            Self::NoPlan => words::PLAN_UNENTITLED.to_owned(),
            Self::Unreachable => words::ACCOUNT_UNREACHABLE.to_owned(),
            Self::Unchecked => words::ACCOUNT_UNCHECKED.to_owned(),
        }
    }
}

/// The email of the account signed in in `dir`, None where none is. Asks nothing.
pub fn signed_in_as(dir: &Path) -> Result<Option<String>, io::ErrorKind> {
    store::read_session(dir)
        .map(|session| session.map(|session| session.email.clone()))
        .map_err(|error| error.kind())
}

/// How long each best-effort sign-out request, and all of them together (a refresh, forgetting
/// this computer's Web Connect host, and ending the session), may take.
const SIGN_OUT_REQUEST: Duration = Duration::from_secs(3);
const SIGN_OUT_TOTAL: Duration = Duration::from_secs(5);

/// Removes the session and the cached plan from `dir`; whether a session was there. Where
/// this build names its `service`, the service is first asked to end this session (only this
/// one: the site's stay signed in), which is not waited on for long and may fail without
/// keeping anything here. A refresh another process has under way ends first, so the session
/// it saves is removed too.
pub fn sign_out(dir: &Path, service: Option<&Service>) -> io::Result<bool> {
    sign_out_with_host(dir, service, None)
}

/// As [`sign_out`], and where `web_host` names this computer's saved Web Connect host id,
/// asks the service's `web-hosts` function to forget it before ending the session so a signed-out
/// computer does not leave an orphaned registration behind.
pub fn sign_out_with_host(
    dir: &Path,
    service: Option<&Service>,
    web_host: Option<&str>,
) -> io::Result<bool> {
    // Only a session can be refreshed; where there is none, nothing is made for a lock.
    let has_session = std::fs::symlink_metadata(dir.join(store::SESSION_FILE)).is_ok();
    let _lock = has_session.then(|| store::lock_refresh(dir)).transpose()?;
    if let (Some(service), Ok(Some(session))) = (service, store::read_session(dir)) {
        end_remote_session(service, session, web_host, SystemTime::now());
    }
    let had_session = store::remove(dir, store::SESSION_FILE)?;
    store::remove(dir, store::PLAN_FILE)?;
    Ok(had_session)
}

enum SignOutRefresh {
    Renewed(store::Session),
    Dead,
    Unreached,
    Transient,
}

fn remaining_within(deadline: Instant) -> Option<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    (!left.is_zero()).then(|| left.min(SIGN_OUT_REQUEST))
}

fn refresh_for_sign_out(
    service: &Service,
    refresh_token: &str,
    now: SystemTime,
    deadline: Instant,
) -> SignOutRefresh {
    let Some(within) = remaining_within(deadline) else {
        return SignOutRefresh::Unreached;
    };
    let Ok(body) = http::refresh_body(refresh_token) else {
        return SignOutRefresh::Unreached;
    };
    let url = service.auth("token?grant_type=refresh_token");
    let Ok(answer) = http::post_within(service, &url, None, &body, within) else {
        return SignOutRefresh::Unreached;
    };
    match answer.status {
        200..=299 => match sign_in::session_of(&answer, now) {
            Some(renewed) => SignOutRefresh::Renewed(renewed),
            None => SignOutRefresh::Transient,
        },
        400 | 401 | 403 => SignOutRefresh::Dead,
        _ => SignOutRefresh::Transient,
    }
}

fn end_remote_session(
    service: &Service,
    mut session: store::Session,
    web_host: Option<&str>,
    now: SystemTime,
) {
    let deadline = Instant::now() + SIGN_OUT_TOTAL;
    let mut refreshed = false;
    if !session.is_fresh_at(now) {
        refreshed = true;
        match refresh_for_sign_out(service, &session.refresh_token, now, deadline) {
            SignOutRefresh::Renewed(renewed) => session = renewed,
            SignOutRefresh::Dead | SignOutRefresh::Unreached => return,
            SignOutRefresh::Transient => {
                if store::unix(now) >= session.expires_at {
                    return;
                }
            }
        }
    }
    if let Some(host) = web_host {
        let Some(within) = remaining_within(deadline) else {
            return;
        };
        match web_hosts::forget_within(service, &session.access_token, host, within) {
            Ok(answer) if answer.status == 401 && !refreshed => {
                refreshed = true;
                match refresh_for_sign_out(service, &session.refresh_token, now, deadline) {
                    SignOutRefresh::Renewed(renewed) => {
                        session = renewed;
                        if let Some(within) = remaining_within(deadline) {
                            if web_hosts::forget_within(
                                service,
                                &session.access_token,
                                host,
                                within,
                            )
                            .is_err()
                            {
                                return;
                            }
                        }
                    }
                    SignOutRefresh::Dead
                    | SignOutRefresh::Unreached
                    | SignOutRefresh::Transient => {
                        return;
                    }
                }
            }
            Err(_) => return,
            Ok(_) => {}
        }
    }
    let Some(within) = remaining_within(deadline) else {
        return;
    };
    let url = service.auth("logout?scope=local");
    let Ok(answer) = http::post_within(service, &url, Some(&session.access_token), b"{}", within)
    else {
        return;
    };
    if answer.status == 401 && !refreshed {
        if let SignOutRefresh::Renewed(renewed) =
            refresh_for_sign_out(service, &session.refresh_token, now, deadline)
        {
            if let Some(within) = remaining_within(deadline) {
                let _ =
                    http::post_within(service, &url, Some(&renewed.access_token), b"{}", within);
            }
        }
    }
}
