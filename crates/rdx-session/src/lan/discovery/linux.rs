use super::{policy, Record, Snapshot};
use futures_util::{FutureExt, StreamExt};
use std::{
    collections::BTreeMap,
    future::Future,
    net::{Ipv4Addr, SocketAddr},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use zbus::{
    connection::Builder, message::Type, zvariant::OwnedObjectPath, Connection, MatchRule, Message,
    MessageStream,
};

const MAX_SERVICES: usize = 64;
const MAX_QUERIES: usize = 4;
const MAX_MESSAGE: usize = 4096;
const SIGNAL_QUEUE: usize = 128;
const SIGNALS_PER_TURN: usize = 16;
const CALL_TIMEOUT: Duration = Duration::from_secs(1);
const QUERY_TIMEOUT: Duration = Duration::from_secs(3);
const REFRESH: Duration = Duration::from_secs(5);
const EXPIRY: Duration = Duration::from_secs(15);
const POLL: Duration = Duration::from_millis(25);
const SERVER: &str = "org.freedesktop.Avahi.Server2";
const BROWSER: &str = "org.freedesktop.Avahi.ServiceBrowser";
const RESOLVER: &str = "org.freedesktop.Avahi.ServiceResolver";
const NAME: &str = "org.freedesktop.Avahi";

type Result<T> = std::result::Result<T, ()>;
type BrowseFields = (i32, i32, String, String, String, u32);
type FoundFields = (
    i32,
    i32,
    String,
    String,
    String,
    String,
    i32,
    String,
    u16,
    Vec<Vec<u8>>,
    u32,
);

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    interface: i32,
    protocol: i32,
    name: String,
}

struct Entry {
    id: u64,
    generation: u64,
    next: Instant,
    result: Option<Resolved>,
    settled: bool,
}
struct Resolved {
    route: SocketAddr,
    hint: Option<String>,
    expires: Instant,
}
struct Query {
    key: Key,
    id: u64,
    generation: u64,
    deadline: Instant,
}
#[derive(Default)]
struct Identity {
    next_id: u64,
    next_generation: u64,
}
impl Identity {
    fn id(&mut self) -> Result<u64> {
        allocate(&mut self.next_id)
    }
    fn generation(&mut self) -> Result<u64> {
        allocate(&mut self.next_generation)
    }
}
fn allocate(next: &mut u64) -> Result<u64> {
    *next = next.checked_add(1).ok_or(())?;
    Ok(*next)
}
struct Epoch {
    entries: BTreeMap<Key, Entry>,
    queries: BTreeMap<String, Query>,
    all_for_now: bool,
    overflow: bool,
}
impl Epoch {
    fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
            queries: BTreeMap::new(),
            all_for_now: false,
            overflow: false,
        }
    }
    fn add_entry(&mut self, key: Key, identities: &mut Identity, now: Instant) -> Result<()> {
        if !self.entries.contains_key(&key) {
            if self.entries.len() >= MAX_SERVICES {
                self.overflow = true;
                return Ok(());
            }
            self.entries.insert(
                key,
                Entry {
                    id: identities.id()?,
                    generation: 0,
                    next: now,
                    result: None,
                    settled: false,
                },
            );
        }
        Ok(())
    }
    /// Handles an Avahi signal exceeding [`MAX_MESSAGE`] without tearing down the epoch:
    /// an oversized resolver reply settles that single entry and returns its object path so
    /// the caller frees the resolver; an oversized browser signal marks the epoch partial.
    fn drop_oversized(
        &mut self,
        browser: &str,
        path: Option<&str>,
        now: Instant,
    ) -> Option<String> {
        let path = path?;
        if let Some(query) = self.queries.remove(path) {
            self.finish(&query, Ok(None), now);
            return Some(path.to_owned());
        }
        if path == browser {
            self.overflow = true;
        }
        None
    }
    fn snapshot(&mut self, now: Instant) -> Snapshot {
        let mut records = Vec::new();
        let interfaces = policy::interfaces();
        for (key, entry) in &mut self.entries {
            if entry.result.as_ref().is_some_and(|r| {
                r.expires <= now
                    || !policy::eligible_on(
                        &interfaces,
                        key.interface as u32,
                        match r.route.ip() {
                            std::net::IpAddr::V4(ip) => ip,
                            _ => unreachable!(),
                        },
                    )
            }) {
                entry.result = None;
                entry.settled = false;
            }
            if let Some(result) = &entry.result {
                records.push(Record {
                    id: entry.id,
                    generation: entry.generation,
                    name: key.name.clone(),
                    routes: vec![result.route],
                    key_hint: result.hint.clone(),
                });
            }
        }
        Snapshot {
            records,
            partial: self.overflow
                || !self.all_for_now
                || self.entries.values().any(|entry| !entry.settled),
            error: None,
        }
    }
    fn due(&self, now: Instant) -> Option<Key> {
        self.entries
            .iter()
            .filter(|(key, entry)| {
                entry.next <= now && !self.queries.values().any(|query| &query.key == *key)
            })
            .min_by_key(|(_, entry)| (entry.next, entry.id))
            .map(|(key, _)| key.clone())
    }
    fn finish(&mut self, query: &Query, result: Result<Option<Resolved>>, now: Instant) {
        if let Some(entry) = self
            .entries
            .get_mut(&query.key)
            .filter(|e| e.id == query.id && e.generation == query.generation)
        {
            entry.next = now + REFRESH;
            // An entry that was asked counts as settled whatever the answer: one announcement
            // that never resolves must not keep every snapshot partial (consumers then list
            // nothing). A failed entry lists nothing and is asked again on the next refresh.
            entry.settled = true;
            entry.result = result.ok().flatten();
        }
    }
}

fn name(value: &str) -> bool {
    !value.is_empty() && value.len() <= 63 && !value.chars().any(char::is_control)
}
fn local(value: &str) -> bool {
    value == "local" || value == "local."
}
fn key(fields: BrowseFields) -> Option<Key> {
    let (interface, protocol, name_value, kind, domain, _) = fields;
    (interface > 0 && protocol == 0 && name(&name_value) && kind == "_rdx._tcp" && local(&domain))
        .then_some(Key {
            interface,
            protocol,
            name: name_value,
        })
}
fn txt(fields: &[Vec<u8>]) -> Option<Option<String>> {
    policy::parse_txt_fields(fields)
}
fn resolved(key: &Key, fields: FoundFields, now: Instant) -> Result<Option<Resolved>> {
    let (interface, protocol, name, kind, domain, host, address_protocol, address, port, fields, _) =
        fields;
    if interface != key.interface
        || protocol != key.protocol
        || name != key.name
        || kind != "_rdx._tcp"
        || !local(&domain)
    {
        return Err(());
    }
    let Some(hint) = txt(&fields) else {
        return Ok(None);
    };
    let host = host.strip_suffix('.').unwrap_or(&host);
    let Ok(ip) = address.parse::<Ipv4Addr>() else {
        return Ok(None);
    };
    if address_protocol != 0
        || host.len() > 253
        || !host.to_ascii_lowercase().ends_with(".local")
        || host.chars().any(char::is_control)
        || port != crate::PUBLIC_PORT
        || !policy::eligible(interface as u32, ip)
    {
        return Ok(None);
    }
    Ok(Some(Resolved {
        route: SocketAddr::new(ip.into(), port),
        hint,
        expires: now + EXPIRY,
    }))
}

async fn stopped(stop: &AtomicBool) {
    while !stop.load(Ordering::Acquire) {
        tokio::time::sleep(POLL).await;
    }
}
async fn bounded<T>(future: impl Future<Output = zbus::Result<T>>) -> Result<T> {
    tokio::time::timeout(CALL_TIMEOUT, future)
        .await
        .map_err(|_| ())?
        .map_err(|_| ())
}
async fn call(
    connection: &Connection,
    owner: &str,
    path: &str,
    interface: &str,
    method: &str,
) -> Result<()> {
    bounded(connection.call_method(Some(owner), path, Some(interface), method, &())).await?;
    Ok(())
}
async fn owner(connection: &Connection) -> Result<String> {
    let reply = bounded(connection.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "GetNameOwner",
        &(NAME,),
    ))
    .await?;
    let owner: String = reply.body().deserialize().map_err(|_| ())?;
    zbus::names::UniqueName::try_from(owner.as_str()).map_err(|_| ())?;
    Ok(owner)
}
async fn free(connection: &Connection, owner: &str, path: &str) -> Result<()> {
    call(connection, owner, path, RESOLVER, "Free").await
}
async fn prepare(connection: &Connection, owner: &str, key: &Key) -> Result<OwnedObjectPath> {
    let reply = bounded(connection.call_method(
        Some(owner),
        "/",
        Some(SERVER),
        "ServiceResolverPrepare",
        &(
            key.interface,
            key.protocol,
            key.name.as_str(),
            "_rdx._tcp",
            "local",
            0_i32,
            0_u32,
        ),
    ))
    .await?;
    reply.body().deserialize().map_err(|_| ())
}
async fn run_epoch(
    connection: &Connection,
    output: &Mutex<Snapshot>,
    identities: &mut Identity,
) -> Result<()> {
    let owner_name = owner(connection).await?;
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender(owner_name.as_str())
        .map_err(|_| ())?
        .build();
    // Subscribe to the unique daemon before preparing any object. Start cannot race subscription.
    let mut signals = bounded(MessageStream::for_match_rule(
        rule,
        connection,
        Some(SIGNAL_QUEUE),
    ))
    .await?;
    let reply = bounded(connection.call_method(
        Some(owner_name.as_str()),
        "/",
        Some(SERVER),
        "ServiceBrowserPrepare",
        &(-1_i32, 0_i32, "_rdx._tcp", "local", 0_u32),
    ))
    .await?;
    let browser: OwnedObjectPath = reply.body().deserialize().map_err(|_| ())?;
    call(connection, &owner_name, browser.as_str(), BROWSER, "Start").await?;
    let mut state = Epoch::new();
    let mut next_owner_check = Instant::now() + Duration::from_secs(1);
    loop {
        for _ in 0..SIGNALS_PER_TURN {
            let Some(message) = signals.next().now_or_never() else {
                break;
            };
            let message = message.ok_or(())?.map_err(|_| ())?;
            event(
                connection,
                &owner_name,
                &browser,
                &mut state,
                identities,
                message,
            )
            .await?;
        }
        let now = Instant::now();
        let expired: Vec<_> = state
            .queries
            .iter()
            .filter(|(_, q)| q.deadline <= now)
            .map(|(path, _)| path.clone())
            .collect();
        for path in expired {
            let query = state.queries.remove(&path).ok_or(())?;
            free(connection, &owner_name, &path).await?;
            state.finish(&query, Err(()), now);
        }
        while state.queries.len() < MAX_QUERIES {
            let Some(key) = state.due(now) else {
                break;
            };
            let generation = identities.generation()?;
            let entry = state.entries.get_mut(&key).ok_or(())?;
            entry.generation = generation;
            let query = Query {
                key: key.clone(),
                id: entry.id,
                generation,
                deadline: now + QUERY_TIMEOUT,
            };
            let path = prepare(connection, &owner_name, &key).await?;
            if state.queries.contains_key(path.as_str()) || path == browser {
                return Err(());
            }
            state.queries.insert(path.to_string(), query);
            call(connection, &owner_name, path.as_str(), RESOLVER, "Start").await?;
        }
        *output.lock().unwrap_or_else(|e| e.into_inner()) = state.snapshot(Instant::now());
        if now >= next_owner_check {
            if owner(connection).await? != owner_name {
                return Err(());
            }
            next_owner_check = Instant::now() + Duration::from_secs(1);
        }
        tokio::time::sleep(POLL).await;
    }
}
async fn event(
    connection: &Connection,
    owner: &str,
    browser: &OwnedObjectPath,
    state: &mut Epoch,
    identities: &mut Identity,
    message: Message,
) -> Result<()> {
    let header = message.header();
    if header.sender().map(|s| s.as_str()) != Some(owner) {
        return Err(());
    }
    let now = Instant::now();
    if message.data().len() > MAX_MESSAGE {
        if let Some(path) = state.drop_oversized(
            browser.as_str(),
            header.path().map(|path| path.as_str()),
            now,
        ) {
            free(connection, owner, &path).await?;
        }
        return Ok(());
    }
    let path = header.path().ok_or(())?;
    let interface = header.interface().ok_or(())?.as_str();
    let member = header.member().ok_or(())?.as_str();
    if path.as_str() == browser.as_str() {
        if interface != BROWSER {
            return Err(());
        }
        match member {
            "AllForNow" => {
                message.body().deserialize::<()>().map_err(|_| ())?;
                state.all_for_now = true;
            }
            "CacheExhausted" => {
                message.body().deserialize::<()>().map_err(|_| ())?;
            }
            "Failure" => return Err(()),
            "ItemNew" | "ItemRemove" => {
                let Some(key) = key(message.body().deserialize().map_err(|_| ())?) else {
                    return Ok(());
                };
                if member == "ItemNew" {
                    if !policy::interfaces()
                        .iter()
                        .any(|i| i.index == key.interface as u32)
                    {
                        return Ok(());
                    }
                    state.add_entry(key, identities, now)?;
                } else {
                    state.entries.remove(&key);
                    let paths: Vec<_> = state
                        .queries
                        .iter()
                        .filter(|(_, q)| q.key == key)
                        .map(|(path, _)| path.clone())
                        .collect();
                    for path in paths {
                        state.queries.remove(&path);
                        free(connection, owner, &path).await?;
                    }
                }
            }
            _ => return Err(()),
        }
    } else if let Some(query) = state.queries.remove(path.as_str()) {
        if interface != RESOLVER {
            return Err(());
        }
        let result = match member {
            "Found" => resolved(
                &query.key,
                message.body().deserialize().map_err(|_| ())?,
                now,
            ),
            "Failure" => Err(()),
            _ => return Err(()),
        };
        free(connection, owner, path.as_str()).await?;
        state.finish(&query, result, now);
    }
    Ok(())
}

pub(super) fn browse(output: Arc<Mutex<Snapshot>>, stop: Arc<AtomicBool>) {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };
    runtime.block_on(async {
        let mut identities = Identity::default();
        while !stop.load(Ordering::Acquire) {
            let connect = async {
                let builder = Builder::address("unix:path=/run/dbus/system_bus_socket").map_err(|_| ())?
                    .max_queued(SIGNAL_QUEUE).method_timeout(CALL_TIMEOUT);
                bounded(builder.build()).await
            };
            let connection = tokio::select! { biased; _ = stopped(&stop) => break, result = connect => result };
            if let Ok(connection) = connection {
                tokio::select! { biased; _ = stopped(&stop) => (), _ = run_epoch(&connection, &output, &mut identities) => () }
                *output.lock().unwrap_or_else(|e| e.into_inner()) = Snapshot { records: Vec::new(), partial: true, error: None };
                let _ = tokio::time::timeout(Duration::from_millis(250), connection.close()).await;
            }
            tokio::select! { biased; _ = stopped(&stop) => break, _ = tokio::time::sleep(Duration::from_secs(2)) => () }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn raw_txt_bounds_precede_normalization() {
        assert_eq!(txt(&[b"v=1".to_vec()]), Some(None));
        assert_eq!(txt(&[b"v=1".to_vec(), b"v=1".to_vec()]), None);
        assert_eq!(txt(&[b"v=1".to_vec(), vec![b'x'; 256]]), None);
        assert_eq!(
            txt(&[b"v=1".to_vec(), vec![b'x'; 255], vec![b'y'; 252]]),
            None
        );
        assert_eq!(
            txt(&[b"v=1".to_vec(), vec![b'x'; 255], vec![b'y'; 251]]),
            Some(None)
        );
    }
    #[test]
    fn txt_preserves_duplicate_and_invalid_key_fields() {
        let key = [b"key=".as_slice(), &[b'a'; 64]].concat();
        assert_eq!(
            txt(&[b"v=1".to_vec(), key.clone()]),
            Some(Some("a".repeat(64)))
        );
        assert_eq!(txt(&[b"v=1".to_vec(), key.clone(), key]), None);
        assert_eq!(txt(&[b"v=1".to_vec(), b"key=short".to_vec()]), None);
        assert_eq!(txt(&[b"v=2".to_vec()]), None);
    }
    #[test]
    fn browse_admits_only_scoped_ipv4_rdx_service_names() {
        let fields = (
            7,
            0,
            "fixture".to_owned(),
            "_rdx._tcp".to_owned(),
            "local".to_owned(),
            0,
        );
        assert!(key(fields.clone()).is_some());
        let mut wrong = fields.clone();
        wrong.0 = 0;
        assert!(key(wrong).is_none());
        let mut wrong = fields.clone();
        wrong.1 = 1;
        assert!(key(wrong).is_none());
        let mut wrong = fields.clone();
        wrong.2 = "fixture\n".into();
        assert!(key(wrong).is_none());
        let mut wrong = fields.clone();
        wrong.3 = "_other._tcp".into();
        assert!(key(wrong).is_none());
        let mut wrong = fields;
        wrong.4 = "example.invalid".into();
        assert!(key(wrong).is_none());
    }
    #[test]
    fn resolver_provenance_cannot_change_the_browse_scope() {
        let key = Key {
            interface: 7,
            protocol: 0,
            name: "fixture".into(),
        };
        let raw = (
            8,
            0,
            "fixture".into(),
            "_rdx._tcp".into(),
            "local".into(),
            "fixture.local".into(),
            0,
            "192.0.2.1".into(),
            crate::PUBLIC_PORT,
            vec![b"v=1".to_vec()],
            0,
        );
        assert!(resolved(&key, raw, Instant::now()).is_err());
    }
    #[test]
    fn identities_do_not_repeat_between_epochs_or_wrap() {
        let mut identities = Identity::default();
        assert_eq!(identities.id(), Ok(1));
        let _new_epoch = Epoch::new();
        assert_eq!(identities.id(), Ok(2));
        identities.next_generation = u64::MAX;
        assert_eq!(identities.generation(), Err(()));
    }
    #[test]
    fn completed_queries_release_fair_scheduling_and_stale_results_fail_closed() {
        let now = Instant::now();
        let mut state = Epoch::new();
        for id in 1..=5 {
            let key = Key {
                interface: 1,
                protocol: 0,
                name: format!("fixture-{id}"),
            };
            state.entries.insert(
                key,
                Entry {
                    id,
                    generation: id,
                    next: now,
                    result: None,
                    settled: false,
                },
            );
        }
        for id in 1..=5 {
            let key = state.due(now).unwrap();
            let query = Query {
                key,
                id,
                generation: id,
                deadline: now,
            };
            state.finish(&query, Ok(None), now);
        }
        assert!(state.due(now).is_none());
        assert!(state.entries.values().all(|entry| entry.settled));
        let key = state.due(now + REFRESH).unwrap();
        let stale = Query {
            key: key.clone(),
            id: 1,
            generation: 0,
            deadline: now,
        };
        // An answer to an earlier generation is ignored: applied, it would move the entry's
        // next refresh a second later and let another entry go first.
        state.finish(&stale, Err(()), now + Duration::from_secs(1));
        assert!(state.entries[&key].settled);
        assert_eq!(state.due(now + REFRESH), Some(key));
    }
    #[test]
    fn an_entry_that_never_resolves_settles_and_is_asked_again_on_refresh() {
        let now = Instant::now();
        let mut state = Epoch::new();
        state.all_for_now = true;
        let key = Key {
            interface: 1,
            protocol: 0,
            name: "fixture".into(),
        };
        state.entries.insert(
            key.clone(),
            Entry {
                id: 1,
                generation: 1,
                next: now,
                result: None,
                settled: false,
            },
        );
        let query = Query {
            key: key.clone(),
            id: 1,
            generation: 1,
            deadline: now,
        };
        state.finish(&query, Err(()), now);
        let snapshot = state.snapshot(now);
        assert!(!snapshot.partial);
        assert!(snapshot.records.is_empty());
        assert!(state.due(now).is_none());
        assert_eq!(state.due(now + REFRESH), Some(key));
    }
    #[test]
    fn completeness_requires_all_for_now_and_settled_initial_queries() {
        let mut state = Epoch::new();
        assert!(state.snapshot(Instant::now()).partial);
        state.all_for_now = true;
        assert!(!state.snapshot(Instant::now()).partial);
        state.entries.insert(
            Key {
                interface: 1,
                protocol: 0,
                name: "fixture".into(),
            },
            Entry {
                id: 1,
                generation: 1,
                next: Instant::now(),
                result: None,
                settled: false,
            },
        );
        assert!(state.snapshot(Instant::now()).partial);
    }
    #[test]
    fn excess_services_mark_partial_without_tearing_down_the_epoch() {
        let now = Instant::now();
        let mut identities = Identity::default();
        let mut state = Epoch::new();
        state.all_for_now = true;
        let first = Key {
            interface: 1,
            protocol: 0,
            name: "fixture-0".into(),
        };
        for index in 0..MAX_SERVICES {
            let key = Key {
                interface: 1,
                protocol: 0,
                name: format!("fixture-{index}"),
            };
            assert_eq!(state.add_entry(key.clone(), &mut identities, now), Ok(()));
            let entry = state.entries.get_mut(&key).unwrap();
            entry.settled = true;
        }
        assert!(!state.snapshot(now).partial);
        let overflow = Key {
            interface: 1,
            protocol: 0,
            name: "fixture-overflow".into(),
        };
        assert_eq!(
            state.add_entry(overflow.clone(), &mut identities, now),
            Ok(()),
            "excess service must be dropped instead of failing the epoch"
        );
        assert_eq!(state.entries.len(), MAX_SERVICES);
        assert!(state.entries.contains_key(&first));
        assert!(!state.entries.contains_key(&overflow));
        assert!(state.snapshot(now).partial);
    }
    #[test]
    fn oversized_resolver_signal_settles_only_that_entry_without_marking_partial() {
        let now = Instant::now();
        let mut identities = Identity::default();
        let mut state = Epoch::new();
        state.all_for_now = true;
        let good = Key {
            interface: 1,
            protocol: 0,
            name: "good".into(),
        };
        let oversized = Key {
            interface: 1,
            protocol: 0,
            name: "oversized".into(),
        };
        state.add_entry(good.clone(), &mut identities, now).unwrap();
        state
            .add_entry(oversized.clone(), &mut identities, now)
            .unwrap();
        state.entries.get_mut(&good).unwrap().settled = true;
        let bad_entry = state.entries.get_mut(&oversized).unwrap();
        bad_entry.generation = 1;
        state.queries.insert(
            "/resolver/1".into(),
            Query {
                key: oversized.clone(),
                id: bad_entry.id,
                generation: 1,
                deadline: now + QUERY_TIMEOUT,
            },
        );
        assert_eq!(
            state
                .drop_oversized("/browser/0", Some("/resolver/1"), now)
                .as_deref(),
            Some("/resolver/1")
        );
        assert!(state.queries.is_empty());
        assert!(state.entries[&oversized].settled);
        assert!(state.entries[&oversized].result.is_none());
        assert!(state.entries.contains_key(&good));
        assert!(
            !state.snapshot(now).partial,
            "one peer's oversized TXT must not poison discovery completeness"
        );
        assert_eq!(
            state.drop_oversized("/browser/0", Some("/browser/0"), now),
            None
        );
        assert!(state.snapshot(now).partial);
    }
}
