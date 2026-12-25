//! The relay's side of a guest link's datagram lane, which the host and the splice share
//! (`docs/superpowers/specs/2026-11-18-guest-datagram-lane-design.md` §10 and §17): the headers,
//! the relay's text messages, the lane proof, the nonce a `lane-offer` carries and the token a
//! `carrier` answer hands the page.
//!
//! A lane-capable host sends [`LANE_HEADER`] on its seat. Once the pipe is paired and allowed,
//! a splice with a WebTransport endpoint offers it a lane with a fresh [`Nonce`]; the host opens
//! the lane (`/g/<id>?side=lane`) with a [`LaneProof`] over that nonce, signed with the link's
//! claim key. An admitted page asks for a carrier, and is handed an [`AttachToken`] for the
//! endpoint. Nothing here admits anyone: `judge` admits the guest, and a refusal on this path
//! leaves the stream as it is.
//!
//! Built in every configuration of this crate, with no QUIC stack: the host, `rdx`,
//! `rdx-account` and the viewer core link it. The text messages are read with `serde_json`,
//! which every graph that links this crate already holds through `rdx-control`, through a map
//! visitor of its own that refuses a duplicate key, which `serde_json::Value` would let the last
//! of win.

use std::{fmt, time::Duration};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use ed25519_dalek::{Signature, VerifyingKey};
use rdx_guest::LinkId;
use serde::de::{self, Deserialize, Deserializer, MapAccess, Visitor};
use serde_json::Value;

use crate::{
    relay_claim::{hex, unhex},
    route::{self, Authority, RouteTicket},
};

/// The largest datagram either side hands the relay, and the `max` of every `lane-offer` and
/// `carrier`: what quinn carries at a 1200-byte MTU with a 20-byte connection id, less two bytes
/// for WebTransport's session prefix (§10.5).
pub const MAX_DATAGRAM: usize = 1148;
/// The most a relay text message may hold; a longer one is ignored.
pub const MAX_TEXT: usize = 1024;
/// A lane-capable host's guest-link seat carries exactly one, of value `1`.
pub const LANE_HEADER: &str = "x-rdx-lane";
/// The lane's one header: its [`LaneProof`].
pub const PROOF_HEADER: &str = "x-rdx-lane-proof";
/// The lane's `side` in the seat's query: `/g/<id>?side=lane`.
pub const LANE_SIDE: &str = "lane";
/// The one carrier: WebTransport.
pub const CARRIER: &str = "wt";
/// The path of a page carrier's CONNECT, before `/<token>`.
pub const CARRIER_PATH: &str = "/l";
/// The path of a host QUIC datagram lane's CONNECT, before `/<token>`.
pub const HOST_CARRIER_PATH: &str = "/h";
/// How long a `lane-offer`'s nonce stays good, unless it is used or replaced first.
pub const NONCE_LIFE: Duration = Duration::from_secs(120);
/// How long a `carrier` answer's token stays good, unless it is used first.
pub const TOKEN_LIFE: Duration = Duration::from_secs(30);
/// How long the splice waits for the host's lane before it answers a page's ask.
pub const LANE_WAIT: Duration = Duration::from_secs(5);
/// The most `lane-offer`s one pipe is sent.
pub const OFFERS_PER_PIPE: u8 = 3;
/// The most `carrier?` asks one guest seat is answered in its life.
pub const ASKS_PER_SEAT: u8 = 16;

/// What a lane proof signs first: a domain no relay claim (`RDX-RELAY-CLAIM\x01`) begins with,
/// so a seen claim proves no lane.
const PROOF_DOMAIN: &[u8; 15] = b"RDX-GUEST-LANE\x01";
/// The longest proof text: `1.`, twenty digits, `.` and 128 hex digits.
const PROOF_TEXT_MAX: usize = 151;
/// 32 bytes in base64url without padding.
const TEXT_32: usize = 43;

/// The nonce a `lane-offer` carries: 32 random bytes, good once, until replaced or
/// [`NONCE_LIFE`] passes.
#[derive(Clone, PartialEq, Eq)]
pub struct Nonce([u8; 32]);

/// The token a `carrier` answer hands the page: 32 random bytes, good once for
/// [`TOKEN_LIFE`], bound to one pipe. It is compared in constant time only.
#[derive(Clone)]
pub struct AttachToken([u8; 32]);

impl Nonce {
    /// A fresh nonce, or `None` when the system's random source fails.
    pub fn random() -> Option<Self> {
        random32().map(Self)
    }

    /// Exactly 43 base64url characters without padding, canonical.
    pub fn parse(text: &str) -> Option<Self> {
        from_text32(text).map(Self)
    }

    pub fn text(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.0)
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }
}

impl AttachToken {
    /// A fresh token, or `None` when the system's random source fails.
    pub fn random() -> Option<Self> {
        random32().map(Self)
    }

    /// Exactly 43 base64url characters without padding, canonical.
    pub fn parse(text: &str) -> Option<Self> {
        from_text32(text).map(Self)
    }

    pub fn text(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.0)
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }
}

impl fmt::Debug for Nonce {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("Nonce(..)")
    }
}

impl fmt::Debug for AttachToken {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("AttachToken(..)")
    }
}

fn random32() -> Option<[u8; 32]> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).ok()?;
    Some(bytes)
}

fn from_text32(text: &str) -> Option<[u8; 32]> {
    if text.len() != TEXT_32 {
        return None;
    }
    URL_SAFE_NO_PAD.decode(text).ok()?.try_into().ok()
}

/// The lane's header value `1.<generation>.<signature hex>`: the link's claim key over
/// `RDX-GUEST-LANE\x01` ‖ link id ‖ generation ‖ nonce (§10.3).
pub struct LaneProof {
    pub(crate) generation: u64,
    pub(crate) signature: [u8; 64],
}

impl LaneProof {
    /// The generation of the claim the host's seat was dialled with.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The literal `1`, the generation in decimal (1 to 2^64 − 1, no leading zero) and 128
    /// lowercase hex digits, at most 151 bytes; anything else is `None`.
    pub fn parse(text: &str) -> Option<Self> {
        if text.len() > PROOF_TEXT_MAX {
            return None;
        }
        let mut parts = text.split('.');
        if parts.next()? != "1" {
            return None;
        }
        let generation = parts.next()?;
        if generation.starts_with('0') || !generation.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let generation = generation.parse().ok()?;
        let signature = unhex(parts.next()?)?;
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            generation,
            signature,
        })
    }

    pub fn text(&self) -> String {
        format!("1.{}.{}", self.generation, hex(&self.signature))
    }

    /// Whether this proves the lane of link `id` for `nonce`, by the key `public_key` pinned
    /// for the link: strict Ed25519, so no other encoding of the signature or a weak key passes.
    pub fn verify(&self, id: LinkId, public_key: &[u8; 32], nonce: &Nonce) -> bool {
        let Ok(key) = VerifyingKey::from_bytes(public_key) else {
            return false;
        };
        let message = proof_message(id, self.generation, nonce);
        key.verify_strict(&message, &Signature::from_bytes(&self.signature))
            .is_ok()
    }
}

/// The 71 bytes a lane proof signs.
pub(crate) fn proof_message(id: LinkId, generation: u64, nonce: &Nonce) -> [u8; 71] {
    let mut message = [0u8; 71];
    message[..15].copy_from_slice(PROOF_DOMAIN);
    message[15..31].copy_from_slice(&id.as_bytes());
    message[31..39].copy_from_slice(&generation.to_be_bytes());
    message[39..].copy_from_slice(&nonce.0);
    message
}

/// One relay text message (§10.2): one JSON object, at most [`MAX_TEXT`] bytes, `"v":1`. None
/// is ever forwarded to the other seat or metered.
#[derive(Debug)]
pub enum RelayText {
    /// Splice to a lane-capable host seat: open a lane with a proof over `nonce`, or directly
    /// over QUIC/WebTransport using `quic` when offered (falling back to TCP/WS on failure).
    LaneOffer {
        nonce: Nonce,
        max: u16,
        quic: Option<HostCarrierOffer>,
    },
    /// Page to splice: is there a carrier for this pipe?
    CarrierAsk,
    /// Splice to page: the carrier to open.
    Carrier(CarrierOffer),
    /// Splice to page: there is none.
    NoCarrier,
    /// Host or guest seat to splice: ask for a reflexive UDP probe target and token.
    ProbeAsk,
    /// Splice to host or guest seat: the UDP `host:port` to probe and the token authenticating it.
    Probe { addr: String, token: AttachToken },
    /// Splice to host or guest seat: reflexive UDP probing is unavailable.
    NoProbe,
    /// Splice to host or guest seat: authenticated relay probe is unavailable, but a STUN server
    /// at `stun` (`<host:port>`) is advertised on the `"no-probe"` message so newer hosts probe
    /// STUN directly while older hosts ignore the unknown `"stun"` field as [`Self::NoProbe`].
    NoProbeWithStun { stun: String },
    /// Protected relay to a route-capable host seat: the direct machine to dial and the host's
    /// route ticket (`2026-11-23-guest-route-handout-design.md` §5.4). Its side is not judged
    /// here: the host takes only a host's ticket.
    Handout {
        authority: Authority,
        ticket: RouteTicket,
    },
}

/// What a `lane-offer` hands a host that can dial the splice's WebTransport endpoint directly
/// over QUIC (`/h/<token>`).
#[derive(Debug, Clone)]
pub struct HostCarrierOffer {
    /// `https://<authority>/h`; the host dials it with `/<token>` after it.
    pub url: String,
    pub token: AttachToken,
    /// The SHA-256 of the rig's self-signed certificate, only from a splice started with
    /// `--webtransport-self-signed`.
    pub cert_sha256: Option<[u8; 32]>,
}

/// What a `carrier` answer hands the page.
#[derive(Debug)]
pub struct CarrierOffer {
    /// `https://<authority>/l`; the page dials it with `/<token>` after it.
    pub url: String,
    pub token: AttachToken,
    pub max: u16,
    /// The SHA-256 of the rig's self-signed certificate, only from a splice started with
    /// `--webtransport-self-signed`.
    pub cert_sha256: Option<[u8; 32]>,
}

/// Whether `addr` is `<host>:<port>` or `[<ipv6>]:<port>` with a non-zero port and no path,
/// query, fragment, userinfo or whitespace/control bytes.
pub fn is_probe_addr(addr: &str) -> bool {
    if addr.is_empty()
        || addr.contains(['/', '?', '#', '@'])
        || addr
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return false;
    }
    if let Some(rest) = addr.strip_prefix('[') {
        let Some((ip, port)) = rest.split_once("]:") else {
            return false;
        };
        ip.parse::<std::net::Ipv6Addr>().is_ok() && port.parse::<u16>().is_ok_and(|port| port != 0)
    } else {
        let Some((host, port)) = addr.rsplit_once(':') else {
            return false;
        };
        !host.is_empty() && !host.contains(':') && port.parse::<u16>().is_ok_and(|port| port != 0)
    }
}

/// Whether `url` is `https://<authority>/h` with no query, fragment, userinfo or extra path.
fn is_host_carrier_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let Some(authority) = rest.strip_suffix(HOST_CARRIER_PATH) else {
        return false;
    };
    !authority.is_empty()
        && !authority.contains(['/', '?', '#', '@'])
        && !authority
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
}

/// Parses optional host QUIC carrier fields on a `lane-offer`: `Some(None)` when none are
/// present (legacy offer), `Some(Some(offer))` when valid, or `None` when partially present or
/// malformed.
fn parse_host_carrier(fields: &Fields) -> Option<Option<HostCarrierOffer>> {
    let url = fields.get("url");
    let token = fields.get("token");
    let cert = fields.get("cert_sha256");
    if url.is_none() && token.is_none() && cert.is_none() {
        return Some(None);
    }
    let url = url?.as_str()?;
    if !is_host_carrier_url(url) {
        return None;
    }
    let token = AttachToken::parse(token?.as_str()?)?;
    let cert_sha256 = match cert {
        None => None,
        Some(value) => Some(unhex(value.as_str()?)?),
    };
    Some(Some(HostCarrierOffer {
        url: url.to_owned(),
        token,
        cert_sha256,
    }))
}

impl RelayText {
    /// The message `text` holds, or `None` for one its receiver ignores: longer than
    /// [`MAX_TEXT`], not one JSON object, a duplicate key, another `v`, an unknown kind, or a
    /// field of its kind missing or of another type. Fields not listed are ignored.
    pub fn parse(text: &str) -> Option<Self> {
        let fields = Fields::read(text)?;
        let field = |name: &str| fields.get(name);
        let max = || u16::try_from(field("max")?.as_u64()?).ok();
        let is_carrier = || field("carrier").and_then(Value::as_str) == Some(CARRIER);
        match fields.kind()? {
            "lane-offer" if is_carrier() => Some(Self::LaneOffer {
                nonce: Nonce::parse(field("nonce")?.as_str()?)?,
                max: max()?,
                quic: parse_host_carrier(&fields)?,
            }),
            "carrier?" => Some(Self::CarrierAsk),
            "carrier" if is_carrier() => {
                let url = field("url")?.as_str()?;
                if !url.starts_with("https://") {
                    return None;
                }
                let cert_sha256 = match field("cert_sha256") {
                    None => None,
                    Some(value) => Some(unhex(value.as_str()?)?),
                };
                Some(Self::Carrier(CarrierOffer {
                    url: url.to_owned(),
                    token: AttachToken::parse(field("token")?.as_str()?)?,
                    max: max()?,
                    cert_sha256,
                }))
            }
            "no-carrier" => Some(Self::NoCarrier),
            "probe?" => Some(Self::ProbeAsk),
            "probe" => {
                let addr = field("addr")?.as_str()?;
                if !is_probe_addr(addr) {
                    return None;
                }
                let token = AttachToken::parse(field("token")?.as_str()?)?;
                Some(Self::Probe {
                    addr: addr.to_owned(),
                    token,
                })
            }
            "no-probe" => match field("stun") {
                None => Some(Self::NoProbe),
                Some(value) => match value.as_str().filter(|addr| is_probe_addr(addr)) {
                    Some(stun) => Some(Self::NoProbeWithStun {
                        stun: stun.to_owned(),
                    }),
                    None => Some(Self::NoProbe),
                },
            },
            route::HANDOUT_KIND => {
                let (authority, ticket) = route::read_handout(&fields)?;
                Some(Self::Handout { authority, ticket })
            }
            _ => None,
        }
    }

    /// The message's one spelling, fields in the order §10.2 lists them.
    pub fn text(&self) -> String {
        match self {
            Self::LaneOffer { nonce, max, quic } => match quic {
                None => format!(
                    r#"{{"v":1,"t":"lane-offer","nonce":"{}","carrier":"{CARRIER}","max":{max}}}"#,
                    nonce.text()
                ),
                Some(offer) => {
                    let url = serde_json::to_string(&offer.url).expect("a string is JSON");
                    let cert = offer
                        .cert_sha256
                        .map(|hash| format!(r#","cert_sha256":"{}""#, hex(&hash)))
                        .unwrap_or_default();
                    format!(
                        r#"{{"v":1,"t":"lane-offer","nonce":"{}","carrier":"{CARRIER}","max":{max},"url":{url},"token":"{}"{cert}}}"#,
                        nonce.text(),
                        offer.token.text()
                    )
                }
            },
            Self::CarrierAsk => r#"{"v":1,"t":"carrier?"}"#.to_owned(),
            Self::Carrier(offer) => {
                let url = serde_json::to_string(&offer.url).expect("a string is JSON");
                let cert = offer
                    .cert_sha256
                    .map(|hash| format!(r#","cert_sha256":"{}""#, hex(&hash)))
                    .unwrap_or_default();
                format!(
                    r#"{{"v":1,"t":"carrier","carrier":"{CARRIER}","url":{url},"token":"{}","max":{}{cert}}}"#,
                    offer.token.text(),
                    offer.max
                )
            }
            Self::NoCarrier => r#"{"v":1,"t":"no-carrier"}"#.to_owned(),
            Self::ProbeAsk => r#"{"v":1,"t":"probe?"}"#.to_owned(),
            Self::Probe { addr, token } => {
                let addr = serde_json::to_string(addr).expect("a string is JSON");
                format!(
                    r#"{{"v":1,"t":"probe","addr":{addr},"token":"{}"}}"#,
                    token.text()
                )
            }
            Self::NoProbe => r#"{"v":1,"t":"no-probe"}"#.to_owned(),
            Self::NoProbeWithStun { stun } => {
                let stun = serde_json::to_string(stun).expect("a string is JSON");
                format!(r#"{{"v":1,"t":"no-probe","stun":{stun}}}"#)
            }
            Self::Handout { authority, ticket } => route::handout_text(authority, ticket),
        }
    }
}

/// A JSON object's members in order, refused when a key comes twice.
pub(crate) struct Fields(Vec<(String, Value)>);

impl Fields {
    /// One relay JSON object under §10.2's rules, or `None` for one its receiver ignores: longer
    /// than [`MAX_TEXT`], not one JSON object, a key twice, or a `v` other than the number 1.
    pub(crate) fn read(text: &str) -> Option<Self> {
        if text.len() > MAX_TEXT {
            return None;
        }
        let fields: Self = serde_json::from_str(text).ok()?;
        (fields.get("v")?.as_u64()? == 1).then_some(fields)
    }

    pub(crate) fn get(&self, name: &str) -> Option<&Value> {
        self.0
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value)
    }

    /// The message's kind, its `t`.
    pub(crate) fn kind(&self) -> Option<&str> {
        self.get("t")?.as_str()
    }
}

impl<'de> Deserialize<'de> for Fields {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(FieldsVisitor)
    }
}

struct FieldsVisitor;

impl<'de> Visitor<'de> for FieldsVisitor {
    type Value = Fields;

    fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("a JSON object with no key twice")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Fields, A::Error> {
        let mut fields: Vec<(String, Value)> = Vec::new();
        while let Some(key) = map.next_key::<String>()? {
            if fields.iter().any(|(seen, _)| *seen == key) {
                return Err(de::Error::custom("a key came twice"));
            }
            let value = map.next_value()?;
            fields.push((key, value));
        }
        Ok(Fields(fields))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// §10.3's vector: link id bytes 0x70 to 0x7f, generation 3, nonce bytes 0x80 to 0x9f and
    /// the claim seed 0xa0 to 0xbf.
    pub(crate) const VECTOR_ID: &str = "OBYXE43UOV3HO6DZPJ5XY7L6P4";
    pub(crate) const VECTOR_NONCE: &str = "gIGCg4SFhoeIiYqLjI2Oj5CRkpOUlZaXmJmam5ydnp8";
    const VECTOR_MESSAGE: &str = "5244582d47554553542d4c414e4501707172737475767778797a7b7c7d7e7f0000000000000003808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f";
    pub(crate) const VECTOR_PUBLIC: &str =
        "4fd099ccd47d7893dfe9ec24414ecb0d9b5420232aad30d91c465be33cbe65c4";
    pub(crate) const VECTOR_SIGNATURE: &str = "bd87976b7faeea10213f13c3618e9ec66db8bbac56f6bccacf50afa59be47a9246b4bac28308f58e59025fab9eb43521bb9138677e767e4141f7537fbce48f0e";

    fn vector() -> (LinkId, Nonce, [u8; 32]) {
        (
            LinkId::parse(VECTOR_ID.as_bytes()).unwrap(),
            Nonce::parse(VECTOR_NONCE).unwrap(),
            unhex(VECTOR_PUBLIC).unwrap(),
        )
    }

    /// The splice accepts §10.3's proof, whose bytes the host's signer must give (relay_claim's
    /// test), and nothing that changes a byte the proof binds: another link, generation or
    /// nonce, another key, or a small-order key that only a strict verification refuses.
    #[test]
    fn the_vector_proves_its_lane_and_nothing_else() {
        let (id, nonce, public) = vector();
        assert_eq!(hex(&proof_message(id, 3, &nonce)), VECTOR_MESSAGE);
        let text = format!("1.3.{VECTOR_SIGNATURE}");
        let proof = LaneProof::parse(&text).expect("the vector's header parses");
        assert_eq!(proof.generation(), 3);
        assert_eq!(proof.text(), text);
        assert!(proof.verify(id, &public, &nonce));

        let other_id = LinkId::parse(b"AAAAAAAAAAAAAAAAAAAAAAAAAA").unwrap();
        let other_nonce = Nonce::parse(&"A".repeat(43)).unwrap();
        let other_key = ed25519_dalek::SigningKey::from_bytes(&[0x11; 32])
            .verifying_key()
            .to_bytes();
        assert!(!proof.verify(other_id, &public, &nonce));
        assert!(!proof.verify(id, &public, &other_nonce));
        assert!(!proof.verify(id, &other_key, &nonce));
        let later = LaneProof::parse(&format!("1.4.{VECTOR_SIGNATURE}")).unwrap();
        assert!(!later.verify(id, &public, &nonce));
        // The identity point as the key and as R, with s = 0, satisfies Ed25519's equation for
        // every message: only a strict verification refuses a small-order key.
        let mut weak = [0u8; 32];
        weak[0] = 1;
        let mut forged = [0u8; 64];
        forged[0] = 1;
        let forged = LaneProof {
            generation: 3,
            signature: forged,
        };
        assert!(!forged.verify(id, &weak, &nonce));
    }

    /// The seat's own claim, the one header an observer of the seat has, is no lane proof:
    /// its text does not parse as one, and its signature over the claim's domain does not verify
    /// as one either.
    #[test]
    fn a_relay_claim_is_no_lane_proof() {
        let (id, nonce, _) = vector();
        let mut signer = crate::relay_claim::RelaySigner::new().unwrap();
        let claim = signer.next(id).unwrap();
        assert!(LaneProof::parse(&claim.text()).is_none());
        let parts: Vec<_> = claim.text().split('.').map(str::to_owned).collect();
        let public: [u8; 32] = unhex(&parts[1]).unwrap();
        let borrowed = LaneProof::parse(&format!("1.{}.{}", parts[2], parts[3])).unwrap();
        assert!(!borrowed.verify(id, &public, &nonce));
    }

    #[test]
    fn a_proof_of_any_other_form_does_not_parse() {
        let good = format!("1.3.{VECTOR_SIGNATURE}");
        let cases = [
            format!("2.3.{VECTOR_SIGNATURE}"),
            format!("1.03.{VECTOR_SIGNATURE}"),
            format!("1.0.{VECTOR_SIGNATURE}"),
            format!("1.18446744073709551616.{VECTOR_SIGNATURE}"),
            format!("1.+3.{VECTOR_SIGNATURE}"),
            format!("1.3.{}", VECTOR_SIGNATURE.to_ascii_uppercase()),
            format!("1.3.{}", &VECTOR_SIGNATURE[2..]),
            format!("{good}.extra"),
            "1.3".to_owned(),
            format!(" {good}"),
            format!("1.3.{VECTOR_SIGNATURE}00"),
        ];
        for case in cases {
            assert!(LaneProof::parse(&case).is_none(), "{case}");
        }
        let longest = format!("1.{}.{VECTOR_SIGNATURE}", u64::MAX);
        assert_eq!(longest.len(), PROOF_TEXT_MAX);
        assert!(LaneProof::parse(&longest).is_some());
    }

    /// The forms the page and the host read, byte for byte (§10.2), and each read back as itself.
    #[test]
    fn each_text_message_has_one_spelling_and_reads_back() {
        let nonce = Nonce::parse(VECTOR_NONCE).unwrap();
        let offer = RelayText::LaneOffer {
            nonce: nonce.clone(),
            max: 1148,
            quic: None,
        };
        assert_eq!(
            offer.text(),
            format!(
                r#"{{"v":1,"t":"lane-offer","nonce":"{VECTOR_NONCE}","carrier":"wt","max":1148}}"#
            )
        );
        let token = AttachToken::parse(VECTOR_NONCE).unwrap();
        let quic_offer = |cert_sha256| RelayText::LaneOffer {
            nonce: nonce.clone(),
            max: 1148,
            quic: Some(HostCarrierOffer {
                url: "https://relay.example:4433/h".to_owned(),
                token: token.clone(),
                cert_sha256,
            }),
        };
        assert_eq!(
            quic_offer(None).text(),
            format!(
                r#"{{"v":1,"t":"lane-offer","nonce":"{VECTOR_NONCE}","carrier":"wt","max":1148,"url":"https://relay.example:4433/h","token":"{VECTOR_NONCE}"}}"#
            )
        );
        let rig_offer = quic_offer(Some([0xcd; 32])).text();
        assert!(rig_offer.len() <= MAX_TEXT, "{}", rig_offer.len());
        assert!(rig_offer.ends_with(&format!(
            r#","token":"{VECTOR_NONCE}","cert_sha256":"{}"}}"#,
            "cd".repeat(32)
        )));
        let carrier = |cert_sha256| {
            RelayText::Carrier(CarrierOffer {
                url: "https://relay.example:4433/l".to_owned(),
                token: token.clone(),
                max: 1148,
                cert_sha256,
            })
        };
        assert_eq!(
            carrier(None).text(),
            format!(
                r#"{{"v":1,"t":"carrier","carrier":"wt","url":"https://relay.example:4433/l","token":"{VECTOR_NONCE}","max":1148}}"#
            )
        );
        let rig = carrier(Some([0xab; 32])).text();
        assert!(rig.ends_with(&format!(
            r#","max":1148,"cert_sha256":"{}"}}"#,
            "ab".repeat(32)
        )));
        assert_eq!(RelayText::CarrierAsk.text(), r#"{"v":1,"t":"carrier?"}"#);
        assert_eq!(RelayText::NoCarrier.text(), r#"{"v":1,"t":"no-carrier"}"#);
        assert_eq!(RelayText::ProbeAsk.text(), r#"{"v":1,"t":"probe?"}"#);
        assert_eq!(RelayText::NoProbe.text(), r#"{"v":1,"t":"no-probe"}"#);
        let probe = RelayText::Probe {
            addr: "relay.example:4433".to_owned(),
            token: token.clone(),
        };
        assert_eq!(
            probe.text(),
            format!(
                r#"{{"v":1,"t":"probe","addr":"relay.example:4433","token":"{VECTOR_NONCE}"}}"#
            )
        );

        for message in [
            offer,
            quic_offer(None),
            quic_offer(Some([0xcd; 32])),
            carrier(None),
            carrier(Some([0xab; 32])),
            probe,
        ] {
            assert_eq!(
                RelayText::parse(&message.text()).unwrap().text(),
                message.text()
            );
        }
        assert!(matches!(
            RelayText::parse(r#"{"v":1,"t":"carrier?"}"#),
            Some(RelayText::CarrierAsk)
        ));
        assert!(matches!(
            RelayText::parse(r#"{"v":1,"t":"no-carrier"}"#),
            Some(RelayText::NoCarrier)
        ));
        assert!(matches!(
            RelayText::parse(r#"{"v":1,"t":"probe?"}"#),
            Some(RelayText::ProbeAsk)
        ));
        assert!(matches!(
            RelayText::parse(r#"{"v":1,"t":"no-probe"}"#),
            Some(RelayText::NoProbe)
        ));
        let stun_v4 = RelayText::NoProbeWithStun {
            stun: "198.51.100.10:443".to_owned(),
        };
        assert_eq!(
            stun_v4.text(),
            r#"{"v":1,"t":"no-probe","stun":"198.51.100.10:443"}"#
        );
        assert!(matches!(
            RelayText::parse(&stun_v4.text()),
            Some(RelayText::NoProbeWithStun { ref stun }) if stun == "198.51.100.10:443"
        ));
        let stun_v6 = RelayText::NoProbeWithStun {
            stun: "[2001:db8::1]:443".to_owned(),
        };
        assert_eq!(
            RelayText::parse(&stun_v6.text()).unwrap().text(),
            stun_v6.text()
        );
        // Backwards compatibility: malformed optional `"stun"` degrades safely to `NoProbe`, and
        // an older host ignoring unknown fields on `"t":"no-probe"` reads the exact same message
        // as `NoProbe` with zero delay.
        for bad_stun in [
            r#"{"v":1,"t":"no-probe","stun":"198.51.100.10"}"#,
            r#"{"v":1,"t":"no-probe","stun":"198.51.100.10:0"}"#,
            r#"{"v":1,"t":"no-probe","stun":"stun:198.51.100.10:443"}"#,
            r#"{"v":1,"t":"no-probe","stun":443}"#,
        ] {
            assert!(
                matches!(RelayText::parse(bad_stun), Some(RelayText::NoProbe)),
                "malformed stun should degrade cleanly to NoProbe: {bad_stun}"
            );
        }
    }

    /// Every message its receiver must ignore (§10.2), and the fields it must not mind.
    #[test]
    fn a_text_message_out_of_form_is_ignored_and_unknown_fields_are_not() {
        let offer = |rest: &str| {
            format!(r#"{{"v":1,"t":"lane-offer","nonce":"{VECTOR_NONCE}","carrier":"wt"{rest}}}"#)
        };
        let ignored = [
            offer(r#","max":1148,"max":1148"#),
            offer(r#","max":"1148""#),
            offer(r#","max":1148.0"#),
            offer(r#","max":65536"#),
            offer(r#","max":-1"#),
            offer(""),
            r#"{"v":2,"t":"carrier?"}"#.to_owned(),
            r#"{"v":"1","t":"carrier?"}"#.to_owned(),
            r#"{"v":1.0,"t":"carrier?"}"#.to_owned(),
            r#"{"t":"carrier?"}"#.to_owned(),
            r#"{"v":1,"t":"carrier?","t":"carrier?"}"#.to_owned(),
            r#"{"v":1,"t":"lane-gone"}"#.to_owned(),
            r#"{"v":1,"t":"CARRIER?"}"#.to_owned(),
            r#"[{"v":1,"t":"carrier?"}]"#.to_owned(),
            r#"{"v":1,"t":"carrier?"} x"#.to_owned(),
            r#"{"v":1,"t":"carrier?""#.to_owned(),
            format!(
                r#"{{"v":1,"t":"lane-offer","nonce":"{}","carrier":"wt","max":1148}}"#,
                &VECTOR_NONCE[1..]
            ),
            format!(
                r#"{{"v":1,"t":"lane-offer","nonce":"{VECTOR_NONCE}A","carrier":"wt","max":1148}}"#
            ),
            format!(
                r#"{{"v":1,"t":"lane-offer","nonce":"{}B","carrier":"wt","max":1148}}"#,
                &VECTOR_NONCE[..42]
            ),
            format!(
                r#"{{"v":1,"t":"lane-offer","nonce":"{VECTOR_NONCE}","carrier":"udp","max":1148}}"#
            ),
            format!(
                r#"{{"v":1,"t":"carrier","carrier":"wt","url":"http://relay.example/l","token":"{VECTOR_NONCE}","max":1148}}"#
            ),
            format!(
                r#"{{"v":1,"t":"carrier","carrier":"wt","url":"https://relay.example/l","token":"{VECTOR_NONCE}","max":1148,"cert_sha256":"{}"}}"#,
                "AB".repeat(32)
            ),
            format!(
                r#"{{"v":1,"t":"carrier?","pad":"{}"}}"#,
                "x".repeat(MAX_TEXT)
            ),
            // Role separation and malformed host QUIC fields on lane-offer.
            offer(&format!(
                r#","max":1148,"url":"https://relay.example:4433/l","token":"{VECTOR_NONCE}""#
            )),
            offer(&format!(
                r#","max":1148,"url":"http://relay.example:4433/h","token":"{VECTOR_NONCE}""#
            )),
            offer(&format!(
                r#","max":1148,"url":"https:///h","token":"{VECTOR_NONCE}""#
            )),
            offer(&format!(
                r#","max":1148,"url":"https://relay.example:4433/x/h","token":"{VECTOR_NONCE}""#
            )),
            offer(&format!(
                r#","max":1148,"url":"https://relay.example:4433/h?a=1","token":"{VECTOR_NONCE}""#
            )),
            offer(r#","max":1148,"url":"https://relay.example:4433/h""#),
            offer(&format!(r#","max":1148,"token":"{VECTOR_NONCE}""#)),
            offer(&format!(
                r#","max":1148,"cert_sha256":"{}""#,
                "ab".repeat(32)
            )),
            offer(&format!(
                r#","max":1148,"url":"https://relay.example:4433/h","token":"{VECTOR_NONCE}","cert_sha256":"{}""#,
                "AB".repeat(32)
            )),
            // Malformed reflexive probe messages.
            format!(r#"{{"v":1,"t":"probe","addr":"relay.example","token":"{VECTOR_NONCE}"}}"#),
            format!(r#"{{"v":1,"t":"probe","addr":"relay.example:0","token":"{VECTOR_NONCE}"}}"#),
            format!(
                r#"{{"v":1,"t":"probe","addr":"https://relay.example:4433","token":"{VECTOR_NONCE}"}}"#
            ),
            r#"{"v":1,"t":"probe","addr":"relay.example:4433"}"#.to_owned(),
        ];
        for text in &ignored {
            assert!(RelayText::parse(text).is_none(), "{text}");
        }
        let extra = offer(r#","max":1148,"later":{"nested":[1,{"a":null}]},"flag":true"#);
        assert!(matches!(
            RelayText::parse(&extra),
            Some(RelayText::LaneOffer {
                max: 1148,
                quic: None,
                ..
            })
        ));
        let extra_quic = offer(&format!(
            r#","max":1148,"url":"https://[2001:db8::1]:4433/h","token":"{VECTOR_NONCE}","later":true"#
        ));
        assert!(matches!(
            RelayText::parse(&extra_quic),
            Some(RelayText::LaneOffer {
                max: 1148,
                quic: Some(HostCarrierOffer {
                    url,
                    cert_sha256: None,
                    ..
                }),
                ..
            }) if url == "https://[2001:db8::1]:4433/h"
        ));
        let at_limit = format!(
            r#"{{"v":1,"t":"carrier?","pad":"{}"}}"#,
            "x".repeat(MAX_TEXT - 31)
        );
        assert_eq!(at_limit.len(), MAX_TEXT);
        assert!(matches!(
            RelayText::parse(&at_limit),
            Some(RelayText::CarrierAsk)
        ));
    }

    #[test]
    fn a_token_reads_back_to_the_same_token() {
        let token = AttachToken::random().unwrap();
        let again = AttachToken::parse(&token.text()).unwrap();
        assert_eq!(token.text(), again.text());
        assert_ne!(token.text(), AttachToken::random().unwrap().text());
        assert_eq!(token.text().len(), 43);
    }
}
