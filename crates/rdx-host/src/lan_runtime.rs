//! LAN hosting of a host that runs, which goes by the saved setting.
//!
//! The owner turns LAN hosting on and off with a saved setting, and a host follows it for as
//! long as it runs, however it was started. The loop that serves connections gives this
//! runtime a turn on every pass. Nothing here holds that loop up: the setting is read, the
//! pairing store opened, the announcement taken back and the report saved beside it.
//!
//! | State | Pairing store | Report |
//! | --- | --- | --- |
//! | off | closed | off, once the setting was read |
//! | opening | being opened | pending |
//! | on | open | on, once the listener is bound to an address on this network |
//! | failed | open only when it was the listener that failed | pending |
//! | closing | open, until what the close started has ended | off |
//!
//! The report says off only once the host went by a setting that is not on, or that gave no
//! answer when it was read: nothing listens on LAN then, and the session that joined there
//! has lost its approval. A command that turned LAN hosting off takes that word for done.
//! Wherever else the host offers no LAN hosting, the report says pending: before the
//! setting was read, before the listener took an address, while the computer has no
//! address on this network for it to take, after a failure, and while a close gives way
//! to a setting that was turned on again.
//!
//! A change of the setting while the store is being opened or closed waits for that to end,
//! so this process never opens the store a second time beside itself. A setting that reads
//! off is gone by at once, and so is a setting file that was read and is wrong (damaged, of
//! another schema, or without the protection it needs), which stays so until the setting
//! is saved again. A read that the system failed, and a read that gives no answer (the
//! file could not be looked for, or the read has gone on for three seconds), turn LAN
//! hosting off as well, and the report says off of that too, but only once three reads in
//! a row have been so: one such read, while the system is busy for a moment, would
//! otherwise close LAN hosting and the pairing code shown with it, and the next read would
//! open both again with a new code. Until then the setting is as it was last read, and a
//! read that does not end counts for each read it holds back, one a second, and no more
//! once it ends. The host says once in its own output how such a run of reads failed, as
//! it keeps LAN hosting on over them and as it goes by them ([`FailureSaid`]). A read that
//! gave no answer has said nothing of the setting, and what it ends with later is not gone
//! by: the file may have been replaced since it began, and the read after it says what the
//! file holds. The line a host prints about the setting it started with, and
//! the pairing code that goes with the LAN hosting it started with, wait for a read that
//! says what the file holds.
//!
//! A Windows host has a rule of its own. It does not say that LAN hosting is off while the
//! listener it closed is still announced on the network: its report says pending until
//! then, the host says so once in its own output, and it asks the system again after each
//! further read of the setting ([`TakingBack`]). The report does not go on saying on
//! either: a command that turns LAN hosting on again takes that word for a host that
//! listens, and this one has stopped. A Windows host used to end when such a close was not
//! confirmed, and no longer does.
//!
//! Windows and Linux hosts have three more that they always had: a listener that failed is
//! started over and listens again when the addresses are next taken
//! ([`LanRuntime::start_over`]), a listener takes no address while the close of one before
//! it is still under way ([`LanRuntime::has_close_under_way`]), and a host that stops waits
//! for every close and counts each one that was not confirmed into how it ended
//! ([`Stopping`]). On Windows that counts an announcement the host gave up asking for,
//! because LAN hosting was turned on again, and one whose try ended without an answer. A
//! Linux host takes an announcement back in the listener's close, as a macOS host does,
//! and says off as soon as that close has begun.
use crate::viewer_name;
#[cfg(not(target_os = "windows"))]
use rdx_control::InvitationRequest;
/// On Windows a host hands its pairing codes only to the command that holds its lease.
#[cfg(target_os = "windows")]
use rdx_control::WindowsInvitationRequest as InvitationRequest;
use rdx_control::{invitation, PairingAvailability, PairingLimit};
#[cfg(target_os = "windows")]
use rdx_session::lan::Announcement;
use rdx_session::{
    access::LanState,
    lan::{
        discovery::PublicationState,
        hosting::{LanHosting, SettingFile},
        ExperimentalLanHost, LanIngress, LanListener, LanListenerError, PairingCode,
        SessionApproval, StartLimit, StoreError,
    },
    HostInstance, Session,
};
use std::{
    future::Future,
    io,
    net::{IpAddr, SocketAddr},
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::{
    task::{JoinError, JoinHandle},
    time::Instant,
};

/// How often the saved setting is read.
const SETTING_READ: Duration = Duration::from_secs(1);

/// How long one read of the setting may take before it counts as a read that gave no answer.
/// This is longer than the time between two reads, so that a read that is only slow, while
/// the system is busy, counts for nothing.
const SETTING_WAIT: Duration = Duration::from_secs(3);

/// How many reads in a row that gave no answer, or that the system failed, it takes before
/// LAN hosting that the setting had on is gone by as off. One such read says nothing of the
/// setting: the system can fail a read while it is busy for a moment. Gone by, it would
/// close LAN hosting and the pairing code shown with it, and the next read would open both
/// again with a new code. A setting that reads off, and a setting file that was read and is
/// wrong, are gone by at once.
const UNREAD_READS: u32 = 3;

/// How long turning LAN hosting on waits for the pairing store.
const OPEN_BUDGET: Duration = Duration::from_secs(15);

/// How long a store that said it was busy is left before it is asked again.
const OPEN_RETRY: Duration = Duration::from_millis(250);

/// How long turning LAN hosting off waits before it closes the store regardless: for the
/// session that joined over LAN to end, for the announcement to be taken back and for the
/// pairing code to be closed.
const CLOSE_WAIT: Duration = Duration::from_secs(12);

/// How long a report that could not be saved waits before it is saved again.
const REPORT_RETRY: Duration = Duration::from_secs(1);

/// What a runtime reads and keeps outside itself. A host uses [`Installed`].
pub(crate) trait Places: Send + Sync + 'static {
    /// One read of the saved setting. This waits for the disk, so it is called away from
    /// the loop.
    fn setting(&self) -> Reading;
    /// Opens the pairing store and waits for it no later than `until`.
    fn open(
        &self,
        until: Instant,
    ) -> impl Future<Output = Result<ExperimentalLanHost, StoreError>> + Send;
    /// Saves where LAN hosting stands in the host right now. Whether it was saved. This
    /// waits for the disk for as long as the save takes, so it is called away from the loop.
    fn report(&self, state: LanState) -> bool;
    /// One try at having the system take back what a closed listener still announces. Gives
    /// the announcement back when the system did not. This waits for the system, so it is
    /// called away from the loop.
    #[cfg(target_os = "windows")]
    fn take_back(&self, announcement: Announcement) -> Result<(), Announcement>;
    /// Lets go of an announcement that the host no longer asks the system to take back.
    /// Whether the system said that nothing of it is announced any more. This waits for the
    /// system, so it is called away from the loop.
    #[cfg(target_os = "windows")]
    fn let_go(&self, announcement: Announcement) -> bool;
}

/// The installed channel's setting, pairing store and host report.
pub(crate) struct Installed {
    instance: HostInstance,
    /// The file that holds the saved setting, once it was found.
    setting: OnceLock<SettingFile>,
}

impl Installed {
    /// For the host with this hosting instance, which its report names.
    pub(crate) fn new(instance: HostInstance) -> Self {
        Self {
            instance,
            setting: OnceLock::new(),
        }
    }
}

impl Places for Installed {
    fn setting(&self) -> Reading {
        // Found once and not at every read: finding the file asks the system for the
        // account's home, and an answer that is slow or missing once would read as LAN
        // hosting turned off. Until it is found, every read looks for it again.
        let file = match self.setting.get() {
            Some(file) => file,
            None => match SettingFile::installed() {
                Ok(file) => self.setting.get_or_init(|| file),
                Err(_) => return Reading::Unanswered,
            },
        };
        Reading::Said(file.read())
    }

    fn open(
        &self,
        until: Instant,
    ) -> impl Future<Output = Result<ExperimentalLanHost, StoreError>> + Send {
        ExperimentalLanHost::open_installed(until)
    }

    fn report(&self, state: LanState) -> bool {
        rdx_session::access::report_lan_hosting(&self.instance, state)
    }

    #[cfg(target_os = "windows")]
    fn take_back(&self, announcement: Announcement) -> Result<(), Announcement> {
        announcement.withdraw()
    }

    #[cfg(target_os = "windows")]
    fn let_go(&self, announcement: Announcement) -> bool {
        announcement.close()
    }
}

/// What a host says once when its listener's announcement is unavailable and nothing says
/// why. Its listener goes on at its LAN addresses, which a viewer can be given.
const UNANNOUNCED: &str =
    "RDX LAN announcements are unavailable. Direct LAN joining remains available.";
/// What it says once when macOS refuses the announcement because it does not allow the host
/// app on the local network: which app, and where to allow it. It says nothing of joining
/// by address then. The listener goes on, but whether macOS lets a device on the network
/// reach an app it does not allow there, or lets that app send to the device, was never
/// seen.
const ANNOUNCEMENT_DENIED: &str = "RDX LAN announcements are unavailable: macOS has not allowed \
    the RDX Host app to use the local network. Allow it in System Settings > Privacy & Security \
    > Local Network.";
const ANNOUNCED_AGAIN: &str = "RDX LAN announcements recovered.";

/// What a host last said of its LAN announcements.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unannounced {
    /// Nothing, or that they are back.
    No,
    /// That they are unavailable, for a reason the system did not give.
    Unavailable,
    /// That macOS does not allow the host app on the local network.
    Denied,
}

impl Unannounced {
    /// What the host has said once it `found` its announcement so, and the line it says
    /// for that now, if any. The refusal is said when it is first found, also after the
    /// line without a reason. After it, a round that fails with no reason given says
    /// nothing more: the registrations are made again every few seconds, and macOS need
    /// not give each round its code.
    fn turned_to(self, found: Self) -> (Self, Option<&'static str>) {
        match (self, found) {
            (Self::No, Self::No) => (Self::No, None),
            (_, Self::No) => (Self::No, Some(ANNOUNCED_AGAIN)),
            (Self::Denied, _) => (Self::Denied, None),
            (_, Self::Denied) => (Self::Denied, Some(ANNOUNCEMENT_DENIED)),
            (Self::Unavailable, Self::Unavailable) => (Self::Unavailable, None),
            (Self::No, Self::Unavailable) => (Self::Unavailable, Some(UNANNOUNCED)),
        }
    }
}

fn pairing_storage_failure(error: StoreError) -> PairingAvailability {
    match error {
        StoreError::Unsupported => PairingAvailability::UnsupportedStorage,
        StoreError::UnsafePath => PairingAvailability::UnsafeStorage,
        StoreError::Corrupt => PairingAvailability::CorruptStorage,
        _ => PairingAvailability::StorageFailed,
    }
}

/// What one read of the saved setting gave.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reading {
    /// What the file says. A file that is wrong, or that the system failed to read, says
    /// that LAN hosting is off.
    Said(LanHosting),
    /// Nothing: the file could not be looked for, or the read did not end in time. The host
    /// has learned nothing of the setting. It keeps the setting as it was last read over
    /// such reads, and over reads that the system failed, until [`UNREAD_READS`] in a row
    /// have been so, and offers no LAN hosting from then on.
    Unanswered,
}

impl Reading {
    /// How the read failed, in a word or two that name no path, or None for a read that
    /// said what the setting is.
    fn failure(self) -> Option<&'static str> {
        match self {
            Self::Said(LanHosting::Enabled | LanHosting::Disabled) => None,
            Self::Said(LanHosting::Unreadable(failure)) => Some(failure.word()),
            Self::Said(LanHosting::Invalid(wrong)) => Some(wrong.word()),
            Self::Unanswered => Some("no answer"),
        }
    }

    /// Whether the read said nothing of the file, so that the read after it may say what
    /// the file holds: it gave no answer, or the system failed it.
    fn says_nothing(self) -> bool {
        matches!(
            self,
            Self::Unanswered | Self::Said(LanHosting::Unreadable(_))
        )
    }
}

/// What a host says in its own output when its first read of the setting gave no answer. A
/// later read may give one, so the line does not say that LAN hosting stays off.
const UNREAD_AT_START: &str = "RDX LAN hosting setting could not be read yet, so LAN hosting \
    is off until it is. Hosting on Tailscale only.";

/// What a host says in its own output about the setting it starts with, as the first read
/// that gave an answer said it.
fn say_at_start(setting: LanHosting) {
    match setting {
        LanHosting::Enabled => (),
        LanHosting::Disabled => eprintln!("RDX LAN hosting is off. Hosting on Tailscale only."),
        LanHosting::Unreadable(_) | LanHosting::Invalid(_) => eprintln!(
            "RDX LAN hosting setting could not be read, so LAN hosting stays off. Hosting on Tailscale only."
        ),
    }
}

/// What a host has said in its own output of the run of failed reads it is in: at most one
/// line that it keeps LAN hosting on over them, and one that LAN hosting is off for them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FailureSaid {
    /// Nothing: the last read said what the setting is.
    Nothing,
    /// That it keeps LAN hosting on over the run.
    Kept,
    /// That LAN hosting is off for it.
    Off,
}

impl FailureSaid {
    /// What the host has said once it took `reading`, which LAN hosting `is_kept` over, and
    /// the line it says for that now, if any. A read that says what the setting is ends the
    /// run. The line names how the read failed and no path.
    fn turned_to(self, reading: Reading, is_kept: bool) -> (Self, Option<String>) {
        let Some(failure) = reading.failure() else {
            return (Self::Nothing, None);
        };
        let (now, what) = if is_kept {
            (Self::Kept, "keeping LAN on")
        } else {
            (Self::Off, "LAN hosting off")
        };
        // LAN hosting is kept over no read once it went by one of the run.
        if self == now || self == Self::Off {
            return (self, None);
        }
        let line = format!("lan hosting setting: read failed ({failure}); {what}");
        (now, Some(line))
    }
}

/// What a read that began at `began` and has just ended with `reading` gave. One that went
/// on for too long gave no answer, whatever it ended with. The loop has counted it so
/// already, and what such a read holds is the file as it was when the read began, which
/// may have been replaced since. Believed, it could turn LAN hosting on again after the
/// owner turned it off and was told so. The time is taken here, where the read ends, and
/// not where the loop comes to it: a loop that was held up says nothing of the read. A
/// read that the loop gave up before it ended here is not gone by either
/// ([`Setting::given_up`]).
fn in_time(began: Instant, reading: Reading) -> Reading {
    if began.elapsed() >= SETTING_WAIT {
        Reading::Unanswered
    } else {
        reading
    }
}

/// How many reads that gave no answer a read that has gone on for `elapsed` counts for:
/// none within [`SETTING_WAIT`], one after it, and one more for each [`SETTING_READ`] after
/// that, for the read that would have been made then. Never more than [`UNREAD_READS`].
fn held_back(elapsed: Duration) -> u32 {
    let Some(over) = elapsed.checked_sub(SETTING_WAIT) else {
        return 0;
    };
    let further = over.as_millis() / SETTING_READ.as_millis();
    u32::try_from(further).map_or(UNREAD_READS, |further| {
        further.saturating_add(1).min(UNREAD_READS)
    })
}

/// The saved setting as the host last read it.
struct Setting {
    /// None until the first read has ended, or has gone on for too long.
    latest: Option<Reading>,
    /// Whether a read has said what the file holds.
    was_said: bool,
    reading: Option<JoinHandle<Reading>>,
    /// How many reads that gave no answer the loop counted the read under way for, once
    /// it found that read still going after [`SETTING_WAIT`] ([`held_back`]). The read
    /// tells its own time where it ends ([`in_time`]), a moment before the loop sees that
    /// it has ended. One that ends just inside its time can therefore be one the loop has
    /// given up already, and what it ends with is not gone by either.
    given_up: u32,
    /// How many reads in a row gave no setting to go by.
    unread: u32,
    /// What the host has said of the run of such reads that it is in.
    failure_said: FailureSaid,
    /// When the read under way, or else the last one, began.
    began: Instant,
}

impl Setting {
    fn new() -> Self {
        Self {
            latest: None,
            was_said: false,
            reading: None,
            given_up: 0,
            unread: 0,
            failure_said: FailureSaid::Nothing,
            began: Instant::now(),
        }
    }

    fn allows_lan(&self) -> bool {
        self.latest == Some(Reading::Said(LanHosting::Enabled))
    }

    /// Whether LAN hosting is still to come as far as the setting goes: it allows LAN, or
    /// its first read has not ended.
    fn may_allow_lan(&self) -> bool {
        self.latest.is_none() || self.allows_lan()
    }

    /// Whether the last read said that LAN hosting is not on. A read that gave no answer
    /// said nothing, though the host offers no LAN hosting after it either.
    fn says_off(&self) -> bool {
        matches!(self.latest, Some(Reading::Said(setting)) if !setting.allows_lan())
    }

    /// Whether a read that began after `since` has ended.
    #[cfg(target_os = "windows")]
    fn has_read_since(&self, since: Instant) -> bool {
        self.reading.is_none() && self.began > since
    }

    /// Takes a read that has ended, and starts the next one when it is due. A read that is
    /// still going leaves the setting as it was last read, until it has gone on for too
    /// long. From then on it counts as a read that gave no answer for each read it holds
    /// back, one a second ([`held_back`]), and once it ends it is counted no more: what it
    /// ends with is not gone by, and the read after it says what the file holds.
    async fn follow<P: Places>(&mut self, places: &Arc<P>) {
        let since_began = Instant::now() - self.began;
        match self.reading.take() {
            Some(read) if read.is_finished() => {
                let reading = read.await.unwrap_or(Reading::Unanswered);
                // A read that the loop gave up was counted for each read it held back.
                if std::mem::take(&mut self.given_up) == 0 {
                    self.take(reading);
                }
            }
            Some(read) => {
                // No second read is started beside one that does not end: each would hold
                // a thread, for as long as whatever holds the first. The one that does
                // not end counts for the reads it holds back instead.
                while self.given_up < held_back(since_began) {
                    self.given_up += 1;
                    self.take(Reading::Unanswered);
                }
                self.reading = Some(read);
            }
            None if since_began >= SETTING_READ || self.latest.is_none() => {
                let places = Arc::clone(places);
                let began = Instant::now();
                self.began = began;
                let read = move || in_time(began, places.setting());
                self.reading = Some(tokio::task::spawn_blocking(read));
            }
            None => {}
        }
    }

    /// Takes what a read gave. One that gave no answer, or that the system failed, leaves
    /// LAN hosting that the setting had on as it is, until [`UNREAD_READS`] reads in a row
    /// have given no setting to go by.
    fn take(&mut self, reading: Reading) {
        self.unread = if reading.failure().is_some() {
            self.unread.saturating_add(1)
        } else {
            0
        };
        let is_kept = reading.says_nothing() && self.allows_lan() && self.unread < UNREAD_READS;
        let (said, line) = self.failure_said.turned_to(reading, is_kept);
        self.failure_said = said;
        if let Some(line) = line {
            eprintln!("{line}");
        }
        if is_kept {
            return;
        }
        match reading {
            Reading::Said(setting) if !self.was_said => {
                self.was_said = true;
                say_at_start(setting);
            }
            Reading::Unanswered if self.latest.is_none() => eprintln!("{UNREAD_AT_START}"),
            _ => (),
        }
        self.latest = Some(reading);
    }
}

/// What the host's report says of LAN hosting, and the save of it that is under way.
struct Reported {
    /// What the saved report says. None when the last save failed or none was made: the
    /// file may say anything then.
    saved: Option<LanState>,
    saving: Option<(LanState, JoinHandle<bool>)>,
    /// No save is started before this, after one that failed.
    not_before: Instant,
}

impl Reported {
    fn new(saved: Option<LanState>) -> Self {
        Self {
            saved,
            saving: None,
            not_before: Instant::now(),
        }
    }

    /// Saves `state` unless the report says so already. One save runs at a time, and it is
    /// waited for however long it takes: what is kept here is the save itself, not a wait
    /// for it that could be given up. So a later save is never overtaken by the one before
    /// it, and a disk that takes no save holds one thread, not one more with every try.
    async fn follow<P: Places>(&mut self, places: &Arc<P>, state: LanState) {
        if let Some((value, save)) = self.saving.take_if(|(_, save)| save.is_finished()) {
            self.saved = save.await.unwrap_or(false).then_some(value);
            if self.saved.is_none() {
                self.not_before = Instant::now() + REPORT_RETRY;
            }
        }
        let is_idle = self.saving.is_none() && Instant::now() >= self.not_before;
        if is_idle && self.saved != Some(state) {
            let places = Arc::clone(places);
            let save = tokio::task::spawn_blocking(move || places.report(state));
            self.saving = Some((state, save));
        }
    }
}

/// The pairing codes this host hands to commands on its own computer.
#[derive(Default)]
struct Invitations {
    /// Whether the first code is spent: it was given out, or a read of the setting has said
    /// since the host started that LAN hosting is not on. The first code goes with the LAN
    /// hosting a host starts with, and the command that started the host asks for it by
    /// itself. LAN hosting that is turned on later hands out no code that way: such a
    /// command is told that nothing changed, and a code goes only to a command that asks
    /// for a new one. A read that gave no answer spends nothing: the LAN hosting that
    /// opens after it is still the one the host started with.
    is_first_spent: bool,
    /// Whether the delivery under way is of a code that was opened for it. Such a code is
    /// closed again when it does not arrive.
    is_code_owned: bool,
    delivery: Option<JoinHandle<io::Result<()>>>,
}

impl Invitations {
    /// Takes a delivery that has ended, and closes the code that did not arrive.
    async fn finish(&mut self, owner: Option<&Arc<ExperimentalLanHost>>) {
        let Some(delivery) = self.delivery.take_if(|delivery| delivery.is_finished()) else {
            return;
        };
        let was_delivered = delivery.await.is_ok_and(|result| result.is_ok());
        if !was_delivered && self.is_code_owned {
            if let Some(owner) = owner {
                let _ = owner.close_invitation().await;
            }
        }
    }

    /// LAN hosting is being turned off, which closes the code that is open. One on its way
    /// is not closed a second time when it does not arrive.
    fn disown(&mut self) {
        self.is_code_owned = false;
    }
}

struct Hosting {
    owner: Arc<ExperimentalLanHost>,
    listener: LanListener,
    /// Whether the listener took the computer's addresses the last time it was asked to.
    /// Only then does the host offer LAN hosting.
    has_refreshed: bool,
}

/// Whether the command that asked may have the host's first pairing code: the one that
/// holds the host's lease, or on macOS and Linux any command where no lease is held. Another
/// command of a Windows background host's account has a renewal only
/// (`rdx_control::invitation::granted`).
fn may_have_first(request: &InvitationRequest) -> bool {
    request.initial_allowed
}

/// What a command asked for a pairing code with. Both go back to it with the code.
struct Asker<'a> {
    instance: &'a HostInstance,
    nonce: &'a str,
}

/// What a command that asked for a pairing code is given.
enum Offer {
    /// No code is opened for it, and it is told that nothing changed.
    Unchanged,
    /// The code that was opened for it.
    Code(invitation::Invitation),
    /// There is no code to give. Its request is dropped, which ends its wait.
    Nothing,
}

impl Hosting {
    /// Whether the host listens on this network: the listener took the computer's
    /// addresses and is bound to one of them. A computer can have none to take: no
    /// network, or an address the listener cannot be bound to. The host listens
    /// nowhere on LAN then and gives no pairing code, so its report must not tell a
    /// command that it listens.
    fn is_listening(&self) -> bool {
        self.has_refreshed && !self.listener.bound_addrs().is_empty()
    }

    /// Puts a listener with no address in the place of the one that listens. Gives the
    /// close of that one.
    fn start_over(&mut self) -> JoinHandle<bool> {
        self.has_refreshed = false;
        let fresh = LanListener::new(Arc::clone(&self.owner));
        std::mem::replace(&mut self.listener, fresh).close()
    }

    /// A new pairing code, and what the command that asked for one is told of it. None
    /// while the host listens on no LAN address to pair on.
    fn invitation(&self, asker: Asker<'_>) -> Option<(PairingCode, invitation::Invitation)> {
        let address = self.listener.bound_addrs().first().copied()?;
        let code = PairingCode::generate().ok()?;
        let invitation = invitation::Invitation {
            instance: asker.instance.clone(),
            nonce: asker.nonce.to_owned(),
            pairing_instance: *self.owner.host_instance(),
            address,
            host_key: self.owner.public_key().to_vec(),
            code: code.expose(|code| *code),
            expires_after_seconds: 120,
        };
        Some((code, invitation))
    }
}

struct Failure {
    availability: PairingAvailability,
    /// The store, when it was the listener that failed: the sessions that joined over LAN
    /// rest on it and go on.
    owner: Option<Arc<ExperimentalLanHost>>,
}

struct Closing {
    owner: Arc<ExperimentalLanHost>,
    listener: Option<JoinHandle<bool>>,
    invitation: JoinHandle<()>,
    until: Instant,
}

impl Closing {
    /// `has_ended` is whether what the store is kept open for besides this has ended: the
    /// session that joined over LAN and, on Windows, a try at taking the announcement back.
    fn is_over(&self, has_ended: bool) -> bool {
        let has_closed = self.invitation.is_finished()
            && self.listener.as_ref().is_none_or(JoinHandle::is_finished);
        (has_ended && has_closed) || Instant::now() >= self.until
    }

    /// Closes the store. A session that still rests on it has lost its approval by then.
    /// Gives the announcement that the listener is taking back, or has taken back.
    fn end(self) -> Option<JoinHandle<bool>> {
        // Past its time, the task that closes the pairing code would go on holding the store.
        self.invitation.abort();
        self.listener
    }
}

/// The announcements that listeners closed by a host that goes on running are taking back.
/// A listener's close gives whether its announcement was taken back. One that was not leaves
/// the host announced on the network after it stopped listening there, which the host's log
/// has to say.
#[derive(Default)]
struct Withdrawals(Vec<JoinHandle<bool>>);

impl Withdrawals {
    /// Takes the ones that have ended. Whether any of them left the host announced.
    async fn finish(&mut self) -> bool {
        let withdrawals = std::mem::take(&mut self.0).into_iter();
        let (ended, going): (Vec<_>, Vec<_>) = withdrawals.partition(JoinHandle::is_finished);
        self.0 = going;
        let mut is_left_announced = false;
        for withdrawal in ended {
            // One that ended without an answer took nothing back that anybody knows of.
            is_left_announced |= !withdrawal.await.unwrap_or(false);
        }
        is_left_announced
    }
}

/// The announcement of the listener that a Windows host closed because the setting says
/// off, until the system has taken it back. A try that the system did not answer in time
/// keeps the announcement, and the next try is made once another read of the setting has
/// ended. Until one succeeds the host does not say that LAN hosting is off: it stopped
/// listening, and a computer on the network is still told that it listens.
///
/// The host gives an announcement up when LAN hosting is turned on again, and when the next
/// listener is closed while the system is still asked about this one: it lets go of it and
/// asks no more. Whether the system took such a one back is kept for a host that stops,
/// which says that its LAN close was confirmed only when every one was.
#[cfg(target_os = "windows")]
struct TakingBack {
    trying: Option<JoinHandle<Result<(), Announcement>>>,
    /// What the last try left announced, and when that try was found to have failed.
    left: Option<(Announcement, Instant)>,
    /// The announcements that were given up and are still being let go of.
    given_up: Withdrawals,
    /// Whether an announcement went without the system's word that it is gone: one that
    /// was given up, or one whose try ended without an answer.
    has_unconfirmed: bool,
    /// Whether a try failed since the listener was closed.
    has_failed: bool,
    /// Whether the first such failure is still to be said in the host's own output.
    is_failure_unsaid: bool,
}

/// One try at taking `announcement` back, made away from the loop.
#[cfg(target_os = "windows")]
fn try_taking_back<P: Places>(
    places: &Arc<P>,
    announcement: Announcement,
) -> JoinHandle<Result<(), Announcement>> {
    let places = Arc::clone(places);
    tokio::task::spawn_blocking(move || places.take_back(announcement))
}

/// Lets go of an announcement that is no longer to be taken back by this host. That waits
/// for the system, so it is done away from the loop. Gives whether the system took it back.
#[cfg(target_os = "windows")]
fn let_go<P: Places>(places: &Arc<P>, announcement: Announcement) -> JoinHandle<bool> {
    let places = Arc::clone(places);
    tokio::task::spawn_blocking(move || places.let_go(announcement))
}

/// Gives up a try that is still under way: what it leaves announced is let go of once the
/// try has ended. Gives whether the system took the announcement back, in the try or after.
#[cfg(target_os = "windows")]
fn let_go_after<P: Places>(
    places: &Arc<P>,
    tried: JoinHandle<Result<(), Announcement>>,
) -> JoinHandle<bool> {
    let places = Arc::clone(places);
    tokio::spawn(async move {
        match tried.await {
            Ok(Ok(())) => true,
            Ok(Err(announcement)) => let_go(&places, announcement).await.unwrap_or(false),
            // The try ended without an answer and took the announcement with it.
            Err(_) => false,
        }
    })
}

#[cfg(target_os = "windows")]
impl TakingBack {
    fn new() -> Self {
        Self {
            trying: None,
            left: None,
            given_up: Withdrawals::default(),
            has_unconfirmed: false,
            has_failed: false,
            is_failure_unsaid: false,
        }
    }

    /// Starts on what a listener that was just closed announces, if anything. What an
    /// earlier close left announced, or still asks the system about, is given up.
    fn begin<P: Places>(&mut self, places: &Arc<P>, announcement: Option<Announcement>) {
        self.give_up(places);
        if let Some(tried) = self.trying.take() {
            self.given_up.0.push(let_go_after(places, tried));
        }
        self.has_failed = false;
        self.trying = announcement.map(|announcement| try_taking_back(places, announcement));
    }

    /// Whether nothing is left to take back, and nothing that was given up is still being
    /// let go of.
    fn is_done(&self) -> bool {
        self.trying.is_none() && self.left.is_none() && self.given_up.0.is_empty()
    }

    fn is_trying(&self) -> bool {
        self.trying.is_some()
    }

    /// Takes the try that has ended. Whether it failed.
    async fn take_try(&mut self) -> bool {
        let Some(tried) = self.trying.take_if(|tried| tried.is_finished()) else {
            return false;
        };
        match tried.await {
            Ok(Ok(())) => false,
            Ok(Err(announcement)) => {
                self.left = Some((announcement, Instant::now()));
                true
            }
            // The try ended without an answer and took the announcement with it, so there
            // is nothing to try again with, and nobody knows whether it was taken back. A
            // host that stops counts it as one that was not.
            Err(_) => {
                self.has_unconfirmed = true;
                true
            }
        }
    }

    /// Takes a try that has ended, and makes the next one once a read of the setting that
    /// began after it has ended. With LAN hosting turned on again the host asks no more:
    /// the listener that opens announces anew, and what the last try left is given up.
    /// What the system has said meanwhile of the ones given up before is taken too.
    async fn follow<P: Places>(&mut self, places: &Arc<P>, setting: &Setting) {
        self.has_unconfirmed |= self.given_up.finish().await;
        let has_failed = self.take_try().await;
        if setting.allows_lan() {
            self.give_up(places);
            return;
        }
        if has_failed {
            self.is_failure_unsaid |= !std::mem::replace(&mut self.has_failed, true);
        }
        let is_due = |left: &mut (Announcement, Instant)| setting.has_read_since(left.1);
        if let Some((announcement, _)) = self.left.take_if(is_due) {
            self.trying = Some(try_taking_back(places, announcement));
        }
    }

    /// Lets go of what the last try left announced, and keeps whether the system took it
    /// back for a host that stops.
    fn give_up<P: Places>(&mut self, places: &Arc<P>) {
        if let Some((announcement, _)) = self.left.take() {
            self.given_up.0.push(let_go(places, announcement));
        }
    }

    /// For a host that stops: ends on the listener that was closed last, and waits for
    /// every announcement that was given up. Whether nothing is left announced.
    async fn finish<P: Places>(mut self, places: Arc<P>) -> bool {
        let mut is_gone = self.finish_try(&places).await && !self.has_unconfirmed;
        for given_up in self.given_up.0 {
            // One that ended without an answer took nothing back that anybody knows of.
            is_gone &= given_up.await.unwrap_or(false);
        }
        is_gone
    }

    /// Waits for the try under way, and makes one more for what the last one left. Whether
    /// nothing is left of what the listener that was closed last announced.
    async fn finish_try<P: Places>(&mut self, places: &Arc<P>) -> bool {
        let left = match self.trying.take() {
            Some(tried) => match tried.await {
                Ok(tried) => tried.err(),
                Err(_) => return false,
            },
            None => self.left.take().map(|(announcement, _)| announcement),
        };
        let Some(announcement) = left else {
            return true;
        };
        match try_taking_back(places, announcement).await {
            Ok(Ok(())) => true,
            Ok(Err(announcement)) => {
                // Let go of beside the stop, which is not confirmed whatever that ends with.
                drop(let_go(places, announcement));
                false
            }
            Err(_) => false,
        }
    }
}

enum State {
    Off,
    Opening(JoinHandle<Result<ExperimentalLanHost, StoreError>>),
    On(Hosting),
    Failed(Failure),
    Closing(Closing),
}

impl State {
    fn owner(&self) -> Option<&Arc<ExperimentalLanHost>> {
        match self {
            Self::On(hosting) => Some(&hosting.owner),
            Self::Failed(failure) => failure.owner.as_ref(),
            Self::Closing(closing) => Some(&closing.owner),
            Self::Off | Self::Opening(_) => None,
        }
    }
}

/// Opens the store within `budget`. A store that is still held, by a save that has not ended
/// or by a command that works on the pairings, is waited for until then, and so is one that
/// is busy: neither says more than that the store is not to be had yet.
///
/// The store is given the whole budget as one time to open by. It asks for what is held
/// every few milliseconds until then, so it has the store as soon as that is let go. Shorter
/// tries of this runtime's own would do worse on a slow disk: the store goes on with an open
/// that was given up on and keeps what it holds until that open has ended, so each try
/// would spend its time waiting behind the one before it. Only a busy store answers at
/// once, and that one is asked again.
async fn open_within<P: Places>(
    places: &P,
    budget: Duration,
) -> Result<ExperimentalLanHost, StoreError> {
    let end = Instant::now() + budget;
    loop {
        match places.open(end).await {
            Err(StoreError::Busy) if Instant::now() + OPEN_RETRY < end => {
                tokio::time::sleep(OPEN_RETRY).await;
            }
            opened => return opened,
        }
    }
}

fn opened(open: Result<Result<ExperimentalLanHost, StoreError>, JoinError>) -> State {
    let failed = |availability| {
        State::Failed(Failure {
            availability,
            owner: None,
        })
    };
    match open {
        Ok(Ok(owner)) => {
            let owner = Arc::new(owner);
            State::On(Hosting {
                listener: LanListener::new(Arc::clone(&owner)),
                owner,
                has_refreshed: false,
            })
        }
        Ok(Err(error)) => failed(pairing_storage_failure(error)),
        // The task that opens the store ended without an answer.
        Err(_) => failed(PairingAvailability::StorageFailed),
    }
}

/// LAN hosting of one running host. See the module.
pub(crate) struct LanRuntime<P: Places> {
    places: Arc<P>,
    state: State,
    setting: Setting,
    report: Reported,
    /// The approval of the desktop session that the loop let in over LAN and that has not
    /// ended. The loop keeps this itself: the code that shares the desktop learns of a
    /// session only once it starts it, which is later than the session was let in.
    desktop: Option<SessionApproval>,
    invitations: Invitations,
    /// What the host last said of its LAN announcements.
    unannounced: Unannounced,
    withdrawals: Withdrawals,
    /// Whether an announcement was not taken back and the loop has not been told yet.
    is_left_announced: bool,
    #[cfg(target_os = "windows")]
    taking_back: TakingBack,
}

impl<P: Places> LanRuntime<P> {
    /// A runtime that hosts nothing yet: its first turns read the setting and open the store,
    /// so the host answers on Tailscale meanwhile. `is_announced` is whether the host's
    /// report was saved as the host started. That report says that LAN hosting is pending.
    /// One that was not saved is saved here, and the save that was not waited for is no
    /// longer written after that.
    pub(crate) fn new(places: P, is_announced: bool) -> Self {
        Self {
            places: Arc::new(places),
            state: State::Off,
            setting: Setting::new(),
            report: Reported::new(is_announced.then_some(LanState::Pending)),
            desktop: None,
            invitations: Invitations::default(),
            unannounced: Unannounced::No,
            withdrawals: Withdrawals::default(),
            is_left_announced: false,
            #[cfg(target_os = "windows")]
            taking_back: TakingBack::new(),
        }
    }

    /// One turn, given on every pass of the loop that serves connections. `is_occupied` is
    /// whether a desktop session is admitted or running. Gives whether the state changed:
    /// what the host listens on may differ then.
    pub(crate) async fn poll(&mut self, is_occupied: bool) -> bool {
        self.setting.follow(&self.places).await;
        if self.setting.says_off() {
            self.invitations.is_first_spent = true;
        }
        self.invitations.finish(self.state.owner()).await;
        if !is_occupied {
            self.desktop = None;
        }
        #[cfg(target_os = "windows")]
        self.taking_back.follow(&self.places, &self.setting).await;
        let mut has_changed = false;
        while self.advance().await {
            has_changed = true;
        }
        self.is_left_announced |= self.withdrawals.finish().await;
        let reported = self.reported();
        self.report.follow(&self.places, reported).await;
        has_changed
    }

    /// Whether, since this was last asked, a listener that was closed could not take its
    /// announcement back: the host does not listen on LAN and is still announced there.
    pub(crate) fn take_left_announced(&mut self) -> bool {
        std::mem::take(&mut self.is_left_announced)
    }

    /// Whether, since this was last asked, the first try failed at taking back the
    /// announcement of a listener that was closed because the setting says off. The host
    /// stopped listening on LAN, is still announced there, and tries again.
    #[cfg(target_os = "windows")]
    pub(crate) fn take_close_failed(&mut self) -> bool {
        std::mem::take(&mut self.taking_back.is_failure_unsaid)
    }

    /// Whether no try at taking an announcement back is under way. The store is closed
    /// only after it, as it is closed only after a listener's close on the other systems.
    #[cfg(target_os = "windows")]
    fn has_tried_taking_back(&self) -> bool {
        !self.taking_back.is_trying()
    }

    /// On these systems the listener's close is the try, and the state that closes waits
    /// for it itself.
    #[cfg(not(target_os = "windows"))]
    fn has_tried_taking_back(&self) -> bool {
        true
    }

    /// Moves the state one step when the setting or what has ended asks for it. Whether it
    /// moved.
    async fn advance(&mut self) -> bool {
        let is_wanted = self.setting.allows_lan();
        let has_ended = self.desktop.is_none() && self.has_tried_taking_back();
        let next = match std::mem::replace(&mut self.state, State::Off) {
            State::Off if is_wanted => self.open(),
            State::Opening(open) if open.is_finished() => opened(open.await),
            State::On(hosting) if !is_wanted => {
                self.close(hosting.owner, Some(hosting.listener)).await
            }
            State::Failed(failure) if !is_wanted => match failure.owner {
                Some(owner) => self.close(owner, None).await,
                None => State::Off,
            },
            State::Closing(closing) if closing.is_over(has_ended) => {
                self.withdrawals.0.extend(closing.end());
                State::Off
            }
            unchanged => {
                self.state = unchanged;
                return false;
            }
        };
        self.state = next;
        true
    }

    fn open(&self) -> State {
        let places = Arc::clone(&self.places);
        State::Opening(tokio::spawn(async move {
            open_within(&*places, OPEN_BUDGET).await
        }))
    }

    /// Turns LAN hosting off. What takes access away comes first and is done before this
    /// returns: nothing more is taken in, and the session that joined over LAN loses its
    /// approval. What waits for the system or the disk goes on beside the loop, and the
    /// store is closed after it.
    async fn close(
        &mut self,
        owner: Arc<ExperimentalLanHost>,
        listener: Option<LanListener>,
    ) -> State {
        let listener = self.close_listener(listener);
        if let Some(desktop) = &self.desktop {
            desktop.withdraw();
        }
        // Said only now that both are done: a command takes the word for a setting that
        // was applied. A Windows host says it only once the announcement is taken back too.
        #[cfg(not(target_os = "windows"))]
        self.report.follow(&self.places, LanState::Off).await;
        self.invitations.disown();
        let store = Arc::clone(&owner);
        let invitation = tokio::spawn(async move {
            // A code that could not be closed is gone with the store, and until then
            // nothing listens for whoever would use it.
            let _ = store.close_invitation().await;
        });
        State::Closing(Closing {
            owner,
            listener,
            invitation,
            until: Instant::now() + CLOSE_WAIT,
        })
    }

    /// Stops the listener from taking anything in, which is done before this returns, and
    /// has its announcement taken back beside the loop. Gives the close that the store
    /// waits for.
    #[cfg(not(target_os = "windows"))]
    fn close_listener(&mut self, listener: Option<LanListener>) -> Option<JoinHandle<bool>> {
        listener.map(LanListener::close)
    }

    /// As on the other systems, but the announcement is kept until the system has taken it
    /// back, however many tries that takes ([`TakingBack`]). The store waits for the first.
    #[cfg(target_os = "windows")]
    fn close_listener(&mut self, listener: Option<LanListener>) -> Option<JoinHandle<bool>> {
        let announcement = listener.and_then(LanListener::close_announced);
        self.taking_back.begin(&self.places, announcement);
        None
    }

    /// What the host's report says of LAN hosting right now. On is said only of a host
    /// that listens on an address of this network. Off is said only of a setting that
    /// the host went by and that was read as not on, or whose read gave no answer: a
    /// host that offers no LAN hosting for any other reason has turned nothing off, and a
    /// session that joined over LAN may be going on in it.
    fn reported(&self) -> LanState {
        let is_setting_off = !self.setting.may_allow_lan();
        match &self.state {
            State::On(hosting) if hosting.is_listening() => LanState::On,
            State::Off | State::Closing(_) if is_setting_off => self.reported_off(),
            _ => LanState::Pending,
        }
    }

    #[cfg(not(target_os = "windows"))]
    fn reported_off(&self) -> LanState {
        LanState::Off
    }

    /// A Windows host says off only once the announcement of the listener it closed is
    /// taken back. Until then its report says pending, whatever it said when the listener
    /// closed. Left at on, it would tell a command that turns LAN hosting on again that the
    /// host listens, before the host has read that setting and while it listens nowhere.
    /// That counts every close that may still have an announcement out, as the hold on
    /// a new listener does: also the close of a listener that failed, lost its
    /// addresses or was started over a moment before the setting was turned off.
    #[cfg(target_os = "windows")]
    fn reported_off(&self) -> LanState {
        if self.has_close_under_way() {
            LanState::Pending
        } else {
            LanState::Off
        }
    }

    /// One fixed word for a log line. A Windows host keeps no such log.
    #[cfg_attr(target_os = "windows", allow(dead_code))]
    pub(crate) fn state_word(&self) -> &'static str {
        match &self.state {
            State::Off => "off",
            State::Opening(_) => "opening",
            State::On(_) => "on",
            State::Failed(_) => "failed",
            State::Closing(_) => "closing",
        }
    }

    /// The open pairing store, for what a host does with it besides listening: a host
    /// that serves `direct` sessions checks its identity against the store's key, and the
    /// host forgets devices in it for `rdx devices forget`.
    pub(crate) fn owner(&self) -> Option<&Arc<ExperimentalLanHost>> {
        self.state.owner()
    }

    /// Whether the host does not know yet if it has a pairing store: the store is being
    /// opened, or the setting that says whether to open it has not been read. A command that
    /// works on the pairings is answered after that, as long as it still waits for its
    /// answer then. Told meanwhile that the host has no store, it would go for the store
    /// itself, beside the host that is opening it.
    pub(crate) fn is_store_pending(&self) -> bool {
        matches!(self.state, State::Opening(_)) || self.setting.latest.is_none()
    }

    /// Takes note of a desktop session that the loop just let in: the name its viewer
    /// reported is kept, and its LAN approval is remembered for as long as the session
    /// lasts. A session over Tailscale has none, and then none is remembered.
    pub(crate) fn admitted(&mut self, session: &Session) {
        viewer_name::keep(self.state.owner(), session);
        self.desktop = session.lan_approval();
    }

    /// Ends the admissions under way, as the loop does when the permissions changed. A
    /// Linux host has no permission that changes while it runs.
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    pub(crate) fn cancel_admissions(&mut self) {
        if let State::On(hosting) = &mut self.state {
            hosting.listener.cancel_admissions();
        }
    }

    /// Whether the system may still be taking back what a listener of this host announced
    /// before the one that is there now: one that failed, lost its addresses or was started
    /// over, or one that the setting closed and whose announcement the host still asks
    /// about or is letting go of. The listener that is there now would announce itself
    /// under the same name, through a publisher of its own that knows nothing of the name
    /// the other one is taking back. The system could refuse the second announcement of a
    /// name, or take it back in the place of the first, and the host would listen where no
    /// viewer finds it. A Windows host always waited for a listener's close to end before
    /// it made the next one. Each close ends within seconds, whatever the system answers.
    #[cfg(target_os = "windows")]
    fn has_close_under_way(&self) -> bool {
        !self.withdrawals.0.is_empty() || !self.taking_back.is_done()
    }

    /// A Linux host always shut the listener that failed down before it made the next one,
    /// and Avahi refuses a second announcement of a name it still holds. It waits for every
    /// close the loop has not seen end: of a listener that failed, lost its addresses or
    /// was started over, and of one that the setting closed and whose close outlasted the
    /// wait for it.
    #[cfg(target_os = "linux")]
    fn has_close_under_way(&self) -> bool {
        !self.withdrawals.0.is_empty()
    }

    /// On macOS a listener takes the addresses beside the close of the one before it, as it
    /// always did.
    #[cfg(target_os = "macos")]
    fn has_close_under_way(&self) -> bool {
        false
    }

    /// Takes the computer's LAN addresses into the listener, leaving out `excluded`, which
    /// the host listens on for Tailscale. A listener that waits for a close from before it
    /// ([`Self::has_close_under_way`]) takes none yet, and the report says pending: the loop
    /// asks again every few seconds. What waits for the system waits away from the loop's
    /// thread ([`LanListener::refresh`]); the loop awaits one refresh at a time.
    pub(crate) async fn refresh(&mut self, excluded: &[IpAddr], port: u16) {
        if self.has_close_under_way() {
            return;
        }
        let State::On(hosting) = &mut self.state else {
            return;
        };
        hosting.has_refreshed = hosting.listener.refresh(excluded, port).await.is_ok();
        if !hosting.has_refreshed {
            // The addresses could not be read, so the listener starts over with none.
            let closed = hosting.start_over();
            self.withdrawals.0.push(closed);
        }
        self.say_announcements();
    }

    /// Starts the listener over with no address after it, or one of its admission workers,
    /// failed. Windows and Linux hosts always went on that way: they listen again when the
    /// addresses are next taken after the close of the listener that failed has ended,
    /// where a macOS host offers no LAN hosting until the setting is turned off and on
    /// ([`Self::fail`]). Whether there was a listener.
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    pub(crate) fn start_over(&mut self) -> bool {
        let State::On(hosting) = &mut self.state else {
            return false;
        };
        let closed = hosting.start_over();
        self.withdrawals.0.push(closed);
        true
    }

    /// Says once in the host's own output that LAN announcements are unavailable, with
    /// the reason where macOS gives one, and once that they are back.
    fn say_announcements(&mut self) {
        let State::On(hosting) = &self.state else {
            return;
        };
        let listener = &hosting.listener;
        if listener.bound_addrs().is_empty() {
            return;
        }
        let found = match listener.publication_state() {
            // Each round of announcing is undecided for a moment, which says nothing.
            PublicationState::Pending => return,
            PublicationState::Available => Unannounced::No,
            PublicationState::Unavailable if listener.is_announcement_denied() => {
                Unannounced::Denied
            }
            PublicationState::Unavailable => Unannounced::Unavailable,
        };
        let (now, line) = self.unannounced.turned_to(found);
        self.unannounced = now;
        if let Some(line) = line {
            eprintln!("{line}");
        }
    }

    /// The LAN addresses the host listens on.
    pub(crate) fn bound_addrs(&self) -> Vec<SocketAddr> {
        match &self.state {
            State::On(hosting) => hosting.listener.bound_addrs(),
            _ => Vec::new(),
        }
    }

    /// What arrives over LAN next. Waits for ever while nothing listens there.
    pub(crate) async fn next(
        &mut self,
        instance: &HostInstance,
    ) -> Result<LanIngress, LanListenerError> {
        match &mut self.state {
            State::On(hosting) => hosting.listener.next(instance).await,
            _ => std::future::pending().await,
        }
    }

    /// Takes what [`Self::next`] failed with. Trouble with one connection ends that
    /// connection alone. A failure of the listener or of the store ends LAN hosting until
    /// the setting is turned off and on again, or the host starts again. The store stays
    /// open, so that the sessions that joined over LAN go on. Whether LAN hosting ended.
    pub(crate) fn fail(&mut self, error: &LanListenerError) -> bool {
        let availability = match error {
            LanListenerError::Ingress(error) => match error.local_storage_failure() {
                Some(error) => pairing_storage_failure(error),
                None => return false,
            },
            LanListenerError::WorkerFailed => PairingAvailability::WorkerFailed,
            LanListenerError::ListenerFailed => PairingAvailability::Unavailable,
        };
        match std::mem::replace(&mut self.state, State::Off) {
            State::On(hosting) => {
                self.withdrawals.0.push(hosting.listener.close());
                let owner = Some(hosting.owner);
                self.state = State::Failed(Failure {
                    availability,
                    owner,
                });
                true
            }
            other => {
                self.state = other;
                false
            }
        }
    }

    /// What a command on this computer is told about pairing with this host.
    pub(crate) async fn pairing(&self) -> PairingAvailability {
        match &self.state {
            State::Failed(failure) => failure.availability,
            State::On(hosting) if !hosting.listener.bound_addrs().is_empty() => {
                if hosting.owner.invitation_available().await {
                    PairingAvailability::Open
                } else {
                    PairingAvailability::Closed
                }
            }
            // LAN hosting is on its way and no code is open. A command that is told
            // "unavailable" by a host that already listens on Tailscale says that this
            // computer has no usable LAN interface, which nothing has shown yet. Nothing
            // has either while the listener waits for a close from before it to end
            // ([`Self::has_close_under_way`]) and has not looked for an address.
            State::Off | State::Opening(_) if self.setting.may_allow_lan() => {
                PairingAvailability::Closed
            }
            State::On(_) if self.has_close_under_way() => PairingAvailability::Closed,
            _ => PairingAvailability::Unavailable,
        }
    }

    /// Why the pairing code this host opened last takes no more starts, which a command on
    /// this computer asks before it would open the next code by itself. Only a host on LAN
    /// has a code to say it of.
    pub(crate) async fn pairing_limit(&self) -> Option<PairingLimit> {
        let State::On(hosting) = &self.state else {
            return None;
        };
        let limit = hosting.owner.invitation_limit().await?;
        Some(match limit {
            StartLimit::Code => PairingLimit::Code,
            StartLimit::Daily => PairingLimit::Daily,
        })
    }

    /// Whether a pairing code is on its way to the command that asked for it.
    pub(crate) fn is_delivering(&self) -> bool {
        self.invitations.delivery.is_some()
    }

    /// Answers a command on this computer that asked for a pairing code, with what
    /// [`Self::offer`] gives it.
    pub(crate) async fn invite(&mut self, request: InvitationRequest) {
        let asker = Asker {
            instance: &request.instance,
            nonce: &request.nonce,
        };
        let offer = self.offer(request.mode, may_have_first(&request), asker);
        let (is_code_owned, delivery) = match offer.await {
            Offer::Unchanged => {
                let unchanged = tokio::task::spawn_blocking(move || request.unchanged());
                (false, unchanged)
            }
            Offer::Code(invitation) => {
                let delivery = tokio::task::spawn_blocking(move || request.deliver(invitation));
                (true, delivery)
            }
            Offer::Nothing => return,
        };
        self.invitations.is_code_owned = is_code_owned;
        self.invitations.delivery = Some(delivery);
    }

    /// Decides what a command that asked for a pairing code is given, and opens the code it
    /// is given. A command that asks for the first code when that is spent, or when it may
    /// not have one, is told that nothing changed. Otherwise a new code is opened for it.
    /// While the host does not listen on LAN there is no code to give.
    async fn offer(
        &mut self,
        mode: invitation::Mode,
        is_initial_allowed: bool,
        asker: Asker<'_>,
    ) -> Offer {
        let is_first = mode == invitation::Mode::Initial;
        if is_first && (self.invitations.is_first_spent || !is_initial_allowed) {
            return Offer::Unchanged;
        }
        let State::On(hosting) = &self.state else {
            return Offer::Nothing;
        };
        let Some((code, invitation)) = hosting.invitation(asker) else {
            return Offer::Nothing;
        };
        if hosting.owner.open_invitation(code).await.is_err() {
            return Offer::Nothing;
        }
        self.invitations.is_first_spent = true;
        Offer::Code(invitation)
    }

    /// Closes the pairing code that is open, for a host that prepares to restart. Only a
    /// macOS host restarts itself.
    #[cfg(target_os = "macos")]
    pub(crate) async fn close_invitation(&self) {
        if let Some(owner) = self.state.owner() {
            let _ = owner.close_invitation().await;
        }
    }

    /// Ends LAN hosting for a host that stops: nothing is taken in from here on. The store
    /// stays open until the host has closed it through [`Stopping`], for the session that
    /// rests on it.
    pub(crate) fn stop(self) -> Stopping {
        let mut opening = None;
        let (owner, listener) = match self.state {
            State::On(hosting) => (Some(hosting.owner), Some(close_to_stop(hosting.listener))),
            State::Failed(failure) => (failure.owner, None),
            State::Closing(closing) => (Some(closing.owner), closing.listener),
            State::Opening(open) => {
                // A store that opens after this is closed again by nobody else.
                open.abort();
                opening = Some(open);
                (None, None)
            }
            State::Off => (None, None),
        };
        Stopping {
            owner,
            listener,
            delivery: self.invitations.delivery,
            opening,
            #[cfg(any(target_os = "windows", target_os = "linux"))]
            withdrawals: self.withdrawals.0,
            #[cfg(target_os = "windows")]
            taken_back: tokio::spawn(self.taking_back.finish(self.places)),
        }
    }
}

/// Closes the listener of a host that stops, beside the loop.
#[cfg(target_os = "macos")]
fn close_to_stop(listener: LanListener) -> JoinHandle<bool> {
    listener.close()
}

/// A Windows or Linux host that stops also waits for the admissions that were under way to
/// end, as it always did, and its close says whether they did.
#[cfg(any(target_os = "windows", target_os = "linux"))]
fn close_to_stop(listener: LanListener) -> JoinHandle<bool> {
    tokio::spawn(listener.shutdown())
}

/// What is left of LAN hosting in a host that stops.
pub(crate) struct Stopping {
    owner: Option<Arc<ExperimentalLanHost>>,
    listener: Option<JoinHandle<bool>>,
    delivery: Option<JoinHandle<io::Result<()>>>,
    /// The store that was being opened, which was told to end. Only a Windows or Linux
    /// host waits for it.
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    opening: Option<JoinHandle<Result<ExperimentalLanHost, StoreError>>>,
    /// The closes of listeners that failed, lost their addresses or were started over
    /// before the stop, and that the loop had not seen end, and on Linux also the close of
    /// the listener that the setting closed. Each gives whether its announcement was taken
    /// back.
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    withdrawals: Vec<JoinHandle<bool>>,
    /// Whether nothing is left of the announcements that closes before the stop left: the
    /// try that was under way, one more for what it left, and every announcement that the
    /// host gave up asking for ([`TakingBack::finish`]).
    #[cfg(target_os = "windows")]
    taken_back: JoinHandle<bool>,
}

/// A Windows or Linux host that stops confirms each part of the close by itself, in the
/// order it always closed in, and ends as failed when one was not confirmed.
#[cfg(any(target_os = "windows", target_os = "linux"))]
impl Stopping {
    /// Waits for the store that was being opened, for the listener's close, for the closes
    /// of the listeners that were given up before the stop, and, on Windows, for the
    /// announcements that a setting turned off left. Whether nothing is left listening or
    /// announced.
    pub(crate) async fn listener_closed(&mut self) -> bool {
        if let Some(opening) = self.opening.take() {
            // Told to end, it ends at once, and a store it had opened closes with it.
            let _ = opening.await;
        }
        let mut is_closed = match self.listener.take() {
            Some(listener) => listener.await.unwrap_or(false),
            None => true,
        };
        for withdrawal in std::mem::take(&mut self.withdrawals) {
            // One that ended without an answer took nothing back that anybody knows of.
            is_closed &= withdrawal.await.unwrap_or(false);
        }
        #[cfg(target_os = "windows")]
        {
            is_closed &= (&mut self.taken_back).await.unwrap_or(false);
        }
        is_closed
    }

    /// Waits no longer than `limit` for the pairing code on its way. Whether it got there
    /// or was given up.
    pub(crate) async fn delivery_drained(&mut self, limit: Duration) -> bool {
        match self.delivery.take() {
            Some(delivery) => tokio::time::timeout(limit, delivery)
                .await
                .is_ok_and(|joined| joined.is_ok()),
            None => true,
        }
    }

    /// Closes the pairing code and then the store, once the host has ended its desktop
    /// session. Whether the code was closed.
    pub(crate) async fn close(self) -> bool {
        match &self.owner {
            Some(owner) => owner.close_invitation().await.is_ok(),
            None => true,
        }
    }
}

#[cfg(target_os = "macos")]
impl Stopping {
    /// Closes the pairing code, waits for the code on its way and for the announcement to
    /// be taken back, and closes the store once no desktop session is left: one that joined
    /// over LAN rests on the store until it has ended.
    pub(crate) async fn finish(self, is_occupied: impl Fn() -> bool) {
        if let Some(owner) = &self.owner {
            let _ = owner.close_invitation().await;
        }
        if let Some(delivery) = self.delivery {
            let _ = delivery.await;
        }
        if let Some(listener) = self.listener {
            let _ = listener.await;
        }
        while is_occupied() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use rdx_control::invitation::Mode;
    use rdx_session::{
        access::AccessEnd,
        lan::{
            hosting::{Invalidity, ReadFailure},
            ExperimentalLanHelper, ExperimentalStoreChannel, LanIngressError,
        },
        peer_name::Sharing,
        AuthenticatedIntent, Error,
    };
    use std::{
        collections::VecDeque,
        path::{Path, PathBuf},
        sync::{
            atomic::{AtomicUsize, Ordering},
            mpsc, Mutex, PoisonError,
        },
    };

    pub(crate) const DEVELOPMENT: ExperimentalStoreChannel = ExperimentalStoreChannel::Development;

    /// Held by one test at a time. The pairing store lets four owners into a process, and a
    /// test that found none free would fail for that alone.
    pub(crate) static STORES: Mutex<()> = Mutex::new(());

    /// What a read of the setting does.
    #[derive(Clone)]
    enum Read {
        Says(LanHosting),
        /// Ends without an answer.
        Fails,
        /// Does not end before the test lets go of the other end, and then says that LAN
        /// hosting is on.
        Waits(Arc<Mutex<mpsc::Receiver<()>>>),
    }

    /// A host's places for one test: a pairing store of the test's own, a setting the test
    /// says, and a report the test reads.
    struct Temporary {
        store: PathBuf,
        read: Mutex<Read>,
        /// What the next reads do, one each, before they go back to `read`.
        next_reads: Mutex<VecDeque<Read>>,
        reads: AtomicUsize,
        opens: AtomicUsize,
        /// How many of the next opens find the store busy.
        busy_opens: AtomicUsize,
        /// How long the disk takes over an open once it has the store.
        slow_open: Mutex<Duration>,
        /// What the report was saved as, in order.
        reports: Mutex<Vec<LanState>>,
        /// How many saves of the report were started.
        saves: AtomicUsize,
        /// How many of the next saves of the report fail.
        failing_saves: AtomicUsize,
        /// What the next save of the report waits for, until the test lets go of the other
        /// end.
        held_save: Mutex<Option<mpsc::Receiver<()>>>,
        /// How many of the next tries at taking an announcement back the system does not
        /// answer in time.
        #[cfg(target_os = "windows")]
        failing_withdrawals: AtomicUsize,
        /// How many of the next such tries end without an answer, and take the announcement
        /// with them.
        #[cfg(target_os = "windows")]
        lost_withdrawals: AtomicUsize,
        /// What the next such try waits for, until the test lets go of the other end. The
        /// system has not answered it then either.
        #[cfg(target_os = "windows")]
        held_withdrawal: Mutex<Option<mpsc::Receiver<()>>>,
        /// What the host waits for when it next lets go of an announcement it gave up: the
        /// test sends whether the system took that one back.
        #[cfg(target_os = "windows")]
        held_close: Mutex<Option<mpsc::Receiver<bool>>>,
    }

    impl Temporary {
        fn store(&self) -> PathBuf {
            self.store.clone()
        }

        /// Where the store of a viewer that joins this host is.
        fn viewer_store(&self) -> PathBuf {
            self.store.with_extension("viewer")
        }

        fn say(&self, setting: LanHosting) {
            self.read(Read::Says(setting));
        }

        fn read(&self, read: Read) {
            *self.read.lock().unwrap() = read;
        }

        fn reports(&self) -> Vec<LanState> {
            self.reports.lock().unwrap().clone()
        }

        /// Whether the saved report says `state`. A state that lasted no longer than the
        /// save before it may never have been saved, so most tests ask only this.
        fn says(&self, state: LanState) -> bool {
            self.reports().last() == Some(&state)
        }
    }

    /// Takes one from a count of things that a test said are still to happen. Whether one
    /// was left to take.
    fn take_one(left: &AtomicUsize) -> bool {
        // Written out, and not with the one call that does it: current stable Rust has
        // deprecated that call under its old name, and the oldest Rust this builds with
        // does not have the new one.
        let order = Ordering::SeqCst;
        let mut count = left.load(order);
        while let Some(fewer) = count.checked_sub(1) {
            match left.compare_exchange(count, fewer, order, order) {
                Ok(_) => return true,
                Err(now) => count = now,
            }
        }
        false
    }

    impl Places for Arc<Temporary> {
        fn setting(&self) -> Reading {
            self.reads.fetch_add(1, Ordering::SeqCst);
            let next = self.next_reads.lock().unwrap().pop_front();
            let read = next.unwrap_or_else(|| self.read.lock().unwrap().clone());
            match read {
                Read::Says(setting) => Reading::Said(setting),
                Read::Fails => panic!("the read of the setting failed"),
                Read::Waits(held) => {
                    let _ = held.lock().unwrap().recv();
                    Reading::Said(LanHosting::Enabled)
                }
            }
        }

        fn open(
            &self,
            until: Instant,
        ) -> impl Future<Output = Result<ExperimentalLanHost, StoreError>> + Send {
            self.opens.fetch_add(1, Ordering::SeqCst);
            let is_busy = take_one(&self.busy_opens);
            let (store, slow) = (self.store(), *self.slow_open.lock().unwrap());
            async move {
                if is_busy {
                    return Err(StoreError::Busy);
                }
                let opened = ExperimentalLanHost::open(store, DEVELOPMENT, until).await?;
                // The disk is at it for this long, and whoever asked waits until `until`.
                let done = Instant::now() + slow;
                tokio::time::sleep_until(done.min(until)).await;
                if done > until {
                    return Err(StoreError::Timeout);
                }
                Ok(opened)
            }
        }

        fn report(&self, state: LanState) -> bool {
            self.saves.fetch_add(1, Ordering::SeqCst);
            let held = self.held_save.lock().unwrap().take();
            if let Some(held) = held {
                let _ = held.recv();
            }
            let is_saved = !take_one(&self.failing_saves);
            if is_saved {
                self.reports.lock().unwrap().push(state);
            }
            is_saved
        }

        #[cfg(target_os = "windows")]
        fn take_back(&self, announcement: Announcement) -> Result<(), Announcement> {
            let held = self.held_withdrawal.lock().unwrap().take();
            if let Some(held) = held {
                let _ = held.recv();
                return Err(announcement);
            }
            if take_one(&self.failing_withdrawals) {
                return Err(announcement);
            }
            if take_one(&self.lost_withdrawals) {
                panic!("the try at taking the announcement back failed");
            }
            announcement.withdraw()
        }

        #[cfg(target_os = "windows")]
        fn let_go(&self, announcement: Announcement) -> bool {
            let held = self.held_close.lock().unwrap().take();
            match held {
                // A test that went away without an answer has the system give none.
                Some(held) => held.recv().unwrap_or(false),
                None => announcement.close(),
            }
        }
    }

    #[cfg(unix)]
    pub(crate) fn create_private(directory: &Path) {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(directory)
            .unwrap();
    }

    /// On Windows the store takes a directory only under its own protection: this account
    /// owns it, and nobody but it, the system and the administrators is let in. Nothing
    /// outside the session crate makes such a directory, so the system's own shell does,
    /// with the same protection on every directory above it that is still missing.
    #[cfg(windows)]
    pub(crate) fn create_private(directory: &Path) {
        const MAKE: &str = "$sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value; \
            $rule = New-Object Security.AccessControl.DirectorySecurity; \
            $rule.SetSecurityDescriptorSddlForm(\"O:${sid}D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;${sid})\"); \
            [IO.Directory]::CreateDirectory($env:RDX_TEST_DIRECTORY, $rule) | Out-Null";
        let made = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", MAKE])
            .env("RDX_TEST_DIRECTORY", directory)
            .status();
        assert!(made.is_ok_and(|status| status.success()));
    }

    /// A new store for one test, and what to remove when the test ends. It goes under
    /// `RDX_LAN_TEST_ROOT` where a run names one: on Linux the store is taken only on some
    /// file systems, and `/tmp` is often on another.
    #[cfg(unix)]
    pub(crate) fn new_store(name: &str) -> (PathBuf, Vec<PathBuf>) {
        // A store is taken only right below a directory that is the system's or its user's.
        let shared = if cfg!(target_os = "macos") {
            "/private/tmp"
        } else {
            "/tmp"
        };
        let root =
            std::env::var_os("RDX_LAN_TEST_ROOT").map_or_else(|| shared.into(), PathBuf::from);
        let store = root.join(name);
        create_private(&store);
        let viewer = store.with_extension("viewer");
        (store.clone(), vec![store, viewer])
    }

    #[cfg(windows)]
    pub(crate) fn new_store(name: &str) -> (PathBuf, Vec<PathBuf>) {
        // A store is taken only with the two directories above it protected as it is.
        let own = std::env::temp_dir().join(name);
        std::fs::create_dir(&own).unwrap();
        let store = own.join("RDX").join("development").join("LAN");
        create_private(&store);
        (store, vec![own])
    }

    /// Removes a test's stores when the test ends, however it ends.
    pub(crate) struct Removed(pub(crate) Vec<PathBuf>);
    impl Drop for Removed {
        fn drop(&mut self) {
            // Not every test makes the viewer's store. One that was just closed lets go of
            // its files a moment later.
            let is_gone =
                |owned: &PathBuf| std::fs::remove_dir_all(owned).is_ok() || !owned.exists();
            let until = std::time::Instant::now() + Duration::from_secs(5);
            while !self.0.iter().all(is_gone) && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_millis(20));
            }
            // A panic here while a failed test unwinds would abort the whole run.
            if !std::thread::panicking() {
                let is_left = self.0.iter().any(|owned| owned.exists());
                assert!(!is_left, "could not remove a store of the test's own");
            }
        }
    }

    /// Runs one test on a loop of its own, with places whose saved setting is `setting`.
    fn run<T: Future<Output = ()>>(setting: LanHosting, test: impl FnOnce(Arc<Temporary>) -> T) {
        let _one_at_a_time = STORES.lock().unwrap_or_else(PoisonError::into_inner);
        let name = format!("rdx-host-lan-{}", &rdx_control::nonce().unwrap()[..24]);
        let (store, owned) = new_store(&name);
        let _removed = Removed(owned);
        let places = Arc::new(Temporary {
            store,
            read: Mutex::new(Read::Says(setting)),
            next_reads: Mutex::new(VecDeque::new()),
            reads: AtomicUsize::new(0),
            opens: AtomicUsize::new(0),
            busy_opens: AtomicUsize::new(0),
            slow_open: Mutex::new(Duration::ZERO),
            reports: Mutex::new(Vec::new()),
            saves: AtomicUsize::new(0),
            failing_saves: AtomicUsize::new(0),
            held_save: Mutex::new(None),
            #[cfg(target_os = "windows")]
            failing_withdrawals: AtomicUsize::new(0),
            #[cfg(target_os = "windows")]
            lost_withdrawals: AtomicUsize::new(0),
            #[cfg(target_os = "windows")]
            held_withdrawal: Mutex::new(None),
            #[cfg(target_os = "windows")]
            held_close: Mutex::new(None),
        });
        // Dropped before the stores are removed, which ends what the test left running.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(test(places));
    }

    type Runtime = LanRuntime<Arc<Temporary>>;

    pub(crate) fn soon() -> Instant {
        Instant::now() + Duration::from_secs(10)
    }

    fn is(word: &'static str) -> impl Fn(&Runtime) -> bool {
        move |lan| lan.state_word() == word
    }

    /// Gives the runtime turns the way the loop does until `is_there`, and gives the states
    /// it was in after each turn. A turn that holds the loop up, or a state that never
    /// comes, fails the test.
    async fn turns(
        lan: &mut Runtime,
        is_occupied: bool,
        is_there: impl Fn(&Runtime) -> bool,
    ) -> Vec<&'static str> {
        let mut seen = Vec::new();
        let given = async {
            loop {
                lan.poll(is_occupied).await;
                if seen.last() != Some(&lan.state_word()) {
                    seen.push(lan.state_word());
                }
                if is_there(lan) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let has_arrived = tokio::time::timeout(Duration::from_secs(10), given)
            .await
            .is_ok();
        assert!(has_arrived, "stayed {} after {seen:?}", lan.state_word());
        seen
    }

    /// Takes the addresses as the loop does, with every address of this computer left out:
    /// no test listens on the network it runs in, or announces anything to it. So the
    /// host of a test is one without an address on this network, and never says that it
    /// listens there.
    async fn refresh(lan: &mut Runtime) {
        let own = rdx_session::lan::local_addresses().unwrap();
        lan.refresh(&own, rdx_session::PUBLIC_PORT).await;
    }

    /// Gives the runtime turns for a while, as the loop does, for a test that says what
    /// has not happened by then.
    async fn some_turns(lan: &mut Runtime, is_occupied: bool) {
        for _ in 0..20 {
            lan.poll(is_occupied).await;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// What a command is given that asks for a pairing code with `mode` and may have the
    /// host's first one, in a word.
    async fn asked(lan: &mut Runtime, mode: Mode) -> &'static str {
        let instance: HostInstance = "a".repeat(64).parse().unwrap();
        let asker = Asker {
            instance: &instance,
            nonce: "synthetic",
        };
        match lan.offer(mode, true, asker).await {
            Offer::Unchanged => "unchanged",
            Offer::Code(_) => "code",
            Offer::Nothing => "nothing",
        }
    }

    /// Whether the store is closed: whoever opens it next is not kept waiting.
    async fn is_store_free(places: &Temporary) -> bool {
        let until = Instant::now() + Duration::from_secs(2);
        ExperimentalLanHost::open(places.store(), DEVELOPMENT, until)
            .await
            .is_ok()
    }

    #[test]
    fn lan_hosting_goes_on_and_off_with_the_saved_setting_and_the_report_says_which() {
        run(LanHosting::Disabled, |places| async move {
            let mut lan = LanRuntime::new(Arc::clone(&places), true);
            // Until the setting was read, the host may still be about to open the store.
            assert!(lan.is_store_pending());
            turns(&mut lan, false, |lan| !lan.is_store_pending()).await;
            assert_eq!(lan.state_word(), "off");
            assert_eq!(places.opens.load(Ordering::SeqCst), 0);
            assert_eq!(lan.pairing().await, PairingAvailability::Unavailable);
            assert_eq!(asked(&mut lan, Mode::Renew).await, "nothing");
            // The host read that LAN hosting is off and had nothing to close: it says so.
            turns(&mut lan, false, |_| places.says(LanState::Off)).await;
            assert_eq!(places.reports(), [LanState::Off]);

            places.say(LanHosting::Enabled);
            turns(&mut lan, false, is("on")).await;
            // Turned on by a switch, which hands out no code by itself: the command that
            // asks for the host's first code is told that nothing changed. One that asks
            // for a new code is not told so. It is given one where the host listens on a
            // LAN address, which no test does.
            assert_eq!(asked(&mut lan, Mode::Initial).await, "unchanged");
            assert_eq!(asked(&mut lan, Mode::Renew).await, "nothing");
            // Open, but the listener has taken no address yet: the report says neither on
            // nor, any longer, off.
            turns(&mut lan, false, |_| places.says(LanState::Pending)).await;
            // The listener takes the computer's addresses and is left with none to listen
            // on. The host does not say that it listens: a command would tell its user
            // so, and that a pairing code is to be had.
            refresh(&mut lan).await;
            some_turns(&mut lan, false).await;
            assert_eq!(lan.pairing().await, PairingAvailability::Unavailable);
            assert_eq!(places.reports(), [LanState::Off, LanState::Pending]);

            // The host is occupied by a desktop session that did not join over LAN. Nothing
            // of it is on record here, so nothing waits for it.
            places.say(LanHosting::Disabled);
            let seen = turns(&mut lan, true, is("off")).await;
            assert_eq!(seen, ["on", "closing", "off"]);
            turns(&mut lan, true, |_| places.says(LanState::Off)).await;
            assert!(is_store_free(&places).await);
            // The listener that was closed left nothing announced.
            assert!(!lan.take_left_announced());

            // The loop goes on taking the computer's addresses every few seconds, as it does
            // for Tailscale. With LAN hosting off that opens nothing.
            let opened = places.opens.load(Ordering::SeqCst);
            for _ in 0..3 {
                refresh(&mut lan).await;
                lan.poll(true).await;
            }
            assert_eq!(lan.state_word(), "off");
            assert_eq!(places.opens.load(Ordering::SeqCst), opened);
            assert!(is_store_free(&places).await);
            // Turned on again, the store is opened once more and the host no longer says
            // that LAN hosting is off.
            places.say(LanHosting::Enabled);
            turns(&mut lan, true, is("on")).await;
            turns(&mut lan, true, |_| places.says(LanState::Pending)).await;
            assert_eq!(places.opens.load(Ordering::SeqCst), opened + 1);
        });
    }

    #[test]
    fn a_store_that_is_still_held_is_opened_once_it_is_let_go() {
        run(LanHosting::Enabled, |places| async move {
            let held = ExperimentalLanHost::open(places.store(), DEVELOPMENT, soon()).await;
            let mut lan = LanRuntime::new(Arc::clone(&places), true);
            let is_asked = |_: &Runtime| places.opens.load(Ordering::SeqCst) == 1;
            turns(&mut lan, false, is_asked).await;
            // Asked for, the store neither opens beside the one that holds it nor fails.
            for _ in 0..20 {
                lan.poll(false).await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert_eq!(lan.state_word(), "opening");
            // Not "unavailable", which commands take for a computer without a LAN interface.
            assert_eq!(lan.pairing().await, PairingAvailability::Closed);
            // A command that works on the pairings is not told yet that the host has no
            // store: it would open the store itself, beside the host.
            assert!(lan.is_store_pending());
            drop(held.unwrap());
            turns(&mut lan, false, is("on")).await;
            assert!(!lan.is_store_pending());
            // LAN hosting the host started with: the command that started the host is not
            // told that nothing changed when it asks for the first code. It is given that
            // code where the host listens on a LAN address, which no test does.
            assert_eq!(asked(&mut lan, Mode::Initial).await, "nothing");
        });
    }

    /// A store goes on with an open that whoever asked has given up on, and keeps what it
    /// holds until that open has ended. Asked again meanwhile, it waits behind itself, so
    /// on a slow disk every open that was cut short would cost the next one its time.
    #[test]
    fn a_store_that_takes_long_to_open_is_waited_for_and_not_asked_for_again() {
        run(LanHosting::Enabled, |places| async move {
            *places.slow_open.lock().unwrap() = Duration::from_millis(1200);
            let mut lan = LanRuntime::new(Arc::clone(&places), true);
            turns(&mut lan, false, is("on")).await;
            assert_eq!(places.opens.load(Ordering::SeqCst), 1);
        });
    }

    #[test]
    fn a_busy_store_is_asked_again_until_it_opens_or_the_time_for_it_is_over() {
        run(LanHosting::Enabled, |places| async move {
            // Busy for longer than the store is waited for: that is what the wait ends with.
            places.busy_opens.store(usize::MAX, Ordering::SeqCst);
            let waited = open_within(&places, OPEN_RETRY * 2);
            let opened = tokio::time::timeout(Duration::from_secs(5), waited).await;
            let opened = opened.expect("a busy store was asked without end");
            assert!(matches!(opened, Err(StoreError::Busy)));
            assert!(places.opens.load(Ordering::SeqCst) > 1, "it was asked once");

            // Busy twice, and free after that.
            places.busy_opens.store(2, Ordering::SeqCst);
            let mut lan = LanRuntime::new(Arc::clone(&places), true);
            turns(&mut lan, false, is("on")).await;
        });
    }

    #[test]
    fn a_setting_that_changes_while_the_store_is_being_opened_is_applied_after_it() {
        run(LanHosting::Enabled, |places| async move {
            let held = ExperimentalLanHost::open(places.store(), DEVELOPMENT, soon()).await;
            let mut lan = LanRuntime::new(Arc::clone(&places), true);
            turns(&mut lan, false, is("opening")).await;
            places.say(LanHosting::Disabled);
            turns(&mut lan, false, |lan| !lan.setting.allows_lan()).await;
            assert_eq!(lan.state_word(), "opening");
            // The host has not gone by the setting yet, and its report does not say off: a
            // command that just turned LAN hosting off would take that word for done.
            assert!(places.reports().is_empty());
            drop(held.unwrap());
            // The store that was asked for is opened, and only then closed again.
            let seen = turns(&mut lan, false, is("off")).await;
            assert_eq!(seen, ["opening", "closing", "off"]);
            assert!(is_store_free(&places).await);
            turns(&mut lan, false, |_| places.says(LanState::Off)).await;
            assert_eq!(places.reports(), [LanState::Off]);
        });
    }

    /// Takes what connects to `socket` the way a host's listener does, until a viewer asks
    /// for the desktop, and lets that viewer in to a `direct` session, the only kind a host
    /// runs.
    async fn let_in(host: &ExperimentalLanHost, socket: &tokio::net::TcpListener) -> Session {
        let instance: HostInstance = "a".repeat(64).parse().unwrap();
        loop {
            let (connection, _) = socket.accept().await.unwrap();
            let ingress = host.ingress(connection, &instance, soon()).await;
            if let Ok(LanIngress::AuthenticatedIntent(AuthenticatedIntent::Desktop(asked))) =
                ingress
            {
                let features = rdx_session::Features::default();
                let service = rdx_session::DesktopService::with_direct(features);
                return asked.desktop(&service).await.unwrap();
            }
        }
    }

    /// A viewer's saved pairing with `host`, and the desktop session it joins with over
    /// LAN: the host's end, the viewer's end, and the viewer's own store, which its end
    /// rests on.
    async fn joined(
        host: &ExperimentalLanHost,
        viewer_store: PathBuf,
    ) -> (Session, Session, ExperimentalLanHelper) {
        create_private(&viewer_store);
        let socket = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await;
        let socket = socket.unwrap();
        let route = socket.local_addr().unwrap();
        let code = PairingCode::generate().unwrap();
        let typed = PairingCode::parse(&code.expose(|code| *code)).unwrap();
        host.open_invitation(code).await.unwrap();
        let viewer = ExperimentalLanHelper::open(viewer_store, DEVELOPMENT, soon()).await;
        let viewer = viewer.unwrap();
        let joining = async {
            let paired = viewer.pair(route, typed, soon()).await.unwrap();
            let sharing = Sharing::Unavailable;
            let handle = paired.handle();
            let direct = rdx_session::DesktopRequest {
                transport: rdx_session::Transport::Direct,
                ..rdx_session::DesktopRequest::default()
            };
            let joining =
                viewer.connect_desktop_with(handle, route, None, &sharing, direct, soon());
            joining.await.unwrap()
        };
        let (host_end, viewer_end) = tokio::join!(let_in(host, &socket), joining);
        (host_end, viewer_end, viewer)
    }

    #[test]
    fn turning_lan_hosting_off_ends_the_session_that_joined_over_lan_before_the_store_closes() {
        run(LanHosting::Enabled, |places| async move {
            let mut lan = LanRuntime::new(Arc::clone(&places), true);
            turns(&mut lan, false, is("on")).await;
            refresh(&mut lan).await;
            let host = Arc::clone(lan.owner().unwrap());
            let (mut session, _viewer_end, _viewer) = joined(&host, places.viewer_store()).await;
            drop(host);
            lan.admitted(&session);

            places.say(LanHosting::Disabled);
            turns(&mut lan, true, is("closing")).await;
            let received = session.receive(Duration::from_secs(5)).await;
            assert!(matches!(received, Err(Error::Unauthorized)));
            assert_eq!(session.access_end(), Some(AccessEnd::LanHostingOff));
            turns(&mut lan, true, |_| places.says(LanState::Off)).await;

            // Turned on again before the session has been taken down: that waits too, and
            // the host no longer says that LAN hosting is off.
            places.say(LanHosting::Enabled);
            turns(&mut lan, true, |_| places.says(LanState::Pending)).await;
            assert_eq!(lan.state_word(), "closing");
            drop(session);
            turns(&mut lan, false, is("on")).await;
        });
    }

    /// A host that stops takes nothing more in over LAN, and the session that joined there
    /// goes on resting on the store until the code that shares the desktop has ended it.
    /// A Windows or Linux host ends its desktop session itself before it closes the store.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_host_that_stops_keeps_the_store_until_no_desktop_session_is_left() {
        use std::sync::atomic::AtomicBool;
        run(LanHosting::Enabled, |places| async move {
            let mut lan = LanRuntime::new(Arc::clone(&places), true);
            turns(&mut lan, false, is("on")).await;
            refresh(&mut lan).await;
            let host = Arc::clone(lan.owner().unwrap());
            let (session, _viewer_end, _viewer) = joined(&host, places.viewer_store()).await;
            drop(host);
            lan.admitted(&session);

            let is_occupied = Arc::new(AtomicBool::new(true));
            let occupancy = Arc::clone(&is_occupied);
            let stopping = lan.stop();
            let mut finish = Box::pin(stopping.finish(move || occupancy.load(Ordering::SeqCst)));
            let waited = tokio::time::timeout(Duration::from_millis(300), &mut finish).await;
            assert!(waited.is_err(), "the stop did not wait for the session");
            let shortly = Instant::now() + Duration::from_millis(200);
            let opened = ExperimentalLanHost::open(places.store(), DEVELOPMENT, shortly).await;
            assert!(opened.is_err(), "the store was closed under the session");
            assert_eq!(session.access_end(), None);

            drop(session);
            is_occupied.store(false, Ordering::SeqCst);
            let ended = tokio::time::timeout(Duration::from_secs(5), finish).await;
            assert!(ended.is_ok(), "the stop went on waiting");
            assert!(is_store_free(&places).await);
        });
    }

    #[test]
    fn a_setting_whose_read_goes_on_too_long_or_fails_turns_lan_hosting_off() {
        run(LanHosting::Enabled, |places| async move {
            let mut lan = LanRuntime::new(Arc::clone(&places), true);
            turns(&mut lan, false, is("on")).await;
            let reads = || places.reads.load(Ordering::SeqCst);

            // A read that is slow once, by more than the time between two reads, changes
            // nothing: a busy system alone must not end the session that joined over LAN.
            let (let_go, held) = mpsc::channel();
            places.read(Read::Waits(Arc::new(Mutex::new(held))));
            let before = reads();
            turns(&mut lan, false, |_| reads() > before).await;
            let slow = Instant::now() + SETTING_READ + Duration::from_millis(300);
            let seen = turns(&mut lan, false, |_| Instant::now() >= slow).await;
            assert_eq!(seen, ["on"]);
            drop(let_go);

            let (let_go, held) = mpsc::channel();
            places.read(Read::Waits(Arc::new(Mutex::new(held))));
            let before = reads();
            turns(&mut lan, false, is("off")).await;
            let started = reads() - before;
            assert_eq!(started, 1, "a read was started beside one still going");

            // The owner turns LAN hosting off meanwhile and finds that the host says off.
            // The read that was still going ends after that, with what the file held when
            // it began: on. That is not gone by, and the read after it says what is so.
            places.say(LanHosting::Disabled);
            let (before, opened) = (reads(), places.opens.load(Ordering::SeqCst));
            drop(let_go);
            let seen = turns(&mut lan, false, |_| reads() > before).await;
            assert_eq!(seen, ["off"]);
            assert_eq!(places.opens.load(Ordering::SeqCst), opened);

            places.say(LanHosting::Enabled);
            turns(&mut lan, false, is("on")).await;
            places.read(Read::Fails);
            turns(&mut lan, false, is("off")).await;
        });
    }

    /// The loop gives a read up by its own clock, and the read says by its own whether it
    /// ended in time. The two can differ about a read that ends just inside its time.
    /// Here the loop's clock is put ahead by the whole time a read has: it finds the read
    /// still going after that, and the read then ends well within its own.
    #[test]
    fn a_read_that_the_loop_gave_up_is_not_gone_by_though_it_ends_within_its_own_time() {
        run(LanHosting::Enabled, |places| async move {
            let mut lan = LanRuntime::new(Arc::clone(&places), true);
            turns(&mut lan, false, is("on")).await;
            let reads = || places.reads.load(Ordering::SeqCst);
            let (let_go, held) = mpsc::channel();
            places.read(Read::Waits(Arc::new(Mutex::new(held))));
            let before = reads();
            turns(&mut lan, false, |_| reads() > before).await;
            lan.setting.began -= SETTING_WAIT;
            turns(&mut lan, false, is("off")).await;

            // The owner turns LAN hosting off meanwhile and finds that the host says off.
            // The read ends after that with what the file held when it began: on.
            places.say(LanHosting::Disabled);
            let (before, opened) = (reads(), places.opens.load(Ordering::SeqCst));
            drop(let_go);
            let seen = turns(&mut lan, false, |_| reads() > before).await;
            assert_eq!(seen, ["off"]);
            assert_eq!(places.opens.load(Ordering::SeqCst), opened);
        });
    }

    /// One read of the setting that fails, as one can while the system is busy for a
    /// moment, says nothing of the setting. Gone by as off, it closed LAN hosting and the
    /// pairing code on the owner's screen, and the next read opened both again with a new
    /// code. A setting that stays unreadable is still gone by as off, and one that reads off
    /// is gone by at that read, also right after a read that failed.
    #[test]
    fn a_read_of_the_setting_that_fails_once_keeps_lan_hosting_and_its_pairing_code() {
        run(LanHosting::Enabled, |places| async move {
            let mut lan = LanRuntime::new(Arc::clone(&places), true);
            turns(&mut lan, false, is("on")).await;
            let owner = Arc::clone(lan.owner().unwrap());
            let code = PairingCode::generate().unwrap();
            owner.open_invitation(code).await.unwrap();
            let reads = || places.reads.load(Ordering::SeqCst);
            let busy = LanHosting::Unreadable(ReadFailure::Busy);
            for once in [Read::Fails, Read::Says(busy)] {
                places.next_reads.lock().unwrap().push_back(once);
                // That read, and one after it that says what the file holds.
                let before = reads();
                let seen = turns(&mut lan, false, |_| reads() > before + 2).await;
                assert_eq!(seen, ["on"]);
            }
            assert!(Arc::ptr_eq(lan.owner().unwrap(), &owner));
            assert!(owner.invitation_available().await);
            assert_eq!(places.opens.load(Ordering::SeqCst), 1);

            places.say(busy);
            turns(&mut lan, false, is("off")).await;
            assert!(!owner.invitation_available().await);
            turns(&mut lan, false, |_| places.says(LanState::Off)).await;
            drop(owner);

            places.say(LanHosting::Enabled);
            turns(&mut lan, false, is("on")).await;
            // Between two reads, so that the next two are the ones this test says.
            let before = reads();
            turns(&mut lan, false, |_| reads() > before).await;
            some_turns(&mut lan, false).await;
            let before = reads();
            places.next_reads.lock().unwrap().push_back(Read::Fails);
            places.say(LanHosting::Disabled);
            turns(&mut lan, false, |lan| lan.state_word() != "on").await;
            assert_eq!(reads() - before, 2);
        });
    }

    /// A read that does not end counts for each read it holds back, and is counted no more
    /// once it ends. Counted again there, a read that held back two reads made the third,
    /// and one stall of four to five seconds closed LAN hosting and the pairing code on the
    /// owner's screen.
    #[test]
    fn a_read_that_held_back_two_reads_is_not_counted_again_as_it_ends() {
        run(LanHosting::Enabled, |places| async move {
            let mut lan = LanRuntime::new(Arc::clone(&places), true);
            turns(&mut lan, false, is("on")).await;
            let owner = Arc::clone(lan.owner().unwrap());
            let code = PairingCode::generate().unwrap();
            owner.open_invitation(code).await.unwrap();
            let reads = || places.reads.load(Ordering::SeqCst);
            let (let_go, held) = mpsc::channel();
            places.read(Read::Waits(Arc::new(Mutex::new(held))));
            let before = reads();
            turns(&mut lan, false, |_| reads() > before).await;
            lan.setting.began -= SETTING_WAIT + SETTING_READ;
            places.say(LanHosting::Enabled);
            let mut seen = turns(&mut lan, false, |lan| lan.setting.given_up == 2).await;

            // The read ends, and the one after it says what the file holds.
            let before = reads();
            drop(let_go);
            seen.extend(turns(&mut lan, false, |_| reads() > before + 1).await);
            assert_eq!(seen, ["on", "on"]);
            assert!(Arc::ptr_eq(lan.owner().unwrap(), &owner));
            assert!(owner.invitation_available().await);
            assert_eq!(places.opens.load(Ordering::SeqCst), 1);
        });
    }

    /// A setting file that was read and is wrong stays so until the setting is saved again,
    /// so no read after it would say otherwise: it is gone by as off at that one read, as a
    /// setting that reads off is.
    #[test]
    fn a_setting_found_damaged_or_unprotected_turns_lan_hosting_off_at_that_read() {
        use Invalidity::{Damaged, ForeignSchema, Unprotected};
        run(LanHosting::Enabled, |places| async move {
            let mut lan = LanRuntime::new(Arc::clone(&places), true);
            let reads = || places.reads.load(Ordering::SeqCst);
            for wrong in [Damaged, ForeignSchema, Unprotected] {
                places.say(LanHosting::Enabled);
                turns(&mut lan, false, is("on")).await;
                let owner = Arc::clone(lan.owner().unwrap());
                let code = PairingCode::generate().unwrap();
                owner.open_invitation(code).await.unwrap();
                // Between two reads, so that the next one is the one this test says.
                let before = reads();
                turns(&mut lan, false, |_| reads() > before).await;
                some_turns(&mut lan, false).await;
                let before = reads();
                places.say(LanHosting::Invalid(wrong));
                turns(&mut lan, false, |lan| lan.state_word() != "on").await;
                assert_eq!(reads() - before, 1, "{wrong:?}");
                turns(&mut lan, false, is("off")).await;
                assert!(!owner.invitation_available().await, "{wrong:?}");
                turns(&mut lan, false, |_| places.says(LanState::Off)).await;
            }
        });
    }

    /// A host says once in its own output how a run of failed reads of the setting failed
    /// and what it does about it: that it keeps LAN hosting on over them, and that LAN
    /// hosting is off for them once it is. A read that says what the setting is ends the
    /// run, and the next failed read is said again.
    #[test]
    fn a_host_says_once_per_run_of_failed_reads_how_they_failed() {
        use FailureSaid::Nothing;
        const KEPT_BUSY: &str = "lan hosting setting: read failed (busy); keeping LAN on";
        const OFF_BUSY: &str = "lan hosting setting: read failed (busy); LAN hosting off";
        const KEPT_UNANSWERED: &str =
            "lan hosting setting: read failed (no answer); keeping LAN on";
        const OFF_DAMAGED: &str = "lan hosting setting: read failed (damaged); LAN hosting off";
        const OFF_UNPROTECTED: &str =
            "lan hosting setting: read failed (unprotected); LAN hosting off";
        let busy = Reading::Said(LanHosting::Unreadable(ReadFailure::Busy));
        let damaged = Reading::Said(LanHosting::Invalid(Invalidity::Damaged));
        let unprotected = Reading::Said(LanHosting::Invalid(Invalidity::Unprotected));
        let on = Reading::Said(LanHosting::Enabled);
        let off = Reading::Said(LanHosting::Disabled);
        let taken = [
            (busy, true, Some(KEPT_BUSY)),
            (Reading::Unanswered, true, None),
            (busy, false, Some(OFF_BUSY)),
            (busy, false, None),
            (damaged, false, None),
            (on, false, None),
            (Reading::Unanswered, true, Some(KEPT_UNANSWERED)),
            (on, false, None),
            (damaged, false, Some(OFF_DAMAGED)),
            (off, false, None),
            (unprotected, false, Some(OFF_UNPROTECTED)),
        ];
        let mut said = Nothing;
        let mut lines = Vec::new();
        for (reading, is_kept, _) in taken {
            let (now, line) = said.turned_to(reading, is_kept);
            said = now;
            lines.push(line);
        }
        let expected = taken.map(|(_, _, line)| line.map(str::to_owned));
        assert_eq!(lines, expected);
    }

    #[test]
    fn a_store_that_does_not_open_is_asked_for_again_only_after_lan_hosting_was_off() {
        run(LanHosting::Enabled, |places| async move {
            std::fs::remove_dir(places.store()).unwrap();
            let mut lan = LanRuntime::new(Arc::clone(&places), true);
            turns(&mut lan, false, is("failed")).await;
            assert_eq!(lan.pairing().await, PairingAvailability::StorageFailed);
            // The host has no store and opens none: a command may work on the pairings.
            assert!(!lan.is_store_pending());
            create_private(&places.store());
            for _ in 0..40 {
                lan.poll(false).await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert_eq!(lan.state_word(), "failed");
            assert_eq!(places.opens.load(Ordering::SeqCst), 1);
            // A store that did not open is not LAN hosting turned off, and is not said to be.
            assert!(places.reports().is_empty());

            places.say(LanHosting::Disabled);
            turns(&mut lan, false, is("off")).await;
            places.say(LanHosting::Enabled);
            turns(&mut lan, false, is("on")).await;
        });
    }

    #[test]
    fn a_listener_that_failed_keeps_the_store_open_until_lan_hosting_is_turned_off() {
        run(LanHosting::Enabled, |places| async move {
            let mut lan = LanRuntime::new(Arc::clone(&places), true);
            turns(&mut lan, false, is("on")).await;
            refresh(&mut lan).await;

            let one_connection = LanIngressError::Session(Error::Io);
            assert!(!lan.fail(&LanListenerError::Ingress(one_connection)));
            assert_eq!(lan.state_word(), "on");
            assert!(lan.fail(&LanListenerError::WorkerFailed));
            assert_eq!(lan.pairing().await, PairingAvailability::WorkerFailed);
            assert!(lan.owner().is_some());
            // The sessions that joined over LAN go on, so the host does not say off: nobody
            // turned LAN hosting off, and a command that does must not find it said already.
            // Its report goes on saying pending, as it was saved when the host started.
            some_turns(&mut lan, false).await;
            assert_eq!(lan.state_word(), "failed");
            assert!(places.reports().is_empty());

            places.say(LanHosting::Disabled);
            let seen = turns(&mut lan, false, is("off")).await;
            assert_eq!(seen, ["failed", "closing", "off"]);
            turns(&mut lan, false, |_| places.says(LanState::Off)).await;
            assert!(is_store_free(&places).await);
        });
    }

    /// A host whose report was not saved as it started saves it here, and a save that fails
    /// is made again: commands on the computer go by what the file says.
    #[test]
    fn a_report_that_was_not_saved_is_saved_again() {
        run(LanHosting::Disabled, |places| async move {
            places.failing_saves.store(1, Ordering::SeqCst);
            let mut lan = LanRuntime::new(Arc::clone(&places), false);
            turns(&mut lan, false, |_| places.says(LanState::Off)).await;
            assert_eq!(places.failing_saves.load(Ordering::SeqCst), 0);
        });
    }

    /// A host says once that its listener is not announced, and once that it is again.
    /// Where macOS refuses the announcement, the line names the app it has not allowed on
    /// the local network and where to allow it, also when the line without a reason was
    /// said first, and it does not say that joining by address remains: that was never
    /// seen under the refusal. A later round that fails with no reason given says nothing
    /// more, so the two lines do not take turns.
    #[test]
    fn a_host_says_once_that_it_is_not_announced_and_names_what_macos_refuses() {
        use Unannounced::{Denied, No, Unavailable};
        const PLAIN: &str =
            "RDX LAN announcements are unavailable. Direct LAN joining remains available.";
        const REFUSED: &str = "RDX LAN announcements are unavailable: macOS has not allowed the RDX Host app to use the local network. Allow it in System Settings > Privacy & Security > Local Network.";
        const BACK: &str = "RDX LAN announcements recovered.";
        let mut said = No;
        let mut lines = Vec::new();
        let found = [
            (Unavailable, Some(PLAIN)),
            (Unavailable, None),
            (Denied, Some(REFUSED)),
            (Denied, None),
            (Unavailable, None),
            (Denied, None),
            (No, Some(BACK)),
            (No, None),
            (Denied, Some(REFUSED)),
            (No, Some(BACK)),
        ];
        for (found, _) in found {
            let (now, line) = said.turned_to(found);
            said = now;
            lines.push(line);
        }
        assert_eq!(lines, found.map(|(_, line)| line));
    }

    /// A listener's close gives whether its announcement was taken back. A test announces
    /// nothing, and the close of its listener always gives that it was. So the close that
    /// LAN hosting waits for here, while it is being turned off, is one of the test's own:
    /// it ends once the test lets it, without having taken the announcement back.
    #[cfg(not(target_os = "windows"))]
    #[test]
    fn an_announcement_that_was_not_taken_back_is_said_once_lan_hosting_is_off() {
        run(LanHosting::Enabled, |places| async move {
            let mut lan = LanRuntime::new(Arc::clone(&places), true);
            turns(&mut lan, false, is("on")).await;
            let State::On(hosting) = std::mem::replace(&mut lan.state, State::Off) else {
                unreachable!("LAN hosting was on");
            };
            let (let_go, held) = mpsc::channel::<()>();
            drop(hosting.listener);
            lan.state = State::Closing(Closing {
                owner: hosting.owner,
                listener: Some(tokio::task::spawn_blocking(move || held.recv().is_ok())),
                invitation: tokio::spawn(async {}),
                until: Instant::now() + CLOSE_WAIT,
            });
            places.say(LanHosting::Disabled);
            turns(&mut lan, false, |lan| !lan.setting.allows_lan()).await;
            for _ in 0..20 {
                lan.poll(false).await;
                assert!(!lan.take_left_announced());
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert_eq!(lan.state_word(), "closing");

            drop(let_go);
            turns(&mut lan, false, is("off")).await;
            assert!(lan.take_left_announced());
            lan.poll(false).await;
            assert!(!lan.take_left_announced());
        });
    }

    /// A host with LAN hosting on, whose listener took the computer's addresses. Its report
    /// goes on saying pending, as it was saved when the host started: the listener of a
    /// test is left with no address to listen on.
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    async fn listening(places: &Arc<Temporary>) -> Runtime {
        let mut lan = LanRuntime::new(Arc::clone(places), true);
        turns(&mut lan, false, is("on")).await;
        refresh(&mut lan).await;
        lan
    }

    /// The system takes back at once what a test announces, which is nothing. So the tries
    /// that fail here are ones the test says the system does not answer.
    #[cfg(target_os = "windows")]
    #[test]
    fn a_close_that_left_the_host_announced_is_said_once_and_tried_again_after_each_read() {
        run(LanHosting::Enabled, |places| async move {
            let mut lan = listening(&places).await;
            let reads = || places.reads.load(Ordering::SeqCst);
            let left_to_fail = || places.failing_withdrawals.load(Ordering::SeqCst);

            places.failing_withdrawals.store(2, Ordering::SeqCst);
            places.say(LanHosting::Disabled);
            turns(&mut lan, false, |lan| lan.taking_back.has_failed).await;
            assert!(lan.take_close_failed());
            // The host stopped listening, and its report says neither off nor on: it goes
            // on saying pending, as it was saved when the host started. No command is
            // told that LAN hosting is off while the network is told that the host
            // listens.
            assert_ne!(lan.state_word(), "on");

            // The next try waits for a read of the setting, and a second failure is not
            // said again.
            let failed_at = reads();
            turns(&mut lan, false, |_| left_to_fail() == 0).await;
            assert!(reads() > failed_at);
            assert!(places.reports().is_empty());
            turns(&mut lan, false, |_| places.says(LanState::Off)).await;
            assert!(!lan.take_close_failed());
            assert_eq!(places.reports(), [LanState::Off]);
            // The store was not kept open for the tries.
            assert!(is_store_free(&places).await);
        });
    }

    /// A listener that failed or was started over is closed beside the loop, and what it
    /// announced may still be out when the setting is turned off a moment later. The
    /// listener that was closed for the setting announced nothing, so nothing of its own
    /// is left to take back. The close that the host is seen to wait for is one the test
    /// holds: the close of its own listener ends at once.
    #[cfg(target_os = "windows")]
    #[test]
    fn a_host_does_not_say_off_while_the_close_of_a_listener_before_it_is_under_way() {
        run(LanHosting::Enabled, |places| async move {
            let mut lan = listening(&places).await;
            assert!(lan.start_over());
            let let_go = hold_a_close(&mut lan);
            places.say(LanHosting::Disabled);
            turns(&mut lan, false, is("off")).await;
            some_turns(&mut lan, false).await;
            assert!(places.reports().is_empty());

            let_go.send(true).unwrap();
            turns(&mut lan, false, |_| places.says(LanState::Off)).await;
            assert!(!lan.take_left_announced());
        });
    }

    /// A Windows host that stops ends as failed when its LAN close was not confirmed. That
    /// counts the close that was still under way for a setting that was turned off.
    #[cfg(target_os = "windows")]
    #[test]
    fn a_host_that_stops_says_whether_everything_on_lan_was_closed() {
        // Whether the setting is turned off before the stop, how many tries at taking the
        // announcement back fail, how many after those end without an answer, and whether
        // the close is confirmed.
        for (is_turned_off, failing, lost, is_confirmed) in [
            (false, 0, 0, true),
            (true, 1, 0, true),
            (true, usize::MAX, 0, false),
            // Such a try took the announcement with it. The stop has nothing left to ask
            // the system about, and nobody knows whether the host is still announced.
            (true, 0, 1, false),
        ] {
            run(LanHosting::Enabled, |places| async move {
                let mut lan = listening(&places).await;
                if is_turned_off {
                    places.failing_withdrawals.store(failing, Ordering::SeqCst);
                    places.lost_withdrawals.store(lost, Ordering::SeqCst);
                    places.say(LanHosting::Disabled);
                    turns(&mut lan, false, |lan| lan.taking_back.has_failed).await;
                }
                let mut stopping = lan.stop();
                let is_closed = stopping.listener_closed().await;
                assert_eq!(is_closed, is_confirmed, "{is_turned_off} {failing} {lost}");
                assert!(stopping.delivery_drained(Duration::from_secs(1)).await);
                assert!(stopping.close().await);
                assert!(is_store_free(&places).await);
            });
        }
    }

    /// Stops a host while a close from before the stop is still under way, and has that
    /// close end, by `end`, once the stop is seen to wait for it. Whether the stop found
    /// everything on LAN closed.
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    async fn stopped_before(lan: Runtime, end: impl FnOnce()) -> bool {
        let mut stopping = lan.stop();
        let is_closed = {
            let mut closed = Box::pin(stopping.listener_closed());
            let waited = tokio::time::timeout(Duration::from_millis(300), &mut closed);
            assert!(waited.await.is_err(), "the stop did not wait for the close");
            end();
            closed.await
        };
        assert!(stopping.close().await);
        is_closed
    }

    /// Puts a close of the test's own beside the closes that the runtime still waits for.
    /// It ends with what the test sends: whether the announcement was taken back. A test
    /// announces nothing, so the close of its own listener ends at once and always gives
    /// that it was.
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    fn hold_a_close(lan: &mut Runtime) -> mpsc::Sender<bool> {
        let (answer, held) = mpsc::channel();
        let close = move || held.recv().unwrap_or(false);
        lan.withdrawals.0.push(tokio::task::spawn_blocking(close));
        answer
    }

    /// A listener that failed is closed beside the loop, whether it is started over or LAN
    /// hosting ends with it. A host that is stopped before the loop saw that close end
    /// waits for it, and counts it. The runtime is seen to keep the close it made for the
    /// stop. That one has ended by then, so the close the stop is seen to wait for is one
    /// the test holds beside it.
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    #[test]
    fn a_host_that_stops_waits_for_the_close_of_a_listener_that_failed_while_it_ran() {
        type Close = fn(&mut Runtime) -> bool;
        let start_over: Close = Runtime::start_over;
        let fail: Close = |lan| lan.fail(&LanListenerError::WorkerFailed);
        for (close, is_taken_back) in [
            (start_over, true),
            (start_over, false),
            (fail, true),
            (fail, false),
        ] {
            run(LanHosting::Enabled, |places| async move {
                let mut lan = listening(&places).await;
                assert!(close(&mut lan));
                let kept = lan.withdrawals.0.len();
                assert_eq!(kept, 1, "the listener's close was not kept for a stop");
                let let_go = hold_a_close(&mut lan);

                let answer = || let_go.send(is_taken_back).unwrap();
                assert_eq!(stopped_before(lan, answer).await, is_taken_back);
                assert!(is_store_free(&places).await);
            });
        }
    }

    /// A Windows host that listens again after the system did not take back what the
    /// listener it closed announces: LAN hosting was turned off and on again. The host gave
    /// that announcement up and is letting go of it, which ends with what the test sends:
    /// whether the system took it back after all.
    #[cfg(target_os = "windows")]
    async fn listening_again(places: &Arc<Temporary>) -> (Runtime, mpsc::Sender<bool>) {
        let mut lan = listening(places).await;
        let (answer, held) = mpsc::channel();
        *places.held_close.lock().unwrap() = Some(held);
        places
            .failing_withdrawals
            .store(usize::MAX, Ordering::SeqCst);
        places.say(LanHosting::Disabled);
        turns(&mut lan, false, |lan| lan.taking_back.has_failed).await;
        places.say(LanHosting::Enabled);
        let is_back = |lan: &Runtime| is("on")(lan) && !lan.taking_back.given_up.0.is_empty();
        turns(&mut lan, false, is_back).await;
        (lan, answer)
    }

    /// An announcement that the host gave up is one it no longer asks the system about.
    /// Whether the system took it back still says whether the host is announced on the
    /// network, so a host that stops waits for that answer and counts it. That it is not
    /// taken back does not end a host that runs.
    #[cfg(target_os = "windows")]
    #[test]
    fn a_host_that_stops_counts_the_announcement_it_gave_up_when_lan_hosting_came_back() {
        for is_taken_back in [true, false] {
            run(LanHosting::Enabled, |places| async move {
                let (lan, answer) = listening_again(&places).await;
                let answer = || answer.send(is_taken_back).unwrap();
                assert_eq!(stopped_before(lan, answer).await, is_taken_back);
                assert!(is_store_free(&places).await);
            });
        }
        // The system's answer came while the host ran, long before it is stopped.
        run(LanHosting::Enabled, |places| async move {
            let (mut lan, answer) = listening_again(&places).await;
            answer.send(false).unwrap();
            turns(&mut lan, false, |lan| lan.taking_back.given_up.0.is_empty()).await;
            assert!(!lan.take_left_announced(), "that ends a host that runs");
            let mut stopping = lan.stop();
            assert!(!stopping.listener_closed().await);
            assert!(stopping.close().await);
        });
    }

    /// LAN hosting is turned on and off again while the system is still asked to take back
    /// what the first listener announced. The second close gives that try up. A host that
    /// stops waits for the try and for what it leaves, and counts it. Until then the host
    /// does not say that LAN hosting is off.
    #[cfg(target_os = "windows")]
    #[test]
    fn a_host_that_stops_counts_the_try_that_the_next_close_gave_up() {
        for is_taken_back in [true, false] {
            run(LanHosting::Enabled, |places| async move {
                let mut lan = listening(&places).await;
                // The first try fails at once. The one after it does not end.
                places.failing_withdrawals.store(1, Ordering::SeqCst);
                places.say(LanHosting::Disabled);
                turns(&mut lan, false, |lan| lan.taking_back.has_failed).await;
                let (end_try, held_try) = mpsc::channel();
                *places.held_withdrawal.lock().unwrap() = Some(held_try);
                let is_held = |_: &Runtime| places.held_withdrawal.lock().unwrap().is_none();
                turns(&mut lan, false, is_held).await;

                let (answer, held) = mpsc::channel();
                *places.held_close.lock().unwrap() = Some(held);
                places.say(LanHosting::Enabled);
                turns(&mut lan, false, is("on")).await;
                places.say(LanHosting::Disabled);
                turns(&mut lan, false, is("off")).await;
                some_turns(&mut lan, false).await;
                assert!(!places.reports().contains(&LanState::Off));

                let end = || {
                    drop(end_try);
                    answer.send(is_taken_back).unwrap();
                };
                assert_eq!(stopped_before(lan, end).await, is_taken_back);
                assert!(is_store_free(&places).await);
            });
        }
    }

    /// Takes the addresses and gives the runtime a turn, as the loop does every few seconds,
    /// until the listener has taken the computer's addresses or `wait` is over. Whether it
    /// has taken them.
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    async fn comes_to_listen(lan: &mut Runtime, wait: Duration) -> bool {
        let has_taken =
            |lan: &Runtime| matches!(&lan.state, State::On(hosting) if hosting.has_refreshed);
        let until = Instant::now() + wait;
        while !has_taken(lan) && Instant::now() < until {
            refresh(lan).await;
            lan.poll(false).await;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        has_taken(lan)
    }

    /// Has the loop take the addresses while a close from before the listener is under way,
    /// and then has that close end, by `end`. The listener must take no address before,
    /// and must take them after.
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    async fn listens_only_after(lan: &mut Runtime, end: impl FnOnce()) {
        let is_early = comes_to_listen(lan, Duration::from_millis(300)).await;
        assert!(!is_early, "the listener took addresses beside the close");
        end();
        let is_back = comes_to_listen(lan, Duration::from_secs(10)).await;
        assert!(is_back, "the listener took no address after the close");
    }

    /// A listener announces itself under the name the one before it had. While the system
    /// is still asked to take that announcement back, a second one of the same name would
    /// be refused, or taken back in its place. So a listener takes no address, and
    /// announces nothing, until every close from before it has ended. That is so after a
    /// listener or one of its admission workers failed, where a Windows or Linux host goes
    /// on: it starts the listener over, and listens again when the addresses are next
    /// taken. And on Windows it is so when LAN hosting comes back while the host is still
    /// letting go of an announcement that the system did not take back in time.
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    #[test]
    fn a_listener_takes_no_address_while_a_close_from_before_it_is_under_way() {
        run(LanHosting::Enabled, |places| async move {
            let mut lan = LanRuntime::new(Arc::clone(&places), true);
            assert!(!lan.start_over(), "there was no listener to start over");
            turns(&mut lan, false, is("on")).await;
            refresh(&mut lan).await;

            assert!(lan.start_over());
            assert_eq!(lan.state_word(), "on");
            let let_go = hold_a_close(&mut lan);
            // Meanwhile a command is told that no code is open, not that this computer has
            // no LAN address: nothing has looked for one yet.
            assert_eq!(lan.pairing().await, PairingAvailability::Closed);
            listens_only_after(&mut lan, || let_go.send(true).unwrap()).await;
            // The same store all along, and the listener that was closed left nothing.
            assert_eq!(places.opens.load(Ordering::SeqCst), 1);
            assert!(!lan.take_left_announced());
        });
        // Only a Windows host goes on asking the system to take an announcement back.
        #[cfg(target_os = "windows")]
        run(LanHosting::Enabled, |places| async move {
            let (mut lan, answer) = listening_again(&places).await;
            listens_only_after(&mut lan, || answer.send(true).unwrap()).await;
        });
    }

    /// The setting closed a listener whose close outlasted the wait for it, and LAN hosting
    /// is turned on again. The store is closed by then, but the close of that listener is
    /// kept: the next listener takes no address until it has ended. The close is one the
    /// test holds, in the place of the listener's own.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_listener_waits_for_the_close_that_outlasted_the_wait_while_lan_hosting_was_off() {
        run(LanHosting::Enabled, |places| async move {
            let mut lan = listening(&places).await;
            let State::On(hosting) = std::mem::replace(&mut lan.state, State::Off) else {
                unreachable!("LAN hosting was on");
            };
            drop(hosting.listener);
            let (answer, held) = mpsc::channel();
            lan.state = State::Closing(Closing {
                owner: hosting.owner,
                listener: Some(tokio::task::spawn_blocking(move || {
                    held.recv().unwrap_or(false)
                })),
                invitation: tokio::spawn(async {}),
                until: Instant::now(),
            });
            turns(&mut lan, false, is("on")).await;
            listens_only_after(&mut lan, || answer.send(true).unwrap()).await;
        });
    }

    /// The first pairing code goes with the LAN hosting a host starts with. A first read of
    /// the setting that gives no answer has not said what the host starts with.
    #[test]
    fn a_first_read_without_an_answer_leaves_the_first_pairing_code_to_be_given() {
        run(LanHosting::Enabled, |places| async move {
            places.read(Read::Fails);
            let mut lan = LanRuntime::new(Arc::clone(&places), true);
            turns(&mut lan, false, |lan| !lan.is_store_pending()).await;
            // Unread, the setting is gone by as one that says off.
            assert_eq!(lan.state_word(), "off");
            assert_eq!(places.opens.load(Ordering::SeqCst), 0);

            places.say(LanHosting::Enabled);
            turns(&mut lan, false, is("on")).await;
            // Not told that nothing changed: the code is given where the host listens on a
            // LAN address, which no test does.
            assert_eq!(asked(&mut lan, Mode::Initial).await, "nothing");
        });
    }

    /// A disk that takes no save holds the one save that waits for it. A second save beside
    /// it would hold a thread more with every try, and of two that reach the disk late the
    /// older could be the last, which leaves a report that says what is no longer so.
    #[test]
    fn a_report_whose_save_does_not_end_is_not_saved_a_second_time_beside_it() {
        run(LanHosting::Disabled, |places| async move {
            let (let_go, held) = mpsc::channel();
            *places.held_save.lock().unwrap() = Some(held);
            let saves = || places.saves.load(Ordering::SeqCst);
            // The report was not saved as the host started, so it is saved first thing.
            let mut lan = LanRuntime::new(Arc::clone(&places), false);
            turns(&mut lan, false, |lan| !lan.is_store_pending()).await;
            // The host read that LAN hosting is off, which the report is to say next.
            for _ in 0..60 {
                lan.poll(false).await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert_eq!(saves(), 1);
            assert!(places.reports().is_empty());

            drop(let_go);
            let in_order = [LanState::Pending, LanState::Off];
            turns(&mut lan, false, |_| places.reports() == in_order).await;
            assert_eq!(saves(), 2);
        });
    }
}
