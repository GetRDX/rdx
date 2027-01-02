use crate::{
    access::{
        watch::{AccessWatch, Vouching},
        AccessEnd, GrantedPolicy,
    },
    clipboard::{ClipboardMessage, MAX_ENCODED_FRAME},
    connection::{AuthorizedConnection, ConnectionIdentity, PeerIdentity, Verdict},
    mode::{
        BindingParts, DesktopRequest, DirectBinding, EndReason, Features, HostKey, Transport,
        FEATURE_APP_WINDOW, FEATURE_AUDIO, FEATURE_CLIPBOARD, FEATURE_CURSOR, FEATURE_DISPLAYS,
        FEATURE_MICROPHONE, FEATURE_QUALITY, FEATURE_STILLS, FEATURE_VIEWPORT,
    },
    peer_name::Report,
    still::{self, StillMessage},
    tailscale::{
        local::{reader::PathReader, PeerPath},
        Authority, PeerPlatform,
    },
    Error, HostInstance, Role,
};
use rdx_input::{
    app_window::{KIND_APP_ICON, KIND_APP_OPEN, KIND_APP_WINDOW_SIZE, KIND_APP_WINDOW_STATE},
    audio::KIND_AUDIO_STATE,
    displays::{KIND_DISPLAY_READY, KIND_DISPLAY_SELECT, KIND_DISPLAY_STATE},
    mic::{KIND_MIC_REQUEST, KIND_MIC_STATE},
    quality::{KIND_QUALITY_REQUEST, KIND_QUALITY_STATE},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    net::{IpAddr, SocketAddr},
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    sync::{mpsc, oneshot, watch, OwnedSemaphorePermit, Semaphore},
    task::JoinHandle,
    time::{timeout, timeout_at, Instant},
};

const VERSION: u8 = 1;
const MAX_FRAME: usize = 512 * 1024;
const HANDSHAKE_DEADLINE: Duration = Duration::from_secs(5);
const FRAME_DEADLINE: Duration = Duration::from_secs(10);
const CLOSE_DEADLINE: Duration = Duration::from_millis(250);

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Signal {
    Offer {
        sdp: String,
    },
    Answer {
        sdp: String,
    },
    Ice {
        mid: String,
        mline: i32,
        candidate: String,
    },
    Disconnect,
    Clipboard {
        message: ClipboardMessage,
    },
    /// One DM control message of a `direct` session, 12 to 128 bytes, as base64.
    Direct {
        #[serde(with = "message_encoding")]
        message: Vec<u8>,
    },
    /// One reliable-ordered RDXI control message of a `direct` session, 6 to 12313 bytes, as
    /// base64.
    Control {
        #[serde(with = "message_encoding")]
        message: Vec<u8>,
    },
    /// Why the host ends a `direct` session: its last frame.
    Ended {
        reason: EndReason,
    },
    /// One message of a still (`crate::still`), only on a `direct` session that settled
    /// `stills`, and only from the end whose message it is.
    Still {
        message: StillMessage,
    },
}

/// How many `direct` signals may wait to be written at once.
pub const DIRECT_QUEUE: usize = 4;
/// How many `control` signals may wait to be written at once.
pub const CONTROL_QUEUE: usize = 8;
/// The longest message a `direct` signal carries: any DM control message.
pub const MAX_DIRECT_MESSAGE: usize = 128;
/// The longest message a `control` signal carries: one cursor SHAPE chunk.
pub const MAX_CONTROL_MESSAGE: usize = 12313;
/// The shortest message a `direct` signal carries: the prefix every DM control message has.
const MIN_DIRECT_MESSAGE: usize = 12;
/// The shortest message a `control` signal carries: `RDXI`, the wire version and a kind.
const MIN_CONTROL_MESSAGE: usize = 6;
/// What every message of a `direct` or `control` signal begins with: `RDXI` and wire version
/// 1. The kind byte follows.
const RDXI_PREFIX: &[u8] = b"RDXI\x01";
/// The DM control kinds a `direct` signal carries, each with the end that sends it. A kind
/// that is not here is carried by no session: the input grant (0x80) rides UDP, and a later
/// kind adds its row.
const DIRECT_KINDS: &[(u8, Role)] = &[
    // DM_OFFER and DM_STATE.
    (0x42, Role::Viewer),
    (0x43, Role::Viewer),
    // DM_ANSWER, DM_HOST_STATE and DM_PATHS.
    (0x85, Role::Host),
    (0x86, Role::Host),
    (0x87, Role::Host),
];
/// The RDXI control kinds a `control` signal carries: each with the end that sends it and
/// the feature both ends must have settled on at admission. A kind that is not here is
/// carried by no session, whatever was negotiated, so a later kind adds its row.
const CONTROL_KINDS: &[(u8, Role, &str)] = &[
    // MODE: the viewer chooses who draws the cursor.
    (0x40, Role::Viewer, FEATURE_CURSOR),
    // VIEWPORT: the display area the host captures at.
    (0x41, Role::Viewer, FEATURE_VIEWPORT),
    // HELLO, SHAPE, SELECT and DEFAULT: the host's cursor relay.
    (0x81, Role::Host, FEATURE_CURSOR),
    (0x82, Role::Host, FEATURE_CURSOR),
    (0x83, Role::Host, FEATURE_CURSOR),
    (0x84, Role::Host, FEATURE_CURSOR),
    // QUALITY_REQUEST: the viewer's settings and receive report.
    (KIND_QUALITY_REQUEST, Role::Viewer, FEATURE_QUALITY),
    // QUALITY_STATE: what the host's policy has in force.
    (KIND_QUALITY_STATE, Role::Host, FEATURE_QUALITY),
    // AUDIO_STATE: whether the host sends the session's sound.
    (KIND_AUDIO_STATE, Role::Host, FEATURE_AUDIO),
    // DISPLAY_SELECT: the display the viewer asks for.
    (KIND_DISPLAY_SELECT, Role::Viewer, FEATURE_DISPLAYS),
    // DISPLAY_READY: the picture generation the viewer now shows.
    (KIND_DISPLAY_READY, Role::Viewer, FEATURE_DISPLAYS),
    // DISPLAY_STATE: the host's displays and the one it shows.
    (KIND_DISPLAY_STATE, Role::Host, FEATURE_DISPLAYS),
    // APP_OPEN: the application the viewer asks the host to open.
    (KIND_APP_OPEN, Role::Viewer, FEATURE_APP_WINDOW),
    // APP_WINDOW_SIZE: the size in points the viewer asks for the window.
    (KIND_APP_WINDOW_SIZE, Role::Viewer, FEATURE_APP_WINDOW),
    // APP_WINDOW_STATE: the window's size, title and phase.
    (KIND_APP_WINDOW_STATE, Role::Host, FEATURE_APP_WINDOW),
    // APP_ICON: a chunk of the application's icon, only to a viewer that said it reads them.
    (KIND_APP_ICON, Role::Host, FEATURE_APP_WINDOW),
    // MIC_REQUEST: the viewer asks to start, stop or PTT-gate reverse microphone audio.
    (KIND_MIC_REQUEST, Role::Viewer, FEATURE_MICROPHONE),
    // MIC_STATE: the host's virtual microphone availability and active state.
    (KIND_MIC_STATE, Role::Host, FEATURE_MICROPHONE),
];
/// How many `direct` signals, how many `control` signals and how many still signals a host
/// takes from its peer in one second. One more of any ends the session.
#[cfg(feature = "host")]
const SIGNALS_PER_SECOND: usize = 32;

/// What a session's signals go by: what admission settled, and which end of it this is.
#[derive(Clone)]
struct Carried {
    transport: Transport,
    features: Features,
    /// Which end of the session this computer is. None for a session made by the older
    /// handshake, which is always `webrtc` and whose signals are the same both ways.
    end: Option<Role>,
    /// Whether the session was let in by a pairing, over LAN.
    is_lan: bool,
}

impl Carried {
    /// What a session of the older handshake goes by, which negotiated nothing.
    fn nothing_negotiated() -> Self {
        Self {
            transport: Transport::Webrtc,
            features: Features::default(),
            end: None,
            is_lan: false,
        }
    }

    /// The end that sends what this end receives.
    fn peer(&self) -> Option<Role> {
        self.end.map(|end| match end {
            Role::Host => Role::Viewer,
            Role::Viewer => Role::Host,
        })
    }

    /// Whether `sender` may put the RDXI control kind `kind` in a `control` signal.
    fn carries_control(&self, kind: u8, sender: Role) -> bool {
        CONTROL_KINDS.iter().any(|(known, end, feature)| {
            *known == kind && *end == sender && self.features.contains(feature)
        })
    }
}

/// The kind byte of an RDXI version 1 message. None for bytes that are no such message.
fn rdxi_kind(message: &[u8]) -> Option<u8> {
    message.strip_prefix(RDXI_PREFIX)?.first().copied()
}

/// Whether `sender` may put the DM control kind `kind` in a `direct` signal.
fn carries_direct(kind: u8, sender: Role) -> bool {
    DIRECT_KINDS.contains(&(kind, sender))
}

mod message_encoding {
    use super::MAX_CONTROL_MESSAGE;
    use base64::{engine::general_purpose::STANDARD, Engine};
    use serde::{de::Error, Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let encoded = String::deserialize(deserializer)?;
        if encoded.len() > MAX_CONTROL_MESSAGE.div_ceil(3) * 4 {
            return Err(D::Error::custom("signal message exceeds limit"));
        }
        let bytes = STANDARD
            .decode(&encoded)
            .map_err(|_| D::Error::custom("invalid signal message encoding"))?;
        // One message has one encoding, as a clipboard chunk has.
        if STANDARD.encode(&bytes) != encoded {
            return Err(D::Error::custom("invalid signal message encoding"));
        }
        Ok(bytes)
    }
}

impl Signal {
    /// Whether `sender` may send this signal in a session that goes by `carried`. A `direct`
    /// session carries no `Offer`, `Answer` or `Ice`, and only a `direct` session carries
    /// `Direct`, `Control` and `Ended`. The checks of a message stop at what the session
    /// itself can know: its length, that it is an RDXI message, and that its kind is one the
    /// sender may send. What the message says is for whoever takes it.
    fn validate(&self, carried: &Carried, sender: Option<Role>) -> Result<(), Error> {
        let is_direct = carried.transport == Transport::Direct;
        let valid = match self {
            Self::Offer { sdp } | Self::Answer { sdp } => {
                !is_direct && !sdp.is_empty() && sdp.len() <= 256 * 1024 && !sdp.contains('\0')
            }
            Self::Ice {
                mid,
                mline,
                candidate,
            } => {
                !is_direct
                    && mid.len() <= 256
                    && !mid.contains(['\0', '\r', '\n'])
                    && *mline >= 0
                    && !candidate.is_empty()
                    && candidate.len() <= 8192
                    && !candidate.contains(['\0', '\r', '\n'])
            }
            Self::Disconnect => true,
            Self::Clipboard { message } => {
                if is_direct && !carried.features.contains(FEATURE_CLIPBOARD) {
                    return Err(Error::InvalidProtocol);
                }
                return message.validate();
            }
            Self::Direct { message } => {
                let has_length = (MIN_DIRECT_MESSAGE..=MAX_DIRECT_MESSAGE).contains(&message.len());
                let kind = rdxi_kind(message).zip(sender);
                is_direct
                    && has_length
                    && kind.is_some_and(|(kind, sender)| carries_direct(kind, sender))
            }
            Self::Control { message } => {
                let has_length =
                    (MIN_CONTROL_MESSAGE..=MAX_CONTROL_MESSAGE).contains(&message.len());
                let kind = rdxi_kind(message).zip(sender);
                is_direct
                    && has_length
                    && kind.is_some_and(|(kind, sender)| carried.carries_control(kind, sender))
            }
            Self::Still { message } => {
                let is_settled = is_direct && carried.features.contains(FEATURE_STILLS);
                if !is_settled || sender != Some(message.sender()) {
                    return Err(Error::InvalidProtocol);
                }
                return message.validate();
            }
            // Only a host ends a session with a word, and only a session that joined over
            // LAN can have ended because LAN hosting was turned off.
            Self::Ended { reason } => {
                is_direct
                    && sender == Some(Role::Host)
                    && (*reason != EndReason::LanHostingOff || carried.is_lan)
            }
        };
        if valid {
            Ok(())
        } else {
            Err(Error::InvalidProtocol)
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Handshake {
    Hello {
        version: u8,
        session: [u8; 32],
        host_node: String,
        client_node: String,
    },
    Acknowledge {
        version: u8,
        session: [u8; 32],
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope<S = Signal> {
    version: u8,
    session: [u8; 32],
    sequence: u64,
    signal: S,
}

const QUEUE_CAPACITY: usize = 16;
const INBOUND_CAPACITY: usize = 128;
const INBOUND_BYTES: usize = 1024 * 1024;
/// What the session holds of still signals not yet taken, beside (never inside) what it holds
/// of every other kind: a still's chunks that wait for their receiver leave the others their
/// whole room. A still signal is at most `still::MAX_ENCODED_FRAME`.
const STILL_INBOUND_BYTES: usize = 512 * 1024;
const STILL_INBOUND_CAPACITY: usize = 32;

/// What a host says once, in its own output, of a Tailscale address of its computer that
/// another program holds ([`TailnetListener::newly_held`]). Windows also refuses a port in a
/// range it keeps reserved (as Hyper-V and WinNAT do) with the error a socket that holds the
/// address for itself alone gives, so the sentence there names both.
#[cfg(feature = "host")]
pub fn held_address_notice(address: SocketAddr) -> String {
    if cfg!(windows) {
        format!(
            "RDX could not listen on {address}: another program on this computer holds it, or Windows keeps its port reserved. RDX keeps trying."
        )
    } else {
        format!(
            "RDX could not listen on {address}: another program on this computer holds it. RDX keeps trying."
        )
    }
}

#[cfg(feature = "host")]
pub struct TailnetRefresh(Vec<std::net::IpAddr>);

#[cfg(feature = "host")]
pub struct TailnetListener {
    sockets: crate::listeners::Listeners,
    authority: Authority,
    /// Which of the two the local Tailscale is asked through while this stays bound.
    source: crate::TailscaleSource,
    admissions: crate::admission::Admissions,
    failed_refreshes: u32,
}

#[cfg(feature = "host")]
impl TailnetListener {
    pub async fn bind(port: u16) -> Result<Self, Error> {
        let (authority, source) = Authority::discover_with_source().await?;
        let local = authority.local().await?;
        if local
            .addresses
            .iter()
            .any(|ip| crate::PublicAddress::from_ip(*ip).is_err())
        {
            return Err(Error::Unauthorized);
        }
        let sockets = crate::listeners::Listeners::bind_available(local.addresses, port)
            .map_err(|_| Error::Io)?;
        Ok(Self {
            sockets,
            authority,
            source,
            admissions: Default::default(),
            failed_refreshes: 0,
        })
    }

    /// Which of the two this listener asks the local Tailscale through: the choice of the
    /// lookup at its bind, kept until it is dropped.
    pub fn tailscale_source(&self) -> crate::TailscaleSource {
        self.source
    }

    /// Ticks from the local Tailscale this listener asks, for as long as the returned value
    /// is kept. A tick is a reason to ask for this computer's addresses again now
    /// ([`Self::refresh_request`]) and nothing else: it carries no address and no state, and
    /// a host that gets none reconciles by its own clock as before.
    pub fn changes(&self) -> crate::Changes {
        self.authority.changes()
    }

    pub fn has_live_changes(&self) -> bool {
        matches!(self.source, crate::TailscaleSource::Api)
    }

    pub fn refresh_request(
        &self,
    ) -> impl std::future::Future<Output = Result<TailnetRefresh, Error>> + Send + 'static {
        let authority = self.authority.clone();
        async move {
            let local = authority.local().await?;
            if local
                .addresses
                .iter()
                .any(|ip| crate::PublicAddress::from_ip(*ip).is_err())
            {
                return Err(Error::Unauthorized);
            }
            Ok(TailnetRefresh(local.addresses))
        }
    }
    pub fn apply_refresh(&mut self, refresh: TailnetRefresh, port: u16) -> Result<(), Error> {
        let old = self.sockets.bound_addrs().map_err(|_| Error::Io)?;
        if old.iter().any(|address| !refresh.0.contains(&address.ip())) {
            self.cancel_admissions();
        }
        self.sockets.reconcile(refresh.0, port);
        self.failed_refreshes = 0;
        Ok(())
    }

    /// Records a failed identity poll. A definitive "not usable" answer, or
    /// repeated failures, withdraw the listener (Err); a lone timeout keeps it.
    /// No established session is ended here either way: a host's watch over each
    /// keeps its own count of the re-checks that went unanswered.
    pub fn refresh_failed(&mut self, error: Error) -> Result<(), Error> {
        self.failed_refreshes = self.failed_refreshes.saturating_add(1);
        if error == Error::Unauthorized
            || self.failed_refreshes >= crate::endpoints::REFRESH_FAILURES_BEFORE_WITHDRAWAL
        {
            return Err(error);
        }
        Ok(())
    }

    /// Records that a refresh which was asked for because of a tick
    /// ([`Self::changes`]) failed. One that got no answer says nothing, as an extra
    /// look of a session's watch that got none says nothing: it does not count toward
    /// the failures that withdraw the listener, and does not start their count again,
    /// so ticks cannot bring three failures together where the timed refreshes would
    /// have been seconds apart. A definitive "not usable" answer is an answer whatever
    /// asked for it, and withdraws the listener (Err).
    pub fn tick_refresh_failed(&mut self, error: Error) -> Result<(), Error> {
        if error == Error::Unauthorized {
            return Err(error);
        }
        Ok(())
    }

    /// Delay before the next attempt to bind after `failures` consecutive
    /// failed attempts.
    pub fn bind_retry_delay(failures: u32) -> Duration {
        crate::endpoints::tailnet_bind_retry(failures)
    }
    pub fn cancel_admissions(&mut self) {
        self.admissions = Default::default();
    }

    pub fn preferred_addr(&self) -> Result<SocketAddr, Error> {
        self.sockets.preferred_addr().map_err(|_| Error::Io)
    }

    pub fn bound_addrs(&self) -> Result<Vec<SocketAddr>, Error> {
        self.sockets.bound_addrs().map_err(|_| Error::Io)
    }

    /// This computer's Tailscale addresses that another socket holds and that this listener
    /// did not give yet, each at the port it was asked to listen on. None of them is among
    /// [`Self::bound_addrs`]: they are tried again with the others' backoff, and one is given
    /// again only after it was bound or went away. Whatever holds it is not this host.
    pub fn newly_held(&mut self) -> Vec<SocketAddr> {
        self.sockets.newly_held()
    }

    /// The next request of a peer this host let in. Its answers carry no key: a viewer that
    /// pinned this host's key believes it no more ([`Self::admit_next_signed`]).
    pub async fn admit_next(
        &mut self,
        instance: &crate::HostInstance,
    ) -> Result<crate::AuthenticatedIntent, Error> {
        self.admissions
            .next(&self.sockets, &self.authority, instance, None)
            .await
    }

    /// The next request of a peer this host let in, whose answers over Tailscale are signed
    /// with `identity` where the request names a nonce: what a viewer believes this host by
    /// besides its own check of the computer.
    #[cfg(feature = "experimental-lan")]
    pub async fn admit_next_signed(
        &mut self,
        instance: &crate::HostInstance,
        identity: Option<&crate::lan::HostIdentity>,
    ) -> Result<crate::AuthenticatedIntent, Error> {
        self.admissions
            .next(&self.sockets, &self.authority, instance, identity)
            .await
    }

    /// Takes the next connection without admission's own handshake. `role` says which end of
    /// the session this computer is, whichever end connects: one that shares its desktop
    /// passes [`Role::Host`], and the peer then needs what any viewer of a host needs.
    pub async fn accept(&self, role: Role) -> Result<Session, Error> {
        let (stream, _) = self.sockets.accept().await.map_err(|_| Error::Io)?;
        stream.set_nodelay(true).map_err(|_| Error::Io)?;
        let until = Instant::now() + HANDSHAKE_DEADLINE;
        let verdict = AuthorizedConnection::tailscale(stream, &self.authority, until, role).await?;
        Session::greet(verdict).await
    }
}

/// An admitted signaling connection. The encrypted transport remains owned here.
/// Tailscale uses actual-socket same-owner checks, which a host repeats together with
/// its access rule for as long as the session lasts: the session ends as unauthorized
/// once the device it let in may no longer stay, or once nothing has said for too long
/// that it may. Experimental LAN uses a pinned
/// TLS connection and a live, locally revocable approval lease.
/// A cancelled send invalidates the session; receive retains partial frames.
pub struct Session {
    identity: ConnectionIdentity,
    peer_platform: Option<PeerPlatform>,
    viewer_name: Report,
    /// The address at the other end of the signaling socket, where a socket says one.
    peer_ip: Option<IpAddr>,
    carried: Carried,
    host_key: Option<HostKey>,
    /// The hosting instance the session was admitted to. None without admission's exchange.
    instance: Option<HostInstance>,
    /// The exporter value of the session's own TLS connection. None over Tailscale.
    #[cfg(feature = "experimental-lan")]
    exporter: Option<[u8; 32]>,
    session: [u8; 32],
    outbound: mpsc::Sender<Outbound>,
    direct_outbound: mpsc::Sender<Outbound>,
    control_outbound: mpsc::Sender<Outbound>,
    clipboard_outbound: mpsc::Sender<Outbound>,
    clipboard_written: Option<Wake>,
    still_outbound: mpsc::Sender<Outbound>,
    /// What is called each time a still signal was written ([`Session::wake_on_still_written`]).
    still_written: Option<Wake>,
    inbound: mpsc::Receiver<Inbound>,
    receipts: Arc<Semaphore>,
    direct_receipts: Arc<Semaphore>,
    control_receipts: Arc<Semaphore>,
    clipboard_receipts: Arc<Semaphore>,
    still_receipts: Arc<Semaphore>,
    /// Whether this host said that it is stopping. Only its disconnect follows that.
    has_said_stopped: bool,
    /// The word the host ended the session with, once its frame was read.
    ended_by_host: Arc<OnceLock<EndReason>>,
    failure: watch::Sender<Option<Error>>,
    closing: watch::Sender<bool>,
    writer: Option<JoinHandle<()>>,
    tasks: Vec<JoinHandle<()>>,
    /// The word of a host's watch that the Tailscale device it let in may stay. None on a
    /// viewer and over LAN.
    vouching: Option<Vouching>,
    granted_policy: Option<GrantedPolicy>,
    /// Where the path of a Tailscale session's peer is read from. None over LAN, where
    /// Tailscale has no part in the route, and for a session made on no runtime.
    path: Option<PathReader>,
    #[cfg(feature = "experimental-lan")]
    lease: Option<crate::lan::session::Lease>,
}

/// What admission settled for a session beyond who its two ends are.
pub(crate) struct Negotiated {
    pub transport: Transport,
    pub features: Features,
    /// The host's key that the acceptance of a `direct` session over Tailscale carried.
    pub host_key: Option<HostKey>,
    /// Which end of the session this computer is.
    pub end: Role,
    /// The hosting instance the session was admitted to.
    pub instance: HostInstance,
}

/// The receiving ends of a session's outbound lanes, in the order the writer takes them.
struct Lanes {
    /// `Disconnect`, a host's `Ended`, and in a `webrtc` session the peer's offer, answer
    /// and candidates.
    main: mpsc::Receiver<Outbound>,
    direct: mpsc::Receiver<Outbound>,
    control: mpsc::Receiver<Outbound>,
    clipboard: mpsc::Receiver<Outbound>,
    still: mpsc::Receiver<Outbound>,
}

impl Lanes {
    /// Everything that waits in the lanes below the first, in the order the writer would
    /// have taken it.
    fn waiting_below_main(&mut self) -> VecDeque<Outbound> {
        let mut waiting = VecDeque::new();
        let lanes = [
            &mut self.direct,
            &mut self.control,
            &mut self.clipboard,
            &mut self.still,
        ];
        for lane in lanes {
            while let Ok(write) = lane.try_recv() {
                waiting.push_back(write);
            }
        }
        waiting
    }
}

/// Why a session was ended for its peer's access, by what it rests on: the LAN approval, or
/// the word of a host's watch. None while that holds.
fn ended_for_access(
    vouching: Option<&Vouching>,
    #[cfg(feature = "experimental-lan")] lease: Option<&crate::lan::session::Lease>,
) -> Option<AccessEnd> {
    #[cfg(feature = "experimental-lan")]
    if let Some(lease) = lease {
        return lease.access_end();
    }
    vouching?.check().err()
}

/// What the writer of a host's `direct` session keeps to tell the peer why the session ended
/// for its access. The session writes that frame itself, as its last and at the moment it
/// fails: by then no caller can send anything. It is said only at the end of a frame, so a
/// session that ends while a frame is half written says nothing, and the peer then reads a
/// connection that closed.
#[cfg(feature = "host")]
struct Farewell {
    vouching: Option<Vouching>,
    #[cfg(feature = "experimental-lan")]
    lease: Option<crate::lan::session::Lease>,
    /// The claim to the last word of a LAN connection, whose socket is otherwise shut the
    /// moment its lease ends. Kept until the writer is done, said or not.
    #[cfg(feature = "experimental-lan")]
    last_word: Option<crate::connection::LastWord>,
}

#[cfg(feature = "host")]
impl Farewell {
    /// What the writer of a session over `stream` keeps, where the session is one that says
    /// why it ends: only a host does, and only in a `direct` session. A LAN connection's last
    /// word is claimed here, before anything can end the session.
    fn of(
        stream: &AuthorizedConnection,
        carried: &Carried,
        access: Option<&AccessWatch>,
    ) -> Option<Self> {
        let says_why = carried.transport == Transport::Direct && carried.end == Some(Role::Host);
        // Only a LAN connection has anything to keep of itself.
        #[cfg(not(feature = "experimental-lan"))]
        let _ = stream;
        says_why.then(|| Self {
            vouching: access.map(AccessWatch::vouching),
            #[cfg(feature = "experimental-lan")]
            lease: stream.lease(),
            #[cfg(feature = "experimental-lan")]
            last_word: stream.last_word(),
        })
    }

    /// Writes the `ended` frame for a session that failed as unauthorized and closes the
    /// writing side, within [`LAST_WORD`](crate::connection::LAST_WORD). A session that
    /// ended for anything else is told nothing here, and so is a peer that lost its
    /// identity. Nothing is written after the frame.
    async fn say(
        self,
        writer: &mut (impl AsyncWrite + Unpin),
        session: [u8; 32],
        sequence: u64,
        failure: Option<Error>,
    ) {
        if failure != Some(Error::Unauthorized) {
            return;
        }
        let end = ended_for_access(
            self.vouching.as_ref(),
            #[cfg(feature = "experimental-lan")]
            self.lease.as_ref(),
        );
        let Some(reason) = end.and_then(EndReason::for_access_end) else {
            return;
        };
        let frame = encode_packet(&Envelope {
            version: VERSION,
            session,
            sequence,
            signal: Signal::Ended { reason },
        });
        let Ok(frame) = frame else {
            return;
        };
        #[cfg(feature = "experimental-lan")]
        if let Some(last_word) = &self.last_word {
            last_word.speak();
        }
        let written = async {
            writer.write_all(&frame).await?;
            writer.flush().await?;
            writer.shutdown().await
        };
        // Best effort: a peer that does not take the frame in time reads a closed connection.
        let _ = timeout(crate::connection::LAST_WORD, written).await;
    }
}

/// What a session is made with beyond its two streams.
struct Wiring {
    carried: Carried,
    #[cfg(feature = "host")]
    farewell: Option<Farewell>,
}

struct Inbound {
    signal: Signal,
    /// Its bytes and its place in what the session holds, given back as it is taken.
    _room: (OwnedSemaphorePermit, OwnedSemaphorePermit),
}

/// The room of one kind of signal in what the session holds of signals not yet taken: bytes,
/// and a count of signals.
struct Room {
    bytes: Arc<Semaphore>,
    places: Arc<Semaphore>,
}

impl Room {
    fn new(bytes: usize, places: usize) -> Self {
        Self {
            bytes: Arc::new(Semaphore::new(bytes)),
            places: Arc::new(Semaphore::new(places)),
        }
    }

    /// Room for a signal of `size` bytes now, or none.
    fn try_take(&self, size: usize) -> Option<(OwnedSemaphorePermit, OwnedSemaphorePermit)> {
        let bytes = self
            .bytes
            .clone()
            .try_acquire_many_owned(size as u32)
            .ok()?;
        let place = self.places.clone().try_acquire_owned().ok()?;
        Some((bytes, place))
    }

    /// Room for a signal of `size` bytes, once there is some.
    async fn take(
        &self,
        size: usize,
    ) -> Result<(OwnedSemaphorePermit, OwnedSemaphorePermit), Error> {
        let bytes = self.bytes.clone().acquire_many_owned(size as u32).await;
        let place = self.places.clone().acquire_owned().await;
        Ok((
            bytes.map_err(|_| Error::Closed)?,
            place.map_err(|_| Error::Closed)?,
        ))
    }
}

struct Outbound {
    signal: Signal,
    deadline: Instant,
    completion: oneshot::Sender<Result<(), Error>>,
    /// Called once the write ended and its receipt can be seen through.
    written: Option<Wake>,
}

/// What a session calls from its writer, which must return at once.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

/// Completion of a bounded signaling write. Dropping a receipt before observing
/// its completion invalidates an open session, even if the write already completed.
pub struct SendReceipt {
    completion: oneshot::Receiver<Result<(), Error>>,
    failure: watch::Sender<Option<Error>>,
    closing: watch::Receiver<bool>,
    permit: Option<OwnedSemaphorePermit>,
    #[cfg(feature = "experimental-lan")]
    lease: Option<crate::lan::session::Lease>,
}

impl SendReceipt {
    fn check_live(&self) -> Result<(), Error> {
        #[cfg(feature = "experimental-lan")]
        if let Some(lease) = &self.lease {
            if let Err(error) = lease.check() {
                fail(&self.failure, error);
                return Err(self.failure.borrow().unwrap_or(error));
            }
        }
        if *self.closing.borrow() {
            return Err(self.failure.borrow().unwrap_or(Error::Closed));
        }
        Ok(())
    }
    pub fn try_complete(&mut self) -> Result<Option<()>, Error> {
        self.check_live()?;
        if self.permit.is_none() {
            return Err(Error::Closed);
        }
        match self.completion.try_recv() {
            Ok(result) => {
                self.permit.take();
                self.check_live()?;
                result.and_then(|()| match *self.failure.borrow() {
                    Some(error) => Err(error),
                    None => Ok(Some(())),
                })
            }
            Err(oneshot::error::TryRecvError::Empty) => Ok(None),
            Err(oneshot::error::TryRecvError::Closed) => {
                self.permit.take();
                Err(self.failure.borrow().unwrap_or(Error::Closed))
            }
        }
    }

    pub(crate) async fn complete(mut self) -> Result<(), Error> {
        self.check_live()?;
        let result = tokio::select! {
            biased;
            _ = self.closing.changed() => Err(self.failure.borrow().unwrap_or(Error::Closed)),
            result = &mut self.completion => result.unwrap_or_else(|_| Err(self.failure.borrow().unwrap_or(Error::Closed))),
        };
        self.permit.take();
        self.check_live()?;
        result.and_then(|()| self.failure.borrow().map_or(Ok(()), Err))
    }
}

impl Drop for SendReceipt {
    fn drop(&mut self) {
        if self.permit.is_some() && !*self.closing.borrow() {
            fail(&self.failure, Error::Closed);
        }
    }
}

fn fail(failure: &watch::Sender<Option<Error>>, error: Error) {
    failure.send_if_modified(|current| {
        if current.is_some() {
            false
        } else {
            *current = Some(error);
            true
        }
    });
}

/// Completes once the word that a session's peer may stay no longer holds, and no later
/// than its time runs out. A session that rests on no such word waits here for ever.
async fn run_out(vouching: Option<&Vouching>) {
    match vouching {
        Some(vouching) => vouching.run_out().await,
        None => std::future::pending().await,
    }
}

struct WriterExit(watch::Sender<Option<Error>>);

impl Drop for WriterExit {
    fn drop(&mut self) {
        fail(&self.0, Error::Closed);
    }
}

/// Ends a session as unauthorized when the watch over its peer stops, whatever stopped it.
/// A watch that says the peer may no longer stay stops, and so does one that panicked or
/// was cancelled without saying anything, after which nobody would notice that the peer's
/// access was taken away. A session that already ended keeps its own reason.
struct WatchStopped {
    failure: watch::Sender<Option<Error>>,
    vouching: Vouching,
}

impl Drop for WatchStopped {
    fn drop(&mut self) {
        // A watch that said why the peer may not stay took its word back for that reason,
        // and that reason stays. This is the reason of a watch that said nothing.
        self.vouching.end(AccessEnd::WatchStopped);
        fail(&self.failure, Error::Unauthorized);
    }
}

impl Session {
    /// Joins a host's desktop for a `webrtc` session with no features, which is what the
    /// retired Electron viewer's bridge asked for.
    pub async fn connect_desktop(target: crate::DesktopTarget) -> Result<Self, Error> {
        Self::connect_desktop_with(target, DesktopRequest::default()).await
    }

    /// [`Self::connect_desktop`] with what is asked of the session: its transport, and the
    /// features this side would use. The host answers once it let this device in, and the
    /// session then says what was settled ([`Self::transport`], [`Self::features`]). A host
    /// that let this device in and cannot run a `direct` session answers
    /// [`Error::DirectUnavailable`], which says nothing about access.
    pub async fn connect_desktop_with(
        target: crate::DesktopTarget,
        request: DesktopRequest,
    ) -> Result<Self, Error> {
        crate::admission::connect_desktop(target, request).await
    }

    /// [`Self::connect_desktop_with`] for a caller that was handed the local Tailscale to
    /// ask, where that call asks what the one lookup finds
    /// ([`crate::find_local_tailscale`]). It is no second way to a Tailscale: where that
    /// lookup looks for one, only what it gave may be handed in, and never a program or an
    /// endpoint found another way. The other callers are a platform with no system Tailscale
    /// to look up, and a test that stands one in. Nothing else differs: `tailscale` is asked who both ends of the
    /// connection are, exactly as the lookup's would be, and one that gives no answer makes
    /// no session. This is the joining side's own check of the host it joins and admits
    /// nobody anywhere: a host judges its peers by its own Tailscale.
    pub async fn connect_desktop_asking(
        target: crate::DesktopTarget,
        request: DesktopRequest,
        tailscale: Arc<dyn crate::LocalTailscale>,
    ) -> Result<Self, Error> {
        let authority = Authority::asking(tailscale);
        crate::admission::connect_desktop_asking(authority, target, request).await
    }

    /// A `direct` desktop session over Tailscale with the host at `route`, for a viewer that
    /// has no local Tailscale to ask who the host is (a phone) and knows it by `host_key`, the
    /// key pinned for it. `route` is a Tailscale address on the RDX port, or nothing is
    /// dialed (`Error::Unauthorized`). The connection must leave from one of
    /// `tunnel_addresses`, this device's addresses on its up tunnel interfaces, and from an
    /// address in Tailscale's ranges: anything else is `Error::Unauthorized`, with nothing
    /// sent. That is no proof that the connection goes through Tailscale, since a carrier's
    /// address on a phone's point-to-point cellular interface can lie in the same range; the
    /// signature over this end's own address, below, is what a relay fails.
    ///
    /// The nodes the host's hello names are taken as claimed, and the request carries a fresh
    /// nonce. The session is made only when the acceptance carries `host_key` with the key's
    /// signature over the session, the hosting instance, those two nodes, the nonce and this
    /// end's own address on the connection, which is where the host saw the request come
    /// from. An acceptance with no key is `Error::InvalidProtocol` (a host from before the
    /// signature, or one without its key); another key, or a signature that is not the pinned
    /// key's over this very acceptance, is `Error::TargetMismatch`. A `Refused` frame is
    /// `Error::NotPermitted`, as the computer that answered said it.
    ///
    /// It admits nobody: the host lets this device in by its access rule alone, as for every
    /// Tailscale peer, and a desktop viewer verifies the host by its own Tailscale instead
    /// ([`Self::connect_desktop_asking`]).
    #[cfg(feature = "experimental-lan")]
    pub async fn connect_desktop_pinned(
        route: SocketAddr,
        host_key: HostKey,
        tunnel_addresses: &[IpAddr],
        features: Features,
    ) -> Result<Self, Error> {
        crate::admission::connect_pinned(route, host_key, tunnel_addresses, features).await
    }

    /// A small picture of the main display of the host at `route` over Tailscale, asked as
    /// [`Self::connect_desktop_pinned`] asks for a session, for a viewer that has no local
    /// Tailscale to ask and knows the host by `host_key`: the same route, the same addresses
    /// it may leave from (`Error::Unauthorized`, with nothing sent), the nodes of the hello
    /// taken as claimed and a fresh nonce in the request. A picture is believed only where
    /// the answer carries `host_key` with its signature over this very answer and this end's
    /// own address: an answer with no key is `Error::InvalidProtocol`, and another key or a
    /// signature that is not the pinned key's is `Error::TargetMismatch`. A host that sends
    /// no picture says so ([`crate::ThumbnailAnswer::Unsupported`]). It takes 6 s at most.
    ///
    /// It admits nobody: the host lets this device in by its access rule alone, and answering
    /// takes no session of the host's.
    #[cfg(feature = "experimental-lan")]
    pub async fn query_thumbnail_pinned(
        route: SocketAddr,
        host_key: HostKey,
        tunnel_addresses: &[IpAddr],
    ) -> Result<crate::ThumbnailAnswer, Error> {
        crate::admission::thumbnail_pinned(route, host_key, tunnel_addresses).await
    }

    /// The apps the host at `target` can open for an `app-window` session, asked as its status
    /// is, of a host that lets this device in. A host that lists none says so
    /// ([`crate::AppsAnswer::Unsupported`]).
    pub async fn query_apps(target: &crate::PublicTarget) -> Result<crate::AppsAnswer, Error> {
        crate::admission::query_apps(target).await
    }

    /// Which build the host at `target` runs, in the host's own words, asked as its status
    /// is of a host that lets this device in. The exchange is frozen, so a host of any later
    /// session protocol answers it. A host from before it, or one whose hosting mode has no
    /// maintenance, answers [`crate::BuildAnswer::Unsupported`].
    pub async fn query_build(target: &crate::PublicTarget) -> Result<crate::BuildAnswer, Error> {
        crate::admission::query_build(target).await
    }

    /// Asks the host at `target`, which lets this device in, to hand an update over to its
    /// installed CLI, which then stops the host and starts it again. The answer says only
    /// whether the updater started: how the update ended is in the next
    /// [`Self::query_build`] (`last_update`). Unsupported as for [`Self::query_build`].
    pub async fn request_update(
        target: &crate::PublicTarget,
    ) -> Result<crate::UpdateAnswer, Error> {
        crate::admission::request_update(target).await
    }

    /// The status of the host at `target`, checked as before a join
    /// ([`crate::StatusCheck::BeforeJoin`]).
    pub async fn query_status(
        target: &crate::PublicTarget,
    ) -> Result<crate::HostObservation, Error> {
        crate::admission::query_status(target).await
    }

    /// [`Self::query_status`] for a caller that was handed the local Tailscale to ask, on the
    /// terms of [`Self::connect_desktop_asking`]: what may be handed in is the one lookup's
    /// Tailscale ([`crate::find_local_tailscale`]), or `read_once` of it
    /// (`rdx_devices::discovery::read_once`), which answers the status from one read for a
    /// list and asks everything else of the lookup's. Who both ends of the connection are is
    /// asked of it exactly as of the lookup's. A device list hands in one Tailscale for all of
    /// its checks, so that the checks need not each look it up and read its status again.
    /// `check` says what an address where nothing listens means: a list's checks are
    /// [`crate::StatusCheck::Listing`], and a check whose address a join then uses is
    /// [`crate::StatusCheck::BeforeJoin`].
    pub async fn query_status_asking(
        target: &crate::PublicTarget,
        tailscale: Arc<dyn crate::LocalTailscale>,
        check: crate::StatusCheck,
    ) -> Result<crate::HostObservation, Error> {
        let authority = Authority::asking(tailscale);
        crate::admission::query_status_asking(authority, target, check).await
    }

    /// Connects without admission's own handshake. `role` is as for
    /// [`TailnetListener::accept`].
    pub async fn connect(target: SocketAddr, role: Role) -> Result<Self, Error> {
        let authority = Authority::discover().await?;
        let stream = timeout(HANDSHAKE_DEADLINE, TcpStream::connect(target))
            .await
            .map_err(|_| Error::ConnectionTimeout)?
            .map_err(|_| Error::Io)?;
        stream.set_nodelay(true).map_err(|_| Error::Io)?;
        crate::dial::enable_keepalive(&stream);
        let until = Instant::now() + HANDSHAKE_DEADLINE;
        let verdict = AuthorizedConnection::tailscale(stream, &authority, until, role).await?;
        Self::answer(verdict).await
    }

    /// The listening end of the older handshake: names both ends and waits for the session to
    /// be echoed. The handshake has no frame that says no, so a refused peer is closed with
    /// nothing said and no session is made.
    #[cfg(feature = "host")]
    async fn greet(verdict: Verdict) -> Result<Self, Error> {
        let mut stream = verdict.admitted()?;
        let identity = stream.identity().clone();
        let mut session = [0; 32];
        getrandom::getrandom(&mut session).map_err(|_| Error::Io)?;
        let hello = Handshake::Hello {
            version: VERSION,
            session,
            host_node: identity.local_node.node()?.to_owned(),
            client_node: identity.remote_node.node()?.to_owned(),
        };
        timeout(HANDSHAKE_DEADLINE, async {
            write_packet(&mut stream, &hello).await?;
            match read_handshake(&mut stream).await? {
                Handshake::Acknowledge {
                    version: VERSION,
                    session: received,
                } if received == session => Ok(()),
                _ => Err(Error::InvalidProtocol),
            }
        })
        .await
        .map_err(|_| Error::HandshakeTimeout)??;
        Ok(Self::verified(stream, session))
    }

    /// The connecting end of the older handshake: echoes the session the listening end
    /// named. A refused peer is closed before anything is echoed.
    async fn answer(verdict: Verdict) -> Result<Self, Error> {
        let mut stream = verdict.admitted()?;
        let identity = stream.identity().clone();
        let session = timeout(HANDSHAKE_DEADLINE, async {
            let session = match read_handshake(&mut stream).await? {
                Handshake::Hello {
                    version: VERSION,
                    session,
                    host_node,
                    client_node,
                } if host_node == identity.remote_node.node()?
                    && client_node == identity.local_node.node()?
                    && session != [0; 32] =>
                {
                    session
                }
                _ => return Err(Error::InvalidProtocol),
            };
            write_packet(
                &mut stream,
                &Handshake::Acknowledge {
                    version: VERSION,
                    session,
                },
            )
            .await?;
            Ok(session)
        })
        .await
        .map_err(|_| Error::HandshakeTimeout)??;
        Ok(Self::verified(stream, session))
    }

    /// A session that admission's own handshake made, with what the two ends settled in it.
    pub(crate) fn admitted(
        stream: AuthorizedConnection,
        session: [u8; 32],
        negotiated: Negotiated,
    ) -> Self {
        Self::made_of(stream, session, Some(negotiated))
    }

    /// A session of a verified connection that negotiated nothing: one made by the older
    /// handshake, which has no exchange and is always `webrtc`.
    pub(crate) fn verified(stream: AuthorizedConnection, session: [u8; 32]) -> Self {
        Self::made_of(stream, session, None)
    }

    fn made_of(
        stream: AuthorizedConnection,
        session: [u8; 32],
        negotiated: Option<Negotiated>,
    ) -> Self {
        let identity = stream.identity().clone();
        let peer_platform = stream.peer_platform();
        let viewer_name = stream.viewer_name().clone();
        let granted_policy = stream.granted_policy();
        let access = stream.access_watch();
        let path = match (&identity.remote_node, stream.path_source()) {
            (PeerIdentity::Tailscale(node), Some(authority)) => {
                PathReader::new(authority, node.clone())
            }
            _ => None,
        };
        // Canonical, so that an IPv4 peer of a dual-stack socket compares as IPv4.
        let peer_ip = stream.peer_addr().ok().map(|peer| peer.ip().to_canonical());
        #[cfg(feature = "experimental-lan")]
        let (lease, exporter) = (stream.lease(), stream.exporter());
        let mut carried = Carried::nothing_negotiated();
        // Only a pairing gives a connection a lease.
        #[cfg(feature = "experimental-lan")]
        {
            carried.is_lan = lease.is_some();
        }
        let (mut host_key, mut instance) = (None, None);
        if let Some(negotiated) = negotiated {
            carried.transport = negotiated.transport;
            carried.features = negotiated.features;
            carried.end = Some(negotiated.end);
            host_key = negotiated.host_key;
            instance = Some(negotiated.instance);
        }
        let wiring = Wiring {
            #[cfg(feature = "host")]
            farewell: Farewell::of(&stream, &carried, access.as_ref()),
            carried,
        };
        let (reader, writer) = tokio::io::split(stream);
        let mut result = Self::wired(reader, writer, session, identity, wiring);
        result.peer_platform = peer_platform;
        result.viewer_name = viewer_name;
        result.peer_ip = peer_ip;
        result.host_key = host_key;
        result.instance = instance;
        result.granted_policy = granted_policy;
        result.path = path;
        #[cfg(feature = "experimental-lan")]
        {
            result.exporter = exporter;
        }
        if let Some(access) = access {
            result.end_when_revoked(access);
        }
        #[cfg(feature = "experimental-lan")]
        if let Some(lease) = lease {
            result.end_with_lease(lease);
        }
        result
    }

    /// Ends the session as unauthorized when its LAN lease is cancelled, and cancels the
    /// lease when the session ends first.
    #[cfg(feature = "experimental-lan")]
    fn end_with_lease(&mut self, lease: crate::lan::session::Lease) {
        let failure = self.failure.clone();
        let watched = lease.clone();
        self.tasks.push(tokio::spawn(async move {
            let mut terminal = failure.subscribe();
            if terminal.borrow().is_none() {
                tokio::select! {
                    biased;
                    _ = watched.cancelled() => fail(&failure, Error::Unauthorized),
                    _ = terminal.changed() => {},
                }
            }
            watched.cancel();
        }));
        self.lease = Some(lease);
    }

    /// Starts a host's watch over the Tailscale device it let in, and ends the session as
    /// unauthorized when the device may no longer stay. Whoever uses the session needs to do
    /// nothing for that: its next receive fails, as it does when a LAN pairing is forgotten,
    /// and every host stops its capture and media on a receive that fails. The watch is one
    /// of the session's own tasks, so it ends with the session.
    ///
    /// The task is run by whoever made the session, which need not be the thread that uses
    /// it. So the session also keeps the watch's word and reads it by its own clock: a watch
    /// that is not run lets its word run out, and the session ends on that.
    fn end_when_revoked(&mut self, access: AccessWatch) {
        let vouching = access.vouching();
        self.vouching = Some(vouching.clone());
        // Made here and not in the task, which may be cancelled before it runs once.
        let stopped = WatchStopped {
            failure: self.failure.clone(),
            vouching,
        };
        self.tasks.push(tokio::spawn(async move {
            let stopped = stopped;
            let mut ended = stopped.failure.subscribe();
            if ended.borrow().is_some() {
                return;
            }
            tokio::select! {
                biased;
                _ = ended.changed() => {}
                revoked = access.revoked() => stopped.vouching.end(revoked.into()),
            }
        }));
    }

    /// A session over two streams that negotiated nothing.
    #[cfg(test)]
    fn with_io(
        reader: impl AsyncRead + Unpin + Send + 'static,
        writer: impl AsyncWrite + Unpin + Send + 'static,
        session: [u8; 32],
        identity: ConnectionIdentity,
    ) -> Self {
        let wiring = Wiring {
            carried: Carried::nothing_negotiated(),
            farewell: None,
        };
        Self::wired(reader, writer, session, identity, wiring)
    }

    fn wired(
        reader: impl AsyncRead + Unpin + Send + 'static,
        writer: impl AsyncWrite + Unpin + Send + 'static,
        session: [u8; 32],
        identity: ConnectionIdentity,
        wiring: Wiring,
    ) -> Self {
        let (outbound, main) = mpsc::channel(QUEUE_CAPACITY);
        let (direct_outbound, direct) = mpsc::channel(DIRECT_QUEUE);
        let (control_outbound, control) = mpsc::channel(CONTROL_QUEUE);
        let (clipboard_outbound, clipboard) = mpsc::channel(1);
        let (still_outbound, still) = mpsc::channel(1);
        let lanes = Lanes {
            main,
            direct,
            control,
            clipboard,
            still,
        };
        // Room for each kind's places, so that the channel is never full before a kind is.
        let (signals, inbound) = mpsc::channel(INBOUND_CAPACITY + STILL_INBOUND_CAPACITY);
        let (failure, _) = watch::channel(None);
        let (closing, close) = watch::channel(false);
        let carried = wiring.carried;
        let ended_by_host = Arc::new(OnceLock::new());
        let tasks = vec![tokio::spawn(read_signals(
            reader,
            session,
            signals,
            failure.clone(),
            carried.clone(),
            Arc::clone(&ended_by_host),
        ))];
        let writer_exit = WriterExit(failure.clone());
        let writer_failure = failure.clone();
        #[cfg(feature = "host")]
        let farewell = wiring.farewell;
        let writer = Some(tokio::spawn(async move {
            let _exit = writer_exit;
            write_signals(
                writer,
                session,
                lanes,
                writer_failure,
                close,
                #[cfg(feature = "host")]
                farewell,
            )
            .await;
        }));
        Self {
            identity,
            peer_platform: None,
            viewer_name: Report::NotNegotiated,
            peer_ip: None,
            carried,
            host_key: None,
            instance: None,
            #[cfg(feature = "experimental-lan")]
            exporter: None,
            session,
            outbound,
            direct_outbound,
            control_outbound,
            clipboard_outbound,
            clipboard_written: None,
            still_outbound,
            still_written: None,
            inbound,
            receipts: Arc::new(Semaphore::new(QUEUE_CAPACITY)),
            direct_receipts: Arc::new(Semaphore::new(DIRECT_QUEUE)),
            control_receipts: Arc::new(Semaphore::new(CONTROL_QUEUE)),
            clipboard_receipts: Arc::new(Semaphore::new(1)),
            still_receipts: Arc::new(Semaphore::new(1)),
            has_said_stopped: false,
            ended_by_host,
            failure,
            closing,
            writer,
            tasks,
            vouching: None,
            granted_policy: None,
            path: None,
            #[cfg(feature = "experimental-lan")]
            lease: None,
        }
    }

    pub fn peer_identity(&self) -> &PeerIdentity {
        &self.identity.remote_node
    }

    pub fn granted_policy(&self) -> Option<GrantedPolicy> {
        self.granted_policy
    }

    /// What the host's own Tailscale said of the peer when the connection was verified: its
    /// name and system, for a person to read on the host. None over LAN.
    #[cfg_attr(
        not(all(
            feature = "host",
            feature = "experimental-lan",
            any(target_os = "macos", target_os = "linux", target_os = "windows")
        )),
        allow(dead_code)
    )]
    pub(crate) fn tailscale_view(&self) -> Option<&crate::access::PeerView> {
        self.identity.tailscale.as_ref()
    }

    pub fn is_self_tailscale_peer(&self) -> bool {
        self.identity.is_self_tailscale_peer()
    }

    /// The peer's self-reported platform when the transport provides one, for
    /// keyboard defaults only.
    pub fn reported_peer_platform(&self) -> Option<PeerPlatform> {
        self.peer_platform
    }

    /// On a host, what the computer that joined over LAN said of its own name. The name is
    /// that computer's word alone: a label for lists, never a reason to admit or refuse it,
    /// and somebody's machine name, so it stays out of logs.
    pub fn reported_viewer_name(&self) -> &Report {
        &self.viewer_name
    }

    /// What carries this session's media, as admission settled it. A session made by the
    /// handshake without the exchange is always [`Transport::Webrtc`].
    pub fn transport(&self) -> Transport {
        self.carried.transport
    }

    /// The feature names both sides agreed on at admission. Empty without the exchange.
    pub fn features(&self) -> &Features {
        &self.carried.features
    }

    /// The address at the other end of the signaling socket. The viewer core compares it
    /// with the host's offered media addresses, since the session was let in over exactly
    /// that route, and uses it for nothing else. An address, so it goes to no log.
    pub fn peer_ip(&self) -> Option<IpAddr> {
        self.peer_ip
    }

    /// The host's long-term key, when the acceptance of a `direct` session over Tailscale
    /// carried one: on the joining side once its signature verified, and on the host the key
    /// it sent. Both ends of one session give the same answer. It admits nobody and no
    /// decision reads it.
    pub fn host_key(&self) -> Option<HostKey> {
        self.host_key
    }

    /// The word the host ended this `direct` session with, from the moment its `ended` frame
    /// was read. The frame also arrives as a signal, but a host closes right behind its
    /// word, and [`Self::receive`] gives a failure of the connection before any signal that
    /// still waits. So the joining side asks here when a receive fails, and tells its person
    /// that the connection was lost only when there is no word. None on a host, and while
    /// the host has said nothing.
    pub fn ended_by_host(&self) -> Option<EndReason> {
        self.ended_by_host.get().copied()
    }

    /// What ties a Direct attempt's keys to this admitted connection. None when it cannot be
    /// computed, and then no Direct attempt starts. A `webrtc` session has none.
    ///
    /// Both ends of one session compute the same bytes, each from what it verified itself:
    /// the session and the hosting instance of admission, the host and the viewer as this
    /// end knows them, over LAN the exporter of the session's own TLS connection, and over
    /// Tailscale the host's key when the acceptance carried one. No other session gives
    /// these bytes, and a session that a third device relays gives its two ends different
    /// ones, because each names the peer it verified.
    pub fn direct_binding(&self) -> Option<DirectBinding> {
        if self.carried.transport != Transport::Direct {
            return None;
        }
        let (local, remote) = (&self.identity.local_node, &self.identity.remote_node);
        let (host, viewer) = match self.carried.end? {
            Role::Host => (local, remote),
            Role::Viewer => (remote, local),
        };
        DirectBinding::of(&BindingParts {
            session: &self.session,
            host_instance: self.instance.as_ref()?,
            host,
            viewer,
            #[cfg(feature = "experimental-lan")]
            exporter: self.exporter.as_ref(),
            host_key: self.host_key.as_ref(),
        })
    }

    /// How the local Tailscale currently reaches the peer, to show and never to decide by.
    /// None over LAN, and while it is unknown: before the first answer, where the local
    /// Tailscale gave none, and where nothing asked for a minute.
    ///
    /// A caller may ask as often as it likes, on any thread: this waits for nothing. The
    /// local Tailscale is asked in the background by the call that finds the path older than
    /// 30 s, at most once in that time and for at most 3 s, which costs one `status` question
    /// (one run of the command, or one request on a kept connection). The path shown is that
    /// of the last answer, and is at most a minute old.
    pub fn tailscale_path(&self) -> Option<PeerPath> {
        self.path.as_ref()?.latest()
    }

    /// The LAN approval that this session rests on, for the host code that let the session
    /// in and may have to end it while other code uses it. None for a session over Tailscale,
    /// which rests on no such approval.
    #[cfg(feature = "experimental-lan")]
    pub fn lan_approval(&self) -> Option<crate::lan::SessionApproval> {
        self.lease.clone().map(crate::lan::SessionApproval::of)
    }

    /// Why the session was ended for its peer's access, when it was: a host's watch over the
    /// Tailscale device it let in said that the device may not stay, stopped or was not run,
    /// or the LAN approval that the session rests on was taken back or not kept up. Not every
    /// such end was asked for: see [`AccessEnd::is_fault`]. None for a session that is open,
    /// and for one that ended for another reason first. Closing changes neither.
    pub fn access_end(&self) -> Option<AccessEnd> {
        if *self.failure.borrow() != Some(Error::Unauthorized) {
            return None;
        }
        ended_for_access(
            self.vouching.as_ref(),
            #[cfg(feature = "experimental-lan")]
            self.lease.as_ref(),
        )
    }

    /// Whether the peer may still use the session, as of now, for code that cannot leave it
    /// to its next [`Self::receive`] to say so. A media loop that finds other work waiting
    /// on every turn never comes to receive, and would go on sharing the desktop with a peer
    /// whose access was taken away. A session that this finds ended for its peer's access
    /// fails as unauthorized, as it does at a receive.
    ///
    /// It is no test of why a session ended. One whose transport failed fails here as well,
    /// with that failure: the session's own tasks stop the watch and give up the LAN
    /// approval when the session ends, whatever ended it, and those are what this reads.
    /// [`Self::access_end`] says whether an end was for access. So a loop that takes a
    /// peer's disconnect for a clean end asks this only where it goes on using the session.
    ///
    /// This waits for nothing, so it can be asked on every turn of such a loop. It reads the
    /// clock and what the session rests on, the word of a host's watch or the LAN approval,
    /// and nothing holds either of those while it waits for the disk or the network.
    pub fn check_access(&self) -> Result<(), Error> {
        self.check_authorization()
    }

    fn check_authorization(&self) -> Result<(), Error> {
        let vouching = self.vouching.as_ref();
        if vouching.is_some_and(|vouching| vouching.check().is_err()) {
            return Err(self.unvouched());
        }
        #[cfg(feature = "experimental-lan")]
        if let Some(lease) = &self.lease {
            if let Err(error) = lease.check() {
                fail(&self.failure, error);
                return Err(self.failure.borrow().unwrap_or(error));
            }
        }
        Ok(())
    }

    /// Ends the session as unauthorized: the word that its peer may stay no longer holds.
    /// Gives what the session ended with, which is another error when it had ended before.
    fn unvouched(&self) -> Error {
        fail(&self.failure, Error::Unauthorized);
        self.failure.borrow().unwrap_or(Error::Unauthorized)
    }

    /// Enqueues without waiting for socket or queue capacity. Queue exhaustion
    /// invalidates the session, including writes already in progress.
    ///
    /// A `direct` session takes only `Disconnect` here: its other kinds have lanes of their
    /// own, and it carries no offer, answer or candidate.
    pub fn enqueue(&mut self, signal: Signal) -> Result<SendReceipt, Error> {
        self.check_open()?;
        let has_own_lane = matches!(
            signal,
            Signal::Clipboard { .. }
                | Signal::Direct { .. }
                | Signal::Control { .. }
                | Signal::Ended { .. }
                | Signal::Still { .. }
        );
        if has_own_lane || (self.has_said_stopped && !matches!(signal, Signal::Disconnect)) {
            return Err(Error::InvalidProtocol);
        }
        self.enqueue_first(signal)
    }

    /// Puts `signal` on the lane the writer takes first.
    fn enqueue_first(&self, signal: Signal) -> Result<SendReceipt, Error> {
        self.validate_outbound(&signal)?;
        let permit = self.receipts.clone().try_acquire_owned().map_err(|_| {
            fail(&self.failure, Error::LimitExceeded);
            Error::LimitExceeded
        })?;
        self.queue(signal, permit, &self.outbound, None)
    }

    /// One DM control message as a `direct` signal, on a queue of its own of
    /// [`DIRECT_QUEUE`]. A full queue returns `None` and sends nothing: the caller keeps the
    /// message and offers it again once a receipt was observed. The writer takes `direct`
    /// before `control` and both before clipboard.
    ///
    /// The message is 12 to [`MAX_DIRECT_MESSAGE`] bytes of RDXI version 1 whose kind is a
    /// DM control kind of this end. Anything else is a protocol error, and so is every message in a
    /// `webrtc` session and after a host said that it is stopping. Such an error sends
    /// nothing and leaves the session open.
    pub fn enqueue_direct(&mut self, message: &[u8]) -> Result<Option<SendReceipt>, Error> {
        let signal = Signal::Direct {
            message: message.to_vec(),
        };
        self.enqueue_beside(signal, &self.direct_receipts, &self.direct_outbound)
    }

    /// One reliable-ordered RDXI control message as a `control` signal, on a queue of its
    /// own of [`CONTROL_QUEUE`]. A full queue returns `None`, as for
    /// [`Self::enqueue_direct`].
    ///
    /// The message is 6 to [`MAX_CONTROL_MESSAGE`] bytes of RDXI version 1 whose kind this
    /// end may send under the features both ends settled on at admission. Anything else is
    /// a protocol error, as for [`Self::enqueue_direct`].
    pub fn enqueue_control(&mut self, message: &[u8]) -> Result<Option<SendReceipt>, Error> {
        let signal = Signal::Control {
            message: message.to_vec(),
        };
        self.enqueue_beside(signal, &self.control_receipts, &self.control_outbound)
    }

    /// Tells the peer of a `direct` session that the host is stopping, with an `ended`
    /// signal. A host sends it before its `Disconnect`, and nothing else after it: what
    /// was enqueued before is written before, and every later `direct`, `control` or
    /// clipboard signal is a protocol error.
    ///
    /// This is the only `ended` a caller writes. When a session ends for its peer's access
    /// the session writes the frame itself, as its last write and at the moment it fails,
    /// with the word [`EndReason::for_access_end`] gives: no caller can write anything once
    /// access ended. [`Self::close`] waits for that frame, for a quarter of a second at most.
    ///
    /// A protocol error in a `webrtc` session, from the joining side, and when said twice.
    #[cfg(feature = "host")]
    pub fn enqueue_host_stopped(&mut self) -> Result<SendReceipt, Error> {
        self.check_open()?;
        if self.has_said_stopped {
            return Err(Error::InvalidProtocol);
        }
        let stopped = Signal::Ended {
            reason: EndReason::HostStopped,
        };
        let receipt = self.enqueue_first(stopped)?;
        self.has_said_stopped = true;
        Ok(receipt)
    }

    /// What every enqueue asks first, in this order: a session whose peer may no longer use
    /// it fails as unauthorized, at this call, and one that ended or is closing is closed.
    fn check_open(&self) -> Result<(), Error> {
        self.check_authorization()?;
        if self.failure.borrow().is_some() || *self.closing.borrow() {
            return Err(Error::Closed);
        }
        Ok(())
    }

    /// A busy clipboard lane returns `None` until its prior receipt is observed.
    /// Media uses separate capacity and is selected before the next clipboard frame.
    pub fn enqueue_clipboard(
        &mut self,
        message: ClipboardMessage,
    ) -> Result<Option<SendReceipt>, Error> {
        let signal = Signal::Clipboard { message };
        self.check_open()?;
        if self.has_said_stopped {
            return Err(Error::InvalidProtocol);
        }
        self.validate_outbound(&signal)?;
        let Ok(permit) = self.clipboard_receipts.clone().try_acquire_owned() else {
            return Ok(None);
        };
        let written = self.clipboard_written.clone();
        self.queue(signal, permit, &self.clipboard_outbound, written)
            .map(Some)
    }

    pub fn wake_on_clipboard_written(&mut self, wake: Wake) {
        self.clipboard_written = Some(wake);
    }

    /// One message of a still (`crate::still`) as a still signal, on a lane of its own of one
    /// slot that the writer takes after every other lane, so media, control and clipboard
    /// signals go first. A busy lane returns `None` and sends nothing, as for
    /// [`Self::enqueue_clipboard`], until the receipt of the signal before was seen through.
    ///
    /// The message must be one this end sends, valid by itself (`StillMessage::validate`), on
    /// a `direct` session that settled `stills`. Anything else is a protocol error that sends
    /// nothing and leaves the session open, and so is every still signal after a host said
    /// that it is stopping.
    pub fn enqueue_still(&mut self, message: StillMessage) -> Result<Option<SendReceipt>, Error> {
        let signal = Signal::Still { message };
        self.check_open()?;
        if self.has_said_stopped {
            return Err(Error::InvalidProtocol);
        }
        self.validate_outbound(&signal)?;
        let Ok(permit) = self.still_receipts.clone().try_acquire_owned() else {
            return Ok(None);
        };
        let written = self.still_written.clone();
        self.queue(signal, permit, &self.still_outbound, written)
            .map(Some)
    }

    /// Has the writer call `wake` each time it ended the write of a still signal, once that
    /// signal's receipt can be seen through (`SendReceipt::try_complete`) and so the lane's slot
    /// can be had again: a host's loop that waits for its signals and its producers sends a
    /// still's chunks one after another on it, as fast as the connection takes them, with no
    /// timer. `wake` is called on the session's writer task and must return at once (a
    /// `SenderWake`'s `wake`). It replaces the one before, and is given to the signals enqueued
    /// from now on.
    pub fn wake_on_still_written(&mut self, wake: Wake) {
        self.still_written = Some(wake);
    }

    /// Puts `signal` on a lane that holds as many as `receipts` allows. A full lane returns
    /// `None`, sends nothing and leaves the session as it is.
    fn enqueue_beside(
        &self,
        signal: Signal,
        receipts: &Arc<Semaphore>,
        outbound: &mpsc::Sender<Outbound>,
    ) -> Result<Option<SendReceipt>, Error> {
        self.check_open()?;
        if self.has_said_stopped {
            return Err(Error::InvalidProtocol);
        }
        self.validate_outbound(&signal)?;
        let Ok(permit) = receipts.clone().try_acquire_owned() else {
            return Ok(None);
        };
        self.queue(signal, permit, outbound, None).map(Some)
    }

    fn validate_outbound(&self, signal: &Signal) -> Result<(), Error> {
        signal.validate(&self.carried, self.carried.end)?;
        // A message within its kind's bound fits every frame, so it is not encoded twice.
        if matches!(signal, Signal::Direct { .. } | Signal::Control { .. }) {
            return Ok(());
        }
        // Reserve the maximum sequence width before the writer orders either lane.
        let bytes = encode_packet(&Envelope {
            version: VERSION,
            session: self.session,
            sequence: u64::MAX,
            signal,
        })?;
        validate_frame_size(signal, bytes.len())
    }

    fn queue(
        &self,
        signal: Signal,
        permit: OwnedSemaphorePermit,
        outbound: &mpsc::Sender<Outbound>,
        written: Option<Wake>,
    ) -> Result<SendReceipt, Error> {
        let (completion, receipt) = oneshot::channel();
        outbound
            .try_send(Outbound {
                signal,
                deadline: Instant::now() + FRAME_DEADLINE,
                completion,
                written,
            })
            .map_err(|error| {
                let error = match error {
                    mpsc::error::TrySendError::Full(_) => Error::LimitExceeded,
                    mpsc::error::TrySendError::Closed(_) => Error::Closed,
                };
                fail(&self.failure, error);
                error
            })?;
        Ok(SendReceipt {
            completion: receipt,
            failure: self.failure.clone(),
            closing: self.closing.subscribe(),
            permit: Some(permit),
            #[cfg(feature = "experimental-lan")]
            lease: self.lease.clone(),
        })
    }

    pub async fn send(&mut self, signal: Signal) -> Result<(), Error> {
        self.enqueue(signal)?.complete().await
    }

    pub async fn receive(&mut self, wait: Duration) -> Result<Option<Signal>, Error> {
        self.check_authorization()?;
        if *self.closing.borrow() {
            return Err(self.failure.borrow().unwrap_or(Error::Closed));
        }
        let mut cancelled = self.failure.subscribe();
        if let Some(error) = *cancelled.borrow() {
            return Err(error);
        }
        let signal = tokio::select! {
            biased;
            _ = cancelled.changed() => return Err(cancelled.borrow().unwrap_or(Error::Closed)),
            signal = self.inbound.recv() => signal,
            _ = tokio::time::sleep(wait) => return Ok(None),
            // Waited for here, by the clock of whoever receives: the watch that would end
            // the session may be the very thing that is not run.
            _ = run_out(self.vouching.as_ref()) => return Err(self.unvouched()),
        };
        self.check_authorization()?;
        if let Some(error) = *self.failure.borrow() {
            return Err(error);
        }
        match signal {
            Some(inbound) => Ok(Some(inbound.signal)),
            None => {
                fail(&self.failure, Error::Closed);
                Err(Error::Closed)
            }
        }
    }

    pub async fn close(&mut self) -> Result<(), Error> {
        let _ = self.check_authorization();
        self.closing.send_replace(true);
        if let Some(writer) = &mut self.writer {
            let _ = writer.await;
        }
        self.writer.take();
        fail(&self.failure, Error::Closed);
        // Given up and kept: a lease that had ended before still says why.
        #[cfg(feature = "experimental-lan")]
        if let Some(lease) = &self.lease {
            lease.cancel();
        }
        for task in &self.tasks {
            task.abort();
        }
        while let Some(task) = self.tasks.last_mut() {
            let _ = task.await;
            self.tasks.pop();
        }
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        fail(&self.failure, Error::Closed);
        #[cfg(feature = "experimental-lan")]
        if let Some(lease) = self.lease.take() {
            lease.cancel();
        }
        if let Some(writer) = &self.writer {
            writer.abort();
        }
        for task in &self.tasks {
            task.abort();
        }
    }
}

async fn write_signals(
    mut writer: impl AsyncWrite + Unpin,
    session: [u8; 32],
    mut lanes: Lanes,
    failure: watch::Sender<Option<Error>>,
    mut closing: watch::Receiver<bool>,
    #[cfg(feature = "host")] farewell: Option<Farewell>,
) {
    let mut cancelled = failure.subscribe();
    let mut sequence = 1_u64;
    // Once a host's `ended` was taken, only the first lane is served: its disconnect.
    let mut has_ended = false;
    // What waited in the other lanes when the `ended` was taken, and the `ended` after it.
    let mut before_end = VecDeque::new();
    // Whether an `ended` frame was written whole: the host's one word. One that was only
    // taken off its lane is no word yet, and a session that ends for access before it is
    // written still owes its peer one.
    #[cfg(feature = "host")]
    let mut has_said_word = false;
    // Left only between two frames, by a session that ended.
    loop {
        if cancelled.borrow().is_some() {
            break;
        }
        if *closing.borrow() {
            shutdown_writer(&mut writer, &mut cancelled).await;
            return;
        }
        let write = match before_end.pop_front() {
            Some(write) => write,
            None => tokio::select! {
                biased;
                _ = cancelled.changed() => break,
                _ = closing.changed() => {
                    shutdown_writer(&mut writer, &mut cancelled).await;
                    return;
                },
                write = lanes.main.recv() => match write { Some(write) => write, None => return },
                write = lanes.direct.recv(), if !has_ended => match write { Some(write) => write, None => return },
                write = lanes.control.recv(), if !has_ended => match write { Some(write) => write, None => return },
                write = lanes.clipboard.recv(), if !has_ended => match write { Some(write) => write, None => return },
                write = lanes.still.recv(), if !has_ended => match write { Some(write) => write, None => return },
            },
        };
        // The first lane is taken first, and what the host enqueued before it said that it
        // is stopping must not follow that word.
        if matches!(write.signal, Signal::Ended { .. }) && !has_ended {
            has_ended = true;
            before_end = lanes.waiting_below_main();
            before_end.push_back(write);
            continue;
        }
        #[cfg(feature = "host")]
        let is_word = matches!(write.signal, Signal::Ended { .. });
        let bytes = encode_packet(&Envelope {
            version: VERSION,
            session,
            sequence,
            signal: write.signal,
        });
        let result = tokio::select! {
            biased;
            _ = cancelled.changed() => return,
            _ = closing.changed() => return,
            result = async {
                let bytes = bytes?;
                timeout_at(write.deadline, async { writer.write_all(&bytes).await?; writer.flush().await }).await
                    .map_err(|_| Error::Timeout)?
                    .map_err(|_| Error::Io)
            } => {
                result
            }
        };
        if let Err(error) = result {
            fail(&failure, error);
        }
        let _ = write.completion.send(result);
        if let Some(written) = write.written {
            written();
        }
        if result.is_err() {
            return;
        }
        #[cfg(feature = "host")]
        {
            has_said_word |= is_word;
        }
        let Some(next) = sequence.checked_add(1) else {
            fail(&failure, Error::LimitExceeded);
            return;
        };
        sequence = next;
    }
    #[cfg(feature = "host")]
    if let Some(farewell) = farewell {
        let ended_with = *cancelled.borrow();
        // A host that already said that it is stopping has said its one word.
        if !has_said_word {
            farewell
                .say(&mut writer, session, sequence, ended_with)
                .await;
        }
    }
}

async fn shutdown_writer(
    writer: &mut (impl AsyncWrite + Unpin),
    cancelled: &mut watch::Receiver<Option<Error>>,
) {
    if cancelled.borrow().is_some() {
        return;
    }
    tokio::select! {
        biased;
        _ = cancelled.changed() => {},
        _ = timeout(CLOSE_DEADLINE, writer.shutdown()) => {},
    }
}

fn validate_frame_size(signal: &Signal, size: usize) -> Result<(), Error> {
    let is_over = match signal {
        Signal::Clipboard { .. } => size > MAX_ENCODED_FRAME,
        Signal::Still { .. } => size > still::MAX_ENCODED_FRAME,
        _ => false,
    };
    if is_over {
        Err(Error::LimitExceeded)
    } else {
        Ok(())
    }
}

#[derive(Default)]
struct FrameReader {
    input: Vec<u8>,
    frame_started: Option<Instant>,
}

impl FrameReader {
    fn take(&mut self) -> Result<Option<(Envelope, usize)>, Error> {
        if self.input.len() >= 4 {
            let size = u32::from_be_bytes(self.input[..4].try_into().unwrap()) as usize;
            if size == 0 || size > MAX_FRAME {
                return Err(Error::LimitExceeded);
            }
            if self.input.len() >= 4 + size {
                let packet = serde_json::from_slice(&self.input[4..4 + size])
                    .map_err(|_| Error::InvalidProtocol)?;
                self.input.drain(..4 + size);
                self.frame_started = (!self.input.is_empty()).then(Instant::now);
                return Ok(Some((packet, 4 + size)));
            }
        }
        if self
            .frame_started
            .is_some_and(|start| start.elapsed() >= FRAME_DEADLINE)
        {
            return Err(Error::Timeout);
        }
        Ok(None)
    }
}

/// The arrivals of one kind of signal within the last second, at a host.
#[cfg(feature = "host")]
#[derive(Default)]
struct Arrivals(VecDeque<Instant>);

#[cfg(feature = "host")]
impl Arrivals {
    /// Counts one more arrival. An error once more than [`SIGNALS_PER_SECOND`] came within
    /// one second.
    fn count(&mut self) -> Result<(), Error> {
        let now = Instant::now();
        let is_past = |arrived: &Instant| now.duration_since(*arrived) >= Duration::from_secs(1);
        while self.0.front().is_some_and(is_past) {
            self.0.pop_front();
        }
        if self.0.len() >= SIGNALS_PER_SECOND {
            return Err(Error::LimitExceeded);
        }
        self.0.push_back(now);
        Ok(())
    }
}

/// What a session has read that binds what may follow.
struct InboundOrder {
    /// The word the host ended the session with, where the session keeps it. After it
    /// nothing follows but, where the host said that it is stopping, its disconnect.
    ended: Arc<OnceLock<EndReason>>,
    #[cfg(feature = "host")]
    direct: Arrivals,
    #[cfg(feature = "host")]
    control: Arrivals,
    #[cfg(feature = "host")]
    still: Arrivals,
}

impl InboundOrder {
    fn keeping(ended: Arc<OnceLock<EndReason>>) -> Self {
        Self {
            ended,
            #[cfg(feature = "host")]
            direct: Arrivals::default(),
            #[cfg(feature = "host")]
            control: Arrivals::default(),
            #[cfg(feature = "host")]
            still: Arrivals::default(),
        }
    }

    /// Takes a signal that is valid by itself. An error for one that may not come now.
    fn take(&mut self, signal: &Signal, carried: &Carried) -> Result<(), Error> {
        match (self.ended.get(), signal) {
            (None, Signal::Ended { reason }) => {
                let _ = self.ended.set(*reason);
            }
            (None, _) | (Some(EndReason::HostStopped), Signal::Disconnect) => {}
            (Some(_), _) => return Err(Error::InvalidProtocol),
        }
        #[cfg(feature = "host")]
        if carried.end == Some(Role::Host) {
            match signal {
                Signal::Direct { .. } => self.direct.count()?,
                Signal::Control { .. } => self.control.count()?,
                Signal::Still { .. } => self.still.count()?,
                _ => {}
            }
        }
        #[cfg(not(feature = "host"))]
        let _ = carried;
        Ok(())
    }
}

async fn read_signals(
    mut reader: impl AsyncRead + Unpin,
    session: [u8; 32],
    inbound: mpsc::Sender<Inbound>,
    failure: watch::Sender<Option<Error>>,
    carried: Carried,
    ended: Arc<OnceLock<EndReason>>,
) {
    let mut cancelled = failure.subscribe();
    let result = async {
        let mut frames = FrameReader::default();
        let room = Room::new(INBOUND_BYTES, INBOUND_CAPACITY);
        let still_room = Room::new(STILL_INBOUND_BYTES, STILL_INBOUND_CAPACITY);
        let mut sequence = 1_u64;
        let mut order = InboundOrder::keeping(ended);
        loop {
            if cancelled.borrow().is_some() {
                return Ok(());
            }
            if let Some((packet, size)) = frames.take()? {
                if packet.version != VERSION
                    || packet.session != session
                    || packet.sequence != sequence
                    || packet.signal.validate(&carried, carried.peer()).is_err()
                {
                    return Err(Error::InvalidProtocol);
                }
                validate_frame_size(&packet.signal, size)?;
                order.take(&packet.signal, &carried)?;
                sequence = sequence.checked_add(1).ok_or(Error::LimitExceeded)?;
                if matches!(packet.signal, Signal::Still { .. }) {
                    let signal = packet.signal;
                    let handed = hand_on(signal, size, &still_room, &inbound, &mut cancelled);
                    if !handed.await? {
                        return Ok(());
                    }
                    // The time spent waiting for this side is not the next frame's.
                    frames.frame_started = (!frames.input.is_empty()).then(Instant::now);
                    continue;
                }
                let taken = room.try_take(size).ok_or(Error::LimitExceeded)?;
                inbound
                    .try_send(Inbound {
                        signal: packet.signal,
                        _room: taken,
                    })
                    .map_err(|error| match error {
                        mpsc::error::TrySendError::Full(_) => Error::LimitExceeded,
                        mpsc::error::TrySendError::Closed(_) => Error::Closed,
                    })?;
                continue;
            }
            let mut bytes = [0; 16384];
            let read = async {
                if let Some(start) = frames.frame_started {
                    timeout_at(start + FRAME_DEADLINE, reader.read(&mut bytes))
                        .await
                        .map_err(|_| Error::Timeout)?
                        .map_err(|_| Error::Io)
                } else {
                    reader.read(&mut bytes).await.map_err(|_| Error::Io)
                }
            };
            let count = tokio::select! {
                biased;
                _ = cancelled.changed() => return Ok(()),
                count = read => count?,
            };
            if count == 0 {
                return if frames.input.is_empty() {
                    Ok(())
                } else {
                    Err(Error::InvalidProtocol)
                };
            }
            frames.frame_started.get_or_insert_with(Instant::now);
            frames.input.extend_from_slice(&bytes[..count]);
        }
    }
    .await;
    if let Err(error) = result {
        fail(&failure, error);
    }
}

/// Hands a still signal to whoever receives, waiting for room in what the session holds of
/// still signals not yet taken rather than failing as every other signal does: a still's chunks
/// come as fast as the connection takes them, and the reader stops reading until there is
/// room, which holds the peer back by the connection's own flow control. Either end waits so:
/// a host's still signals are few and bounded by their rate. The room is the stills' own, so
/// the signals that wait behind them find all of theirs. False once the session ended
/// meanwhile.
async fn hand_on(
    signal: Signal,
    size: usize,
    still_room: &Room,
    inbound: &mpsc::Sender<Inbound>,
    cancelled: &mut watch::Receiver<Option<Error>>,
) -> Result<bool, Error> {
    let room = async {
        let taken = still_room.take(size).await?;
        let slot = inbound.reserve().await.map_err(|_| Error::Closed)?;
        slot.send(Inbound {
            signal,
            _room: taken,
        });
        Ok(())
    };
    tokio::select! {
        biased;
        _ = cancelled.changed() => Ok(false),
        handed = room => handed.map(|()| true),
    }
}

fn encode_packet(packet: &impl Serialize) -> Result<Vec<u8>, Error> {
    let bytes = serde_json::to_vec(packet).map_err(|_| Error::InvalidProtocol)?;
    if bytes.is_empty() || bytes.len() > MAX_FRAME {
        return Err(Error::LimitExceeded);
    }
    let mut frame = Vec::with_capacity(4 + bytes.len());
    frame.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    frame.extend_from_slice(&bytes);
    Ok(frame)
}

pub(crate) async fn write_packet(
    stream: &mut (impl AsyncWrite + Unpin),
    packet: &impl Serialize,
) -> Result<(), Error> {
    stream
        .write_all(&encode_packet(packet)?)
        .await
        .map_err(|_| Error::Io)?;
    stream.flush().await.map_err(|_| Error::Io)
}

async fn read_handshake(stream: &mut (impl AsyncRead + Unpin)) -> Result<Handshake, Error> {
    let size = stream.read_u32().await.map_err(|_| Error::Io)? as usize;
    if size == 0 || size > 4096 {
        return Err(Error::LimitExceeded);
    }
    let mut bytes = vec![0; size];
    stream.read_exact(&mut bytes).await.map_err(|_| Error::Io)?;
    serde_json::from_slice(&bytes).map_err(|_| Error::InvalidProtocol)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tailscale::VerifiedConnection;

    mod still;
    use tokio::net::TcpListener;

    /// The two ends of one connection: the end that took it, and the end that opened it.
    async fn sockets() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (outgoing, incoming) = tokio::join!(
            TcpStream::connect(listener.local_addr().unwrap()),
            listener.accept()
        );
        (incoming.unwrap().0, outgoing.unwrap())
    }

    async fn connection() -> (AuthorizedConnection, TcpStream) {
        let (incoming, outgoing) = sockets().await;
        let connection = AuthorizedConnection::fixture(incoming, identity());
        (connection, outgoing)
    }

    /// What this computer makes in `role` of a connection from one of the owner's devices,
    /// which holds the capability or holds none.
    async fn judged(role: Role, is_granted: bool) -> (Verdict, TcpStream) {
        let (incoming, outgoing) = sockets().await;
        let fixture = if is_granted {
            AuthorizedConnection::granted_fixture
        } else {
            AuthorizedConnection::fixture
        };
        let verdict = Verdict::for_role(fixture(incoming, identity()), role);
        (verdict, outgoing)
    }

    /// A session of `role` with a device that holds the capability, on a computer whose
    /// Tailscale answers no question about the device after that.
    async fn unanswered(role: Role) -> (Session, TcpStream) {
        let (verdict, peer) = judged(role, true).await;
        let admitted = verdict.admitted().unwrap();
        (Session::verified(admitted, [7; 32]), peer)
    }

    /// The watch belongs to the session and no host is asked to end anything: its media loop
    /// stops at the next receive, as it does when a LAN pairing is forgotten. A viewer keeps
    /// no watch over the host it looks at.
    #[tokio::test(start_paused = true)]
    async fn a_host_session_ends_once_nothing_says_that_its_peer_may_stay() {
        for (role, ends) in [(Role::Host, true), (Role::Viewer, false)] {
            let (mut session, _peer) = unanswered(role).await;
            let opened = Instant::now();
            let received = session.receive(Duration::from_secs(60)).await;
            if !ends {
                assert!(matches!(received, Ok(None)), "{role:?}");
                assert_eq!(session.access_end(), None);
                continue;
            }
            assert!(matches!(received, Err(Error::Unauthorized)), "{role:?}");
            assert_eq!(opened.elapsed(), Duration::from_secs(30));
            let sent = session.send(Signal::Disconnect).await;
            assert_eq!(sent, Err(Error::Unauthorized));
            // The watch spoke, long before its word would have run out.
            assert_eq!(session.access_end(), Some(AccessEnd::Unverifiable));
        }
    }

    /// A watch that stopped took nobody's access away. The host has to be able to tell that
    /// from an end that its access rule asked for.
    #[tokio::test]
    async fn a_host_session_ends_when_its_watch_stops_without_a_verdict() {
        let (mut session, _peer) = unanswered(Role::Host).await;
        assert!(matches!(session.receive(Duration::ZERO).await, Ok(None)));
        assert_eq!(session.access_end(), None);
        // The watch is the task that the session started last.
        session.tasks.last().unwrap().abort();
        assert!(matches!(
            session.receive(Duration::from_secs(1)).await,
            Err(Error::Unauthorized)
        ));
        session.close().await.unwrap();
        let kept = session.access_end();
        assert_eq!(
            kept,
            Some(AccessEnd::WatchStopped),
            "closing keeps the reason"
        );
    }

    /// Whoever made a host's session runs its watch, and the thread that does can be held up
    /// while another goes on using the session. Nothing then says that the peer may no longer
    /// stay, so the session has to end by the clock of whoever uses it.
    #[test]
    fn a_host_session_ends_by_its_own_clock_when_nothing_runs_its_watch() {
        let runtime = || {
            let mut runtime = tokio::runtime::Builder::new_current_thread();
            runtime.enable_all();
            runtime
        };
        let made_on = runtime().build().unwrap();
        let (mut session, _peer) = made_on.block_on(unanswered(Role::Host));
        // From here on nothing turns the runtime that the watch is a task of.
        let used_on = runtime().start_paused(true).build().unwrap();
        used_on.block_on(async {
            let opened = Instant::now();
            let received = session.receive(Duration::from_secs(600)).await;
            assert!(matches!(received, Err(Error::Unauthorized)));
            // Later than a watch that is run would have spoken, and no later than its word holds.
            let waited = opened.elapsed();
            let expected = Duration::from_secs(40)..=Duration::from_secs(50);
            assert!(expected.contains(&waited), "{waited:?}");
        });
        assert_eq!(session.access_end(), Some(AccessEnd::WatchStalled));
    }

    /// A media loop that finds work waiting on every turn never comes to a receive. It asks
    /// the session on each turn instead, and is told without a receive.
    #[tokio::test(start_paused = true)]
    async fn a_session_ended_for_access_says_so_to_a_loop_that_never_receives() {
        let (session, _peer) = unanswered(Role::Host).await;
        assert_eq!(session.check_access(), Ok(()));
        // Three re-checks go without an answer in this time.
        tokio::time::sleep(Duration::from_secs(31)).await;
        assert_eq!(session.check_access(), Err(Error::Unauthorized));
        assert_eq!(session.access_end(), Some(AccessEnd::Unverifiable));
    }

    /// A host reports a session that was ended for access by the reason it gives, so a peer
    /// that went away must give none, though the watch over it stops then too.
    #[tokio::test]
    async fn a_session_whose_peer_went_away_was_not_ended_for_access() {
        let (mut session, peer) = unanswered(Role::Host).await;
        drop(peer);
        assert!(matches!(
            session.receive(Duration::from_secs(1)).await,
            Err(Error::Closed)
        ));
        session.close().await.unwrap();
        assert_eq!(session.access_end(), None);
    }

    /// A pairing that is forgotten and a lease that nothing renewed end a LAN session with
    /// the same error. Only the first is what the owner asked for.
    #[cfg(feature = "experimental-lan")]
    #[tokio::test(start_paused = true)]
    async fn a_lan_session_says_whether_its_approval_was_taken_back_or_not_kept_up() {
        const LIFETIME: Duration = Duration::from_secs(2);
        for (is_taken_back, expected) in [
            (true, AccessEnd::LeaseWithdrawn),
            (false, AccessEnd::LeaseLapsed),
        ] {
            let (mut session, _peer) = bounded_pair(4096);
            let (lease, take_back) = crate::lan::session::Lease::fixture(LIFETIME);
            session.lease = Some(lease);
            assert_eq!(session.access_end(), None);
            if is_taken_back {
                take_back();
            } else {
                tokio::time::advance(LIFETIME).await;
            }
            assert!(matches!(
                session.receive(Duration::ZERO).await,
                Err(Error::Unauthorized)
            ));
            session.close().await.unwrap();
            assert_eq!(
                session.access_end(),
                Some(expected),
                "closing keeps the reason"
            );
        }
    }

    /// A host that stops LAN hosting while it runs ends the session that joined over LAN from
    /// the loop that let it in, while the session is in other hands and waits for its peer.
    /// A session over Tailscale gives that loop nothing to take back, so it goes on.
    #[cfg(feature = "experimental-lan")]
    #[tokio::test]
    async fn a_host_ends_a_lan_session_by_the_approval_it_kept_and_no_tailscale_one() {
        let (over_tailscale, _peer) = unanswered(Role::Host).await;
        assert!(over_tailscale.lan_approval().is_none());

        let (mut over_lan, _peer) = bounded_pair(4096);
        let lease = crate::lan::session::Lease::fixture(Duration::from_secs(60)).0;
        over_lan.end_with_lease(lease);
        let approval = over_lan.lan_approval().unwrap();
        let used_elsewhere = tokio::spawn(async move {
            let received = over_lan.receive(Duration::from_secs(30)).await;
            (received, over_lan.access_end())
        });
        // The receive is waiting by now.
        tokio::task::yield_now().await;
        approval.withdraw();
        let (received, ended) = timeout(Duration::from_secs(5), used_elsewhere)
            .await
            .expect("the session went on after its approval was withdrawn")
            .unwrap();
        assert!(matches!(received, Err(Error::Unauthorized)));
        // The pairing is kept, so this is not the end of a pairing that was forgotten.
        assert_eq!(ended, Some(AccessEnd::LanHostingOff));
    }

    /// A session made of a connection that nobody judged, as a viewer's is. It keeps no watch.
    async fn pair() -> (Session, TcpStream) {
        let (connection, peer) = connection().await;
        (Session::verified(connection, [7; 32]), peer)
    }

    #[tokio::test]
    async fn listening_as_a_host_makes_no_session_for_a_device_it_refuses() {
        for is_granted in [true, false] {
            let (verdict, mut peer) = judged(Role::Host, is_granted).await;
            let host = tokio::spawn(Session::greet(verdict));
            if !is_granted {
                assert!(matches!(host.await.unwrap(), Err(Error::NotPermitted)));
                assert_eq!(peer.read(&mut [0]).await.unwrap(), 0, "the peer was told");
                continue;
            }
            let Handshake::Hello { session, .. } = read_handshake(&mut peer).await.unwrap() else {
                panic!("expected the hello");
            };
            let echo = Handshake::Acknowledge {
                version: VERSION,
                session,
            };
            write_packet(&mut peer, &echo).await.unwrap();
            assert!(host.await.unwrap().is_ok());
        }
    }

    #[tokio::test]
    async fn connecting_as_a_host_makes_no_session_for_a_device_it_refuses() {
        for is_granted in [true, false] {
            let (verdict, mut peer) = judged(Role::Host, is_granted).await;
            let hello = Handshake::Hello {
                version: VERSION,
                session: [7; 32],
                host_node: "remote-fixture".into(),
                client_node: "local-fixture".into(),
            };
            write_packet(&mut peer, &hello).await.unwrap();
            let session = Session::answer(verdict).await;
            if is_granted {
                assert!(session.is_ok());
                let echoed = read_handshake(&mut peer).await;
                assert!(matches!(echoed, Ok(Handshake::Acknowledge { .. })));
                continue;
            }
            assert!(matches!(session, Err(Error::NotPermitted)));
            // The hello was left unread, so the close may reach the peer as a reset.
            match peer.read(&mut [0]).await {
                Ok(0) => (),
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => (),
                told => panic!("the peer was told: {told:?}"),
            }
        }
    }

    #[tokio::test]
    async fn partial_frame_survives_receive_timeout_and_replay_closes_session() {
        let (mut session, mut peer) = pair().await;
        let packet = Envelope {
            version: VERSION,
            session: [7; 32],
            sequence: 1,
            signal: Signal::Disconnect,
        };
        let payload = serde_json::to_vec(&packet).unwrap();
        peer.write_all(&(payload.len() as u32).to_be_bytes())
            .await
            .unwrap();
        peer.write_all(&payload[..3]).await.unwrap();
        assert!(session
            .receive(Duration::from_millis(5))
            .await
            .unwrap()
            .is_none());
        peer.write_all(&payload[3..]).await.unwrap();
        assert!(matches!(
            session.receive(Duration::from_secs(1)).await,
            Ok(Some(Signal::Disconnect))
        ));
        write_packet(&mut peer, &packet).await.unwrap();
        assert!(matches!(
            session.receive(Duration::from_secs(1)).await,
            Err(Error::InvalidProtocol)
        ));
        assert_eq!(session.send(Signal::Disconnect).await, Err(Error::Closed));
    }

    const SESSION: [u8; 32] = [7; 32];
    /// RDXI kinds as the Direct design and `rdx-input` number them.
    const DM_OFFER: u8 = 0x42;
    const DM_ANSWER: u8 = 0x85;
    const VIEWPORT: u8 = 0x41;
    const GRANT: u8 = 0x80;

    fn features(names: &[&str]) -> Features {
        Features::new(names.iter().map(|name| (*name).to_owned()).collect()).unwrap()
    }

    fn nodes(local: &str, remote: &str) -> VerifiedConnection {
        VerifiedConnection {
            local_node: local.into(),
            remote_node: remote.into(),
        }
    }

    fn other(end: Role) -> Role {
        match end {
            Role::Host => Role::Viewer,
            Role::Viewer => Role::Host,
        }
    }

    /// What admission settles for one end of a `direct` session with input and viewport.
    fn direct(end: Role) -> Negotiated {
        Negotiated {
            transport: Transport::Direct,
            features: features(&["input", "viewport"]),
            host_key: None,
            end,
            instance: "a".repeat(64).parse().unwrap(),
        }
    }

    /// One end of a session that settled `transport` and the features `names`, over a pipe
    /// whose other end the test reads and writes frames on. It rests on nothing that could
    /// end it for access.
    fn end_of(
        transport: Transport,
        end: Role,
        names: &[&str],
    ) -> (Session, tokio::io::DuplexStream) {
        let (stream, peer) = tokio::io::duplex(65536);
        let (reader, writer) = tokio::io::split(stream);
        let wiring = Wiring {
            carried: Carried {
                transport,
                features: features(names),
                end: Some(end),
                is_lan: false,
            },
            farewell: None,
        };
        let identity = identity().try_into().unwrap();
        (
            Session::wired(reader, writer, SESSION, identity, wiring),
            peer,
        )
    }

    fn direct_end(end: Role) -> (Session, tokio::io::DuplexStream) {
        end_of(Transport::Direct, end, &["input", "viewport"])
    }

    /// The two ends of one `direct` session over Tailscale: the host's, which keeps a watch
    /// over the device it let in, and the viewer's.
    async fn direct_pair() -> (Session, Session) {
        let (incoming, outgoing) = sockets().await;
        let host = AuthorizedConnection::granted_fixture(incoming, identity());
        let host = Verdict::for_role(host, Role::Host).admitted().unwrap();
        let viewer = nodes("remote-fixture", "local-fixture");
        let viewer = AuthorizedConnection::fixture(outgoing, viewer);
        (
            Session::admitted(host, SESSION, direct(Role::Host)),
            Session::admitted(viewer, SESSION, direct(Role::Viewer)),
        )
    }

    /// An RDXI version 1 message of `kind`, `length` bytes long.
    fn rdxi(kind: u8, length: usize) -> Vec<u8> {
        let mut message = [b"RDXI\x01".as_slice(), &[kind]].concat();
        message.resize(length, 0);
        message
    }

    fn frame(sequence: u64, signal: Signal) -> Envelope {
        Envelope {
            version: VERSION,
            session: SESSION,
            sequence,
            signal,
        }
    }

    fn kind_of(signal: &Signal) -> &'static str {
        match signal {
            Signal::Disconnect => "disconnect",
            Signal::Direct { .. } => "direct",
            Signal::Control { .. } => "control",
            Signal::Ended { .. } => "ended",
            Signal::Clipboard { .. } => "clipboard",
            Signal::Still { .. } => "still",
            Signal::Offer { .. } | Signal::Answer { .. } | Signal::Ice { .. } => "webrtc",
        }
    }

    /// A `webrtc` session carries none of the kinds of a `direct` one, whatever else its two
    /// ends settled: each is refused where it would be sent, and ends the session where it
    /// arrives from the end that may send it in a `direct` session.
    #[tokio::test]
    async fn a_webrtc_session_neither_sends_nor_accepts_the_kinds_of_a_direct_session() {
        let settled = ["input", "viewport"];
        let kinds = || {
            let (offer, viewport) = (rdxi(DM_OFFER, 72), rdxi(VIEWPORT, 10));
            let stopped = EndReason::HostStopped;
            [
                (Role::Viewer, Signal::Direct { message: offer }),
                (Role::Viewer, Signal::Control { message: viewport }),
                (Role::Host, Signal::Ended { reason: stopped }),
            ]
        };
        for (sender, signal) in kinds() {
            let (mut session, mut peer) = end_of(Transport::Webrtc, sender, &settled);
            let refused = match &signal {
                Signal::Direct { message } => session.enqueue_direct(message).map(drop),
                Signal::Control { message } => session.enqueue_control(message).map(drop),
                _ => session.enqueue_host_stopped().map(drop),
            };
            assert_eq!(refused, Err(Error::InvalidProtocol));
            assert!(matches!(
                session.enqueue(signal),
                Err(Error::InvalidProtocol)
            ));
            // Nothing of the refused signal reached the wire: the next frame is the first.
            session.send(Signal::Disconnect).await.unwrap();
            let first = read_envelope(&mut peer).await;
            assert_eq!(first.sequence, 1);
            assert!(matches!(first.signal, Signal::Disconnect));
        }
        for (sender, signal) in kinds() {
            let (mut session, mut peer) = end_of(Transport::Webrtc, other(sender), &settled);
            write_packet(&mut peer, &frame(1, signal)).await.unwrap();
            assert!(matches!(
                session.receive(Duration::from_secs(1)).await,
                Err(Error::InvalidProtocol)
            ));
        }
    }

    #[tokio::test]
    async fn a_direct_session_carries_its_own_kinds_each_way() {
        let (mut host, mut viewer) = direct_pair().await;
        let wait = Duration::from_secs(5);

        let offer = rdxi(DM_OFFER, 72);
        let sent = viewer.enqueue_direct(&offer).unwrap().unwrap();
        let received = host.receive(wait).await;
        assert!(matches!(received, Ok(Some(Signal::Direct { message })) if message == offer));
        sent.complete().await.unwrap();

        let answer = rdxi(DM_ANSWER, 56);
        let sent = host.enqueue_direct(&answer).unwrap().unwrap();
        let received = viewer.receive(wait).await;
        assert!(matches!(received, Ok(Some(Signal::Direct { message })) if message == answer));
        sent.complete().await.unwrap();

        let viewport = rdxi(VIEWPORT, 10);
        let sent = viewer.enqueue_control(&viewport).unwrap().unwrap();
        let received = host.receive(wait).await;
        assert!(matches!(received, Ok(Some(Signal::Control { message })) if message == viewport));
        sent.complete().await.unwrap();

        // The address the viewer was let in over, which it compares with the host's offered
        // media addresses.
        let loopback = std::net::Ipv4Addr::LOCALHOST.into();
        assert_eq!(viewer.peer_ip(), Some(loopback));
        host.close().await.unwrap();
        viewer.close().await.unwrap();
    }

    /// One signal, the end that sends it, and whether a `direct` session with input and
    /// viewport carries it from that end.
    fn direct_session_cases() -> Vec<(&'static str, Role, Signal, bool)> {
        use EndReason::{HostStopped, LanHostingOff};
        use Role::{Host, Viewer};
        let raw = |message| Signal::Direct { message };
        let direct = |kind, length| raw(rdxi(kind, length));
        let control = |kind, length| Signal::Control {
            message: rdxi(kind, length),
        };
        let ended = |reason| Signal::Ended { reason };
        let sdp = || "v=0".to_owned();
        let candidate = Signal::Ice {
            mid: "0".into(),
            mline: 0,
            candidate: "candidate:1".into(),
        };
        let version_2 = [b"RDXI\x02\x42".as_slice(), &[0; 66]].concat();
        vec![
            ("the shortest direct", Viewer, direct(DM_OFFER, 12), true),
            ("the longest direct", Host, direct(DM_ANSWER, 128), true),
            ("the shortest control", Viewer, control(VIEWPORT, 6), true),
            (
                "the longest control",
                Viewer,
                control(VIEWPORT, 12313),
                true,
            ),
            ("a host that stops", Host, ended(HostStopped), true),
            (
                "direct below its prefix",
                Viewer,
                direct(DM_OFFER, 11),
                false,
            ),
            (
                "direct past its bound",
                Viewer,
                direct(DM_OFFER, 129),
                false,
            ),
            (
                "control without a kind",
                Viewer,
                control(VIEWPORT, 5),
                false,
            ),
            (
                "control past its bound",
                Viewer,
                control(VIEWPORT, 12314),
                false,
            ),
            (
                "bytes that are no RDXI message",
                Viewer,
                raw(vec![0; 72]),
                false,
            ),
            ("another RDXI wire version", Viewer, raw(version_2), false),
            (
                "the host's kind from the viewer",
                Viewer,
                direct(DM_ANSWER, 56),
                false,
            ),
            (
                "the viewer's kind from the host",
                Host,
                direct(DM_OFFER, 72),
                false,
            ),
            ("the viewer's state", Viewer, direct(0x43, 16), true),
            ("the host's state", Host, direct(0x86, 16), true),
            ("the host's address list", Host, direct(0x87, 64), true),
            (
                "a viewer's kind that is no DM kind",
                Viewer,
                direct(0x44, 16),
                false,
            ),
            (
                "a control kind as direct",
                Viewer,
                direct(VIEWPORT, 12),
                false,
            ),
            (
                "a host's kind that is no DM kind",
                Host,
                direct(0x88, 16),
                false,
            ),
            ("the grant from the host", Host, direct(GRANT, 24), false),
            (
                "the grant from the viewer",
                Viewer,
                direct(GRANT, 24),
                false,
            ),
            ("the grant as control", Host, control(GRANT, 24), false),
            (
                "the viewport from the host",
                Host,
                control(VIEWPORT, 10),
                false,
            ),
            (
                "a viewer's control kind without a row",
                Viewer,
                control(0x7f, 7),
                false,
            ),
            (
                "a host's control kind without a row",
                Host,
                control(0xff, 64),
                false,
            ),
            (
                "a direct kind as control",
                Viewer,
                control(DM_OFFER, 72),
                false,
            ),
            ("an offer", Viewer, Signal::Offer { sdp: sdp() }, false),
            ("an answer", Host, Signal::Answer { sdp: sdp() }, false),
            ("a candidate", Host, candidate, false),
            (
                "an end said by the viewer",
                Viewer,
                ended(HostStopped),
                false,
            ),
            (
                "LAN hosting off, over Tailscale",
                Host,
                ended(LanHostingOff),
                false,
            ),
        ]
    }

    /// A `direct` session takes a message only within its kind's bounds, as an RDXI message,
    /// and from the end its kind flows from. Anything else sends nothing where it would be
    /// sent, and ends the session where it arrives.
    #[tokio::test]
    async fn a_direct_session_takes_a_message_only_in_bounds_and_from_the_end_it_flows_from() {
        for (case, sender, signal, is_carried) in direct_session_cases() {
            let (mut session, mut peer) = direct_end(sender);
            let stopped = EndReason::HostStopped;
            let sent = match signal {
                Signal::Direct { message } => session.enqueue_direct(&message),
                Signal::Control { message } => session.enqueue_control(&message),
                Signal::Ended { reason } if reason == stopped => {
                    session.enqueue_host_stopped().map(Some)
                }
                // No call sends another word: the session writes those itself.
                Signal::Ended { .. } => continue,
                other => session.enqueue(other).map(Some),
            };
            if is_carried {
                let receipt = sent.unwrap().expect(case);
                assert_eq!(read_envelope(&mut peer).await.sequence, 1, "{case}");
                receipt.complete().await.unwrap();
                continue;
            }
            assert!(matches!(sent, Err(Error::InvalidProtocol)), "{case}");
            // The session is open, and nothing of the refused signal reached the wire.
            session.send(Signal::Disconnect).await.unwrap();
            let first = read_envelope(&mut peer).await;
            assert_eq!((first.sequence, kind_of(&first.signal)), (1, "disconnect"));
        }
        for (case, sender, signal, is_carried) in direct_session_cases() {
            let (mut session, mut peer) = direct_end(other(sender));
            write_packet(&mut peer, &frame(1, signal)).await.unwrap();
            let received = session.receive(Duration::from_secs(1)).await;
            if is_carried {
                assert!(matches!(received, Ok(Some(_))), "{case}");
            } else {
                assert!(matches!(received, Err(Error::InvalidProtocol)), "{case}");
            }
        }

        // The viewport is carried only where both ends settled on it at admission.
        let viewport = rdxi(VIEWPORT, 10);
        let (mut viewer, _peer) = end_of(Transport::Direct, Role::Viewer, &["input"]);
        let sent = viewer.enqueue_control(&viewport).map(drop);
        assert_eq!(sent, Err(Error::InvalidProtocol));
        let (mut host, mut peer) = end_of(Transport::Direct, Role::Host, &["input"]);
        let control = Signal::Control { message: viewport };
        write_packet(&mut peer, &frame(1, control)).await.unwrap();
        assert!(matches!(
            host.receive(Duration::from_secs(1)).await,
            Err(Error::InvalidProtocol)
        ));
    }

    /// The cursor kinds, the quality kinds, AUDIO_STATE and the display kinds: each is carried
    /// only by a `direct` session whose ends settled on its own feature, and only from its own
    /// end. Another feature settled in its place carries nothing. The message is the kind and
    /// zeros to 32 bytes, which is no well-formed AUDIO_STATE (8 bytes), QUALITY_STATE (40),
    /// DISPLAY_SELECT or DISPLAY_READY (10) or DISPLAY_STATE (24 and 24 a display): whether a
    /// body is well formed is for the end that reads it, never for the session.
    #[tokio::test(start_paused = true)]
    async fn feature_kinds_require_direct_settlement_of_their_feature_and_the_right_end() {
        let kinds = [
            (0x40, Role::Viewer, FEATURE_CURSOR),
            (0x81, Role::Host, FEATURE_CURSOR),
            (0x82, Role::Host, FEATURE_CURSOR),
            (0x83, Role::Host, FEATURE_CURSOR),
            (0x84, Role::Host, FEATURE_CURSOR),
            // QUALITY_REQUEST and QUALITY_STATE, by the bytes the wire carries.
            (0x44, Role::Viewer, FEATURE_QUALITY),
            (0x88, Role::Host, FEATURE_QUALITY),
            // AUDIO_STATE.
            (0x89, Role::Host, FEATURE_AUDIO),
            // DISPLAY_SELECT, DISPLAY_READY and DISPLAY_STATE.
            (0x45, Role::Viewer, FEATURE_DISPLAYS),
            (0x46, Role::Viewer, FEATURE_DISPLAYS),
            (0x8a, Role::Host, FEATURE_DISPLAYS),
            // APP_OPEN, APP_WINDOW_SIZE, APP_WINDOW_STATE and APP_ICON.
            (0x47, Role::Viewer, FEATURE_APP_WINDOW),
            (0x48, Role::Viewer, FEATURE_APP_WINDOW),
            (0x8b, Role::Host, FEATURE_APP_WINDOW),
            (0x8c, Role::Host, FEATURE_APP_WINDOW),
            // MIC_REQUEST and MIC_STATE.
            (0x49, Role::Viewer, FEATURE_MICROPHONE),
            (0x8d, Role::Host, FEATURE_MICROPHONE),
        ];
        let every = [
            FEATURE_CURSOR,
            FEATURE_VIEWPORT,
            FEATURE_CLIPBOARD,
            FEATURE_QUALITY,
            FEATURE_AUDIO,
            FEATURE_DISPLAYS,
            FEATURE_APP_WINDOW,
            FEATURE_MICROPHONE,
        ];
        for transport in [Transport::Direct, Transport::Webrtc] {
            for (kind, right_end, feature) in kinds {
                let others: Vec<&str> = every.into_iter().filter(|name| *name != feature).collect();
                for (settled, names) in [
                    ("none", &[][..]),
                    ("others", &others[..]),
                    ("own", &[feature][..]),
                ] {
                    for sender in [Role::Host, Role::Viewer] {
                        let accepted = transport == Transport::Direct
                            && settled == "own"
                            && sender == right_end;
                        let message = rdxi(kind, 32);
                        let case = format!("{transport:?} {settled} {kind:#x} {sender:?}");
                        let (mut sending, mut peer) = end_of(transport, sender, names);
                        let sent = sending.enqueue_control(&message);
                        if accepted {
                            let sent = sent.unwrap().unwrap();
                            let received = read_envelope(&mut peer).await;
                            assert!(
                                matches!(received.signal, Signal::Control { message: carried } if carried == message),
                                "{case} sent"
                            );
                            sent.complete().await.unwrap();
                        } else {
                            assert_eq!(sent.map(drop), Err(Error::InvalidProtocol), "{case} sent");
                            sending.send(Signal::Disconnect).await.unwrap();
                            let first = read_envelope(&mut peer).await;
                            assert_eq!((first.sequence, kind_of(&first.signal)), (1, "disconnect"));
                        }
                        sending.close().await.unwrap();

                        let (mut receiving, mut peer) = end_of(transport, other(sender), names);
                        let control = Signal::Control {
                            message: message.clone(),
                        };
                        write_packet(&mut peer, &frame(1, control)).await.unwrap();
                        let received = receiving.receive(Duration::from_secs(1)).await;
                        if accepted {
                            assert!(
                                matches!(received, Ok(Some(Signal::Control { message: carried })) if carried == message),
                                "{case} received"
                            );
                            receiving.close().await.unwrap();
                        } else {
                            assert!(
                                matches!(received, Err(Error::InvalidProtocol)),
                                "{case} received"
                            );
                            assert_eq!(
                                receiving.send(Signal::Disconnect).await,
                                Err(Error::Closed)
                            );
                        }
                    }
                }
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn clipboard_requires_settlement_on_direct_in_both_directions_only() {
        for transport in [Transport::Direct, Transport::Webrtc] {
            for settled in [false, true] {
                let names = if settled {
                    &[FEATURE_CLIPBOARD][..]
                } else {
                    &[]
                };
                for sender in [Role::Host, Role::Viewer] {
                    let accepted = transport == Transport::Webrtc || settled;
                    let case = format!("{transport:?} {settled} {sender:?}");
                    let (mut sending, mut peer) = end_of(transport, sender, names);
                    let sent = sending.enqueue_clipboard(clipboard_chunk(vec![1]));
                    if accepted {
                        let sent = sent.unwrap().unwrap();
                        let received = read_envelope(&mut peer).await;
                        assert!(
                            matches!(received.signal, Signal::Clipboard { message: ClipboardMessage::Chunk { bytes, .. } } if bytes == [1]),
                            "{case} sent"
                        );
                        sent.complete().await.unwrap();
                    } else {
                        assert_eq!(sent.map(drop), Err(Error::InvalidProtocol), "{case} sent");
                        sending.send(Signal::Disconnect).await.unwrap();
                        let first = read_envelope(&mut peer).await;
                        assert_eq!((first.sequence, kind_of(&first.signal)), (1, "disconnect"));
                    }
                    sending.close().await.unwrap();

                    let (mut receiving, mut peer) = end_of(transport, other(sender), names);
                    let clipboard = Signal::Clipboard {
                        message: clipboard_chunk(vec![1]),
                    };
                    write_packet(&mut peer, &frame(1, clipboard)).await.unwrap();
                    let received = receiving.receive(Duration::from_secs(1)).await;
                    if accepted {
                        assert!(
                            matches!(received, Ok(Some(Signal::Clipboard { message: ClipboardMessage::Chunk { bytes, .. } })) if bytes == [1]),
                            "{case} received"
                        );
                        receiving.close().await.unwrap();
                    } else {
                        assert!(
                            matches!(received, Err(Error::InvalidProtocol)),
                            "{case} received"
                        );
                        assert_eq!(receiving.send(Signal::Disconnect).await, Err(Error::Closed));
                    }
                }
            }
        }
    }

    /// What is no frame of a kind at all ends the session too: a message that is no base64,
    /// a field or a word the kind does not have, and a kind no build has.
    #[tokio::test]
    async fn a_garbled_signal_ends_a_direct_session() {
        use base64::{engine::general_purpose::STANDARD, Engine};
        use serde_json::json;
        let viewport = STANDARD.encode(rdxi(VIEWPORT, 10));
        for (case, receiver, signal) in [
            (
                "no base64",
                Role::Host,
                json!({"kind": "direct", "message": "****************"}),
            ),
            (
                "a field the kind does not have",
                Role::Host,
                json!({"kind": "control", "message": viewport, "feature": "viewport"}),
            ),
            (
                "a word no host says",
                Role::Viewer,
                json!({"kind": "ended", "reason": "pairing_removed"}),
            ),
            (
                "a kind no build has",
                Role::Viewer,
                json!({"kind": "cursor", "message": viewport}),
            ),
        ] {
            let (mut session, mut peer) = direct_end(receiver);
            let garbled = Envelope {
                version: VERSION,
                session: SESSION,
                sequence: 1,
                signal,
            };
            write_packet(&mut peer, &garbled).await.unwrap();
            assert!(
                matches!(
                    session.receive(Duration::from_secs(1)).await,
                    Err(Error::InvalidProtocol)
                ),
                "{case}"
            );
        }
    }

    /// A full lane sends nothing and ends nothing: the caller keeps its message and offers
    /// it again once it observed a receipt. Until then a signal counts, written or not.
    #[tokio::test]
    async fn a_full_direct_or_control_lane_returns_nothing_and_leaves_the_session_open() {
        let (mut viewer, mut peer) = direct_end(Role::Viewer);
        let (offer, viewport) = (rdxi(DM_OFFER, 72), rdxi(VIEWPORT, 10));
        let mut direct = Vec::new();
        for _ in 0..DIRECT_QUEUE {
            direct.push(viewer.enqueue_direct(&offer).unwrap().expect("room"));
        }
        let mut control = Vec::new();
        for _ in 0..CONTROL_QUEUE {
            control.push(viewer.enqueue_control(&viewport).unwrap().expect("room"));
        }
        assert!(viewer.enqueue_direct(&offer).unwrap().is_none());
        assert!(viewer.enqueue_control(&viewport).unwrap().is_none());
        for sequence in 1..=(DIRECT_QUEUE + CONTROL_QUEUE) as u64 {
            assert_eq!(read_envelope(&mut peer).await.sequence, sequence);
        }
        assert!(viewer.enqueue_direct(&offer).unwrap().is_none());
        direct.pop().unwrap().complete().await.unwrap();
        let again = viewer.enqueue_direct(&offer).unwrap();
        assert!(again.is_some(), "no room after a receipt was observed");
        assert!(viewer.enqueue_control(&viewport).unwrap().is_none());
        control.pop().unwrap().complete().await.unwrap();
        let again = (again, viewer.enqueue_control(&viewport).unwrap());
        assert!(again.1.is_some(), "no room after a receipt was observed");
        assert!(viewer.failure.borrow().is_none());
        viewer.close().await.unwrap();
    }

    #[tokio::test]
    async fn the_writer_takes_disconnect_then_direct_then_control_then_clipboard() {
        let (mut viewer, mut peer) = end_of(
            Transport::Direct,
            Role::Viewer,
            &["input", FEATURE_VIEWPORT, FEATURE_CLIPBOARD],
        );
        let clipboard = viewer.enqueue_clipboard(clipboard_chunk(vec![1]));
        let control = viewer.enqueue_control(&rdxi(VIEWPORT, 10));
        let direct = viewer.enqueue_direct(&rdxi(DM_OFFER, 72));
        let disconnect = viewer.enqueue(Signal::Disconnect).unwrap();
        let mut written = Vec::new();
        for sequence in 1..=4 {
            let frame = read_envelope(&mut peer).await;
            assert_eq!(frame.sequence, sequence);
            written.push(kind_of(&frame.signal));
        }
        assert_eq!(written, ["disconnect", "direct", "control", "clipboard"]);
        disconnect.complete().await.unwrap();
        for receipt in [direct, control, clipboard] {
            receipt.unwrap().unwrap().complete().await.unwrap();
        }
        viewer.close().await.unwrap();
    }

    /// Writes `count` frames of `signal` to a session at once and has the session take
    /// them all.
    async fn taken(
        session: &mut Session,
        peer: &mut tokio::io::DuplexStream,
        sequence: &mut u64,
        count: usize,
        signal: impl Fn() -> Signal,
    ) -> Result<(), Error> {
        for _ in 0..count {
            *sequence += 1;
            write_packet(peer, &frame(*sequence, signal()))
                .await
                .unwrap();
        }
        for _ in 0..count {
            let received = session.receive(Duration::from_secs(1)).await?;
            assert!(received.is_some(), "a written signal did not arrive");
        }
        Ok(())
    }

    /// A host takes 32 `direct` and 32 `control` signals in one second, each counted by
    /// itself, and one more of either ends the session. A viewer counts nothing: it is the
    /// host that a device it let in must not be able to keep busy.
    #[tokio::test(start_paused = true)]
    async fn a_host_ends_a_direct_session_that_floods_it_with_direct_or_control_signals() {
        let offer = || Signal::Direct {
            message: rdxi(DM_OFFER, 72),
        };
        let viewport = || Signal::Control {
            message: rdxi(VIEWPORT, 10),
        };
        let answer = || Signal::Direct {
            message: rdxi(DM_ANSWER, 56),
        };
        let flood = Err(Error::LimitExceeded);

        let (mut host, mut peer) = direct_end(Role::Host);
        let mut sent = 0;
        assert_eq!(
            taken(&mut host, &mut peer, &mut sent, 32, offer).await,
            Ok(())
        );
        assert_eq!(
            taken(&mut host, &mut peer, &mut sent, 32, viewport).await,
            Ok(())
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(
            taken(&mut host, &mut peer, &mut sent, 32, offer).await,
            Ok(())
        );
        assert_eq!(
            taken(&mut host, &mut peer, &mut sent, 1, offer).await,
            flood
        );

        let (mut host, mut peer) = direct_end(Role::Host);
        let mut sent = 0;
        assert_eq!(
            taken(&mut host, &mut peer, &mut sent, 32, viewport).await,
            Ok(())
        );
        assert_eq!(
            taken(&mut host, &mut peer, &mut sent, 1, viewport).await,
            flood
        );

        let (mut viewer, mut peer) = direct_end(Role::Viewer);
        let mut sent = 0;
        assert_eq!(
            taken(&mut viewer, &mut peer, &mut sent, 40, answer).await,
            Ok(())
        );
    }

    /// The frames in `bytes`, which must hold nothing else.
    fn frames(bytes: Vec<u8>) -> Vec<Envelope> {
        let mut reader = FrameReader {
            input: bytes,
            frame_started: None,
        };
        let mut frames = Vec::new();
        while let Some((frame, _)) = reader.take().unwrap() {
            frames.push(frame);
        }
        assert!(reader.input.is_empty(), "a frame was cut short");
        frames
    }

    /// Everything a session's peer reads from where it stands until the connection closes.
    async fn rest_of(peer: &mut (impl AsyncRead + Unpin)) -> Vec<u8> {
        let mut rest = Vec::new();
        timeout(Duration::from_secs(5), peer.read_to_end(&mut rest))
            .await
            .expect("the connection stayed open")
            .unwrap();
        rest
    }

    /// A host tells the device it ends a `direct` session with what ended it, in the word for
    /// the true reason: a fault of the host, or a Tailscale that gave no answer, is never told
    /// as access that was removed, and a peer that fails identity is told nothing. The frame
    /// is the last thing on the connection, and from the failed check on no caller writes.
    #[tokio::test]
    async fn a_host_tells_the_device_why_its_direct_session_ended_and_writes_nothing_after() {
        use AccessEnd::*;
        use Transport::{Direct, Webrtc};
        for (transport, end, told) in [
            (Direct, NotGranted, Some(EndReason::AccessRemoved)),
            (Direct, Unverifiable, Some(EndReason::AccessUnverified)),
            (Direct, WatchStopped, Some(EndReason::AccessUnverified)),
            (Direct, WatchStalled, Some(EndReason::AccessUnverified)),
            (Direct, IdentityLost, None),
            // Only a `direct` session has the frame.
            (Webrtc, NotGranted, None),
        ] {
            let case = format!("{transport:?} {}", end.word());
            let (verdict, mut peer) = judged(Role::Host, true).await;
            let negotiated = Negotiated {
                transport,
                ..direct(Role::Host)
            };
            let mut host = Session::admitted(verdict.admitted().unwrap(), SESSION, negotiated);
            // As the host's watch takes its word back.
            host.vouching.as_ref().unwrap().end(end);
            assert_eq!(host.check_access(), Err(Error::Unauthorized), "{case}");
            assert_eq!(host.access_end(), Some(end), "{case}");
            let later = host.enqueue(Signal::Disconnect).map(drop);
            assert_eq!(later, Err(Error::Unauthorized), "{case}");
            let later = host.enqueue_host_stopped().map(drop);
            assert_eq!(later, Err(Error::Unauthorized), "{case}");
            host.close().await.unwrap();

            let said: Vec<_> = frames(rest_of(&mut peer).await)
                .iter()
                .map(|frame| match frame.signal {
                    Signal::Ended { reason } => (frame.sequence, Some(reason)),
                    _ => (frame.sequence, None),
                })
                .collect();
            let expected: Vec<_> = told.map(|reason| (1, Some(reason))).into_iter().collect();
            assert_eq!(said, expected, "{case}");
        }
    }

    /// A host has one word. One that said it is stopping says no second when the session
    /// ends for access before it is closed: the joining side would take the second for a
    /// protocol error, and read a host that stopped as one that broke the protocol.
    #[tokio::test]
    async fn a_host_that_said_it_is_stopping_says_no_second_word() {
        let (verdict, mut peer) = judged(Role::Host, true).await;
        let mut host = Session::admitted(verdict.admitted().unwrap(), SESSION, direct(Role::Host));
        let stopped = host.enqueue_host_stopped().unwrap();
        stopped.complete().await.unwrap();
        host.vouching.as_ref().unwrap().end(AccessEnd::NotGranted);
        assert_eq!(host.check_access(), Err(Error::Unauthorized));
        host.close().await.unwrap();
        let said: Vec<_> = frames(rest_of(&mut peer).await)
            .iter()
            .map(|frame| (frame.sequence, kind_of(&frame.signal)))
            .collect();
        assert_eq!(said, [(1, "ended")]);
    }

    /// The host's end of a `direct` session over two streams, which tells its peer why it
    /// ends for access by what `farewell` keeps.
    fn host_end_saying_why(
        reader: impl AsyncRead + Unpin + Send + 'static,
        writer: impl AsyncWrite + Unpin + Send + 'static,
        farewell: Farewell,
        is_lan: bool,
    ) -> Session {
        let wiring = Wiring {
            carried: Carried {
                transport: Transport::Direct,
                features: features(&["input", "viewport"]),
                end: Some(Role::Host),
                is_lan,
            },
            farewell: Some(farewell),
        };
        let identity = identity().try_into().unwrap();
        Session::wired(reader, writer, SESSION, identity, wiring)
    }

    /// A pairing store that is closed under an open session takes the session's approval
    /// back and removes no pairing. The host's session says so in its own reason, and tells
    /// the device that its access could not be verified: never that the pairing was removed,
    /// which would have the device's owner pair again for nothing.
    #[cfg(feature = "experimental-lan")]
    #[tokio::test]
    async fn a_store_closed_under_a_lan_session_is_told_as_unverified_and_never_as_removed() {
        let (stream, mut peer) = tokio::io::duplex(65536);
        let (reader, writer) = tokio::io::split(stream);
        let (lease, close_store) =
            crate::lan::session::Lease::fixture_of_a_store(Duration::from_secs(60));
        let farewell = Farewell {
            vouching: None,
            lease: Some(lease.clone()),
            last_word: None,
        };
        let mut host = host_end_saying_why(reader, writer, farewell, true);
        host.end_with_lease(lease);
        assert_eq!(host.check_access(), Ok(()));

        close_store();
        let received = host.receive(Duration::from_secs(5)).await;
        assert!(matches!(received, Err(Error::Unauthorized)));
        assert_eq!(host.access_end(), Some(AccessEnd::LanStoreClosed));
        host.close().await.unwrap();
        let said: Vec<_> = frames(rest_of(&mut peer).await)
            .iter()
            .map(|frame| match frame.signal {
                Signal::Ended { reason } => Some(reason),
                _ => None,
            })
            .collect();
        assert_eq!(said, [Some(EndReason::AccessUnverified)]);
    }

    /// A stream that ends its session's access, as another thread's check or the watch can,
    /// at the moment the session's first frame is written whole.
    struct EndsAccessAfterFirstFrame<W> {
        writer: W,
        end: Option<Box<dyn FnOnce() + Send>>,
    }

    impl<W: AsyncWrite + Unpin> AsyncWrite for EndsAccessAfterFirstFrame<W> {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            context: &mut std::task::Context<'_>,
            bytes: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::pin::Pin::new(&mut self.writer).poll_write(context, bytes)
        }
        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            context: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let flushed = std::pin::Pin::new(&mut self.writer).poll_flush(context);
            if flushed.is_ready() {
                if let Some(end) = self.end.take() {
                    end();
                }
            }
            flushed
        }
        fn poll_shutdown(
            mut self: std::pin::Pin<&mut Self>,
            context: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.writer).poll_shutdown(context)
        }
    }

    /// The host's one word is the one it wrote. A host that enqueued that it is stopping,
    /// and whose session ends for access before that frame is written, has said nothing
    /// yet: its peer is still told why the session ended, in the word for the true reason.
    #[tokio::test]
    async fn a_host_whose_stopping_word_was_not_written_yet_still_says_why_access_ended() {
        let (stream, mut peer) = tokio::io::duplex(65536);
        let (reader, writer) = tokio::io::split(stream);
        let vouching = AccessWatch::new(crate::access::watch::Recheck::new(
            Authority::unavailable_fixture(),
            "192.0.2.1:1".parse().unwrap(),
            "192.0.2.2:1".parse().unwrap(),
            identity(),
        ))
        .vouching();
        let failure = Arc::new(OnceLock::<watch::Sender<Option<Error>>>::new());
        let end = {
            let (vouching, failure) = (vouching.clone(), Arc::clone(&failure));
            move || {
                vouching.end(AccessEnd::NotGranted);
                fail(failure.get().unwrap(), Error::Unauthorized);
            }
        };
        let writer = EndsAccessAfterFirstFrame {
            writer,
            end: Some(Box::new(end)),
        };
        let farewell = Farewell {
            vouching: Some(vouching.clone()),
            #[cfg(feature = "experimental-lan")]
            lease: None,
            #[cfg(feature = "experimental-lan")]
            last_word: None,
        };
        let mut host = host_end_saying_why(reader, writer, farewell, false);
        host.vouching = Some(vouching);
        failure.set(host.failure.clone()).ok().unwrap();

        // The writer takes the word off its lane first and writes what waited before it.
        // Access ends as that frame is written, with the word still unwritten.
        let earlier = host.enqueue_direct(&rdxi(DM_ANSWER, 56)).unwrap().unwrap();
        let _stopped = host.enqueue_host_stopped().unwrap();
        assert_eq!(earlier.complete().await, Err(Error::Unauthorized));
        host.close().await.unwrap();
        let said: Vec<_> = frames(rest_of(&mut peer).await)
            .iter()
            .map(|frame| match frame.signal {
                Signal::Ended { reason } => (frame.sequence, Some(reason)),
                _ => (frame.sequence, None),
            })
            .collect();
        assert_eq!(said, [(1, None), (2, Some(EndReason::AccessRemoved))]);
    }

    /// A host closes behind its word, and a receive gives a failure of the connection before
    /// a signal that still waits. The word that was read is kept all the same, so the joining
    /// side can tell its person why and not that the connection was lost. A word the session
    /// refuses is none.
    #[tokio::test]
    async fn the_hosts_word_is_kept_when_the_connection_fails_before_it_is_received() {
        let ended = |reason| Signal::Ended { reason };
        let (mut viewer, mut peer) = direct_end(Role::Viewer);
        assert_eq!(viewer.ended_by_host(), None);
        let removed = EndReason::AccessRemoved;
        write_packet(&mut peer, &frame(1, ended(removed)))
            .await
            .unwrap();
        wait_for_inbound(&viewer, 1).await;
        fail(&viewer.failure, Error::Io);
        let received = viewer.receive(Duration::from_secs(1)).await;
        assert!(matches!(received, Err(Error::Io)));
        assert_eq!(viewer.ended_by_host(), Some(removed));

        let (mut viewer, mut peer) = direct_end(Role::Viewer);
        let lan_off = ended(EndReason::LanHostingOff);
        write_packet(&mut peer, &frame(1, lan_off)).await.unwrap();
        let received = viewer.receive(Duration::from_secs(1)).await;
        assert!(matches!(received, Err(Error::InvalidProtocol)));
        assert_eq!(viewer.ended_by_host(), None);
    }

    /// The frame is the session's own: a host whose watch ends the session does nothing for
    /// it. The viewer's session reads it as its last signal, in the sequence of the frames
    /// before it, and then finds the connection closed.
    #[tokio::test(start_paused = true)]
    async fn a_viewer_reads_the_hosts_word_as_the_last_signal_of_its_session() {
        let (mut host, mut viewer) = direct_pair().await;
        let answer = host.enqueue_direct(&rdxi(DM_ANSWER, 56)).unwrap().unwrap();
        answer.complete().await.unwrap();
        // Three re-checks of the host's watch go without an answer.
        let received = host.receive(Duration::from_secs(60)).await;
        assert!(matches!(received, Err(Error::Unauthorized)));
        assert_eq!(host.access_end(), Some(AccessEnd::Unverifiable));

        // What follows waits for the socket and not for the clock.
        tokio::time::resume();
        let wait = Duration::from_secs(5);
        let first = viewer.receive(wait).await;
        assert!(matches!(first, Ok(Some(Signal::Direct { .. }))));
        let unverified = EndReason::AccessUnverified;
        let last = viewer.receive(wait).await;
        assert!(matches!(last, Ok(Some(Signal::Ended { reason })) if reason == unverified));
        assert!(matches!(viewer.receive(wait).await, Err(Error::Closed)));
        host.close().await.unwrap();
        viewer.close().await.unwrap();
    }

    /// Over LAN the socket of an approval that ended is shut, so the host's word has to go
    /// out first. A host that stops hosting on the local network keeps the pairing and says
    /// so in a word of its own, and an approval that was not kept up is the host's fault and
    /// no removal. The joining side's own approval ending tells the host nothing.
    #[cfg(feature = "experimental-lan")]
    #[tokio::test]
    async fn a_lan_host_says_whether_the_pairing_was_removed_or_lan_hosting_turned_off() {
        use crate::lan::session::{authorized_pair_fixture_lasting as pair_lasting, ALPNS};
        let (long, wait) = (Duration::from_secs(60), Duration::from_secs(5));
        let ends = |pair: crate::lan::session::AuthorizedPairFixture| {
            let host = Session::admitted(pair.host, SESSION, direct(Role::Host));
            let viewer = Session::admitted(pair.helper, SESSION, direct(Role::Viewer));
            (host, viewer, pair.cancel_host, pair.cancel_helper)
        };
        for (end, host_lasts, told) in [
            (AccessEnd::LeaseWithdrawn, long, EndReason::AccessRemoved),
            (AccessEnd::LanHostingOff, long, EndReason::LanHostingOff),
            (
                AccessEnd::LeaseLapsed,
                Duration::from_millis(200),
                EndReason::AccessUnverified,
            ),
        ] {
            let case = end.word();
            let pair = pair_lasting(ALPNS, ALPNS, [host_lasts, long]).await;
            let (mut host, mut viewer, forget_pairing, _) = ends(pair);
            match end {
                AccessEnd::LeaseWithdrawn => forget_pairing(),
                AccessEnd::LanHostingOff => host.lan_approval().unwrap().withdraw(),
                // Nothing renews this approval.
                _ => {}
            }
            let received = host.receive(wait).await;
            assert!(matches!(received, Err(Error::Unauthorized)), "{case}");
            assert_eq!(host.access_end(), Some(end), "{case}");
            let last = viewer.receive(wait).await;
            assert!(
                matches!(last, Ok(Some(Signal::Ended { reason })) if reason == told),
                "{case}"
            );
            assert!(
                matches!(viewer.receive(wait).await, Err(Error::Closed)),
                "{case}"
            );
            host.close().await.unwrap();
            viewer.close().await.unwrap();
        }

        let pair = pair_lasting(ALPNS, ALPNS, [long, long]).await;
        let (mut host, mut viewer, _, forget_pairing) = ends(pair);
        forget_pairing();
        let received = viewer.receive(wait).await;
        assert!(matches!(received, Err(Error::Unauthorized)));
        assert!(host.receive(wait).await.is_err(), "a viewer said why");
    }

    /// A host that stops says so after everything it enqueued before, though the writer takes
    /// that lane first, and before its disconnect. Nothing else follows.
    #[tokio::test]
    async fn a_host_that_stops_says_so_after_what_it_sent_before_and_before_its_disconnect() {
        let (mut host, mut peer) = direct_end(Role::Host);
        let answer = rdxi(DM_ANSWER, 56);
        let earlier = host.enqueue_direct(&answer).unwrap().unwrap();
        let stopped = host.enqueue_host_stopped().unwrap();
        let refused = Err(Error::InvalidProtocol);
        assert_eq!(host.enqueue_direct(&answer).map(drop), refused);
        let chunk = clipboard_chunk(vec![1]);
        assert_eq!(host.enqueue_clipboard(chunk).map(drop), refused);
        assert_eq!(host.enqueue_host_stopped().map(drop), refused);
        let disconnect = host.enqueue(Signal::Disconnect).unwrap();
        let mut written = Vec::new();
        for sequence in 1..=3 {
            let frame = read_envelope(&mut peer).await;
            assert_eq!(frame.sequence, sequence);
            written.push(kind_of(&frame.signal));
        }
        assert_eq!(written, ["direct", "ended", "disconnect"]);
        for receipt in [earlier, stopped, disconnect] {
            receipt.complete().await.unwrap();
        }
        host.close().await.unwrap();
    }

    /// The joining side holds a host to the same order: after the host's word nothing may
    /// come but the disconnect of a host that said it is stopping.
    #[tokio::test]
    async fn nothing_follows_the_hosts_word_but_the_disconnect_of_a_host_that_stopped() {
        use EndReason::{AccessRemoved, HostStopped};
        let ended = |reason| Signal::Ended { reason };
        let answer = Signal::Direct {
            message: rdxi(DM_ANSWER, 56),
        };
        for (case, reason, next, is_taken) in [
            ("its disconnect", HostStopped, Signal::Disconnect, true),
            ("a message after it stopped", HostStopped, answer, false),
            ("a second word", HostStopped, ended(HostStopped), false),
            (
                "a disconnect after access ended",
                AccessRemoved,
                Signal::Disconnect,
                false,
            ),
        ] {
            let (mut viewer, mut peer) = direct_end(Role::Viewer);
            let wait = Duration::from_secs(1);
            write_packet(&mut peer, &frame(1, ended(reason)))
                .await
                .unwrap();
            let word = viewer.receive(wait).await;
            assert!(matches!(word, Ok(Some(Signal::Ended { .. }))), "{case}");
            write_packet(&mut peer, &frame(2, next)).await.unwrap();
            let received = viewer.receive(wait).await;
            if is_taken {
                assert!(matches!(received, Ok(Some(Signal::Disconnect))), "{case}");
            } else {
                assert!(matches!(received, Err(Error::InvalidProtocol)), "{case}");
            }
        }
    }

    /// One end of the `direct` session `session` between the nodes `local` and `remote`.
    async fn direct_between(local: &str, remote: &str, end: Role, session: [u8; 32]) -> Session {
        let (incoming, _outgoing) = sockets().await;
        let connection = AuthorizedConnection::fixture(incoming, nodes(local, remote));
        Session::admitted(connection, session, direct(end))
    }

    /// Each end makes the binding from the peer it verified itself. So the two ends of one
    /// session hold the same bytes, and the two ends of a session that a third device
    /// relays do not, though that device repeats the session and the hosting instance.
    #[tokio::test]
    async fn the_two_ends_of_a_direct_session_hold_one_binding_and_those_of_a_relayed_one_two() {
        let (host, viewer, relay) = ("host-fixture", "viewer-fixture", "relay-fixture");
        let hosting = direct_between(host, viewer, Role::Host, SESSION).await;
        let viewing = direct_between(viewer, host, Role::Viewer, SESSION).await;
        let binding = hosting.direct_binding().expect("a direct session is bound");
        assert!(viewing.direct_binding() == Some(binding));

        let later = direct_between(host, viewer, Role::Host, [8; 32]).await;
        assert!(later.direct_binding().is_some_and(|later| later != binding));

        let relayed_to = direct_between(host, relay, Role::Host, SESSION).await;
        let relayed_from = direct_between(viewer, relay, Role::Viewer, SESSION).await;
        let relayed = (relayed_to.direct_binding(), relayed_from.direct_binding());
        assert!(relayed.0.is_some() && relayed.1.is_some());
        assert!(relayed.0 != relayed.1);

        // A session without admission's exchange has nothing to bind, and a `webrtc` one
        // has no Direct attempt of this kind to bind.
        let (older, _peer) = pair().await;
        assert!(older.direct_binding().is_none());
        let (incoming, _outgoing) = sockets().await;
        let connection = AuthorizedConnection::fixture(incoming, nodes(host, viewer));
        let negotiated = Negotiated {
            transport: Transport::Webrtc,
            ..direct(Role::Host)
        };
        let webrtc = Session::admitted(connection, SESSION, negotiated);
        assert!(webrtc.direct_binding().is_none());
    }

    #[test]
    fn each_signal_kind_keeps_its_bytes() {
        let id = crate::clipboard::OperationId::try_from("0".repeat(32)).unwrap();
        let wire = |signal: Signal| serde_json::to_string(&signal).unwrap();
        assert_eq!(
            wire(Signal::Offer { sdp: "v=0".into() }),
            r#"{"kind":"offer","sdp":"v=0"}"#
        );
        assert_eq!(
            wire(Signal::Answer { sdp: "v=0".into() }),
            r#"{"kind":"answer","sdp":"v=0"}"#
        );
        assert_eq!(
            wire(Signal::Ice {
                mid: "0".into(),
                mline: 0,
                candidate: "candidate:1".into(),
            }),
            r#"{"kind":"ice","mid":"0","mline":0,"candidate":"candidate:1"}"#
        );
        assert_eq!(wire(Signal::Disconnect), r#"{"kind":"disconnect"}"#);
        assert_eq!(
            wire(Signal::Clipboard {
                message: ClipboardMessage::Commit { id },
            }),
            r#"{"kind":"clipboard","message":{"kind":"commit","id":"00000000000000000000000000000000"}}"#
        );
        assert_eq!(
            wire(Signal::Direct {
                message: vec![0x52, 0x44, 0x58],
            }),
            r#"{"kind":"direct","message":"UkRY"}"#
        );
        assert_eq!(
            wire(Signal::Control {
                message: vec![0x52, 0x44, 0x58],
            }),
            r#"{"kind":"control","message":"UkRY"}"#
        );
        for (reason, word) in [
            (EndReason::AccessRemoved, "access_removed"),
            (EndReason::AccessUnverified, "access_unverified"),
            (EndReason::LanHostingOff, "lan_hosting_off"),
            (EndReason::HostStopped, "host_stopped"),
        ] {
            assert_eq!(
                wire(Signal::Ended { reason }),
                format!(r#"{{"kind":"ended","reason":"{word}"}}"#)
            );
        }
    }

    #[tokio::test]
    async fn session_mismatch_and_oversized_frame_are_rejected() {
        let (mut session, mut peer) = pair().await;
        write_packet(
            &mut peer,
            &Envelope {
                version: VERSION,
                session: [9; 32],
                sequence: 1,
                signal: Signal::Disconnect,
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            session.receive(Duration::from_secs(1)).await,
            Err(Error::InvalidProtocol)
        ));
        let (mut session, mut peer) = pair().await;
        peer.write_all(&((MAX_FRAME + 1) as u32).to_be_bytes())
            .await
            .unwrap();
        assert!(matches!(
            session.receive(Duration::from_secs(1)).await,
            Err(Error::LimitExceeded)
        ));
    }
    #[test]
    fn buffered_complete_frame_survives_caller_pause() {
        let mut frames = FrameReader::default();
        for sequence in [1, 2] {
            frames.input.extend(
                encode_packet(&Envelope {
                    version: VERSION,
                    session: [7; 32],
                    sequence,
                    signal: Signal::Disconnect,
                })
                .unwrap(),
            );
        }
        assert!(frames.take().unwrap().is_some());
        frames.frame_started = Some(Instant::now() - FRAME_DEADLINE);
        assert!(frames.take().unwrap().is_some());
        frames.input.extend_from_slice(&100_u32.to_be_bytes());
        frames.frame_started = Some(Instant::now() - FRAME_DEADLINE);
        assert!(matches!(frames.take(), Err(Error::Timeout)));
    }
    fn identity() -> VerifiedConnection {
        VerifiedConnection {
            local_node: "local-fixture".into(),
            remote_node: "remote-fixture".into(),
        }
    }

    fn bounded_pair(capacity: usize) -> (Session, tokio::io::DuplexStream) {
        let (stream, peer) = tokio::io::duplex(capacity);
        let (reader, writer) = tokio::io::split(stream);
        (
            Session::with_io(reader, writer, [7; 32], identity().try_into().unwrap()),
            peer,
        )
    }

    fn disconnect(sequence: u64) -> Envelope {
        Envelope {
            version: VERSION,
            session: [7; 32],
            sequence,
            signal: Signal::Disconnect,
        }
    }

    async fn wait_for_inbound(session: &Session, count: usize) {
        timeout(Duration::from_secs(1), async {
            while session.inbound.len() != count {
                assert!(session.failure.borrow().is_none());
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn stalled_writer_does_not_block_receive_or_consumer_work() {
        let (mut session, mut peer) = bounded_pair(8);
        let mut receipt = session
            .enqueue(Signal::Offer {
                sdp: "x".repeat(8192),
            })
            .unwrap();
        write_packet(&mut peer, &disconnect(1)).await.unwrap();
        assert!(matches!(
            session.receive(Duration::from_secs(1)).await,
            Ok(Some(Signal::Disconnect))
        ));
        let mut consumer_steps = 0;
        for _ in 0..4 {
            assert_eq!(receipt.try_complete(), Ok(None));
            assert!(session
                .receive(Duration::from_millis(1))
                .await
                .unwrap()
                .is_none());
            consumer_steps += 1;
        }
        assert_eq!(consumer_steps, 4);
        let size = peer.read_u32().await.unwrap() as usize;
        let mut bytes = vec![0; size];
        peer.read_exact(&mut bytes).await.unwrap();
        assert_eq!(receipt.complete().await, Ok(()));
        session.close().await.unwrap();
    }

    fn clipboard_chunk(bytes: Vec<u8>) -> ClipboardMessage {
        ClipboardMessage::Chunk {
            id: crate::clipboard::OperationId::try_from("1".repeat(32)).unwrap(),
            offset: 0,
            bytes,
        }
    }

    async fn read_envelope(peer: &mut (impl AsyncRead + Unpin)) -> Envelope {
        let size = peer.read_u32().await.unwrap() as usize;
        let mut bytes = vec![0; size];
        peer.read_exact(&mut bytes).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn pending_media_precedes_clipboard_with_contiguous_wire_sequences() {
        let (mut session, mut peer) = bounded_pair(65536);
        let clipboard = session
            .enqueue_clipboard(clipboard_chunk(vec![1]))
            .unwrap()
            .unwrap();
        let media = session.enqueue(Signal::Disconnect).unwrap();
        let first = read_envelope(&mut peer).await;
        let second = read_envelope(&mut peer).await;
        assert_eq!(first.sequence, 1);
        assert!(matches!(first.signal, Signal::Disconnect));
        assert_eq!(second.sequence, 2);
        assert!(matches!(second.signal, Signal::Clipboard { .. }));
        assert_eq!(media.complete().await, Ok(()));
        assert_eq!(clipboard.complete().await, Ok(()));
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn clipboard_capacity_waits_for_receipt_without_consuming_media_capacity() {
        let (mut session, mut peer) = bounded_pair(65536);
        let first = session
            .enqueue_clipboard(clipboard_chunk(vec![1]))
            .unwrap()
            .unwrap();
        assert!(matches!(
            read_envelope(&mut peer).await.signal,
            Signal::Clipboard { .. }
        ));
        assert!(session
            .enqueue_clipboard(clipboard_chunk(vec![2]))
            .unwrap()
            .is_none());
        let media = session.enqueue(Signal::Disconnect).unwrap();
        assert!(matches!(
            read_envelope(&mut peer).await.signal,
            Signal::Disconnect
        ));
        assert_eq!(media.complete().await, Ok(()));
        assert_eq!(first.complete().await, Ok(()));
        let second = session
            .enqueue_clipboard(clipboard_chunk(vec![2]))
            .unwrap()
            .unwrap();
        assert!(matches!(
            read_envelope(&mut peer).await.signal,
            Signal::Clipboard { .. }
        ));
        assert_eq!(second.complete().await, Ok(()));
        session.close().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn clipboard_lane_wakes_sender_once_written() {
        let (mut host, mut peer) = end_of(Transport::Direct, Role::Host, &[FEATURE_CLIPBOARD]);
        let woken = Arc::new(tokio::sync::Notify::new());
        let wakes = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let (wake, count) = (woken.clone(), wakes.clone());
        host.wake_on_clipboard_written(Arc::new(move || {
            count.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            wake.notify_one();
        }));
        for chunk in 0..3u8 {
            let mut receipt = host
                .enqueue_clipboard(clipboard_chunk(vec![chunk; 64]))
                .unwrap()
                .unwrap();
            assert!(host
                .enqueue_clipboard(clipboard_chunk(vec![chunk; 64]))
                .unwrap()
                .is_none());
            let waited = timeout(Duration::from_secs(5), woken.notified()).await;
            assert!(waited.is_ok());
            assert_eq!(receipt.try_complete(), Ok(Some(())));
            assert!(matches!(
                read_envelope(&mut peer).await.signal,
                Signal::Clipboard { .. }
            ));
        }
        assert_eq!(wakes.load(std::sync::atomic::Ordering::Acquire), 3);
        let answer = host.enqueue_direct(&rdxi(DM_ANSWER, 56)).unwrap().unwrap();
        answer.complete().await.unwrap();
        assert_eq!(wakes.load(std::sync::atomic::Ordering::Acquire), 3);
        host.close().await.unwrap();
    }

    #[tokio::test]
    async fn stalled_clipboard_write_leaves_receive_and_consumer_work_responsive() {
        let (mut session, mut peer) = bounded_pair(8);
        let mut receipt = session
            .enqueue_clipboard(clipboard_chunk(vec![255; 4096]))
            .unwrap()
            .unwrap();
        write_packet(&mut peer, &disconnect(1)).await.unwrap();
        assert!(matches!(
            session.receive(Duration::from_secs(1)).await,
            Ok(Some(Signal::Disconnect))
        ));
        for _ in 0..4 {
            assert_eq!(receipt.try_complete(), Ok(None));
            assert!(session
                .receive(Duration::from_millis(1))
                .await
                .unwrap()
                .is_none());
        }
        let packet = read_envelope(&mut peer).await;
        assert!(matches!(packet.signal, Signal::Clipboard { .. }));
        assert_eq!(receipt.complete().await, Ok(()));
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn clipboard_lane_rejects_invalid_chunks_and_normal_enqueue() {
        let (mut session, _peer) = bounded_pair(65536);
        for bytes in [Vec::new(), vec![0; 4097]] {
            assert!(matches!(
                session.enqueue_clipboard(clipboard_chunk(bytes)),
                Err(Error::InvalidProtocol)
            ));
        }
        assert!(matches!(
            session.enqueue(Signal::Clipboard {
                message: clipboard_chunk(vec![1])
            }),
            Err(Error::InvalidProtocol)
        ));
        assert!(session.failure.borrow().is_none());
        session.close().await.unwrap();
    }

    #[test]
    fn maximum_ascii_and_unicode_chunks_fit_encoded_frame_limit() {
        for bytes in [vec![b'a'; 4096], "🦀".repeat(1024).into_bytes()] {
            let signal = Signal::Clipboard {
                message: ClipboardMessage::Chunk {
                    id: crate::clipboard::OperationId::try_from("f".repeat(32)).unwrap(),
                    offset: crate::clipboard::MAX_TEXT_BYTES - bytes.len(),
                    bytes: bytes.clone(),
                },
            };
            let carried = Carried::nothing_negotiated();
            signal.validate(&carried, None).unwrap();
            let frame = encode_packet(&Envelope {
                version: VERSION,
                session: [255; 32],
                sequence: u64::MAX,
                signal,
            })
            .unwrap();
            assert!(frame.len() <= 6 * 1024);
            assert!(frame.len() <= MAX_ENCODED_FRAME);
            let decoded: Envelope = serde_json::from_slice(&frame[4..]).unwrap();
            assert!(matches!(decoded.signal, Signal::Clipboard {
                message: ClipboardMessage::Chunk { bytes: decoded, .. },
            } if decoded == bytes));
        }
    }

    #[tokio::test]
    async fn inbound_clipboard_has_encoded_frame_limit_and_validates_chunks() {
        for oversized in [false, true] {
            let (mut session, mut peer) = bounded_pair(65536);
            let packet = Envelope {
                version: VERSION,
                session: [7; 32],
                sequence: 1,
                signal: Signal::Clipboard {
                    message: clipboard_chunk(if oversized { vec![1] } else { vec![1; 4097] }),
                },
            };
            let mut payload = serde_json::to_vec(&packet).unwrap();
            if oversized {
                payload.resize(MAX_ENCODED_FRAME, b' ');
            }
            peer.write_all(&(payload.len() as u32).to_be_bytes())
                .await
                .unwrap();
            peer.write_all(&payload).await.unwrap();
            let expected = if oversized {
                Error::LimitExceeded
            } else {
                Error::InvalidProtocol
            };
            assert!(
                matches!(session.receive(Duration::from_secs(1)).await, Err(error) if error == expected)
            );
            session.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn cancelled_send_invalidates_both_directions() {
        let (mut session, mut peer) = bounded_pair(8);
        assert!(
            timeout(Duration::from_millis(5), session.send(Signal::Disconnect))
                .await
                .is_err()
        );
        assert_eq!(session.send(Signal::Disconnect).await, Err(Error::Closed));
        assert!(matches!(
            session.receive(Duration::ZERO).await,
            Err(Error::Closed)
        ));
        let mut remainder = Vec::new();
        timeout(Duration::from_secs(1), peer.read_to_end(&mut remainder))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(remainder.len(), 8);
    }

    #[tokio::test]
    async fn outstanding_receipts_are_bounded_even_after_writes_complete() {
        let (mut session, mut peer) = bounded_pair(65536);
        let mut receipts = Vec::new();
        for _ in 0..QUEUE_CAPACITY {
            receipts.push(session.enqueue(Signal::Disconnect).unwrap());
        }
        for sequence in 1..=QUEUE_CAPACITY as u64 {
            let size = peer.read_u32().await.unwrap() as usize;
            let mut bytes = vec![0; size];
            peer.read_exact(&mut bytes).await.unwrap();
            let envelope: Envelope = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(envelope.sequence, sequence);
        }
        assert!(matches!(
            session.enqueue(Signal::Disconnect),
            Err(Error::LimitExceeded)
        ));
        assert!(matches!(
            session.receive(Duration::ZERO).await,
            Err(Error::LimitExceeded)
        ));
        assert_eq!(receipts[0].try_complete(), Err(Error::LimitExceeded));
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn consumed_receipt_releases_capacity_and_drop_cancels_unobserved_completion() {
        let (mut session, mut peer) = bounded_pair(65536);
        for _ in 0..QUEUE_CAPACITY + 1 {
            session.send(Signal::Disconnect).await.unwrap();
        }
        let receipt = session.enqueue(Signal::Disconnect).unwrap();
        for _ in 0..QUEUE_CAPACITY + 2 {
            let size = peer.read_u32().await.unwrap() as usize;
            let mut bytes = vec![0; size];
            peer.read_exact(&mut bytes).await.unwrap();
        }
        drop(receipt);
        assert_eq!(session.send(Signal::Disconnect).await, Err(Error::Closed));
    }

    #[tokio::test]
    async fn ice_burst_fits_inbound_bound_and_consumption_releases_credits() {
        let (mut session, mut peer) = pair().await;
        let mut burst = Vec::new();
        for sequence in 1..=INBOUND_CAPACITY as u64 {
            burst.extend(
                encode_packet(&Envelope {
                    version: VERSION,
                    session: [7; 32],
                    sequence,
                    signal: Signal::Ice {
                        mid: "video".into(),
                        mline: 0,
                        candidate: "candidate:fixture".into(),
                    },
                })
                .unwrap(),
            );
        }
        peer.write_all(&burst).await.unwrap();
        wait_for_inbound(&session, INBOUND_CAPACITY).await;
        session.send(Signal::Disconnect).await.unwrap();
        for _ in 0..INBOUND_CAPACITY {
            assert!(matches!(
                session.receive(Duration::ZERO).await,
                Ok(Some(Signal::Ice { .. }))
            ));
        }
        write_packet(&mut peer, &disconnect(INBOUND_CAPACITY as u64 + 1))
            .await
            .unwrap();
        assert!(matches!(
            session.receive(Duration::from_secs(1)).await,
            Ok(Some(Signal::Disconnect))
        ));
    }

    #[tokio::test]
    async fn inbound_count_and_byte_limits_cancel_writer() {
        for large in [false, true] {
            let (mut session, mut peer) = bounded_pair(2 * INBOUND_BYTES);
            let mut receipt = session.enqueue(Signal::Disconnect).unwrap();
            let count = if large { 4 } else { INBOUND_CAPACITY + 1 };
            for sequence in 1..=count as u64 {
                let signal = if large {
                    Signal::Offer {
                        sdp: "x".repeat(256 * 1024),
                    }
                } else {
                    Signal::Disconnect
                };
                write_packet(
                    &mut peer,
                    &Envelope {
                        version: VERSION,
                        session: [7; 32],
                        sequence,
                        signal,
                    },
                )
                .await
                .unwrap();
            }
            let mut failure = session.failure.subscribe();
            if failure.borrow().is_none() {
                timeout(Duration::from_secs(1), failure.changed())
                    .await
                    .unwrap()
                    .unwrap();
            }
            assert_eq!(*failure.borrow(), Some(Error::LimitExceeded));
            assert!(matches!(
                session.receive(Duration::ZERO).await,
                Err(Error::LimitExceeded)
            ));
            assert_eq!(receipt.try_complete(), Err(Error::LimitExceeded));
            session.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn orderly_eof_retains_complete_frames_and_allows_disconnect_reply() {
        let (mut session, mut peer) = pair().await;
        write_packet(&mut peer, &disconnect(1)).await.unwrap();
        write_packet(&mut peer, &disconnect(2)).await.unwrap();
        peer.shutdown().await.unwrap();
        wait_for_inbound(&session, 2).await;
        for _ in 0..2 {
            assert!(matches!(
                session.receive(Duration::ZERO).await,
                Ok(Some(Signal::Disconnect))
            ));
        }
        session.send(Signal::Disconnect).await.unwrap();
        session.close().await.unwrap();
        let mut bytes = Vec::new();
        timeout(Duration::from_secs(1), peer.read_to_end(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bytes, encode_packet(&disconnect(1)).unwrap());
    }

    #[cfg(feature = "experimental-lan")]
    #[tokio::test]
    async fn tls_close_preserves_disconnect_acknowledgement_before_consumer_poll() {
        let pair = crate::lan::session::authorized_pair_fixture().await;
        let mut host = Session::verified(pair.host, [7; 32]);
        let mut helper = Session::verified(pair.helper, [7; 32]);
        helper.send(Signal::Disconnect).await.unwrap();
        assert!(matches!(
            host.receive(Duration::from_secs(1)).await,
            Ok(Some(Signal::Disconnect))
        ));
        host.send(Signal::Disconnect).await.unwrap();
        host.close().await.unwrap();
        timeout(Duration::from_secs(1), async {
            while !helper.tasks[0].is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(matches!(
            helper.receive(Duration::ZERO).await,
            Ok(Some(Signal::Disconnect))
        ));
        helper.close().await.unwrap();
    }

    #[cfg(feature = "experimental-lan")]
    #[tokio::test]
    async fn tls_orderly_close_does_not_hide_replay_malformed_or_partial_frames() {
        let malformed = [3_u32.to_be_bytes().as_slice(), b"bad"].concat();
        for tail in [
            encode_packet(&disconnect(1)).unwrap(),
            malformed,
            100_u32.to_be_bytes().to_vec(),
        ] {
            let pair = crate::lan::session::authorized_pair_fixture().await;
            let mut peer = pair.host;
            let mut session = Session::verified(pair.helper, [7; 32]);
            write_packet(&mut peer, &disconnect(1)).await.unwrap();
            wait_for_inbound(&session, 1).await;
            peer.write_all(&tail).await.unwrap();
            peer.shutdown().await.unwrap();
            timeout(Duration::from_secs(1), async {
                while !session.tasks[0].is_finished() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert!(matches!(
                session.receive(Duration::ZERO).await,
                Err(Error::InvalidProtocol)
            ));
            session.close().await.unwrap();
        }
    }

    #[cfg(feature = "experimental-lan")]
    #[tokio::test]
    async fn tls_revocation_overrides_buffered_disconnect_and_clean_close() {
        let pair = crate::lan::session::authorized_pair_fixture().await;
        let mut host = Session::verified(pair.host, [7; 32]);
        let mut helper = Session::verified(pair.helper, [7; 32]);
        host.send(Signal::Disconnect).await.unwrap();
        wait_for_inbound(&helper, 1).await;
        (pair.cancel_helper)();
        assert!(matches!(
            helper.receive(Duration::ZERO).await,
            Err(Error::Unauthorized)
        ));
        helper.close().await.unwrap();
        assert_eq!(*helper.failure.borrow(), Some(Error::Unauthorized));
        host.close().await.unwrap();
    }

    struct ShutdownBlocked {
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl AsyncWrite for ShutdownBlocked {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            _: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            panic!("queued payload must not start after close");
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            panic!("queued payload must not flush after close");
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::task::Poll::Pending
        }
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_close_keeps_owned_handles_and_writer_finishes_bounded_shutdown() {
        let (reader, _peer) = tokio::io::duplex(8);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut session = Session::with_io(
            reader,
            ShutdownBlocked {
                calls: calls.clone(),
            },
            [7; 32],
            identity().try_into().unwrap(),
        );
        let dropped = session.enqueue(Signal::Disconnect).unwrap();
        let checked = session.enqueue(Signal::Disconnect).unwrap();
        let started = Instant::now();
        assert!(timeout(Duration::from_millis(10), session.close())
            .await
            .is_err());
        assert!(calls.load(std::sync::atomic::Ordering::SeqCst) > 0);
        assert!(session.writer.is_some());
        assert!(!session.writer.as_ref().unwrap().is_finished());
        assert!(session.failure.borrow().is_none());
        drop(dropped);
        assert_eq!(checked.complete().await, Err(Error::Closed));
        assert!(
            session.failure.borrow().is_none(),
            "receipts must not cancel graceful shutdown"
        );
        assert!(matches!(
            session.enqueue(Signal::Disconnect),
            Err(Error::Closed)
        ));
        assert!(matches!(
            session.receive(Duration::ZERO).await,
            Err(Error::Closed)
        ));
        tokio::time::sleep_until(started + CLOSE_DEADLINE).await;
        timeout(Duration::from_secs(1), async {
            while session
                .tasks
                .iter()
                .chain(session.writer.iter())
                .any(|task| !task.is_finished())
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(*session.failure.borrow(), Some(Error::Closed));
        assert!(Instant::now() - started <= CLOSE_DEADLINE);
        session.close().await.unwrap();
        assert!(session.writer.is_none());
        assert!(session.tasks.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn authorization_failure_interrupts_graceful_shutdown() {
        let (reader, _peer) = tokio::io::duplex(8);
        let mut session = Session::with_io(
            reader,
            ShutdownBlocked {
                calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            },
            [7; 32],
            identity().try_into().unwrap(),
        );
        assert!(timeout(Duration::from_millis(10), session.close())
            .await
            .is_err());
        fail(&session.failure, Error::Unauthorized);
        let started = Instant::now();
        session.close().await.unwrap();
        assert_eq!(Instant::now(), started);
        assert_eq!(*session.failure.borrow(), Some(Error::Unauthorized));
        assert!(session.writer.is_none());
        assert!(session.tasks.is_empty());
    }

    struct UnfinishedFrame {
        writes: Arc<std::sync::atomic::AtomicUsize>,
        shutdowns: Arc<std::sync::atomic::AtomicUsize>,
        block_flush: bool,
    }

    impl AsyncWrite for UnfinishedFrame {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            bytes: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            let writes = self
                .writes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.block_flush {
                std::task::Poll::Ready(Ok(bytes.len()))
            } else if writes == 0 {
                std::task::Poll::Ready(Ok(1))
            } else {
                std::task::Poll::Pending
            }
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Pending
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            self.shutdowns
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn close_during_write_or_flush_never_shutdowns_or_writes_another_frame() {
        for block_flush in [false, true] {
            let writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let shutdowns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let (reader, _peer) = tokio::io::duplex(8);
            let mut session = Session::with_io(
                reader,
                UnfinishedFrame {
                    writes: writes.clone(),
                    shutdowns: shutdowns.clone(),
                    block_flush,
                },
                [7; 32],
                identity().try_into().unwrap(),
            );
            let first = session.enqueue(Signal::Disconnect).unwrap();
            let queued = session.enqueue(Signal::Disconnect).unwrap();
            tokio::task::yield_now().await;
            let before = writes.load(std::sync::atomic::Ordering::SeqCst);
            assert!(before > 0);
            session.close().await.unwrap();
            assert_eq!(shutdowns.load(std::sync::atomic::Ordering::SeqCst), 0);
            assert_eq!(writes.load(std::sync::atomic::Ordering::SeqCst), before);
            assert_eq!(first.complete().await, Err(Error::Closed));
            assert_eq!(queued.complete().await, Err(Error::Closed));
            assert!(session.writer.is_none());
            assert!(session.tasks.is_empty());
        }
    }

    #[tokio::test]
    async fn truncated_eof_is_protocol_failure() {
        let (mut session, mut peer) = pair().await;
        peer.write_all(&100_u32.to_be_bytes()).await.unwrap();
        peer.shutdown().await.unwrap();
        assert!(matches!(
            session.receive(Duration::from_secs(1)).await,
            Err(Error::InvalidProtocol)
        ));
        assert_eq!(session.send(Signal::Disconnect).await, Err(Error::Closed));
    }

    #[tokio::test]
    async fn close_and_drop_finish_owned_tasks() {
        for explicit_close in [false, true] {
            let (mut session, mut peer) = bounded_pair(8);
            let receipt = session.enqueue(Signal::Disconnect).unwrap();
            let tasks: Vec<_> = session
                .tasks
                .iter()
                .chain(session.writer.iter())
                .map(JoinHandle::abort_handle)
                .collect();
            tokio::task::yield_now().await;
            if explicit_close {
                session.close().await.unwrap();
                assert!(session.tasks.is_empty());
                assert!(session.writer.is_none());
            }
            drop(session);
            timeout(Duration::from_secs(1), async {
                while tasks.iter().any(|task| !task.is_finished()) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert_eq!(receipt.complete().await, Err(Error::Closed));
            let mut bytes = Vec::new();
            timeout(Duration::from_secs(1), peer.read_to_end(&mut bytes))
                .await
                .unwrap()
                .unwrap();
        }
    }
    #[tokio::test(start_paused = true)]
    async fn stalled_write_deadline_cancels_reader_and_queued_receipts() {
        let (mut session, _peer) = bounded_pair(8);
        let first = session.enqueue(Signal::Disconnect).unwrap();
        let second = session.enqueue(Signal::Disconnect).unwrap();
        tokio::task::yield_now().await;
        tokio::time::advance(FRAME_DEADLINE).await;
        assert_eq!(first.complete().await, Err(Error::Timeout));
        assert_eq!(second.complete().await, Err(Error::Timeout));
        assert!(matches!(
            session.receive(Duration::ZERO).await,
            Err(Error::Timeout)
        ));
        session.close().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn partial_frame_deadline_runs_without_consumer_polling() {
        let (mut session, mut peer) = bounded_pair(1024);
        peer.write_all(&100_u32.to_be_bytes()).await.unwrap();
        tokio::task::yield_now().await;
        tokio::time::advance(FRAME_DEADLINE).await;
        tokio::task::yield_now().await;
        assert!(matches!(
            session.receive(Duration::ZERO).await,
            Err(Error::Timeout)
        ));
        assert_eq!(session.send(Signal::Disconnect).await, Err(Error::Closed));
        session.close().await.unwrap();
    }
    struct FlushBlocked;
    impl AsyncWrite for FlushBlocked {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            bytes: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Ok(bytes.len()))
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Pending
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }
    #[tokio::test]
    async fn write_receipt_waits_for_flush_and_cancellation_interrupts_flush() {
        let mut session = Session::with_io(
            tokio::io::empty(),
            FlushBlocked,
            [7; 32],
            identity().try_into().unwrap(),
        );
        // Keep the read worker alive independently of the deliberately blocked write.
        session.tasks[0].abort();
        let mut receipt = session
            .enqueue(Signal::Offer {
                sdp: "synthetic".into(),
            })
            .unwrap();
        tokio::task::yield_now().await;
        assert_eq!(receipt.try_complete().unwrap(), None);
        fail(&session.failure, Error::Unauthorized);
        assert_eq!(
            timeout(Duration::from_secs(1), receipt.complete())
                .await
                .unwrap(),
            Err(Error::Unauthorized)
        );
        session.close().await.unwrap();
    }
    #[cfg(feature = "experimental-lan")]
    #[tokio::test]
    async fn receipt_and_buffered_receive_recheck_lease_without_watcher_scheduling() {
        let (mut session, mut peer) = bounded_pair(4096);
        let (lease, cancel) = crate::lan::session::Lease::fixture(Duration::from_secs(2));
        session.lease = Some(lease);
        let receipt = session
            .enqueue(Signal::Offer {
                sdp: "synthetic".into(),
            })
            .unwrap();
        write_packet(&mut peer, &disconnect(1)).await.unwrap();
        wait_for_inbound(&session, 1).await;
        let mut bytes = [0; 256];
        assert!(peer.read(&mut bytes).await.unwrap() > 0);
        cancel();
        assert!(session.failure.borrow().is_none());
        assert_eq!(receipt.complete().await, Err(Error::Unauthorized));
        assert!(matches!(
            session.receive(Duration::ZERO).await,
            Err(Error::Unauthorized)
        ));
        session.close().await.unwrap();
    }
    #[cfg(feature = "experimental-lan")]
    #[tokio::test]
    async fn lan_terminal_cause_survives_lease_cleanup_for_buffered_receipts_and_receive() {
        for terminal in [Error::Closed, Error::Io] {
            let (mut session, mut peer) = bounded_pair(4096);
            let (lease, cancel) = crate::lan::session::Lease::fixture(Duration::from_secs(2));
            session.lease = Some(lease);
            let mut first = session
                .enqueue(Signal::Offer {
                    sdp: "synthetic-first".into(),
                })
                .unwrap();
            let second = session
                .enqueue(Signal::Offer {
                    sdp: "synthetic-second".into(),
                })
                .unwrap();
            for _ in 0..2 {
                let length = peer.read_u32().await.unwrap() as usize;
                let mut frame = vec![0; length];
                peer.read_exact(&mut frame).await.unwrap();
            }
            write_packet(&mut peer, &disconnect(1)).await.unwrap();
            wait_for_inbound(&session, 1).await;
            fail(&session.failure, terminal);
            cancel();
            assert_eq!(first.try_complete(), Err(terminal));
            assert_eq!(second.complete().await, Err(terminal));
            assert!(
                matches!(session.receive(Duration::ZERO).await, Err(error) if error == terminal)
            );
            assert_eq!(*session.failure.borrow(), Some(terminal));
            session.close().await.unwrap();
        }
    }

    #[cfg(feature = "experimental-lan")]
    #[tokio::test]
    async fn close_rechecks_revoked_lease_without_watcher_or_consumer_polling() {
        let (mut session, _peer) = bounded_pair(4096);
        let (lease, cancel) = crate::lan::session::Lease::fixture(Duration::from_secs(2));
        session.lease = Some(lease);
        let receipt = session
            .enqueue(Signal::Offer {
                sdp: "synthetic".into(),
            })
            .unwrap();
        cancel();
        assert!(session.failure.borrow().is_none());
        session.close().await.unwrap();
        assert_eq!(*session.failure.borrow(), Some(Error::Unauthorized));
        assert_eq!(receipt.complete().await, Err(Error::Unauthorized));
    }

    #[cfg(feature = "experimental-lan")]
    #[tokio::test]
    async fn intentional_lan_close_keeps_closed_for_retained_receipts() {
        for explicit_close in [false, true] {
            let (mut session, _peer) = bounded_pair(4096);
            let (lease, _cancel) = crate::lan::session::Lease::fixture(Duration::from_secs(2));
            session.lease = Some(lease);
            let receipt = session
                .enqueue(Signal::Offer {
                    sdp: "synthetic".into(),
                })
                .unwrap();
            if explicit_close {
                session.close().await.unwrap();
            }
            drop(session);
            assert_eq!(receipt.complete().await, Err(Error::Closed));
        }
    }

    fn fixture_listener() -> TailnetListener {
        TailnetListener {
            sockets: crate::listeners::Listeners::bind_available(
                vec!["127.0.0.1".parse().unwrap()],
                0,
            )
            .unwrap(),
            authority: Authority::unavailable_fixture(),
            // The fixture's authority asks a program, one that is not there.
            source: crate::TailscaleSource::Cli,
            admissions: Default::default(),
            failed_refreshes: 0,
        }
    }

    #[tokio::test]
    async fn refresh_adds_a_newly_available_address_and_removes_a_vanished_one() {
        let mut listener = fixture_listener();
        let port = listener.bound_addrs().unwrap()[0].port();
        let v4: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        let v6: std::net::IpAddr = "::1".parse().unwrap();
        listener
            .apply_refresh(TailnetRefresh(vec![v4, v6]), port)
            .unwrap();
        assert_eq!(listener.bound_addrs().unwrap().len(), 2);
        listener
            .apply_refresh(TailnetRefresh(vec![v6]), port)
            .unwrap();
        let bound = listener.bound_addrs().unwrap();
        assert_eq!(bound.len(), 1);
        assert_eq!(bound[0].ip(), v6);
    }

    #[tokio::test]
    async fn lone_refresh_failure_keeps_listener_but_repeats_or_definitive_answers_withdraw() {
        let mut listener = fixture_listener();
        assert!(listener.refresh_failed(Error::IdentityTimeout).is_ok());
        assert!(listener.refresh_failed(Error::DaemonUnavailable).is_ok());
        assert!(listener.refresh_failed(Error::IdentityTimeout).is_err());
        let mut listener = fixture_listener();
        assert!(listener.refresh_failed(Error::Unauthorized).is_err());
    }

    /// A tick makes a host ask for its addresses at once, and ticks can come one after
    /// another. A refresh they caused that got no answer is no failure of the three that
    /// withdraw the listener and does not start their count again: only the timed
    /// refreshes count, as before. An answer that this computer is not usable withdraws
    /// the listener whatever asked.
    #[tokio::test]
    async fn a_refresh_on_a_tick_that_gets_no_answer_does_not_count_toward_withdrawal() {
        let unanswered = [Error::IdentityTimeout, Error::DaemonUnavailable];
        let mut listener = fixture_listener();
        for _ in 0..4 {
            for error in unanswered {
                assert!(listener.tick_refresh_failed(error).is_ok());
            }
        }
        assert!(listener.refresh_failed(Error::IdentityTimeout).is_ok());
        assert!(listener.tick_refresh_failed(Error::IdentityTimeout).is_ok());
        assert!(listener.refresh_failed(Error::IdentityTimeout).is_ok());
        assert!(listener.tick_refresh_failed(Error::IdentityTimeout).is_ok());
        assert!(listener.refresh_failed(Error::IdentityTimeout).is_err());
        let mut listener = fixture_listener();
        assert!(listener.tick_refresh_failed(Error::Unauthorized).is_err());
    }

    #[tokio::test]
    async fn successful_refresh_resets_the_failure_count() {
        let mut listener = fixture_listener();
        let port = listener.bound_addrs().unwrap()[0].port();
        assert!(listener.refresh_failed(Error::IdentityTimeout).is_ok());
        assert!(listener.refresh_failed(Error::IdentityTimeout).is_ok());
        listener
            .apply_refresh(TailnetRefresh(vec!["127.0.0.1".parse().unwrap()]), port)
            .unwrap();
        assert!(listener.refresh_failed(Error::IdentityTimeout).is_ok());
    }

    #[tokio::test]
    async fn tailnet_listener_reports_live_changes_only_for_api_source() {
        let mut listener = fixture_listener();
        assert!(!listener.has_live_changes());
        listener.source = crate::TailscaleSource::Api;
        assert!(listener.has_live_changes());
    }

    #[tokio::test]
    async fn host_admitted_tailscale_session_exposes_granted_policy_and_live_path() {
        use crate::{
            access::CAPABILITY,
            tailscale::local::{
                Answer, Asked, Changes, LocalTailscale, NoAnswer, Peers, Proto, Subject,
            },
            PeerPath, RelayRegion, Route,
        };
        use serde_json::json;
        use std::sync::Mutex;

        struct PathTailscale {
            status: Vec<u8>,
            own: Vec<u8>,
            remote: Vec<u8>,
            route: Mutex<Route>,
        }

        impl LocalTailscale for PathTailscale {
            fn status(&self, _peers: Peers) -> Asked<'_, Answer> {
                let bytes = self.status.clone();
                Box::pin(async move { Answer::new(bytes) })
            }
            fn whois(&self, _proto: Proto, about: Subject) -> Asked<'_, Answer> {
                let bytes = match about {
                    Subject::Address(_) => self.own.clone(),
                    Subject::Socket(_) => self.remote.clone(),
                };
                Box::pin(async move { Answer::new(bytes) })
            }
            fn path<'a>(&'a self, _node: &'a crate::NodeId) -> Asked<'a, PeerPath> {
                let route = self.route.lock().unwrap().clone();
                Box::pin(async move {
                    Ok::<PeerPath, NoAnswer>(PeerPath {
                        route,
                        last_handshake: None,
                        online: true,
                    })
                })
            }
            fn changes(&self) -> Changes {
                Changes::none()
            }
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (_viewer_tcp, incoming) = tokio::join!(TcpStream::connect(addr), listener.accept());
        let host_tcp = incoming.unwrap().0;
        let local_ip = host_tcp.local_addr().unwrap().ip();
        let peer_ip = host_tcp.peer_addr().unwrap().ip();

        let status = serde_json::to_vec(&json!({
            "BackendState": "Running",
            "Self": {"ID": "host-fixture", "UserID": 7, "TailscaleIPs": [local_ip.to_string()]}
        }))
        .unwrap();
        let own = serde_json::to_vec(&json!({
            "Node": {"StableID": "host-fixture", "User": 7, "Addresses": [format!("{local_ip}/32")], "MachineAuthorized": true},
            "UserProfile": {"ID": 7}
        }))
        .unwrap();
        let remote = serde_json::to_vec(&json!({
            "Node": {"StableID": "peer-fixture", "User": 7, "Addresses": [format!("{peer_ip}/32")], "MachineAuthorized": true},
            "UserProfile": {"ID": 7},
            "CapMap": { CAPABILITY: [{"v": 1, "modes": ["view"], "features": ["audio"]}] }
        }))
        .unwrap();

        let backend = Arc::new(PathTailscale {
            status,
            own,
            remote,
            route: Mutex::new(Route::Relayed {
                region: Some(RelayRegion::new("fra").unwrap()),
            }),
        });
        let authority = Authority::asking(backend.clone());
        let recheck = crate::access::watch::Recheck::new(
            authority,
            host_tcp.local_addr().unwrap(),
            host_tcp.peer_addr().unwrap(),
            crate::tailscale::VerifiedConnection {
                local_node: "host-fixture".to_owned(),
                remote_node: "peer-fixture".to_owned(),
            },
        );
        let expected_policy = GrantedPolicy {
            allow_view: true,
            allow_audio: true,
            ..GrantedPolicy::empty()
        };
        let mut identity = ConnectionIdentity::try_from(crate::tailscale::VerifiedConnection {
            local_node: "host-fixture".to_owned(),
            remote_node: "peer-fixture".to_owned(),
        })
        .unwrap();
        identity.tailscale = Some(crate::access::PeerView {
            node: crate::NodeId::try_from("peer-fixture".to_owned()).unwrap(),
            name: None,
            addresses: vec![peer_ip],
            capability: crate::access::Capability::Structured(expected_policy),
            standing: crate::PeerStanding::SameOwnerUntagged,
            os: None,
        });
        let conn = AuthorizedConnection::fixture_with_recheck(host_tcp, identity, recheck);
        let admitted = Verdict::for_role(conn, Role::Host).admitted().unwrap();
        let session = Session::admitted(admitted, [7; 32], direct(Role::Host));
        assert_eq!(session.granted_policy(), Some(expected_policy));

        assert!(session.tailscale_path().is_none());
        tokio::time::sleep(Duration::from_millis(20)).await;
        let path = session
            .tailscale_path()
            .expect("host path reader should return live path");
        assert_eq!(
            path.route,
            Route::Relayed {
                region: Some(RelayRegion::new("fra").unwrap())
            }
        );

        *backend.route.lock().unwrap() = Route::PeerRelay;
        tokio::time::sleep(Duration::from_millis(20)).await;
        let _ = session.tailscale_path();
        assert!(session.tailscale_path().is_some());
    }
}
