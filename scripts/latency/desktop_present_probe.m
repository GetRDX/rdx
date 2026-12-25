// Desktop present check for the latency A/B suites (docs/latency.md, "Desktop present check"). Runs as an active
// regular app, opens one borderless 64x64 window at the bottom-left of the main display's visible frame, and presents
// a clear-colour drawable on a CAMetalLayer set up like the presenter library's layer (native/presenter/src/video.mm
// and appkit-display.mm: BGRA8, framebuffer only, no transaction present, display sync off, two drawables,
// next-drawable timeout, opaque, sRGB, backing scale). After WARMUP presents at RATE_HZ it measures MEASURED delays
// from commit to the drawable's presentedTime and prints one JSON line:
//   {"measured": n, "median_ms": x, "p90_ms": x, "slow_share": x}   slow = over SLOW_MS
// With --windows it prints {"onscreen_normal_windows": n} instead: a count of on-screen layer-0 windows. Window names
// and owners are never read. Exits 1 with {"error": ...} when nothing could be measured.
#import <AppKit/AppKit.h>
#import <CoreGraphics/CoreGraphics.h>
#import <Metal/Metal.h>
#import <QuartzCore/QuartzCore.h>
#include <stdlib.h>
#include <string.h>

enum { kWarmup = 10, kMeasured = 100 };
static const double kRateHz = 20;
static const double kSlowMs = 17;
static const CGFloat kSide = 64;
// Every present finishes well within this; a probe that cannot present must still exit.
static const double kDeadlineSeconds = 20;

static int CompareDoubles(const void* a, const void* b) {
  const double x = *(const double*)a, y = *(const double*)b;
  return x < y ? -1 : x > y ? 1 : 0;
}

// Linear interpolation at (n - 1) * q, as the bench's percentiles.
static double Percentile(const double* sorted, int n, double q) {
  const double position = (n - 1) * q;
  const int lower = (int)position;
  const int upper = lower + 1 < n ? lower + 1 : n - 1;
  return sorted[lower] + (sorted[upper] - sorted[lower]) * (position - lower);
}

static int CountNormalWindows(void) {
  CFArrayRef windows = CGWindowListCopyWindowInfo(
      kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements, kCGNullWindowID);
  if (!windows) return -1;
  int count = 0;
  for (CFIndex index = 0; index < CFArrayGetCount(windows); index++) {
    CFDictionaryRef window = CFArrayGetValueAtIndex(windows, index);
    CFNumberRef layer = CFDictionaryGetValue(window, kCGWindowLayer);
    int value = -1;
    if (layer && CFNumberGetValue(layer, kCFNumberIntType, &value) && value == 0) count++;
  }
  CFRelease(windows);
  return count;
}

static CAMetalLayer* PresenterLayer(id<MTLDevice> device, NSWindow* window) {
  CAMetalLayer* layer = [CAMetalLayer layer];
  layer.device = device;
  layer.pixelFormat = MTLPixelFormatBGRA8Unorm;
  layer.framebufferOnly = YES;
  layer.presentsWithTransaction = NO;
  layer.displaySyncEnabled = NO;
  layer.maximumDrawableCount = 2;
  layer.allowsNextDrawableTimeout = YES;
  layer.opaque = YES;
  layer.contentsScale = window.backingScaleFactor;
  CGColorSpaceRef srgb = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
  layer.colorspace = srgb;
  CGColorSpaceRelease(srgb);
  layer.frame = window.contentView.bounds;
  layer.drawableSize = CGSizeMake(kSide * window.backingScaleFactor, kSide * window.backingScaleFactor);
  return layer;
}

static NSWindow* ProbeWindow(void) {
  NSScreen* screen = NSScreen.screens.firstObject ?: NSScreen.mainScreen;
  const NSRect visible = screen.visibleFrame;
  NSWindow* window = [[NSWindow alloc] initWithContentRect:NSMakeRect(visible.origin.x, visible.origin.y, kSide, kSide)
                                                 styleMask:NSWindowStyleMaskBorderless
                                                   backing:NSBackingStoreBuffered
                                                     defer:NO];
  window.releasedWhenClosed = NO;
  window.contentView.wantsLayer = YES;
  return window;
}

static int Fail(const char* reason) {
  printf("{\"error\": \"%s\"}\n", reason);
  return 1;
}

static int Measure(void) {
  [NSApplication sharedApplication];
  [NSApp setActivationPolicy:NSApplicationActivationPolicyRegular];
  [NSApp finishLaunching];
  id<MTLDevice> device = MTLCreateSystemDefaultDevice();
  if (!device) return Fail("no_metal_device");
  id<MTLCommandQueue> queue = [device newCommandQueue];
  NSWindow* window = ProbeWindow();
  CAMetalLayer* layer = PresenterLayer(device, window);
  [window.contentView.layer addSublayer:layer];
  [NSApp activateIgnoringOtherApps:YES];
  [window makeKeyAndOrderFront:nil];

  const int total = kWarmup + kMeasured;
  double* commits = calloc(total, sizeof(double));
  double* presents = calloc(total, sizeof(double));
  if (!commits || !presents) return Fail("no_memory");
  __block int submitted = 0, finished = 0;
  NSTimer* timer = [NSTimer scheduledTimerWithTimeInterval:1.0 / kRateHz repeats:YES block:^(NSTimer* t) {
    if (submitted >= total) { [t invalidate]; return; }
    const int index = submitted++;
    id<CAMetalDrawable> drawable = [layer nextDrawable];
    if (!drawable) { finished++; return; }
    MTLRenderPassDescriptor* pass = [MTLRenderPassDescriptor renderPassDescriptor];
    pass.colorAttachments[0].texture = drawable.texture;
    pass.colorAttachments[0].loadAction = MTLLoadActionClear;
    pass.colorAttachments[0].storeAction = MTLStoreActionStore;
    const double shade = index % 2 ? 0.9 : 0.1;
    pass.colorAttachments[0].clearColor = MTLClearColorMake(shade, shade, shade, 1);
    id<MTLCommandBuffer> buffer = [queue commandBuffer];
    [[buffer renderCommandEncoderWithDescriptor:pass] endEncoding];
    [drawable addPresentedHandler:^(id<MTLDrawable> presented) {
      const double at = presented.presentedTime;
      dispatch_async(dispatch_get_main_queue(), ^{ presents[index] = at; finished++; });
    }];
    [buffer presentDrawable:drawable];
    commits[index] = CACurrentMediaTime();
    [buffer commit];
  }];
  const double deadline = CACurrentMediaTime() + kDeadlineSeconds;
  while (finished < total && CACurrentMediaTime() < deadline) {
    [[NSRunLoop currentRunLoop] runMode:NSDefaultRunLoopMode beforeDate:[NSDate dateWithTimeIntervalSinceNow:0.05]];
  }
  [timer invalidate];
  [window orderOut:nil];

  double delays[kMeasured];
  int measured = 0, slow = 0;
  for (int index = kWarmup; index < total; index++) {
    if (presents[index] <= 0 || commits[index] <= 0) continue;  // never reached the screen
    const double delay = (presents[index] - commits[index]) * 1000;
    delays[measured++] = delay;
    if (delay > kSlowMs) slow++;
  }
  free(commits);
  free(presents);
  if (measured == 0) return Fail("nothing_presented");
  qsort(delays, measured, sizeof(double), CompareDoubles);
  printf("{\"measured\": %d, \"median_ms\": %.3f, \"p90_ms\": %.3f, \"slow_share\": %.4f}\n", measured,
         Percentile(delays, measured, 0.5), Percentile(delays, measured, 0.9), (double)slow / measured);
  return 0;
}

int main(int argc, char** argv) {
  @autoreleasepool {
    if (argc > 1 && strcmp(argv[1], "--windows") == 0) {
      const int count = CountNormalWindows();
      if (count < 0) return Fail("no_window_list");
      printf("{\"onscreen_normal_windows\": %d}\n", count);
      return 0;
    }
    if (argc > 1) return Fail("usage");
    return Measure();
  }
}
