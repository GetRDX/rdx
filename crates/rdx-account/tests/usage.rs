//! What the account's guest links used this period, its cap and its guest passes, read from
//! the service's tables with the account's access token (`docs/guest-billing.md`, "Relay usage
//! and caps").

mod common;

use std::time::{Duration, SystemTime};

use common::{account, json_reply, session, FakeService, Seen, EMAIL};
use rdx_account::{GuestUsage, Lock, Tier};
use rdx_devices::state_file::test_support::TempDir;
use serde_json::{json, Value};

const ENTITLEMENTS: &str =
    "/rest/v1/guest_entitlements?select=status,tier,cap_bytes,fair_use,period_start,ends_at";
const USAGE: &str =
    "/rest/v1/guest_relay_usage?select=period_start,bytes&order=period_start.desc&limit=12";
const BALANCE: &str = "/rest/v1/guest_credit_balance?select=balance";
const REFRESH: &str = "/auth/v1/token?grant_type=refresh_token";

/// 2026-10-15T12:00:00Z.
const NOW: u64 = 1_792_065_600;
/// 2026-11-01T00:00:00Z.
const NOVEMBER: i64 = 1_793_491_200;

fn now() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(NOW)
}

/// A service that signs in as `access-1`, refreshes to `access-2`, and answers the three
/// tables as `tables` says.
fn service(tables: impl Fn(&Seen) -> Option<Value> + Send + Sync + 'static) -> FakeService {
    FakeService::start(move |seen| match seen.target.as_str() {
        "/auth/v1/verify" => json_reply(200, session("access-1", "refresh-1", 3600)),
        REFRESH => json_reply(200, session("access-2", "refresh-2", 3600)),
        _ => match tables(seen) {
            Some(body) => json_reply(200, body),
            None => json_reply(404, json!({})),
        },
    })
}

fn usage_of(fake: &FakeService) -> Result<GuestUsage, Lock> {
    let dir = TempDir::new();
    let account = account(dir.0.clone(), &fake.url());
    account.sign_in(EMAIL, "123456", now()).expect("signed in");
    fake.drain();
    account.guest_usage(now())
}

fn subscription(status: &str, ends_at: &str) -> Value {
    json!([{ "status": status, "tier": "standard", "cap_bytes": 50_000_000_000u64,
             "fair_use": false, "period_start": "2026-10-10T08:00:00+00:00", "ends_at": ends_at }])
}

/// An entitled subscription counts the bytes of its own period, has its cap, and resets when
/// it renews; the three tables are read with the access token.
#[test]
fn a_subscription_counts_its_own_period_against_its_cap() {
    let fake = service(|seen| match seen.target.as_str() {
        ENTITLEMENTS => Some(subscription("active", "2026-11-10T08:00:00Z")),
        USAGE => Some(json!([
            { "period_start": "2026-10-10T08:00:00+00:00", "bytes": 12_400_000_000u64 },
            { "period_start": "2026-10-01T00:00:00+00:00", "bytes": 9 },
        ])),
        BALANCE => Some(json!([{ "balance": 3 }])),
        _ => None,
    });
    let usage = usage_of(&fake).expect("read");
    assert_eq!(
        usage,
        GuestUsage {
            used_bytes: 12_400_000_000,
            cap_bytes: Some(50_000_000_000),
            fair_use: false,
            subscribed: Some(Tier::Standard),
            entitled: true,
            period_ends_at: 1_794_297_600,
            passes: 3,
        }
    );
    let seen = fake.drain();
    assert_eq!(seen.len(), 3);
    for request in seen {
        assert_eq!(request.method, "GET");
        assert_eq!(request.authorization.as_deref(), Some("Bearer access-1"));
    }
}

/// Without an entitled subscription the bytes count in the calendar month in UTC, with no cap,
/// and an account with no rows has used nothing and holds no pass.
#[test]
fn without_a_subscription_the_month_counts_and_nothing_is_capped() {
    let fake = service(|seen| match seen.target.as_str() {
        ENTITLEMENTS => Some(subscription("canceled", "2026-10-12T08:00:00Z")),
        USAGE => Some(json!([
            { "period_start": "2026-10-10T08:00:00+00:00", "bytes": 5 },
            { "period_start": "2026-10-01T00:00:00Z", "bytes": 700 },
        ])),
        BALANCE => Some(json!([])),
        _ => None,
    });
    let usage = usage_of(&fake).expect("read");
    assert_eq!(
        usage,
        GuestUsage {
            used_bytes: 700,
            cap_bytes: None,
            fair_use: false,
            subscribed: None,
            entitled: false,
            period_ends_at: NOVEMBER,
            passes: 0,
        }
    );
    let empty = service(|seen| match seen.target.as_str() {
        ENTITLEMENTS | USAGE | BALANCE => Some(json!([])),
        _ => None,
    });
    let usage = usage_of(&empty).expect("read");
    assert_eq!(
        (usage.used_bytes, usage.passes, usage.period_ends_at),
        (0, 0, NOVEMBER)
    );
}

/// A token the service turns down is renewed once; an answer that is not the tables' rows is
/// one this build cannot read, and a failing service is unreachable.
#[test]
fn a_refused_token_is_renewed_and_a_bad_answer_is_unchecked() {
    let fake = FakeService::start(|seen| match seen.target.as_str() {
        "/auth/v1/verify" => json_reply(200, session("access-1", "refresh-1", 3600)),
        REFRESH => json_reply(200, session("access-2", "refresh-2", 3600)),
        _ if seen.authorization.as_deref() == Some("Bearer access-1") => json_reply(401, json!({})),
        ENTITLEMENTS | USAGE | BALANCE => json_reply(200, json!([])),
        _ => json_reply(404, json!({})),
    });
    assert!(usage_of(&fake).is_ok());

    let bad = service(|seen| match seen.target.as_str() {
        ENTITLEMENTS => Some(json!({ "rows": [] })),
        USAGE | BALANCE => Some(json!([])),
        _ => None,
    });
    assert_eq!(usage_of(&bad), Err(Lock::Unchecked));

    let failing = service(|_| None);
    assert_eq!(usage_of(&failing), Err(Lock::Unreachable));
}
