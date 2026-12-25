// Development-only look probe for the pointer-lock programme (docs/superpowers/specs/2026-11-15-guest-pointer-lock-scope.md,
// section 3.2). A stand-in for a game: it reads the mouse the way games do and draws a camera, and it is the instrument
// that checks a driver's known relative-movement sums reached an app unchanged. Never shipped. macOS counterpart of
// look_probe_win.cpp and look_probe_x11.c, which take the same flags and write the same JSON lines.
//
// A borderless, opaque window on the main display shows a ring of 36 numbered stripes (stripe i covers yaw 10*i to
// 10*i+10 degrees; a screen width shows 90 degrees), offset by yaw = k * sum(dx) and pitch = k * sum(dy) over every
// gesture of the run, and the sums as numbers in the middle. A gesture runs from a right press on the window to its
// release. On the press the probe hides the cursor and decouples it from the mouse as WoW does
// (CGDisplayHideCursor, CGAssociateMouseAndMouseCursorPosition(false)); on release it warps the cursor back to the press
// point and couples it again. Movement outside a gesture is only counted into an "idle" line. No key event is read, and
// no global or local event monitor or tap is installed: only this window's own mouse events.
//
// Modes: delta reads each event's integer delta fields (what most Mac games read); hid reads GCMouse (GameController),
// which is expected to see nothing from posted input, and also sums AppKit's integer deltas, so one run shows both.
// Coordinates are CGEvent global display coordinates (points, top-left origin). Times are microseconds of the machine's
// monotonic clock (mach_absolute_time); an NSEvent's own timestamp is on that base. GCMouse has no timestamps, so its
// events are stamped on receipt, and its deltas are logged as GameController reports them, without a sign flip.
//
// Flags: --log PATH (required; JSON lines, truncated) --mode delta|hid --k DEG (yaw degrees per count, default 0.05)
//        --seconds N (exit by itself, default 600) --events (also log every movement event)
//        --coalesce (default off so every posted event is seen; --coalesce keeps AppKit's default, as games run).
// A gesture also ends, with end "focus_lost", when the app resigns active or the window resigns key.
// Build: xcrun clang -fobjc-arc -O2 -framework AppKit -framework GameController -framework QuartzCore look_probe.m -o <bundle>/Contents/MacOS/rdx-look-probe
// (scripts/latency/build_look_probe.sh makes the ad-hoc signed bundle.)
#import <AppKit/AppKit.h>
#import <GameController/GameController.h>
#import <QuartzCore/QuartzCore.h>
#include <mach/mach_time.h>
#include <math.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

static const char *usage = "usage: rdx-look-probe --log PATH [--mode delta|hid] [--k DEG] [--seconds N] [--events] [--coalesce]\n";

enum { TypeMoved, TypeRightDragged, TypeLeftDragged, TypeOtherDragged, TypeCount };
enum { ButtonLeft, ButtonRight, ButtonMiddle, ButtonX1, ButtonX2, ButtonCount };
static const char *const ButtonNames[ButtonCount] = {"left", "right", "middle", "x1", "x2"};
static const char *const TypeNames[TypeCount] = {"mouseMoved", "rightDragged", "leftDragged", "otherDragged"};
static const double ReadyDelaySeconds = 0.5;
static const double StripeDegrees = 10.0, RingDegrees = 360.0, ScreenDegrees = 90.0, PitchLimit = 89.0;
enum { StripeCount = 36 };

static struct {
    FILE *log;
    BOOL isHid, logsEvents, isFinished, isCoalescing;
    double k, seconds;
    // The gesture in progress.
    BOOL isGesture;
    long number;
    CGPoint press;
    uint64_t pressUs;
    unsigned buttons;
    // AppKit's reading of the gesture (the primary one in delta mode).
    long akEvents, akZero, types[TypeCount];
    int64_t akDx, akDy;
    double nsDx, nsDy;
    BOOL hasAk;
    uint64_t akFirstUs, akLastUs;
    CGPoint locFirst, locLast, locMin, locMax;
    // GameController's reading (the primary one in hid mode).
    long gcEvents, gcEdges, gcMice;
    double gcDx, gcDy;
    BOOL hasGc;
    uint64_t gcFirstUs, gcLastUs;
    // Movement outside any gesture, by the mode's primary reading.
    long idleEvents;
    double idleDx, idleDy;
    // Primary sums of finished gestures.
    int64_t totalDx, totalDy;
} P;

static uint64_t monoUs(void) {
    static mach_timebase_info_data_t base;
    if (!base.denom) mach_timebase_info(&base);
    return (uint64_t)((__uint128_t)mach_absolute_time() * base.numer / base.denom / 1000);
}

// NSEvent.timestamp is seconds on the mach_absolute_time base.
static uint64_t eventUs(NSEvent *event) { return (uint64_t)llround(event.timestamp * 1e6); }

static void emit(NSString *line) {
    fprintf(P.log, "%s\n", line.UTF8String);
    fflush(P.log);
}

static NSString *pointJson(CGPoint point) { return [NSString stringWithFormat:@"[%.3f,%.3f]", point.x, point.y]; }

static NSString *optionalUs(BOOL isSet, uint64_t value) {
    return isSet ? [NSString stringWithFormat:@"%llu", value] : @"null";
}

static CGPoint cursorNow(void) {
    CGEventRef probe = CGEventCreate(NULL);
    CGPoint point = probe ? CGEventGetLocation(probe) : CGPointZero;
    if (probe) CFRelease(probe);
    return point;
}

// The primary reading of the gesture in progress.
static void primarySum(int64_t *dx, int64_t *dy, long *events) {
    if (P.isHid) {
        *dx = llround(P.gcDx);
        *dy = llround(P.gcDy);
        *events = P.gcEvents;
    } else {
        *dx = P.akDx;
        *dy = P.akDy;
        *events = P.akEvents;
    }
}

static void flushIdle(void) {
    if (!P.idleEvents) return;
    emit([NSString stringWithFormat:@"{\"event\":\"idle\",\"events\":%ld,\"sum_dx\":%lld,\"sum_dy\":%lld,\"mono_us\":%llu}",
        P.idleEvents, (long long)llround(P.idleDx), (long long)llround(P.idleDy), monoUs()]);
    P.idleEvents = 0;
    P.idleDx = P.idleDy = 0;
}

static void beginGesture(NSEvent *event) {
    flushIdle();
    CGEventRef cg = event.CGEvent;
    P.press = cg ? CGEventGetLocation(cg) : cursorNow();
    P.pressUs = eventUs(event);
    P.number += 1;
    P.isGesture = YES;
    P.buttons = 1u << ButtonRight;
    P.akEvents = P.akZero = P.gcEvents = P.gcEdges = 0;
    memset(P.types, 0, sizeof P.types);
    P.akDx = P.akDy = 0;
    P.nsDx = P.nsDy = P.gcDx = P.gcDy = 0;
    P.hasAk = P.hasGc = NO;
    P.gcMice = (long)GCMouse.mice.count;
    CGDisplayHideCursor(kCGNullDirectDisplay);
    CGAssociateMouseAndMouseCursorPosition(false);
    emit([NSString stringWithFormat:@"{\"event\":\"press\",\"n\":%ld,\"button\":\"right\",\"mono_us\":%llu,\"x\":%.3f,\"y\":%.3f}",
        P.number, P.pressUs, P.press.x, P.press.y]);
}

static NSString *buttonsJson(void) {
    NSMutableArray<NSString *> *names = [NSMutableArray array];
    for (int button = 0; button < ButtonCount; button++) {
        if (P.buttons & (1u << button)) [names addObject:[NSString stringWithFormat:@"\"%s\"", ButtonNames[button]]];
    }
    return [NSString stringWithFormat:@"[%@]", [names componentsJoinedByString:@","]];
}

static void endGesture(const char *end, uint64_t releaseUs) {
    CGPoint atRelease = cursorNow();
    CGWarpMouseCursorPosition(P.press);
    CGAssociateMouseAndMouseCursorPosition(true);
    CGDisplayShowCursor(kCGNullDirectDisplay);
    P.isGesture = NO;
    int64_t dx, dy;
    long events;
    primarySum(&dx, &dy, &events);
    P.totalDx += dx;
    P.totalDy += dy;
    uint64_t first = P.isHid ? P.gcFirstUs : P.akFirstUs, last = P.isHid ? P.gcLastUs : P.akLastUs;
    BOOL hasMove = P.isHid ? P.hasGc : P.hasAk;
    NSMutableString *line = [NSMutableString stringWithFormat:
        @"{\"event\":\"gesture\",\"n\":%ld,\"button\":\"right\",\"events\":%ld,\"sum_dx\":%lld,\"sum_dy\":%lld,"
        "\"first_us\":%@,\"last_us\":%@,\"press_us\":%llu,\"release_us\":%llu,\"buttons_seen\":%@,\"end\":\"%s\","
        "\"ns_sum_dx\":%.3f,\"ns_sum_dy\":%.3f,\"zero_delta_events\":%ld,"
        "\"types\":{\"%s\":%ld,\"%s\":%ld,\"%s\":%ld,\"%s\":%ld},",
        P.number, events, (long long)dx, (long long)dy, optionalUs(hasMove, first), optionalUs(hasMove, last),
        P.pressUs, releaseUs, buttonsJson(), end, P.nsDx, P.nsDy, P.akZero, TypeNames[0], P.types[0], TypeNames[1],
        P.types[1], TypeNames[2], P.types[2], TypeNames[3], P.types[3]];
    if (P.hasAk) {
        [line appendFormat:@"\"loc_first\":%@,\"loc_last\":%@,\"loc_min\":%@,\"loc_max\":%@,", pointJson(P.locFirst),
            pointJson(P.locLast), pointJson(P.locMin), pointJson(P.locMax)];
    } else {
        [line appendString:@"\"loc_first\":null,\"loc_last\":null,\"loc_min\":null,\"loc_max\":null,"];
    }
    if (P.isHid) {
        [line appendFormat:@"\"gc_sum_dx\":%.3f,\"gc_sum_dy\":%.3f,\"gc_events\":%ld,\"appkit_sum_dx\":%lld,"
            "\"appkit_sum_dy\":%lld,\"appkit_events\":%ld,\"gc_mice\":%ld,\"gc_button_edges\":%ld,", P.gcDx, P.gcDy,
            P.gcEvents, (long long)P.akDx, (long long)P.akDy, P.akEvents, P.gcMice, P.gcEdges];
    }
    [line appendFormat:@"\"cursor_at_release\":%@}", pointJson(atRelease)];
    emit(line);
}

static void noteButton(int button, BOOL isDown, uint64_t timeUs) {
    if (isDown && P.isGesture) P.buttons |= 1u << button;
    emit([NSString stringWithFormat:@"{\"event\":\"button\",\"button\":\"%s\",\"down\":%s,\"mono_us\":%llu,\"in_gesture\":%s}",
        ButtonNames[button], isDown ? "true" : "false", timeUs, P.isGesture ? "true" : "false"]);
}

static void appKitMovement(NSEvent *event, int type) {
    CGEventRef cg = event.CGEvent;
    int64_t dx = 0, dy = 0, userData = 0;
    CGPoint location = CGPointZero;
    if (cg) {
        dx = CGEventGetIntegerValueField(cg, kCGMouseEventDeltaX);
        dy = CGEventGetIntegerValueField(cg, kCGMouseEventDeltaY);
        userData = CGEventGetIntegerValueField(cg, kCGEventSourceUserData);
        location = CGEventGetLocation(cg);
    }
    if (!P.isGesture) {
        if (!P.isHid) {
            P.idleEvents += 1;
            P.idleDx += (double)dx;
            P.idleDy += (double)dy;
        }
        return;
    }
    uint64_t when = eventUs(event);
    if (!P.hasAk) {
        P.hasAk = YES;
        P.akFirstUs = when;
        P.locFirst = P.locMin = P.locMax = location;
    }
    P.akLastUs = when;
    P.locLast = location;
    P.locMin = CGPointMake(fmin(P.locMin.x, location.x), fmin(P.locMin.y, location.y));
    P.locMax = CGPointMake(fmax(P.locMax.x, location.x), fmax(P.locMax.y, location.y));
    P.akEvents += 1;
    P.akDx += dx;
    P.akDy += dy;
    P.nsDx += event.deltaX;
    P.nsDy += event.deltaY;
    P.types[type] += 1;
    if (!dx && !dy) P.akZero += 1;
    if (P.logsEvents) {
        emit([NSString stringWithFormat:@"{\"event\":\"move\",\"n\":%ld,\"mono_us\":%llu,\"dx\":%lld,\"dy\":%lld,"
            "\"source\":\"appkit\",\"ns_dx\":%.3f,\"ns_dy\":%.3f,\"type\":\"%s\",\"x\":%.3f,\"y\":%.3f,\"source_user_data\":%lld}",
            P.number, when, (long long)dx, (long long)dy, event.deltaX, event.deltaY, TypeNames[type], location.x, location.y,
            (long long)userData]);
    }
}

// GameController may call its handlers on a queue of its own; the caller hops to the main thread first.
static void gcMovement(uint64_t when, double dx, double dy) {
    if (!P.isGesture) {
        if (P.isHid) {
            P.idleEvents += 1;
            P.idleDx += dx;
            P.idleDy += dy;
        }
        return;
    }
    if (!P.hasGc) {
        P.hasGc = YES;
        P.gcFirstUs = when;
    }
    P.gcLastUs = when;
    P.gcEvents += 1;
    P.gcDx += dx;
    P.gcDy += dy;
    if (P.logsEvents) {
        emit([NSString stringWithFormat:@"{\"event\":\"move\",\"n\":%ld,\"mono_us\":%llu,\"dx\":%.3f,\"dy\":%.3f,\"source\":\"gc\"}",
            P.number, when, dx, dy]);
    }
}

static void watchMouse(GCMouse *mouse) {
    GCMouseInput *input = mouse.mouseInput;
    input.mouseMovedHandler = ^(GCMouseInput *device, float dx, float dy) {
        (void)device;
        uint64_t when = monoUs();
        dispatch_async(dispatch_get_main_queue(), ^{ gcMovement(when, dx, dy); });
    };
    GCControllerButtonInput *buttons[] = {input.leftButton, input.rightButton, input.middleButton};
    for (size_t index = 0; index < sizeof buttons / sizeof buttons[0]; index++) {
        buttons[index].pressedChangedHandler = ^(GCControllerButtonInput *button, float value, BOOL isPressed) {
            (void)button;
            (void)value;
            (void)isPressed;
            dispatch_async(dispatch_get_main_queue(), ^{ if (P.isGesture) P.gcEdges += 1; });
        };
    }
}

static void finish(const char *reason) {
    if (P.isFinished) return;
    P.isFinished = YES;
    if (P.isGesture) endGesture("exit", monoUs());
    flushIdle();
    emit([NSString stringWithFormat:@"{\"event\":\"exit\",\"reason\":\"%s\",\"gestures\":%ld,\"total_dx\":%lld,\"total_dy\":%lld,\"mono_us\":%llu}",
        reason, P.number, (long long)P.totalDx, (long long)P.totalDy, monoUs()]);
    fclose(P.log);
}

@interface LookWindow : NSWindow
@end
@implementation LookWindow
// Borderless windows cannot become key by default, and the probe needs the mouse and a key window.
- (BOOL)canBecomeKeyWindow { return YES; }
- (BOOL)canBecomeMainWindow { return YES; }
// A display-sized window must also cover the menu bar's strip.
- (NSRect)constrainFrameRect:(NSRect)frameRect toScreen:(NSScreen *)screen { (void)screen; return frameRect; }
@end

@interface LookView : NSView
@end
@implementation LookView
- (BOOL)acceptsFirstResponder { return YES; }
- (BOOL)acceptsFirstMouse:(NSEvent *)event { (void)event; return YES; }
- (BOOL)isFlipped { return YES; }
- (void)mouseMoved:(NSEvent *)event { appKitMovement(event, TypeMoved); [self setNeedsDisplay:YES]; }
- (void)rightMouseDragged:(NSEvent *)event { appKitMovement(event, TypeRightDragged); [self setNeedsDisplay:YES]; }
- (void)mouseDragged:(NSEvent *)event { appKitMovement(event, TypeLeftDragged); [self setNeedsDisplay:YES]; }
- (void)otherMouseDragged:(NSEvent *)event { appKitMovement(event, TypeOtherDragged); [self setNeedsDisplay:YES]; }
- (void)rightMouseDown:(NSEvent *)event {
    if (!P.isGesture) beginGesture(event);
    [self setNeedsDisplay:YES];
}
- (void)rightMouseUp:(NSEvent *)event {
    if (P.isGesture) endGesture("release", eventUs(event));
    [self setNeedsDisplay:YES];
}
- (void)mouseDown:(NSEvent *)event { noteButton(ButtonLeft, YES, eventUs(event)); }
- (void)mouseUp:(NSEvent *)event { noteButton(ButtonLeft, NO, eventUs(event)); }
- (void)otherMouseDown:(NSEvent *)event { [self other:event isDown:YES]; }
- (void)otherMouseUp:(NSEvent *)event { [self other:event isDown:NO]; }
- (void)other:(NSEvent *)event isDown:(BOOL)isDown {
    NSInteger number = event.buttonNumber;
    if (number >= ButtonMiddle && number < ButtonCount) noteButton((int)number, isDown, eventUs(event));
}
- (void)drawNumber:(NSString *)text size:(CGFloat)size at:(NSPoint)centre {
    NSDictionary *attributes = @{NSFontAttributeName: [NSFont monospacedDigitSystemFontOfSize:size weight:NSFontWeightBold],
        NSForegroundColorAttributeName: NSColor.whiteColor};
    NSSize extent = [text sizeWithAttributes:attributes];
    [text drawAtPoint:NSMakePoint(centre.x - extent.width / 2, centre.y - extent.height / 2) withAttributes:attributes];
}
- (void)drawRect:(NSRect)dirty {
    (void)dirty;
    CGFloat width = NSWidth(self.bounds), height = NSHeight(self.bounds);
    int64_t runningDx = P.totalDx, runningDy = P.totalDy;
    if (P.isGesture) {
        int64_t dx, dy;
        long events;
        primarySum(&dx, &dy, &events);
        runningDx += dx;
        runningDy += dy;
    }
    double yaw = P.k * (double)runningDx, pitch = fmax(-PitchLimit, fmin(PitchLimit, P.k * (double)runningDy));
    CGFloat perDegree = width / ScreenDegrees;
    NSColor *colours[2] = {[NSColor colorWithSRGBRed:0.84 green:0.16 blue:0.16 alpha:1],
        [NSColor colorWithSRGBRed:0.11 green:0.44 blue:0.84 alpha:1]};
    for (int stripe = 0; stripe < StripeCount; stripe++) {
        double angle = fmod(StripeDegrees * stripe - yaw, RingDegrees);
        if (angle < 0) angle += RingDegrees;
        for (int wrap = 0; wrap < 2; wrap++) {
            CGFloat x = (CGFloat)((angle - wrap * RingDegrees) * perDegree), side = (CGFloat)(StripeDegrees * perDegree);
            if (x + side < 0 || x > width) continue;
            [colours[stripe % 2] setFill];
            NSRectFill(NSMakeRect(x, 0, side, height));
            [self drawNumber:[NSString stringWithFormat:@"%d", stripe] size:fmin(side * 0.5, height / 8)
                at:NSMakePoint(x + side / 2, height * 0.12)];
        }
    }
    [NSColor.whiteColor setFill];
    for (int line = -90; line <= 90; line += 10) {
        NSRectFill(NSMakeRect(0, height / 2 + (line - pitch) * perDegree - 1, width, 2));
    }
    NSString *big = [NSString stringWithFormat:@"%lld", (long long)runningDx];
    NSString *small = [NSString stringWithFormat:@"yaw %.1f deg  dy %lld  %s  gestures %ld", yaw, (long long)runningDy,
        P.isHid ? "hid" : "delta", P.number];
    CGFloat bigSize = height / 6, smallSize = height / 28;
    NSSize bigExtent = [big sizeWithAttributes:@{NSFontAttributeName: [NSFont monospacedDigitSystemFontOfSize:bigSize weight:NSFontWeightBold]}];
    NSSize smallExtent = [small sizeWithAttributes:@{NSFontAttributeName: [NSFont monospacedDigitSystemFontOfSize:smallSize weight:NSFontWeightBold]}];
    CGFloat panelWidth = fmax(bigExtent.width, smallExtent.width) + smallSize * 2;
    CGFloat panelHeight = bigExtent.height + smallExtent.height + smallSize * 2;
    NSRect panel = NSMakeRect((width - panelWidth) / 2, (height - panelHeight) / 2, panelWidth, panelHeight);
    [NSColor.blackColor setFill];
    NSRectFill(panel);
    [self drawNumber:big size:bigSize at:NSMakePoint(NSMidX(panel), NSMinY(panel) + smallSize + bigExtent.height / 2)];
    [self drawNumber:small size:smallSize at:NSMakePoint(NSMidX(panel), NSMaxY(panel) - smallSize - smallExtent.height / 2)];
}
@end

@interface LookDelegate : NSObject <NSApplicationDelegate, NSWindowDelegate>
@property(nonatomic, strong) LookWindow *window;
@property(nonatomic, strong) LookView *view;
@property(nonatomic, strong) NSMutableArray *signalSources;
@end

@implementation LookDelegate
- (void)stop:(const char *)reason {
    finish(reason);
    exit(0);
}
- (void)watchSignals {
    self.signalSources = [NSMutableArray array];
    const int numbers[] = {SIGTERM, SIGINT};
    for (size_t index = 0; index < sizeof numbers / sizeof numbers[0]; index++) {
        int number = numbers[index];
        signal(number, SIG_IGN);
        dispatch_source_t source = dispatch_source_create(DISPATCH_SOURCE_TYPE_SIGNAL, (uintptr_t)number, 0, dispatch_get_main_queue());
        dispatch_source_set_event_handler(source, ^{ [self stop:"signal"]; });
        dispatch_resume(source);
        [self.signalSources addObject:source];
    }
}
// Losing the key window or the app's active state ends a gesture; endGesture clears isGesture, so this runs once.
- (void)applicationDidResignActive:(NSNotification *)notification {
    (void)notification;
    if (P.isGesture) endGesture("focus_lost", monoUs());
}
- (void)windowDidResignKey:(NSNotification *)notification {
    (void)notification;
    if (P.isGesture) endGesture("focus_lost", monoUs());
}
- (void)applicationDidFinishLaunching:(NSNotification *)notification {
    (void)notification;
    // Capture follows the main display, which is the first screen.
    NSScreen *screen = NSScreen.screens.firstObject;
    NSRect frame = screen.frame;
    self.window = [[LookWindow alloc] initWithContentRect:frame styleMask:NSWindowStyleMaskBorderless
        backing:NSBackingStoreBuffered defer:NO];
    self.window.level = NSNormalWindowLevel;
    self.window.opaque = YES;
    self.window.backgroundColor = NSColor.blackColor;
    self.window.releasedWhenClosed = NO;
    self.window.acceptsMouseMovedEvents = YES;
    self.window.delegate = self;
    self.view = [[LookView alloc] initWithFrame:NSMakeRect(0, 0, NSWidth(frame), NSHeight(frame))];
    self.window.contentView = self.view;
    [self.window setFrame:frame display:YES];
    [self.window makeKeyAndOrderFront:nil];
    [self.window makeFirstResponder:self.view];
    [NSApp activateIgnoringOtherApps:YES];
    [self watchSignals];
    if (P.isHid) {
        for (GCMouse *mouse in GCMouse.mice) watchMouse(mouse);
        [NSNotificationCenter.defaultCenter addObserverForName:GCMouseDidConnectNotification object:nil
            queue:NSOperationQueue.mainQueue usingBlock:^(NSNotification *note) { watchMouse(note.object); }];
    }
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(ReadyDelaySeconds * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
        struct timespec wall;
        uint64_t mono = monoUs();
        clock_gettime(CLOCK_REALTIME, &wall);
        emit([NSString stringWithFormat:@"{\"event\":\"ready\",\"tool\":\"look_probe\",\"platform\":\"macos\",\"mode\":\"%s\","
            "\"k\":%.6f,\"pid\":%d,\"display\":{\"w\":%.0f,\"h\":%.0f,\"scale\":%.1f},\"mono_us\":%llu,\"wall_us\":%lld,"
            "\"coalescing\":%s,\"gc_mice\":%lu}", P.isHid ? "hid" : "delta", P.k, getpid(), NSWidth(frame), NSHeight(frame),
            screen.backingScaleFactor, mono, (long long)wall.tv_sec * 1000000 + wall.tv_nsec / 1000,
            P.isCoalescing ? "true" : "false", (unsigned long)GCMouse.mice.count]);
        [self.view setNeedsDisplay:YES];
    });
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(P.seconds * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
        [self stop:"seconds"];
    });
}
- (BOOL)applicationShouldTerminateAfterLastWindowClosed:(NSApplication *)sender { (void)sender; return YES; }
- (void)applicationWillTerminate:(NSNotification *)notification { (void)notification; finish("close"); }
@end

// The whole of text must parse as a number inside the limits.
static BOOL parseNumber(const char *text, double low, double high, double *number) {
    char *end = NULL;
    double parsed = strtod(text, &end);
    if (!end || end == text || *end || !(parsed >= low && parsed <= high)) return NO;
    *number = parsed;
    return YES;
}

int main(int argc, const char *argv[]) {
    @autoreleasepool {
        const char *logPath = NULL;
        P.k = 0.05;
        P.seconds = 600;
        for (int index = 1; index < argc; index++) {
            const char *flag = argv[index];
            const char *value = index + 1 < argc ? argv[index + 1] : NULL;
            if (!strcmp(flag, "--events")) P.logsEvents = YES;
            else if (!strcmp(flag, "--coalesce")) P.isCoalescing = YES;
            else if (!value) { fputs(usage, stderr); return 2; }
            else if (!strcmp(flag, "--log")) logPath = argv[++index];
            else if (!strcmp(flag, "--mode") && (!strcmp(value, "delta") || !strcmp(value, "hid"))) { P.isHid = !strcmp(value, "hid"); index++; }
            else if (!strcmp(flag, "--k") && parseNumber(value, 1e-6, 1e6, &P.k)) index++;
            else if (!strcmp(flag, "--seconds") && parseNumber(value, 1, 86400, &P.seconds)) index++;
            else { fputs(usage, stderr); return 2; }
        }
        if (!logPath || !(P.log = fopen(logPath, "w"))) { fputs(usage, stderr); return 2; }
        [NSApplication sharedApplication];
        [NSApp setActivationPolicy:NSApplicationActivationPolicyRegular];
        LookDelegate *delegate = [LookDelegate new];
        NSApp.delegate = delegate;
        if (!P.isCoalescing) [NSEvent setMouseCoalescingEnabled:NO];
        [NSApp run];
        return 0;
    }
}
