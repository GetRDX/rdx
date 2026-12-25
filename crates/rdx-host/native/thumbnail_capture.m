#import "thumbnail_capture.h"
#import "viewing_notice.h"
#import <CoreGraphics/CoreGraphics.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#include <math.h>
#include <string.h>

/* How long the calling thread waits for ScreenCaptureKit's picture. */
static const int64_t kThumbnailWait = 3 * NSEC_PER_SEC;

/* What the completion handlers found, read by the waiting thread only after they signalled. */
@interface RDXThumbnailShot : NSObject
@property(nonatomic) int32_t outcome;
@property(nonatomic) size_t width;
@property(nonatomic) size_t height;
@property(nonatomic, strong) NSData *pixels;
@end

@implementation RDXThumbnailShot
@end

/* The BGRA rows of `sample`, without their padding, into `shot`. A picture larger than `maxEdge` on either side is
   refused: the caller's buffer is sized for that. */
static void takePixels(CMSampleBufferRef sample, uint32_t maxEdge, RDXThumbnailShot *shot) {
    CVPixelBufferRef image = CMSampleBufferGetImageBuffer(sample);
    if (image == NULL || CVPixelBufferGetPixelFormatType(image) != kCVPixelFormatType_32BGRA) return;
    size_t width = CVPixelBufferGetWidth(image);
    size_t height = CVPixelBufferGetHeight(image);
    if (width == 0 || height == 0 || width > maxEdge || height > maxEdge) return;
    if (CVPixelBufferLockBaseAddress(image, kCVPixelBufferLock_ReadOnly) != kCVReturnSuccess) return;
    const uint8_t *base = CVPixelBufferGetBaseAddress(image);
    size_t stride = CVPixelBufferGetBytesPerRow(image);
    size_t row = width * 4;
    NSMutableData *pixels = base != NULL && stride >= row ? [NSMutableData dataWithLength:row * height] : nil;
    if (pixels != nil) {
        uint8_t *out = pixels.mutableBytes;
        for (size_t y = 0; y < height; y++) memcpy(out + y * row, base + y * stride, row);
        shot.width = width;
        shot.height = height;
        shot.pixels = pixels;
        shot.outcome = RDX_THUMBNAIL_CAPTURED;
    }
    CVPixelBufferUnlockBaseAddress(image, kCVPixelBufferLock_ReadOnly);
}

/* The size that fits `width` by `height` inside `maxEdge`, never larger than it was. */
static size_t fitted(size_t side, size_t longest, uint32_t maxEdge) {
    if (longest <= maxEdge) return side;
    return MAX((size_t)1, (size_t)lround((double)side * maxEdge / longest));
}

API_AVAILABLE(macos(14.0))
static void shoot(SCDisplay *display, NSArray<SCWindow *> *windows, uint32_t maxEdge, RDXThumbnailShot *shot,
    dispatch_semaphore_t done) {
    /* RDX Host's notice that the screen is viewed is the person's here, never in a picture. */
    uint32_t notice = rdx_viewing_notice_window_id();
    NSMutableArray<SCWindow *> *hidden = [NSMutableArray array];
    for (SCWindow *window in windows) {
        if (notice != 0 && window.windowID == notice) [hidden addObject:window];
    }
    SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:display excludingWindows:hidden];
    SCStreamConfiguration *configuration = [[SCStreamConfiguration alloc] init];
    size_t longest = (size_t)MAX(display.width, display.height);
    configuration.width = fitted((size_t)display.width, longest, maxEdge);
    configuration.height = fitted((size_t)display.height, longest, maxEdge);
    configuration.pixelFormat = kCVPixelFormatType_32BGRA;
    configuration.showsCursor = NO;
    configuration.capturesAudio = NO;
    [SCScreenshotManager captureSampleBufferWithFilter:filter configuration:configuration
        completionHandler:^(CMSampleBufferRef sample, NSError *error) {
        @autoreleasepool {
            if (error == nil && sample != NULL && CMSampleBufferIsValid(sample)) takePixels(sample, maxEdge, shot);
        }
        dispatch_semaphore_signal(done);
    }];
}

API_AVAILABLE(macos(14.0))
static int32_t capture(uint32_t maxEdge, uint8_t *pixels, size_t capacity, uint32_t *width, uint32_t *height) {
    // Asking for the grant would put a prompt in front of the person at a phone's request: a host without it says
    // it has no picture, and the permission guide stays the one place that asks.
    if (!CGPreflightScreenCaptureAccess()) return RDX_THUMBNAIL_UNAVAILABLE;
    RDXThumbnailShot *shot = [[RDXThumbnailShot alloc] init];
    shot.outcome = RDX_THUMBNAIL_FAILED;
    dispatch_semaphore_t done = dispatch_semaphore_create(0);
    // The main display is chosen as the capture probe and the session's capture choose it.
    [SCShareableContent getShareableContentExcludingDesktopWindows:NO onScreenWindowsOnly:YES
        completionHandler:^(SCShareableContent *content, NSError *error) {
        SCDisplay *selected = nil;
        for (SCDisplay *display in error == nil ? content.displays : @[]) {
            if (display.displayID == CGMainDisplayID()) {
                selected = display;
                break;
            }
        }
        if (selected == nil || selected.width <= 0 || selected.height <= 0) {
            shot.outcome = RDX_THUMBNAIL_UNAVAILABLE;
            dispatch_semaphore_signal(done);
            return;
        }
        shoot(selected, content.windows, maxEdge, shot, done);
    }];
    if (dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, kThumbnailWait)) != 0) {
        return RDX_THUMBNAIL_TIMED_OUT;
    }
    if (shot.outcome != RDX_THUMBNAIL_CAPTURED) return shot.outcome;
    if (shot.pixels.length > capacity) return RDX_THUMBNAIL_FAILED;
    memcpy(pixels, shot.pixels.bytes, shot.pixels.length);
    *width = (uint32_t)shot.width;
    *height = (uint32_t)shot.height;
    return RDX_THUMBNAIL_CAPTURED;
}

int32_t rdx_thumbnail_capture(uint32_t max_edge, uint8_t *pixels, size_t capacity, uint32_t *width,
    uint32_t *height) {
    if (pixels == NULL || width == NULL || height == NULL || max_edge == 0) return RDX_THUMBNAIL_FAILED;
    @autoreleasepool {
        if (@available(macOS 14.0, *)) {
            return capture(max_edge, pixels, capacity, width, height);
        }
        // SCScreenshotManager, the one-shot picture, came with macOS 14. On 13 the only way is to start a whole
        // stream, which is the session's capture and not worth a thumbnail; the viewer is told there is none.
        return RDX_THUMBNAIL_UNAVAILABLE;
    }
}
