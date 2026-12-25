//! The devices the account is signed in on (`docs/account-sessions.md`): listed and signed out
//! through the service's `account-sessions` function with the account's access token, which is
//! renewed once where the service turns it down.

mod common;

use std::time::SystemTime;

use common::{account, json_reply, session, FakeService, Seen, EMAIL};
use rdx_account::{DevicesError, Lock, SignedInDevice};
use rdx_devices::state_file::test_support::TempDir;
use serde_json::json;

const SESSIONS: &str = "/functions/v1/account-sessions";
const REFRESH: &str = "/auth/v1/token?grant_type=refresh_token";
const THIS: &str = "0a1b2c3d-0000-4000-8000-000000000001";
const OTHER: &str = "0a1b2c3d-0000-4000-8000-000000000002";

/// A service that signs in as `access-1`, refreshes `refresh-1` to `access-2`, and answers
/// `account-sessions` with `sessions` for whoever asks.
fn service(sessions: impl Fn(&Seen) -> common::Reply + Send + Sync + 'static) -> FakeService {
    FakeService::start(move |seen| match seen.target.as_str() {
        "/auth/v1/verify" => json_reply(200, session("access-1", "refresh-1", 3600)),
        REFRESH if seen.body["refresh_token"] == "refresh-1" => {
            json_reply(200, session("access-2", "refresh-2", 3600))
        }
        REFRESH => json_reply(400, json!({ "error_code": "refresh_token_not_found" })),
        SESSIONS => sessions(seen),
        _ => json_reply(404, json!({})),
    })
}

fn signed_in(fake: &FakeService, dir: &TempDir) -> rdx_account::Account {
    let account = account(dir.0.clone(), &fake.url());
    account
        .sign_in(EMAIL, "123456", SystemTime::now())
        .expect("signed in");
    fake.drain();
    account
}

fn listed() -> serde_json::Value {
    json!({ "sessions": [
        { "id": THIS, "created_at": "2026-10-22T10:00:00+00:00",
          "last_used_at": "2026-10-22T10:05:00Z", "ip": "203.0.113.9",
          "device": "rdx on macOS", "kind": "app", "current": true },
        { "id": OTHER.to_uppercase(), "created_at": "2026-10-20T10:00:00Z",
          "last_used_at": null, "ip": null,
          "device": "Safari on iPhone", "kind": "browser", "current": false },
    ]})
}

/// The list is a GET with the access token, read into devices with their times; the current
/// one is marked, and an id is kept in lower case.
#[test]
fn the_devices_are_listed_with_the_access_token() {
    let fake = service(|_| json_reply(200, listed()));
    let dir = TempDir::new();
    let devices = signed_in(&fake, &dir).devices(SystemTime::now());
    assert_eq!(
        devices,
        Ok(vec![
            SignedInDevice {
                id: THIS.into(),
                signed_in: 1_792_663_200,
                last_active: Some(1_792_663_500),
                ip: Some("203.0.113.9".into()),
                device: "rdx on macOS".into(),
                is_current: true,
            },
            SignedInDevice {
                id: OTHER.into(),
                signed_in: 1_792_490_400,
                last_active: None,
                ip: None,
                device: "Safari on iPhone".into(),
                is_current: false,
            },
        ])
    );
    let seen = fake.drain();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].method, "GET");
    assert_eq!(seen[0].authorization.as_deref(), Some("Bearer access-1"));
}

/// A token the service turns down is renewed once and the request made again; a second
/// refusal is a sign-in that ended, with no second renewal.
#[test]
fn a_turned_down_token_is_renewed_once_then_the_sign_in_has_ended() {
    let fake = service(|seen| match seen.authorization.as_deref() {
        Some("Bearer access-2") => json_reply(200, json!({ "result": "revoked", "count": 3 })),
        _ => json_reply(401, json!({ "error": "signed_out" })),
    });
    let dir = TempDir::new();
    let account = signed_in(&fake, &dir);
    assert_eq!(account.revoke_other_devices(SystemTime::now()), Ok(3));
    let seen = fake.drain();
    let targets: Vec<_> = seen.iter().map(|seen| seen.target.as_str()).collect();
    assert_eq!(targets, [SESSIONS, REFRESH, SESSIONS]);
    assert_eq!(seen[2].method, "POST");
    assert_eq!(seen[2].body, json!({ "op": "revoke_others" }));

    let never = service(|_| json_reply(401, json!({ "error": "signed_out" })));
    let dir = TempDir::new();
    let account = signed_in(&never, &dir);
    assert_eq!(
        account.devices(SystemTime::now()),
        Err(DevicesError::Account(Lock::SignInEnded))
    );
    let targets: Vec<_> = never.drain().into_iter().map(|seen| seen.target).collect();
    assert_eq!(targets, [SESSIONS, REFRESH, SESSIONS]);
}

/// A revoke names the whole id, in lower case; a device the account does not hold is missing,
/// and an id that is no UUID is turned away before anything is sent.
#[test]
fn a_device_is_revoked_by_its_whole_id() {
    let fake = service(|seen| match seen.body["id"].as_str() {
        Some(OTHER) => json_reply(200, json!({ "result": "revoked" })),
        _ => json_reply(404, json!({ "error": "missing" })),
    });
    let dir = TempDir::new();
    let account = signed_in(&fake, &dir);
    let now = SystemTime::now();
    assert_eq!(account.revoke_device(&OTHER.to_uppercase(), now), Ok(()));
    let seen = fake.drain();
    assert_eq!(seen[0].body, json!({ "op": "revoke", "id": OTHER }));
    assert_eq!(account.revoke_device(THIS, now), Err(DevicesError::Missing));
    fake.drain();
    let longer = format!("{OTHER}0");
    for id in [
        "0a1b2c3d",
        "",
        "not-a-uuid-at-all-not-a-uuid-at-all",
        longer.as_str(),
    ] {
        assert_eq!(
            account.revoke_device(id, now),
            Err(DevicesError::BadId),
            "{id}"
        );
    }
    assert!(fake.drain().is_empty(), "nothing was sent for a bad id");
}

/// No sign-in asks nothing; a service that fails, or answers what is not a list, is that the
/// devices could not be read.
#[test]
fn no_sign_in_or_an_unreadable_answer_says_why() {
    let fake = service(|_| json_reply(200, json!({})));
    let dir = TempDir::new();
    let signed_out = account(dir.0.clone(), &fake.url());
    assert_eq!(
        signed_out.devices(SystemTime::now()),
        Err(DevicesError::Account(Lock::SignedOut))
    );
    assert!(fake.drain().is_empty());
    let account = signed_in(&fake, &dir);
    assert_eq!(
        account.devices(SystemTime::now()),
        Err(DevicesError::Account(Lock::Unchecked))
    );
    let failing = service(|_| json_reply(500, json!({ "error": "unavailable" })));
    let dir = TempDir::new();
    assert_eq!(
        signed_in(&failing, &dir).revoke_other_devices(SystemTime::now()),
        Err(DevicesError::Account(Lock::Unreachable))
    );
}
