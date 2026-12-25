// Mutation test of the presenter's two bitstream parsers, hevc-parse.h and h264-parse.h, and of the Direct media ingest
// that calls them (decoder-state.h): every input byte comes from the network (docs/direct.md §3.4). Each parser gets
// at least 100 000 truncated, mutated and random access units under AddressSanitizer and UBSan, seeded from real units
// that VideoToolbox encodes here, as the macOS host's encoder sends them, and from written streams that reach the
// parts of the syntax VideoToolbox does not write (scaling lists, PCM, predicted and long-term reference picture sets,
// sub-layers). Build and run with native/presenter/test-parse.mjs. An optional directory of captured access units, one
// per file (.h264, or .h265 for HEVC, read in name order), adds truncations and mutations of each.
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import <VideoToolbox/VideoToolbox.h>

#include <dirent.h>

#include <algorithm>
#include <cstdio>
#include <string>
#include <vector>

#include "decoder-state.h"
#include "h264-parse.h"
#include "hevc-parse.h"

namespace {

int failures = 0;
#define CHECK(condition)                                                                 \
  do {                                                                                   \
    if (!(condition)) {                                                                  \
      std::fprintf(stderr, "%s:%d: CHECK failed: %s\n", __FILE__, __LINE__, #condition); \
      ++failures;                                                                        \
    }                                                                                    \
  } while (0)

constexpr size_t kRequiredCases = 100000;
using Bytes = std::vector<uint8_t>;

// ---- Written streams ----

class BitWriter {
 public:
  void Bit(uint32_t bit) {
    if (bits_ % 8 == 0) bytes_.push_back(0);
    if (bit) bytes_.back() |= uint8_t(0x80 >> (bits_ % 8));
    ++bits_;
  }
  void Bits(uint64_t value, int count) {
    for (int i = count - 1; i >= 0; --i) Bit(uint32_t(value >> i) & 1);
  }
  void Ue(uint32_t value) {
    const uint64_t coded = uint64_t{value} + 1;
    int length = 0;
    while ((coded >> length) > 1) ++length;
    Bits(0, length);
    Bits(coded, length + 1);
  }
  void Se(int32_t value) { Ue(value > 0 ? uint32_t(value) * 2 - 1 : uint32_t(-value) * 2); }
  // rbsp_trailing_bits, then emulation prevention, then the NAL header in front.
  Bytes Nal(std::initializer_list<uint8_t> header) {
    Bit(1);
    while (bits_ % 8) Bit(0);
    Bytes nal(header);
    int zeros = 0;
    for (const uint8_t byte : bytes_) {
      if (zeros >= 2 && byte <= 3) {
        nal.push_back(3);
        zeros = 0;
      }
      nal.push_back(byte);
      zeros = byte == 0 ? zeros + 1 : 0;
    }
    return nal;
  }

 private:
  Bytes bytes_;
  size_t bits_ = 0;
};

Bytes AnnexB(std::initializer_list<Bytes> nals, bool four_byte = true) {
  Bytes out;
  for (const auto& nal : nals) {
    if (four_byte) out.push_back(0);
    out.insert(out.end(), {0, 0, 1});
    out.insert(out.end(), nal.begin(), nal.end());
  }
  return out;
}

// H.264 sequence parameter sets, written bit by bit.
struct SpsSpec {
  uint32_t profile = 66, id = 0, width = 1670, height = 1080, log2_max_frame_num = 4;
  bool vui_colour = false;
};

Bytes MakeSps(const SpsSpec& spec) {
  BitWriter w;
  w.Bits(spec.profile, 8);
  w.Bits(0xe0, 8);
  w.Bits(40, 8);
  w.Ue(spec.id);
  if (spec.profile == 100) {
    w.Ue(1);   // chroma_format_idc
    w.Ue(0);   // bit depth luma
    w.Ue(0);   // bit depth chroma
    w.Bit(0);  // qpprime
    w.Bit(1);  // seq_scaling_matrix_present_flag
    for (int i = 0; i < 8; ++i) {
      w.Bit(i == 0 ? 1 : 0);
      if (i == 0)
        for (int j = 0; j < 16; ++j) w.Se(j == 0 ? 8 : 0);  // one list: first delta, then repeat
    }
  }
  w.Ue(spec.log2_max_frame_num - 4);
  w.Ue(2);  // pic_order_cnt_type
  w.Ue(1);  // max_num_ref_frames
  w.Bit(0);
  const uint32_t mbs_w = (spec.width + 15) / 16, mbs_h = (spec.height + 15) / 16;
  w.Ue(mbs_w - 1);
  w.Ue(mbs_h - 1);
  w.Bit(1);  // frame_mbs_only_flag
  w.Bit(1);  // direct_8x8_inference_flag
  const uint32_t crop_right = (mbs_w * 16 - spec.width) / 2, crop_bottom = (mbs_h * 16 - spec.height) / 2;
  const bool crop = crop_right || crop_bottom;
  w.Bit(crop);
  if (crop) {
    w.Ue(0);
    w.Ue(crop_right);
    w.Ue(0);
    w.Ue(crop_bottom);
  }
  w.Bit(spec.vui_colour);
  if (spec.vui_colour) {
    w.Bit(0);  // aspect_ratio_info_present_flag
    w.Bit(0);  // overscan_info_present_flag
    w.Bit(1);  // video_signal_type_present_flag
    w.Bits(5, 3);
    w.Bit(1);  // full range
    w.Bit(1);  // colour_description_present_flag
    w.Bits(1, 8);
    w.Bits(1, 8);
    w.Bits(1, 8);
    for (int i = 0; i < 5; ++i) w.Bit(0);  // chroma_loc_info_present_flag and the rest: all absent
  }
  return w.Nal({0x67});
}

Bytes MakePps(uint32_t id, uint32_t sps_id) {
  BitWriter w;
  w.Ue(id);
  w.Ue(sps_id);
  w.Bit(0);
  w.Bit(0);
  w.Ue(0);
  return w.Nal({0x68});
}

Bytes MakeSlice(bool idr, uint32_t frame_num, uint32_t log2_max_frame_num, uint8_t ref_idc = 3, uint32_t pps_id = 0) {
  BitWriter w;
  w.Ue(0);            // first_mb_in_slice
  w.Ue(idr ? 7 : 5);  // slice_type
  w.Ue(pps_id);
  w.Bits(frame_num, int(log2_max_frame_num));
  for (int i = 0; i < 40; ++i) w.Bit(i % 3 == 0);  // stand-in for the rest of the slice
  return w.Nal({uint8_t((ref_idc << 5) | (idr ? 5 : 1))});
}

// HEVC (H.265 7.3), with the parts hevc-parse.h reads or skips, each optional so a seed can reach every branch.
struct HevcSpsSpec {
  uint32_t id = 0, vps_id = 0, sub_layers_minus1 = 0, chroma_format_idc = 1;
  uint32_t coded_width = 1920, coded_height = 1088, crop_bottom = 4;  // in chroma rows: 1080 lines shown
  bool ordering_for_each = false, scaling_lists = false, pcm = false, predicted_rps = false, long_term = false;
  bool vui = false, aspect_ratio_extended = false;
  uint32_t reorder = 0, matrix = 1;
};

Bytes HevcHeader(uint8_t type) { return {uint8_t(type << 1), 1}; }

void WriteProfileTierLevel(BitWriter& w, uint32_t sub_layers_minus1) {
  w.Bits(0x01, 8);         // general_profile_space, tier and profile_idc: Main
  w.Bits(0x60000000, 32);  // general_profile_compatibility_flag
  w.Bits(0x9, 4);          // progressive, interlaced, non-packed and frame-only
  w.Bits(0, 44);           // the 43 reserved bits and general_inbld_flag
  w.Bits(93, 8);  // general_level_idc
  for (uint32_t i = 0; i < sub_layers_minus1; ++i) {
    w.Bit(i % 2);  // sub_layer_profile_present_flag
    w.Bit(1);      // sub_layer_level_present_flag
  }
  if (sub_layers_minus1 > 0)
    for (uint32_t i = sub_layers_minus1; i < 8; ++i) w.Bits(0, 2);
  for (uint32_t i = 0; i < sub_layers_minus1; ++i) {
    if (i % 2) {  // the sub-layer's profile: the general one's 88 bits
      w.Bits(0x01, 8);
      w.Bits(0x60000000, 32);
      w.Bits(0x9, 4);
      w.Bits(0, 43);
      w.Bit(0);
    }
    w.Bits(90, 8);
  }
}

void WriteScalingListData(BitWriter& w) {
  for (uint32_t size_id = 0; size_id < 4; ++size_id)
    for (uint32_t matrix_id = 0; matrix_id < 6; matrix_id += size_id == 3 ? 3 : 1) {
      const bool explicit_list = (size_id + matrix_id) % 2 == 0;
      w.Bit(explicit_list);  // scaling_list_pred_mode_flag
      if (!explicit_list) {
        w.Ue(0);  // scaling_list_pred_matrix_id_delta
        continue;
      }
      if (size_id > 1) w.Se(8);  // scaling_list_dc_coef_minus8
      const uint32_t coefficients = std::min(64u, 1u << (4 + (size_id << 1)));
      for (uint32_t i = 0; i < coefficients; ++i) w.Se(i == 0 ? 8 : 0);
    }
}

// Two short-term sets: two pictures before and one after, then, when predicted, one predicted from it.
void WriteShortTermRefPicSets(BitWriter& w, bool predicted) {
  w.Ue(predicted ? 2 : 1);  // num_short_term_ref_pic_sets
  w.Ue(2);                  // num_negative_pics
  w.Ue(1);                  // num_positive_pics
  for (int i = 0; i < 3; ++i) {
    w.Ue(uint32_t(i));  // delta_poc_s0_minus1 or delta_poc_s1_minus1
    w.Bit(1);           // used_by_curr_pic_s0_flag or used_by_curr_pic_s1_flag
  }
  if (!predicted) return;
  w.Bit(1);  // inter_ref_pic_set_prediction_flag
  w.Bit(0);  // delta_rps_sign
  w.Ue(0);   // abs_delta_rps_minus1
  for (int j = 0; j <= 3; ++j) {
    w.Bit(j % 2);              // used_by_curr_pic_flag
    if (j % 2 == 0) w.Bit(1);  // use_delta_flag
  }
}

Bytes MakeHevcSps(const HevcSpsSpec& spec) {
  BitWriter w;
  w.Bits(spec.vps_id, 4);
  w.Bits(spec.sub_layers_minus1, 3);
  w.Bit(1);  // sps_temporal_id_nesting_flag
  WriteProfileTierLevel(w, spec.sub_layers_minus1);
  w.Ue(spec.id);
  w.Ue(spec.chroma_format_idc);
  if (spec.chroma_format_idc == 3) w.Bit(0);  // separate_colour_plane_flag
  w.Ue(spec.coded_width);
  w.Ue(spec.coded_height);
  w.Bit(spec.crop_bottom != 0);  // conformance_window_flag
  if (spec.crop_bottom) {
    for (int i = 0; i < 3; ++i) w.Ue(0);  // left, right and top
    w.Ue(spec.crop_bottom);
  }
  w.Ue(0);  // bit_depth_luma_minus8
  w.Ue(0);  // bit_depth_chroma_minus8
  w.Ue(4);  // log2_max_pic_order_cnt_lsb_minus4
  w.Bit(spec.ordering_for_each);
  for (uint32_t i = spec.ordering_for_each ? 0 : spec.sub_layers_minus1; i <= spec.sub_layers_minus1; ++i) {
    w.Ue(4);  // sps_max_dec_pic_buffering_minus1
    w.Ue(i == spec.sub_layers_minus1 ? spec.reorder : 0);
    w.Ue(0);  // sps_max_latency_increase_plus1
  }
  for (const uint32_t size : {0u, 3u, 0u, 3u, 1u, 1u}) w.Ue(size);  // coding and transform block sizes and depths
  w.Bit(spec.scaling_lists);  // scaling_list_enabled_flag
  if (spec.scaling_lists) {
    w.Bit(1);  // sps_scaling_list_data_present_flag
    WriteScalingListData(w);
  }
  w.Bit(1);  // amp_enabled_flag
  w.Bit(1);  // sample_adaptive_offset_enabled_flag
  w.Bit(spec.pcm);
  if (spec.pcm) {
    w.Bits(0x77, 8);  // pcm_sample_bit_depth_luma_minus1 and pcm_sample_bit_depth_chroma_minus1
    w.Ue(0);
    w.Ue(1);
    w.Bit(0);
  }
  WriteShortTermRefPicSets(w, spec.predicted_rps);
  w.Bit(spec.long_term);
  if (spec.long_term) {
    w.Ue(2);  // num_long_term_ref_pics_sps
    for (int i = 0; i < 2; ++i) {
      w.Bits(uint32_t(i + 1), 8);  // lt_ref_pic_poc_lsb_sps, 8 bits
      w.Bit(1);                    // used_by_curr_pic_lt_sps_flag
    }
  }
  w.Bit(1);  // sps_temporal_mvp_enabled_flag
  w.Bit(1);  // strong_intra_smoothing_enabled_flag
  w.Bit(spec.vui);
  if (spec.vui) {
    w.Bit(1);  // aspect_ratio_info_present_flag
    w.Bits(spec.aspect_ratio_extended ? 255 : 1, 8);
    if (spec.aspect_ratio_extended) w.Bits(0x00010001, 32);  // sar_width and sar_height
    w.Bit(1);  // overscan_info_present_flag
    w.Bit(0);
    w.Bit(1);  // video_signal_type_present_flag
    w.Bits(5, 3);
    w.Bit(0);  // video_full_range_flag
    w.Bit(1);  // colour_description_present_flag
    w.Bits(1, 8);
    w.Bits(1, 8);
    w.Bits(spec.matrix, 8);
    for (int i = 0; i < 6; ++i) w.Bit(0);  // the rest of the VUI: absent
  }
  w.Bit(0);  // sps_extension_present_flag
  return w.Nal({uint8_t(rdx_hevc::kSps << 1), 1});
}

Bytes MakeVps(uint32_t id) {
  BitWriter w;
  w.Bits(id, 4);
  w.Bits(0x3, 2);   // vps_base_layer_internal_flag and vps_base_layer_available_flag
  w.Bits(0, 6);     // vps_max_layers_minus1
  w.Bits(0, 3);     // vps_max_sub_layers_minus1
  w.Bit(1);         // vps_temporal_id_nesting_flag
  w.Bits(0xffff, 16);
  WriteProfileTierLevel(w, 0);
  w.Bit(0);  // and nothing else of note
  return w.Nal({uint8_t(rdx_hevc::kVps << 1), 1});
}

Bytes MakeHevcPps(uint32_t id, uint32_t sps_id) {
  BitWriter w;
  w.Ue(id);
  w.Ue(sps_id);
  for (int i = 0; i < 24; ++i) w.Bit(i % 5 == 0);  // stand-in for the rest of the PPS
  return w.Nal({uint8_t(rdx_hevc::kPps << 1), 1});
}

Bytes MakeHevcSlice(uint8_t type, uint32_t pps_id) {
  BitWriter w;
  w.Bit(1);                                                                // first_slice_segment_in_pic_flag
  if (type >= rdx_hevc::kIrapFirst && type <= rdx_hevc::kIrapLast) w.Bit(0);  // no_output_of_prior_pics_flag
  w.Ue(pps_id);
  for (int i = 0; i < 64; ++i) w.Bit(i % 3 == 0);  // stand-in for the rest of the slice
  return w.Nal({uint8_t(type << 1), 1});
}

// ---- Real units: VideoToolbox, as the macOS host encodes, in Annex-B with the parameter sets on key frames ----

void AppendNal(Bytes& out, const uint8_t* nal, size_t size) {
  static const uint8_t kStart[] = {0, 0, 0, 1};
  out.insert(out.end(), kStart, kStart + 4);
  out.insert(out.end(), nal, nal + size);
}

OSStatus ParameterSetAt(CMFormatDescriptionRef format, CMVideoCodecType codec, size_t index, const uint8_t** set,
                        size_t* size, size_t* count, int* length_size) {
  return codec == kCMVideoCodecType_HEVC
             ? CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(format, index, set, size, count, length_size)
             : CMVideoFormatDescriptionGetH264ParameterSetAtIndex(format, index, set, size, count, length_size);
}

bool ToAnnexB(CMSampleBufferRef sample, CMVideoCodecType codec, Bytes& unit) {
  CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sample, false);
  CFDictionaryRef first = attachments && CFArrayGetCount(attachments)
                              ? static_cast<CFDictionaryRef>(CFArrayGetValueAtIndex(attachments, 0))
                              : nullptr;
  const bool key = !first || !CFDictionaryContainsKey(first, kCMSampleAttachmentKey_NotSync);
  CMFormatDescriptionRef format = CMSampleBufferGetFormatDescription(sample);
  int length_size = 0;
  size_t sets = 0;
  if (ParameterSetAt(format, codec, 0, nullptr, nullptr, &sets, &length_size) != noErr || length_size != 4) return false;
  for (size_t i = 0; key && i < sets; ++i) {
    const uint8_t* set = nullptr;
    size_t size = 0;
    if (ParameterSetAt(format, codec, i, &set, &size, nullptr, nullptr) != noErr) return false;
    AppendNal(unit, set, size);
  }
  CMBlockBufferRef block = CMSampleBufferGetDataBuffer(sample);
  Bytes avcc(CMBlockBufferGetDataLength(block));
  if (CMBlockBufferCopyDataBytes(block, 0, avcc.size(), avcc.data()) != noErr) return false;
  for (size_t at = 0; at + 4 <= avcc.size();) {
    const size_t size = (size_t{avcc[at]} << 24) | (size_t{avcc[at + 1]} << 16) | (size_t{avcc[at + 2]} << 8) | avcc[at + 3];
    if (size > avcc.size() - at - 4) return false;
    AppendNal(unit, avcc.data() + at + 4, size);
    at += 4 + size;
  }
  return true;
}

// A picture with a gradient and a moving bar, so the slices carry more than a flat frame's few bytes.
CVPixelBufferRef Picture(uint32_t width, uint32_t height, int index) {
  CVPixelBufferRef picture = nullptr;
  NSDictionary* attributes = @{(__bridge NSString*)kCVPixelBufferIOSurfacePropertiesKey: @{}};
  if (CVPixelBufferCreate(kCFAllocatorDefault, width, height, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                          (__bridge CFDictionaryRef)attributes, &picture) != kCVReturnSuccess)
    return nullptr;
  CVPixelBufferLockBaseAddress(picture, 0);
  for (size_t plane = 0; plane < 2; ++plane) {
    uint8_t* base = static_cast<uint8_t*>(CVPixelBufferGetBaseAddressOfPlane(picture, plane));
    const size_t stride = CVPixelBufferGetBytesPerRowOfPlane(picture, plane);
    for (size_t row = 0; row < CVPixelBufferGetHeightOfPlane(picture, plane); ++row)
      for (size_t x = 0; x < CVPixelBufferGetWidthOfPlane(picture, plane) * (plane ? 2 : 1); ++x)
        base[row * stride + x] = plane ? uint8_t(128 + (x % 7)) : uint8_t((x + row + 16 * size_t(index)) % 200 + 16);
  }
  CVPixelBufferUnlockBaseAddress(picture, 0);
  return picture;
}

// One key frame and `count - 1` frames after it in `codec`; tagged BT.709 when `tagged`; with B-frames when
// `reordering`. Empty when this Mac cannot encode it.
std::vector<Bytes> Encode(int count, CMVideoCodecType codec, uint32_t width, uint32_t height, bool tagged = false,
                          bool reordering = false) {
  std::vector<Bytes> units;
  VTCompressionSessionRef session = nullptr;
  if (VTCompressionSessionCreate(kCFAllocatorDefault, int32_t(width), int32_t(height), codec, nullptr, nullptr, nullptr,
                                 nullptr, nullptr, &session) != noErr)
    return units;
  VTSessionSetProperty(session, kVTCompressionPropertyKey_RealTime, kCFBooleanTrue);
  VTSessionSetProperty(session, kVTCompressionPropertyKey_AllowFrameReordering, reordering ? kCFBooleanTrue : kCFBooleanFalse);
  VTSessionSetProperty(session, kVTCompressionPropertyKey_ProfileLevel,
                       codec == kCMVideoCodecType_HEVC ? kVTProfileLevel_HEVC_Main_AutoLevel : kVTProfileLevel_H264_Main_AutoLevel);
  VTSessionSetProperty(session, kVTCompressionPropertyKey_MaxKeyFrameInterval, (__bridge CFNumberRef)@(1000));
  if (tagged) {
    VTSessionSetProperty(session, kVTCompressionPropertyKey_ColorPrimaries, kCVImageBufferColorPrimaries_ITU_R_709_2);
    VTSessionSetProperty(session, kVTCompressionPropertyKey_TransferFunction, kCVImageBufferTransferFunction_ITU_R_709_2);
    VTSessionSetProperty(session, kVTCompressionPropertyKey_YCbCrMatrix, kCVImageBufferYCbCrMatrix_ITU_R_709_2);
  }
  __block bool failed = false;
  __block std::vector<Bytes>* out = &units;
  for (int i = 0; !failed && i < count; ++i) {
    CVPixelBufferRef picture = Picture(width, height, i);
    if (!picture) {
      failed = true;
      break;
    }
    NSDictionary* options = i == 0 ? @{(__bridge NSString*)kVTEncodeFrameOptionKey_ForceKeyFrame: @YES} : nil;
    const OSStatus status = VTCompressionSessionEncodeFrameWithOutputHandler(
        session, picture, CMTimeMake(i, 30), kCMTimeInvalid, (__bridge CFDictionaryRef)options, nullptr,
        ^(OSStatus result, VTEncodeInfoFlags, CMSampleBufferRef sample) {
          Bytes unit;
          if (result != noErr || !sample || !ToAnnexB(sample, codec, unit)) failed = true;
          else out->push_back(std::move(unit));
        });
    if (status != noErr) failed = true;
    VTCompressionSessionCompleteFrames(session, kCMTimeInvalid);  // one at a time, so the units are in order
    CVPixelBufferRelease(picture);
  }
  VTCompressionSessionInvalidate(session);
  CFRelease(session);
  if (failed) units.clear();
  return units;
}

// ---- The seeds parse: otherwise their mutations would stop at the first check ----

void HevcSeedsParse(const std::vector<Bytes>& real_320x240, const std::vector<Bytes>& real_322x242) {
  CHECK(real_320x240.size() >= 2 && real_322x242.size() >= 1);
  rdx_hevc::ParameterSets sets;
  rdx_present::DirectIngest ingest;
  for (size_t i = 0; i < real_320x240.size(); ++i) {
    const Bytes& bytes = real_320x240[i];
    rdx_hevc::AccessUnit unit;
    CHECK(rdx_hevc::AnalyzeAccessUnit(bytes.data(), bytes.size(), sets, unit) == rdx_h264::Analysis::kOk);
    CHECK(unit.irap == (i == 0) && unit.sps.width == 320 && unit.sps.height == 240);
    rdx_present::DirectJob job;
    CHECK(ingest.Ingest(rdx_present::kCodecHevc, bytes.data(), bytes.size(), 0, false, 0, job).action ==
          rdx_present::DirectAction::kDecode);
  }
  if (!real_322x242.empty()) {
    rdx_hevc::AccessUnit cropped;
    CHECK(rdx_hevc::AnalyzeAccessUnit(real_322x242[0].data(), real_322x242[0].size(), sets, cropped) ==
              rdx_h264::Analysis::kOk &&
          cropped.sps.width == 322 && cropped.sps.height == 242);
  }

  // Each written SPS takes its branch and still reads to the colour at its end.
  HevcSpsSpec plain;
  HevcSpsSpec full;
  full.id = 3;
  full.vps_id = 2;
  full.sub_layers_minus1 = 2;
  full.ordering_for_each = full.scaling_lists = full.pcm = full.predicted_rps = full.long_term = true;
  full.vui = full.aspect_ratio_extended = true;
  full.reorder = 2;
  full.matrix = 9;
  for (const HevcSpsSpec& spec : {plain, full}) {
    const Bytes nal = MakeHevcSps(spec);
    const auto sps = rdx_hevc::ParseSps(rdx_h264::Nal{nal.data(), nal.size(), 0});
    CHECK(sps && sps->id == spec.id && sps->vps_id == spec.vps_id && sps->width == 1920 && sps->height == 1080);
    CHECK(sps && sps->max_num_reorder_pics == spec.reorder && sps->has_colour == spec.vui);
    CHECK(sps && sps->matrix == (spec.vui ? spec.matrix : 2));
  }
}

void H264SeedsParse(const std::vector<Bytes>& real) {
  CHECK(real.size() >= 2);
  rdx_h264::ParameterSets sets;
  for (size_t i = 0; i < real.size(); ++i) {
    rdx_h264::AccessUnit unit;
    CHECK(rdx_h264::AnalyzeAccessUnit(real[i].data(), real[i].size(), sets, unit) == rdx_h264::Analysis::kOk);
    CHECK(unit.idr == (i == 0) && unit.sps.width == 320 && unit.sps.height == 240);
  }
}

// ---- Mutation ----

uint64_t state = 0x9e3779b97f4a7c15ULL;
uint64_t Next() {
  state ^= state << 13;
  state ^= state >> 7;
  state ^= state << 17;
  return state;
}

// One parser's entry points on one input, with the state they keep across a stream; the result does not matter,
// memory safety does.
struct Target {
  virtual ~Target() = default;
  virtual void Exercise(const uint8_t* data, size_t size) = 0;
};

class H264Target : public Target {
 public:
  void Exercise(const uint8_t* data, size_t size) override {
    rdx_present::DirectJob job;
    ingest_.Ingest(rdx_present::kCodecH264, data, size, size % 18, size % 7 == 0, 0, job);
    rdx_h264::AccessUnit unit;
    if (rdx_h264::AnalyzeAccessUnit(data, size, sets_, unit) == rdx_h264::Analysis::kOk) {
      tracker_.Accept(unit.idr, unit.slice.frame_num, unit.first_slice->ref_idc, unit.sps.log2_max_frame_num);
      CHECK(rdx_h264::ToAvcc(unit).size() == unit.avcc_size);
    }
    std::vector<rdx_h264::Nal> nals;
    if (rdx_h264::SplitAnnexB(data, size, nals))
      for (const rdx_h264::Nal& nal : nals) {
        rdx_h264::ParseSps(nal.data, nal.size);
        rdx_h264::ParsePps(nal.data, nal.size);
      }
  }

 private:
  rdx_present::DirectIngest ingest_;
  rdx_h264::ParameterSets sets_;
  rdx_h264::FrameNumTracker tracker_;
};

class HevcTarget : public Target {
 public:
  void Exercise(const uint8_t* data, size_t size) override {
    rdx_present::DirectJob job;
    if (size % 101 == 0) ingest_.Restart();
    ingest_.Ingest(rdx_present::kCodecHevc, data, size, size % 18, size % 7 == 0, 0, job);
    rdx_hevc::AccessUnit unit;
    if (rdx_hevc::AnalyzeAccessUnit(data, size, sets_, unit) == rdx_h264::Analysis::kOk) {
      CHECK(rdx_hevc::ToAvcc(unit).size() == unit.avcc_size);
      CHECK(unit.sps.width > 0 && unit.sps.width <= rdx_h264::kMaxDimension && unit.sps.height > 0 &&
            unit.sps.height <= rdx_h264::kMaxDimension);
    }
    // The SPS parser on every NAL unit, whatever its type says, as long as it has its two-byte header and a payload.
    std::vector<rdx_h264::Nal> nals;
    if (rdx_h264::SplitAnnexB(data, size, nals))
      for (const rdx_h264::Nal& nal : nals)
        if (nal.size >= 3) rdx_hevc::ParseSps(nal);
  }

 private:
  rdx_present::DirectIngest ingest_;
  rdx_hevc::ParameterSets sets_;
};

// Copies into an exactly sized heap buffer so AddressSanitizer sees any read past the end.
void ExerciseExact(Target& target, const Bytes& bytes, size_t length) {
  const Bytes exact(bytes.begin(), bytes.begin() + long(length));
  target.Exercise(exact.empty() ? nullptr : exact.data(), exact.size());
}

// Every truncation of each seed (a sample of them for a large one), then `per_seed` mutations: bit flips, byte
// replacements, deletions and planted start codes. Seeds are kept in stream order, so the parameter sets of a key
// frame are known to the frames after it.
size_t Mutations(Target& target, const std::vector<Bytes>& seeds, size_t per_seed) {
  size_t cases = 0;
  for (const Bytes& seed : seeds) {
    for (size_t length = 0; length <= seed.size(); length += seed.size() > 4096 ? seed.size() / 1024 + 1 : 1) {
      ExerciseExact(target, seed, length);
      ++cases;
    }
    for (size_t i = 0; i < per_seed; ++i) {
      Bytes mutated = seed;
      const int edits = 1 + int(Next() % 8);
      for (int e = 0; e < edits && !mutated.empty(); ++e) {
        const size_t at = Next() % mutated.size();
        switch (Next() % 4) {
          case 0: mutated[at] ^= uint8_t(1u << (Next() % 8)); break;
          case 1: mutated[at] = uint8_t(Next()); break;
          case 2: mutated.erase(mutated.begin() + long(at)); break;
          default: mutated.insert(mutated.begin() + long(at), {0, 0, 1}); break;
        }
      }
      ExerciseExact(target, mutated, mutated.size());
      ++cases;
    }
  }
  return cases;
}

// Random bytes with start codes and NAL headers planted, so the parsers get past the first checks.
size_t RandomInputs(Target& target, size_t count, const std::vector<Bytes>& headers) {
  for (size_t i = 0; i < count; ++i) {
    Bytes bytes(Next() % 512);
    for (auto& byte : bytes) byte = uint8_t(Next());
    for (size_t k = 0; k + 5 < bytes.size(); k += 1 + Next() % 64) {
      const Bytes& header = headers[Next() % headers.size()];
      bytes[k] = 0;
      bytes[k + 1] = 0;
      bytes[k + 2] = 1;
      std::copy(header.begin(), header.end(), bytes.begin() + long(k + 3));
    }
    ExerciseExact(target, bytes, bytes.size());
  }
  return count;
}

// Captured access units, one per file with the given extension, in name order (stream order).
std::vector<Bytes> ReadUnits(const char* directory, const std::string& extension) {
  std::vector<Bytes> units;
  std::vector<std::string> names;
  DIR* dir = opendir(directory);
  if (!dir) return units;
  while (dirent* entry = readdir(dir)) {
    const std::string name = entry->d_name;
    if (name.size() > extension.size() && name.compare(name.size() - extension.size(), extension.size(), extension) == 0)
      names.push_back(name);
  }
  closedir(dir);
  std::sort(names.begin(), names.end());
  for (const std::string& name : names) {
    FILE* file = std::fopen((std::string(directory) + "/" + name).c_str(), "rb");
    if (!file) continue;
    Bytes bytes;
    uint8_t buffer[65536];
    size_t read;
    while ((read = std::fread(buffer, 1, sizeof(buffer), file)) > 0) bytes.insert(bytes.end(), buffer, buffer + read);
    std::fclose(file);
    units.push_back(std::move(bytes));
  }
  return units;
}

template <typename T>
std::vector<T> Joined(std::initializer_list<std::vector<T>> lists) {
  std::vector<T> out;
  for (const auto& list : lists) out.insert(out.end(), list.begin(), list.end());
  return out;
}

size_t HevcCases(const char* directory) {
  const std::vector<Bytes> real = Encode(4, kCMVideoCodecType_HEVC, 320, 240);
  const std::vector<Bytes> cropped = Encode(2, kCMVideoCodecType_HEVC, 322, 242);
  const std::vector<Bytes> tagged = Encode(2, kCMVideoCodecType_HEVC, 640, 360, true);
  const std::vector<Bytes> reordered = Encode(4, kCMVideoCodecType_HEVC, 320, 240, false, true);
  HevcSeedsParse(real, cropped);
  CHECK(!tagged.empty() && !reordered.empty());
  HevcSpsSpec full;
  full.id = 3;
  full.vps_id = 2;
  full.sub_layers_minus1 = 2;
  full.ordering_for_each = full.scaling_lists = full.pcm = full.predicted_rps = full.long_term = true;
  full.vui = full.aspect_ratio_extended = true;
  HevcSpsSpec wide;
  wide.chroma_format_idc = 3;
  wide.vui = true;
  const std::vector<Bytes> written = {
      AnnexB({MakeVps(0), MakeHevcSps({}), MakeHevcPps(0, 0), MakeHevcSlice(19, 0)}),
      AnnexB({MakeHevcSlice(1, 0)}, false),
      AnnexB({MakeVps(2), MakeHevcSps(full), MakeHevcPps(9, 3), MakeHevcSlice(20, 9), MakeHevcSlice(21, 9)}),
      AnnexB({MakeVps(0), MakeHevcSps(wide), MakeHevcPps(1, 0), MakeHevcSlice(16, 1)}),
  };
  const std::vector<Bytes> headers = {HevcHeader(rdx_hevc::kVps), HevcHeader(rdx_hevc::kSps),
                                      HevcHeader(rdx_hevc::kPps), HevcHeader(19),
                                      HevcHeader(1),              HevcHeader(39)};
  HevcTarget target;
  size_t cases = Mutations(target, Joined({real, cropped, tagged, reordered}), 4000);
  cases += Mutations(target, written, 8000);
  cases += RandomInputs(target, 40000, headers);
  const std::vector<Bytes> captured = directory ? ReadUnits(directory, ".h265") : std::vector<Bytes>{};
  cases += Mutations(target, captured, 400);
  std::printf("hevc-parse: %zu cases from %zu encoded, %zu written and %zu captured units\n", cases,
              real.size() + cropped.size() + tagged.size() + reordered.size(), written.size(), captured.size());
  return cases;
}

size_t H264Cases(const char* directory) {
  const std::vector<Bytes> real = Encode(4, kCMVideoCodecType_H264, 320, 240);
  const std::vector<Bytes> cropped = Encode(2, kCMVideoCodecType_H264, 322, 242, true);
  H264SeedsParse(real);
  CHECK(!cropped.empty());
  const std::vector<Bytes> written = {
      AnnexB({MakeSps({}), MakePps(0, 0), MakeSlice(true, 0, 4)}),
      AnnexB({MakeSps({100, 3, 3456, 2234, 8, true}), MakePps(7, 3), MakeSlice(true, 0, 8, 3, 7)}),
      AnnexB({MakeSlice(false, 1, 4)}, false),
  };
  const std::vector<Bytes> headers = {{0x67}, {0x68}, {0x65}, {0x41}, {0x06}, {0x09}};
  H264Target target;
  size_t cases = Mutations(target, Joined({real, cropped}), 3000);
  cases += Mutations(target, written, 15000);
  cases += RandomInputs(target, 40000, headers);
  const std::vector<Bytes> captured = directory ? ReadUnits(directory, ".h264") : std::vector<Bytes>{};
  cases += Mutations(target, captured, 400);
  std::printf("h264-parse: %zu cases from %zu encoded, %zu written and %zu captured units\n", cases,
              real.size() + cropped.size(), written.size(), captured.size());
  return cases;
}

}  // namespace

int main(int argc, char** argv) {
  @autoreleasepool {
    const char* directory = argc > 1 ? argv[1] : nullptr;
    const size_t hevc = HevcCases(directory);
    const size_t h264 = H264Cases(directory);
    CHECK(hevc >= kRequiredCases && h264 >= kRequiredCases);
    std::printf("parse mutation: %d failures\n", failures);
    return failures == 0 ? 0 : 1;
  }
}
