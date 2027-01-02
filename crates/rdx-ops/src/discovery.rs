use crate::local_facts::Facts;
use crate::tracked_devices::Tracked;
pub use rdx_devices::discovery::*;
use rdx_session::{HostObservation, LocalTailscale, TailscaleSource};
use std::{
    env,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::Arc,
};

/// The local Tailscale RDX asks on this computer, or why it asks none: what the one lookup
/// gives, which is the lookup a host asks by. Everything here that reads Tailscale comes
/// through this, so a command or the interface never shows what a Tailscale said that the
/// host on the same computer would not ask.
pub fn tailscale() -> Result<Arc<dyn LocalTailscale>, NoProgram> {
    lookup().map(|(_, local)| local)
}

/// What the one lookup gives, with the way the Tailscale is asked (the local API or the
/// command). Only the lookup says which, so it is kept here with what it found.
fn lookup() -> Result<(TailscaleSource, Arc<dyn LocalTailscale>), NoProgram> {
    match rdx_session::find_local_tailscale() {
        Ok(found) => Ok((found.source(), found.into_local())),
        Err(none) => Err(NoProgram::of(&none)),
    }
}

/// The state directory the caller chose to isolate this run from the computer's own RDX state.
pub fn state_dir_override() -> Option<PathBuf> {
    env::var_os("RDX_STATE_DIR").map(PathBuf::from)
}

/// Where this computer's RDX state is kept: the device history and the pairing names.
pub fn state_dir() -> Result<PathBuf, &'static str> {
    if let Some(path) = state_dir_override() {
        return Ok(path);
    }
    let home = || env::var_os("HOME").map(PathBuf::from);
    if cfg!(windows) {
        env::var_os("LOCALAPPDATA")
            .map(|p| PathBuf::from(p).join("rdx"))
            .ok_or("Local application data directory is unavailable.")
    } else if cfg!(target_os = "macos") {
        home()
            .map(|p| p.join("Library/Application Support/rdx"))
            .ok_or("Home directory is unavailable.")
    } else {
        env::var_os("XDG_STATE_HOME")
            .map(|p| PathBuf::from(p).join("rdx"))
            .or_else(|| home().map(|p| p.join(".local/state/rdx")))
            .ok_or("State directory is unavailable.")
    }
}

pub fn read_status() -> Result<Vec<u8>, Unread> {
    rdx_devices::discovery::read_status(tailscale())
}

struct LocalStatusRead {
    source: Option<TailscaleSource>,
    local: Option<Arc<dyn LocalTailscale>>,
    status: Result<Vec<u8>, Unread>,
}

fn read_status_with_local() -> LocalStatusRead {
    match lookup() {
        Ok((source, local)) => {
            let status = rdx_devices::discovery::read_status(Ok(Arc::clone(&local)));
            LocalStatusRead {
                source: Some(source),
                local: Some(local),
                status,
            }
        }
        Err(none) => LocalStatusRead {
            source: None,
            local: None,
            status: Err(none.into()),
        },
    }
}

pub struct TailscaleReport {
    pub state: TailscaleState,
    pub no_program: Option<NoProgram>,
    pub source: Option<TailscaleSource>,
    pub facts: Option<Facts>,
    pub prefs: Option<crate::local_facts::PrefsReport>,
    pub grants: Option<crate::local_facts::GrantsReport>,
}

pub fn read_prefs(local: &dyn LocalTailscale) -> Option<rdx_session::LocalPrefs> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    runtime
        .block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(3), local.prefs()).await
        })
        .ok()?
        .ok()
}

pub fn read_grants_summary(
    local: Arc<dyn LocalTailscale>,
) -> Option<crate::local_facts::GrantsReport> {
    let reading = rdx_devices::discovery::tailnet::read_with(local).ok()?;
    let peers: Vec<&_> = reading.tailnet.peers.iter().collect();
    let capabilities = reading.capabilities(&peers);
    let granted_peers = capabilities
        .into_iter()
        .filter(|cap| {
            matches!(
                cap,
                Some(
                    rdx_session::access::Capability::LegacyFull
                        | rdx_session::access::Capability::Structured(_)
                )
            )
        })
        .count();
    let delegated_opt_in = if state_dir_override().is_some() {
        false
    } else {
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        {
            rdx_session::access::delegated::installed().is_allowed()
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
        {
            false
        }
    };
    Some(crate::local_facts::GrantsReport::new(
        granted_peers,
        peers.len(),
        delegated_opt_in,
    ))
}

pub fn ping_device(device: &str) -> crate::local_facts::PingSummary {
    let local = match tailscale() {
        Ok(local) => local,
        Err(none) => return crate::local_facts::PingSummary::failed(none.lines().join(" ")),
    };
    let status = match rdx_devices::discovery::read_status(Ok(Arc::clone(&local))) {
        Ok(bytes) => bytes,
        Err(unread) => return crate::local_facts::PingSummary::failed(unread.to_string()),
    };
    let target = match rdx_session::PublicTarget::from_status(&status, device) {
        Ok(target) => target,
        Err(error) => return crate::local_facts::PingSummary::failed(error.to_string()),
    };
    let Some(ip) = target
        .endpoints()
        .first()
        .map(|endpoint| endpoint.socket_addr().ip())
    else {
        return crate::local_facts::PingSummary::failed("no Tailscale address found for device");
    };
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return crate::local_facts::PingSummary::failed("could not start ping runtime");
    };
    match runtime.block_on(async {
        tokio::time::timeout(std::time::Duration::from_secs(6), local.ping(ip)).await
    }) {
        Ok(Ok(report)) => crate::local_facts::PingSummary::of(&report),
        Ok(Err(_)) => crate::local_facts::PingSummary::failed(
            "local Tailscale ping is unavailable on this backend",
        ),
        Err(_) => crate::local_facts::PingSummary::failed("timed out waiting for ping response"),
    }
}

pub fn tailscale_state() -> TailscaleReport {
    let LocalStatusRead {
        source,
        local,
        status: read,
    } = read_status_with_local();
    let state = rdx_devices::discovery::tailscale_state_from(&read);
    let facts = read.as_deref().ok().map(Facts::of);
    let (prefs, grants) = match local {
        Some(local) if state == TailscaleState::Running => {
            let prefs = read_prefs(local.as_ref()).map(|p| crate::local_facts::PrefsReport::of(&p));
            let has_blocker = facts.as_ref().is_some_and(|f| !f.causes.is_empty());
            let grants = if has_blocker {
                None
            } else {
                read_grants_summary(local)
            };
            (prefs, grants)
        }
        Some(local) => (
            read_prefs(local.as_ref()).map(|p| crate::local_facts::PrefsReport::of(&p)),
            None,
        ),
        None => (None, None),
    };
    let no_program = match read {
        Err(Unread::NoProgram(none)) => Some(none),
        Err(Unread::Failed(_)) | Ok(_) => None,
    };
    TailscaleReport {
        state,
        no_program,
        source,
        facts,
        prefs,
        grants,
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub fn tailscale_local() -> TailscaleLocal {
    rdx_devices::discovery::tailscale_local_from(&read_status())
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub fn tailscale_machines() -> Result<Vec<Machine>, Unread> {
    rdx_devices::discovery::tailscale_machines(tailscale())
}

/// Where the names given to Tailscale machines are kept: the channel's folder, as the RDX app
/// keeps them; none in an isolated run.
pub fn names_directory() -> Option<PathBuf> {
    seen_directory()
}

fn seen_directory() -> Option<PathBuf> {
    directory_of(
        state_dir_override().is_some(),
        rdx_control::installed_lan_root(),
    )
}

fn directory_of(is_isolated: bool, lan_root: std::io::Result<PathBuf>) -> Option<PathBuf> {
    if is_isolated {
        return None;
    }
    lan_root.ok()?.parent().map(Path::to_path_buf)
}

/// The external inventory used by both list front-ends. The installed implementation owns
/// lookup and the pairing store; the library receives only their checked results.
pub trait Inventory {
    fn state_directory(&self) -> Result<PathBuf, &'static str> {
        state_dir()
    }

    fn local_tailscale(&self) -> Result<Arc<dyn LocalTailscale>, NoProgram> {
        tailscale()
    }

    fn own_addresses(&self) -> Vec<IpAddr> {
        crate::this_computer::lan_addresses()
    }

    fn seen_directory(&self) -> Option<PathBuf> {
        seen_directory()
    }

    fn is_isolated(&self) -> bool {
        state_dir_override().is_some()
    }

    fn saved_lan(&self, own: &[IpAddr]) -> std::io::Result<saved_lan::SavedLan>;
}

pub struct InstalledInventory;

impl Inventory for InstalledInventory {
    fn saved_lan(&self, own: &[IpAddr]) -> std::io::Result<saved_lan::SavedLan> {
        saved_lan::read(own)
    }
}

fn list_without_saved_lan(
    inventory: &impl Inventory,
    tracked: &Tracked,
    unasked: &[String],
) -> Result<DeviceListReport, &'static str> {
    let history = rdx_devices::discovery::read_history(&inventory.state_directory()?)?;
    let own = inventory.own_addresses();
    let tailscale = inventory.local_tailscale().map(read_once);
    let probe = status_check(&tailscale);
    rdx_devices::discovery::list(
        tracked,
        unasked,
        tailscale,
        &own,
        inventory.seen_directory().as_deref(),
        history,
        probe,
    )
}

/// What one status check of a list answers, once it has.
type StatusAnswer = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<HostObservation, rdx_session::Error>> + Send>,
>;

/// The status check of each machine of a list that read its machines from `tailscale`, which
/// asks that same Tailscale.
pub fn status_check(
    tailscale: &Result<Arc<dyn LocalTailscale>, NoProgram>,
) -> impl Fn(rdx_session::PublicTarget, String) -> StatusAnswer + Send {
    let asked = tailscale.as_ref().ok().cloned();
    move |target, _node| Box::pin(query_status(target, asked.clone()))
}

/// One status check of a list, asking the Tailscale the list read its machines from. A list
/// without one has no machine to check, so a check without one has nothing to ask.
async fn query_status(
    target: rdx_session::PublicTarget,
    tailscale: Option<Arc<dyn LocalTailscale>>,
) -> Result<HostObservation, rdx_session::Error> {
    match tailscale {
        Some(tailscale) => {
            let check = rdx_session::StatusCheck::Listing;
            rdx_session::Session::query_status_asking(&target, tailscale, check).await
        }
        None => Err(rdx_session::Error::DaemonUnavailable),
    }
}

/// The device list. `tracked` narrows the Tailscale machines to the tracked ones; with nothing
/// tracked every machine is listed and checked. `unasked` names the machines that are listed
/// as not allowed without being asked (`hold_refused`).
pub fn list(
    inventory: &impl Inventory,
    tracked: &Tracked,
    unasked: &[String],
) -> Result<DeviceListReport, &'static str> {
    let mut report = list_without_saved_lan(inventory, tracked, unasked)?;
    merge_saved_lan(inventory, &mut report, |own| inventory.saved_lan(own));
    rdx_devices::discovery::sort_devices(&mut report.devices);
    Ok(report)
}

/// The same list, with the saved LAN computers taken from a running viewer owner instead of
/// from this process's own read of the pairing store, which that viewer holds: opening it here
/// would only wait and then warn that it is in use.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub fn list_via_owner(
    inventory: &impl Inventory,
    endpoint: &crate::owner_client::OwnerEndpoint,
    tracked: &Tracked,
    unasked: &[String],
) -> Result<DeviceListReport, &'static str> {
    let mut report = list_without_saved_lan(inventory, tracked, unasked)?;
    merge_saved_lan(inventory, &mut report, |own| {
        saved_lan::read_via_owner(endpoint, own)
    });
    rdx_devices::discovery::sort_devices(&mut report.devices);
    Ok(report)
}

/// What a list says of the saved LAN pairings in a run isolated by `RDX_STATE_DIR`.
pub const LAN_ISOLATED: &str = "Saved LAN pairings are not checked while RDX_STATE_DIR is set.";

/// Saved LAN pairings live in the installed channel's store, which cannot be pointed at an
/// isolated state directory, so an isolated run must not read it.
fn merge_saved_lan(
    inventory: &impl Inventory,
    report: &mut DeviceListReport,
    read: impl FnOnce(&[IpAddr]) -> std::io::Result<saved_lan::SavedLan>,
) {
    if inventory.is_isolated() {
        report.warnings.push(LAN_ISOLATED.into());
    } else {
        merge_owner_devices(report, read(&inventory.own_addresses()));
    }
}

pub fn merge_owner_devices(
    report: &mut DeviceListReport,
    inventory: std::io::Result<saved_lan::SavedLan>,
) {
    use rdx_control::client_owner::wire::SavedDeviceState as Wire;
    use rdx_devices::discovery::{SavedDeviceState as State, SavedLan, SavedLanDevice};
    let inventory = inventory.map(|inventory| SavedLan {
        partial: inventory.partial,
        devices: inventory
            .devices
            .into_iter()
            .map(|device| SavedLanDevice {
                handle: device.handle,
                route: rdx_control::client_owner::wire::validate_lan_route(&device.route)
                    .map_err(|_| ()),
                state: match device.state {
                    Wire::Authenticated { instance, snapshot } => State::Authenticated {
                        instance,
                        snapshot: rdx_session::HostStatus {
                            availability: Default::default(),
                            listener: snapshot.listener,
                            screen_capture: snapshot.screen_capture,
                            accessibility: snapshot.accessibility,
                            desktop: snapshot.desktop,
                            occupancy: snapshot.occupancy,
                        },
                    },
                    Wire::Unreachable {} => State::Unreachable {},
                    Wire::Pending {} => State::Pending {},
                    Wire::Unavailable {} => State::Unavailable {},
                },
            })
            .collect(),
    });
    rdx_devices::discovery::merge_owner_devices(report, inventory);
}

/// Saved LAN hosts read from this computer's pairing store and checked over the network by this
/// process. Nothing here launches or talks to the installed viewer.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub mod saved_lan {
    use rdx_control::client_owner::wire::{SavedDevice, SavedDeviceState};
    use rdx_control::{HostEndpoint, HostSnapshot, HostTransport};
    use rdx_session::lan::pairings::{
        installed_pairings, LocalPairing, PairingRole, PairingStatus,
    };
    use rdx_session::lan::{ExperimentalLanHelper, SavedPairingState, StoreError};
    use std::{io, net::IpAddr, sync::Arc, time::Duration};
    use tokio::time::Instant;

    /// A running viewer owns the outbound store; waiting long would stall `--list`.
    const OPEN_WAIT: Duration = Duration::from_millis(1500);
    const PROBE_WAIT: Duration = Duration::from_secs(2);
    const MAX_HOSTS: usize = 32;

    pub struct SavedLan {
        pub devices: Vec<SavedDevice>,
        pub partial: bool,
    }

    /// The saved hosts that are other computers, each with what its check found. `own` holds
    /// this computer's addresses on its networks.
    pub fn read(own: &[IpAddr]) -> io::Result<SavedLan> {
        collect(installed_pairings(), own, probe)
    }

    /// The same, asked of a running viewer owner, which holds the store and checks each saved
    /// computer itself. A computer without saved hosts never reaches the owner.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    pub fn read_via_owner(
        endpoint: &crate::owner_client::OwnerEndpoint,
        own: &[IpAddr],
    ) -> io::Result<SavedLan> {
        collect(installed_pairings(), own, || {
            let inventory = crate::installed_viewer::saved_lan_inventory(endpoint, &mut || Ok(()))?;
            Ok(SavedLan {
                devices: inventory.devices,
                partial: inventory.partial,
            })
        })
    }

    /// The read-only snapshot decides whether any authenticated check is needed, so a computer
    /// without saved hosts never opens the owner store. It also says which saved hosts have
    /// this store's own key, the mark of this computer's own host (`elsewhere`). Those are
    /// checked like the others: only where one answers tells this computer's own host from
    /// a second computer that carries a copy of the store.
    pub(super) fn collect(
        pairings: Result<Vec<LocalPairing>, StoreError>,
        own: &[IpAddr],
        probe: impl FnOnce() -> io::Result<SavedLan>,
    ) -> io::Result<SavedLan> {
        let pairings = pairings.map_err(|error| io::Error::other(error.to_string()))?;
        let is_joined = |pairing: &&LocalPairing| {
            pairing.role() == PairingRole::Viewer && pairing.status() != PairingStatus::Forgotten
        };
        let mut joined = pairings.iter().filter(is_joined).peekable();
        if joined.peek().is_none() {
            return Ok(SavedLan {
                devices: Vec::new(),
                partial: false,
            });
        }
        let own_keyed: Vec<[u8; 16]> = joined
            .filter(|pairing| pairing.has_own_key())
            .filter_map(|pairing| pairing.handle().copied())
            .collect();
        Ok(elsewhere(probe()?, &own_keyed, own))
    }

    /// The saved hosts that are other computers, by the one rule every list keeps
    /// (`rdx_devices::discovery::is_this_computers_own`). `own_keyed` holds the handles of
    /// the saved hosts with this store's own key.
    pub(super) fn elsewhere(
        mut saved: SavedLan,
        own_keyed: &[[u8; 16]],
        own_addresses: &[IpAddr],
    ) -> SavedLan {
        let answered_at = |device: &SavedDevice| {
            let route = rdx_control::client_owner::wire::validate_lan_route(&device.route).ok()?;
            matches!(device.state, SavedDeviceState::Authenticated { .. }).then_some(route.ip())
        };
        saved.devices.retain(|device| {
            let has_own_key = own_keyed.contains(&device.handle);
            let answered_at = answered_at(device);
            !rdx_devices::discovery::is_this_computers_own(answered_at, has_own_key, own_addresses)
        });
        saved
    }

    /// The addresses of the saved hosts a list will show, as the read-only snapshot of the
    /// store has them before any is checked. Those with this store's own key are left out,
    /// since only a check could show one to be another computer.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    pub fn waiting() -> Vec<String> {
        let Ok(pairings) = installed_pairings() else {
            return Vec::new();
        };
        let is_listed = |pairing: &&LocalPairing| {
            let is_joined = pairing.role() == PairingRole::Viewer
                && pairing.status() != PairingStatus::Forgotten;
            is_joined && pairing.handle().is_some() && !pairing.has_own_key()
        };
        let mut addresses: Vec<_> = pairings
            .iter()
            .filter(is_listed)
            .filter_map(|pairing| rdx_devices::discovery::lan_address(pairing.route()?))
            .collect();
        addresses.sort();
        addresses.dedup();
        addresses
    }

    fn probe() -> io::Result<SavedLan> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(probe_saved())
    }

    async fn probe_saved() -> io::Result<SavedLan> {
        let helper = ExperimentalLanHelper::open_installed(Instant::now() + OPEN_WAIT)
            .await
            .map_err(|error| match error {
                StoreError::Timeout | StoreError::Busy => io::ErrorKind::WouldBlock.into(),
                other => io::Error::other(other.to_string()),
            })?;
        let helper = Arc::new(helper);
        let mut records = helper
            .saved_pairings(Instant::now() + PROBE_WAIT)
            .await
            .map_err(|error| io::Error::other(error.to_string()))?;
        records.sort_by_key(|record| *record.handle().bytes());
        let partial = records.len() > MAX_HOSTS;
        records.truncate(MAX_HOSTS);
        let mut jobs = tokio::task::JoinSet::new();
        for record in records {
            let helper = helper.clone();
            jobs.spawn(async move {
                let route = record.route_hint();
                let state = if record.state() != SavedPairingState::Approved {
                    SavedDeviceState::Pending {}
                } else {
                    match helper
                        .query_status(record.handle(), route, Instant::now() + PROBE_WAIT)
                        .await
                    {
                        Ok(observed) => {
                            let status = observed.status();
                            SavedDeviceState::Authenticated {
                                instance: observed.target().instance().clone(),
                                snapshot: Box::new(HostSnapshot {
                                    endpoints: vec![HostEndpoint {
                                        transport: HostTransport::Lan,
                                        address: route,
                                    }],
                                    address: Some(route.to_string()),
                                    listener: status.listener.clone(),
                                    screen_capture: status.screen_capture.clone(),
                                    accessibility: status.accessibility.clone(),
                                    desktop: status.desktop.clone(),
                                    occupancy: status.occupancy.clone(),
                                    ..HostSnapshot::default()
                                }),
                            }
                        }
                        Err(_) => SavedDeviceState::Unreachable {},
                    }
                };
                SavedDevice {
                    handle: *record.handle().bytes(),
                    route: route.to_string(),
                    state,
                }
            });
        }
        let mut devices = Vec::new();
        let mut partial = partial;
        while let Some(result) = jobs.join_next().await {
            match result {
                Ok(device) => devices.push(device),
                Err(_) => partial = true,
            }
        }
        devices.sort_by_key(|device| device.handle);
        Ok(SavedLan { devices, partial })
    }
}

pub struct Observations(rdx_devices::discovery::Observations);

impl Observations {
    pub fn collect(cursor: usize, unasked: &[String]) -> Result<Self, Unread> {
        rdx_devices::discovery::Observations::collect(tailscale(), cursor, unasked).map(Self)
    }
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    pub fn collect_tracked(
        cursor: usize,
        tracked: &Tracked,
        unasked: &[String],
    ) -> Result<Self, Unread> {
        rdx_devices::discovery::Observations::collect_tracked(tailscale(), cursor, tracked, unasked)
            .map(Self)
    }

    pub fn nodes(&self) -> impl Iterator<Item = &str> {
        self.0.nodes()
    }

    pub async fn next(&mut self, cursor: &mut usize) -> Observation {
        self.0
            .next(cursor, |target, _node| async move {
                rdx_session::Session::query_status(&target).await
            })
            .await
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub fn tailnet_update(
    tracked: &Tracked,
    unasked: &[String],
    was_offline: &std::collections::BTreeSet<String>,
) -> Result<TailnetUpdate, Unread> {
    let tailscale = tailscale().map(read_once);
    let probe = status_check(&tailscale);
    rdx_devices::discovery::tailnet_update(
        tracked,
        unasked,
        was_offline,
        tailscale,
        seen_directory().as_deref(),
        probe,
    )
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub mod tailnet;

#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use super::*;
    use rdx_session::{HostIdentity, HostObservation, HostStatus};

    /// A local Tailscale whose status is these bytes, and that answers nothing else.
    pub struct Bytes(pub Vec<u8>);
    impl LocalTailscale for Bytes {
        fn status(
            &self,
            _peers: rdx_session::Peers,
        ) -> rdx_session::Asked<'_, rdx_session::Answer> {
            Box::pin(std::future::ready(rdx_session::Answer::new(self.0.clone())))
        }
        fn whois(
            &self,
            _proto: rdx_session::Proto,
            _about: rdx_session::Subject,
        ) -> rdx_session::Asked<'_, rdx_session::Answer> {
            Box::pin(std::future::ready(Err(
                rdx_session::NoAnswer::DaemonUnavailable,
            )))
        }
        fn path<'a>(
            &'a self,
            _node: &'a rdx_session::NodeId,
        ) -> rdx_session::Asked<'a, rdx_session::PeerPath> {
            Box::pin(std::future::ready(Err(
                rdx_session::NoAnswer::DaemonUnavailable,
            )))
        }
        fn changes(&self) -> rdx_session::Changes {
            rdx_session::Changes::none()
        }
    }

    /// What an idle host at `target` that lets this device in answers.
    pub fn available(target: rdx_session::PublicTarget, node: String) -> HostObservation {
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

    pub fn tailnet_ip(last: u8) -> String {
        std::net::Ipv4Addr::new(100, 64, 0, last).to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{available, tailnet_ip, Bytes};
    use super::*;
    use rdx_session::HostObservation;
    use std::collections::BTreeMap;

    const REFUSAL: &str = "RDX does not use /usr/local/bin/tailscale: the program belongs to another account. Tailscale stays unavailable until that is corrected or Tailscale.app is installed.";

    fn listed(
        status: Result<serde_json::Value, NoProgram>,
        history: &[u8],
        refuses: bool,
    ) -> DeviceListReport {
        listed_by(status, history, move |target, node| {
            std::future::ready(if refuses {
                Err(rdx_session::Error::NotPermitted)
            } else {
                Ok(available(target, node))
            })
        })
    }

    /// A list whose status checks end as `probe` says.
    fn listed_by<F, Fut>(
        status: Result<serde_json::Value, NoProgram>,
        history: &[u8],
        probe: F,
    ) -> DeviceListReport
    where
        F: Fn(rdx_session::PublicTarget, String) -> Fut,
        Fut: std::future::Future<Output = Result<HostObservation, rdx_session::Error>>
            + Send
            + 'static,
    {
        let state = crate::state_file::test_support::TempDir::new();
        if !history.is_empty() {
            std::fs::write(state.0.join("devices.json"), history).unwrap();
        }
        let history = rdx_devices::discovery::read_history(&state.0).unwrap();
        let tailscale = status.map(|status| {
            Arc::new(Bytes(serde_json::to_vec(&status).unwrap())) as Arc<dyn LocalTailscale>
        });
        rdx_devices::discovery::list(
            &Tracked::default(),
            &[],
            tailscale,
            &[],
            None,
            history,
            probe,
        )
        .unwrap()
    }

    fn candidate_status() -> serde_json::Value {
        serde_json::json!({"BackendState":"Running","Self":{"ID":"self","UserID":1},"Peer":{
            "a":{"ID":"a","UserID":1,"HostName":"Zulu","Online":true,"DNSName":"desk.example.invalid.","TailscaleIPs":["2001:db8::1",tailnet_ip(1)]},
            "b":{"ID":"b","UserID":1,"HostName":"alpha","Online":true,"TailscaleIPs":[tailnet_ip(2)]},
            "c":{"ID":"c","UserID":1,"HostName":"ALPHA","TailscaleIPs":[tailnet_ip(3)]},
            "d":{"ID":"d","UserID":1,"Online":true,"TailscaleIPs":[tailnet_ip(4)]},
            "e":{"ID":"e","UserID":1,"Online":true,"TailscaleIPs":[tailnet_ip(5)]},
            "f":{"ID":"f","UserID":1,"Online":true,"TailscaleIPs":[tailnet_ip(6)]},
            "offline":{"ID":"offline","UserID":1,"Online":false,"TailscaleIPs":[tailnet_ip(7)]}
        }})
    }

    #[test]
    fn the_file_is_beside_the_lan_store_and_an_isolated_run_keeps_none() {
        let root = || Ok(Path::new("channel").join("LAN"));
        assert_eq!(directory_of(false, root()), Some(PathBuf::from("channel")));
        assert_eq!(directory_of(true, root()), None);
        let lost = Err(std::io::ErrorKind::NotFound.into());
        assert_eq!(directory_of(false, lost), None);
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    mod owner_inventory {
        use super::*;
        use rdx_control::client_owner::wire;
        use rdx_session::HostStatus;
        use std::net::SocketAddr;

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

        fn saved(handle: u8, state: wire::SavedDeviceState) -> wire::SavedDevice {
            wire::SavedDevice {
                handle: [handle; 16],
                route: SocketAddr::from((std::net::Ipv4Addr::new(10, 0, 0, 1), 49379)).to_string(),
                state,
            }
        }

        fn authenticated(status: HostStatus) -> wire::SavedDeviceState {
            wire::SavedDeviceState::Authenticated {
                instance: "a".repeat(64).parse().unwrap(),
                snapshot: Box::new(rdx_control::HostSnapshot {
                    listener: status.listener,
                    screen_capture: status.screen_capture,
                    accessibility: status.accessibility,
                    desktop: status.desktop,
                    occupancy: status.occupancy,
                    ..Default::default()
                }),
            }
        }

        fn inventory(
            devices: Vec<wire::SavedDevice>,
            partial: bool,
        ) -> std::io::Result<saved_lan::SavedLan> {
            Ok(saved_lan::SavedLan { devices, partial })
        }

        #[test]
        fn no_saved_hosts_never_open_the_owner_store() {
            let opened = std::cell::Cell::new(false);
            let probe = || {
                opened.set(true);
                inventory(Vec::new(), false)
            };
            let empty = saved_lan::collect(Ok(Vec::new()), &[], probe).unwrap();
            assert!(empty.devices.is_empty() && !empty.partial);
            assert!(!opened.get());
        }

        #[test]
        fn unreadable_snapshot_is_an_error_and_never_probes() {
            let opened = std::cell::Cell::new(false);
            let unreadable = Err(rdx_session::lan::StoreError::Corrupt);
            let result = saved_lan::collect(unreadable, &[], || {
                opened.set(true);
                inventory(Vec::new(), false)
            });
            assert!(result.is_err());
            assert!(!opened.get());
        }

        /// This computer hosts too and is on two networks, at .21 and at .22. Each case is
        /// one saved host: whether it has this store's own key, the last part of the address
        /// it was saved at, what its check found there, and this computer's addresses as
        /// they were read.
        #[test]
        fn a_saved_host_is_listed_unless_it_is_this_computers_own() {
            let address = |last: u8| IpAddr::from(std::net::Ipv4Addr::new(10, 0, 0, last));
            let own = [address(21), address(22)];
            let (here, unread): (&[IpAddr], &[IpAddr]) = (&own, &[]);
            let answered = || authenticated(snapshot());
            let silent = || wire::SavedDeviceState::Unreachable {};
            let pending = || wire::SavedDeviceState::Pending {};
            let is_listed = |has_own_key: bool, last: u8, state, read: &[IpAddr]| {
                let mut record = saved(1, state);
                record.route = SocketAddr::new(address(last), 49379).to_string();
                let own_keyed: &[[u8; 16]] = if has_own_key { &[[1; 16]] } else { &[] };
                let devices = vec![record];
                let partial = false;
                let saved = saved_lan::SavedLan { devices, partial };
                let kept = saved_lan::elsewhere(saved, own_keyed, read).devices;
                !kept.is_empty()
            };
            // This computer's own host: answering at each of its two addresses, saved at an
            // address this computer no longer has, and not paired to the end.
            assert!(!is_listed(true, 21, answered(), here));
            assert!(!is_listed(true, 22, answered(), here));
            assert!(!is_listed(true, 80, silent(), here));
            assert!(!is_listed(true, 21, pending(), here));
            // A second computer that carries a copy of this store, answering from its own
            // address, and the same computer while it does not answer.
            assert!(is_listed(true, 40, answered(), here));
            assert!(!is_listed(true, 40, silent(), here));
            // A host of another account on this computer.
            assert!(!is_listed(false, 22, answered(), here));
            // Another computer: answering, off, and saved at an address that has since
            // become this computer's.
            assert!(is_listed(false, 40, answered(), here));
            assert!(is_listed(false, 40, silent(), here));
            assert!(is_listed(false, 21, silent(), here));
            // With this computer's addresses unread, nothing is shown to be elsewhere.
            assert!(!is_listed(true, 40, answered(), unread));
            assert!(is_listed(false, 21, answered(), unread));
        }

        /// A paired host's answer reaches the text list only as words it was read as. One that
        /// says something else, such as escape sequences that would retitle the window or fill
        /// the clipboard, is an answer that could not be read: its row says Unknown and the
        /// list counts it, while a host that says one of the states hosts report, on macOS or
        /// on Windows, is shown as before.
        #[test]
        fn a_saved_hosts_unreadable_answer_never_reaches_the_text_list() {
            let with = |screen: &str, desktop: &str| HostStatus {
                screen_capture: screen.into(),
                accessibility: screen.into(),
                desktop: desktop.into(),
                ..snapshot()
            };
            let hostile = "\u{1b}]0;x\u{7}\u{1b}]52;c;aGk=\u{7}\u{1b}[2A\u{202e}capture_observed";
            let mut devices = vec![saved(1, authenticated(with("granted", hostile)))];
            let windows = with("verified", "preflight_verified");
            devices.push(saved(2, authenticated(windows)));
            devices[1].route =
                SocketAddr::from((std::net::Ipv4Addr::new(10, 0, 0, 2), 49379)).to_string();
            let mut report = DeviceListReport {
                schema_version: 2,
                devices: Vec::new(),
                warnings: Vec::new(),
            };
            merge_owner_devices(&mut report, inventory(devices, false));
            let [answered, unread] = [&report.devices[1], &report.devices[0]];
            assert_eq!(unread.status, Status::Unknown);
            assert!(unread.host_status.is_none() && unread.status_observed_at.is_none());
            assert_eq!(answered.status, Status::Available);
            assert!(answered.host_status.is_some());
            let unknown =
                "Authenticated RDX status could not be established for 1 saved LAN pairings.";
            assert_eq!(report.warnings, [unknown]);

            let mut output = Vec::new();
            crate::list_text::write_device_list_rows(&mut output, report).unwrap();
            let output = String::from_utf8(output).unwrap();
            assert!(
                !output
                    .chars()
                    .any(|c| c != '\n' && rdx_session::peer_name::is_hidden(c)),
                "{output:?}"
            );
            assert!(!output.contains("52;c"), "{output}");
            assert!(output.contains("desktop preflight verified"), "{output}");
        }

        #[test]
        fn unsafe_routes_never_become_join_targets() {
            for route in [
                "192.0.2.1:49379",
                "[2001:db8::1]:49379",
                "example.invalid:49379",
                "invalid",
            ] {
                let mut record = saved(1, authenticated(snapshot()));
                record.route = route.into();
                let mut report = DeviceListReport {
                    schema_version: 2,
                    devices: Vec::new(),
                    warnings: Vec::new(),
                };
                merge_owner_devices(&mut report, inventory(vec![record], false));
                assert!(report.devices.is_empty());
                assert_eq!(report.warnings.len(), 1);
            }
        }
    }

    #[test]
    fn a_host_that_refuses_this_device_is_listed_as_not_allowed_and_has_answered() {
        let report = listed(Ok(candidate_status()), &[], true);
        let status = |id: &str| {
            let mut devices = report.devices.iter();
            devices.find(|device| device.id == id).unwrap()
        };
        for id in ["tailscale:a", "tailscale:c"] {
            let refused = status(id);
            assert_eq!(refused.status, Status::NotAllowed, "{id}");
            // It answered, and said nothing of its desktop.
            assert!(refused.status_observed_at.is_some() && refused.host_status.is_none());
            assert!(refused.observed_host.is_none());
        }
        assert_eq!(status("tailscale:offline").status, Status::Offline);
        // A refusal is the host's answer, not a check that failed.
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["schema_version"], 2);
        let listed = json["devices"].as_array().unwrap();
        let refused = listed.iter().find(|device| device["id"] == "tailscale:a");
        let refused = refused.unwrap();
        assert_eq!(refused["status"], "not_authorized");
        assert!(refused["status_observed_at"].is_u64() && refused["host_status"].is_null());
        let mut output = Vec::new();
        crate::list_text::write_device_list_rows(&mut output, report).unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains(" Not authorized "), "{output}");
        assert!(
            !output.to_lowercase().contains("checked just now"),
            "{output}"
        );
    }

    #[test]
    fn authenticated_available_json_keeps_desktop_pending_and_text_shows_only_notable_states() {
        let report = listed(Ok(candidate_status()), &[], false);
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["schema_version"], 2);
        let available = json["devices"]
            .as_array()
            .unwrap()
            .iter()
            .find(|device| device["status"] == "available")
            .unwrap();
        assert!(available["status_observed_at"].is_u64());
        assert_eq!(available["host_status"]["desktop"], "verification_pending");
        assert_eq!(available["host_status"].as_object().unwrap().len(), 5);
        assert_eq!(available.as_object().unwrap().len(), 9);
        assert!(available.get("observed_host").is_none());
        assert!(available.get("observed_address").is_none());
        assert!(report
            .devices
            .iter()
            .filter(|device| device.status == Status::Available)
            .all(|device| device
                .observed_host
                .as_ref()
                .is_some_and(|host| host.instance.as_str() == "a".repeat(64))
                && device.observed_address.is_some()));
        let mut output = Vec::new();
        crate::list_text::write_device_list_rows(&mut output, report).unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("Available"));
        assert!(!output.contains("verification pending"));
        assert!(!output.to_lowercase().contains("checked just now"));
    }

    /// A host that answered but whose answer classifies as Unknown (its desktop operation
    /// failed, or it serves no session) is an RDX computer: it sits in the first table with its
    /// note, not under the heading of devices that gave no RDX answer, whose rows carry no
    /// notes. A host that serves no session is said to offer no Direct session, in the words
    /// a join to it ends with, and not by its raw word.
    #[test]
    fn a_host_that_answered_as_not_ready_is_listed_with_its_note_in_the_first_table() {
        for desktop in ["operation_failed", "not_served"] {
            let report = listed_by(Ok(candidate_status()), &[], move |target, node| {
                let mut observation = available(target, node);
                observation.status.desktop = desktop.into();
                std::future::ready(Ok(observation))
            });
            let answered: Vec<_> = report
                .devices
                .iter()
                .filter(|device| device.status_observed_at.is_some())
                .collect();
            assert!(!answered.is_empty());
            assert!(answered
                .iter()
                .all(|device| device.status == Status::Unknown));
            let notes: Vec<_> = answered
                .iter()
                .map(|device| match desktop {
                    "not_served" => {
                        rdx_words::direct_unavailable(device.join_target.as_deref().unwrap())
                    }
                    _ => "Checked just now; desktop operation failed".to_owned(),
                })
                .collect();
            let mut output = Vec::new();
            crate::list_text::write_device_list_rows(&mut output, report).unwrap();
            let output = String::from_utf8(output).unwrap();
            let (computers, others) = output.split_once("Other devices on your tailnet").unwrap();
            for note in notes {
                let line = format!("    {}\n", note.trim_end_matches('.'));
                assert!(computers.contains(&line), "{line}{output}");
            }
            assert!(!output.contains("not served"), "{output}");
            assert!(
                !others.to_lowercase().contains("checked just now"),
                "{output}"
            );
        }
    }

    /// A list without Tailscale machines is not a tailnet without machines. Where RDX asks
    /// no program the list says so under its rows, in the words `rdx doctor` and
    /// `rdx host access` say it in, and with the host's line where a program is refused.
    /// That line belongs to the sentence that leads to it, so the two are one warning: the
    /// list prints an empty line before each warning, and a script reads each as one finding.
    /// Both sentences speak of a host that starts now, because the host that runs may
    /// still ask a program: the one that is refused now, or the file that a link which is
    /// gone now led to.
    #[test]
    fn a_list_without_a_tailscale_to_ask_is_empty_and_says_why_in_one_warning() {
        const NOT_FOUND: &str = "RDX finds no Tailscale program where it looks for one, so it lists and joins no Tailscale devices, and a host that starts now lets nobody in over Tailscale.";
        const NOT_ASKED: &str = "RDX found a Tailscale program where it looks for one and does not ask it, so it lists and joins no Tailscale devices, and a host of this version that starts now lets nobody in over Tailscale:";
        let refused = NoProgram::Refused(REFUSAL.into());
        for (none, said) in [
            (NoProgram::NotFound, NOT_FOUND.to_owned()),
            (refused, format!("{NOT_ASKED} {REFUSAL}")),
        ] {
            let report = listed(Err(none), &[], false);
            assert_eq!(report.schema_version, 2);
            assert!(report.devices.is_empty());
            assert_eq!(report.warnings, [said.as_str()]);
            let json = serde_json::to_value(&report).unwrap();
            assert_eq!(json["devices"], serde_json::json!([]));
            let mut printed = Vec::new();
            crate::list_text::write_device_list_rows(&mut printed, report).unwrap();
            let printed = String::from_utf8(printed).unwrap();
            let paragraphs: Vec<&str> = printed.trim_end().split("\n\n").collect();
            assert_eq!(paragraphs.len(), 2, "{printed}");
            assert_eq!(paragraphs[1], said);
        }
    }

    /// What `rdx list` prints of an offline Tailscale machine and of a remembered host: the
    /// fields a script reads from the report, and the table.
    #[test]
    fn list_schema_two_uses_literal_targets_and_keeps_offline_and_saved_hosts() {
        let address = tailnet_ip(1);
        let peers = serde_json::json!({"BackendState":"Running","Self":{"ID":"self-fixture","UserID":1},"Peer":{"offline":{"ID":"offline-fixture","UserID":1,"HostName":"Offline fixture","Online":false,"DNSName":"offline.example.invalid.","TailscaleIPs":[address],"LastSeen":"2026-01-01T00:00:00Z"}}});
        let history = br#"{"schema_version":1,"devices":[{"host_id":"lan-fixture","name":"Saved fixture","addresses":["192.0.2.1"],"last_seen":"2026-01-02T00:00:00Z"}]}"#;
        let listed = listed(Ok(peers), history, false);
        let report = serde_json::to_value(&listed).unwrap();
        assert_eq!(report["schema_version"], 2);
        let offline = &report["devices"][0];
        assert_eq!(offline["id"], "tailscale:offline-fixture");
        assert_eq!(offline["status"], "offline");
        assert_eq!(offline["join_target"], address);
        assert_eq!(offline["last_seen"], "2026-01-01T00:00:00Z");
        assert!(offline["status_observed_at"].is_null());
        assert!(offline["host_status"].is_null());
        let saved = &report["devices"][1];
        assert_eq!(saved["status"], "unknown");
        assert!(saved["join_target"].is_null());
        assert_eq!(saved["addresses"][0], "192.0.2.1");
        let mut table = Vec::new();
        crate::list_text::write_device_list_rows(&mut table, listed).unwrap();
        let table = String::from_utf8(table).unwrap();
        for expected in [
            "LAST SEEN",
            "Offline",
            "Unknown",
            address.as_str(),
            "2026-01-01",
            "2026-01-02",
        ] {
            assert!(table.contains(expected), "{expected}");
        }
        // The table says the date; neither a join target that is the address nor the time of
        // day has a place in it.
        for absent in ["Available", "JOIN TARGET", "T00:00:00Z"] {
            assert!(!table.contains(absent), "{absent}: {table}");
        }
    }

    /// The list says how this computer reaches a Tailscale device only where the status shows
    /// it: in the JSON as a kind and a region code, and in the text table only under a row of
    /// an RDX computer. The endpoint addresses the status holds are not in anything the list
    /// prints or serializes.
    #[test]
    fn a_device_is_listed_with_its_route_when_the_status_shows_one_and_never_with_an_address() {
        let direct = "192.0.2.77:41641";
        let peer_relay = "192.0.2.78:40000:vni:7";
        let peers = serde_json::json!({"BackendState":"Running","Self":{"ID":"self","UserID":1},"Peer":{
            "a":{"ID":"a","UserID":1,"HostName":"Direct","Online":true,"Active":true,
                "CurAddr":direct,"Relay":"fra"},
            "b":{"ID":"b","UserID":1,"HostName":"Relayed","Online":true,"Active":true,
                "CurAddr":"","Relay":"fra"},
            "c":{"ID":"c","UserID":1,"HostName":"Peer relay","Online":true,"Active":true,
                "PeerRelay":peer_relay,"Relay":"fra"},
            "d":{"ID":"d","UserID":1,"HostName":"Idle","Online":true,"Relay":"fra"},
            "e":{"ID":"e","UserID":1,"HostName":"Gone","Online":false,"Active":true,
                "CurAddr":direct,"Relay":"fra"}
        }});
        let report = listed(Ok(peers), &[], false);
        let json = serde_json::to_value(&report).unwrap();
        let path = |name: &str| {
            let devices = json["devices"].as_array().unwrap();
            let device = devices.iter().find(|device| device["name"] == name);
            device.unwrap().get("tailscale_path").cloned()
        };
        assert_eq!(path("Direct"), Some(serde_json::json!({"route": "direct"})));
        assert_eq!(
            path("Relayed"),
            Some(serde_json::json!({"route": "relayed", "region": "fra"}))
        );
        assert_eq!(
            path("Peer relay"),
            Some(serde_json::json!({"route": "peer_relay"}))
        );
        assert_eq!(path("Idle"), None);
        assert_eq!(path("Gone"), None);
        let mut table = Vec::new();
        crate::list_text::write_device_list_rows(&mut table, report).unwrap();
        let table = String::from_utf8(table).unwrap();
        // None of these devices answered, so they are the other devices, whose rows have no
        // notes: the route reaches the JSON list only.
        for sentence in [
            "Connected directly over Tailscale",
            "Relayed through Tailscale (fra): expect higher latency",
            "Relayed through another of your devices",
        ] {
            assert!(!table.contains(sentence), "{sentence}: {table}");
        }
        for private in [direct, peer_relay, "192.0.2.77", "41641", "vni"] {
            assert!(!table.contains(private), "{private}: {table}");
            assert!(!json.to_string().contains(private), "{private}: {json}");
        }
    }

    /// A machine that answered as an RDX host on an earlier day is listed as having been one
    /// while it has not answered this list: the note is for the person and reaches no JSON
    /// list, and a machine that never answered gets none.
    #[test]
    fn the_text_list_says_of_a_machine_that_answered_before_that_it_was_an_rdx_host() {
        let peers = serde_json::json!({"BackendState":"Running","Self":{"ID":"self","UserID":1},"Peer":{
            "a":{"ID":"a","UserID":1,"HostName":"Gone","Online":false},
            "b":{"ID":"b","UserID":1,"HostName":"Never","Online":false},
            "c":{"ID":"c","UserID":1,"HostName":"Silent","Online":true}
        }});
        use rdx_devices::discovery::test_support as seen;
        const DAY: u64 = 20_000;
        let state = crate::state_file::test_support::TempDir::new();
        seen::record_in(&state.0, &["a", "c"], DAY).unwrap();
        let mut report = listed(Ok(peers), &[], false);
        seen::mark(&mut report.devices, &seen::read_in(&state.0, DAY));
        let json = serde_json::to_string(&report).unwrap();
        assert!(
            !json.contains("was_rdx_host") && !json.contains(WAS_RDX_HOST),
            "{json}"
        );
        let mut table = Vec::new();
        crate::list_text::write_device_list_rows(&mut table, report).unwrap();
        let table = String::from_utf8(table).unwrap();
        assert_eq!(table.matches(WAS_RDX_HOST).count(), 2, "{table}");
        let under = |name: &str| {
            let mut lines = table.lines().skip_while(|line| !line.starts_with(name));
            lines.nth(1).unwrap_or_default().trim().to_owned()
        };
        assert_eq!(under("Gone"), WAS_RDX_HOST);
        assert_eq!(under("Silent"), WAS_RDX_HOST);
        assert_ne!(under("Never"), WAS_RDX_HOST);
    }

    /// Tailscale gives the zero time as the last time a device that is connected now was seen.
    /// The text list says such a device is online, says nothing of the zero time of a device
    /// that is not known to be, and prints any other time as its UTC date. The JSON list gives
    /// no `last_seen` for the zero time, whether the device is online or not known to be, and
    /// keeps any other time as Tailscale gave it.
    #[test]
    fn a_device_connected_now_is_listed_online_and_not_last_seen_in_year_one() {
        const ZERO: &str = "0001-01-01T00:00:00Z";
        let peers = serde_json::json!({"BackendState":"Running","Self":{"ID":"self","UserID":1},"Peer":{
            "a":{"ID":"a","UserID":1,"HostName":"Connected","Online":true,"LastSeen":ZERO},
            "b":{"ID":"b","UserID":1,"HostName":"Unsure","LastSeen":ZERO},
            "c":{"ID":"c","UserID":1,"HostName":"Gone","Online":false,"LastSeen":"2026-01-01T00:00:00Z"}
        }});
        let report = listed(Ok(peers), &[], false);
        let shown: BTreeMap<_, _> = report
            .devices
            .iter()
            .map(|device| (device.name.as_str(), device.last_seen_shown()))
            .collect();
        assert_eq!(
            shown,
            BTreeMap::from([
                ("Connected", Some("Online")),
                ("Gone", Some("2026-01-01T00:00:00Z")),
                ("Unsure", None),
            ])
        );
        let json = serde_json::to_value(&report).unwrap();
        let devices = json["devices"].as_array().unwrap();
        let in_json: BTreeMap<_, _> = devices
            .iter()
            .map(|device| (device["name"].as_str().unwrap(), &device["last_seen"]))
            .collect();
        assert_eq!(
            in_json,
            BTreeMap::from([
                ("Connected", &serde_json::Value::Null),
                ("Gone", &serde_json::json!("2026-01-01T00:00:00Z")),
                ("Unsure", &serde_json::Value::Null),
            ])
        );
        let mut table = Vec::new();
        crate::list_text::write_device_list_rows(&mut table, report).unwrap();
        let table = String::from_utf8(table).unwrap();
        assert!(!table.contains("0001-01-01"), "{table}");
        let row = |name: &str| table.lines().find(|line| line.starts_with(name)).unwrap();
        assert!(row("Connected").trim_end().ends_with("Online"), "{table}");
        assert!(row("Unsure").trim_end().ends_with(" -"), "{table}");
        assert!(row("Gone").trim_end().ends_with("2026-01-01"), "{table}");
    }
    /// The text list puts the RDX computers first: a machine that answered, one that answered
    /// on an earlier day, and a saved LAN pairing, whatever the pairing's status. The machines
    /// that did not answer, are offline or are not known to be RDX hosts follow under a heading
    /// of their own, and the one status that heading says is left out of their rows.
    #[test]
    fn the_text_list_keeps_rdx_computers_apart_from_the_devices_that_did_not_answer() {
        use rdx_devices::discovery::test_support as seen;
        const DAY: u64 = 20_000;
        const OTHERS: &str = "Other devices on your tailnet (no RDX answer)";
        let peers = serde_json::json!({"BackendState":"Running","Self":{"ID":"self","UserID":1},"Peer":{
            "a":{"ID":"a","UserID":1,"HostName":"Alpha","Online":true,"TailscaleIPs":[tailnet_ip(1)]},
            "b":{"ID":"b","UserID":1,"HostName":"Bravo","Online":true,"TailscaleIPs":[tailnet_ip(2)]},
            "c":{"ID":"c","UserID":1,"HostName":"Charlie","Online":false,"TailscaleIPs":[tailnet_ip(3)],"LastSeen":"2026-09-02T03:23:20.1Z"},
            "d":{"ID":"d","UserID":1,"HostName":"Delta","Online":false,"TailscaleIPs":[tailnet_ip(4)]},
            "e":{"ID":"e","UserID":1,"HostName":"Echo","TailscaleIPs":[]}
        }});
        let history = br#"{"schema_version":1,"devices":[{"host_id":"lan-fixture","name":"Saved fixture","addresses":["192.0.2.1"],"last_seen":null}]}"#;
        let silent = |target, node: String| {
            std::future::ready(if node == "b" {
                Err(rdx_session::Error::Io)
            } else {
                Ok(available(target, node))
            })
        };
        let mut report = listed_by(Ok(peers), history, silent);
        let state = crate::state_file::test_support::TempDir::new();
        seen::record_in(&state.0, &["d"], DAY).unwrap();
        seen::mark(&mut report.devices, &seen::read_in(&state.0, DAY));
        let statuses: BTreeMap<_, _> = report
            .devices
            .iter()
            .map(|device| (device.name.as_str(), device.status.label()))
            .collect();
        assert_eq!(statuses["Bravo"], "RDX not responding", "{statuses:?}");
        let mut table = Vec::new();
        crate::list_text::write_device_list_rows(&mut table, report).unwrap();
        let table = String::from_utf8(table).unwrap();
        let (computers, others) = table.split_once(OTHERS).expect(&table);
        for name in ["Alpha", "Delta", "Saved fixture"] {
            assert_eq!(computers.matches(name).count(), 1, "{name}: {table}");
            assert!(!others.contains(name), "{name}: {table}");
        }
        for name in ["Bravo", "Charlie", "Echo"] {
            assert_eq!(others.matches(name).count(), 1, "{name}: {table}");
            assert!(!computers.contains(name), "{name}: {table}");
        }
        assert!(computers.ends_with("\n\n"), "{table}");
        assert!(computers.contains(WAS_RDX_HOST) && !others.contains(WAS_RDX_HOST));
        assert!(!others.contains("RDX not responding"), "{table}");
        let words = |text: &str| {
            text.split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        assert!(words(others).contains(&"Offline".to_owned()), "{table}");
        assert!(words(others).contains(&"2026-09-02".to_owned()), "{table}");
    }
}
