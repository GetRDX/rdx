#import <AppKit/AppKit.h>
#import <CoreGraphics/CoreGraphics.h>
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static const NSUInteger RecordLimit = 2048;
static volatile sig_atomic_t stopSignal;
static BOOL outputFailed;

static void receiveSignal(int value) { stopSignal = value; }

static void emitJSON(NSDictionary *record) {
    NSMutableData *data = [[NSJSONSerialization dataWithJSONObject:record
        options:NSJSONWritingSortedKeys error:NULL] mutableCopy];
    [data appendBytes:"\n" length:1];
    if (data == nil || write(STDOUT_FILENO, data.bytes, data.length) != (ssize_t)data.length) {
        outputFailed = YES;
    }
}

static void emitExited(void) {
    @autoreleasepool {
        emitJSON(@{@"schema_version": @1, @"event": @"exited"});
    }
}

static NSDictionary *rectJSON(CGRect rect) {
    return @{@"x": @(rect.origin.x), @"y": @(rect.origin.y),
             @"width": @(rect.size.width), @"height": @(rect.size.height)};
}

@interface InputView : NSView
@property(nonatomic) BOOL drewFrame;
@end

@implementation InputView
- (BOOL)acceptsFirstResponder { return YES; }
- (BOOL)isOpaque { return YES; }
- (BOOL)isFlipped { return YES; }
- (void)drawRect:(NSRect)dirtyRect {
    (void)dirtyRect;
    [[NSColor colorWithSRGBRed:0.08 green:0.12 blue:0.2 alpha:1] setFill];
    NSRectFill(self.bounds);
    [[NSColor colorWithSRGBRed:0.15 green:0.6 blue:0.7 alpha:1] setFill];
    NSRectFill(NSInsetRect(self.bounds, NSWidth(self.bounds) / 4, NSHeight(self.bounds) / 4));
    [@"RDX synthetic input target\nA, Shift+B, pointer, buttons, and wheel\nEscape closes this window. It expires within 60 seconds."
        drawAtPoint:NSMakePoint(40, 40)
        withAttributes:@{NSFontAttributeName: [NSFont systemFontOfSize:24],
                         NSForegroundColorAttributeName: NSColor.whiteColor}];
    self.drewFrame = YES;
}
@end

@interface InputWindow : NSWindow
@property(nonatomic, strong) NSMutableIndexSet *heldKeys;
@property(nonatomic, strong) NSMutableIndexSet *heldButtons;
@property(nonatomic) NSUInteger recordCount;
@property(nonatomic) NSUInteger modifierFlags;
@property(nonatomic) BOOL ready;
@property(nonatomic, copy) NSString *stopReason;
@property(nonatomic, copy) NSDictionary *rejectedKey;
@property(nonatomic) CGRect displayBounds;
@property(nonatomic) NSTimeInterval started;
- (void)stop:(NSString *)reason;
@end

@implementation InputWindow
- (BOOL)canBecomeKeyWindow { return YES; }
- (BOOL)canBecomeMainWindow { return YES; }
- (void)stop:(NSString *)reason {
    if (self.stopReason != nil) return;
    self.stopReason = reason;
    [NSApp terminate:nil];
}
- (void)sendEvent:(NSEvent *)event {
    if (event.window != self) {
        [super sendEvent:event];
        return;
    }
    if (!self.ready || self.stopReason != nil) return;
    NSMutableDictionary *record = [@{@"schema_version": @1, @"event": @"input"} mutableCopy];
    NSEventModifierFlags flags = event.modifierFlags & NSEventModifierFlagDeviceIndependentFlagsMask;
    BOOL keyEvent = event.type == NSEventTypeKeyDown || event.type == NSEventTypeKeyUp ||
                    event.type == NSEventTypeFlagsChanged;
    if (keyEvent) {
        if (event.keyCode == 53) {
            [self stop:@"escape"];
            return;
        }
        BOOL shift = event.keyCode == 56 || event.keyCode == 60;
        NSString *rejection = nil;
        if ((event.type == NSEventTypeFlagsChanged && !shift) ||
            (event.type != NSEventTypeFlagsChanged && event.keyCode != 0 && event.keyCode != 11)) {
            rejection = @"unsupported_key";
        } else if (flags & ~NSEventModifierFlagShift) {
            rejection = @"unsupported_modifiers";
        }
        if (rejection != nil) {
            NSString *eventType = @"flags_changed";
            if (event.type == NSEventTypeKeyDown) eventType = @"key_down";
            else if (event.type == NSEventTypeKeyUp) eventType = @"key_up";
            CGEventRef nativeEvent = event.CGEvent;
            self.rejectedKey = @{@"event_type": eventType, @"key_code": @(event.keyCode),
                @"source_pid": nativeEvent == NULL ? NSNull.null :
                    @(CGEventGetIntegerValueField(nativeEvent, kCGEventSourceUnixProcessID))};
            [self stop:rejection];
            return;
        }
        BOOL down = shift ? ((flags & NSEventModifierFlagShift) &&
                              ![self.heldKeys containsIndex:event.keyCode]) : event.type == NSEventTypeKeyDown;
        if (down) [self.heldKeys addIndex:event.keyCode];
        else [self.heldKeys removeIndex:event.keyCode];
        record[@"kind"] = @"key";
        record[@"key_code"] = @(event.keyCode);
        NSString *transition = down ? @"down" : @"up";
        if (!shift && down && event.isARepeat) transition = @"repeat";
        record[@"transition"] = transition;
    } else {
        NSString *kind = nil;
        NSString *transition = nil;
        switch (event.type) {
            case NSEventTypeLeftMouseDown: case NSEventTypeRightMouseDown: case NSEventTypeOtherMouseDown:
                kind = @"button"; transition = @"down"; break;
            case NSEventTypeLeftMouseUp: case NSEventTypeRightMouseUp: case NSEventTypeOtherMouseUp:
                kind = @"button"; transition = @"up"; break;
            case NSEventTypeMouseMoved:
                kind = @"move"; break;
            case NSEventTypeLeftMouseDragged: case NSEventTypeRightMouseDragged: case NSEventTypeOtherMouseDragged:
                kind = @"drag"; break;
            case NSEventTypeScrollWheel:
                kind = @"wheel"; break;
            default:
                [super sendEvent:event];
                return;
        }
        NSPoint point = [self.contentView convertPoint:event.locationInWindow fromView:nil];
        record[@"kind"] = kind;
        record[@"x"] = @(point.x);
        record[@"y"] = @(point.y);
        record[@"quartz_x"] = @(self.displayBounds.origin.x + point.x);
        record[@"quartz_y"] = @(self.displayBounds.origin.y + point.y);
        if ([kind isEqualToString:@"button"] || [kind isEqualToString:@"drag"]) {
            if (event.buttonNumber < 0 || event.buttonNumber > 2) {
                [self stop:@"unsupported_button"];
                return;
            }
            record[@"button"] = @(event.buttonNumber);
            if (transition != nil) {
                record[@"transition"] = transition;
                if ([transition isEqualToString:@"down"]) [self.heldButtons addIndex:event.buttonNumber];
                else [self.heldButtons removeIndex:event.buttonNumber];
            }
        }
        if ([kind isEqualToString:@"wheel"]) {
            record[@"delta_x"] = @(event.scrollingDeltaX);
            record[@"delta_y"] = @(event.scrollingDeltaY);
            record[@"precise"] = @(event.hasPreciseScrollingDeltas);
            record[@"direction_inverted"] = @(event.isDirectionInvertedFromDevice);
        }
    }
    self.modifierFlags = flags;
    record[@"modifier_flags"] = @(flags);
    record[@"sequence"] = @(++self.recordCount);
    record[@"elapsed_seconds"] = @(NSProcessInfo.processInfo.systemUptime - self.started);
    emitJSON(record);
    if (self.recordCount >= RecordLimit) [self stop:@"record_limit"];
}
@end

static NSArray<NSNumber *> *indexArray(NSIndexSet *indexes) {
    NSMutableArray<NSNumber *> *result = [NSMutableArray array];
    [indexes enumerateIndexesUsingBlock:^(NSUInteger index, BOOL *stop) {
        (void)stop;
        [result addObject:@(index)];
    }];
    return result;
}

@interface InputApp : NSObject <NSApplicationDelegate>
@property(nonatomic) NSUInteger seconds;
@property(nonatomic) NSTimeInterval started;
@property(nonatomic, strong) InputWindow *window;
@property(nonatomic, strong) NSTimer *timer;
@end

@implementation InputApp
- (void)applicationDidFinishLaunching:(NSNotification *)notification {
    (void)notification;
    self.started = NSProcessInfo.processInfo.systemUptime;
    NSScreen *screen = nil;
    CGDirectDisplayID display = CGMainDisplayID();
    for (NSScreen *candidate in NSScreen.screens) {
        if ([candidate.deviceDescription[@"NSScreenNumber"] unsignedIntValue] == display) {
            screen = candidate;
            break;
        }
    }
    self.window = [[InputWindow alloc] initWithContentRect:screen == nil ? NSZeroRect : screen.frame
        styleMask:NSWindowStyleMaskBorderless backing:NSBackingStoreBuffered defer:NO];
    self.window.heldKeys = [NSMutableIndexSet indexSet];
    self.window.started = self.started;
    self.window.heldButtons = [NSMutableIndexSet indexSet];
    self.window.releasedWhenClosed = NO;
    if (screen == nil) {
        [self.window stop:@"display_unavailable"];
        return;
    }
    self.window.displayBounds = CGDisplayBounds(display);
    self.window.opaque = YES;
    self.window.hasShadow = NO;
    self.window.level = NSScreenSaverWindowLevel + 1;
    self.window.collectionBehavior = NSWindowCollectionBehaviorCanJoinAllSpaces |
                                    NSWindowCollectionBehaviorFullScreenAuxiliary;
    self.window.acceptsMouseMovedEvents = YES;
    InputView *view = [[InputView alloc] initWithFrame:NSMakeRect(0, 0, NSWidth(screen.frame), NSHeight(screen.frame))];
    self.window.contentView = view;
    [self.window setFrame:screen.frame display:NO];
    [self.window makeFirstResponder:view];
    [self.window makeKeyAndOrderFront:nil];
    [NSApp activateIgnoringOtherApps:YES];
    [self.window display];
    NSRect windowFrame = self.window.frame;
    NSRect contentBounds = view.bounds;
    __block NSUInteger lastStateInterval = 0;
    self.timer = [NSTimer timerWithTimeInterval:0.02 repeats:YES block:^(NSTimer *timer) {
        (void)timer;
        NSTimeInterval elapsed = NSProcessInfo.processInfo.systemUptime - self.started;
        if (outputFailed) [self.window stop:@"output_failure"];
        else if (stopSignal != 0) [self.window stop:@"signal"];
        else if (elapsed >= self.seconds) [self.window stop:@"timeout"];
        else if (!CGRectEqualToRect(CGDisplayBounds(display), self.window.displayBounds) ||
                 !NSEqualRects(screen.frame, windowFrame) ||
                 !NSEqualRects(self.window.frame, windowFrame) ||
                 !NSEqualRects(view.bounds, contentBounds))
            [self.window stop:@"display_changed"];
        else if (!self.window.ready) {
            if (self.window.visible && view.drewFrame && self.window.keyWindow &&
                self.window.firstResponder == view && NSApp.active) {
                self.window.ready = YES;
                emitJSON(@{@"schema_version": @1, @"event": @"ready", @"seconds": @(self.seconds),
                    @"record_limit": @(RecordLimit), @"display_bounds": rectJSON(self.window.displayBounds),
                    @"content_frame_quartz": rectJSON(self.window.displayBounds),
                    @"window_frame_appkit": rectJSON(NSRectToCGRect(self.window.frame)),
                    @"content_bounds": rectJSON(NSRectToCGRect(view.bounds)),
                    @"key_window": @YES, @"first_responder": @YES, @"active": @YES,
                    @"allowed_key_codes": @[@0, @11, @56, @60],
                    @"synthetic_origin_verified": @NO});
            } else if (elapsed >= 2) [self.window stop:@"focus_unavailable"];
        } else if (!self.window.keyWindow || self.window.firstResponder != view || !NSApp.active)
            [self.window stop:@"focus_lost"];
        NSUInteger stateInterval = (NSUInteger)(elapsed / 0.1);
        if (self.window.ready && self.window.stopReason == nil &&
            stateInterval > lastStateInterval && stateInterval <= 600) {
            lastStateInterval = stateInterval;
            emitJSON(@{@"schema_version": @1, @"event": @"state",
                @"elapsed_seconds": @(elapsed),
                @"key_window": @(self.window.keyWindow),
                @"first_responder": [NSNumber numberWithBool:self.window.firstResponder == view],
                @"active": @(NSApp.active),
                @"display_bounds": rectJSON(self.window.displayBounds),
                @"content_frame_quartz": rectJSON(self.window.displayBounds),
                @"window_frame_appkit": rectJSON(NSRectToCGRect(self.window.frame)),
                @"content_bounds": rectJSON(NSRectToCGRect(view.bounds)),
                @"held_key_codes": indexArray(self.window.heldKeys),
                @"held_buttons": indexArray(self.window.heldButtons)});
        }
    }];
    [NSRunLoop.mainRunLoop addTimer:self.timer forMode:NSRunLoopCommonModes];
}
- (void)applicationWillTerminate:(NSNotification *)notification {
    (void)notification;
    [self.timer invalidate];
    [self.window orderOut:nil];
    [self.window close];
    NSMutableDictionary *record = [@{@"schema_version": @1, @"event": @"stopped",
        @"reason": self.window.stopReason ?: @"application_terminate",
        @"records": @(self.window.recordCount), @"was_ready": @(self.window.ready),
        @"held_key_codes": indexArray(self.window.heldKeys),
        @"held_buttons": indexArray(self.window.heldButtons),
        @"modifier_flags": @(self.window.modifierFlags),
        @"elapsed_seconds": @(NSProcessInfo.processInfo.systemUptime - self.started)} mutableCopy];
    if (self.window.rejectedKey != nil) record[@"rejected_key"] = self.window.rejectedKey;
    emitJSON(record);
}
@end

int main(int argc, const char *argv[]) {
    NSUInteger seconds = 60;
    if (argc != 1) {
        char *end = NULL;
        errno = 0;
        if (argc != 3 || strcmp(argv[1], "--seconds") != 0 || argv[2][0] < '0' || argv[2][0] > '9') {
            fputs("Usage: remote_input_target [--seconds 1..60]\n", stderr);
            return 2;
        }
        unsigned long value = strtoul(argv[2], &end, 10);
        if (errno != 0 || *end != '\0' || value < 1 || value > 60) {
            fputs("Seconds must be between 1 and 60.\n", stderr);
            return 2;
        }
        seconds = value;
    }
    int outputFlags = fcntl(STDOUT_FILENO, F_GETFL);
    if (outputFlags == -1 || fcntl(STDOUT_FILENO, F_SETFL, outputFlags | O_NONBLOCK) == -1) {
        fputs("Could not configure nonblocking output.\n", stderr);
        return 1;
    }
    if (atexit(emitExited) != 0) {
        fputs("Could not register exit reporting.\n", stderr);
        return 1;
    }
    signal(SIGTERM, receiveSignal);
    signal(SIGINT, receiveSignal);
    signal(SIGPIPE, receiveSignal);
    @autoreleasepool {
        NSApplication *app = NSApplication.sharedApplication;
        [app setActivationPolicy:NSApplicationActivationPolicyAccessory];
        InputApp *delegate = [InputApp new];
        delegate.seconds = seconds;
        app.delegate = delegate;
        [app run];
    }
    return 0;
}
