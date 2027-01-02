//! The host's direct QUIC/WebTransport datagram lane client (feature `webtransport-client`):
//! connects to the splice's `/h/<token>` endpoint at a fixed 1200-byte MTU with `FixedWindow`
//! congestion control, avoiding TCP head-of-line blocking on the host -> splice leg.

use std::{
    any::Any,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, OnceLock,
    },
    time::{Duration, Instant as StdInstant},
};

use futures_util::future::select_ok;
use quinn::{
    congestion::{Controller, ControllerFactory},
    crypto::rustls::QuicClientConfig,
};
use rustls::{
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::CryptoProvider,
    pki_types::{CertificateDer, ServerName, UnixTime},
    ClientConfig, DigitallySignedStruct, SignatureScheme,
};
use rustls_platform_verifier::BuilderVerifierExt;
use tokio::{net::lookup_host, time::timeout};
use web_transport_quinn::Session;

use super::DialFault;
use crate::lane::HostCarrierOffer;

/// The MTU quinn starts at and never goes below.
const MTU: u16 = 1200;
/// quinn's buffer of datagrams not yet sent (128 KiB); past it the oldest is dropped for a new one
/// so congested QUIC links cannot accumulate multi-frame stale bursts.
pub(crate) const SEND_BUFFER: usize = 128 * 1024;
/// quinn's buffer of received datagrams before the lane task reads them.
const RECEIVE_BUFFER: usize = 128 * 1024;
/// The fixed congestion window: a quarter second of RELAY_CEILING, max(262,144, ⌈ceiling ÷ 32⌉).
const WINDOW: u64 = 6_250_000;
/// Keeps an idle QUIC lane open while the stream carries the session.
const KEEP_ALIVE: Duration = Duration::from_secs(5);
/// Short connect budget for QUIC so UDP-blocked hosts fall back to TCP/WS quickly.
pub(crate) const QUIC_CONNECT_TIMEOUT: Duration = Duration::from_millis(1500);
/// Maximum resolved addresses raced concurrently during QUIC handshake.
const MAX_ADDRS: usize = 4;

/// Closes its `quinn::Endpoint` immediately if dropped before ownership moves to [`QuicLane`]
/// (on race loss in `select_ok`, error, timeout, or task abort).
struct EndpointGuard(Option<quinn::Endpoint>);

impl EndpointGuard {
    fn into_inner(mut self) -> quinn::Endpoint {
        self.0.take().expect("endpoint still held")
    }
}

impl Drop for EndpointGuard {
    fn drop(&mut self) {
        if let Some(endpoint) = self.0.take() {
            endpoint.close(0u32.into(), b"");
        }
    }
}

/// An attached host QUIC/WebTransport datagram lane. Dropping it closes both the WebTransport
/// session and the local UDP endpoint immediately.
pub(crate) struct QuicLane {
    endpoint: quinn::Endpoint,
    session: Session,
    send_drops: AtomicU64,
}

impl QuicLane {
    pub(crate) fn session(&self) -> &Session {
        &self.session
    }

    pub(crate) fn record_send_drop(&self) -> u64 {
        self.send_drops.fetch_add(1, Ordering::Relaxed) + 1
    }
}

impl Drop for QuicLane {
    fn drop(&mut self) {
        self.session.close(0, b"");
        self.endpoint.close(0u32.into(), b"");
    }
}

/// Dials the host QUIC/WebTransport lane at `offer.url/offer.token` within
/// [`QUIC_CONNECT_TIMEOUT`]. `allow_cert_pinning` must be `true` only when the configured splice
/// relay targets loopback; otherwise `offer.cert_sha256` and non-public resolved IPs are refused.
pub(crate) async fn connect_quic_lane(
    offer: &HostCarrierOffer,
    allow_cert_pinning: bool,
) -> Result<QuicLane, DialFault> {
    timeout(
        QUIC_CONNECT_TIMEOUT,
        connect_inner(offer, allow_cert_pinning),
    )
    .await
    .map_err(|_| DialFault::Timeout)?
}

fn is_loopback_url_host(host: &url::Host<&str>) -> bool {
    match host {
        url::Host::Domain(domain) => domain.eq_ignore_ascii_case("localhost"),
        url::Host::Ipv4(ip) => ip.is_loopback(),
        url::Host::Ipv6(ip) => ip.is_loopback(),
    }
}

async fn connect_inner(
    offer: &HostCarrierOffer,
    allow_cert_pinning: bool,
) -> Result<QuicLane, DialFault> {
    let full_url = format!("{}/{}", offer.url, offer.token.text());
    let parsed = url::Url::parse(&full_url).map_err(|_| DialFault::Address)?;
    if parsed.scheme() != "https" {
        return Err(DialFault::Address);
    }
    let host = parsed.host().ok_or(DialFault::Address)?;
    if offer.cert_sha256.is_some() && !(allow_cert_pinning && is_loopback_url_host(&host)) {
        return Err(DialFault::Tls);
    }
    let server_name = match host {
        url::Host::Domain(domain) => domain.to_owned(),
        url::Host::Ipv4(ip) => ip.to_string(),
        url::Host::Ipv6(ip) => ip.to_string(),
    };
    let port = match parsed.port() {
        Some(0) => return Err(DialFault::Address),
        Some(port) => port,
        None => 443,
    };
    let config = quic_client_config(offer.cert_sha256)?;

    let mut addrs = Vec::with_capacity(MAX_ADDRS);
    let resolved = lookup_host((server_name.as_str(), port))
        .await
        .map_err(|_| DialFault::Connect)?;
    for addr in resolved {
        if offer.cert_sha256.is_some() && !addr.ip().is_loopback() {
            continue;
        }
        if !allow_cert_pinning && super::is_non_public_ip(addr.ip()) {
            continue;
        }
        if !addrs.contains(&addr) {
            addrs.push(addr);
            if addrs.len() >= MAX_ADDRS {
                break;
            }
        }
    }
    if addrs.is_empty() {
        return Err(DialFault::Connect);
    }

    // Race only the QUIC handshakes across resolved addresses (e.g. IPv6 + IPv4 for `localhost`)
    // so an unreachable family never stalls the reachable one, and only the winning connection
    // sends the HTTP/3 CONNECT that spends the single-use attach token.
    let attempts: Vec<_> = addrs
        .into_iter()
        .map(|addr| {
            let config = config.clone();
            let server_name = server_name.clone();
            Box::pin(async move { handshake_one(addr, config, &server_name).await })
        })
        .collect();
    let ((endpoint, connection), _rest) = select_ok(attempts).await?;

    let session = Session::connect(connection, parsed)
        .await
        .map_err(|_| DialFault::Upgrade)?;
    Ok(QuicLane {
        endpoint: endpoint.into_inner(),
        session,
        send_drops: AtomicU64::new(0),
    })
}

async fn handshake_one(
    addr: SocketAddr,
    config: quinn::ClientConfig,
    server_name: &str,
) -> Result<(EndpointGuard, quinn::Connection), DialFault> {
    let endpoint = EndpointGuard(Some(endpoint_for(addr)?));
    let connecting = endpoint
        .0
        .as_ref()
        .expect("endpoint just created")
        .connect_with(config, addr, server_name)
        .map_err(|_| DialFault::Connect)?;
    let connection = connecting.await.map_err(|_| DialFault::Tls)?;
    Ok((endpoint, connection))
}

fn endpoint_for(addr: SocketAddr) -> Result<quinn::Endpoint, DialFault> {
    const UDP_SOCKET_BUFFER_BYTES: usize = 2 * 1024 * 1024;
    let bind: SocketAddr = match addr {
        SocketAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        SocketAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
    };
    let mut config = quinn::EndpointConfig::default();
    config
        .max_udp_payload_size(MTU)
        .map_err(|_| DialFault::Connect)?;
    let socket = std::net::UdpSocket::bind(bind).map_err(|_| DialFault::Connect)?;
    let sock = socket2::SockRef::from(&socket);
    let _ = sock.set_send_buffer_size(UDP_SOCKET_BUFFER_BYTES);
    let _ = sock.set_recv_buffer_size(UDP_SOCKET_BUFFER_BYTES);
    quinn::Endpoint::new(config, None, socket, Arc::new(quinn::TokioRuntime))
        .map_err(|_| DialFault::Connect)
}

fn quic_client_config(cert_sha256: Option<[u8; 32]>) -> Result<quinn::ClientConfig, DialFault> {
    let crypto = match cert_sha256 {
        None => platform_crypto()?,
        Some(hash) => pinned_crypto(hash)?,
    };
    let mut config = quinn::ClientConfig::new(crypto);
    config.transport_config(Arc::new(transport()));
    Ok(config)
}

fn platform_crypto() -> Result<Arc<QuicClientConfig>, DialFault> {
    static CRYPTO: OnceLock<Option<Arc<QuicClientConfig>>> = OnceLock::new();
    CRYPTO
        .get_or_init(|| {
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let mut tls = ClientConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&rustls::version::TLS13])
                .ok()?
                .with_platform_verifier()
                .ok()?
                .with_no_client_auth();
            tls.alpn_protocols = vec![web_transport_quinn::ALPN.as_bytes().to_vec()];
            QuicClientConfig::try_from(tls).ok().map(Arc::new)
        })
        .clone()
        .ok_or(DialFault::Tls)
}

fn pinned_crypto(cert_sha256: [u8; 32]) -> Result<Arc<QuicClientConfig>, DialFault> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let pinned = Arc::new(Pinned {
        cert_sha256,
        provider: Arc::clone(&provider),
    });
    let mut tls = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|_| DialFault::Tls)?
        .dangerous()
        .with_custom_certificate_verifier(pinned)
        .with_no_client_auth();
    tls.alpn_protocols = vec![web_transport_quinn::ALPN.as_bytes().to_vec()];
    QuicClientConfig::try_from(tls)
        .map(Arc::new)
        .map_err(|_| DialFault::Tls)
}

fn transport() -> quinn::TransportConfig {
    let mut transport = quinn::TransportConfig::default();
    transport
        .initial_mtu(MTU)
        .min_mtu(MTU)
        .mtu_discovery_config(None)
        .congestion_controller_factory(Arc::new(FixedWindow))
        .datagram_send_buffer_size(SEND_BUFFER)
        .datagram_receive_buffer_size(Some(RECEIVE_BUFFER))
        .keep_alive_interval(Some(KEEP_ALIVE));
    transport
}

#[derive(Debug)]
struct Pinned {
    cert_sha256: [u8; 32],
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let digest = ring::digest::digest(&ring::digest::SHA256, end_entity.as_ref());
        if digest.as_ref() == self.cert_sha256 {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(
                "certificate digest mismatch".to_owned(),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.provider.signature_verification_algorithms;
        rustls::crypto::verify_tls12_signature(message, cert, dss, algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.provider.signature_verification_algorithms;
        rustls::crypto::verify_tls13_signature(message, cert, dss, algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// G1's `wt-fixed` controller: a constant window that loss, persistent congestion and idle leave
/// as it is. Shared between the host QUIC lane client and the splice's WebTransport endpoint.
#[derive(Clone)]
pub(crate) struct FixedWindow;

impl ControllerFactory for FixedWindow {
    fn build(self: Arc<Self>, _now: StdInstant, _current_mtu: u16) -> Box<dyn Controller> {
        Box::new(FixedWindow)
    }
}

impl Controller for FixedWindow {
    fn on_congestion_event(
        &mut self,
        _now: StdInstant,
        _sent: StdInstant,
        _is_persistent_congestion: bool,
        _lost_bytes: u64,
    ) {
    }

    fn on_mtu_update(&mut self, _new_mtu: u16) {}

    fn window(&self) -> u64 {
        WINDOW
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
    }

    fn initial_window(&self) -> u64 {
        WINDOW
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lane::AttachToken;

    fn offer(url: &str, cert_sha256: Option<[u8; 32]>) -> HostCarrierOffer {
        HostCarrierOffer {
            url: url.to_owned(),
            token: AttachToken::from_bytes([0xab; 32]),
            cert_sha256,
        }
    }

    #[tokio::test]
    async fn cert_pinning_is_refused_unless_loopback_relay_and_loopback_offer() {
        let hash = Some([0x11; 32]);
        // Non-loopback relay must refuse cert_sha256 even for a loopback offer URL.
        assert_eq!(
            connect_quic_lane(&offer("https://127.0.0.1:4433/h", hash), false)
                .await
                .err(),
            Some(DialFault::Tls)
        );
        // Even with allow_cert_pinning, a non-loopback offer URL must refuse cert_sha256.
        assert_eq!(
            connect_quic_lane(&offer("https://192.0.2.1:4433/h", hash), true)
                .await
                .err(),
            Some(DialFault::Tls)
        );
    }

    #[tokio::test]
    async fn non_public_resolved_ip_is_refused_for_non_loopback_relay() {
        let targets = [
            format!("https://{}:4433/h", Ipv4Addr::LOCALHOST),
            format!("https://{}:4433/h", Ipv4Addr::new(100, 64, 0, 1)),
            format!("https://{}:4433/h", Ipv4Addr::new(169, 254, 169, 254)),
            format!("https://[{}]:4433/h", Ipv6Addr::LOCALHOST),
        ];
        for target in targets {
            assert_eq!(
                connect_quic_lane(&offer(&target, None), false).await.err(),
                Some(DialFault::Connect),
                "expected SSRF filter refusal for {target}"
            );
        }
    }
}
