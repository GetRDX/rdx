//! Which of the owner's Tailscale devices a host lets in.
//!
//! Being one of the owner's own devices is not enough to reach a host over Tailscale. The
//! owner also has to grant the device the capability [`CAPABILITY`] toward the host, in the
//! Tailscale admin console. That grant is the only way in: no setting on the host, no
//! fallback and no default lets in a device that does not hold it. A host reads the
//! capability from the same whois answer it already asks its own Tailscale for, so nothing
//! here is taken on the word of the device that connects. Whatever cannot be read admits
//! nobody. The host's own computer is not one of those devices: a connection from it is
//! refused whatever it holds.
//!
//! A device that was let in stays only for as long as the rule still lets it in. A host goes
//! on asking for every open session, and the session ends when the capability is taken
//! away, when the device stops being the owner's, or when the local Tailscale has said
//! nothing of it for about half a minute. A session whose host stops asking ends too: what
//! the host last found vouches for the device for under a minute.
//!
//! The list of devices that were refused and a short report by the running host are small
//! private files beside the LAN store, in the channel directory. A build without the LAN
//! store has nowhere to keep them, and admits by the same rule. A build without the `host`
//! feature has neither the files nor the commands that read them: it listens for nobody, and
//! where it still judges a peer it does so by the same rule.
use crate::{Error, HostInstance, NodeId};
use serde::{Deserialize, Serialize};
use std::net::IpAddr;

#[cfg(all(
    feature = "host-config",
    feature = "experimental-lan",
    any(target_os = "macos", target_os = "linux", target_os = "windows")
))]
mod saved;
/// What a build without the LAN store answers: nothing was kept and nothing is kept. No host
/// could have saved a report, so nothing is said of one.
#[cfg(all(
    feature = "host-config",
    not(all(
        feature = "experimental-lan",
        any(target_os = "macos", target_os = "linux", target_os = "windows")
    ))
))]
mod saved {
    use super::{Asked, HostPeer, Report};
    #[cfg(feature = "host")]
    use super::{
        GuestDirectP2pState, HostAudio, HostLookup, HostMic, LanSetting, LanState, LookupSaved,
        MediaSetting, MediaState, PeerView, Refusal, WebState,
    };
    use crate::HostInstance;
    #[cfg(feature = "host")]
    use crate::{NodeId, Session};
    use std::io;
    #[cfg(feature = "host")]
    use std::time::Duration;

    /// Who joined a session: a build without the LAN store keeps no record of it.
    #[cfg(feature = "host")]
    pub struct JoinedPeer;
    #[cfg(feature = "host")]
    impl JoinedPeer {
        pub fn of(_session: &Session) -> Self {
            Self
        }
    }
    pub fn host_peer() -> io::Result<Option<HostPeer>> {
        Ok(None)
    }
    /// The host's key: a build without the LAN store holds none to sign with, and keeps no
    /// record of it.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct HostKey {
        pub instance: HostInstance,
        pub key: Option<[u8; 44]>,
    }
    pub fn host_key() -> io::Result<Option<HostKey>> {
        Ok(None)
    }
    #[cfg(feature = "host")]
    #[must_use]
    pub async fn announce_host_key(_instance: &HostInstance, _key: Option<&[u8; 44]>) -> bool {
        false
    }
    #[cfg(feature = "host")]
    pub fn note_host_key(_instance: &HostInstance, _key: Option<&[u8; 44]>) {}
    #[cfg(feature = "host")]
    pub fn note_joined(_instance: &HostInstance, _peer: JoinedPeer) -> Option<u64> {
        None
    }
    #[cfg(feature = "host")]
    pub fn note_left(_instance: &HostInstance) {}

    pub fn asked() -> io::Result<Vec<Asked>> {
        Ok(Vec::new())
    }
    pub fn report() -> Report {
        Report::Unreadable
    }
    #[cfg(feature = "host")]
    #[must_use]
    pub async fn announce(_instance: &HostInstance, _lan: LanSetting) -> bool {
        false
    }
    #[cfg(feature = "host")]
    #[must_use]
    pub async fn announce_with(
        _instance: &HostInstance,
        _lan: LanSetting,
        _media: MediaSetting,
    ) -> bool {
        false
    }
    #[cfg(feature = "host")]
    #[must_use]
    pub fn report_lan_hosting(_instance: &HostInstance, _state: LanState) -> bool {
        false
    }
    #[cfg(feature = "host")]
    #[must_use]
    pub fn report_tailscale_media(_instance: &HostInstance, _state: MediaState) -> bool {
        false
    }
    #[cfg(feature = "host")]
    #[must_use]
    pub fn report_host_audio(_instance: &HostInstance, _state: HostAudio) -> bool {
        false
    }
    #[cfg(feature = "host")]
    #[must_use]
    pub fn report_host_mic(_instance: &HostInstance, _state: HostMic) -> bool {
        false
    }
    #[cfg(feature = "host")]
    #[must_use]
    pub fn report_web_hosting(_instance: &HostInstance, _state: WebState) -> bool {
        false
    }
    #[cfg(feature = "host")]
    #[must_use]
    pub fn report_guest_direct_p2p(_instance: &HostInstance, _state: GuestDirectP2pState) -> bool {
        false
    }
    #[cfg(feature = "host")]
    #[must_use]
    pub fn report_tailscale_program(
        _instance: &HostInstance,
        _lookup: Option<HostLookup>,
    ) -> LookupSaved {
        LookupSaved::Unsaved
    }
    #[cfg(feature = "host")]
    pub async fn flush(_wait: Duration) {}
    #[cfg(feature = "host")]
    pub(crate) fn note_refused(_peer: &PeerView, _reason: Refusal) {}
    #[cfg(feature = "host")]
    pub(crate) fn note_admitted(_node: &NodeId) {}
}
#[cfg(feature = "host")]
pub use saved::{
    announce, announce_host_key, announce_with, flush, note_host_key, note_joined, note_left,
    report_guest_direct_p2p, report_host_audio, report_host_mic, report_lan_hosting,
    report_tailscale_media, report_tailscale_program, report_web_hosting, JoinedPeer,
};
#[cfg(feature = "host-config")]
pub use saved::{asked, host_key, host_peer, report, HostKey};
#[cfg(all(
    feature = "host-config",
    feature = "experimental-lan",
    any(target_os = "macos", target_os = "linux", target_os = "windows")
))]
pub use saved::{audio, delegated, elevation, guest_p2p, media, mic, web, web_password};
#[cfg(feature = "host")]
pub(crate) use saved::{note_admitted, note_refused};
pub(crate) mod watch;

pub(crate) fn host_delegated_opt_in_enabled() -> bool {
    #[cfg(all(
        feature = "host-config",
        feature = "experimental-lan",
        any(target_os = "macos", target_os = "linux", target_os = "windows")
    ))]
    {
        saved::delegated::installed().is_allowed()
    }
    #[cfg(not(all(
        feature = "host-config",
        feature = "experimental-lan",
        any(target_os = "macos", target_os = "linux", target_os = "windows")
    )))]
    {
        false
    }
}

/// Which end of a session this computer is on a Tailscale connection. The access rule binds
/// the host, which is the computer that is reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// This computer shares its desktop: the device at the other end is let in only by the
    /// rule. Code that gives the desktop away must say so, whichever end opened the connection.
    Host,
    /// This computer looks at the other one's desktop. Whether it is let in is the host's to
    /// say: the capability is granted toward the host, and a whois here says nothing of it.
    Viewer,
}

/// The Tailscale application capability that lets a device reach a host.
pub const CAPABILITY: &str = "getrdx.io/cap/rdx";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeerStanding {
    SameOwnerUntagged,
    Delegated,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GrantedPolicy {
    pub allow_view: bool,
    pub allow_control: bool,
    pub allow_clipboard: bool,
    pub allow_audio: bool,
    pub allow_mic: bool,
    pub allow_mcp: bool,
    pub delegated: bool,
}

impl GrantedPolicy {
    pub const fn legacy_owner_full() -> Self {
        Self {
            allow_view: true,
            allow_control: true,
            allow_clipboard: true,
            allow_audio: true,
            allow_mic: true,
            allow_mcp: true,
            delegated: false,
        }
    }

    pub const fn empty() -> Self {
        Self {
            allow_view: false,
            allow_control: false,
            allow_clipboard: false,
            allow_audio: false,
            allow_mic: false,
            allow_mcp: false,
            delegated: false,
        }
    }

    pub const fn union(self, other: Self) -> Self {
        let allow_control = self.allow_control || other.allow_control;
        Self {
            allow_view: self.allow_view || other.allow_view || allow_control,
            allow_control,
            allow_clipboard: self.allow_clipboard || other.allow_clipboard,
            allow_audio: self.allow_audio || other.allow_audio,
            allow_mic: self.allow_mic || other.allow_mic,
            allow_mcp: self.allow_mcp || other.allow_mcp,
            delegated: self.delegated || other.delegated,
        }
    }

    pub const fn covers(self, required: Self) -> bool {
        (!required.allow_view || self.allow_view)
            && (!required.allow_control || self.allow_control)
            && (!required.allow_clipboard || self.allow_clipboard)
            && (!required.allow_audio || self.allow_audio)
            && (!required.allow_mic || self.allow_mic)
            && (!required.allow_mcp || self.allow_mcp)
            && (!required.delegated || self.delegated)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParsedCapability {
    pub owner: Capability,
    pub delegated: Capability,
}

impl ParsedCapability {
    pub const fn for_standing(self, standing: PeerStanding) -> Capability {
        match standing {
            PeerStanding::SameOwnerUntagged => self.owner,
            PeerStanding::Delegated => self.delegated,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Capability {
    LegacyFull,
    Structured(GrantedPolicy),
    Absent,
    NotUnderstood,
}

impl Capability {
    pub fn parse(cap_map: &serde_json::Value) -> ParsedCapability {
        use serde_json::Value;
        let granted = match cap_map {
            Value::Null => {
                return ParsedCapability {
                    owner: Self::Absent,
                    delegated: Self::Absent,
                };
            }
            Value::Object(capabilities) => capabilities.get(CAPABILITY),
            _ => {
                return ParsedCapability {
                    owner: Self::NotUnderstood,
                    delegated: Self::NotUnderstood,
                };
            }
        };
        match granted {
            None => ParsedCapability {
                owner: Self::Absent,
                delegated: Self::Absent,
            },
            Some(Value::Null) => ParsedCapability {
                owner: Self::LegacyFull,
                delegated: Self::LegacyFull,
            },
            Some(Value::Array(values)) => parse_capability_array(values),
            Some(_) => ParsedCapability {
                owner: Self::NotUnderstood,
                delegated: Self::NotUnderstood,
            },
        }
    }

    pub fn of(cap_map: &serde_json::Value) -> Self {
        Self::parse(cap_map).owner
    }

    pub fn of_for_standing(cap_map: &serde_json::Value, standing: PeerStanding) -> Self {
        Self::parse(cap_map).for_standing(standing)
    }
}

fn parse_capability_array(values: &[serde_json::Value]) -> ParsedCapability {
    if values.is_empty() {
        return ParsedCapability {
            owner: Capability::LegacyFull,
            delegated: Capability::LegacyFull,
        };
    }
    let mut saw_legacy_empty = false;
    let mut saw_owner_structured = false;
    let mut saw_non_delegated_structured = false;
    let mut saw_delegated_structured = false;
    let mut owner_structured = GrantedPolicy::empty();
    let mut delegated_structured = GrantedPolicy::empty();
    for value in values {
        let Some(map) = value.as_object() else {
            return ParsedCapability {
                owner: Capability::NotUnderstood,
                delegated: Capability::NotUnderstood,
            };
        };
        if map.is_empty() {
            saw_legacy_empty = true;
            continue;
        }
        let Some(parsed) = parse_structured_object(map) else {
            return ParsedCapability {
                owner: Capability::NotUnderstood,
                delegated: Capability::NotUnderstood,
            };
        };
        if parsed.allow_view {
            saw_owner_structured = true;
            owner_structured = owner_structured.union(parsed);
            if parsed.delegated {
                saw_delegated_structured = true;
                delegated_structured = delegated_structured.union(parsed);
            } else {
                saw_non_delegated_structured = true;
            }
        }
    }
    let owner = if saw_owner_structured {
        let mut policy = if saw_legacy_empty {
            GrantedPolicy::legacy_owner_full().union(owner_structured)
        } else {
            owner_structured
        };
        if saw_legacy_empty || saw_non_delegated_structured {
            policy.delegated = false;
        }
        Capability::Structured(policy)
    } else if saw_legacy_empty {
        Capability::LegacyFull
    } else {
        Capability::Absent
    };
    let delegated = if saw_delegated_structured {
        Capability::Structured(delegated_structured)
    } else if saw_legacy_empty {
        Capability::LegacyFull
    } else {
        Capability::Absent
    };
    ParsedCapability { owner, delegated }
}

fn parse_structured_object(
    map: &serde_json::Map<String, serde_json::Value>,
) -> Option<GrantedPolicy> {
    for key in map.keys() {
        if !matches!(key.as_str(), "v" | "modes" | "features" | "delegated") {
            return None;
        }
    }
    if map.get("v").and_then(serde_json::Value::as_u64) != Some(1) {
        return None;
    }
    let mut policy = GrantedPolicy::empty();
    if let Some(modes_value) = map.get("modes") {
        let modes = modes_value.as_array()?;
        for mode in modes {
            match mode.as_str()? {
                "view" => policy.allow_view = true,
                "control" => {
                    policy.allow_view = true;
                    policy.allow_control = true;
                }
                _ => return None,
            }
        }
    }
    if let Some(features_value) = map.get("features") {
        let features = features_value.as_array()?;
        for feature in features {
            match feature.as_str()? {
                "clipboard" => policy.allow_clipboard = true,
                "audio" => policy.allow_audio = true,
                "mic" => policy.allow_mic = true,
                "mcp" => policy.allow_mcp = true,
                _ => return None,
            }
        }
    }
    if let Some(delegated_value) = map.get("delegated") {
        policy.delegated = delegated_value.as_bool()?;
    }
    if !policy.allow_view {
        return Some(GrantedPolicy::empty());
    }
    Some(policy)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    NotGranted,
    GrantNotUnderstood,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessEnd {
    NotGranted,
    IdentityLost,
    Unverifiable,
    WatchStopped,
    WatchStalled,
    LeaseWithdrawn,
    LanStoreClosed,
    LanHostingOff,
    LeaseLapsed,
}

impl AccessEnd {
    pub fn word(self) -> &'static str {
        match self {
            Self::NotGranted => "not_granted",
            Self::IdentityLost => "identity_lost",
            Self::Unverifiable => "unverifiable",
            Self::WatchStopped => "watch_stopped",
            Self::WatchStalled => "watch_stalled",
            Self::LeaseWithdrawn => "lease_withdrawn",
            Self::LanStoreClosed => "lan_store_closed",
            Self::LanHostingOff => "lan_hosting_off",
            Self::LeaseLapsed => "lease_lapsed",
        }
    }

    pub fn is_fault(self) -> bool {
        matches!(
            self,
            Self::WatchStopped | Self::WatchStalled | Self::LeaseLapsed
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Origin {
    ThisComputer,
    AnotherDevice,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Denial {
    ThisComputer,
    Device(Refusal),
}

#[cfg(test)]
pub(crate) fn decide(origin: Origin, capability: Capability) -> Result<(), Denial> {
    decide_policy(origin, PeerStanding::SameOwnerUntagged, capability, false).map(|_| ())
}

pub(crate) fn decide_policy(
    origin: Origin,
    standing: PeerStanding,
    capability: Capability,
    host_delegated_opt_in: bool,
) -> Result<GrantedPolicy, Denial> {
    use Denial::Device;
    if origin == Origin::ThisComputer {
        return Err(Denial::ThisComputer);
    }
    match (standing, capability) {
        (PeerStanding::SameOwnerUntagged, Capability::LegacyFull) => {
            Ok(GrantedPolicy::legacy_owner_full())
        }
        (PeerStanding::SameOwnerUntagged, Capability::Structured(policy)) => {
            if policy.allow_view {
                Ok(GrantedPolicy {
                    delegated: false,
                    ..policy
                })
            } else {
                Err(Device(Refusal::NotGranted))
            }
        }
        (PeerStanding::SameOwnerUntagged, Capability::Absent) => Err(Device(Refusal::NotGranted)),
        (PeerStanding::SameOwnerUntagged, Capability::NotUnderstood) => {
            Err(Device(Refusal::GrantNotUnderstood))
        }
        (PeerStanding::Delegated, Capability::Structured(policy)) => {
            if host_delegated_opt_in && policy.delegated && policy.allow_view {
                Ok(policy)
            } else {
                Err(Device(Refusal::NotGranted))
            }
        }
        (PeerStanding::Delegated, Capability::LegacyFull | Capability::Absent) => {
            Err(Device(Refusal::NotGranted))
        }
        (PeerStanding::Delegated, Capability::NotUnderstood) => {
            Err(Device(Refusal::GrantNotUnderstood))
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct PeerView {
    pub node: NodeId,
    pub name: Option<String>,
    pub addresses: Vec<IpAddr>,
    pub capability: Capability,
    pub standing: PeerStanding,
    pub os: Option<DeviceOs>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceOs {
    Macos,
    Ios,
    Windows,
    Linux,
    Android,
}

impl DeviceOs {
    pub(crate) fn of_reported(reported: &str) -> Option<Self> {
        match reported {
            "macOS" => Some(Self::Macos),
            "iOS" => Some(Self::Ios),
            "windows" => Some(Self::Windows),
            "linux" => Some(Self::Linux),
            "android" => Some(Self::Android),
            _ => None,
        }
    }

    pub fn word(self) -> &'static str {
        match self {
            Self::Macos => "macOS",
            Self::Ios => "iOS",
            Self::Windows => "Windows",
            Self::Linux => "Linux",
            Self::Android => "Android",
        }
    }
}

pub fn peer_view(whois: &[u8], ip: IpAddr, owner: u64) -> Result<PeerView, Error> {
    crate::tailscale::parse_peer(whois, ip, owner)
}

pub fn delegated_peer_view(
    whois: &[u8],
    ip: IpAddr,
    owner: u64,
    local_tagged: bool,
) -> Result<PeerView, Error> {
    crate::tailscale::parse_peer_with_standing(whois, ip, owner, local_tagged)
}

/// One of the owner's devices that tried to reach this host over Tailscale and was refused.
/// A host keeps a short list of them, so that the owner can see on the host which device to
/// grant the capability to. A device is listed when it asks for anything at all, a status
/// check from its device list included. The host's own computer is refused as well and is
/// never listed: no grant would let it in. What is kept is that device's own name and
/// addresses: it is shown to a person on the host and never goes into a log.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Asked {
    pub node: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub addresses: Vec<IpAddr>,
    /// When the device first and last tried, in seconds since 1970.
    pub first_asked: u64,
    pub last_asked: u64,
    pub reason: Refusal,
    /// What Tailscale reported of the device's operating system when it was last refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<DeviceOs>,
}

/// What the host on this computer last said of itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostReport {
    /// The hosting instance that wrote the report. A running host that answers with the same
    /// instance is a build that keeps to the access rule.
    pub instance: HostInstance,
    /// Where LAN hosting stands in that host right now. None from a host that does not
    /// follow the saved LAN setting while it runs.
    pub lan_hosting: Option<LanState>,
    /// Which route that host gives the media of a session it let in over Tailscale, by the
    /// saved setting it last went by. None from a host that does not go by that setting.
    pub tailscale_media: Option<MediaState>,
    /// Whether that host shares sound, by the saved audio setting it last went by. None from
    /// a host that does not go by that setting.
    pub host_audio: Option<HostAudio>,
    /// Where Web Connect stands in that host. None from a host that does not go by the "RDX
    /// Hosted" setting.
    pub web_hosting: Option<WebState>,
    /// That its own lookup gave it no Tailscale program to ask, the last time it looked.
    /// None from a host that found one, and from a host that does not say it.
    pub tailscale_program: Option<HostLookup>,
    /// Whether that host allows direct peer-to-peer for guest links, by the saved setting it
    /// last went by. None from a host that does not go by that setting.
    pub guest_direct_p2p: Option<GuestDirectP2pState>,
    /// Whether that host allows viewer microphone forwarding, by the saved `host-mic.json`
    /// setting it last went by. None from a host that does not go by that setting.
    pub host_mic: Option<HostMic>,
}

/// How a save of what a host's lookup gave ended (`report_tailscale_program`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LookupSaved {
    /// The report says it.
    Saved,
    /// The save failed before the report was replaced, which says what it said before.
    Unsaved,
    /// The save failed after the new report took the old one's place: a command reads it, and
    /// it may not outlast a power cut.
    InPlace,
}

/// What a host's own lookup of its Tailscale program gave, where it gave none to ask, as the
/// host's report says it. A host says it only while it does not listen on Tailscale, and
/// takes it back before it listens there again, so while it is said the host lets nobody in
/// over Tailscale. It is the host's own judgement, which a command can differ from: an
/// elevated Windows host never asks a Scoop install that a command without elevation asks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "LookupWord", into = "LookupWord")]
pub enum HostLookup {
    /// None is installed where the host looks for one.
    NotFound,
    /// One is installed there and the host does not ask it, with the line the host says of
    /// it in its own output, which names the program as that line does.
    Refused { line: String },
}

/// [`HostLookup`] as the report holds it: `{"kind":"not_found"}` or
/// `{"kind":"refused","line":"…"}`, and nothing else. A word with a line where it has none,
/// or none where it has one, is not read.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LookupWord {
    kind: LookupKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    line: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum LookupKind {
    NotFound,
    Refused,
}

impl TryFrom<LookupWord> for HostLookup {
    type Error = &'static str;

    fn try_from(word: LookupWord) -> Result<Self, Self::Error> {
        match (word.kind, word.line) {
            (LookupKind::NotFound, None) => Ok(Self::NotFound),
            (LookupKind::Refused, Some(line)) => Ok(Self::Refused { line }),
            _ => Err("a lookup's word with a line where it has none, or none where it has one"),
        }
    }
}

impl From<HostLookup> for LookupWord {
    fn from(lookup: HostLookup) -> Self {
        match lookup {
            HostLookup::NotFound => Self {
                kind: LookupKind::NotFound,
                line: None,
            },
            HostLookup::Refused { line } => Self {
                kind: LookupKind::Refused,
                line: Some(line),
            },
        }
    }
}

impl HostLookup {
    /// What a host says of `none`, the lookup's word that it gave nothing to ask. A refused
    /// endpoint of the local Tailscale is not a program the host found, and is not said
    /// here: no Windows host meets one, and the only host that says this is a Windows host.
    pub fn of(none: &crate::NoLocalTailscale) -> Option<Self> {
        match none {
            crate::NoLocalTailscale::Endpoint(_) => None,
            crate::NoLocalTailscale::Program(program) => Some(match program.refusal() {
                Some(line) => Self::Refused { line },
                None => Self::NotFound,
            }),
        }
    }
}

/// Who joined the running host, as that host saved it as the session began
/// (`host-peer.json`), for the commands on its computer to say so. Only the host of a
/// channel saves it, and it clears it as the session ends. What Tailscale called the device
/// is somebody's own: it is for a person at the host and never goes into a log.
#[derive(Clone, PartialEq, Eq)]
pub struct HostPeer {
    /// The hosting instance that let the device in. A command says what it reads here only
    /// of the host that answers with this instance.
    pub instance: HostInstance,
    /// Which session of that host it is, counted from 1 as the host runs, so that a device
    /// that joins again is told apart from the session before.
    pub session: u64,
    pub joined: Joined,
}

/// The device a host let in, by what the host itself saw of it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Joined {
    /// One of the owner's devices, let in over Tailscale by the grant: its node, and what the
    /// host's own whois of it said of its name and its system.
    Tailscale {
        node: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        os: Option<DeviceOs>,
    },
    /// A device paired over the local network, by the id its pairing is listed under.
    Lan { device: String },
}

/// What a host that goes by the saved "keep media inside Tailscale" setting last went by,
/// as its report says it. The setting routes the media of a session that was already let
/// in: neither word says anything of who is let in, over Tailscale or over LAN.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaState {
    /// Such a session's media stays on tailnet addresses: the host offers it no LAN address
    /// and listens for it on none. A host also says this of a setting it could not read.
    Inside,
    /// Such a session's media may also use the host's LAN addresses.
    Any,
}

/// Whether a host that goes by the saved audio setting shares sound, as its report says it
/// (the Direct audio design, §5.6). The setting can only take sound away: neither word says
/// anything of who is let in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostAudio {
    /// The host answers `audio` to the sessions that ask for it and sends their sound.
    On,
    /// The host answers no `audio` and sends no sound: the setting is off or could not be
    /// read.
    Off,
}

/// Whether a host that goes by the saved microphone setting accepts viewer microphone audio,
/// as its report says it. The setting can only take microphone forwarding away: neither word
/// admits anyone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostMic {
    /// The host allows viewer microphone forwarding.
    On,
    /// The host refuses viewer microphone forwarding: the setting is off or unreadable.
    Off,
}

/// Where Web Connect stands in a host that goes by the saved "RDX Hosted" setting, as its report
/// says it (`docs/web-connect.md`). None of these admits anyone: a browser is let in only by a
/// grant the host checks, whatever its report says.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebState {
    /// The host's standby runs: it registers with the account and waits at the relay.
    On,
    /// The host has no standby and no web session: the setting is off or could not be read.
    Off,
    /// The setting is on, and the host is not signed in to an RDX account, so it stands by
    /// nowhere.
    SignedOut,
    /// The setting is on, and this build cannot take a web session (it was built without the
    /// grant key), or its Web Connect identity could not be read.
    Unavailable,
}

/// Whether a host that goes by the saved guest direct P2P setting allows direct peer-to-peer
/// upgrades for guest links, as its report says it. Neither word admits anyone: a guest is let
/// in only by a live guest link, and a direct upgrade still requires both sides to agree.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuestDirectP2pState {
    /// The host allows direct peer-to-peer upgrades for guest links when the guest also agrees.
    On,
    /// The host keeps guest links relayed: the setting is off or could not be read.
    Off,
}

/// Where LAN hosting stands in a host that follows the saved LAN setting while it runs, as
/// its report says it. A command that changed the setting waits for the word that confirms
/// the change, so each word is said only once it is so.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LanState {
    /// The host listens on this network: its LAN listener is bound to an address there.
    On,
    /// The host keeps LAN hosting off: it listens on no LAN address, and it took back the
    /// approval of any session that joined over LAN, which ends that session. It does this
    /// when it reads a setting that is not on, and also when its read of the setting gives
    /// no answer. A host says this of nothing else, so that a command may tell its user
    /// that turning LAN hosting off has taken effect.
    Off,
    /// Neither is so. The host has not read the setting yet, is opening its pairing store,
    /// has not taken the computer's addresses, or found none on this network that it can
    /// listen on. Or LAN hosting failed, which lasts until the setting is turned off and on
    /// again: a session that joined over LAN may go on then. In each of these, what the
    /// setting says is not in effect in this host.
    Pending,
}

/// What a host does about the saved LAN hosting setting while it runs. It says so as it
/// announces itself, because a command that changes the setting has to know whether the
/// running host takes the change or keeps what it started with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LanSetting {
    /// The host applies a change of the setting while it runs. Its report always says where
    /// LAN hosting stands, with a [`LanState`].
    Followed,
    /// A change of the setting waits for the host's next start, or is not read by this host
    /// at all. Its report says nothing of LAN hosting.
    NotFollowed,
}

/// What a host does about the saved "keep media inside Tailscale" setting. It says so as it
/// announces itself ([`announce_with`]), because only a word in its report tells a command
/// that the host routes media by the setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaSetting {
    /// The host goes by the setting from its first session on, and follows a change while
    /// it runs. The word is the route it has already put in effect: a host reads the
    /// setting, applies what it read, and only then announces itself with that word, so that
    /// its report never says `inside` of a host that still offers a LAN address. Its report
    /// says which route it gives from then on, with a [`MediaState`].
    Followed(MediaState),
    /// The host does not route media by the setting. Its report says nothing of it.
    NotFollowed,
}

/// What a host prints once, in its own output, when [`announce`] did not save its report.
pub const REPORT_NOT_SAVED: &str = "RDX could not save its host report, so commands on this \
    computer cannot confirm that this host follows the Tailscale access rule.";

/// The saved [`HostReport`], or why there is none to go by.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Report {
    /// There is none in a place where a host would have saved one: no host of this build ran
    /// here yet, or the one that runs is an older build. A host of this build whose save
    /// failed there reads the same, which is why it says [`REPORT_NOT_SAVED`].
    Absent,
    /// Nothing can be said of the running host either way. What is in the report's place
    /// could not be read, or another user could have put it there, or a host could not have
    /// saved one: its directory is missing, or is not this user's alone.
    Unreadable,
    Present(HostReport),
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A host says in its report only what its lookup of a program gave: a refused endpoint
    /// is not a program it found, and would be said as one by every command that reads the
    /// word.
    #[test]
    fn a_host_says_of_its_lookup_only_what_the_program_lookup_gave() {
        use crate::{EndpointRefusal, NoLocalTailscale, NoTailscale};
        let not_found = NoLocalTailscale::Program(NoTailscale::NotFound);
        assert_eq!(HostLookup::of(&not_found), Some(HostLookup::NotFound));
        let endpoint = NoLocalTailscale::Endpoint(EndpointRefusal::Writable);
        assert_eq!(HostLookup::of(&endpoint), None);
    }

    #[test]
    fn a_device_is_let_in_by_the_capability_and_by_nothing_else() {
        use {Capability::*, Origin::*};
        let not_granted = Err(Denial::Device(Refusal::NotGranted));
        let not_understood = Err(Denial::Device(Refusal::GrantNotUnderstood));
        let own_computer = Err(Denial::ThisComputer);
        let owner_view = GrantedPolicy {
            allow_view: true,
            ..GrantedPolicy::empty()
        };
        for (origin, capability, expected) in [
            (AnotherDevice, LegacyFull, Ok(())),
            (AnotherDevice, Structured(owner_view), Ok(())),
            (AnotherDevice, Absent, not_granted),
            (AnotherDevice, NotUnderstood, not_understood),
            (ThisComputer, LegacyFull, own_computer),
            (ThisComputer, Structured(owner_view), own_computer),
            (ThisComputer, Absent, own_computer),
            (ThisComputer, NotUnderstood, own_computer),
        ] {
            let case = format!("{origin:?} {capability:?}");
            assert_eq!(decide(origin, capability), expected, "{case}");
        }
    }

    #[test]
    fn capability_of_parses_legacy_structured_unions_and_fails_closed() {
        use serde_json::{json, Value};

        let held = |value: Value| json!({ CAPABILITY: value });

        assert_eq!(Capability::of(&Value::Null), Capability::Absent);
        assert_eq!(Capability::of(&json!({})), Capability::Absent);
        assert_eq!(
            Capability::of(&json!({"getrdx.io/cap/rdx-next": []})),
            Capability::Absent
        );
        assert_eq!(Capability::of(&json!([])), Capability::NotUnderstood);

        assert_eq!(Capability::of(&held(Value::Null)), Capability::LegacyFull);
        assert_eq!(Capability::of(&held(json!([]))), Capability::LegacyFull);
        assert_eq!(Capability::of(&held(json!([{}]))), Capability::LegacyFull);
        assert_eq!(
            Capability::of(&held(json!([{}, {}]))),
            Capability::LegacyFull
        );

        assert_eq!(
            Capability::of(&held(json!([{"v": 1, "modes": []}]))),
            Capability::Absent
        );
        assert_eq!(Capability::of(&held(json!([{"v": 1}]))), Capability::Absent);
        assert_eq!(
            Capability::of(&held(
                json!([{"v": 1, "modes": [], "delegated": true, "features": ["clipboard"]}])
            )),
            Capability::Absent
        );
        assert_eq!(
            Capability::of(&held(json!([{}, {"v": 1, "modes": [], "delegated": true}]))),
            Capability::LegacyFull
        );

        let view_only = GrantedPolicy {
            allow_view: true,
            ..GrantedPolicy::empty()
        };
        assert_eq!(
            Capability::of(&held(json!([{"v": 1, "modes": ["view"]}]))),
            Capability::Structured(view_only)
        );

        let control_implies_view = GrantedPolicy {
            allow_view: true,
            allow_control: true,
            ..GrantedPolicy::empty()
        };
        assert_eq!(
            Capability::of(&held(json!([{"v": 1, "modes": ["control"]}]))),
            Capability::Structured(control_implies_view)
        );

        let part_a = json!({"v": 1, "modes": ["view"], "features": ["clipboard", "audio"]});
        let part_b =
            json!({"v": 1, "modes": ["control"], "features": ["mic", "mcp"], "delegated": true});
        let owner_combined = GrantedPolicy {
            allow_view: true,
            allow_control: true,
            allow_clipboard: true,
            allow_audio: true,
            allow_mic: true,
            allow_mcp: true,
            delegated: false,
        };
        let delegated_only_part_b = GrantedPolicy {
            allow_view: true,
            allow_control: true,
            allow_clipboard: false,
            allow_audio: false,
            allow_mic: true,
            allow_mcp: true,
            delegated: true,
        };
        let parsed_ab = Capability::parse(&held(json!([part_a.clone(), part_b.clone()])));
        let parsed_ba = Capability::parse(&held(json!([part_b, part_a])));
        assert_eq!(parsed_ab, parsed_ba);
        assert_eq!(parsed_ab.owner, Capability::Structured(owner_combined));
        assert_eq!(
            parsed_ab.delegated,
            Capability::Structured(delegated_only_part_b)
        );

        let delegated_view = GrantedPolicy {
            allow_view: true,
            delegated: true,
            ..GrantedPolicy::empty()
        };
        let mixed_legacy_a = Capability::parse(&held(
            json!([{}, {"v": 1, "modes": ["view"], "delegated": true}]),
        ));
        let mixed_legacy_b = Capability::parse(&held(
            json!([{"v": 1, "modes": ["view"], "delegated": true}, {}]),
        ));
        assert_eq!(mixed_legacy_a, mixed_legacy_b);
        assert_eq!(
            mixed_legacy_a.owner,
            Capability::Structured(GrantedPolicy::legacy_owner_full())
        );
        assert_eq!(
            mixed_legacy_a.delegated,
            Capability::Structured(delegated_view)
        );

        let mixed_owner_ctrl_a = Capability::parse(&held(json!([
            {"v": 1, "modes": ["control"], "features": ["mcp", "clipboard"]},
            {"v": 1, "modes": ["view"], "delegated": true}
        ])));
        let mixed_owner_ctrl_b = Capability::parse(&held(json!([
            {"v": 1, "modes": ["view"], "delegated": true},
            {"v": 1, "modes": ["control"], "features": ["mcp", "clipboard"]}
        ])));
        assert_eq!(mixed_owner_ctrl_a, mixed_owner_ctrl_b);
        assert_eq!(
            mixed_owner_ctrl_a.owner,
            Capability::Structured(GrantedPolicy {
                allow_view: true,
                allow_control: true,
                allow_clipboard: true,
                allow_mcp: true,
                ..GrantedPolicy::empty()
            })
        );
        assert_eq!(
            mixed_owner_ctrl_a.delegated,
            Capability::Structured(delegated_view)
        );

        let del_part_1 =
            json!({"v": 1, "modes": ["view"], "features": ["audio"], "delegated": true});
        let del_part_2 =
            json!({"v": 1, "modes": ["control"], "features": ["clipboard"], "delegated": true});
        let del_union = GrantedPolicy {
            allow_view: true,
            allow_control: true,
            allow_clipboard: true,
            allow_audio: true,
            allow_mic: false,
            allow_mcp: false,
            delegated: true,
        };
        assert_eq!(
            Capability::parse(&held(json!([del_part_1.clone(), del_part_2.clone()]))),
            ParsedCapability {
                owner: Capability::Structured(del_union),
                delegated: Capability::Structured(del_union),
            }
        );
        assert_eq!(
            Capability::parse(&held(json!([del_part_2, del_part_1]))),
            ParsedCapability {
                owner: Capability::Structured(del_union),
                delegated: Capability::Structured(del_union),
            }
        );

        let mixed_non_delegated = Capability::parse(&held(
            json!([{}, {"v": 1, "modes": ["view"], "delegated": false}]),
        ));
        assert_eq!(
            mixed_non_delegated.owner,
            Capability::Structured(GrantedPolicy::legacy_owner_full())
        );
        assert_eq!(mixed_non_delegated.delegated, Capability::LegacyFull);

        let owner_ctrl_and_empty_del = Capability::parse(&held(json!([
            {"v": 1, "modes": ["control"]},
            {"v": 1, "modes": [], "delegated": true}
        ])));
        assert_eq!(
            owner_ctrl_and_empty_del.owner,
            Capability::Structured(control_implies_view)
        );
        assert_eq!(owner_ctrl_and_empty_del.delegated, Capability::Absent);

        for bad in [
            held(json!({})),
            held(json!("yes")),
            held(json!([1])),
            held(json!([null])),
            held(json!([{"x": 1}])),
            held(json!([{}, {"x": 1}])),
            held(json!([{"v": 2, "modes": ["view"]}])),
            held(json!([{"v": 0, "modes": ["view"]}])),
            held(json!([{"v": "1", "modes": ["view"]}])),
            held(json!([{"v": 1.0, "modes": ["view"]}])),
            held(json!([{"modes": ["view"]}])),
            held(json!([{"v": 1, "modes": ["view"], "unknown": true}])),
            held(json!([{"v": 1, "modes": ["view"], "readOnly": true}])),
            held(json!([{"v": 1, "modes": ["admin"]}])),
            held(json!([{"v": 1, "modes": "view"}])),
            held(json!([{"v": 1, "modes": ["view"], "features": ["files"]}])),
            held(json!([{"v": 1, "modes": ["view"], "features": "clipboard"}])),
            held(json!([{"v": 1, "modes": ["view"], "delegated": "true"}])),
            held(json!([{"v": 1, "modes": [], "features": ["bad"]}])),
            held(json!([{"v": 1, "modes": ["view"]}, {"v": 2, "modes": ["control"]}])),
            held(json!([{}, {"v": 1, "modes": ["view"], "delegated": true}, {"x": 1}])),
        ] {
            assert_eq!(
                Capability::parse(&bad),
                ParsedCapability {
                    owner: Capability::NotUnderstood,
                    delegated: Capability::NotUnderstood,
                },
                "expected NotUnderstood for {bad}"
            );
        }
    }

    #[test]
    fn decide_policy_enforces_dual_gate_for_delegated_and_rejects_legacy_empty() {
        use {Capability::*, Origin::*, PeerStanding::*};

        let owner_view = GrantedPolicy {
            allow_view: true,
            ..GrantedPolicy::empty()
        };
        let delegated_view = GrantedPolicy {
            allow_view: true,
            delegated: true,
            ..GrantedPolicy::empty()
        };
        let delegated_empty_modes = GrantedPolicy {
            delegated: true,
            ..GrantedPolicy::empty()
        };
        let not_granted = Err(Denial::Device(Refusal::NotGranted));
        let not_understood = Err(Denial::Device(Refusal::GrantNotUnderstood));
        let own = Err(Denial::ThisComputer);

        for opt_in in [false, true] {
            assert_eq!(
                decide_policy(AnotherDevice, SameOwnerUntagged, LegacyFull, opt_in),
                Ok(GrantedPolicy::legacy_owner_full())
            );
            assert_eq!(
                decide_policy(
                    AnotherDevice,
                    SameOwnerUntagged,
                    Structured(owner_view),
                    opt_in
                ),
                Ok(owner_view)
            );
            assert_eq!(
                decide_policy(
                    AnotherDevice,
                    SameOwnerUntagged,
                    Structured(delegated_view),
                    opt_in
                ),
                Ok(owner_view)
            );
            assert_eq!(
                decide_policy(AnotherDevice, SameOwnerUntagged, Absent, opt_in),
                not_granted
            );
            assert_eq!(
                decide_policy(AnotherDevice, SameOwnerUntagged, NotUnderstood, opt_in),
                not_understood
            );
            assert_eq!(
                decide_policy(AnotherDevice, Delegated, LegacyFull, opt_in),
                not_granted
            );
            assert_eq!(
                decide_policy(AnotherDevice, Delegated, Structured(owner_view), opt_in),
                not_granted
            );
            assert_eq!(
                decide_policy(
                    AnotherDevice,
                    Delegated,
                    Structured(delegated_empty_modes),
                    opt_in
                ),
                not_granted
            );
            assert_eq!(
                decide_policy(AnotherDevice, Delegated, Absent, opt_in),
                not_granted
            );
            assert_eq!(
                decide_policy(AnotherDevice, Delegated, NotUnderstood, opt_in),
                not_understood
            );
            assert_eq!(
                decide_policy(ThisComputer, Delegated, Structured(delegated_view), opt_in),
                own
            );
            assert_eq!(
                decide_policy(ThisComputer, SameOwnerUntagged, LegacyFull, opt_in),
                own
            );
        }

        assert_eq!(
            decide_policy(AnotherDevice, Delegated, Structured(delegated_view), false),
            not_granted
        );
        assert_eq!(
            decide_policy(AnotherDevice, Delegated, Structured(delegated_view), true),
            Ok(delegated_view)
        );

        let mixed_legacy = serde_json::json!({
            CAPABILITY: [{}, {"v": 1, "modes": ["view"], "delegated": true}]
        });
        assert_eq!(
            decide_policy(
                AnotherDevice,
                Delegated,
                Capability::of(&mixed_legacy),
                true
            ),
            not_granted
        );
        assert_eq!(
            decide_policy(
                AnotherDevice,
                Delegated,
                Capability::of_for_standing(&mixed_legacy, Delegated),
                true
            ),
            Ok(delegated_view)
        );
        assert_eq!(
            decide_policy(
                AnotherDevice,
                SameOwnerUntagged,
                Capability::of_for_standing(&mixed_legacy, SameOwnerUntagged),
                false
            ),
            Ok(GrantedPolicy::legacy_owner_full())
        );

        let mixed_owner_control = serde_json::json!({
            CAPABILITY: [
                {"v": 1, "modes": ["control"], "features": ["mcp", "clipboard"]},
                {"v": 1, "modes": ["view"], "delegated": true}
            ]
        });
        assert_eq!(
            decide_policy(
                AnotherDevice,
                Delegated,
                Capability::of_for_standing(&mixed_owner_control, Delegated),
                true
            ),
            Ok(delegated_view)
        );
        assert_eq!(
            decide_policy(
                AnotherDevice,
                Delegated,
                Capability::of_for_standing(&mixed_owner_control, Delegated),
                false
            ),
            not_granted
        );
    }

    #[test]
    fn granted_policy_covers_detects_any_privilege_narrowing() {
        let admitted = GrantedPolicy {
            allow_view: true,
            allow_control: true,
            allow_clipboard: true,
            allow_audio: true,
            allow_mic: false,
            allow_mcp: false,
            delegated: true,
        };
        assert!(admitted.covers(admitted));

        let widened = GrantedPolicy {
            allow_mic: true,
            allow_mcp: true,
            ..admitted
        };
        assert!(widened.covers(admitted));

        assert!(!GrantedPolicy {
            allow_view: false,
            ..admitted
        }
        .covers(admitted));
        assert!(!GrantedPolicy {
            allow_control: false,
            ..admitted
        }
        .covers(admitted));
        assert!(!GrantedPolicy {
            allow_clipboard: false,
            ..admitted
        }
        .covers(admitted));
        assert!(!GrantedPolicy {
            allow_audio: false,
            ..admitted
        }
        .covers(admitted));
        assert!(!GrantedPolicy {
            delegated: false,
            ..admitted
        }
        .covers(admitted));
    }
}
