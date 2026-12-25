//! openh264's encoder, set up as a realtime screen-sharing session: `SCREEN_CONTENT_REAL_TIME`,
//! bit-rate control (`RC_BITRATE_MODE`) with no frame skipped, one spatial and one temporal
//! layer, so no B-frames, no periodic IDR picture, constant SPS and PPS ids, up to 4 intra-frame
//! slice threads, and BT.709 in video range with the sRGB transfer, as macOS hosts tag their stream. openh264 turns
//! scene-change detection on for screen content whatever it is told, so a cut can bring an IDR
//! picture nobody asked for; it is reported as the key frame it is.
//!
//! A session keeps its size and quantiser cap. Its bit rate and frame rate change in place
//! (`SetOption`), and an IDR picture is asked for in place (`ForceIntraFrame`).

use crate::abi::{
    complexity, encoder_option, format, frame_type, layer, rc, slice_mode, sps_pps, trace, usage,
    vui, BitrateInfo, EncParamExt, EncoderHandle, FrameBsInfo, LayerBsInfo, LayerBsInfo7,
    LayerRecord, Layout, SourcePicture, MAX_LAYER_NUM_OF_FRAME,
};
use crate::library::{codec, Codec};
use crate::ltr::LtrHistory;
use std::ffi::{c_int, c_void};
use std::mem::MaybeUninit;
use std::ptr;

/// The lowest quantiser a session codes with: openh264's own floor (`GOM_MIN_QP_MODE`). Set
/// explicitly, since a session given no floor gets openh264's screen-content range, 26 to 35,
/// in place of the cap it was given.
const MIN_QP: c_int = 12;
/// H.264's highest quantiser: no cap.
const MAX_QP: c_int = 51;

/// What a session is opened with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncoderSettings {
    /// The picture's size: even, and at least 16 each way (openh264's least).
    pub width: u32,
    pub height: u32,
    pub bitrate_bps: u32,
    /// 1 to 60 (openh264's range).
    pub fps: u32,
    /// The highest quantiser, 0 for none.
    pub max_qp: u8,
}

/// One access unit: Annex-B NAL units with four-byte start codes, SPS and PPS before an IDR
/// picture.
pub struct EncodedFrame {
    pub data: Vec<u8>,
    pub is_key: bool,
    /// True when this access unit is an IDR or a non-IDR LTR recovery P-frame.
    pub is_recovery: bool,
}

/// An openh264 encoding session.
pub struct Encoder {
    codec: &'static Codec,
    handle: *mut EncoderHandle,
    is_initialized: bool,
    output: Output,
    settings: EncoderSettings,
    ltr: LtrHistory,
}

// SAFETY: the session is used by one thread at a time (`&mut self`); openh264 ties none of it to
// the thread that made it.
unsafe impl Send for Encoder {}

/// Where `EncodeFrame` writes, in the layout of the release that was loaded.
enum Output {
    V2_3(Box<FrameBsInfo<LayerBsInfo7>>),
    V2_6(Box<FrameBsInfo<LayerBsInfo>>),
}

impl Output {
    fn new(layout: Layout) -> Output {
        match layout {
            Layout::V2_3 => Output::V2_3(zeroed_box()),
            Layout::V2_6 => Output::V2_6(zeroed_box()),
        }
    }

    fn as_mut_ptr(&mut self) -> *mut c_void {
        match self {
            Output::V2_3(frame) => ptr::from_mut(frame.as_mut()).cast(),
            Output::V2_6(frame) => ptr::from_mut(frame.as_mut()).cast(),
        }
    }

    /// The access unit `EncodeFrame` just wrote, and its frame type.
    fn take(&self) -> Result<(Vec<u8>, c_int), String> {
        match self {
            Output::V2_3(frame) => Ok((gather(frame)?, frame.frame_type)),
            Output::V2_6(frame) => Ok((gather(frame)?, frame.frame_type)),
        }
    }
}

/// A structure of integers, floats and pointers, all of which zero is a value of.
fn zeroed_box<T>() -> Box<T> {
    // SAFETY: only used for the openh264 structures above, whose every field is an integer, a
    // float, a bool, a raw pointer or an array of those: all-zero bytes are a valid value.
    Box::new(unsafe { MaybeUninit::<T>::zeroed().assume_init() })
}

/// The NAL units of every layer of `frame`, in order.
fn gather<L: LayerRecord>(frame: &FrameBsInfo<L>) -> Result<Vec<u8>, String> {
    let layers = usize::try_from(frame.layer_num)
        .ok()
        .filter(|layers| *layers <= MAX_LAYER_NUM_OF_FRAME)
        .ok_or("openh264 reported a layer count out of range")?;
    let mut data = Vec::new();
    for record in &frame.layer_info[..layers] {
        let count = usize::try_from(record.nal_count())
            .map_err(|_| "openh264 reported a negative NAL count")?;
        if count == 0 {
            continue;
        }
        if record.nal_lengths().is_null() || record.bitstream().is_null() {
            return Err("openh264 reported NAL units without their bytes".into());
        }
        // SAFETY: openh264 wrote `count` lengths for this layer, valid until the next encode.
        let lengths = unsafe { std::slice::from_raw_parts(record.nal_lengths(), count) };
        let total = lengths
            .iter()
            .try_fold(0usize, |sum, length| {
                usize::try_from(*length)
                    .ok()
                    .and_then(|length| sum.checked_add(length))
            })
            .ok_or("openh264 reported a NAL length out of range")?;
        // SAFETY: the layer's units lie one after another from its bitstream pointer, as many
        // bytes as their lengths add up to, valid until the next encode.
        data.extend_from_slice(unsafe { std::slice::from_raw_parts(record.bitstream(), total) });
    }
    if usize::try_from(frame.frame_size_in_bytes) != Ok(data.len()) {
        return Err("openh264's layers do not add up to the frame it reported".into());
    }
    Ok(data)
}

impl Encoder {
    /// Opens a session of the system's openh264. Err says why it could not: no openh264 RDX
    /// takes, a library that makes no encoder, or settings it refused.
    pub fn open(settings: EncoderSettings) -> Result<Encoder, String> {
        let is_even = settings.width.is_multiple_of(2) && settings.height.is_multiple_of(2);
        if !is_even || settings.width < 16 || settings.height < 16 {
            return Err(format!(
                "openh264 does not code a {}x{} picture",
                settings.width, settings.height
            ));
        }
        if settings.bitrate_bps == 0 {
            return Err("openh264 requires a positive bit rate".into());
        }
        if settings.fps == 0 {
            return Err("openh264 requires a positive frame rate".into());
        }
        let codec = codec()?;
        let mut handle = ptr::null_mut();
        // SAFETY: a place for the encoder's pointer, which the library fills on success.
        let status = unsafe { (codec.create_encoder)(&mut handle) };
        if status != 0 || handle.is_null() {
            return Err(format!(
                "{} made no encoder ({status}); a stand-in without the codec, as Fedora's \
                 noopenh264, makes none",
                codec.name()
            ));
        }
        // SAFETY: `create_encoder` succeeded and returned a non-null handle.
        if unsafe { (*handle).is_null() } {
            // SAFETY: `handle` was allocated by `create_encoder` and has not been destroyed.
            unsafe { (codec.destroy_encoder)(handle) };
            return Err(format!(
                "{} made no encoder (null vtable); a stand-in without the codec, as Fedora's \
                 noopenh264, makes none",
                codec.name()
            ));
        }
        let mut encoder = Encoder {
            codec,
            handle,
            is_initialized: false,
            output: Output::new(codec.release.layout),
            settings,
            ltr: LtrHistory::default(),
        };
        encoder.initialize()?;
        Ok(encoder)
    }

    /// The session's settings: its size and cap as opened, its rates as last set.
    pub fn settings(&self) -> EncoderSettings {
        self.settings
    }

    /// The encoder's vtable.
    fn calls(&self) -> &crate::abi::EncoderVtbl {
        // SAFETY: a live encoder whose vtable pointer was checked to be set when it was made.
        unsafe { &**self.handle }
    }

    fn initialize(&mut self) -> Result<(), String> {
        let calls = self.calls();
        let mut level = trace::ERROR;
        // SAFETY: a live encoder and an int for the option, which it copies.
        unsafe {
            (calls.set_option)(
                self.handle,
                encoder_option::TRACE_LEVEL,
                ptr::from_mut(&mut level).cast(),
            )
        };
        // SAFETY: zero is a value of every field of the parameters, which the library fills.
        let mut param: EncParamExt = unsafe { MaybeUninit::zeroed().assume_init() };
        // SAFETY: a live encoder and parameters as large as any release's.
        let status = unsafe { (calls.get_default_params)(self.handle, &mut param) };
        if status != 0 {
            return Err(format!("openh264 gave no default parameters ({status})"));
        }
        self.configure(&mut param)?;
        // SAFETY: a live encoder and the parameters set above, which it copies.
        let status = unsafe { (calls.initialize_ext)(self.handle, &param) };
        if status != 0 {
            return Err(format!(
                "openh264 refused the session's parameters ({status})"
            ));
        }
        self.is_initialized = true;
        Ok(())
    }

    fn configure(&self, param: &mut EncParamExt) -> Result<(), String> {
        let settings = self.settings;
        let width = int(settings.width)?;
        let height = int(settings.height)?;
        let bitrate = int(settings.bitrate_bps)?;
        let ceiling = ceiling(settings.bitrate_bps);
        let fps = settings.fps as f32;
        param.usage_type = usage::SCREEN_CONTENT_REAL_TIME;
        param.pic_width = width;
        param.pic_height = height;
        param.target_bitrate = bitrate;
        param.max_bitrate = ceiling;
        param.rc_mode = rc::BITRATE_MODE;
        param.max_frame_rate = fps;
        param.temporal_layer_num = 1;
        param.spatial_layer_num = 1;
        param.complexity_mode = complexity::LOW;
        // No IDR picture but at the start and on request.
        param.intra_period = 0;
        param.sps_pps_id_strategy = sps_pps::CONSTANT_ID;
        param.enable_frame_skip = false;
        param.max_qp = match settings.max_qp {
            0 => MAX_QP,
            cap => c_int::from(cap),
        };
        param.min_qp = MIN_QP.min(param.max_qp);
        // Enable Long-Term Reference (LTR) frames so packet loss can recover from an acknowledged
        // reference instead of forcing a full IDR spike.
        param.enable_long_term_reference = true;
        param.ltr_ref_num = 2;
        param.num_ref_frame = 3;
        param.ltr_mark_period = 30;
        // Slice-level intra-frame parallelism (up to 4 threads, bounded by macroblock rows so
        // tiny frames keep valid slice counts) without introducing inter-frame buffering delay.
        let mb_rows = settings.height.div_ceil(16);
        let threads = std::thread::available_parallelism()
            .map(|n| n.get().min(4) as u32)
            .unwrap_or(1)
            .min(mb_rows)
            .max(1) as u16;
        param.multiple_thread_idc = threads;
        param.enable_denoise = false;
        let spatial = &mut param.spatial_layers[0];
        spatial.video_width = width;
        spatial.video_height = height;
        spatial.frame_rate = fps;
        spatial.spatial_bitrate = bitrate;
        spatial.max_spatial_bitrate = ceiling;
        if threads > 1 {
            spatial.slice_argument.slice_mode = slice_mode::FIXED_SLICE_NUM;
            spatial.slice_argument.slice_num = u32::from(threads);
        } else {
            spatial.slice_argument.slice_mode = slice_mode::SINGLE;
        }
        spatial.video_signal_type_present = true;
        spatial.video_format = vui::FORMAT_UNSPECIFIED;
        spatial.full_range = false;
        spatial.colour_description_present = true;
        spatial.colour_primaries = vui::PRIMARIES_BT709;
        spatial.transfer_characteristics = vui::TRANSFER_SRGB;
        spatial.colour_matrix = vui::MATRIX_BT709;
        Ok(())
    }

    /// Codes one picture of the session's size: tightly packed I420, `width * height` luma bytes
    /// then a quarter of that each of Cb and Cr. `timestamp_ms` is its capture time, which the
    /// rate control reads.
    pub fn encode(&mut self, i420: &[u8], timestamp_ms: i64) -> Result<EncodedFrame, String> {
        // Consume any pending LTR recovery target upfront so an encode error or SKIP never leaks
        // stale recovery state onto a subsequent unrelated frame.
        let pending_ltr_idx = self.ltr.take_recovery();
        let (width, height) = (self.settings.width as usize, self.settings.height as usize);
        let luma = width * height;
        let chroma = luma / 4;
        if i420.len() != luma + 2 * chroma {
            return Err("a picture not of the session's size".into());
        }
        let base = i420.as_ptr().cast_mut();
        let source = SourcePicture {
            colour_format: format::I420,
            stride: [
                int(self.settings.width)?,
                int(self.settings.width / 2)?,
                int(self.settings.width / 2)?,
                0,
            ],
            // SAFETY: offsets within `i420`, whose length was checked above.
            data: unsafe {
                [
                    base,
                    base.add(luma),
                    base.add(luma + chroma),
                    ptr::null_mut(),
                ]
            },
            pic_width: int(self.settings.width)?,
            pic_height: int(self.settings.height)?,
            timestamp: timestamp_ms,
            psnr_y: false,
            psnr_u: false,
            psnr_v: false,
        };
        let output = self.output.as_mut_ptr();
        // SAFETY: an initialised session, a picture of its size whose planes it only reads, and
        // an output of the loaded release's layout.
        let status = unsafe { (self.calls().encode_frame)(self.handle, &source, output) };
        if status != 0 {
            return Err(format!("openh264 failed to code a picture ({status})"));
        }
        let (data, kind) = self.output.take()?;
        if kind == frame_type::SKIP || data.is_empty() {
            // One out for one in. With frame skipping off openh264 skips no picture (the source
            // of 2.3.1 to 2.6.0: the bit rate mode's skip checks are gated on it, and one temporal
            // layer at the input frame rate codes every picture), so no output is a failure.
            return Err("openh264 gave no output for a picture".into());
        }
        let is_key = kind == frame_type::IDR;
        let is_recovery = self
            .ltr
            .record_encoded(timestamp_ms, is_key, &data, pending_ltr_idx);
        Ok(EncodedFrame {
            data,
            is_key,
            is_recovery,
        })
    }

    /// Requests Long-Term Reference recovery from the last acknowledged LTR-marked frame at or
    /// before `last_correct_timestamp_ms`. Returns `Ok(true)` when OpenH264 accepted the LTR
    /// recovery request, or `Ok(false)` if no acknowledged LTR in the current IDR epoch survives
    /// (caller should fall back to [`Self::force_key_frame`]).
    pub fn request_ltr_recovery(&mut self, last_correct_timestamp_ms: i64) -> Result<bool, String> {
        let Some((mut request, ltr_idx)) =
            self.ltr.prepare_recovery_request(last_correct_timestamp_ms)
        else {
            return Ok(false);
        };
        // SAFETY: an initialised session and a valid `SLTRRecoverRequest`, which OpenH264 copies.
        let status = unsafe {
            (self.calls().set_option)(
                self.handle,
                encoder_option::LTR_RECOVERY_REQUEST,
                ptr::from_mut(&mut request).cast(),
            )
        };
        if status != 0 {
            return Err(format!("openh264 refused LTR recovery request ({status})"));
        }
        self.ltr.mark_recovery_pending(ltr_idx);
        Ok(true)
    }

    /// Reports LTR marking acknowledgement for a frame at or before `timestamp_ms`.
    pub fn mark_ltr_acknowledged(&mut self, timestamp_ms: i64) -> Result<(), String> {
        let Some(mut feedback) = self.ltr.marking_feedback(timestamp_ms, true) else {
            return Ok(());
        };
        // SAFETY: an initialised session and a valid `SLTRMarkingFeedback`, which OpenH264 copies.
        let status = unsafe {
            (self.calls().set_option)(
                self.handle,
                encoder_option::LTR_MARKING_FEEDBACK,
                ptr::from_mut(&mut feedback).cast(),
            )
        };
        if status != 0 {
            return Err(format!("openh264 refused LTR marking feedback ({status})"));
        }
        Ok(())
    }

    /// Codes the next picture as an IDR picture, with SPS and PPS before it.
    pub fn force_key_frame(&mut self) -> Result<(), String> {
        // SAFETY: an initialised session; -1 asks for every layer.
        let status = unsafe { (self.calls().force_intra_frame)(self.handle, true, -1) };
        if status != 0 {
            return Err(format!("openh264 refused an IDR request ({status})"));
        }
        let _ = self.ltr.take_recovery();
        Ok(())
    }

    /// The target bit rate from the next picture on, with a ceiling of 1.25x that to bound
    /// burst spikes on constrained links.
    pub fn set_bitrate(&mut self, bitrate_bps: u32) -> Result<(), String> {
        if bitrate_bps == 0 {
            return Err("openh264 requires a positive bit rate".into());
        }
        let target = int(bitrate_bps)?;
        let max_bitrate = ceiling(bitrate_bps);
        let previous = self.settings.bitrate_bps;
        // openh264 refuses a target above the ceiling at every step: a rise moves the ceiling
        // first, a fall the target. On a partial failure (step 1 accepted, step 2 refused),
        // roll back step 1 so the encoder's live rate does not drift from `self.settings`.
        if bitrate_bps > previous {
            self.set_rate(encoder_option::MAX_BITRATE, layer::SPATIAL_0, max_bitrate)?;
            if let Err(err) = self.set_rate(encoder_option::BITRATE, layer::SPATIAL_ALL, target) {
                let _ = self.set_rate(
                    encoder_option::MAX_BITRATE,
                    layer::SPATIAL_0,
                    ceiling(previous),
                );
                return Err(err);
            }
        } else {
            self.set_rate(encoder_option::BITRATE, layer::SPATIAL_ALL, target)?;
            if let Err(err) =
                self.set_rate(encoder_option::MAX_BITRATE, layer::SPATIAL_0, max_bitrate)
            {
                if let Ok(old_target) = int(previous) {
                    if self
                        .set_rate(encoder_option::BITRATE, layer::SPATIAL_ALL, old_target)
                        .is_err()
                    {
                        self.settings.bitrate_bps = bitrate_bps;
                    }
                }
                return Err(err);
            }
        }
        self.settings.bitrate_bps = bitrate_bps;
        Ok(())
    }

    fn set_rate(&mut self, option: c_int, layer: c_int, bitrate: c_int) -> Result<(), String> {
        let mut value = BitrateInfo { layer, bitrate };
        // SAFETY: an initialised session and the option's structure, which it copies.
        let status = unsafe {
            (self.calls().set_option)(self.handle, option, ptr::from_mut(&mut value).cast())
        };
        if status != 0 {
            return Err(format!(
                "openh264 refused a bit rate of {bitrate} ({status})"
            ));
        }
        Ok(())
    }

    /// The frame rate the rate control plans for, from the next picture on.
    pub fn set_frame_rate(&mut self, fps: u32) -> Result<(), String> {
        if fps == 0 {
            return Err("openh264 requires a positive frame rate".into());
        }
        let mut value = fps as f32;
        // SAFETY: an initialised session and a float for the option, which it copies.
        let status = unsafe {
            (self.calls().set_option)(
                self.handle,
                encoder_option::FRAME_RATE,
                ptr::from_mut(&mut value).cast(),
            )
        };
        if status != 0 {
            return Err(format!("openh264 refused a frame rate of {fps} ({status})"));
        }
        self.settings.fps = fps;
        Ok(())
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: a live encoder, uninitialised once if it was initialised, then destroyed once.
        unsafe {
            if self.is_initialized {
                (self.calls().uninitialize)(self.handle);
            }
            (self.codec.destroy_encoder)(self.handle);
        }
    }
}

fn int(value: u32) -> Result<c_int, String> {
    c_int::try_from(value).map_err(|_| format!("{value} is out of openh264's range"))
}

/// 1.25x `bitrate_bps`, within an int, keeping bursts bounded on constrained links.
fn ceiling(bitrate_bps: u32) -> c_int {
    c_int::try_from((u64::from(bitrate_bps) * 5) / 4).unwrap_or(c_int::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn max_bitrate_ceiling_is_1_25x_target_and_saturates_to_c_int_max() {
        assert_eq!(ceiling(1_000_000), 1_250_000);
        assert_eq!(ceiling(4_000_000), 5_000_000);
        assert_eq!(ceiling(u32::MAX), c_int::MAX);
    }

    #[test]
    fn open_rejects_zero_bitrate_and_zero_fps_before_loading_codec() {
        let base = EncoderSettings {
            width: 320,
            height: 240,
            bitrate_bps: 1_000_000,
            fps: 30,
            max_qp: 36,
        };
        let err = Encoder::open(EncoderSettings {
            bitrate_bps: 0,
            ..base
        })
        .err()
        .expect("zero bitrate must be rejected");
        assert!(err.contains("bit rate"), "{err}");

        let err = Encoder::open(EncoderSettings { fps: 0, ..base })
            .err()
            .expect("zero fps must be rejected");
        assert!(err.contains("frame rate"), "{err}");
    }
}
