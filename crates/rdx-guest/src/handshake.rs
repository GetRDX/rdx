//! The prologue is `rdx-guest/1` and the raw id, so a swapped id fails decryption.
//! A copied message 3 fails on any other connection, because its keys came from
//! that connection's `ee`.

use std::{fmt, str::FromStr};

use rdx_protocol::HostInstance;

use crate::{Control, GuestLink, GuestRefusal, Judgment, LinkId, Psk};

pub const PATTERN: &str = "Noise_NNpsk0_25519_ChaChaPoly_SHA256";
/// Web Connect (`docs/web-connect.md`): both static keys are known from the grant, the page's as
/// its browser key and the host's as its host key, so a relay that swaps either cannot finish.
/// The pre-shared key is the connection password's (OPAQUE's session key) or [`NO_PASSWORD`].
pub const WEB_PATTERN: &str = "Noise_KKpsk2_25519_ChaChaPoly_SHA256";
/// The pre-shared key of a web handshake to a computer with no connection password.
pub const NO_PASSWORD: [u8; 32] = [0; 32];
/// The web prologue is this label and the whole grant, so a handshake binds the grant it was
/// opened on.
const WEB_PROLOGUE_LABEL: &[u8] = b"rdx-web/1";
const WEB_VERSION: u8 = 1;
pub const MAX_MESSAGE: usize = 65_535;
/// Capability bit inside [`HostHello::session`] advertising support for the 9-byte encrypted
/// [`GuestRequest`] carrying a [`GuestViewport`].
pub const HOST_CAP_VIEWPORT: u16 = 0x0001;
/// Capability bit inside [`HostHello::session`] advertising support for encrypted Direct UDP P2P
/// consent and candidate exchange (tags 26 and 27) and `CARRIER_DIRECT_UDP`.
pub const HOST_CAP_DIRECT_P2P: u16 = 0x0002;
/// Capability bit inside [`HostHello::session`] advertising support for encrypted WebRTC
/// DataChannel P2P signaling (tags 26 and 28) and `CARRIER_WEBRTC_DC`.
pub const HOST_CAP_WEBRTC_P2P: u16 = 0x0004;
/// Capability bit inside [`HostHello::session`] advertising support for carrying the guest's
/// video codec bitmask (`KNOWN_CODECS`) inside encrypted [`GuestRequest`] (Noise message 3) so
/// the host negotiates video immediately without a startup JPEG or extra round-trip.
pub const HOST_CAP_CODECS: u16 = 0x0008;
/// Capability bit inside [`HostHello::session`] advertising support for unreliable/redundant
/// `INPUT` / `INPUT_ACK` datagrams on the guest datagram lane (L4).
pub const HOST_CAP_DATAGRAM_INPUT: u16 = 0x0010;
/// Capability bit inside [`HostHello::session`] advertising support for 1-round shard
/// `NACK` / `VIDEO_RETX` retransmission on the guest datagram lane.
pub const HOST_CAP_DATAGRAM_NACK: u16 = 0x0020;
/// Capability bit inside [`HostHello::session`] advertising support for viewer-to-host
/// `MIC_AUDIO` (`0x31`) datagrams on the guest datagram lane when microphone forwarding is active.
pub const HOST_CAP_DATAGRAM_MIC: u16 = 0x0040;
/// Magic tag placed at `session[22..30]` when [`HostHello::with_capabilities`] embeds capabilities.
const HOST_CAP_MAGIC: &[u8; 8] = b"RDX-CAP1";
/// [`GuestRequest`] flags byte bits.
const GUEST_FLAG_INPUT: u8 = 0x01;
const GUEST_FLAG_VIEWPORT: u8 = 0x02;
const GUEST_FLAG_CODECS: u8 = 0x04;
const GUEST_VIEWPORT_VERSION: u8 = 1;
/// What a guest is told of every failure: kept in `rdx-words` with the other sentences.
pub const GUEST_REFUSAL: &str = rdx_words::guest::LINK_OPENS_NOTHING;

const VERSION: u8 = 1;
const PROLOGUE_LABEL: &[u8] = b"rdx-guest/1";
/// One cleartext byte, shorter than any Noise handshake message, so the page can
/// tell a refusal from a failed decryption without learning why.
const REFUSAL: [u8; 1] = [0];

/// What a host sends, and all it sends, for every failure before admission: an error from
/// [`Hello::read`], a refusal from [`judge`](crate::judge) and every error from
/// [`Hello::answer`]. The guest's [`Dial::finish`] then reads [`HandshakeError::Refused`]
/// whether the id was unknown, the link expired or the fragment was wrong. An error from
/// [`Answering::confirm`] comes after message 2 and only from a damaged or spliced connection;
/// the host closes it.
pub fn refusal_frame() -> &'static [u8] {
    &REFUSAL
}

/// A Web Connect host's refusal of a page that sent a password try while the password takes
/// none (`docs/web-connect.md`, "The connection password"). Sent only after message 1 showed
/// the page holds the grant's browser key.
pub fn password_paused_frame() -> &'static [u8] {
    &[1]
}

/// A Web Connect host's refusal of a page that sent no password where the computer has one,
/// so that the page asks for it. Sent only after message 1, as [`password_paused_frame`].
pub fn password_needed_frame() -> &'static [u8] {
    &[2]
}

/// The variants are for code and logs. A person is told [`GUEST_REFUSAL`] for every one of
/// them, so a wrong secret, a damaged message and a refusal read the same to a guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandshakeError {
    Refused,
    Malformed,
    Failed,
}

impl fmt::Display for HandshakeError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(GUEST_REFUSAL)
    }
}

impl std::error::Error for HandshakeError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostHello {
    pub instance: HostInstance,
    pub session: [u8; 32],
}

impl HostHello {
    /// Builds a 96-byte [`HostHello`] embedding capability bits into `session[22..32]`.
    pub fn with_capabilities(instance: HostInstance, mut session: [u8; 32], caps: u16) -> Self {
        session[22..30].copy_from_slice(HOST_CAP_MAGIC);
        session[30..32].copy_from_slice(&caps.to_be_bytes());
        Self { instance, session }
    }

    /// The capability mask advertised by this host, or `0` for an older host.
    pub fn capabilities(&self) -> u16 {
        if &self.session[22..30] == HOST_CAP_MAGIC {
            u16::from_be_bytes([self.session[30], self.session[31]])
        } else {
            0
        }
    }

    /// Whether this host accepts a 9-byte [`GuestRequest`] carrying a [`GuestViewport`].
    pub fn supports_viewport(&self) -> bool {
        self.capabilities() & HOST_CAP_VIEWPORT != 0
    }

    /// Whether this host understands Direct UDP P2P consent/candidate signaling (tags 26/27).
    pub fn supports_direct_p2p(&self) -> bool {
        self.capabilities() & HOST_CAP_DIRECT_P2P != 0
    }

    /// Whether this host understands WebRTC DataChannel P2P signaling (tags 26/28).
    pub fn supports_webrtc_p2p(&self) -> bool {
        self.capabilities() & HOST_CAP_WEBRTC_P2P != 0
    }

    /// Whether this host accepts video codec capabilities inside [`GuestRequest`].
    pub fn supports_codecs(&self) -> bool {
        self.capabilities() & HOST_CAP_CODECS != 0
    }

    /// Whether this host accepts `INPUT` datagrams and answers with `INPUT_ACK`.
    pub fn supports_datagram_input(&self) -> bool {
        self.capabilities() & HOST_CAP_DATAGRAM_INPUT != 0
    }

    /// Whether this host answers shard `NACK` datagrams with `VIDEO_RETX`.
    pub fn supports_datagram_nack(&self) -> bool {
        self.capabilities() & HOST_CAP_DATAGRAM_NACK != 0
    }

    /// Whether this host accepts viewer-to-host `MIC_AUDIO` (`0x31`) datagrams when active.
    pub fn supports_datagram_mic(&self) -> bool {
        self.capabilities() & HOST_CAP_DATAGRAM_MIC != 0
    }

    fn read(bytes: &[u8]) -> Result<Self, HandshakeError> {
        if bytes.len() != 64 + 32 {
            return Err(HandshakeError::Malformed);
        }
        let instance = std::str::from_utf8(&bytes[..64])
            .map_err(|_| HandshakeError::Malformed)?
            .parse()
            .map_err(|_| HandshakeError::Malformed)?;
        let mut session = [0u8; 32];
        session.copy_from_slice(&bytes[64..]);
        Ok(Self { instance, session })
    }

    fn bytes(&self) -> [u8; 96] {
        let mut out = [0u8; 96];
        out[..64].copy_from_slice(self.instance.as_str().as_bytes());
        out[64..].copy_from_slice(&self.session);
        out
    }
}

/// The viewer's initial viewport dimensions and display refresh rate, sent encrypted inside
/// [`GuestRequest`] so the host can encode frame 0 at the fitted resolution and frame rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuestViewport {
    pub width: u16,
    pub height: u16,
    pub dpr_permille: u16,
    pub display_rate: u8,
}

impl GuestViewport {
    pub const fn is_valid(&self) -> bool {
        (self.width >= 1 && self.width <= 16_384)
            && (self.height >= 1 && self.height <= 16_384)
            && (self.dpr_permille >= 100 && self.dpr_permille <= 16_000)
            && (self.display_rate == 0 || (self.display_rate >= 5 && self.display_rate <= 240))
    }

    pub const fn new(width: u16, height: u16, dpr_permille: u16, display_rate: u8) -> Option<Self> {
        let viewport = Self {
            width,
            height,
            dpr_permille,
            display_rate,
        };
        if viewport.is_valid() {
            Some(viewport)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuestRequest {
    pub input: bool,
    pub viewport: Option<GuestViewport>,
    /// Bitmask of [`crate::KNOWN_CODECS`] the guest decodes, or `0` to fall back to the
    /// post-offer `Choose` round-trip.
    pub codecs: u8,
}

impl GuestRequest {
    pub const fn new(input: bool) -> Self {
        Self {
            input,
            viewport: None,
            codecs: 0,
        }
    }

    fn read(bytes: &[u8]) -> Result<Self, HandshakeError> {
        let valid_codecs = |codecs: u8| codecs != 0 && (codecs & !crate::KNOWN_CODECS) == 0;
        match *bytes {
            [0] => Ok(Self::new(false)),
            [1] => Ok(Self::new(true)),
            [flags, codecs] => {
                if flags & !(GUEST_FLAG_INPUT | GUEST_FLAG_CODECS) != 0
                    || flags & GUEST_FLAG_CODECS == 0
                    || !valid_codecs(codecs)
                {
                    return Err(HandshakeError::Malformed);
                }
                Ok(Self {
                    input: flags & GUEST_FLAG_INPUT != 0,
                    viewport: None,
                    codecs,
                })
            }
            [flags, version, w0, w1, h0, h1, d0, d1, display_rate] => {
                if flags & !(GUEST_FLAG_INPUT | GUEST_FLAG_VIEWPORT) != 0
                    || flags & GUEST_FLAG_VIEWPORT == 0
                    || version != GUEST_VIEWPORT_VERSION
                {
                    return Err(HandshakeError::Malformed);
                }
                let viewport = GuestViewport::new(
                    u16::from_be_bytes([w0, w1]),
                    u16::from_be_bytes([h0, h1]),
                    u16::from_be_bytes([d0, d1]),
                    display_rate,
                )
                .ok_or(HandshakeError::Malformed)?;
                Ok(Self {
                    input: flags & GUEST_FLAG_INPUT != 0,
                    viewport: Some(viewport),
                    codecs: 0,
                })
            }
            [flags, version, w0, w1, h0, h1, d0, d1, display_rate, codecs] => {
                if flags & !(GUEST_FLAG_INPUT | GUEST_FLAG_VIEWPORT | GUEST_FLAG_CODECS) != 0
                    || flags & GUEST_FLAG_VIEWPORT == 0
                    || flags & GUEST_FLAG_CODECS == 0
                    || version != GUEST_VIEWPORT_VERSION
                    || !valid_codecs(codecs)
                {
                    return Err(HandshakeError::Malformed);
                }
                let viewport = GuestViewport::new(
                    u16::from_be_bytes([w0, w1]),
                    u16::from_be_bytes([h0, h1]),
                    u16::from_be_bytes([d0, d1]),
                    display_rate,
                )
                .ok_or(HandshakeError::Malformed)?;
                Ok(Self {
                    input: flags & GUEST_FLAG_INPUT != 0,
                    viewport: Some(viewport),
                    codecs,
                })
            }
            _ => Err(HandshakeError::Malformed),
        }
    }

    fn encode(
        self,
        supports_viewport: bool,
        supports_codecs: bool,
    ) -> Result<Vec<u8>, HandshakeError> {
        if self.codecs & !crate::KNOWN_CODECS != 0 {
            return Err(HandshakeError::Malformed);
        }
        if let Some(vp) = self.viewport {
            if !vp.is_valid() {
                return Err(HandshakeError::Malformed);
            }
        }
        let send_viewport = supports_viewport && self.viewport.is_some();
        let send_codecs = supports_codecs && self.codecs != 0;
        let flags = u8::from(self.input)
            | if send_viewport {
                GUEST_FLAG_VIEWPORT
            } else {
                0
            }
            | if send_codecs { GUEST_FLAG_CODECS } else { 0 };
        let mut out =
            Vec::with_capacity(1 + if send_viewport { 8 } else { 0 } + usize::from(send_codecs));
        out.push(flags);
        if send_viewport {
            let vp = self.viewport.expect("checked above");
            let [w0, w1] = vp.width.to_be_bytes();
            let [h0, h1] = vp.height.to_be_bytes();
            let [d0, d1] = vp.dpr_permille.to_be_bytes();
            out.extend_from_slice(&[
                GUEST_VIEWPORT_VERSION,
                w0,
                w1,
                h0,
                h1,
                d0,
                d1,
                vp.display_rate,
            ]);
        }
        if send_codecs {
            out.push(self.codecs);
        }
        Ok(out)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestAnswer {
    Accepted { input: bool },
    Busy,
    Unavailable,
}

impl GuestAnswer {
    pub fn settle(control: Control, request: GuestRequest) -> Self {
        Self::Accepted {
            input: request.input && control == Control::Input,
        }
    }

    pub fn read(bytes: &[u8]) -> Result<Self, HandshakeError> {
        match bytes {
            [0, 0] => Ok(Self::Accepted { input: false }),
            [0, 1] => Ok(Self::Accepted { input: true }),
            [1, 0] => Ok(Self::Busy),
            [2, 0] => Ok(Self::Unavailable),
            _ => Err(HandshakeError::Malformed),
        }
    }

    pub fn bytes(self) -> [u8; 2] {
        match self {
            Self::Accepted { input: false } => [0, 0],
            Self::Accepted { input: true } => [0, 1],
            Self::Busy => [1, 0],
            Self::Unavailable => [2, 0],
        }
    }
}

pub struct Channel {
    noise: snow::TransportState,
    hash: [u8; 32],
}

impl Channel {
    /// Refuses `plain` above 65,519 bytes, the Noise limit less the tag; a caller frames
    /// anything larger.
    pub fn seal(&mut self, plain: &[u8]) -> Result<Vec<u8>, HandshakeError> {
        write_message(plain, |buf| self.noise.write_message(plain, buf))
    }

    /// Any error ends the session: the frame was damaged or put in by someone on the path.
    pub fn open(&mut self, sealed: &[u8]) -> Result<Vec<u8>, HandshakeError> {
        read_message(sealed, |buf| self.noise.read_message(sealed, buf))
    }

    /// The handshake hash, for binding a later media path to this connection.
    pub fn binding(&self) -> [u8; 32] {
        self.hash
    }
}

impl fmt::Debug for Channel {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("Channel")
    }
}

pub struct Dial {
    noise: snow::HandshakeState,
}

/// One side's keys for a web handshake, and the grant it opens.
#[derive(Clone, Copy)]
pub struct WebKeys<'a> {
    /// This side's X25519 private key: the page's ephemeral browser key, or the host's Web
    /// Connect key.
    pub own_private: &'a [u8; 32],
    /// The other side's public key, as the grant names it.
    pub peer_public: &'a [u8; 32],
    pub psk: &'a [u8; 32],
    pub grant: &'a [u8],
}

pub fn web_keypair() -> Result<(zeroize::Zeroizing<[u8; 32]>, [u8; 32]), HandshakeError> {
    let params =
        snow::params::NoiseParams::from_str(WEB_PATTERN).map_err(|_| HandshakeError::Failed)?;
    let pair = noise_builder(params)
        .generate_keypair()
        .map_err(|_| HandshakeError::Failed)?;
    let mut private = zeroize::Zeroizing::new([0u8; 32]);
    let mut public = [0u8; 32];
    if pair.private.len() != 32 || pair.public.len() != 32 {
        return Err(HandshakeError::Failed);
    }
    private.copy_from_slice(&pair.private);
    public.copy_from_slice(&pair.public);
    let mut spent = pair.private;
    zeroize::Zeroize::zeroize(&mut spent);
    Ok((private, public))
}

pub fn web_public_key(private: &[u8; 32]) -> [u8; 32] {
    curve25519_dalek::montgomery::MontgomeryPoint::mul_base_clamped(*private).to_bytes()
}

fn web_noise(keys: WebKeys<'_>, initiator: bool) -> Result<snow::HandshakeState, HandshakeError> {
    let params =
        snow::params::NoiseParams::from_str(WEB_PATTERN).map_err(|_| HandshakeError::Failed)?;
    let mut prologue = WEB_PROLOGUE_LABEL.to_vec();
    prologue.extend_from_slice(keys.grant);
    let builder = noise_builder(params)
        .prologue(&prologue)
        .local_private_key(keys.own_private)
        .remote_public_key(keys.peer_public)
        .psk(2, keys.psk);
    let built = if initiator {
        builder.build_initiator()
    } else {
        builder.build_responder()
    };
    built.map_err(|_| HandshakeError::Failed)
}

/// Message 1 of a web handshake, opened by the host: it showed that the page holds the
/// grant's browser key, and it carries the page's first password message (empty where the
/// page sent none). The password's key is not needed to open it; [`WebOpened::answer`] takes
/// it for message 2.
pub struct WebOpened {
    noise: snow::HandshakeState,
    request: Vec<u8>,
}

impl WebOpened {
    /// Opens message 1 under `keys`; their `psk` is not read for it.
    pub fn open(message: &[u8], keys: WebKeys<'_>) -> Result<Self, HandshakeError> {
        if message.len() < 2 || message[0] != WEB_VERSION {
            return Err(HandshakeError::Malformed);
        }
        let body = &message[1..];
        let mut noise = web_noise(keys, false)?;
        let request = read_message(body, |buf| noise.read_message(body, buf))?;
        Ok(Self { noise, request })
    }

    /// The page's first password message, or nothing.
    pub fn request(&self) -> &[u8] {
        &self.request
    }

    /// Message 2, carrying `hello`, under the password's key ([`NO_PASSWORD`](crate::NO_PASSWORD)
    /// where there is none).
    pub fn answer(
        mut self,
        psk: &[u8; 32],
        hello: &HostHello,
    ) -> Result<(Answering, Vec<u8>), HandshakeError> {
        self.noise
            .set_psk(2, psk)
            .map_err(|_| HandshakeError::Failed)?;
        let sealed = hello.bytes();
        let reply = write_message(&sealed, |buf| self.noise.write_message(&sealed, buf))?;
        let hash = handshake_hash(&self.noise)?;
        let noise = self
            .noise
            .into_transport_mode()
            .map_err(|_| HandshakeError::Failed)?;
        Ok((Answering { noise, hash }, reply))
    }
}

impl fmt::Debug for WebOpened {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("WebOpened")
    }
}

/// The host's side of a web handshake: message 1 from the page, opened with the host's key, the
/// grant's browser key and the password's key, and message 2 that carries `hello`. A message 1
/// under any other key, or for another grant, does not open. The host then reads message 3 with
/// [`Answering::confirm`], as for a guest link.
pub fn answer_web(
    message: &[u8],
    keys: WebKeys<'_>,
    hello: &HostHello,
) -> Result<(Answering, Vec<u8>), HandshakeError> {
    let opened = WebOpened::open(message, keys)?;
    if !opened.request().is_empty() {
        return Err(HandshakeError::Malformed);
    }
    opened.answer(keys.psk, hello)
}

impl Dial {
    /// The page's side of a web handshake: message 1, under the browser key the grant names,
    /// to the host key it names. [`Dial::finish`] reads the host's answer as for a guest link;
    /// a wrong password reads as [`HandshakeError::Failed`] there.
    pub fn start_web(keys: WebKeys<'_>) -> Result<(Self, Vec<u8>), HandshakeError> {
        Self::start_web_with(keys, &[])
    }

    /// As [`Dial::start_web`], with the page's first password message inside message 1, so
    /// that only a page holding the grant's browser key can make a password try. The
    /// password's key comes later, through [`Dial::web_psk`], before [`Dial::finish`].
    pub fn start_web_with(
        keys: WebKeys<'_>,
        request: &[u8],
    ) -> Result<(Self, Vec<u8>), HandshakeError> {
        let mut noise = web_noise(keys, true)?;
        let body = write_message(request, |buf| noise.write_message(request, buf))?;
        let mut framed = Vec::with_capacity(1 + body.len());
        framed.push(WEB_VERSION);
        framed.extend_from_slice(&body);
        Ok((Self { noise }, framed))
    }

    pub fn start(link: &GuestLink) -> Result<(Self, Vec<u8>), HandshakeError> {
        let mut noise = initiator(&Psk::of(link), link.id())?;
        let body = write_message(&[], |buf| noise.write_message(&[], buf))?;
        let mut framed = Vec::with_capacity(1 + 16 + body.len());
        framed.push(VERSION);
        framed.extend_from_slice(&link.id().as_bytes());
        framed.extend_from_slice(&body);
        Ok((Self { noise }, framed))
    }

    /// The key of a finished password exchange, for reading message 2.
    pub fn web_psk(&mut self, psk: &[u8; 32]) -> Result<(), HandshakeError> {
        self.noise
            .set_psk(2, psk)
            .map_err(|_| HandshakeError::Failed)
    }

    pub fn finish(
        mut self,
        reply: &[u8],
        request: GuestRequest,
    ) -> Result<(Channel, HostHello, Vec<u8>), HandshakeError> {
        // Every refusal is one byte, shorter than any Noise message.
        if reply.len() == 1 {
            return Err(HandshakeError::Refused);
        }
        let payload = read_message(reply, |buf| self.noise.read_message(reply, buf))?;
        let hello = HostHello::read(&payload)?;
        let hash = handshake_hash(&self.noise)?;
        let mut noise = self
            .noise
            .into_transport_mode()
            .map_err(|_| HandshakeError::Failed)?;
        let request_bytes = request.encode(hello.supports_viewport(), hello.supports_codecs())?;
        let proof = write_message(&request_bytes, |buf| {
            noise.write_message(&request_bytes, buf)
        })?;
        Ok((Channel { noise, hash }, hello, proof))
    }
}

impl fmt::Debug for Dial {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("Dial")
    }
}

pub struct Hello {
    id: LinkId,
    noise: Vec<u8>,
}

impl Hello {
    pub fn read(bytes: &[u8]) -> Result<Self, HandshakeError> {
        if bytes.len() > MAX_MESSAGE || bytes.len() < 1 + 16 + 48 || bytes[0] != VERSION {
            return Err(HandshakeError::Malformed);
        }
        let mut id = [0u8; 16];
        id.copy_from_slice(&bytes[1..17]);
        Ok(Self {
            id: LinkId::from_bytes(id),
            noise: bytes[17..].to_vec(),
        })
    }

    pub fn link(&self) -> LinkId {
        self.id
    }

    /// Opens message 1 under the judged link's key before anything is said of the link: a
    /// dialler who saw only the id gets [`GuestRefusal::Unproven`], never `Expired`. On any
    /// error the host sends [`refusal_frame`] and closes.
    pub fn answer(
        self,
        judgment: &Judgment,
        hello: &HostHello,
    ) -> Result<(Answering, Vec<u8>), GuestRefusal> {
        let unproven = |_| GuestRefusal::Unproven;
        let mut noise = responder(&judgment.psk, self.id).map_err(unproven)?;
        let payload = read_message(&self.noise, |buf| noise.read_message(&self.noise, buf))
            .map_err(unproven)?;
        if !payload.is_empty() {
            return Err(GuestRefusal::Unproven);
        }
        if judgment.expired {
            return Err(GuestRefusal::Expired);
        }
        let sealed = hello.bytes();
        let reply =
            write_message(&sealed, |buf| noise.write_message(&sealed, buf)).map_err(unproven)?;
        let hash = handshake_hash(&noise).map_err(unproven)?;
        let noise = noise
            .into_transport_mode()
            .map_err(|_| GuestRefusal::Unproven)?;
        Ok((Answering { noise, hash }, reply))
    }
}

impl fmt::Debug for Hello {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("Hello").field("id", &self.id).finish()
    }
}

pub struct Answering {
    noise: snow::TransportState,
    hash: [u8; 32],
}

impl Answering {
    pub fn confirm(mut self, proof: &[u8]) -> Result<(Channel, GuestRequest), HandshakeError> {
        let payload = read_message(proof, |buf| self.noise.read_message(proof, buf))?;
        let request = GuestRequest::read(&payload)?;
        Ok((
            Channel {
                noise: self.noise,
                hash: self.hash,
            },
            request,
        ))
    }
}

impl fmt::Debug for Answering {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("Answering")
    }
}

fn initiator(psk: &Psk, id: LinkId) -> Result<snow::HandshakeState, HandshakeError> {
    build(psk, id, true)
}

fn responder(psk: &Psk, id: LinkId) -> Result<snow::HandshakeState, HandshakeError> {
    build(psk, id, false)
}

fn noise_builder(params: snow::params::NoiseParams) -> snow::Builder<'static> {
    snow::Builder::with_resolver(params, Box::new(GuestResolver))
}

struct GuestResolver;

impl snow::resolvers::CryptoResolver for GuestResolver {
    fn resolve_rng(&self) -> Option<Box<dyn snow::types::Random>> {
        Some(Box::new(GuestRng))
    }

    fn resolve_dh(&self, choice: &snow::params::DHChoice) -> Option<Box<dyn snow::types::Dh>> {
        match *choice {
            snow::params::DHChoice::Curve25519 => Some(Box::new(Dh25519::default())),
            _ => None,
        }
    }

    fn resolve_hash(
        &self,
        choice: &snow::params::HashChoice,
    ) -> Option<Box<dyn snow::types::Hash>> {
        match *choice {
            snow::params::HashChoice::SHA256 => Some(Box::new(HashSha256::default())),
            _ => None,
        }
    }

    fn resolve_cipher(
        &self,
        choice: &snow::params::CipherChoice,
    ) -> Option<Box<dyn snow::types::Cipher>> {
        match *choice {
            snow::params::CipherChoice::ChaChaPoly => Some(Box::new(CipherChaChaPoly::default())),
            _ => None,
        }
    }
}

struct GuestRng;

impl rand08::RngCore for GuestRng {
    fn next_u32(&mut self) -> u32 {
        rand08::rngs::OsRng.next_u32()
    }

    fn next_u64(&mut self) -> u64 {
        rand08::rngs::OsRng.next_u64()
    }

    fn fill_bytes(&mut self, dest: &mut [u8]) {
        rand08::rngs::OsRng.fill_bytes(dest);
    }

    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), rand08::Error> {
        rand08::rngs::OsRng.try_fill_bytes(dest)
    }
}

impl rand08::CryptoRng for GuestRng {}

impl snow::types::Random for GuestRng {}

#[derive(Default)]
struct Dh25519 {
    privkey: [u8; 32],
    pubkey: [u8; 32],
}

impl Drop for Dh25519 {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.privkey);
    }
}

impl Dh25519 {
    fn derive_pubkey(&mut self) {
        self.pubkey = curve25519_dalek::montgomery::MontgomeryPoint::mul_base_clamped(self.privkey)
            .to_bytes();
    }
}

impl snow::types::Dh for Dh25519 {
    fn name(&self) -> &'static str {
        "25519"
    }

    fn pub_len(&self) -> usize {
        32
    }

    fn priv_len(&self) -> usize {
        32
    }

    fn set(&mut self, privkey: &[u8]) {
        self.privkey = [0u8; 32];
        let len = privkey.len().min(32);
        self.privkey[..len].copy_from_slice(&privkey[..len]);
        self.derive_pubkey();
    }

    fn generate(&mut self, rng: &mut dyn snow::types::Random) {
        let mut bytes = [0u8; 32];
        rng.fill_bytes(&mut bytes);
        self.privkey = bytes;
        zeroize::Zeroize::zeroize(&mut bytes);
        self.derive_pubkey();
    }

    fn pubkey(&self) -> &[u8] {
        &self.pubkey
    }

    fn privkey(&self) -> &[u8] {
        &self.privkey
    }

    fn dh(&self, pubkey: &[u8], out: &mut [u8]) -> Result<(), snow::Error> {
        if pubkey.len() < 32 || out.len() < 32 {
            return Err(snow::Error::Dh);
        }
        let mut peer = [0u8; 32];
        peer.copy_from_slice(&pubkey[..32]);
        let shared = curve25519_dalek::montgomery::MontgomeryPoint(peer)
            .mul_clamped(self.privkey)
            .to_bytes();
        out[..32].copy_from_slice(&shared);
        Ok(())
    }
}

#[derive(Default)]
struct CipherChaChaPoly {
    key: [u8; 32],
}

impl Drop for CipherChaChaPoly {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.key);
    }
}

impl snow::types::Cipher for CipherChaChaPoly {
    fn name(&self) -> &'static str {
        "ChaChaPoly"
    }

    fn set(&mut self, key: &[u8]) {
        self.key = [0u8; 32];
        let len = key.len().min(32);
        self.key[..len].copy_from_slice(&key[..len]);
    }

    fn encrypt(&self, nonce: u64, authtext: &[u8], plaintext: &[u8], out: &mut [u8]) -> usize {
        use chacha20poly1305::{aead::AeadInPlace, ChaCha20Poly1305, KeyInit};
        let mut nonce_bytes = [0u8; 12];
        nonce_bytes[4..].copy_from_slice(&nonce.to_le_bytes());
        out[..plaintext.len()].copy_from_slice(plaintext);
        let tag = ChaCha20Poly1305::new(&self.key.into())
            .encrypt_in_place_detached(&nonce_bytes.into(), authtext, &mut out[..plaintext.len()])
            .expect("ChaCha20-Poly1305 encryption");
        out[plaintext.len()..plaintext.len() + tag.len()].copy_from_slice(&tag);
        plaintext.len() + tag.len()
    }

    fn decrypt(
        &self,
        nonce: u64,
        authtext: &[u8],
        ciphertext: &[u8],
        out: &mut [u8],
    ) -> Result<usize, snow::Error> {
        use chacha20poly1305::{aead::AeadInPlace, ChaCha20Poly1305, KeyInit};
        const TAG_LEN: usize = 16;
        let message_len = ciphertext
            .len()
            .checked_sub(TAG_LEN)
            .ok_or(snow::Error::Decrypt)?;
        let mut nonce_bytes = [0u8; 12];
        nonce_bytes[4..].copy_from_slice(&nonce.to_le_bytes());
        out[..message_len].copy_from_slice(&ciphertext[..message_len]);
        ChaCha20Poly1305::new(&self.key.into())
            .decrypt_in_place_detached(
                &nonce_bytes.into(),
                authtext,
                &mut out[..message_len],
                ciphertext[message_len..].into(),
            )
            .map_err(|_| snow::Error::Decrypt)?;
        Ok(message_len)
    }
}

struct HashSha256 {
    hasher: sha2::Sha256,
}

impl Default for HashSha256 {
    fn default() -> Self {
        use sha2::Digest;
        Self {
            hasher: sha2::Sha256::new(),
        }
    }
}

impl snow::types::Hash for HashSha256 {
    fn block_len(&self) -> usize {
        64
    }

    fn hash_len(&self) -> usize {
        32
    }

    fn name(&self) -> &'static str {
        "SHA256"
    }

    fn reset(&mut self) {
        use sha2::Digest;
        self.hasher = sha2::Sha256::new();
    }

    fn input(&mut self, data: &[u8]) {
        use sha2::Digest;
        self.hasher.update(data);
    }

    fn result(&mut self, out: &mut [u8]) {
        use sha2::Digest;
        let hash = self.hasher.finalize_reset();
        out[..32].copy_from_slice(&hash);
    }
}

fn build(psk: &Psk, id: LinkId, initiator: bool) -> Result<snow::HandshakeState, HandshakeError> {
    let prologue = prologue(id);
    let params =
        snow::params::NoiseParams::from_str(PATTERN).map_err(|_| HandshakeError::Failed)?;
    let builder = noise_builder(params)
        .prologue(&prologue)
        .psk(0, psk.as_bytes());
    let built = if initiator {
        builder.build_initiator()
    } else {
        builder.build_responder()
    };
    built.map_err(|_| HandshakeError::Failed)
}

fn prologue(id: LinkId) -> Vec<u8> {
    let mut out = PROLOGUE_LABEL.to_vec();
    out.extend_from_slice(&id.as_bytes());
    out
}

fn handshake_hash(noise: &snow::HandshakeState) -> Result<[u8; 32], HandshakeError> {
    let hash = noise.get_handshake_hash();
    hash.try_into().map_err(|_| HandshakeError::Failed)
}

fn write_message(
    payload: &[u8],
    write: impl FnOnce(&mut [u8]) -> Result<usize, snow::Error>,
) -> Result<Vec<u8>, HandshakeError> {
    let size = payload.len().saturating_add(128).min(MAX_MESSAGE);
    if payload.len() >= MAX_MESSAGE {
        return Err(HandshakeError::Malformed);
    }
    let mut buf = vec![0u8; size];
    let len = write(&mut buf).map_err(|_| HandshakeError::Failed)?;
    buf.truncate(len);
    Ok(buf)
}

fn read_message(
    message: &[u8],
    read: impl FnOnce(&mut [u8]) -> Result<usize, snow::Error>,
) -> Result<Vec<u8>, HandshakeError> {
    if message.is_empty() || message.len() > MAX_MESSAGE {
        return Err(HandshakeError::Malformed);
    }
    let mut buf = vec![0u8; message.len()];
    let len = read(&mut buf).map_err(|_| HandshakeError::Failed)?;
    buf.truncate(len);
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant, SystemTime};

    use super::*;
    use crate::{judge, Deadline, LiveLink, Now};

    /// A message 1 under the link's own key, carrying `payload`, which `Dial` never sends.
    fn message_1_carrying(link: &GuestLink, payload: &[u8]) -> Vec<u8> {
        let mut noise = initiator(&Psk::of(link), link.id()).unwrap();
        let body = write_message(payload, |buf| noise.write_message(payload, buf)).unwrap();
        let mut framed = vec![VERSION];
        framed.extend_from_slice(&link.id().as_bytes());
        framed.extend_from_slice(&body);
        framed
    }

    #[test]
    fn a_message_1_that_carries_data_is_not_answered() {
        let link = GuestLink::mint().expect("random source");
        let now = Now {
            mono: Instant::now(),
            wall: SystemTime::now(),
        };
        let far = Deadline::new(
            now.mono + Duration::from_secs(60),
            now.wall + Duration::from_secs(60),
        );
        let live = LiveLink::new(Psk::of(&link), Control::Input, far);
        let judgment = judge(Some(&live), now).unwrap();
        let hello = HostHello {
            instance: "ab".repeat(32).parse().unwrap(),
            session: [1; 32],
        };
        let answer = |payload: &[u8]| {
            Hello::read(&message_1_carrying(&link, payload))
                .unwrap()
                .answer(&judgment, &hello)
        };
        assert!(answer(&[]).is_ok());
        assert!(matches!(answer(&[1]), Err(GuestRefusal::Unproven)));
    }

    struct Web {
        host_private: zeroize::Zeroizing<[u8; 32]>,
        host_public: [u8; 32],
        page_private: zeroize::Zeroizing<[u8; 32]>,
        page_public: [u8; 32],
    }

    fn web() -> Web {
        let (host_private, host_public) = web_keypair().unwrap();
        let (page_private, page_public) = web_keypair().unwrap();
        Web {
            host_private,
            host_public,
            page_private,
            page_public,
        }
    }

    fn hello() -> HostHello {
        HostHello {
            instance: "ab".repeat(32).parse().unwrap(),
            session: [1; 32],
        }
    }

    /// The page and the host, each with the keys the grant names, open a channel that carries
    /// message 3 and the answer, as a guest link's does.
    #[test]
    fn a_web_handshake_opens_a_channel_with_the_grant_s_keys() {
        let keys = web();
        assert_eq!(web_public_key(&keys.host_private), keys.host_public);
        let grant = [9u8; 206];
        let password = [5u8; 32];
        let page = WebKeys {
            own_private: &keys.page_private,
            peer_public: &keys.host_public,
            psk: &password,
            grant: &grant,
        };
        let host = WebKeys {
            own_private: &keys.host_private,
            peer_public: &keys.page_public,
            psk: &password,
            grant: &grant,
        };
        let (dial, first) = Dial::start_web(page).unwrap();
        let (answering, reply) = answer_web(&first, host, &hello()).unwrap();
        let request = GuestRequest::new(true);
        let (mut page_channel, said, proof) = dial.finish(&reply, request).unwrap();
        assert_eq!(said, hello());
        let (mut host_channel, asked) = answering.confirm(&proof).unwrap();
        assert_eq!(asked, request);
        assert_eq!(page_channel.binding(), host_channel.binding());
        let sealed = host_channel.seal(b"answer").unwrap();
        assert_eq!(page_channel.open(&sealed).unwrap(), b"answer");
    }

    /// Any other browser key, host key, grant or password, on either side, opens nothing: the
    /// host cannot read message 1, or the page cannot read message 2.
    #[test]
    fn a_web_handshake_with_any_other_key_grant_or_password_fails() {
        let keys = web();
        let (stranger_private, stranger_public) = web_keypair().unwrap();
        let grant = [9u8; 206];
        let other_grant = [8u8; 206];
        let page_with = |own: &'static str| -> Vec<u8> {
            let (own_private, peer_public, psk, grant): (&[u8; 32], &[u8; 32], &[u8; 32], &[u8]) =
                match own {
                    "stranger page" => (&stranger_private, &keys.host_public, &NO_PASSWORD, &grant),
                    "wrong host" => (&keys.page_private, &stranger_public, &NO_PASSWORD, &grant),
                    "other grant" => (
                        &keys.page_private,
                        &keys.host_public,
                        &NO_PASSWORD,
                        &other_grant,
                    ),
                    _ => (&keys.page_private, &keys.host_public, &NO_PASSWORD, &grant),
                };
            Dial::start_web(WebKeys {
                own_private,
                peer_public,
                psk,
                grant,
            })
            .unwrap()
            .1
        };
        let host = WebKeys {
            own_private: &keys.host_private,
            peer_public: &keys.page_public,
            psk: &NO_PASSWORD,
            grant: &grant,
        };
        assert!(answer_web(&page_with("right"), host, &hello()).is_ok());
        for case in ["stranger page", "wrong host", "other grant"] {
            assert!(
                answer_web(&page_with(case), host, &hello()).is_err(),
                "{case}"
            );
        }
        // A wrong password is only found at message 2, which the page cannot read.
        let (dial, first) = Dial::start_web(WebKeys {
            own_private: &keys.page_private,
            peer_public: &keys.host_public,
            psk: &[1; 32],
            grant: &grant,
        })
        .unwrap();
        let (_, reply) = answer_web(&first, host, &hello()).unwrap();
        assert!(matches!(
            dial.finish(&reply, GuestRequest::new(false)),
            Err(HandshakeError::Failed)
        ));
        assert!(answer_web(&[2], host, &hello()).is_err());
    }

    /// Seals an arbitrary plaintext as message 3 on a real handshake and hands it to
    /// `Answering::confirm`, exercising the host's wire check without a production seam.
    fn confirm_message_3(payload: &[u8]) -> Result<GuestRequest, HandshakeError> {
        let link = GuestLink::mint().expect("random source");
        let now = Now {
            mono: Instant::now(),
            wall: SystemTime::now(),
        };
        let far = Deadline::new(
            now.mono + Duration::from_secs(60),
            now.wall + Duration::from_secs(60),
        );
        let live = LiveLink::new(Psk::of(&link), Control::Input, far);
        let judgment = judge(Some(&live), now).unwrap();
        let (mut dial, message1) = Dial::start(&link).unwrap();
        let host_hello = HostHello::with_capabilities(hello().instance, [7; 32], HOST_CAP_VIEWPORT);
        let (answering, reply) = Hello::read(&message1)
            .unwrap()
            .answer(&judgment, &host_hello)
            .unwrap();
        read_message(&reply, |buf| dial.noise.read_message(&reply, buf)).unwrap();
        let mut transport = dial.noise.into_transport_mode().unwrap();
        let proof = write_message(payload, |buf| transport.write_message(payload, buf)).unwrap();
        answering.confirm(&proof).map(|(_, request)| request)
    }

    #[test]
    fn malformed_guest_request_payloads_are_rejected_and_bounds_are_accepted() {
        let valid_9 = |flags: u8, ver: u8, w: u16, h: u16, dpr: u16, rate: u8| {
            let [w0, w1] = w.to_be_bytes();
            let [h0, h1] = h.to_be_bytes();
            let [d0, d1] = dpr.to_be_bytes();
            vec![flags, ver, w0, w1, h0, h1, d0, d1, rate]
        };

        // Boundary values accepted.
        let min_vp = GuestViewport::new(1, 1, 100, 0).expect("min bounds");
        let max_vp = GuestViewport::new(16_384, 16_384, 16_000, 240).expect("max bounds");
        let rate5_vp = GuestViewport::new(1280, 720, 1000, 5).expect("min nonzero rate");
        assert_eq!(
            confirm_message_3(&valid_9(0x02, 1, 1, 1, 100, 0)),
            Ok(GuestRequest {
                input: false,
                viewport: Some(min_vp),
                codecs: 0,
            })
        );
        assert_eq!(
            confirm_message_3(&valid_9(0x03, 1, 16_384, 16_384, 16_000, 240)),
            Ok(GuestRequest {
                input: true,
                viewport: Some(max_vp),
                codecs: 0,
            })
        );
        assert_eq!(
            confirm_message_3(&valid_9(0x03, 1, 1280, 720, 1000, 5)),
            Ok(GuestRequest {
                input: true,
                viewport: Some(rate5_vp),
                codecs: 0,
            })
        );
        assert_eq!(
            confirm_message_3(&[0x05, crate::KNOWN_CODECS]),
            Ok(GuestRequest {
                input: true,
                viewport: None,
                codecs: crate::KNOWN_CODECS,
            })
        );
        let mut valid_10 = valid_9(0x07, 1, 1280, 720, 1000, 60);
        valid_10.push(crate::Codec::H264.bit() | crate::Codec::Av1.bit());
        assert_eq!(
            confirm_message_3(&valid_10),
            Ok(GuestRequest {
                input: true,
                viewport: Some(GuestViewport::new(1280, 720, 1000, 60).unwrap()),
                codecs: crate::Codec::H264.bit() | crate::Codec::Av1.bit(),
            })
        );

        let invalid: &[(&str, Vec<u8>)] = &[
            ("empty", vec![]),
            ("1-byte flag 2", vec![2]),
            ("1-byte flag 3", vec![3]),
            ("wrong len 2", vec![1, 0]),
            ("2-byte zero codecs", vec![0x05, 0]),
            ("2-byte unknown codec bit", vec![0x05, 0x08]),
            ("wrong len 8", vec![3, 1, 5, 0, 2, 208, 3, 232]),
            ("wrong len 10", vec![3, 1, 5, 0, 2, 208, 3, 232, 60, 0]),
            (
                "10-byte zero codecs",
                vec![7, 1, 5, 0, 2, 208, 3, 232, 60, 0],
            ),
            (
                "10-byte unknown codec bit",
                vec![7, 1, 5, 0, 2, 208, 3, 232, 60, 0x10],
            ),
            (
                "missing viewport flag",
                valid_9(0x01, 1, 1280, 720, 1000, 60),
            ),
            ("reserved flag bit", valid_9(0x07, 1, 1280, 720, 1000, 60)),
            ("version 0", valid_9(0x03, 0, 1280, 720, 1000, 60)),
            ("version 2", valid_9(0x03, 2, 1280, 720, 1000, 60)),
            ("width 0", valid_9(0x03, 1, 0, 720, 1000, 60)),
            ("width 16385", valid_9(0x03, 1, 16_385, 720, 1000, 60)),
            ("height 0", valid_9(0x03, 1, 1280, 0, 1000, 60)),
            ("height 16385", valid_9(0x03, 1, 1280, 16_385, 1000, 60)),
            ("dpr 99", valid_9(0x03, 1, 1280, 720, 99, 60)),
            ("dpr 16001", valid_9(0x03, 1, 1280, 720, 16_001, 60)),
            ("rate 1", valid_9(0x03, 1, 1280, 720, 1000, 1)),
            ("rate 4", valid_9(0x03, 1, 1280, 720, 1000, 4)),
            ("rate 241", valid_9(0x03, 1, 1280, 720, 1000, 241)),
        ];
        for (name, bytes) in invalid {
            assert_eq!(
                confirm_message_3(bytes),
                Err(HandshakeError::Malformed),
                "{name}"
            );
        }
    }

    #[test]
    fn guest_resolver_supports_only_guest_suite_and_matches_vectors() {
        use snow::params::{CipherChoice, DHChoice, HashChoice};
        use snow::resolvers::CryptoResolver;

        let resolver = GuestResolver;
        assert!(resolver.resolve_rng().is_some());
        assert!(resolver.resolve_dh(&DHChoice::Curve25519).is_some());
        assert!(resolver.resolve_dh(&DHChoice::Ed448).is_none());
        assert!(resolver.resolve_cipher(&CipherChoice::ChaChaPoly).is_some());
        assert!(resolver.resolve_cipher(&CipherChoice::AESGCM).is_none());
        assert!(resolver.resolve_hash(&HashChoice::SHA256).is_some());
        assert!(resolver.resolve_hash(&HashChoice::SHA512).is_none());
        assert!(resolver.resolve_hash(&HashChoice::Blake2s).is_none());
        assert!(resolver.resolve_hash(&HashChoice::Blake2b).is_none());

        let mut hasher = resolver.resolve_hash(&HashChoice::SHA256).unwrap();
        let mut digest = [0u8; 32];
        hasher.input(b"abc");
        hasher.result(&mut digest);
        assert_eq!(
            digest,
            [
                0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
                0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61,
                0xf2, 0x00, 0x15, 0xad,
            ]
        );

        let mut dh = resolver.resolve_dh(&DHChoice::Curve25519).unwrap();
        let scalar: [u8; 32] = [
            0xa5, 0x46, 0xe3, 0x6b, 0xf0, 0x52, 0x7c, 0x9d, 0x3b, 0x16, 0x15, 0x4b, 0x82, 0x46,
            0x5e, 0xdd, 0x62, 0x14, 0x4c, 0x0a, 0xc1, 0xfc, 0x5a, 0x18, 0x50, 0x6a, 0x22, 0x44,
            0xba, 0x44, 0x9a, 0xc4,
        ];
        let peer: [u8; 32] = [
            0xe6, 0xdb, 0x68, 0x67, 0x58, 0x30, 0x30, 0xdb, 0x35, 0x94, 0xc1, 0xa4, 0x24, 0xb1,
            0x5f, 0x7c, 0x72, 0x66, 0x24, 0xec, 0x26, 0xb3, 0x35, 0x3b, 0x10, 0xa9, 0x03, 0xa6,
            0xd0, 0xab, 0x1c, 0x4c,
        ];
        dh.set(&scalar);
        let mut shared = [0u8; 32];
        dh.dh(&peer, &mut shared).unwrap();
        assert_eq!(
            shared,
            [
                0xc3, 0xda, 0x55, 0x37, 0x9d, 0xe9, 0xc6, 0x90, 0x8e, 0x94, 0xea, 0x4d, 0xf2, 0x8d,
                0x08, 0x4f, 0x32, 0xec, 0xcf, 0x03, 0x49, 0x1c, 0x71, 0xf7, 0x54, 0xb4, 0x07, 0x55,
                0x77, 0xa2, 0x85, 0x52,
            ]
        );

        let mut cipher = resolver.resolve_cipher(&CipherChoice::ChaChaPoly).unwrap();
        cipher.set(&[0x42; 32]);
        let mut sealed = [0u8; 21];
        assert_eq!(cipher.encrypt(7, b"ad", b"hello", &mut sealed), 21);
        let mut opened = [0u8; 5];
        assert_eq!(cipher.decrypt(7, b"ad", &sealed, &mut opened), Ok(5));
        assert_eq!(&opened, b"hello");
        assert!(cipher
            .decrypt(7, b"ad", &sealed[..15], &mut opened)
            .is_err());
    }
}
