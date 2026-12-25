//! The plan gate (`docs/app-plans.md`, "The gate"): a cached plan while it lasts, else the
//! service is asked with a fresh access token, and anything else locks.

mod common;

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use common::{
    account, app_plan, channel, json_reply, plan_for, plan_reply, session, unix, FakeService,
    Reply, Seen, EMAIL, HOLDER, SEED,
};
use rdx_account::{Lock, Tier};
use rdx_devices::state_file::test_support::TempDir;
use serde_json::json;

const HOUR: Duration = Duration::from_secs(3600);
const MINUTE: Duration = Duration::from_secs(60);

/// A service that signs in with any code, giving tokens that last `expires_in`, refreshes to
/// `access-2`, and answers `app-plan` with `plan`.
fn service(expires_in: u64, plan: impl Fn(&Seen) -> Reply + Send + Sync + 'static) -> FakeService {
    FakeService::start(move |seen| match seen.target.as_str() {
        "/auth/v1/verify" => json_reply(200, session("access-1", "refresh-1", expires_in)),
        "/auth/v1/token?grant_type=refresh_token" if seen.body["refresh_token"] == "refresh-1" => {
            json_reply(200, session("access-2", "refresh-2", 3600))
        }
        "/auth/v1/token?grant_type=refresh_token" => {
            json_reply(400, json!({ "error_code": "refresh_token_not_found" }))
        }
        "/functions/v1/app-plan" => plan(seen),
        _ => json_reply(404, json!({})),
    })
}

fn signed_in(fake: &FakeService, dir: &TempDir, now: SystemTime) -> rdx_account::Account {
    let account = account(dir.0.clone(), &fake.url());
    account.sign_in(EMAIL, "123456", now).expect("signed in");
    fake.drain();
    account
}

/// The targets asked, in order.
fn asked(fake: &FakeService) -> Vec<String> {
    fake.drain().into_iter().map(|seen| seen.target).collect()
}

#[test]
fn no_sign_in_locks_without_asking_anything() {
    let fake = service(3600, |_| plan_reply(Vec::new()));
    let dir = TempDir::new();
    let account = account(dir.0.clone(), &fake.url());
    assert_eq!(account.plan(SystemTime::now()).err(), Some(Lock::SignedOut));
    assert!(asked(&fake).is_empty());
}

/// The plan is asked for with the access token, and kept: the next check within five minutes
/// asks nothing, one after that asks again, and once the plan ends it is not taken.
#[test]
fn a_plan_is_kept_for_five_minutes_then_asked_for_again() {
    let fake = service(3600, |_| plan_reply(plan_for(SystemTime::now(), HOUR, 2)));
    let dir = TempDir::new();
    let now = SystemTime::now();
    let account = signed_in(&fake, &dir, now);
    let plan = account.plan(now).expect("a plan");
    assert_eq!(plan.tier(), Tier::Unlimited);
    let seen = fake.drain();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].target, "/functions/v1/app-plan");
    assert_eq!(seen[0].authorization.as_deref(), Some("Bearer access-1"));
    assert!(account.plan(now + MINUTE * 4).is_ok());
    assert!(asked(&fake).is_empty(), "the cached plan was used");
    assert!(account.plan(now + MINUTE * 6).is_ok());
    assert_eq!(asked(&fake), ["/functions/v1/app-plan"]);
    assert!(account.plan(now + MINUTE * 10).is_ok());
    assert!(
        asked(&fake).is_empty(),
        "asked at most once in five minutes"
    );
    // Two hours on, the plan has ended and so has the access token.
    assert!(account.plan(now + HOUR * 2).is_err(), "a plan that ended");
    assert_eq!(
        asked(&fake),
        [
            "/auth/v1/token?grant_type=refresh_token",
            "/functions/v1/app-plan"
        ]
    );
}

/// A computer signed out from elsewhere: once its plan is five minutes old the service turns
/// its token down, and its refresh, and the sign-in ends; so does a subscription that ended.
/// The cached plan goes with it, so it is not taken while the service cannot be reached.
#[test]
fn a_definite_refusal_after_five_minutes_ends_the_cached_plan() {
    let signed_out = || {
        FakeService::start(|seen| match seen.target.as_str() {
            "/auth/v1/token?grant_type=refresh_token" => {
                json_reply(400, json!({ "error_code": "session_not_found" }))
            }
            _ => json_reply(401, json!({ "error": "signed_out" })),
        })
    };
    let unentitled = || FakeService::start(|_| json_reply(403, json!({ "error": "unentitled" })));
    let refusals: [(fn() -> FakeService, Lock); 2] =
        [(signed_out, Lock::SignInEnded), (unentitled, Lock::NoPlan)];
    for (refusing, lock) in refusals {
        let fake = service(3600, |_| plan_reply(plan_for(SystemTime::now(), HOUR, 1)));
        let dir = TempDir::new();
        let now = SystemTime::now();
        assert!(signed_in(&fake, &dir, now).plan(now).is_ok());
        let refusing = refusing();
        let refused = account(dir.0.clone(), &refusing.url());
        assert!(
            refused.plan(now + MINUTE).is_ok(),
            "{lock:?}: not yet asked"
        );
        assert!(refusing.drain().is_empty());
        assert_eq!(refused.plan(now + MINUTE * 6).err(), Some(lock));
        let offline = account(dir.0.clone(), &closed_url());
        assert_eq!(
            offline.plan(now + MINUTE * 7).err(),
            Some(Lock::Unreachable),
            "{lock:?}: the plan was forgotten"
        );
    }
}

/// A service that cannot be reached, or answers what is not a plan (a fault, a plan of
/// another key or of another account), leaves the cached plan standing while it lasts, and
/// is asked again only five minutes after that try.
#[test]
fn a_recheck_that_fails_keeps_the_cached_plan_and_waits_five_minutes() {
    let end = unix(SystemTime::now() + HOUR);
    let answers = [
        json_reply(503, json!({ "error": "unavailable" })),
        plan_reply(app_plan(&[8; 32], channel(), 1, end, &HOLDER)),
        plan_reply(app_plan(&SEED, channel(), 1, end, &[9; 16])),
    ];
    for answer in answers {
        let fake = service(3600, |_| plan_reply(plan_for(SystemTime::now(), HOUR, 2)));
        let dir = TempDir::new();
        let now = SystemTime::now();
        assert!(signed_in(&fake, &dir, now).plan(now).is_ok());
        let answer = Arc::new(answer);
        let busy = FakeService::start(move |_| Reply {
            status: answer.status,
            kind: answer.kind,
            bytes: answer.bytes.clone(),
        });
        let failing = account(dir.0.clone(), &busy.url());
        let tier = |at| failing.plan(at).map(|plan| plan.tier());
        assert_eq!(tier(now + MINUTE * 6), Ok(Tier::Unlimited));
        assert_eq!(asked(&busy), ["/functions/v1/app-plan"]);
        assert_eq!(tier(now + MINUTE * 8), Ok(Tier::Unlimited));
        assert!(
            asked(&busy).is_empty(),
            "not asked again within five minutes"
        );
        assert_eq!(tier(now + MINUTE * 12), Ok(Tier::Unlimited));
        assert_eq!(asked(&busy), ["/functions/v1/app-plan"]);
        let offline = account(dir.0.clone(), &closed_url());
        assert_eq!(
            offline.plan(now + MINUTE * 18).map(|plan| plan.tier()),
            Ok(Tier::Unlimited)
        );
    }
}

/// A cached plan whose file says it was saved ahead of now, as after the clock moved back, is
/// asked for again, but still at most once in five minutes while the service fails.
#[test]
fn a_plan_saved_ahead_of_the_clock_is_asked_for_at_most_once_in_five_minutes() {
    let fake = service(3600, |_| plan_reply(plan_for(SystemTime::now(), HOUR, 2)));
    let dir = TempDir::new();
    let now = SystemTime::now();
    assert!(signed_in(&fake, &dir, now).plan(now).is_ok());
    std::fs::File::options()
        .write(true)
        .open(dir.0.join("app-plan"))
        .and_then(|file| file.set_modified(now + HOUR))
        .expect("the plan's time moved ahead");
    let busy = FakeService::start(|_| json_reply(503, json!({ "error": "unavailable" })));
    let failing = account(dir.0.clone(), &busy.url());
    let tier = |at| failing.plan(at).map(|plan| plan.tier());
    assert_eq!(tier(now), Ok(Tier::Unlimited));
    assert_eq!(asked(&busy), ["/functions/v1/app-plan"]);
    assert_eq!(tier(now + MINUTE), Ok(Tier::Unlimited));
    assert!(
        asked(&busy).is_empty(),
        "not asked again within five minutes"
    );
}

/// A refresh lock that cannot be taken is that the plan could not be checked, not that the
/// sign-in ended: the session and the sign-in stay.
#[test]
fn a_refresh_lock_that_cannot_be_taken_is_unreachable() {
    let fake = service(60, |_| plan_reply(plan_for(SystemTime::now(), HOUR, 1)));
    let dir = TempDir::new();
    let now = SystemTime::now();
    let account = signed_in(&fake, &dir, now);
    let lock = dir.0.join("account-session.lock");
    std::fs::remove_file(&lock).expect("the lock file removed");
    std::fs::create_dir(&lock).expect("a folder where the lock goes");
    let later = now + Duration::from_secs(120);
    assert_eq!(account.plan(later).err(), Some(Lock::Unreachable));
    std::fs::remove_dir(&lock).expect("the folder removed");
    assert_eq!(
        account.plan(later).map(|plan| plan.tier()),
        Ok(Tier::Standard)
    );
}

/// An address on this computer where nothing answers.
fn closed_url() -> String {
    let closed = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);
    url
}

/// An access token that has run out is refreshed first, and the new session is kept; a
/// refresh the service turns down ends the sign-in.
#[test]
fn an_expired_token_is_refreshed_and_a_refused_refresh_ends_the_sign_in() {
    let fake = service(60, |seen| match seen.authorization.as_deref() {
        Some("Bearer access-2") => plan_reply(plan_for(SystemTime::now(), HOUR, 1)),
        _ => json_reply(401, json!({ "msg": "Invalid JWT" })),
    });
    let dir = TempDir::new();
    let now = SystemTime::now();
    let account = signed_in(&fake, &dir, now);
    let later = now + Duration::from_secs(120);
    assert_eq!(
        account.plan(later).map(|plan| plan.tier()),
        Ok(Tier::Standard)
    );
    let seen = fake.drain();
    assert_eq!(seen[0].target, "/auth/v1/token?grant_type=refresh_token");
    assert_eq!(seen[0].body, json!({ "refresh_token": "refresh-1" }));
    assert_eq!(seen[1].authorization.as_deref(), Some("Bearer access-2"));

    // A service that no longer takes the refresh token, as after it was revoked.
    let refused =
        FakeService::start(|_| json_reply(400, json!({ "error_code": "refresh_token_not_found" })));
    let ended = TempDir::new();
    signed_in(&fake, &ended, now);
    let other = common::account(ended.0.clone(), &refused.url());
    assert_eq!(other.plan(later).err(), Some(Lock::SignInEnded));
}

#[test]
fn an_account_without_a_subscription_has_no_plan_and_nothing_is_cached() {
    let fake = service(3600, |_| json_reply(403, json!({ "error": "unentitled" })));
    let dir = TempDir::new();
    let now = SystemTime::now();
    let account = signed_in(&fake, &dir, now);
    assert_eq!(account.plan(now).err(), Some(Lock::NoPlan));
    assert_eq!(account.plan(now).err(), Some(Lock::NoPlan));
    assert_eq!(asked(&fake).len(), 2, "a refusal is not kept");
}

/// A fault of the service, or none answering, is that it could not be checked; an answer that
/// is not a plan for this account, of this key, still going, is that it was not accepted.
#[test]
fn a_fault_or_an_answer_that_is_no_plan_for_this_account_locks() {
    let now = SystemTime::now();
    let end = unix(now + HOUR);
    let answers = [
        (json_reply(500, json!({ "error": "db" })), Lock::Unreachable),
        (plan_reply(b"not a plan".to_vec()), Lock::Unchecked),
        (
            plan_reply(app_plan(&[8; 32], channel(), 1, end, &HOLDER)),
            Lock::Unchecked,
        ),
        (
            plan_reply(app_plan(&SEED, channel(), 1, end, &[9; 16])),
            Lock::Unchecked,
        ),
        (
            plan_reply(plan_for(now - HOUR * 2, HOUR, 1)),
            Lock::Unchecked,
        ),
    ];
    for (reply, lock) in answers {
        let reply = Arc::new(reply);
        let fake = service(3600, move |_| Reply {
            status: reply.status,
            kind: reply.kind,
            bytes: reply.bytes.clone(),
        });
        let dir = TempDir::new();
        let account = signed_in(&fake, &dir, now);
        assert_eq!(account.plan(now).err(), Some(lock));
        assert_eq!(account.plan(now).err(), Some(lock));
        assert_eq!(asked(&fake).len(), 2, "{lock:?} is not kept");
    }
    let dir = TempDir::new();
    let fake = service(3600, |_| plan_reply(Vec::new()));
    signed_in(&fake, &dir, now);
    drop(fake);
    let closed = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);
    let offline = account(dir.0.clone(), &url);
    assert_eq!(offline.plan(now).err(), Some(Lock::Unreachable));
}

/// A token the service turns down before it ran out here, as after it was revoked or where
/// this computer's clock is behind, is refreshed once and the plan asked again; a second
/// refusal ends the sign-in, without a second refresh.
#[test]
fn a_turned_down_token_is_refreshed_once_before_the_sign_in_ends() {
    let fake = service(3600, |seen| match seen.authorization.as_deref() {
        Some("Bearer access-2") => plan_reply(plan_for(SystemTime::now(), HOUR, 1)),
        _ => json_reply(401, json!({ "msg": "Invalid JWT" })),
    });
    let dir = TempDir::new();
    let now = SystemTime::now();
    let account = signed_in(&fake, &dir, now);
    assert_eq!(
        account.plan(now).map(|plan| plan.tier()),
        Ok(Tier::Standard)
    );
    assert_eq!(
        asked(&fake),
        [
            "/functions/v1/app-plan",
            "/auth/v1/token?grant_type=refresh_token",
            "/functions/v1/app-plan"
        ]
    );

    let never = service(3600, |_| json_reply(401, json!({ "msg": "Invalid JWT" })));
    let dir = TempDir::new();
    let account = signed_in(&never, &dir, now);
    assert_eq!(account.plan(now).err(), Some(Lock::SignInEnded));
    assert_eq!(
        asked(&never),
        [
            "/functions/v1/app-plan",
            "/auth/v1/token?grant_type=refresh_token",
            "/functions/v1/app-plan"
        ]
    );
}

/// A refresh the service did not get to answer (a timeout, a conflict, a request it could
/// not process, its rate limit, a fault) is that the plan could not be checked, and the sign-in stays: the next check refreshes with it.
#[test]
fn a_refresh_that_is_rate_limited_or_fails_is_unreachable_and_keeps_the_sign_in() {
    let now = SystemTime::now();
    let later = now + Duration::from_secs(120);
    for status in [408, 409, 422, 429, 500, 503] {
        let fake = service(60, |_| plan_reply(plan_for(SystemTime::now(), HOUR, 1)));
        let dir = TempDir::new();
        signed_in(&fake, &dir, now);
        let busy = FakeService::start(move |_| json_reply(status, json!({ "msg": "busy" })));
        let refused = account(dir.0.clone(), &busy.url());
        assert_eq!(
            refused.plan(later).err(),
            Some(Lock::Unreachable),
            "{status}"
        );
        let again = account(dir.0.clone(), &fake.url());
        assert_eq!(
            again.plan(later).map(|plan| plan.tier()),
            Ok(Tier::Standard)
        );
    }
}

/// Two processes whose access token ran out check at once. The service takes each refresh
/// token once, so only one may refresh: the other waits for it and takes the session it saved.
#[test]
fn concurrent_checks_refresh_once_and_both_take_the_new_session() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let is_taken = Arc::new(AtomicBool::new(false));
    let fake = FakeService::start(move |seen| match seen.target.as_str() {
        "/auth/v1/verify" => json_reply(200, session("access-1", "refresh-1", 60)),
        "/auth/v1/token?grant_type=refresh_token"
            if seen.body["refresh_token"] == "refresh-1"
                && !is_taken.swap(true, Ordering::SeqCst) =>
        {
            // Long enough for the other check to read the old session and want to refresh.
            std::thread::sleep(Duration::from_millis(500));
            json_reply(200, session("access-2", "refresh-2", 3600))
        }
        "/auth/v1/token?grant_type=refresh_token" => {
            json_reply(400, json!({ "error_code": "refresh_token_already_used" }))
        }
        "/functions/v1/app-plan" if seen.authorization.as_deref() == Some("Bearer access-2") => {
            plan_reply(plan_for(SystemTime::now(), HOUR, 2))
        }
        _ => json_reply(401, json!({ "msg": "Invalid JWT" })),
    });
    let dir = TempDir::new();
    let now = SystemTime::now();
    signed_in(&fake, &dir, now);
    let later = now + Duration::from_secs(120);
    let start = Arc::new(std::sync::Barrier::new(2));
    let checks: Vec<_> = (0..2)
        .map(|_| {
            let (dir, url, start) = (dir.0.clone(), fake.url(), Arc::clone(&start));
            std::thread::spawn(move || {
                let account = account(dir, &url);
                start.wait();
                account.plan(later).map(|plan| plan.tier())
            })
        })
        .collect();
    for check in checks {
        assert_eq!(check.join().expect("a check"), Ok(Tier::Unlimited));
    }
    let refreshes = asked(&fake)
        .into_iter()
        .filter(|target| target.starts_with("/auth/v1/token"))
        .count();
    assert_eq!(refreshes, 1);
}

/// A sign-out while another process refreshes waits for that refresh, so the session it
/// saves is not left behind as a sign-in after the sign-out.
#[test]
fn a_sign_out_during_a_refresh_stays_signed_out() {
    let (refreshing, has_begun) = std::sync::mpsc::channel();
    let refreshing = std::sync::Mutex::new(refreshing);
    let fake = FakeService::start(move |seen| match seen.target.as_str() {
        "/auth/v1/verify" => json_reply(200, session("access-1", "refresh-1", 60)),
        "/auth/v1/token?grant_type=refresh_token" => {
            let _ = refreshing.lock().expect("signal").send(());
            std::thread::sleep(Duration::from_millis(500));
            json_reply(200, session("access-2", "refresh-2", 3600))
        }
        "/functions/v1/app-plan" => plan_reply(plan_for(SystemTime::now(), HOUR, 2)),
        _ => json_reply(200, json!({})),
    });
    let dir = TempDir::new();
    let now = SystemTime::now();
    signed_in(&fake, &dir, now);
    let later = now + Duration::from_secs(120);
    let check = {
        let (dir, url) = (dir.0.clone(), fake.url());
        std::thread::spawn(move || account(dir, &url).plan(later).map(|plan| plan.tier()))
    };
    has_begun
        .recv_timeout(Duration::from_secs(5))
        .expect("a refresh");
    assert_eq!(rdx_account::sign_out(&dir.0, None).ok(), Some(true));
    assert_eq!(check.join().expect("the check"), Ok(Tier::Unlimited));
    assert_eq!(rdx_account::signed_in_as(&dir.0), Ok(None));
}
