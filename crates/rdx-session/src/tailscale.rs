use std::{
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use serde::Deserialize;
use tokio::time::{timeout_at, Instant};

use crate::{
    access::{Capability, DeviceOs, PeerStanding, PeerView},
    peer_name, Error, NodeId,
};
use local::{LocalTailscale, NoAnswer, Peers, Proto, Subject};

/// The macOS app's `Tailscale` binary is both its GUI and its CLI and guesses
/// which one to be from terminal variables such as `TERM`. A host started at
/// sign-in has none, so without this the binary starts its GUI and prints no
/// status. The CLIs on other platforms ignore the variable.
const CLI_MODE: (&str, &str) = ("TAILSCALE_BE_CLI", "1");

mod api;
pub mod local;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod lookup;
#[cfg(target_os = "windows")]
#[path = "tailscale/lookup_windows.rs"]
mod lookup;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub use lookup::TailscaleRefusal;

/// The `tailscale` program RDX asks on this computer. One rule finds it for all of RDX: for
/// a host, which asks it who connects, and for every command and the interface, which ask
/// it what they show. It looks in fixed places only, never on the search path and at
/// nothing the environment names, so nothing here speaks of a Tailscale that the host on
/// the same computer does not go by. Only the rule makes one, only the one lookup of the
/// local Tailscale ([`local::find`]) asks the rule, and the program is started only as
/// [`TailscaleProgram::command`] starts it, by the command-line backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TailscaleProgram(PathBuf);

/// Why the rule gives no program to ask.
#[derive(Debug, PartialEq, Eq)]
pub enum NoTailscale {
    /// None is installed where RDX looks for one.
    NotFound,
    /// One is installed there and is not asked, because another account could replace it.
    /// macOS, Linux and Windows judge a program that they found; Linux trusts no group.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    Refused(TailscaleRefusal),
}

impl NoTailscale {
    /// The line a host says of the program it found and does not ask, which names the
    /// program and what is wrong with it. None where no program was found.
    pub fn refusal(&self) -> Option<String> {
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        if let Self::Refused(refusal) = self {
            return Some(refusal.to_string());
        }
        None
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
impl From<Option<TailscaleRefusal>> for NoTailscale {
    fn from(refused: Option<TailscaleRefusal>) -> Self {
        refused.map_or(Self::NotFound, Self::Refused)
    }
}

impl TailscaleProgram {
    /// The program to ask now. A caller that asks again later looks again: a program can be
    /// installed, removed or corrected while RDX runs.
    pub(crate) fn find() -> Result<Self, NoTailscale> {
        let installed = installed()?.into_iter().map(Self).collect();
        running_first(installed, api::LOOKUP_WAIT).ok_or(NoTailscale::NotFound)
    }

    /// What the daemon this program talks to says to the lookup's one question, a `status`
    /// within the lookup's `wait`. The question admits nobody, and its answer is not kept.
    fn probe(&self, wait: Duration) -> Probe {
        let asked = local::cli::CliTailscale::within(self.clone(), wait);
        let answered = api::at_lookup(wait, async move {
            let status = asked.status(Peers::Omitted).await.ok()?;
            serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(status.as_bytes())
                .ok()
        });
        let Some(status) = answered.flatten() else {
            return Probe::Silent;
        };
        let state = status
            .get("BackendState")
            .and_then(serde_json::Value::as_str);
        if state == Some("Running") {
            Probe::Running
        } else {
            Probe::Answers
        }
    }
}

/// What a program's daemon said of itself when the lookup asked.
enum Probe {
    /// It gave no JSON object in time: a daemon that is not running.
    Silent,
    /// It answered and does not say that it runs, such as one that is signed out.
    Answers,
    /// It says that it runs.
    Running,
}

/// The programs the lookup may ask on this computer, in the order of its places. None where
/// none is installed. macOS, Linux and Windows judge who could have replaced a program before
/// they take one.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn installed() -> Result<Vec<PathBuf>, NoTailscale> {
    lookup::find().map_err(NoTailscale::from)
}

/// The platforms that have neither lookup, such as iOS, where the viewer core builds and a
/// host role cannot be built. They keep the two places an earlier build looked at, first file
/// only, and judge nothing. No such computer has a `tailscale` there today.
#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn installed() -> Result<Vec<PathBuf>, NoTailscale> {
    let candidates = [
        PathBuf::from("/usr/bin/tailscale"),
        PathBuf::from("/usr/local/bin/tailscale"),
    ];
    let found = candidates.into_iter().find(|path| path.is_file());
    Ok(found.into_iter().collect())
}

/// Which of the programs the lookup gave is asked: of several, the first whose daemon says
/// that it runs, so that on a computer with two Tailscales the one that runs is asked; where
/// none says so, the first that answers at all; and where none answers, the first, which is
/// then asked as it would have been alone. One alone is taken without a question. None where
/// the lookup gave none. Each is asked within `wait`, which for the lookup is
/// [`api::LOOKUP_WAIT`].
fn running_first(mut installed: Vec<TailscaleProgram>, wait: Duration) -> Option<TailscaleProgram> {
    if installed.len() < 2 {
        return installed.into_iter().next();
    }
    let mut chosen = 0;
    let mut has_answer = false;
    for (index, program) in installed.iter().enumerate() {
        match program.probe(wait) {
            Probe::Running => {
                chosen = index;
                break;
            }
            Probe::Answers if !has_answer => (chosen, has_answer) = (index, true),
            Probe::Answers | Probe::Silent => (),
        }
    }
    Some(installed.swap_remove(chosen))
}

impl TailscaleProgram {
    /// A command that asks the program as a command-line tool. The caller adds the question
    /// and bounds the wait.
    pub(crate) fn command(&self) -> std::process::Command {
        // The program is a console program, and the app that asks has no console: on Windows
        // it would show a window of its own, and take the keyboard focus, at every question.
        #[cfg(target_os = "windows")]
        let mut command = rdx_windows_lifetime::windowless_command(&self.0);
        #[cfg(not(target_os = "windows"))]
        let mut command = std::process::Command::new(&self.0);
        command.env(CLI_MODE.0, CLI_MODE.1);
        command
    }
}

impl dyn LocalTailscale {
    /// What the local Tailscale says of the device at each of `addresses`, in their order:
    /// the question admission puts about a node, put about four of them at a time and about
    /// all of them within `budget`. None for an address it gave no answer about by then,
    /// also where the budget left no time to ask.
    pub async fn whois_each(&self, addresses: &[IpAddr], budget: Duration) -> Vec<Option<Vec<u8>>> {
        let until = Instant::now() + budget;
        let next = AtomicUsize::new(0);
        let ask = || ask_in_turn(self, addresses, &next, until);
        let (first, second, third, fourth) = tokio::join!(ask(), ask(), ask(), ask());
        let mut said = vec![None; addresses.len()];
        for (index, answer) in [first, second, third, fourth].into_iter().flatten() {
            said[index] = answer;
        }
        said
    }
}

/// One of those that ask for `whois_each`: it takes the next address that
/// none of them has taken, until none is left. Each answer comes with the place of its
/// address, since those that ask end in no order.
async fn ask_in_turn(
    tailscale: &dyn LocalTailscale,
    addresses: &[IpAddr],
    next: &AtomicUsize,
    until: Instant,
) -> Vec<(usize, Option<Vec<u8>>)> {
    let mut answers = Vec::new();
    loop {
        let index = next.fetch_add(1, Ordering::Relaxed);
        let Some(ip) = addresses.get(index) else {
            return answers;
        };
        answers.push((index, whois_by(tailscale, *ip, until).await));
    }
}

/// What the local Tailscale says of the node at `ip`, waited for no longer than any
/// question and not past `until`. Once `until` has come nothing is asked. A question that
/// still waits at `until` is dropped there, which ends what the backend started for it.
async fn whois_by(tailscale: &dyn LocalTailscale, ip: IpAddr, until: Instant) -> Option<Vec<u8>> {
    if Instant::now() >= until {
        return None;
    }
    let asked = tailscale.whois(Proto::Tcp, Subject::Address(ip));
    let answer = timeout_at(until, asked).await.ok()?.ok()?;
    Some(answer.into_bytes())
}

/// The local Tailscale as admission asks it. It holds what the lookup found and judges what
/// that answers, without knowing which backend it is.
#[derive(Clone)]
pub(crate) struct Authority {
    tailscale: Arc<dyn LocalTailscale>,
}

pub(crate) struct LocalIdentity {
    pub node_id: String,
    pub user_id: u64,
    pub tagged: bool,
    pub addresses: Vec<IpAddr>,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct VerifiedConnection {
    pub local_node: String,
    pub remote_node: String,
}

/// What the local daemon said of a connection whose two ends it vouches for.
pub(crate) struct Verified {
    pub connection: VerifiedConnection,
    pub platform: Option<PeerPlatform>,
    pub peer: PeerView,
}

/// Why the two ends of a connection are not verified. A new connection is refused either
/// way. For one that is in use the two differ: the first is an answer, and the second is the
/// lack of one, which a local Tailscale that restarts or signs in again gives for a while.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unverified {
    /// The local Tailscale answered about the peer, and what it said does not show one of the
    /// owner's devices that may connect from that address.
    Peer,
    /// There is nothing to judge the peer by. The local Tailscale is not running, did not
    /// say that this computer is the owner's approved node, failed or ran out of time, or
    /// answered about the peer with something that cannot be read. Holds what a new
    /// connection is refused with.
    Unanswered(Error),
}

impl From<Error> for Unverified {
    fn from(error: Error) -> Self {
        Self::Unanswered(error)
    }
}

/// A backend that gives no answer says nothing of the peer.
impl From<NoAnswer> for Unverified {
    fn from(none: NoAnswer) -> Self {
        Self::Unanswered(none.into())
    }
}

impl From<Unverified> for Error {
    fn from(unverified: Unverified) -> Self {
        match unverified {
            Unverified::Peer => Self::Unauthorized,
            Unverified::Unanswered(error) => error,
        }
    }
}

/// A peer's self-reported operating system. It selects keyboard defaults only
/// and never participates in authorization.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PeerPlatform {
    Macos,
    Windows,
    Linux,
}

impl PeerPlatform {
    /// The platform this binary was built for, which a host reports to LAN viewers.
    pub const BUILD: Option<Self> = if cfg!(target_os = "macos") {
        Some(Self::Macos)
    } else if cfg!(target_os = "windows") {
        Some(Self::Windows)
    } else if cfg!(target_os = "linux") {
        Some(Self::Linux)
    } else {
        None
    };
}

/// Reads `Node.Hostinfo.OS` without affecting identity verification: anything
/// missing, malformed, or unrecognized is unknown.
pub(crate) fn reported_platform(whois: &[u8]) -> Option<PeerPlatform> {
    let value: serde_json::Value = serde_json::from_slice(whois).ok()?;
    match value.get("Node")?.get("Hostinfo")?.get("OS")?.as_str()? {
        "macOS" => Some(PeerPlatform::Macos),
        "windows" => Some(PeerPlatform::Windows),
        "linux" => Some(PeerPlatform::Linux),
        _ => None,
    }
}

impl Authority {
    #[cfg(test)]
    pub(crate) fn unavailable_fixture() -> Self {
        let program = TailscaleProgram(PathBuf::from("/rdx-fixture-no-daemon"));
        Self::asking(Arc::new(local::cli::CliTailscale::new(program)))
    }

    /// Admission as it asks `tailscale`.
    pub(crate) fn asking(tailscale: Arc<dyn LocalTailscale>) -> Self {
        Self { tailscale }
    }

    /// Admission asks what the one lookup gives, and is refused Tailscale where it gives
    /// nothing to ask, whether none was found or one was refused.
    pub(crate) async fn discover() -> Result<Self, Error> {
        Ok(Self::asking(Self::found().await?.into_local()))
    }

    /// [`Authority::discover`] for a host's listener, with which of the two it asks through.
    /// The listener keeps both for as long as it stays bound, and the next bind looks again.
    #[cfg(feature = "host")]
    pub(crate) async fn discover_with_source() -> Result<(Self, local::TailscaleSource), Error> {
        let found = Self::found().await?;
        let source = found.source();
        Ok((Self::asking(found.into_local()), source))
    }

    /// The one lookup, made away from the thread that asks. It reads folders and may wait
    /// up to a second for a daemon's answer to its one question, and the thread that asks
    /// serves connections and runs the watch over open sessions. A lookup that could not be
    /// run gives nothing to ask.
    async fn found() -> Result<local::TailscaleBackend, Error> {
        let looked = tokio::task::spawn_blocking(local::find).await;
        match looked {
            Ok(Ok(found)) => Ok(found),
            Ok(Err(_)) | Err(_) => Err(Error::DaemonUnavailable),
        }
    }

    /// Ticks from the local Tailscale that is asked here: each a reason to ask it again
    /// now, and nothing else.
    pub(crate) fn changes(&self) -> local::Changes {
        self.tailscale.changes()
    }

    /// How this computer reaches `node` now. Information only: nothing that admits or ends a
    /// connection reads it.
    pub(crate) async fn path(&self, node: &NodeId) -> Result<local::PeerPath, NoAnswer> {
        self.tailscale.path(node).await
    }

    /// This computer's status with the other devices in it.
    pub(crate) async fn status(&self) -> Result<Vec<u8>, Error> {
        let status = self.tailscale.status(Peers::Included).await?;
        Ok(status.into_bytes())
    }

    /// Who this computer is now, which only its own entry in the status says.
    pub(crate) async fn local(&self) -> Result<LocalIdentity, Error> {
        let status = self.tailscale.status(Peers::Omitted).await?;
        parse_local(status.as_bytes())
    }

    /// Verifies the two ends of a connection from its addresses alone, so that the same
    /// question can be put again for a connection that is already in use. The peer's
    /// reported platform and what it holds come from the same whois answer. It takes three
    /// questions, and the first that fails ends it: who this computer is now, whether its
    /// own node is the approved one at the local address, and who is at the peer's address.
    pub(crate) async fn verify_addresses(
        &self,
        local_ip: IpAddr,
        peer: SocketAddr,
    ) -> Result<Verified, Unverified> {
        if !usable_ip(local_ip) || !usable_ip(peer.ip()) {
            let _ = self.local().await?;
            return Err(Error::Unauthorized.into());
        }
        let (local, own, remote) = tokio::join!(
            self.local(),
            self.tailscale.whois(Proto::Tcp, Subject::Address(local_ip)),
            self.tailscale.whois(Proto::Tcp, Subject::Socket(peer)),
        );
        let local = local?;
        if !local.addresses.contains(&local_ip) {
            return Err(Error::Unauthorized.into());
        }
        let own = own?;
        let own = parse_node(
            own.as_bytes(),
            local_ip,
            local.user_id,
            local.tagged,
            Endpoint::Local,
        )?
        .node;
        if own.as_str() != local.node_id {
            return Err(Error::Unauthorized.into());
        }
        let remote = remote?;
        let peer = read_peer(remote.as_bytes(), peer.ip(), local.user_id, local.tagged)?;
        Ok(Verified {
            connection: VerifiedConnection {
                local_node: own.as_str().to_owned(),
                remote_node: peer.node.as_str().to_owned(),
            },
            platform: reported_platform(remote.as_bytes()),
            peer,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Status {
    backend_state: String,
    #[serde(rename = "Self")]
    this: StatusNode,
}

#[derive(Deserialize)]
struct StatusNode {
    #[serde(rename = "ID")]
    id: String,
    #[serde(rename = "UserID")]
    user: u64,
    #[serde(rename = "TailscaleIPs")]
    addresses: Vec<IpAddr>,
    #[serde(rename = "Tags")]
    tags: Option<Vec<String>>,
    #[serde(rename = "MachineAuthorized")]
    machine_authorized: Option<bool>,
    #[serde(default, rename = "Expired")]
    expired: bool,
    #[serde(default, rename = "Sharer")]
    sharer: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Whois {
    node: Node,
    user_profile: UserProfile,
    /// What the node may do toward this one. Read as it comes, so that its shape can never
    /// fail an identity check: [`Capability::of`] makes of it what it can.
    #[serde(default)]
    cap_map: serde_json::Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Node {
    #[serde(rename = "StableID")]
    stable_id: String,
    user: u64,
    addresses: Vec<String>,
    tags: Option<Vec<String>>,
    machine_authorized: Option<bool>,
    #[serde(default)]
    sharer: u64,
    #[serde(default)]
    expired: bool,
    /// The node's DNS name and the name Tailscale shows for it, for a person to read. Read
    /// as they come, for the same reason as `CapMap`.
    #[serde(default)]
    name: serde_json::Value,
    #[serde(default)]
    computed_name: serde_json::Value,
}

#[derive(Deserialize)]
struct UserProfile {
    #[serde(rename = "ID")]
    id: u64,
    #[serde(default, rename = "LoginName")]
    login_name: Option<String>,
}

const TAGGED_DEVICES_LOGIN: &str = "tagged-devices";

fn valid_id(id: &str) -> bool {
    crate::NodeId::try_from(id.to_owned()).is_ok()
}

fn usable_ip(ip: IpAddr) -> bool {
    !ip.is_unspecified()
        && !ip.is_loopback()
        && !ip.is_multicast()
        && !matches!(ip, IpAddr::V4(v4) if v4.is_broadcast())
}

fn parse_local(bytes: &[u8]) -> Result<LocalIdentity, Error> {
    let status: Status = serde_json::from_slice(bytes).map_err(|_| Error::Unauthorized)?;
    let node = status.this;
    let tags = node.tags.unwrap_or_default();
    let tagged = !tags.is_empty();
    if status.backend_state != "Running"
        || !valid_id(&node.id)
        || (!tagged && node.user == 0)
        || (tagged && tags.iter().any(|tag| tag.trim().is_empty()))
        || node.machine_authorized == Some(false)
        || node.expired
        || node.sharer != 0
        || node.addresses.is_empty()
        || !node.addresses.iter().all(|ip| usable_ip(*ip))
    {
        return Err(Error::Unauthorized);
    }
    Ok(LocalIdentity {
        node_id: node.id,
        user_id: node.user,
        tagged,
        addresses: node.addresses,
    })
}

enum Endpoint {
    Local,
    Peer,
}

fn own_addresses(node: &Node) -> Vec<IpAddr> {
    let whole = |entry: &String| {
        let (address, prefix) = entry.split_once('/')?;
        let address: IpAddr = address.parse().ok()?;
        (prefix == if address.is_ipv4() { "32" } else { "128" }).then_some(address)
    };
    node.addresses.iter().filter_map(whole).collect()
}

fn classify_node(
    whois: &Whois,
    ip: IpAddr,
    local_owner: u64,
    local_tagged: bool,
    endpoint: Endpoint,
) -> Option<PeerStanding> {
    let node = &whois.node;
    if !usable_ip(ip)
        || !valid_id(&node.stable_id)
        || node.user != whois.user_profile.id
        || match endpoint {
            Endpoint::Local => node.machine_authorized != Some(true),
            Endpoint::Peer => node.machine_authorized == Some(false),
        }
        || node.expired
        || node.sharer != 0
        || !own_addresses(node).contains(&ip)
    {
        return None;
    }
    let node_tags = node.tags.as_deref().unwrap_or(&[]);
    if node_tags.iter().any(|tag| tag.trim().is_empty()) {
        return None;
    }
    let node_tagged = !node_tags.is_empty();
    let is_tagged_login = whois.user_profile.login_name.as_deref() == Some(TAGGED_DEVICES_LOGIN);
    match endpoint {
        Endpoint::Local => {
            if node_tagged != local_tagged {
                return None;
            }
            if node_tagged {
                if !is_tagged_login || node.user != local_owner {
                    return None;
                }
                Some(PeerStanding::Delegated)
            } else {
                if local_owner == 0 || node.user != local_owner || is_tagged_login {
                    return None;
                }
                Some(PeerStanding::SameOwnerUntagged)
            }
        }
        Endpoint::Peer => {
            if node_tagged {
                if !is_tagged_login {
                    return None;
                }
                Some(PeerStanding::Delegated)
            } else {
                if node.user == 0 || is_tagged_login {
                    return None;
                }
                if !local_tagged && local_owner != 0 && node.user == local_owner {
                    Some(PeerStanding::SameOwnerUntagged)
                } else {
                    Some(PeerStanding::Delegated)
                }
            }
        }
    }
}

fn shown_name(node: &Node) -> Option<String> {
    let label = node.name.as_str().and_then(|name| name.split('.').next());
    let candidates = [node.computed_name.as_str(), label];
    candidates.into_iter().flatten().find_map(peer_name::shape)
}

fn shown(
    whois: Whois,
    ip: IpAddr,
    local_owner: u64,
    local_tagged: bool,
    endpoint: Endpoint,
) -> Option<PeerView> {
    let standing = classify_node(&whois, ip, local_owner, local_tagged, endpoint)?;
    Some(PeerView {
        name: shown_name(&whois.node),
        addresses: own_addresses(&whois.node),
        capability: Capability::of_for_standing(&whois.cap_map, standing),
        standing,
        node: NodeId::try_from(whois.node.stable_id).ok()?,
        os: None,
    })
}

fn reported_os(whois: &[u8]) -> Option<DeviceOs> {
    let value: serde_json::Value = serde_json::from_slice(whois).ok()?;
    let reported = value.get("Node")?.get("Hostinfo")?.get("OS")?.as_str()?;
    DeviceOs::of_reported(reported)
}

fn parse_node(
    bytes: &[u8],
    ip: IpAddr,
    local_owner: u64,
    local_tagged: bool,
    endpoint: Endpoint,
) -> Result<PeerView, Error> {
    let whois: Whois = serde_json::from_slice(bytes).map_err(|_| Error::Unauthorized)?;
    let peer = shown(whois, ip, local_owner, local_tagged, endpoint).ok_or(Error::Unauthorized)?;
    Ok(PeerView {
        os: reported_os(bytes),
        ..peer
    })
}

fn read_peer(
    bytes: &[u8],
    ip: IpAddr,
    local_owner: u64,
    local_tagged: bool,
) -> Result<PeerView, Unverified> {
    let whois: Whois = serde_json::from_slice(bytes).map_err(|_| Error::Unauthorized)?;
    let peer =
        shown(whois, ip, local_owner, local_tagged, Endpoint::Peer).ok_or(Unverified::Peer)?;
    Ok(PeerView {
        os: reported_os(bytes),
        ..peer
    })
}

pub(crate) fn parse_peer(whois: &[u8], ip: IpAddr, owner: u64) -> Result<PeerView, Error> {
    let peer = parse_node(whois, ip, owner, false, Endpoint::Peer)?;
    if peer.standing != PeerStanding::SameOwnerUntagged {
        return Err(Error::Unauthorized);
    }
    Ok(peer)
}

pub(crate) fn parse_peer_with_standing(
    whois: &[u8],
    ip: IpAddr,
    owner: u64,
    local_tagged: bool,
) -> Result<PeerView, Error> {
    parse_node(whois, ip, owner, local_tagged, Endpoint::Peer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::CAPABILITY;
    #[cfg(unix)]
    use local::{cli::CliTailscale, DEADLINE};
    use serde_json::{json, Value};
    #[cfg(unix)]
    use std::process::Stdio;
    #[cfg(unix)]
    use tokio::{process::Command, time::timeout};

    /// A new folder of the test's own under the temporary folder, which the test removes.
    #[cfg(unix)]
    fn scratch(label: &str) -> PathBuf {
        let mut random = [0; 16];
        getrandom::getrandom(&mut random).unwrap();
        let name = format!("{label}-{:x}", u128::from_ne_bytes(random));
        let directory = std::env::temp_dir().join(name);
        std::fs::create_dir(&directory).unwrap();
        directory
    }

    /// A wait that no question of these tests comes to, however loaded the computer that
    /// runs them is. A test that uses it is about which answer comes back and not about
    /// when: starting a process can take longer than a question may, and the tests about a
    /// question's time keep the real deadlines.
    #[cfg(unix)]
    const PATIENT: Duration = Duration::from_secs(60);

    /// The command-line backend asking a stand-in `tailscale` in `directory` that does what
    /// `script` says, each question within `deadline`. A shell writes it: a file that this
    /// process wrote can still be open for writing in a child another test started at that
    /// moment, and Linux starts no file that is.
    #[cfg(unix)]
    fn stand_in(
        directory: &std::path::Path,
        script: &str,
        deadline: Duration,
    ) -> Arc<dyn LocalTailscale> {
        let program = written(&directory.join("tailscale"), script);
        Arc::new(CliTailscale::within(program, deadline))
    }

    /// A stand-in program at `path` that does what `script` says, written as [`stand_in`]
    /// writes one.
    #[cfg(unix)]
    fn written(path: &std::path::Path, script: &str) -> TailscaleProgram {
        let write = "printf '%s' \"$1\" > \"$2\" && chmod 700 \"$2\"";
        let written = std::process::Command::new("/bin/sh")
            .args(["-c", write, "rdx-stand-in", script])
            .arg(path)
            .status()
            .unwrap();
        assert!(written.success());
        TailscaleProgram(path.to_owned())
    }

    /// With two Tailscales on one computer, the one whose daemon runs is asked: of the
    /// programs the lookup gave, in its order, the first whose `status` says the daemon is
    /// running, and where none says so the first that answers with a JSON object at all, such
    /// as a daemon that is signed out. One whose daemon is not running fails the question,
    /// and so does one that prints no object. Where none answers the first is kept, as it
    /// would have been alone, and one alone is taken without being started. Each is asked
    /// within a wait that no start comes to, so that what is chosen does not depend on how
    /// fast this computer starts a process.
    #[cfg(unix)]
    #[test]
    fn of_several_programs_the_first_whose_daemon_runs_is_asked() {
        const MARK: &str = "#!/bin/sh\n: > \"$0.ran\"\n";
        let directory = scratch("rdx-running-first");
        let program =
            |name: &str, does: &str| written(&directory.join(name), &(MARK.to_owned() + does));
        let stopped = program("stopped", "exit 1\n");
        let garbled = program("garbled", "echo 'not running'\n");
        let signed_out = program("signed-out", "echo '{\"BackendState\":\"NeedsLogin\"}'\n");
        let running = program("running", "echo '{\"BackendState\":\"Running\"}'\n");
        let after = program("after", "echo '{\"BackendState\":\"Running\"}'\n");
        let ran = |program: &TailscaleProgram| {
            let mut mark = program.0.clone().into_os_string();
            mark.push(".ran");
            PathBuf::from(mark).exists()
        };
        let all = vec![
            stopped.clone(),
            garbled.clone(),
            signed_out.clone(),
            running.clone(),
            after.clone(),
        ];
        assert_eq!(running_first(all, PATIENT), Some(running.clone()));
        assert!(ran(&stopped) && ran(&garbled) && ran(&signed_out) && ran(&running));
        assert!(
            !ran(&after),
            "a program after the one that runs was started"
        );
        let none_runs = vec![stopped.clone(), signed_out.clone(), garbled.clone()];
        assert_eq!(running_first(none_runs, PATIENT), Some(signed_out));
        let none_answers = vec![stopped.clone(), garbled];
        assert_eq!(running_first(none_answers, PATIENT), Some(stopped));
        let alone = program("alone", "exit 1\n");
        assert_eq!(
            running_first(vec![alone.clone()], PATIENT),
            Some(alone.clone())
        );
        assert!(!ran(&alone), "a program alone was started");
        assert_eq!(running_first(Vec::new(), PATIENT), None);
        std::fs::remove_dir_all(directory).unwrap();
    }

    /// What the stand-in of the two tests below does: it answers with the question it was
    /// asked, fails for one address, and gives no answer about those of another network.
    #[cfg(unix)]
    const ASKED: &str = "#!/bin/sh\ncase \"$4\" in\n198.51.100.*) exec /bin/sleep 30 ;;\n192.0.2.5) exit 1 ;;\nesac\nprintf '%s %s %s %s' \"$1\" \"$2\" \"$3\" \"$4\"\n";

    /// The addresses of `network` that end in each of `last`.
    #[cfg(unix)]
    fn on(network: &str, last: std::ops::RangeInclusive<u8>) -> Vec<IpAddr> {
        let address = |last| format!("{network}.{last}").parse().unwrap();
        last.map(address).collect()
    }

    /// A status that only this computer's own entry is read from asks the program to leave
    /// the other devices out, and one that reads them asks for all of it. On a large
    /// tailnet the whole list is larger than an answer may be, and every bind, admission and
    /// re-check reads the status without it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_status_without_the_other_devices_asks_the_program_to_leave_them_out() {
        let directory = scratch("rdx-status-peers");
        let program = stand_in(&directory, "#!/bin/sh\nprintf '%s' \"$*\"\n", PATIENT);
        let omitted = program.status(Peers::Omitted).await.unwrap();
        assert_eq!(omitted.as_bytes(), b"status --json --peers=false");
        let included = program.status(Peers::Included).await.unwrap();
        assert_eq!(included.as_bytes(), b"status --json");
        std::fs::remove_dir_all(directory).unwrap();
    }

    /// The devices of an access view are asked about a few at a time, and their answers
    /// come back in no order: each has to come back in the place of its address, or the
    /// view would hold a device to an answer about another one and show it as unknown. The
    /// question is the one admission puts about a node, and an address the program fails
    /// for has no answer. The budget and each question's deadline are ones that no run comes
    /// to, so how long this computer takes to start nine processes decides nothing here.
    #[cfg(unix)]
    #[tokio::test]
    async fn each_address_gets_the_answer_about_it() {
        let directory = scratch("rdx-whois-each");
        let program = stand_in(&directory, ASKED, PATIENT);
        let addresses = on("192.0.2", 1..=9);
        let said = program.whois_each(&addresses, PATIENT).await;
        let said: Vec<Option<String>> = said
            .into_iter()
            .map(|answer| answer.map(|bytes| String::from_utf8(bytes).unwrap()))
            .collect();
        let expected = |(index, ip): (usize, &IpAddr)| {
            let is_answered = index != 4;
            is_answered.then(|| format!("whois --json --proto=tcp {ip}"))
        };
        let expected: Vec<Option<String>> = addresses.iter().enumerate().map(expected).collect();
        assert_eq!(said, expected);
        std::fs::remove_dir_all(directory).unwrap();
    }

    /// An address whose turn comes after the budget has no answer, though the program
    /// would answer about it: here the budget is spent before the first turn. And a
    /// question that still waits when the budget ends, ends with it, where one that gets
    /// no answer lasts as long as any may. Neither half has an address wait behind
    /// stand-ins that are to stay silent until the budget ends: one that ended before it,
    /// which a test cannot rule out, let the address behind it be asked in time.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_address_whose_turn_comes_after_the_budget_gets_no_answer() {
        let directory = scratch("rdx-whois-budget");
        let program = stand_in(&directory, ASKED, DEADLINE);
        let answered = on("192.0.2", 1..=4);
        let said = program.whois_each(&answered, Duration::ZERO).await;
        assert_eq!(said, vec![None; answered.len()]);
        let silent = on("198.51.100", 1..=1);
        let asked = Instant::now();
        let budget = Duration::from_millis(500);
        let said = program.whois_each(&silent, budget).await;
        let took = asked.elapsed();
        assert_eq!(said, [None]);
        assert!(took < DEADLINE, "{took:?}");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelled_daemon_query_terminates_its_owned_process() {
        let directory = scratch("rdx-query-cancel");
        let pid_file = directory.join("child.pid");
        let backend = CliTailscale::new(TailscaleProgram(PathBuf::from("/bin/sh")));
        let owned_pid_file = pid_file.clone();
        let query = tokio::spawn(async move {
            backend
                .query(&[
                    "-c",
                    "printf '%s' \"$$\" > \"$1\"; exec /bin/sleep 30",
                    "rdx-query-fixture",
                    owned_pid_file.to_str().unwrap(),
                ])
                .await
        });
        let pid = timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(value) = std::fs::read_to_string(&pid_file) {
                    if let Ok(pid) = value.parse::<u32>() {
                        break pid;
                    }
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        query.abort();
        assert!(query.await.unwrap_err().is_cancelled());
        let pid = pid.expect("owned daemon fixture did not start");
        timeout(Duration::from_secs(2), async {
            loop {
                let alive = Command::new("/bin/kill")
                    .args(["-0", &pid.to_string()])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .await
                    .unwrap()
                    .success();
                if !alive {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("cancelled daemon fixture remained alive");
        std::fs::remove_dir_all(directory).unwrap();
    }

    /// A host started by launchd inherits no terminal variables. The macOS
    /// app binary then starts its GUI instead of answering, so every query
    /// must ask for CLI mode itself. The commands and the interface start the
    /// program through the same command.
    #[cfg(unix)]
    #[tokio::test]
    async fn queries_ask_for_cli_mode_without_a_terminal_environment() {
        let backend = CliTailscale::new(TailscaleProgram(PathBuf::from("/bin/sh")));
        let output = backend
            .query(&["-c", "printf '%s' \"${TAILSCALE_BE_CLI-unset}\""])
            .await
            .unwrap();
        assert_eq!(output, b"1");
    }

    /// A program that never answers is given up at the deadline as no answer in time, and
    /// the wait for it ends there: a host asks from the thread that serves its connections,
    /// and a command that lists devices waits for nothing longer.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_question_that_gets_no_answer_ends_at_its_deadline() {
        let backend = CliTailscale::new(TailscaleProgram(PathBuf::from("/bin/sleep")));
        let asked = Instant::now();
        assert_eq!(backend.query(&["30"]).await, Err(NoAnswer::IdentityTimeout));
        let took = asked.elapsed();
        assert!(took < DEADLINE + Duration::from_secs(2), "{took:?}");
    }

    /// The table's stand-in for the command-line backend: a `tailscale` that prints each of
    /// the three answers for exactly the command that asks for it, and fails for any other.
    /// So the table also holds the backend to the commands themselves, which the real
    /// program reads and nothing else here checks. No row is about time, so each question
    /// may take as long as a loaded computer needs to start the stand-in.
    #[cfg(unix)]
    struct Script {
        directory: PathBuf,
        made: usize,
    }

    #[cfg(unix)]
    impl local::table::Driver for Script {
        async fn backend(&mut self, said: &local::table::StandIn) -> Arc<dyn LocalTailscale> {
            self.made += 1;
            let directory = self.directory.join(self.made.to_string());
            std::fs::create_dir(&directory).unwrap();
            // With no answer about the peer there is no file to print, and the command for
            // it fails as the real program does for an address it knows no node at.
            let answers = [
                ("status", Some(&said.status)),
                ("own", Some(&said.own)),
                ("remote", said.remote.as_ref()),
            ];
            for (name, answer) in answers {
                if let Some(answer) = answer {
                    std::fs::write(directory.join(name), answer).unwrap();
                }
            }
            let answer = |question: String, name: &str| {
                format!("'{question}') exec /bin/cat \"${{0%/*}}/{name}\" ;;\n")
            };
            let mut script = "#!/bin/sh\ncase \"$*\" in\n".to_owned();
            script += &answer("status --json".to_owned(), "status");
            script += &answer("status --json --peers=false".to_owned(), "status");
            script += &answer(format!("whois --json --proto=tcp {}", said.local), "own");
            script += &answer(format!("whois --json --proto=tcp {}", said.peer), "remote");
            script += "esac\nexit 1\n";
            stand_in(&directory, &script, PATIENT)
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_command_line_backend_gives_admission_what_the_program_said() {
        let directory = scratch("rdx-backend-table");
        let mut script = Script {
            directory: directory.clone(),
            made: 0,
        };
        local::table::run(&mut script).await;
        std::fs::remove_dir_all(directory).unwrap();
    }

    /// The command-line backend gives no ticks, and starts no process to learn of changes:
    /// a host that asks through the command looks again by its own clock alone.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_command_line_backend_gives_no_ticks_and_starts_nothing_for_them() {
        const COUNTING: &str = "#!/bin/sh\necho run >> \"${0%/*}/runs\"\necho '{'\n";
        let directory = scratch("rdx-no-ticks");
        let backend = stand_in(&directory, COUNTING, DEADLINE);
        let mut changes = backend.changes();
        let ticked = timeout(Duration::from_millis(500), changes.changed()).await;
        assert!(ticked.is_err());
        assert!(!directory.join("runs").exists(), "the program was started");
        std::fs::remove_dir_all(directory).unwrap();
    }

    fn fixture() -> Value {
        json!({"Node": {"StableID":"node-synthetic", "User":7, "Addresses":["192.0.2.1/32"],
            "MachineAuthorized":true}, "UserProfile":{"ID":7}})
    }

    fn peer(value: &Value) -> Result<PeerView, Error> {
        parse_peer(
            &serde_json::to_vec(value).unwrap(),
            "192.0.2.1".parse().unwrap(),
            7,
        )
    }

    fn accepted(value: &Value) -> bool {
        peer(value).is_ok()
    }

    #[test]
    fn the_capability_is_full_only_under_the_exact_key_with_nothing_that_narrows_it() {
        let held = |value: Value| Some(json!({ CAPABILITY: value }));
        for (cap_map, expected) in [
            (None, Capability::Absent),
            (Some(Value::Null), Capability::Absent),
            (Some(json!({})), Capability::Absent),
            (
                Some(json!({"getrdx.io/cap/rdx-next": [], "GETRDX.IO/cap/rdx": []})),
                Capability::Absent,
            ),
            (held(Value::Null), Capability::LegacyFull),
            (held(json!([])), Capability::LegacyFull),
            (held(json!([{}])), Capability::LegacyFull),
            (held(json!([{}, {}])), Capability::LegacyFull),
            (held(json!([{"x": 1}])), Capability::NotUnderstood),
            (held(json!([{}, {"x": 1}])), Capability::NotUnderstood),
            (held(json!([1])), Capability::NotUnderstood),
            (held(json!([null])), Capability::NotUnderstood),
            (held(json!({})), Capability::NotUnderstood),
            (held(json!("yes")), Capability::NotUnderstood),
            (Some(json!([])), Capability::NotUnderstood),
        ] {
            let mut fixture = fixture();
            if let Some(cap_map) = &cap_map {
                fixture["CapMap"] = cap_map.clone();
            }
            let capability = peer(&fixture).map(|peer| peer.capability);
            assert_eq!(capability, Ok(expected), "{cap_map:?}");
        }
    }

    #[test]
    fn a_device_is_named_as_tailscale_shows_it_and_its_names_never_decide() {
        let dns = json!("synthetic-host.example.ts.net.");
        for (shown, dns, expected) in [
            (json!("Synthetic host"), dns.clone(), Some("Synthetic host")),
            (Value::Null, dns.clone(), Some("synthetic-host")),
            (json!(""), dns.clone(), Some("synthetic-host")),
            (
                json!("Synthetic\u{202e} host\n"),
                dns,
                Some("Synthetic host"),
            ),
            (json!(7), json!(["synthetic-host"]), None),
            (json!("\u{200b}"), json!(""), None),
        ] {
            let mut fixture = fixture();
            fixture["Node"]["ComputedName"] = shown.clone();
            fixture["Node"]["Name"] = dns;
            let name = peer(&fixture).map(|peer| peer.name);
            assert_eq!(name, Ok(expected.map(str::to_owned)), "{shown}");
        }
    }

    #[test]
    fn a_devices_addresses_are_its_whole_ones_and_not_its_routes() {
        let mut fixture = fixture();
        fixture["Node"]["Addresses"] = json!([
            "192.0.2.1/32",
            "2001:db8::1/128",
            "198.51.100.0/24",
            "192.0.2.9"
        ]);
        let addresses = peer(&fixture).map(|peer| peer.addresses);
        let whole: Vec<IpAddr> = vec!["192.0.2.1".parse().unwrap(), "2001:db8::1".parse().unwrap()];
        assert_eq!(addresses, Ok(whole));
    }

    #[test]
    fn accepts_exact_owned_untagged_node() {
        assert!(accepted(&fixture()));
    }

    #[test]
    fn peer_whois_omits_machine_approval_but_local_requires_it() {
        let mut fixture = fixture();
        fixture["Node"]
            .as_object_mut()
            .unwrap()
            .remove("MachineAuthorized");
        assert!(accepted(&fixture));
        let ip = "192.0.2.1".parse().unwrap();
        let bytes = serde_json::to_vec(&fixture).unwrap();
        assert!(parse_node(&bytes, ip, 7, false, Endpoint::Local).is_err());
        fixture["Node"]["MachineAuthorized"] = json!(true);
        let bytes = serde_json::to_vec(&fixture).unwrap();
        assert!(parse_node(&bytes, ip, 7, false, Endpoint::Local).is_ok());
        fixture["Node"]["MachineAuthorized"] = json!(false);
        assert!(!accepted(&fixture));
    }

    /// Every variant holds the capability, which must rescue none of them.
    #[test]
    fn rejects_unauthorized_identity_variants() {
        let granted = || {
            let mut fixture = fixture();
            fixture["CapMap"] = json!({ CAPABILITY: [] });
            fixture
        };
        let capability = peer(&granted()).map(|peer| peer.capability);
        assert_eq!(capability, Ok(Capability::LegacyFull));
        for (key, value) in [
            ("StableID", json!("")),
            ("User", json!(8)),
            ("Tags", json!(["tag:server"])),
            ("MachineAuthorized", json!(false)),
            ("Sharer", json!(8)),
            ("Expired", json!(true)),
            ("Addresses", json!(["192.0.2.0/24"])),
        ] {
            let mut fixture = granted();
            fixture["Node"][key] = value;
            assert!(!accepted(&fixture), "accepted invalid {key}");
        }
        for key in ["StableID", "User", "Addresses"] {
            let mut fixture = granted();
            fixture["Node"].as_object_mut().unwrap().remove(key);
            assert!(!accepted(&fixture), "accepted missing {key}");
        }
        let mut fixture = granted();
        fixture["UserProfile"]["ID"] = json!(8);
        assert!(!accepted(&fixture));
        // An address that the node only routes is not its own. Nothing else is wrong here.
        let mut fixture = granted();
        fixture["Node"]["AllowedIPs"] = json!(["192.0.2.1/32"]);
        fixture["Node"]["Addresses"] = json!([]);
        assert!(!accepted(&fixture));
    }

    /// A connection that is in use ends at once on an answer about its peer that fails an
    /// identity check, and only after several in a row on one that cannot be read.
    #[test]
    fn a_peer_that_fails_identity_is_told_apart_from_an_answer_that_cannot_be_read() {
        let told = |bytes: &[u8]| {
            read_peer(bytes, "192.0.2.1".parse().unwrap(), 7, false).map(|peer| peer.capability)
        };
        let answered = |value: &Value| told(&serde_json::to_vec(value).unwrap());
        assert_eq!(answered(&fixture()), Ok(Capability::Absent));
        for (key, value) in [
            ("Tags", json!(["tag:server"])),
            ("User", json!(8)),
            ("Expired", json!(true)),
            ("StableID", json!("")),
        ] {
            let mut fixture = fixture();
            fixture["Node"][key] = value;
            assert_eq!(answered(&fixture), Err(Unverified::Peer), "{key}");
        }
        let mut cut = fixture();
        cut["Node"].as_object_mut().unwrap().remove("User");
        for unreadable in [serde_json::to_vec(&cut).unwrap(), b"not json".to_vec()] {
            let unanswered = Unverified::Unanswered(Error::Unauthorized);
            assert_eq!(told(&unreadable), Err(unanswered));
        }
    }

    #[test]
    fn reported_platform_reads_known_peer_operating_systems() {
        for (os, platform) in [
            ("macOS", PeerPlatform::Macos),
            ("windows", PeerPlatform::Windows),
            ("linux", PeerPlatform::Linux),
        ] {
            let mut fixture = fixture();
            fixture["Node"]["Hostinfo"] = json!({"OS": os, "Hostname": "synthetic"});
            let bytes = serde_json::to_vec(&fixture).unwrap();
            assert_eq!(reported_platform(&bytes), Some(platform), "{os}");
            assert!(accepted(&fixture));
        }
    }

    /// The system a person is told a device runs is the device's own word, read from the
    /// whois answer that admission reads, and no shape of it changes who is let in.
    #[test]
    fn the_system_a_person_reads_is_what_tailscale_reports_and_never_decides_identity() {
        let mut cases: Vec<(Value, Option<DeviceOs>)> = [
            ("macOS", DeviceOs::Macos),
            ("iOS", DeviceOs::Ios),
            ("windows", DeviceOs::Windows),
            ("linux", DeviceOs::Linux),
            ("android", DeviceOs::Android),
        ]
        .into_iter()
        .map(|(os, expected)| (json!({ "OS": os }), Some(expected)))
        .collect();
        for unknown in [
            json!("ios"),
            json!("tvOS"),
            json!(""),
            json!(7),
            Value::Null,
        ] {
            cases.push((json!({ "OS": unknown }), None));
        }
        for hostinfo in [Value::Null, json!(1), json!("iOS"), json!([]), json!({})] {
            cases.push((hostinfo, None));
        }
        for (hostinfo, expected) in cases {
            let mut fixture = fixture();
            fixture["Node"]["Hostinfo"] = hostinfo.clone();
            let shown = peer(&fixture).map(|peer| peer.os);
            assert_eq!(shown, Ok(expected), "{hostinfo}");
            let bytes = serde_json::to_vec(&fixture).unwrap();
            let read = read_peer(&bytes, "192.0.2.1".parse().unwrap(), 7, false);
            assert_eq!(read.map(|peer| peer.os), Ok(expected), "{hostinfo}");
        }
    }

    #[test]
    fn a_host_reports_its_own_build_platform_with_the_viewer_wire_name() {
        let expected = if cfg!(target_os = "windows") {
            "windows"
        } else if cfg!(target_os = "linux") {
            "linux"
        } else {
            "macos"
        };
        assert_eq!(
            serde_json::to_value(PeerPlatform::BUILD).unwrap(),
            json!(expected)
        );
    }

    #[test]
    fn reported_platform_never_affects_identity_and_ignores_malformed_values() {
        let mut values = vec![Value::Null, json!(1), json!("macOS"), json!([])];
        for os in [
            json!(""),
            json!("MacOS"),
            json!("ios"),
            json!("android"),
            json!(7),
            Value::Null,
        ] {
            values.push(json!({ "OS": os }));
        }
        values.push(json!({}));
        for hostinfo in values {
            let mut fixture = fixture();
            fixture["Node"]["Hostinfo"] = hostinfo.clone();
            let bytes = serde_json::to_vec(&fixture).unwrap();
            assert_eq!(reported_platform(&bytes), None, "{hostinfo}");
            assert!(accepted(&fixture), "{hostinfo}");
        }
        assert_eq!(
            reported_platform(&serde_json::to_vec(&fixture()).unwrap()),
            None
        );
        assert_eq!(reported_platform(b"not json"), None);
    }

    #[test]
    fn accepts_exact_ipv6_and_rejects_broad_routes() {
        let mut fixture = fixture();
        let ip: IpAddr = "2001:db8::1".parse().unwrap();
        fixture["Node"]["Addresses"] = json!(["2001:0db8:0:0:0:0:0:1/128"]);
        fixture["Node"]["Tags"] = Value::Null;
        assert!(parse_node(
            &serde_json::to_vec(&fixture).unwrap(),
            ip,
            7,
            false,
            Endpoint::Peer
        )
        .is_ok());
        fixture["Node"]["Addresses"] = json!(["2001:db8::/32"]);
        assert!(parse_node(
            &serde_json::to_vec(&fixture).unwrap(),
            ip,
            7,
            false,
            Endpoint::Peer
        )
        .is_err());
        assert!(parse_node(b"not json", ip, 7, false, Endpoint::Peer).is_err());
    }

    #[test]
    fn local_requires_running_owned_addresses() {
        let mut fixture = json!({"BackendState":"Running", "Self":{"ID":"node-synthetic",
            "UserID":7, "TailscaleIPs":["192.0.2.1"]}});
        let untagged = parse_local(&serde_json::to_vec(&fixture).unwrap()).unwrap();
        assert!(!untagged.tagged);
        fixture["Self"]["Tags"] = json!(["tag:server"]);
        let tagged = parse_local(&serde_json::to_vec(&fixture).unwrap()).unwrap();
        assert!(tagged.tagged);
        fixture["Self"]["Tags"] = json!([""]);
        assert!(parse_local(&serde_json::to_vec(&fixture).unwrap()).is_err());
        fixture["Self"]["Tags"] = Value::Null;
        fixture["BackendState"] = json!("Stopped");
        assert!(parse_local(&serde_json::to_vec(&fixture).unwrap()).is_err());
        assert!(parse_local(b"not json").is_err());
    }
    #[test]
    fn local_identity_rejects_denied_expired_shared_and_malformed_nodes() {
        for (key, value) in [
            ("MachineAuthorized", json!(false)),
            ("Expired", json!(true)),
            ("Sharer", json!(8)),
            ("ID", json!("bad node")),
        ] {
            let mut fixture = json!({"BackendState":"Running", "Self":{"ID":"local-fixture", "UserID":7, "TailscaleIPs":["192.0.2.1"]}});
            fixture["Self"][key] = value;
            assert!(
                parse_local(&serde_json::to_vec(&fixture).unwrap()).is_err(),
                "{key}"
            );
        }
    }

    struct BarrierTailscale {
        barrier: Option<Arc<tokio::sync::Barrier>>,
        status_queries: Arc<AtomicUsize>,
        whois_queries: Arc<AtomicUsize>,
        status: Vec<u8>,
        own: Vec<u8>,
        remote: Vec<u8>,
    }

    impl LocalTailscale for BarrierTailscale {
        fn status(&self, _peers: Peers) -> local::Asked<'_, local::Answer> {
            let barrier = self.barrier.clone();
            let queries = Arc::clone(&self.status_queries);
            let bytes = self.status.clone();
            Box::pin(async move {
                queries.fetch_add(1, Ordering::SeqCst);
                if let Some(barrier) = barrier {
                    barrier.wait().await;
                }
                local::Answer::new(bytes)
            })
        }

        fn whois(&self, _proto: Proto, about: Subject) -> local::Asked<'_, local::Answer> {
            let barrier = self.barrier.clone();
            let queries = Arc::clone(&self.whois_queries);
            let bytes = match about {
                Subject::Address(_) => self.own.clone(),
                Subject::Socket(_) => self.remote.clone(),
            };
            Box::pin(async move {
                queries.fetch_add(1, Ordering::SeqCst);
                if let Some(barrier) = barrier {
                    barrier.wait().await;
                }
                local::Answer::new(bytes)
            })
        }

        fn changes(&self) -> local::Changes {
            local::Changes::none()
        }
    }

    #[tokio::test]
    async fn verify_addresses_runs_queries_concurrently_and_checks_usable_ip_first() {
        let local_ip: IpAddr = "192.0.2.1".parse().unwrap();
        let peer_addr: SocketAddr = "192.0.2.2:49152".parse().unwrap();
        let status = serde_json::to_vec(&json!({
            "BackendState": "Running",
            "Self": {"ID": "host-fixture", "UserID": 7, "TailscaleIPs": ["192.0.2.1"]}
        }))
        .unwrap();
        let own = serde_json::to_vec(&json!({
            "Node": {"StableID": "host-fixture", "User": 7, "Addresses": ["192.0.2.1/32"], "MachineAuthorized": true},
            "UserProfile": {"ID": 7}
        }))
        .unwrap();
        let remote = serde_json::to_vec(&json!({
            "Node": {"StableID": "peer-fixture", "User": 7, "Addresses": ["192.0.2.2/32"], "MachineAuthorized": true, "Hostinfo": {"OS": "linux"}},
            "UserProfile": {"ID": 7},
            "CapMap": { CAPABILITY: [] }
        }))
        .unwrap();
        let unusable_status = Arc::new(AtomicUsize::new(0));
        let unusable_whois = Arc::new(AtomicUsize::new(0));
        let unusable = Authority::asking(Arc::new(BarrierTailscale {
            barrier: None,
            status_queries: Arc::clone(&unusable_status),
            whois_queries: Arc::clone(&unusable_whois),
            status: status.clone(),
            own: own.clone(),
            remote: remote.clone(),
        }));
        assert_eq!(
            unusable
                .verify_addresses("127.0.0.1".parse().unwrap(), peer_addr)
                .await
                .err(),
            Some(Unverified::Unanswered(Error::Unauthorized))
        );
        assert_eq!(
            unusable
                .verify_addresses(local_ip, "127.0.0.1:49152".parse().unwrap())
                .await
                .err(),
            Some(Unverified::Unanswered(Error::Unauthorized))
        );
        assert_eq!(unusable_status.load(Ordering::SeqCst), 2);
        assert_eq!(unusable_whois.load(Ordering::SeqCst), 0);

        let status_queries = Arc::new(AtomicUsize::new(0));
        let whois_queries = Arc::new(AtomicUsize::new(0));
        let authority = Authority::asking(Arc::new(BarrierTailscale {
            barrier: Some(Arc::new(tokio::sync::Barrier::new(3))),
            status_queries: Arc::clone(&status_queries),
            whois_queries: Arc::clone(&whois_queries),
            status: status.clone(),
            own: own.clone(),
            remote: remote.clone(),
        }));
        let verified = tokio::time::timeout(
            Duration::from_secs(2),
            authority.verify_addresses(local_ip, peer_addr),
        )
        .await
        .expect("three verify_addresses queries must run concurrently")
        .unwrap();
        assert_eq!(status_queries.load(Ordering::SeqCst), 1);
        assert_eq!(whois_queries.load(Ordering::SeqCst), 2);
        assert_eq!(verified.connection.local_node, "host-fixture");
        assert_eq!(verified.connection.remote_node, "peer-fixture");
        assert_eq!(verified.platform, Some(PeerPlatform::Linux));
        assert_eq!(verified.peer.capability, Capability::LegacyFull);
        assert_eq!(verified.peer.standing, PeerStanding::SameOwnerUntagged);

        let wrong_own = serde_json::to_vec(&json!({
            "Node": {"StableID": "other-host", "User": 7, "Addresses": ["192.0.2.1/32"], "MachineAuthorized": true},
            "UserProfile": {"ID": 7}
        }))
        .unwrap();
        let mismatched = Authority::asking(Arc::new(BarrierTailscale {
            barrier: Some(Arc::new(tokio::sync::Barrier::new(3))),
            status_queries: Arc::new(AtomicUsize::new(0)),
            whois_queries: Arc::new(AtomicUsize::new(0)),
            status: status.clone(),
            own: wrong_own,
            remote: remote.clone(),
        }));
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(2),
                mismatched.verify_addresses(local_ip, peer_addr),
            )
            .await
            .unwrap()
            .err(),
            Some(Unverified::Unanswered(Error::Unauthorized))
        );

        let wrong_local_ip: IpAddr = "192.0.2.9".parse().unwrap();
        let unlisted = Authority::asking(Arc::new(BarrierTailscale {
            barrier: Some(Arc::new(tokio::sync::Barrier::new(3))),
            status_queries: Arc::new(AtomicUsize::new(0)),
            whois_queries: Arc::new(AtomicUsize::new(0)),
            status,
            own,
            remote,
        }));
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(2),
                unlisted.verify_addresses(wrong_local_ip, peer_addr),
            )
            .await
            .unwrap()
            .err(),
            Some(Unverified::Unanswered(Error::Unauthorized))
        );
    }

    #[tokio::test]
    async fn verify_addresses_classifies_tagged_host_and_cross_user_peers_as_delegated() {
        let local_ip: IpAddr = "192.0.2.1".parse().unwrap();
        let peer_addr: SocketAddr = "192.0.2.2:49152".parse().unwrap();
        let delegated_cap = json!({
            CAPABILITY: [{"v": 1, "modes": ["view"], "delegated": true}]
        });

        let untagged_status = serde_json::to_vec(&json!({
            "BackendState": "Running",
            "Self": {"ID": "host-fixture", "UserID": 7, "TailscaleIPs": ["192.0.2.1"]}
        }))
        .unwrap();
        let untagged_own = serde_json::to_vec(&json!({
            "Node": {"StableID": "host-fixture", "User": 7, "Addresses": ["192.0.2.1/32"], "MachineAuthorized": true},
            "UserProfile": {"ID": 7}
        }))
        .unwrap();

        let cross_user_remote = serde_json::to_vec(&json!({
            "Node": {"StableID": "peer-fixture", "User": 8, "Addresses": ["192.0.2.2/32"], "MachineAuthorized": true},
            "UserProfile": {"ID": 8, "LoginName": "colleague@example.com"},
            "CapMap": delegated_cap
        }))
        .unwrap();
        let cross_user = Authority::asking(Arc::new(BarrierTailscale {
            barrier: None,
            status_queries: Arc::new(AtomicUsize::new(0)),
            whois_queries: Arc::new(AtomicUsize::new(0)),
            status: untagged_status.clone(),
            own: untagged_own.clone(),
            remote: cross_user_remote,
        }));
        let verified = cross_user
            .verify_addresses(local_ip, peer_addr)
            .await
            .unwrap();
        assert_eq!(verified.peer.standing, PeerStanding::Delegated);

        let tagged_peer_remote = serde_json::to_vec(&json!({
            "Node": {"StableID": "peer-fixture", "User": 99, "Tags": ["tag:ci"], "Addresses": ["192.0.2.2/32"], "MachineAuthorized": true},
            "UserProfile": {"ID": 99, "LoginName": "tagged-devices"},
            "CapMap": delegated_cap
        }))
        .unwrap();
        let tagged_peer = Authority::asking(Arc::new(BarrierTailscale {
            barrier: None,
            status_queries: Arc::new(AtomicUsize::new(0)),
            whois_queries: Arc::new(AtomicUsize::new(0)),
            status: untagged_status.clone(),
            own: untagged_own.clone(),
            remote: tagged_peer_remote,
        }));
        let verified = tagged_peer
            .verify_addresses(local_ip, peer_addr)
            .await
            .unwrap();
        assert_eq!(verified.peer.standing, PeerStanding::Delegated);

        let tagged_status = serde_json::to_vec(&json!({
            "BackendState": "Running",
            "Self": {"ID": "host-fixture", "UserID": 99, "Tags": ["tag:rdx-host"], "TailscaleIPs": ["192.0.2.1"]}
        }))
        .unwrap();
        let tagged_own = serde_json::to_vec(&json!({
            "Node": {"StableID": "host-fixture", "User": 99, "Tags": ["tag:rdx-host"], "Addresses": ["192.0.2.1/32"], "MachineAuthorized": true},
            "UserProfile": {"ID": 99, "LoginName": "tagged-devices"}
        }))
        .unwrap();
        let human_peer_remote = serde_json::to_vec(&json!({
            "Node": {"StableID": "peer-fixture", "User": 7, "Addresses": ["192.0.2.2/32"], "MachineAuthorized": true},
            "UserProfile": {"ID": 7, "LoginName": "operator@example.com"},
            "CapMap": delegated_cap
        }))
        .unwrap();
        let tagged_host = Authority::asking(Arc::new(BarrierTailscale {
            barrier: None,
            status_queries: Arc::new(AtomicUsize::new(0)),
            whois_queries: Arc::new(AtomicUsize::new(0)),
            status: tagged_status,
            own: tagged_own,
            remote: human_peer_remote,
        }));
        let verified = tagged_host
            .verify_addresses(local_ip, peer_addr)
            .await
            .unwrap();
        assert_eq!(verified.peer.standing, PeerStanding::Delegated);

        for invalid_remote in [
            json!({
                "Node": {"StableID": "peer-fixture", "User": 8, "Sharer": 42, "Addresses": ["192.0.2.2/32"], "MachineAuthorized": true},
                "UserProfile": {"ID": 8},
                "CapMap": delegated_cap
            }),
            json!({
                "Node": {"StableID": "peer-fixture", "User": 8, "Expired": true, "Addresses": ["192.0.2.2/32"], "MachineAuthorized": true},
                "UserProfile": {"ID": 8},
                "CapMap": delegated_cap
            }),
            json!({
                "Node": {"StableID": "peer-fixture", "User": 99, "Tags": ["tag:ci"], "Addresses": ["192.0.2.2/32"], "MachineAuthorized": true},
                "UserProfile": {"ID": 99, "LoginName": "someone@example.com"},
                "CapMap": delegated_cap
            }),
            json!({
                "Node": {"StableID": "peer-fixture", "User": 8, "Addresses": ["192.0.2.0/24"], "MachineAuthorized": true},
                "UserProfile": {"ID": 8},
                "CapMap": delegated_cap
            }),
        ] {
            let authority = Authority::asking(Arc::new(BarrierTailscale {
                barrier: None,
                status_queries: Arc::new(AtomicUsize::new(0)),
                whois_queries: Arc::new(AtomicUsize::new(0)),
                status: untagged_status.clone(),
                own: untagged_own.clone(),
                remote: serde_json::to_vec(&invalid_remote).unwrap(),
            }));
            assert_eq!(
                authority.verify_addresses(local_ip, peer_addr).await.err(),
                Some(Unverified::Peer),
                "expected identity rejection for {invalid_remote}"
            );
        }

        let mixed_legacy_cap = json!({
            CAPABILITY: [{}, {"v": 1, "modes": ["view"], "delegated": true}]
        });
        let mixed_owner_ctrl_cap = json!({
            CAPABILITY: [
                {"v": 1, "modes": ["control"], "features": ["mcp", "clipboard"]},
                {"v": 1, "modes": ["view"], "delegated": true}
            ]
        });
        let expected_delegated_view = crate::GrantedPolicy {
            allow_view: true,
            delegated: true,
            ..crate::GrantedPolicy::empty()
        };
        for mixed_cap in [mixed_legacy_cap, mixed_owner_ctrl_cap] {
            let delegated_remote = serde_json::to_vec(&json!({
                "Node": {"StableID": "peer-fixture", "User": 8, "Addresses": ["192.0.2.2/32"], "MachineAuthorized": true},
                "UserProfile": {"ID": 8, "LoginName": "colleague@example.com"},
                "CapMap": mixed_cap
            }))
            .unwrap();
            let authority = Authority::asking(Arc::new(BarrierTailscale {
                barrier: None,
                status_queries: Arc::new(AtomicUsize::new(0)),
                whois_queries: Arc::new(AtomicUsize::new(0)),
                status: untagged_status.clone(),
                own: untagged_own.clone(),
                remote: delegated_remote,
            }));
            let verified = authority
                .verify_addresses(local_ip, peer_addr)
                .await
                .unwrap();
            assert_eq!(verified.peer.standing, PeerStanding::Delegated);
            assert_eq!(
                verified.peer.capability,
                Capability::Structured(expected_delegated_view)
            );
        }
    }

    /// A question to the local Tailscale on Windows starts its program without a console
    /// window. A console program started by a process that has no console of its own, as the
    /// RDX app has none, gets a console window of its own, which
    /// showed over the desktop and took the keyboard focus at every question: several at each
    /// join, and one every few seconds of a session (issue 207). The program asked here is
    /// this test binary, which fails where it finds a console window.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_question_starts_its_program_without_a_console_window() {
        let program = TailscaleProgram(std::env::current_exe().unwrap());
        let asked = local::cli::CliTailscale::within(program, Duration::from_secs(60));
        let probe = [
            "--exact",
            "tailscale::tests::console_window_probe",
            "--ignored",
        ];
        let Ok(said) = asked.query(&probe).await else {
            panic!("the program was started with a console window");
        };
        // A probe name that matched no test would pass by running nothing.
        let said = String::from_utf8_lossy(&said);
        assert!(said.contains("test result: ok. 1 passed;"), "{said}");
    }

    /// The program the test above asks: it passes only where its process has no console
    /// window.
    #[cfg(windows)]
    #[test]
    #[ignore = "started by a_question_starts_its_program_without_a_console_window"]
    fn console_window_probe() {
        use windows_sys::Win32::System::Console::GetConsoleWindow;
        // SAFETY: asks for this process's console window and changes nothing.
        assert!(unsafe { GetConsoleWindow() }.is_null());
    }
}
