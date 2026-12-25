// Decoder bookkeeping for the macOS native presenter (docs/native-presenter.md), kept free of Apple frameworks so
// the sanitizer test binary covers it. A failed or invalidated VideoToolbox session must never outlive the IDR that
// could replace it, and a stream the decoder cannot take must not keep forcing the host to send key frames.
// The Direct media rules (docs/direct.md §9.2, §9.3, §11.6) follow the tee's.
#pragma once

#include <algorithm>
#include <array>
#include <atomic>
#include <cmath>
#include <cstdint>
#include <cstdlib>
#include <deque>
#include <mutex>
#include <vector>

#include "av1-parse.h"
#include "h264-parse.h"
#include "hevc-parse.h"

namespace rdx_present {

// Owned by the decode queue: the parameter sets the open session was made for, and whether it has failed since. H.264
// has no VPS, so an H.264 session's is empty and a stream of the other codec always needs a new session.
class DecoderSession {
 public:
  // A key frame needs a new session when none is open, the open one has failed, or its parameter sets differ.
  bool NeedsOpen(const std::vector<uint8_t>& sps, const std::vector<uint8_t>& pps, const std::vector<uint8_t>& vps = {}) const {
    return !open_ || failed_ || sps != sps_ || pps != pps_ || vps != vps_;
  }
  void Opened(const std::vector<uint8_t>& sps, const std::vector<uint8_t>& pps, const std::vector<uint8_t>& vps = {}) {
    open_ = true;
    failed_ = false;
    sps_ = sps;
    pps_ = pps;
    vps_ = vps;
  }
  void Closed() {
    open_ = false;
    failed_ = false;
    sps_.clear();
    pps_.clear();
    vps_.clear();
  }
  void Failed() { failed_ = true; }

 private:
  bool open_ = false;
  bool failed_ = false;
  std::vector<uint8_t> sps_, pps_, vps_;
};

// Owned by the main thread: whether a decode failure still needs a resync, and whether to keep asking for key frames.
class DecodeRecovery {
 public:
  static constexpr int kMaxFailedResyncs = 4;

  // Generations start at 1, so 0 means no failure. A failure from an earlier generation was already answered by the
  // resync that started the current one; acting on it again would discard the good IDR that followed.
  bool Failure(uint64_t failed_generation, uint64_t current_generation) {
    if (failed_generation == 0 || failed_generation != current_generation) return false;
    ++consecutive_;
    return true;
  }
  void Decoded() { consecutive_ = 0; }
  // After this many failed resyncs with no decoded frame between them, stop requesting key frames; the host's own
  // key frames, and those Chromium's receiver asks for, are still tried.
  bool AllowsKeyRequests() const { return consecutive_ < kMaxFailedResyncs; }

 private:
  int consecutive_ = 0;
};

// ---- Direct media (docs/direct.md §9) ----

// A frame's codec, by its id on the wire (rdx_frame_sink.h, rdx_presenter.h). 0 is H.264, from a producer that names
// no codec. Wire id 4 is reserved and refused as a stream error.
constexpr uint32_t kCodecH264 = 1, kCodecHevc = 2, kCodecAv1 = 3;

// One access unit's decode job: the one copy of its slices, and its parameter sets when it is a key frame (an H.264 IDR
// or an HEVC IRAP picture; only HEVC has a VPS). An AV1 job's `avcc` is its sample (the temporal unit's OBUs without
// temporal delimiters and padding), and a key frame's `sps` its sequence header OBU.
struct DirectJob {
  uint64_t generation = 0;
  uint32_t codec = kCodecH264;
  bool idr = false;
  uint32_t width = 0, height = 0;
  std::vector<uint8_t> avcc, sps, pps, vps;
  rdx_h264::Sps sps_info;
  rdx_av1::SequenceHeader av1_info;
};

enum class DirectAction { kDecode, kSkip, kRequestKey };

struct DirectDecision {
  DirectAction action = DirectAction::kSkip;
  uint32_t reason = 0;  // a RECOVER reason (§5.12) with kRequestKey
};

// Owned by the thread that runs the endpoint's frame callback: per-source parameter sets, frame_num tracking and
// generations. A generation ends at every resync, so queued jobs of an older one are dropped by the decode queue.
// HEVC follows the same rules with its IRAP pictures for IDRs, without frame_num tracking: the endpoint delivers no
// frame after a lost one until a key frame (docs/direct.md §9.2), and a picture that refers to parameter sets other
// than its key frame's is still a stream error. A codec this presenter does not decode is a stream error.
class DirectIngest {
 public:
  // IDRs may queue while the backlog is exceeded (the one that ends it), but not without bound behind a hung decoder.
  static constexpr size_t kMaxQueuedKeyFrameJobs = 16;
  static constexpr uint32_t kRecoverDecodeBacklog = 4, kRecoverStreamError = 5;
  static constexpr size_t kMaxFrameBytes = 8 * 1024 * 1024;

  // `queued_jobs` counts jobs in the decoder's queue, stale ones included; `backlog` is the decode backlog rule's
  // verdict (DecodeBacklog::Exceeded, direct-media-backlog.h); `failed_generation` is the newest generation with a
  // decode error, 0 for none. The endpoint requests the key frame after a decode error itself, so the addon only
  // resyncs; for stream errors and a backlog the addon asks, once per resync. A resync starts a new generation, so
  // every job queued before it is dropped.
  DirectDecision Ingest(uint32_t codec, const uint8_t* data, size_t size, size_t queued_jobs, bool backlog,
                        uint64_t failed_generation, DirectJob& job) {
    if (failed_generation == generation_ && !waiting_) {
      Wait();
      requested_ = true;
    }
    if (codec == kCodecHevc) return IngestHevc(data, size, queued_jobs, backlog, job);
    if (codec == kCodecAv1) return IngestAv1(data, size, queued_jobs, backlog, job);
    if (codec != kCodecH264 && codec != 0) return Resync(kRecoverStreamError);
    rdx_h264::AccessUnit unit;
    if (rdx_h264::AnalyzeAccessUnit(data, size, sets_, unit) != rdx_h264::Analysis::kOk ||
        unit.avcc_size > kMaxFrameBytes + 4 * unit.nals.size())
      return Resync(kRecoverStreamError);
    if (unit.idr) return AcceptIdr(unit, queued_jobs, backlog, job);
    if (waiting_) return Resync(kRecoverStreamError);
    if (!tracker_.Accept(false, unit.slice.frame_num, unit.first_slice->ref_idc, unit.sps.log2_max_frame_num) ||
        sets_.sps_bytes[unit.sps_id] != active_sps_ || sets_.pps_bytes[unit.pps_id] != active_pps_)
      return Resync(kRecoverStreamError);
    if (backlog) return Resync(kRecoverDecodeBacklog);
    Fill(unit, false, job);
    return {DirectAction::kDecode, 0};
  }
  // A frame the addon refused before parsing (too large or over the rate limit) breaks the reference chain.
  DirectDecision Reject() { return Resync(kRecoverStreamError); }
  // A new attempt is a new source.
  void Restart() {
    sets_ = rdx_h264::ParameterSets{};
    hevc_sets_ = rdx_hevc::ParameterSets{};
    active_sps_.clear();
    active_pps_.clear();
    active_vps_.clear();
    active_av1_.clear();
    Wait();
    requested_ = false;
  }
  uint64_t generation() const { return generation_; }

 private:
  void Wait() {
    if (!waiting_) ++generation_;
    waiting_ = true;
    tracker_.Reset();
  }
  DirectDecision Resync(uint32_t reason) {
    Wait();
    if (requested_) return {DirectAction::kSkip, 0};
    requested_ = true;
    return {DirectAction::kRequestKey, reason};
  }
  DirectDecision AcceptIdr(const rdx_h264::AccessUnit& unit, size_t queued_jobs, bool backlog, DirectJob& job) {
    if (queued_jobs >= kMaxQueuedKeyFrameJobs) return Resync(kRecoverDecodeBacklog);
    // A backlog is dropped in favour of the IDR that ends it.
    if (waiting_ || backlog) ++generation_;
    waiting_ = false;
    requested_ = false;
    tracker_.Accept(true, unit.slice.frame_num, unit.first_slice->ref_idc, unit.sps.log2_max_frame_num);
    active_sps_ = sets_.sps_bytes[unit.sps_id];
    active_pps_ = sets_.pps_bytes[unit.pps_id];
    active_av1_.clear();
    Fill(unit, true, job);
    return {DirectAction::kDecode, 0};
  }
  DirectDecision IngestHevc(const uint8_t* data, size_t size, size_t queued_jobs, bool backlog, DirectJob& job) {
    rdx_hevc::AccessUnit unit;
    if (rdx_hevc::AnalyzeAccessUnit(data, size, hevc_sets_, unit) != rdx_hevc::Analysis::kOk ||
        unit.avcc_size > kMaxFrameBytes + 4 * unit.nals.size())
      return Resync(kRecoverStreamError);
    if (unit.irap) {
      if (queued_jobs >= kMaxQueuedKeyFrameJobs) return Resync(kRecoverDecodeBacklog);
      if (waiting_ || backlog) ++generation_;
      waiting_ = false;
      requested_ = false;
      active_vps_ = hevc_sets_.vps_bytes[unit.vps_id];
      active_sps_ = hevc_sets_.sps_bytes[unit.sps_id];
      active_pps_ = hevc_sets_.pps_bytes[unit.pps_id];
      active_av1_.clear();
      FillHevc(unit, true, job);
      return {DirectAction::kDecode, 0};
    }
    if (waiting_ || hevc_sets_.vps_bytes[unit.vps_id] != active_vps_ || hevc_sets_.sps_bytes[unit.sps_id] != active_sps_ ||
        hevc_sets_.pps_bytes[unit.pps_id] != active_pps_)
      return Resync(kRecoverStreamError);
    if (backlog) return Resync(kRecoverDecodeBacklog);
    FillHevc(unit, false, job);
    return {DirectAction::kDecode, 0};
  }
  // AV1 follows the HEVC rules with a shown key frame, its sequence header OBU first, for the IRAP picture: a unit
  // that carries a sequence header other than its key frame's is a stream error.
  DirectDecision IngestAv1(const uint8_t* data, size_t size, size_t queued_jobs, bool backlog, DirectJob& job) {
    if (size > kMaxFrameBytes) return Resync(kRecoverStreamError);
    rdx_av1::TemporalUnit unit;
    if (rdx_av1::AnalyzeTemporalUnit(data, size, active_av1_, unit) != rdx_av1::Analysis::kOk)
      return Resync(kRecoverStreamError);
    if (unit.key) {
      if (queued_jobs >= kMaxQueuedKeyFrameJobs) return Resync(kRecoverDecodeBacklog);
      if (waiting_ || backlog) ++generation_;
      waiting_ = false;
      requested_ = false;
      active_sps_.clear();
      active_pps_.clear();
      active_vps_.clear();
      active_av1_ = unit.sequence_header_obu;
      FillAv1(unit, true, job);
      return {DirectAction::kDecode, 0};
    }
    if (waiting_ || active_av1_.empty() ||
        (!unit.sequence_header_obu.empty() && unit.sequence_header_obu != active_av1_))
      return Resync(kRecoverStreamError);
    if (backlog) return Resync(kRecoverDecodeBacklog);
    FillAv1(unit, false, job);
    return {DirectAction::kDecode, 0};
  }
  void FillAv1(rdx_av1::TemporalUnit& unit, bool key, DirectJob& job) {
    job.generation = generation_;
    job.codec = kCodecAv1;
    job.idr = key;
    job.width = unit.sequence.width;
    job.height = unit.sequence.height;
    job.avcc = std::move(unit.sample);
    job.vps.clear();
    job.pps.clear();
    job.sps = key ? active_av1_ : std::vector<uint8_t>{};
    job.av1_info = unit.sequence;
  }
  void FillHevc(const rdx_hevc::AccessUnit& unit, bool irap, DirectJob& job) {
    job.generation = generation_;
    job.codec = kCodecHevc;
    job.idr = irap;
    job.width = unit.sps.width;
    job.height = unit.sps.height;
    job.avcc = rdx_hevc::ToAvcc(unit);
    job.vps = irap ? active_vps_ : std::vector<uint8_t>{};
    job.sps = irap ? active_sps_ : std::vector<uint8_t>{};
    job.pps = irap ? active_pps_ : std::vector<uint8_t>{};
  }
  void Fill(const rdx_h264::AccessUnit& unit, bool idr, DirectJob& job) {
    job.generation = generation_;
    job.idr = idr;
    job.width = unit.sps.width;
    job.height = unit.sps.height;
    job.sps_info = unit.sps;
    job.avcc = rdx_h264::ToAvcc(unit);
    job.sps = idr ? active_sps_ : std::vector<uint8_t>{};
    job.pps = idr ? active_pps_ : std::vector<uint8_t>{};
  }

  rdx_h264::ParameterSets sets_;
  rdx_hevc::ParameterSets hevc_sets_;
  rdx_h264::FrameNumTracker tracker_;
  // The key frame's parameter sets; active_vps_ only for HEVC. An AV1 key frame's sequence header OBU is active_av1_,
  // and the others are empty then.
  std::vector<uint8_t> active_sps_, active_pps_, active_vps_, active_av1_;
  uint64_t generation_ = 1;
  bool waiting_ = true;
  bool requested_ = false;
};

// Whether the Direct media layer shows (§9.3). Confined to one serial queue by its owner, so it holds no lock.
// Hidden until the attempt's first drawable; then shown while the layout is visible and the attempt runs. After a
// failure or stop that followed presenting it holds the last frame until the layout hides it or FALLBACK_HOLD_MAX
// passes. Waiting for a key frame and resizing do not hide it; destruction and window loss hide it for good.
//
// An owner with no other picture underneath (the native viewer, which has no WebRTC video to fall back to) asks to
// keep the last frame instead: a frame that was drawn then stays through the end of its attempt and through the
// start of the next, until that attempt draws over it. The layout, destruction and window loss still hide it.
class DirectVisibility {
 public:
  static constexpr int64_t kFallbackHoldMaxUs = 1000000;

  void KeepLastFrame() { keeps_last_ = true; }
  void NewAttempt() {
    kept_ = keeps_last_ && (drawn_ || kept_);
    drawn_ = presented_ = terminal_ = false;
    hold_end_us_ = 0;
  }
  void Layout(bool visible) {
    if (!visible) hold_end_us_ = 0;
    layout_visible_ = visible;
  }
  void FirstDrawable() { drawn_ = true; }
  void Presenting() { presented_ = true; }
  void Terminal(int64_t now_us) {
    if (terminal_) return;
    terminal_ = true;
    hold_end_us_ = !keeps_last_ && presented_ && drawn_ ? now_us + kFallbackHoldMaxUs : 0;
  }
  void Destroyed() { destroyed_ = true; }
  bool AllowsDrawing() const { return !terminal_ && !destroyed_; }
  bool Shown(int64_t now_us) const {
    if (destroyed_ || !layout_visible_) return false;
    if (keeps_last_) return drawn_ || kept_;
    if (!drawn_) return false;
    return !terminal_ || now_us < hold_end_us_;
  }
  // When a running hold expires, 0 when none runs.
  int64_t HoldEndsAt() const { return terminal_ ? hold_end_us_ : 0; }

 private:
  bool layout_visible_ = false, drawn_ = false, presented_ = false, terminal_ = false, destroyed_ = false;
  // keeps_last_: the owner's choice, for good. kept_: an earlier attempt's frame is still what the layer holds.
  bool keeps_last_ = false, kept_ = false;
  int64_t hold_end_us_ = 0;
};

// The display's refresh grid for glass times (§11.6), from the display link's stamps and the display's nominal
// refresh period. While a layer with display sync off presents on a fixed-refresh display, the display link's stamps
// leave the grid in most callbacks (their phase against the nominal period becomes nearly uniform; measured on the
// 60 Hz viewer Mac), some calm runs of up to 4 spacings fall at another phase, and the link slews back to the grid by
// a few microseconds per refresh. A grid is learned only from calm stamps, each one nominal period after the last and
// all on one nominal lattice, give or take GLASS_CLOCK_OFFSET: the first after GLASS_SEED_REFRESHES of them while the
// presenter's layer has not presented yet, any other after GLASS_CALM_REFRESHES. Its phase is the median of the last
// 16 calm stamps, and it is held, extrapolated with the nominal period, until the link is calm again. Refresh runs on
// the display-link thread, Glass on Metal's presentation thread, LayerPresents on the render queue, Clear and
// SetVariable on main; a lock nobody holds across a call guards the state.
class GlassClock {
 public:
  static constexpr int64_t kMaxExtrapolationUs = 1000000;  // no display-link callback for this long: unknown
  static constexpr int64_t kOnGridToleranceUs = 20;        // GLASS_ON_GRID_TOLERANCE
  static constexpr int kCalmRefreshes = 8;                 // GLASS_CALM_REFRESHES: relearning a known grid
  static constexpr int kSeedRefreshes = 3;                 // GLASS_SEED_REFRESHES: learning the first one
  static constexpr double kCalmToleranceUs = 5;
  static constexpr double kClockOffset = 50e-6;            // GLASS_CLOCK_OFFSET: display refresh against host clock
  static constexpr size_t kGridStamps = 16;

  // A display-link stamp (the refresh it prepares) and the display's nominal refresh period.
  void Refresh(int64_t at_us, double nominal_period_us) {
    std::lock_guard<std::mutex> guard(mutex_);
    if (!(nominal_period_us > 0)) return;
    if (std::fabs(nominal_period_us - period_us_) > kCalmToleranceUs) Forget();
    period_us_ = nominal_period_us;
    // Calm: one nominal period after the stamp before, and no more drift from the oldest kept stamp of the run than a
    // display off its nominal period accumulates (a slewing link moves within the tolerance at each step).
    const bool calm = !stamps_.empty() && PeriodsApart(at_us, stamps_.back(), 1) &&
                      PeriodsApart(at_us, stamps_.front(), stamps_.size());
    last_callback_us_ = at_us;
    if (!calm) {
      calm_run_ = 0;
      stamps_.clear();
    } else {
      ++calm_run_;
    }
    stamps_.push_back(at_us);
    if (stamps_.size() > kGridStamps) stamps_.erase(stamps_.begin());
    // Until the layer presents it has not disturbed the link, and the presenter's first drawable can follow its
    // creation closely, so a short run learns the first grid. From then on a short calm run can be a disturbed one at any phase: only a
    // long one learns or replaces a grid, and until then glass is unknown rather than wrong.
    if (calm_run_ >= (anchor_us_ > 0 || layer_presents_ ? kCalmRefreshes : kSeedRefreshes)) anchor_us_ = MedianOnGrid();
  }
  // The presenter's layer presents (display sync off) from now on. Clear and a new period keep this: it presents on the
  // new display and in the new mode too.
  void LayerPresents() {
    std::lock_guard<std::mutex> guard(mutex_);
    layer_presents_ = true;
  }
  void SetVariable(bool variable) {
    std::lock_guard<std::mutex> guard(mutex_);
    variable_ = variable;
  }
  // Another display: its grid is learned anew.
  void Clear() {
    std::lock_guard<std::mutex> guard(mutex_);
    Forget();
  }
  // The first refresh at or after presented_us, a time within GLASS_ON_GRID_TOLERANCE after a refresh being that
  // refresh (itself); presented_us on variable refresh; 0 when unknown.
  int64_t Glass(int64_t presented_us) const {
    std::lock_guard<std::mutex> guard(mutex_);
    if (presented_us <= 0) return 0;
    if (variable_) return presented_us;
    if (!(anchor_us_ > 0) || !(period_us_ > 0) || std::llabs(presented_us - last_callback_us_) >= kMaxExtrapolationUs) return 0;
    const double periods = std::ceil((static_cast<double>(presented_us - kOnGridToleranceUs) - anchor_us_) / period_us_);
    return std::max(presented_us, static_cast<int64_t>(std::llround(anchor_us_ + periods * period_us_)));
  }

 private:
  void Forget() {
    anchor_us_ = 0;
    calm_run_ = 0;
    stamps_.clear();
  }
  // Whether at_us is `periods` nominal periods after from_us, within the calm tolerance and the drift a display off
  // its nominal period by up to GLASS_CLOCK_OFFSET accumulates.
  bool PeriodsApart(int64_t at_us, int64_t from_us, size_t periods) const {
    const double expected = static_cast<double>(periods) * period_us_;
    return std::fabs(static_cast<double>(at_us - from_us) - expected) <= kCalmToleranceUs + expected * kClockOffset;
  }
  // The circular median of the stamps' phases, relative to the newest stamp so that a wrap cannot split them.
  double MedianOnGrid() const {
    const int64_t newest = stamps_.back();
    std::vector<double> offsets;
    for (const int64_t stamp : stamps_) {
      const double offset = std::remainder(static_cast<double>(stamp - newest), period_us_);
      offsets.push_back(offset);
    }
    std::nth_element(offsets.begin(), offsets.begin() + offsets.size() / 2, offsets.end());
    return static_cast<double>(newest) + offsets[offsets.size() / 2];
  }

  mutable std::mutex mutex_;
  std::vector<int64_t> stamps_;  // the current calm run's newest stamps
  int64_t last_callback_us_ = 0;
  double anchor_us_ = 0, period_us_ = 0;
  int calm_run_ = 0;
  bool variable_ = false, layer_presents_ = false;
};

// ---- NV12 presentation: Y'CbCr to RGB in the fragment shader ----

enum class YcbcrMatrix { kBt601, kBt709, kBt2020, kSmpte240 };

// rgb = rows · (ycbcr − offset), with ycbcr the normalized 8-bit texture values and rgb in 0-1 (the drawable clamps).
struct YcbcrConversion {
  float rows[3][3];
  float offset[3];
};

inline YcbcrConversion ConversionFor(YcbcrMatrix matrix, bool full_range) {
  double kr = 0.299, kb = 0.114;
  if (matrix == YcbcrMatrix::kBt709) kr = 0.2126, kb = 0.0722;
  if (matrix == YcbcrMatrix::kBt2020) kr = 0.2627, kb = 0.0593;
  if (matrix == YcbcrMatrix::kSmpte240) kr = 0.212, kb = 0.087;
  const double kg = 1 - kr - kb;
  // Video range: luma 16-235, chroma 16-240 about 128; full range: luma 0-255, chroma about 128.
  const double y = full_range ? 1.0 : 255.0 / 219.0, c = full_range ? 1.0 : 255.0 / 224.0;
  YcbcrConversion out{};
  const double rows[3][3] = {{y, 0, c * 2 * (1 - kr)},
                             {y, -c * 2 * kb * (1 - kb) / kg, -c * 2 * kr * (1 - kr) / kg},
                             {y, c * 2 * (1 - kb), 0}};
  for (int i = 0; i < 3; ++i)
    for (int j = 0; j < 3; ++j) out.rows[i][j] = static_cast<float>(rows[i][j]);
  out.offset[0] = static_cast<float>(full_range ? 0.0 : 16.0 / 255.0);
  out.offset[1] = out.offset[2] = static_cast<float>(128.0 / 255.0);
  return out;
}

// A luma sample as a 0-255 code value of full range, so the latency probe's midpoint (128) means what it did when
// the probe read BGRA: a neutral grey decodes to the same value either way.
inline double LumaCodeValue(double y, bool full_range) {
  return full_range ? y : std::clamp((y - 16.0) * 255.0 / 219.0, 0.0, 255.0);
}

// Where 4:2:0 chroma samples sit against the luma grid (H.264 chroma_sample_loc_type 0-5, CoreVideo's
// kCVImageBufferChromaLocation*); H.264's default is left.
enum class ChromaSiting { kLeft, kCenter, kTopLeft, kTop, kBottomLeft, kBottom };

// The shift, in normalized texture coordinates, that makes bilinear sampling of the half-size chroma plane at a
// luma pixel's coordinates read the chroma for that pixel's position. The plain mapping assumes centred chroma.
inline std::array<float, 2> ChromaShift(ChromaSiting siting, uint32_t luma_width, uint32_t luma_height) {
  const bool left = siting == ChromaSiting::kLeft || siting == ChromaSiting::kTopLeft || siting == ChromaSiting::kBottomLeft;
  const bool top = siting == ChromaSiting::kTopLeft || siting == ChromaSiting::kTop;
  const bool bottom = siting == ChromaSiting::kBottomLeft || siting == ChromaSiting::kBottom;
  const float x = left && luma_width ? 0.5f / static_cast<float>(luma_width) : 0.0f;
  const float y = top && luma_height ? 0.5f / static_cast<float>(luma_height)
                  : bottom && luma_height ? -0.5f / static_cast<float>(luma_height) : 0.0f;
  return {x, y};
}

// DECODE_STALL (§9.2): a job handed to the decoder without a completion for 500 ms, reported once per attempt.
// Handed runs on the decode queue, Completed may run on VideoToolbox's async output thread, and Stalled on a timer
// that the decode queue cannot block. Entries are tagged by monotonic frame token so a synchronous or out-of-order
// completion for a later frame never pops an earlier hung frame's timestamp and masks decode_stalled.
class DecodeStallWatch {
 public:
  static constexpr int64_t kDecodeStallUs = 500000;

  void Handed(uint64_t token, int64_t now_us) {
    std::lock_guard<std::mutex> guard(mutex_);
    in_flight_.push_back(Entry{token, now_us});
  }
  void Completed(uint64_t token) {
    std::lock_guard<std::mutex> guard(mutex_);
    for (auto it = in_flight_.begin(); it != in_flight_.end(); ++it) {
      if (it->token == token) {
        in_flight_.erase(it);
        return;
      }
    }
  }
  bool Stalled(int64_t now_us) {
    int64_t oldest = 0;
    {
      std::lock_guard<std::mutex> guard(mutex_);
      for (const Entry& entry : in_flight_) {
        if (entry.handed_us > 0 && (oldest == 0 || entry.handed_us < oldest)) oldest = entry.handed_us;
      }
    }
    return oldest > 0 && now_us - oldest >= kDecodeStallUs && !reported_.exchange(true);
  }
  // A new attempt: a job still hung in the decoder is reported again, against that attempt.
  void Reset() { reported_.store(false); }

 private:
  struct Entry {
    uint64_t token = 0;
    int64_t handed_us = 0;
  };
  std::mutex mutex_;
  std::deque<Entry> in_flight_;
  std::atomic<bool> reported_{false};
};

}  // namespace rdx_present
