//! A host's side of Web Connect (`docs/web-connect.md`): its standby at the relay, and the one
//! session a browser's grant opens. The host waits at `/w/<host id>` with the newest seat ticket
//! the account service gave it; the relay hands it a browser's grant first, which the host checks
//! with the grant key compiled into its build against itself ([`WebGrant::verify`]), takes once
//! ([`SeenGrants`]), and then answers the page's `Noise_KKpsk2` handshake with its own Web
//! Connect key and the browser key the grant names. Its "RDX Hosted" setting is read as the grant
//! arrives. The session then runs as a guest link's does, held as a link of its own until the
//! grant's allowance, and ends at once when the standby is stopped.
//!
//! What the browser is told of every refusal is the one refusal frame, as a guest is.

use std::{
    sync::{mpsc as std_mpsc, Arc},
    time::SystemTime,
};

use ed25519_dalek::VerifyingKey;
use futures_util::{SinkExt, StreamExt};
use rdx_guest::{
    password_needed_frame, password_paused_frame, web_public_key, GuestAnswer, GuestLink,
    GuestViewport, HostHello, WebKeys, WebOpened, HOST_CAP_VIEWPORT, NO_PASSWORD,
};
use tokio::{
    sync::watch,
    time::{interval_at, sleep, timeout, Duration, Instant, MissedTickBehavior},
};
use tokio_tungstenite::tungstenite::Message;
use zeroize::Zeroizing;

use crate::{
    dial::{
        read_seat, recv_seat, send_bin, send_frame, send_refusal, GuestPipe, HandoutCheck, Read,
        SeatRead, SeatTexts, Taken, Write, CONNECT_LIMIT,
    },
    route::{web_route_claim, ROUTE_HEADER, ROUTE_TICKET_HEADER, UNPAIRED_HOST_WAIT},
    share::{share, DatagramRecord, LaneLend, NotBegun, SessionEnd},
    web_grant::{GrantRefusal, SeenGrants, ThisHost, WebGrant},
    wire::{self, DialFault},
};

/// The first wait before the standby dials again, and the longest.
const MIN_BACKOFF: Duration = Duration::from_millis(500);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// Brief pause before re-dialling after a standby that was held cleanly (>= [`QUICK_CLOSE`])
/// closes (e.g. relay rotation or session teardown), keeping rollover gaps minimal.
const ROTATE_RETRY: Duration = Duration::from_millis(50);
/// Periodic WebSocket Ping on an idle standby so Cloudflare's proxy does not silently drop it
/// around its ~100 s idle timeout.
const STANDBY_PING: Duration = Duration::from_secs(30);
/// How long the host waits for a seat ticket, or for "RDX Hosted" to be on, before it looks
/// again.
const IDLE_LOOK: Duration = Duration::from_secs(5);
/// From the grant to message 3.
const HANDSHAKE_LIMIT: Duration = Duration::from_secs(30);
/// A standby the relay closes sooner than this backs off as an unreachable relay does.
const QUICK_CLOSE: Duration = Duration::from_secs(10);
/// How long a refused page has to read its refusal and go.
const REFUSAL_LINGER: Duration = Duration::from_secs(2);

/// The newest seat ticket the account service gave this computer (`web-hosts`), or `None` while
/// it has none. Read before every standby; it must not block.
pub type SeatSource = Arc<dyn Fn() -> Option<String> + Send + Sync>;
/// Whether "RDX Hosted" is on now. Read before each standby and as each grant arrives, never
/// during a session: to end an open session when the setting goes off, drop the [`WebHandle`].
/// It must not block.
pub type WebGate = Arc<dyn Fn() -> bool + Send + Sync>;

/// What a host's standby needs.
pub struct WebConfig {
    /// The relay, `ws://` or `wss://`, with no path: the standby dials `<relay>/w/<host id>`.
    pub relay: String,
    /// The account this computer is signed in to, as its 16 bytes.
    pub holder: [u8; 16],
    /// This computer's host id, as its 16 bytes.
    pub host_id: [u8; 16],
    /// This computer's Web Connect key (X25519), whose public half it registered.
    pub host_private: Zeroizing<[u8; 32]>,
    /// The grant key this build was compiled with ([`crate::built_in_grant_key`]).
    pub grant_key: VerifyingKey,
    pub seat: SeatSource,
    pub enabled: WebGate,
    /// Whether a session may be offered this computer's sound. Read as each session starts;
    /// it must not block the async runtime.
    pub sound: WebGate,
    /// The connection password and its count of wrong tries
    /// ([`crate::web_password::no_password`] for none).
    pub password: Arc<dyn crate::WebPasswords>,
}

/// Why a browser was not let in. It is told only the one refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebRefusal {
    Grant(GrantRefusal),
    /// "RDX Hosted" was off when the grant arrived.
    Off,
    /// The page did not know the connection password, or left before it showed it did.
    Password,
    /// Too many wrong passwords: the password takes no tries for now.
    PasswordPaused,
    /// The page sent no password where the computer has one: it is told to ask for it.
    PasswordNeeded,
    /// The password's file or its count of tries cannot be read or saved.
    PasswordUnreadable,
    /// The page did not finish the handshake, or finished it under other keys.
    Handshake,
    /// One of the owner's own sessions holds this computer.
    OwnerSession,
    /// A guest holds the screen.
    Busy,
    /// The screen can no longer be captured.
    ScreenFailed,
}

/// What the standby did: only what it did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebEvent {
    /// The relay took the standby; the computer waits for a browser.
    Waiting,
    /// No seat ticket yet: the computer has not registered with the account service.
    NoSeat,
    /// The relay could not be reached; the standby dials again after `retry`.
    Unreachable {
        cause: DialFault,
        retry: Duration,
    },
    /// The relay closed the standby before a grant came.
    RelayClosed,
    Refused(WebRefusal),
    /// A browser is in and sees the screen.
    Admitted,
    SessionEnded(SessionEnd),
    /// The standby stopped, and with it any session it opened.
    Stopped,
}

/// Why a standby could not start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebStartError {
    /// The relay's address is not `ws://` or `wss://` with a host.
    Relay,
    /// A standby is already running for this service.
    Running,
}

/// Holds the standby. Dropping it stops the standby and ends any web session at once.
pub struct WebHandle {
    pub(crate) stop: Arc<watch::Sender<bool>>,
}

impl WebHandle {
    pub fn stop(self) {}
}

impl Drop for WebHandle {
    fn drop(&mut self) {
        self.stop.send_replace(true);
    }
}

/// The relay this build's standby waits at: its channel's own relay over TLS
/// (`rdx_protocol::guest::built_in_relay`), or None on a build that names none.
pub fn built_in_web_relay() -> Option<String> {
    rdx_protocol::guest::built_in_relay().map(|host| format!("wss://{host}"))
}

/// A host id in its canonical spelling, as the relay's path takes it.
pub(crate) fn host_id_text(id: &[u8; 16]) -> String {
    let hex: String = id.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

/// The standby's one loop, until it is stopped or the screen fails.
pub(crate) async fn run_web(
    shared: Arc<crate::service::Shared>,
    url: String,
    config: WebConfig,
    events: std_mpsc::Sender<WebEvent>,
    mut stop: watch::Receiver<bool>,
    _alive: Option<tokio::sync::mpsc::Sender<()>>,
) {
    let emit = |event| {
        let _ = events.send(event);
    };
    let host_public = web_public_key(&config.host_private);
    let mut backoff = MIN_BACKOFF;
    let mut had_seat = true;
    loop {
        if *stop.borrow() || shared.screen.has_failed() {
            break;
        }
        let Some(seat) = (config.seat)() else {
            if std::mem::take(&mut had_seat) {
                emit(WebEvent::NoSeat);
            }
            if pause(&mut stop, IDLE_LOOK).await {
                break;
            }
            continue;
        };
        had_seat = true;
        let enabled = tokio::select! {
            biased;
            _ = stop.wait_for(|stopped| *stopped) => break,
            enabled = is_enabled(&config.enabled) => enabled,
        };
        if !enabled {
            if pause(&mut stop, IDLE_LOOK).await {
                break;
            }
            continue;
        }
        let headers = [
            ("x-rdx-web-seat", seat.as_str()),
            (crate::lane::LANE_HEADER, "1"),
            (ROUTE_HEADER, "1"),
        ];
        let connected = tokio::select! {
            biased;
            _ = stop.wait_for(|stopped| *stopped) => break,
            connected = timeout(CONNECT_LIMIT, wire::connect_with(&url, &headers)) => connected,
        };
        let socket = match connected.unwrap_or(Err(DialFault::Timeout)) {
            Ok(socket) => socket,
            Err(cause) => {
                let retry = backoff;
                backoff = (backoff * 2).min(MAX_BACKOFF);
                emit(WebEvent::Unreachable { cause, retry });
                if pause(&mut stop, retry).await {
                    break;
                }
                continue;
            }
        };
        emit(WebEvent::Waiting);
        let waited = Instant::now();
        let (mut write, mut read) = socket.split();
        let secure = url.starts_with("wss://");
        let scheme = if secure { "wss" } else { "ws" };
        let host_path = host_id_text(&config.host_id);
        let mut texts = SeatTexts::protected(HandoutCheck::for_web(
            config.host_id,
            web_route_claim(config.holder, config.host_id),
            secure,
            Arc::clone(&shared.clock),
        ));
        type DirectStandbyWait = std::pin::Pin<
            Box<dyn std::future::Future<Output = Option<(Vec<u8>, Write, Read, SeatTexts)>> + Send>,
        >;
        let mut direct_wait: Option<DirectStandbyWait> = None;
        let mut ping = interval_at(Instant::now() + STANDBY_PING, STANDBY_PING);
        ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let won = loop {
            let ping_due = tokio::select! {
                biased;
                _ = stop.wait_for(|stopped| *stopped) => break None,
                direct = async {
                    match direct_wait.as_mut() {
                        Some(fut) => fut.await,
                        None => std::future::pending().await,
                    }
                } => {
                    direct_wait = None;
                    if let Some((first, dw, dr, dt)) = direct {
                        write = dw;
                        read = dr;
                        texts = dt;
                        break Some(Ok(first));
                    }
                    false
                }
                step = read_seat(&mut read, &mut texts) => match step {
                    Ok(SeatRead::Binary(first)) => break Some(Ok(first)),
                    Ok(SeatRead::Handout) => {
                        if let Some(handout) = texts.take_handout() {
                            if let Some(fresh_seat) = (config.seat)() {
                                let enabled = Arc::clone(&config.enabled);
                                let direct_url = format!(
                                    "{scheme}://{}/w/{host_path}?side=host",
                                    handout.authority().as_str()
                                );
                                let ticket_text = handout.ticket().text();
                                direct_wait = Some(Box::pin(async move {
                                    if !is_enabled(&enabled).await {
                                        return None;
                                    }
                                    let headers = [
                                        ("x-rdx-web-seat", fresh_seat.as_str()),
                                        (crate::lane::LANE_HEADER, "1"),
                                        (ROUTE_TICKET_HEADER, ticket_text.as_str()),
                                    ];
                                    let socket = timeout(
                                        CONNECT_LIMIT,
                                        wire::connect_handout_with(&direct_url, &headers),
                                    )
                                    .await
                                    .ok()?
                                    .ok()?;
                                    let (dw, mut dr) = socket.split();
                                    let mut dt = SeatTexts::direct();
                                    let first = timeout(
                                        UNPAIRED_HOST_WAIT,
                                        recv_seat(&mut dr, &mut dt),
                                    )
                                    .await
                                    .ok()?
                                    .ok()?;
                                    Some((first, dw, dr, dt))
                                }));
                            }
                        }
                        false
                    }
                    Ok(SeatRead::Offered | SeatRead::Probe) => false,
                    Err(()) => break Some(Err(())),
                },
                _ = ping.tick() => true,
            };
            if ping_due {
                let sent = tokio::select! {
                    biased;
                    _ = stop.wait_for(|stopped| *stopped) => break None,
                    sent = timeout(CONNECT_LIMIT, write.send(Message::Ping(Vec::new().into()))) => sent,
                };
                if !matches!(sent, Ok(Ok(()))) {
                    break Some(Err(()));
                }
            }
        };
        let Some(first) = won else {
            break;
        };
        let Ok(first) = first else {
            // A relay that closes standbys at once (another standby took the seat, or it is
            // going down) is dialled ever more slowly; one that held it a while reconnects quickly.
            let retry = if waited.elapsed() < QUICK_CLOSE {
                let retry = backoff;
                backoff = (backoff * 2).min(MAX_BACKOFF);
                retry
            } else {
                backoff = MIN_BACKOFF;
                ROTATE_RETRY
            };
            emit(WebEvent::RelayClosed);
            if pause(&mut stop, retry).await {
                break;
            }
            continue;
        };
        backoff = MIN_BACKOFF;
        let keys = Keys {
            config: &config,
            host_public: &host_public,
        };
        let opened = tokio::select! {
            biased;
            _ = stop.wait_for(|stopped| *stopped) => break,
            opened = timeout(
                HANDSHAKE_LIMIT,
                admit(&shared, keys, &first, &mut write, &mut read, &mut texts),
            ) => opened.unwrap_or(Err(WebRefusal::Handshake)),
        };
        let admitted = match opened {
            Ok(admitted) => admitted,
            Err(refusal) => {
                // A page that was answered inside the channel is not sent the open refusal
                // after it.
                match refusal {
                    WebRefusal::Busy | WebRefusal::ScreenFailed => {}
                    WebRefusal::PasswordPaused => {
                        send_frame(&mut write, password_paused_frame()).await;
                    }
                    WebRefusal::PasswordNeeded => {
                        send_frame(&mut write, password_needed_frame()).await;
                    }
                    _ => send_refusal(&mut write).await,
                }
                // The relay drops what it holds for a side once the other leaves, so the
                // standby waits for the page to go first, a little while at most.
                let _ = timeout(REFUSAL_LINGER, async {
                    while recv_seat(&mut read, &mut texts).await.is_ok() {}
                })
                .await;
                emit(WebEvent::Refused(refusal));
                if refusal == WebRefusal::ScreenFailed {
                    break;
                }
                continue;
            }
        };
        let end = session(
            &shared,
            &config,
            admitted,
            (write, read),
            texts,
            &mut stop,
            &emit,
        )
        .await;
        match end {
            Some(SessionEnd::ScreenFailed) | None => break,
            Some(_) => {}
        }
    }
}

/// Waits `pause`, or until the standby is stopped: whether it was.
async fn pause(stop: &mut watch::Receiver<bool>, pause: Duration) -> bool {
    let stopped = tokio::select! {
        biased;
        _ = stop.wait_for(|stopped| *stopped) => true,
        () = sleep(pause) => false,
    };
    stopped || *stop.borrow()
}

#[derive(Clone, Copy)]
struct Keys<'a> {
    config: &'a WebConfig,
    host_public: &'a [u8; 32],
}

fn this_host<'a>(config: &'a WebConfig, host_public: &'a [u8; 32]) -> ThisHost<'a> {
    ThisHost {
        holder: &config.holder,
        host_id: &config.host_id,
        host_key: host_public,
    }
}

/// A browser let in: its channel, the screen it holds, and the link its session is held as.
struct Admitted {
    channel: rdx_guest::Channel,
    seat: crate::dial::Seat,
    link: rdx_guest::LinkId,
    watch: crate::links::LinkWatch,
    viewport: Option<GuestViewport>,
    codecs: u8,
    mic: bool,
}

/// Evaluates the host's [`WebGate`] on a blocking worker thread so synchronous file/account
/// checks never stall the async runtime.
async fn is_enabled(gate: &WebGate) -> bool {
    let gate = Arc::clone(gate);
    tokio::task::spawn_blocking(move || gate())
        .await
        .unwrap_or(false)
}

/// Drop guard for a web link held by [`hold`] inside [`admit`]: releases the link if `admit` is
/// cancelled or returns an error before handing ownership to [`Admitted`].
struct HeldLink<'a> {
    shared: &'a crate::service::Shared,
    id: Option<rdx_guest::LinkId>,
}

impl<'a> HeldLink<'a> {
    fn new(shared: &'a crate::service::Shared, id: rdx_guest::LinkId) -> Self {
        Self {
            shared,
            id: Some(id),
        }
    }

    fn disarm(&mut self) -> rdx_guest::LinkId {
        self.id.take().expect("held link not yet disarmed")
    }
}

impl Drop for HeldLink<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            self.shared.links.turn_off(id);
        }
    }
}

/// The grant, the setting, the handshake, the owner's sessions and the screen, in that order.
/// The browser is told it is in only once the screen is taken and its session held as a link
/// until the grant's allowance.
async fn admit(
    shared: &crate::service::Shared,
    keys: Keys<'_>,
    grant_bytes: &[u8],
    write: &mut Write,
    read: &mut Read,
    texts: &mut SeatTexts,
) -> Result<Admitted, WebRefusal> {
    let config = keys.config;
    let now = SystemTime::now();
    let this = this_host(config, keys.host_public);
    let grant =
        WebGrant::verify(grant_bytes, &config.grant_key, this, now).map_err(WebRefusal::Grant)?;
    if !is_enabled(&config.enabled).await {
        return Err(WebRefusal::Off);
    }
    take_once(&shared.seen_grants, &grant, now)?;
    // Message 1 first: it shows the page holds the grant's browser key, and only then may it
    // try a password. Its own key is not needed to open it.
    let message = recv_seat(read, texts)
        .await
        .map_err(|()| WebRefusal::Handshake)?;
    let web_keys = WebKeys {
        own_private: &config.host_private,
        peer_public: grant.browser_key(),
        psk: &NO_PASSWORD,
        grant: grant_bytes,
    };
    let opened = WebOpened::open(&message, web_keys).map_err(|_| WebRefusal::Handshake)?;
    let psk = crate::web_password::check(
        &config.password,
        grant_bytes,
        opened.request(),
        write,
        read,
        texts,
    )
    .await?;
    // The exchange can take a while: a setting turned off or an account changed meanwhile
    // admits nobody.
    if !is_enabled(&config.enabled).await {
        return Err(WebRefusal::Off);
    }
    let mut session = [0u8; 32];
    getrandom::getrandom(&mut session).map_err(|_| WebRefusal::Handshake)?;
    let web_mic = shared.web_mic.load(std::sync::atomic::Ordering::Acquire);
    let capabilities = HOST_CAP_VIEWPORT
        | rdx_guest::HOST_CAP_DIRECT_P2P
        | rdx_guest::HOST_CAP_CODECS
        | rdx_guest::HOST_CAP_DATAGRAM_INPUT
        | rdx_guest::HOST_CAP_DATAGRAM_NACK
        | if web_mic {
            rdx_guest::HOST_CAP_DATAGRAM_MIC
        } else {
            0
        }
        | if cfg!(feature = "webrtc-p2p") {
            rdx_guest::HOST_CAP_WEBRTC_P2P
        } else {
            0
        };
    let hello = HostHello::with_capabilities(shared.instance.clone(), session, capabilities);
    let (answering, reply) = opened
        .answer(&psk, &hello)
        .map_err(|_| WebRefusal::Handshake)?;
    send_bin(write, reply)
        .await
        .map_err(|()| WebRefusal::Handshake)?;
    let proof = recv_seat(read, texts)
        .await
        .map_err(|()| WebRefusal::Handshake)?;
    // What the page asked for does not narrow it: a web session has full input, as the spec
    // says, and the pipe gives it. Its initial viewport, if sent, sizes frame 0.
    let (mut channel, asked) = answering
        .confirm(&proof)
        .map_err(|_| WebRefusal::Handshake)?;
    if (shared.owner_session)() {
        return Err(WebRefusal::OwnerSession);
    }
    let taken = match shared.screen.try_take() {
        Ok(seat) => {
            hold(shared, &grant).map(|(link, watch)| (seat, HeldLink::new(shared, link), watch))
        }
        Err(Taken::Busy) => Err(WebRefusal::Busy),
        Err(Taken::Unavailable) => Err(WebRefusal::ScreenFailed),
    };
    let answer = match &taken {
        Ok(_) => GuestAnswer::Accepted { input: true },
        Err(WebRefusal::ScreenFailed) => GuestAnswer::Unavailable,
        Err(_) => GuestAnswer::Busy,
    };
    let sealed = channel.seal(&answer.bytes());
    let sent = match sealed {
        Ok(sealed) => send_bin(write, sealed).await.is_ok(),
        Err(_) => false,
    };
    let (seat, mut held, watch) = match (taken, sent) {
        (Ok(admitted), true) => admitted,
        (Ok(_), false) => return Err(WebRefusal::Handshake),
        (Err(refusal), _) => return Err(refusal),
    };
    let link = held.disarm();
    Ok(Admitted {
        channel,
        seat,
        link,
        watch,
        viewport: asked.viewport,
        codecs: asked.codecs,
        mic: web_mic,
    })
}

/// Takes a grant once in the service's record of the grants it took.
fn take_once(
    seen: &std::sync::Mutex<SeenGrants>,
    grant: &WebGrant,
    now: SystemTime,
) -> Result<(), WebRefusal> {
    let mut seen = seen.lock().map_err(|_| WebRefusal::Handshake)?;
    seen.take(grant, now).map_err(WebRefusal::Grant)
}

/// Holds a web session as a link of its own until the grant's allowance. A host whose links are
/// full is busy.
fn hold(
    shared: &crate::service::Shared,
    grant: &WebGrant,
) -> Result<(rdx_guest::LinkId, crate::links::LinkWatch), WebRefusal> {
    let id = GuestLink::mint().map_err(|_| WebRefusal::Busy)?.id();
    let now = (shared.clock)();
    shared
        .links
        .hold_web(id, now, grant.allowance())
        .map_err(|_| WebRefusal::Busy)?;
    match shared.links.watch(id, Arc::clone(&shared.clock)) {
        Some(watch) => Ok((id, watch)),
        None => {
            shared.links.turn_off(id);
            Err(WebRefusal::Busy)
        }
    }
}

/// One admitted web session, until it ends. `None` when the standby was stopped.
async fn session(
    shared: &Arc<crate::service::Shared>,
    config: &WebConfig,
    admitted: Admitted,
    socket: (Write, Read),
    texts: SeatTexts,
    stop: &mut watch::Receiver<bool>,
    emit: &impl Fn(WebEvent),
) -> Option<SessionEnd> {
    let Admitted {
        channel,
        seat,
        link: id,
        watch,
        viewport,
        codecs,
        mic: admitted_mic,
    } = admitted;
    // Full input, as the spec promises a web session: the pointer and, on a desktop that applies
    // them, the keys.
    let mut pipe = GuestPipe::web(
        channel, socket, watch, true, true, viewport, codecs, seat, texts,
    );
    // A stop turns the session's link off, which ends the session at once.
    let stopper = {
        let shared = Arc::clone(shared);
        let mut stop = stop.clone();
        tokio::spawn(async move {
            let _ = stop.wait_for(|stopped| *stopped).await;
            shared.links.turn_off(id);
        })
    };
    let mut datagrams = DatagramRecord::new((shared.clock)().mono);
    let lane = LaneLend::web_connect(
        &mut datagrams,
        &config.relay,
        Arc::clone(&shared.direct_p2p),
    );
    let sound = is_enabled(&config.sound).await;
    let mic = admitted_mic && shared.web_mic.load(std::sync::atomic::Ordering::Acquire);
    let outcome = share(
        &mut pipe,
        &shared.desktop,
        sound,
        mic,
        &shared.owner_session,
        (None, Some(lane)),
        |_| emit(WebEvent::Admitted),
    )
    .await;
    drop(pipe);
    stopper.abort();
    shared.links.turn_off(id);
    let end = match outcome {
        Ok((end, _)) => end,
        Err(NotBegun::Ended(_)) => SessionEnd::LinkOff,
        Err(NotBegun::OwnerSession) => SessionEnd::OwnerSession,
        Err(NotBegun::ScreenFailed) => SessionEnd::ScreenFailed,
    };
    if end == SessionEnd::ScreenFailed {
        shared.screen.fail();
    }
    emit(WebEvent::SessionEnded(end));
    (!*stop.borrow()).then_some(end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_id_is_spelled_as_the_relay_reads_it() {
        let id = [
            0xff, 0xee, 0xdd, 0xcc, 0xbb, 0xaa, 0x99, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22,
            0x11, 0x00,
        ];
        assert_eq!(host_id_text(&id), "ffeeddcc-bbaa-9988-7766-554433221100");
    }

    #[tokio::test]
    async fn web_connect_defaults_web_mic_false_and_gates_host_cap_datagram_mic() {
        use std::net::SocketAddr;
        use std::sync::atomic::Ordering;
        use std::time::{Duration, SystemTime, UNIX_EPOCH};

        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
        use ed25519_dalek::{Signer, SigningKey};
        use futures_util::{SinkExt, StreamExt};
        use rdx_guest::{
            accept, guest::Dial, web_keypair, FrameReader, FrameStep, GuestAnswer, GuestRequest,
            Media, MicAudio, MicRequest, MicState, Picture, Pointer, WebKeys, NO_PASSWORD,
            OFFERS_EXT_MICROPHONE,
        };
        use tokio_tungstenite::{
            connect_async,
            tungstenite::{client::IntoClientRequest, Message},
        };

        use crate::{
            no_password, system_clock, DesktopFault, GuestService, MicFeed, MicSink, ServiceConfig,
            SharedDesktop, Splice,
        };

        struct DummyMicSink;
        impl MicSink for DummyMicSink {
            fn on_request(&mut self, _: MicRequest) -> Option<MicState> {
                None
            }
            fn on_audio(&mut self, _: MicAudio) {}
        }
        struct MicDesktop;
        impl SharedDesktop for MicDesktop {
            fn begin(&mut self) -> Result<(), DesktopFault> {
                Ok(())
            }
            fn picture(&mut self) -> Result<Option<Picture>, DesktopFault> {
                Ok(Some(Picture {
                    width: 16,
                    height: 16,
                    rgba: vec![0x80; 16 * 16 * 4],
                }))
            }
            fn point(&mut self, _: Pointer, _: (u16, u16)) -> Result<(), DesktopFault> {
                Ok(())
            }
            fn end(&mut self) {}
            fn mic(&mut self) -> Option<MicFeed> {
                Some(MicFeed::new(Box::new(DummyMicSink)))
            }
        }

        let signer = SigningKey::from_bytes(&[9; 32]);
        let holder = [0x11u8; 16];
        let host_id = [0x22u8; 16];
        let channel = if rdx_protocol::CHANNEL == "development" {
            1u8
        } else {
            2u8
        };
        let sign_body = |mut body: Vec<u8>| {
            let sig = signer.sign(&body);
            body.extend_from_slice(&sig.to_bytes());
            body
        };

        async fn handshake(
            set_enabled: Option<bool>,
            signer: &SigningKey,
            holder: [u8; 16],
            host_id: [u8; 16],
            channel: u8,
            sign_body: &impl Fn(Vec<u8>) -> Vec<u8>,
        ) -> (bool, bool, u16) {
            let splice = Splice::bind_web(
                SocketAddr::from(([127, 0, 0, 1], 0)),
                None,
                signer.verifying_key(),
            )
            .await
            .expect("bind web splice");
            let config = ServiceConfig {
                plan_key: SigningKey::from_bytes(&[0x33; 32]).verifying_key(),
                clock: system_clock(),
                owner_session: Arc::new(|| false),
                host_name: String::new(),
            };
            let (service, _events) =
                GuestService::start(config, Box::new(MicDesktop)).expect("service");
            let initial_flag = service.web_mic().load(Ordering::Acquire);
            if let Some(allow) = set_enabled {
                service.set_web_mic(allow);
            }
            let (host_private, host_public) = web_keypair().expect("host keys");
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_secs();
            let mut seat_body = b"RDX-WEB-SEAT/1\0\0".to_vec();
            seat_body.push(channel);
            seat_body.extend_from_slice(&holder);
            seat_body.extend_from_slice(&host_id);
            seat_body.extend_from_slice(&(now + 600).to_be_bytes());
            let seat = URL_SAFE_NO_PAD.encode(sign_body(seat_body));

            let web = WebConfig {
                relay: format!("ws://{}", splice.local_addr()),
                holder,
                host_id,
                host_private,
                grant_key: signer.verifying_key(),
                seat: Arc::new(move || Some(seat.clone())),
                enabled: Arc::new(|| true),
                sound: Arc::new(|| false),
                password: no_password(),
            };
            let (handle, web_events) = service.serve_web(web).expect("serve_web");
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            loop {
                match web_events.try_recv() {
                    Ok(WebEvent::Waiting) => break,
                    Ok(_) => {}
                    Err(std::sync::mpsc::TryRecvError::Empty) => {
                        assert!(tokio::time::Instant::now() < deadline, "web never waited");
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        panic!("web events closed")
                    }
                }
            }

            let (browser_private, browser_public) = web_keypair().expect("browser keys");
            let mut grant_body = b"RDX-WEB-GRANT/1\0".to_vec();
            grant_body.push(channel);
            grant_body.push(1);
            grant_body.extend_from_slice(&holder);
            grant_body.extend_from_slice(&host_id);
            grant_body.extend_from_slice(&host_public);
            grant_body.extend_from_slice(&browser_public);
            grant_body.extend_from_slice(&[0x44; 16]);
            grant_body.extend_from_slice(&(now + 60).to_be_bytes());
            grant_body.extend_from_slice(&3600u32.to_be_bytes());
            let grant = sign_body(grant_body);

            let url = format!(
                "ws://{}/w/{}?side=guest",
                splice.local_addr(),
                host_id_text(&host_id)
            );
            let (mut socket, _) = connect_async(url.into_client_request().unwrap())
                .await
                .expect("connect");
            socket
                .send(Message::Binary(grant.clone().into()))
                .await
                .expect("send grant");
            let (dial, msg1) = Dial::start_web(WebKeys {
                own_private: &browser_private,
                peer_public: &host_public,
                psk: &NO_PASSWORD,
                grant: &grant,
            })
            .expect("start_web");
            socket
                .send(Message::Binary(msg1.into()))
                .await
                .expect("msg1");
            let msg2 = loop {
                if let Some(Ok(Message::Binary(bytes))) = socket.next().await {
                    break bytes.to_vec();
                }
            };
            let (mut channel_enc, hello, msg3) =
                dial.finish(&msg2, GuestRequest::new(true)).expect("finish");
            let cap_mic = hello.supports_datagram_mic();
            socket
                .send(Message::Binary(msg3.into()))
                .await
                .expect("msg3");
            let answer_bytes = loop {
                if let Some(Ok(Message::Binary(bytes))) = socket.next().await {
                    break bytes.to_vec();
                }
            };
            let _ = GuestAnswer::read(&channel_enc.open(&answer_bytes).expect("open answer"))
                .expect("answer");
            let mut reader = FrameReader::default();
            let offer_ext = loop {
                if let Some(Ok(Message::Binary(bytes))) = socket.next().await {
                    let plain = channel_enc.open(&bytes).expect("open");
                    if let FrameStep::Media(Media::OfferExt(bits)) =
                        accept(&mut reader, &plain).expect("accept")
                    {
                        break bits;
                    }
                }
            };
            drop(socket);
            drop(handle);
            service.stop();
            (initial_flag, cap_mic, offer_ext)
        }

        // Default (unset): fail-closed false, omitting BOTH HOST_CAP_DATAGRAM_MIC and OFFERS_EXT_MICROPHONE.
        let (default_flag, default_cap_mic, default_ext) =
            handshake(None, &signer, holder, host_id, channel, &sign_body).await;
        assert!(
            !default_flag,
            "GuestService web_mic must default fail-closed false"
        );
        assert!(
            !default_cap_mic,
            "HostHello must omit HOST_CAP_DATAGRAM_MIC when web_mic is false"
        );
        assert_eq!(
            default_ext & OFFERS_EXT_MICROPHONE,
            0,
            "OfferExt must omit OFFERS_EXT_MICROPHONE when web_mic is false"
        );

        // Explicitly enabled: advertises BOTH HOST_CAP_DATAGRAM_MIC and OFFERS_EXT_MICROPHONE.
        let (_, enabled_cap_mic, enabled_ext) =
            handshake(Some(true), &signer, holder, host_id, channel, &sign_body).await;
        assert!(
            enabled_cap_mic,
            "HostHello must advertise HOST_CAP_DATAGRAM_MIC when web_mic is true"
        );
        assert_ne!(
            enabled_ext & OFFERS_EXT_MICROPHONE,
            0,
            "OfferExt must include OFFERS_EXT_MICROPHONE when web_mic is true"
        );
    }
}
