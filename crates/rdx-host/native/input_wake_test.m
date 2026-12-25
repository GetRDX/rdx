#import "input_wake.h"
#include <assert.h>
#include <dispatch/dispatch.h>
#include <mach/mach_time.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>

/* Measures how long a signal from another thread takes to run the wake source's
   perform callback on the main run loop, in the default and modal-panel modes. */

enum { SIGNALS = 250 };

typedef struct {
    _Atomic uint64_t signalled_at;
    atomic_uint performed;
    uint64_t latencies[SIGNALS];
    unsigned recorded;
    dispatch_semaphore_t done;
} Probe;

static double nanoseconds(uint64_t ticks) {
    static mach_timebase_info_data_t timebase;
    if (!timebase.denom) mach_timebase_info(&timebase);
    return (double)ticks * timebase.numer / timebase.denom;
}

static void perform(void *info) {
    Probe *probe = info;
    uint64_t now = mach_absolute_time();
    uint64_t signalled = atomic_load(&probe->signalled_at);
    if (signalled && probe->recorded < SIGNALS)
        probe->latencies[probe->recorded++] = now - signalled;
    atomic_store(&probe->signalled_at, 0);
    atomic_fetch_add(&probe->performed, 1);
    dispatch_semaphore_signal(probe->done);
}

static int compare(const void *left, const void *right) {
    uint64_t a = *(const uint64_t *)left, b = *(const uint64_t *)right;
    return a < b ? -1 : a > b;
}

static void run_until(NSRunLoopMode mode, BOOL (^finished)(void), NSTimeInterval limit) {
    NSDate *deadline = [NSDate dateWithTimeIntervalSinceNow:limit];
    while (!finished() && deadline.timeIntervalSinceNow > 0)
        [NSRunLoop.mainRunLoop runMode:mode beforeDate:[NSDate dateWithTimeIntervalSinceNow:0.05]];
}

static void measure(NSRunLoopMode mode, const char *name) {
    Probe *probe = calloc(1, sizeof(Probe));
    probe->done = dispatch_semaphore_create(0);
    CFRunLoopSourceRef source = rdx_input_wake_create(probe, perform);
    assert(source);
    __block atomic_bool finished = false;
    dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INTERACTIVE, 0), ^{
        for (unsigned i = 0; i < SIGNALS; i++) {
            usleep(1000 + (i % 7) * 300);
            atomic_store(&probe->signalled_at, mach_absolute_time());
            rdx_input_wake_signal(source);
            long timeout = dispatch_semaphore_wait(probe->done,
                dispatch_time(DISPATCH_TIME_NOW, NSEC_PER_SEC));
            assert(timeout == 0);
        }
        atomic_store(&finished, true);
        CFRunLoopWakeUp(CFRunLoopGetMain());
    });
    run_until(mode, ^BOOL { return atomic_load(&finished); }, 30);
    assert(atomic_load(&finished));
    assert(probe->recorded == SIGNALS);
    qsort(probe->latencies, SIGNALS, sizeof(uint64_t), compare);
    double p50 = nanoseconds(probe->latencies[SIGNALS / 2]) / 1000.0;
    double p99 = nanoseconds(probe->latencies[SIGNALS * 99 / 100]) / 1000.0;
    double max = nanoseconds(probe->latencies[SIGNALS - 1]) / 1000.0;
    printf("{\"mode\":\"%s\",\"signals\":%d,\"p50_us\":%.1f,\"p99_us\":%.1f,\"max_us\":%.1f}\n",
        name, SIGNALS, p50, p99, max);
    assert(p50 < 1000.0);
    rdx_input_wake_invalidate(source);
    CFRelease(source);
    free(probe);
}

static void coalesces_and_stops_after_invalidation(void) {
    Probe *probe = calloc(1, sizeof(Probe));
    probe->done = dispatch_semaphore_create(0);
    CFRunLoopSourceRef source = rdx_input_wake_create(probe, perform);
    assert(source);
    for (int i = 0; i < 5; i++) rdx_input_wake_signal(source);
    run_until(NSDefaultRunLoopMode, ^BOOL { return atomic_load(&probe->performed) > 0; }, 1);
    [NSRunLoop.mainRunLoop runMode:NSDefaultRunLoopMode beforeDate:[NSDate dateWithTimeIntervalSinceNow:0.05]];
    assert(atomic_load(&probe->performed) == 1);

    /* A retained handle outlives invalidation, and signalling it is then a no-op. */
    CFRetain(source);
    rdx_input_wake_invalidate(source);
    dispatch_semaphore_t signalled = dispatch_semaphore_create(0);
    dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INTERACTIVE, 0), ^{
        rdx_input_wake_signal(source);
        dispatch_semaphore_signal(signalled);
    });
    dispatch_semaphore_wait(signalled, DISPATCH_TIME_FOREVER);
    rdx_input_wake_signal(source);
    for (NSRunLoopMode mode in @[NSDefaultRunLoopMode, NSModalPanelRunLoopMode])
        [NSRunLoop.mainRunLoop runMode:mode beforeDate:[NSDate dateWithTimeIntervalSinceNow:0.1]];
    assert(atomic_load(&probe->performed) == 1);
    CFRelease(source);
    CFRelease(source);
    free(probe);
    puts("{\"invalidated_source_fired\":false,\"coalesced_signals\":5,\"performs\":1}");
}

int main(void) {
    @autoreleasepool {
        coalesces_and_stops_after_invalidation();
        measure(NSDefaultRunLoopMode, "default");
        measure(NSModalPanelRunLoopMode, "modal_panel");
    }
    return 0;
}
