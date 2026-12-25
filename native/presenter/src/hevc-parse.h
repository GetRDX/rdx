// Bounds-checked HEVC Annex-B, VPS, SPS, PPS and slice-header parsing for the Direct media presenter
// (docs/direct.md §3.4). Every input byte is untrusted: frames arrive from the network. Pure C++ with no platform
// dependencies, so the sanitizer test binary builds it on its own. It shares the start-code splitting, the unescaping
// and the bit reader of h264-parse.h; only the NAL header (two bytes) and the syntax differ.
#pragma once

#include <algorithm>

#include "h264-parse.h"

namespace rdx_hevc {

using rdx_h264::Analysis;
using rdx_h264::BitReader;
using rdx_h264::Nal;

enum NalType : uint8_t { kIrapFirst = 16, kIrapLast = 21, kVps = 32, kSps = 33, kPps = 34 };

constexpr uint32_t kMaxVpsId = 15, kMaxSpsId = 15, kMaxPpsId = 63;
constexpr uint32_t kMaxSubLayersMinus1 = 6;
constexpr uint32_t kMaxShortTermRefPicSets = 64, kMaxDeltaPics = 16, kMaxLongTermRefPics = 32;
// Enough of a slice segment header for the fields read here.
constexpr size_t kSliceHeaderBytes = 32;

// The NAL unit type of the two-byte HEVC header (H.265 7.3.1.2).
inline uint8_t TypeOf(const Nal& nal) { return static_cast<uint8_t>((nal.data[0] >> 1) & 0x3f); }

// Slices of the types H.265 defines (Table 7-1): trailing, leading and sub-layer pictures 0-9, IRAP 16-21. The
// reserved VCL types are refused.
inline bool IsSlice(uint8_t type) { return type <= 9 || (type >= kIrapFirst && type <= kIrapLast); }

struct Sps {
  uint32_t id = 0, vps_id = 0, width = 0, height = 0;
  // Chroma subsampling (H.265 Table 6-1: 0 mono, 1 4:2:0, 2 4:2:2, 3 4:4:4) and sample bit depth.
  uint32_t chroma_format_idc = 1;
  uint32_t bit_depth = 8;
  // Video signal description from the VUI, when present: matrix_coeffs (H.265 Table E.5) and the range.
  bool has_colour = false;
  bool full_range = false;
  uint32_t matrix = 2;
  // sps_max_num_reorder_pics of the highest sub-layer: how many pictures a decoder may hold back for reordering.
  // Unknown when the SPS's sub-layer ordering cannot be read.
  std::optional<uint32_t> max_num_reorder_pics;
};

// Parameter sets seen so far on this stream, by id, with their raw NAL bytes for the format description.
struct ParameterSets {
  std::map<uint32_t, Sps> sps;
  std::map<uint32_t, uint32_t> sps_of_pps;
  std::map<uint32_t, std::vector<uint8_t>> vps_bytes, sps_bytes, pps_bytes;
};

struct AccessUnit {
  std::vector<Nal> nals;
  bool irap = false;
  Sps sps;
  uint32_t vps_id = 0, sps_id = 0, pps_id = 0;
  size_t avcc_size = 0;
};

// The payload after the two header bytes, without emulation-prevention bytes.
inline std::vector<uint8_t> Payload(const Nal& nal, size_t limit) {
  return rdx_h264::Unescape(nal.data + 1, nal.size - 1, limit);
}

// profile_tier_level(1, max_sub_layers_minus1) (H.265 7.3.3), skipped.
inline bool SkipProfileTierLevel(BitReader& reader, uint32_t max_sub_layers_minus1) {
  // General profile space to the general level: 2 + 1 + 5 + 32 + 4 + 43 + 1 + 8 bits.
  for (const int bits : {8, 32, 4, 32, 11, 1, 8}) reader.Bits(bits);
  bool profile_present[kMaxSubLayersMinus1] = {}, level_present[kMaxSubLayersMinus1] = {};
  for (uint32_t i = 0; i < max_sub_layers_minus1; ++i) {
    profile_present[i] = reader.Bit() != 0;
    level_present[i] = reader.Bit() != 0;
  }
  if (max_sub_layers_minus1 > 0)
    for (uint32_t i = max_sub_layers_minus1; i < 8; ++i) reader.Bits(2);
  for (uint32_t i = 0; i < max_sub_layers_minus1; ++i) {
    if (profile_present[i])
      for (const int bits : {8, 32, 4, 32, 11, 1}) reader.Bits(bits);
    if (level_present[i]) reader.Bits(8);
  }
  return reader.ok();
}

// scaling_list_data() (H.265 7.3.4), skipped.
inline void SkipScalingListData(BitReader& reader) {
  for (uint32_t size_id = 0; size_id < 4 && reader.ok(); ++size_id) {
    for (uint32_t matrix_id = 0; matrix_id < 6 && reader.ok(); matrix_id += size_id == 3 ? 3 : 1) {
      if (!reader.Bit()) {  // scaling_list_pred_mode_flag
        reader.Ue();        // scaling_list_pred_matrix_id_delta
        continue;
      }
      const uint32_t coefficients = std::min(64u, 1u << (4 + (size_id << 1)));
      if (size_id > 1) reader.Se();  // scaling_list_dc_coef_minus8
      for (uint32_t i = 0; i < coefficients && reader.ok(); ++i) reader.Se();
    }
  }
}

// The st_ref_pic_set(i) of an SPS (H.265 7.3.7), skipped. Each set's NumDeltaPocs is kept in `delta_pocs`, since a
// set predicted from the one before it has one flag, or two, for each of that set's pictures and one more.
inline void SkipShortTermRefPicSets(BitReader& reader, uint32_t count) {
  uint32_t delta_pocs[kMaxShortTermRefPicSets] = {};
  for (uint32_t index = 0; index < count && reader.ok(); ++index) {
    if (index != 0 && reader.Bit()) {  // inter_ref_pic_set_prediction_flag
      reader.Bit();                    // delta_rps_sign
      reader.Ue();                     // abs_delta_rps_minus1
      uint32_t pictures = 0;
      for (uint32_t j = 0; j <= delta_pocs[index - 1] && reader.ok(); ++j) {
        const bool used = reader.Bit() != 0;    // used_by_curr_pic_flag
        if (used || reader.Bit() != 0) ++pictures;  // use_delta_flag
      }
      delta_pocs[index] = std::min(pictures, 2 * kMaxDeltaPics);
      continue;
    }
    const uint32_t negative = reader.UeMax(kMaxDeltaPics), positive = reader.UeMax(kMaxDeltaPics);
    for (uint32_t i = 0; i < negative + positive && reader.ok(); ++i) {
      reader.Ue();   // delta_poc_s0_minus1 or delta_poc_s1_minus1
      reader.Bit();  // used_by_curr_pic_s0_flag or used_by_curr_pic_s1_flag
    }
    delta_pocs[index] = negative + positive;
  }
}

// The VUI's video signal type (H.265 E.2.1), which comes before everything else of the VUI that matters here.
inline void ReadVuiColour(BitReader& reader, Sps& sps) {
  if (reader.Bit()) {                           // aspect_ratio_info_present_flag
    if (reader.Bits(8) == 255) reader.Bits(32);  // aspect_ratio_idc, sar_width and sar_height
  }
  if (reader.Bit()) reader.Bit();  // overscan_info_present_flag, overscan_appropriate_flag
  if (!reader.Bit()) return;      // video_signal_type_present_flag
  reader.Bits(3);                 // video_format
  sps.full_range = reader.Bit() != 0;
  if (reader.Bit()) {  // colour_description_present_flag
    sps.has_colour = true;
    reader.Bits(8);  // colour_primaries
    reader.Bits(8);  // transfer_characteristics
    sps.matrix = reader.Bits(8);
  }
}

// The rest of seq_parameter_set_rbsp after the conformance window, up to the VUI's colour (H.265 7.3.2.2.1): the
// reorder depth and the colour. Both only describe the stream, so a tail this cannot read leaves the depth unknown
// and the SPS untagged rather than refused, as for H.264.
inline void ReadSpsColour(BitReader& reader, uint32_t max_sub_layers_minus1, Sps& sps) {
  const uint32_t bit_depth_luma = reader.UeMax(8) + 8;    // bit_depth_luma_minus8
  const uint32_t bit_depth_chroma = reader.UeMax(8) + 8;  // bit_depth_chroma_minus8
  if (reader.ok()) sps.bit_depth = std::max(bit_depth_luma, bit_depth_chroma);
  const uint32_t poc_lsb_bits = reader.UeMax(12) + 4;
  const bool ordering_for_each = reader.Bit() != 0;  // sps_sub_layer_ordering_info_present_flag
  uint32_t reorder = 0;
  // The last one read is the highest sub-layer's, the one a decoder of the whole stream goes by.
  for (uint32_t i = ordering_for_each ? 0 : max_sub_layers_minus1; i <= max_sub_layers_minus1; ++i) {
    reader.Ue();            // sps_max_dec_pic_buffering_minus1
    reorder = reader.Ue();  // sps_max_num_reorder_pics
    reader.Ue();            // sps_max_latency_increase_plus1
  }
  if (reader.ok()) sps.max_num_reorder_pics = reorder;
  for (int i = 0; i < 6; ++i) reader.Ue();  // coding and transform block sizes, transform hierarchy depths
  if (reader.Bit() && reader.Bit()) SkipScalingListData(reader);  // scaling_list_enabled_flag, ..._data_present_flag
  reader.Bit();  // amp_enabled_flag
  reader.Bit();  // sample_adaptive_offset_enabled_flag
  if (reader.Bit()) {  // pcm_enabled_flag
    reader.Bits(8);    // pcm_sample_bit_depth_luma_minus1 and pcm_sample_bit_depth_chroma_minus1
    reader.Ue();       // log2_min_pcm_luma_coding_block_size_minus3
    reader.Ue();       // log2_diff_max_min_pcm_luma_coding_block_size
    reader.Bit();      // pcm_loop_filter_disabled_flag
  }
  SkipShortTermRefPicSets(reader, reader.UeMax(kMaxShortTermRefPicSets));
  if (reader.Bit()) {  // long_term_ref_pics_present_flag
    const uint32_t long_term = reader.UeMax(kMaxLongTermRefPics);
    for (uint32_t i = 0; i < long_term && reader.ok(); ++i) reader.Bits(static_cast<int>(poc_lsb_bits) + 1);
  }
  reader.Bit();  // sps_temporal_mvp_enabled_flag
  reader.Bit();  // strong_intra_smoothing_enabled_flag
  if (reader.ok() && reader.Bit()) ReadVuiColour(reader, sps);  // vui_parameters_present_flag
  if (!reader.ok()) {
    sps.has_colour = false;
    sps.full_range = false;
    sps.matrix = 2;
  }
}

// seq_parameter_set_rbsp (H.265 7.3.2.2.1): the ids, the picture's size, and its colour from the VUI.
inline std::optional<Sps> ParseSps(const Nal& nal) {
  const std::vector<uint8_t> rbsp = Payload(nal, rdx_h264::kMaxParameterSetBytes);
  BitReader reader(rbsp.data(), rbsp.size());
  Sps sps;
  sps.vps_id = reader.Bits(4);
  const uint32_t max_sub_layers_minus1 = reader.Bits(3);
  reader.Bit();  // sps_temporal_id_nesting_flag
  if (!reader.ok() || max_sub_layers_minus1 > kMaxSubLayersMinus1) return std::nullopt;
  if (!SkipProfileTierLevel(reader, max_sub_layers_minus1)) return std::nullopt;
  sps.id = reader.UeMax(kMaxSpsId);
  const uint32_t chroma_format_idc = reader.UeMax(3);
  sps.chroma_format_idc = chroma_format_idc;
  const bool separate_colour_plane = chroma_format_idc == 3 && reader.Bit() != 0;
  const uint32_t coded_width = reader.UeMax(rdx_h264::kMaxDimension);
  const uint32_t coded_height = reader.UeMax(rdx_h264::kMaxDimension);
  uint32_t left = 0, right = 0, top = 0, bottom = 0;
  if (reader.Bit()) {
    left = reader.UeMax(rdx_h264::kMaxDimension);
    right = reader.UeMax(rdx_h264::kMaxDimension);
    top = reader.UeMax(rdx_h264::kMaxDimension);
    bottom = reader.UeMax(rdx_h264::kMaxDimension);
  }
  if (!reader.ok()) return std::nullopt;
  // The window's offsets are in chroma samples (H.265 Table 6-1); a separate colour plane has none.
  const bool subsampled = !separate_colour_plane && (chroma_format_idc == 1 || chroma_format_idc == 2);
  const uint32_t unit_x = subsampled ? 2 : 1, unit_y = !separate_colour_plane && chroma_format_idc == 1 ? 2 : 1;
  const uint64_t cut_x = uint64_t{unit_x} * (uint64_t{left} + right), cut_y = uint64_t{unit_y} * (uint64_t{top} + bottom);
  if (cut_x >= coded_width || cut_y >= coded_height) return std::nullopt;
  sps.width = static_cast<uint32_t>(coded_width - cut_x);
  sps.height = static_cast<uint32_t>(coded_height - cut_y);
  ReadSpsColour(reader, max_sub_layers_minus1, sps);
  return sps;
}

// Records one parameter set; false for one that is malformed or too large.
inline bool Record(const Nal& nal, uint8_t type, ParameterSets& sets) {
  if (nal.size > rdx_h264::kMaxParameterSetBytes) return false;
  const std::vector<uint8_t> bytes(nal.data, nal.data + nal.size);
  if (type == kSps) {
    const std::optional<Sps> sps = ParseSps(nal);
    if (!sps) return false;
    sets.sps[sps->id] = *sps;
    sets.sps_bytes[sps->id] = bytes;
    return true;
  }
  const std::vector<uint8_t> rbsp = Payload(nal, 8);
  BitReader reader(rbsp.data(), rbsp.size());
  if (type == kVps) {
    const uint32_t id = reader.Bits(4);
    if (!reader.ok()) return false;
    sets.vps_bytes[id] = bytes;
    return true;
  }
  const uint32_t id = reader.UeMax(kMaxPpsId);
  const uint32_t sps_id = reader.UeMax(kMaxSpsId);
  if (!reader.ok()) return false;
  sets.sps_of_pps[id] = sps_id;
  sets.pps_bytes[id] = bytes;
  return true;
}

// The PPS a slice segment refers to (H.265 7.3.6.1), or nullopt for a header cut short.
inline std::optional<uint32_t> SlicePpsId(const Nal& nal, uint8_t type) {
  const std::vector<uint8_t> rbsp = Payload(nal, kSliceHeaderBytes);
  BitReader reader(rbsp.data(), rbsp.size());
  reader.Bit();  // first_slice_segment_in_pic_flag
  if (type >= kIrapFirst && type <= kIrapLast) reader.Bit();  // no_output_of_prior_pics_flag
  const uint32_t pps_id = reader.UeMax(kMaxPpsId);
  if (!reader.ok()) return std::nullopt;
  return pps_id;
}

// Splits one Annex-B access unit, records its VPS, SPS and PPS, and finds the parameter sets its first slice refers
// to. kMissingParameterSets means the slice refers to a set this stream has not carried.
inline Analysis AnalyzeAccessUnit(const uint8_t* data, size_t size, ParameterSets& sets, AccessUnit& unit) {
  unit = AccessUnit{};
  if (!rdx_h264::SplitAnnexB(data, size, unit.nals)) return Analysis::kInvalid;
  const Nal* first_slice = nullptr;
  uint8_t first_type = 0;
  for (const Nal& nal : unit.nals) {
    // A two-byte header with a nuh_temporal_id_plus1 that is not zero, and a payload.
    if (nal.size < 3 || (nal.data[1] & 7) == 0) return Analysis::kInvalid;
    const uint8_t type = TypeOf(nal);
    if (type == kVps || type == kSps || type == kPps) {
      if (!Record(nal, type, sets)) return Analysis::kInvalid;
    } else if (type < kVps) {
      if (!IsSlice(type)) return Analysis::kInvalid;
      unit.irap = unit.irap || type >= kIrapFirst;
      if (!first_slice) {
        first_slice = &nal;
        first_type = type;
      }
      unit.avcc_size += 4 + nal.size;
    }
  }
  if (!first_slice) return Analysis::kInvalid;
  const std::optional<uint32_t> pps_id = SlicePpsId(*first_slice, first_type);
  if (!pps_id) return Analysis::kInvalid;
  const auto pps = sets.sps_of_pps.find(*pps_id);
  const auto sps = pps == sets.sps_of_pps.end() ? sets.sps.end() : sets.sps.find(pps->second);
  if (sps == sets.sps.end() || !sets.vps_bytes.count(sps->second.vps_id)) return Analysis::kMissingParameterSets;
  unit.pps_id = *pps_id;
  unit.sps_id = sps->first;
  unit.vps_id = sps->second.vps_id;
  unit.sps = sps->second;
  return Analysis::kOk;
}

// The unit's slices as length-prefixed NAL units, the form a CMSampleBuffer carries.
inline std::vector<uint8_t> ToAvcc(const AccessUnit& unit) {
  std::vector<uint8_t> avcc;
  avcc.reserve(unit.avcc_size);
  for (const Nal& nal : unit.nals) {
    if (TypeOf(nal) >= kVps) continue;
    const uint32_t length = static_cast<uint32_t>(nal.size);
    const uint8_t prefix[4] = {uint8_t(length >> 24), uint8_t(length >> 16), uint8_t(length >> 8), uint8_t(length)};
    avcc.insert(avcc.end(), prefix, prefix + 4);
    avcc.insert(avcc.end(), nal.data, nal.data + nal.size);
  }
  return avcc;
}

}  // namespace rdx_hevc
