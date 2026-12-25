//! The quantiser cap of the system's openh264 (`rdx-openh264`), as its own stream shows it: each
//! slice's QP read from its PPS and slice header by this crate's readers.

use super::pps::Pps;
use super::slice;
use super::sps::Sps;
use crate::annexb::{unit_type, units, NAL_IDR, NAL_PPS, NAL_SLICE, NAL_SPS};
use rdx_openh264::{Encoder, EncoderSettings};

const WIDTH: u32 = 320;
const HEIGHT: u32 = 240;

/// Noise the encoder cannot predict, new in every picture: at a low bit rate only a high QP
/// keeps it within its budget.
fn noise(seed: u32) -> Vec<u8> {
    let mut state = seed.wrapping_mul(2_654_435_761) | 1;
    let mut i420 = vec![0; (WIDTH * HEIGHT * 3 / 2) as usize];
    for sample in &mut i420 {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        *sample = (state >> 24) as u8;
    }
    i420
}

/// The QP of every slice of `frames` pictures coded at 300 kb/s under `max_qp`, and whether
/// each slice was of an IDR picture.
fn slice_qps(max_qp: u8, frames: u32) -> Vec<(bool, i64)> {
    let mut encoder = Encoder::open(EncoderSettings {
        width: WIDTH,
        height: HEIGHT,
        bitrate_bps: 300_000,
        fps: 30,
        max_qp,
    })
    .expect("an encoder");
    let (mut sps, mut pps) = (None, None);
    let mut qps = Vec::new();
    for index in 0..frames {
        let coded = encoder
            .encode(&noise(index), i64::from(index) * 33)
            .expect("coded");
        for unit in units(&coded.data) {
            match unit_type(unit) {
                NAL_SPS => sps = Some(Sps::parse(unit).expect("an SPS")),
                NAL_PPS => pps = Some(Pps::parse(unit).expect("a PPS")),
                NAL_SLICE | NAL_IDR => {
                    let (pps, sps) = (pps.as_ref().unwrap(), sps.as_ref().unwrap());
                    let header = slice::parse(unit, |_| Some((pps, sps))).expect("a slice");
                    let qp = 26 + i64::from(pps.pic_init_qp_minus26) + i64::from(header.qp_delta);
                    qps.push((header.idr, qp));
                }
                _ => {}
            }
        }
    }
    qps
}

/// openh264 keeps every slice, the IDR picture's first, at or under the session's QP cap, on
/// content that takes a QP above it when uncapped.
///
/// Needs openh264 2.3 to 2.6 (Ubuntu and Debian: `libopenh264-7`). Run on arm64 Ubuntu 24.04
/// with 2.4.1 by `cargo test -p rdx-vaapi -- --ignored openh264_keeps`.
#[test]
#[ignore = "needs the system's openh264"]
fn openh264_keeps_every_slice_within_its_qp_cap() {
    let uncapped = slice_qps(51, 6);
    assert!(
        uncapped.iter().any(|&(_, qp)| qp > 30),
        "the content takes a high QP uncapped: {uncapped:?}"
    );
    let capped = slice_qps(30, 6);
    assert!(capped.first().is_some_and(|&(idr, _)| idr), "{capped:?}");
    assert!(
        capped.iter().all(|&(_, qp)| qp <= 30),
        "every slice within the cap: {capped:?}"
    );
}
