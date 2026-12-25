//! The Web Connect grant (`docs/web-connect.md`): the account service's leave for one browser to
//! open one session on this computer, once, within a minute. The host checks it with the grant key
//! compiled into the build (`RDX_WEB_GRANT_KEY`), a key of its own that `build.rs` refuses where it
//! equals the guest plan key, under the grant's own magic. A grant is necessary for a web session, not sufficient: the host's own
//! "RDX Hosted" setting, the signed-in account and the connection password are checked beside it.
//!
//! `magic(16) channel(1) tier(1) holder(16) host(16) host_key(32) browser_key(32) grant_id(16)
//! not_after(8) allowance(4) signature(64)`, integers big-endian: 206 bytes.

use std::{
    collections::HashMap,
    time::{Duration, Instant, SystemTime},
};

use ed25519_dalek::{Signature, VerifyingKey};

const MAGIC: &[u8; 16] = b"RDX-WEB-GRANT/1\0";
const BODY: usize = 142;
/// A grant's length.
pub const GRANT_LEN: usize = BODY + 64;
/// The longest one session may run on a grant.
pub const MAX_ALLOWANCE: Duration = Duration::from_secs(86_400);
/// How far this computer's clock may be behind the service's and still take a grant at its end.
pub const CLOCK_SKEW: Duration = Duration::from_secs(120);
/// The longest a grant may be signed for ahead of now: its minute and the skew.
const LONGEST_AHEAD: Duration = Duration::from_secs(60 + 120);
/// The key this build's grants are signed with, compiled in; see `build.rs`.
const BUILT_IN_KEY: Option<&str> = option_env!("RDX_WEB_GRANT_KEY");

/// Why this build has no key to check grants with. A host without one takes no web session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantKeyError {
    Missing,
    Unreadable,
    NoChannel,
}

/// The grant key this build was compiled with. Nothing read at run time replaces it.
pub fn built_in_grant_key() -> Result<VerifyingKey, GrantKeyError> {
    crate::plan::channel_byte().ok_or(GrantKeyError::NoChannel)?;
    let text = BUILT_IN_KEY.ok_or(GrantKeyError::Missing)?;
    if text.len() != 64 || !text.is_ascii() {
        return Err(GrantKeyError::Unreadable);
    }
    let mut bytes = [0u8; 32];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16)
            .map_err(|_| GrantKeyError::Unreadable)?;
    }
    VerifyingKey::from_bytes(&bytes).map_err(|_| GrantKeyError::Unreadable)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebTier {
    Free,
    Standard,
    Unlimited,
}

/// Who this host is, as a grant must name it.
#[derive(Clone, Copy)]
pub struct ThisHost<'a> {
    /// The account this computer is signed in to, as its 16 bytes.
    pub holder: &'a [u8; 16],
    pub host_id: &'a [u8; 16],
    /// The public half of this computer's Web Connect key.
    pub host_key: &'a [u8; 32],
}

/// Why a grant was refused. The browser is told only the one refusal; these are for the owner's
/// log and the tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantRefusal {
    /// Not 206 bytes, another magic, another channel, an unknown tier or a bad signature.
    Unreadable,
    /// Signed for another account than the one this computer is signed in to.
    OtherAccount,
    /// Signed for another computer, or for another key of this one.
    OtherHost,
    /// Past its end on this computer's clock, beyond the skew.
    Expired,
    /// Signed for further ahead than the service ever signs: a clock this far off decides nothing.
    TooFarAhead,
    /// No time, or more than a session may hold.
    BadAllowance,
    /// Already used on this host.
    Replayed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebGrant {
    tier: WebTier,
    browser_key: [u8; 32],
    grant_id: [u8; 16],
    not_after: SystemTime,
    allowance: Duration,
}

impl WebGrant {
    /// Checks a grant against this build's key and channel and against this host, at `now` on
    /// this computer's clock. Nothing is remembered here: [`SeenGrants::take`] refuses a second
    /// use.
    pub fn verify(
        bytes: &[u8],
        key: &VerifyingKey,
        host: ThisHost<'_>,
        now: SystemTime,
    ) -> Result<Self, GrantRefusal> {
        let tier = signed(bytes, key)?;
        if bytes[18..34] != host.holder[..] {
            return Err(GrantRefusal::OtherAccount);
        }
        if bytes[34..50] != host.host_id[..] || bytes[50..82] != host.host_key[..] {
            return Err(GrantRefusal::OtherHost);
        }
        let (not_after, allowance) = terms(bytes, now)?;
        Ok(Self {
            tier,
            browser_key: bytes[82..114].try_into().expect("32 bytes"),
            grant_id: bytes[114..130].try_into().expect("16 bytes"),
            not_after,
            allowance,
        })
    }

    pub fn tier(&self) -> WebTier {
        self.tier
    }

    /// The page's X25519 key, the only one the handshake may take as the browser's.
    pub fn browser_key(&self) -> &[u8; 32] {
        &self.browser_key
    }

    pub fn grant_id(&self) -> &[u8; 16] {
        &self.grant_id
    }

    /// The longest this session may run; the host ends it there whatever the relay says.
    pub fn allowance(&self) -> Duration {
        self.allowance
    }
}

/// A grant read and signed under `key` on this build's channel: its tier. Nothing else is checked.
fn signed(bytes: &[u8], key: &VerifyingKey) -> Result<WebTier, GrantRefusal> {
    let channel = crate::plan::channel_byte().ok_or(GrantRefusal::Unreadable)?;
    if bytes.len() != GRANT_LEN || &bytes[..16] != MAGIC || bytes[16] != channel {
        return Err(GrantRefusal::Unreadable);
    }
    let tier = match bytes[17] {
        0 => WebTier::Free,
        1 => WebTier::Standard,
        2 => WebTier::Unlimited,
        _ => return Err(GrantRefusal::Unreadable),
    };
    let signature = Signature::from_slice(&bytes[BODY..]).map_err(|_| GrantRefusal::Unreadable)?;
    key.verify_strict(&bytes[..BODY], &signature)
        .map_err(|_| GrantRefusal::Unreadable)?;
    Ok(tier)
}

/// A signed grant's end and allowance, judged at `now` with the skew.
fn terms(bytes: &[u8], now: SystemTime) -> Result<(SystemTime, Duration), GrantRefusal> {
    let secs = u64::from_be_bytes(bytes[130..138].try_into().expect("8 bytes"));
    let not_after = SystemTime::UNIX_EPOCH
        .checked_add(Duration::from_secs(secs))
        .ok_or(GrantRefusal::Unreadable)?;
    let late = not_after
        .checked_add(CLOCK_SKEW)
        .ok_or(GrantRefusal::Unreadable)?;
    if now >= late {
        return Err(GrantRefusal::Expired);
    }
    if not_after.duration_since(now).unwrap_or_default() > LONGEST_AHEAD {
        return Err(GrantRefusal::TooFarAhead);
    }
    let allowance = Duration::from_secs(u64::from(u32::from_be_bytes(
        bytes[138..142].try_into().expect("4 bytes"),
    )));
    if allowance.is_zero() || allowance > MAX_ALLOWANCE {
        return Err(GrantRefusal::BadAllowance);
    }
    Ok((not_after, allowance))
}

/// What the relay reads of a grant before it pairs a browser with a waiting computer: the same
/// signature, channel, end and allowance the host checks, and the account and computer it names,
/// which pick the seat. The relay admits nobody: the host checks the grant again, and the rest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RelayGrant {
    pub(crate) holder: [u8; 16],
    pub(crate) host: [u8; 16],
}

impl RelayGrant {
    pub(crate) fn check(
        bytes: &[u8],
        key: &VerifyingKey,
        now: SystemTime,
    ) -> Result<Self, GrantRefusal> {
        signed(bytes, key)?;
        terms(bytes, now)?;
        Ok(Self {
            holder: bytes[18..34].try_into().expect("16 bytes"),
            host: bytes[34..50].try_into().expect("16 bytes"),
        })
    }
}

/// Maximum number of active grant ids remembered at once; full maps fail closed.
const MAX_SEEN_GRANTS: usize = 4096;

/// The grant ids this host has taken, each kept until it could no longer be accepted on both
/// wall clock and monotonic clock (its end and the skew), so a grant opens at most one session
/// here even if the relay delivers it twice or the system clock is stepped.
#[derive(Default)]
pub struct SeenGrants {
    taken: HashMap<[u8; 16], (SystemTime, Instant)>,
}

impl SeenGrants {
    /// Takes a verified grant once. A second take of the same id, before it is forgotten, is
    /// refused. Ids whose grants can no longer be accepted are dropped first.
    pub fn take(&mut self, grant: &WebGrant, now: SystemTime) -> Result<(), GrantRefusal> {
        self.take_at(grant, now, Instant::now())
    }

    /// Like [`SeenGrants::take`], using the caller's monotonic clock reading `mono_now`.
    pub fn take_at(
        &mut self,
        grant: &WebGrant,
        now: SystemTime,
        mono_now: Instant,
    ) -> Result<(), GrantRefusal> {
        // Evict an entry only once BOTH wall-clock and monotonic lifetimes have passed so a
        // transient forward/backward wall-clock step cannot forget a still-valid grant early.
        self.taken
            .retain(|_, &mut (wall_until, mono_until)| now < wall_until || mono_now < mono_until);
        let wall_until = grant
            .not_after
            .checked_add(CLOCK_SKEW)
            .ok_or(GrantRefusal::Unreadable)?;
        let remaining = wall_until
            .duration_since(now)
            .unwrap_or(Duration::ZERO)
            .min(LONGEST_AHEAD + CLOCK_SKEW);
        let mono_until = mono_now
            .checked_add(remaining)
            .ok_or(GrantRefusal::Unreadable)?;
        if self.taken.contains_key(&grant.grant_id) {
            return Err(GrantRefusal::Replayed);
        }
        if self.taken.len() >= MAX_SEEN_GRANTS {
            return Err(GrantRefusal::Replayed);
        }
        self.taken.insert(grant.grant_id, (wall_until, mono_until));
        Ok(())
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.taken.len()
    }
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::{Signer, SigningKey};

    use super::*;

    /// Signed by the account service's own code (`supabase/functions/_shared/web_vectors.ts`,
    /// made there with Node's OpenSSL Ed25519): seed 0x07, channel 1, tier 1, holder
    /// 00112233-4455-6677-8899-aabbccddeeff, host ffeeddcc-bbaa-9988-7766-554433221100, host key
    /// 0x21, browser key 0x42, grant id 0x63, not after 1800000000, allowance 3600.
    const SERVICE: &str = "5244582d5745422d4752414e542f3100010100112233445566778899aabbccddeeffffeeddccbbaa998877665544332211002121212121212121212121212121212121212121212121212121212121212121424242424242424242424242424242424242424242424242424242424242424263636363636363636363636363636363000000006b49d20000000e109250178a129b14101fe847f6a1dee1cd362cceaa797195859e117c09f726071b156a17ff1781e37e58662f7da2ac084bb666479b54ce8b354efeb724b84aaa0d";

    const HOLDER: [u8; 16] = [
        0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee,
        0xff,
    ];
    const HOST_ID: [u8; 16] = [
        0xff, 0xee, 0xdd, 0xcc, 0xbb, 0xaa, 0x99, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11,
        0x00,
    ];
    const HOST_KEY: [u8; 32] = [0x21; 32];

    fn this_host() -> ThisHost<'static> {
        ThisHost {
            holder: &HOLDER,
            host_id: &HOST_ID,
            host_key: &HOST_KEY,
        }
    }

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn decode_hex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&text[index..index + 2], 16).unwrap())
            .collect()
    }

    fn signer() -> SigningKey {
        SigningKey::from_bytes(&[7; 32])
    }

    /// The service's vector with one field changed and signed again with the same key.
    fn resigned(change: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
        let mut body = decode_hex(SERVICE)[..BODY].to_vec();
        change(&mut body);
        let signature = signer().sign(&body);
        body.extend_from_slice(&signature.to_bytes());
        body
    }

    fn development() -> bool {
        rdx_protocol::CHANNEL == "development"
    }

    #[test]
    fn the_service_s_grant_verifies_on_its_channel_with_every_field_read() {
        let verified = WebGrant::verify(
            &decode_hex(SERVICE),
            &signer().verifying_key(),
            this_host(),
            at(1_800_000_000 - 30),
        );
        if !development() {
            assert_eq!(verified, Err(GrantRefusal::Unreadable));
            return;
        }
        let grant = verified.expect("the service's grant");
        assert_eq!(grant.tier(), WebTier::Standard);
        assert_eq!(grant.browser_key(), &[0x42; 32]);
        assert_eq!(grant.grant_id(), &[0x63; 16]);
        assert_eq!(grant.allowance(), Duration::from_secs(3600));
    }

    /// The test build is compiled without a grant key, as a build nobody gave one is.
    #[test]
    fn a_build_without_a_grant_key_has_none() {
        if BUILT_IN_KEY.is_none() && crate::plan::channel_byte().is_some() {
            assert_eq!(built_in_grant_key(), Err(GrantKeyError::Missing));
        }
    }

    #[test]
    fn a_grant_for_another_account_computer_or_key_is_refused() {
        if !development() {
            return;
        }
        let key = signer().verifying_key();
        let bytes = decode_hex(SERVICE);
        let now = at(1_800_000_000 - 30);
        let other_holder = [9u8; 16];
        let other_id = [9u8; 16];
        let other_key = [9u8; 32];
        let cases = [
            (
                ThisHost {
                    holder: &other_holder,
                    ..this_host()
                },
                GrantRefusal::OtherAccount,
            ),
            (
                ThisHost {
                    host_id: &other_id,
                    ..this_host()
                },
                GrantRefusal::OtherHost,
            ),
            (
                ThisHost {
                    host_key: &other_key,
                    ..this_host()
                },
                GrantRefusal::OtherHost,
            ),
        ];
        for (host, refusal) in cases {
            assert_eq!(WebGrant::verify(&bytes, &key, host, now), Err(refusal));
        }
    }

    /// Every byte of the signed body, flipped, and every byte of the signature, flipped, fails:
    /// either the signature no longer verifies or the field it lands in is refused.
    #[test]
    fn no_byte_of_a_grant_can_change_without_refusal() {
        if !development() {
            return;
        }
        let key = signer().verifying_key();
        let bytes = decode_hex(SERVICE);
        let now = at(1_800_000_000 - 30);
        for index in 0..bytes.len() {
            let mut changed = bytes.clone();
            changed[index] ^= 0x01;
            assert!(
                WebGrant::verify(&changed, &key, this_host(), now).is_err(),
                "byte {index}"
            );
        }
        assert!(WebGrant::verify(&bytes[..GRANT_LEN - 1], &key, this_host(), now).is_err());
        let mut longer = bytes.clone();
        longer.push(0);
        assert!(WebGrant::verify(&longer, &key, this_host(), now).is_err());
    }

    #[test]
    fn a_grant_under_another_key_channel_tier_or_magic_is_unreadable() {
        let now = at(1_800_000_000 - 30);
        let other = SigningKey::from_bytes(&[8; 32]).verifying_key();
        assert_eq!(
            WebGrant::verify(&decode_hex(SERVICE), &other, this_host(), now),
            Err(GrantRefusal::Unreadable)
        );
        let key = signer().verifying_key();
        let mine = crate::plan::channel_byte().expect("the tests build a channel with grants");
        for channel in (0..=u8::MAX).filter(|byte| *byte != mine) {
            let bytes = resigned(|body| body[16] = channel);
            assert_eq!(
                WebGrant::verify(&bytes, &key, this_host(), now),
                Err(GrantRefusal::Unreadable),
                "channel {channel}"
            );
        }
        let with_mine = |body: &mut Vec<u8>| body[16] = mine;
        for tier in 3..=u8::MAX {
            let bytes = resigned(|body| {
                with_mine(body);
                body[17] = tier;
            });
            assert_eq!(
                WebGrant::verify(&bytes, &key, this_host(), now),
                Err(GrantRefusal::Unreadable)
            );
        }
        // An app plan's and a guest plan's magic are not a grant's.
        for magic in [b"RDX-APP-PLAN/1\0\0", b"RDX-GUEST-PLAN/1"] {
            let bytes = resigned(|body| {
                with_mine(body);
                body[..16].copy_from_slice(magic);
            });
            assert_eq!(
                WebGrant::verify(&bytes, &key, this_host(), now),
                Err(GrantRefusal::Unreadable)
            );
        }
    }

    /// A grant is taken up to two minutes past its end on this clock, and from no further ahead
    /// than the service signs one. The order of the two checks is pinned at both edges.
    #[test]
    fn a_grant_is_judged_by_its_end_on_this_computer_s_clock_with_the_skew() {
        let key = signer().verifying_key();
        let mine = crate::plan::channel_byte().expect("channel");
        let bytes = resigned(|body| body[16] = mine);
        let end = 1_800_000_000;
        let verify = |now| WebGrant::verify(&bytes, &key, this_host(), at(now)).map(|_| ());
        assert_eq!(verify(end + 119), Ok(()));
        assert_eq!(verify(end + 120), Err(GrantRefusal::Expired));
        assert_eq!(verify(end - 180), Ok(()));
        assert_eq!(verify(end - 181), Err(GrantRefusal::TooFarAhead));
    }

    #[test]
    fn a_grant_with_no_time_or_more_than_a_day_is_refused() {
        let key = signer().verifying_key();
        let mine = crate::plan::channel_byte().expect("channel");
        let now = at(1_800_000_000 - 30);
        for (allowance, expected) in [
            (0u32, Err(GrantRefusal::BadAllowance)),
            (1, Ok(())),
            (86_400, Ok(())),
            (86_401, Err(GrantRefusal::BadAllowance)),
            (u32::MAX, Err(GrantRefusal::BadAllowance)),
        ] {
            let bytes = resigned(|body| {
                body[16] = mine;
                body[138..142].copy_from_slice(&allowance.to_be_bytes());
            });
            assert_eq!(
                WebGrant::verify(&bytes, &key, this_host(), now).map(|_| ()),
                expected,
                "allowance {allowance}"
            );
        }
    }

    #[test]
    fn a_grant_opens_one_session_and_its_id_is_forgotten_once_it_could_not_be_taken() {
        let key = signer().verifying_key();
        let mine = crate::plan::channel_byte().expect("channel");
        let bytes = resigned(|body| body[16] = mine);
        let now = at(1_800_000_000 - 30);
        let mono = Instant::now();
        let grant = WebGrant::verify(&bytes, &key, this_host(), now).unwrap();
        let mut seen = SeenGrants::default();
        assert_eq!(seen.take_at(&grant, now, mono), Ok(()));
        assert_eq!(seen.take_at(&grant, now, mono), Err(GrantRefusal::Replayed));
        assert_eq!(
            seen.take_at(&grant, at(1_800_000_000 + 119), mono),
            Err(GrantRefusal::Replayed)
        );
        // A transient wall-clock jump forward without monotonic elapsed time must NOT evict the
        // grant early (otherwise a subsequent wall-clock step back would permit replay).
        let other = resigned(|body| {
            body[16] = mine;
            body[114..130].copy_from_slice(&[0x64; 16]);
        });
        let later = WebGrant::verify(&other, &key, this_host(), now).unwrap();
        assert_eq!(seen.take_at(&later, at(1_800_000_000 + 120), mono), Ok(()));
        assert_eq!(seen.len(), 2);
        assert_eq!(seen.take_at(&grant, now, mono), Err(GrantRefusal::Replayed));

        // Once both wall-clock AND monotonic lifetime have passed, the original grant is dropped.
        let third = resigned(|body| {
            body[16] = mine;
            body[114..130].copy_from_slice(&[0x65; 16]);
        });
        let after = WebGrant::verify(&third, &key, this_host(), now).unwrap();
        assert_eq!(
            seen.take_at(
                &after,
                at(1_800_000_000 + 120),
                mono + Duration::from_secs(150),
            ),
            Ok(())
        );
        assert_eq!(seen.len(), 1);
    }

    #[test]
    fn seen_grants_fails_closed_at_capacity() {
        let key = signer().verifying_key();
        let mine = crate::plan::channel_byte().expect("channel");
        let now = at(1_800_000_000 - 30);
        let mono = Instant::now();
        let mut seen = SeenGrants::default();
        for idx in 0..MAX_SEEN_GRANTS {
            let mut id = [0u8; 16];
            id[..8].copy_from_slice(&(idx as u64).to_be_bytes());
            let bytes = resigned(|body| {
                body[16] = mine;
                body[114..130].copy_from_slice(&id);
            });
            let grant = WebGrant::verify(&bytes, &key, this_host(), now).unwrap();
            assert_eq!(seen.take_at(&grant, now, mono), Ok(()));
        }
        let overflow = resigned(|body| {
            body[16] = mine;
            body[114..130].copy_from_slice(&[0xff; 16]);
        });
        let grant = WebGrant::verify(&overflow, &key, this_host(), now).unwrap();
        assert_eq!(seen.take_at(&grant, now, mono), Err(GrantRefusal::Replayed));
    }

    /// The relay checks what the host checks of the grant itself, and reads the account and
    /// computer from it; the host's own identity is the host's to check.
    #[test]
    fn the_relay_reads_a_grant_s_account_and_computer_and_checks_the_rest() {
        let key = signer().verifying_key();
        let mine = crate::plan::channel_byte().expect("channel");
        let bytes = resigned(|body| body[16] = mine);
        let now = at(1_800_000_000 - 30);
        assert_eq!(
            RelayGrant::check(&bytes, &key, now),
            Ok(RelayGrant {
                holder: HOLDER,
                host: HOST_ID,
            })
        );
        let other = SigningKey::from_bytes(&[8; 32]).verifying_key();
        assert_eq!(
            RelayGrant::check(&bytes, &other, now),
            Err(GrantRefusal::Unreadable)
        );
        assert_eq!(
            RelayGrant::check(&bytes, &key, at(1_800_000_000 + 120)),
            Err(GrantRefusal::Expired)
        );
        let none = resigned(|body| {
            body[16] = mine;
            body[138..142].copy_from_slice(&0u32.to_be_bytes());
        });
        assert_eq!(
            RelayGrant::check(&none, &key, now),
            Err(GrantRefusal::BadAllowance)
        );
        for index in 0..bytes.len() {
            let mut changed = bytes.clone();
            changed[index] ^= 0x01;
            assert!(
                RelayGrant::check(&changed, &key, now).is_err(),
                "byte {index}"
            );
        }
    }
}
