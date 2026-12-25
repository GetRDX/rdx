//! The host's outbound connections: TCP + TLS + WebSocket (`ws`/`wss`), and (with feature
//! `webtransport-client`) direct QUIC/WebTransport datagram lanes. A `wss` or `https` address is
//! never dialled without TLS, checked against the operating system's trust store (or a pinned
//! self-signed certificate hash on a local rig).

#[cfg(feature = "webtransport-client")]
mod quic_lane;

#[cfg(feature = "webtransport")]
pub(crate) use quic_lane::FixedWindow;
#[cfg(feature = "webtransport-client")]
pub(crate) use quic_lane::{connect_quic_lane, QuicLane};

use std::{
    io,
    net::SocketAddr,
    pin::Pin,
    sync::{Arc, OnceLock},
    task::{Context, Poll},
};

use rdx_guest::MAX_MESSAGE;

use crate::{
    lane::{LaneProof, LANE_HEADER, PROOF_HEADER},
    relay_claim::RelayClaim,
    route::{RouteTicket, ROUTE_HEADER, ROUTE_TICKET_HEADER},
    Ticket,
};
use rustls::{pki_types::ServerName, ClientConfig};
use rustls_platform_verifier::BuilderVerifierExt;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{lookup_host, TcpSocket, TcpStream},
};
use tokio_rustls::{client::TlsStream, TlsConnector};
use tokio_tungstenite::{
    client_async_with_config,
    tungstenite::{
        client::IntoClientRequest, handshake::client::Request, protocol::WebSocketConfig,
    },
    WebSocketStream,
};

pub(crate) type Socket = WebSocketStream<Wire>;

/// Why a dial did not reach the splice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialFault {
    Address,
    Connect,
    Tls,
    Upgrade,
    Timeout,
}

pub enum Wire {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

/// One Noise message is the most either side sends in a WebSocket message.
pub(crate) fn limits() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE))
}

/// Where a splice address dials: the WebSocket request, whether it is `wss`, and the host and
/// port. `mint` makes one for every link before it is offered, so an address no request can be
/// made for is refused there and never dialled.
pub(crate) struct Target {
    request: Request,
    secure: bool,
    host: String,
    port: u16,
}

/// Whether `host` (with any IPv6 brackets stripped) names the local loopback interface.
pub(crate) fn is_loopback_host(host: &str) -> bool {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if bare.eq_ignore_ascii_case("localhost") {
        return true;
    }
    bare.parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

/// Whether `ip` is a loopback, unspecified, private, RFC 6598 shared/Tailscale CGNAT,
/// link-local, ULA, multicast, or broadcast address (including IPv4-mapped IPv6 forms).
pub(crate) fn is_non_public_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => is_non_public_ipv4(v4),
        std::net::IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_non_public_ipv4(mapped);
            }
            let first = v6.segments()[0];
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (first & 0xfe00) == 0xfc00
                || (first & 0xffc0) == 0xfe80
        }
    }
}

fn is_non_public_ipv4(v4: std::net::Ipv4Addr) -> bool {
    let [a, b, _, _] = v4.octets();
    v4.is_loopback()
        || a == 0
        || v4.is_private()
        || (a == 100 && (b & 0xc0) == 64)
        || v4.is_link_local()
        || v4.is_multicast()
        || v4.is_broadcast()
}

impl Target {
    pub(crate) fn parse(url: &str) -> Result<Self, DialFault> {
        let request = url.into_client_request().map_err(|_| DialFault::Address)?;
        let uri = request.uri();
        let secure = match uri.scheme_str() {
            Some("wss") => true,
            Some("ws") => false,
            _ => return Err(DialFault::Address),
        };
        let host = uri
            .host()
            .map(|host| {
                host.trim_start_matches('[')
                    .trim_end_matches(']')
                    .to_string()
            })
            .filter(|host| !host.is_empty())
            .ok_or(DialFault::Address)?;
        if secure {
            ServerName::try_from(host.clone()).map_err(|_| DialFault::Address)?;
        } else if !is_loopback_host(&host) {
            return Err(DialFault::Address);
        }
        let port = uri.port_u16().unwrap_or(if secure { 443 } else { 80 });
        Ok(Self {
            request,
            secure,
            host,
            port,
        })
    }
}

/// A guest link's seat at its own splice: its claim, its ticket for a plan bundle's link, exactly
/// one `x-rdx-lane: 1`, which says the host reads the relay's text messages on its seat and can
/// take a datagram lane (§10.1 of `docs/superpowers/specs/2026-11-18-guest-datagram-lane-design.md`),
/// and exactly one `x-rdx-route: 1`, which says it reads handouts and can open a second seat
/// (§8.1 of `docs/superpowers/specs/2026-11-23-guest-route-handout-design.md`). A Web Connect
/// seat never carries either: it dials with [`connect_with`] and headers of its own.
pub(crate) async fn connect(
    url: &str,
    ticket: Option<&Ticket>,
    relay_claim: &RelayClaim,
) -> Result<Socket, DialFault> {
    let claim = relay_claim.text();
    let mut headers = seat_headers(&claim, ticket);
    headers.push((ROUTE_HEADER, "1"));
    connect_with(url, &headers).await
}

/// A guest link's seat at the direct machine a handout named (route spec §8.3): a fresh claim,
/// the host's route ticket, the link's ticket for a plan bundle's link and `x-rdx-lane: 1`, and no
/// `x-rdx-route`, since no handout comes on it. On `wss://`, resolved addresses are filtered to
/// public IPs only so DNS names cannot bypass the handout SSRF guard.
pub(crate) async fn connect_direct(
    url: &str,
    ticket: Option<&Ticket>,
    relay_claim: &RelayClaim,
    route_ticket: &RouteTicket,
) -> Result<Socket, DialFault> {
    let claim = relay_claim.text();
    let route_ticket = route_ticket.text();
    let mut headers = seat_headers(&claim, ticket);
    headers.push((ROUTE_TICKET_HEADER, route_ticket.as_str()));
    connect_handout_with(url, &headers).await
}

/// What every seat of a guest link says: its claim, `x-rdx-lane: 1`, and its ticket if it has one.
fn seat_headers<'a>(claim: &'a str, ticket: Option<&'a Ticket>) -> Vec<(&'static str, &'a str)> {
    let mut headers = vec![("x-rdx-relay-claim", claim), (LANE_HEADER, "1")];
    if let Some(ticket) = ticket {
        headers.push(("x-rdx-ticket", ticket.as_str()));
    }
    headers
}

/// A guest link's datagram lane (`/g/<id>?side=lane`, §10.3): exactly one header, its proof.
pub(crate) async fn connect_lane(url: &str, proof: &LaneProof) -> Result<Socket, DialFault> {
    let proof = proof.text();
    connect_with(url, &[(PROOF_HEADER, proof.as_str())]).await
}

/// Bounds unsent bytes in the kernel TCP send buffer so backpressure reaches the application
/// promptly instead of piling frames up in kernel space.
#[cfg(target_os = "linux")]
const TCP_NOTSENT_LOWAT_BYTES: u32 = 32 * 1024;

#[cfg(unix)]
type TcpSocketHook = Arc<dyn Fn(std::os::fd::RawFd) + Send + Sync>;

#[cfg(unix)]
static TCP_SOCKET_HOOK: OnceLock<TcpSocketHook> = OnceLock::new();

/// Installs a process-wide safe hook invoked with each newly connected outbound TCP stream's raw
/// file descriptor inside [`tune_tcp`] (used by macOS `rdx-host` to apply `TCP_NOTSENT_LOWAT`
/// while `rdx-guest-link` keeps `#![forbid(unsafe_code)]`).
#[cfg(unix)]
pub(crate) fn install_tcp_socket_hook(hook: TcpSocketHook) {
    let _ = TCP_SOCKET_HOOK.set(hook);
}

/// Applies low-latency TCP options to `stream`: `TCP_NODELAY`, `TCP_NOTSENT_LOWAT` on Linux
/// (via `socket2`, ignoring kernels that reject it), and any installed platform socket hook on
/// Unix (e.g., macOS `TCP_NOTSENT_LOWAT`). Returns the `TCP_NODELAY` result.
pub(crate) fn tune_tcp(stream: &TcpStream) -> io::Result<()> {
    stream.set_nodelay(true)?;
    #[cfg(target_os = "linux")]
    {
        let _ = socket2::SockRef::from(stream).set_tcp_notsent_lowat(TCP_NOTSENT_LOWAT_BYTES);
    }
    #[cfg(unix)]
    if let Some(hook) = TCP_SOCKET_HOOK.get() {
        use std::os::fd::AsRawFd;
        hook(stream.as_raw_fd());
    }
    Ok(())
}

/// Bounded kernel send buffer for interactive stream sockets: 512 KiB avoids BDP-capping
/// 100–140 ms WAN TCP legs at 15–21 Mbit/s while `Pace` and `TCP_NOTSENT_LOWAT` bound queue depth.
const SEND_BUF_BYTES: u32 = 512 * 1024;

async fn connect_tcp(host: &str, port: u16, require_public: bool) -> io::Result<TcpStream> {
    let addrs = lookup_host((host, port)).await?;
    let mut last_err = None;
    for addr in addrs {
        if require_public && is_non_public_ip(addr.ip()) {
            continue;
        }
        let socket = match addr {
            SocketAddr::V4(_) => TcpSocket::new_v4(),
            SocketAddr::V6(_) => TcpSocket::new_v6(),
        };
        let socket = match socket {
            Ok(socket) => socket,
            Err(err) => {
                last_err = Some(err);
                continue;
            }
        };
        let _ = socket.set_keepalive(true);
        let _ = socket.set_send_buffer_size(SEND_BUF_BYTES);
        match socket.connect(addr).await {
            Ok(tcp) => {
                let _ = tune_tcp(&tcp);
                return Ok(tcp);
            }
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no addresses")))
}

/// Dials `url` with each of `headers`, as given.
pub(crate) async fn connect_with(
    url: &str,
    headers: &[(&'static str, &str)],
) -> Result<Socket, DialFault> {
    connect_with_policy(url, headers, false).await
}

/// Dials a relay-supplied handout `url` with `headers`. On `wss://`, skips every resolved
/// non-public IP (`is_non_public_ip`) so DNS names cannot bypass the handout SSRF guard.
pub(crate) async fn connect_handout_with(
    url: &str,
    headers: &[(&'static str, &str)],
) -> Result<Socket, DialFault> {
    connect_with_policy(url, headers, true).await
}

async fn connect_with_policy(
    url: &str,
    headers: &[(&'static str, &str)],
    public_only_when_secure: bool,
) -> Result<Socket, DialFault> {
    let Target {
        mut request,
        secure,
        host,
        port,
    } = Target::parse(url)?;
    for (name, value) in headers {
        let value = value.parse().map_err(|_| DialFault::Address)?;
        request.headers_mut().insert(*name, value);
    }
    let require_public = secure && public_only_when_secure;
    let tcp = connect_tcp(&host, port, require_public)
        .await
        .map_err(|_| DialFault::Connect)?;
    let wire = if secure {
        let name = ServerName::try_from(host).map_err(|_| DialFault::Address)?;
        let connector = TlsConnector::from(client_config()?);
        let stream = connector
            .connect(name, tcp)
            .await
            .map_err(|_| DialFault::Tls)?;
        Wire::Tls(Box::new(stream))
    } else {
        Wire::Plain(tcp)
    };
    let (socket, _) = client_async_with_config(request, wire, Some(limits()))
        .await
        .map_err(|_| DialFault::Upgrade)?;
    Ok(socket)
}

/// Built once, with the `ring` provider the workspace uses, TLS 1.3 only and the platform's
/// verifier. A configuration that cannot be built refuses every `wss` dial.
pub(crate) fn client_config() -> Result<Arc<ClientConfig>, DialFault> {
    static CONFIG: OnceLock<Option<Arc<ClientConfig>>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            ClientConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&rustls::version::TLS13])
                .ok()?
                .with_platform_verifier()
                .ok()
                .map(|builder| Arc::new(builder.with_no_client_auth()))
        })
        .clone()
        .ok_or(DialFault::Tls)
}

impl AsyncRead for Wire {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Wire {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_flush(cx),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_shutdown(cx),
        }
    }
}

/// The HTTP client billing is reached with: the TLS configuration a `wss` dial uses, its `ring`
/// provider and the platform's verifier, no redirects and no proxy, and limits on connecting
/// and on the whole request.
#[cfg(any(feature = "meter", feature = "billing"))]
pub(crate) fn billing_client(
    connect: std::time::Duration,
    total: std::time::Duration,
) -> Result<reqwest::Client, DialFault> {
    let tls = ClientConfig::clone(&*client_config()?);
    reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .connect_timeout(connect)
        .timeout(total)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .map_err(|_| DialFault::Tls)
}

/// A response's body, or `None` once it passes `limit` bytes or fails.
#[cfg(any(feature = "meter", feature = "billing"))]
pub(crate) async fn bounded_body(mut response: reqwest::Response, limit: usize) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if body.len() + chunk.len() > limit {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    Some(body)
}

#[cfg(test)]
mod tests {
    use std::{
        net::{IpAddr, Ipv4Addr},
        time::Duration,
    };

    use super::*;

    const LIMIT: Duration = Duration::from_secs(15);

    /// Handshakes with `server` as `name` and returns the rustls error it was refused with.
    async fn refusal(server: Ipv4Addr, name: Ipv4Addr) -> rustls::Error {
        let tcp = TcpStream::connect((server, 443)).await.expect("tcp");
        let connector = TlsConnector::from(client_config().expect("config"));
        let name = ServerName::IpAddress(IpAddr::V4(name).into());
        let error = tokio::time::timeout(LIMIT, connector.connect(name, tcp))
            .await
            .expect("no timeout")
            .expect_err("the handshake was refused");
        *error
            .into_inner()
            .expect("a wrapped error")
            .downcast::<rustls::Error>()
            .expect("a rustls error")
    }

    #[test]
    fn target_parse_rejects_non_loopback_ws_and_allows_loopback_or_wss() {
        assert!(Target::parse("ws://127.0.0.1:8080/g/abc").is_ok());
        assert!(Target::parse("ws://[::1]:8080/g/abc").is_ok());
        assert!(Target::parse("ws://localhost:8080/g/abc").is_ok());
        assert!(Target::parse("wss://relay.example.test/g/abc").is_ok());
        let cgnat_ws = format!("ws://{}:8080/g/abc", Ipv4Addr::new(100, 64, 0, 1));
        for forbidden in [
            "ws://relay.example.test/g/abc",
            "ws://192.0.2.1:8080/g/abc",
            cgnat_ws.as_str(),
            "ws://[2001:db8::1]:8080/g/abc",
        ] {
            assert_eq!(
                Target::parse(forbidden).err(),
                Some(DialFault::Address),
                "expected refusal for {forbidden}"
            );
        }
    }

    #[test]
    fn non_public_ip_filters_private_loopback_tailscale_link_local_and_mapped() {
        use std::net::Ipv6Addr;
        let blocked: [IpAddr; 19] = [
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
            IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1)),
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)),
            IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)),
            IpAddr::V4(Ipv4Addr::new(100, 127, 255, 254)),
            IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
            IpAddr::V4(Ipv4Addr::new(224, 0, 0, 1)),
            IpAddr::V4(Ipv4Addr::BROADCAST),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::UNSPECIFIED),
            IpAddr::V6(Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, 1)),
            IpAddr::V6(Ipv6Addr::new(0xfd12, 0x3456, 0, 0, 0, 0, 0, 1)),
            IpAddr::V6(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1)),
            IpAddr::V6(Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1)),
            IpAddr::V6(Ipv4Addr::LOCALHOST.to_ipv6_mapped()),
            IpAddr::V6(Ipv4Addr::new(100, 64, 0, 1).to_ipv6_mapped()),
            IpAddr::V6(Ipv4Addr::new(169, 254, 169, 254).to_ipv6_mapped()),
        ];
        for ip in blocked {
            assert!(is_non_public_ip(ip), "expected non-public: {ip}");
        }
        for allowed in ["192.0.2.1", "198.51.100.2", "2001:db8::1"] {
            let ip: IpAddr = allowed.parse().unwrap();
            assert!(!is_non_public_ip(ip), "expected public: {allowed}");
        }
    }

    #[tokio::test]
    async fn connect_tcp_with_require_public_refuses_loopback_and_localhost() {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind loopback");
        let port = listener.local_addr().expect("local addr").port();

        assert!(connect_tcp("127.0.0.1", port, true).await.is_err());
        assert!(connect_tcp("localhost", port, true).await.is_err());
        assert!(connect_tcp("127.0.0.1", port, false).await.is_ok());
    }

    #[tokio::test]
    #[ignore = "dials 1.1.1.1 and 8.8.8.8 over the internet: the IP-certificate probe of the guest-route handout spec §14, run by hand on each host OS"]
    async fn a_wss_dial_takes_an_ip_address_certificate_and_checks_the_address() {
        // `Upgrade` is the only way past TLS here: the servers are not splices and refuse the
        // WebSocket upgrade, so `Tls` would mean the platform verifier refused the certificate.
        for ip in ["1.1.1.1", "8.8.8.8"] {
            let dial = tokio::time::timeout(
                LIMIT,
                connect_with(&format!("wss://{ip}/g/probe?side=host"), &[]),
            )
            .await
            .expect("no timeout");
            let fault = dial.err();
            eprintln!("ip-cert {ip} dial: {fault:?} (TLS verified when Upgrade)");
            assert_eq!(fault, Some(DialFault::Upgrade));
        }

        // Each certificate names only its own address, so the other's name must be refused for
        // the certificate and not for a reset or a timeout.
        let (one, eight) = (Ipv4Addr::new(1, 1, 1, 1), Ipv4Addr::new(8, 8, 8, 8));
        for (server, name) in [(eight, one), (one, eight)] {
            let error = refusal(server, name).await;
            eprintln!("ip-cert {server} as {name}: {error:?}");
            assert!(matches!(error, rustls::Error::InvalidCertificate(_)));
        }
    }
}
