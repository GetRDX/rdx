//! `rdx list` in a terminal: every known row at once, each updated in place as its check
//! answers, and the finished table when the checks end or the person stops them with Esc, q
//! or Ctrl+C. Output that is not a terminal, and `--json`, get only the finished list, as
//! before.
use crate::device_table::{self, Row};
use crate::discovery::{self, DeviceListReport, Inventory};
use crate::list_text::Entry;
use crate::tracked_devices::Tracked;
use ratatui::crossterm::{
    cursor::{Hide, MoveToColumn, MoveToPreviousLine, Show},
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    queue,
    terminal::{self, Clear, ClearType},
};
use rdx_devices::device_names::DeviceNames;
use std::{
    io::{self, IsTerminal, Write},
    net::IpAddr,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};

/// What a row says while its check is under way.
const CHECKING: &str = "Checking...";
/// The note under a row whose check had not ended when the list did.
const NOT_CHECKED: &str = "Not checked: the list ended before this check did.";
/// The warning of a list stopped before its saved LAN computers were checked.
const LAN_NOT_CHECKED: &str = "Saved LAN pairings were not checked: the list was stopped first.";
/// How often the line under the rows is drawn again while nothing answers.
const TICK: Duration = Duration::from_millis(500);
/// How long the keys are waited for between looks at whether the list is done.
const KEY_WAIT: Duration = Duration::from_millis(100);

/// Whether this run can show its list live: only to a person at a terminal, who can also
/// press a key to stop it.
pub fn is_wanted() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

/// The list, shown live. A terminal that cannot be put in raw mode gets the finished list only.
pub fn run(
    output: &mut impl Write,
    tracked: &Tracked,
    notice: Option<&'static str>,
    host_warning: impl FnOnce() -> Option<String> + Send,
) -> Result<(), String> {
    let inventory = discovery::InstalledInventory;
    let history = discovery::read_history(&inventory.state_directory()?)?;
    let own = inventory.own_addresses();
    let tailscale = inventory.local_tailscale().map(discovery::read_once);
    let probe = discovery::status_check(&tailscale);
    let seen = inventory.seen_directory();
    let mut pass = discovery::pass(tracked, &[], tailscale, &own, seen.as_deref(), history);
    let lan = Lan::start(&inventory, own);
    let names = given_names();
    let mut board = Board::new(&pass, &lan, names.clone());
    let Ok(raw) = Raw::on(output) else {
        let report = unwatched(&mut board, pass, probe, lan, notice, host_warning());
        return crate::write_device_table(output, &board.finished(&report), &report.warnings);
    };
    let (events, heard) = mpsc::channel();
    let keys = Keys::listen(events.clone());
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let (checks, lan_result, lookup_warning) = thread::scope(|scope| {
        let ended = ChecksEnded(events.clone());
        let checks = scope.spawn(move || {
            let answered = |index, device: &discovery::Device| {
                let _ = ended
                    .0
                    .send(Heard::Answer(index, Row::named(device, &names)));
            };
            pass.check(probe, answered, stop_when(stopped));
            drop(ended);
            pass
        });
        let lookup_warning = scope.spawn(host_warning);
        lan.send_to(events);
        let lan = watch(output, &mut board, &heard, stop);
        (checks.join(), lan, lookup_warning.join().ok().flatten())
    });
    drop(keys);
    let pass = checks.map_err(|_| "RDX status checks ended unexpectedly.".to_owned())?;
    let report = finish(
        &mut board,
        pass.finish(),
        lan_result,
        notice,
        lookup_warning,
    );
    board.erase(output).map_err(|error| error.to_string())?;
    drop(raw);
    crate::write_device_table(output, &board.finished(&report), &report.warnings)
}

/// The names given to Tailscale machines on this computer; none when they cannot be read,
/// so the list shows each machine's own name.
fn given_names() -> DeviceNames {
    let dir = discovery::names_directory();
    let names = dir.and_then(|dir| rdx_devices::device_names::read(&dir).ok());
    names.unwrap_or_default()
}

/// Ready when a stop is heard, and also when nothing is left that could say one.
async fn stop_when(stopped: tokio::sync::oneshot::Receiver<()>) {
    // A sender dropped without a word is the board gone, which can say no stop any more.
    let _ = stopped.await;
}

/// The list where it cannot be drawn as it checks: the same checks and the same finished
/// list, shown once they have ended.
fn unwatched<F, Fut>(
    board: &mut Board,
    mut pass: discovery::Pass<'_>,
    probe: F,
    lan: Lan,
    notice: Option<&'static str>,
    host_warning: Option<String>,
) -> DeviceListReport
where
    F: Fn(rdx_session::PublicTarget, String) -> Fut,
    Fut: std::future::Future<Output = Result<rdx_session::HostObservation, rdx_session::Error>>
        + Send
        + 'static,
{
    let names = board.names.clone();
    let answered = |index, device: &discovery::Device| {
        board.answer(index, Row::named(device, &names));
    };
    pass.check(probe, answered, std::future::pending());
    finish(board, pass.finish(), lan.wait(), notice, host_warning)
}

/// Draws the board as answers come in, until the checks have ended and the saved LAN
/// computers are checked, or a stop has been heard and the checks have ended. It gives what
/// the LAN check found, when it ended in time.
fn watch(
    output: &mut impl Write,
    board: &mut Board,
    heard: &mpsc::Receiver<Heard>,
    stop: tokio::sync::oneshot::Sender<()>,
) -> Option<DeviceListReport> {
    let started = Instant::now();
    let mut stop = Some(stop);
    let mut lan = None;
    let mut have_checks_ended = false;
    loop {
        let _ = board.draw(output, started.elapsed());
        match heard.recv_timeout(TICK) {
            Ok(Heard::Answer(index, row)) => board.answer(index, row),
            Ok(Heard::Lan(found)) => {
                board.lan_checked(&found);
                lan = Some(found);
            }
            Ok(Heard::ChecksEnded) => have_checks_ended = true,
            Ok(Heard::Stop) => {
                board.is_stopped = true;
                if let Some(stop) = stop.take() {
                    let _ = stop.send(());
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return lan,
        }
        if have_checks_ended && (board.is_stopped || !board.is_lan_waiting()) {
            return lan;
        }
    }
}

/// The report of the checks with what the LAN check found after it, sorted as a list is, as
/// `rdx list` gives it when nobody watches. The rows still waiting are remembered on the board.
fn finish(
    board: &mut Board,
    mut report: DeviceListReport,
    lan: Option<DeviceListReport>,
    notice: Option<&'static str>,
    host_warning: Option<String>,
) -> DeviceListReport {
    board.note_unfinished();
    match lan {
        Some(lan) => {
            board.lan_checked(&lan);
            report.devices.extend(lan.devices);
            report.warnings.extend(lan.warnings);
        }
        None => report.warnings.push(LAN_NOT_CHECKED.into()),
    }
    discovery::sort_devices(&mut report.devices);
    report.warnings.extend(notice.map(str::to_owned));
    report.warnings.extend(host_warning);
    report
}

/// Says that the checks have ended when it is dropped, which is also when they end in a
/// panic, so that the board never waits for checks that are gone.
struct ChecksEnded(mpsc::Sender<Heard>);

impl Drop for ChecksEnded {
    fn drop(&mut self) {
        let _ = self.0.send(Heard::ChecksEnded);
    }
}

enum Heard {
    Answer(usize, Row),
    /// The saved LAN computers' rows and warnings, as a list without them takes them in.
    Lan(DeviceListReport),
    ChecksEnded,
    Stop,
}

/// The check of the saved LAN computers, which runs beside the Tailscale checks on a thread
/// of its own. A list stopped before it ends does not wait for it.
struct Lan {
    waiting: Vec<String>,
    result: mpsc::Receiver<DeviceListReport>,
}

impl Lan {
    fn start(inventory: &impl Inventory, own: Vec<IpAddr>) -> Self {
        let (send, result) = mpsc::channel();
        let mut found = DeviceListReport {
            schema_version: 2,
            devices: Vec::new(),
            warnings: Vec::new(),
        };
        if inventory.is_isolated() {
            found.warnings.push(discovery::LAN_ISOLATED.into());
            let _ = send.send(found);
            let waiting = Vec::new();
            return Self { waiting, result };
        }
        let waiting = discovery::saved_lan::waiting();
        thread::spawn(move || {
            discovery::merge_owner_devices(&mut found, discovery::saved_lan::read(&own));
            let _ = send.send(found);
        });
        Self { waiting, result }
    }

    fn wait(self) -> Option<DeviceListReport> {
        self.result.recv().ok()
    }

    /// Hands what the check finds to `events` when it ends.
    fn send_to(self, events: mpsc::Sender<Heard>) {
        thread::spawn(move || {
            if let Ok(result) = self.result.recv() {
                let _ = events.send(Heard::Lan(result));
            }
        });
    }
}

#[cfg(unix)]
fn wake_pipe() -> Option<(std::os::fd::OwnedFd, std::os::fd::OwnedFd)> {
    use std::os::fd::FromRawFd;
    let mut fds = [0; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return None;
    }
    let read = unsafe { std::os::fd::OwnedFd::from_raw_fd(fds[0]) };
    let write = unsafe { std::os::fd::OwnedFd::from_raw_fd(fds[1]) };
    Some((read, write))
}

#[cfg(unix)]
fn poll_until_input_or_wake(
    input_fd: libc::c_int,
    wake_fd: libc::c_int,
) -> io::Result<Option<i16>> {
    loop {
        let mut fds = [
            libc::pollfd {
                fd: input_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if fds[1].revents != 0 {
            return Ok(None);
        }
        return Ok(Some(fds[0].revents));
    }
}

#[cfg(unix)]
fn listen_unix(
    events: mpsc::Sender<Heard>,
    ended: Arc<AtomicBool>,
    wake_read: std::os::fd::OwnedFd,
) {
    use std::os::fd::AsRawFd;
    let stdin_fd = io::stdin().as_raw_fd();
    let wake_fd = wake_read.as_raw_fd();
    while !ended.load(Ordering::SeqCst) {
        if matches!(event::poll(Duration::ZERO), Ok(true)) {
            if is_stop(event::read()) {
                let _ = events.send(Heard::Stop);
                return;
            }
            continue;
        }
        let Ok(Some(revents)) = poll_until_input_or_wake(stdin_fd, wake_fd) else {
            return;
        };
        if ended.load(Ordering::SeqCst) || revents & (libc::POLLERR | libc::POLLNVAL) != 0 {
            return;
        }
        if revents & (libc::POLLIN | libc::POLLHUP) != 0 {
            match event::poll(Duration::from_millis(10)) {
                Ok(true) if is_stop(event::read()) => {
                    let _ = events.send(Heard::Stop);
                    return;
                }
                Ok(_) if revents & libc::POLLHUP != 0 => return,
                Ok(_) => {}
                Err(_) => return,
            }
        }
    }
}

fn listen_poll(events: mpsc::Sender<Heard>, ended: Arc<AtomicBool>) {
    while !ended.load(Ordering::SeqCst) {
        match event::poll(KEY_WAIT) {
            Ok(true) if is_stop(event::read()) => {
                let _ = events.send(Heard::Stop);
                return;
            }
            Ok(_) => {}
            Err(_) => return,
        }
    }
}

/// The keys that stop a list, heard on a thread of their own until this is dropped, also in
/// a panic, which is before the terminal leaves raw mode.
struct Keys {
    has_ended: Arc<AtomicBool>,
    #[cfg(unix)]
    wake_write: Option<std::os::fd::OwnedFd>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Keys {
    fn listen(events: mpsc::Sender<Heard>) -> Self {
        let has_ended = Arc::new(AtomicBool::new(false));
        let ended = has_ended.clone();
        #[cfg(unix)]
        {
            if io::stdin().is_terminal() {
                if let Some((wake_read, wake_write)) = wake_pipe() {
                    let thread = thread::spawn(move || listen_unix(events, ended, wake_read));
                    return Self {
                        has_ended,
                        wake_write: Some(wake_write),
                        thread: Some(thread),
                    };
                }
            }
            let thread = thread::spawn(move || listen_poll(events, ended));
            Self {
                has_ended,
                wake_write: None,
                thread: Some(thread),
            }
        }
        #[cfg(not(unix))]
        {
            let thread = thread::spawn(move || listen_poll(events, ended));
            Self {
                has_ended,
                thread: Some(thread),
            }
        }
    }
}

impl Drop for Keys {
    fn drop(&mut self) {
        self.has_ended.store(true, Ordering::SeqCst);
        #[cfg(unix)]
        if let Some(wake) = self.wake_write.take() {
            use std::os::fd::AsRawFd;
            let byte = [1_u8];
            let _ = unsafe { libc::write(wake.as_raw_fd(), byte.as_ptr().cast(), 1) };
            drop(wake);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Esc, q or Ctrl+C, as pressed: Windows also reports each key as it is let go.
fn is_stop(read: io::Result<Event>) -> bool {
    let Ok(Event::Key(key)) = read else {
        return false;
    };
    let is_ctrl_c = key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL);
    key.kind == KeyEventKind::Press
        && (key.code == KeyCode::Esc || key.code == KeyCode::Char('q') || is_ctrl_c)
}

/// `line`, cut to at most `room` columns. A character outside ASCII is taken to be two
/// columns wide, which no character is wider than, so a cut line never wraps.
fn fit(line: &str, room: usize) -> String {
    let mut used = 0;
    let fits = |c: &char| {
        used += if c.is_ascii() { 1 } else { 2 };
        used <= room
    };
    line.chars().take_while(fits).collect()
}

/// The terminal in raw mode, so that keys reach the list unechoed, with the cursor hidden.
/// Both are put back when this is dropped, also on a panic.
pub(crate) struct Raw;

impl Raw {
    pub(crate) fn on(output: &mut impl Write) -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        let raw = Self;
        queue!(output, Hide)?;
        output.flush()?;
        Ok(raw)
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        let mut stdout = io::stdout();
        let _ = queue!(stdout, Show);
        let _ = stdout.flush();
        let _ = terminal::disable_raw_mode();
    }
}

/// The rows as the list stands, and what it has drawn of them.
struct Board {
    ids: Vec<String>,
    rows: Vec<Row>,
    /// For each row, whether its check is still under way.
    is_waiting: Vec<bool>,
    /// How many rows are checked at all.
    checked: usize,
    /// The saved LAN computers, while their check is under way.
    lan: Vec<Row>,
    is_lan_pending: bool,
    is_stopped: bool,
    unfinished: Vec<String>,
    drawn: u16,
    /// The names given to Tailscale machines on this computer, shown in place of their own.
    names: DeviceNames,
}

impl Board {
    fn new(pass: &discovery::Pass<'_>, lan: &Lan, names: DeviceNames) -> Self {
        let devices = pass.devices();
        let is_waiting: Vec<_> = devices.iter().map(discovery::is_checked).collect();
        let lan_row = |address: &String| Row {
            columns: [address, CHECKING, address, address, "Unknown"].map(str::to_owned),
        };
        Self {
            ids: devices.iter().map(|device| device.id.clone()).collect(),
            rows: devices
                .iter()
                .map(|device| Row::named(device, &names))
                .collect(),
            checked: is_waiting.iter().filter(|is_waiting| **is_waiting).count(),
            is_waiting,
            lan: lan.waiting.iter().map(lan_row).collect(),
            is_lan_pending: true,
            is_stopped: false,
            unfinished: Vec::new(),
            drawn: 0,
            names,
        }
    }

    fn answer(&mut self, index: usize, row: Row) {
        if let (Some(place), Some(waiting)) =
            (self.rows.get_mut(index), self.is_waiting.get_mut(index))
        {
            *place = row;
            *waiting = false;
        }
    }

    fn lan_checked(&mut self, found: &DeviceListReport) {
        self.is_lan_pending = false;
        let names = &self.names;
        self.lan = found
            .devices
            .iter()
            .map(|device| Row::named(device, names))
            .collect();
    }

    fn is_lan_waiting(&self) -> bool {
        self.is_lan_pending
    }

    /// The lines to draw in a terminal `width` columns wide and `height` lines high: the
    /// rows without their notes, then how far the checks are. Every line is narrower than the
    /// terminal, and all of them fit in it with a line to spare, or only the last is drawn, so
    /// that the board can always go back to where it began.
    fn frame(&self, width: u16, height: u16, elapsed: Duration) -> Vec<String> {
        let shown = self
            .rows
            .iter()
            .zip(&self.is_waiting)
            .map(|(row, &is_waiting)| {
                let mut columns = row.columns.clone();
                if is_waiting {
                    columns[1] = CHECKING.to_owned();
                }
                Row { columns }
            });
        let lan = self.lan.iter().map(|row| Row {
            columns: row.columns.clone(),
        });
        let shown: Vec<_> = shown.chain(lan).collect();
        let mut lines = device_table::lines(&shown);
        lines.push(String::new());
        lines.push(self.progress(elapsed));
        if lines.len() >= usize::from(height) {
            lines.drain(..lines.len() - 1);
        }
        let room = usize::from(width).saturating_sub(1);
        lines.iter().map(|line| fit(line, room)).collect()
    }

    fn progress(&self, elapsed: Duration) -> String {
        let left = self
            .is_waiting
            .iter()
            .filter(|is_waiting| **is_waiting)
            .count();
        let total = self.checked;
        let seconds = elapsed.as_secs();
        let lan = self.is_lan_pending && !self.lan.is_empty();
        match (left, lan) {
            (0, true) => format!("Checking the saved LAN computers, {seconds} s. Esc or q stops."),
            (_, true) => format!(
                "Checking {left} of {total} devices and the saved LAN computers, {seconds} s. Esc or q stops."
            ),
            _ => format!("Checking {left} of {total} devices, {seconds} s. Esc or q stops."),
        }
    }

    /// Remembers which rows were still waiting when the checks ended, by their device.
    fn note_unfinished(&mut self) {
        let ids = self.ids.iter().zip(&self.is_waiting);
        let waiting = ids.filter(|(_, &is_waiting)| is_waiting);
        self.unfinished = waiting.map(|(id, _)| id.clone()).collect();
    }

    /// The finished list's devices, each that was still waiting with a note that says so, and
    /// after them the saved LAN computers when their check had not ended.
    fn finished(&self, report: &DeviceListReport) -> Vec<Entry> {
        let entry = |device: &discovery::Device| {
            let mut entry = Entry::of(device);
            entry.name = self.names.shown(&device.id, &device.name).to_owned();
            if self.unfinished.contains(&device.id) {
                entry.notes.push(NOT_CHECKED.to_owned());
                // Notes are printed only under the RDX computers, so this one must be among
                // them or the note is lost.
                entry.is_rdx_computer = true;
            }
            entry
        };
        let mut entries: Vec<_> = report.devices.iter().map(entry).collect();
        if self.is_lan_pending {
            entries.extend(self.lan.iter().map(|row| {
                let mut entry = Entry::unchecked_lan(&row.columns[3], rdx_words::UNKNOWN.full);
                entry.notes.push(NOT_CHECKED.to_owned());
                entry
            }));
        }
        entries
    }

    fn draw(&mut self, output: &mut impl Write, elapsed: Duration) -> io::Result<()> {
        let (width, height) = terminal::size()?;
        let lines = self.frame(width, height, elapsed);
        self.erase(output)?;
        for line in &lines {
            write!(output, "{line}\r\n")?;
        }
        output.flush()?;
        self.drawn = u16::try_from(lines.len()).unwrap_or(u16::MAX);
        Ok(())
    }

    /// Takes back what was drawn, leaving the cursor where the board began.
    fn erase(&mut self, output: &mut impl Write) -> io::Result<()> {
        if self.drawn > 0 {
            queue!(output, MoveToPreviousLine(self.drawn))?;
        }
        queue!(output, MoveToColumn(0), Clear(ClearType::FromCursorDown))?;
        output.flush()?;
        self.drawn = 0;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(name: &str, status: &str) -> Row {
        let columns = [name, status, "192.0.2.1", "192.0.2.1", "Online"];
        Row {
            columns: columns.map(str::to_owned),
        }
    }

    fn board(waiting: [bool; 3], lan: &[&str]) -> Board {
        let lan_row = |address: &&str| Row {
            columns: [address, &CHECKING, address, address, &"Unknown"].map(|s| s.to_string()),
        };
        Board {
            ids: ["a", "b", "c"].map(str::to_owned).to_vec(),
            rows: vec![
                row("alpha", "Unknown"),
                row("beta", "Offline"),
                row("gamma", "Unknown"),
            ],
            is_waiting: waiting.to_vec(),
            checked: waiting.iter().filter(|is_waiting| **is_waiting).count(),
            lan: lan.iter().map(lan_row).collect(),
            is_lan_pending: !lan.is_empty(),
            is_stopped: false,
            unfinished: Vec::new(),
            drawn: 0,
            names: DeviceNames::default(),
        }
    }

    /// Every known row is drawn at once, each one still checked saying so, without its notes,
    /// and an answer takes its place where it was. The line under the rows counts what is
    /// left and says how to stop.
    #[test]
    fn rows_are_drawn_at_once_and_each_answer_takes_its_place() {
        let mut board = board([true, false, true], &["192.0.2.30"]);
        let frame = board.frame(120, 40, Duration::from_secs(3));
        assert_eq!(frame.len(), 7);
        let statuses: Vec<_> = frame[1..5]
            .iter()
            .map(|line| line.split_whitespace().nth(1))
            .collect();
        assert_eq!(
            statuses,
            [
                Some(CHECKING),
                Some("Offline"),
                Some(CHECKING),
                Some(CHECKING)
            ]
        );
        let progress = "Checking 2 of 2 devices and the saved LAN computers, 3 s. Esc or q stops.";
        assert_eq!(frame[6], progress);
        board.answer(2, row("gamma", "Available"));
        let frame = board.frame(120, 40, Duration::from_secs(4));
        assert_eq!(frame[3].split_whitespace().nth(1), Some("Available"));
        assert!(frame[6].starts_with("Checking 1 of 2 devices and"));
    }

    /// No line is wider than the terminal, which would wrap it and leave the board unable to
    /// take back what it drew; a terminal too short for the rows gets the line under them only.
    #[test]
    fn a_small_terminal_gets_no_line_it_cannot_take_back() {
        let board = board([true, true, true], &[]);
        let narrow = board.frame(20, 40, Duration::ZERO);
        assert_eq!(narrow.len(), 6);
        assert!(narrow.iter().all(|line| line.chars().count() < 20));
        let short = board.frame(120, 4, Duration::ZERO);
        assert_eq!(short, ["Checking 3 of 3 devices, 0 s. Esc or q stops."]);
    }

    /// A report of the saved LAN computers with these handles, none of which answered.
    fn saved_lan(handles: &[u8]) -> DeviceListReport {
        use rdx_devices::discovery::{SavedDeviceState, SavedLan, SavedLanDevice};
        let mut report = DeviceListReport {
            schema_version: 2,
            devices: Vec::new(),
            warnings: Vec::new(),
        };
        let route = std::net::SocketAddr::from(([10, 0, 0, 1], rdx_session::PUBLIC_PORT));
        let saved = |&handle: &u8| SavedLanDevice {
            handle: [handle; 16],
            route: Ok(route),
            state: SavedDeviceState::Unreachable {},
        };
        let devices = handles.iter().map(saved).collect();
        let found = SavedLan {
            devices,
            partial: false,
        };
        rdx_devices::discovery::merge_owner_devices(&mut report, Ok(found));
        report
    }

    /// The finished list keeps each row that was still waiting, with a note that says so, and
    /// the saved LAN computers left unchecked after them, which say so too.
    #[test]
    fn rows_still_waiting_when_the_list_ends_say_so() {
        let report = saved_lan(&[1, 2]);
        let mut board = board([true, false, false], &["192.0.2.30"]);
        board.unfinished = vec![report.devices[1].id.clone()];
        let entries = board.finished(&report);
        let notes: Vec<_> = entries
            .iter()
            .map(|entry| entry.notes.last().map(String::as_str))
            .collect();
        assert_eq!(notes, [None, Some(NOT_CHECKED), Some(NOT_CHECKED)]);
        assert_eq!(entries[2].name, "192.0.2.30");
        assert_eq!(entries[2].status, rdx_words::UNKNOWN.full);
    }

    /// The text list prints notes only under the RDX computers, so a device whose check had not
    /// ended must sit in the first table for its "not checked" note to be shown.
    #[test]
    fn an_unfinished_tailscale_device_shows_its_note_in_the_first_table() {
        let mut report = saved_lan(&[1, 2]);
        report.devices[1].source = discovery::Source::Tailscale;
        let mut board = board([false, false, false], &[]);
        board.unfinished = vec![report.devices[1].id.clone()];
        let text = crate::list_text::lines(&board.finished(&report)).join("\n");
        assert!(text.contains(NOT_CHECKED.trim_end_matches('.')), "{text}");
        assert!(!text.contains("Other devices"), "{text}");
    }

    /// A saved LAN computer left unchecked is an RDX computer: first table, with its note.
    #[test]
    fn an_unchecked_saved_lan_computer_is_listed_in_the_first_table() {
        let board = board([false, false, false], &["192.0.2.30"]);
        let text = crate::list_text::lines(&board.finished(&saved_lan(&[]))).join("\n");
        assert!(text.contains("192.0.2.30"), "{text}");
        assert!(text.contains(NOT_CHECKED.trim_end_matches('.')), "{text}");
        assert!(!text.contains("Other devices"), "{text}");
    }

    /// A terminal that cannot be put in raw mode gets the list after its checks, each machine by
    /// what its check found, as when it is drawn live.
    #[test]
    fn a_list_without_raw_mode_still_checks_its_machines() {
        use crate::discovery::test_support::{available, tailnet_ip, Bytes};
        let peer = serde_json::json!({"ID": "a", "UserID": 1, "Online": true, "TailscaleIPs": [tailnet_ip(1)]});
        let status = serde_json::json!({"BackendState": "Running", "Self": {"ID": "self", "UserID": 1}, "Peer": {"a": peer}});
        let tailscale: Arc<dyn rdx_session::LocalTailscale> =
            Arc::new(Bytes(serde_json::to_vec(&status).unwrap()));
        let state = crate::state_file::test_support::TempDir::new();
        let history = discovery::read_history(&state.0).unwrap();
        let tracked = Tracked::default();
        let pass = discovery::pass(&tracked, &[], Ok(tailscale), &[], None, history);
        let (send, result) = mpsc::channel();
        send.send(saved_lan(&[])).unwrap();
        let lan = Lan {
            waiting: Vec::new(),
            result,
        };
        let names = rdx_devices::device_names::set(&state.0, "tailscale:a", Some("Studio"));
        let mut board = Board::new(&pass, &lan, names.unwrap());
        let probe = |target, node| std::future::ready(Ok(available(target, node)));
        let report = unwatched(&mut board, pass, probe, lan, None, None);
        let entries = board.finished(&report);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].status, rdx_words::AVAILABLE.full);
        // A machine named on this computer is listed under that name, as it is drawn.
        assert_eq!(entries[0].name, "Studio");
        assert_eq!(board.rows[0].columns[0], "Studio");
        assert!(!entries[0].notes.iter().any(|note| note == NOT_CHECKED));
    }

    /// Checks whose board is gone, as when drawing it panicked, stop rather than run out their
    /// time with the terminal still in raw mode.
    #[test]
    fn checks_stop_when_nothing_is_left_to_stop_them() {
        let (stop, stopped) = tokio::sync::oneshot::channel();
        drop(stop);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        let wait = async { tokio::time::timeout(Duration::from_secs(1), stop_when(stopped)).await };
        assert!(runtime.block_on(wait).is_ok());
    }

    /// A list whose saved LAN computers were checked lists each of them once, by what its
    /// check found, also where nothing drew the answer as it came (a terminal without raw mode).
    #[test]
    fn a_lan_check_that_ended_lists_each_saved_computer_once() {
        let mut board = board([false, false, false], &["192.0.2.30"]);
        let report = finish(
            &mut board,
            saved_lan(&[]),
            Some(saved_lan(&[1])),
            None,
            None,
        );
        let entries = board.finished(&report);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].notes, Vec::<String>::new());
    }

    #[test]
    fn finish_preserves_notice_and_host_lookup_warning_in_order() {
        let mut board = board([false, false, false], &[]);
        let report = finish(
            &mut board,
            saved_lan(&[]),
            Some(saved_lan(&[])),
            Some("Tracked notice."),
            Some("Host lookup warning.".to_owned()),
        );
        assert_eq!(
            report.warnings,
            vec![
                "Tracked notice.".to_owned(),
                "Host lookup warning.".to_owned()
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn wake_pipe_interrupts_poll_without_waiting_for_key_poll_interval() {
        use std::os::fd::AsRawFd;
        let (input_read, _input_write) = wake_pipe().unwrap();
        let (wake_read, wake_write) = wake_pipe().unwrap();
        let handle = thread::spawn(move || {
            poll_until_input_or_wake(input_read.as_raw_fd(), wake_read.as_raw_fd())
        });
        let started = Instant::now();
        let byte = [1_u8];
        assert_eq!(
            unsafe { libc::write(wake_write.as_raw_fd(), byte.as_ptr().cast(), 1) },
            1
        );
        let result = handle.join().unwrap().unwrap();
        assert_eq!(result, None);
        assert!(started.elapsed() < Duration::from_millis(50));
    }
}
