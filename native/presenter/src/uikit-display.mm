// The presenter library's UIKit part (rdx_presenter_uikit.h, docs/native-presenter.md): the presenter's view over a host
// view, the display interface of rdx_presenter.h for it with refresh stamps from a CADisplayLink of the window's screen,
// and the layout that fits a picture into the host view's safe area. On a variable-refresh screen the same link asks for
// the stream's frame rate while frames arrive and pauses while the stream is still (frame-rate-hint.h). Everything here
// runs on the main thread, the display link's callbacks included, except the frame-drawn hook (the render queue).
#import <QuartzCore/QuartzCore.h>
#import <UIKit/UIKit.h>

#include <algorithm>
#include <atomic>
#include <cmath>

#include "frame-rate-hint.h"
#include "rdx_presenter_uikit.h"
#include "video.h"

// Takes no touch and is hidden from accessibility: touches, gestures, focus and VoiceOver stay with the views underneath.
@interface RDXUIKitPresenterView : UIView
@property(nonatomic, copy) void (^windowLost)(void);
@property(nonatomic, strong) CALayer* container;
@end

@implementation RDXUIKitPresenterView
- (UIView*)hitTest:(CGPoint)point withEvent:(UIEvent*)event { return nil; }
- (BOOL)isAccessibilityElement { return NO; }
- (BOOL)accessibilityElementsHidden { return YES; }
// The container fills the view, which follows the host view's size.
- (void)layoutSublayersOfLayer:(CALayer*)layer {
  [super layoutSublayersOfLayer:layer];
  if (layer != self.layer || !_container) return;
  [CATransaction begin];
  [CATransaction setDisableActions:YES];
  _container.frame = layer.bounds;
  [CATransaction commit];
}
- (void)willMoveToWindow:(UIWindow*)window {
  if (!window && self.window && self.windowLost) self.windowLost();
  [super willMoveToWindow:window];
}
@end

namespace {

UIScreen* ScreenOf(UIView* view) {
  UIWindow* window = view.window;
  return window.windowScene.screen ?: window.screen;
}

// The screen's nominal refresh period, never the link's current frame interval, which follows what the system and the
// app ask for (a 120 Hz screen shows 60 frames a second without CADisableMinimumFrameDurationOnPhone).
double NominalPeriodUs(UIScreen* screen, CADisplayLink* link) {
  if (screen.maximumFramesPerSecond > 0) return 1e6 / static_cast<double>(screen.maximumFramesPerSecond);
  return link.duration > 0 ? link.duration * 1e6 : 0;
}

int64_t NowUs() { return std::llround(CACurrentMediaTime() * 1e6); }

}  // namespace

@interface RDXUIKitDisplay : NSObject
- (instancetype)initWithHostView:(UIView*)host;
- (void)attach:(bool)attach presenter:(rdx_presenter*)presenter layer:(CALayer*)layer metal:(CAMetalLayer*)metal;
- (void)setRefreshStamps:(bool)started;
- (bool)isVariableRefresh;
- (CGFloat)scale;
- (void)willLayout;
- (void)followFrameRate:(CADisplayLink*)link screen:(UIScreen*)screen;
@end

// The display link's target: CADisplayLink keeps its target, so it is this small object and not the display.
@interface RDXRefreshTarget : NSObject
- (instancetype)initWithPresenter:(rdx_presenter*)presenter screen:(UIScreen*)screen display:(RDXUIKitDisplay*)display;
- (void)refresh:(CADisplayLink*)link;
@end

@implementation RDXRefreshTarget {
  rdx_presenter* _presenter;
  __weak UIScreen* _screen;
  __weak RDXUIKitDisplay* _display;
}
- (instancetype)initWithPresenter:(rdx_presenter*)presenter screen:(UIScreen*)screen display:(RDXUIKitDisplay*)display {
  if (!(self = [super init])) return nil;
  _presenter = presenter;
  _screen = screen;
  _display = display;
  return self;
}
// Main thread. `targetTimestamp` is the refresh this callback prepares, on the host clock (CACurrentMediaTime's).
- (void)refresh:(CADisplayLink*)link {
  UIScreen* screen = _screen;
  rdx_presenter_display_refresh(_presenter, std::llround(link.targetTimestamp * 1e6), NominalPeriodUs(screen, link));
  [_display followFrameRate:link screen:screen];
}
@end

@implementation RDXUIKitDisplay {
  __weak UIView* _host;
  RDXUIKitPresenterView* _view;
  rdx_presenter* _presenter;  // from the attach until the display is released
  bool _stamping;
  CADisplayLink* _link;
  __weak UIScreen* _linkScreen;
  id _modeObserver;
  __weak RDXMetalLayer* _metal;  // told of each drawable while attached
  rdx_present::FrameCadence _cadence;
  CAFrameRateRange _asked;
  std::atomic<bool> _linkPaused;
}

- (instancetype)initWithHostView:(UIView*)host {
  if (!(self = [super init])) return nil;
  _host = host;
  _linkPaused.store(false, std::memory_order_relaxed);
  return self;
}

- (void)dealloc {
  [_link invalidate];
  if (_modeObserver) [NSNotificationCenter.defaultCenter removeObserver:_modeObserver];
}

- (void)attach:(bool)attach presenter:(rdx_presenter*)presenter layer:(CALayer*)layer metal:(CAMetalLayer*)metal {
  if (!attach) {
    _metal.drawn = nil;
    _metal.frameQueued = nil;
    _metal.displayLinkPaced = NO;
    _metal = nil;
    _view.windowLost = nil;
    [_view.container removeFromSuperlayer];
    [_view removeFromSuperview];
    _view = nil;
    return;
  }
  UIView* host = _host;
  _presenter = presenter;
  _view = [[RDXUIKitPresenterView alloc] initWithFrame:host.bounds];
  _view.userInteractionEnabled = NO;
  _view.opaque = NO;
  _view.backgroundColor = nil;
  _view.autoresizingMask = UIViewAutoresizingFlexibleWidth | UIViewAutoresizingFlexibleHeight;
  _view.container = layer;
  [CATransaction begin];
  [CATransaction setDisableActions:YES];
  // The portable part flips its container for AppKit's bottom-left layers; a UIKit layer's origin is already at the top
  // left, so the flip would put the layout's y from the bottom.
  layer.geometryFlipped = NO;
  layer.frame = _view.layer.bounds;
  [_view.layer addSublayer:layer];
  [CATransaction commit];
  _view.windowLost = ^{ rdx_presenter_display_lost(presenter); };
  [host addSubview:_view];
  if ([metal isKindOfClass:[RDXMetalLayer class]]) {
    _metal = (RDXMetalLayer*)metal;
    _metal.displayLinkPaced = _stamping && _link != nil;
    __weak RDXUIKitDisplay* weakSelf = self;
    _metal.drawn = ^{
      RDXUIKitDisplay* strong = weakSelf;
      if (strong && strong->_cadence.Drawn(NowUs())) dispatch_async(dispatch_get_main_queue(), ^{ [weakSelf wakeLink]; });
    };
    _metal.frameQueued = ^{
      RDXUIKitDisplay* strong = weakSelf;
      if (strong && strong->_linkPaused.load(std::memory_order_seq_cst)) {
        dispatch_async(dispatch_get_main_queue(), ^{ [weakSelf wakeLink]; });
      }
    };
  }
}

- (CGFloat)scale {
  UIScreen* screen = ScreenOf(_host);
  return screen ? screen.nativeScale : 0;
}

// Apple's screens above 60 Hz are ProMotion, whose refresh adapts to what is shown.
- (bool)isVariableRefresh { return ScreenOf(_host).maximumFramesPerSecond > 60; }

// ---- Refresh stamps (docs/direct.md §11.6): a display link of the window's screen, on the main run loop ----

- (void)setRefreshStamps:(bool)started {
  if (!started) {
    if (_modeObserver) [NSNotificationCenter.defaultCenter removeObserver:_modeObserver];
    _modeObserver = nil;
    _stamping = false;
    [_link invalidate];  // on the main thread, which its callbacks run on: none runs now and none comes
    _link = nil;
    _linkPaused.store(false, std::memory_order_seq_cst);
    _metal.displayLinkPaced = NO;
    return;
  }
  if (_stamping || !_presenter) return;
  _stamping = true;
  [self linkTo:ScreenOf(_host)];
  __weak RDXUIKitDisplay* weakSelf = self;
  _modeObserver = [NSNotificationCenter.defaultCenter addObserverForName:UIScreenModeDidChangeNotification object:nil
                                                                   queue:NSOperationQueue.mainQueue
                                                              usingBlock:^(NSNotification*) { [weakSelf followDisplay]; }];
}

// A link of `screen`'s, replacing the one before. Without a screen, glass times stay unknown (0).
- (void)linkTo:(UIScreen*)screen {
  [_link invalidate];
  _link = nil;
  _linkScreen = screen;
  _asked = {};  // a new link is asked again
  _linkPaused.store(false, std::memory_order_seq_cst);
  if (!screen) {
    _metal.displayLinkPaced = NO;
    return;
  }
  RDXRefreshTarget* target = [[RDXRefreshTarget alloc] initWithPresenter:_presenter screen:screen display:self];
  _link = [screen displayLinkWithTarget:target selector:@selector(refresh:)];
  [_link addToRunLoop:NSRunLoop.mainRunLoop forMode:NSRunLoopCommonModes];
  _metal.displayLinkPaced = YES;
}

// A layout comes only when the geometry changes, so a move to another screen, or a change of a screen's mode, is
// followed here too.
- (void)followDisplay {
  if (!_presenter || !_host.window) return;
  UIScreen* screen = ScreenOf(_host);
  const bool moved = screen != _linkScreen;
  if (moved && _stamping) [self linkTo:screen];
  else if (moved) _linkScreen = screen;
  _cadence.DisplayChanged();
  rdx_presenter_display_changed(_presenter, moved ? 1 : 0);
}

- (void)willLayout { [self followDisplay]; }

// ---- The frame rate a variable-refresh screen is asked for (frame-rate-hint.h) ----

// After each stamp. A fixed-refresh screen is never asked and its link never pauses, since its stamps give glass times;
// on a variable-refresh screen, where glass is the presented time, the link pauses while the stream is still.
- (void)followFrameRate:(CADisplayLink*)link screen:(UIScreen*)screen {
  const double maximum = screen && [self isVariableRefresh] ? static_cast<double>(screen.maximumFramesPerSecond) : 0;
  NSProcessInfo* process = NSProcessInfo.processInfo;
  const bool conserve = _metal.harmonicStepDown || process.isLowPowerModeEnabled ||
                        process.thermalState >= NSProcessInfoThermalStateSerious;
  const rdx_present::FrameRateHint hint = _cadence.Hint(NowUs(), maximum, _metal.frameRateCap, conserve);
  if (hint.state == rdx_present::FrameRateState::kSleeping) {
    if (!_metal.hasPendingFrames) {
      _linkPaused.store(true, std::memory_order_seq_cst);
      link.paused = YES;
      // Re-check after setting _linkPaused so a concurrent enqueue cannot miss waking the display link.
      if (_metal.hasPendingFrames) {
        link.paused = NO;
        _linkPaused.store(false, std::memory_order_seq_cst);
      }
    }
  }
  if (hint.state != rdx_present::FrameRateState::kAsking) return;
  const CAFrameRateRange range = CAFrameRateRangeMake(hint.minimum, hint.maximum, hint.preferred);
  if (!CAFrameRateRangeIsEqualToRange(range, _asked)) link.preferredFrameRateRange = _asked = range;
}

// A frame was drawn or queued while the link slept.
- (void)wakeLink {
  if (_stamping && _link) {
    _linkPaused.store(false, std::memory_order_seq_cst);
    _link.paused = NO;
  }
}
@end

namespace {

RDXUIKitDisplay* Display(void* context) { return (__bridge RDXUIKitDisplay*)context; }

void AttachLayer(void* context, rdx_presenter* presenter, void* layer, void* metal_layer, int32_t attach) {
  [Display(context) attach:attach != 0 presenter:presenter layer:(__bridge CALayer*)layer metal:(__bridge CAMetalLayer*)metal_layer];
}
void SetRefreshStamps(void* context, int32_t started) { [Display(context) setRefreshStamps:started != 0]; }
int32_t IsVariableRefresh(void* context) { return [Display(context) isVariableRefresh] ? 1 : 0; }
double Scale(void* context) { return [Display(context) scale]; }
void WillLayout(void* context) { [Display(context) willLayout]; }
void Release(void* context) { (void)CFBridgingRelease(context); }

// The view behind a pointer, or nil when it is none.
UIView* ViewOf(void* pointer) {
  id object = (__bridge id)pointer;
  return [object isKindOfClass:[UIView class]] ? (UIView*)object : nil;
}

}  // namespace

int32_t rdx_presenter_uikit_display(void* host_view, rdx_presenter_display* out_display) {
  if (!host_view || !out_display || ![NSThread isMainThread]) return RDX_PRESENTER_INVALID_ARGUMENT;
  UIView* host = ViewOf(host_view);
  if (!host || !host.window) return RDX_PRESENTER_INVALID_ARGUMENT;
  RDXUIKitDisplay* display = [[RDXUIKitDisplay alloc] initWithHostView:host];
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

int32_t rdx_presenter_uikit_fit_layout(void* host_view, uint32_t picture_width, uint32_t picture_height,
                                       rdx_presenter_layout* out_layout) {
  if (!host_view || !out_layout || picture_width == 0 || picture_height == 0 || ![NSThread isMainThread])
    return RDX_PRESENTER_INVALID_ARGUMENT;
  UIView* host = ViewOf(host_view);
  if (!host) return RDX_PRESENTER_INVALID_ARGUMENT;
  UIScreen* screen = ScreenOf(host);
  if (!screen || !(screen.nativeScale > 0)) return RDX_PRESENTER_INVALID_STATE;
  const double scale = screen.nativeScale;
  // The safe area in whole pixels, its edges rounded inwards.
  const CGRect area = UIEdgeInsetsInsetRect(host.bounds, host.safeAreaInsets);
  const double left = std::ceil(CGRectGetMinX(area) * scale), top = std::ceil(CGRectGetMinY(area) * scale);
  const double width = std::floor(CGRectGetMaxX(area) * scale) - left, height = std::floor(CGRectGetMaxY(area) * scale) - top;
  if (!(width >= 1 && height >= 1)) return RDX_PRESENTER_INVALID_STATE;
  // As large as fits, in whole pixels, centred on a pixel. The fit's own rounding must not lose the pixel it fills.
  const double fit = std::min(width / picture_width, height / picture_height);
  const auto pixels = [&](uint32_t size, double room) { return std::clamp(std::floor(size * fit + 1e-6), 1.0, room); };
  const double shown_width = pixels(picture_width, width), shown_height = pixels(picture_height, height);
  *out_layout = {};
  out_layout->struct_size = sizeof(*out_layout);
  out_layout->visible = 1;
  out_layout->x = (left + std::floor((width - shown_width) / 2)) / scale;
  out_layout->y = (top + std::floor((height - shown_height) / 2)) / scale;
  out_layout->width = shown_width / scale;
  out_layout->height = shown_height / scale;
  out_layout->zoom = 1;
  return RDX_PRESENTER_OK;
}
