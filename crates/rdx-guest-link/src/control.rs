//! The host side of guest links asked over a local control connection
//! (`rdx_control::guest`): one [`GuestService`] for the process, started at the first request,
//! and one link for each connection that asked. A link goes when its connection does.
//!
//! The running RDX Host is asked over its control socket on a Mac and its control pipe on
//! Windows; `rdx host guest` on Linux asks a host of this kind in its own process, over a socket
//! pair.

use std::{
    collections::HashMap,
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender, SyncSender, TrySendError},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
};

use rdx_control::guest::{
    GuestLinkReports, GuestLinkRequest, GuestLinks, GuestOpenRefusal, GuestPresence, GuestReport,
    GuestSound,
};
use rdx_guest::{Control, LinkId};
use zeroize::Zeroizing;

use crate::{
    GuestService, LinkEvent, LinkEventKind, MintRefusal, MintRequest, ServiceConfig, SharedDesktop,
    WebConfig, WebEvent, WebHandle,
};

/// Starts the service at the first request: the host's config and its screen. A refusal is
/// said to that request, and the next request tries again.
pub type Start =
    Box<dyn FnMut() -> Result<(ServiceConfig, Box<dyn SharedDesktop>), GuestOpenRefusal> + Send>;

/// Told what the host holds of guest links each time that changes: `None` once it holds none.
pub type OnState = Box<dyn Fn(Option<GuestLinks>) + Send>;

/// Told each thing the host's Web Connect standby does, on a thread of its own.
pub type OnWeb = Box<dyn Fn(WebEvent) + Send>;

enum Message {
    Request(GuestLinkRequest),
    /// Start the Web Connect standby, or with None stop it.
    Web(Option<Box<(WebConfig, OnWeb)>>),
    /// A Web Connect report forwarder finished (`Stopped` was delivered and `web_running` cleared).
    WebEnded(u64),
    Event(LinkEvent),
    /// The connection that asked for this link turned it off or went.
    Left(LinkId),
    /// Live host-side bilateral Direct UDP P2P consent toggle.
    DirectP2p(bool),
    /// Live host-side Web Connect reverse microphone enable/disable toggle.
    WebMic(bool),
    Stop,
}

/// The guest-link host of a process. Its own thread answers every request and reports every
/// link; nothing here blocks its caller but [`GuestHost::join`].
pub struct GuestHost {
    messages: Sender<Message>,
    direct_p2p: Arc<AtomicBool>,
    web_mic: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl GuestHost {
    pub fn start(start: Start, on_state: OnState) -> io::Result<Self> {
        let (messages, inbox) = mpsc::channel();
        let direct_p2p = Arc::new(AtomicBool::new(false));
        let web_mic = Arc::new(AtomicBool::new(false));
        let own = messages.clone();
        let broker_p2p = Arc::clone(&direct_p2p);
        let broker_web_mic = Arc::clone(&web_mic);
        let thread = thread::Builder::new()
            .name("rdx-guest-host".into())
            .spawn(move || {
                Broker::new(start, on_state, own, broker_p2p, broker_web_mic).run(&inbox)
            })?;
        Ok(Self {
            messages,
            direct_p2p,
            web_mic,
            thread: Some(thread),
        })
    }

    /// Sets live host-side consent for bilateral Direct UDP P2P on guest links (default `false`).
    pub fn set_direct_p2p(&self, allow: bool) {
        self.direct_p2p.store(allow, Ordering::Release);
        let _ = self.messages.send(Message::DirectP2p(allow));
    }

    /// Returns a lock-free closure to toggle live host-side Direct UDP P2P consent from another
    /// thread.
    pub fn direct_p2p_setter(&self) -> impl Fn(bool) + Send + Sync + 'static {
        let messages = self.messages.clone();
        let flag = Arc::clone(&self.direct_p2p);
        move |allow| {
            flag.store(allow, Ordering::Release);
            let _ = messages.send(Message::DirectP2p(allow));
        }
    }

    /// Sets whether Web Connect sessions offer reverse microphone forwarding (default `false`,
    /// fail-closed).
    pub fn set_web_mic(&self, allow: bool) {
        self.web_mic.store(allow, Ordering::Release);
        let _ = self.messages.send(Message::WebMic(allow));
    }

    /// Returns a lock-free closure to toggle Web Connect reverse microphone forwarding from
    /// another thread.
    pub fn web_mic_setter(&self) -> impl Fn(bool) + Send + Sync + 'static {
        let messages = self.messages.clone();
        let flag = Arc::clone(&self.web_mic);
        move |allow| {
            flag.store(allow, Ordering::Release);
            let _ = messages.send(Message::WebMic(allow));
        }
    }

    /// Hands requests to this host. It never blocks: a request this host can no longer take
    /// is dropped, which tells its asker so.
    pub fn deliverer(&self) -> impl Fn(GuestLinkRequest) + Send + Sync + 'static {
        let messages = self.messages.clone();
        move |request| {
            let _ = messages.send(Message::Request(request));
        }
    }

    /// What starts and stops the standby ([`Self::serve_web`]) from another thread. It never
    /// blocks.
    pub fn web_server(&self) -> impl Fn(Option<(WebConfig, OnWeb)>) + Send + Sync + 'static {
        let messages = self.messages.clone();
        move |web| {
            let _ = messages.send(Message::Web(web.map(Box::new)));
        }
    }

    /// Starts this host's Web Connect standby (`crate::web_host`) on its service, telling
    /// `on_web` what it does, or with None stops it, which ends a web session at once. A standby
    /// that runs is stopped first. A standby that cannot start, because the service cannot, is
    /// told `Stopped` at once. It does not wait.
    pub fn serve_web(&self, web: Option<(WebConfig, OnWeb)>) {
        let _ = self.messages.send(Message::Web(web.map(Box::new)));
    }

    /// Asks the host to turn every link off and stop its service. It does not wait.
    pub fn stop(&self) {
        let _ = self.messages.send(Message::Stop);
    }

    /// Whether the host's thread has ended, its service stopped and its screen let go.
    pub fn is_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// Stops the host and waits for it. Call it from a thread that runs no async work and
    /// that the screen does not wait on.
    pub fn join(mut self) {
        self.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for GuestHost {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The words for one asker that its writer has not sent yet. An asker with this many waiting
/// is not reading, and its link is turned off.
const ASKER_WORDS: usize = 32;

/// A word to one asker.
enum Word {
    Report(GuestReport),
    /// The link's address, which carries its secret.
    Ready(Zeroizing<String>),
}

/// The asker of one live link. Its words go out through a writer thread of its own, so an
/// asker that does not read holds up only its own link: not the other links, and not a stop.
struct Asker {
    words: SyncSender<Word>,
    /// Sent once, when the link first waits at the splice and, for a link billing should know
    /// of, billing has registered it; then wiped.
    url: Option<Zeroizing<String>>,
    has_waited: bool,
    awaits_registration: bool,
}

impl Asker {
    /// Starts the writer of `reports`. Its connection closes once every word handed to it is
    /// sent, or one could not be, which ends the asker's wait too.
    fn start(
        reports: GuestLinkReports,
        short: String,
        url: Zeroizing<String>,
        is_billed: bool,
    ) -> io::Result<Self> {
        let (words, waiting) = mpsc::sync_channel(ASKER_WORDS);
        thread::Builder::new()
            .name("rdx-guest-words".into())
            .spawn(move || write_words(reports, &short, &waiting))?;
        Ok(Self {
            words,
            url: Some(url),
            has_waited: false,
            awaits_registration: is_billed,
        })
    }

    /// Notes what `kind` says of the link and, once it waits at the splice and billing (if
    /// asked) has registered it, sends its address. False when the asker fell behind.
    fn hear(&mut self, kind: LinkEventKind) -> bool {
        if !self.say(Word::Report(kind.into())) {
            return false;
        }
        match kind {
            LinkEventKind::Waiting => self.has_waited = true,
            LinkEventKind::Registered => self.awaits_registration = false,
            _ => return true,
        }
        if !self.has_waited || self.awaits_registration {
            return true;
        }
        match self.url.take() {
            Some(url) => self.say(Word::Ready(url)),
            None => true,
        }
    }

    /// Hands `word` to the writer. False when the asker has fallen behind or is gone.
    fn say(&self, word: Word) -> bool {
        match self.words.try_send(word) {
            Ok(()) => true,
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => false,
        }
    }
}

fn write_words(mut reports: GuestLinkReports, short: &str, waiting: &Receiver<Word>) {
    for word in waiting {
        let sent = match word {
            Word::Report(report) => reports.report(short, report),
            Word::Ready(url) => reports.ready(short, &url),
        };
        if sent.is_err() {
            break;
        }
    }
}

struct Running {
    service: GuestService,
    /// Hands the service's reports to the broker's thread; it ends once the service is gone.
    forward: JoinHandle<()>,
}

/// The Web Connect standby that is active or winding down.
struct WebRunning {
    generation: u64,
    /// `Some` while active; dropped immediately on stop without blocking the broker thread.
    handle: Option<WebHandle>,
    /// Joined once `Message::WebEnded` arrives (non-blocking at runtime) or during `Broker::stop`.
    forward: JoinHandle<()>,
}

struct Broker {
    start: Start,
    on_state: OnState,
    own: Sender<Message>,
    direct_p2p: Arc<AtomicBool>,
    web_mic: Arc<AtomicBool>,
    seen_grants: Arc<std::sync::Mutex<crate::web_grant::SeenGrants>>,
    running: Option<Running>,
    web: Option<WebRunning>,
    web_generation: u64,
    /// A replacement Web Connect standby waiting for the previous one to finish emitting `Stopped`.
    pending_web: Option<(WebConfig, OnWeb)>,
    askers: HashMap<LinkId, Asker>,
    guest: Option<(LinkId, GuestPresence)>,
    said: Option<GuestLinks>,
}

impl Broker {
    fn new(
        start: Start,
        on_state: OnState,
        own: Sender<Message>,
        direct_p2p: Arc<AtomicBool>,
        web_mic: Arc<AtomicBool>,
    ) -> Self {
        Self {
            start,
            on_state,
            own,
            direct_p2p,
            web_mic,
            seen_grants: Arc::default(),
            running: None,
            web: None,
            web_generation: 0,
            pending_web: None,
            askers: HashMap::new(),
            guest: None,
            said: None,
        }
    }

    fn run(mut self, inbox: &Receiver<Message>) {
        while let Ok(message) = inbox.recv() {
            match message {
                Message::Request(request) => self.ask(request),
                Message::Web(web) => self.web(web.map(|web| *web)),
                Message::WebEnded(generation) => self.web_ended(generation),
                Message::Event(event) => self.event(event),
                Message::Left(id) => {
                    if let Some(running) = &self.running {
                        running.service.turn_off(id);
                    }
                }
                Message::DirectP2p(allow) => {
                    if let Some(running) = &self.running {
                        running.service.set_direct_p2p(allow);
                    }
                }
                Message::WebMic(allow) => {
                    if let Some(running) = &self.running {
                        running.service.set_web_mic(allow);
                    }
                }
                Message::Stop => break,
            }
        }
        self.stop(inbox);
    }

    fn ask(&mut self, request: GuestLinkRequest) {
        let checked = rdx_control::guest::check(
            &request.splice,
            &request.page,
            request.seconds,
            request.billing.as_deref(),
        );
        if let Err(refusal) = checked {
            let _ = request.refuse(refusal);
            return;
        }
        // View-only guest links strictly forbid reverse microphone audio (hard rule): refuse
        // fail-closed before touching screen capture or minting.
        if request.mic && !request.input {
            let _ = request.refuse(GuestOpenRefusal::MicRequiresInput);
            return;
        }
        let minted = match self.mint(&request) {
            Err(GuestOpenRefusalOr::Mint(MintRefusal::ScreenFailed)) if self.askers.is_empty() => {
                // A screen that failed is let go once no link holds it, and a new one is
                // started for this request.
                self.let_go();
                self.mint(&request).map_err(GuestOpenRefusal::from)
            }
            minted => minted.map_err(GuestOpenRefusal::from),
        };
        let minted = match minted {
            Ok(minted) => minted,
            Err(refusal) => {
                let _ = request.refuse(refusal);
                return;
            }
        };
        let id = minted.id;
        let is_billed = request.billing.is_some();
        let watched = request.accept().and_then(|(reports, leave)| {
            let left = self.own.clone();
            thread::Builder::new()
                .name("rdx-guest-asker".into())
                .spawn(move || {
                    leave.wait();
                    let _ = left.send(Message::Left(id));
                })?;
            Asker::start(reports, id.short().as_str(), minted.url, is_billed)
        });
        match watched {
            Ok(asker) => {
                self.askers.insert(id, asker);
                self.publish();
            }
            // A link nobody watches the asker of would outlive it.
            Err(_) => {
                if let Some(running) = &self.running {
                    running.service.turn_off(id);
                }
            }
        }
    }

    fn mint(&mut self, request: &GuestLinkRequest) -> Result<crate::Minted, GuestOpenRefusalOr> {
        let running = self.running()?;
        let control = if request.input {
            Control::Input
        } else {
            Control::ViewOnly
        };
        running
            .service
            .mint(&MintRequest {
                splice: &request.splice,
                page: &request.page,
                plan: &request.plan,
                seconds: request.seconds,
                control,
                sound: request.audio,
                mic: request.mic,
                billing: request.billing.as_deref(),
            })
            .map_err(GuestOpenRefusalOr::Mint)
    }

    fn running(&mut self) -> Result<&Running, GuestOpenRefusalOr> {
        if self.running.is_none() {
            let (config, desktop) = (self.start)().map_err(GuestOpenRefusalOr::Start)?;
            let (service, events) = GuestService::start_with_seen_grants(
                config,
                desktop,
                Arc::clone(&self.seen_grants),
            )
            .map_err(|error| GuestOpenRefusalOr::Start(error.into()))?;
            service.set_direct_p2p(self.direct_p2p.load(Ordering::Acquire));
            service.set_web_mic(self.web_mic.load(Ordering::Acquire));
            let own = self.own.clone();
            let forward = thread::Builder::new()
                .name("rdx-guest-reports".into())
                .spawn(move || {
                    for event in events {
                        if own.send(Message::Event(event)).is_err() {
                            break;
                        }
                    }
                });
            let forward = match forward {
                Ok(forward) => forward,
                Err(_) => {
                    service.stop();
                    return Err(GuestOpenRefusalOr::Start(GuestOpenRefusal::HostStartFailed));
                }
            };
            self.running = Some(Running { service, forward });
        }
        Ok(self.running.as_ref().expect("started above"))
    }

    fn web(&mut self, web: Option<(WebConfig, OnWeb)>) {
        if let Some((_, superseded)) = self.pending_web.take() {
            superseded(WebEvent::Stopped);
        }
        self.stop_web();
        let Some((config, on_web)) = web else {
            return;
        };
        if self.web.is_some() {
            // The previous standby is winding down off-thread; start this replacement as soon as
            // it finishes delivering `Stopped` (`Message::WebEnded`), without blocking the broker.
            self.pending_web = Some((config, on_web));
            return;
        }
        self.start_web(config, on_web);
    }

    fn web_ended(&mut self, generation: u64) {
        if self
            .web
            .as_ref()
            .is_some_and(|w| w.generation == generation)
        {
            if let Some(WebRunning {
                handle, forward, ..
            }) = self.web.take()
            {
                drop(handle);
                let _ = forward.join();
            }
            if let Some((config, on_web)) = self.pending_web.take() {
                self.start_web(config, on_web);
            }
        }
    }

    fn start_web(&mut self, config: WebConfig, on_web: OnWeb) {
        // A screen that failed is let go once no link holds it, as for a request.
        let failed = self
            .running
            .as_ref()
            .is_some_and(|running| running.service.has_failed());
        if failed && self.askers.is_empty() {
            self.let_go();
        }
        let started = match self.running() {
            Ok(running) => running.service.serve_web(config).ok(),
            Err(_) => None,
        };
        let Some((handle, events)) = started else {
            on_web(WebEvent::Stopped);
            return;
        };
        self.web_generation = self.web_generation.wrapping_add(1);
        let generation = self.web_generation;
        let own = self.own.clone();
        let callback = Arc::new(Mutex::new(Some(on_web)));
        let moved = Arc::clone(&callback);
        let forward = thread::Builder::new()
            .name("rdx-web-reports".into())
            .spawn(move || {
                struct Notify(Sender<Message>, u64);
                impl Drop for Notify {
                    fn drop(&mut self) {
                        let _ = self.0.send(Message::WebEnded(self.1));
                    }
                }
                let _notify = Notify(own, generation);
                let on_web = moved.lock().unwrap_or_else(|e| e.into_inner()).take();
                if let Some(on_web) = on_web {
                    for event in events {
                        on_web(event);
                    }
                }
            });
        match forward {
            Ok(forward) => {
                self.web = Some(WebRunning {
                    generation,
                    handle: Some(handle),
                    forward,
                });
            }
            Err(_) => {
                drop(handle);
                if let Some(on_web) = callback.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    on_web(WebEvent::Stopped);
                }
            }
        }
    }

    /// Signals the active standby to stop without blocking the broker thread.
    fn stop_web(&mut self) {
        if let Some(web) = self.web.as_mut() {
            web.handle.take();
        }
    }

    fn event(&mut self, event: LinkEvent) {
        let LinkEvent { link, kind } = event;
        match kind {
            LinkEventKind::Admitted { input, sound } => {
                let sound = sound == GuestSound::Offered;
                self.guest = Some((link, GuestPresence { input, sound }));
            }
            LinkEventKind::SessionEnded(_) | LinkEventKind::Closed(_)
                if self.guest.is_some_and(|(holder, _)| holder == link) =>
            {
                self.guest = None;
            }
            _ => {}
        }
        if let Some(asker) = self.askers.get_mut(&link) {
            let said = asker.hear(kind);
            // The link's last word, or an asker that no longer keeps up with its link's words:
            // its writer sends what it holds and closes the connection.
            if matches!(kind, LinkEventKind::Closed(_)) || !said {
                self.askers.remove(&link);
            }
            if !said {
                if let Some(running) = &self.running {
                    running.service.turn_off(link);
                }
            }
        }
        self.publish();
    }

    /// Stops the service, which turns every link off, and waits until its reports are in.
    fn let_go(&mut self) {
        let Some(Running { service, forward }) = self.running.take() else {
            return;
        };
        // Stopping the service stops its standby too, which then says so (`Message::WebEnded`).
        self.stop_web();
        service.stop();
        // Once the service is gone its reports end, and every one it made is in the inbox.
        let _ = forward.join();
    }

    fn stop(&mut self, inbox: &Receiver<Message>) {
        if let Some((_, pending)) = self.pending_web.take() {
            pending(WebEvent::Stopped);
        }
        self.let_go();
        if let Some(WebRunning {
            handle, forward, ..
        }) = self.web.take()
        {
            drop(handle);
            let _ = forward.join();
        }
        for message in inbox.try_iter() {
            match message {
                Message::Event(event) => self.event(event),
                Message::Request(request) => {
                    let _ = request.refuse(GuestOpenRefusal::Stopping);
                }
                Message::Web(web) => {
                    if let Some((_, on_web)) = web.map(|web| *web) {
                        on_web(WebEvent::Stopped);
                    }
                }
                Message::WebEnded(_)
                | Message::Left(_)
                | Message::DirectP2p(_)
                | Message::WebMic(_)
                | Message::Stop => {}
            }
        }
        // A link whose close did not come before the service's runtime ended has its
        // connection closed with no report: nothing is said that the service did not say.
        self.askers.clear();
        self.guest = None;
        self.publish();
    }

    /// Says what the host holds: the service's own count of its links, which never passes the
    /// sixteen it can hold, and a guest until its session's end is reported. A guest whose link
    /// was turned off is still in until then, and counts its link.
    fn publish(&mut self) {
        let held = self
            .running
            .as_ref()
            .map_or(0, |running| running.service.live());
        let guest = self.guest.map(|(_, presence)| presence);
        let live = held.max(usize::from(guest.is_some())).min(crate::MAX_LINKS);
        let live = u8::try_from(live).expect("at most sixteen");
        let state = (live > 0).then_some(GuestLinks { live, guest });
        if state != self.said {
            self.said = state;
            (self.on_state)(state);
        }
    }
}

/// A refusal from starting the service, or from minting on it.
enum GuestOpenRefusalOr {
    Start(GuestOpenRefusal),
    Mint(MintRefusal),
}

impl From<GuestOpenRefusalOr> for GuestOpenRefusal {
    fn from(refusal: GuestOpenRefusalOr) -> Self {
        match refusal {
            GuestOpenRefusalOr::Start(refusal) => refusal,
            GuestOpenRefusalOr::Mint(refusal) => refusal.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_host_defaults_web_mic_fail_closed_false() {
        let host = GuestHost::start(
            Box::new(|| Err(GuestOpenRefusal::Unavailable)),
            Box::new(|_| {}),
        )
        .expect("start guest host");
        assert!(
            !host.web_mic.load(Ordering::Acquire),
            "GuestHost web_mic must default fail-closed false"
        );
        host.set_web_mic(true);
        assert!(host.web_mic.load(Ordering::Acquire));
        host.join();
    }

    /// A view-only guest link asking for microphone forwarding is strictly refused fail-closed
    /// before starting screen capture or minting.
    #[cfg(unix)]
    #[test]
    fn guest_host_refuses_view_only_mic_before_starting_desktop() {
        use rdx_control::guest::{GuestLine, GuestLinkClient, GuestOpen};
        use std::os::unix::net::UnixStream;
        use std::time::Duration;

        let started = Arc::new(AtomicBool::new(false));
        let started_flag = Arc::clone(&started);
        let host = GuestHost::start(
            Box::new(move || {
                started_flag.store(true, Ordering::SeqCst);
                Err(GuestOpenRefusal::Unavailable)
            }),
            Box::new(|_| {}),
        )
        .expect("start guest host");

        let (asker, served) = UnixStream::pair().expect("pair");
        for end in [&asker, &served] {
            rdx_control::socket_timeout(end, Duration::from_secs(5)).expect("timeout");
        }
        let plan = [0u8; 106];
        let open = GuestOpen {
            splice: "ws://127.0.0.1:9",
            page: "http://127.0.0.1:9",
            plan: &plan,
            seconds: 60,
            input: false,
            audio: false,
            mic: true,
            billing: None,
        };
        let mut client = GuestLinkClient::open(asker, &open).expect("open");
        let request = GuestLinkRequest::read(served).expect("read");
        (host.deliverer())(request);

        let reply = client
            .next(Duration::from_secs(5))
            .expect("reply")
            .expect("line");
        assert!(
            matches!(
                reply,
                GuestLine::Refused(GuestOpenRefusal::MicRequiresInput)
            ),
            "view-only mic request must be refused with MicRequiresInput"
        );
        assert!(
            !started.load(Ordering::SeqCst),
            "desktop start must not run for a refused view-only mic request"
        );
        host.join();
    }
}
