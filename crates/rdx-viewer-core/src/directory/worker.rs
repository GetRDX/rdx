//! The directory's thread: it reads when [`Pace`] says, takes its uses of the pairing
//! store's outbound role from the process's one holder (`crate::store`), pairs when a sheet
//! sends a code, and tells the shell.
//!
//! A directory that borrows the role ([`Holding::Borrowed`]) opens it for a pass's check only
//! where nobody holds it, lets go of it as soon as no use of it is out, and reads the saved
//! pairings without it where another process holds it. While a join its shell started is
//! pending ([`Ask::Hold`]) no pass has the store: a check that has it is stopped, which gives
//! the role back before the hosts it has not asked, and the pass's first half runs again,
//! whole, once the last hold ended.
//!
//! The thread itself never waits for a host, a Tailscale, the pairing store or the
//! platform. Everything that can take time is a job: the store's opening, the platform's
//! interfaces, the search of this network and the lookup of the local Tailscale (on threads
//! that may block), and the library's listing calls, which run a runtime of their own and
//! may not be called from inside this one. So a key typed into a pairing sheet is shown
//! while any of them is under way. A callback into the shell is made from here, in the
//! order things happened, with no lock held.
//!
//! The rules for a host that refused this device are `rdx tui`'s (`tui/access.rs`,
//! `tui/tailnet.rs`): it is left unasked for `REFUSAL_PAUSE` by every read nobody asked
//! for, a person's refresh asks every host again, and a change of the local Tailscale asks
//! only the machines that came online.

use super::{
    listed, Ask, Directory, Holding, Loaded, Nearby, NearbyHost, Pace, Probe, Read, Search, Sources,
};
use crate::clock;
use crate::facade::{
    DirectoryError, DirectoryEvents, LogCategory, PairingState, PlatformServices,
    TailscaleFilterMode,
};
use crate::log::Log;
use crate::pairing::{
    self, Entry, Known, Opening, Remembered, CHECK_OPENS_WITHIN, PAIRING_OPENS_WITHIN,
};
use crate::store::{pairing_store, PairingStore, StoreUse};
use rdx_devices::device_groups;
use rdx_devices::discovery::{
    self, LoadedHistory, NoProgram, Refusing, SavedLan, TailnetUpdate, TailscaleState,
};
use rdx_devices::rows::{self, Group, SourceKind, StatusKind};
use rdx_devices::settle::{follow, rows_loaded, settle_answer};
use rdx_devices::tracked_devices::{self, Change as TrackedChange, Tracked};
use rdx_devices::updates::{forward, REFRESH_INTERVAL};
use rdx_session::lan::discovery::{
    eligible_route, Browser, LocalNetwork, LocalNetworkWatch, Record, Snapshot,
};
use rdx_session::lan::{ExchangeError, PairingCode, StoreError};
use rdx_session::{Error, LocalTailscale, PublicTarget, Session, StatusCheck};
use rdx_words::{TAILSCALE_NOT_RUNNING, TAILSCALE_UNREAD};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio::task::{spawn_blocking, AbortHandle, Id, JoinError, JoinSet};

/// The system's own surroundings: the one lookup's Tailscale, a status check over the
/// network, and the search of this network.
struct System {
    /// None where the search could not start: nothing is then said of this network.
    browser: Option<Browser>,
    /// Whether macOS lets this app use the local network, by the app's own check. Held
    /// only to read or start a check, which returns at once.
    local_network: Mutex<LocalNetworkWatch>,
}

/// The surroundings as the directory starts, which a shell does while its home window is
/// on screen: the check begins then, so that macOS asks its question over a window.
pub(super) fn system() -> Arc<dyn Sources> {
    let mut local_network = LocalNetworkWatch::new();
    local_network.begin();
    Arc::new(System {
        browser: Browser::start().ok(),
        local_network: Mutex::new(local_network),
    })
}

/// How far the search came, by what it says (`snapshot`) and what the app's own check found
/// (`checked`). A whole and empty search of an app that macOS has not answered is not a
/// network with nothing on it, and an incomplete one of an app that macOS refuses is a
/// refusal.
fn search_of(snapshot: Option<&Snapshot>, checked: Option<LocalNetwork>) -> Search {
    let is_unanswered = checked == Some(LocalNetwork::Unanswered);
    match snapshot {
        Some(snapshot) if snapshot.is_denied() => Search::Denied,
        Some(snapshot) if !snapshot.partial && snapshot.records.is_empty() && is_unanswered => {
            Search::Unanswered
        }
        Some(snapshot) if !snapshot.partial => Search::Whole,
        _ if checked == Some(LocalNetwork::Denied) => Search::Denied,
        Some(_) | None => Search::Incomplete,
    }
}

impl System {
    /// What the check knows now, with `snapshot` the search's word; a whole and empty search
    /// may start another check, as the watch's pace says.
    fn checked(&self, snapshot: Option<&Snapshot>) -> Option<LocalNetwork> {
        let mut watch = self
            .local_network
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if snapshot.is_some_and(|snapshot| !snapshot.partial && snapshot.records.is_empty()) {
            watch.found_nothing();
        }
        watch.answer(snapshot)
    }
}

impl Sources for System {
    fn tailscale(&self) -> Result<Arc<dyn LocalTailscale>, NoProgram> {
        match rdx_session::find_local_tailscale() {
            Ok(found) => Ok(found.into_local()),
            Err(none) => Err(NoProgram::of(&none)),
        }
    }

    fn probe(&self, target: PublicTarget, tailscale: Arc<dyn LocalTailscale>) -> Probe {
        Box::pin(async move {
            Session::query_status_asking(&target, tailscale, StatusCheck::Listing).await
        })
    }

    fn nearby(&self) -> Nearby {
        let snapshot = self.browser.as_ref().map(Browser::snapshot);
        // A search that did not come to an end lists nothing: what it found so far would
        // be read as all there is.
        let search = search_of(snapshot.as_ref(), self.checked(snapshot.as_ref()));
        let records = snapshot.filter(|_| search == Search::Whole);
        let records = records.map_or_else(Vec::new, |snapshot| snapshot.records);
        let host = |record: Record| NearbyHost {
            id: record.id,
            name: record.name,
            routes: record
                .routes
                .into_iter()
                .filter(|route| eligible_route(*route))
                .collect(),
            key_hint: record.key_hint,
        };
        let hosts = records.into_iter().map(host);
        Nearby {
            hosts: hosts.filter(|host| !host.routes.is_empty()).collect(),
            search,
        }
    }
}

/// What this network and the pairing store gave: the first half of a pass.
struct Local {
    /// This computer's addresses on its networks.
    own: Vec<IpAddr>,
    hosts: Vec<NearbyHost>,
    search: Search,
    saved: io::Result<SavedLan>,
    /// None where the pairings could not be read.
    known: Option<Vec<Known>>,
    /// What the pairings' hosts are now known to answer, and how many pairings this pass
    /// could not ask. None where the pairings could not be read, or were read without the
    /// store.
    checked: Option<(Remembered, usize)>,
    /// The approved pairings read without the store, which join by their pairing where each
    /// was saved (`Loaded::unchecked`).
    unchecked: Vec<([u8; 16], SocketAddr)>,
}

/// The first half of the pass under way, kept for its second.
struct Halfway {
    hosts: Vec<NearbyHost>,
    search: Search,
    known: Option<Vec<Known>>,
    unchecked: Vec<([u8; 16], SocketAddr)>,
}

/// What the library listed: the second half of a pass.
struct Machines {
    devices: Vec<rows::DeviceRow>,
    tailscale: Option<String>,
    tracked: Tracked,
}

enum Done {
    Local(Local),
    /// None where the listing itself failed: the list stays as it was.
    Pass(Option<Machines>),
    Tailnet(Option<TailnetUpdate>),
    Opened(Result<StoreUse, StoreError>),
    Paired(Result<(), ExchangeError>),
}

/// What waits for the pairing store to open.
enum Want {
    /// The first half of a pass.
    Check,
    /// A sheet's code, for its host.
    Pair(Arc<Entry>, PairingCode),
}

struct Worker {
    directory: Arc<Directory>,
    services: Arc<dyn PlatformServices>,
    events: Arc<dyn DirectoryEvents>,
    sources: Arc<dyn Sources>,
    log: Arc<Log>,
    pace: Pace,
    /// The holder of the pairing store's outbound role, which this process's other users
    /// of the store share.
    store: Arc<PairingStore>,
    /// How this directory holds the role.
    holding: Holding,
    /// Where the store is, for a directory that borrows the role: its pass reads the
    /// pairings without the role where another process holds it.
    unlocked: Option<PathBuf>,
    /// How many joins the shell started are pending: while any is, no pass has the store.
    holds: usize,
    /// The first half of the pass under way waits for the joins to end.
    is_check_waiting: bool,
    /// The job of the pass's first half while it has a use of the store, to stop it.
    checking: Option<AbortHandle>,
    /// The first half that was stopped for a join, until its end comes.
    given_back: Option<Id>,
    /// The store's opening under way, and how long it may take.
    opening: Option<(Id, Duration)>,
    /// What begins once the store has opened, in the order it was asked for.
    wanting: Vec<Want>,
    refusing: Refusing,
    /// How many passes were started: the last of them is the latest list asked for.
    passes: u64,
    /// The hosts that let a join in, each with the latest list asked for by then: a
    /// refusal in that list may be older than the join.
    let_in: BTreeMap<String, u64>,
    /// When each machine was last asked because it came online.
    asked_at: BTreeMap<String, Instant>,
    loaded: Loaded,
    jobs: JoinSet<Done>,
    /// The job of the read under way, and whether it is a pass (either half) or a status read.
    reading: Option<(Id, Read)>,
    /// The first half of the pass under way, kept for its second.
    local: Option<Halfway>,
    /// The sheet that is open.
    entry: Option<Arc<Entry>>,
    /// The code exchange under way, for the entry that sent the code.
    pairing: Option<(Arc<Entry>, AbortHandle)>,
    /// Where the hosts seen are kept, beside the viewer's settings.
    seen: Option<PathBuf>,
    ticked: mpsc::UnboundedSender<()>,
    ticks: mpsc::UnboundedReceiver<()>,
    /// The counts the log last named, so that a list that only repeats writes no line.
    counted: Option<[usize; Group::COUNT]>,
    /// What each pairing's host last answered a check that asked it.
    found: Remembered,
    /// How many pairings the last pass could not ask, as the log last named it.
    unasked: usize,
}

/// Starts the directory's thread. The runtime is made first, so that a directory that
/// cannot run is none.
pub(super) fn spawn(
    directory: Arc<Directory>,
    asked: mpsc::UnboundedReceiver<Ask>,
    services: Arc<dyn PlatformServices>,
    events: Arc<dyn DirectoryEvents>,
    sources: Arc<dyn Sources>,
    holding: Holding,
) -> Result<(), DirectoryError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| DirectoryError::Unavailable)?;
    let thread = move || {
        let log = Arc::new(Log::new(services.log_sink()));
        let failed = log.clone();
        let run = AssertUnwindSafe(|| {
            let worker = Worker::new(directory, services, events, sources, log, holding);
            runtime.block_on(worker.run(asked));
        });
        // A panic of the core ends the list, and never the process.
        if catch_unwind(run).is_err() {
            failed.error(LogCategory::Session, "directory failed".to_owned());
        }
        // A listing that is still asking hosts ends by itself; nothing waits for it.
        runtime.shutdown_background();
    };
    std::thread::Builder::new()
        .name("rdx-viewer-directory".into())
        .spawn(thread)
        .map(drop)
        .map_err(|_| DirectoryError::Unavailable)
}

/// Completes at `at` on the core's clock, and never where there is no such time.
async fn until(at: Option<Duration>) {
    match at {
        Some(at) => tokio::time::sleep(at.saturating_sub(clock::now())).await,
        None => std::future::pending().await,
    }
}

impl Worker {
    fn new(
        directory: Arc<Directory>,
        services: Arc<dyn PlatformServices>,
        events: Arc<dyn DirectoryEvents>,
        sources: Arc<dyn Sources>,
        log: Arc<Log>,
        holding: Holding,
    ) -> Self {
        let (ticked, ticks) = mpsc::unbounded_channel();
        let root = PathBuf::from(services.pairing_store_root());
        let settings = services.settings_root().map(PathBuf::from);
        let seen = settings.filter(|root| root.is_absolute());
        // Read here, on the directory's thread, before the first rows are given. The shell
        // is told at once, so that its filter follows them while no pass has read the list.
        let saved = seen.as_deref().map(device_groups::load);
        let mut notify = saved.is_some_and(|hidden| directory.hold_hidden(hidden));
        let tracked = load_tracked(seen.as_deref());
        if !tracked.is_empty() {
            notify |= directory.hold_tracked(tracked);
            notify |= directory.hold_filter_mode(TailscaleFilterMode::Tracked);
        }
        if notify {
            events.on_rows();
        }
        Self {
            store: pairing_store(root.clone()),
            holding,
            unlocked: (holding == Holding::Borrowed).then_some(root),
            holds: 0,
            is_check_waiting: false,
            checking: None,
            given_back: None,
            seen,
            directory,
            services,
            events,
            sources,
            log,
            pace: Pace::new(clock::now()),
            opening: None,
            wanting: Vec::new(),
            refusing: Refusing::default(),
            passes: 0,
            let_in: BTreeMap::new(),
            asked_at: BTreeMap::new(),
            loaded: Loaded::default(),
            jobs: JoinSet::new(),
            reading: None,
            local: None,
            entry: None,
            pairing: None,
            ticked,
            ticks,
            counted: None,
            found: Remembered::new(),
            unasked: 0,
        }
    }

    async fn run(mut self, mut asks: mpsc::UnboundedReceiver<Ask>) {
        self.follow_changes();
        loop {
            if let Some(read) = self.pace.next(clock::now()) {
                self.start(read);
            }
            let wake = self.pace.wakes_at();
            tokio::select! {
                // In this order: what a shell said before a read gave its result is
                // handled before that result, as a join let in during a pass must be.
                biased;
                ask = asks.recv() => match ask {
                    None | Some(Ask::Close) => break,
                    Some(ask) => self.on_ask(ask),
                },
                Some(()) = self.ticks.recv() => self.pace.tick(),
                Some(done) = self.jobs.join_next_with_id(), if !self.jobs.is_empty() => {
                    self.on_done(done);
                }
                () = until(wake) => {}
            }
        }
        self.end_entry();
        // Every job is stopped here, and with it its use of the store: a job is a task of
        // this thread, and none of them waits for a host or for a thread that blocks. A
        // directory that closed lets go of the store at once, unless another user in this
        // process has it.
        self.jobs.shutdown().await;
        self.store.let_go_if_idle();
        // From here a sheet is refused where it begins. One that began meanwhile is told.
        asks.close();
        while let Some(ask) = asks.recv().await {
            if let Ask::Began(entry) = ask {
                let _ = entry.cancel();
                self.events.on_pairing(PairingState::Cancelled);
            }
        }
    }

    fn follow_changes(&self) {
        let (sources, ticked) = (self.sources.clone(), self.ticked.clone());
        tokio::spawn(follow_changes_with(
            sources,
            ticked,
            Duration::from_secs(5),
            Duration::from_secs(30),
        ));
    }

    fn start(&mut self, read: Read) {
        match read {
            Read::Pass => {
                self.passes += 1;
                self.with_store(Want::Check);
            }
            Read::Tailnet => {
                let unasked = self.refusing.unasked(Instant::now());
                let was_offline = self.offline_machines();
                let (sources, seen) = (self.sources.clone(), self.seen.clone());
                let mode = self.directory.filter_mode();
                let cached_tracked = self.directory.tracked();
                let job = self.jobs.spawn(async move {
                    let reading = move || {
                        read_tailnet(sources, unasked, was_offline, seen, mode, cached_tracked)
                    };
                    Done::Tailnet(spawn_blocking(reading).await.ok().flatten())
                });
                self.reading = Some((job.id(), Read::Tailnet));
            }
        }
    }

    /// Begins `want` with a use of the pairing store: at once where the role is held, and
    /// once the store has opened where it is not. A check waits while a join is pending.
    fn with_store(&mut self, want: Want) {
        if matches!(want, Want::Check) && self.holds > 0 {
            self.is_check_waiting = true;
            return;
        }
        if let Some(held) = self.store.begin() {
            return self.proceed(want, Ok(held));
        }
        let (within, opening) = match want {
            Want::Check if self.holding == Holding::Borrowed => {
                (CHECK_OPENS_WITHIN, Opening::UnlessHeld)
            }
            Want::Check => (CHECK_OPENS_WITHIN, Opening::Waits),
            Want::Pair(..) => (PAIRING_OPENS_WITHIN, Opening::Waits),
        };
        self.wanting.push(want);
        if self.opening.is_none() {
            self.open(within, opening);
        }
    }

    fn open(&mut self, within: Duration, opening: Opening) {
        let store = self.store.clone();
        let opened = async move {
            Done::Opened(match opening {
                Opening::Waits => store.take(within).await,
                Opening::UnlessHeld => store.take_unless_held(within).await,
            })
        };
        self.opening = Some((self.jobs.spawn(opened).id(), within));
    }

    /// The store opened, or did not within `within`: what waited for it goes on.
    fn on_opened(&mut self, opened: Result<StoreUse, StoreError>, within: Duration) {
        let (mut first, failure) = match opened {
            Ok(held) => (Some(held), None),
            Err(error) => (None, Some(error)),
        };
        let mut waits_longer = Vec::new();
        for want in std::mem::take(&mut self.wanting) {
            let is_pairing = matches!(want, Want::Pair(..));
            // Each has a use of its own: the opening's, and one more for each after it.
            let held = first.take().or_else(|| self.store.begin());
            match (failure, held) {
                (None, Some(held)) => self.proceed(want, Ok(held)),
                // A person's pairing waits longer for the store than a check does.
                (Some(_), _) if is_pairing && within < PAIRING_OPENS_WITHIN => {
                    waits_longer.push(want);
                }
                (Some(error), _) => self.proceed(want, Err(error)),
                (None, None) => self.proceed(want, Err(StoreError::Io)),
            }
        }
        if !waits_longer.is_empty() {
            self.wanting = waits_longer;
            self.open(PAIRING_OPENS_WITHIN, Opening::Waits);
        }
    }

    /// `want` with a use of the store, or without one where the store did not open. The
    /// use is the job's: it ends as the job does, however that ends.
    fn proceed(&mut self, want: Want, held: Result<StoreUse, StoreError>) {
        match want {
            Want::Check => {
                let (sources, services) = (self.sources.clone(), self.services.clone());
                let has_use = held.is_ok();
                let (found, unlocked) = (self.found.clone(), self.unlocked.clone());
                let reading = read_local(sources, services, held, found, unlocked);
                let job = self.jobs.spawn(async move { Done::Local(reading.await) });
                self.reading = Some((job.id(), Read::Pass));
                self.checking = has_use.then_some(job);
            }
            Want::Pair(entry, code) => {
                let is_open = self.open_entry(entry.id).is_some();
                match held {
                    Ok(held) if is_open => {
                        let route = entry.route();
                        let job = self.jobs.spawn(async move {
                            let exchange = pairing::pair(held.helper().clone(), route, code);
                            // The pairing's row joins by it once a check finds it.
                            Done::Paired(exchange.await.map(drop))
                        });
                        self.pairing = Some((entry, job));
                    }
                    // The sheet closed while the store opened: nothing is sent.
                    Ok(_) => {}
                    Err(error) => {
                        self.answer(&entry, Err(ExchangeError::Storage(error)), clock::now());
                    }
                }
            }
        }
    }

    /// The second half of a pass: the Tailscale machines and a status check of each that
    /// may answer, with the saved pairings' rows put in by the library.
    fn read_machines(&mut self, local: Local) {
        let Local {
            own,
            hosts,
            search,
            saved,
            known,
            checked,
            unchecked,
        } = local;
        if let Some((found, unasked)) = checked {
            self.found = found;
            self.note_unasked(unasked);
        }
        self.local = Some(Halfway {
            hosts,
            search,
            known,
            unchecked,
        });
        let unasked = self.refusing.unasked(Instant::now());
        let (sources, seen) = (self.sources.clone(), self.seen.clone());
        let mode = self.directory.filter_mode();
        let cached_tracked = self.directory.tracked();
        let job = self.jobs.spawn(async move {
            let reading =
                move || read_machines(sources, unasked, own, seen, saved, mode, cached_tracked);
            Done::Pass(spawn_blocking(reading).await.ok().flatten())
        });
        self.reading = Some((job.id(), Read::Pass));
    }

    fn on_done(&mut self, done: Result<(Id, Done), JoinError>) {
        let now = clock::now();
        let (id, done) = match done {
            Ok((id, done)) => (id, Some(done)),
            Err(stopped) => (stopped.id(), None),
        };
        let is_opening = self.opening.is_some_and(|(opening, _)| opening == id);
        let read = self
            .reading
            .filter(|(reading, _)| *reading == id)
            .map(|(_, read)| read);
        let is_given_back = self.given_back.take_if(|given| *given == id).is_some();
        let is_pairing = self.pairing.as_ref().is_some_and(|(_, job)| job.id() == id);
        if self.checking.as_ref().is_some_and(|job| job.id() == id) {
            self.checking = None;
        }
        match done {
            Some(Done::Local(local)) => self.read_machines(local),
            // A check stopped for a join: the pass's first half runs again once it ended.
            None if is_given_back => self.with_store(Want::Check),
            Some(Done::Pass(machines)) => {
                self.read_ended(now);
                self.pass_read(machines);
            }
            Some(Done::Tailnet(update)) => {
                self.read_ended(now);
                if let Some(update) = update {
                    self.merge(update);
                }
            }
            Some(Done::Opened(opened)) => self.opening_ended(opened),
            Some(Done::Paired(result)) => self.paired(id, result, now),
            // The opening itself failed: what waited goes on without the store.
            None if is_opening => self.opening_ended(Err(StoreError::Io)),
            // An active pairing job panicked: transition the sheet out of `Pairing` into an error.
            None if is_pairing => self.paired(id, Err(ExchangeError::Storage(StoreError::Io)), now),
            // A read that failed is read again by the next pass.
            None if read == Some(Read::Pass) => {
                self.read_ended(now);
                self.local = None;
                self.pass_failed();
            }
            // A status read is not a pass, so its failure says nothing of the list.
            None if read == Some(Read::Tailnet) => self.read_ended(now),
            // A code exchange that was stopped: its sheet was told as it closed.
            None => {}
        }
        // Whatever ended may have been the last use of the store: a directory that borrows
        // the role gives it back then, and leaves it held where another use is out.
        if self.holding == Holding::Borrowed {
            self.store.let_go_if_idle();
        }
    }

    fn read_ended(&mut self, now: Duration) {
        self.pace.done(now);
        self.reading = None;
    }

    fn opening_ended(&mut self, opened: Result<StoreUse, StoreError>) {
        let within = self
            .opening
            .take()
            .map_or(CHECK_OPENS_WITHIN, |opening| opening.1);
        self.on_opened(opened, within);
    }

    fn pass_read(&mut self, machines: Option<Machines>) {
        let (Some(local), Some(machines)) = (self.local.take(), machines) else {
            return self.pass_failed();
        };
        let Halfway {
            hosts,
            search,
            known,
            unchecked,
        } = local;
        let Machines {
            mut devices,
            tailscale,
            tracked,
        } = machines;
        let tracked_changed = self.directory.hold_tracked(tracked);
        let now = Instant::now();
        let asking = (&mut self.refusing, &self.let_in);
        rows_loaded(&mut devices, asking, self.passes, now);
        // Every list asked for from here on is newer than those joins.
        self.let_in.clear();
        self.loaded = Loaded {
            devices,
            hosts,
            known,
            search,
            tailscale,
            unchecked,
        };
        self.publish(true);
        if tracked_changed {
            self.events.on_rows();
        }
    }

    /// A pass could not read the list. The rows stay as they were, and the shell is told
    /// where no pass has read the list yet.
    fn pass_failed(&mut self) {
        if self.directory.fail() {
            self.events.on_rows();
        }
    }

    /// The Tailscale machines the list shows offline, which the status may now show online,
    /// except those asked for coming online within the last pass's interval.
    fn offline_machines(&mut self) -> BTreeSet<String> {
        let now = Instant::now();
        let asked_at = &mut self.asked_at;
        asked_at.retain(|_, at| now.saturating_duration_since(*at) < REFRESH_INTERVAL);
        let is_offline = |row: &&rows::DeviceRow| {
            row.source == SourceKind::Tailscale && row.status == StatusKind::Offline
        };
        let offline = self.loaded.devices.iter().filter(is_offline);
        let nodes = offline.filter_map(|row| discovery::tailscale_node(&row.id));
        let unasked = nodes.filter(|node| !asked_at.contains_key(*node));
        unasked.map(str::to_owned).collect()
    }

    /// Puts what one status read shows into the rows the list already has. A machine of
    /// the status that the list does not show is left to the timed pass.
    fn merge(&mut self, update: TailnetUpdate) {
        let now = Instant::now();
        for device in &update.devices {
            let fresh = rows::DeviceRow::from_device(device);
            let Some(node) = discovery::tailscale_node(&fresh.id).map(str::to_owned) else {
                continue;
            };
            let mut listed = self.loaded.devices.iter_mut();
            let Some(row) = listed.find(|row| row.id == fresh.id) else {
                continue;
            };
            if update.asked.contains(&node) {
                self.asked_at.insert(node.clone(), now);
                *row = fresh;
                settle_answer(row, &node, (&mut self.refusing, &self.let_in), now);
            } else {
                follow(row, fresh);
            }
        }
        // A status read is not a pass: it only follows rows a pass listed.
        self.publish(false);
    }

    /// Says in the log, as a count and nothing else, how many pairings a pass could not
    /// ask because the store gave no lease, where that is not what it last said.
    fn note_unasked(&mut self, unasked: usize) {
        if std::mem::replace(&mut self.unasked, unasked) != unasked {
            let line = format!("directory checks unasked={unasked}");
            self.log.notice(LogCategory::Session, line);
        }
    }

    /// Gives the shell the list as it now reads, and says so where it changed or, for a
    /// pass (`is_pass`), where it is the first to read the list.
    fn publish(&mut self, is_pass: bool) {
        let listed = listed(&self.loaded);
        let counts = listed.counts();
        if self.counted != Some(counts) {
            self.counted = Some(counts);
            let [local, tailscale, not_responding, offline] = counts;
            let line = format!(
                "directory rows local={local} tailscale={tailscale} not_responding={not_responding} offline={offline}"
            );
            self.log.notice(LogCategory::Session, line);
        }
        let is_changed = self.directory.put(listed);
        // After the rows are in, so that a list read as read never shows the rows before.
        let is_first = is_pass && self.directory.answer();
        if is_changed || is_first {
            self.events.on_rows();
        }
    }

    fn on_ask(&mut self, ask: Ask) {
        match ask {
            Ask::Refresh => {
                // A person asked for everything to be read again: every host is asked.
                self.refusing.clear();
                self.pace.asked(clock::now());
            }
            Ask::Began(entry) => {
                // One sheet at a time: an earlier one gives way.
                self.end_entry();
                self.show_field(&entry);
                self.entry = Some(entry);
            }
            Ask::Typed(id) => {
                if let Some(entry) = self.open_entry(id) {
                    self.show_field(&entry);
                }
            }
            Ask::Submit(id, code) => {
                if let Some(entry) = self.open_entry(id) {
                    self.events.on_pairing(PairingState::Pairing);
                    self.with_store(Want::Pair(entry, code));
                }
            }
            Ask::Cancelled(id) => {
                if self.open_entry(id).is_some() {
                    self.entry = None;
                    self.stop_pairing();
                    self.events.on_pairing(PairingState::Cancelled);
                }
            }
            Ask::LetIn(row) => self.let_in(&row),
            Ask::Hide(group, hidden) => self.hide(group, hidden),
            Ask::FilterMode(mode) => self.set_filter_mode(mode),
            Ask::ToggleTracked { row_id, name } => self.toggle_tracked(&row_id, &name),
            Ask::Hold(true) => self.hold(),
            Ask::Hold(false) => self.release(),
            // The loop ends on it before it comes here.
            Ask::Close => {}
        }
    }

    /// The host of the row `row` let this device in, so it is asked like any other again
    /// (`tui/access.rs`, `allowed`). A list that is being read meanwhile may have asked the
    /// host before that, so the latest list asked for is kept with the host: a refusal in
    /// it starts no wait (`rdx_devices::settle::rows_loaded`).
    fn let_in(&mut self, row: &str) {
        if let Some(node) = discovery::tailscale_node(row) {
            self.refusing.forget(node);
            self.let_in.insert(node.to_owned(), self.passes);
        }
    }

    /// Saves that `group` is hidden or shown, reading the file again first so that what
    /// another front saved for another group stays, and tells the shell. A choice that
    /// could not be saved (no folder yet, a root the shell does not keep) still holds for
    /// this directory: the list is a view, and the file is only where it is remembered.
    fn hide(&mut self, group: Group, hidden: bool) {
        let saved = self
            .seen
            .as_deref()
            .map(|root| device_groups::set(root, group, hidden));
        match saved {
            Some(Ok(held)) => {
                self.directory.hold_hidden(held);
            }
            Some(Err(error)) => {
                let line = format!("device groups not saved kind={:?}", error.kind());
                self.log.notice(LogCategory::Session, line);
            }
            None => {}
        }
        self.events.on_rows();
    }

    fn set_filter_mode(&mut self, mode: TailscaleFilterMode) {
        self.directory.hold_filter_mode(mode);
        self.events.on_rows();
        self.pace.asked(clock::now());
    }

    fn toggle_tracked(&mut self, row_id: &str, name: &str) {
        let Some(node) = discovery::tailscale_node(row_id) else {
            return;
        };
        let updated = match self.seen.as_deref() {
            Some(dir) => match tracked_devices::toggle(dir, node, name) {
                Ok((tracked, _)) => tracked,
                Err(_) => {
                    self.log
                        .notice(LogCategory::Session, "tracked devices not saved".to_owned());
                    return;
                }
            },
            None => {
                let mut current = self.directory.tracked();
                let change = if current.contains(node) {
                    TrackedChange::Remove {
                        node: node.to_owned(),
                    }
                } else {
                    TrackedChange::Add {
                        node: node.to_owned(),
                        name: name.to_owned(),
                    }
                };
                if current.apply(&change).is_err() {
                    return;
                }
                current
            }
        };
        self.directory.hold_tracked(updated);
        self.events.on_rows();
        self.pace.asked(clock::now());
    }

    /// A join the shell started is pending: no pass has the store until it ends. A check that
    /// has it is stopped, and with it every question it has out, so its use of the store ends
    /// before it asks another host; one that waits for the store's opening is taken back.
    fn hold(&mut self) {
        self.holds += 1;
        if let Some(checking) = self.checking.take() {
            checking.abort();
            self.given_back = Some(checking.id());
        }
        let waits = self
            .wanting
            .iter()
            .position(|want| matches!(want, Want::Check));
        if let Some(check) = waits {
            self.wanting.remove(check);
            self.is_check_waiting = true;
        }
    }

    /// A join the shell started ended: once none is pending, a check that waited runs.
    fn release(&mut self) {
        self.holds = self.holds.saturating_sub(1);
        if self.holds == 0 && std::mem::take(&mut self.is_check_waiting) {
            self.with_store(Want::Check);
        }
    }

    /// The sheet that is open, if it is the entry `id`.
    fn open_entry(&self, id: u64) -> Option<Arc<Entry>> {
        self.entry.clone().filter(|entry| entry.id == id)
    }

    /// Tells the shell what the field shows. An entry that is not being typed into has
    /// nothing to show: a code that was sent and a sheet that closed are told as such.
    fn show_field(&self, entry: &Entry) {
        if let Some((shown, is_complete)) = entry.shown() {
            let state = PairingState::Entering { shown, is_complete };
            self.events.on_pairing(state);
        }
    }

    /// Closes the sheet that is open, if one is, and tells the shell.
    /// Always aborts any in-flight exchange and emits `Cancelled`, even if the caller
    /// already transitioned `entry` via `entry.cancel()` concurrently.
    fn end_entry(&mut self) {
        let Some(entry) = self.entry.take() else {
            return;
        };
        let _ = entry.cancel();
        self.stop_pairing();
        self.events.on_pairing(PairingState::Cancelled);
    }

    fn stop_pairing(&mut self) {
        if let Some((_, exchange)) = self.pairing.take() {
            exchange.abort();
        }
    }

    fn paired(&mut self, id: Id, result: Result<(), ExchangeError>, now: Duration) {
        match self.pairing.take_if(|(_, job)| job.id() == id) {
            Some((entry, _)) => self.answer(&entry, result, now),
            // The sheet closed or another took its place while the host answered: what was
            // saved is listed.
            None if result.is_ok() => self.pace.asked(now),
            None => {}
        }
    }

    /// The end of a code exchange, in `rdx join`'s words. The log names its kind only.
    fn answer(&mut self, entry: &Entry, result: Result<(), ExchangeError>, now: Duration) {
        if result.is_ok() {
            // The new pairing is listed at once, whoever is still told of it.
            self.pace.asked(now);
        }
        if let Err(
            ExchangeError::Transport
            | ExchangeError::ConnectTimeout
            | ExchangeError::ConnectRefused
            | ExchangeError::Tls
            | ExchangeError::Timeout,
        ) = result
        {
            // No exchange with that address: the next code a person sends goes to the
            // next address of the host.
            entry.turn();
        }
        if !entry.answered(result.is_ok()) {
            return;
        }
        match result {
            Ok(()) => {
                self.entry = None;
                let line = "directory pairing made".to_owned();
                self.log.notice(LogCategory::Session, line);
                self.events.on_pairing(PairingState::Paired);
            }
            Err(error) => {
                let line = format!("directory pairing failed kind={}", pairing::kind(error));
                self.log.notice(LogCategory::Session, line);
                let sentence = pairing::failed(error).to_owned();
                self.events.on_pairing(PairingState::Failed { sentence });
            }
        }
    }
}

/// This computer's addresses on its networks, as the shell lists its interfaces.
fn own_addresses(services: &dyn PlatformServices) -> Vec<IpAddr> {
    let interfaces = services.local_interfaces();
    let on_a_network = interfaces
        .iter()
        .filter(|interface| interface.is_up && !interface.is_tunnel);
    let addresses = on_a_network.flat_map(|interface| interface.addresses.iter());
    addresses.map(|address| address.address).collect()
}

/// The first half of a pass: this computer's addresses, the hosts that announce themselves
/// and the check of every saved pairing. The use of the store ends as this returns. Where
/// another process holds the store and `unlocked` names it (a directory that borrows the
/// role), the pairings are read there without the role, and none of their hosts is asked.
async fn read_local(
    sources: Arc<dyn Sources>,
    services: Arc<dyn PlatformServices>,
    held: Result<StoreUse, StoreError>,
    before: Remembered,
    unlocked: Option<PathBuf>,
) -> Local {
    let asked = spawn_blocking(move || (own_addresses(services.as_ref()), sources.nearby()));
    let (own, nearby) = asked.await.unwrap_or_else(|_| {
        let hosts = Vec::new();
        let search = Search::Incomplete;
        (Vec::new(), Nearby { hosts, search })
    });
    let Nearby { mut hosts, search } = nearby;
    // What is found at one of this computer's addresses runs on this computer.
    hosts.retain(|host| !host.routes.iter().any(|route| own.contains(&route.ip())));
    let announced: Vec<(String, Vec<SocketAddr>)> = hosts
        .iter()
        .filter_map(|host| Some((host.key_hint.clone()?, host.routes.clone())))
        .collect();
    let checked = match (held, unlocked) {
        (Ok(held), _) => pairing::check(held.helper(), &own, &announced, &before).await,
        (Err(StoreError::Timeout | StoreError::Busy), Some(root)) => {
            return read_unlocked(root, own, hosts, search).await;
        }
        // Another process holds the store: the library says so in its own words.
        (Err(StoreError::Timeout | StoreError::Busy), None) => {
            Err(io::ErrorKind::WouldBlock.into())
        }
        (Err(error), _) => Err(io::Error::other(error.to_string())),
    };
    let (saved, known, checked) = match checked {
        Ok(checked) => {
            let asked = (checked.found, checked.unasked);
            (Ok(checked.saved), Some(checked.known), Some(asked))
        }
        // Nothing says which host is a paired one: none is offered a pairing.
        Err(error) => (Err(error), None, None),
    };
    Local {
        own,
        hosts,
        search,
        saved,
        known,
        checked,
        unchecked: Vec::new(),
    }
}

/// The first half of a pass that could not have the store because another process holds it:
/// the pairings saved under `root`, read without the role and on a thread that may block,
/// each approved one unchecked (`pairing::unchecked`). A read that fails reads as no pairing
/// at all, as a pass that has no store does.
async fn read_unlocked(
    root: PathBuf,
    own: Vec<IpAddr>,
    hosts: Vec<NearbyHost>,
    search: Search,
) -> Local {
    let here = own.clone();
    let read = move || pairing::read_unlocked(&root).map(|saved| pairing::unchecked(saved, &here));
    let read = match spawn_blocking(read).await {
        Ok(read) => read.map_err(|error| io::Error::other(error.to_string())),
        Err(_) => Err(io::Error::other("the saved pairings were not read")),
    };
    let (saved, known, unchecked) = match read {
        Ok(read) => (Ok(read.saved), Some(read.known), read.joins),
        Err(error) => (Err(error), None, Vec::new()),
    };
    Local {
        own,
        hosts,
        search,
        saved,
        known,
        checked: None,
        unchecked,
    }
}

fn load_tracked(seen: Option<&std::path::Path>) -> Tracked {
    seen.and_then(|dir| tracked_devices::read(dir).ok())
        .unwrap_or_default()
}

fn effective_tracked(seen: Option<&std::path::Path>, cached: Tracked) -> Tracked {
    match seen {
        Some(dir) => tracked_devices::read(dir).unwrap_or(cached),
        None => cached,
    }
}

fn probe_tracked_for(mode: TailscaleFilterMode, tracked: &Tracked) -> Tracked {
    match mode {
        TailscaleFilterMode::All => Tracked::default(),
        TailscaleFilterMode::Tracked | TailscaleFilterMode::RdxHosts => tracked.clone(),
    }
}

async fn follow_changes_with(
    sources: Arc<dyn Sources>,
    ticked: mpsc::UnboundedSender<()>,
    initial_backoff: Duration,
    max_backoff: Duration,
) {
    let mut backoff = initial_backoff;
    let mut was_missing = false;
    loop {
        if ticked.is_closed() {
            return;
        }
        let lookup = sources.clone();
        let found = spawn_blocking(move || lookup.tailscale()).await;
        match found {
            Ok(Ok(tailscale)) => {
                backoff = initial_backoff;
                if was_missing {
                    was_missing = false;
                    if ticked.send(()).is_err() {
                        return;
                    }
                }
                let changes = tailscale.changes();
                let tx = ticked.clone();
                tokio::select! {
                    biased;
                    () = ticked.closed() => return,
                    () = forward(changes, move || tx.send(()).is_ok()) => {}
                }
            }
            Ok(Err(_)) => {
                was_missing = true;
            }
            Err(_) => return,
        }
        let wait = backoff;
        backoff = backoff.saturating_mul(2).min(max_backoff);
        tokio::select! {
            biased;
            () = ticked.closed() => return,
            () = tokio::time::sleep(wait) => {}
        }
    }
}

fn read_machines(
    sources: Arc<dyn Sources>,
    unasked: Vec<String>,
    own: Vec<IpAddr>,
    seen: Option<PathBuf>,
    saved: io::Result<SavedLan>,
    mode: TailscaleFilterMode,
    cached_tracked: Tracked,
) -> Option<Machines> {
    let tailscale = sources.tailscale().map(discovery::read_once);
    let none = tailscale.as_ref().err().cloned();
    let asked = tailscale.as_ref().ok().cloned();
    let probe = checks(sources, &tailscale);
    let seen_path = seen.as_deref();
    let tracked = effective_tracked(seen_path, cached_tracked);
    let probe_tracked = probe_tracked_for(mode, &tracked);
    let history = LoadedHistory::default();
    let listed = discovery::list(
        &probe_tracked,
        &unasked,
        tailscale,
        &own,
        seen_path,
        history,
        probe,
    );
    let mut report = listed.ok()?;
    discovery::merge_owner_devices(&mut report, saved);
    discovery::sort_devices(&mut report.devices);
    let rows = report.devices.iter().map(rows::DeviceRow::from_device);
    let devices: Vec<rows::DeviceRow> = rows.collect();
    let has_machines = devices
        .iter()
        .any(|row| row.source == SourceKind::Tailscale);
    Some(Machines {
        tailscale: said_of_tailscale(none, asked, has_machines),
        devices,
        tracked,
    })
}

fn checks(
    sources: Arc<dyn Sources>,
    tailscale: &Result<Arc<dyn LocalTailscale>, NoProgram>,
) -> impl Fn(PublicTarget, String) -> Probe {
    let asked = tailscale.as_ref().ok().cloned();
    move |target, _node| match asked.clone() {
        Some(tailscale) => sources.probe(target, tailscale),
        None => Box::pin(std::future::ready(Err(Error::DaemonUnavailable))),
    }
}

fn said_of_tailscale(
    none: Option<NoProgram>,
    asked: Option<Arc<dyn LocalTailscale>>,
    has_machines: bool,
) -> Option<String> {
    if has_machines {
        return None;
    }
    if let Some(none) = none {
        return Some(none.lines().join(" "));
    }
    let status = discovery::read_status(Ok(asked?));
    if let Ok(bytes) = &status {
        let causes = status_cause_lines(bytes);
        if !causes.is_empty() {
            return Some(causes.join(" "));
        }
    }
    match discovery::tailscale_state_from(&status) {
        TailscaleState::Running => None,
        TailscaleState::NotRunning => Some(TAILSCALE_NOT_RUNNING.to_owned()),
        TailscaleState::NotFound
        | TailscaleState::Refused
        | TailscaleState::EndpointRefused
        | TailscaleState::Unknown => Some(TAILSCALE_UNREAD.to_owned()),
    }
}

enum JsonValue {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Array(Vec<JsonValue>),
    Object(Vec<(String, JsonValue)>),
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self, depth: usize) -> Option<JsonValue> {
        if depth > 64 {
            return None;
        }
        self.skip_ws();
        match self.peek()? {
            b'{' => self.parse_object(depth + 1),
            b'[' => self.parse_array(depth + 1),
            b'"' => self.parse_string().map(JsonValue::String),
            b't' => self.eat(b"true").then_some(JsonValue::Bool(true)),
            b'f' => self.eat(b"false").then_some(JsonValue::Bool(false)),
            b'n' => self.eat(b"null").then_some(JsonValue::Null),
            b'-' | b'0'..=b'9' => self.parse_number().map(JsonValue::Number),
            _ => None,
        }
    }

    fn eat(&mut self, expected: &[u8]) -> bool {
        if self.bytes.get(self.pos..self.pos + expected.len()) == Some(expected) {
            self.pos += expected.len();
            true
        } else {
            false
        }
    }

    fn parse_string(&mut self) -> Option<String> {
        if self.peek()? != b'"' {
            return None;
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            match b {
                b'"' => return Some(out),
                b'\\' => {
                    let esc = *self.bytes.get(self.pos)?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hex = self.bytes.get(self.pos..self.pos + 4)?;
                            let hex_str = std::str::from_utf8(hex).ok()?;
                            let code = u32::from_str_radix(hex_str, 16).ok()?;
                            self.pos += 4;
                            if let Some(ch) = char::from_u32(code) {
                                out.push(ch);
                            }
                        }
                        _ => return None,
                    }
                }
                0x00..=0x1f => return None,
                _ if b < 0x80 => out.push(char::from(b)),
                _ => {
                    let start = self.pos - 1;
                    let rest = std::str::from_utf8(&self.bytes[start..]).ok()?;
                    let ch = rest.chars().next()?;
                    self.pos = start + ch.len_utf8();
                    out.push(ch);
                }
            }
        }
        None
    }

    fn parse_number(&mut self) -> Option<f64> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        let mut digits = false;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.pos += 1;
            digits = true;
        }
        if !digits {
            return None;
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        std::str::from_utf8(&self.bytes[start..self.pos])
            .ok()?
            .parse::<f64>()
            .ok()
    }

    fn parse_array(&mut self, depth: usize) -> Option<JsonValue> {
        self.pos += 1;
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Some(JsonValue::Array(items));
        }
        loop {
            items.push(self.parse_value(depth)?);
            self.skip_ws();
            match self.peek()? {
                b',' => self.pos += 1,
                b']' => {
                    self.pos += 1;
                    return Some(JsonValue::Array(items));
                }
                _ => return None,
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> Option<JsonValue> {
        self.pos += 1;
        let mut fields = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Some(JsonValue::Object(fields));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek()? != b':' {
                return None;
            }
            self.pos += 1;
            let value = self.parse_value(depth)?;
            fields.push((key, value));
            self.skip_ws();
            match self.peek()? {
                b',' => self.pos += 1,
                b'}' => {
                    self.pos += 1;
                    return Some(JsonValue::Object(fields));
                }
                _ => return None,
            }
        }
    }
}

fn object_field<'a>(fields: &'a [(String, JsonValue)], name: &str) -> Option<&'a JsonValue> {
    fields
        .iter()
        .rev()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value)
}

fn status_cause_lines(bytes: &[u8]) -> Vec<&'static str> {
    let mut parser = JsonParser::new(bytes);
    let Some(JsonValue::Object(root)) = parser.parse_value(0) else {
        return Vec::new();
    };
    let mut causes = Vec::new();
    if let Some(JsonValue::String(state)) = object_field(&root, "BackendState") {
        match state.as_str() {
            "Stopped" => causes.push("Tailscale is stopped on this computer."),
            "NeedsLogin" => causes.push("Tailscale is signed out on this computer."),
            "NeedsMachineAuth" => {
                causes.push("Tailscale is waiting for approval on this computer.");
            }
            _ => {}
        }
    }
    if let Some(JsonValue::Object(local)) = object_field(&root, "Self") {
        if matches!(object_field(local, "Expired"), Some(JsonValue::Bool(true))) {
            causes.push("This computer's Tailscale key has expired.");
        }
        if matches!(object_field(local, "Tags"), Some(JsonValue::Array(tags)) if !tags.is_empty()) {
            causes.push("This computer is a tagged Tailscale device, so no RDX host lets it in and it lets nobody in.");
        }
        if matches!(object_field(local, "Sharer"), Some(JsonValue::Number(sharer)) if *sharer != 0.0)
        {
            causes.push("This computer is a shared Tailscale device, so no RDX host lets it in and it lets nobody in.");
        }
    }
    causes
}

fn read_tailnet(
    sources: Arc<dyn Sources>,
    unasked: Vec<String>,
    was_offline: BTreeSet<String>,
    seen: Option<PathBuf>,
    mode: TailscaleFilterMode,
    cached_tracked: Tracked,
) -> Option<TailnetUpdate> {
    let tailscale = sources.tailscale().map(discovery::read_once);
    let probe = checks(sources, &tailscale);
    let seen_path = seen.as_deref();
    let tracked = effective_tracked(seen_path, cached_tracked);
    let probe_tracked = probe_tracked_for(mode, &tracked);
    discovery::tailnet_update(
        &probe_tracked,
        &unasked,
        &was_offline,
        tailscale,
        seen_path,
        probe,
    )
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_session::lan::discovery::POLICY_DENIED;
    use rdx_session::{Answer, Asked, Changes, NoAnswer, Peers, Proto, Subject};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn snapshot(records: usize, partial: bool, error: Option<i32>) -> Snapshot {
        let record = |id| Record {
            id,
            generation: 1,
            name: "Synthetic host".into(),
            routes: vec!["192.0.2.7:49379".parse().unwrap()],
            key_hint: None,
        };
        Snapshot {
            records: (0..records as u64).map(record).collect(),
            partial,
            error,
        }
    }

    struct StubTailscale {
        status: Vec<u8>,
        rx: Mutex<Option<mpsc::Receiver<()>>>,
    }

    impl LocalTailscale for StubTailscale {
        fn status(&self, _: Peers) -> Asked<'_, Answer> {
            Box::pin(std::future::ready(Answer::new(self.status.clone())))
        }

        fn whois(&self, _: Proto, _: Subject) -> Asked<'_, Answer> {
            Box::pin(std::future::ready(Err(NoAnswer::DaemonUnavailable)))
        }

        fn changes(&self) -> Changes {
            match self.rx.lock().unwrap().take() {
                Some(rx) => Changes::new(rx),
                None => Changes::none(),
            }
        }
    }

    struct FlakySources {
        attempts: AtomicUsize,
        fail_until: usize,
        rx: Mutex<Option<mpsc::Receiver<()>>>,
    }

    impl Sources for FlakySources {
        fn tailscale(&self) -> Result<Arc<dyn LocalTailscale>, NoProgram> {
            let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
            if attempt < self.fail_until {
                return Err(NoProgram::NotFound);
            }
            let rx = self.rx.lock().unwrap().take();
            Ok(Arc::new(StubTailscale {
                status: br#"{"BackendState":"Running"}"#.to_vec(),
                rx: Mutex::new(rx),
            }))
        }

        fn probe(&self, _: PublicTarget, _: Arc<dyn LocalTailscale>) -> Probe {
            Box::pin(std::future::ready(Err(Error::DaemonUnavailable)))
        }

        fn nearby(&self) -> Nearby {
            Nearby {
                hosts: Vec::new(),
                search: Search::Whole,
            }
        }
    }

    #[tokio::test]
    async fn supervised_follow_changes_recovers_after_startup_failure_and_forwards_ticks() {
        let (bus_tx, bus_rx) = mpsc::channel(1);
        let (tick_tx, mut tick_rx) = mpsc::unbounded_channel();
        let sources = Arc::new(FlakySources {
            attempts: AtomicUsize::new(0),
            fail_until: 2,
            rx: Mutex::new(Some(bus_rx)),
        });
        let handle = tokio::spawn(follow_changes_with(
            sources.clone(),
            tick_tx,
            Duration::from_millis(5),
            Duration::from_millis(10),
        ));
        let recovered = tokio::time::timeout(Duration::from_secs(2), tick_rx.recv()).await;
        assert_eq!(recovered.unwrap(), Some(()));
        assert!(sources.attempts.load(Ordering::SeqCst) >= 3);
        bus_tx.send(()).await.unwrap();
        let change_tick = tokio::time::timeout(Duration::from_secs(2), tick_rx.recv()).await;
        assert_eq!(change_tick.unwrap(), Some(()));
        drop(tick_rx);
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[test]
    fn said_of_tailscale_surfaces_tagged_shared_key_expired_and_backend_states() {
        let ask = |json: &str| {
            let ts: Arc<dyn LocalTailscale> = Arc::new(StubTailscale {
                status: json.as_bytes().to_vec(),
                rx: Mutex::new(None),
            });
            said_of_tailscale(None, Some(ts), false)
        };
        let tagged =
            ask(r#"{"BackendState":"Running","Self":{"ID":"s","UserID":1,"Tags":["tag:dev"]}}"#)
                .expect("tagged cause");
        assert!(tagged.contains("tagged"));

        let shared = ask(r#"{"BackendState":"Running","Self":{"ID":"s","UserID":1,"Sharer":42}}"#)
            .expect("shared cause");
        assert!(shared.contains("shared"));

        let expired =
            ask(r#"{"BackendState":"Running","Self":{"ID":"s","UserID":1,"Expired":true}}"#)
                .expect("expired cause");
        assert!(expired.contains("expired"));

        let signed_out = ask(r#"{"BackendState":"NeedsLogin"}"#).expect("signed out");
        assert!(signed_out.contains("signed out"));

        let approval = ask(r#"{"BackendState":"NeedsMachineAuth"}"#).expect("approval");
        assert!(approval.contains("approval"));

        let stopped = ask(r#"{"BackendState":"Stopped"}"#).expect("stopped");
        assert!(stopped.contains("stopped"));

        let healthy = ask(
            r#"{"BackendState":"Running","Self":{"ID":"s","UserID":1,"Expired":false,"Tags":[],"Sharer":0}}"#,
        );
        assert_eq!(healthy, None);
    }

    /// The check says what an empty or incomplete search cannot: that macOS has not been
    /// answered, or refuses the app. What the search says of itself comes first, and
    /// without a check's answer the search is read as it always was.
    #[test]
    fn what_the_apps_own_check_found_is_how_far_an_empty_or_incomplete_search_came() {
        use LocalNetwork::{Allowed, Denied, Unanswered};
        let refused = snapshot(0, true, Some(POLICY_DENIED));
        let (empty, found, starting) = (
            snapshot(0, false, None),
            snapshot(1, false, None),
            snapshot(0, true, None),
        );
        for checked in [None, Some(Allowed), Some(Denied), Some(Unanswered)] {
            assert_eq!(search_of(Some(&refused), checked), Search::Denied);
            assert_eq!(search_of(Some(&found), checked), Search::Whole);
        }
        assert_eq!(
            search_of(Some(&empty), Some(Unanswered)),
            Search::Unanswered
        );
        for checked in [None, Some(Allowed), Some(Denied)] {
            assert_eq!(search_of(Some(&empty), checked), Search::Whole);
        }
        for search in [Some(&starting), None] {
            assert_eq!(search_of(search, Some(Denied)), Search::Denied);
            for checked in [None, Some(Allowed), Some(Unanswered)] {
                assert_eq!(search_of(search, checked), Search::Incomplete);
            }
        }
    }
}
