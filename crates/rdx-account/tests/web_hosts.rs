//! This computer's Web Connect registration (`docs/web-connect.md`): `web-hosts` with the
//! account's access token, renewed once where the service turns it down.

mod common;

use std::time::SystemTime;

use common::{account, json_reply, session, FakeService, Seen, EMAIL, HOLDER};
use rdx_account::{Lock, WebHostError, WebHostRegistration};
use rdx_devices::state_file::test_support::TempDir;
use serde_json::json;

const WEB_HOSTS: &str = "/functions/v1/web-hosts";
const REFRESH: &str = "/auth/v1/token?grant_type=refresh_token";
const HOST: &str = "ffeeddcc-bbaa-4988-9766-554433221100";

fn service(web: impl Fn(&Seen) -> common::Reply + Send + Sync + 'static) -> FakeService {
    FakeService::start(move |seen| match seen.target.as_str() {
        "/auth/v1/verify" => json_reply(200, session("access-1", "refresh-1", 3600)),
        REFRESH if seen.body["refresh_token"] == "refresh-1" => {
            json_reply(200, session("access-2", "refresh-2", 3600))
        }
        REFRESH => json_reply(400, json!({ "error_code": "refresh_token_not_found" })),
        WEB_HOSTS => web(seen),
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

fn registration() -> WebHostRegistration<'static> {
    WebHostRegistration {
        host: HOST,
        key: &[0xfb; 32],
        name: None,
        platform: "macos",
        password: false,
        enabled: true,
    }
}

fn seat() -> String {
    "s".repeat(162)
}

/// A registration posts exactly the fields `web-hosts` takes, with the access token, and gives
/// the seat it answers.
#[test]
fn a_registration_posts_the_host_and_gives_its_seat() {
    let fake = service(|_| json_reply(200, json!({ "result": "registered", "seat": seat() })));
    let dir = TempDir::new();
    let account = signed_in(&fake, &dir);
    assert_eq!(account.holder(), Ok(HOLDER));
    assert_eq!(
        account.register_web_host(&registration(), SystemTime::now()),
        Ok(seat())
    );
    let seen = fake.drain();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].method, "POST");
    assert_eq!(seen[0].authorization.as_deref(), Some("Bearer access-1"));
    assert_eq!(
        seen[0].body,
        json!({
            "op": "register", "host": HOST, "key": "-_v7".repeat(10) + "-_s",
            "name": null, "platform": "macos", "password": false, "enabled": true,
        })
    );
}

/// A token turned down is renewed once; turned down again, the sign-in has ended.
#[test]
fn a_turned_down_token_is_renewed_once() {
    let fake = service(|seen| match seen.authorization.as_deref() {
        Some("Bearer access-2") => {
            json_reply(200, json!({ "result": "registered", "seat": seat() }))
        }
        _ => json_reply(401, json!({ "error": "signed_out" })),
    });
    let dir = TempDir::new();
    let account = signed_in(&fake, &dir);
    assert_eq!(
        account.register_web_host(&registration(), SystemTime::now()),
        Ok(seat())
    );
    let fake = service(|_| json_reply(401, json!({ "error": "signed_out" })));
    let dir = TempDir::new();
    let account = signed_in(&fake, &dir);
    assert_eq!(
        account.register_web_host(&registration(), SystemTime::now()),
        Err(WebHostError::Account(Lock::SignInEnded))
    );
}

#[test]
fn refusals_and_answers_without_a_seat_give_no_seat() {
    for (status, body, error) in [
        (409, json!({ "error": "too_many" }), WebHostError::TooMany),
        (
            400,
            json!({ "error": "bad_request" }),
            WebHostError::Refused,
        ),
        (500, json!({}), WebHostError::Account(Lock::Unreachable)),
        (
            200,
            json!({ "result": "registered" }),
            WebHostError::Account(Lock::Unchecked),
        ),
    ] {
        let fake = service(move |_| json_reply(status, body.clone()));
        let dir = TempDir::new();
        let account = signed_in(&fake, &dir);
        assert_eq!(
            account.register_web_host(&registration(), SystemTime::now()),
            Err(error)
        );
    }
}

#[test]
fn a_computer_signed_out_has_no_holder_and_registers_nowhere() {
    let fake = service(|_| json_reply(500, json!({})));
    let dir = TempDir::new();
    let account = account(dir.0.clone(), &fake.url());
    assert_eq!(account.holder(), Err(Lock::SignedOut));
    assert_eq!(
        account.register_web_host(&registration(), SystemTime::now()),
        Err(WebHostError::Account(Lock::SignedOut))
    );
    assert!(fake.drain().is_empty());
}

#[test]
fn forgetting_posts_the_host_and_takes_a_missing_one_as_forgotten() {
    for status in [200, 404] {
        let fake = service(move |_| json_reply(status, json!({})));
        let dir = TempDir::new();
        let account = signed_in(&fake, &dir);
        assert_eq!(account.forget_web_host(HOST, SystemTime::now()), Ok(()));
        let seen = fake.drain();
        assert_eq!(seen[0].body, json!({ "op": "forget", "host": HOST }));
    }
}
