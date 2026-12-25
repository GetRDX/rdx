//! What the interface does when the local Tailscale says something changed (the Tailscale
//! integration design, §4.5 and §4.7): it reads the status again at once, and a machine that
//! has come online is asked for its RDX status then, not at the next timed pass.
//!
//! The change carries nothing that is believed. All that follows from it is one status read
//! and, for each machine that the list showed offline and the status now shows online, one
//! status check: the same check the timed pass makes, of a machine the pass would ask next
//! anyway. A machine that was not offline, one that is still offline, one whose online state
//! is not said, and one that is left unasked is not asked here.
use super::{
    collect_peers, is_unasked, node_of, probe_devices, probe_target, seen, tracked_peers, Device,
    DeviceListReport, OnlineEvidence, Unread, PROBE_BUDGET, PROBE_TIMEOUT,
};
use crate::tracked_devices::Tracked;
use rdx_session::{HostObservation, PublicTarget};
use std::{collections::BTreeSet, future::Future};

/// The Tailscale machines of one status read, with the ones that were asked.
pub struct TailnetUpdate {
    pub devices: Vec<Device>,
    /// The Tailscale node ids of the machines whose host was asked because they came online.
    pub asked: BTreeSet<String>,
}

/// One status read for a change, narrowed to the tracked machines as a pass is. The machines
/// on `was_offline` that the status now shows online are asked for their RDX status, unless
/// `unasked` names them.
pub fn tailnet_update<F, Fut>(
    tracked: &Tracked,
    unasked: &[String],
    was_offline: &BTreeSet<String>,
    tailscale: Result<std::sync::Arc<dyn rdx_session::LocalTailscale>, super::NoProgram>,
    seen_directory: Option<&std::path::Path>,
    probe: F,
) -> Result<TailnetUpdate, Unread>
where
    F: Fn(PublicTarget, String) -> Fut,
    Fut: Future<Output = Result<HostObservation, rdx_session::Error>> + Send + 'static,
{
    let peers = tracked_peers(collect_peers(tailscale)?, tracked);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "RDX status checks could not be started.")?;
    let mut update = runtime.block_on(update_from(peers, was_offline, unasked, probe));
    // Timed-out `spawn_blocking` OS/CLI calls must not hang `Runtime::drop`.
    runtime.shutdown_background();
    seen::mark(&mut update.devices, &seen::installed(seen_directory));
    seen::record_answers(&update.devices, seen_directory);
    Ok(update)
}

async fn update_from<F, Fut>(
    peers: Vec<Device>,
    was_offline: &BTreeSet<String>,
    unasked: &[String],
    probe: F,
) -> TailnetUpdate
where
    F: Fn(PublicTarget, String) -> Fut,
    Fut: Future<Output = Result<HostObservation, rdx_session::Error>> + Send + 'static,
{
    let is_coming = |device: &Device| {
        let node = node_of(device);
        device.online == OnlineEvidence::Online
            && node.is_some_and(|node| was_offline.contains(node))
            && !is_unasked(device, unasked)
            && probe_target(device).is_some()
    };
    let (coming, mut devices): (Vec<_>, Vec<_>) = peers.into_iter().partition(is_coming);
    let asked = coming
        .iter()
        .filter_map(node_of)
        .map(str::to_owned)
        .collect();
    let mut report = DeviceListReport {
        schema_version: 2,
        devices: coming,
        // What a pass says of checks that failed or ran out is for the timed pass to say.
        warnings: Vec::new(),
    };
    probe_devices(&mut report, probe, PROBE_TIMEOUT, PROBE_BUDGET).await;
    devices.extend(report.devices);
    TailnetUpdate { devices, asked }
}

#[cfg(test)]
mod tests {
    use super::super::{parse_peers, Status};
    use super::*;
    use rdx_session::{HostIdentity, HostObservation, HostStatus};
    use std::sync::Mutex;

    fn address(last: u8) -> String {
        std::net::Ipv4Addr::new(100, 64, 0, last).to_string()
    }

    fn peers() -> Vec<Device> {
        let status = serde_json::json!({"BackendState":"Running","Self":{"ID":"self","UserID":1},"Peer":{
            "a":{"ID":"a","UserID":1,"Online":true,"TailscaleIPs":[address(1)]},
            "b":{"ID":"b","UserID":1,"Online":true,"TailscaleIPs":[address(2)]},
            "c":{"ID":"c","UserID":1,"Online":false,"TailscaleIPs":[address(3)]},
            "d":{"ID":"d","UserID":1,"Online":true,"TailscaleIPs":[address(4)]},
            "e":{"ID":"e","UserID":1,"TailscaleIPs":[address(5)]},
            "f":{"ID":"f","UserID":1,"Online":true}
        }});
        parse_peers(&serde_json::to_vec(&status).unwrap()).unwrap()
    }

    fn answer(target: PublicTarget, node: String) -> HostObservation {
        HostObservation {
            address: target.endpoints()[0].socket_addr(),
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
        }
    }

    /// The list showed all but `b` offline. Of those, `a` is online now and is asked; `b`
    /// was not offline, `c` still is, `d` is left unasked, `e` is not said to be online and
    /// `f` has no address to ask.
    #[tokio::test(start_paused = true)]
    async fn only_a_machine_that_came_online_is_asked_and_the_rest_of_the_status_is_kept() {
        let asked = Mutex::new(Vec::new());
        let was_offline: BTreeSet<_> = ["a", "c", "d", "e", "f"].map(str::to_owned).into();
        let unasked = vec!["d".to_owned()];
        let update = update_from(peers(), &was_offline, &unasked, |target, node| {
            asked.lock().unwrap().push(node.clone());
            std::future::ready(Ok(answer(target, node)))
        })
        .await;
        assert_eq!(*asked.lock().unwrap(), ["a"]);
        assert_eq!(update.asked, BTreeSet::from(["a".to_owned()]));
        let by_node = |node: &str| {
            let id = format!("tailscale:{node}");
            update
                .devices
                .iter()
                .find(|device| device.id == id)
                .unwrap()
        };
        assert_eq!(update.devices.len(), 6);
        assert_eq!(by_node("a").status, Status::Available);
        assert!(by_node("a").host_status.is_some());
        for node in ["b", "c", "d", "e", "f"] {
            assert!(by_node(node).host_status.is_none(), "{node}");
        }
        assert_eq!(by_node("c").status, Status::Offline);
    }
}
