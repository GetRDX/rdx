// Test for the presenter library's portable part through its C interface (rdx_presenter.h), with no Node-API, no AppKit
// and no window: a display that only records what it is asked, frames from a VideoToolbox encoder, and the five
// reports. The layout never shows the layer here, so nothing is drawn; the presenter harness covers presentation
// (docs/native-presenter.md). Build and run with native/presenter/test-presenter.mjs (AddressSanitizer and UBSan).
#import <CoreMedia/CoreMedia.h>
#import <CoreText/CoreText.h>
#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#import <VideoToolbox/VideoToolbox.h>

#include <time.h>

#include <algorithm>
#include <atomic>
#include <chrono>
#include <cmath>
#include <condition_variable>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <functional>
#include <memory>
#include <mutex>
#include <string>
#include <thread>
#include <utility>
#include <vector>

#include "av1-fixture.h"
#include "decoder-state.h"
#include "frame-rate-hint.h"
#include "hevc-parse.h"
#include "rdx_presenter.h"
#include "rdx_presenter_sink.h"
#include "video.h"

namespace {

int failures = 0;
#define CHECK(condition)                                                                 \
  do {                                                                                   \
    if (!(condition)) {                                                                  \
      std::fprintf(stderr, "%s:%d: CHECK failed: %s\n", __FILE__, __LINE__, #condition); \
      ++failures;                                                                        \
    }                                                                                    \
  } while (0)

constexpr uint32_t kWidth = 320, kHeight = 240;
constexpr uint8_t kLuma = 180;                                 // video range, in every pixel
constexpr double kLumaCodeValue = (180 - 16) * 255.0 / 219.0;  // what the probe reads: full range
constexpr uint32_t kRecoverStreamError = 5;

// ---- The owner's clock: the host clock, with every reading kept, so a stamp that is no reading of it shows ----

std::atomic<int64_t> clock_offset_us{0};
std::mutex readings_mutex;
std::vector<int64_t> readings;
int64_t OwnerClock() {
  const int64_t now = static_cast<int64_t>(clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / 1000) + clock_offset_us.load();
  std::lock_guard<std::mutex> guard(readings_mutex);
  readings.push_back(now);
  return now;
}
bool IsOwnerReading(int64_t us) {
  std::lock_guard<std::mutex> guard(readings_mutex);
  return std::find(readings.begin(), readings.end(), us) != readings.end();
}

// ---- H.264 and HEVC from VideoToolbox, as the macOS host sends them: Annex-B access units, parameter sets on key
// frames ----

struct AccessUnit {
  std::vector<uint8_t> bytes;
  bool key = false;
};

void AppendNal(std::vector<uint8_t>& out, const uint8_t* nal, size_t size) {
  static const uint8_t kStart[] = {0, 0, 0, 1};
  out.insert(out.end(), kStart, kStart + 4);
  out.insert(out.end(), nal, nal + size);
}

// The format description's parameter sets of `codec` (H.264 or HEVC), as the host's encoder reads them.
OSStatus ParameterSetAt(CMFormatDescriptionRef format, CMVideoCodecType codec, size_t index, const uint8_t** set, size_t* size,
                        size_t* count, int* length_size) {
  return codec == kCMVideoCodecType_HEVC
             ? CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(format, index, set, size, count, length_size)
             : CMVideoFormatDescriptionGetH264ParameterSetAtIndex(format, index, set, size, count, length_size);
}

bool ToAccessUnit(CMSampleBufferRef sample, CMVideoCodecType codec, AccessUnit& unit) {
  CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sample, false);
  CFDictionaryRef first = attachments && CFArrayGetCount(attachments) ? static_cast<CFDictionaryRef>(CFArrayGetValueAtIndex(attachments, 0)) : nullptr;
  unit.key = !first || !CFDictionaryContainsKey(first, kCMSampleAttachmentKey_NotSync);
  CMFormatDescriptionRef format = CMSampleBufferGetFormatDescription(sample);
  int length_size = 0;
  size_t sets = 0;
  if (ParameterSetAt(format, codec, 0, nullptr, nullptr, &sets, &length_size) != noErr || length_size != 4) return false;
  for (size_t i = 0; unit.key && i < sets; ++i) {
    const uint8_t* set = nullptr;
    size_t size = 0;
    if (ParameterSetAt(format, codec, i, &set, &size, nullptr, nullptr) != noErr) return false;
    AppendNal(unit.bytes, set, size);
  }
  CMBlockBufferRef block = CMSampleBufferGetDataBuffer(sample);
  std::vector<uint8_t> avcc(CMBlockBufferGetDataLength(block));
  if (CMBlockBufferCopyDataBytes(block, 0, avcc.size(), avcc.data()) != noErr) return false;
  for (size_t at = 0; at + 4 <= avcc.size();) {
    const size_t size = (size_t{avcc[at]} << 24) | (size_t{avcc[at + 1]} << 16) | (size_t{avcc[at + 2]} << 8) | avcc[at + 3];
    if (size > avcc.size() - at - 4) return false;
    AppendNal(unit.bytes, avcc.data() + at + 4, size);
    at += 4 + size;
  }
  return true;
}

CVPixelBufferRef GreyPicture(uint32_t width, uint32_t height) {
  CVPixelBufferRef picture = nullptr;
  NSDictionary* attributes = @{(__bridge NSString*)kCVPixelBufferIOSurfacePropertiesKey: @{}};
  if (CVPixelBufferCreate(kCFAllocatorDefault, width, height, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                          (__bridge CFDictionaryRef)attributes, &picture) != kCVReturnSuccess)
    return nullptr;
  CVPixelBufferLockBaseAddress(picture, 0);
  for (size_t plane = 0; plane < 2; ++plane) {
    uint8_t* base = static_cast<uint8_t*>(CVPixelBufferGetBaseAddressOfPlane(picture, plane));
    const size_t size = CVPixelBufferGetBytesPerRowOfPlane(picture, plane) * CVPixelBufferGetHeightOfPlane(picture, plane);
    std::memset(base, plane == 0 ? kLuma : 128, size);
  }
  CVPixelBufferUnlockBaseAddress(picture, 0);
  return picture;
}

// The colour a test stream is tagged with: its primaries, transfer function and matrix, as VideoToolbox names them.
struct ColourTags {
  CFStringRef primaries, transfer, matrix;
};

// One key frame and `count - 1` frames that refer to it, in `codec` (H.264 or HEVC), of a picture of `width` x
// `height`, tagged with `colour` when it is given. In order unless `allow_reordering`, which lets the encoder use
// B-frames and say so in the SPS, as Direct media's encoders never do.
std::vector<AccessUnit> Encode(int count, CMVideoCodecType codec, uint32_t width = kWidth, uint32_t height = kHeight,
                               const ColourTags* colour = nullptr, bool allow_reordering = false) {
  std::vector<AccessUnit> units;
  VTCompressionSessionRef session = nullptr;
  if (VTCompressionSessionCreate(kCFAllocatorDefault, width, height, codec, nullptr, nullptr, nullptr, nullptr, nullptr,
                                 &session) != noErr)
    return units;
  VTSessionSetProperty(session, kVTCompressionPropertyKey_RealTime, kCFBooleanTrue);
  VTSessionSetProperty(session, kVTCompressionPropertyKey_AllowFrameReordering,
                       allow_reordering ? kCFBooleanTrue : kCFBooleanFalse);
  VTSessionSetProperty(session, kVTCompressionPropertyKey_ProfileLevel,
                       codec == kCMVideoCodecType_HEVC ? kVTProfileLevel_HEVC_Main_AutoLevel : kVTProfileLevel_H264_Main_AutoLevel);
  VTSessionSetProperty(session, kVTCompressionPropertyKey_MaxKeyFrameInterval, (__bridge CFNumberRef)@(1000));
  if (colour) {
    VTSessionSetProperty(session, kVTCompressionPropertyKey_ColorPrimaries, colour->primaries);
    VTSessionSetProperty(session, kVTCompressionPropertyKey_TransferFunction, colour->transfer);
    VTSessionSetProperty(session, kVTCompressionPropertyKey_YCbCrMatrix, colour->matrix);
  }
  CVPixelBufferRef picture = GreyPicture(width, height);
  __block bool failed = picture == nullptr;
  __block std::vector<AccessUnit>* out = &units;
  for (int i = 0; picture && i < count; ++i) {
    NSDictionary* options = i == 0 ? @{(__bridge NSString*)kVTEncodeFrameOptionKey_ForceKeyFrame: @YES} : nil;
    const OSStatus status = VTCompressionSessionEncodeFrameWithOutputHandler(
        session, picture, CMTimeMake(i, 30), kCMTimeInvalid, (__bridge CFDictionaryRef)options, nullptr,
        ^(OSStatus result, VTEncodeInfoFlags, CMSampleBufferRef sample) {
          AccessUnit unit;
          if (result != noErr || !sample || !ToAccessUnit(sample, codec, unit)) failed = true;
          else out->push_back(std::move(unit));
        });
    if (status != noErr) failed = true;
    // One at a time, so the units are in order whatever thread the handler runs on.
    VTCompressionSessionCompleteFrames(session, kCMTimeInvalid);
  }
  VTCompressionSessionInvalidate(session);
  CFRelease(session);
  if (picture) CVPixelBufferRelease(picture);
  if (failed) units.clear();
  return units;
}

// ---- The owner's side: a display that records, and the five reports ----

struct Display {
  int attached = 0, detached = 0, stamps_started = 0, stamps_stopped = 0, released = 0;
  void* layer = nullptr;
  void* metal_layer = nullptr;
};

void AttachLayer(void* context, rdx_presenter*, void* layer, void* metal_layer, int32_t attach) {
  auto* display = static_cast<Display*>(context);
  if (attach) {
    ++display->attached;
    display->layer = layer;
    display->metal_layer = metal_layer;
  } else {
    ++display->detached;
  }
}
void SetRefreshStamps(void* context, int32_t started) {
  auto* display = static_cast<Display*>(context);
  ++(started ? display->stamps_started : display->stamps_stopped);
}
int32_t IsVariableRefresh(void*) { return 0; }
double Scale(void*) { return 2; }
void Release(void* context) { ++static_cast<Display*>(context)->released; }

rdx_presenter_display DisplayFor(Display& display) {
  rdx_presenter_display out{};
  out.struct_size = sizeof(out);
  out.context = &display;
  out.attach_layer = &AttachLayer;
  out.set_refresh_stamps = &SetRefreshStamps;
  out.is_variable_refresh = &IsVariableRefresh;
  out.scale = &Scale;
  out.release = &Release;
  return out;
}

struct Decoded {
  uint32_t frame_id;
  int64_t decoded_us;
  int32_t hidden;
  uint32_t width, height;
};
struct KeyRequest {
  uint32_t frame_id, reason;
};

struct Reports {
  std::mutex mutex;
  std::condition_variable changed;
  std::vector<Decoded> decoded;
  std::vector<uint32_t> presented, failed;
  std::vector<KeyRequest> key_requests;
  std::vector<uint32_t> refresh_hz;
  int stalls = 0;

  // Waits up to 10 s for `done`, which reads this struct under its lock.
  bool Wait(const std::function<bool()>& done) {
    std::unique_lock<std::mutex> lock(mutex);
    return changed.wait_for(lock, std::chrono::seconds(10), done);
  }
  template <typename Change>
  void Record(Change&& change) {
    {
      std::lock_guard<std::mutex> guard(mutex);
      change();
    }
    changed.notify_all();
  }
};

rdx_presenter_callbacks CallbacksFor(Reports& reports) {
  rdx_presenter_callbacks out{};
  out.struct_size = sizeof(out);
  out.context = &reports;
  out.now_us = &OwnerClock;
  out.decoded = [](void* context, uint32_t frame_id, int64_t decoded_us, int32_t hidden, uint32_t width, uint32_t height) {
    auto* reports = static_cast<Reports*>(context);
    reports->Record([&] { reports->decoded.push_back({frame_id, decoded_us, hidden, width, height}); });
  };
  out.presented = [](void* context, uint32_t frame_id, int64_t, int64_t) {
    auto* reports = static_cast<Reports*>(context);
    reports->Record([&] { reports->presented.push_back(frame_id); });
  };
  out.decode_failed = [](void* context, uint32_t frame_id) {
    auto* reports = static_cast<Reports*>(context);
    reports->Record([&] { reports->failed.push_back(frame_id); });
  };
  out.decode_stalled = [](void* context) {
    auto* reports = static_cast<Reports*>(context);
    reports->Record([&] { ++reports->stalls; });
  };
  out.request_keyframe = [](void* context, uint32_t frame_id, uint32_t reason) {
    auto* reports = static_cast<Reports*>(context);
    reports->Record([&] { reports->key_requests.push_back({frame_id, reason}); });
  };
  out.display_refresh_hz = [](void* context, uint32_t hz) {
    auto* reports = static_cast<Reports*>(context);
    reports->Record([&] { reports->refresh_hz.push_back(hz); });
  };
  return out;
}

int32_t Submit(rdx_presenter* presenter, uint32_t frame_id, const AccessUnit& unit) {
  rdx_presenter_frame frame{};
  frame.struct_size = sizeof(frame);
  frame.frame_id = frame_id;
  frame.flags = unit.key ? RDX_PRESENTER_FRAME_KEY : 0;
  frame.data = unit.bytes.data();
  frame.length = unit.bytes.size();
  frame.recv_first_us = frame.recv_last_us = frame.complete_us = OwnerClock();
  return rdx_presenter_frame_submit(presenter, &frame);
}

rdx_presenter_stats Stats(rdx_presenter* presenter) {
  rdx_presenter_stats stats{};
  stats.struct_size = sizeof(stats);
  CHECK(rdx_presenter_read_stats(presenter, &stats) == RDX_PRESENTER_OK);
  return stats;
}

// Polls for up to 10 s; for what no report announces.
bool Eventually(const std::function<bool()>& done) {
  for (int i = 0; i < 1000; ++i) {
    if (done()) return true;
    [NSThread sleepForTimeInterval:0.01];
  }
  return false;
}

// ---- The cases ----

void AClockThatIsNotTheHostClockIsRefused() {
  Display display;
  Reports reports;
  const rdx_presenter_display interface = DisplayFor(display);
  const rdx_presenter_callbacks callbacks = CallbacksFor(reports);
  rdx_presenter* presenter = nullptr;
  clock_offset_us = int64_t{3600} * 1000000;
  CHECK(rdx_presenter_create(&interface, &callbacks, &presenter) == RDX_PRESENTER_INVALID_ARGUMENT);
  clock_offset_us = 0;
  CHECK(presenter == nullptr);
  // A refused display is released and was never asked to show anything.
  CHECK(display.released == 1 && display.attached == 0);
}

void FramesDecodeAndReportOnTheOwnersClock(const std::vector<AccessUnit>& units) {
  Display display;
  Reports reports;
  const rdx_presenter_display interface = DisplayFor(display);
  const rdx_presenter_callbacks callbacks = CallbacksFor(reports);
  rdx_presenter* presenter = nullptr;
  CHECK(rdx_presenter_create(&interface, &callbacks, &presenter) == RDX_PRESENTER_OK);
  if (!presenter) return;
  CHECK(display.attached == 1 && display.layer && display.metal_layer && display.stamps_started == 1);

  // No attempt, no frames.
  CHECK(Submit(presenter, 1, units[0]) == RDX_PRESENTER_INVALID_STATE);
  CHECK(rdx_presenter_attempt_begin(presenter) == RDX_PRESENTER_OK);
  const rdx_presenter_probe_rect everything{0, 0, 1, 1};
  CHECK(rdx_presenter_set_probe(presenter, &everything) == RDX_PRESENTER_OK);

  const int64_t before = OwnerClock();
  // One at a time, each decoded before the next is submitted. Three at once wait on the first decode, which sets the
  // decoder up, and on a loaded machine that wait passes the decode backlog's 100 ms: the presenter then drops them
  // and asks for a key frame, as it should, and this case is not about that.
  for (uint32_t i = 0; i < 3; ++i) {
    CHECK(Submit(presenter, i + 1, units[i]) == RDX_PRESENTER_OK);
    CHECK(reports.Wait([&] { return reports.decoded.size() == i + 1 || !reports.failed.empty() || !reports.key_requests.empty(); }));
  }
  const int64_t after = OwnerClock();
  std::vector<Decoded> decoded;
  {
    std::lock_guard<std::mutex> guard(reports.mutex);
    CHECK(reports.decoded.size() == 3 && reports.failed.empty() && reports.key_requests.empty());
    CHECK(reports.presented.empty());
    decoded = reports.decoded;
  }
  for (size_t i = 0; i < decoded.size(); ++i) {
    const Decoded& frame = decoded[i];
    CHECK(frame.frame_id == i + 1);
    CHECK(frame.width == kWidth && frame.height == kHeight);
    CHECK(frame.hidden == 1);  // no layout has shown the layer
    // The stamp is a reading of the owner's clock, not one the library took of a clock of its own.
    CHECK(frame.decoded_us >= before && frame.decoded_us <= after && IsOwnerReading(frame.decoded_us));
  }
  if (decoded.size() != 3) {
    rdx_presenter_destroy(presenter);
    return;
  }

  // The probe's sample: of each decoded frame by its id, there as soon as the frame is reported, and of the newest.
  double luma = NAN;
  CHECK(rdx_presenter_sample(presenter, 3, 0, 0, 1, 1, &luma) == RDX_PRESENTER_OK);
  CHECK(std::fabs(luma - kLumaCodeValue) < 8);
  CHECK(rdx_presenter_sample(presenter, 2, 0, 0, 1, 1, &luma) == RDX_PRESENTER_OK);
  CHECK(rdx_presenter_sample(presenter, 99, 0, 0, 1, 1, &luma) == RDX_PRESENTER_UNAVAILABLE);
  uint32_t newest = 0;
  int64_t decoded_us = 0;
  CHECK(rdx_presenter_newest_sample(presenter, &newest, &luma, &decoded_us) == RDX_PRESENTER_OK);
  CHECK(newest == 3 && std::fabs(luma - kLumaCodeValue) < 8 && decoded_us == decoded[2].decoded_us);
  // Another rectangle is put in force: frames decoded under the old one are not answered for.
  CHECK(rdx_presenter_sample(presenter, 2, 0, 0, 0.5, 0.5, &luma) == RDX_PRESENTER_UNAVAILABLE);

  // The journal: frames 1 and 2 were each replaced by a newer decoded frame before anything was drawn, so they are
  // settled. Frame 3 still waits to be drawn, and the journal gives it up only once it is a second old, which a
  // loaded machine can take to get here: so it may follow the two, and nothing else may.
  std::vector<rdx_presenter_journal_entry> entries(RDX_PRESENTER_JOURNAL_ENTRIES), taken;
  CHECK(Eventually([&] {
    size_t count = 0;
    if (rdx_presenter_journal_take(presenter, entries.data(), entries.size(), &count) != RDX_PRESENTER_OK) return true;
    taken.insert(taken.end(), entries.begin(), entries.begin() + static_cast<ptrdiff_t>(count));
    return taken.size() >= 2;
  }));
  CHECK(taken.size() == 2 || (taken.size() == 3 && taken[2].frame_id == 3 && std::isnan(taken[2].presented_ms)));
  for (size_t i = 0; i < taken.size() && i < 2; ++i) {
    const rdx_presenter_journal_entry& entry = taken[i];
    CHECK(entry.frame_id == i + 1 && (entry.key != 0) == (i == 0));
    CHECK(entry.bytes == units[i].bytes.size() && entry.width == kWidth && entry.height == kHeight);
    CHECK(entry.submitted_ms >= before / 1000.0 && entry.submitted_ms <= entry.decoded_ms);
    CHECK(entry.decoded_ms == decoded[i].decoded_us / 1000.0);  // the journal and the report say one time
    CHECK(std::isnan(entry.capture_ms) && std::isnan(entry.presented_ms));  // no host times given, never presented
    CHECK(std::fabs(entry.luma - kLumaCodeValue) < 8);
  }
  rdx_presenter_stats stats = Stats(presenter);
  CHECK(stats.decoded == 3 && stats.decode_errors == 0 && stats.key_requests == 0 && stats.presented == 0 && stats.shown == 0);

  // A new attempt is a new source: a frame that refers to a key frame it never sent is a stream error, and the
  // presenter asks for a key frame instead of decoding it.
  CHECK(rdx_presenter_attempt_begin(presenter) == RDX_PRESENTER_OK);
  CHECK(Submit(presenter, 7, units[1]) == RDX_PRESENTER_OK);
  CHECK(reports.Wait([&] { return !reports.key_requests.empty(); }));
  {
    std::lock_guard<std::mutex> guard(reports.mutex);
    CHECK(reports.key_requests.size() == 1 && reports.key_requests[0].frame_id == 7 &&
          reports.key_requests[0].reason == kRecoverStreamError);
    CHECK(reports.decoded.size() == 3);
  }

  // After reports end, a frame still decodes but nothing is reported for it.
  rdx_presenter_reports_end(presenter);
  CHECK(Submit(presenter, 8, units[0]) == RDX_PRESENTER_OK);
  CHECK(Eventually([&] { return Stats(presenter).decoded == 4; }));
  {
    std::lock_guard<std::mutex> guard(reports.mutex);
    CHECK(reports.decoded.size() == 3 && reports.failed.empty() && reports.stalls == 0);
  }

  rdx_presenter_destroy(presenter);
  CHECK(display.detached == 1 && display.stamps_stopped == 1 && display.released == 1);
}

// The development fault: from PRESENTING on, a frame is reported as a decode error instead of being decoded.
void TheDecodeErrorFaultReportsDecodeFailures(const std::vector<AccessUnit>& units) {
  Display display;
  Reports reports;
  const rdx_presenter_display interface = DisplayFor(display);
  const rdx_presenter_callbacks callbacks = CallbacksFor(reports);
  rdx_presenter* presenter = nullptr;
  CHECK(rdx_presenter_create(&interface, &callbacks, &presenter) == RDX_PRESENTER_OK);
  if (!presenter) return;
  CHECK(rdx_presenter_set_decode_error_fault(presenter, 0) == RDX_PRESENTER_OK);
  CHECK(rdx_presenter_attempt_begin(presenter) == RDX_PRESENTER_OK);

  // Before PRESENTING the fault is not in force.
  CHECK(Submit(presenter, 1, units[0]) == RDX_PRESENTER_OK);
  CHECK(reports.Wait([&] { return reports.decoded.size() == 1 || !reports.failed.empty(); }));
  CHECK(Stats(presenter).decode_fault_onset_us == 0);

  const int64_t before = OwnerClock();
  rdx_presenter_attempt_presenting(presenter);
  CHECK(Submit(presenter, 2, units[1]) == RDX_PRESENTER_OK);
  CHECK(reports.Wait([&] { return !reports.failed.empty(); }));
  {
    std::lock_guard<std::mutex> guard(reports.mutex);
    CHECK(reports.failed == std::vector<uint32_t>{2});
    CHECK(reports.decoded.size() == 1 && reports.decoded[0].frame_id == 1);
  }
  const rdx_presenter_stats stats = Stats(presenter);
  CHECK(stats.decoded == 1 && stats.decode_errors == 1);
  // The fault began at PRESENTING, which the presenter stamped with the owner's clock.
  CHECK(stats.decode_fault_onset_us >= before && IsOwnerReading(stats.decode_fault_onset_us));
  rdx_presenter_destroy(presenter);
  CHECK(display.released == 1);
}

// ---- The agent's frame grab ----

// A grab on a thread of its own, as the agent's screenshot makes one.
struct GrabCall {
  std::atomic<bool> done{false};
  int32_t status = -1;
  rdx_presenter_grab* grab = nullptr;
  std::thread thread;
  GrabCall(rdx_presenter* presenter, uint32_t timeout_ms) {
    thread = std::thread([this, presenter, timeout_ms] {
      status = rdx_presenter_grab_next(presenter, timeout_ms, &grab);
      done = true;
    });
  }
  ~GrabCall() {
    if (thread.joinable()) thread.join();
    rdx_presenter_grab_free(grab);
  }
};

// A grab on its own thread that is known to wait: a second grab is refused while it does. When the second one won the
// race and the thread's grab was refused for it, the thread's grab is made again. Null when none ever waited.
std::unique_ptr<GrabCall> WaitingGrab(rdx_presenter* presenter, uint32_t timeout_ms) {
  for (int tries = 0; tries < 100; ++tries) {
    auto call = std::make_unique<GrabCall>(presenter, timeout_ms);
    while (!call->done) {
      rdx_presenter_grab* second = nullptr;
      const int32_t status = rdx_presenter_grab_next(presenter, 0, &second);
      rdx_presenter_grab_free(second);
      if (status == RDX_PRESENTER_INVALID_STATE) return call;
    }
  }
  return nullptr;
}

void TheNextPictureDecodedIsGrabbedAsDecoded(const std::vector<AccessUnit>& units) {
  Display display;
  Reports reports;
  const rdx_presenter_display interface = DisplayFor(display);
  const rdx_presenter_callbacks callbacks = CallbacksFor(reports);
  rdx_presenter* presenter = nullptr;
  CHECK(rdx_presenter_create(&interface, &callbacks, &presenter) == RDX_PRESENTER_OK);
  if (!presenter) return;
  CHECK(rdx_presenter_attempt_begin(presenter) == RDX_PRESENTER_OK);

  // Nothing decodes: the grab gives up.
  rdx_presenter_grab* grab = nullptr;
  CHECK(rdx_presenter_grab_next(presenter, 100, &grab) == RDX_PRESENTER_UNAVAILABLE && grab == nullptr);
  // A picture decoded after a grab gave up, and before the next began, answers neither.
  CHECK(Submit(presenter, 1, units[0]) == RDX_PRESENTER_OK);
  CHECK(reports.Wait([&] { return reports.decoded.size() == 1; }));
  GrabCall call(presenter, 10000);
  // Each new attempt's key frame decodes once more, until the grab has its picture.
  uint32_t submitted = 1;
  while (!call.done && submitted < 50) {
    ++submitted;
    CHECK(rdx_presenter_attempt_begin(presenter) == RDX_PRESENTER_OK);
    CHECK(Submit(presenter, submitted, units[0]) == RDX_PRESENTER_OK);
    CHECK(reports.Wait([&] { return reports.decoded.size() == submitted; }));
  }
  call.thread.join();
  CHECK(call.status == RDX_PRESENTER_OK && call.grab);
  if (call.grab) {
    const rdx_presenter_grab& picture = *call.grab;
    CHECK(picture.struct_size == sizeof(picture));
    CHECK(picture.frame_id >= 2 && picture.frame_id <= submitted);
    CHECK(picture.width == kWidth && picture.height == kHeight);
    CHECK(picture.y_stride >= kWidth && picture.uv_stride >= kWidth && picture.y && picture.uv);
    CHECK(picture.matrix <= RDX_PRESENTER_MATRIX_SMPTE240 && picture.full_range == 0);
    // The encoder was given grey in every pixel: luma kLuma and neutral chroma, give or take what it lost.
    bool is_grey = true;
    for (uint32_t row = 0; row < kHeight; ++row)
      for (uint32_t x = 0; x < kWidth; ++x) is_grey = is_grey && std::abs(picture.y[row * picture.y_stride + x] - kLuma) <= 6;
    for (uint32_t row = 0; row < kHeight / 2; ++row)
      for (uint32_t x = 0; x < kWidth; ++x) is_grey = is_grey && std::abs(picture.uv[row * picture.uv_stride + x] - 128) <= 6;
    CHECK(is_grey);
  }
  rdx_presenter_destroy(presenter);
}

void OneGrabWaitsAtATimeAndClosingEndsIt() {
  Display display;
  Reports reports;
  const rdx_presenter_display interface = DisplayFor(display);
  const rdx_presenter_callbacks callbacks = CallbacksFor(reports);
  rdx_presenter* presenter = nullptr;
  CHECK(rdx_presenter_create(&interface, &callbacks, &presenter) == RDX_PRESENTER_OK);
  if (!presenter) return;
  // Long enough that only close can end it.
  std::unique_ptr<GrabCall> call = WaitingGrab(presenter, 60000);
  CHECK(call != nullptr);
  rdx_presenter_close(presenter);
  if (call) {
    call->thread.join();
    CHECK(call->status == RDX_PRESENTER_INVALID_STATE && call->grab == nullptr);
  }
  rdx_presenter_grab* grab = nullptr;
  CHECK(rdx_presenter_grab_next(presenter, 0, &grab) == RDX_PRESENTER_INVALID_STATE && grab == nullptr);
  rdx_presenter_destroy(presenter);
}

// The refresh rate the owner is told is the display's nominal period as whole hertz, once for each change, whatever the
// attempts do, and nothing once the presenter is closed.
void TheDisplaysRefreshRateIsReportedOnceForEachChange() {
  constexpr int64_t kStamp = 1000000;
  Display display;
  Reports reports;
  const rdx_presenter_display interface = DisplayFor(display);
  const rdx_presenter_callbacks callbacks = CallbacksFor(reports);
  rdx_presenter* presenter = nullptr;
  CHECK(rdx_presenter_create(&interface, &callbacks, &presenter) == RDX_PRESENTER_OK);
  if (!presenter) return;
  const auto reported = [&] {
    std::lock_guard<std::mutex> guard(reports.mutex);
    return reports.refresh_hz;
  };

  // A stamp without a period says nothing: the rate stays unknown rather than being reported as 0.
  rdx_presenter_display_refresh(presenter, kStamp, 0);
  CHECK(reported().empty());
  // 60 Hz, the same again, a period a few microseconds off it, and NTSC's 59.94: one report, 60.
  for (double period_us : {1e6 / 60, 1e6 / 60, 16670.0, 1e6 / 59.94}) rdx_presenter_display_refresh(presenter, kStamp, period_us);
  CHECK(reported() == std::vector<uint32_t>{60});
  // The window moves to a 120 Hz display (the attempt does not matter), then to a 144 Hz one, then back to 60.
  rdx_presenter_display_refresh(presenter, kStamp, 1e6 / 120);
  CHECK(rdx_presenter_attempt_begin(presenter) == RDX_PRESENTER_OK);
  rdx_presenter_display_refresh(presenter, kStamp, 1e6 / 144);
  rdx_presenter_reports_end(presenter);
  rdx_presenter_display_refresh(presenter, kStamp, 1e6 / 144);
  rdx_presenter_display_refresh(presenter, kStamp, 1e6 / 60);
  CHECK(reported() == (std::vector<uint32_t>{60, 120, 144, 60}));

  rdx_presenter_close(presenter);
  rdx_presenter_display_refresh(presenter, kStamp, 1e6 / 120);
  CHECK(reported().size() == 4);
  rdx_presenter_destroy(presenter);
}

// What an owner with nothing underneath its layer asks for: a drawn frame stays through the end of its attempt and
// the start of the next, where the default hides it after a second and again as the next attempt begins.
void AKeptLastFrameStaysUntilTheNextAttemptDraws() {
  using rdx_present::DirectVisibility;
  constexpr int64_t kSecond = 1000000;
  DirectVisibility kept;
  kept.KeepLastFrame();
  kept.Layout(true);
  kept.NewAttempt();
  CHECK(!kept.Shown(0));  // nothing was ever drawn
  kept.FirstDrawable();
  kept.Presenting();
  kept.Terminal(10 * kSecond);
  CHECK(!kept.AllowsDrawing());
  CHECK(kept.Shown(60 * kSecond) && kept.HoldEndsAt() == 0);  // no hold runs out
  kept.NewAttempt();
  CHECK(kept.Shown(61 * kSecond) && kept.AllowsDrawing());  // the old frame, until the new attempt draws
  // An attempt that never drew does not lose the frame of the one before it.
  kept.Terminal(62 * kSecond);
  kept.NewAttempt();
  CHECK(kept.Shown(63 * kSecond));
  kept.Layout(false);
  CHECK(!kept.Shown(63 * kSecond));
  kept.Layout(true);
  kept.Destroyed();
  CHECK(!kept.Shown(63 * kSecond));

  // Not asked for, nothing changes: the hold of one second, and hidden as the next attempt begins.
  DirectVisibility held;
  held.Layout(true);
  held.NewAttempt();
  held.FirstDrawable();
  held.Presenting();
  held.Terminal(10 * kSecond);
  CHECK(held.Shown(11 * kSecond - 1) && !held.Shown(11 * kSecond));
  held.NewAttempt();
  CHECK(!held.Shown(11 * kSecond));
}

// ---- The presenter behind the viewer core's frame interface (rdx_presenter_sink.h), with this test as the core ----

rdx_frame_reports CoreReportsFor(Reports& reports) {
  rdx_frame_reports out{};
  out.struct_size = sizeof(out);
  out.context = &reports;
  const rdx_presenter_callbacks recording = CallbacksFor(reports);
  out.decoded = recording.decoded;
  out.presented = recording.presented;
  out.decode_failed = recording.decode_failed;
  out.decode_stalled = recording.decode_stalled;
  out.request_keyframe = recording.request_keyframe;
  out.display_refresh_hz = recording.display_refresh_hz;
  return out;
}

struct PictureSizes {
  std::mutex mutex;
  std::vector<std::pair<uint32_t, uint32_t>> sizes;
};

// A frame as the core hands it over, with a different value in every time so that one put in another's place shows.
rdx_frame CoreFrame(uint32_t frame_id, const AccessUnit& unit, int64_t base_us, uint16_t codec = RDX_FRAME_CODEC_H264) {
  rdx_frame frame{};
  frame.struct_size = sizeof(frame);
  frame.frame_id = frame_id;
  frame.codec = codec;
  frame.flags = unit.key ? RDX_FRAME_KEY : 0;
  frame.data = unit.bytes.data();
  frame.length = unit.bytes.size();
  frame.has_host_times = 1;
  frame.clock_error_us = 7000;
  frame.capture_us = base_us + 1000;
  frame.encoded_us = base_us + 2000;
  frame.sent_first_us = base_us + 3000;
  frame.sent_last_us = base_us + 4000;
  frame.recv_first_us = base_us + 5000;
  frame.recv_last_us = base_us + 6000;
  frame.complete_us = base_us + 8000;
  return frame;
}

void ThePresenterServesTheCoresFrameInterface(const std::vector<AccessUnit>& units) {
  Display display;
  Reports reports;
  PictureSizes pictures;
  const rdx_presenter_display interface = DisplayFor(display);
  rdx_presenter_sink_events events{};
  events.struct_size = sizeof(events);
  events.context = &pictures;
  events.picture_size = [](void* context, uint32_t width, uint32_t height) {
    auto* pictures = static_cast<PictureSizes*>(context);
    std::lock_guard<std::mutex> guard(pictures->mutex);
    pictures->sizes.push_back({width, height});
  };
  rdx_presenter_sink* sink = nullptr;
  CHECK(rdx_presenter_sink_create(&interface, &OwnerClock, &events, &sink) == RDX_PRESENTER_OK);
  if (!sink) return;
  rdx_presenter* presenter = rdx_presenter_sink_presenter(sink);
  rdx_frame_sink core{};
  rdx_presenter_sink_frame_sink(sink, &core);
  CHECK(core.struct_size == sizeof(core) && core.sink && core.frame && core.sample && core.attached && core.attempt_began &&
        core.attempt_presenting && core.attempt_ended);
  if (!core.frame || !core.sample || !core.attached || !core.attempt_began || !core.attempt_presenting || !core.attempt_ended) {
    rdx_presenter_sink_destroy(sink);
    return;
  }
  const rdx_frame_reports core_reports = CoreReportsFor(reports);
  core.attached(core.sink, &core_reports);

  // A frame of no attempt is dropped.
  const int64_t base = OwnerClock();
  rdx_frame frame = CoreFrame(1, units[0], base);
  core.frame(core.sink, &frame);
  CHECK(Stats(presenter).decoded == 0);

  core.attempt_began(core.sink, 1);
  double luma = NAN;
  // Puts the rectangle in force, as the core's probe does before its first trial.
  CHECK(core.sample(core.sink, 1, 0, 0, 1, 1, &luma) != 0);
  for (uint32_t i = 0; i < 2; ++i) {
    frame = CoreFrame(i + 1, units[i], base);
    core.frame(core.sink, &frame);
    CHECK(reports.Wait([&] { return reports.decoded.size() == i + 1 || !reports.failed.empty() || !reports.key_requests.empty(); }));
  }
  core.attempt_presenting(core.sink, 1);
  {
    // The presenter's reports reach the core's functions with what the presenter said.
    std::lock_guard<std::mutex> guard(reports.mutex);
    CHECK(reports.decoded.size() == 2 && reports.failed.empty() && reports.key_requests.empty());
    for (size_t i = 0; i < reports.decoded.size(); ++i)
      CHECK(reports.decoded[i].frame_id == i + 1 && reports.decoded[i].width == kWidth && reports.decoded[i].height == kHeight);
  }
  {
    // The shell is told the picture's size once, not with every frame.
    std::lock_guard<std::mutex> guard(pictures.mutex);
    CHECK(pictures.sizes == (std::vector<std::pair<uint32_t, uint32_t>>{{kWidth, kHeight}}));
  }
  CHECK(core.sample(core.sink, 2, 0, 0, 1, 1, &luma) == 0 && std::fabs(luma - kLumaCodeValue) < 8);
  CHECK(core.sample(core.sink, 99, 0, 0, 1, 1, &luma) != 0);

  // Every field of the core's frame arrived in its own place: the journal holds what was handed over.
  std::vector<rdx_presenter_journal_entry> entries(RDX_PRESENTER_JOURNAL_ENTRIES), taken;
  CHECK(Eventually([&] {
    size_t count = 0;
    if (rdx_presenter_journal_take(presenter, entries.data(), entries.size(), &count) != RDX_PRESENTER_OK) return true;
    taken.insert(taken.end(), entries.begin(), entries.begin() + static_cast<ptrdiff_t>(count));
    return !taken.empty();
  }));
  CHECK(!taken.empty());
  if (!taken.empty()) {
    const rdx_presenter_journal_entry& entry = taken[0];
    const auto at = [&](int64_t offset_us) { return static_cast<double>(base + offset_us) / 1000.0; };
    CHECK(entry.frame_id == 1 && entry.key != 0 && entry.bytes == units[0].bytes.size());
    CHECK(entry.capture_ms == at(1000) && entry.encoded_ms == at(2000) && entry.sent_first_ms == at(3000) &&
          entry.sent_last_ms == at(4000));
    CHECK(entry.recv_first_ms == at(5000) && entry.recv_last_ms == at(6000) && entry.complete_ms == at(8000));
    CHECK(entry.clock_error_ms == 7);
  }

  // The next attempt is a new source: its frame that refers to a key frame it never sent is a stream error, and the
  // presenter's request for a key frame reaches the core.
  core.attempt_ended(core.sink, 1, 0);
  core.attempt_began(core.sink, 2);
  frame = CoreFrame(1, units[1], base);
  core.frame(core.sink, &frame);
  CHECK(reports.Wait([&] { return !reports.key_requests.empty(); }));
  {
    std::lock_guard<std::mutex> guard(reports.mutex);
    CHECK(reports.key_requests.size() == 1 && reports.key_requests[0].frame_id == 1 &&
          reports.key_requests[0].reason == kRecoverStreamError);
  }
  // Its key frame decodes, and the shell is told the picture's size again, though it is the same: a shell may have
  // shown something else between two attempts (a guest window shows JPEG between them) and reads the size anew.
  frame = CoreFrame(2, units[0], base);
  core.frame(core.sink, &frame);
  CHECK(reports.Wait([&] { return reports.decoded.size() == 3; }));
  {
    std::lock_guard<std::mutex> guard(pictures.mutex);
    CHECK(pictures.sizes == (std::vector<std::pair<uint32_t, uint32_t>>{{kWidth, kHeight}, {kWidth, kHeight}}));
  }

  // The shutdown order of rdx_frame_sink.h: close, (detach), destroy. After close the core hears nothing more.
  rdx_presenter_close(presenter);
  frame = CoreFrame(3, units[0], base);
  core.frame(core.sink, &frame);
  rdx_presenter_sink_destroy(sink);
  {
    std::lock_guard<std::mutex> guard(reports.mutex);
    CHECK(reports.decoded.size() == 3);
  }
  CHECK(display.detached == 1 && display.released == 1);
}

// The HEVC parser finds a key frame's parameter sets (VPS, SPS, PPS) and its picture size, tells an IRAP access unit from
// one that refers to it, and keeps only the slices for VideoToolbox.
void HevcParameterSetsAndKeyFramesAreFound(const std::vector<AccessUnit>& units) {
  rdx_hevc::ParameterSets sets;
  rdx_hevc::AccessUnit unit;
  CHECK(rdx_hevc::AnalyzeAccessUnit(units[0].bytes.data(), units[0].bytes.size(), sets, unit) == rdx_hevc::Analysis::kOk);
  CHECK(unit.irap && unit.sps.width == kWidth && unit.sps.height == kHeight);
  CHECK(sets.vps_bytes.count(unit.vps_id) && sets.sps_bytes.count(unit.sps_id) && sets.pps_bytes.count(unit.pps_id));
  const std::vector<uint8_t> avcc = rdx_hevc::ToAvcc(unit);
  // Length-prefixed, and the first unit is a slice of the key picture (an IRAP type), not a parameter set.
  CHECK(avcc.size() == unit.avcc_size && avcc.size() > 6);
  if (avcc.size() > 6) {
    const uint32_t first = (uint32_t{avcc[0]} << 24) | (uint32_t{avcc[1]} << 16) | (uint32_t{avcc[2]} << 8) | avcc[3];
    const uint8_t type = (avcc[4] >> 1) & 0x3f;
    CHECK(first + 4 <= avcc.size() && type >= 16 && type <= 23);
  }

  CHECK(rdx_hevc::AnalyzeAccessUnit(units[1].bytes.data(), units[1].bytes.size(), sets, unit) == rdx_hevc::Analysis::kOk);
  CHECK(!unit.irap && unit.sps.width == kWidth);
  // A picture that refers to parameter sets this stream never carried.
  rdx_hevc::ParameterSets none;
  CHECK(rdx_hevc::AnalyzeAccessUnit(units[1].bytes.data(), units[1].bytes.size(), none, unit) ==
        rdx_hevc::Analysis::kMissingParameterSets);
  // Bytes that are no Annex-B, a forbidden bit, and a key frame cut inside its first slice's header.
  const uint8_t forbidden[] = {0, 0, 0, 1, 0x80, 0x01, 0xaf};
  const uint8_t no_start[] = {0x40, 0x01, 0x0c, 0x01};
  CHECK(rdx_hevc::AnalyzeAccessUnit(forbidden, sizeof(forbidden), none, unit) == rdx_hevc::Analysis::kInvalid);
  CHECK(rdx_hevc::AnalyzeAccessUnit(no_start, sizeof(no_start), none, unit) == rdx_hevc::Analysis::kInvalid);
  for (size_t cut = 5; cut < units[0].bytes.size(); cut += 7) {
    rdx_hevc::ParameterSets partial;
    // Never reads past the end, whatever it makes of the rest (the sanitizers check that).
    rdx_hevc::AnalyzeAccessUnit(units[0].bytes.data(), cut, partial, unit);
  }
  // A size that is no multiple of HEVC's smallest coding block (8) is coded larger and cut back by the SPS's
  // conformance window, which the picture's size must leave out.
  const std::vector<AccessUnit> cropped = Encode(1, kCMVideoCodecType_HEVC, 322, 242);
  rdx_hevc::ParameterSets cropped_sets;
  CHECK(cropped.size() == 1 &&
        rdx_hevc::AnalyzeAccessUnit(cropped[0].bytes.data(), cropped[0].bytes.size(), cropped_sets, unit) ==
            rdx_hevc::Analysis::kOk);
  CHECK(unit.sps.width == 322 && unit.sps.height == 242);
}

// The HEVC parser reads the colour description of the SPS's VUI, past its reference picture sets, which the Windows
// presenter converts by (docs/direct.md §9.5): a stream tagged BT.709 reads as matrix 1 and one tagged BT.601 as 6
// (H.265 Table E.5), both in video range, as the 420v pictures were.
void HevcColourDescriptionIsRead() {
  const ColourTags bt709{kCVImageBufferColorPrimaries_ITU_R_709_2, kCVImageBufferTransferFunction_ITU_R_709_2,
                         kCVImageBufferYCbCrMatrix_ITU_R_709_2};
  const ColourTags bt601{kCVImageBufferColorPrimaries_SMPTE_C, kCVImageBufferTransferFunction_ITU_R_709_2,
                         kCVImageBufferYCbCrMatrix_ITU_R_601_4};
  for (const auto& [tags, matrix] : {std::pair{bt709, 1u}, std::pair{bt601, 6u}}) {
    const std::vector<AccessUnit> units = Encode(1, kCMVideoCodecType_HEVC, kWidth, kHeight, &tags);
    CHECK(units.size() == 1);
    if (units.empty()) continue;
    rdx_hevc::ParameterSets sets;
    rdx_hevc::AccessUnit unit;
    CHECK(rdx_hevc::AnalyzeAccessUnit(units[0].bytes.data(), units[0].bytes.size(), sets, unit) == rdx_hevc::Analysis::kOk);
    CHECK(unit.sps.has_colour && unit.sps.matrix == matrix && !unit.sps.full_range);
    CHECK(unit.sps.width == kWidth && unit.sps.height == kHeight);
  }
}

// The HEVC parser reads the SPS's reorder depth (sps_max_num_reorder_pics of the highest sub-layer), which the Windows
// presenter tells when it opens a decoder: a stream that may hold pictures back for reordering says more than 0, and one
// that never reorders, as Direct media's encoders make, says 0.
void HevcReorderDepthIsRead() {
  for (const bool reorders : {false, true}) {
    const std::vector<AccessUnit> units = Encode(1, kCMVideoCodecType_HEVC, kWidth, kHeight, nullptr, reorders);
    CHECK(units.size() == 1);
    if (units.empty()) continue;
    rdx_hevc::ParameterSets sets;
    rdx_hevc::AccessUnit unit;
    CHECK(rdx_hevc::AnalyzeAccessUnit(units[0].bytes.data(), units[0].bytes.size(), sets, unit) == rdx_hevc::Analysis::kOk);
    CHECK(unit.sps.max_num_reorder_pics.has_value());
    CHECK(reorders ? unit.sps.max_num_reorder_pics.value_or(0) > 0 : unit.sps.max_num_reorder_pics.value_or(1) == 0);
  }
}

// A presenter on a Mac with an HEVC decoder in hardware says so to the core, and decodes the HEVC frames of an attempt
// that runs in it. A new attempt's first frame must be a key frame, as in H.264.
void ThePresenterDecodesHevcFromTheCore(const std::vector<AccessUnit>& units) {
  Display display;
  Reports reports;
  const rdx_presenter_display interface = DisplayFor(display);
  rdx_presenter_sink* sink = nullptr;
  CHECK(rdx_presenter_sink_create(&interface, &OwnerClock, nullptr, &sink) == RDX_PRESENTER_OK);
  if (!sink) return;
  rdx_frame_sink core{};
  rdx_presenter_sink_frame_sink(sink, &core);
  const bool has_hevc = VTIsHardwareDecodeSupported(kCMVideoCodecType_HEVC);
  CHECK(((core.decoders & RDX_FRAME_CODEC_BIT(RDX_FRAME_CODEC_HEVC)) != 0) == has_hevc);
  const rdx_frame_reports core_reports = CoreReportsFor(reports);
  core.attached(core.sink, &core_reports);
  const int64_t base = OwnerClock();
  core.attempt_began(core.sink, 1);
  for (uint32_t i = 0; i < units.size(); ++i) {
    rdx_frame frame = CoreFrame(i + 1, units[i], base, RDX_FRAME_CODEC_HEVC);
    core.frame(core.sink, &frame);
    CHECK(reports.Wait([&] { return reports.decoded.size() == i + 1 || !reports.failed.empty() || !reports.key_requests.empty(); }));
  }
  {
    std::lock_guard<std::mutex> guard(reports.mutex);
    CHECK(reports.decoded.size() == units.size() && reports.failed.empty() && reports.key_requests.empty());
    for (const Decoded& decoded : reports.decoded) CHECK(decoded.width == kWidth && decoded.height == kHeight);
  }

  core.attempt_ended(core.sink, 1, 0);
  core.attempt_began(core.sink, 2);
  rdx_frame frame = CoreFrame(1, units[1], base, RDX_FRAME_CODEC_HEVC);
  core.frame(core.sink, &frame);
  CHECK(reports.Wait([&] { return !reports.key_requests.empty(); }));
  frame = CoreFrame(2, units[0], base, RDX_FRAME_CODEC_HEVC);
  core.frame(core.sink, &frame);
  CHECK(reports.Wait([&] { return reports.decoded.size() == units.size() + 1 || !reports.failed.empty(); }));
  {
    std::lock_guard<std::mutex> guard(reports.mutex);
    CHECK(reports.key_requests.size() == 1 && reports.key_requests[0].reason == kRecoverStreamError);
    CHECK(reports.decoded.size() == units.size() + 1 && reports.failed.empty());
  }
  rdx_presenter_close(rdx_presenter_sink_presenter(sink));
  rdx_presenter_sink_destroy(sink);
}

bool FixtureAv1DecodesInHardware() {
  rdx_av1::TemporalUnit unit;
  CHECK(rdx_av1::AnalyzeTemporalUnit(av1_fixture::kUnit0.data(), av1_fixture::kUnit0.size(), {}, unit) ==
        rdx_av1::Analysis::kOk);
  const std::vector<uint8_t> record = rdx_av1::ConfigRecord(unit.sequence, unit.sequence_header_obu);
  NSDictionary* extensions = @{
    (__bridge NSString*)kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms:
        @{ @"av1C" : [NSData dataWithBytes:record.data() length:record.size()] },
  };
  CMVideoFormatDescriptionRef format = nullptr;
  const OSStatus format_status = CMVideoFormatDescriptionCreate(
      kCFAllocatorDefault, rdx_present::kVideoCodecTypeAv1, static_cast<int32_t>(unit.sequence.width),
      static_cast<int32_t>(unit.sequence.height), (__bridge CFDictionaryRef)extensions, &format);
  CHECK(format_status == noErr && format);
  if (format_status != noErr || !format) {
    if (format) CFRelease(format);
    return false;
  }

  if (!VTIsHardwareDecodeSupported(rdx_present::kVideoCodecTypeAv1)) {
    CFRelease(format);
    return false;
  }
  NSDictionary* decoder = @{
    (__bridge NSString*)kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder: @YES,
  };
  NSDictionary* output = @{
    (__bridge NSString*)kCVPixelBufferPixelFormatTypeKey: @(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange),
    (__bridge NSString*)kCVPixelBufferMetalCompatibilityKey: @YES,
    (__bridge NSString*)kCVPixelBufferIOSurfacePropertiesKey: @{},
  };
  VTDecompressionSessionRef session = nullptr;
  const OSStatus status = VTDecompressionSessionCreate(kCFAllocatorDefault, format, (__bridge CFDictionaryRef)decoder,
                                                       (__bridge CFDictionaryRef)output, nullptr, &session);
  const bool supported = status == noErr && session;
  const bool unavailable = status == kVTCouldNotFindVideoDecoderErr && !session;
  CHECK(supported || unavailable);
  if (session) {
    VTDecompressionSessionInvalidate(session);
    CFRelease(session);
  }
  CFRelease(format);
  return supported;
}

// A presenter on a Mac with an AV1 decoder in hardware (the M3 and later) says so to the core, and decodes the AV1
// temporal units of an attempt that runs in it, as the Windows host sends them (av1-fixture.h: libaom's, in the wire's
// form). A Mac without one offers no AV1, and is not asked to decode it here. A new attempt's first frame must be a
// key frame, as in H.264.
void ThePresenterDecodesAv1FromTheCore() {
  Display display;
  Reports reports;
  const rdx_presenter_display interface = DisplayFor(display);
  rdx_presenter_sink* sink = nullptr;
  CHECK(rdx_presenter_sink_create(&interface, &OwnerClock, nullptr, &sink) == RDX_PRESENTER_OK);
  if (!sink) return;
  rdx_frame_sink core{};
  rdx_presenter_sink_frame_sink(sink, &core);
  const bool has_av1 = FixtureAv1DecodesInHardware();
  CHECK((core.decoders & RDX_FRAME_CODEC_BIT(RDX_FRAME_CODEC_H264)) != 0);
  CHECK(((core.decoders & RDX_FRAME_CODEC_BIT(RDX_FRAME_CODEC_AV1)) != 0) == has_av1);
  if (!has_av1) {
    std::printf("presenter library: no AV1 hardware session, 0 decoded reports\n");
    rdx_presenter_close(rdx_presenter_sink_presenter(sink));
    rdx_presenter_sink_destroy(sink);
    return;
  }
  const std::vector<AccessUnit> units = {{av1_fixture::kUnit0, true}, {av1_fixture::kUnit1, false},
                                         {av1_fixture::kUnit2, false}};
  const rdx_frame_reports core_reports = CoreReportsFor(reports);
  core.attached(core.sink, &core_reports);
  const int64_t base = OwnerClock();
  core.attempt_began(core.sink, 1);
  for (uint32_t i = 0; i < units.size(); ++i) {
    rdx_frame frame = CoreFrame(i + 1, units[i], base, RDX_FRAME_CODEC_AV1);
    core.frame(core.sink, &frame);
    CHECK(reports.Wait([&] { return reports.decoded.size() == i + 1 || !reports.failed.empty() || !reports.key_requests.empty(); }));
  }
  {
    std::lock_guard<std::mutex> guard(reports.mutex);
    CHECK(reports.decoded.size() == units.size() && reports.failed.empty() && reports.key_requests.empty());
    for (const Decoded& decoded : reports.decoded)
      CHECK(decoded.width == av1_fixture::kWidth && decoded.height == av1_fixture::kHeight);
  }

  core.attempt_ended(core.sink, 1, 0);
  core.attempt_began(core.sink, 2);
  rdx_frame frame = CoreFrame(1, units[1], base, RDX_FRAME_CODEC_AV1);
  core.frame(core.sink, &frame);
  CHECK(reports.Wait([&] { return !reports.key_requests.empty(); }));
  frame = CoreFrame(2, units[0], base, RDX_FRAME_CODEC_AV1);
  core.frame(core.sink, &frame);
  CHECK(reports.Wait([&] { return reports.decoded.size() == units.size() + 1 || !reports.failed.empty(); }));
  {
    std::lock_guard<std::mutex> guard(reports.mutex);
    CHECK(reports.key_requests.size() == 1 && reports.key_requests[0].reason == kRecoverStreamError);
    CHECK(reports.decoded.size() == units.size() + 1 && reports.failed.empty());
    std::printf("presenter library: AV1 hardware session, %zu decoded reports\n", reports.decoded.size());
  }
  rdx_presenter_close(rdx_presenter_sink_presenter(sink));
  rdx_presenter_sink_destroy(sink);
}

// The display's stamps start when the presenter is made, before the core attaches the sink: the first rate is told to the
// core as it attaches, a later attach (another session) hears it again, and a change goes on to whoever is attached.
void TheCoreIsToldTheDisplaysRefreshRateFromItsAttach() {
  Display display;
  const rdx_presenter_display interface = DisplayFor(display);
  rdx_presenter_sink* sink = nullptr;
  CHECK(rdx_presenter_sink_create(&interface, &OwnerClock, nullptr, &sink) == RDX_PRESENTER_OK);
  if (!sink) return;
  rdx_presenter* presenter = rdx_presenter_sink_presenter(sink);
  rdx_frame_sink core{};
  rdx_presenter_sink_frame_sink(sink, &core);

  rdx_presenter_display_refresh(presenter, 1000000, 1e6 / 60);
  Reports first;
  const rdx_frame_reports first_reports = CoreReportsFor(first);
  core.attached(core.sink, &first_reports);
  {
    std::lock_guard<std::mutex> guard(first.mutex);
    CHECK(first.refresh_hz == std::vector<uint32_t>{60});
  }
  rdx_presenter_display_refresh(presenter, 1000000, 1e6 / 120);
  rdx_presenter_display_refresh(presenter, 1000000, 1e6 / 120);
  {
    std::lock_guard<std::mutex> guard(first.mutex);
    CHECK(first.refresh_hz == (std::vector<uint32_t>{60, 120}));
  }

  Reports second;
  const rdx_frame_reports second_reports = CoreReportsFor(second);
  core.attached(core.sink, &second_reports);
  {
    std::lock_guard<std::mutex> guard(second.mutex);
    CHECK(second.refresh_hz == std::vector<uint32_t>{120});
  }

  // Before any rate is known there is nothing to tell: a core that attaches then hears of the first one when it comes.
  Display quiet_display;
  const rdx_presenter_display quiet_interface = DisplayFor(quiet_display);
  rdx_presenter_sink* quiet = nullptr;
  CHECK(rdx_presenter_sink_create(&quiet_interface, &OwnerClock, nullptr, &quiet) == RDX_PRESENTER_OK);
  if (quiet) {
    rdx_frame_sink quiet_core{};
    rdx_presenter_sink_frame_sink(quiet, &quiet_core);
    Reports unheard;
    const rdx_frame_reports unheard_reports = CoreReportsFor(unheard);
    quiet_core.attached(quiet_core.sink, &unheard_reports);
    {
      std::lock_guard<std::mutex> guard(unheard.mutex);
      CHECK(unheard.refresh_hz.empty());
    }
    rdx_presenter_display_refresh(rdx_presenter_sink_presenter(quiet), 1000000, 1e6 / 144);
    {
      std::lock_guard<std::mutex> guard(unheard.mutex);
      CHECK(unheard.refresh_hz == std::vector<uint32_t>{144});
    }
    rdx_presenter_sink_destroy(quiet);
  }
  rdx_presenter_sink_destroy(sink);
}

// A sink that refuses its own arguments releases the display it was given, as the presenter does.
void ARefusedSinkReleasesItsDisplay() {
  Display display;
  const rdx_presenter_display interface = DisplayFor(display);
  rdx_presenter_sink_events events{};
  events.struct_size = sizeof(events) - 1;
  rdx_presenter_sink* sink = nullptr;
  CHECK(rdx_presenter_sink_create(&interface, &OwnerClock, &events, &sink) == RDX_PRESENTER_INVALID_ARGUMENT);
  CHECK(sink == nullptr && display.released == 1 && display.attached == 0);
}

// ---- The scaling filter (docs/superpowers/specs/2026-10-07-quality-controls-design.md, section 7) ----

// The rule that picks the scaler and mipmap level across every filter and scale regime.
void TheAutoFilterSharpensFromOnePointOneFiveTimesTheLongEdge() {
  using rdx_present::ChooseMipLevel;
  using rdx_present::ChooseScaler;
  using rdx_present::Filter;
  using rdx_present::Scaler;
  // 1:1 is an exact copy for auto and bilinear, and 1:1 + RCAS for sharp.
  CHECK(ChooseScaler(Filter::kAuto, 1236, 800, 1236, 800) == Scaler::kNearest);
  CHECK(ChooseScaler(Filter::kBilinear, 1236, 800, 1236, 800) == Scaler::kNearest);
  CHECK(ChooseScaler(Filter::kSharp, 1236, 800, 1236, 800) == Scaler::kNearestRcas);
  // 1.15 times the frame's long edge (1236 * 1.15 = 1421.4) switches auto/sharp from Lanczos2 to EASU+RCAS.
  CHECK(ChooseScaler(Filter::kAuto, 1236, 800, 1421, 920) == Scaler::kLanczos2);
  CHECK(ChooseScaler(Filter::kAuto, 1236, 800, 1422, 920) == Scaler::kSharp);
  CHECK(ChooseScaler(Filter::kAuto, 100, 50, 115, 58) == Scaler::kSharp);  // exactly 1.15
  CHECK(ChooseScaler(Filter::kAuto, 1236, 800, 2472, 1600) == Scaler::kSharp);
  // The long edge decides, in a portrait frame as in a landscape one.
  CHECK(ChooseScaler(Filter::kAuto, 800, 1236, 920, 1422) == Scaler::kSharp);
  CHECK(ChooseScaler(Filter::kAuto, 800, 1236, 920, 1421) == Scaler::kLanczos2);
  // Downscales (including mixed-axis scales) use clamped Lanczos2 for auto, Lanczos2+RCAS for sharp, bilinear for bilinear.
  for (const auto& [fw, fh, tw, th] :
       std::initializer_list<std::array<uint32_t, 4>>{{2472, 1600, 1236, 800}, {3840, 2160, 1179, 663}, {1236, 800, 1800, 700}}) {
    CHECK(ChooseScaler(Filter::kAuto, fw, fh, tw, th) == Scaler::kLanczos2);
    CHECK(ChooseScaler(Filter::kSharp, fw, fh, tw, th) == Scaler::kLanczos2Rcas);
    CHECK(ChooseScaler(Filter::kBilinear, fw, fh, tw, th) == Scaler::kBilinear);
  }
  // Bilinear never sharpens; sharp adds RCAS on mild upscales (< 1.15x) and uses EASU+RCAS on >= 1.15x.
  CHECK(ChooseScaler(Filter::kBilinear, 1236, 800, 3000, 2000) == Scaler::kBilinear);
  CHECK(ChooseScaler(Filter::kSharp, 1236, 800, 1300, 840) == Scaler::kLanczos2Rcas);
  CHECK(ChooseScaler(Filter::kSharp, 1236, 800, 2472, 1600) == Scaler::kSharp);
  // Mipmap prefiltering activates only below 0.5x scale (matching WebGL2 picture.js).
  CHECK(ChooseMipLevel(1920, 1080, 1920, 1080) == 0);
  CHECK(ChooseMipLevel(1236, 800, 2472, 1600) == 0);
  CHECK(ChooseMipLevel(2472, 1600, 1236, 800) == 0);  // exact 0.5x
  CHECK(ChooseMipLevel(3840, 2160, 1179, 663) == 1);  // ~0.307x iPhone portrait
  CHECK(ChooseMipLevel(3840, 2160, 768, 432) == 2);   // 0.2x
  CHECK(ChooseMipLevel(0, 1080, 960, 540) == 0);
}

// ---- The drawable of a zoomed picture ----

// A phone's zoom lays the picture out far past its view: its drawable takes the decoded frame's detail and no more, in
// steps, and keeps the container's pixels at least; a picture that fits gets its own pixels as before.
void AZoomedPictureHasNoMorePixelsThanItsFrameInSteps() {
  using rdx_present::DrawableSize;
  using rdx_present::PixelSize;
  const auto same = [](PixelSize a, PixelSize b) { return a.width == b.width && a.height == b.height; };
  // Portrait, a 3024x1964 host fitted 1179 pixels wide in a 1179x2556 view.
  const PixelSize view{1179, 2556}, host{3024, 1964}, none{};
  const auto zoomed = [&](double zoom, PixelSize source, PixelSize current) {
    return DrawableSize({1179 * zoom, 1179 * 1964.0 / 3024 * zoom}, view, source, current);
  };
  CHECK(same(zoomed(1, host, none), {1179, 766}));
  CHECK(same(zoomed(1.1, host, none), {1402, 911}));
  CHECK(same(zoomed(1.15, host, none), {1402, 911}));  // the same step: no new drawable
  CHECK(same(zoomed(2, host, none), {2358, 1531}));
  CHECK(same(zoomed(3, host, none), {3024, 1964}));    // the frame's own pixels from here on
  CHECK(same(zoomed(4, host, none), {3024, 1964}));
  // A frame smaller than the view, or none decoded yet: the view's pixels at any zoom.
  CHECK(same(zoomed(4, {320, 240}, none), {1179, 766}));
  CHECK(same(zoomed(4, none, none), {1179, 766}));
  // An 8K host, landscape: no more than a 4K frame's pixels.
  CHECK(same(DrawableSize({2096 * 4, 1179 * 4}, {2556, 1179}, {7680, 4320}, none), {3840, 2160}));
  // Within a pixel of the drawable it has, it keeps it.
  CHECK(same(zoomed(4, host, {3024, 1965}), {3024, 1965}));
  CHECK(same(zoomed(4, host, {3024, 1962}), {3024, 1964}));
  // A layout that fits its view, or a container not sized yet, keeps the layout's own pixels.
  CHECK(same(DrawableSize({800.4, 600.6}, {1600, 1200}, host, {801, 600}), {800, 601}));
  CHECK(same(DrawableSize({4716, 3062.5}, none, host, none), {4716, 3063}));
}

// A zoomed picture's drawable follows the stream's size as frames of another size are decoded, with no new layout.
void AZoomedDrawableFollowsTheStreamsSize(const std::vector<AccessUnit>& small, const std::vector<AccessUnit>& large) {
  Display display;
  Reports reports;
  const rdx_presenter_display interface = DisplayFor(display);
  const rdx_presenter_callbacks callbacks = CallbacksFor(reports);
  rdx_presenter* presenter = nullptr;
  CHECK(rdx_presenter_create(&interface, &callbacks, &presenter) == RDX_PRESENTER_OK);
  if (!presenter) return;
  CALayer* container = (__bridge CALayer*)display.layer;
  CAMetalLayer* metal = (__bridge CAMetalLayer*)display.metal_layer;
  // 100x75 points at the display's scale 2, the picture laid out four times that.
  container.bounds = CGRectMake(0, 0, 100, 75);
  const rdx_presenter_layout zoomed{sizeof(rdx_presenter_layout), 1, 0, 0, 400, 300, 1, nullptr, 0};
  CHECK(rdx_presenter_set_layout(presenter, &zoomed) == RDX_PRESENTER_OK);
  CHECK(CGSizeEqualToSize(metal.drawableSize, CGSizeMake(200, 150)));  // nothing decoded: the container's pixels
  CHECK(rdx_presenter_attempt_begin(presenter) == RDX_PRESENTER_OK);
  const auto drawable = [&](CGSize size) {
    const CFAbsoluteTime until = CFAbsoluteTimeGetCurrent() + 10;
    while (!CGSizeEqualToSize(metal.drawableSize, size) && CFAbsoluteTimeGetCurrent() < until)
      CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.01, true);
    return CGSizeEqualToSize(metal.drawableSize, size);
  };
  uint32_t frame_id = 0;
  for (const AccessUnit& unit : small) CHECK(Submit(presenter, ++frame_id, unit) == RDX_PRESENTER_OK);
  CHECK(drawable(CGSizeMake(kWidth, kHeight)));
  for (const AccessUnit& unit : large) CHECK(Submit(presenter, ++frame_id, unit) == RDX_PRESENTER_OK);
  CHECK(reports.Wait([&] { return reports.decoded.size() == small.size() + large.size() || !reports.failed.empty(); }));
  CHECK(drawable(CGSizeMake(640, 480)));
  if (!CGSizeEqualToSize(metal.drawableSize, CGSizeMake(640, 480)))
    std::fprintf(stderr, "zoomed drawable %.0fx%.0f after the larger stream\n", metal.drawableSize.width, metal.drawableSize.height);
  rdx_presenter_destroy(presenter);
}

// The filter reaches the presenter through its own interface and through the frame sink's, and what neither knows is
// refused or read as auto as each interface says.
void TheFilterIsSetThroughBothInterfaces() {
  Display display;
  const rdx_presenter_display interface = DisplayFor(display);
  rdx_presenter_sink* sink = nullptr;
  CHECK(rdx_presenter_sink_create(&interface, &OwnerClock, nullptr, &sink) == RDX_PRESENTER_OK);
  if (!sink) return;
  rdx_presenter* presenter = rdx_presenter_sink_presenter(sink);
  CHECK(rdx_presenter_set_filter(presenter, RDX_PRESENTER_FILTER_AUTO) == RDX_PRESENTER_OK);
  CHECK(rdx_presenter_set_filter(presenter, RDX_PRESENTER_FILTER_BILINEAR) == RDX_PRESENTER_OK);
  CHECK(rdx_presenter_set_filter(presenter, RDX_PRESENTER_FILTER_SHARP) == RDX_PRESENTER_OK);
  CHECK(rdx_presenter_set_filter(presenter, RDX_PRESENTER_FILTER_SHARP + 1) == RDX_PRESENTER_INVALID_ARGUMENT);
  CHECK(rdx_presenter_set_filter(nullptr, RDX_PRESENTER_FILTER_AUTO) == RDX_PRESENTER_INVALID_ARGUMENT);
  rdx_frame_sink core{};
  rdx_presenter_sink_frame_sink(sink, &core);
  CHECK(core.set_filter != nullptr);
  if (core.set_filter) {
    // The sink's call returns nothing, and the presenter has no way to read the filter back: this only shows that every
    // number the core can send, a number nothing knows included, is taken without a failure or a fault.
    for (uint32_t filter : {uint32_t{RDX_FRAME_FILTER_SHARP}, uint32_t{RDX_FRAME_FILTER_BILINEAR}, uint32_t{RDX_FRAME_FILTER_AUTO}, 99u})
      core.set_filter(core.sink, filter);
  }
  rdx_presenter_sink_destroy(sink);
  CHECK(display.detached == 1 && display.released == 1);
}

// ---- The refresh rate a variable-refresh display is asked for (frame-rate-hint.h) ----

using rdx_present::FrameCadence;
using rdx_present::FrameRateState;

// Frames drawn at `fps` from `start_us` for `duration_us`; returns when the last one was drawn.
int64_t DrawAt(FrameCadence& cadence, int64_t start_us, double fps, int64_t duration_us) {
  int64_t last = start_us;
  for (int64_t frame = 0;; ++frame) {
    const int64_t at = start_us + std::llround(static_cast<double>(frame) * 1e6 / fps);
    if (at >= start_us + duration_us) return last;
    cadence.Drawn(at);
    last = at;
  }
}

// While frames arrive, the display is asked for its own maximum whatever the incoming rate, since latency to the glass is
// set by the refresh; the minimum stays 60 Hz.
void AStreamAsksForTheDisplaysMaximum() {
  struct Case {
    double fps, display_max_hz, preferred;
  };
  for (const Case& c : {Case{120, 120, 120}, Case{240, 120, 120}, Case{90, 120, 120}, Case{30, 120, 120}, Case{144, 144, 144}, Case{60, 144, 144}}) {
    FrameCadence cadence;
    const int64_t last = DrawAt(cadence, 1'000'000, c.fps, 1'000'000);
    const rdx_present::FrameRateHint hint = cadence.Hint(last + 1000, c.display_max_hz);
    CHECK(hint.state == FrameRateState::kAsking);
    CHECK(hint.minimum == 60 && hint.maximum == c.display_max_hz);
    if (std::fabs(hint.preferred - c.preferred) >= 1)
      std::fprintf(stderr, "%.0f fps on a %.0f Hz display asked for %.1f Hz\n", c.fps, c.display_max_hz, hint.preferred);
    CHECK(std::fabs(hint.preferred - c.preferred) < 1);
  }
}

// A stream that stops leaves the display free to slow down; its next frame wakes the link once, not once per frame.
void AStillStreamStopsAskingAndItsNextFrameWakesTheLinkOnce() {
  FrameCadence cadence;
  CHECK(cadence.Drawn(1'000'000));  // a new link sleeps until the first frame
  const int64_t last = DrawAt(cadence, 1'008'333, 120, 500'000);
  CHECK(cadence.Hint(last + rdx_present::kStillAfterUs - 1000, 120).state == FrameRateState::kAsking);
  CHECK(cadence.Hint(last + rdx_present::kStillAfterUs, 120).state == FrameRateState::kSleeping);
  const int64_t again = last + 2'000'000;
  CHECK(cadence.Drawn(again));
  CHECK(!cadence.Drawn(again + 8333));
  CHECK(!cadence.Drawn(again + 16667));
  CHECK(cadence.Hint(again + 17000, 120).state == FrameRateState::kAsking);
}

// The host re-encodes a still screen about once a second: those frames are no stream to raise the display's rate for.
void TheHostsRefreshOfAStillScreenNeverAsks() {
  FrameCadence cadence;
  for (int64_t at = 1'000'000; at < 6'000'000; at += 1'000'000) {
    cadence.Drawn(at);
    for (int64_t tick = at; tick < at + 1'000'000; tick += 8333)
      CHECK(cadence.Hint(tick, 120).state != FrameRateState::kAsking);
  }
}

// A display that cannot go above 60 Hz is never asked, and its frames stop waking the link until the display changes.
void AFixedRefreshDisplayIsNotAskedAndItsFramesStopWaking() {
  FrameCadence cadence;
  CHECK(cadence.Drawn(1'000'000));
  CHECK(cadence.Hint(1'000'100, 0).state == FrameRateState::kOff);
  int wakes = 0;
  for (int64_t at = 1'016'667; at < 2'000'000; at += 16'667) wakes += cadence.Drawn(at) ? 1 : 0;
  CHECK(wakes == 0);
  CHECK(cadence.Hint(2'000'000, 60).state == FrameRateState::kOff);
  cadence.DisplayChanged();
  CHECK(cadence.Drawn(2'016'667));
  CHECK(cadence.Hint(2'017'000, 120).state == FrameRateState::kAsking);
}

// The viewer's frame-rate cap lowers what a variable-refresh display is asked for: with a 60 fps cap a 120 Hz panel is
// asked for 60, never its 120, and without one (0) for its maximum. The shell sets the cap through the presenter
// (rdx_presenter_set_frame_rate_cap); the platform part reads it from the layer stack's Metal layer, the one the presenter
// attaches, as it asks.
void TheFrameRateCapLowersWhatTheDisplayIsAskedFor() {
  Display display;
  const rdx_presenter_display interface = DisplayFor(display);
  rdx_presenter_sink* sink = nullptr;
  CHECK(rdx_presenter_sink_create(&interface, &OwnerClock, nullptr, &sink) == RDX_PRESENTER_OK);
  if (!sink) return;
  rdx_presenter* presenter = rdx_presenter_sink_presenter(sink);
  RDXMetalLayer* metal = (__bridge RDXMetalLayer*)display.metal_layer;
  CHECK([metal isKindOfClass:[RDXMetalLayer class]]);
  // What a stream at 120 fps on a 120 Hz panel asks for, with the cap the attached layer holds now.
  const auto asked = [&] {
    FrameCadence cadence;
    const int64_t last = DrawAt(cadence, 1'000'000, 120, 1'000'000);
    return cadence.Hint(last + 1000, 120, metal.frameRateCap);
  };
  struct Case {
    uint32_t cap;
    float minimum, preferred, maximum;
  };
  CHECK(metal.frameRateCap == 0);
  for (const Case& c : {Case{0, 60, 120, 120}, Case{60, 60, 60, 60}, Case{30, 30, 30, 30}, Case{90, 60, 90, 90},
                        Case{240, 60, 120, 120}, Case{0, 60, 120, 120}}) {
    CHECK(rdx_presenter_set_frame_rate_cap(presenter, c.cap) == RDX_PRESENTER_OK);
    const rdx_present::FrameRateHint hint = asked();
    if (hint.state != FrameRateState::kAsking || hint.minimum != c.minimum || hint.preferred != c.preferred ||
        hint.maximum != c.maximum)
      std::fprintf(stderr, "a %u fps cap on a 120 Hz panel asked for %.0f..%.0f, preferring %.0f\n", c.cap, hint.minimum,
                   hint.maximum, hint.preferred);
    CHECK(hint.state == FrameRateState::kAsking);
    CHECK(hint.minimum == c.minimum && hint.preferred == c.preferred && hint.maximum == c.maximum);
  }
  // A cap does not make a fixed-refresh display one to ask.
  CHECK(rdx_presenter_set_frame_rate_cap(presenter, 60) == RDX_PRESENTER_OK);
  FrameCadence fixed;
  CHECK(fixed.Hint(DrawAt(fixed, 1'000'000, 60, 1'000'000) + 1000, 0, metal.frameRateCap).state == FrameRateState::kOff);
  CHECK(rdx_presenter_set_frame_rate_cap(nullptr, 60) == RDX_PRESENTER_INVALID_ARGUMENT);
  rdx_presenter_sink_destroy(sink);
}

// HarmonicRefreshHz applies +/-3 Hz hysteresis around ProMotion steps and FrameCadence enforces a dwell window so
// 60 fps streams with arrival jitter stay locked at 60 Hz instead of oscillating 60 <-> 80 Hz.
void HarmonicRefreshHasHysteresisAndDwell() {
  using rdx_present::HarmonicRefreshHz;
  // Cold start (current_hz == 0): 60 +/- 3 Hz picks 60 Hz; > 63 Hz picks 80 Hz.
  CHECK(HarmonicRefreshHz(24.0, 120.0) == 24.0);
  CHECK(HarmonicRefreshHz(30.0, 120.0) == 30.0);
  CHECK(HarmonicRefreshHz(60.0, 120.0) == 60.0);
  CHECK(HarmonicRefreshHz(62.5, 120.0) == 60.0);
  CHECK(HarmonicRefreshHz(63.0, 120.0) == 60.0);
  CHECK(HarmonicRefreshHz(63.1, 120.0) == 80.0);
  CHECK(HarmonicRefreshHz(120.0, 120.0) == 120.0);
  // Holding 60 Hz: stays at 60 across 57..63 Hz; steps up past 63 Hz and down only inside 48 Hz.
  CHECK(HarmonicRefreshHz(62.9, 120.0, 60.0) == 60.0);
  CHECK(HarmonicRefreshHz(63.0, 120.0, 60.0) == 60.0);
  CHECK(HarmonicRefreshHz(63.1, 120.0, 60.0) == 80.0);
  CHECK(HarmonicRefreshHz(57.0, 120.0, 60.0) == 60.0);
  CHECK(HarmonicRefreshHz(50.0, 120.0, 60.0) == 60.0);
  CHECK(HarmonicRefreshHz(48.0, 120.0, 60.0) == 48.0);
  // Holding 80 Hz: deadband above 61 Hz prevents oscillating back to 60; steady 60.0 fps steps down cleanly.
  CHECK(HarmonicRefreshHz(62.5, 120.0, 80.0) == 80.0);
  CHECK(HarmonicRefreshHz(61.5, 120.0, 80.0) == 80.0);
  CHECK(HarmonicRefreshHz(60.0, 120.0, 80.0) == 60.0);
  CHECK(HarmonicRefreshHz(83.0, 120.0, 80.0) == 80.0);
  CHECK(HarmonicRefreshHz(83.1, 120.0, 80.0) == 120.0);

  // Dwell window in FrameCadence: start steady at 60 fps -> latches 60 Hz immediately.
  FrameCadence cadence;
  int64_t t = DrawAt(cadence, 1'000'000, 60, 600'000);
  rdx_present::FrameRateHint hint = cadence.Hint(t + 1000, 120.0, 0, true);
  CHECK(hint.state == FrameRateState::kAsking && hint.maximum == 60.0f);

  // A brief burst (~75 fps for 200 ms, shorter than kHarmonicDwellUs) must not flip out of 60 Hz.
  t = DrawAt(cadence, t + 13'333, 75, 200'000);
  CHECK(cadence.Hint(t + 1000, 120.0, 0, true).maximum == 60.0f);
  // Return to 60 fps for 600 ms -> dwell resets, stays locked at 60 Hz.
  t = DrawAt(cadence, t + 16'667, 60, 600'000);
  CHECK(cadence.Hint(t + 1000, 120.0, 0, true).maximum == 60.0f);

  // Sustained 120 fps for longer than measurement window + kHarmonicDwellUs -> steps up to 120 Hz.
  for (int step = 0; step < 12; ++step) {
    t = DrawAt(cadence, t + 8'333, 120, 100'000);
    hint = cadence.Hint(t + 1000, 120.0, 0, true);
  }
  CHECK(hint.state == FrameRateState::kAsking && hint.maximum == 120.0f);

  // Sustained drop back to 60 fps -> steps down from 120 Hz to 60 Hz after dwell.
  for (int step = 0; step < 14; ++step) {
    t = DrawAt(cadence, t + 16'667, 60, 100'000);
    hint = cadence.Hint(t + 1000, 120.0, 0, true);
  }
  CHECK(hint.state == FrameRateState::kAsking && hint.maximum == 60.0f);
}

// Adaptive bounded depth-2 FIFO absorbs 2-frame jitter bursts without skipping, caps overflow at depth 2,
// preserves cushion while jitter is high, and trims back to depth 1 after sustained calm arrival cadence.
void AdaptivePresentQueueAbsorbsJitterAndTrimsOnCalmCadence() {
  using rdx_present::PresentQueue;
  PresentQueue<uint32_t> queue;
  std::vector<uint32_t> dropped, trimmed;
  uint32_t out = 0;

  // Jitter burst: F1 and F2 arrive before vsync 1, then a gap before F3 -> drains F1, F2, F3 with zero drops.
  queue.Put(1, 24'000, dropped);
  queue.Put(2, 32'000, dropped);
  CHECK(dropped.empty() && queue.size() == 2);
  CHECK(queue.PopPaced(out, trimmed) && out == 1 && trimmed.empty() && queue.size() == 1);
  CHECK(queue.PopPaced(out, trimmed) && out == 2 && trimmed.empty() && queue.empty());
  queue.Put(3, 58'000, dropped);
  CHECK(queue.PopPaced(out, trimmed) && out == 3 && trimmed.empty() && queue.empty());

  // Overflow past depth 2 drops oldest to bound added latency to one vsync.
  queue.Put(10, 100'000, dropped);
  queue.Put(11, 101'000, dropped);
  queue.Put(12, 102'000, dropped);
  CHECK(dropped == std::vector<uint32_t>{10} && queue.size() == 2);
  dropped.clear();
  CHECK(queue.PopPaced(out, trimmed) && out == 11);
  CHECK(queue.PopPaced(out, trimmed) && out == 12);
  CHECK(queue.empty());

  // Jittery stream holding depth 2 keeps its cushion while jitter stays in the moderate 6-20 ms band.
  queue.Clear(dropped);
  int64_t now = 1'000'000;
  uint32_t seq = 100;
  queue.Put(seq++, now, dropped);
  now += 10'000;
  queue.Put(seq++, now, dropped);
  for (int i = 0; i < 30; ++i) {
    CHECK(queue.PopPaced(out, trimmed));
    CHECK(trimmed.empty());
    now += (i % 2 == 0) ? 24'000 : 9'000;  // +/-7.5 ms alternating arrival jitter
    queue.Put(seq++, now, dropped);
    CHECK(dropped.empty() && queue.size() == 2);
  }

  // Once arrival intervals settle to steady 16.67 ms (jitter < 6 ms), calm ticks trim cushion back to depth 1
  // before the 60-tick max-hold cap is reached.
  bool did_trim = false;
  int calm_pop = -1;
  for (int i = 0; i < 80; ++i) {
    trimmed.clear();
    CHECK(queue.PopPaced(out, trimmed));
    if (!trimmed.empty()) {
      did_trim = true;
      calm_pop = i;
      CHECK(trimmed.size() == 1 && queue.empty());
      break;
    }
    now += 16'667;
    queue.Put(seq++, now, dropped);
    CHECK(dropped.empty());
  }
  CHECK(did_trim && calm_pop >= 20 && calm_pop < 30);

  // Non-paced ReplaceAll / PopLatest drops older waiting entries immediately.
  queue.Clear(dropped);
  dropped.clear();
  queue.ReplaceAll(1, dropped);
  queue.ReplaceAll(2, dropped);
  CHECK(dropped == std::vector<uint32_t>{1} && queue.size() == 1);
  dropped.clear();
  CHECK(queue.PopLatest(out, dropped) && out == 2 && dropped.empty() && queue.empty());
}

// Interactive PopPaced immediately selects the newest decoded frame and drops the older frame;
// sustained moderate 6-20 ms jitter drains after 60 held ticks instead of staying pinned at depth 2,
// and dropping to depth <= 1 resets the hold counter.
void PresentQueueInteractiveAndMaxHoldTicks() {
  using rdx_present::PresentQueue;
  PresentQueue<uint32_t> queue;
  std::vector<uint32_t> dropped, trimmed;
  uint32_t out = 0;

  // Interactive mode drains straight to latest-frame-wins while non-interactive holds the depth-2 cushion.
  queue.Put(1, 1'000'000, dropped);
  queue.Put(2, 1'010'000, dropped);
  CHECK(dropped.empty() && queue.size() == 2);
  CHECK(queue.PopPaced(out, 1'012'000, trimmed, false) && out == 1 && trimmed.empty() && queue.size() == 1);
  queue.Put(3, 1'022'000, dropped);
  CHECK(dropped.empty() && queue.size() == 2);
  CHECK(queue.PopPaced(out, 1'023'000, trimmed, true) && out == 3 && trimmed == std::vector<uint32_t>{2} && queue.empty());

  // Moderate 6-20 ms jitter pins calm_ticks_ at 0, so the max-hold cap must drain on the kPresentMaxHoldTicks-th depth-2 tick.
  static_assert(rdx_present::kPresentMaxHoldTicks == 60, "max hold cap matches Web PRESENT_MAX_HOLD_TICKS");
  queue.Clear(dropped);
  dropped.clear();
  trimmed.clear();
  int64_t now = 2'000'000;
  uint32_t seq = 1;
  queue.Put(seq++, now, dropped);
  now += 10'000;
  queue.Put(seq++, now, dropped);
  for (uint32_t tick = 0; tick < rdx_present::kPresentMaxHoldTicks - 1; ++tick) {
    trimmed.clear();
    CHECK(queue.PopPaced(out, now + 1'000, trimmed, false));
    CHECK(out == tick + 1 && trimmed.empty() && queue.size() == 1);
    now += (tick % 2 == 0) ? 24'000 : 9'000;  // ~15 ms jitter: inside [6 ms, 20 ms]
    queue.Put(seq++, now, dropped);
    CHECK(dropped.empty() && queue.size() == 2);
  }
  CHECK(queue.jitter_us() >= rdx_present::kPresentJitterCalmUs && queue.jitter_us() <= rdx_present::kPresentJitterHighUs);
  trimmed.clear();
  CHECK(queue.PopPaced(out, now + 1'000, trimmed, false));
  CHECK(out == seq - 1 && trimmed == std::vector<uint32_t>{seq - 2} && queue.empty());

  // Dropping to depth <= 1 resets held_ticks_ so a later depth-2 burst gets a fresh 60-tick budget.
  now += 24'000;
  queue.Put(seq++, now, dropped);
  now += 9'000;
  queue.Put(seq++, now, dropped);
  for (int tick = 0; tick < 40; ++tick) {
    trimmed.clear();
    CHECK(queue.PopPaced(out, now + 1'000, trimmed, false) && trimmed.empty() && queue.size() == 1);
    now += (tick % 2 == 0) ? 24'000 : 9'000;
    queue.Put(seq++, now, dropped);
  }
  // Drain depth 2 -> 1 -> 0 (queue size <= 1 resets held_ticks_).
  trimmed.clear();
  CHECK(queue.PopPaced(out, now + 1'000, trimmed, false) && trimmed.empty() && queue.size() == 1);
  CHECK(queue.PopPaced(out, now + 17'000, trimmed, false) && trimmed.empty() && queue.empty());

  // New depth-2 run under moderate jitter must survive 59 ticks and drain on tick 60.
  now += 24'000;
  queue.Put(seq++, now, dropped);
  now += 9'000;
  queue.Put(seq++, now, dropped);
  for (uint32_t tick = 0; tick < rdx_present::kPresentMaxHoldTicks - 1; ++tick) {
    trimmed.clear();
    CHECK(queue.PopPaced(out, now + 1'000, trimmed, false) && trimmed.empty() && queue.size() == 1);
    now += (tick % 2 == 0) ? 24'000 : 9'000;
    queue.Put(seq++, now, dropped);
  }
  trimmed.clear();
  CHECK(queue.PopPaced(out, now + 1'000, trimmed, false));
  CHECK(out == seq - 1 && trimmed == std::vector<uint32_t>{seq - 2} && queue.empty());
}

// rdx_presenter_note_input accepts NULL and switches a display-link-paced presenter from holding a depth-2 cushion
// to latest-frame-wins on the next refresh, trimming the older queued frame instead of holding it.
void NoteInputSwitchesPacedPresenterToLatestFrameWins(const std::vector<AccessUnit>& units) {
  rdx_presenter_note_input(nullptr);
  Display display;
  Reports reports;
  const rdx_presenter_display interface = DisplayFor(display);
  const rdx_presenter_callbacks callbacks = CallbacksFor(reports);
  rdx_presenter* presenter = nullptr;
  CHECK(rdx_presenter_create(&interface, &callbacks, &presenter) == RDX_PRESENTER_OK);
  if (!presenter) return;
  RDXMetalLayer* metal = (__bridge RDXMetalLayer*)display.metal_layer;
  CHECK([metal isKindOfClass:[RDXMetalLayer class]]);
  metal.displayLinkPaced = YES;
  const rdx_presenter_layout visible{sizeof(rdx_presenter_layout), 1, 0, 0, 100, 75, 1, nullptr, 0};
  CHECK(rdx_presenter_set_layout(presenter, &visible) == RDX_PRESENTER_OK);

  const auto drain_journal = [&](std::vector<rdx_presenter_journal_entry>& out) {
    std::vector<rdx_presenter_journal_entry> batch(RDX_PRESENTER_JOURNAL_ENTRIES);
    size_t count = 0;
    if (rdx_presenter_journal_take(presenter, batch.data(), batch.size(), &count) == RDX_PRESENTER_OK)
      out.insert(out.end(), batch.begin(), batch.begin() + static_cast<ptrdiff_t>(count));
  };

  // Warm the VideoToolbox session on attempt 1, then queue frames 2 and 3; note_input before the display
  // refresh must drain straight to frame 3 and skip frame 2.
  CHECK(rdx_presenter_attempt_begin(presenter) == RDX_PRESENTER_OK);
  CHECK(Submit(presenter, 1, units[0]) == RDX_PRESENTER_OK);
  CHECK(reports.Wait([&] { return reports.decoded.size() == 1; }));
  rdx_presenter_display_refresh(presenter, OwnerClock(), 1e6 / 60);
  CHECK(Eventually([&] { return !metal.hasPendingFrames; }));

  CHECK(Submit(presenter, 2, units[1]) == RDX_PRESENTER_OK);
  CHECK(Submit(presenter, 3, units[2]) == RDX_PRESENTER_OK);
  CHECK(reports.Wait([&] { return reports.decoded.size() == 3; }));
  CHECK(metal.hasPendingFrames);
  rdx_presenter_note_input(presenter);
  rdx_presenter_display_refresh(presenter, OwnerClock(), 1e6 / 60);
  CHECK(Eventually([&] { return !metal.hasPendingFrames; }));

  std::vector<rdx_presenter_journal_entry> taken;
  CHECK(Eventually([&] {
    drain_journal(taken);
    return std::any_of(taken.begin(), taken.end(), [](const rdx_presenter_journal_entry& e) { return e.frame_id == 2; });
  }));
  const auto f2 = std::find_if(taken.begin(), taken.end(), [](const rdx_presenter_journal_entry& e) { return e.frame_id == 2; });
  CHECK(f2 != taken.end() && std::isnan(f2->render_ms));

  // Verify the non-interactive control on a new attempt (beginAttempt resets _lastInputUs):
  // warming with frame 10, queueing fresh frames 11 and 12 without note_input, a single display refresh
  // pops frame 11 for rendering and keeps frame 12 pending.
  CHECK(rdx_presenter_attempt_begin(presenter) == RDX_PRESENTER_OK);
  CHECK(Submit(presenter, 10, units[0]) == RDX_PRESENTER_OK);
  CHECK(reports.Wait([&] { return reports.decoded.size() == 4; }));
  rdx_presenter_display_refresh(presenter, OwnerClock(), 1e6 / 60);
  CHECK(Eventually([&] { return !metal.hasPendingFrames; }));

  CHECK(Submit(presenter, 11, units[1]) == RDX_PRESENTER_OK);
  CHECK(Submit(presenter, 12, units[2]) == RDX_PRESENTER_OK);
  CHECK(reports.Wait([&] { return reports.decoded.size() == 6; }));
  CHECK(metal.hasPendingFrames);
  rdx_presenter_display_refresh(presenter, OwnerClock(), 1e6 / 60);
  // Wait for frame 11 to settle in the journal (rendered, not skipped) while frame 12 remains queued.
  taken.clear();
  CHECK(Eventually([&] {
    drain_journal(taken);
    return std::any_of(taken.begin(), taken.end(), [](const rdx_presenter_journal_entry& e) { return e.frame_id == 11; });
  }));
  const auto f11 = std::find_if(taken.begin(), taken.end(), [](const rdx_presenter_journal_entry& e) { return e.frame_id == 11; });
  CHECK(f11 != taken.end() && !std::isnan(f11->render_ms));
  CHECK(metal.hasPendingFrames);
  rdx_presenter_display_refresh(presenter, OwnerClock(), 1e6 / 60);
  CHECK(Eventually([&] { return !metal.hasPendingFrames; }));

  rdx_presenter_close(presenter);
  rdx_presenter_note_input(presenter);  // safe after close
  rdx_presenter_destroy(presenter);
}

// Av1PixelFormat maps AV1 sequence header subsampling and bit depth into openSessionWithChroma:bitDepth:.
void Av1PixelFormatMapsChromaAndBitDepth() {
  rdx_av1::SequenceHeader s{};
  // Default 8-bit 4:2:0
  auto spec = rdx_present::Av1PixelFormat(s);
  CHECK(spec.chroma == 1 && spec.bit_depth == 8);
  // 10-bit 4:2:0 (Profile 0 high_bitdepth)
  s.high_bitdepth = true;
  spec = rdx_present::Av1PixelFormat(s);
  CHECK(spec.chroma == 1 && spec.bit_depth == 10);
  // 10-bit 4:4:4 (Profile 1)
  s.subsampling_x = false;
  s.subsampling_y = false;
  spec = rdx_present::Av1PixelFormat(s);
  CHECK(spec.chroma == 3 && spec.bit_depth == 10);
  // 8-bit 4:4:4
  s.high_bitdepth = false;
  spec = rdx_present::Av1PixelFormat(s);
  CHECK(spec.chroma == 3 && spec.bit_depth == 8);
  // 12-bit 4:4:4 (Profile 2)
  s.high_bitdepth = true;
  s.twelve_bit = true;
  spec = rdx_present::Av1PixelFormat(s);
  CHECK(spec.chroma == 3 && spec.bit_depth == 12);
  // Monochrome stays single-plane-compatible 4:2:0 chroma idc (never 4:4:4)
  s.monochrome = true;
  spec = rdx_present::Av1PixelFormat(s);
  CHECK(spec.chroma == 1 && spec.bit_depth == 12);
}

// ---- Drawing with the filter: the layer stack into a texture of this test's own ----

struct Grey {
  uint32_t width = 0, height = 0;
  std::vector<uint8_t> pixels;  // 8-bit grey, rows top to bottom
};

// The frame a host sends: the luma of `grey` in video range with the same chroma everywhere (neutral by default, so the
// shader's output is the grey again).
CVPixelBufferRef Nv12Of(const Grey& grey, uint8_t cb = 128, uint8_t cr = 128) {
  CVPixelBufferRef picture = nullptr;
  NSDictionary* attributes = @{
    (__bridge NSString*)kCVPixelBufferIOSurfacePropertiesKey: @{},
    (__bridge NSString*)kCVPixelBufferMetalCompatibilityKey: @YES,
  };
  if (CVPixelBufferCreate(kCFAllocatorDefault, grey.width, grey.height, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                          (__bridge CFDictionaryRef)attributes, &picture) != kCVReturnSuccess)
    return nullptr;
  CVPixelBufferLockBaseAddress(picture, 0);
  uint8_t* luma = static_cast<uint8_t*>(CVPixelBufferGetBaseAddressOfPlane(picture, 0));
  const size_t luma_stride = CVPixelBufferGetBytesPerRowOfPlane(picture, 0);
  for (uint32_t y = 0; y < grey.height; ++y)
    for (uint32_t x = 0; x < grey.width; ++x)
      luma[y * luma_stride + x] = static_cast<uint8_t>(std::lround(16 + grey.pixels[y * grey.width + x] * 219.0 / 255.0));
  uint8_t* chroma = static_cast<uint8_t*>(CVPixelBufferGetBaseAddressOfPlane(picture, 1));
  const size_t chroma_stride = CVPixelBufferGetBytesPerRowOfPlane(picture, 1);
  for (size_t y = 0; y < CVPixelBufferGetHeightOfPlane(picture, 1); ++y)
    for (size_t x = 0; x < CVPixelBufferGetWidthOfPlane(picture, 1); ++x) {
      chroma[y * chroma_stride + x * 2] = cb;
      chroma[y * chroma_stride + x * 2 + 1] = cr;
    }
  CVPixelBufferUnlockBaseAddress(picture, 0);
  return picture;
}

// One draw of `frame` into a `width` x `height` target. `grey` receives the green channel and `bgra` all four when they
// are not null; `gpu_ms` the time the GPU took for the command buffer when that is not null.
bool Draw(RDXLayerStack* stack, CVPixelBufferRef frame, uint32_t width, uint32_t height, Grey* grey, double* gpu_ms,
          std::vector<uint8_t>* bgra = nullptr) {
  id<MTLDevice> device = stack.layer.device;
  MTLTextureDescriptor* description = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatBGRA8Unorm
                                                                                         width:width height:height mipmapped:NO];
  description.usage = MTLTextureUsageRenderTarget | MTLTextureUsageShaderRead;
  description.storageMode = MTLStorageModePrivate;
  id<MTLTexture> target = [device newTextureWithDescriptor:description];
  id<MTLCommandBuffer> commands = [stack encode:frame into:target];
  if (!commands) return false;
  id<MTLBuffer> bytes = nil;
  if (grey || bgra) {
    bytes = [device newBufferWithLength:size_t{width} * height * 4 options:MTLResourceStorageModeShared];
    id<MTLBlitCommandEncoder> blit = [commands blitCommandEncoder];
    [blit copyFromTexture:target sourceSlice:0 sourceLevel:0 sourceOrigin:MTLOriginMake(0, 0, 0)
               sourceSize:MTLSizeMake(width, height, 1) toBuffer:bytes destinationOffset:0
        destinationBytesPerRow:size_t{width} * 4 destinationBytesPerImage:size_t{width} * height * 4];
    [blit endEncoding];
  }
  [commands commit];
  [commands waitUntilCompleted];
  if (commands.status != MTLCommandBufferStatusCompleted) return false;
  if (gpu_ms) *gpu_ms = (commands.GPUEndTime - commands.GPUStartTime) * 1000.0;
  const uint8_t* source = static_cast<const uint8_t*>(bytes.contents);
  if (grey) {
    grey->width = width;
    grey->height = height;
    grey->pixels.resize(size_t{width} * height);
    for (size_t i = 0; i < grey->pixels.size(); ++i) grey->pixels[i] = source[i * 4 + 1];  // BGRA: the green channel
  }
  if (bgra) bgra->assign(source, source + size_t{width} * height * 4);
  return true;
}

double Psnr(const Grey& a, const Grey& b) {
  if (a.width != b.width || a.height != b.height || a.pixels.empty()) return NAN;
  double sum = 0;
  for (size_t i = 0; i < a.pixels.size(); ++i) {
    const double difference = static_cast<double>(a.pixels[i]) - b.pixels[i];
    sum += difference * difference;
  }
  const double mse = sum / static_cast<double>(a.pixels.size());
  return mse == 0 ? INFINITY : 10 * std::log10(255.0 * 255.0 / mse);
}

// The fixture of scripts/native/video_pattern.m, content text (static_text_v1): a grey page, two panels (black on white,
// white on black) of the ten rows of "Abc 012345 Il1 O0" in the system and monospaced fonts at 10 to 20 points, each
// with its 8-point grid and ruler, and the footer line. Drawn with Core Text at `scale` device pixels per point, and
// with lines one point wide at every scale so that the picture is the same picture at 1x and at 2x; the footer's
// animation is left out. The 2x render is what the host's own display shows, the 1x render what a smaller capture of
// it sends.
Grey TextPattern(uint32_t width_points, uint32_t height_points, uint32_t scale) {
  Grey grey;
  grey.width = width_points * scale;
  grey.height = height_points * scale;
  grey.pixels.assign(size_t{grey.width} * grey.height, 0);
  CGColorSpaceRef space = CGColorSpaceCreateWithName(kCGColorSpaceGenericGrayGamma2_2);
  CGContextRef context = CGBitmapContextCreate(grey.pixels.data(), grey.width, grey.height, 8, grey.width, space, kCGImageAlphaNone);
  CGColorSpaceRelease(space);
  CGContextTranslateCTM(context, 0, grey.height);
  CGContextScaleCTM(context, scale, -static_cast<CGFloat>(scale));  // points, y down
  CGContextSetTextMatrix(context, CGAffineTransformMakeScale(1, -1));
  const auto fill = [&](double level, CGRect rect) {
    CGContextSetGrayFillColor(context, level, 1);
    CGContextFillRect(context, rect);
  };
  const auto text = [&](const char* string, bool monospaced, double size, double x, double y, double level) {
    id font = CFBridgingRelease(CTFontCreateUIFontForLanguage(monospaced ? kCTFontUIFontUserFixedPitch : kCTFontUIFontSystem, size, nullptr));
    NSDictionary* attributes = @{(__bridge NSString*)kCTFontAttributeName: font,
                                 (__bridge NSString*)kCTForegroundColorFromContextAttributeName: @YES};
    id line = CFBridgingRelease(CTLineCreateWithAttributedString(
        (__bridge CFAttributedStringRef)[[NSAttributedString alloc] initWithString:@(string) attributes:attributes]));
    CGContextSetGrayFillColor(context, level, 1);
    CGContextSetTextPosition(context, x, y + CTFontGetAscent((__bridge CTFontRef)font));
    CTLineDraw((__bridge CTLineRef)line, context);
  };
  fill(0.5, CGRectMake(0, 0, width_points, height_points));
  text("RDX text fixture v1", false, 18, 16, 12, 0);
  const double panel_width = std::floor((width_points - 48.0) / 2);
  const double sizes[] = {10, 12, 14, 16, 20};
  for (int theme = 0; theme < 2; ++theme) {
    const double x = 16 + theme * (panel_width + 16);
    const double foreground = theme == 0 ? 0 : 1;
    fill(theme == 0 ? 1 : 0, CGRectMake(x, 48, panel_width, height_points - 120.0));
    for (int row = 0; row < 10; ++row) {
      const double y = 64 + row * 32;
      text(row % 2 == 0 ? "S" : "M", true, 10, x + 12, y + 4, foreground);
      text("Abc 012345 Il1 O0", row % 2 != 0, sizes[row / 2], x + 60, y, foreground);
    }
    text("8 pt grid, 1 pt lines", false, 12, x + 12, 400, foreground);
    CGContextSetShouldAntialias(context, false);
    for (int line = 0; line <= 16; ++line) fill(foreground, CGRectMake(x + 12 + line * 8, 424, 1, 65));
    for (int line = 0; line <= 8; ++line) fill(foreground, CGRectMake(x + 12, 424 + line * 8, 129, 1));
    for (int stripe = 0; stripe < 128; stripe += 2) fill(foreground, CGRectMake(x + 12 + stripe, 504, 1, 16));
    CGContextSetShouldAntialias(context, true);
    text("128 point ruler", false, 12, x + 12, 528, foreground);
  }
  text("Tick 0000 | S system, M monospace | Escape closes", true, 14, 16, height_points - 60.0, 0);
  CGContextRelease(context);
  return grey;
}

// A vertical step edge, `low` on the left and `high` on the right.
Grey StepEdge(uint32_t width, uint32_t height, uint8_t low, uint8_t high) {
  Grey grey;
  grey.width = width;
  grey.height = height;
  grey.pixels.resize(size_t{width} * height);
  for (uint32_t y = 0; y < height; ++y)
    for (uint32_t x = 0; x < width; ++x) grey.pixels[y * width + x] = x < width / 2 ? low : high;
  return grey;
}

// A layer stack as the Electron addon's tee makes one: nothing has set a filter.
RDXLayerStack* FreshStack() {
  NSString* error = nil;
  RDXLayerStack* stack = [[RDXLayerStack alloc] initWithScale:2 error:&error];
  if (!stack) std::fprintf(stderr, "no layer stack: %s\n", error.UTF8String);
  return stack;
}

RDXLayerStack* StackWith(rdx_present::Filter filter) {
  RDXLayerStack* stack = FreshStack();
  [stack setFilter:filter];
  return stack;
}

// The largest step between neighbouring pixels of the middle row: how steep the edge the filter drew is.
int SteepestStep(const Grey& grey) {
  int steepest = 0;
  const size_t row = size_t{grey.height / 2} * grey.width;
  for (uint32_t x = 1; x < grey.width; ++x) steepest = std::max(steepest, std::abs(grey.pixels[row + x] - grey.pixels[row + x - 1]));
  return steepest;
}

void ASharpEdgeIsSteeperThanABilinearOneAndFlatAreasStayFlat() {
  constexpr uint8_t kLow = 40, kHigh = 215;
  constexpr uint32_t kSourceWidth = 64, kSourceHeight = 32, kRatio = 3;
  const Grey source = StepEdge(kSourceWidth, kSourceHeight, kLow, kHigh);
  CVPixelBufferRef frame = Nv12Of(source);
  CHECK(frame != nullptr);
  if (!frame) return;
  Grey bilinear, sharp;
  CHECK(Draw(StackWith(rdx_present::Filter::kBilinear), frame, kSourceWidth * kRatio, kSourceHeight * kRatio, &bilinear, nullptr));
  CHECK(Draw(StackWith(rdx_present::Filter::kSharp), frame, kSourceWidth * kRatio, kSourceHeight * kRatio, &sharp, nullptr));
  CVPixelBufferRelease(frame);
  CHECK(!bilinear.pixels.empty() && !sharp.pixels.empty());
  if (bilinear.pixels.empty() || sharp.pixels.empty()) return;
  CHECK(SteepestStep(bilinear) > 0);
  CHECK(SteepestStep(sharp) > SteepestStep(bilinear));
  // Away from the edge nothing is added: the grey the frame holds comes out within the video range's rounding.
  const size_t row = size_t{sharp.height / 2} * sharp.width;
  CHECK(std::abs(sharp.pixels[row + 4] - kLow) <= 2);
  CHECK(std::abs(sharp.pixels[row + sharp.width - 5] - kHigh) <= 2);
}

// The sharp pass scales luma and carries the frame's chroma to the output: a flat colour comes out as bilinear draws it.
void TheSharpPassKeepsTheFramesColour() {
  Grey flat;
  flat.width = 64;
  flat.height = 32;
  flat.pixels.assign(size_t{64} * 32, 120);
  CVPixelBufferRef frame = Nv12Of(flat, 90, 200);
  CHECK(frame != nullptr);
  if (!frame) return;
  std::vector<uint8_t> bilinear, sharp;
  CHECK(Draw(StackWith(rdx_present::Filter::kBilinear), frame, 192, 96, nullptr, nullptr, &bilinear));
  CHECK(Draw(StackWith(rdx_present::Filter::kSharp), frame, 192, 96, nullptr, nullptr, &sharp));
  CVPixelBufferRelease(frame);
  CHECK(bilinear.size() == sharp.size() && !sharp.empty());
  int worst = 0;
  for (size_t i = 0; i < std::min(bilinear.size(), sharp.size()); ++i) worst = std::max(worst, std::abs(bilinear[i] - sharp[i]));
  CHECK(worst <= 2);
  // The colour is a colour (about red 236, green 77, blue 44 for this chroma): a dropped or swapped chroma would show.
  CHECK(sharp.size() > 4 && sharp[2] > sharp[1] + 100 && sharp[1] > sharp[0] + 20);
}

// A filter set between two draws applies to the second: the order a shell sets it and the next frame is drawn in.
void AFilterSetBetweenDrawsAppliesToTheNextDraw() {
  const Grey source = StepEdge(64, 32, 40, 215);
  CVPixelBufferRef frame = Nv12Of(source);
  CHECK(frame != nullptr);
  if (!frame) return;
  RDXLayerStack* stack = StackWith(rdx_present::Filter::kSharp);
  Grey sharp, bilinear, sharp_again;
  CHECK(Draw(stack, frame, 192, 96, &sharp, nullptr));
  [stack setFilter:rdx_present::Filter::kBilinear];
  CHECK(Draw(stack, frame, 192, 96, &bilinear, nullptr));
  [stack setFilter:rdx_present::Filter::kSharp];
  CHECK(Draw(stack, frame, 192, 96, &sharp_again, nullptr));
  CVPixelBufferRelease(frame);
  CHECK(sharp.pixels != bilinear.pixels);
  CHECK(sharp.pixels == sharp_again.pixels);
}

// The Electron tee never sets a filter and has always drawn bilinear when enlarged: a stack nobody has set draws so.
void AFreshStackDrawsLikeBilinear() {
  const Grey source = TextPattern(320, 200, 1);
  CVPixelBufferRef frame = Nv12Of(source);
  CHECK(frame != nullptr);
  if (!frame) return;
  Grey fresh, bilinear, sharp;
  CHECK(Draw(FreshStack(), frame, source.width * 2, source.height * 2, &fresh, nullptr));
  CHECK(Draw(StackWith(rdx_present::Filter::kBilinear), frame, source.width * 2, source.height * 2, &bilinear, nullptr));
  CHECK(Draw(StackWith(rdx_present::Filter::kSharp), frame, source.width * 2, source.height * 2, &sharp, nullptr));
  CVPixelBufferRelease(frame);
  CHECK(!fresh.pixels.empty() && fresh.pixels == bilinear.pixels);
  CHECK(fresh.pixels != sharp.pixels);  // so the comparison above could tell the two apart
}

// 10-bit 4:2:0 video-range biplanar pixel buffer ('x420', MSB-aligned 10-bit samples in 16-bit words).
CVPixelBufferRef Nv12TenBitOf(const Grey& grey, uint8_t cb = 128, uint8_t cr = 128) {
  CVPixelBufferRef picture = nullptr;
  NSDictionary* attributes = @{
    (__bridge NSString*)kCVPixelBufferIOSurfacePropertiesKey: @{},
    (__bridge NSString*)kCVPixelBufferMetalCompatibilityKey: @YES,
  };
  if (CVPixelBufferCreate(kCFAllocatorDefault, grey.width, grey.height, kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange,
                          (__bridge CFDictionaryRef)attributes, &picture) != kCVReturnSuccess)
    return nullptr;
  CVPixelBufferLockBaseAddress(picture, 0);
  uint8_t* luma = static_cast<uint8_t*>(CVPixelBufferGetBaseAddressOfPlane(picture, 0));
  const size_t luma_stride = CVPixelBufferGetBytesPerRowOfPlane(picture, 0);
  for (uint32_t y = 0; y < grey.height; ++y) {
    uint16_t* row = reinterpret_cast<uint16_t*>(luma + y * luma_stride);
    for (uint32_t x = 0; x < grey.width; ++x) {
      const uint16_t code10 = static_cast<uint16_t>(std::lround(64.0 + grey.pixels[y * grey.width + x] * 876.0 / 255.0));
      row[x] = static_cast<uint16_t>(code10 << 6);
    }
  }
  uint8_t* chroma = static_cast<uint8_t*>(CVPixelBufferGetBaseAddressOfPlane(picture, 1));
  const size_t chroma_stride = CVPixelBufferGetBytesPerRowOfPlane(picture, 1);
  const uint16_t cb16 = static_cast<uint16_t>((uint16_t{cb} << 2) << 6);
  const uint16_t cr16 = static_cast<uint16_t>((uint16_t{cr} << 2) << 6);
  for (size_t y = 0; y < CVPixelBufferGetHeightOfPlane(picture, 1); ++y) {
    uint16_t* row = reinterpret_cast<uint16_t*>(chroma + y * chroma_stride);
    for (size_t x = 0; x < CVPixelBufferGetWidthOfPlane(picture, 1); ++x) {
      row[x * 2] = cb16;
      row[x * 2 + 1] = cr16;
    }
  }
  CVPixelBufferUnlockBaseAddress(picture, 0);
  return picture;
}

// 1:1 auto/bilinear are exact copies; sharp adds clamped RCAS at 1:1 and downscales; Lanczos2 downscales
// (including < 0.5x mipmap prefilter) never ring past step-edge bounds; 10-bit x420 renders cleanly through R16Unorm.
void ScalingFiltersCoverOneToOneDownscalesAndTenBit() {
  const Grey source = TextPattern(320, 200, 1);
  CVPixelBufferRef frame = Nv12Of(source);
  CHECK(frame != nullptr);
  if (!frame) return;
  Grey auto_copy, bilinear_copy, sharp_copy;
  Grey auto_half, bilinear_half, sharp_half;
  Grey auto_quarter, bilinear_quarter, sharp_quarter;
  CHECK(Draw(StackWith(rdx_present::Filter::kAuto), frame, source.width, source.height, &auto_copy, nullptr));
  CHECK(Draw(StackWith(rdx_present::Filter::kBilinear), frame, source.width, source.height, &bilinear_copy, nullptr));
  CHECK(Draw(StackWith(rdx_present::Filter::kSharp), frame, source.width, source.height, &sharp_copy, nullptr));
  CHECK(Draw(StackWith(rdx_present::Filter::kAuto), frame, source.width / 2, source.height / 2, &auto_half, nullptr));
  CHECK(Draw(StackWith(rdx_present::Filter::kBilinear), frame, source.width / 2, source.height / 2, &bilinear_half, nullptr));
  CHECK(Draw(StackWith(rdx_present::Filter::kSharp), frame, source.width / 2, source.height / 2, &sharp_half, nullptr));
  // 0.25x exercises mipmap prefiltering (minScale < 0.5 -> mipLevel = 2) for bilinear, Lanczos2, and Lanczos2+RCAS.
  CHECK(Draw(StackWith(rdx_present::Filter::kAuto), frame, source.width / 4, source.height / 4, &auto_quarter, nullptr));
  CHECK(Draw(StackWith(rdx_present::Filter::kBilinear), frame, source.width / 4, source.height / 4, &bilinear_quarter, nullptr));
  CHECK(Draw(StackWith(rdx_present::Filter::kSharp), frame, source.width / 4, source.height / 4, &sharp_quarter, nullptr));
  CVPixelBufferRelease(frame);
  // 1:1 auto and bilinear match each other and reproduce the source grey exactly (within video-range rounding).
  CHECK(auto_copy.pixels == bilinear_copy.pixels);
  int worst = 0;
  for (size_t i = 0; i < source.pixels.size(); ++i) worst = std::max(worst, std::abs(auto_copy.pixels[i] - source.pixels[i]));
  CHECK(worst <= 2);
  // Sharp at 1:1 applies clamped RCAS, and downscales apply Lanczos2 / Lanczos2+RCAS.
  CHECK(!sharp_copy.pixels.empty() && sharp_copy.pixels != bilinear_copy.pixels);
  CHECK(!auto_half.pixels.empty() && auto_half.pixels != bilinear_half.pixels);
  CHECK(!sharp_half.pixels.empty() && sharp_half.pixels != auto_half.pixels);
  CHECK(!auto_quarter.pixels.empty() && !bilinear_quarter.pixels.empty() && !sharp_quarter.pixels.empty());
  CHECK(sharp_quarter.pixels != auto_quarter.pixels);

  // Anti-ringing clamp on Lanczos2 downscale (0.5x and 0.25x): a step edge never overshoots [low, high].
  constexpr uint8_t kLow = 40, kHigh = 215;
  const Grey edge = StepEdge(128, 64, kLow, kHigh);
  CVPixelBufferRef edge_frame = Nv12Of(edge);
  CHECK(edge_frame != nullptr);
  if (edge_frame) {
    for (uint32_t div : {2u, 4u}) {
      Grey down;
      CHECK(Draw(StackWith(rdx_present::Filter::kAuto), edge_frame, edge.width / div, edge.height / div, &down, nullptr));
      uint8_t min_v = 255, max_v = 0;
      for (uint8_t v : down.pixels) {
        min_v = std::min(min_v, v);
        max_v = std::max(max_v, v);
      }
      CHECK(min_v >= kLow - 2 && max_v <= kHigh + 2);
    }
    CVPixelBufferRelease(edge_frame);
  }

  // 10-bit x420 input renders through the R16Unorm intermediate cleanly at 2x upscale, 1:1, and 0.5x/0.25x downscale.
  CVPixelBufferRef frame10 = Nv12TenBitOf(edge);
  CHECK(frame10 != nullptr);
  if (frame10) {
    Grey bilinear10, sharp_up10, sharp_1to1_10, sharp_down10, auto_quarter10;
    CHECK(Draw(StackWith(rdx_present::Filter::kBilinear), frame10, edge.width * 2, edge.height * 2, &bilinear10, nullptr));
    CHECK(Draw(StackWith(rdx_present::Filter::kSharp), frame10, edge.width * 2, edge.height * 2, &sharp_up10, nullptr));
    CHECK(Draw(StackWith(rdx_present::Filter::kSharp), frame10, edge.width, edge.height, &sharp_1to1_10, nullptr));
    CHECK(Draw(StackWith(rdx_present::Filter::kSharp), frame10, edge.width / 2, edge.height / 2, &sharp_down10, nullptr));
    CHECK(Draw(StackWith(rdx_present::Filter::kAuto), frame10, edge.width / 4, edge.height / 4, &auto_quarter10, nullptr));
    CVPixelBufferRelease(frame10);
    CHECK(SteepestStep(sharp_up10) > SteepestStep(bilinear10));
    const size_t row = size_t{sharp_up10.height / 2} * sharp_up10.width;
    CHECK(std::abs(sharp_up10.pixels[row + 4] - kLow) <= 2);
    CHECK(std::abs(sharp_up10.pixels[row + sharp_up10.width - 5] - kHigh) <= 2);
    const size_t down_row = size_t{sharp_down10.height / 2} * sharp_down10.width;
    CHECK(std::abs(sharp_down10.pixels[down_row + 2] - kLow) <= 2);
    CHECK(std::abs(sharp_down10.pixels[down_row + sharp_down10.width - 3] - kHigh) <= 2);
  }
}

struct TextCase {
  uint32_t width, height;  // the frame, in points: one device pixel each; the drawable is twice that
};
constexpr TextCase kTextCases[] = {{1236, 800}, {1728, 1117}};

// The PSNR of the enlarged frame against the host's own render at the drawable's size, for one filter.
double TextPsnr(rdx_present::Filter filter, const TextCase& size) {
  const Grey small = TextPattern(size.width, size.height, 1), native = TextPattern(size.width, size.height, 2);
  CVPixelBufferRef frame = Nv12Of(small);
  Grey drawn;
  const bool ok = frame && Draw(StackWith(filter), frame, native.width, native.height, &drawn, nullptr);
  if (frame) CVPixelBufferRelease(frame);
  CHECK(ok);
  return ok ? Psnr(drawn, native) : NAN;
}

// Sharp is the better text filter than bilinear only if the picture it makes is closer to the native render.
void SharpIsCloserToTheNativeTextThanBilinear() {
  for (const TextCase& size : kTextCases) {
    const double bilinear = TextPsnr(rdx_present::Filter::kBilinear, size);
    const double sharp = TextPsnr(rdx_present::Filter::kSharp, size);
    std::printf("text psnr %ux%u -> %ux%u: bilinear %.2f dB, sharp %.2f dB\n", size.width, size.height, size.width * 2, size.height * 2,
                bilinear, sharp);
    CHECK(sharp >= bilinear);
  }
}

// The platform part follows the stream's frame rate by the stack's Metal layer: it is told of every drawable the stack
// presents, the tee's and Direct media's alike, since both draw through draw:drawable:.
void TheStacksLayerIsToldOfEachDrawableItPresents() {
  RDXLayerStack* stack = FreshStack();
  CVPixelBufferRef frame = GreyPicture(kWidth, kHeight);
  CHECK(stack != nil && frame != nullptr);
  if (!stack || !frame) return;
  stack.layer.drawableSize = CGSizeMake(kWidth, kHeight);
  __block int drawn = 0;  // draw:drawable: tells the layer before it returns
  stack.layer.drawn = ^{ ++drawn; };
  for (int i = 0; i < 2; ++i) {
    id<CAMetalDrawable> drawable = [stack.layer nextDrawable];
    CHECK(drawable != nil);
    if (drawable) CHECK([stack draw:frame drawable:drawable presented:^(CFTimeInterval) {} completed:^{}]);
  }
  CVPixelBufferRelease(frame);
  CHECK(drawn == 2);
}

// A stack can go while the GPU still draws its last frame (a shell closing a window does not wait for it): the frame's
// textures go back to the stack's texture cache when the buffer completes, so the cache must outlive the stack.
void AStackReleasedWithAFrameInFlightKeepsItsTexturesUntilTheGpuIsDone() {
  CVPixelBufferRef frame = GreyPicture(kWidth, kHeight);
  CHECK(frame != nullptr);
  if (!frame) return;
  id<MTLCommandBuffer> commands = nil;
  id<MTLSharedEvent> event = nil;
  __weak RDXLayerStack* gone = nil;
  @autoreleasepool {
    RDXLayerStack* stack = FreshStack();
    CHECK(stack != nil);
    if (!stack) {
      CVPixelBufferRelease(frame);
      return;
    }
    gone = stack;
    id<MTLDevice> device = stack.layer.device;
    MTLTextureDescriptor* description = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatBGRA8Unorm
                                                                                           width:kWidth height:kHeight mipmapped:NO];
    description.usage = MTLTextureUsageRenderTarget;
    description.storageMode = MTLStorageModePrivate;
    id<MTLTexture> target = [device newTextureWithDescriptor:description];
    commands = [stack encode:frame into:target];
    CHECK(commands != nil);
    if (!commands) {
      CVPixelBufferRelease(frame);
      return;
    }
    // The GPU cannot finish the buffer until the event is signalled, which is after the stack is gone.
    event = [device newSharedEvent];
    [commands encodeWaitForEvent:event value:1];
    [commands commit];
    stack = nil;
  }
  CHECK(gone == nil);  // nothing else holds the stack: its dealloc ran with the frame in flight
  // The decoder lets go of the frame too: the textures hold the last of its backing and give it back to the cache.
  CVPixelBufferRelease(frame);
  event.signaledValue = 1;
  [commands waitUntilCompleted];
  CHECK(commands.status == MTLCommandBufferStatusCompleted);
}

// ---- --filter <name>: the text quality of one filter against bilinear ----

// Prints the PSNR of `filter` and of bilinear against the native render, and counts a failure when `filter` is further
// from it.
void CheckFilter(rdx_present::Filter filter, const char* name) {
  for (const TextCase& size : kTextCases) {
    const double bilinear = TextPsnr(rdx_present::Filter::kBilinear, size), psnr = TextPsnr(filter, size);
    std::printf("filter %s %ux%u -> %ux%u: text psnr %.2f dB (bilinear %.2f)\n", name, size.width, size.height,
                size.width * 2, size.height * 2, psnr, bilinear);
    CHECK(psnr >= bilinear);
  }
}

// ---- --measure --budget-ms <ms>: what a filter costs, printed and never a failure ----

double Percentile(std::vector<double> values, double fraction) {
  std::sort(values.begin(), values.end());
  return values[static_cast<size_t>(std::floor(fraction * static_cast<double>(values.size() - 1)))];
}

struct Cost {
  double p50 = NAN, p90 = NAN;
};

// GPU milliseconds of a whole draw (conversion included) of the text frame into the drawable of twice its size.
Cost CostOf(rdx_present::Filter filter, const TextCase& size) {
  constexpr int kWarmup = 10, kDraws = 100;
  CVPixelBufferRef frame = Nv12Of(TextPattern(size.width, size.height, 1));
  RDXLayerStack* stack = StackWith(filter);
  std::vector<double> times;
  for (int i = 0; frame && i < kWarmup + kDraws; ++i) {
    double ms = NAN;
    CHECK(Draw(stack, frame, size.width * 2, size.height * 2, nullptr, &ms));
    if (i >= kWarmup) times.push_back(ms);
  }
  if (frame) CVPixelBufferRelease(frame);
  if (times.empty()) return {};
  return {Percentile(times, 0.5), Percentile(times, 0.9)};
}

// One line a size for `filter` and for bilinear, then the verdict of the spec's rule on the cost: the p90 `filter` adds
// to bilinear's against `budget_ms`. The times are of the GPU command buffer, not the spec's dm_decoded_to_present, and
// depend on the machine and on what else it runs: the verdict is for whoever reads it, never for the gate.
void MeasureCost(rdx_present::Filter filter, const char* name, double budget_ms) {
  bool within = true;
  for (const TextCase& size : kTextCases) {
    const Cost bilinear = CostOf(rdx_present::Filter::kBilinear, size), cost = CostOf(filter, size);
    std::printf("measure %s %ux%u -> %ux%u: gpu draw time p50 %.3f ms p90 %.3f ms (bilinear %.3f / %.3f), adds %.3f ms at p90\n",
                name, size.width, size.height, size.width * 2, size.height * 2, cost.p50, cost.p90, bilinear.p50,
                bilinear.p90, cost.p90 - bilinear.p90);
    within = within && cost.p90 - bilinear.p90 <= budget_ms;
  }
  std::printf("measure %s: %s the %.3f ms budget at p90 at both sizes (GPU draw time, not dm_decoded_to_present)\n", name,
              within ? "within" : "OVER", budget_ms);
}

}  // namespace

int main(int argc, char** argv) {
  const char* filter_name = nullptr;
  bool measure = false;
  double budget_ms = NAN;
  for (int i = 1; i < argc; ++i) {
    if (std::strcmp(argv[i], "--measure") == 0) measure = true;
    else if (i + 1 < argc && std::strcmp(argv[i], "--filter") == 0) filter_name = argv[++i];
    else if (i + 1 < argc && std::strcmp(argv[i], "--budget-ms") == 0) budget_ms = std::atof(argv[++i]);
    else filter_name = "";  // not an option: refused below
  }
  const std::string name = filter_name ? filter_name : measure ? "sharp" : "";
  if ((filter_name && !(name == "auto" || name == "bilinear" || name == "sharp")) || (measure && !(budget_ms > 0))) {
    std::fprintf(stderr, "usage: presenter-api-test [--filter auto|bilinear|sharp] [--measure --budget-ms <ms>]\n");
    return 2;
  }
  const rdx_present::Filter chosen = name == "auto" ? rdx_present::Filter::kAuto : name == "sharp" ? rdx_present::Filter::kSharp
                                                                                                    : rdx_present::Filter::kBilinear;
  @autoreleasepool {
    const std::vector<AccessUnit> units = Encode(3, kCMVideoCodecType_H264);
    const std::vector<AccessUnit> hevc = Encode(3, kCMVideoCodecType_HEVC);
    for (const auto* stream : {&units, &hevc}) {
      if (stream->size() != 3 || !(*stream)[0].key || (*stream)[1].key || (*stream)[2].key) {
        std::fprintf(stderr, "the VideoToolbox encoder gave no test stream (%zu units)\n", stream->size());
        return 1;
      }
    }
    AClockThatIsNotTheHostClockIsRefused();
    FramesDecodeAndReportOnTheOwnersClock(units);
    TheDecodeErrorFaultReportsDecodeFailures(units);
    TheNextPictureDecodedIsGrabbedAsDecoded(units);
    OneGrabWaitsAtATimeAndClosingEndsIt();
    AKeptLastFrameStaysUntilTheNextAttemptDraws();
    TheDisplaysRefreshRateIsReportedOnceForEachChange();
    ThePresenterServesTheCoresFrameInterface(units);
    HevcParameterSetsAndKeyFramesAreFound(hevc);
    HevcColourDescriptionIsRead();
    HevcReorderDepthIsRead();
    ThePresenterDecodesHevcFromTheCore(hevc);
    ThePresenterDecodesAv1FromTheCore();
    TheCoreIsToldTheDisplaysRefreshRateFromItsAttach();
    ARefusedSinkReleasesItsDisplay();
    TheAutoFilterSharpensFromOnePointOneFiveTimesTheLongEdge();
    AZoomedDrawableFollowsTheStreamsSize(units, Encode(2, kCMVideoCodecType_H264, 640, 480));
    AZoomedPictureHasNoMorePixelsThanItsFrameInSteps();
    TheFilterIsSetThroughBothInterfaces();
    AStreamAsksForTheDisplaysMaximum();
    AStillStreamStopsAskingAndItsNextFrameWakesTheLinkOnce();
    TheHostsRefreshOfAStillScreenNeverAsks();
    AFixedRefreshDisplayIsNotAskedAndItsFramesStopWaking();
    TheFrameRateCapLowersWhatTheDisplayIsAskedFor();
    HarmonicRefreshHasHysteresisAndDwell();
    AdaptivePresentQueueAbsorbsJitterAndTrimsOnCalmCadence();
    PresentQueueInteractiveAndMaxHoldTicks();
    NoteInputSwitchesPacedPresenterToLatestFrameWins(units);
    Av1PixelFormatMapsChromaAndBitDepth();
    TheStacksLayerIsToldOfEachDrawableItPresents();
    AStackReleasedWithAFrameInFlightKeepsItsTexturesUntilTheGpuIsDone();
    ASharpEdgeIsSteeperThanABilinearOneAndFlatAreasStayFlat();
    TheSharpPassKeepsTheFramesColour();
    AFilterSetBetweenDrawsAppliesToTheNextDraw();
    ScalingFiltersCoverOneToOneDownscalesAndTenBit();
    AFreshStackDrawsLikeBilinear();
    SharpIsCloserToTheNativeTextThanBilinear();
    if (filter_name) CheckFilter(chosen, filter_name);
    if (measure) MeasureCost(chosen, name.c_str(), budget_ms);
  }
  if (failures) {
    std::fprintf(stderr, "%d check(s) failed\n", failures);
    return 1;
  }
  std::printf("presenter library: ok\n");
  return 0;
}
