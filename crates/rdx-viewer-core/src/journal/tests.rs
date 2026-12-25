use super::*;
use crate::testdir::Scratch;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

const RUN: &str = "0123456789abcdef0123456789abcdef";

impl Scratch {
    fn file(&self) -> PathBuf {
        self.0.join(format!("test-{RUN}.jsonl"))
    }

    fn lines(&self) -> Vec<Value> {
        let text = std::fs::read_to_string(self.file()).unwrap();
        text.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn journal(&self, duration: Duration, limits: Limits) -> Journal {
        let started = json!({"a": 1});
        Journal::create(&self.directory(), "test-", RUN, duration, limits, started).unwrap()
    }
}

const ROOMY: Limits = Limits {
    max_record_bytes: 512,
    max_bytes: 1 << 20,
    max_records: 1000,
    queue: 64,
};

fn kinds(lines: &[Value]) -> Vec<&str> {
    lines
        .iter()
        .map(|line| line["kind"].as_str().unwrap())
        .collect()
}

/// What `scripts/latency_bench.py`'s `parse_journal` checks of every line: the schema, the
/// run and a sequence that counts up from 1 with no gap.
#[test]
fn records_carry_the_envelope_the_bench_reads_and_the_file_is_private() {
    let scratch = Scratch::new("envelope");
    let journal = scratch.journal(Duration::from_secs(30), ROOMY);
    for index in 0..3 {
        assert!(journal.record("frame", json!({"index": index})));
    }
    journal.finish("session_over");
    let lines = scratch.lines();
    assert_eq!(
        kinds(&lines),
        [
            "journal_started",
            "frame",
            "frame",
            "frame",
            "journal_closed"
        ]
    );
    for (index, line) in lines.iter().enumerate() {
        assert_eq!(line["schema_version"], 1);
        assert_eq!(line["run_id"], RUN);
        assert_eq!(line["sequence"], index as u64 + 1);
        assert!(line["observed_at_ms"].as_f64().unwrap() >= 0.0);
    }
    assert_eq!(lines[0]["a"], 1, "the started fields");
    assert_eq!(lines[4]["reason"], "session_over");
    assert_eq!(lines[4]["dropped"], 0);
    assert_eq!(
        std::fs::metadata(scratch.file()).unwrap().mode() & 0o777,
        0o600
    );
    // Recording after the close is nothing, and writes nothing.
    journal.record("frame", json!({}));
    assert_eq!(scratch.lines().len(), 5);
}

/// "written ... from a bounded queue that drops and counts when full and never blocks the
/// receive thread": the queue is what the receive thread pushes into.
#[test]
fn a_full_queue_drops_and_counts_and_a_closing_message_still_fits() {
    let queue = Queue::new(2);
    let record = || Message::Record("frame", Map::new());
    let pushed = [
        queue.push(record()),
        queue.push(record()),
        queue.push(record()),
        queue.push(record()),
    ];
    assert_eq!(pushed, [true, true, false, false]);
    assert_eq!(queue.dropped.load(Ordering::Relaxed), 2);
    assert!(queue.push(Message::Close("capacity")), "the close fits");
    assert!(queue.pop(Instant::now()).is_some());
    assert!(queue.pop(Instant::now()).is_some());
    assert!(matches!(queue.pop(Instant::now()), Some(Message::Close(_))));
    assert!(
        queue.pop(Instant::now()).is_none(),
        "an empty queue waits no more"
    );
}

#[test]
fn a_journal_stops_at_its_size_with_room_to_say_so() {
    let scratch = Scratch::new("capacity");
    let limits = Limits {
        max_bytes: 3000,
        ..ROOMY
    };
    let journal = scratch.journal(Duration::from_secs(30), limits);
    for _ in 0..100 {
        journal.record("frame", json!({"pad": "x".repeat(150)}));
    }
    journal.finish("session_over");
    assert!(std::fs::metadata(scratch.file()).unwrap().len() <= 3000);
    let lines = scratch.lines();
    let last = lines.last().unwrap();
    assert_eq!(last["kind"], "journal_closed");
    assert_eq!(last["reason"], "capacity");
    let sequences: Vec<_> = lines
        .iter()
        .map(|line| line["sequence"].as_u64().unwrap())
        .collect();
    assert_eq!(sequences, (1..=lines.len() as u64).collect::<Vec<_>>());
    assert!(lines.len() < 100);
}

#[test]
fn a_record_over_the_record_limit_is_dropped_and_counted_and_the_journal_goes_on() {
    let scratch = Scratch::new("oversize");
    let journal = scratch.journal(Duration::from_secs(30), ROOMY);
    journal.record("frame", json!({"pad": "x".repeat(600)}));
    journal.record("frame", json!({"small": true}));
    journal.finish("session_over");
    let lines = scratch.lines();
    assert_eq!(
        kinds(&lines),
        ["journal_started", "frame", "journal_closed"]
    );
    assert_eq!(lines[1]["small"], true);
    assert_eq!(lines[2]["dropped"], 1);
}

#[test]
fn a_journal_closes_itself_when_the_run_is_over() {
    let scratch = Scratch::new("expiry");
    let _journal = scratch.journal(Duration::from_millis(100), ROOMY);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let lines = scratch.lines();
        if lines
            .last()
            .is_some_and(|line| line["kind"] == "journal_closed")
        {
            assert_eq!(lines.last().unwrap()["reason"], "expired");
            return;
        }
        assert!(Instant::now() < deadline, "the journal never expired");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The Electron journal's descriptor check: a file that is no longer as the journal left it
/// is not written to again.
#[test]
fn a_file_that_was_changed_under_the_journal_gets_nothing_more() {
    let scratch = Scratch::new("changed");
    let journal = scratch.journal(Duration::from_secs(30), ROOMY);
    journal.record("frame", json!({"n": 1}));
    let deadline = Instant::now() + Duration::from_secs(10);
    while scratch.lines().len() < 2 {
        assert!(Instant::now() < deadline, "the record was never written");
        std::thread::sleep(Duration::from_millis(5));
    }
    std::fs::set_permissions(scratch.file(), std::fs::Permissions::from_mode(0o644)).unwrap();
    journal.record("frame", json!({"n": 2}));
    journal.finish("session_over");
    assert_eq!(kinds(&scratch.lines()), ["journal_started", "frame"]);
}
