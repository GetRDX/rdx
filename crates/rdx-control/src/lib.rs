pub mod admin_only;
pub mod app_bridge;
pub mod client_owner;
#[cfg(target_os = "macos")]
pub mod code_signing;
mod control_pane;
mod flat_frame;
pub mod guest;
pub mod interface;

#[cfg(windows)]
pub mod windows_startup;

#[cfg(windows)]
pub mod windows_package;

pub mod invitation;
pub mod lease_move;
pub mod plan_key;
pub mod rfc3339;
mod startup;
pub mod viewer;
pub(crate) mod windows_authenticode;
pub use control_pane::running_control_pane;
pub use plan_key::{built_in_key, PlanKeyError};
pub use startup::*;

use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};

// Defined in `rdx-protocol`, which has no platform code, so that the viewer core can share
// them without this crate. Every existing path through `rdx_control` stays valid.
pub use rdx_protocol::{valid_nonce, HostInstance, CHANNEL, PUBLIC_PORT, SESSION_PROTOCOL};

pub const CONTROL_PROTOCOL: u8 = 4;
pub const MEDIA_ABI: u8 = 6;
pub const MAX_FRAME: usize = 16 * 1024;

fn is_false(value: &bool) -> bool {
    !*value
}

pub fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub fn nonce() -> io::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).map_err(|_| invalid("random source unavailable"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PermissionPhase {
    #[default]
    Checking,
    Guiding,
    Ready,
    RestartOffered,
    Restarting,
    RestartRequired,
    Stopping,
    CleanupUncertain,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HostTransport {
    Tailscale,
    Lan,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostEndpoint {
    pub transport: HostTransport,
    pub address: std::net::SocketAddr,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PairingAvailability {
    UnsupportedStorage,
    UnsafeStorage,
    CorruptStorage,
    StorageFailed,
    WorkerFailed,
    Unavailable,
    Closed,
    Open,
}

/// Why the pairing code that a host opened last takes no more starts (`Message::PairingWindow`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PairingLimit {
    /// The code's own five starts are used.
    Code,
    /// The host's 100 starts per 24 hours of its running are used.
    Daily,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostSnapshot {
    pub endpoints: Vec<HostEndpoint>,
    pub pairing: PairingAvailability,
    pub address: Option<String>,
    pub listener: String,
    pub screen_capture: String,
    pub accessibility: String,
    pub event_posting: String,
    pub permission_phase: PermissionPhase,
    pub desktop: String,
    pub occupancy: String,
    /// A host that serves guest links says how many it holds while it holds any, and whether a
    /// guest is in. Absent otherwise, so a reader from before it still reads the rest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guest_links: Option<guest::GuestLinks>,
    /// While `occupancy` is `in_use`, the number of the session the host's saved peer record
    /// (`host-peer.json`) carries for it. A reader names the device that record holds only when
    /// the two agree, so a record that a save has not yet replaced never names the device of
    /// the session before. Absent at any other time, and from a host that keeps no record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<u64>,
}

impl Default for HostSnapshot {
    fn default() -> Self {
        Self {
            address: None,
            endpoints: Vec::new(),
            pairing: PairingAvailability::Unavailable,
            listener: "starting".into(),
            screen_capture: "unknown".into(),
            accessibility: "unknown".into(),
            event_posting: "unknown".into(),
            permission_phase: PermissionPhase::Checking,
            desktop: "not_attempted".into(),
            occupancy: "vacant".into(),
            guest_links: None,
            session: None,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ViewerOutcome {
    IntentionalDisconnect,
    RemoteEnded,
    ConnectionLost,
    Fatal,
    CleanupUncertain,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NativeAdoption {
    Adopted,
    AlreadyNative,
    LegacyOwner,
    Stopping,
    Denied,
    Expired,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Message {
    OpenInvitation {
        instance: HostInstance,
        nonce: String,
        owner_nonce: Option<String>,
        mode: invitation::Mode,
    },
    InvitationDelivered {
        instance: HostInstance,
        nonce: String,
    },
    HostHello {
        nonce: String,
        instance: String,
    },
    Lease {
        nonce: String,
        instance: String,
        command_nonce: String,
        /// Said by a Windows lease holder that keeps its host in the background with no
        /// screen of its own (sign-in startup's owner, the `--detach` owner): such a host
        /// also gives a renewed pairing code to another command of its account
        /// (`invitation::granted`). Every other lease leaves it out, so its bytes are what
        /// they were before the word, and a lease without it is not one. A macOS or Linux
        /// host has lifetimes of its own and refuses a lease that says it.
        #[serde(default, skip_serializing_if = "is_false")]
        background: bool,
    },
    ResumeLease {
        nonce: String,
        instance: String,
        ticket: RestartTicket,
    },
    ResumeCommitted {
        instance: HostInstance,
        ticket: RestartTicket,
    },
    RestartPrepared {
        ticket: RestartTicket,
    },
    RestartAccepted {
        ticket: RestartTicket,
    },
    RestartDrained {
        ticket: RestartTicket,
        cleanup_confirmed: bool,
    },
    ResumeHello {
        nonce: String,
    },
    ResumeRequest {
        nonce: String,
        ticket: RestartTicket,
    },
    ResumeReady {
        nonce: String,
        ticket: RestartTicket,
    },
    Renew {
        instance: String,
    },
    Inspect {},
    InspectCapabilities {},
    InspectLifetime {},
    HostLifetime {
        instance: HostInstance,
        lifetime: HostLifetime,
    },
    StartupHello {
        nonce: String,
    },
    StartupRequest {
        nonce: String,
        action: StartupAction,
    },
    StartupResult {
        nonce: String,
        report: StartupReport,
    },
    HostCapabilities {
        instance: HostInstance,
        native_lifetime_transfer: bool,
        permission_restart: bool,
        /// Said by a Windows host whose lease a terminal or an interface holds: it moves to
        /// the background owner of `rdx host --detach` while it runs (`lease_move`). Left
        /// out everywhere else, so a report without it, as an earlier host's, offers no move.
        #[serde(default, skip_serializing_if = "is_false")]
        lease_transfer: bool,
    },
    EnableNativeTransfer {
        instance: HostInstance,
    },
    LeaseTransferReady {
        instance: HostInstance,
    },
    AdoptNative {
        instance: HostInstance,
    },
    NativeAdoption {
        instance: HostInstance,
        outcome: NativeAdoption,
    },
    HostTransferred {
        instance: HostInstance,
    },
    /// The background owner of `rdx host --detach` asks a Windows host for its lease, naming
    /// the nonce that its own commands will prove (`lease_move`).
    AdoptLease {
        instance: HostInstance,
        command_nonce: String,
    },
    /// The host's answer to that request when the host does not move.
    LeaseMoveRefused {
        instance: HostInstance,
        refusal: lease_move::Refusal,
    },
    /// The host to its lease holder, in place of the answer to a renewal: the process
    /// `process_id`, of this account and session, asks for the lease.
    LeaseMoveAsked {
        instance: HostInstance,
        process_id: u32,
    },
    /// The lease holder lets the lease go, proving it with its own command nonce. `job` is
    /// the handle of the host's job, duplicated into the asking process; `in_job`, that the
    /// host also stays in the job around the holder, which does not end it.
    LeaseMoveConsented {
        instance: HostInstance,
        command_nonce: String,
        job: u64,
        #[serde(default, skip_serializing_if = "is_false")]
        in_job: bool,
    },
    /// The lease holder keeps the lease, and why.
    LeaseMoveDeclined {
        instance: HostInstance,
        refusal: lease_move::Refusal,
    },
    /// The host to the asker: the job it is given, valid in its own process.
    LeaseOffered {
        instance: HostInstance,
        job: u64,
        #[serde(default, skip_serializing_if = "is_false")]
        in_job: bool,
    },
    /// The asker holds the job: the host's lease is the asker's from the host's next word.
    LeaseTaken {
        instance: HostInstance,
    },
    Stop {
        instance: String,
    },
    StopFenced {
        instance: String,
        fence: LifecycleStopFence,
    },
    HostState {
        instance: String,
        snapshot: HostSnapshot,
    },
    Stopped {
        instance: String,
        cleanup_confirmed: bool,
        snapshot: HostSnapshot,
    },
    CleanupPending {
        instance: String,
    },
    /// Asks the running host to revoke one saved LAN pairing in the store it owns.
    ForgetPairing {
        peer_key: String,
        generation: u64,
    },
    PairingForgotten {
        generation: u64,
    },
    /// Asks the running host why the pairing code it opened last takes no more starts.
    /// Optional: a host from before it closes the connection unanswered.
    InspectPairing {
        instance: HostInstance,
    },
    /// `limit` is None while that code still takes starts, once it paired, and with no code.
    PairingWindow {
        instance: HostInstance,
        limit: Option<PairingLimit>,
    },
    /// Asks the running host to forgive the pairing starts it counted in the last 24 hours
    /// of its running. Optional, as `InspectPairing` is.
    ResetPairingStarts {},
    PairingStartsReset {},
    /// Asks the running macOS host to show its own permission setup window
    /// (`permission_setup`). Optional, as `InspectPairing` is.
    ShowPermissionSetup {},
    /// `shown` is false when Screen Recording and Accessibility both work, and no window was
    /// shown.
    PermissionSetupShown {
        shown: bool,
    },
    /// Asks the host for one guest link that belongs to this connection (`guest`).
    GuestLinkOpen {
        splice: String,
        page: String,
        /// The plan file's bytes, as lowercase hex.
        #[serde(with = "guest::secret")]
        plan: zeroize::Zeroizing<String>,
        seconds: u64,
        input: bool,
        /// The link's guest may be offered this computer's sound (`rdx host guest --audio`).
        audio: bool,
        /// The link's guest may forward microphone audio (`rdx host guest --input --mic`).
        #[serde(default, skip_serializing_if = "is_false")]
        mic: bool,
        /// Where billing's `guest-links` is reached, for a link it should know of.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        billing: Option<String>,
    },
    /// The link's address, with its secret, once the link waits at the splice.
    GuestLinkReady {
        link: String,
        #[serde(with = "guest::secret")]
        url: zeroize::Zeroizing<String>,
    },
    GuestLinkReport {
        link: String,
        report: guest::GuestReport,
    },
    GuestLinkRefused {
        refusal: guest::GuestOpenRefusal,
    },
    /// Turns this connection's link off.
    GuestLinkOff {},
    Error {
        code: String,
    },
}

struct Frame {
    schema_version: u8,
    message: Message,
}

impl Serialize for Frame {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        flat_frame::serialize_with_prefix(
            "schema_version",
            &self.schema_version,
            &self.message,
            serializer,
        )
    }
}

impl<'de> Deserialize<'de> for Frame {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let (schema_version, message) =
            flat_frame::deserialize_with_prefix(deserializer, "schema_version")?;
        Ok(Self {
            schema_version,
            message,
        })
    }
}

impl HostSnapshot {
    fn validate(&self) -> io::Result<()> {
        use rdx_protocol::host_words::{DESKTOP, LISTENER, OCCUPANCY, PERMISSION};
        let permission = |value: &String| PERMISSION.contains(&value.as_str());
        let valid = self.endpoints.len() <= 32
            && self.endpoints.iter().all(|endpoint| {
                endpoint.address.port() != 0 && !endpoint.address.ip().is_unspecified()
            })
            && LISTENER.contains(&self.listener.as_str())
            && permission(&self.screen_capture)
            && permission(&self.accessibility)
            && permission(&self.event_posting)
            && DESKTOP.contains(&self.desktop.as_str())
            && OCCUPANCY.contains(&self.occupancy.as_str())
            && self.address.as_ref().is_none_or(|address| {
                address
                    .parse::<std::net::SocketAddr>()
                    .is_ok_and(|socket| socket.port() != 0 && !socket.ip().is_unspecified())
            })
            && (self.session.is_none() || self.occupancy == "in_use")
            && self.guest_links.is_none_or(|links| links.is_valid());
        if valid {
            Ok(())
        } else {
            Err(invalid("invalid host status"))
        }
    }
}

/// Counts the bytes written to it.
pub(crate) struct Counted(pub(crate) usize);

impl Write for Counted {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 += bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub fn write(stream: &mut impl Write, message: Message) -> io::Result<()> {
    let frame = Frame {
        schema_version: CONTROL_PROTOCOL,
        message,
    };
    // A guest link's plan and address pass through these bytes, so they are wiped, and the
    // buffer is sized once from a first count, so no smaller one is freed holding them.
    let mut counted = Counted(0);
    serde_json::to_writer(&mut counted, &frame)?;
    if counted.0 == 0 || counted.0 > MAX_FRAME {
        return Err(invalid("local message too large"));
    }
    let mut bytes = zeroize::Zeroizing::new(Vec::with_capacity(4 + counted.0));
    bytes.extend_from_slice(&(counted.0 as u32).to_be_bytes());
    serde_json::to_writer(&mut *bytes, &frame)?;
    stream.write_all(&bytes)?;
    stream.flush()
}

pub fn read(stream: &mut impl Read) -> io::Result<Message> {
    let mut length = [0u8; 4];
    stream.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > MAX_FRAME {
        return Err(invalid("invalid local message size"));
    }
    let mut bytes = zeroize::Zeroizing::new(vec![0u8; length]);
    stream.read_exact(&mut bytes)?;
    let frame: Frame = serde_json::from_slice(&bytes)?;
    if frame.schema_version != CONTROL_PROTOCOL {
        return Err(invalid("incompatible local protocol"));
    }
    if let Message::HostState { snapshot, .. } | Message::Stopped { snapshot, .. } = &frame.message
    {
        snapshot.validate()?;
    }
    if let Message::StartupResult {
        report:
            StartupReport {
                hosting: StartupHosting::Live { snapshot, .. },
                ..
            },
        ..
    } = &frame.message
    {
        snapshot.validate()?;
    }
    match &frame.message {
        Message::StopFenced { fence, .. } => fence.validate()?,
        Message::RestartPrepared { ticket }
        | Message::RestartAccepted { ticket }
        | Message::RestartDrained { ticket, .. }
        | Message::ResumeLease { ticket, .. }
        | Message::ResumeRequest { ticket, .. }
        | Message::ResumeReady { ticket, .. }
        | Message::ResumeCommitted { ticket, .. } => ticket.validate()?,
        Message::Lease { command_nonce, .. }
        | Message::AdoptLease { command_nonce, .. }
        | Message::LeaseMoveConsented { command_nonce, .. }
            if !valid_nonce(command_nonce) =>
        {
            return Err(invalid("invalid foreground command identity"))
        }
        #[cfg(any(unix, windows))]
        Message::ForgetPairing { peer_key, .. } if !forget::valid_peer_key(peer_key) => {
            return Err(invalid("invalid pairing key"))
        }
        message => guest::validate(message)?,
    }
    Ok(frame.message)
}

#[cfg(any(unix, windows))]
mod forget;
#[cfg(any(unix, windows))]
pub use forget::{forget_on_running_host, ForgetOutcome, ForgetRequest, HostForget};
#[cfg(any(unix, windows))]
mod pairing_starts;
#[cfg(any(unix, windows))]
pub use pairing_starts::{
    pairing_limit_on_running_host, reset_starts_on_running_host, HostReset, LimitAnswer,
    ResetOutcome, StartsResetRequest,
};
#[cfg(unix)]
mod permission_setup;
#[cfg(unix)]
pub use permission_setup::{
    show_permission_setup_on_running_host, HostPermissionSetup, PermissionSetupOutcome,
    PermissionSetupRequest,
};
#[cfg(unix)]
mod local;
#[cfg(unix)]
pub use local::*;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

impl std::fmt::Debug for Message {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("HostControlMessage(<redacted>)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn host_messages_round_trip() {
        for message in [
            Message::HostState {
                instance: "b".repeat(64),
                snapshot: HostSnapshot::default(),
            },
            Message::CleanupPending {
                instance: "b".repeat(64),
            },
        ] {
            let expected = serde_json::to_value(&message).unwrap();
            let mut bytes = Vec::new();
            write(&mut bytes, message).unwrap();
            let actual = read(&mut Cursor::new(bytes)).unwrap();
            assert_eq!(serde_json::to_value(actual).unwrap(), expected);
        }
    }

    #[test]
    fn oversized_frame_is_rejected_before_body_read() {
        let mut bytes = Cursor::new(((MAX_FRAME + 1) as u32).to_be_bytes());
        assert_eq!(
            read(&mut bytes).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(bytes.position(), 4);
    }

    #[test]
    fn incompatible_schema_and_unknown_host_state_are_rejected() {
        for value in [
            serde_json::json!({"schema_version":1,"kind":"inspect"}),
            serde_json::json!({"schema_version":2,"kind":"host_state","instance":"b".repeat(64),"snapshot":{
                "address":null,"listener":"pretend_ready","screen_capture":"unknown","accessibility":"unknown", "desktop":"not_attempted","occupancy":"vacant"
            }}),
        ] {
            let body = serde_json::to_vec(&value).unwrap();
            let mut bytes = (body.len() as u32).to_be_bytes().to_vec();
            bytes.extend(body);
            assert!(read(&mut Cursor::new(bytes)).is_err());
        }
        for bad_snapshot in [
            HostSnapshot {
                address: Some("0.0.0.0:0".into()),
                ..HostSnapshot::default()
            },
            HostSnapshot {
                address: Some("[::]:0".into()),
                ..HostSnapshot::default()
            },
            HostSnapshot {
                address: Some("192.0.2.1:0".into()),
                ..HostSnapshot::default()
            },
            HostSnapshot {
                occupancy: "vacant".into(),
                session: Some(1),
                ..HostSnapshot::default()
            },
        ] {
            assert!(framed(Message::HostState {
                instance: "b".repeat(64),
                snapshot: bad_snapshot,
            })
            .1
            .is_err());
        }
        assert!(framed(Message::HostState {
            instance: "b".repeat(64),
            snapshot: HostSnapshot {
                address: Some("192.0.2.1:49379".into()),
                occupancy: "in_use".into(),
                session: Some(1),
                ..HostSnapshot::default()
            },
        })
        .1
        .is_ok());
    }

    /// A host says what it holds of guest links only while it holds any, so a status without
    /// them is the one a reader from before them reads; a count no host can hold is refused.
    #[test]
    fn a_status_names_guest_links_only_when_given_and_only_counts_a_host_can_hold() {
        use guest::{GuestLinks, GuestPresence};
        let framed = |guest_links| {
            let mut bytes = Vec::new();
            write(
                &mut bytes,
                Message::HostState {
                    instance: "b".repeat(64),
                    snapshot: HostSnapshot {
                        guest_links,
                        ..HostSnapshot::default()
                    },
                },
            )
            .unwrap();
            let text = String::from_utf8_lossy(&bytes[4..]).into_owned();
            (text, read(&mut Cursor::new(bytes)))
        };
        let (text, read_back) = framed(None);
        assert!(!text.contains("guest_links") && read_back.is_ok());
        let live = GuestLinks {
            live: 2,
            guest: Some(GuestPresence {
                input: true,
                sound: true,
            }),
        };
        assert!(matches!(
            framed(Some(live)).1,
            Ok(Message::HostState { snapshot, .. }) if snapshot.guest_links == Some(live)
        ));
        for impossible in [
            GuestLinks {
                live: guest::MOST_LINKS + 1,
                guest: None,
            },
            GuestLinks {
                live: 0,
                guest: Some(GuestPresence {
                    input: false,
                    sound: false,
                }),
            },
        ] {
            assert!(framed(Some(impossible)).1.is_err());
        }
    }

    /// Only a Windows background owner says that it keeps its host in the background, and the
    /// host then gives renewed codes to other commands too. Every other lease is the bytes it
    /// was before the word, and a lease without it, as an earlier owner sends, is not one.
    #[test]
    fn a_lease_says_background_only_when_it_is_and_a_lease_without_the_word_is_not() {
        let framed = |background| {
            let mut bytes = Vec::new();
            write(
                &mut bytes,
                Message::Lease {
                    nonce: "a".repeat(64),
                    instance: "b".repeat(64),
                    command_nonce: "c".repeat(64),
                    background,
                },
            )
            .unwrap();
            let text = String::from_utf8_lossy(&bytes[4..]).into_owned();
            (text, read(&mut Cursor::new(bytes)).unwrap())
        };
        let (present, read_back) = framed(false);
        assert!(!present.contains("background"), "{present}");
        assert!(matches!(
            read_back,
            Message::Lease {
                background: false,
                ..
            }
        ));
        let (kept, read_back) = framed(true);
        assert!(kept.contains("\"background\":true"), "{kept}");
        assert!(matches!(
            read_back,
            Message::Lease {
                background: true,
                ..
            }
        ));
    }

    fn framed(message: Message) -> (String, io::Result<Message>) {
        let mut bytes = Vec::new();
        write(&mut bytes, message).unwrap();
        let text = String::from_utf8_lossy(&bytes[4..]).into_owned();
        (text, read(&mut Cursor::new(bytes)))
    }

    /// Only a Windows host whose lease can move says so, and a report without the word, as
    /// every macOS host and an earlier Windows host give, offers no move.
    #[test]
    fn a_capability_report_offers_a_lease_move_only_when_it_says_so() {
        let report = |lease_transfer| Message::HostCapabilities {
            instance: HostInstance::try_from("a".repeat(64)).unwrap(),
            native_lifetime_transfer: true,
            permission_restart: true,
            lease_transfer,
        };
        let (text, read_back) = framed(report(false));
        assert!(!text.contains("lease_transfer"), "{text}");
        assert!(matches!(
            read_back,
            Ok(Message::HostCapabilities {
                lease_transfer: false,
                ..
            })
        ));
        let (text, read_back) = framed(report(true));
        assert!(text.contains("\"lease_transfer\":true"), "{text}");
        assert!(matches!(
            read_back,
            Ok(Message::HostCapabilities {
                lease_transfer: true,
                ..
            })
        ));
    }

    /// The nonce a background owner asks for the lease with becomes the one the host's lease
    /// holder proves, and the nonce the earlier holder lets the lease go with proves it: a
    /// malformed one is refused as the message is read, as a lease's is.
    #[test]
    fn a_lease_move_names_well_formed_nonces_only() {
        let instance = HostInstance::try_from("a".repeat(64)).unwrap();
        let adopt = |command_nonce: String| Message::AdoptLease {
            instance: instance.clone(),
            command_nonce,
        };
        let consent = |command_nonce: String| Message::LeaseMoveConsented {
            instance: instance.clone(),
            command_nonce,
            job: 0x1a4,
            in_job: true,
        };
        assert!(matches!(
            framed(adopt("c".repeat(64))).1,
            Ok(Message::AdoptLease { command_nonce, .. }) if command_nonce == "c".repeat(64)
        ));
        assert!(matches!(
            framed(consent("c".repeat(64))).1,
            Ok(Message::LeaseMoveConsented {
                job: 0x1a4,
                in_job: true,
                ..
            })
        ));
        for malformed in ["C".repeat(64), "c".repeat(63), String::new()] {
            assert!(framed(adopt(malformed.clone())).1.is_err(), "{malformed}");
            assert!(framed(consent(malformed.clone())).1.is_err(), "{malformed}");
        }
    }

    #[test]
    fn startup_reports_validate_nested_host_observations() {
        let mut bytes = Vec::new();
        write(
            &mut bytes,
            Message::StartupResult {
                nonce: "a".repeat(64),
                report: StartupReport {
                    registration: StartupRegistration::Enabled,
                    hosting: StartupHosting::Live {
                        instance: "b".repeat(64).parse().unwrap(),
                        lifetime: HostLifetime::Native {},
                        snapshot: Box::new(HostSnapshot {
                            listener: "pretend_ready".into(),
                            ..HostSnapshot::default()
                        }),
                    },
                    recovery: None,
                },
            },
        )
        .unwrap();
        assert!(read(&mut Cursor::new(bytes)).is_err());
    }

    #[test]
    fn nonces_require_exact_lowercase_hex() {
        assert!(valid_nonce(&"ab12".repeat(16)));
        for value in [
            "a".repeat(63),
            "A".repeat(64),
            "g".repeat(64),
            "a".repeat(65),
        ] {
            assert!(!valid_nonce(&value));
        }
    }

    #[test]
    fn host_instance_validates_construction_and_deserialization() {
        let value = "a".repeat(64);
        let instance: HostInstance = value.parse().unwrap();
        assert_eq!(instance.as_str(), value);
        assert_eq!(instance.to_string(), value);
        assert_eq!(serde_json::to_value(&instance).unwrap(), value);
        assert_eq!(
            serde_json::from_value::<HostInstance>(serde_json::json!(value)).unwrap(),
            instance
        );
        for value in [
            "".to_owned(),
            "a".repeat(63),
            "a".repeat(65),
            "A".repeat(64),
            "g".repeat(64),
        ] {
            assert!(value.parse::<HostInstance>().is_err());
            assert!(serde_json::from_value::<HostInstance>(serde_json::json!(value)).is_err());
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn buffered_reply_survives_peer_close_then_reports_eof() {
        use std::{
            os::unix::net::UnixStream,
            time::{Duration, Instant},
        };
        let (mut reader, mut writer) = UnixStream::pair().unwrap();
        socket_timeout(&reader, Duration::from_secs(1)).unwrap();
        write(
            &mut writer,
            Message::HostState {
                instance: "b".repeat(64),
                snapshot: HostSnapshot::default(),
            },
        )
        .unwrap();
        drop(writer);
        assert!(matches!(
            read_socket(&mut reader, Duration::from_secs(1)).unwrap(),
            Message::HostState { .. }
        ));
        let started = Instant::now();
        assert_eq!(
            read_socket(&mut reader, Duration::from_secs(1))
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );
        assert!(started.elapsed() < Duration::from_millis(100));
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn configuring_a_socket_restores_blocking_framed_io() {
        use std::{
            os::{fd::AsRawFd, unix::net::UnixStream},
            time::Duration,
        };
        let (stream, _peer) = UnixStream::pair().unwrap();
        stream.set_nonblocking(true).unwrap();
        socket_timeout(&stream, Duration::from_secs(1)).unwrap();
        let flags = unsafe { libc::fcntl(stream.as_raw_fd(), libc::F_GETFL) };
        assert!(flags >= 0);
        assert_eq!(flags & libc::O_NONBLOCK, 0);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn same_user_pair_and_partial_frame_deadline() {
        use std::{
            os::unix::net::UnixStream,
            time::{Duration, Instant},
        };
        let (mut reader, mut writer) = UnixStream::pair().unwrap();
        same_user(&reader).unwrap();
        writer.write_all(&100u32.to_be_bytes()).unwrap();
        let started = Instant::now();
        let error = read_socket(&mut reader, Duration::from_millis(30)).unwrap_err();
        assert!(matches!(
            error.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        ));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn same_user_rejects_a_non_socket_without_consuming_it() {
        use std::{fs::File, io::Read};

        let mut file = File::open("/dev/null").unwrap();
        assert!(same_user(&file).is_err());
        assert_eq!(file.read(&mut [0]).unwrap(), 0);
    }
}
