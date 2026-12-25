//! Key agreement and the key schedule (§4.1, §4.2). Packet protection, packet numbers and the replay window (§4.3-
//! §4.5) are the packet core's (`rdx-datagram`), which Direct runs on `ring`.

use std::sync::Arc;

use ring::agreement::{self, EphemeralPrivateKey, UnparsedPublicKey, X25519};
use ring::digest;
use ring::hkdf::{self, KeyType, Salt, HKDF_SHA256};
use ring::rand::{SecureRandom, SystemRandom};
use zeroize::Zeroizing;

use crate::consts::{DM_ANSWER_LEN, DM_OFFER_LEN};
use crate::v2::DmVersion;

/// One direction's ChaCha20-Poly1305 key and IV through `ring` (§4.3). A key belongs to one attempt and an attempt to
/// one Direct version, so the key also holds that version's vflags: what it seals is marked with them, and nothing
/// marked otherwise is opened with it (§5.4 step 2). It is made only from a [`DmVersion`], so no key of Direct's
/// can carry a byte that is not one of its versions' (the guest's 0xC0 among them).
pub(crate) struct PacketKey(rdx_datagram::PacketKey<rdx_datagram::aead::Ring>);

impl PacketKey {
    pub(crate) fn new(version: DmVersion, key: &[u8; 32], iv: &[u8; 12]) -> Self {
        Self(rdx_datagram::PacketKey::new(version.vflags(), key, iv))
    }

    /// The vflags of `version`, which every packet this key seals carries.
    pub(crate) fn vflags(&self) -> u8 {
        self.0.vflags()
    }

    /// The packet core's key, for its seal and open.
    pub(crate) fn core(&self) -> &rdx_datagram::PacketKey<rdx_datagram::aead::Ring> {
        &self.0
    }
}
pub(crate) use rdx_datagram::{PnCounter, ReplayWindow};

/// The transcript label and the four expand labels of one Direct version (§4.2). No label of one version is a
/// label of the other, so the two schedules share no output.
struct Labels {
    transcript: &'static [u8],
    key_v2h: &'static [u8],
    key_h2v: &'static [u8],
    iv_v2h: &'static [u8],
    iv_h2v: &'static [u8],
}

const LABELS_V1: Labels = Labels {
    transcript: b"rdx-direct-media/1 transcript",
    key_v2h: b"rdx-direct-media/1 key v2h",
    key_h2v: b"rdx-direct-media/1 key h2v",
    iv_v2h: b"rdx-direct-media/1 iv v2h",
    iv_h2v: b"rdx-direct-media/1 iv h2v",
};

const LABELS_V2: Labels = Labels {
    transcript: b"rdx-direct-media/2 transcript",
    key_v2h: b"rdx-direct-media/2 key v2h",
    key_h2v: b"rdx-direct-media/2 key h2v",
    iv_v2h: b"rdx-direct-media/2 iv v2h",
    iv_h2v: b"rdx-direct-media/2 iv h2v",
};

/// A fresh X25519 ephemeral per attempt (§4.1).
pub(crate) struct Ephemeral {
    pub private: EphemeralPrivateKey,
    pub public: [u8; 32],
}

impl Ephemeral {
    pub fn generate(random: &SystemRandom) -> Option<Self> {
        let private = EphemeralPrivateKey::generate(&X25519, random).ok()?;
        let public = private
            .compute_public_key()
            .ok()?
            .as_ref()
            .try_into()
            .ok()?;
        Some(Self { private, public })
    }
}

/// X25519 agreement; None for an invalid peer key or an all-zero shared secret (§4.1).
pub(crate) fn agree(
    private: EphemeralPrivateKey,
    peer_public: &[u8; 32],
) -> Option<Zeroizing<[u8; 32]>> {
    let peer = UnparsedPublicKey::new(&X25519, peer_public);
    let shared = agreement::agree_ephemeral(private, &peer, |secret| {
        let mut out = Zeroizing::new([0u8; 32]);
        out.copy_from_slice(secret);
        out
    })
    .ok()?;
    (shared.iter().any(|byte| *byte != 0)).then_some(shared)
}

pub(crate) fn random_bytes<const N: usize>(random: &SystemRandom) -> [u8; N] {
    let mut out = [0u8; N];
    random.fill(&mut out).expect("system random source");
    out
}

/// A random nonzero u32 (offer ids, connection ids).
pub(crate) fn random_nonzero_u32(random: &SystemRandom) -> u32 {
    loop {
        let value = u32::from_be_bytes(random_bytes(random));
        if value != 0 {
            return value;
        }
    }
}

/// The four outputs of the key schedule (§4.2), and the Direct version whose schedule made them.
pub(crate) struct KeyMaterial {
    pub key_v2h: Zeroizing<[u8; 32]>,
    pub key_h2v: Zeroizing<[u8; 32]>,
    pub iv_v2h: Zeroizing<[u8; 12]>,
    pub iv_h2v: Zeroizing<[u8; 12]>,
    pub version: DmVersion,
}

struct Length(usize);

impl KeyType for Length {
    fn len(&self) -> usize {
        self.0
    }
}

fn expand<const N: usize>(prk: &hkdf::Prk, label: &[u8]) -> Zeroizing<[u8; N]> {
    let mut out = Zeroizing::new([0u8; N]);
    prk.expand(&[label], Length(N))
        .and_then(|okm| okm.fill(out.as_mut()))
        .expect("HKDF output length is valid");
    out
}

/// transcript = SHA-256(label ‖ DM_OFFER ‖ DM_ANSWER); prk = HKDF-Extract(transcript, shared); four expands.
pub(crate) fn derive_keys(shared: &[u8; 32], offer: &[u8], answer: &[u8]) -> KeyMaterial {
    schedule(DmVersion::V1, &LABELS_V1, shared, &[offer, answer])
}

/// The version 2 schedule (the standalone Direct session design, "Direct version 2: key binding"):
/// transcript = SHA-256(label ‖ binding ‖ DM_PATHS ‖ DM_OFFER ‖ DM_ANSWER), then as version 1 with the "/2"
/// labels. `binding` is what the admitted connection gave, 32 bytes this crate does not look into, and `paths`
/// is the address list the attempt uses, exactly as it was sent or received. An end that holds another
/// connection's binding or an altered list derives other keys, and the attempt then fails its handshake.
///
/// The binding has a fixed length and so have the two messages after the list (§3.3, §3.4), so the one part of
/// variable length cannot move a byte from one part into another. The types say so: no caller can hash an
/// offer or an answer of another length.
pub(crate) fn derive_keys_v2(
    shared: &[u8; 32],
    binding: &[u8; 32],
    paths: &[u8],
    offer: &[u8; DM_OFFER_LEN],
    answer: &[u8; DM_ANSWER_LEN],
) -> KeyMaterial {
    schedule(
        DmVersion::V2,
        &LABELS_V2,
        shared,
        &[binding, paths, offer, answer],
    )
}

/// prk = HKDF-Extract(SHA-256(label ‖ every part of `transcript` in order), shared); four expands.
fn schedule(
    version: DmVersion,
    labels: &Labels,
    shared: &[u8; 32],
    transcript: &[&[u8]],
) -> KeyMaterial {
    let mut context = digest::Context::new(&digest::SHA256);
    context.update(labels.transcript);
    for part in transcript {
        context.update(part);
    }
    let transcript = context.finish();
    let prk = Salt::new(HKDF_SHA256, transcript.as_ref()).extract(shared);
    KeyMaterial {
        key_v2h: expand(&prk, labels.key_v2h),
        key_h2v: expand(&prk, labels.key_h2v),
        iv_v2h: expand(&prk, labels.iv_v2h),
        iv_h2v: expand(&prk, labels.iv_h2v),
        version,
    }
}

/// Both directions of one endpoint.
pub(crate) struct EndpointKeys {
    pub send: Arc<PacketKey>,
    pub receive: PacketKey,
}

impl EndpointKeys {
    pub fn viewer(material: &KeyMaterial) -> Self {
        let (v2h, h2v) = Self::directions(material);
        Self {
            send: Arc::new(v2h),
            receive: h2v,
        }
    }

    pub fn host(material: &KeyMaterial) -> Self {
        let (v2h, h2v) = Self::directions(material);
        Self {
            send: Arc::new(h2v),
            receive: v2h,
        }
    }

    /// The viewer → host key and the host → viewer key, for packets of the version whose schedule made them.
    fn directions(material: &KeyMaterial) -> (PacketKey, PacketKey) {
        let version = material.version;
        (
            PacketKey::new(version, &material.key_v2h, &material.iv_v2h),
            PacketKey::new(version, &material.key_h2v, &material.iv_h2v),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{hex, unhex};

    #[test]
    fn rfc5869_appendix_a1_vector() {
        let ikm = unhex("0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b");
        let salt = unhex("000102030405060708090a0b0c");
        let info = unhex("f0f1f2f3f4f5f6f7f8f9");
        let prk = Salt::new(HKDF_SHA256, &salt).extract(&ikm);
        let mut okm = [0u8; 42];
        prk.expand(&[&info], Length(42))
            .unwrap()
            .fill(&mut okm)
            .unwrap();
        assert_eq!(
            hex(&okm),
            "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865"
        );
    }

    #[test]
    fn x25519_round_trip_and_zero_secret_rejection() {
        let random = SystemRandom::new();
        let viewer = Ephemeral::generate(&random).unwrap();
        let host = Ephemeral::generate(&random).unwrap();
        let viewer_public = viewer.public;
        let host_public = host.public;
        let a = agree(viewer.private, &host_public).unwrap();
        let b = agree(host.private, &viewer_public).unwrap();
        assert_eq!(*a, *b);
        let zero_peer = Ephemeral::generate(&random).unwrap();
        assert!(
            agree(zero_peer.private, &[0u8; 32]).is_none(),
            "all-zero peer key yields a zero secret"
        );
    }

    /// §16.3: a fixed vector pins both ends of the key schedule.
    #[test]
    fn key_schedule_fixture() {
        let fixture = include_str!("../tests/fixtures/key_schedule.hex");
        let mut fields = std::collections::HashMap::new();
        for line in fixture
            .lines()
            .filter(|line| !line.trim().is_empty() && !line.starts_with('#'))
        {
            let (name, value) = line.split_once('=').expect("name=hex");
            fields.insert(name.trim(), value.trim().to_string());
        }
        let shared: [u8; 32] = unhex(&fields["shared"]).try_into().unwrap();
        let offer = unhex(&fields["offer"]);
        let answer = unhex(&fields["answer"]);
        assert_eq!(offer.len(), 72);
        assert_eq!(answer.len(), 56);
        let keys = derive_keys(&shared, &offer, &answer);
        assert_eq!(hex(keys.key_v2h.as_ref()), fields["key_v2h"]);
        assert_eq!(hex(keys.key_h2v.as_ref()), fields["key_h2v"]);
        assert_eq!(hex(keys.iv_v2h.as_ref()), fields["iv_v2h"]);
        assert_eq!(hex(keys.iv_h2v.as_ref()), fields["iv_h2v"]);
        let mut altered = answer.clone();
        altered[20] ^= 1;
        assert_ne!(
            *derive_keys(&shared, &offer, &altered).key_v2h,
            *keys.key_v2h
        );
    }

    /// The standalone Direct session design, "Direct version 2: key binding": a fixed vector computed outside
    /// this crate pins the labels, the transcript's order and both ends. Each input of the transcript then moves
    /// every output: an end that holds another binding or another list has no key in common with this one.
    #[test]
    fn key_schedule_v2_fixture() {
        let fields: std::collections::HashMap<&str, Vec<u8>> =
            include_str!("../tests/fixtures/key_schedule_v2.hex")
                .lines()
                .filter(|line| !line.trim().is_empty() && !line.starts_with('#'))
                .map(|line| {
                    let (name, value) = line.split_once('=').expect("name=hex");
                    (name.trim(), unhex(value))
                })
                .collect();
        let shared: [u8; 32] = fields["shared"].clone().try_into().unwrap();
        let binding: [u8; 32] = fields["binding"].clone().try_into().unwrap();
        let paths = &fields["paths"];
        let offer: &[u8; 72] = fields["offer"][..].try_into().expect("a 72-byte offer");
        let answer: &[u8; 56] = fields["answer"][..].try_into().expect("a 56-byte answer");
        let outputs = |keys: KeyMaterial| {
            [
                keys.key_v2h.to_vec(),
                keys.key_h2v.to_vec(),
                keys.iv_v2h.to_vec(),
                keys.iv_h2v.to_vec(),
            ]
        };
        let pinned = outputs(derive_keys_v2(&shared, &binding, paths, offer, answer));
        for (index, name) in ["key_v2h", "key_h2v", "iv_v2h", "iv_h2v"]
            .iter()
            .enumerate()
        {
            assert_eq!(pinned[index], fields[name], "{name}");
        }
        let differs_everywhere = |other: KeyMaterial, what: &str| {
            for (index, output) in outputs(other).iter().enumerate() {
                assert_ne!(output, &pinned[index], "{what}: output {index}");
            }
        };
        let mut other_binding = binding;
        other_binding[31] ^= 1;
        differs_everywhere(
            derive_keys_v2(&shared, &other_binding, paths, offer, answer),
            "another binding",
        );
        let mut other_paths = paths.clone();
        *other_paths.last_mut().unwrap() ^= 1;
        differs_everywhere(
            derive_keys_v2(&shared, &binding, &other_paths, offer, answer),
            "another address",
        );
        let shorter = &paths[..paths.len() - 19];
        differs_everywhere(
            derive_keys_v2(&shared, &binding, shorter, offer, answer),
            "a shorter list",
        );
        differs_everywhere(
            derive_keys(&shared, offer, answer),
            "the version 1 schedule over the same messages",
        );
    }
}
