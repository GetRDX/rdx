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
pub use saved::{audio, elevation, guest_p2p, media, mic, web, web_password};
#[cfg(feature = "host")]
pub(crate) use saved::{note_admitted, note_refused};
pub(crate) mod watch;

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

/// What a whois answer says of [`CAPABILITY`] for the device it describes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Capability {
    /// Granted, with nothing that narrows it.
    Full,
    /// Not granted.
    Absent,
    /// Granted with a value this build cannot read. It admits nobody: a later RDX may put a
    /// restriction there, and a build that does not know it must not allow more than was meant.
    NotUnderstood,
}

impl Capability {
    /// Reads the `CapMap` of a whois answer. Only the exact key counts. Tailscale writes a
    /// grant that carries no value as `null`, as an empty list or as a list of empty objects,
    /// and no grant at all as no key or no map.
    pub(crate) fn of(cap_map: &serde_json::Value) -> Self {
        use serde_json::Value;
        let granted = match cap_map {
            Value::Null => return Self::Absent,
            Value::Object(capabilities) => capabilities.get(CAPABILITY),
            _ => return Self::NotUnderstood,
        };
        let is_unrestricted = |value: &Value| value.as_object().is_some_and(|map| map.is_empty());
        match granted {
            None => Self::Absent,
            Some(Value::Null) => Self::Full,
            Some(Value::Array(values)) if values.iter().all(is_unrestricted) => Self::Full,
            Some(_) => Self::NotUnderstood,
        }
    }
}

/// Why a host refused a device that is the owner's own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    /// The device does not hold the capability.
    NotGranted,
    /// See [`Capability::NotUnderstood`].
    GrantNotUnderstood,
}

/// Why a session was ended for its peer's access: what let the peer use it no longer does,
/// or nothing says any more that it does. The first five are a host's, about the Tailscale
/// device it let in. The last four are about the LAN approval that either end rests on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessEnd {
    /// The capability lets the device in no longer: it was taken away, or it came to hold a
    /// value this build cannot read.
    NotGranted,
    /// The local Tailscale no longer shows the device that was let in at the peer's address,
    /// as one of the owner's that may connect.
    IdentityLost,
    /// The local Tailscale gave the host nothing to judge the device by for about half a
    /// minute. Nobody took the device's access away, and nothing of the host's own failed.
    Unverifiable,
    /// The host's watch over the device stopped without saying that the device may not stay.
    WatchStopped,
    /// The host's watch over the device was not run for longer than it ever takes to look
    /// again: the thread that runs it was held up.
    WatchStalled,
    /// The LAN approval was taken back: the pairing was forgotten or replaced.
    LeaseWithdrawn,
    /// The store that holds the LAN approval was closed while the session was open, as a
    /// host does that stops or takes its LAN hosting down. The pairing is kept.
    LanStoreClosed,
    /// The host stopped hosting on the local network while it ran, and took back the approval
    /// of the session that had joined there. The pairing is kept.
    LanHostingOff,
    /// The LAN approval was not kept up: it was not renewed in time, a renewal failed, or
    /// the store that holds it could not be read.
    LeaseLapsed,
}

impl AccessEnd {
    /// One fixed word for a log line. It names no device.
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

    /// Whether something of this computer's own failed: its watch, or the keeping of its LAN
    /// approval. Nobody took the peer's access away then, so a host reports such an end as a
    /// failure. Every other end is the access rule being followed.
    pub fn is_fault(self) -> bool {
        matches!(
            self,
            Self::WatchStopped | Self::WatchStalled | Self::LeaseLapsed
        )
    }
}

/// Which computer the device at the other end of a connection is, once both ends passed every
/// identity check. A host tells the two apart by the node ids its own Tailscale gave them,
/// never by a name or an address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Origin {
    /// The host's own computer: the peer's node is the host's own node.
    ThisComputer,
    /// Another of the owner's devices.
    AnotherDevice,
}

/// Why a host turned away a connection whose two ends it verified.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Denial {
    /// It came from the host's own computer. Nothing the owner can grant changes that, so
    /// the computer is not listed among the devices that were refused.
    ThisComputer,
    /// It came from another of the owner's devices, which the rule does not let in.
    Device(Refusal),
}

/// Whether a host lets in a device that passed every identity check: by the capability, and
/// by nothing else. Nothing on the host stands in for a capability that is missing or that
/// this build cannot read. Its own computer is never let in, whatever it holds: any program
/// and any user account there can open such a connection, and nothing tells them from the
/// person at the screen, so a capability whose source covers the host itself would let all
/// of them watch that person's desktop. RDX connects to other computers.
pub(crate) fn decide(origin: Origin, capability: Capability) -> Result<(), Denial> {
    use Denial::Device;
    match (origin, capability) {
        (Origin::ThisComputer, _) => Err(Denial::ThisComputer),
        (Origin::AnotherDevice, Capability::Full) => Ok(()),
        (Origin::AnotherDevice, Capability::Absent) => Err(Device(Refusal::NotGranted)),
        // The value may narrow what this device is allowed in a way this build cannot read.
        (Origin::AnotherDevice, Capability::NotUnderstood) => {
            Err(Device(Refusal::GrantNotUnderstood))
        }
    }
}

/// What Tailscale says of one of the owner's devices, read the way a host's admission reads
/// it. The name and the addresses are somebody's own: they are for a person to read on the
/// host itself, and never go into a log.
#[derive(Clone, PartialEq, Eq)]
pub struct PeerView {
    pub node: NodeId,
    /// What Tailscale calls the device, when that is a name by the rule of [`crate::peer_name`].
    pub name: Option<String>,
    /// The device's own Tailscale addresses.
    pub addresses: Vec<IpAddr>,
    pub capability: Capability,
    /// The operating system Tailscale reports for the device, for a person to read. It is
    /// the device's own word, read from the same whois answer, and decides nothing.
    pub os: Option<DeviceOs>,
}

/// An operating system that Tailscale reports for a device (`Node.Hostinfo.OS`), among the
/// ones a person is told by name. Anything else is no word: it is shown as nothing.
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
    /// What Tailscale writes for each, exactly.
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

    /// The name a person reads.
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

/// Reads one `tailscale whois --json` answer about the device at `ip` with admission's own
/// identity checks, for showing which devices hold the capability. `owner` is the user id of
/// this computer's own node. An answer about a device that admission would not take for the
/// owner's is an error whatever it holds.
pub fn peer_view(whois: &[u8], ip: IpAddr, owner: u64) -> Result<PeerView, Error> {
    crate::tailscale::parse_peer(whois, ip, owner)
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
        for (origin, capability, expected) in [
            (AnotherDevice, Full, Ok(())),
            (AnotherDevice, Absent, not_granted),
            (AnotherDevice, NotUnderstood, not_understood),
            // The host's own computer, with each thing another device could hold.
            (ThisComputer, Full, own_computer),
            (ThisComputer, Absent, own_computer),
            (ThisComputer, NotUnderstood, own_computer),
        ] {
            let case = format!("{origin:?} {capability:?}");
            assert_eq!(decide(origin, capability), expected, "{case}");
        }
    }
}
