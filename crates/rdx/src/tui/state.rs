//! The interface's whole state. Only `app::update` changes it, so transitions stay testable
//! without a terminal.
use super::access::Held;
use super::host_access::Reading;
use super::host_status::HostStatus;
use super::model::{
    DeviceRow, DoctorInfo, DoctorRow, Incomplete, NearbyRow, NearbyTrust, Observation, PairingRow,
    SilentRow, TailscaleView, Tone,
};
use super::pairing_watch::{JoinedWatch, LateName, ReportWait, ViewerWatch};
use super::palette;
use super::progress::Progress;
use super::sections::{self, Group, Sections, WheelRun};
use super::session::{JoinTarget, SecretCode, SecretQr};
use super::settings::{Settings, SettingsCard};
use super::tailnet::Follow;
use super::ui::{layout, text, theme::Theme};
use crate::code_entry::CodeEntry;
use crate::discovery::{unasked_state, LanCheck, Machine, Refusing, REMEMBERED_WARNING};
use crate::host_access::snippet::{Snippet, Source};
use crate::host_access::view::View;
use crate::host_lan::Answer;
use crate::listener::selection::Listener;
use crate::own_host::SignIn;
#[cfg(any(target_os = "macos", target_os = "windows"))]
use crate::stream_picker::Picker;
use crate::tracked_devices::Tracked;
use ratatui::layout::Size;
use rdx_control::client_owner::SelectionId;
use rdx_control::HostInstance;
use rdx_session::access::media::MediaRoute;
use rdx_session::HostIdentity;
use std::collections::{BTreeMap, VecDeque};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

/// Commands kept in the activity log; the oldest is dropped first.
pub const LOG_LIMIT: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Devices,
    Pairings,
    Doctor,
    Host,
}

impl Tab {
    pub const ALL: [Tab; 4] = [Tab::Devices, Tab::Pairings, Tab::Doctor, Tab::Host];

    pub fn title(self) -> &'static str {
        match self {
            Tab::Devices => "Devices",
            Tab::Pairings => "Pairings",
            Tab::Doctor => "Doctor",
            Tab::Host => "Host",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|tab| *tab == self).unwrap_or(0)
    }

    pub fn next(self) -> Tab {
        Self::ALL[(self.index() + 1) % Self::ALL.len()]
    }

    pub fn previous(self) -> Tab {
        Self::ALL[(self.index() + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

/// What to reload after a command succeeds, so the screen shows the new state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reload {
    Nothing,
    Pairings,
    /// Like `Pairings`, for a command that needs the saved-pairing store the interface's own
    /// viewer holds: LAN discovery is paused for the command and started again when it ends.
    PairingsReleasingStore,
    /// Only the saved pairings: a nickname changed, which no device or host read depends on.
    Names,
    /// Only which groups of the device list are hidden.
    DeviceGroups,
    Host,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteState {
    /// What follows the `/`, exactly as typed.
    pub input: String,
    pub selected: usize,
}

/// A question the user must answer before a stateful command runs. Cancel is the default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmCard {
    pub title: String,
    /// What the card is about beyond its title, such as a pairing's id: drawn dim, under the
    /// title, because the title already names the thing.
    pub detail: Option<String>,
    pub lines: Vec<String>,
    pub argv: Vec<String>,
    pub label: String,
    pub reload: Reload,
    /// 0 is Confirm, 1 is Cancel.
    pub selected: usize,
    /// Until when the card takes no key. None for a card that takes every key from the
    /// moment it opens.
    pub guard_until: Option<Instant>,
}

impl ConfirmCard {
    pub const CONFIRM: usize = 0;
    pub const CANCEL: usize = 1;

    /// Whether a key pressed now came before the card could have been read.
    pub fn is_guarded(&self, now: Instant) -> bool {
        self.guard_until.is_some_and(|until| now < until)
    }
}

/// How long a card that opened by itself takes no key: keys typed before the card could be
/// read are not an answer to it.
pub const KEY_GUARD: Duration = Duration::from_millis(400);

/// How long a question that ends a session or opens a way in takes no key once it has
/// opened: the ones before the host is stopped, sign-in startup is removed, the firewall
/// rules are added, LAN hosting is turned off and a pairing is forgotten. On Windows pasted
/// text arrives as keys, and text with the key of such a question and then a `y` in it, or a
/// `k` and the end of a line, would open the question and answer it unread. A paste is taken
/// in far less than this, and nobody has read the question in it.
pub const ANSWER_GUARD: Duration = Duration::from_secs(1);

/// Why the name card is open, which decides what leaving it without a name does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Naming {
    /// Asked for with `n`: Esc leaves the name as it was, and a field the person emptied
    /// clears it.
    Asked,
    /// A code typed here just paired this computer with a host. Esc and an empty name keep
    /// the automatic name, when one was known and could be saved.
    JoinedHost { has_automatic: bool },
    /// A code shown here was just used by another computer. Esc and an empty name keep the
    /// automatic name it got, unless that could not be saved.
    PairedViewer { has_automatic: bool },
}

impl Naming {
    /// Whether leaving the card keeps an automatic name. None for a card the person asked
    /// for, which leaves the name as it was.
    pub fn keeps_automatic(self) -> Option<bool> {
        match self {
            Self::Asked => None,
            Self::JoinedHost { has_automatic } | Self::PairedViewer { has_automatic } => {
                Some(has_automatic)
            }
        }
    }

    /// The same occasion once it is known whether the pairing has an automatic name.
    pub fn with_automatic(self, has_automatic: bool) -> Self {
        match self {
            Self::Asked => Self::Asked,
            Self::JoinedHost { .. } => Self::JoinedHost { has_automatic },
            Self::PairedViewer { .. } => Self::PairedViewer { has_automatic },
        }
    }
}

/// The card that names a saved pairing. The name is typed here and saved by the command
/// worker as one a person typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameCard {
    /// The full pairing id.
    pub id: String,
    /// What the pairing is to this computer, in the CLI's words.
    pub relationship: String,
    pub input: String,
    /// A key or a paste has edited the field, also one that left it as it was. An empty field
    /// is then one the person emptied, which in a card they asked for clears the name. A
    /// field that opened empty and was never touched asks for nothing.
    pub is_edited: bool,
    /// The automatic name this interface put in the field. Nobody typed it, so while the field
    /// holds exactly that, Enter leaves the pairing's name as it is: saved, it would be a
    /// nickname, and what the computer announces never replaces a nickname. None for a field
    /// that started from a nickname or from nothing.
    pub suggested: Option<String>,
    /// Whether the pairing had a saved name that the lists show when the card opened. A card
    /// that was asked for says how to clear a name only then.
    pub has_saved_name: bool,
    /// Whether what the pairing is shown under, when the card is left without a nickname, is
    /// the name that computer reported for itself, which `rdx devices` marks as reported and
    /// not as automatic. In a card that was asked for: whether the field started from it.
    pub shows_reported: bool,
    pub occasion: Naming,
    /// When a card that opened by itself closes unless a key is pressed in it: nobody may be
    /// at this computer, and an open card keeps auto-join from joining anything. None for a
    /// card the person asked for.
    pub closes_at: Option<Instant>,
    /// Until when a card that opened by itself takes no key and no paste. None for a card
    /// the person asked for, whose keys are all meant for it.
    pub guard_until: Option<Instant>,
}

impl NameCard {
    /// Whether a key pressed now was meant for what the card took the place of.
    pub fn is_guarded(&self, now: Instant) -> bool {
        self.guard_until.is_some_and(|until| now < until)
    }

    /// Whether the field holds the automatic name it was given and nothing a person typed.
    pub fn holds_suggestion(&self) -> bool {
        self.suggested.as_deref() == Some(self.input.trim())
    }

    /// Whether the field is empty and no key or paste has edited it: nobody emptied it, so
    /// it asks for nothing.
    pub fn is_empty_as_opened(&self) -> bool {
        self.input.is_empty() && !self.is_edited
    }
}

/// The card that chooses which Tailscale machines are tracked. Its rows are worked out from
/// `Tracking`, so the card itself holds only where the highlight is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackCard {
    pub cursor: Cursor,
}

/// What the access card shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessShows {
    /// The owner's devices, each with what it holds toward this computer.
    Devices,
    /// The lines that grant access in the Tailscale admin console.
    Snippet,
    /// The same lines for the one device that is waited for, and under them what the waiting
    /// has seen (`AccessPane::waiting`).
    Waiting,
}

/// The card about who this computer's host lets in over Tailscale. What it lists is kept in
/// `AccessPane`, so the card itself holds only what is in view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccessCard {
    pub shows: AccessShows,
    /// The first visible line under the card's heading.
    pub offset: usize,
    /// The device the lines of `s` would name: a row of the devices, which the card is drawn
    /// to show. None until one was chosen, and again once the devices were read anew or a
    /// key moved the card off it.
    pub selected: Option<usize>,
    /// What the card answers with where no lines were made, until the next key. The card
    /// says it itself, where its keys stand: while a command runs, the strip above the
    /// prompt shows that command and no notice, and the command's result then replaces it.
    pub answer: Option<&'static str>,
}

/// What the access card lists, as a worker last read it. It names the owner's own devices
/// and holds this computer's addresses: shown, and never logged or saved.
#[derive(Debug, Default)]
pub struct AccessPane {
    pub view: View,
    pub load: LoadState,
    /// Whose access the snippet was asked to grant, which `r` asks for again. None until
    /// one was asked for.
    pub snippet_source: Option<Source>,
    /// The snippet, or why there is none. None until its read has landed.
    pub snippet: Option<Result<Snippet, String>>,
    pub snippet_load: LoadState,
    /// The device the card waits for, until it is let in, the wait stops or the card closes.
    pub waiting: Option<Waiting>,
    /// The numbers of the looks of every wait of this card: one counter, so that a late
    /// answer of a wait that ended is never taken for a look of the next.
    pub wait_load: LoadState,
}

/// A device the access card waits for (`host_access::wait`): it only reads, and looks every
/// `wait::INTERVAL` at most.
#[derive(Debug)]
pub struct Waiting {
    /// The device's Tailscale node, by which it is looked at again.
    pub node: String,
    /// The device as the table showed it.
    pub name: String,
    pub began: Instant,
    /// When the next look is due, once the one under way has come back.
    pub next_look: Instant,
    /// What the last look found. None before the first has come back.
    pub seen: Option<crate::host_access::wait::Seen>,
    /// How the wait ended, when it has.
    pub end: Option<crate::host_access::wait::End>,
}

/// A machine named in `/track` or `/untrack`, waiting for the read of Tailscale and of the
/// tracked machines that it is looked up in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrackQuery {
    Track(String),
    Untrack(String),
}

/// Whether the tracked machines are known: until a worker has read them nothing is said about
/// them, and a file that cannot be read is neither shown as empty nor written over.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum TrackedFile {
    #[default]
    Unread,
    Read,
    Unreadable,
}

/// Which Tailscale machines the interface scans, and what the track card lists.
#[derive(Debug, Default)]
pub struct Tracking {
    /// The tracked machines as a worker last read them, with the changes made here since.
    pub tracked: Tracked,
    pub file: TrackedFile,
    /// Changes handed to the worker that it has not answered. While there are any, what a
    /// worker read before them does not replace `tracked`.
    pub saves: usize,
    /// This owner's Tailscale machines as the card's last read of the local daemon found them.
    pub machines: Vec<Machine>,
    pub load: LoadState,
    pub query: Option<TrackQuery>,
    /// Listening began with fewer machines than it would probe now, so it has to start over:
    /// a machine that is added while it already hosts must not be joined as newly available.
    pub is_listen_stale: bool,
}

/// What to do about the open session before the interface leaves. Cancel is the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuitCard {
    /// False for a session that cannot be opened in a window of its own, which greys out Keep.
    pub can_keep: bool,
    pub selected: usize,
}

impl QuitCard {
    pub const CLOSE: usize = 0;
    pub const KEEP: usize = 1;
    pub const CANCEL: usize = 2;
}

/// Asked when the interface is quit while it hosts this computer: the host stops with it,
/// unless it is moved to the background first. Cancel is the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostQuitCard {
    /// An index into `CHOICES`.
    pub selected: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostQuitChoice {
    Stop,
    /// Move the host to the background, then leave.
    Keep,
    Cancel,
}

impl HostQuitCard {
    /// Only a macOS or Windows host can be handed to the background while it runs, and on
    /// Windows only where its lease allows it (the card says so under the choice).
    pub const CHOICES: &'static [HostQuitChoice] = if super::foreground::CAN_MOVE_TO_BACKGROUND {
        &[
            HostQuitChoice::Stop,
            HostQuitChoice::Keep,
            HostQuitChoice::Cancel,
        ]
    } else {
        &[HostQuitChoice::Stop, HostQuitChoice::Cancel]
    };
    pub const CANCEL: usize = Self::CHOICES.len() - 1;

    pub fn choice(self) -> HostQuitChoice {
        Self::CHOICES
            .get(self.selected)
            .copied()
            .unwrap_or(HostQuitChoice::Cancel)
    }
}

/// Asked when the interface is quit while a guest link is live: leaving turns it off.
/// Cancel is the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuestQuitCard {
    /// `TURN_OFF` or `CANCEL`.
    pub selected: usize,
}

impl GuestQuitCard {
    pub const TURN_OFF: usize = 0;
    pub const CANCEL: usize = 1;
}

/// The host this interface started and keeps alive, if any. `run` tells one start from the
/// next, so a late report about an earlier one is dropped.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Foreground {
    #[default]
    Idle,
    /// Installing or launching the host; it holds no lease yet.
    Starting {
        run: u64,
    },
    Hosting {
        run: u64,
    },
    /// Asked to stop; the host has not confirmed its cleanup yet.
    Stopping {
        run: u64,
    },
}

impl Foreground {
    /// True from the start request until the host's end was reported.
    pub fn is_owned(self) -> bool {
        self != Self::Idle
    }

    pub fn is_hosting(self) -> bool {
        matches!(self, Self::Hosting { .. })
    }

    pub fn run(self) -> Option<u64> {
        match self {
            Self::Idle => None,
            Self::Starting { run } | Self::Hosting { run } | Self::Stopping { run } => Some(run),
        }
    }
}

/// What a line the host started here reported says of where that host listens. LAN hosting
/// can be switched while the host runs, and an address lost and found, and the start
/// reports a line once, so a line that was true when it came can be false later: the Host
/// tab leaves it out for as long as the host says otherwise (`foreground::shown_lines`). A
/// Windows build that cannot host starts none, and so reports no such line.
#[cfg_attr(
    all(target_os = "windows", not(feature = "windows-host-catalog")),
    allow(dead_code)
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LanClaim {
    /// The host can be joined on this network: the join line for it, or the setting saved
    /// as on before the start.
    On,
    /// The host keeps LAN hosting off.
    Off,
    /// The host listens nowhere: it lost the last address it listened on, here or on
    /// Tailscale. Only a Windows host start says so.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    Nowhere,
}

/// One line of what the host started here reported. The text is already cleaned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportedLine {
    pub text: String,
    /// None for a line that says nothing of where the host listens.
    pub lan: Option<LanClaim>,
}

/// When the interface next asks the host it owns for a pairing code by itself.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct OwnCode {
    /// None while nothing is due: no code is wanted, or a request is with the host.
    pub next_at: Option<Instant>,
    /// False before hosting and after the person closed the card, until `c` is pressed: an
    /// answer that arrives then is not shown, and nothing is asked again.
    pub is_wanted: bool,
    /// A request is with the host. It stays set past the host's end until the answer arrives,
    /// so that answer is recognised and dropped.
    pub is_in_flight: bool,
    /// Requests that failed in a row.
    pub failures: u8,
    /// The request that is due replaces, by itself, a code whose card was shown. It asks first
    /// whether the host's last code took no more starts, and opens no code if so: whoever used
    /// them up needed no code to do so. A code the person asked for (`c`) is never held back.
    pub is_renewal: bool,
}

/// The pairing code that `/host up --lan` or `--no-lan` beside a background host still owes:
/// `rdx host up` saves the setting there and then gives a code.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum CodeAfterLan {
    #[default]
    NotOwed,
    /// The setting is being saved.
    Saving,
    /// The setting was saved and the host is being read again. A host that follows the
    /// setting has changed what it listens on, so only that read says whether it has a
    /// code to give.
    Reading,
}

/// A managed session is being closed to open it again in a window of its own, which is the only
/// way its window can outlive the interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reopen {
    /// Leave the interface once the viewer has taken the new window over.
    pub should_quit: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogView {
    /// First visible line, counted from the newest entry.
    pub scroll: usize,
}

/// What a picker entry opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PickTarget {
    /// A Tailscale device, by the hosting instance a status check just observed.
    Tailscale(Observation),
    /// A row of the listening watch on this network.
    Lan(SelectionId),
}

/// One host the picker offers. The label is already cleaned for display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickEntry {
    pub label: String,
    pub trust: PickTrust,
    pub target: PickTarget,
}

/// How far a picker entry's identity has been checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickTrust {
    Tailscale,
    PairedLan,
    /// Only what a computer on this network claims; joining it asks for the host's code.
    UnverifiedLan,
}

impl PickTrust {
    pub fn word(self) -> &'static str {
        match self {
            Self::Tailscale => "Tailscale",
            Self::PairedLan => "paired",
            Self::UnverifiedLan => "unverified",
        }
    }
}

/// The hosts listening found, when it cannot choose by itself: more than one, or one whose
/// identity nothing has checked. Nothing is highlighted until the person chooses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickerCard {
    pub entries: Vec<PickEntry>,
    pub selected: Option<usize>,
    /// First visible entry.
    pub offset: usize,
    /// Keys typed before the card could be read are not taken as an answer to it.
    pub opened_at: Instant,
}

impl PickerCard {
    /// Entries shown at once; the card scrolls with the highlight beyond that.
    pub const ROWS: usize = 8;

    /// Moves the highlight and keeps it in view.
    pub fn select(&mut self, index: usize) {
        let index = index.min(self.entries.len().saturating_sub(1));
        self.selected = Some(index);
        if index < self.offset {
            self.offset = index;
        } else if index >= self.offset + Self::ROWS {
            self.offset = index + 1 - Self::ROWS;
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
/// The card that lists a host's applications for `/stream <target>`: the finder of
/// `rdx stream`, over what the host listed.
#[derive(Debug, PartialEq, Eq)]
pub struct AppsCard {
    /// The target as typed, which the chosen application is opened on.
    pub value: String,
    /// The target as shown: cleaned and kept short.
    pub label: String,
    pub finder: Picker,
    /// The host has more applications than it listed.
    pub has_more: bool,
    /// Keys typed before the card could be read are not taken as an answer to it.
    pub opened_at: Instant,
    /// Why the last answer opened nothing, until the next key.
    pub problem: Option<String>,
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
impl AppsCard {
    /// Applications shown at once; the finder scrolls with its highlight beyond that.
    pub const ROWS: usize = 8;
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
/// The question `/stream` has asked of a host, while the answer is on its way.
#[derive(Debug, Default)]
pub struct AppsAsk {
    pub load: LoadState,
    pub pending: Option<PendingApps>,
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
/// What `/stream` was typed with, kept until the host's list arrives.
#[derive(Debug, PartialEq, Eq)]
pub struct PendingApps {
    pub value: String,
    /// The application typed, when one was: a name, judged against the list.
    pub typed: Option<String>,
}

/// What the Tailscale probe worker was last told to do.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ProbeState {
    #[default]
    Idle,
    Paused,
    Running(u64),
}

/// What listening needs to know of the open session's host once the session is over.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SessionLan {
    /// The name the host announces on this network, when a watch reported it before the
    /// session. It is the one thing the network list's watch and the listening watch both say
    /// of a host: only the list's watch reports the saved pairing behind a row.
    pub name: Option<String>,
    /// The saved pairing of that host, when it has one that is known.
    pub handle: Option<[u8; 16]>,
    /// The hosting instance, when the join named it. One hosting instance answers on Tailscale
    /// and on this network, so it is what tells that a host found the other way is this one.
    pub instance: Option<HostInstance>,
    /// The turn of listening whose watch the viewer keeps this host out of after the session,
    /// if that turn's watch is still running then.
    pub run: Option<u64>,
}

/// The host of a session that ended and that the viewer does not keep out of the listening
/// watch: the watch reports it as new when it becomes available again, and it is skipped by
/// its name until `until`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsedRow {
    /// None while only the saved pairing is known: a host in a session is in no list, so the
    /// name is read when the network list reports that pairing again.
    pub name: Option<String>,
    pub handle: Option<[u8; 16]>,
    pub until: Instant,
}

/// Listening for newly available hosts, as `rdx join --listen` does.
#[derive(Debug)]
pub struct Listen {
    /// Which turn of listening this is; reports for an earlier one are dropped.
    pub run: u64,
    pub core: Listener,
    pub has_baseline_ended: bool,
    /// The viewer's listening watch is running.
    pub is_watch_ready: bool,
    /// The hosts on this network the listening watch offers now.
    pub lan: Vec<NearbyRow>,
    pub is_lan_partial: bool,
    /// Since when `lan` has held hosts, so several that start together are offered together.
    pub lan_since: Option<Instant>,
    /// `lan` predates the last session; nothing is offered from it until it is reported again.
    pub awaits_lan: bool,
    /// Hosts the person just left, each skipped until its own time is up.
    pub used_rows: Vec<UsedRow>,
    /// Rows of such hosts the watch reported. They stay skipped for as long as the watch
    /// reports them, because the worker may not have dismissed them yet when the time is up.
    pub skipped: Vec<SelectionId>,
    /// Rows the worker has yet to be told never to offer again.
    pub dismissals: Vec<SelectionId>,
    /// The hosting instances of sessions made on this network that ended, so that none is
    /// joined again over Tailscale.
    pub left: Vec<HostInstance>,
}

/// Not `Clone`: the one-time code in `HostCode` must have a single owner that zeroizes it.
#[derive(Debug, PartialEq, Eq)]
pub enum Overlay {
    Help,
    Palette(PaletteState),
    Confirm(ConfirmCard),
    /// Typing a name for a saved pairing: asked for, or offered when a code just made one.
    Name(NameCard),
    /// Choosing which Tailscale machines are tracked.
    Track(TrackCard),
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    /// Choosing which of a host's applications `/stream` opens.
    Apps(AppsCard),
    /// Who this computer's host lets in over Tailscale.
    Access(AccessCard),
    /// The interface, viewer, hosting and privacy settings (`,` and `/settings`).
    Settings(SettingsCard),
    /// Signing in to the RDX account with the code it emails (`/auth login`).
    SignIn(super::account::SignInCard),
    /// Setting the connection password for Web Connect (`/host web password`).
    WebPassword(super::web_password::PasswordCard),
    /// Asked when the interface is quit while its session shows a desktop.
    QuitSession(QuitCard),
    /// Asked when the interface is quit while it hosts this computer.
    QuitHosting(HostQuitCard),
    Log(LogView),
    /// The hosts listening found, to choose from or skip.
    Picker(PickerCard),
    /// The pairing-code prompt. The code being typed lives in `Session::NeedCode`, so this
    /// card is only ever open while that state exists.
    Code,
    /// A one-time LAN pairing code the background host just issued, shown until it is closed or
    /// expires. The code lives only here, in one boxed zeroizing buffer so moves do not copy it,
    /// and is never logged or printed.
    HostCode {
        code: Box<SecretCode>,
        lan_address: String,
        expires_at: Instant,
        shown: ShownAnswer,
        /// The host this interface started issued it, so a failure that closes the card is
        /// that host's to retry.
        is_own: bool,
        /// The same invitation as a QR code, where one can be drawn. It holds the code too,
        /// and zeroizes it when the card closes.
        qr: Option<Box<SecretQr>>,
        /// The card draws the QR code instead of the join command, where it fits.
        shows_qr: bool,
    },
    /// The code-free QR code of a host on Tailscale alone, which holds no code.
    HostQr(Box<super::tailscale_qr::Card>),
    /// The guest link, once its host waits at the splice. The link lives in `State::guest`
    /// until the card is closed.
    Guest,
    /// Asked when the interface is quit while a guest link is live.
    QuitGuest(GuestQuitCard),
}

/// The code worker's one-time question, whether its card reached the screen. It stays with the
/// card until the first frame that shows it, so a card closed before any frame takes the
/// question with it and the worker reads that as "not shown".
#[derive(Debug)]
pub struct ShownAnswer(pub Option<Sender<bool>>);

/// Two cards are alike when both still owe their answer or neither does; a channel has no
/// value of its own to compare.
impl PartialEq for ShownAnswer {
    fn eq(&self, other: &Self) -> bool {
        self.0.is_some() == other.0.is_some()
    }
}

impl Eq for ShownAnswer {}

/// One line above the prompt bar that says what just happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub text: String,
    pub tone: Tone,
    pub expires: Instant,
    /// The notice is the answer of a command that switched LAN hosting. What the host
    /// started here reports of LAN hosting a moment later says the same of that host, and
    /// leaves the answer in place (`foreground::on_event`).
    pub is_lan_answer: bool,
}

/// The command the worker is running now. Only one runs at a time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningCommand {
    pub label: String,
    pub reload: Reload,
}

/// What a finished command left behind: its label, result and the lines it printed, already
/// cleaned and with any pairing code removed. Kept in memory only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogEntry {
    pub label: String,
    pub has_succeeded: bool,
    pub lines: Vec<String>,
}

impl LogEntry {
    /// Rows the entry takes in a log whose lines have `columns`: its label, and each line
    /// in as many rows as show all of it.
    pub fn row_count(&self, columns: usize) -> usize {
        let rows = |line: &String| text::rows(line, columns).len();
        1 + self.lines.iter().map(rows).sum::<usize>()
    }
}

/// The one managed session the interface owns. Labels are already cleaned for display.
#[derive(Debug)]
pub enum Session {
    Idle,
    /// Installing or starting the viewer, and resolving the target.
    Preparing {
        label: String,
    },
    Connecting {
        label: String,
    },
    NeedCode {
        label: String,
        entry: CodeEntry,
        expires: Instant,
    },
    Connected {
        label: String,
    },
    Recovering {
        label: String,
        retries: u8,
    },
    /// Waiting for the viewer to confirm it has stopped.
    Closing {
        label: String,
    },
    Failed {
        message: String,
    },
}

impl Session {
    /// True while a viewer is, or may be, open: only then does quitting have to close it first.
    pub fn is_active(&self) -> bool {
        !matches!(self, Session::Idle | Session::Failed { .. })
    }

    pub fn label(&self) -> Option<&str> {
        match self {
            Session::Preparing { label }
            | Session::Connecting { label }
            | Session::NeedCode { label, .. }
            | Session::Connected { label }
            | Session::Recovering { label, .. }
            | Session::Closing { label } => Some(label),
            Session::Idle | Session::Failed { .. } => None,
        }
    }

    /// The header chip: a glyph, a word and a tone, so state never relies on colour alone.
    pub fn chip(&self) -> Option<(&'static str, &'static str, Tone)> {
        match self {
            Session::Idle => None,
            Session::Preparing { .. } => Some(("◌", "preparing", Tone::Muted)),
            Session::Connecting { .. } => Some(("◐", "connecting", Tone::Warn)),
            Session::NeedCode { .. } => Some(("◐", "needs code", Tone::Warn)),
            Session::Connected { .. } => Some(("●", "connected", Tone::Good)),
            Session::Recovering { .. } => Some(("◐", "reconnecting", Tone::Warn)),
            Session::Closing { .. } => Some(("◌", "closing", Tone::Muted)),
            Session::Failed { .. } => Some(("!", "failed", Tone::Bad)),
        }
    }
}

/// The deadlines and memory the session's rules need besides its visible state.
#[derive(Debug, Default)]
pub struct SessionClock {
    /// Until which the desktop may still be opening; cleared once it is, or a code is asked for.
    pub opening_deadline: Option<Instant>,
    /// When the first connection loss of this run of losses happened.
    pub recovery_since: Option<Instant>,
    pub retry_at: Option<Instant>,
    /// Retries made since the desktop was last shown.
    pub retries: u8,
    /// The host turned down the last code, so the next one starts recovery afresh.
    pub was_code_refused: bool,
    /// Until which a stopping viewer may take to confirm its cleanup.
    pub drain_deadline: Option<Instant>,
    /// Whether the desktop was ever shown, which decides how a loss is worded.
    pub has_ever_displayed: bool,
    /// The person asked to disconnect, so the end is announced as theirs.
    pub was_closed_by_user: bool,
    /// The session is being opened in a window of its own, which the viewer takes over: it
    /// never reaches Connected here and is never retried by the viewer owner.
    pub is_hand_off: bool,
    /// That window replaces a managed session closed a moment ago.
    pub is_reopen: bool,
    /// The reopen was already asked a second time after the host said it was in use.
    pub has_retried_reopen: bool,
    /// The join in progress, step by step: from the request until the desktop shows, the
    /// viewer takes the window over or the join ends otherwise, and again while a lost
    /// connection is asked for. A join that is being closed keeps it, without its line, until
    /// the worker reports the end. None while the session shows its desktop or is over.
    pub progress: Option<Progress>,
    /// Why the viewer said the attempt is about to end, until the end arrives. It is kept
    /// here and not with the join in progress, because a session that shows its desktop
    /// has none and is told why it was lost all the same.
    pub reason: Option<String>,
    /// The reason kept above is one the viewer also gives when the host does not allow this
    /// device, and was not shown: the host is asked first (`access`).
    pub may_be_refused: bool,
    /// The host was asked whether it refuses this device since the desktop last showed. It
    /// is asked once: the tries that follow end in the viewer's words.
    pub has_asked_host: bool,
    /// The end that waits for the host's answer to that question.
    pub held: Option<Held>,
}

/// A selected row and the first visible row, kept consistent with the viewport height.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Cursor {
    pub selected: usize,
    pub offset: usize,
}

impl Cursor {
    pub fn move_by(&mut self, delta: isize, len: usize, rows: usize) {
        self.select(self.selected.saturating_add_signed(delta), len, rows);
    }

    pub fn select(&mut self, index: usize, len: usize, rows: usize) {
        self.selected = index.min(len.saturating_sub(1));
        self.reveal(len, rows);
    }

    pub fn clamp(&mut self, len: usize, rows: usize) {
        self.select(self.selected, len, rows);
    }

    fn reveal(&mut self, len: usize, rows: usize) {
        let rows = rows.max(1);
        if self.selected < self.offset {
            self.offset = self.selected;
        } else if self.selected >= self.offset + rows {
            self.offset = self.selected + 1 - rows;
        }
        self.offset = self.offset.min(len.saturating_sub(rows));
    }
}

/// How long a result notice stays above the prompt bar.
pub const NOTICE_TTL: Duration = Duration::from_secs(10);

/// Which background load is current. A result whose `seq` is older was superseded.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LoadState {
    seq: u64,
    pub is_in_flight: bool,
    pub is_loaded: bool,
    pub error: Option<String>,
}

impl LoadState {
    pub fn begin(&mut self) -> u64 {
        self.seq += 1;
        self.is_in_flight = true;
        self.seq
    }

    /// True when `seq` is the latest request; a stale result changes nothing.
    pub fn accept(&mut self, seq: u64) -> bool {
        if seq != self.seq {
            return false;
        }
        self.is_in_flight = false;
        self.is_loaded = true;
        true
    }

    /// The number of the latest request. Read when something happens, it tells the request
    /// that was under way then from every one begun afterwards.
    pub fn latest(&self) -> u64 {
        self.seq
    }
}

#[derive(Debug)]
pub struct Pane<T> {
    pub items: Vec<T>,
    pub cursor: Cursor,
    pub load: LoadState,
}

impl<T> Default for Pane<T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            cursor: Cursor::default(),
            load: LoadState::default(),
        }
    }
}

/// The Devices tab: what the last load listed, and one cursor that walks its groups.
#[derive(Debug, Default)]
pub struct DevicesPane {
    pub items: Vec<DeviceRow>,
    pub load: LoadState,
    /// The selected row, counted through Local, Tailscale, Not responding and Offline in that
    /// order. A hidden group has no rows.
    pub selected: usize,
    /// The first visible row of each group: each scrolls by itself to keep the cursor in view.
    pub offsets: [usize; layout::GROUPS],
    /// The run of wheel turns under way, which keeps the group it began over.
    pub wheel: Option<WheelRun>,
    /// The groups the person hid (`rdx devices groups`), as last read.
    pub hidden: rdx_devices::device_groups::Hidden,
}

/// One row of the Devices list: a device, or a computer discovered on this network. The list,
/// the detail pane, the mouse and Enter all read rows through `sections::Sections`, so they
/// cannot disagree about what a cursor position means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Entry<'a> {
    Device(&'a DeviceRow),
    Nearby(&'a NearbyRow),
    /// A computer that is announced on this network and gave no answer. It is listed, and
    /// nothing joins it.
    Silent(&'a SilentRow),
}

/// What identifies a list entry across a reload, where its position may change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryKey {
    Device(String),
    /// A row of the viewer owner's list, by the owner's own handle for it: a computer that
    /// answered, or a silent one.
    Nearby(SelectionId),
}

/// Paired computers first, then by name; the selection breaks a tie between equal names.
fn nearby_order(row: &NearbyRow) -> (bool, &str, &[u8; 32]) {
    (
        row.trust != NearbyTrust::Paired,
        &row.name,
        row.selection.as_bytes(),
    )
}

/// Silent computers in the same order: those that match a saved pairing first.
fn silent_order(row: &SilentRow) -> (bool, &str, &[u8; 32]) {
    (row.saved.is_none(), &row.name, row.selection.as_bytes())
}

/// Columns a note under the device list loses to its margin.
const NOTE_MARGIN: usize = 2;

#[derive(Debug)]
pub struct State {
    pub tab: Tab,
    pub size: Size,
    pub now: Instant,
    /// Advances every tick; drives the loading spinner.
    pub frame: u64,
    pub overlay: Option<Overlay>,
    pub theme: Theme,
    /// The saved settings as last read, with what overrides them (`settings`).
    pub settings: Settings,
    pub notice: Option<Notice>,
    pub running: Option<RunningCommand>,
    /// Newest first.
    pub log: VecDeque<LogEntry>,
    pub host: HostStatus,
    /// Whether the installed host starts at sign-in, as the last read of it found. It is read
    /// whether or not a host runs, and `NotRead` until the first read lands.
    pub host_sign_in: SignIn,
    pub host_load: LoadState,
    pub next_host_poll: Instant,
    pub foreground: Foreground,
    /// Starts of a host from this interface so far.
    pub foreground_runs: u64,
    /// What the host started here reported, oldest first: how to join it and advice. Shown on
    /// the Host tab while it runs and moved to the activity log when it ends.
    pub foreground_lines: Vec<ReportedLine>,
    pub own_code: OwnCode,
    /// The next code card opens with its QR code: `/host up --qr` asked for it, or `q` did on
    /// an earlier card.
    pub shows_qr: bool,
    /// Whether hosts listen on this network, as saved: the next start reads it, and a host
    /// that runs may follow it (`lan_running`). None when it cannot be read; a host then
    /// keeps LAN hosting off.
    pub lan_hosting: Option<bool>,
    /// False until the first read of the host has landed: until then `lan_hosting` says
    /// nothing, and the setting is neither shown as unreadable nor changed.
    pub has_read_lan_hosting: bool,
    /// What the host of the last read does about the saved setting, by the report that host
    /// saved. None until a read has landed, and while a host that was only just seen has not
    /// yet shown which kind it is.
    pub lan_running: Option<Answer>,
    /// Whether the media of sessions admitted over Tailscale stays inside Tailscale, as
    /// saved. None until the first read of the host has landed: until then the setting is
    /// neither shown nor changed.
    pub media_route: Option<MediaRoute>,
    /// What the host of the last read does about that setting, by the report that host
    /// saved. None until a read has landed, and while a host that was only just seen has
    /// not yet shown which kind it is.
    pub media_running: Option<crate::host_media::Answer>,
    /// Whether this computer's host shares its sound, as saved and as the host of the last
    /// read does it.
    pub sound: super::host_audio::Sound,
    /// Whether this computer's host allows viewer microphone forwarding, as saved, as the host
    /// of the last read reported it, and the read-only virtual mic driver readiness.
    pub mic: super::host_mic::Mic,
    /// Whether this computer's host allows direct peer-to-peer upgrades for Web Connect and
    /// guest links, as saved and as the host of the last read does it (macOS and Windows).
    pub p2p: super::host_p2p::P2p,
    /// What the last read of the host says of access over Tailscale. None until a read has
    /// landed, and while a host that was only just seen has not yet shown which kind it is.
    pub host_access: Option<Reading>,
    /// When that read of the host landed. A reading older than a couple of polls of the host
    /// is no reading of it now (`host_access::on_wait`).
    pub host_access_at: Option<Instant>,
    /// When the host of the last read first answered a read: one host is told from the next
    /// by its hosting instance. A host is called an older RDX, or one that could not be
    /// checked for its report, only once it had, since then, the time a host of this
    /// version may take to save its report.
    pub host_seen_since: Instant,
    pub access: AccessPane,
    pub code_after_lan: CodeAfterLan,
    /// Leave once the host started here has been taken over by the background host and the
    /// command that asked for that has finished.
    pub quit_after_transfer: bool,
    /// A background start succeeded beside the host started here, and the host has not yet
    /// reported that it was taken over.
    pub is_transfer_pending: bool,
    /// The lease of the host started here can be handed to the background while the host
    /// runs, as its worker said when the lease began (`ForegroundEvent::Leased`).
    pub own_host_moves: bool,
    pub quit_armed_at: Option<Instant>,
    pub should_quit: bool,
    /// Set when a background thread died; the interface cannot keep running without it.
    pub failure: Option<String>,
    pub next_refresh: Instant,
    /// The earliest the interface asks again for LAN discovery that has stopped.
    pub next_lan_retry: Instant,
    pub tailscale: TailscaleView,
    /// The computer this interface runs on, as Tailscale names it: over SSH that is not the
    /// computer whose keyboard is in use. Shown, and never logged or saved.
    pub this_computer: Option<String>,
    pub tailscale_load: LoadState,
    /// The reads that changes of the local Tailscale asked for (`tailnet`).
    pub tailnet: Follow,
    pub devices: DevicesPane,
    /// The Tailscale hosts that refused this device a short while ago. The passes that repeat
    /// by themselves leave them unasked (`access`).
    pub refusing: Refusing,
    /// The Tailscale hosts that let a join of this device in, each with the device list that
    /// was the latest asked for then. What that list says of the host may be older than
    /// the join (`access::rows_loaded`).
    pub let_in: BTreeMap<String, u64>,
    /// The hosts the workers were last told to leave unasked.
    pub unasked: Vec<String>,
    /// Checks of whether a host refuses this device asked for so far; an answer to an
    /// earlier one is dropped.
    pub access_checks: u64,
    pub tracking: Tracking,
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    /// The list of applications `/stream` asked a host for.
    pub apps_ask: AppsAsk,
    pub warnings: Vec<String>,
    /// The computers discovered on this network as the Local group lists them: what the viewer
    /// owner sees, in a stable order, without those the Devices list already offers as a saved
    /// pairing. Empty while the owner cannot be asked.
    pub nearby: Vec<NearbyRow>,
    /// Everything the viewer owner last reported, kept so the list can be worked out again when
    /// the devices change.
    pub nearby_seen: Vec<NearbyRow>,
    /// The computers that are announced on this network and gave no answer, as the Local
    /// group lists them: without those whose saved pairing the Devices list already offers.
    pub silent: Vec<SilentRow>,
    /// Every such computer the viewer owner last reported.
    pub silent_seen: Vec<SilentRow>,
    /// Why the viewer owner's list of this network is not whole, while it is not. The owner
    /// lists nothing then, which is not the same as nothing being there.
    pub lan_incomplete: Option<Incomplete>,
    /// The owner lists every available host and a row can be opened again. False with an
    /// installed viewer from before that, which offers only hosts that began hosting while
    /// this interface was open, each hosting run once.
    pub is_lan_browse: bool,
    /// Why nearby discovery is not running, when it is not.
    pub lan_note: Option<String>,
    /// The worker has said what LAN discovery's search found, or why it is not running. Not
    /// before its first report, and not from the moment it begins a new search until that one
    /// reports: this network was not searched to an end then, and an empty Local group cannot
    /// say that nothing was found on it.
    pub has_lan_report: bool,
    pub pairings: Pane<PairingRow>,
    /// Why the pairings show no saved names, when the names could not be read.
    pub pairings_note: Option<String>,
    /// The names given to Tailscale machines on this computer, read with the pairings and
    /// shown in place of each machine's own (`rdx devices name tailscale:<node>`).
    pub machine_names: rdx_devices::device_names::DeviceNames,
    /// The watch of the session that is open: what was saved before it is asked for a code.
    pub joined: Option<JoinedWatch>,
    /// Waiting to see which host a code typed here paired this computer with. A watch moves
    /// here once its code was used, and stays while the next session has one of its own.
    pub comparing: Vec<JoinedWatch>,
    /// Waiting to see which computer a code shown here paired with this one.
    pub viewers: Option<ViewerWatch>,
    /// The hosts paired from here that no name was known for yet, each waiting for the reads
    /// of the Devices list that may say what it is called.
    pub late_names: Vec<LateName>,
    /// The computers that just paired with this one whose own name had not reached this
    /// computer's host when their pairing was found, each waiting for reads of the pairings.
    pub report_waits: Vec<ReportWait>,
    /// Watches of either kind started so far; a read asked for by an earlier one is dropped.
    pub watch_runs: u64,
    pub doctor: Pane<DoctorRow>,
    pub doctor_info: Option<DoctorInfo>,
    pub session: Session,
    pub clock: SessionClock,
    /// The device row the session was started from, for the detail pane.
    pub session_device: Option<String>,
    /// What the session was opened from, kept so it can be opened again in its own window.
    pub session_target: Option<JoinTarget>,
    /// The Tailscale hosting instance the session is with, once known. Listening skips it
    /// after the session.
    pub session_host: Option<HostIdentity>,
    /// The open session's host as listening will have to recognise it. Kept here because
    /// listening can be turned on, or off and on again, while the session is open.
    pub session_lan: SessionLan,
    pub listen: Option<Listen>,
    /// Turns of listening started so far.
    pub listen_runs: u64,
    /// The turn whose watch the worker was asked for and has not answered about. The worker
    /// may be installing the viewer meanwhile, so a quit waits for the answer.
    pub listen_request: Option<u64>,
    pub probe: ProbeState,
    /// Set while a managed session closes in order to be opened again in its own window.
    pub reopen_after_close: Option<Reopen>,
    /// Leave once the viewer has taken over the window being opened.
    pub should_quit_after_hand_off: bool,
    /// A window opened from here may still be running, and with it the viewer that holds the
    /// saved computers.
    pub has_handed_off: bool,
    /// Why joins are refused once `is_cleanup_uncertain` is set, when it is not a cleanup.
    pub block_notice: Option<String>,
    /// False in a build that cannot join, where every join entry point says so.
    pub is_join_available: bool,
    /// Set when a viewer's cleanup, or its taking a session over, could not be confirmed; no
    /// other join is allowed after it.
    pub is_cleanup_uncertain: bool,
    /// Set once a quit began: until which the viewer may take to stop before the interface
    /// leaves anyway.
    pub shutdown: Option<Instant>,
    /// What to report after leaving, as an error.
    pub exit_error: Option<String>,
    /// The question about another computer's update under way, and the follow-up of an update
    /// its host began (`remote_update`).
    pub remote_update: Option<super::remote_update::RemoteUpdate>,
    /// The guest link this interface holds, and its host (`guest`).
    pub guest: super::guest::Guest,
}

impl State {
    pub fn new(now: Instant, size: Size) -> Self {
        Self {
            tab: Tab::Devices,
            size,
            now,
            frame: 0,
            overlay: None,
            theme: Theme::resolve(None, None),
            settings: Settings::unread(),
            notice: None,
            running: None,
            log: VecDeque::new(),
            host: HostStatus::Checking,
            host_sign_in: SignIn::NotRead,
            host_load: LoadState::default(),
            next_host_poll: now,
            foreground: Foreground::Idle,
            foreground_runs: 0,
            foreground_lines: Vec::new(),
            own_code: OwnCode::default(),
            shows_qr: false,
            lan_hosting: None,
            has_read_lan_hosting: false,
            lan_running: None,
            media_route: None,
            media_running: None,
            sound: super::host_audio::Sound::default(),
            mic: super::host_mic::Mic::default(),
            p2p: super::host_p2p::P2p::default(),
            host_access: None,
            host_access_at: None,
            host_seen_since: now,
            access: AccessPane::default(),
            code_after_lan: CodeAfterLan::NotOwed,
            quit_after_transfer: false,
            is_transfer_pending: false,
            own_host_moves: false,
            quit_armed_at: None,
            should_quit: false,
            failure: None,
            next_refresh: now,
            next_lan_retry: now,
            tailscale: TailscaleView::Checking,
            this_computer: None,
            tailscale_load: LoadState::default(),
            tailnet: Follow::default(),
            devices: DevicesPane::default(),
            refusing: Refusing::default(),
            let_in: BTreeMap::new(),
            unasked: Vec::new(),
            access_checks: 0,
            tracking: Tracking::default(),
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            apps_ask: AppsAsk::default(),
            warnings: Vec::new(),
            nearby: Vec::new(),
            nearby_seen: Vec::new(),
            silent: Vec::new(),
            silent_seen: Vec::new(),
            lan_incomplete: None,
            is_lan_browse: false,
            lan_note: None,
            has_lan_report: false,
            pairings: Pane::default(),
            pairings_note: None,
            machine_names: Default::default(),
            joined: None,
            comparing: Vec::new(),
            viewers: None,
            late_names: Vec::new(),
            report_waits: Vec::new(),
            watch_runs: 0,
            doctor: Pane::default(),
            doctor_info: None,
            session: Session::Idle,
            clock: SessionClock::default(),
            session_device: None,
            session_target: None,
            session_host: None,
            session_lan: SessionLan::default(),
            listen: None,
            listen_runs: 0,
            listen_request: None,
            probe: ProbeState::Idle,
            reopen_after_close: None,
            should_quit_after_hand_off: false,
            has_handed_off: false,
            block_notice: None,
            is_join_available: crate::CAN_JOIN,
            is_cleanup_uncertain: false,
            shutdown: None,
            exit_error: None,
            remote_update: None,
            guest: super::guest::Guest::default(),
        }
    }

    pub fn is_too_small(&self) -> bool {
        layout::is_too_small(self.size)
    }

    /// Lines under the device list: why the list of this network is incomplete, that RDX
    /// asks no Tailscale program, a failed refresh, the nearby note and the discovery
    /// warnings.
    pub fn notes(&self) -> usize {
        self.other_notes() + self.incomplete_lines().len()
    }

    /// The lines under the list other than why the list of this network is incomplete.
    fn other_notes(&self) -> usize {
        self.shown_warnings().count()
            + usize::from(self.listed_tailscale().unasked_row().is_some())
            + usize::from(self.devices.load.error.is_some())
            + usize::from(self.lan_note.is_some())
            + usize::from(super::host_access::host_lookup_of(self).is_some())
    }

    /// Why the list of this network is incomplete, in the lines it takes at this width. It
    /// is wrapped where every other note is cut, and no other note takes a row from it: the
    /// sentence for a refusal by macOS names where to allow the viewer, and has to be read
    /// whole. The exception is the state that holds for good on a Mac whose viewer has never
    /// found a computer: beside other notes it is one row, so that they are still shown.
    pub fn incomplete_lines(&self) -> Vec<String> {
        let columns = usize::from(self.size.width).saturating_sub(NOTE_MARGIN);
        let incomplete = self
            .lan_incomplete
            .filter(|incomplete| !self.is_contradicted(*incomplete));
        let has_others = self.other_notes() > 0;
        let note = incomplete.map(|incomplete| match incomplete.short_note() {
            Some(short) if has_others => short,
            _ => incomplete.note(),
        });
        note.map_or_else(Vec::new, |note| {
            text::wrap(note, columns, layout::MAX_WARNING_ROWS)
        })
    }

    /// Whether `incomplete` is untrue beside what the Local group shows. It is said of an
    /// empty group, so it is left out while the group still reads "Checking…" (the first load
    /// of the devices can take longer than the search) and beside a computer the group lists:
    /// a saved pairing that answered over the local network is listed there, whatever the
    /// search of this network found.
    fn is_contradicted(&self, incomplete: Incomplete) -> bool {
        incomplete.is_about_empty_group()
            && (!self.devices.load.is_loaded || !Sections::of(self).rows(Group::Local).is_empty())
    }

    /// The discovery warnings as the notes show them. The one about remembered LAN entries is
    /// left out while the list shows none: an entry at an address where a saved pairing
    /// answered is not listed, and a warning about rows that are not there reads as a fault.
    /// The list's sentence about a Tailscale program that is not asked is always left out:
    /// cut to a row it would say that a program was found and no more, and the row that
    /// stands for it is shown wherever a list came with it (`State::listed_tailscale`).
    pub fn shown_warnings(&self) -> impl Iterator<Item = &String> {
        let has_remembered = sections::lists_remembered(&self.devices.items);
        let is_shown = move |warning: &&String| {
            let is_in_its_row = unasked_state(warning).is_some();
            !is_in_its_row && (has_remembered || *warning != REMEMBERED_WARNING)
        };
        self.warnings.iter().filter(is_shown)
    }

    /// Tailscale as the device list goes by it, for the list's empty group and the row
    /// under it: that RDX asks no program where the list itself came with that warning,
    /// and the header's check otherwise. The two are read apart, and a reload of the
    /// devices alone brings the list's warning before the check is next made.
    pub fn listed_tailscale(&self) -> TailscaleView {
        let mut warnings = self.warnings.iter();
        let said = warnings.find_map(|warning| unasked_state(warning));
        said.as_ref()
            .map_or(self.tailscale, TailscaleView::from_state)
    }

    /// The last line of the Tailscale group, which says which machines are scanned and how to
    /// change that. It is short enough for the narrowest list. None until the tracked machines
    /// were read, and while they cannot be: a warning says so then.
    pub fn tracking_hint(&self) -> Option<String> {
        if self.tracking.file != TrackedFile::Read {
            return None;
        }
        Some(match self.tracking.tracked.len() {
            0 => "Scanning all · t to choose".into(),
            count => format!("{count} tracked · t to change"),
        })
    }

    /// Works out the listed network computers from what the owner reported. A browse watch also
    /// reports paired hosts that the Devices list already offers as joinable; those are left to
    /// that list, so one computer is not shown twice. The owner's order is arbitrary, so the
    /// rows are sorted to stay put between snapshots.
    pub fn list_nearby(&mut self) {
        let listed: Vec<[u8; 16]> = self
            .devices
            .items
            .iter()
            .filter_map(|device| match &device.lan {
                Some(LanCheck::Reachable { handle, .. }) => Some(*handle),
                _ => None,
            })
            .collect();
        let is_duplicate = |row: &NearbyRow| {
            self.is_lan_browse && row.saved.is_some_and(|saved| listed.contains(&saved))
        };
        let mut rows: Vec<NearbyRow> = self
            .nearby_seen
            .iter()
            .filter(|row| !is_duplicate(row))
            .cloned()
            .collect();
        rows.sort_by(|a, b| nearby_order(a).cmp(&nearby_order(b)));
        // A pairing that answered where it was saved is offered by its own row: the record
        // that did not answer as it is then another way to the same computer, or another
        // computer, and says nothing a person can act on.
        let is_answering =
            |row: &&SilentRow| row.saved.is_some_and(|saved| listed.contains(&saved));
        let silent = self.silent_seen.iter().filter(|row| !is_answering(row));
        let mut silent: Vec<SilentRow> = silent.cloned().collect();
        silent.sort_by(|a, b| silent_order(a).cmp(&silent_order(b)));
        self.nearby = rows;
        self.silent = silent;
    }

    pub fn selected_entry(&self) -> Option<Entry<'_>> {
        Sections::of(self).get(self.devices.selected)
    }

    pub fn selected_key(&self) -> Option<EntryKey> {
        Some(match self.selected_entry()? {
            Entry::Device(device) => EntryKey::Device(device.id.clone()),
            Entry::Nearby(row) => EntryKey::Nearby(row.selection),
            Entry::Silent(row) => EntryKey::Nearby(row.selection),
        })
    }

    /// Moves the cursor to the entry `key` names, if it is still listed, whichever group
    /// lists it now.
    pub fn select_key(&mut self, key: &EntryKey) -> bool {
        let index = Sections::of(self).position(key);
        index.is_some_and(|index| {
            sections::select(self, index);
            true
        })
    }

    /// How many rows the given tab's list shows at the current size. The Devices tab has three
    /// lists of its own (see `sections`), so it has no such number.
    pub fn rows(&self, tab: Tab) -> usize {
        let viewport = layout::viewport(self.size, tab, self.notice_rows());
        viewport.map_or(0, |viewport| usize::from(viewport.height))
    }

    pub fn clamp_cursors(&mut self) {
        let (pairings, doctor) = (self.rows(Tab::Pairings), self.rows(Tab::Doctor));
        sections::settle(self);
        self.pairings
            .cursor
            .clamp(self.pairings.items.len(), pairings);
        self.doctor.cursor.clamp(self.doctor.items.len(), doctor);
    }

    /// The current tab's row count and cursor, for a tab with one list: the Devices tab moves
    /// its cursor through `sections`, and the Host tab has no list.
    pub fn active_list(&mut self) -> Option<(usize, &mut Cursor)> {
        match self.tab {
            Tab::Pairings => Some((self.pairings.items.len(), &mut self.pairings.cursor)),
            Tab::Doctor => Some((self.doctor.items.len(), &mut self.doctor.cursor)),
            Tab::Devices | Tab::Host => None,
        }
    }

    pub fn selected_pairing(&self) -> Option<&PairingRow> {
        self.pairings.items.get(self.pairings.cursor.selected)
    }

    pub fn notify(&mut self, text: impl Into<String>, tone: Tone) {
        let expires = self.now + NOTICE_TTL;
        self.notice = Some(Notice {
            text: text.into(),
            tone,
            expires,
            is_lan_answer: false,
        });
        // A longer notice takes rows from the lists.
        self.clamp_cursors();
    }

    /// The text the notice strip shows now, when no command runs: the last result, then the
    /// reason a session failed. A running command's line is drawn from `running` instead.
    pub fn notice_text(&self) -> Option<&str> {
        if self.running.is_some() {
            return None;
        }
        match (&self.notice, &self.session) {
            (Some(notice), _) => Some(&notice.text),
            (None, Session::Failed { message }) => Some(message),
            (None, _) => None,
        }
    }

    /// Whether the strip ends in the progress line of a join.
    pub fn has_progress_line(&self) -> bool {
        self.clock.progress.as_ref().is_some_and(Progress::is_shown)
    }

    /// The rows a notice, or the note under a running command, may wrap to. The progress line
    /// takes one of the strip's rows, and with it the strip is never taller than a notice may
    /// be by itself: the lists and panes are laid out for that height at the smallest size.
    pub fn notice_room(&self) -> usize {
        let taken = usize::from(self.has_progress_line());
        let beside_running = usize::from(self.running.is_some() && self.has_progress_line());
        layout::MAX_NOTICE_ROWS - taken - beside_running
    }

    /// The rows of the notice strip. A running command's line is one row, and a note under it
    /// as many as the note wraps to; the progress line of a join is one more row under either.
    pub fn notice_rows(&self) -> u16 {
        let room = self.notice_room();
        let wrapped = |text: &str| layout::notice_lines(text, self.size.width, room).len();
        let rows = match &self.running {
            Some(running) => 1 + palette::running_note(&running.label).map_or(0, wrapped),
            None => self.notice_text().map_or(0, wrapped),
        };
        (rows + usize::from(self.has_progress_line())).max(1) as u16
    }

    pub fn record(&mut self, entry: LogEntry) {
        self.log.push_front(entry);
        self.log.truncate(LOG_LIMIT);
    }

    pub fn log_row_count(&self) -> usize {
        let columns = layout::log_columns(self.size);
        self.log.iter().map(|entry| entry.row_count(columns)).sum()
    }

    /// The furthest the log can scroll while still filling its card.
    pub fn max_log_scroll(&self) -> usize {
        self.log_row_count()
            .saturating_sub(layout::log_rows(self.size, self.notice_rows()))
    }

    pub fn selected_device(&self) -> Option<&DeviceRow> {
        match self.selected_entry()? {
            Entry::Device(device) => Some(device),
            Entry::Nearby(_) | Entry::Silent(_) => None,
        }
    }

    /// Leaving drops an open pairing code now rather than with the whole state.
    pub fn quit(&mut self) {
        self.should_quit = true;
        self.overlay = None;
        // Nothing more is asked of another computer's host; a question in flight ends by
        // itself, and its answer is not waited for.
        self.remote_update = None;
    }

    /// True while a command that needed the pairing store runs, or a question to another
    /// computer's host that reads it: discovery stays paused, and nothing else may open the
    /// store or start a viewer that would take it back.
    pub fn is_store_released(&self) -> bool {
        let is_command = self
            .running
            .as_ref()
            .is_some_and(|run| run.reload == Reload::PairingsReleasingStore);
        let is_asking = self
            .remote_update
            .as_ref()
            .is_some_and(super::remote_update::RemoteUpdate::holds_pairings);
        is_command || is_asking
    }

    /// True while leaving has to wait for the session worker: a viewer is, or may be, open, or
    /// the worker may be installing the viewer for listening. Ending the process then would
    /// leave a viewer running or an install half done.
    pub fn has_viewer_work(&self) -> bool {
        self.session.is_active() || self.listen_request.is_some()
    }

    /// True while leaving has to wait: for the session worker, for a host this interface
    /// owns to confirm that it stopped, or for its guest-link host to stop.
    pub fn has_work_to_finish(&self) -> bool {
        self.has_viewer_work() || self.foreground.is_owned() || self.guest.has_work()
    }

    /// Leaves once a quit that began has nothing left to wait for.
    pub fn finish_shutdown(&mut self) {
        if self.is_shutting_down() && !self.has_work_to_finish() {
            self.should_quit = true;
        }
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutdown.is_some()
    }

    pub fn is_quit_armed(&self) -> bool {
        self.quit_armed_at.is_some()
    }
}
