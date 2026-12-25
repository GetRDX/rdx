use super::{
    agent_target, agent_words, AgentCall, AgentId, AgentPlanes, AgentReply, AgentRequest,
    AgentScreenshot,
};
use super::{invalid, NativeCompletion, NativeRequest, MAX_DEVICES};
use crate::client_owner::{types::hex_id, *};
use crate::{viewer, HostInstance, HostSnapshot, ViewerOutcome, PUBLIC_PORT};
use serde::{Deserialize, Serialize};
use std::{
    io,
    net::{IpAddr, SocketAddr},
};
use zeroize::Zeroize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Channel {
    Development,
    Release,
}

impl Channel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Development => "development",
            Self::Release => "release",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ParentCommand {
    Initialize {
        channel: Channel,
        #[serde(default)]
        native_clipboard: bool,
    },
    WindowReady {
        attempt: AttemptKey,
        window: WindowBinding,
    },
    FirstFrame {
        attempt: AttemptKey,
        window: WindowBinding,
    },
    AcceptOwnership {
        attempt: AttemptKey,
        window: WindowBinding,
        transfer: TransferId,
        /// How long a recovery of the session may last, in seconds, as the app saved it
        /// (`RecoveryLimit::from_secs`): 0 until the window is closed. Left out by a parent
        /// from before it, which has the default.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reconnect_for_secs: Option<u32>,
    },
    WindowClosed {
        attempt: AttemptKey,
        window: WindowBinding,
    },
    CancelRecovery {
        origin: AttemptKey,
    },
    AbortRecovery {
        origin: AttemptKey,
    },
    WindowInput {
        attempt: AttemptKey,
        window: WindowBinding,
        input: WindowInput,
    },
    NativeClipboard {
        attempt: AttemptKey,
        window: WindowBinding,
        completion: NativeCompletion,
    },
    /// The app's answer to the agent request `call`.
    AgentReply {
        call: AgentCall,
        reply: AgentReply,
    },
    /// The app's answer to the agent's screenshot `call`: the header and its planes, handed
    /// to the owner in the app's own process and never written to a stream.
    #[serde(skip)]
    AgentScreenshot {
        call: AgentCall,
        screenshot: AgentScreenshot,
        planes: AgentPlanes,
    },
    Shutdown {},
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ParentEvent {
    OwnerReady {
        owner: OwnerInstance,
    },
    OpenWindow {
        attempt: AttemptKey,
        window: WindowBinding,
    },
    WindowEvent {
        attempt: AttemptKey,
        window: WindowBinding,
        event: WindowEvent,
    },
    OfferOwnership {
        attempt: AttemptKey,
        window: WindowBinding,
        transfer: TransferId,
    },
    AttemptClosed {
        attempt: AttemptKey,
        outcome: ViewerOutcome,
        /// Sent only when the host refused the attempt. Absent has exactly one encoding.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "present"
        )]
        reason: Option<EndReason>,
    },
    RecoveryWaiting {
        origin: AttemptKey,
        attempt: AttemptKey,
    },
    RecoveryEnded {
        origin: AttemptKey,
        outcome: ViewerOutcome,
        /// Sent only when the host refused the recovery's last attempt, encoded as on
        /// `AttemptClosed`.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "present"
        )]
        reason: Option<EndReason>,
    },
    NativeClipboard {
        attempt: AttemptKey,
        window: WindowBinding,
        request: NativeRequest,
    },
    /// A request of `agent`, a terminal connection, for the app to answer once.
    AgentCall {
        call: AgentCall,
        agent: AgentId,
        request: AgentRequest,
    },
    /// The connection of `agent` closed: the window it drove is free.
    AgentGone {
        agent: AgentId,
    },
    /// What the window the owner just opened for `attempt` was joined at, for the windows an
    /// agent lists.
    AgentTarget {
        attempt: AttemptKey,
        window: WindowBinding,
        target: String,
    },
    OwnerClosed {},
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WindowInput {
    Offer {
        sdp: String,
    },
    Ice {
        mid: String,
        mline: u32,
        candidate: String,
    },
    MediaState {
        connected: bool,
    },
    ClipboardStart {
        direction: ClipboardDirection,
    },
    ClipboardCancel {},
    ClipboardSetup {},
    Disconnect {},
    ConnectionLost {},
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardDirection {
    Send,
    Receive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardStatus {
    Success,
    NoText,
    Denied,
    SetupRequired,
    TooLarge,
    Expired,
    Cancelled,
    Failed,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowError {
    SessionFailed,
    StartupFailed,
    ConnectionFailed,
    HostBusy,
    /// The host does not allow this device to connect. The viewer gives its page this in
    /// place of `SessionFailed` when an end carries that reason.
    NotPermitted,
}

/// Why an attempt or a recovery ended, where the host gave a cause that the viewer's window
/// names. It is sent on the parent pipe only, between an owner and a viewer of one bundle.
/// No terminal frame carries it: a terminal is installed apart from the viewer and decodes
/// strictly, and it asks the host itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndReason {
    /// The host said that it does not allow this device to connect.
    NotPermitted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewOnlyReason {
    SameDevice,
}

/// The host's self-reported platform. It selects viewer keyboard defaults and is never an authorization input.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostPlatform {
    Macos,
    Windows,
    Linux,
}

/// Rejects an explicit null so an absent field has exactly one encoding.
fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WindowEvent {
    Answer {
        sdp: String,
    },
    Ice {
        mid: String,
        mline: u32,
        candidate: String,
    },
    Authenticated {
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "present"
        )]
        view_only_reason: Option<ViewOnlyReason>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "present"
        )]
        host_platform: Option<HostPlatform>,
    },
    Closed {},
    BridgeStarted {},
    Listening {
        address: String,
    },
    ClipboardState {
        busy: bool,
        available: bool,
    },
    ClipboardResult {
        id: String,
        status: ClipboardStatus,
        busy: bool,
        available: bool,
    },
    Error {
        code: WindowError,
    },
    Reconnecting {},
    AttemptEnded {
        outcome: ViewerOutcome,
    },
}

impl WindowEvent {
    pub fn from_renderer_json(mut value: serde_json::Value) -> io::Result<Self> {
        let object = value.as_object_mut().ok_or_else(invalid)?;
        if object.remove("schema_version") != Some(serde_json::json!(1)) {
            return Err(invalid());
        }
        let event: Self = serde_json::from_value(value).map_err(|_| invalid())?;
        event.validate()?;
        Ok(event)
    }

    pub fn to_renderer_json(&self) -> io::Result<serde_json::Value> {
        self.validate()?;
        let mut value = serde_json::to_value(self).map_err(|_| invalid())?;
        value
            .as_object_mut()
            .ok_or_else(invalid)?
            .insert("schema_version".into(), serde_json::json!(1));
        Ok(value)
    }

    pub fn validate(&self) -> io::Result<()> {
        match self {
            Self::Answer { sdp } => text(sdp, 262144),
            Self::Ice {
                mid,
                mline,
                candidate,
            } => ice(mid, *mline, candidate),
            Self::Listening { address } => text(address, 128),
            Self::ClipboardResult { id, .. } => {
                if id.len() != 32
                    || !id
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                {
                    return Err(invalid());
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

impl WindowInput {
    pub fn validate(&self) -> io::Result<()> {
        match self {
            Self::Offer { sdp } => text(sdp, 262144),
            Self::Ice {
                mid,
                mline,
                candidate,
            } => ice(mid, *mline, candidate),
            _ => Ok(()),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Target {
    Tailscale {
        target: viewer::Target,
        expected_instance: Option<HostInstance>,
    },
    Lan {
        route: String,
        #[serde(with = "optional_handle")]
        saved: Option<[u8; 16]>,
        expected_instance: Option<HostInstance>,
    },
}

impl Target {
    pub fn expected_instance(&self) -> Option<&HostInstance> {
        match self {
            Self::Tailscale {
                expected_instance, ..
            }
            | Self::Lan {
                expected_instance, ..
            } => expected_instance.as_ref(),
        }
    }

    pub fn validate(&self) -> io::Result<()> {
        match self {
            Self::Tailscale { target, .. } => target.validate().map_err(|_| invalid()),
            Self::Lan { route, .. } => validate_lan_route(route).map(|_| ()),
        }
    }
}

pub fn validate_lan_route(value: &str) -> io::Result<SocketAddr> {
    let address: SocketAddr = value.parse().map_err(|_| invalid())?;
    let IpAddr::V4(ip) = address.ip() else {
        return Err(invalid());
    };
    if !ip.is_private() || address.port() != PUBLIC_PORT || address.to_string() != value {
        return Err(invalid());
    }
    Ok(address)
}

/// Pairing input is confined to a fixed binary frame.
///
/// ```compile_fail
/// use rdx_control::client_owner::wire::PairingCode;
/// let code = PairingCode::parse(b"23456789").unwrap();
/// let _ = format!("{code:?}");
/// ```
///
/// ```compile_fail
/// use rdx_control::client_owner::wire::PairingCode;
/// let code = PairingCode::parse(b"23456789").unwrap();
/// let _ = serde_json::to_string(&code);
/// ```
pub struct PairingCode([u8; 8]);
impl PairingCode {
    pub fn parse(value: &[u8]) -> io::Result<Self> {
        const ALPHABET: &[u8] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
        if value.len() != 8 || !value.iter().all(|byte| ALPHABET.contains(byte)) {
            return Err(invalid());
        }
        let mut code = Self([0; 8]);
        code.0.copy_from_slice(value);
        Ok(code)
    }
    pub fn as_bytes(&self) -> &[u8; 8] {
        &self.0
    }
}
impl Drop for PairingCode {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidRequest,
    Unavailable,
    Busy,
    Expired,
    Cancelled,
    ConnectionFailed,
    AuthenticationFailed,
    PairingFailed,
    CleanupUncertain,
    Internal,
    /// The host answered and offers no Direct session, which is all the app can view. Only
    /// the app's owner sends it, to the terminal that opened the attempt, which ends the join
    /// saying what the host needs (`rdx-client-owner`, `Runtime::direct_unavailable`). An
    /// owner from before the app does not know the word; the viewer bridge's owner never sends
    /// it.
    DirectUnavailable,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedDevice {
    #[serde(with = "hex_id")]
    pub handle: [u8; 16],
    pub route: String,
    pub state: SavedDeviceState,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SavedDeviceState {
    Authenticated {
        instance: HostInstance,
        snapshot: Box<HostSnapshot>,
    },
    Unreachable {},
    Pending {},
    Unavailable {},
}

impl SavedDeviceState {
    /// What is said of a saved pairing whose host answered its status check as that pairing.
    /// An answer in words no host sends is passed on as nothing: the check is called
    /// unavailable, which names no instance to open, and the rest of the page stays readable,
    /// where carrying the answer would make the whole page one the wire refuses.
    pub fn answered(instance: HostInstance, snapshot: HostSnapshot) -> Self {
        if snapshot.validate().is_ok() {
            Self::Authenticated {
                instance,
                snapshot: Box::new(snapshot),
            }
        } else {
            Self::Unavailable {}
        }
    }
}

impl SavedDevice {
    fn validate(&self) -> io::Result<()> {
        validate_lan_route(&self.route)?;
        if let SavedDeviceState::Authenticated { snapshot, .. } = &self.state {
            snapshot.validate().map_err(|_| invalid())?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscoveryTrust {
    Saved,
    Unverified,
    /// The host is announced on this network and gave no answer that lists it. There are
    /// two kinds, told apart by the row's `saved`, which is optional on such a row. With
    /// `saved` the host is announced at the address that saved pairing was last joined at,
    /// or with that pairing's key, and did not answer as that pairing. Without `saved` it
    /// matches no pairing and gave no answer to the question any device may ask: any
    /// device on the network can announce such a record, so that row is nobody's paired
    /// computer. Either row says only that a computer is there. It is never opened:
    /// nothing has shown which computer it is, and a host that stands where a paired one
    /// stood is not offered a new pairing from a list. Sent only on a watch that asked for
    /// `ListDetail::Explained`.
    Silent,
}

/// What a terminal asks to be told of a watch's list beyond the hosts that answered. Without
/// it a terminal is sent exactly what it was sent before the addition, which is all an older
/// one can read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ListDetail {
    /// Why a snapshot is partial, where the owner knows (`DiscoveryCause`), and on a browse
    /// watch the rows of hosts that are announced and gave no answer that lists them
    /// (`DiscoveryTrust::Silent`): as the saved pairing they match, or, matching none, to
    /// the question any device may ask.
    Explained,
    /// Everything `Explained` gives, and on each snapshot what the viewer's own Local Network
    /// check found (`LocalNetworkAnswer`), where it has an answer. An owner from before it
    /// cannot decode the value and ends the connection, as for any value it does not know.
    Checked,
}

/// What macOS answers the viewer when it asks to use the local network, by the viewer's own
/// check (`rdx_session::lan::discovery::LocalNetworkWatch`). The owner sends it only on a
/// watch that asked for `ListDetail::Checked`, and only where it has an answer: only a macOS
/// viewer checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalNetworkAnswer {
    /// macOS lets the viewer use the local network.
    Allowed,
    /// macOS refuses it.
    Denied,
    /// macOS has not been answered: its question may not have been shown.
    Unanswered,
    /// A name this build does not know, from an owner that knows more answers. It is read so
    /// that a new answer needs no new opt-in, and never written.
    Unknown,
}

const LOCAL_NETWORK_ANSWERS: [(LocalNetworkAnswer, &str); 3] = [
    (LocalNetworkAnswer::Allowed, "allowed"),
    (LocalNetworkAnswer::Denied, "denied"),
    (LocalNetworkAnswer::Unanswered, "unanswered"),
];

impl Serialize for LocalNetworkAnswer {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let known = LOCAL_NETWORK_ANSWERS
            .iter()
            .find(|(answer, _)| answer == self);
        match known {
            Some((_, name)) => serializer.serialize_str(name),
            None => Err(serde::ser::Error::custom("an unknown answer has no name")),
        }
    }
}

impl<'de> Deserialize<'de> for LocalNetworkAnswer {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Owned, as for a cause: the tagged message this is a field of buffers its content.
        let name = String::deserialize(deserializer)?;
        let known = LOCAL_NETWORK_ANSWERS
            .iter()
            .find(|(_, known)| *known == name);
        Ok(known.map_or(Self::Unknown, |(answer, _)| *answer))
    }
}

/// Why a snapshot is partial. The owner sends it only on a watch that asked for
/// `ListDetail::Explained`, and only where it knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiscoveryCause {
    /// The system does not let the viewer use the local network: on macOS the viewer's
    /// Local Network permission.
    LocalNetworkDenied,
    /// A name this build does not know, from an owner that knows more causes. It is read so
    /// that a new cause needs no new opt-in, and never written.
    Unknown,
}

const LOCAL_NETWORK_DENIED: &str = "local_network_denied";

impl Serialize for DiscoveryCause {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::LocalNetworkDenied => serializer.serialize_str(LOCAL_NETWORK_DENIED),
            Self::Unknown => Err(serde::ser::Error::custom("an unknown cause has no name")),
        }
    }
}

impl<'de> Deserialize<'de> for DiscoveryCause {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Owned, as for a step: the tagged message this is a field of buffers its content.
        let name = String::deserialize(deserializer)?;
        Ok(if name == LOCAL_NETWORK_DENIED {
            Self::LocalNetworkDenied
        } else {
            Self::Unknown
        })
    }
}

/// How a discovery watch lists hosts. Without a mode the watch offers only hosts that became
/// available after it started, each hosting run once, which is what a listener wants.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscoveryMode {
    /// Every available host on this network, for as long as it advertises, openable repeatedly.
    Browse,
}

/// What a terminal asks to be told of its attempts beyond their phases. Without it a terminal
/// is sent exactly what it was sent before the addition, which is all an older one can read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptDetail {
    /// The steps inside the starting, connecting and negotiating phases.
    Steps,
}

/// A step inside a phase, in the order an attempt takes them. The owner sends each at most
/// once per attempt and never one that comes before another it already sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AttemptStep {
    OpeningPairingStore,
    CheckingSavedPairings,
    CheckingStatus,
    RequestingDesktop,
    WindowLoaded,
    OfferSent,
    AnswerReceived,
    MediaConnected,
    /// A name this build does not know, from an owner that knows more steps. It is read so
    /// that a new step needs no new opt-in, and never written.
    Unknown,
}

const STEP_NAMES: [(AttemptStep, &str); 8] = [
    (AttemptStep::OpeningPairingStore, "opening_pairing_store"),
    (
        AttemptStep::CheckingSavedPairings,
        "checking_saved_pairings",
    ),
    (AttemptStep::CheckingStatus, "checking_status"),
    (AttemptStep::RequestingDesktop, "requesting_desktop"),
    (AttemptStep::WindowLoaded, "window_loaded"),
    (AttemptStep::OfferSent, "offer_sent"),
    (AttemptStep::AnswerReceived, "answer_received"),
    (AttemptStep::MediaConnected, "media_connected"),
];

impl Serialize for AttemptStep {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let known = STEP_NAMES.iter().find(|(step, _)| step == self);
        match known {
            Some((_, name)) => serializer.serialize_str(name),
            None => Err(serde::ser::Error::custom("an unknown step has no name")),
        }
    }
}

impl<'de> Deserialize<'de> for AttemptStep {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Owned: the tagged message this is a field of buffers its content, and a borrowed
        // read of that can fail.
        let name = String::deserialize(deserializer)?;
        let known = STEP_NAMES.iter().find(|(_, known)| *known == name);
        Ok(known.map_or(Self::Unknown, |(step, _)| *step))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscoveryRow {
    pub selection: SelectionId,
    pub name: String,
    pub trust: DiscoveryTrust,
    /// The saved pairing behind the row, sent only on a browse watch so its terminal can tell
    /// the row from a saved computer it already lists. Absent has exactly one encoding.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "optional_handle::serialize",
        deserialize_with = "optional_handle::present"
    )]
    pub saved: Option<[u8; 16]>,
}

macro_rules! terminal_messages {
    ($public:ident, $json:ident, { $($(#[$variant_attr:meta])* $name:ident { $($(#[$field_attr:meta])* $field:ident : $ty:ty),* $(,)? }),* $(,)? }, { $($(#[$secret_attr:meta])* $secret:ident { $($secret_field:ident : $secret_ty:ty),* $(,)? }),* $(,)? }) => {
        pub enum $public {
            $($(#[$variant_attr])* $name { $($field: $ty),* },)*
            $($(#[$secret_attr])* $secret { $($secret_field: $secret_ty),* },)*
        }
        #[derive(Serialize, Deserialize)]
        #[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
        pub(super) enum $json { $($(#[$variant_attr])* $name { $($(#[$field_attr])* $field: $ty),* },)* }
        impl From<$json> for $public {
            fn from(value: $json) -> Self {
                match value { $($(#[$variant_attr])* $json::$name { $($field),* } => Self::$name { $($field),* },)* }
            }
        }
        impl $public {
            pub(super) fn json(&self) -> io::Result<Vec<u8>> {
                let value = match self {
                    $($(#[$variant_attr])* Self::$name { $($field),* } => $json::$name { $($field: $field.clone()),* },)*
                    $($(#[$secret_attr])* Self::$secret { .. } => return Err(invalid()),)*
                };
                serde_json::to_vec(&value).map_err(|_| invalid())
            }
        }
    };
}

/// The places an open may name for its window's display (`rdx join --display`): the host
/// lists at most 16 displays, and 1 is its main one.
pub const OPEN_DISPLAYS: std::ops::RangeInclusive<u8> = 1..=16;

/// Whether `app` is an application an open may name for its window to show alone
/// (`rdx stream`): a bundle identifier of 1 to 255 bytes of ASCII letters, digits, `-` and
/// `.`, the rule of APP_OPEN (`rdx_input::app_window::is_bundle_identifier`).
pub fn is_open_app(app: &str) -> bool {
    (1..=255).contains(&app.len())
        && app
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'.')
}

terminal_messages!(TerminalCommand, JsonTerminalCommand, {
    Open { request: RequestId, mode: RequestMode, target: Target, #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")] detail: Option<AttemptDetail>, #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")] display: Option<u8>, #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")] app: Option<String> },
    Renew { attempt: AttemptKey, sequence: u64 },
    Release { attempt: AttemptKey, transfer: TransferId },
    TransferStatus { key: TransferKey },
    Cancel { attempt: AttemptKey },
    List { #[serde(with = "optional_handle")] after: Option<[u8; 16]> },
    DiscoverStart { #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")] mode: Option<DiscoveryMode>, #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")] detail: Option<AttemptDetail>, #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")] list: Option<ListDetail> },
    DiscoverPoll { watch: WatchId },
    DiscoverStop { watch: WatchId },
    DiscoverDismiss { watch: WatchId, selection: SelectionId },
    OpenObserved { watch: WatchId, selection: SelectionId, request: RequestId },
    Retry { attempt: AttemptKey },
    Agent { request: AgentRequest },
}, {
    Code { attempt: AttemptKey, prompt: PromptId, code: PairingCode },
    ResultQuery { key: TransferKey, token: ResultToken },
});

terminal_messages!(TerminalEvent, JsonTerminalEvent, {
    Hello { owner: OwnerInstance },
    Bound { owner: OwnerInstance, attempt: AttemptKey },
    NeedCode { attempt: AttemptKey, prompt: PromptId, expires_in_ms: u64 },
    Progress { attempt: AttemptKey, phase: AttemptPhase },
    Step { attempt: AttemptKey, step: AttemptStep },
    Transferred { key: TransferKey },
    TransferResult { key: TransferKey, result: HistoricalResult },
    Ended { attempt: AttemptKey, outcome: ViewerOutcome },
    Error { code: ErrorCode },
    Devices { devices: Vec<SavedDevice>, #[serde(with = "optional_handle")] next: Option<[u8; 16]>, partial: bool },
    DiscoverySnapshot { watch: WatchId, rows: Vec<DiscoveryRow>, partial: bool, #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")] cause: Option<DiscoveryCause>, #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")] local_network: Option<LocalNetworkAnswer> },
    Agent { reply: AgentReply },
}, {
    ReadyToTransfer { key: TransferKey, token: ResultToken, release_in_ms: u64 },
    // Chunk `index` of the planes of the screenshot the event before it announced.
    AgentChunk { index: u32, bytes: Vec<u8> },
});

pub(super) fn attempt(key: AttemptKey) -> io::Result<()> {
    if key.number.get() == 0 {
        return Err(invalid());
    }
    Ok(())
}
pub(super) fn transfer(key: TransferKey) -> io::Result<()> {
    attempt(key.attempt)?;
    if key.owner != key.attempt.owner {
        return Err(invalid());
    }
    Ok(())
}
fn binding(key: AttemptKey, window: WindowBinding) -> io::Result<()> {
    attempt(key)?;
    if window.renderer.0 == 0 {
        return Err(invalid());
    }
    Ok(())
}

impl ParentCommand {
    pub fn validate(&self) -> io::Result<()> {
        match self {
            Self::Initialize { .. } | Self::Shutdown {} => Ok(()),
            Self::AgentReply { call, reply } => {
                agent_words()?;
                super::agent::agent_call(*call)?;
                // A screenshot goes with its planes, as `AgentScreenshot`.
                if matches!(reply, AgentReply::Screenshot { .. }) {
                    return Err(invalid());
                }
                reply.validate()
            }
            Self::AgentScreenshot {
                call,
                screenshot,
                planes,
            } => {
                agent_words()?;
                super::agent::agent_call(*call)?;
                screenshot.validate()?;
                if planes.as_bytes().len() == screenshot.planes_len() {
                    Ok(())
                } else {
                    Err(invalid())
                }
            }
            Self::CancelRecovery { origin } | Self::AbortRecovery { origin } => attempt(*origin),
            Self::NativeClipboard {
                attempt,
                window,
                completion,
            } => {
                binding(*attempt, *window)?;
                completion.validate()
            }
            Self::WindowInput {
                attempt,
                window,
                input,
            } => {
                binding(*attempt, *window)?;
                input.validate()
            }
            Self::WindowReady { attempt, window }
            | Self::FirstFrame { attempt, window }
            | Self::AcceptOwnership {
                attempt, window, ..
            }
            | Self::WindowClosed { attempt, window } => binding(*attempt, *window),
        }
    }
}
impl ParentEvent {
    pub fn validate(&self) -> io::Result<()> {
        match self {
            Self::OwnerReady { .. } | Self::OwnerClosed {} => Ok(()),
            Self::NativeClipboard {
                attempt,
                window,
                request,
            } => {
                binding(*attempt, *window)?;
                request.validate()
            }
            Self::AgentCall { call, request, .. } => {
                agent_words()?;
                super::agent::agent_call(*call)?;
                request.validate()
            }
            Self::AgentGone { .. } => agent_words(),
            Self::AgentTarget {
                attempt,
                window,
                target,
            } => {
                agent_words()?;
                binding(*attempt, *window)?;
                agent_target(target)
            }
            Self::WindowEvent {
                attempt,
                window,
                event,
            } => {
                binding(*attempt, *window)?;
                event.validate()
            }
            Self::OpenWindow { attempt, window }
            | Self::OfferOwnership {
                attempt, window, ..
            } => binding(*attempt, *window),
            Self::AttemptClosed { attempt: key, .. } => attempt(*key),
            Self::RecoveryWaiting {
                origin,
                attempt: key,
            } => {
                attempt(*origin)?;
                attempt(*key)?;
                if origin.owner != key.owner
                    || origin.request != key.request
                    || origin.number.0 > key.number.0
                {
                    return Err(invalid());
                }
                Ok(())
            }
            Self::RecoveryEnded { origin, .. } => attempt(*origin),
        }
    }
}
impl TerminalCommand {
    pub fn validate(&self) -> io::Result<()> {
        match self {
            Self::Open {
                mode,
                target,
                display,
                app,
                ..
            } => {
                target.validate()?;
                if *mode == RequestMode::Managed && target.expected_instance().is_none() {
                    return Err(invalid());
                }
                // An application is the window's to show alone, for a window of its own and
                // never for a managed session; such a window shows no display.
                match app {
                    None => {}
                    Some(app)
                        if *mode == RequestMode::Direct
                            && display.is_none()
                            && is_open_app(app) => {}
                    Some(_) => return Err(invalid()),
                }
                // A display is the window's to start on: a place from 1 to 16 in the host's
                // first list, for a window of its own and never for a managed session.
                match display {
                    None => Ok(()),
                    Some(place)
                        if *mode == RequestMode::Direct && OPEN_DISPLAYS.contains(place) =>
                    {
                        Ok(())
                    }
                    Some(_) => Err(invalid()),
                }
            }
            Self::Agent { request } => {
                agent_words()?;
                request.validate()
            }
            Self::Renew {
                attempt: key,
                sequence,
            } => {
                attempt(*key)?;
                if *sequence == 0 {
                    Err(invalid())
                } else {
                    Ok(())
                }
            }
            Self::Release { attempt: key, .. }
            | Self::Code { attempt: key, .. }
            | Self::Cancel { attempt: key }
            | Self::Retry { attempt: key } => attempt(*key),
            Self::TransferStatus { key } | Self::ResultQuery { key, .. } => transfer(*key),
            Self::List { .. }
            | Self::DiscoverStart { .. }
            | Self::DiscoverPoll { .. }
            | Self::DiscoverStop { .. }
            | Self::DiscoverDismiss { .. }
            | Self::OpenObserved { .. } => Ok(()),
        }
    }
}
impl TerminalEvent {
    pub fn validate(&self) -> io::Result<()> {
        match self {
            Self::Hello { .. } => Ok(()),
            Self::Agent { reply } => {
                agent_words()?;
                reply.validate()
            }
            Self::AgentChunk { bytes, .. } => {
                agent_words()?;
                if (1..=super::MAX_AGENT_CHUNK).contains(&bytes.len()) {
                    Ok(())
                } else {
                    Err(invalid())
                }
            }
            Self::Bound {
                owner,
                attempt: key,
            } => {
                attempt(*key)?;
                if *owner != key.owner {
                    Err(invalid())
                } else {
                    Ok(())
                }
            }
            Self::NeedCode {
                attempt: key,
                expires_in_ms,
                ..
            } => {
                attempt(*key)?;
                if *expires_in_ms == 0 {
                    Err(invalid())
                } else {
                    Ok(())
                }
            }
            Self::Progress { attempt: key, .. }
            | Self::Step { attempt: key, .. }
            | Self::Ended { attempt: key, .. } => attempt(*key),
            Self::Transferred { key } | Self::TransferResult { key, .. } => transfer(*key),
            Self::ReadyToTransfer {
                key, release_in_ms, ..
            } => {
                transfer(*key)?;
                if !(1..=15000).contains(release_in_ms) {
                    Err(invalid())
                } else {
                    Ok(())
                }
            }
            Self::Error { .. } => Ok(()),
            Self::Devices { devices, next, .. } => {
                if devices.len() > MAX_DEVICES
                    || devices
                        .windows(2)
                        .any(|pair| pair[0].handle >= pair[1].handle)
                {
                    return Err(invalid());
                }
                if next.is_some() && devices.last().map(|device| device.handle) != *next {
                    return Err(invalid());
                }
                for device in devices {
                    device.validate()?;
                }
                Ok(())
            }
            Self::DiscoverySnapshot {
                rows,
                partial,
                cause,
                ..
            } => {
                // A cause says why a list is partial: a whole list has none.
                if rows.len() > 32 || (cause.is_some() && !partial) {
                    return Err(invalid());
                }
                for (index, row) in rows.iter().enumerate() {
                    text(&row.name, 128)?;
                    if row.name.chars().any(char::is_control)
                        || rows[..index]
                            .iter()
                            .any(|previous| previous.selection == row.selection)
                    {
                        return Err(invalid());
                    }
                }
                Ok(())
            }
        }
    }
}

fn text(value: &str, maximum: usize) -> io::Result<()> {
    if value.is_empty() || value.len() > maximum || value.contains('\0') {
        Err(invalid())
    } else {
        Ok(())
    }
}
fn ice(mid: &str, mline: u32, candidate: &str) -> io::Result<()> {
    if mid.len() > 256
        || mid.contains(['\0', '\r', '\n'])
        || mline > i32::MAX as u32
        || candidate.contains(['\r', '\n'])
    {
        return Err(invalid());
    }
    text(candidate, 8192)
}

mod optional_handle {
    use super::hex_id;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    #[derive(Serialize, Deserialize)]
    struct Handle(#[serde(with = "hex_id")] [u8; 16]);
    pub fn serialize<S: Serializer>(
        value: &Option<[u8; 16]>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value.map(Handle).serialize(serializer)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<[u8; 16]>, D::Error> {
        Option::<Handle>::deserialize(deserializer).map(|value| value.map(|handle| handle.0))
    }
    /// For a field that is left out when empty: an explicit null is rejected.
    pub fn present<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<[u8; 16]>, D::Error> {
        Handle::deserialize(deserializer).map(|handle| Some(handle.0))
    }
}
