//! Signing in with the code the account service emails, and signing out
//! (`docs/app-plans.md`, "Signing in").

mod common;

use std::time::{Duration, Instant, SystemTime};

use common::{account, json_reply, plan_for, plan_reply, session, FakeService, ANON, EMAIL};
use rdx_account::{sign_out, sign_out_with_host, signed_in_as, Service, SignInError};
use rdx_devices::state_file::test_support::TempDir;
use serde_json::json;

/// A service that sends codes, takes `123456` and gives a plan to whoever holds a token.
fn service() -> FakeService {
    FakeService::start(|seen| match seen.target.as_str() {
        "/auth/v1/otp" => json_reply(200, json!({})),
        "/auth/v1/logout?scope=local" => json_reply(200, json!({})),
        "/auth/v1/verify" if seen.body["token"] == "123456" => {
            json_reply(200, session("access-1", "refresh-1", 3600))
        }
        "/auth/v1/verify" => json_reply(403, json!({ "error_code": "otp_expired" })),
        "/functions/v1/app-plan" => {
            plan_reply(plan_for(SystemTime::now(), Duration::from_secs(3600), 1))
        }
        _ => json_reply(404, json!({})),
    })
}

/// The code is asked for with the service's key, making the account on first use as the site
/// does, and an address that is no email is turned away before anything is sent.
#[test]
fn a_code_is_asked_for_and_makes_the_account_on_first_use() {
    let fake = service();
    let dir = TempDir::new();
    let account = account(dir.0.clone(), &fake.url());
    assert_eq!(account.send_code(EMAIL), Ok(()));
    let seen = fake.drain();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].method, "POST");
    assert_eq!(seen[0].target, "/auth/v1/otp");
    assert_eq!(seen[0].apikey.as_deref(), Some(ANON));
    // The service names the session after it, and its device list parses this form only.
    let system = if cfg!(target_os = "macos") {
        "macOS"
    } else if cfg!(target_os = "windows") {
        "Windows"
    } else {
        "Linux"
    };
    let agent = format!("rdx/{} ({system})", env!("CARGO_PKG_VERSION"));
    assert_eq!(seen[0].user_agent.as_deref(), Some(agent.as_str()));
    assert_eq!(seen[0].body, json!({ "email": EMAIL, "create_user": true }));
    for typed in ["", "owner", "two words@example.com", "@example.com"] {
        assert_eq!(
            account.send_code(typed),
            Err(SignInError::NotAnEmail),
            "{typed}"
        );
    }
    assert!(fake.drain().is_empty());
}

/// The right code saves the session in a file only its owner reads, and the account reads as
/// signed in; a wrong one saves nothing; sign-out removes the session and the cached plan.
#[test]
fn the_emailed_code_signs_in_and_sign_out_forgets_it() {
    let fake = service();
    let dir = TempDir::new();
    let account = account(dir.0.clone(), &fake.url());
    let now = SystemTime::now();
    assert_eq!(
        account.sign_in(EMAIL, "654321", now),
        Err(SignInError::WrongCode)
    );
    assert_eq!(signed_in_as(&dir.0), Ok(None));
    assert_eq!(
        account.sign_in(EMAIL, "12 34", now),
        Err(SignInError::NotACode)
    );
    assert_eq!(account.sign_in(EMAIL, "123456", now), Ok(()));
    let verify = fake.drain();
    let last = verify.last().expect("the verify");
    assert_eq!(last.target, "/auth/v1/verify");
    assert_eq!(
        last.body,
        json!({ "type": "email", "email": EMAIL, "token": "123456" })
    );
    assert_eq!(signed_in_as(&dir.0), Ok(Some(EMAIL.to_owned())));
    assert!(account.plan(now).is_ok());
    #[cfg(unix)]
    for entry in std::fs::read_dir(&dir.0).unwrap() {
        use std::os::unix::fs::PermissionsExt;
        let entry = entry.unwrap();
        let mode = entry.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "{:?}", entry.file_name());
    }
    fake.drain();
    let service = Service::new(&fake.url(), ANON).unwrap();
    assert_eq!(
        sign_out(&dir.0, Some(&service)).map_err(|e| e.kind()),
        Ok(true)
    );
    let logout = fake.drain();
    assert_eq!(logout.len(), 1, "{logout:?}");
    assert_eq!(logout[0].target, "/auth/v1/logout?scope=local");
    assert_eq!(logout[0].authorization.as_deref(), Some("Bearer access-1"));
    // Only the empty refresh lock stays: another process may be waiting on it.
    let left: Vec<_> = std::fs::read_dir(&dir.0)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(left, ["account-session.lock"]);
    assert_eq!(signed_in_as(&dir.0), Ok(None));
    assert_eq!(
        sign_out(&dir.0, Some(&service)).map_err(|e| e.kind()),
        Ok(false)
    );
    assert!(fake.drain().is_empty(), "nothing to end");
}

/// What the service turns away says why, and a service that cannot be reached is not a wrong
/// code.
#[test]
fn a_refused_or_unreachable_service_says_why() {
    let fake = FakeService::start(|seen| match seen.target.as_str() {
        "/auth/v1/otp" => json_reply(422, json!({ "error_code": "otp_disabled" })),
        _ => json_reply(429, json!({ "error_code": "over_email_send_rate_limit" })),
    });
    let dir = TempDir::new();
    let account = account(dir.0.clone(), &fake.url());
    assert_eq!(account.send_code(EMAIL), Err(SignInError::NotSent));
    assert_eq!(
        account.sign_in(EMAIL, "123456", SystemTime::now()),
        Err(SignInError::TooMany)
    );
    let closed = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);
    let offline = common::account(dir.0.clone(), &url);
    assert_eq!(offline.send_code(EMAIL), Err(SignInError::Unreachable));
}

/// The service's one-code-a-minute limit for an address says a code was just sent, so whoever
/// asked a moment after another device (or a second time) looks in the email instead of
/// waiting minutes; any other limit is still "too often".
#[test]
fn a_code_asked_again_within_the_minute_says_one_was_just_sent() {
    let fake = FakeService::start(|seen| match seen.body["email"].as_str() {
        Some("again@example.com") => json_reply(
            429,
            json!({
                "code": 429,
                "error_code": "over_email_send_rate_limit",
                "msg": "For security purposes, you can only request this after 47 seconds."
            }),
        ),
        _ => json_reply(
            429,
            json!({
                "code": 429,
                "error_code": "over_email_send_rate_limit",
                "msg": "email rate limit exceeded"
            }),
        ),
    });
    let dir = TempDir::new();
    let account = account(dir.0.clone(), &fake.url());
    assert_eq!(
        account.send_code("again@example.com"),
        Err(SignInError::JustSent)
    );
    assert_eq!(account.send_code(EMAIL), Err(SignInError::TooMany));
}

/// A token goes only over TLS, or to this computer.
#[test]
fn the_service_is_https_or_on_a_loopback_address() {
    assert!(Service::new("https://project.example.com", ANON).is_ok());
    assert!(Service::new("http://127.0.0.1:54321", ANON).is_ok());
    for refused in [
        "http://project.example.com",
        "ftp://127.0.0.1",
        "project.example.com",
        "https://",
        "https://project.example.com/path",
        "https://good.example.com@evil.example.com",
        r"https://evil.example.com\path",
        r"http://127.0.0.1:80\evil",
        "http://[::1]:garbage",
    ] {
        assert!(Service::new(refused, ANON).is_err(), "{refused}");
    }
}

/// Sign-out after the access token ran out refreshes it first so the server-side session is
/// still revoked, and forgets this computer's Web Connect host before ending the session.
#[test]
fn sign_out_refreshes_expired_token_and_forgets_web_host_before_logout() {
    const HOST: &str = "ffeeddcc-bbaa-4988-9766-554433221100";
    let fake = FakeService::start(|seen| match seen.target.as_str() {
        "/auth/v1/verify" => json_reply(200, session("access-1", "refresh-1", 3600)),
        "/auth/v1/token?grant_type=refresh_token" if seen.body["refresh_token"] == "refresh-1" => {
            json_reply(200, session("access-2", "refresh-2", 3600))
        }
        "/functions/v1/web-hosts" if seen.authorization.as_deref() == Some("Bearer access-2") => {
            json_reply(200, json!({}))
        }
        "/auth/v1/logout?scope=local"
            if seen.authorization.as_deref() == Some("Bearer access-2") =>
        {
            json_reply(200, json!({}))
        }
        _ => json_reply(401, json!({ "msg": "Invalid JWT" })),
    });
    let dir = TempDir::new();
    let account = account(dir.0.clone(), &fake.url());
    // Signed in two hours ago: the 1-hour access token is expired now.
    let signed_at = SystemTime::now() - Duration::from_secs(7200);
    assert_eq!(account.sign_in(EMAIL, "123456", signed_at), Ok(()));
    fake.drain();
    let service = Service::new(&fake.url(), ANON).unwrap();
    assert_eq!(
        sign_out_with_host(&dir.0, Some(&service), Some(HOST)).map_err(|e| e.kind()),
        Ok(true)
    );
    let seen = fake.drain();
    let targets: Vec<&str> = seen.iter().map(|entry| entry.target.as_str()).collect();
    assert_eq!(
        targets,
        [
            "/auth/v1/token?grant_type=refresh_token",
            "/functions/v1/web-hosts",
            "/auth/v1/logout?scope=local",
        ]
    );
    assert_eq!(seen[1].authorization.as_deref(), Some("Bearer access-2"));
    assert_eq!(seen[1].body, json!({ "op": "forget", "host": HOST }));
    assert_eq!(seen[2].authorization.as_deref(), Some("Bearer access-2"));
    assert_eq!(signed_in_as(&dir.0), Ok(None));
}

/// Sign-out retries once after a refresh when a locally fresh token is turned down with 401,
/// and does not wait for the full 15s request timeout when the service hangs.
#[test]
fn sign_out_retries_on_401_and_bounds_hanging_service() {
    let fake = FakeService::start(|seen| match seen.target.as_str() {
        "/auth/v1/verify" => json_reply(200, session("access-1", "refresh-1", 3600)),
        "/auth/v1/token?grant_type=refresh_token" if seen.body["refresh_token"] == "refresh-1" => {
            json_reply(200, session("access-2", "refresh-2", 3600))
        }
        "/auth/v1/logout?scope=local"
            if seen.authorization.as_deref() == Some("Bearer access-2") =>
        {
            json_reply(200, json!({}))
        }
        _ => json_reply(401, json!({ "msg": "Invalid JWT" })),
    });
    let dir = TempDir::new();
    let signed = account(dir.0.clone(), &fake.url());
    assert_eq!(signed.sign_in(EMAIL, "123456", SystemTime::now()), Ok(()));
    fake.drain();
    let service = Service::new(&fake.url(), ANON).unwrap();
    assert_eq!(
        sign_out(&dir.0, Some(&service)).map_err(|e| e.kind()),
        Ok(true)
    );
    let seen = fake.drain();
    let targets: Vec<&str> = seen.iter().map(|entry| entry.target.as_str()).collect();
    assert_eq!(
        targets,
        [
            "/auth/v1/logout?scope=local",
            "/auth/v1/token?grant_type=refresh_token",
            "/auth/v1/logout?scope=local",
        ]
    );
    assert_eq!(seen[2].authorization.as_deref(), Some("Bearer access-2"));

    // Hanging service: sign-out cuts off well under the 15s general request limit and still
    // removes local files.
    let hanging = FakeService::start(|seen| {
        if seen.target == "/auth/v1/verify" {
            return json_reply(200, session("access-1", "refresh-1", 3600));
        }
        std::thread::sleep(Duration::from_secs(8));
        json_reply(200, json!({}))
    });
    let dir = TempDir::new();
    let hanging_account = account(dir.0.clone(), &hanging.url());
    assert_eq!(
        hanging_account.sign_in(EMAIL, "123456", SystemTime::now()),
        Ok(())
    );
    let service = Service::new(&hanging.url(), ANON).unwrap();
    let started = Instant::now();
    assert_eq!(
        sign_out(&dir.0, Some(&service)).map_err(|e| e.kind()),
        Ok(true)
    );
    assert!(
        started.elapsed() < Duration::from_secs(7),
        "sign_out waited {:?}",
        started.elapsed()
    );
    assert_eq!(signed_in_as(&dir.0), Ok(None));
}
