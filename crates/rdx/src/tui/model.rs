//! Owned, display-ready copies of discovery, pairing and doctor data. The discovery `Device` is
//! not `Clone`, so the interface keeps these instead. Strings stay raw here; the render layer
//! passes every one through `discovery::safe_text`.
use crate::tracked_devices::Tracked;
use crate::{devices, discovery};
use rdx_control::client_owner::{wire, SelectionId};
use rdx_words::{
    TUI_ENDPOINT_ROW as ENDPOINT_ROW, TUI_NOT_ASKED_ROW as NOT_ASKED_ROW,
    TUI_NOT_FOUND_ROW as NOT_FOUND_ROW,
};

pub use rdx_devices::rows::{
    DeviceRow, HostRow, NearbyTrust, Observation, SourceKind, StatusKind, Tone,
};

/// A computer the viewer owner sees on this network. The selection is the owner's own handle:
/// only it can open the row, which is how an unpaired host gets its first code prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NearbyRow {
    pub selection: SelectionId,
    pub name: String,
    pub trust: NearbyTrust,
    /// The saved pairing behind the row, which only a browse watch reports. It tells the row
    /// from a paired computer the Devices list already shows.
    pub saved: Option<[u8; 16]>,
}

impl NearbyRow {
    /// The row of a host that answered. None for a silent one, which is a `SilentRow`.
    pub fn from_wire(row: &wire::DiscoveryRow) -> Option<Self> {
        let trust = match row.trust {
            wire::DiscoveryTrust::Saved => NearbyTrust::Paired,
            wire::DiscoveryTrust::Unverified => NearbyTrust::Unverified,
            wire::DiscoveryTrust::Silent => return None,
        };
        Some(Self {
            selection: row.selection,
            name: discovery::safe_text(&row.name),
            trust,
            saved: row.saved,
        })
    }
}

/// A computer that is announced on this network and gave the viewer owner no answer that
/// lists it. It is shown so that the computer is seen. It is a type of its own so that
/// nothing that joins a row, by Enter or by auto-join, can be handed one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SilentRow {
    pub selection: SelectionId,
    pub name: String,
    /// The saved pairing the computer was asked as and did not answer as: it is announced at
    /// the address that pairing was last joined at, or with its key. None for a computer
    /// that matches no saved pairing and did not answer what any device may ask.
    pub saved: Option<[u8; 16]>,
}

impl SilentRow {
    /// The word beside the row in the list, as for a device that does not answer.
    pub const LISTED: &'static str = rdx_words::NOT_RESPONDING.short;
    /// What Enter and `o` say on the row. It names no key: the viewer asks the computer
    /// again every few seconds by itself, and `r` does not make it ask any sooner.
    pub const NOT_JOINABLE: &'static str =
        "That computer is announced on this network but did not answer, so it cannot be joined from its row. It is asked again every few seconds.";

    /// None for the row of a host that answered.
    pub fn from_wire(row: &wire::DiscoveryRow) -> Option<Self> {
        (row.trust == wire::DiscoveryTrust::Silent).then(|| Self {
            selection: row.selection,
            name: discovery::safe_text(&row.name),
            saved: row.saved,
        })
    }

    /// What the detail pane says of the row.
    pub fn about(&self) -> &'static str {
        match self.saved {
            Some(_) => "Matches a saved pairing, but did not answer as it.",
            None => "Announced here, but it did not answer.",
        }
    }
}

/// Why the list of this network is not whole. The viewer owner then lists nothing, so that a
/// list which may be missing computers is not taken for all of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Incomplete {
    /// The owner gave no cause, or one this build has no words for.
    Unexplained,
    /// macOS does not let the viewer use the local network.
    LocalNetworkDenied,
    /// The search ended with nothing on it, and macOS is not known to let the viewer search:
    /// it may still be asking, or never was answered, and then reports no refusal either.
    /// Only the interface ever says it, and only on macOS.
    #[cfg(target_os = "macos")]
    NothingFoundYet,
    /// The search ended with nothing on it, and the viewer's own check found that macOS has
    /// not answered whether it may use the local network. Only the interface ever says it,
    /// and only on macOS.
    #[cfg(target_os = "macos")]
    LocalNetworkUnanswered,
}

impl Incomplete {
    pub fn of(cause: Option<wire::DiscoveryCause>) -> Self {
        match cause {
            Some(wire::DiscoveryCause::LocalNetworkDenied) => Self::LocalNetworkDenied,
            Some(wire::DiscoveryCause::Unknown) | None => Self::Unexplained,
        }
    }

    /// Whether a refresh gives up the list's watch for a new search. Not for a list the owner
    /// vouched for: it is whole, and a new search would only make macOS's viewer search again.
    pub fn wants_new_search(self) -> bool {
        match self {
            Self::Unexplained | Self::LocalNetworkDenied => true,
            // The viewer checks again by itself for a list that stays empty.
            #[cfg(target_os = "macos")]
            Self::NothingFoundYet | Self::LocalNetworkUnanswered => false,
        }
    }

    /// Whether this is said of an empty Local group, and so is untrue beside a computer that
    /// the group lists.
    pub fn is_about_empty_group(self) -> bool {
        match self {
            Self::Unexplained | Self::LocalNetworkDenied => false,
            #[cfg(target_os = "macos")]
            Self::NothingFoundYet => true,
            // What macOS answered is true beside any computer the group lists.
            #[cfg(target_os = "macos")]
            Self::LocalNetworkUnanswered => false,
        }
    }

    /// The one line an empty Local group shows, in place of saying that nothing was found.
    pub fn listed(self) -> &'static str {
        match self {
            Self::Unexplained => "Incomplete: wait or press r.",
            Self::LocalNetworkDenied => "Not allowed by macOS.",
            #[cfg(target_os = "macos")]
            Self::NothingFoundYet => "None; macOS may not allow.",
            #[cfg(target_os = "macos")]
            Self::LocalNetworkUnanswered => "Not answered in macOS.",
        }
    }

    /// The whole of it, under the list.
    pub fn note(self) -> &'static str {
        match self {
            Self::Unexplained => "The search of this network is incomplete, so what it found is not listed. Wait, or press r to search again.",
            Self::LocalNetworkDenied => crate::local_network::VIEWER_DENIED,
            #[cfg(target_os = "macos")]
            Self::NothingFoundYet => crate::local_network::VIEWER_UNPROVEN,
            #[cfg(target_os = "macos")]
            Self::LocalNetworkUnanswered => crate::local_network::VIEWER_UNANSWERED,
        }
    }

    /// A one-row form for a state that holds on every run of a Mac whose viewer has never
    /// found a computer, so it must not take the rows of the notes that come with it.
    pub fn short_note(self) -> Option<&'static str> {
        match self {
            Self::Unexplained | Self::LocalNetworkDenied => None,
            #[cfg(target_os = "macos")]
            Self::LocalNetworkUnanswered => None,
            #[cfg(target_os = "macos")]
            Self::NothingFoundYet => Some(crate::local_network::VIEWER_UNPROVEN_SHORT),
        }
    }

    /// The tone of the note under the list. A refusal and a search that did not end are for
    /// the person to act on. That macOS may not let the viewer search is said on every run
    /// of a Mac that has listed no computer, also of a viewer that is allowed, so it reads
    /// as the other notes do.
    pub fn tone(self) -> Tone {
        match self {
            Self::Unexplained | Self::LocalNetworkDenied => Tone::Warn,
            #[cfg(target_os = "macos")]
            Self::LocalNetworkUnanswered => Tone::Warn,
            #[cfg(target_os = "macos")]
            Self::NothingFoundYet => Tone::Muted,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceList {
    pub rows: Vec<DeviceRow>,
    pub warnings: Vec<String>,
    /// The tracked machines this list was made for; None when they could not be read, which
    /// one of the warnings says.
    pub tracked: Option<Tracked>,
}

impl DeviceList {
    pub fn from_report(report: &discovery::DeviceListReport, tracked: Option<Tracked>) -> Self {
        Self {
            rows: report.devices.iter().map(DeviceRow::from_device).collect(),
            warnings: report.warnings.clone(),
            tracked,
        }
    }
}

/// What the read for a change of the local Tailscale brought back: every Tailscale machine
/// of the list as the status shows it, and the nodes of those whose host was asked for its
/// RDX status because they came online.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailnetRows {
    pub rows: Vec<DeviceRow>,
    pub asked: std::collections::BTreeSet<String>,
}

impl TailnetRows {
    pub fn from_update(update: &discovery::TailnetUpdate) -> Self {
        Self {
            rows: update.devices.iter().map(DeviceRow::from_device).collect(),
            asked: update.asked.clone(),
        }
    }
}

/// What the track card's read brought back: this owner's Tailscale machines, or why the local
/// daemon could not be read, and the tracked machines as saved (None when unreadable).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trackable {
    pub machines: Result<Vec<discovery::Machine>, discovery::Unread>,
    pub tracked: Option<Tracked>,
}

/// Why a read of the local Tailscale gave nothing, for a place that has one row for it.
pub fn in_a_row(unread: &discovery::Unread) -> &'static str {
    use discovery::{NoProgram, Unread};
    match unread {
        Unread::NoProgram(NoProgram::NotFound) => NOT_FOUND_ROW,
        Unread::NoProgram(NoProgram::Refused(_)) => NOT_ASKED_ROW,
        Unread::NoProgram(NoProgram::Endpoint(_)) => ENDPOINT_ROW,
        Unread::Failed(reason) => reason,
    }
}

/// What the worker that saves a change to the tracked machines answers: the machines as the
/// file holds them now (None when it cannot be read), and why the change was not saved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackingSaved {
    pub tracked: Option<Tracked>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingRow {
    /// The pairing as the CLI sees it, so forget resolves ids with the CLI's own rules.
    pub saved: devices::Pairing,
    pub id: String,
    pub relationship: &'static str,
    pub status_label: &'static str,
    pub tone: Tone,
    pub address: Option<String>,
    /// The name a person gave the pairing on this computer, if any.
    pub nickname: Option<String>,
    /// The name the pairing was given when it was made, while nobody has typed one.
    pub automatic: Option<String>,
}

/// What a read of the saved pairings brought back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingList {
    pub rows: Vec<PairingRow>,
    /// Why no saved name is shown, when the names could not be read.
    pub names_warning: Option<String>,
    /// The names given to Tailscale machines on this computer; none when unreadable.
    pub machine_names: rdx_devices::device_names::DeviceNames,
}

impl PairingList {
    pub fn from_listed(listed: &devices::Listed) -> Self {
        Self {
            rows: listed
                .pairings
                .iter()
                .map(PairingRow::from_pairing)
                .collect(),
            names_warning: listed.names_warning.map(str::to_owned),
            machine_names: Default::default(),
        }
    }
}

impl PairingRow {
    pub fn from_pairing(pairing: &devices::Pairing) -> Self {
        let is_automatic = pairing.name_kind == Some(crate::pairing_names::Kind::Automatic);
        let (automatic, nickname) = if is_automatic {
            (pairing.name.clone(), None)
        } else {
            (None, pairing.name.clone())
        };
        Self {
            saved: pairing.clone(),
            id: pairing.id.clone(),
            relationship: pairing.relationship.label(),
            status_label: pairing.status.label(),
            tone: match pairing.status {
                devices::Status::Paired => Tone::Good,
                devices::Status::Pending => Tone::Warn,
                devices::Status::Forgotten => Tone::Muted,
            },
            address: pairing.address.clone(),
            nickname,
            automatic,
        }
    }

    /// The relationship in two words, for a list too narrow for the CLI's wording.
    pub fn role(&self) -> &'static str {
        match self.saved.relationship {
            devices::Relationship::ControlsThisComputer => "controls this",
            devices::Relationship::JoinableHost => "joined host",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorRow {
    pub name: String,
    pub glyph: &'static str,
    pub state: &'static str,
    pub tone: Tone,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorInfo {
    pub summary: String,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorData {
    pub info: DoctorInfo,
    pub rows: Vec<DoctorRow>,
}

/// What the Doctor tab says in place of the rows it leaves out. A Windows host reports no
/// permission state, so there the Host tab is not where to look for one.
#[cfg(not(target_os = "windows"))]
pub const DOCTOR_FOOTER: &str = "Permissions and live readiness are not part of doctor: see the Host tab (4) for this computer, the Devices tab (1) for each device.";
#[cfg(target_os = "windows")]
pub const DOCTOR_FOOTER: &str = "Live readiness is not part of doctor: see the Host tab (4) for this computer's host, the Devices tab (1) for each device.";

/// A row for a state that something established. None for `Unknown` and `NotImplemented`:
/// the tab lists what doctor found out, and a row that says "unknown" or "not implemented"
/// reads as a fault to look into when it is only something doctor does not look at.
fn established_row(
    name: &str,
    availability: &discovery::Availability,
    detail: Option<String>,
) -> Option<DoctorRow> {
    let (glyph, state, tone) = match availability {
        discovery::Availability::Available => ("●", "available", Tone::Good),
        discovery::Availability::Unavailable => ("◌", "unavailable", Tone::Bad),
        discovery::Availability::Unknown | discovery::Availability::NotImplemented => return None,
    };
    Some(DoctorRow {
        name: name.replace('_', " "),
        glyph,
        state,
        tone,
        detail,
    })
}

/// The Tailscale row. `inspect` reads the daemon, so its state is always a finding: when the
/// read itself failed, that is what the row says, in the CLI's words.
fn tailscale_row(report: &crate::DoctorReport) -> Option<DoctorRow> {
    let availability = report.integrations.get("tailscale")?;
    let state = report.tailscale.as_ref()?;
    let detail = Some(crate::as_tailscale_status(state).to_owned());
    established_row("tailscale", availability, detail.clone()).or(Some(DoctorRow {
        name: "tailscale".into(),
        glyph: "?",
        state: "not readable",
        tone: Tone::Muted,
        detail,
    }))
}

/// A finding that is not an availability: a fact the report established, said in the words
/// of the design and not as a state to look into unless it is a cause.
fn fact_row(name: &str, state: &'static str, tone: Tone, detail: String) -> DoctorRow {
    let glyph = match tone {
        Tone::Bad => "!",
        _ => "·",
    };
    DoctorRow {
        name: name.to_owned(),
        glyph,
        state,
        tone,
        detail: Some(detail),
    }
}

/// The rows for what the report established about the local Tailscale beyond its state and
/// about this computer's host (`local_facts`, `doctor_host`): the same facts the text report
/// says, a row each, in its order.
fn fact_rows(report: &crate::DoctorReport) -> Vec<DoctorRow> {
    let mut rows = Vec::new();
    if let Some(source) = report.tailscale_source {
        let sentence = source.sentence().to_owned();
        rows.push(fact_row(
            "tailscale source",
            source.word(),
            Tone::Muted,
            sentence,
        ));
    }
    let causes = report.tailscale_notes.iter();
    rows.extend(causes.map(|cause| {
        fact_row(
            "tailscale note",
            cause.word(),
            Tone::Bad,
            cause.line().to_owned(),
        )
    }));
    if let Some(routes) = &report.tailscale_routes {
        rows.push(fact_row(
            "tailscale routes",
            "read",
            Tone::Muted,
            routes.short.clone(),
        ));
    }
    rows.extend(host_rows(report));
    rows.extend(virtual_mic_row(report));
    rows.extend(window_row(report));
    rows.extend(session_row(report));
    rows
}

/// The read-only virtual microphone driver row in the Doctor tab, matching `rdx doctor`.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn virtual_mic_row(report: &crate::DoctorReport) -> Option<DoctorRow> {
    use rdx_words::mic::doctor::DoctorState;
    let mic = report.virtual_mic.as_ref()?;
    let (state, tone) = match mic.doctor_state() {
        DoctorState::Ready => ("ready", Tone::Good),
        DoctorState::RestartRequired => ("restart needed", Tone::Warn),
        DoctorState::Outdated => ("outdated", Tone::Warn),
        DoctorState::NotInstalled => ("not installed", Tone::Muted),
        DoctorState::NotVerified => ("not verified", Tone::Bad),
        DoctorState::Unsupported => ("unsupported", Tone::Muted),
        DoctorState::ThirdPartyAvailable => ("third-party", Tone::Warn),
    };
    let detail = mic
        .describe()
        .replace("rdx host mic ", "/host mic ")
        .replace("rdx doctor", "/doctor");
    Some(fact_row("virtual mic", state, tone, detail))
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn virtual_mic_row(_report: &crate::DoctorReport) -> Option<DoctorRow> {
    None
}

/// The row for how the RDX window's last launch went, where the report read the record: the
/// words of `rdx doctor` (`launch_report`), with the repair typed as this interface types it.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn window_row(report: &crate::DoctorReport) -> Option<DoctorRow> {
    use crate::launch_report::LaunchReport;
    let launch = report.interface_launch.as_ref()?;
    let (state, tone) = match launch {
        LaunchReport::None => ("none", Tone::Muted),
        LaunchReport::Unreadable => ("unreadable", Tone::Muted),
        LaunchReport::Started { .. } => ("started", Tone::Muted),
        LaunchReport::Opened { .. } => ("opened", Tone::Good),
        LaunchReport::Failed { .. } => ("failed", Tone::Bad),
    };
    let sentence = launch.sentence(crate::owner_table::now());
    Some(fact_row(
        "app window",
        state,
        tone,
        sentence.replace("rdx update", "/update"),
    ))
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn window_row(_report: &crate::DoctorReport) -> Option<DoctorRow> {
    None
}

/// The row for the session a Linux background host captures. A session that is not one is
/// expected over SSH, so it is a state to know and not a fault.
#[cfg(target_os = "linux")]
fn session_row(report: &crate::DoctorReport) -> Option<DoctorRow> {
    let session = report.graphical_session.as_ref()?;
    let (state, tone) = match session.state {
        "gnome_x11" => ("gnome x11", Tone::Good),
        "wayland" => ("wayland", Tone::Good),
        _ => ("unavailable", Tone::Muted),
    };
    Some(fact_row(
        "graphical session",
        state,
        tone,
        session.note.clone(),
    ))
}

/// No other platform's host is part of a session that can be the wrong one.
#[cfg(not(target_os = "linux"))]
fn session_row(_report: &crate::DoctorReport) -> Option<DoctorRow> {
    None
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn host_rows(report: &crate::DoctorReport) -> Vec<DoctorRow> {
    use crate::doctor_host::Access;
    let Some(host) = &report.host else {
        return Vec::new();
    };
    let (state, tone) = match host.access {
        Access::NoHost => ("no host", Tone::Muted),
        Access::Confirmed => ("confirmed", Tone::Good),
        Access::Older => ("older host", Tone::Bad),
        Access::Unchecked => ("unchecked", Tone::Bad),
    };
    let mut rows = vec![fact_row("host access", state, tone, host.notes.join(" "))];
    if let Some(media) = &host.media {
        let state = if media.route == "not_followed" {
            "not followed"
        } else {
            media.route
        };
        rows.push(fact_row(
            "host media",
            state,
            Tone::Muted,
            media.note.to_owned(),
        ));
    }
    if let Some(mic) = &host.mic {
        let state = if mic.policy == "not_followed" {
            "not followed"
        } else {
            mic.policy
        };
        rows.push(fact_row(
            "host mic",
            state,
            Tone::Muted,
            mic.note.to_owned(),
        ));
    }
    if let Some(firewall) = &host.firewall {
        let tone = match firewall.state {
            "admitted" => Tone::Good,
            "public network" | "shielded" | "blocked" => Tone::Bad,
            "turned off" | "missing" | "unconfirmed" => Tone::Warn,
            _ => Tone::Muted,
        };
        rows.push(fact_row(
            "host firewall",
            firewall.state,
            tone,
            firewall.note.clone(),
        ));
    }
    rows
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn host_rows(_report: &crate::DoctorReport) -> Vec<DoctorRow> {
    Vec::new()
}

/// The installed-component line `rdx doctor` shows for `host` and `app`.
fn component_detail(report: &crate::DoctorReport, name: &str) -> Option<String> {
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    {
        report
            .components
            .as_ref()?
            .get(name)
            .map(|component| component.describe())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = (report, name);
        None
    }
}

impl DoctorData {
    /// The tab's projection of the report `rdx doctor` prints. It lists only what doctor
    /// established:
    /// - `diagnostics` and `device_listing`, which this build always has;
    /// - `tailscale`, which `inspect` reads from the daemon;
    /// - `host` and `app` where `inspect` checked the installed component, which makes
    ///   them available or unavailable, with the line the command prints for each.
    ///
    /// It leaves out every capability that is still `unknown` or `not_implemented` after
    /// `inspect`, because that is never a finding: `permission_checks` and
    /// `authenticated_readiness` are what doctor does not do by design, and `host` and
    /// `app` on a build with no catalog for one only repeat what was compiled, which the
    /// Host tab and the join keys already say. `DOCTOR_FOOTER` says where those things are shown. The CLI
    /// report keeps every row: scripts read it.
    pub fn from_report(report: &crate::DoctorReport) -> Self {
        let capabilities = report
            .capabilities
            .iter()
            .filter_map(|(name, availability)| {
                established_row(name, availability, component_detail(report, name))
            });
        Self {
            info: DoctorInfo {
                summary: format!(
                    "RDX {} · {} {}",
                    report.version, report.platform.os, report.platform.arch
                ),
                note: DOCTOR_FOOTER.to_owned(),
            },
            rows: tailscale_row(report)
                .into_iter()
                .chain(fact_rows(report))
                .chain(capabilities)
                .collect(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TailscaleView {
    Checking,
    Running,
    NotRunning,
    /// RDX found no program to ask where it looks for one.
    NotFound,
    /// RDX found a program there and does not ask it. The access card says why, in the
    /// host's own line, and the row under the device list says where that is.
    Refused,
    /// The local Tailscale's own endpoint is there and RDX does not use it. Said where and
    /// as a refused program is, in words that name no program.
    EndpointRefused,
    Unknown,
}

impl TailscaleView {
    pub fn from_state(state: &discovery::TailscaleState) -> Self {
        match state {
            discovery::TailscaleState::Running => Self::Running,
            discovery::TailscaleState::NotRunning => Self::NotRunning,
            discovery::TailscaleState::NotFound => Self::NotFound,
            discovery::TailscaleState::Refused => Self::Refused,
            discovery::TailscaleState::EndpointRefused => Self::EndpointRefused,
            discovery::TailscaleState::Unknown => Self::Unknown,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Checking => "checking…",
            Self::Running => "running",
            Self::NotRunning => "not running",
            Self::NotFound => "not found",
            Self::Refused => "not asked",
            Self::EndpointRefused => "not used",
            Self::Unknown => "unknown",
        }
    }

    /// The row under the device list where RDX asks no Tailscale program: the list then
    /// holds no Tailscale machine, and must not read as a tailnet without machines. None
    /// where a program is asked.
    pub fn unasked_row(self) -> Option<&'static str> {
        match self {
            Self::NotFound => Some(NOT_FOUND_ROW),
            Self::Refused => Some(NOT_ASKED_ROW),
            Self::EndpointRefused => Some(ENDPOINT_ROW),
            Self::Checking | Self::Running | Self::NotRunning | Self::Unknown => None,
        }
    }

    pub fn glyph(self) -> &'static str {
        match self {
            Self::Running => "●",
            Self::NotRunning | Self::Refused | Self::EndpointRefused => "◌",
            Self::Checking | Self::NotFound | Self::Unknown => "?",
        }
    }

    pub fn tone(self) -> Tone {
        match self {
            Self::Running => Tone::Good,
            Self::NotRunning | Self::Refused | Self::EndpointRefused => Tone::Bad,
            Self::Checking | Self::NotFound | Self::Unknown => Tone::Muted,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use discovery::{Availability, TailscaleState};

    /// The report as `rdx doctor` builds it, with the rows of one platform shape in place of
    /// this build's own. `tailscale` is what `inspect` read; None is a report it never saw.
    fn report(
        host: Availability,
        app: Availability,
        tailscale: Option<TailscaleState>,
    ) -> crate::DoctorReport {
        let mut report = crate::doctor();
        report.capabilities.insert("host", host);
        report.capabilities.insert("app", app);
        let availability = match tailscale {
            Some(TailscaleState::Running) => Availability::Available,
            Some(TailscaleState::Unknown) | None => Availability::Unknown,
            Some(_) => Availability::Unavailable,
        };
        report.integrations.insert("tailscale", availability);
        report.tailscale = tailscale;
        report
    }

    fn listed(data: &DoctorData) -> Vec<(&str, &str)> {
        let rows = data.rows.iter();
        rows.map(|row| (row.name.as_str(), row.state)).collect()
    }

    #[test]
    fn the_doctor_tab_lists_only_what_doctor_established_on_each_platform_shape() {
        use Availability::{Available, NotImplemented, Unavailable, Unknown};
        let running = || Some(TailscaleState::Running);
        let always = [
            ("tailscale", "available"),
            ("device listing", "available"),
            ("diagnostics", "available"),
        ];
        // macOS: inspect checked both installed components, which are listed in the report's
        // order of capabilities.
        let mac = DoctorData::from_report(&report(Available, Unavailable, running()));
        let expected = [
            ("tailscale", "available"),
            ("app", "unavailable"),
            ("device listing", "available"),
            ("diagnostics", "available"),
            ("host", "available"),
        ];
        assert_eq!(listed(&mac), expected);
        // Before inspect, or with neither component established: nothing to list for them.
        let linux = DoctorData::from_report(&report(Unknown, Unknown, running()));
        assert_eq!(listed(&linux), always);
        // Windows without catalogs: the build cannot host or join, which is not a finding.
        let bare = DoctorData::from_report(&report(NotImplemented, NotImplemented, running()));
        assert_eq!(listed(&bare), always);
        for data in [mac, linux, bare] {
            assert_eq!(data.info.note, DOCTOR_FOOTER);
            assert!(data.info.summary.starts_with("RDX "));
        }
    }

    /// Every platform reads the installed components, so the tab says what is wrong with one
    /// in the command's words: not installed, or installed but not usable.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn the_doctor_tab_says_what_each_installed_component_came_to() {
        use crate::{record_components, ComponentReport};
        use std::collections::BTreeMap;
        use std::io;
        let found = |lookup: io::Result<()>| {
            ComponentReport::of_lookup(&lookup, |()| {
                ComponentReport::matching(env!("CARGO_PKG_VERSION"), rdx_control::CONTROL_PROTOCOL)
            })
        };
        let read = |host: ComponentReport, app: ComponentReport| {
            let mut report = report(
                Availability::Unknown,
                Availability::Unknown,
                Some(TailscaleState::Running),
            );
            record_components(&mut report, BTreeMap::from([("host", host), ("app", app)]));
            DoctorData::from_report(&report).rows
        };
        let details = |rows: &[DoctorRow]| -> Vec<(String, &'static str, Option<String>)> {
            let installed = rows
                .iter()
                .filter(|row| ["host", "app"].contains(&row.name.as_str()));
            installed
                .map(|row| (row.name.clone(), row.state, row.detail.clone()))
                .collect()
        };

        let rows = read(
            found(Err(io::ErrorKind::NotFound.into())),
            found(Err(io::Error::other("synthetic"))),
        );
        assert_eq!(
            details(&rows),
            [
                (
                    "app".into(),
                    "unavailable",
                    Some(
                        "installed but not usable with this CLI; update or reinstall the matching RDX components"
                            .into()
                    )
                ),
                ("host".into(), "unavailable", Some("not installed".into())),
            ]
        );

        let rows = read(found(Ok(())), ComponentReport::no_catalog());
        let matching = format!(
            "installed {} ({}), matches this CLI",
            env!("CARGO_PKG_VERSION"),
            rdx_control::CHANNEL
        );
        // A build with no catalog for the app established nothing about it: no row.
        assert_eq!(
            details(&rows),
            [("host".into(), "available", Some(matching))]
        );
    }

    /// The tab shows the facts the text report says, in its order, a row each, and none
    /// where nothing was read.
    #[test]
    fn the_doctor_tab_shows_the_facts_the_report_established_in_the_reports_order() {
        use crate::local_facts::{Cause, Routes};
        use Availability::Unknown;
        let none =
            DoctorData::from_report(&report(Unknown, Unknown, Some(TailscaleState::Running)));
        let names = |data: &DoctorData| -> Vec<String> {
            data.rows.iter().map(|row| row.name.clone()).collect()
        };
        assert_eq!(names(&none), ["tailscale", "device listing", "diagnostics"]);

        let mut read = report(Unknown, Unknown, Some(TailscaleState::Running));
        read.tailscale_source = Some(crate::local_facts::AskedThrough::Cli);
        read.tailscale_notes = vec![Cause::Stopped, Cause::KeyExpired];
        let routes = Routes {
            direct: 1,
            peer_relay: 2,
            ..Routes::default()
        };
        read.tailscale_routes = Some(routes.report());
        let rows = DoctorData::from_report(&read).rows;
        let facts: Vec<_> = rows
            .iter()
            .filter(|row| row.name.starts_with("tailscale "))
            .map(|row| {
                (
                    row.name.as_str(),
                    row.state,
                    row.tone,
                    row.detail.clone().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            facts,
            [
                (
                    "tailscale source",
                    "cli",
                    Tone::Muted,
                    "Tailscale is asked through the tailscale program.".to_owned()
                ),
                (
                    "tailscale note",
                    "stopped",
                    Tone::Bad,
                    "Tailscale is stopped on this computer.".to_owned()
                ),
                (
                    "tailscale note",
                    "key expired",
                    Tone::Bad,
                    "This computer's Tailscale key has expired.".to_owned()
                ),
                (
                    "tailscale routes",
                    "read",
                    Tone::Muted,
                    "1 direct, 2 via your devices".to_owned()
                ),
            ]
        );
        // They stand right after the Tailscale row and before the capabilities.
        assert_eq!(rows[0].name, "tailscale");
        assert_eq!(rows[5].name, "device listing");
    }

    /// The tab shows how the RDX window's last launch went, in the words of `rdx doctor` with
    /// the repair typed as the interface's own command, and no row where the report read none.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn the_doctor_tab_says_how_the_rdx_window_last_launched() {
        use crate::launch_report::{Kind, LaunchReport};
        use Availability::Unknown;
        let three_days_ago = u64::try_from(crate::owner_table::now() - 3 * 86_400).unwrap();
        let build = || "rdx-interface 0.2.0".to_owned();
        let row = |launch: Option<LaunchReport>| {
            let mut read = report(Unknown, Unknown, Some(TailscaleState::Running));
            read.interface_launch = launch;
            let rows = DoctorData::from_report(&read).rows;
            rows.into_iter()
                .find(|row| row.name == "app window")
                .map(|row| (row.state, row.tone, row.detail.unwrap()))
        };
        assert_eq!(row(None), None);
        assert_eq!(
            row(Some(LaunchReport::None)),
            Some(("none", Tone::Muted, "No launch recorded yet.".to_owned()))
        );
        assert_eq!(
            row(Some(LaunchReport::Unreadable)),
            Some((
                "unreadable",
                Tone::Muted,
                "The record of the last launch could not be read.".to_owned()
            ))
        );
        assert_eq!(
            row(Some(LaunchReport::Started {
                at: three_days_ago,
                build: build()
            })),
            Some((
                "started",
                Tone::Muted,
                "Started 3 days ago and has not been seen open.".to_owned()
            ))
        );
        assert_eq!(
            row(Some(LaunchReport::Opened {
                at: three_days_ago,
                build: build()
            })),
            Some(("opened", Tone::Good, "Opened 3 days ago.".to_owned()))
        );
        assert_eq!(
            row(Some(LaunchReport::Failed {
                kind: Kind::NotStarted,
                at: three_days_ago,
                build: build(),
                repair: None
            })),
            Some((
                "failed",
                Tone::Bad,
                "Failed to open 3 days ago: the system did not start it. Run /update --repair, or open RDX and press Repair.".to_owned()
            ))
        );
    }

    /// A Linux report says whether the session doctor ran in is the one a background host
    /// captures, as the text report does, and a tab that cannot ask has no row for it.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_doctor_tab_says_which_desktop_session_a_background_host_would_capture() {
        use crate::SessionReport;
        use Availability::Unknown;
        let row = |session: Option<SessionReport>| {
            let mut read = report(Unknown, Unknown, Some(TailscaleState::Running));
            read.graphical_session = session;
            let rows = DoctorData::from_report(&read).rows;
            rows.into_iter()
                .find(|row| row.name == "graphical session")
                .map(|row| (row.state, row.tone, row.detail.unwrap()))
        };
        use crate::linux_startup::DesktopSession;
        for (session, state) in [
            (DesktopSession::GnomeX11, "gnome x11"),
            (DesktopSession::Wayland, "wayland"),
        ] {
            let ready = SessionReport::of(Ok(session));
            let ready_words = ready.note.clone();
            assert_eq!(row(Some(ready)), Some((state, Tone::Good, ready_words)));
        }
        let refused = SessionReport::of(Err(rdx_control::invalid("DISPLAY is unavailable")));
        let (state, tone, detail) = row(Some(refused)).unwrap();
        assert_eq!((state, tone), ("unavailable", Tone::Muted));
        assert!(detail.contains("(DISPLAY is unavailable)"), "{detail}");
        assert_eq!(row(None), None);
    }

    #[test]
    fn the_tailscale_row_says_what_the_read_found_and_is_absent_without_a_read() {
        use Availability::Unknown;
        let row = |tailscale| {
            let data = DoctorData::from_report(&report(Unknown, Unknown, tailscale));
            data.rows.into_iter().find(|row| row.name == "tailscale")
        };
        let stopped = row(Some(TailscaleState::NotRunning)).unwrap();
        assert_eq!(stopped.state, "unavailable");
        assert_eq!(stopped.detail.as_deref(), Some("installed but not running"));
        let unread = row(Some(TailscaleState::Unknown)).unwrap();
        assert_eq!(unread.state, "not readable");
        assert!(unread.detail.unwrap().contains("could not be read"));
        // No program to ask is a finding too, and neither case is called a missing install.
        // The words are the header chip's: the row has 14 columns for them in the narrowest
        // window, and words that began "program found" were cut to their opposite there.
        for (state, words) in [
            (TailscaleState::NotFound, "not found"),
            (TailscaleState::Refused, "not asked"),
            (TailscaleState::EndpointRefused, "not used"),
        ] {
            let unasked = row(Some(state)).unwrap();
            assert_eq!(unasked.state, "unavailable");
            assert_eq!(unasked.detail.as_deref(), Some(words));
        }
        assert_eq!(row(None), None);
    }

    #[test]
    fn pairings_keep_the_cli_labels() {
        let row = PairingRow::from_pairing(&devices::Pairing {
            id: "a1b2c3d4e5f6".into(),
            relationship: devices::Relationship::JoinableHost,
            status: devices::Status::Pending,
            address: Some("192.0.2.4:49379".into()),
            name: Some("Studio".into()),
            name_kind: None,
            reported_name: None,
            handle: None,
        });
        assert_eq!(row.nickname.as_deref(), Some("Studio"));
        assert_eq!(row.relationship, "host this computer joins");
        assert_eq!(row.status_label, "pending");
        assert_eq!(row.tone, Tone::Warn);
        assert_eq!(row.address.as_deref(), Some("192.0.2.4:49379"));
    }

    #[test]
    fn the_doctor_tab_shows_host_firewall_and_lan_profile() {
        use rdx_ops::doctor_host::{Access, FirewallReport, HostReport};
        use Availability::Unknown;

        let row = |firewall: Option<FirewallReport>| {
            let mut read = report(Unknown, Unknown, Some(TailscaleState::Running));
            read.host = Some(HostReport {
                access: Access::NoHost,
                notes: Vec::new(),
                media: None,
                mic: None,
                firewall,
                tailscale_program: None,
            });
            DoctorData::from_report(&read)
                .rows
                .into_iter()
                .find(|row| row.name == "host firewall")
                .map(|row| (row.state, row.tone, row.detail.unwrap()))
        };

        assert_eq!(row(None), None);
        assert_eq!(
            row(Some(FirewallReport {
                state: "admitted",
                lan_profile: "Private",
                note: "Windows Defender Firewall admits this host (LAN profile: Private).".into(),
            })),
            Some((
                "admitted",
                Tone::Good,
                "Windows Defender Firewall admits this host (LAN profile: Private).".into(),
            ))
        );
        assert_eq!(
            row(Some(FirewallReport {
                state: "public network",
                lan_profile: "Public",
                note: "LAN profile is Public; switch it to Private.".into(),
            })),
            Some((
                "public network",
                Tone::Bad,
                "LAN profile is Public; switch it to Private.".into(),
            ))
        );
        assert_eq!(
            row(Some(FirewallReport {
                state: "missing",
                lan_profile: "Private",
                note: "Firewall rule missing.".into(),
            })),
            Some(("missing", Tone::Warn, "Firewall rule missing.".into()))
        );
        assert_eq!(
            row(Some(FirewallReport {
                state: "blocked",
                lan_profile: "Private",
                note: "Blocked by rule.".into(),
            })),
            Some(("blocked", Tone::Bad, "Blocked by rule.".into()))
        );
        assert_eq!(
            row(Some(FirewallReport {
                state: "unreadable",
                lan_profile: "none active",
                note: "Could not read firewall.".into(),
            })),
            Some(("unreadable", Tone::Muted, "Could not read firewall.".into()))
        );
    }
}
