//! Layout in DIPs and the pixels it becomes at 100, 150 and 200 percent.

use super::*;

const SCALES: [u32; 3] = [96, 144, 192];

#[test]
fn rectangles_that_touch_in_dips_touch_in_pixels_at_every_scale() {
    for dpi in [96, 120, 144, 168, 192] {
        let scale = Scale::from_dpi(dpi);
        let a = scale.rect(Rect::new(10.5, 7.25, 33.3, 28.0));
        let b = scale.rect(Rect::new(10.5 + 33.3, 7.25, 41.1, 28.0));
        assert_eq!(a.right, b.left, "at {dpi} dpi");
        assert_eq!(
            a.bottom,
            scale.rect(Rect::new(0.0, 7.25 + 28.0, 1.0, 1.0)).top,
            "at {dpi} dpi"
        );
    }
}

#[test]
fn a_control_answers_the_pointer_over_exactly_the_pixels_it_is_painted_on() {
    // 10.5 to 30.5 DIPs is 11..31 pixels at 100 percent (a half rounds away from zero),
    // 16..46 at 150 and 21..61 at 200.
    let edges = [(96, 11, 31), (144, 16, 46), (192, 21, 61)];
    for (dpi, left, right) in edges {
        let mut kit = kit_at(dpi);
        kit.window_focus(true);
        let spec = ButtonSpec::new(
            "Go",
            Content::Text("Go".into()),
            Rect::new(10.5, 10.0, 20.0, 28.0),
        );
        kit.add_button(kit.root(), spec).unwrap();
        let y = Scale::from_dpi(dpi).px(24.0);
        let mut hit = |x: i32| !click(&mut kit, PxPoint { x, y }).is_empty();
        assert!(!hit(left - 1), "just left of the button at {dpi} dpi");
        assert!(hit(left), "first pixel at {dpi} dpi");
        assert!(hit(right - 1), "last pixel at {dpi} dpi");
        assert!(!hit(right), "just right of the button at {dpi} dpi");
    }
}

#[test]
fn the_same_place_on_a_slider_is_the_same_value_at_every_scale() {
    for dpi in SCALES {
        let scale = Scale::from_dpi(dpi);
        let mut kit = kit_at(dpi);
        kit.window_focus(true);
        let slider = slider(&mut kit);
        // The slider spans 20 to 220 DIPs and its 16.8 DIP thumb's centre runs from 28.4
        // to 211.6, so 120 DIPs is the middle of the range.
        let at = PxPoint {
            x: scale.px(120.0),
            y: scale.px(264.0),
        };
        let events = click(&mut kit, at);
        assert_eq!(
            signals(&events),
            Vec::<(ControlId, Signal)>::new(),
            "50 is where it starts, at {dpi} dpi"
        );
        let at = PxPoint {
            x: scale.px(28.4 + 183.2 * 0.8),
            y: scale.px(264.0),
        };
        let events = click(&mut kit, at);
        assert_eq!(
            signals(&events),
            vec![(slider, Signal::ValueChanged(80.0))],
            "at {dpi} dpi"
        );
    }
}

#[test]
fn a_larger_text_size_makes_controls_taller_and_never_shorter_than_28() {
    assert_eq!(Metrics::new(100).control_height(), 28.0);
    let mut last = 0.0;
    for percent in (100..=225).step_by(25) {
        let m = Metrics::new(percent);
        assert!(
            m.control_height() >= m.body_size() * 1.4,
            "a line of text fits at {percent} percent"
        );
        assert!(m.control_height() >= last);
        last = m.control_height();
    }
    assert!(Metrics::new(200).control_height() > 28.0);
    assert_eq!(
        Metrics::new(999),
        Metrics::new(225),
        "the setting is bounded as Windows bounds it"
    );
}
