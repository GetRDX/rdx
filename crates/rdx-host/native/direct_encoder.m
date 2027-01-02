#import "direct_encoder.h"
#import "direct_encoder_private.h"
#include "capture_level.h"
#import <Foundation/Foundation.h>
#import <CoreMedia/CoreMedia.h>
#import <VideoToolbox/VideoToolbox.h>
#include <mach/mach_time.h>
#include <os/lock.h>
#include <stdatomic.h>
#include <string.h>

/* docs/direct.md §8.1-§8.5, §8.7. Threads: submit, kick and the lifecycle calls may come from any thread. The
   newest buffer lives in a slot under a lock so a capture never waits for the encoder; everything else (the
   VideoToolbox session, the frame in flight, the callbacks) belongs to the encoder's serial queue. VideoToolbox
   outputs hop onto that queue, so every callback runs there, one at a time. */

enum {
    RDX_DE_STALL_US = 500000,        /* ENCODER_STALL, §8.7 */
    RDX_DE_BUCKET_US = 250,
    RDX_DE_BUCKETS = 1024,           /* 256 ms; the last bucket holds everything longer */
    RDX_DE_MAX_DIMENSION = 8192,
    RDX_DE_MIN_BITRATE = 100000,
    RDX_DE_MAX_BITRATE = 200000000,  /* BITRATE_CEILING_MAX_ENCODER */
    RDX_DE_MAX_QP = 51,
    RDX_DE_MAX_FPS = 240,            /* the wire's highest max_fps: the highest hint and cap */
    RDX_DE_CAP_LATE_US = 2000,
    RDX_DE_NAL_LENGTH_BYTES = 4,
    RDX_DE_PROBE_SIZE = 256,
    RDX_DE_COMPANION_WIDTH = 640,    /* the smallest size the effect was measured with */
    RDX_DE_COMPANION_HEIGHT = 400,
    /* Choose CABAC when opening an H.264 session at constrained bitrates (<= 8 Mbps) for ~10-15%
       better compression, and CAVLC above 8 Mbps on fast LAN; never tear down an active session
       mid-congestion just because bitrate crossed the threshold. */
    RDX_DE_CABAC_THRESHOLD_BPS = 8000000,
    RDX_DE_LTR_SLOTS = 8,
};
typedef struct {
    int64_t capture_us;
    int64_t token;
    BOOL valid;
    BOOL aliased;
} rdx_de_ltr_slot;
/* Key frames only on request: VideoToolbox's default session otherwise adds one about every 2 s. */
static const int32_t kRdxKeyFrameIntervalFrames = INT32_MAX;
static const double kRdxKeyFrameIntervalSeconds = 1e9;

static int64_t rdx_de_now_us(void) {
    static mach_timebase_info_data_t timebase;
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        mach_timebase_info(&timebase);
    });
    return (int64_t)((__uint128_t)mach_absolute_time() * timebase.numer / timebase.denom / 1000);
}

static void *const kRdxEncoderQueueKey = (void *)&kRdxEncoderQueueKey;

@interface RDXDirectEncoder : NSObject {
@public
    dispatch_queue_t _queue;
    rdx_direct_encoder_output _output;
    rdx_direct_encoder_failure _failure;
    rdx_direct_encoder_admission _admission;
    void *_context;
    BOOL _lowLatency;
    BOOL _wantsCompanion, _wantsCavlc;

    /* The newest capture buffer, retained, and whether it still waits for an encode. */
    os_unfair_lock _slotLock;
    CVPixelBufferRef _newest;
    int64_t _newestCaptureUs;
    BOOL _hasPending;
    /* The pending buffer waits for the frame-rate cap's interval, not for a busy encoder. */
    BOOL _capHolding;
    /* The pending buffer waits for the closed admission gate (the pace), not for a busy encoder: the gate refused
       it, and no encode has started since. */
    BOOL _gateHolding;

    atomic_bool _running;
    atomic_bool _pumpScheduled;
    atomic_bool _stallInjected;
    atomic_bool _destroyedAtomic;

    /* Queue-owned. */
    BOOL _destroyed;
    rdx_direct_encoder_config _wanted;
    rdx_direct_encoder_config _applied;
    VTCompressionSessionRef _session;
    /* The idle companion (RDX_DIRECT_ENCODER_COMPANION): non-NULL only while _session is, and at most one. */
    VTCompressionSessionRef _companion;
    /* The codec of the sessions opened from now on, and of the open one. */
    uint32_t _codec, _sessionCodec;
    size_t _sessionWidth, _sessionHeight;
    uint32_t _sessionMaxQp;
    BOOL _cavlcRefused;
    /* VideoToolbox LTR / RPI state (queue-owned; clean IDR fallback when unsupported). */
    BOOL _ltrEnabled;
    BOOL _hasAckedLtrToken;
    int64_t _ackedLtrToken;
    BOOL _ltrHasMaxCaptureUs;
    int64_t _ltrMaxCaptureUs;
    rdx_de_ltr_slot _ltrSlots[RDX_DE_LTR_SLOTS];
    size_t _ltrNext;
    BOOL _forceKey;
    BOOL _inFlight;
    BOOL _inFlightForcedKey;
    BOOL _inFlightLtrRecovery;
    BOOL _inFlightInvalidated;
    uint64_t _generation;
    int64_t _inFlightStartUs, _inFlightCaptureUs, _lastPtsUs;
    uint32_t _inFlightWidth, _inFlightHeight, _inFlightCodec;
    dispatch_source_t _watchdog;
    /* The frame-rate cap: 0 for none. The next encode may start at _capNextUs (0 until an encode under the cap
       started), and _capTimer pumps once the interval ended with a capture held. _levelIntervalUs is the session
       size's own interval under H.264 level 6.2 (capture_level.h), 0 when it fits at RDX_DE_MAX_FPS. */
    int64_t _capIntervalUs, _levelIntervalUs, _capNextUs, _lastStartUs;
    dispatch_source_t _capTimer;

#if !RDX_RELEASE_HOST
    atomic_bool _holdOutputs;
    os_unfair_lock _heldLock;
    NSMutableArray *_held;
    BOOL _useNominalPts;
#endif

    _Atomic uint64_t _submitted, _encoded, _keyFrames, _replacedPending, _refreshes, _failures, _sessions,
        _gateClosed, _stalls, _dropped;
    _Atomic uint64_t _buckets[RDX_DE_BUCKETS];
    _Atomic uint32_t _maxEncodeUs, _hadCompanion, _hadCavlc, _lastNv12, _lastCodec;
}
@end

@implementation RDXDirectEncoder
@end

static void rdx_de_count(_Atomic uint64_t *counter) { atomic_fetch_add_explicit(counter, 1, memory_order_relaxed); }

static uint64_t rdx_de_read(_Atomic uint64_t *counter) {
    return atomic_load_explicit(counter, memory_order_relaxed);
}

static void rdx_de_record_encode(RDXDirectEncoder *e, int64_t elapsed_us) {
    if (elapsed_us < 0) elapsed_us = 0;
    uint32_t micros = elapsed_us > UINT32_MAX ? UINT32_MAX : (uint32_t)elapsed_us;
    uint32_t bucket = micros / RDX_DE_BUCKET_US;
    if (bucket >= RDX_DE_BUCKETS) bucket = RDX_DE_BUCKETS - 1;
    rdx_de_count(&e->_buckets[bucket]);
    uint32_t max = atomic_load_explicit(&e->_maxEncodeUs, memory_order_relaxed);
    while (micros > max && !atomic_compare_exchange_weak_explicit(&e->_maxEncodeUs, &max, micros,
        memory_order_relaxed, memory_order_relaxed)) {}
}

/* A percentile as its bucket's upper edge, capped at the exact maximum. */
static uint32_t rdx_de_percentile(const uint64_t *buckets, uint64_t count, uint32_t max, uint64_t percent) {
    uint64_t rank = (count * percent + 99) / 100, seen = 0;
    for (uint32_t bucket = 0; bucket < RDX_DE_BUCKETS - 1; bucket++) {
        seen += buckets[bucket];
        if (seen >= rank) {
            uint32_t edge = (bucket + 1) * RDX_DE_BUCKET_US;
            return edge < max ? edge : max;
        }
    }
    return max;
}

/* Runs a block on the encoder's queue and waits, or inline when already there (a callback calling back in). */
static void rdx_de_sync(RDXDirectEncoder *e, dispatch_block_t block) {
    if (dispatch_get_specific(kRdxEncoderQueueKey) == (__bridge void *)e) block();
    else dispatch_sync(e->_queue, block);
}

static void rdx_de_async(RDXDirectEncoder *e, dispatch_block_t block) {
    if (dispatch_get_specific(kRdxEncoderQueueKey) == (__bridge void *)e) block();
    else dispatch_async(e->_queue, block);
}

static BOOL rdx_de_config_valid(const rdx_direct_encoder_config *config) {
    return config->bitrate_bps >= RDX_DE_MIN_BITRATE && config->bitrate_bps <= RDX_DE_MAX_BITRATE &&
        config->expected_fps >= 1 && config->expected_fps <= RDX_DE_MAX_FPS && config->max_qp <= RDX_DE_MAX_QP &&
        (config->flags & ~(uint32_t)(RDX_DIRECT_ENCODER_LOW_LATENCY_RC | RDX_DIRECT_ENCODER_COMPANION |
            RDX_DIRECT_ENCODER_CAVLC)) == 0;
}

static BOOL rdx_de_codec_known(uint32_t codec) {
    /* Wire id 4 is reserved and refused as unknown. */
    return codec == RDX_DIRECT_ENCODER_CODEC_H264 ||
        codec == RDX_DIRECT_ENCODER_CODEC_HEVC ||
        codec == RDX_DIRECT_ENCODER_CODEC_HEVC_444;
}

static BOOL rdx_de_is_hevc(uint32_t codec) {
    return codec == RDX_DIRECT_ENCODER_CODEC_HEVC || codec == RDX_DIRECT_ENCODER_CODEC_HEVC_444;
}

static uint32_t rdx_de_codec_bit(uint32_t codec) { return 1u << (codec - 1); }

static CMVideoCodecType rdx_de_codec_type(uint32_t codec) {
    return rdx_de_is_hevc(codec) ? kCMVideoCodecType_HEVC : kCMVideoCodecType_H264;
}

static CFStringRef rdx_de_profile_level(uint32_t codec) {
    if (codec == RDX_DIRECT_ENCODER_CODEC_HEVC_444) {
        /* Matches VideoToolbox's kVTProfileLevel_HEVC_Main444_AutoLevel across SDK targets;
           hardware support is gated by VTCompressionSessionPrepareToEncodeFrames in the probe. */
        return CFSTR("HEVC_Main444_AutoLevel");
    }
    if (codec == RDX_DIRECT_ENCODER_CODEC_HEVC) return kVTProfileLevel_HEVC_Main_AutoLevel;
    return kVTProfileLevel_H264_High_AutoLevel;
}

static BOOL rdx_de_same_rate(rdx_direct_encoder_config left, rdx_direct_encoder_config right) {
    return left.bitrate_bps == right.bitrate_bps && left.expected_fps == right.expected_fps &&
        left.max_qp == right.max_qp;
}

/* The capture formats the encoder takes (docs/direct.md §8.1): BGRA, and 420v from a session without a WebRTC peer,
   which VideoToolbox encodes without a conversion of its own. */
static BOOL rdx_de_is_bgra(CVPixelBufferRef pixels) {
    return CVPixelBufferGetPixelFormatType(pixels) == kCVPixelFormatType_32BGRA && !CVPixelBufferIsPlanar(pixels);
}

static BOOL rdx_de_is_nv12(CVPixelBufferRef pixels) {
    return CVPixelBufferGetPixelFormatType(pixels) == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange &&
        CVPixelBufferIsPlanar(pixels) && CVPixelBufferGetPlaneCount(pixels) == 2;
}

/* Key frames carry no NotSync attachment. */
static BOOL rdx_de_is_key(CMSampleBufferRef sample) {
    CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sample, false);
    if (!attachments || CFArrayGetCount(attachments) == 0) return YES;
    CFDictionaryRef first = CFArrayGetValueAtIndex(attachments, 0);
    if (!first) return YES;
    return CFDictionaryGetValue(first, kCMSampleAttachmentKey_NotSync) != kCFBooleanTrue;
}

/* A parameter set of the format description, as CMVideoFormatDescriptionGetH264ParameterSetAtIndex and its HEVC
   counterpart give it: the sets of an H.264 description are SPS and PPS, those of an HEVC one VPS, SPS and PPS. */
static OSStatus rdx_de_parameter_set(CMFormatDescriptionRef format, BOOL hevc, size_t index, const uint8_t **set,
    size_t *size, size_t *count, int *headerLength) {
    if (hevc) return CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(format, index, set, size, count, headerLength);
    return CMVideoFormatDescriptionGetH264ParameterSetAtIndex(format, index, set, size, count, headerLength);
}

/* One Annex-B access unit: the parameter sets first on key frames, then the sample's NAL units with their 4-byte
   lengths replaced by start codes in place. The sample's bytes are copied once. */
static NSData *rdx_de_annex_b(CMSampleBufferRef sample, BOOL key) {
    CMBlockBufferRef block = CMSampleBufferGetDataBuffer(sample);
    CMFormatDescriptionRef format = CMSampleBufferGetFormatDescription(sample);
    if (!block || !format) return nil;
    const BOOL hevc = CMFormatDescriptionGetMediaSubType(format) == kCMVideoCodecType_HEVC;
    size_t length = CMBlockBufferGetDataLength(block), setCount = 0;
    int headerLength = 0;
    if (length == 0 || rdx_de_parameter_set(format, hevc, 0, NULL, NULL, &setCount, &headerLength) != noErr ||
        headerLength != RDX_DE_NAL_LENGTH_BYTES) return nil;
    static const uint8_t startCode[RDX_DE_NAL_LENGTH_BYTES] = {0, 0, 0, 1};
    size_t prefix = 0;
    for (size_t index = 0; key && index < setCount; index++) {
        size_t size = 0;
        if (rdx_de_parameter_set(format, hevc, index, NULL, &size, NULL, NULL) != noErr) return nil;
        prefix += sizeof(startCode) + size;
    }
    uint8_t *bytes = malloc(prefix + length);
    if (!bytes) return nil;
    size_t at = 0;
    for (size_t index = 0; key && index < setCount; index++) {
        const uint8_t *set = NULL;
        size_t size = 0;
        rdx_de_parameter_set(format, hevc, index, &set, &size, NULL, NULL);
        memcpy(bytes + at, startCode, sizeof(startCode));
        memcpy(bytes + at + sizeof(startCode), set, size);
        at += sizeof(startCode) + size;
    }
    BOOL valid = CMBlockBufferCopyDataBytes(block, 0, length, bytes + prefix) == kCMBlockBufferNoErr;
    for (at = prefix; valid && at < prefix + length;) {
        uint32_t unitLength;
        valid = prefix + length - at >= sizeof(unitLength);
        if (!valid) break;
        memcpy(&unitLength, bytes + at, sizeof(unitLength));
        unitLength = CFSwapInt32BigToHost(unitLength);
        valid = unitLength > 0 && unitLength <= prefix + length - at - sizeof(unitLength);
        memcpy(bytes + at, startCode, sizeof(startCode));
        at += sizeof(unitLength) + unitLength;
    }
    if (!valid) {
        free(bytes);
        return nil;
    }
    return [NSData dataWithBytesNoCopy:bytes length:prefix + length freeWhenDone:YES];
}

/* Nobody waits for the companion's one frame, so there is no output to wait for here either: invalidating ends
   it. Every path that closes the encoding session comes through rdx_de_close_session, which closes this first. */
static void rdx_de_close_companion(RDXDirectEncoder *e) {
    if (!e->_companion) return;
    VTCompressionSessionInvalidate(e->_companion);
    CFRelease(e->_companion);
    e->_companion = NULL;
}

/* Gives a new companion its one frame, a blank one whose output nobody reads: a session that was only prepared
   and never encoded showed no effect (docs/direct.md §8.1). */
static OSStatus rdx_de_start_companion(VTCompressionSessionRef companion) {
    NSDictionary *attributes = @{(id)kCVPixelBufferIOSurfacePropertiesKey: @{}};
    CVPixelBufferRef blank = NULL;
    if (CVPixelBufferCreate(kCFAllocatorDefault, RDX_DE_COMPANION_WIDTH, RDX_DE_COMPANION_HEIGHT,
            kCVPixelFormatType_32BGRA, (__bridge CFDictionaryRef)attributes, &blank) != kCVReturnSuccess || !blank)
        return kVTAllocationFailedErr;
    OSStatus status = VTCompressionSessionPrepareToEncodeFrames(companion);
    if (status == noErr)
        status = VTCompressionSessionEncodeFrameWithOutputHandler(companion, blank, CMTimeMake(0, 1),
            kCMTimeInvalid, NULL, NULL, ^(__unused OSStatus encoded, __unused VTEncodeInfoFlags flags,
                __unused CMSampleBufferRef sample) {});
    CVPixelBufferRelease(blank);
    return status;
}

/* Opens the companion beside an encoding session that has just opened: one small hardware H.264 session with
   default rate control that encodes one blank frame and then stays idle. On the hardware and OS this was measured
   on (docs/direct.md §8.1), the low-latency session encodes markedly faster while such a session exists in the
   process. Nothing documented promises that, so a companion that cannot be opened is no failure: the encoder runs
   without one, and its stats say so. */
static void rdx_de_open_companion(RDXDirectEncoder *e, CMVideoCodecType codecType) {
    if (!e->_wantsCompanion || e->_companion) return;
    NSDictionary *specification = @{(id)kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder: @YES};
    VTCompressionSessionRef companion = NULL;
    /* No output callback: the one frame is encoded with a handler of its own. */
    if (VTCompressionSessionCreate(kCFAllocatorDefault, RDX_DE_COMPANION_WIDTH, RDX_DE_COMPANION_HEIGHT, codecType,
            (__bridge CFDictionaryRef)specification, NULL, kCFAllocatorDefault, NULL, NULL, &companion) != noErr ||
        !companion) return;
    if (rdx_de_start_companion(companion) != noErr) {
        VTCompressionSessionInvalidate(companion);
        CFRelease(companion);
        return;
    }
    e->_companion = companion;
}

static void rdx_de_clear_ltr_slots(RDXDirectEncoder *e) {
    e->_hasAckedLtrToken = NO;
    e->_ackedLtrToken = 0;
    e->_ltrHasMaxCaptureUs = NO;
    e->_ltrMaxCaptureUs = 0;
    memset(e->_ltrSlots, 0, sizeof(e->_ltrSlots));
    e->_ltrNext = 0;
}

static void rdx_de_reset_ltr(RDXDirectEncoder *e) {
    e->_ltrEnabled = NO;
    rdx_de_clear_ltr_slots(e);
}

/* Keep CAVLC on fast LAN (> 8 Mbps) when opening an H.264 session, and pick CABAC when initial or
   reopen bitrate is constrained (<= 8 Mbps). If hardware refuses CAVLC once, stay stably on CABAC. */
static BOOL rdx_de_wants_cavlc(RDXDirectEncoder *e, uint32_t codec, uint32_t bitrate_bps) {
    if (!e->_wantsCavlc || e->_cavlcRefused || rdx_de_is_hevc(codec)) return NO;
    return bitrate_bps > RDX_DE_CABAC_THRESHOLD_BPS;
}

static void rdx_de_close_session(RDXDirectEncoder *e, BOOL waitForOutput) {
    rdx_de_close_companion(e);
    rdx_de_reset_ltr(e);
    if (!e->_session) return;
    if (waitForOutput) VTCompressionSessionCompleteFrames(e->_session, kCMTimeInvalid);
    VTCompressionSessionInvalidate(e->_session);
    CFRelease(e->_session);
    e->_session = NULL;
}

/* Forgets the frame in flight; its output, if it still comes, is discarded. */
static void rdx_de_abandon_in_flight(RDXDirectEncoder *e) {
    e->_inFlight = NO;
    e->_inFlightInvalidated = NO;
    e->_generation++;
    dispatch_source_set_timer(e->_watchdog, DISPATCH_TIME_FOREVER, DISPATCH_TIME_FOREVER, 0);
}

static void rdx_de_set_pending(RDXDirectEncoder *e, BOOL pending) {
    os_unfair_lock_lock(&e->_slotLock);
    e->_hasPending = pending && e->_newest;
    e->_capHolding = NO;
    e->_gateHolding = NO;
    os_unfair_lock_unlock(&e->_slotLock);
}

/* The shortest interval between encode starts: the frame-rate cap's, or the session size's under the level when
   that is longer, so a picture too large for the level at the cap keeps its size and loses rate. 0 for none. */
static int64_t rdx_de_cap_interval(RDXDirectEncoder *e) {
    return e->_capIntervalUs > e->_levelIntervalUs ? e->_capIntervalUs : e->_levelIntervalUs;
}

/* The level's interval for a session of width x height: 0 when it fits at RDX_DE_MAX_FPS. */
static int64_t rdx_de_level_interval_us(size_t width, size_t height) {
    uint32_t fps = rdx_capture_level_fps((uint32_t)width, (uint32_t)height, RDX_DE_MAX_FPS);
    return fps < RDX_DE_MAX_FPS ? (1000000 + fps - 1) / fps : 0;
}

/* When the frame-rate cap lets the next encode start: on a grid one interval apart, so encodes average at most the
   cap however late each one starts, and never sooner than half an interval after the last start. */
static int64_t rdx_de_cap_due(RDXDirectEncoder *e) {
    return e->_capNextUs ? e->_capNextUs : e->_lastStartUs + rdx_de_cap_interval(e);
}

/* How long the cap holds an encode that is not a key or LTR recovery frame; 0 or less when it may start now. */
static int64_t rdx_de_cap_wait(RDXDirectEncoder *e) {
    if (!rdx_de_cap_interval(e) || e->_forceKey || e->_hasAckedLtrToken) return 0;
    return rdx_de_cap_due(e) - rdx_de_now_us();
}

static void rdx_de_cap_started(RDXDirectEncoder *e, int64_t start_us) {
    int64_t interval_us = rdx_de_cap_interval(e);
    if (interval_us) {
        int64_t grid = rdx_de_cap_due(e) + interval_us, floor = start_us + interval_us / 2;
        e->_capNextUs = grid > floor ? grid : floor;
    }
    e->_lastStartUs = start_us;
}

/* Pumps once the cap's interval has ended. A little after it, so a capture that arrives on the interval's edge is
   encoded itself rather than the older one held before it. */
static void rdx_de_arm_cap_timer(RDXDirectEncoder *e, int64_t wait_us) {
    int64_t interval_us = rdx_de_cap_interval(e);
    int64_t late_us = interval_us / 4 < RDX_DE_CAP_LATE_US ? interval_us / 4 : RDX_DE_CAP_LATE_US;
    dispatch_source_set_timer(e->_capTimer, dispatch_time(DISPATCH_TIME_NOW, (wait_us + late_us) * NSEC_PER_USEC),
        DISPATCH_TIME_FOREVER, 0);
}

/* Stops running and reports status; set_running(1) starts again. */
static void rdx_de_fail(RDXDirectEncoder *e, int32_t status) {
    rdx_de_count(&e->_failures);
    atomic_store(&e->_running, false);
    rdx_de_abandon_in_flight(e);
    rdx_de_close_session(e, NO);
    rdx_de_set_pending(e, NO);
    e->_failure(e->_context, status);
}

/* The hint is the caller's, held to the rate H.264 level 6.2 allows for H.264 sessions (§8.1), so AutoLevel
   names a level that the encodes keep. HEVC Main AutoLevel is not bound by H.264 level 6.2 caps. */
static OSStatus rdx_de_apply_rate(RDXDirectEncoder *e, VTCompressionSessionRef session, uint32_t codec,
    size_t width, size_t height) {
    rdx_direct_encoder_config rate = e->_wanted;
    BOOL hevc = rdx_de_is_hevc(codec);
    uint32_t fps = hevc ? rate.expected_fps
                        : rdx_capture_level_fps((uint32_t)width, (uint32_t)height, rate.expected_fps);
    OSStatus status = VTSessionSetProperty(session, kVTCompressionPropertyKey_AverageBitRate,
        (__bridge CFTypeRef)@(rate.bitrate_bps));
    if (status == noErr)
        status = VTSessionSetProperty(session, kVTCompressionPropertyKey_ExpectedFrameRate,
            (__bridge CFTypeRef)@(fps));
    if (status == noErr)
        status = VTSessionSetProperty(session, kVTCompressionPropertyKey_MaxAllowedFrameQP,
            (__bridge CFTypeRef)@(rate.max_qp ? rate.max_qp : RDX_DE_MAX_QP));
    if (status != noErr) return status;
    /* Where supported: tighten VBV peak burst to 1.25x target over a 0.2 s window (8 KiB floor)
       so keyframes and scene cuts do not build multi-hundred-millisecond bursts on poor links. */
    uint64_t window_bytes = (uint64_t)rate.bitrate_bps / 32;
    if (window_bytes < 8192) window_bytes = 8192;
    NSArray *limits = @[@(window_bytes), @(0.2)];
    (void)VTSessionSetProperty(session, kVTCompressionPropertyKey_DataRateLimits, (__bridge CFTypeRef)limits);
    e->_applied = rate;
    return noErr;
}

static void rdx_de_vt_output(RDXDirectEncoder *e, uint64_t generation, OSStatus status, VTEncodeInfoFlags flags,
    CMSampleBufferRef sample);

static OSStatus rdx_de_open_session(RDXDirectEncoder *e, size_t width, size_t height) {
    NSMutableDictionary *specification = [@{
        (id)kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder: @YES,
    } mutableCopy];
    /* Under low-latency rate control UsingHardwareAcceleratedVideoEncoder does not read true although creation
       required hardware, so it is not checked. */
    if (e->_lowLatency) specification[(id)kVTVideoEncoderSpecification_EnableLowLatencyRateControl] = @YES;
    VTCompressionSessionRef session = NULL;
    const uint32_t codec = e->_codec;
    const BOOL hevc = rdx_de_is_hevc(codec);
    const BOOL hevc444 = codec == RDX_DIRECT_ENCODER_CODEC_HEVC_444;
    NSDictionary *sourceAttributes = hevc444
        ? @{(id)kCVPixelBufferPixelFormatTypeKey: @(kCVPixelFormatType_32BGRA)}
        : nil;
    /* Pass NULL for outputCallback so every encode uses VTCompressionSessionEncodeFrameWithOutputHandler,
       which retains `e` across the callback's lifetime and prevents UAF if the session is invalidated or
       the encoder is destroyed while VideoToolbox finishes a frame on its callback thread. */
    OSStatus status = VTCompressionSessionCreate(kCFAllocatorDefault, (int32_t)width, (int32_t)height,
        rdx_de_codec_type(codec), (__bridge CFDictionaryRef)specification,
        (__bridge CFDictionaryRef)sourceAttributes, kCFAllocatorDefault,
        NULL, NULL, &session);
    if (status != noErr) return status;
    /* ScreenCaptureKit delivers sRGB: BT.709 primaries and matrix with the sRGB transfer function describe it
       exactly, so VideoToolbox converts no transfer curve and the VUI carries the content's colour. HEVC is Main
       (4:2:0, 8 bits) or Main 4:4:4 (8 bits, BGRA capture). */
    struct { CFStringRef key; CFTypeRef value; } properties[] = {
        {kVTCompressionPropertyKey_ProfileLevel, rdx_de_profile_level(codec)},
        {kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse},
        {kVTCompressionPropertyKey_RealTime, kCFBooleanFalse},
        {kVTCompressionPropertyKey_MaxKeyFrameInterval, (__bridge CFTypeRef)@(kRdxKeyFrameIntervalFrames)},
        {kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, (__bridge CFTypeRef)@(kRdxKeyFrameIntervalSeconds)},
        {kVTCompressionPropertyKey_ColorPrimaries, kCVImageBufferColorPrimaries_ITU_R_709_2},
        {kVTCompressionPropertyKey_TransferFunction, kCVImageBufferTransferFunction_sRGB},
        {kVTCompressionPropertyKey_YCbCrMatrix, kCVImageBufferYCbCrMatrix_ITU_R_709_2},
    };
    for (size_t index = 0; status == noErr && index < sizeof(properties) / sizeof(properties[0]); index++)
        status = VTSessionSetProperty(session, properties[index].key, properties[index].value);
    /* Best effort: keep CAVLC on fast LAN (> 8 Mbps), switch H.264 to CABAC under low-bitrate /
       cellular constraints (<= 8 Mbps). HEVC has only CABAC. */
    const BOOL wantsCavlc = rdx_de_wants_cavlc(e, codec, e->_wanted.bitrate_bps);
    BOOL cavlc = NO;
    if (status == noErr && !hevc) {
        if (wantsCavlc) {
            cavlc = VTSessionSetProperty(session, kVTCompressionPropertyKey_H264EntropyMode,
                kVTH264EntropyMode_CAVLC) == noErr;
            if (!cavlc) e->_cavlcRefused = YES;
        } else {
            (void)VTSessionSetProperty(session, kVTCompressionPropertyKey_H264EntropyMode,
                kVTH264EntropyMode_CABAC);
        }
    }
    /* Best-effort VideoToolbox LTR / RPI support (Apple Silicon); cleanly falls back to IDR when
       unsupported by hardware or macOS version. */
    rdx_de_reset_ltr(e);
    const BOOL ltrEnabled = status == noErr &&
        VTSessionSetProperty(session, kVTCompressionPropertyKey_EnableLTR, kCFBooleanTrue) == noErr;
    if (status == noErr) status = rdx_de_apply_rate(e, session, codec, width, height);
    if (status == noErr) status = VTCompressionSessionPrepareToEncodeFrames(session);
    if (status != noErr) {
        VTCompressionSessionInvalidate(session);
        CFRelease(session);
        return status;
    }
    e->_session = session;
    e->_sessionCodec = codec;
    e->_sessionWidth = width;
    e->_sessionHeight = height;
    e->_levelIntervalUs = hevc ? 0 : rdx_de_level_interval_us(width, height);
    e->_sessionMaxQp = e->_applied.max_qp;
    e->_ltrEnabled = ltrEnabled;
    rdx_de_count(&e->_sessions);
    rdx_de_open_companion(e, rdx_de_codec_type(codec));
    atomic_store_explicit(&e->_hadCompanion, e->_companion != NULL, memory_order_relaxed);
    atomic_store_explicit(&e->_hadCavlc, cavlc, memory_order_relaxed);
    atomic_store_explicit(&e->_lastCodec, codec, memory_order_relaxed);
    return noErr;
}

static void rdx_de_watchdog_fired(RDXDirectEncoder *e) {
    if (e->_destroyed || !e->_inFlight) return;
    int64_t remaining_us = RDX_DE_STALL_US - (rdx_de_now_us() - e->_inFlightStartUs);
    if (remaining_us > 0) {
        dispatch_source_set_timer(e->_watchdog, dispatch_time(DISPATCH_TIME_NOW, remaining_us * NSEC_PER_USEC),
            DISPATCH_TIME_FOREVER, 0);
        return;
    }
    rdx_de_count(&e->_stalls);
    rdx_de_fail(e, RDX_DIRECT_ENCODER_STATUS_STALLED);
}

/* Starts encoding a buffer; the caller checked that nothing is in flight and the gate is open. A refresh
   re-encodes the retained capture, which the viewer already has: it waits for the cap like a capture but spends
   none of its interval, so a change that arrives right after an idle refresh is encoded at once, not half an
   interval later. A forced key frame, a new session's first frame included, is not such a refresh: the cap never
   holds it, but it spends the interval like a capture. Refreshes come only 100 ms or more after the last capture,
   so encodes still average at most the cap (docs/direct.md §8.3). */
static void rdx_de_pump(RDXDirectEncoder *e);
static void rdx_de_finish(RDXDirectEncoder *e, uint64_t generation, OSStatus status, NSData *unit, BOOL key,
    int64_t encoded_us, BOOL hasLtrToken, int64_t ltrToken);

static uint32_t rdx_de_encode(RDXDirectEncoder *e, CVPixelBufferRef buffer, int64_t capture_us, BOOL refresh) {
    /* HEVC 4:4:4 requires full-chroma BGRA pixels (never 420v): skip any stale 420v capture while
       capture reconfigures to BGRA, without failing the encoder. */
    if (e->_codec == RDX_DIRECT_ENCODER_CODEC_HEVC_444 && !rdx_de_is_bgra(buffer)) {
        return RDX_DIRECT_ENCODER_BUSY;
    }
    size_t width = CVPixelBufferGetWidth(buffer), height = CVPixelBufferGetHeight(buffer);
    BOOL resized = e->_session && (width != e->_sessionWidth || height != e->_sessionHeight);
    /* A new codec is a new session, whose first output is a key frame of that codec. */
    BOOL recoded = e->_session && e->_sessionCodec != e->_codec;
    /* The default session ignores MaxAllowedFrameQP changes mid-session, so a new cap takes effect by opening a
       new session at the next key frame. Do not tear down an active H.264 session mid-congestion for CAVLC/CABAC:
       entropy mode is chosen cleanly when a session opens. */
    BOOL qpChangeAtKey = e->_session && !e->_lowLatency && e->_forceKey && e->_wanted.max_qp != e->_sessionMaxQp;
    if (resized || recoded || qpChangeAtKey) rdx_de_close_session(e, NO);
    OSStatus status = noErr;
    if (!e->_session) {
        status = rdx_de_open_session(e, width, height);
        e->_forceKey = YES;
    } else if (!rdx_de_same_rate(e->_wanted, e->_applied)) {
        status = rdx_de_apply_rate(e, e->_session, e->_sessionCodec, e->_sessionWidth, e->_sessionHeight);
    }
    if (status != noErr) {
        rdx_de_fail(e, status);
        return RDX_DIRECT_ENCODER_FAILED;
    }
    BOOL forced = e->_forceKey;
    e->_forceKey = NO;
    e->_inFlight = YES;
    e->_inFlightForcedKey = forced;
    e->_inFlightLtrRecovery = NO;
    e->_inFlightInvalidated = NO;
    e->_inFlightStartUs = rdx_de_now_us();
    if (!refresh || forced) rdx_de_cap_started(e, e->_inFlightStartUs);
    e->_inFlightCaptureUs = capture_us;
    e->_inFlightWidth = (uint32_t)width;
    e->_inFlightHeight = (uint32_t)height;
    e->_inFlightCodec = e->_sessionCodec;
    atomic_store_explicit(&e->_lastNv12, rdx_de_is_nv12(buffer), memory_order_relaxed);
    uint64_t generation = ++e->_generation;
    dispatch_source_set_timer(e->_watchdog, dispatch_time(DISPATCH_TIME_NOW, (int64_t)RDX_DE_STALL_US * NSEC_PER_USEC),
        DISPATCH_TIME_FOREVER, 0);
    /* Refreshes re-encode the same capture, so presentation times come from the clock, strictly increasing. */
    int64_t pts = e->_inFlightStartUs > e->_lastPtsUs ? e->_inFlightStartUs : e->_lastPtsUs + 1;
#if !RDX_RELEASE_HOST
    if (e->_useNominalPts && e->_lastPtsUs) {
        int64_t intervalUs = (1000000 + e->_applied.expected_fps / 2) / e->_applied.expected_fps;
        if (__builtin_add_overflow(e->_lastPtsUs, intervalUs, &pts)) {
            rdx_de_fail(e, kVTVideoEncoderMalfunctionErr);
            return RDX_DIRECT_ENCODER_FAILED;
        }
    }
#endif
    e->_lastPtsUs = pts;
    NSMutableDictionary *options = nil;
    BOOL usedLtrOptions = NO;
    if (forced) {
        options = [@{(id)kVTEncodeFrameOptionKey_ForceKeyFrame: @YES} mutableCopy];
        rdx_de_clear_ltr_slots(e);
    } else if (e->_ltrEnabled && e->_hasAckedLtrToken) {
        /* Pass AcknowledgedLTRTokens + ForceLTRRefresh only when recovering from viewer-reported
           loss against a viewer-acknowledged LTR token; never pass ForceLTRRefresh on healthy
           frames (it discards short-term P-frame prediction or forces an IDR if unacknowledged). */
        options = [@{
            (id)kVTEncodeFrameOptionKey_AcknowledgedLTRTokens: @[@(e->_ackedLtrToken)],
            (id)kVTEncodeFrameOptionKey_ForceLTRRefresh: @YES,
        } mutableCopy];
        e->_hasAckedLtrToken = NO;
        e->_inFlightLtrRecovery = YES;
        usedLtrOptions = YES;
    }
    status = VTCompressionSessionEncodeFrameWithOutputHandler(e->_session, buffer, CMTimeMake(pts, 1000000),
        kCMTimeInvalid, (__bridge CFDictionaryRef)options, NULL,
        ^(OSStatus outputStatus, VTEncodeInfoFlags outputFlags, CMSampleBufferRef sample) {
            rdx_de_vt_output(e, generation, outputStatus, outputFlags, sample);
        });
    if (status != noErr && usedLtrOptions) {
        /* Hardware or OS rejected LTR frame options: disable LTR and fall back cleanly to IDR. */
        rdx_de_reset_ltr(e);
        e->_inFlightForcedKey = YES;
        e->_inFlightLtrRecovery = NO;
        uint64_t fallbackGeneration = ++e->_generation;
        NSDictionary *fallback = @{(id)kVTEncodeFrameOptionKey_ForceKeyFrame: @YES};
        status = VTCompressionSessionEncodeFrameWithOutputHandler(e->_session, buffer, CMTimeMake(pts, 1000000),
            kCMTimeInvalid, (__bridge CFDictionaryRef)fallback, NULL,
            ^(OSStatus outputStatus, VTEncodeInfoFlags outputFlags, CMSampleBufferRef sample) {
                rdx_de_vt_output(e, fallbackGeneration, outputStatus, outputFlags, sample);
            });
    }
    if (status != noErr) {
        rdx_de_fail(e, status);
        return RDX_DIRECT_ENCODER_FAILED;
    }
    return RDX_DIRECT_ENCODER_OK;
}

/* Starts an encode of the pending buffer when running, idle and admitted. */
static void rdx_de_pump(RDXDirectEncoder *e) {
    if (e->_destroyed || !atomic_load(&e->_running) || e->_inFlight) return;
    os_unfair_lock_lock(&e->_slotLock);
    BOOL pending = e->_hasPending;
    int64_t wait_us = pending ? rdx_de_cap_wait(e) : 0;
    e->_capHolding = pending && wait_us > 0;
    os_unfair_lock_unlock(&e->_slotLock);
    if (!pending) return;
    if (wait_us > 0) {
        rdx_de_arm_cap_timer(e, wait_us);
        return;
    }
    if (!e->_admission(e->_context)) {
        os_unfair_lock_lock(&e->_slotLock);
        e->_gateHolding = e->_hasPending;
        os_unfair_lock_unlock(&e->_slotLock);
        rdx_de_count(&e->_gateClosed);
        return;
    }
    /* Take the newest buffer after admission: a capture that arrived meanwhile wins. */
    os_unfair_lock_lock(&e->_slotLock);
    CVPixelBufferRef buffer = e->_hasPending ? CVPixelBufferRetain(e->_newest) : NULL;
    int64_t capture_us = e->_newestCaptureUs;
    e->_hasPending = NO;
    e->_capHolding = NO;
    e->_gateHolding = NO;
    os_unfair_lock_unlock(&e->_slotLock);
    if (!buffer) return;
    rdx_de_encode(e, buffer, capture_us, NO);
    CVPixelBufferRelease(buffer);
}

static void rdx_de_schedule_pump(RDXDirectEncoder *e) {
    if (atomic_exchange(&e->_pumpScheduled, true)) return;
    dispatch_async(e->_queue, ^{
        atomic_store(&e->_pumpScheduled, false);
        rdx_de_pump(e);
    });
}

static void rdx_de_finish(RDXDirectEncoder *e, uint64_t generation, OSStatus status, NSData *unit, BOOL key,
    int64_t encoded_us, BOOL hasLtrToken, int64_t ltrToken) {
    if (e->_destroyed || !e->_inFlight || generation != e->_generation) return;
    BOOL forcedKey = e->_inFlightForcedKey;
    BOOL ltrRecovery = e->_inFlightLtrRecovery;
    BOOL inFlightInvalidated = e->_inFlightInvalidated;
    e->_inFlight = NO;
    e->_inFlightForcedKey = NO;
    e->_inFlightLtrRecovery = NO;
    e->_inFlightInvalidated = NO;
    dispatch_source_set_timer(e->_watchdog, DISPATCH_TIME_FOREVER, DISPATCH_TIME_FOREVER, 0);
    if (status != noErr) {
        rdx_de_fail(e, status);
        return;
    }
    if (unit) {
        int64_t trackUs = e->_inFlightCaptureUs;
        BOOL aliased = NO;
        if (key) {
            rdx_de_clear_ltr_slots(e);
            e->_ltrHasMaxCaptureUs = YES;
            e->_ltrMaxCaptureUs = e->_inFlightCaptureUs;
        } else if (e->_ltrHasMaxCaptureUs && e->_inFlightCaptureUs <= e->_ltrMaxCaptureUs) {
            /* Idle refresh or duplicate capture_us: mark every slot at or after this stamp as
               aliased so a lost refresh sharing capture_us = T with an earlier acked frame is
               never selected for LTR recovery. */
            for (size_t i = 0; i < RDX_DE_LTR_SLOTS; i++) {
                if (e->_ltrSlots[i].valid && e->_ltrSlots[i].capture_us >= e->_inFlightCaptureUs) {
                    e->_ltrSlots[i].aliased = YES;
                }
            }
            trackUs = e->_ltrMaxCaptureUs;
            aliased = YES;
        } else {
            e->_ltrHasMaxCaptureUs = YES;
            e->_ltrMaxCaptureUs = e->_inFlightCaptureUs;
        }
        if (e->_ltrEnabled && hasLtrToken && !inFlightInvalidated) {
            size_t slot = e->_ltrNext % RDX_DE_LTR_SLOTS;
            e->_ltrSlots[slot] = (rdx_de_ltr_slot){
                .capture_us = trackUs,
                .token = ltrToken,
                .valid = YES,
                .aliased = aliased,
            };
            e->_ltrNext++;
        }
        rdx_de_record_encode(e, encoded_us - e->_inFlightStartUs);
        rdx_de_count(&e->_encoded);
        if (key) rdx_de_count(&e->_keyFrames);
        int32_t outputFlags = (key ? RDX_DIRECT_ENCODER_OUTPUT_KEY : 0) |
            ((key || ltrRecovery) ? RDX_DIRECT_ENCODER_OUTPUT_RECOVERY : 0);
        e->_output(e->_context, unit.bytes, unit.length, outputFlags, e->_inFlightCaptureUs, encoded_us,
            e->_inFlightWidth, e->_inFlightHeight, e->_inFlightCodec);
        if (e->_destroyed) return;
    } else if (forcedKey || ltrRecovery) {
        /* Rate control dropped a requested key or LTR recovery frame: retry as IDR from the newest buffer. */
        e->_forceKey = YES;
        os_unfair_lock_lock(&e->_slotLock);
        if (e->_newest) e->_hasPending = YES;
        os_unfair_lock_unlock(&e->_slotLock);
    } else {
        rdx_de_count(&e->_dropped);
    }
    rdx_de_pump(e);
}

static BOOL rdx_de_read_ltr_token(CMSampleBufferRef sample, int64_t *outToken) {
    CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sample, false);
    if (!attachments || CFArrayGetCount(attachments) == 0) return NO;
    CFDictionaryRef first = CFArrayGetValueAtIndex(attachments, 0);
    if (!first) return NO;
    CFTypeRef value = CFDictionaryGetValue(first, kVTSampleAttachmentKey_RequireLTRAcknowledgementToken);
    if (!value || CFGetTypeID(value) != CFNumberGetTypeID()) return NO;
    return CFNumberGetValue((CFNumberRef)value, kCFNumberSInt64Type, outToken) ? YES : NO;
}

static void rdx_de_vt_output(RDXDirectEncoder *e, uint64_t generation, OSStatus status, VTEncodeInfoFlags flags,
    CMSampleBufferRef sample) {
    if (atomic_load(&e->_destroyedAtomic)) return;
    /* Development fault injection: the output never arrives, so the watchdog fires. */
    if (atomic_load(&e->_stallInjected)) return;
    int64_t encoded_us = rdx_de_now_us();
    BOOL dropped = status == noErr && (!sample || (flags & kVTEncodeInfo_FrameDropped));
    BOOL key = NO;
    BOOL hasLtrToken = NO;
    int64_t ltrToken = 0;
    NSData *unit = nil;
    if (status == noErr && !dropped) {
        key = rdx_de_is_key(sample);
        hasLtrToken = rdx_de_read_ltr_token(sample, &ltrToken);
        unit = rdx_de_annex_b(sample, key);
        if (!unit) status = kVTVideoEncoderMalfunctionErr;
    }
    dispatch_block_t finish = ^{
        rdx_de_finish(e, generation, status, unit, key, encoded_us, hasLtrToken, ltrToken);
    };
#if !RDX_RELEASE_HOST
    os_unfair_lock_lock(&e->_heldLock);
    BOOL destroyed = atomic_load(&e->_destroyedAtomic);
    BOOL held = !destroyed && atomic_load(&e->_holdOutputs);
    if (held) [e->_held addObject:finish];
    os_unfair_lock_unlock(&e->_heldLock);
    if (destroyed || held) return;
#endif
    dispatch_async(e->_queue, finish);
}

static RDXDirectEncoder *rdx_de_object(rdx_direct_encoder *encoder) {
    return (__bridge RDXDirectEncoder *)(void *)encoder;
}

static BOOL rdx_de_hardware_session_for_codec(uint32_t codec) {
    NSDictionary *specification = @{(id)kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder: @YES};
    NSDictionary *sourceAttributes = codec == RDX_DIRECT_ENCODER_CODEC_HEVC_444
        ? @{(id)kCVPixelBufferPixelFormatTypeKey: @(kCVPixelFormatType_32BGRA)}
        : nil;
    VTCompressionSessionRef session = NULL;
    OSStatus status = VTCompressionSessionCreate(kCFAllocatorDefault, RDX_DE_PROBE_SIZE, RDX_DE_PROBE_SIZE,
        rdx_de_codec_type(codec), (__bridge CFDictionaryRef)specification,
        (__bridge CFDictionaryRef)sourceAttributes, kCFAllocatorDefault, NULL, NULL, &session);
    if (status == noErr && session && codec == RDX_DIRECT_ENCODER_CODEC_HEVC_444) {
        status = VTSessionSetProperty(session, kVTCompressionPropertyKey_ProfileLevel,
            rdx_de_profile_level(codec));
        if (status == noErr) status = VTCompressionSessionPrepareToEncodeFrames(session);
    }
    if (session) {
        VTCompressionSessionInvalidate(session);
        CFRelease(session);
    }
    return status == noErr && session;
}

uint32_t rdx_direct_encoder_codecs(void) {
    static dispatch_once_t once;
    static uint32_t codecs;
    dispatch_once(&once, ^{
        static const uint32_t candidates[] = {
            RDX_DIRECT_ENCODER_CODEC_H264,
            RDX_DIRECT_ENCODER_CODEC_HEVC,
            RDX_DIRECT_ENCODER_CODEC_HEVC_444,
        };
        for (size_t i = 0; i < sizeof(candidates) / sizeof(candidates[0]); i++) {
            uint32_t codec = candidates[i];
            if (rdx_de_hardware_session_for_codec(codec)) codecs |= rdx_de_codec_bit(codec);
        }
    });
    return codecs;
}

int32_t rdx_direct_encoder_available(void) {
    return (rdx_direct_encoder_codecs() & rdx_de_codec_bit(RDX_DIRECT_ENCODER_CODEC_H264)) != 0;
}

uint32_t rdx_direct_encoder_create(const rdx_direct_encoder_config *config, rdx_direct_encoder_output output,
    rdx_direct_encoder_failure failure, rdx_direct_encoder_admission admission, void *context,
    rdx_direct_encoder **encoder) {
    if (!config || !output || !failure || !admission || !encoder || !rdx_de_config_valid(config) ||
        !rdx_de_codec_known(config->codec))
        return RDX_DIRECT_ENCODER_INVALID;
    if (!(rdx_direct_encoder_codecs() & rdx_de_codec_bit(config->codec))) return RDX_DIRECT_ENCODER_UNAVAILABLE;
    RDXDirectEncoder *e = [[RDXDirectEncoder alloc] init];
    e->_queue = dispatch_queue_create("rdx.direct.encoder",
        dispatch_queue_attr_make_with_qos_class(DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INTERACTIVE, 0));
    dispatch_queue_set_specific(e->_queue, kRdxEncoderQueueKey, (__bridge void *)e, NULL);
    e->_output = output;
    e->_failure = failure;
    e->_admission = admission;
    e->_context = context;
    e->_lowLatency = (config->flags & RDX_DIRECT_ENCODER_LOW_LATENCY_RC) != 0;
    e->_wantsCompanion = (config->flags & RDX_DIRECT_ENCODER_COMPANION) != 0;
    e->_wantsCavlc = (config->flags & RDX_DIRECT_ENCODER_CAVLC) != 0;
    e->_codec = config->codec;
    e->_wanted = *config;
    e->_slotLock = OS_UNFAIR_LOCK_INIT;
    e->_watchdog = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, e->_queue);
    __weak RDXDirectEncoder *weak = e;
    dispatch_source_set_event_handler(e->_watchdog, ^{
        RDXDirectEncoder *strong = weak;
        if (strong) rdx_de_watchdog_fired(strong);
    });
    dispatch_source_set_timer(e->_watchdog, DISPATCH_TIME_FOREVER, DISPATCH_TIME_FOREVER, 0);
    dispatch_resume(e->_watchdog);
    e->_capTimer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, e->_queue);
    dispatch_source_set_event_handler(e->_capTimer, ^{
        RDXDirectEncoder *strong = weak;
        if (strong) rdx_de_pump(strong);
    });
    dispatch_source_set_timer(e->_capTimer, DISPATCH_TIME_FOREVER, DISPATCH_TIME_FOREVER, 0);
    dispatch_resume(e->_capTimer);
#if !RDX_RELEASE_HOST
    e->_heldLock = OS_UNFAIR_LOCK_INIT;
    e->_held = [NSMutableArray array];
#endif
    *encoder = (rdx_direct_encoder *)(__bridge_retained void *)e;
    return RDX_DIRECT_ENCODER_OK;
}

uint32_t rdx_direct_encoder_submit(rdx_direct_encoder *encoder, CVPixelBufferRef pixels, int64_t capture_us) {
    if (!encoder || !pixels || CFGetTypeID(pixels) != CVPixelBufferGetTypeID() ||
        !(rdx_de_is_bgra(pixels) || rdx_de_is_nv12(pixels)) || !CVPixelBufferGetIOSurface(pixels))
        return RDX_DIRECT_ENCODER_INVALID;
    size_t width = CVPixelBufferGetWidth(pixels), height = CVPixelBufferGetHeight(pixels);
    if (width == 0 || height == 0 || width > RDX_DE_MAX_DIMENSION || height > RDX_DE_MAX_DIMENSION)
        return RDX_DIRECT_ENCODER_INVALID;
    RDXDirectEncoder *e = rdx_de_object(encoder);
    CVPixelBufferRetain(pixels);
    os_unfair_lock_lock(&e->_slotLock);
    CVPixelBufferRef replaced = e->_newest;
    BOOL running = atomic_load(&e->_running);
    /* Only a capture that waited for the encoder counts: one the cap or the closed gate held waited for the frame
       rate or the pace, and the count is the quality policy's sign of an encoder too slow for the capture rate. */
    if (e->_hasPending && !e->_capHolding && !e->_gateHolding) rdx_de_count(&e->_replacedPending);
    e->_newest = pixels;
    e->_newestCaptureUs = capture_us;
    e->_hasPending = running;
    os_unfair_lock_unlock(&e->_slotLock);
    if (replaced) CVPixelBufferRelease(replaced);
    rdx_de_count(&e->_submitted);
    if (running) rdx_de_schedule_pump(e);
    return RDX_DIRECT_ENCODER_OK;
}

uint32_t rdx_direct_encoder_kick(rdx_direct_encoder *encoder) {
    if (!encoder) return RDX_DIRECT_ENCODER_INVALID;
    rdx_de_schedule_pump(rdx_de_object(encoder));
    return RDX_DIRECT_ENCODER_OK;
}

uint32_t rdx_direct_encoder_set_running(rdx_direct_encoder *encoder, int32_t running) {
    if (!encoder) return RDX_DIRECT_ENCODER_INVALID;
    RDXDirectEncoder *e = rdx_de_object(encoder);
    BOOL run = running != 0;
    rdx_de_sync(e, ^{
        if (e->_destroyed || run == atomic_load(&e->_running)) return;
        if (run) {
            /* Store running before marking the newest buffer pending, so a racing submit is never missed. */
            atomic_store(&e->_running, true);
            e->_forceKey = YES;
            rdx_de_set_pending(e, YES);
            rdx_de_pump(e);
        } else {
            atomic_store(&e->_running, false);
            rdx_de_close_session(e, YES);
            rdx_de_abandon_in_flight(e);
            rdx_de_set_pending(e, NO);
        }
    });
    return RDX_DIRECT_ENCODER_OK;
}

uint32_t rdx_direct_encoder_drop_newest(rdx_direct_encoder *encoder) {
    if (!encoder) return RDX_DIRECT_ENCODER_INVALID;
    RDXDirectEncoder *e = rdx_de_object(encoder);
    os_unfair_lock_lock(&e->_slotLock);
    CVPixelBufferRef newest = e->_newest;
    e->_newest = NULL;
    e->_hasPending = NO;
    e->_capHolding = NO;
    e->_gateHolding = NO;
    os_unfair_lock_unlock(&e->_slotLock);
    if (newest) CVPixelBufferRelease(newest);
    return RDX_DIRECT_ENCODER_OK;
}

uint32_t rdx_direct_encoder_refresh(rdx_direct_encoder *encoder, int32_t force_key) {
    if (!encoder) return RDX_DIRECT_ENCODER_INVALID;
    RDXDirectEncoder *e = rdx_de_object(encoder);
    __block uint32_t result = RDX_DIRECT_ENCODER_BUSY;
    rdx_de_sync(e, ^{
        if (e->_destroyed) return;
        if (force_key) e->_forceKey = YES;
        if (!atomic_load(&e->_running)) return;
        if (e->_inFlight) {
            /* Queue the newest buffer so a key frame forced on a still screen while busy encodes
               as soon as the in-flight frame finishes instead of waiting for a later capture. */
            if (force_key) {
                os_unfair_lock_lock(&e->_slotLock);
                if (e->_newest && !e->_hasPending) {
                    e->_hasPending = YES;
                    e->_capHolding = NO;
                    e->_gateHolding = NO;
                }
                os_unfair_lock_unlock(&e->_slotLock);
            }
            return;
        }
        os_unfair_lock_lock(&e->_slotLock);
        BOOL hasPending = e->_hasPending;
        BOOL hasNewest = e->_newest != NULL;
        os_unfair_lock_unlock(&e->_slotLock);
        /* The cap holds no key frame: any pending buffer goes now as the forced key. */
        if (force_key && hasPending) {
            rdx_de_pump(e);
            return;
        }
        if (hasPending || !hasNewest || rdx_de_cap_wait(e) > 0) return;
        if (!e->_admission(e->_context)) {
            if (force_key) {
                os_unfair_lock_lock(&e->_slotLock);
                if (e->_newest) {
                    e->_hasPending = YES;
                    e->_capHolding = NO;
                    e->_gateHolding = YES;
                }
                os_unfair_lock_unlock(&e->_slotLock);
            }
            rdx_de_count(&e->_gateClosed);
            return;
        }
        os_unfair_lock_lock(&e->_slotLock);
        CVPixelBufferRef buffer = e->_newest ? CVPixelBufferRetain(e->_newest) : NULL;
        int64_t capture_us = e->_newestCaptureUs;
        os_unfair_lock_unlock(&e->_slotLock);
        if (!buffer) return;
        rdx_de_count(&e->_refreshes);
        result = rdx_de_encode(e, buffer, capture_us, YES);
        CVPixelBufferRelease(buffer);
    });
    return result;
}

uint32_t rdx_direct_encoder_invalidate_after(rdx_direct_encoder *encoder, int64_t acked_capture_us) {
    if (!encoder) return RDX_DIRECT_ENCODER_INVALID;
    RDXDirectEncoder *e = rdx_de_object(encoder);
    rdx_de_sync(e, ^{
        if (e->_destroyed) return;
        if (e->_inFlight) {
            /* Any frame still inside VideoToolbox has not been sent, let alone acknowledged. */
            e->_inFlightInvalidated = YES;
        }
        BOOL found = NO;
        int64_t bestCaptureUs = 0;
        int64_t bestToken = 0;
        if (e->_ltrEnabled) {
            for (size_t i = 0; i < RDX_DE_LTR_SLOTS; i++) {
                rdx_de_ltr_slot slot = e->_ltrSlots[i];
                if (!slot.valid) continue;
                BOOL unacked = slot.capture_us > acked_capture_us ||
                    (slot.capture_us == acked_capture_us && slot.aliased);
                if (unacked) {
                    e->_ltrSlots[i].valid = NO;
                    continue;
                }
                if (!found || slot.capture_us > bestCaptureUs) {
                    found = YES;
                    bestCaptureUs = slot.capture_us;
                    bestToken = slot.token;
                }
            }
        }
        if (found) {
            e->_hasAckedLtrToken = YES;
            e->_ackedLtrToken = bestToken;
        } else {
            /* Clean IDR fallback when LTR is unsupported or no acknowledged LTR predates loss. */
            e->_hasAckedLtrToken = NO;
            e->_forceKey = YES;
        }
        if (atomic_load(&e->_running)) {
            os_unfair_lock_lock(&e->_slotLock);
            if (e->_newest) e->_hasPending = YES;
            os_unfair_lock_unlock(&e->_slotLock);
            if (!e->_inFlight) rdx_de_pump(e);
        }
    });
    return RDX_DIRECT_ENCODER_OK;
}

uint32_t rdx_direct_encoder_set_codec(rdx_direct_encoder *encoder, uint32_t codec) {
    if (!encoder || !rdx_de_codec_known(codec)) return RDX_DIRECT_ENCODER_INVALID;
    if (!(rdx_direct_encoder_codecs() & rdx_de_codec_bit(codec))) return RDX_DIRECT_ENCODER_UNAVAILABLE;
    RDXDirectEncoder *e = rdx_de_object(encoder);
    rdx_de_sync(e, ^{
        e->_codec = codec;
    });
    return RDX_DIRECT_ENCODER_OK;
}

uint32_t rdx_direct_encoder_set_rate(rdx_direct_encoder *encoder, uint32_t bitrate_bps, uint32_t expected_fps,
    uint32_t max_qp) {
    if (!encoder) return RDX_DIRECT_ENCODER_INVALID;
    RDXDirectEncoder *e = rdx_de_object(encoder);
    rdx_direct_encoder_config rate = {bitrate_bps, expected_fps, max_qp, 0, RDX_DIRECT_ENCODER_CODEC_H264};
    if (!rdx_de_config_valid(&rate)) return RDX_DIRECT_ENCODER_INVALID;
    rdx_de_async(e, ^{
        if (e->_destroyed) return;
        e->_wanted.bitrate_bps = bitrate_bps;
        e->_wanted.expected_fps = expected_fps;
        e->_wanted.max_qp = max_qp;
    });
    return RDX_DIRECT_ENCODER_OK;
}

uint32_t rdx_direct_encoder_set_max_fps(rdx_direct_encoder *encoder, uint32_t max_fps) {
    if (!encoder || max_fps > RDX_DE_MAX_FPS) return RDX_DIRECT_ENCODER_INVALID;
    RDXDirectEncoder *e = rdx_de_object(encoder);
    int64_t interval_us = max_fps ? 1000000 / max_fps : 0;
    rdx_de_async(e, ^{
        if (e->_destroyed || interval_us == e->_capIntervalUs) return;
        e->_capIntervalUs = interval_us;
        e->_capNextUs = 0;
        /* A capture the old cap held may start now, or later under the new one. */
        dispatch_source_set_timer(e->_capTimer, DISPATCH_TIME_FOREVER, DISPATCH_TIME_FOREVER, 0);
        rdx_de_pump(e);
    });
    return RDX_DIRECT_ENCODER_OK;
}

uint32_t rdx_direct_encoder_copy_newest(rdx_direct_encoder *encoder, uint8_t *out, size_t capacity,
    uint32_t *width, uint32_t *height, int64_t *capture_us) {
    if (!encoder || !width || !height || !capture_us) return RDX_DIRECT_ENCODER_INVALID;
    RDXDirectEncoder *e = rdx_de_object(encoder);
    os_unfair_lock_lock(&e->_slotLock);
    CVPixelBufferRef buffer = e->_newest ? CVPixelBufferRetain(e->_newest) : NULL;
    int64_t captured = e->_newestCaptureUs;
    os_unfair_lock_unlock(&e->_slotLock);
    /* Only BGRA can become a resume frame; 420v comes only from a session without a WebRTC peer, which has none. */
    if (buffer && !rdx_de_is_bgra(buffer)) {
        CVPixelBufferRelease(buffer);
        buffer = NULL;
    }
    if (!buffer) return RDX_DIRECT_ENCODER_BUSY;
    size_t w = CVPixelBufferGetWidth(buffer), h = CVPixelBufferGetHeight(buffer);
    *width = (uint32_t)w;
    *height = (uint32_t)h;
    uint32_t result = RDX_DIRECT_ENCODER_INVALID;
    if (out && capacity >= w * h * 4 &&
        CVPixelBufferLockBaseAddress(buffer, kCVPixelBufferLock_ReadOnly) == kCVReturnSuccess) {
        const uint8_t *base = CVPixelBufferGetBaseAddress(buffer);
        size_t rowBytes = CVPixelBufferGetBytesPerRow(buffer);
        for (size_t row = 0; row < h; row++) memcpy(out + row * w * 4, base + row * rowBytes, w * 4);
        CVPixelBufferUnlockBaseAddress(buffer, kCVPixelBufferLock_ReadOnly);
        *capture_us = captured;
        result = RDX_DIRECT_ENCODER_OK;
    }
    CVPixelBufferRelease(buffer);
    return result;
}

uint32_t rdx_direct_encoder_inject_stall(rdx_direct_encoder *encoder) {
    if (!encoder) return RDX_DIRECT_ENCODER_INVALID;
    atomic_store(&rdx_de_object(encoder)->_stallInjected, true);
    return RDX_DIRECT_ENCODER_OK;
}

uint32_t rdx_direct_encoder_read_stats(rdx_direct_encoder *encoder, rdx_direct_encoder_stats *stats) {
    if (!encoder || !stats) return RDX_DIRECT_ENCODER_INVALID;
    RDXDirectEncoder *e = rdx_de_object(encoder);
    uint64_t buckets[RDX_DE_BUCKETS], count = 0;
    for (uint32_t bucket = 0; bucket < RDX_DE_BUCKETS; bucket++) {
        buckets[bucket] = rdx_de_read(&e->_buckets[bucket]);
        count += buckets[bucket];
    }
    uint32_t max = atomic_load_explicit(&e->_maxEncodeUs, memory_order_relaxed);
    *stats = (rdx_direct_encoder_stats){
        .submitted = rdx_de_read(&e->_submitted),
        .encoded = rdx_de_read(&e->_encoded),
        .key_frames = rdx_de_read(&e->_keyFrames),
        .replaced_pending = rdx_de_read(&e->_replacedPending),
        .refreshes = rdx_de_read(&e->_refreshes),
        .failures = rdx_de_read(&e->_failures),
        .sessions = rdx_de_read(&e->_sessions),
        .gate_closed = rdx_de_read(&e->_gateClosed),
        .stalls = rdx_de_read(&e->_stalls),
        .dropped = rdx_de_read(&e->_dropped),
        .encode_p50_us = count ? rdx_de_percentile(buckets, count, max, 50) : 0,
        .encode_p90_us = count ? rdx_de_percentile(buckets, count, max, 90) : 0,
        .encode_max_us = count ? max : 0,
        .companion = atomic_load_explicit(&e->_hadCompanion, memory_order_relaxed),
        .cavlc = atomic_load_explicit(&e->_hadCavlc, memory_order_relaxed),
        .nv12 = atomic_load_explicit(&e->_lastNv12, memory_order_relaxed),
        .codec = atomic_load_explicit(&e->_lastCodec, memory_order_relaxed),
    };
    return RDX_DIRECT_ENCODER_OK;
}

void rdx_direct_encoder_destroy(rdx_direct_encoder *encoder) {
    if (!encoder) return;
    RDXDirectEncoder *e = CFBridgingRelease((CFTypeRef)encoder);
    rdx_de_sync(e, ^{
        e->_destroyed = YES;
        atomic_store(&e->_destroyedAtomic, true);
        atomic_store(&e->_running, false);
        rdx_de_close_session(e, YES);
        rdx_de_abandon_in_flight(e);
        dispatch_source_cancel(e->_watchdog);
        dispatch_source_cancel(e->_capTimer);
        os_unfair_lock_lock(&e->_slotLock);
        CVPixelBufferRef newest = e->_newest;
        e->_newest = NULL;
        e->_hasPending = NO;
        os_unfair_lock_unlock(&e->_slotLock);
        if (newest) CVPixelBufferRelease(newest);
        e->_context = NULL;
    });
#if !RDX_RELEASE_HOST
    os_unfair_lock_lock(&e->_heldLock);
    atomic_store(&e->_holdOutputs, false);
    [e->_held removeAllObjects];
    os_unfair_lock_unlock(&e->_heldLock);
#endif
}

/* The three encoder knobs below are development user defaults: a release host reads none of them
   and takes each one's default (-1), as it does every other development default. */
int32_t rdx_direct_encoder_low_latency_rc_preference(void) {
#if RDX_RELEASE_HOST
    return -1;
#else
    NSUserDefaults *defaults = NSUserDefaults.standardUserDefaults;
    if (![defaults objectForKey:@"RDXDirectMediaLowLatencyRC"]) return -1;
    return [defaults boolForKey:@"RDXDirectMediaLowLatencyRC"] ? 1 : 0;
#endif
}

int32_t rdx_direct_encoder_cavlc_preference(void) {
#if RDX_RELEASE_HOST
    return -1;
#else
    id value = [NSUserDefaults.standardUserDefaults objectForKey:@"RDXDirectEncoderCAVLC"];
    if (!value) return -1;
    /* The string "1" is on and "0" is off. Every other value, of any type, is the default. */
    if (![value isKindOfClass:NSString.class]) return -1;
    if ([value isEqualToString:@"1"]) return 1;
    return [value isEqualToString:@"0"] ? 0 : -1;
#endif
}

int32_t rdx_direct_encoder_companion_preference(void) {
#if RDX_RELEASE_HOST
    return -1;
#else
    id value = [NSUserDefaults.standardUserDefaults objectForKey:@"RDXDirectEncoderCompanion"];
    if (!value) return -1;
    /* Exactly the string "1" is on. "0" and every other value, of any type, are off. */
    return [value isKindOfClass:NSString.class] && [value isEqualToString:@"1"] ? 1 : 0;
#endif
}

#if !RDX_RELEASE_HOST
uint32_t rdx_direct_encoder_test_hold_outputs(rdx_direct_encoder *encoder, int32_t hold) {
    if (!encoder) return RDX_DIRECT_ENCODER_INVALID;
    RDXDirectEncoder *e = rdx_de_object(encoder);
    os_unfair_lock_lock(&e->_heldLock);
    atomic_store(&e->_holdOutputs, hold != 0);
    NSArray *released = hold ? @[] : [e->_held copy];
    if (!hold) [e->_held removeAllObjects];
    os_unfair_lock_unlock(&e->_heldLock);
    for (dispatch_block_t finish in released) dispatch_async(e->_queue, finish);
    return RDX_DIRECT_ENCODER_OK;
}

uint32_t rdx_direct_encoder_test_use_nominal_pts(rdx_direct_encoder *encoder) {
    if (!encoder) return RDX_DIRECT_ENCODER_INVALID;
    RDXDirectEncoder *e = rdx_de_object(encoder);
    rdx_de_sync(e, ^{
        e->_useNominalPts = YES;
    });
    return RDX_DIRECT_ENCODER_OK;
}
#endif
