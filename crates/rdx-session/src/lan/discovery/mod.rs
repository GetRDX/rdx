use std::{
    net::SocketAddr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub id: u64,
    pub generation: u64,
    pub name: String,
    pub routes: Vec<SocketAddr>,
    pub key_hint: Option<String>,
}
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub records: Vec<Record>,
    pub partial: bool,
    /// The system's own code for why it is not browsing, where it gave one: on macOS the
    /// DNS-SD error a browse ended with. A snapshot with one is partial.
    pub error: Option<i32>,
}
impl Snapshot {
    /// Whether the system refuses to browse for this program ([`POLICY_DENIED`]).
    pub fn is_denied(&self) -> bool {
        self.error == Some(POLICY_DENIED)
    }
}
/// DNS-SD's `kDNSServiceErr_PolicyDenied`: macOS does not let the app this program belongs
/// to use the local network (System Settings > Privacy & Security > Local Network). It is
/// what a browse or a registration ends with, and the only sign of that choice: there is no
/// way to ask for it.
pub const POLICY_DENIED: i32 = -65570;

/// What macOS answers this program when it asks to use the local network (System Settings >
/// Privacy & Security > Local Network), as the program's own check finds it
/// ([`LocalNetworkWatch`]). Only macOS asks: elsewhere nothing is checked and none is known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalNetwork {
    /// macOS lets the program use the local network.
    Allowed,
    /// macOS refuses it ([`POLICY_DENIED`]).
    Denied,
    /// macOS has not been answered: its question may still be up, or may never have been
    /// shown. It says nothing then, and a search just finds nothing.
    Unanswered,
}

/// The service type the check announces and browses for, which each macOS app declares in
/// its `NSBonjourServices` beside `_rdx._tcp`. It is not `_rdx._tcp`: an announcement of that
/// type would make the program look like a host to every other viewer while it lasts.
pub const CHECK_SERVICE: &std::ffi::CStr = c"_rdx-lncheck._tcp";

/// How long after a check began another may begin for a search that came back empty.
const RECHECK_AFTER: Duration = Duration::from_secs(30);

/// When the program checks: once as whatever keeps the watch starts, and again only for a
/// search that came back empty, while no check found it allowed, and no sooner than
/// [`RECHECK_AFTER`] after the last one began. Never for every search: a search that finds
/// computers needs no check, and one that finds nothing every few seconds would otherwise
/// announce every few seconds.
#[derive(Default)]
struct CheckPace {
    began: Option<Instant>,
}

impl CheckPace {
    /// Whether the first check begins at `now`.
    fn first(&mut self, now: Instant) -> bool {
        let is_first = self.began.is_none();
        self.began.get_or_insert(now);
        is_first
    }

    /// Whether a check begins at `now` for a search that came back empty, where the last
    /// check came to `checked`.
    fn again(&mut self, now: Instant, checked: Option<LocalNetwork>) -> bool {
        let is_due = self.began.is_some_and(|began| now >= began + RECHECK_AFTER);
        let is_again = checked != Some(LocalNetwork::Allowed) && is_due;
        if is_again {
            self.began = Some(now);
        }
        is_again
    }
}

/// What is known now, of what the last check came to (`checked`) and of what the program's
/// own search shows (`search`, where it runs one). The search is the newer word: macOS
/// refuses a browse of a program it refuses, and tells only a program it allows of an
/// announcement on the network. A whole search after a check that macOS refused is a search
/// macOS let through, so the person allowed the program since. A whole and empty search says
/// nothing more: it is what macOS gives a program it has not answered.
#[cfg(any(target_os = "macos", test))]
fn known(checked: Option<LocalNetwork>, search: Option<&Snapshot>) -> Option<LocalNetwork> {
    match search {
        Some(search) if search.is_denied() => Some(LocalNetwork::Denied),
        Some(search) if !search.records.is_empty() => Some(LocalNetwork::Allowed),
        Some(search) if !search.partial && checked == Some(LocalNetwork::Denied) => {
            Some(LocalNetwork::Allowed)
        }
        _ => checked,
    }
}

/// Whether macOS lets this program use the local network, by the program's own check (on
/// macOS: `native::Check`), and when to check again ([`CheckPace`]). The check announces
/// something on the network for a moment, so it is made only as the pace says. Every call
/// returns at once: the check runs on a thread of its own.
#[derive(Default)]
pub struct LocalNetworkWatch {
    pace: CheckPace,
    /// What the last check that came to an answer found.
    checked: Option<LocalNetwork>,
    #[cfg(target_os = "macos")]
    running: Option<native::Check>,
}

impl LocalNetworkWatch {
    pub fn new() -> Self {
        Self::default()
    }

    /// Checks, unless this watch has checked before: once for each start of whatever keeps
    /// it. Asking is what makes macOS show its question to an app it has not asked yet, so
    /// an app with windows begins while one is on screen.
    pub fn begin(&mut self) {
        if self.pace.first(Instant::now()) {
            self.check();
        }
    }

    /// The program's own search came back whole with nothing on it: checks again where the
    /// pace says ([`CheckPace::again`]).
    pub fn found_nothing(&mut self) {
        if !self.is_running() && self.pace.again(Instant::now(), self.checked) {
            self.check();
        }
    }

    /// The person asked to check again: checks now, whatever the pace says, unless a check
    /// runs already. The pace then counts from this check.
    pub fn check_now(&mut self) {
        if !self.is_running() {
            self.pace.began = Some(Instant::now());
            self.check();
        }
    }

    fn is_running(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.running.is_some()
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    fn check(&mut self) {
        #[cfg(target_os = "macos")]
        {
            self.running = native::Check::start().ok();
        }
    }

    /// What is known now ([`known`]), with `search` the program's own search where it runs
    /// one. None where nothing is: before the first check has an answer, after a check that
    /// could not be made, and on every platform but macOS.
    pub fn answer(&mut self, search: Option<&Snapshot>) -> Option<LocalNetwork> {
        #[cfg(target_os = "macos")]
        {
            let came_to = self.running.as_ref().and_then(native::Check::answer);
            if let Some(came_to) = came_to {
                self.running = None;
                // A check that could not be made takes back nothing that one before found.
                self.checked = came_to.or(self.checked);
            }
            known(self.checked, search)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = search;
            None
        }
    }
}

pub struct Browser {
    snapshot: Arc<Mutex<Snapshot>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}
impl Browser {
    pub fn start() -> std::io::Result<Self> {
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        {
            let snapshot = Arc::new(Mutex::new(Snapshot {
                records: Vec::new(),
                partial: cfg!(any(target_os = "linux", target_os = "windows")),
                error: None,
            }));
            let stop = Arc::new(AtomicBool::new(false));
            let output = snapshot.clone();
            let stopped = stop.clone();
            let thread = std::thread::Builder::new()
                .name("rdx-bonjour-browser".into())
                .spawn(move || native::browse(output, stopped))?;
            Ok(Self {
                snapshot,
                stop,
                thread: Some(thread),
            })
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "LAN discovery is unavailable on this platform",
        ))
    }
    pub fn snapshot(&self) -> Snapshot {
        self.snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}
impl Drop for Browser {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(feature = "host")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublicationState {
    Pending,
    Available,
    Unavailable,
}

#[cfg(feature = "host")]
pub struct Publisher {
    send: std::sync::mpsc::SyncSender<Publication>,
    thread: Option<JoinHandle<bool>>,
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    stop: Arc<AtomicBool>,
    /// The system's code for the announcement it refuses, and zero while it refuses none.
    #[cfg(target_os = "macos")]
    refused: Arc<std::sync::atomic::AtomicI32>,
}
#[cfg(feature = "host")]
#[cfg(any(target_os = "linux", target_os = "windows"))]
fn bounded_endpoints(endpoints: &[SocketAddr]) -> (Vec<SocketAddr>, bool) {
    let mut sorted = endpoints.to_vec();
    sorted.sort();
    sorted.dedup();
    let truncated = sorted.len() > publication::MAX_ENDPOINTS;
    sorted.truncate(publication::MAX_ENDPOINTS);
    (sorted, truncated)
}
// The payload is consumed by the cfg-gated native worker. Other platforms keep
// the channel shape so Publisher can preserve its explicit Unsupported API.
#[cfg(feature = "host")]
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", target_os = "windows")),
    allow(dead_code)
)]
struct Publication {
    endpoints: Vec<SocketAddr>,
    key_hint: String,
    done: std::sync::mpsc::SyncSender<PublicationState>,
}
#[cfg(feature = "host")]
impl Publisher {
    pub fn start() -> std::io::Result<Self> {
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        {
            let (send, receive) = std::sync::mpsc::sync_channel(1);
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            let stop = Arc::new(AtomicBool::new(false));
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            let stopped = stop.clone();
            #[cfg(target_os = "macos")]
            let refused = Arc::new(std::sync::atomic::AtomicI32::new(0));
            #[cfg(target_os = "macos")]
            let refusal = refused.clone();
            let thread = std::thread::Builder::new()
                .name("rdx-bonjour-publisher".into())
                .spawn(move || {
                    #[cfg(target_os = "macos")]
                    {
                        native::publish(receive, &refusal);
                        true
                    }
                    #[cfg(target_os = "linux")]
                    {
                        linux_publish::publish(receive, stopped)
                    }
                    #[cfg(target_os = "windows")]
                    {
                        native::publish(receive, stopped)
                    }
                })?;
            Ok(Self {
                send,
                thread: Some(thread),
                #[cfg(any(target_os = "linux", target_os = "windows"))]
                stop,
                #[cfg(target_os = "macos")]
                refused,
            })
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "LAN publication is unavailable on this platform",
        ))
    }
    /// Whether the system refuses the announcement because it does not allow this program on
    /// the local network ([`POLICY_DENIED`]). `reconcile` answers `Unavailable` then, as for
    /// every other failure, and this says which one it is. Only macOS says so.
    pub fn is_denied(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.refused.load(Ordering::Acquire) == POLICY_DENIED
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }
    /// Asks the system to announce `endpoints` and waits up to two seconds for where that
    /// stands. The wait holds the calling thread, so a thread that serves connections asks
    /// with [`Self::ask`] and waits elsewhere.
    pub fn reconcile(&self, endpoints: &[SocketAddr], key: &[u8]) -> PublicationState {
        self.ask(endpoints, key).answer()
    }
    /// Asks the system to announce `endpoints`, without waiting for its answer.
    pub fn ask(&self, endpoints: &[SocketAddr], key: &[u8]) -> Asked {
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        let (endpoints, truncated) = bounded_endpoints(endpoints);
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        let endpoints: Vec<_> = endpoints.iter().copied().take(32).collect();
        let (done, receive) = std::sync::mpsc::sync_channel(1);
        let is_sent = self
            .send
            .try_send(Publication {
                endpoints,
                key_hint: key_digest(key),
                done,
            })
            .is_ok();
        Asked {
            answer: is_sent.then_some(receive),
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            truncated,
        }
    }
    pub fn shutdown(&mut self) -> bool {
        if self.thread.is_none() {
            return true;
        }
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        self.stop.store(true, Ordering::Release);
        let (closed, _) = std::sync::mpsc::sync_channel(1);
        self.send = closed;
        let thread = self.thread.take().expect("checked above");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        while !thread.is_finished() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        thread.is_finished() && thread.join().is_ok_and(|withdrawn| withdrawn)
    }
}
#[cfg(feature = "host")]
impl Drop for Publisher {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}
/// A request [`Publisher::ask`] made, whose answer is yet to be waited for.
#[cfg(feature = "host")]
pub struct Asked {
    /// None where the request could not be made.
    answer: Option<std::sync::mpsc::Receiver<PublicationState>>,
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    truncated: bool,
}
#[cfg(feature = "host")]
impl Asked {
    /// Where the announcement stands, as the system says within two seconds. One that says
    /// nothing in time, or was not asked, is unavailable. The wait holds the calling thread.
    pub fn answer(self) -> PublicationState {
        let Some(answer) = self.answer else {
            return PublicationState::Unavailable;
        };
        let state = answer
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap_or(PublicationState::Unavailable);
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        if self.truncated && state == PublicationState::Available {
            return PublicationState::Unavailable;
        }
        state
    }
}
/// A publisher whose system answers each request only after `delay`, as a DNS-SD service
/// that is busy does. The listener's tests that use it run on macOS and Linux.
#[cfg(all(test, feature = "host"))]
#[cfg(any(target_os = "macos", target_os = "linux"))]
impl Publisher {
    pub(in crate::lan) fn answering_after(delay: std::time::Duration) -> Self {
        let (send, receive) = std::sync::mpsc::sync_channel::<Publication>(1);
        let thread = std::thread::spawn(move || {
            while let Ok(publication) = receive.recv() {
                std::thread::sleep(delay);
                let _ = publication.done.send(PublicationState::Available);
            }
            true
        });
        Self {
            send,
            thread: Some(thread),
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            stop: Default::default(),
            #[cfg(target_os = "macos")]
            refused: Default::default(),
        }
    }
}
pub fn key_digest(key: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, key)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
pub fn eligible_route(route: SocketAddr) -> bool {
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    {
        policy::eligible_route(route)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = route;
        false
    }
}
/// The addresses this computer itself has on the networks a route may lie in
/// ([`eligible_route`]): one for each of its interfaces there, so a computer on Wi-Fi and
/// Ethernet has two. Whatever is found at one of them runs on this computer, whatever name
/// it announces, and no other computer is found there. None where they cannot be read.
pub fn own_addresses() -> Vec<std::net::IpAddr> {
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    {
        let interfaces = policy::interfaces().into_iter();
        interfaces.map(|interface| interface.ip.into()).collect()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Vec::new()
    }
}
#[cfg(target_os = "macos")]
mod native;

#[cfg(feature = "host")]
#[cfg(target_os = "linux")]
mod linux_publish;
#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod native;
#[cfg(target_os = "windows")]
#[path = "windows.rs"]
mod native;
#[cfg(target_os = "windows")]
pub(in crate::lan) use native::computer_name;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod policy;
#[cfg(feature = "host")]
#[cfg(any(target_os = "linux", target_os = "windows"))]
mod publication;
#[cfg(feature = "host")]
#[cfg(any(target_os = "windows", test))]
mod windows_register;
#[cfg(any(target_os = "windows", test))]
mod windows_state;

#[cfg(test)]
mod tests {
    use super::*;

    fn search(records: u64, partial: bool, error: Option<i32>) -> Snapshot {
        let record = |id| Record {
            id,
            generation: 1,
            name: "Synthetic host".into(),
            routes: vec!["192.0.2.40:49379".parse().unwrap()],
            key_hint: None,
        };
        Snapshot {
            records: (0..records).map(record).collect(),
            partial,
            error,
        }
    }

    /// A check announces something on the network for a moment: once as the watch starts,
    /// and later only for a search that came back empty, while no check found the program
    /// allowed, and no sooner than its pause after the last one began.
    #[test]
    fn a_check_is_made_once_at_the_start_and_again_only_for_an_empty_search_after_its_pause() {
        use LocalNetwork::{Allowed, Denied, Unanswered};
        let start = Instant::now();
        let mut pace = CheckPace::default();
        assert!(!pace.again(start + RECHECK_AFTER, None), "before the first");
        assert!(pace.first(start) && !pace.first(start + RECHECK_AFTER));
        let almost = start + RECHECK_AFTER - Duration::from_millis(1);
        assert!(!pace.again(almost, Some(Unanswered)));
        assert!(!pace.again(start + RECHECK_AFTER, Some(Allowed)));
        assert!(pace.again(start + RECHECK_AFTER, Some(Unanswered)));
        // The pause counts from the check that just began.
        let next = start + RECHECK_AFTER * 2;
        assert!(!pace.again(next - Duration::from_millis(1), None));
        assert!(pace.again(next, Some(Denied)));
        assert!(
            pace.again(next + RECHECK_AFTER, None),
            "a check with no answer"
        );
    }

    /// The program's own search is the newer word on what macOS allows; where it says
    /// nothing, the check's answer stands.
    #[test]
    fn what_the_programs_own_search_shows_comes_before_what_the_last_check_found() {
        use LocalNetwork::{Allowed, Denied, Unanswered};
        let refused = search(0, true, Some(POLICY_DENIED));
        let found = search(1, false, None);
        let (empty, starting) = (search(0, false, None), search(0, true, None));
        for checked in [None, Some(Allowed), Some(Denied), Some(Unanswered)] {
            assert_eq!(known(checked, Some(&refused)), Some(Denied));
            assert_eq!(known(checked, Some(&found)), Some(Allowed));
            assert_eq!(known(checked, Some(&starting)), checked);
            assert_eq!(known(checked, None), checked);
        }
        // A whole list after a refusal is a search macOS let through; after anything else
        // it is what a program macOS has not answered is given too.
        assert_eq!(known(Some(Denied), Some(&empty)), Some(Allowed));
        assert_eq!(known(Some(Unanswered), Some(&empty)), Some(Unanswered));
        assert_eq!(known(None, Some(&empty)), None);
    }
}
