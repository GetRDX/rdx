//! H.264 for the headless driver, with the decoder the system already has: VideoToolbox on
//! macOS, Microsoft's Media Foundation decoder on Windows, and the openh264 the user installed
//! through their OS on Linux (opened at run time by `rdx-openh264`). Nothing here compiles a
//! codec of its own: Cisco's patent licence for OpenH264 covers only its own binaries, so a
//! build that compiled it from source could not ship (owner decision, 2026-10-28).
//!
//! Each backend takes one Annex-B access unit with its frame id and gives back every picture
//! the decoder finished with it, each under the frame id of the unit it came from: a decoder
//! may hold a unit's picture and give it out only with a later unit. What every backend shares
//! is here: the check that a slice comes after parameter sets, the
//! colour a stream says it has, and a panic of a backend reading as a broken stream.

use std::panic::{catch_unwind, AssertUnwindSafe};

use crate::nv12::Matrix;

#[cfg(target_os = "macos")]
#[path = "decode/videotoolbox.rs"]
mod backend;

#[cfg(windows)]
#[path = "decode/media_foundation.rs"]
mod backend;

#[cfg(target_os = "linux")]
#[path = "decode/system_openh264.rs"]
mod backend;

#[cfg(test)]
#[path = "decode/tests.rs"]
mod tests;

const NAL_SLICE: u8 = 1;
const NAL_IDR: u8 = 5;
const NAL_SPS: u8 = 7;
const NAL_PPS: u8 = 8;

/// A decoded picture.
pub(crate) struct Decoded {
    /// The frame id of the access unit this picture came from, which is not always the unit
    /// just fed.
    pub frame_id: u32,
    pub width: u32,
    pub height: u32,
    /// `width * height` RGBA pixels; None when it was not asked for.
    pub rgba: Option<Vec<u8>>,
}

/// The colour a stream's newest SPS describes, as the presenters read it: untagged streams
/// are BT.601 in video range (`docs/direct.md` §8.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Colour {
    pub matrix: Matrix,
    pub is_full_range: bool,
}

impl Colour {
    const UNTAGGED: Colour = Colour {
        matrix: Matrix::Bt601,
        is_full_range: false,
    };

    fn of(stream: rdx_vaapi::Colour) -> Colour {
        let matrix = match stream.matrix {
            1 => Matrix::Bt709,
            7 => Matrix::Smpte240,
            9 | 10 => Matrix::Bt2020,
            _ => Matrix::Bt601,
        };
        Colour {
            matrix,
            is_full_range: stream.full_range,
        }
    }
}

/// One stream's decoder. A stream that broke is not decoded again: the caller starts a new
/// decoder at the next key frame.
pub(crate) struct Decoder {
    backend: backend::Backend,
    has_parameter_sets: bool,
    colour: Colour,
}

impl Decoder {
    /// Err says why the system has no decoder to give, in words for the agent's log.
    pub(crate) fn new() -> Result<Self, String> {
        Ok(Self {
            backend: backend::Backend::new()?,
            has_parameter_sets: false,
            colour: Colour::UNTAGGED,
        })
    }

    /// Decodes one access unit, `frame_id` being its id. Gives every picture the decoder
    /// finished with it, oldest first, each with the frame id of its own unit; empty when the
    /// unit had no slice or the decoder still holds its picture. Only the newest picture carries
    /// `rgba`, and only when `wants_rgba`: nobody shows the earlier ones. Err when the stream is
    /// broken here (a slice before any parameter sets, a backend's refusal or panic).
    pub(crate) fn decode(
        &mut self,
        frame_id: u32,
        data: &[u8],
        wants_rgba: bool,
    ) -> Result<Vec<Decoded>, ()> {
        let units = units(data);
        let has = |kind: u8| units.iter().any(|unit| unit_type(unit) == kind);
        if has(NAL_SPS) && has(NAL_PPS) {
            self.has_parameter_sets = true;
        }
        if let Some(colour) = rdx_vaapi::sps_colour(data) {
            self.colour = Colour::of(colour);
        }
        let has_slice = has(NAL_SLICE) || has(NAL_IDR);
        if !has_slice {
            return Ok(Vec::new());
        }
        if !self.has_parameter_sets {
            return Err(());
        }
        let colour = self.colour;
        let backend = &mut self.backend;
        catch_unwind(AssertUnwindSafe(|| {
            backend.decode(frame_id, data, &units, colour, wants_rgba)
        }))
        .unwrap_or(Err(()))
    }
}

/// The NAL units of an Annex-B access unit, without their start codes.
pub(crate) fn units(bytes: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut index = 0;
    while index + 3 <= bytes.len() {
        if bytes[index] == 0 && bytes[index + 1] == 0 && bytes[index + 2] == 1 {
            starts.push(index + 3);
            index += 3;
        } else {
            index += 1;
        }
    }
    starts
        .iter()
        .enumerate()
        .map(|(position, &start)| {
            let end = starts
                .get(position + 1)
                .map_or(bytes.len(), |&next| next - 3);
            // A four-byte start code, or trailing zero bytes, leave zeros after a unit.
            let mut unit = &bytes[start..end];
            while let [rest @ .., 0] = unit {
                unit = rest;
            }
            unit
        })
        .filter(|unit| !unit.is_empty())
        .collect()
}

/// nal_unit_type of a unit that starts with its header byte.
pub(crate) fn unit_type(unit: &[u8]) -> u8 {
    unit.first().map_or(0, |header| header & 0x1f)
}

/// RGBA from an I420 picture (three planes), with the stream's colour.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) struct I420<'a> {
    pub width: u32,
    pub height: u32,
    pub y: (&'a [u8], usize),
    pub cb: (&'a [u8], usize),
    pub cr: (&'a [u8], usize),
}

/// The picture's pixels as RGBA, by way of NV12 so that every backend converts alike; None
/// for planes shorter than the size and strides say.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn i420_to_rgba(picture: &I420<'_>, colour: Colour) -> Option<Vec<u8>> {
    let (width, height) = (picture.width as usize, picture.height as usize);
    let (chroma_width, chroma_height) = (width.div_ceil(2), height.div_ceil(2));
    let mut uv = Vec::with_capacity(chroma_width * chroma_height * 2);
    for row in 0..chroma_height {
        let cb = picture
            .cb
            .0
            .get(row * picture.cb.1..)?
            .get(..chroma_width)?;
        let cr = picture
            .cr
            .0
            .get(row * picture.cr.1..)?
            .get(..chroma_width)?;
        for (&b, &r) in cb.iter().zip(cr) {
            uv.extend_from_slice(&[b, r]);
        }
    }
    crate::nv12::to_rgba(&crate::nv12::Nv12 {
        width: picture.width,
        height: picture.height,
        y: picture.y.0,
        y_stride: picture.y.1,
        uv: &uv,
        uv_stride: chroma_width * 2,
        matrix: colour.matrix,
        is_full_range: colour.is_full_range,
    })
}
