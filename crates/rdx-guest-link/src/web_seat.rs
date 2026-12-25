//! The Web Connect seat ticket (`docs/web-connect.md`): the account service's word that a
//! computer of this account may wait at the relay under its host id. The relay seats a standby
//! by (account, host id) only with one, so another account cannot wait in a computer's place and
//! be handed its browsers. It is signed with the grant key under its own magic. It admits
//! nobody: the host still checks every grant, and the handshake checks both keys.
//!
//! `magic(16) channel(1) holder(16) host(16) not_after(8) signature(64)`, integers big-endian:
//! 121 bytes, sent as unpadded base64url in the standby's `x-rdx-web-seat` header.

use std::time::{Duration, SystemTime};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use ed25519_dalek::{Signature, VerifyingKey};

const MAGIC: &[u8; 16] = b"RDX-WEB-SEAT/1\0\0";
const BODY: usize = 57;
pub(crate) const SEAT_LEN: usize = BODY + 64;
/// The longest a seat ticket is signed for ahead of now (ten minutes), and the skew.
const LONGEST_AHEAD: Duration = Duration::from_secs(600 + 120);
const CLOCK_SKEW: Duration = Duration::from_secs(120);

/// The account and computer a seat ticket lets wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct SeatOf {
    pub(crate) holder: [u8; 16],
    pub(crate) host: [u8; 16],
}

impl SeatOf {
    /// Reads a seat ticket's header value, checked against `key`, this build's channel, and its
    /// end at `now` with the skew. `None` for anything else.
    pub(crate) fn check(text: &str, key: &VerifyingKey, now: SystemTime) -> Option<Self> {
        let bytes = URL_SAFE_NO_PAD.decode(text).ok()?;
        // One spelling only: the decoder takes unused bits that are set.
        if URL_SAFE_NO_PAD.encode(&bytes) != text {
            return None;
        }
        let channel = crate::plan::channel_byte()?;
        if bytes.len() != SEAT_LEN || &bytes[..16] != MAGIC || bytes[16] != channel {
            return None;
        }
        let signature = Signature::from_slice(&bytes[BODY..]).ok()?;
        key.verify_strict(&bytes[..BODY], &signature).ok()?;
        let secs = u64::from_be_bytes(bytes[49..57].try_into().ok()?);
        let not_after = SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(secs))?;
        if now >= not_after.checked_add(CLOCK_SKEW)? {
            return None;
        }
        if not_after.duration_since(now).unwrap_or_default() > LONGEST_AHEAD {
            return None;
        }
        Some(Self {
            holder: bytes[17..33].try_into().ok()?,
            host: bytes[33..49].try_into().ok()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::{Signer, SigningKey};

    use super::*;

    /// Signed by the account service's own code (`supabase/functions/_shared/web_vectors.ts`,
    /// made there with Node's OpenSSL Ed25519): seed 0x07, channel 1, holder
    /// 00112233-4455-6677-8899-aabbccddeeff, host ffeeddcc-bbaa-9988-7766-554433221100, not after
    /// 1800000000.
    const SERVICE: &str = "5244582d5745422d534541542f3100000100112233445566778899aabbccddeeffffeeddccbbaa99887766554433221100000000006b49d200a5e14a572edd8f2b39928673de070f14e0a7b1c925c9a528f207dbb9e1c0da18369e94bdf2c30c40b76dfe6a1ecbcb3447ef46961bab9f6cd62bbf21d8bd3109";

    fn decode_hex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&text[index..index + 2], 16).unwrap())
            .collect()
    }

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn signer() -> SigningKey {
        SigningKey::from_bytes(&[7; 32])
    }

    fn resigned(change: impl FnOnce(&mut Vec<u8>)) -> String {
        let mut body = decode_hex(SERVICE)[..BODY].to_vec();
        body[16] = crate::plan::channel_byte().expect("the tests build a channel");
        change(&mut body);
        let signature = signer().sign(&body);
        body.extend_from_slice(&signature.to_bytes());
        URL_SAFE_NO_PAD.encode(body)
    }

    #[test]
    fn the_service_s_seat_reads_on_its_channel() {
        let text = URL_SAFE_NO_PAD.encode(decode_hex(SERVICE));
        let seat = SeatOf::check(&text, &signer().verifying_key(), at(1_800_000_000 - 30));
        if rdx_protocol::CHANNEL != "development" {
            assert_eq!(seat, None);
            return;
        }
        let seat = seat.expect("the service's seat");
        assert_eq!(seat.holder[..4], [0x00, 0x11, 0x22, 0x33]);
        assert_eq!(seat.host[..4], [0xff, 0xee, 0xdd, 0xcc]);
    }

    #[test]
    fn no_byte_of_a_seat_can_change_and_no_other_key_signs_one() {
        let key = signer().verifying_key();
        let now = at(1_800_000_000 - 30);
        let good = resigned(|_| {});
        assert!(SeatOf::check(&good, &key, now).is_some());
        let bytes = URL_SAFE_NO_PAD.decode(&good).unwrap();
        for index in 0..bytes.len() {
            let mut changed = bytes.clone();
            changed[index] ^= 0x01;
            let text = URL_SAFE_NO_PAD.encode(&changed);
            assert_eq!(SeatOf::check(&text, &key, now), None, "byte {index}");
        }
        let other = SigningKey::from_bytes(&[8; 32]).verifying_key();
        assert_eq!(SeatOf::check(&good, &other, now), None);
        // A grant's magic is not a seat's.
        let grant = resigned(|body| body[..16].copy_from_slice(b"RDX-WEB-GRANT/1\0"));
        assert_eq!(SeatOf::check(&grant, &key, now), None);
        // A spelling with padding or with set unused bits is not the seat's one spelling.
        assert_eq!(SeatOf::check(&format!("{good}="), &key, now), None);
        let mut loose = good.clone();
        let last = loose.pop().unwrap();
        let next = if last == 'A' { 'B' } else { 'A' };
        loose.push(next);
        assert_eq!(SeatOf::check(&loose, &key, now), None);
    }

    /// A seat is taken until two minutes past its end, and from no further ahead than ten
    /// minutes and the skew.
    #[test]
    fn a_seat_is_judged_by_its_end_with_the_skew() {
        let key = signer().verifying_key();
        let good = resigned(|_| {});
        let end = 1_800_000_000;
        let check = |now| SeatOf::check(&good, &key, at(now)).is_some();
        assert!(check(end + 119));
        assert!(!check(end + 120));
        assert!(check(end - 720));
        assert!(!check(end - 721));
    }
}
