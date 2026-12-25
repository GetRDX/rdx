/*
 * Compile-time LP64 ABI layout parity check between `crates/rdx-vaapi/src/va/ffi.rs`
 * and the system `libva-dev` C headers.
 *
 * Run on Linux (LP64, e.g. x86_64 or aarch64) with:
 *   cc -std=c11 -Wall -Wextra -Werror -fsyntax-only crates/rdx-vaapi/abi/check_libva_layout.c
 *
 * Every sizeof/offsetof number here is also checked against Rust's `size_of` and
 * `offset_of!` in `crates/rdx-vaapi/src/va/ffi.rs` unit tests so the C check and
 * Rust definitions cannot drift apart.
 */

#include <stddef.h>
#include <stdint.h>
#include <va/va.h>
#include <va/va_dec_av1.h>
#include <va/va_dec_hevc.h>
#include <va/va_drmcommon.h>
#include <va/va_enc_av1.h>
#include <va/va_enc_h264.h>
#include <va/va_enc_hevc.h>
#include <va/va_vpp.h>

_Static_assert(sizeof(void *) == 8, "check_libva_layout.c targets LP64");

/* Core flags / buffer types relied on by rdx-vaapi */
_Static_assert(VAIQMatrixBufferType == 1, "VAIQMatrixBufferType");
_Static_assert(VAEncPackedHeaderSequence == 1, "VAEncPackedHeaderSequence");
_Static_assert(VAEncPackedHeaderPicture == 2, "VAEncPackedHeaderPicture");
_Static_assert(VA_PICTURE_HEVC_INVALID == 0x1, "VA_PICTURE_HEVC_INVALID");
_Static_assert(VA_PICTURE_HEVC_RPS_ST_CURR_BEFORE == 0x10, "VA_PICTURE_HEVC_RPS_ST_CURR_BEFORE");
_Static_assert(VA_PICTURE_HEVC_RPS_ST_CURR_AFTER == 0x20, "VA_PICTURE_HEVC_RPS_ST_CURR_AFTER");

/* Core VA-API, H.264, image, DRM PRIME 2, and VPP structs */
_Static_assert(sizeof(VAConfigAttrib) == 8, "sizeof VAConfigAttrib");
_Static_assert(sizeof(VAPictureH264) == 36, "sizeof VAPictureH264");
_Static_assert(sizeof(VAEncSequenceParameterBufferH264) == 1132, "sizeof VAEncSequenceParameterBufferH264");
_Static_assert(sizeof(VAEncPictureParameterBufferH264) == 648, "sizeof VAEncPictureParameterBufferH264");
_Static_assert(offsetof(VAEncPictureParameterBufferH264, coded_buf) == 612, "offsetof VAEncPictureParameterBufferH264.coded_buf");
_Static_assert(offsetof(VAEncPictureParameterBufferH264, frame_num) == 620, "offsetof VAEncPictureParameterBufferH264.frame_num");
_Static_assert(offsetof(VAEncPictureParameterBufferH264, pic_fields) == 628, "offsetof VAEncPictureParameterBufferH264.pic_fields");
_Static_assert(offsetof(VAEncPictureParameterBufferH264, va_reserved) == 632, "offsetof VAEncPictureParameterBufferH264.va_reserved");
_Static_assert(sizeof(VAEncSliceParameterBufferH264) == 3140, "sizeof VAEncSliceParameterBufferH264");
_Static_assert(sizeof(VAEncPackedHeaderParameterBuffer) == 28, "sizeof VAEncPackedHeaderParameterBuffer");
_Static_assert(sizeof(VAEncMiscParameterRateControl) == 60, "sizeof VAEncMiscParameterRateControl");
_Static_assert(sizeof(VAEncMiscParameterFrameRate) == 24, "sizeof VAEncMiscParameterFrameRate");
_Static_assert(sizeof(VAEncMiscParameterHRD) == 24, "sizeof VAEncMiscParameterHRD");
_Static_assert(sizeof(VACodedBufferSegment) == 48, "sizeof VACodedBufferSegment");
_Static_assert(sizeof(VAPictureParameterBufferH264) == 672, "sizeof VAPictureParameterBufferH264");
_Static_assert(offsetof(VAPictureParameterBufferH264, seq_fields) == 620, "offsetof VAPictureParameterBufferH264.seq_fields");
_Static_assert(offsetof(VAPictureParameterBufferH264, pic_fields) == 632, "offsetof VAPictureParameterBufferH264.pic_fields");
_Static_assert(offsetof(VAPictureParameterBufferH264, frame_num) == 636, "offsetof VAPictureParameterBufferH264.frame_num");
_Static_assert(offsetof(VAPictureParameterBufferH264, va_reserved) == 640, "offsetof VAPictureParameterBufferH264.va_reserved");
_Static_assert(sizeof(VAIQMatrixBufferH264) == 240, "sizeof VAIQMatrixBufferH264");
_Static_assert(sizeof(VASliceParameterBufferH264) == 3128, "sizeof VASliceParameterBufferH264");
_Static_assert(sizeof(VAImageFormat) == 48, "sizeof VAImageFormat");
_Static_assert(sizeof(VAImage) == 120, "sizeof VAImage");
_Static_assert(sizeof(VADRMPRIMESurfaceDescriptor) == 312, "sizeof VADRMPRIMESurfaceDescriptor");
_Static_assert(offsetof(VADRMPRIMESurfaceDescriptor, fourcc) == 0, "offsetof VADRMPRIMESurfaceDescriptor.fourcc");
_Static_assert(offsetof(VADRMPRIMESurfaceDescriptor, width) == 4, "offsetof VADRMPRIMESurfaceDescriptor.width");
_Static_assert(offsetof(VADRMPRIMESurfaceDescriptor, height) == 8, "offsetof VADRMPRIMESurfaceDescriptor.height");
_Static_assert(offsetof(VADRMPRIMESurfaceDescriptor, num_objects) == 12, "offsetof VADRMPRIMESurfaceDescriptor.num_objects");
_Static_assert(offsetof(VADRMPRIMESurfaceDescriptor, objects) == 16, "offsetof VADRMPRIMESurfaceDescriptor.objects");
_Static_assert(offsetof(VADRMPRIMESurfaceDescriptor, num_layers) == 80, "offsetof VADRMPRIMESurfaceDescriptor.num_layers");
_Static_assert(offsetof(VADRMPRIMESurfaceDescriptor, layers) == 84, "offsetof VADRMPRIMESurfaceDescriptor.layers");
_Static_assert(sizeof(VAGenericValue) == 16, "sizeof VAGenericValue");
_Static_assert(sizeof(VASurfaceAttrib) == 24, "sizeof VASurfaceAttrib");
_Static_assert(sizeof(VARectangle) == 8, "sizeof VARectangle");
_Static_assert(sizeof(VAProcColorProperties) == 8, "sizeof VAProcColorProperties");
_Static_assert(sizeof(VAProcPipelineParameterBuffer) == 224, "sizeof VAProcPipelineParameterBuffer");
_Static_assert(offsetof(VAProcPipelineParameterBuffer, mirror_state) == 104, "offsetof VAProcPipelineParameterBuffer.mirror_state");
_Static_assert(offsetof(VAProcPipelineParameterBuffer, input_color_properties) == 132, "offsetof VAProcPipelineParameterBuffer.input_color_properties");
_Static_assert(offsetof(VAProcPipelineParameterBuffer, output_color_properties) == 140, "offsetof VAProcPipelineParameterBuffer.output_color_properties");
_Static_assert(offsetof(VAProcPipelineParameterBuffer, output_hdr_metadata) == 152, "offsetof VAProcPipelineParameterBuffer.output_hdr_metadata");
_Static_assert(offsetof(VAProcPipelineParameterBuffer, va_reserved) == 160, "offsetof VAProcPipelineParameterBuffer.va_reserved");

/* HEVC encode & decode structs */
_Static_assert(sizeof(VAPictureHEVC) == 28, "sizeof VAPictureHEVC");
_Static_assert(sizeof(VAEncSequenceParameterBufferHEVC) == 116, "sizeof VAEncSequenceParameterBufferHEVC");
_Static_assert(sizeof(VAEncPictureParameterBufferHEVC) == 576, "sizeof VAEncPictureParameterBufferHEVC");
_Static_assert(offsetof(VAEncPictureParameterBufferHEVC, coded_buf) == 448, "offsetof VAEncPictureParameterBufferHEVC.coded_buf");
_Static_assert(offsetof(VAEncPictureParameterBufferHEVC, pic_fields) == 508, "offsetof VAEncPictureParameterBufferHEVC.pic_fields");
_Static_assert(offsetof(VAEncPictureParameterBufferHEVC, scc_fields) == 514, "offsetof VAEncPictureParameterBufferHEVC.scc_fields");
_Static_assert(offsetof(VAEncPictureParameterBufferHEVC, va_reserved) == 516, "offsetof VAEncPictureParameterBufferHEVC.va_reserved");
_Static_assert(sizeof(VAEncSliceParameterBufferHEVC) == 1076, "sizeof VAEncSliceParameterBufferHEVC");
_Static_assert(offsetof(VAEncSliceParameterBufferHEVC, ref_pic_list0) == 12, "offsetof VAEncSliceParameterBufferHEVC.ref_pic_list0");
_Static_assert(offsetof(VAEncSliceParameterBufferHEVC, ref_pic_list1) == 432, "offsetof VAEncSliceParameterBufferHEVC.ref_pic_list1");
_Static_assert(offsetof(VAEncSliceParameterBufferHEVC, slice_fields) == 1040, "offsetof VAEncSliceParameterBufferHEVC.slice_fields");
_Static_assert(offsetof(VAEncSliceParameterBufferHEVC, va_reserved) == 1052, "offsetof VAEncSliceParameterBufferHEVC.va_reserved");
_Static_assert(sizeof(VAPictureParameterBufferHEVC) == 604, "sizeof VAPictureParameterBufferHEVC");
_Static_assert(offsetof(VAPictureParameterBufferHEVC, pic_fields) == 452, "offsetof VAPictureParameterBufferHEVC.pic_fields");
_Static_assert(offsetof(VAPictureParameterBufferHEVC, column_width_minus1) == 476, "offsetof VAPictureParameterBufferHEVC.column_width_minus1");
_Static_assert(offsetof(VAPictureParameterBufferHEVC, slice_parsing_fields) == 556, "offsetof VAPictureParameterBufferHEVC.slice_parsing_fields");
_Static_assert(offsetof(VAPictureParameterBufferHEVC, st_rps_bits) == 568, "offsetof VAPictureParameterBufferHEVC.st_rps_bits");
_Static_assert(offsetof(VAPictureParameterBufferHEVC, va_reserved) == 572, "offsetof VAPictureParameterBufferHEVC.va_reserved");
_Static_assert(sizeof(VAIQMatrixBufferHEVC) == 1016, "sizeof VAIQMatrixBufferHEVC");
_Static_assert(offsetof(VAIQMatrixBufferHEVC, ScalingList4x4) == 0, "offsetof VAIQMatrixBufferHEVC.ScalingList4x4");
_Static_assert(offsetof(VAIQMatrixBufferHEVC, ScalingList8x8) == 96, "offsetof VAIQMatrixBufferHEVC.ScalingList8x8");
_Static_assert(offsetof(VAIQMatrixBufferHEVC, ScalingList16x16) == 480, "offsetof VAIQMatrixBufferHEVC.ScalingList16x16");
_Static_assert(offsetof(VAIQMatrixBufferHEVC, ScalingList32x32) == 864, "offsetof VAIQMatrixBufferHEVC.ScalingList32x32");
_Static_assert(offsetof(VAIQMatrixBufferHEVC, ScalingListDC16x16) == 992, "offsetof VAIQMatrixBufferHEVC.ScalingListDC16x16");
_Static_assert(offsetof(VAIQMatrixBufferHEVC, ScalingListDC32x32) == 998, "offsetof VAIQMatrixBufferHEVC.ScalingListDC32x32");
_Static_assert(offsetof(VAIQMatrixBufferHEVC, va_reserved) == 1000, "offsetof VAIQMatrixBufferHEVC.va_reserved");
_Static_assert(sizeof(VASliceParameterBufferHEVC) == 264, "sizeof VASliceParameterBufferHEVC");
_Static_assert(offsetof(VASliceParameterBufferHEVC, RefPicList) == 20, "offsetof VASliceParameterBufferHEVC.RefPicList");
_Static_assert(offsetof(VASliceParameterBufferHEVC, LongSliceFlags) == 52, "offsetof VASliceParameterBufferHEVC.LongSliceFlags");
_Static_assert(offsetof(VASliceParameterBufferHEVC, five_minus_max_num_merge_cand) == 246, "offsetof VASliceParameterBufferHEVC.five_minus_max_num_merge_cand");
_Static_assert(offsetof(VASliceParameterBufferHEVC, num_entry_point_offsets) == 248, "offsetof VASliceParameterBufferHEVC.num_entry_point_offsets");
_Static_assert(offsetof(VASliceParameterBufferHEVC, entry_offset_to_subset_array) == 250, "offsetof VASliceParameterBufferHEVC.entry_offset_to_subset_array");
_Static_assert(offsetof(VASliceParameterBufferHEVC, slice_data_num_emu_prevn_bytes) == 252, "offsetof VASliceParameterBufferHEVC.slice_data_num_emu_prevn_bytes");
_Static_assert(offsetof(VASliceParameterBufferHEVC, va_reserved) == 256, "offsetof VASliceParameterBufferHEVC.va_reserved");

/* AV1 encode & decode structs */
_Static_assert(sizeof(VAWarpedMotionParamsAV1) == 56, "sizeof VAWarpedMotionParamsAV1");
_Static_assert(offsetof(VAWarpedMotionParamsAV1, wmtype) == 0, "offsetof VAWarpedMotionParamsAV1.wmtype");
_Static_assert(offsetof(VAWarpedMotionParamsAV1, wmmat) == 4, "offsetof VAWarpedMotionParamsAV1.wmmat");
_Static_assert(offsetof(VAWarpedMotionParamsAV1, invalid) == 36, "offsetof VAWarpedMotionParamsAV1.invalid");
_Static_assert(offsetof(VAWarpedMotionParamsAV1, va_reserved) == 40, "offsetof VAWarpedMotionParamsAV1.va_reserved");

_Static_assert(sizeof(VAEncSegParamAV1) == 156, "sizeof VAEncSegParamAV1");
_Static_assert(offsetof(VAEncSegParamAV1, seg_flags) == 0, "offsetof VAEncSegParamAV1.seg_flags");
_Static_assert(offsetof(VAEncSegParamAV1, segment_number) == 1, "offsetof VAEncSegParamAV1.segment_number");
_Static_assert(offsetof(VAEncSegParamAV1, feature_data) == 2, "offsetof VAEncSegParamAV1.feature_data");
_Static_assert(offsetof(VAEncSegParamAV1, feature_mask) == 130, "offsetof VAEncSegParamAV1.feature_mask");
_Static_assert(offsetof(VAEncSegParamAV1, va_reserved) == 140, "offsetof VAEncSegParamAV1.va_reserved");

_Static_assert(sizeof(VAEncSequenceParameterBufferAV1) == 88, "sizeof VAEncSequenceParameterBufferAV1");
_Static_assert(sizeof(VAEncTileGroupBufferAV1) == 20, "sizeof VAEncTileGroupBufferAV1");

_Static_assert(sizeof(VAEncPictureParameterBufferAV1) == 1032, "sizeof VAEncPictureParameterBufferAV1");
_Static_assert(offsetof(VAEncPictureParameterBufferAV1, ref_frame_ctrl_l0) == 56, "offsetof VAEncPictureParameterBufferAV1.ref_frame_ctrl_l0");
_Static_assert(offsetof(VAEncPictureParameterBufferAV1, picture_flags) == 64, "offsetof VAEncPictureParameterBufferAV1.picture_flags");
_Static_assert(offsetof(VAEncPictureParameterBufferAV1, seg_id_block_size) == 68, "offsetof VAEncPictureParameterBufferAV1.seg_id_block_size");
_Static_assert(offsetof(VAEncPictureParameterBufferAV1, num_tile_groups_minus1) == 69, "offsetof VAEncPictureParameterBufferAV1.num_tile_groups_minus1");
_Static_assert(offsetof(VAEncPictureParameterBufferAV1, temporal_id) == 70, "offsetof VAEncPictureParameterBufferAV1.temporal_id");
_Static_assert(offsetof(VAEncPictureParameterBufferAV1, ref_deltas) == 78, "offsetof VAEncPictureParameterBufferAV1.ref_deltas");
_Static_assert(offsetof(VAEncPictureParameterBufferAV1, mode_deltas) == 86, "offsetof VAEncPictureParameterBufferAV1.mode_deltas");
_Static_assert(offsetof(VAEncPictureParameterBufferAV1, base_qindex) == 88, "offsetof VAEncPictureParameterBufferAV1.base_qindex");
_Static_assert(offsetof(VAEncPictureParameterBufferAV1, qmatrix_flags) == 96, "offsetof VAEncPictureParameterBufferAV1.qmatrix_flags");
_Static_assert(offsetof(VAEncPictureParameterBufferAV1, mode_control_flags) == 100, "offsetof VAEncPictureParameterBufferAV1.mode_control_flags");
_Static_assert(offsetof(VAEncPictureParameterBufferAV1, segments) == 104, "offsetof VAEncPictureParameterBufferAV1.segments");
_Static_assert(offsetof(VAEncPictureParameterBufferAV1, tile_cols) == 260, "offsetof VAEncPictureParameterBufferAV1.tile_cols");
_Static_assert(offsetof(VAEncPictureParameterBufferAV1, tile_rows) == 261, "offsetof VAEncPictureParameterBufferAV1.tile_rows");
_Static_assert(offsetof(VAEncPictureParameterBufferAV1, width_in_sbs_minus_1) == 264, "offsetof VAEncPictureParameterBufferAV1.width_in_sbs_minus_1");
_Static_assert(offsetof(VAEncPictureParameterBufferAV1, height_in_sbs_minus_1) == 390, "offsetof VAEncPictureParameterBufferAV1.height_in_sbs_minus_1");
_Static_assert(offsetof(VAEncPictureParameterBufferAV1, context_update_tile_id) == 516, "offsetof VAEncPictureParameterBufferAV1.context_update_tile_id");
_Static_assert(offsetof(VAEncPictureParameterBufferAV1, cdef_damping_minus_3) == 518, "offsetof VAEncPictureParameterBufferAV1.cdef_damping_minus_3");
_Static_assert(offsetof(VAEncPictureParameterBufferAV1, loop_restoration_flags) == 536, "offsetof VAEncPictureParameterBufferAV1.loop_restoration_flags");
_Static_assert(offsetof(VAEncPictureParameterBufferAV1, wm) == 540, "offsetof VAEncPictureParameterBufferAV1.wm");
_Static_assert(offsetof(VAEncPictureParameterBufferAV1, bit_offset_qindex) == 932, "offsetof VAEncPictureParameterBufferAV1.bit_offset_qindex");
_Static_assert(offsetof(VAEncPictureParameterBufferAV1, bit_offset_cdef_params) == 944, "offsetof VAEncPictureParameterBufferAV1.bit_offset_cdef_params");
_Static_assert(offsetof(VAEncPictureParameterBufferAV1, byte_offset_frame_hdr_obu_size) == 952, "offsetof VAEncPictureParameterBufferAV1.byte_offset_frame_hdr_obu_size");
_Static_assert(offsetof(VAEncPictureParameterBufferAV1, size_in_bits_frame_hdr_obu) == 956, "offsetof VAEncPictureParameterBufferAV1.size_in_bits_frame_hdr_obu");
_Static_assert(offsetof(VAEncPictureParameterBufferAV1, tile_group_obu_hdr_info) == 960, "offsetof VAEncPictureParameterBufferAV1.tile_group_obu_hdr_info");
_Static_assert(offsetof(VAEncPictureParameterBufferAV1, number_skip_frames) == 961, "offsetof VAEncPictureParameterBufferAV1.number_skip_frames");
_Static_assert(offsetof(VAEncPictureParameterBufferAV1, skip_frames_reduced_size) == 964, "offsetof VAEncPictureParameterBufferAV1.skip_frames_reduced_size");
_Static_assert(offsetof(VAEncPictureParameterBufferAV1, va_reserved) == 968, "offsetof VAEncPictureParameterBufferAV1.va_reserved");

_Static_assert(sizeof(VASegmentationStructAV1) == 156, "sizeof VASegmentationStructAV1");
_Static_assert(sizeof(VAFilmGrainStructAV1) == 176, "sizeof VAFilmGrainStructAV1");
_Static_assert(offsetof(VAFilmGrainStructAV1, cr_offset) == 158, "offsetof VAFilmGrainStructAV1.cr_offset");
_Static_assert(offsetof(VAFilmGrainStructAV1, va_reserved) == 160, "offsetof VAFilmGrainStructAV1.va_reserved");

_Static_assert(sizeof(VADecPictureParameterBufferAV1) == 1160, "sizeof VADecPictureParameterBufferAV1");
_Static_assert(offsetof(VADecPictureParameterBufferAV1, anchor_frames_list) == 24, "offsetof VADecPictureParameterBufferAV1.anchor_frames_list");
_Static_assert(offsetof(VADecPictureParameterBufferAV1, seg_info) == 84, "offsetof VADecPictureParameterBufferAV1.seg_info");
_Static_assert(offsetof(VADecPictureParameterBufferAV1, film_grain_info) == 240, "offsetof VADecPictureParameterBufferAV1.film_grain_info");
_Static_assert(offsetof(VADecPictureParameterBufferAV1, tile_cols) == 416, "offsetof VADecPictureParameterBufferAV1.tile_cols");
_Static_assert(offsetof(VADecPictureParameterBufferAV1, width_in_sbs_minus_1) == 418, "offsetof VADecPictureParameterBufferAV1.width_in_sbs_minus_1");
_Static_assert(offsetof(VADecPictureParameterBufferAV1, pic_info_fields) == 676, "offsetof VADecPictureParameterBufferAV1.pic_info_fields");
_Static_assert(offsetof(VADecPictureParameterBufferAV1, ref_deltas) == 687, "offsetof VADecPictureParameterBufferAV1.ref_deltas");
_Static_assert(offsetof(VADecPictureParameterBufferAV1, base_qindex) == 697, "offsetof VADecPictureParameterBufferAV1.base_qindex");
_Static_assert(offsetof(VADecPictureParameterBufferAV1, qmatrix_fields) == 704, "offsetof VADecPictureParameterBufferAV1.qmatrix_fields");
_Static_assert(offsetof(VADecPictureParameterBufferAV1, mode_control_fields) == 708, "offsetof VADecPictureParameterBufferAV1.mode_control_fields");
_Static_assert(offsetof(VADecPictureParameterBufferAV1, cdef_damping_minus_3) == 712, "offsetof VADecPictureParameterBufferAV1.cdef_damping_minus_3");
_Static_assert(offsetof(VADecPictureParameterBufferAV1, loop_restoration_fields) == 730, "offsetof VADecPictureParameterBufferAV1.loop_restoration_fields");
_Static_assert(offsetof(VADecPictureParameterBufferAV1, wm) == 732, "offsetof VADecPictureParameterBufferAV1.wm");
_Static_assert(offsetof(VADecPictureParameterBufferAV1, va_reserved) == 1124, "offsetof VADecPictureParameterBufferAV1.va_reserved");

_Static_assert(sizeof(VASliceParameterBufferAV1) == 40, "sizeof VASliceParameterBufferAV1");
