use serde::{Deserialize, Serialize};
use std::{
    io::{self, Read, Write},
    os::fd::AsRawFd,
    process::{Child, Command, ExitCode, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::Duration,
};

const MAX_TEXT: usize = 256 * 1024;
/// Whether this clipboard moves pictures: as PNG, and TIFF read as PNG.
pub const PICTURES: bool = true;
/// The largest picture, as PNG, that moves (`rdx_session::clipboard::MAX_IMAGE_BYTES`).
pub const MAX_PNG: usize = 16 * 1024 * 1024;
/// A picture crosses the pipe in base64, a text as JSON escapes of up to six bytes a byte.
const MAX_PIPE: usize = MAX_PNG.div_ceil(3) * 4 + MAX_TEXT * 6 + 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(5);

const POLLIN: i16 = 0x0001;
const POLLOUT: i16 = 0x0004;

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    _revents: i16,
}

extern "C" {
    fn rdx_clipboard_now_ns() -> u64;
    fn rdx_clipboard_change_count() -> i64;
    fn rdx_clipboard_operation(
        operation: i32,
        deadline: u64,
        input: *const u8,
        input_length: usize,
        output: *mut u8,
        capacity: usize,
        output_length: *mut usize,
    ) -> i32;
    fn fcntl(fd: i32, command: i32, ...) -> i32;
    fn poll(fds: *mut PollFd, nfds: u32, timeout: i32) -> i32;
}

/// A mark of the general pasteboard that changes whenever anything is written to it. It
/// reads no contents and needs no pasteboard access, so it is asked in this process.
pub fn change_mark() -> Option<u64> {
    // SAFETY: the native call takes nothing and reads one property of the general pasteboard.
    let count = unsafe { rdx_clipboard_change_count() };
    Some(count as u64)
}

#[derive(Clone, Copy)]
pub struct Deadline(u64);
impl Deadline {
    pub fn now_ns() -> u64 {
        // The native clock includes sleep and is shared by both processes on this Mac.
        unsafe { rdx_clipboard_now_ns() }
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

pub enum Operation {
    Read,
    /// The text, or a picture as PNG where the clipboard holds no text.
    ReadAny,
    Write(String),
    WritePng(Vec<u8>),
    RequestSetup,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Outcome {
    Text {
        text: String,
    },
    /// A picture, as PNG. Its bytes are not checked here: the engine parses them.
    Png {
        #[serde(with = "png_encoding")]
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

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum WireOperation {
    RequestSetup {},
    Read {},
    ReadAny {},
    Write {
        text: String,
    },
    WritePng {
        #[serde(with = "png_encoding")]
        png: Vec<u8>,
    },
    VerifyUnique {
        text: String,
    },
}

/// A picture's bytes cross the worker's pipe in base64, bounded before they are decoded.
mod png_encoding {
    use super::MAX_PNG;
    use base64::{engine::general_purpose::STANDARD, Engine};
    use serde::{de::Error, Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let encoded = String::deserialize(deserializer)?;
        if encoded.len() > MAX_PNG.div_ceil(3) * 4 {
            return Err(D::Error::custom("clipboard picture exceeds limit"));
        }
        STANDARD.decode(encoded).map_err(D::Error::custom)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    deadline_ns: String,
    operation: WireOperation,
}

pub struct ClipboardWorker {
    cancel: Arc<AtomicBool>,
    result: Option<mpsc::Receiver<Outcome>>,
    supervisor: Option<thread::JoinHandle<bool>>,
    cleanup_confirmed: bool,
}

impl ClipboardWorker {
    pub fn start(operation: Operation, deadline: Deadline) -> io::Result<Self> {
        let executable = std::env::current_exe()?;
        let write = matches!(operation, Operation::Write(_) | Operation::WritePng(_));
        let operation = match operation {
            Operation::RequestSetup => WireOperation::RequestSetup {},
            Operation::Read => WireOperation::Read {},
            Operation::ReadAny => WireOperation::ReadAny {},
            Operation::Write(text) if text.len() <= MAX_TEXT => WireOperation::Write { text },
            Operation::WritePng(png) if png.len() <= MAX_PNG => WireOperation::WritePng { png },
            Operation::Write(_) | Operation::WritePng(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "clipboard contents too large",
                ))
            }
        };
        let request = serde_json::to_vec(&Request {
            deadline_ns: deadline.as_decimal(),
            operation,
        })?;
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let (sender, result) = mpsc::sync_channel(1);
        let supervisor = thread::Builder::new()
            .name("rdx-clipboard".into())
            .spawn(move || {
                let mut cleanup_confirmed = true;
                let outcome = if worker_cancel.load(Ordering::Acquire) {
                    Outcome::Cancelled {}
                } else if deadline.expired() {
                    Outcome::Expired {}
                } else {
                    match Command::new(executable)
                        .arg("clipboard-worker")
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::null())
                        .spawn()
                    {
                        Ok(mut child) => {
                            let outcome =
                                supervise(&mut child, &request, deadline, &worker_cancel, write);
                            let _ = child.kill();
                            match child.wait() {
                                Ok(_) => outcome,
                                Err(_) => {
                                    cleanup_confirmed = false;
                                    Outcome::Unknown {}
                                }
                            }
                        }
                        Err(_) => Outcome::Failed {},
                    }
                };
                let _ = sender.send(outcome);
                cleanup_confirmed
            })?;
        Ok(Self {
            cancel,
            result: Some(result),
            supervisor: Some(supervisor),
            cleanup_confirmed: true,
        })
    }

    pub fn poll(&mut self) -> Option<Outcome> {
        if !self
            .supervisor
            .as_ref()
            .is_some_and(|thread| thread.is_finished())
        {
            return None;
        }
        if let Some(thread) = self.supervisor.take() {
            self.cleanup_confirmed &= thread.join().unwrap_or(false);
        }
        self.result
            .take()
            .map(|result| result.try_recv().unwrap_or(Outcome::Unknown {}))
    }
    pub fn finish(&mut self) -> bool {
        self.cancel();
        if let Some(thread) = self.supervisor.take() {
            self.cleanup_confirmed &= thread.join().unwrap_or(false);
        }
        self.cleanup_confirmed
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
    }
}
impl Drop for ClipboardWorker {
    fn drop(&mut self) {
        self.finish();
    }
}

fn nonblocking(pipe: &impl AsRawFd) -> io::Result<()> {
    const F_GETFL: i32 = 3;
    const F_SETFL: i32 = 4;
    const O_NONBLOCK: i32 = 4;
    // fcntl changes only these owned pipes; the file descriptors remain valid here.
    let flags = unsafe { fcntl(pipe.as_raw_fd(), F_GETFL) };
    if flags < 0 || unsafe { fcntl(pipe.as_raw_fd(), F_SETFL, flags | O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn supervise(
    child: &mut Child,
    request: &[u8],
    deadline: Deadline,
    cancel: &AtomicBool,
    write: bool,
) -> Outcome {
    let interrupted = || {
        if write {
            Outcome::Unknown {}
        } else {
            Outcome::Failed {}
        }
    };
    let Some(input) = child.stdin.take() else {
        return interrupted();
    };
    let Some(mut output) = child.stdout.take() else {
        return interrupted();
    };
    if nonblocking(&input).is_err() || nonblocking(&output).is_err() {
        return interrupted();
    }
    let mut offset = 0;
    let mut response = Vec::new();
    let mut input = Some(input);
    let mut buffer = [0u8; 65536];
    loop {
        if cancel.load(Ordering::Acquire) {
            return if write {
                Outcome::Unknown {}
            } else {
                Outcome::Cancelled {}
            };
        }
        if deadline.expired() {
            return if write {
                Outcome::Unknown {}
            } else {
                Outcome::Expired {}
            };
        }
        if let Some(pipe) = input.as_mut() {
            while offset < request.len() {
                if cancel.load(Ordering::Acquire) || deadline.expired() {
                    break;
                }
                match pipe.write(&request[offset..]) {
                    Ok(0) => return interrupted(),
                    Ok(count) => offset += count,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => return interrupted(),
                }
            }
            if offset == request.len() {
                input.take();
            }
        }
        loop {
            if cancel.load(Ordering::Acquire) || deadline.expired() {
                break;
            }
            match output.read(&mut buffer) {
                Ok(0) => {
                    return match serde_json::from_slice::<Outcome>(&response) {
                        Ok(Outcome::Text { text }) if text.len() > MAX_TEXT => interrupted(),
                        Ok(Outcome::Png { png }) if png.len() > MAX_PNG => interrupted(),
                        Ok(outcome) => outcome,
                        Err(_) => interrupted(),
                    };
                }
                Ok(count) if response.len() + count <= MAX_PIPE => {
                    response.extend_from_slice(&buffer[..count]);
                }
                Ok(_) => return interrupted(),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => return interrupted(),
            }
        }
        if cancel.load(Ordering::Acquire) {
            return if write {
                Outcome::Unknown {}
            } else {
                Outcome::Cancelled {}
            };
        }
        let remaining_ns = deadline.0.saturating_sub(Deadline::now_ns());
        if remaining_ns == 0 {
            return if write {
                Outcome::Unknown {}
            } else {
                Outcome::Expired {}
            };
        }
        let timeout_ms = remaining_ns
            .div_ceil(1_000_000)
            .min(POLL_INTERVAL.as_millis() as u64) as i32;
        let mut fds = [
            PollFd {
                fd: output.as_raw_fd(),
                events: POLLIN,
                _revents: 0,
            },
            PollFd {
                fd: input.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                events: POLLOUT,
                _revents: 0,
            },
        ];
        let nfds = if input.is_some() { 2 } else { 1 };
        let ready = unsafe { poll(fds.as_mut_ptr(), nfds, timeout_ms) };
        if ready < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return interrupted();
        }
    }
}

pub fn run() -> ExitCode {
    let outcome = read_request().map_or(Outcome::Failed {}, execute);
    match serde_json::to_writer(io::stdout().lock(), &outcome) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}
fn read_request() -> Option<Request> {
    let mut request = Vec::new();
    io::stdin()
        .lock()
        .take((MAX_PIPE + 1) as u64)
        .read_to_end(&mut request)
        .ok()?;
    if request.len() > MAX_PIPE {
        return None;
    }
    serde_json::from_slice(&request).ok()
}
fn execute(request: Request) -> Outcome {
    let Some(deadline) = Deadline::parse(&request.deadline_ns) else {
        return Outcome::Failed {};
    };
    if deadline.expired() {
        return Outcome::Expired {};
    }
    match request.operation {
        WireOperation::Read {} => native(0, deadline, &[]),
        // Text first: a picture moves only when the clipboard holds no text.
        WireOperation::ReadAny {} => match native(0, deadline, &[]) {
            Outcome::NoText {} => native(4, deadline, &[]),
            outcome => outcome,
        },
        WireOperation::RequestSetup {} => native(3, deadline, &[]),
        WireOperation::Write { text } => native(1, deadline, text.as_bytes()),
        WireOperation::WritePng { png } => native(5, deadline, &png),
        WireOperation::VerifyUnique { text } => native(2, deadline, text.as_bytes()),
    }
}

fn native_status(status: i32) -> Outcome {
    match status {
        1 => Outcome::Written {},
        2 => Outcome::NoText {},
        3 => Outcome::Denied {},
        4 => Outcome::SetupRequired {},
        5 => Outcome::TooLarge {},
        6 => Outcome::Expired {},
        7 => Outcome::Unknown {},
        9 => Outcome::AccessAllowed {},
        _ => Outcome::Failed {},
    }
}

/// One native operation: 0 reads text, 1 writes it, 2 writes and reads back a unique
/// pasteboard, 3 asks for access, 4 reads a picture and 5 writes one.
fn native(operation: i32, deadline: Deadline, input: &[u8]) -> Outcome {
    let input_limit = if operation == 5 { MAX_PNG } else { MAX_TEXT };
    if input.len() > input_limit {
        return Outcome::TooLarge {};
    }
    let mut length = 0;
    let capacity = match operation {
        0 | 2 => MAX_TEXT,
        4 => {
            let mut probe = [0u8; 1];
            let status = unsafe {
                rdx_clipboard_operation(
                    operation,
                    deadline.0,
                    input.as_ptr(),
                    input.len(),
                    probe.as_mut_ptr(),
                    0,
                    &mut length,
                )
            };
            if status != 9 {
                return native_status(status);
            }
            MAX_PNG
        }
        _ => 0,
    };
    let mut dummy = [0u8; 1];
    let mut output = Vec::with_capacity(capacity);
    let output_ptr = if capacity == 0 {
        dummy.as_mut_ptr()
    } else {
        output.as_mut_ptr()
    };
    let status = unsafe {
        rdx_clipboard_operation(
            operation,
            deadline.0,
            input.as_ptr(),
            input.len(),
            output_ptr,
            capacity,
            &mut length,
        )
    };
    match status {
        0 if length <= capacity => {
            unsafe {
                output.set_len(length);
            }
            match operation {
                2 if output == input => Outcome::Verified { bytes: length },
                2 => Outcome::Failed {},
                4 => Outcome::Png { png: output },
                _ => String::from_utf8(output)
                    .map_or(Outcome::Failed {}, |text| Outcome::Text { text }),
            }
        }
        other => native_status(other),
    }
}

#[no_mangle]
pub extern "C" fn rdx_clipboard_setup_start() -> *mut ClipboardWorker {
    let Some(deadline) = Deadline::now_ns().checked_add(30_000_000_000).map(Deadline) else {
        return std::ptr::null_mut();
    };
    ClipboardWorker::start(Operation::RequestSetup, deadline)
        .map_or(std::ptr::null_mut(), |worker| {
            Box::into_raw(Box::new(worker))
        })
}

/// # Safety
/// Pass the exclusively owned handle returned by start. A nonzero result consumes it.
#[no_mangle]
pub unsafe extern "C" fn rdx_clipboard_setup_poll(worker: *mut ClipboardWorker) -> i32 {
    if worker.is_null() {
        return 5;
    }
    let Some(outcome) = (*worker).poll() else {
        return 0;
    };
    drop(Box::from_raw(worker));
    match outcome {
        Outcome::AccessAllowed {} => 1,
        Outcome::Denied {} => 2,
        Outcome::SetupRequired {} => 3,
        Outcome::Expired {} | Outcome::Cancelled {} => 4,
        _ => 5,
    }
}

/// # Safety
/// Pass null or the live setup handle, without racing poll or another cancellation.
#[no_mangle]
pub unsafe extern "C" fn rdx_clipboard_setup_cancel(worker: *mut ClipboardWorker) {
    if !worker.is_null() {
        (*worker).cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn finish_preserves_supervisor_cleanup_confirmation_across_repeated_calls() {
        for confirmed in [true, false] {
            let mut worker = ClipboardWorker {
                cancel: Arc::new(AtomicBool::new(false)),
                result: None,
                supervisor: Some(thread::spawn(move || confirmed)),
                cleanup_confirmed: true,
            };
            assert_eq!(worker.finish(), confirmed);
            assert!(worker.cancel.load(Ordering::Acquire));
            assert_eq!(worker.finish(), confirmed);
        }
    }

    #[test]
    fn consuming_an_outcome_keeps_uncertain_cleanup_visible() {
        let (sender, receiver) = mpsc::sync_channel(1);
        let supervisor = thread::spawn(move || {
            sender.send(Outcome::Unknown {}).unwrap();
            false
        });
        let mut worker = ClipboardWorker {
            cancel: Arc::new(AtomicBool::new(false)),
            result: Some(receiver),
            supervisor: Some(supervisor),
            cleanup_confirmed: true,
        };
        while !worker.supervisor.as_ref().unwrap().is_finished() {
            thread::yield_now();
        }
        assert!(matches!(worker.poll(), Some(Outcome::Unknown {})));
        assert!(!worker.finish());
    }

    #[test]
    fn deadline_is_canonical_and_not_renewed() {
        for invalid in ["", "00", "+1", " 1", "18446744073709551616"] {
            assert!(Deadline::parse(invalid).is_none());
        }
        assert!(Deadline::parse("0").unwrap().expired());
        let deadline = Deadline(Deadline::now_ns() + 1_000_000_000);
        assert_eq!(
            Deadline::parse(&deadline.as_decimal()).unwrap().0,
            deadline.0
        );
    }
    #[test]
    fn expired_worker_never_enters_native_clipboard() {
        assert!(matches!(
            execute(Request {
                deadline_ns: "0".into(),
                operation: WireOperation::Read {}
            }),
            Outcome::Expired {}
        ));
    }
    #[test]
    fn private_request_rejects_unknown_fields_before_expired_dispatch() {
        for operation in ["read", "request_setup"] {
            let valid = serde_json::json!({"deadline_ns":"0","operation":{"kind":operation}});
            let parsed = serde_json::from_value::<Request>(valid.clone()).unwrap();
            assert!(matches!(execute(parsed), Outcome::Expired {}));
            let mut invalid = valid.clone();
            invalid["operation"]["unexpected"] = serde_json::json!(true);
            assert!(
                serde_json::from_value::<Request>(invalid).is_err(),
                "operation fields must be exact"
            );
            let mut invalid = valid;
            invalid["unexpected"] = serde_json::json!(true);
            assert!(serde_json::from_value::<Request>(invalid).is_err());
        }
    }

    /// A picture crosses the pipe as base64 and back unchanged, and one past the limit is
    /// refused before it is decoded.
    #[test]
    fn a_picture_crosses_the_pipe_and_one_past_the_limit_does_not() {
        let png = vec![0x89, b'P', b'N', b'G', 0, 255];
        let outcome = serde_json::to_vec(&Outcome::Png { png: png.clone() }).unwrap();
        match serde_json::from_slice::<Outcome>(&outcome).unwrap() {
            Outcome::Png { png: back } => assert_eq!(back, png),
            _ => panic!("a picture comes back as one"),
        }
        let oversized = "A".repeat(MAX_PNG.div_ceil(3) * 4 + 4);
        let outcome = serde_json::json!({"kind":"png","png":oversized});
        assert!(serde_json::from_value::<Outcome>(outcome).is_err());
        assert!(
            ClipboardWorker::start(Operation::WritePng(vec![0; MAX_PNG + 1]), Deadline(0)).is_err()
        );
    }

    #[test]
    fn private_outcomes_reject_unknown_fields() {
        for kind in [
            "access_allowed",
            "written",
            "no_text",
            "denied",
            "setup_required",
            "too_large",
            "expired",
            "cancelled",
            "unknown",
            "failed",
        ] {
            let valid = serde_json::json!({"kind":kind});
            let parsed = serde_json::from_value::<Outcome>(valid.clone()).unwrap();
            assert_eq!(serde_json::to_value(parsed).unwrap(), valid);
            let invalid = serde_json::json!({"kind":kind,"unexpected":true});
            assert!(
                serde_json::from_value::<Outcome>(invalid).is_err(),
                "outcome fields must be exact"
            );
        }
    }
    #[test]
    fn supervisor_closes_request_pipe_before_waiting_for_response() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "cat >/dev/null; printf '{\"kind\":\"no_text\"}'"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let outcome = supervise(
            &mut child,
            b"synthetic",
            Deadline(Deadline::now_ns() + 2_000_000_000),
            &AtomicBool::new(false),
            false,
        );
        let _ = child.kill();
        child.wait().unwrap();
        assert!(matches!(outcome, Outcome::NoText {}));
    }
    #[test]
    fn stalled_child_is_bounded_by_original_deadline() {
        let mut child = Command::new("/bin/sleep")
            .arg("10")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let outcome = supervise(
            &mut child,
            &vec![b'x'; MAX_PIPE],
            Deadline(Deadline::now_ns() + 20_000_000),
            &AtomicBool::new(false),
            true,
        );
        let _ = child.kill();
        child.wait().unwrap();
        assert!(matches!(outcome, Outcome::Unknown {}));
    }
    #[test]
    fn expired_start_and_oversize_write_never_spawn() {
        assert!(
            ClipboardWorker::start(Operation::Write("x".repeat(MAX_TEXT + 1)), Deadline(0))
                .is_err()
        );
        let mut worker = ClipboardWorker::start(Operation::Read, Deadline(0)).unwrap();
        let limit = std::time::Instant::now() + Duration::from_secs(1);
        loop {
            if let Some(outcome) = worker.poll() {
                assert!(matches!(outcome, Outcome::Expired {}));
                assert!(worker.poll().is_none());
                break;
            }
            assert!(std::time::Instant::now() < limit);
            thread::sleep(POLL_INTERVAL);
        }
    }
}
