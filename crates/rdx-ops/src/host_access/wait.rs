//! `rdx host access --wait <device>`: print the lines that grant one named device, then wait
//! until the host on this computer lets it in, and say so, or say plainly that it stopped
//! waiting and nothing was confirmed.
//!
//! It only reads. Access is given in the Tailscale admin console, and the running host
//! admits by its own Tailscale at the device's next try; nothing here admits a device or
//! changes the host or Tailscale. What it may say is limited to what was read in one look:
//! a device is said to be let in only when the local Tailscale shows its grant and the
//! running host's own report names it, which is the case in which the rule is stated for a
//! host (`rule::Standing::Confirmed`). A host that is older, that could not be checked or
//! that does not run is never given a success, and says what it is in the words every
//! surface uses.
//!
//! The cost of one look is one question to the running host's control channel and its saved
//! report, and one `whois` of the named device to the local Tailscale: a process start with
//! the command, a request on a kept connection with the local API. The command reads the
//! status once, at the start, and lists no other device, so a look is less than one run of
//! `rdx host access`, which also reads the status and the `whois` of every device. The
//! interface's look reads the status as well (`grant_of`) and takes the host from its own
//! reads, so it asks the host nothing. A look comes every `INTERVAL`, which is as often as a
//! host re-checks a grant for an open session, and no faster. A look has the deadlines of the
//! questions in it (the status 3 seconds, the `whois` 8, the host's report 2), so a wait can
//! overrun its bound or its Ctrl+C by one look.
use super::rule::{Standing, OLDER_HOST, UNCHECKED_HOST};
use super::snippet::{self, Snippet, Source};
use super::view::{self, Grant};
use crate::discovery::{
    self,
    tailnet::{OwnDevice, Reading},
};
use std::cell::Cell;
use std::io::Write;
use std::time::{Duration, Instant};

/// What a wait answers in a run that `RDX_STATE_DIR` isolates: the host and its report are
/// the installed RDX's, which such a run reads none of.
const ISOLATED: &str = "Waiting for the running host is not done while RDX_STATE_DIR is set: the host and its report are the installed RDX's.";
/// What a look says of a confirmed host whose report says it found no Tailscale program to
/// ask. `rdx host access` says why, with the host's own line.
const NO_PROGRAM_HOST: &str = "The host running here lets nobody in over Tailscale: it has no Tailscale program to ask, and rdx host access says why.";

/// The time between two looks. A host asks about a grant for an open session every 10
/// seconds, so an answer does not change faster than that.
pub const INTERVAL: Duration = Duration::from_secs(10);
/// How long a wait goes on before it says that it stopped and nothing was confirmed.
pub const BOUND: Duration = Duration::from_secs(10 * 60);

/// When a wait looks and when it stops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    pub interval: Duration,
    pub bound: Duration,
}

impl Plan {
    pub const DEFAULT: Self = Self {
        interval: INTERVAL,
        bound: BOUND,
    };
}

/// What one look found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Seen {
    /// What the host on this computer is known to be, by the three cases every surface tells
    /// a running host by.
    pub standing: Standing,
    /// What the local Tailscale shows the device holds toward this computer.
    pub grant: Grant,
    /// Whether the report that names the running host says its lookup found no Tailscale
    /// program to ask, so that it lets nobody in over Tailscale (`rule::host_lookup`).
    pub asks_no_tailscale: bool,
}

impl Seen {
    pub fn is_let_in(&self) -> bool {
        self.standing == Standing::Confirmed && !self.asks_no_tailscale && self.grant.is_granted()
    }

    pub fn words(&self, name: &str) -> String {
        let grant = match self.grant {
            Grant::Granted | Grant::Structured(_) => {
                format!("{name} holds the grant toward this computer.")
            }
            Grant::NotGranted => format!("{name} does not hold the grant yet."),
            Grant::NotUnderstood => format!(
                "{name} holds a grant that this version of RDX cannot read, which lets it in nowhere."
            ),
            Grant::Unknown => format!(
                "Tailscale gave no answer about {name} in time, or does not show it as one of your devices."
            ),
        };
        let host = match self.standing {
            Standing::NoHost => "No host is running on this computer.",
            Standing::Confirmed if self.asks_no_tailscale => NO_PROGRAM_HOST,
            Standing::Confirmed => "The host running here keeps to the access rule.",
            Standing::Older => OLDER_HOST,
            Standing::Unchecked => UNCHECKED_HOST,
        };
        format!("{grant} {host}")
    }
}

/// What a wait says when it ends with the device let in.
pub fn let_in_line(name: &str) -> String {
    format!(
        "{name} is now let in: it holds the grant, and the host running here keeps to the access rule. The host lets it in at its next try."
    )
}

/// Why a wait ended without a success.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// The bound passed.
    Bound,
    /// The person ended it (Ctrl+C, or Esc in the interface).
    Interrupted,
}

/// What a wait says when it ended without a success: that it stopped, that nothing was
/// confirmed, and what it last saw, where it saw anything.
pub fn stopped_line(name: &str, why: Stop, plan: Plan, last: Option<&Seen>) -> String {
    let stopped = match why {
        Stop::Bound => format!(
            "Stopped waiting after {} minutes. Nothing was confirmed.",
            plan.bound.as_secs() / 60
        ),
        Stop::Interrupted => "Stopped waiting. Nothing was confirmed.".to_owned(),
    };
    match last {
        Some(seen) => format!("{stopped} Last seen: {}", seen.words(name)),
        None => stopped,
    }
}

/// What follows a look.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// The device is let in.
    LetIn,
    /// The wait stops: its bound passed.
    Stopped(Stop),
    /// The next look comes after this long.
    Pause(Duration),
}

/// What follows a look that found `seen`, `elapsed` after the wait began. The last look is
/// made at the bound, so the end always says what was seen then.
pub fn next(plan: Plan, elapsed: Duration, seen: &Seen) -> Step {
    if seen.is_let_in() {
        return Step::LetIn;
    }
    match plan.bound.checked_sub(elapsed) {
        Some(left) if !left.is_zero() => Step::Pause(left.min(plan.interval)),
        _ => Step::Stopped(Stop::Bound),
    }
}

/// How a wait ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    LetIn,
    Stopped(Stop),
}

/// Looks, says what changed, and pauses, as `next` directs. `elapsed` is the time since the
/// wait began, `pause` waits that long and says whether the person ended the wait, and `say`
/// is given a sentence each time what was seen changes. Returns how it ended and what the
/// last look found.
pub fn wait(
    plan: Plan,
    name: &str,
    mut look: impl FnMut() -> Seen,
    mut elapsed: impl FnMut() -> Duration,
    mut pause: impl FnMut(Duration) -> bool,
    mut say: impl FnMut(&str),
) -> (End, Seen) {
    let mut said: Option<Seen> = None;
    loop {
        let seen = look();
        if said != Some(seen) {
            say(&seen.words(name));
            said = Some(seen);
        }
        match next(plan, elapsed(), &seen) {
            Step::LetIn => return (End::LetIn, seen),
            Step::Stopped(why) => return (End::Stopped(why), seen),
            Step::Pause(span) => {
                if pause(span) {
                    return (End::Stopped(Stop::Interrupted), seen);
                }
            }
        }
    }
}

/// One look: what the local Tailscale shows `device` holds toward this computer, and then
/// what the running host is known to be. The `whois` can take 8 seconds, so the host is read
/// after it: a success is said on a standing read last, and not on one that was read before
/// a long wait.
fn look(reading: &Reading, device: &OwnDevice) -> Seen {
    look_with(reading, device, || {
        let running = super::running_host();
        let (standing, report) = Standing::read_with_report(&running);
        let asks_no_tailscale = super::rule::host_lookup(&running, &report).is_some();
        (standing, asks_no_tailscale)
    })
}

/// [`look`] with the host read by `read_host`, which is called once, after the grant is
/// known, and gives what the host is known to be and whether its report says it has no
/// Tailscale program to ask.
fn look_with(
    reading: &Reading,
    device: &OwnDevice,
    read_host: impl FnOnce() -> (Standing, bool),
) -> Seen {
    let held = reading.capabilities(&[device]);
    let grant = Grant::of(held.into_iter().next().flatten());
    let (standing, asks_no_tailscale) = read_host();
    Seen {
        standing,
        grant,
        asks_no_tailscale,
    }
}

/// What the local Tailscale shows the device with Tailscale node `node` holds toward this
/// computer: one status read, to find the device among the owner's, and one `whois` of it.
/// The interface asks so, and takes what the host is known to be from its own reads of the
/// host, so a look of its waiting card asks the host nothing.
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub fn grant_of(node: &str) -> Grant {
    grant_in(discovery::tailnet::read(), node)
}

/// [`grant_of`] by a status read that was made: a status that could not be read, and a node
/// that the status does not list among the owner's devices, are a grant nobody knows.
fn grant_in(read: Result<Reading, discovery::Unread>, node: &str) -> Grant {
    let Ok(reading) = read else {
        return Grant::Unknown;
    };
    let device = reading.tailnet.peers.iter().find(|peer| peer.node == node);
    let held = device.map(|device| reading.capabilities(&[device]));
    Grant::of(held.and_then(|held| held.into_iter().next().flatten()))
}

/// `rdx host access --wait <device>`: the lines that grant the one device `typed` names, then
/// a wait that ends when the device is let in (`Ok`), when `BOUND` has passed or when the
/// person presses Ctrl+C (`Err`, with the sentence that says nothing was confirmed).
pub fn run(typed: &str, output: &mut impl Write) -> Result<(), String> {
    if discovery::state_dir_override().is_some() {
        return Err(ISOLATED.into());
    }
    let reading = discovery::tailnet::read().map_err(|unread| unread.to_string())?;
    let tailnet = &reading.tailnet;
    let device = snippet::device_for(&tailnet.peers, typed).map_err(|r| r.in_terminal())?;
    let source = Source::Devices(vec![typed.to_owned()]);
    let lines = Snippet::of(&tailnet.this, &tailnet.peers, &source)
        .map_err(|refusal| refusal.in_terminal())?;
    let name = view::shown_name(device, &tailnet.peers);
    let plan = Plan::DEFAULT;
    let mut print = |line: &str| {
        writeln!(output, "{line}")
            .and_then(|()| output.flush())
            .map_err(|_| crate::OUTPUT_ERROR.to_owned())
    };
    for line in super::snippet_lines(&lines) {
        print(&line)?;
    }
    print("")?;
    print(&format!(
        "Waiting up to {} minutes for {name} to be let in. This only reads: access is given in the Tailscale admin console. Ctrl+C stops waiting.",
        plan.bound.as_secs() / 60
    ))?;
    let interrupt = interrupt::Guard::new();
    let watcher = ChangeWatcher::start(reading.tailscale());
    let notify = watcher.as_ref().map(|w| &w.rx);
    let began = Instant::now();
    let (end, last) = wait_printing(
        plan,
        &name,
        output,
        || look(&reading, device),
        || began.elapsed(),
        |span| interrupt.sleep_or_notify(span, notify),
    )?;
    drop(watcher);
    match end {
        End::LetIn => writeln!(output, "{}", let_in_line(&name))
            .and_then(|()| output.flush())
            .map_err(|_| crate::OUTPUT_ERROR.to_owned()),
        End::Stopped(why) => Err(stopped_line(&name, why, plan, Some(&last))),
    }
}

pub(crate) struct ChangeWatcher {
    pub(crate) rx: std::sync::mpsc::Receiver<()>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
}

impl ChangeWatcher {
    pub(crate) fn start(
        tailscale: std::sync::Arc<dyn rdx_session::LocalTailscale>,
    ) -> Option<Self> {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("rdx-access-wait".into())
            .spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                let entered = runtime.enter();
                let mut changes = tailscale.changes();
                drop(entered);
                runtime.block_on(async move {
                    let mut stop_rx = stop_rx;
                    loop {
                        tokio::select! {
                            biased;
                            _ = &mut stop_rx => break,
                            _ = changes.changed() => {
                                let _ = tx.try_send(());
                            }
                        }
                    }
                });
            })
            .ok()?;
        Some(Self {
            rx,
            stop: Some(stop_tx),
        })
    }
}

impl Drop for ChangeWatcher {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

/// [`wait`] with what it says written to `output`. A write that failed (a closed pipe) stops
/// the wait at its next pause: nobody is reading, and the whole is an error.
fn wait_printing(
    plan: Plan,
    name: &str,
    output: &mut impl Write,
    look: impl FnMut() -> Seen,
    elapsed: impl FnMut() -> Duration,
    mut sleep: impl FnMut(Duration) -> bool,
) -> Result<(End, Seen), String> {
    let failed = Cell::new(false);
    let ended = wait(
        plan,
        name,
        look,
        elapsed,
        |span| failed.get() || sleep(span),
        |line| {
            let written = writeln!(output, "{line}").and_then(|()| output.flush());
            failed.set(failed.get() || written.is_err());
        },
    );
    if failed.get() {
        return Err(crate::OUTPUT_ERROR.to_owned());
    }
    Ok(ended)
}

/// Ctrl+C while a wait runs ends the wait and not the process, so that it can say that it
/// stopped. The handler it replaces comes back when the guard is dropped.
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod interrupt {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{Receiver, RecvTimeoutError};
    use std::time::{Duration, Instant};

    static INTERRUPTED: AtomicBool = AtomicBool::new(false);
    const SLICE: Duration = Duration::from_millis(100);

    extern "C" fn on_signal(_: libc::c_int) {
        INTERRUPTED.store(true, Ordering::Release);
    }

    pub struct Guard {
        /// What `signal` replaced, where it did. Ctrl+C then ends the process as it did.
        previous: Option<libc::sighandler_t>,
    }

    impl Guard {
        pub fn new() -> Self {
            INTERRUPTED.store(false, Ordering::Release);
            let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
            // SAFETY: `on_signal` only stores to an atomic, which a signal handler may do.
            let previous = unsafe { libc::signal(libc::SIGINT, handler) };
            Self {
                previous: (previous != libc::SIG_ERR).then_some(previous),
            }
        }

        pub fn sleep_or_notify(&self, span: Duration, notify: Option<&Receiver<()>>) -> bool {
            let until = Instant::now() + span;
            while !INTERRUPTED.load(Ordering::Acquire) {
                let remaining = until.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let step = SLICE.min(remaining);
                match notify {
                    Some(rx) => match rx.recv_timeout(step) {
                        Ok(()) => {
                            while rx.try_recv().is_ok() {}
                            return INTERRUPTED.load(Ordering::Acquire);
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => std::thread::sleep(step),
                    },
                    None => std::thread::sleep(step),
                }
            }
            INTERRUPTED.load(Ordering::Acquire)
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            if let Some(previous) = self.previous {
                // SAFETY: puts back the disposition `signal` returned.
                unsafe { libc::signal(libc::SIGINT, previous) };
            }
        }
    }
}

#[cfg(target_os = "windows")]
mod interrupt {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{Receiver, RecvTimeoutError};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::System::Console::{
        SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_C_EVENT,
    };

    static INTERRUPTED: AtomicBool = AtomicBool::new(false);
    const SLICE: Duration = Duration::from_millis(100);

    unsafe extern "system" fn on_event(event: u32) -> i32 {
        if event == CTRL_C_EVENT || event == CTRL_BREAK_EVENT {
            INTERRUPTED.store(true, Ordering::Release);
            1
        } else {
            0
        }
    }

    pub struct Guard;

    impl Guard {
        pub fn new() -> Self {
            INTERRUPTED.store(false, Ordering::Release);
            // SAFETY: `on_event` only stores to an atomic.
            unsafe { SetConsoleCtrlHandler(Some(on_event), 1) };
            Self
        }

        pub fn sleep_or_notify(&self, span: Duration, notify: Option<&Receiver<()>>) -> bool {
            let until = Instant::now() + span;
            while !INTERRUPTED.load(Ordering::Acquire) {
                let remaining = until.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let step = SLICE.min(remaining);
                match notify {
                    Some(rx) => match rx.recv_timeout(step) {
                        Ok(()) => {
                            while rx.try_recv().is_ok() {}
                            return INTERRUPTED.load(Ordering::Acquire);
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => std::thread::sleep(step),
                    },
                    None => std::thread::sleep(step),
                }
            }
            INTERRUPTED.load(Ordering::Acquire)
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            // SAFETY: removes the handler `new` added.
            unsafe { SetConsoleCtrlHandler(Some(on_event), 0) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_session::{Answer, LocalTailscale, NoAnswer, Peers, Proto, Subject};

    const NAME: &str = "Synthetic host";

    fn seen(standing: Standing, grant: Grant) -> Seen {
        Seen {
            standing,
            grant,
            asks_no_tailscale: false,
        }
    }

    /// Only a device that holds the grant, beside a host whose own report confirms it keeps
    /// to the rule, is let in. A host that does not run, is older or could not be checked is
    /// never a success, whatever the device holds, and nor is a grant that is not one.
    #[test]
    fn a_device_is_let_in_only_by_the_grant_beside_a_confirmed_host() {
        use Grant::{Granted, NotGranted, NotUnderstood, Unknown};
        use Standing::{Confirmed, NoHost, Older, Unchecked};
        for (standing, grant, is_let_in) in [
            (Confirmed, Granted, true),
            (Confirmed, NotGranted, false),
            (Confirmed, NotUnderstood, false),
            (Confirmed, Unknown, false),
            (NoHost, Granted, false),
            (NoHost, NotGranted, false),
            (NoHost, NotUnderstood, false),
            (NoHost, Unknown, false),
            (Older, Granted, false),
            (Older, NotGranted, false),
            (Older, NotUnderstood, false),
            (Older, Unknown, false),
            (Unchecked, Granted, false),
            (Unchecked, NotGranted, false),
            (Unchecked, NotUnderstood, false),
            (Unchecked, Unknown, false),
        ] {
            assert_eq!(
                seen(standing, grant).is_let_in(),
                is_let_in,
                "{standing:?} {grant:?}"
            );
        }
        // Nor beside a confirmed host whose report says it has no Tailscale program to ask:
        // an elevated Windows host refuses a Scoop install that this command asks, and lets
        // nobody in over Tailscale whatever the device holds.
        let nobody = Seen {
            asks_no_tailscale: true,
            ..seen(Confirmed, Granted)
        };
        assert!(!nobody.is_let_in());
        assert!(
            nobody.words(NAME).ends_with(NO_PROGRAM_HOST),
            "{}",
            nobody.words(NAME)
        );
    }

    #[test]
    fn what_was_seen_is_said_of_the_grant_and_of_the_host_in_the_words_every_surface_uses() {
        use Grant::{Granted, NotGranted, NotUnderstood, Unknown};
        use Standing::{Confirmed, NoHost, Older, Unchecked};
        let grant = |grant| seen(Confirmed, grant).words(NAME);
        assert_eq!(
            grant(Granted),
            "Synthetic host holds the grant toward this computer. The host running here keeps to the access rule."
        );
        assert!(grant(NotGranted).starts_with("Synthetic host does not hold the grant yet. "));
        assert!(grant(NotUnderstood).contains("cannot read"));
        assert!(grant(Unknown).starts_with("Tailscale gave no answer about Synthetic host"));
        let host = |standing| seen(standing, Granted).words(NAME);
        assert!(host(NoHost).ends_with("No host is running on this computer."));
        assert!(host(Older).ends_with(OLDER_HOST));
        assert!(host(Unchecked).ends_with(UNCHECKED_HOST));
        // The two sentences are of what was seen: neither says a host admits what it has
        // not been confirmed to.
        for standing in [NoHost, Older, Unchecked] {
            assert!(
                !host(standing).contains("keeps to the access rule"),
                "{standing:?}"
            );
        }
    }

    #[test]
    fn the_end_says_that_the_device_is_let_in_or_that_nothing_was_confirmed() {
        use Grant::{Granted, NotGranted};
        use Standing::{Confirmed, NoHost};
        let plan = Plan::DEFAULT;
        assert!(let_in_line(NAME).starts_with("Synthetic host is now let in: it holds the grant"));
        let last = seen(NoHost, Granted);
        let bound = stopped_line(NAME, Stop::Bound, plan, Some(&last));
        assert!(
            bound.starts_with("Stopped waiting after 10 minutes. Nothing was confirmed."),
            "{bound}"
        );
        assert!(bound.ends_with("Synthetic host holds the grant toward this computer. No host is running on this computer."), "{bound}");
        let interrupted = stopped_line(
            NAME,
            Stop::Interrupted,
            plan,
            Some(&seen(Confirmed, NotGranted)),
        );
        assert!(
            interrupted.starts_with("Stopped waiting. Nothing was confirmed."),
            "{interrupted}"
        );
        assert!(
            interrupted.contains("does not hold the grant yet"),
            "{interrupted}"
        );
        // Nothing seen, nothing said of it.
        assert_eq!(
            stopped_line(NAME, Stop::Interrupted, plan, None),
            "Stopped waiting. Nothing was confirmed."
        );
    }

    #[test]
    fn a_look_comes_every_ten_seconds_and_never_faster_and_the_last_is_at_the_bound() {
        use Grant::NotGranted;
        use Standing::Confirmed;
        assert!(INTERVAL >= Duration::from_secs(10));
        assert_eq!(BOUND, Duration::from_secs(600));
        let plan = Plan::DEFAULT;
        let waiting = seen(Confirmed, NotGranted);
        let at = |seconds| next(plan, Duration::from_secs(seconds), &waiting);
        assert_eq!(at(0), Step::Pause(INTERVAL));
        assert_eq!(at(590), Step::Pause(INTERVAL));
        // The last pause goes to the bound and not past it.
        assert_eq!(at(595), Step::Pause(Duration::from_secs(5)));
        assert_eq!(at(600), Step::Stopped(Stop::Bound));
        assert_eq!(at(601), Step::Stopped(Stop::Bound));
        let let_in = seen(Confirmed, Grant::Granted);
        assert_eq!(next(plan, Duration::from_secs(3), &let_in), Step::LetIn);
        // At the bound a success is still one.
        assert_eq!(next(plan, BOUND, &let_in), Step::LetIn);
    }

    /// A wait on a virtual clock: how many looks it makes, what it says, and how it ends.
    #[test]
    fn a_wait_looks_until_the_device_is_let_in_says_only_what_changed_and_ends_at_the_bound() {
        use Grant::{Granted, NotGranted};
        use Standing::{Confirmed, NoHost};
        let clock = Cell::new(Duration::ZERO);
        let looks = Cell::new(0_u32);
        let mut said = Vec::new();
        let (end, last) = wait(
            Plan::DEFAULT,
            NAME,
            || {
                looks.set(looks.get() + 1);
                // Granted at the third look, with no host until the fifth.
                match looks.get() {
                    1..=2 => seen(NoHost, NotGranted),
                    3..=4 => seen(NoHost, Granted),
                    _ => seen(Confirmed, Granted),
                }
            },
            || clock.get(),
            |span| {
                clock.set(clock.get() + span);
                false
            },
            |line| said.push(line.to_owned()),
        );
        assert_eq!((end, looks.get()), (End::LetIn, 5));
        assert!(last.is_let_in());
        assert_eq!(clock.get(), Duration::from_secs(40));
        // Three changes, not five looks.
        assert_eq!(said.len(), 3, "{said:?}");

        // Never let in: the wait stops at the bound after a look every ten seconds.
        let clock = Cell::new(Duration::ZERO);
        let looks = Cell::new(0_u32);
        let (end, _) = wait(
            Plan::DEFAULT,
            NAME,
            || {
                looks.set(looks.get() + 1);
                seen(Confirmed, NotGranted)
            },
            || clock.get(),
            |span| {
                clock.set(clock.get() + span);
                false
            },
            |_| {},
        );
        assert_eq!(end, End::Stopped(Stop::Bound));
        assert_eq!((looks.get(), clock.get()), (61, BOUND));

        // The person ends it: no further look is made.
        let looks = Cell::new(0_u32);
        let (end, _) = wait(
            Plan::DEFAULT,
            NAME,
            || {
                looks.set(looks.get() + 1);
                seen(Confirmed, NotGranted)
            },
            || Duration::ZERO,
            |_| looks.get() == 2,
            |_| {},
        );
        assert_eq!((end, looks.get()), (End::Stopped(Stop::Interrupted), 2));
    }

    /// A local Tailscale that lists one device of the owner, and answers a `whois` as it is
    /// told to. `order` notes when the `whois` was asked.
    struct Stand {
        status: Result<&'static str, NoAnswer>,
        whois: Option<&'static str>,
        order: std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>,
    }

    const LISTED: &str = r#"{"BackendState":"Running","Self":{"ID":"self","UserID":1,"TailscaleIPs":["192.0.2.1"]},"Peer":{"a":{"ID":"studio-fixture","UserID":1,"HostName":"Studio","TailscaleIPs":["192.0.2.2"]}}}"#;

    impl LocalTailscale for Stand {
        fn status(&self, _: Peers) -> rdx_session::Asked<'_, Answer> {
            let said = self.status.map(|json| json.as_bytes().to_vec());
            Box::pin(std::future::ready(said.and_then(Answer::new)))
        }
        fn whois(&self, _: Proto, _: Subject) -> rdx_session::Asked<'_, Answer> {
            self.order.lock().unwrap().push("whois");
            let said = self.whois.map(|json| json.as_bytes().to_vec());
            let said = said.ok_or(NoAnswer::DaemonUnavailable);
            Box::pin(std::future::ready(said.and_then(Answer::new)))
        }
        fn changes(&self) -> rdx_session::Changes {
            rdx_session::Changes::none()
        }
    }

    fn stand(status: Result<&'static str, NoAnswer>, whois: Option<&'static str>) -> Stand {
        let order = Default::default();
        Stand {
            status,
            whois,
            order,
        }
    }

    /// Only a `whois` that shows the device as the owner's with the grant is a grant. None
    /// of an unreadable answer, an answer about nobody, no answer, a status without the node
    /// or a status that cannot be read is one, so none of them can be a success; and the host
    /// is read after the `whois`, so a success is said on a standing read last.
    #[test]
    fn a_look_without_a_readable_grant_is_unknown_never_a_success_and_reads_the_host_last() {
        for whois in [None, Some("{}"), Some("not json"), Some(r#"{"Node":null}"#)] {
            let tailscale = stand(Ok(LISTED), whois);
            let order = tailscale.order.clone();
            let reading = discovery::tailnet::read_with(std::sync::Arc::new(tailscale)).unwrap();
            let device = reading.tailnet.peers[0].clone();
            let seen = look_with(&reading, &device, || {
                order.lock().unwrap().push("standing");
                (Standing::Confirmed, false)
            });
            assert_eq!(seen.grant, Grant::Unknown, "{whois:?}");
            assert!(!seen.is_let_in(), "{whois:?}");
            assert_eq!(*order.lock().unwrap(), ["whois", "standing"], "{whois:?}");
        }
        let node_absent = stand(Ok(LISTED), Some("{}"));
        let read = discovery::tailnet::read_with(std::sync::Arc::new(node_absent));
        assert_eq!(grant_in(read, "another-fixture"), Grant::Unknown);
        let unreadable = stand(Err(NoAnswer::DaemonUnavailable), None);
        let read = discovery::tailnet::read_with(std::sync::Arc::new(unreadable));
        assert_eq!(grant_in(read, "studio-fixture"), Grant::Unknown);
    }

    /// A closed pipe stops the wait at its next pause, and the whole is an error.
    #[test]
    fn a_write_that_failed_stops_the_wait_and_is_an_error() {
        struct Closed;
        impl Write for Closed {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let clock = Cell::new(Duration::ZERO);
        let looks = Cell::new(0_u32);
        let ended = wait_printing(
            Plan::DEFAULT,
            NAME,
            &mut Closed,
            || {
                looks.set(looks.get() + 1);
                seen(Standing::Confirmed, Grant::NotGranted)
            },
            || clock.get(),
            |span| {
                clock.set(clock.get() + span);
                false
            },
        );
        assert_eq!(ended.unwrap_err(), crate::OUTPUT_ERROR);
        assert_eq!(looks.get(), 1);
    }

    #[test]
    fn change_watcher_wakes_immediately_on_bus_tick_and_structured_grant_is_let_in() {
        struct Ticking {
            rx: std::sync::Mutex<Option<tokio::sync::mpsc::Receiver<()>>>,
        }
        impl LocalTailscale for Ticking {
            fn status(&self, _: Peers) -> rdx_session::Asked<'_, Answer> {
                Box::pin(std::future::ready(Err(NoAnswer::DaemonUnavailable)))
            }
            fn whois(&self, _: Proto, _: Subject) -> rdx_session::Asked<'_, Answer> {
                Box::pin(std::future::ready(Err(NoAnswer::DaemonUnavailable)))
            }
            fn changes(&self) -> rdx_session::Changes {
                match self.rx.lock().unwrap().take() {
                    Some(rx) => rdx_session::Changes::new(rx),
                    None => rdx_session::Changes::none(),
                }
            }
        }
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let tailscale = std::sync::Arc::new(Ticking {
            rx: std::sync::Mutex::new(Some(rx)),
        });
        let watcher = ChangeWatcher::start(tailscale).unwrap();
        let began = Instant::now();
        tx.blocking_send(()).unwrap();
        assert_eq!(watcher.rx.recv_timeout(Duration::from_secs(2)), Ok(()));
        assert!(began.elapsed() < Duration::from_secs(2));
        drop(watcher);

        let policy = rdx_session::access::GrantedPolicy {
            allow_view: true,
            ..rdx_session::access::GrantedPolicy::empty()
        };
        assert!(seen(Standing::Confirmed, Grant::Structured(policy)).is_let_in());
    }
}
