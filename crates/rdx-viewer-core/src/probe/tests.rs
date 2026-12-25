use super::*;
use crate::ledger::HostTimes;

const T0: i64 = 1_000_000;

fn frame(sequence: u64, delivered_us: i64, luma: Option<f64>, outcome: Outcome) -> FrameRecord {
    let mut frame = FrameRecord::default();
    frame.sequence = sequence;
    frame.attempt = 1;
    frame.frame_id = sequence as u32;
    frame.bytes = 5_000;
    frame.delivered_us = delivered_us;
    frame.recv_first_us = delivered_us - 900;
    frame.recv_last_us = delivered_us - 500;
    frame.complete_us = delivered_us - 100;
    frame.decoded_us = Some(delivered_us + 3_000);
    frame.width = 1280;
    frame.height = 800;
    frame.presented_us = Some(delivered_us + 6_000);
    frame.glass_us = Some(delivered_us + 9_000);
    frame.luma = luma;
    frame.outcome = outcome;
    frame
}

/// "the first presented frame submitted after the press whose probe-rect luma crossed the
/// midpoint toward the expected shade", the rule `dmTiming` of the Electron probe has.
#[test]
fn the_answer_is_the_first_presented_frame_after_the_press_that_crossed_toward_the_shade() {
    let frames = [
        // Crossed, but delivered before the press: the press did not cause it.
        frame(1, T0 - 10_000, Some(255.0), Outcome::Presented),
        // After the press, still the old shade.
        frame(2, T0 + 5_000, Some(0.0), Outcome::Presented),
        // Crossed but never reached the glass: the frame that replaced it answers.
        frame(3, T0 + 20_000, Some(255.0), Outcome::Skipped),
        frame(4, T0 + 30_000, Some(255.0), Outcome::Failed),
        // No luma could be taken of it.
        frame(5, T0 + 40_000, None, Outcome::Presented),
        frame(6, T0 + 50_000, Some(255.0), Outcome::Presented),
        frame(7, T0 + 60_000, Some(255.0), Outcome::Presented),
    ];
    let answer = answering(&frames, T0, Tone::White).map(|frame| frame.frame_id);
    assert_eq!(answer, Some(6));
    // Toward black, the same frames answer differently: the old shade is the answer then.
    let toward_black = answering(&frames, T0, Tone::Black).map(|frame| frame.frame_id);
    assert_eq!(toward_black, Some(2));
    assert_eq!(answering(&frames[..1], T0, Tone::White), None);
    // A frame pending at the time has not reached the glass yet.
    let pending = [frame(8, T0 + 1_000, Some(255.0), Outcome::Pending)];
    assert_eq!(answering(&pending, T0, Tone::White), None);
}

/// A presented frame the presenter could not take a luma of may have been the answer, and
/// the frame that answers instead is later: the trial says how many there were between the
/// press and the answer, so that a bias from them can be seen.
#[test]
fn the_presented_frames_without_a_luma_between_the_press_and_the_answer_are_counted() {
    let frames = [
        frame(1, T0 - 10_000, None, Outcome::Presented),
        frame(2, T0 + 5_000, None, Outcome::Presented),
        frame(3, T0 + 10_000, None, Outcome::Skipped),
        frame(4, T0 + 20_000, Some(0.0), Outcome::Presented),
        frame(5, T0 + 30_000, None, Outcome::Presented),
        frame(6, T0 + 50_000, Some(255.0), Outcome::Presented),
        frame(7, T0 + 60_000, None, Outcome::Presented),
    ];
    let answer = answering(&frames, T0, Tone::White);
    assert_eq!(answer.map(|frame| frame.frame_id), Some(6));
    // Frames 2 and 5. Not 1, which came before the press; not 3, which never reached the
    // display; not 7, which came after the answer.
    assert_eq!(without_luma(&frames, T0, answer), 2);
    // A trial nothing answered counts to the end of what it watched.
    assert_eq!(without_luma(&frames, T0, None), 3);
}

#[test]
fn the_shades_settle_at_the_extremes_and_cross_at_the_midpoint() {
    assert_eq!(settled(255.0), Some(Tone::White));
    assert_eq!(settled(200.0), Some(Tone::White));
    assert_eq!(settled(199.9), None, "an encoder ramp-up frame");
    assert_eq!(settled(55.0), Some(Tone::Black));
    assert_eq!(settled(55.1), None);
    assert!(crossed(128.0, Tone::White) && !crossed(127.9, Tone::White));
    assert!(crossed(127.9, Tone::Black) && !crossed(128.0, Tone::Black));
    assert_eq!(Tone::White.opposite(), Tone::Black);
}

/// `sampleRect` of the Electron probe: the square is `size` thousandths of the width on a
/// side, centred on the region and clamped to the frame.
#[test]
fn the_sampled_square_is_centred_on_the_region_and_stays_in_the_picture() {
    let region = Region {
        x: 500,
        y: 500,
        size: 40,
    };
    let (x0, y0, x1, y1) = sample_rect(region, 1280, 800);
    // 40 thousandths of 1280 is 51 pixels; centred on (640, 400): from 615 and 375.
    let pixels = [x0 * 1280.0, y0 * 800.0, x1 * 1280.0, y1 * 800.0].map(f64::round);
    assert_eq!(pixels, [615.0, 375.0, 666.0, 426.0]);
    let corner = Region {
        x: 1000,
        y: 0,
        size: 250,
    };
    let (x0, y0, x1, y1) = sample_rect(corner, 1000, 1000);
    assert_eq!(
        (x0, y0, x1, y1),
        (0.75, 0.0, 1.0, 0.25),
        "pushed back inside"
    );
}

/// The keys the bench reads of a trial's `direct_media` object, in the order of
/// `DirectMediaTiming` of the Electron probe.
const TIMELINE_KEYS: [&str; 18] = [
    "matched",
    "frame_id",
    "key",
    "bytes",
    "capture_ms",
    "encoded_ms",
    "sent_first_ms",
    "sent_last_ms",
    "recv_first_ms",
    "recv_last_ms",
    "complete_ms",
    "decoded_ms",
    "render_ms",
    "drawable_ms",
    "gpu_done_ms",
    "present_ms",
    "glass_ms",
    "clock_error_ms",
];

fn keys(value: &Value) -> Vec<&str> {
    value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect()
}

#[test]
fn a_matched_frames_timeline_is_in_ms_after_t0_with_unknown_stages_null() {
    let mut answer = frame(6, T0 + 50_000, Some(255.0), Outcome::Presented);
    answer.key = true;
    answer.host = Some(HostTimes {
        capture_us: T0 + 4_000,
        encoded_us: T0 + 9_500,
        sent_first_us: T0 + 10_000,
        sent_last_us: T0 + 12_345,
        clock_error_us: 750,
    });
    let timeline = timeline(Some(&answer), T0);
    let mut sorted_keys = keys(&timeline);
    sorted_keys.sort_unstable();
    let mut expected = TIMELINE_KEYS.to_vec();
    expected.sort_unstable();
    assert_eq!(sorted_keys, expected, "exactly the bench's fields");
    assert_eq!(timeline["matched"], "luma");
    assert_eq!(
        (timeline["frame_id"].as_u64(), timeline["key"].as_bool()),
        (Some(6), Some(true))
    );
    assert_eq!(timeline["bytes"], 5_000);
    assert_eq!(timeline["capture_ms"], 4.0);
    assert_eq!(timeline["encoded_ms"], 9.5);
    assert_eq!(timeline["sent_last_ms"], 12.345);
    assert_eq!(timeline["recv_first_ms"], 49.1);
    assert_eq!(timeline["complete_ms"], 49.9);
    assert_eq!(timeline["decoded_ms"], 53.0);
    assert_eq!(timeline["present_ms"], 56.0);
    assert_eq!(timeline["glass_ms"], 59.0);
    assert_eq!(timeline["clock_error_ms"], 0.75);
    for stage in ["render_ms", "drawable_ms", "gpu_done_ms"] {
        assert!(
            timeline[stage].is_null(),
            "{stage}: the presenter stamps no present path"
        );
    }

    // A frame whose host times are unknown, and whose glass time the presenter did not know.
    answer.host = None;
    answer.glass_us = None;
    let timeline = super::timeline(Some(&answer), T0);
    for stage in [
        "capture_ms",
        "encoded_ms",
        "sent_first_ms",
        "sent_last_ms",
        "glass_ms",
        "clock_error_ms",
    ] {
        assert!(timeline[stage].is_null(), "{stage}");
    }
    assert_eq!(timeline["present_ms"], 56.0);
}

#[test]
fn a_trial_nothing_answered_is_all_null_apart_from_its_match() {
    let none = timeline(None, T0);
    let mut names = keys(&none);
    names.sort_unstable();
    let mut expected = TIMELINE_KEYS.to_vec();
    expected.sort_unstable();
    assert_eq!(names, expected);
    assert_eq!(none["matched"], "none");
    for name in TIMELINE_KEYS.iter().filter(|name| **name != "matched") {
        assert!(none[*name].is_null(), "{name}");
    }
}

#[test]
fn present_load_counts_presented_frames_and_those_slower_than_a_60_hz_composite() {
    let mut slow = frame(1, T0, Some(0.0), Outcome::Presented);
    slow.presented_us = slow.decoded_us.map(|decoded| decoded + SLOW_PRESENT_US + 1);
    let mut on_time = frame(2, T0, Some(0.0), Outcome::Presented);
    on_time.presented_us = on_time.decoded_us.map(|decoded| decoded + SLOW_PRESENT_US);
    let mut skipped = frame(3, T0, None, Outcome::Skipped);
    skipped.presented_us = None;
    assert_eq!(present_load(&[slow, on_time, skipped]), (2, 1));
}
