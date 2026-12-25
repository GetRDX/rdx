//! A UDP proxy for real-socket runs (§16.4): datagrams sent to `address()` go to the upstream through one impaired
//! link, and the upstream's replies go back to the latest client through another.

use std::io;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock};
use std::thread::JoinHandle;
use std::time::Duration;

use super::link::{Impairment, Link, LinkStats};
use crate::time::now_us;

/// How long a proxy thread blocks before it re-checks the stop flag.
const POLL: Duration = Duration::from_millis(20);
const BUFFER: usize = 2048;

struct State {
    to_upstream: Link,
    to_client: Link,
    upstream: Option<SocketAddr>,
    client: Option<SocketAddr>,
}

struct Shared {
    state: Mutex<State>,
    due: Condvar,
    stop: AtomicBool,
    client_socket: UdpSocket,
    /// None while `rebind_upstream` replaces it.
    upstream_socket: RwLock<Option<Arc<UdpSocket>>>,
    bind: IpAddr,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn upstream_socket(&self) -> Option<Arc<UdpSocket>> {
        self.upstream_socket
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

fn upstream_socket(bind: IpAddr) -> io::Result<UdpSocket> {
    let socket = UdpSocket::bind((bind, 0))?;
    socket.set_read_timeout(Some(POLL))?;
    Ok(socket)
}

pub struct UdpProxy {
    shared: Arc<Shared>,
    address: SocketAddr,
    threads: Vec<JoinHandle<()>>,
}

impl UdpProxy {
    /// Listens on (`bind`, ephemeral port). Nothing is forwarded until `set_upstream`.
    pub fn start(
        bind: IpAddr,
        to_upstream: Impairment,
        to_client: Impairment,
        seed: u64,
    ) -> io::Result<Self> {
        let client_socket = UdpSocket::bind((bind, 0))?;
        let upstream_socket = upstream_socket(bind)?;
        client_socket.set_read_timeout(Some(POLL))?;
        let address = client_socket.local_addr()?;
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                to_upstream: Link::new(to_upstream, seed),
                to_client: Link::new(to_client, seed ^ 0x9e37_79b9_7f4a_7c15),
                upstream: None,
                client: None,
            }),
            due: Condvar::new(),
            stop: AtomicBool::new(false),
            client_socket,
            upstream_socket: RwLock::new(Some(Arc::new(upstream_socket))),
            bind,
        });
        let spawn = |name: &str, body: fn(&Shared)| {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name(name.into())
                .spawn(move || body(&shared))
        };
        let threads = vec![
            spawn("rdx-dm-proxy-client", receive_from_client)?,
            spawn("rdx-dm-proxy-upstream", receive_from_upstream)?,
            spawn("rdx-dm-proxy-deliver", deliver)?,
        ];
        Ok(Self {
            shared,
            address,
            threads,
        })
    }

    /// Where clients send.
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    pub fn set_upstream(&self, upstream: SocketAddr) {
        self.shared.lock().upstream = Some(upstream);
    }

    /// A rebinding between the proxy and the upstream (§6.3): closes the socket the upstream knows, waits until no
    /// proxy thread holds it, then sends on a new one from a new port, which it returns. The upstream sees a new
    /// source, and its datagrams to the old one meet a closed port.
    pub fn rebind_upstream(&self) -> io::Result<SocketAddr> {
        let old = self
            .shared
            .upstream_socket
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(old) = old {
            while Arc::strong_count(&old) > 1 {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        let socket = upstream_socket(self.shared.bind)?;
        let address = socket.local_addr()?;
        *self
            .shared
            .upstream_socket
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::new(socket));
        Ok(address)
    }

    /// (client → upstream, upstream → client).
    pub fn stats(&self) -> (LinkStats, LinkStats) {
        let state = self.shared.lock();
        (state.to_upstream.stats, state.to_client.stats)
    }
}

impl Drop for UdpProxy {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        self.shared.due.notify_all();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

fn is_timeout(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
    )
}

fn receive_from_client(shared: &Shared) {
    let mut buffer = [0u8; BUFFER];
    while !shared.stop.load(Ordering::Acquire) {
        match shared.client_socket.recv_from(&mut buffer) {
            Ok((length, source)) => {
                let mut state = shared.lock();
                state.client = Some(source);
                if let Some(upstream) = state.upstream {
                    let bytes = buffer[..length].to_vec();
                    state.to_upstream.send(now_us(), source, upstream, bytes);
                    shared.due.notify_all();
                }
            }
            Err(error) if is_timeout(&error) => {}
            // ICMP-induced resets from a client that went away; keep serving.
            Err(_) => std::thread::sleep(POLL),
        }
    }
}

fn receive_from_upstream(shared: &Shared) {
    let mut buffer = [0u8; BUFFER];
    while !shared.stop.load(Ordering::Acquire) {
        let Some(socket) = shared.upstream_socket() else {
            std::thread::sleep(Duration::from_millis(1));
            continue;
        };
        match socket.recv_from(&mut buffer) {
            Ok((length, source)) => {
                let mut state = shared.lock();
                if state.upstream != Some(source) {
                    continue;
                }
                if let Some(client) = state.client {
                    let bytes = buffer[..length].to_vec();
                    state.to_client.send(now_us(), source, client, bytes);
                    shared.due.notify_all();
                }
            }
            Err(error) if is_timeout(&error) => {}
            Err(_) => std::thread::sleep(POLL),
        }
    }
}

fn deliver(shared: &Shared) {
    let mut state = shared.lock();
    while !shared.stop.load(Ordering::Acquire) {
        let now = now_us();
        let upward = state.to_upstream.deliver(now);
        let downward = state.to_client.deliver(now);
        if !upward.is_empty() || !downward.is_empty() {
            drop(state);
            if let Some(socket) = shared.upstream_socket() {
                for (_, destination, bytes) in upward {
                    let _ = socket.send_to(&bytes, destination);
                }
            }
            for (_, destination, bytes) in downward {
                let _ = shared.client_socket.send_to(&bytes, destination);
            }
            // Datagrams that arrived while sending notified nobody: look again before waiting.
            state = shared.lock();
            continue;
        }
        // Decided under the lock the receive threads notify under, so no arrival is missed.
        let next = [
            state.to_upstream.next_delivery(),
            state.to_client.next_delivery(),
        ]
        .into_iter()
        .flatten()
        .min();
        let wait = next.map_or(POLL, |at| {
            Duration::from_micros((at - now).clamp(0, POLL.as_micros() as i64) as u64)
        });
        if !wait.is_zero() {
            state = shared
                .due
                .wait_timeout(state, wait)
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn loopback() -> IpAddr {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    }

    fn echo_server() -> (UdpSocket, SocketAddr) {
        let server = UdpSocket::bind((loopback(), 0)).expect("server");
        server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("timeout");
        let address = server.local_addr().expect("address");
        (server, address)
    }

    #[test]
    fn forwards_both_ways_and_drops_what_the_profile_drops() {
        let (server, upstream) = echo_server();
        let proxy = UdpProxy::start(loopback(), Impairment::clean(), Impairment::clean(), 7)
            .expect("proxy");
        proxy.set_upstream(upstream);
        let client = UdpSocket::bind((loopback(), 0)).expect("client");
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("timeout");
        client.connect(proxy.address()).expect("connect");
        let mut buffer = [0u8; 64];
        for round in 0..20u8 {
            client.send(&[round; 40]).expect("send");
            let (length, from) = server.recv_from(&mut buffer).expect("upstream receives");
            assert_eq!(&buffer[..length], &[round; 40]);
            server.send_to(&[round; 12], from).expect("reply");
            let length = client.recv(&mut buffer).expect("client receives the reply");
            assert_eq!(&buffer[..length], &[round; 12]);
        }
        assert_eq!(proxy.stats().0.delivered, 20);
        assert_eq!(proxy.stats().1.delivered, 20);
        drop(proxy);

        let proxy = UdpProxy::start(
            loopback(),
            Impairment {
                ceiling: Some(100),
                ..Impairment::clean()
            },
            Impairment::clean(),
            7,
        )
        .expect("proxy");
        proxy.set_upstream(upstream);
        client.connect(proxy.address()).expect("connect");
        client.send(&[1; 200]).expect("send");
        client.send(&[2; 50]).expect("send");
        let length = server.recv(&mut buffer).expect("the small datagram passes");
        assert_eq!(&buffer[..length], &[2; 50]);
        assert_eq!(proxy.stats().0.dropped, 1);
    }
}
