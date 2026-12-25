//! The id travels in the path so a splice can match the two dials without seeing the secret.

use std::{fmt, io};

use zeroize::Zeroizing;

use crate::text::{decode_exact, encode};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct LinkId([u8; 16]);

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct ShortId([u8; 4]);

impl LinkId {
    pub fn parse(text: &[u8]) -> Result<Self, LinkParseError> {
        let mut id = [0u8; 16];
        decode_exact(text, &mut id).map_err(|_| LinkParseError)?;
        Ok(Self(id))
    }

    pub fn text(self) -> String {
        encode(&self.0)
    }

    pub fn short(self) -> ShortId {
        let text = self.text();
        let mut bytes = [0u8; 4];
        bytes.copy_from_slice(&text.as_bytes()[..4]);
        ShortId(bytes)
    }

    pub fn as_bytes(self) -> [u8; 16] {
        self.0
    }

    /// Any 16 bytes are an id, as any id's text names 16 bytes: a route ticket carries the id
    /// raw (`rdx_guest_link::route`).
    pub fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }
}

impl ShortId {
    pub fn as_str(self) -> String {
        String::from_utf8(self.0.to_vec()).expect("a short id is base32")
    }
}

impl fmt::Debug for LinkId {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(&self.short().as_str())
    }
}

impl fmt::Display for ShortId {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(&self.as_str())
    }
}

pub struct GuestLink {
    id: LinkId,
    secret: Zeroizing<[u8; 32]>,
}

impl GuestLink {
    pub fn mint() -> io::Result<Self> {
        let mut id = Zeroizing::new([0u8; 16]);
        let mut secret = Zeroizing::new([0u8; 32]);
        getrandom::getrandom(id.as_mut()).map_err(|_| randomness())?;
        getrandom::getrandom(secret.as_mut()).map_err(|_| randomness())?;
        Ok(Self {
            id: LinkId::from_bytes(*id),
            secret,
        })
    }

    pub fn parse(id: &[u8], fragment: &[u8]) -> Result<Self, LinkParseError> {
        let id = LinkId::parse(id)?;
        let mut secret = Zeroizing::new([0u8; 32]);
        decode_exact(fragment, secret.as_mut()).map_err(|_| LinkParseError)?;
        Ok(Self { id, secret })
    }

    pub fn id(&self) -> LinkId {
        self.id
    }

    pub fn fragment(&self) -> Zeroizing<String> {
        Zeroizing::new(encode(self.secret.as_slice()))
    }

    pub(crate) fn secret(&self) -> &[u8; 32] {
        &self.secret
    }
}

impl fmt::Debug for GuestLink {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("GuestLink").field("id", &self.id).finish()
    }
}

/// Info is `rdx-guest/1 psk` followed by the raw id, so two links that shared a
/// secret would still not share a key.
#[derive(Clone)]
pub struct Psk(Zeroizing<[u8; 32]>);

impl Psk {
    pub fn of(link: &GuestLink) -> Self {
        let mut info = b"rdx-guest/1 psk".to_vec();
        info.extend_from_slice(&link.id().as_bytes());
        let mut key = Zeroizing::new([0u8; 32]);
        let derived = hkdf::Hkdf::<sha2::Sha256>::new(None, link.secret().as_slice());
        derived
            .expand(&info, key.as_mut())
            .expect("a 32-byte HKDF output fits SHA-256");
        Self(key)
    }

    pub(crate) fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Debug for Psk {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("Psk")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkParseError;

impl fmt::Display for LinkParseError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("invalid guest link")
    }
}

impl std::error::Error for LinkParseError {}

fn randomness() -> io::Error {
    io::Error::other("the system random source failed")
}
