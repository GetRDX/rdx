use super::*;
use crate::facade::{PathClass, TailscalePath};
use crate::testdir::{Quiet, Scratch};
use std::os::unix::fs::PermissionsExt;

const RUN: &str = "0123456789abcdef0123456789abcdef";

/// "numbered records of at most 512 bytes": a `stats` record with the widest numbers its
/// fields can hold reaches the journal. A record over the bound is dropped without a word
/// but its count, and rates are sampled floats of many digits unless they are rounded.
#[test]
fn a_stats_record_with_the_widest_numbers_fits_the_session_journals_bound() {
    let scratch = Scratch::new("stats-record");
    let journal = Journal::create(
        &scratch.directory(),
        "test-",
        RUN,
        std::time::Duration::from_secs(60),
        journal::SESSION,
        json!({}),
    )
    .unwrap();
    let stats = SessionStats {
        rtt_us: Some(u32::MAX),
        rtt_min_us: Some(u32::MAX),
        bitrate_received_bps: Some(99_999_999_999),
        frames_received_per_second: Some(119.986_666_666_666_67),
        frames_presented_per_second: Some(59.986_666_666_666_67),
        receive_to_decode_us: Some(u32::MAX),
        receive_to_present_us: Some(u32::MAX),
        loss_events: 9_999_999_999,
        frames_recovered: 9_999_999_999,
        frames_dropped: 9_999_999_999,
        encoded_width: Some(16_384),
        encoded_height: Some(16_384),
        datagram_size: Some(65_535),
        selected_path: Some(PathClass::Tailscale),
        tailscale_path: Some(TailscalePath::PeerRelay),
        ..SessionStats::default()
    };
    assert!(journal.record("stats", stats_record(&stats)));
    journal.finish("session_over");

    let path = scratch.0.join(format!("test-{RUN}.jsonl"));
    let text = std::fs::read_to_string(path).unwrap();
    let lines: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let kinds: Vec<_> = lines
        .iter()
        .map(|line| line["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        ["journal_started", "stats", "journal_closed"],
        "dropped: {lines:?}"
    );
    let record = text.lines().nth(1).unwrap();
    assert!(
        record.len() < journal::SESSION.max_record_bytes,
        "{} bytes: {record}",
        record.len()
    );
    assert_eq!(lines[1]["fps_presented"], 59.987);
    assert_eq!(lines[1]["tailscale"], "PeerRelay");
}

fn journal_request(run_id: &str) -> String {
    format!(
        r#"{{"schema_version":1,"run_id":"{run_id}","expires_at_ms":{},"duration_s":60}}"#,
        wall_ms() + 60_000
    )
}

fn names(scratch: &Scratch) -> Vec<String> {
    let mut found: Vec<_> = std::fs::read_dir(&scratch.0)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    found.sort();
    found
}

/// A run id is the name of the journal's file, so it is the one field of a request that
/// reaches the file system: one that is not 32 lower-case hex digits arms nothing and creates
/// nothing, in particular nothing outside the directory.
#[test]
fn a_session_journal_request_with_a_bad_run_id_is_refused_and_creates_no_file() {
    let scratch = Scratch::new("bad-run-id");
    let request = scratch.0.join(JOURNAL_REQUEST);
    let write = |run_id: &str| {
        std::fs::write(&request, journal_request(run_id)).unwrap();
        std::fs::set_permissions(&request, std::fs::Permissions::from_mode(0o600)).unwrap();
    };
    let services = Quiet(Some(scratch.path().to_owned()));

    let bad = [
        ("a path separator", format!("../{}", &RUN[..29])),
        ("a separator in place", format!("{}/", &RUN[..31])),
        ("a short id", RUN[..31].to_owned()),
        ("a long id", format!("{RUN}0")),
        ("upper case", RUN.to_uppercase()),
        ("a dot", format!("{}.", &RUN[..31])),
    ];
    for (what, run_id) in bad {
        write(&run_id);
        let dev = Dev::arm(&services, &StartOptions::default());
        assert!(dev.journal.is_none(), "{what}");
        assert_eq!(names(&scratch), [JOURNAL_REQUEST], "{what}");
    }

    // The same request with a good id arms a journal, so the refusals above are the id's.
    write(RUN);
    let dev = Dev::arm(&services, &StartOptions::default());
    assert!(dev.journal.is_some());
    dev.close_journal();
    drop(dev);
    assert_eq!(
        names(&scratch),
        [
            format!("session-journal-{RUN}.jsonl"),
            JOURNAL_REQUEST.to_owned()
        ]
    );
}
