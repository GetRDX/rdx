#import "desktop_capture.m"
#include <assert.h>
#include <stdio.h>

/* A following capture whose stream stops by itself, and the first sample of a re-point, without
   Screen Recording permission: a stream stand-in at the SCStream boundary takes the stop, and
   the capture is put in RUNNING by hand. Nothing here asks ScreenCaptureKit for its displays. */

/* Stops like ScreenCaptureKit on its own queue, with success. */
@interface RDXFakeLostStream : NSObject
@property(atomic) NSUInteger stops;
@end

@implementation RDXFakeLostStream
- (void)stopCaptureWithCompletionHandler:(void (^)(NSError *))handler {
    self.stops += 1;
    dispatch_async(dispatch_get_global_queue(QOS_CLASS_DEFAULT, 0), ^{ handler(nil); });
}
@end

/* The gate as the updates of a re-point to `display` leave it: the next sample at or after
   armed_us is the display's first. */
@interface RDXDesktopCapture (LossTest)
- (void)armRepointTo:(uint32_t)display at:(int64_t)armed_us;
@end

@implementation RDXDesktopCapture (LossTest)
- (void)armRepointTo:(uint32_t)display at:(int64_t)armed_us {
    _repointDisplay = display;
    os_unfair_lock_lock(&_repointLock);
    uint32_t serial = 0;
    rdx_capture_repoint_requested(&_repoint, true, rdx_capture_now_ms(), &serial);
    rdx_capture_repoint_filter_done(&_repoint, serial, true, rdx_capture_now_ms());
    rdx_capture_repoint_configuration_done(&_repoint, serial, true, armed_us, rdx_capture_now_ms());
    os_unfair_lock_unlock(&_repointLock);
}
@end

typedef struct {
    rdx_desktop_capture *handle;
    RDXDesktopCapture *object;
    RDXFakeLostStream *stream;
    rdx_desktop_capture_state seen;
    /* What the re-point said while its first sample was being delivered. */
    uint32_t stateInDelivery;
} loss_case;

static void frame(void *context, const uint8_t *bytes, size_t length, size_t width,
    size_t height, size_t stride, int64_t timestamp_us) {
    (void)context; (void)bytes; (void)length; (void)width; (void)height; (void)stride;
    (void)timestamp_us;
}

static void state(void *context, rdx_desktop_capture_state value) {
    ((loss_case *)context)->seen = value;
}

/* A capture that follows displays, running on the main display through the stand-in. */
static void running(loss_case *test) {
    rdx_desktop_capture_config config = {3840, 3840, 60};
    assert(rdx_desktop_capture_create(&config, frame, NULL, state, test, &test->handle) == RDX_DESKTOP_OK);
    test->object = owner(test->handle);
    assert(rdx_desktop_capture_follow_displays(test->handle) == RDX_DESKTOP_OK);
    rdx_desktop_geometry geometry;
    assert(rdx_display_geometry_of(CGMainDisplayID(), &geometry));
    test->object.geometry = geometry;
    test->stream = [[RDXFakeLostStream alloc] init];
    test->object.stream = (SCStream *)(id)test->stream;
    [test->object setPhase:RDX_DESKTOP_RUNNING];
}

static void lose_stream(loss_case *test, long code) {
    NSError *error = [NSError errorWithDomain:SCStreamErrorDomain code:code userInfo:nil];
    [test->object stream:(SCStream *)(id)test->stream didStopWithError:error];
}

/* Runs the main run loop, which serves the capture's main-queue work and timers, until the
   capture finished or `limit` seconds passed. */
static void run_until_finished(loss_case *test, NSTimeInterval limit) {
    NSDate *end = [NSDate dateWithTimeIntervalSinceNow:limit];
    while (test->seen.phase != RDX_DESKTOP_FINISHED && end.timeIntervalSinceNow > 0)
        [NSRunLoop.mainRunLoop runMode:NSDefaultRunLoopMode
                            beforeDate:[NSDate dateWithTimeIntervalSinceNow:0.05]];
}

static void assert_failed(loss_case *test) {
    assert(test->seen.phase == RDX_DESKTOP_FINISHED);
    assert(test->seen.outcome == RDX_DESKTOP_FAILED);
    assert(rdx_desktop_capture_release(test->handle) == RDX_DESKTOP_OK);
}

/* The person stopping the sharing on the host, and the loss of a stream whose display is still
   there, end capture as a failure, so the session ends and the remote's input with it. */
static void a_stop_by_the_person_ends_capture(void) {
    const long codes[] = {RDX_SC_ERROR_USER_STOPPED, RDX_SC_ERROR_USER_DECLINED, -3805, -3821};
    for (size_t i = 0; i < sizeof codes / sizeof codes[0]; i++) {
        loss_case test = {0};
        running(&test);
        lose_stream(&test, codes[i]);
        run_until_finished(&test, 2);
        assert_failed(&test);
    }
}

/* A stream lost with "no capture source" waits for the re-point to another display, and ends
   capture when none is asked for within the bound. */
static double a_lost_display_waits_a_bounded_time(void) {
    loss_case test = {0};
    running(&test);
    NSDate *lost = NSDate.date;
    lose_stream(&test, RDX_SC_ERROR_NO_CAPTURE_SOURCE);
    run_until_finished(&test, 0.5);
    assert(test.object.state.phase == RDX_DESKTOP_RUNNING);
    assert(test.object.stream == nil);
    run_until_finished(&test, 5);
    double waited = -lost.timeIntervalSinceNow;
    assert_failed(&test);
    assert(waited >= RDX_REPOINT_LOST_WAIT_MS / 1000.0 - 0.05);
    return waited;
}

static int32_t pixels_seen(void *context, CVPixelBufferRef pixels, int64_t presented_us) {
    (void)pixels; (void)presented_us;
    loss_case *test = context;
    rdx_desktop_geometry geometry;
    test->stateInDelivery = [test->object repointState:&geometry];
    return 0;
}

/* The display-switch design, section 5, switch step 5: the re-point is shown only once its
   first sample has reached the encoder, so the feed never opens on the display left. */
static void a_repoint_is_shown_after_its_first_sample_was_delivered(void) {
    loss_case test = {0};
    rdx_desktop_capture_config config = {3840, 3840, 60};
    assert(rdx_desktop_capture_create(&config, frame, NULL, state, &test, &test.handle) == RDX_DESKTOP_OK);
    test.object = owner(test.handle);
    assert(rdx_desktop_capture_set_pixel_callback(test.handle, pixels_seen, &test) == RDX_DESKTOP_OK);
    CVPixelBufferRef pixels = NULL;
    NSDictionary *attributes = @{(id)kCVPixelBufferIOSurfacePropertiesKey: @{}};
    assert(CVPixelBufferCreate(kCFAllocatorDefault, 64, 48, kCVPixelFormatType_32BGRA,
        (__bridge CFDictionaryRef)attributes, &pixels) == kCVReturnSuccess);
    [test.object armRepointTo:CGMainDisplayID() at:1000];
    rdx_desktop_geometry geometry;
    assert([test.object repointState:&geometry] == RDX_DESKTOP_REPOINT_PENDING);
    assert(rdx_desktop_capture_test_deliver(test.handle, pixels, 2000) == RDX_DESKTOP_OK);
    assert(test.stateInDelivery == RDX_DESKTOP_REPOINT_PENDING);
    assert([test.object repointState:&geometry] == RDX_DESKTOP_REPOINT_SHOWN);
    assert(geometry.display_id == CGMainDisplayID());
    CVPixelBufferRelease(pixels);
    assert(rdx_desktop_capture_release(test.handle) == RDX_DESKTOP_OK);
}

int main(void) {
    @autoreleasepool {
        a_stop_by_the_person_ends_capture();
        double waited = a_lost_display_waits_a_bounded_time();
        a_repoint_is_shown_after_its_first_sample_was_delivered();
        printf("{\"capture_repoint_loss\":\"ok\",\"lost_wait_s\":%.1f}\n", waited);
    }
    return 0;
}
