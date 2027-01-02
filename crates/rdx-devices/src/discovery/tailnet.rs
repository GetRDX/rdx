//! This computer and its owner's other devices as the local Tailscale lists them, and what
//! each of them holds toward this computer: what `rdx host access` shows and its snippet is
//! made from.
//!
//! It asks the local Tailscale supplied by the caller, found by the one lookup every read
//! of Tailscale goes through: what is shown here is what the host goes by, and where that
//! lookup gives nothing to ask nothing is read. Names and
//! addresses read here are for a person to see on this computer: they go to no log.
use super::{
    is_owners_other, listed_name, owner_node, safe_text, status, wait_for, Peer, TailStatus, Unread,
};
use rdx_session::access::{self, Capability};
use rdx_session::LocalTailscale;
use std::{net::IpAddr, sync::Arc, time::Duration};

/// How long all the questions together may take. A device not asked by then is unknown.
const WHOIS_BUDGET: Duration = Duration::from_secs(8);

/// One of the owner's devices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnDevice {
    /// The stable Tailscale node id.
    pub node: String,
    /// What Tailscale calls it, cleaned for display. Empty where it has no name.
    pub name: String,
    /// The name Tailscale itself gives the device, which no other device of the tailnet
    /// has: the first label of its DNS name, in lower case. Empty where the status holds
    /// none that is made as a label is. Two devices can report one host name, and this is
    /// then what tells them apart.
    pub tailscale_name: String,
    /// Its Tailscale addresses in Tailscale's order, which puts the one a grant is judged
    /// by first.
    pub addresses: Vec<IpAddr>,
}

/// What one status of the local Tailscale lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tailnet {
    pub this: OwnDevice,
    /// The owner's other devices: the ones admission's identity checks would pass.
    pub peers: Vec<OwnDevice>,
    owner: u64,
}

/// One read of the local Tailscale's status, with what was asked for it: the devices are
/// asked about through the same one.
pub struct Reading {
    pub tailnet: Tailnet,
    tailscale: Arc<dyn LocalTailscale>,
}

/// The same through `tailscale`, which the one lookup gave.
pub fn read_with(tailscale: Arc<dyn LocalTailscale>) -> Result<Reading, Unread> {
    let tailnet = parse(&status(tailscale.as_ref())?)?;
    Ok(Reading { tailnet, tailscale })
}

fn parse(bytes: &[u8]) -> Result<Tailnet, &'static str> {
    let status: TailStatus =
        serde_json::from_slice(bytes).map_err(|_| "Tailscale returned invalid status data.")?;
    if status.backend_state != "Running" {
        return Err(rdx_words::TAILSCALE_NOT_RUNNING);
    }
    let local = owner_node(status.local)?;
    let others = status.peer.unwrap_or_default();
    let mut peers: Vec<OwnDevice> = others
        .values()
        .filter(|peer| is_owners_other(peer, &local))
        .map(|peer| own(peer, listed_name(peer)))
        .collect();
    peers.sort_by(|a, b| (a.name.to_lowercase(), &a.node).cmp(&(b.name.to_lowercase(), &b.node)));
    Ok(Tailnet {
        this: own(&local, local_name(&local)),
        owner: local.user_id,
        peers,
    })
}

fn own(peer: &Peer, name: String) -> OwnDevice {
    let listed = peer.addresses.iter().flatten();
    OwnDevice {
        node: safe_text(&peer.id),
        name,
        tailscale_name: first_label(&peer.dns_name),
        addresses: listed.filter_map(|address| address.parse().ok()).collect(),
    }
}

/// The first label of a DNS name in lower case, or nothing where it is not made of letters,
/// digits and hyphens: it is shown, typed and made an alias of, so nothing else is taken.
fn first_label(dns_name: &str) -> String {
    const LONGEST: usize = 63;
    let label = dns_name.split('.').next().unwrap_or_default();
    let is_plain = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'-';
    if label.is_empty() || label.len() > LONGEST || !label.bytes().all(is_plain) {
        return String::new();
    }
    label.to_ascii_lowercase()
}

impl OwnDevice {
    /// The name Tailscale gives this device, where its own name does not say which of
    /// `devices` is meant: another one goes by the name this one has, is given that name
    /// by Tailscale, or calls itself what Tailscale names this one. A device sets its own
    /// name and no device sets the one Tailscale gives it, so that one then stands for
    /// each of the two. None where the device's name is its own, and where Tailscale lists
    /// no name for it.
    pub fn told_apart_by(&self, devices: &[OwnDevice]) -> Option<&str> {
        let lower = |name: &str| name.trim().to_lowercase();
        let (name, unique) = (lower(&self.name), self.tailscale_name.as_str());
        let is_taken_for = |other: &OwnDevice| {
            let theirs = lower(&other.name);
            let is_named_so = !name.is_empty() && other.tailscale_name == name;
            other.node != self.node && (theirs == name || theirs == unique || is_named_so)
        };
        let is_told_apart = !unique.is_empty() && devices.iter().any(is_taken_for);
        is_told_apart.then_some(unique)
    }
}

/// This computer's name: its host name, or the first label of its DNS name.
fn local_name(local: &Peer) -> String {
    if !local.host_name.trim().is_empty() {
        return safe_text(local.host_name.trim());
    }
    safe_text(local.dns_name.split('.').next().unwrap_or_default())
}

impl Tailnet {
    /// What a whois `answer` about the device at `ip` shows that `device` holds, read the
    /// way a host's admission reads it. None where the answer does not show that device as
    /// one of the owner's that may connect: an answer about another device says nothing of
    /// this one, whatever that one holds.
    fn held(&self, device: &OwnDevice, ip: IpAddr, answer: &[u8]) -> Option<Capability> {
        let view = access::peer_view(answer, ip, self.owner).ok()?;
        (view.node.as_str() == device.node).then_some(view.capability)
    }

    /// The addresses `devices` are asked about, in their order: the first of each, which is
    /// the one a grant is judged by. A device without an address is not asked about.
    fn asked(devices: &[&OwnDevice]) -> Vec<IpAddr> {
        let first = |device: &&OwnDevice| device.addresses.first().copied();
        devices.iter().filter_map(first).collect()
    }

    /// What each of `devices` holds, in their order, by the `answers` about the addresses
    /// that `asked` gives for them.
    fn held_each(
        &self,
        devices: &[&OwnDevice],
        answers: Vec<Option<Vec<u8>>>,
    ) -> Vec<Option<Capability>> {
        let mut answers = answers.into_iter();
        let held = |device: &&OwnDevice| {
            // Only a device with an address was asked about, and has an answer's place.
            let ip = *device.addresses.first()?;
            self.held(device, ip, &answers.next()??)
        };
        devices.iter().map(held).collect()
    }
}

impl Reading {
    /// What each of `devices` holds toward this computer, in their order: one whois of the
    /// device's first address. None for a device the local Tailscale gave no answer about
    /// in time, or whose answer does not show it (`Tailnet::held`).
    pub fn capabilities(&self, devices: &[&OwnDevice]) -> Vec<Option<Capability>> {
        let answers = self.answers(&Tailnet::asked(devices));
        self.tailnet.held_each(devices, answers)
    }

    pub fn changes(&self) -> rdx_session::Changes {
        self.tailscale.changes()
    }

    pub fn tailscale(&self) -> Arc<dyn LocalTailscale> {
        Arc::clone(&self.tailscale)
    }

    /// What the local Tailscale says of the device at each of `addresses`, in their order.
    /// The session crate asks, as admission asks about a node, a few at a time and all
    /// within the budget (`whois_each`). No answer where the asking cannot start.
    fn answers(&self, addresses: &[IpAddr]) -> Vec<Option<Vec<u8>>> {
        let asked = wait_for(self.tailscale.whois_each(addresses, WHOIS_BUDGET));
        asked.unwrap_or_else(|| vec![None; addresses.len()])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_session::access::GrantedPolicy;

    fn status() -> serde_json::Value {
        let peer = |id: &str, user: u64, name: &str, last: u8| {
            serde_json::json!({
                "ID": id, "UserID": user, "HostName": name,
                "TailscaleIPs": [format!("192.0.2.{last}"), format!("2001:db8::{last}")],
            })
        };
        let mut tagged = peer("tagged", 1, "Tagged", 5);
        tagged["Tags"] = serde_json::json!(["tag:server"]);
        let mut shared = peer("shared", 1, "Shared", 6);
        shared["Sharer"] = serde_json::json!(7);
        let mut expired = peer("expired", 1, "Expired", 7);
        expired["Expired"] = serde_json::json!(true);
        serde_json::json!({
            "BackendState": "Running",
            "Self": {"ID": "self", "UserID": 1, "DNSName": "synthetic-host.example.invalid.",
                "TailscaleIPs": ["192.0.2.1", "2001:db8::1"]},
            "Peer": {
                "a": peer("studio", 1, "Studio", 2),
                "b": peer("den", 1, "den", 3),
                "c": peer("other-user", 2, "Other user", 4),
                "d": tagged, "e": shared, "f": expired,
            },
        })
    }

    #[test]
    fn the_owners_devices_are_the_ones_admission_would_take_for_the_owners() {
        let bytes = serde_json::to_vec(&status()).unwrap();
        let tailnet = parse(&bytes).unwrap();
        assert_eq!(tailnet.this.name, "synthetic-host");
        let first: IpAddr = "192.0.2.1".parse().unwrap();
        assert_eq!(tailnet.this.addresses.first(), Some(&first));
        let peers: Vec<&str> = tailnet
            .peers
            .iter()
            .map(|peer| peer.node.as_str())
            .collect();
        assert_eq!(peers, ["den", "studio"]);
        assert_eq!(tailnet.owner, 1);
    }

    /// What the local Tailscale answers about the device of `user` at the address that ends
    /// in `last`: its node, and what it holds.
    fn whois(id: &str, user: u64, last: u8, cap_map: serde_json::Value) -> Vec<u8> {
        let answer = serde_json::json!({
            "Node": {
                "StableID": id, "User": user,
                "Addresses": [format!("192.0.2.{last}/32"), format!("2001:db8::{last}/128")],
            },
            "UserProfile": {"ID": user, "LoginName": "owner-login@example.invalid"},
            "CapMap": cap_map,
        });
        serde_json::to_vec(&answer).unwrap()
    }

    /// The grant a device is shown with is what the answer about that very device holds,
    /// read as a host's admission reads it. The status can still list an address that is
    /// another device's by now: an answer about that one says nothing of this one, though
    /// that one holds the grant. Nor does an answer that shows another user's device.
    #[test]
    fn a_device_holds_what_the_answer_about_that_device_shows_and_nothing_otherwise() {
        let tailnet = parse(&serde_json::to_vec(&status()).unwrap()).unwrap();
        let is_studio = |peer: &&OwnDevice| peer.node == "studio";
        let studio = tailnet.peers.iter().find(is_studio).unwrap();
        let held = |answer: Vec<u8>| tailnet.held(studio, studio.addresses[0], &answer);
        let granted = serde_json::json!({ access::CAPABILITY: [] });
        let granted_empty_obj = serde_json::json!({ access::CAPABILITY: [{}] });
        let structured_view = serde_json::json!({
            access::CAPABILITY: [{"v": 1, "modes": ["view"], "features": ["audio"]}]
        });
        let narrowed = serde_json::json!({ access::CAPABILITY: [{"limit": 1}] });
        let view_policy = GrantedPolicy {
            allow_view: true,
            allow_audio: true,
            ..GrantedPolicy::empty()
        };
        for (answer, expected) in [
            (
                whois("studio", 1, 2, granted.clone()),
                Some(Capability::LegacyFull),
            ),
            (
                whois("studio", 1, 2, granted_empty_obj),
                Some(Capability::LegacyFull),
            ),
            (
                whois("studio", 1, 2, structured_view),
                Some(Capability::Structured(view_policy)),
            ),
            (
                whois("studio", 1, 2, serde_json::Value::Null),
                Some(Capability::Absent),
            ),
            (
                whois("studio", 1, 2, narrowed),
                Some(Capability::NotUnderstood),
            ),
            (whois("den", 1, 2, granted.clone()), None),
            (whois("studio", 2, 2, granted), None),
            (b"not json".to_vec(), None),
        ] {
            assert_eq!(
                held(answer.clone()),
                expected,
                "{:?}",
                String::from_utf8(answer)
            );
        }
    }

    /// A device is asked about at its first address, the one a grant is judged by, and is
    /// shown with the answer about that address. A device without an address is not asked
    /// about and takes no answer's place: the device after it keeps its own answer.
    #[test]
    fn each_device_is_shown_with_the_answer_about_its_own_first_address() {
        let mut status = status();
        status["Peer"]["b"]["TailscaleIPs"] = serde_json::json!([]);
        let tailnet = parse(&serde_json::to_vec(&status).unwrap()).unwrap();
        let devices: Vec<&OwnDevice> = tailnet.peers.iter().collect();
        let nodes: Vec<&str> = devices.iter().map(|device| device.node.as_str()).collect();
        assert_eq!(nodes, ["den", "studio"]);
        let first: IpAddr = "192.0.2.2".parse().unwrap();
        assert_eq!(Tailnet::asked(&devices), [first]);
        let granted = serde_json::json!({ access::CAPABILITY: [] });
        let answers = vec![Some(whois("studio", 1, 2, granted))];
        let held = tailnet.held_each(&devices, answers);
        assert_eq!(held, [None, Some(Capability::LegacyFull)]);
        assert_eq!(tailnet.held_each(&devices, vec![None]), [None, None]);
    }

    /// A device sets its own name, and the name is shown in a terminal: without what a
    /// terminal would obey.
    #[test]
    fn a_devices_name_is_shown_without_what_a_terminal_would_obey() {
        let mut status = status();
        status["Peer"]["a"]["HostName"] = "\"], \"src\": [\"*\"\u{1b}[31m".into();
        let tailnet = parse(&serde_json::to_vec(&status).unwrap()).unwrap();
        let studio = tailnet.peers.iter().find(|peer| peer.node == "studio");
        assert_eq!(studio.unwrap().name, "\"], \"src\": [\"*\"[31m");
    }

    /// The name Tailscale gives a device is shown, typed and made an alias of, so it is taken
    /// only where it is a plain label, and is nothing otherwise.
    #[test]
    fn a_devices_tailscale_name_is_the_first_label_of_its_dns_name_when_that_is_plain() {
        let long = format!("{}.example.invalid.", "a".repeat(64));
        for (dns_name, expected) in [
            ("studio-1.example.invalid.", "studio-1"),
            ("Studio.example.invalid", "studio"),
            ("studio", "studio"),
            ("", ""),
            (".example.invalid.", ""),
            ("stu dio.example.invalid.", ""),
            ("stu\u{1b}[31mdio.example.invalid.", ""),
            ("b\u{fc}ro.example.invalid.", ""),
            (long.as_str(), ""),
        ] {
            let mut status = status();
            status["Peer"]["a"]["DNSName"] = dns_name.into();
            let bytes = serde_json::to_vec(&status).unwrap();
            let tailnet = parse(&bytes).unwrap();
            let studio = tailnet.peers.iter().find(|peer| peer.node == "studio");
            assert_eq!(studio.unwrap().tailscale_name, expected, "{dns_name:?}");
        }
    }

    #[test]
    fn a_status_without_a_running_tailscale_or_an_owner_lists_nothing() {
        let mut stopped = status();
        stopped["BackendState"] = "Stopped".into();
        let mut tagged = status();
        tagged["Self"]["Tags"] = serde_json::json!(["tag:server"]);
        // A stopped Tailscale is said in the shared words, which every surface shows.
        let bytes = serde_json::to_vec(&stopped).unwrap();
        assert_eq!(parse(&bytes).err(), Some(rdx_words::TAILSCALE_NOT_RUNNING));
        for unusable in [
            stopped,
            tagged,
            serde_json::json!({"BackendState": "Running"}),
        ] {
            let bytes = serde_json::to_vec(&unusable).unwrap();
            assert!(parse(&bytes).is_err(), "{unusable}");
        }
    }
}
