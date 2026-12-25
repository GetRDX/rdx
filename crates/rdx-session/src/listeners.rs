use crate::endpoints::{plan, BindBackoff};
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    collections::BTreeSet,
    future::poll_fn,
    io,
    net::{IpAddr, SocketAddr},
    sync::atomic::{AtomicUsize, Ordering},
    task::Poll,
    time::Instant,
};
use tokio::net::{TcpListener, TcpStream};

pub(crate) struct Listeners {
    sockets: Vec<TcpListener>,
    next: AtomicUsize,
    retry: BindBackoff<IpAddr>,
    /// The port asked for, which the addresses below were tried at.
    port: u16,
    /// Addresses whose last bind failed because another socket holds them.
    held: BTreeSet<IpAddr>,
    /// Addresses of `held` that were said ([`Self::newly_held`]).
    told: BTreeSet<IpAddr>,
}

impl Listeners {
    pub(crate) fn bind(mut addresses: Vec<IpAddr>, port: u16) -> io::Result<Self> {
        addresses.sort();
        addresses.dedup();
        if addresses.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no local addresses",
            ));
        }
        for attempt in 0..3 {
            match Self::bind_all(&addresses, port) {
                Err(error)
                    if port == 0 && attempt < 2 && error.kind() == io::ErrorKind::AddrInUse => {}
                result => return result,
            }
        }
        unreachable!()
    }

    fn bind_all(addresses: &[IpAddr], mut port: u16) -> io::Result<Self> {
        let mut sockets = Vec::with_capacity(addresses.len());
        for ip in addresses {
            let socket = Socket::new(
                if ip.is_ipv4() {
                    Domain::IPV4
                } else {
                    Domain::IPV6
                },
                Type::STREAM,
                Some(Protocol::TCP),
            )?;
            if ip.is_ipv6() {
                socket.set_only_v6(true)?;
            }
            #[cfg(unix)]
            socket.set_reuse_address(true)?;
            socket.set_nonblocking(true)?;
            socket.bind(&SocketAddr::new(*ip, port).into())?;
            socket.listen(128)?;
            let socket = TcpListener::from_std(socket.into())?;
            port = socket.local_addr()?.port();
            sockets.push(socket);
        }
        Ok(Self {
            sockets,
            next: AtomicUsize::new(0),
            retry: BindBackoff::default(),
            port,
            held: BTreeSet::new(),
            told: BTreeSet::new(),
        })
    }

    /// Binds every address that can be bound now. Addresses that fail (for
    /// example an IPv6 address still completing duplicate detection) are
    /// retried by `reconcile` with backoff instead of failing the whole set.
    /// An error where nothing could be bound, unless another socket holds an
    /// address: the listeners then wait for it, listening on none.
    pub(crate) fn bind_available(addresses: Vec<IpAddr>, port: u16) -> io::Result<Self> {
        Self::bind_available_at(addresses, port, Instant::now())
    }

    fn bind_available_at(addresses: Vec<IpAddr>, port: u16, now: Instant) -> io::Result<Self> {
        let mut listeners = Self {
            sockets: Vec::new(),
            next: AtomicUsize::new(0),
            retry: BindBackoff::default(),
            port,
            held: BTreeSet::new(),
            told: BTreeSet::new(),
        };
        listeners.reconcile_at(addresses, port, now);
        if listeners.sockets.is_empty() && listeners.held.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "no local address could be bound",
            ));
        }
        Ok(listeners)
    }

    #[cfg(feature = "experimental-lan")]
    pub(crate) fn into_sockets(self) -> Vec<TcpListener> {
        self.sockets
    }

    pub(crate) fn reconcile(&mut self, addresses: Vec<IpAddr>, port: u16) {
        self.reconcile_at(addresses, port, Instant::now());
    }

    /// Closes listeners whose address is gone and binds new ones. Accepted
    /// connections are independent of their listener and are never touched.
    fn reconcile_at(&mut self, addresses: Vec<IpAddr>, port: u16, now: Instant) {
        let bound: Vec<IpAddr> = self
            .sockets
            .iter()
            .filter_map(|socket| socket.local_addr().ok().map(|address| address.ip()))
            .collect();
        let plan = plan(&addresses, &bound);
        self.sockets.retain(|socket| {
            socket
                .local_addr()
                .is_ok_and(|address| !plan.close.contains(&address.ip()))
        });
        self.retry.retain_desired(&addresses);
        // An address that went away, or is asked for at another port, is said again.
        if port != self.port {
            self.held.clear();
            self.told.clear();
            self.port = port;
        }
        self.held.retain(|ip| addresses.contains(ip));
        self.told.retain(|ip| addresses.contains(ip));
        for ip in plan.open {
            if !self.retry.is_ready(&ip, now) {
                continue;
            }
            match Self::bind(vec![ip], port) {
                Ok(mut bound) => {
                    self.retry.succeeded(&ip);
                    self.sockets.append(&mut bound.sockets);
                    self.held.remove(&ip);
                    self.told.remove(&ip);
                }
                Err(error) => {
                    self.retry.failed(&ip, now);
                    if is_held(&error) {
                        self.held.insert(ip);
                    } else {
                        self.held.remove(&ip);
                        self.told.remove(&ip);
                    }
                }
            }
        }
    }

    /// The addresses another socket holds that were not said yet, each at the port asked
    /// for. One is said again only after it was bound or went away.
    pub(crate) fn newly_held(&mut self) -> Vec<SocketAddr> {
        let new: Vec<IpAddr> = self.held.difference(&self.told).copied().collect();
        self.told.extend(&new);
        new.into_iter()
            .map(|ip| SocketAddr::new(ip, self.port))
            .collect()
    }

    pub(crate) fn preferred_addr(&self) -> io::Result<SocketAddr> {
        self.sockets
            .first()
            .ok_or_else(|| io::Error::new(io::ErrorKind::AddrNotAvailable, "no bound addresses"))?
            .local_addr()
    }
    pub(crate) fn bound_addrs(&self) -> io::Result<Vec<SocketAddr>> {
        self.sockets.iter().map(TcpListener::local_addr).collect()
    }

    pub(crate) async fn accept(&self) -> io::Result<(TcpStream, SocketAddr)> {
        poll_fn(|cx| {
            let start = self.next.load(Ordering::Relaxed);
            for offset in 0..self.sockets.len() {
                let index = (start + offset) % self.sockets.len();
                if let Poll::Ready(result) = self.sockets[index].poll_accept(cx) {
                    self.next
                        .store((index + 1) % self.sockets.len(), Ordering::Relaxed);
                    return Poll::Ready(result);
                }
            }
            Poll::Pending
        })
        .await
    }
}

/// Whether a bind failed because another socket holds the address: one of this computer's
/// own, as an address this computer does not have yet fails otherwise. Windows also says so
/// as access denied, where the socket there holds the address for itself alone; elsewhere
/// that is a policy of the system's, which holds no address.
fn is_held(error: &io::Error) -> bool {
    let kind = error.kind();
    kind == io::ErrorKind::AddrInUse || (cfg!(windows) && kind == io::ErrorKind::PermissionDenied)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::time::{timeout, Duration};

    fn loopbacks() -> Vec<IpAddr> {
        vec!["::1".parse().unwrap(), "127.0.0.1".parse().unwrap()]
    }

    /// The connections `stops_accepting` tries: fewer than a listener queues while nobody
    /// accepts them, which is 128 or more for the listeners here. Given more tries than it
    /// queues, one that is still open stops accepting as well: on a Mac a listener that was
    /// never closed came to refuse within 200 of them.
    const ATTEMPTS: usize = 60;

    /// Whether connections to `address` come to be refused, which they are once the
    /// listener there is gone. One that was closed can accept for a few milliseconds more:
    /// another test of the run starts a child process at that moment, and the child holds a
    /// copy of every descriptor of this process until the program it runs has taken its
    /// place. A listener that was never closed accepts every attempt. The attempts are
    /// counted and not timed, because Windows takes about two seconds to refuse one.
    async fn stops_accepting(address: SocketAddr) -> bool {
        for _ in 0..ATTEMPTS {
            if TcpStream::connect(address).await.is_err() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    #[tokio::test]
    async fn both_families_bind_same_ephemeral_port_and_deduplicate() {
        let mut addresses = loopbacks();
        addresses.extend(loopbacks());
        let listeners = Listeners::bind(addresses, 0).unwrap();
        let bound = listeners.bound_addrs().unwrap();
        assert_eq!(bound.len(), 2);
        assert!(bound[0].is_ipv4());
        assert!(bound[1].is_ipv6());
        assert!(socket2::SockRef::from(&listeners.sockets[1])
            .only_v6()
            .unwrap());
        assert_eq!(bound[0].port(), bound[1].port());
        assert_ne!(bound[0].port(), 0);
        assert_eq!(listeners.preferred_addr().unwrap(), bound[0]);
        for address in bound {
            let (client, accepted) = tokio::join!(TcpStream::connect(address), listeners.accept());
            assert_eq!(accepted.unwrap().0.local_addr().unwrap(), address);
            drop(client.unwrap());
        }
    }

    #[tokio::test]
    async fn partial_bind_failure_releases_every_owned_socket() {
        let occupied = TcpListener::bind("[::1]:0").await.unwrap();
        let port = occupied.local_addr().unwrap().port();
        assert!(Listeners::bind(loopbacks(), port).is_err());
        let released = SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port));
        assert!(stops_accepting(released).await);
        let rebound = TcpListener::bind(released).await.unwrap();
        assert_eq!(rebound.local_addr().unwrap().port(), port);
    }

    #[tokio::test]
    async fn repeated_cancelled_polls_keep_both_families_available_and_fair() {
        let listeners = Listeners::bind(loopbacks(), 0).unwrap();
        for _ in 0..8 {
            assert!(timeout(Duration::from_millis(1), listeners.accept())
                .await
                .is_err());
        }
        let bound = listeners.bound_addrs().unwrap();
        let mut clients = Vec::new();
        for _ in 0..8 {
            for address in &bound {
                clients.push(TcpStream::connect(address).await.unwrap());
            }
        }
        for index in 0..16 {
            let accepted = timeout(Duration::from_secs(1), listeners.accept())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(accepted.0.local_addr().unwrap(), bound[index % 2]);
        }
        drop(clients);
    }

    /// Opens listeners on a fresh port, closes one connection per family in order, and binds
    /// the same port again at once.
    async fn rebind_after_orderly_close() -> io::Result<Listeners> {
        let listeners = Listeners::bind(loopbacks(), 0).unwrap();
        let addresses = listeners.bound_addrs().unwrap();
        let port = addresses[0].port();
        for address in addresses {
            let (client, accepted) = tokio::join!(TcpStream::connect(address), listeners.accept());
            let mut client = client.unwrap();
            let mut accepted = accepted.unwrap().0;
            accepted.shutdown().await.unwrap();
            assert_eq!(client.read(&mut [0]).await.unwrap(), 0);
            client.shutdown().await.unwrap();
            assert_eq!(accepted.read(&mut [0]).await.unwrap(), 0);
        }
        drop(listeners);
        Listeners::bind(loopbacks(), port)
    }

    #[tokio::test]
    async fn orderly_active_close_allows_immediate_shared_port_rebind() {
        // Other tests of the run, and other programs on this computer, bind and connect on
        // loopback at the same moment, and one of them can be handed the port in the instant
        // it is free. A port that an orderly close leaves unusable fails every attempt; a port
        // somebody else took fails only that one.
        let mut rebound = rebind_after_orderly_close().await;
        for _ in 0..4 {
            if !matches!(&rebound, Err(error) if error.kind() == io::ErrorKind::AddrInUse) {
                break;
            }
            rebound = rebind_after_orderly_close().await;
        }
        assert_eq!(rebound.unwrap().bound_addrs().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn unbindable_address_does_not_block_the_others_and_recovers_with_backoff() {
        let occupied = TcpListener::bind("[::1]:0").await.unwrap();
        let taken = occupied.local_addr().unwrap();
        let port = taken.port();
        let start = Instant::now();
        let mut listeners = Listeners::bind_available_at(loopbacks(), port, start).unwrap();
        assert_eq!(listeners.bound_addrs().unwrap().len(), 1);
        assert!(listeners.bound_addrs().unwrap()[0].is_ipv4());
        drop(occupied);
        assert!(stops_accepting(taken).await);
        listeners.reconcile_at(loopbacks(), port, start + Duration::from_millis(1));
        assert_eq!(
            listeners.bound_addrs().unwrap().len(),
            1,
            "retried inside backoff"
        );
        listeners.reconcile_at(loopbacks(), port, start + Duration::from_secs(4));
        assert_eq!(listeners.bound_addrs().unwrap().len(), 2);
    }

    /// An address that another socket holds is not listened on, and is said once: not again
    /// while it stays held, and again only after it went away and came back held. Once it is
    /// free it is bound at the next try after the backoff.
    #[tokio::test]
    async fn an_address_another_socket_holds_is_said_once_and_bound_once_it_is_free() {
        let occupied = TcpListener::bind("[::1]:0").await.unwrap();
        let taken = occupied.local_addr().unwrap();
        let port = taken.port();
        let start = Instant::now();
        let mut listeners = Listeners::bind_available_at(loopbacks(), port, start).unwrap();
        let bound = listeners.bound_addrs().unwrap();
        assert!(bound.iter().all(|address| *address != taken), "{bound:?}");
        assert_eq!(listeners.newly_held(), [taken]);
        assert!(listeners.newly_held().is_empty());
        listeners.reconcile_at(loopbacks(), port, start + Duration::from_secs(4));
        assert!(
            listeners.newly_held().is_empty(),
            "said while it stayed held"
        );

        let ipv4 = vec!["127.0.0.1".parse().unwrap()];
        listeners.reconcile_at(ipv4, port, start + Duration::from_secs(5));
        listeners.reconcile_at(loopbacks(), port, start + Duration::from_secs(6));
        assert_eq!(listeners.newly_held(), [taken], "came back held");

        drop(occupied);
        assert!(stops_accepting(taken).await);
        listeners.reconcile_at(loopbacks(), port, start + Duration::from_secs(60));
        assert_eq!(listeners.bound_addrs().unwrap().len(), 2);
        assert!(listeners.newly_held().is_empty());
    }

    /// Where every address is held the listeners are made all the same, listening on none,
    /// so that what was said stays said while they wait. An address this computer does not
    /// have, as an IPv6 address before duplicate detection lets it be bound, is no hold, and
    /// is said nothing of.
    #[tokio::test]
    async fn only_an_address_another_socket_holds_is_said() {
        let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let taken = occupied.local_addr().unwrap();
        let only = vec![taken.ip()];
        let mut held = Listeners::bind_available(only, taken.port()).unwrap();
        assert!(held.bound_addrs().unwrap().is_empty());
        assert_eq!(held.newly_held(), [taken]);

        let absent: IpAddr = "192.0.2.1".parse().unwrap();
        assert!(Listeners::bind_available(vec![absent], taken.port()).is_err());
        let mut listeners = Listeners::bind_available(loopbacks(), 0).unwrap();
        let port = listeners.bound_addrs().unwrap()[0].port();
        let mut addresses = loopbacks();
        addresses.push(absent);
        listeners.reconcile(addresses, port);
        assert_eq!(listeners.bound_addrs().unwrap().len(), 2);
        assert!(listeners.newly_held().is_empty());
    }

    #[test]
    fn nothing_bindable_is_an_error() {
        assert!(Listeners::bind_available(Vec::new(), 0).is_err());
    }

    #[tokio::test]
    async fn address_appearing_later_gets_a_listener_and_leaving_closes_it() {
        let mut listeners =
            Listeners::bind_available(vec!["127.0.0.1".parse().unwrap()], 0).unwrap();
        let port = listeners.bound_addrs().unwrap()[0].port();
        listeners.reconcile(loopbacks(), port);
        assert_eq!(listeners.bound_addrs().unwrap().len(), 2);
        listeners.reconcile(vec!["::1".parse().unwrap()], port);
        let bound = listeners.bound_addrs().unwrap();
        assert_eq!(bound.len(), 1);
        assert!(bound[0].is_ipv6());
        listeners.reconcile(Vec::new(), port);
        assert!(listeners.bound_addrs().unwrap().is_empty());
        let closed = SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port));
        assert!(stops_accepting(closed).await);
    }

    #[tokio::test]
    async fn established_connection_survives_its_listener_address_going_away() {
        let mut listeners = Listeners::bind(loopbacks(), 0).unwrap();
        let bound = listeners.bound_addrs().unwrap();
        let port = bound[0].port();
        let (client, accepted) = tokio::join!(TcpStream::connect(bound[0]), listeners.accept());
        let (mut client, mut accepted) = (client.unwrap(), accepted.unwrap().0);
        listeners.reconcile(vec!["::1".parse().unwrap()], port);
        assert!(stops_accepting(bound[0]).await);
        client.write_all(b"x").await.unwrap();
        let mut byte = [0];
        accepted.read_exact(&mut byte).await.unwrap();
        assert_eq!(&byte, b"x");
        accepted.write_all(b"y").await.unwrap();
        client.read_exact(&mut byte).await.unwrap();
        assert_eq!(&byte, b"y");
    }
}
