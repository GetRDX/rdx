//! Display rows and group rules shared by the terminal interface and the app.
use crate::discovery::{self, LanCheck};
use rdx_session::HostIdentity;
use std::net::{IpAddr, SocketAddr};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Good,
    Warn,
    Bad,
    Muted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusKind {
    Available,
    InUse,
    NeedsPermission,
    Offline,
    NotResponding,
    /// The host answered that it does not let this device in.
    NotAllowed,
    Unknown,
}

impl StatusKind {
    pub fn from_status(status: &discovery::Status) -> Self {
        match status {
            discovery::Status::Available => Self::Available,
            discovery::Status::InUse => Self::InUse,
            discovery::Status::NeedsPermission => Self::NeedsPermission,
            discovery::Status::Offline => Self::Offline,
            discovery::Status::RdxNotResponding => Self::NotResponding,
            discovery::Status::NotAllowed => Self::NotAllowed,
            discovery::Status::Unknown => Self::Unknown,
        }
    }

    pub fn glyph(self) -> &'static str {
        match self {
            Self::Available => "●",
            Self::InUse => "◐",
            Self::Offline => "◌",
            Self::NeedsPermission | Self::NotAllowed => "!",
            Self::NotResponding | Self::Unknown => "?",
        }
    }

    /// The word shown beside the glyph in the list, so status never relies on colour alone.
    pub fn short(self) -> &'static str {
        self.label().short
    }

    pub fn label(self) -> rdx_words::Label {
        match self {
            Self::Available => rdx_words::AVAILABLE,
            Self::InUse => rdx_words::IN_USE,
            Self::Offline => rdx_words::OFFLINE,
            Self::NeedsPermission => rdx_words::NEEDS_PERMISSION,
            Self::NotResponding => rdx_words::NOT_RESPONDING,
            Self::NotAllowed => rdx_words::NOT_AUTHORIZED,
            Self::Unknown => rdx_words::UNKNOWN,
        }
    }

    pub fn tone(self) -> Tone {
        match self {
            Self::Available => Tone::Good,
            Self::InUse | Self::NeedsPermission | Self::NotAllowed => Tone::Warn,
            Self::NotResponding => Tone::Bad,
            Self::Offline | Self::Unknown => Tone::Muted,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostRow {
    pub listener: String,
    pub screen_capture: String,
    pub accessibility: String,
    pub desktop: String,
    pub occupancy: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    Tailscale,
    PairedLan,
}

impl SourceKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Tailscale => "Tailscale",
            Self::PairedLan => "Paired LAN",
        }
    }
}

/// What an authenticated status check learned: which hosting instance answered, and on which
/// socket. A managed join is bound to both. It is a moment in time; the owner checks the
/// instance again when it connects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    pub host: HostIdentity,
    pub address: SocketAddr,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceRow {
    pub id: String,
    pub name: String,
    pub status: StatusKind,
    pub status_label: &'static str,
    /// The status is what the host itself answered in the pass that made this row. A machine
    /// that is left unasked is listed as not allowed without having answered
    /// (`discovery::hold_refused`).
    pub is_answered: bool,
    pub source: SourceKind,
    pub observation: Option<Observation>,
    /// What the saved-pairing check found, for a paired LAN computer read from the viewer owner
    /// or the pairing store; a remembered entry that nothing has verified has none.
    pub lan: Option<discovery::LanCheck>,
    pub join_target: Option<String>,
    pub addresses: Vec<String>,
    pub last_seen: Option<String>,
    /// How this computer reaches the device over Tailscale, in the sentence every surface
    /// says it in (`discovery::ListedPath`). None for a LAN row and where it is not known.
    pub route_line: Option<String>,
    /// How long ago the last handshake with the device was, as of the last status read
    /// (`discovery::ListedPath::handshake_line`). Said in the detail pane only.
    pub handshake_line: Option<String>,
    /// The machine answered as an RDX host on an earlier day (`discovery::Device`). Said
    /// only while it has not answered the check of the list that made this row.
    pub was_rdx_host: bool,
    pub host: Option<HostRow>,
}

impl DeviceRow {
    /// The note for a machine that answered as an RDX host before and has not answered the
    /// check of this list (`discovery::Device::seen_line`).
    pub fn seen_line(&self) -> Option<&'static str> {
        (self.was_rdx_host && !self.is_answered).then_some(discovery::WAS_RDX_HOST)
    }

    pub fn from_device(device: &discovery::Device) -> Self {
        Self {
            id: device.id.clone(),
            name: device.name.clone(),
            status: StatusKind::from_status(&device.status),
            status_label: device.status.label(),
            is_answered: device.status_observed_at.is_some(),
            source: match device.source {
                discovery::Source::Tailscale => SourceKind::Tailscale,
                discovery::Source::PairedLan => SourceKind::PairedLan,
            },
            observation: device
                .observed_host
                .clone()
                .zip(device.observed_address)
                .map(|(host, address)| Observation { host, address }),
            lan: device.lan_check.clone(),
            join_target: device.join_target.clone(),
            addresses: device.addresses.clone(),
            last_seen: device.last_seen_shown().map(str::to_owned),
            route_line: device.path.as_ref().map(discovery::ListedPath::line),
            handshake_line: device
                .path
                .as_ref()
                .and_then(discovery::ListedPath::handshake_line),
            was_rdx_host: device.was_rdx_host,
            host: device.host_status.as_ref().map(|status| HostRow {
                listener: status.listener.clone(),
                screen_capture: status.screen_capture.clone(),
                accessibility: status.accessibility.clone(),
                desktop: status.desktop.clone(),
                occupancy: status.occupancy.clone(),
            }),
        }
    }
}

/// The groups in reading order, which is also the order the cursor walks them in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    /// Reached over this network, and something can be done with it now.
    Local,
    /// A same-owner Tailscale machine that Tailscale does not report offline.
    Tailscale,
    /// A Tailscale machine that is online but whose RDX host did not answer its status check.
    NotResponding,
    /// Cannot be reached now, whichever way it would be.
    Offline,
}

impl Group {
    pub const ALL: [Group; 4] = [
        Group::Local,
        Group::Tailscale,
        Group::NotResponding,
        Group::Offline,
    ];
    /// How many groups there are.
    pub const COUNT: usize = Self::ALL.len();

    pub fn index(self) -> usize {
        self as usize
    }

    pub fn title(self) -> &'static str {
        match self {
            Group::Local => "Local",
            Group::Tailscale => "Tailscale",
            Group::NotResponding => rdx_words::NOT_RESPONDING.full,
            Group::Offline => "Offline",
        }
    }

    /// The group's word in a saved file and on a command line.
    pub fn word(self) -> &'static str {
        match self {
            Group::Local => "local",
            Group::Tailscale => "tailscale",
            Group::NotResponding => "not-responding",
            Group::Offline => "offline",
        }
    }

    /// The group a word names, as [`Self::word`] spells it.
    pub fn from_word(word: &str) -> Option<Group> {
        Self::ALL.into_iter().find(|group| group.word() == word)
    }
}

/// The group that lists `device`. A Tailscale machine is offline only when Tailscale says so,
/// or when it is tracked and missing from the tailnet. One whose RDX host did not answer its
/// status check is under Not responding, out of the way of the machines that can be joined;
/// whatever else its host answered, or before it was asked, it stays under Tailscale. A saved
/// pairing is under Local when its authenticated check
/// answered. It is offline when the check got no answer, and when the pairing was never
/// finished: no refresh changes that, and its row cannot be joined. Remembered history was
/// never verified, so it can never be reached from its row either.
///
/// `LanCheck::Unavailable` is a state of the owner's wire that nothing sends today: when the
/// pairings cannot be checked (a running viewer holds the store, or `RDX_STATE_DIR` is set)
/// there are no pairing rows at all, and a warning under the list says why. A row that did
/// come with it is kept under Local, since its check may still answer on the next refresh.
pub fn group_of(device: &DeviceRow) -> Group {
    match (device.source, &device.lan) {
        (SourceKind::Tailscale, _) if device.status == StatusKind::Offline => Group::Offline,
        (SourceKind::Tailscale, _) if device.status == StatusKind::NotResponding => {
            Group::NotResponding
        }
        (SourceKind::Tailscale, _) => Group::Tailscale,
        (SourceKind::PairedLan, Some(LanCheck::Reachable { .. } | LanCheck::Unavailable)) => {
            Group::Local
        }
        (SourceKind::PairedLan, Some(LanCheck::Unreachable | LanCheck::Pending) | None) => {
            Group::Offline
        }
    }
}

fn is_remembered(device: &DeviceRow) -> bool {
    device.source == SourceKind::PairedLan && device.lan.is_none()
}

/// The addresses at which a saved pairing answered its authenticated check.
fn verified_addresses(devices: &[DeviceRow]) -> Vec<IpAddr> {
    let routes = devices.iter().filter_map(|device| match &device.lan {
        Some(LanCheck::Reachable { route, .. }) => Some(route.ip()),
        Some(LanCheck::Unreachable | LanCheck::Pending | LanCheck::Unavailable) | None => None,
    });
    routes.collect()
}

/// A remembered entry for an address where a saved pairing just answered: the pairing's row
/// already stands for that computer, so the unverified entry is left out of the list.
fn is_represented(device: &DeviceRow, verified: &[IpAddr]) -> bool {
    let mut addresses = device.addresses.iter().filter_map(|a| a.parse().ok());
    is_remembered(device) && addresses.any(|address: IpAddr| verified.contains(&address))
}

/// Whether the list shows a remembered entry: one that no answering pairing stands for.
pub fn lists_remembered(devices: &[DeviceRow]) -> bool {
    let verified = verified_addresses(devices);
    let mut remembered = devices.iter().filter(|device| is_remembered(device));
    remembered.any(|device| !is_represented(device, &verified))
}

/// Local discovery rows stay in the caller's types, without a dependency on its wire protocol.
pub enum ListedEntry<'a, Nearby, Silent> {
    Device(&'a DeviceRow),
    Nearby(&'a Nearby),
    Silent(&'a Silent),
}

/// Display rows in reading order, omitting remembered entries represented by a verified pairing.
pub fn sections<'a, Nearby, Silent>(
    devices: &'a [DeviceRow],
    nearby: &'a [Nearby],
    silent: &'a [Silent],
) -> [Vec<ListedEntry<'a, Nearby, Silent>>; Group::COUNT] {
    let verified = verified_addresses(devices);
    let mut groups: [Vec<ListedEntry<'a, Nearby, Silent>>; Group::COUNT] = Default::default();
    for device in devices
        .iter()
        .filter(|device| !is_represented(device, &verified))
    {
        groups[group_of(device).index()].push(ListedEntry::Device(device));
    }
    groups[Group::Local.index()].extend(nearby.iter().map(ListedEntry::Nearby));
    // Last in the group: what can be joined comes before what only shows that it is there.
    groups[Group::Local.index()].extend(silent.iter().map(ListedEntry::Silent));
    groups
}
/// The hosting instance an authenticated check found behind a row, if one answered.
fn instance_of(device: &DeviceRow) -> Option<&rdx_session::HostInstance> {
    match (device.source, &device.lan, &device.observation) {
        (SourceKind::Tailscale, _, Some(observation)) => Some(&observation.host.instance),
        (SourceKind::PairedLan, Some(LanCheck::Reachable { instance, .. }), _) => Some(instance),
        (SourceKind::Tailscale, _, None)
        | (
            SourceKind::PairedLan,
            Some(LanCheck::Unreachable | LanCheck::Pending | LanCheck::Unavailable) | None,
            _,
        ) => None,
    }
}

/// The other row of the computer behind `device`: the saved pairing whose check named the
/// hosting instance a Tailscale machine's status check observed, or the reverse. Only hosting
/// instances are compared, never names or addresses. The instance has to be named by exactly
/// these two rows: with a third, nothing says which two are one computer, and counting every
/// row keeps the answer the same whichever of them asks.
pub fn twin<'a>(devices: &'a [DeviceRow], device: &DeviceRow) -> Option<&'a DeviceRow> {
    let instance = instance_of(device)?;
    let rows = devices.iter();
    let mut others =
        rows.filter(|other| other.id != device.id && instance_of(other) == Some(instance));
    let twin = others.next()?;
    let is_only = others.next().is_none();
    (is_only && twin.source != device.source).then_some(twin)
}

/// How an Offline row would be reached, which its group no longer says. A pairing that was
/// never finished has the word the Pairings tab gives it, and a remembered entry says that it
/// is only that: neither can be joined from its row, whatever the network.
pub fn reach(device: &DeviceRow) -> &'static str {
    match (device.source, &device.lan) {
        (SourceKind::Tailscale, _) => "Tailscale",
        (SourceKind::PairedLan, Some(LanCheck::Pending)) => "pending",
        (
            SourceKind::PairedLan,
            Some(LanCheck::Reachable { .. } | LanCheck::Unreachable | LanCheck::Unavailable),
        ) => "Local",
        (SourceKind::PairedLan, None) => "remembered",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NearbyTrust {
    Paired,
    Unverified,
}

impl NearbyTrust {
    pub fn short(self) -> &'static str {
        match self {
            Self::Paired => "paired",
            Self::Unverified => "unverified",
        }
    }

    /// The word beside the row in the list, which says what joining it takes.
    pub fn listed(self) -> &'static str {
        match self {
            Self::Paired => "paired",
            Self::Unverified => "needs code",
        }
    }

    /// What the owner will ask for when this row is opened.
    pub fn pairing(self) -> &'static str {
        match self {
            Self::Paired => "Saved pairing, no code needed.",
            Self::Unverified => "Needs the code the host shows.",
        }
    }

    pub fn tone(self) -> Tone {
        match self {
            Self::Paired => Tone::Good,
            Self::Unverified => Tone::Warn,
        }
    }
}
