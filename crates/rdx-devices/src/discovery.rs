use crate::tracked_devices::Tracked;
use rdx_session::{
    Error as SessionError, HostIdentity, HostObservation, HostStatus, LocalTailscale, NoAnswer,
    NodeId, Peers, PublicAddress, PublicTarget,
};
use serde::{Deserialize, Serialize};
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
use std::time::Instant;
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

mod once;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod online;
mod path;
mod seen;
#[cfg(feature = "test-support")]
pub mod test_support {
    pub use super::seen::{mark, read_in, record_in};
}
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub mod tailnet;
pub use once::read_once;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub use online::{tailnet_update, TailnetUpdate};
pub use path::{ListedPath, ListedRoute};

const MAX_BYTES: usize = 2 * 1024 * 1024;
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the status checks of a list may take together. A list asks up to
/// `PROBE_CONCURRENCY` machines at once, so one of up to that many machines lasts as long
/// as its slowest check, at most `PROBE_TIMEOUT`, and this leaves four rounds of checks for
/// a tailnet with more machines than that.
const PROBE_BUDGET: Duration = Duration::from_secs(20);
/// How many status checks of a list run at once. A check mostly waits: for a connection, a
/// host's answer and a run of the local `tailscale` or two. A machine that runs no RDX host
/// can take the whole of its check to fail (on Windows a refused connection is reported only
/// after about two seconds of trying again), so checks that wait in line behind others make
/// the list as slow as the sum of its rounds.
const PROBE_CONCURRENCY: usize = 16;
/// How long a pass of `rdx join --listen` and of the interface's listening asks before it
/// starts again, and how many machines it asks at once. It goes round the machines a few at
/// a time and comes back, so it keeps the limits a list had.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
const LISTEN_BUDGET: Duration = Duration::from_secs(8);
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
const LISTEN_CONCURRENCY: usize = 4;

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Availability {
    Available,
    Unavailable,
    Unknown,
    NotImplemented,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Available,
    InUse,
    NeedsPermission,
    Offline,
    RdxNotResponding,
    /// The host answered that it does not let this device in. The list says "Not authorized"
    /// for it, and a report's value follows those words rather than the variant's name.
    #[serde(rename = "not_authorized")]
    NotAllowed,
    Unknown,
}

impl Status {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Available => rdx_words::AVAILABLE.full,
            Self::InUse => rdx_words::IN_USE.full,
            Self::NeedsPermission => rdx_words::NEEDS_PERMISSION.full,
            Self::Offline => rdx_words::OFFLINE.full,
            Self::RdxNotResponding => rdx_words::NOT_RESPONDING.full,
            Self::NotAllowed => rdx_words::NOT_AUTHORIZED.full,
            Self::Unknown => rdx_words::UNKNOWN.full,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OnlineEvidence {
    Online,
    Offline,
    Unknown,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Tailscale,
    PairedLan,
}

/// What checking a saved LAN pairing found. Only an authenticated answer names the hosting
/// instance a managed join must expect; the others say why there is nothing to join.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LanCheck {
    Reachable {
        handle: [u8; 16],
        route: SocketAddr,
        instance: rdx_session::HostInstance,
    },
    Unreachable,
    Pending,
    Unavailable,
}

#[derive(Debug, Serialize)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub join_target: Option<String>,
    pub addresses: Vec<String>,
    pub source: Source,
    pub status: Status,
    /// For a Tailscale device, when Tailscale last saw it while it is not connected now; for a
    /// remembered entry (built in `merge_devices`), the time RDX saved. The JSON gives null
    /// where Tailscale gives no time (its zero time, for a device connected now) or none is
    /// known.
    #[serde(serialize_with = "without_zero_time")]
    pub last_seen: Option<String>,
    pub status_observed_at: Option<u64>,
    #[serde(serialize_with = "public_host_status")]
    pub host_status: Option<HostStatus>,
    #[serde(skip)]
    pub observed_host: Option<HostIdentity>,
    /// The socket that answered the status check, which a managed join must reuse.
    #[serde(skip)]
    pub observed_address: Option<SocketAddr>,
    /// What the viewer owner's saved-pairing check found, for a paired LAN computer read from it.
    /// Only the terminal interface reads it.
    #[serde(skip)]
    pub lan_check: Option<LanCheck>,
    #[serde(skip)]
    online: OnlineEvidence,
    /// How this computer reaches the device over Tailscale, as the status that listed it
    /// showed at that moment. Absent for a LAN row and where the route is not known.
    #[serde(rename = "tailscale_path", skip_serializing_if = "Option::is_none")]
    pub path: Option<ListedPath>,
    /// The machine answered a status check as an RDX host on an earlier day, by the file of
    /// hosts seen (`seen`). It is a note for the person: the machine is checked like any other.
    /// The JSON list keeps to what the checks of this run found.
    #[serde(skip)]
    pub was_rdx_host: bool,
}

/// What a list says of a Tailscale machine that answered as an RDX host before and has not
/// answered now.
pub use rdx_words::WAS_RDX_HOST;

/// What Tailscale reports as `LastSeen` for a device that is connected now: the zero time.
const CONNECTED_NOW: &str = "0001-01-01T00:00:00";

fn without_zero_time<S: serde::Serializer>(
    last_seen: &Option<String>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match last_seen {
        Some(seen) if !seen.starts_with(CONNECTED_NOW) => serializer.serialize_str(seen),
        _ => serializer.serialize_none(),
    }
}

impl Device {
    /// The note for a machine that answered as an RDX host before and has not answered the
    /// check of this list: offline, not yet checked, or not answering. None for a machine
    /// that answered it, whose status says what it is now.
    pub fn seen_line(&self) -> Option<&'static str> {
        (self.was_rdx_host && self.status_observed_at.is_none()).then_some(WAS_RDX_HOST)
    }

    /// A device that answered, or that is known to host RDX: it answered on an earlier day, or
    /// it is a saved LAN pairing. Everything else on the tailnet is only listed. An answer that
    /// maps to Unknown (a failed desktop operation, a listener that is not listening, occupancy
    /// that is draining) is still an answer, and it is the observation time that says so.
    pub fn is_rdx_computer(&self) -> bool {
        let has_answered = self.status_observed_at.is_some()
            || matches!(
                self.status,
                Status::Available | Status::InUse | Status::NeedsPermission | Status::NotAllowed
            );
        has_answered || self.was_rdx_host || matches!(self.source, Source::PairedLan)
    }

    /// When the device was last seen, as the text list and the interface say it. A device that
    /// Tailscale shows as connected now has no last time, only the zero time, so it is said to
    /// be online; the zero time of a device that is not known to be online says nothing. The
    /// JSON list gives null for the zero time.
    pub fn last_seen_shown(&self) -> Option<&str> {
        match self.last_seen.as_deref() {
            Some(seen) if seen.starts_with(CONNECTED_NOW) => {
                (self.online == OnlineEvidence::Online).then_some("Online")
            }
            seen => seen,
        }
    }
}

#[derive(Serialize)]
pub struct PublicHostStatus<'a> {
    listener: &'a str,
    screen_capture: &'a str,
    accessibility: &'a str,
    desktop: &'a str,
    occupancy: &'a str,
}

impl<'a> From<&'a HostStatus> for PublicHostStatus<'a> {
    fn from(status: &'a HostStatus) -> Self {
        Self {
            listener: &status.listener,
            screen_capture: &status.screen_capture,
            accessibility: &status.accessibility,
            desktop: &status.desktop,
            occupancy: &status.occupancy,
        }
    }
}

fn public_host_status<S: serde::Serializer>(
    status: &Option<HostStatus>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    status
        .as_ref()
        .map(PublicHostStatus::from)
        .serialize(serializer)
}

#[derive(Debug, Serialize)]
pub struct DeviceListReport {
    pub schema_version: u8,
    pub devices: Vec<Device>,
    pub warnings: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct History {
    schema_version: u8,
    devices: Vec<SavedDevice>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedDevice {
    host_id: String,
    name: String,
    addresses: Vec<String>,
    #[serde(default)]
    last_seen: Option<String>,
    #[serde(default)]
    tailscale_node_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct TailStatus {
    backend_state: String,
    #[serde(rename = "Self")]
    local: Option<Peer>,
    peer: Option<BTreeMap<String, Peer>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Peer {
    #[serde(rename = "ID")]
    id: String,
    #[serde(rename = "UserID")]
    user_id: u64,
    #[serde(default)]
    host_name: String,
    #[serde(default, rename = "DNSName")]
    dns_name: String,
    #[serde(default, rename = "TailscaleIPs")]
    addresses: Option<Vec<String>>,
    tags: Option<Vec<String>>,
    online: Option<bool>,
    last_seen: Option<String>,
    machine_authorized: Option<bool>,
    #[serde(default)]
    expired: bool,
    #[serde(default)]
    sharer: u64,
}

pub fn safe_text(value: &str) -> String {
    safe_chars(value, 256)
}

/// Characters a whole line of RDX's own output keeps where it is shown again.
const MAX_LINE_CHARS: usize = 1024;

/// `safe_text` for a whole line of RDX's own output, as the interface shows it and as a
/// command repeats a host's line: such a line can be longer than the names and reasons
/// `safe_text` bounds (the Windows firewall step's request line can be close to 300
/// characters), so only its length bound is larger.
pub fn safe_line(value: &str) -> String {
    safe_chars(value, MAX_LINE_CHARS)
}

/// Leaves out what a terminal would act on or what would reorder or hide the text around it:
/// the control characters and the marks and fillers that draw nothing, the set a computer's
/// name may never hold (`rdx_session::peer_name::is_hidden`). Only shown text is cleaned
/// here, so a joiner between two drawn characters stays: it is part of an emoji made of
/// several, or of a word in a script that joins its letters.
fn safe_chars(value: &str, limit: usize) -> String {
    let is_drawn = |c: Option<char>| {
        c.is_some_and(|c| !rdx_session::peer_name::is_hidden(c) && !c.is_whitespace())
    };
    let mut chars = value.chars().peekable();
    let mut previous = None;
    let mut kept = String::new();
    let mut count = 0;
    while let Some(c) = chars.next() {
        if count == limit {
            break;
        }
        let is_joining = matches!(c, '\u{200c}' | '\u{200d}')
            && is_drawn(previous)
            && is_drawn(chars.peek().copied());
        if is_joining || !rdx_session::peer_name::is_hidden(c) {
            kept.push(c);
            count += 1;
        }
        previous = Some(c);
    }
    kept
}

/// What every `Device::id` of a Tailscale machine starts with; the node id follows.
const TAILSCALE_PREFIX: &str = "tailscale:";

pub(crate) fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'.'))
}

use rdx_words::NO_PROGRAM;
use rdx_words::REFUSED_ENDPOINT;
use rdx_words::REFUSED_PROGRAM;

/// Which of the three `warning` tells of, where it is what a list says of a computer on
/// which RDX asks no Tailscale. The interface cuts a warning to one row, so it says this in
/// a row of its own words and leaves the warning out, and has to know it for that.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub fn unasked_state(warning: &str) -> Option<TailscaleState> {
    if warning == NO_PROGRAM {
        return Some(TailscaleState::NotFound);
    }
    if warning.starts_with(REFUSED_ENDPOINT) {
        return Some(TailscaleState::EndpointRefused);
    }
    let is_refused = warning.starts_with(REFUSED_PROGRAM);
    is_refused.then_some(TailscaleState::Refused)
}

/// Why RDX asks no Tailscale on this computer: the one lookup of a host, of every command
/// and of the interface (`rdx_session::find_local_tailscale`) gave nothing to ask.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoProgram {
    /// None is installed where RDX looks for one.
    NotFound,
    /// One is installed there and is not asked, because another account could replace it.
    /// With the line a host says of it: a person told only that none was found would go
    /// looking for a missing install. The line's words are fixed and its path is one of the
    /// lookup's own, but a folder on that path can be named by whoever may write there,
    /// which is why the program is refused, so the line is cleaned like any text that this
    /// computer did not word itself.
    Refused(String),
    /// The local Tailscale's own endpoint is there and failed the lookup's check, so no
    /// program was looked for. With the lookup's line, which says what is wrong with the
    /// endpoint in fixed words and names no path.
    Endpoint(String),
}

impl NoProgram {
    /// What is said of it, in the same words wherever it is said: one line where no program
    /// was found, and two where a program or the endpoint is refused, the second the host's
    /// own. A refused endpoint is never said to be a program that was found.
    pub fn lines(&self) -> Vec<&str> {
        match self {
            Self::NotFound => vec![NO_PROGRAM],
            Self::Refused(line) => vec![REFUSED_PROGRAM, line],
            Self::Endpoint(line) => vec![REFUSED_ENDPOINT, line],
        }
    }

    /// What the lookup's "nothing to ask" is, for saying it.
    pub fn of(none: &rdx_session::NoLocalTailscale) -> Self {
        use rdx_session::NoLocalTailscale;
        match (none, none.refusal()) {
            (NoLocalTailscale::Endpoint(refused), _) => Self::Endpoint(refused.to_string()),
            (NoLocalTailscale::Program(_), Some(line)) => Self::Refused(safe_line(&line)),
            (NoLocalTailscale::Program(_), None) => Self::NotFound,
        }
    }
}

/// Why a read of the local Tailscale gave nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unread {
    /// RDX asks no program on this computer.
    NoProgram(NoProgram),
    /// The program was asked, and this is what went wrong.
    Failed(&'static str),
}

impl Unread {
    /// What is said of it, a line for each entry.
    pub fn lines(&self) -> Vec<&str> {
        match self {
            Self::NoProgram(none) => none.lines(),
            Self::Failed(reason) => vec![reason],
        }
    }
}

/// The lines as one text: the one warning of a list, and wherever one text is all that is
/// shown.
impl std::fmt::Display for Unread {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(&self.lines().join(" "))
    }
}

impl From<NoProgram> for Unread {
    fn from(none: NoProgram) -> Self {
        Self::NoProgram(none)
    }
}

impl From<&'static str> for Unread {
    fn from(reason: &'static str) -> Self {
        Self::Failed(reason)
    }
}

/// The status from the backend the caller selected through the one lookup.
pub fn read_status(
    tailscale: Result<Arc<dyn LocalTailscale>, NoProgram>,
) -> Result<Vec<u8>, Unread> {
    status(tailscale?.as_ref()).map_err(Unread::from)
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TailscaleState {
    Running,
    NotRunning,
    /// RDX found no program to ask. A report keeps the word it had for this before every
    /// read went through the one lookup, though a Tailscale may be installed elsewhere.
    #[serde(rename = "not_installed")]
    NotFound,
    /// RDX found a program where it looks for one and does not ask it.
    Refused,
    /// The local Tailscale's own endpoint is there and RDX does not use it.
    EndpointRefused,
    /// The daemon did not answer in time or returned data this CLI cannot read.
    Unknown,
}

pub fn tailscale_state_from(read: &Result<Vec<u8>, Unread>) -> TailscaleState {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Backend {
        backend_state: String,
    }
    match read {
        Err(Unread::NoProgram(NoProgram::NotFound)) => TailscaleState::NotFound,
        Err(Unread::NoProgram(NoProgram::Refused(_))) => TailscaleState::Refused,
        Err(Unread::NoProgram(NoProgram::Endpoint(_))) => TailscaleState::EndpointRefused,
        Err(Unread::Failed(STATUS_UNAVAILABLE)) => TailscaleState::NotRunning,
        Err(Unread::Failed(_)) => TailscaleState::Unknown,
        Ok(bytes) => match serde_json::from_slice::<Backend>(bytes) {
            Ok(backend) if backend.backend_state == "Running" => TailscaleState::Running,
            Ok(_) => TailscaleState::NotRunning,
            Err(_) => TailscaleState::Unknown,
        },
    }
}

/// What one read of the local daemon says of this computer.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
#[derive(Debug, PartialEq, Eq)]
pub struct TailscaleLocal {
    pub state: TailscaleState,
    /// The name Tailscale gives this computer, cleaned for display. None unless it is running.
    pub name: Option<String>,
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub fn tailscale_local_from(read: &Result<Vec<u8>, Unread>) -> TailscaleLocal {
    let state = tailscale_state_from(read);
    let name = read.as_ref().ok().and_then(|bytes| local_name(bytes));
    let name = name.filter(|_| state == TailscaleState::Running);
    TailscaleLocal { state, name }
}

/// This computer's name by the rule the other machines are named by: the host name, or the
/// first label of the DNS name where there is none.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn local_name(bytes: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    struct Status {
        #[serde(rename = "Self")]
        local: Named,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Named {
        #[serde(default)]
        host_name: String,
        #[serde(default, rename = "DNSName")]
        dns_name: String,
    }
    let local = serde_json::from_slice::<Status>(bytes).ok()?.local;
    let label = local.dns_name.split('.').next().unwrap_or_default();
    let name = if local.host_name.trim().is_empty() {
        safe_text(label)
    } else {
        safe_text(&local.host_name)
    };
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

/// One read of the local Tailscale's status with the other devices in it, as `tailscale`
/// answers. The question has its own deadline and its own limit on what an answer may hold.
fn status(tailscale: &dyn LocalTailscale) -> Result<Vec<u8>, &'static str> {
    let asked = wait_for(tailscale.status(Peers::Included));
    match asked.ok_or("The Tailscale status check could not be started.")? {
        Ok(answer) => Ok(answer.into_bytes()),
        Err(NoAnswer::DaemonUnavailable) => Err(STATUS_UNAVAILABLE),
        Err(NoAnswer::IdentityTimeout) => Err("Tailscale status timed out."),
        Err(NoAnswer::LimitExceeded) => Err("Tailscale status exceeded the output limit."),
    }
}

/// Waits here for `question`, on a thread and a runtime of its own. The lists are read from
/// inside a runtime as well as from none, and a runtime does not wait for another one on
/// its own thread. None where the asking could not start.
fn wait_for<T: Send>(question: impl Future<Output = T> + Send) -> Option<T> {
    let ask = || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()?;
        let answer = runtime.block_on(question);
        // Timed-out `spawn_blocking` OS/CLI calls must not hang `Runtime::drop`.
        runtime.shutdown_background();
        Some(answer)
    };
    // A scope hands a panic of its thread on to this one, so none is taken for no answer.
    thread::scope(|scope| scope.spawn(ask).join())
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// The local Tailscale gave no answer that is one: the daemon cannot be reached.
const STATUS_UNAVAILABLE: &str = "Tailscale status is unavailable.";

/// Said under a list that holds remembered LAN entries. The interface leaves it out while its
/// list shows none of them, so it needs the exact text.
pub const REMEMBERED_WARNING: &str =
    "Remembered LAN entries are unverified history; they do not authorize status checks or joining.";

/// This computer's own node, when the status shows one whose owner the others can be held to.
fn owner_node(local: Option<Peer>) -> Result<Peer, &'static str> {
    let is_owned = |node: &Peer| {
        node.user_id != 0 && valid_id(&node.id) && node.tags.as_ref().is_none_or(|t| t.is_empty())
    };
    local
        .filter(is_owned)
        .ok_or("Tailscale owner identity is unavailable.")
}

/// Whether `peer` is another device of the owner of `local` that may connect as one: not
/// tagged, shared, expired or left unapproved.
fn is_owners_other(peer: &Peer, local: &Peer) -> bool {
    valid_id(&peer.id)
        && peer.id != local.id
        && peer.user_id == local.user_id
        && peer.tags.as_ref().is_none_or(|t| t.is_empty())
        && peer.machine_authorized != Some(false)
        && !peer.expired
        && peer.sharer == 0
}

/// How this computer reaches each of the owner's other devices, as the status shows it: the
/// devices the list would show, and no others. Nothing says which device a path is of.
/// Empty where the status cannot be read or does not show a running Tailscale.
pub fn owners_paths(bytes: &[u8]) -> Vec<rdx_session::PeerPath> {
    let Ok(status) = serde_json::from_slice::<TailStatus>(bytes) else {
        return Vec::new();
    };
    let owner = owner_node(status.local);
    let Some(local) = owner.ok().filter(|_| status.backend_state == "Running") else {
        return Vec::new();
    };
    let paths = rdx_session::peer_paths(bytes);
    let peers = status.peer.unwrap_or_default().into_values();
    let owned = peers.filter(|peer| is_owners_other(peer, &local));
    let nodes = owned.filter_map(|peer| NodeId::try_from(peer.id).ok());
    nodes.filter_map(|node| paths.get(&node).cloned()).collect()
}

/// What a machine is listed as: its host name, or its DNS name where it has none.
fn listed_name(peer: &Peer) -> String {
    if !peer.host_name.is_empty() {
        return safe_text(&peer.host_name);
    }
    let dns = peer.dns_name.trim_end_matches('.');
    let is_name = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.');
    if dns.len() <= 253 && dns.bytes().all(is_name) {
        dns.to_string()
    } else {
        String::new()
    }
}

fn parse_peers(bytes: &[u8]) -> Result<Vec<Device>, Unread> {
    let status: TailStatus =
        serde_json::from_slice(bytes).map_err(|_| "Tailscale returned invalid status data.")?;
    if status.backend_state != "Running" {
        return Err("Tailscale is not running; device status is unknown.".into());
    }
    let local = owner_node(status.local)?;
    let peers = status.peer.unwrap_or_default();
    // The routes come from the status already in hand: listing them costs no run of its own.
    let paths = rdx_session::peer_paths(bytes);
    let mut claims = BTreeMap::<String, String>::new();
    let mut conflicted = BTreeSet::new();
    for peer in std::iter::once(&local).chain(peers.values()) {
        let mut keys = vec![format!("node:{}", peer.id)];
        if !peer.dns_name.is_empty() {
            keys.push(format!(
                "dns:{}",
                peer.dns_name.trim_end_matches('.').to_ascii_lowercase()
            ));
        }
        keys.extend(
            peer.addresses
                .iter()
                .flatten()
                .filter_map(|address| address.parse::<IpAddr>().ok())
                .map(|ip| format!("ip:{ip}")),
        );
        for key in keys {
            if let Some(previous) = claims.insert(key.clone(), peer.id.clone()) {
                if previous != peer.id || key.starts_with("node:") {
                    conflicted.insert(previous);
                    conflicted.insert(peer.id.clone());
                }
            }
        }
    }
    let mut devices = BTreeMap::new();
    for peer in peers.into_values() {
        if !is_owners_other(&peer, &local) {
            continue;
        }
        let name = listed_name(&peer);
        let addresses = peer
            .addresses
            .unwrap_or_default()
            .into_iter()
            .filter(|a| a.parse::<std::net::IpAddr>().is_ok())
            .collect::<Vec<_>>();
        let target = (!conflicted.contains(&peer.id))
            .then(|| {
                public_endpoints(&addresses)
                    .first()
                    .map(|address| address.socket_addr().ip().to_string())
            })
            .flatten();
        let path = NodeId::try_from(peer.id.clone())
            .ok()
            .and_then(|node| paths.get(&node))
            .and_then(ListedPath::of);
        let id = format!("{TAILSCALE_PREFIX}{}", safe_text(&peer.id));
        devices.entry(id.clone()).or_insert(Device {
            id,
            name,
            join_target: target,
            addresses,
            source: Source::Tailscale,
            status: if peer.online == Some(false) {
                Status::Offline
            } else {
                Status::Unknown
            },
            last_seen: peer.last_seen.map(|s| safe_text(&s)),
            status_observed_at: None,
            host_status: None,
            observed_host: None,
            observed_address: None,
            lan_check: None,
            online: match peer.online {
                Some(true) => OnlineEvidence::Online,
                Some(false) => OnlineEvidence::Offline,
                None => OnlineEvidence::Unknown,
            },
            path,
            was_rdx_host: false,
        });
    }
    Ok(devices.into_values().collect())
}

pub fn read_history(directory: &std::path::Path) -> Result<LoadedHistory, &'static str> {
    let bytes = match crate::state_file::read_plain(&directory.join("devices.json"), MAX_BYTES) {
        Ok(None) => return Ok(LoadedHistory(Vec::new())),
        Ok(Some(bytes)) => bytes,
        Err(error)
            if error
                .get_ref()
                .is_some_and(|inner| inner.is::<crate::state_file::TooLarge>()) =>
        {
            return Err("Device history exceeds the size limit.");
        }
        Err(_) => return Err("Device history could not be read."),
    };
    parse_history(&bytes).map(LoadedHistory)
}

fn parse_history(bytes: &[u8]) -> Result<Vec<SavedDevice>, &'static str> {
    let history: History =
        serde_json::from_slice(bytes).map_err(|_| "Device history is invalid.")?;
    if history.schema_version != 1 {
        return Err("Device history has an unsupported schema or invalid device.");
    }
    if history.devices.iter().any(|d| {
        !valid_id(&d.host_id)
            || d.name.trim().is_empty()
            || d.addresses
                .iter()
                .any(|a| a.parse::<std::net::IpAddr>().is_err())
            || d.tailscale_node_id.as_ref().is_some_and(|id| !valid_id(id))
    }) {
        return Err("Device history has an unsupported schema or invalid device.");
    }
    Ok(history.devices)
}

/// What [`read_history`] read. The default is no history: a front that keeps none lists none.
#[derive(Default)]
pub struct LoadedHistory(Vec<SavedDevice>);

/// This owner's other Tailscale machines as the program RDX asks lists them now.
fn collect_peers(
    tailscale: Result<Arc<dyn LocalTailscale>, NoProgram>,
) -> Result<Vec<Device>, Unread> {
    parse_peers(&read_status(tailscale)?)
}

/// This owner's other Tailscale machines in `status`, as a list shows them before any status
/// check: the rows a list makes of the same status.
pub fn tailscale_rows(status: &[u8]) -> Result<Vec<Device>, Unread> {
    parse_peers(status)
}

/// The stable Tailscale node id in the id of a Tailscale machine's row; None for another row.
pub fn tailscale_node(device_id: &str) -> Option<&str> {
    device_id.strip_prefix(TAILSCALE_PREFIX)
}

/// What a Tailscale machine with this id and these addresses is asked at: its node, and those
/// of its addresses that Tailscale gives out, on RDX's port. None for another row, or a machine
/// with no such address.
pub fn tailscale_target(device_id: &str, addresses: &[String]) -> Option<PublicTarget> {
    let node = tailscale_node(device_id)?.to_owned();
    PublicTarget::selected(public_endpoints(addresses), node).ok()
}

fn node_of(device: &Device) -> Option<&str> {
    tailscale_node(&device.id)
}

/// A tracked machine the running tailnet does not list: it left the tailnet, or was removed
/// from it. It is shown under its saved name so that it can be seen and untracked, and never
/// probed: there is no address to ask.
fn missing_machine(node: &str, name: &str) -> Device {
    Device {
        id: format!("{TAILSCALE_PREFIX}{node}"),
        name: safe_text(name),
        join_target: None,
        addresses: Vec::new(),
        source: Source::Tailscale,
        status: Status::Offline,
        last_seen: None,
        status_observed_at: None,
        host_status: None,
        observed_host: None,
        observed_address: None,
        lan_check: None,
        online: OnlineEvidence::Offline,
        path: None,
        was_rdx_host: false,
    }
}

/// The Tailscale machines a pass looks at. With nothing tracked that is every machine, as
/// before tracking existed. Otherwise only the tracked ones stay, so no status query reaches
/// any other machine, and a tracked machine the tailnet does not list is added as offline.
fn tracked_peers(peers: Vec<Device>, tracked: &Tracked) -> Vec<Device> {
    if tracked.is_empty() {
        return peers;
    }
    let is_tracked = |device: &Device| node_of(device).is_some_and(|node| tracked.contains(node));
    let mut kept: Vec<Device> = peers.into_iter().filter(is_tracked).collect();
    let missing: Vec<Device> = tracked
        .iter()
        .filter(|(node, _)| !kept.iter().any(|device| node_of(device) == Some(*node)))
        .map(|(node, name)| missing_machine(node, name))
        .collect();
    kept.extend(missing);
    kept
}

/// One of this owner's Tailscale machines as the local daemon lists it. No RDX status query
/// is made for it.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Machine {
    /// The stable Tailscale node id.
    pub node: String,
    pub name: String,
    /// What Tailscale says; None when it does not say.
    pub is_online: Option<bool>,
}

/// This owner's other Tailscale machines, from one read of the local daemon's status.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub fn tailscale_machines(
    tailscale: Result<Arc<dyn LocalTailscale>, NoProgram>,
) -> Result<Vec<Machine>, Unread> {
    let peers = collect_peers(tailscale)?;
    Ok(peers.iter().filter_map(machine).collect())
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn machine(device: &Device) -> Option<Machine> {
    Some(Machine {
        node: node_of(device)?.to_owned(),
        name: device.name.clone(),
        is_online: match device.online {
            OnlineEvidence::Online => Some(true),
            OnlineEvidence::Offline => Some(false),
            OnlineEvidence::Unknown => None,
        },
    })
}

/// Lists and probes Tailscale devices and remembered history using the supplied backend.
pub fn list<F, Fut>(
    tracked: &Tracked,
    unasked: &[String],
    tailscale: Result<Arc<dyn LocalTailscale>, NoProgram>,
    own: &[IpAddr],
    seen_directory: Option<&std::path::Path>,
    history: LoadedHistory,
    probe: F,
) -> Result<DeviceListReport, &'static str>
where
    F: Fn(PublicTarget, String) -> Fut,
    Fut: Future<Output = Result<HostObservation, SessionError>> + Send + 'static,
{
    let mut pass = pass(tracked, unasked, tailscale, own, seen_directory, history);
    pass.check(probe, |_, _| {}, std::future::pending());
    Ok(pass.finish())
}

/// A list on its way: its rows as they are known before any machine is checked, and then
/// as each check answers. A list that shows its rows while it checks them goes through
/// this; [`list`] is the same without anyone watching.
pub struct Pass<'a> {
    report: DeviceListReport,
    seen_directory: Option<&'a std::path::Path>,
}

/// The rows of a list before any machine is checked, from the remembered entries and one read
/// of the local Tailscale. Each row that [`is_checked`] is asked in [`Pass::check`].
pub fn pass<'a>(
    tracked: &Tracked,
    unasked: &[String],
    tailscale: Result<Arc<dyn LocalTailscale>, NoProgram>,
    own: &[IpAddr],
    seen_directory: Option<&'a std::path::Path>,
    history: LoadedHistory,
) -> Pass<'a> {
    let LoadedHistory(history) = history;
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    let history = remembered_elsewhere(history, own);
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    let _ = own;
    let peers = collect_peers(tailscale).map(|peers| tracked_peers(peers, tracked));
    let mut report = merge_devices(history, peers);
    seen::mark(&mut report.devices, &seen::installed(seen_directory));
    hold_refused(&mut report.devices, unasked);
    Pass {
        report,
        seen_directory,
    }
}

/// Whether a list asks this row's machine for its status.
pub fn is_checked(device: &Device) -> bool {
    probe_target(device).is_some()
}

impl Pass<'_> {
    /// The rows as they are now, in the order the list keeps them while it checks: an index
    /// given to `answered` in [`Pass::check`] is a place in this.
    pub fn devices(&self) -> &[Device] {
        &self.report.devices
    }

    /// Asks every row that [`is_checked`], within the limits of a list, and gives each row to
    /// `answered` as its check ends, whatever it found. When `stop` is ready the checks still
    /// waiting are dropped and their rows stay as they were.
    pub fn check<F, Fut>(
        &mut self,
        probe: F,
        answered: impl FnMut(usize, &Device),
        stop: impl Future<Output = ()>,
    ) where
        F: Fn(PublicTarget, String) -> Fut,
        Fut: Future<Output = Result<HostObservation, SessionError>> + Send + 'static,
    {
        let report = &mut self.report;
        if !report.devices.iter().any(is_checked) {
            return;
        }
        match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => {
                runtime.block_on(check_devices(
                    report,
                    probe,
                    answered,
                    stop,
                    PROBE_TIMEOUT,
                    PROBE_BUDGET,
                ));
                // Timed-out `spawn_blocking` OS/CLI calls must not hang `Runtime::drop`.
                runtime.shutdown_background();
            }
            Err(_) => report
                .warnings
                .push("RDX status checks could not be started.".into()),
        }
    }

    /// The list, with the hosts that answered noted in the file of hosts seen.
    pub fn finish(self) -> DeviceListReport {
        seen::record_answers(&self.report.devices, self.seen_directory);
        self.report
    }
}

/// The remembered entries that may be another computer. One whose every address is among
/// `own` leads only to this computer.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn remembered_elsewhere(mut history: Vec<SavedDevice>, own: &[IpAddr]) -> Vec<SavedDevice> {
    let is_here = |saved: &SavedDevice| {
        let is_own = |address: &String| address.parse().is_ok_and(|ip| own.contains(&ip));
        !saved.addresses.is_empty() && saved.addresses.iter().all(is_own)
    };
    history.retain(|saved| !is_here(saved));
    history
}

pub struct SavedLan {
    pub devices: Vec<SavedLanDevice>,
    pub partial: bool,
}

pub struct SavedLanDevice {
    pub handle: [u8; 16],
    pub route: Result<SocketAddr, ()>,
    pub state: SavedDeviceState,
}

pub enum SavedDeviceState {
    Authenticated {
        instance: rdx_session::HostInstance,
        snapshot: HostStatus,
    },
    Unreachable {},
    Pending {},
    Unavailable {},
}

/// Whether a saved host is this computer's own. A host this computer has saved can be its
/// own: nothing to join, so no list has a row for it. It stays among the saved pairings,
/// which `rdx devices` lists and forgets.
///
/// Where a saved host answers says the most. `answered_at` is the address it was just
/// authenticated at, if it was. One that answered at one of `own_addresses` runs on this
/// computer, whichever key it has: this account's host, another account's or the other
/// channel's. Nothing but this computer answers there.
///
/// A host that is not shown to be anywhere has its key to go by. `has_own_key` says that
/// it has this store's own key, which this computer's own host presents, and such a host
/// is left out: also one saved at an address this computer no longer has, where nothing
/// answers. A second computer that was given a copy of the store presents that key too.
/// It is kept once it is shown to be elsewhere, which is when it was authenticated at an
/// address that is none of this computer's, and that takes this computer's addresses to
/// have been read.
///
/// The address a host was saved at decides nothing by itself. It is a hint from the last
/// join: another computer saved at an address that has since become this computer's stays
/// listed, as one that does not answer there.
pub fn is_this_computers_own(
    answered_at: Option<IpAddr>,
    has_own_key: bool,
    own_addresses: &[IpAddr],
) -> bool {
    match answered_at {
        Some(address) if own_addresses.contains(&address) => true,
        Some(_) if !own_addresses.is_empty() => false,
        _ => has_own_key,
    }
}

/// The saved hosts that are other computers ([`is_this_computers_own`]). `own_keyed` holds
/// the handles of the saved hosts with this store's own key.
pub fn elsewhere(
    mut saved: SavedLan,
    own_keyed: &[[u8; 16]],
    own_addresses: &[IpAddr],
) -> SavedLan {
    let answered_at = |device: &SavedLanDevice| {
        let route = device.route.ok()?;
        matches!(device.state, SavedDeviceState::Authenticated { .. }).then_some(route.ip())
    };
    saved.devices.retain(|device| {
        let has_own_key = own_keyed.contains(&device.handle);
        !is_this_computers_own(answered_at(device), has_own_key, own_addresses)
    });
    saved
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub fn merge_owner_devices(report: &mut DeviceListReport, inventory: std::io::Result<SavedLan>) {
    let inventory = match inventory {
        Ok(inventory) => inventory,
        Err(error) => {
            report.warnings.push(if error.kind() == std::io::ErrorKind::WouldBlock {
                "Saved LAN pairings are in use by a running RDX viewer, so their status was not checked."
            } else {
                "Saved LAN pairings could not be checked."
            }
            .into());
            return;
        }
    };
    if inventory.partial {
        report
            .warnings
            .push("Saved LAN pairing checks returned incomplete results.".into());
    }
    let mut handles = BTreeSet::new();
    let mut unknown = 0;
    for saved in inventory.devices {
        if !handles.insert(saved.handle) {
            continue;
        }
        let listed = |route| lan_address(route).map(|address| (route, address));
        let Some((route, address)) = saved.route.ok().and_then(listed) else {
            unknown += 1;
            continue;
        };
        let handle: String = saved
            .handle
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let (status, host_status, lan_check) = match saved.state {
            SavedDeviceState::Authenticated { instance, snapshot } => {
                let check = LanCheck::Reachable {
                    handle: saved.handle,
                    route,
                    instance,
                };
                // An answer in words no host reports could not be read, and none of its text
                // is kept: a host's own strings reach a list only as the states it was read as.
                match classify(&snapshot) {
                    Some(status) => (status, Some(snapshot), check),
                    None => {
                        unknown += 1;
                        (Status::Unknown, None, check)
                    }
                }
            }
            SavedDeviceState::Unreachable {} => {
                unknown += 1;
                (Status::Unknown, None, LanCheck::Unreachable)
            }
            SavedDeviceState::Pending {} => {
                unknown += 1;
                (Status::Unknown, None, LanCheck::Pending)
            }
            SavedDeviceState::Unavailable {} => {
                unknown += 1;
                (Status::Unknown, None, LanCheck::Unavailable)
            }
        };
        report.devices.push(Device {
            id: format!("lan:{handle}"),
            name: address.clone(),
            join_target: Some(address.clone()),
            addresses: vec![address],
            source: Source::PairedLan,
            status,
            last_seen: None,
            status_observed_at: host_status.as_ref().and_then(|_| {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .ok()
                    .map(|duration| duration.as_secs())
            }),
            host_status,
            observed_host: None,
            observed_address: None,
            lan_check: Some(lan_check),
            online: OnlineEvidence::Unknown,
            path: None,
            was_rdx_host: false,
        });
    }
    if unknown > 0 {
        report.warnings.push(format!(
            "Authenticated RDX status could not be established for {unknown} saved LAN pairings."
        ));
    }
}

/// The address a saved LAN computer is listed by, which is also its name in the list: only a
/// private IPv4 address at RDX's port is one. A list gives no row to a saved computer without
/// one.
pub fn lan_address(route: SocketAddr) -> Option<String> {
    let is_private = matches!(route.ip(), IpAddr::V4(ip) if ip.is_private());
    (is_private && route.port() == rdx_session::PUBLIC_PORT).then(|| route.ip().to_string())
}

/// The list of the remembered entries and the Tailscale machines. Where Tailscale gave
/// none, the list says why under its rows, so that it is never read as a tailnet without
/// machines. It says it in one warning: the host's line about a refused program belongs to
/// the sentence before it, and each warning is printed, and read by a script, by itself.
fn merge_devices(
    history: Vec<SavedDevice>,
    peers: Result<Vec<Device>, Unread>,
) -> DeviceListReport {
    let mut report = DeviceListReport {
        schema_version: 2,
        devices: Vec::new(),
        warnings: Vec::new(),
    };
    match peers {
        Ok(devices) => report.devices = devices,
        Err(unread) => report.warnings.push(unread.to_string()),
    }
    for saved in history {
        let id = format!("paired:{}", safe_text(&saved.host_id));
        if report.devices.iter().any(|d| d.id == id) {
            continue;
        }
        report.devices.push(Device {
            id,
            name: safe_text(&saved.name),
            join_target: None,
            addresses: saved.addresses,
            source: Source::PairedLan,
            status: Status::Unknown,
            last_seen: saved.last_seen.map(|s| safe_text(&s)),
            status_observed_at: None,
            host_status: None,
            observed_host: None,
            observed_address: None,
            lan_check: None,
            online: OnlineEvidence::Unknown,
            path: None,
            was_rdx_host: false,
        });
    }
    sort_devices(&mut report.devices);
    if report
        .devices
        .iter()
        .any(|device| matches!(device.source, Source::PairedLan))
    {
        report.warnings.push(REMEMBERED_WARNING.into());
    }
    report
}

fn public_endpoints(addresses: &[String]) -> Vec<PublicAddress> {
    let mut endpoints: Vec<_> = addresses
        .iter()
        .filter_map(|address| address.parse::<IpAddr>().ok())
        .filter_map(|ip| PublicAddress::from_ip(ip).ok())
        .collect();
    endpoints.sort_by_key(|address| address.socket_addr());
    endpoints.dedup();
    endpoints
}

/// Whether `device` is one of the machines that are left unasked. `unasked` holds their
/// Tailscale node ids.
fn is_unasked(device: &Device, unasked: &[String]) -> bool {
    node_of(device).is_some_and(|node| unasked.iter().any(|held| held == node))
}

/// A host records every device it refuses, one that only asked for its status included. So
/// a host that refused this device a short while ago is not asked again by a pass nobody
/// asked for: it is listed as not allowed, which is what it last answered.
fn hold_refused(devices: &mut [Device], unasked: &[String]) {
    let held = devices
        .iter_mut()
        .filter(|device| probe_target(device).is_some() && is_unasked(device, unasked));
    held.for_each(|device| device.status = Status::NotAllowed);
}

fn probe_target(device: &Device) -> Option<(PublicTarget, String)> {
    // Only `hold_refused` lists a machine as not allowed before it is asked.
    let is_held = device.status == Status::NotAllowed;
    let is_offline = device.online == OnlineEvidence::Offline;
    if is_held || is_offline || !matches!(device.source, Source::Tailscale) {
        return None;
    }
    device.join_target.as_ref()?;
    let target = tailscale_target(&device.id, &device.addresses)?;
    Some((target, node_of(device)?.to_owned()))
}

pub fn sort_devices(devices: &mut [Device]) {
    devices.sort_by(|a, b| {
        (a.status != Status::Available)
            .cmp(&(b.status != Status::Available))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.id.cmp(&b.id))
    });
}

fn classify(snapshot: &HostStatus) -> Option<Status> {
    use rdx_session::host_words::{DESKTOP, LISTENER, OCCUPANCY, PERMISSION};
    let permission = |value: &String| PERMISSION.contains(&value.as_str());
    if !LISTENER.contains(&snapshot.listener.as_str())
        || !permission(&snapshot.screen_capture)
        || !permission(&snapshot.accessibility)
        || !DESKTOP.contains(&snapshot.desktop.as_str())
        || !OCCUPANCY.contains(&snapshot.occupancy.as_str())
    {
        return None;
    }
    if snapshot.listener != "listening"
        || snapshot.desktop == "operation_failed"
        || matches!(
            snapshot.occupancy.as_str(),
            "draining" | "cleanup_uncertain"
        )
    {
        return Some(Status::Unknown);
    }
    if snapshot.occupancy == "in_use" {
        return Some(Status::InUse);
    }
    if snapshot.screen_capture == "not_granted" || snapshot.accessibility == "not_granted" {
        return Some(Status::NeedsPermission);
    }
    if snapshot.occupancy == "admitting" {
        Some(Status::InUse)
    } else if snapshot.available() {
        Some(Status::Available)
    } else {
        Some(Status::Unknown)
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
async fn probe_devices<F, Fut>(
    report: &mut DeviceListReport,
    probe: F,
    peer_timeout: Duration,
    budget: Duration,
) where
    F: Fn(PublicTarget, String) -> Fut,
    Fut: Future<Output = Result<HostObservation, SessionError>> + Send + 'static,
{
    let stop = std::future::pending();
    check_devices(report, probe, |_, _| {}, stop, peer_timeout, budget).await;
}

async fn check_devices<F, Fut>(
    report: &mut DeviceListReport,
    probe: F,
    mut answered: impl FnMut(usize, &Device),
    stop: impl Future<Output = ()>,
    peer_timeout: Duration,
    budget: Duration,
) where
    F: Fn(PublicTarget, String) -> Fut,
    Fut: Future<Output = Result<HostObservation, SessionError>> + Send + 'static,
{
    let mut targets = report
        .devices
        .iter()
        .enumerate()
        .filter_map(|(index, device)| {
            probe_target(device).map(|(target, node)| (index, target, node))
        })
        .collect::<Vec<_>>()
        .into_iter();
    let mut tasks = tokio::task::JoinSet::new();
    // The row of each check, for one that ended without giving it back.
    let mut rows = std::collections::HashMap::new();
    let deadline = tokio::time::Instant::now() + budget;
    let mut stop = std::pin::pin!(stop);
    let mut is_stopped = false;
    let mut failed = 0;
    let mut completed = 0;
    let count = targets.len();
    loop {
        while tasks.len() < PROBE_CONCURRENCY && tokio::time::Instant::now() < deadline {
            let Some((index, target, node)) = targets.next() else {
                break;
            };
            let future = probe(target, node);
            let check = async move { (index, tokio::time::timeout(peer_timeout, future).await) };
            rows.insert(tasks.spawn(check).id(), index);
        }
        if tasks.is_empty() {
            break;
        }
        // A stop is heard before a check that ended at the same moment.
        let next = tokio::select! {
            biased;
            () = &mut stop => {
                is_stopped = true;
                break;
            }
            next = tokio::time::timeout_at(deadline, tasks.join_next_with_id()) => next,
        };
        let Ok(Some(ended)) = next else {
            break;
        };
        completed += 1;
        let index = match ended {
            Ok((_, (index, result))) => {
                failed += usize::from(record_check(&mut report.devices[index], result));
                index
            }
            Err(error) => {
                failed += 1;
                let Some(&index) = rows.get(&error.id()) else {
                    continue;
                };
                index
            }
        };
        answered(index, &report.devices[index]);
    }
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    let unfinished = count - completed;
    if is_stopped && unfinished > 0 {
        report.warnings.push(format!(
            "The list was stopped before {unfinished} device checks finished."
        ));
    } else if unfinished > 0 {
        report.warnings.push(format!(
            "RDX status budget expired; {unfinished} device checks were unfinished."
        ));
    }
    if failed > 0 {
        report.warnings.push(format!(
            "RDX status could not be established for {failed} devices."
        ));
    }
}

/// Puts what one check found on its row, and says whether the check failed: whether it
/// established nothing of the machine.
fn record_check(
    device: &mut Device,
    result: Result<Result<HostObservation, SessionError>, tokio::time::error::Elapsed>,
) -> bool {
    match result {
        Ok(Ok(observation)) => {
            let Some(status) = classify(&observation.status) else {
                return true;
            };
            device.status = status;
            device.join_target = Some(observation.address.ip().to_string());
            device.status_observed_at = observed_now();
            device.host_status = Some(observation.status);
            device.observed_host = Some(observation.host);
            device.observed_address = Some(observation.address);
            false
        }
        Ok(Err(
            SessionError::Io
            | SessionError::ConnectionTimeout
            | SessionError::HandshakeTimeout
            | SessionError::Timeout
            | SessionError::Closed,
        )) if device.online == OnlineEvidence::Online => {
            device.status = Status::RdxNotResponding;
            true
        }
        // The host answered, so this is no failed check: it knows this device for one
        // of its owner's and does not let it in.
        Ok(Err(SessionError::NotPermitted)) => {
            device.status = Status::NotAllowed;
            device.status_observed_at = observed_now();
            false
        }
        Ok(Err(
            SessionError::DaemonUnavailable
            | SessionError::Unauthorized
            | SessionError::TargetMismatch
            | SessionError::InvalidProtocol
            | SessionError::Io
            | SessionError::ConnectionTimeout
            | SessionError::IdentityTimeout
            | SessionError::HandshakeTimeout
            | SessionError::Timeout
            | SessionError::Closed
            | SessionError::LimitExceeded
            | SessionError::Busy
            | SessionError::DirectUnavailable
            | SessionError::PairingNotAccepted,
        ))
        | Err(_) => true,
    }
}

/// When a host answered a status check, in seconds since 1970.
fn observed_now() -> Option<u64> {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    Some(since.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    mod owner_inventory {
        use super::*;

        fn saved(handle: u8, state: SavedDeviceState) -> SavedLanDevice {
            SavedLanDevice {
                handle: [handle; 16],
                route: Ok(SocketAddr::from((
                    std::net::Ipv4Addr::new(10, 0, 0, 1),
                    49379,
                ))),
                state,
            }
        }

        fn authenticated(status: HostStatus) -> SavedDeviceState {
            SavedDeviceState::Authenticated {
                instance: "a".repeat(64).parse().unwrap(),
                snapshot: status,
            }
        }

        fn inventory(devices: Vec<SavedLanDevice>, partial: bool) -> std::io::Result<SavedLan> {
            Ok(SavedLan { devices, partial })
        }

        #[test]
        fn authenticated_status_keeps_desktop_verification_separate() {
            for (field, value, expected) in [
                ("occupancy", "vacant", Status::Available),
                ("occupancy", "in_use", Status::InUse),
                ("screen_capture", "not_granted", Status::NeedsPermission),
                ("desktop", "operation_failed", Status::Unknown),
                ("listener", "starting", Status::Unknown),
            ] {
                let mut status = snapshot();
                match field {
                    "occupancy" => status.occupancy = value.into(),
                    "screen_capture" => status.screen_capture = value.into(),
                    "desktop" => status.desktop = value.into(),
                    "listener" => status.listener = value.into(),
                    _ => unreachable!(),
                }
                let mut report = merge_devices(Vec::new(), Ok(Vec::new()));
                merge_owner_devices(
                    &mut report,
                    inventory(vec![saved(1, authenticated(status.clone()))], false),
                );
                let device = &report.devices[0];
                assert_eq!(device.status, expected, "{field} {value}");
                assert_eq!(device.host_status.as_ref(), Some(&status));
                assert!(device.status_observed_at.is_some());
                assert!(device.observed_host.is_none());
                assert_eq!(
                    device.lan_check,
                    Some(LanCheck::Reachable {
                        handle: [1; 16],
                        route: SocketAddr::from((std::net::Ipv4Addr::new(10, 0, 0, 1), 49379)),
                        instance: "a".repeat(64).parse().unwrap(),
                    })
                );
                assert!(probe_target(device).is_none());
                assert_eq!(device.join_target, device.addresses.first().cloned());
                assert!(report.warnings.is_empty());
            }
        }

        fn assert_unsafe_route_refused(route: SocketAddr) {
            let mut record = saved(1, authenticated(snapshot()));
            record.route = Ok(route);
            let mut report = merge_devices(Vec::new(), Ok(Vec::new()));
            merge_owner_devices(&mut report, inventory(vec![record], false));
            assert!(report
                .devices
                .iter()
                .all(|device| device.join_target.is_none()
                    && !matches!(device.lan_check, Some(LanCheck::Reachable { .. }))));
            assert!(report.devices.is_empty());
            assert_eq!(report.warnings.len(), 1);
        }

        #[test]
        fn public_saved_route_never_becomes_a_join_target_or_reachable() {
            assert_unsafe_route_refused("192.0.2.1:49379".parse().unwrap());
        }

        #[test]
        fn ipv6_saved_route_never_becomes_a_join_target_or_reachable() {
            assert_unsafe_route_refused("[2001:db8::1]:49379".parse().unwrap());
        }

        #[test]
        fn wrong_port_saved_route_never_becomes_a_join_target_or_reachable() {
            let mut route = saved(1, authenticated(snapshot())).route.unwrap();
            route.set_port(rdx_session::PUBLIC_PORT + 1);
            assert_unsafe_route_refused(route);
        }

        #[test]
        fn unsuccessful_pairing_checks_are_unknown_and_not_offline() {
            let mut report = merge_devices(Vec::new(), Ok(Vec::new()));
            merge_owner_devices(
                &mut report,
                inventory(
                    vec![
                        saved(1, SavedDeviceState::Unreachable {}),
                        saved(2, SavedDeviceState::Pending {}),
                        saved(3, SavedDeviceState::Unavailable {}),
                    ],
                    true,
                ),
            );
            assert_eq!(report.devices.len(), 3);
            let checks: Vec<_> = report.devices.iter().map(|d| d.lan_check.clone()).collect();
            assert_eq!(
                checks,
                [
                    Some(LanCheck::Unreachable),
                    Some(LanCheck::Pending),
                    Some(LanCheck::Unavailable)
                ]
            );
            for device in &report.devices {
                assert_eq!(device.status, Status::Unknown);
                assert!(device.status_observed_at.is_none());
                assert!(device.host_status.is_none());
                assert!(probe_target(device).is_none());
            }
            assert_eq!(report.warnings.len(), 2);
            assert!(report.warnings[0].contains("incomplete"));
            assert!(report.warnings[1].contains("3 saved LAN pairings"));
        }

        #[test]
        fn only_identical_saved_handles_deduplicate() {
            let mut report = candidates();
            let record = saved(1, authenticated(snapshot()));
            let route = record.route.unwrap();
            let tailscale = report.devices.first_mut().unwrap();
            tailscale.addresses = vec![route.ip().to_string()];
            tailscale.observed_host = Some(HostIdentity {
                node: "synthetic-node".into(),
                instance: "a".repeat(64).parse().unwrap(),
            });
            let before = report.devices.len();
            merge_owner_devices(
                &mut report,
                inventory(
                    vec![
                        saved(1, authenticated(snapshot())),
                        record,
                        saved(2, authenticated(snapshot())),
                    ],
                    false,
                ),
            );
            assert_eq!(report.devices.len(), before + 2);
            assert!(report
                .devices
                .iter()
                .any(|device| device.status == Status::Offline));
            assert_eq!(
                report
                    .devices
                    .iter()
                    .filter(|device| matches!(device.source, Source::PairedLan))
                    .count(),
                2
            );
        }

        #[test]
        fn owner_failure_preserves_peers_and_untrusted_history() {
            let mut report = merge_devices(saved_devices(), Ok(Vec::new()));
            let before = serde_json::to_value(&report.devices).unwrap();
            merge_owner_devices(
                &mut report,
                Err(std::io::Error::other("synthetic private error detail")),
            );
            assert_eq!(serde_json::to_value(&report.devices).unwrap(), before);
            assert!(report
                .devices
                .iter()
                .all(|device| device.join_target.is_none() && probe_target(device).is_none()));
            assert!(report
                .warnings
                .last()
                .unwrap()
                .contains("could not be checked"));
            assert!(!serde_json::to_string(&report)
                .unwrap()
                .contains("synthetic private"));
        }

        #[test]
        fn store_in_use_is_reported_without_touching_devices() {
            let mut report = merge_devices(Vec::new(), Ok(Vec::new()));
            merge_owner_devices(&mut report, Err(std::io::ErrorKind::WouldBlock.into()));
            assert!(report.devices.is_empty());
            assert!(report.warnings[0].contains("running RDX viewer"));
        }
    }

    /// A host's line about a `tailscale` it will not ask, as the lookup words it.
    const REFUSAL: &str = "RDX does not use /usr/local/bin/tailscale: the program belongs to another account. Tailscale stays unavailable until that is corrected or Tailscale.app is installed.";

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn this_computers_name_is_read_only_from_a_running_tailscale_and_is_cleaned() {
        let read = |json: &str| tailscale_local_from(&Ok(json.as_bytes().to_vec()));
        let running = read(
            r#"{"BackendState":"Running","Self":{"ID":"s","UserID":1,"HostName":"Stu\u001b[31mdio","DNSName":"studio.example.invalid."}}"#,
        );
        assert_eq!(running.state, TailscaleState::Running);
        assert_eq!(running.name.as_deref(), Some("Stu[31mdio"));
        let unnamed =
            read(r#"{"BackendState":"Running","Self":{"DNSName":"studio.example.invalid."}}"#);
        assert_eq!(unnamed.name.as_deref(), Some("studio"));
        // A status without a usable name is still a running Tailscale.
        for nameless in [
            r#"{"BackendState":"Running"}"#,
            r#"{"BackendState":"Running","Self":{"HostName":" "}}"#,
            r#"{"BackendState":"Running","Self":{"HostName":7}}"#,
        ] {
            let read = read(nameless);
            assert_eq!((read.state, read.name), (TailscaleState::Running, None));
        }
        let stopped = read(r#"{"BackendState":"Stopped","Self":{"HostName":"Studio"}}"#);
        assert_eq!(
            (stopped.state, stopped.name),
            (TailscaleState::NotRunning, None)
        );
        assert_eq!(
            tailscale_local_from(&Err(NoProgram::NotFound.into())).name,
            None
        );
    }

    /// A program RDX found and does not ask is neither a missing one nor one whose daemon
    /// could not be read: nothing was asked, and the person has something to correct.
    #[test]
    fn tailscale_state_distinguishes_missing_refused_stopped_and_running() {
        let state = |read: Result<Vec<u8>, Unread>| tailscale_state_from(&read);
        let failed = |reason: &'static str| state(Err(reason.into()));
        let answered = |json: &str| state(Ok(json.as_bytes().to_vec()));
        let refused = NoProgram::Refused(REFUSAL.into());
        assert_eq!(
            state(Err(NoProgram::NotFound.into())),
            TailscaleState::NotFound
        );
        assert_eq!(state(Err(refused.into())), TailscaleState::Refused);
        assert_eq!(failed(STATUS_UNAVAILABLE), TailscaleState::NotRunning);
        assert_eq!(
            failed("Tailscale status timed out."),
            TailscaleState::Unknown
        );
        assert_eq!(
            answered(r#"{"BackendState":"Running"}"#),
            TailscaleState::Running
        );
        for stopped in ["Stopped", "NeedsLogin", "Starting"] {
            let json = format!(r#"{{"BackendState":"{stopped}"}}"#);
            assert_eq!(answered(&json), TailscaleState::NotRunning);
        }
        assert_eq!(answered("nonsense"), TailscaleState::Unknown);
    }

    /// The local Tailscale's own endpoint that is there and fails its check is not a program
    /// that was found: none was looked for. Every place that says why RDX asks no Tailscale
    /// says this in a sentence of its own with the lookup's line after it, as one warning of
    /// a list, and the state a report and the interface go by is its own too.
    #[test]
    fn a_refused_endpoint_is_said_in_its_own_words_and_never_as_a_program_that_was_found() {
        use rdx_session::{EndpointRefusal, NoLocalTailscale, NoTailscale};
        const NOT_USED: &str = "RDX found the local Tailscale's own endpoint and does not use it, so it lists and joins no Tailscale devices, and a host of this version that starts now lets nobody in over Tailscale:";
        const LINE: &str = "RDX does not use the local Tailscale's own endpoint: what answers there does not run as the system. Tailscale stays unavailable until that is corrected.";
        let none = NoProgram::of(&NoLocalTailscale::Endpoint(EndpointRefusal::Server));
        assert_eq!(none.lines(), [NOT_USED, LINE]);
        let read = Err(Unread::from(none.clone()));
        assert_eq!(tailscale_state_from(&read), TailscaleState::EndpointRefused);
        let report = merge_devices(Vec::new(), Err(none.into()));
        assert_eq!(report.warnings, [format!("{NOT_USED} {LINE}")]);
        assert!(!report.warnings[0].contains("Tailscale program"));
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        assert_eq!(
            unasked_state(&report.warnings[0]),
            Some(TailscaleState::EndpointRefused)
        );
        // What the program lookup says is said as it was.
        let unfound = NoLocalTailscale::Program(NoTailscale::NotFound);
        assert_eq!(NoProgram::of(&unfound), NoProgram::NotFound);
    }

    /// A local Tailscale that says one thing to a status question and nothing to any other.
    struct Says(Result<&'static str, NoAnswer>);

    impl LocalTailscale for Says {
        fn status(&self, _peers: Peers) -> rdx_session::Asked<'_, rdx_session::Answer> {
            let said = self.0.map(|json| json.as_bytes().to_vec());
            Box::pin(std::future::ready(said.and_then(rdx_session::Answer::new)))
        }
        fn whois(
            &self,
            _proto: rdx_session::Proto,
            _about: rdx_session::Subject,
        ) -> rdx_session::Asked<'_, rdx_session::Answer> {
            Box::pin(std::future::ready(Err(NoAnswer::DaemonUnavailable)))
        }
        fn path<'a>(
            &'a self,
            _node: &'a rdx_session::NodeId,
        ) -> rdx_session::Asked<'a, rdx_session::PeerPath> {
            Box::pin(std::future::ready(Err(NoAnswer::DaemonUnavailable)))
        }
        fn changes(&self) -> rdx_session::Changes {
            rdx_session::Changes::none()
        }
    }

    /// What a status read comes to by what the local Tailscale gave for it: one that gives
    /// no answer is not running, and a read that ran out of time or was too large to take
    /// says nothing either way. `rdx join --listen` and the interface read from inside a
    /// runtime, where the read still has to wait for its answer and not fail to start.
    #[tokio::test]
    async fn a_status_read_tells_no_answer_from_one_that_cannot_be_judged() {
        let state = |said| tailscale_state_from(&status(&Says(said)).map_err(Unread::from));
        let running = r#"{"BackendState":"Running"}"#;
        assert_eq!(state(Ok(running)), TailscaleState::Running);
        for (none, expected) in [
            (NoAnswer::DaemonUnavailable, TailscaleState::NotRunning),
            (NoAnswer::IdentityTimeout, TailscaleState::Unknown),
            (NoAnswer::LimitExceeded, TailscaleState::Unknown),
        ] {
            assert_eq!(state(Err(none)), expected, "{none:?}");
        }
    }

    fn snapshot() -> HostStatus {
        HostStatus {
            availability: Default::default(),
            listener: "listening".into(),
            screen_capture: "granted".into(),
            accessibility: "granted".into(),
            desktop: "verification_pending".into(),
            occupancy: "vacant".into(),
        }
    }

    fn observation(target: PublicTarget, node: String) -> HostObservation {
        HostObservation {
            address: target.endpoints()[0].socket_addr(),
            host: HostIdentity {
                node,
                instance: "a".repeat(64).parse().unwrap(),
            },
            status: snapshot(),
        }
    }

    fn tailnet_ip(last: u8) -> String {
        std::net::Ipv4Addr::new(100, 64, 0, last).to_string()
    }

    fn candidates() -> DeviceListReport {
        let peers = serde_json::json!({"BackendState":"Running","Self":{"ID":"self","UserID":1},"Peer":{
            "a":{"ID":"a","UserID":1,"HostName":"Zulu","Online":true,"DNSName":"desk.example.invalid.","TailscaleIPs":["2001:db8::1",tailnet_ip(1)]},
            "b":{"ID":"b","UserID":1,"HostName":"alpha","Online":true,"TailscaleIPs":[tailnet_ip(2)]},
            "c":{"ID":"c","UserID":1,"HostName":"ALPHA","TailscaleIPs":[tailnet_ip(3)]},
            "d":{"ID":"d","UserID":1,"Online":true,"TailscaleIPs":[tailnet_ip(4)]},
            "e":{"ID":"e","UserID":1,"Online":true,"TailscaleIPs":[tailnet_ip(5)]},
            "f":{"ID":"f","UserID":1,"Online":true,"TailscaleIPs":[tailnet_ip(6)]},
            "offline":{"ID":"offline","UserID":1,"Online":false,"TailscaleIPs":[tailnet_ip(7)]}
        }});
        merge_devices(
            Vec::new(),
            parse_peers(&serde_json::to_vec(&peers).unwrap()),
        )
    }

    #[test]
    fn classification_keeps_pending_desktop_and_invalid_states_honest() {
        assert_eq!(classify(&snapshot()), Some(Status::Available));
        let mut preflight = snapshot();
        preflight.desktop = "preflight_verified".into();
        preflight.screen_capture = "verified".into();
        preflight.accessibility = "verified".into();
        assert_eq!(classify(&preflight), Some(Status::Available));
        preflight.screen_capture = "granted".into();
        assert_eq!(classify(&preflight), Some(Status::Unknown));
        preflight.screen_capture = "verified".into();
        preflight.desktop = "verification_pending".into();
        assert_eq!(classify(&preflight), Some(Status::Unknown));
        preflight.screen_capture = "unknown".into();
        assert_eq!(classify(&preflight), Some(Status::Unknown));
        preflight.occupancy = "in_use".into();
        preflight.desktop = "not_attempted".into();
        assert_eq!(classify(&preflight), Some(Status::InUse));
        for (field, value, expected) in [
            ("listener", "failed", Some(Status::Unknown)),
            ("listener", "invented", None),
            (
                "screen_capture",
                "not_granted",
                Some(Status::NeedsPermission),
            ),
            ("accessibility", "unknown", Some(Status::Unknown)),
            ("accessibility", "denied", None),
            ("desktop", "operation_failed", Some(Status::Unknown)),
            // What a host that serves no `direct` session says: not available, and read.
            ("desktop", "not_served", Some(Status::Unknown)),
            (
                "desktop",
                "capture_observed_input_ready",
                Some(Status::Unknown),
            ),
            ("desktop", "invented", None),
            ("occupancy", "admitting", Some(Status::InUse)),
            ("occupancy", "in_use", Some(Status::InUse)),
            ("occupancy", "draining", Some(Status::Unknown)),
            ("occupancy", "cleanup_uncertain", Some(Status::Unknown)),
            ("occupancy", "invented", None),
        ] {
            let mut value_snapshot = snapshot();
            match field {
                "listener" => value_snapshot.listener = value.into(),
                "screen_capture" => value_snapshot.screen_capture = value.into(),
                "accessibility" => value_snapshot.accessibility = value.into(),
                "desktop" => value_snapshot.desktop = value.into(),
                "occupancy" => value_snapshot.occupancy = value.into(),
                _ => unreachable!(),
            }
            assert_eq!(classify(&value_snapshot), expected, "{field} {value}");
        }
    }

    /// A list asks at most `PROBE_CONCURRENCY` machines at once and starts the next as one
    /// ends. When its budget runs out it keeps what answered, drops the checks still waiting
    /// and asks no other machine, and says how many checks did not finish.
    #[tokio::test(start_paused = true)]
    async fn probes_bound_concurrency_keep_partial_results_and_drop_pending_work() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        struct Active(Arc<AtomicUsize>);
        impl Drop for Active {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let active = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(AtomicUsize::new(0));
        let mut report = online_machines(20);
        let start = tokio::time::Instant::now();
        let budget = Duration::from_secs(3);
        probe_devices(
            &mut report,
            |target, node| {
                let (active, maximum, started) = (active.clone(), maximum.clone(), started.clone());
                async move {
                    started.fetch_add(1, Ordering::SeqCst);
                    maximum.fetch_max(active.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    let _guard = Active(active);
                    if node == "m00" {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        Ok(observation(target, node))
                    } else {
                        std::future::pending().await
                    }
                }
            },
            PROBE_TIMEOUT,
            budget,
        )
        .await;
        assert_eq!(tokio::time::Instant::now() - start, budget);
        assert_eq!(maximum.load(Ordering::SeqCst), PROBE_CONCURRENCY);
        assert_eq!(active.load(Ordering::SeqCst), 0);
        // The one that answered made room for one more, and the last three were never asked.
        assert_eq!(started.load(Ordering::SeqCst), PROBE_CONCURRENCY + 1);
        sort_devices(&mut report.devices);
        let answered = &report.devices[0];
        assert_eq!(answered.id, "tailscale:m00");
        assert_eq!(answered.status, Status::Available);
        assert!(answered.status_observed_at.is_some());
        let desktop = &answered.host_status.as_ref().unwrap().desktop;
        assert_eq!(desktop, "verification_pending");
        assert_eq!(
            answered.join_target.as_deref(),
            Some(tailnet_ip(1).as_str())
        );
        let unfinished = "RDX status budget expired; 19 device checks were unfinished.";
        assert_eq!(report.warnings, [unfinished]);
        let rest = report.devices.iter().skip(1);
        assert!(rest
            .into_iter()
            .all(|device| device.status == Status::Unknown && device.status_observed_at.is_none()));
    }

    /// A list stopped by the person who watches it keeps what answered before, gives each row
    /// to its watcher as its check ends, drops the checks still waiting and says how many it
    /// left unfinished.
    #[tokio::test(start_paused = true)]
    async fn a_stopped_list_keeps_what_answered_and_drops_the_rest() {
        let mut report = online_machines(20);
        let start = tokio::time::Instant::now();
        let probe = |target, node: String| async move {
            match node.as_str() {
                "m00" => tokio::time::sleep(Duration::from_secs(1)).await,
                "m01" => return Err(SessionError::ConnectionTimeout),
                _ => std::future::pending().await,
            }
            Ok(observation(target, node))
        };
        let mut answered = Vec::new();
        let watched =
            |_: usize, device: &Device| answered.push((device.id.clone(), device.status.label()));
        let stop = tokio::time::sleep(Duration::from_secs(2));
        check_devices(
            &mut report,
            probe,
            watched,
            stop,
            PROBE_TIMEOUT,
            PROBE_BUDGET,
        )
        .await;
        assert_eq!(tokio::time::Instant::now() - start, Duration::from_secs(2));
        let rdx = |id: &str, status: Status| (format!("tailscale:{id}"), status.label());
        let first = [
            rdx("m01", Status::RdxNotResponding),
            rdx("m00", Status::Available),
        ];
        assert_eq!(answered, first);
        let stopped = "The list was stopped before 18 device checks finished.";
        let failed = "RDX status could not be established for 1 devices.";
        assert_eq!(report.warnings, [stopped, failed]);
        let unknown = report
            .devices
            .iter()
            .filter(|d| d.status == Status::Unknown);
        assert_eq!(unknown.count(), 18);
    }

    /// `count` of the owner's machines, all online, each at an address of its own.
    fn online_machines(count: u8) -> DeviceListReport {
        let machine = |index: u8| {
            let id = format!("m{index:02}");
            let addresses = [tailnet_ip(index + 1)];
            let peer = serde_json::json!({"ID": id, "UserID": 1, "Online": true, "TailscaleIPs": addresses});
            (id, peer)
        };
        let peers: serde_json::Map<_, _> = (0..count).map(machine).collect();
        let status = serde_json::json!({"BackendState":"Running","Self":{"ID":"self","UserID":1},"Peer":peers});
        merge_devices(
            Vec::new(),
            parse_peers(&serde_json::to_vec(&status).unwrap()),
        )
    }

    /// What a list on Windows met with ten machines to ask: a machine that runs no RDX host
    /// takes the whole of its status check to fail there, since Windows reports a refused
    /// connection only after it has tried again for about two seconds, and the machine's
    /// second address then waits out the rest of the check's four seconds. Asked four at a
    /// time, such machines kept a list past its budget with most rows unknown. A list asks
    /// every machine at once, so it lasts as long as its slowest check.
    #[tokio::test(start_paused = true)]
    async fn a_list_asks_every_machine_at_once_and_lasts_as_long_as_its_slowest_check() {
        let mut report = online_machines(10);
        let start = tokio::time::Instant::now();
        let probe = |target, node: String| async move {
            if node == "m00" {
                return Ok(observation(target, node));
            }
            tokio::time::sleep(Duration::from_secs(4)).await;
            Err(SessionError::ConnectionTimeout)
        };
        probe_devices(&mut report, probe, PROBE_TIMEOUT, PROBE_BUDGET).await;
        assert_eq!(tokio::time::Instant::now() - start, Duration::from_secs(4));
        let status = |status: Status| report.devices.iter().filter(|d| d.status == status).count();
        assert_eq!(status(Status::Available), 1);
        assert_eq!(status(Status::RdxNotResponding), 9);
        let failed = "RDX status could not be established for 9 devices.";
        assert_eq!(report.warnings, [failed]);
    }

    #[tokio::test]
    async fn failures_distinguish_online_offline_and_unknown_without_authenticated_observation() {
        for error in [
            SessionError::Io,
            SessionError::ConnectionTimeout,
            SessionError::Unauthorized,
            SessionError::TargetMismatch,
            SessionError::DaemonUnavailable,
            SessionError::IdentityTimeout,
            SessionError::InvalidProtocol,
        ] {
            let mut report = candidates();
            probe_devices(
                &mut report,
                |_, _| async move { Err(error) },
                PROBE_TIMEOUT,
                PROBE_BUDGET,
            )
            .await;
            let expected = if matches!(error, SessionError::Io | SessionError::ConnectionTimeout) {
                Status::RdxNotResponding
            } else {
                Status::Unknown
            };
            assert_eq!(
                report
                    .devices
                    .iter()
                    .find(|device| device.id == "tailscale:a")
                    .unwrap()
                    .status,
                expected
            );
            assert_eq!(
                report
                    .devices
                    .iter()
                    .find(|device| device.id == "tailscale:c")
                    .unwrap()
                    .status,
                Status::Unknown
            );
            assert_eq!(
                report
                    .devices
                    .iter()
                    .find(|device| device.id == "tailscale:offline")
                    .unwrap()
                    .status,
                Status::Offline
            );
            assert!(report
                .devices
                .iter()
                .all(|device| device.status_observed_at.is_none() && device.host_status.is_none()));
        }
    }

    #[tokio::test]
    async fn a_machine_that_is_left_unasked_is_listed_as_not_allowed_and_no_check_reaches_it() {
        let mut report = candidates();
        // The offline machine is named too: it stays offline, and is not asked either way.
        hold_refused(&mut report.devices, &["b".into(), "offline".into()]);
        let probed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = probed.clone();
        let probe = move |target, node: String| {
            seen.lock().unwrap().push(node.clone());
            async move { Ok(observation(target, node)) }
        };
        probe_devices(&mut report, probe, PROBE_TIMEOUT, PROBE_BUDGET).await;
        let mut probed = probed.lock().unwrap().clone();
        probed.sort();
        assert_eq!(probed, ["a", "c", "d", "e", "f"]);
        let status = |id: &str| {
            let mut devices = report.devices.iter();
            let device = devices.find(|device| device.id == id).unwrap();
            (&device.status, device.status_observed_at.is_some())
        };
        // Nothing was observed of it in this pass.
        assert_eq!(status("tailscale:b"), (&Status::NotAllowed, false));
        assert_eq!(status("tailscale:offline"), (&Status::Offline, false));
        assert_eq!(status("tailscale:a"), (&Status::Available, true));
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    }

    fn tracking(machines: &[(&str, &str)]) -> Tracked {
        let mut tracked = Tracked::default();
        for (node, name) in machines {
            let change = crate::tracked_devices::Change::Add {
                node: (*node).into(),
                name: (*name).into(),
            };
            tracked.apply(&change).unwrap();
        }
        tracked
    }

    /// The device list as `list` builds it from the fixture tailnet, and the nodes its status
    /// checks reached.
    async fn listed_and_probed(tracked: &Tracked) -> (DeviceListReport, Vec<String>) {
        let peers = tracked_peers(candidates().devices, tracked);
        let mut report = merge_devices(Vec::new(), Ok(peers));
        let probed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = probed.clone();
        let probe = move |target, node: String| {
            seen.lock().unwrap().push(node.clone());
            async move { Ok(observation(target, node)) }
        };
        probe_devices(&mut report, probe, PROBE_TIMEOUT, PROBE_BUDGET).await;
        sort_devices(&mut report.devices);
        let mut probed = probed.lock().unwrap().clone();
        probed.sort();
        (report, probed)
    }

    #[tokio::test]
    async fn only_tracked_machines_are_listed_and_asked_for_their_status() {
        let tracked = tracking(&[("b", "alpha"), ("offline", "Den"), ("gone", "Studio")]);
        let (report, probed) = listed_and_probed(&tracked).await;
        assert_eq!(probed, ["b"]);
        let listed: Vec<_> = report
            .devices
            .iter()
            .map(|device| (device.id.as_str(), device.name.as_str(), &device.status))
            .collect();
        assert_eq!(
            listed,
            [
                ("tailscale:b", "alpha", &Status::Available),
                ("tailscale:offline", "", &Status::Offline),
                // Not in the tailnet any more: listed under its saved name, and never asked.
                ("tailscale:gone", "Studio", &Status::Offline),
            ]
        );
        let gone = &report.devices[2];
        assert!(gone.join_target.is_none() && probe_target(gone).is_none());
        assert!(report.warnings.is_empty());
    }

    #[tokio::test]
    async fn with_nothing_tracked_every_machine_is_listed_and_asked_as_before() {
        let (report, probed) = listed_and_probed(&Tracked::default()).await;
        assert_eq!(probed, ["a", "b", "c", "d", "e", "f"]);
        let mut untouched = candidates();
        let probe = |target, node| async move { Ok(observation(target, node)) };
        probe_devices(&mut untouched, probe, PROBE_TIMEOUT, PROBE_BUDGET).await;
        sort_devices(&mut untouched.devices);
        let ids = |report: &DeviceListReport| -> Vec<String> {
            let devices = report.devices.iter();
            devices.map(|device| device.id.clone()).collect()
        };
        assert_eq!(ids(&report), ids(&untouched));
        assert_eq!(report.devices.len(), 7);
    }

    #[test]
    fn sorting_is_available_first_case_normalized_then_stable_id() {
        let mut report = candidates();
        report
            .devices
            .iter_mut()
            .find(|device| device.id == "tailscale:a")
            .unwrap()
            .status = Status::Available;
        sort_devices(&mut report.devices);
        assert_eq!(report.devices[0].id, "tailscale:a");
        let ids: Vec<_> = report
            .devices
            .iter()
            .filter(|device| device.name.eq_ignore_ascii_case("alpha"))
            .map(|device| device.id.as_str())
            .collect();
        assert_eq!(ids, ["tailscale:b", "tailscale:c"]);
    }

    #[test]
    fn ipv6_only_and_dual_family_peers_keep_all_public_endpoints() {
        let v6 = std::net::Ipv6Addr::new(0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 1).to_string();
        let data = serde_json::json!({"BackendState":"Running", "Self":{"ID":"self", "UserID":1}, "Peer": {
            "v6":{"ID":"v6", "UserID":1, "TailscaleIPs":[v6]},
            "dual":{"ID":"dual", "UserID":1, "TailscaleIPs":[tailnet_ip(1), std::net::Ipv6Addr::new(0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 2).to_string()]}
        }});
        let devices = parse_peers(&serde_json::to_vec(&data).unwrap()).unwrap();
        let only_v6 = devices
            .iter()
            .find(|device| device.id == "tailscale:v6")
            .unwrap();
        assert_eq!(only_v6.join_target.as_deref(), Some(v6.as_str()));
        assert!(probe_target(only_v6).unwrap().0.endpoints()[0]
            .socket_addr()
            .is_ipv6());
        let dual = devices
            .iter()
            .find(|device| device.id == "tailscale:dual")
            .unwrap();
        let target = probe_target(dual).unwrap().0;
        assert_eq!(target.expected_node(), Some("dual"));
        assert_eq!(target.endpoints().len(), 2);
        assert!(target.endpoints()[0].socket_addr().is_ipv4());
        assert!(target.endpoints()[1].socket_addr().is_ipv6());
    }

    #[tokio::test]
    async fn list_advertises_the_ipv6_endpoint_that_answered_status() {
        let v6 = std::net::Ipv6Addr::new(0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 1);
        let data = serde_json::json!({"BackendState":"Running", "Self":{"ID":"self", "UserID":1}, "Peer": {
            "dual":{"ID":"dual", "UserID":1, "Online":true, "TailscaleIPs":[tailnet_ip(1), v6.to_string()]}
        }});
        let mut report =
            merge_devices(Vec::new(), parse_peers(&serde_json::to_vec(&data).unwrap()));
        assert_eq!(
            report.devices[0].join_target.as_deref(),
            Some(tailnet_ip(1).as_str())
        );
        probe_devices(
            &mut report,
            |target, node| async move {
                assert!(target.endpoints()[0].socket_addr().is_ipv4());
                let address = target.endpoints()[1].socket_addr();
                let mut observed = observation(target, node);
                observed.address = address;
                Ok(observed)
            },
            PROBE_TIMEOUT,
            PROBE_BUDGET,
        )
        .await;
        assert_eq!(report.devices[0].status, Status::Available);
        assert_eq!(
            report.devices[0].join_target.as_deref(),
            Some(v6.to_string().as_str())
        );
        let json = serde_json::to_value(report).unwrap();
        assert_eq!(json["devices"][0]["join_target"], v6.to_string());
    }

    #[test]
    fn address_collision_with_ineligible_peer_blocks_probe() {
        let data = serde_json::json!({"BackendState":"Running", "Self":{"ID":"self", "UserID":1}, "Peer": {
            "eligible":{"ID":"eligible", "UserID":1, "TailscaleIPs":[tailnet_ip(1)]},
            "other":{"ID":"other", "UserID":2, "TailscaleIPs":[tailnet_ip(1)]}
        }});
        let devices = parse_peers(&serde_json::to_vec(&data).unwrap()).unwrap();
        assert_eq!(devices.len(), 1);
        assert!(devices[0].join_target.is_none());
        assert!(probe_target(&devices[0]).is_none());
    }

    #[test]
    fn filters_identity_and_preserves_offline_semantics() {
        let data = br#"{"BackendState":"Running","Self":{"ID":"self","UserID":1},"Peer":{"a":{"ID":"a","UserID":1,"Online":false},"b":{"ID":"b","UserID":1,"Online":true,"DNSName":"desk.example.invalid."},"c":{"ID":"c","UserID":2},"d":{"ID":"d","UserID":1,"Tags":["tag:server"]},"s":{"ID":"self","UserID":1}}}"#;
        let devices = parse_peers(data).unwrap();
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].status, Status::Offline);
        assert_eq!(devices[1].status, Status::Unknown);
        assert_eq!(devices[1].join_target.as_deref(), None);
    }
    #[test]
    fn rejects_untrusted_status() {
        for input in [
            r#"{}"#,
            r#"{"BackendState":"Stopped","Self":{"ID":"s","UserID":1}}"#,
            r#"{"BackendState":"Running","Self":{"ID":"s","UserID":0}}"#,
        ] {
            assert!(parse_peers(input.as_bytes()).is_err());
        }
        assert!(parse_peers(
            br#"{"BackendState":"Running","Self":{"ID":"s","UserID":1,"Tags":null},"Peer":null}"#
        )
        .unwrap()
        .is_empty());
    }
    #[test]
    fn validates_history() {
        assert!(parse_history(br#"{"schema_version":1,"devices":[{"host_id":"fixture","name":"Desk","addresses":["192.0.2.1"]}]}"#).is_ok());
        for input in [
            r#"{"schema_version":2,"devices":[]}"#,
            r#"{"schema_version":1,"devices":[{"host_id":"","name":"Desk","addresses":[]}]}"#,
            r#"{"schema_version":1,"devices":[],"secret":"no"}"#,
        ] {
            assert!(parse_history(input.as_bytes()).is_err());
        }
    }

    #[test]
    fn read_history_refuses_symlinks_and_reports_oversized_files() {
        let dir = crate::state_file::test_support::TempDir::new();
        assert!(read_history(&dir.0).unwrap().0.is_empty());

        let file = dir.0.join("devices.json");
        std::fs::write(&file, vec![b' '; MAX_BYTES + 1]).unwrap();
        assert_eq!(
            read_history(&dir.0).err(),
            Some("Device history exceeds the size limit.")
        );

        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            std::fs::remove_file(&file).unwrap();
            let real = dir.0.join("real.json");
            std::fs::write(&real, br#"{"schema_version":1,"devices":[]}"#).unwrap();
            std::os::unix::fs::symlink(&real, &file).unwrap();
            assert_eq!(
                read_history(&dir.0).err(),
                Some("Device history could not be read.")
            );
        }
    }

    #[test]
    fn wait_for_does_not_hang_on_an_abandoned_blocking_task() {
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let started = std::time::Instant::now();
        let result = wait_for(async move {
            drop(tokio::task::spawn_blocking(move || {
                let _ = release_rx.recv_timeout(Duration::from_secs(30));
            }));
            42u32
        });
        assert_eq!(result, Some(42));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "wait_for blocked on Runtime::drop"
        );
        let _ = release_tx.send(());
    }
    /// This computer is on two networks. An entry is left out only when it can lead nowhere
    /// else: the name it was remembered under, which another computer has too, decides nothing.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn a_remembered_entry_is_left_out_only_when_every_address_of_it_is_this_computers_own() {
        let own: Vec<IpAddr> = vec!["192.0.2.21".parse().unwrap(), "192.0.2.22".parse().unwrap()];
        let history = parse_history(
            br#"{"schema_version":1,"devices":[
            {"host_id":"on-one","name":"Synthetic host","addresses":["192.0.2.22"]},
            {"host_id":"on-both","name":"Synthetic host","addresses":["192.0.2.21","192.0.2.22"]},
            {"host_id":"namesake","name":"Synthetic host","addresses":["192.0.2.40"]},
            {"host_id":"moved","name":"Studio","addresses":["192.0.2.21","192.0.2.40"]},
            {"host_id":"nowhere","name":"Den","addresses":[]}
        ]}"#,
        )
        .unwrap();
        let kept = remembered_elsewhere(history, &own);
        let ids: Vec<&str> = kept.iter().map(|saved| saved.host_id.as_str()).collect();
        assert_eq!(ids, ["namesake", "moved", "nowhere"]);
    }

    fn saved_devices() -> Vec<SavedDevice> {
        parse_history(br#"{"schema_version":1,"devices":[
            {"host_id":"desk","name":"Saved desk","addresses":["192.0.2.1"],"tailscale_node_id":"desk-node"},
            {"host_id":"lan","name":"LAN desk","addresses":["192.0.2.2"],"last_seen":"2026-01-01T00:00:00Z"},
            {"host_id":"lan","name":"Duplicate","addresses":["192.0.2.3"]}
        ]}"#).unwrap()
    }

    #[test]
    fn empty_running_tailnet_needs_no_status_warning() {
        let peers =
            parse_peers(br#"{"BackendState":"Running","Self":{"ID":"self","UserID":1},"Peer":{}}"#);
        let report = merge_devices(Vec::new(), peers);
        assert!(report.devices.is_empty());
        assert!(report.warnings.is_empty());
    }

    #[test]
    fn history_claims_do_not_deduplicate_tailscale_peers_or_lose_offline_status() {
        let peers = parse_peers(br#"{"BackendState":"Running","Self":{"ID":"self","UserID":1},"Peer":{
            "a":{"ID":"desk-node","UserID":1,"HostName":"Tailnet desk","Online":false,"TailscaleIPs":["192.0.2.4"]},
            "b":{"ID":"desk-node","UserID":1,"HostName":"Duplicate","Online":true}
        }}"#);
        let report = merge_devices(saved_devices(), peers);
        assert_eq!(report.devices.len(), 3);
        assert_eq!(report.devices[0].id, "paired:lan");
        assert_eq!(report.devices[0].join_target.as_deref(), None);
        assert_eq!(
            report.devices[0].last_seen.as_deref(),
            Some("2026-01-01T00:00:00Z")
        );
        assert_eq!(report.devices[1].id, "paired:desk");
        assert_eq!(report.devices[1].join_target, None);
        assert_eq!(report.devices[2].id, "tailscale:desk-node");
        assert_eq!(report.devices[2].status, Status::Offline);
        let json = serde_json::to_value(report).unwrap();
        assert_eq!(json["devices"][2]["status"], "offline");
        assert_eq!(json["devices"][0]["source"], "paired_lan");
    }

    #[test]
    fn tailscale_failures_retain_saved_hosts_as_unknown() {
        for peers in [
            Err(NoProgram::NotFound.into()),
            Err(NoProgram::Refused(REFUSAL.into()).into()),
            parse_peers(b"invalid json"),
            parse_peers(br#"{"BackendState":"Stopped","Self":{"ID":"self","UserID":1}}"#),
            Err("Tailscale status is unavailable.".into()),
        ] {
            let report = merge_devices(saved_devices(), peers);
            assert_eq!(report.devices.len(), 2);
            assert_eq!(report.warnings.len(), 2);
            assert!(report
                .devices
                .iter()
                .all(|device| device.status == Status::Unknown));
            assert_eq!(report.devices[1].id, "paired:desk");
            assert_eq!(report.devices[1].join_target.as_deref(), None);
        }
    }

    #[test]
    fn terminal_strings_cannot_inject_controls() {
        assert_eq!(safe_text("desk\n\u{1b}[31m\u{202e}"), "desk[31m");
        // The direction marks and the characters that draw nothing reorder or hide what is
        // drawn, so a peer's name could pass for another.
        let hidden = "\u{200e}\u{200f}\u{61c}\u{200b}\u{200c}\u{200d}\u{2060}\u{feff}";
        let name = format!("de{hidden}sk");
        assert_eq!(safe_text(&name), "desk");
        assert_eq!(safe_line(&name), "desk");
    }

    /// A joiner between two drawn characters is part of what they draw: an emoji made of
    /// several, a variation selector included, or a word in a script that joins its letters.
    /// One that joins nothing draws nothing, and is left out like any other.
    #[test]
    fn a_joiner_between_drawn_characters_is_kept_and_any_other_is_not() {
        let coder = "\u{1f469}\u{200d}\u{1f4bb}";
        let fire = "\u{2764}\u{fe0f}\u{200d}\u{1f525}";
        let word = "\u{645}\u{6cc}\u{200c}\u{62e}\u{648}\u{627}\u{647}\u{645}";
        let shown = format!("{coder} {fire} {word}");
        assert_eq!(safe_text(&shown), shown);
        assert_eq!(safe_line(&shown), shown);
        for (raw, kept) in [
            ("a\u{200d}\u{200d}b", "ab"),
            ("\u{200d}a\u{200c}", "a"),
            ("a \u{200d}b", "a b"),
            ("a\u{200b}\u{200d}b", "ab"),
            ("a\u{200d}\u{202e}b", "ab"),
        ] {
            assert_eq!(safe_text(raw), kept, "{raw:?}");
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
#[derive(Debug, Clone)]
pub struct Candidate {
    pub address: SocketAddr,
    pub name: String,
    pub host: HostIdentity,
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
#[derive(Debug)]
pub struct ProbeCompletion {
    pub node: String,
    pub available: Option<Candidate>,
    /// The host answered that it does not let this device in.
    pub is_refused: bool,
}

/// How long a host that refused this device is left unasked by every pass nobody asked for.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub const REFUSAL_PAUSE: Duration = Duration::from_secs(5 * 60);

/// The hosts that refused this device a short while ago, by Tailscale node id, and until
/// when each is left unasked. A host records every device it refuses and asks its own
/// Tailscale about it each time, so the passes that repeat by themselves leave it alone for
/// `REFUSAL_PAUSE`. Whoever keeps this decides what else asks again: a join always does.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
#[derive(Debug, Default)]
pub struct Refusing(BTreeMap<String, Instant>);

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
impl Refusing {
    /// The host on `node` refused this device at `now`.
    pub fn note(&mut self, node: &str, now: Instant) {
        self.0.insert(node.to_owned(), now + REFUSAL_PAUSE);
    }

    /// The hosts to leave unasked at `now`. One whose time is over is asked again.
    pub fn unasked(&mut self, now: Instant) -> Vec<String> {
        self.0.retain(|_, until| now < *until);
        self.0.keys().cloned().collect()
    }

    /// Whether the host on `node` is left unasked at `now`.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    pub fn holds(&self, node: &str, now: Instant) -> bool {
        self.0.get(node).is_some_and(|until| now < *until)
    }

    /// The host on `node` let this device in, so it is asked like any other again.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    pub fn forget(&mut self, node: &str) {
        self.0.remove(node);
    }

    /// A person asked for every host to be asked again.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    pub fn clear(&mut self) {
        self.0.clear();
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub enum Observation {
    Complete(ProbeCompletion),
    Pending,
    Finished,
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub struct Observations {
    targets: std::collections::VecDeque<(PublicTarget, String, String)>,
    tasks: tokio::task::JoinSet<ProbeCompletion>,
    deadline: tokio::time::Instant,
    total: usize,
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
impl Observations {
    /// A pass over this owner's machines. Those named by `unasked` are left out of it.
    pub fn collect(
        tailscale: Result<Arc<dyn LocalTailscale>, NoProgram>,
        cursor: usize,
        unasked: &[String],
    ) -> Result<Self, Unread> {
        let peers = collect_peers(tailscale)?;
        Ok(Self::of(peers, cursor, unasked))
    }

    /// The same for the terminal interface, which probes only the tracked machines when any
    /// is tracked.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    pub fn collect_tracked(
        tailscale: Result<Arc<dyn LocalTailscale>, NoProgram>,
        cursor: usize,
        tracked: &Tracked,
        unasked: &[String],
    ) -> Result<Self, Unread> {
        let peers = collect_peers(tailscale)?;
        Ok(Self::of(tracked_peers(peers, tracked), cursor, unasked))
    }

    fn of(peers: Vec<Device>, cursor: usize, unasked: &[String]) -> Self {
        let mut targets: Vec<_> = peers
            .into_iter()
            .filter(|device| !is_unasked(device, unasked))
            .filter_map(|device| {
                probe_target(&device).map(|(address, node)| (address, node, device.name))
            })
            .collect();
        let total = targets.len();
        if total > 0 {
            targets.rotate_left(cursor % total);
        }
        Self {
            targets: targets.into(),
            tasks: tokio::task::JoinSet::new(),
            deadline: tokio::time::Instant::now() + LISTEN_BUDGET,
            total,
        }
    }

    pub fn nodes(&self) -> impl Iterator<Item = &str> {
        self.targets.iter().map(|(_, node, _)| node.as_str())
    }

    pub async fn next<F, Fut>(&mut self, cursor: &mut usize, probe: F) -> Observation
    where
        F: Fn(PublicTarget, String) -> Fut,
        Fut: Future<Output = Result<HostObservation, SessionError>> + Send + 'static,
    {
        if tokio::time::Instant::now() >= self.deadline {
            return Observation::Finished;
        }
        while self.tasks.len() < LISTEN_CONCURRENCY {
            let Some((address, node, name)) = self.targets.pop_front() else {
                break;
            };
            *cursor = (*cursor + 1) % self.total;
            let future = probe(address, node.clone());
            self.tasks.spawn(async move {
                let answer = tokio::time::timeout(PROBE_TIMEOUT, future).await;
                let is_refused = matches!(answer, Ok(Err(SessionError::NotPermitted)));
                let available = answer
                    .ok()
                    .and_then(Result::ok)
                    .filter(|observation| classify(&observation.status) == Some(Status::Available))
                    .map(|observation| Candidate {
                        address: observation.address,
                        name,
                        host: observation.host,
                    });
                ProbeCompletion {
                    node,
                    available,
                    is_refused,
                }
            });
        }
        if self.tasks.is_empty() {
            return Observation::Finished;
        }
        let tick = (tokio::time::Instant::now() + Duration::from_millis(100)).min(self.deadline);
        match tokio::time::timeout_at(tick, self.tasks.join_next()).await {
            Ok(Some(Ok(completion))) => Observation::Complete(completion),
            _ => Observation::Pending,
        }
    }
}

#[cfg(all(
    test,
    any(target_os = "macos", target_os = "linux", target_os = "windows")
))]
mod listener_tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    fn target(node: String) -> PublicTarget {
        PublicTarget::selected(
            vec![PublicAddress::from_ip([100, 64, 0, 1].into()).unwrap()],
            node,
        )
        .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn completed_rows_arrive_before_unrelated_timeouts_and_cancel_releases_capacity() {
        struct Active(Arc<AtomicUsize>);
        impl Drop for Active {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let active = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::new(AtomicUsize::new(0));
        let mut observations = Observations {
            targets: (0..12)
                .map(|id| {
                    let node = id.to_string();
                    (target(node.clone()), node, "Synthetic".into())
                })
                .collect(),
            tasks: tokio::task::JoinSet::new(),
            deadline: tokio::time::Instant::now() + LISTEN_BUDGET,
            total: 12,
        };
        let mut cursor = 0;
        let start = tokio::time::Instant::now();
        loop {
            let result = observations
                .next(&mut cursor, |_, node| {
                    let (active, maximum) = (active.clone(), maximum.clone());
                    async move {
                        maximum
                            .fetch_max(active.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                        let _guard = Active(active);
                        if node != "1" {
                            std::future::pending::<()>().await;
                        }
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        Ok(HostObservation {
                            address: "192.0.2.1:49379".parse().unwrap(),
                            host: HostIdentity {
                                node,
                                instance: "a".repeat(64).parse().unwrap(),
                            },
                            status: HostStatus {
                                availability: Default::default(),
                                listener: "listening".into(),
                                screen_capture: "granted".into(),
                                accessibility: "granted".into(),
                                desktop: "verification_pending".into(),
                                occupancy: "vacant".into(),
                            },
                        })
                    }
                })
                .await;
            if let Observation::Complete(ProbeCompletion {
                available: Some(candidate),
                ..
            }) = result
            {
                assert_eq!(candidate.host.node, "1");
                break;
            }
            assert!(!matches!(result, Observation::Finished));
        }
        assert!(tokio::time::Instant::now() - start < PROBE_TIMEOUT);
        assert_eq!(maximum.load(Ordering::SeqCst), 4);
        assert_eq!(cursor, 4);
        drop(observations);
        tokio::task::yield_now().await;
        assert_eq!(active.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn listening_probes_only_tracked_machines_and_every_machine_when_none_is_tracked() {
        let peers = |json: serde_json::Value| parse_peers(&serde_json::to_vec(&json).unwrap());
        let tailnet = || {
            let address = |last: u8| std::net::Ipv4Addr::new(100, 64, 0, last).to_string();
            peers(serde_json::json!({"BackendState":"Running","Self":{"ID":"self","UserID":1},"Peer":{
                "a":{"ID":"a","UserID":1,"HostName":"Synthetic host","Online":true,"TailscaleIPs":[address(1)]},
                "b":{"ID":"b","UserID":1,"HostName":"Studio","Online":true,"TailscaleIPs":[address(2)]},
                "c":{"ID":"c","UserID":1,"HostName":"Den","Online":false,"TailscaleIPs":[address(3)]}
            }}))
            .unwrap()
        };
        let asked = |tracked: &Tracked, unasked: &[String]| -> Vec<String> {
            let observations = Observations::of(tracked_peers(tailnet(), tracked), 0, unasked);
            observations.nodes().map(str::to_owned).collect()
        };
        let nodes = |tracked: &Tracked| asked(tracked, &[]);
        assert_eq!(nodes(&Tracked::default()), ["a", "b"]);
        // A machine that refused this device a short while ago is left out of the pass.
        assert_eq!(asked(&Tracked::default(), &["a".into()]), ["b"]);
        let mut tracked = Tracked::default();
        for node in ["b", "c", "gone"] {
            let change = crate::tracked_devices::Change::Add {
                node: node.into(),
                name: "Synthetic".into(),
            };
            tracked.apply(&change).unwrap();
        }
        assert_eq!(nodes(&tracked), ["b"]);
    }

    #[tokio::test(start_paused = true)]
    async fn bounded_batch_advances_cursor_past_blackholed_peers() {
        let mut observations = Observations {
            targets: (0..12)
                .map(|id| {
                    let node = id.to_string();
                    (target(node.clone()), node, "Synthetic".into())
                })
                .collect(),
            tasks: tokio::task::JoinSet::new(),
            deadline: tokio::time::Instant::now() + LISTEN_BUDGET,
            total: 12,
        };
        assert_eq!(observations.nodes().count(), 12);
        let start = tokio::time::Instant::now();
        let mut cursor = 0;
        let mut completed = Vec::new();
        loop {
            match observations
                .next(&mut cursor, |_, _| std::future::pending())
                .await
            {
                Observation::Complete(completion) => {
                    assert!(completion.available.is_none());
                    completed.push(completion.node);
                }
                Observation::Pending => (),
                Observation::Finished => break,
            }
        }
        completed.sort();
        assert_eq!(completed, ["0", "1", "2", "3"]);
        assert_eq!(tokio::time::Instant::now() - start, LISTEN_BUDGET);
        assert_eq!(cursor, 8);
        assert_eq!(observations.targets.front().unwrap().1, "8");
    }

    /// What a pass reports of its one machine when the probe of it ends in `error`.
    async fn completion_after(error: SessionError) -> ProbeCompletion {
        let mut observations = Observations {
            targets: [(
                target("not_hosting".into()),
                "not_hosting".into(),
                "Synthetic".into(),
            )]
            .into(),
            tasks: tokio::task::JoinSet::new(),
            deadline: tokio::time::Instant::now() + LISTEN_BUDGET,
            total: 1,
        };
        let mut cursor = 0;
        loop {
            match observations
                .next(&mut cursor, |_, _| async move { Err(error) })
                .await
            {
                Observation::Complete(completion) => return completion,
                Observation::Pending => (),
                Observation::Finished => panic!("failed probe completion was discarded"),
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn failed_probe_reports_completion_separately_from_an_unfinished_probe() {
        let completion = completion_after(SessionError::Io).await;
        assert_eq!(completion.node, "not_hosting");
        assert!(completion.available.is_none() && !completion.is_refused);
        // A host that refuses this device answered, and a pass says so.
        let refused = completion_after(SessionError::NotPermitted).await;
        assert!(refused.available.is_none() && refused.is_refused);
    }

    #[test]
    fn a_host_that_refused_is_left_unasked_for_five_minutes_and_then_asked_again() {
        let start = Instant::now();
        let mut refusing = Refusing::default();
        refusing.note("b", start);
        let later = start + REFUSAL_PAUSE - Duration::from_secs(1);
        assert_eq!(refusing.unasked(later), ["b"]);
        assert!(refusing.unasked(start + REFUSAL_PAUSE).is_empty());
        assert_eq!(REFUSAL_PAUSE, Duration::from_secs(300));
    }
}
