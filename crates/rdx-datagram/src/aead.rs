//! ChaCha20-Poly1305 (RFC 8439) behind a small trait, so that one packet layer runs on `ring` where RDX Direct
//! links it and on RustCrypto where the guest page's wasm does. Both backends compute the same function: a packet
//! one seals, the other opens.

/// Key bytes.
pub const KEY_LEN: usize = 32;
/// Nonce bytes.
pub const NONCE_LEN: usize = 12;
/// Tag bytes.
pub const TAG_LEN: usize = 16;

/// One direction's ChaCha20-Poly1305 key, sealing and opening in place.
pub trait Aead: Sized {
    /// The cipher for `key`. The caller owns the key bytes and zeroizes them; a backend that keeps a copy zeroizes it
    /// when it drops, where its library lets it.
    fn new(key: &[u8; KEY_LEN]) -> Self;

    /// Encrypts `body` in place under `nonce`, authenticating `aad` with it, and returns the tag.
    fn seal_in_place(&self, nonce: &[u8; NONCE_LEN], aad: &[u8], body: &mut [u8]) -> [u8; TAG_LEN];

    /// Opens `sealed` (ciphertext followed by its tag) in place; the plaintext on success, None otherwise. On a
    /// failure the bytes of `sealed` may have changed.
    fn open_in_place<'a>(
        &self,
        nonce: &[u8; NONCE_LEN],
        aad: &[u8],
        sealed: &'a mut [u8],
    ) -> Option<&'a mut [u8]>;
}

#[cfg(feature = "ring")]
pub use self::ring_backend::Ring;
#[cfg(feature = "rustcrypto")]
pub use self::rustcrypto_backend::RustCrypto;

#[cfg(feature = "ring")]
mod ring_backend {
    use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};

    use super::{Aead, KEY_LEN, NONCE_LEN, TAG_LEN};

    /// `ring`'s ChaCha20-Poly1305. Its expanded key cannot be zeroized from outside.
    pub struct Ring(LessSafeKey);

    impl Aead for Ring {
        fn new(key: &[u8; KEY_LEN]) -> Self {
            let unbound = UnboundKey::new(&CHACHA20_POLY1305, key).expect("32-byte key");
            Self(LessSafeKey::new(unbound))
        }

        fn seal_in_place(
            &self,
            nonce: &[u8; NONCE_LEN],
            aad: &[u8],
            body: &mut [u8],
        ) -> [u8; TAG_LEN] {
            let tag = self
                .0
                .seal_in_place_separate_tag(
                    Nonce::assume_unique_for_key(*nonce),
                    Aad::from(aad),
                    body,
                )
                .expect("ChaCha20-Poly1305 sealing of a datagram-sized body");
            tag.as_ref().try_into().expect("16-byte tag")
        }

        fn open_in_place<'a>(
            &self,
            nonce: &[u8; NONCE_LEN],
            aad: &[u8],
            sealed: &'a mut [u8],
        ) -> Option<&'a mut [u8]> {
            self.0
                .open_in_place(Nonce::assume_unique_for_key(*nonce), Aad::from(aad), sealed)
                .ok()
        }
    }
}

#[cfg(feature = "rustcrypto")]
mod rustcrypto_backend {
    use chacha20poly1305::aead::{AeadInPlace, KeyInit};
    use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce, Tag};

    use super::{Aead, KEY_LEN, NONCE_LEN, TAG_LEN};

    /// RustCrypto's ChaCha20-Poly1305, which zeroizes its key when it drops.
    pub struct RustCrypto(ChaCha20Poly1305);

    impl Aead for RustCrypto {
        fn new(key: &[u8; KEY_LEN]) -> Self {
            Self(ChaCha20Poly1305::new(Key::from_slice(key)))
        }

        fn seal_in_place(
            &self,
            nonce: &[u8; NONCE_LEN],
            aad: &[u8],
            body: &mut [u8],
        ) -> [u8; TAG_LEN] {
            self.0
                .encrypt_in_place_detached(Nonce::from_slice(nonce), aad, body)
                .expect("ChaCha20-Poly1305 sealing of a datagram-sized body")
                .into()
        }

        fn open_in_place<'a>(
            &self,
            nonce: &[u8; NONCE_LEN],
            aad: &[u8],
            sealed: &'a mut [u8],
        ) -> Option<&'a mut [u8]> {
            let length = sealed.len().checked_sub(TAG_LEN)?;
            let (body, tag) = sealed.split_at_mut(length);
            self.0
                .decrypt_in_place_detached(
                    Nonce::from_slice(nonce),
                    aad,
                    body,
                    Tag::from_slice(tag),
                )
                .ok()?;
            Some(body)
        }
    }
}
