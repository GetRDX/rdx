// Bounds-checked AV1 OBU parsing for the Direct media presenters (docs/direct.md §3.4). Every input byte is untrusted:
// frames arrive from the network. Pure C++ with no platform dependencies, so the sanitizer test binary builds it on
// its own, and both the macOS/iOS and the Windows presenter share it.
//
// A frame is one temporal unit of OBUs in the low-overhead bitstream format (AV1 §5.2: every OBU has its size field),
// with its sequence header OBU first on every key frame. The parser reads the sequence header far enough for the
// decoder configuration record (`av1C`, AV1-ISOBMFF §2.3) and the picture size, and the first frame header far enough
// to tell a key frame. Temporal delimiter and padding OBUs are dropped from the sample a decoder is given, as
// AV1-ISOBMFF §2.4 asks of samples.
#pragma once

#include <algorithm>
#include <cstddef>
#include <cstdint>
#include <vector>

#include "h264-parse.h"

namespace rdx_av1 {

using rdx_h264::Analysis;
using rdx_h264::BitReader;
using rdx_h264::kMaxDimension;

enum ObuType : uint8_t {
  kSequenceHeader = 1,
  kTemporalDelimiter = 2,
  kFrameHeader = 3,
  kTileGroup = 4,
  kMetadata = 5,
  kFrame = 6,
  kRedundantFrameHeader = 7,
  kTileList = 8,
  kPadding = 15,
};

// The most OBUs one temporal unit may hold here; a frame of more is refused rather than walked without bound.
constexpr size_t kMaxObus = 4096;
// A sequence header is a few dozen bytes; one larger than this is refused.
constexpr size_t kMaxSequenceHeaderBytes = 1024;
// Enough of a frame header for the fields read here.
constexpr size_t kFrameHeaderBytes = 8;

struct Obu {
  uint8_t type = 0;
  // The whole OBU as it came: header, extension, size field and payload.
  const uint8_t* data = nullptr;
  size_t size = 0;
  // The payload after the size field.
  const uint8_t* payload = nullptr;
  size_t payload_size = 0;
};

// The fields of a sequence header (AV1 §5.5) that the decoder configuration record and the presenter need.
struct SequenceHeader {
  uint32_t profile = 0, level = 0, tier = 0;
  bool reduced_still_picture_header = false;
  bool frame_id_numbers_present = false;
  uint32_t width = 0, height = 0;
  bool high_bitdepth = false, twelve_bit = false, monochrome = false;
  bool subsampling_x = true, subsampling_y = true;
  uint32_t chroma_sample_position = 0;
  // Colour description, when present (AV1 §6.4.2): primaries, transfer and matrix, 2 for unspecified.
  bool has_colour = false;
  uint32_t primaries = 2, transfer = 2, matrix = 2;
  bool full_range = false;
};

// leb128() (AV1 §4.10.5): at most eight bytes, and a value that fits in 32 bits.
inline bool ReadLeb128(const uint8_t* data, size_t size, size_t& used, uint64_t& value) {
  value = 0;
  for (size_t i = 0; i < 8; ++i) {
    if (i >= size) return false;
    value |= uint64_t{data[i] & 0x7fu} << (7 * i);
    if (!(data[i] & 0x80)) {
      used = i + 1;
      return value <= 0xffffffffULL;
    }
  }
  return false;
}

// Splits a temporal unit into its OBUs. Every OBU must carry its size (the low-overhead format), the forbidden bit
// must be clear, and the OBUs must end exactly at the end of the unit.
inline bool SplitObus(const uint8_t* data, size_t size, std::vector<Obu>& obus) {
  obus.clear();
  size_t offset = 0;
  while (offset < size) {
    if (obus.size() >= kMaxObus) return false;
    const uint8_t header = data[offset];
    if (header & 0x80) return false;  // obu_forbidden_bit
    const bool has_extension = (header & 0x04) != 0;
    const bool has_size = (header & 0x02) != 0;
    if (!has_size) return false;
    size_t position = offset + 1 + (has_extension ? 1 : 0);
    if (position > size) return false;
    size_t used = 0;
    uint64_t payload_size = 0;
    if (!ReadLeb128(data + position, size - position, used, payload_size)) return false;
    position += used;
    if (payload_size > size - position) return false;
    Obu obu;
    obu.type = static_cast<uint8_t>((header >> 3) & 0x0f);
    obu.data = data + offset;
    obu.payload = data + position;
    obu.payload_size = static_cast<size_t>(payload_size);
    obu.size = position + obu.payload_size - offset;
    obus.push_back(obu);
    offset = position + obu.payload_size;
  }
  return !obus.empty();
}

// uvlc() (AV1 §4.10.3); 32 or more leading zeros is refused.
inline uint32_t ReadUvlc(BitReader& reader) {
  int zeros = 0;
  while (reader.ok() && reader.Bit() == 0) {
    if (++zeros >= 32) {
      reader.Fail();
      return 0;
    }
  }
  if (!reader.ok()) return 0;
  const uint64_t value = (uint64_t{1} << zeros) - 1 + reader.Bits(zeros);
  if (!reader.ok() || value > 0xffffffffULL) {
    reader.Fail();
    return 0;
  }
  return static_cast<uint32_t>(value);
}

// color_config() (AV1 §5.5.2).
inline void ReadColourConfig(BitReader& reader, SequenceHeader& header) {
  header.high_bitdepth = reader.Bit() != 0;
  if (header.profile == 2 && header.high_bitdepth) header.twelve_bit = reader.Bit() != 0;
  const uint32_t bit_depth = header.high_bitdepth ? (header.twelve_bit ? 12 : 10) : 8;
  header.monochrome = header.profile == 1 ? false : reader.Bit() != 0;
  header.has_colour = reader.Bit() != 0;
  if (header.has_colour) {
    header.primaries = reader.Bits(8);
    header.transfer = reader.Bits(8);
    header.matrix = reader.Bits(8);
  }
  if (header.monochrome) {
    header.full_range = reader.Bit() != 0;
    header.subsampling_x = header.subsampling_y = true;
    header.chroma_sample_position = 0;
    return;  // separate_uv_delta_q is 0
  }
  if (header.primaries == 1 && header.transfer == 13 && header.matrix == 0) {
    // BT.709 primaries, sRGB transfer, identity matrix: full range 4:4:4.
    header.full_range = true;
    header.subsampling_x = header.subsampling_y = false;
  } else {
    header.full_range = reader.Bit() != 0;
    if (header.profile == 0) {
      header.subsampling_x = header.subsampling_y = true;
    } else if (header.profile == 1) {
      header.subsampling_x = header.subsampling_y = false;
    } else if (bit_depth == 12) {
      header.subsampling_x = reader.Bit() != 0;
      header.subsampling_y = header.subsampling_x ? reader.Bit() != 0 : false;
    } else {
      header.subsampling_x = true;
      header.subsampling_y = false;
    }
    if (header.subsampling_x && header.subsampling_y) header.chroma_sample_position = reader.Bits(2);
  }
  reader.Bit();  // separate_uv_delta_q
}

// sequence_header_obu() (AV1 §5.5), from its payload.
inline bool ParseSequenceHeader(const uint8_t* payload, size_t size, SequenceHeader& header) {
  header = SequenceHeader{};
  if (size == 0 || size > kMaxSequenceHeaderBytes) return false;
  BitReader reader(payload, size);
  header.profile = reader.Bits(3);
  if (header.profile > 2) return false;
  reader.Bit();  // still_picture
  header.reduced_still_picture_header = reader.Bit() != 0;
  if (header.reduced_still_picture_header) {
    header.level = reader.Bits(5);
  } else {
    bool decoder_model_info_present = false;
    uint32_t buffer_delay_length = 0;
    if (reader.Bit()) {  // timing_info_present_flag
      reader.Bits(32);   // num_units_in_display_tick
      reader.Bits(32);   // time_scale
      if (reader.Bit()) {  // equal_picture_interval
        ReadUvlc(reader);  // num_ticks_per_picture_minus_1
        if (!reader.ok()) return false;
      }
      decoder_model_info_present = reader.Bit() != 0;
      if (decoder_model_info_present) {
        buffer_delay_length = reader.Bits(5) + 1;
        reader.Bits(32);  // num_units_in_decoding_tick
        reader.Bits(5);   // buffer_removal_time_length_minus_1
        reader.Bits(5);   // frame_presentation_time_length_minus_1
      }
    }
    const bool initial_display_delay_present = reader.Bit() != 0;
    const uint32_t operating_points = reader.Bits(5) + 1;
    for (uint32_t i = 0; i < operating_points && reader.ok(); ++i) {
      reader.Bits(12);  // operating_point_idc
      const uint32_t level = reader.Bits(5);
      const uint32_t tier = level > 7 ? reader.Bit() : 0;
      if (i == 0) {
        header.level = level;
        header.tier = tier;
      }
      if (decoder_model_info_present && reader.Bit()) {
        reader.Bits(static_cast<int>(buffer_delay_length));  // decoder_buffer_delay
        reader.Bits(static_cast<int>(buffer_delay_length));  // encoder_buffer_delay
        reader.Bit();                                        // low_delay_mode_flag
      }
      if (initial_display_delay_present && reader.Bit()) reader.Bits(4);
    }
  }
  const int width_bits = static_cast<int>(reader.Bits(4)) + 1;
  const int height_bits = static_cast<int>(reader.Bits(4)) + 1;
  header.width = reader.Bits(width_bits) + 1;
  header.height = reader.Bits(height_bits) + 1;
  if (!reader.ok() || header.width > kMaxDimension || header.height > kMaxDimension) return false;
  if (!header.reduced_still_picture_header) {
    header.frame_id_numbers_present = reader.Bit() != 0;
    if (header.frame_id_numbers_present) reader.Bits(7);  // delta and additional frame id lengths
  }
  reader.Bits(3);  // use_128x128_superblock, enable_filter_intra, enable_intra_edge_filter
  if (!header.reduced_still_picture_header) {
    reader.Bits(4);  // enable_interintra_compound, enable_masked_compound, enable_warped_motion, enable_dual_filter
    const bool order_hint = reader.Bit() != 0;
    if (order_hint) reader.Bits(2);  // enable_jnt_comp, enable_ref_frame_mvs
    const bool choose_screen_content_tools = reader.Bit() != 0;
    const uint32_t force_screen_content_tools = choose_screen_content_tools ? 2 : reader.Bit();
    if (force_screen_content_tools > 0 && !reader.Bit()) reader.Bit();  // seq_choose_integer_mv, seq_force_integer_mv
    if (order_hint) reader.Bits(3);  // order_hint_bits_minus_1
  }
  reader.Bits(3);  // enable_superres, enable_cdef, enable_restoration
  ReadColourConfig(reader, header);
  reader.Bit();  // film_grain_params_present
  return reader.ok();
}

// What a temporal unit holds, as the presenters need it.
struct TemporalUnit {
  std::vector<Obu> obus;
  // The sequence header OBU, whole, when the unit carries one; empty otherwise.
  std::vector<uint8_t> sequence_header_obu;
  SequenceHeader sequence;
  // A key frame: a shown KEY_FRAME whose sequence header OBU is the unit's first OBU after any temporal delimiter.
  bool key = false;
  // The sample a decoder is given: every OBU but temporal delimiters and padding, in order.
  std::vector<uint8_t> sample;
};

// Whether the first frame header of the unit is a shown KEY_FRAME (AV1 §5.9.2), read against its sequence header.
inline bool IsShownKeyFrame(const Obu& obu, const SequenceHeader& sequence) {
  if (sequence.reduced_still_picture_header) return true;
  BitReader reader(obu.payload, std::min(obu.payload_size, kFrameHeaderBytes));
  if (reader.Bit()) return false;  // show_existing_frame
  const uint32_t frame_type = reader.Bits(2);
  const bool show_frame = reader.Bit() != 0;
  return reader.ok() && frame_type == 0 && show_frame;
}

// Splits one temporal unit and reads its sequence header and first frame header. A unit that carries no frame header,
// a sequence header that cannot be read, a key frame without a sequence header in front of it, or a second, different
// sequence header is kInvalid. `active` is the sequence header of the stream's last key frame, against which a unit
// without its own is read; kMissingParameterSets when there is none yet.
inline Analysis AnalyzeTemporalUnit(const uint8_t* data, size_t size, const std::vector<uint8_t>& active,
                                    TemporalUnit& unit) {
  unit = TemporalUnit{};
  if (!SplitObus(data, size, unit.obus)) return Analysis::kInvalid;
  const Obu* frame_header = nullptr;
  bool sequence_header_first = false;
  bool seen_other = false;
  for (const Obu& obu : unit.obus) {
    if (obu.type == kTemporalDelimiter || obu.type == kPadding) continue;
    if (obu.type == kSequenceHeader) {
      const std::vector<uint8_t> bytes(obu.data, obu.data + obu.size);
      if (!unit.sequence_header_obu.empty()) {
        if (bytes != unit.sequence_header_obu) return Analysis::kInvalid;
      } else {
        unit.sequence_header_obu = bytes;
        sequence_header_first = !seen_other;
      }
    } else {
      seen_other = true;
      if (!frame_header && (obu.type == kFrame || obu.type == kFrameHeader)) frame_header = &obu;
    }
    unit.sample.insert(unit.sample.end(), obu.data, obu.data + obu.size);
  }
  if (!frame_header) return Analysis::kInvalid;
  if (!unit.sequence_header_obu.empty()) {
    std::vector<Obu> header;
    if (!SplitObus(unit.sequence_header_obu.data(), unit.sequence_header_obu.size(), header) ||
        !ParseSequenceHeader(header[0].payload, header[0].payload_size, unit.sequence))
      return Analysis::kInvalid;
  } else {
    if (active.empty()) return Analysis::kMissingParameterSets;
    std::vector<Obu> header;
    if (!SplitObus(active.data(), active.size(), header) ||
        !ParseSequenceHeader(header[0].payload, header[0].payload_size, unit.sequence))
      return Analysis::kInvalid;
  }
  // AV1 §5.9.2: frame_id_numbers only follow frame_type, so the fields read here come first either way.
  unit.key = IsShownKeyFrame(*frame_header, unit.sequence);
  if (unit.key && !sequence_header_first) return Analysis::kInvalid;
  return Analysis::kOk;
}

// The decoder configuration record (AV1-ISOBMFF §2.3.3), with the sequence header OBU as its configOBUs.
inline std::vector<uint8_t> ConfigRecord(const SequenceHeader& sequence, const std::vector<uint8_t>& sequence_header_obu) {
  std::vector<uint8_t> record;
  record.reserve(4 + sequence_header_obu.size());
  record.push_back(0x81);  // marker 1, version 1
  record.push_back(static_cast<uint8_t>((sequence.profile & 7) << 5 | (sequence.level & 0x1f)));
  record.push_back(static_cast<uint8_t>((sequence.tier & 1) << 7 | (sequence.high_bitdepth ? 1 : 0) << 6 |
                                        (sequence.twelve_bit ? 1 : 0) << 5 | (sequence.monochrome ? 1 : 0) << 4 |
                                        (sequence.subsampling_x ? 1 : 0) << 3 | (sequence.subsampling_y ? 1 : 0) << 2 |
                                        (sequence.chroma_sample_position & 3)));
  record.push_back(0);  // no initial presentation delay
  record.insert(record.end(), sequence_header_obu.begin(), sequence_header_obu.end());
  return record;
}

}  // namespace rdx_av1
