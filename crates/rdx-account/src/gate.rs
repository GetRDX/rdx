//! The gate: whether this computer's account holds Standard or Unlimited now.

use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use zeroize::Zeroizing;

use crate::app_plan::AppPlan;
use crate::http;
use crate::sign_in::session_of;
use crate::store::{self, Session};
use crate::{Account, Lock, Service};

/// How long a plan is taken without asking the service again: a computer signed out from
/// elsewhere, or whose subscription ended, is refused at its first check after this.
const RECHECK: Duration = Duration::from_secs(5 * 60);

/// How long one request of a recheck may take, and all of them together (a refresh, the plan,
/// and after a refusal one more of each): the cached plan stands where it runs out, so a check
/// before an agent's tool call is not held up for long while the service is slow.
const RECHECK_REQUEST: Duration = Duration::from_secs(5);
const RECHECK_TOTAL: Duration = Duration::from_secs(15);

#[derive(Clone, Copy)]
struct RecheckLimits {
    request: Duration,
    total: Duration,
}

impl RecheckLimits {
    const DEFAULT: Self = Self {
        request: RECHECK_REQUEST,
        total: RECHECK_TOTAL,
    };
}

/// A recheck's total deadline and per-request cap.
#[derive(Clone, Copy)]
struct Budget {
    deadline: Instant,
    request: Duration,
}

/// When this process last asked for the plan of each account folder, whatever came of it, so
/// a service that cannot be reached is asked at most once in [`RECHECK`] here too.
static ASKED: Mutex<Vec<(PathBuf, SystemTime)>> = Mutex::new(Vec::new());

impl Account {
    /// The account's plan at `now`. A cached plan is taken for five minutes after it was last
    /// asked for; after that the service is asked again with a fresh access token, and the
    /// plan it gives is cached. While the service cannot be reached, or answers what this build
    /// does not accept, or does not answer within [`RECHECK_TOTAL`], the cached plan stands
    /// until it ends; a sign-in the service turns down, or an account with no subscription,
    /// ends it. Only a plan this key signed for this
    /// account, ending after `now`, is ever kept or taken.
    pub fn plan(&self, now: SystemTime) -> Result<AppPlan, Lock> {
        self.plan_within(now, RecheckLimits::DEFAULT)
    }

    fn plan_within(&self, now: SystemTime, limits: RecheckLimits) -> Result<AppPlan, Lock> {
        let session = read_session(&self.dir)?;
        let holder = session.holder().ok_or(Lock::SignInEnded)?;
        let cached = store::read_plan(&self.dir)
            .and_then(|bytes| AppPlan::verify(&bytes, &self.key).ok())
            .filter(|plan| plan.holder() == &holder && plan.holds_at(now));
        let Some(cached) = cached else {
            return self.asked_plan(session, now, None);
        };
        if !self.claims_recheck(now) {
            return Ok(cached);
        }
        let budget = Budget {
            deadline: Instant::now() + limits.total,
            request: limits.request,
        };
        match self.asked_plan(session, now, Some(budget)) {
            Err(Lock::Unreachable | Lock::Unchecked) => Ok(cached),
            answer => answer,
        }
    }

    /// Whether the plan is due to be asked for at `now`: five minutes after it was saved and
    /// after this process last asked, each that is known. A caller it is due for claims it, so
    /// the process's other checks take the cached plan meanwhile. Either time being recent is
    /// enough to wait, so a saved time ahead of the clock does not ask at every check.
    fn claims_recheck(&self, now: SystemTime) -> bool {
        let mut asked = ASKED.lock().unwrap_or_else(PoisonError::into_inner);
        let index = asked.iter().position(|(dir, _)| *dir == self.dir);
        let saved = store::plan_saved_at(&self.dir);
        let last_asked = index.map(|index| asked[index].1);
        if [saved, last_asked]
            .into_iter()
            .flatten()
            .any(|last| !is_due(last, now))
        {
            return false;
        }
        match index {
            Some(index) => asked[index].1 = now,
            None => asked.push((self.dir.clone(), now)),
        }
        true
    }

    /// The plan the service gives for `session` now. A sign-in it turned down, or an account
    /// it gives no plan, forgets the cached plan, so it is not taken while the service cannot
    /// be reached. A `budget` bounds a recheck's requests; a first ask has none.
    fn asked_plan(
        &self,
        session: Session,
        now: SystemTime,
        budget: Option<Budget>,
    ) -> Result<AppPlan, Lock> {
        let asked = self.ask_plan(session, now, budget);
        if matches!(asked, Err(Lock::SignInEnded | Lock::NoPlan)) {
            self.forget_plan();
        }
        asked
    }

    fn ask_plan(
        &self,
        session: Session,
        now: SystemTime,
        budget: Option<Budget>,
    ) -> Result<AppPlan, Lock> {
        let session = self.fresh(session, now, budget)?;
        let (session, bytes) = match self.ask(&session, budget)? {
            Some(bytes) => (session, bytes),
            // Turned down before it ran out here, as after it was revoked or where this
            // computer's clock is behind: one refresh, and then the service's answer stands.
            None => {
                let session = self.refresh_within(session, now, budget)?;
                let bytes = self.ask(&session, budget)?.ok_or(Lock::SignInEnded)?;
                (session, bytes)
            }
        };
        let holder = session.holder().ok_or(Lock::SignInEnded)?;
        let plan = AppPlan::verify(&bytes, &self.key)
            .ok()
            .filter(|plan| plan.holder() == &holder && plan.holds_at(now))
            .ok_or(Lock::Unchecked)?;
        // A plan that cannot be cached is still this account's now; the next check asks again.
        let _cached = store::save_plan(&self.dir, &bytes);
        Ok(plan)
    }

    /// The signed-in account's access token, still good a minute after `now`: the saved one,
    /// or the one a refresh gives where it runs out by then, which is kept. For a service that
    /// takes the token itself; nothing here keeps or logs it.
    pub fn access_token(&self, now: SystemTime) -> Result<Zeroizing<String>, Lock> {
        let session = self.fresh_session(now, None)?;
        self.remember_refresh(&session.refresh_token);
        Ok(Zeroizing::new(session.access_token.clone()))
    }

    /// A new access token, refreshed although the saved one may not have run out yet: for a
    /// service that turned the saved one down, as after it was revoked or where this
    /// computer's clock is behind.
    pub fn renewed_access_token(&self, now: SystemTime) -> Result<Zeroizing<String>, Lock> {
        let stale = match self.last_refresh() {
            Some(token) => token,
            None => Zeroizing::new(read_session(&self.dir)?.refresh_token.clone()),
        };
        let session = self.refresh_token(&stale, now, None)?;
        self.remember_refresh(&session.refresh_token);
        Ok(Zeroizing::new(session.access_token.clone()))
    }

    /// The saved session, or the one a refresh gives where its access token runs out by `now`.
    pub(crate) fn fresh_session(
        &self,
        now: SystemTime,
        deadline: Option<Instant>,
    ) -> Result<Session, Lock> {
        let budget = deadline.map(|deadline| Budget {
            deadline,
            request: RECHECK_REQUEST,
        });
        self.fresh(read_session(&self.dir)?, now, budget)
    }

    /// `session`, or the one a refresh gives where its access token runs out by `now`.
    fn fresh(
        &self,
        session: Session,
        now: SystemTime,
        budget: Option<Budget>,
    ) -> Result<Session, Lock> {
        if session.is_fresh_at(now) {
            return Ok(session);
        }
        self.refresh_within(session, now, budget)
    }

    /// A session to use in place of `stale`, saved. The service takes each refresh token back
    /// once it is used, so a refresh runs under the refresh lock, after reading the session
    /// again: where another process has replaced `stale` with one still fresh, that one is
    /// taken and no refresh is made. A lock that cannot be taken says nothing of the sign-in.
    pub(crate) fn refresh(
        &self,
        stale: Session,
        now: SystemTime,
        deadline: Option<Instant>,
    ) -> Result<Session, Lock> {
        let budget = deadline.map(|deadline| Budget {
            deadline,
            request: RECHECK_REQUEST,
        });
        self.refresh_within(stale, now, budget)
    }

    fn refresh_within(
        &self,
        stale: Session,
        now: SystemTime,
        budget: Option<Budget>,
    ) -> Result<Session, Lock> {
        self.refresh_token(&stale.refresh_token, now, budget)
    }

    fn refresh_token(
        &self,
        stale_refresh_token: &str,
        now: SystemTime,
        budget: Option<Budget>,
    ) -> Result<Session, Lock> {
        let _lock = store::lock_refresh(&self.dir).map_err(|_| Lock::Unreachable)?;
        let session = read_session(&self.dir)?;
        if session.refresh_token != stale_refresh_token && session.is_fresh_at(now) {
            return Ok(session);
        }
        let body = http::refresh_body(&session.refresh_token).map_err(|_| Lock::Unreachable)?;
        let url = self.service.auth("token?grant_type=refresh_token");
        let answer = post(&self.service, &url, None, &body, budget)?;
        let renewed = match answer.status {
            200..=299 => session_of(&answer, now).ok_or(Lock::Unchecked)?,
            // The service's judgement of the refresh token; any other answer (a timeout, a
            // conflict, its rate limit, a fault) says nothing of the sign-in.
            400 | 401 | 403 => {
                self.forget_plan();
                return Err(Lock::SignInEnded);
            }
            _ => return Err(Lock::Unreachable),
        };
        // The service took the old refresh token back, so only the new one may be used again.
        store::save_session(&self.dir, &renewed).map_err(|_| Lock::SignInEnded)?;
        Ok(renewed)
    }

    /// Removes the cached plan of a sign-in that ended. One that cannot be removed is asked
    /// for again at the next check, which the service turns down again.
    fn forget_plan(&self) {
        let _removed = store::remove(&self.dir, store::PLAN_FILE);
    }

    /// The service's `app-plan` answer for `session`'s access token; None where the service
    /// turned the token down.
    fn ask(
        &self,
        session: &Session,
        budget: Option<Budget>,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, Lock> {
        let url = self.service.function("app-plan");
        let bearer = Some(session.access_token.as_str());
        let answer = post(&self.service, &url, bearer, b"", budget)?;
        match answer.status {
            200 => Ok(Some(answer.body)),
            403 => Err(Lock::NoPlan),
            401 => Ok(None),
            _ => Err(Lock::Unreachable),
        }
    }
}

/// Whether a plan last asked for at `last` is to be asked for again at `now`. A `last` more
/// than that ahead of `now` is a clock that moved back, and is asked again too.
fn is_due(last: SystemTime, now: SystemTime) -> bool {
    match now.duration_since(last) {
        Ok(age) => age >= RECHECK,
        Err(ahead) => ahead.duration() >= RECHECK,
    }
}

/// POSTs to `service`: with the client's own limits, or, before a recheck's `budget`, within
/// what is left of its total deadline and at most its per-request cap. A deadline that has
/// passed sends nothing.
fn post(
    service: &Service,
    url: &str,
    bearer: Option<&str>,
    body: &[u8],
    budget: Option<Budget>,
) -> Result<http::Answer, Lock> {
    let answer = match budget {
        None => http::post(service, url, bearer, body),
        Some(budget) => {
            let left = budget.deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Lock::Unreachable);
            }
            http::post_within(service, url, bearer, body, left.min(budget.request))
        }
    };
    answer.map_err(|_| Lock::Unreachable)
}

/// The saved session; a missing one is no sign-in, and one that cannot be read has ended.
fn read_session(dir: &std::path::Path) -> Result<Session, Lock> {
    match store::read_session(dir) {
        Ok(Some(session)) => Ok(session),
        Ok(None) => Err(Lock::SignedOut),
        Err(_) => Err(Lock::SignInEnded),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::thread;

    use ed25519_dalek::{Signer, SigningKey};
    use rdx_devices::state_file::test_support::TempDir;
    use serde_json::{json, Value};

    use crate::Tier;

    const ANON: &str = "sb_publishable_test-key-0123456789";
    const EMAIL: &str = "owner@example.com";
    const USER: &str = "00112233-4455-6677-8899-aabbccddeeff";
    const HOLDER: [u8; 16] = [
        0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee,
        0xff,
    ];
    const SEED: [u8; 32] = [0x07; 32];
    const HOUR: Duration = Duration::from_secs(3600);
    const MINUTE: Duration = Duration::from_secs(60);

    struct Reply {
        status: u16,
        kind: &'static str,
        bytes: Vec<u8>,
    }

    fn json_reply(status: u16, body: Value) -> Reply {
        Reply {
            status,
            kind: "application/json",
            bytes: body.to_string().into_bytes(),
        }
    }

    fn plan_reply(bytes: Vec<u8>) -> Reply {
        Reply {
            status: 200,
            kind: "application/octet-stream",
            bytes,
        }
    }

    fn session(access: &str, refresh: &str, expires_in: u64) -> Value {
        json!({
            "access_token": access,
            "token_type": "bearer",
            "expires_in": expires_in,
            "refresh_token": refresh,
            "user": { "id": USER, "email": EMAIL },
        })
    }

    fn plan_for(now: SystemTime, life: Duration, tier: u8) -> Vec<u8> {
        let channel = match rdx_protocol::CHANNEL {
            "development" => 1,
            _ => 2,
        };
        let end = (now + life)
            .duration_since(SystemTime::UNIX_EPOCH)
            .expect("after 1970")
            .as_secs();
        let mut body = b"RDX-APP-PLAN/1\0".to_vec();
        body.push(channel);
        body.push(tier);
        body.extend_from_slice(&end.to_be_bytes());
        body.extend_from_slice(&HOLDER);
        let signature = SigningKey::from_bytes(&SEED).sign(&body);
        body.extend_from_slice(&signature.to_bytes());
        body
    }

    fn start_server(
        answer: impl Fn(&str, Option<&str>, &Value) -> Reply + Send + Sync + 'static,
    ) -> String {
        let answer = Arc::new(answer);
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let address = listener.local_addr().expect("address");
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                let answer = Arc::clone(&answer);
                thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                    let mut writer = stream;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            return;
                        }
                        let target = line
                            .split_whitespace()
                            .nth(1)
                            .unwrap_or_default()
                            .to_owned();
                        let (mut length, mut authorization) = (0usize, None);
                        loop {
                            let mut header = String::new();
                            if reader.read_line(&mut header).unwrap_or(0) == 0 {
                                return;
                            }
                            let header = header.trim_end();
                            if header.is_empty() {
                                break;
                            }
                            if let Some((name, value)) = header.split_once(':') {
                                match name.to_ascii_lowercase().as_str() {
                                    "content-length" => length = value.trim().parse().unwrap_or(0),
                                    "authorization" => {
                                        authorization = Some(value.trim().to_owned())
                                    }
                                    _ => {}
                                }
                            }
                        }
                        let mut body = vec![0; length];
                        if reader.read_exact(&mut body).is_err() {
                            return;
                        }
                        let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
                        let reply = answer(&target, authorization.as_deref(), &body);
                        let head = format!(
                            "HTTP/1.1 {} X\r\ncontent-type: {}\r\ncontent-length: {}\r\n\r\n",
                            reply.status,
                            reply.kind,
                            reply.bytes.len()
                        );
                        if writer.write_all(head.as_bytes()).is_err()
                            || writer.write_all(&reply.bytes).is_err()
                        {
                            return;
                        }
                    }
                });
            }
        });
        format!("http://{address}")
    }

    fn account_at(dir: PathBuf, url: &str) -> Account {
        let service = Service::new(url, ANON).expect("a loopback service");
        let key = SigningKey::from_bytes(&SEED).verifying_key();
        Account::new(dir, service, key)
    }

    /// A recheck that has a cached plan to fall back on waits at most `limits.request` for each
    /// answer, and `limits.total` for all of them; the cached plan stands where it ran out. A
    /// first ask, with nothing cached, waits past `limits.request` for a slow answer.
    #[test]
    fn a_recheck_is_cut_short_where_the_service_is_slow_and_a_first_ask_is_not() {
        assert_eq!(RECHECK_REQUEST, Duration::from_secs(5));
        assert_eq!(RECHECK_TOTAL, Duration::from_secs(15));
        let limits = RecheckLimits {
            request: Duration::from_millis(500),
            total: Duration::from_millis(1100),
        };

        let has_answered = AtomicBool::new(false);
        let slow_url = start_server(move |target, _, _| match target {
            "/auth/v1/verify" => json_reply(200, session("access-1", "refresh-1", 3600)),
            "/functions/v1/app-plan" => {
                thread::sleep(Duration::from_millis(650));
                let tier = if has_answered.swap(true, Ordering::SeqCst) {
                    1
                } else {
                    2
                };
                plan_reply(plan_for(SystemTime::now(), HOUR, tier))
            }
            _ => json_reply(404, json!({})),
        });
        let dir = TempDir::new();
        let now = SystemTime::now();
        let first = account_at(dir.0.clone(), &slow_url);
        first.sign_in(EMAIL, "123456", now).expect("signed in");
        let tier = |at| first.plan_within(at, limits).map(|plan| plan.tier());
        assert_eq!(tier(now), Ok(Tier::Unlimited), "a first ask waits");
        assert_eq!(
            tier(now + MINUTE * 6),
            Ok(Tier::Unlimited),
            "the slow answer was not waited for"
        );

        // Four answers of 300 ms each (well under the 500 ms per-request cap, but exceeding the
        // 1100 ms total recheck cap): refresh, refusal of the new token, second refresh, and plan.
        let fast_url = start_server(|target, _, _| match target {
            "/auth/v1/verify" => json_reply(200, session("access-1", "refresh-1", 120)),
            "/functions/v1/app-plan" => plan_reply(plan_for(SystemTime::now(), HOUR, 2)),
            _ => json_reply(404, json!({})),
        });
        let dir = TempDir::new();
        let seeded = account_at(dir.0.clone(), &fast_url);
        seeded.sign_in(EMAIL, "123456", now).expect("signed in");
        assert!(seeded.plan_within(now, limits).is_ok());

        let completed = Arc::new(AtomicUsize::new(0));
        let completed_in_server = Arc::clone(&completed);
        let chain_url = start_server(move |target, authorization, body| {
            thread::sleep(Duration::from_millis(300));
            completed_in_server.fetch_add(1, Ordering::SeqCst);
            let refresh = "/auth/v1/token?grant_type=refresh_token";
            match (target, authorization) {
                (t, _) if t == refresh && body["refresh_token"] == "refresh-1" => {
                    json_reply(200, session("access-2", "refresh-2", 3600))
                }
                (t, _) if t == refresh => json_reply(200, session("access-3", "refresh-3", 3600)),
                (_, Some("Bearer access-3")) => plan_reply(plan_for(SystemTime::now(), HOUR, 1)),
                _ => json_reply(401, json!({ "msg": "Invalid JWT" })),
            }
        });
        let chained = account_at(dir.0.clone(), &chain_url);
        assert_eq!(
            chained
                .plan_within(now + MINUTE * 6, limits)
                .map(|plan| plan.tier()),
            Ok(Tier::Unlimited),
            "the chain was cut short"
        );
        assert!(
            completed.load(Ordering::SeqCst) >= 2,
            "individual requests under the per-request cap should complete before total cap fires"
        );
    }
}
