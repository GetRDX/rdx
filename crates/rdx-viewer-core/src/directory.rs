//! The home window's list: what is read, when it is read again, and how what was read
//! becomes the rows a shell draws.
//!
//! Everything a row says comes from `rdx-devices`, which `rdx` and `rdx tui` list by: the
//! Tailscale machines and their status checks, the grouping, the order, the labels and the
//! notes. This module only reads on time ([`Pace`]) and turns the library's rows into the
//! facade's, in one place and one direction ([`listed`]). It words no status itself, and a
//! row says of a host only what that host answered the pass that made the row.
//!
//! What the computer's surroundings are is asked through [`Sources`]: which local Tailscale
//! to ask (the one lookup's, and no other), what a host answers a status check, and which
//! hosts announce themselves on this network. A desktop shell gets the system's own
//! (`worker::system`); a test stands in for the system at that edge.
//!
//! A library row prints its name and addresses, and so does everything read here. None of
//! it is ever formatted into a log line: the lines name groups, counts and kinds.
#![cfg_attr(
    not(any(target_os = "macos", target_os = "windows", target_os = "linux")),
    allow(dead_code)
)]

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
mod worker;

use crate::facade::{
    DeviceGlyph, DeviceGroup, DeviceRow, DeviceStatus, DirectoryError, DirectoryEvents,
    GroupNotice, HiddenGroup, ListRead, LocalNetworkAccess, LocalNetworkAlert, PlatformServices,
    TailscaleFilterMode, Target,
};
use crate::pairing::{Entry, Known};
use rdx_devices::device_groups::Hidden;
use rdx_devices::discovery::{self, safe_text, LanCheck, NoProgram};
use rdx_devices::rows::{self, Group, ListedEntry, NearbyTrust, SourceKind, StatusKind};
use rdx_devices::tracked_devices::Tracked;
use rdx_devices::updates::REFRESH_INTERVAL;
use rdx_session::lan::PairingCode;
use rdx_session::{Error, HostObservation, LocalTailscale, PublicTarget};
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::mpsc;

/// What a host answers a status check, once it has.
pub(crate) type Probe = Pin<Box<dyn Future<Output = Result<HostObservation, Error>> + Send>>;

/// This computer's surroundings, as the directory asks about them. Every call may block and
/// is made on a thread of the core that may: never on the directory's own. The trait is
/// the core's alone and no part of the facade.
pub(crate) trait Sources: Send + Sync {
    /// The local Tailscale to ask now, or why none is asked. On a computer where
    /// `rdx_session::find_local_tailscale` looks for one, this is what that lookup gives
    /// and nothing found another way.
    fn tailscale(&self) -> Result<Arc<dyn LocalTailscale>, NoProgram>;
    /// Asks the host at `target` for its status, through `tailscale`: the one [`Self::tailscale`]
    /// gave the pass, read once for it. The host judges who asks.
    fn probe(&self, target: PublicTarget, tailscale: Arc<dyn LocalTailscale>) -> Probe;
    /// The hosts that announce themselves on this network now.
    fn nearby(&self) -> Nearby;
}

/// How far the search of this network came.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Search {
    /// It ran: what is listed is what is there.
    Whole,
    /// The platform does not let this app look (macOS Local Network).
    Denied,
    /// It ran and found nothing, and the app's own check found that macOS has not been
    /// answered whether this app may look: nothing is found until it is.
    Unanswered,
    /// It has not come to an end, or cannot run: that nothing is listed says nothing.
    Incomplete,
}

/// What a search of this network found.
pub(crate) struct Nearby {
    pub hosts: Vec<NearbyHost>,
    pub search: Search,
}

/// A host as it announces itself. The name and the addresses are somebody's: never logged.
#[derive(Clone)]
pub(crate) struct NearbyHost {
    /// Names the announcement to the search that found it.
    pub id: u64,
    pub name: String,
    pub routes: Vec<SocketAddr>,
    /// The digest of the key the host announces, where it announces one.
    pub key_hint: Option<String>,
}

/// How a directory holds the pairing store's outbound role, which one process has at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Holding {
    /// Through this process's one holder (`crate::store`), with the process's other users of
    /// the store, which lets go five seconds after the last use: the RDX app, whose own
    /// viewer runs in its process.
    Shared,
    /// Borrowed from whoever else has it: a pass opens the role only where nobody holds it,
    /// without waiting, and gives it back as its use ends. Where another process holds it,
    /// the pass asks no saved pairing's host and lists the pairings from a read that takes no
    /// lock. An interface beside a viewer of another process lists so, which then never keeps
    /// that viewer from the store for longer than a check.
    Borrowed,
}

/// What one look at the list reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Read {
    /// Everything: the saved pairings' checks, this network, the Tailscale machines and a
    /// status check of each that may answer.
    Pass,
    /// One status read of the local Tailscale, and a status check of the machines that
    /// came online.
    Tailnet,
}

/// When the list is read again: a change of the local Tailscale re-reads at once, a pass
/// follows fifteen seconds after the last pass's result whatever came between, and a person
/// who asks gets a pass now. One read runs at a time, so no host is asked twice at once and
/// no older answer lands over a newer one.
///
/// It is pure. Time is an argument, a span on the core's clock, so the rule is tested
/// without waiting for it.
pub(crate) struct Pace {
    pass_at: Duration,
    reading: Option<Read>,
    /// A change came that no read has looked at yet.
    has_tick: bool,
    /// A person asked while a pass was already reading.
    is_asked: bool,
}

impl Pace {
    /// The first pass is due at once.
    pub(crate) fn new(now: Duration) -> Self {
        Self {
            pass_at: now,
            reading: None,
            has_tick: false,
            is_asked: false,
        }
    }

    /// The local Tailscale says something changed.
    pub(crate) fn tick(&mut self) {
        self.has_tick = true;
    }

    /// A person asked for the list to be read again.
    pub(crate) fn asked(&mut self, now: Duration) {
        self.pass_at = now;
        self.is_asked = true;
    }

    /// What to read at `now`. None while a read is under way, and while nothing is due.
    pub(crate) fn next(&mut self, now: Duration) -> Option<Read> {
        if self.reading.is_some() {
            return None;
        }
        let read = if now >= self.pass_at {
            // A pass reads the status too, so it answers a change that waited.
            self.is_asked = false;
            Read::Pass
        } else if self.has_tick {
            Read::Tailnet
        } else {
            return None;
        };
        self.has_tick = false;
        self.reading = Some(read);
        Some(read)
    }

    /// The read that was under way gave its result at `now`.
    pub(crate) fn done(&mut self, now: Duration) {
        if self.reading.take() == Some(Read::Pass) {
            let wait = if self.is_asked {
                Duration::ZERO
            } else {
                REFRESH_INTERVAL
            };
            self.pass_at = now + wait;
        }
    }

    /// When to look again if nothing happens before. None while a read is under way: its
    /// result is what comes next.
    pub(crate) fn wakes_at(&self) -> Option<Duration> {
        self.reading.is_none().then_some(self.pass_at)
    }
}

// What a group says when it lists nothing, in the words `rdx tui` says it in.
use rdx_words::{NONE_ANSWERING, NONE_ONLINE, NONE_ON_THIS_NETWORK};

/// Everything the reads gave, as the library and the search gave it.
pub(crate) struct Loaded {
    /// The library's rows, in the library's order.
    pub devices: Vec<rows::DeviceRow>,
    /// The hosts that announce themselves on this network, this computer's own left out.
    pub hosts: Vec<NearbyHost>,
    /// The approved pairings, which tell a paired host from one with a Pair button. None
    /// where the pass could not read them: nothing then says which host is a paired one.
    pub known: Option<Vec<Known>>,
    pub search: Search,
    /// What stands in the Tailscale group's place where no machine can be listed: why no
    /// Tailscale is asked, or what the one that was asked said of itself.
    pub tailscale: Option<String>,
    /// The approved pairings this pass read without the store and asked nothing of
    /// (`pairing::unchecked`), by handle, with where each was saved: a row of one of them
    /// joins by its pairing there.
    pub unchecked: Vec<([u8; 16], SocketAddr)>,
}

impl Default for Loaded {
    fn default() -> Self {
        Self {
            devices: Vec::new(),
            hosts: Vec::new(),
            known: None,
            search: Search::Incomplete,
            tailscale: None,
            unchecked: Vec::new(),
        }
    }
}

/// The list as a shell draws it.
#[derive(Default, PartialEq, Eq)]
pub(crate) struct Listed {
    pub rows: Vec<DeviceRow>,
    pub notices: Vec<GroupNotice>,
    /// What the shell tells the person of macOS's Local Network answer, where it is one to
    /// act on.
    pub alert: Option<LocalNetworkAlert>,
    /// Where each row with a Pair button announces itself, by the row's id.
    pairable: Vec<(String, Vec<SocketAddr>)>,
}

impl Listed {
    /// The rows whose name holds `filter`, whatever its case.
    pub(crate) fn rows_holding(&self, filter: &str) -> Vec<DeviceRow> {
        if filter.is_empty() {
            return self.rows.clone();
        }
        let filter = filter.to_lowercase();
        let holds = |row: &&DeviceRow| {
            row.name.to_lowercase().contains(&filter)
                || row
                    .addresses
                    .iter()
                    .any(|address| address.to_lowercase().contains(&filter))
        };
        self.rows.iter().filter(holds).cloned().collect()
    }

    /// Where the host of the row `row` announces itself, if that row can be paired with.
    pub(crate) fn routes_of(&self, row: &str) -> Option<Vec<SocketAddr>> {
        let mut pairable = self.pairable.iter();
        let found = pairable.find(|(id, _)| id == row)?;
        Some(found.1.clone())
    }

    /// How many rows each group has, which is all a log line says of a list.
    pub(crate) fn counts(&self) -> [usize; Group::COUNT] {
        DeviceGroup::ALL.map(|group| self.rows.iter().filter(|row| row.group == group).count())
    }
}

fn group_of(group: Group) -> DeviceGroup {
    match group {
        Group::Local => DeviceGroup::Local,
        Group::Tailscale => DeviceGroup::Tailscale,
        Group::NotResponding => DeviceGroup::NotResponding,
        Group::Offline => DeviceGroup::Offline,
    }
}

/// The facade's group as the library's.
pub(crate) fn library_group(group: DeviceGroup) -> Group {
    match group {
        DeviceGroup::Local => Group::Local,
        DeviceGroup::Tailscale => Group::Tailscale,
        DeviceGroup::NotResponding => Group::NotResponding,
        DeviceGroup::Offline => Group::Offline,
    }
}

/// The library's status kinds as the facade's. Every kind is named, so a new one does not
/// build until it is given its facade kind.
fn status_of(status: StatusKind) -> DeviceStatus {
    match status {
        StatusKind::Available => DeviceStatus::Available,
        StatusKind::InUse => DeviceStatus::InUse,
        StatusKind::NeedsPermission => DeviceStatus::NeedsPermission,
        StatusKind::Offline => DeviceStatus::Offline,
        StatusKind::NotResponding => DeviceStatus::NotResponding,
        StatusKind::NotAllowed => DeviceStatus::NotAuthorized,
        StatusKind::Unknown => DeviceStatus::Unknown,
    }
}

/// What a click on a row joins. A host that refused this device and a row that cannot be
/// reached now have nothing; a saved pairing is joined where its check just answered, by
/// that pairing alone, so that another host answering there later is not joined in its
/// place. A pairing a pass read without the store is joined by that pairing at the address
/// it was saved at ([`unchecked_target`]).
fn target_of(
    row: &rows::DeviceRow,
    group: Group,
    unchecked: &[([u8; 16], SocketAddr)],
) -> Option<Target> {
    if group == Group::Offline || row.status == StatusKind::NotAllowed {
        return None;
    }
    match (row.source, &row.lan) {
        (SourceKind::Tailscale, _) => {
            let device = row.join_target.clone()?;
            Some(Target::Tailscale { device })
        }
        (SourceKind::PairedLan, Some(LanCheck::Reachable { handle, route, .. })) => {
            Some(Target::lan_by_pairing(route.to_string(), handle))
        }
        (SourceKind::PairedLan, Some(LanCheck::Unavailable)) => unchecked_target(row, unchecked),
        (SourceKind::PairedLan, Some(LanCheck::Unreachable | LanCheck::Pending) | None) => None,
    }
}

/// What the row of a saved pairing that a pass read without the store joins: the pairing, at
/// the address it was saved at (`unchecked`, by handle). Nothing was asked of its host, so the
/// row says nothing of it, and the host decides the join as it decides any join by the
/// pairing. A pairing whose check was refused in a pass that had the store is none of these,
/// and its row joins nothing.
fn unchecked_target(row: &rows::DeviceRow, unchecked: &[([u8; 16], SocketAddr)]) -> Option<Target> {
    // The library lists a saved pairing as `lan:<handle>`, as `rdx` does.
    let is_row =
        |handle: &[u8; 16]| row.id == format!("lan:{}", crate::connect::pairing_text(handle));
    let (handle, route) = unchecked.iter().find(|(handle, _)| is_row(handle))?;
    Some(Target::lan_by_pairing(route.to_string(), handle))
}

/// The one thing in `found`, when everything in it is the same thing. Two different
/// answers mean that it cannot be told, and a wrong name is worse than none.
fn only<T: PartialEq>(mut found: impl Iterator<Item = T>) -> Option<T> {
    let first = found.next()?;
    found.all(|other| other == first).then_some(first)
}

/// The name a host announces on this network for the saved pairing of `row`, by the rule
/// `rdx tui` names a pairing by (`tui/names.rs`, `announced`): this pass's authenticated
/// check of the pairing answered at an address and port, no other pairing's did there, and
/// everything announced at that address and port gives one name. An announcement is
/// anybody's, so it never names a pairing that did not answer, and never by the address
/// alone.
fn announced_name(
    devices: &[rows::DeviceRow],
    row: &rows::DeviceRow,
    hosts: &[NearbyHost],
) -> Option<String> {
    let answered_at = |device: &rows::DeviceRow| match &device.lan {
        Some(LanCheck::Reachable { route, .. }) => Some(*route),
        Some(LanCheck::Unreachable | LanCheck::Pending | LanCheck::Unavailable) | None => None,
    };
    let route = answered_at(row)?;
    let answered_there = devices
        .iter()
        .filter_map(|device| (answered_at(device) == Some(route)).then_some(&device.id));
    only(answered_there)?;
    let announced_there = hosts.iter().filter(|host| host.routes.contains(&route));
    let name = only(announced_there.map(|host| safe_text(&host.name)))?;
    Some(name).filter(|name| !name.trim().is_empty())
}

/// The name a row shows. A saved pairing has no name of its own, and the library lists it
/// by its address, which a list never shows: it is named as its host announces itself
/// ([`announced_name`]), and by the library's word for its kind where nothing says that.
fn name_of(devices: &[rows::DeviceRow], row: &rows::DeviceRow, hosts: &[NearbyHost]) -> String {
    if row.source == SourceKind::Tailscale {
        return row.name.clone();
    }
    let announced = announced_name(devices, row, hosts);
    announced.unwrap_or_else(|| row.source.label().to_owned())
}

fn device_row(loaded: &Loaded, row: &rows::DeviceRow, group: Group) -> DeviceRow {
    let (devices, hosts) = (loaded.devices.as_slice(), loaded.hosts.as_slice());
    let status = status_of(row.status);
    let is_refused = status == DeviceStatus::NotAuthorized;
    let on_tailscale = rows::twin(devices, row).filter(|twin| twin.source == SourceKind::Tailscale);
    let note = match on_tailscale {
        Some(twin) => Some(rdx_words::also_tailscale(&twin.name)),
        None => row.seen_line().map(str::to_owned),
    };
    DeviceRow {
        id: row.id.clone(),
        group: group_of(group),
        name: name_of(devices, row, hosts),
        glyph: DeviceGlyph::Unknown,
        status,
        status_label: row.status_label.to_owned(),
        route: row.route_line.clone(),
        note,
        addresses: row.addresses.clone(),
        target: target_of(row, group, &loaded.unchecked),
        can_pair: false,
        refusal: is_refused.then(|| rdx_words::NOT_ALLOWED.to_owned()),
    }
}

/// A host seen on this network that this computer has no pairing with. Nothing was asked
/// of it, so its row says only what joining it takes.
fn nearby_row(host: &NearbyHost) -> DeviceRow {
    let name = safe_text(&host.name);
    let name = Some(name).filter(|name| !name.trim().is_empty());
    let addresses = host.routes.iter().map(|route| route.ip().to_string());
    DeviceRow {
        id: format!("nearby:{}", host.id),
        group: DeviceGroup::Local,
        name: name.unwrap_or_else(|| rdx_words::UNKNOWN.full.to_owned()),
        glyph: DeviceGlyph::Unknown,
        status: DeviceStatus::Unknown,
        status_label: NearbyTrust::Unverified.listed().to_owned(),
        route: None,
        note: None,
        addresses: addresses.collect(),
        target: None,
        can_pair: true,
        refusal: None,
    }
}

/// The one place a library row becomes a facade row: the library's groups in its order,
/// each row with the library's label, and the lines that stand in a group's place.
///
/// A host that announces itself gets a row with a Pair button only where the pairings were
/// read and none of them is its: while they cannot be read, nothing says which host is a
/// paired one, and a paired host is never offered a new pairing from a list. The viewer's
/// owner asks nothing of any host then, for the same reason.
pub(crate) fn listed(loaded: &Loaded) -> Listed {
    let is_paired = |known: &[Known], host: &NearbyHost| {
        let mut known = known.iter();
        known.any(|pairing| pairing.is_host_at(&host.routes, host.key_hint.as_deref()))
    };
    let unpaired: Vec<&NearbyHost> = match &loaded.known {
        Some(known) => {
            let hosts = loaded.hosts.iter();
            hosts.filter(|host| !is_paired(known, host)).collect()
        }
        None => Vec::new(),
    };
    let silent: [(); 0] = [];
    let sections = rows::sections(&loaded.devices, &unpaired, &silent);
    let mut listed = Listed::default();
    for (group, entries) in Group::ALL.into_iter().zip(sections) {
        for entry in entries {
            match entry {
                ListedEntry::Device(row) => {
                    let row = device_row(loaded, row, group);
                    listed.rows.push(row);
                }
                ListedEntry::Nearby(host) => {
                    let row = nearby_row(host);
                    listed.pairable.push((row.id.clone(), host.routes.clone()));
                    listed.rows.push(row);
                }
                ListedEntry::Silent(_) => {}
            }
        }
    }
    listed.notices = notices(loaded, listed.counts());
    listed.alert = alert(loaded.search);
    listed
}

/// The alert for a search macOS does not let through: denied, or not answered.
fn alert(search: Search) -> Option<LocalNetworkAlert> {
    let (access, message) = match search {
        Search::Denied => (LocalNetworkAccess::Denied, rdx_words::LOCAL_NETWORK_DENIED),
        Search::Unanswered => (
            LocalNetworkAccess::Unanswered,
            rdx_words::LOCAL_NETWORK_UNANSWERED,
        ),
        Search::Whole | Search::Incomplete => return None,
    };
    Some(LocalNetworkAlert {
        access,
        title: rdx_words::LOCAL_NETWORK_ALERT_TITLE.to_owned(),
        message: message.to_owned(),
        action_title: rdx_words::OPEN_LOCAL_NETWORK_SETTINGS.to_owned(),
        settings_url: rdx_words::LOCAL_NETWORK_SETTINGS_URL.to_owned(),
    })
}

/// The lines in a group's place: Local Network access denied, why no Tailscale machine is
/// listed, and that a group is empty. An empty Offline or Not responding group says nothing,
/// and neither a search that did not come to an end nor a pass that could not read the
/// pairings says that this network has no host. A Tailscale group emptied by hosts that did
/// not answer says that none answers, since those machines are online.
fn notices(
    loaded: &Loaded,
    [local, tailscale, not_responding, _]: [usize; Group::COUNT],
) -> Vec<GroupNotice> {
    let on_this_network = match loaded.search {
        Search::Denied => Some(rdx_words::LOCAL_NETWORK_DENIED),
        Search::Unanswered => Some(rdx_words::LOCAL_NETWORK_UNANSWERED),
        // Hosts that were found and not listed, for want of the pairings, are not none.
        Search::Whole if local == 0 && loaded.known.is_some() => Some(NONE_ON_THIS_NETWORK),
        Search::Whole | Search::Incomplete => None,
    };
    let on_tailscale = match &loaded.tailscale {
        Some(sentence) => Some(sentence.as_str()),
        None if tailscale == 0 && not_responding == 0 => Some(NONE_ONLINE),
        None if tailscale == 0 => Some(NONE_ANSWERING),
        None => None,
    };
    let notice = |group, sentence: Option<&str>| {
        sentence.map(|sentence| GroupNotice {
            group,
            sentence: sentence.to_owned(),
        })
    };
    let local = notice(DeviceGroup::Local, on_this_network);
    let tailscale = notice(DeviceGroup::Tailscale, on_tailscale);
    local.into_iter().chain(tailscale).collect()
}

/// What a shell's call leaves for the directory's thread.
pub(crate) enum Ask {
    Refresh,
    /// A pairing sheet opened.
    Began(Arc<Entry>),
    /// The field of the entry changed.
    Typed(u64),
    /// A complete code, for the host of the entry.
    Submit(u64, PairingCode),
    Cancelled(u64),
    /// The host of a row let this device in.
    LetIn(String),
    /// A group was hidden (true) or shown: saved beside the viewer's settings.
    Hide(Group, bool),
    FilterMode(TailscaleFilterMode),
    ToggleTracked {
        row_id: String,
        name: String,
    },
    /// A join the shell started began (true), or ended: while any is pending, no pass has the
    /// pairing store.
    Hold(bool),
    Close,
}

/// A running directory, as the facade holds it: the list as it was last loaded, and the
/// way to its thread. The lock is held to copy rows out or to put a list in, and never over
/// a read, a wait or a call into the shell.
pub(crate) struct Directory {
    listed: Mutex<Listed>,
    /// The groups left out of the rows and notices a shell is given.
    hidden: Mutex<Hidden>,
    tracked: Mutex<Tracked>,
    filter_mode: Mutex<TailscaleFilterMode>,
    /// Whether a pass has read the list, or the latest could not.
    read: Mutex<ListRead>,
    asks: mpsc::UnboundedSender<Ask>,
    entries: AtomicU64,
}

impl Directory {
    /// The system's own surroundings.
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    pub(crate) fn system() -> Result<Arc<dyn Sources>, DirectoryError> {
        Ok(worker::system())
    }

    /// The home window is a desktop's (macOS, Windows, Linux): elsewhere there is no list.
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    pub(crate) fn system() -> Result<Arc<dyn Sources>, DirectoryError> {
        Err(DirectoryError::Unavailable)
    }

    /// The home window is a desktop's: elsewhere there is no list, whatever is handed in.
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    pub(crate) fn start(
        services: Arc<dyn PlatformServices>,
        events: Arc<dyn DirectoryEvents>,
        sources: Arc<dyn Sources>,
        holding: Holding,
    ) -> Result<Arc<Self>, DirectoryError> {
        let _ = (services, events, sources, holding);
        Err(DirectoryError::Unavailable)
    }

    /// Starts listing over the surroundings `sources`, holding the pairing store's outbound
    /// role as `holding` says.
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    pub(crate) fn start(
        services: Arc<dyn PlatformServices>,
        events: Arc<dyn DirectoryEvents>,
        sources: Arc<dyn Sources>,
        holding: Holding,
    ) -> Result<Arc<Self>, DirectoryError> {
        let (asks, asked) = mpsc::unbounded_channel();
        let directory = Arc::new(Self {
            listed: Mutex::new(Listed::default()),
            hidden: Mutex::new(Hidden::NONE),
            tracked: Mutex::new(Tracked::default()),
            filter_mode: Mutex::new(TailscaleFilterMode::All),
            read: Mutex::new(ListRead::Waiting),
            asks,
            entries: AtomicU64::new(0),
        });
        worker::spawn(directory.clone(), asked, services, events, sources, holding)?;
        Ok(directory)
    }

    fn listed(&self) -> MutexGuard<'_, Listed> {
        self.listed.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn read(&self) -> MutexGuard<'_, ListRead> {
        self.read.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn list_read(&self) -> ListRead {
        *self.read()
    }

    /// A pass read the list. Says whether none had before.
    fn answer(&self) -> bool {
        std::mem::replace(&mut *self.read(), ListRead::Read) != ListRead::Read
    }

    /// A pass could not read the list. Says whether that turned it to failed: a list a pass
    /// has read stays read, and one that already failed is not told twice.
    fn fail(&self) -> bool {
        let mut read = self.read();
        let is_turned = *read == ListRead::Waiting;
        if is_turned {
            *read = ListRead::Failed;
        }
        is_turned
    }

    /// The list is asked for again: a failure before this is no longer the latest word.
    pub(crate) fn ask_again(&self) {
        let mut read = self.read();
        if *read == ListRead::Failed {
            *read = ListRead::Waiting;
        }
    }

    fn hidden(&self) -> Hidden {
        *self.hidden.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Holds `hidden` from now on. Says whether it differs from what was held.
    pub(crate) fn hold_hidden(&self, hidden: Hidden) -> bool {
        let mut held = self.hidden.lock().unwrap_or_else(PoisonError::into_inner);
        let is_changed = *held != hidden;
        *held = hidden;
        is_changed
    }

    pub(crate) fn tracked(&self) -> Tracked {
        self.tracked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn hold_tracked(&self, tracked: Tracked) -> bool {
        let mut held = self.tracked.lock().unwrap_or_else(PoisonError::into_inner);
        let is_changed = *held != tracked;
        *held = tracked;
        is_changed
    }

    pub(crate) fn is_tracked(&self, row_id: &str) -> bool {
        let Some(node) = discovery::tailscale_node(row_id) else {
            return false;
        };
        self.tracked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(node)
    }

    pub(crate) fn tracked_count(&self) -> u32 {
        u32::try_from(
            self.tracked
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .len(),
        )
        .unwrap_or(u32::MAX)
    }

    pub(crate) fn filter_mode(&self) -> TailscaleFilterMode {
        *self
            .filter_mode
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn hold_filter_mode(&self, mode: TailscaleFilterMode) -> bool {
        let mut held = self
            .filter_mode
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let is_changed = *held != mode;
        *held = mode;
        is_changed
    }

    pub(crate) fn set_filter_mode(&self, mode: TailscaleFilterMode) {
        self.hold_filter_mode(mode);
        self.ask(Ask::FilterMode(mode));
    }

    pub(crate) fn toggle_tracked(&self, row_id: String, name: String) {
        self.ask(Ask::ToggleTracked { row_id, name });
    }

    fn is_shown(hidden: Hidden, group: DeviceGroup) -> bool {
        !hidden.is_hidden(library_group(group))
    }

    fn matches_filter_mode(mode: TailscaleFilterMode, tracked: &Tracked, row: &DeviceRow) -> bool {
        if row.group == DeviceGroup::Local {
            return true;
        }
        match mode {
            TailscaleFilterMode::All => true,
            TailscaleFilterMode::Tracked => {
                discovery::tailscale_node(&row.id).is_some_and(|node| tracked.contains(node))
            }
            TailscaleFilterMode::RdxHosts => {
                row.group == DeviceGroup::Tailscale
                    || row.note.as_deref() == Some(discovery::WAS_RDX_HOST)
            }
        }
    }

    pub(crate) fn rows(&self, filter: &str) -> Vec<DeviceRow> {
        let hidden = self.hidden();
        let mode = self.filter_mode();
        let tracked = self.tracked();
        let mut rows = self.listed().rows_holding(filter);
        rows.retain(|row| {
            Self::is_shown(hidden, row.group) && Self::matches_filter_mode(mode, &tracked, row)
        });
        rows
    }

    pub(crate) fn notices(&self) -> Vec<GroupNotice> {
        let hidden = self.hidden();
        let mut notices = self.listed().notices.clone();
        notices.retain(|notice| Self::is_shown(hidden, notice.group));
        notices
    }

    pub(crate) fn hidden_groups(&self) -> Vec<HiddenGroup> {
        let hidden = self.hidden();
        let counts = self.listed().counts();
        let groups = DeviceGroup::ALL.into_iter().zip(counts);
        let hidden_groups = groups.filter(|(group, _)| !Self::is_shown(hidden, *group));
        hidden_groups
            .map(|(group, count)| HiddenGroup {
                group,
                count: u32::try_from(count).unwrap_or(u32::MAX),
                sentence: rdx_words::hidden_devices(count),
            })
            .collect()
    }

    /// Hides or shows `group` at once, and leaves the save to the directory's thread, which
    /// then tells the shell.
    pub(crate) fn set_hidden(&self, group: DeviceGroup, hidden: bool) {
        let group = library_group(group);
        self.hold_hidden(self.hidden().with(group, hidden));
        self.ask(Ask::Hide(group, hidden));
    }

    pub(crate) fn local_network_alert(&self) -> Option<LocalNetworkAlert> {
        self.listed().alert.clone()
    }

    /// Puts a freshly read list in. Says whether it differs from the one before.
    fn put(&self, listed: Listed) -> bool {
        let mut held = self.listed();
        let is_changed = *held != listed;
        *held = listed;
        is_changed
    }

    /// Leaves `ask` for the directory's thread. A directory that closed takes nothing.
    pub(crate) fn ask(&self, ask: Ask) {
        let _ = self.asks.send(ask);
    }

    /// A code entry for the host of the row `row`, where that row has a Pair button.
    pub(crate) fn entry_for(&self, row: &str) -> Result<Arc<Entry>, DirectoryError> {
        let routes = self.listed().routes_of(row);
        let routes = routes.ok_or(DirectoryError::UnknownRow)?;
        let id = self.entries.fetch_add(1, Ordering::Relaxed);
        let entry = Arc::new(Entry::new(id, routes));
        // A directory whose thread has ended takes nothing, and tells nobody anything: the
        // caller is told here. One that is ending takes the entry and tells it cancelled.
        let began = self.asks.send(Ask::Began(entry.clone()));
        began.map_err(|_| DirectoryError::Unavailable)?;
        Ok(entry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    /// A route on a home network, as the library lists a saved pairing at only such a one:
    /// put together here so that no such address stands in the source.
    fn home(last: u8, port: u16) -> SocketAddr {
        SocketAddr::from((std::net::Ipv4Addr::new(10, 0, 0, last), port))
    }

    /// The list of one saved pairing last joined at `route`, whose host answered this
    /// pass's check as the pairing or did not, beside the hosts that announce themselves.
    /// The saved pairing becomes a row by the library's own calls, as in a pass.
    fn listed_with(route: SocketAddr, has_answered: bool, hosts: Vec<NearbyHost>) -> Listed {
        use rdx_devices::discovery::{
            merge_owner_devices, DeviceListReport, SavedDeviceState, SavedLan, SavedLanDevice,
        };
        let state = if has_answered {
            SavedDeviceState::Authenticated {
                instance: "a".repeat(64).parse().unwrap(),
                snapshot: rdx_session::HostStatus {
                    availability: Default::default(),
                    listener: "listening".into(),
                    screen_capture: "verified".into(),
                    accessibility: "verified".into(),
                    desktop: "preflight_verified".into(),
                    occupancy: "vacant".into(),
                },
            }
        } else {
            SavedDeviceState::Unreachable {}
        };
        let device = SavedLanDevice {
            handle: [7; 16],
            route: Ok(route),
            state,
        };
        let mut report = DeviceListReport {
            schema_version: 2,
            devices: Vec::new(),
            warnings: Vec::new(),
        };
        let saved = SavedLan {
            devices: vec![device],
            partial: false,
        };
        merge_owner_devices(&mut report, Ok(saved));
        let known = Known {
            route,
            key_digest: "a digest".to_owned(),
        };
        let devices = report.devices.iter().map(rows::DeviceRow::from_device);
        listed(&Loaded {
            devices: devices.collect(),
            hosts,
            known: Some(vec![known]),
            search: Search::Whole,
            tailscale: None,
            unchecked: Vec::new(),
        })
    }

    fn announcing(id: u64, name: &str, route: SocketAddr) -> NearbyHost {
        NearbyHost {
            id,
            name: name.to_owned(),
            routes: vec![route],
            key_hint: None,
        }
    }

    /// The row of the saved pairing: the one without a Pair button.
    fn paired(listed: &Listed) -> &DeviceRow {
        let mut rows = listed.rows.iter().filter(|row| !row.can_pair);
        let row = rows.next().expect("the row of the saved pairing");
        assert!(rows.next().is_none(), "a second row for the saved pairing");
        row
    }

    /// A saved pairing whose host answered this pass's check is joined at the address that
    /// answered, and its host has that one row and no Pair button. The row takes a name only
    /// from what is announced at that very address and port: a neighbour that announces
    /// itself at another port of the address names nothing, and two different names for
    /// the address name nothing either. The row is then "Paired LAN".
    #[test]
    fn a_paired_row_is_joined_where_its_check_answered_and_named_only_from_there() {
        let route = home(7, rdx_protocol::PUBLIC_PORT);
        let list = listed_with(route, true, vec![announcing(1, "walnut-desk", route)]);
        assert_eq!(list.rows.len(), 1, "the paired host got a row of its own");
        let row = paired(&list);
        assert_eq!(
            (row.name.as_str(), row.group),
            ("walnut-desk", DeviceGroup::Local)
        );
        // By the pairing that answered there, and no other.
        let joins = Target::Lan {
            address: route.to_string(),
            pairing: Some("07".repeat(16)),
        };
        assert_eq!(row.target, Some(joins));

        let beside = home(7, rdx_protocol::PUBLIC_PORT + 1);
        let list = listed_with(route, true, vec![announcing(1, "a-neighbour", beside)]);
        assert_eq!(paired(&list).name, "Paired LAN");

        let two = vec![
            announcing(1, "walnut-desk", route),
            announcing(2, "a-neighbour", route),
        ];
        assert_eq!(paired(&listed_with(route, true, two)).name, "Paired LAN");
    }

    /// A saved pairing whose host did not answer this pass's check takes no name from
    /// whoever announces itself where the pairing was last joined: that address may be
    /// another computer's by now. Its row cannot be joined, and the host that announces
    /// itself there is offered no new pairing.
    #[test]
    fn a_pairing_that_did_not_answer_is_not_named_by_who_stands_at_its_address() {
        let route = home(7, rdx_protocol::PUBLIC_PORT);
        let list = listed_with(route, false, vec![announcing(1, "a-newcomer", route)]);
        assert_eq!(list.rows.len(), 1, "the newcomer got a row");
        let row = paired(&list);
        assert_eq!(
            (row.name.as_str(), row.group, &row.target),
            ("Paired LAN", DeviceGroup::Offline, &None)
        );
    }

    /// A pass that could not have the store lists the saved pairings from a read that took
    /// no lock, and asked nothing of their hosts. An approved pairing is listed with this
    /// network's devices as not checked, in the library's words, and is joined by its pairing
    /// at the address it was saved at; one that was never finished is offline and joins
    /// nothing; this computer's own host is not listed. A host announced where an approved
    /// pairing was saved is the pairing's, so it is offered no pairing.
    #[test]
    fn a_pairing_read_without_the_store_is_listed_unchecked_and_joined_by_its_pairing() {
        use rdx_devices::discovery::{merge_owner_devices, DeviceListReport};
        use rdx_session::lan::SavedHostEntry;
        let port = rdx_protocol::PUBLIC_PORT;
        let (saved_at, pending_at, own_at) = (home(7, port), home(8, port), home(9, port));
        let entry = |byte: u8, route, is_approved, has_own_key| SavedHostEntry {
            handle: [byte; 16],
            route,
            is_approved,
            has_own_key,
            key_digest: format!("digest {byte}"),
        };
        let hosts = vec![
            entry(9, own_at, true, true),
            entry(8, pending_at, false, false),
            entry(7, saved_at, true, false),
        ];
        let unchecked = crate::pairing::unchecked(hosts, &[]);
        let mut report = DeviceListReport {
            schema_version: 2,
            devices: Vec::new(),
            warnings: Vec::new(),
        };
        merge_owner_devices(&mut report, Ok(unchecked.saved));
        let devices = report.devices.iter().map(rows::DeviceRow::from_device);
        let list = listed(&Loaded {
            devices: devices.collect(),
            hosts: vec![announcing(1, "walnut-desk", saved_at)],
            known: Some(unchecked.known),
            search: Search::Whole,
            tailscale: None,
            unchecked: unchecked.joins,
        });
        let [approved, pending] = list.rows.as_slice() else {
            panic!("{} rows", list.rows.len());
        };
        let joins = Target::Lan {
            address: saved_at.to_string(),
            pairing: Some("07".repeat(16)),
        };
        assert_eq!(
            (
                approved.group,
                approved.status,
                approved.status_label.as_str()
            ),
            (
                DeviceGroup::Local,
                DeviceStatus::Unknown,
                rdx_words::UNKNOWN.full
            )
        );
        assert_eq!(approved.target, Some(joins));
        assert_eq!(
            (pending.group, &pending.target),
            (DeviceGroup::Offline, &None)
        );
        assert!(!approved.can_pair && !pending.can_pair);
    }

    /// The update rule of the home window, in order: the first pass at once, one read at a
    /// time, a change of the local Tailscale read at once (and after a pass that was under
    /// way when it came), a pass fifteen seconds after the last pass's result whatever was
    /// read between, and a person's refresh at once, also one asked for during a pass.
    #[test]
    fn a_change_is_read_at_once_and_a_pass_follows_fifteen_seconds_after_the_last() {
        let mut pace = Pace::new(at(100_000));
        assert_eq!(pace.next(at(100_000)), Some(Read::Pass), "the first pass");
        assert_eq!(pace.wakes_at(), None);
        pace.tick();
        assert_eq!(pace.next(at(101_000)), None, "one read at a time");
        pace.done(at(103_000));
        // The pass read the status before the change came.
        assert_eq!(pace.next(at(103_000)), Some(Read::Tailnet));
        pace.done(at(104_000));
        // Fifteen seconds from the pass's result, which the read between did not move.
        assert_eq!(pace.wakes_at(), Some(at(118_000)));
        assert_eq!(pace.next(at(117_999)), None);

        pace.tick();
        assert_eq!(pace.next(at(117_999)), Some(Read::Tailnet), "at once");
        pace.done(at(118_500));
        // A change that waits when a pass is due is answered by that pass.
        pace.tick();
        assert_eq!(pace.next(at(118_500)), Some(Read::Pass), "the floor");
        pace.done(at(120_000));
        assert_eq!(pace.next(at(120_000)), None, "the pass read that change");
        assert_eq!(pace.wakes_at(), Some(at(135_000)));

        // A person asks: a pass now, and again where one was already reading.
        pace.asked(at(121_000));
        assert_eq!(pace.next(at(121_000)), Some(Read::Pass));
        pace.asked(at(122_000));
        pace.done(at(123_000));
        assert_eq!(
            pace.next(at(123_000)),
            Some(Read::Pass),
            "asked during a pass"
        );
        pace.done(at(124_000));
        assert_eq!(pace.next(at(138_999)), None);
        assert_eq!(pace.next(at(139_000)), Some(Read::Pass));
    }

    #[test]
    fn rows_holding_matches_names_and_addresses() {
        let mut list = Listed::default();
        list.rows.push(DeviceRow {
            id: "tailscale:node-1".to_owned(),
            group: DeviceGroup::Tailscale,
            name: "studio".to_owned(),
            glyph: DeviceGlyph::Mac,
            status: DeviceStatus::Available,
            status_label: "Available".to_owned(),
            route: None,
            note: None,
            addresses: vec!["192.0.2.42".to_owned(), "studio.example.com".to_owned()],
            target: None,
            can_pair: false,
            refusal: None,
        });
        assert_eq!(list.rows_holding("").len(), 1);
        assert_eq!(list.rows_holding("STUDIO").len(), 1);
        assert_eq!(list.rows_holding("192.0.2.42").len(), 1);
        assert_eq!(list.rows_holding("EXAMPLE.COM").len(), 1);
        assert!(list.rows_holding("198.51.100.9").is_empty());
    }
}
