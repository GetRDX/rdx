//! Win32 clipboard access on a worker thread, with the same surface as the macOS worker.
//!
//! Each operation opens the clipboard once, bounded by its deadline. Text crosses the
//! wire with LF line endings and is stored on Windows with CRLF. A picture crosses as PNG
//! and is stored both as the registered `PNG` format and as a `CF_DIB`, which most programs
//! paste; one is read from `PNG` where a program wrote it, else from a bitmap.

use crate::{
    dib,
    text::{to_crlf, to_lf},
};
use std::{
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{GlobalFree, HANDLE, HWND},
    System::{
        DataExchange::{
            CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
            IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
        },
        LibraryLoader::GetModuleHandleW,
        Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE},
        Ole::{CF_DIB, CF_DIBV5, CF_UNICODETEXT},
        Performance::{QueryPerformanceCounter, QueryPerformanceFrequency},
    },
    UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, HWND_MESSAGE},
};

const MAX_TEXT: usize = 256 * 1024;
/// CRLF can at most halve the text, so larger clipboard contents never fit the wire.
const MAX_UNITS: usize = MAX_TEXT * 2;
/// Whether this clipboard moves pictures: as `PNG` and as a bitmap.
pub const PICTURES: bool = true;
/// The largest picture, as PNG, that moves (`rdx_session::clipboard::MAX_IMAGE_BYTES`).
pub const MAX_PNG: usize = 16 * 1024 * 1024;
/// The largest bitmap read: the pixel limit at four bytes a pixel, a version 5 header and
/// its masks.
const MAX_DIB: usize = dib::MAX_PIXELS as usize * 4 + 256;
const OPEN_RETRY: Duration = Duration::from_millis(10);
/// How long teardown waits for a cancelled worker before leaving it behind.
const FINISH_LIMIT: Duration = Duration::from_millis(100);
/// Lets a worker that is about to report `Expired` do so before it is abandoned.
const ABANDON_GRACE_NS: u64 = 250_000_000;

/// The clipboard's sequence number, which changes whenever anything is written to it. It
/// opens nothing, so it never waits for another program. None where the window station
/// gives none (0).
pub fn change_mark() -> Option<u64> {
    // SAFETY: the call takes nothing and only reads the window station's counter.
    let number = unsafe { GetClipboardSequenceNumber() };
    (number != 0).then_some(u64::from(number))
}

#[derive(Clone, Copy)]
pub struct Deadline(u64);
impl Deadline {
    /// Nanoseconds on the QueryPerformanceCounter clock, which the viewer bridge also uses.
    pub fn now_ns() -> u64 {
        let (mut counter, mut frequency) = (0i64, 0i64);
        // SAFETY: both calls only write one i64 through a valid exclusive pointer.
        let sampled = unsafe {
            QueryPerformanceFrequency(&mut frequency) != 0
                && QueryPerformanceCounter(&mut counter) != 0
        };
        match (sampled, u64::try_from(counter), u64::try_from(frequency)) {
            (true, Ok(counter @ 1..), Ok(frequency @ 1..)) => {
                u64::try_from(u128::from(counter) * 1_000_000_000 / u128::from(frequency))
                    .unwrap_or(u64::MAX)
            }
            _ => u64::MAX,
        }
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

pub enum Outcome {
    Text {
        text: String,
    },
    /// A picture, as PNG. Its bytes are not checked here: the engine parses them.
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

/// Once the clipboard is open, `GetClipboardData` may wait on a hung delayed-render
/// owner without limit, so a worker is abandoned rather than joined past its deadline.
pub struct ClipboardWorker {
    cancel: Arc<AtomicBool>,
    result: Option<mpsc::Receiver<Outcome>>,
    thread: Option<thread::JoinHandle<()>>,
    deadline: Deadline,
    abandoned: bool,
}

impl ClipboardWorker {
    pub fn start(operation: Operation, deadline: Deadline) -> io::Result<Self> {
        if matches!(&operation, Operation::Write(text) if text.len() > MAX_TEXT)
            || matches!(&operation, Operation::WritePng(png) if png.len() > MAX_PNG)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "clipboard contents too large",
            ));
        }
        Self::spawn(deadline, move |cancel| execute(operation, deadline, cancel))
    }

    fn spawn(
        deadline: Deadline,
        job: impl FnOnce(&AtomicBool) -> Outcome + Send + 'static,
    ) -> io::Result<Self> {
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let (sender, result) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("rdx-clipboard".into())
            .spawn(move || {
                let _ = sender.send(job(&worker_cancel));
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

    /// Cancels and waits briefly; returns false when the worker had to be left running.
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

    /// Detaches the thread; it closes the clipboard itself if the blocking call returns.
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

fn execute(operation: Operation, deadline: Deadline, cancel: &AtomicBool) -> Outcome {
    match operation {
        Operation::RequestSetup => Outcome::AccessAllowed {},
        Operation::Read => with_clipboard(deadline, cancel, false, read_text),
        // The bitmap is converted once the clipboard is closed again, so a large one does
        // not keep other programs from it.
        Operation::ReadAny => match with_clipboard(deadline, cancel, false, read_any) {
            Taken::Done(outcome) => outcome,
            Taken::Bitmap(bitmap) => match dib::dib_to_png(&bitmap) {
                Some(png) if png.len() > MAX_PNG => Outcome::TooLarge {},
                Some(png) => Outcome::Png { png },
                None => Outcome::Failed {},
            },
        },
        Operation::Write(text) => {
            if text.contains('\0') {
                return Outcome::Failed {};
            }
            let units: Vec<u16> = to_crlf(&text).encode_utf16().chain(Some(0)).collect();
            with_clipboard(deadline, cancel, true, |_| write_units(&units))
        }
        Operation::WritePng(png) => {
            // A PNG the bitmap cannot be made of still goes as PNG alone.
            let bitmap = dib::png_to_dib(&png);
            with_clipboard(deadline, cancel, true, |_| {
                write_picture(&png, bitmap.as_deref())
            })
        }
    }
}

/// What a read took from the open clipboard: an outcome, or a bitmap still to convert.
enum Taken {
    Done(Outcome),
    Bitmap(Vec<u8>),
}

impl From<Outcome> for Taken {
    fn from(outcome: Outcome) -> Self {
        Self::Done(outcome)
    }
}

/// A message-only window owns clipboard writes; `SetClipboardData` fails without an owner.
struct OwnerWindow(HWND);

impl OwnerWindow {
    fn create() -> Option<Self> {
        let class: Vec<u16> = "STATIC".encode_utf16().chain(Some(0)).collect();
        // SAFETY: a predefined class name and null optional arguments create a hidden
        // message-only window owned by this thread.
        let window = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                std::ptr::null(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                std::ptr::null_mut(),
                GetModuleHandleW(std::ptr::null()),
                std::ptr::null(),
            )
        };
        (!window.is_null()).then_some(Self(window))
    }
}

impl Drop for OwnerWindow {
    fn drop(&mut self) {
        // SAFETY: the window was created by this thread and is destroyed once.
        unsafe { DestroyWindow(self.0) };
    }
}

fn with_clipboard<T: From<Outcome>>(
    deadline: Deadline,
    cancel: &AtomicBool,
    writing: bool,
    operation: impl FnOnce(&OwnerWindow) -> T,
) -> T {
    let Some(owner) = OwnerWindow::create() else {
        return Outcome::Failed {}.into();
    };
    loop {
        if cancel.load(Ordering::Acquire) {
            return Outcome::Cancelled {}.into();
        }
        if deadline.expired() {
            return Outcome::Expired {}.into();
        }
        // SAFETY: the owner window is live for this call; another process may hold the
        // clipboard, in which case this fails and is retried until the deadline.
        if unsafe {
            OpenClipboard(if writing {
                owner.0
            } else {
                std::ptr::null_mut()
            })
        } != 0
        {
            break;
        }
        thread::sleep(OPEN_RETRY);
    }
    let outcome = operation(&owner);
    // SAFETY: this thread opened the clipboard above.
    unsafe { CloseClipboard() };
    outcome
}

fn read_text(_: &OwnerWindow) -> Outcome {
    // SAFETY: the clipboard is open on this thread for the duration of the read.
    unsafe {
        if IsClipboardFormatAvailable(u32::from(CF_UNICODETEXT)) == 0 {
            return Outcome::NoText {};
        }
        let handle = GetClipboardData(u32::from(CF_UNICODETEXT));
        if handle.is_null() {
            return Outcome::Failed {};
        }
        let units = GlobalSize(handle) / 2;
        if units > MAX_UNITS + 1 {
            return Outcome::TooLarge {};
        }
        let data = GlobalLock(handle).cast::<u16>();
        if data.is_null() {
            return Outcome::Failed {};
        }
        let slice = std::slice::from_raw_parts(data, units);
        let end = slice.iter().position(|unit| *unit == 0).unwrap_or(units);
        let decoded = String::from_utf16(&slice[..end]);
        GlobalUnlock(handle);
        match decoded {
            Ok(text) => bounded(to_lf(&text)),
            Err(_) => Outcome::Failed {},
        }
    }
}

/// Text first: a picture moves only when the clipboard holds no text. A picture is read
/// from the `PNG` format where there is one, else from the bitmap Windows keeps or makes.
fn read_any(owner: &OwnerWindow) -> Taken {
    // SAFETY: the clipboard is open on this thread for the duration of the read.
    unsafe {
        if IsClipboardFormatAvailable(u32::from(CF_UNICODETEXT)) != 0 {
            return read_text(owner).into();
        }
        if let Some(format) = registered("PNG") {
            if IsClipboardFormatAvailable(format) != 0 {
                return match read_bytes(format, MAX_PNG) {
                    // A program's allocation may be longer than its picture.
                    Ok(bytes) => match dib::png_length(&bytes) {
                        Some(length) => Taken::Done(Outcome::Png {
                            png: bytes[..length].to_vec(),
                        }),
                        None => Taken::Done(Outcome::Failed {}),
                    },
                    Err(outcome) => Taken::Done(outcome),
                };
            }
        }
        for format in [CF_DIBV5, CF_DIB] {
            if IsClipboardFormatAvailable(u32::from(format)) != 0 {
                return match read_bytes(u32::from(format), MAX_DIB) {
                    Ok(bytes) => Taken::Bitmap(bytes),
                    Err(outcome) => Taken::Done(outcome),
                };
            }
        }
        Taken::Done(Outcome::NoText {})
    }
}

/// The bytes of one format of the open clipboard, at most `limit` of them.
///
/// # Safety
/// The clipboard must be open on this thread.
unsafe fn read_bytes(format: u32, limit: usize) -> Result<Vec<u8>, Outcome> {
    let handle = GetClipboardData(format);
    if handle.is_null() {
        return Err(Outcome::Failed {});
    }
    let size = GlobalSize(handle);
    if size > limit {
        return Err(Outcome::TooLarge {});
    }
    let data = GlobalLock(handle).cast::<u8>();
    if data.is_null() {
        return Err(Outcome::Failed {});
    }
    let bytes = std::slice::from_raw_parts(data, size).to_vec();
    GlobalUnlock(handle);
    Ok(bytes)
}

fn registered(name: &str) -> Option<u32> {
    let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    // SAFETY: the name is a live NUL-terminated wide string.
    let format = unsafe { RegisterClipboardFormatW(wide.as_ptr()) };
    (format != 0).then_some(format)
}

fn bounded(text: String) -> Outcome {
    if text.is_empty() {
        Outcome::NoText {}
    } else if text.len() > MAX_TEXT {
        Outcome::TooLarge {}
    } else {
        Outcome::Text { text }
    }
}

fn write_units(units: &[u16]) -> Outcome {
    let bytes: Vec<u8> = units.iter().flat_map(|unit| unit.to_le_bytes()).collect();
    // SAFETY: the clipboard is open and owned by this thread's window.
    unsafe {
        if EmptyClipboard() == 0 || !set_data(u32::from(CF_UNICODETEXT), &bytes) {
            return Outcome::Failed {};
        }
    }
    keep_from_cloud_clipboard();
    Outcome::Written {}
}

/// Writes the picture as `PNG` and, where it could be converted, as a bitmap. The write
/// fails only when neither is set.
fn write_picture(png: &[u8], bitmap: Option<&[u8]>) -> Outcome {
    // SAFETY: the clipboard is open and owned by this thread's window.
    unsafe {
        if EmptyClipboard() == 0 {
            return Outcome::Failed {};
        }
        let as_png = registered("PNG").is_some_and(|format| set_data(format, png));
        let as_bitmap = bitmap.is_some_and(|bitmap| set_data(u32::from(CF_DIB), bitmap));
        if !as_png && !as_bitmap {
            return Outcome::Failed {};
        }
    }
    keep_from_cloud_clipboard();
    Outcome::Written {}
}

/// Puts `bytes` on the open clipboard as `format`. False where it was not set.
///
/// # Safety
/// The clipboard must be open on this thread and owned by its window.
unsafe fn set_data(format: u32, bytes: &[u8]) -> bool {
    // The allocation is sized for `bytes`, and ownership passes to the system only when
    // SetClipboardData succeeds.
    let memory = GlobalAlloc(GMEM_MOVEABLE, bytes.len());
    if memory.is_null() {
        return false;
    }
    let target = GlobalLock(memory).cast::<u8>();
    if target.is_null() {
        GlobalFree(memory);
        return false;
    }
    std::ptr::copy_nonoverlapping(bytes.as_ptr(), target, bytes.len());
    GlobalUnlock(memory);
    if SetClipboardData(format, memory as HANDLE).is_null() {
        GlobalFree(memory);
        return false;
    }
    true
}

/// Asks Windows not to upload what was just written to the account's cloud clipboard
/// (`docs/clipboard.md`). The text came from the other computer, and a Mac keeps it on that
/// Mac only. It stays in the local clipboard history. The text is written whether or not
/// this is, so nothing here fails the write.
fn keep_from_cloud_clipboard() {
    let Some(format) = registered("CanUploadToCloudClipboard") else {
        return;
    };
    // SAFETY: the clipboard is open and owned by this thread's window.
    unsafe { set_data(format, &0u32.to_le_bytes()) };
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let cancel = AtomicBool::new(false);
        assert!(matches!(
            execute(Operation::Read, Deadline(0), &cancel),
            Outcome::Expired {}
        ));
        cancel.store(true, Ordering::Release);
        let later = Deadline(Deadline::now_ns() + 60_000_000_000);
        assert!(matches!(
            execute(Operation::Write("x".into()), later, &cancel),
            Outcome::Cancelled {}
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

    #[test]
    fn read_results_are_bounded_after_line_ending_conversion() {
        assert!(matches!(bounded(String::new()), Outcome::NoText {}));
        assert!(matches!(
            bounded("x".repeat(MAX_TEXT + 1)),
            Outcome::TooLarge {}
        ));
        let crlf = "a\r\n".repeat(MAX_TEXT / 2);
        assert!(matches!(bounded(to_lf(&crlf)), Outcome::Text { .. }));
    }

    #[test]
    #[ignore = "writes to the signed-in user's clipboard"]
    fn write_then_read_round_trips_text_with_lf() {
        let later = || Deadline(Deadline::now_ns() + 5_000_000_000);
        let cancel = AtomicBool::new(false);
        assert!(matches!(
            execute(Operation::Write("rdx\nclipboard".into()), later(), &cancel),
            Outcome::Written {}
        ));
        match execute(Operation::Read, later(), &cancel) {
            Outcome::Text { text } => assert_eq!(text, "rdx\nclipboard"),
            _ => panic!("expected text"),
        }
    }

    /// The value Windows reads from a registered format of the open clipboard, as a DWORD,
    /// or None where the format is not there.
    fn flag(name: &str) -> Option<u32> {
        let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        // SAFETY: the clipboard is open on this thread while the format is read, and the
        // memory is read only within its locked size.
        unsafe {
            let format = RegisterClipboardFormatW(wide.as_ptr());
            assert_ne!(format, 0, "{name} was not registered");
            if IsClipboardFormatAvailable(format) == 0 {
                return None;
            }
            let handle = GetClipboardData(format);
            assert!(!handle.is_null() && GlobalSize(handle) >= 4, "{name}");
            let data = GlobalLock(handle).cast::<u32>();
            assert!(!data.is_null(), "{name}");
            let value = data.read_unaligned();
            GlobalUnlock(handle);
            Some(value)
        }
    }

    /// Remote text stays on this computer, as a Mac keeps it on the current host only: a
    /// write asks Windows not to upload it to the account's cloud clipboard, and leaves it
    /// in the local clipboard history, which a Mac has no counterpart to forbid.
    #[test]
    #[ignore = "writes to the signed-in user's clipboard"]
    fn a_write_is_kept_from_the_cloud_clipboard_and_not_from_local_history() {
        let later = || Deadline(Deadline::now_ns() + 5_000_000_000);
        let cancel = AtomicBool::new(false);
        assert!(matches!(
            execute(Operation::Write("rdx".into()), later(), &cancel),
            Outcome::Written {}
        ));
        let mut flags = None;
        let read = with_clipboard(later(), &cancel, false, |_| {
            let upload = flag("CanUploadToCloudClipboard");
            let history = flag("CanIncludeInClipboardHistory");
            flags = Some((upload, history));
            Outcome::NoText {}
        });
        assert!(matches!(read, Outcome::NoText {}));
        assert_eq!(flags, Some((Some(0), None)));
    }
}
