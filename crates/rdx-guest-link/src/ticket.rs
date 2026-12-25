//! The per-link usage ticket (`docs/superpowers/specs/2026-10-20-guest-billing-ticket.md`): the
//! plan issue's usage public key and its Ed25519 signature over one link id. Billing reads a
//! link only by its ticket, so the plan never leaves the host. `judge` reads none of this.

use std::fmt;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use ed25519_dalek::{Signer, SigningKey};
use rdx_guest::LinkId;

const DOMAIN: &[u8] = b"RDX-GUEST-TICKET/1\0";
const TICKET_BYTES: usize = 96;
/// A ticket's length as text: 96 bytes in base64url, which needs no padding.
pub(crate) const TICKET_TEXT: usize = 128;

/// Whether `text` has a ticket's form: 128 base64url characters. Only billing verifies the
/// signature; the splice keeps a ticket of this form with the host's seat and sends it on.
pub(crate) fn is_ticket(text: &str) -> bool {
    text.len() == TICKET_TEXT
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

/// The private half of one plan request's usage key, kept beside its plan for the plan's life.
pub struct UsageKey {
    key: SigningKey,
}

/// A ticket's text: 128 base64url characters, no padding.
#[derive(Clone, PartialEq, Eq)]
pub struct Ticket(String);

impl UsageKey {
    pub fn from_seed(seed: &[u8; 32]) -> Self {
        Self {
            key: SigningKey::from_bytes(seed),
        }
    }

    /// The public half as `issue-plan` takes it: base64url without padding, 43 characters.
    pub fn public_text(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.key.verifying_key().to_bytes())
    }

    /// The ticket of link `id`: the public key and its signature over the domain, the key and
    /// the raw id.
    pub fn ticket(&self, id: LinkId) -> Ticket {
        let public = self.key.verifying_key().to_bytes();
        let mut message = Vec::with_capacity(DOMAIN.len() + public.len() + 16);
        message.extend_from_slice(DOMAIN);
        message.extend_from_slice(&public);
        message.extend_from_slice(&id.as_bytes());
        let signature = self.key.sign(&message).to_bytes();
        let mut ticket = [0u8; TICKET_BYTES];
        ticket[..32].copy_from_slice(&public);
        ticket[32..].copy_from_slice(&signature);
        Ticket(URL_SAFE_NO_PAD.encode(ticket))
    }
}

impl Ticket {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Ticket {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("Ticket(..)")
    }
}

impl fmt::Debug for UsageKey {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("UsageKey(..)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The spec's vector, which `supabase/functions/_shared/ticket.test.ts` holds too: usage
    /// seed 32 bytes of 0x22, link id 16 bytes of 0x07.
    #[test]
    fn a_ticket_is_the_specs_bytes() {
        let key = UsageKey::from_seed(&[0x22; 32]);
        let id = LinkId::parse(b"A4DQOBYHA4DQOBYHA4DQOBYHA4").expect("the spec's id");
        assert_eq!(id.as_bytes(), [0x07; 16]);
        assert_eq!(
            key.public_text(),
            "oJql9HpnWYAv-VX43C0qFKXJnSO-l_hkEn_5ODRVpPA"
        );
        assert_eq!(
            key.ticket(id).as_str(),
            "oJql9HpnWYAv-VX43C0qFKXJnSO-l_hkEn_5ODRVpPAbNo-SlC3a8xVGFtbvdYiiLKKguO3MfrdLADBk2OgSpLMxNnxNqpOs9umP-D6UZRWlM1PzX-bXGzXSJXRyduYN"
        );
    }
}
