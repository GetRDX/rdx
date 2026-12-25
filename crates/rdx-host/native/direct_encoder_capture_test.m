// The capture pixel callback (docs/direct.md §8.2, §13.3) without ScreenCaptureKit: samples go through the stream
// output handler by a hook that desktop_capture.m compiles only with RDX_DESKTOP_CAPTURE_TESTING. The Rust test
// capture_pixel_callback_native_tests builds and runs this file.
#import "desktop_capture.h"
#import <Foundation/Foundation.h>
#include <pthread.h>
#include <stdio.h>

uint32_t rdx_desktop_capture_test_deliver(rdx_desktop_capture *capture, CVPixelBufferRef pixels,
    int64_t presentation_us);
int32_t rdx_desktop_capture_test_queue_depth(rdx_desktop_capture *capture);

static int failures;
#define CHECK(condition) do { \
    if (!(condition)) { fprintf(stderr, "%s:%d: %s\n", __FILE__, __LINE__, #condition); failures++; } \
} while (0)

typedef struct {
    int frames, pixels;
    int32_t pixel_result;
    int64_t frame_timestamp_us, pixel_timestamp_us;
    CVPixelBufferRef last_pixels;
    size_t frame_width;
} probe;

static void on_frame(void *context, const uint8_t *bytes, size_t length, size_t width, size_t height, size_t stride,
    int64_t timestamp_us) {
    (void)bytes; (void)length; (void)height; (void)stride;
    probe *state = context;
    state->frames++;
    state->frame_width = width;
    state->frame_timestamp_us = timestamp_us;
}

static void on_state(void *context, rdx_desktop_capture_state state) { (void)context; (void)state; }

static int32_t on_pixels(void *context, CVPixelBufferRef pixels, int64_t timestamp_us) {
    probe *state = context;
    state->pixels++;
    state->last_pixels = pixels;
    state->pixel_timestamp_us = timestamp_us;
    return state->pixel_result;
}

static CVPixelBufferRef make_buffer(OSType format) {
    NSDictionary *attributes = @{(id)kCVPixelBufferIOSurfacePropertiesKey: @{}};
    CVPixelBufferRef pixels = NULL;
    CVPixelBufferCreate(kCFAllocatorDefault, 64, 48, format, (__bridge CFDictionaryRef)attributes, &pixels);
    return pixels;
}

static CVPixelBufferRef make_pixels(void) {
    return make_buffer(kCVPixelFormatType_32BGRA);
}

static BOOL tagged(CVPixelBufferRef pixels, CFStringRef key, CFStringRef value) {
    CFTypeRef attached = CVBufferCopyAttachment(pixels, key, NULL);
    BOOL same = attached && CFEqual(attached, value);
    if (attached) CFRelease(attached);
    return same;
}

static uint64_t delivery_count(rdx_desktop_capture *capture) {
    rdx_latency_summary summary = {0}, early = {0};
    CHECK(rdx_desktop_capture_delivery_latency(capture, &summary, &early) == RDX_DESKTOP_OK);
    return summary.count;
}

static rdx_latency_summary early_latency(rdx_desktop_capture *capture) {
    rdx_latency_summary summary = {0}, early = {0};
    CHECK(rdx_desktop_capture_delivery_latency(capture, &summary, &early) == RDX_DESKTOP_OK);
    return early;
}

static void *set_off_main(void *capture) {
    static uint32_t result;
    result = rdx_desktop_capture_set_pixel_callback(capture, on_pixels, NULL);
    return &result;
}

static void test_arguments(rdx_desktop_capture *capture) {
    CHECK(rdx_desktop_capture_set_pixel_callback(NULL, on_pixels, NULL) == RDX_DESKTOP_INVALID);
    pthread_t thread;
    void *result = NULL;
    pthread_create(&thread, NULL, set_off_main, capture);
    pthread_join(thread, &result);
    CHECK(*(uint32_t *)result == RDX_DESKTOP_WRONG_THREAD);
    CHECK(rdx_desktop_capture_test_queue_depth(capture) == 3);
    CHECK(rdx_desktop_capture_set_pixel_callback(capture, on_pixels, NULL) == RDX_DESKTOP_OK);
    CHECK(rdx_desktop_capture_test_queue_depth(capture) == 4);
    CHECK(rdx_desktop_capture_set_pixel_callback(capture, NULL, NULL) == RDX_DESKTOP_OK);
    CHECK(rdx_desktop_capture_test_queue_depth(capture) == 3);
}

static void test_samples(rdx_desktop_capture *capture, probe *state) {
    CVPixelBufferRef pixels = make_pixels();
    int64_t now = rdx_desktop_host_time_us();
    CHECK(rdx_desktop_capture_set_pixel_callback(capture, on_pixels, state) == RDX_DESKTOP_OK);

    state->pixel_result = 0;
    CHECK(rdx_desktop_capture_test_deliver(capture, pixels, now - 3000) == RDX_DESKTOP_OK);
    CHECK(state->pixels == 1 && state->frames == 0);
    CHECK(state->last_pixels == pixels);
    CHECK(state->pixel_timestamp_us == now - 3000);
    CHECK(delivery_count(capture) == 1);

    /* A sample the frame callback skipped still advances the stream's monotonic check. */
    state->pixel_result = 1;
    CHECK(rdx_desktop_capture_test_deliver(capture, pixels, now - 3000) == RDX_DESKTOP_OK);
    CHECK(state->pixels == 1 && state->frames == 0);

    CHECK(rdx_desktop_capture_test_deliver(capture, pixels, now - 2000) == RDX_DESKTOP_OK);
    CHECK(state->pixels == 2 && state->frames == 1);
    CHECK(state->frame_width == 64);
    CHECK(delivery_count(capture) == 2);

    CHECK(rdx_desktop_capture_set_pixel_callback(capture, NULL, NULL) == RDX_DESKTOP_OK);
    CHECK(rdx_desktop_capture_test_deliver(capture, pixels, now - 1000) == RDX_DESKTOP_OK);
    CHECK(state->pixels == 2 && state->frames == 2);
    CHECK(state->frame_timestamp_us == now - 1000);
    CHECK(delivery_count(capture) == 3);
    /* Every sample so far arrived after its presentation time. */
    CHECK(early_latency(capture).count == 0);

    /* ScreenCaptureKit can hand over a frame before the presentation time it stamps on it; how much earlier is
       measured beside the delivery age, which reads such a sample as 0. */
    /* The sample arrives between the two clock reads, so it is early by the stamp's lead over one of them. */
    int64_t before_us = rdx_desktop_host_time_us();
    int64_t presented_us = before_us + 5000;
    CHECK(rdx_desktop_capture_test_deliver(capture, pixels, presented_us) == RDX_DESKTOP_OK);
    int64_t after_us = rdx_desktop_host_time_us();
    CHECK(delivery_count(capture) == 4);
    rdx_latency_summary early = early_latency(capture);
    CHECK(early.count == 1);
    CHECK(early.max_us >= presented_us - after_us && early.max_us <= presented_us - before_us);
    CVPixelBufferRelease(pixels);
}

static void *set_format_off_main(void *capture) {
    static uint32_t result;
    result = rdx_desktop_capture_set_pixel_format(capture, RDX_DESKTOP_PIXELS_NV12);
    return &result;
}

/* docs/direct.md §8.2: a session without a WebRTC peer captures 420v. Its samples reach the pixel callback only,
   tagged with what capture asked ScreenCaptureKit for (BT.709 matrix and primaries, sRGB transfer function), since
   VideoToolbox colour-matches a 420v buffer whose tags differ from the encoder's; the frame callback, which copies
   BGRA for WebRTC, never runs for them. A sample of the other format reaches neither. */
static void test_nv12(probe *state) {
    rdx_desktop_capture_config config = {1920, 1200, 60};
    rdx_desktop_capture *capture = NULL;
    CHECK(rdx_desktop_capture_create(&config, on_frame, NULL, on_state, state, &capture) == RDX_DESKTOP_OK);
    CHECK(rdx_desktop_capture_set_pixel_format(NULL, RDX_DESKTOP_PIXELS_NV12) == RDX_DESKTOP_INVALID);
    CHECK(rdx_desktop_capture_set_pixel_format(capture, 7) == RDX_DESKTOP_INVALID);
    pthread_t thread;
    void *result = NULL;
    pthread_create(&thread, NULL, set_format_off_main, capture);
    pthread_join(thread, &result);
    CHECK(*(uint32_t *)result == RDX_DESKTOP_WRONG_THREAD);
    CHECK(rdx_desktop_capture_set_pixel_callback(capture, on_pixels, state) == RDX_DESKTOP_OK);
    CHECK(rdx_desktop_capture_set_pixel_format(capture, RDX_DESKTOP_PIXELS_NV12) == RDX_DESKTOP_OK);

    *state = (probe){.pixel_result = 1};
    CVPixelBufferRef nv12 = make_buffer(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
    CVBufferSetAttachment(nv12, kCVImageBufferYCbCrMatrixKey, kCVImageBufferYCbCrMatrix_ITU_R_601_4,
        kCVAttachmentMode_ShouldPropagate);
    CVBufferSetAttachment(nv12, kCVImageBufferTransferFunctionKey, kCVImageBufferTransferFunction_ITU_R_709_2,
        kCVAttachmentMode_ShouldPropagate);
    int64_t now = rdx_desktop_host_time_us();
    CHECK(rdx_desktop_capture_test_deliver(capture, nv12, now - 3000) == RDX_DESKTOP_OK);
    CHECK(state->pixels == 1 && state->frames == 0);
    CHECK(state->last_pixels == nv12);
    CHECK(tagged(nv12, kCVImageBufferYCbCrMatrixKey, kCVImageBufferYCbCrMatrix_ITU_R_709_2));
    CHECK(tagged(nv12, kCVImageBufferColorPrimariesKey, kCVImageBufferColorPrimaries_ITU_R_709_2));
    CHECK(tagged(nv12, kCVImageBufferTransferFunctionKey, kCVImageBufferTransferFunction_sRGB));
    CHECK(delivery_count(capture) == 1);

    CVPixelBufferRef bgra = make_pixels();
    CHECK(rdx_desktop_capture_test_deliver(capture, bgra, now - 2000) == RDX_DESKTOP_OK);
    CHECK(state->pixels == 1 && state->frames == 0);

    /* Without a pixel callback the stream stays BGRA: a 420v sample reaches nothing, a BGRA one the frame callback. */
    CHECK(rdx_desktop_capture_set_pixel_callback(capture, NULL, NULL) == RDX_DESKTOP_OK);
    CHECK(rdx_desktop_capture_test_deliver(capture, nv12, now - 1000) == RDX_DESKTOP_OK);
    CHECK(state->pixels == 1 && state->frames == 0);
    CHECK(rdx_desktop_capture_test_deliver(capture, bgra, now - 500) == RDX_DESKTOP_OK);
    CHECK(state->pixels == 1 && state->frames == 1);
    CVPixelBufferRelease(bgra);
    CVPixelBufferRelease(nv12);
    CHECK(rdx_desktop_capture_begin(capture) == RDX_DESKTOP_OK);
    CHECK(rdx_desktop_capture_set_pixel_format(capture, RDX_DESKTOP_PIXELS_BGRA) == RDX_DESKTOP_BUSY);
}

int main(void) {
    @autoreleasepool {
        probe state = {0};
        rdx_desktop_capture_config config = {1920, 1200, 60};
        rdx_desktop_capture *capture = NULL;
        CHECK(rdx_desktop_capture_create(&config, on_frame, NULL, on_state, &state, &capture) == RDX_DESKTOP_OK);
        test_arguments(capture);
        test_samples(capture, &state);
        /* Without Screen Recording (an SSH session) begin ends at once; either way it leaves IDLE. */
        CHECK(rdx_desktop_capture_begin(capture) == RDX_DESKTOP_OK);
        CHECK(rdx_desktop_capture_set_pixel_callback(capture, on_pixels, &state) == RDX_DESKTOP_BUSY);
        probe nv12 = {0};
        test_nv12(&nv12);
    }
    if (failures) fprintf(stderr, "%d capture pixel callback checks failed\n", failures);
    else printf("capture pixel callback checks passed\n");
    return failures ? 1 : 0;
}
