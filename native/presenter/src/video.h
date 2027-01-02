// The presenter library's portable video pieces (docs/native-presenter.md), shared by the Direct media presenter
// (direct-presenter.mm) and, until it was retired, the Electron addon's encoded-frame tee: the journal, the layout, the probe's luma sample,
// the layer stack on a CAMetalLayer and one VideoToolbox session. No AppKit or UIKit: a platform part puts the layer
// stack's container into a view (appkit-display.h on macOS).
#pragma once

#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#import <QuartzCore/QuartzCore.h>
#import <VideoToolbox/VideoToolbox.h>

#include <algorithm>
#include <array>
#include <cmath>
#include <cstdint>
#include <deque>
#include <functional>
#include <mutex>
#include <vector>

#include "decoder-state.h"
#include "h264-parse.h"

namespace rdx_present {

// kCMVideoCodecType_AV1 ('av01'), spelled out so that the build does not depend on an SDK that names it.
constexpr uint32_t kVideoCodecTypeAv1 = 0x61763031;

constexpr size_t kMaxFrameBytes = 8 * 1024 * 1024;
constexpr uint32_t kMaxSubmitsPerSecond = 240;
constexpr size_t kJournalSize = 512;
constexpr double kJournalSettleMs = 1000;

inline double UsToMs(int64_t us) { return static_cast<double>(us) / 1000.0; }

// The scaling filter, numbered as rdx_presenter.h's RDX_PRESENTER_FILTER_* (docs/superpowers/specs/
// 2026-10-07-quality-controls-design.md, section 7).
enum class Filter : uint32_t { kAuto = 0, kBilinear = 1, kSharp = 2 };

// How one frame is drawn into one drawable:
// - kNearest: 1:1 exact copy
// - kNearestRcas: 1:1 luma with clamped luma RCAS sharpening (Filter::kSharp at 1:1)
// - kBilinear: bilinear (mipmapped trilinear when minScale < 0.5)
// - kLanczos2: clamped 4x4 Lanczos2 (mipmapped when minScale < 0.5)
// - kLanczos2Rcas: clamped 4x4 Lanczos2 (mipmapped when minScale < 0.5) + clamped luma RCAS
// - kSharp: EASU edge-adaptive upscale + clamped luma RCAS (for >= 1.15x enlargements)
enum class Scaler : uint8_t {
  kNearest,
  kNearestRcas,
  kBilinear,
  kLanczos2,
  kLanczos2Rcas,
  kSharp,
};

// RCAS_SHARPNESS of crates/rdx-direct-media/src/consts.rs, in stops; test-presenter.mjs keeps the two equal.
constexpr float kRcasSharpness = 0.2f;

// Direct RCAS attenuation used by Filter::kSharp at 1:1, downscale, and mild upscale (< 1.15x), matching WebGL2 picture.js.
constexpr float kSharpRcasAttenuation = 0.5f;

// `auto` switches from clamped Lanczos2 to EASU + RCAS from this drawable-to-frame ratio on the long edge, as a percentage.
constexpr uint64_t kAutoSharpPercent = 115;

// The scaler for a frame of `frame` pixels drawn into a drawable of `target` pixels:
// - Filter::kBilinear: 1:1 exact copy, else bilinear (mipmapped on strong downscale).
// - Filter::kAuto: 1:1 exact copy, clamped 4x4 Lanczos2 on all downscales and mild upscales (< 1.15x),
//   and EASU + RCAS on larger upscales (>= 1.15x when both axes enlarge).
// - Filter::kSharp: clamped luma RCAS at every scale: 1:1 + RCAS, clamped 4x4 Lanczos2 + RCAS on all
//   downscales and mild upscales (< 1.15x), and EASU + RCAS on larger upscales (>= 1.15x).
constexpr Scaler ChooseScaler(Filter filter, uint32_t frame_width, uint32_t frame_height, uint32_t target_width,
                              uint32_t target_height) {
  if (frame_width == target_width && frame_height == target_height) {
    return filter == Filter::kSharp ? Scaler::kNearestRcas : Scaler::kNearest;
  }
  if (filter == Filter::kBilinear) return Scaler::kBilinear;
  const bool enlarged = target_width >= frame_width && target_height >= frame_height;
  const uint64_t frame_long = frame_width > frame_height ? frame_width : frame_height;
  const uint64_t target_long = target_width > target_height ? target_width : target_height;
  if (enlarged && target_long * 100 >= frame_long * kAutoSharpPercent) return Scaler::kSharp;
  return filter == Filter::kSharp ? Scaler::kLanczos2Rcas : Scaler::kLanczos2;
}

// Mipmap level for downscaling a plane of `source` pixels to `target` pixels, matching WebGL2 picture.js:
// 0 while minScale >= 0.5 (1:1, upscales, and up to 2x downscale), else floor(log2(1 / minScale)) clamped to [1, maxLevel].
inline uint32_t ChooseMipLevel(uint32_t source_width, uint32_t source_height, uint32_t target_width,
                               uint32_t target_height) {
  if (source_width == 0 || source_height == 0 || target_width == 0 || target_height == 0) return 0;
  if (source_width == target_width && source_height == target_height) return 0;
  const double min_scale = std::min(static_cast<double>(target_width) / static_cast<double>(source_width),
                                    static_cast<double>(target_height) / static_cast<double>(source_height));
  if (!(min_scale < 0.5)) return 0;
  const uint32_t max_dim = std::max(source_width, source_height);
  const uint32_t max_level = static_cast<uint32_t>(std::floor(std::log2(static_cast<double>(max_dim))));
  if (max_level < 1) return 0;
  const uint32_t wanted = static_cast<uint32_t>(std::floor(std::log2(1.0 / min_scale)));
  return std::clamp(wanted, 1u, max_level);
}

// Chroma subsampling (HEVC chroma_format_idc convention: 1 = 4:2:0, 3 = 4:4:4) and bit depth for VT session creation.
struct PixelFormatSpec {
  uint32_t chroma = 1;
  uint32_t bit_depth = 8;
};

constexpr PixelFormatSpec Av1PixelFormat(const rdx_av1::SequenceHeader& info) {
  const uint32_t bit_depth = info.high_bitdepth ? (info.twelve_bit ? 12u : 10u) : 8u;
  const uint32_t chroma = (!info.monochrome && !info.subsampling_x && !info.subsampling_y) ? 3u : 1u;
  return {chroma, bit_depth};
}

// A size in device pixels.
struct PixelSize {
  double width = 0, height = 0;
};

// The most pixels a drawable gets for a picture zoomed past its container: a 4K frame's.
constexpr double kMaxZoomedDrawablePixels = 3840.0 * 2160.0;
// A zoomed picture's drawable grows in steps of this many to a doubling, so that a pinch makes a new one only between
// steps.
constexpr double kDrawableStepsPerDoubling = 4;

// The drawable for a picture laid out at `target` pixels, in a container of `container` pixels, of a stream whose newest
// decoded frame has `source` pixels (zero while there is none), with `current` the drawable's size now. A picture that
// fits the container (every layout but a shell's zoom) gets its own pixels. One zoomed past it gets no more pixels than
// the decoded frame has or kMaxZoomedDrawablePixels allows, but never fewer than the picture's own shape takes to fill the
// container; the layer enlarges that to the layout, so only the part inside the container is seen. Its width goes up in
// kDrawableStepsPerDoubling steps from that container size, and a size within a pixel of `current` keeps `current`.
inline PixelSize DrawableSize(PixelSize target, PixelSize container, PixelSize source, PixelSize current) {
  const PixelSize own{std::round(target.width), std::round(target.height)};
  if (!(target.width >= 1 && target.height >= 1 && container.width >= 1 && container.height >= 1)) return own;
  const double aspect = target.width / target.height;
  const double filled = std::min(container.width, container.height * aspect);
  if (target.width <= filled) return own;
  const double decoded = source.width >= 1 && source.height >= 1 ? std::min(source.width, source.height * aspect) : 0;
  const double limit = std::max(filled, std::min(decoded, std::sqrt(kMaxZoomedDrawablePixels * aspect)));
  // Less a hair, so that a target on a step is that step.
  const double step = std::ceil(std::log2(target.width / filled) * kDrawableStepsPerDoubling - 1e-9);
  const double width = std::round(std::min(limit, filled * std::exp2(step / kDrawableStepsPerDoubling)));
  const PixelSize stepped{width, std::max(1.0, std::round(width / aspect))};
  if (std::fabs(stepped.width - current.width) <= 1 && std::fabs(stepped.height - current.height) <= 1) return current;
  return stepped;
}

// Normalized texture coordinates [0, 1] of the visible sub-rect of a decoded frame.
struct UvRect {
  float u0 = 0.0f, v0 = 0.0f, u_scale = 1.0f, v_scale = 1.0f;
  bool operator==(const UvRect& other) const {
    return std::fabs(u0 - other.u0) < 1e-6f && std::fabs(v0 - other.v0) < 1e-6f &&
           std::fabs(u_scale - other.u_scale) < 1e-6f && std::fabs(v_scale - other.v_scale) < 1e-6f;
  }
  bool operator!=(const UvRect& other) const { return !(*this == other); }
};

struct LayerCrop {
  CGRect layer_frame = CGRectZero;
  PixelSize drawable{};
  UvRect uv{};
  bool cropped = false;
};

// For a zoomed layer that overflows `container_bounds`, intersects it with the container and crops the drawable
// and UV sub-rect whenever doing so reduces the pixel count below `uncropped`. Avoids allocating and shading
// clipped-away off-screen pixels on zoomed iOS surfaces while leaving small-source layouts uncropped.
inline LayerCrop CropZoomedLayer(CGRect frame, CGRect container_bounds, double scale, PixelSize uncropped) {
  LayerCrop out{frame, uncropped, UvRect{}, false};
  if (!(frame.size.width > 0 && frame.size.height > 0 && container_bounds.size.width > 0 &&
        container_bounds.size.height > 0 && scale > 0))
    return out;
  const CGRect visible = CGRectIntersection(frame, container_bounds);
  if (CGRectIsNull(visible) || CGRectIsEmpty(visible)) return out;
  const bool strictly_smaller =
      visible.size.width + 1e-3 < frame.size.width || visible.size.height + 1e-3 < frame.size.height;
  if (!strictly_smaller) return out;
  const PixelSize cropped_px{std::max(1.0, std::round(visible.size.width * scale)),
                             std::max(1.0, std::round(visible.size.height * scale))};
  if (!(cropped_px.width * cropped_px.height < uncropped.width * uncropped.height)) return out;
  const double u0 = std::clamp((visible.origin.x - frame.origin.x) / frame.size.width, 0.0, 1.0);
  const double v0 = std::clamp((visible.origin.y - frame.origin.y) / frame.size.height, 0.0, 1.0);
  const double u_scale = std::clamp(visible.size.width / frame.size.width, 0.0, 1.0 - u0);
  const double v_scale = std::clamp(visible.size.height / frame.size.height, 0.0, 1.0 - v0);
  if (!(u_scale > 0 && v_scale > 0)) return out;
  out.layer_frame = visible;
  out.drawable = cropped_px;
  out.uv = {static_cast<float>(u0), static_cast<float>(v0), static_cast<float>(u_scale), static_cast<float>(v_scale)};
  out.cropped = true;
  return out;
}

enum class EntryState : uint8_t { kSubmitted, kDecoded, kPresented, kNotPresented, kSkipped, kFailed };

// A bounded ring of per-frame timings shared by the ingest, decode, render and presentation threads.
template <typename Record>
class Journal {
 public:
  void Add(const Record& entry) {
    std::lock_guard<std::mutex> guard(mutex_);
    entries_[entry.seq % kJournalSize] = entry;
  }
  template <typename Change>
  void Update(uint64_t seq, Change&& update) {
    std::lock_guard<std::mutex> guard(mutex_);
    Record& entry = entries_[seq % kJournalSize];
    if (entry.seq == seq) update(entry);
  }
  std::vector<Record> Take(double now) {
    std::lock_guard<std::mutex> guard(mutex_);
    std::vector<Record> taken;
    for (Record& entry : entries_) {
      if (entry.seq == 0) continue;
      const bool settled = entry.state == EntryState::kPresented || entry.state == EntryState::kNotPresented ||
                           entry.state == EntryState::kSkipped || entry.state == EntryState::kFailed;
      if (!settled && now - entry.submitted < kJournalSettleMs) continue;
      taken.push_back(entry);
      entry = Record{};
    }
    std::sort(taken.begin(), taken.end(), [](const Record& a, const Record& b) { return a.seq < b.seq; });
    return taken;
  }

 private:
  std::mutex mutex_;
  std::array<Record, kJournalSize> entries_{};
};

// Adaptive bounded depth-2 FIFO of decoded frames for vsync-paced (CADisplayLink) presentation, matching Web
// crates/rdx-guest-link/page/video.js. Buffering up to two frames absorbs moderate arrival jitter without skipping or
// repeating frames (preserving Rung 3 smoothness on calm/passive streams), while preventing sticky depth-2 pinning:
// - once arrival jitter settles below kPresentJitterCalmUs (6 ms) for kPresentCalmDrainTicks (20) ticks, or after
//   holding depth 2 for kPresentMaxHoldTicks (60) consecutive ticks under moderate jitter, trims back to depth 1;
// - when jitter exceeds kPresentJitterHighUs (20 ms, severe WAN/cellular swings where a 1-frame cushion adds dead
//   latency without smoothing cadence), or the queued cushion exceeds kPresentMaxAgeUs (35 ms), or interactive mode
//   is active, drains immediately to latest-frame-wins (depth 1).
// Not thread-safe: the owner guards it with its own lock.
constexpr size_t kMaxPresentDepth = 2;
constexpr double kPresentJitterCalmUs = 6000.0;
constexpr double kPresentJitterHighUs = 20000.0;
constexpr int64_t kPresentMaxAgeUs = 35000;
constexpr uint32_t kPresentCalmDrainTicks = 20;
constexpr uint32_t kPresentMaxHoldTicks = 60;
constexpr int64_t kPresentInteractiveWindowUs = 500000;

template <typename Entry>
class PresentQueue {
 public:
  // Records an arrival at `now_us`, pushes `entry` onto the FIFO, and moves any overflowed oldest entry into
  // `dropped` so the caller can release it outside the lock.
  void Put(Entry&& entry, int64_t now_us, std::vector<Entry>& dropped) {
    RecordArrival(now_us);
    queue_.push_back(Slot{std::move(entry), now_us});
    while (queue_.size() > kMaxPresentDepth) {
      dropped.push_back(std::move(queue_.front().entry));
      queue_.pop_front();
    }
  }

  // Non-paced (immediate / hidden) mode: replaces every waiting entry with `entry`, moving replaced entries into
  // `dropped`.
  void ReplaceAll(Entry&& entry, std::vector<Entry>& dropped) {
    while (!queue_.empty()) {
      dropped.push_back(std::move(queue_.front().entry));
      queue_.pop_front();
    }
    calm_ticks_ = 0;
    held_ticks_ = 0;
    queue_.push_back(Slot{std::move(entry), last_arrival_us_});
  }

  // Drains one frame (oldest first) on a display refresh tick. Trims the depth-2 cushion into `trimmed` when:
  // - arrival jitter stays calm (< 6 ms) for kPresentCalmDrainTicks ticks,
  // - depth 2 has been held for kPresentMaxHoldTicks ticks (prevents sticky pinning under moderate 6-20 ms jitter),
  // - severe jitter (> 20 ms) makes a 1-frame cushion counter-productive, or
  // - the queued cushion spread exceeds kPresentMaxAgeUs (35 ms).
  bool PopPaced(Entry& out, std::vector<Entry>& trimmed) {
    return PopPacedAt(out, false, 0, trimmed, false);
  }

  // Time- and interaction-aware variant: in addition to the bounds above, drains straight to latest-frame-wins
  // when `interactive` is true or the oldest queued frame's age (`now_us - arrival_us`) exceeds kPresentMaxAgeUs.
  bool PopPaced(Entry& out, int64_t now_us, std::vector<Entry>& trimmed, bool interactive = false) {
    return PopPacedAt(out, true, now_us, trimmed, interactive);
  }

  // Drains the newest waiting frame and moves any older waiting frames into `dropped`.
  bool PopLatest(Entry& out, std::vector<Entry>& dropped) {
    if (queue_.empty()) return false;
    while (queue_.size() > 1) {
      dropped.push_back(std::move(queue_.front().entry));
      queue_.pop_front();
    }
    calm_ticks_ = 0;
    held_ticks_ = 0;
    out = std::move(queue_.front().entry);
    queue_.pop_front();
    return true;
  }

  // Empties the queue into `dropped` and resets arrival/calm tracking (new attempt or teardown).
  void Clear(std::vector<Entry>& dropped) {
    while (!queue_.empty()) {
      dropped.push_back(std::move(queue_.front().entry));
      queue_.pop_front();
    }
    has_last_arrival_ = false;
    has_last_interval_ = false;
    last_arrival_us_ = 0;
    last_interval_us_ = 0;
    jitter_us_ = 0;
    calm_ticks_ = 0;
    held_ticks_ = 0;
  }

  bool empty() const { return queue_.empty(); }
  size_t size() const { return queue_.size(); }
  double jitter_us() const { return jitter_us_; }

 private:
  struct Slot {
    Entry entry;
    int64_t arrival_us = 0;
  };

  bool PopPacedAt(Entry& out, bool has_now, int64_t now_us, std::vector<Entry>& trimmed, bool interactive) {
    if (queue_.empty()) {
      calm_ticks_ = 0;
      held_ticks_ = 0;
      return false;
    }
    if (interactive) {
      return PopLatest(out, trimmed);
    }
    if (queue_.size() >= kMaxPresentDepth) {
      const int64_t spread_us = queue_.back().arrival_us - queue_.front().arrival_us;
      const int64_t age_us = has_now ? (now_us - queue_.front().arrival_us) : 0;
      const bool stale_or_high_jitter =
          jitter_us_ > kPresentJitterHighUs || spread_us > kPresentMaxAgeUs || (has_now && age_us > kPresentMaxAgeUs);
      if (stale_or_high_jitter) {
        return PopLatest(out, trimmed);
      }
      if (jitter_us_ < kPresentJitterCalmUs) {
        ++calm_ticks_;
      } else {
        calm_ticks_ = 0;
      }
      ++held_ticks_;
      if (calm_ticks_ >= kPresentCalmDrainTicks || held_ticks_ >= kPresentMaxHoldTicks) {
        return PopLatest(out, trimmed);
      }
    } else {
      calm_ticks_ = 0;
      held_ticks_ = 0;
    }
    out = std::move(queue_.front().entry);
    queue_.pop_front();
    return true;
  }

  void RecordArrival(int64_t now_us) {
    if (has_last_arrival_) {
      const double dt = static_cast<double>(std::max<int64_t>(0, now_us - last_arrival_us_));
      if (has_last_interval_) {
        jitter_us_ = jitter_us_ * 0.75 + std::fabs(dt - last_interval_us_) * 0.25;
      }
      last_interval_us_ = dt;
      has_last_interval_ = true;
    }
    last_arrival_us_ = now_us;
    has_last_arrival_ = true;
  }

  std::deque<Slot> queue_;
  bool has_last_arrival_ = false;
  bool has_last_interval_ = false;
  int64_t last_arrival_us_ = 0;
  double last_interval_us_ = 0;
  double jitter_us_ = 0;
  uint32_t calm_ticks_ = 0;
  uint32_t held_ticks_ = 0;
};

struct ProbeRect {
  bool set = false;
  double x0 = 0, y0 = 0, x1 = 0, y1 = 0;
};

struct Layout {
  double x = 0, y = 0, width = 0, height = 0, zoom = 1;
  std::vector<CGRect> holes;
  bool visible = false;
};

// Mean luma of the probe rect, from the frame's Y plane as a full-range 0-255 value, or NaN.
double LumaOf(CVPixelBufferRef buffer, const ProbeRect& probe);

// The planes of an NV12 frame, valid while ReadNv12 holds it locked.
struct Nv12Planes {
  size_t width = 0, height = 0;  // in luma pixels
  const uint8_t* y = nullptr;
  size_t y_stride = 0;
  const uint8_t* uv = nullptr;  // (height + 1) / 2 rows of (width + 1) / 2 Cb, Cr pairs
  size_t uv_stride = 0;
  YcbcrMatrix matrix = YcbcrMatrix::kBt601;
  bool full_range = false;
};
// Calls `read` with the frame's planes while it holds the frame locked for reading, as LumaOf reads it. False, without
// calling it, for a frame that is not NV12 or whose planes cannot be read.
bool ReadNv12(CVPixelBufferRef buffer, const std::function<void(const Nv12Planes&)>& read);

}  // namespace rdx_present

// ---- The container layer, its Metal layer and mask, and drawing one frame ----

// The layer stack's Metal layer. `drawn`, when set, runs on the thread that called draw:drawable: each time it presents a
// drawable, before it returns: a platform part follows the stream's frame rate with it (frame-rate-hint.h). It must
// return at once.
@interface RDXMetalLayer : CAMetalLayer
@property(atomic, copy) void (^drawn)(void);
// The viewer's frame-rate cap in frames a second, 0 for none (rdx_presenter_set_frame_rate_cap): the most a platform part
// asks a variable-refresh display for (frame-rate-hint.h). Any thread; read at each ask.
@property(atomic) uint32_t frameRateCap;
// When YES (battery, Low Power Mode, or metered low-fps), the display link may step ProMotion down to a harmonic
// multiple of the stream's measured frame rate instead of holding the panel's maximum refresh. Any thread.
@property(atomic) BOOL harmonicStepDown;
// When YES (UIKit display with an active CADisplayLink), decoded frames enter a bounded depth-2 FIFO drained one
// frame per display refresh tick instead of immediately overwriting on decode. Any thread.
@property(atomic) BOOL displayLinkPaced;
// Whether the paced FIFO currently holds at least one waiting frame, so the display link never pauses while a
// queued frame waits to draw. Any thread.
@property(atomic) BOOL hasPendingFrames;
// Called when a frame enters the paced FIFO so a paused display link wakes to present it. Must return at once.
@property(atomic, copy) void (^frameQueued)(void);
@end

@interface RDXLayerStack : NSObject
// What a host view shows: the Metal layer (masked only when holes are present). It is sized by whoever shows it.
@property(nonatomic, readonly) CALayer* container;
@property(nonatomic, readonly) RDXMetalLayer* layer;
// `scale`: pixels per point of where the container will show.
- (instancetype)initWithScale:(CGFloat)scale error:(NSString**)error;
// Main thread. `scale` 0 keeps the layer's. `decoded` is the newest decoded frame's size in pixels, zero while there is
// none. Returns the drawable size in device pixels for the layout (DrawableSize / CropZoomedLayer).
- (CGSize)applyLayout:(const rdx_present::Layout&)layout scale:(CGFloat)scale decoded:(CGSize)decoded;
// The same with a drawable of the layout's own pixels however large it is, as the retired Electron addon's tee drew.
- (CGSize)applyLayout:(const rdx_present::Layout&)layout scale:(CGFloat)scale;
// The normalized UV sub-rect currently sampled by the shader. Any thread.
- (rdx_present::UvRect)uvRect;
// Any thread; an explicit transaction.
- (void)setLayerHidden:(BOOL)hidden;
// The scaling filter for the draws from now on. Any thread. Starts as bilinear (nearest at 1:1), which is all the retired Electron
// addon's tee drew; the Direct media presenter sets `auto`.
- (void)setFilter:(rdx_present::Filter)filter;
// Render queue (or the single thread that owns the stack): encodes the NV12 `frame` into `target`, a BGRA8 render
// target, on a new command buffer of the stack's queue, scaled as the filter and the two sizes say. Returns the buffer
// uncommitted, or nil when the frame cannot be drawn; its completion releases the frame's textures.
- (id<MTLCommandBuffer>)encode:(CVPixelBufferRef)frame into:(id<MTLTexture>)target;
// Render queue: draws the NV12 `frame` into `drawable` as encode:into: does, presents it and commits. `presented` runs
// with the drawable's presentedTime (0 when it never reached the screen), in the iOS simulator with the GPU's end of the
// presenting command buffer instead; `completed` when the GPU is done.
- (BOOL)draw:(CVPixelBufferRef)frame drawable:(id<CAMetalDrawable>)drawable
    presented:(void (^)(CFTimeInterval at))presented completed:(void (^)(void))completed;
- (void)flushTextureCache;
@end

// ---- One VideoToolbox session on a decode queue ----

@interface RDXDecoder : NSObject
@property(nonatomic, readonly) uint64_t sessions;
// Decode queue only. Opens a session for an IDR's parameter sets when none is open, the open one failed, or its
// sets differ (rdx_present::DecoderSession). False when the job has no usable session.
- (bool)prepareSps:(const std::vector<uint8_t>&)sps pps:(const std::vector<uint8_t>&)pps info:(const rdx_h264::Sps&)info;
// The same for an HEVC IRAP picture's parameter sets.
- (bool)prepareHevcVps:(const std::vector<uint8_t>&)vps sps:(const std::vector<uint8_t>&)sps pps:(const std::vector<uint8_t>&)pps;
// The same for an AV1 key frame's sequence header OBU, read into `info`.
- (bool)prepareAv1SequenceHeader:(const std::vector<uint8_t>&)sequence info:(const rdx_av1::SequenceHeader&)info;
- (void)sessionFailed;
// Submits AVCC slices, or an AV1 sample; `output` runs once with the result unless this returns false.
- (bool)decode:(std::vector<uint8_t>&&)avcc output:(void (^)(OSStatus status, CVImageBufferRef image))output;
- (void)releaseSession;
@end
