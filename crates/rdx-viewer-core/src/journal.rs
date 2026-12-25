//! The journals of the `development` feature: `session-journal-<run_id>.jsonl` and
//! `latency-probe-<run_id>.jsonl` (the standalone Direct session design, "Observability").
//!
//! Both are append-only files of numbered JSON lines in the viewer's private runtime
//! directory, created mode 0600 and never over a file or link that is there. Every record
//! has the envelope the Electron viewer's journals have: `schema_version` 1, `run_id`,
//! `sequence`, `observed_at_ms` and `kind`. A record is written by a thread of the journal's
//! own from a bounded queue: a producer on the receive thread never waits, and a record that
//! finds the queue full is dropped and counted, so the journal's `journal_closed` says how
//! many were lost. Sequence numbers are given at the write, so what was dropped leaves no
//! gap.
//!
//! The writer checks, before each record, that its descriptor still names the file it
//! created, at the size it wrote, with mode 0600 and one link; a file that was changed ends
//! the journal. It stops at a size or record limit, keeping room for the closing record, and
//! when the run's time is up.
//!
//! A record never holds an address, a name, a key or anything of real input. That is the
//! callers' rule (their records are fixed shapes of numbers and reason names); the limits
//! below only keep a record small.

use crate::request::Directory;
use serde_json::{json, Map, Value};
use std::collections::VecDeque;
use std::fs::File;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// What a journal is held to.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    pub max_record_bytes: usize,
    pub max_bytes: u64,
    pub max_records: u64,
    pub queue: usize,
}

/// The session journal: records of at most 512 bytes, 64 MiB.
pub(crate) const SESSION: Limits = Limits {
    max_record_bytes: 512,
    max_bytes: 64 * 1024 * 1024,
    max_records: u64::MAX,
    queue: 1024,
};

/// The probe journal, with the Electron viewer's bounds for it.
pub(crate) const PROBE: Limits = Limits {
    max_record_bytes: 8192,
    max_bytes: 4 * 1024 * 1024,
    max_records: 1100,
    queue: 256,
};

/// Kept free of the limit for the closing record.
const CLOSING_ROOM: u64 = 1024;

enum Message {
    Record(&'static str, Map<String, Value>),
    Close(&'static str),
}

/// A bounded queue whose producers never wait.
struct Queue {
    items: Mutex<VecDeque<Message>>,
    ready: Condvar,
    capacity: usize,
    dropped: AtomicU64,
}

/// A mutex's contents, whether or not a thread panicked holding it.
pub(crate) fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Queue {
    fn new(capacity: usize) -> Self {
        Self {
            items: Mutex::new(VecDeque::new()),
            ready: Condvar::new(),
            capacity,
            dropped: AtomicU64::new(0),
        }
    }

    /// False, and counted, when the queue is full. A closing message always fits.
    fn push(&self, message: Message) -> bool {
        let mut items = locked(&self.items);
        if items.len() >= self.capacity && matches!(message, Message::Record(..)) {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        items.push_back(message);
        self.ready.notify_one();
        true
    }

    /// The next message, or None once `until` passed.
    fn pop(&self, until: Instant) -> Option<Message> {
        let mut items = locked(&self.items);
        loop {
            if let Some(message) = items.pop_front() {
                return Some(message);
            }
            let wait = until.checked_duration_since(Instant::now())?;
            items = self
                .ready
                .wait_timeout(items, wait)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

/// One open journal. Dropping it closes it.
pub(crate) struct Journal {
    queue: Arc<Queue>,
    writer: Mutex<Option<JoinHandle<()>>>,
}

impl Journal {
    /// Creates `<prefix><run_id>.jsonl` in `directory` and starts its writer, which writes
    /// `journal_started` with the fields `started` and stops on its own after `duration`.
    /// None where the file cannot be created.
    pub(crate) fn create(
        directory: &Directory,
        prefix: &str,
        run_id: &str,
        duration: Duration,
        limits: Limits,
        started: Value,
    ) -> Option<Self> {
        let file = directory.create(&format!("{prefix}{run_id}.jsonl"))?;
        let queue = Arc::new(Queue::new(limits.queue));
        let writer = Writer {
            identity: file.metadata().ok()?,
            file,
            run_id: run_id.to_owned(),
            started: Instant::now(),
            sequence: 0,
            bytes: 0,
            limits,
            queue: queue.clone(),
            first_fields: Some(started),
        };
        let until = Instant::now() + duration;
        let thread = std::thread::Builder::new()
            .name("rdx-viewer-journal".into())
            .spawn(move || writer.run(until))
            .ok()?;
        Some(Self {
            queue,
            writer: Mutex::new(Some(thread)),
        })
    }

    /// Queues a record without waiting. False when it was dropped.
    pub(crate) fn record(&self, kind: &'static str, fields: Value) -> bool {
        let fields = match fields {
            Value::Object(fields) => fields,
            _ => Map::new(),
        };
        self.queue.push(Message::Record(kind, fields))
    }

    /// Counts a record that was held back before it got to the queue.
    pub(crate) fn note_dropped(&self) {
        self.queue.dropped.fetch_add(1, Ordering::Relaxed);
    }

    /// Closes the journal with `reason` once what is queued was written. It does not wait:
    /// a session's thread must not wait for a disk.
    pub(crate) fn close(&self, reason: &'static str) {
        self.queue.push(Message::Close(reason));
    }

    /// [`Self::close`], and waits until the closing record is written.
    pub(crate) fn finish(&self, reason: &'static str) {
        self.close(reason);
        if let Some(writer) = locked(&self.writer).take() {
            let _ = writer.join();
        }
    }
}

impl Journal {
    /// [`Self::finish`], waiting no later than `until`. False when the writer was not done by
    /// then; it goes on, and a later [`Self::finish`] still waits for it.
    pub(crate) fn finish_until(&self, reason: &'static str, until: Instant) -> bool {
        self.close(reason);
        let Some(writer) = locked(&self.writer).take() else {
            return true;
        };
        while !writer.is_finished() {
            if Instant::now() >= until {
                *locked(&self.writer) = Some(writer);
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let _ = writer.join();
        true
    }
}

impl Drop for Journal {
    fn drop(&mut self) {
        self.finish("session_over");
    }
}

struct Writer {
    file: File,
    identity: std::fs::Metadata,
    run_id: String,
    started: Instant,
    sequence: u64,
    bytes: u64,
    limits: Limits,
    queue: Arc<Queue>,
    /// The fields of `journal_started`, until it is written.
    first_fields: Option<Value>,
}

impl Writer {
    fn run(mut self, until: Instant) {
        let started = match self.first_fields.take() {
            Some(Value::Object(fields)) => fields,
            _ => Map::new(),
        };
        self.record("journal_started", started);
        loop {
            let Some(message) = self.queue.pop(until) else {
                self.close("expired");
                return;
            };
            match message {
                Message::Close(reason) => {
                    self.close(reason);
                    return;
                }
                Message::Record(kind, fields) => {
                    if !self.record(kind, fields) {
                        return;
                    }
                }
            }
        }
    }

    /// False when the journal ended.
    fn record(&mut self, kind: &'static str, fields: Map<String, Value>) -> bool {
        let Some(line) = self.line(kind, fields) else {
            return false;
        };
        if line.len() > self.limits.max_record_bytes {
            self.queue.dropped.fetch_add(1, Ordering::Relaxed);
            return true;
        }
        let is_full = self.sequence + 1 >= self.limits.max_records
            || self.bytes + line.len() as u64 + CLOSING_ROOM > self.limits.max_bytes;
        if is_full {
            self.close("capacity");
            return false;
        }
        self.append(&line)
    }

    fn close(&mut self, reason: &'static str) {
        let dropped = self.queue.dropped.load(Ordering::Relaxed);
        let mut fields = Map::new();
        fields.insert("reason".into(), reason.into());
        fields.insert("dropped".into(), dropped.into());
        if let Some(line) = self.line("journal_closed", fields) {
            self.append(&line);
        }
    }

    /// The next record as a line, numbered. None when the file is not the one this journal
    /// created, as it was left.
    fn line(&mut self, kind: &'static str, fields: Map<String, Value>) -> Option<Vec<u8>> {
        let info = self.file.metadata().ok()?;
        let is_ours = info.dev() == self.identity.dev()
            && info.ino() == self.identity.ino()
            && info.len() == self.bytes
            && info.mode() & 0o777 == 0o600
            && info.nlink() == 1;
        if !is_ours {
            return None;
        }
        let mut record = Map::new();
        record.insert("schema_version".into(), 1.into());
        record.insert("run_id".into(), self.run_id.clone().into());
        record.insert("sequence".into(), (self.sequence + 1).into());
        let observed = self.started.elapsed().as_secs_f64() * 1000.0;
        record.insert(
            "observed_at_ms".into(),
            json!((observed * 1000.0).round() / 1000.0),
        );
        record.insert("kind".into(), kind.into());
        record.extend(fields);
        let mut line = serde_json::to_vec(&Value::Object(record)).ok()?;
        line.push(b'\n');
        Some(line)
    }

    fn append(&mut self, line: &[u8]) -> bool {
        if self.file.write_all(line).is_err() {
            return false;
        }
        self.sequence += 1;
        self.bytes += line.len() as u64;
        true
    }
}

/// The session journal's `quality` record of a QUALITY_STATE (the quality controls'
/// "Stats and reasons"): numbers, and the words of the state's enums with `_` for a space.
/// A flag is 0 or 1, and a set of flags the bits the wire gives them.
pub(crate) fn quality_record(state: &rdx_input::quality::State) -> Value {
    use rdx_input::quality::SoundPoint;
    use rdx_words::quality::{change_word, condition_word, reason_word};
    let word = |text: &str| text.replace(' ', "_");
    let bits = |flags: [bool; 3]| {
        let set = flags.iter().enumerate().filter(|(_, is_set)| **is_set);
        set.map(|(at, _)| 1u8 << at).sum::<u8>()
    };
    let sound = state.sound.map(|point| match point {
        SoundPoint::Full => "full",
        SoundPoint::Reduced => "reduced",
        SoundPoint::Paused => "paused",
    });
    json!({
        "serial": state.serial,
        "manual": u8::from(state.manual),
        "clamped": bits([state.size_clamped, state.fps_clamped, state.bitrate_clamped]),
        "size_pending": u8::from(state.size_change_pending),
        "sound": sound,
        "native": [state.native_width, state.native_height],
        "capture": [state.capture_width, state.capture_height],
        "fps_cap": state.fps_cap,
        "max_qp": state.max_qp,
        "target_kbps": state.target_bitrate_kbps,
        "ceiling_kbps": state.ceiling_kbps,
        "fec_percent": state.fec_percent,
        "condition": word(condition_word(state.condition.wire())),
        "change": word(change_word(state.last_change.wire())),
        "reason": word(reason_word(state.last_reason.wire())),
        "age_ms": state.last_change_age_ms,
        "floor": state.floor_long_edge,
        "fps_bound": state.fps_bound,
        "live": bits([state.live_size, state.live_max_qp, state.live_fps]),
    })
}

/// The session journal's `display` record of a picture of the host's once it was shown (the
/// display-switch design, "Stats and journal"): the display's id, the reason's word, its
/// pixels and, for a switch this viewer asked for, the milliseconds from the choice to the
/// first frame shown. Numbers and fixed words alone: a display has no name on the wire.
pub(crate) fn display_record(picture: &crate::displays::Picture, switch_ms: Option<u64>) -> Value {
    let mut record = json!({
        "display": picture.display,
        "reason": crate::displays::reason_word(picture.reason),
        "pixels": picture.pixels.map(|(width, height)| [width, height]),
    });
    if let Some(switch_ms) = switch_ms {
        record["switch_ms"] = json!(switch_ms);
    }
    record
}

/// The session journal's `audio` record: where the session's sound stands, by its word.
pub(crate) fn audio_record(state: crate::facade::AudioState) -> Value {
    json!({"state": crate::audio::word(state)})
}

/// The session journal's `mic` record: where viewer-to-host microphone forwarding stands, by its
/// fixed word (never audio samples or device names).
pub(crate) fn mic_record(state: crate::facade::MicUiState) -> Value {
    json!({"state": crate::mic::word(state)})
}

/// The session journal's `audio_stats` record: the sound's numbers of `SessionStats` (the
/// Direct audio design, §7), null where one is unknown. Counts and times only, nothing of
/// the sound: the names are the fields' without `audio_`, `target_us` and `current_us` are
/// the buffer's delays, `playout_us` with `playout_error_us` capture to playout and
/// `offset_us` the offset to the picture.
pub(crate) fn audio_stats_record(stats: &crate::facade::SessionStats) -> Value {
    use crate::facade::SoundPoint;
    let point = stats.audio_point.map(|point| match point {
        SoundPoint::Full => "full",
        SoundPoint::Reduced => "reduced",
        SoundPoint::Paused => "paused",
    });
    json!({
        "packets": stats.audio_packets_received,
        "lost": stats.audio_packets_lost,
        "recovered": stats.audio_packets_recovered,
        "late": stats.audio_packets_late,
        "concealed_ms": stats.audio_concealed_ms,
        "underruns": stats.audio_underruns,
        "slips": stats.audio_slips,
        "target_us": stats.audio_target_delay_us,
        "current_us": stats.audio_current_delay_us,
        "playout_us": stats.audio_capture_to_playout_us,
        "playout_error_us": stats.audio_capture_to_playout_clock_error_us,
        "offset_us": stats.audio_video_offset_us,
        "bitrate_bps": stats.audio_bitrate_received_bps,
        "point": point,
    })
}

#[cfg(test)]
mod tests;
