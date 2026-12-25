use crate::{tailscale::Authority, PUBLIC_PORT};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fmt,
    net::{IpAddr, SocketAddr},
    str::FromStr,
};

pub const MAX_PUBLIC_ENDPOINTS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PublicAddress(SocketAddr);

impl PublicAddress {
    pub fn from_ip(ip: IpAddr) -> Result<Self, ResolveError> {
        Self::try_from(SocketAddr::new(ip, PUBLIC_PORT))
    }

    pub fn socket_addr(self) -> SocketAddr {
        self.0
    }
}

impl TryFrom<SocketAddr> for PublicAddress {
    type Error = ResolveError;
    fn try_from(address: SocketAddr) -> Result<Self, Self::Error> {
        let assigned = match address.ip() {
            IpAddr::V4(ip) => ip.octets()[0] == 100 && (64..=127).contains(&ip.octets()[1]),
            IpAddr::V6(ip) => ip.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
        };
        if !assigned
            || address.port() != PUBLIC_PORT
            || matches!(address, SocketAddr::V6(ip) if ip.scope_id() != 0 || ip.flowinfo() != 0)
        {
            return Err(ResolveError::InvalidAddress);
        }
        Ok(Self(address))
    }
}

impl FromStr for PublicAddress {
    type Err = ResolveError;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let address = value
            .parse::<SocketAddr>()
            .map_err(|_| ResolveError::InvalidAddress)?;
        if value != address.to_string() {
            return Err(ResolveError::InvalidAddress);
        }
        Self::try_from(address)
    }
}

impl fmt::Display for PublicAddress {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(out)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NodeId(String);
impl TryFrom<String> for NodeId {
    type Error = ResolveError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.is_empty()
            || value.len() > 256
            || !value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'.'))
        {
            return Err(ResolveError::InvalidIdentity);
        }
        Ok(Self(value))
    }
}
impl NodeId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
impl fmt::Display for NodeId {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(out)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicEndpoints(Vec<PublicAddress>);
impl PublicEndpoints {
    pub fn new(mut addresses: Vec<PublicAddress>) -> Result<Self, ResolveError> {
        if addresses.is_empty() || addresses.len() > MAX_PUBLIC_ENDPOINTS {
            return Err(ResolveError::InvalidEndpoints);
        }
        addresses.sort();
        addresses.dedup();
        Ok(Self(addresses))
    }
    pub fn as_slice(&self) -> &[PublicAddress] {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublicTarget {
    Literal(PublicAddress),
    Selected {
        endpoints: PublicEndpoints,
        node: NodeId,
    },
}

impl PublicTarget {
    pub fn selected(endpoints: Vec<PublicAddress>, node: String) -> Result<Self, ResolveError> {
        Ok(Self::Selected {
            endpoints: PublicEndpoints::new(endpoints)?,
            node: NodeId::try_from(node)?,
        })
    }
    pub fn endpoints(&self) -> &[PublicAddress] {
        match self {
            Self::Literal(address) => std::slice::from_ref(address),
            Self::Selected { endpoints, .. } => endpoints.as_slice(),
        }
    }
    pub fn expected_node(&self) -> Option<&str> {
        match self {
            Self::Literal(_) => None,
            Self::Selected { node, .. } => Some(node.as_str()),
        }
    }
    pub async fn resolve(input: &str) -> Result<Self, ResolveError> {
        if let Some(address) = literal(input)? {
            return Ok(Self::Literal(address));
        }
        canonical_name(input)?;
        let bytes = Authority::discover()
            .await
            .map_err(ResolveError::Authority)?
            .status()
            .await
            .map_err(ResolveError::Authority)?;
        Self::from_status(&bytes, input)
    }
    pub fn from_status(bytes: &[u8], input: &str) -> Result<Self, ResolveError> {
        if let Some(address) = literal(input)? {
            return Ok(Self::Literal(address));
        }
        let input = canonical_name(input)?;
        if bytes.len() > 2 * 1024 * 1024 {
            return Err(ResolveError::InvalidStatus);
        }
        let status: Status =
            serde_json::from_slice(bytes).map_err(|_| ResolveError::InvalidStatus)?;
        if status.backend_state != "Running" {
            return Err(ResolveError::NotRunning);
        }
        let suffix = canonical_name(&status.current_tailnet.magic_dns_suffix)
            .map_err(|_| ResolveError::InvalidStatus)?;
        if !suffix.contains('.') {
            return Err(ResolveError::InvalidStatus);
        }
        let name = if input.contains('.') {
            if !input.ends_with(&format!(".{suffix}")) {
                return Err(ResolveError::WrongTailnet);
            }
            input
        } else {
            format!("{input}.{suffix}")
        };
        let nodes: Vec<_> = std::iter::once(&status.this)
            .chain(status.peer.values())
            .collect();
        let matches: Vec<_> = nodes
            .iter()
            .copied()
            .filter(|node| canonical_name(&node.dns_name).ok().as_ref() == Some(&name))
            .collect();
        if matches.len() > 1 {
            return Err(ResolveError::Ambiguous);
        }
        let selected = matches.first().ok_or(ResolveError::NotFound)?;
        // Check the complete inventory before trust filtering, including ineligible collisions.
        if nodes
            .iter()
            .copied()
            .filter(|node| !std::ptr::eq(*node, *selected))
            .any(|node| {
                node.id == selected.id
                    || node
                        .addresses
                        .iter()
                        .any(|address| selected.addresses.contains(address))
            })
        {
            return Err(ResolveError::Ambiguous);
        }
        // The name is this computer's own. It says so before the identity checks, which are
        // about whether another device may be reached.
        if std::ptr::eq(*selected, &status.this) {
            return Err(ResolveError::ThisComputer);
        }
        if !status.this.eligible(status.this.user_id) || !selected.eligible(status.this.user_id) {
            return Err(ResolveError::Unauthorized);
        }
        Self::selected(
            selected
                .addresses
                .iter()
                .copied()
                .map(PublicAddress::from_ip)
                .collect::<Result<_, _>>()?,
            selected.id.clone(),
        )
    }
}

/// The stable node identifier of the device that lists `address` among its Tailscale
/// addresses in `status`, the local Tailscale's status with its peers: this computer or one
/// of its peers. None where no device does, or the status cannot be read. It names the node a
/// host's key is saved for (`rdx devices forget-key`, and the app's way to clear that key),
/// and decides nothing about who is let in.
pub fn node_holding(status: &[u8], address: IpAddr) -> Option<String> {
    let status: serde_json::Value = serde_json::from_slice(status).ok()?;
    let peers = status["Peer"]
        .as_object()
        .into_iter()
        .flat_map(|peers| peers.values());
    let holds = |node: &serde_json::Value| {
        node["TailscaleIPs"].as_array().is_some_and(|addresses| {
            addresses
                .iter()
                .any(|listed| listed.as_str().and_then(|text| text.parse().ok()) == Some(address))
        })
    };
    std::iter::once(&status["Self"])
        .chain(peers)
        .find(|node| holds(node))
        .and_then(|node| node["ID"].as_str())
        .map(str::to_owned)
}

/// This device's own Tailscale short name and addresses. Display only: it tells a
/// host which `rdx join <name>` to print and never authorizes anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelfDevice {
    pub name: String,
    pub addresses: Vec<IpAddr>,
}

impl SelfDevice {
    pub async fn discover() -> Result<Self, ResolveError> {
        let bytes = Authority::discover()
            .await
            .map_err(ResolveError::Authority)?
            .status()
            .await
            .map_err(ResolveError::Authority)?;
        Self::from_status(&bytes)
    }

    pub fn from_status(bytes: &[u8]) -> Result<Self, ResolveError> {
        if bytes.len() > 2 * 1024 * 1024 {
            return Err(ResolveError::InvalidStatus);
        }
        let status: Status =
            serde_json::from_slice(bytes).map_err(|_| ResolveError::InvalidStatus)?;
        if status.backend_state != "Running" {
            return Err(ResolveError::NotRunning);
        }
        let name = canonical_name(&status.this.dns_name)?;
        let short = name.split('.').next().unwrap_or_default().to_owned();
        if short.is_empty() || status.this.addresses.is_empty() {
            return Err(ResolveError::InvalidStatus);
        }
        Ok(Self {
            name: short,
            addresses: status.this.addresses,
        })
    }

    /// The short name, only when `ip` really is one of this device's Tailscale addresses.
    pub fn name_for(&self, ip: IpAddr) -> Option<&str> {
        self.addresses.contains(&ip).then_some(self.name.as_str())
    }
}

fn literal(input: &str) -> Result<Option<PublicAddress>, ResolveError> {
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

fn canonical_name(input: &str) -> Result<String, ResolveError> {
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
        return Err(ResolveError::InvalidName);
    }
    Ok(name.to_ascii_lowercase())
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Status {
    backend_state: String,
    #[serde(rename = "Self")]
    this: StatusNode,
    #[serde(default)]
    peer: BTreeMap<String, StatusNode>,
    current_tailnet: Tailnet,
}
#[derive(Deserialize)]
struct Tailnet {
    #[serde(rename = "MagicDNSSuffix")]
    magic_dns_suffix: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct StatusNode {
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
impl StatusNode {
    fn eligible(&self, owner: u64) -> bool {
        owner != 0
            && self.user_id == owner
            && NodeId::try_from(self.id.clone()).is_ok()
            && self.machine_authorized != Some(false)
            && !self.expired
            && self.sharer == 0
            && self.tags.as_ref().is_none_or(|tags| tags.is_empty())
            && !self.addresses.is_empty()
            && self
                .addresses
                .iter()
                .all(|ip| PublicAddress::from_ip(*ip).is_ok())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveError {
    InvalidAddress,
    InvalidName,
    InvalidIdentity,
    InvalidEndpoints,
    InvalidStatus,
    NotRunning,
    WrongTailnet,
    NotFound,
    Ambiguous,
    Unauthorized,
    /// The target is the computer it was typed on.
    ThisComputer,
    Authority(crate::Error),
}

/// What a command says of a target that is the computer it runs on, in place of connecting.
pub const THIS_COMPUTER: &str = "That is this computer. RDX connects to other computers.";

impl fmt::Display for ResolveError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::ThisComputer => THIS_COMPUTER,
            Self::InvalidAddress => "use a Tailscale IPv4 or IPv6 address without a custom port or zone",
            Self::InvalidName => "use a device's exact Tailscale DNS name or short name",
            Self::InvalidIdentity => "the selected device has an invalid Tailscale node identity",
            Self::InvalidEndpoints => "the selected device must have between one and eight Tailscale addresses",
            Self::InvalidStatus => "Tailscale returned incomplete or invalid device information; check Tailscale status",
            Self::NotRunning => "start Tailscale and sign in before selecting a device",
            Self::WrongTailnet => "the device name is outside the current tailnet DNS suffix",
            Self::NotFound => "no device has that exact Tailscale DNS name; check rdx --list",
            Self::Ambiguous => "Tailscale device information has conflicting names, addresses, or identities; resolve the conflict before joining",
            Self::Unauthorized => "the selected device and this device must be untagged, unexpired, and owned by the same Tailscale user",
            Self::Authority(error) => return error.fmt(out),
        })
    }
}
impl std::error::Error for ResolveError {}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    fn v4(last: u8) -> IpAddr {
        [100, 64, 0, last].into()
    }
    fn v6(last: u16) -> IpAddr {
        std::net::Ipv6Addr::from([0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, last]).into()
    }
    fn fixture() -> Value {
        json!({"BackendState":"Running", "CurrentTailnet":{"MagicDNSSuffix":"example.ts.net"},
            "Self":{"ID":"self-node", "UserID":7, "DNSName":"local.example.ts.net.", "TailscaleIPs":[v4(1)]},
            "Peer":{"peer-key":{"ID":"peer-node", "UserID":7, "HostName":"display-only", "DNSName":"studio.example.ts.net.", "TailscaleIPs":[v6(2),v4(2)]}}})
    }
    fn resolve(value: &Value, name: &str) -> Result<PublicTarget, ResolveError> {
        PublicTarget::from_status(&serde_json::to_vec(value).unwrap(), name)
    }
    #[test]
    fn self_device_reports_the_short_dns_name_for_its_own_addresses_only() {
        let bytes = serde_json::to_vec(&fixture()).unwrap();
        let device = SelfDevice::from_status(&bytes).unwrap();
        assert_eq!(device.name, "local");
        assert_eq!(device.name_for(v4(1)), Some("local"));
        assert_eq!(device.name_for(v4(2)), None);

        let mut stopped = fixture();
        stopped["BackendState"] = json!("Stopped");
        assert_eq!(
            SelfDevice::from_status(&serde_json::to_vec(&stopped).unwrap()),
            Err(ResolveError::NotRunning)
        );
        for invalid in [json!(""), json!("-bad-.example.ts.net.")] {
            let mut value = fixture();
            value["Self"]["DNSName"] = invalid;
            assert!(SelfDevice::from_status(&serde_json::to_vec(&value).unwrap()).is_err());
        }
        let mut no_addresses = fixture();
        no_addresses["Self"]["TailscaleIPs"] = json!([]);
        assert!(SelfDevice::from_status(&serde_json::to_vec(&no_addresses).unwrap()).is_err());
    }

    #[test]
    fn names_are_exact_case_folded_and_current_suffix_qualified() {
        let expected = resolve(&fixture(), "studio").unwrap();
        for input in [
            "STUDIO",
            "studio.",
            "STUDIO.EXAMPLE.TS.NET",
            "studio.example.ts.net.",
        ] {
            assert_eq!(resolve(&fixture(), input).unwrap(), expected);
        }
        assert_eq!(expected.expected_node(), Some("peer-node"));
        assert_eq!(
            expected
                .endpoints()
                .iter()
                .map(|a| a.socket_addr().ip())
                .collect::<Vec<_>>(),
            vec![v4(2), v6(2)]
        );
        assert_eq!(
            resolve(&fixture(), "display-only"),
            Err(ResolveError::NotFound)
        );
        assert_eq!(
            resolve(&fixture(), "studio.other.ts.net"),
            Err(ResolveError::WrongTailnet)
        );
        assert_eq!(
            resolve(&fixture(), "other.studio"),
            Err(ResolveError::WrongTailnet)
        );
    }
    #[test]
    fn numeric_short_dns_label_selects_the_exact_daemon_name() {
        let mut value = fixture();
        value["Peer"]["peer-key"]["DNSName"] = json!("123.example.ts.net.");
        assert_eq!(
            resolve(&value, "123").unwrap().expected_node(),
            Some("peer-node")
        );
    }

    #[tokio::test]
    async fn bare_and_bracketed_literals_need_no_daemon() {
        for ip in [v4(1), v6(1)] {
            let expected = PublicTarget::Literal(PublicAddress::from_ip(ip).unwrap());
            assert_eq!(
                PublicTarget::resolve(&ip.to_string()).await.unwrap(),
                expected
            );
            if ip.is_ipv6() {
                assert_eq!(
                    PublicTarget::resolve(&format!("[{ip}]")).await.unwrap(),
                    expected
                );
            }
        }
    }
    #[tokio::test]
    async fn malformed_public_input_fails_before_daemon_lookup() {
        for input in [
            "",
            " ",
            "studio..",
            "a..b",
            "-studio",
            "studio-",
            "stu_dio",
            "studio/path",
            "https://studio",
            "studio:49379",
            "127.0.0.1",
            "[::1]",
            "[::1%0]",
            "123.456",
            "stüdio",
        ] {
            assert!(
                matches!(
                    PublicTarget::resolve(input).await,
                    Err(ResolveError::InvalidName | ResolveError::InvalidAddress)
                ),
                "{input}"
            );
        }
    }
    #[test]
    fn selected_endpoints_are_nonempty_bounded_deduplicated_and_ipv4_first() {
        let a = PublicAddress::from_ip(v4(2)).unwrap();
        let b = PublicAddress::from_ip(v6(2)).unwrap();
        assert_eq!(
            PublicEndpoints::new(vec![b, a, a]).unwrap().as_slice(),
            &[a, b]
        );
        assert!(PublicEndpoints::new(vec![]).is_err());
        assert!(PublicEndpoints::new(vec![a; 9]).is_err());
        assert!(PublicTarget::selected(vec![a], "bad node".into()).is_err());
    }
    #[test]
    fn collisions_fail_before_owner_tag_expiration_or_denial_filtering() {
        for collision in ["name", "address", "identity"] {
            for (field, denied) in [
                ("UserID", json!(8)),
                ("Tags", json!(["tag:server"])),
                ("Expired", json!(true)),
                ("MachineAuthorized", json!(false)),
                ("Sharer", json!(8)),
            ] {
                let mut value = fixture();
                let mut duplicate = json!({"ID":"other-node", "UserID":7, "DNSName":"other.example.ts.net.", "TailscaleIPs":[v4(3)]});
                match collision {
                    "name" => duplicate["DNSName"] = json!("STUDIO.EXAMPLE.TS.NET"),
                    "address" => duplicate["TailscaleIPs"] = json!([v6(2)]),
                    _ => duplicate["ID"] = json!("peer-node"),
                }
                duplicate[field] = denied;
                value["Peer"]["duplicate"] = duplicate;
                assert_eq!(
                    resolve(&value, "studio"),
                    Err(ResolveError::Ambiguous),
                    "{collision} {field}"
                );
            }
        }
    }
    #[test]
    fn both_local_and_selected_require_same_owner_untagged_current_identity() {
        for local in [false, true] {
            for (field, invalid) in [
                ("ID", json!("bad node")),
                ("UserID", json!(0)),
                ("Tags", json!(["tag:server"])),
                ("Expired", json!(true)),
                ("MachineAuthorized", json!(false)),
                ("Sharer", json!(8)),
                ("TailscaleIPs", json!([])),
                ("TailscaleIPs", json!(["192.0.2.1"])),
            ] {
                let mut value = fixture();
                let node = if local {
                    &mut value["Self"]
                } else {
                    &mut value["Peer"]["peer-key"]
                };
                node[field] = invalid;
                assert_eq!(
                    resolve(&value, "studio"),
                    Err(ResolveError::Unauthorized),
                    "{local} {field}"
                );
            }
        }
        let mut value = fixture();
        value["Peer"]["peer-key"]["UserID"] = json!(8);
        assert_eq!(resolve(&value, "studio"), Err(ResolveError::Unauthorized));
    }
    #[test]
    fn incomplete_or_stopped_daemon_status_fails_closed() {
        for field in ["Self", "CurrentTailnet", "BackendState"] {
            let mut value = fixture();
            value.as_object_mut().unwrap().remove(field);
            assert_eq!(resolve(&value, "studio"), Err(ResolveError::InvalidStatus));
        }
        let mut value = fixture();
        value["BackendState"] = json!("Stopped");
        assert_eq!(resolve(&value, "studio"), Err(ResolveError::NotRunning));
        assert_eq!(
            PublicTarget::from_status(b"invalid", "studio"),
            Err(ResolveError::InvalidStatus)
        );
    }
    #[test]
    fn an_ipv6_only_device_is_selected_at_its_address() {
        let mut value = fixture();
        value["Peer"]["peer-key"]["TailscaleIPs"] = json!([v6(2)]);
        assert_eq!(
            resolve(&value, "studio").unwrap().endpoints()[0]
                .socket_addr()
                .ip(),
            v6(2)
        );
    }
    /// A name that is this computer's own selects nothing to connect to, however it is
    /// written, and also where this computer could reach no other device. Another computer
    /// is still selected by its name.
    #[test]
    fn this_computers_own_name_is_refused_and_says_so() {
        for own in ["local", "LOCAL.example.ts.net."] {
            assert_eq!(resolve(&fixture(), own), Err(ResolveError::ThisComputer));
        }
        let mut tagged = fixture();
        tagged["Self"]["Tags"] = json!(["tag:server"]);
        assert_eq!(resolve(&tagged, "local"), Err(ResolveError::ThisComputer));
        assert_eq!(ResolveError::ThisComputer.to_string(), THIS_COMPUTER);
        assert!(resolve(&fixture(), "studio").is_ok());
    }
    #[test]
    fn shared_fixture_canonical_socket_literals_match_session_parser() {
        let fixtures = include_str!("../../rdx-control/tests/fixtures/public-targets.json")
            .replace("{v4}", &v4(1).to_string())
            .replace("{v6}", "fd7a:115c:a1e0")
            .replace("{v6upper}", "FD7A:115C:A1E0");
        let fixtures: Vec<Value> = serde_json::from_str(&fixtures).unwrap();
        for fixture in fixtures {
            let target = &fixture["target"];
            if target["kind"] == "literal" && target.as_object().unwrap().len() == 2 {
                let valid = target["address"]
                    .as_str()
                    .unwrap()
                    .parse::<PublicAddress>()
                    .is_ok();
                assert_eq!(
                    valid,
                    fixture["valid"].as_bool().unwrap(),
                    "{}",
                    fixture["name"]
                );
            }
        }
    }
}
