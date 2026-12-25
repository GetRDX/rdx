//! The 12-byte clear header, the checks made before any state changes, and packet protection (docs/direct.md §4.3,
//! §5.1, §5.4).

use zeroize::Zeroizing;

use crate::aead::{Aead, KEY_LEN, NONCE_LEN, TAG_LEN};
use crate::numbers::ReplayWindow;

/// The clear header's bytes.
pub const HEADER_LEN: usize = 12;
/// What every packet carries besides its body: the header and the tag.
pub const OVERHEAD: usize = HEADER_LEN + TAG_LEN;

/// The 12-byte clear header: vflags (the protocol's version byte, from the key), type, the receiver's id and the
/// packet number (u48), big-endian.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub packet_type: u8,
    /// The receiver's id: Direct's conn_id, the guest's channel id.
    pub conn_id: u32,
    pub pn: u64,
}

impl Header {
    /// The header's bytes with `vflags` in its first byte.
    pub fn encode(&self, vflags: u8) -> [u8; HEADER_LEN] {
        let mut out = [0u8; HEADER_LEN];
        out[0] = vflags;
        out[1] = self.packet_type;
        out[2..6].copy_from_slice(&self.conn_id.to_be_bytes());
        out[6..12].copy_from_slice(&self.pn.to_be_bytes()[2..]);
        out
    }
}

/// A protocol's packet types for one receiver: which it takes, and the lengths each may have. Direct's and the
/// guest's tables are their own; a type neither direction of a protocol names is one its receivers drop.
pub trait PacketTable {
    /// Whether this receiver takes packets of `packet_type` (§5.4 step 3: a type valid for this direction).
    fn takes(&self, packet_type: u8) -> bool;
    /// Whether `length`, the whole packet's, is right for `packet_type` in an attempt of `datagram_size` (step 5).
    fn length_ok(&self, packet_type: u8, length: usize, datagram_size: usize) -> bool;
}

/// §5.4 steps 1-5, pure checks before anything else happens: a length from OVERHEAD to `datagram_size`, the
/// version byte `vflags`, a type the table takes, the receiver's own id and the type's length.
pub fn precheck(
    bytes: &[u8],
    vflags: u8,
    table: &impl PacketTable,
    own_id: u32,
    datagram_size: usize,
) -> Option<Header> {
    if bytes.len() < OVERHEAD || bytes.len() > datagram_size || bytes[0] != vflags {
        return None;
    }
    let packet_type = bytes[1];
    if !table.takes(packet_type) {
        return None;
    }
    let conn_id = u32::from_be_bytes(bytes[2..6].try_into().expect("four bytes"));
    if conn_id != own_id || !table.length_ok(packet_type, bytes.len(), datagram_size) {
        return None;
    }
    let mut pn_bytes = [0u8; 8];
    pn_bytes[2..].copy_from_slice(&bytes[6..12]);
    Some(Header {
        packet_type,
        conn_id,
        pn: u64::from_be_bytes(pn_bytes),
    })
}

/// §5.4 steps 1-8: the checks under the key's vflags, the replay pre-check, the AEAD open and, only once the packet
/// opened, the replay update. The header and the plaintext.
pub fn open<'a, A: Aead>(
    bytes: &'a mut [u8],
    table: &impl PacketTable,
    own_id: u32,
    datagram_size: usize,
    key: &PacketKey<A>,
    replay: &mut ReplayWindow,
) -> Option<(Header, &'a [u8])> {
    let (header, plain) = open_unrecorded(bytes, table, own_id, datagram_size, key, |pn| {
        replay.check(pn)
    })?;
    replay.update(header.pn);
    Some((header, plain))
}

/// [`open`] without the replay update, for a receiver that keeps more than one window: `is_fresh` is the replay
/// pre-check (§4.5), and the caller records the number where it belongs once the packet opened.
pub fn open_unrecorded<'a, A: Aead>(
    bytes: &'a mut [u8],
    table: &impl PacketTable,
    own_id: u32,
    datagram_size: usize,
    key: &PacketKey<A>,
    is_fresh: impl FnOnce(u64) -> bool,
) -> Option<(Header, &'a [u8])> {
    let header = precheck(bytes, key.vflags(), table, own_id, datagram_size)?;
    if !is_fresh(header.pn) {
        return None;
    }
    let (clear, sealed) = bytes.split_at_mut(HEADER_LEN);
    let plain = key.open(header.pn, clear, sealed)?;
    Some((header, plain))
}

/// Seals header ‖ body into `out` (cleared first); the body is padded with zeros to `body_len`. The header carries
/// the key's vflags, authenticated with the rest of it.
pub fn seal<A: Aead>(
    key: &PacketKey<A>,
    header: Header,
    body: &[u8],
    body_len: usize,
    out: &mut Vec<u8>,
) {
    debug_assert!(body.len() <= body_len);
    out.clear();
    out.extend_from_slice(&header.encode(key.vflags()));
    out.extend_from_slice(body);
    out.resize(HEADER_LEN + body_len, 0);
    let tag = {
        let (clear, plain) = out.split_at_mut(HEADER_LEN);
        key.seal(header.pn, clear, plain)
    };
    out.extend_from_slice(&tag);
}

/// Nonce = iv XOR (six zero bytes ‖ pn as six big-endian bytes) (§4.3).
pub fn nonce_bytes(iv: &[u8; NONCE_LEN], pn: u64) -> [u8; NONCE_LEN] {
    let mut out = *iv;
    let pn_bytes = pn.to_be_bytes();
    for (index, byte) in pn_bytes[2..].iter().enumerate() {
        out[6 + index] ^= byte;
    }
    out
}

/// One direction's key and IV, and the version byte of the only packets it seals and opens. The IV is zeroized when
/// it drops; the cipher's key as its backend allows (§4.6).
///
/// There is no key without a version byte, so none can be made for one protocol or version and used for another by
/// forgetting to say which.
pub struct PacketKey<A: Aead> {
    aead: A,
    iv: Zeroizing<[u8; NONCE_LEN]>,
    vflags: u8,
}

impl<A: Aead> PacketKey<A> {
    pub fn new(vflags: u8, key: &[u8; KEY_LEN], iv: &[u8; NONCE_LEN]) -> Self {
        Self {
            aead: A::new(key),
            iv: Zeroizing::new(*iv),
            vflags,
        }
    }

    /// The vflags of every packet this key seals, and of the only packets it opens.
    pub fn vflags(&self) -> u8 {
        self.vflags
    }

    /// Encrypts `body` in place and returns the tag; the header is the AAD.
    pub fn seal(&self, pn: u64, header: &[u8], body: &mut [u8]) -> [u8; TAG_LEN] {
        self.aead
            .seal_in_place(&nonce_bytes(&self.iv, pn), header, body)
    }

    /// Opens ciphertext followed by its tag in place; the plaintext on success.
    pub fn open<'a>(&self, pn: u64, header: &[u8], sealed: &'a mut [u8]) -> Option<&'a mut [u8]> {
        self.aead
            .open_in_place(&nonce_bytes(&self.iv, pn), header, sealed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{hex, unhex};

    #[test]
    fn nonce_construction() {
        let iv: [u8; 12] = unhex("000102030405060708090a0b").try_into().unwrap();
        assert_eq!(hex(&nonce_bytes(&iv, 0)), "000102030405060708090a0b");
        assert_eq!(hex(&nonce_bytes(&iv, 1)), "000102030405060708090a0a");
        assert_eq!(
            hex(&nonce_bytes(&iv, (1 << 48) - 2)),
            "000102030405f9f8f7f6f5f5"
        );
    }

    /// Sealing and opening, for each backend this build has.
    #[cfg(any(feature = "ring", feature = "rustcrypto"))]
    mod sealing {
        use super::super::*;
        use crate::testutil::{hex, unhex};

        /// A receiver's table for these tests: type 0x10 at the full datagram size, 0x20 with a 64-byte body.
        struct Table;

        const FULL: u8 = 0x10;
        const SHORT: u8 = 0x20;

        impl PacketTable for Table {
            fn takes(&self, packet_type: u8) -> bool {
                matches!(packet_type, FULL | SHORT)
            }

            fn length_ok(&self, packet_type: u8, length: usize, datagram_size: usize) -> bool {
                match packet_type {
                    FULL => length == datagram_size,
                    SHORT => length == OVERHEAD + 64,
                    _ => false,
                }
            }
        }

        fn sealed<A: Aead>(
            key: &PacketKey<A>,
            packet_type: u8,
            pn: u64,
            body_len: usize,
        ) -> Vec<u8> {
            let mut out = Vec::new();
            let header = Header {
                packet_type,
                conn_id: 4,
                pn,
            };
            seal(key, header, &[1, 2, 3], body_len, &mut out);
            out
        }

        /// RFC 8439 §2.8.2 through a key whose IV is the vector's nonce, so that packet number 0 leaves it unchanged.
        fn seals_the_rfc8439_vector<A: Aead>() {
            let key: [u8; 32] =
                unhex("808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f")
                    .try_into()
                    .unwrap();
            let nonce: [u8; 12] = unhex("070000004041424344454647").try_into().unwrap();
            let aad = unhex("50515253c0c1c2c3c4c5c6c7");
            let plaintext = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
            let packet_key = PacketKey::<A>::new(0x40, &key, &nonce);
            let mut body = plaintext.to_vec();
            let tag = packet_key.seal(0, &aad, &mut body);
            assert_eq!(
                hex(&body),
                "d31a8d34648e60db7b86afbc53ef7ec2a4aded51296e08fea9e2b5a736ee62d63dbea45e8ca9671282fafb69da92728b\
                 1a71de0a9e060b2905d6a5b67ecd3b3692ddbd7f2d778b8c9803aee328091b58fab324e4fad675945585808b4831d7bc3f\
                 f4def08e4b7a9de576d26586cec64b6116"
            );
            assert_eq!(hex(&tag), "1ae10b594f09e26a7e902ecbd0600691");
            let mut sealed = [body.clone(), tag.to_vec()].concat();
            assert_eq!(packet_key.open(0, &aad, &mut sealed).unwrap(), plaintext);
            let mut tampered = [body, tag.to_vec()].concat();
            tampered[3] ^= 1;
            assert!(packet_key.open(0, &aad, &mut tampered).is_none());
            assert!(packet_key.open(0, &aad, &mut [0; TAG_LEN - 1]).is_none());
        }

        /// The version byte is the caller's and the key's: a guest packet (0xC0) is refused by a Direct version 2
        /// receiver (0x80) holding the same key bytes, before the open, and a copy relabelled 0x80 fails the open,
        /// since the header is the associated data. A type outside the table and another receiver's id stop at the
        /// checks.
        fn opens_only_under_its_own_version_byte_and_table<A: Aead>() {
            let (key, iv) = ([7; 32], [9; 12]);
            let guest = PacketKey::<A>::new(0xC0, &key, &iv);
            let direct = PacketKey::<A>::new(0x80, &key, &iv);
            let packet = sealed(&guest, SHORT, 3, 64);
            let mut window = ReplayWindow::default();
            assert!(open(&mut packet.clone(), &Table, 4, 1200, &guest, &mut window).is_some());
            let mut window = ReplayWindow::default();
            assert!(precheck(&packet, 0x80, &Table, 4, 1200).is_none());
            assert!(open(&mut packet.clone(), &Table, 4, 1200, &direct, &mut window).is_none());
            let mut relabelled = packet.clone();
            relabelled[0] = 0x80;
            assert!(precheck(&relabelled, 0x80, &Table, 4, 1200).is_some());
            assert!(open(&mut relabelled, &Table, 4, 1200, &direct, &mut window).is_none());
            assert_eq!(
                format!("{window:?}"),
                format!("{:?}", ReplayWindow::default())
            );
            let mut unknown = packet.clone();
            unknown[1] = 0x30;
            assert!(
                precheck(&unknown, 0xC0, &Table, 4, 1200).is_none(),
                "a type outside the table"
            );
            assert!(
                precheck(&packet, 0xC0, &Table, 5, 1200).is_none(),
                "another receiver"
            );
            assert!(
                precheck(&packet[..OVERHEAD + 63], 0xC0, &Table, 4, 1200).is_none(),
                "length"
            );
            assert!(
                precheck(&packet, 0xC0, &Table, 4, OVERHEAD + 63).is_none(),
                "above the datagram size"
            );
        }

        /// §4.5: a replay is dropped before the open, and a packet that fails to open (a corrupted tag or header)
        /// changes nothing in the window, so the genuine packet of that number still opens.
        fn open_rejects_replays_and_tampering_without_state_change<A: Aead>() {
            let key = PacketKey::<A>::new(0x40, &[3; 32], &[5; 12]);
            let mut replay = ReplayWindow::default();
            let packet = sealed(&key, SHORT, 10, 64);
            assert!(open(&mut packet.clone(), &Table, 4, 1200, &key, &mut replay).is_some());
            assert!(open(&mut packet.clone(), &Table, 4, 1200, &key, &mut replay).is_none());
            let before = format!("{replay:?}");
            let mut tampered = sealed(&key, SHORT, 11, 64);
            let last = tampered.len() - 1;
            tampered[last] ^= 1;
            assert!(open(&mut tampered, &Table, 4, 1200, &key, &mut replay).is_none());
            assert_eq!(
                format!("{replay:?}"),
                before,
                "a corrupted tag changes nothing"
            );
            let mut header_changed = sealed(&key, SHORT, 12, 64);
            header_changed[11] ^= 1;
            assert!(open(&mut header_changed, &Table, 4, 1200, &key, &mut replay).is_none());
            assert_eq!(format!("{replay:?}"), before);
            let mut genuine = sealed(&key, SHORT, 11, 64);
            assert!(open(&mut genuine, &Table, 4, 1200, &key, &mut replay).is_some());
        }

        /// The packet tests for one backend, in a module of its name.
        macro_rules! backend_tests {
            ($module:ident, $backend:ty, $feature:literal) => {
                #[cfg(feature = $feature)]
                mod $module {
                    #[test]
                    fn seals_the_rfc8439_vector() {
                        super::seals_the_rfc8439_vector::<$backend>();
                    }

                    #[test]
                    fn a_packet_opens_only_under_its_own_version_byte_and_table() {
                        super::opens_only_under_its_own_version_byte_and_table::<$backend>();
                    }

                    #[test]
                    fn open_rejects_replays_and_tampering_without_state_change() {
                        super::open_rejects_replays_and_tampering_without_state_change::<$backend>(
                        );
                    }
                }
            };
        }

        backend_tests!(ring, crate::aead::Ring, "ring");
        backend_tests!(rustcrypto, crate::aead::RustCrypto, "rustcrypto");

        /// The guest seals with RustCrypto and Direct with ring: for one key, header and body both give the same bytes,
        /// and each opens what the other sealed.
        #[cfg(all(feature = "ring", feature = "rustcrypto"))]
        #[test]
        fn both_backends_seal_identically_and_open_each_other() {
            use crate::aead::{Ring, RustCrypto};
            let (key, iv) = ([0x5a; 32], [0xa5; 12]);
            let ring = PacketKey::<Ring>::new(0xC0, &key, &iv);
            let rustcrypto = PacketKey::<RustCrypto>::new(0xC0, &key, &iv);
            for (pn, body_len) in [(0, 3), (1, 64), ((1 << 48) - 2, 1352)] {
                let from_ring = sealed(&ring, FULL, pn, body_len);
                let from_rustcrypto = sealed(&rustcrypto, FULL, pn, body_len);
                assert_eq!(from_ring, from_rustcrypto, "pn {pn}");
                let size = from_ring.len();
                let mut window = ReplayWindow::default();
                let mut bytes = from_ring.clone();
                let opened = open(&mut bytes, &Table, 4, size, &rustcrypto, &mut window);
                assert_eq!(opened.map(|(_, plain)| plain.len()), Some(body_len));
                let mut window = ReplayWindow::default();
                let mut bytes = from_rustcrypto;
                let opened = open(&mut bytes, &Table, 4, size, &ring, &mut window);
                assert_eq!(opened.map(|(_, plain)| plain.len()), Some(body_len));
            }
        }
    }
}
