//! The `development` feature through a whole session: the probe against a responder on the
//! host, the session journal during real input, and the faults. The host end and the
//! presenter are those of the parent module; the responder is a presenter whose probe
//! rectangle flips between white and black whenever the host's desktop saw the probe's key.

use super::*;
use crate::testdir::Scratch;
use rdx_input::KeyTransition;
use serde_json::Value;
use std::os::unix::fs::PermissionsExt;

const RUN: &str = "0123456789abcdef0123456789abcdef";
const PROBE_KEY: u16 = 0x68;

fn arm(scratch: &Scratch, name: &str, request: &str) {
    let path = scratch.0.join(name);
    std::fs::write(&path, request).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

fn probe_request(trials: u32, input: &str) -> String {
    format!(
        r#"{{"schema_version":1,"expires_at_ms":{},"run_id":"{RUN}","trials":{trials},"input":"{input}",
        "region":{{"x":500,"y":500,"size":40}},"click":{{"x":350,"y":350}},
        "gap_min_ms":50,"gap_max_ms":60,"timeout_ms":3000}}"#,
        crate::request::wall_ms() + 60_000
    )
}

fn journal_request(seconds: u32) -> String {
    format!(
        r#"{{"schema_version":1,"run_id":"{RUN}","expires_at_ms":{},"duration_s":{seconds}}}"#,
        crate::request::wall_ms() + 60_000
    )
}

/// The lines of `<prefix><RUN>.jsonl`, once its last is `journal_closed`.
fn closed_journal(scratch: &Scratch, prefix: &str) -> Vec<Value> {
    let path = scratch.0.join(format!("{prefix}{RUN}.jsonl"));
    let mut lines = Vec::new();
    wait_for("the journal to close", || {
        let Ok(text) = std::fs::read_to_string(&path) else {
            return false;
        };
        lines = text
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect();
        lines
            .last()
            .is_some_and(|line| line["kind"] == "journal_closed")
    });
    lines
}

/// What the host's desktop shows to a viewer's presenter: white until the probe's key has
/// been pressed once, black until twice, and so on.
fn responder(host: &Host) -> Box<dyn Fn() -> f64 + Send> {
    let seen = host.seen.clone();
    Box::new(move || {
        let is_probe_key = |action: &Action| {
            matches!(action, Action::Key { key, transition: KeyTransition::Down }
                if key.usage() == PROBE_KEY)
        };
        let presses = seen
            .actions()
            .iter()
            .filter(|action| is_probe_key(action))
            .count();
        if presses % 2 == 0 {
            255.0
        } else {
            0.0
        }
    })
}

fn sequence_is_whole(lines: &[Value]) {
    for (index, line) in lines.iter().enumerate() {
        assert_eq!(line["schema_version"], 1);
        assert_eq!(line["run_id"], RUN);
        assert_eq!(line["sequence"], index as u64 + 1, "{line}");
    }
}

/// The probe, whole: it is armed by the bench's request file, presses F13 through the
/// core's input path, finds the frame of the host's answer by the presenter's luma sample,
/// and writes the Electron probe's journal, which `scripts/latency_bench.py` reads.
#[test]
fn the_probe_measures_each_press_against_the_hosts_responder_and_writes_the_benchs_journal() {
    let scratch = Scratch::new("probe-run");
    let host = Host::start(HostOptions::default());
    arm(
        &scratch,
        "latency-probe-request.json",
        &probe_request(3, "key"),
    );
    let viewer = Viewer::start(&host, true, Some(scratch.path().to_owned()), |_| {});
    viewer.session.viewport(1000, 700);
    *viewer.presenter.luma.lock().unwrap() = Some(responder(&host));

    let lines = closed_journal(&scratch, "latency-probe-");
    sequence_is_whole(&lines);
    let kinds: Vec<_> = lines
        .iter()
        .map(|line| line["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        [
            "journal_started",
            "armed",
            "trial",
            "trial",
            "trial",
            "done",
            "journal_closed"
        ]
    );
    let armed = &lines[1];
    assert_eq!(armed["native_presenter"], "direct_media");
    assert_eq!(armed["initial"], "white");
    // The view the shell reported is the surface, as the Electron probe's video element is.
    assert_eq!(
        (
            armed["surface_width"].as_u64(),
            armed["surface_height"].as_u64()
        ),
        (Some(1000), Some(700))
    );
    assert_eq!(
        (
            armed["video_width"].as_u64(),
            armed["video_height"].as_u64()
        ),
        (Some(1280), Some(800))
    );
    let shades = ["black", "white", "black"];
    for (trial, shade) in lines[2..5].iter().zip(shades) {
        assert_eq!(trial["outcome"], "ok", "{trial}");
        assert!(
            trial["dm_frames_no_luma"].is_u64(),
            "the trial counts the frames it had no luma of: {trial}"
        );
        assert_eq!(
            (trial["input"].as_str(), trial["expected"].as_str()),
            (Some("key"), Some(shade))
        );
        let direct = &trial["direct_media"];
        assert_eq!(direct["matched"], "luma");
        let at = |stage: &str| {
            direct[stage]
                .as_f64()
                .unwrap_or_else(|| panic!("{stage}: {direct}"))
        };
        let chain = [
            at("recv_first_ms"),
            at("recv_last_ms"),
            at("complete_ms"),
            at("decoded_ms"),
            at("present_ms"),
        ];
        assert!(chain.windows(2).all(|pair| pair[0] <= pair[1]), "{chain:?}");
        assert!(chain[4] > 0.0 && chain[4] < 1000.0, "{chain:?}");
        assert!(at("capture_ms") <= at("encoded_ms"), "{direct}");
        assert!(
            direct["glass_ms"].is_null(),
            "the test presenter reports no glass time"
        );
    }
    assert_eq!(
        (lines[5]["reason"].as_str(), lines[5]["trials"].as_u64()),
        (Some("completed"), Some(3))
    );
    assert_eq!(lines[6]["reason"], "done");
    let presses = host
        .seen
        .actions()
        .iter()
        .filter(|action| matches!(action, Action::Key { key, transition: KeyTransition::Down } if key.usage() == PROBE_KEY))
        .count();
    assert_eq!(presses, 3, "one synthetic press for each trial");
    drop(viewer);
}

/// The lines of `<prefix><RUN>.jsonl` as they are now.
fn journal_now(scratch: &Scratch, prefix: &str) -> Vec<Value> {
    let path = scratch.0.join(format!("{prefix}{RUN}.jsonl"));
    let text = std::fs::read_to_string(path).unwrap();
    text.lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect()
}

/// A shell exits right after it let go of the session, and the bench reads the probe's
/// `done` record and each journal's `journal_closed` from files nobody writes after that:
/// dropping the session is what leaves them written, with the probe in the middle of its
/// run.
#[test]
fn dropping_a_session_leaves_the_probes_done_record_and_both_journals_closed() {
    let scratch = Scratch::new("drop-closes");
    let host = Host::start(HostOptions::default());
    arm(
        &scratch,
        "latency-probe-request.json",
        &probe_request(200, "key"),
    );
    arm(
        &scratch,
        "session-journal-request.json",
        &journal_request(60),
    );
    let viewer = Viewer::start(&host, true, Some(scratch.path().to_owned()), |_| {});
    *viewer.presenter.luma.lock().unwrap() = Some(responder(&host));
    wait_for("a trial", || {
        let path = scratch.0.join(format!("latency-probe-{RUN}.jsonl"));
        std::fs::read_to_string(path).is_ok_and(|text| text.contains(r#""kind":"trial""#))
    });

    drop(viewer);

    let probe = journal_now(&scratch, "latency-probe-");
    let kinds: Vec<_> = probe
        .iter()
        .rev()
        .take(2)
        .map(|line| line["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["journal_closed", "done"]);
    assert_eq!(probe[probe.len() - 2]["reason"], "cancelled");
    sequence_is_whole(&probe);

    let session = journal_now(&scratch, "session-journal-");
    let closing = session.last().unwrap();
    assert_eq!(
        (closing["kind"].as_str(), closing["reason"].as_str()),
        (Some("journal_closed"), Some("session_over"))
    );
    assert!(
        session
            .iter()
            .any(|line| line["kind"] == "state" && line["state"] == "ended"),
        "the session's end is in its journal"
    );
    sequence_is_whole(&session);
}

/// The session's thread writes the `state` record of the end after it logged the end, and a
/// shell's log call can take a while: the drop waits for the record, not for the moment the
/// thread took the end to report.
#[test]
fn dropping_a_session_waits_for_the_end_to_be_written_when_logging_it_is_slow() {
    let scratch = Scratch::new("drop-slow-log");
    let host = Host::start(HostOptions::default());
    arm(
        &scratch,
        "session-journal-request.json",
        &journal_request(60),
    );
    let viewer = Viewer::start(&host, true, Some(scratch.path().to_owned()), |_| {});
    viewer
        .shell
        .lines
        .is_slow_over_the_end
        .store(true, Ordering::Release);

    drop(viewer);

    let session = journal_now(&scratch, "session-journal-");
    assert!(
        session
            .iter()
            .any(|line| line["kind"] == "state" && line["state"] == "ended"),
        "the session's end is in its journal"
    );
    assert_eq!(
        session.last().unwrap()["kind"],
        "journal_closed",
        "and the journal is closed after it"
    );
}

/// What a record of the session journal may hold, by kind: the fields are the contract that
/// keeps an address, a name, a key or any real input out.
fn allowed_fields(line: &Value) -> Vec<&'static str> {
    let envelope = [
        "schema_version",
        "run_id",
        "sequence",
        "observed_at_ms",
        "kind",
    ];
    let own: &[&str] = match (line["kind"].as_str().unwrap(), line["phase"].as_str()) {
        ("journal_started", _) => &["build", "options"],
        ("journal_closed", _) => &["reason", "dropped"],
        ("state", _) => &["state", "reason"],
        ("join", Some("failed")) => &["try", "phase", "reason", "retry_ms"],
        ("join", Some("admitted")) => &["try", "phase"],
        ("attempt", Some("offered")) => &["attempt", "phase", "datagram_cap"],
        ("attempt", Some("validated")) => &[
            "attempt",
            "phase",
            "path_class",
            "routed",
            "datagram_size",
            "codec",
        ],
        ("attempt", Some("ended")) => &[
            "attempt",
            "phase",
            "reason",
            "routed_retreat",
            "path_class",
            "datagram_size",
        ],
        ("attempt", Some("retry")) => &["attempt", "phase", "reason", "retry_ms"],
        ("frame", _) => &[
            "attempt",
            "frame_id",
            "key",
            "bytes",
            "width",
            "height",
            "complete_us",
            "recv_first",
            "recv_last",
            "decoded",
            "presented_ms",
            "glass",
            "outcome",
            "capture",
            "encoded",
            "sent_first",
            "sent_last",
            "clock_error_us",
        ],
        ("quality", _) => &[
            "serial",
            "manual",
            "clamped",
            "size_pending",
            "sound",
            "native",
            "capture",
            "fps_cap",
            "max_qp",
            "target_kbps",
            "ceiling_kbps",
            "fec_percent",
            "condition",
            "change",
            "reason",
            "age_ms",
            "floor",
            "fps_bound",
            "live",
        ],
        ("stats", _) => &[
            "rtt_us",
            "rtt_min_us",
            "bitrate_bps",
            "fps_received",
            "fps_presented",
            "to_decode_us",
            "to_present_us",
            "loss_events",
            "recovered",
            "frames_dropped",
            "width",
            "height",
            "datagram",
            "path",
            "tailscale",
        ],
        ("display", _) => &["display", "reason", "pixels", "switch_ms"],
        (kind, phase) => panic!("a record nobody declared: {kind} {phase:?}"),
    };
    envelope.iter().chain(own).copied().collect()
}

fn numbers(value: &Value, found: &mut Vec<i64>) {
    match value {
        Value::Number(number) => found.extend(number.as_i64()),
        Value::Array(items) => items.iter().for_each(|item| numbers(item, found)),
        Value::Object(fields) => fields.values().for_each(|item| numbers(item, found)),
        _ => {}
    }
}

fn texts<'a>(value: &'a Value, found: &mut Vec<&'a str>) {
    match value {
        Value::String(text) => found.push(text),
        Value::Array(items) => items.iter().for_each(|item| texts(item, found)),
        Value::Object(fields) => fields.values().for_each(|item| texts(item, found)),
        _ => {}
    }
}

/// Whether a string value of a record names an address or a path: four dot-separated
/// numbers, a colon (every IPv6 address has some, and no reason name has any) or a path
/// separator. Only strings are looked at: a number such as `1127.25` is a time.
fn names_an_address_or_path(text: &str) -> bool {
    let is_dotted_quad = text
        .split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .any(|word| {
            let parts: Vec<_> = word.split('.').collect();
            parts.len() == 4 && parts.iter().all(|part| (1..=3).contains(&part.len()))
        });
    is_dotted_quad || text.contains(':') || text.contains('/')
}

/// "Journal content and bounds": states, attempts with their reasons and path class, frames,
/// the host's quality and displays and a second of stats, each of at most 512 bytes, with only the declared fields, and
/// nothing of the real input a session carried or of where it ran.
#[test]
fn the_session_journal_records_a_session_with_real_input_without_any_of_it() {
    // The check below sees an address, and never a time.
    for address in [
        "198.51.100.9",
        "192.0.2.7",
        "2001:db8::1",
        "2001:db8:0:0:0:0:0:1",
        "/tmp/x",
    ] {
        assert!(names_an_address_or_path(address), "{address}");
    }
    for fine in ["wired", "PeerRelay", "user_stopped", "1127.25", "127.5"] {
        assert!(!names_an_address_or_path(fine), "{fine}");
    }

    let scratch = Scratch::new("journal-run");
    let host = {
        let mut options = HostOptions::default();
        options
            .features
            .extend([rdx_session::FEATURE_QUALITY, rdx_session::FEATURE_DISPLAYS]);
        Host::start(options)
    };
    arm(
        &scratch,
        "session-journal-request.json",
        &journal_request(60),
    );
    // The first join is one the network fails, so the journal has a join of each kind.
    let (root, _) = paired(&host);
    host.close_next(1);
    let observation = Some(scratch.path().to_owned());
    let viewer = Viewer::start_paired(root, &host, true, observation, |_| {});
    viewer.seen.wait_for_state(SessionState::Presenting);
    wait_for("the key at the host", || {
        viewer.session.key(0x04, KeyTransition::Down);
        viewer.session.key(0x04, KeyTransition::Up);
        viewer.session.pointer(31_337, 4_242);
        viewer.session.button(Button::Primary, true, 31_337, 4_242);
        viewer.session.button(Button::Primary, false, 31_337, 4_242);
        host.seen
            .actions()
            .iter()
            .any(|action| matches!(action, Action::Key { .. }))
    });
    // A QUALITY_STATE: its record holds numbers and the words of its enums alone.
    let state = rdx_input::quality::State {
        sound: Some(rdx_input::quality::SoundPoint::Reduced),
        condition: rdx_input::quality::Condition::Other(200),
        ..super::quality::a_state(1)
    };
    host.send(Command::Control(super::quality::state_message(state)));
    // The same state again, older by a second, is no new record; a change after it is.
    let older = rdx_input::quality::State {
        last_change_age_ms: state.last_change_age_ms + 1000,
        ..state
    };
    host.send(Command::Control(super::quality::state_message(older)));
    let changed = rdx_input::quality::State {
        capture_width: 960,
        capture_height: 600,
        ..older
    };
    host.send(Command::Control(super::quality::state_message(changed)));
    wait_for("the changed state", || {
        viewer.session.quality().capture_width == Some(960)
    });
    // A switch of displays: its record holds numbers and fixed words alone.
    viewer.session.select_display(2).unwrap();
    wait_for("the switch", || {
        let list = viewer.session.displays();
        list.current == Some(2) && !list.switching
    });
    wait_for("a second of numbers", || {
        viewer
            .seen
            .stats
            .lock()
            .unwrap()
            .iter()
            .any(|stats| stats.bitrate_received_bps.is_some())
    });
    viewer.session.close();
    viewer.seen.wait_for_state(SessionState::Ended {
        reason: EndedReason::Closed,
    });

    let lines = closed_journal(&scratch, "session-journal-");
    sequence_is_whole(&lines);
    let kind = |wanted: &'static str| lines.iter().filter(move |line| line["kind"] == wanted);
    let joins: Vec<_> = kind("join")
        .map(|line| {
            (
                line["try"].as_u64(),
                line["phase"].as_str(),
                line["reason"].as_str(),
                line["retry_ms"].as_u64(),
            )
        })
        .collect();
    assert_eq!(
        joins,
        [
            (Some(1), Some("failed"), Some("Unreachable"), Some(150)),
            (Some(2), Some("admitted"), None, None),
        ]
    );
    assert!(
        kind("state").any(|line| line["state"] == "connecting" && line["reason"] == "Unreachable")
    );
    assert!(kind("state").any(|line| line["state"] == "presenting"));
    assert!(kind("state").any(|line| line["state"] == "ended" && line["reason"] == "Closed"));
    assert!(kind("attempt").any(|line| line["phase"] == "offered"));
    let validated = kind("attempt")
        .find(|line| line["phase"] == "validated")
        .unwrap();
    assert_eq!(
        (
            validated["path_class"].as_str(),
            validated["routed"].as_bool(),
            validated["datagram_size"].as_u64()
        ),
        (Some("wired"), Some(false), Some(1200))
    );
    let ended = kind("attempt")
        .find(|line| line["phase"] == "ended")
        .unwrap();
    assert_eq!(ended["reason"], "user_stopped");
    assert_eq!(ended["routed_retreat"], false);
    assert!(
        kind("frame").any(|line| line["outcome"] == "presented"),
        "frames"
    );
    assert!(kind("stats").any(|line| line["path"] == "wired"), "stats");
    let quality = kind("quality").next().unwrap();
    assert_eq!(
        (
            quality["condition"].as_str(),
            quality["change"].as_str(),
            quality["reason"].as_str(),
            quality["sound"].as_str(),
        ),
        (
            Some("other"),
            Some("size_down"),
            Some("requested"),
            Some("reduced")
        )
    );
    assert_eq!(quality["capture"], serde_json::json!([1280, 800]));
    let captures: Vec<_> = kind("quality")
        .map(|line| line["capture"].clone())
        .collect();
    assert_eq!(
        captures,
        [
            serde_json::json!([1280, 800]),
            serde_json::json!([960, 600])
        ],
        "a resent state is no record"
    );
    let displays: Vec<_> = kind("display")
        .map(|line| {
            (
                line["display"].as_u64(),
                line["reason"].as_str(),
                line["pixels"].clone(),
                line["switch_ms"].is_u64(),
            )
        })
        .collect();
    assert_eq!(
        displays,
        [
            (
                Some(1),
                Some("start"),
                serde_json::json!([3024, 2880]),
                false
            ),
            (
                Some(2),
                Some("requested"),
                serde_json::json!([2560, 2880]),
                true
            ),
        ]
    );
    for line in kind("quality").chain(kind("display")) {
        let own = line.as_object().unwrap().iter();
        for (name, value) in own.filter(|(name, _)| *name != "run_id") {
            let is_word = value
                .as_str()
                .is_some_and(|word| word.chars().all(|c| c.is_ascii_lowercase() || c == '_'));
            let is_numbers = value.is_number()
                || value
                    .as_array()
                    .is_some_and(|items| items.iter().all(Value::is_number));
            assert!(is_word || is_numbers || value.is_null(), "{name} in {line}");
        }
    }
    let closing = lines.last().unwrap();
    assert_eq!(
        (closing["reason"].as_str(), closing["dropped"].as_u64()),
        (Some("session_over"), Some(0))
    );

    let mut found = Vec::new();
    for line in &lines {
        assert!(serde_json::to_string(line).unwrap().len() < 512, "{line}");
        let fields = allowed_fields(line);
        for name in line.as_object().unwrap().keys() {
            assert!(fields.contains(&name.as_str()), "{name} in {line}");
        }
        if line["kind"] == "attempt" && line["phase"] == "validated" {
            let codec = line["codec"].as_str();
            assert!(
                matches!(codec, Some("h264" | "hevc" | "av1" | "none")),
                "{line}"
            );
        }
        numbers(line, &mut found);
        if line["kind"] != "journal_started" {
            let mut strings = Vec::new();
            texts(line, &mut strings);
            for text in strings {
                assert!(!names_an_address_or_path(text), "{text} in {line}");
            }
        }
    }
    assert!(
        !found.contains(&31_337) && !found.contains(&4_242),
        "a pointer position"
    );
}

fn start_with_fault(host: &Host, fault: &'static str) -> Viewer {
    Viewer::start(host, true, None, |session| {
        session.inject_fault(fault.into()).unwrap()
    })
}

/// `probe_fail` for a path class: the session validates on the next cheapest address, as it
/// would where the first did not answer. Without it the same host and list present on wired
/// (the first test of this crate).
#[test]
fn probe_fail_keeps_a_path_class_from_being_probed() {
    let host = Host::start(HostOptions::default());
    let viewer = start_with_fault(&host, "probe_fail::1");
    viewer.seen.wait_for_state(SessionState::Presenting);
    assert_eq!(viewer.session.selected_path(), Some(PathClass::Tailscale));
}

/// `grant_drop`: the host's grants are taken and not given to the lane, so the session
/// presents and sends no input. Without it a key reaches the host as soon as the first grant
/// arrives (the first test of this crate).
#[test]
fn grant_drop_leaves_a_presenting_session_without_a_lease() {
    let host = Host::start(HostOptions::default());
    let viewer = start_with_fault(&host, "grant_drop");
    viewer.seen.wait_for_state(SessionState::Presenting);
    let until = Instant::now() + Duration::from_millis(1500);
    while Instant::now() < until {
        viewer.session.key(0x04, KeyTransition::Down);
        viewer.session.key(0x04, KeyTransition::Up);
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(host.seen.actions().is_empty(), "{:?}", host.seen.actions());
}

/// `signal_stall`: the session reads nothing the host signals, not even its list of
/// addresses, so no attempt is offered.
#[test]
fn signal_stall_keeps_a_session_from_reading_the_host() {
    let host = Host::start(HostOptions::default());
    let viewer = start_with_fault(&host, "signal_stall");
    // The join completed, or the silence below would be a join that never was: the host
    // takes the view's size only from a session that joined and is writing.
    viewer.session.viewport(1000, 700);
    wait_for("the view's size at the host", || {
        host.seen.viewports()
            == [Viewport::Pixels {
                width: 1000,
                height: 700,
            }]
    });
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(viewer.session.state(), SessionState::Connecting);
    assert_eq!(host.seen.offers().len(), 0);
    assert!(viewer.presenter.calls().is_empty());
}

/// The endpoint's own `drop_all`, injected into the attempt that runs and set on the next one
/// as it is made: each ends, the second as the first did.
#[test]
fn drop_all_ends_the_attempt_that_runs_and_the_next_one() {
    let host = Host::start(HostOptions::default());
    let viewer = Viewer::join(&host);
    viewer.seen.wait_for_state(SessionState::Presenting);
    viewer.session.inject_fault("drop_all".into()).unwrap();
    wait_for("both attempts to end", || {
        let calls = viewer.presenter.calls();
        let ended = |attempt| {
            calls
                .iter()
                .any(|call| matches!(call, Call::Ended(id, _) if *id == attempt))
        };
        ended(1) && ended(2)
    });
}

/// A misspelled fault is refused with the reason, and nothing is armed.
#[test]
fn a_fault_that_does_not_parse_is_refused() {
    let host = Host::start(HostOptions::default());
    let viewer = Viewer::join(&host);
    assert_eq!(
        viewer.session.inject_fault("drop_everything".into()),
        Err(FaultError::UnknownKind)
    );
    assert_eq!(
        viewer.session.inject_fault("drop_ratio:0".into()),
        Err(FaultError::InvalidParameter)
    );
    viewer.seen.wait_for_state(SessionState::Presenting);
    assert_eq!(
        viewer.session.state(),
        SessionState::Presenting,
        "no fault was armed"
    );
}

/// A shell checks its `--fault` argument before any session exists, with the core's own
/// answer: the two cannot disagree about what a fault is.
#[test]
fn a_shell_can_check_a_fault_before_it_has_a_session() {
    assert_eq!(check_fault("drop_ratio:2000:25"), Ok(()));
    assert_eq!(check_fault("signal_stall"), Ok(()));
    assert_eq!(check_fault("drop_everything"), Err(FaultError::UnknownKind));
    assert_eq!(check_fault("drop_all:soon"), Err(FaultError::InvalidTiming));
    assert_eq!(
        check_fault("drop_ratio:0"),
        Err(FaultError::InvalidParameter)
    );
    // The presenter's fault is the shell's own, and no kind of the core's.
    assert_eq!(check_fault("decode_error"), Err(FaultError::UnknownKind));
}

/// The probe request's window is for the shell to apply.
#[test]
fn the_window_a_probe_request_asks_for_is_given_to_the_shell() {
    let scratch = Scratch::new("probe-window");
    let host = Host::start(HostOptions::default());
    let window = r#""timeout_ms":3000,"window":{"width":1280,"height":768}"#;
    let request = probe_request(1, "key").replace(r#""timeout_ms":3000"#, window);
    arm(&scratch, "latency-probe-request.json", &request);
    let viewer = Viewer::start(&host, true, Some(scratch.path().to_owned()), |_| {});
    assert_eq!(
        viewer.session.probe_window(),
        Some(ProbeWindow {
            width: 1280,
            height: 768
        })
    );
}
