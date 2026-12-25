//! openh264's C interface as this crate declares it (`wels/codec_api.h`, `codec_app_def.h` and
//! `codec_def.h`), the releases it takes, and the check that a library is one of them.
//!
//! The structures, vtables and numbers below are the headers' own. Their layout is not taken on
//! trust: `abi/offsets.c`, compiled against each release's headers, writes the assertions in
//! `abi/layout_*.rs`, which are compiled in here, so a declaration that drifts from a header it
//! was checked against does not build. Releases 2.3.1, 2.4.0, 2.4.1 and 2.5.0 write the same
//! file (`layout_2_3.rs`, but for its first line); 2.6.0 adds PSNR fields at the ends of three
//! structures (`layout_2_6.rs`), which moves the encoder's output records ([`LayerBsInfo`] and
//! [`LayerBsInfo7`]).

use std::ffi::{c_char, c_int, c_long, c_uint, c_void};
use std::mem::offset_of;

/// One openh264 release line as this crate loads it: the file name its library is installed
/// under, the releases of 2.x that file may report as (minor, revision), each one whose headers
/// were checked, and the layout of their structures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Release {
    pub file: &'static str,
    pub versions: &'static [(u32, u32)],
    pub layout: Layout,
}

/// Where the structures of a release line differ.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// 2.3 to 2.5: `SLayerBSInfo` ends with `pBsBuf` ([`LayerBsInfo7`]).
    V2_3,
    /// 2.6: `SLayerBSInfo` ends with `rPsnr[3]` ([`LayerBsInfo`]), and `SEncParamExt` and
    /// `SSourcePicture` with three PSNR flags.
    V2_6,
}

/// The release lines this crate takes, newest first. A release is added only after
/// `abi/offsets.c` was compiled against its own tagged headers and wrote one of the layout
/// files: a release line is not trusted by its file name alone, so a patch release nobody
/// checked is refused until it is. `file` is the shared library name of the release's Makefile
/// (`SHAREDLIB_MAJORVERSION`).
///
/// Ubuntu 24.04 (`libopenh264-7`, 2.4.1) and Debian 12 (`libopenh264-7`, 2.3.1) install the
/// older; Arch's `openh264` (2.6.0) the newer; Fedora's `openh264` from Cisco's repository is
/// whichever of the two Cisco built for that release.
pub const KNOWN: [Release; 2] = [
    Release {
        file: "libopenh264.so.8",
        versions: &[(6, 0)],
        layout: Layout::V2_6,
    },
    Release {
        file: "libopenh264.so.7",
        versions: &[(3, 1), (4, 0), (4, 1), (5, 0)],
        layout: Layout::V2_3,
    },
];

/// `OpenH264Version`, as `WelsGetCodecVersionEx` fills it.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Version {
    pub major: c_uint,
    pub minor: c_uint,
    pub revision: c_uint,
    pub reserved: c_uint,
}

impl std::fmt::Display for Version {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(out, "{}.{}.{}", self.major, self.minor, self.revision)
    }
}

/// Whether a library opened as `release.file` reports one of the releases checked for it. Any
/// other is refused, as is every release openh264 has not made yet: its structures were never
/// checked.
pub fn check(release: &Release, version: Version) -> Result<(), String> {
    if version.major == 2
        && release
            .versions
            .contains(&(version.minor, version.revision))
    {
        return Ok(());
    }
    let taken: Vec<String> = release
        .versions
        .iter()
        .map(|(minor, revision)| format!("2.{minor}.{revision}"))
        .collect();
    Err(format!(
        "{} reports openh264 {version}, which RDX has not checked (it takes {} there)",
        release.file,
        taken.join(", ")
    ))
}

pub const MAX_LAYER_NUM_OF_FRAME: usize = 128;
pub const MAX_SPATIAL_LAYER_NUM: usize = 4;
pub const MAX_SLICES_NUM_TMP: usize = 35;

/// `EUsageType`.
pub mod usage {
    pub const SCREEN_CONTENT_REAL_TIME: i32 = 1;
}

/// `RC_MODES`.
pub mod rc {
    pub const BITRATE_MODE: i32 = 1;
}

/// `ECOMPLEXITY_MODE`.
pub mod complexity {
    pub const LOW: i32 = 0;
}

/// `EParameterSetStrategy`.
pub mod sps_pps {
    pub const CONSTANT_ID: i32 = 0;
}

/// `SliceModeEnum`.
pub mod slice_mode {
    pub const SINGLE: i32 = 0;
    pub const FIXED_SLICE_NUM: i32 = 1;
}

/// The VUI's video signal type and colour description (`EVideoFormatSPS`, `EColorPrimaries`,
/// `ETransferCharacteristics`, `EColorMatrix`).
pub mod vui {
    pub const FORMAT_UNSPECIFIED: u8 = 5;
    pub const PRIMARIES_BT709: u8 = 1;
    pub const TRANSFER_SRGB: u8 = 13;
    pub const MATRIX_BT709: u8 = 1;
}

/// `EVideoFormatType`.
pub mod format {
    pub const I420: i32 = 23;
}

/// `EVideoFrameType`.
pub mod frame_type {
    pub const IDR: i32 = 1;
    pub const SKIP: i32 = 4;
}

/// `LAYER_NUM`.
pub mod layer {
    pub const SPATIAL_0: i32 = 0;
    pub const SPATIAL_ALL: i32 = 4;
}

/// `ENCODER_OPTION`.
pub mod encoder_option {
    pub const FRAME_RATE: i32 = 4;
    pub const BITRATE: i32 = 5;
    pub const MAX_BITRATE: i32 = 6;
    pub const LTR_RECOVERY_REQUEST: i32 = 15;
    pub const LTR_MARKING_FEEDBACK: i32 = 16;
    pub const LTR_MARKING_PERIOD: i32 = 17;
    pub const LTR: i32 = 18;
    pub const TRACE_LEVEL: i32 = 25;
}

/// `KEY_FRAME_REQUEST_TYPE`.
pub mod recovery_type {
    pub const LTR_RECOVERY_REQUEST: u32 = 1;
    pub const IDR_RECOVERY_REQUEST: u32 = 2;
    pub const LTR_MARKING_SUCCESS: u32 = 4;
    pub const LTR_MARKING_FAILED: u32 = 5;
}

/// `SLTRRecoverRequest`, passed with [`encoder_option::LTR_RECOVERY_REQUEST`].
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LtrRecoverRequest {
    pub feedback_type: c_uint,
    pub idr_pic_id: c_uint,
    pub last_correct_frame_num: c_int,
    pub current_frame_num: c_int,
    pub layer_id: c_int,
}

/// `SLTRMarkingFeedback`, passed with [`encoder_option::LTR_MARKING_FEEDBACK`].
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LtrMarkingFeedback {
    pub feedback_type: c_uint,
    pub idr_pic_id: c_uint,
    pub ltr_frame_num: c_int,
    pub layer_id: c_int,
}

/// `DECODER_OPTION`, and the values of `SDecodingParam` the decoder is opened with.
pub mod decoder_option {
    pub const TRACE_LEVEL: i32 = 9;
    pub const ERROR_CONCEALMENT_OFF: i32 = 0;
    pub const BITSTREAM_AVC: i32 = 0;
}

/// `WELS_LOG_*`.
pub mod trace {
    pub const QUIET: i32 = 0;
    pub const ERROR: i32 = 1;
}

/// `DECODING_STATE`'s flags.
pub mod state {
    pub const FRAME_PENDING: i32 = 0x01;
    pub const REF_LOST: i32 = 0x02;
    pub const DEP_LAYER_LOST: i32 = 0x08;
    pub const NO_PARAM_SETS: i32 = 0x10;
    pub const REF_LIST_NULL_PTRS: i32 = 0x40;
}

/// `SSliceArgument`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SliceArgument {
    pub slice_mode: c_int,
    pub slice_num: c_uint,
    pub slice_mb_num: [c_uint; MAX_SLICES_NUM_TMP],
    pub slice_size_constraint: c_uint,
}

/// `SSpatialLayerConfig`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SpatialLayerConfig {
    pub video_width: c_int,
    pub video_height: c_int,
    pub frame_rate: f32,
    pub spatial_bitrate: c_int,
    pub max_spatial_bitrate: c_int,
    pub profile_idc: c_int,
    pub level_idc: c_int,
    pub d_layer_qp: c_int,
    pub slice_argument: SliceArgument,
    pub video_signal_type_present: bool,
    pub video_format: u8,
    pub full_range: bool,
    pub colour_description_present: bool,
    pub colour_primaries: u8,
    pub transfer_characteristics: u8,
    pub colour_matrix: u8,
    pub aspect_ratio_present: bool,
    pub aspect_ratio: c_int,
    pub aspect_ratio_ext_width: u16,
    pub aspect_ratio_ext_height: u16,
}

/// `SEncParamExt` as 2.6 declares it. A library of 2.3 to 2.5 reads and writes it only up to
/// `psnr_y`, where its own ends.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct EncParamExt {
    pub usage_type: c_int,
    pub pic_width: c_int,
    pub pic_height: c_int,
    pub target_bitrate: c_int,
    pub rc_mode: c_int,
    pub max_frame_rate: f32,
    pub temporal_layer_num: c_int,
    pub spatial_layer_num: c_int,
    pub spatial_layers: [SpatialLayerConfig; MAX_SPATIAL_LAYER_NUM],
    pub complexity_mode: c_int,
    pub intra_period: c_uint,
    pub num_ref_frame: c_int,
    pub sps_pps_id_strategy: c_int,
    pub prefix_nal_adding_ctrl: bool,
    pub enable_ssei: bool,
    pub simulcast_avc: bool,
    pub padding_flag: c_int,
    pub entropy_coding_mode_flag: c_int,
    pub enable_frame_skip: bool,
    pub max_bitrate: c_int,
    pub max_qp: c_int,
    pub min_qp: c_int,
    pub max_nal_size: c_uint,
    pub enable_long_term_reference: bool,
    pub ltr_ref_num: c_int,
    pub ltr_mark_period: c_uint,
    pub multiple_thread_idc: u16,
    pub use_load_balancing: bool,
    pub loop_filter_disable_idc: c_int,
    pub loop_filter_alpha_c0_offset: c_int,
    pub loop_filter_beta_offset: c_int,
    pub enable_denoise: bool,
    pub enable_background_detection: bool,
    pub enable_adaptive_quant: bool,
    pub enable_frame_cropping_flag: bool,
    pub enable_scene_change_detect: bool,
    pub is_lossless_link: bool,
    pub fix_rc_overshoot: bool,
    pub idr_bitrate_ratio: c_int,
    pub psnr_y: bool,
    pub psnr_u: bool,
    pub psnr_v: bool,
}

/// `SSourcePicture` as 2.6 declares it; 2.3 to 2.5 read it only up to `psnr_y`.
#[repr(C)]
pub struct SourcePicture {
    pub colour_format: c_int,
    pub stride: [c_int; 4],
    pub data: [*mut u8; 4],
    pub pic_width: c_int,
    pub pic_height: c_int,
    pub timestamp: i64,
    pub psnr_y: bool,
    pub psnr_u: bool,
    pub psnr_v: bool,
}

/// `SLayerBSInfo` of 2.6.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct LayerBsInfo {
    pub temporal_id: u8,
    pub spatial_id: u8,
    pub quality_id: u8,
    pub frame_type: c_int,
    pub layer_type: u8,
    pub sub_seq_id: c_int,
    pub nal_count: c_int,
    pub nal_length_in_byte: *mut c_int,
    pub bs_buf: *mut u8,
    pub psnr: [f32; 3],
}

/// `SLayerBSInfo` of 2.3 to 2.5.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct LayerBsInfo7 {
    pub temporal_id: u8,
    pub spatial_id: u8,
    pub quality_id: u8,
    pub frame_type: c_int,
    pub layer_type: u8,
    pub sub_seq_id: c_int,
    pub nal_count: c_int,
    pub nal_length_in_byte: *mut c_int,
    pub bs_buf: *mut u8,
}

/// `SFrameBSInfo`, of either layout's records.
#[repr(C)]
pub struct FrameBsInfo<L> {
    pub layer_num: c_int,
    pub layer_info: [L; MAX_LAYER_NUM_OF_FRAME],
    pub frame_type: c_int,
    pub frame_size_in_bytes: c_int,
    pub timestamp: i64,
}

/// What an encoder's output record gives: where its NAL units are.
pub trait LayerRecord {
    fn nal_count(&self) -> c_int;
    fn nal_lengths(&self) -> *const c_int;
    fn bitstream(&self) -> *const u8;
}

impl LayerRecord for LayerBsInfo {
    fn nal_count(&self) -> c_int {
        self.nal_count
    }
    fn nal_lengths(&self) -> *const c_int {
        self.nal_length_in_byte
    }
    fn bitstream(&self) -> *const u8 {
        self.bs_buf
    }
}

impl LayerRecord for LayerBsInfo7 {
    fn nal_count(&self) -> c_int {
        self.nal_count
    }
    fn nal_lengths(&self) -> *const c_int {
        self.nal_length_in_byte
    }
    fn bitstream(&self) -> *const u8 {
        self.bs_buf
    }
}

/// `SBitrateInfo`.
#[repr(C)]
pub struct BitrateInfo {
    pub layer: c_int,
    pub bitrate: c_int,
}

/// `SVideoProperty`.
#[repr(C)]
pub struct VideoProperty {
    pub size: c_uint,
    pub video_bs_type: c_int,
}

/// `SDecodingParam`.
#[repr(C)]
pub struct DecodingParam {
    pub file_name_restructed: *mut c_char,
    pub cpu_load: c_uint,
    pub target_dq_layer: u8,
    pub ec_active_idc: c_int,
    pub parse_only: bool,
    pub video_property: VideoProperty,
}

/// `SSysMEMBuffer`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SysMemBuffer {
    pub width: c_int,
    pub height: c_int,
    pub format: c_int,
    pub stride: [c_int; 2],
}

/// `SBufferInfo`; its union `UsrData` has the one member.
#[repr(C)]
pub struct BufferInfo {
    pub buffer_status: c_int,
    pub in_bs_timestamp: u64,
    pub out_yuv_timestamp: u64,
    pub system_buffer: SysMemBuffer,
    pub dst: [*mut u8; 3],
}

/// `ISVCEncoder`: a pointer to the vtable, which is what `WelsCreateSVCEncoder` makes.
pub type EncoderHandle = *const EncoderVtbl;
/// `ISVCDecoder`.
pub type DecoderHandle = *const DecoderVtbl;

/// `ISVCEncoderVtbl`. `ForceIntraFrame` is called as the C++ method every release since 2.0
/// implements, `(bool bIDR, int iLayerId = -1)`; the C header names only its first argument.
#[repr(C)]
pub struct EncoderVtbl {
    pub initialize: *const c_void,
    pub initialize_ext:
        unsafe extern "C" fn(encoder: *mut EncoderHandle, param: *const EncParamExt) -> c_int,
    pub get_default_params:
        unsafe extern "C" fn(encoder: *mut EncoderHandle, param: *mut EncParamExt) -> c_int,
    pub uninitialize: unsafe extern "C" fn(encoder: *mut EncoderHandle) -> c_int,
    pub encode_frame: unsafe extern "C" fn(
        encoder: *mut EncoderHandle,
        source: *const SourcePicture,
        output: *mut c_void,
    ) -> c_int,
    pub encode_parameter_sets: *const c_void,
    pub force_intra_frame:
        unsafe extern "C" fn(encoder: *mut EncoderHandle, idr: bool, layer: c_int) -> c_int,
    pub set_option: unsafe extern "C" fn(
        encoder: *mut EncoderHandle,
        option: c_int,
        value: *mut c_void,
    ) -> c_int,
    pub get_option: *const c_void,
}

/// `ISVCDecoderVtbl`.
#[repr(C)]
pub struct DecoderVtbl {
    pub initialize:
        unsafe extern "C" fn(decoder: *mut DecoderHandle, param: *const DecodingParam) -> c_long,
    pub uninitialize: unsafe extern "C" fn(decoder: *mut DecoderHandle) -> c_long,
    pub decode_frame: *const c_void,
    pub decode_frame_no_delay: unsafe extern "C" fn(
        decoder: *mut DecoderHandle,
        source: *const u8,
        length: c_int,
        planes: *mut *mut u8,
        info: *mut BufferInfo,
    ) -> c_int,
    pub decode_frame2: *const c_void,
    pub flush_frame: *const c_void,
    pub decode_parser: *const c_void,
    pub decode_frame_ex: *const c_void,
    pub set_option: unsafe extern "C" fn(
        decoder: *mut DecoderHandle,
        option: c_int,
        value: *mut c_void,
    ) -> c_long,
    pub get_option: *const c_void,
}

// The layouts, as `abi/offsets.c` read them from each release's headers.
include!("../abi/layout_2_6.rs");
include!("../abi/layout_2_3.rs");

#[cfg(test)]
mod tests {
    use super::*;

    fn version(major: u32, minor: u32, revision: u32) -> Version {
        Version {
            major,
            minor,
            revision,
            reserved: 0,
        }
    }

    /// A library is taken only as a release whose headers were checked: the version it reports
    /// must be one its file name holds. Another line's version under that name, an older or
    /// newer release, a revision not checked (a patch release of a checked line included) and
    /// the next major are refused.
    #[test]
    fn a_library_is_taken_only_for_a_release_its_file_name_holds() {
        let (newer, older) = (&KNOWN[0], &KNOWN[1]);
        // Debian 12, Ubuntu 24.04, Cisco's 2.5.0 and Arch's 2.6.0.
        for (release, taken) in [
            (older, version(2, 3, 1)),
            (older, version(2, 4, 0)),
            (older, version(2, 4, 1)),
            (older, version(2, 5, 0)),
            (newer, version(2, 6, 0)),
        ] {
            assert_eq!(check(release, taken), Ok(()), "{taken}");
        }
        for (release, refused) in [
            (older, version(2, 2, 0)),
            (older, version(2, 3, 0)),
            (older, version(2, 4, 2)),
            (older, version(2, 6, 0)),
            (newer, version(2, 6, 1)),
            (newer, version(2, 5, 0)),
            (newer, version(2, 7, 0)),
            (newer, version(3, 6, 0)),
        ] {
            let error = check(release, refused).expect_err("refused");
            assert!(error.contains(&refused.to_string()), "{error}");
        }
    }
}
