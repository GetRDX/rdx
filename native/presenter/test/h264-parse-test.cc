// Sanitizer test for h264-parse.h, decoder-state.h and direct-media-backlog.h: known streams,
// the frame_num rule, decoder session and failure recovery, the Direct media ingest and decode backlog, presentation,
// glass and stall rules
// (docs/direct.md §9, §11.6), and at least 100 000 random, truncated and mutated access units, also
// through the Direct media ingest. Build and run with native/presenter/test-h264-parse.mjs (AddressSanitizer and UBSan).
// An optional directory of real Annex-B frames (one access unit per file) adds truncations and mutations of each.
#include "h264-parse.h"
#include "decoder-state.h"
#include "direct-media-backlog.h"

#include <algorithm>
#include <array>
#include <cmath>
#include <cstdio>
#include <cstdlib>
#include <dirent.h>
#include <string>
#include <vector>

using namespace rdx_h264;

namespace {

int failures = 0;
#define CHECK(condition)                                                        \
  do {                                                                          \
    if (!(condition)) {                                                         \
      std::fprintf(stderr, "%s:%d: CHECK failed: %s\n", __FILE__, __LINE__, #condition); \
      ++failures;                                                               \
    }                                                                           \
  } while (0)

class BitWriter {
 public:
  void Bit(uint32_t bit) {
    if (bits_ % 8 == 0) bytes_.push_back(0);
    if (bit) bytes_.back() |= uint8_t(0x80 >> (bits_ % 8));
    ++bits_;
  }
  void Bits(uint32_t value, int count) { for (int i = count - 1; i >= 0; --i) Bit((value >> i) & 1); }
  void Ue(uint32_t value) {
    const uint64_t coded = uint64_t{value} + 1;
    int length = 0;
    while ((coded >> length) > 1) ++length;
    Bits(0, length);
    Bits(uint32_t(coded), length + 1);
  }
  void Se(int32_t value) { Ue(value > 0 ? uint32_t(value) * 2 - 1 : uint32_t(-value) * 2); }
  // rbsp_trailing_bits, then emulation prevention, then the NAL header in front.
  std::vector<uint8_t> Nal(uint8_t header) {
    Bit(1);
    while (bits_ % 8) Bit(0);
    std::vector<uint8_t> nal{header};
    int zeros = 0;
    for (uint8_t byte : bytes_) {
      if (zeros >= 2 && byte <= 3) { nal.push_back(3); zeros = 0; }
      nal.push_back(byte);
      zeros = byte == 0 ? zeros + 1 : 0;
    }
    return nal;
  }

 private:
  std::vector<uint8_t> bytes_;
  size_t bits_ = 0;
};

struct SpsSpec {
  uint32_t profile = 66, id = 0, width = 1670, height = 1080, log2_max_frame_num = 4;
  bool vui_colour = false;
};

std::vector<uint8_t> MakeSps(const SpsSpec& spec) {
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
      if (i == 0) for (int j = 0; j < 16; ++j) w.Se(j == 0 ? 8 : 0);  // one list: first delta, then repeat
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
  if (crop) { w.Ue(0); w.Ue(crop_right); w.Ue(0); w.Ue(crop_bottom); }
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
    w.Bit(0);  // chroma_loc_info_present_flag and the rest: all absent
    w.Bit(0);
    w.Bit(0);
    w.Bit(0);
    w.Bit(0);
  }
  return w.Nal(0x67);
}

std::vector<uint8_t> MakePps(uint32_t id, uint32_t sps_id) {
  BitWriter w;
  w.Ue(id);
  w.Ue(sps_id);
  w.Bit(0);
  w.Bit(0);
  w.Ue(0);
  return w.Nal(0x68);
}

std::vector<uint8_t> MakeSlice(bool idr, uint32_t frame_num, uint32_t log2_max_frame_num, uint8_t ref_idc = 3, uint32_t pps_id = 0) {
  BitWriter w;
  w.Ue(0);            // first_mb_in_slice
  w.Ue(idr ? 7 : 5);  // slice_type
  w.Ue(pps_id);
  w.Bits(frame_num, int(log2_max_frame_num));
  for (int i = 0; i < 40; ++i) w.Bit(i % 3 == 0);  // stand-in for the rest of the slice
  return w.Nal(uint8_t((ref_idc << 5) | (idr ? 5 : 1)));
}

std::vector<uint8_t> AnnexB(std::initializer_list<std::vector<uint8_t>> nals, bool four_byte = true) {
  std::vector<uint8_t> out;
  for (const auto& nal : nals) {
    if (four_byte) out.push_back(0);
    out.insert(out.end(), {0, 0, 1});
    out.insert(out.end(), nal.begin(), nal.end());
  }
  return out;
}

void KnownStreams() {
  auto sps = ParseSps(MakeSps({}).data(), MakeSps({}).size());
  CHECK(sps && sps->width == 1670 && sps->height == 1080 && sps->log2_max_frame_num == 4 && !sps->has_colour);
  const auto high_nal = MakeSps({100, 3, 3456, 2234, 8, true});
  auto high = ParseSps(high_nal.data(), high_nal.size());
  CHECK(high && high->id == 3 && high->width == 3456 && high->height == 2234 && high->log2_max_frame_num == 8);
  CHECK(high && high->has_colour && high->full_range && high->matrix == 1);
  const auto pps_nal = MakePps(7, 3);
  auto pps = ParsePps(pps_nal.data(), pps_nal.size());
  CHECK(pps && pps->id == 7 && pps->sps_id == 3);

  ParameterSets sets;
  AccessUnit unit;
  const auto idr = AnnexB({MakeSps({}), MakePps(0, 0), MakeSlice(true, 0, 4)});
  CHECK(AnalyzeAccessUnit(idr.data(), idr.size(), sets, unit) == Analysis::kOk);
  CHECK(unit.idr && unit.sps.width == 1670 && unit.slice.frame_num == 0 && unit.nals.size() == 3);
  const auto avcc = ToAvcc(unit);
  CHECK(avcc.size() == unit.avcc_size && avcc.size() == 4 + unit.first_slice->size);
  const auto p = AnnexB({MakeSlice(false, 1, 4)}, false);
  CHECK(AnalyzeAccessUnit(p.data(), p.size(), sets, unit) == Analysis::kOk && !unit.idr && unit.slice.frame_num == 1);
  ParameterSets empty;
  CHECK(AnalyzeAccessUnit(p.data(), p.size(), empty, unit) == Analysis::kMissingParameterSets);

  std::vector<Nal> nals;
  const uint8_t trailing[] = {0, 0, 0, 1, 0x41, 0x9a, 0, 0, 0, 0, 1, 0x41, 0x88, 0, 0};
  CHECK(SplitAnnexB(trailing, sizeof(trailing), nals) && nals.size() == 2 && nals[0].size == 2 && nals[1].size == 2);
  const uint8_t no_start[] = {0x41, 0, 0, 1, 0x41};
  CHECK(!SplitAnnexB(no_start, sizeof(no_start), nals));
  const uint8_t empty_nal[] = {0, 0, 1, 0, 0, 1, 0x41};
  CHECK(!SplitAnnexB(empty_nal, sizeof(empty_nal), nals));
  const uint8_t forbidden[] = {0, 0, 1, 0xc1, 0x22};
  CHECK(!SplitAnnexB(forbidden, sizeof(forbidden), nals));
}

void FrameNumRule() {
  FrameNumTracker tracker;
  CHECK(!tracker.Accept(false, 0, 3, 4));  // nothing before the first IDR
  CHECK(tracker.Accept(true, 0, 3, 4));
  CHECK(tracker.Accept(false, 1, 3, 4));
  CHECK(tracker.Accept(false, 2, 0, 4));  // a non-reference picture: PrevRefFrameNum stays 1
  CHECK(tracker.Accept(false, 2, 0, 4));
  CHECK(tracker.Accept(false, 2, 3, 4));
  CHECK(!tracker.Accept(false, 4, 3, 4));  // 3 is missing
  CHECK(!tracker.Accept(false, 5, 3, 4));  // and stays missing until an IDR
  CHECK(tracker.Accept(true, 0, 3, 4));
  for (uint32_t n = 1; n < 16; ++n) CHECK(tracker.Accept(false, n, 3, 4));
  CHECK(tracker.Accept(false, 0, 3, 4));  // wraps at MaxFrameNum = 16
}

void DecoderSessionReopens() {
  using rdx_present::DecoderSession;
  const std::vector<uint8_t> sps = {0x67, 1, 2}, pps = {0x68, 3}, other_sps = {0x67, 9, 9};
  DecoderSession session;
  CHECK(session.NeedsOpen(sps, pps));  // nothing open yet
  session.Opened(sps, pps);
  CHECK(!session.NeedsOpen(sps, pps));  // a healthy session keeps decoding periodic IDRs
  CHECK(session.NeedsOpen(other_sps, pps));  // a resize changes the SPS
  session.Closed();  // opening the new one failed
  CHECK(session.NeedsOpen(sps, pps));  // so the next IDR retries even with the old sets
  session.Opened(sps, pps);
  session.Failed();  // VideoToolbox rejected a frame, e.g. an invalidated session after sleep
  CHECK(session.NeedsOpen(sps, pps));
  session.Opened(sps, pps);
  CHECK(!session.NeedsOpen(sps, pps));
}

void DecodeRecoveryCountsCurrentFailures() {
  using rdx_present::DecodeRecovery;
  DecodeRecovery recovery;
  CHECK(!recovery.Failure(0, 3));  // no failure recorded
  CHECK(!recovery.Failure(2, 3));  // already answered by the resync that started generation 3
  CHECK(recovery.AllowsKeyRequests());
  for (int i = 1; i < DecodeRecovery::kMaxFailedResyncs; ++i) {
    CHECK(recovery.Failure(3 + i, 3 + i));
    CHECK(recovery.AllowsKeyRequests());
  }
  CHECK(recovery.Failure(10, 10));
  CHECK(!recovery.AllowsKeyRequests());  // a stream the decoder cannot take stops forcing key frames
  recovery.Decoded();
  CHECK(recovery.AllowsKeyRequests());
  CHECK(recovery.Failure(11, 11));
  CHECK(recovery.AllowsKeyRequests());
}

using rdx_present::DirectAction;
using rdx_present::DirectIngest;
using rdx_present::DirectJob;

// RECOVER reasons (docs/direct.md §5.12).
constexpr uint32_t kDecodeBacklog = 4, kStreamError = 5;

DirectAction Feed(DirectIngest& ingest, const std::vector<uint8_t>& bytes, DirectJob& job, size_t queued = 0,
                  uint64_t failed_generation = 0, uint32_t* reason = nullptr, bool backlog = false) {
  const auto decision = ingest.Ingest(rdx_present::kCodecH264, bytes.data(), bytes.size(), queued, backlog, failed_generation, job);
  if (reason) *reason = decision.reason;
  return decision.action;
}

void DirectIngestResyncsOnStreamErrors() {
  const auto idr = AnnexB({MakeSps({}), MakePps(0, 0), MakeSlice(true, 0, 4)});
  const auto p = [](uint32_t n) { return AnnexB({MakeSlice(false, n, 4)}, false); };
  DirectIngest ingest;
  DirectJob job;
  uint32_t reason = 0;
  // Before the first IDR a P-frame is a stream error, asked about once.
  CHECK(Feed(ingest, p(1), job, 0, 0, &reason) == DirectAction::kRequestKey && reason == kStreamError);
  CHECK(Feed(ingest, p(2), job) == DirectAction::kSkip);
  CHECK(Feed(ingest, idr, job) == DirectAction::kDecode);
  const uint64_t first = job.generation;
  CHECK(job.idr && !job.sps.empty() && !job.pps.empty() && job.width == 1670 && job.height == 1080);
  CHECK(job.avcc.size() == 4 + MakeSlice(true, 0, 4).size());
  CHECK(Feed(ingest, p(1), job) == DirectAction::kDecode && !job.idr && job.sps.empty() && job.generation == first);
  CHECK(ingest.generation() == first);
  // A frame_num gap: queued jobs of the old generation are dropped and the next IDR starts a new one.
  CHECK(Feed(ingest, p(3), job, 0, 0, &reason) == DirectAction::kRequestKey && reason == kStreamError);
  CHECK(ingest.generation() != first);
  CHECK(Feed(ingest, p(4), job) == DirectAction::kSkip);
  CHECK(Feed(ingest, idr, job) == DirectAction::kDecode && job.generation > first);
  // A parse failure.
  const std::vector<uint8_t> garbage = {0, 0, 0, 1, 0x41};
  CHECK(Feed(ingest, garbage, job, 0, 0, &reason) == DirectAction::kRequestKey && reason == kStreamError);
  CHECK(Feed(ingest, idr, job) == DirectAction::kDecode);
  // Missing parameter sets on a non-IDR.
  const auto unknown_pps = AnnexB({MakeSlice(false, 1, 4, 3, 9)}, false);
  CHECK(Feed(ingest, unknown_pps, job, 0, 0, &reason) == DirectAction::kRequestKey && reason == kStreamError);
  CHECK(Feed(ingest, idr, job) == DirectAction::kDecode);
  // New parameter sets can only start at an IDR.
  const auto resized_p = AnnexB({MakeSps({66, 0, 1280, 828, 4}), MakePps(0, 0), MakeSlice(false, 1, 4)});
  CHECK(Feed(ingest, resized_p, job, 0, 0, &reason) == DirectAction::kRequestKey && reason == kStreamError);
  const auto resized_idr = AnnexB({MakeSps({66, 0, 1280, 828, 4}), MakePps(0, 0), MakeSlice(true, 0, 4)});
  CHECK(Feed(ingest, resized_idr, job) == DirectAction::kDecode && job.width == 1280 && job.height == 828);
  CHECK(Feed(ingest, p(1), job) == DirectAction::kDecode);
  // An oversized or over-rate frame the addon refuses is a stream error too.
  CHECK(ingest.Reject().action == DirectAction::kRequestKey);
  CHECK(ingest.Reject().action == DirectAction::kSkip);
  CHECK(Feed(ingest, p(2), job) == DirectAction::kSkip);
  CHECK(Feed(ingest, idr, job) == DirectAction::kDecode);
}

void DirectIngestFollowsDecodeFailures() {
  const auto idr = AnnexB({MakeSps({}), MakePps(0, 0), MakeSlice(true, 0, 4)});
  const auto p = [](uint32_t n) { return AnnexB({MakeSlice(false, n, 4)}, false); };
  DirectIngest ingest;
  DirectJob job;
  CHECK(Feed(ingest, idr, job) == DirectAction::kDecode);
  const uint64_t failed = job.generation;
  // The endpoint requests the key frame after a decode error, so the addon only waits for it.
  CHECK(Feed(ingest, p(1), job, 0, failed) == DirectAction::kSkip);
  CHECK(ingest.generation() != failed);
  CHECK(Feed(ingest, p(2), job, 0, failed) == DirectAction::kSkip);
  CHECK(Feed(ingest, idr, job, 0, failed) == DirectAction::kDecode);
  // A failure reported for an older generation was answered by the resync that ended it.
  CHECK(Feed(ingest, p(1), job, 0, failed) == DirectAction::kDecode);
}

void DirectIngestBoundsTheDecodeBacklog() {
  const auto idr = AnnexB({MakeSps({}), MakePps(0, 0), MakeSlice(true, 0, 4)});
  const auto p = [](uint32_t n) { return AnnexB({MakeSlice(false, n, 4)}, false); };
  DirectIngest ingest;
  DirectJob job;
  uint32_t reason = 0;
  constexpr bool kExceeded = true;
  CHECK(Feed(ingest, idr, job) == DirectAction::kDecode);
  // The count of queued jobs alone no longer resyncs: the backlog rule (DecodeBacklog) decides.
  CHECK(Feed(ingest, p(1), job, DirectIngest::kMaxQueuedKeyFrameJobs) == DirectAction::kDecode);
  const uint64_t before = ingest.generation();
  CHECK(Feed(ingest, p(2), job, 5, 0, &reason, kExceeded) == DirectAction::kRequestKey && reason == kDecodeBacklog);
  CHECK(ingest.generation() != before);  // the queued non-IDR jobs are now stale
  CHECK(Feed(ingest, p(3), job, 5, 0, &reason, kExceeded) == DirectAction::kSkip);
  // An IDR ends a backlog: it is decoded and everything queued before it is dropped.
  const uint64_t waiting = ingest.generation();
  CHECK(Feed(ingest, idr, job, 5, 0, nullptr, kExceeded) == DirectAction::kDecode && job.generation != waiting);
  CHECK(Feed(ingest, p(1), job, 1) == DirectAction::kDecode && job.generation == ingest.generation());
  // An IDR while the backlog is not exceeded keeps the queued jobs of its generation.
  const uint64_t kept = ingest.generation();
  CHECK(Feed(ingest, idr, job, 3) == DirectAction::kDecode && job.generation == kept);
  // A decoder that stops completing jobs cannot make key frames queue without bound: past the hard cap an IDR is
  // dropped too, with one key request per resync, and decoding resumes when the queue drains.
  const size_t full = DirectIngest::kMaxQueuedKeyFrameJobs;
  CHECK(Feed(ingest, idr, job, full - 1, 0, nullptr, kExceeded) == DirectAction::kDecode);
  const uint64_t capped = ingest.generation();
  CHECK(Feed(ingest, idr, job, full, 0, &reason, kExceeded) == DirectAction::kRequestKey && reason == kDecodeBacklog);
  CHECK(ingest.generation() != capped);  // everything queued is stale
  CHECK(Feed(ingest, idr, job, full) == DirectAction::kSkip);
  CHECK(Feed(ingest, p(1), job, full) == DirectAction::kSkip);
  CHECK(Feed(ingest, idr, job, 0) == DirectAction::kDecode && job.generation == ingest.generation());
}

using rdx_present::DecodeBacklog;

struct BacklogCheck {
  int64_t now_us;
  size_t waiting;
  int64_t oldest_wait_us;  // -1 when nothing waits
  bool exceeded;
};

// A serial decoder fed at `arrivals_us`, each job decoding in `decode_us`. Before each job is queued, as ingest does,
// records what waits and whether the backlog counts as exceeded; an exceeded backlog does not change the simulation.
std::vector<BacklogCheck> SimulateBacklog(const std::vector<int64_t>& arrivals_us, int64_t decode_us) {
  DecodeBacklog backlog;
  std::vector<uint64_t> tickets;
  std::vector<BacklogCheck> checks;
  int64_t decoder_free_us = 0;
  size_t handed = 0;
  for (const int64_t now : arrivals_us) {
    while (handed < tickets.size() && std::max(decoder_free_us, arrivals_us[handed]) <= now) {
      decoder_free_us = std::max(decoder_free_us, arrivals_us[handed]) + decode_us;
      backlog.Handed(tickets[handed++]);
    }
    const int64_t oldest = handed < tickets.size() ? now - arrivals_us[handed] : -1;
    checks.push_back({now, backlog.waiting(), oldest, backlog.Exceeded(now)});
    tickets.push_back(backlog.Queued(now));
  }
  return checks;
}

void DecodeBacklogIsTimeBased() {
  // A burst after a link blackout: seven busy frames back to back, decoded serially in 4.7 ms each, then the stream
  // resumes at 60 fps. The old rule (more than 4 queued) resynced here; the backlog drains without one.
  std::vector<int64_t> burst;
  for (int i = 0; i < 7; ++i) burst.push_back(1000000 + i * 50);
  for (int i = 1; i < 120; ++i) burst.push_back(1000000 + i * 16667);
  size_t most = 0;
  for (const BacklogCheck& check : SimulateBacklog(burst, 4700)) {
    CHECK(!check.exceeded);
    most = std::max(most, check.waiting);
  }
  CHECK(most > 4);
  // A decoder slower than the stream (30 ms per frame at 13 ms arrivals): exceeded once the oldest job has waited
  // 100 ms, not before, and long before 16 jobs wait.
  std::vector<int64_t> steady;
  for (int i = 0; i < 80; ++i) steady.push_back(2000000 + i * 13000);
  const auto checks = SimulateBacklog(steady, 30000);
  const auto first = std::find_if(checks.begin(), checks.end(), [](const BacklogCheck& c) { return c.exceeded; });
  CHECK(first != checks.end());
  if (first != checks.end()) {
    CHECK(first->oldest_wait_us >= DecodeBacklog::kMaxWaitUs && first->waiting <= DecodeBacklog::kMaxJobs);
    CHECK(first != checks.begin() && std::prev(first)->oldest_wait_us < DecodeBacklog::kMaxWaitUs);
  }
  for (const BacklogCheck& check : checks)
    CHECK(check.exceeded == (check.waiting > DecodeBacklog::kMaxJobs || check.oldest_wait_us >= DecodeBacklog::kMaxWaitUs));
  // More than 16 waiting is exceeded however young they are.
  DecodeBacklog backlog;
  for (size_t i = 0; i < DecodeBacklog::kMaxJobs; ++i) backlog.Queued(5000000);
  CHECK(!backlog.Exceeded(5000000));
  const uint64_t last = backlog.Queued(5000000);
  CHECK(backlog.waiting() == 17 && backlog.Exceeded(5000000));
  // Only waiting jobs count: handed, forgotten and dropped ones do not.
  backlog.Forget(last);
  CHECK(backlog.waiting() == 16 && !backlog.Exceeded(5000000));
  backlog.Handed(3);
  CHECK(backlog.waiting() == 13 && !backlog.Exceeded(5099999) && backlog.Exceeded(5100000));
  backlog.Dropped();  // a new generation: the jobs still queued behind the decoder are stale
  CHECK(backlog.waiting() == 0 && !backlog.Exceeded(9000000));
  const uint64_t next = backlog.Queued(9000000);
  CHECK(next == last + 1);
  backlog.Handed(last);  // a stale job leaving the queue later hands nothing newer
  CHECK(backlog.waiting() == 1 && !backlog.Exceeded(9099999) && backlog.Exceeded(9100000));
  backlog.Handed(next);
  CHECK(backlog.waiting() == 0);
}

void DirectIngestRestartsPerAttempt() {
  const auto idr = AnnexB({MakeSps({}), MakePps(0, 0), MakeSlice(true, 0, 4)});
  DirectIngest ingest;
  DirectJob job;
  CHECK(Feed(ingest, idr, job) == DirectAction::kDecode);
  const uint64_t old = job.generation;
  ingest.Restart();
  CHECK(ingest.generation() != old);
  // Parameter sets are per source: a new attempt's P-frame cannot use the last attempt's.
  CHECK(Feed(ingest, AnnexB({MakeSlice(false, 1, 4)}, false), job) == DirectAction::kRequestKey);
  CHECK(Feed(ingest, idr, job) == DirectAction::kDecode && job.generation != old);
}

void DirectPresentationHoldsTheLastFrame() {
  using rdx_present::DirectVisibility;
  constexpr int64_t kSecond = 1000000;
  DirectVisibility v;
  v.NewAttempt();
  v.Layout(true);
  CHECK(!v.Shown(0));  // hidden until the attempt has a frame
  CHECK(v.AllowsDrawing());
  v.FirstDrawable();
  CHECK(v.Shown(0));
  v.Layout(false);
  CHECK(!v.Shown(0));
  v.Layout(true);
  CHECK(v.Shown(0));
  // Presenting, then failure: the last frame stays for at most FALLBACK_HOLD_MAX.
  v.Presenting();
  v.Terminal(10 * kSecond);
  CHECK(!v.AllowsDrawing());
  CHECK(v.Shown(10 * kSecond) && v.Shown(11 * kSecond - 1));
  CHECK(v.HoldEndsAt() == 11 * kSecond);
  CHECK(!v.Shown(11 * kSecond));
  // A new attempt is hidden again until its own first drawable.
  v.NewAttempt();
  CHECK(!v.Shown(12 * kSecond) && v.AllowsDrawing() && v.HoldEndsAt() == 0);
  v.FirstDrawable();
  v.Presenting();
  v.Terminal(20 * kSecond);
  CHECK(v.Shown(20 * kSecond + 1));
  v.Layout(false);  // the renderer saw WebRTC video again: the hold ends for good
  v.Layout(true);
  CHECK(!v.Shown(20 * kSecond + 2));
  // Failing before presenting has no hold.
  v.NewAttempt();
  v.FirstDrawable();
  CHECK(v.Shown(30 * kSecond));
  v.Terminal(30 * kSecond);
  CHECK(!v.Shown(30 * kSecond) && v.HoldEndsAt() == 0);
  // Destruction and window loss hide at once, hold or not.
  v.NewAttempt();
  v.FirstDrawable();
  v.Presenting();
  v.Terminal(40 * kSecond);
  CHECK(v.Shown(40 * kSecond));
  v.Destroyed();
  CHECK(!v.Shown(40 * kSecond));
  v.NewAttempt();
  v.FirstDrawable();
  CHECK(!v.Shown(41 * kSecond));
}

// Display-link stamps for refreshes first..first+count-1 of a grid, rounded to whole microseconds as the addon does.
void FeedGrid(rdx_present::GlassClock& clock, double anchor, double period, int first, int count) {
  for (int i = first; i < first + count; ++i) clock.Refresh(std::llround(anchor + i * period), period);
}

void GlassTimesFollowTheRefreshGrid() {
  using rdx_present::GlassClock;
  // Stamps and grid points are whole microseconds, so a computed refresh may differ from the test's by one.
  const auto near = [](int64_t a, int64_t b) { return std::llabs(a - b) <= 1; };
  const double period = 1000000.0 / 60;
  const double anchor = 1000000;
  const auto on_grid = [&](int k) { return static_cast<int64_t>(std::llround(anchor + k * period)); };
  GlassClock clock;
  CHECK(clock.Glass(1000000) == 0);  // no grid known
  // The first grid is learned from GLASS_SEED_REFRESHES consecutive stamps one nominal period apart: a presenter's
  // first drawable can follow its creation closely, and before it the link is calm.
  FeedGrid(clock, anchor, period, 0, GlassClock::kSeedRefreshes);
  CHECK(clock.Glass(on_grid(3)) == 0);
  FeedGrid(clock, anchor, period, GlassClock::kSeedRefreshes, 1);
  CHECK(near(clock.Glass(on_grid(3)), on_grid(3)));
  FeedGrid(clock, anchor, period, GlassClock::kSeedRefreshes + 1, GlassClock::kCalmRefreshes);
  // On-grid times map to themselves, with whole-microsecond rounding either way; a time more than
  // GLASS_ON_GRID_TOLERANCE after a refresh waits for the next one.
  for (int k = -45; k <= 45; ++k) {
    const int64_t refresh = on_grid(k);
    for (const int64_t presented : {refresh - 1, refresh, refresh + 1, refresh + GlassClock::kOnGridToleranceUs - 2}) {
      const int64_t glass = clock.Glass(presented);
      CHECK(glass - presented >= 0 && glass - presented <= 2);
    }
    CHECK(near(clock.Glass(refresh + GlassClock::kOnGridToleranceUs + 2), on_grid(k + 1)));
  }
  CHECK(near(clock.Glass(1030000), on_grid(2)));
  CHECK(near(clock.Glass(1000000 - 40000), on_grid(-2)));  // before the latest refresh, on the same grid
  CHECK(clock.Glass(0) == 0);
  // presented -> glass is in [0, period + tolerance) and lands on the grid.
  for (int64_t presented = 900000; presented < 1300000; presented += 997) {
    const int64_t glass = clock.Glass(presented);
    CHECK(glass - presented >= 0 && glass - presented < period + GlassClock::kOnGridToleranceUs);
    const double phase = std::fmod(double(glass - 1000000), period);
    CHECK(glass == presented || std::min(std::fabs(phase), period - std::fabs(phase)) < 1.0);
  }
  // A layer presenting with display sync off makes the display link's stamps jump off the grid in most callbacks
  // (its rate-scaled period then reads 12-17 ms at 60 Hz): the grid learned before stays, extrapolated.
  uint64_t state = 7;
  int64_t stamp = on_grid(8);
  for (int i = 0; i < 3000; ++i) {
    state = state * 6364136223846793005ULL + 1442695040888963407ULL;
    stamp += 12400 + static_cast<int64_t>((state >> 33) % 4900);
    if (i % 5 == 4) stamp = on_grid(static_cast<int>((stamp - anchor) / period) + 1);  // a short calm stretch
    clock.Refresh(stamp, period);
    const int k = static_cast<int>(std::floor((stamp - anchor) / period));
    CHECK(near(clock.Glass(on_grid(k) + 5), on_grid(k) + 5));
    CHECK(near(clock.Glass(on_grid(k) + 5000), on_grid(k + 1)));
  }
  // Presented times a second or more from the last callback: the link stopped, the grid is not trusted.
  CHECK(clock.Glass(stamp + 999999) != 0);
  CHECK(clock.Glass(stamp + 1000000) == 0);
  // Once a grid is known, short calm runs on a wrong phase (up to 4 calm spacings while a sync-off layer presented) do
  // not move it.
  const int64_t before_short_run = clock.Glass(on_grid(static_cast<int>((stamp - anchor) / period)) + 5000);
  const double wrong = stamp + 7000.0;
  FeedGrid(clock, wrong, period, 1, GlassClock::kCalmRefreshes - 1);
  CHECK(clock.Glass(on_grid(static_cast<int>((stamp - anchor) / period)) + 5000) == before_short_run);
  stamp = std::llround(wrong + (GlassClock::kCalmRefreshes - 1) * period);
  // Calm refreshes on another grid (a display mode change) move the grid.
  const double moved = stamp + 5000.0;
  FeedGrid(clock, moved, period, 1, GlassClock::kCalmRefreshes + 1);
  const int64_t moved_refresh = std::llround(moved + 20 * period);
  CHECK(near(clock.Glass(moved_refresh - 3000), moved_refresh));
  clock.SetVariable(true);  // variable refresh: the OS-reported time is the glass time
  CHECK(clock.Glass(moved_refresh - 3000) == moved_refresh - 3000);
  clock.SetVariable(false);
  // Another display before the layer presented: nothing is known until its own calm refreshes.
  clock.Clear();
  CHECK(clock.Glass(moved_refresh - 3000) == 0);
  FeedGrid(clock, moved, period, 30, GlassClock::kSeedRefreshes);
  CHECK(clock.Glass(moved_refresh - 3000) == 0);
  FeedGrid(clock, moved, period, 30 + GlassClock::kSeedRefreshes, 1);
  CHECK(near(clock.Glass(moved_refresh - 3000), moved_refresh));
  // A new nominal period (a mode change) starts over.
  const double faster = 1000000.0 / 120;
  clock.Refresh(std::llround(moved + 40 * period), faster);
  CHECK(clock.Glass(moved_refresh - 3000) == 0);
}

// Calm stamps at an arbitrary phase, as a display-sync-off layer's presents leave them: a jump off the grid, then
// `spacings` stamps one nominal period apart. Returns the last one.
int64_t FeedDisturbedRun(rdx_present::GlassClock& clock, int64_t after, double phase, double period, int spacings) {
  const double start = static_cast<double>(after) + 3 * period + phase;
  for (int i = 0; i <= spacings; ++i) clock.Refresh(std::llround(start + i * period), period);
  return std::llround(start + spacings * period);
}

// Once the presenter's layer presents, a calm run can be a disturbed one at another phase (the viewer Mac's display-link
// traces show runs of 3 and 4 calm spacings 0.8 to 6.2 ms off the grid), so every grid, the first one too, waits for
// GLASS_CALM_REFRESHES calm spacings: glass stays unknown rather than wrong after a first drawable that beat the seed,
// another display or a mode change.
void GlassSeedsOnlyBeforeTheLayerPresents() {
  using rdx_present::GlassClock;
  const auto near = [](int64_t a, int64_t b) { return std::llabs(a - b) <= 1; };
  const double period = 1000000.0 / 60;
  const double anchor = 1000000;
  const auto on_grid = [&](int k) { return static_cast<int64_t>(std::llround(anchor + k * period)); };
  const auto between = [](int64_t refresh) { return refresh + 5000; };  // a presented time between two refreshes
  const int longest_disturbed = GlassClock::kCalmRefreshes - 1;

  // The first drawable came one calm spacing after the link started: the run that goes on is no seed.
  GlassClock early;
  FeedGrid(early, anchor, period, 0, 2);
  early.LayerPresents();
  FeedGrid(early, anchor, period, 2, GlassClock::kSeedRefreshes);
  CHECK(early.Glass(between(on_grid(4))) == 0);
  int64_t stamp = FeedDisturbedRun(early, on_grid(4), 6157, period, longest_disturbed);
  CHECK(early.Glass(between(stamp)) == 0);
  // A pause in the presents: a long calm run, on the display's grid.
  const int k = static_cast<int>((stamp - anchor) / period) + 3;
  FeedGrid(early, anchor, period, k, GlassClock::kCalmRefreshes);
  CHECK(early.Glass(between(on_grid(k + 7))) == 0);
  FeedGrid(early, anchor, period, k + GlassClock::kCalmRefreshes, 1);
  CHECK(near(early.Glass(between(on_grid(k + 8))), on_grid(k + 9)));

  // Before the layer presents, GLASS_SEED_REFRESHES calm spacings learn the grid. Another display afterwards needs the
  // long run: the layer presents there too.
  GlassClock moved;
  FeedGrid(moved, anchor, period, 0, GlassClock::kSeedRefreshes + 1);
  CHECK(near(moved.Glass(between(on_grid(3))), on_grid(4)));
  moved.LayerPresents();
  moved.Clear();
  stamp = FeedDisturbedRun(moved, on_grid(3), -1909, period, longest_disturbed);
  CHECK(moved.Glass(between(stamp)) == 0);
  const double other = anchor + 4321;
  const int j = static_cast<int>((stamp - other) / period) + 3;
  FeedGrid(moved, other, period, j, GlassClock::kCalmRefreshes + 1);
  const int64_t other_refresh = std::llround(other + (j + GlassClock::kCalmRefreshes) * period);
  CHECK(near(moved.Glass(other_refresh - 3000), other_refresh));

  // A mode change while the layer presents: the new period's grid needs the long run too.
  const double faster = 1000000.0 / 120;
  moved.Refresh(other_refresh + 20000, faster);
  CHECK(moved.Glass(other_refresh + 20000) == 0);
  stamp = FeedDisturbedRun(moved, other_refresh + 20000, -905, faster, longest_disturbed);
  CHECK(moved.Glass(stamp + 4000) == 0);
  const double fast_anchor = static_cast<double>(stamp) + 3 * faster + 777;
  FeedGrid(moved, fast_anchor, faster, 0, GlassClock::kCalmRefreshes + 1);
  const int64_t fast_refresh = std::llround(fast_anchor + GlassClock::kCalmRefreshes * faster);
  CHECK(near(moved.Glass(fast_refresh - 3000), fast_refresh));
}

// While and after a display-sync-off layer presents, the link can slew back towards the display's grid: each spacing
// within a few microseconds of the nominal period, the phase moving by as much each refresh (the viewer Mac's link,
// presents at 60 Hz: 1.8 to 4.5 us per refresh for 3.8 s, 0.9 to 0.3 ms off the grid). Such stamps are not calm.
void GlassIgnoresASlewingLink() {
  using rdx_present::GlassClock;
  const auto near = [](int64_t a, int64_t b) { return std::llabs(a - b) <= 1; };
  const double period = 1000000.0 / 60;
  const double anchor = 1000000;
  const auto on_grid = [&](int k) { return static_cast<int64_t>(std::llround(anchor + k * period)); };
  const double slew = 1.9;  // microseconds per refresh
  const auto feed_slewing = [&](GlassClock& clock, double from, int count) {
    for (int i = 0; i < count; ++i) clock.Refresh(std::llround(from + i * (period - slew)), period);
  };
  GlassClock clock;
  FeedGrid(clock, anchor, period, 0, GlassClock::kSeedRefreshes + 1);
  clock.LayerPresents();
  feed_slewing(clock, anchor + 10 * period + 900, 240);
  for (int k = 240; k < 250; ++k) CHECK(near(clock.Glass(on_grid(k) + 5000), on_grid(k + 1)));
  // Nor does a slewing link give a first grid once the layer presents.
  GlassClock fresh;
  fresh.LayerPresents();
  feed_slewing(fresh, anchor + 900, 240);
  CHECK(fresh.Glass(on_grid(240)) == 0);
}

// A display's refresh runs off its nominal period against the host clock (2.6 ppm on the viewer Mac). Within
// GLASS_CLOCK_OFFSET its calm stamps stay calm while the layer presents, so the grid is relearned from them instead of
// drifting away.
void GlassFollowsADisplayOffNominal() {
  using rdx_present::GlassClock;
  const double nominal = 1000000.0 / 60;
  const double anchor = 1000000;
  const int count = 3000;
  for (const double offset : {GlassClock::kClockOffset, -GlassClock::kClockOffset}) {
    const double actual = nominal * (1 + offset);
    const auto refresh = [&](int k) { return static_cast<int64_t>(std::llround(anchor + k * actual)); };
    GlassClock clock;
    for (int k = 0; k <= GlassClock::kSeedRefreshes; ++k) clock.Refresh(refresh(k), nominal);
    clock.LayerPresents();
    for (int k = GlassClock::kSeedRefreshes + 1; k < count; ++k) clock.Refresh(refresh(k), nominal);
    for (int k = count - 5; k < count + 5; ++k) CHECK(std::llabs(clock.Glass(refresh(k) - 5000) - refresh(k)) <= 20);
  }
}

// Forward conversion of 0-255 RGB to 8-bit Y'CbCr code values (unrounded), as an encoder does.
std::array<double, 3> ToYcbcr(double r, double g, double b, double kr, double kb, bool full) {
  const double y = kr * r + (1 - kr - kb) * g + kb * b;
  const double cb = (b - y) / (2 * (1 - kb)), cr = (r - y) / (2 * (1 - kr));
  if (full) return {y, 128 + cb, 128 + cr};
  return {16 + y * 219 / 255, 128 + cb * 224 / 255, 128 + cr * 224 / 255};
}

void YcbcrConversionInvertsTheEncoder() {
  using rdx_present::ConversionFor;
  using rdx_present::YcbcrMatrix;
  struct Case { YcbcrMatrix matrix; double kr, kb; };
  const Case cases[] = {{YcbcrMatrix::kBt601, 0.299, 0.114}, {YcbcrMatrix::kBt709, 0.2126, 0.0722},
                        {YcbcrMatrix::kBt2020, 0.2627, 0.0593}, {YcbcrMatrix::kSmpte240, 0.212, 0.087}};
  const double colours[][3] = {{0, 0, 0}, {255, 255, 255}, {128, 128, 128}, {255, 0, 0}, {0, 255, 0}, {0, 0, 255},
                               {16, 200, 90}, {250, 128, 3}};
  for (const Case& c : cases) {
    for (const bool full : {false, true}) {
      const auto conversion = ConversionFor(c.matrix, full);
      for (const auto& rgb : colours) {
        const auto code = ToYcbcr(rgb[0], rgb[1], rgb[2], c.kr, c.kb, full);
        // The shader reads normalized texture values and applies rgb = M (ycbcr - offset).
        double in[3];
        for (int i = 0; i < 3; ++i) in[i] = code[i] / 255.0 - conversion.offset[i];
        for (int row = 0; row < 3; ++row) {
          const float* m = conversion.rows[row];
          const double out = 255 * (m[0] * in[0] + m[1] * in[1] + m[2] * in[2]);
          CHECK(std::fabs(out - rgb[row]) < 0.01);
        }
        // Rounded 8-bit samples stay within one code value of the source.
        for (int i = 0; i < 3; ++i) in[i] = std::round(code[i]) / 255.0 - conversion.offset[i];
        for (int row = 0; row < 3; ++row) {
          const float* m = conversion.rows[row];
          const double out = std::clamp(255 * (m[0] * in[0] + m[1] * in[1] + m[2] * in[2]), 0.0, 255.0);
          CHECK(std::fabs(out - rgb[row]) <= 1.5);
        }
      }
    }
  }
  // The probe's luma: limited-range Y rescaled to 0-255, so a mid-grey still reads 128.
  CHECK(std::fabs(rdx_present::LumaCodeValue(16, false)) < 1e-9 && std::fabs(rdx_present::LumaCodeValue(235, false) - 255) < 1e-9);
  CHECK(std::fabs(rdx_present::LumaCodeValue(ToYcbcr(128, 128, 128, 0.2126, 0.0722, false)[0], false) - 128) < 1e-9);
  CHECK(rdx_present::LumaCodeValue(5, false) == 0 && rdx_present::LumaCodeValue(250, false) == 255);
  CHECK(rdx_present::LumaCodeValue(77, true) == 77);
}

void ChromaSitingShiftsTheChromaSample() {
  using rdx_present::ChromaShift;
  using rdx_present::ChromaSiting;
  // Normalized texture coordinates for a 1280x828 luma plane. H.264's default (left) sits chroma on the even luma
  // columns and between rows: half a luma pixel to the right of the plain texture mapping.
  const auto left = ChromaShift(ChromaSiting::kLeft, 1280, 828);
  CHECK(std::fabs(left[0] - 0.5 / 1280) < 1e-9 && left[1] == 0);
  const auto center = ChromaShift(ChromaSiting::kCenter, 1280, 828);
  CHECK(center[0] == 0 && center[1] == 0);
  const auto top_left = ChromaShift(ChromaSiting::kTopLeft, 1280, 828);
  CHECK(std::fabs(top_left[0] - 0.5 / 1280) < 1e-9 && std::fabs(top_left[1] - 0.5 / 828) < 1e-9);
  const auto bottom = ChromaShift(ChromaSiting::kBottom, 1280, 828);
  CHECK(bottom[0] == 0 && std::fabs(bottom[1] + 0.5 / 828) < 1e-9);
}

void DecodeStallsAreReportedOnce() {
  using rdx_present::DecodeStallWatch;
  DecodeStallWatch watch;
  CHECK(!watch.Stalled(10000000));  // queued jobs that were never handed to the decoder do not count
  watch.Handed(1, 1000000);
  CHECK(!watch.Stalled(1499999));
  watch.Completed(1);
  CHECK(!watch.Stalled(2000000));
  watch.Handed(2, 3000000);
  CHECK(watch.Stalled(3500000));
  CHECK(!watch.Stalled(3600000));  // once
  watch.Completed(2);
  watch.Reset();
  watch.Handed(3, 4000000);
  CHECK(watch.Stalled(4500000));
  // A job still hung inside the decoder when the next attempt starts is reported against that attempt: the
  // serial decode queue stays blocked, so no later job is ever handed to replace it.
  watch.Reset();
  CHECK(watch.Stalled(4600000));
  CHECK(!watch.Stalled(4700000));
  watch.Completed(3);
  watch.Reset();
  CHECK(!watch.Stalled(9000000));
  // Async in-flight decode jobs: completing an earlier job must not mask a later hung job.
  watch.Handed(4, 10000000);
  watch.Handed(5, 10010000);
  watch.Completed(4);
  CHECK(!watch.Stalled(10509999));
  CHECK(watch.Stalled(10510000));
  watch.Completed(5);
  watch.Reset();
  CHECK(!watch.Stalled(12000000));
  // Out-of-order / synchronous VT error on a later frame must not pop an earlier hung frame's timestamp
  // and mask decode_stalled; duplicate or unknown completions must also leave earlier hung frames intact.
  watch.Handed(10, 20000000);
  watch.Handed(11, 20400000);
  watch.Completed(11);
  watch.Completed(11);
  watch.Completed(999);
  CHECK(!watch.Stalled(20499999));
  CHECK(watch.Stalled(20500000));
  watch.Completed(10);
  watch.Reset();
  CHECK(!watch.Stalled(22000000));
}

uint64_t state = 0x9e3779b97f4a7c15ULL;
uint64_t Next() {
  state ^= state << 13;
  state ^= state >> 7;
  state ^= state << 17;
  return state;
}

// Every parser entry point the addon uses, on one input; the result does not matter, memory safety does.
void Exercise(const uint8_t* data, size_t size, ParameterSets& sets, FrameNumTracker& tracker) {
  static rdx_present::DirectIngest direct;
  rdx_present::DirectJob job;
  direct.Ingest(rdx_present::kCodecH264, data, size, size % 18, size % 7 == 0, 0, job);
  AccessUnit unit;
  if (AnalyzeAccessUnit(data, size, sets, unit) == Analysis::kOk) {
    tracker.Accept(unit.idr, unit.slice.frame_num, unit.first_slice->ref_idc, unit.sps.log2_max_frame_num);
    const auto avcc = ToAvcc(unit);
    if (avcc.size() != unit.avcc_size) ++failures;
  }
  std::vector<Nal> nals;
  if (SplitAnnexB(data, size, nals))
    for (const Nal& nal : nals) {
      ParseSps(nal.data, nal.size);
      ParsePps(nal.data, nal.size);
    }
}

// Copies into an exactly sized heap buffer so AddressSanitizer sees any read past the end.
void ExerciseExact(const std::vector<uint8_t>& bytes, size_t length, ParameterSets& sets, FrameNumTracker& tracker) {
  std::vector<uint8_t> exact(bytes.begin(), bytes.begin() + long(length));
  Exercise(exact.empty() ? nullptr : exact.data(), exact.size(), sets, tracker);
}

size_t Mutations(const std::vector<std::vector<uint8_t>>& seeds, size_t per_seed) {
  size_t cases = 0;
  ParameterSets sets;
  FrameNumTracker tracker;
  for (const auto& seed : seeds) {
    for (size_t length = 0; length <= seed.size(); length += seed.size() > 4096 ? seed.size() / 1024 + 1 : 1) {
      ExerciseExact(seed, length, sets, tracker);
      ++cases;
    }
    for (size_t i = 0; i < per_seed; ++i) {
      std::vector<uint8_t> mutated = seed;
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
      ExerciseExact(mutated, mutated.size(), sets, tracker);
      ++cases;
    }
  }
  return cases;
}

size_t RandomInputs(size_t count) {
  ParameterSets sets;
  FrameNumTracker tracker;
  for (size_t i = 0; i < count; ++i) {
    std::vector<uint8_t> bytes(Next() % 512);
    for (auto& byte : bytes) byte = uint8_t(Next());
    // Plant start codes and parameter-set headers so the parsers get past the first checks.
    for (size_t k = 0; k + 4 < bytes.size(); k += 1 + Next() % 64) {
      bytes[k] = 0;
      bytes[k + 1] = 0;
      bytes[k + 2] = 1;
      bytes[k + 3] = uint8_t(std::vector<uint8_t>{0x67, 0x68, 0x65, 0x41, 0x06, 0x09}[Next() % 6]);
    }
    ExerciseExact(bytes, bytes.size(), sets, tracker);
  }
  return count;
}

// Stream order matters (parameter sets come with the first IDR), so files are read sorted by name.
std::vector<std::vector<uint8_t>> ReadFrames(const char* directory) {
  std::vector<std::vector<uint8_t>> frames;
  std::vector<std::string> names;
  DIR* dir = opendir(directory);
  if (!dir) return frames;
  while (dirent* entry = readdir(dir)) {
    const std::string name = entry->d_name;
    if (name.size() >= 5 && name.substr(name.size() - 5) == ".h264") names.push_back(name);
  }
  closedir(dir);
  std::sort(names.begin(), names.end());
  for (const std::string& name : names) {
    FILE* file = std::fopen((std::string(directory) + "/" + name).c_str(), "rb");
    if (!file) continue;
    std::vector<uint8_t> bytes;
    uint8_t buffer[65536];
    size_t read;
    while ((read = std::fread(buffer, 1, sizeof(buffer), file)) > 0) bytes.insert(bytes.end(), buffer, buffer + read);
    std::fclose(file);
    frames.push_back(std::move(bytes));
  }
  return frames;
}

}  // namespace

int main(int argc, char** argv) {
  KnownStreams();
  FrameNumRule();
  DecoderSessionReopens();
  DecodeRecoveryCountsCurrentFailures();
  DirectIngestResyncsOnStreamErrors();
  DirectIngestFollowsDecodeFailures();
  DirectIngestBoundsTheDecodeBacklog();
  DecodeBacklogIsTimeBased();
  DirectIngestRestartsPerAttempt();
  DirectPresentationHoldsTheLastFrame();
  GlassTimesFollowTheRefreshGrid();
  GlassSeedsOnlyBeforeTheLayerPresents();
  GlassIgnoresASlewingLink();
  GlassFollowsADisplayOffNominal();
  DecodeStallsAreReportedOnce();
  YcbcrConversionInvertsTheEncoder();
  ChromaSitingShiftsTheChromaSample();
  const std::vector<std::vector<uint8_t>> synthetic = {
    AnnexB({MakeSps({}), MakePps(0, 0), MakeSlice(true, 0, 4)}),
    AnnexB({MakeSps({100, 3, 3456, 2234, 8, true}), MakePps(7, 3), MakeSlice(true, 0, 8, 3, 7)}),
    AnnexB({MakeSlice(false, 1, 4)}, false),
  };
  size_t cases = Mutations(synthetic, 20000) + RandomInputs(40000);
  size_t real_frames = 0, real_ok = 0;
  if (argc > 1) {
    const auto frames = ReadFrames(argv[1]);
    real_frames = frames.size();
    ParameterSets sets;
    FrameNumTracker tracker;
    for (const auto& frame : frames) {
      AccessUnit unit;
      if (AnalyzeAccessUnit(frame.data(), frame.size(), sets, unit) == Analysis::kOk &&
          tracker.Accept(unit.idr, unit.slice.frame_num, unit.first_slice->ref_idc, unit.sps.log2_max_frame_num))
        ++real_ok;
    }
    CHECK(real_ok == frames.size());  // a captured stream is whole and gap-free
    cases += Mutations(frames, 400);
  }
  std::printf("h264-parse: %zu cases, %zu real frames (%zu parsed cleanly), %d failures\n", cases, real_frames, real_ok, failures);
  return failures == 0 && cases >= 100000 ? 0 : 1;
}
