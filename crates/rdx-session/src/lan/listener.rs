#[cfg(feature = "host")]
use super::{ExperimentalLanHost, LanIngress};
use crate::Error;
#[cfg(feature = "host")]
use crate::HostInstance;
use std::collections::BTreeMap;
#[cfg(target_os = "macos")]
use std::collections::HashMap;
#[cfg(any(test, target_os = "macos", target_os = "windows"))]
use std::net::Ipv4Addr;
#[cfg(feature = "host")]
use std::{
    cmp::Reverse,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};
#[cfg(feature = "host")]
use tokio::{net::TcpListener, task::JoinSet};

/// LAN v2 currently supports OS-owned RFC1918 IPv4 addresses on broadcast interfaces.
/// IPv6 needs a scoped route contract before it can be advertised here.
#[cfg(feature = "host")]
pub fn local_addresses() -> Result<Vec<IpAddr>, Error> {
    #[cfg(target_os = "macos")]
    {
        let mut raw = std::ptr::null_mut();
        if unsafe { libc::getifaddrs(&mut raw) } != 0 {
            return Err(Error::Io);
        }
        struct Interfaces(*mut libc::ifaddrs);
        impl Drop for Interfaces {
            fn drop(&mut self) {
                unsafe { libc::freeifaddrs(self.0) };
            }
        }
        let interfaces = Interfaces(raw);
        let mut current = interfaces.0;
        let mut occurrences = HashMap::<Ipv4Addr, (usize, bool)>::new();
        while !current.is_null() {
            let interface = unsafe { &*current };
            if !interface.ifa_addr.is_null()
                && unsafe { (*interface.ifa_addr).sa_family } as i32 == libc::AF_INET
            {
                let address = unsafe { &*interface.ifa_addr.cast::<libc::sockaddr_in>() };
                let ip = Ipv4Addr::from(address.sin_addr.s_addr.to_ne_bytes());
                let required = (libc::IFF_UP | libc::IFF_RUNNING | libc::IFF_BROADCAST) as u32;
                let excluded = (libc::IFF_LOOPBACK | libc::IFF_POINTOPOINT) as u32;
                let eligible = ip.is_private()
                    && interface.ifa_flags & required == required
                    && interface.ifa_flags & excluded == 0;
                let entry = occurrences.entry(ip).or_insert((0, eligible));
                entry.0 += 1;
                entry.1 &= eligible;
            }
            current = interface.ifa_next;
        }
        let mut addresses: Vec<_> = occurrences
            .into_iter()
            .filter_map(|(ip, (count, eligible))| {
                (count == 1 && eligible).then_some(IpAddr::V4(ip))
            })
            .collect();
        addresses.sort();
        Ok(addresses)
    }
    #[cfg(target_os = "linux")]
    {
        Ok(super::interfaces::local_interfaces()?
            .into_iter()
            .map(|interface| IpAddr::V4(interface.address))
            .collect())
    }
    #[cfg(target_os = "windows")]
    {
        windows_addresses::local_addresses()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    Err(Error::Io)
}

#[cfg(any(test, target_os = "windows"))]
const NDIS_PHYSICAL_MEDIUM_UNSPECIFIED: i32 = 0;
#[cfg(any(test, target_os = "windows"))]
const NDIS_PHYSICAL_MEDIUM_802_3: i32 = 14;

#[cfg(any(test, target_os = "windows"))]
#[derive(Clone, Copy)]
struct WindowsAddressObservation {
    index: u32,
    address: Ipv4Addr,
    interface_type: u32,
    physical_medium: i32,
    up: bool,
    broadcast: bool,
    hardware: bool,
    connector: bool,
    tunnel: bool,
    preferred: bool,
    prefix_len: u8,
}

#[cfg(any(test, target_os = "windows"))]
impl WindowsAddressObservation {
    fn eligible(self) -> bool {
        let interface_ok = match self.interface_type {
            6 => matches!(
                self.physical_medium,
                NDIS_PHYSICAL_MEDIUM_802_3 | NDIS_PHYSICAL_MEDIUM_UNSPECIFIED
            ),
            71 => true,
            _ => false,
        };
        self.address.is_private()
            && interface_ok
            && self.up
            && self.broadcast
            && self.hardware
            && self.connector
            && !self.tunnel
            && self.preferred
            && (1..=30).contains(&self.prefix_len)
    }
}

/// A listener-eligible IPv4 address with the interface scope LAN discovery needs.
#[cfg(any(test, target_os = "windows"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct WindowsInterface {
    pub(super) index: u32,
    pub(super) address: Ipv4Addr,
    pub(super) prefix_len: u8,
}

#[cfg(any(test, target_os = "windows"))]
fn select_windows_interfaces(
    observations: impl IntoIterator<Item = WindowsAddressObservation>,
) -> Vec<WindowsInterface> {
    let mut occurrences = BTreeMap::<Ipv4Addr, (usize, bool, WindowsAddressObservation)>::new();
    for observation in observations {
        let entry = occurrences
            .entry(observation.address)
            .or_insert((0, true, observation));
        entry.0 += 1;
        entry.1 &= observation.eligible();
    }
    occurrences
        .into_values()
        .filter(|(count, eligible, _)| *count == 1 && *eligible)
        .map(|(_, _, observation)| WindowsInterface {
            index: observation.index,
            address: observation.address,
            prefix_len: observation.prefix_len,
        })
        .collect()
}

#[cfg(feature = "host")]
#[cfg(any(test, target_os = "windows"))]
fn select_windows_addresses(
    observations: impl IntoIterator<Item = WindowsAddressObservation>,
) -> Vec<IpAddr> {
    select_windows_interfaces(observations)
        .into_iter()
        .map(|interface| IpAddr::V4(interface.address))
        .collect()
}

#[cfg(target_os = "windows")]
pub(super) mod windows_addresses {
    use super::*;
    use std::mem::size_of;
    use windows_sys::Win32::{
        Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR},
        NetworkManagement::{
            IpHelper::{GetAdaptersAddresses, GetIfEntry2, IP_ADAPTER_ADDRESSES_LH, MIB_IF_ROW2},
            Ndis::{IfOperStatusUp, NET_IF_ACCESS_BROADCAST, TUNNEL_TYPE_NONE},
        },
        Networking::WinSock::{IpDadStatePreferred, AF_INET, SOCKADDR_IN},
    };

    #[cfg(feature = "host")]
    pub(super) fn local_addresses() -> Result<Vec<IpAddr>, Error> {
        enumerate()
            .or_else(|_| enumerate())
            .map(select_windows_addresses)
    }

    pub(in crate::lan) fn interfaces() -> Result<Vec<WindowsInterface>, Error> {
        enumerate()
            .or_else(|_| enumerate())
            .map(select_windows_interfaces)
    }

    fn enumerate() -> Result<Vec<WindowsAddressObservation>, Error> {
        // The adapter API fills a caller-owned, pointer-aligned buffer and returns its required size.
        let mut size = 15_360u32;
        let mut buffer = Vec::<u64>::new();
        let mut first = std::ptr::null_mut();
        for _ in 0..3 {
            if size > 1_048_576 {
                return Err(Error::Io);
            }
            buffer.resize((size as usize).div_ceil(size_of::<u64>()), 0);
            let status = unsafe {
                GetAdaptersAddresses(
                    AF_INET as u32,
                    0,
                    std::ptr::null(),
                    buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>(),
                    &mut size,
                )
            };
            if status == NO_ERROR {
                first = buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
                break;
            }
            if status != ERROR_BUFFER_OVERFLOW {
                return Err(Error::Io);
            }
        }
        if first.is_null() {
            return Err(Error::Io);
        }

        let mut observations = Vec::new();
        let mut adapter = first;
        let mut remaining = 1024usize;
        while !adapter.is_null() {
            if remaining == 0 {
                return Err(Error::Io);
            }
            remaining -= 1;
            let current = unsafe { &*adapter };
            let mut row = MIB_IF_ROW2 {
                InterfaceLuid: current.Luid,
                ..Default::default()
            };
            if unsafe { GetIfEntry2(&mut row) } != NO_ERROR {
                return Err(Error::Io);
            }
            let mut unicast = current.FirstUnicastAddress;
            while !unicast.is_null() {
                if remaining == 0 {
                    return Err(Error::Io);
                }
                remaining -= 1;
                let address = unsafe { &*unicast };
                let socket = address.Address.lpSockaddr;
                if !socket.is_null()
                    && address.Address.iSockaddrLength as usize >= size_of::<SOCKADDR_IN>()
                    && unsafe { (*socket).sa_family } == AF_INET
                {
                    let ipv4 = unsafe { &*socket.cast::<SOCKADDR_IN>() };
                    let ip = Ipv4Addr::from(unsafe { ipv4.sin_addr.S_un.S_addr }.to_ne_bytes());
                    let observed = WindowsAddressObservation {
                        index: unsafe { current.Anonymous1.Anonymous.IfIndex },
                        address: ip,
                        interface_type: row.Type,
                        physical_medium: row.PhysicalMediumType,
                        up: current.OperStatus == IfOperStatusUp
                            && row.OperStatus == IfOperStatusUp,
                        broadcast: row.AccessType == NET_IF_ACCESS_BROADCAST,
                        hardware: row.InterfaceAndOperStatusFlags._bitfield & 1 != 0,
                        connector: row.InterfaceAndOperStatusFlags._bitfield & 4 != 0,
                        tunnel: current.TunnelType != TUNNEL_TYPE_NONE
                            || row.TunnelType != TUNNEL_TYPE_NONE,
                        preferred: address.DadState == IpDadStatePreferred,
                        prefix_len: address.OnLinkPrefixLength,
                    };
                    observations.push(observed);
                }
                unicast = address.Next;
            }
            adapter = current.Next;
        }
        Ok(observations)
    }
}

/// Unauthenticated connections the listener serves at once, across all sources. When all are
/// taken, a new connection ends one that has made no progress yet (`Progress`), so idle
/// connections from many addresses keep nobody out.
#[cfg(feature = "host")]
const PREAUTH_TASKS: usize = 16;
/// Connections ended to make room, whose tasks the runtime has not yet ended. They still
/// hold their sockets, and the listener runs at most this many beyond [`PREAUTH_TASKS`].
#[cfg(feature = "host")]
const ENDING_TASKS: usize = PREAUTH_TASKS;
/// Unauthenticated connections one source address may hold, so one LAN device cannot
/// starve pairing, timing, or remembered-session admission for the others.
#[cfg(feature = "host")]
const PREAUTH_PER_SOURCE: usize = 2;

#[cfg(feature = "host")]
#[derive(Clone, Default)]
struct SourceSlots(Arc<std::sync::Mutex<std::collections::HashMap<IpAddr, usize>>>);
#[cfg(feature = "host")]
impl SourceSlots {
    fn acquire(&self, source: IpAddr) -> Option<SourceSlot> {
        let mut held = self.0.lock().ok()?;
        let count = held.entry(source).or_default();
        if *count >= PREAUTH_PER_SOURCE {
            return None;
        }
        *count += 1;
        Some(SourceSlot {
            slots: self.clone(),
            source,
        })
    }
}
#[cfg(feature = "host")]
struct SourceSlot {
    slots: SourceSlots,
    source: IpAddr,
}
#[cfg(feature = "host")]
impl Drop for SourceSlot {
    fn drop(&mut self) {
        let Ok(mut held) = self.slots.0.lock() else {
            return;
        };
        if let Some(count) = held.get_mut(&self.source) {
            *count -= 1;
            if *count == 0 {
                held.remove(&self.source);
            }
        }
    }
}

/// One connection the listener is admitting.
#[cfg(feature = "host")]
struct Admission {
    id: tokio::task::Id,
    source: IpAddr,
    abort: tokio::task::AbortHandle,
    progress: super::Progress,
}

#[cfg(feature = "host")]
#[derive(Debug)]
pub enum LanListenerError {
    Ingress(super::LanIngressError),
    WorkerFailed,
    ListenerFailed,
}

#[cfg(feature = "host")]
pub struct LanListener {
    sockets: BTreeMap<SocketAddr, TcpListener>,
    tasks: JoinSet<Result<LanIngress, super::LanIngressError>>,
    /// The connections being admitted, oldest first. Those ended to make room are taken off
    /// at once, before their tasks have ended.
    admissions: std::collections::VecDeque<Admission>,
    sources: SourceSlots,
    host: Arc<ExperimentalLanHost>,
    publisher: Option<super::discovery::Publisher>,
    publication: super::discovery::PublicationState,
    retry: crate::endpoints::BindBackoff<SocketAddr>,
}
#[cfg(feature = "host")]
impl LanListener {
    pub fn new(host: Arc<ExperimentalLanHost>) -> Self {
        Self {
            sockets: BTreeMap::new(),
            tasks: JoinSet::new(),
            admissions: Default::default(),
            sources: SourceSlots::default(),
            host,
            publisher: super::discovery::Publisher::start().ok(),
            publication: super::discovery::PublicationState::Pending,
            retry: Default::default(),
        }
    }
    /// Takes the computer's LAN addresses, leaving out `excluded`, and has the system announce
    /// the ones the listener is bound to. Reading the addresses and waiting for the system's
    /// answer can take seconds, so both wait away from the calling thread, which serves the
    /// connections and renews the approvals of the sessions that joined over LAN. The caller
    /// awaits one refresh at a time, and each is applied in the order it was made.
    ///
    /// Not cancel-safe: await it to completion. Dropped midway, it can leave the listener's
    /// sockets taken while the system was not yet asked to announce them, or the other way.
    pub async fn refresh(&mut self, excluded: &[IpAddr], port: u16) -> Result<(), Error> {
        let began = std::time::Instant::now();
        let read = away(local_addresses, Err(Error::Io)).await;
        let took = began.elapsed();
        super::slow::note_if_slow(took, || {
            format!(
                "LAN listener: reading this computer's addresses took {} ms",
                took.as_millis()
            )
        });
        let addresses = match read {
            Ok(addresses) => addresses,
            Err(error) => {
                #[cfg(any(target_os = "linux", target_os = "windows"))]
                self.withdraw().await;
                return Err(error);
            }
        };
        self.reconcile(addresses, excluded, port, std::time::Instant::now())
            .await;
        Ok(())
    }
    /// Asks the system to announce `endpoints` and waits for its answer away from this thread.
    async fn publish(&self, endpoints: &[SocketAddr]) -> super::discovery::PublicationState {
        let Some(publisher) = &self.publisher else {
            return super::discovery::PublicationState::Unavailable;
        };
        let asked = publisher.ask(endpoints, self.host.public_key());
        let began = std::time::Instant::now();
        let unavailable = super::discovery::PublicationState::Unavailable;
        let answered = away(move || asked.answer(), unavailable).await;
        let took = began.elapsed();
        super::slow::note_if_slow(took, || {
            format!(
                "LAN announcement: the system answered after {} ms",
                took.as_millis()
            )
        });
        answered
    }
    /// Not cancel-safe: await it to completion, as [`Self::refresh`].
    async fn reconcile(
        &mut self,
        addresses: Vec<IpAddr>,
        excluded: &[IpAddr],
        port: u16,
        now: std::time::Instant,
    ) {
        let desired: Vec<_> = addresses
            .into_iter()
            .filter(|ip| !excluded.contains(ip))
            .map(|ip| SocketAddr::new(ip, port))
            .collect();
        let plan = crate::endpoints::plan(&desired, &self.bound_addrs());
        if !plan.close.is_empty() {
            let retained: Vec<_> = self
                .sockets
                .keys()
                .filter(|address| !plan.close.contains(address))
                .copied()
                .collect();
            self.publish(&retained).await;
            self.sockets
                .retain(|address, _| !plan.close.contains(address));
            self.cancel_admissions();
        }
        self.retry.retain_desired(&desired);
        for address in plan.open {
            if !self.retry.is_ready(&address, now) {
                continue;
            }
            match crate::listeners::Listeners::bind(vec![address.ip()], port)
                .ok()
                .and_then(|listeners| listeners.into_sockets().pop())
                .and_then(|socket| socket.local_addr().ok().map(|actual| (actual, socket)))
            {
                Some((actual, socket)) => {
                    self.retry.succeeded(&address);
                    self.sockets.insert(actual, socket);
                }
                None => self.retry.failed(&address, now),
            }
        }
        self.publication = self.publish(&self.bound_addrs()).await;
    }
    pub fn publication_state(&self) -> super::discovery::PublicationState {
        self.publication
    }
    /// Whether the announcement is unavailable because the system does not allow this
    /// program on the local network, which only macOS says of one
    /// ([`POLICY_DENIED`](super::discovery::POLICY_DENIED)). The listener goes on listening
    /// at its addresses all the same: nothing here ends for it. Whether the system lets a
    /// device on the network reach a program it does not allow there is not known here.
    pub fn is_announcement_denied(&self) -> bool {
        let is_unavailable = self.publication == super::discovery::PublicationState::Unavailable;
        let publisher = self.publisher.as_ref();
        is_unavailable && publisher.is_some_and(super::discovery::Publisher::is_denied)
    }
    pub fn bound_addrs(&self) -> Vec<SocketAddr> {
        self.sockets.keys().copied().collect()
    }
    pub fn cancel_admissions(&mut self) {
        self.tasks.abort_all();
        self.admissions.clear();
    }
    /// Not cancel-safe: await it to completion, as [`Self::refresh`].
    async fn withdraw(&mut self) {
        self.publish(&[]).await;
        self.sockets.clear();
        self.cancel_admissions();
        self.publication = super::discovery::PublicationState::Unavailable;
    }
    /// Stops listening and waits for the announcement to be taken back, which can wait for the
    /// system for up to eight seconds, away from the calling thread: the sessions that joined
    /// over LAN go on after the listener stops, and their approvals are renewed on that thread.
    pub async fn shutdown(mut self) -> bool {
        let publisher = self.publisher.take();
        self.withdraw().await;
        let publisher_clean = match publisher {
            Some(mut publisher) => away(move || publisher.shutdown(), false).await,
            None => true,
        };
        let mut joined = true;
        while let Some(result) = self.tasks.join_next().await {
            if result.is_err_and(|error| !error.is_cancelled()) {
                joined = false;
            }
        }
        joined && publisher_clean
    }
    /// Stops listening for a host that goes on running, without holding its caller up. The
    /// sockets are closed before this returns. The connections still being admitted are told
    /// to end, and each ends, and lets go of the store, when the runtime next runs it: a
    /// caller that closes the store in the same turn, or opens it again, may find it still
    /// held. Taking back the announcement can wait for the system for up to ten seconds, so
    /// that alone goes on in the task this returns, which keeps only the announcement and a
    /// copy of the key it was made with. The task gives whether the announcement was taken
    /// back.
    pub fn close(mut self) -> tokio::task::JoinHandle<bool> {
        let publisher = self.publisher.take();
        let key = *self.host.public_key();
        drop(self);
        tokio::task::spawn_blocking(move || {
            publisher.is_none_or(|mut publisher| {
                publisher.reconcile(&[], &key);
                publisher.shutdown()
            })
        })
    }
    /// Stops listening as [`Self::close`] does, and gives what the listener still announces,
    /// for a host that asks for the announcement to be taken back until the system says that
    /// it is. None where the listener never had an announcement to make.
    #[cfg(target_os = "windows")]
    pub fn close_announced(mut self) -> Option<Announcement> {
        let publisher = self.publisher.take()?;
        let key = *self.host.public_key();
        Some(Announcement { publisher, key })
    }
    pub async fn next(&mut self, instance: &HostInstance) -> Result<LanIngress, LanListenerError> {
        let mut accept_backoff: Option<tokio::time::Instant> = None;
        loop {
            let backing_off = accept_backoff.is_some();
            tokio::select! {
                result = self.tasks.join_next_with_id(), if !self.tasks.is_empty() => {
                    match result {
                        Some(Ok((id, result))) => {
                            self.forget(id);
                            return result.map_err(LanListenerError::Ingress);
                        }
                        Some(Err(error)) => {
                            self.forget(error.id());
                            if !error.is_cancelled() {
                                return Err(LanListenerError::WorkerFailed);
                            }
                        }
                        None => (),
                    }
                }
                _ = async {
                    if let Some(until) = accept_backoff {
                        tokio::time::sleep_until(until).await;
                    }
                }, if backing_off => {
                    accept_backoff = None;
                }
                accepted = std::future::poll_fn(|cx| {
                    for listener in self.sockets.values() {
                        if let std::task::Poll::Ready(result) = listener.poll_accept(cx) { return std::task::Poll::Ready(result); }
                    }
                    std::task::Poll::Pending
                }), if !backing_off && self.has_room() => {
                    let (socket, source) = match accepted {
                        Ok(pair) => pair,
                        Err(error) if is_transient_accept_error(&error) => {
                            if is_resource_accept_error(&error) {
                                accept_backoff = Some(
                                    tokio::time::Instant::now() + Duration::from_millis(50),
                                );
                            }
                            continue;
                        }
                        Err(_) => return Err(LanListenerError::ListenerFailed),
                    };
                    let host = Arc::clone(&self.host);
                    let instance = instance.clone();
                    // Dropping the socket closes an excess connection immediately.
                    self.admit(source.ip(), move |progress| async move {
                        let until = tokio::time::Instant::now() + Duration::from_secs(15);
                        host.ingress_marking(socket, &instance, until, &progress).await
                    });
                }
            }
        }
    }
    /// Whether a connection accepted now could be admitted: there is room, or one that has
    /// made no progress can be ended to make it. A connection makes progress as it takes one
    /// of the store's four slots, which it holds until it ends, or as it spends one of a
    /// pairing window's five starts, so a full listener nearly always has others to end; one
    /// that has none takes no connection until a connection ends.
    fn has_room(&self) -> bool {
        let is_full = self.admissions.len() >= PREAUTH_TASKS;
        let can_end = || self.admissions.iter().any(|a| !a.progress.is_made());
        self.tasks.len() < PREAUTH_TASKS + ENDING_TASKS && (!is_full || can_end())
    }
    /// Ends a connection that has made no progress, to make room for a new one: of the
    /// address that holds the most such connections, the oldest. One device holding
    /// connections open from many addresses holds as many as it may from each, while a
    /// person's device is past its handshake in a moment. False where every connection has
    /// made progress.
    fn end_one_without_progress(&mut self) -> bool {
        let without_progress = |a: &&Admission| !a.progress.is_made();
        let held = |source| {
            let held = self.admissions.iter().filter(without_progress);
            held.filter(|a| a.source == source).count()
        };
        let ended = self
            .admissions
            .iter()
            .enumerate()
            .filter(|(_, admission)| !admission.progress.is_made())
            .max_by_key(|(index, admission)| (held(admission.source), Reverse(*index)))
            .map(|(index, _)| index);
        let Some(ended) = ended.and_then(|index| self.admissions.remove(index)) else {
            return false;
        };
        ended.abort.abort();
        true
    }
    /// Admits the connection `admission` makes of the progress marker it is given, from
    /// `source`. A connection that cannot be admitted is dropped unstarted, which closes it.
    fn admit<A>(&mut self, source: IpAddr, admission: impl FnOnce(super::Progress) -> A)
    where
        A: std::future::Future<Output = Result<LanIngress, super::LanIngressError>>
            + Send
            + 'static,
    {
        let Some(slot) = self.sources.acquire(source) else {
            return;
        };
        if !self.has_room() {
            return;
        }
        let is_full = self.admissions.len() >= PREAUTH_TASKS;
        if is_full && !self.end_one_without_progress() {
            return;
        }
        let progress = super::Progress::default();
        let admitting = admission(progress.clone());
        let abort = self.tasks.spawn(async move {
            let _slot = slot;
            admitting.await
        });
        self.admissions.push_back(Admission {
            id: abort.id(),
            source,
            abort,
            progress,
        });
    }
    fn forget(&mut self, id: tokio::task::Id) {
        self.admissions.retain(|admission| admission.id != id);
    }
}

/// Whether a `TcpListener::poll_accept` error is transient (aborted/reset peer, protocol
/// hiccup, or temporary resource pressure) and must not disable LAN hosting permanently.
#[cfg(feature = "host")]
fn is_transient_accept_error(error: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    if matches!(
        error.kind(),
        ErrorKind::ConnectionAborted
            | ErrorKind::ConnectionReset
            | ErrorKind::Interrupted
            | ErrorKind::WouldBlock
    ) {
        return true;
    }
    if is_resource_accept_error(error) {
        return true;
    }
    #[cfg(unix)]
    {
        matches!(
            error.raw_os_error(),
            Some(
                libc::ECONNABORTED
                    | libc::ECONNRESET
                    | libc::EPROTO
                    | libc::ENETDOWN
                    | libc::ENETUNREACH
                    | libc::EHOSTUNREACH
                    | libc::EHOSTDOWN
                    | libc::EAGAIN
                    | libc::EINTR
            )
        )
    }
    #[cfg(windows)]
    {
        const WSAEINTR: i32 = 10004;
        const WSAEWOULDBLOCK: i32 = 10035;
        const WSAENETDOWN: i32 = 10050;
        const WSAENETRESET: i32 = 10052;
        const WSAECONNABORTED: i32 = 10053;
        const WSAECONNRESET: i32 = 10054;
        matches!(
            error.raw_os_error(),
            Some(
                WSAEINTR
                    | WSAEWOULDBLOCK
                    | WSAENETDOWN
                    | WSAENETRESET
                    | WSAECONNABORTED
                    | WSAECONNRESET
            )
        )
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

/// Whether a transient `poll_accept` error reflects FD/buffer exhaustion that needs brief backoff.
#[cfg(feature = "host")]
fn is_resource_accept_error(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        matches!(
            error.raw_os_error(),
            Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM)
        )
    }
    #[cfg(windows)]
    {
        const WSAEMFILE: i32 = 10024;
        const WSAENOBUFS: i32 = 10055;
        matches!(error.raw_os_error(), Some(WSAEMFILE | WSAENOBUFS))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = error;
        false
    }
}

/// Runs blocking `work` away from the calling thread, which goes on serving its other tasks
/// meanwhile, and gives what it gave. Work that panicked panics here too, as it would have on
/// this thread; work the runtime dropped unstarted as it shut down gives `dropped`.
#[cfg(feature = "host")]
async fn away<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static, dropped: T) -> T {
    match tokio::task::spawn_blocking(work).await {
        Ok(given) => given,
        Err(ended) => match ended.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            Err(_) => dropped,
        },
    }
}

#[cfg(feature = "host")]
impl Drop for LanListener {
    fn drop(&mut self) {
        self.publisher.take();
    }
}

/// How long one try at taking an announcement back waits for the system to say that it is
/// gone. The system answers a withdrawal a moment after it was asked for.
#[cfg(feature = "host")]
#[cfg(target_os = "windows")]
const WITHDRAW_WAIT: Duration = Duration::from_secs(3);

/// What a closed listener still announces on the network: the announcement and a copy of the
/// key it was made with, and nothing of the store. Dropping it waits for the system for up
/// to eight seconds, so it is dropped where [`Self::withdraw`] is called.
#[cfg(feature = "host")]
#[cfg(target_os = "windows")]
pub struct Announcement {
    publisher: super::discovery::Publisher,
    key: [u8; 44],
}

#[cfg(feature = "host")]
#[cfg(target_os = "windows")]
impl Announcement {
    /// One try at taking the announcement back. It waits for the system, so it is called
    /// away from the thread that serves connections. Gives the announcement back when the
    /// system has not said by the end of the wait that nothing is announced: the system goes
    /// on withdrawing it meanwhile, and the next try asks again.
    pub fn withdraw(self) -> Result<(), Self> {
        use super::discovery::PublicationState::Available;
        let until = std::time::Instant::now() + WITHDRAW_WAIT;
        while self.publisher.reconcile(&[], &self.key) != Available {
            if std::time::Instant::now() >= until {
                return Err(self);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    }

    /// Lets go of the announcement, for a host that no longer asks for it to be taken back.
    /// It waits for the system for up to eight seconds, so it is called away from the thread
    /// that serves connections. Whether the system said that nothing of it is announced any
    /// more: a host that stops counts one that it did not into how it ended.
    pub fn close(mut self) -> bool {
        self.publisher.shutdown()
    }
}

#[cfg(test)]
mod windows_address_tests {
    use super::*;

    fn observation(address: [u8; 4]) -> WindowsAddressObservation {
        WindowsAddressObservation {
            index: 7,
            address: Ipv4Addr::from(address),
            interface_type: 6,
            physical_medium: NDIS_PHYSICAL_MEDIUM_802_3,
            up: true,
            broadcast: true,
            hardware: true,
            connector: true,
            tunnel: false,
            preferred: true,
            prefix_len: 24,
        }
    }

    #[test]
    fn admits_only_physical_broadcast_private_routes() {
        let good = observation([192, 168, 50, 2]);
        let mut dock = observation([192, 168, 50, 3]);
        dock.physical_medium = NDIS_PHYSICAL_MEDIUM_UNSPECIFIED;
        let mut wifi = observation([192, 168, 50, 4]);
        wifi.interface_type = 71;
        wifi.physical_medium = 9;
        assert_eq!(
            select_windows_addresses([good, dock, wifi]),
            vec![
                IpAddr::V4(good.address),
                IpAddr::V4(dock.address),
                IpAddr::V4(wifi.address),
            ]
        );

        let mut rejected = vec![observation([10, 0, 0, 2])];
        rejected[0].up = false;
        let mut virtual_link = observation([10, 0, 0, 3]);
        virtual_link.hardware = false;
        rejected.push(virtual_link);
        let mut no_connector = observation([10, 0, 0, 14]);
        no_connector.connector = false;
        rejected.push(no_connector);
        let mut point_to_point = observation([10, 0, 0, 4]);
        point_to_point.broadcast = false;
        rejected.push(point_to_point);
        let mut tunnel = observation([10, 0, 0, 5]);
        tunnel.tunnel = true;
        rejected.push(tunnel);
        let mut tentative = observation([10, 0, 0, 6]);
        tentative.preferred = false;
        rejected.push(tentative);
        let mut no_broadcast_prefix = observation([10, 0, 0, 7]);
        no_broadcast_prefix.prefix_len = 31;
        rejected.push(no_broadcast_prefix);
        let mut unknown_type = observation([10, 0, 0, 8]);
        unknown_type.interface_type = 131;
        rejected.push(unknown_type);
        let mut bluetooth_pan = observation([10, 0, 0, 15]);
        bluetooth_pan.physical_medium = 10;
        rejected.push(bluetooth_pan);
        let mut wwan = observation([10, 0, 0, 16]);
        wwan.physical_medium = 8;
        rejected.push(wwan);
        rejected.push(observation([100, 64, 0, 9]));
        assert!(select_windows_addresses(rejected).is_empty());
    }

    #[test]
    fn rejects_duplicate_addresses_even_if_one_interface_is_eligible() {
        let good = observation([172, 16, 1, 4]);
        let mut virtual_link = good;
        virtual_link.hardware = false;
        assert!(select_windows_addresses([good, virtual_link]).is_empty());
    }

    #[test]
    fn discovery_interfaces_keep_the_listener_admission_rules_and_scope() {
        let good = observation([192, 168, 50, 2]);
        let mut other = observation([10, 0, 0, 2]);
        other.index = 9;
        other.prefix_len = 16;
        let mut tunnel = observation([10, 0, 0, 5]);
        tunnel.tunnel = true;
        assert_eq!(
            select_windows_interfaces([good, other, tunnel]),
            vec![
                WindowsInterface {
                    index: 9,
                    address: other.address,
                    prefix_len: 16,
                },
                WindowsInterface {
                    index: 7,
                    address: good.address,
                    prefix_len: 24,
                },
            ]
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn enumerates_native_windows_adapters() {
        assert!(local_addresses().is_ok());
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::DirBuilderExt,
        sync::atomic::{AtomicBool, Ordering},
    };

    struct Root(std::path::PathBuf);
    impl Root {
        fn new() -> Self {
            let suffix = u128::from_ne_bytes(super::super::random().unwrap());
            let path =
                super::super::store::test_root().join(format!("rdx-lan-listener-{suffix:x}"));
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .unwrap();
            Self(path)
        }
    }
    impl Drop for Root {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[tokio::test]
    async fn shutdown_closes_sockets_and_joins_aborted_ingress() {
        struct Finished(Arc<AtomicBool>);
        impl Drop for Finished {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }

        let root = Root::new();
        let host = open_host(&root).await;
        let mut listener = LanListener::new(Arc::clone(&host));
        let socket = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = socket.local_addr().unwrap();
        listener.sockets.insert(address, socket);

        let finished = Arc::new(AtomicBool::new(false));
        let (started, ready) = tokio::sync::oneshot::channel();
        let guard = Finished(Arc::clone(&finished));
        listener.tasks.spawn(async move {
            let _guard = guard;
            started.send(()).unwrap();
            std::future::pending::<Result<LanIngress, super::super::LanIngressError>>().await
        });
        ready.await.unwrap();

        assert!(listener.shutdown().await);
        assert!(finished.load(Ordering::Acquire));
        let rebound = TcpListener::bind(address).await.unwrap();
        assert_eq!(rebound.local_addr().unwrap(), address);

        let mut failed = LanListener::new(host);
        let (started, ready) = tokio::sync::oneshot::channel();
        failed.tasks.spawn(async move {
            started.send(()).unwrap();
            panic!("synthetic ingress panic");
        });
        ready.await.unwrap();
        assert!(!failed.shutdown().await);
    }

    /// A host that turns LAN hosting off while it runs closes its listener on the thread that
    /// serves every other connection, and opens the store again when LAN hosting is turned
    /// back on. So the close may not wait there, and what goes on after it may not hold the
    /// store. The admissions are not gone when the close returns: each is ended by the
    /// runtime, on its next turn.
    #[tokio::test]
    async fn closing_shuts_the_sockets_at_once_and_ends_each_admission_on_its_next_turn() {
        let root = Root::new();
        let host = open_host(&root).await;
        let mut listener = LanListener::new(Arc::clone(&host));
        let socket = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = socket.local_addr().unwrap();
        listener.sockets.insert(address, socket);
        let admitting = Arc::clone(&host);
        let (started, ready) = tokio::sync::oneshot::channel();
        listener.tasks.spawn(async move {
            let _store = admitting;
            started.send(()).unwrap();
            std::future::pending::<Result<LanIngress, super::super::LanIngressError>>().await
        });
        ready.await.unwrap();

        let announcement = listener.close();
        let rebound = TcpListener::bind(address).await.unwrap();
        assert_eq!(rebound.local_addr().unwrap(), address);
        // The admission that was under way ends as soon as it is given a turn.
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        let holders = Arc::strong_count(&host);
        assert_eq!(holders, 1, "the store is still held after the close");
        assert!(announcement.await.unwrap());
    }

    #[tokio::test]
    async fn addresses_appearing_changing_and_vanishing_move_the_listeners() {
        let root = Root::new();
        let mut listener = LanListener::new(open_host(&root).await);
        listener.publisher = None;
        let port = {
            let probe = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            probe.local_addr().unwrap().port()
        };
        let (v4, v6): (IpAddr, IpAddr) = ("127.0.0.1".parse().unwrap(), "::1".parse().unwrap());
        let now = std::time::Instant::now();
        listener.reconcile(Vec::new(), &[], port, now).await;
        assert!(listener.bound_addrs().is_empty());
        listener.reconcile(vec![v4], &[], port, now).await;
        assert_eq!(listener.bound_addrs(), [SocketAddr::new(v4, port)]);
        listener.reconcile(vec![v6], &[], port, now).await;
        assert_eq!(listener.bound_addrs(), [SocketAddr::new(v6, port)]);
        listener.reconcile(vec![v4, v6], &[v6], port, now).await;
        assert_eq!(listener.bound_addrs(), [SocketAddr::new(v4, port)]);
        listener.reconcile(Vec::new(), &[], port, now).await;
        assert!(listener.bound_addrs().is_empty());
        listener.reconcile(vec![v4], &[], port, now).await;
        assert_eq!(listener.bound_addrs(), [SocketAddr::new(v4, port)]);
    }

    #[tokio::test]
    async fn unbindable_lan_address_backs_off_then_recovers() {
        let root = Root::new();
        let mut listener = LanListener::new(open_host(&root).await);
        listener.publisher = None;
        let occupied = TcpListener::bind("[::1]:0").await.unwrap();
        let port = occupied.local_addr().unwrap().port();
        let v6: IpAddr = "::1".parse().unwrap();
        let now = std::time::Instant::now();
        listener.reconcile(vec![v6], &[], port, now).await;
        assert!(listener.bound_addrs().is_empty());
        drop(occupied);
        listener
            .reconcile(vec![v6], &[], port, now + Duration::from_secs(1))
            .await;
        assert!(listener.bound_addrs().is_empty(), "inside backoff");
        listener
            .reconcile(vec![v6], &[], port, now + Duration::from_secs(4))
            .await;
        assert_eq!(listener.bound_addrs(), [SocketAddr::new(v6, port)]);
    }

    async fn open_host(root: &Root) -> Arc<ExperimentalLanHost> {
        crate::lan::tests::retry_busy(|| {
            ExperimentalLanHost::open(
                root.0.clone(),
                super::super::ExperimentalStoreChannel::Development,
                tokio::time::Instant::now() + Duration::from_secs(5),
            )
        })
        .await
        .map(Arc::new)
        .unwrap_or_else(|error| panic!("listener test could not open LAN host store: {error:?}"))
    }

    #[tokio::test]
    async fn one_source_cannot_hold_every_pre_authentication_slot() {
        use tokio::io::AsyncReadExt;
        let root = Root::new();
        let mut listener = LanListener::new(open_host(&root).await);
        let socket = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = socket.local_addr().unwrap();
        listener.sockets.insert(address, socket);
        let instance: HostInstance = "a".repeat(64).parse().unwrap();
        let serve = tokio::time::timeout(Duration::from_secs(2), listener.next(&instance));
        let probe = async {
            let mut idle = Vec::new();
            for _ in 0..PREAUTH_PER_SOURCE {
                idle.push(tokio::net::TcpStream::connect(address).await.unwrap());
            }
            let mut excess = tokio::net::TcpStream::connect(address).await.unwrap();
            let mut byte = [0; 1];
            let closed = tokio::time::timeout(Duration::from_secs(1), excess.read(&mut byte))
                .await
                .expect("an excess connection from one source is closed promptly");
            assert!(matches!(closed, Ok(0) | Err(_)));
            idle
        };
        let (served, _idle) = tokio::join!(serve, probe);
        assert!(served.is_err(), "idle connections produce no ingress");
        assert!(listener.tasks.len() <= PREAUTH_PER_SOURCE);
    }

    #[test]
    fn pre_authentication_slots_are_per_source_and_released_on_drop() {
        let slots = SourceSlots::default();
        let first: IpAddr = Ipv4Addr::new(192, 0, 2, 1).into();
        let second: IpAddr = Ipv4Addr::new(192, 0, 2, 2).into();
        let held: Vec<_> = (0..PREAUTH_PER_SOURCE)
            .map(|_| slots.acquire(first).unwrap())
            .collect();
        assert!(slots.acquire(first).is_none());
        let other = slots.acquire(second).unwrap();
        drop(held);
        assert!(slots.acquire(first).is_some());
        drop(other);
        assert!(slots.0.lock().unwrap().is_empty());
    }

    /// Serves every connection to `socket` at once, as the listener's tasks do, and answers
    /// the status requests among them.
    fn serve_concurrently(host: Arc<ExperimentalLanHost>, socket: TcpListener) -> JoinSet<()> {
        let mut serving = JoinSet::new();
        serving.spawn(async move {
            let mut admitting = JoinSet::new();
            let instance: HostInstance = "a".repeat(64).parse().unwrap();
            loop {
                let (connection, _) = socket.accept().await.unwrap();
                let (host, instance) = (Arc::clone(&host), instance.clone());
                admitting.spawn(async move {
                    let until = tokio::time::Instant::now() + Duration::from_secs(15);
                    let admitted = host.ingress(connection, &instance, until).await;
                    if let Ok(LanIngress::AuthenticatedIntent(intent)) = admitted {
                        let crate::AuthenticatedIntent::Status(request) = intent else {
                            return;
                        };
                        let _ = request.status(listening()).await;
                    }
                });
            }
        });
        serving
    }
    fn listening() -> crate::HostStatus {
        crate::HostStatus {
            availability: Default::default(),
            listener: "listening".into(),
            screen_capture: "granted".into(),
            accessibility: "granted".into(),
            desktop: "unverified".into(),
            occupancy: "vacant".into(),
        }
    }

    /// Connections that finish TLS and then say nothing hold nothing of the store, so they
    /// keep out neither a pairing nor a saved viewer's status request, also from the very
    /// addresses they come from (127.0.0.1 and ::1 here: a device on the network may hold
    /// many addresses).
    #[tokio::test]
    async fn idle_connections_keep_neither_a_pairing_nor_a_saved_status_request_out() {
        let _serial = crate::lan::tests::PASSWORD_TESTS.lock().await;
        let (root, viewer_root) = (Root::new(), Root::new());
        let host = open_host(&root).await;
        let host_key = *host.public_key();
        let mut routes = Vec::new();
        let mut serving = Vec::new();
        for ip in [IpAddr::from(Ipv4Addr::LOCALHOST), "::1".parse().unwrap()] {
            let socket = TcpListener::bind((ip, 0)).await.unwrap();
            routes.push(socket.local_addr().unwrap());
            serving.push(serve_concurrently(Arc::clone(&host), socket));
        }
        let code = super::super::PairingCode::generate().unwrap();
        let typed = super::super::PairingCode::parse(&code.expose(|code| *code)).unwrap();
        host.open_invitation(code).await.unwrap();
        let viewer = super::super::ExperimentalLanHelper::open(
            viewer_root.0.clone(),
            super::super::ExperimentalStoreChannel::Development,
            tokio::time::Instant::now() + Duration::from_secs(5),
        )
        .await
        .unwrap();
        let stranger = super::super::DeviceIdentity::generate_ephemeral().unwrap();
        let until = || tokio::time::Instant::now() + Duration::from_secs(30);

        let socket = tokio::net::TcpStream::connect(routes[0]).await.unwrap();
        let pairing_alpn = super::super::tls::Channel::durable_client(socket, &stranger, None);
        let _idle_pairing = pairing_alpn.await.unwrap();
        let paired = viewer.pair(routes[0], typed, until()).await;
        let paired = paired.expect("an idle connection kept the pairing out");

        let socket = tokio::net::TcpStream::connect(routes[1]).await.unwrap();
        let alpns = super::super::session::ALPNS;
        let session_alpn =
            super::super::tls::Channel::session_client(socket, &stranger, host_key, alpns);
        let _idle_session = session_alpn.await.unwrap();
        let status = viewer
            .query_status(paired.handle(), routes[1], until())
            .await;
        let status = status.expect("an idle connection kept the saved viewer out");
        assert_eq!(status.status().listener, "listening");
        drop(serving);
    }

    /// Runs the listener as a host does, answering status requests, until dropped.
    async fn drive(listener: &mut LanListener) {
        let instance: HostInstance = "a".repeat(64).parse().unwrap();
        loop {
            let admitted = listener.next(&instance).await;
            use crate::AuthenticatedIntent::Status;
            if let Ok(LanIngress::AuthenticatedIntent(Status(request))) = admitted {
                let _ = request.status(listening()).await;
            }
        }
    }

    /// Admits a connection that never gets anywhere, as a device on the network can hold
    /// open from each of its addresses, or one that made progress at once when `progressed`.
    /// Its task, or None where it was turned away.
    fn held(
        listener: &mut LanListener,
        source: IpAddr,
        progressed: bool,
    ) -> Option<tokio::task::Id> {
        let newest = |listener: &LanListener| listener.admissions.back().map(|a| a.id);
        let before = newest(listener);
        listener.admit(source, move |progress| {
            if progressed {
                progress.mark();
            }
            std::future::pending::<Result<LanIngress, super::super::LanIngressError>>()
        });
        let after = newest(listener);
        after.filter(|_| after != before)
    }
    fn is_admitted(listener: &LanListener, id: tokio::task::Id) -> bool {
        listener
            .admissions
            .iter()
            .any(|admission| admission.id == id)
    }

    /// Every slot of a listener held by connections from many addresses that never get
    /// anywhere keeps out neither a pairing nor a saved viewer: each new connection ends one
    /// of those, never one that made progress, and no address holds more than its share.
    #[tokio::test]
    async fn a_full_listener_ends_a_connection_that_got_nowhere_to_let_a_viewer_in() {
        let _serial = crate::lan::tests::PASSWORD_TESTS.lock().await;
        let (root, viewer_root) = (Root::new(), Root::new());
        let host = open_host(&root).await;
        let mut listener = LanListener::new(Arc::clone(&host));
        listener.publisher = None;
        let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let route = socket.local_addr().unwrap();
        listener.sockets.insert(route, socket);
        let device = |n: u8| IpAddr::from(Ipv4Addr::new(192, 0, 2, n));
        let mut progressed = Vec::new();
        let mut idle = Vec::new();
        // Eight addresses hold two connections each. The first of four of them made progress.
        for n in 1..=8 {
            for slot in 0..PREAUTH_PER_SOURCE {
                let has_progress = n <= 4 && slot == 0;
                let admitted = held(&mut listener, device(n), has_progress).unwrap();
                match has_progress {
                    true => progressed.push(admitted),
                    false => idle.push(admitted),
                }
            }
        }
        assert_eq!(listener.admissions.len(), PREAUTH_TASKS);
        // An address holding its share is turned away, and ends nobody's connection.
        assert_eq!(held(&mut listener, device(8), false), None);
        assert!(idle.iter().all(|id| is_admitted(&listener, *id)));

        let code = super::super::PairingCode::generate().unwrap();
        let typed = super::super::PairingCode::parse(&code.expose(|code| *code)).unwrap();
        host.open_invitation(code).await.unwrap();
        let viewer = super::super::ExperimentalLanHelper::open(
            viewer_root.0.clone(),
            super::super::ExperimentalStoreChannel::Development,
            tokio::time::Instant::now() + Duration::from_secs(5),
        )
        .await
        .unwrap();
        let until = || tokio::time::Instant::now() + Duration::from_secs(10);
        let paired = tokio::select! {
            _ = drive(&mut listener) => unreachable!(),
            paired = viewer.pair(route, typed, until()) => paired,
        };
        let paired = paired.expect("a full listener kept the pairing out");
        // Fill it again from addresses of their own, which each have room.
        for n in 9..=24 {
            if listener.admissions.len() < PREAUTH_TASKS {
                idle.push(held(&mut listener, device(n), false).unwrap());
            }
        }
        assert_eq!(listener.admissions.len(), PREAUTH_TASKS);
        let status = tokio::select! {
            _ = drive(&mut listener) => unreachable!(),
            status = viewer.query_status(paired.handle(), route, until()) => status,
        };
        let status = status.expect("a full listener kept the saved viewer out");
        assert_eq!(status.status().listener, "listening");
        assert!(progressed.iter().all(|id| is_admitted(&listener, *id)));
        assert!(idle.iter().any(|id| !is_admitted(&listener, *id)));
        assert!(listener.admissions.len() <= PREAUTH_TASKS);
    }

    /// The approval of a session over LAN is renewed every second on the thread that serves
    /// the host's connections, the thread that also asks the system to announce the host and
    /// stops the listener. A system that is slow to answer (a busy DNS-SD service) must hold
    /// that thread up neither while the announcement is asked about nor while the listener
    /// stops and its announcer ends, or the session, which goes on after the listener stopped,
    /// ends for an approval nothing renewed.
    #[tokio::test]
    async fn a_slow_announcement_does_not_end_a_lan_session_for_its_approval() {
        let _serial = crate::lan::tests::PASSWORD_TESTS.lock().await;
        let (root, viewer_root) = (Root::new(), Root::new());
        let host = open_host(&root).await;
        let mut listener = LanListener::new(Arc::clone(&host));
        listener.publisher = None;
        let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let route = socket.local_addr().unwrap();
        listener.sockets.insert(route, socket);
        let code = super::super::PairingCode::generate().unwrap();
        let typed = super::super::PairingCode::parse(&code.expose(|code| *code)).unwrap();
        host.open_invitation(code).await.unwrap();
        let viewer = super::super::ExperimentalLanHelper::open(
            viewer_root.0.clone(),
            super::super::ExperimentalStoreChannel::Development,
            tokio::time::Instant::now() + Duration::from_secs(5),
        )
        .await
        .unwrap();
        let until = || tokio::time::Instant::now() + Duration::from_secs(15);
        let paired = tokio::select! {
            _ = drive(&mut listener) => unreachable!(),
            paired = viewer.pair(route, typed, until()) => paired,
        };
        let paired = paired.unwrap();
        // Longer than the wait for any one answer of the system, and long enough that its
        // announcer is still busy for longer than the approval lasts once that wait is over.
        let slow = Duration::from_secs(5);
        listener.publisher = Some(super::super::discovery::Publisher::answering_after(slow));

        let instance: HostInstance = "a".repeat(64).parse().unwrap();
        let answered = async move {
            let request = loop {
                use crate::AuthenticatedIntent::Status;
                if let Ok(LanIngress::AuthenticatedIntent(Status(request))) =
                    listener.next(&instance).await
                {
                    break request;
                }
            };
            // The addresses are the ones the listener holds: only the announcement is asked
            // about again, while the session's approval is held.
            listener
                .reconcile(
                    vec![route.ip()],
                    &[],
                    route.port(),
                    std::time::Instant::now(),
                )
                .await;
            // The session goes on after the listener stopped.
            assert!(
                listener.shutdown().await,
                "the listener did not stop cleanly"
            );
            request.status(listening()).await
        };
        let asked = viewer.query_status(paired.handle(), route, until());
        let both = async { tokio::join!(answered, asked) };
        let ended = tokio::time::timeout(Duration::from_secs(20), both).await;
        let (answered, asked) = ended.expect("the host or the viewer never finished");
        assert!(answered.is_ok(), "the host's answer failed: {answered:?}");
        let asked = asked.expect("the viewer was not answered");
        assert_eq!(asked.status().listener, "listening");
    }

    #[tokio::test]
    async fn stalled_handshake_releases_its_slot_before_the_session_deadline() {
        use tokio::io::AsyncWriteExt;
        let root = Root::new();
        let host = open_host(&root).await;
        let socket = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = socket.local_addr().unwrap();
        let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
        // A TLS record type byte followed by silence.
        client.write_all(&[0x16]).await.unwrap();
        let (accepted, _) = socket.accept().await.unwrap();
        let instance: HostInstance = "a".repeat(64).parse().unwrap();
        let started = std::time::Instant::now();
        let result = host
            .ingress(
                accepted,
                &instance,
                tokio::time::Instant::now() + Duration::from_secs(15),
            )
            .await;
        assert!(result.is_err());
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "{:?}",
            started.elapsed()
        );
    }
}

#[cfg(all(test, feature = "host"))]
mod accept_error_tests {
    use super::{is_resource_accept_error, is_transient_accept_error};

    #[test]
    fn transient_accept_errors_are_retried_and_fatal_ones_remain_fatal() {
        use std::io::{Error, ErrorKind};
        for kind in [
            ErrorKind::ConnectionAborted,
            ErrorKind::ConnectionReset,
            ErrorKind::Interrupted,
            ErrorKind::WouldBlock,
        ] {
            let error = Error::from(kind);
            assert!(is_transient_accept_error(&error), "{kind:?}");
            assert!(!is_resource_accept_error(&error), "{kind:?}");
        }
        #[cfg(unix)]
        {
            for code in [
                libc::ECONNABORTED,
                libc::ECONNRESET,
                libc::EPROTO,
                libc::ENETDOWN,
            ] {
                assert!(is_transient_accept_error(&Error::from_raw_os_error(code)));
            }
            for code in [libc::EMFILE, libc::ENFILE, libc::ENOBUFS, libc::ENOMEM] {
                let error = Error::from_raw_os_error(code);
                assert!(is_transient_accept_error(&error));
                assert!(is_resource_accept_error(&error));
            }
            assert!(!is_transient_accept_error(&Error::from_raw_os_error(
                libc::EBADF
            )));
            assert!(!is_transient_accept_error(&Error::from_raw_os_error(
                libc::EINVAL
            )));
        }
        #[cfg(windows)]
        {
            for code in [10024, 10055] {
                let error = Error::from_raw_os_error(code);
                assert!(is_transient_accept_error(&error));
                assert!(is_resource_accept_error(&error));
            }
            assert!(!is_transient_accept_error(&Error::from_raw_os_error(10022)));
        }
    }
}
