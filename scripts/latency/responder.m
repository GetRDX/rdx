// Development-only latency responder for the host side of scripts/latency_bench.py.
// A borderless window on the main display whose square flips between black and white on each key press
// (or each click with --toggle click, or each pointer move with --toggle move) and logs host-clock timings as JSON lines.
// With --pattern text the window also shows a full-window text image that swaps with its inverse on every flip.
// --pattern busy adds a band (--band) of text that scrolls continuously at the display's refresh rate in the render
// server, so every composite changes and the host captures and encodes all the time.
// Build: xcrun clang -fobjc-arc -O2 -framework AppKit -framework QuartzCore responder.m -o <bundle>/Contents/MacOS/rdx-latency-responder
#import <AppKit/AppKit.h>
#import <QuartzCore/QuartzCore.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static const char *usage = "usage: rdx-latency-responder --log PATH [--rect x0,y0,x1,y1] [--toggle key|click|move] "
    "[--pattern solid|text|busy] [--square cx,cy,side] [--band x0,y0,x1,y1] [--seconds N]\n";
static FILE *logFile;

typedef NS_ENUM(NSInteger, RDXToggle) { RDXToggleKey, RDXToggleClick, RDXToggleMove };
// The text pattern's flipping square in thousandths of the main display: centre, and side as thousandths of its width.
typedef struct { int cx, cy, side; } RDXSquare;
// The busy band scrolls by one tile height per period.
static const double RDXBandPeriodSeconds = 4.0;
static const uint32_t RDXTextSeed = 0x52445831, RDXBandSeed = 0x42414e44;

static void emit(NSString *line) {
    if (!logFile) return;
    fprintf(logFile, "%s\n", line.UTF8String);
    fflush(logFile);
}

// A fixed-seed xorshift generator, so every run shows the same image.
static uint32_t nextRandom(uint32_t *state) {
    uint32_t value = *state;
    value ^= value << 13;
    value ^= value >> 17;
    value ^= value << 5;
    return *state = value;
}

// Dense, varied, code-like text: what makes a full-screen change expensive to encode, unlike a flat colour.
static void drawText(CGContextRef context, NSSize size, uint32_t seed) {
    static const char alphabet[] = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789{}()[];:.,=+-*/<>_";
    enum { MAX_WORD = 10, LINE_HEIGHT = 14, INDENT = 16 };
    NSArray<NSColor *> *colors = @[NSColor.blackColor, [NSColor colorWithSRGBRed:0.1 green:0.2 blue:0.7 alpha:1],
        [NSColor colorWithSRGBRed:0.6 green:0.1 blue:0.1 alpha:1], [NSColor colorWithSRGBRed:0.1 green:0.45 blue:0.15 alpha:1],
        [NSColor colorWithSRGBRed:0.45 green:0.15 blue:0.55 alpha:1]];
    NSFont *font = [NSFont monospacedSystemFontOfSize:11 weight:NSFontWeightRegular];
    CGFloat advance = [@"0" sizeWithAttributes:@{NSFontAttributeName: font}].width;
    uint32_t state = seed;
    [NSGraphicsContext saveGraphicsState];
    NSGraphicsContext.currentContext = [NSGraphicsContext graphicsContextWithCGContext:context flipped:NO];
    [NSColor.whiteColor setFill];
    NSRectFill(NSMakeRect(0, 0, size.width, size.height));
    for (CGFloat baseline = size.height - LINE_HEIGHT; baseline > 0; baseline -= LINE_HEIGHT) {
        CGFloat indent = (nextRandom(&state) % 6) * INDENT;
        size_t columns = (size_t)((size.width - indent) / advance), used = 0;
        NSMutableAttributedString *line = [NSMutableAttributedString new];
        while (used + MAX_WORD + 1 <= columns) {
            char word[MAX_WORD + 2] = {0};
            size_t length = 1 + nextRandom(&state) % MAX_WORD;
            for (size_t index = 0; index < length; index++) word[index] = alphabet[nextRandom(&state) % (sizeof alphabet - 1)];
            word[length] = ' ';
            used += length + 1;
            [line appendAttributedString:[[NSAttributedString alloc] initWithString:@(word) attributes:@{
                NSFontAttributeName: font, NSForegroundColorAttributeName: colors[nextRandom(&state) % colors.count]}]];
        }
        [line drawAtPoint:NSMakePoint(indent, baseline)];
    }
    [NSGraphicsContext restoreGraphicsState];
}

// A 32-bit BGRA bitmap, the layout the compositor uses, so showing it needs no conversion.
static CGContextRef bitmap(size_t width, size_t height, CGColorSpaceRef space) {
    return CGBitmapContextCreate(NULL, width, height, 8, 0, space, (CGBitmapInfo)kCGImageAlphaNoneSkipFirst | kCGBitmapByteOrder32Little);
}

// Renders the text image and its exact inverse at backing scale, in the display's colour space and 32-bit BGRA,
// so a flip swaps finished images without drawing or colour conversion.
static NSArray *textImages(NSSize size, CGFloat scale, NSScreen *screen) {
    size_t width = (size_t)llround(size.width * scale), height = (size_t)llround(size.height * scale);
    CGColorSpaceRef space = screen.colorSpace.CGColorSpace;
    CGColorSpaceRef fallback = space ? NULL : CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    CGContextRef normal = bitmap(width, height, space ? space : fallback), inverted = bitmap(width, height, space ? space : fallback);
    CGColorSpaceRelease(fallback);
    CGImageRef image = NULL, inverse = NULL;
    if (normal && inverted && CGBitmapContextGetBytesPerRow(normal) == CGBitmapContextGetBytesPerRow(inverted)) {
        CGContextScaleCTM(normal, scale, scale);
        drawText(normal, size, RDXTextSeed);
        const uint32_t *source = CGBitmapContextGetData(normal);
        uint32_t *target = CGBitmapContextGetData(inverted);
        size_t words = CGBitmapContextGetBytesPerRow(normal) / 4 * height;
        for (size_t index = 0; index < words; index++) target[index] = source[index] ^ 0x00FFFFFF;
        image = CGBitmapContextCreateImage(normal);
        inverse = CGBitmapContextCreateImage(inverted);
    }
    CGContextRelease(normal);
    CGContextRelease(inverted);
    if (!image || !inverse) {
        CGImageRelease(image);
        CGImageRelease(inverse);
        return nil;
    }
    return @[(__bridge_transfer id)image, (__bridge_transfer id)inverse];
}

// One text tile at backing scale for the busy band.
static CGImageRef bandImage(NSSize size, CGFloat scale, NSScreen *screen) {
    CGColorSpaceRef space = screen.colorSpace.CGColorSpace;
    CGColorSpaceRef fallback = space ? NULL : CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    CGContextRef context = bitmap((size_t)llround(size.width * scale), (size_t)llround(size.height * scale),
        space ? space : fallback);
    CGColorSpaceRelease(fallback);
    if (!context) return NULL;
    CGContextScaleCTM(context, scale, scale);
    drawText(context, size, RDXBandSeed);
    CGImageRef image = CGBitmapContextCreateImage(context);
    CGContextRelease(context);
    return image;
}

@interface RDXResponderWindow : NSWindow
@end
@implementation RDXResponderWindow
// Borderless windows cannot become key by default, and the responder needs key events.
- (BOOL)canBecomeKeyWindow { return YES; }
- (BOOL)canBecomeMainWindow { return YES; }
// A full-display window must also cover the menu bar.
- (NSRect)constrainFrameRect:(NSRect)frameRect toScreen:(NSScreen *)screen { (void)screen; return frameRect; }
@end

@interface RDXResponderView : NSView
@property(nonatomic) BOOL isWhite;
@property(nonatomic) RDXToggle toggleOn;
@property(nonatomic) NSUInteger toggles;
@property(nonatomic) NSPoint lastMove;
// Text pattern only: the full-window image layer, its image and inverse, and the flipping square above it.
@property(nonatomic, strong) CALayer *text;
@property(nonatomic, copy) NSArray *images;
@property(nonatomic, strong) CALayer *square;
@end
@implementation RDXResponderView
- (BOOL)acceptsFirstResponder { return YES; }
// The activation click that makes this window key is delivered too, so click mode needs no extra click.
- (BOOL)acceptsFirstMouse:(NSEvent *)event { (void)event; return YES; }
- (void)show {
    [CATransaction begin];
    [CATransaction setDisableActions:YES];
    CGColorRef shade = (self.isWhite ? NSColor.whiteColor : NSColor.blackColor).CGColor;
    if (self.square) {
        self.square.backgroundColor = shade;
        self.text.contents = self.images[self.isWhite ? 1 : 0];
    } else {
        self.layer.backgroundColor = shade;
    }
    [CATransaction commit];
}
- (void)toggle:(NSEvent *)event source:(NSString *)source {
    self.isWhite = !self.isWhite;
    self.toggles += 1;
    [self show];
    NSTimeInterval handled = NSProcessInfo.processInfo.systemUptime;
    emit([NSString stringWithFormat:@"{\"event\":\"toggle\",\"n\":%lu,\"source\":\"%@\",\"white\":%s,\"event_uptime\":%.6f,\"handled_uptime\":%.6f}",
        (unsigned long)self.toggles, source, self.isWhite ? "true" : "false", event.timestamp, handled]);
}
- (void)keyDown:(NSEvent *)event {
    if (event.isARepeat || self.toggleOn != RDXToggleKey) return;
    [self toggle:event source:@"key"];
}
- (void)mouseDown:(NSEvent *)event {
    // An activation click moves the cursor too, so the next move away from it must still flip.
    self.lastMove = event.locationInWindow;
    if (self.toggleOn == RDXToggleClick) [self toggle:event source:@"click"];
    else emit([NSString stringWithFormat:@"{\"event\":\"click\",\"event_uptime\":%.6f}", event.timestamp]);
}
- (void)mouseMoved:(NSEvent *)event {
    if (self.toggleOn != RDXToggleMove) return;
    // A viewer that forwards one position twice must not flip the square back within a trial.
    if (NSEqualPoints(event.locationInWindow, self.lastMove)) {
        emit([NSString stringWithFormat:@"{\"event\":\"move_repeat\",\"event_uptime\":%.6f}", event.timestamp]);
        return;
    }
    self.lastMove = event.locationInWindow;
    [self toggle:event source:@"move"];
}
@end

@interface RDXResponderDelegate : NSObject <NSApplicationDelegate, NSWindowDelegate>
@property(nonatomic) NSRect unitRect;
@property(nonatomic) RDXToggle toggleOn;
@property(nonatomic) BOOL showsText;
@property(nonatomic) BOOL busy;
@property(nonatomic) NSRect unitBand;
@property(nonatomic) RDXSquare square;
@property(nonatomic) NSRect squareRect;
@property(nonatomic, strong) CALayer *bandStrip;
@property(nonatomic) double bandFraction;
@property(nonatomic) NSInteger bandFps;
@property(nonatomic) double seconds;
@property(nonatomic, strong) RDXResponderWindow *window;
@property(nonatomic, strong) RDXResponderView *view;
@end

@implementation RDXResponderDelegate
- (void)state:(NSString *)name {
    NSString *band = self.bandStrip ? [NSString stringWithFormat:@",\"band_fraction\":%.3f,\"band_period_s\":%.3f,\"band_fps\":%ld",
        self.bandFraction, RDXBandPeriodSeconds, (long)self.bandFps] : @"";
    emit([NSString stringWithFormat:@"{\"event\":\"%@\",\"pid\":%d,\"key\":%s,\"active\":%s,\"uptime\":%.6f%@}", name, getpid(),
        self.window.isKeyWindow ? "true" : "false", NSApp.isActive ? "true" : "false", NSProcessInfo.processInfo.systemUptime, band]);
}
// Adds the text image and the square above it; NO when the square does not fit inside the window.
- (BOOL)addTextPattern:(NSScreen *)screen window:(NSRect)rect {
    NSRect frame = screen.frame;
    RDXSquare square = self.square;
    CGFloat side = square.side / 1000.0 * NSWidth(frame);
    NSRect squareRect = NSMakeRect(NSMinX(frame) + square.cx / 1000.0 * NSWidth(frame) - side / 2 - NSMinX(rect),
        NSMinY(frame) + (1.0 - square.cy / 1000.0) * NSHeight(frame) - side / 2 - NSMinY(rect), side, side);
    if (!NSContainsRect(self.view.bounds, squareRect)) return NO;
    self.squareRect = squareRect;
    NSArray *images = textImages(rect.size, screen.backingScaleFactor, screen);
    if (!images) return NO;
    CALayer *text = [CALayer layer], *squareLayer = [CALayer layer];
    text.frame = self.view.bounds;
    text.contentsScale = screen.backingScaleFactor;
    text.magnificationFilter = text.minificationFilter = kCAFilterNearest;
    squareLayer.frame = squareRect;
    [self.view.layer addSublayer:text];
    [self.view.layer addSublayer:squareLayer];
    self.view.text = text;
    self.view.images = images;
    self.view.square = squareLayer;
    return YES;
}
// Adds the busy band: two copies of one text tile stacked in a strip that a repeating animation moves by one tile
// height, so the band changes on every frame without the app drawing. NO when it leaves the window or touches the square.
- (BOOL)addBand:(NSScreen *)screen window:(NSRect)rect {
    NSRect frame = screen.frame, unit = self.unitBand;
    NSRect bandRect = NSMakeRect(NSMinX(frame) + NSMinX(unit) * NSWidth(frame) - NSMinX(rect),
        NSMinY(frame) + (1.0 - NSMaxY(unit)) * NSHeight(frame) - NSMinY(rect), NSWidth(unit) * NSWidth(frame),
        NSHeight(unit) * NSHeight(frame));
    if (!NSContainsRect(self.view.bounds, bandRect) || NSIntersectsRect(bandRect, self.squareRect)) return NO;
    CGImageRef tile = bandImage(bandRect.size, screen.backingScaleFactor, screen);
    if (!tile) return NO;
    CGFloat width = NSWidth(bandRect), height = NSHeight(bandRect);
    CALayer *band = [CALayer layer], *strip = [CALayer layer];
    band.frame = bandRect;
    band.masksToBounds = YES;
    strip.frame = CGRectMake(0, 0, width, 2 * height);
    for (int copy = 0; copy < 2; copy++) {
        CALayer *part = [CALayer layer];
        part.frame = CGRectMake(0, copy * height, width, height);
        part.contents = (__bridge id)tile;
        part.contentsScale = screen.backingScaleFactor;
        [strip addSublayer:part];
    }
    CGImageRelease(tile);
    [band addSublayer:strip];
    [self.view.layer addSublayer:band];
    CABasicAnimation *scroll = [CABasicAnimation animationWithKeyPath:@"position.y"];
    scroll.fromValue = @(strip.position.y);
    scroll.toValue = @(strip.position.y - height);
    scroll.duration = RDXBandPeriodSeconds;
    scroll.repeatCount = HUGE_VALF;
    scroll.timingFunction = [CAMediaTimingFunction functionWithName:kCAMediaTimingFunctionLinear];
    self.bandFps = screen.maximumFramesPerSecond;
    scroll.preferredFrameRateRange = CAFrameRateRangeMake(self.bandFps, self.bandFps, self.bandFps);
    [strip addAnimation:scroll forKey:@"scroll"];
    self.bandStrip = strip;
    self.bandFraction = width * height / (NSWidth(frame) * NSHeight(frame));
    return YES;
}
// Reports whether the band's presented position moves, once the window is on screen.
- (void)checkBand {
    CGFloat first = self.bandStrip.presentationLayer.position.y;
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(0.25 * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
        CGFloat second = self.bandStrip.presentationLayer.position.y;
        emit([NSString stringWithFormat:@"{\"event\":\"band\",\"moving\":%s,\"fps\":%ld}", first != second ? "true" : "false",
            (long)self.bandFps]);
    });
}
// Shows the inverse once before the first trial, so no trial pays for uploading an image.
- (void)prewarm {
    for (int step = 1; step <= 2; step++) {
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(0.15 * step * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
            self.view.isWhite = !self.view.isWhite;
            [self.view show];
        });
    }
}
- (void)applicationDidFinishLaunching:(NSNotification *)notification {
    (void)notification;
    // Capture follows the main display, which is the first screen.
    NSScreen *screen = NSScreen.screens.firstObject;
    NSRect frame = screen.frame;
    NSRect unit = self.unitRect;
    NSRect rect = NSMakeRect(NSMinX(frame) + NSMinX(unit) * NSWidth(frame),
        NSMinY(frame) + (1.0 - NSMaxY(unit)) * NSHeight(frame),
        NSWidth(unit) * NSWidth(frame), NSHeight(unit) * NSHeight(frame));
    self.window = [[RDXResponderWindow alloc] initWithContentRect:rect styleMask:NSWindowStyleMaskBorderless
        backing:NSBackingStoreBuffered defer:NO];
    self.window.level = NSStatusWindowLevel;
    self.window.opaque = YES;
    self.window.backgroundColor = NSColor.blackColor;
    self.window.releasedWhenClosed = NO;
    self.window.delegate = self;
    self.window.collectionBehavior = NSWindowCollectionBehaviorCanJoinAllSpaces | NSWindowCollectionBehaviorStationary;
    self.view = [[RDXResponderView alloc] initWithFrame:NSMakeRect(0, 0, NSWidth(rect), NSHeight(rect))];
    self.view.wantsLayer = YES;
    self.view.toggleOn = self.toggleOn;
    self.view.lastMove = NSMakePoint(-1, -1);
    [self.view addTrackingArea:[[NSTrackingArea alloc] initWithRect:NSZeroRect
        options:NSTrackingMouseMoved | NSTrackingActiveAlways | NSTrackingInVisibleRect owner:self.view userInfo:nil]];
    [CATransaction begin];
    [CATransaction setDisableActions:YES];
    if (self.showsText && ![self addTextPattern:screen window:rect]) {
        fputs("the text pattern needs its square inside the window\n", stderr);
        exit(2);
    }
    if (self.busy && ![self addBand:screen window:rect]) {
        fputs("the busy band must lie inside the window and clear of the square\n", stderr);
        exit(2);
    }
    [CATransaction commit];
    [self.view show];
    self.window.contentView = self.view;
    [self.window makeKeyAndOrderFront:nil];
    [self.window makeFirstResponder:self.view];
    [NSApp activateIgnoringOtherApps:YES];
    if (self.showsText) [self prewarm];
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(0.5 * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
        [self state:@"ready"];
        if (self.bandStrip) [self checkBand];
    });
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(self.seconds * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
        [self state:@"expired"];
        [NSApp terminate:nil];
    });
}
- (void)windowDidBecomeKey:(NSNotification *)notification { (void)notification; [self state:@"became_key"]; }
- (void)windowDidResignKey:(NSNotification *)notification { (void)notification; [self state:@"resigned_key"]; }
@end

static BOOL parseRect(const char *value, NSRect *rect) {
    int x0, y0, x1, y1;
    char extra;
    if (sscanf(value, "%d,%d,%d,%d%c", &x0, &y0, &x1, &y1, &extra) != 4) return NO;
    if (x0 < 0 || y0 < 0 || x1 > 1000 || y1 > 1000 || x1 <= x0 || y1 <= y0) return NO;
    *rect = NSMakeRect(x0 / 1000.0, y0 / 1000.0, (x1 - x0) / 1000.0, (y1 - y0) / 1000.0);
    return YES;
}

static BOOL parseSquare(const char *value, RDXSquare *square) {
    int cx, cy, side;
    char extra;
    if (sscanf(value, "%d,%d,%d%c", &cx, &cy, &side, &extra) != 3) return NO;
    if (cx < 0 || cy < 0 || cx > 1000 || cy > 1000 || side < 1 || side > 1000) return NO;
    *square = (RDXSquare){cx, cy, side};
    return YES;
}

static BOOL parseToggle(const char *value, RDXToggle *toggle) {
    if (!strcmp(value, "key")) *toggle = RDXToggleKey;
    else if (!strcmp(value, "click")) *toggle = RDXToggleClick;
    else if (!strcmp(value, "move")) *toggle = RDXToggleMove;
    else return NO;
    return YES;
}

static BOOL parsePattern(const char *value, BOOL *showsText, BOOL *busy) {
    if (strcmp(value, "solid") && strcmp(value, "text") && strcmp(value, "busy")) return NO;
    *busy = !strcmp(value, "busy");
    *showsText = *busy || !strcmp(value, "text");
    return YES;
}

int main(int argc, const char *argv[]) {
    @autoreleasepool {
        const char *logPath = NULL;
        NSRect unit = NSMakeRect(0.3, 0.3, 0.4, 0.4);
        RDXToggle toggle = RDXToggleKey;
        BOOL showsText = NO, busy = NO;
        NSRect band = NSMakeRect(0.58, 0, 0.42, 1);
        RDXSquare square = {500, 500, 120};
        double seconds = 600;
        if ((argc - 1) % 2) { fputs(usage, stderr); return 2; }
        for (int index = 1; index + 1 < argc; index += 2) {
            const char *flag = argv[index], *value = argv[index + 1];
            if (!strcmp(flag, "--log")) logPath = value;
            else if (!strcmp(flag, "--rect") && parseRect(value, &unit)) {}
            else if (!strcmp(flag, "--toggle") && parseToggle(value, &toggle)) {}
            else if (!strcmp(flag, "--pattern") && parsePattern(value, &showsText, &busy)) {}
            else if (!strcmp(flag, "--band") && parseRect(value, &band)) {}
            else if (!strcmp(flag, "--square") && parseSquare(value, &square)) {}
            else if (!strcmp(flag, "--seconds") && atof(value) >= 5 && atof(value) <= 3600) seconds = atof(value);
            else { fputs(usage, stderr); return 2; }
        }
        if (!logPath || !(logFile = fopen(logPath, "a"))) return 2;
        [NSApplication sharedApplication];
        [NSApp setActivationPolicy:NSApplicationActivationPolicyRegular];
        RDXResponderDelegate *delegate = [RDXResponderDelegate new];
        delegate.unitRect = unit;
        delegate.toggleOn = toggle;
        delegate.showsText = showsText;
        delegate.busy = busy;
        delegate.unitBand = band;
        delegate.square = square;
        delegate.seconds = seconds;
        NSApp.delegate = delegate;
        [NSApp run];
        return 0;
    }
}
