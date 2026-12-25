//! The X server stores no selection bytes. The owner thread keeps the host's connection
//! open after a write returns, and answers requests until another client takes the
//! selection or this process ends.

use std::{
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use x11rb::{
    connection::Connection,
    errors::ReplyError,
    protocol::{
        xproto::{
            Atom, AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, PropMode, Property,
            SelectionNotifyEvent, SelectionRequestEvent, Window, WindowClass,
            SELECTION_NOTIFY_EVENT,
        },
        Event,
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
    x11_utils::Serialize,
    CURRENT_TIME,
};

fn notify_bytes(event: &SelectionNotifyEvent) -> [u8; 32] {
    let mut bytes = [0; 32];
    bytes[..24].copy_from_slice(&event.serialize());
    bytes
}

const MAX_TEXT: usize = 256 * 1024;
const OPEN_RETRY: Duration = Duration::from_millis(10);
const FINISH_LIMIT: Duration = Duration::from_millis(100);
const ABANDON_GRACE_NS: u64 = 250_000_000;
const PUMP: Duration = Duration::from_millis(10);
/// How long a connect to the X server may take, the bound the host's capture keeps.
const CONNECT_WITHIN: Duration = Duration::from_secs(2);

/// X11 keeps no count of the `CLIPBOARD` selection's changes that a process could read
/// without watching for them, so a Linux host or viewer cannot tell: None. Watching for the
/// selection's owner (XFixes) is the way to add one.
pub fn change_mark() -> Option<u64> {
    None
}

#[derive(Clone, Copy)]
pub struct Deadline(u64);

impl Deadline {
    pub fn now_ns() -> u64 {
        let mut spec = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `spec` is a live timespec exclusive to this call.
        let sampled = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut spec) } == 0;
        if !sampled {
            return u64::MAX;
        }
        u64::try_from(spec.tv_sec)
            .unwrap_or(u64::MAX)
            .saturating_mul(1_000_000_000)
            .saturating_add(u64::try_from(spec.tv_nsec).unwrap_or(0))
    }
    pub fn parse(value: &str) -> Option<Self> {
        let number = value.parse::<u64>().ok()?;
        (number.to_string() == value).then_some(Self(number))
    }
    pub fn as_decimal(self) -> String {
        self.0.to_string()
    }
    pub fn expired(self) -> bool {
        Self::now_ns() >= self.0
    }
}

/// Whether this clipboard moves pictures. Not yet on Linux: a read takes the text alone,
/// and a picture's write fails.
pub const PICTURES: bool = false;
/// The largest picture, as PNG, that moves (`rdx_session::clipboard::MAX_IMAGE_BYTES`).
pub const MAX_PNG: usize = 16 * 1024 * 1024;

pub enum Operation {
    Read,
    /// The text; a picture is not read here yet ([`PICTURES`]).
    ReadAny,
    Write(String),
    WritePng(Vec<u8>),
    RequestSetup,
}

#[derive(Debug)]
pub enum Outcome {
    Text {
        text: String,
    },
    /// A picture, as PNG. Never produced here yet ([`PICTURES`]).
    Png {
        png: Vec<u8>,
    },
    Verified {
        bytes: usize,
    },
    AccessAllowed {},
    Written {},
    NoText {},
    Denied {},
    SetupRequired {},
    TooLarge {},
    Expired {},
    Cancelled {},
    Unknown {},
    Failed {},
}

pub struct ClipboardWorker {
    cancel: Arc<AtomicBool>,
    result: Option<mpsc::Receiver<Outcome>>,
    thread: Option<thread::JoinHandle<()>>,
    deadline: Deadline,
    abandoned: bool,
}

impl ClipboardWorker {
    pub fn start(operation: Operation, deadline: Deadline) -> io::Result<Self> {
        if matches!(&operation, Operation::Write(text) if text.len() > MAX_TEXT) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "clipboard text too large",
            ));
        }
        Self::spawn(deadline, move |cancel| execute(operation, deadline, cancel))
    }

    fn spawn(
        deadline: Deadline,
        job: impl FnOnce(Arc<AtomicBool>) -> Outcome + Send + 'static,
    ) -> io::Result<Self> {
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let (sender, result) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("rdx-clipboard".into())
            .spawn(move || {
                let _ = sender.send(job(worker_cancel));
            })?;
        Ok(Self {
            cancel,
            result: Some(result),
            thread: Some(thread),
            deadline,
            abandoned: false,
        })
    }

    pub fn poll(&mut self) -> Option<Outcome> {
        let finished = self.thread.as_ref()?.is_finished();
        if !finished {
            if !self.stuck_past_deadline() {
                return None;
            }
            self.abandon();
            return Some(Outcome::Unknown {});
        }
        let joined = self
            .thread
            .take()
            .is_some_and(|thread| thread.join().is_ok());
        let outcome = self.result.take()?.try_recv().ok();
        Some(match outcome {
            Some(outcome) if joined => outcome,
            _ => Outcome::Unknown {},
        })
    }

    pub fn finish(&mut self) -> bool {
        self.cancel();
        let Some(thread) = self.thread.as_ref() else {
            return !self.abandoned;
        };
        let limit = Instant::now() + FINISH_LIMIT;
        while !thread.is_finished() {
            if Instant::now() >= limit {
                self.abandon();
                return false;
            }
            thread::sleep(OPEN_RETRY);
        }
        self.thread
            .take()
            .is_none_or(|thread| thread.join().is_ok())
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
    }

    fn stuck_past_deadline(&self) -> bool {
        Deadline(self.deadline.0.saturating_add(ABANDON_GRACE_NS)).expired()
    }

    fn abandon(&mut self) {
        self.cancel();
        self.thread = None;
        self.result = None;
        self.abandoned = true;
    }
}

impl Drop for ClipboardWorker {
    fn drop(&mut self) {
        self.finish();
    }
}

fn execute(operation: Operation, deadline: Deadline, cancel: Arc<AtomicBool>) -> Outcome {
    if cancel.load(Ordering::Acquire) {
        return Outcome::Cancelled {};
    }
    if deadline.expired() {
        return Outcome::Expired {};
    }
    match operation {
        Operation::RequestSetup => Outcome::AccessAllowed {},
        Operation::Read | Operation::ReadAny => read_selection(deadline, &cancel),
        Operation::Write(text) => publish_owned(text, deadline, cancel),
        Operation::WritePng(_) => Outcome::Failed {},
    }
}

enum Command {
    Publish {
        text: String,
        deadline: Deadline,
        cancel: Arc<AtomicBool>,
        done: mpsc::SyncSender<Outcome>,
    },
}

static OWNER: Mutex<Option<mpsc::Sender<Command>>> = Mutex::new(None);

fn owner_sender() -> io::Result<mpsc::Sender<Command>> {
    let mut slot = OWNER.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(sender) = slot.as_ref() {
        return Ok(sender.clone());
    }
    let display = std::env::var("DISPLAY")
        .map_err(|_| io::Error::new(io::ErrorKind::NotFound, "DISPLAY is unset"))?;
    let (sender, receiver) = mpsc::channel();
    thread::Builder::new()
        .name("rdx-clipboard-owner".into())
        .spawn(move || owner_loop(display, receiver))?;
    *slot = Some(sender.clone());
    Ok(sender)
}

fn invalidate_owner() {
    let mut slot = OWNER.lock().unwrap_or_else(|error| error.into_inner());
    *slot = None;
}

fn publish_owned(text: String, deadline: Deadline, cancel: Arc<AtomicBool>) -> Outcome {
    for _ in 0..2 {
        let sender = match owner_sender() {
            Ok(sender) => sender,
            Err(_) => return Outcome::Failed {},
        };
        let (done, result) = mpsc::sync_channel(1);
        let command = Command::Publish {
            text: text.clone(),
            deadline,
            cancel: Arc::clone(&cancel),
            done,
        };
        if sender.send(command).is_err() {
            invalidate_owner();
            continue;
        }
        return wait_publish(result, deadline, &cancel);
    }
    Outcome::Failed {}
}

fn wait_publish(
    result: mpsc::Receiver<Outcome>,
    deadline: Deadline,
    cancel: &AtomicBool,
) -> Outcome {
    loop {
        match result.recv_timeout(PUMP) {
            Ok(outcome) => return outcome,
            Err(mpsc::RecvTimeoutError::Disconnected) => return Outcome::Failed {},
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // The command is already on the owner thread, which may still
                // take the selection. Giving up cannot claim it is unchanged.
                if cancel.load(Ordering::Acquire) || deadline.expired() {
                    return Outcome::Unknown {};
                }
            }
        }
    }
}

struct Atoms {
    clipboard: Atom,
    utf8: Atom,
    string: Atom,
    text: Atom,
    targets: Atom,
    incr: Atom,
    property: Atom,
}

struct Owner {
    connection: RustConnection,
    window: Window,
    atoms: Atoms,
    held: Option<String>,
}

fn owner_loop(display: String, commands: mpsc::Receiver<Command>) {
    let Ok(mut owner) = Owner::open(&display) else {
        return;
    };
    loop {
        match commands.recv_timeout(PUMP) {
            Ok(Command::Publish {
                text,
                deadline,
                cancel,
                done,
            }) => {
                let outcome = owner.publish(&text, deadline, &cancel);
                let _ = done.send(outcome);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        if owner.pump().is_err() {
            break;
        }
    }
}

/// Failure delivering one requestor's `SelectionRequest`.
enum RequestError {
    /// A per-requestor X11 protocol error (such as `BadWindow`, `BadAtom`, or `BadLength`):
    /// only this request fails; the owner's own connection and `CLIPBOARD` selection survive.
    X11,
    /// The owner's X11 connection failed.
    Connection,
}

fn request_error(error: ReplyError) -> RequestError {
    match error {
        ReplyError::X11Error(_) => RequestError::X11,
        ReplyError::ConnectionError(_) => RequestError::Connection,
    }
}

impl Owner {
    fn open(display: &str) -> Result<Self, ()> {
        // Through the capture's checked connect: x11rb's own would also try the abstract
        // socket any local user may bind, and send it this session's authorization.
        let (connection, screen) =
            rdx_x11::connect_display(display, CONNECT_WITHIN).map_err(|_| ())?;
        if xwayland(&connection)? {
            return Err(());
        }
        let root = connection.setup().roots.get(screen).ok_or(())?.root;
        let window = connection.generate_id().map_err(|_| ())?;
        connection
            .create_window(
                0,
                window,
                root,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .map_err(|_| ())?
            .check()
            .map_err(|_| ())?;
        let atoms = Atoms::intern(&connection)?;
        Ok(Self {
            connection,
            window,
            atoms,
            held: None,
        })
    }

    fn publish(&mut self, text: &str, deadline: Deadline, cancel: &AtomicBool) -> Outcome {
        if cancel.load(Ordering::Acquire) {
            return Outcome::Cancelled {};
        }
        if deadline.expired() {
            return Outcome::Expired {};
        }
        if text.len() > MAX_TEXT {
            return Outcome::TooLarge {};
        }
        self.held = Some(text.to_owned());
        if self
            .connection
            .set_selection_owner(self.window, self.atoms.clipboard, CURRENT_TIME)
            .map_err(|_| ())
            .and_then(|cookie| cookie.check().map_err(|_| ()))
            .is_err()
        {
            self.held = None;
            return Outcome::Failed {};
        }
        if self.connection.flush().is_err() {
            self.held = None;
            return Outcome::Failed {};
        }
        let owner = self
            .connection
            .get_selection_owner(self.atoms.clipboard)
            .map_err(|_| ())
            .and_then(|cookie| cookie.reply().map_err(|_| ()));
        match owner {
            Ok(reply) if reply.owner == self.window => Outcome::Written {},
            _ => {
                self.held = None;
                Outcome::Failed {}
            }
        }
    }

    fn pump(&mut self) -> Result<(), ()> {
        loop {
            let event = self.connection.poll_for_event().map_err(|_| ())?;
            let Some(event) = event else {
                return Ok(());
            };
            match event {
                Event::SelectionRequest(request) => self.answer(request)?,
                Event::SelectionClear(clear) if clear.selection == self.atoms.clipboard => {
                    self.held = None;
                }
                _ => {}
            }
        }
    }

    fn answer(&mut self, request: SelectionRequestEvent) -> Result<(), ()> {
        let property = if request.property == 0 {
            request.target
        } else {
            request.property
        };
        let delivered = match self.deliver(&request, property) {
            Ok(delivered) => delivered,
            Err(RequestError::X11) => false,
            Err(RequestError::Connection) => return Err(()),
        };
        let event = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: request.time,
            requestor: request.requestor,
            selection: request.selection,
            target: request.target,
            property: if delivered { property } else { 0 },
        };
        match self
            .connection
            .send_event(
                false,
                request.requestor,
                EventMask::NO_EVENT,
                notify_bytes(&event),
            )
            .map_err(|_| ())?
            .check()
        {
            Ok(()) | Err(ReplyError::X11Error(_)) => {}
            Err(ReplyError::ConnectionError(_)) => return Err(()),
        }
        self.connection.flush().map_err(|_| ())
    }

    fn deliver(
        &self,
        request: &SelectionRequestEvent,
        property: Atom,
    ) -> Result<bool, RequestError> {
        let Some(text) = self.held.as_deref() else {
            return Ok(false);
        };
        if request.selection != self.atoms.clipboard || request.owner != self.window {
            return Ok(false);
        }
        let mode = PropMode::REPLACE;
        if request.target == self.atoms.targets {
            let atoms = [
                self.atoms.targets,
                self.atoms.utf8,
                self.atoms.string,
                self.atoms.text,
            ];
            self.connection
                .change_property32(mode, request.requestor, property, AtomEnum::ATOM, &atoms)
                .map_err(|_| RequestError::Connection)?
                .check()
                .map_err(request_error)?;
            return Ok(true);
        }
        if request.target == self.atoms.utf8 || request.target == self.atoms.text {
            self.put(
                request.requestor,
                property,
                self.atoms.utf8,
                text.as_bytes(),
            )?;
            return Ok(true);
        }
        if request.target == self.atoms.string && text.is_ascii() {
            self.put(
                request.requestor,
                property,
                self.atoms.string,
                text.as_bytes(),
            )?;
            return Ok(true);
        }
        Ok(false)
    }

    fn put(
        &self,
        window: Window,
        property: Atom,
        type_: Atom,
        bytes: &[u8],
    ) -> Result<(), RequestError> {
        self.connection
            .change_property(
                PropMode::REPLACE,
                window,
                property,
                type_,
                8,
                bytes.len() as u32,
                bytes,
            )
            .map_err(|_| RequestError::Connection)?
            .check()
            .map_err(request_error)
    }
}

impl Atoms {
    fn intern(connection: &RustConnection) -> Result<Self, ()> {
        let intern = |name: &[u8]| -> Result<Atom, ()> {
            connection
                .intern_atom(false, name)
                .map_err(|_| ())?
                .reply()
                .map(|reply| reply.atom)
                .map_err(|_| ())
        };
        Ok(Self {
            clipboard: intern(b"CLIPBOARD")?,
            utf8: intern(b"UTF8_STRING")?,
            string: intern(b"STRING")?,
            text: intern(b"TEXT")?,
            targets: intern(b"TARGETS")?,
            incr: intern(b"INCR")?,
            property: intern(b"RDX_CLIPBOARD")?,
        })
    }
}

fn xwayland(connection: &RustConnection) -> Result<bool, ()> {
    connection
        .query_extension(b"XWAYLAND")
        .map_err(|_| ())?
        .reply()
        .map(|reply| reply.present)
        .map_err(|_| ())
}

fn read_selection(deadline: Deadline, cancel: &AtomicBool) -> Outcome {
    let display = match std::env::var("DISPLAY") {
        Ok(display) if !display.is_empty() => display,
        _ => return Outcome::Failed {},
    };
    let (connection, screen) = match rdx_x11::connect_display(&display, CONNECT_WITHIN) {
        Ok(connected) => connected,
        Err(_) => return Outcome::Failed {},
    };
    if xwayland(&connection).unwrap_or(true) {
        return Outcome::Failed {};
    }
    let root = match connection.setup().roots.get(screen) {
        Some(root) => root.root,
        None => return Outcome::Failed {},
    };
    let window = match connection.generate_id() {
        Ok(window) => window,
        Err(_) => return Outcome::Failed {},
    };
    let created = match connection.create_window(
        0,
        window,
        root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
    ) {
        Ok(cookie) => cookie.check().is_ok(),
        Err(_) => false,
    };
    if !created {
        return Outcome::Failed {};
    }
    let Ok(atoms) = Atoms::intern(&connection) else {
        return Outcome::Failed {};
    };
    match take(&connection, window, &atoms, atoms.utf8, deadline, cancel) {
        Ok(Some(bytes)) => decode_utf8(bytes),
        Ok(None) => match take(&connection, window, &atoms, atoms.string, deadline, cancel) {
            Ok(Some(bytes)) => decode_latin1(bytes),
            Ok(None) => Outcome::NoText {},
            Err(outcome) => outcome,
        },
        Err(outcome) => outcome,
    }
}

fn take(
    connection: &RustConnection,
    window: Window,
    atoms: &Atoms,
    target: Atom,
    deadline: Deadline,
    cancel: &AtomicBool,
) -> Result<Option<Vec<u8>>, Outcome> {
    if cancel.load(Ordering::Acquire) {
        return Err(Outcome::Cancelled {});
    }
    if deadline.expired() {
        return Err(Outcome::Expired {});
    }
    connection
        .convert_selection(
            window,
            atoms.clipboard,
            target,
            atoms.property,
            CURRENT_TIME,
        )
        .map_err(|_| Outcome::Failed {})?
        .check()
        .map_err(|_| Outcome::Failed {})?;
    connection.flush().map_err(|_| Outcome::Failed {})?;
    let notify = wait_notify(connection, window, atoms, target, deadline, cancel)?;
    if notify.property == 0 {
        return Ok(None);
    }
    read_property(connection, window, atoms, notify.property, deadline, cancel)
}

fn wait_notify(
    connection: &RustConnection,
    window: Window,
    atoms: &Atoms,
    target: Atom,
    deadline: Deadline,
    cancel: &AtomicBool,
) -> Result<SelectionNotifyEvent, Outcome> {
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(Outcome::Cancelled {});
        }
        if deadline.expired() {
            return Err(Outcome::Expired {});
        }
        let event = connection
            .poll_for_event()
            .map_err(|_| Outcome::Failed {})?;
        match event {
            Some(Event::SelectionNotify(notify))
                if notify.requestor == window
                    && notify.selection == atoms.clipboard
                    && notify.target == target =>
            {
                return Ok(notify);
            }
            Some(_) => {}
            None => thread::sleep(OPEN_RETRY),
        }
    }
}

fn read_property(
    connection: &RustConnection,
    window: Window,
    atoms: &Atoms,
    property: Atom,
    deadline: Deadline,
    cancel: &AtomicBool,
) -> Result<Option<Vec<u8>>, Outcome> {
    let reply = connection
        .get_property(
            true,
            window,
            property,
            AtomEnum::ANY,
            0,
            (MAX_TEXT as u32).div_ceil(4) + 1,
        )
        .map_err(|_| Outcome::Failed {})?
        .reply()
        .map_err(|_| Outcome::Failed {})?;
    if reply.type_ == atoms.incr {
        return read_incr(connection, window, property, deadline, cancel);
    }
    if reply.bytes_after > 0 || reply.value.len() > MAX_TEXT {
        return Err(Outcome::TooLarge {});
    }
    if reply.format != 8 {
        return Err(Outcome::Failed {});
    }
    Ok(Some(reply.value))
}

fn read_incr(
    connection: &RustConnection,
    window: Window,
    property: Atom,
    deadline: Deadline,
    cancel: &AtomicBool,
) -> Result<Option<Vec<u8>>, Outcome> {
    let mut data = Vec::new();
    loop {
        wait_new_value(connection, window, property, deadline, cancel)?;
        let reply = connection
            .get_property(
                true,
                window,
                property,
                AtomEnum::ANY,
                0,
                (MAX_TEXT as u32).div_ceil(4) + 1,
            )
            .map_err(|_| Outcome::Failed {})?
            .reply()
            .map_err(|_| Outcome::Failed {})?;
        if reply.value.is_empty() {
            return Ok(Some(data));
        }
        if reply.format != 8 || data.len().saturating_add(reply.value.len()) > MAX_TEXT {
            return Err(Outcome::TooLarge {});
        }
        data.extend_from_slice(&reply.value);
    }
}

fn wait_new_value(
    connection: &RustConnection,
    window: Window,
    property: Atom,
    deadline: Deadline,
    cancel: &AtomicBool,
) -> Result<(), Outcome> {
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(Outcome::Cancelled {});
        }
        if deadline.expired() {
            return Err(Outcome::Expired {});
        }
        let event = connection
            .poll_for_event()
            .map_err(|_| Outcome::Failed {})?;
        match event {
            Some(Event::PropertyNotify(notify))
                if notify.window == window
                    && notify.atom == property
                    && notify.state == Property::NEW_VALUE =>
            {
                return Ok(());
            }
            Some(_) => {}
            None => thread::sleep(OPEN_RETRY),
        }
    }
}

fn decode_utf8(bytes: Vec<u8>) -> Outcome {
    match String::from_utf8(bytes) {
        Ok(text) => Outcome::Text { text },
        Err(_) => Outcome::Failed {},
    }
}

fn decode_latin1(bytes: Vec<u8>) -> Outcome {
    if bytes.len() > MAX_TEXT {
        return Outcome::TooLarge {};
    }
    Outcome::Text {
        text: bytes.iter().map(|byte| char::from(*byte)).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Child, Command, Stdio};

    #[test]
    fn deadline_is_canonical_and_uses_a_running_clock() {
        for invalid in ["", "00", "+1", " 1", "18446744073709551616"] {
            assert!(Deadline::parse(invalid).is_none());
        }
        assert!(Deadline::parse("0").unwrap().expired());
        let later = Deadline(Deadline::now_ns() + 60_000_000_000);
        assert!(!later.expired());
        assert_eq!(Deadline::parse(&later.as_decimal()).unwrap().0, later.0);
    }

    #[test]
    fn expired_or_cancelled_operations_never_touch_the_clipboard() {
        let cancel = Arc::new(AtomicBool::new(true));
        assert!(matches!(
            execute(
                Operation::Read,
                Deadline(0),
                Arc::new(AtomicBool::new(false))
            ),
            Outcome::Expired {}
        ));
        let later = Deadline(Deadline::now_ns() + 60_000_000_000);
        assert!(matches!(
            execute(Operation::Write("x".into()), later, cancel),
            Outcome::Cancelled {}
        ));
        assert!(matches!(
            execute(
                Operation::RequestSetup,
                later,
                Arc::new(AtomicBool::new(false))
            ),
            Outcome::AccessAllowed {}
        ));
    }

    #[test]
    fn oversized_writes_are_refused_before_a_worker_starts() {
        let later = Deadline(Deadline::now_ns() + 60_000_000_000);
        assert!(ClipboardWorker::start(Operation::Write("x".repeat(MAX_TEXT + 1)), later).is_err());
    }

    fn stuck_worker(deadline: Deadline) -> (ClipboardWorker, mpsc::Sender<()>) {
        let (release, blocked) = mpsc::channel::<()>();
        let worker = ClipboardWorker::spawn(deadline, move |_| {
            let _ = blocked.recv();
            Outcome::Written {}
        })
        .unwrap();
        (worker, release)
    }

    #[test]
    fn teardown_never_waits_for_a_stuck_clipboard_call() {
        let (worker, release) = stuck_worker(Deadline(Deadline::now_ns() + 60_000_000_000));
        let started = Instant::now();
        drop(worker);
        assert!(started.elapsed() < Duration::from_secs(2));
        let _ = release.send(());
    }

    #[test]
    fn a_call_stuck_past_its_deadline_reports_unknown() {
        let deadline = Deadline(Deadline::now_ns() + 50_000_000);
        let (mut worker, release) = stuck_worker(deadline);
        assert!(worker.poll().is_none());
        let limit = Instant::now() + Duration::from_secs(5);
        let outcome = loop {
            if let Some(outcome) = worker.poll() {
                break outcome;
            }
            assert!(Instant::now() < limit, "stuck worker was never abandoned");
            thread::sleep(OPEN_RETRY);
        };
        assert!(matches!(outcome, Outcome::Unknown {}));
        assert!(worker.poll().is_none());
        assert!(!worker.finish());
        let _ = release.send(());
    }

    #[test]
    fn a_waiter_that_gives_up_after_the_write_was_handed_off_reports_unknown() {
        let (done, result) = mpsc::sync_channel(1);
        let cancel = AtomicBool::new(false);
        assert!(matches!(
            wait_publish(result, Deadline(0), &cancel),
            Outcome::Unknown {}
        ));
        drop(done);

        let (done, result) = mpsc::sync_channel(1);
        let cancel = AtomicBool::new(true);
        let later = Deadline(Deadline::now_ns() + 60_000_000_000);
        assert!(matches!(
            wait_publish(result, later, &cancel),
            Outcome::Unknown {}
        ));
        drop(done);

        let (done, result) = mpsc::sync_channel(1);
        done.send(Outcome::Written {}).unwrap();
        let cancel = AtomicBool::new(false);
        let later = Deadline(Deadline::now_ns() + 60_000_000_000);
        assert!(matches!(
            wait_publish(result, later, &cancel),
            Outcome::Written {}
        ));
    }

    #[test]
    fn a_finished_worker_reports_its_own_outcome() {
        let deadline = Deadline(Deadline::now_ns() + 60_000_000_000);
        let mut worker = ClipboardWorker::spawn(deadline, |_| Outcome::NoText {}).unwrap();
        let limit = Instant::now() + Duration::from_secs(5);
        let outcome = loop {
            if let Some(outcome) = worker.poll() {
                break outcome;
            }
            assert!(Instant::now() < limit);
            thread::sleep(OPEN_RETRY);
        };
        assert!(matches!(outcome, Outcome::NoText {}));
        assert!(worker.finish());
    }

    struct PrivateDisplay {
        child: Child,
        name: String,
    }

    impl PrivateDisplay {
        fn start() -> Self {
            for offset in 0..20 {
                let number = 100 + (std::process::id() % 200) + offset;
                let socket = format!("/tmp/.X11-unix/X{number}");
                if std::path::Path::new(&socket).exists() {
                    continue;
                }
                let name = format!(":{number}");
                let child = Command::new("Xvfb")
                    .args([
                        &name,
                        "-screen",
                        "0",
                        "640x480x24",
                        "-nolisten",
                        "tcp",
                        "-ac",
                    ])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .expect("Xvfb starts a private display");
                let display = Self { child, name };
                let limit = Instant::now() + Duration::from_secs(2);
                while Instant::now() < limit {
                    if std::path::Path::new(&socket).exists() {
                        return display;
                    }
                    thread::sleep(OPEN_RETRY);
                }
            }
            panic!("no private X server");
        }
    }

    impl Drop for PrivateDisplay {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn run(operation: Operation) -> Outcome {
        let deadline = Deadline(Deadline::now_ns() + 5_000_000_000);
        let mut worker = ClipboardWorker::start(operation, deadline).unwrap();
        let limit = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(outcome) = worker.poll() {
                assert!(worker.finish(), "clipboard worker cleaned up");
                return outcome;
            }
            assert!(Instant::now() < limit, "clipboard worker did not finish");
            thread::sleep(OPEN_RETRY);
        }
    }

    fn raw_utf8(display: &str) -> Option<Vec<u8>> {
        let (connection, screen) = x11rb::connect(Some(display)).expect("foreign client connects");
        let root = connection.setup().roots[screen].root;
        let window = connection.generate_id().unwrap();
        connection
            .create_window(
                0,
                window,
                root,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
            )
            .unwrap()
            .check()
            .unwrap();
        let atoms = Atoms::intern(&connection).unwrap();
        let cancel = AtomicBool::new(false);
        let deadline = Deadline(Deadline::now_ns() + 5_000_000_000);
        match take(&connection, window, &atoms, atoms.utf8, deadline, &cancel) {
            Ok(bytes) => bytes,
            Err(outcome) => panic!("foreign read did not complete: {outcome:?}"),
        }
    }

    struct Claim {
        stop: Arc<AtomicBool>,
        thread: Option<thread::JoinHandle<()>>,
    }

    impl Claim {
        fn serve(display: &str, text: &str) -> Self {
            let stop = Arc::new(AtomicBool::new(false));
            let stop_thread = Arc::clone(&stop);
            let display = display.to_owned();
            let text = text.to_owned();
            let (ready, arrived) = mpsc::channel();
            let thread = thread::spawn(move || {
                let (connection, screen) = x11rb::connect(Some(&display)).expect("claim connects");
                let root = connection.setup().roots[screen].root;
                let window = connection.generate_id().unwrap();
                connection
                    .create_window(
                        0,
                        window,
                        root,
                        0,
                        0,
                        1,
                        1,
                        0,
                        WindowClass::INPUT_OUTPUT,
                        0,
                        &CreateWindowAux::new(),
                    )
                    .unwrap()
                    .check()
                    .unwrap();
                let atoms = Atoms::intern(&connection).unwrap();
                connection
                    .set_selection_owner(window, atoms.clipboard, CURRENT_TIME)
                    .unwrap()
                    .check()
                    .unwrap();
                connection.flush().unwrap();
                ready.send(()).unwrap();
                while !stop_thread.load(Ordering::Acquire) {
                    let event = connection.poll_for_event().unwrap();
                    let Some(event) = event else {
                        thread::sleep(OPEN_RETRY);
                        continue;
                    };
                    let Event::SelectionRequest(request) = event else {
                        continue;
                    };
                    let property = if request.property == 0 {
                        request.target
                    } else {
                        request.property
                    };
                    let serves = request.target == atoms.utf8;
                    if serves {
                        connection
                            .change_property(
                                PropMode::REPLACE,
                                request.requestor,
                                property,
                                atoms.utf8,
                                8,
                                text.len() as u32,
                                text.as_bytes(),
                            )
                            .unwrap()
                            .check()
                            .unwrap();
                    }
                    let notify = SelectionNotifyEvent {
                        response_type: SELECTION_NOTIFY_EVENT,
                        sequence: 0,
                        time: request.time,
                        requestor: request.requestor,
                        selection: request.selection,
                        target: request.target,
                        property: if serves { property } else { 0 },
                    };
                    connection
                        .send_event(
                            false,
                            request.requestor,
                            EventMask::NO_EVENT,
                            notify_bytes(&notify),
                        )
                        .unwrap()
                        .check()
                        .unwrap();
                    connection.flush().unwrap();
                }
            });
            arrived
                .recv_timeout(Duration::from_secs(2))
                .expect("foreign owner took the selection");
            Self {
                stop,
                thread: Some(thread),
            }
        }
    }

    impl Drop for Claim {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    #[test]
    fn a_finished_write_stays_on_the_selection_until_another_client_takes_it() {
        let display = PrivateDisplay::start();
        std::env::set_var("DISPLAY", &display.name);
        assert!(
            matches!(run(Operation::Read), Outcome::NoText {}),
            "a display with no selection owner has no text"
        );
        let text = "Clipboard fixture 🦀\n日本語";
        assert!(matches!(
            run(Operation::Write(text.into())),
            Outcome::Written {}
        ));
        assert_eq!(
            raw_utf8(&display.name).as_deref(),
            Some(text.as_bytes()),
            "another client reads the selection after the write returned"
        );
        assert!(matches!(
            run(Operation::Write(String::new())),
            Outcome::Written {}
        ));
        assert_eq!(
            raw_utf8(&display.name).as_deref(),
            Some(&[][..]),
            "an empty selection is text, not an absent one"
        );
        let claim = Claim::serve(&display.name, "replaced");
        match run(Operation::Read) {
            Outcome::Text { text } => assert_eq!(text, "replaced"),
            outcome => panic!("a later owner was not what the host read: {outcome:?}"),
        }
        drop(claim);
        assert!(matches!(
            run(Operation::Write("after".into())),
            Outcome::Written {}
        ));
        assert_eq!(raw_utf8(&display.name).as_deref(), Some(&b"after"[..]));
    }
}
