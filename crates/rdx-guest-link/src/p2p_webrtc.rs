//! Pure-Rust sans-I/O WebRTC DataChannel transport for browser direct P2P (issue #814 Phase 3B).
//!
//! Uses `str0m` + `dimpl` backed by the workspace's `ring` + `rcgen` crypto (zero OpenSSL, zero
//! `aws-lc-rs`). Only unreliable, unordered binary DataChannels (`"rdx-dg"`) are carried; SRTP is
//! never invoked on DataChannel-only sessions.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dimpl::crypto::{
    check_verify_scheme, Aad, ActiveKeyExchange, Buf, Cipher,
    CryptoProvider as DimplCryptoProvider, Dtls12CipherSuite, Dtls13CipherSuite, HashAlgorithm,
    HashContext, HashProvider, HmacProvider, KeyProvider, NamedGroup, Nonce, SecureRandom,
    SignatureAlgorithm, SignatureVerifier, SigningKey, SupportedDtls12CipherSuite,
    SupportedDtls13CipherSuite, SupportedKxGroup, TmpBuf,
};
use dimpl::{
    Config as DimplConfig, CryptoError as DimplCryptoError, CryptoOperation as DimplCryptoOp,
    Dtls as DimplDtls, DtlsCertificate as DtlsCert, Error as DimplError, Output as DimplOutput,
    ProtocolVersion,
};
use rcgen::{CertificateParams, KeyPair, PKCS_ECDSA_P256_SHA256};
use ring::aead::quic as ring_quic;
use ring::aead::{
    Aad as RingAad, LessSafeKey, Nonce as RingNonce, UnboundKey, AES_128_GCM, AES_256_GCM,
    CHACHA20_POLY1305,
};
use ring::agreement::{
    agree_ephemeral, EphemeralPrivateKey, UnparsedPublicKey as AgreementPublicKey, ECDH_P256,
    ECDH_P384, X25519,
};
use ring::digest::{self, Context as DigestContext, SHA256, SHA384};
use ring::hmac;
use ring::rand::{SecureRandom as RingSecureRandom, SystemRandom};
use ring::signature::{
    EcdsaKeyPair, EcdsaSigningAlgorithm, EcdsaVerificationAlgorithm,
    UnparsedPublicKey as VerifyPublicKey, ECDSA_P256_SHA256_ASN1, ECDSA_P256_SHA256_ASN1_SIGNING,
    ECDSA_P256_SHA384_ASN1, ECDSA_P384_SHA256_ASN1, ECDSA_P384_SHA384_ASN1,
    ECDSA_P384_SHA384_ASN1_SIGNING,
};
use str0m::change::SdpOffer;
use str0m::channel::ChannelId;
use str0m::crypto::dtls::{DtlsInstance, DtlsProvider, DtlsVersion};
use str0m::crypto::{
    AeadAes128GcmCipher, AeadAes256GcmCipher, Aes128CmSha1_80Cipher, CryptoError, CryptoProvider,
    Sha1HmacProvider, Sha256Provider, SrtpProvider, SupportedAeadAes128Gcm, SupportedAeadAes256Gcm,
    SupportedAes128CmSha1_80,
};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

/// Label of the unreliable, unordered browser-created DataChannel carrying RDX datagrams.
pub const WEBRTC_DATAGRAM_CHANNEL_LABEL: &str = "rdx-dg";

const MAX_UDP_PACKET: usize = 65_536;
const CMD_CHANNEL_CAP: usize = 512;
const RX_CHANNEL_CAP: usize = 512;
/// Target DTLS+SCTP MTU (`1260 - 48 DTLS - 40 SCTP = 1172 B >= 1148 B MAX_DATAGRAM`), fitting
/// every RDX datagram in a single unfragmented UDP packet while staying under IPv6's 1280 B MTU.
const WEBRTC_MTU_TARGET: usize = 1260;
const WEBRTC_MTU_WARN: usize = 1350;
/// Maximum bytes buffered inside `str0m` across outgoing SCTP data: sized at 1 MiB (down from
/// 2 MiB) so unthrottled 25–30 Mbps WAN bursts never silently drop inside `str0m::Channel::write`,
/// while production queueing is tightly capped at 32–128 KiB by `LaneLink::room_for_bdp` and
/// `Capacity` pacing + `carry_cap`.
const WEBRTC_SCTP_MAX_BUFFERED_BYTES: usize = 1024 * 1024;
/// Upper bound of the BDP-scaled WebRTC SCTP backpressure high-water mark (128 KiB, well below
/// `WEBRTC_SCTP_MAX_BUFFERED_BYTES` so `ch.write()` never silently drops shards).
pub(crate) const WEBRTC_BACKPRESSURE_HIGH_WATER_BYTES: usize = 128 * 1024;
/// Floor of the BDP-scaled WebRTC SCTP backpressure high-water mark (`clamp(0.25*pace*rtt, 32..128 KiB)`).
pub(crate) const WEBRTC_BACKPRESSURE_MIN_BYTES: usize = 32 * 1024;
/// Default WebRTC SCTP backpressure high-water mark when RTT is not yet measured (64 KiB).
pub(crate) const WEBRTC_BACKPRESSURE_DEFAULT_BYTES: usize = 64 * 1024;

/// Builds the production `str0m` [`RtcConfig`] for RDX browser Direct P2P sessions.
fn webrtc_rtc_config() -> RtcConfig {
    RtcConfig::new()
        .set_crypto_provider(Arc::new(ring_crypto_provider()))
        .set_mtu(WEBRTC_MTU_TARGET..=WEBRTC_MTU_WARN)
        .set_sctp_max_buffered_amount(WEBRTC_SCTP_MAX_BUFFERED_BYTES)
        .clear_codecs()
}

/// Errors returned by [`WebRtcP2pSession`].
#[derive(Debug)]
pub enum WebRtcP2pError {
    Io(std::io::Error),
    Rtc(String),
    InvalidSdp(String),
    InvalidCandidate(String),
    ChannelNotOpen,
    Closed,
}

impl fmt::Display for WebRtcP2pError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "WebRTC P2P I/O error: {err}"),
            Self::Rtc(msg) => write!(f, "WebRTC P2P engine error: {msg}"),
            Self::InvalidSdp(msg) => write!(f, "WebRTC P2P invalid SDP: {msg}"),
            Self::InvalidCandidate(msg) => write!(f, "WebRTC P2P invalid candidate: {msg}"),
            Self::ChannelNotOpen => f.write_str("WebRTC P2P data channel not open"),
            Self::Closed => f.write_str("WebRTC P2P session closed"),
        }
    }
}

impl std::error::Error for WebRtcP2pError {}

impl From<std::io::Error> for WebRtcP2pError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

// ============================================================================
// Ring + rcgen CryptoProvider for str0m + dimpl (zero OpenSSL / aws-lc-rs)
// ============================================================================

/// Builds a pure-`ring` + `rcgen` [`CryptoProvider`] for [`str0m::RtcConfig::set_crypto_provider`].
///
/// Supports DTLS 1.2 (`ECDHE_ECDSA_AES128_GCM_SHA256`, `ECDHE_ECDSA_AES256_GCM_SHA384`,
/// `ECDHE_ECDSA_CHACHA20_POLY1305_SHA256`), DTLS 1.3 (`TLS_CHACHA20_POLY1305_SHA256`), ECDHE
/// (X25519, P-256, P-384), ECDSA P-256/P-384, STUN HMAC-SHA1, and SHA-256 fingerprints. SRTP is
/// intentionally unsupported because RDX browser P2P only carries DataChannels.
pub fn ring_crypto_provider() -> CryptoProvider {
    CryptoProvider {
        srtp_provider: &UNSUPPORTED_SRTP_PROVIDER,
        sha1_hmac_provider: &RING_SHA1_HMAC,
        sha256_provider: &RING_SHA256,
        dtls_provider: &RING_DTLS_PROVIDER,
    }
}

/// Builds the underlying `dimpl` [`DimplCryptoProvider`] backed by `ring`.
pub fn dimpl_ring_provider() -> DimplCryptoProvider {
    DimplCryptoProvider {
        kx_groups: RING_KX_GROUPS,
        signature_verification: &RING_SIGNATURE_VERIFIER,
        key_provider: &RING_KEY_PROVIDER,
        secure_random: &RING_SECURE_RANDOM,
        hash_provider: &RING_HASH_PROVIDER,
        hmac_provider: &RING_HMAC_PROVIDER,
        cipher_suites: RING_DTLS12_SUITES,
        dtls13_cipher_suites: RING_DTLS13_SUITES,
    }
}

// --- SHA-1 HMAC (STUN) & SHA-256 (fingerprints) ---

#[derive(Debug)]
struct RingSha1Hmac;

impl Sha1HmacProvider for RingSha1Hmac {
    fn sha1_hmac(&self, key: &[u8], payloads: &[&[u8]]) -> [u8; 20] {
        let hmac_key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, key);
        let mut ctx = hmac::Context::with_key(&hmac_key);
        for part in payloads {
            ctx.update(part);
        }
        let tag = ctx.sign();
        let mut out = [0u8; 20];
        out.copy_from_slice(tag.as_ref());
        out
    }
}

#[derive(Debug)]
struct RingSha256;

impl Sha256Provider for RingSha256 {
    fn sha256(&self, data: &[u8]) -> [u8; 32] {
        let digest = digest::digest(&SHA256, data);
        let mut out = [0u8; 32];
        out.copy_from_slice(digest.as_ref());
        out
    }
}

static RING_SHA1_HMAC: RingSha1Hmac = RingSha1Hmac;
static RING_SHA256: RingSha256 = RingSha256;

// --- Minimal SRTP stub (DataChannel-only never encrypts/decrypts RTP/RTCP) ---

#[derive(Debug)]
struct UnsupportedSrtpCipher;

impl Aes128CmSha1_80Cipher for UnsupportedSrtpCipher {
    fn encrypt(&mut self, _: &[u8; 16], _: &[u8], _: &mut [u8]) -> Result<(), CryptoError> {
        Err(CryptoError::Other(
            "SRTP is unused on DataChannel-only WebRTC P2P".into(),
        ))
    }

    fn decrypt(&mut self, _: &[u8; 16], _: &[u8], _: &mut [u8]) -> Result<(), CryptoError> {
        Err(CryptoError::Other(
            "SRTP is unused on DataChannel-only WebRTC P2P".into(),
        ))
    }
}

impl AeadAes128GcmCipher for UnsupportedSrtpCipher {
    fn encrypt(
        &mut self,
        _: &[u8; 12],
        _: &[u8],
        _: &[u8],
        _: &mut [u8],
    ) -> Result<(), CryptoError> {
        Err(CryptoError::Other(
            "SRTP is unused on DataChannel-only WebRTC P2P".into(),
        ))
    }

    fn decrypt(
        &mut self,
        _: &[u8; 12],
        _: &[&[u8]],
        _: &[u8],
        _: &mut [u8],
    ) -> Result<usize, CryptoError> {
        Err(CryptoError::Other(
            "SRTP is unused on DataChannel-only WebRTC P2P".into(),
        ))
    }
}

impl AeadAes256GcmCipher for UnsupportedSrtpCipher {
    fn encrypt(
        &mut self,
        _: &[u8; 12],
        _: &[u8],
        _: &[u8],
        _: &mut [u8],
    ) -> Result<(), CryptoError> {
        Err(CryptoError::Other(
            "SRTP is unused on DataChannel-only WebRTC P2P".into(),
        ))
    }

    fn decrypt(
        &mut self,
        _: &[u8; 12],
        _: &[&[u8]],
        _: &[u8],
        _: &mut [u8],
    ) -> Result<usize, CryptoError> {
        Err(CryptoError::Other(
            "SRTP is unused on DataChannel-only WebRTC P2P".into(),
        ))
    }
}

#[derive(Debug)]
struct UnsupportedSrtpFactory;

impl SupportedAes128CmSha1_80 for UnsupportedSrtpFactory {
    fn create_cipher(&self, _key: [u8; 16], _encrypt: bool) -> Box<dyn Aes128CmSha1_80Cipher> {
        Box::new(UnsupportedSrtpCipher)
    }
}

impl SupportedAeadAes128Gcm for UnsupportedSrtpFactory {
    fn create_cipher(&self, _key: [u8; 16], _encrypt: bool) -> Box<dyn AeadAes128GcmCipher> {
        Box::new(UnsupportedSrtpCipher)
    }
}

impl SupportedAeadAes256Gcm for UnsupportedSrtpFactory {
    fn create_cipher(&self, _key: [u8; 32], _encrypt: bool) -> Box<dyn AeadAes256GcmCipher> {
        Box::new(UnsupportedSrtpCipher)
    }
}

#[derive(Debug)]
struct UnsupportedSrtpProvider;

impl SrtpProvider for UnsupportedSrtpProvider {
    fn aes_128_cm_sha1_80(&self) -> &'static dyn SupportedAes128CmSha1_80 {
        &UNSUPPORTED_SRTP_FACTORY
    }

    fn aead_aes_128_gcm(&self) -> &'static dyn SupportedAeadAes128Gcm {
        &UNSUPPORTED_SRTP_FACTORY
    }

    fn aead_aes_256_gcm(&self) -> &'static dyn SupportedAeadAes256Gcm {
        &UNSUPPORTED_SRTP_FACTORY
    }

    fn srtp_aes_128_ecb_round(&self, _key: &[u8], _input: &[u8], output: &mut [u8]) {
        output.fill(0);
    }

    fn srtp_aes_256_ecb_round(&self, _key: &[u8], _input: &[u8], output: &mut [u8]) {
        output.fill(0);
    }
}

static UNSUPPORTED_SRTP_FACTORY: UnsupportedSrtpFactory = UnsupportedSrtpFactory;
static UNSUPPORTED_SRTP_PROVIDER: UnsupportedSrtpProvider = UnsupportedSrtpProvider;

// --- dimpl Cipher Suites (ring AEAD) ---

struct RingAeadCipher {
    key: LessSafeKey,
}

impl fmt::Debug for RingAeadCipher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RingAeadCipher").finish_non_exhaustive()
    }
}

impl RingAeadCipher {
    fn new_aes_gcm(key: &[u8]) -> Result<Self, DimplCryptoError> {
        let alg = match key.len() {
            16 => &AES_128_GCM,
            32 => &AES_256_GCM,
            actual => {
                return Err(DimplCryptoError::InvalidAesGcmKeySize {
                    actual: u16::try_from(actual).unwrap_or(u16::MAX),
                });
            }
        };
        let unbound = UnboundKey::new(alg, key)
            .map_err(|_| DimplCryptoError::OperationFailed(DimplCryptoOp::CreateCipher))?;
        Ok(Self {
            key: LessSafeKey::new(unbound),
        })
    }

    fn new_chacha20(key: &[u8]) -> Result<Self, DimplCryptoError> {
        if key.len() != 32 {
            return Err(DimplCryptoError::InvalidChacha20Poly1305KeySize {
                actual: u16::try_from(key.len()).unwrap_or(u16::MAX),
            });
        }
        let unbound = UnboundKey::new(&CHACHA20_POLY1305, key)
            .map_err(|_| DimplCryptoError::OperationFailed(DimplCryptoOp::CreateCipher))?;
        Ok(Self {
            key: LessSafeKey::new(unbound),
        })
    }
}

impl Cipher for RingAeadCipher {
    fn encrypt(
        &mut self,
        plaintext: &mut Buf,
        aad: Aad,
        nonce: Nonce,
    ) -> Result<(), DimplCryptoError> {
        let ring_nonce = RingNonce::try_assume_unique_for_key(&nonce)
            .map_err(|_| DimplCryptoError::InvalidNonce)?;
        let ring_aad = RingAad::from(&aad[..]);
        self.key
            .seal_in_place_append_tag(ring_nonce, ring_aad, plaintext)
            .map_err(|_| DimplCryptoError::OperationFailed(DimplCryptoOp::Encrypt))?;
        Ok(())
    }

    fn decrypt(
        &mut self,
        ciphertext: &mut TmpBuf,
        aad: Aad,
        nonce: Nonce,
    ) -> Result<(), DimplCryptoError> {
        if ciphertext.len() < 16 {
            return Err(DimplCryptoError::CiphertextTooShort {
                minimum: 16,
                actual: ciphertext.len() as u8,
            });
        }
        let ring_nonce = RingNonce::try_assume_unique_for_key(&nonce)
            .map_err(|_| DimplCryptoError::InvalidNonce)?;
        let ring_aad = RingAad::from(&aad[..]);
        let plain_len = self
            .key
            .open_in_place(ring_nonce, ring_aad, ciphertext.as_mut())
            .map_err(|_| DimplCryptoError::OperationFailed(DimplCryptoOp::Decrypt))?
            .len();
        ciphertext.truncate(plain_len);
        Ok(())
    }
}

#[derive(Debug)]
struct Aes128GcmSha256;

impl SupportedDtls12CipherSuite for Aes128GcmSha256 {
    fn suite(&self) -> Dtls12CipherSuite {
        Dtls12CipherSuite::ECDHE_ECDSA_AES128_GCM_SHA256
    }
    fn hash_algorithm(&self) -> HashAlgorithm {
        HashAlgorithm::SHA256
    }
    fn key_lengths(&self) -> (usize, usize, usize) {
        (0, 16, 4)
    }
    fn explicit_nonce_len(&self) -> usize {
        8
    }
    fn tag_len(&self) -> usize {
        16
    }
    fn create_cipher(&self, key: &[u8]) -> Result<Box<dyn Cipher>, DimplCryptoError> {
        Ok(Box::new(RingAeadCipher::new_aes_gcm(key)?))
    }
}

#[derive(Debug)]
struct Aes256GcmSha384;

impl SupportedDtls12CipherSuite for Aes256GcmSha384 {
    fn suite(&self) -> Dtls12CipherSuite {
        Dtls12CipherSuite::ECDHE_ECDSA_AES256_GCM_SHA384
    }
    fn hash_algorithm(&self) -> HashAlgorithm {
        HashAlgorithm::SHA384
    }
    fn key_lengths(&self) -> (usize, usize, usize) {
        (0, 32, 4)
    }
    fn explicit_nonce_len(&self) -> usize {
        8
    }
    fn tag_len(&self) -> usize {
        16
    }
    fn create_cipher(&self, key: &[u8]) -> Result<Box<dyn Cipher>, DimplCryptoError> {
        Ok(Box::new(RingAeadCipher::new_aes_gcm(key)?))
    }
}

#[derive(Debug)]
struct ChaCha20Poly1305Sha256;

impl SupportedDtls12CipherSuite for ChaCha20Poly1305Sha256 {
    fn suite(&self) -> Dtls12CipherSuite {
        Dtls12CipherSuite::ECDHE_ECDSA_CHACHA20_POLY1305_SHA256
    }
    fn hash_algorithm(&self) -> HashAlgorithm {
        HashAlgorithm::SHA256
    }
    fn key_lengths(&self) -> (usize, usize, usize) {
        (0, 32, 12)
    }
    fn explicit_nonce_len(&self) -> usize {
        0
    }
    fn tag_len(&self) -> usize {
        16
    }
    fn create_cipher(&self, key: &[u8]) -> Result<Box<dyn Cipher>, DimplCryptoError> {
        Ok(Box::new(RingAeadCipher::new_chacha20(key)?))
    }
}

#[derive(Debug)]
struct Tls13ChaCha20Poly1305Sha256;

impl SupportedDtls13CipherSuite for Tls13ChaCha20Poly1305Sha256 {
    fn suite(&self) -> Dtls13CipherSuite {
        Dtls13CipherSuite::CHACHA20_POLY1305_SHA256
    }
    fn hash_algorithm(&self) -> HashAlgorithm {
        HashAlgorithm::SHA256
    }
    fn key_len(&self) -> usize {
        32
    }
    fn iv_len(&self) -> usize {
        12
    }
    fn tag_len(&self) -> usize {
        16
    }
    fn create_cipher(&self, key: &[u8]) -> Result<Box<dyn Cipher>, DimplCryptoError> {
        Ok(Box::new(RingAeadCipher::new_chacha20(key)?))
    }
    fn encrypt_sn(&self, sn_key: &[u8], sample: &[u8; 16]) -> [u8; 16] {
        let hp_key = ring_quic::HeaderProtectionKey::new(&ring_quic::CHACHA20, sn_key)
            .expect("32-byte ChaCha20 header protection key");
        let mask = hp_key
            .new_mask(sample)
            .expect("16-byte header protection sample");
        let mut out = [0u8; 16];
        out[..5].copy_from_slice(&mask);
        out
    }
}

static DTLS12_AES_128_GCM: Aes128GcmSha256 = Aes128GcmSha256;
static DTLS12_AES_256_GCM: Aes256GcmSha384 = Aes256GcmSha384;
static DTLS12_CHACHA20: ChaCha20Poly1305Sha256 = ChaCha20Poly1305Sha256;
static DTLS13_CHACHA20: Tls13ChaCha20Poly1305Sha256 = Tls13ChaCha20Poly1305Sha256;

static RING_DTLS12_SUITES: &[&dyn SupportedDtls12CipherSuite] =
    &[&DTLS12_AES_128_GCM, &DTLS12_AES_256_GCM, &DTLS12_CHACHA20];
static RING_DTLS13_SUITES: &[&dyn SupportedDtls13CipherSuite] = &[&DTLS13_CHACHA20];

// --- dimpl Key Exchange Groups (ring X25519 / P-256 / P-384) ---

struct RingKxExchange {
    group: NamedGroup,
    private_key: EphemeralPrivateKey,
    public_key: Buf,
}

impl fmt::Debug for RingKxExchange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RingKxExchange")
            .field("group", &self.group)
            .field("public_key_len", &self.public_key.len())
            .finish_non_exhaustive()
    }
}

impl RingKxExchange {
    fn algorithm_for(
        group: NamedGroup,
    ) -> Result<&'static ring::agreement::Algorithm, DimplCryptoError> {
        match group {
            NamedGroup::X25519 => Ok(&X25519),
            NamedGroup::Secp256r1 => Ok(&ECDH_P256),
            NamedGroup::Secp384r1 => Ok(&ECDH_P384),
            _ => Err(DimplCryptoError::UnsupportedKeyExchangeGroup(group)),
        }
    }

    fn start(group: NamedGroup, mut buf: Buf) -> Result<Self, DimplCryptoError> {
        let alg = Self::algorithm_for(group)?;
        let rng = SystemRandom::new();
        let private_key = EphemeralPrivateKey::generate(alg, &rng)
            .map_err(|_| DimplCryptoError::OperationFailed(DimplCryptoOp::GenerateEphemeralKey))?;
        let pk = private_key
            .compute_public_key()
            .map_err(|_| DimplCryptoError::OperationFailed(DimplCryptoOp::ComputePublicKey))?;
        buf.clear();
        buf.extend_from_slice(pk.as_ref());
        Ok(Self {
            group,
            private_key,
            public_key: buf,
        })
    }
}

impl ActiveKeyExchange for RingKxExchange {
    fn pub_key(&self) -> &[u8] {
        &self.public_key
    }

    fn complete(self: Box<Self>, peer_pub: &[u8], out: &mut Buf) -> Result<(), DimplCryptoError> {
        let alg = Self::algorithm_for(self.group)?;
        let peer_key = AgreementPublicKey::new(alg, peer_pub);
        agree_ephemeral(self.private_key, &peer_key, |secret| {
            out.clear();
            out.extend_from_slice(secret);
        })
        .map_err(|_| DimplCryptoError::InvalidPublicKey(self.group))
    }

    fn group(&self) -> NamedGroup {
        self.group
    }
}

#[derive(Debug)]
struct RingKxGroup(NamedGroup);

impl SupportedKxGroup for RingKxGroup {
    fn name(&self) -> NamedGroup {
        self.0
    }

    fn start_exchange(&self, buf: Buf) -> Result<Box<dyn ActiveKeyExchange>, DimplCryptoError> {
        Ok(Box::new(RingKxExchange::start(self.0, buf)?))
    }
}

static KX_X25519: RingKxGroup = RingKxGroup(NamedGroup::X25519);
static KX_P256: RingKxGroup = RingKxGroup(NamedGroup::Secp256r1);
static KX_P384: RingKxGroup = RingKxGroup(NamedGroup::Secp384r1);
static RING_KX_GROUPS: &[&dyn SupportedKxGroup] = &[&KX_X25519, &KX_P256, &KX_P384];

// --- dimpl Hash, HMAC & SecureRandom (ring) ---

struct RingHashContext {
    ctx: DigestContext,
}

impl fmt::Debug for RingHashContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RingHashContext").finish_non_exhaustive()
    }
}

impl HashContext for RingHashContext {
    fn update(&mut self, data: &[u8]) {
        self.ctx.update(data);
    }

    fn clone_and_finalize(&self, out: &mut Buf) {
        let digest = self.ctx.clone().finish();
        out.clear();
        out.extend_from_slice(digest.as_ref());
    }
}

#[derive(Debug)]
struct RingHashProvider;

impl HashProvider for RingHashProvider {
    fn create_hash(&self, algorithm: HashAlgorithm) -> Box<dyn HashContext> {
        let alg = match algorithm {
            HashAlgorithm::SHA256 => &SHA256,
            HashAlgorithm::SHA384 => &SHA384,
            other => panic!("unsupported DTLS hash algorithm: {other:?}"),
        };
        Box::new(RingHashContext {
            ctx: DigestContext::new(alg),
        })
    }
}

#[derive(Debug)]
struct RingHmacProvider;

impl HmacProvider for RingHmacProvider {
    fn hmac(
        &self,
        hash: HashAlgorithm,
        key: &[u8],
        data: &[u8],
        out: &mut [u8],
    ) -> Result<usize, DimplCryptoError> {
        let alg = match hash {
            HashAlgorithm::SHA256 => hmac::HMAC_SHA256,
            HashAlgorithm::SHA384 => hmac::HMAC_SHA384,
            _ => return Err(DimplCryptoError::UnsupportedHmacHash(hash)),
        };
        let hmac_key = hmac::Key::new(alg, key);
        let tag = hmac::sign(&hmac_key, data);
        let bytes = tag.as_ref();
        if out.len() < bytes.len() {
            return Err(DimplCryptoError::OperationFailed(
                DimplCryptoOp::ComputeHmac,
            ));
        }
        out[..bytes.len()].copy_from_slice(bytes);
        Ok(bytes.len())
    }
}

#[derive(Debug)]
struct RingSecureRandomProvider;

impl SecureRandom for RingSecureRandomProvider {
    fn fill(&self, buf: &mut [u8]) -> Result<(), DimplCryptoError> {
        SystemRandom::new()
            .fill(buf)
            .map_err(|_| DimplCryptoError::OperationFailed(DimplCryptoOp::FillRandom))
    }
}

static RING_HASH_PROVIDER: RingHashProvider = RingHashProvider;
static RING_HMAC_PROVIDER: RingHmacProvider = RingHmacProvider;
static RING_SECURE_RANDOM: RingSecureRandomProvider = RingSecureRandomProvider;

// --- dimpl Signing & X.509 SPKI Verification (ring) ---

struct RingSigningKey {
    key_pair: EcdsaKeyPair,
    alg: &'static EcdsaSigningAlgorithm,
}

impl fmt::Debug for RingSigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RingSigningKey")
            .field("alg", &self.alg)
            .finish_non_exhaustive()
    }
}

impl SigningKey for RingSigningKey {
    fn sign(
        &mut self,
        data: &[u8],
        hash_alg: HashAlgorithm,
        out: &mut Buf,
    ) -> Result<(), DimplCryptoError> {
        let key_hash = self.hash_algorithm();
        if hash_alg != key_hash {
            return Err(DimplCryptoError::SigningKeyHashMismatch {
                key_hash,
                requested: hash_alg,
            });
        }
        let rng = SystemRandom::new();
        let sig = self
            .key_pair
            .sign(&rng, data)
            .map_err(|_| DimplCryptoError::OperationFailed(DimplCryptoOp::Sign))?;
        out.clear();
        out.extend_from_slice(sig.as_ref());
        Ok(())
    }

    fn algorithm(&self) -> SignatureAlgorithm {
        SignatureAlgorithm::ECDSA
    }

    fn hash_algorithm(&self) -> HashAlgorithm {
        if self.alg == &ECDSA_P256_SHA256_ASN1_SIGNING {
            HashAlgorithm::SHA256
        } else {
            HashAlgorithm::SHA384
        }
    }

    fn supported_hash_algorithms(&self) -> &[HashAlgorithm] {
        if self.alg == &ECDSA_P256_SHA256_ASN1_SIGNING {
            &[HashAlgorithm::SHA256]
        } else {
            &[HashAlgorithm::SHA384]
        }
    }
}

#[derive(Debug)]
struct RingKeyProvider;

impl KeyProvider for RingKeyProvider {
    fn load_private_key(&self, key_der: &[u8]) -> Result<Box<dyn SigningKey>, DimplCryptoError> {
        let rng = SystemRandom::new();
        if let Ok(key_pair) =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, key_der, &rng)
        {
            return Ok(Box::new(RingSigningKey {
                key_pair,
                alg: &ECDSA_P256_SHA256_ASN1_SIGNING,
            }));
        }
        if let Ok(key_pair) =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P384_SHA384_ASN1_SIGNING, key_der, &rng)
        {
            return Ok(Box::new(RingSigningKey {
                key_pair,
                alg: &ECDSA_P384_SHA384_ASN1_SIGNING,
            }));
        }
        Err(DimplCryptoError::InvalidPrivateKey)
    }
}

/// DER-encoded OID value for `id-ecPublicKey` (`1.2.840.10045.2.1`).
const OID_EC_PUBLIC_KEY: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01];
/// DER-encoded OID value for `secp256r1` / `prime256v1` (`1.2.840.10045.3.1.7`).
const OID_SECP256R1: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07];
/// DER-encoded OID value for `secp384r1` (`1.3.132.0.34`).
const OID_SECP384R1: &[u8] = &[0x2B, 0x81, 0x04, 0x00, 0x22];

/// Reads one ASN.1 DER TLV `(tag, value, rest)`.
fn read_der_tlv(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let tag = *input.first()?;
    let len_byte = *input.get(1)?;
    let (len, header_len): (usize, usize) = if len_byte < 0x80 {
        (usize::from(len_byte), 2)
    } else if len_byte == 0x81 {
        let l = usize::from(*input.get(2)?);
        if l < 0x80 {
            return None;
        }
        (l, 3)
    } else if len_byte == 0x82 {
        let l = usize::from(u16::from_be_bytes([*input.get(2)?, *input.get(3)?]));
        if l < 0x100 {
            return None;
        }
        (l, 4)
    } else if len_byte == 0x83 {
        let l = (usize::from(*input.get(2)?) << 16)
            | (usize::from(*input.get(3)?) << 8)
            | usize::from(*input.get(4)?);
        if l < 0x10000 {
            return None;
        }
        (l, 5)
    } else {
        return None;
    };
    let end = header_len.checked_add(len)?;
    let value = input.get(header_len..end)?;
    let rest = input.get(end..)?;
    Some((tag, value, rest))
}

/// Extracts `(NamedGroup, uncompressed_ec_pubkey_bytes)` from a DER X.509 certificate's
/// `SubjectPublicKeyInfo`, validating the 3-TLV outer `Certificate` structure and ASN.1 tags.
fn extract_ec_spki(cert_der: &[u8]) -> Result<(NamedGroup, &[u8]), DimplCryptoError> {
    let (tag, cert_seq, trailing) =
        read_der_tlv(cert_der).ok_or(DimplCryptoError::CertificateParseFailed)?;
    if tag != 0x30 || !trailing.is_empty() {
        return Err(DimplCryptoError::CertificateParseFailed);
    }
    let (tbs_tag, mut tbs, after_tbs) =
        read_der_tlv(cert_seq).ok_or(DimplCryptoError::CertificateParseFailed)?;
    if tbs_tag != 0x30 {
        return Err(DimplCryptoError::CertificateParseFailed);
    }
    let (sig_alg_tag, _, after_sig_alg) =
        read_der_tlv(after_tbs).ok_or(DimplCryptoError::CertificateParseFailed)?;
    if sig_alg_tag != 0x30 {
        return Err(DimplCryptoError::CertificateParseFailed);
    }
    let (sig_val_tag, sig_bits, cert_rest) =
        read_der_tlv(after_sig_alg).ok_or(DimplCryptoError::CertificateParseFailed)?;
    if sig_val_tag != 0x03 || !cert_rest.is_empty() || sig_bits.is_empty() || sig_bits[0] > 7 {
        return Err(DimplCryptoError::CertificateParseFailed);
    }

    // Optional [0] EXPLICIT version (INTEGER inside tag 0xA0)
    if tbs.first() == Some(&0xA0) {
        let (_, ver_inner, rest) =
            read_der_tlv(tbs).ok_or(DimplCryptoError::CertificateParseFailed)?;
        let (ver_tag, ver_val, ver_rest) =
            read_der_tlv(ver_inner).ok_or(DimplCryptoError::CertificateParseFailed)?;
        if ver_tag != 0x02 || ver_val.is_empty() || !ver_rest.is_empty() {
            return Err(DimplCryptoError::CertificateParseFailed);
        }
        tbs = rest;
    }
    // Validate tags of serialNumber (INTEGER), signature (SEQUENCE), issuer (SEQUENCE),
    // validity (SEQUENCE), and subject (SEQUENCE).
    for expected_tag in [0x02u8, 0x30, 0x30, 0x30, 0x30] {
        let (field_tag, _, rest) =
            read_der_tlv(tbs).ok_or(DimplCryptoError::CertificateParseFailed)?;
        if field_tag != expected_tag {
            return Err(DimplCryptoError::CertificateParseFailed);
        }
        tbs = rest;
    }
    let (spki_tag, spki, mut tbs_tail) =
        read_der_tlv(tbs).ok_or(DimplCryptoError::CertificateParseFailed)?;
    if spki_tag != 0x30 {
        return Err(DimplCryptoError::CertificateParseFailed);
    }
    // Validate optional trailing TBSCertificate fields ([1], [2], [3]) cleanly with no garbage.
    let mut last_opt = 0u8;
    while !tbs_tail.is_empty() {
        let (opt_tag, _, rest) =
            read_der_tlv(tbs_tail).ok_or(DimplCryptoError::CertificateParseFailed)?;
        let order = match opt_tag {
            0x81 => 1,
            0x82 => 2,
            0xA3 => 3,
            _ => return Err(DimplCryptoError::CertificateParseFailed),
        };
        if order <= last_opt {
            return Err(DimplCryptoError::CertificateParseFailed);
        }
        last_opt = order;
        tbs_tail = rest;
    }
    let (alg_tag, alg_seq, spki_rest) =
        read_der_tlv(spki).ok_or(DimplCryptoError::CertificateParseFailed)?;
    if alg_tag != 0x30 {
        return Err(DimplCryptoError::CertificateParseFailed);
    }
    let (oid_tag, alg_oid, alg_rest) =
        read_der_tlv(alg_seq).ok_or(DimplCryptoError::CertificateParseFailed)?;
    if oid_tag != 0x06 || alg_oid != OID_EC_PUBLIC_KEY {
        return Err(DimplCryptoError::UnsupportedPublicKeyAlgorithm);
    }
    let (param_tag, curve_oid, param_rest) =
        read_der_tlv(alg_rest).ok_or(DimplCryptoError::MissingEcCurveParameter)?;
    if param_tag != 0x06 || !param_rest.is_empty() {
        return Err(DimplCryptoError::InvalidEcCurveParameter);
    }
    let group = match curve_oid {
        OID_SECP256R1 => NamedGroup::Secp256r1,
        OID_SECP384R1 => NamedGroup::Secp384r1,
        _ => return Err(DimplCryptoError::UnsupportedEcCurve),
    };
    let (pk_tag, pk_bits, pk_rest) =
        read_der_tlv(spki_rest).ok_or(DimplCryptoError::InvalidSubjectPublicKey)?;
    if pk_tag != 0x03 || !pk_rest.is_empty() || pk_bits.len() < 2 || pk_bits[0] != 0 {
        return Err(DimplCryptoError::InvalidSubjectPublicKey);
    }
    Ok((group, &pk_bits[1..]))
}

#[derive(Debug)]
struct RingSignatureVerifier;

impl SignatureVerifier for RingSignatureVerifier {
    fn verify_signature(
        &self,
        cert_der: &[u8],
        data: &[u8],
        signature: &[u8],
        hash_alg: HashAlgorithm,
        sig_alg: SignatureAlgorithm,
    ) -> Result<(), DimplCryptoError> {
        if sig_alg != SignatureAlgorithm::ECDSA {
            return Err(DimplCryptoError::UnsupportedSignatureAlgorithm(sig_alg));
        }
        let (group, pubkey_bytes) = extract_ec_spki(cert_der)?;
        check_verify_scheme(sig_alg, hash_alg, group)?;
        let alg: &'static EcdsaVerificationAlgorithm = match (group, hash_alg) {
            (NamedGroup::Secp256r1, HashAlgorithm::SHA256) => &ECDSA_P256_SHA256_ASN1,
            (NamedGroup::Secp256r1, HashAlgorithm::SHA384) => &ECDSA_P256_SHA384_ASN1,
            (NamedGroup::Secp384r1, HashAlgorithm::SHA256) => &ECDSA_P384_SHA256_ASN1,
            (NamedGroup::Secp384r1, HashAlgorithm::SHA384) => &ECDSA_P384_SHA384_ASN1,
            _ => unreachable!("check_verify_scheme validated combination"),
        };
        VerifyPublicKey::new(alg, pubkey_bytes)
            .verify(data, signature)
            .map_err(|_| DimplCryptoError::SignatureVerificationFailed {
                signature: sig_alg,
                hash: hash_alg,
                group,
            })
    }
}

static RING_KEY_PROVIDER: RingKeyProvider = RingKeyProvider;
static RING_SIGNATURE_VERIFIER: RingSignatureVerifier = RingSignatureVerifier;

// --- str0m DtlsProvider / DtlsInstance backed by dimpl + ring + rcgen ---

struct RingDtlsInstance {
    inner: DimplDtls,
}

impl fmt::Debug for RingDtlsInstance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RingDtlsInstance").finish_non_exhaustive()
    }
}

impl DtlsInstance for RingDtlsInstance {
    fn set_active(&mut self, active: bool) {
        self.inner.set_active(active);
    }

    fn handle_packet(&mut self, packet: &[u8]) -> Result<(), DimplError> {
        self.inner.handle_packet(packet)
    }

    fn poll_output<'a>(&mut self, buf: &'a mut [u8]) -> DimplOutput<'a> {
        self.inner.poll_output(buf)
    }

    fn handle_timeout(&mut self, now: Instant) -> Result<(), DimplError> {
        self.inner.handle_timeout(now)
    }

    fn send_application_data(&mut self, data: &[u8]) -> Result<(), DimplError> {
        self.inner.send_application_data(data)
    }

    fn is_active(&self) -> bool {
        self.inner.is_active()
    }

    fn protocol_version(&self) -> Option<ProtocolVersion> {
        self.inner.protocol_version()
    }

    fn is_closing(&self) -> bool {
        self.inner.is_closing()
    }

    fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }

    fn close(&mut self) -> Result<(), DimplError> {
        self.inner.close()
    }
}

#[derive(Debug)]
struct RingDtlsProvider;

impl DtlsProvider for RingDtlsProvider {
    fn generate_certificate(&self) -> Option<DtlsCert> {
        let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).ok()?;
        let params = CertificateParams::new(vec!["rdx-p2p.invalid".to_owned()]).ok()?;
        let cert = params.self_signed(&key_pair).ok()?;
        Some(DtlsCert {
            certificate: cert.der().to_vec(),
            private_key: key_pair.serialize_der(),
        })
    }

    fn new_dtls(
        &self,
        cert: &DtlsCert,
        now: Instant,
        dtls_version: DtlsVersion,
        mtu: Option<usize>,
    ) -> Result<Box<dyn DtlsInstance>, CryptoError> {
        let mut builder = DimplConfig::builder().with_crypto_provider(dimpl_ring_provider());
        if let Some(mtu) = mtu {
            builder = builder.mtu(mtu);
        }
        let config = Arc::new(
            builder
                .build()
                .map_err(|err| CryptoError::Other(format!("dimpl config error: {err}")))?,
        );
        let inner = match dtls_version {
            DtlsVersion::Dtls12 => DimplDtls::new_12(config, cert.clone(), now),
            DtlsVersion::Dtls13 => DimplDtls::new_13(config, cert.clone(), now),
            DtlsVersion::Auto => DimplDtls::new_auto(config, cert.clone(), now),
            other => {
                return Err(CryptoError::Other(format!(
                    "unsupported DTLS version: {other}"
                )));
            }
        };
        Ok(Box::new(RingDtlsInstance { inner }))
    }
}

static RING_DTLS_PROVIDER: RingDtlsProvider = RingDtlsProvider;

// ============================================================================
// Async Tokio WebRtcP2pSession driving str0m::Rtc + tokio::net::UdpSocket
// ============================================================================

enum DriverCmd {
    AcceptOffer {
        offer_sdp: String,
        reply: oneshot::Sender<Result<String, WebRtcP2pError>>,
    },
    AddRemoteCandidate {
        candidate_sdp: String,
        reply: oneshot::Sender<Result<(), WebRtcP2pError>>,
    },
    SendDatagram(Vec<u8>),
    Close,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChannelState {
    Opening,
    Open,
    Closed,
}

/// Host-side async WebRTC DataChannel P2P session backed by `str0m::Rtc` and `tokio::net::UdpSocket`.
///
/// Dropping or calling [`Self::close`] cancels the background driver task and closes the UDP
/// socket immediately.
pub struct WebRtcP2pSession {
    local_addr: SocketAddr,
    cmd_tx: mpsc::Sender<DriverCmd>,
    rx_rx: mpsc::Receiver<Vec<u8>>,
    state_rx: watch::Receiver<ChannelState>,
    buffered_bytes: Arc<AtomicUsize>,
    dropped_writes: Arc<AtomicU64>,
    driver: Option<JoinHandle<()>>,
}

/// Non-blocking handle for feeding trickled remote ICE candidates while `WebRtcP2pSession` waits
/// for its DataChannel to open.
#[derive(Clone)]
pub struct WebRtcCandidateSender {
    cmd_tx: mpsc::Sender<DriverCmd>,
}

impl WebRtcCandidateSender {
    pub fn try_add_remote_candidate(&self, candidate_sdp: &str) {
        let (reply_tx, _reply_rx) = oneshot::channel();
        let _ = self.cmd_tx.try_send(DriverCmd::AddRemoteCandidate {
            candidate_sdp: candidate_sdp.to_owned(),
            reply: reply_tx,
        });
    }
}

impl WebRtcP2pSession {
    /// Returns a cloneable handle for feeding trickled remote ICE candidates without holding
    /// `&self`.
    pub fn candidate_sender(&self) -> WebRtcCandidateSender {
        WebRtcCandidateSender {
            cmd_tx: self.cmd_tx.clone(),
        }
    }

    /// Binds a UDP socket, registers `local_candidates` into a fresh `str0m::Rtc` configured with
    /// [`ring_crypto_provider`], and spawns the sans-I/O driver task.
    ///
    /// Pass host LAN addresses (with port `0` to use the bound socket's ephemeral port) and any
    /// optional server-reflexive addresses (with non-zero mapped port). If `local_candidates` is
    /// empty, binds `127.0.0.1:0` and registers its bound address as the host candidate.
    pub async fn start(local_candidates: Vec<SocketAddr>) -> Result<Self, WebRtcP2pError> {
        let bind_addr = choose_bind_addr(&local_candidates);
        let socket = UdpSocket::bind(bind_addr).await?;
        Self::start_with_socket(socket, local_candidates)
    }

    /// Starts a session on an already-bound `socket` (e.g., after probing its reflexive address).
    pub fn start_with_socket(
        socket: UdpSocket,
        local_candidates: Vec<SocketAddr>,
    ) -> Result<Self, WebRtcP2pError> {
        crate::p2p::tune_udp_socket_buffers(&socket);
        let bound = socket.local_addr()?;

        let mut rtc = webrtc_rtc_config().build(Instant::now());

        let primary_base = register_local_candidates(&mut rtc, bound, &local_candidates)?;

        let (cmd_tx, cmd_rx) = mpsc::channel(CMD_CHANNEL_CAP);
        let (rx_tx, rx_rx) = mpsc::channel(RX_CHANNEL_CAP);
        let (state_tx, state_rx) = watch::channel(ChannelState::Opening);
        let buffered_bytes = Arc::new(AtomicUsize::new(0));
        let dropped_writes = Arc::new(AtomicU64::new(0));

        let driver = tokio::spawn(drive_session(
            rtc,
            socket,
            primary_base,
            cmd_rx,
            rx_tx,
            state_tx,
            Arc::clone(&buffered_bytes),
            Arc::clone(&dropped_writes),
        ));

        Ok(Self {
            local_addr: primary_base,
            cmd_tx,
            rx_rx,
            state_rx,
            buffered_bytes,
            dropped_writes,
            driver: Some(driver),
        })
    }

    /// Primary local candidate address associated with the bound UDP socket.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Accepts a remote SDP Offer string (from browser `RTCPeerConnection.createOffer`) and
    /// returns the SDP Answer string carrying the host's DTLS fingerprint and local ICE candidates.
    pub async fn accept_offer(&self, offer_sdp: &str) -> Result<String, WebRtcP2pError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(DriverCmd::AcceptOffer {
                offer_sdp: offer_sdp.to_owned(),
                reply: reply_tx,
            })
            .await
            .map_err(|_| WebRtcP2pError::Closed)?;
        reply_rx.await.map_err(|_| WebRtcP2pError::Closed)?
    }

    /// Feeds one trickled remote ICE candidate SDP attribute string (`"candidate:..."` or
    /// `"a=candidate:..."`) without blocking.
    pub fn try_add_remote_candidate(&self, candidate_sdp: &str) {
        let (reply_tx, _reply_rx) = oneshot::channel();
        let _ = self.cmd_tx.try_send(DriverCmd::AddRemoteCandidate {
            candidate_sdp: candidate_sdp.to_owned(),
            reply: reply_tx,
        });
    }

    /// Feeds one trickled remote ICE candidate SDP attribute string (`"candidate:..."` or
    /// `"a=candidate:..."`).
    pub async fn add_remote_candidate(&self, candidate_sdp: &str) -> Result<(), WebRtcP2pError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(DriverCmd::AddRemoteCandidate {
                candidate_sdp: candidate_sdp.to_owned(),
                reply: reply_tx,
            })
            .await
            .map_err(|_| WebRtcP2pError::Closed)?;
        reply_rx.await.map_err(|_| WebRtcP2pError::Closed)?
    }

    /// Waits until the peer opens the `"rdx-dg"` DataChannel, or returns [`WebRtcP2pError::Closed`]
    /// if the session closes first.
    pub async fn wait_channel_open(&self) -> Result<(), WebRtcP2pError> {
        let mut rx = self.state_rx.clone();
        loop {
            let state = *rx.borrow_and_update();
            match state {
                ChannelState::Open => return Ok(()),
                ChannelState::Closed => return Err(WebRtcP2pError::Closed),
                ChannelState::Opening => {
                    rx.changed().await.map_err(|_| WebRtcP2pError::Closed)?;
                }
            }
        }
    }

    /// Whether the `"rdx-dg"` DataChannel is currently open.
    pub fn is_channel_open(&self) -> bool {
        *self.state_rx.borrow() == ChannelState::Open
    }

    /// Current outgoing bytes buffered in `str0m`'s SCTP stack (including sent-but-unSACKed).
    pub fn buffered_bytes(&self) -> usize {
        self.buffered_bytes.load(Ordering::Acquire)
    }

    /// Shared handle to `buffered_bytes` so `LaneLink::room()` can apply SCTP backpressure.
    pub(crate) fn buffered_bytes_handle(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.buffered_bytes)
    }

    /// Total datagrams dropped because the driver queue or `str0m`'s SCTP buffer rejected a write.
    pub fn dropped_writes(&self) -> u64 {
        self.dropped_writes.load(Ordering::Acquire)
    }

    /// Sends one binary datagram over the `"rdx-dg"` DataChannel without blocking if the driver
    /// queue has room.
    pub fn try_send_datagram(&self, data: &[u8]) -> Result<(), WebRtcP2pError> {
        if !self.is_channel_open() {
            return Err(WebRtcP2pError::ChannelNotOpen);
        }
        self.cmd_tx
            .try_send(DriverCmd::SendDatagram(data.to_vec()))
            .map_err(|err| match err {
                mpsc::error::TrySendError::Full(_) => {
                    self.dropped_writes.fetch_add(1, Ordering::Relaxed);
                    WebRtcP2pError::Rtc("send queue full".to_owned())
                }
                mpsc::error::TrySendError::Closed(_) => WebRtcP2pError::Closed,
            })
    }

    /// Sends one binary datagram over the `"rdx-dg"` DataChannel.
    pub async fn send_datagram(&self, data: &[u8]) -> Result<(), WebRtcP2pError> {
        if !self.is_channel_open() {
            return Err(WebRtcP2pError::ChannelNotOpen);
        }
        self.cmd_tx
            .send(DriverCmd::SendDatagram(data.to_vec()))
            .await
            .map_err(|_| WebRtcP2pError::Closed)
    }

    /// Receives the next incoming binary datagram from the `"rdx-dg"` DataChannel, or `None` once
    /// the channel or session closes.
    pub async fn recv_datagram(&mut self) -> Option<Vec<u8>> {
        self.rx_rx.recv().await
    }

    /// Closes the WebRTC session and stops its UDP driver task.
    pub fn close(&mut self) {
        let _ = self.cmd_tx.try_send(DriverCmd::Close);
        if let Some(handle) = self.driver.take() {
            handle.abort();
        }
    }
}

impl Drop for WebRtcP2pSession {
    fn drop(&mut self) {
        self.close();
    }
}

fn choose_bind_addr(local_candidates: &[SocketAddr]) -> SocketAddr {
    if let Some(&first) = local_candidates.first() {
        if local_candidates.len() == 1 && first.ip().is_loopback() {
            return first;
        }
        if first.is_ipv6() && local_candidates.iter().all(SocketAddr::is_ipv6) {
            return SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0);
        }
        return SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);
    }
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)
}

fn register_local_candidates(
    rtc: &mut Rtc,
    bound: SocketAddr,
    local_candidates: &[SocketAddr],
) -> Result<SocketAddr, WebRtcP2pError> {
    let mut host_addrs: Vec<SocketAddr> = Vec::new();
    let mut srflx_addrs: Vec<SocketAddr> = Vec::new();
    for &addr in local_candidates {
        if addr.ip().is_unspecified() {
            continue;
        }
        if addr.port() == 0 {
            let host_addr = SocketAddr::new(addr.ip(), bound.port());
            if !host_addrs.contains(&host_addr) {
                host_addrs.push(host_addr);
            }
        } else if !srflx_addrs.contains(&addr) {
            srflx_addrs.push(addr);
        }
    }

    let primary_base = if let Some(&first_host) = host_addrs.first() {
        first_host
    } else if !bound.ip().is_unspecified() {
        bound
    } else {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), bound.port())
    };
    if !host_addrs.contains(&primary_base) {
        host_addrs.insert(0, primary_base);
    }

    for &host_addr in &host_addrs {
        let candidate = Candidate::host(host_addr, "udp")
            .map_err(|err| WebRtcP2pError::InvalidCandidate(err.to_string()))?;
        rtc.add_local_candidate(candidate);
    }
    for &srflx_addr in &srflx_addrs {
        if srflx_addr != primary_base && !host_addrs.contains(&srflx_addr) {
            let Some(base) = host_addrs
                .iter()
                .copied()
                .find(|host| host.is_ipv6() == srflx_addr.is_ipv6())
            else {
                continue;
            };
            let candidate = Candidate::server_reflexive(srflx_addr, base, "udp")
                .map_err(|err| WebRtcP2pError::InvalidCandidate(err.to_string()))?;
            rtc.add_local_candidate(candidate);
        }
    }

    Ok(primary_base)
}

fn parse_remote_candidate(candidate_sdp: &str) -> Result<Candidate, WebRtcP2pError> {
    let trimmed = candidate_sdp.trim();
    let stripped = trimmed.strip_prefix("a=").unwrap_or(trimmed);
    Candidate::from_sdp_string(stripped)
        .map_err(|err| WebRtcP2pError::InvalidCandidate(err.to_string()))
}

#[allow(clippy::too_many_arguments)]
async fn drive_session(
    mut rtc: Rtc,
    socket: UdpSocket,
    local_base: SocketAddr,
    mut cmd_rx: mpsc::Receiver<DriverCmd>,
    rx_tx: mpsc::Sender<Vec<u8>>,
    state_tx: watch::Sender<ChannelState>,
    buffered_bytes: Arc<AtomicUsize>,
    dropped_writes: Arc<AtomicU64>,
) {
    let mut open_channel: Option<ChannelId> = None;
    let mut buf = vec![0u8; MAX_UDP_PACKET];

    'outer: loop {
        // Drain poll_output completely to Output::Timeout (str0m single-mutation invariant).
        let timeout = loop {
            match rtc.poll_output() {
                Ok(Output::Timeout(t)) => break t,
                Ok(Output::Transmit(transmit)) => {
                    let _ = socket
                        .send_to(&transmit.contents, transmit.destination)
                        .await;
                }
                Ok(Output::Event(event)) => match event {
                    Event::ChannelOpen(id, label) => {
                        if open_channel.is_none() && label == WEBRTC_DATAGRAM_CHANNEL_LABEL {
                            open_channel = Some(id);
                            let _ = state_tx.send(ChannelState::Open);
                        }
                    }
                    Event::ChannelData(data) => {
                        if Some(data.id) == open_channel && data.binary {
                            let _ = rx_tx.try_send(data.data);
                        }
                    }
                    Event::ChannelClose(id) => {
                        if Some(id) == open_channel {
                            break 'outer;
                        }
                    }
                    Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                        break 'outer;
                    }
                    _ => {}
                },
                Err(_) => break 'outer,
            }
        };

        if let Some(id) = open_channel {
            let buffered = rtc.channel(id).map_or(0, |mut ch| ch.buffered_amount());
            buffered_bytes.store(buffered, Ordering::Release);
        }

        let sleep_dur = timeout
            .saturating_duration_since(Instant::now())
            .min(Duration::from_secs(30));

        tokio::select! {
            _ = tokio::time::sleep(sleep_dur) => {
                if rtc.handle_input(Input::Timeout(Instant::now())).is_err() {
                    break 'outer;
                }
            }
            recv = socket.recv_from(&mut buf) => {
                match recv {
                    Ok((n, source)) => {
                        let Ok(contents) = (&buf[..n]).try_into() else {
                            continue;
                        };
                        let input = Input::Receive(
                            Instant::now(),
                            Receive {
                                proto: Protocol::Udp,
                                source,
                                destination: local_base,
                                contents,
                            },
                        );
                        if rtc.accepts(&input) && rtc.handle_input(input).is_err() {
                            break 'outer;
                        }
                    }
                    Err(err) if crate::p2p::is_transient_udp_error(err.kind()) => continue,
                    Err(_) => break 'outer,
                }
            }
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(DriverCmd::AcceptOffer { offer_sdp, reply }) => {
                        let res = SdpOffer::from_sdp_string(&offer_sdp)
                            .map_err(|err| WebRtcP2pError::InvalidSdp(err.to_string()))
                            .and_then(|offer| {
                                rtc.sdp_api()
                                    .accept_offer(offer)
                                    .map(|answer| answer.to_sdp_string())
                                    .map_err(|err| WebRtcP2pError::Rtc(err.to_string()))
                            });
                        let _ = reply.send(res);
                    }
                    Some(DriverCmd::AddRemoteCandidate { candidate_sdp, reply }) => {
                        let res = parse_remote_candidate(&candidate_sdp).map(|candidate| {
                            rtc.add_remote_candidate(candidate);
                        });
                        let _ = reply.send(res);
                    }
                    Some(DriverCmd::SendDatagram(data)) => {
                        // Refresh `str0m`'s `last_now` before writing so SCTP RTT/RTO timestamps
                        // are never stale after idle gaps.
                        if rtc.handle_input(Input::Timeout(Instant::now())).is_err() {
                            break 'outer;
                        }
                        if let Some(mut ch) = open_channel.and_then(|id| rtc.channel(id)) {
                            if !matches!(ch.write(true, &data), Ok(true)) {
                                dropped_writes.fetch_add(1, Ordering::Relaxed);
                            }
                            buffered_bytes.store(ch.buffered_amount(), Ordering::Release);
                        } else {
                            dropped_writes.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    Some(DriverCmd::Close) | None => {
                        rtc.disconnect();
                        break 'outer;
                    }
                }
            }
        }
    }

    buffered_bytes.store(0, Ordering::Release);
    let _ = state_tx.send(ChannelState::Closed);
}

#[cfg(test)]
mod tests {
    use super::*;
    use str0m::change::SdpAnswer;
    use str0m::channel::{ChannelConfig, Reliability};

    fn unreliable_dg_config() -> ChannelConfig {
        ChannelConfig {
            label: WEBRTC_DATAGRAM_CHANNEL_LABEL.to_owned(),
            ordered: false,
            reliability: Reliability::MaxRetransmits { retransmits: 0 },
            ..Default::default()
        }
    }

    /// Test 1: `ring_crypto_provider` + an offerer `str0m::Rtc` creating an unreliable unordered
    /// `"rdx-dg"` DataChannel + the answerer `WebRtcP2pSession` complete full ICE + DTLS + SCTP
    /// over real loopback UDP and exchange bidirectional binary datagrams.
    #[tokio::test]
    async fn ring_provider_and_session_complete_ice_dtls_sctp_over_loopback_udp() {
        // Explicit dimpl self-validation check first.
        dimpl_ring_provider()
            .validate()
            .expect("ring dimpl provider validates all crypto vectors");

        let mut answerer =
            WebRtcP2pSession::start(vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)])
                .await
                .expect("start answerer session");

        // Build an offerer Rtc on a second real loopback UDP socket.
        let offer_socket = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .await
            .expect("bind offerer socket");
        let offer_local = offer_socket.local_addr().expect("offerer local addr");
        let mut offer_rtc = RtcConfig::new()
            .set_crypto_provider(Arc::new(ring_crypto_provider()))
            .clear_codecs()
            .build(Instant::now());
        offer_rtc.add_local_candidate(Candidate::host(offer_local, "udp").unwrap());

        let (offer, pending) = {
            let mut change = offer_rtc.sdp_api();
            let _ch = change.add_channel_with_config(unreliable_dg_config());
            change.apply().expect("offer sdp")
        };

        let answer_sdp = answerer
            .accept_offer(&offer.to_sdp_string())
            .await
            .expect("answerer accepts offer");
        let answer = SdpAnswer::from_sdp_string(&answer_sdp).expect("parse answer sdp");
        offer_rtc
            .sdp_api()
            .accept_answer(pending, answer)
            .expect("offerer accepts answer");

        // Drive offerer in a task while interacting with WebRtcP2pSession.
        let (offer_tx_cmd, mut offer_rx_cmd) = mpsc::channel::<Vec<u8>>(32);
        let (offer_rx_tx, mut offer_rx_rx) = mpsc::channel::<Vec<u8>>(32);
        let (offer_open_tx, offer_open_rx) = oneshot::channel::<()>();

        let offer_task = tokio::spawn(async move {
            let mut open_id: Option<ChannelId> = None;
            let mut open_tx = Some(offer_open_tx);
            let mut buf = vec![0u8; MAX_UDP_PACKET];
            loop {
                let timeout = loop {
                    match offer_rtc.poll_output().expect("offer poll") {
                        Output::Timeout(t) => break t,
                        Output::Transmit(t) => {
                            let _ = offer_socket.send_to(&t.contents, t.destination).await;
                        }
                        Output::Event(Event::ChannelOpen(id, label)) => {
                            if label == WEBRTC_DATAGRAM_CHANNEL_LABEL {
                                open_id = Some(id);
                                if let Some(tx) = open_tx.take() {
                                    let _ = tx.send(());
                                }
                            }
                        }
                        Output::Event(Event::ChannelData(data)) => {
                            if Some(data.id) == open_id && data.binary {
                                let _ = offer_rx_tx.send(data.data).await;
                            }
                        }
                        Output::Event(_) => {}
                    }
                };
                let dur = timeout
                    .saturating_duration_since(Instant::now())
                    .clamp(Duration::from_millis(1), Duration::from_secs(30));
                tokio::select! {
                    _ = tokio::time::sleep(dur) => {
                        offer_rtc.handle_input(Input::Timeout(Instant::now())).expect("timeout");
                    }
                    res = offer_socket.recv_from(&mut buf) => {
                        let (n, src) = res.expect("udp recv");
                        let input = Input::Receive(
                            Instant::now(),
                            Receive {
                                proto: Protocol::Udp,
                                source: src,
                                destination: offer_local,
                                contents: (&buf[..n]).try_into().unwrap(),
                            },
                        );
                        if offer_rtc.accepts(&input) {
                            offer_rtc.handle_input(input).expect("recv");
                        }
                    }
                    msg = offer_rx_cmd.recv() => {
                        let Some(bytes) = msg else { break; };
                        if let Some(id) = open_id {
                            if let Some(mut ch) = offer_rtc.channel(id) {
                                assert!(ch.write(true, &bytes).expect("write"));
                            }
                        }
                    }
                }
            }
        });

        tokio::time::timeout(Duration::from_secs(5), async {
            answerer.wait_channel_open().await.expect("answerer open");
            offer_open_rx.await.expect("offerer open");
        })
        .await
        .expect("ICE+DTLS+SCTP handshake completes within 5s");

        // Bidirectional binary datagrams.
        let browser_to_host = b"rdx-dg-ping-from-browser".to_vec();
        offer_tx_cmd.send(browser_to_host.clone()).await.unwrap();
        let got_on_host = tokio::time::timeout(Duration::from_secs(2), answerer.recv_datagram())
            .await
            .expect("host recv timeout")
            .expect("host datagram");
        assert_eq!(got_on_host, browser_to_host);

        let host_to_browser = b"rdx-dg-video-shard-from-host".to_vec();
        answerer
            .send_datagram(&host_to_browser)
            .await
            .expect("host send");
        let got_on_browser = tokio::time::timeout(Duration::from_secs(2), offer_rx_rx.recv())
            .await
            .expect("browser recv timeout")
            .expect("browser datagram");
        assert_eq!(got_on_browser, host_to_browser);
        assert_eq!(answerer.dropped_writes(), 0);

        answerer.close();
        offer_task.abort();
    }

    /// Test 2 (#814 0.5% packet-loss bar): Pump 200 simulated 1100-byte binary datagrams through
    /// two sans-I/O `str0m::Rtc` peers over an unreliable unordered DataChannel (`ordered: false`,
    /// `maxRetransmits: 0`) with 0.5% deterministic post-handshake UDP packet drop (every 200th
    /// data packet dropped), verifying >95% delivery and non-collapsing SCTP send cadence.
    #[test]
    fn unreliable_datachannel_sustains_cadence_under_half_percent_packet_loss() {
        let provider = Arc::new(ring_crypto_provider());
        let start = Instant::now();
        let mut now = start;

        let addr_a: SocketAddr = "192.0.2.10:5000".parse().unwrap();
        let addr_b: SocketAddr = "192.0.2.20:5001".parse().unwrap();

        let mut offerer = RtcConfig::new()
            .set_crypto_provider(provider.clone())
            .clear_codecs()
            .build(now);
        let mut answerer = RtcConfig::new()
            .set_crypto_provider(provider)
            .clear_codecs()
            .build(now);

        offerer.add_local_candidate(Candidate::host(addr_a, "udp").unwrap());
        answerer.add_local_candidate(Candidate::host(addr_b, "udp").unwrap());

        let (offer, pending) = {
            let mut change = offerer.sdp_api();
            let _ = change.add_channel_with_config(unreliable_dg_config());
            change.apply().expect("offer")
        };
        let answer = answerer.sdp_api().accept_offer(offer).expect("answer");
        offerer
            .sdp_api()
            .accept_answer(pending, answer)
            .expect("accept answer");

        let mut offer_ch: Option<ChannelId> = None;
        let mut answer_ch: Option<ChannelId> = None;
        let mut received_seqs: Vec<u32> = Vec::new();
        let mut udp_data_packets = 0usize;
        let mut dropped_udp = 0usize;

        let step = |rtc: &mut Rtc,
                    peer: &mut Rtc,
                    peer_addr: SocketAddr,
                    local_addr: SocketAddr,
                    now: Instant,
                    drop_data: bool,
                    ch_slot: &mut Option<ChannelId>,
                    received: Option<&mut Vec<u32>>,
                    udp_counter: &mut usize,
                    drop_counter: &mut usize|
         -> Instant {
            let mut received = received;
            loop {
                match rtc.poll_output().expect("poll_output") {
                    Output::Timeout(t) => return t,
                    Output::Transmit(t) => {
                        if drop_data {
                            *udp_counter += 1;
                            // Deterministic 0.5% packet loss: drop 1 in every 200 packets.
                            if (*udp_counter).is_multiple_of(200) {
                                *drop_counter += 1;
                                continue;
                            }
                        }
                        let raw: &[u8] = &t.contents;
                        let input = Input::Receive(
                            now,
                            Receive {
                                proto: Protocol::Udp,
                                source: local_addr,
                                destination: peer_addr,
                                contents: raw.try_into().unwrap(),
                            },
                        );
                        if peer.accepts(&input) {
                            peer.handle_input(input).expect("peer receive");
                        }
                    }
                    Output::Event(Event::ChannelOpen(id, label)) => {
                        if label == WEBRTC_DATAGRAM_CHANNEL_LABEL {
                            *ch_slot = Some(id);
                        }
                    }
                    Output::Event(Event::ChannelData(data)) => {
                        if let Some(ref mut rx) = received {
                            if data.binary && data.data.len() == 1100 {
                                let seq = u32::from_be_bytes([
                                    data.data[0],
                                    data.data[1],
                                    data.data[2],
                                    data.data[3],
                                ]);
                                rx.push(seq);
                            }
                        }
                    }
                    Output::Event(_) => {}
                }
            }
        };

        // Complete ICE + DTLS + SCTP + DCEP handshake.
        for _ in 0..500 {
            let ta = step(
                &mut offerer,
                &mut answerer,
                addr_b,
                addr_a,
                now,
                false,
                &mut offer_ch,
                None,
                &mut udp_data_packets,
                &mut dropped_udp,
            );
            let tb = step(
                &mut answerer,
                &mut offerer,
                addr_a,
                addr_b,
                now,
                false,
                &mut answer_ch,
                None,
                &mut udp_data_packets,
                &mut dropped_udp,
            );
            if offer_ch.is_some() && answer_ch.is_some() {
                break;
            }
            now = ta.min(tb).max(now + Duration::from_millis(5));
            offerer.handle_input(Input::Timeout(now)).unwrap();
            answerer.handle_input(Input::Timeout(now)).unwrap();
        }
        let host_ch = answer_ch.expect("answerer channel opened");
        assert!(offer_ch.is_some(), "offerer channel opened");

        // Pump 200 x 1100-byte binary datagrams from host (answerer) to browser (offerer) at
        // 4ms pacing (~2.2 Mbps) under deterministic 0.5% UDP loss.
        const TOTAL_DATAGRAMS: u32 = 200;
        let mut accepted = 0u32;
        let mut payload = vec![0xA5u8; 1100];
        let pump_start = now;

        for seq in 0..TOTAL_DATAGRAMS {
            payload[0..4].copy_from_slice(&seq.to_be_bytes());
            let mut sent = false;
            // Allow at most a few pacing ticks if SCTP cwnd transiently gates one write.
            for _ in 0..5 {
                if answerer
                    .channel(host_ch)
                    .expect("host channel")
                    .write(true, &payload)
                    .expect("write")
                {
                    sent = true;
                    accepted += 1;
                    break;
                }
                now += Duration::from_millis(2);
                answerer.handle_input(Input::Timeout(now)).unwrap();
                offerer.handle_input(Input::Timeout(now)).unwrap();
                step(
                    &mut answerer,
                    &mut offerer,
                    addr_a,
                    addr_b,
                    now,
                    true,
                    &mut answer_ch,
                    None,
                    &mut udp_data_packets,
                    &mut dropped_udp,
                );
                step(
                    &mut offerer,
                    &mut answerer,
                    addr_b,
                    addr_a,
                    now,
                    false,
                    &mut offer_ch,
                    Some(&mut received_seqs),
                    &mut udp_data_packets,
                    &mut dropped_udp,
                );
            }
            assert!(
                sent,
                "SCTP send cadence collapsed at datagram {seq} (accepted={accepted})"
            );

            // Drain both sides after each write.
            step(
                &mut answerer,
                &mut offerer,
                addr_a,
                addr_b,
                now,
                true,
                &mut answer_ch,
                None,
                &mut udp_data_packets,
                &mut dropped_udp,
            );
            step(
                &mut offerer,
                &mut answerer,
                addr_b,
                addr_a,
                now,
                false,
                &mut offer_ch,
                Some(&mut received_seqs),
                &mut udp_data_packets,
                &mut dropped_udp,
            );
            now += Duration::from_millis(4);
            answerer.handle_input(Input::Timeout(now)).unwrap();
            offerer.handle_input(Input::Timeout(now)).unwrap();
        }

        // Final drain for any in-flight packets / SACKs.
        for _ in 0..10 {
            step(
                &mut answerer,
                &mut offerer,
                addr_a,
                addr_b,
                now,
                true,
                &mut answer_ch,
                None,
                &mut udp_data_packets,
                &mut dropped_udp,
            );
            step(
                &mut offerer,
                &mut answerer,
                addr_b,
                addr_a,
                now,
                false,
                &mut offer_ch,
                Some(&mut received_seqs),
                &mut udp_data_packets,
                &mut dropped_udp,
            );
            now += Duration::from_millis(5);
            answerer.handle_input(Input::Timeout(now)).unwrap();
            offerer.handle_input(Input::Timeout(now)).unwrap();
        }

        let elapsed = now.duration_since(pump_start);
        assert_eq!(accepted, TOTAL_DATAGRAMS, "all 200 datagrams accepted");
        assert!(
            dropped_udp >= 1,
            "0.5% drop harness must have dropped at least one UDP packet (total={udp_data_packets})"
        );
        assert!(
            received_seqs.len() > 190,
            "expected >95% delivery (>190/200) under 0.5% loss, got {}/200 (dropped_udp={dropped_udp})",
            received_seqs.len()
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "SCTP send cadence stalled under 0.5% loss: elapsed={elapsed:?}"
        );
    }

    /// Test 3 (WAN 50 ms RTT + 7 ms jitter + 0.2% loss bursty 60 fps video bar):
    /// Exercises the production `webrtc_rtc_config()` (MTU 1260..=1350, 2 MiB SCTP buffer) and
    /// patched `sctp-proto` across a simulated WAN link (50 ms base RTT + up to 7 ms FIFO jitter +
    /// 0.2% host->browser packet loss) transitioning from Stormwind-style idle deltas into 40-80 KB
    /// 60 fps camera-pan bursts of 1148 B RDX datagrams, asserting:
    /// - zero 2-packet SCTP fragmentation (1 UDP packet per 1148 B shard, <= 1350 B);
    /// - zero `ch.write()` drops;
    /// - sustained delivered throughput >= 25 Mbps across the camera-pan window.
    #[test]
    fn wan_bursty_video_sustains_25mbps_without_fragmentation_or_drops() {
        use std::collections::VecDeque;

        const SHARD_BYTES: usize = rdx_guest::datagram::MAX_DATAGRAM as usize;
        const HALF_RTT_US: u64 = 25_000;
        const MAX_JITTER_US: u64 = 7_000;
        const FRAME_INTERVAL_US: u64 = 16_667; // 60 fps
        const IDLE_FRAMES: usize = 10;
        const PAN_FRAMES: usize = 170;
        const TOTAL_FRAMES: usize = IDLE_FRAMES + PAN_FRAMES;

        struct WanSim {
            offerer: Rtc,
            answerer: Rtc,
            addr_a: SocketAddr,
            addr_b: SocketAddr,
            offer_ch: Option<ChannelId>,
            answer_ch: Option<ChannelId>,
            a_to_b: VecDeque<(Instant, Vec<u8>)>,
            b_to_a: VecDeque<(Instant, Vec<u8>)>,
            last_a_to_b: Instant,
            last_b_to_a: Instant,
            jitter_state: u64,
            track_host_data: bool,
            host_udp_total: usize,
            host_udp_full_shard: usize,
            host_udp_max_len: usize,
            host_udp_dropped: usize,
            received_shards: usize,
            received_pan_bytes: usize,
        }

        impl WanSim {
            fn next_jitter_us(&mut self) -> u64 {
                self.jitter_state = self
                    .jitter_state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (self.jitter_state >> 33) % (MAX_JITTER_US + 1)
            }

            fn drain_answerer(&mut self, now: Instant) {
                loop {
                    match self.answerer.poll_output().expect("answerer poll") {
                        Output::Timeout(_) => break,
                        Output::Transmit(t) => {
                            let raw = t.contents.to_vec();
                            if self.track_host_data {
                                self.host_udp_total += 1;
                                self.host_udp_max_len = self.host_udp_max_len.max(raw.len());
                                if raw.len() >= SHARD_BYTES {
                                    self.host_udp_full_shard += 1;
                                    // Deterministic 0.2% loss: drop 1 in every 500 data packets.
                                    if self.host_udp_full_shard.is_multiple_of(500) {
                                        self.host_udp_dropped += 1;
                                        continue;
                                    }
                                }
                            }
                            let jitter = if self.track_host_data {
                                self.next_jitter_us()
                            } else {
                                0
                            };
                            let arrival = (now + Duration::from_micros(HALF_RTT_US + jitter))
                                .max(self.last_b_to_a);
                            self.last_b_to_a = arrival;
                            self.b_to_a.push_back((arrival, raw));
                        }
                        Output::Event(Event::ChannelOpen(id, label))
                            if label == WEBRTC_DATAGRAM_CHANNEL_LABEL =>
                        {
                            self.answer_ch = Some(id);
                        }
                        Output::Event(_) => {}
                    }
                }
            }

            fn drain_offerer(&mut self, now: Instant) {
                loop {
                    match self.offerer.poll_output().expect("offerer poll") {
                        Output::Timeout(_) => break,
                        Output::Transmit(t) => {
                            let arrival =
                                (now + Duration::from_micros(HALF_RTT_US)).max(self.last_a_to_b);
                            self.last_a_to_b = arrival;
                            self.a_to_b.push_back((arrival, t.contents.to_vec()));
                        }
                        Output::Event(Event::ChannelOpen(id, label))
                            if label == WEBRTC_DATAGRAM_CHANNEL_LABEL =>
                        {
                            self.offer_ch = Some(id);
                        }
                        Output::Event(Event::ChannelData(data))
                            if data.binary && data.data.len() == SHARD_BYTES =>
                        {
                            self.received_shards += 1;
                            let frame_idx = u32::from_be_bytes([
                                data.data[0],
                                data.data[1],
                                data.data[2],
                                data.data[3],
                            ]) as usize;
                            if frame_idx >= IDLE_FRAMES {
                                self.received_pan_bytes += data.data.len();
                            }
                        }
                        Output::Event(_) => {}
                    }
                }
            }

            // Deliver due packets one at a time, draining `poll_output()` after each receive to
            // preserve `str0m`'s single-mutation invariant (matching `drive_session`).
            fn step(&mut self, now: Instant) {
                while self.a_to_b.front().is_some_and(|(due, _)| *due <= now) {
                    let (_, raw) = self.a_to_b.pop_front().unwrap();
                    let input = Input::Receive(
                        now,
                        Receive {
                            proto: Protocol::Udp,
                            source: self.addr_a,
                            destination: self.addr_b,
                            contents: raw.as_slice().try_into().unwrap(),
                        },
                    );
                    if self.answerer.accepts(&input) {
                        self.answerer.handle_input(input).expect("answerer recv");
                    }
                    self.drain_answerer(now);
                }
                while self.b_to_a.front().is_some_and(|(due, _)| *due <= now) {
                    let (_, raw) = self.b_to_a.pop_front().unwrap();
                    let input = Input::Receive(
                        now,
                        Receive {
                            proto: Protocol::Udp,
                            source: self.addr_b,
                            destination: self.addr_a,
                            contents: raw.as_slice().try_into().unwrap(),
                        },
                    );
                    if self.offerer.accepts(&input) {
                        self.offerer.handle_input(input).expect("offerer recv");
                    }
                    self.drain_offerer(now);
                }
                self.answerer.handle_input(Input::Timeout(now)).unwrap();
                self.offerer.handle_input(Input::Timeout(now)).unwrap();
                self.drain_answerer(now);
                self.drain_offerer(now);
            }
        }

        let mut now = Instant::now();
        let addr_a: SocketAddr = "192.0.2.10:5000".parse().unwrap();
        let addr_b: SocketAddr = "192.0.2.20:5001".parse().unwrap();

        let mut offerer = webrtc_rtc_config().build(now);
        let mut answerer = webrtc_rtc_config().build(now);
        offerer.add_local_candidate(Candidate::host(addr_a, "udp").unwrap());
        answerer.add_local_candidate(Candidate::host(addr_b, "udp").unwrap());

        let (offer, pending) = {
            let mut change = offerer.sdp_api();
            let _ = change.add_channel_with_config(unreliable_dg_config());
            change.apply().expect("offer")
        };
        let answer = answerer.sdp_api().accept_offer(offer).expect("answer");
        offerer
            .sdp_api()
            .accept_answer(pending, answer)
            .expect("accept answer");

        let mut sim = WanSim {
            offerer,
            answerer,
            addr_a,
            addr_b,
            offer_ch: None,
            answer_ch: None,
            a_to_b: VecDeque::new(),
            b_to_a: VecDeque::new(),
            last_a_to_b: now,
            last_b_to_a: now,
            jitter_state: 0x51a7_9e37_79b9_7f4a,
            track_host_data: false,
            host_udp_total: 0,
            host_udp_full_shard: 0,
            host_udp_max_len: 0,
            host_udp_dropped: 0,
            received_shards: 0,
            received_pan_bytes: 0,
        };

        // Complete ICE + DTLS + SCTP + DCEP handshake over the 50 ms RTT pipe.
        for _ in 0..400 {
            sim.step(now);
            if sim.offer_ch.is_some() && sim.answer_ch.is_some() {
                break;
            }
            now += Duration::from_millis(5);
        }
        let host_ch = sim.answer_ch.expect("answerer channel opened");
        assert!(sim.offer_ch.is_some(), "offerer channel opened");

        // Flush any trailing handshake packets cleanly before measuring data traffic.
        for _ in 0..30 {
            now += Duration::from_millis(2);
            sim.step(now);
        }
        sim.track_host_data = true;

        // Stream 10 light idle frames (~9 KB) followed by 170 bursty 60 fps camera-pan frames
        // cycling through 41 KB / 62 KB / 80 KB bursts (~30 Mbps offered load).
        let stream_start = now;
        let mut pan_start = now;
        let mut total_shards_sent = 0usize;
        let mut dropped_writes = 0usize;
        let mut payload = vec![0x5Au8; SHARD_BYTES];

        for frame_idx in 0..TOTAL_FRAMES {
            let target_time =
                stream_start + Duration::from_micros(frame_idx as u64 * FRAME_INTERVAL_US);
            while now < target_time {
                now = (now + Duration::from_millis(1)).min(target_time);
                sim.step(now);
            }
            if frame_idx == IDLE_FRAMES {
                pan_start = now;
            }
            let burst_shards = if frame_idx < IDLE_FRAMES {
                8 // ~9 KB idle delta
            } else {
                match (frame_idx - IDLE_FRAMES) % 3 {
                    0 => 36, // ~41 KB
                    1 => 54, // ~62 KB
                    _ => 70, // ~80 KB camera-pan burst
                }
            };

            // Refresh `last_now` before writing (matching `drive_session`).
            sim.answerer.handle_input(Input::Timeout(now)).unwrap();
            payload[0..4].copy_from_slice(&(frame_idx as u32).to_be_bytes());
            for shard in 0..burst_shards {
                payload[4..8].copy_from_slice(&(shard as u32).to_be_bytes());
                let accepted = sim
                    .answerer
                    .channel(host_ch)
                    .expect("host channel")
                    .write(true, &payload)
                    .expect("write");
                if accepted {
                    total_shards_sent += 1;
                } else {
                    dropped_writes += 1;
                }
            }
            sim.drain_answerer(now);
        }

        // Drain until all in-flight pan bursts are delivered and acknowledged (up to 400 ms).
        let mut last_pan_rx_at = pan_start;
        let drain_end = now + Duration::from_millis(400);
        while now < drain_end
            && (sim.answerer.channel(host_ch).unwrap().buffered_amount() > 0
                || !sim.b_to_a.is_empty()
                || !sim.a_to_b.is_empty())
        {
            now += Duration::from_millis(1);
            let rx_before = sim.received_pan_bytes;
            sim.step(now);
            if sim.received_pan_bytes > rx_before {
                last_pan_rx_at = now;
            }
        }

        let pan_elapsed_secs = last_pan_rx_at.duration_since(pan_start).as_secs_f64();
        let delivered_mbps =
            (sim.received_pan_bytes as f64 * 8.0) / (pan_elapsed_secs * 1_000_000.0);

        assert_eq!(
            dropped_writes, 0,
            "ch.write() must accept every bursty shard without silent drops"
        );
        assert_eq!(
            sim.host_udp_full_shard, total_shards_sent,
            "every 1148 B shard must fit in 1 unfragmented UDP packet (full={}, sent={total_shards_sent}, total_udp={})",
            sim.host_udp_full_shard, sim.host_udp_total
        );
        assert!(
            sim.host_udp_total <= total_shards_sent + 64,
            "unexpected extra UDP packets (fragmentation or control storm): total_udp={}, sent={total_shards_sent}",
            sim.host_udp_total
        );
        assert!(
            sim.host_udp_max_len <= WEBRTC_MTU_WARN,
            "outgoing DTLS+SCTP UDP packet exceeded MTU warn threshold: {} > {WEBRTC_MTU_WARN}",
            sim.host_udp_max_len
        );
        assert!(
            sim.host_udp_dropped >= 10,
            "0.2% loss harness must drop packets during bursty stream (dropped={}, total={})",
            sim.host_udp_dropped,
            sim.host_udp_full_shard
        );
        assert!(
            sim.received_shards >= total_shards_sent.saturating_sub(sim.host_udp_dropped + 5),
            "expected >=99.5% shard delivery under 0.2% loss, got {}/{total_shards_sent} (dropped_udp={})",
            sim.received_shards,
            sim.host_udp_dropped
        );
        assert!(
            delivered_mbps >= 25.0,
            "expected >= 25 Mbps sustained over 50 ms RTT + 7 ms jitter + 0.2% loss, got {delivered_mbps:.2} Mbps (rx={}/{total_shards_sent}, udp_dropped={})",
            sim.received_shards,
            sim.host_udp_dropped
        );
    }

    #[test]
    fn extract_ec_spki_validates_outer_structure_and_tbs_tags() {
        let cert = RingDtlsProvider
            .generate_certificate()
            .expect("self-signed ECDSA P-256 cert");
        let der = cert.certificate;
        assert!(extract_ec_spki(&der).is_ok());

        // Trailing bytes after outer Certificate SEQUENCE must fail.
        let mut with_trailing = der.clone();
        with_trailing.push(0x00);
        assert!(extract_ec_spki(&with_trailing).is_err());

        // Extra 4th TLV inside outer Certificate SEQUENCE must fail.
        let (_, outer_body, _) = read_der_tlv(&der).unwrap();
        let mut extra_body = outer_body.to_vec();
        extra_body.extend_from_slice(&[0x05, 0x00]); // ASN.1 NULL
        let mut four_tlv = vec![0x30];
        if extra_body.len() < 0x80 {
            four_tlv.push(extra_body.len() as u8);
        } else if extra_body.len() <= 0xff {
            four_tlv.push(0x81);
            four_tlv.push(extra_body.len() as u8);
        } else {
            four_tlv.push(0x82);
            four_tlv.extend_from_slice(&(extra_body.len() as u16).to_be_bytes());
        }
        four_tlv.extend_from_slice(&extra_body);
        assert!(extract_ec_spki(&four_tlv).is_err());

        // Truncating to only TBS (missing signatureAlgorithm and signatureValue) must fail.
        let (tbs_tag, tbs_val, _) = read_der_tlv(outer_body).unwrap();
        assert_eq!(tbs_tag, 0x30);
        let tbs_tlv_len = outer_body.len() - read_der_tlv(outer_body).unwrap().2.len();
        let tbs_tlv = &outer_body[..tbs_tlv_len];
        let _ = tbs_val;
        let mut only_tbs = vec![0x30, 0x82];
        only_tbs.extend_from_slice(&(tbs_tlv.len() as u16).to_be_bytes());
        only_tbs.extend_from_slice(tbs_tlv);
        assert!(extract_ec_spki(&only_tbs).is_err());

        // Corrupting the signatureAlgorithm tag (0x30 -> 0x31) in outer Certificate must fail.
        let mut bad_sig_alg = der.clone();
        let outer_hdr_len = der.len() - outer_body.len();
        bad_sig_alg[outer_hdr_len + tbs_tlv_len] = 0x31;
        assert!(extract_ec_spki(&bad_sig_alg).is_err());
    }
}
