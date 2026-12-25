//! The GPUI interface's own slot: the viewer's single-instance machinery (its place, its
//! wire, its build identity and its claim) under the name `interface-instance`, served by a
//! holder that has no owner, no bootstrap, no session window and no guest link.
//!
//! - A launch of the interface's own build raises its home window ([`InterfaceEvent::RaiseHome`]),
//!   and the launched process ends with nothing left to do ([`InterfaceServed::HandedOver`]).
//! - A launch of another build, or one it cannot read, makes an interface that only windows
//!   keep give way: it answers, is told to quit ([`InterfaceEvent::Quit`]) and lets go of the
//!   slot, which the launch then takes. An interface with a join pending is live, as a viewer
//!   with a session is, and does not give way, since its end would close `rdx join`'s input
//!   and cancel the join: it raises its home window for another build's launch as for its
//!   own, and answers one it cannot read busy.
//! - A request to quit ([`ask_interface_to_quit`]) ends it only where it names its own build
//!   and no join is pending in it: it is answered Kept by an interface of another build, and
//!   by one of its own build that a pending join keeps, since its end would cancel the join.
//! - A launch for anything but the home window (a bootstrap, a guest link) is refused: those
//!   are the viewer's.
//!
//! The interface ends once nothing keeps it ([`InterfaceInstance::keep`] with no window and
//! no join), it gives way, a quit of its build asks it to with no join pending, or it quits
//! itself ([`InterfaceInstance::quit`]); it is told [`InterfaceEvent::Quit`] once, whichever
//! came first, and lets go of the slot.

use super::place::{self, Holding, Place, Slot};
use super::wire::{self, Heard, Kind, Reply};
use super::{
    ask_to_quit_at, build, take_or_hand_over, Failed, Launch, Outcome, QuitAnswer, ACCEPT_TICK,
    CLAIM_WITHIN, REQUEST_WITHIN,
};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Instant;

/// What the interface's slot tells its holder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterfaceEvent {
    /// A later launch of this build: show the home window, opening it where none is open.
    RaiseHome,
    /// The interface is over: close every window and end the process. Told once.
    Quit,
}

/// Whether this process is the channel's interface or passed its launch on.
pub enum InterfaceServed {
    /// This process holds the interface's slot, and serves later launches from now on.
    Here(InterfaceInstance),
    /// The running interface took the launch and raises its home window: this process ends
    /// without a window.
    HandedOver,
}

/// Takes the channel's interface slot for a launch of the home window, or hands that launch
/// to the interface that holds it.
///
/// `on` is told what later launches come to, from the instance's own thread, never with a
/// lock of the instance held: a [`InterfaceEvent::RaiseHome`] for each launch of this build,
/// and [`InterfaceEvent::Quit`] where the interface gives way or a quit of its build asks it
/// to with no join pending. A Quit the holder brings about itself ([`InterfaceInstance::keep`] with nothing,
/// [`InterfaceInstance::quit`]) is told on the caller's own thread, inside that call. `on`
/// must not block. A RaiseHome decided as the interface ended may still come after its Quit:
/// an interface that is quitting ignores it.
pub fn claim_interface(
    on: Arc<dyn Fn(InterfaceEvent) + Send + Sync>,
) -> io::Result<InterfaceServed> {
    claim_interface_at(Place::installed(Slot::Interface)?, on)
}

pub(super) fn claim_interface_at(
    place: Place,
    on: Arc<dyn Fn(InterfaceEvent) + Send + Sync>,
) -> io::Result<InterfaceServed> {
    let build = build::current();
    let deadline = Instant::now() + CLAIM_WITHIN;
    match take_or_hand_over(place, &Launch::Home, build.as_deref(), deadline) {
        Ok(Outcome::Here(_, holding)) => {
            InterfaceInstance::start(holding, build, on).map(InterfaceServed::Here)
        }
        Ok(Outcome::HandedOver) => Ok(InterfaceServed::HandedOver),
        Err(Failed { error, .. }) => Err(error),
    }
}

/// Asks the channel's running interface to quit, for `rdx update`, as [`super::ask_to_quit`]
/// asks the viewer: only an interface of this process's build quits, and only while no join
/// is pending in it; any other answers [`QuitAnswer::Kept`]. Where none runs there is nothing
/// to quit, and the slot is let go of at once.
pub fn ask_interface_to_quit() -> io::Result<QuitAnswer> {
    ask_to_quit_at(Place::installed(Slot::Interface)?)
}

/// The channel's running interface: it holds the slot until it ends.
pub struct InterfaceInstance {
    inner: Arc<Inner>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl InterfaceInstance {
    /// Serves the launches later processes hand over on `holding`, on a thread of its own.
    /// Without that thread the slot is let go of with it.
    fn start(
        holding: Holding,
        build: Option<String>,
        on: Arc<dyn Fn(InterfaceEvent) + Send + Sync>,
    ) -> io::Result<Self> {
        let inner = Arc::new(Inner {
            build,
            on,
            ended: AtomicBool::new(false),
            joins: AtomicU32::new(0),
        });
        let serving = inner.clone();
        let thread = std::thread::Builder::new()
            .name("rdx-app-interface".into())
            .spawn(move || serving.accept(holding))?;
        Ok(Self {
            inner,
            thread: Some(thread),
        })
    }

    /// What keeps the interface: its open `windows` and its pending `joins`, so that closing
    /// the home window while a join is pending does not end it, and a pending join keeps it
    /// from giving way to another build and from a quit of its own. Count a join here before
    /// starting it. With neither
    /// the interface ends: it is told [`InterfaceEvent::Quit`] on this thread, inside this
    /// call, and lets go of the slot. Nothing ends it this way before the first count, and
    /// nothing brings it back.
    pub fn keep(&self, windows: u32, joins: u32) {
        self.inner.joins.store(joins, Ordering::SeqCst);
        if windows == 0 && joins == 0 {
            self.inner.end_once();
        }
    }

    /// The person quits the interface: it ends as [`Self::keep`] with nothing ends it.
    pub fn quit(&self) {
        self.inner.end_once();
    }
}

impl Drop for InterfaceInstance {
    fn drop(&mut self) {
        self.inner.end();
        if let Some(thread) = self
            .thread
            .take()
            .filter(|thread| thread.thread().id() != std::thread::current().id())
        {
            let _ = thread.join();
        }
    }
}

/// What the interface's thread and the shell's calls share.
struct Inner {
    build: Option<String>,
    on: Arc<dyn Fn(InterfaceEvent) + Send + Sync>,
    ended: AtomicBool,
    /// The pending joins of the last [`InterfaceInstance::keep`]. A launch reads it before it
    /// ends the interface with `ended`'s swap: a count stored after that read was made as the
    /// interface ended, and the shell is told Quit all the same.
    joins: AtomicU32,
}

/// What the interface does with a launch another process handed over.
enum Decision {
    Reply(Reply),
    /// Tell the shell to raise its home window, then answer.
    Raise,
    /// Answer, then tell the shell to quit: this launch ended the interface.
    ReplyAndEnd(Reply),
    /// No launch at all: a connection that said nothing is dropped unanswered.
    Drop,
}

impl Inner {
    fn is_ended(&self) -> bool {
        self.ended.load(Ordering::SeqCst)
    }

    /// Ends the interface, and says whether this call did.
    fn end(&self) -> bool {
        !self.ended.swap(true, Ordering::SeqCst)
    }

    /// Ends the interface and tells the shell, unless it has ended already.
    fn end_once(&self) {
        if self.end() {
            (self.on)(InterfaceEvent::Quit);
        }
    }

    /// Takes the launches later processes hand over, one after another, until the interface
    /// ends, and then lets go of the slot, so that the next launch takes it.
    fn accept(&self, holding: Holding) {
        while !self.is_ended() {
            match holding.next(ACCEPT_TICK) {
                Ok(Some(stream)) => self.serve(stream),
                Ok(None) => (),
                // A listener that fails takes no launch any more: the slot is let go of as it
                // would be at the end, so that a launch is not left waiting on it.
                Err(_) => break,
            }
        }
    }

    fn serve(&self, mut stream: place::Stream) {
        let heard = wire::read_request(&mut stream, REQUEST_WITHIN);
        let reply = match self.decide(&heard) {
            Decision::Drop => return,
            Decision::Reply(reply) => reply,
            Decision::Raise => {
                (self.on)(InterfaceEvent::RaiseHome);
                Reply::Raised
            }
            Decision::ReplyAndEnd(reply) => {
                // Answered first: the launch takes over, or its quit is done, once the
                // interface has taken it.
                let _ = wire::reply(&mut stream, &reply, REQUEST_WITHIN);
                (self.on)(InterfaceEvent::Quit);
                return;
            }
        };
        // A launched process that gave up meanwhile has nothing to be told.
        let _ = wire::reply(&mut stream, &reply, REQUEST_WITHIN);
    }

    /// Ends the interface for a launch that is answered `reply`: the shell is told only where
    /// this launch was what ended it.
    fn ending_with(&self, reply: Reply) -> Decision {
        if self.end() {
            Decision::ReplyAndEnd(reply)
        } else {
            Decision::Reply(reply)
        }
    }

    /// What a handed-over launch gets, by the rules of [`super::interface`].
    fn decide(&self, heard: &Heard) -> Decision {
        let request = match heard {
            Heard::Nothing => return Decision::Drop,
            Heard::Unreadable => None,
            Heard::Request(request) => Some(request),
        };
        let build = request.and_then(|request| request.build.as_deref());
        let is_this_build = build.is_some() && build == self.build.as_deref();
        // A quit is honoured only when it names this interface's own build, so that
        // `rdx update` does not end an interface of another build; nor does it count as a
        // launch to give way to. A pending join keeps the interface from a quit of its own
        // build too, since its end would cancel the join; an interface that has ended
        // already is quitting, whatever its last count said.
        if request.is_some_and(|request| request.kind == Kind::Quit) {
            let is_live = self.joins.load(Ordering::SeqCst) > 0 && !self.is_ended();
            if !is_this_build || is_live {
                return Decision::Reply(Reply::Kept);
            }
            return self.ending_with(Reply::Quitting);
        }
        if self.is_ended() {
            return Decision::Reply(Reply::GiveWay);
        }
        // A pending join keeps the interface, as a session keeps the viewer: its end would
        // close `rdx join`'s input and cancel the join.
        let is_live = self.joins.load(Ordering::SeqCst) > 0;
        if !is_live && !is_this_build {
            return self.ending_with(Reply::GiveWay);
        }
        match request.map(|request| request.kind) {
            None => Decision::Reply(Reply::Busy),
            Some(Kind::Home) => Decision::Raise,
            // The viewer's launches, and a quit (answered above), are none of the interface's.
            Some(Kind::Bootstrap | Kind::Guest | Kind::Quit) => Decision::Reply(Reply::Refused),
        }
    }
}
