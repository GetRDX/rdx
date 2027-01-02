//! A small append-only diagnostics log of the session window's keyboard path.
//!
//! It exists to answer one question from a machine we cannot watch: did the low-level hook go
//! on, did raw input arrive, and where did the keys go. It records states and counts only.
//! Which key was pressed (a scan code, a virtual key, a character) is never written: the file
//! would be a keylogger.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write as _};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::input::hook::{HookInputs, HookStep};
use crate::input::win::hook_stats;

const MAX_BYTES: u64 = 1024 * 1024;
const COUNTERS_EVERY: Duration = Duration::from_secs(5);
const FILE_NAME: &str = "app-keys.log";
const QUEUE_CAPACITY: usize = 256;
const FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counters {
    pub raw_events: u64,
    pub raw_while_hooked: u64,
    pub forwarded: u64,
    pub swallowed: u64,
    pub hook_messages: u64,
    pub without_session: u64,
    pub hook_calls: u64,
    pub hook_matched: u64,
    pub hook_posted: u64,
    pub hook_post_failed: u64,
    pub max_handle_ms: u64,
    pub max_dispatch_ms: u64,
}

impl Counters {
    fn differs_from(&self, other: &Counters) -> bool {
        let without_latency = |counters: &Counters| Counters {
            max_handle_ms: 0,
            max_dispatch_ms: 0,
            ..*counters
        };
        without_latency(self) != without_latency(other)
    }
}

pub fn counters_line(at_ms: u64, counters: &Counters) -> String {
    format!(
        "{at_ms} counters raw={} raw_while_hooked={} forwarded={} swallowed={} hook_msgs={} \
         no_session={} hook_calls={} hook_matched={} hook_posted={} hook_post_failed={} \
         max_handle_ms={} max_dispatch_ms={}",
        counters.raw_events,
        counters.raw_while_hooked,
        counters.forwarded,
        counters.swallowed,
        counters.hook_messages,
        counters.without_session,
        counters.hook_calls,
        counters.hook_matched,
        counters.hook_posted,
        counters.hook_post_failed,
        counters.max_handle_ms,
        counters.max_dispatch_ms,
    )
}

static MAX_DISPATCH_MS: AtomicU64 = AtomicU64::new(0);

pub fn dispatched(took: Duration) {
    let ms = u64::try_from(took.as_millis()).unwrap_or(u64::MAX);
    MAX_DISPATCH_MS.fetch_max(ms, Ordering::Relaxed);
}

pub fn inputs_line(
    at_ms: u64,
    inputs: &HookInputs,
    step: Option<HookStep>,
    install: Option<Result<(), i32>>,
) -> String {
    let step_word = match step {
        None => "none",
        Some(HookStep::Install) => "install",
        Some(HookStep::Remove) => "remove",
    };
    let mut line = format!(
        "{at_ms} settle enabled={} fullscreen={} foreground={} minimised={} focus={} held={:?} \
         live={} step={step_word}",
        u8::from(inputs.is_enabled),
        u8::from(inputs.is_fullscreen),
        u8::from(inputs.is_foreground),
        u8::from(inputs.is_minimised),
        u8::from(inputs.has_focus),
        inputs.held,
        u8::from(inputs.is_session_live),
    );
    match install {
        None => {}
        Some(Ok(())) => line.push_str(" install=ok"),
        Some(Err(code)) => line.push_str(&format!(" install=err({code:#010x})")),
    }
    line
}

pub fn event_line(at_ms: u64, name: &str, value: &str) -> String {
    format!("{at_ms} {name} {value}")
}

#[derive(Clone, Copy, Debug)]
pub enum Count {
    RawEvent,
    RawWhileHooked,
    Forwarded,
    Swallowed,
    HookMessage,
    WithoutSession,
}

struct QueueState {
    lines: VecDeque<String>,
    flush_requested: u64,
    flush_completed: u64,
    closed: bool,
}

struct Writer {
    shared: Arc<(Mutex<QueueState>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl Writer {
    fn spawn(path: PathBuf, file: File, written: u64) -> Option<Self> {
        let shared = Arc::new((
            Mutex::new(QueueState {
                lines: VecDeque::with_capacity(QUEUE_CAPACITY),
                flush_requested: 0,
                flush_completed: 0,
                closed: false,
            }),
            Condvar::new(),
        ));
        let worker_shared = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("rdx-key-log".into())
            .spawn(move || writer_loop(path, BufWriter::new(file), written, worker_shared))
            .ok()?;
        Some(Self {
            shared,
            thread: Some(thread),
        })
    }

    fn push(&self, line: String) {
        let (lock, cv) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        if state.closed {
            return;
        }
        while state.lines.len() >= QUEUE_CAPACITY {
            state.lines.pop_front();
        }
        state.lines.push_back(line);
        cv.notify_one();
    }

    fn flush(&self) {
        let (lock, cv) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        if state.closed {
            return;
        }
        state.flush_requested = state.flush_requested.saturating_add(1);
        let target = state.flush_requested;
        cv.notify_all();
        let deadline = Instant::now() + FLUSH_TIMEOUT;
        while state.flush_completed < target && !state.closed {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let (next, timed_out) = cv
                .wait_timeout(state, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            state = next;
            if timed_out.timed_out() {
                break;
            }
        }
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        let (lock, cv) = &*self.shared;
        {
            let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
            state.closed = true;
            cv.notify_all();
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn writer_loop(
    path: PathBuf,
    mut file: BufWriter<File>,
    mut written: u64,
    shared: Arc<(Mutex<QueueState>, Condvar)>,
) {
    let (lock, cv) = &*shared;
    let mut batch = Vec::new();
    loop {
        let (target_flush, is_closed) = {
            let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
            while state.lines.is_empty()
                && state.flush_completed >= state.flush_requested
                && !state.closed
            {
                state = cv.wait(state).unwrap_or_else(PoisonError::into_inner);
            }
            batch.extend(state.lines.drain(..));
            (state.flush_requested, state.closed)
        };
        let mut failed = false;
        for line in batch.drain(..) {
            if written >= MAX_BYTES {
                match File::create(&path) {
                    Ok(fresh) => {
                        file = BufWriter::new(fresh);
                        written = 0;
                    }
                    Err(_) => {
                        failed = true;
                        break;
                    }
                }
            }
            if writeln!(file, "{line}").is_err() {
                failed = true;
                break;
            }
            written += line.len() as u64 + 1;
        }
        if !failed && file.flush().is_err() {
            failed = true;
        }
        let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        if failed {
            state.closed = true;
            state.lines.clear();
            cv.notify_all();
            break;
        }
        if target_flush > state.flush_completed {
            state.flush_completed = target_flush;
            cv.notify_all();
        }
        if is_closed && state.lines.is_empty() {
            break;
        }
    }
}

struct Inner {
    writer: Option<Writer>,
    started: Instant,
    counters: Counters,
    last_written: Counters,
    last_counters_at: Instant,
    last_inputs: Option<HookInputs>,
}

impl Inner {
    fn at_ms(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn append(&mut self, line: String) {
        if let Some(writer) = self.writer.as_ref() {
            writer.push(line);
        }
    }

    fn write_counters(&mut self) {
        let stats = hook_stats();
        self.counters.hook_calls = stats.calls;
        self.counters.hook_matched = stats.matched;
        self.counters.hook_posted = stats.posted;
        self.counters.hook_post_failed = stats.post_failed;
        if !self.counters.differs_from(&self.last_written) {
            return;
        }
        self.counters.max_dispatch_ms = MAX_DISPATCH_MS.swap(0, Ordering::Relaxed);
        let line = counters_line(self.at_ms(), &self.counters);
        self.append(line);
        self.last_written = self.counters;
        self.counters.max_handle_ms = 0;
        self.last_counters_at = Instant::now();
    }
}

pub struct KeyLog(RefCell<Inner>);

impl KeyLog {
    pub fn open(settings_root: Option<&str>) -> KeyLog {
        let path = settings_root.map(|root| PathBuf::from(root).join("logs").join(FILE_NAME));
        let opened = path.and_then(|path| {
            fs::create_dir_all(path.parent()?).ok()?;
            let size = fs::metadata(&path).map_or(0, |meta| meta.len());
            if size > MAX_BYTES {
                return File::create(&path).ok().map(|file| (path, file, 0));
            }
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .ok()?;
            Some((path, file, size))
        });
        let now = Instant::now();
        let writer = opened.and_then(|(path, file, size)| Writer::spawn(path, file, size));
        let log = KeyLog(RefCell::new(Inner {
            writer,
            started: now,
            counters: Counters::default(),
            last_written: Counters::default(),
            last_counters_at: now,
            last_inputs: None,
        }));
        log.event("window", "opened");
        log
    }

    pub fn event(&self, name: &str, value: &str) {
        let mut inner = self.0.borrow_mut();
        let line = event_line(inner.at_ms(), name, value);
        inner.append(line);
    }

    pub fn raw_registration(&self, outcome: Result<(), i32>) {
        self.outcome("raw_keyboard_registration", outcome);
    }

    pub fn raw_removal(&self, outcome: Result<(), i32>) {
        self.outcome("raw_keyboard_removal", outcome);
    }

    fn outcome(&self, name: &str, outcome: Result<(), i32>) {
        match outcome {
            Ok(()) => self.event(name, "ok"),
            Err(code) => self.event(name, &format!("err({code:#010x})")),
        }
    }

    pub fn settle(
        &self,
        inputs: HookInputs,
        step: Option<HookStep>,
        install: Option<Result<(), i32>>,
    ) {
        let mut inner = self.0.borrow_mut();
        if inner.last_inputs == Some(inputs) && step.is_none() {
            return;
        }
        inner.last_inputs = Some(inputs);
        let line = inputs_line(inner.at_ms(), &inputs, step, install);
        inner.append(line);
    }

    pub fn handled(&self, took: Duration) {
        let ms = u64::try_from(took.as_millis()).unwrap_or(u64::MAX);
        let counters = &mut self.0.borrow_mut().counters;
        counters.max_handle_ms = counters.max_handle_ms.max(ms);
    }

    pub fn count(&self, what: Count) {
        let counters = &mut self.0.borrow_mut().counters;
        let slot = match what {
            Count::RawEvent => &mut counters.raw_events,
            Count::RawWhileHooked => &mut counters.raw_while_hooked,
            Count::Forwarded => &mut counters.forwarded,
            Count::Swallowed => &mut counters.swallowed,
            Count::HookMessage => &mut counters.hook_messages,
            Count::WithoutSession => &mut counters.without_session,
        };
        *slot += 1;
    }

    pub fn tick(&self) {
        let mut inner = self.0.borrow_mut();
        if inner.last_counters_at.elapsed() >= COUNTERS_EVERY {
            inner.write_counters();
            inner.last_counters_at = Instant::now();
        }
    }

    pub fn close(&self) {
        let mut inner = self.0.borrow_mut();
        inner.write_counters();
        let line = event_line(inner.at_ms(), "window", "closed");
        inner.append(line);
        if let Some(writer) = inner.writer.as_ref() {
            writer.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::cursor::Held;

    fn inputs() -> HookInputs {
        HookInputs {
            is_enabled: true,
            is_fullscreen: true,
            is_foreground: false,
            is_minimised: false,
            has_focus: true,
            held: Held::Controlling,
            is_session_live: true,
        }
    }

    #[test]
    fn the_counters_line_has_every_count_and_only_labels_and_numbers() {
        let counters = Counters {
            raw_events: 11,
            raw_while_hooked: 2,
            forwarded: 7,
            swallowed: 3,
            hook_messages: 0,
            without_session: 1,
            hook_calls: 9,
            hook_matched: 4,
            hook_posted: 3,
            hook_post_failed: 1,
            max_handle_ms: 250,
            max_dispatch_ms: 2400,
        };
        let line = counters_line(1234, &counters);
        let mut words = line.split_whitespace();
        assert_eq!(words.next(), Some("1234"));
        assert_eq!(words.next(), Some("counters"));
        let pairs: Vec<(&str, &str)> = words.map(|w| w.split_once('=').unwrap()).collect();
        assert_eq!(
            pairs,
            [
                ("raw", "11"),
                ("raw_while_hooked", "2"),
                ("forwarded", "7"),
                ("swallowed", "3"),
                ("hook_msgs", "0"),
                ("no_session", "1"),
                ("hook_calls", "9"),
                ("hook_matched", "4"),
                ("hook_posted", "3"),
                ("hook_post_failed", "1"),
                ("max_handle_ms", "250"),
                ("max_dispatch_ms", "2400"),
            ]
        );
        assert!(!line.contains('\n'));
    }

    #[test]
    fn the_inputs_line_names_each_input_the_step_and_the_install_outcome() {
        let installed = inputs_line(5, &inputs(), Some(HookStep::Install), Some(Ok(())));
        assert_eq!(
            installed,
            "5 settle enabled=1 fullscreen=1 foreground=0 minimised=0 focus=1 held=Controlling \
             live=1 step=install install=ok"
        );
        let refused = inputs_line(
            6,
            &inputs(),
            Some(HookStep::Install),
            Some(Err(-2147024891)),
        );
        assert!(
            refused.ends_with("step=install install=err(0x80070005)"),
            "{refused}"
        );
        let idle = inputs_line(7, &inputs(), None, None);
        assert!(idle.ends_with("step=none"), "{idle}");
        let removed = inputs_line(8, &inputs(), Some(HookStep::Remove), None);
        assert!(removed.ends_with("step=remove"), "{removed}");
    }

    #[test]
    fn the_longest_handling_or_dispatch_is_not_a_change_that_asks_for_a_line() {
        let quiet = Counters::default();
        let slow = Counters {
            max_handle_ms: 900,
            ..Counters::default()
        };
        assert!(!quiet.differs_from(&slow));
        let stalled = Counters {
            max_dispatch_ms: 2400,
            ..Counters::default()
        };
        assert!(!quiet.differs_from(&stalled));
        let called = Counters {
            hook_calls: 1,
            ..Counters::default()
        };
        assert!(quiet.differs_from(&called));
    }

    /// The loop's longest pass reaches the next counters line written and then starts over, so
    /// a stall shows in the line of the five seconds it happened in. The only test of the
    /// process-wide maximum, which no other test feeds.
    #[test]
    fn the_longest_dispatch_is_written_once_and_starts_over() {
        let root = std::env::temp_dir().join(format!("rdx-key-log-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let log = KeyLog::open(root.to_str());
        log.count(Count::Forwarded);
        dispatched(Duration::from_millis(1200));
        dispatched(Duration::from_millis(300));
        log.close();
        log.count(Count::Forwarded);
        dispatched(Duration::from_millis(40));
        log.close();
        let text = fs::read_to_string(root.join("logs").join(FILE_NAME)).unwrap();
        let _ = fs::remove_dir_all(&root);
        let stalls: Vec<&str> = text
            .lines()
            .filter(|line| line.contains(" counters "))
            .filter_map(|line| line.split_whitespace().last())
            .collect();
        assert_eq!(stalls, ["max_dispatch_ms=1200", "max_dispatch_ms=40"]);
    }

    #[test]
    fn an_event_line_is_a_timestamp_a_name_and_a_value() {
        assert_eq!(event_line(42, "fullscreen", "on"), "42 fullscreen on");
    }
}
