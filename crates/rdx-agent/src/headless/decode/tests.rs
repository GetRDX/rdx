use super::*;

use openh264::encoder::{Encoder, EncoderConfig, VuiConfig};
use openh264::formats::{RgbSliceU8, YUVBuffer};
use openh264::OpenH264API;

const WIDTH: usize = 64;
const HEIGHT: usize = 48;

/// Key frame then P frames of a picture red on the left and blue on the right.
fn stream(config: EncoderConfig, count: usize) -> Vec<Vec<u8>> {
    let mut rgb = Vec::with_capacity(WIDTH * HEIGHT * 3);
    for _ in 0..HEIGHT {
        for x in 0..WIDTH {
            rgb.extend_from_slice(if x < WIDTH / 2 {
                &[220, 30, 30]
            } else {
                &[30, 30, 220]
            });
        }
    }
    let picture = YUVBuffer::from_rgb_source(RgbSliceU8::new(&rgb, (WIDTH, HEIGHT)));
    let mut encoder = Encoder::with_api_config(OpenH264API::from_source(), config).unwrap();
    (0..count)
        .map(|_| encoder.encode(&picture).unwrap().to_vec())
        .collect()
}

fn near(pixel: &[u8], colour: [u8; 3]) -> bool {
    pixel
        .iter()
        .zip(colour)
        .all(|(&got, wanted)| got.abs_diff(wanted) <= 40)
}

#[test]
fn an_access_unit_splits_at_three_and_four_byte_start_codes_without_trailing_zeros() {
    let unit = [
        0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 3, 0, 0, 1, 0x65, 4, 5, 0, 0,
    ];
    let units = units(&unit);
    assert_eq!(units, [&[0x67, 1, 2][..], &[0x68, 3], &[0x65, 4, 5]]);
    assert_eq!(
        units.iter().map(|unit| unit_type(unit)).collect::<Vec<_>>(),
        [NAL_SPS, NAL_PPS, NAL_IDR]
    );
}

#[test]
fn a_stream_is_read_with_the_colour_its_sps_describes() {
    let tagged = rdx_vaapi::Colour {
        full_range: true,
        matrix: 1,
        primaries: 1,
        transfer: 1,
    };
    assert_eq!(
        Colour::of(tagged),
        Colour {
            matrix: Matrix::Bt709,
            is_full_range: true
        }
    );
    assert_eq!(Colour::of(rdx_vaapi::Colour::UNTAGGED), Colour::UNTAGGED);
}

#[test]
fn i420_planes_with_padded_strides_become_rgba_of_the_picture_alone() {
    // Two by two: white on the top row, black below, with neutral chroma, 4 bytes per row.
    let y = [235, 235, 0, 0, 16, 16, 0, 0];
    let cb = [128, 0];
    let cr = [128, 0];
    let picture = I420 {
        width: 2,
        height: 2,
        y: (&y, 4),
        cb: (&cb, 2),
        cr: (&cr, 2),
    };
    let rgba = i420_to_rgba(&picture, Colour::UNTAGGED).unwrap();
    assert_eq!(
        rgba,
        [255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 0, 255, 0, 0, 0, 255]
    );
    let short = I420 {
        y: (&y[..5], 4),
        ..picture
    };
    assert!(i420_to_rgba(&short, Colour::UNTAGGED).is_none());
}

/// The system's decoder, on the machine the test runs on (Linux needs its openh264).
#[test]
fn the_systems_decoder_shows_a_key_frame_and_the_frames_after_it_in_their_colours() {
    for config in [
        EncoderConfig::new().skip_frames(false),
        EncoderConfig::new()
            .skip_frames(false)
            .vui(VuiConfig::bt709_full()),
    ] {
        let units = stream(config, 3);
        let mut decoder = Decoder::new().unwrap();
        // A decoder may hold a unit's picture until the next unit, so the pictures are
        // collected across the calls: each unit's once, in order, under its own frame id.
        let mut pictures = Vec::new();
        for (index, unit) in units.iter().enumerate() {
            let frame_id = index as u32 + 1;
            let batch = decoder.decode(frame_id, unit, true).unwrap();
            pictures.extend(batch);
        }
        assert_eq!(
            pictures
                .iter()
                .map(|picture| picture.frame_id)
                .collect::<Vec<_>>(),
            [1, 2, 3]
        );
        for picture in &pictures {
            assert_eq!(
                (picture.width, picture.height),
                (WIDTH as u32, HEIGHT as u32)
            );
            if let Some(rgba) = &picture.rgba {
                let pixel = |x: usize| &rgba[(20 * WIDTH + x) * 4..][..3];
                assert!(near(pixel(8), [220, 30, 30]), "{:?}", pixel(8));
                assert!(near(pixel(56), [30, 30, 220]), "{:?}", pixel(56));
            }
        }
        assert!(pictures.last().unwrap().rgba.is_some());
    }
}

#[test]
fn a_slice_before_any_parameter_sets_is_a_broken_stream() {
    let units = stream(EncoderConfig::new().skip_frames(false), 2);
    let mut decoder = Decoder::new().unwrap();
    assert!(decoder.decode(2, &units[1], true).is_err());
    // A unit with no slice in it is no picture, and no fault.
    assert!(decoder
        .decode(3, &[0, 0, 0, 1, 0x09, 0xf0], true)
        .unwrap()
        .is_empty());
}
