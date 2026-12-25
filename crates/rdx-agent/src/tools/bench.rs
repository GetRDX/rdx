//! Where a screenshot's time goes, stage by stage, on a desktop-like picture. A measurement,
//! not a test: `cargo test -p rdx-agent --lib screenshot_stages -- --ignored --nocapture`,
//! in the profile to be measured.

use std::sync::Arc;
use std::time::{Duration, Instant};

use openh264::encoder::{Encoder, EncoderConfig};
use openh264::formats::{RgbSliceU8, YUVBuffer};
use openh264::OpenH264API;

use super::picture::{self, Rect};
use super::{Content, ToolOutput};
use crate::driver::Frame;
use crate::headless::decode::Decoder;

const RUNS: usize = 5;

/// A desktop: a soft gradient, flat windows, and lines of glyph-like strokes that give the
/// encoders the hard edges text gives them.
fn desktop(width: u32, height: u32) -> Frame {
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            rgba.extend_from_slice(&desktop_pixel(x, y, width, height));
        }
    }
    Frame {
        id: 1,
        width,
        height,
        rgba: Arc::new(rgba),
    }
}

fn desktop_pixel(x: u32, y: u32, width: u32, height: u32) -> [u8; 4] {
    let in_window =
        (width / 8..width * 5 / 8).contains(&x) && (height / 6..height * 5 / 6).contains(&y);
    if !in_window {
        let r = (40 + 80 * x / width) as u8;
        let b = (90 + 100 * y / height) as u8;
        return [r, 60, b, 255];
    }
    let (cell_x, cell_y) = (x / 8, y / 14);
    let (in_x, in_y) = (x % 8, y % 14);
    let seed = cell_x.wrapping_mul(2_654_435_761) ^ cell_y.wrapping_mul(40_503);
    let is_glyph = seed % 7 != 0 && (3..12).contains(&in_y);
    let stroke =
        (seed >> (in_x + in_y)) & 1 == 1 && (in_x == 1 || in_x == 5 || in_y == 3 || in_y == 11);
    if is_glyph && stroke {
        [30, 30, 30, 255]
    } else {
        [250, 250, 248, 255]
    }
}

fn median<T>(mut work: impl FnMut() -> T) -> Duration {
    let mut times: Vec<Duration> = (0..RUNS)
        .map(|_| {
            let start = Instant::now();
            std::hint::black_box(work());
            start.elapsed()
        })
        .collect();
    times.sort();
    times[RUNS / 2]
}

fn report(case: &str, stage: &str, time: Duration, size: Option<usize>) {
    let ms = time.as_secs_f64() * 1000.0;
    match size {
        Some(bytes) => println!("{case:<28} {stage:<10} {ms:>9.1} ms  {bytes} bytes"),
        None => println!("{case:<28} {stage:<10} {ms:>9.1} ms"),
    }
}

fn stages(case: &str, frame: &Frame, rect: Rect, max_edge: u32) {
    let image = picture::scaled(frame, rect, max_edge);
    report(
        case,
        "scale",
        median(|| picture::scaled(frame, rect, max_edge)),
        None,
    );
    let png = picture::png(&image).unwrap();
    report(
        case,
        "png",
        median(|| picture::png(&image)),
        Some(png.len()),
    );
    let jpeg = picture::jpeg(&image).unwrap();
    report(
        case,
        "jpeg",
        median(|| picture::jpeg(&image)),
        Some(jpeg.len()),
    );
    let output = || ToolOutput {
        content: vec![
            Content::Image {
                data: png.clone(),
                mime_type: "image/png",
            },
            Content::Text("{}".into()),
        ],
        is_error: false,
    };
    let reply = output();
    let line = reply.to_json().to_string();
    report(
        case,
        "base64+json",
        median(|| reply.to_json().to_string()),
        Some(line.len()),
    );
    report(case, "print", median(|| picture::print(frame, rect)), None);
}

/// `frame` as the headless driver holds it after a host's encoder and its decoder: the
/// picture an agent's screenshot is really made of. Times the decode and the conversion.
fn through_h264(frame: &Frame) -> Frame {
    let (width, height) = (frame.width as usize, frame.height as usize);
    let rgb: Vec<u8> = frame
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|&[r, g, b, _]| [r, g, b])
        .collect();
    let source = YUVBuffer::from_rgb_source(RgbSliceU8::new(&rgb, (width, height)));
    let config = EncoderConfig::new().skip_frames(false);
    let mut encoder = Encoder::with_api_config(OpenH264API::from_source(), config).unwrap();
    let unit = encoder.encode(&source).unwrap().to_vec();
    let case = format!("{width}x{height} h264");
    report(
        &case,
        "decode",
        median(|| {
            let mut decoder = Decoder::new().unwrap();
            decoder.decode(1, &unit, false).unwrap().len()
        }),
        Some(unit.len()),
    );
    let mut rgba = Vec::new();
    report(
        &case,
        "decode to rgba",
        median(|| {
            let mut decoder = Decoder::new().unwrap();
            rgba = decoder
                .decode(1, &unit, true)
                .unwrap()
                .pop()
                .unwrap()
                .rgba
                .unwrap();
        }),
        None,
    );
    Frame {
        rgba: Arc::new(rgba),
        ..frame.clone()
    }
}

#[test]
#[ignore = "a measurement; run it by name with --ignored --nocapture"]
fn screenshot_stages() {
    let hd = desktop(1280, 720);
    stages("1280x720 whole", &hd, Rect::whole(1280, 720), 1280);
    let decoded = through_h264(&hd);
    stages(
        "1280x720 decoded whole",
        &decoded,
        Rect::whole(1280, 720),
        1280,
    );
    stages(
        "1280x720 region 640x200",
        &hd,
        Rect {
            x: 100,
            y: 200,
            width: 640,
            height: 200,
        },
        1280,
    );
    let large = desktop(2560, 1440);
    stages(
        "2560x1440 whole to 1280",
        &large,
        Rect::whole(2560, 1440),
        1280,
    );
}
