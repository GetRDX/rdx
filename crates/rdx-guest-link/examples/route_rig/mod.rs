//! `datagram_probe --route`: the direct route's rig
//! (`docs/superpowers/specs/2026-11-23-guest-route-handout-design.md` §9.9 and §14 point 1),
//! on 127.0.0.1 only:
//!
//! - the direct machine: an unproxied splice that accepts one handout key, with the datagram
//!   lane's endpoint and its rig's self-signed certificate, reached through the probe's UDP
//!   forwarder as in the lane's runs (`--block-udp`, `--cut`);
//! - the protected relay: a splice that hands out the direct route with that key, names the
//!   direct machine's front as its authority and is a rig's, so its page root says
//!   `data-route="handout" data-rig="1"`;
//! - a plain relay with neither and the same page package, the policy's control;
//! - a TLS front before each, all three with one self-signed certificate for 127.0.0.1, which a
//!   browser takes only through `--ignore-certificate-errors-spki-list` with the `spki:` line
//!   printed here;
//! - the probe's host and picture, seated at the protected relay.
//!
//! Why the fronts: the handout policy is `connect-src 'self' wss: https:`, and a scheme source
//! `wss:` does not match `ws:`, so the page must be on https and its direct socket on wss. The
//! host dials the direct machine with its protected seat's own scheme (§8.3), and it can only be
//! `ws` here: the host's TLS checks certificates against the system's roots, which hold no
//! self-signed one, and on a `wss` seat it refuses a loopback authority. So the direct
//! machine's front takes both on one port: a connection whose first byte opens a TLS handshake
//! is decrypted and carried on, any other is carried as it is (`--block-direct` drops the first
//! kind, a direct machine the browser cannot reach; `--no-direct-host` the second, so the host's
//! dial never arrives). The protected relay hands out that port.
//!
//! It prints `direct: <authority>`, `plain: <origin>`, `spki: <base64>`, then `page: <link>`
//! (which carries the link's secret) once the direct machine takes tickets, and
//! `front: <name> tls|plain carried|dropped` for every connection a front takes. A line
//! `carrier` on stdin starts a guest of the probe's own: it asks the protected relay for a
//! handout, dials the direct machine with the guest's ticket, is admitted, chooses H.264, asks
//! `carrier?` and prints `carrier: <answer>` (whose token opens a carrier once), then keeps its
//! session until a line `end`.

use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use rcgen::PublicKeyData;
use rdx_guest::{Codec, GuestAnswer, GuestLink, GuestRequest, Media, PageSession, PageStep};
use rdx_guest_link::{
    route::{AcceptedKeys, Authority, HandoutAnswer, HandoutKey, CLOCK_SKEW},
    Handouts, LinkId, Splice, WebTransport,
};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    sync::{mpsc, watch},
};
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::{connect_async, tungstenite::Message};

use super::{forward, start_host, wait_for_the_end, Faults, Options};

/// The one host the rig's certificate covers, and every address it listens on.
const RIG_HOST: &str = "127.0.0.1";
/// The certificate's life: well past any run, as the lane's rig certificate.
const CERT_DAYS: i64 = 13;
/// A TLS record's first byte for a handshake, which opens every ClientHello.
const TLS_HANDSHAKE: u8 = 0x16;
/// How long a front waits for a connection's first byte.
const PEEK_TIME: Duration = Duration::from_secs(10);
/// How long the probe's guest waits for any one answer.
const ANSWER_TIME: Duration = Duration::from_secs(10);

/// Which connections a front drops, by their first byte.
#[derive(Clone, Copy)]
struct Drops {
    tls: bool,
    plain: bool,
}

const CARRIES_ALL: Drops = Drops {
    tls: false,
    plain: false,
};

pub(super) async fn run(options: &Options) -> Result<(), String> {
    let local = SocketAddr::from(([127, 0, 0, 1], 0));
    let udp_front = UdpSocket::bind(local)
        .await
        .map_err(|error| format!("bind the forwarder: {error}"))?;
    let carrier_addr = udp_front.local_addr().map_err(|error| error.to_string())?;
    let endpoint = WebTransport::self_signed_rig(local, &format!("https://{carrier_addr}"))
        .map_err(|error| error.to_string())?;
    let key = HandoutKey::from_seed(seed()?);
    let accepted = AcceptedKeys::parse(&[&hex(&key.public())])
        .map_err(|error| format!("accept the handout key: {error:?}"))?;
    let direct = Splice::bind_unproxied_webtransport(local, accepted, endpoint)
        .await
        .map_err(|error| format!("bind the direct machine: {error}"))?;
    // A direct machine refuses every ticket issued within CLOCK_SKEW of its start (§3.2).
    let takes_tickets = tokio::time::Instant::now() + CLOCK_SKEW + Duration::from_millis(1);
    let endpoint_addr = direct
        .webtransport_addr()
        .ok_or("the direct machine has no endpoint")?;
    let faults = Arc::new(Faults {
        is_blocked: options.is_blocked,
        cut: options.cut,
        first: Mutex::new(None),
    });
    tokio::spawn(forward(Arc::new(udp_front), endpoint_addr, faults));

    let (acceptor, spki) = rig_tls()?;
    let drops = Drops {
        tls: options.blocks_direct,
        plain: options.has_no_direct_host,
    };
    let direct_front = open_front(&direct, &acceptor, "direct", drops).await?;
    let authority = Authority::parse(&direct_front.to_string())
        .ok_or("the direct machine's front is not an authority")?;
    let handouts = Handouts {
        key,
        authority,
        is_rig: true,
    };
    let relay = Splice::bind_handouts(local, Some(options.assets.clone()), handouts)
        .await
        .map_err(|error| format!("bind the protected relay: {error}"))?;
    let page_front = open_front(&relay, &acceptor, "page", CARRIES_ALL).await?;
    let plain = Splice::bind(local, Some(options.assets.clone()))
        .await
        .map_err(|error| format!("bind the plain relay: {error}"))?;
    let plain_front = open_front(&plain, &acceptor, "plain", CARRIES_ALL).await?;

    let page = format!("https://{page_front}");
    let (service, minted) = start_host(relay.local_addr(), &page, options.seconds).await?;
    tokio::time::sleep_until(takes_tickets).await;
    println!("direct: {direct_front}");
    println!("plain: https://{plain_front}");
    println!("spki: {spki}");
    println!("page: {}", minted.url.as_str());
    let guest = Guest {
        relay: relay.local_addr(),
        direct: direct.local_addr(),
        link: minted.url.as_str().to_owned(),
    };
    let commands = tokio::spawn(obey(guest, commands()));

    wait_for_the_end(options.seconds).await?;
    commands.abort();
    drop(minted);
    tokio::task::spawn_blocking(move || service.stop())
        .await
        .map_err(|error| format!("stop the host: {error}"))?;
    relay.close().await;
    plain.close().await;
    direct.close().await;
    Ok(())
}

fn seed() -> Result<[u8; 32], String> {
    let mut seed = [0u8; 32];
    getrandom::getrandom(&mut seed).map_err(|error| format!("a handout key: {error}"))?;
    Ok(seed)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

// ---------------------------------------------------------------------------------------------
// The fronts.

/// A self-signed ECDSA P-256 certificate for 127.0.0.1 behind TLS for HTTP/1.1, and the
/// base64 SHA-256 of its public key, as `--ignore-certificate-errors-spki-list` takes it.
fn rig_tls() -> Result<(TlsAcceptor, String), String> {
    let made = |error: rcgen::Error| format!("make the rig's certificate: {error}");
    let pair = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).map_err(made)?;
    let mut params = rcgen::CertificateParams::new(vec![RIG_HOST.to_owned()]).map_err(made)?;
    params.not_before = time::OffsetDateTime::now_utc() - time::Duration::hours(1);
    params.not_after = params.not_before + time::Duration::days(CERT_DAYS);
    let cert = params.self_signed(&pair).map_err(made)?;
    let spki = ring::digest::digest(&ring::digest::SHA256, &pair.subject_public_key_info());
    let spki = base64::engine::general_purpose::STANDARD.encode(spki.as_ref());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pair.serialize_der()));
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = |error: rustls::Error| format!("set up the rig's TLS: {error}");
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(tls)?
        .with_no_client_auth()
        .with_single_cert(vec![cert.der().clone()], key)
        .map_err(tls)?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok((TlsAcceptor::from(Arc::new(config)), spki))
}

/// A front of its own port before `splice`, and that port's address.
async fn open_front(
    splice: &Splice,
    acceptor: &TlsAcceptor,
    name: &'static str,
    drops: Drops,
) -> Result<SocketAddr, String> {
    let listener = TcpListener::bind((RIG_HOST, 0))
        .await
        .map_err(|error| format!("bind the {name} front: {error}"))?;
    let addr = listener.local_addr().map_err(|error| error.to_string())?;
    tokio::spawn(front(
        listener,
        splice.local_addr(),
        acceptor.clone(),
        name,
        drops,
    ));
    Ok(addr)
}

/// Each connection to `listener`, carried to `upstream`: decrypted when its first byte opens a
/// TLS handshake, as it is otherwise, unless `drops` drops its kind.
async fn front(
    listener: TcpListener,
    upstream: SocketAddr,
    acceptor: TlsAcceptor,
    name: &'static str,
    drops: Drops,
) {
    while let Ok((stream, _)) = listener.accept().await {
        let acceptor = acceptor.clone();
        tokio::spawn(async move {
            let mut first = [0u8; 1];
            let Ok(Ok(1)) = tokio::time::timeout(PEEK_TIME, stream.peek(&mut first)).await else {
                return;
            };
            let is_tls = first[0] == TLS_HANDSHAKE;
            let is_dropped = if is_tls { drops.tls } else { drops.plain };
            let kind = if is_tls { "tls" } else { "plain" };
            let fate = if is_dropped { "dropped" } else { "carried" };
            println!("front: {name} {kind} {fate}");
            if is_dropped {
                return;
            }
            let Ok(mut to) = TcpStream::connect(upstream).await else {
                return;
            };
            let _ = (stream.set_nodelay(true), to.set_nodelay(true));
            if is_tls {
                let Ok(mut from) = acceptor.accept(stream).await else {
                    return;
                };
                let _ = tokio::io::copy_bidirectional(&mut from, &mut to).await;
            } else {
                let mut from = stream;
                let _ = tokio::io::copy_bidirectional(&mut from, &mut to).await;
            }
        });
    }
}

// ---------------------------------------------------------------------------------------------
// The probe's own guest, for a carrier token.

/// Lines from stdin, read on a thread of its own: a blocking read of stdin cannot be cancelled,
/// and a runtime's blocking task would hold its shutdown until stdin ends.
fn commands() -> mpsc::UnboundedReceiver<String> {
    let (send, receive) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lines() {
            let Ok(line) = line else { return };
            if send.send(line.trim().to_owned()).is_err() {
                return;
            }
        }
    });
    receive
}

async fn obey(guest: Guest, mut commands: mpsc::UnboundedReceiver<String>) {
    let (end, ended) = watch::channel(false);
    while let Some(command) = commands.recv().await {
        match command.as_str() {
            "carrier" => {
                let (guest, ended) = (guest.clone(), ended.clone());
                tokio::spawn(async move {
                    match guest.carrier(ended).await {
                        Ok(()) => println!("guest: ended"),
                        Err(error) => println!("guest: failed: {error}"),
                    }
                });
            }
            "end" => {
                let _ = end.send(true);
            }
            _ => {}
        }
    }
}

#[derive(Clone)]
struct Guest {
    relay: SocketAddr,
    direct: SocketAddr,
    /// The minted link, with its secret.
    link: String,
}

type Read = futures_util::stream::SplitStream<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
>;
type Write = futures_util::stream::SplitSink<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
    Message,
>;

impl Guest {
    /// A session on the direct route that asks for a carrier, prints the answer, and lasts until
    /// `ended` says so or the session ends.
    async fn carrier(self, mut ended: watch::Receiver<bool>) -> Result<(), String> {
        let (path, fragment) = self.link.split_once('#').ok_or("the link has no secret")?;
        let id = path.rsplit('/').next().ok_or("the link has no id")?;
        let link = GuestLink::parse(id.as_bytes(), fragment.as_bytes())
            .map_err(|_| "the link does not parse".to_string())?;
        let HandoutAnswer::Handout { ticket, .. } = ask_handout(self.relay, link.id()).await?
        else {
            return Err("the protected relay handed out nothing".into());
        };
        // The direct machine itself, where its front carries the host's plain dial.
        let url = format!("ws://{}/g/{}?side=guest", self.direct, link.id().text());
        let (socket, _) = connect_async(url)
            .await
            .map_err(|error| format!("dial the direct machine: {error}"))?;
        let (mut write, mut read) = socket.split();
        send(&mut write, Message::Binary(ticket.bytes().to_vec().into())).await?;
        let (mut page, hello) = PageSession::start(
            link.id().text().as_bytes(),
            link.fragment().as_bytes(),
            GuestRequest::new(false),
        )
        .map_err(|_| "start the page's session".to_string())?;
        send(&mut write, Message::Binary(hello.into())).await?;
        let Ok(PageStep::Send(proof)) = page.take(&binary(&mut read).await?) else {
            return Err("the host's message 2".into());
        };
        send(&mut write, Message::Binary(proof.into())).await?;
        let Ok(PageStep::Answer(GuestAnswer::Accepted { .. })) =
            page.take(&binary(&mut read).await?)
        else {
            return Err("the host did not let the guest in".into());
        };
        while !matches!(media(&mut page, &mut read).await?, Media::Offer(_)) {}
        seal(&mut page, &mut write, &Media::Choose(Codec::H264)).await?;
        let frame = loop {
            if let Media::Video(video) = media(&mut page, &mut read).await? {
                break video.frame;
            }
        };
        seal(&mut page, &mut write, &Media::Shown(frame)).await?;
        send(
            &mut write,
            Message::Text(r#"{"v":1,"t":"carrier?"}"#.into()),
        )
        .await?;
        let answer = loop {
            match next(&mut read).await? {
                Message::Text(text) => break text,
                Message::Binary(bytes) => shown(&mut page, &mut write, &bytes).await?,
                _ => {}
            }
        };
        println!("carrier: {answer}");
        loop {
            let message = tokio::select! {
                _ = async { ended.wait_for(|is_ended| *is_ended).await.map(|_| ()) } => break,
                message = read.next() => message,
            };
            match message {
                Some(Ok(Message::Binary(bytes))) => shown(&mut page, &mut write, &bytes).await?,
                Some(Ok(_)) => {}
                Some(Err(_)) | None => return Err("the session ended".into()),
            }
        }
        let _ = write.close().await;
        Ok(())
    }
}

/// `POST /g/<id>?side=handout` as the page's `fetch` sends it, and the relay's answer.
async fn ask_handout(relay: SocketAddr, id: LinkId) -> Result<HandoutAnswer, String> {
    let ask = async {
        let mut stream = TcpStream::connect(relay).await?;
        let head = format!(
            "POST /g/{}?side=handout HTTP/1.1\r\nHost: {relay}\r\nx-rdx-route: 1\r\ncontent-length: 0\r\n\r\n",
            id.text()
        );
        stream.write_all(head.as_bytes()).await?;
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).await?;
        Ok::<_, std::io::Error>(bytes)
    };
    let bytes = tokio::time::timeout(ANSWER_TIME, ask)
        .await
        .map_err(|_| "the handout ask was not answered".to_string())?
        .map_err(|error| format!("the handout ask: {error}"))?;
    let text = String::from_utf8(bytes).map_err(|_| "the handout answer is not text")?;
    let (head, body) = text.split_once("\r\n\r\n").ok_or("the handout answer")?;
    if !head.starts_with("HTTP/1.1 200 ") {
        return Err(format!("the handout ask was answered {head}"));
    }
    HandoutAnswer::parse(body).ok_or_else(|| "the handout answer does not parse".to_string())
}

async fn send(write: &mut Write, message: Message) -> Result<(), String> {
    write
        .send(message)
        .await
        .map_err(|error| format!("send: {error}"))
}

async fn seal(page: &mut PageSession, write: &mut Write, media: &Media) -> Result<(), String> {
    let sealed = page.seal(media).map_err(|_| "seal".to_string())?;
    send(write, Message::Binary(sealed.into())).await
}

/// Says a video frame was shown, as a page does, so that the host goes on sending.
async fn shown(page: &mut PageSession, write: &mut Write, bytes: &[u8]) -> Result<(), String> {
    if let Ok(PageStep::Media(Media::Video(video))) = page.take(bytes) {
        seal(page, write, &Media::Shown(video.frame)).await?;
    }
    Ok(())
}

async fn next(read: &mut Read) -> Result<Message, String> {
    loop {
        let message = tokio::time::timeout(ANSWER_TIME, read.next())
            .await
            .map_err(|_| "nothing came in time".to_string())?;
        match message {
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            Some(Ok(Message::Close(frame))) => {
                return Err(format!("the seat closed: {frame:?}"));
            }
            Some(Ok(message)) => return Ok(message),
            Some(Err(error)) => return Err(format!("the seat failed: {error}")),
            None => return Err("the seat closed".into()),
        }
    }
}

async fn binary(read: &mut Read) -> Result<Vec<u8>, String> {
    loop {
        if let Message::Binary(bytes) = next(read).await? {
            return Ok(bytes.to_vec());
        }
    }
}

async fn media(page: &mut PageSession, read: &mut Read) -> Result<Media, String> {
    loop {
        if let Ok(PageStep::Media(media)) = page.take(&binary(read).await?) {
            return Ok(media);
        }
    }
}
