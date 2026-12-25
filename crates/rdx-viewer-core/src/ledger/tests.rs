use super::*;
use crate::journal::{self, Journal};
use crate::testdir::Scratch;
use rdx_direct_media::viewer::HostTimes as WireHostTimes;

fn frame(frame_id: u32, data: &[u8]) -> DmFrame<'_> {
    DmFrame {
        frame_id,
        key: false,
        recovery: false,
        layout_gen: 0,
        codec: rdx_direct_media::VideoCodec::H264,
        data,
        host_times: None,
        recv_first_us: 1_000,
        recv_last_us: 1_500,
        complete_us: 2_000,
    }
}

fn outcomes(ledger: &Ledger) -> Vec<(u32, u32, Outcome)> {
    let all = ledger.since(0);
    all.iter()
        .map(|frame| (frame.attempt, frame.frame_id, frame.outcome))
        .collect()
}

/// A frame the presenter shows is final, and so is every frame before it in its attempt that
/// it was not shown: a viewer that jumped over them. Another attempt's frames, whose ids
/// start over, are not touched.
#[test]
fn a_presented_frame_skips_the_earlier_frames_of_its_attempt_and_no_other() {
    let ledger = Ledger::new(None);
    for id in 1..=3 {
        ledger.delivered(1, &frame(id, b"x"), 3_000);
    }
    ledger.delivered(2, &frame(1, b"x"), 3_000);
    ledger.presented(1, 3, 4_000, 4_500);
    assert_eq!(
        outcomes(&ledger),
        [
            (1, 1, Outcome::Skipped),
            (1, 2, Outcome::Skipped),
            (1, 3, Outcome::Presented),
            (2, 1, Outcome::Pending),
        ]
    );
    let shown = &ledger.since(0)[2];
    assert_eq!(
        (shown.presented_us, shown.glass_us),
        (Some(4_000), Some(4_500))
    );
}

#[test]
fn a_frame_that_fails_to_decode_and_the_frames_left_when_an_attempt_ends_are_final() {
    let ledger = Ledger::new(None);
    for id in 1..=3 {
        ledger.delivered(1, &frame(id, b"x"), 3_000);
    }
    ledger.failed(1, 2);
    ledger.attempt_ended(1);
    assert_eq!(
        outcomes(&ledger),
        [
            (1, 1, Outcome::Skipped),
            (1, 2, Outcome::Failed),
            (1, 3, Outcome::Skipped),
        ]
    );
    ledger.presented(1, 2, 5_000, 0);
    assert_eq!(
        ledger.since(0)[1].outcome,
        Outcome::Presented,
        "a late report still counts"
    );
    assert_eq!(
        ledger.since(0)[1].glass_us,
        None,
        "0 is an unknown glass time"
    );
}

#[test]
fn the_probe_samples_each_decoded_frame_once_newest_first() {
    let ledger = Ledger::new(None);
    ledger.delivered(1, &frame(1, b"x"), 3_000);
    ledger.delivered(1, &frame(2, b"x"), 3_100);
    assert_eq!(ledger.to_sample(), None, "nothing is decoded");
    ledger.decoded(1, 1, 3_500, 1280, 800);
    ledger.decoded(1, 2, 3_600, 1280, 800);
    assert_eq!(ledger.to_sample(), Some((1, 2)));
    assert_eq!(ledger.to_sample(), Some((1, 1)));
    assert_eq!(ledger.to_sample(), None);
    assert_eq!(ledger.latest_luma(), None);
    ledger.set_luma(1, 2, 12.5);
    assert_eq!(ledger.latest_luma(), Some((12.5, 1280, 800)));
}

/// A frame the presenter could not take a luma of leaves the picture's shade unknown: the
/// luma of an older frame is not what is on screen, and the probe's wait for a settled shade
/// must not take it for that.
#[test]
fn an_older_frames_luma_is_not_the_latest_while_a_newer_frame_that_was_asked_has_none() {
    let ledger = Ledger::new(None);
    for id in 1..=3 {
        ledger.delivered(1, &frame(id, b"x"), 3_000);
        ledger.decoded(1, id, 3_500, 1280, 800);
    }
    assert_eq!(ledger.to_sample(), Some((1, 3)));
    assert_eq!(ledger.to_sample(), Some((1, 2)));
    assert_eq!(ledger.to_sample(), Some((1, 1)));
    ledger.set_luma(1, 1, 255.0);
    assert_eq!(
        ledger.latest_luma(),
        None,
        "frames 2 and 3 were asked about"
    );
    ledger.set_luma(1, 3, 0.0);
    assert_eq!(ledger.latest_luma(), Some((0.0, 1280, 800)));

    // A frame decoded since the probe last asked is no miss: it is a poll away.
    ledger.delivered(1, &frame(4, b"x"), 3_100);
    ledger.decoded(1, 4, 3_600, 1280, 800);
    assert_eq!(ledger.latest_luma(), Some((0.0, 1280, 800)));
}

#[test]
fn only_the_newest_frames_are_kept() {
    let ledger = Ledger::new(None);
    for id in 0..=KEPT as u32 {
        ledger.delivered(1, &frame(id, b"x"), 3_000);
    }
    assert_eq!(ledger.since(0).len(), KEPT);
    assert_eq!(ledger.since(0)[0].frame_id, 1, "frame 0 was the oldest");
    assert_eq!(ledger.mark(), KEPT as u64 + 1);
}

fn journal_lines(scratch: &Scratch, run: &str) -> Vec<Value> {
    let text = std::fs::read_to_string(scratch.0.join(format!("test-{run}.jsonl"))).unwrap();
    text.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

const RUN: &str = "0123456789abcdef0123456789abcdef";

fn open(scratch: &Scratch) -> Arc<Journal> {
    let journal = Journal::create(
        &scratch.directory(),
        "test-",
        RUN,
        Duration::from_secs(60),
        journal::SESSION,
        json!({}),
    );
    Arc::new(journal.unwrap())
}

/// "numbered records of at most 512 bytes": the longest a frame record can be, with the
/// widest numbers its fields can hold (a frame of the addon's 8 MiB limit, a picture of at
/// most 16384 on a side, stages held to a hundred seconds from completion), is within it.
#[test]
fn a_final_frame_is_one_record_of_numbers_that_fits_the_session_journals_bound() {
    let scratch = Scratch::new("ledger-record");
    let journal = open(&scratch);
    let ledger = Ledger::new(Some(journal.clone()));
    let complete = 99_999_999_999_999_i64;
    let far = 1_000_000_000_000_i64;
    let data = vec![0u8; 8 * 1024 * 1024];
    let mut worst = frame(u32::MAX, &data);
    worst.key = true;
    worst.host_times = Some(WireHostTimes {
        clock_error_us: u32::MAX,
        capture_us: complete - far,
        encoded_us: complete - far,
        sent_first_us: complete - far,
        sent_last_us: complete - far,
    });
    worst.recv_first_us = complete - far;
    worst.recv_last_us = complete + far;
    worst.complete_us = complete;
    ledger.delivered(999, &worst, complete);
    ledger.decoded(999, u32::MAX, complete + far, 16_384, 16_384);
    ledger.presented(999, u32::MAX, complete - far, complete + far);
    journal.finish("session_over");

    let text = std::fs::read_to_string(scratch.0.join(format!("test-{RUN}.jsonl"))).unwrap();
    let line = text
        .lines()
        .find(|line| line.contains(r#""kind":"frame""#))
        .unwrap();
    assert!(
        line.len() < journal::SESSION.max_record_bytes,
        "{} bytes: {line}",
        line.len()
    );
    let record: Value = serde_json::from_str(line).unwrap();
    assert_eq!(record["outcome"], "presented");
    assert_eq!(
        record["sent_last"], -99_999_999,
        "held to a hundred seconds"
    );
    assert_eq!(record["glass"], 99_999_999);
    assert_eq!(record["presented_ms"], (complete - far) as f64 / 1000.0);
    assert_eq!(record["complete_us"], complete);
    assert_eq!(journal_lines(&scratch, RUN).last().unwrap()["dropped"], 0);
}

/// "each delivered frame, at most 240 a second": the rest is counted, not written.
#[test]
fn no_more_than_240_frame_records_are_written_in_a_second() {
    let scratch = Scratch::new("ledger-rate");
    let journal = open(&scratch);
    let ledger = Ledger::new(Some(journal.clone()));
    let started = Instant::now();
    for id in 1..=300 {
        ledger.delivered(1, &frame(id, b"x"), 3_000);
        ledger.presented(1, id, 4_000, 0);
    }
    let took = started.elapsed();
    journal.finish("session_over");
    assert!(
        took < Duration::from_secs(1),
        "the 300 frames must fall in one second: {took:?}"
    );
    let lines = journal_lines(&scratch, RUN);
    let frames = lines.iter().filter(|line| line["kind"] == "frame").count();
    assert_eq!(frames, 240);
    assert_eq!(lines.last().unwrap()["dropped"], 60);
}
