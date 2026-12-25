//! A small append-only diagnostics log of the session window's keyboard path.
//!
//! It exists to answer one question from a machine we cannot watch: did the low-level hook go
//! on, did raw input arrive, and where did the keys go. It records states and counts only.
//! Which key was pressed (a scan code, a virtual key, a character) is never written: the file
//! would be a keylogger.

use std::cell::RefCell;
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write as _};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::input::hook::{HookInputs, HookStep};
use crate::input::win::hook_stats;

/// The file restarts empty when it would grow past this.
const MAX_BYTES: u64 = 1024 * 1024;
/// How often a changed set of counts is written.
const COUNTERS_EVERY: Duration = Duration::from_secs(5);
/// Where the log is, under the channel's directory.
const FILE_NAME: &str = "app-keys.log";

/// The counts the log keeps, each a number of keys and nothing about which.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counters {
    /// Keyboard records raw input delivered.
    pub raw_events: u64,
    /// Raw records that arrived while the hook was held, when raw input is off: records
    /// queued before it went off, or a registration that came back.
    pub raw_while_hooked: u64,
    /// Keys handed to the core.
    pub forwarded: u64,
    /// Keys the key tracker kept for the shell.
    pub swallowed: u64,
    /// Keys the hook posted to the window.
    pub hook_messages: u64,
    /// Keys that arrived while there was no session.
    pub without_session: u64,
    /// Calls of the low-level hook procedure.
    pub hook_calls: u64,
    /// Calls for a key the hook forwards.
    pub hook_matched: u64,
    /// Forwarded keys the procedure posted to the window.
    pub hook_posted: u64,
    /// Forwarded keys the post refused.
    pub hook_post_failed: u64,
    /// The longest the window spent on one message since the last line, in milliseconds.
    pub max_handle_ms: u64,
    /// The longest one pass of the thread's message loop took since the last line, in
    /// milliseconds ([`dispatched`]).
    pub max_dispatch_ms: u64,
}

impl Counters {
    /// Whether a line is due: any count changed. The longest handling and dispatch are left
    /// out, as they start over after each line and would otherwise ask for one every time.
    fn differs_from(&self, other: &Counters) -> bool {
        let without_latency = |counters: &Counters| Counters {
            max_handle_ms: 0,
            max_dispatch_ms: 0,
            ..*counters
        };
        without_latency(self) != without_latency(other)
    }
}

/// The line of counts.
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

/// The longest pass of the message loop since a counters line last took it, in milliseconds.
/// One loop serves every window of the thread, so it is the thread's, not a window's.
static MAX_DISPATCH_MS: AtomicU64 = AtomicU64::new(0);

/// How long one pass of the thread's message loop took, from GetMessageW returning to its next
/// call: the whole dispatch of a message, the chrome's wake-up after it and any other window's
/// message included. It is the time the thread pumped nothing. A pass that runs a modal loop
/// of the system (a window being dragged, a menu) counts as long although that loop pumps.
pub fn dispatched(took: Duration) {
    let ms = u64::try_from(took.as_millis()).unwrap_or(u64::MAX);
    MAX_DISPATCH_MS.fetch_max(ms, Ordering::Relaxed);
}

/// The line for a pass of `settle_hook` whose inputs changed: each input, the step decided,
/// and for an install how it ended (`Err` holds the system's error code).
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

/// A line for one change of state: a name and a word or number for it.
pub fn event_line(at_ms: u64, name: &str, value: &str) -> String {
    format!("{at_ms} {name} {value}")
}

/// What a count is of.
#[derive(Clone, Copy, Debug)]
pub enum Count {
    RawEvent,
    RawWhileHooked,
    Forwarded,
    Swallowed,
    HookMessage,
    WithoutSession,
}

struct Inner {
    file: Option<BufWriter<File>>,
    path: PathBuf,
    written: u64,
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

    /// Adds a line, restarting the file when it is full. A file that cannot be written is
    /// given up: the log is a courtesy and never costs the window anything.
    fn append(&mut self, line: &str, is_flushed: bool) {
        if self.written >= MAX_BYTES {
            self.file = File::create(&self.path).ok().map(BufWriter::new);
            self.written = 0;
        }
        let Some(file) = self.file.as_mut() else {
            return;
        };
        let wrote =
            writeln!(file, "{line}").and_then(|()| if is_flushed { file.flush() } else { Ok(()) });
        match wrote {
            Ok(()) => self.written += line.len() as u64 + 1,
            Err(_) => self.file = None,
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
        self.append(&line, true);
        self.last_written = self.counters;
        self.counters.max_handle_ms = 0;
        self.last_counters_at = Instant::now();
    }
}

/// The window's key log. Every method takes `&self`: the window keeps it in a field.
pub struct KeyLog(RefCell<Inner>);

impl KeyLog {
    /// Opens the log beside the settings, in `<root>/logs`. A window with no settings root
    /// (a run with its own state directory) keeps no log.
    pub fn open(settings_root: Option<&str>) -> KeyLog {
        let path = settings_root.map(|root| PathBuf::from(root).join("logs").join(FILE_NAME));
        let opened = path.as_ref().and_then(|path| {
            fs::create_dir_all(path.parent()?).ok()?;
            let size = fs::metadata(path).map_or(0, |meta| meta.len());
            if size > MAX_BYTES {
                return File::create(path).ok().map(|file| (file, 0));
            }
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .ok()?;
            Some((file, size))
        });
        let now = Instant::now();
        let (file, written) = match opened {
            Some((file, size)) => (Some(BufWriter::new(file)), size),
            None => (None, 0),
        };
        let log = KeyLog(RefCell::new(Inner {
            file,
            path: path.unwrap_or_default(),
            written,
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
        inner.append(&line, true);
    }

    /// How registering for raw keyboard records ended; `Err` holds the system's error code.
    pub fn raw_registration(&self, outcome: Result<(), i32>) {
        self.outcome("raw_keyboard_registration", outcome);
    }

    /// How ending the raw keyboard records for the hook's time ended.
    pub fn raw_removal(&self, outcome: Result<(), i32>) {
        self.outcome("raw_keyboard_removal", outcome);
    }

    fn outcome(&self, name: &str, outcome: Result<(), i32>) {
        match outcome {
            Ok(()) => self.event(name, "ok"),
            Err(code) => self.event(name, &format!("err({code:#010x})")),
        }
    }

    /// A pass of `settle_hook`. Written only when an input changed since the last one
    /// written, or when the pass did something.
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
        inner.append(&line, true);
    }

    /// How long the window spent on one message; the longest is kept for the next line.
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

    /// Writes the counts when they changed and it has been a while. Cheap enough for every
    /// message of the window.
    pub fn tick(&self) {
        let mut inner = self.0.borrow_mut();
        if inner.last_counters_at.elapsed() >= COUNTERS_EVERY {
            inner.write_counters();
            inner.last_counters_at = Instant::now();
        }
    }

    /// The window closed: the last counts, and everything written out.
    pub fn close(&self) {
        let mut inner = self.0.borrow_mut();
        inner.write_counters();
        let line = event_line(inner.at_ms(), "window", "closed");
        inner.append(&line, true);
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
