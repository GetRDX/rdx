//! Windows DNS-SD through the native `windns.h` service API (Windows 10 1809 and later).
//! Callbacks arrive on system thread-pool threads; they only copy bounded data into a queue that
//! one worker thread interprets. Advertisements stay untrusted: names, hosts, ports, addresses,
//! and TXT records pass the same checks as the macOS and Avahi backends.
use super::{
    policy::{self, eligible_on},
    windows_state::{instance_label, Epoch, Key, Query, Resolution},
    Snapshot,
};
#[cfg(feature = "host")]
use super::{
    publication::{host_label, service_name, Desired},
    windows_register::{Registry, Step},
    Publication, PublicationState,
};
use std::{
    collections::{BTreeMap, VecDeque},
    ffi::c_void,
    net::Ipv4Addr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
#[cfg(feature = "host")]
use std::{
    ptr,
    sync::mpsc::{Receiver, RecvTimeoutError},
};
#[cfg(feature = "host")]
use windows_sys::Win32::NetworkManagement::Dns::{
    DnsServiceConstructInstance, DnsServiceDeRegister, DnsServiceRegister,
    DNS_SERVICE_REGISTER_REQUEST,
};
use windows_sys::Win32::{
    Foundation::{DNS_REQUEST_PENDING, ERROR_CANCELLED},
    NetworkManagement::Dns::{
        DnsFree, DnsFreeRecordList, DnsServiceBrowse, DnsServiceBrowseCancel,
        DnsServiceFreeInstance, DnsServiceResolve, DnsServiceResolveCancel,
        DNS_QUERY_REQUEST_VERSION1, DNS_RECORDW, DNS_SERVICE_BROWSE_REQUEST, DNS_SERVICE_CANCEL,
        DNS_SERVICE_INSTANCE, DNS_SERVICE_RESOLVE_REQUEST, DNS_TYPE_PTR,
    },
    System::SystemInformation::{ComputerNameDnsHostname, GetComputerNameExW},
};

const SERVICE: &str = "_rdx._tcp.local";
const MAX_EVENTS: usize = 128;
const MAX_RECORDS: usize = 64;
const MAX_TXT_FIELDS: usize = 32;
const MAX_NAME_UNITS: usize = 256;
const POLL: Duration = Duration::from_millis(50);
const INTERFACE_CHECK: Duration = Duration::from_secs(1);
const RESTART: Duration = Duration::from_secs(3);
/// Upper bound on waiting for the system to confirm a cancellation or withdrawal. Contexts the
/// system never released are leaked rather than freed under a possibly running callback.
const RELEASE_WAIT: Duration = Duration::from_secs(1);
#[cfg(feature = "host")]
const REGISTER_RETRY: Duration = Duration::from_secs(2);
/// A withdrawal the system has not confirmed by then may have left the service announced.
#[cfg(feature = "host")]
const RETIRE_LIMIT: Duration = Duration::from_secs(10);
/// Bound on confirming withdrawals at shutdown, within the publisher's own shutdown bound.
#[cfg(feature = "host")]
const SHUTDOWN_WAIT: Duration = Duration::from_secs(5);

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

/// Copies a NUL-terminated UTF-16 string, rejecting missing, unterminated, or invalid text.
unsafe fn text(value: *const u16) -> Option<String> {
    if value.is_null() {
        return None;
    }
    let mut length = 0;
    while unsafe { *value.add(length) } != 0 {
        length += 1;
        if length > MAX_NAME_UNITS {
            return None;
        }
    }
    String::from_utf16(unsafe { std::slice::from_raw_parts(value, length) }).ok()
}

enum Event {
    Browse {
        interface: u32,
        name: String,
        add: bool,
    },
    BrowseEnded {
        interface: u32,
        cancelled: bool,
    },
    Resolved {
        token: u64,
        resolution: Option<Resolution>,
    },
}

#[derive(Default)]
struct Shared {
    events: Mutex<VecDeque<Event>>,
    overflow: AtomicBool,
}
impl Shared {
    fn push(&self, event: Event) {
        let mut events = self.events.lock().unwrap_or_else(|e| e.into_inner());
        if events.len() < MAX_EVENTS {
            events.push_back(event);
        } else {
            self.overflow.store(true, Ordering::Release);
        }
    }
    fn push_browse_ended(&self, interface: u32, cancelled: bool) {
        let mut events = self.events.lock().unwrap_or_else(|e| e.into_inner());
        // Never drop BrowseEnded on queue overflow: Worker::drain and Worker::stop rely on it
        // to observe failure and confirm cancellation without stalling.
        if events.len() >= MAX_EVENTS {
            if let Some(pos) = events
                .iter()
                .position(|event| !matches!(event, Event::BrowseEnded { .. }))
            {
                events.remove(pos);
            }
            self.overflow.store(true, Ordering::Release);
        }
        events.push_back(Event::BrowseEnded {
            interface,
            cancelled,
        });
    }
    fn pop(&self) -> Option<Event> {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
    }
}

struct BrowseContext {
    shared: Arc<Shared>,
    interface: u32,
    query: Vec<u16>,
    ended: AtomicBool,
}

unsafe extern "system" fn browse_callback(
    status: u32,
    context: *const c_void,
    records: *const DNS_RECORDW,
) {
    let raw = context.cast::<BrowseContext>();
    if status != 0 {
        if !records.is_null() {
            unsafe { DnsFree(records.cast(), DnsFreeRecordList) };
        }
        // Extract everything needed and release the OS-owned Arc reference before signaling
        // BrowseEnded, so Worker::drain or Worker::stop can drop its Browse handle immediately
        // without aliasing or freeing BrowseContext under a live reference on this stack.
        let (shared, interface, release_os_ref) = {
            let context = unsafe { &*raw };
            (
                Arc::clone(&context.shared),
                context.interface,
                !context.ended.swap(true, Ordering::AcqRel),
            )
        };
        if release_os_ref {
            drop(unsafe { Arc::from_raw(raw) });
        }
        shared.push_browse_ended(interface, status == ERROR_CANCELLED);
        return;
    }
    let context = unsafe { &*raw };
    let mut record = records;
    let mut seen = 0;
    while !record.is_null() && seen < MAX_RECORDS {
        let current = unsafe { &*record };
        if current.wType == DNS_TYPE_PTR {
            let target = unsafe { text(current.Data.PTR.pNameHost) };
            if let Some(name) = target.as_deref().and_then(instance_label) {
                context.shared.push(Event::Browse {
                    interface: context.interface,
                    name,
                    // DNS-SD goodbye announcements carry a zero TTL.
                    add: current.dwTtl != 0,
                });
            }
        }
        record = current.pNext;
        seen += 1;
    }
    if !record.is_null() {
        context.shared.overflow.store(true, Ordering::Release);
    }
    if !records.is_null() {
        unsafe { DnsFree(records.cast(), DnsFreeRecordList) };
    }
}

struct Browse {
    _context: Arc<BrowseContext>,
    cancel: DNS_SERVICE_CANCEL,
}
impl Browse {
    fn start(shared: &Arc<Shared>, interface: u32) -> Option<Self> {
        let context = Arc::new(BrowseContext {
            shared: shared.clone(),
            interface,
            query: wide(SERVICE),
            ended: AtomicBool::new(false),
        });
        let raw = Arc::into_raw(context.clone());
        let mut request = DNS_SERVICE_BROWSE_REQUEST {
            Version: DNS_QUERY_REQUEST_VERSION1,
            InterfaceIndex: interface,
            QueryName: context.query.as_ptr(),
            pQueryContext: raw.cast_mut().cast(),
            ..Default::default()
        };
        request.Anonymous.pBrowseCallback = Some(browse_callback);
        let mut cancel = DNS_SERVICE_CANCEL::default();
        if unsafe { DnsServiceBrowse(&request, &mut cancel) } != DNS_REQUEST_PENDING {
            drop(unsafe { Arc::from_raw(raw) });
            return None;
        }
        Some(Self {
            _context: context,
            cancel,
        })
    }
}

struct ResolveContext {
    shared: Arc<Shared>,
    token: u64,
    query: Vec<u16>,
    finished: AtomicBool,
}

unsafe fn resolution(instance: &DNS_SERVICE_INSTANCE) -> Option<Resolution> {
    let count = instance.dwPropertyCount as usize;
    if count > MAX_TXT_FIELDS
        || (count > 0 && (instance.keys.is_null() || instance.values.is_null()))
    {
        return None;
    }
    let mut txt = Vec::with_capacity(count);
    for index in 0..count {
        let mut field = unsafe { text(*instance.keys.add(index)) }?.into_bytes();
        let value = unsafe { *instance.values.add(index) };
        if !value.is_null() {
            field.push(b'=');
            field.extend_from_slice(unsafe { text(value) }?.as_bytes());
        }
        txt.push(field);
    }
    Some(Resolution {
        interface: instance.dwInterfaceIndex,
        instance: unsafe { text(instance.pszInstanceName) }?,
        host: unsafe { text(instance.pszHostName) }?,
        port: instance.wPort,
        ip: (!instance.ip4Address.is_null())
            .then(|| Ipv4Addr::from(unsafe { *instance.ip4Address }.to_ne_bytes())),
        txt,
    })
}

unsafe extern "system" fn resolve_callback(
    status: u32,
    context: *const c_void,
    instance: *const DNS_SERVICE_INSTANCE,
) {
    // The system holds one reference until this single completion.
    let context = unsafe { Arc::from_raw(context.cast::<ResolveContext>()) };
    let resolution = if status == 0 && !instance.is_null() {
        unsafe { resolution(&*instance) }
    } else {
        None
    };
    if !instance.is_null() {
        unsafe { DnsServiceFreeInstance(instance) };
    }
    context.finished.store(true, Ordering::Release);
    context.shared.push(Event::Resolved {
        token: context.token,
        resolution,
    });
}

struct Resolve {
    query: Query,
    context: Arc<ResolveContext>,
    cancel: DNS_SERVICE_CANCEL,
}
impl Resolve {
    fn start(shared: &Arc<Shared>, token: u64, query: Query) -> Option<Self> {
        let context = Arc::new(ResolveContext {
            shared: shared.clone(),
            token,
            query: wide(&format!("{}.{SERVICE}", query.key.name)),
            finished: AtomicBool::new(false),
        });
        let raw = Arc::into_raw(context.clone());
        let request = DNS_SERVICE_RESOLVE_REQUEST {
            Version: DNS_QUERY_REQUEST_VERSION1,
            InterfaceIndex: query.key.interface,
            QueryName: context.query.as_ptr().cast_mut(),
            pResolveCompletionCallback: Some(resolve_callback),
            pQueryContext: raw.cast_mut().cast(),
        };
        let mut cancel = DNS_SERVICE_CANCEL::default();
        if unsafe { DnsServiceResolve(&request, &mut cancel) } != DNS_REQUEST_PENDING {
            drop(unsafe { Arc::from_raw(raw) });
            return None;
        }
        Some(Self {
            query,
            context,
            cancel,
        })
    }
    fn cancel(&self) {
        if !self.context.finished.load(Ordering::Acquire) {
            unsafe { DnsServiceResolveCancel(&self.cancel) };
        }
    }
}

struct Worker {
    shared: Arc<Shared>,
    browses: BTreeMap<u32, Browse>,
    resolves: BTreeMap<u64, Resolve>,
    next_token: u64,
    failed: bool,
}
impl Worker {
    fn start(interfaces: &[u32]) -> Self {
        let shared = Arc::new(Shared::default());
        let mut failed = false;
        let mut browses = BTreeMap::new();
        for interface in interfaces {
            match Browse::start(&shared, *interface) {
                Some(browse) => {
                    browses.insert(*interface, browse);
                }
                None => failed = true,
            }
        }
        Self {
            shared,
            browses,
            resolves: BTreeMap::new(),
            next_token: 0,
            failed,
        }
    }
    fn drain(&mut self, epoch: &mut Epoch, now: Instant) {
        for _ in 0..MAX_EVENTS {
            let Some(event) = self.shared.pop() else {
                break;
            };
            match event {
                Event::Browse {
                    interface,
                    name,
                    add,
                } => epoch.browse(Key { interface, name }, add, now),
                Event::BrowseEnded {
                    interface,
                    cancelled,
                } => {
                    // Remove the ended browse so Worker::stop never cancels an already-ended
                    // handle or stalls waiting for a confirmation that will not arrive.
                    if self.browses.remove(&interface).is_some() && !cancelled {
                        self.failed = true;
                    }
                }
                Event::Resolved { token, resolution } => {
                    if let Some(resolve) = self.resolves.remove(&token) {
                        let interfaces = policy::interfaces();
                        epoch.finish(
                            &resolve.query,
                            resolution,
                            |index, ip| eligible_on(&interfaces, index, ip),
                            now,
                        );
                    }
                }
            }
        }
        if self.shared.overflow.swap(false, Ordering::AcqRel) {
            epoch.degrade();
        }
    }
    fn schedule(&mut self, epoch: &mut Epoch, now: Instant) {
        let expired: Vec<_> = self
            .resolves
            .iter()
            .filter(|(_, resolve)| resolve.query.deadline <= now)
            .map(|(token, _)| *token)
            .collect();
        for token in expired {
            if let Some(resolve) = self.resolves.remove(&token) {
                resolve.cancel();
                epoch.finish(&resolve.query, None, |_, _| false, now);
            }
        }
        loop {
            let active: Vec<_> = self.resolves.values().map(|r| r.query.clone()).collect();
            let Some(query) = epoch.begin(&active, now) else {
                break;
            };
            self.next_token += 1;
            match Resolve::start(&self.shared, self.next_token, query.clone()) {
                Some(resolve) => {
                    self.resolves.insert(self.next_token, resolve);
                }
                None => epoch.finish(&query, None, |_, _| false, now),
            }
        }
    }
    /// Cancels every still-live native operation and waits once for confirmation; any unconfirmed
    /// browse keeps its OS-owned `Arc<BrowseContext>` reference until a late callback releases it.
    fn stop(mut self) {
        for resolve in self.resolves.values() {
            resolve.cancel();
        }
        for browse in self.browses.values() {
            unsafe { DnsServiceBrowseCancel(&browse.cancel) };
        }
        let deadline = Instant::now() + RELEASE_WAIT;
        while !self.browses.is_empty() && Instant::now() < deadline {
            while let Some(event) = self.shared.pop() {
                if let Event::BrowseEnded { interface, .. } = event {
                    self.browses.remove(&interface);
                }
            }
            if !self.browses.is_empty() {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

fn scoped_interfaces() -> Vec<u32> {
    let mut indexes: Vec<_> = policy::interfaces().iter().map(|i| i.index).collect();
    indexes.sort_unstable();
    indexes.dedup();
    indexes
}

fn publish_snapshot(output: &Mutex<Snapshot>, snapshot: Snapshot) {
    *output.lock().unwrap_or_else(|e| e.into_inner()) = snapshot;
}

/// Runs one browse epoch and reports whether it ended because the native API failed; failures
/// restart the browse after a back-off, while capacity overflow stays in the epoch so valid
/// discovered hosts are not wiped in a restart loop.
fn browse_epoch(output: &Mutex<Snapshot>, stop: &AtomicBool, epoch: &mut Epoch) -> bool {
    let indexes = scoped_interfaces();
    epoch.restart(Instant::now());
    let mut worker = Worker::start(&indexes);
    let mut next_check = Instant::now() + INTERFACE_CHECK;
    while !stop.load(Ordering::Acquire) && !worker.failed {
        let now = Instant::now();
        worker.drain(epoch, now);
        worker.schedule(epoch, now);
        let interfaces = policy::interfaces();
        publish_snapshot(
            output,
            epoch.snapshot(now, |index, ip| eligible_on(&interfaces, index, ip)),
        );
        if now >= next_check {
            if scoped_interfaces() != indexes {
                break;
            }
            next_check = now + INTERFACE_CHECK;
        }
        std::thread::sleep(POLL);
    }
    let failed = worker.failed;
    worker.stop();
    publish_snapshot(
        output,
        Snapshot {
            records: Vec::new(),
            partial: true,
            error: None,
        },
    );
    failed
}

pub(super) fn browse(output: Arc<Mutex<Snapshot>>, stop: Arc<AtomicBool>) {
    let mut epoch = Epoch::new(Instant::now());
    while !stop.load(Ordering::Acquire) {
        let started = Instant::now();
        // Interface changes restart at once; native API failures back off before retrying.
        if browse_epoch(&output, &stop, &mut epoch) {
            while !stop.load(Ordering::Acquire) && started.elapsed() < RESTART {
                std::thread::sleep(POLL);
            }
        }
    }
}

/// Registration outcomes, reached from native callbacks through integer tokens only.
#[cfg(feature = "host")]
static REGISTRY: Mutex<Registry> = Mutex::new(Registry::new());

#[cfg(feature = "host")]
fn registry() -> std::sync::MutexGuard<'static, Registry> {
    REGISTRY.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(feature = "host")]
unsafe extern "system" fn register_callback(
    status: u32,
    context: *const c_void,
    _instance: *const DNS_SERVICE_INSTANCE,
) {
    registry().complete(context as usize, status == 0);
}

#[cfg(feature = "host")]
struct Registration {
    token: usize,
    name: String,
    instance: *mut DNS_SERVICE_INSTANCE,
    request: DNS_SERVICE_REGISTER_REQUEST,
    /// When withdrawal was requested; `None` while the registration is current.
    retired: Option<Instant>,
    /// Set when the system refused to deregister an announced service: the earliest time to
    /// ask again.
    refused: Option<Instant>,
}
#[cfg(feature = "host")]
impl Registration {
    fn start(
        interface: u32,
        service: &str,
        host: &str,
        address: Ipv4Addr,
        hint: &str,
    ) -> Option<Self> {
        let name = wide(&format!("{service}.{SERVICE}"));
        let host = wide(host);
        let keys = [wide("v"), wide("key")];
        let values = [wide("1"), wide(hint)];
        let key_pointers = keys.each_ref().map(|key| key.as_ptr());
        let value_pointers = values.each_ref().map(|value| value.as_ptr());
        let ip = u32::from_ne_bytes(address.octets());
        let token = registry().insert()?;
        // The instance copies every string, so the local buffers may drop after construction.
        let instance = unsafe {
            DnsServiceConstructInstance(
                name.as_ptr(),
                host.as_ptr(),
                &ip,
                ptr::null(),
                crate::PUBLIC_PORT,
                0,
                0,
                key_pointers.len() as u32,
                key_pointers.as_ptr(),
                value_pointers.as_ptr(),
            )
        };
        if instance.is_null() {
            registry().remove(token);
            return None;
        }
        let request = DNS_SERVICE_REGISTER_REQUEST {
            Version: DNS_QUERY_REQUEST_VERSION1,
            InterfaceIndex: interface,
            pServiceInstance: instance,
            pRegisterCompletionCallback: Some(register_callback),
            pQueryContext: token as *mut c_void,
            ..Default::default()
        };
        if unsafe { DnsServiceRegister(&request, ptr::null_mut()) } != DNS_REQUEST_PENDING as u32 {
            unsafe { DnsServiceFreeInstance(instance) };
            registry().remove(token);
            return None;
        }
        Some(Self {
            token,
            name: service.to_owned(),
            instance,
            request,
            retired: None,
            refused: None,
        })
    }
    fn state(&self) -> PublicationState {
        registry()
            .slot(self.token)
            .map_or(PublicationState::Unavailable, |slot| slot.state())
    }
    /// A retired service the system has not confirmed withdrawn in time may still be announced.
    fn stuck(&self, now: Instant) -> bool {
        self.refused.is_some()
            || self
                .retired
                .is_some_and(|retired| now >= retired + RETIRE_LIMIT)
    }
    /// Advances withdrawal by one step and reports whether native state was released.
    fn advance(&mut self) -> bool {
        let step = registry()
            .slot(self.token)
            .map_or(Step::Release, |slot| slot.retire_step());
        match step {
            Step::Wait => false,
            Step::Release => {
                self.release();
                true
            }
            Step::Deregister if self.refused.is_some_and(|at| Instant::now() < at) => false,
            Step::Deregister => {
                registry().begin_deregister(self.token);
                let status = unsafe { DnsServiceDeRegister(&self.request, ptr::null_mut()) };
                if status == DNS_REQUEST_PENDING as u32 {
                    return false;
                }
                if registry().refused(self.token) {
                    self.release();
                    return true;
                }
                self.refused = Some(Instant::now() + REGISTER_RETRY);
                false
            }
        }
    }
    fn release(&self) {
        unsafe { DnsServiceFreeInstance(self.instance) };
        registry().remove(self.token);
    }
}

/// The computer's DNS host name as the system holds it.
pub(in crate::lan) fn computer_name() -> Option<String> {
    let mut buffer = [0_u16; 64];
    let mut length = buffer.len() as u32;
    if unsafe { GetComputerNameExW(ComputerNameDnsHostname, buffer.as_mut_ptr(), &mut length) } == 0
    {
        return None;
    }
    String::from_utf16(buffer.get(..length as usize)?).ok()
}

/// The computer's own multicast DNS name. The system responder already answers address
/// queries for it on every interface, so announced services point at a resolvable host.
#[cfg(feature = "host")]
fn computer_host() -> Option<String> {
    let name = computer_name()?;
    host_label(&name).then(|| format!("{name}.local"))
}

/// Starts every desired registration. On failure, the ones already started are returned so
/// they can still be withdrawn.
#[cfg(feature = "host")]
fn register_all(desired: &Desired) -> Result<Vec<Registration>, Vec<Registration>> {
    let Some(host) = computer_host() else {
        return Err(Vec::new());
    };
    let mut registrations = Vec::new();
    for endpoint in &desired.endpoints {
        let service = service_name(endpoint, &desired.hint);
        match Registration::start(
            endpoint.interface,
            &service,
            &host,
            endpoint.address,
            &desired.hint,
        ) {
            Some(registration) => registrations.push(registration),
            None => return Err(registrations),
        }
    }
    Ok(registrations)
}

#[cfg(feature = "host")]
fn combined(registrations: &[Registration]) -> PublicationState {
    let states: Vec<_> = registrations.iter().map(Registration::state).collect();
    if states.contains(&PublicationState::Unavailable) {
        PublicationState::Unavailable
    } else if states.contains(&PublicationState::Pending) {
        PublicationState::Pending
    } else {
        PublicationState::Available
    }
}

/// Owns the current registrations and those still being withdrawn. A registration is only
/// released once the system reports it withdrawn or never announced, so a withdrawal requested
/// before registration completes is finished when it does, rather than abandoned.
#[cfg(feature = "host")]
struct Announcer {
    current: Option<Vec<Registration>>,
    retiring: Vec<Registration>,
    previous: Option<Desired>,
    retry_at: Instant,
}
#[cfg(feature = "host")]
impl Announcer {
    fn retire(&mut self, registrations: Vec<Registration>) {
        let now = Instant::now();
        self.retiring
            .extend(registrations.into_iter().map(|mut registration| {
                registration.retired = Some(now);
                registration
            }));
    }
    fn retire_current(&mut self) {
        let registrations = self.current.take().unwrap_or_default();
        self.retire(registrations);
    }
    fn advance(&mut self) {
        self.retiring
            .retain_mut(|registration| !registration.advance());
    }
    /// Reusing a name the system may still announce would collide with the old service.
    fn name_retiring(&self, desired: &Desired) -> bool {
        desired.endpoints.iter().any(|endpoint| {
            let name = service_name(endpoint, &desired.hint);
            self.retiring.iter().any(|retired| retired.name == name)
        })
    }
    fn apply(&mut self, desired: Result<Desired, ()>) -> PublicationState {
        let Ok(desired) = desired else {
            self.retire_current();
            self.previous = None;
            return PublicationState::Unavailable;
        };
        let now = Instant::now();
        if self.previous.as_ref() != Some(&desired) {
            self.retire_current();
            self.previous = Some(desired.clone());
            self.retry_at = now;
        }
        if self
            .current
            .as_deref()
            .is_some_and(|r| combined(r) == PublicationState::Unavailable)
        {
            self.retire_current();
            self.retry_at = now + REGISTER_RETRY;
        }
        self.advance();
        if !desired.endpoints.is_empty()
            && self.current.is_none()
            && now >= self.retry_at
            && !self.name_retiring(&desired)
        {
            match register_all(&desired) {
                Ok(registrations) => self.current = Some(registrations),
                Err(started) => {
                    self.retire(started);
                    self.retry_at = now + REGISTER_RETRY;
                }
            }
        }
        self.state(&desired, now)
    }
    fn state(&self, desired: &Desired, now: Instant) -> PublicationState {
        if self.retiring.iter().any(|r| r.stuck(now)) {
            return PublicationState::Unavailable;
        }
        match &self.current {
            Some(registrations) => combined(registrations),
            None if desired.endpoints.is_empty() && self.retiring.is_empty() => {
                PublicationState::Available
            }
            None if now < self.retry_at => PublicationState::Unavailable,
            None => PublicationState::Pending,
        }
    }
    /// Withdraws everything within a bound and reports whether the system confirmed it all.
    /// Unconfirmed registrations are leaked; their tokens stay valid for late callbacks.
    fn finish(mut self) -> bool {
        self.retire_current();
        let deadline = Instant::now() + SHUTDOWN_WAIT;
        loop {
            self.advance();
            if self.retiring.is_empty() || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        self.retiring.is_empty()
    }
}

#[cfg(feature = "host")]
pub(super) fn publish(receive: Receiver<Publication>, stop: Arc<AtomicBool>) -> bool {
    let mut announcer = Announcer {
        current: None,
        retiring: Vec::new(),
        previous: None,
        retry_at: Instant::now(),
    };
    while !stop.load(Ordering::Acquire) {
        // Withdrawals progress between commands; the host reconciles only periodically.
        let command = match receive.recv_timeout(POLL) {
            Ok(command) => command,
            Err(RecvTimeoutError::Timeout) => {
                announcer.advance();
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let interfaces: Vec<_> = policy::interfaces()
            .into_iter()
            .map(|interface| (interface.index, interface.ip))
            .collect();
        let state = announcer.apply(Desired::parse(&command, &interfaces));
        let _ = command.done.send(state);
    }
    announcer.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;

    #[test]
    fn publisher_starts_without_contacting_dns_sd() {
        let mut publisher = super::super::Publisher::start().unwrap();
        assert_eq!(publisher.reconcile(&[], &[]), PublicationState::Available);
        assert!(publisher.shutdown());
    }

    #[test]
    fn this_computer_has_an_announceable_host_name() {
        let host = computer_host().expect("computer DNS host name");
        assert!(host.ends_with(".local"));
    }

    #[test]
    fn unterminated_or_invalid_names_are_rejected() {
        let long: Vec<u16> = std::iter::repeat_n(u16::from(b'x'), MAX_NAME_UNITS + 1)
            .chain(Some(0))
            .collect();
        assert_eq!(unsafe { text(long.as_ptr()) }, None);
        let invalid = [0xd800_u16, 0];
        assert_eq!(unsafe { text(invalid.as_ptr()) }, None);
        assert_eq!(unsafe { text(ptr::null()) }, None);
        assert_eq!(
            unsafe { text(wide("fixture").as_ptr()) }.as_deref(),
            Some("fixture")
        );
    }

    #[test]
    fn resolved_properties_become_bounded_txt_fields() {
        let name = wide("fixture._rdx._tcp.local");
        let host = wide("fixture.local");
        let keys = [wide("v"), wide("flag")];
        let values = [wide("1")];
        let mut key_pointers = [keys[0].as_ptr().cast_mut(), keys[1].as_ptr().cast_mut()];
        let mut value_pointers = [values[0].as_ptr().cast_mut(), ptr::null_mut()];
        let mut ip = u32::from_ne_bytes([192, 0, 2, 40]);
        let instance = DNS_SERVICE_INSTANCE {
            pszInstanceName: name.as_ptr().cast_mut(),
            pszHostName: host.as_ptr().cast_mut(),
            ip4Address: &mut ip,
            wPort: crate::PUBLIC_PORT,
            dwPropertyCount: 2,
            keys: key_pointers.as_mut_ptr(),
            values: value_pointers.as_mut_ptr(),
            dwInterfaceIndex: 7,
            ..Default::default()
        };
        let resolved = unsafe { resolution(&instance) }.unwrap();
        assert_eq!(resolved.txt, vec![b"v=1".to_vec(), b"flag".to_vec()]);
        assert_eq!(resolved.ip, Some(Ipv4Addr::new(192, 0, 2, 40)));
        assert_eq!(resolved.interface, 7);
        let oversized = DNS_SERVICE_INSTANCE {
            dwPropertyCount: MAX_TXT_FIELDS as u32 + 1,
            ..instance
        };
        assert!(unsafe { resolution(&oversized) }.is_none());
    }

    #[test]
    fn browse_callback_releases_os_ref_before_signaling_and_drain_removes_failed_browse() {
        let shared = Arc::new(Shared::default());
        for index in 0..MAX_EVENTS {
            shared.push(Event::Browse {
                interface: 7,
                name: format!("flood-{index}"),
                add: true,
            });
        }
        let context = Arc::new(BrowseContext {
            shared: shared.clone(),
            interface: 7,
            query: wide(SERVICE),
            ended: AtomicBool::new(false),
        });
        let weak = Arc::downgrade(&context);
        let raw = Arc::into_raw(context.clone());
        let mut browses = BTreeMap::new();
        browses.insert(
            7,
            Browse {
                _context: context,
                cancel: DNS_SERVICE_CANCEL::default(),
            },
        );
        let mut worker = Worker {
            shared: shared.clone(),
            browses,
            resolves: BTreeMap::new(),
            next_token: 0,
            failed: false,
        };
        unsafe { browse_callback(1, raw.cast(), std::ptr::null()) };
        assert_eq!(
            weak.strong_count(),
            1,
            "OS ref must be released before BrowseEnded is observed"
        );
        let now = Instant::now();
        let mut epoch = Epoch::new(now);
        worker.drain(&mut epoch, now);
        assert!(worker.failed);
        assert!(
            worker.browses.is_empty(),
            "failed browse must be removed before stop()"
        );
        assert!(
            weak.upgrade().is_none(),
            "BrowseContext must be freed without leaking"
        );
    }

    /// Withdraws a fixture before its registration completes and confirms the system still
    /// withdraws it once it does, instead of leaving it announced.
    #[test]
    #[ignore = "Requires the Windows DNS-SD service and a private LAN interface"]
    fn native_windows_withdrawal_before_registration_completes() {
        let Some(interface) = policy::interfaces().into_iter().next() else {
            eprintln!("skipped: no listener-eligible private interface");
            return;
        };
        let route = SocketAddr::new(interface.ip.into(), crate::PUBLIC_PORT);
        let mut key = [0_u8; 32];
        getrandom::getrandom(&mut key).unwrap();
        let hint = super::super::key_digest(&key);
        let browser = super::super::Browser::start().unwrap();
        let mut publisher = super::super::Publisher::start().unwrap();
        assert_eq!(
            publisher.reconcile(&[route], &key),
            PublicationState::Pending
        );
        assert!(publisher.shutdown(), "early withdrawal was not confirmed");
        let visible = || {
            browser
                .snapshot()
                .records
                .iter()
                .any(|record| record.key_hint.as_deref() == Some(hint.as_str()))
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while visible() {
            assert!(
                Instant::now() < deadline,
                "withdrawn service remained visible"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        let quiet = Instant::now() + Duration::from_secs(5);
        while Instant::now() < quiet {
            assert!(!visible(), "withdrawn service reappeared");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Registers a uniquely named, discovery-only fixture on a listener-eligible interface and
    /// browses it back through the real Windows API, then confirms the withdrawal is observed.
    #[test]
    #[ignore = "Requires the Windows DNS-SD service and a private LAN interface"]
    fn native_windows_publication_browse_and_withdrawal() {
        let Some(interface) = policy::interfaces().into_iter().next() else {
            eprintln!("skipped: no listener-eligible private interface");
            return;
        };
        let route = SocketAddr::new(interface.ip.into(), crate::PUBLIC_PORT);
        let mut key = [0_u8; 32];
        getrandom::getrandom(&mut key).unwrap();
        let hint = super::super::key_digest(&key);
        let browser = super::super::Browser::start().unwrap();
        let mut publisher = super::super::Publisher::start().unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        while publisher.reconcile(&[route], &key) != PublicationState::Available {
            assert!(
                Instant::now() < deadline,
                "publication did not become available"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        while !browser.snapshot().records.iter().any(|record| {
            record.key_hint.as_deref() == Some(hint.as_str()) && record.routes.contains(&route)
        }) {
            assert!(
                Instant::now() < deadline,
                "browser did not resolve the published route"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(publisher.shutdown(), "withdrawal was not confirmed");
        let deadline = Instant::now() + Duration::from_secs(10);
        while browser
            .snapshot()
            .records
            .iter()
            .any(|record| record.key_hint.as_deref() == Some(hint.as_str()))
        {
            assert!(
                Instant::now() < deadline,
                "withdrawn service remained visible"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}
