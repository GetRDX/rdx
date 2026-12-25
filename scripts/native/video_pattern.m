#import <AppKit/AppKit.h>
#import <CoreGraphics/CoreGraphics.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef NS_ENUM(NSUInteger, PatternContent) {
    PatternContentQuadrants,
    PatternContentText,
};

@interface PatternWindow : NSWindow
@end

@implementation PatternWindow
- (BOOL)canBecomeKeyWindow { return YES; }
- (void)keyDown:(NSEvent *)event {
    if (event.keyCode == 53) {
        [NSApp terminate:nil];
    }
}
@end

@interface PatternView : NSView
@property(nonatomic) NSUInteger patternFrame;
@property(nonatomic) BOOL drewFrame;
@property(nonatomic) NSUInteger drawCalls;
@property(nonatomic, readonly) PatternContent content;
@property(nonatomic, copy) NSArray<NSFont *> *textFonts;
- (instancetype)initWithFrame:(NSRect)frame content:(PatternContent)content;
@end

@implementation PatternView
- (instancetype)initWithFrame:(NSRect)frame content:(PatternContent)content {
    self = [super initWithFrame:frame];
    if (self) {
        _content = content;
        NSMutableArray<NSFont *> *fonts = [NSMutableArray array];
        const CGFloat sizes[] = {10, 12, 14, 16, 20};
        for (NSUInteger index = 0; index < sizeof(sizes) / sizeof(sizes[0]); ++index) {
            [fonts addObject:[NSFont systemFontOfSize:sizes[index] weight:NSFontWeightRegular]];
            [fonts addObject:[NSFont monospacedSystemFontOfSize:sizes[index] weight:NSFontWeightRegular]];
        }
        _textFonts = [fonts copy];
    }
    return self;
}
- (BOOL)isOpaque { return YES; }
- (BOOL)isFlipped { return YES; }
- (void)drawQuadrants {
    NSArray<NSColor *> *colors = @[
        [NSColor colorWithSRGBRed:1 green:0 blue:0 alpha:1],
        [NSColor colorWithSRGBRed:0 green:1 blue:0 alpha:1],
        [NSColor colorWithSRGBRed:0 green:0 blue:1 alpha:1],
        [NSColor colorWithSRGBRed:1 green:1 blue:0 alpha:1]
    ];
    CGFloat halfWidth = NSWidth(self.bounds) / 2;
    CGFloat halfHeight = NSHeight(self.bounds) / 2;
    for (NSUInteger quadrant = 0; quadrant < 4; ++quadrant) {
        [colors[(quadrant + self.patternFrame) % 4] setFill];
        NSRectFill(NSMakeRect((quadrant % 2) * halfWidth,
                              (quadrant / 2) * halfHeight,
                              halfWidth, halfHeight));
    }
    for (NSUInteger bit = 0; bit < 8; ++bit) {
        NSColor *color = (self.patternFrame & (1UL << bit)) ? NSColor.whiteColor : NSColor.blackColor;
        [color setFill];
        NSRectFill(NSMakeRect(bit * 16, 0, 16, 8));
    }
}
- (void)drawText {
    [[NSColor colorWithSRGBRed:0.5 green:0.5 blue:0.5 alpha:1] setFill];
    NSRectFill(self.bounds);
    [@"RDX text fixture v1" drawAtPoint:NSMakePoint(16, 12) withAttributes:@{
        NSFontAttributeName: [NSFont systemFontOfSize:18 weight:NSFontWeightMedium],
        NSForegroundColorAttributeName: NSColor.blackColor
    }];
    CGFloat panelWidth = floor((NSWidth(self.bounds) - 48) / 2);
    CGFloat pixel = 1 / self.window.backingScaleFactor;
    for (NSUInteger theme = 0; theme < 2; ++theme) {
        CGFloat x = 16 + theme * (panelWidth + 16);
        NSRect panel = NSMakeRect(x, 48, panelWidth, MAX(0, NSHeight(self.bounds) - 120));
        NSColor *foreground = theme == 0 ? NSColor.blackColor : NSColor.whiteColor;
        NSColor *background = theme == 0 ? NSColor.whiteColor : NSColor.blackColor;
        [NSGraphicsContext saveGraphicsState];
        NSRectClip(panel);
        [background setFill];
        NSRectFill(panel);
        for (NSUInteger row = 0; row < self.textFonts.count; ++row) {
            NSFont *font = self.textFonts[row];
            CGFloat y = 64 + row * 32;
            NSString *label = [NSString stringWithFormat:@"%@ %2.0f", row % 2 == 0 ? @"S" : @"M", font.pointSize];
            [label drawAtPoint:NSMakePoint(x + 12, y + 4) withAttributes:@{
                NSFontAttributeName: [NSFont monospacedSystemFontOfSize:10 weight:NSFontWeightRegular],
                NSForegroundColorAttributeName: foreground
            }];
            [@"Abc 012345 Il1 O0" drawAtPoint:NSMakePoint(x + 60, y) withAttributes:@{
                NSFontAttributeName: font, NSForegroundColorAttributeName: foreground
            }];
        }
        [@"8 pt grid, 1 backing-pixel lines" drawAtPoint:NSMakePoint(x + 12, 400) withAttributes:@{
            NSFontAttributeName: [NSFont systemFontOfSize:12], NSForegroundColorAttributeName: foreground
        }];
        CGFloat gridX = round((x + 12) / pixel) * pixel;
        CGFloat gridY = round(424 / pixel) * pixel;
        [foreground setFill];
        [NSGraphicsContext currentContext].shouldAntialias = NO;
        for (NSUInteger line = 0; line <= 16; ++line) {
            NSRectFill(NSMakeRect(gridX + line * 8, gridY, pixel, 64 + pixel));
        }
        for (NSUInteger line = 0; line <= 8; ++line) {
            NSRectFill(NSMakeRect(gridX, gridY + line * 8, 128 + pixel, pixel));
        }
        for (NSUInteger stripe = 0; stripe < 128; stripe += 2) {
            NSRectFill(NSMakeRect(gridX + stripe * pixel, gridY + 80, pixel, 16));
        }
        [NSGraphicsContext currentContext].shouldAntialias = YES;
        [@"128 backing-pixel ruler" drawAtPoint:NSMakePoint(x + 12, 528) withAttributes:@{
            NSFontAttributeName: [NSFont systemFontOfSize:12], NSForegroundColorAttributeName: foreground
        }];
        [NSGraphicsContext restoreGraphicsState];
    }
    CGFloat markerY = NSHeight(self.bounds) - 60;
    NSString *counter = [NSString stringWithFormat:@"Tick %04lu | S system, M monospace | Escape closes", (unsigned long)self.patternFrame];
    [counter drawAtPoint:NSMakePoint(16, markerY) withAttributes:@{
        NSFontAttributeName: [NSFont monospacedSystemFontOfSize:14 weight:NSFontWeightRegular],
        NSForegroundColorAttributeName: NSColor.blackColor
    }];
    CGFloat travel = MAX(0, NSWidth(self.bounds) - 48);
    [[NSColor colorWithSRGBRed:1 green:0.3 blue:0 alpha:1] setFill];
    NSUInteger cycle = self.patternFrame % 240;
    CGFloat position = (cycle <= 120 ? cycle : 240 - cycle) / 120.0;
    NSRectFill(NSMakeRect(16 + travel * position, markerY + 28, 16, 16));
}
- (void)drawRect:(NSRect)dirtyRect {
    (void)dirtyRect;
    switch (self.content) {
        case PatternContentQuadrants: [self drawQuadrants]; break;
        case PatternContentText: [self drawText]; break;
    }
    self.drawCalls += 1;
    self.drewFrame = YES;
}
@end

@interface PatternApp : NSObject <NSApplicationDelegate>
@property(nonatomic) NSUInteger seconds;
@property(nonatomic) PatternContent content;
@property(nonatomic) NSTimeInterval animationStartedAt;
@property(nonatomic, strong) PatternWindow *window;
@property(nonatomic, strong) PatternView *view;
@property(nonatomic, strong) NSTimer *timer;
@property(nonatomic, strong) NSTimer *readinessTimer;
@end

@implementation PatternApp
- (void)applicationDidFinishLaunching:(NSNotification *)notification {
    (void)notification;
    NSScreen *screen = nil;
    CGDirectDisplayID mainDisplay = CGMainDisplayID();
    for (NSScreen *candidate in NSScreen.screens) {
        if ([candidate.deviceDescription[@"NSScreenNumber"] unsignedIntValue] == mainDisplay) {
            screen = candidate;
            break;
        }
    }
    if (screen == nil) {
        fputs("Main display unavailable.\n", stderr);
        exit(1);
    }
    self.window = [[PatternWindow alloc] initWithContentRect:screen.frame
                                                 styleMask:NSWindowStyleMaskBorderless
                                                   backing:NSBackingStoreBuffered
                                                     defer:NO];
    self.window.releasedWhenClosed = NO;
    self.window.opaque = YES;
    self.window.backgroundColor = NSColor.blackColor;
    self.window.hasShadow = NO;
    self.window.level = NSScreenSaverWindowLevel + 1;
    self.window.collectionBehavior = NSWindowCollectionBehaviorCanJoinAllSpaces |
                                     NSWindowCollectionBehaviorFullScreenAuxiliary;
    self.view = [[PatternView alloc] initWithFrame:NSMakeRect(0, 0,
        NSWidth(screen.frame), NSHeight(screen.frame)) content:self.content];
    self.window.contentView = self.view;
    [self.window setFrame:screen.frame display:NO];
    [self.window makeKeyAndOrderFront:nil];
    [NSApp activateIgnoringOtherApps:YES];
    [self.window display];
    NSTimeInterval readinessDeadline = NSProcessInfo.processInfo.systemUptime + 2;
    self.readinessTimer = [NSTimer scheduledTimerWithTimeInterval:0.02 repeats:YES block:^(NSTimer *timer) {
        if (self.window.visible && self.view.drewFrame) {
            [timer invalidate];
            self.readinessTimer = nil;
            if (self.content == PatternContentQuadrants) {
                puts("{\"schema_version\":1,\"event\":\"ready\",\"pattern\":\"rotating_quadrants\"}");
            } else {
                printf("{\"schema_version\":1,\"event\":\"ready\",\"pattern\":\"static_text_v1\","
                       "\"content\":\"text\",\"animation_hz\":30,\"logical_width\":%.3f,\"logical_height\":%.3f,\"backing_scale\":%.3f}\n",
                       NSWidth(self.view.bounds), NSHeight(self.view.bounds), self.window.backingScaleFactor);
            }
            fflush(stdout);
            [self beginPatternAnimation];
        } else if (NSProcessInfo.processInfo.systemUptime >= readinessDeadline) {
            fputs("Pattern window did not draw.\n", stderr);
            exit(1);
        }
    }];
}
- (void)beginPatternAnimation {
    self.animationStartedAt = NSProcessInfo.processInfo.systemUptime;
    NSTimeInterval interval = self.content == PatternContentText ? 1.0 / 30 : 1;
    self.timer = [NSTimer scheduledTimerWithTimeInterval:interval repeats:YES block:^(NSTimer *timer) {
        (void)timer;
        self.view.patternFrame += 1;
        if (self.content == PatternContentText) {
            [self.view setNeedsDisplayInRect:NSMakeRect(0, NSHeight(self.view.bounds) - 72,
                                                       NSWidth(self.view.bounds), 72)];
        } else {
            [self.view setNeedsDisplay:YES];
        }
    }];
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)self.seconds * NSEC_PER_SEC),
                   dispatch_get_main_queue(), ^{ [NSApp terminate:nil]; });
}
- (void)applicationWillTerminate:(NSNotification *)notification {
    (void)notification;
    [self.readinessTimer invalidate];
    [self.timer invalidate];
    [self.window orderOut:nil];
    [self.window close];
    if (self.content == PatternContentText) {
        NSTimeInterval elapsed = self.animationStartedAt > 0
            ? NSProcessInfo.processInfo.systemUptime - self.animationStartedAt : 0;
        printf("{\"schema_version\":1,\"event\":\"stopped\",\"pattern\":\"static_text_v1\","
               "\"animation_ticks\":%lu,\"draw_calls\":%lu,\"elapsed_seconds\":%.6f}\n",
               (unsigned long)self.view.patternFrame, (unsigned long)self.view.drawCalls, elapsed);
    } else {
        puts("{\"schema_version\":1,\"event\":\"stopped\"}");
    }
    fflush(stdout);
}
@end

int main(int argc, const char *argv[]) {
    NSUInteger seconds = 60;
    PatternContent content = PatternContentQuadrants;
    BOOL seenSeconds = NO, seenContent = NO;
    for (int index = 1; index < argc; index += 2) {
        if (index + 1 >= argc) {
            fputs("Usage: video_pattern [--seconds 1..300] [--content quadrants|text]\n", stderr);
            return 2;
        }
        const char *value = argv[index + 1];
        if (strcmp(argv[index], "--seconds") == 0 && !seenSeconds) {
            char *end = NULL;
            unsigned long number = strtoul(value, &end, 10);
            if (value[0] < '0' || value[0] > '9' || *end != '\0' || number < 1 || number > 300) {
                fputs("Seconds must be between 1 and 300.\n", stderr);
                return 2;
            }
            seconds = number;
            seenSeconds = YES;
        } else if (strcmp(argv[index], "--content") == 0 && !seenContent) {
            if (strcmp(value, "quadrants") == 0) content = PatternContentQuadrants;
            else if (strcmp(value, "text") == 0) content = PatternContentText;
            else {
                fputs("Content must be quadrants or text.\n", stderr);
                return 2;
            }
            seenContent = YES;
        } else {
            fputs("Usage: video_pattern [--seconds 1..300] [--content quadrants|text]\n", stderr);
            return 2;
        }
    }
    @autoreleasepool {
        NSApplication *app = NSApplication.sharedApplication;
        [app setActivationPolicy:NSApplicationActivationPolicyAccessory];
        PatternApp *delegate = [PatternApp new];
        delegate.seconds = seconds;
        delegate.content = content;
        app.delegate = delegate;
        [app run];
    }
    return 0;
}
