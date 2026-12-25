//! The signed-in account's access token, for a service that takes it itself (guest links'
//! `issue-plan`): the saved one while it is fresh, else the one a refresh gives, which is kept.

mod common;

use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Barrier,
};
use std::time::{Duration, SystemTime};

use common::{account, json_reply, session, FakeService, EMAIL};
use rdx_devices::state_file::test_support::TempDir;
use serde_json::json;

/// A service that signs in with tokens that last two minutes and refreshes `refresh-1` alone.
fn service() -> FakeService {
    FakeService::start(|seen| match seen.target.as_str() {
        "/auth/v1/verify" => json_reply(200, session("access-1", "refresh-1", 120)),
        "/auth/v1/token?grant_type=refresh_token" if seen.body["refresh_token"] == "refresh-1" => {
            json_reply(200, session("access-2", "refresh-2", 3600))
        }
        _ => json_reply(400, json!({ "error_code": "refresh_token_not_found" })),
    })
}

/// The targets asked, in order.
fn asked(fake: &FakeService) -> Vec<String> {
    fake.drain().into_iter().map(|seen| seen.target).collect()
}

const REFRESH: &str = "/auth/v1/token?grant_type=refresh_token";

/// A token still good is given as saved, asking nothing; one about to run out is refreshed
/// first, and the new session is kept for the next ask.
#[test]
fn a_fresh_token_is_given_as_saved_and_a_stale_one_is_refreshed_first() {
    let fake = service();
    let dir = TempDir::new();
    let now = SystemTime::now();
    let account = account(dir.0.clone(), &fake.url());
    account.sign_in(EMAIL, "123456", now).expect("signed in");
    fake.drain();
    let token = |at| account.access_token(at).map(|token| token.to_string());
    assert_eq!(token(now), Ok("access-1".to_owned()));
    assert!(asked(&fake).is_empty());
    // Within a minute of its end, so not good for a request any more.
    let later = now + Duration::from_secs(90);
    assert_eq!(token(later), Ok("access-2".to_owned()));
    assert_eq!(asked(&fake), [REFRESH]);
    assert_eq!(token(later), Ok("access-2".to_owned()));
    assert!(asked(&fake).is_empty(), "the refreshed session was kept");
}

/// A service turned the saved token down before it ran out here: a renewal refreshes it all
/// the same, once.
#[test]
fn a_renewal_refreshes_a_token_that_has_not_run_out() {
    let fake = service();
    let dir = TempDir::new();
    let now = SystemTime::now();
    let account = account(dir.0.clone(), &fake.url());
    account.sign_in(EMAIL, "123456", now).expect("signed in");
    fake.drain();
    let renewed = account.renewed_access_token(now);
    assert_eq!(
        renewed.map(|token| token.to_string()),
        Ok("access-2".to_owned())
    );
    assert_eq!(asked(&fake), [REFRESH]);
}

/// Two concurrent callers that both hit 401 on the same saved access token refresh only once:
/// the second takes the freshly rotated session written by the first instead of rotating it again.
#[test]
fn concurrent_401_renewals_deduplicate_to_one_refresh() {
    let refreshes = Arc::new(AtomicUsize::new(0));
    let both_401 = Arc::new(Barrier::new(2));
    let count = Arc::clone(&refreshes);
    let wait_401 = Arc::clone(&both_401);
    let fake = FakeService::start(move |seen| match seen.target.as_str() {
        "/auth/v1/verify" => json_reply(200, session("access-1", "refresh-1", 3600)),
        REFRESH if seen.body["refresh_token"] == "refresh-1" => {
            count.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(300));
            json_reply(200, session("access-2", "refresh-2", 3600))
        }
        REFRESH => {
            count.fetch_add(1, Ordering::SeqCst);
            json_reply(200, session("access-3", "refresh-3", 3600))
        }
        "/functions/v1/web-hosts" if seen.authorization.as_deref() == Some("Bearer access-2") => {
            json_reply(200, json!({}))
        }
        "/functions/v1/web-hosts" if seen.authorization.as_deref() == Some("Bearer access-1") => {
            wait_401.wait();
            json_reply(401, json!({ "msg": "Invalid JWT" }))
        }
        _ => json_reply(401, json!({ "msg": "Invalid JWT" })),
    });
    let dir = TempDir::new();
    let now = SystemTime::now();
    let seed = account(dir.0.clone(), &fake.url());
    seed.sign_in(EMAIL, "123456", now).expect("signed in");
    fake.drain();

    // First: concurrent `with_token` callers (`forget_web_host`).
    let gate = Arc::new(Barrier::new(2));
    let workers: Vec<_> = (0..2)
        .map(|_| {
            let (dir, url, gate) = (dir.0.clone(), fake.url(), Arc::clone(&gate));
            std::thread::spawn(move || {
                let account = account(dir, &url);
                gate.wait();
                account.forget_web_host("ffeeddcc-bbaa-4988-9766-554433221100", now)
            })
        })
        .collect();
    for worker in workers {
        assert_eq!(worker.join().expect("worker"), Ok(()));
    }
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);

    // Second: concurrent `access_token` + `renewed_access_token` callers.
    refreshes.store(0, Ordering::SeqCst);
    let dir2 = TempDir::new();
    let seed2 = account(dir2.0.clone(), &fake.url());
    seed2.sign_in(EMAIL, "123456", now).expect("signed in");
    fake.drain();
    let got_first = Arc::new(Barrier::new(2));
    let workers: Vec<_> = (0..2)
        .map(|_| {
            let (dir, url, got_first) = (dir2.0.clone(), fake.url(), Arc::clone(&got_first));
            std::thread::spawn(move || {
                let account = account(dir, &url);
                let first = account.access_token(now).map(|t| t.to_string());
                got_first.wait();
                let second = account.renewed_access_token(now).map(|t| t.to_string());
                (first, second)
            })
        })
        .collect();
    for worker in workers {
        assert_eq!(
            worker.join().expect("worker"),
            (Ok("access-1".to_owned()), Ok("access-2".to_owned()))
        );
    }
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);
}
