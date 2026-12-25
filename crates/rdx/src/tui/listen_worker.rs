//! The Tailscale half of listening. One thread asks Tailscale for this owner's devices and
//! probes each for an RDX host, round after round, as `rdx join --listen` does in its own loop.
//! When machines are tracked it probes only those, as the Devices list does.
//! It only reports what it saw; which hosting instance is new, and what to do about it, is
//! decided in the reducer (`listen.rs`) with the listener's own rules.
use super::access::Unasked;
use super::app::Msg;
use super::effects::{panic_text, read_tracked};
use super::model::in_a_row;
use crate::discovery::{Observation, Observations, ProbeCompletion, Unread};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::thread;
use std::time::Duration;

/// The pause between two rounds, as in the listener.
const ROUND_PAUSE: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeCommand {
    /// Probe in rounds for this turn of listening.
    Run { run: u64 },
    /// Stop probing until the next `Run`: a session or a question has the screen.
    Pause,
    /// Listening is off.
    Idle,
}

#[derive(Debug)]
pub enum ListenEvent {
    /// The nodes of an inventory that could be read.
    Inventory(Vec<String>),
    Completed(ProbeCompletion),
    /// A round ended, whether or not its inventory could be read.
    RoundEnded,
    /// Why the inventory could not be read.
    Unavailable(String),
}

pub struct ProbeHandle {
    commands: Sender<ProbeCommand>,
}

impl ProbeHandle {
    /// `unasked` names the hosts every round leaves out, as the reducer last said.
    pub fn spawn(messages: &Sender<Msg>, unasked: Unasked) -> Self {
        let (commands, queue) = mpsc::channel();
        let messages = messages.clone();
        thread::spawn(move || {
            let failures = messages.clone();
            let work = AssertUnwindSafe(|| Prober::new(messages, queue, unasked).run());
            if let Err(payload) = catch_unwind(work) {
                let _ = failures.send(Msg::WorkerFailed(panic_text(payload.as_ref())));
            }
        });
        Self { commands }
    }

    pub fn send(&self, command: ProbeCommand) {
        // The thread only ends when the interface is already leaving.
        let _ = self.commands.send(command);
    }
}

/// Why a wait or a round ended.
enum Next {
    Command(ProbeCommand),
    /// The interface is gone.
    Stop,
    Continue,
}

struct Prober {
    messages: Sender<Msg>,
    queue: Receiver<ProbeCommand>,
    /// The turn of listening the cursor and the warning belong to.
    run: Option<u64>,
    /// Where the next round starts in the inventory, so every device gets its turn.
    cursor: usize,
    /// The last inventory failure reported in this run, so it is said once.
    warned: Option<Unread>,
    /// The hosts that refused this device a short while ago, which no round asks.
    unasked: Unasked,
}

impl Prober {
    fn new(messages: Sender<Msg>, queue: Receiver<ProbeCommand>, unasked: Unasked) -> Self {
        Self {
            messages,
            queue,
            run: None,
            cursor: 0,
            warned: None,
            unasked,
        }
    }

    fn run(&mut self) {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return self.refuse_every_run();
        };
        let mut command = self.queue.recv().ok();
        while let Some(current) = command {
            command = match current {
                ProbeCommand::Run { run } => self.listen(&runtime, run),
                ProbeCommand::Pause | ProbeCommand::Idle => self.queue.recv().ok(),
            };
        }
    }

    /// Without a runtime nothing can be probed; every run is told so instead of waiting.
    fn refuse_every_run(&mut self) {
        while let Ok(command) = self.queue.recv() {
            if let ProbeCommand::Run { run } = command {
                let text = "Tailscale hosts cannot be checked: the probe could not start.";
                let _ = self.report(run, ListenEvent::Unavailable(text.to_owned()));
                let _ = self.report(run, ListenEvent::RoundEnded);
            }
        }
    }

    /// Rounds for one turn of listening, until another command arrives. Returns that command,
    /// or None when the interface is gone. A round that a pause cut short still counts as
    /// over, so a startup check interrupted by a session ends, as it does in the listener.
    fn listen(&mut self, runtime: &tokio::runtime::Runtime, run: u64) -> Option<ProbeCommand> {
        if self.run != Some(run) {
            self.run = Some(run);
            self.cursor = 0;
            self.warned = None;
        }
        loop {
            let mut next = runtime.block_on(self.round(run));
            if matches!(next, Next::Continue | Next::Command(ProbeCommand::Pause)) {
                self.report(run, ListenEvent::RoundEnded).ok()?;
            }
            if matches!(next, Next::Continue) {
                next = self.pause();
            }
            match next {
                Next::Command(command) => return Some(command),
                Next::Stop => return None,
                Next::Continue => {}
            }
        }
    }

    async fn round(&mut self, run: u64) -> Next {
        // Read every round, so a change made in the track card applies to the next one. An
        // unreadable file tracks nothing, and the Devices tab says so.
        let tracked = read_tracked().unwrap_or_default();
        let unasked = self.unasked.get();
        let collected = Observations::collect_tracked(self.cursor, &tracked, &unasked);
        let mut observations = match collected {
            Ok(observations) => observations,
            Err(unread) => return self.warn(run, unread),
        };
        self.warned = None;
        let nodes = observations.nodes().map(str::to_owned).collect();
        if self.report(run, ListenEvent::Inventory(nodes)).is_err() {
            return Next::Stop;
        }
        loop {
            match self.queue.try_recv() {
                Ok(command) => return Next::Command(command),
                Err(TryRecvError::Disconnected) => return Next::Stop,
                Err(TryRecvError::Empty) => {}
            }
            let reported = match observations.next(&mut self.cursor).await {
                Observation::Complete(completion) => {
                    self.report(run, ListenEvent::Completed(completion))
                }
                Observation::Pending => Ok(()),
                Observation::Finished => return Next::Continue,
            };
            if reported.is_err() {
                return Next::Stop;
            }
        }
    }

    fn warn(&mut self, run: u64, unread: Unread) -> Next {
        if self.warned.as_ref() == Some(&unread) {
            return Next::Continue;
        }
        // It is said in a notice, which cuts what a command prints of it.
        let said = in_a_row(&unread).to_owned();
        self.warned = Some(unread);
        match self.report(run, ListenEvent::Unavailable(said)) {
            Ok(()) => Next::Continue,
            Err(()) => Next::Stop,
        }
    }

    /// The wait between two rounds, which a command ends early.
    fn pause(&mut self) -> Next {
        match self.queue.recv_timeout(ROUND_PAUSE) {
            Ok(command) => Next::Command(command),
            Err(RecvTimeoutError::Timeout) => Next::Continue,
            Err(RecvTimeoutError::Disconnected) => Next::Stop,
        }
    }

    fn report(&self, run: u64, event: ListenEvent) -> Result<(), ()> {
        self.messages
            .send(Msg::Listen { run, event })
            .map_err(|_| ())
    }
}
