//! What a session negotiates at admission from session protocol 4 on, and the words a host
//! ends a session with (the standalone Direct session design, "Admission: transport and
//! features" and "Signaling kinds").
//!
//! The exchange follows the trust verdict and cannot change it: a host reads what a peer asks
//! for only once it let the peer in. A session made by the older handshake has no exchange
//! and is always [`Transport::Webrtc`] with no features. The signal path goes by the transport
//! admission recorded: the kinds of a `direct` session are carried in such a session alone.

use crate::{access::AccessEnd, connection::PeerIdentity, HostInstance};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// What carries a session's media. A `direct` session has no WebRTC peer and never carries
/// `Offer`, `Answer` or `Ice`; a `webrtc` session never carries `Direct`, `Control` or
/// `Ended`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    Webrtc,
    Direct,
}

/// The joining side may send input.
pub const FEATURE_INPUT: &str = "input";
/// The joining side reports its display area and the host captures at that size.
pub const FEATURE_VIEWPORT: &str = "viewport";
/// The host sends its cursor's shapes, and the joining side says who draws the cursor: the
/// RDXI cursor kinds of `rdx-input` (`MODE` 0x40 from the viewer; `HELLO` 0x81, `SHAPE` 0x82,
/// `SELECT` 0x83 and `DEFAULT` 0x84 from the host) as `control` signals, only on a `direct`
/// session that settled this feature.
pub const FEATURE_CURSOR: &str = "cursor";
/// Clipboard text is moved on a `direct` session, always started by the viewer: the clipboard
/// signal and its one-slot lane, only when both ends settled this feature.
pub const FEATURE_CLIPBOARD: &str = "clipboard";
/// The viewer may ask whether the host's clipboard changed (`RequestChanged`), which a session
/// that syncs its clipboard does on copy keys and on an interval, on a session that settled
/// `clipboard`, only when both ends settled this feature. A peer that did not settle it rejects
/// `RequestChanged`. It is settled on either transport when the host honours it. It changes
/// nobody's admission.
pub const FEATURE_CLIPBOARD_KEYS: &str = "clipboard-keys";
/// Pictures move on a session that settled `clipboard`, only when both ends settled this
/// feature. A peer that did not settle it rejects `BeginImage`. It is settled on either
/// transport when the host honours it. It changes nobody's admission.
pub const FEATURE_CLIPBOARD_IMAGES: &str = "clipboard-images";
/// Quality controls on a `direct` session: QUALITY_REQUEST (`rdx_input::quality`, kind 0x44)
/// from the joining side and QUALITY_STATE (0x88) from the host, as `control` signals, only on
/// a `direct` session that settled this feature. No host answers it until unit q5.
pub const FEATURE_QUALITY: &str = "quality";
/// The host's system sound on a `direct` session (the Direct audio design): UDP type 0x30
/// over the session's Direct attempts, and AUDIO_STATE (`rdx_input::audio`, kind 0x89) from
/// the host as a `control` signal, only on a `direct` session that settled this feature. A
/// host answers it only when it can capture this session's sound and its audio setting is
/// on, and never in a `webrtc` session, whose sound is its peer's own. No host answers it
/// until unit a4.
pub const FEATURE_AUDIO: &str = "audio";
/// Switching between the host's displays on a `direct` session (the display-switch design):
/// DISPLAY_SELECT (`rdx_input::displays`, kind 0x45) and DISPLAY_READY (0x46) from the
/// joining side and DISPLAY_STATE (0x8a) from the host, as `control` signals, only on a
/// `direct` session that settled this feature. The list carries numbers only, never a
/// display's name, and is read only inside an admitted session. No host answers it until unit
/// 4a.
pub const FEATURE_DISPLAYS: &str = "displays";
/// One application's window in place of the desktop, on a `direct` session (the app-stream
/// design): APP_OPEN (`rdx_input::app_window`, kind 0x47) and APP_WINDOW_SIZE (0x48) from the
/// joining side and APP_WINDOW_STATE (0x8b) and APP_ICON (0x8c) from the host, as `control`
/// signals, only on a `direct` session that settled this feature. Only a macOS host of the
/// development channel answers it.
pub const FEATURE_APP_WINDOW: &str = "app-window";
/// Stills on a `direct` session (the native-screenshot design): lossless PNG pictures of the
/// host's displays or of the application window the session shows, which the viewer asks for
/// with the still signal and its one-slot lane (`crate::still`), only on a `direct` session
/// that settled this feature. A host answers it only where it can take stills. It changes
/// nobody's admission.
pub const FEATURE_STILLS: &str = "stills";
/// Explicit Congestion Notification (RFC 9331 L4S/ECT(1)) on a `direct` v2 session: the host
/// marks validated video datagrams with ECT(1) and the viewer echoes authenticated ECT(1)/CE
/// counts in bytes 46..48 and 61..63 of FEEDBACK. Older peers leave this unsettled and keep
/// those bytes zero. It changes nobody's admission.
pub const FEATURE_ECN: &str = "ecn";
/// Direct v2 low-latency wire extensions on a `direct` session: compact PING/PONG (64 B
/// keepalives with periodic full-MTU PMTUD), unpadded final video data shards, adaptive
/// zero-parity FEC (`m = 0`) on clean NACK paths, and (when `audio` is also settled) 20 ms
/// low-data Opus (`CODEC_OPUS_20MS = 2`). Kept separate from [`FEATURE_ECN`] so pre-existing
/// ECN-only peers never receive wire formats they cannot decode. It changes nobody's admission.
pub const FEATURE_V2_LOW_LATENCY: &str = "v2-ll";
/// HEVC Range Extensions Main 4:4:4 (`VideoCodec::Hevc444`, wire id 5 / bit 4) on a `direct`
/// session: the viewer includes bit 4 in DM_OFFER only when both ends settled this feature
/// and the local presenter probes hardware 4:4:4 decode. It changes nobody's admission.
pub const FEATURE_HEVC_444: &str = "hevc-444";
/// Viewer-to-host microphone forwarding on a `direct` session: UDP type 0x31 over the session's
/// Direct attempts, and MIC_REQUEST (`rdx_input::mic`, kind 0x49) from the joining side plus
/// MIC_STATE (kind 0x8d) from the host as `control` signals, only on a `direct` session that
/// settled this feature. It changes nobody's admission.
pub const FEATURE_MICROPHONE: &str = "microphone";

const MAX_FEATURES: usize = 16;
const MAX_FEATURE_NAME: usize = 24;

/// The feature names of one admission frame: what the joining side asks for, or what the
/// host will honour of it. The list is open: a host ignores a name it does not know, so a
/// later name needs no new protocol number. At most 16 names, each 1 to 24 characters of
/// `a-z`, `0-9` and `-`, none twice; anything else is a protocol error and never a shorter
/// list.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Vec<String>", into = "Vec<String>")]
pub struct Features(Vec<String>);

/// A list that is no feature list: too many names, a name outside the alphabet or length, or
/// one name twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidFeatures;

impl std::fmt::Display for InvalidFeatures {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("invalid feature list")
    }
}

impl std::error::Error for InvalidFeatures {}

impl Features {
    pub fn new(names: Vec<String>) -> Result<Self, InvalidFeatures> {
        let is_name = |name: &String| {
            (1..=MAX_FEATURE_NAME).contains(&name.len())
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        };
        let is_repeated = |(index, name): (usize, &String)| names[..index].contains(name);
        if names.len() <= MAX_FEATURES
            && names.iter().all(is_name)
            && !names.iter().enumerate().any(is_repeated)
        {
            Ok(Self(names))
        } else {
            Err(InvalidFeatures)
        }
    }

    pub fn names(&self) -> &[String] {
        &self.0
    }

    pub fn contains(&self, name: &str) -> bool {
        self.0.iter().any(|held| held == name)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The names of this list that `honoured` holds too, in this list's order: what a host
    /// answers a request with. A name the host does not know is left out, and no name is
    /// answered that was not asked for.
    #[cfg(feature = "host")]
    pub(crate) fn kept_by(&self, honoured: &Features) -> Features {
        let is_honoured = |name: &&String| honoured.contains(name);
        Features(self.0.iter().filter(is_honoured).cloned().collect())
    }

    /// Whether every name of this list is one of `asked`: what a joining side requires of the
    /// list a host answered with.
    pub(crate) fn is_within(&self, asked: &Features) -> bool {
        self.0.iter().all(|name| asked.contains(name))
    }
}

impl TryFrom<Vec<String>> for Features {
    type Error = InvalidFeatures;

    fn try_from(names: Vec<String>) -> Result<Self, InvalidFeatures> {
        Self::new(names)
    }
}

impl From<Features> for Vec<String> {
    fn from(features: Features) -> Self {
        features.0
    }
}

/// What the joining side asks of a desktop session at admission: the transport, and the
/// features it would use. The default is what the retired Electron viewer's bridge asked for:
/// `webrtc` with no features.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopRequest {
    pub transport: Transport,
    pub features: Features,
}

impl Default for DesktopRequest {
    fn default() -> Self {
        Self {
            transport: Transport::Webrtc,
            features: Features::default(),
        }
    }
}

/// Why a host ends a `direct` session, as its last frame says it. The joining side uses the
/// word only to tell the person why. A host fault is never [`EndReason::AccessRemoved`]: the
/// mapping follows `AccessEnd`, whose faults and `unverifiable` are
/// [`EndReason::AccessUnverified`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndReason {
    /// The grant was removed, or the LAN pairing was.
    AccessRemoved,
    /// The host could not confirm the device's access. Nothing was taken away from it.
    AccessUnverified,
    /// The host stopped hosting on the local network while it ran. The pairing is kept, so
    /// this is never said as a pairing that was removed. Only a session that joined over LAN
    /// is told it.
    LanHostingOff,
    /// The host is stopping.
    HostStopped,
}

impl EndReason {
    /// The word for a session that ended for its peer's access. None for an end the peer is
    /// told nothing of: one that lost its identity is told nothing, as at admission.
    pub fn for_access_end(end: AccessEnd) -> Option<Self> {
        match end {
            AccessEnd::NotGranted | AccessEnd::LeaseWithdrawn => Some(Self::AccessRemoved),
            AccessEnd::LanHostingOff => Some(Self::LanHostingOff),
            // A closed store is no fault of the host's, and it took no pairing away either:
            // the host only can no longer say that the device may stay.
            AccessEnd::Unverifiable
            | AccessEnd::WatchStopped
            | AccessEnd::WatchStalled
            | AccessEnd::LanStoreClosed
            | AccessEnd::LeaseLapsed => Some(Self::AccessUnverified),
            AccessEnd::IdentityLost => None,
        }
    }

    /// What the person at the joining side is told of a session that its host ended with
    /// this word. `host` is the host as this side verified it, which says whether the session
    /// was let in over Tailscale or by a pairing. The sentence says what the host's word
    /// says and no more, and names no device.
    pub fn told(self, host: &PeerIdentity) -> &'static str {
        match (self, host) {
            (Self::AccessRemoved, PeerIdentity::Tailscale(_)) => GRANT_REMOVED,
            #[cfg(feature = "experimental-lan")]
            (Self::AccessRemoved, PeerIdentity::Lan(_)) => PAIRING_REMOVED,
            (Self::AccessUnverified, _) => ACCESS_UNVERIFIED,
            (Self::LanHostingOff, _) => LAN_HOSTING_OFF,
            (Self::HostStopped, _) => HOST_STOPPED,
        }
    }
}

const GRANT_REMOVED: &str = "This device is no longer authorized to connect to that host. Its owner can authorize it in the Tailscale admin console; rdx host access on that host prints the lines to add.";
#[cfg(feature = "experimental-lan")]
const PAIRING_REMOVED: &str = "The pairing with that host was removed.";
const ACCESS_UNVERIFIED: &str = "That host could not confirm this device's access and ended the session. Nothing was taken away from this device.";
const LAN_HOSTING_OFF: &str =
    "That host turned LAN hosting off and ended the session. The pairing with that host is kept.";
const HOST_STOPPED: &str = "The host stopped.";

/// The 32 bytes that tie a Direct attempt's keys to the admitted connection: the session,
/// both verified identities and, over LAN, the TLS exporter. `rdx-direct-media` takes them
/// as they are and knows nothing of what went in.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct DirectBinding([u8; 32]);

/// What a binding is made of, each part as the end that computes it verified it.
pub(crate) struct BindingParts<'a> {
    pub session: &'a [u8; 32],
    pub host_instance: &'a HostInstance,
    pub host: &'a PeerIdentity,
    pub viewer: &'a PeerIdentity,
    /// The `EXPORTER-Channel-Binding` value of the session's own TLS connection. None over
    /// Tailscale, which has no TLS.
    #[cfg(feature = "experimental-lan")]
    pub exporter: Option<&'a [u8; 32]>,
    /// The host's key that the acceptance carried and this end holds for the session.
    pub host_key: Option<&'a HostKey>,
}

/// What begins the bytes a binding is the hash of.
const BINDING_LABEL: &[u8] = b"rdx-direct-media/2 binding";
const PATH_TAILSCALE: u8 = 1;
#[cfg(feature = "experimental-lan")]
const PATH_LAN: u8 = 2;

impl DirectBinding {
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// `SHA-256(label || path || session || host_instance || len16(host_id) || host_id ||
    /// len16(viewer_id) || viewer_id || exporter || host_key)`, lengths big-endian and the
    /// hosting instance as its 64 characters.
    ///
    /// Over Tailscale the path is 1, the ids are the two node ids, the exporter is 32 zero
    /// bytes, and the key part is 0x01 and the 44-byte key when the acceptance carried one,
    /// else 0x00. Over LAN the path is 2, the ids are the two 44-byte keys pinned in TLS, the
    /// exporter is that connection's own, and the key part is 0x00: TLS proved the key.
    ///
    /// None for what no binding can be made of: two ends that were not verified the same
    /// way, a LAN connection without its exporter, or an id too long to say the length of.
    pub(crate) fn of(parts: &BindingParts<'_>) -> Option<Self> {
        let no_exporter = [0; 32];
        let (path, host, viewer, exporter, host_key) = match (parts.host, parts.viewer) {
            (PeerIdentity::Tailscale(host), PeerIdentity::Tailscale(viewer)) => (
                PATH_TAILSCALE,
                host.as_str().as_bytes(),
                viewer.as_str().as_bytes(),
                &no_exporter,
                parts.host_key,
            ),
            #[cfg(feature = "experimental-lan")]
            (PeerIdentity::Lan(host), PeerIdentity::Lan(viewer)) => (
                PATH_LAN,
                host.as_bytes().as_slice(),
                viewer.as_bytes().as_slice(),
                // The exporter of no connection ties the keys to nothing.
                parts
                    .exporter
                    .filter(|exporter| **exporter != no_exporter)?,
                None,
            ),
            #[cfg(feature = "experimental-lan")]
            _ => return None,
        };
        let mut hash = Sha256::new();
        hash.update(BINDING_LABEL);
        hash.update([path]);
        hash.update(parts.session);
        hash.update(parts.host_instance.as_str());
        for id in [host, viewer] {
            hash.update(u16::try_from(id.len()).ok()?.to_be_bytes());
            hash.update(id);
        }
        hash.update(exporter);
        match host_key {
            Some(key) => {
                hash.update([1]);
                hash.update(key);
            }
            None => hash.update([0]),
        }
        Some(Self(hash.finalize().into()))
    }
}

/// The host's long-term Ed25519 key as its 44-byte SPKI, as the acceptance of a `direct`
/// session over Tailscale carried it: on the joining side once its signature verified, on the
/// host the key it signed with. It admits nobody and no decision reads it.
pub type HostKey = [u8; 44];

#[cfg(test)]
mod tests {
    use super::*;

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn a_feature_list_holds_at_most_16_names_of_the_wire_alphabet() {
        let longest = "a".repeat(24);
        let accepted =
            Features::new(names(&["input", "viewport", "x-9", longest.as_str()])).unwrap();
        assert!(accepted.contains("input") && !accepted.contains("cursor"));
        let sixteen = (0..16).map(|index| format!("f-{index}")).collect();
        assert!(Features::new(sixteen).is_ok());
        assert!(Features::new(Vec::new()).unwrap().is_empty());

        let too_long = "a".repeat(25);
        for rejected in [
            (0..17).map(|index| format!("f-{index}")).collect(),
            names(&["input", "viewport", "input"]),
            names(&[""]),
            names(&[too_long.as_str()]),
            names(&["Input"]),
            names(&["in put"]),
            names(&["in_put"]),
            names(&["input", "vi\u{e9}w"]),
        ] {
            assert_eq!(Features::new(rejected), Err(InvalidFeatures));
        }
    }

    /// Every reason a session ends for access. The match makes a new one fail to compile
    /// here until it is listed.
    fn access_ends() -> [AccessEnd; 9] {
        use AccessEnd::*;
        let all = [
            NotGranted,
            IdentityLost,
            Unverifiable,
            WatchStopped,
            WatchStalled,
            LeaseWithdrawn,
            LanStoreClosed,
            LanHostingOff,
            LeaseLapsed,
        ];
        for end in all {
            match end {
                NotGranted | IdentityLost | Unverifiable | WatchStopped | WatchStalled
                | LeaseWithdrawn | LanStoreClosed | LanHostingOff | LeaseLapsed => {}
            }
        }
        all
    }

    #[test]
    fn a_host_fault_or_an_unanswered_check_is_never_told_as_access_removed() {
        for end in access_ends() {
            let told = EndReason::for_access_end(end);
            if end.is_fault() || end == AccessEnd::Unverifiable {
                assert_eq!(told, Some(EndReason::AccessUnverified), "{}", end.word());
            }
        }
        assert_eq!(EndReason::for_access_end(AccessEnd::IdentityLost), None);
        assert_eq!(
            EndReason::for_access_end(AccessEnd::NotGranted),
            Some(EndReason::AccessRemoved)
        );
    }

    /// A host that stops hosting on the local network, or closes its store, keeps its
    /// pairings. The device it ends a session with must not read that its pairing is gone
    /// and pair again for nothing.
    #[cfg(feature = "experimental-lan")]
    #[test]
    fn a_host_that_keeps_the_pairing_never_says_that_it_was_removed() {
        let told = EndReason::for_access_end(AccessEnd::LanHostingOff);
        assert_eq!(told, Some(EndReason::LanHostingOff));
        let closed = EndReason::for_access_end(AccessEnd::LanStoreClosed);
        assert_eq!(closed, Some(EndReason::AccessUnverified));
        let forgotten = EndReason::for_access_end(AccessEnd::LeaseWithdrawn);
        assert_eq!(forgotten, Some(EndReason::AccessRemoved));
        let host = key(1);
        assert_ne!(
            EndReason::LanHostingOff.told(&host),
            EndReason::AccessRemoved.told(&host)
        );
    }

    fn node(name: &str) -> PeerIdentity {
        PeerIdentity::Tailscale(crate::NodeId::try_from(name.to_owned()).unwrap())
    }

    const SPKI_PREFIX: [u8; 12] = [
        0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
    ];

    /// The LAN identity whose 32 key bytes are all `byte`.
    #[cfg(feature = "experimental-lan")]
    fn key(byte: u8) -> PeerIdentity {
        PeerIdentity::Lan(crate::Ed25519Spki::parse(&host_key(byte)).unwrap())
    }

    fn host_key(byte: u8) -> HostKey {
        let mut key = [byte; 44];
        key[..12].copy_from_slice(&SPKI_PREFIX);
        key
    }

    fn instance(digit: char) -> HostInstance {
        digit.to_string().repeat(64).parse().unwrap()
    }

    /// The binding of the session `[7; 32]` of the hosting instance `a`, between `host` and
    /// `viewer`, with the exporter and the host key given.
    fn bound(
        [host, viewer]: [&PeerIdentity; 2],
        exporter: Option<[u8; 32]>,
        host_key: Option<HostKey>,
    ) -> Option<DirectBinding> {
        #[cfg(not(feature = "experimental-lan"))]
        let _ = exporter;
        DirectBinding::of(&BindingParts {
            session: &[7; 32],
            host_instance: &instance('a'),
            host,
            viewer,
            #[cfg(feature = "experimental-lan")]
            exporter: exporter.as_ref(),
            host_key: host_key.as_ref(),
        })
    }

    /// Both ends of a session make these bytes by themselves and never send them, so the
    /// layout is a contract between this build and any later one. It is put together here by
    /// hand, as the design writes it, and hashed with the library alone.
    #[test]
    fn the_binding_is_the_hash_of_its_parts_as_the_design_lays_them_out() {
        let (host, viewer) = (node("host-fixture"), node("viewer"));
        let mut laid_out = b"rdx-direct-media/2 binding\x01".to_vec();
        laid_out.extend_from_slice(&[7; 32]);
        laid_out.extend_from_slice("a".repeat(64).as_bytes());
        laid_out.extend_from_slice(b"\x00\x0chost-fixture\x00\x06viewer");
        laid_out.extend_from_slice(&[0; 32]);
        let without_key = [laid_out.as_slice(), &[0]].concat();
        let with_key = [laid_out.as_slice(), &[1], &host_key(9)].concat();
        for (key, bytes) in [(None, without_key), (Some(host_key(9)), with_key)] {
            let binding = bound([&host, &viewer], None, key).unwrap();
            let expected: [u8; 32] = Sha256::digest(&bytes).into();
            assert_eq!(binding.as_bytes(), &expected, "{}", key.is_some());
        }

        #[cfg(feature = "experimental-lan")]
        {
            let mut laid_out = b"rdx-direct-media/2 binding\x02".to_vec();
            laid_out.extend_from_slice(&[7; 32]);
            laid_out.extend_from_slice("a".repeat(64).as_bytes());
            for key in [host_key(1), host_key(2)] {
                laid_out.extend_from_slice(&[0, 44]);
                laid_out.extend_from_slice(&key);
            }
            laid_out.extend_from_slice(&[3; 32]);
            laid_out.push(0);
            let expected: [u8; 32] = Sha256::digest(&laid_out).into();
            // TLS proved the host's key, so one that came beside it is not hashed again.
            for beside in [None, Some(host_key(9))] {
                let binding = bound([&key(1), &key(2)], Some([3; 32]), beside).unwrap();
                assert_eq!(binding.as_bytes(), &expected);
            }
        }
    }

    /// Two sessions never share a binding, and neither do the two ends of a session that a
    /// third device relays: each end hashes the peer it verified itself. Every part that can
    /// differ is changed alone here, the place where one id ends and the next begins too.
    #[test]
    fn a_binding_stands_only_for_its_own_session_instance_ends_and_key() {
        let parts = |session: [u8; 32], digit: char, [host, viewer]: [&str; 2], key| {
            DirectBinding::of(&BindingParts {
                session: &session,
                host_instance: &instance(digit),
                host: &node(host),
                viewer: &node(viewer),
                #[cfg(feature = "experimental-lan")]
                exporter: None,
                host_key: key,
            })
            .unwrap()
        };
        let nodes = ["host-fixture", "viewer-fixture"];
        let (key, other_key) = (host_key(9), host_key(8));
        let base = parts([7; 32], 'a', nodes, Some(&key));
        assert!(base == parts([7; 32], 'a', nodes, Some(&key)));
        for (case, other) in [
            ("session", parts([8; 32], 'a', nodes, Some(&key))),
            ("host instance", parts([7; 32], 'b', nodes, Some(&key))),
            (
                "the host a relayed viewer verified",
                parts([7; 32], 'a', ["relay-fixture", nodes[1]], Some(&key)),
            ),
            (
                "the viewer a relayed host verified",
                parts([7; 32], 'a', [nodes[0], "relay-fixture"], Some(&key)),
            ),
            (
                "the two ends the other way round",
                parts([7; 32], 'a', [nodes[1], nodes[0]], Some(&key)),
            ),
            (
                "node boundary",
                parts([7; 32], 'a', ["host-fixturev", "iewer-fixture"], Some(&key)),
            ),
            ("host key", parts([7; 32], 'a', nodes, Some(&other_key))),
            ("no host key", parts([7; 32], 'a', nodes, None)),
        ] {
            assert!(other != base, "{case}");
        }
    }

    /// Over LAN the exporter is what ties the keys to this one TLS connection: the same two
    /// paired keys on another connection give another binding. A connection that has none,
    /// or two ends that were not verified the same way, give nothing to start Direct with.
    #[cfg(feature = "experimental-lan")]
    #[test]
    fn a_lan_binding_is_of_one_tls_connection_and_none_is_made_without_its_exporter() {
        let (host, viewer) = (key(1), key(2));
        let base = bound([&host, &viewer], Some([3; 32]), None).unwrap();
        for (case, other) in [
            ("exporter", bound([&host, &viewer], Some([4; 32]), None)),
            ("host key", bound([&key(5), &viewer], Some([3; 32]), None)),
            ("viewer key", bound([&host, &key(5)], Some([3; 32]), None)),
            ("ends", bound([&viewer, &host], Some([3; 32]), None)),
        ] {
            assert!(other.unwrap() != base, "{case}");
        }
        let tailscale = node("host-fixture");
        for (case, unbound) in [
            ("no exporter", bound([&host, &viewer], None, None)),
            (
                "a zero exporter",
                bound([&host, &viewer], Some([0; 32]), None),
            ),
            (
                "a Tailscale host",
                bound([&tailscale, &viewer], Some([3; 32]), None),
            ),
            (
                "a Tailscale viewer",
                bound([&host, &tailscale], Some([3; 32]), None),
            ),
        ] {
            assert!(unbound.is_none(), "{case}");
        }
    }

    #[test]
    fn a_frame_with_a_bad_feature_name_does_not_parse_as_a_shorter_list() {
        let parsed: Features = serde_json::from_str(r#"["input","viewport"]"#).unwrap();
        assert_eq!(parsed.names(), ["input", "viewport"]);
        assert_eq!(
            serde_json::to_string(&parsed).unwrap(),
            r#"["input","viewport"]"#
        );
        assert!(serde_json::from_str::<Features>(r#"["input","View"]"#).is_err());
    }
}
