//! Starting the GPUI interface (`apps/interface`) from the RDX app, which is the home window
//! now: a launch of the app's home window, a later launch handed to the running app, and every
//! other way a shell would show its own home window start the interface that travels inside
//! the app's own tree (`rdx_control::interface`) instead. The interface takes it from there: a
//! second interface hands over to the one that runs, which raises its home window, and ends.
//! The app then ends where nothing else keeps it, since the shell tells the instance that no
//! window of its own is open; a session window keeps it as before.
//!
//! On Windows and Linux the app starts the interface itself ([`start_watched`]). On macOS the
//! shell opens the bundle [`locate`] gives through LaunchServices (`NSWorkspace`), so that the
//! interface runs as an app of its own: responsible for its own privacy access, with its own
//! Dock icon, and not a child of the app.
//!
//! A launch is watched until the interface's window opens, for at most [`WATCH_FOR`] (issue
//! #722). The handshake runs through the launch record (`rdx_session::lan::launch_record`):
//! the app writes `started` just before it starts the interface ([`Watch::begin`]), and the
//! interface writes `opened` once its first window is open or its launch handed over to one
//! that runs ([`record_opened`]). `started` replaces whatever was there, so an `opened` read
//! after it was written by this launch: no times are compared. An interface that ends before
//! its window opened failed ([`Verdict::Failed`]); one still running when the watch ends is
//! [`Verdict::Unconfirmed`], which is no failure. Where the interface is missing, does not
//! start or failed, the shell offers the alert [`Recovery`] allows, in `rdx_words::app_shell`'s
//! words, with Repair (which asks the bundled `rdx` through the bridge) and Quit; [`NotStarted`]
//! is for its log alone.

use rdx_session::lan::launch_record::{self, State};
pub use rdx_session::lan::launch_record::{Failure, Repair};
use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// How long a launch is watched for the interface's window.
pub const WATCH_FOR: Duration = Duration::from_secs(10);
/// How often a watch looks.
pub const WATCH_EVERY: Duration = Duration::from_millis(200);
/// The launcher's variable that makes a development build start the interface with the
/// fault that panics before any window (`--fault launch-panic`). A release build never reads
/// it.
pub const DEVELOPMENT_FAULT_VARIABLE: &str = "RDX_DEVELOPMENT_INTERFACE_FAULT";
const LAUNCH_PANIC: &str = "launch-panic";
const DEVELOPMENT: &str = "development";
/// The repairs a person is offered after failures: the alert's first Repair, and the alert
/// once more after that repair failed.
const REPAIRS_OFFERED: u8 = 2;
/// The source revision of a development build, empty in release builds and where the source
/// had no Git metadata.
const SOURCE_REVISION: &str = env!("RDX_SOURCE_REVISION");

/// Why the app did not start the interface: for the app's log, never for a window. It names
/// no path, which could hold the account's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotStarted {
    /// This program runs from no app tree this build knows the interface's place in: on
    /// macOS a program outside a `.app` bundle, or a channel with no interface name.
    NoPlace,
    /// Nothing is at the interface's place in the app's tree.
    Missing,
    /// The system did not start the program there.
    Failed(io::ErrorKind),
}

impl NotStarted {
    /// The launch record's kind of this failure.
    pub fn failure(&self) -> Failure {
        match self {
            Self::NoPlace | Self::Missing => Failure::Missing,
            Self::Failed(_) => Failure::NotStarted,
        }
    }
}

impl fmt::Display for NotStarted {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoPlace => out.write_str("this app runs from no tree that holds the interface"),
            Self::Missing => out.write_str("the app's tree holds no interface"),
            Self::Failed(kind) => write!(out, "the interface could not be started ({kind:?})"),
        }
    }
}

impl std::error::Error for NotStarted {}

/// The interface's place beside the running app, where something is there to start: on
/// macOS the interface's bundle (a folder), on Windows and Linux its program (a file). The
/// place is the one found at this process's first look ([`place_beside_running_app`]); what
/// is there is looked at anew each time, so that an interface a repair put in place is found.
pub fn locate() -> Result<PathBuf, NotStarted> {
    let place = place_beside_running_app()
        .ok_or(NotStarted::NoPlace)?
        .to_owned();
    let is_there = if cfg!(target_os = "macos") {
        place.is_dir()
    } else {
        place.is_file()
    };
    if is_there {
        Ok(place)
    } else {
        Err(NotStarted::Missing)
    }
}

/// The interface's place beside the running app, as a path, kept for the process once a look
/// found it: at the first launch, before any repair can run. A repair puts a fresh tree at the
/// app's path and moves the running app's own tree aside (or deletes it), and on Linux the
/// program's own path (`/proc/self/exe`) follows the moved file, so a later look would name
/// the old tree's interface, or none once it is gone. The path is kept, not whether anything
/// was there. A look that found no place is not kept: the next one looks again.
fn place_beside_running_app() -> Option<&'static Path> {
    static PLACE: OnceLock<PathBuf> = OnceLock::new();
    if let Some(place) = PLACE.get() {
        return Some(place);
    }
    let found = rdx_control::interface::beside_running_app()?;
    Some(PLACE.get_or_init(|| found))
}

/// How a watched launch ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// The interface's window opened, or its launch handed over to one that runs.
    Opened,
    /// The interface showed no window: missing, not started, or ended before its window.
    Failed(Failure),
    /// The watch ended with the interface running and no window confirmed: not a failure.
    Unconfirmed,
}

/// One launch's watch, from just before the interface is started.
#[derive(Debug, Clone)]
pub struct Watch {
    deadline: Instant,
    /// The channel directory this launch's `started` was written to; None where it could not
    /// be written, so that an `opened` there could be another launch's.
    records: Option<PathBuf>,
    /// The outcome of the repair the launcher ran just before this launch, if it ran one.
    repair: Option<Repair>,
}

impl Watch {
    /// Writes `started` (with the outcome of the repair just run, if one was) and begins the
    /// watch. Called just before the interface is started, never after: an interface that
    /// writes `opened` at once must find `started` already there to replace.
    pub fn begin(repair: Option<Repair>) -> Self {
        Self::begin_in(launch_record::directory(), repair, Instant::now())
    }

    fn begin_in(directory: io::Result<PathBuf>, repair: Option<Repair>, began: Instant) -> Self {
        let records = directory.ok().filter(|directory| {
            launch_record::write_in(directory, State::Started, &build_line(), repair).is_ok()
        });
        Self {
            deadline: began + WATCH_FOR,
            records,
            repair,
        }
    }

    /// One look at `now`: the record is read, then `has_ended` is asked whether the
    /// interface's process has ended. None while the watch goes on. Where the record cannot be
    /// believed (no `started` of this launch's was written), the watch gives up at once as
    /// [`Verdict::Unconfirmed`]: a handover that ends at once would otherwise be a failure.
    pub fn look(&self, now: Instant, has_ended: impl FnOnce() -> bool) -> Option<Verdict> {
        let Some(records) = &self.records else {
            return Some(Verdict::Unconfirmed);
        };
        let is_opened = || {
            matches!(
                launch_record::read_in(records),
                Ok(Some(record)) if record.state == State::Opened
            )
        };
        judge(now, self.deadline, is_opened, has_ended)
    }

    /// Writes the `failed` record of a [`Verdict::Failed`]; any other verdict leaves the
    /// record as the interface left it.
    pub fn conclude(&self, verdict: Verdict) -> io::Result<()> {
        let Verdict::Failed(failure) = verdict else {
            return Ok(());
        };
        match &self.records {
            Some(records) => {
                launch_record::write_in(records, State::Failed(failure), &build_line(), self.repair)
            }
            None => launch_record::write(State::Failed(failure), &build_line(), self.repair),
        }
    }

    /// Writes the `failed` record of a start that did not happen, and gives its verdict. The
    /// record is the doctor's: the verdict is the same whether or not it could be saved.
    pub fn not_started(&self, reason: &NotStarted) -> Verdict {
        let verdict = Verdict::Failed(reason.failure());
        let _ = self.conclude(verdict);
        verdict
    }
}

/// The watch's rule, given the time, its deadline, a read of whether the record says
/// `opened`, and whether the interface's process has ended. `opened` wins. An ended process
/// is a failure only once the record, read again after the end was seen, still does not say
/// `opened`: the interface may have written it and then ended, as a launch that hands over
/// does. Past the deadline, a running interface is unconfirmed.
fn judge(
    now: Instant,
    deadline: Instant,
    mut is_opened: impl FnMut() -> bool,
    has_ended: impl FnOnce() -> bool,
) -> Option<Verdict> {
    if is_opened() {
        return Some(Verdict::Opened);
    }
    if has_ended() {
        return Some(if is_opened() {
            Verdict::Opened
        } else {
            Verdict::Failed(Failure::Ended)
        });
    }
    (now >= deadline).then_some(Verdict::Unconfirmed)
}

/// Writes `opened` for the interface, with its own `build` line: its first window is open, or
/// its launch handed over to an interface that already runs.
pub fn record_opened(build: &str) -> io::Result<()> {
    launch_record::write(State::Opened, build, None)
}

/// Writes that the repair run after a launch failed with `failure` did not go through.
pub fn record_repair_failed(failure: Failure) -> io::Result<()> {
    launch_record::write(State::Failed(failure), &build_line(), Some(Repair::Failed))
}

/// This app's build line for the records it writes, in `rdx --version`'s form.
fn build_line() -> String {
    if SOURCE_REVISION.is_empty() {
        format!("rdx-app {}", env!("CARGO_PKG_VERSION"))
    } else {
        format!(
            "rdx-app {} (development {SOURCE_REVISION})",
            env!("CARGO_PKG_VERSION")
        )
    }
}

/// What a shell offers after a launch failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Offer {
    /// The alert, with Repair and Quit.
    Alert,
    /// Nothing more: the shell logs one line and lets the app end.
    GiveUp,
}

/// The recovery rule every shell follows (Design's ruling on issue #722): after a failure the
/// alert is offered; after a repair that failed (it did not go through, or the interface it
/// started again failed) the same alert once more; after a second, nothing. Repair is only
/// ever offered, never run by itself, and Quit is always offered with the alert.
#[derive(Debug, Clone, Default)]
pub struct Recovery {
    repairs: u8,
}

impl Recovery {
    pub fn new() -> Self {
        Self::default()
    }

    /// What to offer now that a launch, or the repair after one, failed.
    pub fn on_failure(&self) -> Offer {
        if self.repairs < REPAIRS_OFFERED {
            Offer::Alert
        } else {
            Offer::GiveUp
        }
    }

    /// The person pressed Repair.
    pub fn on_repair(&mut self) {
        self.repairs = self.repairs.saturating_add(1);
    }
}

/// The arguments a launch gives the interface: the development fault `--fault launch-panic`
/// only in a development build whose launcher has [`DEVELOPMENT_FAULT_VARIABLE`] set to
/// `launch-panic`, and none otherwise. A release build does not read the variable.
pub fn development_fault() -> Vec<String> {
    fault_arguments(rdx_control::CHANNEL, || {
        std::env::var_os(DEVELOPMENT_FAULT_VARIABLE)
    })
}

fn fault_arguments(channel: &str, read: impl FnOnce() -> Option<OsString>) -> Vec<String> {
    if channel != DEVELOPMENT {
        return Vec::new();
    }
    match read() {
        Some(value) if value == LAUNCH_PANIC => vec!["--fault".to_owned(), LAUNCH_PANIC.to_owned()],
        _ => Vec::new(),
    }
}

/// Starts the interface beside the running app as a launch of its home window, and watches it
/// ([`Watch`]) on a thread of its own, which calls `on_verdict` once with how the launch ended
/// and then ends; the shell takes the verdict to its UI thread. `repair` is the outcome of the
/// repair run just before this launch, if one was. Returns once the system has started the
/// interface, which outlives the app: quick enough for a UI thread. Where there is nothing to
/// start or it did not start, the `failed` record is written and the reason returned, and
/// `on_verdict` is not called. Where no thread can be made for the watch, `on_verdict` is
/// called before this returns, with [`Verdict::Unconfirmed`].
#[cfg(any(target_os = "windows", target_os = "linux"))]
pub fn start_watched(
    repair: Option<Repair>,
    on_verdict: impl FnOnce(Verdict) + Send + 'static,
) -> Result<(), NotStarted> {
    let watch = Watch::begin(repair);
    let program = locate().inspect_err(|reason| {
        watch.not_started(reason);
    })?;
    watch_start(watch, &program, &development_fault(), on_verdict)
}

/// Starts `program` with `arguments` for `watch`, and watches it on a thread of its own.
#[cfg(any(target_os = "windows", target_os = "linux"))]
fn watch_start(
    watch: Watch,
    program: &Path,
    arguments: &[String],
    on_verdict: impl FnOnce(Verdict) + Send + 'static,
) -> Result<(), NotStarted> {
    let mut started = spawn(program, arguments).map_err(|error| {
        let reason = NotStarted::Failed(error.kind());
        watch.not_started(&reason);
        reason
    })?;
    // The callback is handed over only once the thread exists, so that a thread that cannot be
    // made leaves it here to be called.
    let (hand, handed) = std::sync::mpsc::channel::<Box<dyn FnOnce(Verdict) + Send>>();
    let watcher = std::thread::Builder::new()
        .name("rdx-interface-watch".into())
        .spawn(move || {
            let verdict = until_verdict(&watch, || started.has_ended());
            // The record is the doctor's; the verdict reaches the shell whether or not it
            // could be saved, and the shell logs the verdict.
            let _ = watch.conclude(verdict);
            if let Ok(on_verdict) = handed.recv() {
                on_verdict(verdict);
            }
            started.finish();
        });
    match watcher {
        // The thread waits in `recv` until this is sent, so the send cannot fail.
        Ok(_) => {
            let _ = hand.send(Box::new(on_verdict));
        }
        Err(_) => on_verdict(Verdict::Unconfirmed),
    }
    Ok(())
}

/// Looks every [`WATCH_EVERY`] until the watch gives its verdict.
#[cfg(any(target_os = "windows", target_os = "linux"))]
fn until_verdict(watch: &Watch, mut has_ended: impl FnMut() -> bool) -> Verdict {
    loop {
        if let Some(verdict) = watch.look(Instant::now(), &mut has_ended) {
            return verdict;
        }
        std::thread::sleep(WATCH_EVERY);
    }
}

/// The interface's process, held by its watch.
#[cfg(target_os = "linux")]
struct Started(std::process::Child);

#[cfg(target_os = "linux")]
impl Started {
    /// Whether it has ended. A process whose state cannot be asked counts as running: the
    /// watch then ends unconfirmed, never in a failure it did not see.
    fn has_ended(&mut self) -> bool {
        matches!(self.0.try_wait(), Ok(Some(_)))
    }

    /// Waits for it to end, after the verdict, so that no zombie is left while the app lives.
    fn finish(mut self) {
        let _ = self.0.wait();
    }
}

/// Starts `program` with `arguments` and standard input, output and error on the null device,
/// so that it holds none of the app's standard handles (a launcher that reads the app's output
/// is not kept waiting by it), and in a process group of its own, so that a terminal's Ctrl-C
/// to the app's group does not end it with the app. Std opens its own descriptors
/// close-on-exec; one that a C library opened without it would still be inherited.
#[cfg(target_os = "linux")]
fn spawn(program: &Path, arguments: &[String]) -> io::Result<Started> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    Command::new(program)
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map(Started)
}

/// The interface's process handle, held by its watch and closed once, as it drops.
#[cfg(target_os = "windows")]
struct Started(std::os::windows::io::OwnedHandle);

#[cfg(target_os = "windows")]
impl Started {
    /// Whether it has ended. A wait that fails counts as running: the watch then ends
    /// unconfirmed, never in a failure it did not see.
    fn has_ended(&mut self) -> bool {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        // SAFETY: a handle this process owns, open for as long as `self`; a wait of no time.
        unsafe { WaitForSingleObject(self.0.as_raw_handle(), 0) == WAIT_OBJECT_0 }
    }

    /// Closes the handle; the process runs on.
    fn finish(self) {}
}

/// Starts `program` with `arguments` without a console window, inheriting no handle and with
/// no standard handle, so that it holds none of the app's: not the pipes of a launcher that
/// reads the app's output, not the app's console. It leaves the jobs around the app where they
/// let it, so that it lives on after them; the app holds no job of its own, and where a job
/// refuses, the interface stays in it as the app itself does.
#[cfg(target_os = "windows")]
fn spawn(program: &Path, arguments: &[String]) -> io::Result<Started> {
    use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;
    use windows_sys::Win32::System::Threading::{CREATE_BREAKAWAY_FROM_JOB, CREATE_NO_WINDOW};
    match create(
        program,
        arguments,
        CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB,
    ) {
        Err(error) if error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => {
            create(program, arguments, CREATE_NO_WINDOW)
        }
        started => started,
    }
}

/// `CreateProcessW` for `program` with `flags`, and on its command line its own name, quoted,
/// and `arguments`. The new process is allowed to take the foreground, handing it the right
/// the app holds. A failure is the system's own error, so that a refused breakaway can be told
/// apart. The process handle is kept for the watch; the thread's is closed at once.
#[cfg(target_os = "windows")]
fn create(program: &Path, arguments: &[String], flags: u32) -> io::Result<Started> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{CreateProcessW, PROCESS_INFORMATION};
    use windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;
    let path: Vec<u16> = program.as_os_str().encode_wide().collect();
    let application: Vec<u16> = path.iter().copied().chain([0]).collect();
    let mut line = command_line(&path, arguments)?;
    let startup = no_standard_handles();
    let mut info = PROCESS_INFORMATION::default();
    // SAFETY: terminated strings and structs that live for the call; the command line is a
    // buffer of this function's own, which the call may write to; no handle is inherited.
    let is_started = unsafe {
        CreateProcessW(
            application.as_ptr(),
            line.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            flags,
            std::ptr::null(),
            std::ptr::null(),
            &startup,
            &mut info,
        )
    };
    if is_started == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the handles the call gave this process: the thread's is closed here, the
    // process's is owned from here on and closed once, as it drops. `AllowSetForegroundWindow`
    // takes the id of the process just made, never ASFW_ANY: the app may itself only have been
    // allowed the foreground (a second launch allows it), and the interface can neither come
    // to the front nor pass the right on to a running interface unless the app hands it over.
    // A refusal is not an error: the window then comes up behind, as any other.
    unsafe {
        AllowSetForegroundWindow(info.dwProcessId);
        CloseHandle(info.hThread);
        Ok(Started(OwnedHandle::from_raw_handle(info.hProcess)))
    }
}

/// A start whose standard handles are named, and all null: the interface gets none of the
/// app's, whatever the app was given.
#[cfg(target_os = "windows")]
fn no_standard_handles() -> windows_sys::Win32::System::Threading::STARTUPINFOW {
    use windows_sys::Win32::System::Threading::{STARTF_USESTDHANDLES, STARTUPINFOW};
    STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        dwFlags: STARTF_USESTDHANDLES,
        ..Default::default()
    }
}

/// `"<path>" <argument> …`, terminated, for a command line. A path the line cannot quote whole
/// is refused (no Windows file name holds a quote or a nul), and so is an argument that is not
/// one plain word: the app passes only its own fixed words, which need no quoting.
#[cfg(target_os = "windows")]
fn command_line(path: &[u16], arguments: &[String]) -> io::Result<Vec<u16>> {
    let quote = u16::from(b'"');
    let refused = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "the interface's command line cannot be made",
        )
    };
    if path.is_empty() || path.contains(&quote) || path.contains(&0) {
        return Err(refused());
    }
    let is_plain = |argument: &String| {
        !argument.is_empty()
            && argument
                .chars()
                .all(|character| character.is_ascii_graphic() && character != '"')
    };
    if !arguments.iter().all(is_plain) {
        return Err(refused());
    }
    let mut line: Vec<u16> = [quote]
        .into_iter()
        .chain(path.iter().copied())
        .chain([quote])
        .collect();
    for argument in arguments {
        line.push(u16::from(b' '));
        line.extend(argument.encode_utf16());
    }
    line.push(0);
    Ok(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The watch's rule: `opened` wins at any time; an ended process fails only if the record,
    /// read again after the end was seen, still does not say `opened`; past the deadline a
    /// running interface is unconfirmed, and before it the watch goes on.
    #[test]
    fn the_watch_settles_on_a_window_an_end_or_its_deadline() {
        let began = Instant::now();
        let deadline = began + WATCH_FOR;
        let before = began + Duration::from_secs(1);
        let after = deadline + Duration::from_millis(1);
        let reads = |answers: &'static [bool]| {
            let mut answers = answers.iter();
            move || *answers.next().expect("no further read")
        };
        let cases: [(Instant, &'static [bool], bool, Option<Verdict>); 7] = [
            (before, &[true], false, Some(Verdict::Opened)),
            (after, &[true], true, Some(Verdict::Opened)),
            (before, &[false], false, None),
            (deadline, &[false], false, Some(Verdict::Unconfirmed)),
            (
                before,
                &[false, false],
                true,
                Some(Verdict::Failed(Failure::Ended)),
            ),
            (
                after,
                &[false, false],
                true,
                Some(Verdict::Failed(Failure::Ended)),
            ),
            // Written between the first read and the end, as a handover does.
            (before, &[false, true], true, Some(Verdict::Opened)),
        ];
        for (now, answers, has_ended, verdict) in cases {
            assert_eq!(
                judge(now, deadline, reads(answers), || has_ended),
                verdict,
                "{answers:?} ended {has_ended}"
            );
        }
    }

    /// The end is asked only after the record was read: an interface that writes `opened` and
    /// ends between the two is found opened by the read after the end.
    #[test]
    fn the_end_is_asked_after_the_first_read() {
        use std::cell::Cell;
        let began = Instant::now();
        let is_written = Cell::new(false);
        let verdict = judge(
            began,
            began + WATCH_FOR,
            || is_written.get(),
            || {
                is_written.set(true);
                true
            },
        );
        assert_eq!(verdict, Some(Verdict::Opened));
    }

    /// The alert is offered after a failure and once more after a repair that failed; after a
    /// second repair that failed, nothing is offered again.
    #[test]
    fn a_failed_repair_brings_the_alert_back_once() {
        let mut recovery = Recovery::new();
        assert_eq!(recovery.on_failure(), Offer::Alert);
        recovery.on_repair();
        assert_eq!(recovery.on_failure(), Offer::Alert);
        recovery.on_repair();
        assert_eq!(recovery.on_failure(), Offer::GiveUp);
        recovery.on_repair();
        assert_eq!(recovery.on_failure(), Offer::GiveUp);
    }

    /// Only a development build gives the interface the fault, and only for the variable's one
    /// value; a release build does not read the variable at all.
    #[test]
    fn only_a_development_build_passes_the_launch_fault() {
        let fault = ["--fault".to_owned(), "launch-panic".to_owned()];
        assert_eq!(
            fault_arguments("development", || Some("launch-panic".into())),
            fault
        );
        for value in [
            None,
            Some(""),
            Some("launch-panic "),
            Some("Launch-Panic"),
            Some("list-failed"),
        ] {
            assert_eq!(
                fault_arguments("development", || value.map(OsString::from)),
                Vec::<String>::new(),
                "{value:?}"
            );
        }
        let never_read = || -> Option<OsString> { panic!("a release build read the variable") };
        assert_eq!(fault_arguments("release", never_read), Vec::<String>::new());
    }

    #[cfg(unix)]
    mod records {
        use super::super::*;
        use crate::test_support::Root;

        fn record(root: &Root) -> launch_record::LaunchRecord {
            launch_record::read_in(&root.0)
                .unwrap()
                .expect("a launch record")
        }

        /// A launch believes only an `opened` written after its own `started`: one left by an
        /// earlier launch is replaced before the interface starts.
        #[test]
        fn a_launch_believes_only_an_opened_written_after_its_started() {
            let root = Root::new("launch-record");
            launch_record::write_in(&root.0, State::Opened, "rdx-interface 0.0.0", None).unwrap();
            let began = Instant::now();
            let watch = Watch::begin_in(Ok(root.0.clone()), Some(Repair::Done), began);
            let started = record(&root);
            assert_eq!(
                (started.state, started.repair),
                (State::Started, Some(Repair::Done))
            );
            assert_eq!(watch.look(began, || false), None);
            launch_record::write_in(&root.0, State::Opened, "rdx-interface 0.0.0", None).unwrap();
            assert_eq!(watch.look(began, || false), Some(Verdict::Opened));
        }

        /// A failure leaves its kind in the record, with the repair the launch came after; an
        /// opened or unconfirmed launch leaves the record as the interface left it.
        #[test]
        fn a_failure_is_recorded_with_its_kind_and_the_repair_before_it() {
            let root = Root::new("launch-record");
            let began = Instant::now();
            let watch = Watch::begin_in(Ok(root.0.clone()), Some(Repair::Done), began);
            watch.conclude(Verdict::Unconfirmed).unwrap();
            assert_eq!(record(&root).state, State::Started);
            watch.conclude(Verdict::Failed(Failure::Ended)).unwrap();
            let failed = record(&root);
            assert_eq!(
                (failed.state, failed.repair),
                (State::Failed(Failure::Ended), Some(Repair::Done))
            );
            assert_eq!(
                watch.not_started(&NotStarted::Missing),
                Verdict::Failed(Failure::Missing)
            );
            assert_eq!(record(&root).state, State::Failed(Failure::Missing));
            let watch = Watch::begin_in(Ok(root.0.clone()), None, began);
            assert_eq!(
                watch.not_started(&NotStarted::Failed(io::ErrorKind::PermissionDenied)),
                Verdict::Failed(Failure::NotStarted)
            );
            let failed = record(&root);
            assert_eq!(
                (failed.state, failed.repair),
                (State::Failed(Failure::NotStarted), None)
            );
        }

        /// A launch whose `started` could not be written cannot tell its own `opened` from an
        /// earlier one, nor a handover's end from a crash: its watch ends unconfirmed at once.
        #[test]
        fn a_launch_with_no_record_of_its_own_ends_unconfirmed() {
            let began = Instant::now();
            let unwritable = Err(io::Error::from(io::ErrorKind::PermissionDenied));
            let watch = Watch::begin_in(unwritable, None, began);
            assert_eq!(watch.look(began, || true), Some(Verdict::Unconfirmed));
        }
    }

    #[cfg(target_os = "linux")]
    mod linux {
        use super::super::*;
        use crate::test_support::Root;
        use std::path::Path;

        /// Far longer than a shell script takes to start and end on a loaded machine: the test
        /// waits for what the script did, and only gives up after this.
        const BOUND: Duration = Duration::from_secs(60);
        const LOOK: Duration = Duration::from_millis(20);

        /// A program that writes, into `records`, its arguments' count, where its standard
        /// handles lead, its process group and its process id; then, where `opened` is given,
        /// the launch record that says so, as the interface does; and then ends.
        fn reporting_program(folder: &Path, records: &Path, is_opened: bool) -> PathBuf {
            use std::os::unix::fs::PermissionsExt;
            let program = folder.join("rdx-interface");
            let opened = if is_opened {
                r#"printf '%s' '{"schema_version":1,"state":"opened","at":1,"build":"rdx-interface 0.0.0"}' > "$records/.opened" && mv "$records/.opened" "$records/interface-launch.json""#
            } else {
                ":"
            };
            let script = format!(
                r#"#!/bin/sh
umask 077
records='{records}'
handles=$(readlink /proc/$$/fd/0 /proc/$$/fd/1 /proc/$$/fd/2)
{{
  echo "$#"
  echo "$handles"
  cut -d' ' -f5 /proc/$$/stat
  echo $$
}} > "$records/report.part" && mv "$records/report.part" "$records/report"
{opened}
"#,
                records = records.display()
            );
            std::fs::write(&program, script).unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
            program
        }

        fn wait_for(mut is_done: impl FnMut() -> bool) -> bool {
            let until = Instant::now() + BOUND;
            while Instant::now() < until {
                if is_done() {
                    return true;
                }
                std::thread::sleep(LOOK);
            }
            is_done()
        }

        /// The process `pid` is gone: it ended and was waited for. One nobody waits for stays
        /// a zombie, which `/proc` still lists.
        fn is_reaped(pid: &str) -> bool {
            !Path::new("/proc").join(pid).exists()
        }

        /// Starts the reporting program as a watched launch and gives its verdict and report.
        fn watched(is_opened: bool) -> (Verdict, Vec<String>, launch_record::LaunchRecord) {
            let folder = Root::new("interface-program");
            let records = Root::new("interface-records");
            let program = reporting_program(&folder.0, &records.0, is_opened);
            let watch = Watch::begin_in(Ok(records.0.clone()), None, Instant::now());
            let (told, heard) = std::sync::mpsc::channel();
            watch_start(watch, &program, &[], move |verdict| {
                let _ = told.send(verdict);
            })
            .unwrap();
            let verdict = heard.recv_timeout(BOUND).expect("no verdict");
            let report = std::fs::read_to_string(records.0.join("report")).unwrap();
            let record = launch_record::read_in(&records.0)
                .unwrap()
                .expect("a record");
            (verdict, report.lines().map(str::to_owned).collect(), record)
        }

        /// The interface is started as a home launch (no arguments) holding nothing of the
        /// app's standard handles, so that a launcher reading the app's output is not kept
        /// waiting by it, in a group of its own; one that ends without a window fails, its
        /// failure is recorded, and it is waited for, so that no zombie stays while the app
        /// lives.
        #[test]
        fn an_interface_that_ends_without_a_window_fails_and_leaves_no_zombie() {
            let (verdict, lines, record) = watched(false);
            assert_eq!(verdict, Verdict::Failed(Failure::Ended));
            assert_eq!(record.state, State::Failed(Failure::Ended));
            let [count, input, output, error, group, pid] = &lines[..] else {
                panic!("unexpected report: {lines:?}");
            };
            assert_eq!(count, "0");
            for handle in [input, output, error] {
                assert_eq!(handle, "/dev/null");
            }
            assert_eq!(group, pid, "the program runs in a group of its own");
            assert!(wait_for(|| is_reaped(pid)), "the program was left a zombie");
        }

        /// One that wrote `opened` and ended, as a launch that hands over does, opened, and its
        /// record is left as it wrote it.
        #[test]
        fn an_interface_that_opened_and_ended_opened() {
            let (verdict, lines, record) = watched(true);
            assert_eq!(verdict, Verdict::Opened);
            assert_eq!(record.state, State::Opened);
            let pid = lines.last().expect("a process id");
            assert!(wait_for(|| is_reaped(pid)), "the program was left a zombie");
        }

        /// What marks the launcher [`a_launcher_finds_the_fresh_tree_after_a_repair_moved_its_own`]
        /// starts, and names the folder it reports into.
        const MOVED_TREE: &str = "RDX_APP_TEST_MOVED_TREE";

        /// A launcher whose tree a repair moved aside while it ran, and replaced with a fresh one
        /// at the same path (as the CLI's swap does, the old tree kept or deleted after), starts
        /// the interface at that path, not in the tree it was started from: on Linux the
        /// program's own path follows its moved file (`/proc/self/exe`). The launcher is this
        /// test program, linked into a tree beside a stand-in interface.
        #[test]
        fn a_launcher_finds_the_fresh_tree_after_a_repair_moved_its_own() {
            let root = Root::new("moved-tree");
            let tree = root.0.join("RDX");
            let reports = root.0.join("reports");
            std::fs::create_dir(&reports).unwrap();
            let interface = |tree: &Path| {
                std::fs::create_dir(tree).unwrap();
                reporting_program(tree, &reports, false);
            };
            interface(&tree);
            let launcher = tree.join("rdx-app-linux");
            let this = std::env::current_exe().unwrap();
            if std::fs::hard_link(&this, &launcher).is_err() {
                std::fs::copy(&this, &launcher).unwrap();
            }
            let name = module_path!()
                .split_once("::")
                .map_or("", |(_, rest)| rest)
                .to_owned()
                + "::the_launcher_that_finds_its_interface_twice";
            let running = std::process::Command::new(&launcher)
                .args([name.as_str(), "--exact", "--ignored", "--test-threads=1"])
                .env(MOVED_TREE, &reports)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let first = reports.join("first");
            assert!(wait_for(|| first.exists()), "the launcher did not look");
            std::fs::rename(&tree, root.0.join("previous")).unwrap();
            interface(&tree);
            std::fs::write(reports.join("moved"), b"").unwrap();
            let output = running.wait_with_output().unwrap();
            let said = |name| std::fs::read_to_string(reports.join(name)).unwrap_or_default();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let expected = tree.join("rdx-interface").display().to_string();
            assert_eq!(
                (said("first"), said("second")),
                (expected.clone(), expected)
            );
        }

        /// The launcher [`a_launcher_finds_the_fresh_tree_after_a_repair_moved_its_own`]
        /// starts: it finds its interface, waits until the tree was moved, and finds it again,
        /// reporting each. It does nothing in any other run.
        #[test]
        #[ignore = "the launcher a test starts from a tree of its own"]
        fn the_launcher_that_finds_its_interface_twice() {
            let Some(reports) = std::env::var_os(MOVED_TREE).map(PathBuf::from) else {
                return;
            };
            let found = || match locate() {
                Ok(place) => place.display().to_string(),
                Err(reason) => format!("{reason:?}"),
            };
            std::fs::write(reports.join("first"), found()).unwrap();
            assert!(
                wait_for(|| reports.join("moved").exists()),
                "the tree was not moved"
            );
            std::fs::write(reports.join("second"), found()).unwrap();
        }
    }
}
