//! The app plan (`docs/app-plans.md`, "The app plan"): proof, signed with the guest plans'
//! key, that an account holds Standard or Unlimited until its end. Its magic differs from a
//! guest plan's, so neither file verifies as the other.
//!
//! `RDX-APP-PLAN/1\0` (15 bytes), the channel byte, the tier byte, the end in Unix seconds
//! (8 bytes, big-endian), the account's user id (16 bytes), then the Ed25519 signature over
//! the 41 bytes before it. 105 bytes in all.

use std::time::{Duration, SystemTime};

use ed25519_dalek::{Signature, VerifyingKey};

const MAGIC: &[u8] = b"RDX-APP-PLAN/1\0";
const HOLDER: usize = 16;
const BODY: usize = 15 + 1 + 1 + 8 + HOLDER;
pub(crate) const FILE: usize = BODY + 64;

const _: () = assert!(MAGIC.len() == 15);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Standard,
    Unlimited,
}

impl Tier {
    fn of(byte: u8) -> Option<Self> {
        match byte {
            1 => Some(Self::Standard),
            2 => Some(Self::Unlimited),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Standard => rdx_words::account::status::STANDARD,
            Self::Unlimited => rdx_words::account::status::UNLIMITED,
        }
    }
}

/// An app plan whose form, channel, tier and signature were checked. Whether it still holds
/// is its end's to say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPlan {
    tier: Tier,
    end: SystemTime,
    holder: [u8; HOLDER],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rejected;

/// The byte a plan carries for the channel it was issued for, as guest plans do. A build
/// accepts only its own, and a build of any other channel accepts none.
fn channel_byte() -> Option<u8> {
    match rdx_protocol::CHANNEL {
        "development" => Some(1),
        "release" => Some(2),
        _ => None,
    }
}

impl AppPlan {
    pub fn verify(bytes: &[u8], key: &VerifyingKey) -> Result<Self, Rejected> {
        let channel = channel_byte().ok_or(Rejected)?;
        if bytes.len() != FILE || &bytes[..MAGIC.len()] != MAGIC || bytes[MAGIC.len()] != channel {
            return Err(Rejected);
        }
        let tier = Tier::of(bytes[MAGIC.len() + 1]).ok_or(Rejected)?;
        let signature = Signature::from_slice(&bytes[BODY..]).map_err(|_| Rejected)?;
        key.verify_strict(&bytes[..BODY], &signature)
            .map_err(|_| Rejected)?;
        let at = MAGIC.len() + 2;
        let mut secs = [0u8; 8];
        secs.copy_from_slice(&bytes[at..at + 8]);
        let end = SystemTime::UNIX_EPOCH
            .checked_add(Duration::from_secs(u64::from_be_bytes(secs)))
            .ok_or(Rejected)?;
        let mut holder = [0u8; HOLDER];
        holder.copy_from_slice(&bytes[at + 8..BODY]);
        Ok(Self { tier, end, holder })
    }

    pub fn tier(&self) -> Tier {
        self.tier
    }

    pub fn end(&self) -> SystemTime {
        self.end
    }

    /// The account's user id, as the service's user id's 16 bytes.
    pub fn holder(&self) -> &[u8; HOLDER] {
        &self.holder
    }

    pub(crate) fn holds_at(&self, now: SystemTime) -> bool {
        self.end > now
    }
}
