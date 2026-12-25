use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use rdx_guest::LinkId;
use zeroize::Zeroizing;

use crate::lane::{self, LaneProof, Nonce};

const DOMAIN: &[u8; 16] = b"RDX-RELAY-CLAIM\x01";

pub(crate) struct RelaySigner {
    key: SigningKey,
    generation: u64,
}

#[derive(Clone, Copy)]
pub(crate) struct RelayIdentity {
    pub(crate) public_key: [u8; 32],
    pub(crate) generation: u64,
}

pub(crate) struct RelayClaim {
    identity: RelayIdentity,
    signature: Signature,
}

impl RelaySigner {
    pub(crate) fn new() -> Result<Self, getrandom::Error> {
        let mut seed = Zeroizing::new([0; 32]);
        getrandom::getrandom(seed.as_mut())?;
        Ok(Self {
            key: SigningKey::from_bytes(&seed),
            generation: 0,
        })
    }

    /// The link's claim key, which the protected relay pins for its seat and binds a handout's
    /// route tickets to.
    pub(crate) fn public_key(&self) -> [u8; 32] {
        self.key.verifying_key().to_bytes()
    }

    pub(crate) fn next(&mut self, id: LinkId) -> Option<RelayClaim> {
        self.generation = self.generation.checked_add(1)?;
        let identity = RelayIdentity {
            public_key: self.key.verifying_key().to_bytes(),
            generation: self.generation,
        };
        Some(RelayClaim {
            signature: self.key.sign(&identity.message(id)),
            identity,
        })
    }

    /// The proof for the lane of link `id` that the splice offered with `nonce`, for the seat
    /// dialled with the claim of `generation` (§10.3 of
    /// `docs/superpowers/specs/2026-11-18-guest-datagram-lane-design.md`). The splice takes it
    /// once, and only for its host seat's current generation.
    pub(crate) fn lane_proof(&self, id: LinkId, generation: u64, nonce: &Nonce) -> LaneProof {
        let message = lane::proof_message(id, generation, nonce);
        LaneProof {
            generation,
            signature: self.key.sign(&message).to_bytes(),
        }
    }
}

impl RelayIdentity {
    fn message(self, id: LinkId) -> [u8; 72] {
        let mut bytes = [0; 72];
        bytes[..16].copy_from_slice(DOMAIN);
        bytes[16..32].copy_from_slice(&id.as_bytes());
        bytes[32..64].copy_from_slice(&self.public_key);
        bytes[64..].copy_from_slice(&self.generation.to_be_bytes());
        bytes
    }
}

impl RelayClaim {
    /// The generation this claim was signed with: the one its seat's lane proof must carry.
    pub(crate) fn generation(&self) -> u64 {
        self.identity.generation
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        if text.len() > 216 {
            return None;
        }
        let mut parts = text.split('.');
        if parts.next()? != "1" {
            return None;
        }
        let public_key = unhex(parts.next()?)?;
        let generation = parts.next()?;
        if generation.starts_with('0') || !generation.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let generation = generation.parse().ok()?;
        let signature = Signature::from_bytes(&unhex(parts.next()?)?);
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            identity: RelayIdentity {
                public_key,
                generation,
            },
            signature,
        })
    }

    pub(crate) fn verify(&self, id: LinkId) -> Option<RelayIdentity> {
        let key = VerifyingKey::from_bytes(&self.identity.public_key).ok()?;
        key.verify_strict(&self.identity.message(id), &self.signature)
            .ok()?;
        Some(self.identity)
    }

    pub(crate) fn text(&self) -> String {
        format!(
            "1.{}.{}.{}",
            hex(&self.identity.public_key),
            self.identity.generation,
            hex(&self.signature.to_bytes())
        )
    }
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    bytes
        .iter()
        .flat_map(|byte| {
            [
                DIGITS[(byte >> 4) as usize] as char,
                DIGITS[(byte & 15) as usize] as char,
            ]
        })
        .collect()
}

pub(crate) fn unhex<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != N * 2 {
        return None;
    }
    let digit = |byte| match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    };
    let mut bytes = [0; N];
    for (byte, pair) in bytes.iter_mut().zip(text.as_bytes().as_chunks::<2>().0) {
        *byte = digit(pair[0])? * 16 + digit(pair[1])?;
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The host signs §10.3's vector: the claim key of seed bytes 0xa0 to 0xbf has the spec's
    /// public key and gives the header the splice checks.
    #[test]
    fn the_signer_gives_the_lane_proof_of_the_vector() {
        let seed: [u8; 32] = std::array::from_fn(|index| 0xa0 + index as u8);
        let signer = RelaySigner {
            key: SigningKey::from_bytes(&seed),
            generation: 3,
        };
        let id = LinkId::parse(b"OBYXE43UOV3HO6DZPJ5XY7L6P4").unwrap();
        let nonce = Nonce::parse("gIGCg4SFhoeIiYqLjI2Oj5CRkpOUlZaXmJmam5ydnp8").unwrap();
        assert_eq!(
            hex(&signer.key.verifying_key().to_bytes()),
            "4fd099ccd47d7893dfe9ec24414ecb0d9b5420232aad30d91c465be33cbe65c4"
        );
        assert_eq!(
            signer.lane_proof(id, 3, &nonce).text(),
            concat!(
                "1.3.bd87976b7faeea10213f13c3618e9ec66db8bbac56f6bccacf50afa59be47a92",
                "46b4bac28308f58e59025fab9eb43521bb9138677e767e4141f7537fbce48f0e"
            )
        );
    }
}
