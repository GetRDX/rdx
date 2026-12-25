//! openh264's decoder: one Annex-B access unit in, its picture out at once
//! (`DecodeFrameNoDelay`), with error concealment off, so a picture that did not decode whole
//! is never handed on. What the library reports of a picture (size, strides, planes) is checked
//! before a byte of it is read, and a picture larger than H.264 allows is refused.
//!
//! A decoder is taken only once it decoded a key frame of its own ([`KEY_FRAME`]) into a
//! picture: a library that makes a decoder which decodes nothing would otherwise leave a session
//! window black without a word.

use crate::abi::{
    decoder_option, format, state, trace, BufferInfo, DecoderHandle, DecodingParam, VideoProperty,
};
use crate::library::{codec, Codec};
use std::ffi::{c_int, c_uint};
use std::ptr;

/// A 16x16 grey picture as one Constrained Baseline IDR access unit (SPS, PPS, one slice),
/// coded by openh264 2.4.1. Every decoder must decode it to a 16x16 picture before it is taken.
const KEY_FRAME: [u8; 36] = [
    0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xd0, 0x0b, 0x8c, 0x8d, 0x4e, 0x40, 0x3c, 0x22, 0x11, 0xa8,
    0x00, 0x00, 0x00, 0x01, 0x68, 0xce, 0x3c, 0x80, 0x00, 0x00, 0x00, 0x01, 0x65, 0xb8, 0x00, 0x04,
    0x00, 0x00, 0x79, 0x3c,
];

/// The largest picture of H.264 at its highest level, 6.2 (A.3.1, table A-1), as the VA-API
/// decoder's SPS reader takes it (`rdx-vaapi`, `h264/sps.rs`): at most MaxFS macroblocks, and
/// neither side longer than sqrt(8 * MaxFS) of them.
const MAX_FRAME_MBS: u64 = 139_264;

/// Whether a picture of `width` by `height` samples is within [`MAX_FRAME_MBS`].
fn is_within_h264(width: usize, height: usize) -> bool {
    let (Ok(width), Ok(height)) = (u64::try_from(width), u64::try_from(height)) else {
        return false;
    };
    let (width_mbs, height_mbs) = (width.div_ceil(16), height.div_ceil(16));
    let longest = width_mbs.max(height_mbs);
    width_mbs * height_mbs <= MAX_FRAME_MBS && longest * longest <= 8 * MAX_FRAME_MBS
}

/// Why an access unit did not decode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// A parameter set or reference picture is missing: the stream must start again from a key
    /// frame.
    NeedsKeyFrame,
    /// The unit did not decode, or the library's answer did not hold together.
    Failed,
}

/// One plane of a decoded picture: its rows `stride` bytes apart, the last only as long as
/// its samples.
#[derive(Clone, Copy, Debug)]
pub struct Plane<'a> {
    pub bytes: &'a [u8],
    pub stride: usize,
}

/// A decoded 4:2:0 picture, borrowed from the decoder until its next call: `width` by `height`
/// luma samples, and half that each way, rounded up, of Cb and of Cr.
#[derive(Clone, Copy, Debug)]
pub struct Picture<'a> {
    pub width: u32,
    pub height: u32,
    pub y: Plane<'a>,
    pub cb: Plane<'a>,
    pub cr: Plane<'a>,
}

/// An openh264 decoder.
pub struct Decoder {
    codec: &'static Codec,
    handle: *mut DecoderHandle,
    is_initialized: bool,
}

// SAFETY: the decoder is used by one thread at a time (`&mut self`); with no decoding threads
// of its own (the default) openh264 ties none of it to the thread that made it.
unsafe impl Send for Decoder {}

impl Decoder {
    /// Opens a decoder of the system's openh264. Err says why it could not: no openh264 RDX
    /// takes, or a library that makes no decoder.
    pub fn open() -> Result<Decoder, String> {
        let codec = codec()?;
        let mut handle = ptr::null_mut();
        // SAFETY: a place for the decoder's pointer, which the library fills on success.
        let status = unsafe { (codec.create_decoder)(&mut handle) };
        if status != 0 || handle.is_null() {
            return Err(format!(
                "{} made no decoder ({status}); a stand-in without the codec, as Fedora's \
                 noopenh264, makes none",
                codec.name()
            ));
        }
        // SAFETY: `create_decoder` succeeded and returned a non-null handle.
        if unsafe { (*handle).is_null() } {
            // SAFETY: `handle` was allocated by `create_decoder` and has not been destroyed.
            unsafe { (codec.destroy_decoder)(handle) };
            return Err(format!(
                "{} made no decoder (null vtable); a stand-in without the codec, as Fedora's \
                 noopenh264, makes none",
                codec.name()
            ));
        }
        let mut decoder = Decoder {
            codec,
            handle,
            is_initialized: false,
        };
        let mut level = trace::QUIET;
        // SAFETY: a live decoder and an int for the option, which it copies. Its traces would
        // go to standard error, which the app keeps for its own lines.
        unsafe {
            (decoder.calls().set_option)(
                decoder.handle,
                decoder_option::TRACE_LEVEL,
                ptr::from_mut(&mut level).cast(),
            )
        };
        decoder.initialize()?;
        decoder.decodes_a_key_frame()?;
        decoder.reset()?;
        Ok(decoder)
    }

    /// Ok when the decoder decodes [`KEY_FRAME`] to its picture.
    fn decodes_a_key_frame(&mut self) -> Result<(), String> {
        let name = self.codec.name();
        match self.decode(&KEY_FRAME) {
            Ok(Some(picture)) if (picture.width, picture.height) == (16, 16) => Ok(()),
            Ok(Some(_)) | Err(_) => Err(format!("{name} could not decode a key frame")),
            Ok(None) => Err(format!(
                "{name} decoded no picture from a key frame; a stand-in without the codec \
                 decodes nothing"
            )),
        }
    }

    /// What the logs call the library: "openh264 2.4.1 (libopenh264.so.7)".
    pub fn library(&self) -> String {
        self.codec.name()
    }

    fn calls(&self) -> &crate::abi::DecoderVtbl {
        // SAFETY: a live decoder whose vtable pointer was checked to be set when it was made.
        unsafe { &**self.handle }
    }

    fn initialize(&mut self) -> Result<(), String> {
        let param = DecodingParam {
            file_name_restructed: ptr::null_mut(),
            cpu_load: 0,
            // Every layer: an AVC stream has the one.
            target_dq_layer: u8::MAX,
            ec_active_idc: decoder_option::ERROR_CONCEALMENT_OFF,
            parse_only: false,
            video_property: VideoProperty {
                size: size_of::<VideoProperty>() as c_uint,
                video_bs_type: decoder_option::BITSTREAM_AVC,
            },
        };
        // SAFETY: a live decoder and its parameters, which it copies.
        let status = unsafe { (self.calls().initialize)(self.handle, &param) };
        if status != 0 {
            return Err(format!("openh264's decoder did not start ({status})"));
        }
        self.is_initialized = true;
        Ok(())
    }

    /// Forgets the stream, its parameter sets and its reference pictures, as a new stream
    /// begins. Err when the decoder could not start again; it then decodes nothing.
    pub fn reset(&mut self) -> Result<(), String> {
        if self.is_initialized {
            // SAFETY: an initialised decoder, uninitialised once.
            unsafe { (self.calls().uninitialize)(self.handle) };
            self.is_initialized = false;
        }
        self.initialize()
    }

    /// Decodes one Annex-B access unit. None for a unit that holds no picture, as one of
    /// parameter sets alone.
    pub fn decode(&mut self, access_unit: &[u8]) -> Result<Option<Picture<'_>>, DecodeError> {
        if !self.is_initialized {
            return Err(DecodeError::Failed);
        }
        let length = c_int::try_from(access_unit.len()).map_err(|_| DecodeError::Failed)?;
        let mut planes = [ptr::null_mut(); 3];
        // SAFETY: zero is a value of every field of the buffer information, which the library
        // fills.
        let mut info: BufferInfo = unsafe { std::mem::zeroed() };
        // SAFETY: an initialised decoder, `length` bytes it only reads, and places for three
        // plane pointers and the buffer information.
        let status = unsafe {
            (self.calls().decode_frame_no_delay)(
                self.handle,
                access_unit.as_ptr(),
                length,
                planes.as_mut_ptr(),
                &mut info,
            )
        };
        outcome(status)?;
        if info.buffer_status != 1 {
            return Ok(None);
        }
        // SAFETY: the buffers the library just reported, which stay its own until the next call
        // into this decoder; `&mut self` keeps that call from happening while they are lent.
        unsafe { picture(&info) }.map(Some)
    }
}

/// What a decode's state says: Ok when it decoded (a picture or none), else the error.
fn outcome(status: c_int) -> Result<(), DecodeError> {
    let needs_key_frame =
        state::NO_PARAM_SETS | state::REF_LOST | state::REF_LIST_NULL_PTRS | state::DEP_LAYER_LOST;
    if status & needs_key_frame != 0 {
        return Err(DecodeError::NeedsKeyFrame);
    }
    if status & !state::FRAME_PENDING != 0 {
        return Err(DecodeError::Failed);
    }
    Ok(())
}

/// The picture `info` reports, its size and strides checked against each other.
///
/// # Safety
///
/// `info` is what a decode just filled with `buffer_status` 1: its planes hold the rows its
/// size and strides say, until the next call into the decoder, which the lifetime ties to.
unsafe fn picture<'a>(info: &BufferInfo) -> Result<Picture<'a>, DecodeError> {
    let buffer = info.system_buffer;
    if buffer.format != format::I420 {
        return Err(DecodeError::Failed);
    }
    let width = usize::try_from(buffer.width).map_err(|_| DecodeError::Failed)?;
    let height = usize::try_from(buffer.height).map_err(|_| DecodeError::Failed)?;
    if !is_within_h264(width, height) {
        return Err(DecodeError::Failed);
    }
    let (chroma_width, chroma_height) = (width.div_ceil(2), height.div_ceil(2));
    let plane = |index: usize, stride: c_int, row: usize, rows: usize| {
        let stride = usize::try_from(stride).map_err(|_| DecodeError::Failed)?;
        let data = info.dst[index];
        if data.is_null() || row == 0 || rows == 0 || stride < row {
            return Err(DecodeError::Failed);
        }
        // Every row but the last is `stride` apart; the last is read only as far as its
        // samples, since nothing says the padding after it is there.
        let length = (rows - 1)
            .checked_mul(stride)
            .and_then(|start| start.checked_add(row))
            .filter(|length| isize::try_from(*length).is_ok())
            .ok_or(DecodeError::Failed)?;
        // SAFETY: by this function's contract, the plane holds `rows` rows of `row` samples
        // `stride` bytes apart.
        let bytes = unsafe { std::slice::from_raw_parts(data.cast_const(), length) };
        Ok(Plane { bytes, stride })
    };
    Ok(Picture {
        width: u32::try_from(width).map_err(|_| DecodeError::Failed)?,
        height: u32::try_from(height).map_err(|_| DecodeError::Failed)?,
        y: plane(0, buffer.stride[0], width, height)?,
        cb: plane(1, buffer.stride[1], chroma_width, chroma_height)?,
        cr: plane(2, buffer.stride[1], chroma_width, chroma_height)?,
    })
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: a live decoder, uninitialised once if it was initialised, then destroyed once.
        unsafe {
            if self.is_initialized {
                (self.calls().uninitialize)(self.handle);
            }
            (self.codec.destroy_decoder)(self.handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The decoder takes what H.264's highest level allows and nothing larger, by area and by
    /// its longest side, as the VA-API decoder does: a library reporting a larger picture is
    /// never read that far.
    #[test]
    fn a_picture_is_taken_only_within_h264s_largest() {
        for (width, height, is_taken) in [
            (7680, 4320, true),
            (8192, 4352, true),
            // 8192x4368 is 512x273 macroblocks: 139776, more than MaxFS.
            (8192, 4368, false),
            // 1055 macroblocks is the longest side; 1056 is not, however thin.
            (1055 * 16, 16, true),
            (1056 * 16, 16, false),
            (16, 1056 * 16, false),
            (usize::MAX, 16, false),
        ] {
            assert_eq!(is_within_h264(width, height), is_taken, "{width}x{height}");
        }
    }
}
