pub mod access;
pub use access::{GrantedPolicy, ParsedCapability, PeerStanding, Role};
mod availability;
pub use availability::{AvailabilityClock, AvailabilityTiming};
#[cfg(feature = "experimental-lan")]
pub mod lan;

mod admission;
mod apps;
pub use apps::{AppsAnswer, HostApp, MAX_APPS, MAX_APP_NAME};
mod connection;
mod dial;
mod maintenance;
#[cfg(feature = "experimental-lan")]
pub use connection::Ed25519Spki;
pub use connection::PeerIdentity;
/// The CLI a host hands its update to, and the receipt of how that update ended.
#[cfg(all(
    feature = "host-config",
    feature = "experimental-lan",
    any(target_os = "macos", target_os = "linux", target_os = "windows")
))]
pub use maintenance::saved as maintenance_files;
pub use maintenance::{
    Ask as MaintenanceAsk, BuildAnswer, BuildReport, LastUpdate, UpdateAnswer, UpdateRefusal,
};
pub mod clipboard;
#[cfg(feature = "host")]
mod endpoints;
#[cfg(feature = "host")]
mod listeners;
mod mode;
pub use mode::{
    DesktopRequest, DirectBinding, EndReason, Features, HostKey, InvalidFeatures, Transport,
    FEATURE_APP_WINDOW, FEATURE_AUDIO, FEATURE_CLIPBOARD, FEATURE_CLIPBOARD_IMAGES,
    FEATURE_CLIPBOARD_KEYS, FEATURE_CURSOR, FEATURE_DISPLAYS, FEATURE_ECN, FEATURE_HEVC_444,
    FEATURE_INPUT, FEATURE_MICROPHONE, FEATURE_QUALITY, FEATURE_STILLS, FEATURE_V2_LOW_LATENCY,
    FEATURE_VIEWPORT,
};
pub mod peer_name;
/// The key a viewer pins for each host it reaches over Tailscale.
#[cfg(feature = "experimental-lan")]
pub mod pins;
pub mod still;
mod tailscale;
pub use tailscale::local::{
    find as find_local_tailscale, peer_paths, Answer, ApiEndpoint, Asked, Changes, EndpointRefusal,
    LocalPrefs, LocalTailscale, NoAnswer, NoLocalTailscale, PeerPath, Peers, PingReport, Proto,
    RelayRegion, Route, Subject, TailscaleBackend, TailscaleSource, MAX_ANSWER,
};
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub use tailscale::TailscaleRefusal;
pub use tailscale::{NoTailscale, PeerPlatform, TailscaleProgram};
mod target;
mod thumbnail;
pub use target::{
    node_holding, NodeId, PublicAddress, PublicEndpoints, PublicTarget, ResolveError, SelfDevice,
    MAX_PUBLIC_ENDPOINTS, THIS_COMPUTER,
};
pub use thumbnail::{ThumbnailAnswer, MAX_THUMBNAIL_BYTES};
mod transport;

#[cfg(feature = "host")]
pub use admission::{AuthenticatedIntent, DesktopService, PendingRequest};
pub use admission::{
    DesktopTarget, HostIdentity, HostObservation, HostStatus, StatusCheck, PUBLIC_PORT,
};
/// The words a `HostStatus` may hold, field by field.
pub use rdx_protocol::host_words;
pub use rdx_protocol::HostInstance;
#[cfg(feature = "host")]
pub use transport::{held_address_notice, TailnetListener, TailnetRefresh};
pub use transport::{
    SendReceipt, Session, Signal, CONTROL_QUEUE, DIRECT_QUEUE, MAX_CONTROL_MESSAGE,
    MAX_DIRECT_MESSAGE,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    DaemonUnavailable,
    Unauthorized,
    TargetMismatch,
    InvalidProtocol,
    Io,
    ConnectionTimeout,
    IdentityTimeout,
    HandshakeTimeout,
    Timeout,
    Closed,
    LimitExceeded,
    Busy,
    /// The host knows this device for one of its owner's and does not let it in.
    NotPermitted,
    /// The host let this device in and cannot run the session asked of it: it answered a
    /// `direct` request (on a host, any request) with `Unavailable`. It says nothing about
    /// access.
    DirectUnavailable,
    /// The host proved the key of a saved LAN pairing, was sent this computer's proof of
    /// that pairing and ended its TLS stream where its own proof was due. A host does that
    /// only when it holds no pairing for the proof, as after it forgot this computer, and
    /// the end is a record of the TLS session with the pinned host, which nobody on the
    /// path can make. A connection that merely stops there is [`Error::Io`], and so is
    /// every such refusal by a host from before it ended its stream this way.
    PairingNotAccepted,
}

impl std::fmt::Display for Error {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(match self {
            Self::DaemonUnavailable => "Tailscale identity is unavailable",
            Self::Unauthorized => "the connection is not authorized",
            Self::TargetMismatch => "the authenticated host does not match the selected target",
            Self::InvalidProtocol => "invalid signaling message",
            Self::Io => "signaling connection failed",
            Self::ConnectionTimeout => "TCP connection deadline exceeded",
            Self::IdentityTimeout => "Tailscale identity deadline exceeded",
            Self::HandshakeTimeout => "signaling handshake deadline exceeded",
            Self::Timeout => "signaling deadline exceeded",
            Self::Closed => "signaling connection is closed",
            Self::LimitExceeded => "signaling limit exceeded",
            Self::Busy => "the host is already in use",
            Self::NotPermitted => "this device is not allowed to connect to that host",
            Self::DirectUnavailable => "that host does not offer Direct sessions",
            Self::PairingNotAccepted => "the host did not accept this saved pairing",
        })
    }
}

impl std::error::Error for Error {}
