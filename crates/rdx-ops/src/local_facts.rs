//! What one read of the local Tailscale's status establishes about this computer and about
//! how it reaches the owner's other devices, in the words of the Tailscale integration
//! design (§4.8). `rdx doctor` and the interface's Doctor tab say it, a starting host says
//! the causes under its join lines, and a failed join says them after its own reason.
//!
//! Every sentence is true of the status that was read and says nothing where nothing was
//! read: a status that cannot be read gives no cause and no route, never a guess. Nothing
//! here names a device or an address, so the report that carries it stays one that can be
//! pasted. The facts that need Tailscale's preferences or a ping (incoming connections off,
//! accepted subnet routes, a peer that is or is not reached) are not here: the seam gives
//! no such question yet.
use crate::discovery;
use crate::host_access::view;
use rdx_session::{NodeId, PeerPath, Route, TailscaleSource};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// What the local Tailscale shows as the reason RDX over Tailscale cannot work on this
/// computer, in the order the design lists them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    Stopped,
    SignedOut,
    WaitingForApproval,
    KeyExpired,
    Tagged,
    Shared,
}

/// A cause is kept in the JSON report as its sentence.
impl Serialize for Cause {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.line())
    }
}

impl Cause {
    /// The few words the interface's narrow column holds.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub fn word(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::SignedOut => "signed out",
            Self::WaitingForApproval => "needs approval",
            Self::KeyExpired => "key expired",
            Self::Tagged => "tagged",
            Self::Shared => "shared",
        }
    }

    pub fn line(self) -> &'static str {
        match self {
            Self::Stopped => "Tailscale is stopped on this computer.",
            Self::SignedOut => "Tailscale is signed out on this computer.",
            Self::WaitingForApproval => "Tailscale is waiting for approval on this computer.",
            Self::KeyExpired => "This computer's Tailscale key has expired.",
            Self::Tagged => "This computer is a tagged Tailscale device, so no RDX host lets it in and it lets nobody in.",
            Self::Shared => "This computer is a shared Tailscale device, so no RDX host lets it in and it lets nobody in.",
        }
    }
}

/// `Routes` as the JSON report carries it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RoutesReport {
    pub direct: usize,
    pub relayed: usize,
    pub peer_relay: usize,
    pub relay_regions: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_handshake_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub earliest_handshake_seconds: Option<u64>,
    pub note: String,
    /// The few words of the interface's row. Not part of the JSON report.
    #[serde(skip)]
    pub short: String,
}

/// How this computer reaches the owner's other devices that the status gives a route for.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Routes {
    pub direct: usize,
    pub relayed: usize,
    pub peer_relay: usize,
    /// The relay regions of Tailscale's own relays in use, as short codes, each once.
    pub regions: Vec<String>,
    /// The most recent and the earliest handshake among those devices, where any had one.
    pub newest_handshake: Option<Duration>,
    pub oldest_handshake: Option<Duration>,
}

impl Routes {
    /// The sentence the text report and the interface say it in.
    pub fn line(&self) -> String {
        let mut kinds = Vec::new();
        if self.direct > 0 {
            kinds.push(format!("{} connected directly", self.direct));
        }
        if self.relayed > 0 {
            let regions = if self.regions.is_empty() {
                String::new()
            } else {
                format!(" ({})", self.regions.join(", "))
            };
            kinds.push(format!(
                "{} relayed through Tailscale{regions}",
                self.relayed
            ));
        }
        if self.peer_relay > 0 {
            kinds.push(format!(
                "{} relayed through another of your devices",
                self.peer_relay
            ));
        }
        let mut line = format!(
            "Tailscale routes to your other devices: {}.",
            kinds.join(", ")
        );
        if let Some((newest, oldest)) = self.newest_handshake.zip(self.oldest_handshake) {
            let ago = |age: Duration| view::ago(age.as_secs());
            line.push_str(&format!(
                " Of those with a handshake, the latest was {} and the earliest {}.",
                ago(newest),
                ago(oldest)
            ));
        }
        line
    }

    /// The routes in the few words the interface's row holds, and the span of the
    /// handshakes after them.
    pub fn short(&self) -> String {
        let mut kinds = Vec::new();
        if self.direct > 0 {
            kinds.push(format!("{} direct", self.direct));
        }
        if self.relayed > 0 {
            let regions = if self.regions.is_empty() {
                String::new()
            } else {
                format!(" ({})", self.regions.join(", "))
            };
            kinds.push(format!("{} relayed{regions}", self.relayed));
        }
        if self.peer_relay > 0 {
            kinds.push(format!("{} via your devices", self.peer_relay));
        }
        let mut short = kinds.join(", ");
        if let Some((newest, oldest)) = self.newest_handshake.zip(self.oldest_handshake) {
            let ago = |age: Duration| view::ago(age.as_secs());
            short.push_str(&format!("; handshakes {} to {}", ago(newest), ago(oldest)));
        }
        short
    }

    /// What the JSON report keeps of it: counts, region codes and the span of handshakes in
    /// seconds, and the sentence the text report says.
    pub fn report(&self) -> RoutesReport {
        RoutesReport {
            direct: self.direct,
            relayed: self.relayed,
            peer_relay: self.peer_relay,
            relay_regions: self.regions.clone(),
            latest_handshake_seconds: self.newest_handshake.map(|age| age.as_secs()),
            earliest_handshake_seconds: self.oldest_handshake.map(|age| age.as_secs()),
            note: self.line(),
            short: self.short(),
        }
    }

    fn of(paths: &[PeerPath]) -> Option<Self> {
        let mut routes = Self::default();
        for path in paths {
            match &path.route {
                Route::Direct => routes.direct += 1,
                Route::Relayed { region } => {
                    routes.relayed += 1;
                    let code = region.as_ref().map(|region| region.as_str().to_owned());
                    if let Some(code) = code.filter(|code| !routes.regions.contains(code)) {
                        routes.regions.push(code);
                    }
                }
                Route::PeerRelay => routes.peer_relay += 1,
                Route::Unknown => continue,
            }
            let age = path.last_handshake;
            routes.newest_handshake = routes
                .newest_handshake
                .zip(age)
                .map_or(age.or(routes.newest_handshake), |(was, age)| {
                    Some(was.min(age))
                });
            routes.oldest_handshake = routes
                .oldest_handshake
                .zip(age)
                .map_or(age.or(routes.oldest_handshake), |(was, age)| {
                    Some(was.max(age))
                });
        }
        routes.regions.sort();
        (routes.direct + routes.relayed + routes.peer_relay > 0).then_some(routes)
    }
}

/// How the Tailscale is asked: the one lookup chose the local API or the program.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AskedThrough {
    Api,
    Cli,
}

impl AskedThrough {
    pub fn of(source: TailscaleSource) -> Self {
        match source {
            TailscaleSource::Api => Self::Api,
            TailscaleSource::Cli => Self::Cli,
        }
    }

    /// What the text report and the interface say. No path of this computer.
    pub fn sentence(self) -> &'static str {
        match self {
            Self::Api => "Tailscale is asked through its local API.",
            Self::Cli => "Tailscale is asked through the tailscale program.",
        }
    }

    /// The word of the JSON report, and of the interface's row.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub fn word(self) -> &'static str {
        match self {
            Self::Api => "api",
            Self::Cli => "cli",
        }
    }
}

/// What one status read establishes.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Facts {
    pub causes: Vec<Cause>,
    pub routes: Option<Routes>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
struct Status {
    backend_state: String,
    #[serde(rename = "Self")]
    local: Option<Local>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
struct Local {
    #[serde(default)]
    expired: bool,
    #[serde(default)]
    tags: Option<Vec<String>>,
    #[serde(default)]
    sharer: Option<u64>,
}

/// The causes the local Tailscale shows now, from one read of its status. Nothing where it
/// cannot be read.
pub fn read_causes() -> Vec<Cause> {
    let read = discovery::read_status();
    read.ok()
        .map(|status| causes_of(&status))
        .unwrap_or_default()
}

/// What a failed join says after its own reason, true of one read of the local Tailscale
/// now: the causes on this computer and, when the host's route is through a relay, that.
/// `node` is the Tailscale node the join named. Nothing where the status cannot be read.
pub fn join_failure_lines(node: Option<&str>) -> Vec<String> {
    let read = discovery::read_status();
    read.map_or_else(|_| Vec::new(), |status| failure_lines(&status, node))
}

fn failure_lines(status: &[u8], node: Option<&str>) -> Vec<String> {
    let causes = causes_of(status);
    let mut lines: Vec<String> = causes.iter().map(|cause| cause.line().to_owned()).collect();
    lines.extend(node.and_then(|node| relayed_line(status, node)));
    lines
}

/// The lines a read gives, unless the caller stops waiting for it: `goes_on` is asked every
/// 50 ms and a false ends the wait with no line. The read goes on in a thread of its own
/// that nothing waits for, so a Tailscale that does not answer holds nobody up.
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub fn lines_while(
    read: impl FnOnce() -> Vec<String> + Send + 'static,
    goes_on: &mut dyn FnMut() -> bool,
) -> Vec<String> {
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = send.send(read());
    });
    loop {
        match receive.recv_timeout(Duration::from_millis(50)) {
            Ok(lines) => return lines,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Vec::new(),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) if goes_on() => {}
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => return Vec::new(),
        }
    }
}

/// A failed join's own reason, with what the local Tailscale showed after it.
pub fn with_causes(reason: &str, lines: &[String]) -> String {
    std::iter::once(reason)
        .chain(lines.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The route's sentence for `node`, where the status shows it relayed.
fn relayed_line(status: &[u8], node: &str) -> Option<String> {
    let node = NodeId::try_from(node.to_owned()).ok()?;
    let path = rdx_session::peer_paths(status).remove(&node)?;
    let is_relayed = matches!(path.route, Route::Relayed { .. } | Route::PeerRelay);
    is_relayed.then(|| discovery::ListedPath::of(&path).map(|listed| listed.line()))?
}

fn causes_of(status: &[u8]) -> Vec<Cause> {
    let Ok(read) = serde_json::from_slice::<Status>(status) else {
        return Vec::new();
    };
    let mut causes = Vec::new();
    match read.backend_state.as_str() {
        "Stopped" => causes.push(Cause::Stopped),
        "NeedsLogin" => causes.push(Cause::SignedOut),
        "NeedsMachineAuth" => causes.push(Cause::WaitingForApproval),
        _ => {}
    }
    if let Some(local) = &read.local {
        if local.expired {
            causes.push(Cause::KeyExpired);
        }
        if local.tags.as_ref().is_some_and(|tags| !tags.is_empty()) {
            causes.push(Cause::Tagged);
        }
        if local.sharer.is_some_and(|sharer| sharer != 0) {
            causes.push(Cause::Shared);
        }
    }
    causes
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct PrefsReport {
    pub shields_up: bool,
    pub route_all: bool,
    pub exit_node_active: bool,
    pub warnings: Vec<String>,
}

impl PrefsReport {
    pub fn of(prefs: &rdx_session::LocalPrefs) -> Self {
        let exit_node_active = prefs.exit_node_id.is_some() || prefs.exit_node_ip.is_some();
        let mut warnings = Vec::new();
        if prefs.shields_up {
            warnings.push(rdx_words::TAILSCALE_SHIELDS_UP.to_owned());
        }
        if exit_node_active {
            warnings.push(rdx_words::TAILSCALE_EXIT_NODE.to_owned());
        }
        if prefs.route_all {
            warnings.push(rdx_words::TAILSCALE_ROUTE_ALL.to_owned());
        }
        Self {
            shields_up: prefs.shields_up,
            route_all: prefs.route_all,
            exit_node_active,
            warnings,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GrantsReport {
    pub granted_peers: usize,
    pub total_peers: usize,
    pub delegated_opt_in: bool,
    pub note: String,
}

impl GrantsReport {
    pub fn new(granted_peers: usize, total_peers: usize, delegated_opt_in: bool) -> Self {
        let delegated = if delegated_opt_in { "on" } else { "off" };
        let note = if total_peers == 0 {
            format!(
                "Tailscale grants: no other devices of yours are in Tailscale; delegated host opt-in is {delegated}."
            )
        } else {
            format!(
                "Tailscale grants: {granted_peers} of {total_peers} devices hold {} toward this computer; delegated host opt-in is {delegated}.",
                rdx_session::access::CAPABILITY
            )
        };
        Self {
            granted_peers,
            total_peers,
            delegated_opt_in,
            note,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PingPath {
    DirectUdp,
    PeerRelayUdp,
    DerpTcp,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PingSummary {
    pub path: PingPath,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub derp_region: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub note: String,
}

fn clean_derp_region(code: Option<&str>) -> Option<String> {
    let code = code?;
    let is_valid =
        !code.is_empty() && code.len() <= 8 && code.bytes().all(|b| b.is_ascii_lowercase());
    is_valid.then(|| code.to_owned())
}

impl PingSummary {
    pub fn failed(error: impl Into<String>) -> Self {
        let cleaned = discovery::safe_text(&error.into());
        let note = if cleaned.is_empty() {
            "Tailscale ping failed.".to_owned()
        } else {
            format!("Tailscale ping failed: {cleaned}")
        };
        Self {
            path: PingPath::Failed,
            derp_region: None,
            latency_ms: None,
            error: (!cleaned.is_empty()).then_some(cleaned),
            note,
        }
    }

    pub fn of(report: &rdx_session::PingReport) -> Self {
        if let Some(err) = report.err.as_deref() {
            return Self::failed(err);
        }
        let latency_ms = report
            .latency_ms
            .filter(|ms| ms.is_finite() && *ms >= 0.0)
            .map(|ms| (ms * 10.0).round() / 10.0);
        let timing = latency_ms.map_or_else(String::new, |ms| format!(" ({ms:.1} ms)"));
        if report.endpoint.is_some() {
            return Self {
                path: PingPath::DirectUdp,
                derp_region: None,
                latency_ms,
                error: None,
                note: format!("{}{timing}", rdx_words::PATH_DIRECT_UDP),
            };
        }
        if report.peer_relay.is_some() {
            return Self {
                path: PingPath::PeerRelayUdp,
                derp_region: None,
                latency_ms,
                error: None,
                note: format!("{}{timing}", rdx_words::PATH_PEER_RELAY_UDP),
            };
        }
        if report.derp_region_id.is_some() || report.derp_region_code.is_some() {
            let region = clean_derp_region(report.derp_region_code.as_deref());
            let label = rdx_words::path_derp_region(region.as_deref());
            return Self {
                path: PingPath::DerpTcp,
                derp_region: region,
                latency_ms,
                error: None,
                note: format!("{label}{timing}"),
            };
        }
        Self::failed("no route returned")
    }
}

pub fn read_causes_and_relayed(node: Option<&str>) -> (Vec<Cause>, bool) {
    let Ok(status) = discovery::read_status() else {
        return (Vec::new(), false);
    };
    let causes = causes_of(&status);
    let relayed = node.is_some_and(|node| is_relayed_node(&status, node));
    (causes, relayed)
}

pub fn is_relayed_node(status: &[u8], node: &str) -> bool {
    let Ok(node) = NodeId::try_from(node.to_owned()) else {
        return false;
    };
    let Some(path) = rdx_session::peer_paths(status).remove(&node) else {
        return false;
    };
    matches!(path.route, Route::Relayed { .. } | Route::PeerRelay)
}

impl Facts {
    /// The facts of a status answer. Nothing where it cannot be read.
    pub fn of(status: &[u8]) -> Self {
        Self {
            causes: causes_of(status),
            routes: Routes::of(&discovery::owners_paths(status)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn facts(status: serde_json::Value) -> Facts {
        Facts::of(&serde_json::to_vec(&status).unwrap())
    }

    fn own(extra: serde_json::Value) -> serde_json::Value {
        let mut own = json!({"ID": "self", "UserID": 1});
        for (key, value) in extra.as_object().unwrap() {
            own[key] = value.clone();
        }
        own
    }

    #[test]
    fn the_status_names_the_causes_in_the_designs_order_and_nothing_it_does_not_show() {
        let running = |extra| json!({"BackendState": "Running", "Self": own(extra)});
        for (status, expected) in [
            (running(json!({})), vec![]),
            (running(json!({"Expired": true})), vec![Cause::KeyExpired]),
            (
                running(json!({"Tags": ["tag:server"]})),
                vec![Cause::Tagged],
            ),
            (running(json!({"Tags": []})), vec![]),
            (running(json!({"Sharer": 7})), vec![Cause::Shared]),
            (
                running(json!({"Expired": true, "Tags": ["tag:a"], "Sharer": 7})),
                vec![Cause::KeyExpired, Cause::Tagged, Cause::Shared],
            ),
            (
                json!({"BackendState": "Stopped", "Self": own(json!({}))}),
                vec![Cause::Stopped],
            ),
            (
                json!({"BackendState": "NeedsLogin"}),
                vec![Cause::SignedOut],
            ),
            (
                json!({"BackendState": "NeedsMachineAuth"}),
                vec![Cause::WaitingForApproval],
            ),
            (
                json!({"BackendState": "NeedsLogin", "Self": own(json!({"Expired": true}))}),
                vec![Cause::SignedOut, Cause::KeyExpired],
            ),
            // States the design has no sentence for say nothing.
            (json!({"BackendState": "Starting"}), vec![]),
            (json!({"BackendState": "NoState"}), vec![]),
        ] {
            assert_eq!(facts(status.clone()).causes, expected, "{status}");
        }
    }

    #[test]
    fn a_status_that_cannot_be_read_establishes_nothing() {
        for bytes in [&b""[..], b"not json", br#"{"BackendState": 3}"#, b"[]"] {
            assert_eq!(Facts::of(bytes), Facts::default());
        }
    }

    /// A failed join adds what the status shows: the causes on this computer, and the relay
    /// the named host is reached through. A direct route, an idle peer and a peer the status
    /// does not list add nothing, and a status that cannot be read adds nothing.
    #[test]
    fn a_failed_join_adds_the_causes_and_the_relayed_route_of_the_host_it_named() {
        let status = |peers, backend: &str, extra| {
            let mut status = with_peers(peers);
            status["BackendState"] = json!(backend);
            status["Self"] = own(extra);
            serde_json::to_vec(&status).unwrap()
        };
        let peers = || {
            vec![
                peer("far", json!({"Relay": "fra", "Active": true})),
                peer("near", json!({"CurAddr": "192.0.2.10:41641"})),
                peer("idle", json!({"Relay": "fra"})),
                peer("hop", json!({"PeerRelay": "192.0.2.20:3478"})),
            ]
        };
        let running = status(peers(), "Running", json!({}));
        let relayed = "Relayed through Tailscale (fra): expect higher latency";
        let hop = "Relayed through another of your devices";
        for (node, expected) in [
            (Some("far"), vec![relayed]),
            (Some("hop"), vec![hop]),
            (Some("near"), vec![]),
            (Some("idle"), vec![]),
            (Some("missing"), vec![]),
            (Some("not a node id"), vec![]),
            (None, vec![]),
        ] {
            assert_eq!(failure_lines(&running, node), expected, "{node:?}");
        }
        let stopped = status(peers(), "Stopped", json!({"Expired": true}));
        assert_eq!(
            failure_lines(&stopped, None),
            [
                "Tailscale is stopped on this computer.",
                "This computer's Tailscale key has expired."
            ]
        );
        assert!(failure_lines(b"not json", Some("far")).is_empty());
        let lines = failure_lines(&stopped, None);
        assert_eq!(
            with_causes("The host connection failed.", &lines),
            "The host connection failed. Tailscale is stopped on this computer. This computer's Tailscale key has expired."
        );
        assert_eq!(
            with_causes("The host connection failed.", &[]),
            "The host connection failed."
        );
    }

    fn peer(id: &str, extra: serde_json::Value) -> (String, serde_json::Value) {
        let mut peer = json!({"ID": id, "UserID": 1, "Online": true});
        for (key, value) in extra.as_object().unwrap() {
            peer[key] = value.clone();
        }
        (id.to_owned(), peer)
    }

    fn with_peers(peers: Vec<(String, serde_json::Value)>) -> serde_json::Value {
        json!({
            "BackendState": "Running",
            "Self": own(json!({})),
            "Peer": peers.into_iter().collect::<serde_json::Map<_, _>>(),
        })
    }

    /// The routes are of the owner's other devices, counted by kind, with the relays'
    /// region codes and the span of the handshakes, and they name no device.
    #[test]
    fn the_routes_count_the_owners_other_devices_by_how_they_are_reached() {
        let direct =
            json!({"CurAddr": "192.0.2.10:41641", "LastHandshake": "2021-03-04T05:06:07Z"});
        let relay = |region: &str| json!({"Relay": region, "Active": true, "LastHandshake": "2020-01-02T03:04:05Z"});
        let status = with_peers(vec![
            peer("a", direct.clone()),
            peer("b", direct),
            peer("c", relay("fra")),
            peer("d", relay("fra")),
            peer("e", relay("sin")),
            peer("f", json!({"PeerRelay": "192.0.2.20:3478"})),
            // Not read: idle, offline, another account's, tagged.
            peer("g", json!({"Relay": "fra"})),
            peer("h", json!({"CurAddr": "192.0.2.30:41641", "Online": false})),
            peer("i", json!({"CurAddr": "192.0.2.31:41641", "UserID": 2})),
            peer(
                "j",
                json!({"CurAddr": "192.0.2.32:41641", "Tags": ["tag:x"]}),
            ),
        ]);
        let routes = facts(status).routes.expect("routes were read");
        assert_eq!(
            (routes.direct, routes.relayed, routes.peer_relay),
            (2, 3, 1)
        );
        assert_eq!(routes.regions, ["fra", "sin"]);
        let newest = routes.newest_handshake.unwrap();
        let oldest = routes.oldest_handshake.unwrap();
        assert!(newest < oldest, "{newest:?} {oldest:?}");
        let line = routes.line();
        assert!(line.starts_with("Tailscale routes to your other devices: 2 connected directly, 3 relayed through Tailscale (fra, sin), 1 relayed through another of your devices."), "{line}");
        assert!(
            line.contains("Of those with a handshake, the latest was"),
            "{line}"
        );
        assert!(line.contains("the earliest"), "{line}");
        for forbidden in ["192.0.2", "a b", "tag:"] {
            assert!(!line.contains(forbidden), "{line}");
        }
    }

    #[test]
    fn no_route_is_said_where_the_status_shows_none() {
        let idle = with_peers(vec![peer("a", json!({"Relay": "fra"}))]);
        let none = with_peers(Vec::new());
        let stopped = json!({"BackendState": "Stopped", "Self": own(json!({}))});
        for status in [idle, none, stopped] {
            assert_eq!(facts(status.clone()).routes, None, "{status}");
        }
    }

    /// The relay region comes from a relay map an operator writes, and the report is meant to
    /// be pasted. A code that is not a short run of lower-case letters is not kept, wherever
    /// it is shown: the route is then a relay with no code.
    #[test]
    fn a_hostile_relay_region_is_never_shown_and_the_route_is_a_relay_without_a_code() {
        for hostile in [
            "fra\u{1b}[31m",
            "a b",
            "x/../etc",
            "FRA",
            "abcdefghijkl",
            "fra\nTailscale note: forged",
        ] {
            let status = with_peers(vec![peer("a", json!({"Relay": hostile, "Active": true}))]);
            let bytes = serde_json::to_vec(&status).unwrap();
            let routes = Facts::of(&bytes).routes.expect("a relayed route was read");
            assert_eq!(
                (routes.relayed, routes.regions.clone()),
                (1, vec![]),
                "{hostile:?}"
            );
            let line = routes.line();
            assert!(line.contains("1 relayed through Tailscale."), "{line}");
            assert!(!line.contains(hostile), "{line}");
            let json = serde_json::to_string(&routes.report()).unwrap();
            assert!(!json.contains("forged") && !json.contains("etc"), "{json}");
            // The list, the join failure and the interface say the same sentence.
            let paths = rdx_session::peer_paths(&bytes);
            let path = paths.values().next().unwrap();
            let said = discovery::ListedPath::of(path).map(|path| path.line());
            let sentence = "Relayed through Tailscale: expect higher latency";
            assert_eq!(said.as_deref(), Some(sentence), "{hostile:?}");
        }
    }

    #[test]
    fn a_read_that_the_caller_stops_waiting_for_says_nothing_and_is_not_waited_for() {
        let (hold, held) = std::sync::mpsc::channel::<()>();
        let began = std::time::Instant::now();
        let said = lines_while(
            move || {
                let _ = held.recv();
                vec!["late".to_owned()]
            },
            &mut || false,
        );
        assert!(said.is_empty());
        assert!(began.elapsed() < Duration::from_secs(2));
        drop(hold);
        // A read that ends while the caller still waits is said, and the caller is asked
        // meanwhile.
        let asked = std::cell::Cell::new(0);
        let (release, released) = std::sync::mpsc::channel();
        let said = lines_while(
            move || {
                released
                    .recv_timeout(Duration::from_secs(2))
                    .expect("caller did not poll before the deadline");
                vec!["early".to_owned()]
            },
            &mut || {
                asked.set(asked.get() + 1);
                if asked.get() == 1 {
                    release.send(()).expect("reader stopped before release");
                }
                true
            },
        );
        assert_eq!(said, ["early"]);
        assert!(asked.get() >= 1);
    }

    #[test]
    fn prefs_report_warns_on_shields_up_exit_node_and_route_all() {
        let prefs = rdx_session::LocalPrefs {
            shields_up: true,
            route_all: true,
            exit_node_id: Some("node-exit".to_owned()),
            exit_node_ip: None,
            corp_dns: true,
        };
        let report = PrefsReport::of(&prefs);
        assert!(report.shields_up);
        assert!(report.route_all);
        assert!(report.exit_node_active);
        assert_eq!(
            report.warnings,
            [
                rdx_words::TAILSCALE_SHIELDS_UP,
                rdx_words::TAILSCALE_EXIT_NODE,
                rdx_words::TAILSCALE_ROUTE_ALL,
            ]
        );
        let clean = PrefsReport::of(&rdx_session::LocalPrefs::default());
        assert!(clean.warnings.is_empty());
        assert!(!clean.exit_node_active);
    }

    #[test]
    fn grants_report_summarizes_counts_and_delegated_state() {
        let report = GrantsReport::new(2, 3, false);
        assert_eq!(
            report.note,
            "Tailscale grants: 2 of 3 devices hold getrdx.io/cap/rdx toward this computer; delegated host opt-in is off."
        );
        let empty = GrantsReport::new(0, 0, true);
        assert!(empty.note.contains("delegated host opt-in is on."));
    }

    #[test]
    fn ping_summary_distinguishes_direct_peer_relay_derp_and_errors_without_raw_endpoints() {
        let direct = PingSummary::of(&rdx_session::PingReport {
            endpoint: Some("192.0.2.10:41641".to_owned()),
            latency_ms: Some(4.26),
            ..Default::default()
        });
        assert_eq!(direct.path, PingPath::DirectUdp);
        assert_eq!(direct.latency_ms, Some(4.3));
        assert_eq!(direct.note, "Direct UDP (4.3 ms)");
        assert!(!direct.note.contains("192.0.2.10"));

        let peer_relay = PingSummary::of(&rdx_session::PingReport {
            peer_relay: Some("192.0.2.20:3478".to_owned()),
            latency_ms: Some(12.0),
            ..Default::default()
        });
        assert_eq!(peer_relay.path, PingPath::PeerRelayUdp);
        assert_eq!(peer_relay.note, "Peer Relay UDP (12.0 ms)");
        assert!(!peer_relay.note.contains("192.0.2.20"));

        let derp = PingSummary::of(&rdx_session::PingReport {
            derp_region_id: Some(4),
            derp_region_code: Some("fra".to_owned()),
            latency_ms: Some(38.4),
            ..Default::default()
        });
        assert_eq!(derp.path, PingPath::DerpTcp);
        assert_eq!(derp.derp_region.as_deref(), Some("fra"));
        assert_eq!(derp.note, "DERP TCP (fra) (38.4 ms)");

        let hostile_derp = PingSummary::of(&rdx_session::PingReport {
            derp_region_id: Some(4),
            derp_region_code: Some("FRA\u{1b}[31m".to_owned()),
            latency_ms: Some(50.0),
            ..Default::default()
        });
        assert_eq!(hostile_derp.derp_region, None);
        assert_eq!(hostile_derp.note, "DERP TCP (50.0 ms)");

        let failed = PingSummary::of(&rdx_session::PingReport {
            err: Some("timed out".to_owned()),
            ..Default::default()
        });
        assert_eq!(failed.path, PingPath::Failed);
        assert!(failed.note.contains("timed out"));
    }
}
