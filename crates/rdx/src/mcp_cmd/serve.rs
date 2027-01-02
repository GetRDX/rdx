//! What `rdx mcp` hands the `rdx-agent` server: this computer's device list, the way a host
//! the agent names becomes a join target, and the folder for its allowlist and log; or, for
//! `rdx mcp --headed`, the RDX app's windows.

use std::cell::OnceCell;
use std::collections::{BTreeMap, HashMap};
use std::io::{self, Write};
use std::net::IpAddr;
use std::path::PathBuf;

use rdx_agent::{
    default_resolve, Driver, HeadlessDriver, HeadlessOptions, HostDirectory, HostView, NamedDevice,
    Target, Unnamed,
};
use rdx_devices::discovery::{tailscale_rows, Device, DeviceListReport, Unread};
use serde::Deserialize;

mod apps;

use super::headed::{running_owner, HeadedDriver, HeadedHosts};
use super::stop;
use crate::devices::{
    host_by_id, host_by_row, is_whole_id, joinable_host, joinable_row, HostById, Pairing,
};
use crate::discovery;
use crate::installed_viewer::without_default_port;
use crate::local_settings;
use crate::tracked_devices::Tracked;
use rdx_devices::discovery::tailscale_node;

/// Serves the agent on this process's standard input and the `output` it was given, until
/// the input ends or the process is told to stop; either closes the session, and in headed
/// mode lets go of the app's window.
///
/// Agent control is read before anything is set up or read from the agent, and again before
/// every tool call (`permit`). The server needs no account or plan (`docs/app-plans.md`).
pub fn run(output: &mut impl Write, is_headed: bool) -> Result<(), String> {
    let folder = local_settings::folder()?;
    permit(&folder)?;
    let (driver, hosts) = if is_headed { headed() } else { headless()? };
    let settings_dir = settings_dir(folder)?;
    let (input, stop) = stop::input(io::stdin())?;
    stop::on_signals(stop)?;
    let permit = {
        let folder = settings_dir.clone();
        Box::new(move || permit(&folder))
    };
    let served = rdx_agent::serve(input, output, driver, hosts, settings_dir, permit);
    stop::closed();
    served.map_err(|error| error.to_string())
}

/// What the server drives, and where the hosts it lists come from.
type Served = (Box<dyn Driver>, Box<dyn HostDirectory>);

/// A session of the server's own, and this computer's device list.
fn headless() -> Result<Served, String> {
    let options = HeadlessOptions {
        resolve: Box::new(resolve),
        pairing_store_root: pairing_store_root()?,
    };
    Ok((Box::new(HeadlessDriver::new(options)), Box::new(Devices)))
}

/// The RDX app's windows, through its owner, each the device of this computer's list it shows.
fn headed() -> Served {
    let owner = running_owner();
    let driver = HeadedDriver::new(std::sync::Arc::clone(&owner));
    let hosts = HeadedHosts::new(
        owner,
        Box::new(saved_host),
        Box::new(discovery::read_status),
    );
    (Box::new(driver), Box::new(hosts))
}

/// The rows `rdx list --json` prints, read here and not through a process of its own.
struct Devices;

impl HostDirectory for Devices {
    fn list(&self, view: HostView) -> Result<serde_json::Value, String> {
        let report = discovery::list(&discovery::InstalledInventory, &Tracked::default(), &[])
            .map_err(str::to_owned)?;
        let mut listing = listing(report, view)?;
        if let Ok(status) = discovery::read_status() {
            let cache = SavedHostCache::default();
            mark_ambiguous_names(&mut listing, |typed| cache.lookup(typed), &status);
        }
        Ok(listing)
    }

    fn device(&self, host: &str) -> Result<NamedDevice, Unnamed> {
        named(host, saved_host, discovery::read_status)
    }

    /// Asked at what [`named`] gave the device to join at, which the driver's own `resolve`
    /// reads as the same device: a MagicDNS name, a Tailscale or LAN address, or a pairing's id.
    fn apps(&self, join: &str) -> Result<serde_json::Value, String> {
        apps::apps(join)
    }

    fn app_to_open(&self, join: &str, typed: &str) -> Result<String, String> {
        apps::app_to_open(join, typed)
    }
}

#[derive(Default)]
struct SavedHostCache {
    loaded: OnceCell<Result<SavedHostIndex, String>>,
}

struct SavedHostIndex {
    pairings: Vec<Pairing>,
    by_id: HashMap<String, Vec<usize>>,
    by_handle: HashMap<[u8; 16], Vec<usize>>,
}

impl SavedHostIndex {
    fn from_pairings(pairings: Vec<Pairing>) -> Self {
        let mut by_id: HashMap<String, Vec<usize>> = HashMap::new();
        let mut by_handle: HashMap<[u8; 16], Vec<usize>> = HashMap::new();
        for (index, pairing) in pairings.iter().enumerate() {
            by_id.entry(pairing.id.clone()).or_default().push(index);
            if let Some(handle) = pairing.handle {
                by_handle.entry(handle).or_default().push(index);
            }
        }
        Self {
            pairings,
            by_id,
            by_handle,
        }
    }

    fn lookup(&self, typed: &str) -> HostById {
        if let Some(digits) = strip_lan_row_prefix(typed) {
            let Some(handle) = parse_row_handle(digits) else {
                return joinable_row(std::iter::empty(), typed);
            };
            let Some(indices) = self.by_handle.get(&handle) else {
                return joinable_row(std::iter::empty(), typed);
            };
            return joinable_row(indices.iter().map(|&idx| &self.pairings[idx]), typed);
        }
        if is_whole_id(typed) {
            let id = typed.to_ascii_lowercase();
            let Some(indices) = self.by_id.get(&id) else {
                return HostById::NotSaved;
            };
            return joinable_host(indices.iter().map(|&idx| &self.pairings[idx]), typed);
        }
        HostById::NotSaved
    }
}

impl SavedHostCache {
    fn lookup(&self, typed: &str) -> HostById {
        if strip_lan_row_prefix(typed).is_none() && !is_whole_id(typed) {
            return HostById::NotSaved;
        }
        let loaded = self.loaded.get_or_init(|| {
            crate::devices::saved().map(|listed| SavedHostIndex::from_pairings(listed.pairings))
        });
        match loaded {
            Ok(index) => index.lookup(typed),
            Err(reason) => HostById::Refused(reason.clone()),
        }
    }
}

fn strip_lan_row_prefix(typed: &str) -> Option<&str> {
    let prefix = typed.get(..LAN_ROW.len())?;
    prefix
        .eq_ignore_ascii_case(LAN_ROW)
        .then(|| &typed[LAN_ROW.len()..])
}

fn parse_row_handle(digits: &str) -> Option<[u8; 16]> {
    if digits.len() != 32 || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let mut handle = [0; 16];
    for (index, byte) in handle.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&digits[2 * index..2 * index + 2], 16).ok()?;
    }
    Some(handle)
}

/// The device list as `list_hosts` gives it for `view`. All keeps every row as `rdx list
/// --json` prints it. Hosts keeps the rows the list calls RDX computers (the same rule as the
/// text list's order) and says in `other_devices` how many it left out. This runs on the
/// devices, not on their JSON: whether a machine answered as an RDX host on an earlier day is
/// not in the JSON.
fn listing(mut report: DeviceListReport, view: HostView) -> Result<serde_json::Value, String> {
    let left_out = (view == HostView::Hosts).then(|| {
        let listed = report.devices.len();
        report.devices.retain(Device::is_rdx_computer);
        listed - report.devices.len()
    });
    let mut listing = serde_json::to_value(report).map_err(|error| error.to_string())?;
    if let (Some(count), Some(object)) = (left_out, listing.as_object_mut()) {
        object.insert("other_devices".into(), count.into());
    }
    Ok(listing)
}

/// Marks each row of `listing` whose name `connect` refuses as naming more than one host
/// with `"ambiguous_name": true`, and adds a warning for it that says to connect by its join
/// target (each distinct warning once). The rule is [`named`] itself, asked for each name over
/// the `status` given, so the list and `connect` cannot disagree. A name that `named` takes as a saved
/// pairing, an address or one machine is not marked; where the status cannot be read the
/// caller marks nothing.
pub(super) fn mark_ambiguous_names(
    listing: &mut serde_json::Value,
    by_id: impl Fn(&str) -> HostById,
    status: &[u8],
) {
    let Ok(index) = StatusIndex::parse(status) else {
        return;
    };
    let mut warnings = Vec::new();
    let mut checked: HashMap<String, bool> = HashMap::new();
    let rows = listing
        .get_mut("devices")
        .and_then(|rows| rows.as_array_mut());
    for row in rows
        .into_iter()
        .flatten()
        .filter_map(|row| row.as_object_mut())
    {
        let Some(name) = row.get("name").and_then(|name| name.as_str()) else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        let is_ambiguous = *checked
            .entry(name.to_owned())
            .or_insert_with(|| index.is_ambiguous(name, &by_id));
        if !is_ambiguous {
            continue;
        }
        let name = name.to_owned();
        let target = row.get("join_target").and_then(|target| target.as_str());
        let warning = ambiguous_warning(&name, target.filter(|target| !target.is_empty()));
        // Two windows of one machine give the same sentence; it is said once.
        if !warnings.contains(&warning) {
            warnings.push(warning);
        }
        row.insert("ambiguous_name".into(), true.into());
    }
    if warnings.is_empty() {
        return;
    }
    let Some(object) = listing.as_object_mut() else {
        return;
    };
    let listed = object
        .entry("warnings")
        .or_insert_with(|| serde_json::Value::Array(Vec::new()));
    if let Some(listed) = listed.as_array_mut() {
        listed.extend(warnings.into_iter().map(serde_json::Value::String));
    }
}

/// What the list says of a row whose name `connect` refuses, in the sense of the refusal
/// that names the same fault (`admit` in `rdx-agent`), with the way to join that row instead.
fn ambiguous_warning(name: &str, join_target: Option<&str>) -> String {
    match join_target {
        Some(target) => format!(
            "{name} names more than one host, so connect refuses it: connect to this one by its \
             join_target, {target}."
        ),
        None => format!(
            "{name} names more than one host, so connect refuses it, and this row has no \
             join_target, so connect cannot join it now."
        ),
    }
}

/// The saved pairing `typed` names: as a paired LAN host's row id, or as a pairing's whole id.
pub(super) fn saved_host(typed: &str) -> HostById {
    match host_by_row(typed) {
        HostById::NotSaved => host_by_id(typed),
        found => found,
    }
}

/// The one device `host` names, as `connect` admits and joins it.
///
/// A saved pairing's id (`by_id`) is that pairing's host, whose row is what the pairing says,
/// so no new listing is made: one made while a session of this process holds the pairing store
/// would have no LAN rows. It joins as typed, which the driver pins to that pairing. A private
/// IPv4 address is that address, joined as typed. Any other text is looked up in this
/// owner's Tailscale `status`, read once: the machine Tailscale resolves it to, as a join
/// would, and the machines whose listed name is the text exactly, case included. Exactly one
/// such machine is the device, and it is joined so that no other can be: at the Tailscale
/// address typed, where the text is one of its addresses, and otherwise by its MagicDNS name,
/// which names that node alone and lets the join check the node and try every address (by
/// its join target only where it has no such name). A device whose row has no join target is
/// refused. A Tailscale machine's row id joins nothing and is refused with the way to join it.
pub(super) fn named(
    host: &str,
    by_id: impl Fn(&str) -> HostById,
    status: impl FnOnce() -> Result<Vec<u8>, Unread>,
) -> Result<NamedDevice, Unnamed> {
    let host = host.trim();
    if tailscale_node(host).is_some() {
        return Err(Unnamed::Refused(by_join_target(host)));
    }
    match by_id(host) {
        HostById::Address {
            address,
            id,
            handle,
        } => return Ok(saved_device(host, address, &id, &handle)),
        HostById::Refused(sentence) => return Err(Unnamed::Refused(sentence)),
        HostById::NotSaved => {}
    }
    let typed = without_default_port(host);
    if let Ok(Target::Lan { address, .. }) = default_resolve(typed) {
        let row = serde_json::json!({"name": address, "join_target": address});
        return Ok(NamedDevice {
            row,
            join: host.to_owned(),
        });
    }
    let status = status().map_err(|unread| Unnamed::Refused(unlooked(host, &unread)))?;
    let index =
        StatusIndex::parse(&status).map_err(|unread| Unnamed::Refused(unlooked(host, &unread)))?;
    index.named_tailscale(host, typed)
}

/// A saved pairing's host as `list_hosts` shows its row: the id of a paired LAN host's row
/// for text that is one, else the pairing's whole id.
fn saved_device(typed: &str, address: String, id: &str, handle: &[u8; 16]) -> NamedDevice {
    let is_row = typed
        .get(..LAN_ROW.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(LAN_ROW));
    let id = if is_row {
        let digits: String = handle.iter().map(|byte| format!("{byte:02x}")).collect();
        format!("{LAN_ROW}{digits}")
    } else {
        id.to_owned()
    };
    let row = serde_json::json!({"id": id, "name": address, "join_target": address});
    NamedDevice {
        row,
        join: typed.to_owned(),
    }
}

/// How a paired LAN host's row id begins, as the list writes it.
const LAN_ROW: &str = "lan:";

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawStatus {
    backend_state: String,
    #[serde(rename = "Self")]
    this: RawStatusNode,
    #[serde(default)]
    peer: BTreeMap<String, RawStatusNode>,
    current_tailnet: RawTailnet,
}

#[derive(Deserialize)]
struct RawTailnet {
    #[serde(rename = "MagicDNSSuffix")]
    magic_dns_suffix: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawStatusNode {
    #[serde(rename = "ID")]
    id: String,
    #[serde(rename = "UserID")]
    user_id: u64,
    #[serde(default, rename = "DNSName")]
    dns_name: String,
    #[serde(default, rename = "TailscaleIPs")]
    addresses: Vec<IpAddr>,
    tags: Option<Vec<String>>,
    machine_authorized: Option<bool>,
    #[serde(default)]
    expired: bool,
    #[serde(default)]
    sharer: u64,
}

impl RawStatusNode {
    fn eligible(&self, owner: u64) -> bool {
        owner != 0
            && self.user_id == owner
            && rdx_session::NodeId::try_from(self.id.clone()).is_ok()
            && self.machine_authorized != Some(false)
            && !self.expired
            && self.sharer == 0
            && self.tags.as_ref().is_none_or(|tags| tags.is_empty())
            && !self.addresses.is_empty()
            && self
                .addresses
                .iter()
                .all(|ip| rdx_session::PublicAddress::from_ip(*ip).is_ok())
    }
}

struct ParsedTailnet {
    suffix: String,
    this_eligible: bool,
    nodes: Vec<IndexedNode>,
    by_dns: HashMap<String, Vec<usize>>,
    id_counts: HashMap<String, usize>,
    ip_counts: HashMap<IpAddr, usize>,
    peer_dns_by_id: HashMap<String, String>,
}

struct IndexedNode {
    id: String,
    addresses: Vec<IpAddr>,
    eligible: bool,
}

struct StatusIndex {
    rows: Vec<Device>,
    name_rows: HashMap<String, Vec<usize>>,
    node_rows: HashMap<String, usize>,
    ip_rows: HashMap<IpAddr, usize>,
    tailnet: Result<ParsedTailnet, rdx_session::ResolveError>,
}

impl StatusIndex {
    fn parse(status: &[u8]) -> Result<Self, Unread> {
        let rows = tailscale_rows(status)?;
        let mut name_rows: HashMap<String, Vec<usize>> = HashMap::new();
        let mut node_rows: HashMap<String, usize> = HashMap::new();
        let mut ip_rows: HashMap<IpAddr, usize> = HashMap::new();
        for (index, row) in rows.iter().enumerate() {
            name_rows.entry(row.name.clone()).or_default().push(index);
            if let Some(node) = tailscale_node(&row.id) {
                node_rows.entry(node.to_owned()).or_insert(index);
            }
            for address in &row.addresses {
                if let Ok(ip) = address.parse::<IpAddr>() {
                    ip_rows.entry(ip).or_insert(index);
                }
            }
        }
        let tailnet = parse_tailnet(status);
        Ok(Self {
            rows,
            name_rows,
            node_rows,
            ip_rows,
            tailnet,
        })
    }

    fn is_ambiguous(&self, host: &str, by_id: &impl Fn(&str) -> HostById) -> bool {
        let host = host.trim();
        if tailscale_node(host).is_some() {
            return false;
        }
        if !matches!(by_id(host), HostById::NotSaved) {
            return false;
        }
        let typed = without_default_port(host);
        if matches!(default_resolve(typed), Ok(Target::Lan { .. })) {
            return false;
        }
        let resolved = match self.resolved_row(typed) {
            Ok(resolved) => resolved,
            Err(Unnamed::Ambiguous) => return true,
            Err(_) => return false,
        };
        matches!(self.one_device(host, resolved), Err(Unnamed::Ambiguous))
    }

    fn named_tailscale(&self, host: &str, typed: &str) -> Result<NamedDevice, Unnamed> {
        let resolved = self.resolved_row(typed)?;
        let typed_address_of = match resolved {
            Resolved::Held(row) => Some(row.id.clone()),
            _ => None,
        };
        let device = self.one_device(host, resolved)?;
        let Some(join_target) = device.join_target.clone() else {
            return Err(Unnamed::Refused(format!(
                "{host} cannot be joined: list_hosts shows no join_target for it."
            )));
        };
        let join = if typed_address_of.as_ref() == Some(&device.id) {
            typed.to_owned()
        } else {
            self.magic_dns_name(&device.id).unwrap_or(join_target)
        };
        let row =
            serde_json::to_value(device).map_err(|error| Unnamed::Refused(error.to_string()))?;
        Ok(NamedDevice { row, join })
    }

    fn magic_dns_name(&self, row_id: &str) -> Option<String> {
        let node = tailscale_node(row_id)?;
        let tailnet = self.tailnet.as_ref().ok()?;
        tailnet.peer_dns_by_id.get(node).cloned()
    }

    fn resolved_row(&self, typed: &str) -> Result<Resolved<'_>, Unnamed> {
        use rdx_session::{PublicTarget, ResolveError};
        match self.resolve_target(typed) {
            Ok(PublicTarget::Literal(address)) => {
                let ip = address.socket_addr().ip();
                Ok(self
                    .ip_rows
                    .get(&ip)
                    .map(|&index| &self.rows[index])
                    .map_or(Resolved::Nothing, Resolved::Held))
            }
            Ok(PublicTarget::Selected { node, .. }) => {
                let row = self
                    .node_rows
                    .get(node.as_str())
                    .map(|&index| &self.rows[index]);
                Ok(row.map_or(Resolved::Unlisted, Resolved::Listed))
            }
            Err(
                ResolveError::NotFound
                | ResolveError::InvalidName
                | ResolveError::InvalidAddress
                | ResolveError::WrongTailnet,
            ) => Ok(Resolved::Nothing),
            Err(ResolveError::ThisComputer | ResolveError::Unauthorized) => Ok(Resolved::Unlisted),
            Err(ResolveError::Ambiguous) => Err(Unnamed::Ambiguous),
            Err(error @ (ResolveError::InvalidIdentity | ResolveError::InvalidEndpoints)) => {
                Err(Unnamed::Refused(format!(
                    "{typed} cannot be joined: Tailscale's record of that device cannot be used: \
                     {error}."
                )))
            }
            Err(error) => Err(Unnamed::Refused(format!(
                "{typed} could not be looked up in Tailscale: {error}."
            ))),
        }
    }

    fn resolve_target(
        &self,
        input: &str,
    ) -> Result<rdx_session::PublicTarget, rdx_session::ResolveError> {
        use rdx_session::{PublicAddress, PublicTarget, ResolveError};
        if let Some(address) = parse_literal_address(input)? {
            return Ok(PublicTarget::Literal(address));
        }
        let input = canonical_dns_name(input)?;
        let tailnet = match &self.tailnet {
            Ok(tailnet) => tailnet,
            Err(error) => return Err(error.clone()),
        };
        let name = if input.contains('.') {
            if !input.ends_with(&format!(".{}", tailnet.suffix)) {
                return Err(ResolveError::WrongTailnet);
            }
            input
        } else {
            format!("{input}.{}", tailnet.suffix)
        };
        let matches = tailnet.by_dns.get(&name).ok_or(ResolveError::NotFound)?;
        if matches.len() > 1 {
            return Err(ResolveError::Ambiguous);
        }
        let selected_idx = matches[0];
        let selected = &tailnet.nodes[selected_idx];
        if tailnet.id_counts.get(&selected.id).copied().unwrap_or(0) > 1
            || selected
                .addresses
                .iter()
                .any(|ip| tailnet.ip_counts.get(ip).copied().unwrap_or(0) > 1)
        {
            return Err(ResolveError::Ambiguous);
        }
        if selected_idx == 0 {
            return Err(ResolveError::ThisComputer);
        }
        if !tailnet.this_eligible || !selected.eligible {
            return Err(ResolveError::Unauthorized);
        }
        PublicTarget::selected(
            selected
                .addresses
                .iter()
                .copied()
                .map(PublicAddress::from_ip)
                .collect::<Result<_, _>>()?,
            selected.id.clone(),
        )
    }

    fn one_device<'a>(&'a self, host: &str, resolved: Resolved<'a>) -> Result<&'a Device, Unnamed> {
        let mut candidates: Vec<&'a Device> = self
            .name_rows
            .get(host)
            .map(|indices| indices.iter().map(|&idx| &self.rows[idx]).collect())
            .unwrap_or_default();
        match resolved {
            Resolved::Unlisted if candidates.is_empty() => return Err(Unnamed::NoDevice),
            Resolved::Unlisted => return Err(Unnamed::Ambiguous),
            Resolved::Listed(row) | Resolved::Held(row)
                if !candidates.iter().any(|named| named.id == row.id) =>
            {
                candidates.push(row);
            }
            Resolved::Listed(_) | Resolved::Held(_) | Resolved::Nothing => {}
        }
        match candidates.as_slice() {
            [] => Err(Unnamed::NoDevice),
            [device] => Ok(device),
            _ => Err(Unnamed::Ambiguous),
        }
    }
}

fn parse_tailnet(bytes: &[u8]) -> Result<ParsedTailnet, rdx_session::ResolveError> {
    use rdx_session::ResolveError;
    if bytes.len() > 2 * 1024 * 1024 {
        return Err(ResolveError::InvalidStatus);
    }
    let status: RawStatus =
        serde_json::from_slice(bytes).map_err(|_| ResolveError::InvalidStatus)?;
    if status.backend_state != "Running" {
        return Err(ResolveError::NotRunning);
    }
    let suffix = canonical_dns_name(&status.current_tailnet.magic_dns_suffix)
        .map_err(|_| ResolveError::InvalidStatus)?;
    if !suffix.contains('.') {
        return Err(ResolveError::InvalidStatus);
    }
    let owner = status.this.user_id;
    let this_eligible = status.this.eligible(owner);
    let mut nodes = Vec::with_capacity(1 + status.peer.len());
    let mut by_dns: HashMap<String, Vec<usize>> = HashMap::new();
    let mut id_counts: HashMap<String, usize> = HashMap::new();
    let mut ip_counts: HashMap<IpAddr, usize> = HashMap::new();
    let mut peer_dns_by_id: HashMap<String, String> = HashMap::new();
    for (index, raw) in std::iter::once(&status.this)
        .chain(status.peer.values())
        .enumerate()
    {
        if index > 0 {
            let trimmed = raw.dns_name.trim_end_matches('.');
            if !trimmed.is_empty() {
                peer_dns_by_id
                    .entry(raw.id.clone())
                    .or_insert_with(|| trimmed.to_owned());
            }
        }
        if let Ok(dns) = canonical_dns_name(&raw.dns_name) {
            by_dns.entry(dns).or_default().push(index);
        }
        *id_counts.entry(raw.id.clone()).or_insert(0) += 1;
        for &ip in &raw.addresses {
            *ip_counts.entry(ip).or_insert(0) += 1;
        }
        nodes.push(IndexedNode {
            id: raw.id.clone(),
            addresses: raw.addresses.clone(),
            eligible: raw.eligible(owner),
        });
    }
    Ok(ParsedTailnet {
        suffix,
        this_eligible,
        nodes,
        by_dns,
        id_counts,
        ip_counts,
        peer_dns_by_id,
    })
}

fn parse_literal_address(
    input: &str,
) -> Result<Option<rdx_session::PublicAddress>, rdx_session::ResolveError> {
    use rdx_session::{PublicAddress, ResolveError};
    if let Ok(ip) = input.parse::<IpAddr>() {
        return PublicAddress::from_ip(ip).map(Some);
    }
    if input.starts_with('[') && input.ends_with(']') {
        return input[1..input.len() - 1]
            .parse::<std::net::Ipv6Addr>()
            .map_err(|_| ResolveError::InvalidAddress)
            .and_then(|ip| PublicAddress::from_ip(ip.into()))
            .map(Some);
    }
    if input.contains([':', '[', ']', '%']) {
        return Err(ResolveError::InvalidAddress);
    }
    Ok(None)
}

fn canonical_dns_name(input: &str) -> Result<String, rdx_session::ResolveError> {
    let name = input.strip_suffix('.').unwrap_or(input);
    if name.is_empty()
        || name.len() > 253
        || !name.is_ascii()
        || name.split('.').any(|label| {
            label.is_empty()
                || label.len() > 63
                || label.starts_with('-')
                || label.ends_with('-')
                || !label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        || (name.contains('.') && name.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
    {
        return Err(rdx_session::ResolveError::InvalidName);
    }
    Ok(name.to_ascii_lowercase())
}

/// What Tailscale resolves a name or address to, as a join resolves it.
enum Resolved<'a> {
    /// No machine of the tailnet.
    Nothing,
    /// A machine the list shows, by its name.
    Listed(&'a Device),
    /// A machine the list shows, by one of its addresses.
    Held(&'a Device),
    /// A machine the list does not show, such as this computer or a tagged one.
    Unlisted,
}

/// What the agent is told where this owner's Tailscale machines could not be read.
fn unlooked(host: &str, unread: &Unread) -> String {
    format!("{host} could not be looked up in Tailscale: {unread}")
}

/// What the agent is told of a Tailscale machine's row id, which joins nothing by itself: the
/// machine is joined as before rows had ids, through the grant on the host.
fn by_join_target(id: &str) -> String {
    format!(
        "{id} is the row of a Tailscale machine, which is not joined by its id: connect to it by the name or join_target that list_hosts shows for it."
    )
}

fn resolve(host: &str) -> Result<Target, String> {
    resolve_with(host, |typed| match host_by_row(typed) {
        HostById::NotSaved => host_by_id(typed),
        found => found,
    })
}

/// Turns the host an agent named into the target the core joins: the id of a paired LAN
/// host's row (`list_hosts`) or the whole id of a saved pairing (`rdx devices`) is that host's
/// saved address by that pairing, as `rdx join` takes an id, and any other text is a
/// Tailscale name or a private IPv4 address, with RDX's own port dropped.
fn resolve_with(host: &str, by_id: impl Fn(&str) -> HostById) -> Result<Target, String> {
    let host = host.trim();
    if tailscale_node(host).is_some() {
        return Err(by_join_target(host));
    }
    match by_id(host) {
        // By that pairing alone, as `rdx join <id>` is: another computer at the address is
        // refused, not joined by another pairing.
        HostById::Address {
            address, handle, ..
        } => Ok(Target::lan_by_pairing(address, &handle)),
        HostById::Refused(sentence) => Err(sentence),
        HostById::NotSaved => default_resolve(without_default_port(host)),
    }
}

/// The LAN pairing store `rdx join` reads while `RDX_STATE_DIR` isolates a run, so that a
/// saved pairing is found where `rdx devices` lists it.
fn pairing_store_root() -> Result<Option<String>, String> {
    discovery::state_dir_override()
        .map(|dir| {
            dir.join("LAN")
                .into_os_string()
                .into_string()
                .map_err(|_| "RDX_STATE_DIR is not text this command can read.".to_owned())
        })
        .transpose()
}

/// Whether agent control, as saved in `folder` now, lets an agent act; the sentence that
/// refuses it where not, which names no way around it.
fn permit(folder: &std::path::Path) -> Result<(), String> {
    super::control_refusal(&local_settings::read(folder)).map_or(Ok(()), Err)
}

/// The folder of the allowlist and the action log, which also holds agent control
/// (`local_settings::folder`): made when missing, readable by its owner alone.
fn settings_dir(dir: PathBuf) -> Result<PathBuf, String> {
    rdx_devices::state_file::create_private_dir(&dir)
        .map_err(|error| format!("RDX's folder could not be made: {error}."))?;
    Ok(dir)
}

#[cfg(test)]
pub(super) mod tests {
    use std::net::Ipv4Addr;

    use super::*;

    const ID: &str = "0123456789ab";

    /// A host's address on the private network, built so that no fixture spells one.
    pub(crate) fn lan_address() -> String {
        Ipv4Addr::new(10, 0, 0, 7).to_string()
    }

    fn saved_at(address: &str) -> HostById {
        HostById::Address {
            address: address.to_owned(),
            id: ID.to_owned(),
            handle: [7; 16],
        }
    }

    pub(crate) fn unsaved(_: &str) -> HostById {
        HostById::NotSaved
    }

    /// By that pairing alone, as `rdx join <id>` is: another host of this computer's pairings
    /// answering at the saved address is refused, not joined.
    #[test]
    fn the_id_of_a_saved_pairing_joins_by_it_at_the_address_saved_for_it() {
        let address = lan_address();
        let target = resolve_with(ID, |typed| {
            assert_eq!(typed, ID);
            saved_at(&address)
        });
        let pairing = Some("07".repeat(16));
        assert_eq!(target, Ok(Target::Lan { address, pairing }));
    }

    fn status_never_read() -> Result<Vec<u8>, Unread> {
        panic!("the Tailscale status was read")
    }

    /// A saved pairing's host, as `connect` allows it, is the row its pairing says, so it is
    /// found while a session of this process holds the store and a new listing would have no
    /// LAN rows, and it joins as typed, which the driver pins to that pairing; so does a LAN
    /// address. Neither reads Tailscale. A pairing that cannot be joined is refused in its own
    /// words.
    #[test]
    fn a_saved_pairing_or_a_lan_address_is_the_device_without_reading_tailscale() {
        let address = lan_address();
        let digits = "07".repeat(16);
        let row_id = format!("lan:{digits}");
        let typed_row = format!("LAN:{}", digits.to_ascii_uppercase());
        let with_port = format!("{address}:{}", rdx_control::PUBLIC_PORT);
        let device = |id: Option<&str>, join: &str| {
            let mut row = serde_json::json!({"name": address, "join_target": address});
            if let Some(id) = id {
                row["id"] = serde_json::json!(id);
            }
            Ok(NamedDevice {
                row,
                join: join.to_owned(),
            })
        };
        let saved = |_: &str| saved_at(&address);
        assert_eq!(
            named(&typed_row, saved, status_never_read),
            device(Some(&row_id), &typed_row)
        );
        assert_eq!(named(ID, saved, status_never_read), device(Some(ID), ID));
        assert_eq!(
            named(&with_port, unsaved, status_never_read),
            device(None, &with_port)
        );
        let gone = "The saved pairing 0123456789ab cannot be joined by its id: it was forgotten.";
        let refused = named(ID, |_| HostById::Refused(gone.into()), status_never_read);
        assert_eq!(refused, Err(Unnamed::Refused(gone.into())));
    }

    /// A Tailscale machine's row is joined by its name or join target, as before rows had
    /// ids: its id is refused in words that say so, wherever the agent gives it, rather than
    /// looked up as a machine of that name, which none is.
    #[test]
    fn a_tailscale_rows_id_is_refused_with_the_way_to_join_its_machine() {
        let id = "tailscale:nExample1CNTRL";
        let Err(Unnamed::Refused(named)) = named(id, unsaved, status_never_read) else {
            panic!("a Tailscale row id was taken");
        };
        let resolved = resolve_with(id, unsaved).unwrap_err();
        for said in [named, resolved] {
            assert!(said.contains(id) && said.contains("join_target"), "{said}");
        }
    }

    /// What a Tailscale lookup that finds no one device says: nothing the list shows for this
    /// computer's own name or a tagged machine's, more than one where Tailscale's own record
    /// is in conflict, and a refusal that says why where Tailscale cannot be read, its record
    /// of the device cannot be used (more addresses than a join takes), or the device has no
    /// join target.
    #[test]
    fn a_tailscale_name_that_is_not_one_listed_device_is_refused_for_its_reason() {
        let tagged = serde_json::json!({"ID": "node-tagged", "UserID": 7, "HostName": "tagged",
            "Tags": ["tag:server"], "DNSName": "tagged.example.ts.net.",
            "TailscaleIPs": [tailnet_v4(5)]});
        let laptop_again = serde_json::json!({"ID": "node-again", "UserID": 7,
            "HostName": "again", "DNSName": "laptop.example.ts.net.",
            "TailscaleIPs": [tailnet_v4(6)]});
        let mini_twin = serde_json::json!({"ID": "node-twin", "UserID": 7,
            "HostName": "twin", "TailscaleIPs": [tailnet_v4(4)]});
        let with_tagged = tailnet_with(tagged);
        let in_conflict = tailnet_with(laptop_again);
        let with_twin = tailnet_with(mini_twin);
        let too_many: Vec<_> = (10..19).map(tailnet_v4).collect();
        let crowded = serde_json::json!({"ID": "node-many", "UserID": 7, "HostName": "many",
            "DNSName": "many.example.ts.net.", "TailscaleIPs": too_many});
        let with_crowded = tailnet_with(crowded);
        let lookup = |host: &str, status: &[u8]| {
            let status = status.to_vec();
            named(host, unsaved, move || Ok(status))
        };
        assert_eq!(lookup("here", &crossed_tailnet()), Err(Unnamed::NoDevice));
        assert_eq!(lookup("tagged", &with_tagged), Err(Unnamed::NoDevice));
        assert_eq!(lookup("laptop", &in_conflict), Err(Unnamed::Ambiguous));
        let Err(Unnamed::Refused(unjoinable)) = lookup(MINI, &with_twin) else {
            panic!("a device without a join target was taken");
        };
        assert!(unjoinable.contains("join_target"), "{unjoinable}");
        let Err(Unnamed::Refused(unusable)) = lookup("many", &with_crowded) else {
            panic!("a device Tailscale's record cannot give was taken or called ambiguous");
        };
        assert!(unusable.contains("between one and eight"), "{unusable}");
        let unread = named("laptop", unsaved, || {
            Err(Unread::Failed("Tailscale status is unavailable."))
        });
        let Err(Unnamed::Refused(said)) = unread else {
            panic!("an unread status named a device");
        };
        assert!(
            said.contains("laptop") && said.contains("unavailable"),
            "{said}"
        );
    }

    #[test]
    fn an_id_that_cannot_be_joined_is_refused_in_the_sentence_that_says_why() {
        let sentence =
            "The saved pairing 0123456789ab cannot be joined by its id: it was forgotten.";
        let target = resolve_with(ID, |_| HostById::Refused(sentence.to_owned()));
        assert_eq!(target, Err(sentence.to_owned()));
    }

    /// Agent control is read again at each call, and is all that is asked: no account is
    /// signed in here, and an agent is served while control is on and refused once it is off.
    #[test]
    fn each_call_reads_agent_control_again_and_needs_no_plan() {
        use crate::local_settings::{self, Change};
        use crate::state_file::test_support::TempDir;
        let dir = TempDir::new();
        local_settings::save(&dir.0, &Change::AgentControl(true)).unwrap();
        assert_eq!(permit(&dir.0), Ok(()));
        local_settings::save(&dir.0, &Change::AgentControl(false)).unwrap();
        let off = rdx_words::agent::control::OFF.to_owned();
        assert_eq!(permit(&dir.0), Err(off));
    }

    #[test]
    fn text_that_is_no_saved_id_joins_as_a_name_or_a_lan_address_without_the_default_port() {
        let address = lan_address();
        let with_port = format!("{address}:{}", rdx_control::PUBLIC_PORT);
        assert_eq!(resolve_with(&with_port, unsaved), Ok(Target::lan(address)));
        assert_eq!(
            resolve_with("studio:49379", unsaved),
            Ok(Target::Tailscale {
                device: "studio".to_owned()
            })
        );
    }

    /// A Tailscale address of this test's tailnet, built so that no fixture spells one.
    pub(crate) fn tailnet_v4(last: u8) -> std::net::IpAddr {
        Ipv4Addr::new(100, 64, 0, last).into()
    }

    pub(crate) fn tailnet_v6(last: u16) -> std::net::IpAddr {
        std::net::Ipv6Addr::from([0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, last]).into()
    }

    /// The display name of a machine whose host name is no DNS name.
    pub(crate) const MINI: &str = "The Studio\u{2019}s Mac mini";

    /// An owner's tailnet where host names and MagicDNS names cross: one machine has the host
    /// name `X` and the MagicDNS name `x`, another the host name `x` and the MagicDNS name
    /// `laptop`, and a third a host name that is no DNS name and the MagicDNS name `mini`.
    pub(crate) fn crossed_tailnet() -> Vec<u8> {
        serde_json::to_vec(&crossed_status()).unwrap()
    }

    /// The crossed tailnet with one more machine.
    pub(crate) fn tailnet_with(peer: serde_json::Value) -> Vec<u8> {
        let mut status = crossed_status();
        status["Peer"]["key-extra"] = peer;
        serde_json::to_vec(&status).unwrap()
    }

    fn crossed_status() -> serde_json::Value {
        let peer = |id: &str, host_name: &str, dns: &str, last: u8| {
            serde_json::json!({"ID": id, "UserID": 7, "HostName": host_name, "Online": true,
                "DNSName": format!("{dns}.example.ts.net."),
                "TailscaleIPs": [tailnet_v4(last), tailnet_v6(u16::from(last))]})
        };
        serde_json::json!({"BackendState": "Running",
        "CurrentTailnet": {"MagicDNSSuffix": "example.ts.net"},
        "Self": {"ID": "node-here", "UserID": 7, "HostName": "here",
            "DNSName": "here.example.ts.net.", "TailscaleIPs": [tailnet_v4(1)]},
        "Peer": {
            "key-x": peer("node-x", "X", "x", 2),
            "key-laptop": peer("node-laptop", "x", "laptop", 3),
            "key-mini": peer("node-mini", MINI, "mini", 4),
        }})
    }

    /// A list of one machine of each kind: one that answered now, one that answered as an RDX
    /// host on an earlier day only, a saved LAN pairing, and one that never answered.
    fn kinds_of_device() -> DeviceListReport {
        use rdx_devices::discovery::{Source, Status};
        let peer = serde_json::json!({"ID": "node-lan", "UserID": 7, "HostName": "Lan",
            "Online": true, "DNSName": "lan.example.ts.net.", "TailscaleIPs": [tailnet_v4(5)]});
        let mut devices = tailscale_rows(&tailnet_with(peer)).unwrap();
        let row = |devices: &[Device], node: &str| -> usize {
            let id = format!("tailscale:{node}");
            devices.iter().position(|device| device.id == id).unwrap()
        };
        let answered = row(&devices, "node-x");
        devices[answered].status = Status::Available;
        devices[answered].status_observed_at = Some(1);
        let earlier = row(&devices, "node-laptop");
        devices[earlier].was_rdx_host = true;
        let saved = row(&devices, "node-lan");
        devices[saved].source = Source::PairedLan;
        DeviceListReport {
            schema_version: 2,
            devices,
            warnings: vec!["A warning of the list.".into()],
        }
    }

    /// The hosts view is the RDX computers of the list, and says how many other devices it
    /// left out; the full view is the list as it is, with no such count. A warning of the list
    /// stays in both. `node-mini` never answered, so it is the one left out.
    #[test]
    fn the_hosts_view_keeps_the_rdx_computers_and_counts_the_other_devices() {
        let ids = |listing: &serde_json::Value| -> Vec<String> {
            let rows = listing["devices"].as_array().unwrap();
            let mut ids: Vec<String> = rows
                .iter()
                .map(|row| row["id"].as_str().unwrap().to_owned())
                .collect();
            ids.sort();
            ids
        };
        let hosts = listing(kinds_of_device(), HostView::Hosts).unwrap();
        assert_eq!(
            ids(&hosts),
            [
                "tailscale:node-lan",
                "tailscale:node-laptop",
                "tailscale:node-x"
            ]
        );
        assert_eq!(hosts["other_devices"], 1);
        assert_eq!(
            hosts["warnings"],
            serde_json::json!(["A warning of the list."])
        );

        let all = listing(kinds_of_device(), HostView::All).unwrap();
        assert_eq!(
            ids(&all),
            [
                "tailscale:node-lan",
                "tailscale:node-laptop",
                "tailscale:node-mini",
                "tailscale:node-x"
            ]
        );
        assert!(all.get("other_devices").is_none(), "{all}");
        assert_eq!(all["warnings"], hosts["warnings"]);
    }

    /// `list_hosts` marks a row `ambiguous_name` exactly when `connect` refuses its name as
    /// naming more than one host: here the machine whose host name `x` is another machine's
    /// MagicDNS name in another case. The warning says how to connect to that row instead.
    /// Both ask `named`, so the equivalence is checked for every row, a LAN row included.
    #[test]
    fn list_hosts_marks_the_names_connect_refuses_as_naming_more_than_one_host() {
        let status = crossed_tailnet();
        let mut devices = serde_json::to_value(tailscale_rows(&status).unwrap()).unwrap();
        let lan = lan_address();
        devices
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"id": "lan:0707", "name": lan, "join_target": lan}));
        let mut listing = serde_json::json!({"devices": devices, "warnings": ["Earlier."]});
        mark_ambiguous_names(&mut listing, unsaved, &status);

        let mut marked = Vec::new();
        for row in listing["devices"].as_array().unwrap() {
            let name = row["name"].as_str().unwrap();
            let is_refused = named(name, unsaved, || Ok(status.clone())) == Err(Unnamed::Ambiguous);
            let is_marked = row.get("ambiguous_name") == Some(&serde_json::json!(true));
            assert_eq!(is_marked, is_refused, "{name}");
            if !is_marked {
                assert!(row.get("ambiguous_name").is_none(), "{name}");
            } else {
                marked.push(row);
            }
        }
        assert_eq!(marked.len(), 1);
        assert_eq!(marked[0]["name"], "x");
        let target = marked[0]["join_target"].as_str().unwrap();
        let warnings = listing["warnings"].as_array().unwrap();
        assert_eq!(warnings[0], "Earlier.");
        assert_eq!(
            warnings[1],
            format!(
                "x names more than one host, so connect refuses it: connect to this one by its \
                 join_target, {target}."
            )
        );
        assert_eq!(warnings.len(), 2);
    }

    /// A session that records where it was asked to connect and does nothing else.
    struct Recorder(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

    impl Driver for Recorder {
        fn connect(
            &mut self,
            request: rdx_agent::ConnectRequest,
        ) -> Result<rdx_agent::ConnectInfo, rdx_agent::DriverError> {
            self.0.lock().unwrap().push(request.host);
            Ok(rdx_agent::ConnectInfo::default())
        }
        fn disconnect(&mut self) {}
        fn info(&self) -> rdx_agent::SessionInfo {
            rdx_agent::SessionInfo::default()
        }
        fn frame(&self) -> Result<Option<rdx_agent::Frame>, rdx_agent::DriverError> {
            Ok(None)
        }
        fn wait_frame(
            &self,
            _: u64,
            _: std::time::Duration,
        ) -> Result<Option<rdx_agent::Frame>, rdx_agent::DriverError> {
            Ok(None)
        }
        fn pointer(&mut self, _: u16, _: u16) -> Result<(), rdx_agent::DriverError> {
            Ok(())
        }
        fn button(
            &mut self,
            _: rdx_agent::Button,
            _: bool,
            _: u16,
            _: u16,
        ) -> Result<(), rdx_agent::DriverError> {
            Ok(())
        }
        fn wheel(&mut self, _: u16, _: u16, _: i16, _: i16) -> Result<(), rdx_agent::DriverError> {
            Ok(())
        }
        fn key(&mut self, _: u16, _: bool) -> Result<(), rdx_agent::DriverError> {
            Ok(())
        }
        fn clipboard_write(&mut self, _: String) -> Result<(), rdx_agent::DriverError> {
            Ok(())
        }
        fn clipboard_read(&mut self) -> Result<String, rdx_agent::DriverError> {
            Ok(String::new())
        }
        fn displays(&self) -> Result<Vec<rdx_agent::DisplayInfo>, rdx_agent::DriverError> {
            Ok(Vec::new())
        }
        fn select_display(&mut self, _: u32) -> Result<(), rdx_agent::DriverError> {
            Ok(())
        }
        fn host_platform(&self) -> Option<rdx_agent::HostPlatformKind> {
            None
        }
        fn rtt(&self) -> Option<std::time::Duration> {
            None
        }
    }

    /// This computer's device list over one Tailscale status, as `rdx mcp` reads it, with no
    /// saved LAN pairing.
    struct Tailnet(Vec<u8>);

    impl HostDirectory for Tailnet {
        fn list(&self, _: HostView) -> Result<serde_json::Value, String> {
            let rows = rdx_devices::discovery::tailscale_rows(&self.0).unwrap();
            Ok(serde_json::json!({ "devices": serde_json::to_value(rows).unwrap() }))
        }

        fn device(&self, host: &str) -> Result<NamedDevice, Unnamed> {
            let status = self.0.clone();
            named(host, unsaved, move || Ok(status))
        }
    }

    /// Runs the server over one `connect` to `host` with `allowed` as the allowlist: where the
    /// session was asked to connect, or the error the agent was told.
    fn connect_through_server(allowed: &[String], host: &str) -> Result<Vec<String>, String> {
        use crate::state_file::test_support::TempDir;
        let settings = TempDir::new();
        let allowlist = serde_json::json!({ "hosts": allowed }).to_string();
        std::fs::write(settings.0.join("agent-mcp.json"), allowlist).unwrap();
        let joined = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let call = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "connect", "arguments": {"host": host}}});
        let mut output = Vec::new();
        rdx_agent::serve(
            io::Cursor::new(call.to_string().into_bytes()),
            &mut output,
            Box::new(Recorder(std::sync::Arc::clone(&joined))),
            Box::new(Tailnet(crossed_tailnet())),
            settings.0.clone(),
            Box::new(|| Ok(())),
        )
        .unwrap();
        let reply: serde_json::Value = serde_json::from_slice(&output).unwrap();
        let result = &reply["result"];
        let joined = joined.lock().unwrap().clone();
        if result["isError"] == true {
            assert!(joined.is_empty(), "{host}: refused but joined {joined:?}");
            let text = result["content"][0]["text"].as_str().unwrap().to_owned();
            let path = settings.0.join("agent-mcp.json").display().to_string();
            assert!(text.contains(&path), "{host}: {text}");
            return Err(text);
        }
        Ok(joined)
    }

    /// What `connect` admits is the one device the agent's text names, as `list_hosts` marks
    /// it, and it joins that device and no other, whatever name was typed: by its MagicDNS name,
    /// which the join checks against the device's node and tries at every address, or at the
    /// Tailscale address typed. A name the allowlist does not hold in that case, or one that
    /// names two machines, joins none.
    #[test]
    fn connect_admits_and_joins_the_one_device_list_hosts_shows_for_the_name() {
        let mut wrong = Vec::new();
        for case in crossed_cases() {
            let outcome = connect_through_server(&case.allowed, &case.typed);
            let is_right = match (&case.joins, &outcome) {
                (Some((target, _)), Ok(joined)) => joined == std::slice::from_ref(target),
                (None, Err(_)) => true,
                _ => false,
            };
            if !is_right {
                wrong.push(format!("{:?} {:?}: {outcome:?}", case.allowed, case.typed));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// One `connect` to a host of [`crossed_tailnet`], or to the LAN address [`lan_address`]:
    /// the allowlist, what the agent typed, and, where the allowlist admits it, what the
    /// default mode joins and the device that is (its Tailscale node, or the LAN address).
    pub(crate) struct Crossed {
        pub(crate) allowed: Vec<String>,
        pub(crate) typed: String,
        pub(crate) joins: Joins,
    }

    /// What the default mode joins and the device that is, where the allowlist admits it.
    pub(crate) type Joins = Option<(String, String)>;

    /// The cases `connect` decides alike in both modes: names, addresses of either family,
    /// with RDX's port and spelled out in full, a display name that is no DNS name, names
    /// that differ only in case, MagicDNS names (which name no row) and a LAN address.
    pub(crate) fn crossed_cases() -> Vec<Crossed> {
        let x = tailnet_v4(2).to_string();
        let x_v6 = tailnet_v6(2).to_string();
        let x_with_port = format!("{x}:{}", rdx_control::PUBLIC_PORT);
        let laptop = tailnet_v4(3).to_string();
        let mini_v4 = tailnet_v4(4).to_string();
        let mini_v6_in_full = tailnet_v6(4).to_string().replace("::", ":0:0:0:0:");
        let lan = lan_address();
        let lan_with_port = format!("{lan}:{}", rdx_control::PUBLIC_PORT);
        let (x_dns, laptop_dns, mini_dns) = (
            "x.example.ts.net",
            "laptop.example.ts.net",
            "mini.example.ts.net",
        );
        let (node_x, node_laptop, node_mini) = ("node-x", "node-laptop", "node-mini");
        let joins = |join: &str, device: &str| Some((join.to_owned(), device.to_owned()));
        let cases: [(&[&str], &str, Joins); 34] = [
            (&["X"], "X", joins(x_dns, node_x)),
            (&["X"], &x, joins(&x, node_x)),
            (&[&x], &x, joins(&x, node_x)),
            (&[&x], &x_with_port, joins(&x, node_x)),
            (&[&x], "X", joins(x_dns, node_x)),
            (&[&x], "laptop", None),
            (&[&x], "x", None),
            (&[&x], &laptop, None),
            (&[&x_v6], &x_v6, joins(&x_v6, node_x)),
            (&[&x_v6], "X", joins(x_dns, node_x)),
            (&["X"], "x", None),
            (&["X"], "laptop", None),
            (&["X"], &laptop, None),
            (&[&laptop], "laptop", joins(laptop_dns, node_laptop)),
            (&[&laptop], &laptop, joins(&laptop, node_laptop)),
            (&[&laptop], "X", None),
            (&[&laptop], "x", None),
            (&["x"], "x", None),
            (&["x"], "X", None),
            (&["x"], "laptop", joins(laptop_dns, node_laptop)),
            (&["x"], &laptop, joins(&laptop, node_laptop)),
            (&[MINI], MINI, joins(mini_dns, node_mini)),
            (&[&mini_v4], MINI, joins(mini_dns, node_mini)),
            (
                &[&mini_v4],
                &mini_v6_in_full,
                joins(&mini_v6_in_full, node_mini),
            ),
            (&[MINI], "nowhere", None),
            (&["X"], "nowhere", None),
            (&[x_dns], "X", None),
            (&[x_dns], x_dns, None),
            (&[laptop_dns], "laptop", None),
            (&[&lan], &lan, joins(&lan, &lan)),
            (&[&lan], &lan_with_port, joins(&lan_with_port, &lan)),
            (&[&lan_with_port], &lan, None),
            (&["X"], &lan, None),
            (&[&x], &lan, None),
        ];
        cases
            .into_iter()
            .map(|(allowed, typed, joins)| Crossed {
                allowed: allowed.iter().map(|entry| (*entry).to_owned()).collect(),
                typed: typed.to_owned(),
                joins,
            })
            .collect()
    }

    #[test]
    fn mark_ambiguous_names_caches_per_distinct_name_and_matches_named() {
        use std::cell::Cell;
        let status = crossed_tailnet();
        let mut devices = serde_json::to_value(tailscale_rows(&status).unwrap()).unwrap();
        let arr = devices.as_array_mut().unwrap();
        arr.push(
            serde_json::json!({"id": "tailscale:dup-1", "name": "x", "join_target": tailnet_v4(3)}),
        );
        arr.push(
            serde_json::json!({"id": "tailscale:dup-2", "name": "X", "join_target": tailnet_v4(2)}),
        );
        let mut listing = serde_json::json!({"devices": devices});
        let calls = Cell::new(0usize);
        mark_ambiguous_names(
            &mut listing,
            |_| {
                calls.set(calls.get() + 1);
                HostById::NotSaved
            },
            &status,
        );
        assert_eq!(calls.get(), 3);
        for row in listing["devices"].as_array().unwrap() {
            let name = row["name"].as_str().unwrap();
            let expected = named(name, unsaved, || Ok(status.clone())) == Err(Unnamed::Ambiguous);
            let marked = row.get("ambiguous_name") == Some(&serde_json::json!(true));
            assert_eq!(marked, expected, "{name}");
        }
    }
}
