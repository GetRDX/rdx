//! Encode, then decode, on a real VA-API device. Ignored by default, since only a Linux machine
//! with a GPU can run it (`cargo test -p rdx-vaapi -- --ignored`).
//!
//! On a machine without VA-API H.264 encode and decode it checks nothing: it prints a line
//! starting `SKIPPED` with the probe's reason and passes, so a run where it passed proves
//! something only where that line is absent.

#![cfg(target_os = "linux")]

use rdx_vaapi::{BgraFrame, Decoder, EncodedFrame, Encoder, EncoderSettings, Nv12Picture};

const WIDTH: u32 = 1280;
const HEIGHT: u32 = 720;

/// The left half one grey, the right half another, so a decoded picture can be checked without
/// comparing it pixel for pixel to a lossy original.
fn halves(width: u32, height: u32, left: u8, right: u8) -> Vec<u8> {
    let mut pixels = Vec::with_capacity((width * height * 4) as usize);
    for _ in 0..height {
        for x in 0..width {
            let grey = if x < width / 2 { left } else { right };
            pixels.extend_from_slice(&[grey, grey, grey, 255]);
        }
    }
    pixels
}

/// The video-range luma of a grey: 16 + grey * 219 / 255, the same under BT.601 and BT.709.
fn luma_of(grey: u8) -> f64 {
    16.0 + f64::from(grey) * 219.0 / 255.0
}

fn mean_luma(picture: &Nv12Picture, x0: u32, x1: u32) -> f64 {
    let mut sum = 0u64;
    for y in 0..picture.height {
        for x in x0..x1 {
            sum += u64::from(picture.data[(y * picture.width + x) as usize]);
        }
    }
    sum as f64 / f64::from((x1 - x0) * picture.height)
}

fn unit_types(frame: &EncodedFrame) -> Vec<u8> {
    let bytes = &frame.data;
    (0..bytes.len().saturating_sub(3))
        .filter(|&at| bytes[at..at + 3] == [0, 0, 1])
        .map(|at| bytes[at + 3] & 0x1f)
        .collect()
}

/// The SPS's level_idc in an access unit: the byte after profile_idc and the constraint flags.
fn level_of(frame: &EncodedFrame) -> Option<u8> {
    let bytes = &frame.data;
    (0..bytes.len().saturating_sub(7))
        .find(|&at| bytes[at..at + 3] == [0, 0, 1] && bytes[at + 3] & 0x1f == 7)
        .map(|at| bytes[at + 6])
}

fn reason<T>(result: &Result<T, rdx_vaapi::Unavailable>) -> String {
    match result {
        Ok(_) => "available".to_owned(),
        Err(reason) => reason.to_string(),
    }
}

fn vaapi_or_skip() -> bool {
    let probe = rdx_vaapi::probe();
    match (&probe.encode, &probe.decode) {
        (Ok(_), Ok(_)) => true,
        (encode, decode) => {
            println!(
                "SKIPPED: nothing was checked; VA-API cannot encode and decode H.264 here \
                 (encode: {}; decode: {})",
                reason(encode),
                reason(decode)
            );
            false
        }
    }
}

#[test]
#[ignore = "needs a GPU whose VA-API driver encodes and decodes H.264"]
fn frames_keep_their_size_and_greys_through_the_gpu_or_skip_without_vaapi() {
    if !vaapi_or_skip() {
        return;
    }
    let settings = EncoderSettings {
        bitrate_bps: 8_000_000,
        fps: 30,
        max_qp: 36,
        intra_period: None,
    };
    let mut encoder = Encoder::open(settings).expect("an encoder opens where the probe found one");
    let mut decoder = Decoder::open().expect("a decoder opens where the probe found one");
    eprintln!(
        "{} on {}: {:?}, {:?}",
        encoder.driver(),
        encoder.device().display(),
        encoder.choice(),
        decoder.choice()
    );

    let shades = [(40u8, 200u8), (200, 40), (120, 120), (40, 200)];
    for (index, &(left, right)) in shades.iter().enumerate() {
        if index == 2 {
            // 720p at 60 is past level 3.1's macroblock rate: the next frame is an IDR picture
            // whose SPS names level 3.2, whoever writes the SPS.
            encoder.set_rate(4_000_000, 60, 40).unwrap();
        }
        let pixels = halves(WIDTH, HEIGHT, left, right);
        let frame = BgraFrame::new(&pixels, WIDTH, HEIGHT, WIDTH as usize * 4).unwrap();
        let encoded = encoder.encode(&frame).unwrap();
        let types = unit_types(&encoded);
        let is_key = index == 0 || index == 2;
        assert_eq!(encoded.key, is_key, "frame {index}");
        if is_key {
            let level = if index == 0 { 31 } else { 32 };
            assert_eq!(level_of(&encoded), Some(level), "frame {index}");
        }
        if is_key {
            let idr = types
                .iter()
                .position(|&kind| kind == 5)
                .expect("a key frame holds an IDR slice");
            assert!(
                types[..idr].contains(&7) && types[..idr].contains(&8),
                "SPS and PPS before the IDR slice: {types:?}"
            );
        } else {
            assert!(
                !types.contains(&5),
                "a P frame holds no IDR slice: {types:?}"
            );
        }

        let picture = decoder
            .decode(&encoded.data)
            .unwrap()
            .expect("each frame decodes to a picture");
        assert_eq!((picture.width, picture.height), (WIDTH, HEIGHT));
        let margin = WIDTH / 8;
        let seen_left = mean_luma(&picture, margin, WIDTH / 2 - margin);
        let seen_right = mean_luma(&picture, WIDTH / 2 + margin, WIDTH - margin);
        assert!(
            (seen_left - luma_of(left)).abs() < 4.0,
            "frame {index}: left {seen_left} for {left}"
        );
        assert!(
            (seen_right - luma_of(right)).abs() < 4.0,
            "frame {index}: right {seen_right} for {right}"
        );
    }

    // A requested key frame, and a new size: each an IDR picture the decoder takes as it comes.
    encoder.request_key_frame();
    let pixels = halves(WIDTH, HEIGHT, 60, 60);
    let frame = BgraFrame::new(&pixels, WIDTH, HEIGHT, WIDTH as usize * 4).unwrap();
    let encoded = encoder.encode(&frame).unwrap();
    assert!(encoded.key);
    assert!(decoder.decode(&encoded.data).unwrap().is_some());
    let (width, height) = (641, 361);
    let pixels = halves(width, height, 90, 90);
    let frame = BgraFrame::new(&pixels, width, height, width as usize * 4).unwrap();
    let encoded = encoder.encode(&frame).unwrap();
    assert!(encoded.key && (encoded.width, encoded.height) == (640, 360));
    let picture = decoder.decode(&encoded.data).unwrap().unwrap();
    assert_eq!((picture.width, picture.height), (640, 360));
}
