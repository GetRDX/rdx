#import "still_capture.h"
#import "viewing_notice.h"
#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>
#import <ImageIO/ImageIO.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#include <math.h>
#include <stdlib.h>
#include <string.h>

/* What the completion handlers found, read by the waiting thread only after they signalled. A handler that answers
   after the wait ran out writes only here, never into the caller's memory. */
@interface RDXStillShot : NSObject
@property(nonatomic) int32_t outcome;
/* The CGImage ScreenCaptureKit gave, retained. */
@property(nonatomic, strong) id image;
@end

@implementation RDXStillShot
@end

int32_t rdx_still_available(void) {
    if (@available(macOS 14.0, *)) return 1;
    return 0;
}

void rdx_still_free(uint8_t *png) {
    free(png);
}

/* A configuration of `width` by `height` pixels as the session's stream takes them: sRGB BGRA, 8 bits a component,
   without the pointer or sound. */
static SCStreamConfiguration *rdx_still_configuration(size_t width, size_t height) {
    SCStreamConfiguration *configuration = [[SCStreamConfiguration alloc] init];
    configuration.width = width;
    configuration.height = height;
    configuration.pixelFormat = kCVPixelFormatType_32BGRA;
    configuration.colorSpaceName = kCGColorSpaceSRGB;
    configuration.showsCursor = NO;
    configuration.capturesAudio = NO;
    return configuration;
}

/* Whether `side` pixels, computed in points times a scale, is a side a still may have. */
static BOOL rdx_still_side_fits(double side) {
    return isfinite(side) && side >= 1 && side <= RDX_STILL_MAX_SIDE;
}

/* `image` as 8-bit sRGB: itself when it is already, else drawn into such a bitmap, which converts its colours. NULL
   when it cannot be drawn. The caller releases what this returns. */
static CGImageRef rdx_still_srgb(CGImageRef image) {
    CGColorSpaceRef space = CGImageGetColorSpace(image);
    CFStringRef name = space ? CGColorSpaceCopyName(space) : NULL;
    BOOL isSrgb = name && CFEqual(name, kCGColorSpaceSRGB);
    if (name) CFRelease(name);
    if (isSrgb && CGImageGetBitsPerComponent(image) == 8) return CGImageRetain(image);
    CGColorSpaceRef srgb = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    if (!srgb) return NULL;
    size_t width = CGImageGetWidth(image), height = CGImageGetHeight(image);
    CGContextRef context = CGBitmapContextCreate(NULL, width, height, 8, 0, srgb,
        (CGBitmapInfo)kCGImageAlphaPremultipliedFirst | kCGBitmapByteOrder32Little);
    CGColorSpaceRelease(srgb);
    if (!context) return NULL;
    CGContextDrawImage(context, CGRectMake(0, 0, width, height), image);
    CGImageRef drawn = CGBitmapContextCreateImage(context);
    CGContextRelease(context);
    return drawn;
}

/* `image` as a PNG of at most `maxBytes` bytes, copied into memory of its own for the caller. */
static int32_t rdx_still_encode(CGImageRef image, size_t maxBytes, uint8_t **png, size_t *length, uint32_t *width,
    uint32_t *height) {
    size_t pixelWidth = CGImageGetWidth(image), pixelHeight = CGImageGetHeight(image);
    if (pixelWidth == 0 || pixelHeight == 0) return RDX_STILL_FAILED;
    if (pixelWidth > RDX_STILL_MAX_SIDE || pixelHeight > RDX_STILL_MAX_SIDE) return RDX_STILL_TOO_LARGE;
    CGImageRef srgb = rdx_still_srgb(image);
    if (!srgb) return RDX_STILL_FAILED;
    NSMutableData *data = [NSMutableData data];
    CGImageDestinationRef destination = CGImageDestinationCreateWithData(
        (__bridge CFMutableDataRef)data, CFSTR("public.png"), 1, NULL);
    if (!destination) {
        CGImageRelease(srgb);
        return RDX_STILL_FAILED;
    }
    CGImageDestinationAddImage(destination, srgb, NULL);
    BOOL isWritten = CGImageDestinationFinalize(destination);
    CFRelease(destination);
    CGImageRelease(srgb);
    if (!isWritten || data.length == 0) return RDX_STILL_FAILED;
    if (data.length > maxBytes) return RDX_STILL_TOO_LARGE;
    uint8_t *bytes = malloc(data.length);
    if (!bytes) return RDX_STILL_FAILED;
    memcpy(bytes, data.bytes, data.length);
    *png = bytes;
    *length = data.length;
    *width = (uint32_t)pixelWidth;
    *height = (uint32_t)pixelHeight;
    return RDX_STILL_CAPTURED;
}

/* Takes one picture with `filter` and `configuration` into `shot`, then signals `done`. */
API_AVAILABLE(macos(14.0))
static void rdx_still_shoot(SCContentFilter *filter, SCStreamConfiguration *configuration, RDXStillShot *shot,
    dispatch_semaphore_t done) {
    [SCScreenshotManager captureImageWithFilter:filter configuration:configuration
        completionHandler:^(CGImageRef image, NSError *error) {
        if (error == nil && image != NULL) {
            shot.image = (__bridge id)image;
            shot.outcome = RDX_STILL_CAPTURED;
        }
        dispatch_semaphore_signal(done);
    }];
}

/* Runs `ask`, which signals `done` once `shot` holds the picture or why there is none, waits for it at most
   RDX_STILL_WAIT_MS, and encodes the picture. */
API_AVAILABLE(macos(14.0))
static int32_t rdx_still_take(void (^ask)(RDXStillShot *shot, dispatch_semaphore_t done), size_t maxBytes,
    uint8_t **png, size_t *length, uint32_t *width, uint32_t *height) {
    RDXStillShot *shot = [[RDXStillShot alloc] init];
    shot.outcome = RDX_STILL_FAILED;
    dispatch_semaphore_t done = dispatch_semaphore_create(0);
    ask(shot, done);
    dispatch_time_t deadline = dispatch_time(DISPATCH_TIME_NOW, (int64_t)RDX_STILL_WAIT_MS * NSEC_PER_MSEC);
    if (dispatch_semaphore_wait(done, deadline) != 0) return RDX_STILL_TIMED_OUT;
    if (shot.outcome != RDX_STILL_CAPTURED) return shot.outcome;
    return rdx_still_encode((__bridge CGImageRef)shot.image, maxBytes, png, length, width, height);
}

int32_t rdx_still_allowed(void) {
    if (!NSThread.isMainThread) return 0;
    // Asking for the grant would put a prompt in front of the person at this Mac at a remote request: a host without
    // it says it cannot take a still, and the permission guide stays the one place that asks.
    return CGPreflightScreenCaptureAccess() ? 1 : 0;
}

/* The host's own display list (rdx_video_display_list) reads these CoreGraphics display calls on the main thread
   only, and so does a still: its thread is handed the id and the pixels. */
int32_t rdx_still_find_display(const uint8_t key[16], rdx_still_display *display) {
    if (!NSThread.isMainThread || key == NULL || display == NULL) return 0;
    CGDirectDisplayID active[32];
    uint32_t found = 0;
    if (CGGetActiveDisplayList(32, active, &found) != kCGErrorSuccess) return 0;
    for (uint32_t index = 0; index < found; index++) {
        CFUUIDRef uuid = CGDisplayCreateUUIDFromDisplayID(active[index]);
        if (!uuid) continue;
        CFUUIDBytes bytes = CFUUIDGetUUIDBytes(uuid);
        CFRelease(uuid);
        if (memcmp(&bytes, key, sizeof(bytes)) != 0) continue;
        uint32_t pixelWidth = 0, pixelHeight = 0;
        if (!rdx_desktop_display_pixels(active[index], &pixelWidth, &pixelHeight)) return 0;
        *display = (rdx_still_display){.display_id = active[index], .width = pixelWidth, .height = pixelHeight};
        return 1;
    }
    return 0;
}

/* What a still is answered when ScreenCaptureKit lists no shareable content, by `error`. NOT_SHOWN only for its word
   that there is nothing to capture, no display list, no window list or no capture source, which is what it can say
   where nothing is shown (the login window); every other error, and no content without one, is a failure of
   ScreenCaptureKit, FAILED. */
static int32_t rdx_still_content_failure(NSError *error) {
    BOOL isNothing = [error.domain isEqualToString:SCStreamErrorDomain] &&
        (error.code == SCStreamErrorNoDisplayList || error.code == SCStreamErrorNoWindowList ||
            error.code == SCStreamErrorNoCaptureSource);
    return isNothing ? RDX_STILL_NOT_SHOWN : RDX_STILL_FAILED;
}

API_AVAILABLE(macos(14.0))
static int32_t rdx_still_display_capture(rdx_still_display target, size_t maxBytes, uint8_t **png, size_t *length,
    uint32_t *width, uint32_t *height) {
    if (target.width == 0 || target.height == 0) return RDX_STILL_FAILED;
    if (target.width > RDX_STILL_MAX_SIDE || target.height > RDX_STILL_MAX_SIDE) return RDX_STILL_TOO_LARGE;
    return rdx_still_take(^(RDXStillShot *shot, dispatch_semaphore_t done) {
        [SCShareableContent getShareableContentExcludingDesktopWindows:NO onScreenWindowsOnly:YES
            completionHandler:^(SCShareableContent *content, NSError *error) {
            if (error != nil || content == nil) {
                shot.outcome = rdx_still_content_failure(error);
                dispatch_semaphore_signal(done);
                return;
            }
            SCDisplay *selected = nil;
            for (SCDisplay *display in content.displays) {
                if (display.displayID == target.display_id) {
                    selected = display;
                    break;
                }
            }
            /* Nothing to show: the display the main thread found is gone since. */
            if (selected == nil) {
                shot.outcome = RDX_STILL_NOT_SHOWN;
                dispatch_semaphore_signal(done);
                return;
            }
            /* RDX Host's notice that the screen is viewed is the person's here, never in a picture. */
            uint32_t notice = rdx_viewing_notice_window_id();
            NSMutableArray<SCWindow *> *hidden = [NSMutableArray array];
            for (SCWindow *window in content.windows) {
                if (notice != 0 && window.windowID == notice) [hidden addObject:window];
            }
            SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:selected excludingWindows:hidden];
            rdx_still_shoot(filter, rdx_still_configuration(target.width, target.height), shot, done);
        }];
    }, maxBytes, png, length, width, height);
}

API_AVAILABLE(macos(14.0))
static int32_t rdx_still_window_capture(rdx_still_window window, size_t maxBytes, uint8_t **png, size_t *length,
    uint32_t *width, uint32_t *height) {
    double pixelWidth = round(window.width * window.scale);
    double pixelHeight = round(window.height * window.scale);
    BOOL isShape = window.process_id > 0 && isfinite(window.x) && isfinite(window.y) && window.width > 0 &&
        window.height > 0 && window.scale > 0 && isfinite(pixelWidth) && isfinite(pixelHeight);
    if (!isShape) return RDX_STILL_FAILED;
    if (!rdx_still_side_fits(pixelWidth) || !rdx_still_side_fits(pixelHeight)) return RDX_STILL_TOO_LARGE;
    CGRect shown = CGRectMake(window.x, window.y, window.width, window.height);
    return rdx_still_take(^(RDXStillShot *shot, dispatch_semaphore_t done) {
        /* The content the stream's window was found in: on-screen windows, without the desktop's. */
        [SCShareableContent getShareableContentExcludingDesktopWindows:YES onScreenWindowsOnly:YES
            completionHandler:^(SCShareableContent *content, NSError *error) {
            if (error != nil || content == nil) {
                shot.outcome = rdx_still_content_failure(error);
                dispatch_semaphore_signal(done);
                return;
            }
            SCDisplay *selected = nil;
            SCRunningApplication *owner = nil;
            for (SCDisplay *display in content.displays) {
                if (display.displayID == window.display_id) selected = display;
            }
            for (SCRunningApplication *application in content.applications) {
                if (application.processID == window.process_id) owner = application;
            }
            /* Nothing to show: the window's display or its application is gone since the main thread copied it. */
            if (selected == nil || owner == nil) {
                shot.outcome = RDX_STILL_NOT_SHOWN;
                dispatch_semaphore_signal(done);
                return;
            }
            /* The application's windows alone, with its menus, sheets and popups, as the stream shows them. */
            SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:selected
                includingApplications:@[owner] exceptingWindows:@[]];
            SCStreamConfiguration *configuration =
                rdx_still_configuration((size_t)pixelWidth, (size_t)pixelHeight);
            configuration.sourceRect = shown;
            rdx_still_shoot(filter, configuration, shot, done);
        }];
    }, maxBytes, png, length, width, height);
}

static BOOL rdx_still_outputs(uint8_t **png, size_t *length, uint32_t *width, uint32_t *height) {
    return png != NULL && length != NULL && width != NULL && height != NULL;
}

int32_t rdx_still_capture_display(const rdx_still_display *display, size_t max_bytes, uint8_t **png, size_t *length,
    uint32_t *width, uint32_t *height) {
    if (display == NULL || max_bytes == 0 || !rdx_still_outputs(png, length, width, height)) return RDX_STILL_FAILED;
    @autoreleasepool {
        if (@available(macOS 14.0, *)) {
            return rdx_still_display_capture(*display, max_bytes, png, length, width, height);
        }
        // SCScreenshotManager, the one-shot picture, came with macOS 14; a host below it does not offer stills.
        return RDX_STILL_UNAVAILABLE;
    }
}

int32_t rdx_still_capture_window(const rdx_still_window *window, size_t max_bytes, uint8_t **png, size_t *length,
    uint32_t *width, uint32_t *height) {
    if (window == NULL || max_bytes == 0 || !rdx_still_outputs(png, length, width, height)) return RDX_STILL_FAILED;
    @autoreleasepool {
        if (@available(macOS 14.0, *)) {
            return rdx_still_window_capture(*window, max_bytes, png, length, width, height);
        }
        return RDX_STILL_UNAVAILABLE;
    }
}
