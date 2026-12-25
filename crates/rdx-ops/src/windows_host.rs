//! Public, terminal-owned Windows hosting using the exact owned-host protocol.

use super::host_banner::{self, Invitations, JoinLines, SelfName};
use super::launcher_owner::LauncherOwner;
use super::pairing_limit::schedule::{Ask, CodeSchedule};
use rdx_control::lease_move::{self, HolderJob, Refusal};
use rdx_control::{
    invitation, Adoption, Bootstrap, HandOver, HostInstance, HostSnapshot, HostTransport, Renewal,
    StopOutcome, WindowsHostClient, WindowsOwnerLease,
};
use rdx_windows_lifetime::{
    spawn_breaking_away, BreakawayError, JobAround, JobChild, JobPlacement, Launch, LaunchMode,
    Started,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::{
    ffi::OsString,
    io::{self, Read, Write},
    net::IpAddr,
    os::windows::io::AsRawHandle,
    path::Path,
    sync::{mpsc, Arc, Mutex, PoisonError},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE},
    System::{
        Console::{
            GetConsoleMode, GetNumberOfConsoleInputEvents, GetStdHandle, ReadConsoleInputW,
            SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_CLOSE_EVENT, CTRL_C_EVENT,
            CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT, INPUT_RECORD, KEY_EVENT, STD_INPUT_HANDLE,
        },
        Threading::{
            CreateMutexW, OpenMutexW, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW,
            SYNCHRONIZATION_SYNCHRONIZE,
        },
        IO::CancelSynchronousIo,
    },
};
use zeroize::Zeroizing;

/// What a viewer on another device gets. A host lets in no viewer from its own PC. Whether
/// it also shares this PC's sound depends on how the host was built and on the setting, which
/// this command does not know as it starts: only the host's own report says it.
pub(crate) const HOSTED_CAPABILITIES: &str =
    "Viewers on your other devices get video, keyboard, mouse, and clipboard. Run rdx host audio to see whether this PC's sound is shared.";
const LEASE_REPLY: Duration = Duration::from_secs(2);
const STOP_REPLY: Duration = Duration::from_secs(50);
const START_LIMIT: Duration = Duration::from_secs(30);
static CANCELLED: AtomicBool = AtomicBool::new(false);

fn failure(message: &'static str) -> io::Error {
    io::Error::other(message)
}

unsafe extern "system" fn cancel(event: u32) -> i32 {
    if matches!(
        event,
        CTRL_C_EVENT
            | CTRL_BREAK_EVENT
            | CTRL_CLOSE_EVENT
            | CTRL_LOGOFF_EVENT
            | CTRL_SHUTDOWN_EVENT
    ) {
        CANCELLED.store(true, Ordering::Release);
        1
    } else {
        0
    }
}

struct TerminalOwner {
    console: HANDLE,
    launcher: Option<LauncherOwner>,
}

impl TerminalOwner {
    fn capture(launcher: Option<LauncherOwner>) -> io::Result<Self> {
        let console = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        if console.is_null() || console == INVALID_HANDLE_VALUE {
            return Err(failure("Foreground Windows hosting needs a live console."));
        }
        let mut mode = 0;
        if unsafe { GetConsoleMode(console, &mut mode) } == 0 {
            return Err(failure("Foreground Windows hosting needs a live console."));
        }
        CANCELLED.store(false, Ordering::Release);
        if unsafe { SetConsoleCtrlHandler(Some(cancel), 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let owner = Self { console, launcher };
        owner.check()?;
        Ok(owner)
    }

    fn check(&self) -> io::Result<()> {
        if CANCELLED.load(Ordering::Acquire)
            || self.launcher.as_ref().is_some_and(|owner| !owner.alive())
        {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "The foreground owner closed.",
            ));
        }
        let mut mode = 0;
        if unsafe { GetConsoleMode(self.console, &mut mode) } == 0 {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "The foreground console closed.",
            ));
        }
        Ok(())
    }

    /// Whether Enter was pressed since the last look, which asks for a new pairing code.
    /// Takes every event that waits in the console without waiting for one: nothing else
    /// reads this console while it hosts, and reading events echoes nothing.
    fn entered(&self) -> io::Result<bool> {
        let mut is_entered = false;
        loop {
            let mut waiting = 0;
            if unsafe { GetNumberOfConsoleInputEvents(self.console, &mut waiting) } == 0 {
                return Err(io::Error::last_os_error());
            }
            if waiting == 0 {
                return Ok(is_entered);
            }
            let mut events = [INPUT_RECORD::default(); 16];
            let mut read = 0;
            let capacity = events.len() as u32;
            let events_ptr = events.as_mut_ptr();
            if unsafe { ReadConsoleInputW(self.console, events_ptr, capacity, &mut read) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let read = (read as usize).min(events.len());
            is_entered |= events[..read].iter().any(is_enter);
        }
    }
}

/// The virtual-key code of Enter (`VK_RETURN`).
const ENTER_KEY: u16 = 0x0D;

fn is_enter(event: &INPUT_RECORD) -> bool {
    if u32::from(event.EventType) != KEY_EVENT {
        return false;
    }
    // A key event's record is the key member of the union.
    let key = unsafe { event.Event.KeyEvent };
    key.bKeyDown != 0 && key.wVirtualKeyCode == ENTER_KEY
}

impl Drop for TerminalOwner {
    fn drop(&mut self) {
        unsafe { SetConsoleCtrlHandler(Some(cancel), 0) };
    }
}

/// What the full-screen interface shares with the hosting loop it runs on a worker thread.
/// It owns no console and installs no handler: setting `stop` is how it ends hosting.
pub struct InterfaceOwner {
    pub stop: Arc<AtomicBool>,
    pub owned: Arc<Mutex<Owned>>,
    /// Called once the host has given this owner its lease, with whether the lease can move
    /// to the background while the host runs (`Owner::lets_host_move`).
    pub on_lease: Box<dyn Fn(bool) + Send>,
}

/// The host this process started. No `Debug`: the lease's nonce proves ownership.
#[derive(Default)]
pub struct Owned {
    pub process_id: Option<u32>,
    pub lease: Option<OwnedLease>,
}

/// What asking the owned host for a pairing code needs: only the lease holder may ask.
#[derive(Clone)]
pub struct OwnedLease {
    instance: HostInstance,
    command_nonce: Zeroizing<String>,
}

impl OwnedLease {
    pub fn instance(&self) -> &HostInstance {
        &self.instance
    }
}

fn lock(owned: &Mutex<Owned>) -> std::sync::MutexGuard<'_, Owned> {
    owned.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Who keeps the host alive: a console, the background owner that `host --detach`
/// starts, which lives until `rdx host down`, sign-out, or restart, or the full-screen
/// interface, which hosts for as long as it runs.
enum Owner {
    Terminal(TerminalOwner),
    Detached,
    Interface(InterfaceOwner),
}

impl Owner {
    fn check(&self) -> io::Result<()> {
        match self {
            Self::Terminal(terminal) => terminal.check(),
            Self::Detached => Ok(()),
            Self::Interface(interface) if interface.stop.load(Ordering::Acquire) => Err(
                io::Error::new(io::ErrorKind::Interrupted, "The foreground owner closed."),
            ),
            Self::Interface(_) => Ok(()),
        }
    }

    fn launch_mode(&self) -> LaunchMode {
        match self {
            Self::Terminal(_) => LaunchMode::ConsoleAttached,
            // The host writes to its standard error, which must not land on the interface's screen.
            Self::Detached | Self::Interface(_) => LaunchMode::NoWindow,
        }
    }

    /// Adds the Windows Defender Firewall rules of the host at `host` where they are missing, as
    /// every start that can ask does, the interface's own included; this owner's stop ends the
    /// wait. The background owner skips it: the `--detach` command that started it already did.
    fn admit_firewall(&self, host: &Path, output: &mut impl Write) -> io::Result<()> {
        super::windows_firewall::admit_before_listening(
            host,
            !matches!(self, Self::Detached),
            output,
            &mut || self.check(),
        )
    }

    /// How the start learns who the host that answered with `instance` lets in over
    /// Tailscale, which it says under its Tailscale join line. None for the interface: it
    /// says it in a line of its own on the Host tab, read with the host. The start's loop
    /// also renews the host's lease, so the question must not wait for the host's report.
    fn access_says(&self, instance: &str) -> Option<AccessSays> {
        if matches!(self, Self::Interface(_)) {
            return None;
        }
        let instance = instance.to_owned();
        Some(Box::new(move |owed_for| {
            super::host_access::banner_unwaited(&instance, owed_for)
        }))
    }

    fn header(&self) -> &'static str {
        match self {
            Self::Terminal(_) => "Hosting this PC. Press Ctrl+C to stop.",
            Self::Detached => "Hosting this PC in the background until you sign out or restart.",
            Self::Interface(_) => "Hosting this PC from the RDX interface until it closes.",
        }
    }

    /// Lets the interface tell its own host from another by its process.
    fn spawned(&self, process_id: u32) {
        if let Self::Interface(interface) = self {
            lock(&interface.owned).process_id = Some(process_id);
        }
    }

    /// Takes the host's lease. The background owner has no screen once its launcher has
    /// gone, so its host also gives a renewed code to another command that asks
    /// (`background_code`); a terminal and the interface show their host's codes themselves.
    fn lease(&self, stream: rdx_control::PipeStream, proof: &str) -> io::Result<WindowsOwnerLease> {
        match self {
            Self::Detached => WindowsOwnerLease::negotiate_background(stream, proof),
            Self::Terminal(_) | Self::Interface(_) => WindowsOwnerLease::negotiate(stream, proof),
        }
    }

    fn leased(&self, lease: &WindowsOwnerLease, can_move: bool) {
        if let Self::Interface(interface) = self {
            lock(&interface.owned).lease = Some(OwnedLease {
                instance: lease.instance().clone(),
                command_nonce: Zeroizing::new(lease.command_nonce().to_owned()),
            });
            (interface.on_lease)(can_move);
        }
    }

    /// Whether this owner's host moves to the background owner of `rdx host --detach` when
    /// it asks: a terminal's or an interface's does, the background owner's own is there.
    fn moves_on(&self) -> bool {
        !matches!(self, Self::Detached)
    }

    /// Whether this owner would let its host move now, by the Windows job around this process
    /// (`lease_move::holder_consents`), as the interface offers the move.
    fn lets_host_move(&self) -> bool {
        self.moves_on() && lease_move::holder_consents(holder_job()).is_ok()
    }

    /// Renews the lease of the host `child`. A terminal's or an interface's host answers a
    /// command that asks for its lease meanwhile with this owner's word (`hand_over`).
    fn renew(&self, lease: &mut WindowsOwnerLease, child: &JobChild) -> io::Result<Renewal> {
        if !self.moves_on() {
            return lease.renew(LEASE_REPLY).map(Renewal::State);
        }
        lease.renew_or_move(LEASE_REPLY, |asker| hand_over(self, child, asker))
    }
}

/// The Windows job around this process, which the host it started is in too.
fn holder_job() -> HolderJob {
    match rdx_windows_lifetime::job_around() {
        Ok(JobAround::None) => HolderJob::None,
        Ok(JobAround::KeepsProcesses) => HolderJob::Lasting,
        Ok(JobAround::EndsProcesses) => HolderJob::EndsProcesses,
        Err(_) => HolderJob::Unreadable,
    }
}

/// Lets the host `child` move to the process `asker`, which asked the host for its lease, and
/// gives that process a handle to the host's job, so the host outlives this owner once the
/// lease is the asker's. An owner that is closing keeps it and stops it, and so does one in a
/// Windows job that could end the host with it, since the host can never leave that job.
fn hand_over(owner: &Owner, child: &JobChild, asker: u32) -> Result<HandOver, Refusal> {
    if owner.check().is_err() {
        return Err(Refusal::Stopping);
    }
    let in_job = lease_move::holder_consents(holder_job())?;
    let process = rdx_control::open_account_process(asker).map_err(|_| Refusal::HandOver)?;
    let job = child.share_job(&process).map_err(|_| Refusal::HandOver)?;
    Ok(HandOver { job, in_job })
}

/// How a host this process kept alive ended for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hosted {
    /// It stopped.
    Stopped,
    /// It moved to the background owner of `rdx host --detach`, which keeps it alive now.
    Moved,
}

/// A host that a start launched or a move took over, as the hosting loop keeps it.
struct Held {
    child: JobChild,
    lease: WindowsOwnerLease,
    names: SelfName,
    /// The firewall check of a start, which says its advice once the host listens.
    firewall: Option<thread::JoinHandle<Option<super::windows_firewall::HostInbound>>>,
    /// The background owner's mark, held for as long as the host is kept.
    _background: Option<BackgroundMark>,
}

/// Output that the background owner stops writing once the launching command has
/// shown everything needed to join; later writes are discarded, never errors, so a
/// closed pipe cannot stop hosting.
struct Detachable<W: Write> {
    inner: W,
    detached: bool,
}

impl<W: Write> Detachable<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            detached: false,
        }
    }

    /// Sends the ready marker and stops writing, even when the marker cannot be sent.
    fn detach(&mut self) -> io::Result<()> {
        let sent = writeln!(self.inner, "{READY_MARKER}").and_then(|()| self.inner.flush());
        self.detached = true;
        sent
    }
}

impl<W: Write> Write for Detachable<W> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if self.detached {
            return Ok(buffer.len());
        }
        self.inner.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.detached {
            return Ok(());
        }
        self.inner.flush()
    }
}

/// Tells the detached owner, a separate process, that its launcher cannot show a pairing code.
const NO_INVITATION_ENV: &str = "RDX_NO_PAIRING_INVITATION";
/// Tells the detached owner to take over the running host of this instance, which a terminal
/// or an interface keeps alive, in place of starting one.
const MOVE_ENV: &str = "RDX_MOVE_HOST";
/// Tells the detached owner that `--qr` was given, and the size of the launcher's console
/// that its output is passed on to: `<columns>x<rows>`, or `none` where it has none that can
/// draw a QR code.
const QR_ENV: &str = "RDX_PAIRING_QR";

/// What `QR_ENV` says of the launcher's console.
fn qr_console_word(console: Option<(u16, u16)>) -> String {
    console.map_or_else(
        || "none".into(),
        |(columns, rows)| format!("{columns}x{rows}"),
    )
}

/// The launcher's console as `qr_console_word` wrote it; None for anything else.
fn qr_console(word: &str) -> Option<(u16, u16)> {
    let (columns, rows) = word.split_once('x')?;
    Some((columns.parse().ok()?, rows.parse().ok()?))
}

const READY_MARKER: &str = "\u{1}rdx-background-ready";
const FAILURE_MARKER: &str = "\u{1}rdx-background-failed ";

#[derive(Debug, PartialEq, Eq)]
enum OwnerLine<'a> {
    Ready,
    Failed(&'a str),
    Text(&'a str),
}

fn owner_line(line: &str) -> OwnerLine<'_> {
    if line == READY_MARKER {
        OwnerLine::Ready
    } else if let Some(error) = line.strip_prefix(FAILURE_MARKER) {
        OwnerLine::Failed(error)
    } else {
        OwnerLine::Text(line)
    }
}

/// How long the launching command waits for firewall advice after the host listens.
const FIREWALL_WAIT: Duration = Duration::from_secs(10);

/// The background owner has shown how to join, and a pairing code when LAN hosting
/// offers one, so the launching command may return. What it writes after that is discarded.
fn background_ready(
    has_shown_how_to_join: bool,
    firewall_reported: bool,
    lan: bool,
    pairing_settled: bool,
) -> bool {
    has_shown_how_to_join && firewall_reported && (!lan || pairing_settled)
}

/// Whether the host says that it is about to listen on this network and does not yet. A
/// host opens LAN hosting beside its Tailscale listener, so it can listen there a moment
/// before it listens here. It says so for as long as it opens its pairing store, and no
/// longer than that takes.
fn is_lan_coming(snapshot: &HostSnapshot) -> bool {
    use rdx_control::PairingAvailability::{Closed, Open};
    lan_targets(snapshot).is_empty() && matches!(snapshot.pairing, Closed | Open)
}

/// Whether the host has a pairing code to give, now or shortly: it listens on this network,
/// or is about to.
fn offers_code(snapshot: &HostSnapshot) -> bool {
    !lan_targets(snapshot).is_empty() || is_lan_coming(snapshot)
}

/// Whether a start holds its join lines back for now, so that they stand together as they
/// did when the host listened on this network before it listened anywhere. Only a host
/// that already listens on Tailscale is waited for, and only before the first line
/// (`has_printed`): whatever else a host reports is judged at once.
fn holds_join_lines(snapshot: &HostSnapshot, has_printed: bool) -> bool {
    !has_printed && join_target(snapshot).is_some() && is_lan_coming(snapshot)
}

/// Whether the saved setting lets a host listen on this network.
fn lan_allowed() -> bool {
    rdx_session::lan::hosting::installed().allows_lan()
}

/// What a report of the host says of LAN hosting to the start that reads it, against the
/// report before it.
#[derive(Debug, PartialEq, Eq)]
enum LanTurn {
    /// Nothing that the start acts on.
    Unchanged,
    /// The saved setting keeps LAN hosting off, which is said now.
    Off,
    /// The host listens on this network again after it had stopped, and says that no
    /// pairing code is open: it closed the one it gave with its listener, so the next one
    /// is owed now. A host that only lost its address kept its code, and is not said to
    /// be back.
    Back,
}

/// Follows what a host says of LAN hosting once its start has said how to join it. That
/// the saved setting keeps LAN hosting off is said when the host first offers none for that
/// setting, and again each time that is so after it was not: the setting can be turned off
/// and on again while the host runs. It is said once for each time, also of a host that
/// had no address on this network to lose, or that has none left anywhere and listens again
/// later. A host that offers none for another reason is not said to have it off.
#[derive(Default)]
struct LanWatch {
    /// Whether the last report was of a host that offers no LAN hosting while the saved
    /// setting keeps it off, which was said then.
    was_kept_off: bool,
    was_on_lan: bool,
    /// Whether the host stopped listening on this network and has not been seen back.
    has_left: bool,
}

impl LanWatch {
    /// Takes this report of the host. `allows_lan` reads the saved setting, and is asked
    /// only of a host that says it offers no LAN hosting.
    fn observe(&mut self, snapshot: &HostSnapshot, allows_lan: impl FnOnce() -> bool) -> LanTurn {
        let is_on_lan = !lan_targets(snapshot).is_empty();
        let has_closed = std::mem::replace(&mut self.was_on_lan, is_on_lan) && !is_on_lan;
        self.has_left |= has_closed;
        // The setting decides, not what the host stopped doing: a host with no address on
        // this network reports the same before and after it is turned off.
        let offers_none = snapshot.pairing == rdx_control::PairingAvailability::Unavailable;
        let is_kept_off = offers_none && !allows_lan();
        let was_kept_off = std::mem::replace(&mut self.was_kept_off, is_kept_off);
        if is_kept_off && !was_kept_off {
            return LanTurn::Off;
        }
        let is_back = is_on_lan && std::mem::take(&mut self.has_left);
        let is_code_open = snapshot.pairing == rdx_control::PairingAvailability::Open;
        if is_back && !is_code_open {
            LanTurn::Back
        } else {
            LanTurn::Unchanged
        }
    }
}

/// Firewall advice is reported, or no longer worth waiting for.
fn firewall_settled(checked: bool, listening_for: Option<Duration>) -> bool {
    checked || listening_for.is_some_and(|elapsed| elapsed >= FIREWALL_WAIT)
}

fn join_target(snapshot: &HostSnapshot) -> Option<IpAddr> {
    if snapshot.listener != "listening" || snapshot.address.is_none() {
        return None;
    }
    snapshot
        .endpoints
        .iter()
        .find(|endpoint| endpoint.transport == rdx_control::HostTransport::Tailscale)
        .map(|endpoint| endpoint.address.ip())
}

fn lan_targets(snapshot: &HostSnapshot) -> Vec<std::net::SocketAddr> {
    if snapshot.listener != "listening" {
        return Vec::new();
    }
    snapshot
        .endpoints
        .iter()
        .filter(|endpoint| endpoint.transport == HostTransport::Lan)
        .map(|endpoint| endpoint.address)
        .collect()
}

/// What a start says when the host that listened has no address left to listen on.
pub const UNBOUND: &str = "Windows listeners are no longer bound.";

fn report_state(
    output: &mut impl Write,
    snapshot: &HostSnapshot,
    banner: &mut Banner,
) -> io::Result<()> {
    let target = join_target(snapshot);
    let lan = lan_targets(snapshot);
    let had_targets = banner.last_target.is_some() || !banner.last_lan.is_empty();
    if snapshot.listener == "failed" {
        return Err(failure(
            "The Windows host listener failed. Hosting was not available.",
        ));
    }
    if snapshot.listener == "listening"
        && (target.is_none() && lan.is_empty()
            || snapshot.address.as_ref().is_none_or(|address| {
                !snapshot
                    .endpoints
                    .iter()
                    .any(|endpoint| endpoint.address.to_string() == *address)
            }))
    {
        return Err(failure(
            "The Windows host reported listening without a matching endpoint.",
        ));
    }
    if snapshot.listener == "listening" {
        let mut fresh = banner.lines.update(&snapshot.endpoints, &mut banner.names);
        fresh.extend(banner.lines.causes(&mut banner.names));
        if !fresh.is_empty() {
            if !std::mem::replace(&mut banner.header_shown, true) {
                writeln!(output, "{}", banner.header)?;
            }
            for line in fresh {
                writeln!(output, "{line}")?;
            }
            output.flush()?;
        }
    }
    banner.write_under_join_lines(output)?;
    banner.last_target = target;
    banner.last_lan = lan;
    if had_targets && banner.last_target.is_none() && banner.last_lan.is_empty() {
        writeln!(output, "{UNBOUND}")?;
        output.flush()?;
    }
    banner.was_listening |= snapshot.listener == "listening";
    Ok(())
}

/// Says who the host lets in over Tailscale, for a line that has been owed this long, or
/// None while that cannot be said without waiting.
type AccessSays = Box<dyn Fn(Duration) -> Option<&'static str>>;

/// What the host command has already printed about how to join.
struct Banner {
    header: &'static str,
    header_shown: bool,
    capabilities_shown: bool,
    was_listening: bool,
    last_target: Option<IpAddr>,
    last_lan: Vec<std::net::SocketAddr>,
    lines: JoinLines,
    names: SelfName,
    /// Who may join over Tailscale, where this start says it under its join lines.
    access: Option<AccessSays>,
}

impl Banner {
    fn new(header: &'static str, names: SelfName, access: Option<AccessSays>) -> Self {
        Self {
            header,
            header_shown: false,
            capabilities_shown: false,
            was_listening: false,
            last_target: None,
            last_lan: Vec::new(),
            lines: JoinLines::default(),
            names,
            access,
        }
    }

    /// Whether everything about how to join is written: the join lines, who may use the
    /// Tailscale one, and what a viewer gets.
    fn is_written(&self) -> bool {
        self.capabilities_shown
    }

    /// Under the join lines, once each: who may join over Tailscale, and then what a viewer
    /// gets. The first is asked for at every call until it can be said, which takes a
    /// moment for a host that has not saved its report yet, and the second waits for it,
    /// so that it stands directly under the join lines.
    fn write_under_join_lines(&mut self, output: &mut impl Write) -> io::Result<()> {
        if !self.header_shown {
            return Ok(());
        }
        if let Some(say) = &self.access {
            if host_banner::write_access_line_once(output, &mut self.lines, say)? {
                return Ok(());
            }
        }
        if !std::mem::replace(&mut self.capabilities_shown, true) {
            writeln!(output, "{HOSTED_CAPABILITIES}")?;
        }
        output.flush()
    }
}

type PrivateInvitation = (WindowsHostClient, String, invitation::Reply);

enum PresentationError {
    Output(io::Error),
    Private,
}

/// Asks the host for a new code, as the lease holder where `owner_nonce` proves the lease,
/// and otherwise as another command of the account. Blocks until the host answers.
///
/// The lease holder asks only while it shows no code that is still good. So it never asks
/// for the host's first code, which goes with the LAN hosting a host starts with: a host that
/// has spent that one, with a code that did not arrive or by a setting that was off for a
/// moment, answers that nothing changed, and its terminal would be left without a code.
/// Another command is given a renewal only, and only by a background host
/// (`rdx_control::invitation::granted`): an elevated one gives none to a command without
/// administrator rights, which is said here before the host is asked.
fn fetch_code(
    instance: &HostInstance,
    owner_nonce: Option<&str>,
    reply: Duration,
) -> io::Result<PrivateInvitation> {
    let mut client = WindowsHostClient::connect()?;
    if client.inspect(reply)?.instance != *instance {
        return Err(failure("private invitation owner changed"));
    }
    if owner_nonce.is_none() && lacks_host_rights(&client) {
        return Err(failure(rdx_words::host::CODE_NEEDS_ELEVATION));
    }
    let mode = invitation::Mode::Renew;
    let (nonce, reply) = match client.request_invitation(instance, owner_nonce, mode) {
        Ok(asked) => asked,
        // A host that gives this command no code closes the connection without a word. A
        // reply that did not come in time, or a pipe that failed, is said as it is.
        Err(error) if owner_nonce.is_none() && error.kind() == io::ErrorKind::UnexpectedEof => {
            return Err(failure(NOT_ISSUED))
        }
        Err(error) => return Err(error),
    };
    Ok((client, nonce, reply))
}

/// Whether the host runs elevated where this command does not, by each process's own token.
/// Such a host gives this command no code. Where either cannot be read the host is asked
/// all the same, and it judges by the rights it reads itself.
fn lacks_host_rights(client: &WindowsHostClient) -> bool {
    let host = client.runs_elevated();
    matches!(
        (host, rdx_control::current_process_elevated()),
        (Ok(true), Ok(false))
    )
}

/// What a request for the terminal's next code brought.
enum Requested {
    Code(Box<io::Result<PrivateInvitation>>),
    /// A renewal found the host's last code used up, and asked for no code.
    Limited(rdx_control::PairingLimit),
}

/// Asks for the next code on a thread of its own. A renewal (`Ask::Renew`) first asks whether
/// the host's last code was used up, and asks for no code if it was or if no answer came.
fn request_code(
    instance: HostInstance,
    owner_nonce: String,
    ask: Ask,
) -> mpsc::Receiver<Requested> {
    let (sender, receiver) = mpsc::sync_channel(1);
    thread::spawn(move || {
        use rdx_control::LimitAnswer;
        let limit = match ask {
            Ask::Open => LimitAnswer::Unlimited,
            Ask::Renew => rdx_control::pairing_limit_on_running_host(&instance),
        };
        let requested = match limit {
            LimitAnswer::Limited(limit) => Requested::Limited(limit),
            LimitAnswer::Failed => Requested::Code(Box::new(Err(failure(
                "the host did not say whether its last pairing code was used up",
            )))),
            LimitAnswer::Unlimited => Requested::Code(Box::new(fetch_code(
                &instance,
                Some(&owner_nonce),
                LEASE_REPLY,
            ))),
        };
        let _ = sender.send(requested);
    });
    receiver
}

/// What became of a code the host issued.
#[derive(Debug, PartialEq, Eq)]
pub enum CodeDelivery {
    /// It was shown, and the host was told so.
    Delivered,
    /// It was not shown, so the host was not told and closes its pairing window.
    NotShown,
    /// The host kept the code it had.
    Unchanged,
}

/// Shows an issued code through `show` once the host still offers the address it is for, and
/// acknowledges it to the host only when `show` says it was shown.
fn deliver_code(
    instance: &HostInstance,
    result: io::Result<PrivateInvitation>,
    check_reply: Duration,
    show: impl FnOnce(&invitation::Invitation) -> io::Result<bool>,
) -> Result<CodeDelivery, PresentationError> {
    let (mut client, nonce, reply) = result.map_err(|_| PresentationError::Private)?;
    let invitation::Reply::Invitation { invitation } = reply else {
        return Ok(CodeDelivery::Unchanged);
    };
    let observed = WindowsHostClient::connect()
        .and_then(|mut latest| latest.inspect(check_reply))
        .map_err(|_| PresentationError::Private)?;
    if observed.instance != *instance
        || !lan_targets(&observed.snapshot).contains(&invitation.address)
    {
        return Err(PresentationError::Private);
    }
    if !show(&invitation).map_err(PresentationError::Output)? {
        return Ok(CodeDelivery::NotShown);
    }
    client
        .acknowledge_invitation(instance, nonce)
        .map_err(|_| PresentationError::Private)?;
    Ok(CodeDelivery::Delivered)
}

fn present_code(
    output: &mut impl Write,
    instance: &HostInstance,
    result: io::Result<PrivateInvitation>,
    replaces_previous: bool,
    lines: &mut JoinLines,
) -> Result<bool, PresentationError> {
    let delivery = deliver_code(instance, result, LEASE_REPLY, |invitation| {
        super::host_qr::write_code(output, invitation, replaces_previous, lines)?;
        Ok(true)
    })?;
    Ok(delivery == CodeDelivery::Delivered)
}

/// Shorter than the terminal's checks: the host waits five seconds for the acknowledgement,
/// and `show` may use three of them waiting for the interface to draw its card.
const OWNED_CHECK: Duration = Duration::from_secs(1);

/// A fresh pairing code for the host this process owns, handed to `show`. Call it on a thread
/// of its own, never on the one that renews the lease: it blocks while the host answers.
pub fn owned_code(
    lease: &OwnedLease,
    show: impl FnOnce(&invitation::Invitation) -> io::Result<bool>,
) -> io::Result<CodeDelivery> {
    let owner_nonce = Some(lease.command_nonce.as_str());
    let fetched = fetch_code(&lease.instance, owner_nonce, OWNED_CHECK)?;
    deliver_code(&lease.instance, Ok(fetched), OWNED_CHECK, show).map_err(unshown)
}

/// What the host did not issue.
const NOT_ISSUED: &str = "the host did not issue a pairing code";

fn unshown(error: PresentationError) -> io::Error {
    match error {
        PresentationError::Output(error) => error,
        PresentationError::Private => failure(NOT_ISSUED),
    }
}

/// A fresh pairing code of the background host `instance` (one that sign-in startup or
/// `rdx host --detach` keeps alive) for a command that does not hold its lease, handed to
/// `show`, for the interface's card. Such a host gives a renewal, and only to a command with
/// its rights. Call it on a thread of its own: it blocks while the host answers.
pub fn background_code(
    instance: &HostInstance,
    show: impl FnOnce(&invitation::Invitation) -> io::Result<bool>,
) -> io::Result<CodeDelivery> {
    let fetched = fetch_code(instance, None, OWNED_CHECK)?;
    deliver_code(instance, Ok(fetched), OWNED_CHECK, show).map_err(unshown)
}

/// What `rdx host --daemon` (or `--detach` over sign-in startup) says under the join line it
/// printed (`shown`) once the host `instance` that sign-in startup started listens: a
/// pairing code where that host listens on this network. The host already runs, so a code
/// that it does not give is said and the command goes on; output that cannot be written
/// still fails it.
pub(crate) fn installed_code(
    output: &mut impl Write,
    instance: &HostInstance,
    shown: &str,
    invitations: Invitations,
) -> io::Result<()> {
    // One question on its own connection, closed before the code is asked for: the host
    // serves one command at a time.
    let observed = WindowsHostClient::connect().and_then(|mut client| {
        let observed = client.inspect(LEASE_REPLY)?;
        Ok((observed, lacks_host_rights(&client)))
    });
    let observed = match observed {
        Ok((_, true)) => return writeln!(output, "{}", rdx_words::host::CODE_NEEDS_ELEVATION),
        Ok((observed, false)) => observed,
        Err(error) => return no_code(output, &error),
    };
    if observed.instance != *instance || lan_targets(&observed.snapshot).is_empty() {
        return Ok(());
    }
    let mut lines = JoinLines::default();
    lines.mark(shown);
    let listening = super::host_qr::listening_endpoints(&observed.snapshot);
    lines.observe_route(instance.as_str(), listening, &mut SelfName::lookup());
    match present_background_code(output, instance, &mut lines, invitations) {
        Ok(()) => Ok(()),
        Err(error) => no_code(output, &error),
    }
}

fn no_code(output: &mut impl Write, error: &io::Error) -> io::Result<()> {
    writeln!(
        output,
        "Could not get a pairing code ({error}). Hosting continues."
    )
}

/// Prints a fresh code of the background host `instance` under the join lines `lines` holds,
/// as `rdx host up` beside such a host does on macOS, and `rdx host --daemon` as it starts
/// one. A command whose output nobody reads asks for none.
pub(crate) fn present_background_code(
    output: &mut impl Write,
    instance: &HostInstance,
    lines: &mut JoinLines,
    invitations: Invitations,
) -> io::Result<()> {
    use std::io::IsTerminal;
    if invitations == Invitations::Withhold || !io::stdout().is_terminal() {
        return writeln!(output, "{}", rdx_words::host::CODE_WITHHELD);
    }
    let fetched = fetch_code(instance, None, LEASE_REPLY)?;
    match present_code(output, instance, Ok(fetched), false, lines) {
        Ok(true) => Ok(()),
        Ok(false) => Err(failure(NOT_ISSUED)),
        Err(error) => Err(unshown(error)),
    }
}

fn departed(child: &JobChild, timeout: Duration) -> io::Result<Option<bool>> {
    Ok(child.wait_timeout(timeout)?.map(|code| code == 0))
}

fn background_mark_name(host_process: u32) -> Vec<u16> {
    format!(
        "Local\\RDX-{}-background-host-{host_process}",
        rdx_control::CHANNEL
    )
    .encode_utf16()
    .chain(Some(0))
    .collect()
}

/// Held by the `host --detach` owner while its host runs, so other commands can tell a
/// host that outlives terminals from one that closes with another terminal.
struct BackgroundMark(HANDLE);

impl BackgroundMark {
    fn hold(host_process: u32) -> io::Result<Self> {
        let name = background_mark_name(host_process);
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(handle))
    }
}

impl Drop for BackgroundMark {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Running {
    Background,
    Terminal,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Request {
    Foreground,
    Detach,
}

/// Whether the command saved the LAN hosting setting before this start, as `--lan` and
/// `--no-lan` do. A host that already runs has gone by that setting by then, so a start
/// that finds one, or is turned away, must not say that nothing changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LanFlag {
    Absent,
    Saved,
}

/// What a start that was turned away says last where it changed nothing.
const UNCHANGED: &str = "No host state changed.";
/// What it says there after [`LanFlag::Saved`]: only what the start itself did not do.
const NOT_STARTED: &str = "No host was started.";

/// The answer of a start that failed after `--lan` or `--no-lan` saved its setting. Where
/// that answer ends by saying that no host state changed, it says that no host was started.
pub fn after_lan_flag(error: io::Error) -> io::Error {
    let text = error.to_string();
    match text.strip_suffix(UNCHANGED) {
        Some(reason) => io::Error::new(error.kind(), format!("{reason}{NOT_STARTED}")),
        None => error,
    }
}

/// The first line about a background host that already runs.
fn already_in_background(lan: LanFlag) -> &'static str {
    match lan {
        LanFlag::Absent => "RDX is already hosting this PC in the background. Nothing changed.",
        LanFlag::Saved => "RDX is already hosting this PC in the background.",
    }
}

/// Without the mark, the running host is treated as one a terminal keeps alive, so a
/// missed mark refuses rather than promising hosting that outlives that terminal.
/// A host that sign-in startup started holds no mark: see [`running_keeper`].
fn running_owner(host_process: u32) -> Running {
    let name = background_mark_name(host_process);
    let handle = unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, 0, name.as_ptr()) };
    if handle.is_null() {
        return Running::Terminal;
    }
    unsafe { CloseHandle(handle) };
    Running::Background
}

/// A background host is reported with how to join it. A host that another terminal
/// keeps alive is refused: reporting it would suggest hosting that survives that terminal.
fn existing_host(running: Running, request: Request) -> Result<(), &'static str> {
    match (running, request) {
        (Running::Background, _) => Ok(()),
        (Running::Terminal, Request::Foreground) => Err("RDX is already hosting this PC from another terminal. Use that terminal for its pairing code, or stop it with rdx host down. No host state changed."),
        (Running::Terminal, Request::Detach) => Err("RDX is already hosting this PC from another terminal, and closing that terminal stops it. To host in the background, stop it with Ctrl+C there or rdx host down, then run rdx host --detach again. No host state changed."),
    }
}

/// Who keeps the host `observed` alive: a background owner by its mark, or sign-in startup
/// by its own record of the host it started. Installed startup alone proves nothing, since a
/// terminal's host can run beside it; a record that cannot be read is a terminal's.
fn running_keeper(observed: &rdx_control::HostObservation) -> Running {
    use super::windows_startup::StartedHost;
    if running_owner(observed.process_id) == Running::Background
        || super::windows_startup::started_host(observed) == Some(StartedHost::This)
    {
        Running::Background
    } else {
        Running::Terminal
    }
}

/// Reports a host that already runs in this session, or refuses per `existing_host`.
/// `false` means no host is running.
fn report_existing(output: &mut impl Write, request: Request, lan: LanFlag) -> io::Result<bool> {
    // One question, and the connection is closed before anything else: the host serves one
    // local client at a time, and the report below may wait two seconds for the host's own
    // report on who it lets in, during which nothing else could ask the host anything.
    let observed = {
        let mut client = match WindowsHostClient::connect() {
            Ok(client) => client,
            Err(error) if error.kind() == io::ErrorKind::TimedOut => return Ok(false),
            Err(error) => return Err(error),
        };
        client.inspect(LEASE_REPLY)?
    };
    existing_host(running_keeper(&observed), request)
        .map_err(|message| io::Error::new(io::ErrorKind::AlreadyExists, message))?;
    report_running(output, &observed, lan, request)?;
    Ok(true)
}

fn hosting_already() -> io::Result<bool> {
    match WindowsHostClient::connect() {
        Ok(mut client) => {
            client.inspect(LEASE_REPLY)?;
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::TimedOut => Ok(false),
        Err(error) => Err(error),
    }
}

/// `true` means this lease received the cleanup receipt. A second stop owner may
/// finish cleanly, but this caller cannot claim its receipt.
fn stop_owned(lease: &mut WindowsOwnerLease, child: &JobChild) -> io::Result<bool> {
    let outcome = lease.stop(STOP_REPLY);
    let confirmed = matches!(outcome, Ok(StopOutcome::Confirmed(_)));
    let wait = if confirmed {
        Duration::from_secs(1)
    } else {
        STOP_REPLY
    };
    if departed(child, wait)? != Some(true) {
        return Err(failure("Windows host exit and cleanup were not confirmed."));
    }
    Ok(confirmed)
}

/// Whether a background owner holds its mark for the observed host. Cheap, and worth asking
/// again: the owner takes the mark a moment after its host begins to answer.
pub(crate) fn has_background_owner(host_process: u32) -> bool {
    running_owner(host_process) == Running::Background
}

/// Whether sign-in startup is installed, which also makes a host outlive terminals. None when
/// it could not be read. The read uses a thread-bound Task Scheduler connection, so call it
/// from one long-lived thread.
pub(crate) fn starts_at_sign_in() -> Option<bool> {
    // Not `startup_installed`, which reads a failure as "not installed".
    let resolved = super::windows_startup::resolve().ok()?;
    Some(matches!(
        resolved,
        super::windows_startup::OwnedInstall::ExactOwned(_)
    ))
}

/// Hosts until `owner.stop` is set, for the full-screen interface. Unlike `up` it installs no
/// console handler and reads no input, and it asks for no pairing code: the interface asks
/// for its own through `owned_code` and shows it in a card.
pub fn host_from_interface(output: &mut impl Write, owner: InterfaceOwner) -> io::Result<Hosted> {
    host(
        &mut Detachable::new(output),
        Owner::Interface(owner),
        Invitations::Withhold,
    )
}

pub fn up(
    output: &mut impl Write,
    launcher: Option<LauncherOwner>,
    lan: LanFlag,
) -> io::Result<()> {
    let terminal = TerminalOwner::capture(launcher)?;
    if report_existing(output, Request::Foreground, lan)? {
        return Ok(());
    }
    let hosted = host(
        &mut Detachable::new(&mut *output),
        Owner::Terminal(terminal),
        Invitations::Request,
    )?;
    if hosted == Hosted::Moved {
        writeln!(output, "{}", rdx_words::host::MOVED_FROM_TERMINAL)?;
    }
    Ok(())
}

/// What `host --detach` answers where no desktop session can keep a host.
const NO_DESKTOP: &str = "Background hosting must start from a signed-in desktop session, not SSH. No host state changed.";

/// `host --detach`: starts the background owner and returns once it shows how to join.
/// With `Invitations::Withhold` the launcher cannot show a pairing code, and the owner is told.
/// A start whose output is no terminal (an updater's, which restarts the host with no window)
/// withholds too, as a macOS or Linux start does: the host would open pairing on this network
/// for a code that nobody sees.
pub fn detach(output: &mut impl Write, invitations: Invitations, lan: LanFlag) -> io::Result<()> {
    use std::io::IsTerminal;
    let invitations = if io::stdout().is_terminal() {
        invitations
    } else {
        Invitations::Withhold
    };
    super::windows_startup::require_active_gui_owner().map_err(|_| failure(NO_DESKTOP))?;
    // Before the installed host is started: a host that a terminal keeps alive moves to the
    // background whether or not RDX also starts at sign-in.
    if let Some(instance) = movable_host()? {
        return move_to_background(output, &instance);
    }
    if super::windows_startup::startup_installed() {
        writeln!(
            output,
            "RDX already starts at sign-in on this PC, so --detach starts that installed host."
        )?;
        return super::windows_startup::start_installed(output, invitations);
    }
    if report_existing(output, Request::Detach, lan)? {
        return Ok(());
    }
    super::windows_firewall::admit_before_listening(
        &super::windows_host_install::current_host_path()?,
        true,
        output,
        &mut || Ok(()),
    )?;
    super::windows_host_install::ensure(&mut || Ok(()))?;
    let started = start_background_owner(invitations, None)?;
    await_owner(output, started)
}

/// The host that a terminal or an interface keeps alive in this session, where its own report
/// says that it can move to the background. None where no host runs, where one runs in the
/// background already, and where the host says no: an older host does not know the question,
/// and its terminal's host is refused as before.
fn movable_host() -> io::Result<Option<HostInstance>> {
    let mut client = match WindowsHostClient::connect() {
        Ok(client) => client,
        Err(error) if error.kind() == io::ErrorKind::TimedOut => return Ok(None),
        Err(error) => return Err(error),
    };
    let observed = client.inspect(LEASE_REPLY)?;
    if running_keeper(&observed) == Running::Background || !client.moves_lease(&observed.instance) {
        return Ok(None);
    }
    Ok(Some(observed.instance))
}

/// `host --detach` beside a host that a terminal or an interface keeps alive: a background
/// owner takes it over as it runs (`adopt`), and the terminal or interface lets go of it.
/// Nothing is installed or started, and no pairing code is asked for: the host runs already,
/// and gives one to `rdx host up` as any background host does. How to join it is what the
/// terminal or interface it was started from said, and what `rdx host up` says again.
fn move_to_background(output: &mut impl Write, instance: &HostInstance) -> io::Result<()> {
    writeln!(output, "{}", rdx_words::host::MOVING_TO_BACKGROUND)?;
    output.flush()?;
    let started = start_background_owner(Invitations::Withhold, Some(instance))?;
    await_owner(&mut *output, started)?;
    writeln!(output, "{}", rdx_words::host::NO_CODE_REQUESTED)
}

/// Passes on what the background owner `started` says until it is ready, or reports why it
/// stopped first.
fn await_owner(
    output: &mut impl Write,
    (owner, pipe, placement): (Started, io::PipeReader, JobPlacement),
) -> io::Result<()> {
    let lines = OwnerLines::read(pipe);
    let mut has_exited =
        || -> io::Result<bool> { Ok(owner.wait_timeout(Duration::ZERO)?.is_some()) };
    let relayed = relay(&lines.lines, output, placement, &mut has_exited);
    // The read ends whatever the relay's outcome. After a relay that failed, this command
    // reports a failure, so an owner that is not yet ready must not go on hosting: its next
    // write, its ready marker included, meets the closed pipe and it stops, as when its launcher
    // exits early. Left to end at the owner's next line, the read would let that line through,
    // and an owner whose next line is its ready marker would host on after the failure.
    lines.close();
    let Relayed::Stopped(failed) = relayed? else {
        return Ok(());
    };
    // The owner exits right after its failure; a retry should not meet it still running.
    let _ = owner.wait_timeout(OWNER_EXIT);
    Err(io::Error::other(failed.unwrap_or_else(|| {
        "Background hosting stopped before it was ready.".into()
    })))
}

/// Starts `rdx host detached-owner` with a hidden console of its own, outside the terminal's job
/// where Windows allows it: closing this terminal does not reach it, and the console tools it
/// runs (such as tailscale.exe) open no windows. It inherits only its standard handles, so it
/// holds neither the terminal (or the interface's screen) nor a pipe that captures this
/// command's output. Its own output comes back through the returned pipe.
///
/// With `adopted`, the owner takes over that running host in place of starting one.
fn start_background_owner(
    invitations: Invitations,
    adopted: Option<&HostInstance>,
) -> io::Result<(Started, io::PipeReader, JobPlacement)> {
    let program = std::env::current_exe()?;
    // The owner's console is hidden: a QR code is drawn for this command's, which shows it.
    let qr = super::host_qr::shows_qr().then(|| qr_console_word(super::host_qr::console_size()));
    let mut env = Vec::new();
    if invitations == Invitations::Withhold {
        env.push((NO_INVITATION_ENV, "1"));
    }
    if let Some(word) = &qr {
        env.push((QR_ENV, word.as_str()));
    }
    if let Some(instance) = adopted {
        env.push((MOVE_ENV, instance.as_str()));
    }
    let owner = Launch {
        program: &program,
        args: &[OsString::from("host"), OsString::from("detached-owner")],
        env: &env,
    };
    spawn_breaking_away(&owner, CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP).map_err(|error| {
        match error {
            BreakawayError::Spawn(error) => io::Error::new(
                error.kind(),
                format!("Background hosting could not start outside this terminal's process group ({error}). Use rdx host --daemon instead. No host state changed."),
            ),
            refused => io::Error::other(format!("{refused} No host state changed.")),
        }
    })
}

/// How the background owner's progress ended for the launching command.
#[derive(Debug, PartialEq, Eq)]
enum Relayed {
    Ready,
    /// The owner stopped first, with the failure it reported, if any.
    Stopped(Option<String>),
}

/// How often the launching command looks whether the background owner has exited while it
/// waits for the owner's next line.
const OWNER_POLL: Duration = Duration::from_millis(100);
/// How long lines the owner wrote before it exited are still read.
const OWNER_DRAIN: Duration = Duration::from_millis(300);
/// How long a launching command waits for an owner that reported its failure to exit.
const OWNER_EXIT: Duration = Duration::from_secs(5);

/// How long `OwnerLines::close` tries to end a read that is still waiting.
const READER_CLOSE: Duration = Duration::from_secs(1);

/// A line of the background owner's output. It can hold a pairing code or a row of its QR
/// code, so it is wiped when dropped.
type SecretLine = Zeroizing<String>;

/// The background owner's output, line by line, read on a thread of its own. The thread stops
/// after either marker, the last line the launching command needs, at end-of-file, or when
/// [`OwnerLines::close`] ends its read.
struct OwnerLines {
    lines: mpsc::Receiver<io::Result<SecretLine>>,
    reader: thread::JoinHandle<()>,
}

impl OwnerLines {
    fn read(pipe: io::PipeReader) -> Self {
        let (sender, lines) = mpsc::channel();
        let reader = thread::spawn(move || {
            for line in SecretLines::new(pipe) {
                let is_last = !matches!(
                    line.as_ref().map(|line| owner_line(line)),
                    Ok(OwnerLine::Text(_))
                );
                if sender.send(line).is_err() || is_last {
                    break;
                }
            }
        });
        Self { lines, reader }
    }

    /// Ends the read once the relay has ended. After an answer, only an owner that exited
    /// without either marker leaves it waiting, while another process holds a copy of the
    /// owner's output (see `relay`): that wait would last as long as that process, hours for a
    /// viewer, and keep this thread and the pipe. After a relay that failed, an owner that still
    /// runs is left with a closed pipe. A thread between two reads has nothing to cancel, so the
    /// cancel is repeated until the thread ends, for a bounded time.
    fn close(self) {
        let deadline = Instant::now() + READER_CLOSE;
        while !self.reader.is_finished() && Instant::now() < deadline {
            // SAFETY: the handle is the reader thread's own, open while `self.reader` lives;
            // the only I/O that thread does is reading the owner's output.
            unsafe { CancelSynchronousIo(self.reader.as_raw_handle()) };
            thread::sleep(Duration::from_millis(10));
        }
    }
}

/// How much of the owner's output is read at once.
const OWNER_READ: usize = 4096;

/// Splits a stream into lines as `BufRead::lines` does (a line ends at "\n" or "\r\n", and
/// a last line without one is a line too), but holds what it reads only in buffers that are
/// wiped when dropped: a `BufReader`, and a `Vec` that grows by itself, leave copies behind.
struct SecretLines<R> {
    source: R,
    /// What was read and not yet handed out as a line.
    pending: Zeroizing<Vec<u8>>,
    is_at_end: bool,
}

impl<R: Read> SecretLines<R> {
    fn new(source: R) -> Self {
        Self {
            source,
            pending: Zeroizing::new(Vec::with_capacity(OWNER_READ)),
            is_at_end: false,
        }
    }

    /// Hands out the first `length` bytes as a line and drops `consumed` bytes, its ending
    /// included.
    fn take(&mut self, length: usize, consumed: usize) -> io::Result<SecretLine> {
        let text = &self.pending[..length];
        let text = text.strip_suffix(b"\r").unwrap_or(text);
        let line = std::str::from_utf8(text)
            .map(|text| {
                let mut line = Zeroizing::new(String::with_capacity(text.len()));
                line.push_str(text);
                line
            })
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "owner output is not UTF-8"));
        self.pending.drain(..consumed);
        line
    }

    /// Reads more of the stream; 0 at its end.
    fn fill(&mut self) -> io::Result<usize> {
        if self.pending.len() == self.pending.capacity() {
            let mut larger = Zeroizing::new(Vec::with_capacity(self.pending.capacity() * 2));
            larger.extend_from_slice(&self.pending);
            // The smaller buffer is wiped as it is dropped here.
            self.pending = larger;
        }
        let start = self.pending.len();
        let capacity = self.pending.capacity();
        self.pending.resize(capacity, 0);
        let read = loop {
            match self.source.read(&mut self.pending[start..]) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                read => break read,
            }
        };
        self.pending.truncate(start + *read.as_ref().unwrap_or(&0));
        read
    }
}

impl<R: Read> Iterator for SecretLines<R> {
    type Item = io::Result<SecretLine>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(end) = self.pending.iter().position(|&byte| byte == b'\n') {
                return Some(self.take(end, end + 1));
            }
            if self.is_at_end {
                let length = self.pending.len();
                return (length > 0).then(|| self.take(length, length));
            }
            match self.fill() {
                Ok(0) => self.is_at_end = true,
                Ok(_) => {}
                Err(error) => return Some(Err(error)),
            }
        }
    }
}

/// Shows the background owner's progress until the owner is ready to host on its own, or has
/// stopped. End-of-file alone cannot say that it stopped: a process that another thread of this
/// command started while the owner was being started can hold a copy of the owner's output (in
/// the interface, a viewer it opens for a join). So a failure the owner reports ends the wait
/// at once, and once `has_exited` says that the owner is gone, only what it already wrote is
/// read.
fn relay(
    lines: &mpsc::Receiver<io::Result<SecretLine>>,
    output: &mut impl Write,
    placement: JobPlacement,
    has_exited: &mut dyn FnMut() -> io::Result<bool>,
) -> io::Result<Relayed> {
    loop {
        match lines.recv_timeout(OWNER_POLL) {
            Ok(line) => {
                if let Some(ended) = show_owner_line(&line?, output, placement)? {
                    return Ok(ended);
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(Relayed::Stopped(None)),
            Err(mpsc::RecvTimeoutError::Timeout) if has_exited()? => {
                return drain_owner(lines, output, placement)
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

/// The lines an owner that has exited wrote before it did.
fn drain_owner(
    lines: &mpsc::Receiver<io::Result<SecretLine>>,
    output: &mut impl Write,
    placement: JobPlacement,
) -> io::Result<Relayed> {
    while let Ok(line) = lines.recv_timeout(OWNER_DRAIN) {
        if let Some(ended) = show_owner_line(&line?, output, placement)? {
            return Ok(ended);
        }
    }
    Ok(Relayed::Stopped(None))
}

/// Shows one line of the owner's, and how the relay ended when the line ends it.
fn show_owner_line(
    line: &str,
    output: &mut impl Write,
    placement: JobPlacement,
) -> io::Result<Option<Relayed>> {
    match owner_line(line) {
        OwnerLine::Ready => {
            if let Some(note) = placement.note() {
                writeln!(output, "{note}")?;
            }
            writeln!(
                output,
                "Hosting continues in the background. Stop with rdx host down."
            )?;
            Ok(Some(Relayed::Ready))
        }
        // The owner writes nothing after its failure.
        OwnerLine::Failed(error) => Ok(Some(Relayed::Stopped(Some(error.to_owned())))),
        OwnerLine::Text(text) => {
            writeln!(output, "{text}")?;
            output.flush()?;
            Ok(None)
        }
    }
}

/// What the background owner answers when it was started outside an active desktop.
const OWNER_NO_DESKTOP: &str =
    "Background hosting must start from a signed-in desktop session. No host state changed.";

/// The terminal-less owner that `detach` starts. It reports progress on its standard
/// output until the launching command has what it needs, then keeps hosting silently.
pub fn detached_owner(output: &mut impl Write) -> io::Result<()> {
    super::windows_startup::require_active_gui_owner().map_err(|_| failure(OWNER_NO_DESKTOP))?;
    let invitations = if std::env::var_os(NO_INVITATION_ENV).is_some() {
        Invitations::Withhold
    } else {
        Invitations::Request
    };
    if let Some(word) = std::env::var_os(QR_ENV) {
        super::host_qr::show_qr_for_launcher(word.to_str().and_then(qr_console));
    }
    let mut output = Detachable::new(output);
    let result = match std::env::var_os(MOVE_ENV) {
        Some(instance) => adopt(&mut output, instance.to_str().unwrap_or_default()),
        None => host(&mut output, Owner::Detached, invitations),
    };
    if let Err(error) = &result {
        if !output.detached {
            let _ = writeln!(output.inner, "{FAILURE_MARKER}{error}");
        }
    }
    result.map(|_| ())
}

/// What a background owner says where the host it asked for was not moved.
fn move_refused(refusal: Refusal) -> &'static str {
    use rdx_words::host;
    match refusal {
        Refusal::Stopping => host::MOVE_STOPPING,
        Refusal::Background => host::MOVE_ALREADY_BACKGROUND,
        Refusal::Busy => host::MOVE_BUSY,
        Refusal::Rights => host::MOVE_NEEDS_ELEVATION,
        Refusal::KeptInJob => host::MOVE_KEPT_IN_JOB,
        Refusal::JobUnreadable => host::MOVE_JOB_UNREADABLE,
        Refusal::HandOver => host::MOVE_HAND_OVER_FAILED,
    }
}

/// The host and its mark, as the background owner takes them over (`adopt`).
type Taken = (JobChild, BackgroundMark, bool);

/// Takes over the running host `instance`, which a terminal or an interface keeps alive, as
/// the background owner of `rdx host --detach`, and keeps it alive from then on. The host's
/// job and its background mark are held before the host is told that its lease is taken, so
/// the host is never without an owner that keeps it, and a step that fails before then
/// leaves it with the terminal or interface that keeps it.
fn adopt<W: Write>(output: &mut Detachable<W>, instance: &str) -> io::Result<Hosted> {
    let instance: HostInstance = instance.parse()?;
    let mut client = WindowsHostClient::connect()?;
    let observed = client.inspect(LEASE_REPLY)?;
    // Another host started since the launcher asked: that one is not what it was told to move.
    if observed.instance != instance {
        return Err(failure(rdx_words::host::MOVE_NOT_TAKEN));
    }
    let adoption = client.adopt_lease(&instance, |offered| -> io::Result<Taken> {
        // SAFETY: `offered.job` was duplicated exclusively into this process by the current
        // host owner via `JobChild::share_job` for this lease transfer.
        let child = unsafe { JobChild::adopt(offered.job, offered.process)? };
        let mark = BackgroundMark::hold(child.process_id())?;
        Ok((child, mark, offered.in_job))
    });
    let (lease, (child, mark, in_job)) = match adoption {
        Ok(Adoption::Leased(lease, taken)) => (*lease, taken),
        Ok(Adoption::Refused(refusal)) => {
            let kind = match refusal {
                Refusal::Background => io::ErrorKind::AlreadyExists,
                Refusal::Rights => io::ErrorKind::PermissionDenied,
                _ => io::ErrorKind::Other,
            };
            return Err(io::Error::new(kind, move_refused(refusal)));
        }
        Ok(Adoption::Unconfirmed(_, (child, mark, _))) => {
            // The host is not this owner's to mark either way. A host that took this owner's
            // lease lost it as the connection closed, and stops: its job is let go of only once
            // it did, or after the time a stop takes. A host that still offers a move did not
            // take it and is its earlier holder's, which holds the job too, so this owner lets
            // go of it at once. One that cannot be asked is waited for as a stopping one.
            drop(mark);
            if !matches!(movable_host(), Ok(Some(found)) if found == instance) {
                let _ = departed(&child, STOP_REPLY);
            }
            return Err(failure(rdx_words::host::MOVE_UNCONFIRMED));
        }
        Err(_) => return Err(failure(rdx_words::host::MOVE_NOT_TAKEN)),
    };
    // The host is this owner's from here on, and runs on whatever becomes of the launcher:
    // the terminal or interface it moved from has said so. So the launcher is told at once
    // that it may return, and what cannot be said to it is not said; a fresh start, by
    // contrast, stops a host whose launcher went before it was ready. The host's join lines
    // were said where it was started.
    if in_job {
        let _ = writeln!(output, "{}", rdx_words::host::MOVED_IN_JOB);
    }
    let _ = output.detach();
    let held = Held {
        child,
        lease,
        names: SelfName::lookup(),
        firewall: None,
        _background: Some(mark),
    };
    hold(output, &Owner::Detached, Invitations::Withhold, held)
}

/// What a start says of a background host that already runs: how to join it and, for
/// `rdx host up`, a new pairing code, which such a host gives another command as it does on
/// macOS, or why it has none where it offers no address on this network. `--detach` asks
/// for none there either.
fn report_running(
    output: &mut impl Write,
    observed: &rdx_control::HostObservation,
    lan: LanFlag,
    request: Request,
) -> io::Result<()> {
    writeln!(output, "{}", already_in_background(lan))?;
    let mut lines = JoinLines::default();
    let mut names = SelfName::lookup();
    for line in lines.update(&observed.snapshot.endpoints, &mut names) {
        writeln!(output, "{line}")?;
    }
    for line in lines.causes(&mut names) {
        writeln!(output, "{line}")?;
    }
    let instance = observed.instance.as_str();
    host_banner::write_access_line(output, &mut lines, instance)?;
    let listening = super::host_qr::listening_endpoints(&observed.snapshot);
    lines.observe_route(instance, listening, &mut names);
    super::host_qr::write_host_code(output, instance, listening, &mut lines)?;
    match request {
        Request::Detach => writeln!(output, "{}", rdx_words::host::NO_CODE_REQUESTED)?,
        Request::Foreground if !lan_targets(&observed.snapshot).is_empty() => {
            present_background_code(output, &observed.instance, &mut lines, Invitations::Request)?;
        }
        Request::Foreground => {
            let notice = host_banner::pairing_notice(observed.snapshot.pairing, lan_allowed);
            writeln!(output, "{notice}")?;
        }
    }
    writeln!(output, "Stop with rdx host down.")
}

fn stop_after(
    lease: &mut WindowsOwnerLease,
    child: &JobChild,
    kind: io::ErrorKind,
    message: &str,
) -> io::Error {
    let stopped = stop_owned(lease, child);
    io::Error::new(
        kind,
        format!(
            "{message} {}",
            if matches!(stopped, Ok(true)) {
                "Cleanup confirmed."
            } else {
                "Cleanup is not confirmed here."
            }
        ),
    )
}

/// Why a host was not started: one already answers in this Windows session. A type of its own
/// so the interface can tell this refusal from any other failure of the start.
#[derive(Debug)]
pub struct AlreadyHosting;

impl std::fmt::Display for AlreadyHosting {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .write_str("RDX is already hosting in this Windows session. Run `rdx host down` first.")
    }
}

impl std::error::Error for AlreadyHosting {}

fn host<W: Write>(
    output: &mut Detachable<W>,
    owner: Owner,
    invitations: Invitations,
) -> io::Result<Hosted> {
    if hosting_already()? {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, AlreadyHosting));
    }
    let names = SelfName::lookup();
    let verified = super::windows_host_install::ensure(&mut || owner.check())?;
    owner.check()?;
    // Before the host process exists: a host that listens without a rule raises Windows' own
    // prompt and leaves a block rule behind.
    owner.admit_firewall(&verified.path, output)?;
    let bootstrap = Bootstrap::new()?;
    let proof = bootstrap.nonce.clone();
    let args = [
        OsString::from("experimental-windows-owned"),
        OsString::from(&bootstrap.path),
        OsString::from(&proof),
    ];
    let host_path = verified.path.clone();
    let firewall = thread::spawn(move || super::windows_firewall::inspect(&host_path));
    let child = JobChild::spawn(&verified.path, &args, owner.launch_mode())?;
    owner.spawned(child.process_id());
    let stream = bootstrap.accept_child(&child, Instant::now() + Duration::from_secs(5))?;
    let mut lease = owner.lease(stream, &proof)?;
    owner.leased(&lease, owner.lets_host_move());
    let background = match owner {
        Owner::Detached => match BackgroundMark::hold(child.process_id()) {
            Ok(mark) => Some(mark),
            Err(error) => {
                return Err(stop_after(
                    &mut lease,
                    &child,
                    error.kind(),
                    "The background host could not be marked as background.",
                ))
            }
        },
        Owner::Terminal(_) | Owner::Interface(_) => None,
    };
    if owner.check().is_err() {
        let confirmed = stop_owned(&mut lease, &child)?;
        return Err(if confirmed {
            // Interrupted: the owner asked for this, and nothing is left running.
            io::Error::new(
                io::ErrorKind::Interrupted,
                "The foreground owner closed before hosting began. Cleanup confirmed.",
            )
        } else {
            failure("The foreground owner closed before hosting began. Check the other stopping command for cleanup confirmation.")
        });
    }
    if let Err(error) = writeln!(output, "Starting Windows hosting…").and_then(|_| output.flush())
    {
        let _ = stop_owned(&mut lease, &child);
        return Err(error);
    }

    let held = Held {
        child,
        lease,
        names,
        firewall: Some(firewall),
        _background: background,
    };
    hold(output, &owner, invitations, held)
}

/// What a start says once its host stopped and confirmed its cleanup.
fn stopped(output: &mut impl Write) -> io::Result<Hosted> {
    writeln!(output, "Hosting stopped. Cleanup confirmed.")?;
    Ok(Hosted::Stopped)
}

/// Keeps the host `held` alive for `owner`, renewing its lease and saying how to join it,
/// until the host stops, the owner closes, or the host moves to the background owner of
/// `rdx host --detach` (a terminal's or an interface's host, `Owner::moves_on`).
fn hold<W: Write>(
    output: &mut Detachable<W>,
    owner: &Owner,
    invitations: Invitations,
    held: Held,
) -> io::Result<Hosted> {
    let Held {
        child,
        mut lease,
        names,
        mut firewall,
        _background,
    } = held;
    let started = Instant::now();
    let mut listening_since = None;
    let access = owner.access_says(lease.instance().as_str());
    let mut banner = Banner::new(owner.header(), names, access);
    let mut invitation_attempts = 0u8;
    let mut code_visible = false;
    let invitations = invitations == Invitations::Request;
    let mut pairing_settled = !invitations;
    let mut codes = CodeSchedule::new(Instant::now());
    let mut invitation_result = None;
    let mut lan = LanWatch::default();
    let mut peers = super::host_peer::PeerLines::default();
    loop {
        if owner.check().is_err() {
            stop_owned(&mut lease, &child)?;
            return stopped(output);
        }
        if let Some(clean) = departed(&child, Duration::ZERO)? {
            if clean {
                return stopped(output);
            }
            return Err(failure(
                "The Windows host exited without confirmed cleanup.",
            ));
        }
        let snapshot = match owner.renew(&mut lease, &child) {
            Ok(Renewal::State(snapshot)) => snapshot,
            // The background owner holds the host now, and this one lets go of it: its job
            // handle closes with it, and the background owner's keeps the host.
            Ok(Renewal::Moved) => return Ok(Hosted::Moved),
            Err(error) => {
                return match departed(&child, STOP_REPLY)? {
                    Some(true) => stopped(output),
                    _ => Err(io::Error::new(
                        error.kind(),
                        format!(
                            "Host lease failed; cleanup is not confirmed by this command: {error}"
                        ),
                    )),
                };
            }
        };
        if snapshot.listener == "listening" {
            listening_since.get_or_insert_with(Instant::now);
        }
        // A host whose join lines are held back listens already, which is what the start's
        // limit asks for.
        let is_held = holds_join_lines(&snapshot, banner.header_shown);
        banner.was_listening |= is_held;
        let reported = if is_held {
            Ok(())
        } else {
            // The QR code of this host's next code names the Tailscale route it reports now.
            let listening = super::host_qr::listening_endpoints(&snapshot);
            let instance = lease.instance().as_str();
            banner
                .lines
                .observe_route(instance, listening, &mut banner.names);
            // A host on no LAN address gives no code, so its code-free QR code stands under
            // what is said of how to join.
            report_state(output, &snapshot, &mut banner).and_then(|()| {
                if banner.is_written() {
                    super::host_qr::write_host_code(output, instance, listening, &mut banner.lines)
                } else {
                    Ok(())
                }
            })
        };
        if let Err(error) = reported {
            return Err(stop_after(
                &mut lease,
                &child,
                error.kind(),
                &error.to_string(),
            ));
        }
        // What follows the join lines waits for the lines under them, which a host that
        // has not saved its report yet holds back for a moment.
        if banner.is_written()
            && firewall
                .as_ref()
                .is_some_and(thread::JoinHandle::is_finished)
        {
            let inbound = firewall
                .take()
                .and_then(|check| check.join().ok())
                .flatten();
            let advice = match inbound {
                Some(inbound) => super::windows_firewall::guidance(&inbound),
                None => Some("Windows Defender Firewall settings could not be read; other devices may be unable to connect.".into()),
            };
            if let Some(advice) = advice {
                if let Err(error) = writeln!(output, "{advice}").and_then(|_| output.flush()) {
                    let _ = stop_owned(&mut lease, &child);
                    return Err(error);
                }
            }
        }
        let turn = if banner.is_written() {
            lan.observe(&snapshot, lan_allowed)
        } else {
            LanTurn::Unchanged
        };
        // A host that closed LAN hosting closed the code it gave, also where this start
        // never said that LAN hosting was off: the setting can be off and on again between
        // two reports. The next code is owed once the host is back on this network, and
        // not only when the code that is on screen would have run out.
        if turn != LanTurn::Unchanged {
            codes.lan_turned(Instant::now());
        }
        // LAN hosting that the saved setting keeps off is said in the place of a pairing
        // code: the host has none to give, and nothing waits for one. The line for this
        // network is owed again once LAN hosting is turned back on.
        if turn == LanTurn::Off {
            banner.lines.forget_lan();
            pairing_settled = true;
            let notice = super::host_lan::OFF_NOTICE;
            if let Err(error) = writeln!(output, "{notice}").and_then(|()| output.flush()) {
                return Err(stop_after(
                    &mut lease,
                    &child,
                    error.kind(),
                    "Could not report LAN pairing status.",
                ));
            }
        }
        // Enter asks for a new code, as it does on macOS and Linux, also after a code was
        // used up. A key pressed while a request is on its way waits for its answer.
        if let Owner::Terminal(terminal) = &owner {
            if invitations && invitation_result.is_none() {
                match terminal.entered() {
                    Ok(true) => {
                        codes.asked(Instant::now());
                        invitation_attempts = 0;
                    }
                    Ok(false) => {}
                    Err(error) => {
                        return Err(stop_after(
                            &mut lease,
                            &child,
                            error.kind(),
                            "Could not read the console.",
                        ));
                    }
                }
            }
        }
        // Once the background owner has detached nobody can read a code, so none is issued.
        let due = codes.due(Instant::now());
        if let Some(ask) = due.filter(|_| {
            invitations
                && invitation_result.is_none()
                && !output.detached
                && banner.is_written()
                && !lan_targets(&snapshot).is_empty()
        }) {
            invitation_attempts += 1;
            invitation_result = Some(request_code(
                lease.instance().clone(),
                lease.command_nonce().to_owned(),
                ask,
            ));
        }
        if let Some(result) = invitation_result
            .as_ref()
            .map(|receiver| receiver.try_recv())
        {
            let outcome = match result {
                Ok(Requested::Limited(limit)) => {
                    invitation_result = None;
                    invitation_attempts = 0;
                    pairing_settled = true;
                    codes.limited();
                    let line = super::pairing_limit::line(
                        limit,
                        "Press Enter here",
                        super::pairing_limit::RESET_COMMAND,
                    );
                    if let Err(error) = writeln!(output, "{line}").and_then(|()| output.flush()) {
                        return Err(stop_after(
                            &mut lease,
                            &child,
                            error.kind(),
                            "Could not report LAN pairing status.",
                        ));
                    }
                    None
                }
                Ok(Requested::Code(result)) => {
                    invitation_result = None;
                    Some(present_code(
                        output,
                        lease.instance(),
                        *result,
                        code_visible,
                        &mut banner.lines,
                    ))
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    invitation_result = None;
                    Some(Err(PresentationError::Private))
                }
                Err(mpsc::TryRecvError::Empty) => None,
            };
            if let Some(outcome) = outcome {
                if let Err(PresentationError::Output(error)) = outcome {
                    return Err(stop_after(
                        &mut lease,
                        &child,
                        error.kind(),
                        "Could not display the LAN pairing code.",
                    ));
                }
                if matches!(outcome, Ok(true)) {
                    code_visible = true;
                    pairing_settled = true;
                    invitation_attempts = 0;
                    codes.shown(Instant::now());
                } else {
                    let exhausted = invitation_attempts >= 3;
                    let wait = Duration::from_secs(if exhausted { 30 } else { 3 });
                    codes.retry_at(Instant::now() + wait);
                    if exhausted {
                        invitation_attempts = 0;
                        pairing_settled = true;
                        let notice = match owner {
                            Owner::Terminal(_) | Owner::Interface(_) => "LAN pairing code is unavailable; hosting remains active and will retry.",
                            Owner::Detached => "LAN pairing code is unavailable; hosting remains active. For a pairing code, press c in rdx tui or run rdx host up.",
                        };
                        if let Err(error) = writeln!(output, "{notice}") {
                            return Err(stop_after(
                                &mut lease,
                                &child,
                                error.kind(),
                                "Could not report LAN pairing status.",
                            ));
                        }
                    }
                }
            }
        }
        // Who tried to join or joined, once how to join is written, while anyone reads.
        if banner.is_written() && !output.detached {
            let has_lan = !lan_targets(&snapshot).is_empty();
            let said = peers.turn(lease.instance().as_str(), has_lan);
            let written = said
                .lines
                .iter()
                .try_for_each(|line| writeln!(output, "{line}"))
                .and_then(|()| output.flush());
            if let Err(error) = written {
                return Err(stop_after(
                    &mut lease,
                    &child,
                    error.kind(),
                    "Could not report who joined.",
                ));
            }
        }
        if matches!(owner, Owner::Detached)
            && !output.detached
            && background_ready(
                banner.is_written(),
                firewall_settled(
                    firewall.is_none(),
                    listening_since.map(|since: Instant| since.elapsed()),
                ),
                offers_code(&snapshot),
                pairing_settled,
            )
        {
            // A launching command that is gone before it hears READY was cancelled (for
            // example Ctrl+C at the last moment), so it reported failure: stop hosting too.
            if let Err(error) = output.detach() {
                return Err(stop_after(
                    &mut lease,
                    &child,
                    error.kind(),
                    "The launching command closed before background hosting was ready.",
                ));
            }
        }
        if !banner.was_listening && started.elapsed() >= START_LIMIT {
            // A host that never listened was never said to have LAN hosting off. Where the
            // saved setting keeps it off, that is why only Tailscale was left to listen
            // on, which the error under it does not say. The stop follows whatever becomes
            // of this line.
            if !lan_allowed() {
                let notice = super::host_lan::OFF_NOTICE;
                let _ = writeln!(output, "{notice}").and_then(|()| output.flush());
            }
            let confirmed = stop_owned(&mut lease, &child)?;
            return Err(failure(if confirmed {
                "Windows host did not bind a LAN or Tailscale listener within 30 seconds. Cleanup confirmed."
            } else {
                "Windows host did not bind a LAN or Tailscale listener within 30 seconds. Check the other stopping command for cleanup confirmation."
            }));
        }
        thread::sleep(Duration::from_secs(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    /// The app bridge tells a start refused outside the desktop by how its sentence begins.
    #[test]
    fn the_refusals_outside_the_desktop_begin_as_the_bridge_reads_them() {
        assert!(NO_DESKTOP.starts_with(crate::ops::host::NEEDS_DESKTOP));
        assert!(OWNER_NO_DESKTOP.starts_with(crate::ops::host::NEEDS_DESKTOP));
    }

    #[test]
    fn listening_requires_an_actual_tailnet_endpoint() {
        let mut snapshot = HostSnapshot {
            listener: "listening".into(),
            ..HostSnapshot::default()
        };
        assert!(join_target(&snapshot).is_none());
        snapshot.address = Some("192.0.2.1:49379".into());
        snapshot.endpoints.push(rdx_control::HostEndpoint {
            transport: rdx_control::HostTransport::Tailscale,
            address: "192.0.2.1:49379".parse().unwrap(),
        });
        assert_eq!(join_target(&snapshot), Some("192.0.2.1".parse().unwrap()));
    }

    #[test]
    fn background_mark_is_visible_only_while_its_owner_holds_it() {
        // This test process's own id: never a live host's, even when one is running.
        let process = std::process::id();
        assert_eq!(running_owner(process), Running::Terminal);
        let mark = BackgroundMark::hold(process).unwrap();
        assert_eq!(running_owner(process), Running::Background);
        assert_eq!(running_owner(process.wrapping_add(4)), Running::Terminal);
        drop(mark);
        assert_eq!(running_owner(process), Running::Terminal);
    }

    #[test]
    fn a_host_kept_by_another_terminal_is_refused_not_reported_as_background() {
        assert_eq!(existing_host(Running::Background, Request::Detach), Ok(()));
        assert_eq!(
            existing_host(Running::Background, Request::Foreground),
            Ok(())
        );
        let detach = existing_host(Running::Terminal, Request::Detach).unwrap_err();
        assert!(detach.contains("closing that terminal stops it"));
        assert!(detach.contains("rdx host --detach"));
        assert!(detach.ends_with("No host state changed."));
        let foreground = existing_host(Running::Terminal, Request::Foreground).unwrap_err();
        assert!(foreground.contains("another terminal"));
        assert!(foreground.ends_with("No host state changed."));
    }

    /// `--lan` and `--no-lan` save their setting before the start, and a host that already
    /// runs goes by it at once. A start that is then turned away, or finds that host, says
    /// what it did not do and no longer that nothing changed.
    #[test]
    fn a_start_that_came_with_a_lan_flag_never_answers_that_nothing_changed() {
        const TERMINAL: &str = "RDX is already hosting this PC from another terminal. Use that terminal for its pairing code, or stop it with rdx host down. No host was started.";
        const TERMINAL_DETACH: &str = "RDX is already hosting this PC from another terminal, and closing that terminal stops it. To host in the background, stop it with Ctrl+C there or rdx host down, then run rdx host --detach again. No host was started.";
        const SSH: &str = "Background hosting must start from a signed-in desktop session, not SSH. No host was started.";
        let kind = io::ErrorKind::AlreadyExists;
        for (refusal, expected) in [
            (
                existing_host(Running::Terminal, Request::Foreground).unwrap_err(),
                TERMINAL,
            ),
            (
                existing_host(Running::Terminal, Request::Detach).unwrap_err(),
                TERMINAL_DETACH,
            ),
            (NO_DESKTOP, SSH),
        ] {
            let said = after_lan_flag(io::Error::new(kind, refusal));
            assert_eq!((said.kind(), said.to_string().as_str()), (kind, expected));
        }
        assert_eq!(
            already_in_background(LanFlag::Saved),
            "RDX is already hosting this PC in the background."
        );
        // Without the flag the line is as it always was.
        assert_eq!(
            already_in_background(LanFlag::Absent),
            "RDX is already hosting this PC in the background. Nothing changed."
        );
        // An answer that says nothing of the kind stays as it is, with what it carries: the
        // interface tells the refusal of a running host by it.
        let other = after_lan_flag(io::Error::new(kind, AlreadyHosting));
        let is_kept =
            |inner: &(dyn std::error::Error + Send + Sync + 'static)| inner.is::<AlreadyHosting>();
        assert!(other.get_ref().is_some_and(is_kept));
    }

    const HEADER: &str = "Hosting this PC. Press Ctrl+C to stop.";

    /// The banner of a start that says nothing of Tailscale access, as the interface's.
    fn banner() -> Banner {
        Banner::new(HEADER, SelfName::fixed(None), None)
    }

    /// The line about who may join over Tailscale stands directly under the join lines, and
    /// what a viewer gets under it. A host that has not saved its report yet holds both
    /// back, and the start goes on meanwhile: it is the one that renews the host's lease.
    #[test]
    fn who_may_join_over_tailscale_stands_under_the_join_lines_before_what_a_viewer_gets() {
        let address = "192.0.2.1:49379";
        let snapshot = HostSnapshot {
            listener: "listening".into(),
            address: Some(address.into()),
            endpoints: vec![rdx_control::HostEndpoint {
                transport: HostTransport::Tailscale,
                address: address.parse().unwrap(),
            }],
            ..HostSnapshot::default()
        };
        let join = "  Over Tailscale:          rdx join 192.0.2.1";
        let said = std::rc::Rc::new(std::cell::Cell::new(None));
        let asked = std::rc::Rc::clone(&said);
        let access: AccessSays = Box::new(move |_| asked.get());
        let mut banner = Banner::new(HEADER, SelfName::fixed(None), Some(access));
        let mut output = Vec::new();
        report_state(&mut output, &snapshot, &mut banner).unwrap();
        assert!(!banner.is_written());
        assert_eq!(
            String::from_utf8_lossy(&output),
            format!("{HEADER}\n{join}\n")
        );
        said.set(Some("Who may join."));
        for _ in 0..2 {
            report_state(&mut output, &snapshot, &mut banner).unwrap();
            assert!(banner.is_written());
        }
        assert_eq!(
            String::from_utf8_lossy(&output),
            format!("{HEADER}\n{join}\nWho may join.\n{HOSTED_CAPABILITIES}\n")
        );

        // A start that says it elsewhere holds nothing back.
        let mut elsewhere = self::banner();
        let mut output = Vec::new();
        report_state(&mut output, &snapshot, &mut elsewhere).unwrap();
        assert!(elsewhere.is_written());
        assert_eq!(
            String::from_utf8_lossy(&output),
            format!("{HEADER}\n{join}\n{HOSTED_CAPABILITIES}\n")
        );
    }

    #[test]
    fn join_target_is_shown_once_and_updates_with_the_endpoint() {
        let mut snapshot = HostSnapshot {
            listener: "listening".into(),
            address: Some("192.0.2.1:49379".into()),
            ..HostSnapshot::default()
        };
        snapshot.endpoints.push(rdx_control::HostEndpoint {
            transport: rdx_control::HostTransport::Tailscale,
            address: "192.0.2.1:49379".parse().unwrap(),
        });
        let mut output = Vec::new();
        let mut banner = banner();
        report_state(&mut output, &snapshot, &mut banner).unwrap();
        report_state(&mut output, &snapshot, &mut banner).unwrap();
        assert!(banner.was_listening);
        let text = String::from_utf8_lossy(&output).into_owned();
        assert_eq!(text.matches("rdx join 192.0.2.1").count(), 1);
        assert_eq!(text.matches("Hosting this PC.").count(), 1);
        assert!(text.contains("Over Tailscale:          rdx join 192.0.2.1"));

        snapshot.address = Some("192.0.2.2:49379".into());
        snapshot.endpoints[0].address = "192.0.2.2:49379".parse().unwrap();
        report_state(&mut output, &snapshot, &mut banner).unwrap();
        let text = String::from_utf8_lossy(&output).into_owned();
        assert!(text.contains("rdx join 192.0.2.2"));
        assert_eq!(text.matches("Hosting this PC.").count(), 1);
    }

    #[test]
    fn lan_only_status_prints_a_typable_join_command_once() {
        let address: std::net::SocketAddr = "192.0.2.20:49379".parse().unwrap();
        let mut snapshot = HostSnapshot {
            listener: "listening".into(),
            address: Some(address.to_string()),
            endpoints: vec![rdx_control::HostEndpoint {
                transport: HostTransport::Lan,
                address,
            }],
            ..HostSnapshot::default()
        };
        let mut output = Vec::new();
        let mut banner = banner();
        report_state(&mut output, &snapshot, &mut banner).unwrap();
        report_state(&mut output, &snapshot, &mut banner).unwrap();
        assert!(banner.was_listening);
        assert!(banner.last_target.is_none());
        let text = String::from_utf8_lossy(&output).into_owned();
        assert_eq!(
            text.matches("This network:            rdx join 192.0.2.20\n")
                .count(),
            1
        );
        assert!(!text.contains(":49379"));
        snapshot.listener = "starting".into();
        snapshot.address = None;
        snapshot.endpoints.clear();
        report_state(&mut output, &snapshot, &mut banner).unwrap();
        assert!(String::from_utf8_lossy(&output).contains("listeners are no longer bound"));
    }

    #[test]
    fn listening_rejects_address_not_in_endpoints() {
        let snapshot = HostSnapshot {
            listener: "listening".into(),
            address: Some("192.0.2.21:49379".into()),
            endpoints: vec![rdx_control::HostEndpoint {
                transport: HostTransport::Lan,
                address: "192.0.2.20:49379".parse().unwrap(),
            }],
            ..HostSnapshot::default()
        };
        assert!(report_state(&mut Vec::new(), &snapshot, &mut banner()).is_err());
    }

    #[test]
    fn background_owner_output_is_discarded_after_it_detaches() {
        let mut output = Detachable::new(Vec::new());
        writeln!(output, "Starting").unwrap();
        output.detach().unwrap();
        writeln!(output, "not shown").unwrap();
        output.flush().unwrap();
        let text = String::from_utf8(output.inner).unwrap();
        let lines: Vec<_> = text.lines().map(owner_line).collect();
        assert_eq!(lines, [OwnerLine::Text("Starting"), OwnerLine::Ready]);
    }

    #[test]
    fn a_closed_launcher_makes_detaching_fail_and_later_output_is_discarded() {
        struct Closed;
        impl Write for Closed {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> io::Result<()> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
        }
        let mut output = Detachable::new(Closed);
        assert_eq!(
            output.detach().unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
        writeln!(output, "not shown").unwrap();
        output.flush().unwrap();
    }

    #[test]
    fn owner_lines_distinguish_markers_from_host_text() {
        assert_eq!(owner_line(READY_MARKER), OwnerLine::Ready);
        assert_eq!(
            owner_line(&format!(
                "{FAILURE_MARKER}The Windows host listener failed."
            )),
            OwnerLine::Failed("The Windows host listener failed.")
        );
        for text in ["rdx-background-ready", "Hosting this PC.", ""] {
            assert_eq!(owner_line(text), OwnerLine::Text(text));
        }
    }

    /// What the owner's process says when the relay asks whether it exited, and whether its
    /// output stays open meanwhile, as it does while another process holds a copy of it.
    #[derive(Clone, Copy)]
    struct OwnerState {
        has_exited: bool,
        is_output_held: bool,
    }

    const RUNNING: OwnerState = OwnerState {
        has_exited: false,
        is_output_held: false,
    };

    /// Relays `lines` on a thread of its own, so that a relay that never ends fails the test
    /// instead of hanging it.
    fn relayed(lines: &str, owner: OwnerState, placement: JobPlacement) -> (Relayed, String) {
        let (sender, written) = mpsc::channel();
        for line in lines.lines() {
            sender.send(Ok(Zeroizing::new(line.to_owned()))).unwrap();
        }
        let (done, result) = mpsc::channel();
        thread::spawn(move || {
            let held = owner.is_output_held.then_some(sender);
            let mut output = Vec::new();
            let mut has_exited = || -> io::Result<bool> { Ok(owner.has_exited) };
            let ended = relay(&written, &mut output, placement, &mut has_exited).unwrap();
            drop(held);
            let _ = done.send((ended, String::from_utf8(output).unwrap()));
        });
        result
            .recv_timeout(Duration::from_secs(10))
            .expect("the relay ended")
    }

    /// The launcher shows the owner's lines as the owner wrote them, its promise to host until
    /// sign-out included: a host left in the launcher's job outlives the end of a scheduled
    /// task (seen on Windows 11). Only the job note comes in, before the last line.
    #[test]
    fn the_launcher_shows_the_owners_lines_and_notes_a_host_left_in_its_job() {
        let header = Owner::Detached.header();
        let owner = format!("{header}\n{HOSTED_CAPABILITIES}\n{READY_MARKER}\nnot shown\n");
        let last = "Hosting continues in the background. Stop with rdx host down.";
        let shown = |placement| {
            let (ended, output) = relayed(&owner, RUNNING, placement);
            assert_eq!(ended, Relayed::Ready);
            output
        };
        assert_eq!(
            shown(JobPlacement::Outside),
            format!("{header}\n{HOSTED_CAPABILITIES}\n{last}\n")
        );
        let note = JobPlacement::Inside.note().unwrap();
        assert_eq!(
            shown(JobPlacement::Inside),
            format!("{header}\n{HOSTED_CAPABILITIES}\n{note}\n{last}\n")
        );
    }

    /// A failure ends the wait at once, also while another process (a viewer that the
    /// interface opened while the owner was being started) holds the owner's output open.
    #[test]
    fn an_owner_that_stops_before_it_is_ready_hands_back_its_failure() {
        let owner = format!("Starting Windows hosting…\n{FAILURE_MARKER}The listener failed.\n");
        for is_output_held in [false, true] {
            let state = OwnerState {
                is_output_held,
                ..RUNNING
            };
            let (ended, output) = relayed(&owner, state, JobPlacement::Outside);
            assert_eq!(ended, Relayed::Stopped(Some("The listener failed.".into())));
            assert_eq!(output, "Starting Windows hosting…\n");
        }
    }

    /// An owner that ended without a word, at end-of-file, or by exiting while another process
    /// holds its output open, ends the wait with what it wrote shown.
    #[test]
    fn an_owner_that_ends_without_its_failure_ends_the_wait() {
        let gone = [
            RUNNING,
            OwnerState {
                has_exited: true,
                is_output_held: true,
            },
        ];
        for owner in gone {
            let (ended, output) =
                relayed("Starting Windows hosting…\n", owner, JobPlacement::Outside);
            assert_eq!(ended, Relayed::Stopped(None));
            assert_eq!(output, "Starting Windows hosting…\n");
        }
    }

    /// The thread that reads the owner's output stops after the ready marker, though the owner
    /// keeps its output open for as long as it hosts.
    #[test]
    fn the_owners_output_is_read_only_until_the_launcher_has_what_it_needs() {
        let (pipe, mut owner) = io::pipe().unwrap();
        let lines = OwnerLines::read(pipe);
        writeln!(owner, "Starting Windows hosting…\n{READY_MARKER}\nnot read").unwrap();
        let mut read = Vec::new();
        loop {
            match lines.lines.recv_timeout(Duration::from_secs(10)) {
                Ok(line) => read.push(line.unwrap().as_str().to_owned()),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => panic!("still reading after {read:?}"),
            }
        }
        assert_eq!(read, ["Starting Windows hosting…", READY_MARKER]);
        drop(owner);
    }

    /// An owner that exited without either marker, while another process holds a copy of its
    /// output (here the test's own write end stands for that copy), leaves no reader behind
    /// once the launcher stops waiting: the read ends and the pipe is released, which the held
    /// copy sees as a closed pipe.
    #[test]
    fn a_launcher_that_stops_waiting_for_an_exited_owner_releases_its_output() {
        let (pipe, mut held) = io::pipe().unwrap();
        let lines = OwnerLines::read(pipe);
        writeln!(held, "Starting Windows hosting…").unwrap();
        let mut output = Vec::new();
        let mut has_exited = || -> io::Result<bool> { Ok(true) };
        let ended = relay(
            &lines.lines,
            &mut output,
            JobPlacement::Outside,
            &mut has_exited,
        );
        assert_eq!(ended.unwrap(), Relayed::Stopped(None));
        lines.close();
        let written = held.write(b"x");
        assert_eq!(
            written.map_err(|error| error.kind()),
            Err(io::ErrorKind::BrokenPipe),
            "the owner's output is still read"
        );
    }

    /// The owner's output is split as `BufRead::lines` splits it, also where a line is longer
    /// than one read and a buffer has to grow: an ending of "\n" or "\r\n", and a last line
    /// without one. Output that is not UTF-8 is an error, as there.
    #[test]
    fn the_owners_lines_are_split_as_buffered_lines_are() {
        let long = "\u{2580}".repeat(OWNER_READ);
        let output = format!("first\r\n\n{long}\nlast");
        let lines: Vec<String> = SecretLines::new(output.as_bytes())
            .map(|line| line.unwrap().as_str().to_owned())
            .collect();
        let buffered: Vec<String> = io::BufRead::lines(output.as_bytes())
            .map(Result::unwrap)
            .collect();
        assert_eq!(lines, buffered);
        assert_eq!(lines, ["first", "", long.as_str(), "last"]);
        let mut garbled = SecretLines::new(&b"\xff\n"[..]);
        let error = garbled.next().unwrap().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    /// The launcher's console reaches its background owner as `QR_ENV` says it: a size the
    /// owner reads back as the launcher found it, and `none`, or anything else, as no console
    /// that can draw a QR code.
    #[test]
    fn the_launchers_console_reaches_its_owner_as_it_was_found() {
        for console in [Some((200, 100)), Some((47, 28)), None] {
            assert_eq!(
                qr_console(&qr_console_word(console)),
                console,
                "{console:?}"
            );
        }
        assert_eq!(qr_console_word(None), "none");
        for garbage in [
            "",
            "200",
            "x100",
            "200x",
            "200x100x3",
            "-1x5",
            "70000x10",
            "20 x 10",
        ] {
            assert_eq!(qr_console(garbage), None, "{garbage}");
        }
    }

    #[test]
    fn background_owner_waits_for_listening_firewall_and_a_settled_code() {
        assert!(!background_ready(false, true, false, false));
        assert!(!background_ready(true, false, false, false));
        assert!(background_ready(true, true, false, false));
        assert!(!background_ready(true, true, true, false));
        assert!(background_ready(true, true, true, true));
    }

    /// What a host reports of itself: whether it listens, what it says of pairing, and one
    /// address for each network it listens on.
    fn reported(
        listener: &str,
        pairing: rdx_control::PairingAvailability,
        transports: &[HostTransport],
    ) -> HostSnapshot {
        let endpoint = |(index, transport): (usize, &HostTransport)| rdx_control::HostEndpoint {
            transport: *transport,
            address: std::net::SocketAddr::from((
                [192, 0, 2, 20 + index as u8],
                rdx_control::PUBLIC_PORT,
            )),
        };
        let endpoints: Vec<_> = transports.iter().enumerate().map(endpoint).collect();
        HostSnapshot {
            listener: listener.into(),
            address: endpoints.first().map(|first| first.address.to_string()),
            endpoints,
            pairing,
            ..HostSnapshot::default()
        }
    }

    /// The host opens LAN hosting beside its Tailscale listener. A start that already has
    /// the Tailscale address waits with its join lines for the LAN address that is still
    /// to come, and a background owner waits for the code that comes with it. Neither
    /// waits where the host says that it has no LAN hosting to offer.
    #[test]
    fn a_start_waits_for_the_lan_address_and_the_code_of_a_host_that_is_about_to_have_them() {
        use rdx_control::PairingAvailability::{Closed, Open, StorageFailed, Unavailable};
        use HostTransport::{Lan, Tailscale};
        // What the host says of pairing, where it listens, whether the join lines are held
        // back for its LAN address, and whether it has a code to give.
        for (pairing, transports, is_held, has_code) in [
            (Closed, &[Tailscale][..], true, true),
            (Closed, &[Tailscale, Lan], false, true),
            (Open, &[Lan], false, true),
            (Unavailable, &[Tailscale], false, false),
            (StorageFailed, &[Tailscale], false, false),
        ] {
            let snapshot = reported("listening", pairing, transports);
            let at = format!("{pairing:?} {transports:?}");
            assert_eq!(holds_join_lines(&snapshot, false), is_held, "{at}");
            assert_eq!(offers_code(&snapshot), has_code, "{at}");
        }
        // Only a host that listens is waited for, and only before the first join line: a
        // host that failed is reported at once, and so is every later change.
        assert!(!holds_join_lines(
            &reported("listening", Closed, &[Tailscale]),
            true
        ));
        for listener in ["starting", "failed"] {
            let snapshot = reported(listener, Closed, &[Tailscale]);
            assert!(!holds_join_lines(&snapshot, false), "{listener}");
        }
    }

    #[test]
    fn lan_hosting_that_the_setting_keeps_off_is_said_at_the_start_and_each_time_it_goes_off() {
        use rdx_control::PairingAvailability::{Closed, Unavailable};
        use HostTransport::{Lan, Tailscale};
        use LanTurn::{Off, Unchanged};
        let (off, on) = (|| false, || true);
        let unasked = || -> bool { panic!("the setting was read for nothing") };
        let tailscale_only = reported("listening", Unavailable, &[Tailscale]);
        let both = reported("listening", Closed, &[Tailscale, Lan]);

        // A host that starts with LAN hosting off says so once.
        let mut lan = LanWatch::default();
        assert_eq!(lan.observe(&tailscale_only, off), Off);
        assert_eq!(lan.observe(&tailscale_only, off), Unchanged);
        // Turned on while the host runs, and off again: it is said again. The setting is
        // not read of a host that offers LAN hosting.
        assert_eq!(lan.observe(&both, unasked), Unchanged);
        assert_eq!(lan.observe(&tailscale_only, off), Off);
        assert_eq!(lan.observe(&tailscale_only, off), Unchanged);

        // A host without Tailscale listens nowhere then, and says it all the same. It says
        // it once: Tailscale that connects later, with LAN hosting still off, turned
        // nothing off.
        let mut lan = LanWatch::default();
        let lan_only = reported("listening", Closed, &[Lan]);
        let nowhere = reported("starting", Unavailable, &[]);
        assert_eq!(lan.observe(&lan_only, unasked), Unchanged);
        assert_eq!(lan.observe(&nowhere, off), Off);
        assert_eq!(lan.observe(&nowhere, off), Unchanged);
        assert_eq!(lan.observe(&tailscale_only, off), Unchanged);

        // A host that has no address on this network while the setting is on has turned
        // nothing off. Turned off then, it reports nothing new, and its terminal says so
        // by the setting, each time.
        let mut lan = LanWatch::default();
        assert_eq!(lan.observe(&tailscale_only, on), Unchanged);
        assert_eq!(lan.observe(&tailscale_only, off), Off);
        assert_eq!(lan.observe(&tailscale_only, off), Unchanged);
        assert_eq!(lan.observe(&tailscale_only, on), Unchanged);
        assert_eq!(lan.observe(&tailscale_only, off), Off);
    }

    /// A host closes the pairing code it gave with the listener it closes. A terminal that
    /// shows such a code is owed the next one as soon as the host listens on this network
    /// again, also where it never said that LAN hosting is off: the setting was turned off
    /// and on again between two reports. A host that only lost its address kept its code.
    #[test]
    fn a_host_that_is_back_on_this_network_without_its_code_is_owed_the_next_one_now() {
        use rdx_control::PairingAvailability::{Closed, Open, Unavailable};
        use HostTransport::{Lan, Tailscale};
        use LanTurn::{Back, Off, Unchanged};
        let (off, on) = (|| false, || true);
        let unasked = || -> bool { panic!("the setting was read for nothing") };
        let shows_code = reported("listening", Open, &[Tailscale, Lan]);
        let without_code = reported("listening", Closed, &[Tailscale, Lan]);
        let opening = reported("listening", Closed, &[Tailscale]);
        let offers_none = reported("listening", Unavailable, &[Tailscale]);

        // What the one report between off and on says: the host is opening LAN hosting
        // again, or still says that it offers none while the setting already reads on.
        for between in [&opening, &offers_none] {
            let mut lan = LanWatch::default();
            assert_eq!(lan.observe(&shows_code, unasked), Unchanged);
            assert_eq!(lan.observe(between, on), Unchanged);
            assert_eq!(lan.observe(&without_code, unasked), Back);
            // Once: nothing more is owed for that close.
            assert_eq!(lan.observe(&without_code, unasked), Unchanged);
        }

        // Said to be off first, the host is back in the same way.
        let mut lan = LanWatch::default();
        assert_eq!(lan.observe(&shows_code, unasked), Unchanged);
        assert_eq!(lan.observe(&offers_none, off), Off);
        assert_eq!(lan.observe(&without_code, unasked), Back);

        // A host that lost its address and has it again says that its code is still open:
        // the code on screen is good, and no other takes its place.
        let mut lan = LanWatch::default();
        assert_eq!(lan.observe(&shows_code, unasked), Unchanged);
        assert_eq!(lan.observe(&offers_none, on), Unchanged);
        assert_eq!(lan.observe(&shows_code, unasked), Unchanged);

        // A host that listens on this network for the first time has not come back.
        let mut lan = LanWatch::default();
        assert_eq!(lan.observe(&offers_none, off), Off);
        assert_eq!(lan.observe(&without_code, unasked), Unchanged);
    }

    #[test]
    fn a_slow_firewall_check_delays_the_background_return_only_briefly() {
        assert!(!firewall_settled(false, None));
        assert!(!firewall_settled(false, Some(Duration::from_secs(1))));
        assert!(firewall_settled(false, Some(FIREWALL_WAIT)));
        assert!(firewall_settled(true, None));
    }

    #[test]
    fn owners_launch_the_host_attached_only_to_a_console() {
        assert!(matches!(
            Owner::Detached.launch_mode(),
            LaunchMode::NoWindow
        ));
        assert!(Owner::Detached.check().is_ok());
        assert!(Owner::Detached
            .header()
            .contains("until you sign out or restart"));
    }

    #[test]
    fn the_interface_owner_names_its_host_process_and_hosts_until_it_is_told_to_stop() {
        let stop = Arc::new(AtomicBool::new(false));
        let owned = Arc::new(Mutex::new(Owned::default()));
        let owner = Owner::Interface(InterfaceOwner {
            stop: Arc::clone(&stop),
            owned: Arc::clone(&owned),
            on_lease: Box::new(|_| {}),
        });
        assert!(owner.check().is_ok());
        owner.spawned(4242);
        assert_eq!(lock(&owned).process_id, Some(4242));
        stop.store(true, Ordering::Release);
        assert_eq!(
            owner.check().unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
    }

    /// The interface's own host takes the firewall step of `rdx host` before it starts, and the
    /// interface's stop (`x` or a quit) ends that step: stopped while the policy is read, the
    /// start ends there, with nothing said and nothing asked. An owner that skipped the step, or
    /// whose stop did not reach it, would go on and return Ok.
    #[test]
    fn the_interface_takes_the_firewall_step_and_its_stop_ends_it() {
        use super::super::windows_firewall::tests::{slot_turn, unnameable_host};
        let _turn = slot_turn();
        let owner = Owner::Interface(InterfaceOwner {
            stop: Arc::new(AtomicBool::new(true)),
            owned: Arc::new(Mutex::new(Owned::default())),
            on_lease: Box::new(|_| {}),
        });
        let mut shown = Vec::new();
        let error = owner
            .admit_firewall(&unnameable_host(), &mut shown)
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(error.to_string(), "The foreground owner closed.");
        assert!(shown.is_empty(), "{}", String::from_utf8_lossy(&shown));
    }

    /// Names, to the asker that `a_host_handed_over_…` starts, the host whose job it is given.
    const ASKER_HOST: &str = "RDX_MOVE_ASKER_HOST";
    const ADOPTED: &str = "move-asker-adopted=";

    /// A process of this account, opened to be waited for and its exit read, as a host's own
    /// connection gives its owner the host's process.
    fn opened(process_id: u32) -> std::os::windows::io::OwnedHandle {
        use std::os::windows::io::FromRawHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        };
        let rights = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE;
        let process = unsafe { OpenProcess(rights, 0, process_id) };
        assert!(!process.is_null(), "{}", io::Error::last_os_error());
        unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(process) }
    }

    /// Whether `process` ends within `timeout`.
    fn ends_within(process: &std::os::windows::io::OwnedHandle, timeout: Duration) -> bool {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::{
            Foundation::WAIT_OBJECT_0, System::Threading::WaitForSingleObject,
        };
        let milliseconds = timeout.as_millis() as u32;
        unsafe { WaitForSingleObject(process.as_raw_handle(), milliseconds) == WAIT_OBJECT_0 }
    }

    /// Not a test of its own: the host that `a_host_handed_over_…` starts in a job of its own,
    /// which only waits to be ended. Ignored, so that only that test runs it, by its name.
    #[test]
    #[ignore = "the host process of a_host_handed_over_outlives_its_terminal_and_ends_with_its_new_owner"]
    fn move_host() {
        thread::sleep(Duration::from_secs(60));
    }

    /// Not a test of its own: the background owner that `a_host_handed_over_…` hands its host
    /// to. It adopts the job whose handle value it reads from its input, says whether it could,
    /// and holds the host until its input ends. Without its variable, or given no job, it does
    /// nothing.
    #[test]
    fn move_asker() {
        use std::io::BufRead;
        let Ok(host) = std::env::var(ASKER_HOST) else {
            return;
        };
        let process = opened(host.parse().unwrap());
        let mut input = io::BufReader::new(io::stdin());
        let mut line = String::new();
        // Given no job: the terminal kept its host.
        if input.read_line(&mut line).unwrap() == 0 {
            return;
        }
        // SAFETY: the parent test duplicated this job handle exclusively into this process.
        let adopted = unsafe { JobChild::adopt(line.trim().parse().unwrap(), process) };
        println!("{ADOPTED}{}", adopted.is_ok());
        io::stdout().flush().unwrap();
        input.read_line(&mut String::new()).unwrap();
        drop(adopted);
    }

    /// The terminal's side of a move, with a real job and a real process that asked for the
    /// lease: `hand_over` gives that process a handle to the host's job, which it adopts; the
    /// terminal then lets go of the host without ending it, and the host ends once its new
    /// owner lets go. A terminal that is closing gives nothing. Where this test itself runs in
    /// a job that could end the host with it, the terminal keeps the host and says why.
    #[test]
    fn a_host_handed_over_outlives_its_terminal_and_ends_with_its_new_owner() {
        use std::io::BufRead;
        let program = std::env::current_exe().unwrap();
        let host_args =
            ["--exact", "windows_host::tests::move_host", "--ignored"].map(OsString::from);
        let host = JobChild::spawn(&program, &host_args, LaunchMode::NoWindow).unwrap();
        let host_process = opened(host.process_id());
        let mut asker = Command::new(&program)
            .args(["--exact", "windows_host::tests::move_asker", "--nocapture"])
            .env(ASKER_HOST, host.process_id().to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut asker_input = asker.stdin.take().unwrap();
        let owner = |is_closing| {
            Owner::Interface(InterfaceOwner {
                stop: Arc::new(AtomicBool::new(is_closing)),
                owned: Arc::new(Mutex::new(Owned::default())),
                on_lease: Box::new(|_| {}),
            })
        };
        assert_eq!(
            hand_over(&owner(true), &host, asker.id()),
            Err(Refusal::Stopping)
        );
        let consented = hand_over(&owner(false), &host, asker.id());
        let in_job = match lease_move::holder_consents(holder_job()) {
            Ok(in_job) => in_job,
            Err(refusal) => {
                assert_eq!(consented, Err(refusal));
                drop(asker_input);
                assert!(asker.wait().unwrap().success());
                return;
            }
        };
        let given = consented.unwrap();
        assert_eq!(given.in_job, in_job);
        writeln!(asker_input, "{}", given.job).unwrap();
        let mut said = io::BufReader::new(asker.stdout.take().unwrap());
        let adopted = loop {
            let mut line = String::new();
            assert_ne!(
                said.read_line(&mut line).unwrap(),
                0,
                "the asker said nothing"
            );
            if let Some((_, answer)) = line.split_once(ADOPTED) {
                break answer.trim() == "true";
            }
        };
        assert!(adopted, "the asker could not adopt the job it was given");
        drop(host);
        assert!(
            !ends_within(&host_process, Duration::from_millis(500)),
            "the host ended with its terminal"
        );
        drop(asker_input);
        assert!(asker.wait().unwrap().success());
        assert!(
            ends_within(&host_process, Duration::from_secs(5)),
            "the host outlived its last owner"
        );
    }

    const PEER_MODE: &str = "RDX_CODE_PEER_MODE";
    const PEER_PATH: &str = "RDX_CODE_PEER_PATH";
    const PEER_PROOF: &str = "RDX_CODE_PEER_PROOF";
    const ACKNOWLEDGED: &str = "code-peer-acknowledged=";

    fn listening_at(address: std::net::SocketAddr) -> HostSnapshot {
        HostSnapshot {
            listener: "listening".into(),
            address: Some(address.to_string()),
            endpoints: vec![rdx_control::HostEndpoint {
                transport: HostTransport::Lan,
                address,
            }],
            ..HostSnapshot::default()
        }
    }

    /// An invitation is only valid for a private address, so a documentation one cannot be used.
    fn peer_address(last: u8) -> std::net::SocketAddr {
        std::net::SocketAddr::from(([10, 0, 0, last], rdx_control::PUBLIC_PORT))
    }

    /// Not a test of its own: the host that `a_code_is_acknowledged_only_…` runs as a child
    /// process, built from the host's real control end. It answers one code request and says
    /// whether the code was acknowledged. In the "withdraws" mode it stops offering the
    /// address the code is for before it answers. It is not ignored, because that test starts
    /// it by its exact name: in an ordinary run nothing asks for a mode, so it binds nothing
    /// and passes.
    #[test]
    fn code_peer() {
        let Ok(mode) = std::env::var(PEER_MODE) else {
            return;
        };
        let path = std::env::var(PEER_PATH).unwrap();
        let proof = std::env::var(PEER_PROOF).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let lease = rdx_control::connect_bootstrap(&path, &proof, deadline).unwrap();
        let control = rdx_control::WindowsHostControl::start_foreground(
            lease,
            &proof,
            HostSnapshot::default(),
        )
        .unwrap();
        control.publish(listening_at(peer_address(2))).unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while !control.wait_for_stop(Duration::from_millis(20)) {
            assert!(Instant::now() < deadline, "the code peer was not stopped");
            let Some(request) = control.take_invitation_request() else {
                continue;
            };
            if mode == "withdraws" {
                control.publish(listening_at(peer_address(3))).unwrap();
            }
            // An Ed25519 public key as the host encodes it; the key itself is synthetic.
            let mut host_key = vec![
                0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
            ];
            host_key.extend([7; 32]);
            let invitation = invitation::Invitation {
                instance: request.instance.clone(),
                nonce: request.nonce.clone(),
                pairing_instance: [3; 16],
                address: peer_address(2),
                host_key,
                code: *b"ABCD2345",
                expires_after_seconds: 120,
            };
            println!("{ACKNOWLEDGED}{}", request.deliver(invitation).is_ok());
        }
        let stopped = HostSnapshot {
            listener: "stopped".into(),
            ..HostSnapshot::default()
        };
        assert!(control.finish_with_outcome(true, stopped).unwrap());
    }

    fn peer(mode: &str, bootstrap: &Bootstrap) -> std::process::Child {
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "windows_host::tests::code_peer", "--nocapture"])
            .env(PEER_MODE, mode)
            .env(PEER_PATH, &bootstrap.path)
            .env(PEER_PROOF, &bootstrap.nonce)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    /// Whether the peer, now stopped, said that its code was acknowledged.
    fn was_acknowledged(mut peer: std::process::Child) -> bool {
        let mut said = String::new();
        io::Read::read_to_string(&mut peer.stdout.take().unwrap(), &mut said).unwrap();
        assert!(peer.wait().unwrap().success(), "{said}");
        let answer = said
            .lines()
            .find_map(|line| line.split_once(ACKNOWLEDGED))
            .expect("the code peer said nothing");
        answer.1.trim() == "true"
    }

    /// Asks the scripted host for a code and delivers it through `deliver_code`. Returns what
    /// became of it, None for a refusal, and whether the host heard an acknowledgement. With
    /// `is_background` the lease is a background owner's and the code is asked for as another
    /// command, with no nonce.
    fn delivery_to_peer(
        mode: &str,
        is_shown: bool,
        is_background: bool,
    ) -> (Option<CodeDelivery>, bool) {
        let reply = Duration::from_secs(5);
        let bootstrap = Bootstrap::new().unwrap();
        let proof = bootstrap.nonce.clone();
        let peer = peer(mode, &bootstrap);
        let stream = bootstrap
            .accept_child(&peer, Instant::now() + reply)
            .unwrap();
        let mut lease = if is_background {
            WindowsOwnerLease::negotiate_background(stream, &proof).unwrap()
        } else {
            WindowsOwnerLease::negotiate(stream, &proof).unwrap()
        };
        let deadline = Instant::now() + reply;
        while lease.renew(reply).unwrap().listener != "listening" {
            assert!(Instant::now() < deadline, "the code peer never listened");
            thread::sleep(Duration::from_millis(20));
        }
        let instance = lease.instance().clone();
        let owner_nonce = (!is_background).then_some(lease.command_nonce());
        let fetched = fetch_code(&instance, owner_nonce, reply);
        assert!(fetched.is_ok(), "no code: {:?}", fetched.as_ref().err());
        let delivery = deliver_code(&instance, fetched, reply, |_| Ok(is_shown)).ok();
        let stopped = lease.stop(Duration::from_secs(15));
        assert!(matches!(stopped, Ok(StopOutcome::Confirmed(_))));
        (delivery, was_acknowledged(peer))
    }

    /// Binds the host pipe, like rdx-control's own tests. The pipe's name is the same in every
    /// session: beside a running host of this channel the scripted one cannot claim it, and
    /// while this runs a real host cannot start, so it is run only when asked for.
    #[test]
    #[ignore = "binds the machine-wide host pipe; needs a PC with no RDX host of this channel"]
    fn a_code_is_acknowledged_only_once_it_was_shown_at_an_address_the_host_still_offers() {
        assert_eq!(
            delivery_to_peer("offers", false, false),
            (Some(CodeDelivery::NotShown), false)
        );
        // The host stopped offering the address while the code was on its way.
        assert_eq!(delivery_to_peer("withdraws", true, false), (None, false));
        assert_eq!(
            delivery_to_peer("offers", true, false),
            (Some(CodeDelivery::Delivered), true)
        );
        // A background host gives another command, which holds no lease, its code the same way.
        assert_eq!(
            delivery_to_peer("offers", true, true),
            (Some(CodeDelivery::Delivered), true)
        );
    }
}
