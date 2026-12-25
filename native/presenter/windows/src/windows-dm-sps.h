// Tells the Windows decoder that a Direct media stream never reorders frames. Direct media encoders produce no
// B-frames (docs/direct.md §8.1, §8.6), but an SPS without a VUI bitstream restriction lets a decoder assume the
// largest reorder depth, and Media Foundation's H.264 decoder then holds pictures back: a VideoToolbox High-profile
// stream without frame reordering carries no VUI restriction and came out several access units late. This rewrites
// each such SPS to say max_num_reorder_frames 0, keeping every other field, so each picture leaves the decoder with
// its own access unit. Frame bytes are untrusted: all reads are bounded, and anything that does not parse is left
// unchanged. Platform-neutral so windows-harness/sps-test.cc covers it under sanitizers.
#pragma once

#include <cstddef>
#include <cstdint>
#include <vector>

#include "h264-parse.h"
#include "hevc-parse.h"

namespace rdx_windows {

namespace sps_detail {

// Reads RBSP bits and, while copying, writes each bit read to `out`.
class CopyReader {
 public:
  CopyReader(const std::vector<uint8_t>& rbsp, size_t bits, std::vector<uint8_t>& out) : rbsp_(rbsp), bits_(bits), out_(out) {}
  bool ok() const { return ok_; }
  void Copying(bool copying) { copying_ = copying; }
  uint32_t Bit() {
    if (!ok_ || pos_ >= bits_) {
      ok_ = false;
      return 0;
    }
    const uint32_t bit = (rbsp_[pos_ >> 3] >> (7 - (pos_ & 7))) & 1;
    ++pos_;
    if (copying_) Put(bit);
    return bit;
  }
  uint32_t Bits(int count) {
    uint32_t value = 0;
    for (int i = 0; i < count; ++i) value = value << 1 | Bit();
    return value;
  }
  uint32_t Ue(uint32_t maximum) {
    int zeros = 0;
    while (ok_ && Bit() == 0)
      if (++zeros > 31) ok_ = false;
    if (!ok_) return 0;
    const uint64_t value = (uint64_t{1} << zeros) - 1 + Bits(zeros);
    if (value > maximum) ok_ = false;
    return ok_ ? static_cast<uint32_t>(value) : 0;
  }
  void Se() { Ue(0xfffffffeu); }
  void Put(uint32_t bit) {
    if (written_ % 8 == 0) out_.push_back(0);
    if (bit) out_.back() |= static_cast<uint8_t>(0x80 >> (written_ % 8));
    ++written_;
  }
  void PutUe(uint32_t value) {
    const uint64_t coded = uint64_t{value} + 1;
    int length = 0;
    while (coded >> (length + 1)) ++length;
    for (int i = 0; i < length; ++i) Put(0);
    for (int i = length; i >= 0; --i) Put(static_cast<uint32_t>(coded >> i) & 1);
  }
  void CopyRemaining() {
    while (ok_ && pos_ < bits_) Bit();
  }
  void Finish() {
    Put(1);  // rbsp_stop_one_bit
    while (written_ % 8) Put(0);
  }

 private:
  const std::vector<uint8_t>& rbsp_;
  size_t bits_;
  size_t pos_ = 0;
  std::vector<uint8_t>& out_;
  size_t written_ = 0;
  bool copying_ = true;
  bool ok_ = true;
};

inline void CopyHrd(CopyReader& r) {
  const uint32_t count = r.Ue(31);
  r.Bits(8);  // bit_rate_scale, cpb_size_scale
  for (uint32_t i = 0; i <= count && r.ok(); ++i) {
    r.Ue(0xfffffffeu);
    r.Ue(0xfffffffeu);
    r.Bit();
  }
  r.Bits(20);  // four 5-bit delay and length fields
}

inline void CopyScalingList(CopyReader& r, int size) {
  int last = 8, next = 8;
  for (int j = 0; j < size && r.ok(); ++j) {
    if (next != 0) {
      const uint32_t code = r.Ue(0xfffffffeu);
      const int delta = code & 1 ? static_cast<int>((code + 1) / 2) : -static_cast<int>(code / 2);
      if (delta < -128 || delta > 127) return;
      next = (last + delta + 256) % 256;
    }
    last = next == 0 ? last : next;
  }
}

// The RBSP's payload length in bits: up to, not including, the rbsp_stop_one_bit.
inline size_t PayloadBits(const std::vector<uint8_t>& rbsp) {
  size_t end = rbsp.size();
  while (end > 0 && rbsp[end - 1] == 0) --end;
  if (end == 0) return 0;
  const uint8_t last = rbsp[end - 1];
  int trailing = 0;
  while (!(last >> trailing & 1)) ++trailing;
  return end * 8 - static_cast<size_t>(trailing) - 1;
}

inline void Escape(const std::vector<uint8_t>& rbsp, const uint8_t* header, size_t header_len,
                   std::vector<uint8_t>& nal) {
  nal.assign(header, header + header_len);
  int zeros = 0;
  for (uint8_t byte : rbsp) {
    if (zeros >= 2 && byte <= 3) {
      nal.push_back(3);
      zeros = 0;
    }
    nal.push_back(byte);
    zeros = byte == 0 ? zeros + 1 : 0;
  }
}

template <typename RewriteFn>
inline bool RewriteAccessUnit(const uint8_t* data, size_t size, std::vector<uint8_t>& out, RewriteFn rewrite) {
  std::vector<rdx_h264::Nal> nals;
  if (!rdx_h264::SplitAnnexB(data, size, nals)) return false;
  bool changed = false;
  std::vector<uint8_t> rewritten;
  out.clear();
  out.reserve(size + 16);
  for (const rdx_h264::Nal& nal : nals) {
    out.insert(out.end(), {0, 0, 0, 1});
    if (rewrite(nal, rewritten)) {
      out.insert(out.end(), rewritten.begin(), rewritten.end());
      changed = true;
    } else {
      out.insert(out.end(), nal.data, nal.data + nal.size);
    }
  }
  return changed;
}

// Copies HEVC profile_tier_level(1, max_sub_layers_minus1) (H.265 7.3.3), matching hevc-parse.h.
inline bool CopyHevcProfileTierLevel(CopyReader& r, uint32_t max_sub_layers_minus1) {
  for (const int bits : {8, 32, 4, 32, 11, 1, 8}) r.Bits(bits);
  bool profile_present[rdx_hevc::kMaxSubLayersMinus1] = {};
  bool level_present[rdx_hevc::kMaxSubLayersMinus1] = {};
  for (uint32_t i = 0; i < max_sub_layers_minus1 && r.ok(); ++i) {
    profile_present[i] = r.Bit() != 0;
    level_present[i] = r.Bit() != 0;
  }
  if (max_sub_layers_minus1 > 0) {
    for (uint32_t i = max_sub_layers_minus1; i < 8 && r.ok(); ++i) r.Bits(2);
  }
  for (uint32_t i = 0; i < max_sub_layers_minus1 && r.ok(); ++i) {
    if (profile_present[i]) {
      for (const int bits : {8, 32, 4, 32, 11, 1}) r.Bits(bits);
    }
    if (level_present[i]) r.Bits(8);
  }
  return r.ok();
}

}  // namespace sps_detail

// Fills `out` with `nal` (an SPS, header byte first) rewritten to say max_num_reorder_frames 0 and returns true; false
// when the SPS already says so or does not parse, and `out` is then unspecified.
inline bool SpsWithoutReordering(const uint8_t* nal, size_t size, std::vector<uint8_t>& out) {
  using sps_detail::CopyReader;
  if (!nal || size < 4 || size > rdx_h264::kMaxParameterSetBytes || (nal[0] & 0x1f) != rdx_h264::kSps) return false;
  const std::vector<uint8_t> rbsp = rdx_h264::Unescape(nal, size, rdx_h264::kMaxParameterSetBytes);
  std::vector<uint8_t> body;
  CopyReader r(rbsp, sps_detail::PayloadBits(rbsp), body);
  const uint32_t profile = r.Bits(8);
  r.Bits(16);
  r.Ue(31);
  if (profile == 100 || profile == 110 || profile == 122 || profile == 244 || profile == 44 || profile == 83 ||
      profile == 86 || profile == 118 || profile == 128 || profile == 138 || profile == 139 || profile == 134) {
    const uint32_t chroma = r.Ue(3);
    if (chroma == 3) r.Bit();
    r.Ue(6);
    r.Ue(6);
    r.Bit();
    if (r.Bit())
      for (int i = 0; i < (chroma == 3 ? 12 : 8) && r.ok(); ++i)
        if (r.Bit()) sps_detail::CopyScalingList(r, i < 6 ? 16 : 64);
  }
  r.Ue(12);
  const uint32_t poc_type = r.Ue(2);
  if (poc_type == 0) {
    r.Ue(12);
  } else if (poc_type == 1) {
    r.Bit();
    r.Se();
    r.Se();
    const uint32_t cycle = r.Ue(255);
    for (uint32_t i = 0; i < cycle && r.ok(); ++i) r.Se();
  }
  const uint32_t references = r.Ue(32);
  r.Bit();
  r.Ue(rdx_h264::kMaxDimension);
  r.Ue(rdx_h264::kMaxDimension);
  if (!r.Bit()) r.Bit();
  r.Bit();
  if (r.Bit())
    for (int i = 0; i < 4; ++i) r.Ue(rdx_h264::kMaxDimension);
  r.Copying(false);
  const bool has_vui = r.Bit();
  r.Put(1);
  // Restriction fields as H.264 E.2.1 infers them when absent.
  uint32_t mv_over_boundaries = 1, bytes_denom = 2, bits_denom = 1, mv_horizontal = 15, mv_vertical = 15;
  uint32_t buffering = references;
  if (has_vui) {
    r.Copying(true);
    if (r.Bit() && r.Bits(8) == 255) r.Bits(32);  // aspect ratio
    if (r.Bit()) r.Bit();                        // overscan
    if (r.Bit()) {                               // video signal type
      r.Bits(4);
      if (r.Bit()) r.Bits(24);
    }
    if (r.Bit()) {  // chroma location
      r.Ue(5);
      r.Ue(5);
    }
    if (r.Bit()) {  // timing
      r.Bits(32);
      r.Bits(32);
      r.Bit();
    }
    const bool nal_hrd = r.Bit();
    if (nal_hrd) sps_detail::CopyHrd(r);
    const bool vcl_hrd = r.Bit();
    if (vcl_hrd) sps_detail::CopyHrd(r);
    if (nal_hrd || vcl_hrd) r.Bit();  // low_delay_hrd_flag
    r.Bit();                          // pic_struct_present_flag
    r.Copying(false);
    if (r.Bit()) {
      mv_over_boundaries = r.Bit();
      bytes_denom = r.Ue(16);
      bits_denom = r.Ue(16);
      mv_horizontal = r.Ue(16);
      mv_vertical = r.Ue(16);
      const uint32_t reorder = r.Ue(16);
      buffering = r.Ue(16);
      if (reorder == 0) return false;
    }
  } else {
    for (int i = 0; i < 8; ++i) r.Put(0);  // no aspect, overscan, signal, chroma, timing, HRDs or pic_struct
  }
  if (!r.ok()) return false;
  r.Put(1);  // bitstream_restriction_flag
  r.Put(mv_over_boundaries);
  r.PutUe(bytes_denom);
  r.PutUe(bits_denom);
  r.PutUe(mv_horizontal);
  r.PutUe(mv_vertical);
  r.PutUe(0);  // max_num_reorder_frames
  r.PutUe(buffering < references ? references : buffering);
  r.Finish();
  sps_detail::Escape(body, nal, 1, out);
  return true;
}

// Rewrites every SPS of an Annex-B access unit with SpsWithoutReordering into `out` (4-byte start codes); false when
// no SPS needed it or the unit does not split, and `out` is then unspecified.
inline bool AccessUnitWithoutReordering(const uint8_t* data, size_t size, std::vector<uint8_t>& out) {
  return sps_detail::RewriteAccessUnit(data, size, out, [](const rdx_h264::Nal& nal, std::vector<uint8_t>& rewritten) {
    return nal.type == rdx_h264::kSps && SpsWithoutReordering(nal.data, nal.size, rewritten);
  });
}

// Fills `out` with `nal` (an HEVC SPS, 2-byte NAL header first) rewritten so every sub-layer declares
// sps_max_num_reorder_pics = 0 (and sps_max_latency_increase_plus1 = 0 where rewritten), keeping every other bit
// verbatim. Returns false when all sub-layers already declare 0 or the SPS does not parse, leaving `out` unspecified.
inline bool HevcSpsWithoutReordering(const uint8_t* nal, size_t size, std::vector<uint8_t>& out) {
  using sps_detail::CopyReader;
  if (!nal || size < 5 || size > rdx_h264::kMaxParameterSetBytes) return false;
  if ((nal[0] & 0x80) != 0 || ((nal[0] >> 1) & 0x3f) != rdx_hevc::kSps || (nal[1] & 7) == 0) return false;
  const std::vector<uint8_t> rbsp = rdx_h264::Unescape(nal + 1, size - 1, rdx_h264::kMaxParameterSetBytes);
  const size_t payload_bits = sps_detail::PayloadBits(rbsp);
  if (payload_bits == 0) return false;
  std::vector<uint8_t> body;
  CopyReader r(rbsp, payload_bits, body);
  r.Bits(4);  // sps_video_parameter_set_id
  const uint32_t max_sub_layers_minus1 = r.Bits(3);
  r.Bit();  // sps_temporal_id_nesting_flag
  if (!r.ok() || max_sub_layers_minus1 > rdx_hevc::kMaxSubLayersMinus1) return false;
  if (!sps_detail::CopyHevcProfileTierLevel(r, max_sub_layers_minus1)) return false;
  r.Ue(rdx_hevc::kMaxSpsId);  // sps_seq_parameter_set_id
  const uint32_t chroma = r.Ue(3);
  if (chroma == 3) r.Bit();  // separate_colour_plane_flag
  r.Ue(rdx_h264::kMaxDimension);  // pic_width_in_luma_samples
  r.Ue(rdx_h264::kMaxDimension);  // pic_height_in_luma_samples
  if (r.Bit()) {                  // conformance_window_flag
    for (int i = 0; i < 4 && r.ok(); ++i) r.Ue(rdx_h264::kMaxDimension);
  }
  r.Ue(8);   // bit_depth_luma_minus8
  r.Ue(8);   // bit_depth_chroma_minus8
  r.Ue(12);  // log2_max_pic_order_cnt_lsb_minus4
  const bool ordering_for_each = r.Bit() != 0;  // sps_sub_layer_ordering_info_present_flag
  bool needs_rewrite = false;
  for (uint32_t i = ordering_for_each ? 0 : max_sub_layers_minus1; i <= max_sub_layers_minus1 && r.ok(); ++i) {
    r.Ue(15);  // sps_max_dec_pic_buffering_minus1[i] (kept verbatim so DPB/LTR capacity stays intact)
    r.Copying(false);
    const uint32_t reorder = r.Ue(15);          // sps_max_num_reorder_pics[i]
    const uint32_t latency = r.Ue(0xfffffffeu); // sps_max_latency_increase_plus1[i]
    if (reorder > 0) needs_rewrite = true;
    r.PutUe(0);
    r.PutUe(reorder > 0 ? 0 : latency);
    r.Copying(true);
  }
  if (!r.ok() || !needs_rewrite) return false;
  r.CopyRemaining();
  if (!r.ok()) return false;
  r.Finish();
  sps_detail::Escape(body, nal, 2, out);
  return true;
}

// Rewrites every HEVC SPS of an Annex-B access unit with HevcSpsWithoutReordering into `out` (4-byte start codes);
// returns false when no SPS needed rewriting or the unit does not split, leaving `out` unspecified.
inline bool HevcAccessUnitWithoutReordering(const uint8_t* data, size_t size, std::vector<uint8_t>& out) {
  return sps_detail::RewriteAccessUnit(data, size, out, [](const rdx_h264::Nal& nal, std::vector<uint8_t>& rewritten) {
    return nal.size >= 5 && rdx_hevc::TypeOf(nal) == rdx_hevc::kSps &&
           HevcSpsWithoutReordering(nal.data, nal.size, rewritten);
  });
}

}  // namespace rdx_windows
