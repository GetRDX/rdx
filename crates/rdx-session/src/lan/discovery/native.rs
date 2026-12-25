use super::policy::{eligible, interfaces, parse_txt};
#[cfg(feature = "host")]
use super::{Publication, PublicationState};
use super::{Record, Snapshot};
#[cfg(feature = "host")]
use std::sync::{atomic::AtomicI32, mpsc::Receiver};
use std::{
    cell::RefCell,
    collections::{BTreeMap, VecDeque},
    ffi::{c_char, c_void, CStr, CString},
    net::{Ipv4Addr, SocketAddr},
    ptr,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

type Service = *mut c_void;
type BrowseCallback = unsafe extern "C" fn(
    Service,
    u32,
    u32,
    i32,
    *const c_char,
    *const c_char,
    *const c_char,
    *mut c_void,
);
type ResolveCallback = unsafe extern "C" fn(
    Service,
    u32,
    u32,
    i32,
    *const c_char,
    *const c_char,
    u16,
    u16,
    *const u8,
    *mut c_void,
);
type AddressCallback = unsafe extern "C" fn(
    Service,
    u32,
    u32,
    i32,
    *const c_char,
    *const libc::sockaddr,
    u32,
    *mut c_void,
);
#[link(name = "System")]
unsafe extern "C" {
    fn DNSServiceBrowse(
        reference: *mut Service,
        flags: u32,
        interface: u32,
        kind: *const c_char,
        domain: *const c_char,
        callback: BrowseCallback,
        context: *mut c_void,
    ) -> i32;
    fn DNSServiceResolve(
        reference: *mut Service,
        flags: u32,
        interface: u32,
        name: *const c_char,
        kind: *const c_char,
        domain: *const c_char,
        callback: ResolveCallback,
        context: *mut c_void,
    ) -> i32;
    fn DNSServiceGetAddrInfo(
        reference: *mut Service,
        flags: u32,
        interface: u32,
        protocol: u32,
        hostname: *const c_char,
        callback: AddressCallback,
        context: *mut c_void,
    ) -> i32;
    fn DNSServiceRegister(
        reference: *mut Service,
        flags: u32,
        interface: u32,
        name: *const c_char,
        kind: *const c_char,
        domain: *const c_char,
        host: *const c_char,
        port: u16,
        txt_len: u16,
        txt: *const c_void,
        callback: Option<
            unsafe extern "C" fn(
                Service,
                u32,
                i32,
                *const c_char,
                *const c_char,
                *const c_char,
                *mut c_void,
            ),
        >,
        context: *mut c_void,
    ) -> i32;
    fn DNSServiceRefSockFD(reference: Service) -> i32;
    fn DNSServiceProcessResult(reference: Service) -> i32;
    fn DNSServiceRefDeallocate(reference: Service);
}
mod check;
pub(super) use check::Check;

const KIND: &CStr = c"_rdx._tcp";
const DOMAIN: &CStr = c"local.";
const ADD: u32 = 2;
const MORE: u32 = 1;
/// DNS-SD's `kDNSServiceErr_Unknown`, for a call that failed without saying why.
const UNKNOWN: i32 = -65537;
/// How long a browse reports what the browse before it ended with. The system refuses a
/// browse within a moment of its start, and tells it then of everything that is announced,
/// so one that has run this long was neither refused again nor told of more than it keeps.
const SETTLE: Duration = Duration::from_secs(2);
/// The most instances a browse keeps. Any device can announce any number of them.
const MAX_INSTANCES: usize = 64;
/// The most addresses kept of one instance: its host is asked at each of them in turn.
const MAX_ADDRESSES: usize = 4;
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    interface: u32,
    name: String,
}
enum Event {
    Browse(Key, bool),
    Resolved(u64, u64, String, Option<String>),
    Address(u64, u64, Option<Ipv4Addr>, bool, bool),
    Failed(u64, u64),
}
#[derive(Default)]
struct Queue {
    events: VecDeque<Event>,
    partial: bool,
    #[cfg(feature = "host")]
    registrations: usize,
    /// The first code the system gave for ending the browse or refusing a registration.
    error: Option<i32>,
}
struct Context {
    queue: Rc<RefCell<Queue>>,
    id: u64,
    generation: u64,
    interface: u32,
}
impl Context {
    fn push(&self, event: Event) {
        let mut queue = self.queue.borrow_mut();
        if queue.events.len() < 128 {
            queue.events.push_back(event);
        } else {
            queue.partial = true;
        }
    }
}
impl Queue {
    /// The system ended the browse, or refused a registration, with `error`. The code is
    /// kept: it is the only way to learn that the system does not allow this program on the
    /// local network.
    fn fail(&mut self, error: i32) {
        self.partial = true;
        self.error.get_or_insert(error);
    }
    /// Why the browse this queue belongs to cannot go on, when it cannot.
    /// Only a system error ends the browse; capacity overflow drops excess advertisements and
    /// marks snapshots partial without wiping valid discovered hosts in a restart loop.
    fn ended(&self) -> Option<Ended> {
        self.error.map(Ended::BySystem)
    }
}
/// Goes by what taking a service's results gave ([`Reference::poll`]), for the browse and
/// for the registrations alike. The system can give its code for ending a service there as
/// well as to the service's callback, and which of the two macOS uses for a program it does
/// not allow on the local network was never seen, so the code is kept from either. Whether
/// the service goes on.
///
/// The queue is taken only here, after the results were: the callbacks that run while they
/// are taken write to it.
fn took(queue: &RefCell<Queue>, results: Result<(), i32>) -> bool {
    if let Err(error) = results {
        queue.borrow_mut().fail(error);
    }
    results.is_ok()
}
/// Why a browse ended that was not stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ended {
    /// The system ended it, with this code.
    BySystem(i32),
}
impl Ended {
    /// The system's code, where the system ended the browse.
    fn code(self) -> Option<i32> {
        match self {
            Self::BySystem(code) => Some(code),
        }
    }
}
/// A service the system runs for this program, and what its callbacks are handed: a browse's
/// or a registration's [`Context`], or the Local Network check's ([`check`]).
struct Reference<C = Context> {
    raw: Service,
    _context: Box<C>,
}
impl<C> Reference<C> {
    /// The service `create` starts, or the system's code for not starting it.
    fn create(
        context: C,
        create: impl FnOnce(*mut Service, *mut c_void) -> i32,
    ) -> Result<Self, i32> {
        let mut context = Box::new(context);
        let mut raw = ptr::null_mut();
        let error = create(&mut raw, (&mut *context as *mut C).cast());
        if error != 0 || raw.is_null() {
            if !raw.is_null() {
                unsafe { DNSServiceRefDeallocate(raw) };
            }
            return Err(if error != 0 { error } else { UNKNOWN });
        }
        Ok(Self {
            raw,
            _context: context,
        })
    }
    /// Takes what the system has ready for the service, without waiting for any. The error
    /// is the system's code for ending the service, which it can give here as well as to
    /// the service's callback, or `UNKNOWN` where the connection to the system failed.
    fn poll(&self) -> Result<(), i32> {
        let fd = unsafe { DNSServiceRefSockFD(self.raw) };
        if fd < 0 {
            return Err(UNKNOWN);
        }
        let mut poll = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut poll, 1, 0) };
        if ready < 0 || poll.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            return Err(UNKNOWN);
        }
        if ready == 0 {
            return Ok(());
        }
        match unsafe { DNSServiceProcessResult(self.raw) } {
            0 => Ok(()),
            error => Err(error),
        }
    }
}
impl<C> Drop for Reference<C> {
    fn drop(&mut self) {
        unsafe { DNSServiceRefDeallocate(self.raw) };
    }
}
unsafe fn string(value: *const c_char, maximum: usize) -> Option<String> {
    if value.is_null() {
        return None;
    }
    let bytes = unsafe { CStr::from_ptr(value) }.to_bytes();
    if bytes.is_empty() || bytes.len() > maximum {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    if text.chars().any(char::is_control) {
        return None;
    }
    Some(text.to_owned())
}
unsafe extern "C" fn browse_callback(
    _: Service,
    flags: u32,
    interface: u32,
    error: i32,
    name: *const c_char,
    kind: *const c_char,
    domain: *const c_char,
    context: *mut c_void,
) {
    let context = unsafe { &*context.cast::<Context>() };
    if error != 0 {
        context.queue.borrow_mut().fail(error);
        return;
    }
    let Some(name) = (unsafe { string(name, 63) }) else {
        return;
    };
    if unsafe { string(kind, 32) }.as_deref() != Some("_rdx._tcp.")
        && unsafe { string(kind, 32) }.as_deref() != Some("_rdx._tcp")
    {
        return;
    }
    if unsafe { string(domain, 32) }.as_deref() != Some("local.")
        || !interfaces().iter().any(|i| i.index == interface)
    {
        return;
    }
    context.push(Event::Browse(Key { interface, name }, flags & ADD != 0));
}
unsafe extern "C" fn resolve_callback(
    _: Service,
    _: u32,
    interface: u32,
    error: i32,
    _: *const c_char,
    host: *const c_char,
    port: u16,
    length: u16,
    txt: *const u8,
    context: *mut c_void,
) {
    let context = unsafe { &*context.cast::<Context>() };
    let fail = || context.push(Event::Failed(context.id, context.generation));
    if error != 0
        || interface != context.interface
        || u16::from_be(port) != crate::PUBLIC_PORT
        || length > 512
        || (length > 0 && txt.is_null())
    {
        fail();
        return;
    }
    let Some(host) = (unsafe { string(host, 253) }) else {
        fail();
        return;
    };
    if !host.to_ascii_lowercase().ends_with(".local.") {
        fail();
        return;
    }
    let bytes = if length == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(txt, length as usize) }
    };
    let Some(hint) = parse_txt(bytes) else {
        fail();
        return;
    };
    context.push(Event::Resolved(context.id, context.generation, host, hint));
}
unsafe extern "C" fn address_callback(
    _: Service,
    flags: u32,
    interface: u32,
    error: i32,
    _: *const c_char,
    address: *const libc::sockaddr,
    _: u32,
    context: *mut c_void,
) {
    let context = unsafe { &*context.cast::<Context>() };
    if error != 0 || interface != context.interface || address.is_null() {
        context.push(Event::Failed(context.id, context.generation));
        return;
    }
    let ip = if unsafe { (*address).sa_family } as i32 == libc::AF_INET {
        let address = unsafe { &*address.cast::<libc::sockaddr_in>() };
        let ip = Ipv4Addr::from(address.sin_addr.s_addr.to_ne_bytes());
        eligible(interface, ip).then_some(ip)
    } else {
        None
    };
    let done = flags & MORE == 0;
    if ip.is_some() || done {
        context.push(Event::Address(
            context.id,
            context.generation,
            ip,
            flags & ADD != 0,
            done,
        ));
    }
}
struct Entry {
    key: Key,
    record: Record,
    query: Option<Reference>,
    resolved: Vec<SocketAddr>,
    deadline: Instant,
    next: Instant,
    expires: Instant,
}
impl Entry {
    /// An instance the system just told of, which nothing was asked about yet.
    fn found(id: u64, key: Key, now: Instant) -> Self {
        Self {
            record: Record {
                id,
                generation: 1,
                name: key.name.clone(),
                routes: Vec::new(),
                key_hint: None,
            },
            key,
            query: None,
            resolved: Vec::new(),
            deadline: now,
            next: now,
            expires: now,
        }
    }
}
fn due_order(entries: impl Iterator<Item = (u64, Instant)>) -> Vec<u64> {
    let mut due: Vec<_> = entries.collect();
    due.sort_by_key(|(id, next)| (*next, *id));
    due.into_iter().map(|(id, _)| id).collect()
}
/// Takes one address the system told of an instance's host. Those beyond the most that are
/// kept are left out, and the instance is listed without them: any device can give a host
/// name any number of addresses, and what one instance has too many of says nothing of the
/// others, so it does not make the browse incomplete.
fn update_addresses(entry: &mut Entry, ip: Option<Ipv4Addr>, add: bool, done: bool, now: Instant) {
    if let Some(ip) = ip {
        let route = SocketAddr::new(ip.into(), crate::PUBLIC_PORT);
        let has_room = entry.resolved.len() < MAX_ADDRESSES;
        if add && has_room && !entry.resolved.contains(&route) {
            entry.resolved.push(route);
        }
        if !add {
            entry.resolved.retain(|r| *r != route);
        }
    }
    if done {
        replace_routes(entry, now);
    }
}
fn replace_routes(entry: &mut Entry, now: Instant) {
    entry.record.routes = std::mem::take(&mut entry.resolved);
    entry.record.routes.sort();
    entry.expires = now + Duration::from_secs(15);
    entry.query = None;
}
pub(super) fn browse(output: Arc<Mutex<Snapshot>>, stop: Arc<AtomicBool>) {
    let mut ended = None;
    while !stop.load(Ordering::Acquire) {
        ended = browse_once(output.clone(), stop.clone(), ended);
        for _ in 0..60 {
            if stop.load(Ordering::Acquire) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}
/// Takes that the instance `key` is announced now (`add`) or no longer. False when it is one
/// more than a browse keeps, or than it can number: that one is dropped.
fn note_instance(
    entries: &mut BTreeMap<u64, Entry>,
    sequence: &mut u64,
    key: Key,
    add: bool,
    now: Instant,
) -> bool {
    let old = entries
        .iter()
        .find_map(|(id, e)| (e.key == key).then_some(*id));
    if let (false, Some(id)) = (add, old) {
        entries.remove(&id);
    }
    if !add || old.is_some() {
        return true;
    }
    if entries.len() >= MAX_INSTANCES || *sequence >= u64::MAX - 1 {
        return false;
    }
    *sequence += 1;
    entries.insert(*sequence, Entry::found(*sequence, key, now));
    true
}
/// What is published of a browse that goes on, and has run for `age`, of the `records` it
/// has found. Until it has run for [`SETTLE`] it is incomplete for what the browse before it
/// ended with (`carried`), and reports the system's code for that where there was one. A
/// browse that ended is started again every few seconds, so that it is found allowed, or
/// told of no more than it keeps, once that is so, and each start has nothing of its own
/// against it for a moment: without what is carried a list would read "refused" and
/// "nothing found" in turn.
fn published(
    records: Vec<Record>,
    carried: Option<Ended>,
    age: Duration,
    overflowed: bool,
) -> Snapshot {
    let carried = carried.filter(|_| age < SETTLE);
    Snapshot {
        records,
        partial: overflowed || carried.is_some(),
        error: carried.and_then(Ended::code),
    }
}
/// What is published of a browse that can stand for nothing on the network.
fn unusable(ended: Option<Ended>) -> Snapshot {
    Snapshot {
        records: Vec::new(),
        partial: true,
        error: ended.and_then(Ended::code),
    }
}
/// Runs one browse until it is stopped or ends, and returns why it ended if it was not
/// stopped. `carried` is what the browse before this one ended with.
fn browse_once(
    output: Arc<Mutex<Snapshot>>,
    stop: Arc<AtomicBool>,
    carried: Option<Ended>,
) -> Option<Ended> {
    let started = Instant::now();
    let queue = Rc::new(RefCell::new(Queue::default()));
    let context = |id, generation, interface| Context {
        queue: queue.clone(),
        id,
        generation,
        interface,
    };
    let browser = Reference::create(context(0, 0, 0), |reference, context| unsafe {
        DNSServiceBrowse(
            reference,
            0,
            0,
            KIND.as_ptr(),
            DOMAIN.as_ptr(),
            browse_callback,
            context,
        )
    });
    let browser = match browser {
        Ok(browser) => browser,
        Err(error) => {
            let ended = Some(Ended::BySystem(error));
            *output.lock().unwrap() = unusable(ended);
            return ended;
        }
    };
    let mut entries = BTreeMap::<u64, Entry>::new();
    let mut sequence = 0u64;
    while !stop.load(Ordering::Acquire) {
        if !took(&queue, browser.poll()) {
            break;
        }
        for entry in entries.values_mut() {
            let query = entry.query.as_ref();
            if query.is_some_and(|query| query.poll().is_err()) {
                entry.query = None;
            }
        }
        let now = Instant::now();
        for _ in 0..128 {
            let event = queue.borrow_mut().events.pop_front();
            let Some(event) = event else {
                break;
            };
            match event {
                Event::Browse(key, add) => {
                    if !note_instance(&mut entries, &mut sequence, key, add, now) {
                        queue.borrow_mut().partial = true;
                    }
                }
                Event::Resolved(id, generation, host, hint) => {
                    if let Some(entry) = entries
                        .get_mut(&id)
                        .filter(|e| e.record.generation == generation && e.query.is_some())
                    {
                        entry.query = None;
                        if entry.record.key_hint != hint {
                            entry.record.routes.clear();
                        }
                        entry.record.key_hint = hint;
                        if let Ok(host) = CString::new(host) {
                            entry.query = Reference::create(
                                context(id, generation, entry.key.interface),
                                |reference, context| unsafe {
                                    DNSServiceGetAddrInfo(
                                        reference,
                                        0,
                                        entry.key.interface,
                                        1,
                                        host.as_ptr(),
                                        address_callback,
                                        context,
                                    )
                                },
                            )
                            .ok();
                        }
                    }
                }
                Event::Address(id, generation, ip, add, done) => {
                    if let Some(entry) = entries
                        .get_mut(&id)
                        .filter(|e| e.record.generation == generation && e.query.is_some())
                    {
                        update_addresses(entry, ip, add, done, now);
                    }
                }
                Event::Failed(id, generation) => {
                    if let Some(entry) = entries
                        .get_mut(&id)
                        .filter(|e| e.record.generation == generation)
                    {
                        entry.query = None;
                        entry.resolved.clear();
                        entry.record.routes.clear();
                    }
                }
            }
        }
        let mut active = entries.values().filter(|e| e.query.is_some()).count();
        for id in due_order(entries.iter().map(|(id, entry)| (*id, entry.next))) {
            let entry = entries.get_mut(&id).unwrap();
            if now >= entry.expires {
                entry.record.routes.clear();
            }
            if entry.query.is_some() && now >= entry.deadline {
                entry.query = None;
            }
            if entry.query.is_none() && now >= entry.next && active < 4 {
                entry.resolved.clear();
                entry.record.generation = entry.record.generation.saturating_add(1);
                let Ok(name) = CString::new(entry.key.name.as_str()) else {
                    continue;
                };
                entry.query = Reference::create(
                    context(id, entry.record.generation, entry.key.interface),
                    |reference, context| unsafe {
                        DNSServiceResolve(
                            reference,
                            0,
                            entry.key.interface,
                            name.as_ptr(),
                            KIND.as_ptr(),
                            DOMAIN.as_ptr(),
                            resolve_callback,
                            context,
                        )
                    },
                )
                .ok();
                entry.deadline = now + Duration::from_secs(3);
                entry.next = now + Duration::from_secs(5);
                active += usize::from(entry.query.is_some());
            }
        }
        // Only a system error ends the browse; capacity overflow drops excess advertisements
        // and publishes valid records as partial instead of wiping them in a restart loop.
        if queue.borrow().ended().is_some() {
            break;
        }
        let found = entries.values().filter(|e| !e.record.routes.is_empty());
        let records = found.map(|e| e.record.clone()).collect();
        let overflowed = queue.borrow().partial;
        *output.lock().unwrap() = published(records, carried, started.elapsed(), overflowed);
        std::thread::sleep(Duration::from_millis(50));
    }
    let ended = queue.borrow().ended();
    *output.lock().unwrap() = unusable(ended);
    ended
}
#[cfg(feature = "host")]
unsafe extern "C" fn register_callback(
    _: Service,
    _: u32,
    error: i32,
    _: *const c_char,
    _: *const c_char,
    _: *const c_char,
    context: *mut c_void,
) {
    let context = unsafe { &*context.cast::<Context>() };
    let mut queue = context.queue.borrow_mut();
    if error != 0 {
        queue.fail(error);
    } else {
        queue.registrations += 1;
    }
}
/// How long after a round of registrations began one that failed is made again.
#[cfg(feature = "host")]
const REGISTER_AGAIN: Duration = Duration::from_secs(3);
/// What the rounds of registration came to, for whoever asks where the announcement stands.
///
/// A round that failed is made again once three seconds have passed, when the announcement
/// is next asked about, and a new round has no answer for a moment. A host asks every few
/// seconds, so it would find every round of an announcement that keeps failing undecided,
/// and never hear that it fails or why. So a round that failed goes on counting until the
/// round after it is decided.
#[cfg(feature = "host")]
#[derive(Default)]
struct Rounds {
    /// The system's code for the round before this one, and zero where it gave none, while
    /// that round failed and this one is undecided.
    carried: Option<i32>,
    /// From when a round that failed is made again. None before the first round.
    again_at: Option<Instant>,
}
#[cfg(feature = "host")]
impl Rounds {
    /// Begins a round where the registrations are to be made again, for an announcement
    /// that is asked about at `now`: they are for another announcement than the round
    /// that `queue` holds (`is_new`), whose outcome says nothing of this one, or that
    /// round failed and has had its three seconds. Whether a round began, which is when
    /// the caller makes the registrations.
    ///
    /// The queue is emptied for the new round here, after what the round before came to
    /// was taken from it. Emptied first, no round would ever be found to have failed, and
    /// an announcement that the system keeps refusing would be undecided for good.
    fn begins(&mut self, queue: &mut Queue, is_new: bool, now: Instant) -> bool {
        let is_due = queue.partial && self.again_at.is_none_or(|at| now >= at);
        if !is_new && !is_due {
            return false;
        }
        let has_failed = !is_new && queue.partial;
        self.carried = has_failed.then(|| queue.error.unwrap_or(0));
        self.again_at = Some(now + REGISTER_AGAIN);
        *queue = Queue::default();
        true
    }
    /// Where the announcement stands in the round that `queue` holds, of `registered`
    /// registrations, and the system's code for it where the system refuses it (zero where
    /// it refuses none, or gave no code).
    fn said(&mut self, queue: &Queue, registered: usize) -> (PublicationState, i32) {
        let round = if queue.partial {
            PublicationState::Unavailable
        } else if queue.registrations == registered {
            PublicationState::Available
        } else {
            PublicationState::Pending
        };
        match (round, self.carried) {
            (PublicationState::Pending, Some(code)) => (PublicationState::Unavailable, code),
            (PublicationState::Pending, None) => (round, 0),
            (decided, _) => {
                self.carried = None;
                (decided, queue.error.unwrap_or(0))
            }
        }
    }
}
/// Announces what it is sent until the sender is gone. `refused` is kept at the system's code
/// for the announcement it refuses, and at zero while it refuses none.
#[cfg(feature = "host")]
pub(super) fn publish(receive: Receiver<Publication>, refused: &AtomicI32) {
    let queue = Rc::new(RefCell::new(Queue::default()));
    let mut refs = Vec::<Reference>::new();
    let mut previous = Vec::new();
    let mut previous_key = String::new();
    let mut rounds = Rounds::default();
    loop {
        match receive.recv_timeout(Duration::from_millis(50)) {
            Ok(command) => {
                let is_new = previous != command.endpoints || previous_key != command.key_hint;
                let has_begun = rounds.begins(&mut queue.borrow_mut(), is_new, Instant::now());
                if has_begun {
                    refs.clear();
                    let mut txt = vec![3, b'v', b'=', b'1'];
                    let key = format!("key={}", command.key_hint);
                    txt.push(key.len() as u8);
                    txt.extend_from_slice(key.as_bytes());
                    for endpoint in &command.endpoints {
                        if endpoint.port() != crate::PUBLIC_PORT {
                            queue.borrow_mut().partial = true;
                            continue;
                        }
                        let Some(interface) = interfaces()
                            .into_iter()
                            .find(|i| std::net::IpAddr::V4(i.ip) == endpoint.ip())
                        else {
                            queue.borrow_mut().partial = true;
                            continue;
                        };
                        let context = Context {
                            queue: queue.clone(),
                            id: 0,
                            generation: 0,
                            interface: interface.index,
                        };
                        match Reference::create(context, |reference, context| unsafe {
                            DNSServiceRegister(
                                reference,
                                0,
                                interface.index,
                                ptr::null(),
                                KIND.as_ptr(),
                                DOMAIN.as_ptr(),
                                ptr::null(),
                                endpoint.port().to_be(),
                                txt.len() as u16,
                                txt.as_ptr().cast(),
                                Some(register_callback),
                                context,
                            )
                        }) {
                            Ok(reference) => refs.push(reference),
                            Err(error) => queue.borrow_mut().fail(error),
                        }
                    }
                    previous = command.endpoints;
                    previous_key = command.key_hint;
                }
                let (state, code) = rounds.said(&queue.borrow(), refs.len());
                refused.store(code, Ordering::Release);
                let _ = command.done.send(state);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => (),
        }
        for reference in &refs {
            // A registration that ended here fails its round, with the system's code for
            // it: a refusal is told apart from any other failure by that code alone.
            took(&queue, reference.poll());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn timed_out_old_records_cannot_starve_new_resolutions() {
        let now = Instant::now();
        let mut due: BTreeMap<_, _> = (1..=12).map(|id| (id, now)).collect();
        let mut visited = Vec::new();
        for pass in 0..3 {
            let selected: Vec<_> = due_order(due.iter().map(|(id, time)| (*id, *time)))
                .into_iter()
                .take(4)
                .collect();
            for id in selected {
                visited.push(id);
                due.insert(id, now + Duration::from_secs(pass * 3 + 5));
            }
        }
        assert_eq!(visited, (1..=12).collect::<Vec<_>>());
    }
    #[test]
    fn completed_refresh_replaces_old_dhcp_routes_instead_of_extending_their_lifetime() {
        let now = Instant::now();
        let mut entry = Entry {
            key: Key {
                interface: 1,
                name: "Synthetic host".into(),
            },
            record: Record {
                id: 1,
                generation: 1,
                name: "Synthetic host".into(),
                routes: vec!["192.0.2.40:49379".parse().unwrap()],
                key_hint: None,
            },
            query: None,
            resolved: Vec::new(),
            deadline: now,
            next: now,
            expires: now,
        };
        for suffix in 41..=48 {
            let next = format!("192.0.2.{suffix}:49379").parse().unwrap();
            entry.resolved = vec![next];
            replace_routes(&mut entry, now);
            assert_eq!(entry.record.routes, vec![next]);
        }
    }
    unsafe extern "C" fn local_browse(
        _: Service,
        flags: u32,
        interface: u32,
        error: i32,
        name: *const c_char,
        _: *const c_char,
        _: *const c_char,
        context: *mut c_void,
    ) {
        let context = unsafe { &*context.cast::<Context>() };
        if error != 0 {
            context.queue.borrow_mut().partial = true;
            return;
        }
        if let Some(name) = unsafe { string(name, 63) } {
            context.push(Event::Browse(Key { interface, name }, flags & ADD != 0));
        }
    }
    #[test]
    fn filtered_final_address_preserves_batch_completion() {
        let queue = Rc::new(RefCell::new(Queue::default()));
        let mut context = Context {
            queue: queue.clone(),
            id: 7,
            generation: 11,
            interface: 17,
        };
        let ip = Ipv4Addr::LOCALHOST;
        let address = libc::sockaddr_in {
            sin_len: std::mem::size_of::<libc::sockaddr_in>() as u8,
            sin_family: libc::AF_INET as libc::sa_family_t,
            sin_port: 0,
            sin_addr: libc::in_addr {
                s_addr: u32::from_ne_bytes(ip.octets()),
            },
            sin_zero: [0; 8],
        };
        unsafe {
            address_callback(
                ptr::null_mut(),
                ADD,
                context.interface,
                0,
                ptr::null(),
                (&address as *const libc::sockaddr_in).cast(),
                0,
                (&mut context as *mut Context).cast(),
            );
        }
        let queue = queue.borrow();
        assert!(!queue.partial);
        assert!(
            queue
                .events
                .iter()
                .any(|event| matches!(event, Event::Address(7, 11, _, _, true))),
            "filtered final address lost batch completion"
        );
    }
    #[test]
    fn rejected_addresses_keep_completion_without_a_route() {
        for family in [libc::AF_INET, libc::AF_INET6] {
            for flags in [ADD, ADD | MORE] {
                let queue = Rc::new(RefCell::new(Queue::default()));
                let mut context = Context {
                    queue: queue.clone(),
                    id: 7,
                    generation: 11,
                    interface: 17,
                };
                let mut address: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
                address.ss_family = family as libc::sa_family_t;
                unsafe {
                    address_callback(
                        ptr::null_mut(),
                        flags,
                        17,
                        0,
                        ptr::null(),
                        (&address as *const libc::sockaddr_storage).cast(),
                        0,
                        (&mut context as *mut Context).cast(),
                    );
                }
                let queue = queue.borrow();
                assert!(!queue.partial);
                if flags & MORE != 0 {
                    assert!(queue.events.is_empty());
                } else {
                    assert_eq!(queue.events.len(), 1);
                    assert!(matches!(
                        queue.events[0],
                        Event::Address(7, 11, None, true, true)
                    ));
                }
            }
        }
    }
    #[test]
    fn invalid_address_callbacks_fail_before_address_access() {
        let mut address: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
        address.ss_family = libc::AF_INET as libc::sa_family_t;
        let address = (&address as *const libc::sockaddr_storage).cast();
        for (error, interface, address) in
            [(1, 17, address), (0, 18, address), (0, 17, ptr::null())]
        {
            let queue = Rc::new(RefCell::new(Queue::default()));
            let mut context = Context {
                queue: queue.clone(),
                id: 7,
                generation: 11,
                interface: 17,
            };
            unsafe {
                address_callback(
                    ptr::null_mut(),
                    ADD,
                    interface,
                    error,
                    ptr::null(),
                    address,
                    0,
                    (&mut context as *mut Context).cast(),
                );
            }
            let queue = queue.borrow();
            assert_eq!(queue.events.len(), 1);
            assert!(matches!(queue.events[0], Event::Failed(7, 11)));
        }
    }
    #[test]
    fn completion_only_batches_publish_staged_routes_and_clear_empty_refreshes() {
        let now = Instant::now();
        let mut entry = Entry {
            key: Key {
                interface: 1,
                name: "Synthetic host".into(),
            },
            record: Record {
                id: 1,
                generation: 1,
                name: "Synthetic host".into(),
                routes: vec!["192.0.2.40:49379".parse().unwrap()],
                key_hint: None,
            },
            query: None,
            resolved: Vec::new(),
            deadline: now,
            next: now,
            expires: now,
        };
        let told = |suffix: u8| Some(Ipv4Addr::new(192, 0, 2, suffix));
        for suffix in 41..=44 {
            update_addresses(&mut entry, told(suffix), true, false, now);
        }
        update_addresses(&mut entry, told(41), true, false, now);
        // A fifth address is left out, and that is all that comes of it.
        update_addresses(&mut entry, told(45), true, false, now);
        assert_eq!(entry.resolved.len(), 4);
        update_addresses(&mut entry, told(42), false, false, now);
        assert_eq!(
            entry.record.routes,
            vec!["192.0.2.40:49379".parse::<SocketAddr>().unwrap()]
        );
        update_addresses(&mut entry, None, true, true, now);
        let expected: Vec<SocketAddr> = [41, 43, 44]
            .into_iter()
            .map(|suffix| {
                SocketAddr::new(Ipv4Addr::new(192, 0, 2, suffix).into(), crate::PUBLIC_PORT)
            })
            .collect();
        assert_eq!(entry.record.routes, expected);
        assert!(entry.resolved.is_empty());
        assert_eq!(entry.expires, now + Duration::from_secs(15));
        update_addresses(&mut entry, None, true, true, now);
        assert!(entry.record.routes.is_empty());
    }
    /// macOS answers a browse of an app it does not allow on the local network with one code,
    /// and gives no other sign of that choice.
    #[test]
    fn a_browse_the_system_refuses_keeps_its_code_and_is_not_just_incomplete() {
        use super::super::POLICY_DENIED;
        let queue = Rc::new(RefCell::new(Queue::default()));
        let mut context = Context {
            queue: queue.clone(),
            id: 0,
            generation: 0,
            interface: 0,
        };
        let context: *mut c_void = (&mut context as *mut Context).cast();
        let none = ptr::null();
        unsafe {
            browse_callback(
                ptr::null_mut(),
                0,
                0,
                POLICY_DENIED,
                none,
                none,
                none,
                context,
            );
        }
        let ended = queue.borrow().ended();
        assert!(unusable(ended).is_denied() && unusable(ended).partial);
        assert!(!unusable(Some(Ended::BySystem(UNKNOWN))).is_denied());
        // The browse started after it has no answer of its own for a moment.
        let begun = published(Vec::new(), ended, Duration::ZERO, false);
        assert!(begun.is_denied() && begun.partial);
        let settled = published(Vec::new(), ended, SETTLE, false);
        assert!(!settled.partial && settled.error.is_none());
    }
    /// macOS answers the registration of an app it does not allow on the local network with
    /// the same code as its browse and gives no other sign of that choice: in the
    /// registration's callback, or where the registration's results are taken (which of the
    /// two it uses was never seen). A host asks where its announcement stands every few
    /// seconds, which is when a round that failed is made again, and a new round is
    /// undecided for a moment. So what a refused round came to is said, with its code,
    /// until the round after it is decided: such a host would otherwise find every round
    /// undecided and never hear of the refusal. Another announcement begins undecided,
    /// whatever the one before came to.
    #[test]
    fn an_announcement_the_system_refuses_is_said_with_its_code_until_a_later_round_stands() {
        use super::super::POLICY_DENIED;
        use PublicationState::{Available, Pending, Unavailable};
        let queue = Rc::new(RefCell::new(Queue::default()));
        let mut context = Context {
            queue: queue.clone(),
            id: 0,
            generation: 0,
            interface: 0,
        };
        let context: *mut c_void = (&mut context as *mut Context).cast();
        let none = ptr::null();
        let told = |error| unsafe {
            register_callback(ptr::null_mut(), 0, error, none, none, none, context);
        };
        let (mut rounds, mut now) = (Rounds::default(), Instant::now());
        // The publisher is asked three seconds after it last was, as by a host: a round
        // that failed is made again then, and it says where the announcement stands.
        let mut asked = |is_new: bool| {
            now += REGISTER_AGAIN;
            rounds.begins(&mut queue.borrow_mut(), is_new, now);
            rounds.said(&queue.borrow(), 1)
        };
        assert_eq!(asked(true), (Pending, 0));
        told(POLICY_DENIED);
        // The registration is made again, and is refused again.
        assert_eq!(asked(false), (Unavailable, POLICY_DENIED));
        told(POLICY_DENIED);
        assert_eq!(asked(false), (Unavailable, POLICY_DENIED));
        // The app is allowed now: the system takes the registration.
        told(0);
        assert_eq!(asked(false), (Available, 0));
        // A failure with another code is no refusal of this kind, and keeps its own code.
        told(UNKNOWN);
        assert_eq!(asked(false), (Unavailable, UNKNOWN));
        // The addresses changed: this announcement has not been refused.
        assert_eq!(asked(true), (Pending, 0));
        // The system can give its code where a registration's results are taken, with no
        // call to the callback. The round is refused by that code as well.
        assert!(!took(&queue, Err(POLICY_DENIED)));
        assert_eq!(asked(false), (Unavailable, POLICY_DENIED));
        // One of two registrations refused fails the round, whatever the other came to.
        told(0);
        told(POLICY_DENIED);
        let (said, code) = rounds.said(&queue.borrow(), 2);
        assert_eq!((said, code), (Unavailable, POLICY_DENIED));
        // A round that failed is left as it is until its three seconds are over.
        let almost = now + REGISTER_AGAIN - Duration::from_millis(1);
        assert!(!rounds.begins(&mut queue.borrow_mut(), false, almost));
        assert_eq!(rounds.said(&queue.borrow(), 2), (said, code));
        assert!(rounds.begins(&mut queue.borrow_mut(), false, now + REGISTER_AGAIN));
    }
    /// The instance `index` of the many that one device announces on one interface.
    fn announced(index: usize) -> Key {
        Key {
            interface: 1,
            name: format!("Synthetic host {index}"),
        }
    }
    /// Any device on the network can announce more instances than a browse keeps. Excess
    /// instances are dropped and mark the snapshot partial without tearing down the browse.
    #[test]
    fn a_browse_keeps_no_more_instances_than_its_limit_and_one_that_left_makes_room() {
        let now = Instant::now();
        let (mut entries, mut sequence) = (BTreeMap::new(), 0);
        let mut note =
            |index, add| note_instance(&mut entries, &mut sequence, announced(index), add, now);
        assert!((0..MAX_INSTANCES).all(|index| note(index, true)));
        assert!(!note(MAX_INSTANCES, true), "one more than is kept was kept");
        // One that is kept already is not one more, and one that left makes room.
        assert!(note(0, true) && note(0, false) && note(MAX_INSTANCES, true));
    }
    /// Any device on the network can announce more at once than a browse's queue holds.
    /// Dropping excess events marks the snapshot partial without ending the browse or wiping
    /// already-discovered valid hosts.
    #[test]
    fn queue_overflow_marks_partial_without_ending_the_browse_or_wiping_records() {
        let queue = Rc::new(RefCell::new(Queue::default()));
        let context = Context {
            queue: queue.clone(),
            id: 0,
            generation: 0,
            interface: 1,
        };
        for index in 0..128 {
            context.push(Event::Browse(announced(index), true));
        }
        assert!(!queue.borrow().partial);
        assert_eq!(queue.borrow().ended(), None);
        context.push(Event::Browse(announced(128), true));
        assert!(queue.borrow().partial);
        assert_eq!(
            queue.borrow().ended(),
            None,
            "capacity overflow must not end the browse"
        );
        let record = Record {
            id: 1,
            generation: 1,
            name: "Valid host".into(),
            routes: vec!["192.0.2.40:49379".parse().unwrap()],
            key_hint: None,
        };
        let snapshot = published(vec![record.clone()], None, SETTLE, queue.borrow().partial);
        assert!(snapshot.partial && snapshot.error.is_none());
        assert_eq!(snapshot.records, vec![record]);
    }
    #[test]
    #[ignore = "Exercises the local macOS mDNSResponder API without a remote peer"]
    fn native_localonly_service_lifecycle() {
        const LOCAL_ONLY: u32 = u32::MAX;
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut random = [0; 8];
        getrandom::getrandom(&mut random).unwrap();
        let name = CString::new(format!(
            "rdx-test-{}",
            random
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        ))
        .unwrap();
        let queue = Rc::new(RefCell::new(Queue::default()));
        let context = || Context {
            queue: queue.clone(),
            id: 1,
            generation: 1,
            interface: LOCAL_ONLY,
        };
        let browser = Reference::create(context(), |reference, context| unsafe {
            DNSServiceBrowse(
                reference,
                0,
                LOCAL_ONLY,
                KIND.as_ptr(),
                DOMAIN.as_ptr(),
                local_browse,
                context,
            )
        })
        .unwrap();
        let txt = b"\x03v=1";
        let publisher = Reference::create(context(), |reference, context| unsafe {
            DNSServiceRegister(
                reference,
                0,
                LOCAL_ONLY,
                name.as_ptr(),
                KIND.as_ptr(),
                DOMAIN.as_ptr(),
                ptr::null(),
                socket.local_addr().unwrap().port().to_be(),
                txt.len() as u16,
                txt.as_ptr().cast(),
                Some(register_callback),
                context,
            )
        })
        .unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        let mut added = false;
        while Instant::now() < until && (!added || queue.borrow().registrations == 0) {
            assert_eq!((browser.poll(), publisher.poll()), (Ok(()), Ok(())));
            while let Some(event) = queue.borrow_mut().events.pop_front() {
                if let Event::Browse(key, true) = event {
                    added |= key.name == name.to_str().unwrap();
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(added && queue.borrow().registrations == 1 && !queue.borrow().partial);
        drop(publisher);
        let until = Instant::now() + Duration::from_secs(5);
        let mut removed = false;
        while Instant::now() < until && !removed {
            assert_eq!(browser.poll(), Ok(()));
            while let Some(event) = queue.borrow_mut().events.pop_front() {
                if let Event::Browse(key, false) = event {
                    removed |= key.name == name.to_str().unwrap();
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(removed);
    }
    #[test]
    fn txt_has_no_route_authority_and_requires_supported_version() {
        assert_eq!(parse_txt(b"\x03v=1\x0cip=192.0.2.1"), Some(None));
        assert_eq!(parse_txt(b"\x03v=2"), None);
        assert_eq!(parse_txt(b"\x03v=1\x03v=1"), None);
        assert_eq!(parse_txt(b"\xffv=1"), None);
    }
}
