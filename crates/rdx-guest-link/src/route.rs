//! The direct route's handout and route ticket, which the protected relay, the direct machine,
//! the host and the page share (`docs/superpowers/specs/2026-11-23-guest-route-handout-design.md`
//! §3, §5 and §12).
//!
//! The protected relay mints a handout: the direct machine's [`Authority`] and two
//! [`RouteTicket`]s, one for each side, signed with its [`HandoutKey`]. The direct machine checks
//! a ticket against its [`AcceptedKeys`] with [`RouteTicket::check`] before it seats anyone.
//! Nothing here admits anyone: the direct machine is a splice that copies bytes, and the host's
//! `judge` admits the guest. The used set (check 6) and the clock that never goes backward are
//! the splice's, under its own lock.
//!
//! Built in every configuration of this crate: the host and the page's tests read the forms
//! without a key.

use std::{
    fmt::{self, Write as _},
    net::{Ipv4Addr, Ipv6Addr},
    ops::Range,
    time::Duration,
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use rdx_guest::LinkId;
use zeroize::Zeroizing;

use crate::{lane::Fields, relay_claim::unhex};

/// A route ticket's first 16 bytes: a prefix no relay claim, lane proof, usage ticket, web grant
/// or web seat begins with, so a signature over one is never a signature over another.
pub const MAGIC: [u8; 16] = *b"RDX-ROUTE-TKT/1\0";
/// A ticket's length in bytes.
pub const TICKET_LEN: usize = 185;
/// A ticket's text: [`TICKET_LEN`] bytes in base64url without padding.
pub const TICKET_TEXT_LEN: usize = 247;
/// How long a ticket is good from its `issued`, on the minting relay's clock.
pub const TICKET_LIFE: Duration = Duration::from_secs(30);
/// How far the two machines' clocks may differ.
pub const CLOCK_SKEW: Duration = Duration::from_secs(5);
/// The most (handout id, side) pairs the direct machine's used set holds; when it is full, new
/// tickets are refused as busy and nothing is evicted early. The bound it never needs to pass: at
/// most [`HANDOUTS_PER_LINK`] handouts per link per [`HANDOUT_WINDOW`], two tickets each, at most
/// 512 links counted at once at the minting relay (its count map, in `splice::handout`, is
/// bounded at the splice's `MAX_SLOTS`), and a pair is kept only for [`TICKET_LIFE`] +
/// [`CLOCK_SKEW`] (35 s), shorter than the window: so at most 2 × 6 × 512 = 6144 < 8192 entries
/// are ever needed.
pub const USED_TICKETS: usize = 8192;
/// The most handout public keys a direct machine accepts at once: the old and the new during a
/// rotation.
pub const MAX_ACCEPTED_KEYS: usize = 2;
/// The longest authority, in bytes.
pub const MAX_AUTHORITY: usize = 255;
/// The most handouts one link is minted per [`HANDOUT_WINDOW`].
pub const HANDOUTS_PER_LINK: usize = 6;
pub const HANDOUT_WINDOW: Duration = Duration::from_secs(60);
/// How long a handout ask waits for a host seat of its link to sit down.
pub const HANDOUT_WAIT: Duration = Duration::from_secs(5);
/// The most handout asks that wait at once in one relay (and one per link).
pub const HANDOUT_WAITERS: usize = 64;
/// How long a direct machine waits for a guest seat's first message, its ticket.
pub const TICKET_TIME: Duration = Duration::from_secs(10);
/// How long a direct guest seat waits for a host seat of its handout.
pub const NO_HOST_WAIT: Duration = Duration::from_secs(5);
/// How long a direct host seat waits for its guest.
pub const UNPAIRED_HOST_WAIT: Duration = Duration::from_secs(45);
/// A direct guest seat's close: its ticket was refused, or it belongs to another handout's slot.
pub const ROUTE_CLOSE_TICKET: u16 = 4001;
/// A direct guest seat's close: no host of its handout came in time, or it left.
pub const ROUTE_CLOSE_NO_HOST: u16 = 4004;
/// A direct guest seat's close: the used set or the slots are full.
pub const ROUTE_CLOSE_BUSY: u16 = 4029;
/// A route-capable host seat carries exactly one, of value `1`; so does a handout ask.
pub const ROUTE_HEADER: &str = "x-rdx-route";
/// A direct host seat's route ticket, in its text form.
pub const ROUTE_TICKET_HEADER: &str = "x-rdx-route-ticket";
/// The handout ask's `side` in the query: `POST /g/<id>?side=handout`.
pub const HANDOUT_SIDE: &str = "handout";

/// The `t` of a handout, in the host's message and in the page's answer alike.
pub(crate) const HANDOUT_KIND: &str = "handout";
const NO_HANDOUT_KIND: &str = "no-handout";

/// §3.1's layout.
const SIDE_AT: usize = 16;
const SIGNER_AT: Range<usize> = 17..49;
const LINK_AT: Range<usize> = 49..65;
const HANDOUT_AT: Range<usize> = 65..81;
const CLAIM_AT: Range<usize> = 81..113;
const ISSUED_AT: Range<usize> = 113..121;
/// The signed bytes: everything before the signature.
const BODY: usize = 121;

/// [`CLOCK_SKEW`] and [`TICKET_LIFE`] in a ticket's unit; both are whole milliseconds.
const SKEW_MS: u64 = CLOCK_SKEW.as_millis() as u64;
const LIFE_AND_SKEW_MS: u64 = TICKET_LIFE.as_millis() as u64 + SKEW_MS;

/// Domain-separated 32-byte route-ticket claim for Web Connect direct-machine handouts, binding
/// the host's direct seat ticket to the exact `(holder, host)` pair verified from its signed
/// `x-rdx-web-seat` ticket.
pub fn web_route_claim(holder: [u8; 16], host: [u8; 16]) -> [u8; 32] {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(b"rdx-web-route/1\0");
    ctx.update(&holder);
    ctx.update(&host);
    let digest = ctx.finish();
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    out
}

/// The route a guest session's pipe ran on: the word the host's `guest_session` line prints
/// (§8.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelayRoute {
    Proxied,
    Unproxied,
}

impl RelayRoute {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Proxied => "proxied",
            Self::Unproxied => "unproxied",
        }
    }
}

/// Which seat a ticket is for. The side byte is signed, so the guest's ticket never seats a host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteSide {
    Host,
    Guest,
}

impl RouteSide {
    fn byte(self) -> u8 {
        match self {
            Self::Host => 0x01,
            Self::Guest => 0x02,
        }
    }

    fn from_byte(byte: u8) -> Option<Self> {
        [Self::Host, Self::Guest]
            .into_iter()
            .find(|side| side.byte() == byte)
    }
}

/// One route ticket's 185 bytes: magic, side, signer, link id, handout id, claim key, issued
/// (milliseconds, big-endian) and the signer's Ed25519 signature over all before it. Reading one
/// checks its form only; [`Self::check`] judges it. Boxed, so the messages that carry one stay
/// small beside the ones that do not.
#[derive(Clone, PartialEq, Eq)]
pub struct RouteTicket(Box<[u8; TICKET_LEN]>);

/// Why the direct machine refuses a ticket (§3.2 checks 1 to 5, in their order). Every refusal
/// is the same to the seat; these are for the log and the tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TicketRefusal {
    /// For the other side than the seat being taken.
    OtherSide,
    /// Signed by a key this machine does not accept.
    Unaccepted,
    /// Its signature does not verify strictly under its signer.
    Forged,
    /// For another link than the path's.
    OtherLink,
    /// A host's ticket without the seat's claim key, or with another; or a guest's seat that
    /// was handed a claim.
    OtherClaim,
    /// Issued further ahead of this machine's clock than the skew.
    TooFarAhead,
    /// Past its life and the skew.
    Expired,
    /// Issued before this machine's start and the skew: it may have been used before a restart.
    BeforeStart,
    /// A time no arithmetic of the check can hold.
    OutOfRange,
}

/// A ticket that passed checks 1 to 5: what the used set (check 6) keeps, and until when.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Checked {
    handout: [u8; 16],
    side: RouteSide,
    expires_ms: u64,
}

impl Checked {
    pub fn handout(&self) -> [u8; 16] {
        self.handout
    }

    pub fn side(&self) -> RouteSide {
        self.side
    }

    /// `issued + TICKET_LIFE + CLOCK_SKEW`: from then on check 5 refuses the ticket, so the used
    /// set may let its pair go.
    pub fn expires_ms(&self) -> u64 {
        self.expires_ms
    }
}

impl RouteTicket {
    /// Exactly [`TICKET_TEXT_LEN`] base64url characters without padding, decoded strictly (a
    /// final character with bits past the last byte is refused), of a ticket's form.
    pub fn parse(text: &str) -> Option<Self> {
        if text.len() != TICKET_TEXT_LEN {
            return None;
        }
        Self::from_bytes(&URL_SAFE_NO_PAD.decode(text).ok()?)
    }

    /// Exactly [`TICKET_LEN`] bytes, the magic and a known side.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let bytes: [u8; TICKET_LEN] = bytes.try_into().ok()?;
        if bytes[..MAGIC.len()] != MAGIC {
            return None;
        }
        RouteSide::from_byte(bytes[SIDE_AT])?;
        Some(Self(Box::new(bytes)))
    }

    pub fn text(&self) -> String {
        URL_SAFE_NO_PAD.encode(*self.0)
    }

    pub fn bytes(&self) -> [u8; TICKET_LEN] {
        *self.0
    }

    pub fn side(&self) -> RouteSide {
        RouteSide::from_byte(self.0[SIDE_AT]).expect("a ticket is read or minted with a known side")
    }

    pub fn signer(&self) -> [u8; 32] {
        self.field(SIGNER_AT)
    }

    pub fn link(&self) -> LinkId {
        LinkId::from_bytes(self.field(LINK_AT))
    }

    pub fn handout(&self) -> [u8; 16] {
        self.field(HANDOUT_AT)
    }

    pub fn claim(&self) -> [u8; 32] {
        self.field(CLAIM_AT)
    }

    pub fn issued_ms(&self) -> u64 {
        u64::from_be_bytes(self.field(ISSUED_AT))
    }

    /// §3.2's checks 1 to 5, in order, for a seat of `side` on link `link`, by this machine's
    /// `now_ms` and its `started_ms`: the first that fails is the answer. `claim` is the public
    /// key of the host seat's `x-rdx-relay-claim`, already verified for `link`, and `None` for a
    /// guest seat. Nothing is kept: the caller's used set refuses a second use.
    pub fn check(
        &self,
        side: RouteSide,
        link: LinkId,
        claim: Option<[u8; 32]>,
        accepted: &AcceptedKeys,
        now_ms: u64,
        started_ms: u64,
    ) -> Result<Checked, TicketRefusal> {
        if self.side() != side {
            return Err(TicketRefusal::OtherSide);
        }
        self.signed_by(accepted)?;
        if self.link() != link {
            return Err(TicketRefusal::OtherLink);
        }
        if !self.binds(side, claim) {
            return Err(TicketRefusal::OtherClaim);
        }
        let expires_ms = self.in_time(now_ms, started_ms)?;
        Ok(Checked {
            handout: self.handout(),
            side,
            expires_ms,
        })
    }

    fn field<const N: usize>(&self, at: Range<usize>) -> [u8; N] {
        self.0[at].try_into().expect("a field of the layout")
    }

    /// Check 2: the signer is accepted, compared by its bytes, and its signature verifies
    /// strictly, so no small-order key or second encoding of a signature passes.
    fn signed_by(&self, accepted: &AcceptedKeys) -> Result<(), TicketRefusal> {
        let signer = self.signer();
        let key = accepted
            .0
            .iter()
            .find(|key| *key.as_bytes() == signer)
            .ok_or(TicketRefusal::Unaccepted)?;
        let signature = Signature::from_bytes(&self.field(BODY..TICKET_LEN));
        key.verify_strict(&self.0[..BODY], &signature)
            .map_err(|_| TicketRefusal::Forged)
    }

    /// Check 4: a host's seat must carry the claim key the minting relay pinned; a guest's seat
    /// has none to compare.
    fn binds(&self, side: RouteSide, claim: Option<[u8; 32]>) -> bool {
        match (side, claim) {
            (RouteSide::Host, Some(claim)) => claim == self.claim(),
            (RouteSide::Guest, None) => true,
            _ => false,
        }
    }

    /// Check 5, with every sum and difference checked so a time near either end of `u64`
    /// refuses instead of wrapping: the ticket's expiry when it is in time.
    fn in_time(&self, now_ms: u64, started_ms: u64) -> Result<u64, TicketRefusal> {
        let issued = self.issued_ms();
        let earliest = issued
            .checked_sub(SKEW_MS)
            .ok_or(TicketRefusal::OutOfRange)?;
        if now_ms < earliest {
            return Err(TicketRefusal::TooFarAhead);
        }
        let expires = issued
            .checked_add(LIFE_AND_SKEW_MS)
            .ok_or(TicketRefusal::OutOfRange)?;
        if now_ms >= expires {
            return Err(TicketRefusal::Expired);
        }
        let first_issue = started_ms
            .checked_add(SKEW_MS)
            .ok_or(TicketRefusal::OutOfRange)?;
        if issued <= first_issue {
            return Err(TicketRefusal::BeforeStart);
        }
        Ok(expires)
    }
}

impl fmt::Debug for RouteTicket {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("RouteTicket")
            .field("side", &self.side())
            .finish_non_exhaustive()
    }
}

/// The protected relay's handout key: the seed held in memory that is wiped when dropped, never
/// shown. Reading the seed file is the relay's (§4).
pub struct HandoutKey(Zeroizing<[u8; 32]>);

/// One handout's two tickets. They differ only in the side byte and so in the signature.
#[derive(Debug, Clone)]
pub struct Handout {
    pub host: RouteTicket,
    pub guest: RouteTicket,
}

impl HandoutKey {
    pub fn from_seed(seed: [u8; 32]) -> Self {
        Self(Zeroizing::new(seed))
    }

    /// The public half, which the direct machine accepts with `--route-accept`.
    pub fn public(&self) -> [u8; 32] {
        self.signing().verifying_key().to_bytes()
    }

    /// Handout `handout` of link `link` for the host seat whose pinned claim key is `claim`,
    /// minted at `issued_ms` on this machine's wall clock.
    pub fn mint(
        &self,
        link: LinkId,
        handout: [u8; 16],
        claim: [u8; 32],
        issued_ms: u64,
    ) -> Handout {
        let key = self.signing();
        let mut body = [0u8; BODY];
        body[..MAGIC.len()].copy_from_slice(&MAGIC);
        body[SIGNER_AT].copy_from_slice(key.verifying_key().as_bytes());
        body[LINK_AT].copy_from_slice(&link.as_bytes());
        body[HANDOUT_AT].copy_from_slice(&handout);
        body[CLAIM_AT].copy_from_slice(&claim);
        body[ISSUED_AT].copy_from_slice(&issued_ms.to_be_bytes());
        let mut ticket = |side: RouteSide| {
            body[SIDE_AT] = side.byte();
            let mut bytes = [0u8; TICKET_LEN];
            bytes[..BODY].copy_from_slice(&body);
            bytes[BODY..].copy_from_slice(&key.sign(&body).to_bytes());
            RouteTicket(Box::new(bytes))
        };
        let host = ticket(RouteSide::Host);
        Handout {
            host,
            guest: ticket(RouteSide::Guest),
        }
    }

    /// A signing key made for one use and wiped when dropped (`ed25519-dalek`'s `zeroize`).
    fn signing(&self) -> SigningKey {
        SigningKey::from_bytes(&self.0)
    }
}

impl fmt::Debug for HandoutKey {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("HandoutKey(..)")
    }
}

/// The handout public keys a direct machine accepts (`--route-accept`): one or two distinct,
/// canonically encoded points of large order.
#[derive(Debug, Clone)]
pub struct AcceptedKeys(Vec<VerifyingKey>);

/// Why a `--route-accept` value is refused. A direct machine refuses to start on any.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcceptError {
    NoKey,
    /// More than [`MAX_ACCEPTED_KEYS`].
    TooMany,
    /// Not exactly 64 lowercase hex digits.
    Unreadable,
    /// Not a point of the curve.
    NotAPoint,
    /// A point spelled other than its one canonical encoding.
    NotCanonical,
    /// A point of small order, under which a signature can verify for almost any message.
    Weak,
    /// The same key twice.
    Duplicate,
}

impl AcceptedKeys {
    pub fn parse(keys: &[&str]) -> Result<Self, AcceptError> {
        if keys.is_empty() {
            return Err(AcceptError::NoKey);
        }
        if keys.len() > MAX_ACCEPTED_KEYS {
            return Err(AcceptError::TooMany);
        }
        let mut accepted: Vec<VerifyingKey> = Vec::with_capacity(keys.len());
        for text in keys {
            let key = accepted_key(text)?;
            if accepted.contains(&key) {
                return Err(AcceptError::Duplicate);
            }
            accepted.push(key);
        }
        Ok(Self(accepted))
    }
}

fn accepted_key(text: &str) -> Result<VerifyingKey, AcceptError> {
    let bytes: [u8; 32] = unhex(text).ok_or(AcceptError::Unreadable)?;
    let key = VerifyingKey::from_bytes(&bytes).map_err(|_| AcceptError::NotAPoint)?;
    if key.is_weak() {
        return Err(AcceptError::Weak);
    }
    // A signer is matched by its bytes, so the one key must have one spelling.
    if key.to_edwards().compress().to_bytes() != bytes {
        return Err(AcceptError::NotCanonical);
    }
    Ok(key)
}

/// The direct machine's `host[:port]` (§5.1), only as a browser's URL parser gives it back
/// from `wss://<authority>/`: so the page's own check of it, and every end's URL built from
/// it, read the one machine the relay named.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Authority(String);

/// The port a browser drops from a `wss` URL.
const DEFAULT_PORT: u16 = 443;
const MAX_LABEL: usize = 63;
/// WHATWG compresses only a run of at least two zero pieces.
const MIN_ZERO_RUN: usize = 2;

impl Authority {
    /// `host[:port]` of at most [`MAX_AUTHORITY`] bytes, where host is an IPv4 address, a
    /// bracketed IPv6 address or a DNS name of lowercase LDH labels, each spelled exactly as
    /// WHATWG serializes it, and port is 1 to 65535 in decimal without a leading zero, never 443.
    pub fn parse(text: &str) -> Option<Self> {
        if text.is_empty() || text.len() > MAX_AUTHORITY {
            return None;
        }
        let (host, port) = split_port(text)?;
        if port.is_some_and(|port| !is_port(port)) {
            return None;
        }
        let is_host = match host.strip_prefix('[') {
            Some(inner) => is_ipv6(inner.strip_suffix(']')?),
            None if ends_in_number(host) => is_ipv4(host),
            None => is_dns_name(host),
        };
        is_host.then(|| Self(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The host and, after a colon, the port text.
fn split_port(text: &str) -> Option<(&str, Option<&str>)> {
    if text.starts_with('[') {
        let (host, rest) = text.split_at(text.find(']')? + 1);
        return match rest {
            "" => Some((host, None)),
            _ => Some((host, Some(rest.strip_prefix(':')?))),
        };
    }
    Some(match text.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (text, None),
    })
}

fn is_port(text: &str) -> bool {
    !text.starts_with('0')
        && text.bytes().all(|byte| byte.is_ascii_digit())
        && text.parse::<u16>().is_ok_and(|port| port != DEFAULT_PORT)
}

/// WHATWG reads a host whose last label is a number (decimal, or `0x` and hex digits) as IPv4.
fn ends_in_number(host: &str) -> bool {
    let last = host.rsplit('.').next().unwrap_or(host);
    let is_decimal = !last.is_empty() && last.bytes().all(|byte| byte.is_ascii_digit());
    let is_hex = ["0x", "0X"].iter().any(|prefix| {
        last.strip_prefix(prefix)
            .is_some_and(|digits| digits.bytes().all(|byte| byte.is_ascii_hexdigit()))
    });
    is_decimal || is_hex
}

/// A dotted quad as WHATWG serializes it, which Rust's parser and display agree on: four decimal
/// octets without leading zeros.
fn is_ipv4(host: &str) -> bool {
    host.parse::<Ipv4Addr>()
        .is_ok_and(|address| address.to_string() == host)
}

fn is_ipv6(inner: &str) -> bool {
    inner
        .parse::<Ipv6Addr>()
        .is_ok_and(|address| whatwg_ipv6(address) == inner)
}

/// WHATWG's IPv6 serializer: lowercase hex without leading zeros, the first longest run of two
/// or more zero pieces compressed, and never a dotted IPv4 tail (where Rust's display writes one
/// for an IPv4-mapped address).
fn whatwg_ipv6(address: Ipv6Addr) -> String {
    let pieces = address.segments();
    let compressed = first_longest_zero_run(&pieces);
    let mut out = String::new();
    let mut index = 0;
    while index < pieces.len() {
        if let Some((start, length)) = compressed.filter(|(start, _)| *start == index) {
            out.push_str(if start == 0 { "::" } else { ":" });
            index += length;
            continue;
        }
        write!(out, "{:x}", pieces[index]).expect("a String takes any text");
        if index + 1 < pieces.len() {
            out.push(':');
        }
        index += 1;
    }
    out
}

/// The start and length of the first longest run of at least [`MIN_ZERO_RUN`] zero pieces.
fn first_longest_zero_run(pieces: &[u16]) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize)> = None;
    let mut index = 0;
    while index < pieces.len() {
        let length = pieces[index..]
            .iter()
            .take_while(|piece| **piece == 0)
            .count();
        if length >= MIN_ZERO_RUN && best.is_none_or(|(_, longest)| length > longest) {
            best = Some((index, length));
        }
        index += length.max(1);
    }
    best
}

/// Lowercase LDH labels of 1 to 63 bytes, none beginning or ending with `-`, none an IDNA
/// A-label (`xn--`, which a browser would check and might respell), with no empty label.
fn is_dns_name(host: &str) -> bool {
    host.split('.').all(|label| {
        (1..=MAX_LABEL).contains(&label.len())
            && label
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
            && !label.starts_with('-')
            && !label.ends_with('-')
            && !label.starts_with("xn--")
    })
}

/// The protected relay's answer to a handout ask (§5.3), under the lane spec's §10.2 rules.
#[derive(Debug)]
pub enum HandoutAnswer {
    /// The direct machine to dial and the guest's ticket. Its side is not judged here: the page
    /// takes only a guest's ticket.
    Handout {
        authority: Authority,
        ticket: RouteTicket,
    },
    NoHandout,
}

impl HandoutAnswer {
    /// The answer `text` holds, or `None` for one the page counts as no handout.
    pub fn parse(text: &str) -> Option<Self> {
        let fields = Fields::read(text)?;
        match fields.kind()? {
            HANDOUT_KIND => {
                let (authority, ticket) = read_handout(&fields)?;
                Some(Self::Handout { authority, ticket })
            }
            NO_HANDOUT_KIND => Some(Self::NoHandout),
            _ => None,
        }
    }

    /// The answer's one spelling.
    pub fn text(&self) -> String {
        match self {
            Self::Handout { authority, ticket } => handout_text(authority, ticket),
            Self::NoHandout => format!(r#"{{"v":1,"t":"{NO_HANDOUT_KIND}"}}"#),
        }
    }
}

/// A handout's two fields, each of its form, in the host's message or the page's answer.
pub(crate) fn read_handout(fields: &Fields) -> Option<(Authority, RouteTicket)> {
    let authority = Authority::parse(fields.get("authority")?.as_str()?)?;
    let ticket = RouteTicket::parse(fields.get("ticket")?.as_str()?)?;
    Some((authority, ticket))
}

/// A handout's one spelling (§5.3 and §5.4). Neither field needs escaping: an authority is
/// LDH, digits, dots, colons and brackets, and a ticket base64url.
pub(crate) fn handout_text(authority: &Authority, ticket: &RouteTicket) -> String {
    format!(
        r#"{{"v":1,"t":"{HANDOUT_KIND}","authority":"{}","ticket":"{}"}}"#,
        authority.as_str(),
        ticket.text()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lane::RelayText;
    use crate::relay_claim::hex;
    use ed25519_dalek::{SigningKey, Verifier};

    /// §3.3's vector: seed 0x30 to 0x4f, link id 0x70 to 0x7f, handout id 0x50 to 0x5f, the claim
    /// key of seed 0xa0 to 0xbf, issued at 1,800,000,000,000.
    const VECTOR_ID: &[u8] = b"OBYXE43UOV3HO6DZPJ5XY7L6P4";
    const ISSUED: u64 = 1_800_000_000_000;
    const SIGNER: &str = "8bb04e1c1b83dddf311f5bcddf7c50ede3c0802f47ec796e2a131cf41298d9f3";
    const CLAIM: &str = "4fd099ccd47d7893dfe9ec24414ecb0d9b5420232aad30d91c465be33cbe65c4";
    const HOST_SIGNATURE: &str = concat!(
        "75a441bf5b9e9632e4c8a1e55e0059eb266130357132d7bcc6de2c6bff9957fe",
        "3b67253f973044ec4140a09bc9d1afeffd254eaff12b7fa95ac202aa65ffc30f"
    );
    const GUEST_SIGNATURE: &str = concat!(
        "52a21a6b8965f3c6e6be4f696b923db3849ad3153e99c65a11ca685599734164",
        "9e78f079448506cdf3985f9fc8abd0a91d0846aa477476aceadd7dc577bbd108"
    );
    const HOST_TEXT: &str = concat!(
        "UkRYLVJPVVRFLVRLVC8xAAGLsE4cG4Pd3zEfW83ffFDt48CAL0fseW4qExz0EpjZ83BxcnN0dXZ3eHl6e3x9",
        "fn9QUVJTVFVWV1hZWltcXV5fT9CZzNR9eJPf6ewkQU7LDZtUICMqrTDZHEZb4zy-ZcQAAAGjGFxQAHWkQb9b",
        "npYy5Mih5V4AWesmYTA1cTLXvMbeLGv_mVf-O2clP5cwROxBQKCbydGv7_0lTq_xK3-pWsICqmX_ww8"
    );
    const GUEST_TEXT: &str = concat!(
        "UkRYLVJPVVRFLVRLVC8xAAKLsE4cG4Pd3zEfW83ffFDt48CAL0fseW4qExz0EpjZ83BxcnN0dXZ3eHl6e3x9",
        "fn9QUVJTVFVWV1hZWltcXV5fT9CZzNR9eJPf6ewkQU7LDZtUICMqrTDZHEZb4zy-ZcQAAAGjGFxQAFKiGmuJ",
        "ZfPG5r5PaWuSPbOEmtMVPpnGWhHKaFWZc0FknnjweUSFBs3zmF-fyKvQqR0IRqpHdHas6t19xXe70Qg"
    );

    fn run<const N: usize>(first: u8) -> [u8; N] {
        std::array::from_fn(|index| first + index as u8)
    }

    fn link() -> LinkId {
        LinkId::parse(VECTOR_ID).unwrap()
    }

    fn other_link() -> LinkId {
        LinkId::parse(b"AAAAAAAAAAAAAAAAAAAAAAAAAA").unwrap()
    }

    fn claim() -> [u8; 32] {
        SigningKey::from_bytes(&run(0xa0))
            .verifying_key()
            .to_bytes()
    }

    fn key() -> HandoutKey {
        HandoutKey::from_seed(run(0x30))
    }

    fn mint_at(issued_ms: u64) -> Handout {
        key().mint(link(), run(0x50), claim(), issued_ms)
    }

    fn accepted() -> AcceptedKeys {
        AcceptedKeys::parse(&[SIGNER]).unwrap()
    }

    /// The ticket with one byte changed, its signature left as it was.
    fn tampered(ticket: &RouteTicket, at: usize) -> RouteTicket {
        let mut bytes = ticket.bytes();
        bytes[at] ^= 1;
        RouteTicket::from_bytes(&bytes).unwrap()
    }

    /// The handout key signs §3.3's vector to the spec's bytes, computed apart from the spec's
    /// two implementations; each text reads back to the fields it was minted with.
    #[test]
    fn the_vector_mints_the_specs_tickets() {
        assert_eq!(hex(&key().public()), SIGNER);
        assert_eq!(hex(&claim()), CLAIM);
        let Handout { host, guest } = mint_at(ISSUED);
        assert_eq!(host.text(), HOST_TEXT);
        assert_eq!(guest.text(), GUEST_TEXT);
        assert_eq!(HOST_TEXT.len(), TICKET_TEXT_LEN);
        assert_eq!(hex(&host.bytes()[121..]), HOST_SIGNATURE);
        assert_eq!(hex(&guest.bytes()[121..]), GUEST_SIGNATURE);
        let differ: Vec<usize> = (0..121)
            .filter(|&at| host.bytes()[at] != guest.bytes()[at])
            .collect();
        assert_eq!(differ, [16]);

        for (text, side) in [(HOST_TEXT, RouteSide::Host), (GUEST_TEXT, RouteSide::Guest)] {
            let ticket = RouteTicket::parse(text).expect("the vector parses");
            assert_eq!(ticket.side(), side);
            assert_eq!(hex(&ticket.signer()), SIGNER);
            assert_eq!(ticket.link(), link());
            assert_eq!(ticket.handout(), run::<16>(0x50));
            assert_eq!(ticket.claim(), claim());
            assert_eq!(ticket.issued_ms(), ISSUED);
            assert_eq!(ticket.text(), text);
        }
    }

    /// Only the 247-character canonical text of 185 bytes with the magic and a known side reads
    /// as a ticket.
    #[test]
    fn a_ticket_of_any_other_form_does_not_parse() {
        assert!(RouteTicket::parse(HOST_TEXT).is_some());
        // The last character carries two bits past the 185th byte: '8' leaves them clear and
        // '9' sets one, which a lenient decoder reads as the same bytes.
        assert!(HOST_TEXT.ends_with('8'));
        let mut base = HOST_TEXT.to_owned();
        base.pop();
        let bytes = RouteTicket::parse(HOST_TEXT).unwrap().bytes();
        let with = |at: usize, byte: u8| {
            let mut changed = bytes;
            changed[at] = byte;
            URL_SAFE_NO_PAD.encode(changed)
        };
        let texts = [
            format!("{base}9"),
            base.clone(),
            format!("{HOST_TEXT}A"),
            format!("{HOST_TEXT}="),
            format!("{base}+"),
            HOST_TEXT.replacen('-', "+", 1),
            HOST_TEXT.replacen('_', "/", 1),
            format!(" {base}"),
            with(0, b'r'),
            with(15, b'1'),
            with(16, 0x00),
            with(16, 0x03),
            with(16, 0x81),
        ];
        for text in &texts {
            assert!(RouteTicket::parse(text).is_none(), "{text}");
        }
        assert!(RouteTicket::from_bytes(&bytes).is_some());
        assert!(RouteTicket::from_bytes(&bytes[..TICKET_LEN - 1]).is_none());
        assert!(RouteTicket::from_bytes(&[&bytes[..], &[0]].concat()).is_none());
    }

    #[test]
    fn a_ticket_that_passes_is_handed_on_with_its_handout_side_and_expiry() {
        let Handout { host, guest } = mint_at(ISSUED);
        let (now, started) = (ISSUED + 1_000, ISSUED - 10_000);
        let checked = host
            .check(
                RouteSide::Host,
                link(),
                Some(claim()),
                &accepted(),
                now,
                started,
            )
            .expect("the host's ticket passes");
        assert_eq!(checked.handout(), run::<16>(0x50));
        assert_eq!(checked.side(), RouteSide::Host);
        assert_eq!(checked.expires_ms(), ISSUED + 35_000);
        let checked = guest
            .check(RouteSide::Guest, link(), None, &accepted(), now, started)
            .expect("the guest's ticket passes");
        assert_eq!(checked.side(), RouteSide::Guest);
    }

    /// §3.2's checks 1 to 5: each refuses on its own, at its boundary, and where two fail the
    /// earlier one is told.
    #[test]
    fn each_check_refuses_alone_and_the_first_failure_is_told() {
        use RouteSide::{Guest, Host};
        use TicketRefusal::*;
        let Handout { host, guest } = mint_at(ISSUED);
        let stranger = HandoutKey::from_seed([0x22; 32]).mint(link(), run(0x50), claim(), ISSUED);
        let forged = tampered(&host, 121);
        let moved = tampered(&host, 65);
        let other_claim = SigningKey::from_bytes(&[0x11; 32])
            .verifying_key()
            .to_bytes();
        let accepted = accepted();
        let (now, started) = (ISSUED + 1_000, ISSUED - 10_000);
        let late = ISSUED + 99_000;
        let check = |ticket: &RouteTicket, side, link, claim, now, started| {
            ticket
                .check(side, link, claim, &accepted, now, started)
                .map(|_| ())
        };
        let cases = [
            (
                "guest's ticket for a host",
                check(&guest, Host, link(), Some(claim()), now, started),
                Err(OtherSide),
            ),
            (
                "host's ticket for a guest",
                check(&host, Guest, link(), None, now, started),
                Err(OtherSide),
            ),
            (
                "side before signer",
                check(&stranger.guest, Host, other_link(), None, late, started),
                Err(OtherSide),
            ),
            (
                "another key's ticket",
                check(&stranger.host, Host, link(), Some(claim()), now, started),
                Err(Unaccepted),
            ),
            (
                "signer before link",
                check(&stranger.host, Host, other_link(), None, late, started),
                Err(Unaccepted),
            ),
            (
                "a signature changed",
                check(&forged, Host, link(), Some(claim()), now, started),
                Err(Forged),
            ),
            (
                "a signed byte changed",
                check(&moved, Host, link(), Some(claim()), now, started),
                Err(Forged),
            ),
            (
                "signature before link",
                check(&forged, Host, other_link(), None, late, started),
                Err(Forged),
            ),
            (
                "another link",
                check(&host, Host, other_link(), Some(claim()), now, started),
                Err(OtherLink),
            ),
            (
                "link before claim",
                check(&host, Host, other_link(), None, late, started),
                Err(OtherLink),
            ),
            (
                "a host with no claim",
                check(&host, Host, link(), None, now, started),
                Err(OtherClaim),
            ),
            (
                "a host with another claim",
                check(&host, Host, link(), Some(other_claim), now, started),
                Err(OtherClaim),
            ),
            (
                "a guest with a claim",
                check(&guest, Guest, link(), Some(claim()), now, started),
                Err(OtherClaim),
            ),
            (
                "claim before time",
                check(&host, Host, link(), Some(other_claim), late, started),
                Err(OtherClaim),
            ),
            (
                "as far ahead as the skew",
                check(&host, Host, link(), Some(claim()), ISSUED - 5_000, started),
                Ok(()),
            ),
            (
                "further ahead",
                check(&host, Host, link(), Some(claim()), ISSUED - 5_001, started),
                Err(TooFarAhead),
            ),
            (
                "its last millisecond",
                check(&host, Host, link(), Some(claim()), ISSUED + 34_999, started),
                Ok(()),
            ),
            (
                "its end",
                check(&host, Host, link(), Some(claim()), ISSUED + 35_000, started),
                Err(Expired),
            ),
            (
                "expired before the start",
                check(&host, Host, link(), Some(claim()), ISSUED + 35_000, ISSUED),
                Err(Expired),
            ),
            (
                "issued past the skew after the start",
                check(&host, Host, link(), Some(claim()), now, ISSUED - 5_001),
                Ok(()),
            ),
            (
                "issued at the skew boundary after the start",
                check(&host, Host, link(), Some(claim()), now, ISSUED - 5_000),
                Err(BeforeStart),
            ),
            (
                "issued sooner after the start",
                check(&host, Host, link(), Some(claim()), now, ISSUED - 4_999),
                Err(BeforeStart),
            ),
        ];
        for (name, got, expected) in cases {
            assert_eq!(got, expected, "{name}");
        }
    }

    /// Time near either end of u64 refuses rather than wrapping into a pass.
    #[test]
    fn a_time_that_would_overflow_refuses() {
        let host_at = |issued: u64, now: u64, started: u64| {
            mint_at(issued)
                .host
                .check(
                    RouteSide::Host,
                    link(),
                    Some(claim()),
                    &accepted(),
                    now,
                    started,
                )
                .map(|_| ())
        };
        let refused = Err(TicketRefusal::OutOfRange);
        assert_eq!(host_at(u64::MAX - 1_000, u64::MAX - 1_000, 0), refused);
        assert_eq!(host_at(1_000, 1_000, 0), refused);
        assert_eq!(host_at(ISSUED, ISSUED, u64::MAX - 1), refused);
        assert_eq!(host_at(u64::MAX - 35_000, u64::MAX - 35_001, 0), Ok(()));
    }

    /// The identity point as key and as R, with s = 0, satisfies Ed25519's cofactorless equation
    /// for every message. `AcceptedKeys::parse` never takes that key; were it ever held, the
    /// check's strict verification still refuses the forgery.
    #[test]
    fn only_a_strict_verification_refuses_the_small_order_forgery() {
        let mut identity = [0u8; 32];
        identity[0] = 1;
        let held = AcceptedKeys(vec![VerifyingKey::from_bytes(&identity).unwrap()]);
        let mut bytes = mint_at(ISSUED).guest.bytes();
        bytes[17..49].copy_from_slice(&identity);
        bytes[121..].fill(0);
        bytes[121] = 1;
        let forged = RouteTicket::from_bytes(&bytes).unwrap();
        let signature = Signature::from_bytes(&bytes[121..].try_into().unwrap());
        let key = VerifyingKey::from_bytes(&identity).unwrap();
        assert!(key.verify(&bytes[..121], &signature).is_ok());
        assert_eq!(
            forged
                .check(RouteSide::Guest, link(), None, &held, ISSUED, 0)
                .map(|_| ()),
            Err(TicketRefusal::Forged)
        );
    }

    #[test]
    fn the_accepted_keys_are_one_or_two_distinct_strong_points() {
        let other = hex(&HandoutKey::from_seed([0x22; 32]).public());
        let third = hex(&HandoutKey::from_seed([0x33; 32]).public());
        assert!(AcceptedKeys::parse(&[SIGNER]).is_ok());
        assert!(AcceptedKeys::parse(&[SIGNER, &other]).is_ok());

        let not_a_point = format!("02{}", "00".repeat(31));
        assert!(VerifyingKey::from_bytes(&unhex(&not_a_point).unwrap()).is_err());
        let identity = format!("01{}", "00".repeat(31));
        let order_two = format!("ec{}7f", "ff".repeat(30));
        // y = p + 3, a point of large order whose one canonical spelling is y = 3.
        let unreduced = format!("f0{}7f", "ff".repeat(30));
        let point = VerifyingKey::from_bytes(&unhex(&unreduced).unwrap()).unwrap();
        assert!(!point.is_weak());
        let upper = SIGNER.to_ascii_uppercase();
        let long = format!("{SIGNER}00");
        let cases: [(&[&str], AcceptError); 10] = [
            (&[], AcceptError::NoKey),
            (&[SIGNER, &other, &third], AcceptError::TooMany),
            (&[&upper], AcceptError::Unreadable),
            (&[&SIGNER[..62]], AcceptError::Unreadable),
            (&[&long], AcceptError::Unreadable),
            (&[&not_a_point], AcceptError::NotAPoint),
            (&[SIGNER, &identity], AcceptError::Weak),
            (&[&order_two], AcceptError::Weak),
            (&[&unreduced], AcceptError::NotCanonical),
            (&[SIGNER, SIGNER], AcceptError::Duplicate),
        ];
        for (keys, expected) in cases {
            assert_eq!(AcceptedKeys::parse(keys).err(), Some(expected), "{keys:?}");
        }
    }

    #[test]
    fn an_authority_is_taken_only_in_the_browsers_spelling() {
        let longest = format!(
            "{}.{}.{}.{}:1",
            "a".repeat(63),
            "b".repeat(63),
            "c".repeat(63),
            "d".repeat(61)
        );
        assert_eq!(longest.len(), MAX_AUTHORITY);
        let accepted = [
            "203.0.113.7",
            "203.0.113.7:8443",
            "0.0.0.0",
            "[2001:db8::1]",
            "[2001:db8::1]:8443",
            "[::]",
            "[::1]",
            "[1::]",
            "[2001:db8:0:1:1:1:1:1]",
            "[2001:db8::1:0:0:1]",
            "[2001:0:0:1::1]",
            "[::ffff:c000:280]",
            "relay.example",
            "relay-dev.example.com",
            "a",
            "localhost:4433",
            "123.example",
            "relay.0x1g",
            "a--b.example:65535",
            &longest,
        ];
        for text in accepted {
            assert_eq!(
                Authority::parse(text).as_ref().map(Authority::as_str),
                Some(text)
            );
        }
        let too_long = format!(
            "{}.{}.{}.{}:12",
            "a".repeat(63),
            "b".repeat(63),
            "c".repeat(63),
            "d".repeat(61)
        );
        let wide_label = format!("{}.example", "a".repeat(64));
        let refused = [
            "",
            &too_long,
            &wide_label,
            "Relay.example",
            "relay.example.",
            "relay..example",
            ".relay.example",
            "-relay.example",
            "relay-.example",
            "xn--bcher-kva.example",
            "relay_x.example",
            "relay.example/g",
            "relay.example?x",
            "relay.example#x",
            "user@relay.example",
            " relay.example",
            "relay.example:",
            "relay.example:0",
            "relay.example:443",
            "relay.example:08443",
            "relay.example:65536",
            "relay.example:+80",
            "relay.example:80:80",
            "relay.123",
            "relay.0x",
            "relay.0xff",
            "1.2.3",
            "01.2.3.4",
            "1.2.3.4.",
            "256.1.1.1",
            "0x7f.0.0.1",
            "203.0.113.7:443",
            "2001:db8::1",
            "[2001:db8::1",
            "[2001:db8::1]x",
            "[2001:db8::1]:",
            "[2001:db8::1]:443",
            "[2001:DB8::1]",
            "[2001:db8:0:0:0:0:0:1]",
            "[2001:db8::01]",
            "[2001::1:0:0:0:1]",
            "[2001:db8:0::1:0:0:1]",
            "[::ffff:192.0.2.128]",
            "[0:0:0:0:0:0:0:1]",
            "[2001:db8::1%25en0]",
            "[relay.example]",
            "[203.0.113.7]",
        ];
        for text in refused {
            assert!(Authority::parse(text).is_none(), "{text:?}");
        }
    }

    fn handout_json(authority: &str, ticket: &str) -> String {
        format!(r#"{{"v":1,"t":"handout","authority":"{authority}","ticket":"{ticket}"}}"#)
    }

    /// The host's message (§5.4) and the page's answer (§5.3), byte for byte, and each read
    /// back. Neither parser judges the side: the host checks its own, the page its own.
    #[test]
    fn a_handout_has_one_spelling_and_reads_back() {
        let Handout { host, guest } = mint_at(ISSUED);
        let authority = Authority::parse("203.0.113.7:8443").unwrap();
        let message = RelayText::Handout {
            authority: authority.clone(),
            ticket: host,
        };
        assert_eq!(message.text(), handout_json("203.0.113.7:8443", HOST_TEXT));
        let answer = HandoutAnswer::Handout {
            authority,
            ticket: guest,
        };
        assert_eq!(answer.text(), handout_json("203.0.113.7:8443", GUEST_TEXT));
        assert_eq!(
            HandoutAnswer::NoHandout.text(),
            r#"{"v":1,"t":"no-handout"}"#
        );

        for ticket in [HOST_TEXT, GUEST_TEXT] {
            let text = handout_json("[2001:db8::1]", ticket);
            let Some(RelayText::Handout {
                authority,
                ticket: read,
            }) = RelayText::parse(&text)
            else {
                panic!("the host's message reads back");
            };
            assert_eq!(
                (authority.as_str(), read.text().as_str()),
                ("[2001:db8::1]", ticket)
            );
            let Some(HandoutAnswer::Handout {
                authority,
                ticket: read,
            }) = HandoutAnswer::parse(&text)
            else {
                panic!("the page's answer reads back");
            };
            assert_eq!(
                (authority.as_str(), read.text().as_str()),
                ("[2001:db8::1]", ticket)
            );
        }
        assert!(matches!(
            HandoutAnswer::parse(r#"{"v":1,"t":"no-handout"}"#),
            Some(HandoutAnswer::NoHandout)
        ));
    }

    /// §10.2's rules on both carriers of a handout: a message out of form is ignored, a field
    /// either does not know is not minded.
    #[test]
    fn a_handout_out_of_form_is_ignored_and_unknown_fields_are_not() {
        let mut base = HOST_TEXT.to_owned();
        base.pop();
        let noncanonical = format!("{base}9");
        let ignored = [
            handout_json("Relay.example", HOST_TEXT),
            handout_json("relay.example/g", HOST_TEXT),
            handout_json("relay.example:443", HOST_TEXT),
            handout_json("relay.example", &HOST_TEXT[1..]),
            handout_json("relay.example", &noncanonical),
            format!(r#"{{"v":1,"t":"handout","authority":7,"ticket":"{HOST_TEXT}"}}"#),
            format!(r#"{{"v":1,"t":"handout","ticket":"{HOST_TEXT}"}}"#),
            r#"{"v":1,"t":"handout","authority":"relay.example"}"#.to_owned(),
            format!(
                r#"{{"v":1,"t":"handout","authority":"relay.example","authority":"relay.example","ticket":"{HOST_TEXT}"}}"#
            ),
            format!(
                r#"{{"v":2,"t":"handout","authority":"relay.example","ticket":"{HOST_TEXT}"}}"#
            ),
            format!(
                r#"{{"v":1,"t":"Handout","authority":"relay.example","ticket":"{HOST_TEXT}"}}"#
            ),
            format!(
                r#"{{"v":1,"t":"handout","authority":"relay.example","ticket":"{HOST_TEXT}","pad":"{}"}}"#,
                "x".repeat(crate::lane::MAX_TEXT)
            ),
        ];
        for text in &ignored {
            assert!(RelayText::parse(text).is_none(), "{text}");
            assert!(HandoutAnswer::parse(text).is_none(), "{text}");
        }
        for text in [r#"{"v":1,"t":"carrier?"}"#, r#"{"v":1,"t":"no-carrier"}"#] {
            assert!(HandoutAnswer::parse(text).is_none(), "{text}");
        }
        let extra = format!(
            r#"{{"v":1,"later":{{"nested":[1]}},"t":"handout","authority":"relay.example","ticket":"{HOST_TEXT}","flag":true}}"#
        );
        assert!(matches!(
            RelayText::parse(&extra),
            Some(RelayText::Handout { .. })
        ));
        assert!(matches!(
            HandoutAnswer::parse(&extra),
            Some(HandoutAnswer::Handout { .. })
        ));
        let extra = r#"{"v":1,"t":"no-handout","why":"ignored"}"#;
        assert!(matches!(
            HandoutAnswer::parse(extra),
            Some(HandoutAnswer::NoHandout)
        ));
    }

    /// A ticket is a seat's bearer and the seed signs them: neither reaches a log by `{:?}`.
    #[test]
    fn debug_shows_neither_a_ticket_nor_the_seed() {
        let Handout { host, .. } = mint_at(ISSUED);
        let message = RelayText::Handout {
            authority: Authority::parse("relay.example").unwrap(),
            ticket: host.clone(),
        };
        let shown = format!("{host:?} {:?} {message:?} {:?}", key(), mint_at(ISSUED));
        for secret in [
            &HOST_TEXT[..24],
            &GUEST_TEXT[200..],
            "82, 68, 88",
            "48, 49, 50",
            "303132",
            &HOST_SIGNATURE[..16],
        ] {
            assert!(!shown.contains(secret), "{shown}");
        }
    }

    /// The words the host's `guest_session` line prints (§8.7).
    #[test]
    fn a_route_is_named_by_its_word() {
        assert_eq!(RelayRoute::Proxied.as_str(), "proxied");
        assert_eq!(RelayRoute::Unproxied.as_str(), "unproxied");
    }
}
