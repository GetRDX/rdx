#import "cursor_observer.h"
#import <AppKit/AppKit.h>
#import <ImageIO/ImageIO.h>
#include <math.h>

static const size_t RDX_CURSOR_MAX_PIXELS = 256;
static const CGFloat RDX_CURSOR_MAX_SCALE = 4;

static uint64_t rdx_cursor_hash(uint64_t hash, const void *bytes, size_t length) {
    const uint8_t *data = bytes;
    for (size_t index = 0; index < length; index++) {
        hash ^= data[index];
        hash *= 0x100000001b3ULL;
    }
    return hash;
}

static CGFloat rdx_cursor_scale(void) {
    NSPoint location = NSEvent.mouseLocation;
    NSScreen *screen = NSScreen.mainScreen;
    for (NSScreen *candidate in NSScreen.screens) {
        if (NSMouseInRect(location, candidate.frame, NO)) {
            screen = candidate;
            break;
        }
    }
    CGFloat scale = round(screen ? screen.backingScaleFactor : 1);
    return fmin(fmax(scale, 1), RDX_CURSOR_MAX_SCALE);
}

static BOOL rdx_cursor_png(CGImageRef rendered, uint8_t *png, size_t capacity, size_t *length) {
    NSMutableData *data = [NSMutableData data];
    CGImageDestinationRef destination = CGImageDestinationCreateWithData(
        (__bridge CFMutableDataRef)data, CFSTR("public.png"), 1, NULL);
    if (!destination) return NO;
    CGImageDestinationAddImage(destination, rendered, NULL);
    BOOL written = CGImageDestinationFinalize(destination);
    CFRelease(destination);
    if (!written || data.length == 0 || data.length > capacity) return NO;
    memcpy(png, data.bytes, data.length);
    *length = data.length;
    return YES;
}

int32_t rdx_cursor_is_blank(const uint8_t *rgba, size_t pixels) {
    if (!rgba) return 1;
    for (size_t index = 0; index < pixels; index++)
        if (rgba[index * 4 + 3] != 0) return 0;
    return 1;
}

uint32_t rdx_cursor_sample(int32_t has_known, uint64_t known_hash, uint8_t *png, size_t capacity,
    rdx_cursor_image *image) {
    if (!NSThread.isMainThread) return RDX_CURSOR_WRONG_THREAD;
    if (!png || !image) return RDX_CURSOR_UNAVAILABLE;
    @autoreleasepool {
        NSCursor *cursor = NSCursor.currentSystemCursor;
        NSImage *source = cursor.image;
        NSSize size = source.size;
        if (!source || !(size.width > 0) || !(size.height > 0)) return RDX_CURSOR_UNAVAILABLE;
        CGFloat scale = rdx_cursor_scale();
        size_t width = (size_t)ceil(size.width * scale), height = (size_t)ceil(size.height * scale);
        if (width > RDX_CURSOR_MAX_PIXELS || height > RDX_CURSOR_MAX_PIXELS) {
            scale = 1;
            width = (size_t)ceil(size.width);
            height = (size_t)ceil(size.height);
        }
        if (width == 0 || height == 0 || width > RDX_CURSOR_MAX_PIXELS || height > RDX_CURSOR_MAX_PIXELS)
            return RDX_CURSOR_UNAVAILABLE;
        CGColorSpaceRef space = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
        CGContextRef context = space ? CGBitmapContextCreate(NULL, width, height, 8, width * 4, space,
            (CGBitmapInfo)kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big) : NULL;
        if (space) CGColorSpaceRelease(space);
        if (!context) return RDX_CURSOR_UNAVAILABLE;
        NSGraphicsContext *graphics = [NSGraphicsContext graphicsContextWithCGContext:context flipped:NO];
        [NSGraphicsContext saveGraphicsState];
        NSGraphicsContext.currentContext = graphics;
        [source drawInRect:NSMakeRect(0, 0, width, height) fromRect:NSZeroRect
            operation:NSCompositingOperationCopy fraction:1];
        [NSGraphicsContext restoreGraphicsState];
        /* An image with nothing to see would leave the viewer's local cursor invisible; the
           viewer's default arrow is the better stand-in. */
        if (rdx_cursor_is_blank(CGBitmapContextGetData(context), width * height)) {
            CGContextRelease(context);
            return RDX_CURSOR_UNAVAILABLE;
        }
        /* NSCursor measures the hotspot from the image's top-left corner in points. */
        NSPoint hotspot = cursor.hotSpot;
        uint32_t hotspot_x = (uint32_t)fmin(fmax(round(hotspot.x * scale), 0), (CGFloat)(width - 1));
        uint32_t hotspot_y = (uint32_t)fmin(fmax(round(hotspot.y * scale), 0), (CGFloat)(height - 1));
        uint32_t metadata[5] = {(uint32_t)width, (uint32_t)height, hotspot_x, hotspot_y, (uint32_t)scale};
        uint64_t hash = rdx_cursor_hash(0xcbf29ce484222325ULL, metadata, sizeof(metadata));
        hash = rdx_cursor_hash(hash, CGBitmapContextGetData(context), width * height * 4);
        if (has_known && hash == known_hash) {
            CGContextRelease(context);
            return RDX_CURSOR_UNCHANGED;
        }
        CGImageRef rendered = CGBitmapContextCreateImage(context);
        CGContextRelease(context);
        size_t length = 0;
        BOOL encoded = rendered && rdx_cursor_png(rendered, png, capacity, &length);
        if (rendered) CGImageRelease(rendered);
        if (!encoded) return RDX_CURSOR_UNAVAILABLE;
        *image = (rdx_cursor_image){
            .hash = hash,
            .width = (uint32_t)width,
            .height = (uint32_t)height,
            .hotspot_x = hotspot_x,
            .hotspot_y = hotspot_y,
            .scale = (uint32_t)scale,
            .png_length = length,
        };
        return RDX_CURSOR_CHANGED;
    }
}
