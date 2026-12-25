//! The saved "keep media inside Tailscale" setting in a host that runs (the standalone Direct
//! session design, "Route rule"), and the addresses its sessions are offered.
//!
//! The loop that serves connections gives this runtime a turn on every pass. Each second it
//! reads the setting, away from the loop, and while a session is offered addresses it reads
//! this computer's interfaces with it. What it read goes into the host's [`Routes`].
//!
//! Every session's lists are made by this setting, and the host's report never says `inside` while such a session that came over Tailscale is offered a LAN
//! address. So the two directions of a change go in opposite orders:
//!
//! - Narrowing is put in effect first and said after, once nothing the host offers or
//!   listens on goes by the wider route.
//! - Widening is said first: the report is saved without `inside`, and only then is the
//!   wider route put in effect. While that save fails, the host stays narrow.
//!
//! A host starts narrow and says so at once, before it has read anything. A report that could
//! not be saved is saved again.
//!
//! The setting routes the media of a session that was already let in over Tailscale. It
//! admits nobody. A setting that cannot be read, a read that gives no answer in time and a
//! host that has read nothing yet all keep media inside Tailscale, the narrower route.

use crate::direct_paths::{self, Assigned, Routes};
use rdx_session::{
    access::{media::MediaRoute, MediaState},
    HostInstance,
};
use std::{net::IpAddr, sync::Arc, time::Duration};
use tokio::{task::JoinHandle, time::Instant};

/// How often the saved setting is read, and the interfaces with it while a session is
/// offered addresses.
const SETTING_READ: Duration = Duration::from_secs(1);

/// How long one read may take before the setting counts as unreadable.
const SETTING_WAIT: Duration = Duration::from_secs(3);

/// How long a report that could not be saved waits before it is saved again.
const REPORT_RETRY: Duration = Duration::from_secs(1);

/// One read of what the runtime goes by.
pub(crate) struct Read {
    pub route: MediaRoute,
    /// None when the interfaces were not asked for, or could not be read.
    pub assigned: Option<Vec<Assigned>>,
}

/// What the runtime reads and keeps outside itself. A host uses [`Installed`].
pub(crate) trait Places: Send + Sync + 'static {
    /// One read of the saved setting, and of this computer's interfaces when
    /// `with_addresses`. This waits for the disk and the system, so it is called away from
    /// the loop.
    fn read(&self, with_addresses: bool) -> Read;
    /// Saves which route the host gives right now. Whether it was saved. This waits for the
    /// disk for as long as the save takes, so it is called away from the loop.
    fn report(&self, state: MediaState) -> bool;
}

/// The installed channel's setting, this computer's interfaces and the host's report.
pub(crate) struct Installed {
    instance: HostInstance,
}

impl Installed {
    /// For the host with this hosting instance, which its report names.
    pub(crate) fn new(instance: HostInstance) -> Self {
        Self { instance }
    }
}

impl Places for Installed {
    fn read(&self, with_addresses: bool) -> Read {
        Read {
            route: rdx_session::access::media::installed(),
            assigned: with_addresses.then(direct_paths::assigned).flatten(),
        }
    }

    fn report(&self, state: MediaState) -> bool {
        rdx_session::access::report_tailscale_media(&self.instance, state)
    }
}

pub(crate) struct MediaRuntime<P: Places> {
    places: Arc<P>,
    routes: Arc<Routes>,
    /// The read under way, and whether it reads the interfaces too.
    reading: Option<(JoinHandle<Read>, bool)>,
    /// Whether the read under way went on for [`SETTING_WAIT`] and was gone by as one that
    /// gave no answer. What it ends with later is not gone by either: the file may have been
    /// replaced since it began, and believed, it could widen the route again after the owner
    /// narrowed it and was told so.
    is_given_up: bool,
    /// When the read under way, or else the last one, began. None before the first.
    began: Option<Instant>,
    /// Whether the setting, as it was last read, keeps media inside Tailscale. A host that
    /// read `false` is wide only once its report was saved without `inside`.
    wants_inside: bool,
    /// Whether the last read that ended was one of the interfaces too.
    has_read_addresses: bool,
    assigned: Vec<Assigned>,
    /// The addresses the local Tailscale gave this host as its own, as its listener last
    /// held any.
    tailnet: Vec<IpAddr>,
    /// What the saved report says. None when the last save failed or none was made.
    saved: Option<MediaState>,
    saving: Option<(MediaState, JoinHandle<bool>)>,
    /// No save is started before this, after one that failed.
    not_before: Instant,
}

impl<P: Places> MediaRuntime<P> {
    /// A runtime that has read nothing yet. It changes nothing of `routes`, which keep media
    /// inside Tailscale until something wider was read and said. The first turn reads.
    pub(crate) fn new(places: P, routes: Arc<Routes>) -> Self {
        Self {
            places: Arc::new(places),
            wants_inside: routes.keeps_inside(),
            routes,
            reading: None,
            is_given_up: false,
            began: None,
            has_read_addresses: false,
            assigned: Vec::new(),
            tailnet: Vec::new(),
            saved: None,
            saving: None,
            not_before: Instant::now(),
        }
    }

    /// What this host's report is to say now: what is true of the host, and never `inside`
    /// once the setting was read as wider, so that the report gives the word up before the
    /// host offers a LAN address.
    pub(crate) fn word(&self) -> MediaState {
        if self.wants_inside {
            self.routes.word()
        } else {
            MediaState::Any
        }
    }

    /// The host announced itself with `word`; `is_saved` is whether that report was saved.
    /// One that was not is saved from here.
    pub(crate) fn announced(&mut self, word: MediaState, is_saved: bool) {
        self.saved = is_saved.then_some(word);
    }

    /// One turn: takes a read that has ended, starts the next one when it is due, and saves
    /// the report when it says another word than the host's. `tailnet` is what the host's
    /// Tailscale listener holds now, empty while it holds nothing.
    pub(crate) async fn poll(&mut self, tailnet: &[IpAddr]) {
        if !tailnet.is_empty() && tailnet != self.tailnet {
            self.tailnet = tailnet.to_vec();
            self.publish();
        }
        self.follow_setting().await;
        self.follow_report().await;
    }

    async fn follow_setting(&mut self) {
        let now = Instant::now();
        let since_began = self.began.map(|began| now - began);
        let has_passed = |time: Duration| since_began.is_some_and(|since| since >= time);
        match self.reading.take() {
            Some((read, with_addresses)) if read.is_finished() => {
                match (read.await, std::mem::take(&mut self.is_given_up)) {
                    (Ok(read), false) => {
                        self.take_addresses(with_addresses, read.assigned);
                        self.take_route(read.route);
                    }
                    _ => self.take_route(MediaRoute::Unreadable),
                }
            }
            Some(reading) => {
                // No second read is started beside one that does not end.
                if has_passed(SETTING_WAIT) && !self.is_given_up {
                    self.is_given_up = true;
                    self.take_route(MediaRoute::Unreadable);
                }
                self.reading = Some(reading);
            }
            None => {
                // The interfaces are read only for a session that is offered addresses, and
                // at once when one opens: nothing else uses them.
                let with_addresses = self.routes.has_session();
                let is_first = self.began.is_none();
                let needs_addresses = with_addresses && !self.has_read_addresses;
                if is_first || needs_addresses || has_passed(SETTING_READ) {
                    let places = Arc::clone(&self.places);
                    let read = tokio::task::spawn_blocking(move || places.read(with_addresses));
                    self.began = Some(now);
                    self.reading = Some((read, with_addresses));
                }
            }
        }
    }

    /// The setting as one read gave it. Narrowing is put in effect here. Widening waits for
    /// the report ([`Self::follow_report`]).
    fn take_route(&mut self, route: MediaRoute) {
        self.wants_inside = route.keeps_inside();
        if self.wants_inside {
            self.routes.set_keeps_inside(true);
        }
    }

    /// The interfaces as one read gave them: none of a read that did not ask for them,
    /// since no session is offered any, and the ones before of a read that could not get
    /// them.
    fn take_addresses(&mut self, with_addresses: bool, assigned: Option<Vec<Assigned>>) {
        self.has_read_addresses = with_addresses;
        match assigned {
            Some(assigned) => self.assigned = assigned,
            None if with_addresses => {}
            None => self.assigned.clear(),
        }
        self.publish();
    }

    fn publish(&self) {
        let entries = direct_paths::entries(&self.assigned, &self.tailnet);
        self.routes.set_entries(entries);
    }

    /// Saves the host's word unless the report says it already, and puts the wider route in
    /// effect once the report was saved without `inside`. One save runs at a time and is
    /// waited for however long it takes, so a later save is never overtaken by the one
    /// before it.
    async fn follow_report(&mut self) {
        if let Some((value, save)) = self.saving.take_if(|(_, save)| save.is_finished()) {
            self.saved = save.await.unwrap_or(false).then_some(value);
            if self.saved.is_none() {
                self.not_before = Instant::now() + REPORT_RETRY;
            }
        }
        let is_said_wide = self.saving.is_none() && self.saved == Some(MediaState::Any);
        if !self.wants_inside && is_said_wide {
            self.routes.set_keeps_inside(false);
        }
        let word = self.word();
        let is_idle = self.saving.is_none() && Instant::now() >= self.not_before;
        if is_idle && self.saved != Some(word) {
            let places = Arc::clone(&self.places);
            let save = tokio::task::spawn_blocking(move || places.report(word));
            self.saving = Some((word, save));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    };
    use MediaState::{Any, Inside};

    /// A host's places for one test: a setting the test says and a report the test reads.
    struct Temporary {
        route: Mutex<MediaRoute>,
        /// What the report was saved as, in order.
        reports: Mutex<Vec<MediaState>>,
        /// How many of the next saves of the report fail.
        failing_saves: AtomicUsize,
        /// How long the next read takes.
        stall: Mutex<Duration>,
        reads: AtomicUsize,
        /// How many reads were of the interfaces too.
        address_reads: AtomicUsize,
    }

    impl Temporary {
        fn saying(route: MediaRoute) -> Arc<Self> {
            Arc::new(Self {
                route: Mutex::new(route),
                reports: Mutex::new(Vec::new()),
                failing_saves: AtomicUsize::new(0),
                stall: Mutex::new(Duration::ZERO),
                reads: AtomicUsize::new(0),
                address_reads: AtomicUsize::new(0),
            })
        }

        fn say(&self, route: MediaRoute) {
            *self.route.lock().unwrap() = route;
        }

        fn reports(&self) -> Vec<MediaState> {
            self.reports.lock().unwrap().clone()
        }
    }

    impl Places for Arc<Temporary> {
        fn read(&self, with_addresses: bool) -> Read {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.address_reads
                .fetch_add(usize::from(with_addresses), Ordering::SeqCst);
            let stall = std::mem::take(&mut *self.stall.lock().unwrap());
            std::thread::sleep(stall);
            let wired = Assigned {
                address: IpAddr::from([10, 0, 2, 10]),
                hardware_port: 1,
            };
            Read {
                route: *self.route.lock().unwrap(),
                assigned: with_addresses.then(|| vec![wired]),
            }
        }

        fn report(&self, state: MediaState) -> bool {
            let failing = self.failing_saves.load(Ordering::SeqCst);
            if failing > 0 {
                self.failing_saves.store(failing - 1, Ordering::SeqCst);
                return false;
            }
            self.reports.lock().unwrap().push(state);
            true
        }
    }

    type Runtime = MediaRuntime<Arc<Temporary>>;

    fn run<T: std::future::Future<Output = ()>>(test: T) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(test);
    }

    /// A host that announced itself, with its report saved, over places that say `route`.
    fn announced(route: MediaRoute) -> (Arc<Temporary>, Arc<Routes>, Runtime) {
        let places = Temporary::saying(route);
        let routes = Routes::new();
        let mut media = Runtime::new(Arc::clone(&places), Arc::clone(&routes));
        media.announced(media.word(), true);
        (places, routes, media)
    }

    /// Longer than the time between two reads: the setting was read again within it.
    const A_READ: Duration = Duration::from_millis(1500);
    /// Long enough for a save that is due to be made and taken.
    const A_SAVE: Duration = Duration::from_millis(300);

    /// Gives the runtime turns the way the loop does, for `time`.
    async fn turns(media: &mut Runtime, time: Duration) {
        let until = Instant::now() + time;
        while Instant::now() < until {
            media.poll(&[]).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        media.poll(&[]).await;
    }

    /// A host has put nothing wider in effect when it starts, so it says `inside` at once,
    /// before it read anything. What it then reads decides: a setting that lets media out is
    /// said and put in effect, and one that keeps it inside, or cannot be read, changes
    /// nothing and saves nothing again.
    #[test]
    fn a_host_starts_inside_and_then_goes_by_the_setting_it_reads() {
        run(async {
            for (route, reports, keeps_inside) in [
                (MediaRoute::Any, vec![Any], false),
                (MediaRoute::InsideTailscale, vec![], true),
                (MediaRoute::Unreadable, vec![], true),
            ] {
                let (places, routes, mut media) = announced(route);
                assert_eq!(media.word(), Inside);
                assert_eq!(places.reads.load(Ordering::SeqCst), 0);
                turns(&mut media, A_READ).await;
                assert_eq!(places.reports(), reports);
                assert_eq!(routes.keeps_inside(), keeps_inside);
            }
        });
    }

    /// Widening is said before it is done: while the report cannot be saved without
    /// `inside`, the host offers a session that came over Tailscale no LAN address, and it
    /// does once the report was saved.
    #[test]
    fn a_host_lets_media_out_only_once_its_report_no_longer_says_inside() {
        run(async {
            let (places, routes, mut media) = announced(MediaRoute::InsideTailscale);
            let offer = routes.open(false);
            turns(&mut media, A_READ).await;

            places.failing_saves.store(usize::MAX, Ordering::SeqCst);
            places.say(MediaRoute::Any);
            turns(&mut media, A_READ + REPORT_RETRY).await;
            assert!(places.reports().is_empty(), "the save fails");
            assert!(routes.keeps_inside());
            assert!(offer.list().entries.is_empty(), "no LAN address yet");

            places.failing_saves.store(0, Ordering::SeqCst);
            turns(&mut media, REPORT_RETRY * 2).await;
            assert_eq!(places.reports(), [Any]);
            assert_eq!(offer.list().entries.len(), 1);
        });
    }

    /// Narrowing is done before it is said: a change to `inside` while a session holds the
    /// wide list is put in effect at the next read, and the report keeps `any` until that
    /// session's controller holds the list of the new setting.
    #[test]
    fn a_host_says_inside_only_once_the_open_session_went_by_it() {
        run(async {
            let (places, routes, mut media) = announced(MediaRoute::Any);
            let offer = routes.open(false);
            turns(&mut media, A_READ).await;
            let wide = offer.list();
            assert_eq!(wide.entries.len(), 1);
            offer.went_by(wide.turn);
            assert_eq!(places.reports(), [Any]);

            places.say(MediaRoute::Unreadable);
            turns(&mut media, A_READ).await;
            assert!(routes.keeps_inside());
            assert_eq!(places.reports(), [Any], "the session holds the wide list");
            let narrow = offer.list();
            assert!(narrow.entries.is_empty());
            offer.went_by(narrow.turn);
            turns(&mut media, A_SAVE).await;
            assert_eq!(places.reports(), [Any, Inside]);
        });
    }

    /// A read of the setting that gives no answer in time changes nothing of a host that
    /// keeps media inside, and no second read is started beside the one that goes on. Once
    /// that one has ended, a later read is gone by again.
    #[test]
    fn a_read_that_goes_on_too_long_is_not_read_again_beside_it() {
        run(async {
            let (places, routes, mut media) = announced(MediaRoute::Any);
            let beside = SETTING_READ + Duration::from_millis(500);
            *places.stall.lock().unwrap() = SETTING_WAIT + beside + A_SAVE;
            turns(&mut media, SETTING_WAIT + beside).await;
            assert_eq!(places.reads.load(Ordering::SeqCst), 1);
            assert!(routes.keeps_inside() && places.reports().is_empty());
            turns(&mut media, A_SAVE + A_READ).await;
            assert_eq!(places.reports(), [Any]);
        });
    }

    /// A report that could not be saved may still say the route before, so it is saved
    /// again, also the one the host announced itself with.
    #[test]
    fn a_report_that_was_not_saved_is_saved_again() {
        run(async {
            let places = Temporary::saying(MediaRoute::InsideTailscale);
            let mut media = Runtime::new(Arc::clone(&places), Routes::new());
            media.announced(Inside, false);
            places.failing_saves.store(2, Ordering::SeqCst);
            turns(&mut media, A_SAVE).await;
            assert!(places.reports().is_empty());
            turns(&mut media, REPORT_RETRY * 3).await;
            assert_eq!(places.reports(), [Inside]);
        });
    }

    /// This computer's interfaces are read only for a session that is offered addresses: not
    /// by a host without one, at once when one opens, and no longer when it has ended.
    #[test]
    fn the_interfaces_are_read_only_while_a_session_is_offered_addresses() {
        run(async {
            let (places, routes, mut media) = announced(MediaRoute::Any);
            let address_reads = || places.address_reads.load(Ordering::SeqCst);
            turns(&mut media, A_READ).await;
            assert_eq!(address_reads(), 0);

            let offer = routes.open(true);
            turns(&mut media, A_SAVE).await;
            assert_eq!(offer.list().entries.len(), 1, "read as the session opened");

            drop(offer);
            turns(&mut media, A_READ).await;
            let before = address_reads();
            turns(&mut media, A_READ).await;
            assert_eq!(address_reads(), before);
            assert!(routes.open(true).list().entries.is_empty());
        });
    }
}
