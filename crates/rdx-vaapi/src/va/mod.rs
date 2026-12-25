//! The libva side, Linux only: libva opened at run time, a display on a GPU render node, and the
//! encoder and decoder sessions on it.

pub(crate) mod decoder;
mod display;
pub(crate) mod encoder;
mod ffi;
mod library;
pub(crate) mod vpp;

use crate::probe::{choose_decoder, choose_encoder, Probe};
use display::{render_nodes, Display};

// The encoder and decoder are Send (docs/linux-vaapi.md): a host or frame sink moves each onto a
// thread of its own.
const _: () = {
    const fn is_send<T: Send>() {}
    is_send::<encoder::Encoder>();
    is_send::<decoder::Decoder>();
    is_send::<decoder::DmabufPicture>();
    is_send::<decoder::DecodedPicture>();
};

pub(crate) use display::{probe_av1, probe_hevc};

/// The first render node whose driver encodes H.264, or else the first node's answers.
pub(crate) fn probe() -> Probe {
    let unavailable = |reason: crate::Unavailable| Probe {
        device: None,
        driver: None,
        encode: Err(reason.clone()),
        decode: Err(reason),
    };
    let lib = match library::library() {
        Ok(lib) => lib,
        Err(reason) => return unavailable(reason),
    };
    let mut first = None;
    for path in render_nodes() {
        let probe = match Display::open(lib, &path) {
            Ok(display) => {
                let found = display.capabilities();
                Probe {
                    device: Some(path),
                    encode: choose_encoder(&found, &display.driver),
                    decode: choose_decoder(&found, &display.driver),
                    driver: Some(display.driver.clone()),
                }
            }
            Err(reason) => Probe {
                device: Some(path),
                ..unavailable(reason)
            },
        };
        if probe.encode.is_ok() {
            return probe;
        }
        first.get_or_insert(probe);
    }
    first.unwrap_or_else(|| unavailable(crate::Unavailable::NoRenderNode))
}

/// The VA profile of an H.264 profile.
fn va_profile(profile: crate::Profile) -> ffi::VAProfile {
    match profile {
        crate::Profile::ConstrainedBaseline => ffi::VA_PROFILE_H264_CONSTRAINED_BASELINE,
        crate::Profile::Main => ffi::VA_PROFILE_H264_MAIN,
        crate::Profile::High => ffi::VA_PROFILE_H264_HIGH,
    }
}

/// The tests' reading of va.h's bitfields: `unsigned int` fields packed as GCC lays them out on
/// a little-endian target, the first declared at bit 0. Each test lists a union's fields in
/// the header's own order, so a shift that drifts from the header shows.
#[cfg(test)]
pub(crate) fn pack_bitfields(fields: &[(u32, u32)]) -> u32 {
    let mut packed = 0u32;
    let mut at = 0;
    for &(width, value) in fields {
        assert!(value < 1 << width, "{value} does not fit {width} bits");
        packed |= value << at;
        at += width;
    }
    assert!(at <= 32);
    packed
}
