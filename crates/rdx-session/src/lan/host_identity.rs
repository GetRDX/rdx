//! The host's one long-term key, and what it signs in an acceptance over Tailscale.
//!
//! A LAN connection proves the host's Ed25519 key in TLS. A Tailscale connection proves none,
//! so a host says its key in the acceptance of a `direct` session and signs for it, over a
//! nonce that the viewer made for its request. The key is the store's own identity, the one
//! the LAN path pins: a second key in a second file would give one host two identities. A
//! host holds it also with LAN hosting off, through an open that reads the identity and takes
//! no part in hosting.
//!
//! The key admits nobody. No decision of a host or of a viewer reads it.

#[cfg(feature = "host")]
use super::{DeviceIdentity, ExperimentalStoreChannel, StoreError};
use std::net::IpAddr;

/// What begins every message this key signs for an acceptance. A TLS 1.3 handshake signature
/// by the same key is made over bytes that begin with 64 spaces, so neither can stand for the
/// other. The first version signed no nonce and no address; nothing signs or verifies it.
const LABEL: &[u8] = b"RDX-HOST-IDENTITY/2";

/// What a host's key signs in one acceptance, all of it as the host verified or saw it: the
/// session and the viewer's own nonce make the signature fresh for the host and for the
/// viewer, the viewer's node makes one that was obtained by relaying through another admitted
/// device name that device, and the viewer's address names where the host saw the request
/// come from, which a viewer that cannot verify the nodes checks against its own.
///
/// A viewer verifies with the key it expects: the one it pinned, or else the one the
/// acceptance carried, which then admits nothing and only names the host.
#[derive(Clone, Copy)]
pub(crate) struct Acceptance<'a> {
    pub session: &'a [u8; 32],
    pub host_instance: &'a str,
    pub host_node: &'a str,
    pub viewer_node: &'a str,
    pub viewer_nonce: &'a [u8; 32],
    /// An IPv4 address the other end may see as its IPv4-mapped IPv6 address, as a
    /// dual-stack socket gives it. Both are the same address here.
    pub viewer_address: IpAddr,
}

impl Acceptance<'_> {
    /// What follows the label and the zero byte that ends it in the signed message, which
    /// is `LABEL || 0x00 || session || len16(host_instance) || host_instance ||
    /// len16(host_node) || host_node || len16(viewer_node) || viewer_node || key (44) ||
    /// viewer_nonce (32) || family || viewer_address`, lengths big-endian, the family 4 or 6
    /// and the address its 4 or 16 bytes. None for a part too long to say the length of, for
    /// which nothing is signed and nothing verifies.
    fn body(&self, key: &[u8; 44]) -> Option<Vec<u8>> {
        let mut body = Vec::with_capacity(256);
        body.extend_from_slice(self.session);
        for part in [self.host_instance, self.host_node, self.viewer_node] {
            body.extend_from_slice(&u16::try_from(part.len()).ok()?.to_be_bytes());
            body.extend_from_slice(part.as_bytes());
        }
        body.extend_from_slice(key);
        body.extend_from_slice(self.viewer_nonce);
        match self.viewer_address.to_canonical() {
            IpAddr::V4(address) => {
                body.push(4);
                body.extend_from_slice(&address.octets());
            }
            IpAddr::V6(address) => {
                body.push(6);
                body.extend_from_slice(&address.octets());
            }
        }
        Some(body)
    }

    /// Whether `signature` is the expected `key`'s own over this acceptance. A key that is no
    /// Ed25519 SPKI verifies nothing.
    pub(crate) fn is_signed_by(&self, key: &[u8; 44], signature: &[u8; 64]) -> bool {
        self.body(key).is_some_and(|body| {
            let message = super::tls::labelled(LABEL, &body);
            super::tls::verify(key, &message, signature)
        })
    }
}

/// The identity of this computer's host, held in memory for as long as the host runs. Opening
/// it takes no role in the store: the host that holds it is not hosting over LAN for that, and
/// a host or a viewer that owns a role of the same store is not in its way.
#[cfg(feature = "host")]
#[derive(Clone)]
pub struct HostIdentity(DeviceIdentity);

#[cfg(feature = "host")]
impl HostIdentity {
    /// Reads the identity of the store at `root`, which must be an existing private
    /// directory, and makes the store there when the directory holds nothing. This is the
    /// first step of every open of the store and no more than that: it takes `identity.lock`
    /// for as long as it reads or writes the identity, checks both role documents against
    /// the key, and takes neither role's lock. On macOS and Linux the role documents are
    /// checked under `identity.lock`. On Windows they are read once that lock is let go of,
    /// each as its own role's owner would find it and without that owner's lock. Pairings,
    /// or anything else of a store, beside a missing or unreadable identity are an error and
    /// never a new key.
    pub async fn open(
        root: std::path::PathBuf,
        channel: ExperimentalStoreChannel,
        until: tokio::time::Instant,
    ) -> Result<Self, StoreError> {
        super::store::open_identity(root, channel, until)
            .await
            .map(Self)
    }

    /// [`Self::open`] on the installed channel's store, whose directory is made when it is
    /// missing: a host that never hosted over LAN gets its identity here. Nothing of it waits
    /// on the calling thread.
    pub async fn open_installed(until: tokio::time::Instant) -> Result<Self, StoreError> {
        let (root, channel) = super::store::installed_context_by(until).await?;
        Self::open(root, channel, until).await
    }

    /// The key as its 44-byte SPKI, which is what a LAN viewer pins.
    pub fn public_key(&self) -> &[u8; 44] {
        self.0.public_key()
    }

    /// The key's signature over `acceptance`. This is the only thing the key signs here, so
    /// that nothing outside an acceptance can be had signed by a host. None when it cannot be
    /// signed, and then the host sends no key.
    pub(crate) fn sign(&self, acceptance: &Acceptance<'_>) -> Option<[u8; 64]> {
        let body = acceptance.body(self.public_key())?;
        self.0.sign(LABEL, &body).ok()
    }

    /// An identity that no store holds.
    #[cfg(test)]
    pub(crate) fn fixture() -> Self {
        Self(DeviceIdentity::generate_ephemeral().unwrap())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    const NONCE: [u8; 32] = [9; 32];
    const VIEWER: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 7));

    fn acceptance<'a>(session: &'a [u8; 32], nodes: [&'a str; 2]) -> Acceptance<'a> {
        Acceptance {
            session,
            host_instance: "instance",
            host_node: nodes[0],
            viewer_node: nodes[1],
            viewer_nonce: &NONCE,
            viewer_address: VIEWER,
        }
    }

    /// The bytes are a wire contract: the phone that pins the key verifies them as the design
    /// writes them. So the message is put together here by hand, for each address family,
    /// and the signature is checked over that with the library alone.
    #[test]
    fn the_signature_is_over_the_labelled_message_as_the_design_lays_it_out() {
        let identity = HostIdentity::fixture();
        let session = [7; 32];
        let v6 = IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 7));
        let address_bytes: [(IpAddr, &[u8]); 2] = [
            (VIEWER, b"\x04\xc0\x00\x02\x07"),
            (v6, b"\x06\x20\x01\x0d\xb8\0\0\0\0\0\0\0\0\0\0\0\x07"),
        ];
        for (address, encoded) in address_bytes {
            let signed = Acceptance {
                session: &session,
                host_instance: "inst",
                host_node: "host-fixture",
                viewer_node: "viewer",
                viewer_nonce: &NONCE,
                viewer_address: address,
            };
            let signature = identity.sign(&signed).unwrap();
            let mut laid_out = b"RDX-HOST-IDENTITY/2\0".to_vec();
            laid_out.extend_from_slice(&[7; 32]);
            laid_out.extend_from_slice(b"\x00\x04inst\x00\x0chost-fixture\x00\x06viewer");
            laid_out.extend_from_slice(identity.public_key());
            laid_out.extend_from_slice(&[9; 32]);
            laid_out.extend_from_slice(encoded);
            let key = &identity.public_key()[12..];
            let verifier = ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key);
            assert!(verifier.verify(&laid_out, &signature).is_ok(), "{address}");
        }
    }

    #[test]
    fn a_signature_stands_only_for_its_own_session_nodes_instance_nonce_address_and_key() {
        let identity = HostIdentity::fixture();
        let key = *identity.public_key();
        let (session, other_session) = ([7; 32], [8; 32]);
        let signed = acceptance(&session, ["host-fixture", "viewer-fixture"]);
        let signature = identity.sign(&signed).unwrap();
        assert!(signed.is_signed_by(&key, &signature));
        // A host whose socket is dual-stack sees an IPv4 viewer as its IPv4-mapped address.
        let mapped = Acceptance {
            viewer_address: IpAddr::V6(Ipv4Addr::new(192, 0, 2, 7).to_ipv6_mapped()),
            ..signed
        };
        assert!(mapped.is_signed_by(&key, &signature));

        let relayed = acceptance(&session, ["host-fixture", "other-fixture"]);
        let other_host = acceptance(&session, ["other-fixture", "viewer-fixture"]);
        let replayed = acceptance(&other_session, ["host-fixture", "viewer-fixture"]);
        // The same bytes of names, divided otherwise between the two nodes.
        let shifted = acceptance(&session, ["host-fixturev", "iewer-fixture"]);
        let restarted = Acceptance {
            host_instance: "other",
            ..signed
        };
        let mut nonce = NONCE;
        nonce[31] ^= 1;
        let other_nonce = Acceptance {
            viewer_nonce: &nonce,
            ..signed
        };
        let other_address = Acceptance {
            viewer_address: IpAddr::V4(Ipv4Addr::new(192, 0, 2, 8)),
            ..signed
        };
        let other_family = Acceptance {
            viewer_address: IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0xc000, 0x207)),
            ..signed
        };
        // The IPv4-compatible form of the viewer's address: as long as the mapped one, which
        // stands for the viewer, and other only in its form. It is an IPv6 address of its own.
        let compatible = Acceptance {
            viewer_address: IpAddr::V6(Ipv4Addr::new(192, 0, 2, 7).to_ipv6_compatible()),
            ..signed
        };
        for (case, other) in [
            ("viewer node", relayed),
            ("host node", other_host),
            ("session", replayed),
            ("node boundary", shifted),
            ("host instance", restarted),
            ("viewer nonce", other_nonce),
            ("viewer address", other_address),
            ("viewer address family", other_family),
            ("viewer address form", compatible),
        ] {
            assert!(!other.is_signed_by(&key, &signature), "{case}");
        }

        let another = HostIdentity::fixture();
        assert!(!signed.is_signed_by(another.public_key(), &signature));
        let mut altered = signature;
        altered[63] ^= 1;
        assert!(!signed.is_signed_by(&key, &altered));
        // Not an Ed25519 SPKI: the 32 key bytes are right and what names them is not.
        let mut unnamed = key;
        unnamed[0] ^= 1;
        assert!(!signed.is_signed_by(&unnamed, &signature));
        // The same key's signature over the same body under the first version's label.
        let body = signed.body(&key).unwrap();
        let first_version = identity.0.sign(b"RDX-HOST-IDENTITY/1", &body).unwrap();
        assert!(!signed.is_signed_by(&key, &first_version));
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    mod store {
        use super::super::*;
        use crate::lan::{ExperimentalLanHelper, ExperimentalLanHost};
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        use std::time::Duration;

        const DEVELOPMENT: ExperimentalStoreChannel = ExperimentalStoreChannel::Development;

        /// A private directory of this test's own under the scratch root, never the
        /// installed store.
        struct Root(std::path::PathBuf);
        impl Root {
            fn new() -> Self {
                let nonce: [u8; 16] = crate::lan::random().unwrap();
                let name = u128::from_le_bytes(nonce);
                let path =
                    crate::lan::store::test_root().join(format!("rdx-lan-identity-{name:032x}"));
                std::fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&path)
                    .unwrap();
                Self(path)
            }
            fn names(&self) -> Vec<String> {
                let mut names: Vec<_> = std::fs::read_dir(&self.0)
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                    .collect();
                names.sort();
                names
            }
        }
        impl Drop for Root {
            fn drop(&mut self) {
                let removed = std::fs::remove_dir_all(&self.0);
                // A panic here while a failed test unwinds would abort the whole run.
                if !std::thread::panicking() {
                    removed.expect("could not remove the test's own directory");
                }
            }
        }

        fn soon() -> tokio::time::Instant {
            tokio::time::Instant::now() + Duration::from_secs(3)
        }

        /// A host with LAN hosting off has its identity, and having it holds neither role of
        /// the store: the host and the viewer of the same store both open beside it, with the
        /// same key, and the identity is read again while they hold their roles.
        #[tokio::test]
        async fn the_identity_is_made_and_read_without_taking_a_role_of_the_store() {
            let root = Root::new();
            let identity = HostIdentity::open(root.0.clone(), DEVELOPMENT, soon())
                .await
                .unwrap();
            let host = crate::lan::tests::retry_busy(|| {
                ExperimentalLanHost::open(root.0.clone(), DEVELOPMENT, soon())
            })
            .await;
            let host = host.expect("the inbound role was taken");
            let viewer = crate::lan::tests::retry_busy(|| {
                ExperimentalLanHelper::open(root.0.clone(), DEVELOPMENT, soon())
            })
            .await;
            let viewer = viewer.expect("the outbound role was taken");
            assert_eq!(host.public_key(), identity.public_key());
            assert_eq!(viewer.public_key(), identity.public_key());
            let again = HostIdentity::open(root.0.clone(), DEVELOPMENT, soon()).await;
            assert_eq!(again.unwrap().public_key(), identity.public_key());
        }

        /// A new key beside what an earlier key was trusted for would give the host a second
        /// identity that no pairing knows, so the open fails and writes nothing. A directory
        /// that others could write to holds no identity to trust either.
        #[tokio::test]
        async fn a_store_without_its_identity_or_its_protection_gives_no_key() {
            for damage in ["missing", "corrupt", "another_channel", "open_directory"] {
                let root = Root::new();
                let made = HostIdentity::open(root.0.clone(), DEVELOPMENT, soon()).await;
                made.unwrap();
                let file = root.0.join("identity.json");
                match damage {
                    "missing" => std::fs::remove_file(&file).unwrap(),
                    "corrupt" => std::fs::write(&file, b"{").unwrap(),
                    "another_channel" => {}
                    "open_directory" => {
                        std::fs::set_permissions(&root.0, PermissionsExt::from_mode(0o755)).unwrap()
                    }
                    _ => unreachable!(),
                }
                let before = (root.names(), std::fs::read(&file).ok());
                let channel = match damage {
                    "another_channel" => ExperimentalStoreChannel::Release,
                    _ => DEVELOPMENT,
                };
                let opened = HostIdentity::open(root.0.clone(), channel, soon()).await;
                assert!(opened.is_err(), "{damage}");
                assert_eq!(
                    (root.names(), std::fs::read(&file).ok()),
                    before,
                    "{damage}"
                );
                // The directory is this test's own to remove, whatever was done to it.
                std::fs::set_permissions(&root.0, PermissionsExt::from_mode(0o700)).unwrap();
            }
        }
    }

    /// As the Unix test of the same name: on Windows the role files exist from the store's
    /// creation on, so that neither role is held shows only in both owners opening beside.
    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn the_identity_is_made_and_read_without_taking_a_role_of_the_store() {
        use crate::lan::{ExperimentalLanHelper, ExperimentalLanHost, ExperimentalStoreChannel};
        let soon = || tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let development = ExperimentalStoreChannel::Development;
        let place = crate::lan::store::ProtectedTestRoot::new();
        let identity = super::HostIdentity::open(place.root(), development, soon())
            .await
            .unwrap();
        let host = crate::lan::tests::retry_busy(|| {
            ExperimentalLanHost::open(place.root(), development, soon())
        })
        .await;
        let host = host.expect("the inbound role was taken");
        let viewer = crate::lan::tests::retry_busy(|| {
            ExperimentalLanHelper::open(place.root(), development, soon())
        })
        .await;
        let viewer = viewer.expect("the outbound role was taken");
        assert_eq!(host.public_key(), identity.public_key());
        assert_eq!(viewer.public_key(), identity.public_key());
        let again = super::HostIdentity::open(place.root(), development, soon()).await;
        assert_eq!(again.unwrap().public_key(), identity.public_key());
    }

    /// As the Unix test of the same name, for the damage a file can take on Windows too: a
    /// store whose identity is gone or unreadable gives no key, and no new one is made beside
    /// what the old one was trusted for.
    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn a_store_without_its_identity_gives_no_key() {
        use crate::lan::{ExperimentalStoreChannel, StoreError};
        let soon = || tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let development = ExperimentalStoreChannel::Development;
        for damage in ["missing", "corrupt"] {
            let place = crate::lan::store::ProtectedTestRoot::new();
            let made = super::HostIdentity::open(place.root(), development, soon()).await;
            made.unwrap();
            let file = place.root().join("identity.json");
            match damage {
                "missing" => std::fs::remove_file(&file).unwrap(),
                _ => std::fs::write(&file, b"{").unwrap(),
            }
            let kept = || {
                let mut names: Vec<_> = std::fs::read_dir(place.root())
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name())
                    .collect();
                names.sort();
                (names, std::fs::read(&file).ok())
            };
            let before = kept();
            let opened = super::HostIdentity::open(place.root(), development, soon()).await;
            assert!(matches!(opened, Err(StoreError::Corrupt)), "{damage}");
            assert_eq!(kept(), before, "{damage}");
        }
    }
}
