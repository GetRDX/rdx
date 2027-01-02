//! The home window's list of devices.
//!
//! The directory shows what `rdx-devices` loads and groups, which is what `rdx tui` shows:
//! the saved pairings as their hosts answer them, the hosts that announce themselves on
//! this network, and the owner's Tailscale machines with what each one's host answered a
//! status check. It asks Tailscale only through the one lookup
//! (`rdx_session::find_local_tailscale`), and it lets nobody in anywhere: a host judges who
//! asks. Pairing with a nearby host from the list is [`PairingEntry`](super::PairingEntry).
//!
//! The list is a desktop's (macOS, Windows and Linux): elsewhere [`DeviceDirectory::start`]
//! answers [`DirectoryError::Unavailable`].
//!
//! A row names a device and may hold its addresses, for the row's detail. Nothing of a row,
//! of the filter or of a pairing code reaches a log, the journal or diagnostics: those name
//! groups, status kinds and route classes only, and the types here print no more than that.

use super::pairing::PairingState;
use super::services::PlatformServices;
use super::session::Target;
use crate::directory::{Ask, Directory, Holding};
use std::fmt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;

/// The groups of the list, in the order they are shown.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceGroup {
    Local,
    Tailscale,
    /// Tailscale machines whose RDX host did not answer its status check.
    NotResponding,
    Offline,
}

impl DeviceGroup {
    /// Every group, in the order they are shown.
    pub const ALL: [DeviceGroup; 4] = [
        DeviceGroup::Local,
        DeviceGroup::Tailscale,
        DeviceGroup::NotResponding,
        DeviceGroup::Offline,
    ];
}

#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TailscaleFilterMode {
    #[default]
    All,
    Tracked,
    RdxHosts,
}

impl TailscaleFilterMode {
    pub const ALL: [TailscaleFilterMode; 3] = [
        TailscaleFilterMode::All,
        TailscaleFilterMode::Tracked,
        TailscaleFilterMode::RdxHosts,
    ];
}

/// A group the person hid: its rows are left out of [`DeviceDirectory::rows`] and its notice
/// out of [`DeviceDirectory::notices`], and the shell shows `sentence` in its place.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HiddenGroup {
    pub group: DeviceGroup,
    /// How many rows the group holds as the list was last loaded, whatever the filter.
    pub count: u32,
    /// "3 devices hidden".
    pub sentence: String,
}

/// What a row says of its device. The label beside it comes with the row
/// ([`DeviceRow::status_label`]); a shell words none itself.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceStatus {
    Available,
    InUse,
    NeedsPermission,
    NotResponding,
    /// The host answered that it does not let this device in. Such a row has no target.
    NotAuthorized,
    Offline,
    Unknown,
}

/// Which glyph a row shows for its device.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceGlyph {
    Mac,
    Windows,
    Linux,
    Unknown,
}

/// One row of the list, ready to draw.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Clone, PartialEq, Eq)]
pub struct DeviceRow {
    /// Names the row to this directory, for [`PairingEntry::begin`]. It means nothing else
    /// and is not kept between two directories.
    pub id: String,
    pub group: DeviceGroup,
    pub name: String,
    pub glyph: DeviceGlyph,
    pub status: DeviceStatus,
    pub status_label: String,
    /// For a Tailscale device, how this computer reaches it.
    pub route: Option<String>,
    /// "Also on Tailscale as <name>", or "Was an RDX host".
    pub note: Option<String>,
    /// For the row's detail only, never for the list.
    pub addresses: Vec<String>,
    /// What a click or Return joins. None for a row that cannot be joined now. A saved
    /// pairing's row names the pairing its check answered as ([`Target::Lan`]'s `pairing`).
    pub target: Option<Target>,
    /// A nearby host this computer has no pairing with: the row has a Pair button.
    pub can_pair: bool,
    /// What selecting the row says in place of Connect, for a host that refused this device.
    pub refusal: Option<String>,
}

/// The group and the status, never the name or an address.
impl fmt::Debug for DeviceRow {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "DeviceRow({:?}, {:?})", self.group, self.status)
    }
}

/// A line in a group's place: that the group is empty, that no Tailscale program is asked,
/// or that the platform denied looking for computers on this network. An empty Offline
/// group has none.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupNotice {
    pub group: DeviceGroup,
    pub sentence: String,
}

/// What macOS answered this app's use of the local network, where the person has something
/// to do about it.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalNetworkAccess {
    /// macOS denies it (System Settings > Privacy & Security > Local Network is off).
    Denied,
    /// macOS has not been answered: its question may still be up, or went unanswered.
    Unanswered,
}

/// The alert a shell shows once as macOS's answer comes to `access`, with its one action:
/// opening `settings_url`, which shows System Settings at the Local Network list and changes
/// nothing there.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalNetworkAlert {
    pub access: LocalNetworkAccess,
    pub title: String,
    pub message: String,
    pub action_title: String,
    pub settings_url: String,
}

/// Whether a pass has read the list, as [`DeviceDirectory::list_read`] says.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListRead {
    /// No pass has read the list, and none has failed since the list was last asked for.
    Waiting,
    /// A pass has read the list. It stays so: a later pass that fails leaves the rows and
    /// this as they are.
    Read,
    /// No pass has read the list, and the latest one could not. The directory still reads
    /// again by itself, fifteen seconds after that pass ended, and at once when asked.
    Failed,
}

/// Where the directory reports. Called on the core's threads; an implementation hands off
/// and returns.
#[cfg_attr(feature = "bindings", uniffi::export(foreign))]
pub trait DirectoryEvents: Send + Sync {
    /// The rows, the notices, or what [`DeviceDirectory::list_read`] says changed: ask
    /// again.
    fn on_rows(&self);
    fn on_pairing(&self, state: PairingState);
}

/// Why there is no directory, or no pairing entry.
#[cfg_attr(feature = "bindings", derive(uniffi::Error))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DirectoryError {
    /// There is no list to ask: this platform has none, its thread could not be made, or
    /// the directory has closed.
    Unavailable,
    /// The row is not one this directory lists, or it cannot be paired with.
    UnknownRow,
}

/// A binding gives an error to the other language with its text.
impl fmt::Display for DirectoryError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::Unavailable => "the device list is not running",
            Self::UnknownRow => "the row is not listed, or cannot be paired with",
        })
    }
}

/// The devices this computer can join, kept current until [`Self::close`]: read at once,
/// again when the local Tailscale says something changed, and every fifteen seconds. Every
/// method may be called from any thread and returns at once.
///
/// While it reads the saved pairings it holds the pairing store's outbound role, and lets
/// go five seconds after its last check or pairing, so that `rdx tui` can forget a pairing
/// while the home window is open. One started by [`Self::start_borrowing`] only borrows the
/// role, and lets go as each check ends.
#[cfg_attr(feature = "bindings", derive(uniffi::Object))]
pub struct DeviceDirectory {
    directory: Arc<Directory>,
}

#[cfg_attr(feature = "bindings", uniffi::export)]
impl DeviceDirectory {
    /// Starts listing and returns at once; `events` is told when there are rows. `services`
    /// is asked for the pairing store's root, the settings root, the log sink and this
    /// computer's interfaces, each on a thread of the core.
    #[cfg_attr(feature = "bindings", uniffi::constructor)]
    pub fn start(
        services: Arc<dyn PlatformServices>,
        events: Arc<dyn DirectoryEvents>,
    ) -> Result<Arc<DeviceDirectory>, DirectoryError> {
        Self::started(services, events, Directory::system()?, Holding::Shared)
    }

    /// The rows as they were last loaded, narrowed to those whose name holds `filter`
    /// whatever its case. An empty filter narrows nothing.
    pub fn rows(&self, filter: String) -> Vec<DeviceRow> {
        guarded(Vec::new(), || self.directory.rows(&filter))
    }

    /// Whether a pass has read the list yet, or the latest one could not. A shell asks for
    /// it when it asks for the rows: until it says [`ListRead::Read`], an empty list is not
    /// a list with no devices.
    pub fn list_read(&self) -> ListRead {
        guarded(ListRead::Waiting, || self.directory.list_read())
    }

    /// The lines that stand in a group's place. A hidden group has none.
    pub fn notices(&self) -> Vec<GroupNotice> {
        guarded(Vec::new(), || self.directory.notices())
    }

    /// The groups the person hid, in the list's order, with how many rows each holds. It
    /// changes with the rows: a shell asks for it when it asks for them.
    pub fn hidden_groups(&self) -> Vec<HiddenGroup> {
        guarded(Vec::new(), || self.directory.hidden_groups())
    }

    /// Hides `group` or shows it again. The list changes at once ([`DirectoryEvents::on_rows`]
    /// follows), and the choice is saved beside the viewer's settings (`device-groups.json`,
    /// which `rdx devices groups` and `rdx tui` read too) on the directory's thread. Hiding
    /// only takes rows out of view: nothing is forgotten or asked by it.
    pub fn set_group_hidden(&self, group: DeviceGroup, hidden: bool) {
        self.directory.set_hidden(group, hidden);
    }

    pub fn filter_mode(&self) -> TailscaleFilterMode {
        guarded(TailscaleFilterMode::All, || self.directory.filter_mode())
    }

    pub fn set_filter_mode(&self, mode: TailscaleFilterMode) {
        self.directory.set_filter_mode(mode);
    }

    pub fn is_tracked(&self, row_id: String) -> bool {
        guarded(false, || self.directory.is_tracked(&row_id))
    }

    pub fn tracked_count(&self) -> u32 {
        guarded(0, || self.directory.tracked_count())
    }

    pub fn toggle_tracked(&self, row_id: String, name: String) {
        self.directory.toggle_tracked(row_id, name);
    }

    /// The alert to show while macOS denies this app the local network or has not been
    /// answered, as the list was last loaded; None otherwise. It changes with the rows, so
    /// a shell asks for it when it asks for them again, and shows it as it begins or changes.
    pub fn local_network_alert(&self) -> Option<LocalNetworkAlert> {
        guarded(None, || self.directory.local_network_alert())
    }

    /// Reads the list again now, without waiting for the next pass, and asks every host,
    /// also one that refused this device a short while ago. A list no pass has read says
    /// [`ListRead::Waiting`] again from here, not [`ListRead::Failed`]. A read already under
    /// way may still fail and turn it [`ListRead::Failed`] again for a moment: one read runs
    /// at a time, and the pass asked for runs as soon as that read ends.
    pub fn refresh(&self) {
        self.directory.ask_again();
        self.directory.ask(crate::directory::Ask::Refresh);
    }

    /// The host of the row `row` let this device in: a shell says so when a session it
    /// started from that row shows its desktop. The host is then asked like any other
    /// again, and a refusal read by a check that began before that join is not held
    /// against it. A row that is no Tailscale machine's is ignored.
    pub fn let_in(&self, row: String) {
        self.directory.ask(crate::directory::Ask::LetIn(row));
    }

    /// Stops listing, closes a pairing sheet that is open and lets go of the pairing
    /// store. Idempotent.
    pub fn close(&self) {
        self.directory.ask(crate::directory::Ask::Close);
    }
}

/// What only a shell written in Rust asks of a directory: none of it is in the bindings.
impl DeviceDirectory {
    /// Starts listing as [`Self::start`] does, for a shell whose viewer runs in another
    /// process (the RDX interface, which hands every join to `rdx join`). Such a directory
    /// only borrows the pairing store's outbound role, which that viewer needs: a pass opens
    /// it only where nobody holds it, without waiting, and gives it back as soon as its check
    /// of the saved pairings ends, with no five seconds after. Where another process holds
    /// the role, the pass asks none of the saved pairings' hosts: it lists the pairings from
    /// a read that takes no lock, each as not checked ([`DeviceStatus::Unknown`]) and joined
    /// by its pairing at the address it was saved at, where the host decides.
    pub fn start_borrowing(
        services: Arc<dyn PlatformServices>,
        events: Arc<dyn DirectoryEvents>,
    ) -> Result<Arc<DeviceDirectory>, DirectoryError> {
        Self::started(services, events, Directory::system()?, Holding::Borrowed)
    }

    /// Holds the directory off the pairing store while a join this shell started is pending,
    /// until the hold is dropped: a viewer that joins by a pairing waits for the store a short
    /// while only, and a pass's check can take longer. While any hold lives, no pass takes
    /// the store, and a pass that has it gives it back at once, leaving the hosts it has not
    /// asked yet; it is read again, whole, once the last hold is dropped. A directory that
    /// borrows the role then holds it no more; one that shares it keeps it for its five
    /// seconds. The rows and notices stay as they were, and a pass held off is no failure
    /// ([`ListRead`] does not turn `Failed` for it); one read runs at a time, so a status read
    /// of the local Tailscale waits for the held pass too. A pairing is not held off.
    pub fn hold_for_join(&self) -> JoinHold {
        self.directory.ask(Ask::Hold(true));
        JoinHold {
            directory: self.directory.clone(),
        }
    }

    /// A directory over the surroundings `sources`: the system's own for [`Self::start`].
    pub(crate) fn started(
        services: Arc<dyn PlatformServices>,
        events: Arc<dyn DirectoryEvents>,
        sources: Arc<dyn crate::directory::Sources>,
        holding: Holding,
    ) -> Result<Arc<DeviceDirectory>, DirectoryError> {
        let directory = Directory::start(services, events, sources, holding)?;
        Ok(Arc::new(DeviceDirectory { directory }))
    }

    pub(crate) fn directory(&self) -> &Arc<Directory> {
        &self.directory
    }
}

/// A join this shell started, which holds its directory off the pairing store until this is
/// dropped ([`DeviceDirectory::hold_for_join`]). Drop it as the join ends, whichever way: once
/// the viewer has the session, or the join failed or was cancelled.
pub struct JoinHold {
    directory: Arc<Directory>,
}

impl Drop for JoinHold {
    fn drop(&mut self) {
        self.directory.ask(Ask::Hold(false));
    }
}

/// A directory that nothing holds any more stops listing.
impl Drop for DeviceDirectory {
    fn drop(&mut self) {
        self.close();
    }
}

/// Runs a call of the facade. A panic of the core never reaches the shell: the call then
/// gives `otherwise`.
pub(crate) fn guarded<T>(otherwise: T, call: impl FnOnce() -> T) -> T {
    catch_unwind(AssertUnwindSafe(call)).unwrap_or(otherwise)
}
