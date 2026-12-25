// Bounds-checked H.264 Annex-B, SPS, PPS and slice-header parsing for the macOS native presenter.
// Every input byte is untrusted: frames arrive from the network through Chromium's encoded-frame tee.
// Pure C++ with no platform dependencies, so the sanitizer test binary builds it on its own.
#pragma once

#include <array>
#include <cstddef>
#include <cstdint>
#include <map>
#include <optional>
#include <vector>

namespace rdx_h264 {

constexpr size_t kMaxNalUnits = 1024;
constexpr size_t kMaxParameterSetBytes = 1024;
constexpr uint32_t kMaxDimension = 8192;

enum NalType : uint8_t { kSlice = 1, kIdr = 5, kSei = 6, kSps = 7, kPps = 8, kAud = 9 };

struct Nal {
  const uint8_t* data = nullptr;  // First byte is the NAL header.
  size_t size = 0;
  uint8_t type = 0;
  uint8_t ref_idc = 0;
};

// Splits an Annex-B byte stream at 3- or 4-byte start codes. Returns false for data that does not start
// with a start code, an empty or forbidden-bit NAL, or more than kMaxNalUnits units.
inline bool SplitAnnexB(const uint8_t* data, size_t size, std::vector<Nal>& out) {
  out.clear();
  if (!data || size < 4) return false;
  auto start_code = [&](size_t at) -> size_t {
    if (at + 3 <= size && data[at] == 0 && data[at + 1] == 0 && data[at + 2] == 1) return 3;
    if (at + 4 <= size && data[at] == 0 && data[at + 1] == 0 && data[at + 2] == 0 && data[at + 3] == 1) return 4;
    return 0;
  };
  size_t first = start_code(0);
  if (!first) return false;
  size_t begin = first;
  size_t i = begin;
  while (true) {
    size_t next = size;
    size_t next_len = 0;
    for (; i + 3 <= size; ++i) {
      if (data[i] == 0 && data[i + 1] == 0 && (data[i + 2] == 1 || (i + 4 <= size && data[i + 2] == 0 && data[i + 3] == 1))) {
        next = i;
        next_len = data[i + 2] == 1 ? 3 : 4;
        break;
      }
    }
    size_t end = next;
    // Trailing zero bytes belong to the next start code or to padding, not to the NAL.
    while (end > begin && data[end - 1] == 0) --end;
    if (end <= begin) return false;
    if (out.size() == kMaxNalUnits) return false;
    const uint8_t header = data[begin];
    if (header & 0x80) return false;
    out.push_back({data + begin, end - begin, static_cast<uint8_t>(header & 0x1f), static_cast<uint8_t>((header >> 5) & 3)});
    if (next == size) break;
    begin = next + next_len;
    i = begin;
    if (begin >= size) return false;
  }
  return true;
}

// Removes emulation-prevention bytes (00 00 03) from a NAL payload, skipping the header byte.
inline std::vector<uint8_t> Unescape(const uint8_t* nal, size_t size, size_t limit) {
  std::vector<uint8_t> rbsp;
  if (size < 2) return rbsp;
  const size_t end = size < limit ? size : limit;
  rbsp.reserve(end);
  int zeros = 0;
  for (size_t i = 1; i < end; ++i) {
    const uint8_t byte = nal[i];
    if (zeros >= 2 && byte == 3) { zeros = 0; continue; }
    zeros = byte == 0 ? zeros + 1 : 0;
    rbsp.push_back(byte);
  }
  return rbsp;
}

class BitReader {
 public:
  BitReader(const uint8_t* data, size_t size) : data_(data), bits_(size * 8) {}
  bool ok() const { return ok_; }
  void Fail() { ok_ = false; }
  uint32_t Bit() {
    if (!ok_ || pos_ >= bits_) { ok_ = false; return 0; }
    const uint32_t bit = (data_[pos_ >> 3] >> (7 - (pos_ & 7))) & 1;
    ++pos_;
    return bit;
  }
  uint32_t Bits(int count) {
    uint32_t value = 0;
    for (int i = 0; i < count; ++i) value = (value << 1) | Bit();
    return value;
  }
  // Exp-Golomb; anything longer than 31 leading zeros is invalid in H.264 and ends the parse.
  uint32_t Ue() {
    int zeros = 0;
    while (ok_ && Bit() == 0) {
      if (++zeros > 31) { ok_ = false; return 0; }
    }
    if (!ok_) return 0;
    const uint64_t value = (uint64_t{1} << zeros) - 1 + Bits(zeros);
    if (value > 0xfffffffeULL) { ok_ = false; return 0; }
    return static_cast<uint32_t>(value);
  }
  int32_t Se() {
    const uint32_t code = Ue();
    return code & 1 ? static_cast<int32_t>((code + 1) / 2) : -static_cast<int32_t>(code / 2);
  }
  // Fails the reader unless value <= maximum, so callers can chain reads and check ok() once.
  uint32_t UeMax(uint32_t maximum) {
    const uint32_t value = Ue();
    if (value > maximum) ok_ = false;
    return ok_ ? value : 0;
  }

 private:
  const uint8_t* data_;
  size_t bits_;
  size_t pos_ = 0;
  bool ok_ = true;
};

struct Sps {
  uint32_t id = 0;
  uint32_t profile_idc = 0;
  uint32_t chroma_format_idc = 1;
  bool separate_colour_plane = false;
  uint32_t log2_max_frame_num = 4;
  uint32_t width = 0;
  uint32_t height = 0;
  bool frame_mbs_only = true;
  // Video signal description from the VUI, when present.
  bool has_colour = false;
  bool full_range = false;
  uint32_t colour_primaries = 2, transfer = 2, matrix = 2;
};

struct Pps {
  uint32_t id = 0;
  uint32_t sps_id = 0;
};

inline bool SkipScalingList(BitReader& reader, int size) {
  int32_t last = 8, next = 8;
  for (int j = 0; j < size; ++j) {
    if (next != 0) {
      const int32_t delta = reader.Se();
      if (!reader.ok() || delta < -128 || delta > 127) return false;
      next = (last + delta + 256) % 256;
    }
    last = next == 0 ? last : next;
  }
  return reader.ok();
}

inline std::optional<Sps> ParseSps(const uint8_t* nal, size_t size) {
  if (!nal || size < 4 || size > kMaxParameterSetBytes || (nal[0] & 0x1f) != kSps) return std::nullopt;
  const std::vector<uint8_t> rbsp = Unescape(nal, size, kMaxParameterSetBytes);
  BitReader r(rbsp.data(), rbsp.size());
  Sps sps;
  sps.profile_idc = r.Bits(8);
  r.Bits(16);  // Constraint flags and level_idc.
  sps.id = r.UeMax(31);
  static constexpr std::array<uint32_t, 12> kHighProfiles{100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134};
  bool high = false;
  for (uint32_t profile : kHighProfiles) high = high || profile == sps.profile_idc;
  if (high) {
    sps.chroma_format_idc = r.UeMax(3);
    if (sps.chroma_format_idc == 3) sps.separate_colour_plane = r.Bit();
    r.UeMax(6);  // bit_depth_luma_minus8
    r.UeMax(6);  // bit_depth_chroma_minus8
    r.Bit();     // qpprime_y_zero_transform_bypass_flag
    if (r.Bit()) {
      const int lists = sps.chroma_format_idc == 3 ? 12 : 8;
      for (int i = 0; i < lists && r.ok(); ++i)
        if (r.Bit() && !SkipScalingList(r, i < 6 ? 16 : 64)) return std::nullopt;
    }
  }
  sps.log2_max_frame_num = r.UeMax(12) + 4;
  const uint32_t poc_type = r.UeMax(2);
  if (poc_type == 0) {
    r.UeMax(12);  // log2_max_pic_order_cnt_lsb_minus4
  } else if (poc_type == 1) {
    r.Bit();
    r.Se();
    r.Se();
    const uint32_t cycle = r.UeMax(255);
    for (uint32_t i = 0; i < cycle && r.ok(); ++i) r.Se();
  }
  r.UeMax(32);  // max_num_ref_frames
  r.Bit();      // gaps_in_frame_num_value_allowed_flag
  const uint32_t width_mbs = r.UeMax(kMaxDimension / 16 - 1) + 1;
  const uint32_t height_units = r.UeMax(kMaxDimension / 16 - 1) + 1;
  sps.frame_mbs_only = r.Bit();
  if (!sps.frame_mbs_only) r.Bit();  // mb_adaptive_frame_field_flag
  r.Bit();                           // direct_8x8_inference_flag
  uint32_t crop_left = 0, crop_right = 0, crop_top = 0, crop_bottom = 0;
  if (r.Bit()) {
    crop_left = r.UeMax(kMaxDimension);
    crop_right = r.UeMax(kMaxDimension);
    crop_top = r.UeMax(kMaxDimension);
    crop_bottom = r.UeMax(kMaxDimension);
  }
  if (!r.ok()) return std::nullopt;
  const uint32_t frame_height_mbs = height_units * (sps.frame_mbs_only ? 1 : 2);
  const uint32_t chroma = sps.separate_colour_plane ? 0 : sps.chroma_format_idc;
  const uint32_t crop_x = chroma == 1 || chroma == 2 ? 2 : 1;
  const uint32_t crop_y = (chroma == 1 ? 2 : 1) * (sps.frame_mbs_only ? 1 : 2);
  const uint64_t full_width = uint64_t{width_mbs} * 16, full_height = uint64_t{frame_height_mbs} * 16;
  const uint64_t cut_x = uint64_t{crop_x} * (uint64_t{crop_left} + crop_right);
  const uint64_t cut_y = uint64_t{crop_y} * (uint64_t{crop_top} + crop_bottom);
  if (full_width > kMaxDimension || full_height > kMaxDimension || cut_x >= full_width || cut_y >= full_height) return std::nullopt;
  sps.width = static_cast<uint32_t>(full_width - cut_x);
  sps.height = static_cast<uint32_t>(full_height - cut_y);
  if (r.Bit()) {  // vui_parameters_present_flag
    if (r.Bit()) {  // aspect_ratio_info_present_flag
      if (r.Bits(8) == 255) r.Bits(32);
    }
    if (r.Bit()) r.Bit();  // overscan
    if (r.Bit()) {         // video_signal_type_present_flag
      r.Bits(3);
      sps.full_range = r.Bit();
      if (r.Bit()) {
        sps.has_colour = true;
        sps.colour_primaries = r.Bits(8);
        sps.transfer = r.Bits(8);
        sps.matrix = r.Bits(8);
      }
    }
    // The rest of the VUI does not affect presentation; a truncated tail after the colour fields is tolerated.
    if (!r.ok()) { sps.has_colour = false; sps.full_range = false; }
  }
  return sps;
}

inline std::optional<Pps> ParsePps(const uint8_t* nal, size_t size) {
  if (!nal || size < 2 || size > kMaxParameterSetBytes || (nal[0] & 0x1f) != kPps) return std::nullopt;
  const std::vector<uint8_t> rbsp = Unescape(nal, size, 16);
  BitReader r(rbsp.data(), rbsp.size());
  Pps pps;
  pps.id = r.UeMax(255);
  pps.sps_id = r.UeMax(31);
  if (!r.ok()) return std::nullopt;
  return pps;
}

struct SliceHeader {
  uint32_t first_mb = 0;
  uint32_t slice_type = 0;
  uint32_t pps_id = 0;
  uint32_t frame_num = 0;
};

// Reads the slice header up to frame_num. The SPS lookup gives log2_max_frame_num and separate_colour_plane.
template <typename SpsForPps>
std::optional<SliceHeader> ParseSliceHeader(const uint8_t* nal, size_t size, SpsForPps&& sps_for_pps) {
  if (!nal || size < 2) return std::nullopt;
  const uint8_t type = nal[0] & 0x1f;
  if (type != kSlice && type != kIdr) return std::nullopt;
  const std::vector<uint8_t> rbsp = Unescape(nal, size, 32);
  BitReader r(rbsp.data(), rbsp.size());
  SliceHeader slice;
  slice.first_mb = r.UeMax((kMaxDimension / 16) * (kMaxDimension / 16));
  slice.slice_type = r.UeMax(9);
  slice.pps_id = r.UeMax(255);
  if (!r.ok()) return std::nullopt;
  const Sps* sps = sps_for_pps(slice.pps_id);
  if (!sps) return std::nullopt;
  if (sps->separate_colour_plane) r.Bits(2);
  slice.frame_num = r.Bits(static_cast<int>(sps->log2_max_frame_num));
  if (!r.ok()) return std::nullopt;
  return slice;
}

// H.264 8.2.5.2: a picture's frame_num equals PrevRefFrameNum or (PrevRefFrameNum + 1) % MaxFrameNum.
// PrevRefFrameNum follows reference pictures only; an IDR resets it.
class FrameNumTracker {
 public:
  void Reset() { valid_ = false; }
  // Returns false when a reference picture is missing.
  bool Accept(bool idr, uint32_t frame_num, uint8_t ref_idc, uint32_t log2_max_frame_num) {
    const uint32_t max_frame_num = 1u << log2_max_frame_num;
    if (idr) {
      valid_ = true;
      prev_ref_ = frame_num;
      return true;
    }
    if (!valid_) return false;
    if (frame_num != prev_ref_ && frame_num != (prev_ref_ + 1) % max_frame_num) {
      valid_ = false;
      return false;
    }
    if (ref_idc != 0) prev_ref_ = frame_num;
    return true;
  }

 private:
  bool valid_ = false;
  uint32_t prev_ref_ = 0;
};

// Parameter sets seen so far on this stream, by id, with their raw NAL bytes for the format description.
struct ParameterSets {
  std::map<uint32_t, Sps> sps;
  std::map<uint32_t, Pps> pps;
  std::map<uint32_t, std::vector<uint8_t>> sps_bytes, pps_bytes;
};

struct AccessUnit {
  std::vector<Nal> nals;
  bool idr = false;
  const Nal* first_slice = nullptr;
  SliceHeader slice;
  Sps sps;
  uint32_t sps_id = 0, pps_id = 0;
  size_t avcc_size = 0;
};

enum class Analysis { kOk, kInvalid, kMissingParameterSets };

// Splits one Annex-B access unit, records its SPS and PPS, and reads the first slice's header against them.
// kMissingParameterSets means the slice refers to a PPS or SPS this stream has not carried.
inline Analysis AnalyzeAccessUnit(const uint8_t* data, size_t size, ParameterSets& sets, AccessUnit& unit) {
  unit = AccessUnit{};
  if (!SplitAnnexB(data, size, unit.nals)) return Analysis::kInvalid;
  for (const Nal& nal : unit.nals) {
    if (nal.type == kSps) {
      auto sps = ParseSps(nal.data, nal.size);
      if (!sps) return Analysis::kInvalid;
      sets.sps[sps->id] = *sps;
      sets.sps_bytes[sps->id].assign(nal.data, nal.data + nal.size);
    } else if (nal.type == kPps) {
      auto pps = ParsePps(nal.data, nal.size);
      if (!pps) return Analysis::kInvalid;
      sets.pps[pps->id] = *pps;
      sets.pps_bytes[pps->id].assign(nal.data, nal.data + nal.size);
    } else if (nal.type == kSlice || nal.type == kIdr) {
      unit.idr = unit.idr || nal.type == kIdr;
      if (!unit.first_slice) unit.first_slice = &nal;
      unit.avcc_size += 4 + nal.size;
    }
  }
  if (!unit.first_slice) return Analysis::kInvalid;
  bool missing = false;
  auto slice = ParseSliceHeader(unit.first_slice->data, unit.first_slice->size, [&](uint32_t pps_id) -> const Sps* {
    auto pps = sets.pps.find(pps_id);
    auto sps = pps == sets.pps.end() ? sets.sps.end() : sets.sps.find(pps->second.sps_id);
    if (sps == sets.sps.end()) { missing = true; return nullptr; }
    unit.pps_id = pps_id;
    unit.sps_id = pps->second.sps_id;
    unit.sps = sps->second;
    return &sps->second;
  });
  if (!slice) return missing ? Analysis::kMissingParameterSets : Analysis::kInvalid;
  unit.slice = *slice;
  return Analysis::kOk;
}

// The unit's slices as length-prefixed (AVCC) NAL units, the form a CMSampleBuffer carries.
inline std::vector<uint8_t> ToAvcc(const AccessUnit& unit) {
  std::vector<uint8_t> avcc;
  avcc.reserve(unit.avcc_size);
  for (const Nal& nal : unit.nals) {
    if (nal.type != kSlice && nal.type != kIdr) continue;
    const uint32_t length = static_cast<uint32_t>(nal.size);
    const uint8_t prefix[4] = {uint8_t(length >> 24), uint8_t(length >> 16), uint8_t(length >> 8), uint8_t(length)};
    avcc.insert(avcc.end(), prefix, prefix + 4);
    avcc.insert(avcc.end(), nal.data, nal.data + nal.size);
  }
  return avcc;
}

}  // namespace rdx_h264
