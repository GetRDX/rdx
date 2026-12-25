#import <AppKit/AppKit.h>
#import <objc/runtime.h>
#import "../../crates/rdx-host/native/permission_guide.h"
#import "../../crates/rdx-host/native/permission_pane_names.h"
#include <assert.h>
#include <math.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/sysctl.h>
#include <unistd.h>

enum {
    FixtureActionCount = 7,
    FixtureEffectCount = 8,
};

typedef struct {
    __unsafe_unretained RDXPermissionGuide *guide;
    RDXPermissionView view;
    uint32_t screenEffect;
    uint32_t controlEffect;
    uint32_t localNetworkEffect;
    NSUInteger actionCount[FixtureActionCount];
    NSUInteger requestCount[FixtureEffectCount];
    NSUInteger settingsCount[FixtureEffectCount];
    BOOL nested;
    BOOL closeRetainedDuringRequest;
} FixtureContext;

static NSUInteger activationCount;
static NSUInteger presentationCount;
static IMP originalActivate;
static IMP originalPresent;
static NSString *evidencePNG;
static __weak NSWindow *finishedWindow;
static NSString *finishedName;
static NSUInteger finishedBaseline;

static void countActivate(id receiver, SEL selector, BOOL ignoring) {
    activationCount += 1;
    ((void (*)(id, SEL, BOOL))originalActivate)(receiver, selector, ignoring);
}

static void countPresent(id receiver, SEL selector, id sender) {
    presentationCount += 1;
    ((void (*)(id, SEL, id))originalPresent)(receiver, selector, sender);
}

static RDXPermissionRow row(uint32_t status, uint32_t action) {
    return (RDXPermissionRow){status, action};
}

static RDXPermissionView view(RDXPermissionRow screen, RDXPermissionRow control,
    uint64_t presentation, BOOL visible, BOOL nativeLifetime, BOOL disabled) {
    return (RDXPermissionView){
        .screen = screen,
        .control = control,
        .presentation = presentation,
        .visible = visible,
        .native_lifetime = nativeLifetime,
        .disabled = disabled,
        .phase = RDXPermissionActive,
    };
}

static uint32_t actionCallback(void *opaque, uint32_t action, RDXPermissionView *next) {
    FixtureContext *context = opaque;
    assert(action <= RDXPermissionLocalNetwork);
    context->actionCount[action] += 1;
    if (action == RDXPermissionDismiss) context->view.visible = 0;
    if (action == RDXPermissionRestart) {
        context->view.phase = RDXPermissionRestarting;
        context->view.disabled = YES;
    }
    *next = context->view;
    if (action == RDXPermissionScreen) return context->screenEffect;
    if (action == RDXPermissionControl) return context->controlEffect;
    if (action == RDXPermissionLocalNetwork) return context->localNetworkEffect;
    return RDXPermissionNoEffect;
}

static int32_t requestAdapter(void *opaque, uint32_t effect) {
    FixtureContext *context = opaque;
    assert(effect <= RDXPermissionOpenLocalNetworkSettings);
    context->requestCount[effect] += 1;
    if (context->nested) {
        [context->guide performAction:RDXPermissionScreen];
        [context->guide performAction:RDXPermissionControl];
        [context->guide.dismissButton performClick:nil];
        [context->guide close];
        context->closeRetainedDuringRequest = context->guide.window != nil;
    }
    return 0;
}

static int32_t settingsAdapter(void *opaque, uint32_t effect) {
    FixtureContext *context = opaque;
    assert(effect <= RDXPermissionOpenLocalNetworkSettings);
    context->settingsCount[effect] += 1;
    return 0;
}

static NSUInteger countButtons(NSView *view) {
    NSUInteger count = [view isKindOfClass:NSButton.class] ? 1 : 0;
    for (NSView *child in view.subviews) count += countButtons(child);
    return count;
}

static BOOL containsText(NSView *view, NSString *text) {
    if ([view isKindOfClass:NSTextField.class] && [((NSTextField *)view).stringValue isEqualToString:text]) return YES;
    for (NSView *child in view.subviews) if (containsText(child, text)) return YES;
    return NO;
}

static void settleView(NSView *view) {
    NSDate *deadline = [NSDate dateWithTimeIntervalSinceNow:0.08];
    do {
        [view layoutSubtreeIfNeeded];
        [view.window displayIfNeeded];
        [[NSRunLoop mainRunLoop] runMode:NSDefaultRunLoopMode beforeDate:[NSDate dateWithTimeIntervalSinceNow:0.01]];
    } while ([deadline timeIntervalSinceNow] > 0);
}

static BOOL bitmapHasRenderedContent(NSBitmapImageRep *bitmap) {
    unsigned char *bytes = bitmap.bitmapData;
    NSInteger samples = bitmap.samplesPerPixel;
    assert(bytes != NULL && bitmap.pixelsWide > 0 && bitmap.pixelsHigh > 0);
    assert(bitmap.bitsPerSample == 8 && !bitmap.isPlanar && samples >= 3 && samples <= 8);
    BOOL alphaFirst = (bitmap.bitmapFormat & NSBitmapFormatAlphaFirst) != 0;
    NSInteger alphaIndex = alphaFirst ? 0 : samples - 1;
    unsigned char first[8] = {0};
    BOOL foundVisible = NO;
    for (NSInteger y = 0; y < bitmap.pixelsHigh; y++) {
        unsigned char *row = bytes + y * bitmap.bytesPerRow;
        for (NSInteger x = 0; x < bitmap.pixelsWide; x++) {
            unsigned char *pixel = row + x * samples;
            if (bitmap.hasAlpha && pixel[alphaIndex] == 0) continue;
            if (!foundVisible) {
                memcpy(first, pixel, (size_t)samples);
                foundVisible = YES;
            } else if (memcmp(first, pixel, (size_t)samples) != 0) {
                return YES;
            }
        }
    }
    return NO;
}

static void printBitmapStats(NSString *name, NSBitmapImageRep *bitmap) {
    NSInteger transparent = 0;
    NSInteger visible = 0;
    NSInteger colored = 0;
    NSInteger minX = bitmap.pixelsWide;
    NSInteger minY = bitmap.pixelsHigh;
    NSInteger maxX = -1;
    NSInteger maxY = -1;
    BOOL alphaFirst = (bitmap.bitmapFormat & NSBitmapFormatAlphaFirst) != 0;
    NSInteger alphaIndex = alphaFirst ? 0 : bitmap.samplesPerPixel - 1;
    for (NSInteger y = 0; y < bitmap.pixelsHigh; y++) {
        unsigned char *row = bitmap.bitmapData + y * bitmap.bytesPerRow;
        for (NSInteger x = 0; x < bitmap.pixelsWide; x++) {
            unsigned char *pixel = row + x * bitmap.samplesPerPixel;
            if (bitmap.hasAlpha && pixel[alphaIndex] == 0) {
                transparent += 1;
                continue;
            }
            visible += 1;
            minX = MIN(minX, x); minY = MIN(minY, y); maxX = MAX(maxX, x); maxY = MAX(maxY, y);
            NSInteger start = alphaFirst ? 1 : 0;
            NSInteger end = bitmap.hasAlpha && !alphaFirst ? bitmap.samplesPerPixel - 1 : bitmap.samplesPerPixel;
            for (NSInteger channel = start; channel < end; channel++) {
                if (pixel[channel] != 0) { colored += 1; break; }
            }
        }
    }
    fprintf(stderr, "bitmap_stats name=%s transparent=%ld visible=%ld colored=%ld alpha_bounds=%ld,%ld,%ld,%ld\n",
        name.UTF8String, (long)transparent, (long)visible, (long)colored, (long)minX, (long)minY, (long)maxX, (long)maxY);
}

static NSBitmapImageRep *compositeOnWindowBackground(NSBitmapImageRep *source) {
    NSBitmapImageRep *result = [[NSBitmapImageRep alloc] initWithBitmapDataPlanes:NULL pixelsWide:source.pixelsWide
        pixelsHigh:source.pixelsHigh bitsPerSample:8 samplesPerPixel:4 hasAlpha:YES isPlanar:NO
        colorSpaceName:NSDeviceRGBColorSpace bytesPerRow:0 bitsPerPixel:0];
    NSImage *image = [[NSImage alloc] initWithSize:NSMakeSize(source.pixelsWide, source.pixelsHigh)];
    [image addRepresentation:source];
    [NSGraphicsContext saveGraphicsState];
    NSGraphicsContext.currentContext = [NSGraphicsContext graphicsContextWithBitmapImageRep:result];
    [NSColor.windowBackgroundColor setFill];
    NSRectFill(NSMakeRect(0, 0, source.pixelsWide, source.pixelsHigh));
    [image drawInRect:NSMakeRect(0, 0, source.pixelsWide, source.pixelsHigh) fromRect:NSZeroRect
        operation:NSCompositingOperationSourceOver fraction:1 respectFlipped:YES hints:nil];
    [NSGraphicsContext restoreGraphicsState];
    return result;
}

static NSBitmapImageRep *renderBitmap(NSView *view) {
    settleView(view);
    [view layoutSubtreeIfNeeded];
    [view.window displayIfNeeded];
    NSRect bounds = view.bounds;
    NSRect backing = [view convertRectToBacking:bounds];
    NSBitmapImageRep *bitmap = [view bitmapImageRepForCachingDisplayInRect:bounds];
    assert(bitmap != nil && bitmap.pixelsWide == (NSInteger)llround(backing.size.width)
        && bitmap.pixelsHigh == (NSInteger)llround(backing.size.height));
    [view cacheDisplayInRect:bounds toBitmapImageRep:bitmap];
    fprintf(stderr, "render_diagnostic method=cacheDisplay width=%ld height=%ld bytes_per_row=%ld samples=%ld alpha=%s varied_visible_pixels=%s\n",
        (long)bitmap.pixelsWide, (long)bitmap.pixelsHigh, (long)bitmap.bytesPerRow,
        (long)bitmap.samplesPerPixel, bitmap.hasAlpha ? "true" : "false",
        bitmapHasRenderedContent(bitmap) ? "true" : "false");
    fflush(stderr);
    assert(bitmapHasRenderedContent(bitmap));
    return bitmap;
}

static void printFrames(NSView *view, NSUInteger depth) {
    fprintf(stderr, "view_frame depth=%lu class=%s x=%.0f y=%.0f width=%.0f height=%.0f hidden=%s layer=%s\n",
        (unsigned long)depth, NSStringFromClass(view.class).UTF8String, view.frame.origin.x, view.frame.origin.y,
        view.frame.size.width, view.frame.size.height, view.hidden ? "true" : "false", view.wantsLayer ? "true" : "false");
    for (NSView *child in view.subviews) printFrames(child, depth + 1);
}

static uint64_t bitmapHash(NSView *view) {
    NSBitmapImageRep *bitmap = renderBitmap(view);
    uint64_t hash = UINT64_C(1469598103934665603);
    unsigned char *bytes = bitmap.bitmapData;
    NSInteger rowBytes = bitmap.pixelsWide * bitmap.samplesPerPixel;
    assert(bytes != NULL && rowBytes > 0 && bitmap.bitsPerSample == 8 && !bitmap.isPlanar);
    for (NSInteger y = 0; y < bitmap.pixelsHigh; y++) {
        for (NSInteger x = 0; x < rowBytes; x++) {
            hash = (hash ^ bytes[y * bitmap.bytesPerRow + x]) * UINT64_C(1099511628211);
        }
    }
    return hash;
}

static void retainBitmap(NSView *view) {
    if (evidencePNG == nil) return;
    settleView(view);
    printFrames(view, 0);
    fflush(stderr);
    NSBitmapImageRep *bitmap = renderBitmap(view);
    printBitmapStats(@"raw_cache", bitmap);
    NSData *rawPNG = [bitmap representationUsingType:NSBitmapImageFileTypePNG properties:@{}];
    NSString *rawPath = [[evidencePNG stringByDeletingPathExtension] stringByAppendingString:@".raw.png"];
    assert(rawPNG != nil && [rawPNG writeToFile:rawPath atomically:YES]);
    NSBitmapImageRep *composited = compositeOnWindowBackground(bitmap);
    printBitmapStats(@"window_background_composite", composited);
    assert(bitmapHasRenderedContent(composited));
    NSData *png = [composited representationUsingType:NSBitmapImageFileTypePNG properties:@{}];
    assert(png != nil && [png writeToFile:evidencePNG atomically:YES]);
    fflush(stderr);
}

static void assertAccessibility(RDXPermissionGuide *guide) {
    NSString *buttonClass = NSStringFromClass(guide.screenButton.class) ?: @"<nil>";
    NSString *buttonRole = guide.screenButton.accessibilityRole ?: @"<nil>";
    NSString *cellClass = NSStringFromClass(guide.screenButton.cell.class) ?: @"<nil>";
    NSString *cellRole = guide.screenButton.cell.accessibilityRole ?: @"<nil>";
    id descendant = NSAccessibilityUnignoredDescendant(guide.screenButton);
    id controlDescendant = NSAccessibilityUnignoredDescendant(guide.controlButton);
    NSString *descendantClass = descendant ? NSStringFromClass([descendant class]) : @"<nil>";
    NSString *descendantRole = [descendant accessibilityRole] ?: @"<nil>";
    NSString *descendantLabel = [descendant accessibilityLabel] ?: @"<nil>";
    fprintf(stderr, "accessibility_diagnostic button_class=%s button_role=%s "
        "button_element=%s cell_class=%s cell_role=%s descendant_class=%s descendant_role=%s "
        "descendant_label=%s window_visible=%s content_frame=%.0fx%.0f content_layer=%s\n",
        buttonClass.UTF8String, buttonRole.UTF8String, guide.screenButton.isAccessibilityElement ? "true" : "false",
        cellClass.UTF8String, cellRole.UTF8String, descendantClass.UTF8String, descendantRole.UTF8String,
        descendantLabel.UTF8String, guide.window.visible ? "true" : "false", guide.window.contentView.bounds.size.width,
        guide.window.contentView.bounds.size.height, guide.window.contentView.wantsLayer ? "true" : "false");
    fflush(stderr);
    assert([guide.window.accessibilityRole isEqualToString:NSAccessibilityWindowRole]);
    assert([[descendant accessibilityRole] isEqualToString:NSAccessibilityButtonRole]);
    assert([[controlDescendant accessibilityRole] isEqualToString:NSAccessibilityButtonRole]);
    assert([[NSAccessibilityUnignoredDescendant(guide.refreshButton) accessibilityRole] isEqualToString:NSAccessibilityButtonRole]);
    assert([[NSAccessibilityUnignoredDescendant(guide.dismissButton) accessibilityRole] isEqualToString:NSAccessibilityButtonRole]);
    assert([[descendant accessibilityLabel] isEqualToString:@"Allow Screen Recording"]);
    assert([[controlDescendant accessibilityLabel] isEqualToString:[@"Allowed " stringByAppendingString:RDXControlPaneName()]]);
    assert([guide.screenButton.accessibilityLabel containsString:@"Screen Recording"]);
    assert([guide.controlButton.accessibilityLabel containsString:RDXControlPaneName()]);
    assert(guide.screenButton.title.length > 0 && guide.controlButton.title.length > 0 && guide.refreshButton.title.length > 0 && guide.dismissButton.title.length > 0);
    assert(countButtons(guide.window.contentView) == 6);
    assert((guide.window.styleMask & NSWindowStyleMaskResizable) != 0);
    assert(NSEqualSizes(guide.window.contentMinSize, NSMakeSize(500, 490)));
}

static RDXPermissionGuide *makeGuide(FixtureContext *context) {
    RDXPermissionAdapters adapters = {context, requestAdapter, settingsAdapter};
    RDXPermissionGuide *guide = [[RDXPermissionGuide alloc] initWithContext:context action:actionCallback adapters:adapters];
    context->guide = guide;
    return guide;
}

static NSUInteger adapterTotal(FixtureContext *context) {
    NSUInteger total = 0;
    for (NSUInteger index = 0; index < FixtureEffectCount; index++) {
        total += context->requestCount[index] + context->settingsCount[index];
    }
    return total;
}

static void emit(NSString *name, BOOL passed) {
    printf("{\"kind\":\"case\",\"case\":\"%s\",\"passed\":%s}\n", name.UTF8String, passed ? "true" : "false");
    fflush(stdout);
}

static void finishCase(NSString *name, RDXPermissionGuide *__strong *guide, NSUInteger baseline) {
    finishedWindow = (*guide).window;
    finishedName = name;
    finishedBaseline = baseline;
    [*guide close];
    assert((*guide).window == nil && (*guide).screenButton == nil && (*guide).controlButton == nil);
    assert((*guide).restartButton == nil && (*guide).refreshButton == nil && (*guide).dismissButton == nil && (*guide).notice == nil);
    *guide = nil;
}

static void verifyFinishedCase(void) {
    NSDate *deadline = [NSDate dateWithTimeIntervalSinceNow:0.1];
    BOOL absent = NO;
    NSUInteger count = NSUIntegerMax;
    do {
        @autoreleasepool {
            [[NSRunLoop mainRunLoop] runMode:NSDefaultRunLoopMode beforeDate:[NSDate dateWithTimeIntervalSinceNow:0.01]];
            absent = finishedWindow == nil;
            count = NSApp.windows.count;
        }
    } while ((!absent || count != finishedBaseline) && [deadline timeIntervalSinceNow] > 0);
    BOOL passed = absent && count == finishedBaseline;
    fprintf(stderr, "cleanup_diagnostic case=%s weak_window=%s app_windows=%lu baseline=%lu\n",
        finishedName.UTF8String, absent ? "nil" : "alive", (unsigned long)count,
        (unsigned long)finishedBaseline);
    fflush(stderr);
    emit(finishedName, passed);
    assert(passed);
    finishedName = nil;
}

/* The name every window takes for the Accessibility pane is the one this macOS shows: macOS 27 renamed it. The
   running version is read independently of the helper's own @available check. */
static void assertControlPaneName(void) {
    assert([RDXControlPaneNameWhere(NO) isEqualToString:@"Accessibility"]);
    assert([RDXControlPaneNameWhere(YES) isEqualToString:@"Device Control and Data Access"]);
    char version[32] = {0};
    size_t length = sizeof(version) - 1;
    assert(sysctlbyname("kern.osproductversion", version, &length, NULL, 0) == 0);
    BOOL isRenamed = atoi(version) >= 27;
    assert([RDXControlPaneName() isEqualToString:RDXControlPaneNameWhere(isRenamed)]);
}

static void runCases(void) {
    assertControlPaneName();
    NSUInteger baseline = NSApp.windows.count;
    @autoreleasepool {
        FixtureContext context = {0};
        context.view = view(row(RDXPermissionMissing, RDXPermissionSettings), row(RDXPermissionAllowed, RDXPermissionNoAction), 1, YES, NO, NO);
        RDXPermissionGuide *guide = makeGuide(&context);
        [guide applyView:context.view];
        assert(guide.restartButton.hidden && !guide.restartButton.enabled);
        context.view.phase = RDXPermissionRestartOffered;
        [guide applyView:context.view];
        assert(!guide.restartButton.hidden && guide.restartButton.enabled);
        assert([guide.notice.stringValue containsString:@"If you enabled Screen Recording"]);
        context.view.restart_for = RDXPermissionRestartForAccessibility;
        [guide applyView:context.view];
        assert([guide.notice.stringValue hasPrefix:[RDXControlPaneName() stringByAppendingString:@" is allowed. Restart RDX"]]);
        assert(![guide.notice.stringValue containsString:@"Screen Recording"]);
        context.view.restart_for = RDXPermissionRestartForScreen | RDXPermissionRestartForAccessibility;
        [guide applyView:context.view];
        assert([guide.notice.stringValue containsString:@"If you enabled Screen Recording"]);
        assert([guide.notice.stringValue containsString:[@"also applies " stringByAppendingString:RDXControlPaneName()]]);
        context.view.restart_for = RDXPermissionRestartForEventPosting;
        [guide applyView:context.view];
        assert([guide.notice.stringValue hasPrefix:[[@"If " stringByAppendingString:RDXControlPaneName()] stringByAppendingString:@" is already on"]]);
        context.view.restart_for = 0;
        assert([[NSAccessibilityUnignoredDescendant(guide.restartButton) accessibilityLabel] isEqualToString:@"Restart RDX and continue"]);
        [guide.restartButton performClick:nil];
        assert(context.actionCount[RDXPermissionRestart] == 1 && adapterTotal(&context) == 0);
        assert(guide.restartButton.hidden && !guide.refreshButton.enabled && !guide.dismissButton.enabled);
        context.view.phase = RDXPermissionRestartPreparing;
        context.view.native_lifetime = YES;
        [guide applyView:context.view];
        assert(guide.dismissButton.enabled && [guide.dismissButton.title isEqualToString:@"Cancel hosting"]);
        assert(!guide.screenButton.enabled && !guide.controlButton.enabled && !guide.refreshButton.enabled);
        assert([guide.notice.stringValue containsString:@"preparing"]);
        [guide.dismissButton performClick:nil];
        assert(context.actionCount[RDXPermissionDismiss] == 1 && !guide.window.visible);
        context.view.visible = YES;
        context.view.phase = RDXPermissionRestartRequired;
        context.view.disabled = NO;
        [guide applyView:context.view];
        assert(guide.restartButton.hidden && [guide.notice.stringValue containsString:@"still unavailable"]);
        [guide applyView:context.view];
        assert([guide.notice.stringValue containsString:@"still unavailable"]);
        context.view.restart_for = RDXPermissionRestartForAccessibility;
        [guide applyView:context.view];
        assert([guide.notice.stringValue hasPrefix:[RDXControlPaneName() stringByAppendingString:@" is allowed. Quit and reopen RDX manually"]]);
        context.view.restart_for = RDXPermissionRestartForEventPosting;
        [guide applyView:context.view];
        assert([guide.notice.stringValue containsString:@"If it is already on in System Settings"]);
        context.view.restart_for = 0;
        context.view.phase = RDXPermissionRestartFailed;
        [guide applyView:context.view];
        assert(guide.restartButton.hidden && [guide.notice.stringValue containsString:@"could not prepare"]);
        finishCase(@"restart_guidance", &guide, baseline);
    }
    verifyFinishedCase();
    @autoreleasepool {
        FixtureContext context = {0};
        context.view = view(row(RDXPermissionAllowed, RDXPermissionNoAction), row(RDXPermissionAllowed, RDXPermissionNoAction), 0, NO, NO, NO);
        RDXPermissionGuide *guide = makeGuide(&context);
        [guide applyView:context.view];
        assert(guide.window == nil && adapterTotal(&context) == 0);
        finishCase(@"existing_grants", &guide, baseline);
    }
    verifyFinishedCase();
    @autoreleasepool {
        FixtureContext context = {0};
        context.view = view(row(RDXPermissionMissing, RDXPermissionAllow), row(RDXPermissionAllowed, RDXPermissionNoAction), 1, YES, NO, NO);
        context.screenEffect = RDXPermissionRequestScreen;
        RDXPermissionGuide *guide = makeGuide(&context);
        [guide applyView:context.view];
        retainBitmap(guide.window.contentView);
        assertAccessibility(guide);
        assert([guide.screenButton.title isEqualToString:@"Allow"]);
        [guide.screenButton performClick:nil];
        assert(context.requestCount[RDXPermissionRequestScreen] == 1 && context.actionCount[RDXPermissionScreen] == 1);
        finishCase(@"capture_missing", &guide, baseline);
    }
    verifyFinishedCase();
    @autoreleasepool {
        FixtureContext context = {0};
        context.view = view(row(RDXPermissionAllowed, RDXPermissionNoAction), row(RDXPermissionMissing, RDXPermissionAllow), 1, YES, NO, NO);
        context.controlEffect = RDXPermissionRequestAccessibility;
        RDXPermissionGuide *guide = makeGuide(&context);
        [guide applyView:context.view];
        [guide.controlButton performClick:nil];
        assert(context.requestCount[RDXPermissionRequestAccessibility] == 1 && !guide.screenButton.enabled);
        finishCase(@"input_missing", &guide, baseline);
    }
    verifyFinishedCase();
    @autoreleasepool {
        FixtureContext context = {0};
        context.view = view(row(RDXPermissionMissing, RDXPermissionAllow), row(RDXPermissionMissing, RDXPermissionAllow), 1, YES, NO, NO);
        context.screenEffect = RDXPermissionRequestScreen;
        context.controlEffect = RDXPermissionRequestEventPosting;
        RDXPermissionGuide *guide = makeGuide(&context);
        [guide applyView:context.view];
        [guide.screenButton performClick:nil];
        [guide.controlButton performClick:nil];
        assert(context.requestCount[RDXPermissionRequestScreen] == 1 && context.requestCount[RDXPermissionRequestEventPosting] == 1);
        finishCase(@"both_missing", &guide, baseline);
    }
    verifyFinishedCase();
    @autoreleasepool {
        FixtureContext context = {0};
        context.view = view(row(RDXPermissionUnknown, RDXPermissionCheck), row(RDXPermissionAllowed, RDXPermissionNoAction), 1, YES, NO, NO);
        RDXPermissionGuide *guide = makeGuide(&context);
        [guide applyView:context.view];
        assert(containsText(guide.window.contentView, @"Unable to check access") && adapterTotal(&context) == 0);
        finishCase(@"unknown", &guide, baseline);
    }
    verifyFinishedCase();
    @autoreleasepool {
        FixtureContext context = {0};
        context.view = view(row(RDXPermissionMissing, RDXPermissionAllow), row(RDXPermissionMissing, RDXPermissionAllow), 1, YES, NO, NO);
        context.screenEffect = RDXPermissionRequestScreen;
        context.controlEffect = RDXPermissionRequestAccessibility;
        context.nested = YES;
        RDXPermissionGuide *guide = makeGuide(&context);
        [guide applyView:context.view];
        [guide.screenButton performClick:nil];
        assert(context.requestCount[RDXPermissionRequestScreen] == 1 && context.requestCount[RDXPermissionRequestAccessibility] == 0);
        assert(context.actionCount[RDXPermissionScreen] == 1 && context.actionCount[RDXPermissionControl] == 0 && context.actionCount[RDXPermissionDismiss] == 1);
        assert(!guide.requestInFlight);
        finishCase(@"click_scoped_dedup", &guide, baseline);
    }
    verifyFinishedCase();
    @autoreleasepool {
        FixtureContext context = {0};
        context.view = view(row(RDXPermissionMissing, RDXPermissionAllow), row(RDXPermissionAllowed, RDXPermissionNoAction), 1, YES, NO, NO);
        RDXPermissionGuide *guide = makeGuide(&context);
        [guide applyView:context.view];
        uint64_t before = bitmapHash(guide.window.contentView);
        context.view.screen = row(RDXPermissionAllowed, RDXPermissionNoAction);
        [guide.refreshButton performClick:nil];
        uint64_t after = bitmapHash(guide.window.contentView);
        assert(before != after && adapterTotal(&context) == 0 && context.actionCount[RDXPermissionRefresh] == 1);
        finishCase(@"refresh", &guide, baseline);
    }
    verifyFinishedCase();
    @autoreleasepool {
        FixtureContext context = {0};
        context.view = view(row(RDXPermissionMissing, RDXPermissionAllow), row(RDXPermissionAllowed, RDXPermissionNoAction), 1, YES, NO, NO);
        context.screenEffect = RDXPermissionRequestScreen;
        RDXPermissionGuide *guide = makeGuide(&context);
        [guide applyView:context.view];
        context.view.screen = row(RDXPermissionAllowed, RDXPermissionNoAction);
        context.view.visible = 0;
        [guide.screenButton performClick:nil];
        assert(context.requestCount[RDXPermissionRequestScreen] == 1 && !guide.window.visible);
        finishCase(@"grant_recovery", &guide, baseline);
    }
    verifyFinishedCase();
    @autoreleasepool {
        FixtureContext context = {0};
        context.view = view(row(RDXPermissionMissing, RDXPermissionAllow), row(RDXPermissionUnknown, RDXPermissionCheck), 0, NO, YES, NO);
        RDXPermissionGuide *guide = makeGuide(&context);
        [guide applyView:context.view];
        assert(guide.window == nil && adapterTotal(&context) == 0);
        finishCase(@"automatic_quiet", &guide, baseline);
    }
    verifyFinishedCase();
    @autoreleasepool {
        FixtureContext context = {0};
        context.view = view(row(RDXPermissionMissing, RDXPermissionAllow), row(RDXPermissionMissing, RDXPermissionAllow), 10, YES, YES, YES);
        RDXPermissionGuide *guide = makeGuide(&context);
        NSUInteger activations = activationCount;
        NSUInteger presentations = presentationCount;
        [guide applyView:context.view];
        [guide applyView:context.view];
        context.view.presentation += 1;
        [guide performAction:RDXPermissionReveal];
        assert(activationCount == activations + 2 && presentationCount == presentations + 2);
        assert(context.actionCount[RDXPermissionReveal] == 1 && !guide.screenButton.enabled && !guide.controlButton.enabled);
        finishCase(@"menu_presentation", &guide, baseline);
    }
    verifyFinishedCase();
    @autoreleasepool {
        FixtureContext context = {0};
        context.view = view(row(RDXPermissionMissing, RDXPermissionAllow), row(RDXPermissionAllowed, RDXPermissionNoAction), 1, YES, YES, NO);
        RDXPermissionGuide *guide = makeGuide(&context);
        [guide applyView:context.view];
        assert([guide.dismissButton.title isEqualToString:@"Set up later"]);
        [guide.dismissButton performClick:nil];
        assert(context.actionCount[RDXPermissionDismiss] == 1 && adapterTotal(&context) == 0 && !guide.window.visible);
        finishCase(@"defer", &guide, baseline);
    }
    verifyFinishedCase();
    @autoreleasepool {
        FixtureContext context = {0};
        context.view = view(row(RDXPermissionMissing, RDXPermissionAllow), row(RDXPermissionMissing, RDXPermissionAllow), 1, YES, NO, NO);
        context.screenEffect = RDXPermissionRequestScreen;
        context.nested = YES;
        RDXPermissionGuide *guide = makeGuide(&context);
        [guide applyView:context.view];
        [guide.screenButton performClick:nil];
        assert(context.actionCount[RDXPermissionDismiss] == 1 && context.closeRetainedDuringRequest);
        assert(!guide.requestInFlight && !guide.window.visible);
        finishCase(@"nested_stop", &guide, baseline);
    }
    verifyFinishedCase();
    @autoreleasepool {
        FixtureContext context = {0};
        context.view = view(row(RDXPermissionUnknown, RDXPermissionCheck), row(RDXPermissionMissing, RDXPermissionSettings), 1, YES, NO, YES);
        context.view.phase = RDXPermissionCleanupUncertain;
        RDXPermissionGuide *guide = makeGuide(&context);
        [guide applyView:context.view];
        assert(!guide.screenButton.enabled && !guide.controlButton.enabled && !guide.dismissButton.enabled);
        assert([guide.notice.stringValue containsString:@"Cleanup is not confirmed"] && adapterTotal(&context) == 0);
        finishCase(@"cleanup_uncertain", &guide, baseline);
    }
    verifyFinishedCase();
    @autoreleasepool {
        FixtureContext context = {0};
        context.view = view(row(RDXPermissionMissing, RDXPermissionSettings), row(RDXPermissionAllowed, RDXPermissionNoAction), 1, YES, NO, NO);
        context.screenEffect = RDXPermissionOpenScreenSettings;
        RDXPermissionGuide *guide = makeGuide(&context);
        [guide applyView:context.view];
        [guide.screenButton performClick:nil];
        assert(context.settingsCount[RDXPermissionOpenScreenSettings] == 1 && context.requestCount[RDXPermissionOpenScreenSettings] == 0);
        finishCase(@"settings", &guide, baseline);
    }
    verifyFinishedCase();
    @autoreleasepool {
        // The Local Network row gates nothing: allowed, it offers nothing; off, not answered or
        // not known, its one action opens the Local Network settings and requests nothing.
        FixtureContext context = {0};
        context.view = view(row(RDXPermissionAllowed, RDXPermissionNoAction), row(RDXPermissionAllowed, RDXPermissionNoAction), 1, YES, NO, NO);
        context.localNetworkEffect = RDXPermissionOpenLocalNetworkSettings;
        RDXPermissionGuide *guide = makeGuide(&context);
        [guide applyView:context.view];
        assert(!guide.localNetworkButton.enabled && [guide.localNetworkStatus.stringValue isEqualToString:@"Allowed"]);
        const struct { uint32_t status; NSString *said; } states[] = {
            {RDXPermissionMissing, @"Off in System Settings"},
            {RDXPermissionUnanswered, @"Not answered yet"},
            {RDXPermissionUnknown, @"Not known yet"},
        };
        for (size_t index = 0; index < sizeof(states) / sizeof(states[0]); index++) {
            context.view.local_network = row(states[index].status, RDXPermissionSettings);
            [guide applyView:context.view];
            assert([guide.localNetworkStatus.stringValue isEqualToString:states[index].said]);
            assert(guide.localNetworkButton.enabled && [guide.localNetworkButton.title isEqualToString:@"Open Local Network Settings"]);
            [guide.localNetworkButton performClick:nil];
            assert(context.settingsCount[RDXPermissionOpenLocalNetworkSettings] == index + 1);
        }
        assert(context.actionCount[RDXPermissionLocalNetwork] == 3 && context.requestCount[RDXPermissionOpenLocalNetworkSettings] == 0);
        context.view.disabled = YES;
        [guide applyView:context.view];
        assert(!guide.localNetworkButton.enabled);
        finishCase(@"local_network", &guide, baseline);
    }
    verifyFinishedCase();
}

@interface FixtureDelegate : NSObject <NSApplicationDelegate>
@end

@implementation FixtureDelegate
- (void)applicationDidFinishLaunching:(NSNotification *)notification {
    (void)notification;
    dispatch_async(dispatch_get_main_queue(), ^{
        runCases();
        puts("{\"kind\":\"final\",\"passed\":true,\"scope\":\"native_permission_guide_controller\"}");
        fflush(stdout);
        [NSApp terminate:nil];
    });
}
@end

int main(int argc, const char *argv[]) {
    @autoreleasepool {
        assert(argc == 1 || argc == 2);
        if (argc == 2) evidencePNG = [NSString stringWithUTF8String:argv[1]];
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, INT64_C(10000000000)), dispatch_get_global_queue(QOS_CLASS_DEFAULT, 0), ^{
            _exit(2);
        });
        [NSApplication sharedApplication];
        [NSApp setActivationPolicy:NSApplicationActivationPolicyAccessory];
        Method activate = class_getInstanceMethod(NSApplication.class, @selector(activateIgnoringOtherApps:));
        originalActivate = method_setImplementation(activate, (IMP)countActivate);
        Method present = class_getInstanceMethod(NSWindow.class, @selector(makeKeyAndOrderFront:));
        originalPresent = method_setImplementation(present, (IMP)countPresent);
        __attribute__((objc_precise_lifetime)) FixtureDelegate *delegate = [FixtureDelegate new];
        NSApp.delegate = delegate;
        [NSApp run];
        method_setImplementation(activate, originalActivate);
        method_setImplementation(present, originalPresent);
    }
    return 0;
}
