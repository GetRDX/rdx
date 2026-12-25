//! The guest's one connection: TCP, then TLS for a `wss` address, then the WebSocket upgrade,
//! as `rdx-guest-link` dials a host's side of the splice. A `wss` address is never dialled
//! without TLS, and its certificate is checked against the operating system's trust store.

use rdx_guest::MAX_MESSAGE;
use rustls::{pki_types::ServerName, ClientConfig};
use rustls_platform_verifier::BuilderVerifierExt;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{lookup_host, TcpSocket, TcpStream};
use tokio_rustls::{client::TlsStream, TlsConnector};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{client_async_with_config, WebSocketStream};

pub(super) type Socket = WebSocketStream<Wire>;

/// The splice was not reached: the address, TCP, TLS (a certificate the system does not
/// trust among them) or the upgrade failed. Which is not told: the guest is told one sentence.
#[derive(Debug)]
pub(super) struct Unreachable;

pub(super) enum Wire {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

/// Bounded kernel send buffer for interactive guest connections.
const SEND_BUF_BYTES: u32 = 256 * 1024;

async fn connect_tcp(host: &str, port: u16) -> io::Result<TcpStream> {
    let addrs = lookup_host((host, port)).await?;
    let mut last_err = None;
    for addr in addrs {
        let socket = match addr {
            SocketAddr::V4(_) => TcpSocket::new_v4(),
            SocketAddr::V6(_) => TcpSocket::new_v6(),
        }?;
        let _ = socket.set_send_buffer_size(SEND_BUF_BYTES);
        match socket.connect(addr).await {
            Ok(tcp) => {
                // Moves are small and late ones are worthless: they go out as they are written.
                let _ = tcp.set_nodelay(true);
                return Ok(tcp);
            }
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no addresses")))
}

/// Dials `url`, a `ws://` or `wss://` address [`rdx_guest::GuestUrl::dial`] made.
pub(super) async fn connect(url: &str) -> Result<Socket, Unreachable> {
    let request = url.into_client_request().map_err(|_| Unreachable)?;
    let uri = request.uri();
    let secure = match uri.scheme_str() {
        Some("wss") => true,
        Some("ws") => false,
        _ => return Err(Unreachable),
    };
    let host = uri
        .host()
        .map(|host| {
            host.trim_start_matches('[')
                .trim_end_matches(']')
                .to_owned()
        })
        .filter(|host| !host.is_empty())
        .ok_or(Unreachable)?;
    let port = uri.port_u16().unwrap_or(if secure { 443 } else { 80 });
    let tcp = connect_tcp(&host, port).await.map_err(|_| Unreachable)?;
    let wire = if secure {
        let name = ServerName::try_from(host).map_err(|_| Unreachable)?;
        let connector = TlsConnector::from(client_config()?);
        let stream = connector
            .connect(name, tcp)
            .await
            .map_err(|_| Unreachable)?;
        Wire::Tls(Box::new(stream))
    } else {
        Wire::Plain(tcp)
    };
    let (socket, _) = client_async_with_config(request, wire, Some(limits()))
        .await
        .map_err(|_| Unreachable)?;
    Ok(socket)
}

/// One Noise message is the most either side sends in a WebSocket message.
fn limits() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE))
}

/// Built once, with the `ring` provider the workspace uses, TLS 1.3 only and the platform's
/// verifier. A configuration that cannot be built refuses every `wss` dial.
fn client_config() -> Result<Arc<ClientConfig>, Unreachable> {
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
        .ok_or(Unreachable)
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
