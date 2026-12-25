/* Standalone unit & in-process AudioServerPlugIn contract test suite for
 * native/macos/virtmic/.
 *
 * Exercises the real production entry points (RDXMicrophonePlugInFactory,
 * AudioServerPlugInDriverInterface, rdx_ringbuf, rdx_clock, and optional
 * CFPlugIn bundle loading via --bundle <path>) with zero test-only seams in
 * production code.
 */

#include "../clock.h"
#include "../rdx_virtmic_abi.h"
#include "../ringbuf.h"

#include <CoreAudio/AudioHardware.h>
#include <CoreAudio/AudioServerPlugIn.h>
#include <CoreFoundation/CoreFoundation.h>
#include <dispatch/dispatch.h>
#include <errno.h>
#include <math.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

/* Verify driver.c's AudioHardware-free FourCC buffer selectors match the SDK. */
_Static_assert(kAudioDevicePropertyBufferFrameSize == 0x6673697Au, "fsiz FourCC mismatch");
_Static_assert(kAudioDevicePropertyBufferFrameSizeRange == 0x66737A23u, "fsz# FourCC mismatch");

extern void *RDXMicrophonePlugInFactory(CFAllocatorRef inAllocator, CFUUIDRef inRequestedTypeUUID);

#define ASSERT_TRUE(cond)                                                                         \
    do {                                                                                          \
        if (!(cond)) {                                                                            \
            fprintf(stderr, "FAIL %s:%d: %s\n", __FILE__, __LINE__, #cond);                       \
            exit(1);                                                                              \
        }                                                                                         \
    } while (0)

#define ASSERT_EQ_U64(a, b)                                                                       \
    do {                                                                                          \
        uint64_t _a = (uint64_t)(a);                                                              \
        uint64_t _b = (uint64_t)(b);                                                              \
        if (_a != _b) {                                                                           \
            fprintf(stderr, "FAIL %s:%d: %s (%llu) != %s (%llu)\n", __FILE__, __LINE__, #a,       \
                    (unsigned long long)_a, #b, (unsigned long long)_b);                          \
            exit(1);                                                                              \
        }                                                                                         \
    } while (0)

#define ASSERT_EQ_I32(a, b)                                                                       \
    do {                                                                                          \
        int32_t _a = (int32_t)(a);                                                                \
        int32_t _b = (int32_t)(b);                                                                \
        if (_a != _b) {                                                                           \
            fprintf(stderr, "FAIL %s:%d: %s (%d) != %s (%d)\n", __FILE__, __LINE__, #a, (int)_a,  \
                    #b, (int)_b);                                                                 \
            exit(1);                                                                              \
        }                                                                                         \
    } while (0)

/* ============================================================================
 * Mock AudioServerPlugInHostInterface (real external coreaudiod boundary)
 * ============================================================================ */

typedef struct mock_host_state {
    _Atomic uint32_t plugin_devlist_notifies;
    _Atomic uint32_t box_devlist_notifies;
    _Atomic uint32_t total_notifies;
    _Atomic uint32_t reentrant_get_ok;
    _Atomic(AudioServerPlugInDriverRef) reentrant_drv;
    dispatch_once_t sem_once;
    dispatch_semaphore_t devlist_sem;
} mock_host_state_t;

static mock_host_state_t g_mock_host;

static void init_mock_sem_once(void *ctx) {
    (void)ctx;
    g_mock_host.devlist_sem = dispatch_semaphore_create(0);
}

static OSStatus mock_properties_changed(AudioServerPlugInHostRef inHost,
                                        AudioObjectID inObjectID,
                                        UInt32 inNumberAddresses,
                                        const AudioObjectPropertyAddress *inAddresses) {
    (void)inHost;
    atomic_fetch_add_explicit(&g_mock_host.total_notifies, 1u, memory_order_relaxed);

    /* Re-entrant GetPropertyData proves driver.c never holds g_state.mutex across
     * host->PropertiesChanged notifications (would deadlock otherwise). */
    AudioServerPlugInDriverRef drv =
        atomic_load_explicit(&g_mock_host.reentrant_drv, memory_order_acquire);
    if (drv != NULL) {
        const AudioObjectPropertyAddress list_addr = {
            kAudioPlugInPropertyDeviceList,
            kAudioObjectPropertyScopeGlobal,
            kAudioObjectPropertyElementMain,
        };
        AudioObjectID ids[4] = {0};
        UInt32 out_sz = 0u;
        if ((*drv)->GetPropertyData(drv, kAudioObjectPlugInObject, 0, &list_addr,
                                    0u, NULL, sizeof(ids), &out_sz, ids) == kAudioHardwareNoError) {
            atomic_fetch_add_explicit(&g_mock_host.reentrant_get_ok, 1u, memory_order_relaxed);
        }
    }

    for (UInt32 i = 0u; i < inNumberAddresses; i++) {
        if (inObjectID == kAudioObjectPlugInObject &&
            inAddresses[i].mSelector == kAudioPlugInPropertyDeviceList) {
            atomic_fetch_add_explicit(&g_mock_host.plugin_devlist_notifies, 1u, memory_order_release);
            dispatch_semaphore_signal(g_mock_host.devlist_sem);
        } else if (inObjectID == 2u &&
                   inAddresses[i].mSelector == kAudioBoxPropertyDeviceList) {
            atomic_fetch_add_explicit(&g_mock_host.box_devlist_notifies, 1u, memory_order_release);
            dispatch_semaphore_signal(g_mock_host.devlist_sem);
        }
    }
    return kAudioHardwareNoError;
}

static OSStatus mock_copy_from_storage(AudioServerPlugInHostRef inHost,
                                       CFStringRef inKey,
                                       CFPropertyListRef *outData) {
    (void)inHost;
    (void)inKey;
    if (outData != NULL) *outData = NULL;
    return kAudioHardwareNoError;
}

static OSStatus mock_write_to_storage(AudioServerPlugInHostRef inHost,
                                      CFStringRef inKey,
                                      CFPropertyListRef inData) {
    (void)inHost;
    (void)inKey;
    (void)inData;
    return kAudioHardwareNoError;
}

static OSStatus mock_delete_from_storage(AudioServerPlugInHostRef inHost, CFStringRef inKey) {
    (void)inHost;
    (void)inKey;
    return kAudioHardwareNoError;
}

static OSStatus mock_request_config_change(AudioServerPlugInHostRef inHost,
                                           AudioObjectID inDeviceObjectID,
                                           UInt64 inChangeAction,
                                           void *inChangeInfo) {
    (void)inHost;
    (void)inDeviceObjectID;
    (void)inChangeAction;
    (void)inChangeInfo;
    return kAudioHardwareNoError;
}

static const AudioServerPlugInHostInterface k_mock_host_iface = {
    mock_properties_changed,
    mock_copy_from_storage,
    mock_write_to_storage,
    mock_delete_from_storage,
    mock_request_config_change,
};

static void reset_mock_host(void) {
    dispatch_once_f(&g_mock_host.sem_once, NULL, init_mock_sem_once);
    while (dispatch_semaphore_wait(g_mock_host.devlist_sem, DISPATCH_TIME_NOW) == 0) {
    }
    atomic_store_explicit(&g_mock_host.plugin_devlist_notifies, 0u, memory_order_relaxed);
    atomic_store_explicit(&g_mock_host.box_devlist_notifies, 0u, memory_order_relaxed);
    atomic_store_explicit(&g_mock_host.total_notifies, 0u, memory_order_relaxed);
    atomic_store_explicit(&g_mock_host.reentrant_get_ok, 0u, memory_order_relaxed);
}

#ifndef RDX_TEST_RELEASE_TEAMID_REJECTION
static void wait_for_devlist_pair(void) {
    /* Expect both kAudioPlugInPropertyDeviceList and kAudioBoxPropertyDeviceList. */
    const dispatch_time_t timeout = dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC);
    ASSERT_EQ_I32(dispatch_semaphore_wait(g_mock_host.devlist_sem, timeout), 0);
    ASSERT_EQ_I32(dispatch_semaphore_wait(g_mock_host.devlist_sem, timeout), 0);
}
#endif

static AudioObjectPropertyAddress addr_global(AudioObjectPropertySelector sel) {
    AudioObjectPropertyAddress a = {
        sel, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain
    };
    return a;
}

#ifndef RDX_TEST_RELEASE_TEAMID_REJECTION
static AudioObjectPropertyAddress addr_scoped(AudioObjectPropertySelector sel,
                                              AudioObjectPropertyScope scope) {
    AudioObjectPropertyAddress a = { sel, scope, kAudioObjectPropertyElementMain };
    return a;
}
#endif

static CFStringRef mk_cfstr(const char *s) {
    return CFStringCreateWithCString(kCFAllocatorDefault, s, kCFStringEncodingUTF8);
}

static OSStatus set_lease_prop(AudioServerPlugInDriverRef drv,
                               AudioObjectID sink_id,
                               pid_t caller_pid,
                               pid_t payload_pid,
                               uint64_t token,
                               bool include_armed,
                               int32_t armed_val) {
    CFMutableDictionaryRef d = CFDictionaryCreateMutable(
        kCFAllocatorDefault, 4, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
    int32_t p32 = (int32_t)payload_pid;
    int64_t t64 = (int64_t)token;
    CFStringRef kp = mk_cfstr(RDX_VIRTMIC_LEASE_KEY_PID);
    CFStringRef kt = mk_cfstr(RDX_VIRTMIC_LEASE_KEY_TOKEN);
    CFNumberRef np = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &p32);
    CFNumberRef nt = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt64Type, &t64);
    CFDictionarySetValue(d, kp, np);
    CFDictionarySetValue(d, kt, nt);
    CFStringRef ka = NULL;
    CFNumberRef na = NULL;
    if (include_armed) {
        ka = mk_cfstr(RDX_VIRTMIC_LEASE_KEY_ARMED);
        na = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &armed_val);
        CFDictionarySetValue(d, ka, na);
    }

    AudioObjectPropertyAddress a = addr_global(kRDXMicPropertyClientLease);
    CFPropertyListRef pl = d;
    OSStatus st = (*drv)->SetPropertyData(drv, sink_id, caller_pid, &a, 0u, NULL, sizeof(pl), &pl);

    if (na != NULL) CFRelease(na);
    if (ka != NULL) CFRelease(ka);
    CFRelease(nt);
    CFRelease(np);
    CFRelease(kt);
    CFRelease(kp);
    CFRelease(d);
    return st;
}

#ifndef RDX_TEST_RELEASE_TEAMID_REJECTION
static OSStatus set_armed_prop(AudioServerPlugInDriverRef drv,
                               AudioObjectID sink_id,
                               pid_t caller_pid,
                               int32_t armed) {
    CFNumberRef n = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &armed);
    AudioObjectPropertyAddress a = addr_global(kRDXMicPropertyArmed);
    CFPropertyListRef pl = n;
    OSStatus st = (*drv)->SetPropertyData(drv, sink_id, caller_pid, &a, 0u, NULL, sizeof(pl), &pl);
    CFRelease(n);
    return st;
}
#endif

static int32_t read_diag_s32(AudioServerPlugInDriverRef drv, AudioObjectID obj_id, const char *key) {
    AudioObjectPropertyAddress a = addr_global(kRDXMicPropertyDiagnostics);
    CFPropertyListRef pl = NULL;
    UInt32 out_sz = 0u;
    OSStatus st = (*drv)->GetPropertyData(drv, obj_id, 0, &a, 0u, NULL, sizeof(pl), &out_sz, &pl);
    ASSERT_EQ_I32(st, kAudioHardwareNoError);
    ASSERT_TRUE(pl != NULL && CFGetTypeID(pl) == CFDictionaryGetTypeID());
    CFStringRef k = mk_cfstr(key);
    const void *v = CFDictionaryGetValue((CFDictionaryRef)pl, k);
    CFRelease(k);
    ASSERT_TRUE(v != NULL);
    int32_t out = 0;
    if (CFGetTypeID(v) == CFNumberGetTypeID()) {
        ASSERT_TRUE(CFNumberGetValue((CFNumberRef)v, kCFNumberSInt32Type, &out));
    } else if (CFGetTypeID(v) == CFBooleanGetTypeID()) {
        out = CFBooleanGetValue((CFBooleanRef)v) ? 1 : 0;
    } else {
        ASSERT_TRUE(false);
    }
    CFRelease(pl);
    return out;
}

/* ============================================================================
 * 1. SPSC Ring Buffer Unit Tests
 * ============================================================================ */

#ifndef RDX_TEST_RELEASE_TEAMID_REJECTION

static void test_ringbuf_wraparound_and_overrun(void) {
    rdx_ringbuf_t rb;
    rdx_ringbuf_init(&rb);

    /* Advance cursors near capacity boundary to force wrap-around. */
    float chunk[4096];
    float out[4096];
    for (uint32_t round = 0u; round < 6u; round++) {
        for (uint32_t i = 0u; i < 3000u; i++) {
            chunk[i] = (float)(round * 3000u + i) * 0.0001f;
        }
        ASSERT_EQ_U64(rdx_ringbuf_write(&rb, chunk, 3000u), 3000u);
        ASSERT_EQ_U64(rdx_ringbuf_available(&rb), 3000u);
        ASSERT_EQ_U64(rdx_ringbuf_read(&rb, out, 3000u, true), 3000u);
        for (uint32_t i = 0u; i < 3000u; i++) {
            ASSERT_TRUE(out[i] == chunk[i]);
        }
    }
    ASSERT_EQ_U64(rdx_ringbuf_available(&rb), 0u);
    ASSERT_EQ_U64(atomic_load(&rb.overrun_frames), 0u);

    /* Fill to exact capacity, then attempt overrun write -> must drop excess cleanly. */
    float full_in[RDX_VIRTMIC_RING_CAPACITY_FRAMES];
    for (uint32_t i = 0u; i < RDX_VIRTMIC_RING_CAPACITY_FRAMES; i++) {
        full_in[i] = (float)i;
    }
    ASSERT_EQ_U64(rdx_ringbuf_write(&rb, full_in, RDX_VIRTMIC_RING_CAPACITY_FRAMES),
                  RDX_VIRTMIC_RING_CAPACITY_FRAMES);
    ASSERT_EQ_U64(rdx_ringbuf_write(&rb, chunk, 500u), 0u);
    ASSERT_EQ_U64(atomic_load(&rb.overrun_frames), 500u);

    /* Verify queued frames were NOT corrupted by the dropped overrun write. */
    float full_out[RDX_VIRTMIC_RING_CAPACITY_FRAMES];
    ASSERT_EQ_U64(rdx_ringbuf_read(&rb, full_out, RDX_VIRTMIC_RING_CAPACITY_FRAMES, true),
                  RDX_VIRTMIC_RING_CAPACITY_FRAMES);
    for (uint32_t i = 0u; i < RDX_VIRTMIC_RING_CAPACITY_FRAMES; i++) {
        ASSERT_TRUE(full_out[i] == full_in[i]);
    }
}

static void test_ringbuf_disarm_and_underrun_5ms_ramp(void) {
    rdx_ringbuf_t rb;
    rdx_ringbuf_init(&rb);

    /* Prime with live audio ending at +0.8f. */
    float in[256];
    for (uint32_t i = 0u; i < 256u; i++) {
        in[i] = 0.8f;
    }
    ASSERT_EQ_U64(rdx_ringbuf_write(&rb, in, 256u), 256u);
    float out[256];
    ASSERT_EQ_U64(rdx_ringbuf_read(&rb, out, 256u, true), 256u);
    ASSERT_TRUE(out[255] == 0.8f);

    /* Enqueue extra samples, then disarm across two 128-frame reads (256 > 240 ramp). */
    ASSERT_EQ_U64(rdx_ringbuf_write(&rb, in, 256u), 256u);
    float mute_a[128];
    float mute_b[128];
    ASSERT_EQ_U64(rdx_ringbuf_read(&rb, mute_a, 128u, false), 0u);
    /* Queued pre-mute samples must have been drained immediately. */
    ASSERT_EQ_U64(rdx_ringbuf_available(&rb), 0u);
    ASSERT_EQ_U64(rdx_ringbuf_read(&rb, mute_b, 128u, false), 0u);

    /* Verify monotonic linear decay over exact 240 frames (5.0 ms @ 48 kHz), then exact 0.0f. */
    float prev = 0.8f;
    for (uint32_t i = 0u; i < RDX_VIRTMIC_RAMP_FRAMES; i++) {
        const float sample = (i < 128u) ? mute_a[i] : mute_b[i - 128u];
        ASSERT_TRUE(sample < prev);
        ASSERT_TRUE(sample >= 0.0f);
        prev = sample;
    }
    ASSERT_TRUE(mute_b[RDX_VIRTMIC_RAMP_FRAMES - 128u - 1u] == 0.0f);
    for (uint32_t i = RDX_VIRTMIC_RAMP_FRAMES - 128u; i < 128u; i++) {
        ASSERT_TRUE(mute_b[i] == 0.0f);
    }

    /* Underrun path: feed 100 frames of -0.6f, read 400 frames -> 100 live + 240 ramp + 60 zero. */
    float neg[100];
    for (uint32_t i = 0u; i < 100u; i++) {
        neg[i] = -0.6f;
    }
    ASSERT_EQ_U64(rdx_ringbuf_write(&rb, neg, 100u), 100u);
    float under[400];
    ASSERT_EQ_U64(rdx_ringbuf_read(&rb, under, 400u, true), 100u);
    ASSERT_EQ_U64(atomic_load(&rb.underrun_frames), 300u);
    ASSERT_TRUE(under[99] == -0.6f);
    /* Ramp toward zero from negative value. */
    ASSERT_TRUE(under[100] > -0.6f && under[100] < 0.0f);
    ASSERT_TRUE(under[100u + RDX_VIRTMIC_RAMP_FRAMES - 1u] == 0.0f);
    for (uint32_t i = 100u + RDX_VIRTMIC_RAMP_FRAMES; i < 400u; i++) {
        ASSERT_TRUE(under[i] == 0.0f);
    }

    /* Non-finite sample guard: NaN / +Inf / -Inf must never poison the 5 ms ramp. */
    const float bad_vals[3] = { NAN, INFINITY, -INFINITY };
    for (int b = 0; b < 3; b++) {
        float bad_in[16];
        for (uint32_t i = 0u; i < 16u; i++) bad_in[i] = bad_vals[b];
        ASSERT_EQ_U64(rdx_ringbuf_write(&rb, bad_in, 16u), 16u);
        float bad_out[280];
        ASSERT_EQ_U64(rdx_ringbuf_read(&rb, bad_out, 280u, true), 16u);
        for (uint32_t i = 16u; i < 280u; i++) {
            ASSERT_TRUE(isfinite(bad_out[i]) && bad_out[i] == 0.0f);
        }
        /* Also check disarm ramp after non-finite last sample. */
        ASSERT_EQ_U64(rdx_ringbuf_write(&rb, bad_in, 16u), 16u);
        ASSERT_EQ_U64(rdx_ringbuf_read(&rb, bad_out, 16u, true), 16u);
        ASSERT_EQ_U64(rdx_ringbuf_read(&rb, bad_out, 280u, false), 0u);
        for (uint32_t i = 0u; i < 280u; i++) {
            ASSERT_TRUE(isfinite(bad_out[i]) && bad_out[i] == 0.0f);
        }
    }
}

typedef struct spsc_thread_ctx {
    rdx_ringbuf_t *rb;
    uint32_t total_frames;
} spsc_thread_ctx_t;

static void *spsc_producer_thread(void *arg) {
    spsc_thread_ctx_t *ctx = (spsc_thread_ctx_t *)arg;
    float block[240];
    uint32_t sent = 0u;
    while (sent < ctx->total_frames) {
        const uint32_t n = (ctx->total_frames - sent < 240u) ? (ctx->total_frames - sent) : 240u;
        for (uint32_t i = 0u; i < n; i++) {
            block[i] = (float)(sent + i);
        }
        uint32_t done = 0u;
        while (done < n) {
            done += rdx_ringbuf_write(ctx->rb, block + done, n - done);
            if (done < n) {
                sched_yield();
            }
        }
        sent += n;
    }
    return NULL;
}

static void test_ringbuf_reset_and_spsc_concurrency(void) {
    rdx_ringbuf_t rb;
    rdx_ringbuf_init(&rb);

    /* Concurrent SPSC stress (200,000 frames across >12 full wrap-arounds). */
    spsc_thread_ctx_t ctx = { &rb, 200000u };
    pthread_t prod;
    ASSERT_EQ_I32(pthread_create(&prod, NULL, spsc_producer_thread, &ctx), 0);

    float out[256];
    uint32_t received = 0u;
    while (received < ctx.total_frames) {
        const uint32_t want = (ctx.total_frames - received < 256u) ? (ctx.total_frames - received) : 256u;
        const uint32_t got = rdx_ringbuf_read(&rb, out, want, true);
        for (uint32_t i = 0u; i < got; i++) {
            ASSERT_TRUE(out[i] == (float)(received + i));
        }
        received += got;
        if (got == 0u) {
            sched_yield();
        }
    }
    ASSERT_EQ_I32(pthread_join(prod, NULL), 0);

    /* Control-thread reset must snap immediately to exact 0.0f without ramping. */
    float loud[64];
    for (uint32_t i = 0u; i < 64u; i++) loud[i] = 0.9f;
    ASSERT_EQ_U64(rdx_ringbuf_write(&rb, loud, 64u), 64u);
    rdx_ringbuf_request_reset(&rb);
    ASSERT_EQ_U64(rdx_ringbuf_read(&rb, out, 64u, false), 0u);
    for (uint32_t i = 0u; i < 64u; i++) {
        ASSERT_TRUE(out[i] == 0.0f);
    }
}

/* ============================================================================
 * 2. Monotonic Zero-Timestamp Clock Unit Tests
 * ============================================================================ */

static void test_clock_monotonic_and_zero_drift(void) {
    /* Test both Apple Silicon (125/3 -> 24 MHz) and Intel (1/1 -> 1 GHz) timebases. */
    const uint32_t numers[2] = { 125u, 1u };
    const uint32_t denoms[2] = { 3u, 1u };
    const uint64_t ticks_per_sec[2] = { 24000000ULL, 1000000000ULL };

    for (int tb = 0; tb < 2; tb++) {
        rdx_virtmic_clock_t clk;
        ASSERT_TRUE(rdx_clock_init(&clk, numers[tb], denoms[tb]));

        const uint64_t anchor = 1000000000ULL;
        rdx_clock_start(&clk, anchor);

        /* Clamping when now < anchor must never underflow. */
        double st = -1.0;
        uint64_t ht = 0u;
        uint64_t seed = 0u;
        rdx_clock_zero_timestamp_at(&clk, anchor - 500u, &st, &ht, &seed);
        ASSERT_TRUE(st == 0.0);
        ASSERT_EQ_U64(ht, anchor);
        ASSERT_TRUE(seed >= 2u);

        double prev_st = 0.0;
        uint64_t prev_ht = anchor;
        /* Step across 24 simulated hours in 17 ms increments (no wall-clock sleep!). */
        const uint64_t step_ticks = ticks_per_sec[tb] / 59ULL;
        for (uint64_t k = 1u; k <= 10000u; k++) {
            const uint64_t now = anchor + k * step_ticks;
            rdx_clock_zero_timestamp_at(&clk, now, &st, &ht, &seed);
            ASSERT_TRUE(st >= prev_st);
            ASSERT_TRUE(ht >= prev_ht);
            ASSERT_TRUE(ht <= now);
            /* Sample time must always be an exact multiple of ZeroTimeStampPeriod. */
            const uint64_t st_u64 = (uint64_t)st;
            ASSERT_EQ_U64(st_u64 % RDX_VIRTMIC_ZERO_TS_PERIOD, 0u);
            prev_st = st;
            prev_ht = ht;
        }

        /* Exact 24-hour spot check: 86400 s * 48000 Hz = 4,147,200,000 frames. */
        const uint64_t day_ticks = anchor + 86400ULL * ticks_per_sec[tb];
        rdx_clock_zero_timestamp_at(&clk, day_ticks, &st, &ht, &seed);
        const uint64_t expected_periods = (86400ULL * 48000ULL) / RDX_VIRTMIC_ZERO_TS_PERIOD;
        ASSERT_EQ_U64((uint64_t)st, expected_periods * RDX_VIRTMIC_ZERO_TS_PERIOD);
        ASSERT_TRUE(ht <= day_ticks);

        /* Restarting from idle must advance clock seed. */
        const uint64_t prev_seed = seed;
        rdx_clock_stop(&clk);
        rdx_clock_start(&clk, day_ticks + 1000u);
        rdx_clock_zero_timestamp_at(&clk, day_ticks + 1000u, &st, &ht, &seed);
        ASSERT_TRUE(seed > prev_seed);
        ASSERT_TRUE(st == 0.0);
        ASSERT_EQ_U64(ht, day_ticks + 1000u);
    }
}

typedef struct clock_stress_ctx {
    rdx_virtmic_clock_t *clk;
    _Atomic bool done;
} clock_stress_ctx_t;

static void *clock_writer_thread(void *arg) {
    clock_stress_ctx_t *ctx = (clock_stress_ctx_t *)arg;
    for (uint64_t i = 1u; i <= 20000u; i++) {
        rdx_clock_start(ctx->clk, 1000000ULL + i * 1000ULL);
        rdx_clock_stop(ctx->clk);
    }
    atomic_store_explicit(&ctx->done, true, memory_order_release);
    return NULL;
}

static void test_clock_concurrent_waitfree_snapshots(void) {
    rdx_virtmic_clock_t clk;
    ASSERT_TRUE(rdx_clock_init(&clk, 125u, 3u));

    clock_stress_ctx_t ctx = { &clk, false };
    pthread_t writer;
    ASSERT_EQ_I32(pthread_create(&writer, NULL, clock_writer_thread, &ctx), 0);

    uint64_t prev_seed = 0u;
    uint64_t reads = 0u;
    while (!atomic_load_explicit(&ctx.done, memory_order_acquire) || reads < 1000u) {
        double st = -1.0;
        uint64_t ht = 0u;
        uint64_t seed = 0u;
        const uint64_t now = 500000000ULL;
        rdx_clock_zero_timestamp_at(&clk, now, &st, &ht, &seed);
        ASSERT_TRUE(seed >= prev_seed && seed >= 1u);
        ASSERT_TRUE(st >= 0.0);
        ASSERT_EQ_U64(((uint64_t)st) % RDX_VIRTMIC_ZERO_TS_PERIOD, 0u);
        ASSERT_TRUE(ht <= now);
        prev_seed = seed;
        reads++;
    }
    ASSERT_EQ_I32(pthread_join(writer, NULL), 0);
}

/* ============================================================================
 * 3. In-Process AudioServerPlugIn Tests (Properties, Auth, Lease, Crash Cleanup)
 * ============================================================================ */

#endif /* !RDX_TEST_RELEASE_TEAMID_REJECTION */

static AudioServerPlugInDriverRef create_initialized_driver(void) {
    dispatch_once_f(&g_mock_host.sem_once, NULL, init_mock_sem_once);
    void *raw = RDXMicrophonePlugInFactory(NULL, kAudioServerPlugInTypeUUID);
    ASSERT_TRUE(raw != NULL);
    AudioServerPlugInDriverRef drv = (AudioServerPlugInDriverRef)raw;

    LPVOID queried = NULL;
    CFUUIDBytes drv_uuid_bytes = CFUUIDGetUUIDBytes(kAudioServerPlugInDriverInterfaceUUID);
    ASSERT_EQ_I32((*drv)->QueryInterface(drv, drv_uuid_bytes, &queried), S_OK);
    ASSERT_TRUE(queried == drv);
    (*drv)->Release(drv);

    /* Initialize drains notify_queue synchronously before replacing host, so
     * resetting mock counters/semaphore immediately afterwards is race-free. */
    atomic_store_explicit(&g_mock_host.reentrant_drv, drv, memory_order_release);
    ASSERT_EQ_I32((*drv)->Initialize(drv, &k_mock_host_iface), kAudioHardwareNoError);
    reset_mock_host();
    return drv;
}

#ifndef RDX_TEST_RELEASE_TEAMID_REJECTION

static void test_plugin_topology_box_and_hidden_sink_properties(void) {
    const rdx_virtmic_channel_info_t *cfg = rdx_virtmic_channel_info(RDX_VIRTMIC_CH_ADHOC);
    AudioServerPlugInDriverRef drv = create_initialized_driver();

    /* PlugIn lists Box (2) and ONLY Device B (100) while idle. */
    AudioObjectPropertyAddress a = addr_global(kAudioPlugInPropertyBoxList);
    AudioObjectID box_ids[4] = {0};
    UInt32 out_sz = 0u;
    ASSERT_EQ_I32((*drv)->GetPropertyData(drv, kAudioObjectPlugInObject, 0, &a, 0u, NULL,
                                          sizeof(box_ids), &out_sz, box_ids),
                  kAudioHardwareNoError);
    ASSERT_EQ_U64(out_sz, sizeof(AudioObjectID));
    const AudioObjectID box_id = box_ids[0];

    UInt32 u32 = 0u;
    a = addr_global(kAudioBoxPropertyAcquired);
    ASSERT_EQ_I32((*drv)->GetPropertyData(drv, box_id, 0, &a, 0u, NULL, sizeof(u32), &out_sz, &u32),
                  kAudioHardwareNoError);
    ASSERT_EQ_U64(u32, 1u);

    a = addr_global(kAudioBoxPropertyHasAudio);
    ASSERT_EQ_I32((*drv)->GetPropertyData(drv, box_id, 0, &a, 0u, NULL, sizeof(u32), &out_sz, &u32),
                  kAudioHardwareNoError);
    ASSERT_EQ_U64(u32, 1u);

    AudioObjectID dev_ids[4] = {0};
    a = addr_global(kAudioBoxPropertyDeviceList);
    ASSERT_EQ_I32((*drv)->GetPropertyData(drv, box_id, 0, &a, 0u, NULL, sizeof(dev_ids), &out_sz, dev_ids),
                  kAudioHardwareNoError);
    ASSERT_EQ_U64(out_sz, sizeof(AudioObjectID));
    const AudioObjectID sink_id = dev_ids[0];

    /* TranslateUIDToDevice finds Device B, returns kAudioObjectUnknown for idle Device A. */
    CFStringRef sink_uid = mk_cfstr(cfg->sink_uid);
    CFStringRef input_uid = mk_cfstr(cfg->input_uid);
    AudioObjectID translated = kAudioObjectUnknown;
    a = addr_global(kAudioPlugInPropertyTranslateUIDToDevice);
    ASSERT_EQ_I32((*drv)->GetPropertyData(drv, kAudioObjectPlugInObject, 0, &a,
                                          sizeof(sink_uid), &sink_uid, sizeof(translated), &out_sz, &translated),
                  kAudioHardwareNoError);
    ASSERT_EQ_U64(translated, sink_id);

    translated = 999u;
    ASSERT_EQ_I32((*drv)->GetPropertyData(drv, kAudioObjectPlugInObject, 0, &a,
                                          sizeof(input_uid), &input_uid, sizeof(translated), &out_sz, &translated),
                  kAudioHardwareNoError);
    ASSERT_EQ_U64(translated, kAudioObjectUnknown);
    CFRelease(sink_uid);
    CFRelease(input_uid);

    /* Device B must be hidden, output-only (0 input, 1 output), never default. */
    a = addr_global(kAudioDevicePropertyIsHidden);
    ASSERT_EQ_I32((*drv)->GetPropertyData(drv, sink_id, 0, &a, 0u, NULL, sizeof(u32), &out_sz, &u32),
                  kAudioHardwareNoError);
    ASSERT_EQ_U64(u32, 1u);

    a = addr_scoped(kAudioDevicePropertyDeviceCanBeDefaultDevice, kAudioObjectPropertyScopeOutput);
    ASSERT_EQ_I32((*drv)->GetPropertyData(drv, sink_id, 0, &a, 0u, NULL, sizeof(u32), &out_sz, &u32),
                  kAudioHardwareNoError);
    ASSERT_EQ_U64(u32, 0u);

    a = addr_scoped(kAudioDevicePropertyDeviceCanBeDefaultSystemDevice, kAudioObjectPropertyScopeOutput);
    ASSERT_EQ_I32((*drv)->GetPropertyData(drv, sink_id, 0, &a, 0u, NULL, sizeof(u32), &out_sz, &u32),
                  kAudioHardwareNoError);
    ASSERT_EQ_U64(u32, 0u);

    a = addr_scoped(kAudioDevicePropertyStreams, kAudioObjectPropertyScopeInput);
    ASSERT_EQ_I32((*drv)->GetPropertyDataSize(drv, sink_id, 0, &a, 0u, NULL, &out_sz),
                  kAudioHardwareNoError);
    ASSERT_EQ_U64(out_sz, 0u);

    AudioObjectID sink_stream = kAudioObjectUnknown;
    a = addr_scoped(kAudioDevicePropertyStreams, kAudioObjectPropertyScopeOutput);
    ASSERT_EQ_I32((*drv)->GetPropertyData(drv, sink_id, 0, &a, 0u, NULL,
                                          sizeof(sink_stream), &out_sz, &sink_stream),
                  kAudioHardwareNoError);
    ASSERT_EQ_U64(out_sz, sizeof(AudioObjectID));

    /* Output stream format & direction (0 = output). */
    a = addr_global(kAudioStreamPropertyDirection);
    ASSERT_EQ_I32((*drv)->GetPropertyData(drv, sink_stream, 0, &a, 0u, NULL, sizeof(u32), &out_sz, &u32),
                  kAudioHardwareNoError);
    ASSERT_EQ_U64(u32, 0u);

    AudioStreamBasicDescription asbd;
    a = addr_global(kAudioStreamPropertyVirtualFormat);
    ASSERT_EQ_I32((*drv)->GetPropertyData(drv, sink_stream, 0, &a, 0u, NULL, sizeof(asbd), &out_sz, &asbd),
                  kAudioHardwareNoError);
    ASSERT_TRUE(asbd.mSampleRate == 48000.0);
    ASSERT_EQ_U64(asbd.mChannelsPerFrame, 1u);
    ASSERT_EQ_U64(asbd.mBitsPerChannel, 32u);
    ASSERT_EQ_U64(asbd.mFormatID, kAudioFormatLinearPCM);

    /* Clocking & buffer size range. */
    a = addr_global(kAudioDevicePropertyZeroTimeStampPeriod);
    ASSERT_EQ_I32((*drv)->GetPropertyData(drv, sink_id, 0, &a, 0u, NULL, sizeof(u32), &out_sz, &u32),
                  kAudioHardwareNoError);
    ASSERT_TRUE(u32 == RDX_VIRTMIC_ZERO_TS_PERIOD && u32 >= 10923u);

    AudioValueRange range = {0.0, 0.0};
    a = addr_global(kAudioDevicePropertyBufferFrameSizeRange);
    ASSERT_EQ_I32((*drv)->GetPropertyData(drv, sink_id, 0, &a, 0u, NULL, sizeof(range), &out_sz, &range),
                  kAudioHardwareNoError);
    ASSERT_TRUE(range.mMinimum == 64.0 && range.mMaximum == 4096.0);

    a = addr_global(kAudioDevicePropertyBufferFrameSize);
    ASSERT_EQ_I32((*drv)->GetPropertyData(drv, sink_id, 0, &a, 0u, NULL, sizeof(u32), &out_sz, &u32),
                  kAudioHardwareNoError);
    ASSERT_EQ_U64(u32, 240u);

    /* Custom ABI version == 1 via CFPropertyList. */
    a = addr_global(kRDXMicPropertyVersion);
    CFPropertyListRef ver_pl = NULL;
    ASSERT_EQ_I32((*drv)->GetPropertyData(drv, sink_id, 0, &a, 0u, NULL, sizeof(ver_pl), &out_sz, &ver_pl),
                  kAudioHardwareNoError);
    ASSERT_TRUE(ver_pl != NULL && CFGetTypeID(ver_pl) == CFNumberGetTypeID());
    int32_t ver = 0;
    ASSERT_TRUE(CFNumberGetValue((CFNumberRef)ver_pl, kCFNumberSInt32Type, &ver));
    ASSERT_EQ_I32(ver, (int32_t)RDX_VIRTMIC_ABI_VERSION);
    CFRelease(ver_pl);

    /* Channel isolation: all three channels must expose distinct non-zero ClockDomains. */
    const rdx_virtmic_channel_info_t *rel_cfg = rdx_virtmic_channel_info(RDX_VIRTMIC_CH_RELEASE);
    const rdx_virtmic_channel_info_t *dev_cfg = rdx_virtmic_channel_info(RDX_VIRTMIC_CH_DEVELOPMENT);
    ASSERT_TRUE(rel_cfg->clock_domain != 0u && dev_cfg->clock_domain != 0u && cfg->clock_domain != 0u);
    ASSERT_TRUE(rel_cfg->clock_domain != dev_cfg->clock_domain);
    ASSERT_TRUE(rel_cfg->clock_domain != cfg->clock_domain);
    ASSERT_TRUE(dev_cfg->clock_domain != cfg->clock_domain);

    /* Unpublished Device A and unknown objects must report BadObjectError. */
    Boolean settable = true;
    a = addr_global(kAudioDevicePropertyNominalSampleRate);
    ASSERT_EQ_I32((*drv)->IsPropertySettable(drv, 200u, 0, &a, &settable), kAudioHardwareBadObjectError);
    Float64 rate = 48000.0;
    ASSERT_EQ_I32((*drv)->SetPropertyData(drv, 9999u, 0, &a, 0u, NULL, sizeof(rate), &rate),
                  kAudioHardwareBadObjectError);
}

static void test_client_authorization_and_single_feeder_exclusivity(void) {
    const rdx_virtmic_channel_info_t *cfg = rdx_virtmic_channel_info(RDX_VIRTMIC_CH_ADHOC);
    AudioServerPlugInDriverRef drv = create_initialized_driver();
    const AudioObjectID sink_id = 100u;
    const pid_t self_pid = getpid();

    /* Rogue client with wrong mBundleID must be denied lease, arm, StartIO, and MixOutput. */
    CFStringRef rogue_bundle = mk_cfstr("com.example.rogue");
    AudioServerPlugInClientInfo rogue = { 42u, self_pid, true, rogue_bundle };
    ASSERT_EQ_I32((*drv)->AddDeviceClient(drv, sink_id, &rogue), kAudioHardwareNoError);
    ASSERT_EQ_I32(read_diag_s32(drv, sink_id, RDX_VIRTMIC_DIAG_KEY_LAST_AUTH_RESULT),
                  RDX_VIRTMIC_AUTH_BUNDLE_MISMATCH);
    ASSERT_EQ_I32(set_lease_prop(drv, sink_id, self_pid, self_pid, 0x1111u, true, 1),
                  kAudioHardwareIllegalOperationError);
    ASSERT_EQ_I32(set_armed_prop(drv, sink_id, self_pid, 1),
                  kAudioHardwareIllegalOperationError);
    ASSERT_EQ_I32((*drv)->StartIO(drv, sink_id, 42u), kAudioHardwareIllegalOperationError);
    ASSERT_EQ_I32(read_diag_s32(drv, sink_id, RDX_VIRTMIC_DIAG_KEY_DEVICE_A_PUBLISHED), 0);

    /* Remove rogue client, attach authorized feeder with matching host bundle ID. */
    ASSERT_EQ_I32((*drv)->RemoveDeviceClient(drv, sink_id, &rogue), kAudioHardwareNoError);
    CFRelease(rogue_bundle);

    CFStringRef host_bundle = mk_cfstr(cfg->host_bundle_id);
    AudioServerPlugInClientInfo feeder = { 77u, self_pid, true, host_bundle };
    ASSERT_EQ_I32((*drv)->AddDeviceClient(drv, sink_id, &feeder), kAudioHardwareNoError);
    ASSERT_EQ_I32(read_diag_s32(drv, sink_id, RDX_VIRTMIC_DIAG_KEY_LAST_AUTH_RESULT),
                  RDX_VIRTMIC_AUTH_OK);

    /* Spoofed payload PID must fail. */
    ASSERT_EQ_I32(set_lease_prop(drv, sink_id, self_pid, self_pid + 1, 0x2222u, false, 0),
                  kAudioHardwareIllegalOperationError);

    /* Valid lease acquisition publishes Device A and fires PropertiesChanged async. */
    ASSERT_EQ_I32(set_lease_prop(drv, sink_id, self_pid, self_pid, 0xABCD1234ULL, false, 0),
                  kAudioHardwareNoError);
    wait_for_devlist_pair();
    ASSERT_EQ_I32(read_diag_s32(drv, sink_id, RDX_VIRTMIC_DIAG_KEY_DEVICE_A_PUBLISHED), 1);
    /* Fail-closed default: newly acquired lease starts disarmed (0) unless opted in. */
    ASSERT_EQ_I32(read_diag_s32(drv, sink_id, RDX_VIRTMIC_DIAG_KEY_ARMED), 0);

    /* Device A now translates, is visible, input-only, and shares exact ClockDomain with B. */
    CFStringRef input_uid = mk_cfstr(cfg->input_uid);
    AudioObjectID input_id = kAudioObjectUnknown;
    UInt32 out_sz = 0u;
    AudioObjectPropertyAddress a = addr_global(kAudioPlugInPropertyTranslateUIDToDevice);
    ASSERT_EQ_I32((*drv)->GetPropertyData(drv, kAudioObjectPlugInObject, 0, &a,
                                          sizeof(input_uid), &input_uid, sizeof(input_id), &out_sz, &input_id),
                  kAudioHardwareNoError);
    CFRelease(input_uid);
    ASSERT_TRUE(input_id != kAudioObjectUnknown && input_id != sink_id);

    UInt32 u32 = 99u;
    a = addr_global(kAudioDevicePropertyIsHidden);
    ASSERT_EQ_I32((*drv)->GetPropertyData(drv, input_id, 0, &a, 0u, NULL, sizeof(u32), &out_sz, &u32),
                  kAudioHardwareNoError);
    ASSERT_EQ_U64(u32, 0u);

    a = addr_scoped(kAudioDevicePropertyDeviceCanBeDefaultDevice, kAudioObjectPropertyScopeInput);
    ASSERT_EQ_I32((*drv)->GetPropertyData(drv, input_id, 0, &a, 0u, NULL, sizeof(u32), &out_sz, &u32),
                  kAudioHardwareNoError);
    ASSERT_EQ_U64(u32, 1u);

    a = addr_scoped(kAudioDevicePropertyDeviceCanBeDefaultDevice, kAudioObjectPropertyScopeOutput);
    ASSERT_EQ_I32((*drv)->GetPropertyData(drv, input_id, 0, &a, 0u, NULL, sizeof(u32), &out_sz, &u32),
                  kAudioHardwareNoError);
    ASSERT_EQ_U64(u32, 0u);

    a = addr_scoped(kAudioDevicePropertyStreams, kAudioObjectPropertyScopeOutput);
    ASSERT_EQ_I32((*drv)->GetPropertyDataSize(drv, input_id, 0, &a, 0u, NULL, &out_sz),
                  kAudioHardwareNoError);
    ASSERT_EQ_U64(out_sz, 0u);

    UInt32 dom_a = 0u, dom_b = 0u;
    a = addr_global(kAudioDevicePropertyClockDomain);
    ASSERT_EQ_I32((*drv)->GetPropertyData(drv, input_id, 0, &a, 0u, NULL, sizeof(dom_a), &out_sz, &dom_a),
                  kAudioHardwareNoError);
    ASSERT_EQ_I32((*drv)->GetPropertyData(drv, sink_id, 0, &a, 0u, NULL, sizeof(dom_b), &out_sz, &dom_b),
                  kAudioHardwareNoError);
    ASSERT_EQ_U64(dom_a, cfg->clock_domain);
    ASSERT_EQ_U64(dom_b, cfg->clock_domain);

    /* Re-entrant GetPropertyData inside mock_properties_changed proved deadlock freedom. */
    ASSERT_TRUE(atomic_load_explicit(&g_mock_host.reentrant_get_ok, memory_order_acquire) >= 2u);

    /* Lease token must be visible to the active leaseholder PID and redacted (0) to others. */
    const pid_t other_pid = getppid();
    ASSERT_TRUE(other_pid > 0 && other_pid != self_pid);
    a = addr_global(kRDXMicPropertyClientLease);
    CFPropertyListRef lease_pl = NULL;
    ASSERT_EQ_I32((*drv)->GetPropertyData(drv, sink_id, self_pid, &a, 0u, NULL,
                                          sizeof(lease_pl), &out_sz, &lease_pl),
                  kAudioHardwareNoError);
    ASSERT_TRUE(lease_pl != NULL && CFGetTypeID(lease_pl) == CFDictionaryGetTypeID());
    CFStringRef tok_key = mk_cfstr(RDX_VIRTMIC_LEASE_KEY_TOKEN);
    const void *tok_val = CFDictionaryGetValue((CFDictionaryRef)lease_pl, tok_key);
    int64_t read_tok = -1;
    ASSERT_TRUE(tok_val != NULL && CFNumberGetValue((CFNumberRef)tok_val, kCFNumberSInt64Type, &read_tok));
    ASSERT_EQ_U64((uint64_t)read_tok, 0xABCD1234ULL);
    CFRelease(lease_pl);

    lease_pl = NULL;
    ASSERT_EQ_I32((*drv)->GetPropertyData(drv, sink_id, other_pid, &a, 0u, NULL,
                                          sizeof(lease_pl), &out_sz, &lease_pl),
                  kAudioHardwareNoError);
    ASSERT_TRUE(lease_pl != NULL && CFGetTypeID(lease_pl) == CFDictionaryGetTypeID());
    tok_val = CFDictionaryGetValue((CFDictionaryRef)lease_pl, tok_key);
    read_tok = -1;
    ASSERT_TRUE(tok_val != NULL && CFNumberGetValue((CFNumberRef)tok_val, kCFNumberSInt64Type, &read_tok));
    ASSERT_EQ_U64((uint64_t)read_tok, 0u);
    CFRelease(lease_pl);
    CFRelease(tok_key);

    /* Second PID attempting to acquire lease while first holds it must fail with LEASE_BUSY. */
    AudioServerPlugInClientInfo feeder2 = { 88u, other_pid, true, host_bundle };
    ASSERT_EQ_I32((*drv)->AddDeviceClient(drv, sink_id, &feeder2), kAudioHardwareNoError);
    ASSERT_EQ_I32(set_lease_prop(drv, sink_id, other_pid, other_pid, 0x9999u, false, 0),
                  kAudioHardwareIllegalOperationError);
    ASSERT_EQ_I32(read_diag_s32(drv, sink_id, RDX_VIRTMIC_DIAG_KEY_LAST_AUTH_RESULT),
                  RDX_VIRTMIC_AUTH_LEASE_BUSY);
    ASSERT_EQ_I32(set_armed_prop(drv, sink_id, other_pid, 1),
                  kAudioHardwareIllegalOperationError);

    /* Clean up. */
    ASSERT_EQ_I32((*drv)->RemoveDeviceClient(drv, sink_id, &feeder2), kAudioHardwareNoError);
    ASSERT_EQ_I32((*drv)->RemoveDeviceClient(drv, sink_id, &feeder), kAudioHardwareNoError);
    wait_for_devlist_pair();
    CFRelease(host_bundle);
}

static void test_unauthorized_client_slot_dos_and_lease_squat(void) {
    const rdx_virtmic_channel_info_t *cfg = rdx_virtmic_channel_info(RDX_VIRTMIC_CH_ADHOC);
    AudioServerPlugInDriverRef drv = create_initialized_driver();
    const AudioObjectID sink_id = 100u;
    const pid_t self_pid = getpid();
    const pid_t other_pid = getppid();
    ASSERT_TRUE(other_pid > 0 && other_pid != self_pid);

    /* An unprivileged PID calling SetPropertyData(ClientLease) without an authorized
     * AddDeviceClient must fail closed and must NOT squat any pending lease slot. */
    ASSERT_EQ_I32(set_lease_prop(drv, sink_id, other_pid, other_pid, 0xBAD1ULL, true, 1),
                  kAudioHardwareIllegalOperationError);
    ASSERT_EQ_I32(read_diag_s32(drv, sink_id, RDX_VIRTMIC_DIAG_KEY_DEVICE_A_PUBLISHED), 0);

    /* Flood 100 unauthorized clients (> kRDXMaxSinkClients = 64) without removing them. */
    CFStringRef rogue_bundle = mk_cfstr("com.example.flood");
    for (UInt32 i = 0u; i < 100u; i++) {
        AudioServerPlugInClientInfo rogue = { 1000u + i, other_pid, true, rogue_bundle };
        ASSERT_EQ_I32((*drv)->AddDeviceClient(drv, sink_id, &rogue), kAudioHardwareNoError);
        ASSERT_EQ_I32((*drv)->StartIO(drv, sink_id, 1000u + i), kAudioHardwareIllegalOperationError);
    }
    CFRelease(rogue_bundle);

    /* Legitimate authorized feeder must still acquire a slot, lease, and StartIO cleanly. */
    CFStringRef host_bundle = mk_cfstr(cfg->host_bundle_id);
    AudioServerPlugInClientInfo feeder = { 2001u, self_pid, true, host_bundle };
    ASSERT_EQ_I32((*drv)->AddDeviceClient(drv, sink_id, &feeder), kAudioHardwareNoError);
    ASSERT_EQ_I32(read_diag_s32(drv, sink_id, RDX_VIRTMIC_DIAG_KEY_LAST_AUTH_RESULT),
                  RDX_VIRTMIC_AUTH_OK);
    ASSERT_EQ_I32(set_lease_prop(drv, sink_id, self_pid, self_pid, 0xCAFEBABEULL, true, 1),
                  kAudioHardwareNoError);
    wait_for_devlist_pair();
    ASSERT_EQ_I32(read_diag_s32(drv, sink_id, RDX_VIRTMIC_DIAG_KEY_DEVICE_A_PUBLISHED), 1);
    ASSERT_EQ_I32((*drv)->StartIO(drv, sink_id, 2001u), kAudioHardwareNoError);

    ASSERT_EQ_I32((*drv)->StopIO(drv, sink_id, 2001u), kAudioHardwareNoError);
    wait_for_devlist_pair();
    ASSERT_EQ_I32((*drv)->RemoveDeviceClient(drv, sink_id, &feeder), kAudioHardwareNoError);
    CFRelease(host_bundle);
}

static void test_end_to_end_audio_and_sigkill_crash_cleanup(void) {
    const rdx_virtmic_channel_info_t *cfg = rdx_virtmic_channel_info(RDX_VIRTMIC_CH_ADHOC);
    AudioServerPlugInDriverRef drv = create_initialized_driver();
    const AudioObjectID sink_id = 100u;
    const AudioObjectID sink_stream = 101u;
    const AudioObjectID input_id = 200u;
    const AudioObjectID input_stream = 201u;
    const pid_t self_pid = getpid();
    CFStringRef host_bundle = mk_cfstr(cfg->host_bundle_id);

    /* Calling SetPropertyData(ClientLease) BEFORE AddDeviceClient must be refused. */
    ASSERT_EQ_I32(set_lease_prop(drv, sink_id, self_pid, self_pid, 0x55AAULL, true, 1),
                  kAudioHardwareIllegalOperationError);
    ASSERT_EQ_I32(read_diag_s32(drv, sink_id, RDX_VIRTMIC_DIAG_KEY_DEVICE_A_PUBLISHED), 0);

    /* Required lifecycle: authorized AddDeviceClient then SetPropertyData(ClientLease). */
    AudioServerPlugInClientInfo feeder = { 501u, self_pid, true, host_bundle };
    ASSERT_EQ_I32((*drv)->AddDeviceClient(drv, sink_id, &feeder), kAudioHardwareNoError);
    ASSERT_EQ_I32(set_lease_prop(drv, sink_id, self_pid, self_pid, 0x55AAULL, true, 1),
                  kAudioHardwareNoError);
    wait_for_devlist_pair();
    ASSERT_EQ_I32(read_diag_s32(drv, sink_id, RDX_VIRTMIC_DIAG_KEY_DEVICE_A_PUBLISHED), 1);
    ASSERT_EQ_I32(read_diag_s32(drv, sink_id, RDX_VIRTMIC_DIAG_KEY_ARMED), 1);

    /* Verify WillDoIOOperation contracts. */
    Boolean will_do = false, in_place = false;
    ASSERT_EQ_I32((*drv)->WillDoIOOperation(drv, sink_id, 501u, kAudioServerPlugInIOOperationMixOutput,
                                            &will_do, &in_place),
                  kAudioHardwareNoError);
    ASSERT_TRUE(will_do && in_place);
    ASSERT_EQ_I32((*drv)->WillDoIOOperation(drv, sink_id, 501u, kAudioServerPlugInIOOperationWriteMix,
                                            &will_do, &in_place),
                  kAudioHardwareNoError);
    ASSERT_TRUE(!will_do);
    ASSERT_EQ_I32((*drv)->WillDoIOOperation(drv, input_id, 0u, kAudioServerPlugInIOOperationReadInput,
                                            &will_do, &in_place),
                  kAudioHardwareNoError);
    ASSERT_TRUE(will_do && in_place);

    /* Start IO on both devices and confirm identical clock seed & zero timestamp domain. */
    ASSERT_EQ_I32((*drv)->StartIO(drv, sink_id, 501u), kAudioHardwareNoError);
    ASSERT_EQ_I32((*drv)->StartIO(drv, input_id, 601u), kAudioHardwareNoError);

    Float64 st_a = 0.0, st_b = 0.0;
    UInt64 ht_a = 0u, ht_b = 0u, seed_a = 0u, seed_b = 0u;
    ASSERT_EQ_I32((*drv)->GetZeroTimeStamp(drv, sink_id, 501u, &st_b, &ht_b, &seed_b), kAudioHardwareNoError);
    ASSERT_EQ_I32((*drv)->GetZeroTimeStamp(drv, input_id, 601u, &st_a, &ht_a, &seed_a), kAudioHardwareNoError);
    ASSERT_EQ_U64(seed_a, seed_b);

    /* Unauthorized inClientID calling MixOutput must be silently dropped (ring buffer untouched). */
    AudioServerPlugInIOCycleInfo cycle;
    memset(&cycle, 0, sizeof(cycle));
    float rogue_pcm[240];
    for (uint32_t i = 0u; i < 240u; i++) rogue_pcm[i] = 0.99f;
    ASSERT_EQ_I32((*drv)->DoIOOperation(drv, sink_id, sink_stream, 999u,
                                        kAudioServerPlugInIOOperationMixOutput, 240u, &cycle,
                                        rogue_pcm, NULL),
                  kAudioHardwareNoError);
    ASSERT_EQ_I32(read_diag_s32(drv, sink_id, RDX_VIRTMIC_DIAG_KEY_DROPPED_UNAUTH_CALLS), 1);

    float read_pcm[240];
    ASSERT_EQ_I32((*drv)->DoIOOperation(drv, input_id, input_stream, 0u,
                                        kAudioServerPlugInIOOperationReadInput, 240u, &cycle,
                                        read_pcm, NULL),
                  kAudioHardwareNoError);
    for (uint32_t i = 0u; i < 240u; i++) {
        ASSERT_TRUE(read_pcm[i] == 0.0f);
    }

    /* Authorized feeder MixOutput -> Device A ReadInput transfers exact samples. */
    float tone[240];
    for (uint32_t i = 0u; i < 240u; i++) {
        tone[i] = 0.5f * (float)sin(2.0 * M_PI * 440.0 * (double)i / 48000.0);
    }
    ASSERT_EQ_I32((*drv)->DoIOOperation(drv, sink_id, sink_stream, 501u,
                                        kAudioServerPlugInIOOperationMixOutput, 240u, &cycle,
                                        tone, NULL),
                  kAudioHardwareNoError);
    ASSERT_EQ_I32((*drv)->DoIOOperation(drv, input_id, input_stream, 0u,
                                        kAudioServerPlugInIOOperationReadInput, 240u, &cycle,
                                        read_pcm, NULL),
                  kAudioHardwareNoError);
    for (uint32_t i = 0u; i < 240u; i++) {
        ASSERT_TRUE(read_pcm[i] == tone[i]);
    }

    /* Second client from same leaseholder PID + re-setting lease MUST NOT clobber
     * the running active feeder client (501) or drop its MixOutput audio. */
    AudioServerPlugInClientInfo feeder_probe = { 502u, self_pid, true, host_bundle };
    ASSERT_EQ_I32((*drv)->AddDeviceClient(drv, sink_id, &feeder_probe), kAudioHardwareNoError);
    ASSERT_EQ_I32(set_lease_prop(drv, sink_id, self_pid, self_pid, 0x55BBULL, true, 1),
                  kAudioHardwareNoError);
    ASSERT_EQ_I32(read_diag_s32(drv, sink_id, RDX_VIRTMIC_DIAG_KEY_ACTIVE_CLIENT_ID), 501);
    ASSERT_EQ_I32((*drv)->DoIOOperation(drv, sink_id, sink_stream, 501u,
                                        kAudioServerPlugInIOOperationMixOutput, 240u, &cycle,
                                        tone, NULL),
                  kAudioHardwareNoError);
    ASSERT_EQ_I32((*drv)->DoIOOperation(drv, input_id, input_stream, 0u,
                                        kAudioServerPlugInIOOperationReadInput, 240u, &cycle,
                                        read_pcm, NULL),
                  kAudioHardwareNoError);
    for (uint32_t i = 0u; i < 240u; i++) {
        ASSERT_TRUE(read_pcm[i] == tone[i]);
    }
    ASSERT_EQ_I32((*drv)->RemoveDeviceClient(drv, sink_id, &feeder_probe), kAudioHardwareNoError);
    ASSERT_EQ_I32(read_diag_s32(drv, sink_id, RDX_VIRTMIC_DIAG_KEY_ACTIVE_CLIENT_ID), 501);

    /* Device A consumer StopIO (input_io_count 1 -> 0) while Device B keeps running
     * MUST scrub buffered unread speech so a later consumer never replays stale audio. */
    ASSERT_EQ_I32((*drv)->DoIOOperation(drv, sink_id, sink_stream, 501u,
                                        kAudioServerPlugInIOOperationMixOutput, 240u, &cycle,
                                        tone, NULL),
                  kAudioHardwareNoError);
    ASSERT_EQ_I32(read_diag_s32(drv, sink_id, RDX_VIRTMIC_DIAG_KEY_RING_BUFFERED_FRAMES), 240);
    ASSERT_EQ_I32((*drv)->StopIO(drv, input_id, 601u), kAudioHardwareNoError);
    ASSERT_EQ_I32((*drv)->StartIO(drv, input_id, 602u), kAudioHardwareNoError);
    ASSERT_EQ_I32((*drv)->DoIOOperation(drv, input_id, input_stream, 0u,
                                        kAudioServerPlugInIOOperationReadInput, 240u, &cycle,
                                        read_pcm, NULL),
                  kAudioHardwareNoError);
    for (uint32_t i = 0u; i < 240u; i++) {
        ASSERT_TRUE(read_pcm[i] == 0.0f);
    }

    /* Disarm (mute): Device A MUST stay published, ramp 5 ms to exact 0.0f, and then emit 0.0f. */
    ASSERT_EQ_I32((*drv)->DoIOOperation(drv, sink_id, sink_stream, 501u,
                                        kAudioServerPlugInIOOperationMixOutput, 240u, &cycle,
                                        tone, NULL),
                  kAudioHardwareNoError);
    ASSERT_EQ_I32((*drv)->DoIOOperation(drv, input_id, input_stream, 0u,
                                        kAudioServerPlugInIOOperationReadInput, 240u, &cycle,
                                        read_pcm, NULL),
                  kAudioHardwareNoError);
    ASSERT_EQ_I32(set_armed_prop(drv, sink_id, self_pid, 0), kAudioHardwareNoError);
    ASSERT_EQ_I32(read_diag_s32(drv, sink_id, RDX_VIRTMIC_DIAG_KEY_DEVICE_A_PUBLISHED), 1);
    ASSERT_EQ_I32((*drv)->DoIOOperation(drv, input_id, input_stream, 0u,
                                        kAudioServerPlugInIOOperationReadInput, 240u, &cycle,
                                        read_pcm, NULL),
                  kAudioHardwareNoError);
    ASSERT_TRUE(read_pcm[239] == 0.0f);
    ASSERT_EQ_I32((*drv)->DoIOOperation(drv, input_id, input_stream, 0u,
                                        kAudioServerPlugInIOOperationReadInput, 240u, &cycle,
                                        read_pcm, NULL),
                  kAudioHardwareNoError);
    for (uint32_t i = 0u; i < 240u; i++) {
        ASSERT_TRUE(read_pcm[i] == 0.0f);
    }

    /* Re-arm, push audio, then simulate SIGKILL crash via StopIO(Device B) while Device A still open! */
    ASSERT_EQ_I32(set_armed_prop(drv, sink_id, self_pid, 1), kAudioHardwareNoError);
    ASSERT_EQ_I32((*drv)->DoIOOperation(drv, sink_id, sink_stream, 501u,
                                        kAudioServerPlugInIOOperationMixOutput, 240u, &cycle,
                                        tone, NULL),
                  kAudioHardwareNoError);
    ASSERT_EQ_I32((*drv)->StopIO(drv, sink_id, 501u), kAudioHardwareNoError);
    wait_for_devlist_pair();

    /* Immediately after StopIO: lease cleared, Device A unpublished, trailing ReadInput emits exact 0.0f. */
    ASSERT_EQ_I32(read_diag_s32(drv, sink_id, RDX_VIRTMIC_DIAG_KEY_DEVICE_A_PUBLISHED), 0);
    ASSERT_EQ_I32(read_diag_s32(drv, sink_id, RDX_VIRTMIC_DIAG_KEY_ACTIVE_CLIENT_ID), 0);
    ASSERT_EQ_I32((*drv)->DoIOOperation(drv, input_id, input_stream, 0u,
                                        kAudioServerPlugInIOOperationReadInput, 240u, &cycle,
                                        read_pcm, NULL),
                  kAudioHardwareNoError);
    for (uint32_t i = 0u; i < 240u; i++) {
        ASSERT_TRUE(read_pcm[i] == 0.0f);
    }
    ASSERT_EQ_I32((*drv)->StopIO(drv, input_id, 602u), kAudioHardwareNoError);

    /* Also verify crash cleanup via RemoveDeviceClient alone (if feeder crashed before StartIO). */
    ASSERT_EQ_I32(set_lease_prop(drv, sink_id, self_pid, self_pid, 0xDEADu, true, 1),
                  kAudioHardwareNoError);
    wait_for_devlist_pair();
    ASSERT_EQ_I32(read_diag_s32(drv, sink_id, RDX_VIRTMIC_DIAG_KEY_DEVICE_A_PUBLISHED), 1);

    ASSERT_EQ_I32((*drv)->RemoveDeviceClient(drv, sink_id, &feeder), kAudioHardwareNoError);
    wait_for_devlist_pair();
    ASSERT_EQ_I32(read_diag_s32(drv, sink_id, RDX_VIRTMIC_DIAG_KEY_DEVICE_A_PUBLISHED), 0);
    ASSERT_EQ_I32(read_diag_s32(drv, sink_id, RDX_VIRTMIC_DIAG_KEY_ACTIVE_CLIENT_ID), 0);

    CFRelease(host_bundle);
}

static void test_cfplugin_bundle_load(const char *bundle_path) {
    CFURLRef url = CFURLCreateFromFileSystemRepresentation(
        kCFAllocatorDefault, (const UInt8 *)bundle_path, (CFIndex)strlen(bundle_path), true);
    ASSERT_TRUE(url != NULL);

    CFPlugInRef plugin = CFPlugInCreate(kCFAllocatorDefault, url);
    CFRelease(url);
    ASSERT_TRUE(plugin != NULL);

    CFArrayRef factories = CFPlugInFindFactoriesForPlugInTypeInPlugIn(kAudioServerPlugInTypeUUID, plugin);
    ASSERT_TRUE(factories != NULL && CFArrayGetCount(factories) == 1);

    CFUUIDRef factory_uuid = (CFUUIDRef)CFArrayGetValueAtIndex(factories, 0);
    void *raw = CFPlugInInstanceCreate(kCFAllocatorDefault, factory_uuid, kAudioServerPlugInTypeUUID);
    ASSERT_TRUE(raw != NULL);

    AudioServerPlugInDriverRef drv = (AudioServerPlugInDriverRef)raw;
    LPVOID iface = NULL;
    CFUUIDBytes iid = CFUUIDGetUUIDBytes(kAudioServerPlugInDriverInterfaceUUID);
    ASSERT_EQ_I32((*drv)->QueryInterface(drv, iid, &iface), S_OK);
    ASSERT_TRUE(iface == drv);
    (*drv)->Release(drv);

    atomic_store_explicit(&g_mock_host.reentrant_drv, NULL, memory_order_release);
    ASSERT_EQ_I32((*drv)->Initialize(drv, &k_mock_host_iface), kAudioHardwareNoError);

    AudioObjectPropertyAddress a = addr_global(kRDXMicPropertyVersion);
    CFPropertyListRef ver_pl = NULL;
    UInt32 out_sz = 0u;
    ASSERT_EQ_I32((*drv)->GetPropertyData(drv, kAudioObjectPlugInObject, 0, &a,
                                          0u, NULL, sizeof(ver_pl), &out_sz, &ver_pl),
                  kAudioHardwareNoError);
    int32_t ver = 0;
    ASSERT_TRUE(ver_pl != NULL && CFNumberGetValue((CFNumberRef)ver_pl, kCFNumberSInt32Type, &ver));
    ASSERT_EQ_I32(ver, (int32_t)RDX_VIRTMIC_ABI_VERSION);
    CFRelease(ver_pl);

    (*drv)->Release(drv);
    CFRelease(factories);
    CFRelease(plugin);
}

#else

typedef enum release_csops_mode {
    RELEASE_CSOPS_EXPECT_TEAMID_MISSING = 0,
    RELEASE_CSOPS_EXPECT_IDENTITY_MISMATCH = 1,
    RELEASE_CSOPS_EXPECT_IDENTITY_ERANGE = 2,
} release_csops_mode_t;

/* Compiled with -DRDX_VIRTMIC_CHANNEL_RELEASE=1 -DRDX_VIRTMIC_TEAM_ID="ABCDE12345"
 * to verify real kernel csops unconditionally proves each rejection path:
 *   --expect-teamid-missing (default): sign binary with
 *       `codesign --force --sign - --identifier dev.panicisreal.rdx.host.release <bin>`
 *       so CS_OPS_IDENTITY matches (id_matched == 1) and CS_OPS_TEAMID fails closed
 *       with ENOENT -> RDX_VIRTMIC_AUTH_CSOPS_TEAMID_MISSING.
 *   --expect-identity-mismatch: binary with non-matching signing identifier ->
 *       id_matched == 0, identity_err == 0, RDX_VIRTMIC_AUTH_CSOPS_IDENTITY_MISMATCH.
 *   --expect-identity-erange: binary signed with >=256-byte identifier ->
 *       identity_err == ERANGE, id_matched == 0, fails closed with
 *       RDX_VIRTMIC_AUTH_CSOPS_IDENTITY_MISMATCH (never falls through!). */
static void test_release_csops_rejection(release_csops_mode_t mode) {
    const rdx_virtmic_channel_info_t *cfg = rdx_virtmic_channel_info(RDX_VIRTMIC_CH_RELEASE);
    AudioServerPlugInDriverRef drv = create_initialized_driver();
    const AudioObjectID sink_id = 100u;
    const pid_t self_pid = getpid();

    /* Verify release binary advertises the release-specific ClockDomain ('RDX1'). */
    UInt32 dom = 0u;
    UInt32 out_sz = 0u;
    AudioObjectPropertyAddress dom_addr = addr_global(kAudioDevicePropertyClockDomain);
    ASSERT_EQ_I32((*drv)->GetPropertyData(drv, sink_id, 0, &dom_addr, 0u, NULL,
                                          sizeof(dom), &out_sz, &dom),
                  kAudioHardwareNoError);
    ASSERT_EQ_U64(dom, RDX_VIRTMIC_CLOCK_DOMAIN_RELEASE);

    ASSERT_EQ_I32(read_diag_s32(drv, sink_id, RDX_VIRTMIC_DIAG_KEY_TEAM_ID_ENFORCED), 1);

    CFStringRef host_bundle = mk_cfstr(cfg->host_bundle_id);
    AudioServerPlugInClientInfo client = { 101u, self_pid, true, host_bundle };
    ASSERT_EQ_I32((*drv)->AddDeviceClient(drv, sink_id, &client), kAudioHardwareNoError);

    const int32_t auth_res = read_diag_s32(drv, sink_id, RDX_VIRTMIC_DIAG_KEY_LAST_AUTH_RESULT);
    const int32_t status_err = read_diag_s32(drv, sink_id, RDX_VIRTMIC_DIAG_KEY_CSOPS_STATUS_ERR);
    const int32_t id_err = read_diag_s32(drv, sink_id, RDX_VIRTMIC_DIAG_KEY_CSOPS_IDENTITY_ERR);
    const int32_t id_matched = read_diag_s32(drv, sink_id, RDX_VIRTMIC_DIAG_KEY_CSOPS_IDENTITY_MATCHED);
    const int32_t team_err = read_diag_s32(drv, sink_id, RDX_VIRTMIC_DIAG_KEY_CSOPS_TEAMID_ERR);
    const int32_t team_matched = read_diag_s32(drv, sink_id, RDX_VIRTMIC_DIAG_KEY_CSOPS_TEAMID_MATCHED);

    ASSERT_EQ_I32(status_err, 0);
    if (mode == RELEASE_CSOPS_EXPECT_TEAMID_MISSING) {
        ASSERT_EQ_I32(id_err, 0);
        ASSERT_EQ_I32(id_matched, 1);
        ASSERT_EQ_I32(team_err, ENOENT);
        ASSERT_EQ_I32(team_matched, 0);
        ASSERT_EQ_I32(auth_res, RDX_VIRTMIC_AUTH_CSOPS_TEAMID_MISSING);
    } else if (mode == RELEASE_CSOPS_EXPECT_IDENTITY_MISMATCH) {
        ASSERT_EQ_I32(id_err, 0);
        ASSERT_EQ_I32(id_matched, 0);
        ASSERT_EQ_I32(auth_res, RDX_VIRTMIC_AUTH_CSOPS_IDENTITY_MISMATCH);
    } else {
        ASSERT_EQ_I32(id_err, ERANGE);
        ASSERT_EQ_I32(id_matched, 0);
        ASSERT_EQ_I32(auth_res, RDX_VIRTMIC_AUTH_CSOPS_IDENTITY_MISMATCH);
    }

    ASSERT_EQ_I32(set_lease_prop(drv, sink_id, self_pid, self_pid, 0x1234u, true, 1),
                  kAudioHardwareIllegalOperationError);
    ASSERT_EQ_I32((*drv)->StartIO(drv, sink_id, 101u), kAudioHardwareIllegalOperationError);
    ASSERT_EQ_I32(read_diag_s32(drv, sink_id, RDX_VIRTMIC_DIAG_KEY_DEVICE_A_PUBLISHED), 0);

    ASSERT_EQ_I32((*drv)->RemoveDeviceClient(drv, sink_id, &client), kAudioHardwareNoError);
    CFRelease(host_bundle);
}

#endif

int main(int argc, char **argv) {
#ifdef RDX_TEST_RELEASE_TEAMID_REJECTION
    release_csops_mode_t mode = RELEASE_CSOPS_EXPECT_TEAMID_MISSING;
    const char *label = "teamid-missing";
    if (argc == 2) {
        if (strcmp(argv[1], "--expect-teamid-missing") == 0) {
            mode = RELEASE_CSOPS_EXPECT_TEAMID_MISSING;
            label = "teamid-missing";
        } else if (strcmp(argv[1], "--expect-identity-mismatch") == 0) {
            mode = RELEASE_CSOPS_EXPECT_IDENTITY_MISMATCH;
            label = "identity-mismatch";
        } else if (strcmp(argv[1], "--expect-identity-erange") == 0) {
            mode = RELEASE_CSOPS_EXPECT_IDENTITY_ERANGE;
            label = "identity-erange";
        } else {
            fprintf(stderr, "Usage: %s [--expect-teamid-missing|--expect-identity-mismatch|--expect-identity-erange]\n",
                    argv[0]);
            return 2;
        }
    } else if (argc > 2) {
        fprintf(stderr, "Usage: %s [--expect-teamid-missing|--expect-identity-mismatch|--expect-identity-erange]\n",
                argv[0]);
        return 2;
    }
    test_release_csops_rejection(mode);
    printf("PASS: release csops rejection verified (%s)\n", label);
    return 0;
#else
    const char *bundle_path = NULL;
    for (int i = 1; i < argc; i++) {
        if (strcmp(argv[i], "--bundle") == 0 && i + 1 < argc) {
            bundle_path = argv[++i];
        } else {
            fprintf(stderr, "Usage: %s [--bundle /path/to/RDXMicrophone*.driver]\n", argv[0]);
            return 2;
        }
    }

    test_ringbuf_wraparound_and_overrun();
    test_ringbuf_disarm_and_underrun_5ms_ramp();
    test_ringbuf_reset_and_spsc_concurrency();
    test_clock_monotonic_and_zero_drift();
    test_clock_concurrent_waitfree_snapshots();
    test_plugin_topology_box_and_hidden_sink_properties();
    test_client_authorization_and_single_feeder_exclusivity();
    test_unauthorized_client_slot_dos_and_lease_squat();
    test_end_to_end_audio_and_sigkill_crash_cleanup();

    if (bundle_path != NULL) {
        test_cfplugin_bundle_load(bundle_path);
        printf("PASS: CFPlugIn bundle load verified (%s)\n", bundle_path);
    }

    /* Drain any trailing async notifications from the final test before process exit. */
    AudioServerPlugInDriverRef drv = create_initialized_driver();
    (void)drv;

    printf("PASS: all virtmic unit & HAL plugin tests succeeded\n");
    return 0;
#endif
}
