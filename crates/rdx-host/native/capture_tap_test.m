#import "desktop_capture.m"
#import <objc/runtime.h>
#include <assert.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>

/* Capture's side of the Core Audio tap (issue 171) without Core Audio, ScreenCaptureKit or a
   permission. This file is linked in place of audio_tap.m and stands in for the tap through
   audio_tap.h; ScreenCaptureKit's stream and content filter are stood in for where capture
   allocates them; and the capture is put where begin leaves it once it found its display
   (ENUMERATING, with a configuration). Nothing here asks macOS for displays, sound or a
   permission: main() checks the stand-ins took before any case runs. */

/* The tap as capture sees it. */
struct rdx_audio_tap {
    int unused;
};

static struct {
    uint32_t result;
    /* When set, a start waits for it before it answers. */
    dispatch_semaphore_t startGate;
    /* When set, a close waits for it before its done runs. */
    dispatch_semaphore_t closeGate;
    atomic_bool interrupted;
    atomic_int starts;
    atomic_int handOns;
    /* Closes asked for, and those whose done ran. */
    atomic_int closes;
    atomic_int closed;
    rdx_tap_block_sink sink;
    void *context;
} tap;

uint32_t rdx_audio_tap_start(rdx_tap_block_sink sink, void *context, rdx_audio_tap **handle, int32_t *status) {
    atomic_fetch_add(&tap.starts, 1);
    if (tap.startGate) dispatch_semaphore_wait(tap.startGate, DISPATCH_TIME_FOREVER);
    *status = 0;
    *handle = NULL;
    if (tap.result != RDX_AUDIO_TAP_STARTED) return tap.result;
    tap.sink = sink;
    tap.context = context;
    *handle = calloc(1, sizeof(**handle));
    return RDX_AUDIO_TAP_STARTED;
}

void rdx_audio_tap_hand_on(rdx_audio_tap *handle) {
    if (handle) atomic_fetch_add(&tap.handOns, 1);
}

/* The close says whether the sound stopped as the case left it when the close is done. */
void rdx_audio_tap_close(rdx_audio_tap *handle, rdx_audio_tap_closed done) {
    if (!handle) {
        if (done) done(0);
        return;
    }
    atomic_fetch_add(&tap.closes, 1);
    free(handle);
    dispatch_semaphore_t gate = tap.closeGate;
    dispatch_async(dispatch_get_global_queue(QOS_CLASS_DEFAULT, 0), ^{
        if (gate) dispatch_semaphore_wait(gate, DISPATCH_TIME_FOREVER);
        atomic_fetch_add(&tap.closed, 1);
        if (done) done(atomic_load(&tap.interrupted) ? 1 : 0);
    });
}

const char *rdx_audio_tap_reason(uint32_t result) {
    return result == RDX_AUDIO_TAP_TIMEOUT ? "tap_timeout" : "stand_in";
}

/* ScreenCaptureKit's stream: it records what capture asked of it, starts at once, and stops
   only when the case answers its stop (answerStop). */
@interface RDXTapTestStream : NSObject
@property(nonatomic) BOOL capturesAudio;
@property(nonatomic) NSUInteger screenOutputs;
@property(nonatomic) NSUInteger audioOutputs;
@property(nonatomic, copy) void (^pendingStop)(NSError *);
@end

static RDXTapTestStream *latestStream;

@implementation RDXTapTestStream
- (instancetype)initWithFilter:(SCContentFilter *)filter configuration:(SCStreamConfiguration *)configuration
                      delegate:(id<SCStreamDelegate>)delegate {
    (void)filter;
    (void)delegate;
    self = [super init];
    if (self) {
        _capturesAudio = configuration.capturesAudio;
        latestStream = self;
    }
    return self;
}
- (BOOL)addStreamOutput:(id<SCStreamOutput>)output type:(SCStreamOutputType)type
     sampleHandlerQueue:(dispatch_queue_t)queue error:(NSError **)error {
    (void)output;
    (void)queue;
    (void)error;
    if (type == SCStreamOutputTypeAudio) self.audioOutputs += 1;
    else self.screenOutputs += 1;
    return YES;
}
- (BOOL)removeStreamOutput:(id<SCStreamOutput>)output type:(SCStreamOutputType)type error:(NSError **)error {
    (void)output;
    (void)type;
    (void)error;
    return YES;
}
- (void)startCaptureWithCompletionHandler:(void (^)(NSError *))handler {
    dispatch_async(dispatch_get_global_queue(QOS_CLASS_DEFAULT, 0), ^{ handler(nil); });
}
- (void)stopCaptureWithCompletionHandler:(void (^)(NSError *))handler {
    self.pendingStop = handler;
}
- (void)answerStop {
    void (^handler)(NSError *) = self.pendingStop;
    self.pendingStop = nil;
    if (handler) handler(nil);
}
@end

@interface RDXTapTestFilter : NSObject
@end

@implementation RDXTapTestFilter
- (instancetype)initWithDisplay:(SCDisplay *)display excludingWindows:(NSArray<SCWindow *> *)windows {
    (void)display;
    (void)windows;
    return [super init];
}
@end

static id stream_alloc(id cls, SEL selector) NS_RETURNS_RETAINED;
static id stream_alloc(id cls, SEL selector) {
    (void)cls;
    (void)selector;
    return [RDXTapTestStream alloc];
}

static id filter_alloc(id cls, SEL selector) NS_RETURNS_RETAINED;
static id filter_alloc(id cls, SEL selector) {
    (void)cls;
    (void)selector;
    return [RDXTapTestFilter alloc];
}

/* Capture's [SCStream alloc] and [SCContentFilter alloc] give the stand-ins; anything else
   stops the test before a real stream could be made. */
static void stand_in_for_screen_capture_kit(void) {
    class_replaceMethod(object_getClass(SCStream.class), @selector(alloc), (IMP)stream_alloc, "@@:");
    class_replaceMethod(object_getClass(SCContentFilter.class), @selector(alloc), (IMP)filter_alloc, "@@:");
    id stream = [SCStream alloc];
    id filter = [SCContentFilter alloc];
    if (![stream isKindOfClass:RDXTapTestStream.class] || ![filter isKindOfClass:RDXTapTestFilter.class]) {
        fprintf(stderr, "the ScreenCaptureKit stand-ins did not take\n");
        abort();
    }
    (void)[stream init];
    (void)[filter init];
    latestStream = nil;
}

typedef struct {
    rdx_desktop_capture *handle;
    RDXDesktopCapture *object;
    int blocks;
    /* The tap's closes that had finished when capture said FINISHED. */
    int closedAtFinish;
} tap_case;

static void frame(void *context, const uint8_t *bytes, size_t length, size_t width,
    size_t height, size_t stride, int64_t timestamp_us) {
    (void)context; (void)bytes; (void)length; (void)width; (void)height; (void)stride;
    (void)timestamp_us;
}

static void sound(void *context, const int16_t *samples, size_t sample_count, int64_t timestamp_us) {
    (void)samples; (void)sample_count; (void)timestamp_us;
    ((tap_case *)context)->blocks += 1;
}

static void state(void *context, rdx_desktop_capture_state value) {
    if (value.phase == RDX_DESKTOP_FINISHED) ((tap_case *)context)->closedAtFinish = atomic_load(&tap.closed);
}

static void reset_tap(uint32_t result) {
    tap.result = result;
    tap.startGate = nil;
    tap.closeGate = nil;
    atomic_store(&tap.interrupted, false);
    atomic_store(&tap.starts, 0);
    atomic_store(&tap.handOns, 0);
    atomic_store(&tap.closes, 0);
    atomic_store(&tap.closed, 0);
    tap.sink = NULL;
    tap.context = NULL;
    latestStream = nil;
}

/* A capture with sound that found its display, as begin leaves it, asking for `request`. */
static void found_display(tap_case *test, uint32_t request) {
    rdx_desktop_capture_config config = {3840, 3840, 60};
    assert(rdx_desktop_capture_create(&config, frame, sound, state, test, &test->handle) == RDX_DESKTOP_OK);
    test->object = owner(test->handle);
    if (request) assert(rdx_desktop_capture_set_audio_source(test->handle, request) == RDX_DESKTOP_OK);
    test->object.lifetime = test->object;
    [test->object setPhase:RDX_DESKTOP_ENUMERATING];
    test->object.configuration = [[SCStreamConfiguration alloc] init];
    [test->object chooseSoundFor:nil];
}

/* Runs the main run loop, which serves capture's main-queue work and timers, until `done`
   holds or `limit` seconds passed. */
static BOOL run_until(BOOL (^done)(void), NSTimeInterval limit) {
    NSDate *end = [NSDate dateWithTimeIntervalSinceNow:limit];
    while (!done() && end.timeIntervalSinceNow > 0)
        [NSRunLoop.mainRunLoop runMode:NSDefaultRunLoopMode
                            beforeDate:[NSDate dateWithTimeIntervalSinceNow:0.02]];
    return done();
}

static BOOL in_phase(tap_case *test, uint32_t phase) {
    return run_until(^{ return (BOOL)(test->object.state.phase == phase); }, 5);
}

/* Stops capture, lets the stream stop once capture stops it (a stream still starting is stopped
   when its start completes), and gives the source capture reported at FINISHED. */
static uint32_t stop_and_release(tap_case *test) {
    assert(rdx_desktop_capture_stop(test->handle) == RDX_DESKTOP_OK);
    RDXTapTestStream *stream = latestStream;
    if (stream) assert(run_until(^{ return (BOOL)(stream.pendingStop != nil); }, 5));
    [stream answerStop];
    assert(in_phase(test, RDX_DESKTOP_FINISHED));
    uint32_t source = rdx_desktop_capture_audio_source(test->handle);
    assert(rdx_desktop_capture_release(test->handle) == RDX_DESKTOP_OK);
    return source;
}

static void hand_a_block(void) {
    static const int16_t samples[960];
    tap.sink(tap.context, samples, 960, rdx_desktop_host_time_us());
}

/* A tap that starts takes the sound: the stream is asked for no sound and gets no sound output,
   the tap's blocks reach the audio callback, and capture says FINISHED only after the tap's
   close was done. */
static void a_tap_that_starts_takes_the_sound_from_screen_capture_kit(void) {
    static tap_case test;
    reset_tap(RDX_AUDIO_TAP_STARTED);
    found_display(&test, RDX_DESKTOP_AUDIO_TAP);
    assert(in_phase(&test, RDX_DESKTOP_RUNNING));
    assert(!latestStream.capturesAudio && latestStream.audioOutputs == 0 && latestStream.screenOutputs == 1);
    assert(atomic_load(&tap.handOns) == 1);
    assert(rdx_desktop_capture_audio_source(test.handle) == RDX_DESKTOP_AUDIO_TAP);
    hand_a_block();
    assert(test.blocks == 1);
    assert(stop_and_release(&test) == RDX_DESKTOP_AUDIO_TAP);
    assert(atomic_load(&tap.closes) == 1 && test.closedAtFinish == 1);
}

/* The tap stops recording as soon as capture is asked to stop, whatever becomes of the
   stream's stop, and capture finishes only once the tap's close was done. */
static void the_tap_closes_when_capture_stops_and_finishing_waits_for_it(void) {
    static tap_case test;
    reset_tap(RDX_AUDIO_TAP_STARTED);
    dispatch_semaphore_t closeGate = dispatch_semaphore_create(0);
    tap.closeGate = closeGate;
    found_display(&test, RDX_DESKTOP_AUDIO_TAP);
    assert(in_phase(&test, RDX_DESKTOP_RUNNING));
    assert(rdx_desktop_capture_stop(test.handle) == RDX_DESKTOP_OK);
    assert(latestStream.pendingStop);
    assert(atomic_load(&tap.closes) == 1);
    hand_a_block();
    assert(test.blocks == 0);
    /* The stream stopped, but the tap's close is not done: capture does not finish. */
    [latestStream answerStop];
    run_until(^{ return NO; }, 0.3);
    assert(test.object.state.phase == RDX_DESKTOP_STOPPING);
    dispatch_semaphore_signal(closeGate);
    assert(in_phase(&test, RDX_DESKTOP_FINISHED));
    assert(test.closedAtFinish == 1);
    assert(rdx_desktop_capture_release(test.handle) == RDX_DESKTOP_OK);
}

/* A tap whose sound stopped during the session is reported as such, not as the tap, also when
   the sound stopped only after capture asked the tap to close: a rebuild still running on the
   tap's queue ends paused or failed before the close is done. */
static void a_tap_whose_sound_stopped_is_reported_as_interrupted(void) {
    static tap_case test;
    reset_tap(RDX_AUDIO_TAP_STARTED);
    dispatch_semaphore_t closeGate = dispatch_semaphore_create(0);
    tap.closeGate = closeGate;
    found_display(&test, RDX_DESKTOP_AUDIO_TAP);
    assert(in_phase(&test, RDX_DESKTOP_RUNNING));
    assert(rdx_desktop_capture_stop(test.handle) == RDX_DESKTOP_OK);
    assert(atomic_load(&tap.closes) == 1);
    atomic_store(&tap.interrupted, true);
    dispatch_semaphore_signal(closeGate);
    [latestStream answerStop];
    assert(in_phase(&test, RDX_DESKTOP_FINISHED));
    assert(rdx_desktop_capture_audio_source(test.handle) == RDX_DESKTOP_AUDIO_TAP_INTERRUPTED);
    assert(rdx_desktop_capture_release(test.handle) == RDX_DESKTOP_OK);
}

/* A tap that does not answer within RDX_TAP_START_WAIT_MS leaves the sound to ScreenCaptureKit,
   and when it starts after all it is closed and never handed on. */
static void a_tap_that_starts_too_late_is_closed_and_screen_capture_kit_gives_the_sound(void) {
    static tap_case test;
    reset_tap(RDX_AUDIO_TAP_STARTED);
    dispatch_semaphore_t startGate = dispatch_semaphore_create(0);
    tap.startGate = startGate;
    found_display(&test, RDX_DESKTOP_AUDIO_TAP);
    assert(run_until(^{ return (BOOL)(latestStream != nil); }, RDX_TAP_START_WAIT_MS / 1000.0 + 3));
    assert(latestStream.capturesAudio && latestStream.audioOutputs == 1);
    assert(rdx_desktop_capture_audio_source(test.handle) == RDX_DESKTOP_AUDIO_SCREEN_CAPTURE);
    assert(atomic_load(&tap.closes) == 0);
    dispatch_semaphore_signal(startGate);
    assert(run_until(^{ return (BOOL)(atomic_load(&tap.closed) == 1); }, 5));
    assert(atomic_load(&tap.handOns) == 0);
    assert(stop_and_release(&test) == RDX_DESKTOP_AUDIO_SCREEN_CAPTURE);
    assert(atomic_load(&tap.closes) == 1);
}

/* A tap that fails, and a capture that did not ask for one, take ScreenCaptureKit's sound. */
static void without_a_tap_screen_capture_kit_gives_the_sound(void) {
    const uint32_t requests[] = {RDX_DESKTOP_AUDIO_TAP, 0};
    for (size_t index = 0; index < 2; index++) {
        static tap_case test;
        test = (tap_case){0};
        reset_tap(RDX_AUDIO_TAP_CREATE);
        found_display(&test, requests[index]);
        assert(run_until(^{ return (BOOL)(latestStream != nil); }, 5));
        assert(latestStream.capturesAudio && latestStream.audioOutputs == 1);
        assert(rdx_desktop_capture_audio_source(test.handle) == RDX_DESKTOP_AUDIO_SCREEN_CAPTURE);
        assert(atomic_load(&tap.starts) == (requests[index] ? 1 : 0));
        assert(stop_and_release(&test) == RDX_DESKTOP_AUDIO_SCREEN_CAPTURE);
        assert(atomic_load(&tap.closes) == 0);
    }
}

int main(void) {
    @autoreleasepool {
        stand_in_for_screen_capture_kit();
        the_tap_closes_when_capture_stops_and_finishing_waits_for_it();
        a_tap_whose_sound_stopped_is_reported_as_interrupted();
        a_tap_that_starts_takes_the_sound_from_screen_capture_kit();
        a_tap_that_starts_too_late_is_closed_and_screen_capture_kit_gives_the_sound();
        without_a_tap_screen_capture_kit_gives_the_sound();
        printf("{\"capture_tap\":\"ok\"}\n");
    }
    return 0;
}
