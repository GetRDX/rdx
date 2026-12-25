//! The host's side of billing (`docs/superpowers/specs/2026-10-20-guest-billing-ticket.md`,
//! "Host to `guest-links`"): a link minted for billing is reported `created` by its ticket and
//! shown only once billing answered `created` or `exists`; a link turned off is reported
//! `ended`; and every half minute on the service's clock the host asks which of the links it
//! holds were revoked. The plan, its holder and the link's kind are never sent.
//!
//! One thread of its own does all of it, on a runtime of its own with one HTTP client, taking
//! jobs from a bounded queue. Nothing here runs on the guest runtime or a session's thread, and
//! nothing waits under a lock. `judge` reads none of this.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    thread::JoinHandle,
    time::{Instant, SystemTime},
};

use rdx_guest::{Control, LinkId};
use reqwest::{header::CONTENT_TYPE, Client, StatusCode, Url};
use serde_json::{json, Value};
use tokio::{
    sync::{mpsc, watch},
    time::{sleep, timeout, Duration},
};

use crate::{dial::Clock, service::BillingRefusal, ticket::Ticket};

/// How long a report may take to connect, and in all.
const CONNECT_LIMIT: Duration = Duration::from_secs(5);
const REPORT_LIMIT: Duration = Duration::from_secs(10);
/// The most of an answer that is read: sixteen ids and their JSON.
const ANSWER_LIMIT: usize = 16 * 1024;
/// The links that may wait to be reported `created`. A mint that finds this many waiting is
/// refused.
const QUEUE: usize = 64;
/// The most links billing takes in one ask about revokes.
const MOST_ASKED: usize = 16;
/// How often the reporter reads the service's clock for its next ask about revoked links.
const TICK: Duration = Duration::from_millis(250);
/// How often, on the service's clock, billing is asked which held links were revoked.
const POLL_EVERY: Duration = Duration::from_secs(30);
/// How long a stopping reporter goes on reporting the links that ended before the stop.
const STOP_DRAIN: Duration = Duration::from_secs(2);

/// A link to report `created`.
pub(crate) struct Created {
    pub(crate) id: LinkId,
    pub(crate) ticket: Ticket,
    pub(crate) url: Url,
    pub(crate) ends: SystemTime,
    pub(crate) control: Control,
    pub(crate) host_name: String,
}

pub(crate) enum Job {
    Created(Box<Created>),
    /// The link opens nothing more. Reported only for a link billing registered.
    Ended(LinkId),
}

/// What billing's answers come to, for the service to act on.
pub(crate) enum Answer {
    Registered(LinkId),
    Refused(LinkId, BillingRefusal),
    Revoked(LinkId),
    /// An ask about these links failed; said once to each until an ask about it is answered.
    Unreachable(Vec<LinkId>),
}

pub(crate) type Answers = Box<dyn Fn(Answer) + Send>;

/// The reporter's thread, its queue and its stop.
///
/// One queue keeps the jobs in order, so a link's `ended` always follows its `created`. Only
/// `created` is bounded, by the links waiting for it; an `ended` is never refused, since a
/// link it is not reported for would be held, and asked about, after it closed. It is one
/// small job per billed link, and links are minted only while fewer than 64 wait.
pub(crate) struct Reporter {
    jobs: mpsc::UnboundedSender<Job>,
    waiting: Arc<AtomicUsize>,
    stop: watch::Sender<bool>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

/// Billing's address, if it is one a host may report to.
pub(crate) fn address(text: &str) -> Option<Url> {
    rdx_control::guest::billing_address(text).ok()?;
    Url::parse(text).ok()
}

impl Reporter {
    pub(crate) fn start(clock: Clock, answers: Answers) -> Option<Self> {
        let client = crate::wire::billing_client(CONNECT_LIMIT, REPORT_LIMIT).ok()?;
        let (jobs, inbox) = mpsc::unbounded_channel();
        let (stop, stopped) = watch::channel(false);
        let waiting = Arc::new(AtomicUsize::new(0));
        let run = Run {
            client,
            clock,
            answers,
            held: HashMap::new(),
            next_poll: None,
            told_unreachable: HashSet::new(),
            waiting: Arc::clone(&waiting),
        };
        let thread = std::thread::Builder::new()
            .name("rdx-guest-billing".into())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build();
                // Without a runtime the queue closes, and every later job is refused.
                if let Ok(runtime) = runtime {
                    runtime.block_on(run.run(inbox, stopped));
                    // Bound blocking-pool teardown (e.g. reqwest DNS resolution) so
                    // Reporter::stop(true) never hangs past STOP_DRAIN.
                    runtime.shutdown_timeout(Duration::from_millis(100));
                }
            })
            .ok()?;
        Some(Self {
            jobs,
            waiting,
            stop,
            thread: Mutex::new(Some(thread)),
        })
    }

    /// Hands a link to report `created` to the reporter without waiting. False when 64 wait
    /// already, or the reporter has ended.
    pub(crate) fn send_created(&self, created: Created) -> bool {
        if self.waiting.fetch_add(1, Ordering::AcqRel) >= QUEUE {
            self.waiting.fetch_sub(1, Ordering::AcqRel);
            return false;
        }
        if self.jobs.send(Job::Created(Box::new(created))).is_err() {
            self.waiting.fetch_sub(1, Ordering::AcqRel);
            return false;
        }
        true
    }

    /// Hands the reporter a link that ended, without waiting; never refused while the
    /// reporter runs. Reported only if billing registered the link.
    pub(crate) fn send_ended(&self, id: LinkId) {
        // Refused only once the reporter has ended, when nothing more is reported at all.
        let _ = self.jobs.send(Job::Ended(id));
    }

    /// Stops the reporter: a report in flight is dropped, and those of links that already
    /// ended are made for two seconds more. With `join`, waits for that.
    pub(crate) fn stop(&self, join: bool) {
        let _ = self.stop.send(true);
        let thread = self.thread.lock().expect("billing thread").take();
        if let (true, Some(thread)) = (join, thread) {
            let _ = thread.join();
        }
    }
}

/// A link billing registered: where it was reported, and its ticket.
struct Held {
    url: Url,
    ticket: Ticket,
}

struct Run {
    client: Client,
    clock: Clock,
    answers: Answers,
    held: HashMap<LinkId, Held>,
    next_poll: Option<Instant>,
    /// The held links whose askers were told that billing could not be asked, since an ask
    /// about them last succeeded.
    told_unreachable: HashSet<LinkId>,
    /// The `created` jobs in the queue.
    waiting: Arc<AtomicUsize>,
}

impl Run {
    async fn run(
        mut self,
        mut inbox: mpsc::UnboundedReceiver<Job>,
        mut stopped: watch::Receiver<bool>,
    ) {
        loop {
            let job = tokio::select! {
                biased;
                _ = stopped.wait_for(|is_stopped| *is_stopped) => break,
                job = inbox.recv() => match job {
                    Some(job) => Some(job),
                    None => break,
                },
                () = sleep(TICK) => None,
            };
            if let Some(job) = job {
                self.handle(job, &mut stopped).await;
            }
            if self.is_poll_due() {
                self.poll(&mut stopped).await;
            }
        }
        let drain = async {
            while let Ok(job) = inbox.try_recv() {
                if let Job::Ended(id) = job {
                    self.end(id).await;
                }
            }
        };
        let _ = timeout(STOP_DRAIN, drain).await;
    }

    async fn handle(&mut self, job: Job, stopped: &mut watch::Receiver<bool>) {
        match job {
            Job::Created(created) => {
                self.waiting.fetch_sub(1, Ordering::AcqRel);
                self.create(*created, stopped).await;
            }
            Job::Ended(id) => {
                tokio::select! {
                    biased;
                    _ = stopped.wait_for(|is_stopped| *is_stopped) => {}
                    () = self.end(id) => {}
                }
            }
        }
    }

    async fn create(&mut self, created: Created, stopped: &mut watch::Receiver<bool>) {
        let control = match created.control {
            Control::ViewOnly => "view",
            Control::Input => "input",
        };
        let body = json!({
            "op": "created",
            "link": created.id.text(),
            "ticket": created.ticket.as_str(),
            "expires_at": rfc3339(created.ends),
            "control": control,
            "host_name": listed_name(&created.host_name),
        });
        let answer = tokio::select! {
            biased;
            // The service is stopping, and the link closes with it.
            _ = stopped.wait_for(|is_stopped| *is_stopped) => return,
            answer = post(&self.client, &created.url, &body) => answer,
        };
        match registered(answer) {
            Ok(()) => {
                let held = Held {
                    url: created.url,
                    ticket: created.ticket,
                };
                self.held.insert(created.id, held);
                if self.next_poll.is_none() {
                    self.next_poll = Some((self.clock)().mono + POLL_EVERY);
                }
                (self.answers)(Answer::Registered(created.id));
            }
            Err(refusal) => (self.answers)(Answer::Refused(created.id, refusal)),
        }
    }

    /// Reports a registered link ended. Billing's answer changes nothing here.
    async fn end(&mut self, id: LinkId) {
        let Some(held) = self.held.remove(&id) else {
            return;
        };
        self.told_unreachable.remove(&id);
        if self.held.is_empty() {
            self.next_poll = None;
        }
        let body = json!({ "op": "ended", "link": id.text(), "ticket": held.ticket.as_str() });
        let _ = post(&self.client, &held.url, &body).await;
    }

    fn is_poll_due(&self) -> bool {
        self.next_poll.is_some_and(|due| (self.clock)().mono >= due)
    }

    /// Asks billing which of the held links were revoked, and only about those, at most 16 in
    /// one ask. A revoked one is turned off; an ask that fails changes nothing, and is said
    /// once to each link it asked about, until an ask about that link succeeds.
    async fn poll(&mut self, stopped: &mut watch::Receiver<bool>) {
        self.next_poll = Some((self.clock)().mono + POLL_EVERY);
        let mut by_address: HashMap<Url, Vec<LinkId>> = HashMap::new();
        for (id, held) in &self.held {
            by_address.entry(held.url.clone()).or_default().push(*id);
        }
        for (url, ids) in by_address {
            for asked in ids.chunks(MOST_ASKED) {
                if !self.ask_revoked(&url, asked, stopped).await {
                    return;
                }
            }
        }
        if self.held.is_empty() {
            self.next_poll = None;
        }
    }

    /// One ask about `asked`, all held and reported to `url`. False when the service stopped.
    async fn ask_revoked(
        &mut self,
        url: &Url,
        asked: &[LinkId],
        stopped: &mut watch::Receiver<bool>,
    ) -> bool {
        let links: Vec<Value> = asked
            .iter()
            .filter_map(|id| {
                let held = self.held.get(id)?;
                Some(json!({ "link": id.text(), "ticket": held.ticket.as_str() }))
            })
            .collect();
        let body = json!({ "op": "revoked", "links": links });
        let answer = tokio::select! {
            biased;
            _ = stopped.wait_for(|is_stopped| *is_stopped) => return false,
            answer = post(&self.client, url, &body) => answer,
        };
        let Some(revoked) = revoked(answer) else {
            let untold: Vec<LinkId> = asked
                .iter()
                .copied()
                .filter(|id| self.told_unreachable.insert(*id))
                .collect();
            if !untold.is_empty() {
                (self.answers)(Answer::Unreachable(untold));
            }
            return true;
        };
        for id in asked {
            self.told_unreachable.remove(id);
            if revoked.contains(&id.text()) {
                self.held.remove(id);
                (self.answers)(Answer::Revoked(*id));
            }
        }
        true
    }
}

/// The most characters of a host name billing lists.
const LONGEST_NAME: usize = 64;

/// The host's name as billing lists it: no control characters, at most 64 characters, and a
/// word of its own for a host the system gives no name.
fn listed_name(name: &str) -> String {
    let listed: String = name
        .chars()
        .filter(|character| !character.is_control())
        .take(LONGEST_NAME)
        .collect();
    let listed = listed.trim();
    if listed.is_empty() {
        rdx_words::guest::UNNAMED_HOST.to_owned()
    } else {
        listed.to_owned()
    }
}

/// The status and JSON body of billing's answer to `body`, or `None` for a request that failed
/// or a body past the limit. A body that is not JSON reads as `null`.
async fn post(client: &Client, url: &Url, body: &Value) -> Option<(StatusCode, Value)> {
    let response = client
        .post(url.clone())
        .header(CONTENT_TYPE, "application/json")
        .body(body.to_string())
        .send()
        .await
        .ok()?;
    let status = response.status();
    let answer = crate::wire::bounded_body(response, ANSWER_LIMIT).await?;
    Some((
        status,
        serde_json::from_slice(&answer).unwrap_or(Value::Null),
    ))
}

/// Only a 200 that says `created` or `exists` registers a link. Billing's own refusals keep
/// their reason; anything else is `Unavailable`.
fn registered(answer: Option<(StatusCode, Value)>) -> Result<(), BillingRefusal> {
    let Some((status, body)) = answer else {
        return Err(BillingRefusal::Unavailable);
    };
    let result = body["result"].as_str();
    if status == StatusCode::OK && matches!(result, Some("created" | "exists")) {
        return Ok(());
    }
    Err(match body["error"].as_str() {
        Some("forbidden") => BillingRefusal::Forbidden,
        Some("conflict") => BillingRefusal::Conflict,
        Some("bad_end") => BillingRefusal::BadEnd,
        Some("ended") => BillingRefusal::Ended,
        Some("unknown_issue") => BillingRefusal::UnknownIssue,
        _ => BillingRefusal::Unavailable,
    })
}

/// The ids billing says were revoked, from a 200 whose `revoked` lists only text.
fn revoked(answer: Option<(StatusCode, Value)>) -> Option<HashSet<String>> {
    let (status, body) = answer?;
    if status != StatusCode::OK {
        return None;
    }
    body["revoked"]
        .as_array()?
        .iter()
        .map(|id| id.as_str().map(str::to_owned))
        .collect()
}

/// `time` in RFC 3339, in UTC, to the second below it: a link's reported end is never later
/// than its own.
pub(crate) fn rfc3339(time: SystemTime) -> String {
    let secs = time
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let (days, rest) = (secs / 86_400, secs % 86_400);
    let (year, month, day) = civil(days);
    let (hour, minute, second) = (rest / 3600, rest % 3600 / 60, rest % 60);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// The proleptic Gregorian date `days` after 1970-01-01 (Howard Hinnant's `civil_from_days`).
fn civil(days: u64) -> (u64, u64, u64) {
    let shifted = days + 719_468;
    let era = shifted / 146_097;
    let of_era = shifted % 146_097;
    let year_of_era = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * of_year + 2) / 153;
    let day = of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake_http::{json, FakeHttp};

    /// Billing takes at most 16 links in one ask about revokes and refuses the whole ask past
    /// that, so a host that holds more (one that closed but is not yet reported ended beside
    /// sixteen live) asks about them in parts and learns of every revoke.
    #[tokio::test]
    async fn seventeen_held_links_are_asked_about_in_parts_of_at_most_sixteen() {
        let relay = FakeHttp::start(Arc::new(|request: &Value| {
            let links = request["links"].as_array().map_or(0, Vec::len);
            if links > 16 {
                return json(400, json!({ "error": "bad_request" }));
            }
            let first = request["links"][0]["link"].clone();
            json(200, json!({ "revoked": [first] }))
        }));
        let url = Url::parse(&relay.url()).expect("an address");
        let revoked = Arc::new(Mutex::new(Vec::new()));
        let heard = Arc::clone(&revoked);
        let mut run = Run {
            client: crate::wire::billing_client(CONNECT_LIMIT, REPORT_LIMIT).expect("a client"),
            clock: crate::service::system_clock(),
            answers: Box::new(move |answer| {
                if let Answer::Revoked(id) = answer {
                    heard.lock().unwrap().push(id);
                }
            }),
            held: HashMap::new(),
            next_poll: None,
            told_unreachable: HashSet::new(),
            waiting: Arc::default(),
        };
        let seed = [0x22; 32];
        let usage = crate::ticket::UsageKey::from_seed(&seed);
        for _ in 0..17 {
            let id = rdx_guest::GuestLink::mint().expect("random source").id();
            let ticket = usage.ticket(id);
            run.held.insert(
                id,
                Held {
                    url: url.clone(),
                    ticket,
                },
            );
        }
        let (_stop, mut stopped) = watch::channel(false);
        run.poll(&mut stopped).await;
        let mut sizes: Vec<usize> = relay
            .drain()
            .iter()
            .map(|seen| seen.body["links"].as_array().map_or(0, Vec::len))
            .collect();
        sizes.sort_unstable();
        assert_eq!(sizes, [1, 16]);
        assert_eq!(revoked.lock().unwrap().len(), 2);
        assert_eq!(run.held.len(), 15);
    }

    /// Read from another clock (Python's `datetime`), not from this one.
    #[test]
    fn an_end_is_written_in_rfc_3339_to_the_second_below() {
        let at =
            |secs: u64, nanos: u32| SystemTime::UNIX_EPOCH + std::time::Duration::new(secs, nanos);
        for (time, text) in [
            (at(0, 0), "1970-01-01T00:00:00Z"),
            (at(951_782_400, 0), "2000-02-29T00:00:00Z"),
            (at(2_000_000_000, 999_999_999), "2033-05-18T03:33:20Z"),
            (at(4_102_444_799, 0), "2099-12-31T23:59:59Z"),
        ] {
            assert_eq!(rfc3339(time), text);
        }
    }
}
