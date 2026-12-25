//! `judge` never reads one.
//!
//! A plan is a bearer token for its life: it names its issuer's account (the holder) and its
//! end, not the host that may use it, so whoever holds the file may mint links on any host of
//! its channel until it ends. The issuer keeps that life short.

use std::{
    fmt,
    time::{Duration, SystemTime},
};

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use zeroize::Zeroizing;

use crate::UsageKey;

const MAGIC: &[u8] = b"RDX-GUEST-PLAN/1\0";
const HOLDER: usize = 16;
const BODY: usize = 17 + 1 + 8 + HOLDER;
const FILE: usize = BODY + 64;
const BUNDLE_MAGIC: &[u8] = b"RDX-GUEST-BUNDLE/1\0";
const SEED: usize = 32;
/// A plan bundle's length: 157 bytes.
const BUNDLE: usize = BUNDLE_MAGIC.len() + FILE + SEED;
/// The key this build's guest plans are signed with, compiled in; see `build.rs`.
const BUILT_IN_KEY: Option<&str> = option_env!("RDX_GUEST_PLAN_KEY");

const _: () = assert!(MAGIC.len() == 17);

/// The byte a plan carries for the channel it was issued for. A build accepts only its own,
/// and a build of any other channel accepts none.
pub(crate) fn channel_byte() -> Option<u8> {
    match rdx_protocol::CHANNEL {
        "development" => Some(1),
        "release" => Some(2),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanError {
    Rejected,
}

/// Why this build has no key to check plans with. Its `Display` is what the owner reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanKeyError {
    Missing,
    Unreadable,
    NoChannel,
}

impl fmt::Display for PlanKeyError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::Missing => rdx_words::guest::NO_PLAN_KEY,
            Self::Unreadable => rdx_words::guest::PLAN_KEY_UNREADABLE,
            Self::NoChannel => rdx_words::guest::NO_PLAN_CHANNEL,
        })
    }
}

impl std::error::Error for PlanKeyError {}

/// The plan issuer's public key this build was compiled with. Nothing read at run time
/// replaces it, and a build compiled without one refuses.
pub fn built_in_key() -> Result<VerifyingKey, PlanKeyError> {
    channel_byte().ok_or(PlanKeyError::NoChannel)?;
    let text = BUILT_IN_KEY.ok_or(PlanKeyError::Missing)?;
    if text.len() != 64 || !text.is_ascii() {
        return Err(PlanKeyError::Unreadable);
    }
    let mut bytes = [0u8; 32];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16)
            .map_err(|_| PlanKeyError::Unreadable)?;
    }
    VerifyingKey::from_bytes(&bytes).map_err(|_| PlanKeyError::Unreadable)
}

pub struct Plan {
    end: SystemTime,
}

impl Plan {
    /// Checks the form and this build's channel, then the signature.
    pub fn verify(bytes: &[u8], key: &VerifyingKey) -> Result<Self, PlanError> {
        let channel = channel_byte().ok_or(PlanError::Rejected)?;
        if bytes.len() != FILE || &bytes[..MAGIC.len()] != MAGIC || bytes[MAGIC.len()] != channel {
            return Err(PlanError::Rejected);
        }
        let signature = Signature::from_slice(&bytes[BODY..]).map_err(|_| PlanError::Rejected)?;
        key.verify_strict(&bytes[..BODY], &signature)
            .map_err(|_| PlanError::Rejected)?;
        let mut secs = [0u8; 8];
        secs.copy_from_slice(&bytes[MAGIC.len() + 1..MAGIC.len() + 1 + 8]);
        let end = SystemTime::UNIX_EPOCH
            .checked_add(Duration::from_secs(u64::from_be_bytes(secs)))
            .ok_or(PlanError::Rejected)?;
        Ok(Self { end })
    }

    pub fn end(&self) -> SystemTime {
        self.end
    }
}

/// Signs a plan for this build's channel. The issuer that serves accounts signs elsewhere;
/// this is for the development tool and the tests.
pub fn sign(
    end: SystemTime,
    holder: &[u8; HOLDER],
    key: &SigningKey,
) -> Result<Vec<u8>, PlanError> {
    let channel = channel_byte().ok_or(PlanError::Rejected)?;
    let secs = end
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(|_| PlanError::Rejected)?
        .as_secs();
    let mut body = Vec::with_capacity(BODY);
    body.extend_from_slice(MAGIC);
    body.push(channel);
    body.extend_from_slice(&secs.to_be_bytes());
    body.extend_from_slice(holder);
    let signature = key.sign(&body);
    body.extend_from_slice(&signature.to_bytes());
    Ok(body)
}

/// What `--plan` names: a bare plan file, which mints links billing knows nothing of, or a
/// plan bundle, the plan with the private half of the usage key it was issued for, whose links
/// carry a ticket. The bundle is `RDX-GUEST-BUNDLE/1\0`, the 106-byte plan and the 32-byte seed.
pub struct PlanFile<'a> {
    plan: &'a [u8],
    usage: Option<Zeroizing<[u8; SEED]>>,
}

impl<'a> PlanFile<'a> {
    /// Splits a bundle from its seed. Nothing is verified here: [`Plan::verify`] checks the plan.
    pub fn read(bytes: &'a [u8]) -> Result<Self, PlanError> {
        if bytes.len() == FILE {
            return Ok(Self {
                plan: bytes,
                usage: None,
            });
        }
        let rest = bytes
            .strip_prefix(BUNDLE_MAGIC)
            .filter(|rest| rest.len() == FILE + SEED)
            .ok_or(PlanError::Rejected)?;
        let (plan, seed) = rest.split_at(FILE);
        let mut usage = Zeroizing::new([0u8; SEED]);
        usage.copy_from_slice(seed);
        Ok(Self {
            plan,
            usage: Some(usage),
        })
    }

    pub fn plan(&self) -> &'a [u8] {
        self.plan
    }

    pub fn usage(&self) -> Option<UsageKey> {
        self.usage.as_deref().map(UsageKey::from_seed)
    }
}

/// A plan bundle of `plan` and the usage key's `seed`, for the development tool and the tests.
pub fn bundle(plan: &[u8], seed: &[u8; SEED]) -> Zeroizing<Vec<u8>> {
    let mut bytes = Zeroizing::new(Vec::with_capacity(BUNDLE));
    bytes.extend_from_slice(BUNDLE_MAGIC);
    bytes.extend_from_slice(plan);
    bytes.extend_from_slice(seed);
    bytes
}

impl fmt::Debug for Plan {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("Plan")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Seed 0x11, holder 0x07, end 2000000000, channel byte 1. Signed with WebCrypto Ed25519,
    /// not with dalek.
    const OUTSIDE: &str = "5244582d47554553542d504c414e2f310001000000007735940007070707070707070707070707070707db1944ada9d41f6ce234a6c120c8c5deb2084b4e66ae04f7337cf686fbbe6a505e08fb9381c4f4e3353349259510ee259b9ea492e3902e648928ade16fcebe04";

    #[test]
    fn a_plan_signed_outside_this_crate_verifies_on_its_channel_only() {
        let bytes = decode_hex(OUTSIDE);
        let key = SigningKey::from_bytes(&[0x11; 32]).verifying_key();
        let verified = Plan::verify(&bytes, &key);
        if rdx_protocol::CHANNEL == "development" {
            let plan = verified.expect("outside signature");
            assert_eq!(
                plan.end(),
                SystemTime::UNIX_EPOCH + Duration::from_secs(2_000_000_000)
            );
        } else {
            assert!(verified.is_err());
        }
    }

    /// Signed properly for every channel byte but this build's: only the channel refuses it.
    #[test]
    fn a_plan_for_another_channel_is_refused() {
        let key = SigningKey::from_bytes(&[0x11; 32]);
        let mine = channel_byte().expect("the tests build a channel with plans");
        let end = SystemTime::now() + Duration::from_secs(60);
        let good = sign(end, &[7; HOLDER], &key).expect("sign");
        assert!(Plan::verify(&good, &key.verifying_key()).is_ok());
        for other in (0..=u8::MAX).filter(|byte| *byte != mine) {
            let mut body = good[..BODY].to_vec();
            body[MAGIC.len()] = other;
            let signature = key.sign(&body);
            body.extend_from_slice(&signature.to_bytes());
            assert!(Plan::verify(&body, &key.verifying_key()).is_err());
        }
    }

    /// The test build is compiled without a key, as a build nobody gave one is.
    #[test]
    fn a_build_without_a_plan_key_has_none() {
        if BUILT_IN_KEY.is_none() {
            assert_eq!(built_in_key(), Err(PlanKeyError::Missing));
        }
    }

    /// A bundle gives back its plan and the usage key it carries; a bare plan carries none;
    /// anything else, a bundle cut short or a plan of another length among them, is refused
    /// before a signature is read.
    #[test]
    fn a_plan_file_is_a_bare_plan_or_a_bundle_with_its_usage_key() {
        let key = SigningKey::from_bytes(&[0x11; 32]);
        let plan = sign(
            SystemTime::now() + Duration::from_secs(60),
            &[7; HOLDER],
            &key,
        )
        .unwrap();
        let seed = [0x22; 32];
        let bundled = bundle(&plan, &seed);
        let read = PlanFile::read(&bundled).expect("a bundle");
        assert_eq!(read.plan(), plan.as_slice());
        let usage = read.usage().expect("its usage key");
        assert_eq!(
            usage.public_text(),
            UsageKey::from_seed(&seed).public_text()
        );
        let bare = PlanFile::read(&plan).expect("a bare plan");
        assert_eq!(bare.plan(), plan.as_slice());
        assert!(bare.usage().is_none());
        for refused in [
            &bundled[..bundled.len() - 1],
            &bundled[1..],
            &plan[..FILE - 1],
            &[],
        ] {
            assert!(PlanFile::read(refused).is_err(), "{} bytes", refused.len());
        }
    }

    fn decode_hex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&text[index..index + 2], 16).unwrap())
            .collect()
    }
}
