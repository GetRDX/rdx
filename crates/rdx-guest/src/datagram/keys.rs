//! The lane's keys (§4): a fresh X25519 pair on each side for each attempt, exchanged inside the Noise stream, and
//! an HKDF-SHA256 schedule over the stream's handshake hash and both messages as sent.
//!
//! **What is wiped.** The private keys, the shared secret and every output of the schedule are held in
//! [`Zeroizing`] and wiped when the attempt drops them. curve25519-dalek takes the private key by value for one
//! multiplication and does not wipe that copy or its scalar, and the HKDF state is not wiped, as with snow's keys
//! (`crate`'s documentation).

use curve25519_dalek::montgomery::MontgomeryPoint;
use hkdf::Hkdf;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::packet::{PacketKey, GUEST_VFLAGS};
use super::stream::{ANSWER_LEN, HELLO_LEN};
use crate::HandshakeError;

const TRANSCRIPT_LABEL: &[u8; 31] = b"rdx-guest-datagram/1 transcript";
const KEY_G2H: &[u8; 28] = b"rdx-guest-datagram/1 key g2h";
const KEY_H2G: &[u8; 28] = b"rdx-guest-datagram/1 key h2g";
const IV_G2H: &[u8; 27] = b"rdx-guest-datagram/1 iv g2h";
const IV_H2G: &[u8; 27] = b"rdx-guest-datagram/1 iv h2g";

/// One side's X25519 pair for one attempt. The private half never leaves it.
pub(crate) struct Ephemeral {
    private: Zeroizing<[u8; 32]>,
    public: [u8; 32],
}

impl Ephemeral {
    /// A pair from the system's random source (the browser's in the page's wasm).
    pub(crate) fn generate() -> Result<Self, HandshakeError> {
        let mut private = Zeroizing::new([0u8; 32]);
        getrandom::getrandom(private.as_mut()).map_err(|_| HandshakeError::Failed)?;
        Ok(Self::of(private))
    }

    fn of(private: Zeroizing<[u8; 32]>) -> Self {
        let public = MontgomeryPoint::mul_base_clamped(*private).to_bytes();
        Self { private, public }
    }

    pub(crate) fn public(&self) -> [u8; 32] {
        self.public
    }

    /// X25519 with the peer's public key, clamped as RFC 7748 says; None for an all-zero result (§4.1).
    pub(crate) fn agree(&self, peer: &[u8; 32]) -> Option<Zeroizing<[u8; 32]>> {
        let shared = Zeroizing::new(MontgomeryPoint(*peer).mul_clamped(*self.private).to_bytes());
        shared.iter().any(|byte| *byte != 0).then_some(shared)
    }
}

/// The schedule's outputs for one attempt (§4.2).
pub(crate) struct Schedule {
    key_g2h: Zeroizing<[u8; 32]>,
    key_h2g: Zeroizing<[u8; 32]>,
    iv_g2h: Zeroizing<[u8; 12]>,
    iv_h2g: Zeroizing<[u8; 12]>,
}

/// A page's or a host's two keys: the one it seals with and the one it opens with.
pub(crate) struct Directions {
    pub(crate) send: PacketKey,
    pub(crate) receive: PacketKey,
}

impl Schedule {
    /// §4.2 byte for byte: the transcript over the label, the stream's binding and both messages as sent, then
    /// HKDF-SHA256 with the transcript as salt and the shared secret as input.
    pub(crate) fn derive(
        binding: &[u8; 32],
        hello: &[u8; HELLO_LEN],
        answer: &[u8; ANSWER_LEN],
        shared: &[u8; 32],
    ) -> Self {
        let mut transcript = Sha256::new();
        transcript.update(TRANSCRIPT_LABEL);
        transcript.update(binding);
        transcript.update(hello);
        transcript.update(answer);
        let transcript = transcript.finalize();
        let hkdf = Hkdf::<Sha256>::new(Some(&transcript), shared);
        let expand = |label: &[u8], out: &mut [u8]| {
            hkdf.expand(label, out)
                .expect("32 and 12 bytes are within HKDF's limit");
        };
        let mut schedule = Self {
            key_g2h: Zeroizing::new([0; 32]),
            key_h2g: Zeroizing::new([0; 32]),
            iv_g2h: Zeroizing::new([0; 12]),
            iv_h2g: Zeroizing::new([0; 12]),
        };
        expand(KEY_G2H, schedule.key_g2h.as_mut());
        expand(KEY_H2G, schedule.key_h2g.as_mut());
        expand(IV_G2H, schedule.iv_g2h.as_mut());
        expand(IV_H2G, schedule.iv_h2g.as_mut());
        schedule
    }

    /// The page seals with g2h and opens with h2g.
    pub(crate) fn page(&self) -> Directions {
        Directions {
            send: PacketKey::new(GUEST_VFLAGS, &self.key_g2h, &self.iv_g2h),
            receive: PacketKey::new(GUEST_VFLAGS, &self.key_h2g, &self.iv_h2g),
        }
    }

    /// The host seals with h2g and opens with g2h.
    pub(crate) fn host(&self) -> Directions {
        let page = self.page();
        Directions {
            send: page.receive,
            receive: page.send,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::datagram::packet::{self, HostReceives, Receiver};
    use crate::datagram::stream::{Answer, Hello};
    use crate::datagram::testutil::{fixture, hex};

    fn key_of(name: &str) -> Zeroizing<[u8; 32]> {
        Zeroizing::new(
            fixture("datagram_key_schedule.hex", name)
                .try_into()
                .expect("32 bytes"),
        )
    }

    /// §4.3's vector, recomputed outside any crate: the crate's own exchange and schedule give every value from the
    /// two private keys, the binding and the two messages.
    #[test]
    fn the_schedule_matches_the_independent_vector() {
        let file = "datagram_key_schedule.hex";
        let page = Ephemeral::of(key_of("page_private"));
        let host = Ephemeral::of(key_of("host_private"));
        assert_eq!(hex(&page.public()), hex(&fixture(file, "page_public")));
        assert_eq!(hex(&host.public()), hex(&fixture(file, "host_public")));
        let shared = page.agree(&host.public()).expect("not all zero");
        assert_eq!(hex(shared.as_ref()), hex(&fixture(file, "shared")));
        assert_eq!(
            hex(host.agree(&page.public()).expect("not all zero").as_ref()),
            hex(shared.as_ref())
        );
        // The two messages as the crate's own encoders lay them out from the vector's inputs.
        let hello = Hello::new(0, 1148, page.public())
            .encode()
            .expect("a HELLO");
        assert_eq!(hex(&hello), hex(&fixture(file, "hello")));
        let answer: [u8; ANSWER_LEN] = Answer::Accepted {
            attempt: 0,
            channel: 0xa1b2_c3d4,
            size: 1148,
            public: host.public(),
        }
        .encode()
        .expect("an ANSWER")
        .try_into()
        .expect("42 bytes");
        assert_eq!(hex(&answer), hex(&fixture(file, "answer")));
        let binding: [u8; 32] = fixture(file, "binding").try_into().expect("32 bytes");
        let schedule = Schedule::derive(&binding, &hello, &answer, &shared);
        assert_eq!(
            hex(schedule.key_g2h.as_ref()),
            hex(&fixture(file, "key_g2h"))
        );
        assert_eq!(
            hex(schedule.key_h2g.as_ref()),
            hex(&fixture(file, "key_h2g"))
        );
        assert_eq!(hex(schedule.iv_g2h.as_ref()), hex(&fixture(file, "iv_g2h")));
        assert_eq!(hex(schedule.iv_h2g.as_ref()), hex(&fixture(file, "iv_h2g")));
    }

    /// §4.3's sealed RECOVER: the page's key seals exactly the vector's packet, and the host's opens it.
    #[test]
    fn the_vector_packet_seals_and_opens() {
        let file = "datagram_key_schedule.hex";
        let page = Ephemeral::of(key_of("page_private"));
        let host = Ephemeral::of(key_of("host_private"));
        let shared = page.agree(&host.public()).expect("not all zero");
        let hello: [u8; HELLO_LEN] = fixture(file, "hello").try_into().expect("38 bytes");
        let answer: [u8; ANSWER_LEN] = fixture(file, "answer").try_into().expect("42 bytes");
        let binding: [u8; 32] = fixture(file, "binding").try_into().expect("32 bytes");
        let schedule = Schedule::derive(&binding, &hello, &answer, &shared);
        let expected = fixture(file, "packet");
        let body = rdx_datagram::Recover {
            last_good_frame_id: 7,
            lost_frame_id: 8,
            reason: rdx_datagram::RecoverReason::FrameLost,
        }
        .encode();
        let header = rdx_datagram::Header {
            packet_type: packet::RECOVER,
            conn_id: 0xa1b2_c3d4,
            pn: 5,
        };
        let mut sealed = Vec::new();
        rdx_datagram::seal(
            &schedule.page().send,
            header,
            &body,
            body.len(),
            &mut sealed,
        );
        assert_eq!(hex(&sealed), hex(&expected));
        let mut receiver = Receiver::new(
            schedule.host().receive,
            0xa1b2_c3d4,
            1148,
            HostReceives::default(),
        );
        let mut bytes = expected.clone();
        let packet::Received::Opened(opened, plain) = receiver.open(&mut bytes) else {
            panic!("the vector's packet opens under the host's key");
        };
        assert_eq!((opened.packet_type, opened.pn), (packet::RECOVER, 5));
        assert_eq!(plain, body);
    }

    /// §4.1: an all-zero result is refused. A peer key of a small-order point gives one under any private key.
    #[test]
    fn an_all_zero_shared_secret_is_refused() {
        let own = Ephemeral::generate().expect("random source");
        assert!(own.agree(&[0; 32]).is_none());
        let mut order_two = [0u8; 32];
        order_two[0] = 1;
        assert!(own.agree(&order_two).is_none());
        assert!(own
            .agree(&Ephemeral::generate().expect("random").public())
            .is_some());
    }
}
