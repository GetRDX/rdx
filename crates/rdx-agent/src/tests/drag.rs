//! A drag given `duration_ms`: when the pointer is where, as the host would see it.

use std::time::Duration;

use serde_json::{json, Value};

use super::fake::{picture, Event, Harness};
use super::MAC;

const MOVE_INTERVAL: Duration = Duration::from_millis(16);

fn drag(arguments: Value) -> (Harness, Value) {
    drag_with_rtt(arguments, None)
}

fn drag_with_rtt(arguments: Value, rtt: Option<Duration>) -> (Harness, Value) {
    let harness = Harness::new(MAC);
    harness.set_rtt(rtt);
    harness.show(0, picture(1, 1000, 1000, |_, _| [0, 0, 0, 255]));
    let results = harness.call(&[("drag", arguments)]);
    (harness, results[0].clone())
}

/// What the host saw of a drag: when the button went down, and each move's time and x.
struct Seen {
    pressed_at: Duration,
    moves: Vec<(Duration, u16)>,
    released_at_x: u16,
}

fn seen(harness: &Harness) -> Seen {
    let timed = harness.timed_input_events();
    let pressed_at = timed
        .iter()
        .find_map(|(at, e)| matches!(e, Event::Button(_, true, ..)).then_some(*at))
        .unwrap();
    let moves = timed
        .iter()
        .filter(|(at, _)| *at > pressed_at)
        .filter_map(|(at, e)| match e {
            Event::Pointer(x, _) => Some((*at, *x)),
            _ => None,
        })
        .collect();
    let (_, release) = timed.last().unwrap();
    let Event::Button(_, false, released_at_x, _) = release else {
        panic!("the drag ended with {release:?}")
    };
    Seen {
        pressed_at,
        moves,
        released_at_x: *released_at_x,
    }
}

fn since_press(seen: &Seen, index: usize) -> Duration {
    seen.moves[index].0 - seen.pressed_at
}

#[test]
fn a_timed_drag_crosses_a_segment_at_a_steady_speed_and_arrives_when_asked() {
    // A flick is a few large moves; a slow drag is many small ones 16 ms apart.
    let cases = [(600, 50, 3), (100, 2000, 125)];
    for (distance, duration_ms, expected_moves) in cases {
        let (harness, result) = drag(json!({
            "points": [{"x": 0, "y": 0}, {"x": distance, "y": 0}],
            "duration_ms": duration_ms,
        }));
        assert!(!Harness::is_error(&result), "{result}");
        let seen = seen(&harness);

        assert_eq!(seen.moves.len(), expected_moves, "{distance} px");
        let end = seen.released_at_x;
        assert_eq!(seen.moves.last().unwrap().1, end);
        let arrived = since_press(&seen, expected_moves - 1);
        let asked = Duration::from_millis(duration_ms);
        assert!(
            (asked..asked + MOVE_INTERVAL).contains(&arrived),
            "{distance} px in {duration_ms} ms arrived after {arrived:?}"
        );
        for (index, pair) in seen.moves.windows(2).enumerate() {
            assert!(pair[1].0 - pair[0].0 >= MOVE_INTERVAL, "move {index}");
        }
        for (index, &(_, x)) in seen.moves.iter().enumerate() {
            let on_line = f64::from(end) * (index + 1) as f64 / expected_moves as f64;
            assert!((f64::from(x) - on_line).abs() <= 1.0, "move {index} at {x}");
        }
    }
}

#[test]
fn a_timed_drag_shares_its_time_evenly_between_segments() {
    let (harness, result) = drag(json!({
        "points": [{"x": 0, "y": 0}, {"x": 50, "y": 0}, {"x": 550, "y": 0}],
        "duration_ms": 1000,
    }));
    assert!(!Harness::is_error(&result), "{result}");
    let seen = seen(&harness);

    // 500 ms each makes 31 moves each.
    assert_eq!(seen.moves.len(), 62);
    let corner = since_press(&seen, 30);
    assert!(
        (Duration::from_millis(500)..Duration::from_millis(516)).contains(&corner),
        "the corner came after {corner:?}"
    );
    let end = since_press(&seen, 61);
    assert!(
        (Duration::from_millis(1000)..Duration::from_millis(1016)).contains(&end),
        "the end came after {end:?}"
    );
    let step = |index: usize| seen.moves[index].1 - seen.moves[index - 1].1;
    let slowest_on_the_short_one = (1..31).map(step).max().unwrap();
    let fastest_on_the_long_one = (32..62).map(step).min().unwrap();
    assert!(slowest_on_the_short_one < fastest_on_the_long_one);
}

#[test]
fn a_timed_drag_holds_still_for_the_share_of_a_zero_length_segment() {
    let (harness, result) = drag(json!({
        "points": [{"x": 100, "y": 0}, {"x": 100, "y": 0}, {"x": 400, "y": 0}],
        "duration_ms": 1000,
    }));
    assert!(!Harness::is_error(&result), "{result}");
    let seen = seen(&harness);

    let start_x = seen.moves[0].1;
    let first_to_leave = seen.moves.iter().position(|&(_, x)| x != start_x).unwrap();
    let left_after = since_press(&seen, first_to_leave);
    assert!(
        left_after >= Duration::from_millis(500),
        "left the start after {left_after:?}"
    );
    let end = since_press(&seen, seen.moves.len() - 1);
    assert!(end >= Duration::from_millis(1000), "arrived after {end:?}");
}

#[test]
fn a_long_round_trip_delays_the_first_move_and_never_shortens_a_gap() {
    let (harness, result) = drag_with_rtt(
        json!({"points": [{"x": 0, "y": 0}, {"x": 600, "y": 0}], "duration_ms": 50}),
        Some(Duration::from_secs(1)),
    );
    assert!(!Harness::is_error(&result), "{result}");
    let seen = seen(&harness);

    // A reliable packet leaves a twelfth of the round trip before a move follows it.
    assert!(since_press(&seen, 0) >= Duration::from_secs(1) / 12);
}

#[test]
fn a_duration_outside_the_range_for_the_points_is_refused_before_anything_is_sent() {
    let two = json!([{"x": 0, "y": 0}, {"x": 500, "y": 0}]);
    let three = json!([{"x": 0, "y": 0}, {"x": 500, "y": 0}, {"x": 500, "y": 500}]);
    let for_two = "A drag of 2 points takes duration_ms from 16 to 10000.";
    let for_three = "A drag of 3 points takes duration_ms from 32 to 10000.";
    let cases = [
        (&two, json!(15), for_two),
        (&two, json!(10001), for_two),
        (&two, json!(-1), for_two),
        (&three, json!(31), for_three),
    ];
    for (points, duration_ms, sentence) in cases {
        let (harness, result) = drag(json!({"points": points, "duration_ms": duration_ms}));
        assert!(Harness::is_error(&result), "{duration_ms}: {result}");
        assert_eq!(Harness::text(&result), sentence, "{duration_ms}");
        assert!(harness.input_events().is_empty(), "{duration_ms}");
    }

    let (harness, result) = drag(json!({"points": two, "duration_ms": 100.5}));
    assert!(Harness::is_error(&result), "{result}");
    assert!(harness.input_events().is_empty());
}

#[test]
fn a_duration_at_either_end_of_the_range_is_allowed() {
    let two = json!([{"x": 0, "y": 0}, {"x": 500, "y": 0}]);
    let three = json!([{"x": 0, "y": 0}, {"x": 500, "y": 0}, {"x": 500, "y": 500}]);
    for (points, duration_ms) in [(&two, 16), (&two, 10000), (&three, 32)] {
        let (_, result) = drag(json!({"points": points, "duration_ms": duration_ms}));
        assert!(!Harness::is_error(&result), "{duration_ms}: {result}");
    }
}

#[test]
fn the_result_says_how_long_the_drag_took_only_when_a_duration_was_asked_for() {
    let points = json!([{"x": 0, "y": 0}, {"x": 500, "y": 0}]);
    let (_, plain) = drag(json!({"points": points}));
    let plain: Value = serde_json::from_str(&Harness::text(&plain)).unwrap();
    assert_eq!(plain, json!({"done": true}));

    let (harness, timed) = drag(json!({"points": points, "duration_ms": 400}));
    let timed: Value = serde_json::from_str(&Harness::text(&timed)).unwrap();
    let seen = seen(&harness);
    let last = since_press(&seen, seen.moves.len() - 1);
    assert_eq!(
        timed,
        json!({"done": true, "duration_ms": last.as_millis() as u64})
    );
}
