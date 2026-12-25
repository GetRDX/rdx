//! What the account's guest links used this period, against what cap, and the guest passes it
//! holds (`docs/guest-billing.md`, "Relay usage and caps"). Read from the service's tables with
//! the account's access token; each table shows a user only their own rows. The period is the
//! service's: an entitled subscription's own, else the calendar month in UTC.

use std::time::SystemTime;

use serde_json::Value;

use crate::http::{self, Answer};
use crate::{Account, Lock, Tier};

const ENTITLEMENT: &str =
    "guest_entitlements?select=status,tier,cap_bytes,fair_use,period_start,ends_at";
/// The newest periods first: the current one is among them unless nothing was used in it.
const USAGE: &str = "guest_relay_usage?select=period_start,bytes&order=period_start.desc&limit=12";
const BALANCE: &str = "guest_credit_balance?select=balance";
const ANSWER_LIMIT: usize = 16 * 1024;
const DAY: i64 = 86_400;

/// The account's guest link use in the current period.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestUsage {
    /// Bytes the relay carried for the account's links this period.
    pub used_bytes: u64,
    /// The subscription's cap, while one is entitled.
    pub cap_bytes: Option<u64>,
    /// The cap is soft: past it the links go on.
    pub fair_use: bool,
    /// The entitled subscription's tier; None without one, or for one whose row names none.
    pub subscribed: Option<Tier>,
    /// A subscription is entitled now, whatever its row says of the tier.
    pub entitled: bool,
    /// When the period ends, in seconds since 1970: the subscription's renewal, else the next
    /// month in UTC.
    pub period_ends_at: i64,
    /// Guest passes left; below zero after a refunded pack whose passes were spent.
    pub passes: i64,
}

struct Entitlement {
    status: String,
    tier: Option<Tier>,
    cap_bytes: Option<u64>,
    fair_use: bool,
    period_start: Option<i64>,
    ends_at: i64,
}

impl Entitlement {
    fn is_entitled(&self, now: i64) -> bool {
        matches!(self.status.as_str(), "active" | "trialing" | "past_due") && self.ends_at > now
    }
}

impl Account {
    /// The account's guest link use this period. Blocks for three requests.
    pub fn guest_usage(&self, now: SystemTime) -> Result<GuestUsage, Lock> {
        let seconds = now
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs() as i64);
        let entitlement = self.rows(ENTITLEMENT, now)?;
        let entitlement = match entitlement.first() {
            Some(row) => Some(parse_entitlement(row).ok_or(Lock::Unchecked)?),
            None => None,
        };
        let entitled = entitlement.filter(|row| row.is_entitled(seconds));
        let (start, ends_at) = match &entitled {
            Some(row) => (
                row.period_start.unwrap_or_else(|| month_start(seconds)),
                row.ends_at,
            ),
            None => (month_start(seconds), next_month(seconds)),
        };
        let mut used_bytes = 0;
        for row in self.rows(USAGE, now)? {
            let period = row["period_start"].as_str();
            let period = period.and_then(rdx_guest_link::rfc3339::unix_seconds);
            let bytes = row["bytes"].as_u64();
            let (Some(period), Some(bytes)) = (period, bytes) else {
                return Err(Lock::Unchecked);
            };
            if period == start {
                used_bytes = bytes;
            }
        }
        let passes = match self.rows(BALANCE, now)?.first() {
            Some(row) => row["balance"].as_i64().ok_or(Lock::Unchecked)?,
            None => 0,
        };
        Ok(GuestUsage {
            used_bytes,
            cap_bytes: entitled.as_ref().and_then(|row| row.cap_bytes),
            fair_use: entitled.as_ref().is_some_and(|row| row.fair_use),
            subscribed: entitled.as_ref().and_then(|row| row.tier),
            entitled: entitled.is_some(),
            period_ends_at: ends_at,
            passes,
        })
    }

    /// The rows of one table query, as the service's array of objects.
    fn rows(&self, query: &str, now: SystemTime) -> Result<Vec<Value>, Lock> {
        let url = self.service.rest(query);
        let answer = self.with_token(now, |token| {
            http::get(&self.service, &url, Some(token), ANSWER_LIMIT)
        })?;
        if answer.status != 200 {
            return Err(Lock::Unreachable);
        }
        match serde_json::from_slice::<Value>(&answer.body) {
            Ok(Value::Array(rows)) if rows.iter().all(Value::is_object) => Ok(rows),
            _ => Err(Lock::Unchecked),
        }
    }

    /// `call`'s answer with the account's access token, or, where the service turned it down,
    /// with a renewed one; turned down again, the sign-in has ended.
    pub(crate) fn with_token(
        &self,
        now: SystemTime,
        call: impl Fn(&str) -> Result<Answer, http::Unreached>,
    ) -> Result<Answer, Lock> {
        let session = self.fresh_session(now, None)?;
        let answer = call(&session.access_token).map_err(|_| Lock::Unreachable)?;
        if answer.status != 401 {
            return Ok(answer);
        }
        let session = self.refresh(session, now, None)?;
        let answer = call(&session.access_token).map_err(|_| Lock::Unreachable)?;
        match answer.status {
            401 => Err(Lock::SignInEnded),
            _ => Ok(answer),
        }
    }
}

fn parse_entitlement(row: &Value) -> Option<Entitlement> {
    let time = |field: &str| {
        row[field]
            .as_str()
            .and_then(rdx_guest_link::rfc3339::unix_seconds)
    };
    let tier = match row["tier"].as_str() {
        Some("standard") => Some(Tier::Standard),
        Some("unlimited") => Some(Tier::Unlimited),
        Some(_) => return None,
        None => None,
    };
    Some(Entitlement {
        status: row["status"].as_str()?.to_owned(),
        tier,
        cap_bytes: match &row["cap_bytes"] {
            Value::Null => None,
            cap => Some(cap.as_u64()?),
        },
        fair_use: row["fair_use"].as_bool().unwrap_or(false),
        period_start: time("period_start"),
        ends_at: time("ends_at")?,
    })
}

/// The first second of the UTC month that holds `seconds`.
fn month_start(seconds: i64) -> i64 {
    let (year, month, _) = civil(seconds.div_euclid(DAY));
    days_from_civil(year, month, 1) * DAY
}

/// The first second of the UTC month after the one that holds `seconds`.
fn next_month(seconds: i64) -> i64 {
    let (year, month, _) = civil(seconds.div_euclid(DAY));
    let (year, month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    days_from_civil(year, month, 1) * DAY
}

/// The proleptic Gregorian date of a day counted from 1970-01-01 (Howard Hinnant's algorithm).
fn civil(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let yoe = year - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Month edges, a leap February and a year's turn.
    #[test]
    fn a_month_starts_and_ends_on_its_utc_edges() {
        // 2024-02-29T23:59:59Z
        assert_eq!(month_start(1_709_251_199), 1_706_745_600);
        assert_eq!(next_month(1_709_251_199), 1_709_251_200);
        // 2026-12-31T12:00:00Z
        assert_eq!(next_month(1_798_718_400), 1_798_761_600);
        assert_eq!(month_start(0), 0);
    }
}
