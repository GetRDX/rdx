// The presenter library's AppKit part (rdx_presenter_appkit.h, docs/native-presenter.md): the presenter view above a
// window's content view's other views, the display interface of rdx_presenter.h for it, with refresh stamps from a
// CVDisplayLink on the window's display, and, from macOS 14, a display link that asks a variable-refresh display for the
// stream's frame rate while frames arrive. Everything here runs on the main thread except the CVDisplayLink's callback
// and the frame-drawn hook, which runs on the render queue.
#import "appkit-display.h"

#import <CoreVideo/CoreVideo.h>
#include <mach/mach_time.h>

#include <atomic>
#include <cmath>

#include "frame-rate-hint.h"
#include "rdx_presenter_appkit.h"
#include "video.h"

// Asks the display of `view` for the stream's frame rate while frames are drawn, through a CADisplayLink's
// preferredFrameRateRange (frame-rate-hint.h has the rule), and pauses while the stream is still or the display cannot
// go above 60 Hz, so that it never holds a display at a high rate for a still picture. It presents nothing: frames are
// still presented as they decode. Main thread, except frameDrawn.
API_AVAILABLE(macos(14.0))
@interface RDXFrameRateLink : NSObject
// `metal` holds the viewer's frame-rate cap, read at each ask.
- (instancetype)initWithView:(NSView*)view metal:(RDXMetalLayer*)metal;
// A frame was drawn. Any thread; returns at once.
- (void)frameDrawn;
- (void)invalidate;
@end

@implementation RDXPresenterView
- (NSView*)hitTest:(NSPoint)point { return nil; }
- (BOOL)acceptsFirstResponder { return NO; }
- (BOOL)isFlipped { return YES; }
- (BOOL)isAccessibilityElement { return NO; }
- (BOOL)isAccessibilityHidden { return YES; }
- (NSArray*)accessibilityChildren { return @[]; }
- (void)resetCursorRects {}
- (void)viewWillMoveToWindow:(NSWindow*)window {
  if (!window && self.windowLost) self.windowLost();
  [super viewWillMoveToWindow:window];
}
@end

@implementation RDXHostView {
  __weak NSView* _content;
  __weak RDXMetalLayer* _metal;  // told of each drawable while it shows in the view
  id _frameRateLink;             // an RDXFrameRateLink, from macOS 14
}

- (instancetype)initWithContentView:(NSView*)content {
  if (!(self = [super init])) return nil;
  _content = content;
  return self;
}

- (CGFloat)scale {
  NSWindow* window = (_view ?: _content).window;
  return window ? window.backingScaleFactor : 0;
}

- (void)attach:(CALayer*)container metal:(CAMetalLayer*)metal {
  NSView* content = _content;
  // Measured in the spike (docs/native-presenter.md): with display sync on, a decoded frame reached the screen about
  // two refreshes later; off, the drawable is taken by the next composite.
  metal.displaySyncEnabled = NO;
  _view = [[RDXPresenterView alloc] initWithFrame:content.bounds];
  _view.layer = container;  // Layer-hosting: AppKit leaves the sublayers to us.
  _view.wantsLayer = YES;
  _view.autoresizingMask = NSViewWidthSizable | NSViewHeightSizable;
  [content addSubview:_view positioned:NSWindowAbove relativeTo:nil];
  [self askForFrameRate:metal];
}

// A layer stack's Metal layer tells the link of each drawable it presents, the tee's and Direct media's alike.
- (void)askForFrameRate:(CAMetalLayer*)metal {
  if (@available(macOS 14.0, *)) {
    if (![metal isKindOfClass:[RDXMetalLayer class]]) return;
    RDXFrameRateLink* link = [[RDXFrameRateLink alloc] initWithView:_view metal:(RDXMetalLayer*)metal];
    _frameRateLink = link;
    _metal = (RDXMetalLayer*)metal;
    _metal.drawn = ^{ [link frameDrawn]; };
  }
}

- (void)raise {
  NSView* content = _view.superview;
  // Stay above views added later. A window holds one presenter view since the Electron tee was retired, so there is no
  // other presenter view to keep an order with.
  if (content && content.subviews.lastObject != _view) [content addSubview:_view positioned:NSWindowAbove relativeTo:nil];
}

- (void)remove {
  _metal.drawn = nil;
  _metal = nil;
  if (@available(macOS 14.0, *)) [(RDXFrameRateLink*)_frameRateLink invalidate];
  _frameRateLink = nil;
  _view.windowLost = nil;
  [_view removeFromSuperview];
  _view.layer = nil;
}
@end

// ---- The display interface for a window (rdx_presenter.h) ----

namespace {

// Display stamps are mach host time; in microseconds they are on the clock the presenter's owner supplies.
int64_t HostTimeUs(uint64_t host_time) {
  static const mach_timebase_info_data_t timebase = [] {
    mach_timebase_info_data_t info;
    mach_timebase_info(&info);
    return info;
  }();
  return static_cast<int64_t>(static_cast<__uint128_t>(host_time) * timebase.numer / timebase.denom / 1000);
}

CGDirectDisplayID DisplayOf(NSView* view) {
  NSScreen* screen = view.window.screen ?: NSScreen.mainScreen;
  return static_cast<CGDirectDisplayID>([screen.deviceDescription[@"NSScreenNumber"] unsignedIntValue]);
}

bool VariableRefresh(NSView* view) {
  NSScreen* screen = view.window.screen ?: NSScreen.mainScreen;
  return screen && std::fabs(screen.minimumRefreshInterval - screen.maximumRefreshInterval) > 1e-6;
}

// The display's nominal refresh period, never the rate-scaled one: while a display-sync-off layer presents, the
// rate scalar follows the link's jitter (a 60 Hz display read 12-20 ms).
double NominalPeriodUs(CVDisplayLinkRef link, const CVTimeStamp* output) {
  const CVTime nominal = CVDisplayLinkGetNominalOutputVideoRefreshPeriod(link);
  if (!(nominal.flags & kCVTimeIsIndefinite) && nominal.timeScale > 0 && nominal.timeValue > 0)
    return 1e6 * static_cast<double>(nominal.timeValue) / nominal.timeScale;
  if (output->videoTimeScale > 0 && output->videoRefreshPeriod > 0)
    return 1e6 * static_cast<double>(output->videoRefreshPeriod) / output->videoTimeScale;
  return 0;
}

// Display-link thread. `context` is the presenter the link stamps for: the link is stopped before that presenter
// is freed, and stopping waits for a callback that is running.
CVReturn OnDisplayRefresh(CVDisplayLinkRef link, const CVTimeStamp*, const CVTimeStamp* output, CVOptionFlags, CVOptionFlags*, void* context) {
  if (!(output->flags & kCVTimeStampHostTimeValid)) return kCVReturnSuccess;
  rdx_presenter_display_refresh(static_cast<rdx_presenter*>(context), HostTimeUs(output->hostTime), NominalPeriodUs(link, output));
  return kCVReturnSuccess;
}

}  // namespace

// ---- The frame rate a variable-refresh display is asked for (frame-rate-hint.h) ----

namespace {

int64_t NowUs() { return HostTimeUs(mach_absolute_time()); }

// The most the view's display can refresh at, or 0 when its refresh does not vary: nothing to ask of it.
double VariableMaximumHz(NSView* view) {
  NSScreen* screen = view.window.screen;
  return screen && VariableRefresh(view) ? static_cast<double>(screen.maximumFramesPerSecond) : 0;
}

}  // namespace

// The display link's target: CADisplayLink keeps its target, so it is this small object and not the link's owner.
API_AVAILABLE(macos(14.0))
@interface RDXFrameRateTick : NSObject
@property(nonatomic, weak) RDXFrameRateLink* owner;
- (void)tick:(CADisplayLink*)link;
@end

@interface RDXFrameRateLink ()
- (void)tick;
@end

@implementation RDXFrameRateTick
- (void)tick:(CADisplayLink*)link { [self.owner tick]; }
@end

@implementation RDXFrameRateLink {
  rdx_present::FrameCadence _cadence;
  __weak NSView* _view;
  __weak RDXMetalLayer* _metal;
  CADisplayLink* _link;
  CAFrameRateRange _asked;
  NSArray<id>* _observers;
  std::atomic<bool> _invalidated;
}

- (instancetype)initWithView:(NSView*)view metal:(RDXMetalLayer*)metal {
  if (!(self = [super init])) return nil;
  _view = view;
  _metal = metal;
  RDXFrameRateTick* target = [[RDXFrameRateTick alloc] init];
  target.owner = self;
  // The view's link follows its window to another display by itself, and is not called while the view is on none.
  _link = [view displayLinkWithTarget:target selector:@selector(tick:)];
  _link.paused = YES;  // until the first frame
  [_link addToRunLoop:NSRunLoop.mainRunLoop forMode:NSRunLoopCommonModes];
  __weak RDXFrameRateLink* weakSelf = self;
  NSNotificationCenter* center = NSNotificationCenter.defaultCenter;
  id moved = [center addObserverForName:NSWindowDidChangeScreenNotification object:nil queue:NSOperationQueue.mainQueue
                             usingBlock:^(NSNotification* note) {
                               RDXFrameRateLink* strong = weakSelf;
                               if (strong && note.object == strong->_view.window) [strong displayChanged];
                             }];
  id reconfigured = [center addObserverForName:NSApplicationDidChangeScreenParametersNotification object:nil
                                         queue:NSOperationQueue.mainQueue
                                    usingBlock:^(NSNotification*) { [weakSelf displayChanged]; }];
  _observers = @[ moved, reconfigured ];
  return self;
}

- (void)frameDrawn {
  if (!_cadence.Drawn(NowUs())) return;
  __weak RDXFrameRateLink* weakSelf = self;
  dispatch_async(dispatch_get_main_queue(), ^{ [weakSelf tick]; });
}

// Main thread: from the link, and from the frame that wakes it.
- (void)tick {
  if (_invalidated.load()) return;
  NSProcessInfo* process = NSProcessInfo.processInfo;
  const bool conserve = _metal.harmonicStepDown || process.isLowPowerModeEnabled ||
                        process.thermalState >= NSProcessInfoThermalStateSerious;
  const rdx_present::FrameRateHint hint = _cadence.Hint(NowUs(), VariableMaximumHz(_view), _metal.frameRateCap, conserve);
  if (hint.state != rdx_present::FrameRateState::kAsking) {
    _link.paused = YES;
    return;
  }
  const CAFrameRateRange range = CAFrameRateRangeMake(hint.minimum, hint.maximum, hint.preferred);
  if (!CAFrameRateRangeIsEqualToRange(range, _asked)) _link.preferredFrameRateRange = _asked = range;
  _link.paused = NO;
}

// Another display, or the display's mode changed: a display that could not be asked may be now.
- (void)displayChanged {
  if (_invalidated.load()) return;
  _cadence.DisplayChanged();
}

- (void)invalidate {
  _invalidated = true;
  for (id observer in _observers) [NSNotificationCenter.defaultCenter removeObserver:observer];
  _observers = nil;
  [_link invalidate];  // on the main thread, which its callbacks run on: none runs now and none comes
  _link = nil;
}
@end

@interface RDXAppKitDisplay : NSObject
- (instancetype)initWithContentView:(NSView*)content;
- (void)attach:(bool)attach presenter:(rdx_presenter*)presenter layer:(CALayer*)layer metal:(CAMetalLayer*)metal;
- (void)setRefreshStamps:(bool)started;
- (bool)isVariableRefresh;
- (CGFloat)scale;
- (void)willLayout;
@end

@implementation RDXAppKitDisplay {
  RDXHostView* _host;
  rdx_presenter* _presenter;  // from the attach until the display is released
  CVDisplayLinkRef _displayLink;
  CGDirectDisplayID _display;
  NSArray<id>* _screenObservers;
}

- (instancetype)initWithContentView:(NSView*)content {
  if (!(self = [super init])) return nil;
  _host = [[RDXHostView alloc] initWithContentView:content];
  return self;
}

- (void)dealloc {
  if (_displayLink) CVDisplayLinkRelease(_displayLink);
}

- (void)attach:(bool)attach presenter:(rdx_presenter*)presenter layer:(CALayer*)layer metal:(CAMetalLayer*)metal {
  if (!attach) {
    [_host remove];
    return;
  }
  _presenter = presenter;
  [_host attach:layer metal:metal];
  _host.view.windowLost = ^{ rdx_presenter_display_lost(presenter); };
}

- (CGFloat)scale { return [_host scale]; }
- (bool)isVariableRefresh { return VariableRefresh(_host.view); }

// ---- Glass times (docs/direct.md §11.6): a display link on the window's display, off the main thread ----

- (void)setRefreshStamps:(bool)started {
  if (!started) {
    for (id observer in _screenObservers) [NSNotificationCenter.defaultCenter removeObserver:observer];
    _screenObservers = nil;
    if (_displayLink) CVDisplayLinkStop(_displayLink);  // its callback only updates the presenter's glass clock
    return;
  }
  if (_screenObservers || !_presenter) return;
  _display = DisplayOf(_host.view);
  if (_displayLink) {
    CVDisplayLinkSetCurrentCGDisplay(_displayLink, _display);  // started again: the window may have moved meanwhile
  } else if (CVDisplayLinkCreateWithCGDisplay(_display, &_displayLink) == kCVReturnSuccess) {
    CVDisplayLinkSetOutputCallback(_displayLink, &OnDisplayRefresh, _presenter);
  } else {
    _displayLink = nullptr;  // glass times stay unknown (0)
  }
  if (_displayLink) CVDisplayLinkStart(_displayLink);
  [self observeScreenChanges];
}

// A layout comes only when the geometry changes, so a move to another display of the same scale, or a change of a
// display's mode, is followed here.
- (void)observeScreenChanges {
  __weak RDXAppKitDisplay* weakSelf = self;
  NSNotificationCenter* center = NSNotificationCenter.defaultCenter;
  id moved = [center addObserverForName:NSWindowDidChangeScreenNotification object:nil queue:NSOperationQueue.mainQueue
                             usingBlock:^(NSNotification* note) {
                               RDXAppKitDisplay* strong = weakSelf;
                               if (strong && note.object == strong->_host.view.window) [strong followDisplay];
                             }];
  id reconfigured = [center addObserverForName:NSApplicationDidChangeScreenParametersNotification object:nil
                                         queue:NSOperationQueue.mainQueue
                                    usingBlock:^(NSNotification*) { [weakSelf followDisplay]; }];
  _screenObservers = @[ moved, reconfigured ];
}

- (void)followDisplay {
  NSView* view = _host.view;
  if (!view.window || !_presenter) return;
  const CGDirectDisplayID display = DisplayOf(view);
  const bool moved = display != _display && _displayLink;
  if (moved) _display = display;
  rdx_presenter_display_changed(_presenter, moved ? 1 : 0);
  if (moved) CVDisplayLinkSetCurrentCGDisplay(_displayLink, display);
}

- (void)willLayout {
  [_host raise];
  [self followDisplay];
}
@end

namespace {

RDXAppKitDisplay* Display(void* context) { return (__bridge RDXAppKitDisplay*)context; }

void AttachLayer(void* context, rdx_presenter* presenter, void* layer, void* metal_layer, int32_t attach) {
  [Display(context) attach:attach != 0 presenter:presenter layer:(__bridge CALayer*)layer metal:(__bridge CAMetalLayer*)metal_layer];
}
void SetRefreshStamps(void* context, int32_t started) { [Display(context) setRefreshStamps:started != 0]; }
int32_t IsVariableRefresh(void* context) { return [Display(context) isVariableRefresh] ? 1 : 0; }
double Scale(void* context) { return [Display(context) scale]; }
void WillLayout(void* context) { [Display(context) willLayout]; }
void Release(void* context) { (void)CFBridgingRelease(context); }

}  // namespace

int32_t rdx_presenter_appkit_display(void* content_view, rdx_presenter_display* out_display) {
  if (!content_view || !out_display || ![NSThread isMainThread]) return RDX_PRESENTER_INVALID_ARGUMENT;
  id object = (__bridge id)content_view;
  if (![object isKindOfClass:[NSView class]] || !((NSView*)object).window) return RDX_PRESENTER_INVALID_ARGUMENT;
  RDXAppKitDisplay* display = [[RDXAppKitDisplay alloc] initWithContentView:(NSView*)object];
  *out_display = {};
  out_display->struct_size = sizeof(*out_display);
  out_display->context = (void*)CFBridgingRetain(display);
  out_display->attach_layer = &AttachLayer;
  out_display->set_refresh_stamps = &SetRefreshStamps;
  out_display->is_variable_refresh = &IsVariableRefresh;
  out_display->scale = &Scale;
  out_display->will_layout = &WillLayout;
  out_display->release = &Release;
  return RDX_PRESENTER_OK;
}
