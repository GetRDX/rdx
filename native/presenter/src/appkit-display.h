// The presenter library's AppKit part, for Objective-C++ users inside the repository (it was written for the
// retired Electron addon's encoded-frame tee): the view a presenter's layer shows in, above a window's content view's other views. The C
// interface for everyone else is rdx_presenter_appkit.h.
#pragma once

#import <AppKit/AppKit.h>
#import <QuartzCore/QuartzCore.h>

// Hit-test transparent, never first responder, hidden from accessibility: mouse, scroll, keys, focus and cursor
// stay with the views underneath.
@interface RDXPresenterView : NSView
@property(nonatomic, copy) void (^windowLost)(void);
@end

// One presenter view in a window's content view: parenting, its order among the sibling views and the scale.
// Main thread.
@interface RDXHostView : NSObject
// Nil until a layer is attached.
@property(nonatomic, readonly) RDXPresenterView* view;
- (instancetype)initWithContentView:(NSView*)content;
// Pixels per point of the window; 0 while the view (the content view, before a layer is attached) is in none.
- (CGFloat)scale;
// Shows `container` (a layer stack's, video.h) in a new view above the content view's other views, and turns
// display sync off on its Metal layer. From macOS 14, while a layer stack's Metal layer (RDXMetalLayer) shows, asks a
// variable-refresh display for the rate its drawables are presented at (frame-rate-hint.h).
- (void)attach:(CALayer*)container metal:(CAMetalLayer*)metal;
// Stay above views added later.
- (void)raise;
- (void)remove;
@end
