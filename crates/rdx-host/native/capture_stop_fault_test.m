#import "desktop_capture.m"
#include <assert.h>
#include <stdio.h>

/* Proves the development fault RDXDevelopmentCaptureStopFault=wedge without Screen Recording
   permission: a stream stand-in at the SCStream boundary takes the stops, and the capture is
   put in RUNNING by hand. The fault is set only in the volatile registration domain, so no
   preference is ever written. */

static NSString *const kFault = @"RDXDevelopmentCaptureStopFault";

/* Stops like ScreenCaptureKit on its own queue: the first succeeds and a reissued stop of the
   stopped stream fails with -3808, which counts as ended. A silent stream never completes, so
   only its delegate can end the stop. */
@interface RDXFakeStopStream : NSObject
@property(nonatomic) BOOL completes;
@property(atomic) NSUInteger stops;
@end

@implementation RDXFakeStopStream
- (void)stopCaptureWithCompletionHandler:(void (^)(NSError *))handler {
    self.stops += 1;
    if (!self.completes) return;
    NSError *error = self.stops == 1 ? nil
        : [NSError errorWithDomain:SCStreamErrorDomain code:-3808 userInfo:nil];
    dispatch_async(dispatch_get_global_queue(QOS_CLASS_DEFAULT, 0), ^{ handler(error); });
}
@end

typedef struct {
    rdx_desktop_capture *handle;
    RDXDesktopCapture *object;
    RDXFakeStopStream *stream;
    rdx_desktop_capture_state seen;
} stop_case;

static void frame(void *context, const uint8_t *bytes, size_t length, size_t width,
    size_t height, size_t stride, int64_t timestamp_us) {
    (void)context; (void)bytes; (void)length; (void)width; (void)height; (void)stride;
    (void)timestamp_us;
}

static void state(void *context, rdx_desktop_capture_state value) {
    ((stop_case *)context)->seen = value;
}

/* A running capture whose stream is the stand-in; the stop is requested at once. */
static void stop_running(stop_case *test, BOOL completes) {
    rdx_desktop_capture_config config = {3840, 3840, 60};
    assert(rdx_desktop_capture_create(&config, frame, NULL, state, test, &test->handle) == RDX_DESKTOP_OK);
    test->object = owner(test->handle);
    test->stream = [[RDXFakeStopStream alloc] init];
    test->stream.completes = completes;
    test->object.stream = (SCStream *)(id)test->stream;
    [test->object setPhase:RDX_DESKTOP_RUNNING];
    assert(rdx_desktop_capture_stop(test->handle) == RDX_DESKTOP_OK);
    assert(test->object.state.phase == RDX_DESKTOP_STOPPING);
}

/* The stream reports that it stopped, as ScreenCaptureKit's delegate does while stopping. */
static void delegate_stopped(stop_case *test) {
    NSError *error = [NSError errorWithDomain:SCStreamErrorDomain code:-3821 userInfo:nil];
    [test->object stream:(SCStream *)(id)test->stream didStopWithError:error];
}

static BOOL settled(const stop_case *test) {
    return test->seen.phase == RDX_DESKTOP_FINISHED || test->seen.cleanup == RDX_DESKTOP_CLEANUP_UNCERTAIN;
}

/* Runs the main run loop, which serves the capture's main-queue work and stop timers. */
static void run_until_settled(stop_case *cases[], size_t count, NSTimeInterval limit) {
    NSDate *end = [NSDate dateWithTimeIntervalSinceNow:limit];
    for (;;) {
        BOOL all = YES;
        for (size_t i = 0; i < count; i++) all = all && settled(cases[i]);
        if (all || end.timeIntervalSinceNow <= 0) return;
        [NSRunLoop.mainRunLoop runMode:NSDefaultRunLoopMode
                            beforeDate:[NSDate dateWithTimeIntervalSinceNow:0.05]];
    }
}

static void assert_confirmed(stop_case *test, NSUInteger stops) {
    assert(test->seen.phase == RDX_DESKTOP_FINISHED);
    assert(test->seen.cleanup == RDX_DESKTOP_CLEANUP_CONFIRMED);
    assert(test->stream.stops == stops);
    assert(rdx_desktop_capture_release(test->handle) == RDX_DESKTOP_OK);
}

static void assert_uncertain(stop_case *test) {
    assert(test->seen.cleanup == RDX_DESKTOP_CLEANUP_UNCERTAIN);
    assert(test->object.state.phase == RDX_DESKTOP_STOPPING);
    /* Both stop attempts reached the stream. */
    assert(test->stream.stops == 2);
}

int main(void) {
    @autoreleasepool {
        NSUserDefaults *defaults = NSUserDefaults.standardUserDefaults;
        assert([defaults objectForKey:kFault] == nil);

        /* Without the fault a stop's success, or the delegate's stop, confirms cleanup. */
        stop_case completed = {0}, delegated = {0};
        stop_running(&completed, YES);
        stop_running(&delegated, NO);
        delegate_stopped(&delegated);
        run_until_settled((stop_case *[]){&completed, &delegated}, 2, 2);
        assert_confirmed(&completed, 1);
        assert_confirmed(&delegated, 1);

        /* A value other than wedge changes nothing. */
        [defaults registerDefaults:@{kFault: @"stall"}];
        stop_case ignored = {0};
        stop_running(&ignored, YES);
        run_until_settled((stop_case *[]){&ignored}, 1, 2);
        assert_confirmed(&ignored, 1);

        /* Wedged: both completions and the delegate's stop are discarded, the stop is reissued
           after 3 s, and cleanup is uncertain 2 s later, as when replayd crashes mid-stop. */
        [defaults registerDefaults:@{kFault: @"wedge"}];
        stop_case wedged = {0}, wedged_delegate = {0};
        stop_running(&wedged, YES);
        stop_running(&wedged_delegate, NO);
        delegate_stopped(&wedged_delegate);
        NSDate *started = NSDate.date;
        run_until_settled((stop_case *[]){&wedged, &wedged_delegate}, 2, 10);
        NSTimeInterval elapsed = -started.timeIntervalSinceNow;
        assert_uncertain(&wedged);
        assert_uncertain(&wedged_delegate);
        assert(elapsed >= 4.5);
        printf("{\"capture_stop_fault\":\"wedge\",\"uncertain_after_s\":%.1f}\n", elapsed);
    }
    return 0;
}
