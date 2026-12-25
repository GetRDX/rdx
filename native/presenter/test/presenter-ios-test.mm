// Test for the presenter library's UIKit part (rdx_presenter_uikit.h) and its frame-sink path on iOS, as an app links
// the library: only the xcframework's headers and its simulator slice. It runs as an app in an iOS simulator, with a
// real window and screen: the display's view over a host view, the safe-area layout, the screen's refresh rate reaching
// the core's side, frames from a VideoToolbox encoder through the frame sink, and the picture read back from the
// window where the layout put it, the right way up. Build and run with native/presenter/test-presenter-ios.mjs.
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <QuartzCore/QuartzCore.h>
#import <UIKit/UIKit.h>
#import <VideoToolbox/VideoToolbox.h>

#include <time.h>

#include <algorithm>
#include <cmath>
#include <cstdio>
#include <cstring>
#include <functional>
#include <mutex>
#include <utility>
#include <vector>

#include "rdx_frame_sink.h"
#include "rdx_presenter.h"
#include "rdx_presenter_sink.h"
#include "rdx_presenter_uikit.h"

namespace {

int failures = 0;
#define CHECK(condition)                                                                 \
  do {                                                                                   \
    if (!(condition)) {                                                                  \
      std::fprintf(stderr, "%s:%d: CHECK failed: %s\n", __FILE__, __LINE__, #condition); \
      ++failures;                                                                        \
    }                                                                                    \
  } while (0)

// The picture: its top half light and its bottom half dark grey, in video range, so that its place and its way up
// both show on the screen.
constexpr uint32_t kWidth = 320, kHeight = 240;
// Points of safe area the picture test adds at the top, whatever the screen's own.
constexpr CGFloat kTopRoom = 40;
constexpr uint8_t kTopLuma = 200, kBottomLuma = 40;
// What a grey of that luma reads as on the screen: its full-range code value, in each of red, green and blue.
constexpr double ScreenLevel(uint8_t luma) { return (luma - 16) * 255.0 / 219.0; }
constexpr double kLevelTolerance = 12;

int64_t OwnerClock() { return static_cast<int64_t>(clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / 1000); }

// Turns the main run loop until `done` or `seconds` pass: the display link, the layers' commits and the reports that
// the shell's side would hand to the main thread all need it.
bool SpinUntil(double seconds, const std::function<bool()>& done) {
  NSDate* end = [NSDate dateWithTimeIntervalSinceNow:seconds];
  while (!done()) {
    if (end.timeIntervalSinceNow <= 0) return false;
    [NSRunLoop.mainRunLoop runMode:NSDefaultRunLoopMode beforeDate:[NSDate dateWithTimeIntervalSinceNow:0.01]];
  }
  return true;
}

// ---- H.264 from VideoToolbox: Annex-B access units, parameter sets on key frames ----

struct AccessUnit {
  std::vector<uint8_t> bytes;
  bool key = false;
};

void AppendNal(std::vector<uint8_t>& out, const uint8_t* nal, size_t size) {
  static const uint8_t kStart[] = {0, 0, 0, 1};
  out.insert(out.end(), kStart, kStart + 4);
  out.insert(out.end(), nal, nal + size);
}

bool ToAccessUnit(CMSampleBufferRef sample, AccessUnit& unit) {
  CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sample, false);
  CFDictionaryRef first = attachments && CFArrayGetCount(attachments) ? static_cast<CFDictionaryRef>(CFArrayGetValueAtIndex(attachments, 0)) : nullptr;
  unit.key = !first || !CFDictionaryContainsKey(first, kCMSampleAttachmentKey_NotSync);
  CMFormatDescriptionRef format = CMSampleBufferGetFormatDescription(sample);
  int length_size = 0;
  size_t sets = 0;
  if (CMVideoFormatDescriptionGetH264ParameterSetAtIndex(format, 0, nullptr, nullptr, &sets, &length_size) != noErr || length_size != 4)
    return false;
  for (size_t i = 0; unit.key && i < sets; ++i) {
    const uint8_t* set = nullptr;
    size_t size = 0;
    if (CMVideoFormatDescriptionGetH264ParameterSetAtIndex(format, i, &set, &size, nullptr, nullptr) != noErr) return false;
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

CVPixelBufferRef TwoTonePicture() {
  CVPixelBufferRef picture = nullptr;
  NSDictionary* attributes = @{(__bridge NSString*)kCVPixelBufferIOSurfacePropertiesKey: @{}};
  if (CVPixelBufferCreate(kCFAllocatorDefault, kWidth, kHeight, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                          (__bridge CFDictionaryRef)attributes, &picture) != kCVReturnSuccess)
    return nullptr;
  CVPixelBufferLockBaseAddress(picture, 0);
  uint8_t* luma = static_cast<uint8_t*>(CVPixelBufferGetBaseAddressOfPlane(picture, 0));
  const size_t stride = CVPixelBufferGetBytesPerRowOfPlane(picture, 0);
  for (uint32_t y = 0; y < kHeight; ++y) std::memset(luma + y * stride, y < kHeight / 2 ? kTopLuma : kBottomLuma, stride);
  uint8_t* chroma = static_cast<uint8_t*>(CVPixelBufferGetBaseAddressOfPlane(picture, 1));
  std::memset(chroma, 128, CVPixelBufferGetBytesPerRowOfPlane(picture, 1) * CVPixelBufferGetHeightOfPlane(picture, 1));
  CVPixelBufferUnlockBaseAddress(picture, 0);
  return picture;
}

// One key frame and `count - 1` frames that refer to it, in order.
std::vector<AccessUnit> Encode(int count) {
  std::vector<AccessUnit> units;
  VTCompressionSessionRef session = nullptr;
  if (VTCompressionSessionCreate(kCFAllocatorDefault, kWidth, kHeight, kCMVideoCodecType_H264, nullptr, nullptr, nullptr, nullptr,
                                 nullptr, &session) != noErr)
    return units;
  VTSessionSetProperty(session, kVTCompressionPropertyKey_RealTime, kCFBooleanTrue);
  VTSessionSetProperty(session, kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse);
  VTSessionSetProperty(session, kVTCompressionPropertyKey_MaxKeyFrameInterval, (__bridge CFNumberRef)@(1000));
  CVPixelBufferRef picture = TwoTonePicture();
  __block bool failed = picture == nullptr;
  __block std::vector<AccessUnit>* out = &units;
  for (int i = 0; picture && i < count; ++i) {
    NSDictionary* options = i == 0 ? @{(__bridge NSString*)kVTEncodeFrameOptionKey_ForceKeyFrame: @YES} : nil;
    const OSStatus status = VTCompressionSessionEncodeFrameWithOutputHandler(
        session, picture, CMTimeMake(i, 30), kCMTimeInvalid, (__bridge CFDictionaryRef)options, nullptr,
        ^(OSStatus result, VTEncodeInfoFlags, CMSampleBufferRef sample) {
          AccessUnit unit;
          if (result != noErr || !sample || !ToAccessUnit(sample, unit)) failed = true;
          else out->push_back(std::move(unit));
        });
    if (status != noErr) failed = true;
    VTCompressionSessionCompleteFrames(session, kCMTimeInvalid);
  }
  VTCompressionSessionInvalidate(session);
  CFRelease(session);
  if (picture) CVPixelBufferRelease(picture);
  if (failed) units.clear();
  return units;
}

// ---- The core's side of the frame interface: what the presenter reports ----

struct Presented {
  uint32_t frame_id;
  int64_t presented_us;
};

struct Reports {
  std::mutex mutex;
  std::vector<uint32_t> decoded, failed, key_requests, refresh_hz;
  std::vector<Presented> presented;

  template <typename Read>
  auto Locked(Read&& read) {
    std::lock_guard<std::mutex> guard(mutex);
    return read();
  }
};

Reports& Of(void* context) { return *static_cast<Reports*>(context); }

rdx_frame_reports CoreReportsFor(Reports& reports) {
  rdx_frame_reports out{};
  out.struct_size = sizeof(out);
  out.context = &reports;
  out.decoded = [](void* context, uint32_t frame_id, int64_t, int32_t, uint32_t, uint32_t) {
    Of(context).Locked([&] { Of(context).decoded.push_back(frame_id); });
  };
  out.presented = [](void* context, uint32_t frame_id, int64_t presented_us, int64_t) {
    Of(context).Locked([&] { Of(context).presented.push_back({frame_id, presented_us}); });
  };
  out.decode_failed = [](void* context, uint32_t frame_id) { Of(context).Locked([&] { Of(context).failed.push_back(frame_id); }); };
  out.decode_stalled = [](void*) {};
  out.request_keyframe = [](void* context, uint32_t frame_id, uint32_t) {
    Of(context).Locked([&] { Of(context).key_requests.push_back(frame_id); });
  };
  out.display_refresh_hz = [](void* context, uint32_t hz) { Of(context).Locked([&] { Of(context).refresh_hz.push_back(hz); }); };
  return out;
}

rdx_frame CoreFrame(uint32_t frame_id, const AccessUnit& unit) {
  rdx_frame frame{};
  frame.struct_size = sizeof(frame);
  frame.frame_id = frame_id;
  frame.flags = unit.key ? RDX_FRAME_KEY : 0;
  frame.data = unit.bytes.data();
  frame.length = unit.bytes.size();
  frame.recv_first_us = frame.recv_last_us = frame.complete_us = OwnerClock();
  return frame;
}

rdx_presenter_stats Stats(rdx_presenter* presenter) {
  rdx_presenter_stats stats{};
  stats.struct_size = sizeof(stats);
  CHECK(rdx_presenter_read_stats(presenter, &stats) == RDX_PRESENTER_OK);
  return stats;
}

// ---- The screen, read back: the window's hierarchy drawn at one pixel a point, as RGBA ----

struct Snapshot {
  size_t width = 0, height = 0;
  std::vector<uint8_t> rgba;
  // The green channel at a point of the window; the picture is grey, so red and blue say the same. -1 off the window.
  int Level(CGPoint point) const {
    const long x = std::lround(std::floor(point.x)), y = std::lround(std::floor(point.y));
    if (x < 0 || y < 0 || static_cast<size_t>(x) >= width || static_cast<size_t>(y) >= height) return -1;
    return rgba[(static_cast<size_t>(y) * width + static_cast<size_t>(x)) * 4 + 1];
  }
};

Snapshot SnapshotOf(UIWindow* window) {
  UIGraphicsImageRendererFormat* format = [UIGraphicsImageRendererFormat preferredFormat];
  format.scale = 1;
  format.opaque = YES;
  UIGraphicsImageRenderer* renderer = [[UIGraphicsImageRenderer alloc] initWithBounds:window.bounds format:format];
  UIImage* image = [renderer imageWithActions:^(UIGraphicsImageRendererContext*) {
    [window drawViewHierarchyInRect:window.bounds afterScreenUpdates:YES];
  }];
  Snapshot snapshot;
  snapshot.width = CGImageGetWidth(image.CGImage);
  snapshot.height = CGImageGetHeight(image.CGImage);
  snapshot.rgba.assign(snapshot.width * snapshot.height * 4, 0);
  CGColorSpaceRef space = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
  CGContextRef context = CGBitmapContextCreate(snapshot.rgba.data(), snapshot.width, snapshot.height, 8, snapshot.width * 4, space,
                                               kCGImageAlphaPremultipliedLast);
  CGColorSpaceRelease(space);
  CGContextDrawImage(context, CGRectMake(0, 0, snapshot.width, snapshot.height), image.CGImage);
  CGContextRelease(context);
  return snapshot;
}

bool Near(int level, double expected) { return level >= 0 && std::fabs(level - expected) <= kLevelTolerance; }

CAMetalLayer* MetalLayerUnder(CALayer* layer) {
  if ([layer isKindOfClass:[CAMetalLayer class]]) return (CAMetalLayer*)layer;
  for (CALayer* sublayer in layer.sublayers)
    if (CAMetalLayer* found = MetalLayerUnder(sublayer)) return found;
  return nil;
}

// ---- The cases ----

// Only a view in a window, and only on the main thread: anything else is refused and nothing is added to a view.
void TheDisplayIsMadeOnlyForAViewInAWindowOnTheMainThread(UIView* host) {
  rdx_presenter_display display{};
  NSObject* object = [NSObject new];
  UIView* loose = [[UIView alloc] initWithFrame:CGRectMake(0, 0, 100, 100)];
  CHECK(rdx_presenter_uikit_display(nullptr, &display) == RDX_PRESENTER_INVALID_ARGUMENT);
  CHECK(rdx_presenter_uikit_display((__bridge void*)host, nullptr) == RDX_PRESENTER_INVALID_ARGUMENT);
  CHECK(rdx_presenter_uikit_display((__bridge void*)object, &display) == RDX_PRESENTER_INVALID_ARGUMENT);
  CHECK(rdx_presenter_uikit_display((__bridge void*)loose, &display) == RDX_PRESENTER_INVALID_ARGUMENT);
  const NSUInteger subviews = host.subviews.count;
  void* pointer = (__bridge void*)host;
  __block int32_t elsewhere = -1;
  dispatch_semaphore_t done = dispatch_semaphore_create(0);
  dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
    rdx_presenter_display other{};
    elsewhere = rdx_presenter_uikit_display(pointer, &other);
    dispatch_semaphore_signal(done);
  });
  dispatch_semaphore_wait(done, DISPATCH_TIME_FOREVER);
  CHECK(elsewhere == RDX_PRESENTER_INVALID_ARGUMENT);
  CHECK(host.subviews.count == subviews && loose.subviews.count == 0);
}

// The layout for a picture keeps it whole inside the host view's safe area, as large as fits, centred, every edge on a
// pixel of the screen.
void TheFitLayoutKeepsThePictureInTheSafeAreaOnThePixelGrid(UIViewController* controller, UIView* host) {
  // Uneven insets at the sides as well as the screen's own at the top and the bottom.
  controller.additionalSafeAreaInsets = UIEdgeInsetsMake(0, 20, 0, 30);
  [controller.view layoutIfNeeded];
  const UIEdgeInsets insets = host.safeAreaInsets;
  const CGRect area = UIEdgeInsetsInsetRect(host.bounds, insets);
  const double scale = host.window.screen.nativeScale;
  CHECK(insets.left >= 20 && insets.right >= 30);
  const double pixel = 1 / scale, hair = 1e-6;
  const std::pair<uint32_t, uint32_t> pictures[] = {{1920, 1080}, {1080, 1920}, {kWidth, kHeight}};
  for (const auto& [width, height] : pictures) {
    rdx_presenter_layout layout{};
    CHECK(rdx_presenter_uikit_fit_layout((__bridge void*)host, width, height, &layout) == RDX_PRESENTER_OK);
    CHECK(layout.struct_size == sizeof(layout) && layout.visible == 1 && layout.zoom == 1 && !layout.holes && layout.hole_count == 0);
    const CGRect rect = CGRectMake(layout.x, layout.y, layout.width, layout.height);
    CHECK(CGRectContainsRect(CGRectInset(area, -hair, -hair), rect));
    for (double edge : {layout.x, layout.y, layout.x + layout.width, layout.y + layout.height})
      CHECK(std::fabs(edge * scale - std::round(edge * scale)) < hair);
    // The picture's shape: each side is within a pixel of its exact size, so the cross products differ by at most the
    // longer side's pixel.
    CHECK(std::fabs(layout.width * height - layout.height * width) <= std::max(width, height) * pixel + hair);
    // As large as fits: it reaches across the area the long way, within the pixels the area's own edges may cut.
    const bool wide = static_cast<double>(width) / height > area.size.width / area.size.height;
    CHECK((wide ? area.size.width - layout.width : area.size.height - layout.height) <= 2 * pixel + hair);
    // Centred, within a pixel.
    CHECK(std::fabs((layout.x - area.origin.x) - (CGRectGetMaxX(area) - CGRectGetMaxX(rect))) <= pixel + hair);
    CHECK(std::fabs((layout.y - area.origin.y) - (CGRectGetMaxY(area) - CGRectGetMaxY(rect))) <= pixel + hair);
  }
  rdx_presenter_layout layout{};
  NSObject* object = [NSObject new];
  UIView* loose = [[UIView alloc] initWithFrame:CGRectMake(0, 0, 100, 100)];
  CHECK(rdx_presenter_uikit_fit_layout((__bridge void*)host, 0, 1080, &layout) == RDX_PRESENTER_INVALID_ARGUMENT);
  CHECK(rdx_presenter_uikit_fit_layout((__bridge void*)host, 1920, 0, &layout) == RDX_PRESENTER_INVALID_ARGUMENT);
  CHECK(rdx_presenter_uikit_fit_layout((__bridge void*)host, 1920, 1080, nullptr) == RDX_PRESENTER_INVALID_ARGUMENT);
  CHECK(rdx_presenter_uikit_fit_layout(nullptr, 1920, 1080, &layout) == RDX_PRESENTER_INVALID_ARGUMENT);
  CHECK(rdx_presenter_uikit_fit_layout((__bridge void*)object, 1920, 1080, &layout) == RDX_PRESENTER_INVALID_ARGUMENT);
  CHECK(rdx_presenter_uikit_fit_layout((__bridge void*)loose, 1920, 1080, &layout) == RDX_PRESENTER_INVALID_STATE);
  controller.additionalSafeAreaInsets = UIEdgeInsetsZero;
  [controller.view layoutIfNeeded];
}

// The shell's whole path: the display over its host view, the safe-area layout, the core attached to the presenter's
// frame sink, frames through it, and the picture on the screen; then the host view leaves the window, and the
// presenter closes.
void APictureThroughTheFrameSinkShowsOnTheScreen(UIWindow* window, UIViewController* controller, UIView* host,
                                                 const std::vector<AccessUnit>& units) {
  // Room above the picture for the black there, on a screen with no inset at the top too (the iPhone Duo).
  controller.additionalSafeAreaInsets = UIEdgeInsetsMake(kTopRoom, 0, 0, 0);
  [controller.view layoutIfNeeded];
  const NSUInteger before = host.subviews.count;
  rdx_presenter_display display{};
  CHECK(rdx_presenter_uikit_display((__bridge void*)host, &display) == RDX_PRESENTER_OK);
  rdx_presenter_sink* sink = nullptr;
  CHECK(rdx_presenter_sink_create(&display, &OwnerClock, nullptr, &sink) == RDX_PRESENTER_OK);
  if (!sink) return;
  rdx_presenter* presenter = rdx_presenter_sink_presenter(sink);
  rdx_presenter_keep_last_frame(presenter);  // as a shell with nothing under its picture does

  // The display's view is the host view's top subview and fills it; touches go past it to the host view, and
  // accessibility does not see it.
  CHECK(host.subviews.count == before + 1);
  UIView* shown = host.subviews.lastObject;
  CHECK(CGRectEqualToRect(shown.frame, host.bounds));
  CHECK([host hitTest:CGPointMake(CGRectGetMidX(host.bounds), CGRectGetMidY(host.bounds)) withEvent:nil] == host);
  CHECK(!shown.isAccessibilityElement && shown.accessibilityElementsHidden);

  // The picture at the top of the safe area, well away from the middle, so that a picture placed from the other edge
  // cannot pass for it.
  rdx_presenter_layout layout{};
  CHECK(rdx_presenter_uikit_fit_layout((__bridge void*)host, kWidth, kHeight, &layout) == RDX_PRESENTER_OK);
  layout.y = host.safeAreaInsets.top;
  CHECK(layout.y + layout.height < host.bounds.size.height / 2 + layout.height / 4);
  // A hole over the right quarter of the picture's top half, where the host view's black shows through.
  const rdx_presenter_rect hole{layout.x + layout.width * 3 / 4, layout.y, layout.width / 4, layout.height / 2};
  layout.holes = &hole;
  layout.hole_count = 1;
  CHECK(rdx_presenter_set_layout(presenter, &layout) == RDX_PRESENTER_OK);
  // The drawable has the screen's own pixels.
  const double scale = window.screen.nativeScale;
  CAMetalLayer* metal = MetalLayerUnder(shown.layer);
  CHECK(metal && CGSizeEqualToSize(metal.drawableSize, CGSizeMake(std::round(layout.width * scale), std::round(layout.height * scale))));
  // A view the shell adds later lies above the picture, and a layout does not raise the picture over it again.
  UIView* chrome = [[UIView alloc] initWithFrame:CGRectMake(0, 0, 10, 10)];
  [host addSubview:chrome];
  CHECK(rdx_presenter_set_layout(presenter, &layout) == RDX_PRESENTER_OK);
  CHECK(host.subviews.lastObject == chrome);
  [chrome removeFromSuperview];

  Reports reports;
  const rdx_frame_reports core_reports = CoreReportsFor(reports);
  rdx_frame_sink core{};
  rdx_presenter_sink_frame_sink(sink, &core);
  core.attached(core.sink, &core_reports);
  // The screen's refresh rate reaches the core, from the display's link.
  const uint32_t screen_hz = static_cast<uint32_t>(window.windowScene.screen.maximumFramesPerSecond);
  CHECK(SpinUntil(5, [&] { return reports.Locked([&] { return !reports.refresh_hz.empty(); }); }));
  CHECK(reports.Locked([&] { return reports.refresh_hz == std::vector<uint32_t>{screen_hz}; }));

  core.attempt_began(core.sink, 1);
  const int64_t base = OwnerClock();
  for (uint32_t i = 0; i < units.size(); ++i) {
    const rdx_frame frame = CoreFrame(i + 1, units[i]);
    core.frame(core.sink, &frame);
    CHECK(SpinUntil(10, [&] {
      return reports.Locked([&] { return reports.decoded.size() == i + 1 || !reports.failed.empty() || !reports.key_requests.empty(); });
    }));
  }
  core.attempt_presenting(core.sink, 1);
  CHECK(reports.Locked([&] { return reports.decoded.size() == units.size() && reports.failed.empty() && reports.key_requests.empty(); }));
  CHECK(SpinUntil(10, [&] { return reports.Locked([&] { return !reports.presented.empty(); }); }));
  reports.Locked([&] {
    for (const Presented& frame : reports.presented) CHECK(frame.frame_id >= 1 && frame.frame_id <= units.size() && frame.presented_us >= base);
  });
  CHECK(SpinUntil(5, [&] { return Stats(presenter).shown == 1; }));

  // On the screen: the light half above the dark one inside the layout's rectangle, the host view's black in the hole and
  // above and below the picture.
  const double middle = layout.x + layout.width / 2, end = layout.y + layout.height;
  const CGPoint top = [host convertPoint:CGPointMake(middle, layout.y + layout.height / 4) toView:window];
  const CGPoint bottom = [host convertPoint:CGPointMake(middle, layout.y + layout.height * 3 / 4) toView:window];
  const CGPoint above = [host convertPoint:CGPointMake(middle, layout.y / 2) toView:window];
  const CGPoint below = [host convertPoint:CGPointMake(middle, (end + host.bounds.size.height) / 2) toView:window];
  const CGPoint holed = [host convertPoint:CGPointMake(hole.x + hole.width / 2, hole.y + hole.height / 2) toView:window];
  Snapshot screen;
  const bool pictured = SpinUntil(5, [&] {
    screen = SnapshotOf(window);
    return Near(screen.Level(top), ScreenLevel(kTopLuma)) && Near(screen.Level(bottom), ScreenLevel(kBottomLuma)) &&
           screen.Level(holed) == 0;
  });
  CHECK(pictured);
  if (!pictured)
    std::fprintf(stderr, "screen levels: top %d bottom %d (expected %.0f and %.0f), hole %d, below %d\n", screen.Level(top),
                 screen.Level(bottom), ScreenLevel(kTopLuma), ScreenLevel(kBottomLuma), screen.Level(holed), screen.Level(below));
  CHECK(layout.y > 1 && screen.Level(above) == 0 && screen.Level(below) == 0);

  // Zoomed in, the picture reaches far beyond the host view. Its frame is smaller than the view, so the drawable fills
  // the host view's pixels in the picture's shape and no more, and is not made again for another zoom; the layer
  // enlarges it to where the layout puts the picture, so the light top half lies under the picture's top left.
  rdx_presenter_layout zoomed = layout;
  zoomed.holes = nullptr;
  zoomed.hole_count = 0;
  zoomed.width = layout.width * 4;
  zoomed.height = layout.height * 4;
  CHECK(rdx_presenter_set_layout(presenter, &zoomed) == RDX_PRESENTER_OK);
  const CGSize limit = CGSizeMake(std::round(host.bounds.size.width * scale), std::round(host.bounds.size.height * scale));
  const CGSize capped = metal.drawableSize;
  CHECK(capped.width <= limit.width && capped.height <= limit.height);
  CHECK(capped.width >= limit.width - 1 || capped.height >= limit.height - 1);
  CHECK(std::fabs(capped.width / capped.height - layout.width / layout.height) < 0.01);
  zoomed.width = layout.width * 3;
  zoomed.height = layout.height * 3;
  CHECK(rdx_presenter_set_layout(presenter, &zoomed) == RDX_PRESENTER_OK);
  CHECK(CGSizeEqualToSize(metal.drawableSize, capped));
  const CGPoint corner = [host convertPoint:CGPointMake(layout.x + layout.width / 2, layout.y + layout.height / 2) toView:window];
  const bool enlarged = SpinUntil(5, [&] {
    screen = SnapshotOf(window);
    return Near(screen.Level(corner), ScreenLevel(kTopLuma));
  });
  CHECK(enlarged);
  if (!enlarged) std::fprintf(stderr, "zoomed level %d (expected %.0f)\n", screen.Level(corner), ScreenLevel(kTopLuma));
  CHECK(rdx_presenter_set_layout(presenter, &layout) == RDX_PRESENTER_OK);

  // The host view leaves its window: the picture hides, and stays hidden when the view comes back.
  UIView* parent = host.superview;
  [host removeFromSuperview];
  CHECK(SpinUntil(5, [&] { return Stats(presenter).shown == 0; }));
  [parent addSubview:host];
  const rdx_frame again = CoreFrame(static_cast<uint32_t>(units.size()) + 1, units[1]);
  core.frame(core.sink, &again);
  SpinUntil(0.5, [] { return false; });
  CHECK(Stats(presenter).shown == 0);

  // Close takes the display's view out of the host view, in the frame sink's shutdown order.
  rdx_presenter_close(presenter);
  CHECK(host.subviews.count == before && ![host.subviews containsObject:shown]);
  rdx_presenter_sink_destroy(sink);
  controller.additionalSafeAreaInsets = UIEdgeInsetsZero;
  [controller.view layoutIfNeeded];
}

}  // namespace

@interface RDXTestScene : UIResponder <UIWindowSceneDelegate>
@property(nonatomic, strong) UIWindow* window;
@end

@implementation RDXTestScene {
  UIViewController* _controller;
  UIView* _host;
}

- (void)scene:(UIScene*)scene willConnectToSession:(UISceneSession*)session options:(UISceneConnectionOptions*)options {
  self.window = [[UIWindow alloc] initWithWindowScene:(UIWindowScene*)scene];
  _controller = [UIViewController new];
  _controller.view.backgroundColor = UIColor.blackColor;
  _host = [[UIView alloc] initWithFrame:_controller.view.bounds];
  _host.autoresizingMask = UIViewAutoresizingFlexibleWidth | UIViewAutoresizingFlexibleHeight;
  _host.backgroundColor = UIColor.blackColor;
  [_controller.view addSubview:_host];
  self.window.rootViewController = _controller;
  [self.window makeKeyAndVisible];
  // From a timer, not the main queue: the cases turn the run loop, and the main queue's blocks must run meanwhile.
  [self performSelector:@selector(runCases) withObject:nil afterDelay:0.5];
}

- (void)runCases {
  const std::vector<AccessUnit> units = Encode(3);
  if (units.size() != 3 || !units[0].key || units[1].key || units[2].key) {
    std::fprintf(stderr, "the VideoToolbox encoder gave no test stream (%zu units)\n", units.size());
    ++failures;
  } else {
    TheDisplayIsMadeOnlyForAViewInAWindowOnTheMainThread(_host);
    TheFitLayoutKeepsThePictureInTheSafeAreaOnThePixelGrid(_controller, _host);
    APictureThroughTheFrameSinkShowsOnTheScreen(self.window, _controller, _host, units);
  }
  if (failures) std::fprintf(stderr, "%d check(s) failed\n", failures);
  else std::printf("presenter ios: ok\n");
  std::fflush(stdout);
  std::fflush(stderr);
  exit(failures ? 1 : 0);
}
@end

@interface RDXTestApp : UIResponder <UIApplicationDelegate>
@end

@implementation RDXTestApp
- (UISceneConfiguration*)application:(UIApplication*)application
    configurationForConnectingSceneSession:(UISceneSession*)session
                                   options:(UISceneConnectionOptions*)options {
  UISceneConfiguration* configuration = [[UISceneConfiguration alloc] initWithName:@"test" sessionRole:session.role];
  configuration.delegateClass = [RDXTestScene class];
  return configuration;
}
@end

int main(int argc, char** argv) {
  @autoreleasepool {
    return UIApplicationMain(argc, argv, nil, NSStringFromClass([RDXTestApp class]));
  }
}
