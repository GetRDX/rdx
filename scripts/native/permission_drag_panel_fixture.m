#import <AppKit/AppKit.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#import "../../crates/rdx-host/native/permission_drag_rules.h"

/* Defined in permission_drag_panel.m: the panel laid out but never shown. */
NSWindow *rdx_permission_drag_panel_preview(uint32_t service, bool isSettingsRight);

static const CGFloat FixtureInset = 16;
static int failures;

static void check(BOOL isPassing, NSString *what) {
    if (!isPassing) failures += 1;
    printf("{\"kind\":\"check\",\"name\":\"%s\",\"passed\":%s}\n", what.UTF8String, isPassing ? "true" : "false");
}

static void collect(NSView *view, Class kind, NSMutableArray *found) {
    if ([view isKindOfClass:kind]) [found addObject:view];
    for (NSView *child in view.subviews) collect(child, kind, found);
}

static void printFrames(NSView *view, NSView *content, unsigned depth) {
    NSRect frame = [view convertRect:view.bounds toView:content];
    fprintf(stderr, "view_frame depth=%u class=%s x=%.1f y=%.1f width=%.1f height=%.1f\n", depth,
        NSStringFromClass(view.class).UTF8String, frame.origin.x, frame.origin.y, frame.size.width, frame.size.height);
    for (NSView *child in view.subviews) printFrames(child, content, depth + 1);
}

static BOOL isInside(NSView *view, NSView *content, CGFloat inset) {
    NSRect frame = [view.superview convertRect:[view alignmentRectForFrame:view.frame] toView:content];
    return NSContainsRect(NSInsetRect(content.bounds, inset - 0.5, inset - 0.5), frame);
}

/* Every label sits inside the insets and is tall enough for its wrapped text, so none is clipped. */
static void checkLabels(NSView *content, NSString *side) {
    NSMutableArray<NSTextField *> *labels = [NSMutableArray array];
    collect(content, NSTextField.class, labels);
    check(labels.count == 3, [side stringByAppendingString:@"_three_labels"]);
    for (NSTextField *label in labels) {
        NSSize needed = [label.cell cellSizeForBounds:NSMakeRect(0, 0, label.bounds.size.width, CGFLOAT_MAX)];
        NSString *name = [NSString stringWithFormat:@"%@_label_%lu", side, (unsigned long)[labels indexOfObject:label]];
        check(isInside(label, content, FixtureInset), [name stringByAppendingString:@"_inside_insets"]);
        check(needed.height <= label.bounds.size.height + 0.5 && needed.width <= label.bounds.size.width + 0.5,
            [name stringByAppendingString:@"_text_fits"]);
    }
}

static void checkArt(NSView *content, NSString *side) {
    NSMutableArray<NSImageView *> *images = [NSMutableArray array];
    collect(content, NSImageView.class, images);
    check(images.count == 2, [side stringByAppendingString:@"_icon_and_arrow"]);
    for (NSImageView *image in images) {
        NSString *name = [NSString stringWithFormat:@"%@_image_%lu", side, (unsigned long)[images indexOfObject:image]];
        check(image.image != nil, [name stringByAppendingString:@"_has_image"]);
        check(image.bounds.size.width >= 16 && image.bounds.size.height >= 16, [name stringByAppendingString:@"_sized"]);
        check(isInside(image, content, FixtureInset), [name stringByAppendingString:@"_inside_insets"]);
    }
}

static BOOL render(NSView *content, NSAppearance *appearance, NSString *path) {
    NSRect bounds = content.bounds;
    NSBitmapImageRep *view = [content bitmapImageRepForCachingDisplayInRect:bounds];
    if (view == nil) return NO;
    [content cacheDisplayInRect:bounds toBitmapImageRep:view];
    NSBitmapImageRep *page = [view copy];
    if (page == nil) return NO;
    // graphicsContextWithBitmapImageRep: draws in the rep's point coordinate space
    // (backing pixels divided by Retina backing scale), so draw using page.size,
    // not pixelsWide/pixelsHigh, to avoid 2x clipping on Retina displays.
    NSRect drawRect = NSMakeRect(0, 0, page.size.width, page.size.height);
    [appearance performAsCurrentDrawingAppearance:^{
        [NSGraphicsContext saveGraphicsState];
        NSGraphicsContext.currentContext = [NSGraphicsContext graphicsContextWithBitmapImageRep:page];
        [NSColor.windowBackgroundColor setFill];
        NSRectFill(drawRect);
        [view drawInRect:drawRect fromRect:NSZeroRect
            operation:NSCompositingOperationSourceOver fraction:1 respectFlipped:YES hints:nil];
        [NSGraphicsContext restoreGraphicsState];
    }];
    NSData *png = [page representationUsingType:NSBitmapImageFileTypePNG properties:@{}];
    return png != nil && [png writeToFile:path atomically:YES];
}

static void renderSide(bool isSettingsRight, NSAppearanceName name, NSString *path) {
    NSString *side = [NSString stringWithFormat:@"%@_%@", isSettingsRight ? @"settings_right" : @"settings_left",
        [name isEqual:NSAppearanceNameDarkAqua] ? @"dark" : @"light"];
    NSWindow *panel = rdx_permission_drag_panel_preview(RDX_DRAG_SERVICE_SCREEN, isSettingsRight);
    NSAppearance *appearance = [NSAppearance appearanceNamed:name];
    panel.appearance = appearance;
    NSView *content = panel.contentView;
    [content layoutSubtreeIfNeeded];
    printFrames(content, content, 0);
    checkArt(content, side);
    checkLabels(content, side);
    check(!panel.isVisible, [side stringByAppendingString:@"_not_shown"]);
    if (path) check(render(content, appearance, path), [side stringByAppendingString:@"_png_written"]);
}

/* Usage: permission-drag-panel-fixture [light.png dark.png]. Checks the panel's layout on both sides of System
   Settings and, given paths, writes it in light and dark appearance. Nothing is shown. */
int main(int argc, const char *argv[]) {
    @autoreleasepool {
        if (argc != 1 && argc != 3) return 2;
        [NSApplication sharedApplication];
        NSString *light = argc == 3 ? @(argv[1]) : nil;
        NSString *dark = argc == 3 ? @(argv[2]) : nil;
        renderSide(false, NSAppearanceNameAqua, light);
        renderSide(false, NSAppearanceNameDarkAqua, dark);
        renderSide(true, NSAppearanceNameAqua, nil);
        printf("{\"kind\":\"final\",\"passed\":%s,\"scope\":\"native_permission_drag_panel_layout\"}\n",
            failures ? "false" : "true");
        return failures ? 1 : 0;
    }
}
