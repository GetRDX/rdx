//! Linux NVIDIA NVENC hardware encoder loaded at run time (`libcuda.so.1` +
//! `libnvidia-encode.so.1`) with zero build-time NVIDIA SDK or extra crate dependencies.
//!
//! All ABI definitions target NVIDIA Video Codec SDK 12.0+ (supported by R522+ through R616+
//! drivers) on 64-bit Linux LP64. The ABI structures, bitfield helpers, and BT.709 BGRA-to-NV12
//! converter are pure Rust so layout and conversion tests run on every platform; only the
//! `dlopen`/`dlsym` runtime loader and CUDA/NVENC calls are gated to `target_os = "linux"`.

use super::Rate;
use rdx_direct_media::VideoCodec;
use std::ffi::c_void;

// ---------------------------------------------------------------------------
// NVIDIA Video Codec SDK 12.0+ ABI definitions (LP64)
// ---------------------------------------------------------------------------

pub(crate) const NVENCAPI_MAJOR_VERSION: u32 = 12;
pub(crate) const NVENCAPI_MINOR_VERSION: u32 = 0;
pub(crate) const NVENCAPI_VERSION: u32 = NVENCAPI_MAJOR_VERSION | (NVENCAPI_MINOR_VERSION << 24);
pub(crate) const NV_ENC_STRUCT_VERSION_EXT_BIT: u32 = 1 << 31;

/// Matches `NVENCAPI_STRUCT_VERSION(ver)` from `nvEncodeAPI.h`.
pub(crate) const fn nvencapi_struct_version(ver: u32) -> u32 {
    NVENCAPI_VERSION | (ver << 16) | (0x7 << 28)
}

pub(crate) const NV_ENCODE_API_FUNCTION_LIST_VER: u32 = nvencapi_struct_version(2);
pub(crate) const NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER: u32 = nvencapi_struct_version(1);
pub(crate) const NV_ENC_CAPS_PARAM_VER: u32 = nvencapi_struct_version(1);
pub(crate) const NV_ENC_PRESET_CONFIG_VER: u32 =
    nvencapi_struct_version(4) | NV_ENC_STRUCT_VERSION_EXT_BIT;
pub(crate) const NV_ENC_CONFIG_VER: u32 =
    nvencapi_struct_version(8) | NV_ENC_STRUCT_VERSION_EXT_BIT;
pub(crate) const NV_ENC_RC_PARAMS_VER: u32 = nvencapi_struct_version(1);
pub(crate) const NV_ENC_INITIALIZE_PARAMS_VER: u32 =
    nvencapi_struct_version(5) | NV_ENC_STRUCT_VERSION_EXT_BIT;
pub(crate) const NV_ENC_RECONFIGURE_PARAMS_VER: u32 =
    nvencapi_struct_version(1) | NV_ENC_STRUCT_VERSION_EXT_BIT;
pub(crate) const NV_ENC_CREATE_BITSTREAM_BUFFER_VER: u32 = nvencapi_struct_version(1);
pub(crate) const NV_ENC_REGISTER_RESOURCE_VER: u32 = nvencapi_struct_version(4);
pub(crate) const NV_ENC_MAP_INPUT_RESOURCE_VER: u32 = nvencapi_struct_version(4);
pub(crate) const NV_ENC_PIC_PARAMS_VER: u32 =
    nvencapi_struct_version(4) | NV_ENC_STRUCT_VERSION_EXT_BIT;
pub(crate) const NV_ENC_LOCK_BITSTREAM_VER: u32 =
    nvencapi_struct_version(1) | NV_ENC_STRUCT_VERSION_EXT_BIT;
pub(crate) const NV_ENC_SEQUENCE_PARAM_PAYLOAD_VER: u32 = nvencapi_struct_version(1);

pub(crate) const NVENC_INFINITE_GOPLENGTH: u32 = 0xFFFF_FFFF;

pub(crate) type NvEncStatus = u32;
pub(crate) const NV_ENC_SUCCESS: NvEncStatus = 0;
pub(crate) const NV_ENC_ERR_UNSUPPORTED_PARAM: NvEncStatus = 12;

pub(crate) const NV_ENC_DEVICE_TYPE_CUDA: u32 = 0x1;
pub(crate) const NV_ENC_INPUT_RESOURCE_TYPE_CUDADEVICEPTR: u32 = 0x1;
pub(crate) const NV_ENC_INPUT_IMAGE: u32 = 0x0;

pub(crate) const NV_ENC_BUFFER_FORMAT_NV12: u32 = 0x0000_0001;
pub(crate) const NV_ENC_BUFFER_FORMAT_ARGB: u32 = 0x0100_0000;

pub(crate) const NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY: u32 = 3;
pub(crate) const NV_ENC_PARAMS_RC_CBR: u32 = 0x2;
pub(crate) const NV_ENC_PIC_STRUCT_FRAME: u32 = 0x01;

// `NV_ENC_PIC_TYPE_I` (0x2) is a non-IDR intra picture and is intentionally not treated as a keyframe.
pub(crate) const NV_ENC_PIC_TYPE_IDR: u32 = 0x3;

pub(crate) const NV_ENC_PIC_FLAG_FORCEINTRA: u32 = 0x1;
pub(crate) const NV_ENC_PIC_FLAG_FORCEIDR: u32 = 0x2;
pub(crate) const NV_ENC_PIC_FLAG_OUTPUT_SPSPPS: u32 = 0x4;

// `NV_ENC_CAPS` enum indices from `nvEncodeAPI.h`.
pub(crate) const NV_ENC_CAPS_WIDTH_MAX: u32 = 16;
pub(crate) const NV_ENC_CAPS_HEIGHT_MAX: u32 = 17;
pub(crate) const NV_ENC_CAPS_SUPPORT_DYN_RES_CHANGE: u32 = 21;
pub(crate) const NV_ENC_CAPS_SUPPORT_INTRA_REFRESH: u32 = 25;
pub(crate) const NV_ENC_CAPS_SUPPORT_REF_PIC_INVALIDATION: u32 = 28;
pub(crate) const NV_ENC_CAPS_SUPPORT_YUV444_ENCODE: u32 = 33;
pub(crate) const NV_ENC_CAPS_NUM_MAX_LTR_FRAMES: u32 = 40;

// `NV_ENC_RECONFIGURE_PARAMS` bitfield positions.
#[cfg(target_os = "linux")]
const RECONF_FLAG_RESET_ENCODER: u32 = 1 << 0;
#[cfg(target_os = "linux")]
const RECONF_FLAG_FORCE_IDR: u32 = 1 << 1;

// `NV_ENC_RC_PARAMS` bitfield positions.
const RC_FLAG_ENABLE_MAX_QP: u32 = 1 << 1;
const RC_FLAG_ENABLE_AQ: u32 = 1 << 3;
const RC_FLAG_ENABLE_LOOKAHEAD: u32 = 1 << 5;
const RC_FLAG_ENABLE_TEMPORAL_AQ: u32 = 1 << 8;
const RC_FLAG_ZERO_REORDER_DELAY: u32 = 1 << 9;
const RC_AQ_STRENGTH_SHIFT: u32 = 12;
const RC_AQ_STRENGTH_MASK: u32 = 0xF << RC_AQ_STRENGTH_SHIFT;

// `NV_ENC_CONFIG_H264` bitfield positions.
const H264_FLAG_OUTPUT_AUD: u32 = 1 << 6;
const H264_FLAG_DISABLE_SPSPPS: u32 = 1 << 7;
const H264_FLAG_OUTPUT_RECOVERY_POINT_SEI: u32 = 1 << 9;
const H264_FLAG_ENABLE_INTRA_REFRESH: u32 = 1 << 10;
const H264_FLAG_REPEAT_SPSPPS: u32 = 1 << 12;
const H264_FLAG_ENABLE_LTR: u32 = 1 << 14;
const H264_FLAG_SINGLE_SLICE_INTRA_REFRESH: u32 = 1 << 20;

// `NV_ENC_CONFIG_HEVC` bitfield positions.
const HEVC_FLAG_OUTPUT_AUD: u32 = 1 << 4;
const HEVC_FLAG_ENABLE_LTR: u32 = 1 << 5;
const HEVC_FLAG_DISABLE_SPSPPS: u32 = 1 << 6;
const HEVC_FLAG_REPEAT_SPSPPS: u32 = 1 << 7;
const HEVC_FLAG_ENABLE_INTRA_REFRESH: u32 = 1 << 8;
const HEVC_CHROMA_FORMAT_SHIFT: u32 = 9;
const HEVC_CHROMA_FORMAT_MASK: u32 = 0x3 << HEVC_CHROMA_FORMAT_SHIFT;
const HEVC_BIT_DEPTH_SHIFT: u32 = 11;
const HEVC_BIT_DEPTH_MASK: u32 = 0x7 << HEVC_BIT_DEPTH_SHIFT;
const HEVC_FLAG_SINGLE_SLICE_INTRA_REFRESH: u32 = 1 << 17;
const HEVC_FLAG_OUTPUT_RECOVERY_POINT_SEI: u32 = 1 << 18;

// `NV_ENC_CONFIG_AV1` bitfield positions.
const AV1_FLAG_OUTPUT_ANNEX_B: u32 = 1 << 0;
const AV1_FLAG_DISABLE_SEQ_HDR: u32 = 1 << 4;
const AV1_FLAG_REPEAT_SEQ_HDR: u32 = 1 << 5;
const AV1_FLAG_ENABLE_INTRA_REFRESH: u32 = 1 << 6;
const AV1_CHROMA_FORMAT_SHIFT: u32 = 7;
const AV1_CHROMA_FORMAT_MASK: u32 = 0x3 << AV1_CHROMA_FORMAT_SHIFT;
const AV1_FLAG_ENABLE_BITSTREAM_PADDING: u32 = 1 << 9;
const AV1_INPUT_BIT_DEPTH_SHIFT: u32 = 12;
const AV1_INPUT_BIT_DEPTH_MASK: u32 = 0x7 << AV1_INPUT_BIT_DEPTH_SHIFT;
const AV1_PIXEL_BIT_DEPTH_SHIFT: u32 = 15;
const AV1_PIXEL_BIT_DEPTH_MASK: u32 = 0x7 << AV1_PIXEL_BIT_DEPTH_SHIFT;

/// `GUID` as defined in `nvEncodeAPI.h` on Linux (`uint32_t Data1` — 16 bytes, align 4).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Guid {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

pub(crate) const NV_ENC_CODEC_H264_GUID: Guid = Guid {
    data1: 0x6bc8_2762,
    data2: 0x4e63,
    data3: 0x4ca4,
    data4: [0xaa, 0x85, 0x1e, 0x50, 0xf3, 0x21, 0xf6, 0xbf],
};
pub(crate) const NV_ENC_CODEC_HEVC_GUID: Guid = Guid {
    data1: 0x790c_dc88,
    data2: 0x4522,
    data3: 0x4d7b,
    data4: [0x94, 0x25, 0xbd, 0xa9, 0x97, 0x5f, 0x76, 0x03],
};
pub(crate) const NV_ENC_CODEC_AV1_GUID: Guid = Guid {
    data1: 0x0a35_2289,
    data2: 0x0aa7,
    data3: 0x4759,
    data4: [0x86, 0x2d, 0x5d, 0x15, 0xcd, 0x16, 0xd2, 0x54],
};

pub(crate) const NV_ENC_H264_PROFILE_HIGH_GUID: Guid = Guid {
    data1: 0xe7cb_c309,
    data2: 0x4f7a,
    data3: 0x4b89,
    data4: [0xaf, 0x2a, 0xd5, 0x37, 0xc9, 0x2b, 0xe3, 0x10],
};
pub(crate) const NV_ENC_HEVC_PROFILE_MAIN_GUID: Guid = Guid {
    data1: 0xb514_c39a,
    data2: 0xb55b,
    data3: 0x40fa,
    data4: [0x87, 0x8f, 0xf1, 0x25, 0x3b, 0x4d, 0xfd, 0xec],
};
pub(crate) const NV_ENC_HEVC_PROFILE_FREXT_GUID: Guid = Guid {
    data1: 0x51ec_32b5,
    data2: 0x1b4c,
    data3: 0x453c,
    data4: [0x9c, 0xbd, 0xb6, 0x16, 0xbd, 0x62, 0x13, 0x41],
};
pub(crate) const NV_ENC_AV1_PROFILE_MAIN_GUID: Guid = Guid {
    data1: 0x5f2a_39f5,
    data2: 0xf14e,
    data3: 0x4f95,
    data4: [0x9a, 0x9e, 0xb7, 0x6d, 0x56, 0x8f, 0xcf, 0x97],
};
pub(crate) const NV_ENC_PRESET_P1_GUID: Guid = Guid {
    data1: 0xfc0a_8d3e,
    data2: 0x45f8,
    data3: 0x4cf8,
    data4: [0x80, 0xc7, 0x29, 0x88, 0x71, 0x59, 0x0e, 0xbf],
};
pub(crate) const NV_ENC_PRESET_P3_GUID: Guid = Guid {
    data1: 0x3685_0110,
    data2: 0x3a07,
    data3: 0x441f,
    data4: [0x94, 0xd5, 0x36, 0x70, 0x63, 0x1f, 0x91, 0xf6],
};
pub(crate) const NV_ENC_PRESET_P4_GUID: Guid = Guid {
    data1: 0x90a7_b826,
    data2: 0xdf06,
    data3: 0x4862,
    data4: [0xb9, 0xd2, 0xcd, 0x6d, 0x73, 0xa0, 0x86, 0x81],
};

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct NvEncQp {
    pub qp_inter_p: u32,
    pub qp_inter_b: u32,
    pub qp_intra: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct NvEncRcParams {
    pub version: u32,
    pub rate_control_mode: u32,
    pub const_qp: NvEncQp,
    pub average_bit_rate: u32,
    pub max_bit_rate: u32,
    pub vbv_buffer_size: u32,
    pub vbv_initial_delay: u32,
    pub flags: u32,
    pub min_qp: NvEncQp,
    pub max_qp: NvEncQp,
    pub initial_rc_qp: NvEncQp,
    pub temporal_layer_idx_mask: u32,
    pub temporal_layer_qp: [u8; 8],
    pub target_quality: u8,
    pub target_quality_lsb: u8,
    pub lookahead_depth: u16,
    pub low_delay_key_frame_scale: u32,
    pub qp_offsets_word1: u32,
    pub qp_offsets_word2: u32,
    pub reserved: [u32; 6],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct NvEncConfigVuiParameters {
    pub overscan_info_present_flag: u32,
    pub overscan_info: u32,
    pub video_signal_type_present_flag: u32,
    pub video_format: u32,
    pub video_full_range_flag: u32,
    pub colour_description_present_flag: u32,
    pub colour_primaries: u32,
    pub transfer_characteristics: u32,
    pub colour_matrix: u32,
    pub chroma_sample_location_flag: u32,
    pub chroma_sample_location_top: u32,
    pub chroma_sample_location_bot: u32,
    pub bitstream_restriction_flag: u32,
    pub timing_info_present_flag: u32,
    pub num_unit_in_ticks: u32,
    pub time_scale: u32,
    pub fixed_frame_rate_flag: u32,
    pub reserved: [u32; 11],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct NvEncConfigH264 {
    pub flags: u32,
    pub level: u32,
    pub idr_period: u32,
    pub separate_colour_plane_flag: u32,
    pub disable_deblocking_filter_idc: u32,
    pub num_temporal_layers: u32,
    pub sps_id: u32,
    pub pps_id: u32,
    pub adaptive_transform_mode: u32,
    pub fmo_mode: u32,
    pub bdirect_mode: u32,
    pub entropy_coding_mode: u32,
    pub stereo_mode: u32,
    pub intra_refresh_period: u32,
    pub intra_refresh_cnt: u32,
    pub max_num_ref_frames: u32,
    pub slice_mode: u32,
    pub slice_mode_data: u32,
    pub h264_vui_parameters: NvEncConfigVuiParameters,
    pub ltr_num_frames: u32,
    pub ltr_trust_mode: u32,
    pub chroma_format_idc: u32,
    pub max_temporal_layers: u32,
    pub use_b_frames_as_ref: u32,
    pub num_ref_l0: u32,
    pub num_ref_l1: u32,
    pub reserved1: [u32; 267],
    pub reserved2: [*mut c_void; 64],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct NvEncConfigHevc {
    pub level: u32,
    pub tier: u32,
    pub min_cu_size: u32,
    pub max_cu_size: u32,
    pub flags: u32,
    pub idr_period: u32,
    pub intra_refresh_period: u32,
    pub intra_refresh_cnt: u32,
    pub max_num_ref_frames_in_dpb: u32,
    pub ltr_num_frames: u32,
    pub vps_id: u32,
    pub sps_id: u32,
    pub pps_id: u32,
    pub slice_mode: u32,
    pub slice_mode_data: u32,
    pub max_temporal_layers_minus1: u32,
    pub hevc_vui_parameters: NvEncConfigVuiParameters,
    pub ltr_trust_mode: u32,
    pub use_b_frames_as_ref: u32,
    pub num_ref_l0: u32,
    pub num_ref_l1: u32,
    pub reserved1: [u32; 214],
    pub reserved2: [*mut c_void; 64],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct NvEncConfigAv1 {
    pub level: u32,
    pub tier: u32,
    pub min_part_size: u32,
    pub max_part_size: u32,
    pub flags: u32,
    pub idr_period: u32,
    pub intra_refresh_period: u32,
    pub intra_refresh_cnt: u32,
    pub max_num_ref_frames_in_dpb: u32,
    pub num_tile_columns: u32,
    pub num_tile_rows: u32,
    pub reserved2: u32,
    pub tile_widths: *mut u32,
    pub tile_heights: *mut u32,
    pub max_temporal_layers_minus1: u32,
    pub color_primaries: u32,
    pub transfer_characteristics: u32,
    pub matrix_coefficients: u32,
    pub color_range: u32,
    pub chroma_sample_position: u32,
    pub use_b_frames_as_ref: u32,
    pub film_grain_params: *mut c_void,
    pub num_fwd_refs: u32,
    pub num_bwd_refs: u32,
    pub reserved1: [u32; 235],
    pub reserved3: [*mut c_void; 62],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) union NvEncCodecConfig {
    pub h264_config: NvEncConfigH264,
    pub hevc_config: NvEncConfigHevc,
    pub av1_config: NvEncConfigAv1,
    pub reserved: [u32; 320],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct NvEncConfig {
    pub version: u32,
    pub profile_guid: Guid,
    pub gop_length: u32,
    pub frame_interval_p: i32,
    pub mono_chrome_encoding: u32,
    pub frame_field_mode: u32,
    pub mv_precision: u32,
    pub rc_params: NvEncRcParams,
    pub encode_codec_config: NvEncCodecConfig,
    pub reserved: [u32; 278],
    pub reserved2: [*mut c_void; 64],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct NvEncExternalMeHintCountsPerBlockType {
    pub packed_cands: u32,
    pub reserved1: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct NvEncInitializeParams {
    pub version: u32,
    pub encode_guid: Guid,
    pub preset_guid: Guid,
    pub encode_width: u32,
    pub encode_height: u32,
    pub dar_width: u32,
    pub dar_height: u32,
    pub frame_rate_num: u32,
    pub frame_rate_den: u32,
    pub enable_encode_async: u32,
    pub enable_ptd: u32,
    pub flags: u32,
    pub priv_data_size: u32,
    pub priv_data: *mut c_void,
    pub encode_config: *mut NvEncConfig,
    pub max_encode_width: u32,
    pub max_encode_height: u32,
    pub max_me_hint_counts_per_block: [NvEncExternalMeHintCountsPerBlockType; 2],
    pub tuning_info: u32,
    pub buffer_format: u32,
    pub num_state_buffers: u32,
    pub output_stats_level: u32,
    pub reserved: [u32; 285],
    pub reserved2: [*mut c_void; 64],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct NvEncReconfigureParams {
    pub version: u32,
    pub re_init_encode_params: NvEncInitializeParams,
    pub flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct NvEncOpenEncodeSessionExParams {
    pub version: u32,
    pub device_type: u32,
    pub device: *mut c_void,
    pub reserved: *mut c_void,
    pub api_version: u32,
    pub reserved1: [u32; 253],
    pub reserved2: [*mut c_void; 64],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct NvEncCapsParam {
    pub version: u32,
    pub caps_to_query: u32,
    pub reserved: [u32; 62],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct NvEncPresetConfig {
    pub version: u32,
    pub preset_cfg: NvEncConfig,
    pub reserved1: [u32; 255],
    pub reserved2: [*mut c_void; 64],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct NvEncCreateBitstreamBuffer {
    pub version: u32,
    pub size: u32,
    pub memory_heap: u32,
    pub reserved: u32,
    pub bitstream_buffer: *mut c_void,
    pub bitstream_buffer_ptr: *mut c_void,
    pub reserved1: [u32; 58],
    pub reserved2: [*mut c_void; 64],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct NvEncRegisterResource {
    pub version: u32,
    pub resource_type: u32,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub sub_resource_index: u32,
    pub resource_to_register: *mut c_void,
    pub registered_resource: *mut c_void,
    pub buffer_format: u32,
    pub buffer_usage: u32,
    pub p_input_fence_point: *mut c_void,
    pub chroma_offset: [u32; 2],
    pub chroma_offset_in: [u32; 2],
    pub reserved1: [u32; 244],
    pub reserved2: [*mut c_void; 61],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct NvEncMapInputResource {
    pub version: u32,
    pub sub_resource_index: u32,
    pub input_resource: *mut c_void,
    pub registered_resource: *mut c_void,
    pub mapped_resource: *mut c_void,
    pub mapped_buffer_fmt: u32,
    pub reserved1: [u32; 251],
    pub reserved2: [*mut c_void; 63],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct NvEncCodecPicParamsPad {
    pub words: [u32; 256],
    pub ptrs: [*mut c_void; 64],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct NvEncPicParams {
    pub version: u32,
    pub input_width: u32,
    pub input_height: u32,
    pub input_pitch: u32,
    pub encode_pic_flags: u32,
    pub frame_idx: u32,
    pub input_time_stamp: u64,
    pub input_duration: u64,
    pub input_buffer: *mut c_void,
    pub output_bitstream: *mut c_void,
    pub completion_event: *mut c_void,
    pub buffer_fmt: u32,
    pub picture_struct: u32,
    pub picture_type: u32,
    pub codec_pic_params: NvEncCodecPicParamsPad,
    pub me_hint_counts_per_block: [NvEncExternalMeHintCountsPerBlockType; 2],
    pub me_external_hints: *mut c_void,
    pub reserved1: [u32; 6],
    pub reserved2: [*mut c_void; 2],
    pub qp_delta_map: *mut i8,
    pub qp_delta_map_size: u32,
    pub reserved_bit_fields: u32,
    pub me_hint_ref_pic_dist: [u16; 2],
    pub alpha_buffer: *mut c_void,
    pub me_external_sb_hints: *mut c_void,
    pub me_sb_hints_count: u32,
    pub state_buffer_idx: u32,
    pub output_recon_buffer: *mut c_void,
    pub reserved3: [u32; 284],
    pub reserved4: [*mut c_void; 57],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct NvEncLockBitstream {
    pub version: u32,
    pub flags: u32,
    pub output_bitstream: *mut c_void,
    pub slice_offsets: *mut u32,
    pub frame_idx: u32,
    pub hw_encode_status: u32,
    pub num_slices: u32,
    pub bitstream_size_in_bytes: u32,
    pub output_time_stamp: u64,
    pub output_duration: u64,
    pub bitstream_buffer_ptr: *mut c_void,
    pub picture_type: u32,
    pub picture_struct: u32,
    pub frame_avg_qp: u32,
    pub frame_satd: u32,
    pub ltr_frame_idx: u32,
    pub ltr_frame_bitmap: u32,
    pub temporal_id: u32,
    pub intra_mb_count: u32,
    pub inter_mb_count: u32,
    pub mv_sad: u32,
    pub reserved: [u32; 228],
    pub reserved2: [*mut c_void; 64],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct NvEncSequenceParamPayload {
    pub version: u32,
    pub in_buffer_size: u32,
    pub sps_id: u32,
    pub pps_id: u32,
    pub spspps_buffer: *mut c_void,
    pub out_spspps_payload_size: *mut u32,
    pub reserved: [u32; 250],
    pub reserved2: [*mut c_void; 64],
}

pub(crate) type PnvEncOpenEncodeSessionEx =
    unsafe extern "C" fn(*mut NvEncOpenEncodeSessionExParams, *mut *mut c_void) -> NvEncStatus;
pub(crate) type PnvEncGetEncodeGuidCount =
    unsafe extern "C" fn(*mut c_void, *mut u32) -> NvEncStatus;
pub(crate) type PnvEncGetEncodeGuids =
    unsafe extern "C" fn(*mut c_void, *mut Guid, u32, *mut u32) -> NvEncStatus;
pub(crate) type PnvEncGetEncodeCaps =
    unsafe extern "C" fn(*mut c_void, Guid, *mut NvEncCapsParam, *mut i32) -> NvEncStatus;
pub(crate) type PnvEncInitializeEncoder =
    unsafe extern "C" fn(*mut c_void, *mut NvEncInitializeParams) -> NvEncStatus;
pub(crate) type PnvEncCreateBitstreamBuffer =
    unsafe extern "C" fn(*mut c_void, *mut NvEncCreateBitstreamBuffer) -> NvEncStatus;
pub(crate) type PnvEncDestroyBitstreamBuffer =
    unsafe extern "C" fn(*mut c_void, *mut c_void) -> NvEncStatus;
pub(crate) type PnvEncEncodePicture =
    unsafe extern "C" fn(*mut c_void, *mut NvEncPicParams) -> NvEncStatus;
pub(crate) type PnvEncLockBitstream =
    unsafe extern "C" fn(*mut c_void, *mut NvEncLockBitstream) -> NvEncStatus;
pub(crate) type PnvEncUnlockBitstream =
    unsafe extern "C" fn(*mut c_void, *mut c_void) -> NvEncStatus;
pub(crate) type PnvEncGetSequenceParams =
    unsafe extern "C" fn(*mut c_void, *mut NvEncSequenceParamPayload) -> NvEncStatus;
pub(crate) type PnvEncMapInputResource =
    unsafe extern "C" fn(*mut c_void, *mut NvEncMapInputResource) -> NvEncStatus;
pub(crate) type PnvEncUnmapInputResource =
    unsafe extern "C" fn(*mut c_void, *mut c_void) -> NvEncStatus;
pub(crate) type PnvEncDestroyEncoder = unsafe extern "C" fn(*mut c_void) -> NvEncStatus;
pub(crate) type PnvEncInvalidateRefFrames = unsafe extern "C" fn(*mut c_void, u64) -> NvEncStatus;
pub(crate) type PnvEncRegisterResource =
    unsafe extern "C" fn(*mut c_void, *mut NvEncRegisterResource) -> NvEncStatus;
pub(crate) type PnvEncUnregisterResource =
    unsafe extern "C" fn(*mut c_void, *mut c_void) -> NvEncStatus;
pub(crate) type PnvEncReconfigureEncoder =
    unsafe extern "C" fn(*mut c_void, *mut NvEncReconfigureParams) -> NvEncStatus;
pub(crate) type PnvEncGetLastErrorString =
    unsafe extern "C" fn(*mut c_void) -> *const std::ffi::c_char;
pub(crate) type PnvEncGetEncodePresetConfigEx =
    unsafe extern "C" fn(*mut c_void, Guid, Guid, u32, *mut NvEncPresetConfig) -> NvEncStatus;

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct NvEncodeApiFunctionList {
    pub version: u32,
    pub reserved: u32,
    pub nv_enc_open_encode_session: *mut c_void,
    pub nv_enc_get_encode_guid_count: Option<PnvEncGetEncodeGuidCount>,
    pub nv_enc_get_encode_profile_guid_count: *mut c_void,
    pub nv_enc_get_encode_profile_guids: *mut c_void,
    pub nv_enc_get_encode_guids: Option<PnvEncGetEncodeGuids>,
    pub nv_enc_get_input_format_count: *mut c_void,
    pub nv_enc_get_input_formats: *mut c_void,
    pub nv_enc_get_encode_caps: Option<PnvEncGetEncodeCaps>,
    pub nv_enc_get_encode_preset_count: *mut c_void,
    pub nv_enc_get_encode_preset_guids: *mut c_void,
    pub nv_enc_get_encode_preset_config: *mut c_void,
    pub nv_enc_initialize_encoder: Option<PnvEncInitializeEncoder>,
    pub nv_enc_create_input_buffer: *mut c_void,
    pub nv_enc_destroy_input_buffer: *mut c_void,
    pub nv_enc_create_bitstream_buffer: Option<PnvEncCreateBitstreamBuffer>,
    pub nv_enc_destroy_bitstream_buffer: Option<PnvEncDestroyBitstreamBuffer>,
    pub nv_enc_encode_picture: Option<PnvEncEncodePicture>,
    pub nv_enc_lock_bitstream: Option<PnvEncLockBitstream>,
    pub nv_enc_unlock_bitstream: Option<PnvEncUnlockBitstream>,
    pub nv_enc_lock_input_buffer: *mut c_void,
    pub nv_enc_unlock_input_buffer: *mut c_void,
    pub nv_enc_get_encode_stats: *mut c_void,
    pub nv_enc_get_sequence_params: Option<PnvEncGetSequenceParams>,
    pub nv_enc_register_async_event: *mut c_void,
    pub nv_enc_unregister_async_event: *mut c_void,
    pub nv_enc_map_input_resource: Option<PnvEncMapInputResource>,
    pub nv_enc_unmap_input_resource: Option<PnvEncUnmapInputResource>,
    pub nv_enc_destroy_encoder: Option<PnvEncDestroyEncoder>,
    pub nv_enc_invalidate_ref_frames: Option<PnvEncInvalidateRefFrames>,
    pub nv_enc_open_encode_session_ex: Option<PnvEncOpenEncodeSessionEx>,
    pub nv_enc_register_resource: Option<PnvEncRegisterResource>,
    pub nv_enc_unregister_resource: Option<PnvEncUnregisterResource>,
    pub nv_enc_reconfigure_encoder: Option<PnvEncReconfigureEncoder>,
    pub reserved1: *mut c_void,
    pub nv_enc_create_mv_buffer: *mut c_void,
    pub nv_enc_destroy_mv_buffer: *mut c_void,
    pub nv_enc_run_motion_estimation_only: *mut c_void,
    pub nv_enc_get_last_error_string: Option<PnvEncGetLastErrorString>,
    pub nv_enc_set_io_cuda_streams: *mut c_void,
    pub nv_enc_get_encode_preset_config_ex: Option<PnvEncGetEncodePresetConfigEx>,
    pub nv_enc_get_sequence_param_ex: *mut c_void,
    pub nv_enc_restore_encoder_state: *mut c_void,
    pub reserved2: [*mut c_void; 277],
}

// ---------------------------------------------------------------------------
// CUDA Driver API definitions (LP64)
// ---------------------------------------------------------------------------

pub(crate) type CuResult = i32;
pub(crate) type CuDevice = i32;
pub(crate) type CuContext = *mut c_void;
pub(crate) type CuDevicePtr = u64;

pub(crate) const CUDA_SUCCESS: CuResult = 0;
pub(crate) const CU_MEMORYTYPE_HOST: u32 = 0x01;
pub(crate) const CU_MEMORYTYPE_DEVICE: u32 = 0x02;

/// `CUDA_MEMCPY2D_v2` from `cuda.h` on 64-bit LP64 (128 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct CudaMemcpy2d {
    pub src_x_in_bytes: usize,
    pub src_y: usize,
    pub src_memory_type: u32,
    pub src_host: *const c_void,
    pub src_device: CuDevicePtr,
    pub src_array: *mut c_void,
    pub src_pitch: usize,
    pub dst_x_in_bytes: usize,
    pub dst_y: usize,
    pub dst_memory_type: u32,
    pub dst_host: *mut c_void,
    pub dst_device: CuDevicePtr,
    pub dst_array: *mut c_void,
    pub dst_pitch: usize,
    pub width_in_bytes: usize,
    pub height: usize,
}

fn zeroed<T: Copy>() -> T {
    // SAFETY: All ABI structs in this module consist strictly of integers, arrays, unions of
    // those, raw pointers, and Option<extern "C" fn(...)>, for which all-zero is valid.
    unsafe { std::mem::zeroed() }
}

// ---------------------------------------------------------------------------
// Pure-Rust configuration & color conversion helpers (tested on all platforms)
// ---------------------------------------------------------------------------

pub(crate) fn codec_guid(codec: VideoCodec) -> Guid {
    match codec {
        VideoCodec::H264 => NV_ENC_CODEC_H264_GUID,
        VideoCodec::Hevc | VideoCodec::Hevc444 => NV_ENC_CODEC_HEVC_GUID,
        VideoCodec::Av1 => NV_ENC_CODEC_AV1_GUID,
    }
}

pub(crate) fn profile_guid(codec: VideoCodec) -> Guid {
    match codec {
        VideoCodec::H264 => NV_ENC_H264_PROFILE_HIGH_GUID,
        VideoCodec::Hevc => NV_ENC_HEVC_PROFILE_MAIN_GUID,
        VideoCodec::Hevc444 => NV_ENC_HEVC_PROFILE_FREXT_GUID,
        VideoCodec::Av1 => NV_ENC_AV1_PROFILE_MAIN_GUID,
    }
}

pub(crate) fn buffer_format_for(codec: VideoCodec) -> u32 {
    match codec {
        VideoCodec::Hevc444 => NV_ENC_BUFFER_FORMAT_ARGB,
        VideoCodec::H264 | VideoCodec::Hevc | VideoCodec::Av1 => NV_ENC_BUFFER_FORMAT_NV12,
    }
}

/// Below 2 Mbps, relax tight caller `maxQP` caps to a protective ceiling (QP 48 / AV1 qindex 235)
/// instead of disabling `enableMaxQP` (which let AV1 qindex collapse to 255).
const LOW_BITRATE_THRESHOLD_BPS: u32 = 2_000_000;
const LOW_BITRATE_MAX_QP_FLOOR: u32 = 48;
const AV1_LOW_BITRATE_MAX_QINDEX: u32 = 235;
/// Bitrate below which tighter low-latency 2-frame VBV and `lowDelayKeyFrameScale` engage.
const CONSTRAINED_BITRATE_BPS: u32 = 12_000_000;
/// Tight low-latency CBR VBV bounds in bits (8 KiB floor, 1 MB high-bitrate LAN cap).
const MIN_VBV_BITS: u32 = 64_000;
const MAX_VBV_BITS: u32 = 8_000_000;

/// Adaptive NVENC preset matching Windows NVENC: P4 at `<8 Mbps` (`<=60 fps`), P3 at `<=25 Mbps`
/// (`<=60 fps`), P1 for `>60 fps` or `>25 Mbps` LAN.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn select_preset_guid(bitrate_bps: u32, fps: u32) -> Guid {
    if fps <= 60 && bitrate_bps < 8_000_000 {
        NV_ENC_PRESET_P4_GUID
    } else if fps <= 60 && bitrate_bps <= 25_000_000 {
        NV_ENC_PRESET_P3_GUID
    } else {
        NV_ENC_PRESET_P1_GUID
    }
}

/// Applies ultra-low-latency CBR rate control (tight 2-frame VBV below 12 Mbps, 250 ms up to
/// 1 MB on high-bitrate LAN) and protective QP ceiling (keeping `enableMaxQP` active below 2 Mbps
/// at QP 48 / AV1 235) to `rc` for `codec`.
pub(crate) fn apply_rc_params(rc: &mut NvEncRcParams, codec: VideoCodec, rate: Rate) {
    rc.version = NV_ENC_RC_PARAMS_VER;
    rc.rate_control_mode = NV_ENC_PARAMS_RC_CBR;
    rc.average_bit_rate = rate.bitrate_bps;
    rc.max_bit_rate = rate.bitrate_bps;
    let fps = rate.fps.max(1);
    let vbv = if rate.bitrate_bps < CONSTRAINED_BITRATE_BPS {
        let two_frame_bits = (u64::from(rate.bitrate_bps) * 2) / u64::from(fps);
        let max_constrained = u64::from(rate.bitrate_bps / 4).max(u64::from(MIN_VBV_BITS));
        two_frame_bits.clamp(u64::from(MIN_VBV_BITS), max_constrained) as u32
    } else {
        (rate.bitrate_bps / 4).clamp(MIN_VBV_BITS, MAX_VBV_BITS)
    };
    rc.vbv_buffer_size = vbv;
    rc.vbv_initial_delay = vbv;
    let kf_scale: u32 = if codec != VideoCodec::Av1 && rate.bitrate_bps < CONSTRAINED_BITRATE_BPS {
        2
    } else {
        0
    };
    rc.low_delay_key_frame_scale = (rc.low_delay_key_frame_scale & !0xFF) | kf_scale;

    let mut flags = rc.flags;
    flags |= RC_FLAG_ENABLE_AQ;
    flags = (flags & !RC_AQ_STRENGTH_MASK) | (2 << RC_AQ_STRENGTH_SHIFT);
    flags &= !(RC_FLAG_ENABLE_LOOKAHEAD | RC_FLAG_ENABLE_TEMPORAL_AQ);
    if codec != VideoCodec::Av1 {
        flags |= RC_FLAG_ZERO_REORDER_DELAY;
    } else {
        flags &= !RC_FLAG_ZERO_REORDER_DELAY;
    }

    if rate.max_qp > 0 {
        flags |= RC_FLAG_ENABLE_MAX_QP;
        // Below 2 Mbps, relax tight caller caps to a protective floor (QP 48 / AV1 qindex 235)
        // instead of disabling enableMaxQP altogether (matching Windows NVENC).
        let qp = if codec == VideoCodec::Av1 {
            if rate.bitrate_bps < LOW_BITRATE_THRESHOLD_BPS {
                AV1_LOW_BITRATE_MAX_QINDEX
            } else {
                u32::from(rate.max_qp)
                    .saturating_mul(5)
                    .min(AV1_LOW_BITRATE_MAX_QINDEX)
            }
        } else {
            let effective = if rate.bitrate_bps < LOW_BITRATE_THRESHOLD_BPS {
                u32::from(rate.max_qp).max(LOW_BITRATE_MAX_QP_FLOOR)
            } else {
                u32::from(rate.max_qp)
            };
            effective.min(51)
        };
        rc.max_qp = NvEncQp {
            qp_inter_p: qp,
            qp_inter_b: qp,
            qp_intra: qp,
        };
    } else {
        flags &= !RC_FLAG_ENABLE_MAX_QP;
        rc.max_qp = NvEncQp::default();
    }
    rc.flags = flags;
}

fn set_vui_bt709(vui: &mut NvEncConfigVuiParameters, transfer: u32) {
    vui.video_signal_type_present_flag = 1;
    vui.video_format = 5; // Unspecified
    vui.video_full_range_flag = 0; // Limited range (16-235)
    vui.colour_description_present_flag = 1;
    vui.colour_primaries = 1; // BT.709
    vui.transfer_characteristics = transfer;
    vui.colour_matrix = 1; // BT.709
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CodecCaps {
    pub intra_refresh: bool,
    pub ref_pic_invalidation: bool,
    pub max_ltr_frames: u32,
}

/// Configures codec-specific NVENC parameters (infinite GOP, in-band parameter sets, BT.709 VUI,
/// 4:4:4 chroma for `Hevc444`, plus GDR and LTR/RPI when `caps` reports hardware support).
pub(crate) fn configure_codec_params(
    cfg: &mut NvEncConfig,
    codec: VideoCodec,
    fps: u32,
    transfer: u32,
    caps: CodecCaps,
) {
    let gdr_period = fps.max(1).saturating_mul(5);
    const GDR_FRAMES: u32 = 10;

    match codec {
        VideoCodec::H264 => {
            // SAFETY: H.264 session uses the `h264_config` variant of `NvEncCodecConfig`.
            let h264 = unsafe { &mut cfg.encode_codec_config.h264_config };
            h264.idr_period = NVENC_INFINITE_GOPLENGTH;
            h264.flags |= H264_FLAG_REPEAT_SPSPPS;
            h264.flags &= !(H264_FLAG_DISABLE_SPSPPS | H264_FLAG_OUTPUT_AUD);
            h264.chroma_format_idc = 1;
            // NVENC firmware rejects `nvEncInvalidateRefFrames` (`NV_ENC_ERR_UNSUPPORTED_PARAM`)
            // whenever `enableIntraRefresh == 1`. Prefer LTR+RPI on H.264/HEVC; fall back to GDR
            // when RPI/LTR is unavailable.
            let use_rpi = caps.ref_pic_invalidation && caps.max_ltr_frames > 0;
            if use_rpi {
                h264.flags &= !(H264_FLAG_ENABLE_INTRA_REFRESH
                    | H264_FLAG_SINGLE_SLICE_INTRA_REFRESH
                    | H264_FLAG_OUTPUT_RECOVERY_POINT_SEI);
                h264.intra_refresh_period = 0;
                h264.intra_refresh_cnt = 0;
                h264.flags |= H264_FLAG_ENABLE_LTR;
                h264.ltr_num_frames = caps.max_ltr_frames.min(4);
                h264.ltr_trust_mode = 1;
                h264.max_num_ref_frames = h264.max_num_ref_frames.max(6);
            } else {
                h264.flags &= !H264_FLAG_ENABLE_LTR;
                h264.ltr_num_frames = 0;
                h264.ltr_trust_mode = 0;
                if caps.intra_refresh {
                    h264.flags |= H264_FLAG_ENABLE_INTRA_REFRESH
                        | H264_FLAG_SINGLE_SLICE_INTRA_REFRESH
                        | H264_FLAG_OUTPUT_RECOVERY_POINT_SEI;
                    h264.intra_refresh_period = gdr_period;
                    h264.intra_refresh_cnt = GDR_FRAMES;
                } else {
                    h264.flags &= !(H264_FLAG_ENABLE_INTRA_REFRESH
                        | H264_FLAG_SINGLE_SLICE_INTRA_REFRESH
                        | H264_FLAG_OUTPUT_RECOVERY_POINT_SEI);
                    h264.intra_refresh_period = 0;
                    h264.intra_refresh_cnt = 0;
                }
            }
            set_vui_bt709(&mut h264.h264_vui_parameters, transfer);
        }
        VideoCodec::Hevc | VideoCodec::Hevc444 => {
            // SAFETY: HEVC session uses the `hevc_config` variant of `NvEncCodecConfig`.
            let hevc = unsafe { &mut cfg.encode_codec_config.hevc_config };
            hevc.idr_period = NVENC_INFINITE_GOPLENGTH;
            hevc.flags |= HEVC_FLAG_REPEAT_SPSPPS;
            hevc.flags &= !(HEVC_FLAG_DISABLE_SPSPPS | HEVC_FLAG_OUTPUT_AUD);
            let chroma_idc = if codec == VideoCodec::Hevc444 { 3 } else { 1 };
            hevc.flags = (hevc.flags & !HEVC_CHROMA_FORMAT_MASK)
                | ((chroma_idc & 0x3) << HEVC_CHROMA_FORMAT_SHIFT);
            hevc.flags &= !HEVC_BIT_DEPTH_MASK; // 8-bit (`pixelBitDepthMinus8 = 0`)
                                                // Prefer LTR+RPI on HEVC/HEVC 4:4:4; GDR is mutually exclusive with RPI in NVENC.
            let use_rpi = caps.ref_pic_invalidation && caps.max_ltr_frames > 0;
            if use_rpi {
                hevc.flags &= !(HEVC_FLAG_ENABLE_INTRA_REFRESH
                    | HEVC_FLAG_SINGLE_SLICE_INTRA_REFRESH
                    | HEVC_FLAG_OUTPUT_RECOVERY_POINT_SEI);
                hevc.intra_refresh_period = 0;
                hevc.intra_refresh_cnt = 0;
                hevc.flags |= HEVC_FLAG_ENABLE_LTR;
                hevc.ltr_num_frames = caps.max_ltr_frames.min(4);
                hevc.ltr_trust_mode = 1;
                hevc.max_num_ref_frames_in_dpb = hevc.max_num_ref_frames_in_dpb.max(6);
            } else {
                hevc.flags &= !HEVC_FLAG_ENABLE_LTR;
                hevc.ltr_num_frames = 0;
                hevc.ltr_trust_mode = 0;
                if caps.intra_refresh {
                    hevc.flags |= HEVC_FLAG_ENABLE_INTRA_REFRESH
                        | HEVC_FLAG_SINGLE_SLICE_INTRA_REFRESH
                        | HEVC_FLAG_OUTPUT_RECOVERY_POINT_SEI;
                    hevc.intra_refresh_period = gdr_period;
                    hevc.intra_refresh_cnt = GDR_FRAMES;
                } else {
                    hevc.flags &= !(HEVC_FLAG_ENABLE_INTRA_REFRESH
                        | HEVC_FLAG_SINGLE_SLICE_INTRA_REFRESH
                        | HEVC_FLAG_OUTPUT_RECOVERY_POINT_SEI);
                    hevc.intra_refresh_period = 0;
                    hevc.intra_refresh_cnt = 0;
                }
            }
            set_vui_bt709(&mut hevc.hevc_vui_parameters, transfer);
        }
        VideoCodec::Av1 => {
            // SAFETY: AV1 session uses the `av1_config` variant of `NvEncCodecConfig`.
            let av1 = unsafe { &mut cfg.encode_codec_config.av1_config };
            av1.idr_period = NVENC_INFINITE_GOPLENGTH;
            av1.flags |= AV1_FLAG_REPEAT_SEQ_HDR;
            av1.flags &= !(AV1_FLAG_DISABLE_SEQ_HDR
                | AV1_FLAG_OUTPUT_ANNEX_B
                | AV1_FLAG_ENABLE_BITSTREAM_PADDING
                | AV1_INPUT_BIT_DEPTH_MASK
                | AV1_PIXEL_BIT_DEPTH_MASK);
            av1.flags = (av1.flags & !AV1_CHROMA_FORMAT_MASK) | (1 << AV1_CHROMA_FORMAT_SHIFT);
            if caps.intra_refresh {
                av1.flags |= AV1_FLAG_ENABLE_INTRA_REFRESH;
                av1.intra_refresh_period = gdr_period;
                av1.intra_refresh_cnt = GDR_FRAMES;
            } else {
                av1.flags &= !AV1_FLAG_ENABLE_INTRA_REFRESH;
                av1.intra_refresh_period = 0;
                av1.intra_refresh_cnt = 0;
            }
            av1.color_primaries = 1; // BT.709
            av1.transfer_characteristics = transfer;
            av1.matrix_coefficients = 1; // BT.709
            av1.color_range = 0; // Limited range (16-235)
        }
    }
}

/// Converts tightly packed BGRA pixels (`src_width` × `src_height`, row stride `src_width * 4`)
/// into tightly packed BT.709 video-range NV12 (`even_width` × `even_height`), cropping odd right
/// or bottom edges to even dimensions. Writes `even_width * even_height * 3 / 2` bytes into `out`
/// and returns `(even_width, even_height)`.
pub(crate) fn bgra_to_nv12_bt709(
    bgra: &[u8],
    src_width: u32,
    src_height: u32,
    out: &mut Vec<u8>,
) -> Result<(u32, u32), String> {
    let width = (src_width as usize) & !1;
    let height = (src_height as usize) & !1;
    if width < 2 || height < 2 {
        return Err("picture under 2x2 has no even NV12 dimensions".into());
    }
    let src_stride = (src_width as usize)
        .checked_mul(4)
        .ok_or_else(|| "BGRA stride overflow".to_owned())?;
    let needed = src_stride
        .checked_mul(src_height as usize)
        .ok_or_else(|| "BGRA byte size overflow".to_owned())?;
    if bgra.len() < needed {
        return Err("BGRA buffer is shorter than its dimensions".into());
    }

    // ITU-R BT.709-6 limited range (Y in 16..=235, Cb/Cr in 16..=240), scaled by 2^16.
    const Y_COEFF: [i32; 3] = [11966, 40254, 4064];
    const CB_COEFF: [i32; 3] = [-6596, -22189, 28785];
    const CR_COEFF: [i32; 3] = [28785, -26146, -2639];

    #[inline]
    fn dot(c: &[i32; 3], rgb: [i32; 3]) -> i32 {
        c[0] * rgb[0] + c[1] * rgb[1] + c[2] * rgb[2]
    }
    #[inline]
    fn luma(rgb: [i32; 3]) -> u8 {
        (16 + ((dot(&Y_COEFF, rgb) + (1 << 15)) >> 16)) as u8
    }
    #[inline]
    fn chroma(c: &[i32; 3], sum: [i32; 3]) -> u8 {
        (128 + ((dot(c, sum) + (1 << 17)) >> 18)).clamp(16, 240) as u8
    }

    let y_bytes = width * height;
    let total_bytes = y_bytes + y_bytes / 2;
    out.resize(total_bytes, 0);
    let (y_plane, uv_plane) = out.split_at_mut(y_bytes);

    for pair in 0..height / 2 {
        let top = pair * 2;
        let bottom = top + 1;
        let top_src = &bgra[top * src_stride..top * src_stride + width * 4];
        let bot_src = &bgra[bottom * src_stride..bottom * src_stride + width * 4];
        let (y_top, y_bot) = y_plane[top * width..(top + 2) * width].split_at_mut(width);
        let uv_row = &mut uv_plane[pair * width..(pair + 1) * width];

        for block in 0..width / 2 {
            let left = block * 2;
            let right = left + 1;
            let mut sum = [0i32; 3];
            let mut sample = |px: &[u8], y_out: &mut u8| {
                let rgb = [i32::from(px[2]), i32::from(px[1]), i32::from(px[0])];
                *y_out = luma(rgb);
                sum[0] += rgb[0];
                sum[1] += rgb[1];
                sum[2] += rgb[2];
            };
            sample(&top_src[left * 4..], &mut y_top[left]);
            sample(&top_src[right * 4..], &mut y_top[right]);
            sample(&bot_src[left * 4..], &mut y_bot[left]);
            sample(&bot_src[right * 4..], &mut y_bot[right]);
            uv_row[left] = chroma(&CB_COEFF, sum);
            uv_row[right] = chroma(&CR_COEFF, sum);
        }
    }

    Ok((width as u32, height as u32))
}

/// Matches the 6-frame DPB depth configured in [`configure_codec_params`] (`max_num_ref_frames` /
/// `max_num_ref_frames_in_dpb = 6`) so >6-frame loss never falsely reports a surviving reference.
const MAX_NVENC_DPB_REFS: usize = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SentRef {
    capture_us: i64,
    nvenc_ts: u64,
    invalidated: bool,
    aliased: bool,
}

impl SentRef {
    fn is_unacked(self, acked_capture_us: i64) -> bool {
        self.capture_us > acked_capture_us || (self.capture_us == acked_capture_us && self.aliased)
    }
}

/// Sliding-window DPB tracker for NVENC Reference Picture Invalidation (RPI).
#[derive(Default, Debug)]
struct RefRing {
    entries: std::collections::VecDeque<SentRef>,
    max_capture_us: Option<i64>,
    pending_recovery: bool,
}

impl RefRing {
    fn new() -> Self {
        Self {
            entries: std::collections::VecDeque::with_capacity(MAX_NVENC_DPB_REFS),
            max_capture_us: None,
            pending_recovery: false,
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.max_capture_us = None;
        self.pending_recovery = false;
    }

    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Records an encoded picture in the DPB ring, unconditionally consuming any pending RPI
    /// recovery flag so keyframes never leak `pending_recovery` onto the following P-frame.
    /// Returns whether the encoded picture should be flagged `FLAG_RECOVERY`.
    fn record(&mut self, capture_us: i64, nvenc_ts: u64, is_key: bool) -> bool {
        let (track_us, aliased) = if is_key {
            self.entries.clear();
            self.max_capture_us = Some(capture_us);
            (capture_us, false)
        } else if let Some(max_us) = self.max_capture_us.filter(|&max| capture_us <= max) {
            for entry in &mut self.entries {
                if entry.capture_us >= capture_us {
                    entry.aliased = true;
                }
            }
            (max_us, true)
        } else {
            self.max_capture_us = Some(capture_us);
            (capture_us, false)
        };
        if self.entries.len() >= MAX_NVENC_DPB_REFS {
            self.entries.pop_front();
        }
        self.entries.push_back(SentRef {
            capture_us: track_us,
            nvenc_ts,
            invalidated: false,
            aliased,
        });
        let pending = std::mem::take(&mut self.pending_recovery);
        is_key || pending
    }

    /// Invalidates every live unacknowledged reference in the 6-frame DPB ring using
    /// `invalidate_ref`. Returns `true` when at least one acknowledged reference survives and
    /// every `nvEncInvalidateRefFrames` call succeeded; returns `false` (leaving any failed entry
    /// un-invalidated so the caller falls back to IDR) otherwise.
    fn invalidate_after(
        &mut self,
        acked_capture_us: i64,
        mut invalidate_ref: impl FnMut(u64) -> NvEncStatus,
    ) -> bool {
        let has_surviving_ref = self
            .entries
            .iter()
            .any(|entry| !entry.invalidated && !entry.is_unacked(acked_capture_us));
        if !has_surviving_ref {
            self.pending_recovery = false;
            return false;
        }
        for entry in &mut self.entries {
            if !entry.invalidated && entry.is_unacked(acked_capture_us) {
                let status = invalidate_ref(entry.nvenc_ts);
                if status != NV_ENC_SUCCESS {
                    self.pending_recovery = false;
                    return false;
                }
                entry.invalidated = true;
            }
        }
        self.pending_recovery = true;
        true
    }
}

// ---------------------------------------------------------------------------
// Runtime loader & Linux NVENC encoder session (`target_os = "linux"`)
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod runtime {
    use super::super::{Coded, Picture, PictureCoder};
    use super::*;
    use std::ffi::{c_char, CStr, CString};
    use std::ptr;
    use std::sync::OnceLock;

    const LIBCUDA: &str = "libcuda.so.1";
    const LIBNVENC: &str = "libnvidia-encode.so.1";

    pub(super) struct CudaRuntime {
        pub cu_init: unsafe extern "C" fn(u32) -> CuResult,
        pub cu_device_get_count: unsafe extern "C" fn(*mut i32) -> CuResult,
        pub cu_device_get: unsafe extern "C" fn(*mut CuDevice, i32) -> CuResult,
        pub cu_device_primary_ctx_retain:
            unsafe extern "C" fn(*mut CuContext, CuDevice) -> CuResult,
        pub cu_device_primary_ctx_release: unsafe extern "C" fn(CuDevice) -> CuResult,
        pub cu_ctx_push_current: unsafe extern "C" fn(CuContext) -> CuResult,
        pub cu_ctx_pop_current: unsafe extern "C" fn(*mut CuContext) -> CuResult,
        pub cu_mem_alloc_pitch:
            unsafe extern "C" fn(*mut CuDevicePtr, *mut usize, usize, usize, u32) -> CuResult,
        pub cu_mem_free: unsafe extern "C" fn(CuDevicePtr) -> CuResult,
        pub cu_memcpy_2d: unsafe extern "C" fn(*const CudaMemcpy2d) -> CuResult,
    }

    pub(super) struct NvencRuntime {
        pub fns: NvEncodeApiFunctionList,
    }

    // SAFETY: The function pointers resolved from `libcuda.so.1` and `libnvidia-encode.so.1`
    // remain valid for the lifetime of the process (handles are never unloaded) and are safe to
    // call across threads.
    unsafe impl Send for CudaRuntime {}
    unsafe impl Sync for CudaRuntime {}
    unsafe impl Send for NvencRuntime {}
    unsafe impl Sync for NvencRuntime {}

    pub(super) struct Runtime {
        pub cuda: CudaRuntime,
        pub nvenc: NvencRuntime,
    }

    struct DlHandle {
        name: &'static str,
        raw: *mut c_void,
    }

    impl DlHandle {
        fn open(name: &'static str) -> Result<Self, String> {
            let c_name = CString::new(name).expect("library name contains no NUL");
            // SAFETY: NUL-terminated library soname; RTLD_LAZY | RTLD_LOCAL keeps symbols isolated.
            let raw = unsafe { libc::dlopen(c_name.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) };
            if raw.is_null() {
                return Err(format!("{name} could not be loaded ({})", dl_error()));
            }
            Ok(Self { name, raw })
        }

        /// # Safety
        /// `F` must be a function pointer type matching the C ABI signature of `symbol`.
        unsafe fn sym<F: Copy>(&self, symbol: &'static str) -> Result<F, String> {
            assert_eq!(std::mem::size_of::<F>(), std::mem::size_of::<*mut c_void>());
            let c_sym = CString::new(symbol).expect("symbol name contains no NUL");
            // SAFETY: valid dlopen handle and NUL-terminated symbol name.
            let addr = unsafe { libc::dlsym(self.raw, c_sym.as_ptr()) };
            if addr.is_null() {
                return Err(format!("{} lacks symbol {symbol}", self.name));
            }
            // SAFETY: non-null symbol address transmuted to caller-vouched function pointer type.
            Ok(unsafe { std::mem::transmute_copy::<*mut c_void, F>(&addr) })
        }
    }

    fn dl_error() -> String {
        // SAFETY: dlerror returns NULL or a thread-local NUL-terminated string.
        let msg = unsafe { libc::dlerror() };
        if msg.is_null() {
            return "no detail".into();
        }
        // SAFETY: non-null NUL-terminated C string copied immediately.
        unsafe { CStr::from_ptr(msg) }
            .to_string_lossy()
            .into_owned()
    }

    fn load_runtime() -> Result<Runtime, String> {
        let cuda_lib = DlHandle::open(LIBCUDA)?;
        let nvenc_lib = DlHandle::open(LIBNVENC)?;

        // SAFETY: Every signature matches NVIDIA `cuda.h` Driver API on Linux LP64.
        let cuda = unsafe {
            let cu_device_primary_ctx_release = cuda_lib
                .sym("cuDevicePrimaryCtxRelease_v2")
                .or_else(|_| cuda_lib.sym("cuDevicePrimaryCtxRelease"))?;
            CudaRuntime {
                cu_init: cuda_lib.sym("cuInit")?,
                cu_device_get_count: cuda_lib.sym("cuDeviceGetCount")?,
                cu_device_get: cuda_lib.sym("cuDeviceGet")?,
                cu_device_primary_ctx_retain: cuda_lib.sym("cuDevicePrimaryCtxRetain")?,
                cu_device_primary_ctx_release,
                cu_ctx_push_current: cuda_lib.sym("cuCtxPushCurrent_v2")?,
                cu_ctx_pop_current: cuda_lib.sym("cuCtxPopCurrent_v2")?,
                cu_mem_alloc_pitch: cuda_lib.sym("cuMemAllocPitch_v2")?,
                cu_mem_free: cuda_lib.sym("cuMemFree_v2")?,
                cu_memcpy_2d: cuda_lib.sym("cuMemcpy2D_v2")?,
            }
        };

        type GetMaxVerFn = unsafe extern "C" fn(*mut u32) -> NvEncStatus;
        type CreateInstFn = unsafe extern "C" fn(*mut NvEncodeApiFunctionList) -> NvEncStatus;
        // SAFETY: Signatures match `nvEncodeAPI.h`.
        let (get_max_ver, create_inst): (GetMaxVerFn, CreateInstFn) = unsafe {
            (
                nvenc_lib.sym("NvEncodeAPIGetMaxSupportedVersion")?,
                nvenc_lib.sym("NvEncodeAPICreateInstance")?,
            )
        };

        let mut max_ver = 0u32;
        // SAFETY: Valid out pointer to `u32`.
        let status = unsafe { get_max_ver(&mut max_ver) };
        if status != NV_ENC_SUCCESS {
            return Err(format!(
                "NvEncodeAPIGetMaxSupportedVersion failed (status {status})"
            ));
        }
        let max_major = max_ver >> 4;
        let max_minor = max_ver & 0xF;
        if (max_major, max_minor) < (NVENCAPI_MAJOR_VERSION, NVENCAPI_MINOR_VERSION) {
            return Err(format!(
                "NVIDIA NVENC driver ABI {max_major}.{max_minor} is older than required \
                 {NVENCAPI_MAJOR_VERSION}.{NVENCAPI_MINOR_VERSION}"
            ));
        }

        let mut fns: NvEncodeApiFunctionList = zeroed();
        fns.version = NV_ENCODE_API_FUNCTION_LIST_VER;
        // SAFETY: Properly versioned `NvEncodeApiFunctionList` struct.
        let status = unsafe { create_inst(&mut fns) };
        if status != NV_ENC_SUCCESS {
            return Err(format!(
                "NvEncodeAPICreateInstance failed (status {status})"
            ));
        }

        let complete = fns.nv_enc_open_encode_session_ex.is_some()
            && fns.nv_enc_get_encode_guid_count.is_some()
            && fns.nv_enc_get_encode_guids.is_some()
            && fns.nv_enc_get_encode_caps.is_some()
            && fns.nv_enc_get_encode_preset_config_ex.is_some()
            && fns.nv_enc_initialize_encoder.is_some()
            && fns.nv_enc_reconfigure_encoder.is_some()
            && fns.nv_enc_register_resource.is_some()
            && fns.nv_enc_unregister_resource.is_some()
            && fns.nv_enc_map_input_resource.is_some()
            && fns.nv_enc_unmap_input_resource.is_some()
            && fns.nv_enc_create_bitstream_buffer.is_some()
            && fns.nv_enc_destroy_bitstream_buffer.is_some()
            && fns.nv_enc_encode_picture.is_some()
            && fns.nv_enc_lock_bitstream.is_some()
            && fns.nv_enc_unlock_bitstream.is_some()
            && fns.nv_enc_destroy_encoder.is_some();
        if !complete {
            return Err("libnvidia-encode.so.1 returned an incomplete NVENC function table".into());
        }

        // SAFETY: `cuInit(0)` initializes the CUDA driver API once per process.
        let cu_res = unsafe { (cuda.cu_init)(0) };
        if cu_res != CUDA_SUCCESS {
            return Err(format!("cuInit failed (CUresult {cu_res})"));
        }
        let mut dev_count = 0i32;
        // SAFETY: Valid pointer to `i32`.
        let cu_res = unsafe { (cuda.cu_device_get_count)(&mut dev_count) };
        if cu_res != CUDA_SUCCESS || dev_count <= 0 {
            return Err("no CUDA-capable NVIDIA GPU device found".into());
        }

        Ok(Runtime {
            cuda,
            nvenc: NvencRuntime { fns },
        })
    }

    pub(super) fn get() -> Result<&'static Runtime, String> {
        static RUNTIME: OnceLock<Result<Runtime, String>> = OnceLock::new();
        RUNTIME
            .get_or_init(load_runtime)
            .as_ref()
            .map_err(Clone::clone)
    }

    /// Pushes a CUDA context onto the calling thread and pops it on drop.
    pub(super) struct CtxGuard {
        cuda: &'static CudaRuntime,
    }

    impl CtxGuard {
        pub(super) fn push(cuda: &'static CudaRuntime, ctx: CuContext) -> Result<Self, String> {
            // SAFETY: Valid retained primary CUDA context.
            let res = unsafe { (cuda.cu_ctx_push_current)(ctx) };
            if res != CUDA_SUCCESS {
                return Err(format!("cuCtxPushCurrent_v2 failed (CUresult {res})"));
            }
            Ok(Self { cuda })
        }
    }

    impl Drop for CtxGuard {
        fn drop(&mut self) {
            let mut popped: CuContext = ptr::null_mut();
            // SAFETY: Paired with `cu_ctx_push_current` on the same thread.
            unsafe {
                let _ = (self.cuda.cu_ctx_pop_current)(&mut popped);
            }
        }
    }

    pub(super) fn retain_primary_ctx(
        cuda: &'static CudaRuntime,
    ) -> Result<(CuDevice, CuContext), String> {
        let mut dev: CuDevice = 0;
        // SAFETY: Device ordinal 0 verified present by `cuDeviceGetCount > 0`.
        let res = unsafe { (cuda.cu_device_get)(&mut dev, 0) };
        if res != CUDA_SUCCESS {
            return Err(format!("cuDeviceGet(0) failed (CUresult {res})"));
        }
        let mut ctx: CuContext = ptr::null_mut();
        // SAFETY: Valid device handle and out pointer.
        let res = unsafe { (cuda.cu_device_primary_ctx_retain)(&mut ctx, dev) };
        if res != CUDA_SUCCESS || ctx.is_null() {
            return Err(format!("cuDevicePrimaryCtxRetain failed (CUresult {res})"));
        }
        Ok((dev, ctx))
    }

    pub(super) fn nvenc_error(
        nvenc: &NvencRuntime,
        handle: *mut c_void,
        step: &str,
        status: NvEncStatus,
    ) -> String {
        let detail = if !handle.is_null() {
            nvenc.fns.nv_enc_get_last_error_string.and_then(|f| {
                // SAFETY: Valid NVENC session handle; returned string is NUL-terminated or NULL.
                let ptr: *const c_char = unsafe { f(handle) };
                if ptr.is_null() {
                    None
                } else {
                    // SAFETY: Non-null NUL-terminated C string from NVENC driver.
                    let s = unsafe { CStr::from_ptr(ptr) }
                        .to_string_lossy()
                        .into_owned();
                    (!s.is_empty()).then_some(s)
                }
            })
        } else {
            None
        };
        match detail {
            Some(detail) => format!("NVENC {step} failed (status {status}: {detail})"),
            None => format!("NVENC {step} failed (status {status})"),
        }
    }

    pub(super) fn query_cap(
        nvenc: &NvencRuntime,
        handle: *mut c_void,
        guid: Guid,
        cap: u32,
    ) -> i32 {
        let mut param: NvEncCapsParam = zeroed();
        param.version = NV_ENC_CAPS_PARAM_VER;
        param.caps_to_query = cap;
        let mut value = 0i32;
        if let Some(f) = nvenc.fns.nv_enc_get_encode_caps {
            // SAFETY: Valid session handle, codec GUID, initialized param struct, out pointer.
            let status = unsafe { f(handle, guid, &mut param, &mut value) };
            if status == NV_ENC_SUCCESS {
                return value;
            }
        }
        0
    }

    pub(super) fn probe_detail() -> Result<Vec<VideoCodec>, String> {
        let rt = get()?;
        let (dev, ctx) = retain_primary_ctx(&rt.cuda)?;
        let result = (|| -> Result<Vec<VideoCodec>, String> {
            let _guard = CtxGuard::push(&rt.cuda, ctx)?;
            let mut open_params: NvEncOpenEncodeSessionExParams = zeroed();
            open_params.version = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER;
            open_params.device_type = NV_ENC_DEVICE_TYPE_CUDA;
            open_params.device = ctx;
            open_params.api_version = NVENCAPI_VERSION;

            let mut handle: *mut c_void = ptr::null_mut();
            let open_fn = rt.nvenc.fns.nv_enc_open_encode_session_ex.unwrap();
            // SAFETY: Valid CUDA context and versioned params.
            let status = unsafe { open_fn(&mut open_params, &mut handle) };
            if status != NV_ENC_SUCCESS || handle.is_null() {
                return Err(nvenc_error(
                    &rt.nvenc,
                    ptr::null_mut(),
                    "OpenEncodeSessionEx",
                    status,
                ));
            }

            let mut codecs = Vec::new();
            let mut guid_count = 0u32;
            let count_fn = rt.nvenc.fns.nv_enc_get_encode_guid_count.unwrap();
            let guids_fn = rt.nvenc.fns.nv_enc_get_encode_guids.unwrap();
            // SAFETY: Valid NVENC session handle.
            if unsafe { count_fn(handle, &mut guid_count) } == NV_ENC_SUCCESS
                && guid_count > 0
                && guid_count <= 64
            {
                let mut guids = vec![Guid::default(); guid_count as usize];
                let mut out_count = 0u32;
                // SAFETY: `guids` has capacity `guid_count`.
                if unsafe { guids_fn(handle, guids.as_mut_ptr(), guid_count, &mut out_count) }
                    == NV_ENC_SUCCESS
                {
                    let count = (out_count as usize).min(guids.len());
                    for guid in &guids[..count] {
                        if *guid == NV_ENC_CODEC_H264_GUID {
                            codecs.push(VideoCodec::H264);
                        } else if *guid == NV_ENC_CODEC_HEVC_GUID {
                            codecs.push(VideoCodec::Hevc);
                            if query_cap(
                                &rt.nvenc,
                                handle,
                                NV_ENC_CODEC_HEVC_GUID,
                                NV_ENC_CAPS_SUPPORT_YUV444_ENCODE,
                            ) > 0
                            {
                                codecs.push(VideoCodec::Hevc444);
                            }
                        } else if *guid == NV_ENC_CODEC_AV1_GUID {
                            codecs.push(VideoCodec::Av1);
                        }
                    }
                }
            }

            let destroy_fn = rt.nvenc.fns.nv_enc_destroy_encoder.unwrap();
            // SAFETY: Session opened above.
            unsafe {
                let _ = destroy_fn(handle);
            }
            if codecs.is_empty() {
                return Err("NVIDIA NVENC reported no supported video codecs".into());
            }
            Ok(codecs)
        })();
        // SAFETY: Paired with `retain_primary_ctx`.
        unsafe {
            let _ = (rt.cuda.cu_device_primary_ctx_release)(dev);
        }
        result
    }

    pub(super) struct NvencSession {
        rt: &'static Runtime,
        ctx: CuContext,
        handle: *mut c_void,
        codec: VideoCodec,
        width: u32,
        height: u32,
        max_width: u32,
        max_height: u32,
        rate: Rate,
        input_ptr: CuDevicePtr,
        input_pitch: usize,
        registered: *mut c_void,
        bitstream: *mut c_void,
        init_params: NvEncInitializeParams,
        encode_config: Box<NvEncConfig>,
        frame_idx: u32,
        next_nvenc_ts: u64,
        /// 6-frame DPB tracker for Reference Picture Invalidation.
        ref_ring: RefRing,
        supports_rpi: bool,
        supports_drc: bool,
        low_delay_kf_scale_supported: bool,
        _sequence_header: Vec<u8>,
    }

    // SAFETY: All CUDA and NVENC calls happen exclusively through `&mut self` with a thread-local
    // `CtxGuard` pushing/popping `ctx` around every call.
    unsafe impl Send for NvencSession {}

    impl NvencSession {
        fn open(
            rt: &'static Runtime,
            ctx: CuContext,
            codec: VideoCodec,
            (width, height): (u32, u32),
            (max_width, max_height): (u32, u32),
            rate: Rate,
        ) -> Result<Self, String> {
            let _guard = CtxGuard::push(&rt.cuda, ctx)?;
            let mut open_params: NvEncOpenEncodeSessionExParams = zeroed();
            open_params.version = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER;
            open_params.device_type = NV_ENC_DEVICE_TYPE_CUDA;
            open_params.device = ctx;
            open_params.api_version = NVENCAPI_VERSION;

            let mut handle: *mut c_void = ptr::null_mut();
            let open_fn = rt.nvenc.fns.nv_enc_open_encode_session_ex.unwrap();
            // SAFETY: Valid CUDA context and versioned params.
            let status = unsafe { open_fn(&mut open_params, &mut handle) };
            if status != NV_ENC_SUCCESS || handle.is_null() {
                return Err(nvenc_error(
                    &rt.nvenc,
                    ptr::null_mut(),
                    "OpenEncodeSessionEx",
                    status,
                ));
            }

            let mut session = Self {
                rt,
                ctx,
                handle,
                codec,
                width,
                height,
                max_width: width,
                max_height: height,
                rate,
                input_ptr: 0,
                input_pitch: 0,
                registered: ptr::null_mut(),
                bitstream: ptr::null_mut(),
                init_params: zeroed(),
                encode_config: Box::new(zeroed()),
                frame_idx: 0,
                next_nvenc_ts: 1,
                ref_ring: RefRing::new(),
                supports_rpi: false,
                supports_drc: false,
                low_delay_kf_scale_supported: true,
                _sequence_header: Vec::new(),
            };

            let guid = codec_guid(codec);
            let caps = CodecCaps {
                intra_refresh: (codec == VideoCodec::Av1
                    || rate.bitrate_bps >= LOW_BITRATE_THRESHOLD_BPS)
                    && query_cap(&rt.nvenc, handle, guid, NV_ENC_CAPS_SUPPORT_INTRA_REFRESH) > 0,
                ref_pic_invalidation: query_cap(
                    &rt.nvenc,
                    handle,
                    guid,
                    NV_ENC_CAPS_SUPPORT_REF_PIC_INVALIDATION,
                ) > 0,
                max_ltr_frames: query_cap(&rt.nvenc, handle, guid, NV_ENC_CAPS_NUM_MAX_LTR_FRAMES)
                    .max(0) as u32,
            };
            let caps_drc =
                query_cap(&rt.nvenc, handle, guid, NV_ENC_CAPS_SUPPORT_DYN_RES_CHANGE) > 0;
            let hw_max_w = query_cap(&rt.nvenc, handle, guid, NV_ENC_CAPS_WIDTH_MAX);
            let hw_max_h = query_cap(&rt.nvenc, handle, guid, NV_ENC_CAPS_HEIGHT_MAX);
            let mut drc_max_w = max_width.max(width) & !1;
            let mut drc_max_h = max_height.max(height) & !1;
            if hw_max_w > 0 {
                drc_max_w = drc_max_w.min((hw_max_w as u32) & !1).max(width);
            }
            if hw_max_h > 0 {
                drc_max_h = drc_max_h.min((hw_max_h as u32) & !1).max(height);
            }
            session.supports_drc = caps_drc;
            session.max_width = if caps_drc { drc_max_w } else { width };
            session.max_height = if caps_drc { drc_max_h } else { height };

            let mut preset_guid = select_preset_guid(rate.bitrate_bps, rate.fps);
            let mut preset: NvEncPresetConfig = zeroed();
            preset.version = NV_ENC_PRESET_CONFIG_VER;
            preset.preset_cfg.version = NV_ENC_CONFIG_VER;
            let preset_fn = rt.nvenc.fns.nv_enc_get_encode_preset_config_ex.unwrap();
            // SAFETY: Valid session handle, preset GUID, and versioned preset struct.
            let mut status = unsafe {
                preset_fn(
                    handle,
                    guid,
                    preset_guid,
                    NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
                    &mut preset,
                )
            };
            if status != NV_ENC_SUCCESS && preset_guid != NV_ENC_PRESET_P1_GUID {
                preset_guid = NV_ENC_PRESET_P1_GUID;
                preset = zeroed();
                preset.version = NV_ENC_PRESET_CONFIG_VER;
                preset.preset_cfg.version = NV_ENC_CONFIG_VER;
                // SAFETY: Valid session handle, fallback P1 preset GUID, and versioned preset struct.
                status = unsafe {
                    preset_fn(
                        handle,
                        guid,
                        preset_guid,
                        NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
                        &mut preset,
                    )
                };
            }
            if status != NV_ENC_SUCCESS {
                return Err(nvenc_error(
                    &rt.nvenc,
                    handle,
                    "GetEncodePresetConfigEx",
                    status,
                ));
            }

            *session.encode_config = preset.preset_cfg;
            session.encode_config.version = NV_ENC_CONFIG_VER;
            session.encode_config.profile_guid = profile_guid(codec);
            session.encode_config.gop_length = NVENC_INFINITE_GOPLENGTH;
            session.encode_config.frame_interval_p = 1; // Zero B-frames

            session.init_params.version = NV_ENC_INITIALIZE_PARAMS_VER;
            session.init_params.encode_guid = guid;
            session.init_params.preset_guid = preset_guid;
            session.init_params.tuning_info = NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY;
            session.init_params.encode_width = width;
            session.init_params.encode_height = height;
            session.init_params.dar_width = width;
            session.init_params.dar_height = height;
            session.init_params.frame_rate_num = rate.fps.max(1);
            session.init_params.frame_rate_den = 1;
            session.init_params.enable_encode_async = 0;
            session.init_params.enable_ptd = 1;
            session.init_params.max_encode_width = session.max_width;
            session.init_params.max_encode_height = session.max_height;
            session.init_params.encode_config = session.encode_config.as_mut();

            apply_rc_params(&mut session.encode_config.rc_params, codec, rate);

            // Try RPI+LTR with sRGB (13) then BT.709 (1), then GDR-only, then basic ULL config,
            // keeping `base_cfg` immutable across retries so `low_delay_key_frame_scale` is never
            // disabled before trying `transfer = 1` and is latched off only when an attempt
            // without it actually succeeds.
            let base_cfg = *session.encode_config;
            let base_has_kf_scale = (base_cfg.rc_params.low_delay_key_frame_scale & 0xFF) != 0;
            let gdr_only = CodecCaps {
                intra_refresh: caps.intra_refresh,
                ref_pic_invalidation: false,
                max_ltr_frames: 0,
            };
            let init_fn = rt.nvenc.fns.nv_enc_initialize_encoder.unwrap();
            let cap_tiers = [caps, gdr_only, CodecCaps::default()];
            let mut initialized_caps = CodecCaps::default();
            let try_initialize = |session: &mut Self,
                                  initialized_caps: &mut CodecCaps|
             -> NvEncStatus {
                let mut res = NV_ENC_ERR_UNSUPPORTED_PARAM;
                let kf_modes: &[bool] = if base_has_kf_scale {
                    &[true, false]
                } else {
                    &[false]
                };
                for (tier_idx, try_caps) in cap_tiers.into_iter().enumerate() {
                    let transfers: &[u32] = if tier_idx == 0 { &[13, 1] } else { &[1] };
                    for &keep_kf_scale in kf_modes {
                        for &transfer in transfers {
                            *session.encode_config = base_cfg;
                            if !keep_kf_scale {
                                session.encode_config.rc_params.low_delay_key_frame_scale &= !0xFF;
                            }
                            configure_codec_params(
                                &mut session.encode_config,
                                codec,
                                rate.fps,
                                transfer,
                                try_caps,
                            );
                            session.init_params.encode_config = session.encode_config.as_mut();
                            // SAFETY: Valid session handle and initialized `NvEncInitializeParams`
                            // pointing to boxed `encode_config`.
                            let status = unsafe { init_fn(handle, &mut session.init_params) };
                            if status == NV_ENC_SUCCESS {
                                if base_has_kf_scale && !keep_kf_scale {
                                    session.low_delay_kf_scale_supported = false;
                                }
                                *initialized_caps = try_caps;
                                return NV_ENC_SUCCESS;
                            }
                            res = status;
                        }
                    }
                }
                res
            };
            let mut last_status = try_initialize(&mut session, &mut initialized_caps);
            if last_status != NV_ENC_SUCCESS
                && (session.max_width != width || session.max_height != height)
            {
                session.supports_drc = false;
                session.max_width = width;
                session.max_height = height;
                session.init_params.max_encode_width = width;
                session.init_params.max_encode_height = height;
                last_status = try_initialize(&mut session, &mut initialized_caps);
            }
            if last_status != NV_ENC_SUCCESS {
                return Err(nvenc_error(
                    &rt.nvenc,
                    handle,
                    "InitializeEncoder",
                    last_status,
                ));
            }
            session.supports_rpi = codec != VideoCodec::Av1
                && initialized_caps.ref_pic_invalidation
                && initialized_caps.max_ltr_frames > 0
                && rt.nvenc.fns.nv_enc_invalidate_ref_frames.is_some();

            session.refresh_sequence_header();

            let mut bs: NvEncCreateBitstreamBuffer = zeroed();
            bs.version = NV_ENC_CREATE_BITSTREAM_BUFFER_VER;
            let bs_fn = rt.nvenc.fns.nv_enc_create_bitstream_buffer.unwrap();
            // SAFETY: Valid session and versioned bitstream buffer params.
            let status = unsafe { bs_fn(handle, &mut bs) };
            if status != NV_ENC_SUCCESS || bs.bitstream_buffer.is_null() {
                return Err(nvenc_error(
                    &rt.nvenc,
                    handle,
                    "CreateBitstreamBuffer",
                    status,
                ));
            }
            session.bitstream = bs.bitstream_buffer;

            let (dev_ptr, pitch, registered) =
                Self::alloc_and_register_surface(rt, handle, codec, width, height)?;
            session.input_ptr = dev_ptr;
            session.input_pitch = pitch;
            session.registered = registered;

            Ok(session)
        }

        fn alloc_and_register_surface(
            rt: &'static Runtime,
            handle: *mut c_void,
            codec: VideoCodec,
            width: u32,
            height: u32,
        ) -> Result<(CuDevicePtr, usize, *mut c_void), String> {
            let format = buffer_format_for(codec);
            let (alloc_w_bytes, alloc_rows) = if format == NV_ENC_BUFFER_FORMAT_ARGB {
                ((width as usize) * 4, height as usize)
            } else {
                // NV12: `height` luma rows followed by `height / 2` interleaved UV rows.
                (width as usize, (height as usize) + (height as usize) / 2)
            };
            let mut dev_ptr: CuDevicePtr = 0;
            let mut pitch: usize = 0;
            // SAFETY: Context is current; allocates pitched 2D device memory.
            let cu_res = unsafe {
                (rt.cuda.cu_mem_alloc_pitch)(
                    &mut dev_ptr,
                    &mut pitch,
                    alloc_w_bytes,
                    alloc_rows,
                    16,
                )
            };
            if cu_res != CUDA_SUCCESS || dev_ptr == 0 || pitch == 0 {
                return Err(format!("cuMemAllocPitch_v2 failed (CUresult {cu_res})"));
            }

            let mut reg: NvEncRegisterResource = zeroed();
            reg.version = NV_ENC_REGISTER_RESOURCE_VER;
            reg.resource_type = NV_ENC_INPUT_RESOURCE_TYPE_CUDADEVICEPTR;
            reg.width = width;
            reg.height = height;
            reg.pitch = pitch as u32;
            reg.resource_to_register = (dev_ptr as usize) as *mut c_void;
            reg.buffer_format = format;
            reg.buffer_usage = NV_ENC_INPUT_IMAGE;
            let reg_fn = rt.nvenc.fns.nv_enc_register_resource.unwrap();
            // SAFETY: Valid session and CUDA device pointer of size `pitch * alloc_rows`.
            let status = unsafe { reg_fn(handle, &mut reg) };
            if status != NV_ENC_SUCCESS || reg.registered_resource.is_null() {
                // SAFETY: Free newly allocated CUDA surface on registration failure.
                unsafe {
                    let _ = (rt.cuda.cu_mem_free)(dev_ptr);
                }
                return Err(nvenc_error(&rt.nvenc, handle, "RegisterResource", status));
            }
            Ok((dev_ptr, pitch, reg.registered_resource))
        }

        fn refresh_sequence_header(&mut self) {
            self._sequence_header.clear();
            if let Some(seq_fn) = self.rt.nvenc.fns.nv_enc_get_sequence_params {
                let mut seq_buf = vec![0u8; 1024];
                let mut out_size = 0u32;
                let mut payload: NvEncSequenceParamPayload = zeroed();
                payload.version = NV_ENC_SEQUENCE_PARAM_PAYLOAD_VER;
                payload.in_buffer_size = seq_buf.len() as u32;
                payload.spspps_buffer = seq_buf.as_mut_ptr().cast();
                payload.out_spspps_payload_size = &mut out_size;
                // SAFETY: Valid initialized session and writable `seq_buf`.
                if unsafe { seq_fn(self.handle, &mut payload) } == NV_ENC_SUCCESS
                    && out_size > 0
                    && (out_size as usize) <= seq_buf.len()
                {
                    seq_buf.truncate(out_size as usize);
                    self._sequence_header = seq_buf;
                }
            }
        }

        fn can_drc(&self, width: u32, height: u32) -> bool {
            self.supports_drc
                && width >= 2
                && height >= 2
                && width <= self.max_width
                && height <= self.max_height
        }

        fn reconfigure_resolution(
            &mut self,
            width: u32,
            height: u32,
            rate: Rate,
        ) -> Result<(), String> {
            if !self.can_drc(width, height) {
                return Err("NVENC DRC bounds exceeded".into());
            }
            let _guard = CtxGuard::push(&self.rt.cuda, self.ctx)?;
            let (new_ptr, new_pitch, new_reg) =
                Self::alloc_and_register_surface(self.rt, self.handle, self.codec, width, height)?;

            let prev_init = self.init_params;
            let prev_cfg = *self.encode_config;
            let prev_rate = self.rate;

            self.init_params.encode_width = width;
            self.init_params.encode_height = height;
            self.init_params.dar_width = width;
            self.init_params.dar_height = height;
            self.init_params.frame_rate_num = rate.fps.max(1);
            self.init_params.frame_rate_den = 1;
            apply_rc_params(&mut self.encode_config.rc_params, self.codec, rate);
            if !self.low_delay_kf_scale_supported {
                self.encode_config.rc_params.low_delay_key_frame_scale &= !0xFF;
            }
            self.init_params.encode_config = self.encode_config.as_mut();

            let mut reconf: NvEncReconfigureParams = zeroed();
            reconf.version = NV_ENC_RECONFIGURE_PARAMS_VER;
            reconf.re_init_encode_params = self.init_params;
            reconf.re_init_encode_params.encode_config = self.encode_config.as_mut();
            reconf.flags = RECONF_FLAG_RESET_ENCODER | RECONF_FLAG_FORCE_IDR;

            let reconf_fn = self.rt.nvenc.fns.nv_enc_reconfigure_encoder.unwrap();
            // SAFETY: Valid session handle and versioned DRC reconfigure struct.
            let mut status = unsafe { reconf_fn(self.handle, &mut reconf) };
            if status != NV_ENC_SUCCESS
                && (self.encode_config.rc_params.low_delay_key_frame_scale & 0xFF) != 0
            {
                self.encode_config.rc_params.low_delay_key_frame_scale &= !0xFF;
                reconf.re_init_encode_params = self.init_params;
                reconf.re_init_encode_params.encode_config = self.encode_config.as_mut();
                // SAFETY: Valid session handle and versioned DRC reconfigure struct without kf scale.
                status = unsafe { reconf_fn(self.handle, &mut reconf) };
                if status == NV_ENC_SUCCESS {
                    self.low_delay_kf_scale_supported = false;
                }
            }
            if status != NV_ENC_SUCCESS {
                self.init_params = prev_init;
                *self.encode_config = prev_cfg;
                self.init_params.encode_config = self.encode_config.as_mut();
                self.rate = prev_rate;
                // SAFETY: Release newly created surface on DRC failure.
                unsafe {
                    if let Some(f) = self.rt.nvenc.fns.nv_enc_unregister_resource {
                        let _ = f(self.handle, new_reg);
                    }
                    let _ = (self.rt.cuda.cu_mem_free)(new_ptr);
                }
                return Err(nvenc_error(
                    &self.rt.nvenc,
                    self.handle,
                    "ReconfigureResolution",
                    status,
                ));
            }

            let old_reg = self.registered;
            let old_ptr = self.input_ptr;
            self.registered = new_reg;
            self.input_ptr = new_ptr;
            self.input_pitch = new_pitch;
            self.width = width;
            self.height = height;
            self.rate = rate;
            self.ref_ring.clear();
            // SAFETY: Unregister and free old surface now replaced by the DRC surface.
            unsafe {
                if !old_reg.is_null() {
                    if let Some(f) = self.rt.nvenc.fns.nv_enc_unregister_resource {
                        let _ = f(self.handle, old_reg);
                    }
                }
                if old_ptr != 0 {
                    let _ = (self.rt.cuda.cu_mem_free)(old_ptr);
                }
            }
            self.refresh_sequence_header();
            Ok(())
        }

        fn reconfigure(&mut self, rate: Rate) -> Result<(), String> {
            if rate == self.rate {
                return Ok(());
            }
            let _guard = CtxGuard::push(&self.rt.cuda, self.ctx)?;
            let prev_init = self.init_params;
            let prev_cfg = *self.encode_config;
            let prev_rate = self.rate;

            self.init_params.frame_rate_num = rate.fps.max(1);
            self.init_params.frame_rate_den = 1;
            apply_rc_params(&mut self.encode_config.rc_params, self.codec, rate);
            if !self.low_delay_kf_scale_supported {
                self.encode_config.rc_params.low_delay_key_frame_scale &= !0xFF;
            }
            self.init_params.encode_config = self.encode_config.as_mut();

            let mut reconf: NvEncReconfigureParams = zeroed();
            reconf.version = NV_ENC_RECONFIGURE_PARAMS_VER;
            reconf.re_init_encode_params = self.init_params;
            reconf.re_init_encode_params.encode_config = self.encode_config.as_mut();

            let reconf_fn = self.rt.nvenc.fns.nv_enc_reconfigure_encoder.unwrap();
            // SAFETY: Valid session handle and versioned reconfigure struct.
            let mut status = unsafe { reconf_fn(self.handle, &mut reconf) };
            if status != NV_ENC_SUCCESS
                && (self.encode_config.rc_params.low_delay_key_frame_scale & 0xFF) != 0
            {
                self.encode_config.rc_params.low_delay_key_frame_scale &= !0xFF;
                reconf.re_init_encode_params = self.init_params;
                reconf.re_init_encode_params.encode_config = self.encode_config.as_mut();
                // SAFETY: Valid session handle and versioned reconfigure struct without kf scale.
                status = unsafe { reconf_fn(self.handle, &mut reconf) };
                if status == NV_ENC_SUCCESS {
                    self.low_delay_kf_scale_supported = false;
                }
            }
            if status != NV_ENC_SUCCESS {
                self.init_params = prev_init;
                *self.encode_config = prev_cfg;
                self.init_params.encode_config = self.encode_config.as_mut();
                self.rate = prev_rate;
                return Err(nvenc_error(
                    &self.rt.nvenc,
                    self.handle,
                    "ReconfigureEncoder",
                    status,
                ));
            }
            self.rate = rate;
            Ok(())
        }

        fn invalidate_after(&mut self, acked_capture_us: i64) -> bool {
            if !self.supports_rpi || self.ref_ring.is_empty() {
                return false;
            }
            let Some(inv_fn) = self.rt.nvenc.fns.nv_enc_invalidate_ref_frames else {
                return false;
            };
            let Ok(_guard) = CtxGuard::push(&self.rt.cuda, self.ctx) else {
                return false;
            };
            let handle = self.handle;
            self.ref_ring
                .invalidate_after(acked_capture_us, |nvenc_ts| {
                    // SAFETY: Valid initialized NVENC session with active CUDA context.
                    unsafe { inv_fn(handle, nvenc_ts) }
                })
        }

        fn encode(
            &mut self,
            picture: &Picture,
            force_key: bool,
            nv12_scratch: &mut Vec<u8>,
        ) -> Result<Coded, String> {
            let _guard = CtxGuard::push(&self.rt.cuda, self.ctx)?;
            let mut copy: CudaMemcpy2d = zeroed();
            copy.src_memory_type = CU_MEMORYTYPE_HOST;
            copy.dst_memory_type = CU_MEMORYTYPE_DEVICE;
            copy.dst_device = self.input_ptr;
            copy.dst_pitch = self.input_pitch;

            if buffer_format_for(self.codec) == NV_ENC_BUFFER_FORMAT_ARGB {
                let src_stride = (picture.width as usize)
                    .checked_mul(4)
                    .ok_or_else(|| "BGRA stride overflow".to_owned())?;
                let row_bytes = (self.width as usize)
                    .checked_mul(4)
                    .ok_or_else(|| "NVENC row size overflow".to_owned())?;
                let min_bytes = src_stride
                    .checked_mul(self.height as usize)
                    .ok_or_else(|| "BGRA buffer size overflow".to_owned())?;
                if picture.bgra.len() < min_bytes {
                    return Err("BGRA buffer is shorter than NVENC frame height".into());
                }
                copy.src_host = picture.bgra.as_ptr().cast();
                copy.src_pitch = src_stride;
                copy.width_in_bytes = row_bytes;
                copy.height = self.height as usize;
            } else {
                let (w, h) =
                    bgra_to_nv12_bt709(&picture.bgra, picture.width, picture.height, nv12_scratch)?;
                debug_assert_eq!((w, h), (self.width, self.height));
                copy.src_host = nv12_scratch.as_ptr().cast();
                copy.src_pitch = self.width as usize;
                copy.width_in_bytes = self.width as usize;
                copy.height = (self.height as usize) + (self.height as usize) / 2;
            }

            // SAFETY: Host buffer and pitched CUDA allocation both cover `width_in_bytes * height`.
            let cu_res = unsafe { (self.rt.cuda.cu_memcpy_2d)(&copy) };
            if cu_res != CUDA_SUCCESS {
                return Err(format!("cuMemcpy2D_v2 failed (CUresult {cu_res})"));
            }

            let mut map: NvEncMapInputResource = zeroed();
            map.version = NV_ENC_MAP_INPUT_RESOURCE_VER;
            map.registered_resource = self.registered;
            let map_fn = self.rt.nvenc.fns.nv_enc_map_input_resource.unwrap();
            let unmap_fn = self.rt.nvenc.fns.nv_enc_unmap_input_resource.unwrap();
            // SAFETY: Valid registered CUDA resource.
            let status = unsafe { map_fn(self.handle, &mut map) };
            if status != NV_ENC_SUCCESS || map.mapped_resource.is_null() {
                return Err(nvenc_error(
                    &self.rt.nvenc,
                    self.handle,
                    "MapInputResource",
                    status,
                ));
            }
            let mapped = map.mapped_resource;

            let mut pic: NvEncPicParams = zeroed();
            pic.version = NV_ENC_PIC_PARAMS_VER;
            pic.input_width = self.width;
            pic.input_height = self.height;
            pic.input_pitch = self.input_pitch as u32;
            pic.input_buffer = mapped;
            pic.output_bitstream = self.bitstream;
            pic.buffer_fmt = map.mapped_buffer_fmt;
            pic.picture_struct = NV_ENC_PIC_STRUCT_FRAME;
            pic.frame_idx = self.frame_idx;
            self.frame_idx = self.frame_idx.wrapping_add(1);
            let nvenc_ts = self.next_nvenc_ts;
            self.next_nvenc_ts = self.next_nvenc_ts.wrapping_add(1).max(1);
            pic.input_time_stamp = nvenc_ts;
            pic.input_duration = 1_000_000 / u64::from(self.rate.fps.max(1));
            if force_key {
                if self.codec == VideoCodec::Av1 {
                    pic.encode_pic_flags = NV_ENC_PIC_FLAG_FORCEINTRA
                        | NV_ENC_PIC_FLAG_FORCEIDR
                        | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS;
                } else {
                    pic.encode_pic_flags = NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS;
                }
            }

            let enc_fn = self.rt.nvenc.fns.nv_enc_encode_picture.unwrap();
            // SAFETY: Mapped input buffer and allocated bitstream buffer belong to `self.handle`.
            let status = unsafe { enc_fn(self.handle, &mut pic) };
            if status != NV_ENC_SUCCESS {
                // SAFETY: Paired with `nv_enc_map_input_resource`.
                unsafe {
                    let _ = unmap_fn(self.handle, mapped);
                }
                return Err(nvenc_error(
                    &self.rt.nvenc,
                    self.handle,
                    "EncodePicture",
                    status,
                ));
            }

            let mut lock: NvEncLockBitstream = zeroed();
            lock.version = NV_ENC_LOCK_BITSTREAM_VER;
            lock.output_bitstream = self.bitstream;
            let lock_fn = self.rt.nvenc.fns.nv_enc_lock_bitstream.unwrap();
            let unlock_fn = self.rt.nvenc.fns.nv_enc_unlock_bitstream.unwrap();
            // SAFETY: Valid bitstream buffer encoded synchronously above.
            let status = unsafe { lock_fn(self.handle, &mut lock) };
            if status != NV_ENC_SUCCESS {
                // SAFETY: Paired with `nv_enc_map_input_resource`.
                unsafe {
                    let _ = unmap_fn(self.handle, mapped);
                }
                return Err(nvenc_error(
                    &self.rt.nvenc,
                    self.handle,
                    "LockBitstream",
                    status,
                ));
            }

            if lock.bitstream_buffer_ptr.is_null() || lock.bitstream_size_in_bytes == 0 {
                // SAFETY: Paired with `lock_bitstream` and `map_input_resource`.
                unsafe {
                    let _ = unlock_fn(self.handle, self.bitstream);
                    let _ = unmap_fn(self.handle, mapped);
                }
                return Err("NVENC returned an empty bitstream".into());
            }
            // SAFETY: Locked bitstream buffer holds `bitstream_size_in_bytes` valid bytes until
            // `nv_enc_unlock_bitstream`.
            let bytes = unsafe {
                std::slice::from_raw_parts(
                    lock.bitstream_buffer_ptr.cast::<u8>(),
                    lock.bitstream_size_in_bytes as usize,
                )
                .to_vec()
            };
            // Only true IDR frames reset the DPB and carry parameter sets (SPS/PPS/VPS); non-IDR
            // `NV_ENC_PIC_TYPE_I` frames must not be marked `key = true` or wipe `ref_ring`.
            let is_key = lock.picture_type == NV_ENC_PIC_TYPE_IDR;
            let is_recovery = self.ref_ring.record(picture.capture_us, nvenc_ts, is_key);

            // SAFETY: Paired with `lock_bitstream` and `map_input_resource`.
            unsafe {
                let _ = unlock_fn(self.handle, self.bitstream);
                let _ = unmap_fn(self.handle, mapped);
            }

            Ok(Coded {
                data: bytes,
                key: is_key,
                recovery: is_recovery,
                width: self.width,
                height: self.height,
            })
        }
    }

    impl Drop for NvencSession {
        fn drop(&mut self) {
            let _guard = CtxGuard::push(&self.rt.cuda, self.ctx).ok();
            if !self.handle.is_null() {
                if !self.registered.is_null() {
                    if let Some(f) = self.rt.nvenc.fns.nv_enc_unregister_resource {
                        // SAFETY: Resource registered on `self.handle`.
                        unsafe {
                            let _ = f(self.handle, self.registered);
                        }
                    }
                    self.registered = ptr::null_mut();
                }
                if !self.bitstream.is_null() {
                    if let Some(f) = self.rt.nvenc.fns.nv_enc_destroy_bitstream_buffer {
                        // SAFETY: Bitstream buffer allocated on `self.handle`.
                        unsafe {
                            let _ = f(self.handle, self.bitstream);
                        }
                    }
                    self.bitstream = ptr::null_mut();
                }
                if let Some(f) = self.rt.nvenc.fns.nv_enc_destroy_encoder {
                    // SAFETY: Session opened on `self.handle`.
                    unsafe {
                        let _ = f(self.handle);
                    }
                }
                self.handle = ptr::null_mut();
            }
            if self.input_ptr != 0 {
                // SAFETY: Pitched CUDA buffer allocated in `self.ctx`.
                unsafe {
                    let _ = (self.rt.cuda.cu_mem_free)(self.input_ptr);
                }
                self.input_ptr = 0;
            }
        }
    }

    /// A Linux host session's NVIDIA NVENC coder implementing [`PictureCoder`].
    pub(crate) struct NvencCoder {
        rt: &'static Runtime,
        dev: CuDevice,
        ctx: CuContext,
        supported: Vec<VideoCodec>,
        active_codec: VideoCodec,
        session: Option<NvencSession>,
        max_width: u32,
        max_height: u32,
        nv12_scratch: Vec<u8>,
    }

    // SAFETY: `NvencCoder` is accessed strictly through `&mut self` on the encoder worker thread,
    // and every CUDA/NVENC call pushes/pops `ctx` for the duration of the call.
    unsafe impl Send for NvencCoder {}

    impl NvencCoder {
        pub(crate) fn open(supported: Vec<VideoCodec>) -> Result<Self, String> {
            if supported.is_empty() {
                return Err("NVIDIA NVENC reported no supported codecs".into());
            }
            let rt = get()?;
            let (dev, ctx) = retain_primary_ctx(&rt.cuda)?;
            let active_codec = if supported.contains(&VideoCodec::H264) {
                VideoCodec::H264
            } else {
                supported[0]
            };
            Ok(Self {
                rt,
                dev,
                ctx,
                supported,
                active_codec,
                session: None,
                max_width: 0,
                max_height: 0,
                nv12_scratch: Vec::new(),
            })
        }

        pub(crate) fn describe(&self) -> String {
            let names: Vec<&str> = self.supported.iter().map(|c| c.name()).collect();
            format!("NVIDIA NVENC ({})", names.join(", "))
        }
    }

    impl Drop for NvencCoder {
        fn drop(&mut self) {
            // Destroy any open NVENC session before releasing the CUDA primary context.
            self.session = None;
            // SAFETY: Paired with `retain_primary_ctx` in `NvencCoder::open`.
            unsafe {
                let _ = (self.rt.cuda.cu_device_primary_ctx_release)(self.dev);
            }
        }
    }

    impl PictureCoder for NvencCoder {
        fn set_codec(&mut self, codec: VideoCodec) -> bool {
            if !self.supported.contains(&codec) {
                return false;
            }
            if self.active_codec != codec {
                self.active_codec = codec;
                self.session = None;
            }
            true
        }

        fn invalidate_after(&mut self, acked_capture_us: i64) -> bool {
            self.session
                .as_mut()
                .is_some_and(|session| session.invalidate_after(acked_capture_us))
        }

        fn code(&mut self, picture: &Picture, key: bool, rate: Rate) -> Result<Coded, String> {
            let width = picture.width & !1;
            let height = picture.height & !1;
            if width < 2 || height < 2 {
                return Err("picture under 2x2 cannot be encoded by NVENC".into());
            }
            self.max_width = self.max_width.max(width);
            self.max_height = self.max_height.max(height);

            let same_codec = self
                .session
                .as_ref()
                .is_some_and(|s| s.codec == self.active_codec);
            let same_size = self
                .session
                .as_ref()
                .is_some_and(|s| s.width == width && s.height == height);

            let force_key = if same_codec && same_size {
                if let Some(session) = self.session.as_mut() {
                    session.reconfigure(rate)?;
                }
                key
            } else if same_codec
                && self
                    .session
                    .as_ref()
                    .is_some_and(|s| s.can_drc(width, height))
            {
                // Dynamic Resolution Change (DRC): resize in place via nvEncReconfigureEncoder
                // without tearing down the session; fall back to reopen if driver refuses.
                let drc_ok = self
                    .session
                    .as_mut()
                    .expect("NVENC session open")
                    .reconfigure_resolution(width, height, rate)
                    .is_ok();
                if !drc_ok {
                    self.session = None;
                    let session = NvencSession::open(
                        self.rt,
                        self.ctx,
                        self.active_codec,
                        (width, height),
                        (self.max_width, self.max_height),
                        rate,
                    )?;
                    self.session = Some(session);
                }
                true
            } else {
                self.session = None;
                let session = NvencSession::open(
                    self.rt,
                    self.ctx,
                    self.active_codec,
                    (width, height),
                    (self.max_width, self.max_height),
                    rate,
                )?;
                self.session = Some(session);
                true
            };

            let session = self.session.as_mut().expect("NVENC session opened");
            let coded = session.encode(picture, force_key, &mut self.nv12_scratch);
            if coded.is_err() {
                // Drop a failed session so a subsequent restart opens a clean one.
                self.session = None;
            }
            coded
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) use runtime::NvencCoder;

/// Probes NVIDIA NVENC codecs on this machine once per process, returning an explanatory error
/// string when `libcuda.so.1`, `libnvidia-encode.so.1`, or a CUDA GPU is unavailable.
pub(super) fn probe_detail() -> Result<Vec<VideoCodec>, String> {
    static PROBED: std::sync::OnceLock<Result<Vec<VideoCodec>, String>> =
        std::sync::OnceLock::new();
    PROBED
        .get_or_init(|| {
            #[cfg(target_os = "linux")]
            {
                runtime::probe_detail()
            }
            #[cfg(not(target_os = "linux"))]
            {
                Err("Linux NVENC requires Linux".into())
            }
        })
        .clone()
}

/// Probes available NVIDIA NVENC codecs (`H264`, `Hevc`, `Av1`, `Hevc444`).
/// Returns an empty `Vec` safely when `libcuda.so.1` or `libnvidia-encode.so.1` is absent or no
/// CUDA device is available.
pub(crate) fn probe_codecs() -> Vec<VideoCodec> {
    probe_detail().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{align_of, offset_of, size_of};

    /// Verifies every `#[repr(C)]` NVENC SDK 12.0 and CUDA Driver API struct layout and version
    /// constant matches the 64-bit LP64 C ABI.
    #[test]
    fn nvenc_struct_sizes_alignment_and_versions_match_lp64_abi() {
        assert_eq!(NVENCAPI_VERSION, 12);
        assert_eq!(NV_ENCODE_API_FUNCTION_LIST_VER, 0x7002_000c);
        assert_eq!(NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER, 0x7001_000c);
        assert_eq!(NV_ENC_CAPS_PARAM_VER, 0x7001_000c);
        assert_eq!(NV_ENC_PRESET_CONFIG_VER, 0xf004_000c);
        assert_eq!(NV_ENC_CONFIG_VER, 0xf008_000c);
        assert_eq!(NV_ENC_RC_PARAMS_VER, 0x7001_000c);
        assert_eq!(NV_ENC_INITIALIZE_PARAMS_VER, 0xf005_000c);
        assert_eq!(NV_ENC_RECONFIGURE_PARAMS_VER, 0xf001_000c);
        assert_eq!(NV_ENC_CREATE_BITSTREAM_BUFFER_VER, 0x7001_000c);
        assert_eq!(NV_ENC_REGISTER_RESOURCE_VER, 0x7004_000c);
        assert_eq!(NV_ENC_MAP_INPUT_RESOURCE_VER, 0x7004_000c);
        assert_eq!(NV_ENC_PIC_PARAMS_VER, 0xf004_000c);
        assert_eq!(NV_ENC_LOCK_BITSTREAM_VER, 0xf001_000c);
        assert_eq!(NV_ENC_SEQUENCE_PARAM_PAYLOAD_VER, 0x7001_000c);

        assert_eq!(size_of::<Guid>(), 16);
        assert_eq!(align_of::<Guid>(), 4);
        assert_eq!(size_of::<NvEncQp>(), 12);
        assert_eq!(size_of::<NvEncRcParams>(), 128);
        assert_eq!(size_of::<NvEncConfigVuiParameters>(), 112);
        assert_eq!(size_of::<NvEncConfigH264>(), 1792);
        assert_eq!(size_of::<NvEncConfigHevc>(), 1560);
        assert_eq!(size_of::<NvEncConfigAv1>(), 1552);
        assert_eq!(size_of::<NvEncCodecConfig>(), 1792);
        assert_eq!(size_of::<NvEncConfig>(), 3584);
        assert_eq!(size_of::<NvEncInitializeParams>(), 1808);
        assert_eq!(size_of::<NvEncReconfigureParams>(), 1824);
        assert_eq!(size_of::<NvEncOpenEncodeSessionExParams>(), 1552);
        assert_eq!(size_of::<NvEncCapsParam>(), 256);
        assert_eq!(size_of::<NvEncPresetConfig>(), 5128);
        assert_eq!(size_of::<NvEncCreateBitstreamBuffer>(), 776);
        assert_eq!(size_of::<NvEncRegisterResource>(), 1536);
        assert_eq!(size_of::<NvEncMapInputResource>(), 1544);
        assert_eq!(size_of::<NvEncPicParams>(), 3344);
        assert_eq!(size_of::<NvEncLockBitstream>(), 1528);
        assert_eq!(size_of::<NvEncSequenceParamPayload>(), 1544);
        assert_eq!(size_of::<NvEncodeApiFunctionList>(), 2560);
        assert_eq!(size_of::<CudaMemcpy2d>(), 128);

        assert_eq!(offset_of!(NvEncConfig, rc_params), 40);
        assert_eq!(offset_of!(NvEncConfig, encode_codec_config), 168);
        assert_eq!(offset_of!(NvEncInitializeParams, encode_config), 88);
        assert_eq!(offset_of!(NvEncInitializeParams, tuning_info), 136);
        assert_eq!(offset_of!(NvEncPicParams, input_buffer), 40);
        assert_eq!(offset_of!(NvEncPicParams, codec_pic_params), 80);
        assert_eq!(offset_of!(NvEncLockBitstream, bitstream_buffer_ptr), 56);
        assert_eq!(
            offset_of!(NvEncodeApiFunctionList, nv_enc_open_encode_session_ex),
            8 + 29 * 8
        );
        assert_eq!(
            offset_of!(NvEncodeApiFunctionList, nv_enc_get_encode_preset_config_ex),
            8 + 39 * 8
        );
        assert_eq!(offset_of!(CudaMemcpy2d, src_host), 24);
        assert_eq!(offset_of!(CudaMemcpy2d, dst_device), 88);
        assert_eq!(offset_of!(CudaMemcpy2d, width_in_bytes), 112);
    }

    /// Published ITU-R BT.709-6 limited-range primaries, 2x2 chroma averaging, and odd-edge crop.
    #[test]
    fn bgra_to_nv12_bt709_matches_published_video_range_values_and_crops_odd_edges() {
        let cases: [([u8; 4], [u8; 3]); 5] = [
            ([0, 0, 255, 255], [63, 102, 240]),      // red
            ([0, 255, 0, 255], [173, 42, 26]),       // green
            ([255, 0, 0, 255], [32, 240, 118]),      // blue
            ([255, 255, 255, 255], [235, 128, 128]), // white
            ([0, 0, 0, 255], [16, 128, 128]),        // black
        ];
        let mut out = Vec::new();
        for (bgra_px, [y, cb, cr]) in cases {
            let src = bgra_px.repeat(4 * 2);
            let (w, h) = bgra_to_nv12_bt709(&src, 4, 2, &mut out).unwrap();
            assert_eq!((w, h), (4, 2));
            assert_eq!(out.len(), 12);
            assert_eq!(&out[..8], &[y; 8], "luma for {bgra_px:?}");
            assert_eq!(&out[8..12], &[cb, cr, cb, cr], "chroma for {bgra_px:?}");
        }

        // Odd 3x3 input (red in top-left 2x2, green in cropped right/bottom border) crops to 2x2.
        let red = [0, 0, 255, 255];
        let green = [0, 255, 0, 255];
        let mut odd = Vec::new();
        for row in 0..3 {
            for col in 0..3 {
                odd.extend_from_slice(if row < 2 && col < 2 { &red } else { &green });
            }
        }
        let (w, h) = bgra_to_nv12_bt709(&odd, 3, 3, &mut out).unwrap();
        assert_eq!((w, h), (2, 2));
        assert_eq!(out, vec![63, 63, 63, 63, 102, 240]);

        // Under 2x2 is refused cleanly.
        assert!(bgra_to_nv12_bt709(&[0; 12], 1, 3, &mut out).is_err());
    }

    /// Verifies rate-control and codec-config bitfields (including AV1 5x QP scaling and HEVC 4:4:4).
    #[test]
    fn rc_and_codec_bitfields_configure_ull_cbr_and_hevc444_correctly() {
        let mut rc: NvEncRcParams = zeroed();
        apply_rc_params(
            &mut rc,
            VideoCodec::Av1,
            Rate {
                bitrate_bps: 12_000_000,
                fps: 60,
                max_qp: 36,
            },
        );
        assert_eq!(rc.rate_control_mode, NV_ENC_PARAMS_RC_CBR);
        assert_eq!(rc.vbv_buffer_size, 3_000_000);
        assert_eq!(rc.vbv_initial_delay, 3_000_000);
        assert_eq!(rc.low_delay_key_frame_scale & 0xFF, 0);
        assert_eq!(rc.max_qp.qp_inter_p, 180, "AV1 QP is 5x H.264/HEVC scale");
        assert_eq!(rc.flags & RC_FLAG_ENABLE_MAX_QP, RC_FLAG_ENABLE_MAX_QP);
        assert_eq!(rc.flags & RC_FLAG_ZERO_REORDER_DELAY, 0);

        // Below 2 Mbps, keep enableMaxQP active at protective floor (QP 48 for H.264/HEVC,
        // qindex 235 for AV1) matching Windows NVENC, with tight 2-frame low-latency VBV.
        apply_rc_params(
            &mut rc,
            VideoCodec::H264,
            Rate {
                bitrate_bps: 1_500_000,
                fps: 60,
                max_qp: 44,
            },
        );
        // 2 frames at 1.5 Mbps / 60 fps = 50_000 bits -> floored to MIN_VBV_BITS (64_000).
        assert_eq!(rc.vbv_buffer_size, MIN_VBV_BITS);
        assert_eq!(rc.vbv_initial_delay, MIN_VBV_BITS);
        assert_eq!(rc.low_delay_key_frame_scale & 0xFF, 2);
        assert_eq!(rc.flags & RC_FLAG_ENABLE_MAX_QP, RC_FLAG_ENABLE_MAX_QP);
        assert_eq!(
            (
                rc.max_qp.qp_inter_p,
                rc.max_qp.qp_inter_b,
                rc.max_qp.qp_intra
            ),
            (48, 48, 48)
        );
        assert_eq!(
            rc.flags & RC_FLAG_ZERO_REORDER_DELAY,
            RC_FLAG_ZERO_REORDER_DELAY
        );

        apply_rc_params(
            &mut rc,
            VideoCodec::Av1,
            Rate {
                bitrate_bps: 1_500_000,
                fps: 30,
                max_qp: 44,
            },
        );
        // 2 frames at 1.5 Mbps / 30 fps = 100_000 bits; AV1 keeps qindex capped at 235.
        assert_eq!(rc.vbv_buffer_size, 100_000);
        assert_eq!(rc.vbv_initial_delay, 100_000);
        assert_eq!(rc.low_delay_key_frame_scale & 0xFF, 0);
        assert_eq!(rc.flags & RC_FLAG_ENABLE_MAX_QP, RC_FLAG_ENABLE_MAX_QP);
        assert_eq!(rc.max_qp.qp_inter_p, 235);

        apply_rc_params(
            &mut rc,
            VideoCodec::H264,
            Rate {
                bitrate_bps: 400_000,
                fps: 30,
                max_qp: 44,
            },
        );
        assert_eq!(rc.vbv_buffer_size, MIN_VBV_BITS);
        assert_eq!(rc.vbv_initial_delay, MIN_VBV_BITS);
        assert_eq!(rc.flags & RC_FLAG_ENABLE_MAX_QP, RC_FLAG_ENABLE_MAX_QP);
        assert_eq!(rc.max_qp.qp_inter_p, 48);

        // At 6 Mbps / 60 fps (constrained <12 Mbps): 2-frame VBV = 200_000 bits, caller QP 44 kept.
        apply_rc_params(
            &mut rc,
            VideoCodec::H264,
            Rate {
                bitrate_bps: 6_000_000,
                fps: 60,
                max_qp: 44,
            },
        );
        assert_eq!(rc.vbv_buffer_size, 200_000);
        assert_eq!(rc.vbv_initial_delay, 200_000);
        assert_eq!(rc.low_delay_key_frame_scale & 0xFF, 2);
        assert_eq!(rc.flags & RC_FLAG_ENABLE_MAX_QP, RC_FLAG_ENABLE_MAX_QP);
        assert_eq!(rc.max_qp.qp_inter_p, 44);

        let mut cfg: NvEncConfig = zeroed();
        configure_codec_params(
            &mut cfg,
            VideoCodec::Hevc444,
            60,
            13,
            CodecCaps {
                intra_refresh: true,
                ref_pic_invalidation: true,
                max_ltr_frames: 4,
            },
        );
        // SAFETY: Just populated `hevc_config`.
        let hevc = unsafe { &cfg.encode_codec_config.hevc_config };
        assert_eq!(
            (hevc.flags & HEVC_CHROMA_FORMAT_MASK) >> HEVC_CHROMA_FORMAT_SHIFT,
            3
        );
        assert_ne!(hevc.flags & HEVC_FLAG_REPEAT_SPSPPS, 0);
        // LTR+RPI takes precedence over GDR on HEVC because NVENC firmware rejects RPI when GDR is on.
        assert_eq!(hevc.flags & HEVC_FLAG_ENABLE_INTRA_REFRESH, 0);
        assert_ne!(hevc.flags & HEVC_FLAG_ENABLE_LTR, 0);
        assert_eq!(hevc.ltr_num_frames, 4);
        // Without RPI, HEVC falls back to GDR.
        configure_codec_params(
            &mut cfg,
            VideoCodec::Hevc,
            60,
            13,
            CodecCaps {
                intra_refresh: true,
                ref_pic_invalidation: false,
                max_ltr_frames: 0,
            },
        );
        // SAFETY: Just populated `hevc_config`.
        let hevc_gdr = unsafe { &cfg.encode_codec_config.hevc_config };
        assert_ne!(hevc_gdr.flags & HEVC_FLAG_ENABLE_INTRA_REFRESH, 0);
        assert_eq!(hevc_gdr.flags & HEVC_FLAG_ENABLE_LTR, 0);
        assert_eq!(
            buffer_format_for(VideoCodec::Hevc444),
            NV_ENC_BUFFER_FORMAT_ARGB
        );
        assert_eq!(
            buffer_format_for(VideoCodec::Hevc),
            NV_ENC_BUFFER_FORMAT_NV12
        );
    }

    /// `probe_codecs()` degrades cleanly to an empty Vec without panicking when CUDA/NVENC
    /// libraries are absent (or returns only valid codecs on machines with an NVIDIA GPU).
    #[test]
    fn probe_codecs_falls_back_safely_when_libraries_are_absent() {
        let codecs = probe_codecs();
        #[cfg(not(target_os = "linux"))]
        assert!(codecs.is_empty());
        #[cfg(target_os = "linux")]
        for codec in codecs {
            assert!(VideoCodec::ALL.contains(&codec));
        }
    }

    /// `RefRing` caps tracked refs to the 6-frame DPB, rejects idle-refresh capture_us aliasing,
    /// aborts without poisoning entries when `nvEncInvalidateRefFrames` fails, and keeps surviving
    /// refs valid on zero-delta repeat calls.
    #[test]
    fn ref_ring_caps_at_six_handles_aliasing_and_checks_invalidate_status() {
        let mut ring = RefRing::new();
        ring.record(100, 1, true);
        for i in 1..=5u64 {
            ring.record(100 + i as i64 * 16_000, 1 + i, false);
        }
        // 5 frames after acked frame 1: frame 1 is still in the 6-frame DPB.
        let mut invalidated = Vec::new();
        assert!(ring.invalidate_after(100, |ts| {
            invalidated.push(ts);
            NV_ENC_SUCCESS
        }));
        assert_eq!(invalidated, vec![2, 3, 4, 5, 6]);
        // Repeat call with surviving acked ref and zero remaining unacked frames still succeeds.
        invalidated.clear();
        assert!(ring.invalidate_after(100, |ts| {
            invalidated.push(ts);
            NV_ENC_SUCCESS
        }));
        assert!(invalidated.is_empty());

        // 6 frames lost after acked frame 10 -> frame 10 is evicted from the 6-frame DPB -> IDR.
        ring.record(1_000, 10, true);
        for i in 1..=6u64 {
            ring.record(1_000 + i as i64 * 16_000, 10 + i, false);
        }
        assert!(!ring.invalidate_after(1_000, |_| NV_ENC_SUCCESS));

        // Idle refresh sharing capture_us = 2_000 aliases the earlier frame at 2_000, invalidating
        // both so only earlier unaliased frame 1_000 survives.
        ring.record(1_000, 20, true);
        ring.record(2_000, 21, false);
        ring.record(2_000, 22, false);
        invalidated.clear();
        assert!(ring.invalidate_after(2_000, |ts| {
            invalidated.push(ts);
            NV_ENC_SUCCESS
        }));
        assert_eq!(invalidated, vec![21, 22]);

        // If nvEncInvalidateRefFrames returns an error on entry 32, abort with false and leave
        // entry 32 un-invalidated so the caller falls back to IDR rather than poisoning DPB state.
        ring.record(1_000, 30, true);
        ring.record(2_000, 31, false);
        ring.record(3_000, 32, false);
        assert!(!ring.invalidate_after(1_000, |ts| {
            if ts == 32 {
                NV_ENC_ERR_UNSUPPORTED_PARAM
            } else {
                NV_ENC_SUCCESS
            }
        }));
        // Entry 32 must still be un-invalidated (so a retry still sees it).
        invalidated.clear();
        assert!(ring.invalidate_after(1_000, |ts| {
            invalidated.push(ts);
            NV_ENC_SUCCESS
        }));
        assert_eq!(invalidated, vec![32]);
    }

    /// Invalidating after T1 after encoding T2 keeps `max_capture_us` monotonic at T2 so an idle
    /// recovery re-encoding T2 stays aliased and is invalidated on a late feedback for T2; and
    /// encoding a keyframe while `pending_recovery` is set always consumes it so the next normal
    /// P-frame is not falsely tagged `FLAG_RECOVERY`.
    #[test]
    fn ref_ring_keeps_max_capture_us_monotonic_and_consumes_pending_recovery_on_keyframe() {
        let mut ring = RefRing::new();
        assert!(ring.record(1_000, 40, true));
        assert!(!ring.record(2_000, 41, false));
        let mut invalidated = Vec::new();
        assert!(ring.invalidate_after(1_000, |ts| {
            invalidated.push(ts);
            NV_ENC_SUCCESS
        }));
        assert_eq!(invalidated, vec![41]);

        // Idle recovery re-encodes T2=2_000: gets recovery=true and must be marked aliased.
        assert!(ring.record(2_000, 42, false));
        assert!(!ring.record(3_000, 43, false));

        // Late feedback for T2=2_000 must still invalidate aliased recovery frame 42 (plus 43).
        invalidated.clear();
        assert!(ring.invalidate_after(2_000, |ts| {
            invalidated.push(ts);
            NV_ENC_SUCCESS
        }));
        assert_eq!(invalidated, vec![42, 43]);

        // A keyframe emitted while `pending_recovery` is true consumes the pending flag instead
        // of short-circuiting and leaking it onto the following normal P-frame.
        assert!(ring.record(4_000, 44, true));
        assert!(!ring.record(5_000, 45, false));
    }
}
