//! `native_screenshot` as an agent meets it: the host's pixels in a result, against a driver
//! that answers with scripted stills.

use serde_json::{json, Value};

use super::fake::{has_chunk, host_png, still, Event, Harness};
use super::MAC;
use crate::driver::{StillTarget, NO_NATIVE_STILLS};

const TOOL: &str = "native_screenshot";

fn gradient(x: u32, y: u32) -> [u8; 3] {
    [x as u8, y as u8, (x + y) as u8]
}

/// What the harness's driver was asked for, in order.
fn asked(harness: &Harness) -> Vec<StillTarget> {
    harness
        .events()
        .into_iter()
        .filter_map(|event| match event {
            Event::Stills(target) => Some(target),
            _ => None,
        })
        .collect()
}

/// A harness whose host sends one 40 by 30 gradient of display 1.
fn with_one_still() -> (Harness, Vec<u8>) {
    let harness = Harness::new(MAC);
    let png = host_png(40, 30, gradient);
    harness.script_stills(vec![still(Some(1), 40, 30, png.clone())], 25);
    (harness, png)
}

fn described(result: &Value) -> Value {
    serde_json::from_str(&Harness::text(result)).unwrap()
}

#[test]
fn the_target_is_the_apps_window_in_an_app_session_and_else_the_display_shown() {
    let call = |harness: &Harness, arguments: Value| {
        let result = harness.call(&[(TOOL, arguments)]);
        assert!(!Harness::is_error(&result[0]), "{}", result[0]);
    };

    let (desktop, _) = with_one_still();
    call(&desktop, json!({}));
    call(&desktop, json!({"target": "display", "display": 2}));
    call(&desktop, json!({"target": "all"}));
    call(&desktop, json!({"target": "app"}));
    assert_eq!(
        asked(&desktop),
        [
            StillTarget::Display(None),
            StillTarget::Display(Some(2)),
            StillTarget::AllDisplays,
            StillTarget::App,
        ]
    );

    let (app, _) = with_one_still();
    app.show_app("com.example.Listed");
    call(&app, json!({}));
    call(&app, json!({"target": "display"}));
    assert_eq!(asked(&app), [StillTarget::App, StillTarget::Display(None)]);
}

#[test]
fn an_argument_that_cannot_be_right_is_refused_before_the_host_is_asked() {
    let region = json!({"x": 0, "y": 0, "w": 4, "h": 4});
    let cases = [
        (
            false,
            json!({"max_edge": 63}),
            "max_edge is from 64 to 16384",
        ),
        (
            false,
            json!({"max_edge": 16385}),
            "max_edge is from 64 to 16384",
        ),
        (
            false,
            json!({"target": "all", "region": region}),
            "region does not go with target all",
        ),
        (
            false,
            json!({"target": "app", "display": 1}),
            "display goes only with target display",
        ),
        (
            true,
            json!({"display": 1}),
            "display goes only with target display",
        ),
        (
            false,
            json!({"region": {"x": 0, "y": 0, "w": 0, "h": 4}}),
            "at least one pixel",
        ),
        (false, json!({"target": "window"}), "Invalid arguments"),
        (false, json!({"zoom": 2}), "Invalid arguments"),
        (
            false,
            json!({"region": {"x": 0, "y": 0, "w": 4}}),
            "Invalid arguments",
        ),
    ];
    for (is_app_session, arguments, sentence) in cases {
        let (harness, _) = with_one_still();
        if is_app_session {
            harness.show_app("com.example.Listed");
        }
        let result = harness.call(&[(TOOL, arguments.clone())]);
        assert!(Harness::is_error(&result[0]), "{arguments}: {}", result[0]);
        assert!(
            Harness::text(&result[0]).contains(sentence),
            "{arguments}: {}",
            Harness::text(&result[0])
        );
        assert!(asked(&harness).is_empty(), "{arguments}");
    }
}

#[test]
fn without_a_region_or_a_reduction_the_hosts_bytes_arrive_untouched() {
    let (harness, png) = with_one_still();
    // A max_edge the image already fits in scales nothing, so it is not re-encoded either.
    let results = harness.call(&[(TOOL, json!({})), (TOOL, json!({"max_edge": 64}))]);

    for result in &results {
        assert!(!Harness::is_error(result), "{result}");
        assert_eq!(Harness::image_bytes(result), std::slice::from_ref(&png));
        let image = &described(result)["images"][0];
        assert_eq!(image["bytes"], png.len());
        assert_eq!(image["exact"], true);
    }
    assert_eq!(described(&results[0])["elapsed_ms"], 25);
}

#[test]
fn a_region_is_cut_in_the_native_pixels_and_stays_exact() {
    let (harness, png) = with_one_still();
    let results = harness.call(&[(TOOL, json!({"region": {"x": 5, "y": 7, "w": 10, "h": 4}}))]);

    assert!(!Harness::is_error(&results[0]), "{}", results[0]);
    let (width, height, pixels) = Harness::png(&results[0]);
    assert_eq!((width, height), (10, 4));
    let expected: Vec<u8> = (7..11)
        .flat_map(|y| (5..15).flat_map(move |x| gradient(x, y)))
        .collect();
    assert_eq!(pixels, expected);
    let bytes = &Harness::image_bytes(&results[0])[0];
    assert_ne!(bytes, &png);
    assert!(has_chunk(bytes, b"sRGB"));
    assert_eq!(
        described(&results[0])["images"][0],
        json!({
            "target": "display", "display": 1, "width": 10, "height": 4,
            "native_width": 40, "native_height": 30, "bytes": bytes.len(), "exact": true,
        })
    );
}

#[test]
fn a_region_outside_the_image_is_refused_with_the_images_size() {
    for region in [
        json!({"x": 35, "y": 0, "w": 10, "h": 5}),
        json!({"x": 0, "y": 28, "w": 5, "h": 5}),
        json!({"x": 4_294_967_295_u64, "y": 0, "w": 5, "h": 5}),
    ] {
        let (harness, _) = with_one_still();
        let results = harness.call(&[(TOOL, json!({"region": region}))]);
        assert!(Harness::is_error(&results[0]), "{region}: {}", results[0]);
        assert!(
            Harness::text(&results[0]).contains("40 by 30"),
            "{}",
            Harness::text(&results[0])
        );
    }
}

#[test]
fn max_edge_scales_down_after_the_region_and_says_the_result_is_not_exact() {
    let harness = Harness::new(MAC);
    let png = host_png(200, 100, |_, _| [30, 60, 90]);
    harness.script_stills(vec![still(Some(1), 200, 100, png)], 10);
    let results = harness.call(&[
        (TOOL, json!({"max_edge": 64})),
        (
            TOOL,
            json!({"max_edge": 64, "region": {"x": 0, "y": 0, "w": 100, "h": 50}}),
        ),
    ]);

    let (width, height, pixels) = Harness::png(&results[0]);
    assert_eq!((width, height), (64, 32));
    assert!(pixels.chunks(3).all(|pixel| pixel == [30, 60, 90]));
    assert!(has_chunk(&Harness::image_bytes(&results[0])[0], b"sRGB"));
    let image = &described(&results[0])["images"][0];
    assert_eq!(image["width"], 64);
    assert_eq!(image["height"], 32);
    assert_eq!(image["native_width"], 200);
    assert_eq!(image["native_height"], 100);
    assert_eq!(image["exact"], false);

    // The longer side of the region, 100, is what is brought down to 64.
    let image = &described(&results[1])["images"][0];
    assert_eq!(
        (image["width"].as_u64(), image["height"].as_u64()),
        (Some(64), Some(32))
    );
    assert_eq!(image["exact"], false);
}

#[test]
fn all_displays_come_as_one_image_each_and_then_the_text() {
    let harness = Harness::new(MAC);
    let first = host_png(40, 30, gradient);
    let second = host_png(24, 16, |x, y| gradient(y, x));
    harness.script_stills(
        vec![
            still(Some(1), 40, 30, first.clone()),
            still(Some(2), 24, 16, second.clone()),
        ],
        1840,
    );
    let results = harness.call(&[(TOOL, json!({"target": "all"}))]);

    let kinds: Vec<&str> = results[0]["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["type"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["image", "image", "text"]);
    assert_eq!(
        Harness::image_bytes(&results[0]),
        [first.clone(), second.clone()]
    );
    assert_eq!(
        described(&results[0]),
        json!({
            "images": [
                {"target": "display", "display": 1, "width": 40, "height": 30,
                 "native_width": 40, "native_height": 30, "bytes": first.len(), "exact": true},
                {"target": "display", "display": 2, "width": 24, "height": 16,
                 "native_width": 24, "native_height": 16, "bytes": second.len(), "exact": true},
            ],
            "elapsed_ms": 1840,
        })
    );
}

#[test]
fn an_application_window_is_described_without_a_display() {
    let harness = Harness::new(MAC);
    harness.show_app("com.example.Listed");
    let png = host_png(40, 30, gradient);
    harness.script_stills(vec![still(None, 40, 30, png)], 3);
    let results = harness.call(&[(TOOL, json!({}))]);

    let image = &described(&results[0])["images"][0];
    assert_eq!(image["target"], "app");
    assert!(image.get("display").is_none(), "{image}");
}

#[test]
fn what_the_driver_refuses_with_is_the_agents_error() {
    let harness = Harness::new(MAC);
    harness.refuse_stills(NO_NATIVE_STILLS);
    let results = harness.call(&[(TOOL, json!({}))]);

    assert!(Harness::is_error(&results[0]), "{}", results[0]);
    assert_eq!(Harness::text(&results[0]), NO_NATIVE_STILLS);
}

#[test]
fn a_picture_that_is_not_the_png_the_host_declared_is_refused_when_it_must_be_read() {
    let harness = Harness::new(MAC);
    let png = host_png(20, 20, gradient);
    harness.script_stills(
        vec![
            still(Some(1), 40, 30, png),
            still(Some(2), 40, 30, b"not a png".to_vec()),
        ],
        1,
    );
    let region = json!({"x": 0, "y": 0, "w": 4, "h": 4});
    // Declared 40 by 30: the first one's header says 20 by 20.
    let wrong_size = harness.call(&[(
        TOOL,
        json!({"target": "display", "display": 1, "region": region}),
    )]);
    assert!(Harness::is_error(&wrong_size[0]), "{}", wrong_size[0]);

    let harness = Harness::new(MAC);
    harness.script_stills(vec![still(Some(2), 40, 30, b"not a png".to_vec())], 1);
    let unreadable = harness.call(&[(TOOL, json!({"region": region}))]);
    assert!(Harness::is_error(&unreadable[0]), "{}", unreadable[0]);
}

/// A native screenshot is for looking: the points of the actions after it are read in the
/// last `screenshot`, whatever size the native image had.
#[test]
fn a_native_screenshot_does_not_move_the_coordinates_of_later_actions() {
    let harness = Harness::new(MAC);
    harness.show(0, super::picture(1, 2560, 1600, |_, _| [10, 20, 30, 255]));
    harness.script_stills(vec![still(Some(1), 40, 30, host_png(40, 30, gradient))], 1);
    let results = harness.call(&[
        ("screenshot", json!({})),
        (TOOL, json!({"region": {"x": 0, "y": 0, "w": 10, "h": 10}})),
        ("click", json!({"x": 640, "y": 400})),
    ]);

    assert!(!Harness::is_error(&results[1]), "{}", results[1]);
    assert!(!Harness::is_error(&results[2]), "{}", results[2]);
    assert_eq!(
        harness.input_events()[0],
        Event::Pointer(32768, 32768),
        "the click is read in the 1280 by 800 screenshot"
    );
}

/// A solid-colour RGB PNG of `width` by `height`, written a row at a time: a few tens of
/// kilobytes whatever its size.
fn solid_png(width: u32, height: u32) -> Vec<u8> {
    use std::io::Write;
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().unwrap();
    {
        let mut stream = writer.stream_writer().unwrap();
        let row = vec![40u8; width as usize * 3];
        for _ in 0..height {
            stream.write_all(&row).unwrap();
        }
        stream.finish().unwrap();
    }
    writer.finish().unwrap();
    bytes
}

#[test]
fn a_picture_too_large_to_decode_is_refused_when_it_must_be_cut_or_scaled_and_else_passes() {
    let harness = Harness::new(MAC);
    let png = solid_png(16384, 16384);
    assert!(png.len() < 1 << 20, "{}", png.len());
    harness.script_stills(vec![still(Some(1), 16384, 16384, png.clone())], 1);
    let results = harness.call(&[
        (TOOL, json!({"region": {"x": 0, "y": 0, "w": 8, "h": 8}})),
        (TOOL, json!({"max_edge": 1024})),
        (TOOL, json!({})),
    ]);

    for result in &results[..2] {
        assert!(Harness::is_error(result), "{result}");
        assert_eq!(
            Harness::text(result),
            "The host's picture is too large to cut or scale: take it without region or \
             max_edge."
        );
    }
    assert_eq!(Harness::image_bytes(&results[2]), [png]);
}

/// The host sends whatever colour type its encoder chose (macOS ImageIO most likely RGBA),
/// and a cut must read each the same way.
#[test]
fn a_region_is_cut_right_from_every_colour_type_the_decoder_reads() {
    use png::{BitDepth, ColorType};
    // (colour type, depth, samples a pixel, the RGB the cut must show for a pixel).
    type Case = (ColorType, BitDepth, usize, fn([u8; 4]) -> [u8; 3]);
    let cases: [Case; 5] = [
        (ColorType::Rgba, BitDepth::Eight, 4, |p| [p[0], p[1], p[2]]),
        (ColorType::Rgb, BitDepth::Eight, 3, |p| [p[0], p[1], p[2]]),
        (ColorType::Grayscale, BitDepth::Eight, 1, |p| [p[0]; 3]),
        (ColorType::GrayscaleAlpha, BitDepth::Eight, 2, |p| [p[0]; 3]),
        (ColorType::Rgb, BitDepth::Sixteen, 3, |p| [p[0], p[1], p[2]]),
    ];
    for (color, depth, samples, expected) in cases {
        let (width, height) = (20u32, 12u32);
        let sample = |x: u32, y: u32| {
            [
                (x * 11) as u8,
                (y * 17) as u8,
                (x + y * 3) as u8,
                255 - x as u8,
            ]
        };
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, width, height);
        encoder.set_color(color);
        encoder.set_depth(depth);
        let mut writer = encoder.write_header().unwrap();
        let mut data = Vec::new();
        for y in 0..height {
            for x in 0..width {
                for &value in &sample(x, y)[..samples] {
                    data.push(value);
                    if depth == BitDepth::Sixteen {
                        // 16-bit samples are read down to the high byte.
                        data.push(value);
                    }
                }
            }
        }
        writer.write_image_data(&data).unwrap();
        writer.finish().unwrap();

        let harness = Harness::new(MAC);
        harness.script_stills(vec![still(Some(1), width, height, bytes)], 1);
        let results = harness.call(&[(TOOL, json!({"region": {"x": 3, "y": 2, "w": 6, "h": 5}}))]);
        assert!(!Harness::is_error(&results[0]), "{color:?}: {}", results[0]);
        let (cut_width, cut_height, pixels) = Harness::png(&results[0]);
        assert_eq!((cut_width, cut_height), (6, 5), "{color:?}");
        let want: Vec<u8> = (2..7)
            .flat_map(|y| (3..9).flat_map(move |x| expected(sample(x, y))))
            .collect();
        assert_eq!(pixels, want, "{color:?} {depth:?}");
    }
}
