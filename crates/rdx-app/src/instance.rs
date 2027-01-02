//! One instance per channel: whether this process serves a launch or hands it to the
//! instance that runs already, and when the app ends.
//!
//! The first process of the channel holds the app's instance lock for its life (macOS and
//! Linux: `app-instance.lock` and `app-instance.sock` in this account's private runtime
//! directory, beside the owner's; Windows: the first instance of the pipe
//! `rdx-<channel>-<account SID>-s<session>-app-instance`, which only this account in this
//! session may open, and whose server must not run below medium integrity). A later
//! process hands its launch to it, with the identity of the file it runs from, and ends:
//!
//! - An app that is live takes any launch: the home window is raised (the shell starts the GPUI
//!   interface in its place, [`crate::interface_launch`], and reports its windows after, which
//!   ends an app nothing else keeps), a guest link goes to the shell, which opens it, and a CLI's
//!   bootstrap gets the owner (one is started where none runs). Live is a running session,
//!   an owner with work (a terminal connected, an attempt, a list or probe), the app's own
//!   bootstrap still being answered, an owner named to a launch whose CLI has yet to reach
//!   it (until the launched process ends, five seconds at most), or a guest link handed over
//!   that the shell has yet to take. An owner being named
//!   or awaited so does not idle out meanwhile, and one the app is shutting down is never
//!   named.
//! - An app kept only by ended windows or the home window, whose owner (if any) has
//!   nothing to do, takes a launch of its own build the same way, and gives way to a
//!   launch of another build, or one it cannot read: it answers first, closes its owner so
//!   that the channel's owner lock is free, and ends after; the launched process then
//!   takes the instance and serves its launch itself. An update installed under an ended
//!   window is so taken over by the build the CLI verified.
//! - A live app that cannot read a launch says so, and the launch fails at once; so does a
//!   launch that cannot read the app's reply.
//! - An app that is quitting gives way to every launch.
//! - A request to quit (`rdx update`, through `--rdx-quit`) is honoured only when it names
//!   the app's own build: the app quits as Quit does, ending its sessions. An app of another
//!   build goes on, whatever keeps it ([`ask_to_quit`]). The build is what the asking
//!   process says of itself, so this keeps `rdx update` from ending the wrong app by
//!   mistake; it is no protection against a process of the same account, which can quit the
//!   app in other ways.
//!
//! The launched process answers its own bootstrap, on every system: the instance gives it
//! the owner to name, and the nonce never leaves the launched process except to the CLI.
//! (Windows requires it: the CLI takes the answer only from the process it started.) A
//! bootstrap the app cannot serve, because another owner (the WebRTC viewer's) holds the
//! channel's owner lock, is failed at once by closing the CLI's socket unanswered, so the
//! CLI does not wait out its fifteen seconds; so is a bootstrap whose app never starts after
//! it took the instance.
//!
//! The owner lock still decides who serves the terminal wire: an instance starts an owner
//! only for a bootstrap and never takes the lock from another owner. The app ends when no
//! window is open and no owner runs (an owner idles out five seconds after its last
//! terminal while no window is open), when it gives way, or when Quit has drained the
//! owner's sessions.
//!
//! A guest link reaches an instance only on Windows, whose URL scheme starts a process with
//! `--rdx-guest <link>`. That process never becomes the instance ([`hand_over`]), so that the
//! link does not stay on the command line of the app: it hands the link to the app that runs
//! (the one request with a secret in it, [`wire`]), or to one it starts with no link where
//! none runs ([`Launch::GuestPending`], which waits for it with no window, and ends where
//! none came within the hand-over's bound), and ends. The shell, given the link through
//! [`GuestLinks`], opens a window of its own for it, apart from the owner; the link keeps the
//! app as an open window does until the shell says it took it ([`Instance::guest_taken`]). A
//! shell that opens no guest link handed to it refuses one, and so does one whose UI thread
//! the link cannot reach. On macOS the system hands a URL to the running app by Apple Event,
//! never through a launch. Nothing here admits anyone: an instance takes launches only
//! from this account, and holding a guest link is what lets a guest in, at the host.
//!
//! The GPUI interface (the home window and the device list, which hand every session to
//! the viewer) has a slot of its own beside the viewer's, never the viewer's: an interface
//! holding the viewer's slot would be told to give way by the viewer its own Connect starts,
//! and its join lost with it. The interface's slot is the same lock and endpoint under the
//! name `interface-instance` (`interface-instance.lock` and `.sock` in the same directory;
//! on Windows the pipe `…-interface-instance`), checked by the same rules, and the same wire.
//! It takes only a launch of the home window and the quit request, and by the same build
//! rule: a launch of its build raises its home, another build's or an unreadable one makes it
//! give way, and only a quit of its own build ends it, and that only while no join is pending
//! in it. Its holder has no owner, no bootstrap, no session window and no guest link
//! ([`interface`]).

#![cfg_attr(not(feature = "media"), allow(dead_code))]

mod build;
mod interface;
mod place;
#[cfg(all(test, feature = "media", any(target_os = "macos", target_os = "linux")))]
mod tests;
mod wire;

pub use crate::args::{launch, Bootstrap, Launch};
pub use interface::{
    ask_interface_to_quit, claim_interface, InterfaceEvent, InterfaceInstance, InterfaceServed,
};

#[cfg(feature = "media")]
use crate::app::{GuestLinks, SessionWindows};
#[cfg(feature = "media")]
use crate::owner::{self, AppOwner};
#[cfg(feature = "media")]
use place::Slot;
use place::{Holding, Place};
#[cfg(feature = "media")]
use rdx_control::client_owner::OwnerInstance;
#[cfg(feature = "media")]
use rdx_viewer_core::facade::{PlatformServices, SessionEvents, StartOptions, ViewerSession};
use std::io;
#[cfg(feature = "media")]
use std::io::Read;
#[cfg(feature = "media")]
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
#[cfg(feature = "media")]
use wire::Heard;
use wire::{Kind, Reply, Request};

#[cfg(feature = "media")]
const READY_WITHIN: Duration = Duration::from_secs(5);
const REQUEST_WITHIN: Duration = Duration::from_secs(2);
const REPLY_WITHIN: Duration = Duration::from_secs(8);
const CLAIM_WITHIN: Duration = Duration::from_secs(12);
#[cfg(feature = "media")]
const GUEST_PENDING_WITHIN: Duration = CLAIM_WITHIN;
#[cfg(feature = "media")]
const QUIT_DRAIN: Duration = Duration::from_secs(10);
#[cfg(feature = "media")]
const GIVE_WAY_DRAIN: Duration = Duration::from_secs(5);
const ACCEPT_TICK: Duration = Duration::from_millis(250);
#[cfg(feature = "media")]
const WATCH_TICK: Duration = Duration::from_secs(3600);
const RETRY_PAUSE: Duration = Duration::from_millis(20);
#[cfg(feature = "media")]
const OWNER_WINDOW_BITS: u32 = 32;
#[cfg(feature = "media")]
const ANSWER_GRACE: Duration = Duration::from_secs(5);
#[cfg(feature = "media")]
const DONE_LOOK: Duration = Duration::from_millis(10);

#[cfg(feature = "media")]
pub enum Served {
    Here(Claimed),
    HandedOver,
}

#[cfg(feature = "media")]
pub struct Claimed {
    place: Place,
    holding: Holding,
    build: Option<String>,
    deadline: Instant,
    own: Option<OwnBootstrap>,
}

#[cfg(feature = "media")]
struct OwnBootstrap {
    place: Place,
    bootstrap: Option<Bootstrap>,
}

#[cfg(feature = "media")]
impl OwnBootstrap {
    fn new(place: Place, bootstrap: Bootstrap) -> Self {
        let bootstrap = Some(bootstrap);
        Self { place, bootstrap }
    }

    fn answer(mut self, owner: OwnerInstance, deadline: Instant) {
        let Ok(within) = time_left(deadline) else {
            return;
        };
        if let Some(bootstrap) = self.bootstrap.take() {
            drop(self.place.answer(&bootstrap, owner, within));
        }
    }

    fn disarm(mut self) {
        self.bootstrap = None;
    }
}

#[cfg(feature = "media")]
impl Drop for OwnBootstrap {
    fn drop(&mut self) {
        if let Some(bootstrap) = self.bootstrap.take() {
            self.place.fail(&bootstrap);
        }
    }
}

#[cfg(feature = "media")]
#[cfg_attr(feature = "bindings", uniffi::export(foreign))]
pub trait AppLifetime: Send + Sync {
    fn end(&self);
}

#[cfg(feature = "media")]
pub fn claim(launch: &Launch) -> io::Result<Served> {
    claim_at(Place::installed(Slot::Viewer)?, launch)
}

#[cfg(feature = "media")]
fn claim_at(place: Place, launch: &Launch) -> io::Result<Served> {
    let build = build::current();
    let deadline = Instant::now() + CLAIM_WITHIN;
    match take_or_hand_over(place, launch, build.as_deref(), deadline) {
        Ok(Outcome::Here(place, holding)) => {
            let own = match launch {
                Launch::Bootstrap(bootstrap) => {
                    Some(OwnBootstrap::new(place.clone(), bootstrap.clone()))
                }
                Launch::Home | Launch::Guest(_) | Launch::GuestPending => None,
            };
            Ok(Served::Here(Claimed {
                place,
                holding,
                build,
                deadline,
                own,
            }))
        }
        Ok(Outcome::HandedOver) => Ok(Served::HandedOver),
        Err(Failed { place, error }) => {
            if let Launch::Bootstrap(bootstrap) = launch {
                place.fail(bootstrap);
            }
            Err(error)
        }
    }
}

#[cfg(feature = "media")]
pub fn hand_over(launch: &Launch, start: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    hand_over_at(Place::installed(Slot::Viewer)?, launch, start)
}

#[cfg(feature = "media")]
fn hand_over_at(
    place: Place,
    launch: &Launch,
    start: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let build = build::current();
    let deadline = Instant::now() + CLAIM_WITHIN;
    let mut start = Some(start);
    let served = loop {
        // Until the app is started, an instance that is free says that none runs, and is let
        // go of at once, so that the app started takes it. From then on the instance is only
        // asked: the app may not hold it yet.
        if start.is_some() {
            match place.hold() {
                Ok(Some(holding)) => {
                    drop(holding);
                    if let Some(Err(error)) = start.take().map(|start| start()) {
                        break Err(error);
                    }
                }
                Ok(None) => (),
                Err(error) => break Err(error),
            }
        }
        match ask_holder(&place, launch, build.as_deref(), deadline) {
            Ok(true) => break Ok(()),
            Ok(false) => (),
            Err(error) => break Err(error),
        }
        if let Err(error) = time_left(deadline) {
            break Err(error);
        }
        std::thread::sleep(RETRY_PAUSE);
    };
    // The CLI learns at once that nobody will answer it.
    if let (Err(_), Launch::Bootstrap(bootstrap)) = (&served, launch) {
        place.fail(bootstrap);
    }
    served
}

/// What a request to quit came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuitAnswer {
    /// The running app is of the asking build, and quits.
    Quitting,
    /// No app of the channel runs.
    NotRunning,
    /// The running app is of another build, and goes on; or the running interface is, or a
    /// join is pending in it ([`ask_interface_to_quit`]).
    Kept,
}

#[cfg(feature = "media")]
pub fn ask_to_quit() -> io::Result<QuitAnswer> {
    ask_to_quit_at(Place::installed(Slot::Viewer)?)
}

fn ask_to_quit_at(place: Place) -> io::Result<QuitAnswer> {
    let build = build::current();
    let deadline = Instant::now() + CLAIM_WITHIN;
    loop {
        if place.hold()?.is_some() {
            return Ok(QuitAnswer::NotRunning);
        }
        if let Some(mut stream) = place.connect()? {
            let request = Request::new(Kind::Quit, build.as_deref());
            let within = time_left(deadline)?.min(REPLY_WITHIN);
            match wire::ask(&mut stream, &request, within) {
                Ok(Reply::Quitting) => return Ok(QuitAnswer::Quitting),
                // An app of another build, or of a build before quit requests that cannot
                // read one and shows a session.
                Ok(Reply::Kept | Reply::Busy) => return Ok(QuitAnswer::Kept),
                // A build before quit requests, kept only by windows, ends for a request it
                // cannot read: it is gone at the next try.
                Ok(Reply::GiveWay) => (),
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "the running RDX app answered another request",
                    ))
                }
                Err(error) if error.kind() == io::ErrorKind::InvalidData => return Err(error),
                // A holder that ended meanwhile is gone: the next try finds the lock free.
                Err(_) => (),
            }
        }
        time_left(deadline)?;
        std::thread::sleep(RETRY_PAUSE);
    }
}

/// What one launched process came to: the instance, or a hand-over.
enum Outcome {
    Here(Place, Holding),
    HandedOver,
}

/// Why a launch was not served, with the place where its CLI's socket is closed.
struct Failed {
    place: Place,
    error: io::Error,
}

/// Takes the instance lock, or hands the launch to its holder, until the launch is served
/// or `deadline` has passed.
fn take_or_hand_over(
    place: Place,
    launch: &Launch,
    build: Option<&str>,
    deadline: Instant,
) -> Result<Outcome, Failed> {
    loop {
        let attempt = attempt_once(&place, launch, build, deadline);
        match attempt {
            Ok(Some(Step::Holding(holding))) => return Ok(Outcome::Here(place, holding)),
            Ok(Some(Step::Served)) => return Ok(Outcome::HandedOver),
            Ok(None) => (),
            Err(error) => return Err(Failed { place, error }),
        }
        if Instant::now() >= deadline {
            let error = io::Error::new(
                io::ErrorKind::TimedOut,
                "the running RDX app neither took this launch nor let it take over",
            );
            return Err(Failed { place, error });
        }
        std::thread::sleep(RETRY_PAUSE);
    }
}

/// How one try at the instance went.
enum Step {
    Holding(Holding),
    Served,
}

/// One try: the lock where nobody holds it, else a hand-over to its holder. None where the
/// launch is to try again: the holder is going, or gave way.
fn attempt_once(
    place: &Place,
    launch: &Launch,
    build: Option<&str>,
    deadline: Instant,
) -> io::Result<Option<Step>> {
    if let Some(holding) = place.hold()? {
        return Ok(Some(Step::Holding(holding)));
    }
    let is_served = ask_holder(place, launch, build, deadline)?;
    Ok(is_served.then_some(Step::Served))
}

/// Hands `launch` to the instance's holder. False where the launch is to try again: nobody
/// serves the instance just now, the holder is going, or it gave way.
fn ask_holder(
    place: &Place,
    launch: &Launch,
    build: Option<&str>,
    deadline: Instant,
) -> io::Result<bool> {
    let request = match launch {
        Launch::Home => Request::new(Kind::Home, build),
        Launch::Bootstrap(_) => Request::new(Kind::Bootstrap, build),
        Launch::Guest(link) => Request::guest(link, build),
        // The app a guest link's launch started has nothing to hand over: an app that runs
        // already is given the link by that launch, and asked for nothing else.
        Launch::GuestPending => return Ok(true),
    };
    let Some(mut stream) = place.connect()? else {
        return Ok(false);
    };
    let within = time_left(deadline)?.min(REPLY_WITHIN);
    let reply = match wire::ask(&mut stream, &request, within) {
        Ok(reply) => reply,
        // A reply this build cannot read will not change at the next try.
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the running RDX app is a build this one cannot talk to; quit it and try again",
            ))
        }
        // A holder that ended between taking the connection and answering it is gone: the
        // next try takes the lock.
        Err(_) => return Ok(false),
    };
    served_by(place, launch, reply, deadline)
}

/// What the holder's `reply` to `launch` comes to.
fn served_by(place: &Place, launch: &Launch, reply: Reply, deadline: Instant) -> io::Result<bool> {
    match (reply, launch) {
        (Reply::GiveWay, _) => Ok(false),
        (Reply::Raised, Launch::Home) | (Reply::Opening, Launch::Guest(_)) => Ok(true),
        (Reply::Answer { owner }, Launch::Bootstrap(bootstrap)) => {
            place.answer(bootstrap, owner, time_left(deadline)?)?;
            Ok(true)
        }
        (Reply::Refused, Launch::Bootstrap(_)) => Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            "another viewer owner holds this channel's lock; close it to use the RDX app",
        )),
        (Reply::Unavailable, Launch::Bootstrap(_)) => Err(io::Error::other(
            "the running RDX app could not get its viewer owner ready; try again",
        )),
        (Reply::Refused, Launch::Guest(_)) => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the running RDX app did not take the guest link",
        )),
        (Reply::Busy, _) => Err(io::Error::new(
            io::ErrorKind::ResourceBusy,
            "the running RDX app is another build and shows a session; quit it to use this one",
        )),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the running RDX app answered another launch",
        )),
    }
}

/// What is left until `deadline`; `TimedOut` where nothing is.
fn time_left(deadline: Instant) -> io::Result<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the RDX app ran out of time for this launch",
        ));
    }
    Ok(left)
}

#[cfg(feature = "media")]
pub use viewer_instance::Instance;

#[cfg(feature = "media")]
mod viewer_instance {
    use super::*;

    impl Claimed {
        /// Starts the app as the channel's instance: serves `launch` (the one this process was
        /// started with) and then every launch that later processes hand over, on a thread of
        /// its own. `services` and `windows` are the shell's, for each owner the instance
        /// starts, and `lifetime` is told when the app is over. `guests` is given the guest
        /// links later launches hand over; a shell with none refuses them. A guest link `launch`
        /// itself carries is the shell's to open: the instance does nothing with it.
        pub fn start(
            self,
            launch: Launch,
            services: Arc<dyn PlatformServices>,
            windows: Arc<dyn SessionWindows>,
            lifetime: Arc<dyn AppLifetime>,
            guests: Option<Arc<dyn GuestLinks>>,
        ) -> io::Result<Instance> {
            let is_awaiting_guest = matches!(launch, Launch::GuestPending);
            // The bootstrap this process claimed with is answered as `launch`, which is the same
            // one; a claimed bootstrap that `launch` does not carry is failed here.
            let own = match launch {
                Launch::Bootstrap(bootstrap) => {
                    Some(OwnBootstrap::new(self.place.clone(), bootstrap))
                }
                Launch::Home | Launch::Guest(_) | Launch::GuestPending => None,
            };
            if let Some(claimed) = self.own {
                let is_same = own
                    .as_ref()
                    .is_some_and(|own| own.bootstrap == claimed.bootstrap);
                if is_same {
                    claimed.disarm();
                }
            }
            // The app's own bootstrap keeps it until it is answered, whatever its shell says of
            // its windows meanwhile, and so does the guest link an app started for one waits for.
            let state = State {
                is_serving_own: own.is_some(),
                awaiting_guest: is_awaiting_guest.then(|| Instant::now() + GUEST_PENDING_WITHIN),
                ..State::default()
            };
            let inner = Arc::new(Inner {
                place: self.place,
                build: self.build,
                services,
                windows: Arc::new(Serialized {
                    windows,
                    turn: Mutex::new(()),
                }),
                lifetime,
                guests,
                state: Mutex::new(state),
            });
            let serving = inner.clone();
            let holding = self.holding;
            let deadline = self.deadline;
            // Without the thread, `own` goes with it, and the CLI learns at once that nobody will
            // answer it.
            let thread = move || {
                if let Some(own) = own {
                    serving.serve_own(own, deadline);
                }
                serving.accept(holding);
            };
            let thread = std::thread::Builder::new()
                .name("rdx-app-instance".into())
                .spawn(thread)?;
            Ok(Instance {
                inner,
                thread: Some(thread),
            })
        }
    }

    /// The channel's running app: the owners it starts for CLIs' bootstraps, and when it ends.
    pub struct Instance {
        inner: Arc<Inner>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Instance {
        /// The shell shows `open` windows, `running` of which show a session that has not
        /// ended. While any window is open the owner never idles out; an app with a running
        /// session never gives way; and the app ends once none is open and no owner runs.
        pub fn windows(&self, open: u32, running: u32) {
            {
                let mut state = self.inner.state();
                state.open = open;
                state.running = running;
                state.keep_owner();
            }
            self.inner.settle();
        }

        /// The window `window` is open and shows the session its owner admitted for it, as
        /// [`AppOwner::attach`]: None where its owner has closed, or no session waits for it.
        pub fn attach(
            &self,
            window: u64,
            options: StartOptions,
            events: Arc<dyn SessionEvents>,
        ) -> Option<Arc<ViewerSession>> {
            let (owner, number) = self.inner.owner_of(window)?;
            owner.attach(number, options, events)
        }

        /// The person closed the window `window`, as [`AppOwner::window_closed`].
        pub fn window_closed(&self, window: u64) {
            if let Some((owner, number)) = self.inner.owner_of(window) {
                owner.window_closed(number);
            }
        }

        /// The shell of the window `window`, as [`AppOwner::agent_window`].
        #[cfg(feature = "agent-mcp")]
        pub fn agent_window(&self, window: u64, shell: Arc<dyn crate::app::AgentWindow>) {
            if let Some((owner, number)) = self.inner.owner_of(window) {
                owner.agent_window(number, shell);
            }
        }

        /// Where the agent of the window `window` stands, as [`AppOwner::agent`]: None also
        /// where the window's owner has closed.
        #[cfg(feature = "agent-mcp")]
        pub fn agent(&self, window: u64) -> Option<rdx_viewer_core::facade::AgentPill> {
            let (owner, number) = self.inner.owner_of(window)?;
            owner.agent(number)
        }

        /// The person used the window `window` themselves, as [`AppOwner::mark_local_input`].
        #[cfg(feature = "agent-mcp")]
        pub fn mark_local_input(&self, window: u64) {
            if let Some((owner, number)) = self.inner.owner_of(window) {
                owner.mark_local_input(number);
            }
        }

        /// The person pressed Resume in the window `window`, as [`AppOwner::resume`].
        #[cfg(feature = "agent-mcp")]
        pub fn resume_agent(&self, window: u64) {
            if let Some((owner, number)) = self.inner.owner_of(window) {
                owner.resume(number);
            }
        }

        /// The person pressed Stop in the window `window`, as [`AppOwner::stop_agent`].
        #[cfg(feature = "agent-mcp")]
        pub fn stop_agent(&self, window: u64) {
            if let Some((owner, number)) = self.inner.owner_of(window) {
                owner.stop_agent(number);
            }
        }

        pub fn agent_status(&self, window: u64) -> Option<rdx_viewer_core::facade::AgentPill> {
            #[cfg(feature = "agent-mcp")]
            {
                self.agent(window)
            }
            #[cfg(not(feature = "agent-mcp"))]
            {
                let _ = window;
                None
            }
        }

        pub fn agent_control(&self, window: u64, shown: rdx_viewer_core::facade::AgentPill) {
            #[cfg(feature = "agent-mcp")]
            {
                match shown {
                    rdx_viewer_core::facade::AgentPill::Controlling => self.stop_agent(window),
                    rdx_viewer_core::facade::AgentPill::Paused => self.resume_agent(window),
                }
            }
            #[cfg(not(feature = "agent-mcp"))]
            {
                let _ = (window, shown);
            }
        }

        pub fn notify_local_input(&self, window: u64) {
            #[cfg(feature = "agent-mcp")]
            {
                self.mark_local_input(window);
            }
            #[cfg(not(feature = "agent-mcp"))]
            {
                let _ = window;
            }
        }

        pub fn watch_agent_changes(&self, window: u64, on_change: Arc<dyn Fn() + Send + Sync>) {
            #[cfg(feature = "agent-mcp")]
            {
                struct AgentWatcher(Arc<dyn Fn() + Send + Sync>);
                impl crate::app::AgentWindow for AgentWatcher {
                    fn grab(&self, _timeout_ms: u32) -> Option<crate::app::AgentFrame> {
                        None
                    }
                    fn agent_changed(&self) {
                        (self.0)();
                    }
                }
                self.agent_window(window, Arc::new(AgentWatcher(on_change)));
            }
            #[cfg(not(feature = "agent-mcp"))]
            {
                let _ = (window, on_change);
            }
        }

        /// The shell opened a guest link a later launch handed over ([`GuestLinks`]), and has
        /// told [`Self::windows`] what it shows for it: the link keeps the app no more. Called
        /// once for each link [`GuestLinks::open_guest_link`] said it delivered, also where the
        /// shell, ending, opened nothing for it.
        pub fn guest_taken(&self) {
            {
                let mut state = self.inner.state();
                state.guests_pending = state.guests_pending.saturating_sub(1);
            }
            self.inner.settle();
        }

        /// The person quits the app: every later launch is given way to, the owner drains its
        /// sessions, and the app ends when it has closed, or after [`QUIT_DRAIN`] at most.
        pub fn quit(&self) {
            self.inner.quit();
        }
    }

    impl Drop for Instance {
        fn drop(&mut self) {
            let owner = {
                let mut state = self.inner.state();
                state.quitting = true;
                state.ended = true;
                state.current()
            };
            if let Some((_, owner)) = owner {
                owner.shutdown();
                owner.wait_closed(GIVE_WAY_DRAIN);
            }
            if let Some(thread) = self
                .thread
                .take()
                .filter(|thread| thread.thread().id() != std::thread::current().id())
            {
                let _ = thread.join();
            }
        }
    }

    /// What the instance's thread, the owners' watchers and the shell's calls share.
    struct Inner {
        place: Place,
        build: Option<String>,
        services: Arc<dyn PlatformServices>,
        windows: Arc<dyn SessionWindows>,
        lifetime: Arc<dyn AppLifetime>,
        guests: Option<Arc<dyn GuestLinks>>,
        state: Mutex<State>,
    }

    #[derive(Default)]
    struct State {
        /// The owner the instance started last, by its generation.
        owner: Option<(u32, Arc<AppOwner>)>,
        generation: u32,
        /// An owner is being started, outside this lock.
        is_starting: bool,
        /// The bootstrap this process was launched with is not answered yet.
        is_serving_own: bool,
        /// A handed-over bootstrap is being served, from the decision to the reply.
        is_serving: bool,
        /// Guest links handed over that the shell has yet to take ([`Instance::guest_taken`]),
        /// from the decision on.
        guests_pending: usize,
        /// Until when an app a guest link's launch started waits for that link
        /// ([`Launch::GuestPending`]); None once a link was handed over, or the time passed.
        awaiting_guest: Option<Instant>,
        /// Launched processes the owner was named to whose CLI has yet to reach it, for
        /// [`ANSWER_GRACE`] at most.
        named: usize,
        open: u32,
        running: u32,
        quitting: bool,
        ended: bool,
    }

    impl State {
        /// The owner, while it has not closed.
        fn current(&self) -> Option<(u32, Arc<AppOwner>)> {
            let owner = self.owner.as_ref().filter(|(_, owner)| !owner.is_closed());
            owner.map(|(generation, owner)| (*generation, owner.clone()))
        }

        /// Whether nothing keeps the app any more.
        fn is_over(&self) -> bool {
            // A guest link waiting for the shell is kept as a window is: not past a quit.
            let is_waiting = self.guests_pending > 0 || self.awaiting_guest.is_some();
            let is_kept = (self.open > 0 || is_waiting) && !self.quitting;
            let is_busy = self.is_starting || self.is_serving_own || self.is_serving;
            !self.ended && !is_busy && self.current().is_none() && !is_kept
        }

        /// Tells the owner whether the app keeps it: windows are open, or a CLI is being named it
        /// or has yet to reach it. Under the lock, so that a later change never reaches the owner
        /// before an earlier one.
        fn keep_owner(&self) {
            if let Some((_, owner)) = self.current() {
                let is_naming = self.is_serving_own || self.is_serving || self.named > 0;
                owner.keep(self.open > 0 || is_naming);
            }
        }
    }

    /// A launched process the owner was named to, until it is done with its CLI.
    struct Named {
        stream: place::Stream,
        until: Instant,
    }

    impl Named {
        /// Whether the launched process is done with its CLI: it ends once its CLI reached the
        /// owner or gave up, and says nothing more before. Past `until` it counts as done.
        fn is_done(&mut self) -> bool {
            if Instant::now() >= self.until
                || place::set_deadline(&mut self.stream, DONE_LOOK).is_err()
            {
                return true;
            }
            match self.stream.read(&mut [0; 1]) {
                // Its end.
                Ok(0) => true,
                // Bytes it never sends: it is no launch waiting on its CLI.
                Ok(_) => true,
                Err(error) => !matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ),
            }
        }
    }

    /// What the instance does with a launch another process handed over.
    enum Decision {
        Reply(Reply),
        Raise,
        Serve,
        /// Hand the request's guest link to the shell's [`GuestLinks`].
        OpenGuest(Arc<dyn GuestLinks>),
        /// Answer that the launch is to take over, close the owner (one with nothing to do) so
        /// that it lets go of the channel's lock, then end the app.
        GiveWayAndEnd(Option<Arc<AppOwner>>),
        /// No launch at all: a connection that said nothing is dropped unanswered.
        Drop,
        /// A launch of this app's own build asked it to quit: answer, then quit.
        Quit,
    }

    /// Why a bootstrap gets no owner.
    enum Unserved {
        /// Another owner (the WebRTC viewer's) holds the channel's owner lock.
        LockHeld,
        /// No owner could be started for another reason, or it was not ready in time.
        NotReady,
    }

    impl Inner {
        fn state(&self) -> MutexGuard<'_, State> {
            self.state.lock().unwrap_or_else(PoisonError::into_inner)
        }

        /// Quits the app, as the person's Quit does ([`Instance::quit`]).
        fn quit(self: &Arc<Self>) {
            let owner = {
                let mut state = self.state();
                state.quitting = true;
                state.current()
            };
            // An owner being started meanwhile is drained as soon as it has started.
            if let Some((_, owner)) = owner {
                self.drain(owner);
            }
            self.settle();
        }

        /// Serves the bootstrap this process was launched with by `deadline`. The owner is
        /// started here; the wait for the CLI to confirm the answer runs on a thread of its
        /// own, so that launches handed over meanwhile are taken.
        fn serve_own(self: &Arc<Self>, own: OwnBootstrap, deadline: Instant) {
            let Ok(owner) = self.owner_instance() else {
                drop(own);
                self.own_served();
                return;
            };
            let inner = self.clone();
            let answering = move || {
                own.answer(owner, deadline);
                inner.own_served();
            };
            let spawned = std::thread::Builder::new()
                .name("rdx-app-answer".into())
                .spawn(answering);
            // Without a thread the app's own bootstrap was failed with it, and keeps the app no
            // more.
            if spawned.is_err() {
                self.own_served();
            }
        }

        /// The bootstrap this process was launched with has been served, or given up on.
        fn own_served(&self) {
            {
                let mut state = self.state();
                state.is_serving_own = false;
                state.keep_owner();
            }
            self.settle();
        }

        /// Takes the launches later processes hand over, one after another, until the app ends,
        /// and then lets go of the instance lock, so that the next launch takes it.
        fn accept(self: &Arc<Self>, holding: Holding) {
            let mut named = Vec::new();
            while !self.state().ended {
                match holding.next(ACCEPT_TICK) {
                    Ok(Some(stream)) => self.serve_handover(stream, &mut named),
                    Ok(None) => {
                        self.look_at_named(&mut named);
                        self.look_at_awaited();
                    }
                    // A listener that fails takes no launch any more: the app lets go of the
                    // lock as it would at its end, so that a launch is not left waiting on it.
                    Err(_) => break,
                }
            }
            drop(holding);
            // Nothing looks at the launched processes any more: they hold the owner no more.
            if !named.is_empty() {
                named.clear();
                {
                    let mut state = self.state();
                    state.named = 0;
                    state.keep_owner();
                }
                self.settle();
            }
        }

        /// An app that waited for a guest link past [`GUEST_PENDING_WITHIN`] waits no more, and
        /// ends where nothing else keeps it.
        fn look_at_awaited(&self) {
            let is_past = {
                let mut state = self.state();
                let is_past = state
                    .awaiting_guest
                    .is_some_and(|until| Instant::now() >= until);
                if is_past {
                    state.awaiting_guest = None;
                }
                is_past
            };
            if is_past {
                self.settle();
            }
        }

        /// Lets go of the owner for every launched process that is done with its CLI.
        fn look_at_named(&self, named: &mut Vec<Named>) {
            let before = named.len();
            named.retain_mut(|named| !named.is_done());
            if named.len() == before {
                return;
            }
            {
                let mut state = self.state();
                state.named = named.len();
                state.keep_owner();
            }
            self.settle();
        }

        fn serve_handover(self: &Arc<Self>, mut stream: place::Stream, named: &mut Vec<Named>) {
            // A launched process that is done with its CLI holds the owner no more.
            self.look_at_named(named);
            let mut heard = wire::read_request(&mut stream, REQUEST_WITHIN);
            let reply = match self.decide(&heard) {
                Decision::Reply(reply) => reply,
                Decision::Drop => return,
                Decision::Raise => {
                    self.windows.raise_home();
                    Reply::Raised
                }
                Decision::OpenGuest(guests) => {
                    // A guest request always carries its link (`Request::is_readable`).
                    let link = match &mut heard {
                        Heard::Request(request) => request.take_link(),
                        Heard::Nothing | Heard::Unreadable => None,
                    };
                    let is_delivered = link.is_some_and(|link| guests.open_guest_link(link));
                    if is_delivered {
                        Reply::Opening
                    } else {
                        // Nothing will take it: it keeps the app no more.
                        self.state().guests_pending -= 1;
                        self.settle();
                        Reply::Refused
                    }
                }
                Decision::Serve => match self.owner_instance() {
                    Ok(owner) => Reply::Answer { owner },
                    Err(Unserved::LockHeld) => Reply::Refused,
                    Err(Unserved::NotReady) => Reply::Unavailable,
                },
                Decision::Quit => {
                    // Answered first: the request is done once the app has taken it.
                    let _ = wire::reply(&mut stream, &Reply::Quitting, REQUEST_WITHIN);
                    self.quit();
                    return;
                }
                Decision::GiveWayAndEnd(owner) => {
                    // Answered first: the launched process takes over once this app is gone.
                    let _ = wire::reply(&mut stream, &Reply::GiveWay, REQUEST_WITHIN);
                    // Its owner lets go of the channel's lock first, so that the launch does
                    // not find it held once it holds the instance.
                    if let Some(owner) = owner {
                        owner.shutdown();
                        owner.wait_closed(GIVE_WAY_DRAIN);
                    }
                    self.end();
                    return;
                }
            };
            // A launched process that gave up meanwhile has nothing to be told.
            let is_told = wire::reply(&mut stream, &reply, REQUEST_WITHIN).is_ok();
            if matches!(
                reply,
                Reply::Answer { .. } | Reply::Refused | Reply::Unavailable
            ) {
                // The owner named is held for the launch's CLI from here: in the same turn as the
                // serving ends, so that no launch finds it idle between the two.
                if is_told && matches!(reply, Reply::Answer { .. }) {
                    let until = Instant::now() + ANSWER_GRACE;
                    named.push(Named { stream, until });
                }
                {
                    let mut state = self.state();
                    state.is_serving = false;
                    state.named = named.len();
                    state.keep_owner();
                }
                self.settle();
            }
        }

        /// What a handed-over launch gets, by the rules of [`crate::instance`].
        fn decide(&self, heard: &Heard) -> Decision {
            let request = match heard {
                Heard::Nothing => return Decision::Drop,
                Heard::Unreadable => None,
                Heard::Request(request) => Some(request),
            };
            let mut state = self.state();
            let build = request.and_then(|request| request.build.as_deref());
            let is_this_build = build.is_some() && build == self.build.as_deref();
            // A quit is honoured only when it names this app's own build, so that `rdx update`
            // does not end an app of another build, whatever keeps it; nor does it count as a
            // launch to give way to.
            if request.is_some_and(|request| request.kind == Kind::Quit) {
                return match (is_this_build, state.ended || state.quitting) {
                    (false, _) => Decision::Reply(Reply::Kept),
                    (true, true) => Decision::Reply(Reply::Quitting),
                    (true, false) => Decision::Quit,
                };
            }
            if state.ended || state.quitting {
                return Decision::Reply(Reply::GiveWay);
            }
            let owner = state.current().map(|(_, owner)| owner);
            // An owner kept by windows alone is no reason to stay: it has nothing to do.
            let is_working = owner.as_ref().is_some_and(|owner| !owner.is_idle());
            // So is the app's own bootstrap while its CLI has not confirmed the answer, an owner
            // named to a launch whose CLI has yet to reach it, and a guest link handed over that
            // the shell has yet to take.
            let is_live = is_working
                || state.running > 0
                || state.is_serving_own
                || state.named > 0
                || state.guests_pending > 0
                || state.awaiting_guest.is_some();
            if !is_live && !is_this_build {
                state.ended = true;
                return Decision::GiveWayAndEnd(owner);
            }
            match request.map(|request| request.kind) {
                None => Decision::Reply(Reply::Busy),
                Some(Kind::Home) => Decision::Raise,
                Some(Kind::Guest) => match &self.guests {
                    Some(guests) => {
                        // Kept from here, so that no window closing meanwhile ends the app before
                        // the shell has the link; an app that waited for one waits no more.
                        state.guests_pending += 1;
                        state.awaiting_guest = None;
                        Decision::OpenGuest(guests.clone())
                    }
                    None => Decision::Reply(Reply::Refused),
                },
                // Answered above.
                Some(Kind::Quit) => Decision::Reply(Reply::Kept),
                Some(Kind::Bootstrap) => {
                    // Kept from here, so that no window closing meanwhile ends the app before
                    // the launch has its answer, and the owner does not idle out under it.
                    state.is_serving = true;
                    state.keep_owner();
                    Decision::Serve
                }
            }
        }

        /// The owner to name in a bootstrap answer, started where none runs, once it is ready,
        /// or why there is none.
        fn owner_instance(self: &Arc<Self>) -> Result<OwnerInstance, Unserved> {
            let current = self.state().current();
            let owner = match current {
                Some((_, owner)) => owner,
                None => self.start_owner()?,
            };
            owner.bootstrap(READY_WITHIN).ok_or(Unserved::NotReady)
        }

        /// Starts an owner, unless the app is ending. Its windows are numbered apart from those
        /// of every owner before it, whose windows may still be open.
        fn start_owner(self: &Arc<Self>) -> Result<Arc<AppOwner>, Unserved> {
            let generation = {
                let mut state = self.state();
                if state.ended || state.quitting {
                    return Err(Unserved::NotReady);
                }
                state.is_starting = true;
                state.generation += 1;
                state.generation
            };
            let windows = Arc::new(Numbered {
                generation,
                windows: self.windows.clone(),
            });
            let started = self
                .place
                .acquire_owner()
                .and_then(|acquired| owner::start(acquired, self.services.clone(), windows));
            let started = started.map(Arc::new).map_err(|error| {
                if place::is_held_elsewhere(&error) {
                    Unserved::LockHeld
                } else {
                    Unserved::NotReady
                }
            });
            let is_quitting = {
                let mut state = self.state();
                state.is_starting = false;
                if let Ok(owner) = &started {
                    state.owner = Some((generation, owner.clone()));
                    state.keep_owner();
                }
                state.quitting
            };
            let owner = match started {
                Ok(owner) => owner,
                Err(unserved) => {
                    self.settle();
                    return Err(unserved);
                }
            };
            self.watch(generation, owner.clone());
            if is_quitting {
                self.drain(owner.clone());
            }
            Ok(owner)
        }

        /// Shuts `owner` down for Quit, and ends the app once it has closed, or after
        /// [`QUIT_DRAIN`] at most.
        fn drain(self: &Arc<Self>, owner: Arc<AppOwner>) {
            owner.shutdown();
            let inner = self.clone();
            let waiting = move || {
                owner.wait_closed(QUIT_DRAIN);
                inner.end_once();
            };
            // Without a thread to wait on, the owner's own close still ends the app.
            let _ = std::thread::Builder::new()
                .name("rdx-app-quit".into())
                .spawn(waiting);
        }

        /// Learns when the owner of `generation` closes, on a thread that lives as long as it.
        fn watch(self: &Arc<Self>, generation: u32, owner: Arc<AppOwner>) {
            let inner = self.clone();
            let watching = move || {
                while !owner.wait_closed(WATCH_TICK) {}
                drop(owner);
                inner.owner_closed(generation);
            };
            let spawned = std::thread::Builder::new()
                .name("rdx-app-owner-watch".into())
                .spawn(watching);
            // Without its watcher a closed owner is still read as closed (`State::current`),
            // and the app ends at the next change of its windows.
            drop(spawned);
        }

        fn owner_closed(&self, generation: u32) {
            {
                let mut state = self.state();
                if state
                    .owner
                    .as_ref()
                    .is_some_and(|(known, _)| *known == generation)
                {
                    state.owner = None;
                }
            }
            self.settle();
        }

        /// The owner and its own number for an app-wide window number, while that owner has
        /// not closed.
        fn owner_of(&self, window: u64) -> Option<(Arc<AppOwner>, u64)> {
            let generation = u32::try_from(window >> OWNER_WINDOW_BITS).ok()?;
            let (current, owner) = self.state().current()?;
            let number = window & u64::from(u32::MAX);
            (current == generation).then_some((owner, number))
        }

        /// Ends the app if nothing keeps it.
        fn settle(&self) {
            let is_over = {
                let mut state = self.state();
                let is_over = state.is_over();
                state.ended |= is_over;
                is_over
            };
            if is_over {
                self.end();
            }
        }

        /// Ends the app now, unless it has ended already.
        fn end_once(&self) {
            let is_first = {
                let mut state = self.state();
                !std::mem::replace(&mut state.ended, true)
            };
            if is_first {
                self.end();
            }
        }

        /// Tells the shell the app is over. `ended` is set by then, under the lock, so this
        /// runs once, and the instance's thread lets go of the lock at its next look.
        fn end(&self) {
            self.lifetime.end();
        }
    }

    /// An owner's windows, numbered app-wide: its generation in the high bits, its own number
    /// in the low ones. It holds the shell's windows and no owner.
    struct Numbered {
        generation: u32,
        windows: Arc<dyn SessionWindows>,
    }

    impl Numbered {
        fn app_wide(&self, window: u64) -> u64 {
            (u64::from(self.generation) << OWNER_WINDOW_BITS) | (window & u64::from(u32::MAX))
        }
    }

    impl SessionWindows for Numbered {
        fn open_session(&self, window: u64) {
            self.windows.open_session(self.app_wide(window));
        }

        fn close_session(&self, window: u64) {
            self.windows.close_session(self.app_wide(window));
        }

        fn raise_home(&self) {
            self.windows.raise_home();
        }
    }

    /// The shell's windows, asked one call at a time across the whole app: each owner asks
    /// from a thread of its own, an owner that is closing may still ask while a later one
    /// does, and the instance raises the home window from its own thread. The turn is taken
    /// only around a call into the shell, never with another lock of the app held.
    struct Serialized {
        windows: Arc<dyn SessionWindows>,
        turn: Mutex<()>,
    }

    impl Serialized {
        fn turn(&self) -> MutexGuard<'_, ()> {
            self.turn.lock().unwrap_or_else(PoisonError::into_inner)
        }
    }

    impl SessionWindows for Serialized {
        fn open_session(&self, window: u64) {
            let _turn = self.turn();
            self.windows.open_session(window);
        }

        fn close_session(&self, window: u64) {
            let _turn = self.turn();
            self.windows.close_session(window);
        }

        fn raise_home(&self) {
            let _turn = self.turn();
            self.windows.raise_home();
        }
    }
}
