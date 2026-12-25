// Sanitizer test for av1-parse.h and the AV1 rules of decoder-state.h's Direct media ingest (docs/direct.md §3.4,
// §9.2): a sequence header an encoder wrote, the decoder configuration record, the key frame rule, the ingest's
// resyncs, and at least 100 000 random, truncated and mutated temporal units through the parser and the ingest. Build
// and run with native/presenter/test-av1-parse.mjs (AddressSanitizer and UBSan). An optional directory of real
// temporal units (one per file, .av1, sorted by name, as an encoder wrote them with their temporal delimiters) is
// ingested as a stream and then truncated and mutated too.
#include "av1-parse.h"
#include "decoder-state.h"

#include <algorithm>
#include <cstdio>
#include <cstdlib>
#include <dirent.h>
#include <string>
#include <vector>

using namespace rdx_av1;
using rdx_present::DirectAction;
using rdx_present::DirectIngest;
using rdx_present::DirectJob;

namespace {

int failures = 0;
#define CHECK(condition)                                                                   \
  do {                                                                                     \
    if (!(condition)) {                                                                    \
      std::fprintf(stderr, "%s:%d: CHECK failed: %s\n", __FILE__, __LINE__, #condition); \
      ++failures;                                                                          \
    }                                                                                      \
  } while (0)

using Bytes = std::vector<uint8_t>;

uint64_t state = 0x2545f4914f6cdd1dULL;
uint64_t Next() {
  state ^= state << 13;
  state ^= state >> 7;
  state ^= state << 17;
  return state;
}

class BitWriter {
 public:
  void Bit(uint32_t bit) {
    if (bits_ % 8 == 0) bytes_.push_back(0);
    if (bit) bytes_.back() |= uint8_t(0x80 >> (bits_ % 8));
    ++bits_;
  }
  void Bits(uint32_t value, int count) {
    for (int i = count - 1; i >= 0; --i) Bit((value >> i) & 1);
  }
  // trailing_bits() (AV1 §5.3.4).
  Bytes Finish() {
    Bit(1);
    while (bits_ % 8) Bit(0);
    return bytes_;
  }

 private:
  Bytes bytes_;
  size_t bits_ = 0;
};

// An OBU with its size field, as the low-overhead format carries every OBU.
Bytes MakeObu(uint8_t type, const Bytes& payload) {
  Bytes obu{uint8_t(type << 3 | 0x02)};
  size_t size = payload.size();
  do {
    uint8_t byte = size & 0x7f;
    size >>= 7;
    if (size) byte |= 0x80;
    obu.push_back(byte);
  } while (size);
  obu.insert(obu.end(), payload.begin(), payload.end());
  return obu;
}

// A sequence header of the given profile (0 = 4:2:0, 1 = 4:4:4), level 4.0, 8-bit or 10-bit with BT.709 colour and limited range.
Bytes MakeSequenceHeader(uint32_t width, uint32_t height, uint32_t profile = 0, bool high_bitdepth = false) {
  BitWriter w;
  w.Bits(profile, 3);  // seq_profile
  w.Bit(0);       // still_picture
  w.Bit(0);       // reduced_still_picture_header
  w.Bit(0);       // timing_info_present_flag
  w.Bit(0);       // initial_display_delay_present_flag
  w.Bits(0, 5);   // operating_points_cnt_minus_1
  w.Bits(0, 12);  // operating_point_idc[0]
  w.Bits(8, 5);   // seq_level_idx[0]: 4.0
  w.Bit(0);       // seq_tier[0]
  w.Bits(15, 4);  // frame_width_bits_minus_1
  w.Bits(15, 4);  // frame_height_bits_minus_1
  w.Bits(width - 1, 16);
  w.Bits(height - 1, 16);
  w.Bit(0);       // frame_id_numbers_present_flag
  w.Bits(0, 3);   // use_128x128_superblock, enable_filter_intra, enable_intra_edge_filter
  w.Bits(0, 4);   // interintra, masked compound, warped motion, dual filter
  w.Bit(0);       // enable_order_hint
  w.Bit(1);       // seq_choose_screen_content_tools
  w.Bit(1);       // seq_choose_integer_mv
  w.Bits(0, 3);   // enable_superres, enable_cdef, enable_restoration
  w.Bit(high_bitdepth ? 1 : 0);  // high_bitdepth
  if (profile != 1) w.Bit(0);    // mono_chrome (absent in profile 1)
  w.Bit(1);       // color_description_present_flag
  w.Bits(1, 8);   // BT.709 primaries
  w.Bits(1, 8);   // BT.709 transfer
  w.Bits(1, 8);   // BT.709 matrix
  w.Bit(0);       // color_range
  if (profile == 0) w.Bits(0, 2);  // chroma_sample_position (present only for 4:2:0)
  w.Bit(0);       // separate_uv_delta_q
  w.Bit(0);       // film_grain_params_present
  return MakeObu(kSequenceHeader, w.Finish());
}

// A frame OBU whose header starts show_existing_frame 0, frame_type, show_frame; the rest stands for its tiles.
Bytes MakeFrame(uint32_t frame_type, bool show_frame = true) {
  BitWriter w;
  w.Bit(0);
  w.Bits(frame_type, 2);
  w.Bit(show_frame ? 1 : 0);
  w.Bits(0x5a5a, 16);
  return MakeObu(kFrame, w.Finish());
}

const Bytes kDelimiterObu = MakeObu(kTemporalDelimiter, {});

Bytes Join(std::initializer_list<Bytes> obus) {
  Bytes joined;
  for (const Bytes& obu : obus) joined.insert(joined.end(), obu.begin(), obu.end());
  return joined;
}

DirectAction Feed(DirectIngest& ingest, const Bytes& unit, DirectJob& job, uint32_t* reason = nullptr) {
  const auto decision = ingest.Ingest(rdx_present::kCodecAv1, unit.data(), unit.size(), 0, false, 0, job);
  if (reason) *reason = decision.reason;
  return decision.action;
}

// libaom's sequence header for 1280x720 realtime 8-bit 4:2:0 (ffmpeg -c:v libaom-av1 -usage realtime): profile 0,
// level 5 (3.1), main tier, no timing info, colour unspecified.
void ReadsAnEncodersSequenceHeader() {
  const Bytes obu = {0x0a, 0x0b, 0x00, 0x00, 0x00, 0x2d, 0x4c, 0xff, 0xb3, 0xcd, 0xaf, 0x90, 0x04};
  std::vector<Obu> obus;
  CHECK(SplitObus(obu.data(), obu.size(), obus) && obus.size() == 1 && obus[0].type == kSequenceHeader);
  SequenceHeader header;
  CHECK(ParseSequenceHeader(obus[0].payload, obus[0].payload_size, header));
  CHECK(header.profile == 0 && header.level == 5 && header.tier == 0);
  CHECK(header.width == 1280 && header.height == 720);
  CHECK(!header.high_bitdepth && !header.monochrome && header.subsampling_x && header.subsampling_y);
  const Bytes record = ConfigRecord(header, obu);
  // av1C: marker and version, profile and level, 8-bit 4:2:0, no initial presentation delay, then the OBU.
  CHECK((Bytes(record.begin(), record.begin() + 4) == Bytes{0x81, 0x05, 0x0c, 0x00}));
  CHECK((Bytes(record.begin() + 4, record.end()) == obu));
}

void ReadsAWrittenSequenceHeader() {
  const Bytes obu = MakeSequenceHeader(3456, 2234);
  std::vector<Obu> obus;
  SequenceHeader header;
  CHECK(SplitObus(obu.data(), obu.size(), obus) &&
        ParseSequenceHeader(obus[0].payload, obus[0].payload_size, header));
  CHECK(header.width == 3456 && header.height == 2234 && header.level == 8);
  CHECK(header.has_colour && header.primaries == 1 && header.transfer == 1 && header.matrix == 1 && !header.full_range);
}

void ReadsTenBitAndFourFourFourSequenceHeaders() {
  // 10-bit 4:2:0 (Profile 0, high_bitdepth = 1): av1C byte 2 carries high_bitdepth (0x40) + subsampling_x/y (0x0c).
  const Bytes seq10_420 = MakeSequenceHeader(3840, 2160, 0, true);
  std::vector<Obu> obus;
  SequenceHeader h420;
  CHECK(SplitObus(seq10_420.data(), seq10_420.size(), obus) &&
        ParseSequenceHeader(obus[0].payload, obus[0].payload_size, h420));
  CHECK(h420.profile == 0 && h420.high_bitdepth && !h420.twelve_bit && !h420.monochrome);
  CHECK(h420.subsampling_x && h420.subsampling_y && h420.width == 3840 && h420.height == 2160);
  const Bytes rec420 = ConfigRecord(h420, seq10_420);
  CHECK((Bytes(rec420.begin(), rec420.begin() + 4) == Bytes{0x81, 0x08, 0x4c, 0x00}));

  // 10-bit 4:4:4 (Profile 1, high_bitdepth = 1): av1C byte 1 carries profile 1 (0x20 | level 8 = 0x28), byte 2 = 0x40.
  const Bytes seq10_444 = MakeSequenceHeader(2560, 1440, 1, true);
  SequenceHeader h444;
  CHECK(SplitObus(seq10_444.data(), seq10_444.size(), obus) &&
        ParseSequenceHeader(obus[0].payload, obus[0].payload_size, h444));
  CHECK(h444.profile == 1 && h444.high_bitdepth && !h444.twelve_bit && !h444.monochrome);
  CHECK(!h444.subsampling_x && !h444.subsampling_y && h444.width == 2560 && h444.height == 1440);
  const Bytes rec444 = ConfigRecord(h444, seq10_444);
  CHECK((Bytes(rec444.begin(), rec444.begin() + 4) == Bytes{0x81, 0x28, 0x40, 0x00}));

  // DirectIngest propagates 10-bit metadata into job.av1_info on key frames so openAv1SequenceHeader opens a 10-bit session.
  DirectIngest ingest;
  DirectJob job;
  const Bytes key10 = Join({kDelimiterObu, seq10_420, MakeFrame(0)});
  CHECK(Feed(ingest, key10, job) == DirectAction::kDecode);
  CHECK(job.idr && job.av1_info.high_bitdepth && !job.av1_info.twelve_bit && job.av1_info.subsampling_x &&
        job.av1_info.subsampling_y);
}

void RefusesMalformedObus() {
  std::vector<Obu> obus;
  const Bytes forbidden = {0x80 | 0x32, 0x00};
  CHECK(!SplitObus(forbidden.data(), forbidden.size(), obus));
  const Bytes unsized = {0x30, 0x01, 0x02};  // a frame OBU without its size field
  CHECK(!SplitObus(unsized.data(), unsized.size(), obus));
  const Bytes overlong = {0x32, 0x05, 0x01};  // says five bytes, carries one
  CHECK(!SplitObus(overlong.data(), overlong.size(), obus));
  const Bytes endless_leb = {0x32, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x01};
  CHECK(!SplitObus(endless_leb.data(), endless_leb.size(), obus));
  CHECK(!SplitObus(nullptr, 0, obus));
}

// Builds a sequence header payload carrying timing_info with equal_picture_interval=1 and `leading_zeros`
// zero bits in uvlc(num_ticks_per_picture_minus_1), padded so a reader that only skips 64 bits stays ok().
Bytes MakeTimingSequenceHeaderPayload(int leading_zeros, uint32_t width, uint32_t height) {
  BitWriter w;
  w.Bits(0, 3);    // seq_profile
  w.Bit(0);        // still_picture
  w.Bit(0);        // reduced_still_picture_header
  w.Bit(1);        // timing_info_present_flag
  w.Bits(1, 32);   // num_units_in_display_tick
  w.Bits(60, 32);  // time_scale
  w.Bit(1);        // equal_picture_interval
  for (int i = 0; i < leading_zeros; ++i) w.Bit(0);
  w.Bit(1);
  if (leading_zeros < 32) w.Bits(0, leading_zeros);
  w.Bit(0);        // decoder_model_info_present_flag
  w.Bit(0);        // initial_display_delay_present_flag
  w.Bits(0, 5);    // operating_points_cnt_minus_1
  w.Bits(0, 12);   // operating_point_idc[0]
  w.Bits(8, 5);    // seq_level_idx[0]
  w.Bit(0);        // seq_tier[0]
  w.Bits(15, 4);   // frame_width_bits_minus_1
  w.Bits(15, 4);   // frame_height_bits_minus_1
  w.Bits(width - 1, 16);
  w.Bits(height - 1, 16);
  w.Bit(0);        // frame_id_numbers_present_flag
  w.Bits(0, 3);    // superblock, filter_intra, intra_edge_filter
  w.Bits(0, 4);    // interintra, masked, warped, dual_filter
  w.Bit(0);        // enable_order_hint
  w.Bit(1);        // seq_choose_screen_content_tools
  w.Bit(1);        // seq_choose_integer_mv
  w.Bits(0, 3);    // superres, cdef, restoration
  w.Bit(0);        // high_bitdepth
  w.Bit(0);        // mono_chrome
  w.Bit(0);        // color_description_present_flag
  w.Bit(0);        // color_range
  w.Bits(0, 2);    // chroma_sample_position
  w.Bit(0);        // separate_uv_delta_q
  w.Bit(0);        // film_grain_params_present
  // Extra bytes so the payload exceeds ~21 bytes even after ReadUvlc's leading zeros.
  for (int i = 0; i < 16; ++i) w.Bits(0, 8);
  return w.Finish();
}

void RefusesInvalidUvlcAndOversizedDimensions() {
  SequenceHeader header;
  // 31 leading zeros is the largest legal uvlc() prefix and parses cleanly.
  const Bytes valid_uvlc = MakeTimingSequenceHeaderPayload(31, 1280, 720);
  CHECK(ParseSequenceHeader(valid_uvlc.data(), valid_uvlc.size(), header));
  CHECK(header.width == 1280 && header.height == 720);
  // 32 leading zeros must fail even when plenty of payload bytes follow.
  const Bytes bad_uvlc = MakeTimingSequenceHeaderPayload(32, 1280, 720);
  CHECK(!ParseSequenceHeader(bad_uvlc.data(), bad_uvlc.size(), header));

  // kMaxDimension (8192) is accepted; anything wider or taller is refused.
  std::vector<Obu> obus;
  const Bytes max_ok = MakeSequenceHeader(8192, 8192);
  CHECK(SplitObus(max_ok.data(), max_ok.size(), obus) &&
        ParseSequenceHeader(obus[0].payload, obus[0].payload_size, header));
  CHECK(header.width == 8192 && header.height == 8192);

  const Bytes too_wide = MakeSequenceHeader(8193, 1080);
  CHECK(SplitObus(too_wide.data(), too_wide.size(), obus) &&
        !ParseSequenceHeader(obus[0].payload, obus[0].payload_size, header));

  const Bytes too_tall = MakeSequenceHeader(1920, 8193);
  CHECK(SplitObus(too_tall.data(), too_tall.size(), obus) &&
        !ParseSequenceHeader(obus[0].payload, obus[0].payload_size, header));
}

void TellsKeyFrames() {
  const Bytes sequence = MakeSequenceHeader(1920, 1080);
  TemporalUnit unit;
  // A shown key frame with its sequence header first, after the temporal delimiter; the delimiter leaves the sample.
  const Bytes key = Join({kDelimiterObu, sequence, MakeFrame(0)});
  CHECK(AnalyzeTemporalUnit(key.data(), key.size(), {}, unit) == Analysis::kOk && unit.key);
  CHECK(unit.sequence_header_obu == sequence && unit.sequence.width == 1920);
  CHECK(unit.sample == Join({sequence, MakeFrame(0)}));
  // An inter frame against the active sequence header; without one it cannot be read.
  const Bytes inter = Join({kDelimiterObu, MakeFrame(1)});
  CHECK(AnalyzeTemporalUnit(inter.data(), inter.size(), sequence, unit) == Analysis::kOk && !unit.key);
  CHECK(AnalyzeTemporalUnit(inter.data(), inter.size(), {}, unit) == Analysis::kMissingParameterSets);
  // An intra-only frame and a hidden key frame are no key frames: neither starts a stream a decoder can join.
  const Bytes intra_only = Join({sequence, MakeFrame(2)});
  CHECK(AnalyzeTemporalUnit(intra_only.data(), intra_only.size(), {}, unit) == Analysis::kOk && !unit.key);
  const Bytes hidden_key = Join({sequence, MakeFrame(0, false)});
  CHECK(AnalyzeTemporalUnit(hidden_key.data(), hidden_key.size(), {}, unit) == Analysis::kOk && !unit.key);
  // The wire's contract: a key frame's sequence header comes first. One after the frame, or none, is refused.
  const Bytes late = Join({MakeFrame(0), sequence});
  CHECK(AnalyzeTemporalUnit(late.data(), late.size(), {}, unit) == Analysis::kInvalid);
  const Bytes bare_key = Join({kDelimiterObu, MakeFrame(0)});
  CHECK(AnalyzeTemporalUnit(bare_key.data(), bare_key.size(), sequence, unit) == Analysis::kInvalid);
  // Two different sequence headers in one unit, or no frame at all.
  const Bytes two = Join({sequence, MakeSequenceHeader(1280, 720), MakeFrame(0)});
  CHECK(AnalyzeTemporalUnit(two.data(), two.size(), {}, unit) == Analysis::kInvalid);
  const Bytes frameless = Join({kDelimiterObu, sequence});
  CHECK(AnalyzeTemporalUnit(frameless.data(), frameless.size(), {}, unit) == Analysis::kInvalid);
}

void DirectIngestFollowsTheAv1KeyFrameRules() {
  constexpr uint32_t kStreamError = DirectIngest::kRecoverStreamError;
  const Bytes sequence = MakeSequenceHeader(1920, 1080);
  const Bytes key = Join({kDelimiterObu, sequence, MakeFrame(0)});
  const Bytes inter = Join({kDelimiterObu, MakeFrame(1)});
  DirectIngest ingest;
  DirectJob job;
  uint32_t reason = 0;
  // Before the first key frame an inter frame is a stream error, asked about once.
  CHECK(Feed(ingest, inter, job, &reason) == DirectAction::kRequestKey && reason == kStreamError);
  CHECK(Feed(ingest, inter, job) == DirectAction::kSkip);
  CHECK(Feed(ingest, key, job) == DirectAction::kDecode);
  const uint64_t first = job.generation;
  CHECK(job.codec == rdx_present::kCodecAv1 && job.idr && job.sps == sequence && job.pps.empty() && job.vps.empty());
  CHECK(job.width == 1920 && job.height == 1080 && job.avcc == Join({sequence, MakeFrame(0)}));
  CHECK(Feed(ingest, inter, job) == DirectAction::kDecode && !job.idr && job.sps.empty() && job.generation == first);
  // A repeated sequence header that matches the key frame's is fine on an inter frame; another one is not.
  CHECK(Feed(ingest, Join({sequence, MakeFrame(1)}), job) == DirectAction::kDecode);
  const Bytes resized = MakeSequenceHeader(1280, 720);
  CHECK(Feed(ingest, Join({resized, MakeFrame(1)}), job, &reason) == DirectAction::kRequestKey &&
        reason == kStreamError);
  CHECK(ingest.generation() != first);
  // A new size starts at its own key frame.
  CHECK(Feed(ingest, Join({resized, MakeFrame(0)}), job) == DirectAction::kDecode && job.width == 1280 &&
        job.generation > first);
  CHECK(Feed(ingest, inter, job) == DirectAction::kDecode);
  // A key frame without its sequence header is a stream error.
  CHECK(Feed(ingest, Join({MakeFrame(0)}), job, &reason) == DirectAction::kRequestKey && reason == kStreamError);
  CHECK(Feed(ingest, key, job) == DirectAction::kDecode);
  // A new attempt is a new source.
  CHECK(Feed(ingest, key, job) == DirectAction::kDecode);
  ingest.Restart();
  CHECK(Feed(ingest, inter, job) == DirectAction::kRequestKey);
}

void Exercise(const uint8_t* data, size_t size) {
  static DirectIngest direct;
  static Bytes active = MakeSequenceHeader(640, 360);
  DirectJob job;
  direct.Ingest(rdx_present::kCodecAv1, data, size, size % 18, size % 7 == 0, 0, job);
  TemporalUnit unit;
  if (AnalyzeTemporalUnit(data, size, active, unit) == Analysis::kOk) {
    if (unit.key) active = unit.sequence_header_obu;
    ConfigRecord(unit.sequence, unit.sequence_header_obu);
  }
  std::vector<Obu> obus;
  if (SplitObus(data, size, obus)) {
    SequenceHeader header;
    for (const Obu& obu : obus) ParseSequenceHeader(obu.payload, obu.payload_size, header);
  }
}

// Copies into an exactly sized heap buffer so AddressSanitizer sees any read past the end.
void ExerciseExact(const Bytes& bytes, size_t length) {
  Bytes exact(bytes.begin(), bytes.begin() + long(length));
  Exercise(exact.empty() ? nullptr : exact.data(), exact.size());
}

size_t Mutations(const std::vector<Bytes>& seeds, size_t per_seed) {
  size_t cases = 0;
  for (const auto& seed : seeds) {
    for (size_t length = 0; length <= seed.size(); length += seed.size() > 4096 ? seed.size() / 1024 + 1 : 1) {
      ExerciseExact(seed, length);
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
          default: mutated.insert(mutated.begin() + long(at), uint8_t(Next() % 16 << 3 | 0x02)); break;
        }
      }
      ExerciseExact(mutated, mutated.size());
      ++cases;
    }
  }
  return cases;
}

size_t RandomInputs(size_t count) {
  for (size_t i = 0; i < count; ++i) {
    Bytes bytes;
    // Chains of plausible OBU headers with random sizes and payloads, so the parsers get past the first checks.
    while (bytes.size() < 512 && Next() % 6) {
      const uint8_t type = uint8_t(std::vector<uint8_t>{1, 2, 3, 4, 5, 6, 15}[Next() % 7]);
      Bytes payload(Next() % 48);
      for (auto& byte : payload) byte = uint8_t(Next());
      const Bytes obu = MakeObu(type, payload);
      bytes.insert(bytes.end(), obu.begin(), obu.end());
    }
    ExerciseExact(bytes, bytes.size());
  }
  return count;
}

std::vector<Bytes> ReadUnits(const char* directory) {
  std::vector<Bytes> units;
  std::vector<std::string> names;
  DIR* dir = opendir(directory);
  if (!dir) return units;
  while (dirent* entry = readdir(dir)) {
    const std::string name = entry->d_name;
    if (name.size() >= 4 && name.substr(name.size() - 4) == ".av1") names.push_back(name);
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

}  // namespace

int main(int argc, char** argv) {
  ReadsAnEncodersSequenceHeader();
  ReadsAWrittenSequenceHeader();
  ReadsTenBitAndFourFourFourSequenceHeaders();
  RefusesMalformedObus();
  RefusesInvalidUvlcAndOversizedDimensions();
  TellsKeyFrames();
  DirectIngestFollowsTheAv1KeyFrameRules();
  const Bytes sequence = MakeSequenceHeader(1920, 1080);
  const std::vector<Bytes> synthetic = {
    Join({kDelimiterObu, sequence, MakeFrame(0)}),
    Join({kDelimiterObu, MakeFrame(1)}),
    Join({sequence, MakeFrame(1), MakeObu(kPadding, {0, 0, 0})}),
  };
  size_t cases = Mutations(synthetic, 20000) + RandomInputs(40000);
  size_t real_units = 0, decoded = 0, keys = 0;
  uint32_t width = 0, height = 0;
  if (argc > 1) {
    const auto units = ReadUnits(argv[1]);
    real_units = units.size();
    DirectIngest ingest;
    for (const auto& unit : units) {
      DirectJob job;
      if (ingest.Ingest(rdx_present::kCodecAv1, unit.data(), unit.size(), 0, false, 0, job).action !=
          DirectAction::kDecode)
        continue;
      ++decoded;
      if (job.idr) {
        ++keys;
        width = job.width;
        height = job.height;
      }
    }
    CHECK(real_units > 0 && decoded == real_units);  // an encoder's stream is whole and starts at a key frame
    cases += Mutations(units, 400);
  }
  std::printf("av1-parse: %zu cases, %zu real units (%zu ingested, %zu key frames, %ux%u), %d failures\n", cases,
              real_units, decoded, keys, width, height, failures);
  return failures == 0 && cases >= 100000 ? 0 : 1;
}
