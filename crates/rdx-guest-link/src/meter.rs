//! The splice's side of billing (`docs/superpowers/specs/2026-10-20-guest-billing-ticket.md`):
//! it asks `report-relay` before it pairs a guest with a seated host, and reports each pipe's
//! running total of copied bytes. `judge` reads none of this.
//!
//! A pairing is allowed only on `allow` or `throttle`; any other answer, a fault, a timeout or a
//! body that does not read is a refusal, and the splice tells a guest link's guest which refusals
//! were billing's own `refuse`. `throttle` is not applied yet: the splice copies at full
//! speed (`docs/guest-billing.md`). A byte report's `end` closes the pipe; its faults change
//! nothing. One reporter task serves every pipe of a splice.
//!
//! A Web Connect pipe (`docs/web-connect.md`) is billed by time, not bytes: its pairing is
//! reported with the whole grant (`web_paired`), and every 5 seconds while it is open, and once
//! as it closes, the seconds since its pairing (`web_time`), whose `end` closes it too.

use std::{
    collections::HashMap,
    fmt,
    net::IpAddr,
    panic::AssertUnwindSafe,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use futures_util::FutureExt;
use rdx_guest::LinkId;
use reqwest::{
    header::{HeaderValue, AUTHORIZATION, CONTENT_TYPE},
    Client, StatusCode, Url,
};
use serde_json::{json, Value};
use tokio::{
    sync::Notify,
    task::JoinSet,
    time::{interval, sleep_until, Duration, Instant, MissedTickBehavior},
};
use zeroize::Zeroizing;

use crate::splice::{PipeCounts, Verdict};

/// How long a report may take to connect, and in all.
const CONNECT_LIMIT: Duration = Duration::from_secs(5);
const REPORT_LIMIT: Duration = Duration::from_secs(10);
/// The most of an answer that is read; a decision is a few dozen bytes.
const ANSWER_LIMIT: usize = 4096;
/// A pipe's bytes are reported at most this often while they move.
const BYTES_EVERY: Duration = Duration::from_secs(5);
/// How often the reporter looks for reports due, besides when a pipe closes.
const TICK: Duration = Duration::from_secs(1);
/// The most pipes reported at once: every seat of the splice's ids, and as many again closed
/// and waiting for their last report. A pairing past it is refused.
pub(crate) const MOST_PIPES: usize = 1024;
/// The most a pipe's total may grow in one report, as billing takes it.
const MOST_GROWTH: u64 = 16 << 30;
/// Consecutive failed reports a closed pipe may make before releasing its [`MOST_PIPES`] slot.
const CLOSED_FAIL_RETRIES: u8 = 3;
/// How long a splice that goes away goes on reporting what its pipes copied.
const STOP_FLUSH: Duration = Duration::from_secs(2);
/// A splice secret shorter than billing accepts is refused before the splice starts.
const SHORTEST_SECRET: usize = 32;
/// The longest header name a splice behind a proxy reads the guest's address from.
const LONGEST_HEADER_NAME: usize = 64;

/// Where and how a splice reports: `report-relay`'s address and the splice's own secret, and
/// where the guest's address is read from.
pub struct Meter {
    client: Client,
    url: Url,
    bearer: HeaderValue,
    /// The header a reverse proxy in front of the splice names the guest's address in, lower
    /// case. Without one, the guest's address is its connection's peer.
    client_ip_header: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeterError {
    /// Not `https://`, or `http://` on a loopback IP address.
    Address,
    /// Shorter than 32 characters, or not printable ASCII.
    Secret,
    /// The HTTP client could not be built.
    Client,
    /// Not an HTTP header name (RFC 9110's token) of 1 to 64 characters.
    ClientIpHeader,
}

impl fmt::Display for MeterError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::Address => rdx_words::guest::SPLICE_TOOL_METER_ADDRESS,
            Self::Secret => rdx_words::guest::SPLICE_TOOL_SECRET,
            Self::Client => rdx_words::guest::SPLICE_TOOL_CLIENT,
            Self::ClientIpHeader => rdx_words::guest::SPLICE_TOOL_CLIENT_IP_HEADER,
        })
    }
}

impl std::error::Error for MeterError {}

impl fmt::Debug for Meter {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("Meter(..)")
    }
}

impl Meter {
    /// `secret` is the splice's `GUEST_SPLICE_SECRET`, which is sent only as this meter's
    /// bearer token and never logged.
    pub fn new(url: &str, secret: &Zeroizing<String>) -> Result<Self, MeterError> {
        if rdx_control::guest::billing_address(url).is_err() {
            return Err(MeterError::Address);
        }
        let url = Url::parse(url).map_err(|_| MeterError::Address)?;
        let is_printable = secret.bytes().all(|byte| byte.is_ascii_graphic());
        if secret.len() < SHORTEST_SECRET || !is_printable {
            return Err(MeterError::Secret);
        }
        let bearer = Zeroizing::new(format!("Bearer {}", secret.as_str()));
        let mut bearer = HeaderValue::from_str(&bearer).map_err(|_| MeterError::Secret)?;
        bearer.set_sensitive(true);
        let client = crate::wire::billing_client(CONNECT_LIMIT, REPORT_LIMIT)
            .map_err(|_| MeterError::Client)?;
        Ok(Self {
            client,
            url,
            bearer,
            client_ip_header: None,
        })
    }

    /// For a splice behind a reverse proxy or TLS terminator: the guest's address is taken only
    /// from the header `name` of the guest's upgrade (CF-Connecting-IP, say), and never from its
    /// connection, whose peer is the proxy. Billing hears none when the header is missing, says
    /// anything but one IP address, or comes more than once.
    pub fn client_ip_header(mut self, name: &str) -> Result<Self, MeterError> {
        let is_token = name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte));
        if name.is_empty() || name.len() > LONGEST_HEADER_NAME || !is_token {
            return Err(MeterError::ClientIpHeader);
        }
        self.client_ip_header = Some(name.to_ascii_lowercase());
        Ok(self)
    }

    /// The decision billing gave, or `None` for anything that is not a 200 with one.
    async fn decide(&self, body: Value) -> Option<String> {
        let response = self
            .client
            .post(self.url.clone())
            .header(AUTHORIZATION, self.bearer.clone())
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await
            .ok()?;
        if response.status() != StatusCode::OK {
            return None;
        }
        let answer = crate::wire::bounded_body(response, ANSWER_LIMIT).await?;
        let answer: Value = serde_json::from_slice(&answer).ok()?;
        answer.get("decision")?.as_str().map(str::to_owned)
    }
}

/// Who a pairing is billed to: a guest link's host by its ticket, or a Web Connect grant.
#[derive(Clone, Copy)]
pub(crate) enum Billed<'a> {
    Link {
        link: LinkId,
        ticket: &'a str,
    },
    /// The whole grant, which the relay checked; billing checks it again.
    Web {
        grant: &'a [u8],
    },
}

/// What a followed pipe is billed by.
enum Kind {
    /// Bytes, for a guest link.
    Link { link: String, ticket: String },
    /// Seconds since its pairing, for a web session, frozen once it closed.
    Web {
        grant: String,
        paired_at: Instant,
        closed_total: Option<u64>,
    },
}

/// One pipe the reporter follows, from its pairing until its last report.
struct Followed {
    kind: Kind,
    pipe: String,
    counts: Arc<PipeCounts>,
    close: Arc<dyn Fn() + Send + Sync>,
    /// The highest total billing has taken.
    reported: u64,
    sent_at: Instant,
    /// Earliest instant a failed report may be retried, keeping closed or stopping pipes from
    /// spinning against a failing billing service.
    retry_after: Option<Instant>,
    /// Consecutive failed reports while the pipe is closed, bounded by [`CLOSED_FAIL_RETRIES`].
    closed_failures: u8,
    is_in_flight: bool,
}

/// A report the reporter sends: of `pipe`, its `total`, and whether it is the pipe's last.
struct Due {
    pipe: [u8; 16],
    body: Value,
    total: u64,
    is_last: bool,
}

/// The pipes the reporter follows, and the places held for pairings billing is being asked
/// about: together never more than [`MOST_PIPES`].
#[derive(Default)]
struct Pipes {
    followed: HashMap<[u8; 16], Followed>,
    reserved: usize,
}

/// A splice's meter and the pipes it reports.
pub(crate) struct Metering {
    meter: Meter,
    pipes: Mutex<Pipes>,
    wake: Notify,
    /// Set once the splice goes away: what the pipes copied is reported at once, for a little
    /// while, and then the reporter ends.
    is_stopping: AtomicBool,
}

/// A place among the pipes the splice follows, taken before billing is asked about a pairing,
/// so that a pairing billing allowed is never refused for want of one. Let go when dropped,
/// unless the pipe it was taken for is followed in it.
pub(crate) struct Place {
    metering: Arc<Metering>,
    is_held: bool,
}

impl Drop for Place {
    fn drop(&mut self) {
        if self.is_held {
            self.metering.pipes.lock().expect("metered pipes").reserved -= 1;
        }
    }
}

impl Metering {
    pub(crate) fn new(meter: Meter) -> Arc<Self> {
        Arc::new(Self {
            meter,
            pipes: Mutex::new(Pipes::default()),
            wake: Notify::new(),
            is_stopping: AtomicBool::new(false),
        })
    }

    /// A place for one more pipe, or `None` when the splice follows as many as it can, which
    /// refuses the pairing before billing hears of it.
    pub(crate) fn reserve(self: &Arc<Self>) -> Option<Place> {
        let mut pipes = self.pipes.lock().expect("metered pipes");
        if pipes.followed.len() + pipes.reserved >= MOST_PIPES {
            return None;
        }
        pipes.reserved += 1;
        Some(Place {
            metering: Arc::clone(self),
            is_held: true,
        })
    }

    /// The header the guest's address is read from, lower case, if the splice is behind a proxy.
    pub(crate) fn client_ip_header(&self) -> Option<&str> {
        self.meter.client_ip_header.as_deref()
    }

    /// Whether billing lets the guest of pipe `pipe` pair with the host `billed` names. For a
    /// guest link billing is told the guest's address `ip` when the splice knows it.
    pub(crate) async fn paired(
        &self,
        billed: Billed<'_>,
        pipe: &[u8; 16],
        ip: Option<IpAddr>,
    ) -> Verdict {
        let body = match billed {
            Billed::Link { link, ticket } => {
                let mut body = json!({
                    "event": "paired",
                    "link": link.text(),
                    "ticket": ticket,
                    "pipe": URL_SAFE_NO_PAD.encode(pipe),
                });
                if let Some(ip) = ip {
                    body["ip"] = Value::String(ip.to_string());
                }
                body
            }
            Billed::Web { grant } => json!({
                "event": "web_paired",
                "grant": URL_SAFE_NO_PAD.encode(grant),
                "pipe": URL_SAFE_NO_PAD.encode(pipe),
            }),
        };
        match self.meter.decide(body).await.as_deref() {
            Some("allow" | "throttle") => Verdict::Allowed,
            Some("refuse") => Verdict::Refused,
            _ => Verdict::Unanswered,
        }
    }

    /// Follows an allowed pipe in `place` until its last report.
    pub(crate) fn register(
        &self,
        mut place: Place,
        billed: Billed<'_>,
        pipe: &[u8; 16],
        counts: Arc<PipeCounts>,
        close: Arc<dyn Fn() + Send + Sync>,
    ) {
        let mut pipes = self.pipes.lock().expect("metered pipes");
        pipes.reserved -= 1;
        place.is_held = false;
        let kind = match billed {
            Billed::Link { link, ticket } => Kind::Link {
                link: link.text(),
                ticket: ticket.to_owned(),
            },
            // A grant's id is its bytes 114 to 130 (`crate::web_grant`).
            Billed::Web { grant } => Kind::Web {
                grant: URL_SAFE_NO_PAD.encode(grant.get(114..130).unwrap_or_default()),
                paired_at: Instant::now(),
                closed_total: None,
            },
        };
        pipes.followed.insert(
            *pipe,
            Followed {
                kind,
                pipe: URL_SAFE_NO_PAD.encode(pipe),
                counts,
                close,
                reported: 0,
                sent_at: Instant::now(),
                retry_after: None,
                closed_failures: 0,
                is_in_flight: false,
            },
        );
    }

    /// A pipe closed, or a count it was waiting for came in: its last report may be due now.
    pub(crate) fn wake(&self) {
        self.wake.notify_one();
    }

    /// The splice goes away: what every pipe copied is reported now, for at most two seconds,
    /// and then the reporter ends. A report that does not finish by then is dropped.
    pub(crate) fn stop(&self) {
        self.is_stopping.store(true, Ordering::Release);
        self.wake.notify_one();
    }

    /// The splice's one reporter: every pipe's reports, at most one in flight for each.
    pub(crate) async fn report(self: Arc<Self>) {
        let mut ticks = interval(TICK);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut flight = JoinSet::new();
        let mut stop_by: Option<Instant> = None;
        loop {
            let deadline = stop_by.unwrap_or_else(|| Instant::now() + TICK);
            tokio::select! {
                _ = ticks.tick() => {}
                () = self.wake.notified() => {}
                () = sleep_until(deadline), if stop_by.is_some() => {}
                Some(done) = flight.join_next(), if !flight.is_empty() => {
                    // A report's task returns its pipe whatever came of it, so none is left
                    // marked in flight.
                    if let Ok((pipe, sent, answer)) = done {
                        self.settle(pipe, sent, answer);
                    }
                }
            }
            let now = Instant::now();
            let is_stopping = self.is_stopping.load(Ordering::Acquire);
            let due = self.due(now, is_stopping);
            if is_stopping {
                let stop_by = *stop_by.get_or_insert(now + STOP_FLUSH);
                if now >= stop_by || (due.is_empty() && flight.is_empty()) {
                    return;
                }
            }
            for due in due {
                let metering = Arc::clone(&self);
                flight.spawn(async move {
                    let decided = AssertUnwindSafe(metering.meter.decide(due.body));
                    // A report that panicked is one that failed.
                    let answer = decided.catch_unwind().await.ok().flatten();
                    (due.pipe, (due.total, due.is_last), answer)
                });
            }
        }
    }

    /// The reports due now; while the splice stops, every pipe with bytes not yet taken is.
    /// A pipe that closed with nothing more to say is let go here.
    fn due(&self, now: Instant, is_stopping: bool) -> Vec<Due> {
        let mut pipes = self.pipes.lock().expect("metered pipes");
        let mut due = Vec::new();
        pipes.followed.retain(|pipe, followed| {
            if followed.is_in_flight {
                return true;
            }
            let Some(copied) = followed.counts.settled() else {
                // A message is still being handed over after the close; its count wakes us.
                return true;
            };
            if let Kind::Web {
                grant,
                paired_at,
                closed_total,
            } = &mut followed.kind
            {
                let open_for = now.saturating_duration_since(*paired_at).as_secs();
                if copied.is_closed && closed_total.is_none() {
                    // The time ends at the close, however late the reporter gets to it.
                    let until = followed.counts.closed_at().unwrap_or(now);
                    *closed_total = Some(until.saturating_duration_since(*paired_at).as_secs());
                }
                let total = closed_total.unwrap_or(open_for);
                if copied.is_closed && total <= followed.reported {
                    return false;
                }
                if followed.retry_after.is_some_and(|after| now < after) {
                    return true;
                }
                let is_due = copied.is_closed
                    || is_stopping
                    || now.duration_since(followed.sent_at) >= BYTES_EVERY;
                if is_due && total > followed.reported {
                    followed.is_in_flight = true;
                    followed.sent_at = now;
                    followed.retry_after = None;
                    due.push(Due {
                        pipe: *pipe,
                        body: json!({
                            "event": "web_time",
                            "grant": grant,
                            "pipe": followed.pipe,
                            "total": total,
                        }),
                        total,
                        is_last: copied.is_closed,
                    });
                }
                return true;
            }
            let Kind::Link { link, ticket } = &followed.kind else {
                return true;
            };
            let has_more = copied.total > followed.reported;
            if copied.is_closed && !has_more {
                return false;
            }
            if followed.retry_after.is_some_and(|after| now < after) {
                return true;
            }
            let is_due = copied.is_closed
                || is_stopping
                || now.duration_since(followed.sent_at) >= BYTES_EVERY;
            if has_more && is_due {
                // Billing takes at most so much more in one report; the rest goes in the next.
                let total = copied
                    .total
                    .min(followed.reported.saturating_add(MOST_GROWTH));
                followed.is_in_flight = true;
                followed.sent_at = now;
                followed.retry_after = None;
                due.push(Due {
                    pipe: *pipe,
                    body: json!({
                        "event": "bytes",
                        "link": link,
                        "ticket": ticket,
                        "pipe": followed.pipe,
                        "total": total,
                    }),
                    total,
                    is_last: copied.is_closed && total == copied.total,
                });
            }
            true
        });
        due
    }

    /// What billing said of a report: `end` closes the pipe; a last report lets it go, whatever
    /// came of it, unless bytes it did not carry were counted after it was made.
    fn settle(&self, pipe: [u8; 16], (total, is_last): (u64, bool), answer: Option<String>) {
        let close = {
            let mut pipes = self.pipes.lock().expect("metered pipes");
            let Some(followed) = pipes.followed.get_mut(&pipe) else {
                return;
            };
            followed.is_in_flight = false;
            let mut drop_pipe = false;
            if answer.is_some() {
                followed.reported = followed.reported.max(total);
                followed.retry_after = None;
                followed.closed_failures = 0;
            } else {
                followed.retry_after = Some(Instant::now() + BYTES_EVERY);
                if !is_last && followed.counts.is_closed() {
                    followed.closed_failures = followed.closed_failures.saturating_add(1);
                    if followed.closed_failures >= CLOSED_FAIL_RETRIES {
                        drop_pipe = true;
                    }
                }
            }
            let close = (answer.as_deref() == Some("end")).then(|| Arc::clone(&followed.close));
            // A web pipe's last total was frozen at its close; a link's may have grown since.
            let has_more = matches!(followed.kind, Kind::Link { .. })
                && followed.counts.copied.load(Ordering::Acquire) > total;
            if drop_pipe || (is_last && (answer.is_none() || !has_more)) {
                pipes.followed.remove(&pipe);
            }
            close
        };
        // The splice's own lock is taken with this one let go.
        if let Some(close) = close {
            close();
        }
        // A pipe that closed while its report was in flight has its last one due.
        self.wake.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    /// However much a pipe copied while billing went unanswered, each report asks billing to
    /// take at most the 16 GiB one report may add, so the pipe stays one billing meters and can
    /// answer `end`; the rest follows in the next reports, the last at the close.
    #[tokio::test]
    async fn a_report_grows_a_total_by_at_most_what_billing_takes_in_one() {
        let secret = Zeroizing::new("a-splice-secret-of-at-least-32-characters".to_owned());
        let metering = Metering::new(Meter::new("http://127.0.0.1:9/fn", &secret).expect("meter"));
        let counts = Arc::new(PipeCounts::default());
        counts.copied.store(40 * GIB, Ordering::Relaxed);
        let link = rdx_guest::GuestLink::mint().expect("random source").id();
        let place = metering.reserve().expect("a place");
        let pipe = [1; 16];
        metering.register(
            place,
            Billed::Link {
                link,
                ticket: "ticket",
            },
            &pipe,
            Arc::clone(&counts),
            Arc::new(|| {}),
        );

        let mut now = Instant::now();
        let mut sent = Vec::new();
        for _ in 0..2 {
            now += BYTES_EVERY;
            let [due] = &metering.due(now, false)[..] else {
                panic!("one report due");
            };
            sent.push((due.total, due.is_last));
            metering.settle(pipe, (due.total, due.is_last), Some("allow".into()));
        }
        counts.close();
        let [due] = &metering.due(now, false)[..] else {
            panic!("the last report due");
        };
        sent.push((due.total, due.is_last));
        assert_eq!(
            sent,
            [(16 * GIB, false), (32 * GIB, false), (40 * GIB, true)]
        );
    }

    /// A web pipe reports its seconds while open, and once at its close the seconds until the
    /// close, however late the reporter gets to it; nothing is due after that.
    #[tokio::test(start_paused = true)]
    async fn a_web_pipe_s_time_stops_at_its_close() {
        let secret = Zeroizing::new("a-splice-secret-of-at-least-32-characters".to_owned());
        let metering = Metering::new(Meter::new("http://127.0.0.1:9/fn", &secret).expect("meter"));
        let counts = Arc::new(PipeCounts::default());
        let place = metering.reserve().expect("a place");
        let pipe = [2; 16];
        let grant = [0x63u8; 206];
        metering.register(
            place,
            Billed::Web { grant: &grant },
            &pipe,
            Arc::clone(&counts),
            Arc::new(|| {}),
        );
        tokio::time::advance(Duration::from_secs(6)).await;
        let [due] = &metering.due(Instant::now(), false)[..] else {
            panic!("one report due");
        };
        assert_eq!(due.body["event"], "web_time");
        assert_eq!(due.body["grant"], URL_SAFE_NO_PAD.encode([0x63u8; 16]));
        assert_eq!((due.total, due.is_last), (6, false));
        metering.settle(pipe, (6, false), Some("allow".into()));

        tokio::time::advance(Duration::from_secs(2)).await;
        counts.close();
        // The reporter comes to the closed pipe late, as when a report was in flight.
        tokio::time::advance(Duration::from_secs(10)).await;
        let [due] = &metering.due(Instant::now(), false)[..] else {
            panic!("the last report due");
        };
        assert_eq!((due.total, due.is_last), (8, true));
        assert!(metering.due(Instant::now(), false).is_empty());
        // A last report is made once, whatever came of it, as a link's is.
        metering.settle(pipe, (8, true), None);
        tokio::time::advance(Duration::from_secs(60)).await;
        assert!(metering.due(Instant::now(), false).is_empty());
    }

    /// A closed link pipe with more than one `MOST_GROWTH` chunk unreported must back off for
    /// `BYTES_EVERY` on billing errors instead of spinning immediately, and must release its
    /// `MOST_PIPES` slot after `CLOSED_FAIL_RETRIES` consecutive failures.
    #[tokio::test(start_paused = true)]
    async fn closed_large_pipe_backs_off_on_errors_and_releases_slot_after_bounded_retries() {
        let secret = Zeroizing::new("a-splice-secret-of-at-least-32-characters".to_owned());
        let metering = Metering::new(Meter::new("http://127.0.0.1:9/fn", &secret).expect("meter"));
        let counts = Arc::new(PipeCounts::default());
        counts.copied.store(40 * GIB, Ordering::Relaxed);
        counts.close();
        let link = rdx_guest::GuestLink::mint().expect("random source").id();
        let place = metering.reserve().expect("a place");
        let pipe = [3; 16];
        metering.register(
            place,
            Billed::Link {
                link,
                ticket: "ticket",
            },
            &pipe,
            Arc::clone(&counts),
            Arc::new(|| {}),
        );

        for attempt in 0..CLOSED_FAIL_RETRIES {
            let [due] = &metering.due(Instant::now(), false)[..] else {
                panic!("attempt {attempt} should produce one chunk report");
            };
            assert_eq!((due.total, due.is_last), (16 * GIB, false));
            metering.settle(pipe, (due.total, due.is_last), None);

            // Must not spin immediately or before BYTES_EVERY elapses (even if stopping).
            assert!(metering.due(Instant::now(), false).is_empty());
            assert!(metering.due(Instant::now(), true).is_empty());
            tokio::time::advance(BYTES_EVERY - Duration::from_millis(1)).await;
            assert!(metering.due(Instant::now(), false).is_empty());
            tokio::time::advance(Duration::from_millis(1)).await;
        }

        // After CLOSED_FAIL_RETRIES failures the closed pipe is dropped and its slot is freed.
        assert!(metering.due(Instant::now(), false).is_empty());
        assert!(metering
            .pipes
            .lock()
            .expect("metered pipes")
            .followed
            .is_empty());
    }
}
