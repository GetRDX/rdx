use super::*;
use std::f64::consts::TAU;
use std::sync::atomic::AtomicBool;

/// The challenge `scripts/audio_challenge.test.mjs` makes of its entropy (bytes 0, 7, 14, ...).
const STEPS: [(u16, u16); AUDIO_STEPS] = [
    (659, 1747),
    (2539, 997),
    (1451, 2801),
    (1999, 1213),
    (823, 2251),
    (3163, 523),
];

const AMPLITUDE: f64 = 0.025;

// What a render makes of the challenge's WAV, left then right.
use crate::testchallenge::pcm as challenge;

/// Feeds whole windows of `left` and `right` from the start until the detector hears the
/// challenge or the samples run out.
fn feed(detector: &mut Detector, left: &[f32], right: &[f32]) -> Detection {
    for (left, right) in left
        .as_chunks::<WINDOW>()
        .0
        .iter()
        .zip(right.as_chunks::<WINDOW>().0)
    {
        detector.consume(left, right).unwrap();
        if detector.result().is_detected() {
            break;
        }
    }
    detector.result()
}

/// A window of one pure tone per channel.
fn tone(left_hz: u16, right_hz: u16) -> ([f32; WINDOW], [f32; WINDOW]) {
    let samples = |hz: u16| {
        let mut window = [0.0f32; WINDOW];
        for (frame, sample) in window.iter_mut().enumerate() {
            *sample = (AMPLITUDE * (TAU * f64::from(hz) * frame as f64 / 48_000.0).sin()) as f32;
        }
        window
    };
    (samples(left_hz), samples(right_hz))
}

fn feed_tone(detector: &mut Detector, step: (u16, u16), windows: usize) {
    let (left, right) = tone(step.0, step.1);
    for _ in 0..windows {
        detector.consume(&left, &right).unwrap();
    }
}

fn silence(detector: &mut Detector, windows: usize) {
    let quiet = [0.0f32; WINDOW];
    for _ in 0..windows {
        detector.consume(&quiet, &quiet).unwrap();
    }
}

/// The detector is `scripts/audio_detector.mjs` rule for rule: the same challenge, played
/// as the script's WAV and cut into windows from its first sample, is heard at the same
/// window with the same purity and ratio as the script's own detector reports for it (node:
/// `analyzed_windows` 104, `minimum_purity` 0.9064559062101597, `minimum_channel_ratio`
/// 10594.782015572871).
#[test]
fn the_challenge_is_heard_in_order_with_the_numbers_the_scripts_detector_gives() {
    let (left, right) = challenge(&STEPS);
    let heard = feed(&mut Detector::new(&STEPS), &left, &right);
    assert!(heard.is_detected(), "{heard:?}");
    assert_eq!(
        (heard.analyzed_windows, heard.resets),
        (104, 0),
        "{heard:?}"
    );
    let close = |value: Option<f64>, expected: f64| {
        let value = value.unwrap();
        ((value - expected) / expected).abs() < 1e-6
    };
    assert!(
        close(heard.min_purity, 0.906_455_906_210_159_7),
        "{heard:?}"
    );
    assert!(close(heard.min_ratio, 10_594.782_015_572_871), "{heard:?}");
}

/// The proof is of stereo: the left tone in the left channel and the right in the right.
/// Swapped channels, one channel played in both, and a mono mix are not the challenge, and
/// neither is the right tones in the wrong order.
#[test]
fn stereo_that_is_swapped_mixed_down_or_out_of_order_is_not_the_challenge() {
    let (left, right) = challenge(&STEPS);
    let mixed: Vec<f32> = left
        .iter()
        .zip(&right)
        .map(|(left, right)| left + right)
        .collect();
    let cases: [(&str, &[f32], &[f32]); 4] = [
        ("swapped", &right, &left),
        ("left in both", &left, &left),
        ("right in both", &right, &right),
        ("mixed down", &mixed, &mixed),
    ];
    for (what, left, right) in cases {
        let heard = feed(&mut Detector::new(&STEPS), left, right);
        assert!(!heard.is_detected(), "{what}: {heard:?}");
        assert_eq!(heard.matched_steps, 0, "{what}: {heard:?}");
    }
    let mut reversed = STEPS;
    reversed.reverse();
    let (left, right) = challenge(&reversed);
    let heard = feed(&mut Detector::new(&STEPS), &left, &right);
    assert!(!heard.is_detected(), "out of order: {heard:?}");
}

/// A step that follows one it was not meant to follow starts the sequence again, and that
/// is counted; the step before, still sounding, is not a break; and twelve windows with
/// nothing in them end a run of steps.
#[test]
fn a_step_out_of_turn_is_a_reset_and_the_step_before_still_sounding_is_not() {
    let mut detector = Detector::new(&STEPS);
    feed_tone(&mut detector, STEPS[0], 3);
    assert_eq!(detector.result().matched_steps, 1);
    feed_tone(&mut detector, STEPS[0], 2);
    assert_eq!(
        (detector.result().matched_steps, detector.result().resets),
        (1, 0)
    );
    feed_tone(&mut detector, STEPS[2], 1);
    assert_eq!(
        (detector.result().matched_steps, detector.result().resets),
        (0, 1)
    );

    feed_tone(&mut detector, STEPS[0], 3);
    assert_eq!(detector.result().matched_steps, 1);
    silence(&mut detector, 12);
    assert_eq!(
        detector.result().resets,
        1,
        "twelve empty windows are a gap"
    );
    silence(&mut detector, 1);
    assert_eq!(
        (detector.result().matched_steps, detector.result().resets),
        (0, 2)
    );
}

#[test]
fn silence_and_tones_that_are_not_the_challenges_are_never_heard() {
    let mut detector = Detector::new(&STEPS);
    silence(&mut detector, 50);
    for _ in 0..40 {
        feed_tone(&mut detector, (433, 3391), 1);
    }
    let heard = detector.result();
    assert_eq!(
        (heard.matched_steps, heard.resets, heard.analyzed_windows),
        (0, 0, 90)
    );
    assert_eq!((heard.min_purity, heard.min_ratio), (None, None));
}

#[test]
fn a_sample_that_is_not_sound_ends_the_analysis_before_it_counts() {
    for bad in [f32::NAN, f32::INFINITY, 1.5, -1.5] {
        let mut detector = Detector::new(&STEPS);
        let mut window = [0.0f32; WINDOW];
        window[1] = bad;
        assert_eq!(
            detector.consume(&window, &[0.0; WINDOW]),
            Err(Invalid),
            "{bad}"
        );
        assert_eq!(
            detector.consume(&[0.0; WINDOW], &window),
            Err(Invalid),
            "{bad}"
        );
        assert_eq!(detector.result().analyzed_windows, 0);
    }
}

#[test]
fn the_tap_hands_the_renders_calls_over_in_order_across_the_end_of_the_ring() {
    let tap = Tap::new();
    let mut out = [0.0f32; 8];
    assert_eq!(tap.pop(&mut out), 0);
    let first: Vec<f32> = (0..TAP_SAMPLES - 3).map(|at| at as f32).collect();
    tap.push(&first);
    let mut drained = vec![0.0f32; TAP_SAMPLES];
    assert_eq!(tap.pop(&mut drained), first.len());
    assert_eq!(drained[..first.len()], first[..]);
    // This call wraps: its first three samples are the ring's last.
    let wrapping = [1.0f32, 2.0, 3.0, 4.0, 5.0, 6.0];
    tap.push(&wrapping);
    assert_eq!(tap.pop(&mut out[..4]), 4);
    assert_eq!(out[..4], wrapping[..4]);
    assert_eq!(tap.pop(&mut out), 2);
    assert_eq!(out[..2], wrapping[4..]);
    assert_eq!(tap.overruns(), 0);
}

/// A render the ring has no room for is let go whole, so what the reader gets is whole
/// calls; it is counted; and the ring takes calls again once the reader made room.
#[test]
fn a_call_the_ring_cannot_hold_is_let_go_whole_and_counted() {
    let tap = Tap::new();
    tap.push(&vec![0.25f32; TAP_SAMPLES]);
    tap.push(&[0.75f32; 2]);
    assert_eq!(tap.overruns(), 1);
    let mut all = vec![0.0f32; TAP_SAMPLES + 8];
    assert_eq!(tap.pop(&mut all), TAP_SAMPLES);
    assert!(all[..TAP_SAMPLES].iter().all(|&sample| sample == 0.25));
    tap.push(&[0.75f32; 2]);
    assert_eq!(tap.pop(&mut all), 2);
    assert_eq!(all[..2], [0.75, 0.75]);
}

/// The render writes while the probe's thread reads, with no lock between them: every call
/// the reader sees is whole, calls come in the order they were made, and each one is either
/// read or counted as let go.
#[test]
fn a_reader_on_another_thread_sees_whole_calls_in_order_and_every_call_is_accounted_for() {
    const CALLS: u32 = 5_000;
    const CALL: usize = 960;
    let tap = Arc::new(Tap::new());
    let is_done = Arc::new(AtomicBool::new(false));
    let writer = {
        let (tap, is_done) = (tap.clone(), is_done.clone());
        std::thread::spawn(move || {
            for call in 0..CALLS {
                tap.push(&[call as f32; CALL]);
            }
            is_done.store(true, Ordering::Release);
        })
    };
    let mut read = Vec::new();
    let mut block = [0.0f32; 1000];
    loop {
        let done = is_done.load(Ordering::Acquire);
        let taken = tap.pop(&mut block);
        read.extend_from_slice(&block[..taken]);
        if done && taken == 0 {
            break;
        }
        std::thread::yield_now();
    }
    writer.join().unwrap();
    assert_eq!(read.len() % CALL, 0, "only whole calls are read");
    let calls = read.as_chunks::<CALL>().0;
    for call in calls {
        assert!(
            call.iter().all(|&sample| sample == call[0]),
            "a call torn apart"
        );
    }
    assert!(
        calls.windows(2).all(|pair| pair[0][0] < pair[1][0]),
        "out of order"
    );
    assert_eq!(calls.len() as u64 + tap.overruns(), u64::from(CALLS));
}
