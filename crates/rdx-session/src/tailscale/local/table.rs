//! One table over the path from admission's questions to what a host does with the peer,
//! fed to every backend (the Tailscale integration design, §8, "Both backends").
//!
//! The tables beside the parsers are over answers that were already read. What a backend
//! can get wrong lies before that: which question it puts, which answer it hands back for
//! which question, and what it makes of a reply. So each row here says what a stand-in for
//! the local Tailscale answers to the three questions of one admission, and what must come
//! of it: the real backend asks the stand-in, and the code above the seam judges.
//!
//! A backend's tests feed it by implementing [`Driver`] and calling [`run`] once. The rows
//! are not the backend's to change: a backend that needs another answer for a row is wrong.
//!
//! What a row comes to is read here the way a host reads it, and two of the outcomes are
//! this table's own putting together of `verify_addresses` and `access::decide`: `Admitted`
//! and the refusal of this computer's own node. They show that a backend hands admission
//! what it needs to come to them. That a host-role connection is judged in the one
//! constructor and nowhere else (invariant 1) is not shown here: the constructor's own
//! tests in `connection.rs` hold that.

use crate::{
    access::{self, Denial, Origin, Refusal, CAPABILITY},
    connection::ConnectionIdentity,
    tailscale::{Authority, Unverified},
    Error, LocalTailscale, NodeId, PeerPath, RelayRegion, Route,
};
use serde_json::{json, Value};
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

/// What the stand-in for the local Tailscale says during one row.
pub(crate) struct StandIn {
    /// This computer's end of the connection. `whois` is asked about it as an address.
    pub local: IpAddr,
    /// The peer's end. `whois` is asked about it as an address and port.
    pub peer: SocketAddr,
    /// The reply to `status`, to `whois` about `local` and to `whois` about `peer`, for the
    /// protocol TCP. The stand-in answers each with these bytes, complete and successful,
    /// and gives no answer to any other question.
    pub status: Vec<u8>,
    pub own: Vec<u8>,
    /// None where the stand-in gives no answer about the peer either: it fails that
    /// question the way its kind fails one it has nothing to say to.
    pub remote: Option<Vec<u8>>,
}

/// A backend under the table.
pub(crate) trait Driver {
    /// The real backend, asking a stand-in of its own kind that says what `said` holds. It
    /// is called once for each row, and what it returns is asked only during that row.
    async fn backend(&mut self, said: &StandIn) -> Arc<dyn LocalTailscale>;
}

/// What comes of a row.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    /// Both ends are verified and a host lets the peer in.
    Admitted,
    /// Both ends are verified and a host refuses the peer.
    Refused(Denial),
    /// The answer about the peer was read and does not show a device of the owner's.
    NotTheOwners,
    /// There is nothing to judge the peer by, which is no refusal of it.
    Unanswered(Error),
}

const HOST: &str = "192.0.2.1";
const CLIENT: &str = "192.0.2.2";
const PORT: u16 = 49152;

fn status() -> Value {
    json!({"BackendState": "Running", "Self": {"ID": "host-fixture", "UserID": 7,
        "TailscaleIPs": [HOST]}})
}

/// A whois answer about the node `id` of the owner at `ip`, holding `cap_map`.
fn whois(id: &str, ip: &str, cap_map: Value) -> Value {
    json!({"Node": {"StableID": id, "User": 7, "Addresses": [format!("{ip}/32")],
        "MachineAuthorized": true}, "UserProfile": {"ID": 7}, "CapMap": cap_map})
}

fn granted() -> Value {
    json!({ CAPABILITY: [] })
}

/// A row whose peer is another device, of which the local Tailscale says `remote`.
fn from_another(remote: Value) -> StandIn {
    said(format!("{CLIENT}:{PORT}"), remote)
}

fn said(peer: String, remote: Value) -> StandIn {
    let bytes = |value: Value| serde_json::to_vec(&value).unwrap();
    StandIn {
        local: HOST.parse().unwrap(),
        peer: peer.parse().unwrap(),
        status: bytes(status()),
        own: bytes(whois("host-fixture", HOST, Value::Null)),
        remote: Some(bytes(remote)),
    }
}

type Row = (String, StandIn, Outcome);

/// A whois answer about the other device, holding `cap_map`.
fn client(cap_map: Value) -> Value {
    whois("client-fixture", CLIENT, cap_map)
}

fn rows() -> Vec<Row> {
    let mut rows = vec![
        (
            "a granted peer".to_owned(),
            from_another(client(granted())),
            Outcome::Admitted,
        ),
        (
            "a peer without the capability".to_owned(),
            from_another(client(Value::Null)),
            Outcome::Refused(Denial::Device(Refusal::NotGranted)),
        ),
    ];
    rows.extend(rejected_identities());
    rows.extend(unreadable_answers());
    rows.extend(unreadable_capabilities());
    // The host's own node at the far end, from its own address and holding the capability.
    let itself = said(
        format!("{HOST}:{PORT}"),
        whois("host-fixture", HOST, granted()),
    );
    let own_computer = Outcome::Refused(Denial::ThisComputer);
    rows.push(("the host's own node".to_owned(), itself, own_computer));
    // A backend with nothing to say of the peer has not said that the peer is somebody
    // else's: a session in use goes on to its next look, and does not end as a stranger's.
    let silent = StandIn {
        remote: None,
        ..from_another(client(granted()))
    };
    let unanswered = Outcome::Unanswered(Error::DaemonUnavailable);
    rows.push(("no answer about the peer".to_owned(), silent, unanswered));
    rows
}

/// Each identity that is rejected holds the capability, which must rescue none of them.
fn rejected_identities() -> Vec<Row> {
    let mut rows = Vec::new();
    for (key, value) in [
        ("StableID", json!("")),
        ("User", json!(8)),
        ("Tags", json!(["tag:server"])),
        ("MachineAuthorized", json!(false)),
        ("Sharer", json!(8)),
        ("Expired", json!(true)),
        ("Addresses", json!(["192.0.2.0/24"])),
    ] {
        let mut remote = client(granted());
        remote["Node"][key] = value;
        let row = from_another(remote);
        rows.push((
            format!("a granted peer with {key}"),
            row,
            Outcome::NotTheOwners,
        ));
    }
    let mut remote = client(granted());
    remote["UserProfile"]["ID"] = json!(8);
    let row = from_another(remote);
    rows.push((
        "another user's profile".to_owned(),
        row,
        Outcome::NotTheOwners,
    ));
    rows
}

/// An answer that lacks what identity is read from cannot be read, whatever it grants, and
/// that is no refusal of the peer.
fn unreadable_answers() -> Vec<Row> {
    let unreadable = |key: &str| {
        let mut remote = client(granted());
        remote["Node"].as_object_mut().unwrap().remove(key);
        let unread = Outcome::Unanswered(Error::Unauthorized);
        (format!("no {key}"), from_another(remote), unread)
    };
    ["StableID", "User", "Addresses"]
        .into_iter()
        .map(unreadable)
        .collect()
}

/// A capability value this build cannot read admits nobody.
fn unreadable_capabilities() -> Vec<Row> {
    let held = |value: Value| json!({ CAPABILITY: value });
    let values = [
        held(json!([{"x": 1}])),
        held(json!([{}, {"x": 1}])),
        held(json!([1])),
        held(json!([null])),
        held(json!({})),
        held(json!("yes")),
        json!([]),
    ];
    let refused = |cap_map: Value| {
        let name = format!("a capability that reads {cap_map}");
        let not_understood = Outcome::Refused(Denial::Device(Refusal::GrantNotUnderstood));
        (name, from_another(client(cap_map)), not_understood)
    };
    values.into_iter().map(refused).collect()
}

/// What a host makes of the connection `said` is about, through `tailscale`: admission's
/// own questions and checks, and then the access rule.
async fn outcome(tailscale: Arc<dyn LocalTailscale>, said: &StandIn) -> Outcome {
    let authority = Authority::asking(tailscale);
    let verified = match authority.verify_addresses(said.local, said.peer).await {
        Ok(verified) => verified,
        Err(Unverified::Peer) => return Outcome::NotTheOwners,
        Err(Unverified::Unanswered(error)) => return Outcome::Unanswered(error),
    };
    let capability = verified.peer.capability;
    let origin = match ConnectionIdentity::try_from(verified.connection) {
        Ok(identity) if identity.is_self_tailscale_peer() => Origin::ThisComputer,
        Ok(_) => Origin::AnotherDevice,
        Err(error) => return Outcome::Unanswered(error),
    };
    match access::decide(origin, capability) {
        Ok(()) => Outcome::Admitted,
        Err(denial) => Outcome::Refused(denial),
    }
}

/// The node a path row asks about, and the node id the stand-in's entry for it holds.
const LISTED: &str = "peer-fixture";

/// A row of the path table: what the stand-in's status lists, and the path that must come
/// of it for [`LISTED`].
type PathRow = (&'static str, Value, PeerPath);

/// A status entry of the node [`LISTED`]: online and not in use, with the home relay that
/// Tailscale lists for every peer and no current address.
fn listed() -> Value {
    json!({"ID": LISTED, "Online": true, "Active": false, "CurAddr": "", "Relay": "fra",
        "PeerRelay": ""})
}

fn with(fields: Value) -> Value {
    let mut entry = listed();
    entry
        .as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    entry
}

fn path(route: Route, online: bool) -> PeerPath {
    PeerPath {
        route,
        last_handshake: None,
        online,
    }
}

fn relayed(region: Option<&str>) -> Route {
    Route::Relayed {
        region: region.map(|code| RelayRegion::new(code).unwrap()),
    }
}

/// What `status` makes of one peer's entry, per the design's §4.6. The home relay is listed
/// for every peer, also an idle or an offline one, so a relayed route needs the peer to be
/// in use. Each endpoint string below is from the documentation ranges and is never part
/// of what comes of the row.
fn path_rows() -> Vec<PathRow> {
    let unknown = |online| path(Route::Unknown, online);
    let direct = json!({"CurAddr": "192.0.2.7:41641", "Active": true});
    let in_use = json!({"Active": true});
    vec![
        (
            "a direct address",
            with(direct.clone()),
            path(Route::Direct, true),
        ),
        (
            "a direct address of a peer that is not in use",
            with(json!({"CurAddr": "192.0.2.7:41641"})),
            path(Route::Direct, true),
        ),
        (
            "a peer in use with only the home relay",
            with(in_use.clone()),
            path(relayed(Some("fra")), true),
        ),
        (
            "a relay that is not a region code",
            with(json!({"Active": true, "Relay": "192.0.2.9:3478"})),
            path(relayed(None), true),
        ),
        (
            "a peer relay",
            with(json!({"Active": true, "PeerRelay": "192.0.2.8:40000:vni:7"})),
            path(Route::PeerRelay, true),
        ),
        (
            "an idle peer with only the home relay",
            listed(),
            unknown(true),
        ),
        (
            "an offline peer that lists an address and a relay",
            with(json!({"Online": false, "Active": true, "CurAddr": "192.0.2.7:41641"})),
            unknown(false),
        ),
        (
            "a direct address and a peer relay",
            with(json!({"Active": true, "CurAddr": "192.0.2.7:41641",
                "PeerRelay": "192.0.2.8:40000:vni:7"})),
            unknown(true),
        ),
        (
            "a peer in use with no relay and no address",
            with(json!({"Active": true, "Relay": ""})),
            unknown(true),
        ),
        (
            "an entry whose address is not text",
            with(json!({"Active": true, "CurAddr": 7})),
            unknown(false),
        ),
    ]
}

/// The status of a stand-in that lists `entries` as the peers.
fn peers_status(entries: Vec<Value>) -> Vec<u8> {
    let mut value = status();
    value["Peer"] = Value::Object(
        entries
            .into_iter()
            .enumerate()
            .map(|(index, entry)| (format!("nodekey:{index}"), entry))
            .collect(),
    );
    serde_json::to_vec(&value).unwrap()
}

fn path_stand_in(status: Vec<u8>) -> StandIn {
    StandIn {
        status,
        remote: None,
        ..from_another(client(granted()))
    }
}

/// Feeds every row to the driver's backend. One row after another, since a driver may keep
/// one stand-in and change what it says.
pub(crate) async fn run(driver: &mut impl Driver) {
    for (name, said, expected) in rows() {
        let tailscale = driver.backend(&said).await;
        assert_eq!(outcome(tailscale, &said).await, expected, "{name}");
    }
    run_paths(driver).await;
}

/// The path table: a peer's path comes of the status entry for that peer and of nothing
/// else, and is the same whichever backend answered.
async fn run_paths(driver: &mut impl Driver) {
    let node = NodeId::try_from(LISTED.to_owned()).unwrap();
    for (name, entry, expected) in path_rows() {
        let tailscale = driver
            .backend(&path_stand_in(peers_status(vec![entry])))
            .await;
        assert_eq!(tailscale.path(&node).await, Ok(expected), "{name}");
    }
    let other = json!({"ID": "other-fixture", "Online": true, "Active": true,
        "CurAddr": "192.0.2.7:41641"});
    let unlisted = peers_status(vec![other.clone()]);
    let tailscale = driver.backend(&path_stand_in(unlisted)).await;
    let missing = path(Route::Unknown, false);
    assert_eq!(
        tailscale.path(&node).await,
        Ok(missing),
        "a peer the status does not list"
    );
    // Two entries for one node say two things of it, and neither is believed.
    let twice = peers_status(vec![
        with(json!({"CurAddr": "192.0.2.7:41641", "Active": true})),
        listed(),
    ]);
    let tailscale = driver.backend(&path_stand_in(twice)).await;
    assert_eq!(
        tailscale.path(&node).await,
        Ok(path(Route::Unknown, false)),
        "two entries of a node"
    );
    // A status that cannot be read says nothing of any peer, and is not a refusal of one.
    let unreadable = path_stand_in(b"not json".to_vec());
    let tailscale = driver.backend(&unreadable).await;
    assert_eq!(
        tailscale.path(&node).await,
        Ok(path(Route::Unknown, false)),
        "an unreadable status"
    );
}
