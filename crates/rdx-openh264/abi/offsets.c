/*
 * Prints the layout of the openh264 structures, vtables and numbers `src/abi.rs` declares, as
 * the Rust assertions that hold it there, for the headers it is compiled against. Only headers
 * are read: nothing is linked.
 *
 *   cc -std=c11 -I <openh264>/codec/api/wels -o offsets abi/offsets.c && ./offsets > abi/<file>
 *
 * where <openh264> is a checkout of the release's tag (github.com/cisco/openh264), or
 * `-I /usr/include/wels` with the distribution's development package installed, and <file>
 * the layout's file that `src/abi.rs` includes (`layout_2_6.rs`, `layout_2_3.rs`). A release
 * joins a layout only when its output is that file's but for the first line.
 */
#include <stddef.h>
#include <stdio.h>

#include "codec_api.h"
#include "codec_ver.h"

#define SIZE(c, r) printf("    assert!(size_of::<%s>() == %zu);\n", #r, sizeof(c))
#define AT(c, cf, r, rf) printf("    assert!(offset_of!(%s, %s) == %zu);\n", #r, #rf, offsetof(c, cf))
#define VALUE(c, r) printf("    assert!(%s == %d);\n", #r, (int)(c))

#if OPENH264_MINOR >= 6
#define LAYER "LayerBsInfo"
#else
#define LAYER "LayerBsInfo7"
#endif

int main(void) {
  printf("// Written by abi/offsets.c from the headers of openh264 %d.%d.%d (%zu-bit); not edited.\n",
         OPENH264_MAJOR, OPENH264_MINOR, OPENH264_REVISION, sizeof(void*) * 8);
  printf("const _: () = {\n");

  SIZE(OpenH264Version, Version);

  SIZE(SSliceArgument, SliceArgument);
  AT(SSliceArgument, uiSliceNum, SliceArgument, slice_num);
  AT(SSliceArgument, uiSliceMbNum, SliceArgument, slice_mb_num);
  AT(SSliceArgument, uiSliceSizeConstraint, SliceArgument, slice_size_constraint);

  SIZE(SSpatialLayerConfig, SpatialLayerConfig);
  AT(SSpatialLayerConfig, iVideoWidth, SpatialLayerConfig, video_width);
  AT(SSpatialLayerConfig, iVideoHeight, SpatialLayerConfig, video_height);
  AT(SSpatialLayerConfig, fFrameRate, SpatialLayerConfig, frame_rate);
  AT(SSpatialLayerConfig, iSpatialBitrate, SpatialLayerConfig, spatial_bitrate);
  AT(SSpatialLayerConfig, iMaxSpatialBitrate, SpatialLayerConfig, max_spatial_bitrate);
  AT(SSpatialLayerConfig, uiProfileIdc, SpatialLayerConfig, profile_idc);
  AT(SSpatialLayerConfig, uiLevelIdc, SpatialLayerConfig, level_idc);
  AT(SSpatialLayerConfig, iDLayerQp, SpatialLayerConfig, d_layer_qp);
  AT(SSpatialLayerConfig, sSliceArgument, SpatialLayerConfig, slice_argument);
  AT(SSpatialLayerConfig, bVideoSignalTypePresent, SpatialLayerConfig, video_signal_type_present);
  AT(SSpatialLayerConfig, uiVideoFormat, SpatialLayerConfig, video_format);
  AT(SSpatialLayerConfig, bFullRange, SpatialLayerConfig, full_range);
  AT(SSpatialLayerConfig, bColorDescriptionPresent, SpatialLayerConfig, colour_description_present);
  AT(SSpatialLayerConfig, uiColorPrimaries, SpatialLayerConfig, colour_primaries);
  AT(SSpatialLayerConfig, uiTransferCharacteristics, SpatialLayerConfig, transfer_characteristics);
  AT(SSpatialLayerConfig, uiColorMatrix, SpatialLayerConfig, colour_matrix);
  AT(SSpatialLayerConfig, bAspectRatioPresent, SpatialLayerConfig, aspect_ratio_present);
  AT(SSpatialLayerConfig, eAspectRatio, SpatialLayerConfig, aspect_ratio);
  AT(SSpatialLayerConfig, sAspectRatioExtWidth, SpatialLayerConfig, aspect_ratio_ext_width);
  AT(SSpatialLayerConfig, sAspectRatioExtHeight, SpatialLayerConfig, aspect_ratio_ext_height);

  AT(SEncParamExt, iUsageType, EncParamExt, usage_type);
  AT(SEncParamExt, iPicWidth, EncParamExt, pic_width);
  AT(SEncParamExt, iPicHeight, EncParamExt, pic_height);
  AT(SEncParamExt, iTargetBitrate, EncParamExt, target_bitrate);
  AT(SEncParamExt, iRCMode, EncParamExt, rc_mode);
  AT(SEncParamExt, fMaxFrameRate, EncParamExt, max_frame_rate);
  AT(SEncParamExt, iTemporalLayerNum, EncParamExt, temporal_layer_num);
  AT(SEncParamExt, iSpatialLayerNum, EncParamExt, spatial_layer_num);
  AT(SEncParamExt, sSpatialLayers, EncParamExt, spatial_layers);
  AT(SEncParamExt, iComplexityMode, EncParamExt, complexity_mode);
  AT(SEncParamExt, uiIntraPeriod, EncParamExt, intra_period);
  AT(SEncParamExt, iNumRefFrame, EncParamExt, num_ref_frame);
  AT(SEncParamExt, eSpsPpsIdStrategy, EncParamExt, sps_pps_id_strategy);
  AT(SEncParamExt, bPrefixNalAddingCtrl, EncParamExt, prefix_nal_adding_ctrl);
  AT(SEncParamExt, bEnableSSEI, EncParamExt, enable_ssei);
  AT(SEncParamExt, bSimulcastAVC, EncParamExt, simulcast_avc);
  AT(SEncParamExt, iPaddingFlag, EncParamExt, padding_flag);
  AT(SEncParamExt, iEntropyCodingModeFlag, EncParamExt, entropy_coding_mode_flag);
  AT(SEncParamExt, bEnableFrameSkip, EncParamExt, enable_frame_skip);
  AT(SEncParamExt, iMaxBitrate, EncParamExt, max_bitrate);
  AT(SEncParamExt, iMaxQp, EncParamExt, max_qp);
  AT(SEncParamExt, iMinQp, EncParamExt, min_qp);
  AT(SEncParamExt, uiMaxNalSize, EncParamExt, max_nal_size);
  AT(SEncParamExt, bEnableLongTermReference, EncParamExt, enable_long_term_reference);
  AT(SEncParamExt, iLTRRefNum, EncParamExt, ltr_ref_num);
  AT(SEncParamExt, iLtrMarkPeriod, EncParamExt, ltr_mark_period);
  AT(SEncParamExt, iMultipleThreadIdc, EncParamExt, multiple_thread_idc);
  AT(SEncParamExt, bUseLoadBalancing, EncParamExt, use_load_balancing);
  AT(SEncParamExt, iLoopFilterDisableIdc, EncParamExt, loop_filter_disable_idc);
  AT(SEncParamExt, iLoopFilterAlphaC0Offset, EncParamExt, loop_filter_alpha_c0_offset);
  AT(SEncParamExt, iLoopFilterBetaOffset, EncParamExt, loop_filter_beta_offset);
  AT(SEncParamExt, bEnableDenoise, EncParamExt, enable_denoise);
  AT(SEncParamExt, bEnableBackgroundDetection, EncParamExt, enable_background_detection);
  AT(SEncParamExt, bEnableAdaptiveQuant, EncParamExt, enable_adaptive_quant);
  AT(SEncParamExt, bEnableFrameCroppingFlag, EncParamExt, enable_frame_cropping_flag);
  AT(SEncParamExt, bEnableSceneChangeDetect, EncParamExt, enable_scene_change_detect);
  AT(SEncParamExt, bIsLosslessLink, EncParamExt, is_lossless_link);
  AT(SEncParamExt, bFixRCOverShoot, EncParamExt, fix_rc_overshoot);
  AT(SEncParamExt, iIdrBitrateRatio, EncParamExt, idr_bitrate_ratio);

  AT(SSourcePicture, iColorFormat, SourcePicture, colour_format);
  AT(SSourcePicture, iStride, SourcePicture, stride);
  AT(SSourcePicture, pData, SourcePicture, data);
  AT(SSourcePicture, iPicWidth, SourcePicture, pic_width);
  AT(SSourcePicture, iPicHeight, SourcePicture, pic_height);
  AT(SSourcePicture, uiTimeStamp, SourcePicture, timestamp);

#if OPENH264_MINOR >= 6
  /* The fields 2.6 added at the ends of these two. */
  AT(SEncParamExt, bPsnrY, EncParamExt, psnr_y);
  AT(SEncParamExt, bPsnrU, EncParamExt, psnr_u);
  AT(SEncParamExt, bPsnrV, EncParamExt, psnr_v);
  SIZE(SEncParamExt, EncParamExt);
  AT(SSourcePicture, bPsnrY, SourcePicture, psnr_y);
  AT(SSourcePicture, bPsnrU, SourcePicture, psnr_u);
  AT(SSourcePicture, bPsnrV, SourcePicture, psnr_v);
  SIZE(SSourcePicture, SourcePicture);
#else
  /* The library reads these two only up to its own size, where 2.6's added fields begin. */
  printf("    assert!(offset_of!(EncParamExt, psnr_y) == %zu);\n", sizeof(SEncParamExt));
  printf("    assert!(offset_of!(SourcePicture, psnr_y) == %zu);\n", sizeof(SSourcePicture));
#endif

  printf("    assert!(size_of::<%s>() == %zu);\n", LAYER, sizeof(SLayerBSInfo));
  printf("    assert!(offset_of!(%s, temporal_id) == %zu);\n", LAYER, offsetof(SLayerBSInfo, uiTemporalId));
  printf("    assert!(offset_of!(%s, spatial_id) == %zu);\n", LAYER, offsetof(SLayerBSInfo, uiSpatialId));
  printf("    assert!(offset_of!(%s, quality_id) == %zu);\n", LAYER, offsetof(SLayerBSInfo, uiQualityId));
  printf("    assert!(offset_of!(%s, frame_type) == %zu);\n", LAYER, offsetof(SLayerBSInfo, eFrameType));
  printf("    assert!(offset_of!(%s, layer_type) == %zu);\n", LAYER, offsetof(SLayerBSInfo, uiLayerType));
  printf("    assert!(offset_of!(%s, sub_seq_id) == %zu);\n", LAYER, offsetof(SLayerBSInfo, iSubSeqId));
  printf("    assert!(offset_of!(%s, nal_count) == %zu);\n", LAYER, offsetof(SLayerBSInfo, iNalCount));
  printf("    assert!(offset_of!(%s, nal_length_in_byte) == %zu);\n", LAYER, offsetof(SLayerBSInfo, pNalLengthInByte));
  printf("    assert!(offset_of!(%s, bs_buf) == %zu);\n", LAYER, offsetof(SLayerBSInfo, pBsBuf));
#if OPENH264_MINOR >= 6
  printf("    assert!(offset_of!(%s, psnr) == %zu);\n", LAYER, offsetof(SLayerBSInfo, rPsnr));
#endif
  printf("    assert!(size_of::<FrameBsInfo<%s>>() == %zu);\n", LAYER, sizeof(SFrameBSInfo));
  printf("    assert!(offset_of!(FrameBsInfo<%s>, layer_info) == %zu);\n", LAYER, offsetof(SFrameBSInfo, sLayerInfo));
  printf("    assert!(offset_of!(FrameBsInfo<%s>, frame_type) == %zu);\n", LAYER, offsetof(SFrameBSInfo, eFrameType));
  printf("    assert!(offset_of!(FrameBsInfo<%s>, frame_size_in_bytes) == %zu);\n", LAYER, offsetof(SFrameBSInfo, iFrameSizeInBytes));
  printf("    assert!(offset_of!(FrameBsInfo<%s>, timestamp) == %zu);\n", LAYER, offsetof(SFrameBSInfo, uiTimeStamp));

  SIZE(SBitrateInfo, BitrateInfo);
  AT(SBitrateInfo, iBitrate, BitrateInfo, bitrate);

  SIZE(SLTRRecoverRequest, LtrRecoverRequest);
  AT(SLTRRecoverRequest, uiFeedbackType, LtrRecoverRequest, feedback_type);
  AT(SLTRRecoverRequest, uiIDRPicId, LtrRecoverRequest, idr_pic_id);
  AT(SLTRRecoverRequest, iLastCorrectFrameNum, LtrRecoverRequest, last_correct_frame_num);
  AT(SLTRRecoverRequest, iCurrentFrameNum, LtrRecoverRequest, current_frame_num);
  AT(SLTRRecoverRequest, iLayerId, LtrRecoverRequest, layer_id);

  SIZE(SLTRMarkingFeedback, LtrMarkingFeedback);
  AT(SLTRMarkingFeedback, uiFeedbackType, LtrMarkingFeedback, feedback_type);
  AT(SLTRMarkingFeedback, uiIDRPicId, LtrMarkingFeedback, idr_pic_id);
  AT(SLTRMarkingFeedback, iLTRFrameNum, LtrMarkingFeedback, ltr_frame_num);
  AT(SLTRMarkingFeedback, iLayerId, LtrMarkingFeedback, layer_id);

  SIZE(SVideoProperty, VideoProperty);
  AT(SVideoProperty, eVideoBsType, VideoProperty, video_bs_type);
  SIZE(SDecodingParam, DecodingParam);
  AT(SDecodingParam, uiCpuLoad, DecodingParam, cpu_load);
  AT(SDecodingParam, uiTargetDqLayer, DecodingParam, target_dq_layer);
  AT(SDecodingParam, eEcActiveIdc, DecodingParam, ec_active_idc);
  AT(SDecodingParam, bParseOnly, DecodingParam, parse_only);
  AT(SDecodingParam, sVideoProperty, DecodingParam, video_property);

  SIZE(SSysMEMBuffer, SysMemBuffer);
  AT(SSysMEMBuffer, iHeight, SysMemBuffer, height);
  AT(SSysMEMBuffer, iFormat, SysMemBuffer, format);
  AT(SSysMEMBuffer, iStride, SysMemBuffer, stride);
  SIZE(SBufferInfo, BufferInfo);
  AT(SBufferInfo, uiInBsTimeStamp, BufferInfo, in_bs_timestamp);
  AT(SBufferInfo, uiOutYuvTimeStamp, BufferInfo, out_yuv_timestamp);
  AT(SBufferInfo, UsrData, BufferInfo, system_buffer);
  AT(SBufferInfo, pDst, BufferInfo, dst);

  SIZE(ISVCEncoderVtbl, EncoderVtbl);
  AT(ISVCEncoderVtbl, InitializeExt, EncoderVtbl, initialize_ext);
  AT(ISVCEncoderVtbl, GetDefaultParams, EncoderVtbl, get_default_params);
  AT(ISVCEncoderVtbl, Uninitialize, EncoderVtbl, uninitialize);
  AT(ISVCEncoderVtbl, EncodeFrame, EncoderVtbl, encode_frame);
  AT(ISVCEncoderVtbl, ForceIntraFrame, EncoderVtbl, force_intra_frame);
  AT(ISVCEncoderVtbl, SetOption, EncoderVtbl, set_option);
  SIZE(ISVCDecoderVtbl, DecoderVtbl);
  AT(ISVCDecoderVtbl, Initialize, DecoderVtbl, initialize);
  AT(ISVCDecoderVtbl, Uninitialize, DecoderVtbl, uninitialize);
  AT(ISVCDecoderVtbl, DecodeFrameNoDelay, DecoderVtbl, decode_frame_no_delay);
  AT(ISVCDecoderVtbl, SetOption, DecoderVtbl, set_option);

  VALUE(SCREEN_CONTENT_REAL_TIME, usage::SCREEN_CONTENT_REAL_TIME);
  VALUE(RC_BITRATE_MODE, rc::BITRATE_MODE);
  VALUE(LOW_COMPLEXITY, complexity::LOW);
  VALUE(CONSTANT_ID, sps_pps::CONSTANT_ID);
  VALUE(SM_SINGLE_SLICE, slice_mode::SINGLE);
  VALUE(SM_FIXEDSLCNUM_SLICE, slice_mode::FIXED_SLICE_NUM);
  VALUE(VF_UNDEF, vui::FORMAT_UNSPECIFIED);
  VALUE(CP_BT709, vui::PRIMARIES_BT709);
  VALUE(TRC_IEC61966_2_1, vui::TRANSFER_SRGB);
  VALUE(CM_BT709, vui::MATRIX_BT709);
  VALUE(videoFormatI420, format::I420);
  VALUE(videoFrameTypeIDR, frame_type::IDR);
  VALUE(videoFrameTypeSkip, frame_type::SKIP);
  VALUE(SPATIAL_LAYER_0, layer::SPATIAL_0);
  VALUE(SPATIAL_LAYER_ALL, layer::SPATIAL_ALL);
  VALUE(ENCODER_OPTION_FRAME_RATE, encoder_option::FRAME_RATE);
  VALUE(ENCODER_OPTION_BITRATE, encoder_option::BITRATE);
  VALUE(ENCODER_OPTION_MAX_BITRATE, encoder_option::MAX_BITRATE);
  VALUE(ENCODER_LTR_RECOVERY_REQUEST, encoder_option::LTR_RECOVERY_REQUEST);
  VALUE(ENCODER_LTR_MARKING_FEEDBACK, encoder_option::LTR_MARKING_FEEDBACK);
  VALUE(ENCODER_LTR_MARKING_PERIOD, encoder_option::LTR_MARKING_PERIOD);
  VALUE(ENCODER_OPTION_LTR, encoder_option::LTR);
  VALUE(ENCODER_OPTION_TRACE_LEVEL, encoder_option::TRACE_LEVEL);
  VALUE(LTR_RECOVERY_REQUEST, recovery_type::LTR_RECOVERY_REQUEST);
  VALUE(IDR_RECOVERY_REQUEST, recovery_type::IDR_RECOVERY_REQUEST);
  VALUE(LTR_MARKING_SUCCESS, recovery_type::LTR_MARKING_SUCCESS);
  VALUE(LTR_MARKING_FAILED, recovery_type::LTR_MARKING_FAILED);
  VALUE(DECODER_OPTION_TRACE_LEVEL, decoder_option::TRACE_LEVEL);
  VALUE(ERROR_CON_DISABLE, decoder_option::ERROR_CONCEALMENT_OFF);
  VALUE(VIDEO_BITSTREAM_AVC, decoder_option::BITSTREAM_AVC);
  VALUE(WELS_LOG_QUIET, trace::QUIET);
  VALUE(WELS_LOG_ERROR, trace::ERROR);
  VALUE(dsFramePending, state::FRAME_PENDING);
  VALUE(dsRefLost, state::REF_LOST);
  VALUE(dsDepLayerLost, state::DEP_LAYER_LOST);
  VALUE(dsNoParamSets, state::NO_PARAM_SETS);
  VALUE(dsRefListNullPtrs, state::REF_LIST_NULL_PTRS);
  VALUE(MAX_LAYER_NUM_OF_FRAME, MAX_LAYER_NUM_OF_FRAME);
  VALUE(MAX_SPATIAL_LAYER_NUM, MAX_SPATIAL_LAYER_NUM);
  VALUE(MAX_SLICES_NUM_TMP, MAX_SLICES_NUM_TMP);
  printf("};\n");
  return 0;
}
