//! The subset of libva 2's `va.h`, `va_enc_h264.h` and `va_drm.h` this crate calls, written by
//! hand (libva is MIT licensed; these are its declarations, not its code). Nothing here is
//! linked: [`super::library`] resolves the functions at run time.
//!
//! Every struct is `repr(C)` in the header's field order, its names in Rust's case (`CurrPic` is
//! `curr_pic`, `VAEntrypointVLD` is `VA_ENTRYPOINT_VLD`). The sizes asserted below were worked
//! out from the C declarations for LP64 (x86_64 and aarch64 Linux), independently of these Rust
//! definitions, so a field dropped or misplaced here fails the build.

use std::ffi::{c_char, c_int, c_uint, c_void};

pub type VADisplay = *mut c_void;
pub type VAStatus = c_int;
pub type VAGenericID = c_uint;
pub type VAConfigID = VAGenericID;
pub type VAContextID = VAGenericID;
pub type VASurfaceID = VAGenericID;
pub type VABufferID = VAGenericID;
pub type VAImageID = VAGenericID;
pub type VAProfile = c_int;
pub type VAEntrypoint = c_int;
pub type VABufferType = c_int;
pub type VAConfigAttribType = c_int;
pub type VAMessageCallback = Option<unsafe extern "C" fn(*mut c_void, *const c_char)>;

pub const VA_STATUS_SUCCESS: VAStatus = 0;
pub const VA_INVALID_ID: VAGenericID = 0xffff_ffff;
pub const VA_INVALID_SURFACE: VASurfaceID = VA_INVALID_ID;
pub const VA_PROGRESSIVE: c_int = 0x1;

pub const VA_PROFILE_NONE: VAProfile = -1;
pub const VA_PROFILE_H264_MAIN: VAProfile = 6;
pub const VA_PROFILE_H264_HIGH: VAProfile = 7;
pub const VA_PROFILE_H264_CONSTRAINED_BASELINE: VAProfile = 13;
/// `VAProfileHEVCMain` (`va/va.h`).
pub const VA_PROFILE_HEVC_MAIN: VAProfile = 17;
/// `VAProfileHEVCMain10` (`va/va.h`).
pub const VA_PROFILE_HEVC_MAIN10: VAProfile = 18;
/// `VAProfileHEVCMain444` (`va/va.h`, Range Extensions Main 4:4:4, 8-bit).
pub const VA_PROFILE_HEVC_MAIN444: VAProfile = 26;
/// `VAProfileHEVCSccMain444` (`va/va.h`, Screen Content Coding Main 4:4:4, 8-bit).
pub const VA_PROFILE_HEVC_SCC_MAIN444: VAProfile = 31;
/// `VAProfileAV1Profile0` (`va/va.h`).
pub const VA_PROFILE_AV1_PROFILE0: VAProfile = 32;

pub const VA_ENTRYPOINT_VLD: VAEntrypoint = 1;
pub const VA_ENTRYPOINT_ENC_SLICE: VAEntrypoint = 6;
pub const VA_ENTRYPOINT_ENC_SLICE_LP: VAEntrypoint = 8;
pub const VA_ENTRYPOINT_VIDEO_PROC: VAEntrypoint = 10;

pub const VA_CONFIG_ATTRIB_RT_FORMAT: VAConfigAttribType = 0;
pub const VA_CONFIG_ATTRIB_RATE_CONTROL: VAConfigAttribType = 5;
pub const VA_CONFIG_ATTRIB_ENC_PACKED_HEADERS: VAConfigAttribType = 10;
pub const VA_CONFIG_ATTRIB_ENC_MAX_REF_FRAMES: VAConfigAttribType = 13;
pub const VA_ATTRIB_NOT_SUPPORTED: u32 = 0x8000_0000;
pub const VA_RT_FORMAT_YUV420: u32 = 0x0000_0001;
pub const VA_RT_FORMAT_RGB32: u32 = 0x0002_0000;
pub const VA_RC_CBR: u32 = 0x2;

pub const VA_PICTURE_PARAMETER_BUFFER_TYPE: VABufferType = 0;
pub const VA_IQ_MATRIX_BUFFER_TYPE: VABufferType = 1;
pub const VA_SLICE_PARAMETER_BUFFER_TYPE: VABufferType = 4;
pub const VA_SLICE_DATA_BUFFER_TYPE: VABufferType = 5;
pub const VA_ENC_CODED_BUFFER_TYPE: VABufferType = 21;
pub const VA_ENC_SEQUENCE_PARAMETER_BUFFER_TYPE: VABufferType = 22;
pub const VA_ENC_PICTURE_PARAMETER_BUFFER_TYPE: VABufferType = 23;
pub const VA_ENC_SLICE_PARAMETER_BUFFER_TYPE: VABufferType = 24;
pub const VA_ENC_PACKED_HEADER_PARAMETER_BUFFER_TYPE: VABufferType = 25;
pub const VA_ENC_PACKED_HEADER_DATA_BUFFER_TYPE: VABufferType = 26;
pub const VA_ENC_MISC_PARAMETER_BUFFER_TYPE: VABufferType = 27;
pub const VA_PROC_PIPELINE_PARAMETER_BUFFER_TYPE: VABufferType = 41;

pub const VA_ENC_MISC_PARAMETER_TYPE_FRAME_RATE: u32 = 0;
pub const VA_ENC_MISC_PARAMETER_TYPE_RATE_CONTROL: u32 = 1;
pub const VA_ENC_MISC_PARAMETER_TYPE_HRD: u32 = 5;

pub const VA_ENC_PACKED_HEADER_TYPE_SEQUENCE: u32 = 1;
pub const VA_ENC_PACKED_HEADER_TYPE_PICTURE: u32 = 2;

pub const VA_PICTURE_H264_INVALID: u32 = 0x1;
pub const VA_PICTURE_H264_SHORT_TERM_REFERENCE: u32 = 0x8;
pub const VA_PICTURE_H264_LONG_TERM_REFERENCE: u32 = 0x10;
pub const VA_PICTURE_HEVC_INVALID: u32 = 0x1;
pub const VA_PICTURE_HEVC_RPS_ST_CURR_BEFORE: u32 = 0x10;
pub const VA_PICTURE_HEVC_RPS_ST_CURR_AFTER: u32 = 0x20;
pub const VA_SLICE_DATA_FLAG_ALL: u32 = 0;

pub const VA_CODED_BUF_STATUS_SLICE_OVERFLOW_MASK: u32 = 0x200;
/// VA_FOURCC('N', 'V', '1', '2').
pub const VA_FOURCC_NV12: u32 = 0x3231_564e;
/// VA_FOURCC('B', 'G', 'R', 'A').
pub const VA_FOURCC_BGRA: u32 = 0x4152_4742;
/// VA_FOURCC('B', 'G', 'R', 'X').
pub const VA_FOURCC_BGRX: u32 = 0x5852_4742;
/// DRM_FORMAT_R8 = fourcc('R', '8', ' ', ' ').
pub const DRM_FORMAT_R8: u32 = 0x2020_3852;
/// DRM_FORMAT_GR88 = fourcc('G', 'R', '8', '8').
pub const DRM_FORMAT_GR88: u32 = 0x3838_5247;

/// `va.h`: `VASurfaceAttrib` types & flags for DRM PRIME 2 import.
pub const VA_SURFACE_ATTRIB_MEMORY_TYPE: c_int = 6;
pub const VA_SURFACE_ATTRIB_EXTERNAL_BUFFER_DESCRIPTOR: c_int = 7;
pub const VA_SURFACE_ATTRIB_SETTABLE: u32 = 0x0000_0002;
pub const VA_GENERIC_VALUE_TYPE_INTEGER: c_int = 1;
pub const VA_GENERIC_VALUE_TYPE_POINTER: c_int = 3;

/// `va_vpp.h`: color standards & mirror flags.
pub const VA_PROC_COLOR_STANDARD_NONE: c_int = 0;
pub const VA_PROC_COLOR_STANDARD_BT601: c_int = 1;
pub const VA_PROC_COLOR_STANDARD_BT709: c_int = 2;
pub const VA_MIRROR_NONE: u32 = 0;
pub const VA_MIRROR_VERTICAL: u32 = 2;
pub const VA_FILTER_SCALING_DEFAULT: u32 = 0x0000_0000;
pub const VA_FILTER_SCALING_HQ: u32 = 0x0000_0200;

/// `va_drmcommon.h`: export surfaces as `VADRMPRIMESurfaceDescriptor` (DRM PRIME 2).
pub const VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2: u32 = 0x4000_0000;
/// `va.h`: flags for `vaExportSurfaceHandle`.
pub const VA_EXPORT_SURFACE_READ_ONLY: u32 = 0x0001;
pub const VA_EXPORT_SURFACE_SEPARATE_LAYERS: u32 = 0x0004;

const VA_PADDING_LOW: usize = 4;
const VA_PADDING_MEDIUM: usize = 8;
const VA_PADDING_HIGH: usize = 16;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct VAConfigAttrib {
    pub type_: VAConfigAttribType,
    pub value: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct VAPictureH264 {
    pub picture_id: VASurfaceID,
    pub frame_idx: u32,
    pub flags: u32,
    pub top_field_order_cnt: i32,
    pub bottom_field_order_cnt: i32,
    pub va_reserved: [u32; VA_PADDING_LOW],
}

impl VAPictureH264 {
    pub const INVALID: VAPictureH264 = VAPictureH264 {
        picture_id: VA_INVALID_SURFACE,
        frame_idx: 0,
        flags: VA_PICTURE_H264_INVALID,
        top_field_order_cnt: 0,
        bottom_field_order_cnt: 0,
        va_reserved: [0; VA_PADDING_LOW],
    };
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VAEncSequenceParameterBufferH264 {
    pub seq_parameter_set_id: u8,
    pub level_idc: u8,
    pub intra_period: u32,
    pub intra_idr_period: u32,
    pub ip_period: u32,
    pub bits_per_second: u32,
    pub max_num_ref_frames: u32,
    pub picture_width_in_mbs: u16,
    pub picture_height_in_mbs: u16,
    /// chroma_format_idc:2, frame_mbs_only_flag:1, mb_adaptive_frame_field_flag:1,
    /// seq_scaling_matrix_present_flag:1, direct_8x8_inference_flag:1,
    /// log2_max_frame_num_minus4:4, pic_order_cnt_type:2, log2_max_pic_order_cnt_lsb_minus4:4,
    /// delta_pic_order_always_zero_flag:1, from the least significant bit.
    pub seq_fields: u32,
    pub bit_depth_luma_minus8: u8,
    pub bit_depth_chroma_minus8: u8,
    pub num_ref_frames_in_pic_order_cnt_cycle: u8,
    pub offset_for_non_ref_pic: i32,
    pub offset_for_top_to_bottom_field: i32,
    pub offset_for_ref_frame: [i32; 256],
    pub frame_cropping_flag: u8,
    pub frame_crop_left_offset: u32,
    pub frame_crop_right_offset: u32,
    pub frame_crop_top_offset: u32,
    pub frame_crop_bottom_offset: u32,
    pub vui_parameters_present_flag: u8,
    pub vui_fields: u32,
    pub aspect_ratio_idc: u8,
    pub sar_width: u32,
    pub sar_height: u32,
    pub num_units_in_tick: u32,
    pub time_scale: u32,
    pub va_reserved: [u32; VA_PADDING_LOW],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VAEncPictureParameterBufferH264 {
    pub curr_pic: VAPictureH264,
    pub reference_frames: [VAPictureH264; 16],
    pub coded_buf: VABufferID,
    pub pic_parameter_set_id: u8,
    pub seq_parameter_set_id: u8,
    pub last_picture: u8,
    pub frame_num: u16,
    pub pic_init_qp: u8,
    pub num_ref_idx_l0_active_minus1: u8,
    pub num_ref_idx_l1_active_minus1: u8,
    pub chroma_qp_index_offset: i8,
    pub second_chroma_qp_index_offset: i8,
    /// idr_pic_flag:1, reference_pic_flag:2, entropy_coding_mode_flag:1, weighted_pred_flag:1,
    /// weighted_bipred_idc:2, constrained_intra_pred_flag:1, transform_8x8_mode_flag:1,
    /// deblocking_filter_control_present_flag:1, redundant_pic_cnt_present_flag:1,
    /// pic_order_present_flag:1, pic_scaling_matrix_present_flag:1.
    pub pic_fields: u32,
    pub va_reserved: [u32; VA_PADDING_LOW],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VAEncSliceParameterBufferH264 {
    pub macroblock_address: u32,
    pub num_macroblocks: u32,
    pub macroblock_info: VABufferID,
    pub slice_type: u8,
    pub pic_parameter_set_id: u8,
    pub idr_pic_id: u16,
    pub pic_order_cnt_lsb: u16,
    pub delta_pic_order_cnt_bottom: i32,
    pub delta_pic_order_cnt: [i32; 2],
    pub direct_spatial_mv_pred_flag: u8,
    pub num_ref_idx_active_override_flag: u8,
    pub num_ref_idx_l0_active_minus1: u8,
    pub num_ref_idx_l1_active_minus1: u8,
    pub ref_pic_list0: [VAPictureH264; 32],
    pub ref_pic_list1: [VAPictureH264; 32],
    pub luma_log2_weight_denom: u8,
    pub chroma_log2_weight_denom: u8,
    pub luma_weight_l0_flag: u8,
    pub luma_weight_l0: [i16; 32],
    pub luma_offset_l0: [i16; 32],
    pub chroma_weight_l0_flag: u8,
    pub chroma_weight_l0: [[i16; 2]; 32],
    pub chroma_offset_l0: [[i16; 2]; 32],
    pub luma_weight_l1_flag: u8,
    pub luma_weight_l1: [i16; 32],
    pub luma_offset_l1: [i16; 32],
    pub chroma_weight_l1_flag: u8,
    pub chroma_weight_l1: [[i16; 2]; 32],
    pub chroma_offset_l1: [[i16; 2]; 32],
    pub cabac_init_idc: u8,
    pub slice_qp_delta: i8,
    pub disable_deblocking_filter_idc: u8,
    pub slice_alpha_c0_offset_div2: i8,
    pub slice_beta_offset_div2: i8,
    pub va_reserved: [u32; VA_PADDING_LOW],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VAEncPackedHeaderParameterBuffer {
    pub type_: u32,
    pub bit_length: u32,
    pub has_emulation_bytes: u8,
    pub va_reserved: [u32; VA_PADDING_LOW],
}

/// VAEncMiscParameterBuffer: a type, then the parameter's own struct.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct VAEncMiscParameter<T> {
    pub type_: u32,
    pub parameter: T,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct VAEncMiscParameterRateControl {
    pub bits_per_second: u32,
    pub target_percentage: u32,
    pub window_size: u32,
    pub initial_qp: u32,
    pub min_qp: u32,
    pub basic_unit_size: u32,
    /// reset:1, disable_frame_skip:1, disable_bit_stuffing:1, mb_rate_control:4, temporal_id:8,
    /// cfs_I_frames:1, enable_parallel_brc:1, enable_dynamic_scaling:1, frame_tolerance_mode:2.
    pub rc_flags: u32,
    pub icq_quality_factor: u32,
    pub max_qp: u32,
    pub quality_factor: u32,
    pub target_frame_size: u32,
    pub va_reserved: [u32; VA_PADDING_LOW],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct VAEncMiscParameterFrameRate {
    pub framerate: u32,
    pub framerate_flags: u32,
    pub va_reserved: [u32; VA_PADDING_LOW],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct VAEncMiscParameterHRD {
    pub initial_buffer_fullness: u32,
    pub buffer_size: u32,
    pub va_reserved: [u32; VA_PADDING_LOW],
}

#[repr(C)]
pub struct VACodedBufferSegment {
    pub size: u32,
    pub bit_offset: u32,
    pub status: u32,
    pub reserved: u32,
    pub buf: *mut c_void,
    pub next: *mut c_void,
    pub va_reserved: [u32; VA_PADDING_LOW],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VAPictureParameterBufferH264 {
    pub curr_pic: VAPictureH264,
    pub reference_frames: [VAPictureH264; 16],
    pub picture_width_in_mbs_minus1: u16,
    pub picture_height_in_mbs_minus1: u16,
    pub bit_depth_luma_minus8: u8,
    pub bit_depth_chroma_minus8: u8,
    pub num_ref_frames: u8,
    /// chroma_format_idc:2, residual_colour_transform_flag:1,
    /// gaps_in_frame_num_value_allowed_flag:1, frame_mbs_only_flag:1,
    /// mb_adaptive_frame_field_flag:1, direct_8x8_inference_flag:1, MinLumaBiPredSize8x8:1,
    /// log2_max_frame_num_minus4:4, pic_order_cnt_type:2, log2_max_pic_order_cnt_lsb_minus4:4,
    /// delta_pic_order_always_zero_flag:1.
    pub seq_fields: u32,
    pub num_slice_groups_minus1: u8,
    pub slice_group_map_type: u8,
    pub slice_group_change_rate_minus1: u16,
    pub pic_init_qp_minus26: i8,
    pub pic_init_qs_minus26: i8,
    pub chroma_qp_index_offset: i8,
    pub second_chroma_qp_index_offset: i8,
    /// entropy_coding_mode_flag:1, weighted_pred_flag:1, weighted_bipred_idc:2,
    /// transform_8x8_mode_flag:1, field_pic_flag:1, constrained_intra_pred_flag:1,
    /// pic_order_present_flag:1, deblocking_filter_control_present_flag:1,
    /// redundant_pic_cnt_present_flag:1, reference_pic_flag:1.
    pub pic_fields: u32,
    pub frame_num: u16,
    pub va_reserved: [u32; VA_PADDING_MEDIUM],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VAIQMatrixBufferH264 {
    pub scaling_list4x4: [[u8; 16]; 6],
    pub scaling_list8x8: [[u8; 64]; 2],
    pub va_reserved: [u32; VA_PADDING_LOW],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VASliceParameterBufferH264 {
    pub slice_data_size: u32,
    pub slice_data_offset: u32,
    pub slice_data_flag: u32,
    pub slice_data_bit_offset: u16,
    pub first_mb_in_slice: u16,
    pub slice_type: u8,
    pub direct_spatial_mv_pred_flag: u8,
    pub num_ref_idx_l0_active_minus1: u8,
    pub num_ref_idx_l1_active_minus1: u8,
    pub cabac_init_idc: u8,
    pub slice_qp_delta: i8,
    pub disable_deblocking_filter_idc: u8,
    pub slice_alpha_c0_offset_div2: i8,
    pub slice_beta_offset_div2: i8,
    pub ref_pic_list0: [VAPictureH264; 32],
    pub ref_pic_list1: [VAPictureH264; 32],
    pub luma_log2_weight_denom: u8,
    pub chroma_log2_weight_denom: u8,
    pub luma_weight_l0_flag: u8,
    pub luma_weight_l0: [i16; 32],
    pub luma_offset_l0: [i16; 32],
    pub chroma_weight_l0_flag: u8,
    pub chroma_weight_l0: [[i16; 2]; 32],
    pub chroma_offset_l0: [[i16; 2]; 32],
    pub luma_weight_l1_flag: u8,
    pub luma_weight_l1: [i16; 32],
    pub luma_offset_l1: [i16; 32],
    pub chroma_weight_l1_flag: u8,
    pub chroma_weight_l1: [[i16; 2]; 32],
    pub chroma_offset_l1: [[i16; 2]; 32],
    pub va_reserved: [u32; VA_PADDING_LOW],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct VAImageFormat {
    pub fourcc: u32,
    pub byte_order: u32,
    pub bits_per_pixel: u32,
    pub depth: u32,
    pub red_mask: u32,
    pub green_mask: u32,
    pub blue_mask: u32,
    pub alpha_mask: u32,
    pub va_reserved: [u32; VA_PADDING_LOW],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct VAImage {
    pub image_id: VAImageID,
    pub format: VAImageFormat,
    pub buf: VABufferID,
    pub width: u16,
    pub height: u16,
    pub data_size: u32,
    pub num_planes: u32,
    pub pitches: [u32; 3],
    pub offsets: [u32; 3],
    pub num_palette_entries: i32,
    pub entry_bytes: i32,
    pub component_order: [i8; 4],
    pub va_reserved: [u32; VA_PADDING_LOW],
}

/// Element of `VADRMPRIMESurfaceDescriptor::objects` (`va/va_drmcommon.h`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct VADRMPRIMESurfaceDescriptorObject {
    pub fd: c_int,
    pub size: u32,
    pub drm_format_modifier: u64,
}

/// Element of `VADRMPRIMESurfaceDescriptor::layers` (`va/va_drmcommon.h`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct VADRMPRIMESurfaceDescriptorLayer {
    pub drm_format: u32,
    pub num_planes: u32,
    pub object_index: [u32; 4],
    pub offset: [u32; 4],
    pub pitch: [u32; 4],
}

/// Exported DRM PRIME 2 surface descriptor (`va/va_drmcommon.h`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct VADRMPRIMESurfaceDescriptor {
    pub fourcc: u32,
    pub width: u32,
    pub height: u32,
    pub num_objects: u32,
    pub objects: [VADRMPRIMESurfaceDescriptorObject; 4],
    pub num_layers: u32,
    pub layers: [VADRMPRIMESurfaceDescriptorLayer; 4],
}

// ---------------------------------------------------------------------------
// Surface attributes & Video Post-Processing (VPP) structs (va.h, va_vpp.h)
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy)]
pub union VAGenericValueData {
    pub i: i32,
    pub f: f32,
    pub p: *mut c_void,
    pub fn_: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VAGenericValue {
    pub type_: c_int,
    pub value: VAGenericValueData,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VASurfaceAttrib {
    pub type_: c_int,
    pub flags: u32,
    pub value: VAGenericValue,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct VARectangle {
    pub x: i16,
    pub y: i16,
    pub width: u16,
    pub height: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct VAProcColorProperties {
    pub chroma_sample_location: u8,
    pub color_range: u8,
    pub colour_primaries: u8,
    pub transfer_characteristics: u8,
    pub matrix_coefficients: u8,
    pub reserved: [u8; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VAProcPipelineParameterBuffer {
    pub surface: VASurfaceID,
    pub surface_region: *const VARectangle,
    pub surface_color_standard: c_int,
    pub output_region: *const VARectangle,
    pub output_background_color: u32,
    pub output_color_standard: c_int,
    pub pipeline_flags: u32,
    pub filter_flags: u32,
    pub filters: *mut VABufferID,
    pub num_filters: u32,
    pub forward_references: *mut VASurfaceID,
    pub num_forward_references: u32,
    pub backward_references: *mut VASurfaceID,
    pub num_backward_references: u32,
    pub rotation_state: u32,
    pub blend_state: *const c_void,
    pub mirror_state: u32,
    pub additional_outputs: *mut VASurfaceID,
    pub num_additional_outputs: u32,
    pub input_surface_flag: u32,
    pub output_surface_flag: u32,
    pub input_color_properties: VAProcColorProperties,
    pub output_color_properties: VAProcColorProperties,
    pub processing_mode: c_int,
    pub output_hdr_metadata: *const c_void,
    pub va_reserved: [u32; VA_PADDING_HIGH],
}

// ---------------------------------------------------------------------------
// HEVC encode & decode structs (va.h, va_enc_hevc.h, va_dec_hevc.h)
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct VAPictureHEVC {
    pub picture_id: VASurfaceID,
    pub pic_order_cnt: i32,
    pub flags: u32,
    pub va_reserved: [u32; VA_PADDING_LOW],
}

impl VAPictureHEVC {
    pub const INVALID: Self = Self {
        picture_id: VA_INVALID_SURFACE,
        pic_order_cnt: 0,
        flags: VA_PICTURE_HEVC_INVALID,
        va_reserved: [0; VA_PADDING_LOW],
    };
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VAEncSequenceParameterBufferHEVC {
    pub general_profile_idc: u8,
    pub general_level_idc: u8,
    pub general_tier_flag: u8,
    pub intra_period: u32,
    pub intra_idr_period: u32,
    pub ip_period: u32,
    pub bits_per_second: u32,
    pub pic_width_in_luma_samples: u16,
    pub pic_height_in_luma_samples: u16,
    pub seq_fields: u32,
    pub log2_min_luma_coding_block_size_minus3: u8,
    pub log2_diff_max_min_luma_coding_block_size: u8,
    pub log2_min_transform_block_size_minus2: u8,
    pub log2_diff_max_min_transform_block_size: u8,
    pub max_transform_hierarchy_depth_inter: u8,
    pub max_transform_hierarchy_depth_intra: u8,
    pub pcm_sample_bit_depth_luma_minus1: u32,
    pub pcm_sample_bit_depth_chroma_minus1: u32,
    pub log2_min_pcm_luma_coding_block_size_minus3: u32,
    pub log2_max_pcm_luma_coding_block_size_minus3: u32,
    pub vui_parameters_present_flag: u8,
    pub vui_fields: u32,
    pub aspect_ratio_idc: u8,
    pub sar_width: u32,
    pub sar_height: u32,
    pub vui_num_units_in_tick: u32,
    pub vui_time_scale: u32,
    pub min_spatial_segmentation_idc: u16,
    pub max_bytes_per_pic_denom: u8,
    pub max_bits_per_min_cu_denom: u8,
    pub scc_fields: u32,
    pub va_reserved: [u32; VA_PADDING_MEDIUM - 1],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VAEncPictureParameterBufferHEVC {
    pub decoded_curr_pic: VAPictureHEVC,
    pub reference_frames: [VAPictureHEVC; 15],
    pub coded_buf: VABufferID,
    pub collocated_ref_pic_index: u8,
    pub last_picture: u8,
    pub pic_init_qp: u8,
    pub diff_cu_qp_delta_depth: u8,
    pub pps_cb_qp_offset: i8,
    pub pps_cr_qp_offset: i8,
    pub num_tile_columns_minus1: u8,
    pub num_tile_rows_minus1: u8,
    pub column_width_minus1: [u8; 19],
    pub row_height_minus1: [u8; 21],
    pub log2_parallel_merge_level_minus2: u8,
    pub ctu_max_bitsize_allowed: u8,
    pub num_ref_idx_l0_default_active_minus1: u8,
    pub num_ref_idx_l1_default_active_minus1: u8,
    pub slice_pic_parameter_set_id: u8,
    pub nal_unit_type: u8,
    pub pic_fields: u32,
    pub hierarchical_level_plus1: u8,
    pub va_byte_reserved: u8,
    pub scc_fields: u16,
    pub va_reserved: [u32; VA_PADDING_HIGH - 1],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VAEncSliceParameterBufferHEVC {
    pub slice_segment_address: u32,
    pub num_ctu_in_slice: u32,
    pub slice_type: u8,
    pub slice_pic_parameter_set_id: u8,
    pub num_ref_idx_l0_active_minus1: u8,
    pub num_ref_idx_l1_active_minus1: u8,
    pub ref_pic_list0: [VAPictureHEVC; 15],
    pub ref_pic_list1: [VAPictureHEVC; 15],
    pub luma_log2_weight_denom: u8,
    pub delta_chroma_log2_weight_denom: i8,
    pub delta_luma_weight_l0: [i8; 15],
    pub luma_offset_l0: [i8; 15],
    pub delta_chroma_weight_l0: [[i8; 2]; 15],
    pub chroma_offset_l0: [[i8; 2]; 15],
    pub delta_luma_weight_l1: [i8; 15],
    pub luma_offset_l1: [i8; 15],
    pub delta_chroma_weight_l1: [[i8; 2]; 15],
    pub chroma_offset_l1: [[i8; 2]; 15],
    pub max_num_merge_cand: u8,
    pub slice_qp_delta: i8,
    pub slice_cb_qp_offset: i8,
    pub slice_cr_qp_offset: i8,
    pub slice_beta_offset_div2: i8,
    pub slice_tc_offset_div2: i8,
    pub slice_fields: u32,
    pub pred_weight_table_bit_offset: u32,
    pub pred_weight_table_bit_length: u32,
    pub va_reserved: [u32; VA_PADDING_MEDIUM - 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VAPictureParameterBufferHEVC {
    pub curr_pic: VAPictureHEVC,
    pub reference_frames: [VAPictureHEVC; 15],
    pub pic_width_in_luma_samples: u16,
    pub pic_height_in_luma_samples: u16,
    pub pic_fields: u32,
    pub sps_max_dec_pic_buffering_minus1: u8,
    pub bit_depth_luma_minus8: u8,
    pub bit_depth_chroma_minus8: u8,
    pub pcm_sample_bit_depth_luma_minus1: u8,
    pub pcm_sample_bit_depth_chroma_minus1: u8,
    pub log2_min_luma_coding_block_size_minus3: u8,
    pub log2_diff_max_min_luma_coding_block_size: u8,
    pub log2_min_transform_block_size_minus2: u8,
    pub log2_diff_max_min_transform_block_size: u8,
    pub log2_min_pcm_luma_coding_block_size_minus3: u8,
    pub log2_diff_max_min_pcm_luma_coding_block_size: u8,
    pub max_transform_hierarchy_depth_intra: u8,
    pub max_transform_hierarchy_depth_inter: u8,
    pub init_qp_minus26: i8,
    pub diff_cu_qp_delta_depth: u8,
    pub pps_cb_qp_offset: i8,
    pub pps_cr_qp_offset: i8,
    pub log2_parallel_merge_level_minus2: u8,
    pub num_tile_columns_minus1: u8,
    pub num_tile_rows_minus1: u8,
    pub column_width_minus1: [u16; 19],
    pub row_height_minus1: [u16; 21],
    pub slice_parsing_fields: u32,
    pub log2_max_pic_order_cnt_lsb_minus4: u8,
    pub num_short_term_ref_pic_sets: u8,
    pub num_long_term_ref_pic_sps: u8,
    pub num_ref_idx_l0_default_active_minus1: u8,
    pub num_ref_idx_l1_default_active_minus1: u8,
    pub pps_beta_offset_div2: i8,
    pub pps_tc_offset_div2: i8,
    pub num_extra_slice_header_bits: u8,
    pub st_rps_bits: u32,
    pub va_reserved: [u32; VA_PADDING_MEDIUM],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VAIQMatrixBufferHEVC {
    pub scaling_list_4x4: [[u8; 16]; 6],
    pub scaling_list_8x8: [[u8; 64]; 6],
    pub scaling_list_16x16: [[u8; 64]; 6],
    pub scaling_list_32x32: [[u8; 64]; 2],
    pub scaling_list_dc_16x16: [u8; 6],
    pub scaling_list_dc_32x32: [u8; 2],
    pub va_reserved: [u32; VA_PADDING_LOW],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VASliceParameterBufferHEVC {
    pub slice_data_size: u32,
    pub slice_data_offset: u32,
    pub slice_data_flag: u32,
    pub slice_data_byte_offset: u32,
    pub slice_segment_address: u32,
    pub ref_pic_list: [[u8; 15]; 2],
    pub long_slice_flags: u32,
    pub collocated_ref_idx: u8,
    pub num_ref_idx_l0_active_minus1: u8,
    pub num_ref_idx_l1_active_minus1: u8,
    pub slice_qp_delta: i8,
    pub slice_cb_qp_offset: i8,
    pub slice_cr_qp_offset: i8,
    pub slice_beta_offset_div2: i8,
    pub slice_tc_offset_div2: i8,
    pub luma_log2_weight_denom: u8,
    pub delta_chroma_log2_weight_denom: i8,
    pub delta_luma_weight_l0: [i8; 15],
    pub luma_offset_l0: [i8; 15],
    pub delta_chroma_weight_l0: [[i8; 2]; 15],
    pub chroma_offset_l0: [[i8; 2]; 15],
    pub delta_luma_weight_l1: [i8; 15],
    pub luma_offset_l1: [i8; 15],
    pub delta_chroma_weight_l1: [[i8; 2]; 15],
    pub chroma_offset_l1: [[i8; 2]; 15],
    pub five_minus_max_num_merge_cand: u8,
    pub num_entry_point_offsets: u16,
    pub entry_offset_to_subset_array: u16,
    pub slice_data_num_emu_prevn_bytes: u16,
    pub va_reserved: [u32; VA_PADDING_LOW - 2],
}

// ---------------------------------------------------------------------------
// AV1 encode & decode structs (va_enc_av1.h, va_dec_av1.h)
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VAWarpedMotionParamsAV1 {
    pub wmtype: u32,
    pub wmmat: [i32; 8],
    pub invalid: u8,
    pub va_reserved: [u32; VA_PADDING_LOW],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VAEncSegParamAV1 {
    pub seg_flags: u8,
    pub segment_number: u8,
    pub feature_data: [[i16; 8]; 8],
    pub feature_mask: [u8; 8],
    pub va_reserved: [u32; VA_PADDING_LOW],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VAEncSequenceParameterBufferAV1 {
    pub seq_profile: u8,
    pub seq_level_idx: u8,
    pub seq_tier: u8,
    pub hierarchical_flag: u8,
    pub intra_period: u32,
    pub ip_period: u32,
    pub bits_per_second: u32,
    pub seq_fields: u32,
    pub order_hint_bits_minus_1: u8,
    pub va_reserved: [u32; VA_PADDING_HIGH],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VAEncPictureParameterBufferAV1 {
    pub frame_width_minus_1: u16,
    pub frame_height_minus_1: u16,
    pub reconstructed_frame: VASurfaceID,
    pub coded_buf: VABufferID,
    pub reference_frames: [VASurfaceID; 8],
    pub ref_frame_idx: [u8; 7],
    pub hierarchical_level_plus1: u8,
    pub primary_ref_frame: u8,
    pub order_hint: u8,
    pub refresh_frame_flags: u8,
    pub reserved8bits1: u8,
    pub ref_frame_ctrl_l0: u32,
    pub ref_frame_ctrl_l1: u32,
    pub picture_flags: u32,
    pub seg_id_block_size: u8,
    pub num_tile_groups_minus1: u8,
    pub temporal_id: u8,
    pub filter_level: [u8; 2],
    pub filter_level_u: u8,
    pub filter_level_v: u8,
    pub loop_filter_flags: u8,
    pub superres_scale_denominator: u8,
    pub interpolation_filter: u8,
    pub ref_deltas: [i8; 8],
    pub mode_deltas: [i8; 2],
    pub base_qindex: u8,
    pub y_dc_delta_q: i8,
    pub u_dc_delta_q: i8,
    pub u_ac_delta_q: i8,
    pub v_dc_delta_q: i8,
    pub v_ac_delta_q: i8,
    pub min_base_qindex: u8,
    pub max_base_qindex: u8,
    pub qmatrix_flags: u16,
    pub reserved16bits1: u16,
    pub mode_control_flags: u32,
    pub segments: VAEncSegParamAV1,
    pub tile_cols: u8,
    pub tile_rows: u8,
    pub reserved16bits2: u16,
    pub width_in_sbs_minus_1: [u16; 63],
    pub height_in_sbs_minus_1: [u16; 63],
    pub context_update_tile_id: u16,
    pub cdef_damping_minus_3: u8,
    pub cdef_bits: u8,
    pub cdef_y_strengths: [u8; 8],
    pub cdef_uv_strengths: [u8; 8],
    pub loop_restoration_flags: u16,
    pub wm: [VAWarpedMotionParamsAV1; 7],
    pub bit_offset_qindex: u32,
    pub bit_offset_segmentation: u32,
    pub bit_offset_loopfilter_params: u32,
    pub bit_offset_cdef_params: u32,
    pub size_in_bits_cdef_params: u32,
    pub byte_offset_frame_hdr_obu_size: u32,
    pub size_in_bits_frame_hdr_obu: u32,
    pub tile_group_obu_hdr_info: u8,
    pub number_skip_frames: u8,
    pub reserved16bits3: u16,
    pub skip_frames_reduced_size: i32,
    pub va_reserved: [u32; VA_PADDING_HIGH],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VAEncTileGroupBufferAV1 {
    pub tg_start: u8,
    pub tg_end: u8,
    pub va_reserved: [u32; VA_PADDING_LOW],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VASegmentationStructAV1 {
    pub segment_info_fields: u32,
    pub feature_data: [[i16; 8]; 8],
    pub feature_mask: [u8; 8],
    pub va_reserved: [u32; VA_PADDING_LOW],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VAFilmGrainStructAV1 {
    pub film_grain_info_fields: u32,
    pub grain_seed: u16,
    pub num_y_points: u8,
    pub point_y_value: [u8; 14],
    pub point_y_scaling: [u8; 14],
    pub num_cb_points: u8,
    pub point_cb_value: [u8; 10],
    pub point_cb_scaling: [u8; 10],
    pub num_cr_points: u8,
    pub point_cr_value: [u8; 10],
    pub point_cr_scaling: [u8; 10],
    pub ar_coeffs_y: [i8; 24],
    pub ar_coeffs_cb: [i8; 25],
    pub ar_coeffs_cr: [i8; 25],
    pub cb_mult: u8,
    pub cb_luma_mult: u8,
    pub cb_offset: u16,
    pub cr_mult: u8,
    pub cr_luma_mult: u8,
    pub cr_offset: u16,
    pub va_reserved: [u32; VA_PADDING_LOW],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VADecPictureParameterBufferAV1 {
    pub profile: u8,
    pub order_hint_bits_minus_1: u8,
    pub bit_depth_idx: u8,
    pub matrix_coefficients: u8,
    pub seq_info_fields: u32,
    pub current_frame: VASurfaceID,
    pub current_display_picture: VASurfaceID,
    pub anchor_frames_num: u8,
    pub anchor_frames_list: *mut VASurfaceID,
    pub frame_width_minus1: u16,
    pub frame_height_minus1: u16,
    pub output_frame_width_in_tiles_minus_1: u16,
    pub output_frame_height_in_tiles_minus_1: u16,
    pub ref_frame_map: [VASurfaceID; 8],
    pub ref_frame_idx: [u8; 7],
    pub primary_ref_frame: u8,
    pub order_hint: u8,
    pub seg_info: VASegmentationStructAV1,
    pub film_grain_info: VAFilmGrainStructAV1,
    pub tile_cols: u8,
    pub tile_rows: u8,
    pub width_in_sbs_minus_1: [u16; 63],
    pub height_in_sbs_minus_1: [u16; 63],
    pub tile_count_minus_1: u16,
    pub context_update_tile_id: u16,
    pub pic_info_fields: u32,
    pub superres_scale_denominator: u8,
    pub interp_filter: u8,
    pub filter_level: [u8; 2],
    pub filter_level_u: u8,
    pub filter_level_v: u8,
    pub loop_filter_info_fields: u8,
    pub ref_deltas: [i8; 8],
    pub mode_deltas: [i8; 2],
    pub base_qindex: u8,
    pub y_dc_delta_q: i8,
    pub u_dc_delta_q: i8,
    pub u_ac_delta_q: i8,
    pub v_dc_delta_q: i8,
    pub v_ac_delta_q: i8,
    pub qmatrix_fields: u16,
    pub mode_control_fields: u32,
    pub cdef_damping_minus_3: u8,
    pub cdef_bits: u8,
    pub cdef_y_strengths: [u8; 8],
    pub cdef_uv_strengths: [u8; 8],
    pub loop_restoration_fields: u16,
    pub wm: [VAWarpedMotionParamsAV1; 7],
    pub va_reserved: [u32; VA_PADDING_MEDIUM],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VASliceParameterBufferAV1 {
    pub slice_data_size: u32,
    pub slice_data_offset: u32,
    pub slice_data_flag: u32,
    pub tile_row: u16,
    pub tile_column: u16,
    pub tg_start: u16,
    pub tg_end: u16,
    pub anchor_frame_idx: u8,
    pub tile_idx_in_tile_list: u16,
    pub va_reserved: [u32; VA_PADDING_LOW],
}

/// A zeroed parameter struct. Every type it is used for is plain integers, arrays of them and
/// raw pointers, for which all-zero bytes are a valid value (and the header's own default).
pub fn zeroed<T: Copy>() -> T {
    // SAFETY: see above; only the structs of this module are passed.
    unsafe { std::mem::zeroed() }
}

// Sizes and key field offsets from the C declarations (LP64), cross-checked against
// `crates/rdx-vaapi/abi/check_libva_layout.c` (compiled against system `libva-dev` in Linux CI).
#[cfg(target_pointer_width = "64")]
const _: () = {
    use std::mem::{offset_of, size_of};
    assert!(size_of::<VAConfigAttrib>() == 8);
    assert!(size_of::<VAPictureH264>() == 36);
    assert!(size_of::<VAEncSequenceParameterBufferH264>() == 1132);
    assert!(size_of::<VAEncPictureParameterBufferH264>() == 648);
    assert!(offset_of!(VAEncPictureParameterBufferH264, coded_buf) == 612);
    assert!(offset_of!(VAEncPictureParameterBufferH264, frame_num) == 620);
    assert!(offset_of!(VAEncPictureParameterBufferH264, pic_fields) == 628);
    assert!(offset_of!(VAEncPictureParameterBufferH264, va_reserved) == 632);
    assert!(size_of::<VAEncSliceParameterBufferH264>() == 3140);
    assert!(size_of::<VAEncPackedHeaderParameterBuffer>() == 28);
    assert!(size_of::<VAEncMiscParameterRateControl>() == 60);
    assert!(size_of::<VAEncMiscParameterFrameRate>() == 24);
    assert!(size_of::<VAEncMiscParameterHRD>() == 24);
    assert!(size_of::<VACodedBufferSegment>() == 48);
    assert!(size_of::<VAPictureParameterBufferH264>() == 672);
    assert!(offset_of!(VAPictureParameterBufferH264, seq_fields) == 620);
    assert!(offset_of!(VAPictureParameterBufferH264, pic_fields) == 632);
    assert!(offset_of!(VAPictureParameterBufferH264, frame_num) == 636);
    assert!(offset_of!(VAPictureParameterBufferH264, va_reserved) == 640);
    assert!(size_of::<VAIQMatrixBufferH264>() == 240);
    assert!(size_of::<VASliceParameterBufferH264>() == 3128);
    assert!(size_of::<VAImageFormat>() == 48);
    assert!(size_of::<VAImage>() == 120);
    assert!(size_of::<VADRMPRIMESurfaceDescriptorObject>() == 16);
    assert!(offset_of!(VADRMPRIMESurfaceDescriptorObject, fd) == 0);
    assert!(offset_of!(VADRMPRIMESurfaceDescriptorObject, size) == 4);
    assert!(offset_of!(VADRMPRIMESurfaceDescriptorObject, drm_format_modifier) == 8);
    assert!(size_of::<VADRMPRIMESurfaceDescriptorLayer>() == 56);
    assert!(offset_of!(VADRMPRIMESurfaceDescriptorLayer, drm_format) == 0);
    assert!(offset_of!(VADRMPRIMESurfaceDescriptorLayer, num_planes) == 4);
    assert!(offset_of!(VADRMPRIMESurfaceDescriptorLayer, object_index) == 8);
    assert!(offset_of!(VADRMPRIMESurfaceDescriptorLayer, offset) == 24);
    assert!(offset_of!(VADRMPRIMESurfaceDescriptorLayer, pitch) == 40);
    assert!(size_of::<VADRMPRIMESurfaceDescriptor>() == 312);
    assert!(offset_of!(VADRMPRIMESurfaceDescriptor, fourcc) == 0);
    assert!(offset_of!(VADRMPRIMESurfaceDescriptor, width) == 4);
    assert!(offset_of!(VADRMPRIMESurfaceDescriptor, height) == 8);
    assert!(offset_of!(VADRMPRIMESurfaceDescriptor, num_objects) == 12);
    assert!(offset_of!(VADRMPRIMESurfaceDescriptor, objects) == 16);
    assert!(offset_of!(VADRMPRIMESurfaceDescriptor, num_layers) == 80);
    assert!(offset_of!(VADRMPRIMESurfaceDescriptor, layers) == 84);
    assert!(size_of::<VAGenericValue>() == 16);
    assert!(size_of::<VASurfaceAttrib>() == 24);
    assert!(size_of::<VARectangle>() == 8);
    assert!(size_of::<VAProcColorProperties>() == 8);
    assert!(size_of::<VAProcPipelineParameterBuffer>() == 224);
    assert!(offset_of!(VAProcPipelineParameterBuffer, mirror_state) == 104);
    assert!(offset_of!(VAProcPipelineParameterBuffer, input_color_properties) == 132);
    assert!(offset_of!(VAProcPipelineParameterBuffer, output_color_properties) == 140);
    assert!(offset_of!(VAProcPipelineParameterBuffer, output_hdr_metadata) == 152);
    assert!(offset_of!(VAProcPipelineParameterBuffer, va_reserved) == 160);
    assert!(size_of::<VAPictureHEVC>() == 28);
    assert!(size_of::<VAEncSequenceParameterBufferHEVC>() == 116);
    assert!(size_of::<VAEncPictureParameterBufferHEVC>() == 576);
    assert!(offset_of!(VAEncPictureParameterBufferHEVC, coded_buf) == 448);
    assert!(offset_of!(VAEncPictureParameterBufferHEVC, pic_fields) == 508);
    assert!(offset_of!(VAEncPictureParameterBufferHEVC, scc_fields) == 514);
    assert!(offset_of!(VAEncPictureParameterBufferHEVC, va_reserved) == 516);
    assert!(size_of::<VAEncSliceParameterBufferHEVC>() == 1076);
    assert!(offset_of!(VAEncSliceParameterBufferHEVC, ref_pic_list0) == 12);
    assert!(offset_of!(VAEncSliceParameterBufferHEVC, ref_pic_list1) == 432);
    assert!(offset_of!(VAEncSliceParameterBufferHEVC, slice_fields) == 1040);
    assert!(offset_of!(VAEncSliceParameterBufferHEVC, va_reserved) == 1052);
    assert!(size_of::<VAPictureParameterBufferHEVC>() == 604);
    assert!(offset_of!(VAPictureParameterBufferHEVC, pic_fields) == 452);
    assert!(offset_of!(VAPictureParameterBufferHEVC, column_width_minus1) == 476);
    assert!(offset_of!(VAPictureParameterBufferHEVC, slice_parsing_fields) == 556);
    assert!(offset_of!(VAPictureParameterBufferHEVC, st_rps_bits) == 568);
    assert!(offset_of!(VAPictureParameterBufferHEVC, va_reserved) == 572);
    assert!(size_of::<VAIQMatrixBufferHEVC>() == 1016);
    assert!(offset_of!(VAIQMatrixBufferHEVC, scaling_list_4x4) == 0);
    assert!(offset_of!(VAIQMatrixBufferHEVC, scaling_list_8x8) == 96);
    assert!(offset_of!(VAIQMatrixBufferHEVC, scaling_list_16x16) == 480);
    assert!(offset_of!(VAIQMatrixBufferHEVC, scaling_list_32x32) == 864);
    assert!(offset_of!(VAIQMatrixBufferHEVC, scaling_list_dc_16x16) == 992);
    assert!(offset_of!(VAIQMatrixBufferHEVC, scaling_list_dc_32x32) == 998);
    assert!(offset_of!(VAIQMatrixBufferHEVC, va_reserved) == 1000);
    assert!(size_of::<VASliceParameterBufferHEVC>() == 264);
    assert!(offset_of!(VASliceParameterBufferHEVC, ref_pic_list) == 20);
    assert!(offset_of!(VASliceParameterBufferHEVC, long_slice_flags) == 52);
    assert!(offset_of!(VASliceParameterBufferHEVC, five_minus_max_num_merge_cand) == 246);
    assert!(offset_of!(VASliceParameterBufferHEVC, num_entry_point_offsets) == 248);
    assert!(offset_of!(VASliceParameterBufferHEVC, entry_offset_to_subset_array) == 250);
    assert!(offset_of!(VASliceParameterBufferHEVC, slice_data_num_emu_prevn_bytes) == 252);
    assert!(offset_of!(VASliceParameterBufferHEVC, va_reserved) == 256);
    assert!(size_of::<VAWarpedMotionParamsAV1>() == 56);
    assert!(offset_of!(VAWarpedMotionParamsAV1, wmtype) == 0);
    assert!(offset_of!(VAWarpedMotionParamsAV1, wmmat) == 4);
    assert!(offset_of!(VAWarpedMotionParamsAV1, invalid) == 36);
    assert!(offset_of!(VAWarpedMotionParamsAV1, va_reserved) == 40);
    assert!(size_of::<VAEncSegParamAV1>() == 156);
    assert!(offset_of!(VAEncSegParamAV1, seg_flags) == 0);
    assert!(offset_of!(VAEncSegParamAV1, segment_number) == 1);
    assert!(offset_of!(VAEncSegParamAV1, feature_data) == 2);
    assert!(offset_of!(VAEncSegParamAV1, feature_mask) == 130);
    assert!(offset_of!(VAEncSegParamAV1, va_reserved) == 140);
    assert!(size_of::<VAEncSequenceParameterBufferAV1>() == 88);
    assert!(size_of::<VAEncPictureParameterBufferAV1>() == 1032);
    assert!(offset_of!(VAEncPictureParameterBufferAV1, ref_frame_ctrl_l0) == 56);
    assert!(offset_of!(VAEncPictureParameterBufferAV1, picture_flags) == 64);
    assert!(offset_of!(VAEncPictureParameterBufferAV1, seg_id_block_size) == 68);
    assert!(offset_of!(VAEncPictureParameterBufferAV1, num_tile_groups_minus1) == 69);
    assert!(offset_of!(VAEncPictureParameterBufferAV1, temporal_id) == 70);
    assert!(offset_of!(VAEncPictureParameterBufferAV1, ref_deltas) == 78);
    assert!(offset_of!(VAEncPictureParameterBufferAV1, mode_deltas) == 86);
    assert!(offset_of!(VAEncPictureParameterBufferAV1, base_qindex) == 88);
    assert!(offset_of!(VAEncPictureParameterBufferAV1, qmatrix_flags) == 96);
    assert!(offset_of!(VAEncPictureParameterBufferAV1, mode_control_flags) == 100);
    assert!(offset_of!(VAEncPictureParameterBufferAV1, segments) == 104);
    assert!(offset_of!(VAEncPictureParameterBufferAV1, tile_cols) == 260);
    assert!(offset_of!(VAEncPictureParameterBufferAV1, tile_rows) == 261);
    assert!(offset_of!(VAEncPictureParameterBufferAV1, width_in_sbs_minus_1) == 264);
    assert!(offset_of!(VAEncPictureParameterBufferAV1, height_in_sbs_minus_1) == 390);
    assert!(offset_of!(VAEncPictureParameterBufferAV1, context_update_tile_id) == 516);
    assert!(offset_of!(VAEncPictureParameterBufferAV1, cdef_damping_minus_3) == 518);
    assert!(offset_of!(VAEncPictureParameterBufferAV1, loop_restoration_flags) == 536);
    assert!(offset_of!(VAEncPictureParameterBufferAV1, wm) == 540);
    assert!(offset_of!(VAEncPictureParameterBufferAV1, bit_offset_qindex) == 932);
    assert!(offset_of!(VAEncPictureParameterBufferAV1, bit_offset_cdef_params) == 944);
    assert!(
        offset_of!(
            VAEncPictureParameterBufferAV1,
            byte_offset_frame_hdr_obu_size
        ) == 952
    );
    assert!(offset_of!(VAEncPictureParameterBufferAV1, size_in_bits_frame_hdr_obu) == 956);
    assert!(offset_of!(VAEncPictureParameterBufferAV1, tile_group_obu_hdr_info) == 960);
    assert!(offset_of!(VAEncPictureParameterBufferAV1, number_skip_frames) == 961);
    assert!(offset_of!(VAEncPictureParameterBufferAV1, skip_frames_reduced_size) == 964);
    assert!(offset_of!(VAEncPictureParameterBufferAV1, va_reserved) == 968);
    assert!(size_of::<VAEncTileGroupBufferAV1>() == 20);
    assert!(size_of::<VASegmentationStructAV1>() == 156);
    assert!(size_of::<VAFilmGrainStructAV1>() == 176);
    assert!(offset_of!(VAFilmGrainStructAV1, cr_offset) == 158);
    assert!(offset_of!(VAFilmGrainStructAV1, va_reserved) == 160);
    assert!(size_of::<VADecPictureParameterBufferAV1>() == 1160);
    assert!(offset_of!(VADecPictureParameterBufferAV1, anchor_frames_list) == 24);
    assert!(offset_of!(VADecPictureParameterBufferAV1, seg_info) == 84);
    assert!(offset_of!(VADecPictureParameterBufferAV1, film_grain_info) == 240);
    assert!(offset_of!(VADecPictureParameterBufferAV1, tile_cols) == 416);
    assert!(offset_of!(VADecPictureParameterBufferAV1, width_in_sbs_minus_1) == 418);
    assert!(offset_of!(VADecPictureParameterBufferAV1, pic_info_fields) == 676);
    assert!(offset_of!(VADecPictureParameterBufferAV1, ref_deltas) == 687);
    assert!(offset_of!(VADecPictureParameterBufferAV1, base_qindex) == 697);
    assert!(offset_of!(VADecPictureParameterBufferAV1, qmatrix_fields) == 704);
    assert!(offset_of!(VADecPictureParameterBufferAV1, mode_control_fields) == 708);
    assert!(offset_of!(VADecPictureParameterBufferAV1, cdef_damping_minus_3) == 712);
    assert!(offset_of!(VADecPictureParameterBufferAV1, loop_restoration_fields) == 730);
    assert!(offset_of!(VADecPictureParameterBufferAV1, wm) == 732);
    assert!(offset_of!(VADecPictureParameterBufferAV1, va_reserved) == 1124);
    assert!(size_of::<VASliceParameterBufferAV1>() == 40);
};

#[cfg(all(test, target_pointer_width = "64"))]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::mem::{offset_of, size_of};

    /// Protects Track S3 Gate (a): every `sizeof` and `offsetof` checked against real
    /// `libva-dev` C headers in `abi/check_libva_layout.c` must exactly match Rust's
    /// `#[repr(C)]` struct sizes and field offsets so neither side can drift silently.
    #[test]
    fn c_abi_layout_check_matches_rust_ffi_structs() {
        let c_src = include_str!("../../abi/check_libva_layout.c");

        let sizes: HashMap<&str, usize> = HashMap::from([
            ("VAConfigAttrib", size_of::<VAConfigAttrib>()),
            ("VAPictureH264", size_of::<VAPictureH264>()),
            (
                "VAEncSequenceParameterBufferH264",
                size_of::<VAEncSequenceParameterBufferH264>(),
            ),
            (
                "VAEncPictureParameterBufferH264",
                size_of::<VAEncPictureParameterBufferH264>(),
            ),
            (
                "VAEncSliceParameterBufferH264",
                size_of::<VAEncSliceParameterBufferH264>(),
            ),
            (
                "VAEncPackedHeaderParameterBuffer",
                size_of::<VAEncPackedHeaderParameterBuffer>(),
            ),
            (
                "VAEncMiscParameterRateControl",
                size_of::<VAEncMiscParameterRateControl>(),
            ),
            (
                "VAEncMiscParameterFrameRate",
                size_of::<VAEncMiscParameterFrameRate>(),
            ),
            ("VAEncMiscParameterHRD", size_of::<VAEncMiscParameterHRD>()),
            ("VACodedBufferSegment", size_of::<VACodedBufferSegment>()),
            (
                "VAPictureParameterBufferH264",
                size_of::<VAPictureParameterBufferH264>(),
            ),
            ("VAIQMatrixBufferH264", size_of::<VAIQMatrixBufferH264>()),
            (
                "VASliceParameterBufferH264",
                size_of::<VASliceParameterBufferH264>(),
            ),
            ("VAImageFormat", size_of::<VAImageFormat>()),
            ("VAImage", size_of::<VAImage>()),
            (
                "VADRMPRIMESurfaceDescriptor",
                size_of::<VADRMPRIMESurfaceDescriptor>(),
            ),
            ("VAGenericValue", size_of::<VAGenericValue>()),
            ("VASurfaceAttrib", size_of::<VASurfaceAttrib>()),
            ("VARectangle", size_of::<VARectangle>()),
            ("VAProcColorProperties", size_of::<VAProcColorProperties>()),
            (
                "VAProcPipelineParameterBuffer",
                size_of::<VAProcPipelineParameterBuffer>(),
            ),
            ("VAPictureHEVC", size_of::<VAPictureHEVC>()),
            (
                "VAEncSequenceParameterBufferHEVC",
                size_of::<VAEncSequenceParameterBufferHEVC>(),
            ),
            (
                "VAEncPictureParameterBufferHEVC",
                size_of::<VAEncPictureParameterBufferHEVC>(),
            ),
            (
                "VAEncSliceParameterBufferHEVC",
                size_of::<VAEncSliceParameterBufferHEVC>(),
            ),
            (
                "VAPictureParameterBufferHEVC",
                size_of::<VAPictureParameterBufferHEVC>(),
            ),
            ("VAIQMatrixBufferHEVC", size_of::<VAIQMatrixBufferHEVC>()),
            (
                "VASliceParameterBufferHEVC",
                size_of::<VASliceParameterBufferHEVC>(),
            ),
            (
                "VAWarpedMotionParamsAV1",
                size_of::<VAWarpedMotionParamsAV1>(),
            ),
            ("VAEncSegParamAV1", size_of::<VAEncSegParamAV1>()),
            (
                "VAEncSequenceParameterBufferAV1",
                size_of::<VAEncSequenceParameterBufferAV1>(),
            ),
            (
                "VAEncTileGroupBufferAV1",
                size_of::<VAEncTileGroupBufferAV1>(),
            ),
            (
                "VAEncPictureParameterBufferAV1",
                size_of::<VAEncPictureParameterBufferAV1>(),
            ),
            (
                "VASegmentationStructAV1",
                size_of::<VASegmentationStructAV1>(),
            ),
            ("VAFilmGrainStructAV1", size_of::<VAFilmGrainStructAV1>()),
            (
                "VADecPictureParameterBufferAV1",
                size_of::<VADecPictureParameterBufferAV1>(),
            ),
            (
                "VASliceParameterBufferAV1",
                size_of::<VASliceParameterBufferAV1>(),
            ),
        ]);

        let offsets: HashMap<(&str, &str), usize> = HashMap::from([
            (
                ("VAEncPictureParameterBufferH264", "coded_buf"),
                offset_of!(VAEncPictureParameterBufferH264, coded_buf),
            ),
            (
                ("VAEncPictureParameterBufferH264", "frame_num"),
                offset_of!(VAEncPictureParameterBufferH264, frame_num),
            ),
            (
                ("VAEncPictureParameterBufferH264", "pic_fields"),
                offset_of!(VAEncPictureParameterBufferH264, pic_fields),
            ),
            (
                ("VAEncPictureParameterBufferH264", "va_reserved"),
                offset_of!(VAEncPictureParameterBufferH264, va_reserved),
            ),
            (
                ("VAPictureParameterBufferH264", "seq_fields"),
                offset_of!(VAPictureParameterBufferH264, seq_fields),
            ),
            (
                ("VAPictureParameterBufferH264", "pic_fields"),
                offset_of!(VAPictureParameterBufferH264, pic_fields),
            ),
            (
                ("VAPictureParameterBufferH264", "frame_num"),
                offset_of!(VAPictureParameterBufferH264, frame_num),
            ),
            (
                ("VAPictureParameterBufferH264", "va_reserved"),
                offset_of!(VAPictureParameterBufferH264, va_reserved),
            ),
            (
                ("VADRMPRIMESurfaceDescriptor", "fourcc"),
                offset_of!(VADRMPRIMESurfaceDescriptor, fourcc),
            ),
            (
                ("VADRMPRIMESurfaceDescriptor", "width"),
                offset_of!(VADRMPRIMESurfaceDescriptor, width),
            ),
            (
                ("VADRMPRIMESurfaceDescriptor", "height"),
                offset_of!(VADRMPRIMESurfaceDescriptor, height),
            ),
            (
                ("VADRMPRIMESurfaceDescriptor", "num_objects"),
                offset_of!(VADRMPRIMESurfaceDescriptor, num_objects),
            ),
            (
                ("VADRMPRIMESurfaceDescriptor", "objects"),
                offset_of!(VADRMPRIMESurfaceDescriptor, objects),
            ),
            (
                ("VADRMPRIMESurfaceDescriptor", "num_layers"),
                offset_of!(VADRMPRIMESurfaceDescriptor, num_layers),
            ),
            (
                ("VADRMPRIMESurfaceDescriptor", "layers"),
                offset_of!(VADRMPRIMESurfaceDescriptor, layers),
            ),
            (
                ("VAProcPipelineParameterBuffer", "mirror_state"),
                offset_of!(VAProcPipelineParameterBuffer, mirror_state),
            ),
            (
                ("VAProcPipelineParameterBuffer", "input_color_properties"),
                offset_of!(VAProcPipelineParameterBuffer, input_color_properties),
            ),
            (
                ("VAProcPipelineParameterBuffer", "output_color_properties"),
                offset_of!(VAProcPipelineParameterBuffer, output_color_properties),
            ),
            (
                ("VAProcPipelineParameterBuffer", "output_hdr_metadata"),
                offset_of!(VAProcPipelineParameterBuffer, output_hdr_metadata),
            ),
            (
                ("VAProcPipelineParameterBuffer", "va_reserved"),
                offset_of!(VAProcPipelineParameterBuffer, va_reserved),
            ),
            (
                ("VAEncPictureParameterBufferHEVC", "coded_buf"),
                offset_of!(VAEncPictureParameterBufferHEVC, coded_buf),
            ),
            (
                ("VAEncPictureParameterBufferHEVC", "pic_fields"),
                offset_of!(VAEncPictureParameterBufferHEVC, pic_fields),
            ),
            (
                ("VAEncPictureParameterBufferHEVC", "scc_fields"),
                offset_of!(VAEncPictureParameterBufferHEVC, scc_fields),
            ),
            (
                ("VAEncPictureParameterBufferHEVC", "va_reserved"),
                offset_of!(VAEncPictureParameterBufferHEVC, va_reserved),
            ),
            (
                ("VAEncSliceParameterBufferHEVC", "ref_pic_list0"),
                offset_of!(VAEncSliceParameterBufferHEVC, ref_pic_list0),
            ),
            (
                ("VAEncSliceParameterBufferHEVC", "ref_pic_list1"),
                offset_of!(VAEncSliceParameterBufferHEVC, ref_pic_list1),
            ),
            (
                ("VAEncSliceParameterBufferHEVC", "slice_fields"),
                offset_of!(VAEncSliceParameterBufferHEVC, slice_fields),
            ),
            (
                ("VAEncSliceParameterBufferHEVC", "va_reserved"),
                offset_of!(VAEncSliceParameterBufferHEVC, va_reserved),
            ),
            (
                ("VAPictureParameterBufferHEVC", "pic_fields"),
                offset_of!(VAPictureParameterBufferHEVC, pic_fields),
            ),
            (
                ("VAPictureParameterBufferHEVC", "column_width_minus1"),
                offset_of!(VAPictureParameterBufferHEVC, column_width_minus1),
            ),
            (
                ("VAPictureParameterBufferHEVC", "slice_parsing_fields"),
                offset_of!(VAPictureParameterBufferHEVC, slice_parsing_fields),
            ),
            (
                ("VAPictureParameterBufferHEVC", "st_rps_bits"),
                offset_of!(VAPictureParameterBufferHEVC, st_rps_bits),
            ),
            (
                ("VAPictureParameterBufferHEVC", "va_reserved"),
                offset_of!(VAPictureParameterBufferHEVC, va_reserved),
            ),
            (
                ("VAIQMatrixBufferHEVC", "ScalingList4x4"),
                offset_of!(VAIQMatrixBufferHEVC, scaling_list_4x4),
            ),
            (
                ("VAIQMatrixBufferHEVC", "ScalingList8x8"),
                offset_of!(VAIQMatrixBufferHEVC, scaling_list_8x8),
            ),
            (
                ("VAIQMatrixBufferHEVC", "ScalingList16x16"),
                offset_of!(VAIQMatrixBufferHEVC, scaling_list_16x16),
            ),
            (
                ("VAIQMatrixBufferHEVC", "ScalingList32x32"),
                offset_of!(VAIQMatrixBufferHEVC, scaling_list_32x32),
            ),
            (
                ("VAIQMatrixBufferHEVC", "ScalingListDC16x16"),
                offset_of!(VAIQMatrixBufferHEVC, scaling_list_dc_16x16),
            ),
            (
                ("VAIQMatrixBufferHEVC", "ScalingListDC32x32"),
                offset_of!(VAIQMatrixBufferHEVC, scaling_list_dc_32x32),
            ),
            (
                ("VAIQMatrixBufferHEVC", "va_reserved"),
                offset_of!(VAIQMatrixBufferHEVC, va_reserved),
            ),
            (
                ("VASliceParameterBufferHEVC", "RefPicList"),
                offset_of!(VASliceParameterBufferHEVC, ref_pic_list),
            ),
            (
                ("VASliceParameterBufferHEVC", "LongSliceFlags"),
                offset_of!(VASliceParameterBufferHEVC, long_slice_flags),
            ),
            (
                (
                    "VASliceParameterBufferHEVC",
                    "five_minus_max_num_merge_cand",
                ),
                offset_of!(VASliceParameterBufferHEVC, five_minus_max_num_merge_cand),
            ),
            (
                ("VASliceParameterBufferHEVC", "num_entry_point_offsets"),
                offset_of!(VASliceParameterBufferHEVC, num_entry_point_offsets),
            ),
            (
                ("VASliceParameterBufferHEVC", "entry_offset_to_subset_array"),
                offset_of!(VASliceParameterBufferHEVC, entry_offset_to_subset_array),
            ),
            (
                (
                    "VASliceParameterBufferHEVC",
                    "slice_data_num_emu_prevn_bytes",
                ),
                offset_of!(VASliceParameterBufferHEVC, slice_data_num_emu_prevn_bytes),
            ),
            (
                ("VASliceParameterBufferHEVC", "va_reserved"),
                offset_of!(VASliceParameterBufferHEVC, va_reserved),
            ),
            (
                ("VAWarpedMotionParamsAV1", "wmtype"),
                offset_of!(VAWarpedMotionParamsAV1, wmtype),
            ),
            (
                ("VAWarpedMotionParamsAV1", "wmmat"),
                offset_of!(VAWarpedMotionParamsAV1, wmmat),
            ),
            (
                ("VAWarpedMotionParamsAV1", "invalid"),
                offset_of!(VAWarpedMotionParamsAV1, invalid),
            ),
            (
                ("VAWarpedMotionParamsAV1", "va_reserved"),
                offset_of!(VAWarpedMotionParamsAV1, va_reserved),
            ),
            (
                ("VAEncSegParamAV1", "seg_flags"),
                offset_of!(VAEncSegParamAV1, seg_flags),
            ),
            (
                ("VAEncSegParamAV1", "segment_number"),
                offset_of!(VAEncSegParamAV1, segment_number),
            ),
            (
                ("VAEncSegParamAV1", "feature_data"),
                offset_of!(VAEncSegParamAV1, feature_data),
            ),
            (
                ("VAEncSegParamAV1", "feature_mask"),
                offset_of!(VAEncSegParamAV1, feature_mask),
            ),
            (
                ("VAEncSegParamAV1", "va_reserved"),
                offset_of!(VAEncSegParamAV1, va_reserved),
            ),
            (
                ("VAEncPictureParameterBufferAV1", "ref_frame_ctrl_l0"),
                offset_of!(VAEncPictureParameterBufferAV1, ref_frame_ctrl_l0),
            ),
            (
                ("VAEncPictureParameterBufferAV1", "picture_flags"),
                offset_of!(VAEncPictureParameterBufferAV1, picture_flags),
            ),
            (
                ("VAEncPictureParameterBufferAV1", "seg_id_block_size"),
                offset_of!(VAEncPictureParameterBufferAV1, seg_id_block_size),
            ),
            (
                ("VAEncPictureParameterBufferAV1", "num_tile_groups_minus1"),
                offset_of!(VAEncPictureParameterBufferAV1, num_tile_groups_minus1),
            ),
            (
                ("VAEncPictureParameterBufferAV1", "temporal_id"),
                offset_of!(VAEncPictureParameterBufferAV1, temporal_id),
            ),
            (
                ("VAEncPictureParameterBufferAV1", "ref_deltas"),
                offset_of!(VAEncPictureParameterBufferAV1, ref_deltas),
            ),
            (
                ("VAEncPictureParameterBufferAV1", "mode_deltas"),
                offset_of!(VAEncPictureParameterBufferAV1, mode_deltas),
            ),
            (
                ("VAEncPictureParameterBufferAV1", "base_qindex"),
                offset_of!(VAEncPictureParameterBufferAV1, base_qindex),
            ),
            (
                ("VAEncPictureParameterBufferAV1", "qmatrix_flags"),
                offset_of!(VAEncPictureParameterBufferAV1, qmatrix_flags),
            ),
            (
                ("VAEncPictureParameterBufferAV1", "mode_control_flags"),
                offset_of!(VAEncPictureParameterBufferAV1, mode_control_flags),
            ),
            (
                ("VAEncPictureParameterBufferAV1", "segments"),
                offset_of!(VAEncPictureParameterBufferAV1, segments),
            ),
            (
                ("VAEncPictureParameterBufferAV1", "tile_cols"),
                offset_of!(VAEncPictureParameterBufferAV1, tile_cols),
            ),
            (
                ("VAEncPictureParameterBufferAV1", "tile_rows"),
                offset_of!(VAEncPictureParameterBufferAV1, tile_rows),
            ),
            (
                ("VAEncPictureParameterBufferAV1", "width_in_sbs_minus_1"),
                offset_of!(VAEncPictureParameterBufferAV1, width_in_sbs_minus_1),
            ),
            (
                ("VAEncPictureParameterBufferAV1", "height_in_sbs_minus_1"),
                offset_of!(VAEncPictureParameterBufferAV1, height_in_sbs_minus_1),
            ),
            (
                ("VAEncPictureParameterBufferAV1", "context_update_tile_id"),
                offset_of!(VAEncPictureParameterBufferAV1, context_update_tile_id),
            ),
            (
                ("VAEncPictureParameterBufferAV1", "cdef_damping_minus_3"),
                offset_of!(VAEncPictureParameterBufferAV1, cdef_damping_minus_3),
            ),
            (
                ("VAEncPictureParameterBufferAV1", "loop_restoration_flags"),
                offset_of!(VAEncPictureParameterBufferAV1, loop_restoration_flags),
            ),
            (
                ("VAEncPictureParameterBufferAV1", "wm"),
                offset_of!(VAEncPictureParameterBufferAV1, wm),
            ),
            (
                ("VAEncPictureParameterBufferAV1", "bit_offset_qindex"),
                offset_of!(VAEncPictureParameterBufferAV1, bit_offset_qindex),
            ),
            (
                ("VAEncPictureParameterBufferAV1", "bit_offset_cdef_params"),
                offset_of!(VAEncPictureParameterBufferAV1, bit_offset_cdef_params),
            ),
            (
                (
                    "VAEncPictureParameterBufferAV1",
                    "byte_offset_frame_hdr_obu_size",
                ),
                offset_of!(
                    VAEncPictureParameterBufferAV1,
                    byte_offset_frame_hdr_obu_size
                ),
            ),
            (
                (
                    "VAEncPictureParameterBufferAV1",
                    "size_in_bits_frame_hdr_obu",
                ),
                offset_of!(VAEncPictureParameterBufferAV1, size_in_bits_frame_hdr_obu),
            ),
            (
                ("VAEncPictureParameterBufferAV1", "tile_group_obu_hdr_info"),
                offset_of!(VAEncPictureParameterBufferAV1, tile_group_obu_hdr_info),
            ),
            (
                ("VAEncPictureParameterBufferAV1", "number_skip_frames"),
                offset_of!(VAEncPictureParameterBufferAV1, number_skip_frames),
            ),
            (
                ("VAEncPictureParameterBufferAV1", "skip_frames_reduced_size"),
                offset_of!(VAEncPictureParameterBufferAV1, skip_frames_reduced_size),
            ),
            (
                ("VAEncPictureParameterBufferAV1", "va_reserved"),
                offset_of!(VAEncPictureParameterBufferAV1, va_reserved),
            ),
            (
                ("VAFilmGrainStructAV1", "cr_offset"),
                offset_of!(VAFilmGrainStructAV1, cr_offset),
            ),
            (
                ("VAFilmGrainStructAV1", "va_reserved"),
                offset_of!(VAFilmGrainStructAV1, va_reserved),
            ),
            (
                ("VADecPictureParameterBufferAV1", "anchor_frames_list"),
                offset_of!(VADecPictureParameterBufferAV1, anchor_frames_list),
            ),
            (
                ("VADecPictureParameterBufferAV1", "seg_info"),
                offset_of!(VADecPictureParameterBufferAV1, seg_info),
            ),
            (
                ("VADecPictureParameterBufferAV1", "film_grain_info"),
                offset_of!(VADecPictureParameterBufferAV1, film_grain_info),
            ),
            (
                ("VADecPictureParameterBufferAV1", "tile_cols"),
                offset_of!(VADecPictureParameterBufferAV1, tile_cols),
            ),
            (
                ("VADecPictureParameterBufferAV1", "width_in_sbs_minus_1"),
                offset_of!(VADecPictureParameterBufferAV1, width_in_sbs_minus_1),
            ),
            (
                ("VADecPictureParameterBufferAV1", "pic_info_fields"),
                offset_of!(VADecPictureParameterBufferAV1, pic_info_fields),
            ),
            (
                ("VADecPictureParameterBufferAV1", "ref_deltas"),
                offset_of!(VADecPictureParameterBufferAV1, ref_deltas),
            ),
            (
                ("VADecPictureParameterBufferAV1", "base_qindex"),
                offset_of!(VADecPictureParameterBufferAV1, base_qindex),
            ),
            (
                ("VADecPictureParameterBufferAV1", "qmatrix_fields"),
                offset_of!(VADecPictureParameterBufferAV1, qmatrix_fields),
            ),
            (
                ("VADecPictureParameterBufferAV1", "mode_control_fields"),
                offset_of!(VADecPictureParameterBufferAV1, mode_control_fields),
            ),
            (
                ("VADecPictureParameterBufferAV1", "cdef_damping_minus_3"),
                offset_of!(VADecPictureParameterBufferAV1, cdef_damping_minus_3),
            ),
            (
                ("VADecPictureParameterBufferAV1", "loop_restoration_fields"),
                offset_of!(VADecPictureParameterBufferAV1, loop_restoration_fields),
            ),
            (
                ("VADecPictureParameterBufferAV1", "wm"),
                offset_of!(VADecPictureParameterBufferAV1, wm),
            ),
            (
                ("VADecPictureParameterBufferAV1", "va_reserved"),
                offset_of!(VADecPictureParameterBufferAV1, va_reserved),
            ),
        ]);

        let mut checked_sizes = 0usize;
        let mut checked_offsets = 0usize;
        for line in c_src.lines() {
            let line = line.trim();
            if let Some(rest) = line.strip_prefix("_Static_assert(sizeof(") {
                let (ty, rhs) = rest
                    .split_once(") == ")
                    .expect("sizeof static_assert format");
                if ty == "void *" {
                    continue;
                }
                let expected: usize = rhs
                    .split_once(',')
                    .expect("sizeof trailing message")
                    .0
                    .trim()
                    .parse()
                    .expect("sizeof integer");
                let actual = *sizes
                    .get(ty)
                    .unwrap_or_else(|| panic!("unmapped C sizeof struct: {ty}"));
                assert_eq!(actual, expected, "sizeof({ty}) drift between ffi.rs and C");
                checked_sizes += 1;
            } else if let Some(rest) = line.strip_prefix("_Static_assert(offsetof(") {
                let (args, rhs) = rest
                    .split_once(") == ")
                    .expect("offsetof static_assert format");
                let (ty, field) = args.split_once(", ").expect("offsetof args");
                let expected: usize = rhs
                    .split_once(',')
                    .expect("offsetof trailing message")
                    .0
                    .trim()
                    .parse()
                    .expect("offsetof integer");
                let actual = *offsets
                    .get(&(ty, field))
                    .unwrap_or_else(|| panic!("unmapped C offsetof: {ty}.{field}"));
                assert_eq!(
                    actual, expected,
                    "offsetof({ty}, {field}) drift between ffi.rs and C"
                );
                checked_offsets += 1;
            }
        }
        assert_eq!(checked_sizes, sizes.len());
        assert_eq!(checked_offsets, offsets.len());
    }
}
